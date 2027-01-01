use crate::parser::{make_title, ParsedEvent, RawParsed};
use regex::Regex;
use std::sync::OnceLock;

fn normalizers() -> &'static Vec<(Regex, &'static str)> {
    static RULES: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    RULES.get_or_init(|| {
        vec![
            // UUIDs
            (
                Regex::new(r"(?i)\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b")
                    .unwrap(),
                "<UUID>",
            ),
            // ISO-8601 timestamps
            (
                Regex::new(
                    r"\b\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:[.,]\d+)?(?:Z|[+-]\d{2}:?\d{2})?\b",
                )
                .unwrap(),
                "<TS>",
            ),
            // Memory addresses / 0x hex tokens
            (Regex::new(r"(?i)\b0x[0-9a-f]+\b").unwrap(), "<HEX>"),
            // Long hex hashes (16+ chars)
            (Regex::new(r"(?i)\b[0-9a-f]{16,}\b").unwrap(), "<HEX>"),
            // IPv4 addresses
            (
                Regex::new(r"\b\d{1,3}(?:\.\d{1,3}){3}(?::\d+)?\b").unwrap(),
                "<IP>",
            ),
            // Line:column suffixes
            (Regex::new(r":\d+(?::\d+)?\b").unwrap(), ":<NUM>"),
            // Standalone / numeric IDs
            (Regex::new(r"\b\d+\b").unwrap(), "<NUM>"),
        ]
    })
}

pub fn normalize_message(msg: &str) -> String {
    let mut out = msg.trim().to_string();
    for (re, replacement) in normalizers() {
        out = re.replace_all(&out, *replacement).into_owned();
    }
    out
}

pub fn compute_fingerprint(project: &str, level: &str, normalized_msg: &str) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(project.as_bytes());
    hasher.update(b"|");
    hasher.update(level.as_bytes());
    hasher.update(b"|");
    hasher.update(normalized_msg.as_bytes());
    hasher.finalize().to_hex().to_string()
}

pub fn enrich_event(raw: RawParsed) -> ParsedEvent {
    let normalized_msg = normalize_message(&raw.message);
    let fingerprint = compute_fingerprint(&raw.project, &raw.level, &normalized_msg);
    let title = make_title(&raw.message);
    ParsedEvent {
        project: raw.project,
        owner: raw.owner,
        level: raw.level,
        title,
        normalized_msg,
        raw_line: raw.raw_line,
        source_file: raw.source_file,
        log_path: raw.log_path,
        log_line: raw.log_line,
        location: raw.location,
        stacktrace: raw.stacktrace,
        trace_id: raw.trace_id,
        duration_ms: raw.duration_ms,
        breadcrumbs_json: raw.breadcrumbs_json,
        ts: raw.ts,
        fingerprint,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_errors_with_dynamic_tokens_share_fingerprint() {
        let a = normalize_message(
            "User 12345 failed request 550e8400-e29b-41d4-a716-446655440000 at 2026-12-31T01:02:03Z from 10.0.0.5:8080 (addr 0xdeadbeef)",
        );
        let b = normalize_message(
            "User 99999 failed request 11111111-2222-3333-4444-555555555555 at 2026-01-01T12:34:56Z from 192.168.1.9:3000 (addr 0x1234abcd)",
        );
        assert_eq!(a, b);
        assert_eq!(
            compute_fingerprint("api", "ERROR", &a),
            compute_fingerprint("api", "ERROR", &b)
        );
    }

    #[test]
    fn different_levels_or_projects_produce_different_fingerprints() {
        let norm = normalize_message("connection reset");
        assert_ne!(
            compute_fingerprint("api", "ERROR", &norm),
            compute_fingerprint("api", "FATAL", &norm)
        );
        assert_ne!(
            compute_fingerprint("api", "ERROR", &norm),
            compute_fingerprint("worker", "ERROR", &norm)
        );
    }
}
