use crate::context::{self, CodeSnippet};
use crate::db::{Database, EventRow, IssueRow, StatusFilter};
use anyhow::Result;
use crossterm::{
    event::{
        self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind,
        MouseButton, MouseEventKind,
    },
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Cell, Clear, Paragraph, Row, Table, TableState, Wrap},
    Terminal,
};
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatcherStatus {
    Disabled,
    Running,
    Failed(String),
}

impl WatcherStatus {
    fn badge(&self) -> (&'static str, Color) {
        match self {
            WatcherStatus::Disabled => ("[off]", Color::DarkGray),
            WatcherStatus::Running => ("[ok]", Color::Green),
            WatcherStatus::Failed(_) => ("[ERR]", Color::LightRed),
        }
    }
}

struct AppState {
    filter: StatusFilter,
    projects: Vec<String>,
    project_idx: Option<usize>, // None = all projects
    query: String,
    search_mode: bool,
    detail_mode: bool,
    detail_scroll: u16,
    detail_max_scroll: u16,
    show_help: bool,
    issues: Vec<IssueRow>,
    events: Vec<EventRow>,
    source_roots: HashMap<String, PathBuf>,
    watcher_status: Arc<Mutex<WatcherStatus>>,
    last_watcher_err: Option<String>,
    last_db_err: Option<String>,
    detail_snippet: Option<CodeSnippet>,
    cached_snippet_key: Option<(String, String)>,
    table_state: TableState,
    table_area: Rect,
    footer_area: Rect,
    last_refresh: Instant,
    db_label: String,
    toast_msg: Option<(String, Instant)>,
}

impl AppState {
    fn new(
        db_path: &Path,
        source_roots: HashMap<String, PathBuf>,
        watcher_status: Arc<Mutex<WatcherStatus>>,
    ) -> Self {
        Self {
            filter: StatusFilter::Open,
            projects: Vec::new(),
            project_idx: None,
            query: String::new(),
            search_mode: false,
            detail_mode: false,
            detail_scroll: 0,
            detail_max_scroll: 0,
            show_help: false,
            issues: Vec::new(),
            events: Vec::new(),
            source_roots,
            watcher_status,
            last_watcher_err: None,
            last_db_err: None,
            detail_snippet: None,
            cached_snippet_key: None,
            table_state: TableState::default(),
            table_area: Rect::default(),
            footer_area: Rect::default(),
            last_refresh: Instant::now() - Duration::from_secs(10),
            db_label: db_path.display().to_string(),
            toast_msg: None,
        }
    }

