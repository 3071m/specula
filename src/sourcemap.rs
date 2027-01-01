use serde::Deserialize;
use std::path::{Path, PathBuf};

#[derive(Debug, Deserialize)]
struct RawSourceMap {
    #[serde(default)]
    sources: Vec<String>,
    #[serde(default, rename = "sourceRoot")]
    source_root: String,
    #[serde(default)]
    mappings: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPos {
    pub source: String,
    pub line: u32,
    pub column: u32,
}

fn b64_val(b: u8) -> Option<i32> {
    match b {
        b'A'..=b'Z' => Some((b - b'A') as i32),
        b'a'..=b'z' => Some((b - b'a' + 26) as i32),
        b'0'..=b'9' => Some((b - b'0' + 52) as i32),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn decode_vlq_segment(seg: &str) -> Vec<i32> {
    let mut out = Vec::new();
    let bytes = seg.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let mut result = 0i32;
        let mut shift = 0u32;
        loop {
            if i >= bytes.len() {
                return out;
            }
            let Some(digit) = b64_val(bytes[i]) else {
                return out;
            };
            i += 1;
            result |= (digit & 31) << shift;
            shift += 5;
            if (digit & 32) == 0 {
                break;
            }
        }
        let val = result >> 1;
        out.push(if (result & 1) != 0 { -val } else { val });
    }
    out
}

/// Decodes SourceMap v3 JSON and maps 1-based `(gen_line, gen_col)` to original source position.
pub fn resolve_in_sourcemap(map_json: &str, gen_line: u32, gen_col: u32) -> Option<ResolvedPos> {
    if gen_line == 0 {
        return None;
    }
    let map: RawSourceMap = serde_json::from_str(map_json).ok()?;
    let target_line = (gen_line - 1) as usize;
    let target_col = gen_col.saturating_sub(1) as i32;

    let mut src_idx = 0i32;
    let mut orig_line = 0i32;
    let mut orig_col = 0i32;
    let mut best: Option<(i32, i32, i32)> = None;

    for (line_no, line_str) in map.mappings.split(';').enumerate() {
        let mut gen_col_acc = 0i32;
        for seg in line_str.split(',').filter(|s| !s.is_empty()) {
            let fields = decode_vlq_segment(seg);
            if fields.is_empty() {
                continue;
            }
            gen_col_acc += fields[0];
            if fields.len() >= 4 {
                src_idx += fields[1];
                orig_line += fields[2];
                orig_col += fields[3];
                if line_no == target_line && gen_col_acc <= target_col {
                    best = Some((src_idx, orig_line, orig_col));
                }
            }
        }
        if line_no == target_line {
            break;
        }
    }

    let (si, ol, oc) = best?;
    let raw_src = map.sources.get(si as usize)?;
    let source = if !map.source_root.is_empty() && !raw_src.starts_with('/') {
        format!("{}{}", map.source_root, raw_src)
    } else {
        raw_src.clone()
    };
    Some(ResolvedPos {
        source,
        line: (ol.max(0) as u32) + 1,
        column: (oc.max(0) as u32) + 1,
    })
}

fn parse_loc(location: &str) -> Option<(String, u32, u32)> {
    let mut parts = location.trim().rsplitn(3, ':');
    let last = parts.next()?;
    let mid = parts.next()?;
    if let Some(rest) = parts.next() {
        if let (Ok(col), Ok(line)) = (last.parse::<u32>(), mid.parse::<u32>()) {
            return Some((rest.to_string(), line, col));
        }
    }
    if let Ok(line) = last.parse::<u32>() {
        return Some((mid.to_string(), line, 1));
    }
    None
}

/// Resolves a minified JS/TS location using `.map` files in `map_dirs` on-demand (freed immediately).
pub fn resolve_location_with_dirs(location: &str, map_dirs: &[PathBuf]) -> Option<String> {
    if map_dirs.is_empty() || location.is_empty() {
        return None;
    }
    let (file, line, col) = parse_loc(location)?;
    let map_name = format!("{}.map", Path::new(&file).file_name()?.to_string_lossy());
    for dir in map_dirs {
        let candidate = dir.join(&map_name);
        if candidate.is_file() {
            let json = std::fs::read_to_string(&candidate).ok()?;
            let pos = resolve_in_sourcemap(&json, line, col)?;
            return Some(format!("{}:{}:{}", pos.source, pos.line, pos.column));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_vlq_mapping_to_original_source() {
        let map = r#"{"version":3,"sources":["src/app.ts"],"mappings":"AASI,MAEI"}"#;
        let pos1 = resolve_in_sourcemap(map, 1, 1).unwrap();
        assert_eq!((pos1.source.as_str(), pos1.line, pos1.column), ("src/app.ts", 10, 5));
        let pos2 = resolve_in_sourcemap(map, 1, 10).unwrap();
        assert_eq!((pos2.source.as_str(), pos2.line, pos2.column), ("src/app.ts", 12, 9));
    }

    #[test]
    fn resolves_from_map_dir_on_demand() {
        let dir = std::env::temp_dir().join(format!("specula_sm_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        std::fs::write(
            dir.join("bundle.js.map"),
            r#"{"version":3,"sources":["src/index.ts"],"mappings":"AASI"}"#,
        )
        .unwrap();
        let resolved =
            resolve_location_with_dirs("assets/bundle.js:1:1", std::slice::from_ref(&dir));
        assert_eq!(resolved.as_deref(), Some("src/index.ts:10:5"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
