use crate::config::compile_ignore_set;
use crate::db::{Database, FileOffset, RetentionPolicy};
use crate::fingerprint::enrich_event;
use crate::notifier::Notifier;
use crate::parser::{
    extract_location, is_continuation_line, parse_line_with_origin, ParsedEvent,
};
use crate::sourcemap::resolve_location_with_dirs;
use anyhow::{Context, Result};
use chrono::Utc;
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use regex::RegexSet;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

const MAX_READ_CHUNK: usize = 256 * 1024;
const MAX_STACK_BYTES: usize = 8 * 1024;
const MAX_STACK_LINES: usize = 60;

#[cfg(windows)]
fn trim_working_set() {
    extern "system" {
        fn GetCurrentProcess() -> isize;
        fn SetProcessWorkingSetSize(
            h_process: isize,
            dw_minimum_working_set_size: usize,
            dw_maximum_working_set_size: usize,
        ) -> i32;
    }
    // Hint Windows to release cold/freed pages back from WorkingSet without hurting RSS stability.
    unsafe {
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

#[cfg(not(windows))]
fn trim_working_set() {}

/// Reads only newly appended complete lines starting from `prev.byte_offset`,
/// capped at 256 KB per cycle so sudden log spikes never spike process RAM.
/// If the file was truncated or rotated (`len < prev.byte_offset`), resets offset & line number to 0.
pub fn read_appended_lines(path: &Path, prev: FileOffset) -> Result<(Vec<String>, FileOffset)> {
    let mut file = File::open(path)
        .with_context(|| format!("failed to open log file {}", path.display()))?;
    let len = file.metadata()?.len();

    let (start, start_line) = if len < prev.byte_offset {
        (0, 0)
    } else {
        (prev.byte_offset, prev.line_number)
    };
    if len == start {
        return Ok((
            Vec::new(),
            FileOffset {
                byte_offset: start,
                line_number: start_line,
            },
        ));
    }

    let to_read = ((len - start) as usize).min(MAX_READ_CHUNK);
    file.seek(SeekFrom::Start(start))?;
    let mut buf = vec![0u8; to_read];
    let n = file.read(&mut buf)?;
    buf.truncate(n);

    // Only advance up to the last complete newline so partial writes aren't split.
    let Some(last_nl) = buf.iter().rposition(|&b| b == b'\n') else {
        return Ok((
            Vec::new(),
            FileOffset {
                byte_offset: start,
                line_number: start_line,
            },
        ));
    };

    let complete = &buf[..=last_nl];
    let text = String::from_utf8_lossy(complete);
    let lines: Vec<String> = text.lines().map(|l| l.to_string()).collect();
    let new_offset = FileOffset {
        byte_offset: start + complete.len() as u64,
        line_number: start_line + lines.len() as u64,
    };
    Ok((lines, new_offset))
}

fn count_lines_in_file(path: &Path) -> u64 {
    let Ok(mut file) = File::open(path) else {
        return 0;
    };
    let mut buf = [0u8; 64 * 1024];
    let mut count = 0u64;
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => count += buf[..n].iter().filter(|&&b| b == b'\n').count() as u64,
            Err(_) => break,
        }
    }
    count
}

#[derive(Debug, Clone)]
pub struct ProjectWatchSpec {
    pub name: String,
    pub owner: String,
    pub patterns: Vec<String>,
    pub ignore_patterns: Vec<String>,
    pub source_map_dirs: Vec<PathBuf>,
}

pub struct WatchConfig {
    pub projects: Vec<ProjectWatchSpec>,
    pub global_ignore_patterns: Vec<String>,
    pub global_source_map_dirs: Vec<PathBuf>,
    pub from_start: bool,
    pub cooldown: Duration,
    pub notify_enabled: bool,
    pub ingest_addr: Option<String>,
    pub ingest_token: Option<String>,
    pub retention: RetentionPolicy,
    pub prune_interval: Duration,
    pub quiet: bool,
    pub stop: Option<Arc<AtomicBool>>,
}

struct CompiledProject {
    name: String,
    owner: String,
    globset: GlobSet,
    ignore: RegexSet,
    source_map_dirs: Vec<PathBuf>,
}

fn normalize_path_str(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    s.strip_prefix("//?/").unwrap_or(&s).to_string()
}

