use crate::db::IssueAlert;
use notify_rust::Notification;
use std::time::{Duration, Instant};

#[derive(Debug, Default)]
struct PendingSummary {
    new_count: usize,
    regressed_count: usize,
    sample: Option<(String, String, String, String)>, // (project, owner, level, title)
}

impl PendingSummary {
    fn is_empty(&self) -> bool {
        self.new_count == 0 && self.regressed_count == 0
    }

    fn push(&mut self, alert: &IssueAlert) {
        match alert {
            IssueAlert::NewIssue {
                project,
                owner,
                level,
                title,
            } => {
                self.new_count += 1;
                if self.sample.is_none() {
                    self.sample = Some((project.clone(), owner.clone(), level.clone(), title.clone()));
                }
            }
            IssueAlert::Regressed {
                project,
                owner,
                level,
                title,
            } => {
                self.regressed_count += 1;
                if self.sample.is_none() {
                    self.sample = Some((project.clone(), owner.clone(), level.clone(), title.clone()));
                }
            }
        }
    }

    fn take_message(&mut self) -> Option<(String, String)> {
        if self.is_empty() {
            return None;
        }
        let total = self.new_count + self.regressed_count;
        let out = if total == 1 {
            let (project, owner, level, title) = self.sample.take().unwrap_or_else(|| {
                (
                    "default".to_string(),
                    String::new(),
                    "ERROR".to_string(),
                    "Issue detected".to_string(),
                )
            });
            let tag = if owner.is_empty() {
                project
            } else {
                format!("{project}/{owner}")
            };
            let prefix = if self.regressed_count == 1 {
                "regressed"
            } else {
                "new"
            };
            (format!("specula [{tag} {prefix} {level}]"), title)
        } else {
            let mut parts = Vec::new();
            if self.new_count > 0 {
                parts.push(format!("{} new", self.new_count));
            }
            if self.regressed_count > 0 {
                parts.push(format!("{} regressed", self.regressed_count));
            }
            let sample_line = self
                .sample
                .take()
                .map(|(p, o, _, t)| {
                    if o.is_empty() {
                        format!("\n[{p}] {t}")
                    } else {
                        format!("\n[{p}/{o}] {t}")
                    }
                })
                .unwrap_or_default();
            (
                "specula alert burst".to_string(),
                format!("{} issues detected{sample_line}", parts.join(", ")),
            )
        };
        self.new_count = 0;
        self.regressed_count = 0;
        Some(out)
    }
}

pub struct Notifier {
    enabled: bool,
    cooldown: Duration,
    last_sent: Option<Instant>,
    pending: PendingSummary,
}

impl Notifier {
    pub fn new(enabled: bool, cooldown: Duration) -> Self {
        Self {
            enabled,
            cooldown,
            last_sent: None,
            pending: PendingSummary::default(),
        }
    }

    pub fn push_and_maybe_flush(
        &mut self,
        alerts: &[IssueAlert],
        now: Instant,
    ) -> Option<(String, String)> {
        if !self.enabled || alerts.is_empty() {
            return None;
        }
        for alert in alerts {
            self.pending.push(alert);
        }
        self.maybe_flush_at(now)
    }

    pub fn maybe_flush_at(&mut self, now: Instant) -> Option<(String, String)> {
        if !self.enabled || self.pending.is_empty() {
            return None;
        }
        if let Some(last) = self.last_sent {
            if now.saturating_duration_since(last) < self.cooldown {
                return None;
            }
        }
        let msg = self.pending.take_message()?;
        self.last_sent = Some(now);
        Some(msg)
    }

    /// Spawns a short-lived helper process (`specula notify ...`) so WinRT / COM
    /// notification DLLs are NEVER loaded into the long-running `watch` process.
    pub fn send_desktop(summary: &str, body: &str) {
        if let Ok(exe) = std::env::current_exe() {
            let mut cmd = std::process::Command::new(exe);
            cmd.args(["notify", "--title", summary, "--body", body])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                cmd.creation_flags(CREATE_NO_WINDOW);
            }
            if cmd.spawn().is_ok() {
                return;
            }
        }
        Self::send_desktop_inline(summary, body);
    }

    pub fn send_desktop_inline(summary: &str, body: &str) {
        if let Err(err) = Notification::new()
            .summary(summary)
            .body(body)
            .appname("specula")
            .action("open", "Open specula ui")
            .show()
        {
            eprintln!("[specula] notify failed: {err}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cooldown_suppresses_and_coalesces_burst() {
        let mut n = Notifier::new(true, Duration::from_millis(2500));
        let t0 = Instant::now();

        let first = n.push_and_maybe_flush(
            &[IssueAlert::NewIssue {
                project: "api".into(),
                owner: "nonpo".into(),
                level: "ERROR".into(),
                title: "first boom".into(),
            }],
            t0,
        );
        let (t, _) = first.unwrap();
        assert!(t.contains("specula [api/nonpo new ERROR]"));

        let second = n.push_and_maybe_flush(
            &[
                IssueAlert::NewIssue {
                    project: "api".into(),
                    owner: "nonpo".into(),
                    level: "ERROR".into(),
                    title: "second".into(),
                },
                IssueAlert::Regressed {
                    project: "worker".into(),
                    owner: "team".into(),
                    level: "FATAL".into(),
                    title: "third".into(),
                },
            ],
            t0 + Duration::from_millis(500),
        );
        assert!(second.is_none());

        let flushed = n.maybe_flush_at(t0 + Duration::from_millis(2600));
        let (title, body) = flushed.expect("should flush summary");
        assert!(title.contains("specula alert burst"));
        assert!(body.contains("1 new, 1 regressed"));
    }
}
