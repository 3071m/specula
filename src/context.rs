use crate::db::{EventRow, IssueRow};
use crate::ingest::Breadcrumb;
use crate::parser;
use regex::Regex;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const MAX_READ_BYTES: usize = 4 * 1024 * 1024;
const MAX_LINE_CHARS: usize = 240;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeSnippet {
    pub path: PathBuf,
    pub display_path: String,
    pub target_line: u32,
    pub lines: Vec<(u32, String)>,
}

/// Parses `file:line[:col]`, supporting Windows drive letters like `C:\app\src\db.ts:42:11`.
pub fn parse_location_parts(location: &str) -> Option<(String, u32, Option<u32>)> {
    let trimmed = location.trim();
    if trimmed.is_empty() {
        return None;
    }

    let mut parts = trimmed.rsplitn(3, ':');
    let last = parts.next()?;
    let mid = parts.next()?;
    if let Some(rest) = parts.next() {
        if let (Ok(col), Ok(line)) = (last.parse::<u32>(), mid.parse::<u32>()) {
            if !rest.is_empty() && line > 0 {
                return Some((rest.to_string(), line, Some(col)));
            }
        }
        // `C:\path\file.ts:42` splits as last="42", mid="\\path\\file.ts", rest="C"
        if rest.len() == 1 && rest.as_bytes()[0].is_ascii_alphabetic() {
            if let Ok(line) = last.parse::<u32>() {
                let file = format!("{rest}:{mid}");
                if line > 0 && !file.is_empty() {
                    return Some((file, line, None));
                }
            }
        }
        return None;
    }
    if let Ok(line) = last.parse::<u32>() {
        if !mid.is_empty() && line > 0 {
            return Some((mid.to_string(), line, None));
        }
    }
    None
}

/// Resolves a source file path: absolute path first, then `source_root`, then direct/cwd fallback.
pub fn resolve_source_path(file_part: &str, source_root: Option<&Path>) -> Option<PathBuf> {
    let raw = file_part.trim();
    if raw.is_empty() {
        return None;
    }
    let direct = Path::new(raw);
    if direct.is_absolute() && direct.is_file() {
        return Some(direct.to_path_buf());
    }
    if let Some(root) = source_root {
        let joined = root.join(raw);
        if joined.is_file() {
            return Some(joined);
        }
    }
    if direct.is_file() {
        return Some(direct.to_path_buf());
    }
    if let Ok(cwd) = std::env::current_dir() {
        let joined = cwd.join(raw);
        if joined.is_file() {
            return Some(joined);
        }
    }
    None
}

fn truncate_line(s: &str) -> String {
    let clean = s.trim_end_matches(['\r', '\n']);
    if clean.chars().count() <= MAX_LINE_CHARS {
        clean.to_string()
    } else {
        let mut out: String = clean.chars().take(MAX_LINE_CHARS - 1).collect();
        out.push('…');
        out
    }
}

/// Reads `±radius` lines around 1-based `target_line` without loading large files fully into RAM.
pub fn read_code_snippet(
    path: &Path,
    display_path: &str,
    target_line: u32,
    radius: u32,
) -> Option<CodeSnippet> {
    if target_line == 0 {
        return None;
    }
    let file = File::open(path).ok()?;
    let mut reader = BufReader::new(file);
    let start_line = target_line.saturating_sub(radius).max(1);
    let end_line = target_line.saturating_add(radius);

    let mut buf = Vec::new();
    let mut bytes_read = 0usize;
    let mut line_no = 0u32;
    let mut lines = Vec::new();

    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf).ok()?;
        if n == 0 {
            break;
        }
        bytes_read += n;
        line_no += 1;
        if line_no >= start_line && line_no <= end_line {
            let text = String::from_utf8_lossy(&buf);
            lines.push((line_no, truncate_line(&text)));
        }
        if line_no >= end_line || bytes_read >= MAX_READ_BYTES {
            break;
        }
    }

    if lines.is_empty() {
        return None;
    }

    Some(CodeSnippet {
        path: path.to_path_buf(),
        display_path: display_path.to_string(),
        target_line,
        lines,
    })
}