    fn current_watcher_status(&self) -> WatcherStatus {
        self.watcher_status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn set_db_error(&mut self, msg: String) {
        if self.last_db_err.as_deref() != Some(msg.as_str()) {
            self.toast_msg = Some((format!("db error: {msg}"), Instant::now()));
            self.last_db_err = Some(msg);
        }
    }

    fn poll_watcher_status(&mut self) {
        if let WatcherStatus::Failed(msg) = self.current_watcher_status() {
            if self.last_watcher_err.as_deref() != Some(msg.as_str()) {
                self.toast_msg = Some((format!("watcher error: {msg}"), Instant::now()));
                self.last_watcher_err = Some(msg);
            }
        }
    }

    fn project_source_root(&self, project: &str) -> Option<&Path> {
        self.source_roots.get(project).map(|p| p.as_path())
    }

    fn sync_detail_snippet(&mut self) {
        let Some(issue) = self.selected_issue() else {
            self.detail_snippet = None;
            self.cached_snippet_key = None;
            return;
        };
        let key = (issue.fingerprint.clone(), issue.location.clone());
        if self.cached_snippet_key.as_ref() == Some(&key) {
            return;
        }
        let root = self.project_source_root(&issue.project);
        let sn = context::collect_snippets(issue, root, 1, 5)
            .into_iter()
            .next();
        self.detail_snippet = sn;
        self.cached_snippet_key = Some(key);
    }

    fn selected_issue(&self) -> Option<&IssueRow> {
        self.table_state
            .selected()
            .and_then(|i| self.issues.get(i))
    }

    fn active_project(&self) -> Option<&str> {
        self.project_idx
            .and_then(|i| self.projects.get(i))
            .map(|s| s.as_str())
    }

    fn cycle_project(&mut self) {
        if self.projects.is_empty() {
            self.project_idx = None;
            return;
        }
        self.project_idx = match self.project_idx {
            None => Some(0),
            Some(i) if i + 1 < self.projects.len() => Some(i + 1),
            Some(_) => None,
        };
    }

    fn refresh(&mut self, db: &Database) {
        let mut saw_err = false;
        match db.list_projects() {
            Ok(projs) => {
                let prev = self.active_project().map(|s| s.to_string());
                self.projects = projs;
                self.project_idx = prev.and_then(|p| self.projects.iter().position(|x| x == &p));
            }
            Err(err) => {
                saw_err = true;
                self.set_db_error(err.to_string());
            }
        }

        match db.list_issues(self.filter, self.active_project(), &self.query, 500) {
            Ok(rows) => {
                let prev_fp = self.selected_issue().map(|r| r.fingerprint.clone());
                self.issues = rows;

                if self.issues.is_empty() {
                    self.table_state.select(None);
                    self.events.clear();
                    self.detail_snippet = None;
                    self.cached_snippet_key = None;
                } else {
                    let idx = prev_fp
                        .and_then(|fp| self.issues.iter().position(|r| r.fingerprint == fp))
                        .unwrap_or_else(|| {
                            self.table_state
                                .selected()
                                .unwrap_or(0)
                                .min(self.issues.len() - 1)
                        });
                    self.table_state.select(Some(idx));
                    if let Some(issue) = self.issues.get(idx) {
                        match db.get_events(&issue.fingerprint, 6) {
                            Ok(evs) => self.events = evs,
                            Err(err) => {
                                saw_err = true;
                                self.set_db_error(err.to_string());
                            }
                        }
                    }
                    if self.detail_mode {
                        self.sync_detail_snippet();
                    }
                }
            }
            Err(err) => {
                saw_err = true;
                self.set_db_error(err.to_string());
            }
        }
        if !saw_err {
            self.last_db_err = None;
        }
        self.last_refresh = Instant::now();
    }

    fn move_selection(&mut self, db: &Database, delta: isize) {
        if self.issues.is_empty() {
            return;
        }
        let cur = self.table_state.selected().unwrap_or(0) as isize;
        let next = (cur + delta).clamp(0, self.issues.len() as isize - 1) as usize;
        self.select_index(db, next);
    }

    fn toggle_resolve(&mut self, db: &Database) {
        if let Some(issue) = self.selected_issue() {
            let target = if issue.status == "resolved" {
                "open"
            } else {
                "resolved"
            };
            if let Err(err) = db.set_status(&issue.fingerprint, target) {
                self.toast_msg = Some((format!("resolve failed: {err}"), Instant::now()));
                return;
            }
            self.refresh(db);
        }
    }

    fn select_index(&mut self, db: &Database, idx: usize) {
        if self.issues.is_empty() {
            return;
        }
        let next = idx.min(self.issues.len() - 1);
        self.table_state.select(Some(next));
        self.detail_scroll = 0;
        if let Some(issue) = self.issues.get(next) {
            match db.get_events(&issue.fingerprint, 6) {
                Ok(evs) => self.events = evs,
                Err(err) => self.set_db_error(err.to_string()),
            }
        }
    }

    fn select_top(&mut self, db: &Database) {
        self.select_index(db, 0);
    }

    fn select_bottom(&mut self, db: &Database) {
        if !self.issues.is_empty() {
            self.select_index(db, self.issues.len() - 1);
        }
    }

    fn force_refresh(&mut self, db: &Database) {
        self.refresh(db);
        self.toast_msg = Some((
            format!("refreshed ({} issues)", self.issues.len()),
            Instant::now(),
        ));
    }

    fn open_path_in_editor(&mut self, path: &str, line: i64) {
        if path.is_empty() {
            return;
        }
        // Try VS Code `--goto path:line`, fall back to notepad on Windows
        let target = format!("{path}:{line}");
        let ok = Command::new("code")
            .args(["--goto", &target])
            .spawn()
            .is_ok();
        if ok {
            self.toast_msg = Some((format!("opened {target} in VS Code"), Instant::now()));
        } else if cfg!(windows) {
            let _ = Command::new("notepad").arg(path).spawn();
            self.toast_msg = Some((format!("opened {path} in Notepad"), Instant::now()));
        } else {
            self.toast_msg = Some(("no editor found (install `code`)".into(), Instant::now()));
        }
    }

    fn open_in_editor(&mut self) {
        let Some(issue) = self.selected_issue() else {
            return;
        };
        let root = self.project_source_root(&issue.project);
        let (path, line) = if let Some((resolved, target_line)) =
            context::resolve_first_location(issue, root)
        {
            (resolved.display().to_string(), target_line as i64)
        } else {
            let fallback = if !issue.log_path.is_empty() {
                issue.log_path.clone()
            } else {
                issue.source_file.clone()
            };
            (fallback, issue.log_line.max(1))
        };
        self.open_path_in_editor(&path, line);
    }

    fn open_log_file(&mut self) {
        let Some(issue) = self.selected_issue() else {
            return;
        };
        let path = if !issue.log_path.is_empty() {
            issue.log_path.clone()
        } else {
            issue.source_file.clone()
        };
        let line = issue.log_line.max(1);
        self.open_path_in_editor(&path, line);
    }

    fn copy_fingerprint(&mut self) {
        let Some(issue) = self.selected_issue() else {
            return;
        };
        let fp = issue.fingerprint.clone();
        let short = &fp[..fp.len().min(16)];
        match arboard::Clipboard::new().and_then(|mut cb| cb.set_text(fp.clone())) {
            Ok(()) => {
                self.toast_msg = Some((format!("copied fingerprint {short}"), Instant::now()));
            }
            Err(err) => {
                self.toast_msg = Some((format!("clipboard error: {err}"), Instant::now()));
            }
        }
    }

    fn copy_for_ai(&mut self) {
        let Some(issue) = self.selected_issue() else {
            return;
        };
        let root = self.project_source_root(&issue.project);
        let snippets = context::collect_snippets(issue, root, 3, 5);
        let frame_count = snippets.len();
        let md = context::format_ai_context(issue, &self.events, &snippets);

        match arboard::Clipboard::new().and_then(|mut cb| cb.set_text(md)) {
            Ok(()) => {
                self.toast_msg = Some((
                    format!("copied AI context ({frame_count} frame(s)) to clipboard"),
                    Instant::now(),
                ));
            }
            Err(err) => {
                self.toast_msg = Some((format!("clipboard error: {err}"), Instant::now()));
            }
        }
    }
}

pub fn run_ui(
    db: &Database,
    db_path: &Path,
    source_roots: HashMap<String, PathBuf>,
    watcher_status: Arc<Mutex<WatcherStatus>>,
) -> Result<()> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let res = run_loop(&mut terminal, db, db_path, source_roots, watcher_status);

