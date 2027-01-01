use crate::fingerprint::enrich_event;
use crate::parser::{extract_location, make_title, ParsedEvent, RawParsed};
use crate::sourcemap::resolve_location_with_dirs;
use chrono::Utc;
use regex::RegexSet;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

const MAX_BODY_BYTES: usize = 64 * 1024;
const MAX_STACK_BYTES: usize = 8 * 1024;
const MAX_BREADCRUMBS: usize = 20;
const MAX_BREADCRUMB_JSON_BYTES: usize = 4 * 1024;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Breadcrumb {
    #[serde(default)]
    pub ts: String,
    #[serde(default, rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub msg: String,
}

#[derive(Debug, Deserialize)]
pub struct IngestPayload {
    pub project: Option<String>,
    pub owner: Option<String>,
    pub level: Option<String>,
    pub message: Option<String>,
    pub msg: Option<String>,
    pub location: Option<String>,
    pub stack: Option<String>,
    pub source: Option<String>,
    pub trace_id: Option<String>,
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub breadcrumbs: Vec<Breadcrumb>,
    pub ts: Option<String>,
}

pub struct IngestConfig {
    pub addr: String,
    pub token: Option<String>,
    pub global_ignore: Arc<RegexSet>,
    pub global_map_dirs: Arc<Vec<PathBuf>>,
    pub project_map_dirs: Arc<HashMap<String, Vec<PathBuf>>>,
    pub quiet: bool,
}

pub fn serialize_breadcrumbs(items: &[Breadcrumb]) -> String {
    if items.is_empty() {
        return String::new();
    }
    let slice = if items.len() > MAX_BREADCRUMBS {
        &items[items.len() - MAX_BREADCRUMBS..]
    } else {
        items
    };
    let mut json = serde_json::to_string(slice).unwrap_or_default();
    if json.len() > MAX_BREADCRUMB_JSON_BYTES {
        // Drop oldest entries until under byte limit
        let mut trimmed: Vec<&Breadcrumb> = slice.iter().collect();
        while trimmed.len() > 1 {
            trimmed.remove(0);
            let candidate = serde_json::to_string(&trimmed).unwrap_or_default();
            if candidate.len() <= MAX_BREADCRUMB_JSON_BYTES {
                json = candidate;
                break;
            }
        }
    }
    json
}

pub fn spawn_ingest_server(cfg: IngestConfig, tx: Sender<ParsedEvent>) -> std::io::Result<()> {
    let listener = TcpListener::bind(&cfg.addr)?;
    if !cfg.quiet {
        println!("[hrs] ingest listening on http://{}/ingest", cfg.addr);
    }

    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
            handle_conn(stream, &cfg, &tx);
        }
    });
    Ok(())
}

