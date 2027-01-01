use crate::parser::ParsedEvent;
use anyhow::{Context, Result};
use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct IssueRow {
    pub fingerprint: String,
    pub project: String,
    pub owner: String,
    pub level: String,
    pub title: String,
    #[allow(dead_code)]
    pub normalized_msg: String,
    pub sample_raw: String,
    pub source_file: String,
    pub log_path: String,
    pub log_line: i64,
    pub location: String,
    pub stacktrace: String,
    pub trace_id: String,
    pub duration_ms: i64,
    pub breadcrumbs_json: String,
    pub count: i64,
    pub status: String,
    pub first_seen: String,
    pub last_seen: String,
}

#[derive(Debug, Clone)]
pub struct EventRow {
    pub raw_line: String,
    pub source_file: String,
    pub log_line: i64,
    pub location: String,
    #[allow(dead_code)]
    pub stacktrace: String,
    pub trace_id: String,
    pub duration_ms: i64,
    pub ts: String,
}

#[derive(Debug, Clone, Copy)]
pub struct RetentionPolicy {
    pub retention_days: u64,
    pub prune_resolved_days: u64,
    pub max_events_per_issue: usize,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self {
            retention_days: 30,
            prune_resolved_days: 14,
            max_events_per_issue: 200,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct PruneStats {
    pub deleted_old_events: usize,
    pub deleted_excess_events: usize,
    pub deleted_resolved_issues: usize,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct FileOffset {
    pub byte_offset: u64,
    pub line_number: u64,
}

#[derive(Debug, Clone)]
pub enum IssueAlert {
    NewIssue {
        project: String,
        owner: String,
        level: String,
        title: String,
    },
    Regressed {
        project: String,
        owner: String,
        level: String,
        title: String,
    },
}

#[derive(Debug, Default)]
pub struct BatchOutcome {
    pub alerts: Vec<IssueAlert>,
    pub processed: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusFilter {
    All,
    Open,
    Resolved,
}

impl StatusFilter {
    pub fn as_str(self) -> &'static str {
        match self {
            StatusFilter::All => "all",
            StatusFilter::Open => "open",
            StatusFilter::Resolved => "resolved",
        }
    }

    pub fn next(self) -> Self {
        match self {
            StatusFilter::All => StatusFilter::Open,
            StatusFilter::Open => StatusFilter::Resolved,
            StatusFilter::Resolved => StatusFilter::All,
        }
    }
}

pub struct Database {
    conn: Connection,
}

impl Database {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("failed to create DB dir {}", parent.display()))?;
            }
        }
        let conn = Connection::open(path)
            .with_context(|| format!("failed to open SQLite DB {}", path.display()))?;
        Self::init_conn(conn)
    }

    #[cfg(test)]
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        Self::init_conn(conn)
    }

    fn init_conn(conn: Connection) -> Result<Self> {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA busy_timeout = 5000;
             PRAGMA foreign_keys = ON;
             PRAGMA cache_size = -2048;
             PRAGMA mmap_size = 0;
             PRAGMA temp_store = FILE;

             CREATE TABLE IF NOT EXISTS issues (
                 fingerprint TEXT PRIMARY KEY,
                 project TEXT NOT NULL DEFAULT 'default',
                 owner TEXT NOT NULL DEFAULT '',
                 level TEXT NOT NULL,
                 title TEXT NOT NULL,
                 normalized_msg TEXT NOT NULL,
                 sample_raw TEXT NOT NULL,
                 source_file TEXT NOT NULL,
                 log_path TEXT NOT NULL DEFAULT '',
                 log_line INTEGER NOT NULL DEFAULT 0,
                 location TEXT NOT NULL DEFAULT '',
                 stacktrace TEXT NOT NULL DEFAULT '',
                 count INTEGER NOT NULL DEFAULT 1,
                 status TEXT NOT NULL DEFAULT 'open'
                     CHECK(status IN ('open', 'resolved', 'ignored')),
                 first_seen TEXT NOT NULL,
                 last_seen TEXT NOT NULL
             );

             CREATE TABLE IF NOT EXISTS events (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 fingerprint TEXT NOT NULL REFERENCES issues(fingerprint) ON DELETE CASCADE,
                 project TEXT NOT NULL DEFAULT 'default',
                 owner TEXT NOT NULL DEFAULT '',
                 raw_line TEXT NOT NULL,
                 source_file TEXT NOT NULL,
                 log_line INTEGER NOT NULL DEFAULT 0,
                 location TEXT NOT NULL DEFAULT '',
                 stacktrace TEXT NOT NULL DEFAULT '',
                 ts TEXT NOT NULL
             );

             CREATE INDEX IF NOT EXISTS idx_events_fp_id ON events(fingerprint, id DESC);
             CREATE INDEX IF NOT EXISTS idx_issues_status_last ON issues(status, last_seen DESC);

             CREATE TABLE IF NOT EXISTS file_offsets (
                 path TEXT PRIMARY KEY,
                 byte_offset INTEGER NOT NULL,
                 line_number INTEGER NOT NULL DEFAULT 0,
                 updated_at TEXT NOT NULL
             );",
        )?;

        // Safe migrations for existing DBs
        Self::ensure_column(&conn, "issues", "project", "TEXT NOT NULL DEFAULT 'default'")?;
        Self::ensure_column(&conn, "issues", "owner", "TEXT NOT NULL DEFAULT ''")?;
        Self::ensure_column(&conn, "issues", "log_path", "TEXT NOT NULL DEFAULT ''")?;
        Self::ensure_column(&conn, "issues", "log_line", "INTEGER NOT NULL DEFAULT 0")?;
        Self::ensure_column(&conn, "issues", "location", "TEXT NOT NULL DEFAULT ''")?;
        Self::ensure_column(&conn, "issues", "stacktrace", "TEXT NOT NULL DEFAULT ''")?;
        Self::ensure_column(&conn, "issues", "trace_id", "TEXT NOT NULL DEFAULT ''")?;
        Self::ensure_column(&conn, "issues", "duration_ms", "INTEGER NOT NULL DEFAULT 0")?;
        Self::ensure_column(&conn, "issues", "breadcrumbs_json", "TEXT NOT NULL DEFAULT ''")?;

        Self::ensure_column(&conn, "events", "project", "TEXT NOT NULL DEFAULT 'default'")?;
        Self::ensure_column(&conn, "events", "owner", "TEXT NOT NULL DEFAULT ''")?;
        Self::ensure_column(&conn, "events", "log_line", "INTEGER NOT NULL DEFAULT 0")?;
        Self::ensure_column(&conn, "events", "location", "TEXT NOT NULL DEFAULT ''")?;
        Self::ensure_column(&conn, "events", "stacktrace", "TEXT NOT NULL DEFAULT ''")?;
        Self::ensure_column(&conn, "events", "trace_id", "TEXT NOT NULL DEFAULT ''")?;
        Self::ensure_column(&conn, "events", "duration_ms", "INTEGER NOT NULL DEFAULT 0")?;
        Self::ensure_column(&conn, "events", "breadcrumbs_json", "TEXT NOT NULL DEFAULT ''")?;

        Self::ensure_column(
            &conn,
            "file_offsets",
            "line_number",
            "INTEGER NOT NULL DEFAULT 0",
        )?;

        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_issues_project_status_last
             ON issues(project, status, last_seen DESC);",
        )?;

        Ok(Self { conn })
    }

    fn ensure_column(conn: &Connection, table: &str, col: &str, decl: &str) -> Result<()> {
        let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
        let exists = stmt
            .query_map([], |row| row.get::<_, String>(1))?
            .filter_map(|r| r.ok())
            .any(|name| name == col);
        if !exists {
            conn.execute(&format!("ALTER TABLE {table} ADD COLUMN {col} {decl}"), [])?;
        }
        Ok(())
    }

    pub fn load_offsets(&self) -> Result<HashMap<PathBuf, FileOffset>> {
        let mut stmt = self
            .conn
            .prepare("SELECT path, byte_offset, line_number FROM file_offsets")?;
        let rows = stmt.query_map([], |row| {
            let p: String = row.get(0)?;
            let off: i64 = row.get(1)?;
            let line: i64 = row.get(2)?;
            Ok((
                PathBuf::from(p),
                FileOffset {
                    byte_offset: off.max(0) as u64,
                    line_number: line.max(0) as u64,
                },
            ))
        })?;
        let mut map = HashMap::new();
        for item in rows {
            let (p, off) = item?;
            map.insert(p, off);
        }
        Ok(map)
    }

    pub fn list_projects(&self) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT DISTINCT project FROM issues ORDER BY project ASC")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Commits all events and updated file offsets in a single SQLite transaction.
    pub fn record_batch(
        &mut self,
        events: &[ParsedEvent],
        offsets: &[(PathBuf, FileOffset)],
    ) -> Result<BatchOutcome> {
        let now = Utc::now().to_rfc3339();
        let tx = self.conn.transaction()?;
        let mut outcome = BatchOutcome::default();

        {
            let mut select_status =
                tx.prepare_cached("SELECT status FROM issues WHERE fingerprint = ?1")?;
            let mut insert_issue = tx.prepare_cached(
                "INSERT INTO issues
                 (fingerprint, project, owner, level, title, normalized_msg, sample_raw, source_file, log_path, log_line, location, stacktrace, trace_id, duration_ms, breadcrumbs_json, count, status, first_seen, last_seen)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, 1, 'open', ?16, ?17)",
            )?;
            let mut update_issue = tx.prepare_cached(
                "UPDATE issues
                 SET count = count + 1,
                     status = CASE WHEN status = 'resolved' THEN 'open' ELSE status END,
                     owner = CASE WHEN ?9 != '' THEN ?9 ELSE owner END,
                     sample_raw = ?2,
                     source_file = ?3,
                     log_path = CASE WHEN ?4 != '' THEN ?4 ELSE log_path END,
                     log_line = CASE WHEN ?5 > 0 THEN ?5 ELSE log_line END,
                     location = CASE WHEN ?6 != '' THEN ?6 ELSE location END,
                     stacktrace = CASE WHEN ?7 != '' THEN ?7 ELSE stacktrace END,
                     trace_id = CASE WHEN ?10 != '' THEN ?10 ELSE trace_id END,
                     duration_ms = CASE WHEN ?11 > 0 THEN ?11 ELSE duration_ms END,
                     breadcrumbs_json = CASE WHEN ?12 != '' THEN ?12 ELSE breadcrumbs_json END,
                     last_seen = ?8
                 WHERE fingerprint = ?1",
            )?;
            let mut insert_event = tx.prepare_cached(
                "INSERT INTO events (fingerprint, project, owner, raw_line, source_file, log_line, location, stacktrace, trace_id, duration_ms, breadcrumbs_json, ts)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            )?;

            for ev in events {
                let existing_status: Option<String> = select_status
                    .query_row(params![ev.fingerprint], |r| r.get(0))
                    .optional()?;

                match existing_status.as_deref() {
                    None => {
                        insert_issue.execute(params![
                            ev.fingerprint,
                            ev.project,
                            ev.owner,
                            ev.level,
                            ev.title,
                            ev.normalized_msg,
                            ev.raw_line,
                            ev.source_file,
                            ev.log_path,
                            ev.log_line as i64,
                            ev.location,
                            ev.stacktrace,
                            ev.trace_id,
                            ev.duration_ms as i64,
                            ev.breadcrumbs_json,
                            ev.ts,
                            ev.ts,
                        ])?;
                        outcome.alerts.push(IssueAlert::NewIssue {
                            project: ev.project.clone(),
                            owner: ev.owner.clone(),
                            level: ev.level.clone(),
                            title: ev.title.clone(),
                        });
                    }
                    Some("resolved") => {
                        update_issue.execute(params![
                            ev.fingerprint,
                            ev.raw_line,
                            ev.source_file,
                            ev.log_path,
                            ev.log_line as i64,
                            ev.location,
                            ev.stacktrace,
                            ev.ts,
                            ev.owner,
                            ev.trace_id,
                            ev.duration_ms as i64,
                            ev.breadcrumbs_json,
                        ])?;
                        outcome.alerts.push(IssueAlert::Regressed {
                            project: ev.project.clone(),
                            owner: ev.owner.clone(),
                            level: ev.level.clone(),
                            title: ev.title.clone(),
                        });
                    }
                    Some(_) => {
                        update_issue.execute(params![
                            ev.fingerprint,
                            ev.raw_line,
                            ev.source_file,
                            ev.log_path,
                            ev.log_line as i64,
                            ev.location,
                            ev.stacktrace,
                            ev.ts,
                            ev.owner,
                            ev.trace_id,
                            ev.duration_ms as i64,
                            ev.breadcrumbs_json,
                        ])?;
                    }
                }

                insert_event.execute(params![
                    ev.fingerprint,
                    ev.project,
                    ev.owner,
                    ev.raw_line,
                    ev.source_file,
                    ev.log_line as i64,
                    ev.location,
                    ev.stacktrace,
                    ev.trace_id,
                    ev.duration_ms as i64,
                    ev.breadcrumbs_json,
                    ev.ts,
                ])?;
                outcome.processed += 1;
            }
        }

        if !offsets.is_empty() {
            let mut upsert_offset = tx.prepare_cached(
                "INSERT INTO file_offsets (path, byte_offset, line_number, updated_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(path) DO UPDATE SET
                     byte_offset = excluded.byte_offset,
                     line_number = excluded.line_number,
                     updated_at = excluded.updated_at",
            )?;
            for (path, off) in offsets {
                upsert_offset.execute(params![
                    path.to_string_lossy().as_ref(),
                    off.byte_offset as i64,
                    off.line_number as i64,
                    now,
                ])?;
            }
        }

        tx.commit()?;
        Ok(outcome)
    }

    pub fn list_issues(
        &self,
        filter: StatusFilter,
        project: Option<&str>,
        query: &str,
        limit: usize,
    ) -> Result<Vec<IssueRow>> {
        let mut sql = String::from(
            "SELECT fingerprint, project, owner, level, title, normalized_msg, sample_raw, source_file, log_path, log_line, location, stacktrace, trace_id, duration_ms, breadcrumbs_json, count, status, first_seen, last_seen
             FROM issues WHERE 1=1",
        );
        let mut bind: Vec<String> = Vec::new();

        if filter == StatusFilter::Open {
            sql.push_str(" AND status = 'open'");
        } else if filter == StatusFilter::Resolved {
            sql.push_str(" AND status = 'resolved'");
        }
        if let Some(proj) = project.map(str::trim).filter(|s| !s.is_empty()) {
            bind.push(proj.to_string());
            sql.push_str(&format!(" AND project = ?{}", bind.len()));
        }
        let q = query.trim().to_ascii_lowercase();
        if !q.is_empty() {
            bind.push(format!("%{q}%"));
            let idx = bind.len();
            sql.push_str(&format!(
                " AND (LOWER(title) LIKE ?{idx} OR LOWER(location) LIKE ?{idx} OR LOWER(source_file) LIKE ?{idx} OR LOWER(project) LIKE ?{idx} OR LOWER(owner) LIKE ?{idx} OR LOWER(fingerprint) LIKE ?{idx})"
            ));
        }
        sql.push_str(" ORDER BY last_seen DESC LIMIT ");
        sql.push_str(&limit.max(1).to_string());

        let mut stmt = self.conn.prepare(&sql)?;
        let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<IssueRow> {
            Ok(IssueRow {
                fingerprint: row.get(0)?,
                project: row.get(1)?,
                owner: row.get(2)?,
                level: row.get(3)?,
                title: row.get(4)?,
                normalized_msg: row.get(5)?,
                sample_raw: row.get(6)?,
                source_file: row.get(7)?,
                log_path: row.get(8)?,
                log_line: row.get(9)?,
                location: row.get(10)?,
                stacktrace: row.get(11)?,
                trace_id: row.get(12)?,
                duration_ms: row.get(13)?,
                breadcrumbs_json: row.get(14)?,
                count: row.get(15)?,
                status: row.get(16)?,
                first_seen: row.get(17)?,
                last_seen: row.get(18)?,
            })
        };

        let mut out = Vec::new();
        let params_refs: Vec<&dyn rusqlite::ToSql> =
            bind.iter().map(|s| s as &dyn rusqlite::ToSql).collect();
        for row in stmt.query_map(params_refs.as_slice(), map_row)? {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn get_events(&self, fingerprint: &str, limit: usize) -> Result<Vec<EventRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT raw_line, source_file, log_line, location, stacktrace, trace_id, duration_ms, ts
             FROM events
             WHERE fingerprint = ?1
             ORDER BY id DESC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![fingerprint, limit as i64], |row| {
            Ok(EventRow {
                raw_line: row.get(0)?,
                source_file: row.get(1)?,
                log_line: row.get(2)?,
                location: row.get(3)?,
                stacktrace: row.get(4)?,
                trace_id: row.get(5)?,
                duration_ms: row.get(6)?,
                ts: row.get(7)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Removes old events, caps events per issue, and deletes stale resolved issues.
    pub fn prune(&mut self, policy: &RetentionPolicy, force_vacuum: bool) -> Result<PruneStats> {
        let now = Utc::now();
        let events_cutoff = (now - chrono::Duration::days(policy.retention_days as i64)).to_rfc3339();
        let resolved_cutoff =
            (now - chrono::Duration::days(policy.prune_resolved_days as i64)).to_rfc3339();
        let tx = self.conn.transaction()?;
        let mut stats = PruneStats::default();

        stats.deleted_old_events =
            tx.execute("DELETE FROM events WHERE ts < ?1", params![events_cutoff])?;

        if policy.max_events_per_issue > 0 {
            let cap = policy.max_events_per_issue as i64;
            stats.deleted_excess_events = tx.execute(
                "DELETE FROM events
                 WHERE id NOT IN (
                     SELECT id FROM (
                         SELECT id, ROW_NUMBER() OVER (PARTITION BY fingerprint ORDER BY id DESC) AS rn
                         FROM events
                     ) WHERE rn <= ?1
                 )",
                params![cap],
            )?;
        }

        stats.deleted_resolved_issues = tx.execute(
            "DELETE FROM issues WHERE status = 'resolved' AND last_seen < ?1",
            params![resolved_cutoff],
        )?;

        tx.commit()?;
        let total = stats.deleted_old_events
            + stats.deleted_excess_events
            + stats.deleted_resolved_issues;
        let _ = self
            .conn
            .execute_batch("PRAGMA optimize; PRAGMA wal_checkpoint(TRUNCATE);");
        if force_vacuum || total >= 500 {
            let _ = self.conn.execute_batch("VACUUM;");
        }
        let _ = self.conn.execute_batch("PRAGMA shrink_memory;");
        Ok(stats)
    }

    pub fn set_status(&self, fingerprint_prefix: &str, status: &str) -> Result<usize> {
        let updated = self.conn.execute(
            "UPDATE issues SET status = ?2 WHERE fingerprint = ?1 OR fingerprint LIKE ?3",
            params![fingerprint_prefix, status, format!("{fingerprint_prefix}%")],
        )?;
        Ok(updated)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fingerprint::enrich_event;
    use crate::parser::RawParsed;

    #[test]
    fn batch_transaction_location_and_regression() {
        let mut db = Database::open_in_memory().unwrap();
        let make = |proj: &str, n: usize| {
            enrich_event(RawParsed {
                project: proj.to_string(),
                owner: "nonpo".to_string(),
                level: "ERROR".to_string(),
                message: format!("db timeout for user {n}"),
                raw_line: format!("ERROR db timeout for user {n}"),
                source_file: "app.log".to_string(),
                log_path: "C:/logs/app.log".to_string(),
                log_line: 42,
                location: "src/db.rs:108:5".to_string(),
                stacktrace: "  at connect (src/db.rs:108:5)".to_string(),
                trace_id: "req-1".to_string(),
                duration_ms: 120,
                breadcrumbs_json: r#"[{"ts":"00:00:00","type":"fetch","msg":"GET /api 500"}]"#
                    .to_string(),
                ts: "2026-12-31T00:00:00Z".to_string(),
            })
        };

        let mut events: Vec<_> = (0..1000).map(|n| make("api", n)).collect();
        events.push(make("worker", 1));
        let offsets = vec![(
            PathBuf::from("app.log"),
            FileOffset {
                byte_offset: 123456,
                line_number: 500,
            },
        )];
        let outcome = db.record_batch(&events, &offsets).unwrap();
        assert_eq!(outcome.processed, 1001);
        assert_eq!(outcome.alerts.len(), 2);

        let api_issues = db.list_issues(StatusFilter::All, Some("api"), "", 10).unwrap();
        assert_eq!(api_issues.len(), 1);
        assert_eq!(api_issues[0].location, "src/db.rs:108:5");
        assert_eq!(api_issues[0].log_line, 42);
        assert_eq!(api_issues[0].log_path, "C:/logs/app.log");
        assert!(api_issues[0].stacktrace.contains("src/db.rs:108:5"));

        let loaded = db.load_offsets().unwrap();
        assert_eq!(loaded.get(&PathBuf::from("app.log")).unwrap().line_number, 500);

        let fp = api_issues[0].fingerprint.clone();
        assert_eq!(db.set_status(&fp, "resolved").unwrap(), 1);
        let outcome2 = db.record_batch(&[make("api", 9999)], &[]).unwrap();
        assert_eq!(outcome2.alerts.len(), 1);
        assert!(matches!(outcome2.alerts[0], IssueAlert::Regressed { .. }));
    }

    #[test]
    fn prune_respects_retention_and_cap() {
        let mut db = Database::open_in_memory().unwrap();
        let make = |msg: &str, ts: &str| {
            enrich_event(RawParsed {
                project: "api".into(),
                owner: "nonpo".into(),
                level: "ERROR".into(),
                message: msg.into(),
                raw_line: msg.into(),
                source_file: "api.log".into(),
                log_path: "api.log".into(),
                log_line: 1,
                location: String::new(),
                stacktrace: String::new(),
                trace_id: String::new(),
                duration_ms: 0,
                breadcrumbs_json: String::new(),
                ts: ts.into(),
            })
        };
        let old_ts = (Utc::now() - chrono::Duration::days(45)).to_rfc3339();
        let now_ts = Utc::now().to_rfc3339();
        let events = vec![
            make("keep open", &old_ts),
            make("keep open", &now_ts),
            make("keep open", &now_ts),
            make("drop resolved", &old_ts),
        ];
        db.record_batch(&events, &[]).unwrap();
        let all = db.list_issues(StatusFilter::All, None, "", 10).unwrap();
        let resolved_fp = all
            .iter()
            .find(|i| i.title == "drop resolved")
            .unwrap()
            .fingerprint
            .clone();
        db.set_status(&resolved_fp, "resolved").unwrap();

        let stats = db
            .prune(
                &RetentionPolicy {
                    retention_days: 30,
                    prune_resolved_days: 14,
                    max_events_per_issue: 1,
                },
                false,
            )
            .unwrap();
        assert_eq!(stats.deleted_old_events, 2);
        assert_eq!(stats.deleted_excess_events, 1);
        assert_eq!(stats.deleted_resolved_issues, 1);
        let remaining = db.list_issues(StatusFilter::All, None, "", 10).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].title, "keep open");
    }
}