    let _ = disable_raw_mode();
    let _ = execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    );
    let _ = terminal.show_cursor();
    res
}

const FOOTER_TEXT: &str =
    " ↑/↓ move • enter/d detail • c copy ai • o open • r resolve • f status • p project • / search • ? help • q quit ";
const DETAIL_FOOTER_TEXT: &str =
    " ↑/↓ scroll • c copy ai • y fp • o open • O log • r resolve • ? help • esc/d/q back ";

fn handle_footer_click(state: &mut AppState, db: &Database, col: u16) -> bool {
    let rel = col.saturating_sub(state.footer_area.x) as usize;
    let footer = if state.detail_mode {
        DETAIL_FOOTER_TEXT
    } else {
        FOOTER_TEXT
    };
    let segments: [(&str, char); 11] = [
        ("enter/d detail", 'd'),
        ("esc/d/q back", 'b'),
        ("c copy ai", 'c'),
        ("y fp", 'y'),
        ("o open", 'o'),
        ("O log", 'O'),
        ("r resolve", 'r'),
        ("f status", 'f'),
        ("p project", 'p'),
        ("? help", '?'),
        ("q quit", 'q'),
    ];
    for (label, action) in segments {
        if let Some(start) = footer.find(label) {
            let start_chars = footer[..start].chars().count();
            let end_chars = start_chars + label.chars().count();
            if rel >= start_chars && rel < end_chars {
                match action {
                    'd' => {
                        state.detail_mode = true;
                        state.detail_scroll = 0;
                        state.sync_detail_snippet();
                    }
                    'b' => state.detail_mode = false,
                    'c' => state.copy_for_ai(),
                    'y' => state.copy_fingerprint(),
                    'o' => state.open_in_editor(),
                    'O' => state.open_log_file(),
                    'r' => state.toggle_resolve(db),
                    'f' => {
                        state.filter = state.filter.next();
                        state.refresh(db);
                    }
                    'p' => {
                        state.cycle_project();
                        state.refresh(db);
                    }
                    '?' => state.show_help = !state.show_help,
                    'q' => return true,
                    _ => {}
                }
                break;
            }
        }
    }
    if !state.detail_mode {
        if let Some(start) = footer.find("/ search") {
            let s = footer[..start].chars().count();
            if rel >= s && rel < s + 8 {
                state.search_mode = true;
            }
        }
    }
    false
}

