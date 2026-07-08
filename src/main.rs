mod model;
mod pruner;
mod scanner;
mod util;

use std::process;

use anyhow::Result;
use clap::Parser;
use dialoguer::Confirm;
use humansize::{BINARY, make_format};

use model::{Agent, Category};
use scanner::{Cutoff, scan_agent};

/// Dead simple CLI to prune conversation history, memories, logs, and goals
/// from Claude Code and Codex.
///
/// By default keeps the last 7 days of data and shows a dry-run overview.
/// Nothing is deleted until you confirm.
#[derive(Parser, Debug)]
#[command(name = "agents-prune", version, about)]
struct Cli {
    /// Keep data from the last N days. Use 0 to prune everything.
    #[arg(short, long, default_value_t = 7)]
    keep_days: u64,

    /// Skip the confirmation prompt and prune immediately.
    #[arg(short, long)]
    yes: bool,

    /// List only — never delete, never prompt.
    #[arg(short, long)]
    dry_run: bool,
}

fn fmt_size(bytes: u64) -> String {
    let fmt = make_format(BINARY);
    fmt(bytes)
}

/// Format a count with "file"/"row" and correct pluralization.
fn fmt_count(count: u64, is_sqlite: bool) -> String {
    let unit = if is_sqlite { "row" } else { "file" };
    let plural = if count == 1 { "" } else { "s" };
    format!("{} {}{}", count, unit, plural)
}

