use regex::Regex;
use serde_json::Value;
use std::sync::OnceLock;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedEvent {
    pub project: String,
    pub owner: String,
    pub level: String,
    pub title: String,
    pub normalized_msg: String,
    pub raw_line: String,
    pub source_file: String,
    pub log_path: String,
    pub log_line: u64,
    pub location: String,
    pub stacktrace: String,
    pub trace_id: String,
    pub duration_ms: u64,
    pub breadcrumbs_json: String,
    pub ts: String,
    pub fingerprint: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawParsed {
    pub project: String,
    pub owner: String,
    pub level: String,
    pub message: String,
    pub raw_line: String,
    pub source_file: String,
    pub log_path: String,
    pub log_line: u64,
    pub location: String,
    pub stacktrace: String,
    pub trace_id: String,
    pub duration_ms: u64,
    pub breadcrumbs_json: String,
    pub ts: String,
}

fn plain_error_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b(FATAL|PANIC|CRITICAL|ERROR|ERR|EXCEPTION|TRACEBACK)\b")
            .expect("valid plain error regex")
    })
}

fn level_prefix_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)^(?:\[?\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:[.,]\d+)?(?:Z|[+-]\d{2}:?\d{2})?\]?\s*)?[\[\(]?(FATAL|PANIC|CRITICAL|ERROR|ERR|EXCEPTION)[\]\)]?:?\s*(.*)$",
        )
        .expect("valid level prefix regex")
    })
}

fn location_regexes() -> &'static Vec<Regex> {
    static RES: OnceLock<Vec<Regex>> = OnceLock::new();
    RES.get_or_init(|| {
        vec![
            // Python: File "path/to/file.py", line 42
            Regex::new(r#"File\s+"([^"]+\.py)",\s+line\s+(\d+)"#).unwrap(),
            // JS/TS/Node stack frame: at fn (path/file.ts:12:34) or at path/file.js:12:34
            Regex::new(r#"(?i)(?:at\s+(?:[^\s(]+\s+\()?)((?:[A-Za-z]:)?[^()\s:]+\.(?:ts|tsx|js|jsx|mjs|cjs|rs|go|py|java|kt|cs|rb|php):\d+(?::\d+)?)"#).unwrap(),
            // Rust / Go / Generic: --> src/main.rs:12:5 or src/db.rs:42:10
            Regex::new(r#"((?:[A-Za-z]:)?[\w./\\-]+\.(?:rs|go|ts|tsx|js|jsx|mjs|cjs|py|java|kt|cs|rb|php|c|cpp|h):\d+(?::\d+)?)"#).unwrap(),
        ]
    })
}

pub fn extract_location(text: &str) -> Option<String> {
    extract_locations(text, 1).into_iter().next()
}

pub fn extract_locations(text: &str, max: usize) -> Vec<String> {
    if max == 0 || text.is_empty() {
        return Vec::new();
    }
    let res = location_regexes();
    let mut out = Vec::new();
    let push_unique = |out: &mut Vec<String>, loc: String| -> bool {
        if !out.iter().any(|existing| existing == &loc) {
            out.push(loc);
        }
        out.len() >= max
    };

    // Python special formatting: file:line
    for caps in res[0].captures_iter(text) {
        if let (Some(file), Some(line)) = (caps.get(1), caps.get(2)) {
            if push_unique(&mut out, format!("{}:{}", file.as_str(), line.as_str())) {
                return out;
            }
        }
    }
    for re in &res[1..] {
        for caps in re.captures_iter(text) {
            if let Some(m) = caps.get(1) {
                if push_unique(&mut out, m.as_str().trim().to_string()) {
                    return out;
                }
            }
        }
    }
    out
}

pub fn is_continuation_line(line: &str) -> bool {
    if line.is_empty() {
        return false;
    }
    if line.starts_with([' ', '\t']) {
        return true;
    }
    let t = line.trim_start();
    t.starts_with("at ")
        || t.starts_with("Caused by:")
        || t.starts_with("Traceback")
        || t.starts_with("File \"")
        || t.starts_with("-->")
        || t.starts_with("note:")
        || t.starts_with("help:")
        || t.starts_with('|')
        || t.starts_with("stack backtrace:")
}

#[cfg(test)]
pub fn parse_line(
    line: &str,
    project: &str,
    source_file: &str,
    fallback_ts: &str,
) -> Option<RawParsed> {
    parse_line_with_origin(line, project, source_file, source_file, 0, fallback_ts)
}

pub fn parse_line_with_origin(
    line: &str,
    project: &str,
    source_file: &str,
    log_path: &str,
    log_line: u64,
    fallback_ts: &str,
) -> Option<RawParsed> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }

    if trimmed.starts_with('{') && trimmed.ends_with('}') {
        if let Some(parsed) = parse_json_line(
            trimmed,
            project,
            source_file,
            log_path,
            log_line,
            fallback_ts,
        ) {
            return Some(parsed);
        }
    }

    parse_plain_line(
        trimmed,
        project,
        source_file,
        log_path,
        log_line,
        fallback_ts,
    )
}

