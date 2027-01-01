# hrs

Lightweight local TUI mini-sentry written in Rust (`SQLite WAL` + `notify` + `blake3` + `ratatui`).

Watch log files in real time (or ingest errors over HTTP), deduplicate issues with `blake3` fingerprints, resolve source maps on demand, send desktop notifications, and inspect/manage issues in a fast Terminal UI.

## Features

- **Log file watcher** — Incrementally tails multiple files or globs with persisted byte offsets, groups multi-line stack traces, and handles log rotation.
- **Deduplication & regression tracking** — Computes `blake3` fingerprints per issue and re-alerts when a previously `resolved` issue recurs.
- **HTTP ingest server** — Accepts JSON errors via `POST /ingest` with optional token auth, CORS, breadcrumbs (up to 20 items / 4 KB), and source map resolution.
- **Source map resolution** — Resolves minified JS/TS locations back to original sources using local `.map` files on demand.
- **Desktop notifications** — Coalesces bursts with a configurable cooldown (dispatched via a short-lived `hrs notify` helper process).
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
- Windows: `target\release\hrs.exe`
- Linux/macOS: `target/release/hrs`

## Quick Start

```bash
# 1) Create a starter config file (./hrs.toml)
hrs init

# 2) Start watcher + ingest + Terminal UI together in a single window
hrs

# Or open UI with an explicit config/DB (add --no-watch for UI only)
hrs ui --config ./hrs.toml

# Or run the background watcher alone without the UI
hrs watch

# Or watch file paths/globs directly without a config file
hrs watch "./logs/*.log" --project api --owner backend
```

## CLI Reference

| Command | Description |
| --- | --- |
| `hrs` | Run the background watcher/ingest and Terminal UI together in one window |
| `hrs init [--path <FILE>] [--force]` | Create a starter config file (defaults to `./hrs.toml`) |
| `hrs watch [PATHS...] [OPTIONS]` | Watch log files or globs in the background and optionally run HTTP ingest |
| `hrs ui [--config <FILE>] [--db <FILE>] [--no-watch]` | Open the interactive Terminal UI (starts watcher automatically unless `--no-watch`) |
| `hrs list [--config <FILE>] [--db <FILE>] [--project <NAME>] [--status open\|resolved\|all] [--limit 50]` | List stored issues in the terminal |
| `hrs resolve <FINGERPRINT> [--config <FILE>] [--db <FILE>]` | Mark an issue as `resolved` (accepts full fingerprint or prefix) |
| `hrs prune [--config <FILE>] [--db <FILE>] [--days <N>] [--resolved-days <N>] [--max-per-issue <N>] [--vacuum]` | Delete old/excess events and stale resolved issues |

### `hrs watch` Options

- `--config <FILE>` — Explicit config file path
- `--project <NAME>` — Project tag when passing positional `[PATHS...]`
- `--owner <NAME>` — Owner tag when passing positional `[PATHS...]`
- `--db <FILE>` — SQLite DB path override
- `--cooldown-ms <MS>` — Desktop notification cooldown in milliseconds
- `--no-notify` — Disable desktop notifications
- `--from-start` — Read files from byte 0 when no saved offset exists
- `--ingest <ADDR>` — Bind HTTP ingest server (e.g. `127.0.0.1:4319`)

## Configuration (`hrs.toml`)

Config lookup precedence:
1. `--config <FILE>` (if provided)
2. `./hrs.toml`
3. `~/.hrs/config.toml` (Windows: `%USERPROFILE%\.hrs\config.toml`)

Default SQLite database path: `~/.hrs/hrs.db`

### Example `hrs.toml`

```toml
# db = "C:/Users/you/.hrs/hrs.db"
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

Enabled by setting `ingest_addr` in `hrs.toml` or passing `--ingest 127.0.0.1:4319` to `hrs watch`.

- `GET /health` — Health check (`200 OK` → `{"ok":true}`)
- `POST /ingest` — Ingest an error event (`202 Accepted` → `{"ok":true}`)
- `OPTIONS *` — CORS preflight (`204 No Content`)

### Authentication

If `ingest_token` is set, include it via either header:
- `X-Hrs-Token: <token>`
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
  -H "X-Hrs-Token: change-me" \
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

## Terminal UI Controls (`hrs ui`)

Supports both keyboard shortcuts and mouse clicks on table rows and footer actions.

| Key | List View | Detail View |
| --- | --- | --- |
| `↑` / `↓` (`j` / `k`) | Move selection | Scroll detail view |
| `PgUp` / `PgDn` | Jump 10 rows | Scroll 10 lines |
| `g` / `Home`, `G` / `End` | Jump to top / bottom | Scroll to top / bottom |
| `Enter` / `d` | Open detail view | Back to list |
| `c` | Copy AI context (Markdown + code snippets) | Copy AI context |
| `y` | Copy issue fingerprint | Copy issue fingerprint |
| `o` | Open resolved source file (fallback: log) | Open resolved source file (fallback: log) |
| `O` (`Shift+O`) | Open log file directly | Open log file directly |
| `r` | Toggle `open` / `resolved` | Toggle `open` / `resolved` |
| `R` (`Shift+R`) | Force refresh from SQLite | Force refresh from SQLite |
| `f` / `p` | Cycle status / project filter | - |
| `/` / `x` | Enter search / clear search query | - |
| `?` | Toggle keyboard shortcuts help overlay | Toggle help overlay |
| `Esc` / `q` | Quit (`q`) | Back to list (`Esc` / `d` / `q`) |

## Testing

```bash
cargo test
```