fn compile_projects(
    specs: &[ProjectWatchSpec],
    global_ignore: &[String],
) -> Result<(Vec<CompiledProject>, Vec<PathBuf>)> {
    let mut compiled = Vec::with_capacity(specs.len());
    let mut watch_dirs = HashSet::new();

    for spec in specs {
        let mut builder = GlobSetBuilder::new();
        for raw in &spec.patterns {
            let normalized = raw.replace('\\', "/");
            let normalized = normalized.strip_prefix("//?/").unwrap_or(&normalized);
            let glob = GlobBuilder::new(normalized)
                .case_insensitive(cfg!(windows))
                .build()?;
            builder.add(glob);

            let p = Path::new(raw);
            let dir = if p.exists() && p.is_dir() {
                p.to_path_buf()
            } else {
                let mut cur = p.to_path_buf();
                while cur.to_string_lossy().contains(['*', '?', '[', ']']) || !cur.is_dir() {
                    if !cur.pop() {
                        cur = PathBuf::from(".");
                        break;
                    }
                }
                if cur.as_os_str().is_empty() {
                    PathBuf::from(".")
                } else {
                    cur
                }
            };
            let canon = std::fs::canonicalize(&dir).unwrap_or(dir);
            watch_dirs.insert(PathBuf::from(normalize_path_str(&canon)));
        }

        let ignore = compile_ignore_set(global_ignore, &spec.ignore_patterns)?;
        compiled.push(CompiledProject {
            name: spec.name.clone(),
            owner: spec.owner.clone(),
            globset: builder.build()?,
            ignore,
            source_map_dirs: spec.source_map_dirs.clone(),
        });
    }

    Ok((compiled, watch_dirs.into_iter().collect()))
}

fn match_project<'a>(
    projects: &'a [CompiledProject],
    path: &Path,
    cwd: &Path,
) -> Option<&'a CompiledProject> {
    let full = normalize_path_str(path);
    let rel = path.strip_prefix(cwd).ok().map(normalize_path_str);
    for proj in projects {
        if proj.globset.is_match(&full) {
            return Some(proj);
        }
        if let Some(ref r) = rel {
            if proj.globset.is_match(r) {
                return Some(proj);
            }
        }
    }
    None
}

fn collect_initial_files(
    watch_dirs: &[PathBuf],
    projects: &[CompiledProject],
    cwd: &Path,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for dir in watch_dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file() && match_project(projects, &p, cwd).is_some() {
                out.push(p);
            }
        }
    }
    out
}

/// Groups multi-line stacktraces/continuation lines onto their parent error event.
pub fn parse_lines_with_stacks(
    lines: &[String],
    start_line_number: u64,
    project: &str,
    owner: &str,
    source_file: &str,
    log_path: &str,
    fallback_ts: &str,
    ignore: &RegexSet,
) -> Vec<ParsedEvent> {
    let mut out: Vec<ParsedEvent> = Vec::new();
    let mut active: Option<crate::parser::RawParsed> = None;

    for (idx, line) in lines.iter().enumerate() {
        let line_no = start_line_number + idx as u64 + 1;

        if let Some(ref mut cur) = active {
            if is_continuation_line(line) {
                if cur.stacktrace.len() < MAX_STACK_BYTES
                    && cur.stacktrace.lines().count() < MAX_STACK_LINES
                {
                    if !cur.stacktrace.is_empty() {
                        cur.stacktrace.push('\n');
                    }
                    cur.stacktrace.push_str(line);
                }
                if cur.location.is_empty() {
                    if let Some(loc) = extract_location(line) {
                        cur.location = loc;
                    }
                }
                continue;
            }
            if let Some(finished) = active.take() {
                out.push(enrich_event(finished));
            }
        }

        if ignore.is_match(line) {
            continue;
        }
        if let Some(mut raw) =
            parse_line_with_origin(line, project, source_file, log_path, line_no, fallback_ts)
        {
            raw.owner = owner.to_string();
            active = Some(raw);
        }
    }

    if let Some(finished) = active {
        out.push(enrich_event(finished));
    }
    out
}