fn parse_json_line(
    line: &str,
    project: &str,
    source_file: &str,
    log_path: &str,
    log_line: u64,
    fallback_ts: &str,
) -> Option<RawParsed> {
    let v: Value = serde_json::from_str(line).ok()?;
    let obj = v.as_object()?;

    let raw_level = obj
        .get("level")
        .or_else(|| obj.get("severity"))
        .or_else(|| obj.get("lvl"));

    let level = match raw_level {
        Some(Value::String(s)) => {
            let up = s.trim().to_ascii_uppercase();
            match up.as_str() {
                "ERROR" | "ERR" | "FATAL" | "PANIC" | "CRITICAL" | "CRIT" | "SEVERE" => {
                    normalize_level(&up)
                }
                _ => return None,
            }
        }
        Some(Value::Number(n)) => {
            let code = n.as_u64()?;
            if code >= 60 {
                "FATAL".to_string()
            } else if code >= 50 {
                "ERROR".to_string()
            } else {
                return None;
            }
        }
        _ => return None,
    };

    let message = obj
        .get("msg")
        .or_else(|| obj.get("message"))
        .or_else(|| obj.get("error"))
        .or_else(|| obj.get("err"))
        .map(value_to_string)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| line.to_string());

    let stacktrace = obj
        .get("stack")
        .or_else(|| obj.get("traceback"))
        .or_else(|| obj.get("err").and_then(|e| e.get("stack")))
        .map(value_to_string)
        .unwrap_or_default();

    let explicit_file = obj
        .get("file")
        .or_else(|| obj.get("caller"))
        .map(value_to_string)
        .unwrap_or_default();
    let explicit_line = obj
        .get("line")
        .map(value_to_string)
        .unwrap_or_default();

    let location = if !explicit_file.is_empty() && !explicit_line.is_empty() {
        format!("{explicit_file}:{explicit_line}")
    } else if !explicit_file.is_empty() {
        explicit_file
    } else {
        extract_location(&stacktrace)
            .or_else(|| extract_location(&message))
            .unwrap_or_default()
    };

    let ts = obj
        .get("ts")
        .or_else(|| obj.get("timestamp"))
        .or_else(|| obj.get("time"))
        .map(value_to_string)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback_ts.to_string());

    Some(RawParsed {
        project: project.to_string(),
        owner: String::new(),
        level,
        message,
        raw_line: line.to_string(),
        source_file: source_file.to_string(),
        log_path: log_path.to_string(),
        log_line,
        location,
        stacktrace,
        trace_id: obj
            .get("trace_id")
            .or_else(|| obj.get("traceId"))
            .or_else(|| obj.get("request_id"))
            .map(value_to_string)
            .unwrap_or_default(),
        duration_ms: obj
            .get("duration_ms")
            .or_else(|| obj.get("durationMs"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        breadcrumbs_json: String::new(),
        ts,
    })
}

fn parse_plain_line(
    line: &str,
    project: &str,
    source_file: &str,
    log_path: &str,
    log_line: u64,
    fallback_ts: &str,
) -> Option<RawParsed> {
    let re = plain_error_regex();
    let m = re.find(line)?;
    let matched_level = m.as_str().to_ascii_uppercase();

    let (level, message) = if let Some(caps) = level_prefix_regex().captures(line) {
        let lvl = caps
            .get(1)
            .map(|x| normalize_level(&x.as_str().to_ascii_uppercase()))
            .unwrap_or_else(|| normalize_level(&matched_level));
        let msg = caps
            .get(2)
            .map(|x| x.as_str().trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| line.to_string());
        (lvl, msg)
    } else {
        (normalize_level(&matched_level), line.to_string())
    };

    let location = extract_location(line).unwrap_or_default();

    Some(RawParsed {
        project: project.to_string(),
        owner: String::new(),
        level,
        message,
        raw_line: line.to_string(),
        source_file: source_file.to_string(),
        log_path: log_path.to_string(),
        log_line,
        location,
        stacktrace: String::new(),
        trace_id: String::new(),
        duration_ms: 0,
        breadcrumbs_json: String::new(),
        ts: fallback_ts.to_string(),
    })
}

fn normalize_level(raw: &str) -> String {
    match raw {
        "FATAL" | "CRIT" | "CRITICAL" | "SEVERE" => "FATAL".to_string(),
        "PANIC" => "PANIC".to_string(),
        _ => "ERROR".to_string(),
    }
}

fn value_to_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.trim().to_string(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

pub fn make_title(msg: &str) -> String {
    let single = msg.replace(['\r', '\n'], " ");
    let trimmed = single.trim();
    const MAX_CHARS: usize = 96;
    if trimmed.chars().count() <= MAX_CHARS {
        trimmed.to_string()
    } else {
        let mut out: String = trimmed.chars().take(MAX_CHARS - 1).collect();
        out.push('…');
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_plain_error_and_ignores_info() {
        let ts = "2026-12-31T00:00:00Z";
        assert!(parse_line("2026-12-31 01:02:03 INFO server started", "api", "app.log", ts).is_none());
        let ev = parse_line("2026-12-31 01:02:03 ERROR DB connection refused", "api", "app.log", ts)
            .expect("should parse plain error");
        assert_eq!(ev.project, "api");
        assert_eq!(ev.level, "ERROR");
        assert_eq!(ev.message, "DB connection refused");
    }

    #[test]
    fn extracts_locations_from_js_python_rust_and_json() {
        assert_eq!(
            extract_location("    at handleLogin (src/api/auth.ts:42:11)").as_deref(),
            Some("src/api/auth.ts:42:11")
        );
        assert_eq!(
            extract_location(r#"  File "app/worker.py", line 88, in run"#).as_deref(),
            Some("app/worker.py:88")
        );
        assert_eq!(
            extract_location(" --> src/main.rs:19:5").as_deref(),
            Some("src/main.rs:19:5")
        );

        let ts = "2026-12-31T00:00:00Z";
        let j = r#"{"level":50,"msg":"boom","stack":"Error: boom\n    at charge (src/pay.ts:10:4)"}"#;
        let ev = parse_line(j, "api", "api.log", ts).unwrap();
        assert_eq!(ev.location, "src/pay.ts:10:4");
        assert!(ev.stacktrace.contains("src/pay.ts:10:4"));

        let multi = "Error: fail\n    at a (src/a.ts:10:1)\n    at b (src/b.ts:20:2)\n    at a (src/a.ts:10:1)\n    at c (src/c.ts:30:3)";
        assert_eq!(
            extract_locations(multi, 3),
            vec!["src/a.ts:10:1", "src/b.ts:20:2", "src/c.ts:30:3"]
        );
    }

    #[test]
    fn parses_json_string_and_numeric_levels() {
        let ts = "2026-12-31T00:00:00Z";
        let info = r#"{"level":"info","msg":"ok"}"#;
        assert!(parse_line(info, "api", "api.log", ts).is_none());

        let err = r#"{"level":50,"msg":"timeout after 3000ms","time":"2026-12-31T01:00:00Z"}"#;
        let ev = parse_line(err, "api", "api.log", ts).expect("should parse pino error");
        assert_eq!(ev.level, "ERROR");
        assert_eq!(ev.message, "timeout after 3000ms");
        assert_eq!(ev.ts, "2026-12-31T01:00:00Z");

        let fatal = r#"{"severity":"critical","message":"out of memory"}"#;
        let ev2 = parse_line(fatal, "worker", "api.log", ts).expect("should parse critical");
        assert_eq!(ev2.project, "worker");
        assert_eq!(ev2.level, "FATAL");
    }
}
