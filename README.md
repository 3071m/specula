# specula

Lightweight local TUI mini-sentry written in Rust (`SQLite WAL` + `notify` + `blake3` + `ratatui`).

Watch log files in real time (or ingest errors over HTTP), deduplicate issues with `blake3` fingerprints, resolve source maps on demand, send desktop notifications, and inspect/manage issues in a fast Terminal UI.

## Features

- **Log file watcher** — Incrementally tails multiple files or globs with persisted byte offsets, groups multi-line stack traces, and handles log rotation.
- **Deduplication & regression tracking** — Computes `blake3` fingerprints per issue and re-alerts when a previously `resolved` issue recurs.
- **HTTP ingest server** — Accepts JSON errors via `POST /ingest` with optional token auth, CORS, breadcrumbs (up to 20 items / 4 KB), and source map resolution.
- **Source map resolution** — Resolves minified JS/TS locations back to original sources using local `.map` files on demand.
- **Desktop notifications** — Coalesces bursts with a configurable cooldown (dispatched via a short-lived `specula notify` helper process).
- **Terminal UI** — Search, filter by status/project, inspect stack traces, click rows/footer actions with the mouse, and jump to the source/log file in VS Code (`code --goto`) or Notepad (Windows).
- **Auto-prune** — Periodically removes old events, excess events per issue, and stale resolved issues to keep SQLite compact.

## Installation / Build

Requires a Rust toolchain (edition 2021):

```bash
git clone https://github.com/3071m/specula.git
cd specula
cargo build --release
```

Binary output:
- Windows: `target\release\specula.exe`
- Linux/macOS: `target/release/specula`

## Quick Start

```bash
# 1) Create a starter config file (./specula.toml)
specula init

# 2) Start watching logs (reads ./specula.toml or ~/.specula/config.toml)
specula watch

# Or watch file paths/globs directly without a config file
specula watch "./logs/*.log" --project api --owner backend

# 3) Open the interactive Terminal UI (in another terminal)
specula ui
```

## CLI Reference

| Command | Description |
| --- | --- |
| `specula init [--path <FILE>] [--force]` | Create a starter config file (defaults to `./specula.toml`) |
| `specula watch [PATHS...] [OPTIONS]` | Watch log files or globs in the background and optionally run HTTP ingest |
| `specula ui [--config <FILE>] [--db <FILE>]` | Open the interactive Terminal UI |
| `specula list [--config <FILE>] [--db <FILE>] [--project <NAME>] [--status open\|resolved\|all] [--limit 50]` | List stored issues in the terminal |
| `specula resolve <FINGERPRINT> [--config <FILE>] [--db <FILE>]` | Mark an issue as `resolved` (accepts full fingerprint or prefix) |
| `specula prune [--config <FILE>] [--db <FILE>] [--days <N>] [--resolved-days <N>] [--max-per-issue <N>] [--vacuum]` | Delete old/excess events and stale resolved issues |

### `specula watch` Options

- `--config <FILE>` — Explicit config file path
- `--project <NAME>` — Project tag when passing positional `[PATHS...]`
- `--owner <NAME>` — Owner tag when passing positional `[PATHS...]`
- `--db <FILE>` — SQLite DB path override
- `--cooldown-ms <MS>` — Desktop notification cooldown in milliseconds
- `--no-notify` — Disable desktop notifications
- `--from-start` — Read files from byte 0 when no saved offset exists
- `--ingest <ADDR>` — Bind HTTP ingest server (e.g. `127.0.0.1:4319`)

## Configuration (`specula.toml`)

Config lookup precedence:
1. `--config <FILE>` (if provided)
2. `./specula.toml`
3. `~/.specula/config.toml` (Windows: `%USERPROFILE%\.specula\config.toml`)

Default SQLite database path: `~/.specula/specula.db`

### Example `specula.toml`

```toml
# db = "C:/Users/you/.specula/specula.db"
cooldown_ms = 2500
notify = true

# HTTP ingest (omit to disable)
ingest_addr = "127.0.0.1:4319"
ingest_token = "change-me"

# Retention / auto-prune
retention_days = 30
prune_resolved_days = 14
max_events_per_issue = 200
prune_interval_hours = 6

# Global directories containing `.map` files
source_map_dirs = ["./dist"]

# Global regex patterns dropped before writing to SQLite
ignore_patterns = [
    "(?i)healthcheck",
    "(?i)favicon\\.ico",
]

[[projects]]
name = "api"
owner = "backend"
paths = ["./logs/api*.log"]
ignore_patterns = []
source_map_dirs = []
```

## HTTP Ingest API

Enabled by setting `ingest_addr` in `specula.toml` or passing `--ingest 127.0.0.1:4319` to `specula watch`.

- `GET /health` — Health check (`200 OK` → `{"ok":true}`)
- `POST /ingest` — Ingest an error event (`202 Accepted` → `{"ok":true}`)
- `OPTIONS *` — CORS preflight (`204 No Content`)

### Authentication

If `ingest_token` is set, include it via either header:
- `X-Specula-Token: <token>`
- `Authorization: Bearer <token>`

### JSON Payload

| Field | Type | Notes |
| --- | --- | --- |
| `message` (or `msg`) | string | **Required** |
| `project` | string | Defaults to `"default"` |
| `owner` | string | Optional |
| `level` | string | Defaults to `"ERROR"` (uppercased) |
| `location` | string | Extracted from `stack` or `message` when omitted |
| `stack` | string | Truncated to 8 KB |
| `source` | string | Defaults to `"http"` |
| `trace_id` | string | Optional |
| `duration_ms` | number | Optional |
| `breadcrumbs` | array | `[{ "ts", "type", "msg" }]`, capped at 20 items / 4 KB |
| `ts` | string | RFC 3339 timestamp (defaults to current UTC time) |

Maximum request body size: **64 KB**.

### Example `curl`

```bash
curl -X POST http://127.0.0.1:4319/ingest \
  -H "Content-Type: application/json" \
  -H "X-Specula-Token: change-me" \
  -d '{
    "project": "api",
    "owner": "backend",
    "level": "ERROR",
    "message": "Database connection timeout",
    "stack": "at connect (src/db.ts:42:11)",
    "breadcrumbs": [
      { "type": "http", "msg": "POST /orders" }
    ]
  }'
```

## Terminal UI Controls (`specula ui`)

Supports both keyboard shortcuts and mouse clicks on table rows and footer actions.

| Key | List View | Detail View |
| --- | --- | --- |
| `↑` / `↓` | Move selection | Scroll detail view |
| `Enter` / `d` | Open detail view | - |
| `o` | Open file in VS Code / Notepad | Open log file |
| `r` | Toggle `open` / `resolved` | Toggle `open` / `resolved` |
| `f` | Cycle status filter (`open` / `resolved` / `all`) | - |
| `p` | Cycle project filter | - |
| `/` | Enter search mode | - |
| `Esc` / `q` | Quit (`q`) | Back to list (`Esc` / `d` / `q`) |

## Testing

```bash
cargo test
```
