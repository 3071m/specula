use anyhow::{Context, Result};
use regex::RegexSet;
use serde::Deserialize;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, Deserialize)]
pub struct AppConfig {
    pub db: Option<PathBuf>,
    pub cooldown_ms: Option<u64>,
    pub notify: Option<bool>,
    pub ingest_addr: Option<String>,
    pub ingest_token: Option<String>,
    pub retention_days: Option<u64>,
    pub prune_resolved_days: Option<u64>,
    pub max_events_per_issue: Option<usize>,
    pub prune_interval_hours: Option<u64>,
    #[serde(default)]
    pub source_map_dirs: Vec<PathBuf>,
    #[serde(default)]
    pub ignore_patterns: Vec<String>,
    #[serde(default)]
    pub projects: Vec<ProjectConfig>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ProjectConfig {
    pub name: String,
    #[serde(default)]
    pub owner: String,
    pub paths: Vec<String>,
    #[serde(default)]
    pub ignore_patterns: Vec<String>,
    #[serde(default)]
    pub source_map_dirs: Vec<PathBuf>,
    #[serde(default)]
    pub source_root: Option<PathBuf>,
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn default_db_path() -> PathBuf {
    home_dir().join(".hrs").join("hrs.db")
}

pub fn default_global_config_path() -> PathBuf {
    home_dir().join(".hrs").join("config.toml")
}

/// Precedence: explicit `--config` > `./hrs.toml` > `~/.hrs/config.toml`.
pub fn resolve_config_path(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = explicit {
        return Some(p.to_path_buf());
    }
    let local = PathBuf::from("hrs.toml");
    if local.is_file() {
        return Some(local);
    }
    let global = default_global_config_path();
    if global.is_file() {
        return Some(global);
    }
    None
}

pub fn load_config(path: &Path) -> Result<AppConfig> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read config {}", path.display()))?;
    let cfg: AppConfig = toml::from_str(&text)
        .with_context(|| format!("failed to parse TOML config {}", path.display()))?;
    Ok(cfg)
}

pub fn compile_ignore_set(global: &[String], local: &[String]) -> Result<RegexSet> {
    let combined: Vec<&str> = global
        .iter()
        .chain(local.iter())
        .map(|s| s.as_str())
        .filter(|s| !s.trim().is_empty())
        .collect();
    if combined.is_empty() {
        return Ok(RegexSet::empty());
    }
    RegexSet::new(combined).context("invalid regex in ignore_patterns")
}

pub fn default_config_template() -> &'static str {
    r#"# hrs — Local log watcher & TUI error tracker configuration
# Search order: ./hrs.toml -> ~/.hrs/config.toml (override with --config)

# db = "C:/Users/you/.hrs/hrs.db"
cooldown_ms = 2500
notify = true
retention_days = 30
prune_resolved_days = 14
max_events_per_issue = 200
prune_interval_hours = 6

# Global regex patterns dropped BEFORE writing to SQLite
ignore_patterns = [
    "(?i)healthcheck",
    "(?i)favicon\\.ico",
]

[[projects]]
name = "api"
owner = "your-name"
paths = ["./logs/api*.log"]
# source_root = "./src"
ignore_patterns = []

# [[projects]]
# name = "worker"
# owner = "backend"
# paths = ["../worker/logs/*.log"]
# ignore_patterns = ["(?i)retrying transient"]
"#
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_template_and_compiles_ignore_set() {
        let cfg: AppConfig = toml::from_str(default_config_template()).unwrap();
        assert_eq!(cfg.cooldown_ms, Some(2500));
        assert_eq!(cfg.notify, Some(true));
        assert_eq!(cfg.projects.len(), 1);
        assert_eq!(cfg.projects[0].name, "api");

        let re = compile_ignore_set(&cfg.ignore_patterns, &["transient".into()]).unwrap();
        assert!(re.is_match("GET /healthcheck failed"));
        assert!(re.is_match("retrying transient error"));
        assert!(!re.is_match("DB connection refused"));
    }

    #[test]
    fn parses_project_source_root() {
        let raw = r#"
[[projects]]
name = "web"
paths = ["./logs/web.log"]
source_root = "./apps/web"
"#;
        let cfg: AppConfig = toml::from_str(raw).unwrap();
        assert_eq!(cfg.projects[0].source_root, Some(PathBuf::from("./apps/web")));
    }
}
