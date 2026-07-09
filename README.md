# agents-prune

Dead simple CLI to prune conversation history, memories, logs, and goals from **Claude Code**, **Codex**, and **Conductor**.

Self-detects `~/.claude`, `~/.codex`, and the Conductor data directory (e.g. `~/Library/Application Support/com.conductor.app` on macOS). By default keeps the last **7 days** of data and shows a dry-run overview — nothing is deleted until you confirm.

## Build

```sh
cargo build
```

For an optimized release build:

```sh
cargo build --release
```

## Test

```sh
cargo test
```

## Run

```sh
# From source (debug build)
cargo run -- [OPTIONS]

# From source (release build)
cargo run --release -- [OPTIONS]

# Installed binary
agents-prune [OPTIONS]
```

## Usage

```sh
# Dry-run overview + yes/no prompt (default: keep last 7 days)
cargo run

# Keep last 14 days
cargo run -- --keep-days 14

# Prune everything (no retention)
cargo run -- --keep-days 0

# List only, never delete
cargo run -- --dry-run

# Skip confirmation, prune immediately
cargo run -- --yes
```

## What it prunes

| Category | Claude (`~/.claude`) | Codex (`~/.codex`) | Conductor (`com.conductor.app`) |
|----------|---------------------|-------------------|--------------------------------|
| **history** | `projects/`, `history.jsonl`, `sessions/`, `session-env/`, `file-history/` | `sessions/`, `history.jsonl`, `history.json`, `session_index.jsonl`, `attachments/` | `conductor.db` (`session_messages` row-level) |
| **memories** | — | `memories_*.sqlite` (row-level), `memories/` | — |
| **logs** | `daemon.log`, `debug/`, `shell-snapshots/`, `jobs/`, `tasks/`, `backups/`, `paste-cache/`, `stats-cache.json` | `logs_*.sqlite` (row-level), `state_*.sqlite` (row-level), `log/`, `shell_snapshots/`, `cache/`, `.tmp/` | — |
| **goals** | — | `goals_*.sqlite` (row-level) | — |

### How it prunes

- **Files**: deleted by modification time — files newer than the retention window are kept.
- **SQLite databases**: old rows are `DELETE`d by timestamp column, then `VACUUM`ed to reclaim disk space. Recent rows are preserved.

### SQLite row-level pruning

| Database | Table | Timestamp column | Unit |
|----------|-------|-------------------|------|
| `logs_*.sqlite` | `logs` | `ts` | seconds |
| `state_*.sqlite` | `threads` | `updated_at_ms` | milliseconds |
| `goals_*.sqlite` | `thread_goals` | `updated_at_ms` | milliseconds |
| `memories_*.sqlite` | `stage1_outputs` | `source_updated_at` | milliseconds |
| `memories_*.sqlite` | `jobs` | `finished_at` | milliseconds |
| `conductor.db` | `session_messages` | `created_at` | ISO-8601 |

The `*` wildcard databases (e.g. `logs_2.sqlite`) use versioned filenames that vary per installation. The tool discovers all matching files at runtime via glob, so any version number is handled automatically.

## What it never touches

Configuration files are always preserved: `settings.json`, `CLAUDE.md`, `config.toml`, `config.json`, `auth.json`, `.credentials.json`, `AGENTS.md`, `instructions.md`, `hooks.json`, `installation_id`, `skills/`, `plugins/`, `rules/`, `daemon/`, plus Conductor settings, repos, workspaces, and session metadata.