pub fn run_watch(db: &mut Database, cfg: WatchConfig) -> Result<()> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let (projects, watch_dirs) = compile_projects(&cfg.projects, &cfg.global_ignore_patterns)?;
    let mut offsets: HashMap<PathBuf, FileOffset> = db.load_offsets()?;
    let mut notifier = Notifier::new(cfg.notify_enabled, cfg.cooldown);

    let initial_files = collect_initial_files(&watch_dirs, &projects, &cwd);
    if !cfg.from_start {
        let mut seed_updates = Vec::new();
        for p in &initial_files {
            if !offsets.contains_key(p) {
                let len = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
                let line_number = count_lines_in_file(p);
                let fo = FileOffset {
                    byte_offset: len,
                    line_number,
                };
                offsets.insert(p.clone(), fo);
                seed_updates.push((p.clone(), fo));
            }
        }
        if !seed_updates.is_empty() {
            db.record_batch(&[], &seed_updates)?;
        }
    } else if !initial_files.is_empty() {
        process_paths(
            db,
            &mut notifier,
            &mut offsets,
            &projects,
            &cwd,
            &initial_files,
            cfg.quiet,
        )?;
    }

    let (tx, rx) = mpsc::channel::<notify::Result<Event>>();
    let (ingest_tx, ingest_rx) = mpsc::channel::<ParsedEvent>();
    let mut watcher: RecommendedWatcher = notify::recommended_watcher(move |res| {
        let _ = tx.send(res);
    })?;

    if let Some(ref addr) = cfg.ingest_addr {
        let global_ignore = std::sync::Arc::new(compile_ignore_set(&cfg.global_ignore_patterns, &[])?);
        let mut proj_maps = HashMap::new();
        for p in &cfg.projects {
            if !p.source_map_dirs.is_empty() {
                proj_maps.insert(p.name.clone(), p.source_map_dirs.clone());
            }
        }
        crate::ingest::spawn_ingest_server(
            crate::ingest::IngestConfig {
                addr: addr.clone(),
                token: cfg.ingest_token.clone(),
                global_ignore,
                global_map_dirs: std::sync::Arc::new(cfg.global_source_map_dirs.clone()),
                project_map_dirs: std::sync::Arc::new(proj_maps),
                quiet: cfg.quiet,
            },
            ingest_tx,
        )?;
    } else {
        drop(ingest_tx);
    }

    for dir in &watch_dirs {
        watcher.watch(dir, RecursiveMode::NonRecursive)?;
        if !cfg.quiet {
            println!("[hrs] watching {}", dir.display());
        }
    }
    if !cfg.quiet {
        println!(
            "[hrs] ready ({} project(s), cooldown={}ms, notify={})",
            projects.len(),
            cfg.cooldown.as_millis(),
            cfg.notify_enabled
        );
    }

    let mut last_prune = Instant::now();
    loop {
        if let Some(ref stop) = cfg.stop {
            if stop.load(Ordering::Relaxed) {
                break;
            }
        }
        if cfg.prune_interval.as_secs() > 0 && last_prune.elapsed() >= cfg.prune_interval {
            if let Ok(stats) = db.prune(&cfg.retention, false) {
                let total = stats.deleted_old_events
                    + stats.deleted_excess_events
                    + stats.deleted_resolved_issues;
                if total > 0 && !cfg.quiet {
                    println!(
                        "[hrs] auto-prune: -{} old, -{} excess, -{} resolved issues",
                        stats.deleted_old_events,
                        stats.deleted_excess_events,
                        stats.deleted_resolved_issues
                    );
                }
            }
            trim_working_set();
            last_prune = Instant::now();
        }

        // Drain any events sent via HTTP POST /ingest into a single SQLite transaction.
        let mut http_batch = Vec::new();
        while let Ok(ev) = ingest_rx.try_recv() {
            http_batch.push(ev);
        }
        if !http_batch.is_empty() {
            match db.record_batch(&http_batch, &[]) {
                Ok(outcome) => {
                    if !outcome.alerts.is_empty() {
                        if !cfg.quiet {
                            println!(
                                "[hrs] +{} http event(s), {} alert(s)",
                                outcome.processed,
                                outcome.alerts.len()
                            );
                        }
                        if let Some((title, body)) =
                            notifier.push_and_maybe_flush(&outcome.alerts, Instant::now())
                        {
                            Notifier::send_desktop(&title, &body);
                        }
                    }
                }
                Err(err) => {
                    if !cfg.quiet {
                        eprintln!("[hrs] ingest db error: {err:#}");
                    }
                }
            }
            trim_working_set();
        }

        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(Ok(event)) => {
                if !matches!(event.kind, EventKind::Modify(_) | EventKind::Create(_)) {
                    continue;
                }
                let mut changed: HashSet<PathBuf> = HashSet::new();
                for p in event.paths {
                    if p.is_file() && match_project(&projects, &p, &cwd).is_some() {
                        changed.insert(p);
                    }
                }
                while let Ok(Ok(extra)) = rx.try_recv() {
                    if matches!(extra.kind, EventKind::Modify(_) | EventKind::Create(_)) {
                        for p in extra.paths {
                            if p.is_file() && match_project(&projects, &p, &cwd).is_some() {
                                changed.insert(p);
                            }
                        }
                    }
                }
                if !changed.is_empty() {
                    let list: Vec<PathBuf> = changed.into_iter().collect();
                    if let Err(err) =
                        process_paths(db, &mut notifier, &mut offsets, &projects, &cwd, &list, cfg.quiet)
                    {
                        if !cfg.quiet {
                            eprintln!("[hrs] batch error: {err:#}");
                        }
                    }
                }
            }
            Ok(Err(err)) => {
                if !cfg.quiet {
                    eprintln!("[hrs] watch error: {err}");
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if let Some((title, body)) = notifier.maybe_flush_at(Instant::now()) {
                    Notifier::send_desktop(&title, &body);
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    Ok(())
}

fn process_paths(
    db: &mut Database,
    notifier: &mut Notifier,
    offsets: &mut HashMap<PathBuf, FileOffset>,
    projects: &[CompiledProject],
    cwd: &Path,
    paths: &[PathBuf],
    quiet: bool,
) -> Result<()> {
    let fallback_ts = Utc::now().to_rfc3339();
    let mut new_offsets: Vec<(PathBuf, FileOffset)> = Vec::new();

    for path in paths {
        let Some(proj) = match_project(projects, path, cwd) else {
            continue;
        };
        let mut cur_off = *offsets.get(path).unwrap_or(&FileOffset::default());
        let source = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| path.to_string_lossy().to_string());
        let log_path = normalize_path_str(path);
        let file_len = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        let mut updated = false;

        loop {
            let (lines, next_off) = match read_appended_lines(path, cur_off) {
                Ok(res) => res,
                Err(_) => break,
            };
            if next_off.byte_offset == cur_off.byte_offset && lines.is_empty() {
                break;
            }
            let start_line = if next_off.byte_offset < cur_off.byte_offset {
                0
            } else {
                cur_off.line_number
            };
            let mut batch = parse_lines_with_stacks(
                &lines,
                start_line,
                &proj.name,
                &proj.owner,
                &source,
                &log_path,
                &fallback_ts,
                &proj.ignore,
            );
            if !proj.source_map_dirs.is_empty() {
                for ev in &mut batch {
                    if !ev.location.is_empty() {
                        if let Some(mapped) =
                            resolve_location_with_dirs(&ev.location, &proj.source_map_dirs)
                        {
                            ev.location = mapped;
                        }
                    }
                }
            }
            cur_off = next_off;
            updated = true;

            if !batch.is_empty() || cur_off.byte_offset >= file_len {
                let outcome = db.record_batch(&batch, &[(path.clone(), cur_off)])?;
                offsets.insert(path.clone(), cur_off);
                batch.clear();
                if !outcome.alerts.is_empty() {
                    if !quiet {
                        println!(
                            "[hrs] +{} event(s), {} alert(s)",
                            outcome.processed,
                            outcome.alerts.len()
                        );
                    }
                    if let Some((title, body)) =
                        notifier.push_and_maybe_flush(&outcome.alerts, Instant::now())
                    {
                        Notifier::send_desktop(&title, &body);
                    }
                }
            }
            if cur_off.byte_offset >= file_len {
                break;
            }
        }
        if updated && offsets.get(path).map(|o| o.byte_offset) != Some(cur_off.byte_offset) {
            new_offsets.push((path.clone(), cur_off));
        }
    }

    if !new_offsets.is_empty() {
        db.record_batch(&[], &new_offsets)?;
        for (p, off) in new_offsets {
            offsets.insert(p, off);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn incremental_tail_partial_line_and_rotation() {
        let dir = std::env::temp_dir().join(format!("hrs_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let log = dir.join("app.log");

        std::fs::write(&log, "ERROR first line\nERROR half").unwrap();
        let (lines, off1) = read_appended_lines(&log, FileOffset::default()).unwrap();
        assert_eq!(lines, vec!["ERROR first line"]);
        assert_eq!(off1.byte_offset, "ERROR first line\n".len() as u64);
        assert_eq!(off1.line_number, 1);

        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
            f.write_all(b" line done\n").unwrap();
        }
        let (lines2, off2) = read_appended_lines(&log, off1).unwrap();
        assert_eq!(lines2, vec!["ERROR half line done"]);
        assert_eq!(off2.line_number, 2);

        std::fs::write(&log, "ERROR rotated\n").unwrap();
        let (lines3, off3) = read_appended_lines(&log, off2).unwrap();
        assert_eq!(lines3, vec!["ERROR rotated"]);
        assert_eq!(off3.line_number, 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn groups_multiline_stacktrace_and_tracks_line_number() {
        let lines = vec![
            "INFO startup ok".to_string(),
            "ERROR payment failed".to_string(),
            "    at charge (src/pay.ts:55:12)".to_string(),
            "    at checkout (src/cart.ts:10:4)".to_string(),
            "INFO done".to_string(),
        ];
        let events = parse_lines_with_stacks(
            &lines,
            10,
            "api",
            "nonpo",
            "api.log",
            "C:/logs/api.log",
            "2026-12-31T00:00:00Z",
            &RegexSet::empty(),
        );
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].log_line, 12);
        assert_eq!(events[0].location, "src/pay.ts:55:12");
        assert!(events[0].stacktrace.contains("src/cart.ts:10:4"));
    }
}