fn run_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    db: &Database,
    db_path: &Path,
    source_roots: HashMap<String, PathBuf>,
    watcher_status: Arc<Mutex<WatcherStatus>>,
) -> Result<()> {
    let mut state = AppState::new(db_path, source_roots, watcher_status);
    state.refresh(db);

    loop {
        state.poll_watcher_status();
        if state.last_refresh.elapsed() >= Duration::from_millis(500) {
            state.refresh(db);
        }
        if let Some((_, ts)) = state.toast_msg {
            if ts.elapsed() >= Duration::from_secs(3) {
                state.toast_msg = None;
            }
        }

        terminal.draw(|frame| draw(frame, &mut state))?;

        if event::poll(Duration::from_millis(120))? {
            match event::read()? {
                Event::Key(key) => {
                    if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
                        continue;
                    }
                    if state.search_mode {
                        match key.code {
                            KeyCode::Esc | KeyCode::Enter => {
                                state.search_mode = false;
                                state.refresh(db);
                            }
                            KeyCode::Backspace => {
                                state.query.pop();
                                state.refresh(db);
                            }
                            KeyCode::Char(c) => {
                                state.query.push(c);
                                state.refresh(db);
                            }
                            _ => {}
                        }
                        continue;
                    }

                    if state.show_help {
                        if matches!(
                            key.code,
                            KeyCode::Esc | KeyCode::Char('?' | 'ฬ' | 'q' | 'Q' | 'ๆ')
                        ) {
                            state.show_help = false;
                        }
                        continue;
                    }

                    if state.detail_mode {
                        match key.code {
                            KeyCode::Char('?' | 'ฬ') => state.show_help = true,
                            KeyCode::Esc | KeyCode::Char('d' | 'D' | 'ก' | 'q' | 'Q' | 'ๆ') => {
                                state.detail_mode = false;
                            }
                            KeyCode::Down | KeyCode::Char('j' | 'J' | '่') => {
                                state.detail_scroll = state
                                    .detail_scroll
                                    .saturating_add(1)
                                    .min(state.detail_max_scroll);
                            }
                            KeyCode::Up | KeyCode::Char('k' | 'K' | 'า') => {
                                state.detail_scroll = state.detail_scroll.saturating_sub(1);
                            }
                            KeyCode::PageDown => {
                                state.detail_scroll = state
                                    .detail_scroll
                                    .saturating_add(10)
                                    .min(state.detail_max_scroll);
                            }
                            KeyCode::PageUp => {
                                state.detail_scroll = state.detail_scroll.saturating_sub(10);
                            }
                            KeyCode::Home | KeyCode::Char('g' | 'เ') => {
                                state.detail_scroll = 0;
                            }
                            KeyCode::End | KeyCode::Char('G' | 'ฌ') => {
                                state.detail_scroll = state.detail_max_scroll;
                            }
                            KeyCode::Char('c' | 'C' | 'แ') => state.copy_for_ai(),
                            KeyCode::Char('y' | 'Y' | 'ั') => state.copy_fingerprint(),
                            KeyCode::Char('o' | 'น') => state.open_in_editor(),
                            KeyCode::Char('O' | 'ณ') => state.open_log_file(),
                            KeyCode::Char('r' | 'พ') => state.toggle_resolve(db),
                            KeyCode::Char('R' | 'ฑ') => state.force_refresh(db),
                            _ => {}
                        }
                        continue;
                    }

                    match key.code {
                        // English + Thai Kedmanee layout support
                        KeyCode::Char('?' | 'ฬ') => state.show_help = true,
                        KeyCode::Char('q' | 'Q' | 'ๆ') | KeyCode::Esc => break,
                        KeyCode::Char('j' | 'J' | '่') | KeyCode::Down => {
                            state.move_selection(db, 1)
                        }
                        KeyCode::Char('k' | 'K' | 'า') | KeyCode::Up => {
                            state.move_selection(db, -1)
                        }
                        KeyCode::PageDown => state.move_selection(db, 10),
                        KeyCode::PageUp => state.move_selection(db, -10),
                        KeyCode::Home | KeyCode::Char('g' | 'เ') => state.select_top(db),
                        KeyCode::End | KeyCode::Char('G' | 'ฌ') => state.select_bottom(db),
                        KeyCode::Enter | KeyCode::Char('d' | 'D' | 'ก') => {
                            if state.selected_issue().is_some() {
                                state.detail_mode = true;
                                state.detail_scroll = 0;
                                state.sync_detail_snippet();
                            }
                        }
                        KeyCode::Char('c' | 'C' | 'แ') => state.copy_for_ai(),
                        KeyCode::Char('y' | 'Y' | 'ั') => state.copy_fingerprint(),
                        KeyCode::Char('o' | 'น') => state.open_in_editor(),
                        KeyCode::Char('O' | 'ณ') => state.open_log_file(),
                        KeyCode::Char('r' | 'พ') => state.toggle_resolve(db),
                        KeyCode::Char('R' | 'ฑ') => state.force_refresh(db),
                        KeyCode::Char('f' | 'F' | 'ด') => {
                            state.filter = state.filter.next();
                            state.refresh(db);
                        }
                        KeyCode::Char('p' | 'P' | 'ย') => {
                            state.cycle_project();
                            state.refresh(db);
                        }
                        KeyCode::Char('/' | 'ฝ') => {
                            state.search_mode = true;
                        }
                        KeyCode::Char('x' | 'X' | 'ป') => {
                            state.query.clear();
                            state.refresh(db);
                        }
                        _ => {}
                    }
                }
                Event::Mouse(mouse) => match mouse.kind {
                    MouseEventKind::ScrollDown => {
                        if state.detail_mode {
                            state.detail_scroll = state.detail_scroll.saturating_add(2);
                        } else {
                            state.move_selection(db, 1);
                        }
                    }
                    MouseEventKind::ScrollUp => {
                        if state.detail_mode {
                            state.detail_scroll = state.detail_scroll.saturating_sub(2);
                        } else {
                            state.move_selection(db, -1);
                        }
                    }
                    MouseEventKind::Down(MouseButton::Left) => {
                        let c = mouse.column;
                        let r = mouse.row;
                        if r >= state.footer_area.y
                            && r < state.footer_area.y + state.footer_area.height
                            && !state.search_mode
                        {
                            if handle_footer_click(&mut state, db, c) {
                                break;
                            }
                        } else if !state.detail_mode
                            && r >= state.table_area.y + 2
                            && r < state.table_area.y + state.table_area.height.saturating_sub(1)
                            && !state.issues.is_empty()
                        {
                            let row_idx = (r - (state.table_area.y + 2)) as usize
                                + state.table_state.offset();
                            if row_idx < state.issues.len() {
                                if state.table_state.selected() == Some(row_idx) {
                                    state.detail_mode = true;
                                    state.detail_scroll = 0;
                                    state.sync_detail_snippet();
                                } else {
                                    state.table_state.select(Some(row_idx));
                                    state.detail_scroll = 0;
                                    if let Some(issue) = state.issues.get(row_idx) {
                                        state.events =
                                            db.get_events(&issue.fingerprint, 6).unwrap_or_default();
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                },
                _ => {}
            }
        }
    }
    Ok(())
}

fn format_project_owner(issue: &IssueRow) -> String {
    if issue.owner.is_empty() {
        issue.project.clone()
    } else {
        format!("{}/{}", issue.project, issue.owner)
    }
}

fn format_location(issue: &IssueRow) -> String {
    if !issue.location.is_empty() {
        issue.location.clone()
    } else if issue.log_line > 0 {
        format!("{}:L{}", issue.source_file, issue.log_line)
    } else {
        issue.source_file.clone()
    }
}

fn build_detail_lines(
    issue: &IssueRow,
    events: &[EventRow],
    snippet: Option<&CodeSnippet>,
    expanded: bool,
) -> Vec<Line<'static>> {
    let mut lines = vec![
        Line::from(vec![
            Span::styled("at: ", Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)),
            Span::styled(
                if issue.location.is_empty() {
                    "(no stack frame found)".to_string()
                } else {
                    issue.location.clone()
                },
                Style::default().fg(Color::Yellow),
            ),
            Span::raw("   "),
            Span::styled("fp: ", Style::default().fg(Color::Cyan)),
            Span::raw(issue.fingerprint[..issue.fingerprint.len().min(16)].to_string()),
        ]),
        Line::from(vec![
            Span::styled("log: ", Style::default().fg(Color::Cyan)),
            Span::raw(if !issue.log_path.is_empty() && issue.log_line > 0 {
                format!("{}:{}", issue.log_path, issue.log_line)
            } else if !issue.log_path.is_empty() {
                issue.log_path.clone()
            } else {
                issue.source_file.clone()
            }),
        ]),
    ];

    if expanded {
        lines.push(Line::from(vec![
            Span::styled("title: ", Style::default().fg(Color::Cyan)),
            Span::raw(issue.title.clone()),
        ]));
        lines.push(Line::from(vec![
            Span::styled("project: ", Style::default().fg(Color::Cyan)),
            Span::raw(format!(
                "{}   status: {}   level: {}   count: x{}",
                format_project_owner(issue),
                issue.status,
                issue.level,
                issue.count
            )),
        ]));
        if !issue.trace_id.is_empty() || issue.duration_ms > 0 {
            lines.push(Line::from(vec![
                Span::styled("trace: ", Style::default().fg(Color::Cyan)),
                Span::raw(format!(
                    "{}   duration: {}ms",
                    if issue.trace_id.is_empty() {
                        "-"
                    } else {
                        issue.trace_id.as_str()
                    },
                    issue.duration_ms
                )),
            ]));
        }
        lines.push(Line::from(vec![
            Span::styled("seen: ", Style::default().fg(Color::Cyan)),
            Span::raw(format!("{} -> {}", issue.first_seen, issue.last_seen)),
        ]));
        lines.push(Line::from(""));
    }

    if expanded {
        if let Some(sn) = snippet {
            lines.push(Line::from(Span::styled(
                format!("code context ({}:{}):", sn.display_path, sn.target_line),
                Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
            )));
            for (ln, text) in &sn.lines {
                if *ln == sn.target_line {
                    lines.push(Line::from(Span::styled(
                        format!("> {:>4} | {text}", ln),
                        Style::default()
                            .fg(Color::Yellow)
                            .bg(Color::DarkGray)
                            .add_modifier(Modifier::BOLD),
                    )));
                } else {
                    lines.push(Line::from(Span::styled(
                        format!("  {:>4} | {text}", ln),
                        Style::default().fg(Color::Gray),
                    )));
                }
            }
            lines.push(Line::from(""));
        }
    }

    if !issue.stacktrace.is_empty() {
        lines.push(Line::from(Span::styled(
            "stacktrace:",
            Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
        )));
        let max_stack = if expanded { 200 } else { 4 };
        for sline in issue.stacktrace.lines().take(max_stack) {
            lines.push(Line::from(Span::styled(
                sline.to_string(),
                Style::default().fg(Color::Gray),
            )));
        }
    } else if expanded {
        lines.push(Line::from(Span::styled(
            "raw sample:",
            Style::default().fg(Color::Cyan),
        )));
        lines.push(Line::from(issue.sample_raw.clone()));
    }

    if expanded && !issue.breadcrumbs_json.is_empty() {
        if let Ok(items) =
            serde_json::from_str::<Vec<crate::ingest::Breadcrumb>>(&issue.breadcrumbs_json)
        {
            if !items.is_empty() {
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled(
                    "breadcrumbs:",
                    Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
                )));
                for bc in items {
                    lines.push(Line::from(vec![
                        Span::styled(
                            format!("  [{} {}] ", bc.ts, bc.kind),
                            Style::default().fg(Color::DarkGray),
                        ),
                        Span::raw(bc.msg),
                    ]));
                }
            }
        }
    }

    if expanded {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "recent events:",
            Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
        )));
        for ev in events {
            let loc = if !ev.location.is_empty() {
                format!(" @ {}", ev.location)
            } else if ev.log_line > 0 {
                format!(" @ {}:L{}", ev.source_file, ev.log_line)
            } else {
                String::new()
            };
            let tr = if !ev.trace_id.is_empty() || ev.duration_ms > 0 {
                format!(" trace={} {}ms", ev.trace_id, ev.duration_ms)
            } else {
                String::new()
            };
            lines.push(Line::from(vec![
                Span::styled(
                    format!("[{}{}{}] ", ev.ts.get(11..19).unwrap_or(&ev.ts), loc, tr),
                    Style::default().fg(Color::DarkGray),
                ),
                Span::raw(ev.raw_line.clone()),
            ]));
        }
    } else if issue.stacktrace.is_empty() {
        if events.is_empty() {
            lines.push(Line::from(vec![
                Span::styled("[sample] ", Style::default().fg(Color::DarkGray)),
                Span::raw(issue.sample_raw.clone()),
            ]));
        } else {
            for ev in events.iter().take(3) {
                lines.push(Line::from(vec![
                    Span::styled(
                        format!("[{} {}] ", ev.ts.get(11..19).unwrap_or(&ev.ts), ev.source_file),
                        Style::default().fg(Color::DarkGray),
                    ),
                    Span::raw(ev.raw_line.clone()),
                ]));
            }
        }
    }

    lines
}

