# specula

Lightweight local TUI mini-sentry written in Rust (`SQLite WAL` + `notify` + `blake3` + `ratatui`).

เฝ้าดูไฟล์ log แบบเรียลไทม์ (หรือรับ error ผ่าน HTTP ingest), จัดกลุ่ม error อัตโนมัติด้วย `blake3` fingerprint, รองรับ Source Map, แจ้งเตือนบนเดสก์ท็อป และเปิดดู/จัดการ issue ผ่าน Terminal UI

## ฟีเจอร์หลัก

- **Log file watcher** — ติดตามหลายไฟล์/glob แบบ incremental tail พร้อมจำ byte offset, จัดกลุ่ม multi-line stacktrace และรองรับ log rotation
- **Deduplication & Regression tracking** — สร้าง fingerprint ด้วย `blake3` และแจ้งเตือนใหม่เมื่อ issue ที่เคย `resolved` กลับมาเกิดซ้ำ
- **HTTP Ingest server** — รับ error JSON ผ่าน `POST /ingest` พร้อม auth, CORS, breadcrumbs (สูงสุด 20 รายการ / 4 KB) และ source map resolution
- **Source Map resolution** — แปลงตำแหน่งไฟล์ minified JS/TS เป็น source จริงผ่านไฟล์ `.map` ในเครื่องแบบ on-demand
- **Desktop notifications** — แจ้งเตือนพร้อม cooldown และรวมกลุ่มเมื่อเกิด burst (รันผ่าน helper process `specula notify`)
- **Terminal UI** — ค้นหา, กรองตามสถานะ/โปรเจกต์, ดู stacktrace, คลิกเมาส์ได้, และเปิดไฟล์ใน VS Code (`code --goto`) หรือ Notepad (Windows)
- **Auto-prune** — ลบ event เก่าและ resolved issue อัตโนมัติเพื่อให้ SQLite DB มีขนาดกะทัดรัด

## การติดตั้ง / Build

ต้องมี Rust toolchain (edition 2021):

```bash
git clone https://github.com/3071m/specula.git
cd specula
cargo build --release
```

ไบนารีจะอยู่ที่:
- Windows: `target\release\specula.exe`
- Linux/macOS: `target/release/specula`

## เริ่มต้นใช้งานอย่างรวดเร็ว

```bash
# 1) สร้างไฟล์ config เริ่มต้น (./specula.toml)
specula init

# 2) เริ่มเฝ้าดู log (อ่านจาก ./specula.toml หรือ ~/.specula/config.toml)
specula watch

# หรือระบุไฟล์/glob โดยตรงโดยไม่ต้องใช้ config
specula watch "./logs/*.log" --project api --owner backend

# 3) เปิด Terminal UI (อีก terminal หนึ่ง)
specula ui
```

## คำสั่ง CLI

| คำสั่ง | คำอธิบาย |
| --- | --- |
| `specula init [--path <FILE>] [--force]` | สร้างไฟล์คอนฟิกเริ่มต้น (ค่าเริ่มต้น `./specula.toml`) |
| `specula watch [PATHS...] [OPTIONS]` | เฝ้าดูไฟล์ log หรือ glob ใน background และเปิด HTTP ingest ได้ |
| `specula ui [--config <FILE>] [--db <FILE>]` | เปิด interactive Terminal UI |
| `specula list [--config <FILE>] [--db <FILE>] [--project <NAME>] [--status open\|resolved\|all] [--limit 50]` | แสดงรายการ issue ใน terminal |
| `specula resolve <FINGERPRINT> [--config <FILE>] [--db <FILE>]` | ตั้งสถานะ issue เป็น `resolved` (รองรับ fingerprint แบบ prefix) |
| `specula prune [--config <FILE>] [--db <FILE>] [--days <N>] [--resolved-days <N>] [--max-per-issue <N>] [--vacuum]` | ลบ event เก่า/ส่วนเกิน และ resolved issue ที่หมดอายุ |

### Options ของ `specula watch`

