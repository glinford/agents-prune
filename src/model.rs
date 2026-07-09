use std::fs;
use std::path::{Path, PathBuf};

/// The four prunable categories. Configuration files are never touched.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum Category {
    History,
    Memories,
    Logs,
    Goals,
}

impl Category {
    pub fn label(self) -> &'static str {
        match self {
            Category::History => "history",
            Category::Memories => "memories",
            Category::Logs => "logs",
            Category::Goals => "goals",
        }
    }
}

/// Timestamp unit stored in a SQLite column.
#[derive(Clone, Copy, Debug)]
pub enum TsUnit {
    Seconds,
    Millis,
    /// ISO-8601 text timestamp (e.g. `2026-07-08T14:13:29.027Z`).
    /// The cutoff is converted from Unix seconds to ISO-8601 in the query.
    Iso8601,
}

/// A table within a SQLite database that can be pruned by timestamp.
#[derive(Clone, Debug)]
pub struct SqliteTable {
    pub name: &'static str,
    pub ts_column: &'static str,
    pub unit: TsUnit,
    /// Extra WHERE conditions appended after the timestamp comparison
    /// (e.g. `"AND finished_at IS NOT NULL"`). Empty string for none.
    pub extra_where: &'static str,
    /// Cleanup SQL executed after the main DELETE (e.g. orphan removal).
    /// These run as-is with no parameter binding.
    pub cleanup: &'static [&'static str],
}

/// How a target is pruned.
#[derive(Clone, Debug)]
pub enum TargetKind {
    /// Prune individual files by modification time. Directories are walked
    /// recursively; single files are checked directly. Recent files are kept.
    Files,
    /// Open the SQLite database, DELETE old rows from each table, then VACUUM.
    Sqlite(&'static [SqliteTable]),
}

/// A single prunable path belonging to a category.
#[derive(Clone, Debug)]
pub struct Target {
    pub category: Category,
    /// Relative path inside the agent's home directory (e.g. `projects/`).
    pub rel: &'static str,
    /// Human-friendly description (for debugging/future use).
    #[allow(dead_code)]
    pub desc: &'static str,
    pub kind: TargetKind,
}

impl Target {
    pub fn abs(&self, base: &Path) -> PathBuf {
        base.join(self.rel)
    }

    /// Resolve this target to concrete path(s) relative to `base`.
    ///
    /// For plain paths, returns a single entry (if it exists). For glob
    /// patterns (containing `*`), returns all matching files — this lets us
    /// discover versioned databases like `logs_2.sqlite`, `logs_3.sqlite`,
    /// etc. without hardcoding the version number.
    pub fn resolve_paths(&self, base: &Path) -> Vec<PathBuf> {
        if !self.rel.contains('*') {
            let path = self.abs(base);
            return if path.exists() { vec![path] } else { vec![] };
        }
        glob_match(base, self.rel)
    }
}

/// Match a simple glob pattern (single `*` wildcard) against files in `dir`.
/// Used to discover versioned database files like `logs_*.sqlite`.
fn glob_match(dir: &Path, pattern: &str) -> Vec<PathBuf> {
    let (prefix, suffix) = match pattern.split_once('*') {
        Some((pre, suf)) => (pre, suf),
        None => return Vec::new(),
    };
    let mut matches = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str()
                && name.starts_with(prefix)
                && name.ends_with(suffix)
                && entry.path().is_file()
            {
                matches.push(entry.path());
            }
        }
    }
    matches.sort();
    matches
}

/// A detected agent installation.
#[derive(Clone, Debug)]
pub struct Agent {
    pub name: &'static str,
    pub home: PathBuf,
    pub targets: &'static [Target],
}

impl Agent {
    fn targets_for(slug: &str) -> Option<&'static [Target]> {
        match slug {
            "claude" => Some(CLAUDE_TARGETS),
            "codex" => Some(CODEX_TARGETS),
            "conductor" => Some(CONDUCTOR_TARGETS),
            _ => None,
        }
    }

    /// Self-detect agents by checking whether their home directories exist.
    pub fn detect() -> Vec<Agent> {
        let home = match dirs::home_dir() {
            Some(h) => h,
            None => return Vec::new(),
        };
        let data_dir = dirs::data_dir().unwrap_or_else(|| home.clone());

        let mut agents = Vec::new();

        let claude_path = home.join(".claude");
        if claude_path.is_dir() && let Some(targets) = Self::targets_for("claude") {
            agents.push(Agent {
                name: "Claude Code",
                home: claude_path,
                targets,
            });
        }

        let codex_path = home.join(".codex");
        if codex_path.is_dir() && let Some(targets) = Self::targets_for("codex") {
            agents.push(Agent {
                name: "Codex",
                home: codex_path,
                targets,
            });
        }

        // Conductor stores its data in the platform data directory:
        // macOS: ~/Library/Application Support/com.conductor.app
        // Linux: ~/.local/share/com.conductor.app
        // Windows: %APPDATA%/com.conductor.app
        let conductor_path = data_dir.join("com.conductor.app");
        if conductor_path.is_dir() && let Some(targets) = Self::targets_for("conductor") {
            agents.push(Agent {
                name: "Conductor",
                home: conductor_path,
                targets,
            });
        }

        agents
    }
}