fn draw(frame: &mut ratatui::Frame<'_>, state: &mut AppState) {
    if state.detail_mode {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3),
                Constraint::Min(8),
                Constraint::Length(2),
            ])
            .split(frame.area());

        let header = Paragraph::new(Line::from(vec![
            Span::styled(
                " hrs ",
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("  error detail & stacktrace"),
        ]))
        .block(Block::default().borders(Borders::ALL));
        frame.render_widget(header, chunks[0]);

        let lines = if let Some(issue) = state.selected_issue() {
            build_detail_lines(issue, &state.events, state.detail_snippet.as_ref(), true)
        } else {
            vec![Line::from("No issue selected.")]
        };
        let inner_h = chunks[1].height.saturating_sub(2) as usize;
        state.detail_max_scroll = compute_max_scroll(lines.len(), inner_h);
        state.detail_scroll = state.detail_scroll.min(state.detail_max_scroll);
        let body = Paragraph::new(lines)
            .scroll((state.detail_scroll, 0))
            .wrap(Wrap { trim: false })
            .block(Block::default().title(" details ").borders(Borders::ALL));
        frame.render_widget(body, chunks[1]);

        state.footer_area = chunks[2];
        let footer = if let Some((ref msg, _)) = state.toast_msg {
            Paragraph::new(format!(" {msg} ")).style(Style::default().fg(Color::Yellow))
        } else {
            Paragraph::new(DETAIL_FOOTER_TEXT).style(Style::default().fg(Color::Gray))
        };
        frame.render_widget(footer, chunks[2]);
        if state.show_help {
            draw_help_overlay(frame);
        }
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(8),
            Constraint::Length(10),
            Constraint::Length(2),
        ])
        .split(frame.area());

    let proj_label = state.active_project().unwrap_or("all");
    let (watch_badge, watch_color) = state.current_watcher_status().badge();
    let header_line = Line::from(vec![
        Span::styled(
            " hrs ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(format!(
            "  Status: [{}]  Project: [{}]  Issues: {}  Watcher: ",
            state.filter.as_str(),
            proj_label,
            state.issues.len(),
        )),
        Span::styled(watch_badge, Style::default().fg(watch_color).add_modifier(Modifier::BOLD)),
        Span::raw(format!("  DB: {}", state.db_label)),
        if !state.query.is_empty() || state.search_mode {
            Span::styled(
                format!("  /{}", state.query),
                Style::default().fg(Color::Yellow),
            )
        } else {
            Span::raw("")
        },
    ]);
    let header = Paragraph::new(header_line).block(Block::default().borders(Borders::ALL));
    frame.render_widget(header, chunks[0]);

    let rows: Vec<Row> = state
        .issues
        .iter()
        .map(|issue| {
            let level_color = match issue.level.as_str() {
                "FATAL" | "PANIC" => Color::Red,
                _ => Color::Yellow,
            };
            let status_color = if issue.status == "resolved" {
                Color::Green
            } else {
                Color::LightRed
            };
            let loc = format_location(issue);
            let loc_color = if issue.location.is_empty() {
                Color::Gray
            } else {
                Color::Yellow
            };
            Row::new(vec![
                Cell::from(format_project_owner(issue)).style(Style::default().fg(Color::Cyan)),
                Cell::from(issue.status.as_str()).style(Style::default().fg(status_color)),
                Cell::from(issue.level.as_str()).style(Style::default().fg(level_color)),
                Cell::from(issue.count.to_string()),
                Cell::from(loc).style(Style::default().fg(loc_color)),
                Cell::from(issue.title.as_str()),
            ])
        })
        .collect();

    let table = Table::new(
        rows,
        [
            Constraint::Length(16),
            Constraint::Length(9),
            Constraint::Length(6),
            Constraint::Length(6),
            Constraint::Length(24),
            Constraint::Min(18),
        ],
    )
    .header(
        Row::new(vec![
            "Project", "Status", "Level", "Count", "Location", "Title",
        ])
        .style(
            Style::default()
                .add_modifier(Modifier::BOLD)
                .fg(Color::Cyan),
        ),
    )
    .block(Block::default().title(" issues ").borders(Borders::ALL))
    .row_highlight_style(
        Style::default()
            .bg(Color::DarkGray)
            .add_modifier(Modifier::BOLD),
    );
    state.table_area = chunks[1];
    state.footer_area = chunks[3];
    frame.render_stateful_widget(table, chunks[1], &mut state.table_state);

    let detail_text = if let Some(issue) = state.selected_issue() {
        build_detail_lines(issue, &state.events, None, false)
    } else {
        vec![Line::from("No issues matching current filter.")]
    };

    let detail = Paragraph::new(detail_text)
        .wrap(Wrap { trim: false })
        .block(
            Block::default()
                .title(" error location & stacktrace (enter/d expand) ")
                .borders(Borders::ALL),
        );
    frame.render_widget(detail, chunks[2]);

    let footer = if state.search_mode {
        Paragraph::new(" search: type query • enter/esc finish ")
            .style(Style::default().fg(Color::Gray))
    } else if let Some((ref msg, _)) = state.toast_msg {
        Paragraph::new(format!(" {msg} ")).style(Style::default().fg(Color::Yellow))
    } else if !state.query.is_empty() {
        Paragraph::new(format!("{FOOTER_TEXT}• x clear ")).style(Style::default().fg(Color::Gray))
    } else {
        Paragraph::new(FOOTER_TEXT).style(Style::default().fg(Color::Gray))
    };
    frame.render_widget(footer, chunks[3]);
    if state.show_help {
        draw_help_overlay(frame);
    }
}

