mod config;
mod db;
mod fingerprint;
mod ingest;
mod notifier;
mod parser;
mod sourcemap;
mod ui;
mod watcher;

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};
use db::{Database, StatusFilter};
use std::path::PathBuf;
use std::time::Duration;
use watcher::ProjectWatchSpec;

#[derive(Parser)]
#[command(name = "specula", version, about = "specula — lightweight local TUI log watcher")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Create a starter specula.toml config file
    Init {
        /// Output config path (defaults to ./specula.toml)
        #[arg(long)]
        path: Option<PathBuf>,
        /// Overwrite existing config file
        #[arg(long, default_value_t = false)]
        force: bool,
    },
    /// Watch log files or globs in the background (uses specula.toml when paths omitted)
    Watch {
        /// Optional file paths or glob patterns (overrides config projects)
        paths: Vec<String>,
        /// Config file path (defaults to ./specula.toml -> ~/.specula/config.toml)
        #[arg(long)]
        config: Option<PathBuf>,
        /// Project tag when watching positional paths
        #[arg(long)]
        project: Option<String>,
        /// Project owner tag when watching positional paths
        #[arg(long)]
        owner: Option<String>,
        /// SQLite DB path (defaults to config db or ~/.specula/specula.db)
        #[arg(long)]
        db: Option<PathBuf>,
        /// Desktop notification cooldown in milliseconds
        #[arg(long)]
        cooldown_ms: Option<u64>,
        /// Disable desktop notifications
        #[arg(long, default_value_t = false)]
        no_notify: bool,
        /// Read existing file contents from byte 0 when no saved offset exists
        #[arg(long, default_value_t = false)]
        from_start: bool,
        /// Optional HTTP ingest address (e.g. 127.0.0.1:4319)
        #[arg(long)]
        ingest: Option<String>,
    },
    /// Open interactive Terminal UI
    Ui {
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long)]
        db: Option<PathBuf>,
    },
    /// List stored issues
    List {
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long)]
        db: Option<PathBuf>,
        #[arg(long)]
        project: Option<String>,
        #[arg(long, default_value = "open")]
        status: String,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Mark an issue resolved by fingerprint or prefix
    Resolve {
        fingerprint: String,
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long)]
        db: Option<PathBuf>,
    },
    /// Delete old events and stale resolved issues to keep specula.db compact
    Prune {
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long)]
        db: Option<PathBuf>,
        #[arg(long)]
        days: Option<u64>,
        #[arg(long)]
        resolved_days: Option<u64>,
        #[arg(long)]
        max_per_issue: Option<usize>,
        #[arg(long, default_value_t = false)]
        vacuum: bool,
    },
    /// Internal helper to show a desktop toast without loading WinRT DLLs into `watch`
    #[command(hide = true)]
    Notify {
        #[arg(long)]
        title: String,
        #[arg(long)]
        body: String,
    },
}

fn load_opt_config(explicit: Option<&PathBuf>) -> Result<Option<(PathBuf, config::AppConfig)>> {
    let Some(path) = config::resolve_config_path(explicit.map(|p| p.as_path())) else {
        return Ok(None);
    };
    let cfg = config::load_config(&path)?;
    Ok(Some((path, cfg)))
}