/// Resolves the first existing source file and line without reading file contents.
pub fn resolve_first_location(
    issue: &IssueRow,
    source_root: Option<&Path>,
) -> Option<(PathBuf, u32)> {
    let mut candidates = Vec::new();
    if !issue.location.is_empty() {
        candidates.push(issue.location.clone());
    }
    for loc in parser::extract_locations(&issue.stacktrace, 6) {
        if !candidates.iter().any(|c| c == &loc) {
            candidates.push(loc);
        }
    }
    for loc in candidates {
        let Some((file_part, line, _col)) = parse_location_parts(&loc) else {
            continue;
        };
        if let Some(resolved) = resolve_source_path(&file_part, source_root) {
            return Some((resolved, line));
        }
    }
    None
}

/// Collects up to `max_frames` resolved code snippets from `issue.location` and `issue.stacktrace`.
pub fn collect_snippets(
    issue: &IssueRow,
    source_root: Option<&Path>,
    max_frames: usize,
    radius: u32,
) -> Vec<CodeSnippet> {
    if max_frames == 0 {
        return Vec::new();
    }
    let mut candidates = Vec::new();
    if !issue.location.is_empty() {
        candidates.push(issue.location.clone());
    }
    for loc in parser::extract_locations(&issue.stacktrace, max_frames.saturating_mul(3)) {
        if !candidates.iter().any(|c| c == &loc) {
            candidates.push(loc);
        }
    }

    let mut snippets = Vec::new();
    let mut seen_keys = Vec::new();
    for loc in candidates {
        let Some((file_part, line, _col)) = parse_location_parts(&loc) else {
            continue;
        };
        let Some(resolved) = resolve_source_path(&file_part, source_root) else {
            continue;
        };
        let key = (resolved.clone(), line);
        if seen_keys.contains(&key) {
            continue;
        }
        seen_keys.push(key);
        if let Some(snippet) = read_code_snippet(&resolved, &file_part, line, radius) {
            snippets.push(snippet);
            if snippets.len() >= max_frames {
                break;
            }
        }
    }
    snippets
}

/// Masks common secrets/tokens before copying context to the clipboard.
pub fn redact_secrets(input: &str) -> String {
    static RULES: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    let rules = RULES.get_or_init(|| {
        vec![
            (
                Regex::new(r"(?i)\b(bearer)\s+[A-Za-z0-9\-._~+/]+=*").expect("bearer regex"),
                "$1 [REDACTED]",
            ),
            (
                Regex::new(
                    r#"(?i)\b(password|passwd|pwd|secret|token|api[_-]?key|access[_-]?token|client[_-]?secret)\b(["']?\s*[:=]\s*)(?:"[^"]*"|'[^']*'|[^\s,;}\]]+)"#,
                )
                .expect("kv secret regex"),
                "$1$2[REDACTED]",
            ),
            (
                Regex::new(r"\b(?:sk-[A-Za-z0-9_-]{12,}|ghp_[A-Za-z0-9]{12,}|AKIA[0-9A-Z]{12,})\b")
                    .expect("api key regex"),
                "[REDACTED_KEY]",
            ),
        ]
    });

    let mut out = input.to_string();
    for (re, replacement) in rules {
        out = re.replace_all(&out, *replacement).into_owned();
    }
    out
}

fn lang_from_path(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("rs") => "rust",
        Some("ts" | "tsx") => "ts",
        Some("js" | "jsx" | "mjs" | "cjs") => "js",
        Some("py") => "python",
        Some("go") => "go",
        Some("java") => "java",
        Some("kt") => "kotlin",
        Some("cs") => "csharp",
        Some("rb") => "ruby",
        Some("php") => "php",
        Some("sql") => "sql",
        Some("json") => "json",
        Some("toml") => "toml",
        Some("yaml" | "yml") => "yaml",
        _ => "",
    }
}