fn compute_max_scroll(line_count: usize, viewport_height: usize) -> u16 {
    line_count.saturating_sub(viewport_height).min(u16::MAX as usize) as u16
}

fn draw_help_overlay(frame: &mut ratatui::Frame<'_>) {
    let area = frame.area();
    let width = area.width.min(68).max(32);
    let height = area.height.min(18).max(10);
    let x = area.x + (area.width.saturating_sub(width)) / 2;
    let y = area.y + (area.height.saturating_sub(height)) / 2;
    let popup = Rect::new(x, y, width, height);

    frame.render_widget(Clear, popup);

    let rows = vec![
        Row::new(vec!["↑/↓, j/k", "Move / scroll 1 line", "c", "Copy AI context"]),
        Row::new(vec!["PgUp / PgDn", "Jump 10 rows / lines", "y", "Copy fingerprint"]),
        Row::new(vec!["g / Home", "Jump to top", "o", "Open source (fallback log)"]),
        Row::new(vec!["G / End", "Jump to bottom", "O (Shift+O)", "Open log file directly"]),
        Row::new(vec!["Enter / d", "Toggle detail view", "r", "Toggle open / resolved"]),
        Row::new(vec!["/", "Search issues", "R (Shift+R)", "Force refresh"]),
        Row::new(vec!["x", "Clear search query", "f / p", "Cycle status / project"]),
        Row::new(vec!["?", "Toggle this help", "Esc / q", "Back / close / quit"]),
    ];

    let table = Table::new(
        rows,
        [
            Constraint::Length(12),
            Constraint::Length(22),
            Constraint::Length(12),
            Constraint::Min(18),
        ],
    )
    .header(
        Row::new(vec!["Navigation", "Action", "Shortcut", "Action"])
            .style(Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
    )
    .block(
        Block::default()
            .title(" keyboard shortcuts (? / esc to close) ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan)),
    );

    frame.render_widget(table, popup);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_max_scroll_clamps_properly() {
        assert_eq!(compute_max_scroll(5, 10), 0);
        assert_eq!(compute_max_scroll(10, 10), 0);
        assert_eq!(compute_max_scroll(25, 10), 15);
    }

    #[test]
    fn watcher_status_badge_and_db_error_dedup() {
        assert_eq!(WatcherStatus::Disabled.badge(), ("[off]", Color::DarkGray));
        assert_eq!(WatcherStatus::Running.badge(), ("[ok]", Color::Green));
        assert_eq!(
            WatcherStatus::Failed("bind failed".into()).badge(),
            ("[ERR]", Color::LightRed)
        );

        let status = Arc::new(Mutex::new(WatcherStatus::Failed("port in use".into())));
        let mut state = AppState::new(Path::new("hrs.db"), HashMap::new(), status);
        state.poll_watcher_status();
        let first_ts = state.toast_msg.as_ref().unwrap().1;
        assert!(state.toast_msg.as_ref().unwrap().0.contains("port in use"));
        state.poll_watcher_status();
        assert_eq!(state.toast_msg.as_ref().unwrap().1, first_ts);

        state.set_db_error("locked".into());
        let db_ts = state.toast_msg.as_ref().unwrap().1;
        assert!(state.toast_msg.as_ref().unwrap().0.contains("locked"));
        state.set_db_error("locked".into());
        assert_eq!(state.toast_msg.as_ref().unwrap().1, db_ts);
    }
}