fn resolve_db_path(cli_db: Option<PathBuf>, cfg: Option<&config::AppConfig>) -> PathBuf {
    cli_db
        .or_else(|| cfg.and_then(|c| c.db.clone()))
        .unwrap_or_else(config::default_db_path)
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Init { path, force } => {
            let out = path.unwrap_or_else(|| PathBuf::from("specula.toml"));
            if out.exists() && !force {
                bail!("{} already exists (use --force to overwrite)", out.display());
            }
            if let Some(parent) = out.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)?;
                }
            }
            std::fs::write(&out, config::default_config_template())?;
            println!("[specula] created {}", out.display());
        }
        Commands::Watch {
            paths,
            config: config_path,
            project,
            owner,
            db,
            cooldown_ms,
            no_notify,
            from_start,
            ingest,
        } => {
            let loaded = load_opt_config(config_path.as_ref())?;
            if let Some((ref p, _)) = loaded {
                println!("[specula] config {}", p.display());
            }
            let app_cfg = loaded.as_ref().map(|(_, c)| c);

            let global_ignore = app_cfg
                .map(|c| c.ignore_patterns.clone())
                .unwrap_or_default();

            let projects = if !paths.is_empty() {
                vec![ProjectWatchSpec {
                    name: project.unwrap_or_else(|| "default".to_string()),
                    owner: owner.unwrap_or_default(),
                    patterns: paths,
                    ignore_patterns: Vec::new(),
                    source_map_dirs: Vec::new(),
                }]
            } else if let Some(c) = app_cfg {
                if c.projects.is_empty() {
                    bail!("no [[projects]] found in config and no paths passed on CLI");
                }
                c.projects
                    .iter()
                    .map(|p| ProjectWatchSpec {
                        name: p.name.clone(),
                        owner: p.owner.clone(),
                        patterns: p.paths.clone(),
                        ignore_patterns: p.ignore_patterns.clone(),
                        source_map_dirs: p.source_map_dirs.clone(),
                    })
                    .collect()
            } else {
                bail!("no paths provided and no specula.toml found (run `specula init` first)");
            };

            let cooldown = Duration::from_millis(
                cooldown_ms
                    .or_else(|| app_cfg.and_then(|c| c.cooldown_ms))
                    .unwrap_or(2500),
            );
            let notify_enabled = !no_notify && app_cfg.and_then(|c| c.notify).unwrap_or(true);
            let db_path = resolve_db_path(db, app_cfg);
            let mut database = Database::open(&db_path)?;

            let ingest_addr = ingest.or_else(|| app_cfg.and_then(|c| c.ingest_addr.clone()));
            let ingest_token = app_cfg.and_then(|c| c.ingest_token.clone());
            let global_source_map_dirs = app_cfg
                .map(|c| c.source_map_dirs.clone())
                .unwrap_or_default();
            let retention = db::RetentionPolicy {
                retention_days: app_cfg.and_then(|c| c.retention_days).unwrap_or(30),
                prune_resolved_days: app_cfg.and_then(|c| c.prune_resolved_days).unwrap_or(14),
                max_events_per_issue: app_cfg.and_then(|c| c.max_events_per_issue).unwrap_or(200),
            };
            let prune_interval = Duration::from_secs(
                app_cfg
                    .and_then(|c| c.prune_interval_hours)
                    .unwrap_or(6)
                    * 3600,
            );

            watcher::run_watch(
                &mut database,
                watcher::WatchConfig {
                    projects,
                    global_ignore_patterns: global_ignore,
                    global_source_map_dirs,
                    from_start,
                    cooldown,
                    notify_enabled,
                    ingest_addr,
                    ingest_token,
                    retention,
                    prune_interval,
                },
            )?;
        }
        Commands::Ui { config: config_path, db } => {
            let loaded = load_opt_config(config_path.as_ref())?;
            let db_path = resolve_db_path(db, loaded.as_ref().map(|(_, c)| c));
            let database = Database::open(&db_path)?;
            ui::run_ui(&database, &db_path)?;
        }
        Commands::List {
            config: config_path,
            db,
            project,
            status,
            limit,
        } => {
            let loaded = load_opt_config(config_path.as_ref())?;
            let db_path = resolve_db_path(db, loaded.as_ref().map(|(_, c)| c));
            let database = Database::open(&db_path)?;
            let filter = match status.to_ascii_lowercase().as_str() {
                "all" => StatusFilter::All,
                "open" => StatusFilter::Open,
                "resolved" => StatusFilter::Resolved,
                other => bail!("invalid status '{other}' (expected open, resolved, all)"),
            };
            let rows = database.list_issues(filter, project.as_deref(), "", limit)?;
            if rows.is_empty() {
                println!("No issues found.");
            } else {
                for r in rows {
                    let proj = if r.owner.is_empty() {
                        r.project.clone()
                    } else {
                        format!("{}/{}", r.project, r.owner)
                    };
                    let loc = if !r.location.is_empty() {
                        r.location.clone()
                    } else if r.log_line > 0 {
                        format!("{}:L{}", r.source_file, r.log_line)
                    } else {
                        r.source_file.clone()
                    };
                    println!(
                        "{} | {:<16} | {:<8} | {:<5} | x{:<5} | {:<24} | {}",
                        &r.fingerprint[..r.fingerprint.len().min(12)],
                        proj,
                        r.status,
                        r.level,
                        r.count,
                        loc,
                        r.title
                    );
                }
            }
        }
        Commands::Resolve {
            fingerprint,
            config: config_path,
            db,
        } => {
            let loaded = load_opt_config(config_path.as_ref())?;
            let db_path = resolve_db_path(db, loaded.as_ref().map(|(_, c)| c));
            let database = Database::open(&db_path)?;
            let n = database.set_status(&fingerprint, "resolved")?;
            println!("Resolved {n} issue(s).");
        }
        Commands::Prune {
            config: config_path,
            db,
            days,
            resolved_days,
            max_per_issue,
            vacuum,
        } => {
            let loaded = load_opt_config(config_path.as_ref())?;
            let app_cfg = loaded.as_ref().map(|(_, c)| c);
            let db_path = resolve_db_path(db, app_cfg);
            let mut database = Database::open(&db_path)?;
            let policy = db::RetentionPolicy {
                retention_days: days
                    .or_else(|| app_cfg.and_then(|c| c.retention_days))
                    .unwrap_or(30),
                prune_resolved_days: resolved_days
                    .or_else(|| app_cfg.and_then(|c| c.prune_resolved_days))
                    .unwrap_or(14),
                max_events_per_issue: max_per_issue
                    .or_else(|| app_cfg.and_then(|c| c.max_events_per_issue))
                    .unwrap_or(200),
            };
            let stats = database.prune(&policy, vacuum)?;
            println!(
                "Pruned: {} old event(s), {} excess event(s), {} resolved issue(s).",
                stats.deleted_old_events,
                stats.deleted_excess_events,
                stats.deleted_resolved_issues
            );
        }
        Commands::Notify { title, body } => {
            notifier::Notifier::send_desktop_inline(&title, &body);
        }
    }
    Ok(())
}