- `--config <FILE>` — ระบุไฟล์คอนฟิกเอง
- `--project <NAME>` — ชื่อโปรเจกต์เมื่อส่ง `[PATHS...]` โดยตรง
- `--owner <NAME>` — ชื่อ owner เมื่อส่ง `[PATHS...]` โดยตรง
- `--db <FILE>` — path ของไฟล์ SQLite DB
- `--cooldown-ms <MS>` — ระยะเวลารอระหว่างการแจ้งเตือน (ms)
- `--no-notify` — ปิด desktop notification
- `--from-start` — อ่านไฟล์ตั้งแต่ byte 0 หากยังไม่เคยบันทึก offset
- `--ingest <ADDR>` — เปิด HTTP ingest server เช่น `127.0.0.1:4319`

## การตั้งค่า (`specula.toml`)

ลำดับการค้นหาไฟล์คอนฟิก:
1. `--config <FILE>` (ถ้าระบุ)
2. `./specula.toml`
3. `~/.specula/config.toml` (Windows: `%USERPROFILE%\.specula\config.toml`)

ค่าเริ่มต้นของฐานข้อมูล: `~/.specula/specula.db`

### ตัวอย่าง `specula.toml`

```toml
# db = "C:/Users/you/.specula/specula.db"
cooldown_ms = 2500
notify = true

# HTTP Ingest (ไม่ใส่ = ปิด)
ingest_addr = "127.0.0.1:4319"
ingest_token = "change-me"

# Retention / Auto-prune
retention_days = 30
prune_resolved_days = 14
max_events_per_issue = 200
prune_interval_hours = 6

# โฟลเดอร์เก็บไฟล์ .map (global)
source_map_dirs = ["./dist"]

# Regex ที่จะถูกตัดทิ้งก่อนเขียนลง SQLite (global)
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

เปิดใช้งานโดยตั้ง `ingest_addr` ใน `specula.toml` หรือส่ง `--ingest 127.0.0.1:4319` ให้ `specula watch`

- `GET /health` — ตรวจสอบสถานะ (`200 OK` → `{"ok":true}`)
- `POST /ingest` — ส่ง error เข้า `specula` (`202 Accepted` → `{"ok":true}`)
- `OPTIONS *` — รองรับ CORS preflight (`204 No Content`)

### Authentication

หากกำหนด `ingest_token` ใน config ต้องส่ง token ผ่าน header อย่างใดอย่างหนึ่ง:
- `X-Specula-Token: <token>`
- `Authorization: Bearer <token>`

### Payload JSON

| ฟิลด์ | ประเภท | หมายเหตุ |
| --- | --- | --- |
| `message` (หรือ `msg`) | string | **จำเป็น** |
| `project` | string | ค่าเริ่มต้น `"default"` |
| `owner` | string | ตัวเลือก |
| `level` | string | ค่าเริ่มต้น `"ERROR"` (แปลงเป็นตัวพิมพ์ใหญ่) |
| `location` | string | ถ้าไม่ส่งจะดึงจาก `stack` หรือ `message` |
| `stack` | string | สูงสุด 8 KB |
| `source` | string | ค่าเริ่มต้น `"http"` |
| `trace_id` | string | ตัวเลือก |
| `duration_ms` | number | ตัวเลือก |
| `breadcrumbs` | array | `[{ "ts", "type", "msg" }]` เก็บสูงสุด 20 รายการ / 4 KB |
| `ts` | string | RFC 3339 (ถ้าไม่ส่งใช้เวลาปัจจุบัน) |

ขีดจำกัด request body: **64 KB**

### ตัวอย่าง `curl`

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

## ปุ่มควบคุมใน Terminal UI (`specula ui`)

รองรับทั้งคีย์บอร์ดและคลิกเมาส์ที่แถวตาราง/แถบด้านล่าง

| ปุ่ม | หน้าหลัก | หน้ารายละเอียด |
| --- | --- | --- |
| `↑` / `↓` | เลื่อนเลือก issue | เลื่อนอ่านรายละเอียด |
| `Enter` / `d` | เปิดหน้ารายละเอียด | - |
| `o` | เปิดไฟล์ใน VS Code / Notepad | เปิดไฟล์ log |
| `r` | สลับ `open` / `resolved` | สลับ `open` / `resolved` |
| `f` | เปลี่ยนตัวกรองสถานะ (`open` / `resolved` / `all`) | - |
| `p` | สลับโปรเจกต์ | - |
| `/` | เข้าโหมดค้นหา | - |
| `Esc` / `q` | ออก (`q`) | กลับหน้าหลัก (`Esc` / `d` / `q`) |

## การทดสอบ

```bash
cargo test
```