fn handle_conn(mut stream: TcpStream, cfg: &IngestConfig, tx: &Sender<ParsedEvent>) {
    let mut buf = Vec::with_capacity(2048);
    let mut tmp = [0u8; 2048];
    let header_end;

    loop {
        match stream.read(&mut tmp) {
            Ok(0) => return,
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = find_header_end(&buf) {
                    header_end = pos;
                    break;
                }
                if buf.len() > 16 * 1024 {
                    write_resp(
                        &mut stream,
                        "431 Request Header Fields Too Large",
                        r#"{"ok":false}"#,
                    );
                    return;
                }
            }
            Err(_) => return,
        }
    }

    let head = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = head.lines();
    let req_line = lines.next().unwrap_or("");
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("").split('?').next().unwrap_or("");

    let mut content_length: usize = 0;
    let mut auth_token: Option<String> = None;

    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            if key == "content-length" {
                content_length = val.parse().unwrap_or(0);
            } else if key == "x-hrs-token" {
                auth_token = Some(val.to_string());
            } else if key == "authorization" {
                if let Some(stripped) = val
                    .strip_prefix("Bearer ")
                    .or_else(|| val.strip_prefix("bearer "))
                {
                    auth_token = Some(stripped.trim().to_string());
                }
            }
        }
    }

    if method == "OPTIONS" {
        write_resp(&mut stream, "204 No Content", "");
        return;
    }

    if method == "GET" && path == "/health" {
        write_resp(&mut stream, "200 OK", r#"{"ok":true}"#);
        return;
    }

    if method != "POST" || path != "/ingest" {
        write_resp(&mut stream, "404 Not Found", r#"{"ok":false,"error":"not found"}"#);
        return;
    }

    if let Some(ref expected) = cfg.token {
        if !expected.is_empty() && auth_token.as_deref() != Some(expected.as_str()) {
            write_resp(&mut stream, "401 Unauthorized", r#"{"ok":false,"error":"unauthorized"}"#);
            return;
        }
    }

    if content_length > MAX_BODY_BYTES {
        write_resp(
            &mut stream,
            "413 Payload Too Large",
            r#"{"ok":false,"error":"body too large"}"#,
        );
        return;
    }

    let body_start = header_end + 4;
    while buf.len().saturating_sub(body_start) < content_length {
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(_) => break,
        }
        if buf.len() > body_start + MAX_BODY_BYTES {
            write_resp(&mut stream, "413 Payload Too Large", r#"{"ok":false}"#);
            return;
        }
    }

    let end = (body_start + content_length).min(buf.len());
    let body = &buf[body_start..end];
    let payload: IngestPayload = match serde_json::from_slice(body) {
        Ok(p) => p,
        Err(_) => {
            write_resp(&mut stream, "400 Bad Request", r#"{"ok":false,"error":"invalid json"}"#);
            return;
        }
    };

    let message = payload
        .message
        .or(payload.msg)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_default();
    if message.is_empty() {
        write_resp(
            &mut stream,
            "400 Bad Request",
            r#"{"ok":false,"error":"message required"}"#,
        );
        return;
    }

    if cfg.global_ignore.is_match(&message) {
        write_resp(&mut stream, "202 Accepted", r#"{"ok":true,"ignored":true}"#);
        return;
    }

    let mut stacktrace = payload.stack.unwrap_or_default();
    if stacktrace.len() > MAX_STACK_BYTES {
        stacktrace.truncate(MAX_STACK_BYTES);
    }
    let project = payload
        .project
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "default".to_string());

    let mut location = payload
        .location
        .filter(|s| !s.trim().is_empty())
        .or_else(|| extract_location(&stacktrace))
        .or_else(|| extract_location(&message))
        .unwrap_or_default();

    // Resolve minified JS/TS position via local `.map` files on demand
    if !location.is_empty() {
        let mut dirs: Vec<PathBuf> = Vec::new();
        if let Some(pd) = cfg.project_map_dirs.get(&project) {
            dirs.extend(pd.iter().cloned());
        }
        dirs.extend(cfg.global_map_dirs.iter().cloned());
        if let Some(mapped) = resolve_location_with_dirs(&location, &dirs) {
            location = mapped;
        }
    }

    let level = payload
        .level
        .unwrap_or_else(|| "ERROR".to_string())
        .trim()
        .to_ascii_uppercase();
    let owner = payload.owner.unwrap_or_default();
    let source = payload
        .source
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "http".to_string());
    let ts = payload
        .ts
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| Utc::now().to_rfc3339());
    let breadcrumbs_json = serialize_breadcrumbs(&payload.breadcrumbs);

    let ev = enrich_event(RawParsed {
        project,
        owner,
        level,
        raw_line: make_title(&message),
        message,
        source_file: source.clone(),
        log_path: source,
        log_line: 0,
        location,
        stacktrace,
        trace_id: payload.trace_id.unwrap_or_default(),
        duration_ms: payload.duration_ms.unwrap_or(0),
        breadcrumbs_json,
        ts,
    });

    if tx.send(ev).is_ok() {
        write_resp(&mut stream, "202 Accepted", r#"{"ok":true}"#);
    } else {
        write_resp(&mut stream, "503 Service Unavailable", r#"{"ok":false}"#);
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn write_resp(stream: &mut TcpStream, status: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: application/json\r\n\
         Access-Control-Allow-Origin: *\r\n\
         Access-Control-Allow-Methods: GET, POST, OPTIONS\r\n\
         Access-Control-Allow-Headers: Content-Type, Authorization, X-Hrs-Token\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caps_breadcrumbs_at_20_items() {
        let items: Vec<Breadcrumb> = (0..30)
            .map(|i| Breadcrumb {
                ts: format!("10:00:{i:02}"),
                kind: "click".into(),
                msg: format!("btn-{i}"),
            })
            .collect();
        let json = serialize_breadcrumbs(&items);
        let parsed: Vec<Breadcrumb> = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.len(), 20);
        assert_eq!(parsed[0].msg, "btn-10");
        assert_eq!(parsed[19].msg, "btn-29");
    }
}