// ===========================================================================
// Claude Code  —  ~/.claude
// ===========================================================================
// Pruned:    conversation history, logs, caches, snapshots (by file mtime)
// Preserved: settings.json, CLAUDE.md, skills/, plugins/, daemon/, auth, etc.
// ===========================================================================
static CLAUDE_TARGETS: &[Target] = &[
    // --- history ---
    Target {
        category: Category::History,
        rel: "projects",
        desc: "conversation JSONL files",
        kind: TargetKind::Files,
    },
    Target {
        category: Category::History,
        rel: "history.jsonl",
        desc: "command history",
        kind: TargetKind::Files,
    },
    Target {
        category: Category::History,
        rel: "sessions",
        desc: "session metadata",
        kind: TargetKind::Files,
    },
    Target {
        category: Category::History,
        rel: "session-env",
        desc: "session environment",
        kind: TargetKind::Files,
    },
    Target {
        category: Category::History,
        rel: "file-history",
        desc: "file edit history",
        kind: TargetKind::Files,
    },
    // --- logs ---
    Target {
        category: Category::Logs,
        rel: "daemon.log",
        desc: "daemon log",
        kind: TargetKind::Files,
    },
    Target {
        category: Category::Logs,
        rel: "debug",
        desc: "debug logs",
        kind: TargetKind::Files,
    },
    Target {
        category: Category::Logs,
        rel: "shell-snapshots",
        desc: "shell snapshots",
        kind: TargetKind::Files,
    },
    Target {
        category: Category::Logs,
        rel: "jobs",
        desc: "job logs",
        kind: TargetKind::Files,
    },
    Target {
        category: Category::Logs,
        rel: "tasks",
        desc: "task state",
        kind: TargetKind::Files,
    },
    Target {
        category: Category::Logs,
        rel: "backups",
        desc: "backups",
        kind: TargetKind::Files,
    },
    Target {
        category: Category::Logs,
        rel: "paste-cache",
        desc: "paste cache",
        kind: TargetKind::Files,
    },
    Target {
        category: Category::Logs,
        rel: "stats-cache.json",
        desc: "stats cache",
        kind: TargetKind::Files,
    },
];

// ===========================================================================
// Codex  —  ~/.codex
// ===========================================================================
// Pruned:    sessions, history, logs (sqlite row-level), memories, goals, caches
// Preserved: config.toml, config.json, auth.json, AGENTS.md, instructions.md,
//            hooks.json, installation_id, rules/, skills/, plugins/, etc.
//
// SQLite databases are pruned at the row level: old rows are DELETEd and the
// database is VACUUMed to reclaim disk space. Recent rows are preserved.
// The -wal and -shm files are managed automatically by the SQLite engine.
// ===========================================================================
static CODEX_TARGETS: &[Target] = &[
    // --- history ---
    Target {
        category: Category::History,
        rel: "sessions",
        desc: "conversation rollouts",
        kind: TargetKind::Files,
    },
    Target {
        category: Category::History,
        rel: "history.jsonl",
        desc: "command history",
        kind: TargetKind::Files,
    },
    Target {
        category: Category::History,
        rel: "history.json",
        desc: "legacy command history",
        kind: TargetKind::Files,
    },
    Target {
        category: Category::History,
        rel: "session_index.jsonl",
        desc: "session index",
        kind: TargetKind::Files,
    },
    Target {
        category: Category::History,
        rel: "attachments",
        desc: "session attachments",
        kind: TargetKind::Files,
    },
    // --- memories ---
    Target {
        category: Category::Memories,
        rel: "memories_*.sqlite",
        desc: "memories database",
        kind: TargetKind::Sqlite(&[
            SqliteTable {
                name: "stage1_outputs",
                ts_column: "source_updated_at",
                unit: TsUnit::Millis,
                extra_where: "",
                cleanup: &[],
            },
            SqliteTable {
                name: "jobs",
                ts_column: "finished_at",
                unit: TsUnit::Millis,
                extra_where: "AND finished_at IS NOT NULL",
                cleanup: &[],
            },
        ]),
    },
    Target {
        category: Category::Memories,
        rel: "memories",
        desc: "memories dir",
        kind: TargetKind::Files,
    },
    // --- logs ---
    Target {
        category: Category::Logs,
        rel: "logs_*.sqlite",
        desc: "logs database",
        kind: TargetKind::Sqlite(&[SqliteTable {
            name: "logs",
            ts_column: "ts",
            unit: TsUnit::Seconds,
            extra_where: "",
            cleanup: &[],
        }]),
    },
    Target {
        category: Category::Logs,
        rel: "state_*.sqlite",
        desc: "state database",
        kind: TargetKind::Sqlite(&[SqliteTable {
            name: "threads",
            ts_column: "updated_at_ms",
            unit: TsUnit::Millis,
            extra_where: "",
            // thread_dynamic_tools has ON DELETE CASCADE, but spawn edges don't.
            cleanup: &[
                "DELETE FROM thread_spawn_edges WHERE child_thread_id NOT IN (SELECT id FROM threads)",
                "DELETE FROM thread_spawn_edges WHERE parent_thread_id NOT IN (SELECT id FROM threads)",
            ],
        }]),
    },
    Target {
        category: Category::Logs,
        rel: "log",
        desc: "log directory",
        kind: TargetKind::Files,
    },
    Target {
        category: Category::Logs,
        rel: "shell_snapshots",
        desc: "shell snapshots",
        kind: TargetKind::Files,
    },
    Target {
        category: Category::Logs,
        rel: "cache",
        desc: "cache directory",
        kind: TargetKind::Files,
    },
    Target {
        category: Category::Logs,
        rel: ".tmp",
        desc: "temporary files",
        kind: TargetKind::Files,
    },
    // --- goals ---
    Target {
        category: Category::Goals,
        rel: "goals_*.sqlite",
        desc: "goals database",
        kind: TargetKind::Sqlite(&[SqliteTable {
            name: "thread_goals",
            ts_column: "updated_at_ms",
            unit: TsUnit::Millis,
            extra_where: "",
            cleanup: &[],
        }]),
    },
];