/// Format a prunable/kept line for a category, showing bytes and item counts.
/// When both files and rows are present, shows "X rows + Y files".
fn fmt_category_line(bytes: u64, files: u64, rows: u64) -> String {
    if bytes == 0 && files == 0 && rows == 0 {
        return "\x1b[2m—\x1b[0m".to_string();
    }
    let counts = match (files, rows) {
        (0, 0) => return fmt_size(bytes),
        (f, 0) => fmt_count(f, false),
        (0, r) => fmt_count(r, true),
        (f, r) => format!("{} + {}", fmt_count(r, true), fmt_count(f, false)),
    };
    format!("{} ({})", fmt_size(bytes), counts)
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let agents = Agent::detect();

    if agents.is_empty() {
        eprintln!("No agent directories found (~/.claude, ~/.codex).");
        eprintln!("Nothing to prune.");
        process::exit(0);
    }

    let cutoff = Cutoff::from_days(cli.keep_days);

    // Scan everything first.
    let scanned: Vec<(Agent, [(&Category, scanner::CategoryScan); 4])> = agents
        .iter()
        .map(|a| (a.clone(), scan_agent(a, &cutoff)))
        .collect();

    let mut total_prunable: u64 = 0;
    let mut total_kept: u64 = 0;
    let mut total_prunable_items: u64 = 0;

    let keep_desc = if cli.keep_days == 0 {
        "prune everything".to_string()
    } else {
        format!("keep last {} days", cli.keep_days)
    };

    println!();
    println!("  \x1b[1magents-prune\x1b[0m \x1b[2m— {}\x1b[0m", keep_desc);
    println!();

    for (agent, cats) in &scanned {
        let mut agent_prunable: u64 = 0;
        let mut agent_kept: u64 = 0;

        println!(
            "  \x1b[1m{}\x1b[0m  \x1b[2m{}\x1b[0m",
            agent.name,
            agent.home.display()
        );
        println!();

        for (cat, scan) in cats {
            let label = cat.label();
            let t = &scan.total;

            if t.prunable_count == 0
                && t.kept_count == 0
                && t.db_file_size == 0
                && scan.prunable_files == 0
                && scan.prunable_rows == 0
                && scan.kept_files == 0
                && scan.kept_rows == 0
            {
                println!("    {:<10} \x1b[2m—\x1b[0m", label);
                continue;
            }

            let prunable_str =
                fmt_category_line(t.prunable_bytes, scan.prunable_files, scan.prunable_rows);
            let kept_str = fmt_category_line(t.kept_bytes, scan.kept_files, scan.kept_rows);

            println!(
                "    {:<10} {:>16}  \x1b[2mprune\x1b[0m  |  {:>16}  \x1b[2mkept\x1b[0m",
                label, prunable_str, kept_str
            );

            agent_prunable += t.prunable_bytes;
            agent_kept += t.kept_bytes;
            total_prunable_items += scan.prunable_files + scan.prunable_rows;
        }

        total_prunable += agent_prunable;
        total_kept += agent_kept;
        println!();
        println!(
            "    \x1b[2msubtotal: {} prune  |  {} kept\x1b[0m",
            fmt_size(agent_prunable),
            fmt_size(agent_kept)
        );
        println!();
    }

    println!(
        "  \x1b[1mReclaim: {}\x1b[0m  \x1b[2m|  Kept: {}\x1b[0m",
        fmt_size(total_prunable),
        fmt_size(total_kept)
    );
    println!();

    // If --dry-run, stop here.
    if cli.dry_run {
        println!("  \x1b[2m--dry-run: nothing will be deleted.\x1b[0m");
        println!();
        return Ok(());
    }

    if total_prunable == 0 && total_prunable_items == 0 {
        println!("  Nothing to prune — everything is within the retention window.");
        println!();
        return Ok(());
    }

    // Confirm before deleting.
    let proceed = if cli.yes {
        true
    } else {
        if cli.keep_days > 0 {
            println!(
                "  \x1b[33mThis will delete data older than {} days.\x1b[0m",
                cli.keep_days
            );
        } else {
            println!("  \x1b[33mThis will delete ALL prunable data (keep-days=0).\x1b[0m");
        }
        println!(
            "  \x1b[2mConfiguration files are never touched. Recent sessions are preserved.\x1b[0m"
        );
        println!();
        Confirm::new()
            .with_prompt("Prune?")
            .default(false)
            .interact()?
    };

    if !proceed {
        println!();
        println!("  \x1b[2mCancelled — nothing was deleted.\x1b[0m");
        println!();
        return Ok(());
    }

    // --- Actual deletion ---
    let mut result = pruner::PruneResult::default();

    for (agent, _cats) in &scanned {
        for target in agent.targets {
            let pr = pruner::prune_target(target, &agent.home, &cutoff);
            result.add(&pr);
        }
    }

    println!();
    println!(
        "  \x1b[32mPruned: {} reclaimed, {} items deleted\x1b[0m{}",
        fmt_size(result.bytes_reclaimed),
        result.items_deleted,
        if result.errors > 0 {
            format!(", \x1b[31m{} errors\x1b[0m", result.errors)
        } else {
            String::new()
        }
    );
    println!();

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fmt_count_singular_file() {
        assert_eq!(fmt_count(1, false), "1 file");
    }

    #[test]
    fn fmt_count_plural_file() {
        assert_eq!(fmt_count(2, false), "2 files");
    }

    #[test]
    fn fmt_count_zero_file() {
        assert_eq!(fmt_count(0, false), "0 files");
    }

    #[test]
    fn fmt_count_singular_row() {
        assert_eq!(fmt_count(1, true), "1 row");
    }

    #[test]
    fn fmt_count_plural_row() {
        assert_eq!(fmt_count(5, true), "5 rows");
    }

    #[test]
    fn fmt_category_line_empty() {
        assert_eq!(fmt_category_line(0, 0, 0), "\x1b[2m—\x1b[0m");
    }

    #[test]
    fn fmt_category_line_bytes_only() {
        // SQLite with 0 rows but a non-zero file size.
        let s = fmt_category_line(40960, 0, 0);
        assert!(s.starts_with("40") && s.contains("KiB"));
        assert!(!s.contains("("));
    }

    #[test]
    fn fmt_category_line_files_only() {
        let s = fmt_category_line(1024, 3, 0);
        assert!(s.contains("(3 files)"));
    }

    #[test]
    fn fmt_category_line_rows_only() {
        let s = fmt_category_line(1024, 0, 7);
        assert!(s.contains("(7 rows)"));
    }

    #[test]
    fn fmt_category_line_mixed() {
        let s = fmt_category_line(1024, 4, 2);
        assert!(s.contains("(2 rows + 4 files)"));
    }
}