/// Builds a redacted, AI-ready Markdown prompt containing metadata, code snippets, stacktrace,
/// breadcrumbs, and recent events.
pub fn format_ai_context(
    issue: &IssueRow,
    events: &[EventRow],
    snippets: &[CodeSnippet],
) -> String {
    let mut out = String::new();
    let proj_owner = if issue.owner.is_empty() {
        issue.project.clone()
    } else {
        format!("{}/{}", issue.project, issue.owner)
    };
    let log_info = if !issue.log_path.is_empty() && issue.log_line > 0 {
        format!("{}:{}", issue.log_path, issue.log_line)
    } else if !issue.log_path.is_empty() {
        issue.log_path.clone()
    } else {
        issue.source_file.clone()
    };

    out.push_str(&format!("## Error: [{}] {}\n\n", issue.level, issue.title));
    out.push_str(&format!("- **Project:** {}\n", proj_owner));
    out.push_str(&format!(
        "- **Status:** {} | **Count:** x{}\n",
        issue.status, issue.count
    ));
    out.push_str(&format!(
        "- **First / Last seen:** {} -> {}\n",
        issue.first_seen, issue.last_seen
    ));
    out.push_str(&format!(
        "- **Fingerprint:** `{}`\n",
        &issue.fingerprint[..issue.fingerprint.len().min(16)]
    ));
    if !issue.location.is_empty() {
        out.push_str(&format!("- **Location:** `{}`\n", issue.location));
    }
    if !log_info.is_empty() {
        out.push_str(&format!("- **Log:** `{}`\n", log_info));
    }
    if !issue.trace_id.is_empty() || issue.duration_ms > 0 {
        let tr = if issue.trace_id.is_empty() {
            "-"
        } else {
            issue.trace_id.as_str()
        };
        out.push_str(&format!(
            "- **Trace ID:** `{}` | **Duration:** {}ms\n",
            tr, issue.duration_ms
        ));
    }

    if !snippets.is_empty() {
        out.push_str("\n### Code Context\n");
        for sn in snippets {
            let lang = lang_from_path(&sn.path);
            out.push_str(&format!("\n`{}:{}`\n```{}\n", sn.display_path, sn.target_line, lang));
            for (ln, text) in &sn.lines {
                let marker = if *ln == sn.target_line { ">" } else { " " };
                out.push_str(&format!("{marker} {:>4} | {text}\n", ln));
            }
            out.push_str("```\n");
        }
    }

    if !issue.stacktrace.is_empty() {
        out.push_str("\n### Stacktrace\n```\n");
        out.push_str(issue.stacktrace.trim_end());
        out.push_str("\n```\n");
    } else if !issue.sample_raw.is_empty() {
        out.push_str("\n### Raw Sample\n```\n");
        out.push_str(issue.sample_raw.trim_end());
        out.push_str("\n```\n");
    }

    if !issue.breadcrumbs_json.is_empty() {
        if let Ok(items) = serde_json::from_str::<Vec<Breadcrumb>>(&issue.breadcrumbs_json) {
            if !items.is_empty() {
                out.push_str("\n### Breadcrumbs\n");
                for bc in items {
                    out.push_str(&format!("- `[{} {}]` {}\n", bc.ts, bc.kind, bc.msg));
                }
            }
        }
    }

    if !events.is_empty() {
        out.push_str("\n### Recent Events\n");
        for ev in events.iter().take(6) {
            let ts = ev.ts.get(11..19).unwrap_or(&ev.ts);
            let loc = if !ev.location.is_empty() {
                format!(" @ {}", ev.location)
            } else if ev.log_line > 0 {
                format!(" @ {}:L{}", ev.source_file, ev.log_line)
            } else {
                String::new()
            };
            out.push_str(&format!("- `[{ts}{loc}]` {}\n", ev.raw_line));
        }
    }

    redact_secrets(&out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_issue(location: &str, stacktrace: &str) -> IssueRow {
        IssueRow {
            fingerprint: "abcdef0123456789deadbeef".into(),
            project: "api".into(),
            owner: "dev".into(),
            level: "ERROR".into(),
            title: "DB timeout".into(),
            normalized_msg: "db timeout".into(),
            sample_raw: "ERROR DB timeout token=supersecret123".into(),
            source_file: "api.log".into(),
            log_path: "logs/api.log".into(),
            log_line: 12,
            location: location.into(),
            stacktrace: stacktrace.into(),
            trace_id: "tr-1".into(),
            duration_ms: 420,
            breadcrumbs_json: r#"[{"ts":"12:00:01","type":"http","msg":"Authorization: Bearer eyJhbGciOiJIUzI1NiJ9"}]"#.into(),
            count: 3,
            status: "open".into(),
            first_seen: "2027-01-01T10:00:00Z".into(),
            last_seen: "2027-01-01T10:05:00Z".into(),
        }
    }

    #[test]
    fn parses_windows_and_posix_locations() {
        assert_eq!(
            parse_location_parts("src/db.rs:42:5"),
            Some(("src/db.rs".into(), 42, Some(5)))
        );
        assert_eq!(
            parse_location_parts("app/worker.py:88"),
            Some(("app/worker.py".into(), 88, None))
        );
        assert_eq!(
            parse_location_parts(r"C:\proj\src\app.ts:12:4"),
            Some((r"C:\proj\src\app.ts".into(), 12, Some(4)))
        );
        assert_eq!(
            parse_location_parts(r"C:\proj\src\app.ts:12"),
            Some((r"C:\proj\src\app.ts".into(), 12, None))
        );
        assert_eq!(parse_location_parts("node:internal/process:12"), None);
    }

    #[test]
    fn reads_snippet_with_bounds_and_resolves_source_root() {
        let dir = std::env::temp_dir().join(format!("hrs_ctx_test_{}", std::process::id()));
        let src_dir = dir.join("src");
        let _ = std::fs::create_dir_all(&src_dir);
        let file = src_dir.join("main.rs");
        let content = (1..=10)
            .map(|i| format!("let line_{i} = {i};"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&file, content).unwrap();

        let resolved = resolve_source_path("src/main.rs", Some(&dir)).unwrap();
        assert_eq!(resolved, file);

        let sn = read_code_snippet(&resolved, "src/main.rs", 2, 2).unwrap();
        assert_eq!(sn.lines.first().unwrap().0, 1);
        assert_eq!(sn.lines.last().unwrap().0, 4);
        assert_eq!(sn.target_line, 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn redacts_common_secrets_without_breaking_normal_text() {
        let raw = r#"Authorization: Bearer abc.def-123 password="my pass" api_key=xyz999 "token": "json_secret" key=sk-1234567890abcdef normal_msg=hello"#;
        let out = redact_secrets(raw);
        assert!(out.contains("Bearer [REDACTED]"));
        assert!(out.contains("password=[REDACTED]"));
        assert!(out.contains("api_key=[REDACTED]"));
        assert!(out.contains(r#""token": [REDACTED]"#));
        assert!(out.contains("[REDACTED_KEY]"));
        assert!(!out.contains("abc.def-123"));
        assert!(!out.contains("my pass"));
        assert!(!out.contains("xyz999"));
        assert!(!out.contains("json_secret"));
        assert!(out.contains("normal_msg=hello"));
    }

    #[test]
    fn formats_markdown_context_with_snippet_and_redaction() {
        let sn = CodeSnippet {
            path: PathBuf::from("src/db.rs"),
            display_path: "src/db.rs".into(),
            target_line: 2,
            lines: vec![
                (1, "fn connect() {".into()),
                (2, "    let token = \"secret_val\";".into()),
                (3, "}".into()),
            ],
        };
        let issue = sample_issue("src/db.rs:2:5", "at connect (src/db.rs:2:5)");
        let events = vec![EventRow {
            raw_line: "ERROR DB timeout".into(),
            source_file: "api.log".into(),
            log_line: 12,
            location: "src/db.rs:2:5".into(),
            stacktrace: String::new(),
            trace_id: "tr-1".into(),
            duration_ms: 420,
            ts: "2027-01-01T10:05:00Z".into(),
        }];
        let md = format_ai_context(&issue, &events, &[sn]);
        assert!(md.contains("```rust"));
        assert!(md.contains(">    2 |"));
        assert!(md.contains("token = [REDACTED]") || md.contains("token=[REDACTED]") || !md.contains("secret_val"));
        assert!(!md.contains("eyJhbGciOiJIUzI1NiJ9"));
        assert!(md.contains("### Recent Events"));
    }
}