// ===========================================================================
// Conductor  —  dirs::data_dir()/com.conductor.app (macOS/Linux/Windows)
// ===========================================================================
// Pruned:    session_messages (SQLite row-level by created_at)
// Preserved: settings, sessions, workspaces, repos, attachments, etc.
// ===========================================================================
static CONDUCTOR_TARGETS: &[Target] = &[Target {
    category: Category::History,
    rel: "conductor.db",
    desc: "conversation messages",
    kind: TargetKind::Sqlite(&[SqliteTable {
        name: "session_messages",
        ts_column: "created_at",
        unit: TsUnit::Iso8601,
        extra_where: "",
        cleanup: &[],
    }]),
}];

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn resolve_paths_plain_exists() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("data.db");
        fs::write(&path, b"x").unwrap();

        let target = Target {
            category: Category::Logs,
            rel: "data.db",
            desc: "",
            kind: TargetKind::Files,
        };
        let resolved = target.resolve_paths(dir.path());
        assert_eq!(resolved, vec![path]);
    }

    #[test]
    fn resolve_paths_plain_missing() {
        let dir = TempDir::new().unwrap();
        let target = Target {
            category: Category::Logs,
            rel: "nonexistent.db",
            desc: "",
            kind: TargetKind::Files,
        };
        let resolved = target.resolve_paths(dir.path());
        assert!(resolved.is_empty());
    }

    #[test]
    fn resolve_paths_glob_matches_multiple() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("logs_1.sqlite"), b"a").unwrap();
        fs::write(dir.path().join("logs_2.sqlite"), b"b").unwrap();
        fs::write(dir.path().join("logs_3.sqlite"), b"c").unwrap();
        // Non-matching files.
        fs::write(dir.path().join("logs.sqlite"), b"d").unwrap();
        fs::write(dir.path().join("other.txt"), b"e").unwrap();

        let target = Target {
            category: Category::Logs,
            rel: "logs_*.sqlite",
            desc: "",
            kind: TargetKind::Files,
        };
        let resolved = target.resolve_paths(dir.path());
        assert_eq!(resolved.len(), 3);
        // Results are sorted.
        assert!(resolved.iter().all(|p| p.to_str().unwrap().contains("logs_")));
    }

    #[test]
    fn resolve_paths_glob_no_matches() {
        let dir = TempDir::new().unwrap();
        let target = Target {
            category: Category::Goals,
            rel: "goals_*.sqlite",
            desc: "",
            kind: TargetKind::Files,
        };
        let resolved = target.resolve_paths(dir.path());
        assert!(resolved.is_empty());
    }

    #[test]
    fn resolve_paths_glob_ignores_directories() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("logs_1.sqlite"), b"a").unwrap();
        // A directory that matches the glob pattern should be skipped.
        fs::create_dir(dir.path().join("logs_2.sqlite")).unwrap();

        let target = Target {
            category: Category::Logs,
            rel: "logs_*.sqlite",
            desc: "",
            kind: TargetKind::Files,
        };
        let resolved = target.resolve_paths(dir.path());
        assert_eq!(resolved.len(), 1);
        assert!(resolved[0].to_str().unwrap().contains("logs_1.sqlite"));
    }
}
