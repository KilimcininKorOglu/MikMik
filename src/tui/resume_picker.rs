use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;
use bun_width::{CharWidth, StringWidth};

use crate::config;
use crate::tui::markdown::Theme;
use crate::tui::panel::fullscreen_frame;

struct Entry {
    id: String,
    path: PathBuf,
    cwd: String,
    local: bool,
    title: String,
    branch: Option<String>,
    agent_setting: Option<String>,
    modified: SystemTime,
    created: SystemTime,
    pr_number: Option<u64>,
    background: bool,
    size: u64,
    messages: usize,
    haystack: String,
}

struct Rename {
    id: String,
    placeholder: String,
    text: Vec<char>,
    cursor: usize,
}

pub(super) struct Preview {
    pub items: Vec<super::UiItem>,
    pub meta: String,
}

pub(super) enum KeyOutcome {
    Stay,
    Cancel,
    Resume { id: String, title: String },
    Preview(PathBuf),
    Elsewhere { id: String, cwd: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrFilter {
    Any,
    Number(u64),
}

impl PrFilter {
    pub fn from_flag(value: &str) -> Option<PrFilter> {
        if value.is_empty() {
            return Some(PrFilter::Any);
        }
        pr_number(value).map(PrFilter::Number)
    }

    fn keeps(self, linked: Option<u64>) -> bool {
        match self {
            PrFilter::Any => linked.is_some(),
            PrFilter::Number(number) => linked == Some(number),
        }
    }
}

pub struct LaunchPicker {
    pub query: Option<String>,
    pub pr: Option<PrFilter>,
    pub mode_pinned: bool,
}

pub(super) fn exit_with(text: Option<&str>, code: i32) -> ! {
    use std::io::Write;
    super::teardown_if_screen_up();
    if let Some(text) = text {
        let mut out = std::io::stdout();
        let _ = writeln!(out, "{text}");
        let _ = out.flush();
    }
    std::process::exit(code)
}

pub(super) fn exit_elsewhere(id: &str, cwd: &str) -> ! {
    let program = super::resume_hint::invoked_program();
    let command = format!("cd {} && {program} --resume {id}", crate::chrome::shell_quote(&[cwd.to_string()]));
    crate::onboarding::copy_to_clipboard(&command);
    let text = format!(
        "This session is from a different directory.\n\nTo resume, run:\n {command}\n\n\x1b[2m(Command copied to clipboard)\x1b[22m"
    );
    exit_with(Some(&text), 0)
}

impl super::App {
    pub(super) async fn resume_from_launch(&mut self, id: &str, mode_pinned: bool) {
        let launched = self.session_id.clone();
        if mode_pinned {
            self.left_sessions.insert(id.to_string());
        }
        let shown = self.items.len();
        let _ = self.resume_session(id);
        if self.session_id == launched {
            let refusal = match self.items.get(shown..).and_then(<[super::UiItem]>::last) {
                Some(super::UiItem::Error(text)) if !text.starts_with("Could not resume:") => Some(text.clone()),
                _ => None,
            };
            let program = super::resume_hint::invoked_program();
            let text = refusal.unwrap_or_else(|| {
                format!("Couldn't resume the session.\n\n\x1b[2mRun {program} --resume {id} to try again, or {program} to start a new session.\x1b[22m")
            });
            exit_with(Some(&text), 1);
        }
        crate::note_resumed_session_start();
        if crate::mods::declared() {
            crate::mods::start(&crate::mods::Session::of(&self.rt, &self.session_id)).await;
        }
        if crate::run_session_start(&self.rt.hooks, &self.session_id, &self.cwd, false).await {
            self.reread_instructions("session_start");
        }
    }
}

fn pr_number(value: &str) -> Option<u64> {
    if let Some(number) = parse_int(value).filter(|number| *number > 0) {
        return Some(number as u64);
    }
    static URL: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?:https?://)?[^/\s]+/[^\s]+?/(?:pull|pull-requests|-/merge_requests)/(\d+)").expect("valid PR URL pattern")
    });
    let digits = URL.captures(value)?.get(1)?.as_str();
    Some(digits.parse().unwrap_or(u64::MAX))
}

fn parse_int(value: &str) -> Option<i128> {
    let rest = value.trim_start();
    let (negative, rest) = match rest.as_bytes().first() {
        Some(b'-') => (true, &rest[1..]),
        Some(b'+') => (false, &rest[1..]),
        _ => (false, rest),
    };
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    let magnitude = rest[..digits].parse::<i128>().unwrap_or(i128::MAX);
    Some(if negative { -magnitude } else { magnitude })
}

pub(super) struct ResumePicker {
    scroll_floor: std::cell::Cell<usize>,
    current: String,
    project: PathBuf,
    label: String,
    branch: String,
    local: Vec<Entry>,
    everywhere: Option<Vec<Entry>>,
    all_projects: bool,
    branch_only: bool,
    query: String,
    searching: bool,
    focus: usize,
    from: usize,
    counter: usize,
    listed_at: SystemTime,
    rename: Option<Rename>,
    preview: Option<Preview>,
    pr: Option<PrFilter>,
    launch: bool,
    mode_pinned: bool,
}

impl ResumePicker {
    pub fn new(cwd: &Path, current: &str) -> ResumePicker {
        let project = config::project_dir(cwd);
        let mut local = Vec::new();
        load_dir(&project, true, &mut local);
        local.retain(|entry| entry.id != current);
        sort(&mut local);
        let branch = config::git_branch(cwd);
        ResumePicker {
            scroll_floor: std::cell::Cell::new(0),
            current: current.to_string(),
            label: cwd.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default(),
            branch: branch.unwrap_or_else(|| "HEAD".to_string()),
            project,
            local,
            everywhere: None,
            all_projects: false,
            branch_only: false,
            query: String::new(),
            searching: false,
            focus: 0,
            from: 0,
            counter: 1,
            listed_at: SystemTime::now(),
            rename: None,
            preview: None,
            pr: None,
            launch: false,
            mode_pinned: false,
        }
    }

    pub fn launch(cwd: &Path, current: &str, launch: LaunchPicker) -> ResumePicker {
        let mut picker = ResumePicker::new(cwd, current);
        picker.launch = true;
        picker.mode_pinned = launch.mode_pinned;
        picker.pr = launch.pr;
        if let Some(query) = launch.query.filter(|query| !query.is_empty()) {
            picker.searching = true;
            picker.query = query;
        }
        picker
    }

    pub fn is_launch(&self) -> bool {
        self.launch
    }

    pub fn mode_pinned(&self) -> bool {
        self.mode_pinned
    }

    fn listed(&self) -> impl Iterator<Item = &Entry> {
        let base = match (&self.everywhere, self.all_projects) {
            (Some(all), true) => all.as_slice(),
            _ => self.local.as_slice(),
        };
        base.iter().filter(|entry| self.pr.is_none_or(|pr| pr.keeps(entry.pr_number)))
    }

    fn filtered(&self) -> Vec<&Entry> {
        let query = self.query.to_lowercase();
        self.listed()
            .filter(|entry| !self.branch_only || entry.branch.as_deref() == Some(self.branch.as_str()))
            .filter(|entry| query.is_empty() || entry.haystack.contains(&query))
            .collect()
    }

    fn label_text(&self) -> Option<String> {
        let mut parts = Vec::new();
        if !self.all_projects {
            parts.push(self.label.as_str());
        }
        if self.branch_only {
            parts.push(self.branch.as_str());
        }
        (!self.searching && !parts.is_empty()).then(|| parts.join(" \u{b7} "))
    }

    fn visible(&self, term_rows: usize, fullscreen: bool) -> usize {
        let reserved = if fullscreen { 14 } else { 13 } - usize::from(self.label_text().is_none());
        (term_rows.saturating_sub(reserved) / 3).max(1)
    }

    pub fn classic_scroll(&self, natural: usize) -> usize {
        let scroll = if natural == 0 { 0 } else { natural.max(self.scroll_floor.get()) };
        self.scroll_floor.set(scroll);
        scroll
    }

    fn reset(&mut self) {
        self.focus = 0;
        self.from = 0;
        self.counter = 1;
    }

    fn focused_id(&self) -> Option<String> {
        let filtered = self.filtered();
        filtered.get(self.focus.min(filtered.len().saturating_sub(1))).map(|entry| entry.id.clone())
    }

    fn note_focus(&mut self, before: Option<String>) {
        if self.focused_id() != before {
            self.counter = self.focus.min(self.filtered().len().saturating_sub(1)) + 1;
        }
    }

    fn refilter(&mut self, term_rows: usize, fullscreen: bool, change: impl FnOnce(&mut Self)) {
        let old_len = self.filtered().len();
        let old_visible = self.visible(term_rows, fullscreen);
        let (focus, from) = window(self.focus, self.from, old_len, old_visible);
        let to = (from + old_visible.min(old_len)).min(old_len);
        let id = self.filtered().get(focus).map(|entry| entry.id.clone());
        change(self);
        let filtered = self.filtered();
        let size = filtered.len();
        let rows = self.visible(term_rows, fullscreen).min(size);
        let Some(at) = id.and_then(|id| filtered.iter().position(|entry| entry.id == id)) else {
            self.focus = 0;
            self.from = 0;
            return;
        };
        let mut start;
        if at >= from && at < to {
            start = from;
            let mut end = size.min(start + rows);
            if at >= end {
                end = size.min(at + 1);
                start = end.saturating_sub(rows);
            }
            if end - start < rows {
                start = end.saturating_sub(rows);
            }
        } else if at < from {
            start = at;
            let end = size.min(start + rows);
            if end - start < rows {
                start = end.saturating_sub(rows);
            }
        } else {
            start = (at + 1).saturating_sub(rows);
        }
        self.focus = at;
        self.from = start.min(size.saturating_sub(1));
    }

    fn toggle_all_projects(&mut self) {
        self.all_projects = !self.all_projects;
        self.scroll_floor.set(0);
        self.listed_at = SystemTime::now();
        if self.all_projects && self.everywhere.is_none() {
            let mut all = Vec::new();
            if let Ok(dirs) = std::fs::read_dir(config::config_dir().join("projects")) {
                for dir in dirs.flatten() {
                    let path = dir.path();
                    if path.is_dir() {
                        let local = path == self.project;
                        load_dir(&path, local, &mut all);
                    }
                }
            }
            all.retain(|entry| entry.id != self.current);
            sort(&mut all);
            self.everywhere = Some(all);
        }
        self.reset();
    }

    pub fn key(&mut self, key: KeyEvent, term_rows: usize, fullscreen: bool, _key_burst: bool) -> KeyOutcome {
        let before = self.focused_id();
        let outcome = self.handle_key(key, term_rows, fullscreen);
        self.note_focus(before);
        outcome
    }

    fn handle_key(&mut self, key: KeyEvent, term_rows: usize, fullscreen: bool) -> KeyOutcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if self.preview.is_some() {
            match key.code {
                KeyCode::Esc => self.preview = None,
                KeyCode::Enter => return self.choose(self.focus),
                _ => {}
            }
            return KeyOutcome::Stay;
        }
        if let Some(rename) = self.rename.as_mut() {
            match key.code {
                KeyCode::Esc => self.rename = None,
                KeyCode::Enter => self.save_rename(),
                KeyCode::Backspace if rename.cursor > 0 => {
                    rename.cursor -= 1;
                    rename.text.remove(rename.cursor);
                }
                KeyCode::Delete if rename.cursor < rename.text.len() => {
                    rename.text.remove(rename.cursor);
                }
                KeyCode::Left => rename.cursor = rename.cursor.saturating_sub(1),
                KeyCode::Right => rename.cursor = (rename.cursor + 1).min(rename.text.len()),
                KeyCode::Home => rename.cursor = 0,
                KeyCode::Char('a') if ctrl => rename.cursor = 0,
                KeyCode::End => rename.cursor = rename.text.len(),
                KeyCode::Char('e') if ctrl => rename.cursor = rename.text.len(),
                KeyCode::Char(c) if !ctrl && !alt => {
                    rename.text.insert(rename.cursor, c);
                    rename.cursor += 1;
                }
                _ => {}
            }
            return KeyOutcome::Stay;
        }
        match key.code {
            KeyCode::Char('a') if ctrl => {
                self.toggle_all_projects();
                return KeyOutcome::Stay;
            }
            KeyCode::Char('b') if ctrl => {
                self.refilter(term_rows, fullscreen, |picker| picker.branch_only = !picker.branch_only);
                return KeyOutcome::Stay;
            }
            _ => {}
        }
        if self.searching {
            // The list keeps its focus while the search box has the keys.
            match key.code {
                KeyCode::Esc if !self.query.is_empty() => self.refilter(term_rows, fullscreen, |picker| picker.query.clear()),
                KeyCode::Esc | KeyCode::Up | KeyCode::Down => self.searching = false,
                KeyCode::Enter => return self.choose(0),
                KeyCode::Backspace => self.refilter(term_rows, fullscreen, |picker| {
                    picker.query.pop();
                }),
                KeyCode::Char(c) if !ctrl && !alt => self.refilter(term_rows, fullscreen, |picker| picker.query.push(c)),
                _ => {}
            }
            return KeyOutcome::Stay;
        }
        let count = self.filtered().len();
        let visible = self.visible(term_rows, fullscreen);
        (self.focus, self.from) = window(self.focus, self.from, count, visible);
        match key.code {
            KeyCode::Esc => return KeyOutcome::Cancel,
            KeyCode::Enter => return self.choose(self.focus),
            KeyCode::Up if self.focus == 0 => self.searching = true,
            KeyCode::Up => self.focus -= 1,
            KeyCode::Down if count > 0 => self.focus = if self.focus + 1 >= count { 0 } else { self.focus + 1 },
            KeyCode::PageDown if count > 0 => self.focus = (self.focus + visible).min(count - 1),
            KeyCode::PageUp => self.focus = self.focus.saturating_sub(visible),
            KeyCode::Char(c @ '1'..='9') if !ctrl && !alt => {
                let index = self.from + (c as usize - '1' as usize);
                if index < (self.from + visible).min(count) {
                    return self.choose(index);
                }
            }
            KeyCode::Char('r') if ctrl && count > 0 => {
                let entry = self.filtered()[self.focus.min(count - 1)];
                self.rename = Some(Rename {
                    id: entry.id.clone(),
                    placeholder: entry.title.clone(),
                    text: Vec::new(),
                    cursor: 0,
                });
            }
            KeyCode::Char(' ') if !ctrl && !alt && count > 0 => {
                return KeyOutcome::Preview(self.filtered()[self.focus.min(count - 1)].path.clone());
            }
            KeyCode::Char('v') if ctrl && count > 0 => {
                return KeyOutcome::Preview(self.filtered()[self.focus.min(count - 1)].path.clone());
            }
            KeyCode::Char('/') if !ctrl && !alt => self.searching = true,
            KeyCode::Char(c) if !ctrl && !alt && c != ' ' => {
                self.refilter(term_rows, fullscreen, |picker| {
                    picker.searching = true;
                    picker.query.push(c);
                });
            }
            _ => {}
        }
        (self.focus, self.from) = window(self.focus, self.from, count, visible);
        KeyOutcome::Stay
    }

    fn choose(&self, index: usize) -> KeyOutcome {
        match self.filtered().get(index) {
            Some(entry) if entry.local => KeyOutcome::Resume { id: entry.id.clone(), title: entry.title.clone() },
            Some(entry) => KeyOutcome::Elsewhere { id: entry.id.clone(), cwd: entry.cwd.clone() },
            None => KeyOutcome::Stay,
        }
    }

    pub fn show_preview(&mut self, items: Vec<super::UiItem>) {
        let count = self.filtered().len();
        let Some(entry) = self.filtered().get(self.focus.min(count.saturating_sub(1))).copied() else {
            return;
        };
        let age = SystemTime::now().duration_since(entry.modified).map(|age| age.as_secs()).unwrap_or(0);
        let mut meta = format!("{} \u{b7} {} messages", short_ago(age), entry.messages);
        if let Some(branch) = &entry.branch {
            meta.push_str(&format!(" \u{b7} {branch}"));
        }
        self.preview = Some(Preview { items, meta });
    }

    pub fn preview(&self) -> Option<&Preview> {
        self.preview.as_ref()
    }

    pub fn paste(&mut self, text: &str, term_rows: usize, fullscreen: bool) {
        if self.preview.is_some() {
            return;
        }
        if let Some(rename) = self.rename.as_mut() {
            let line = text.split(['\r', '\n']).next().unwrap_or("");
            for ch in line.chars() {
                rename.text.insert(rename.cursor, ch);
                rename.cursor += 1;
            }
            return;
        }
        let before = self.focused_id();
        if self.searching {
            self.refilter(term_rows, fullscreen, |picker| picker.query.push_str(text));
        } else {
            let line = text.split(['\r', '\n']).next().unwrap_or("").trim();
            if !line.is_empty() {
                self.refilter(term_rows, fullscreen, |picker| {
                    picker.searching = true;
                    picker.query = line.to_string();
                });
            }
        }
        self.note_focus(before);
    }

    fn save_rename(&mut self) {
        let Some(rename) = self.rename.take() else { return };
        let name: String = rename.text.iter().collect();
        let name = name.trim();
        if name.is_empty() {
            return;
        }
        let lists = [Some(&mut self.local), self.everywhere.as_mut()];
        for list in lists.into_iter().flatten() {
            let Some(entry) = list.iter_mut().find(|entry| entry.id == rename.id) else { continue };
            let record = serde_json::json!({"type": "custom-title", "customTitle": name, "sessionId": entry.id});
            let appended = std::fs::OpenOptions::new()
                .append(true)
                .open(&entry.path)
                .and_then(|mut file| std::io::Write::write_all(&mut file, format!("{record}\n").as_bytes()));
            if appended.is_err() {
                return;
            }
            entry.title = name.to_string();
            entry.haystack = format!("{}\n{}", entry.title, entry.branch.as_deref().unwrap_or("")).to_lowercase();
            if let Ok(meta) = std::fs::metadata(&entry.path) {
                entry.modified = meta.modified().unwrap_or_else(|_| SystemTime::now());
                entry.size = meta.len();
            }
            sort(list);
            self.listed_at = SystemTime::now();
        }
        if let Some(index) = self.filtered().iter().position(|entry| entry.id == rename.id) {
            self.focus = index;
            self.from = self.from.min(index);
        }
    }

    pub fn lines(&self, width: usize, term_rows: usize, fullscreen: bool, theme: &Theme) -> Vec<Line<'static>> {
        let body = self.body(width, width.saturating_sub(8), term_rows, fullscreen, theme);
        if fullscreen {
            let mut out = fullscreen_frame(body, width, theme);
            out.truncate(term_rows.saturating_sub(3).max(1));
            out
        } else {
            body
        }
    }

    fn body(&self, cols: usize, title_cap: usize, term_rows: usize, fullscreen: bool, theme: &Theme) -> Vec<Line<'static>> {
        let dim = theme.dim_style();
        let accent = Style::default().fg(theme.suggestion);
        let filtered = self.filtered();
        let visible = self.visible(term_rows, fullscreen);
        let (focus, from) = window(self.focus, self.from, filtered.len(), visible);
        let to = (from + visible).min(filtered.len());

        let mut top = vec![Line::from("\u{2500}".repeat(cols))];
        let mut title = vec![Span::raw("  "), Span::styled("Resume session", Style::default().add_modifier(Modifier::BOLD))];
        if !self.searching && self.rename.is_none() && filtered.len() > visible {
            title.push(Span::styled(
                format!(" ({} of {})", self.counter, filtered.len()),
                dim.add_modifier(Modifier::BOLD),
            ));
        }
        top.push(Line::from(title));
        top.push(Line::default());
        top.push(super::panel::search_field(&self.query, self.query.len(), self.searching, "type to search", theme));
        if let Some(label) = self.label_text() {
            top.push(Line::from(vec![Span::raw("    "), Span::styled(label, dim)]));
        }
        top.push(Line::default());

        let mut list = Vec::new();
        let message = |text: String| Line::from(vec![Span::raw("  "), Span::styled(text, dim)]);
        if !self.query.is_empty() && filtered.is_empty() {
            list.push(message(format!("No sessions match \"{}\".", self.query)));
            list.push(Line::default());
        } else if self.listed().next().is_none() && !self.searching && self.rename.is_none() {
            list.push(message(if self.all_projects { "No sessions yet" } else { "No sessions in this project yet" }.into()));
            list.push(Line::default());
        }
        let now = self.listed_at;
        if let Some(rename) = &self.rename {
            list.push(Line::from(vec![
                Span::raw("    "),
                Span::styled("Rename session:", Style::default().add_modifier(Modifier::BOLD)),
            ]));
            list.push(Line::default());
            let reversed = Style::default().add_modifier(Modifier::REVERSED);
            let mut row = vec![Span::raw("    ")];
            if rename.text.is_empty() {
                let mut placeholder = rename.placeholder.chars();
                let first = placeholder.next().unwrap_or(' ');
                row.push(Span::styled(first.to_string(), reversed));
                row.push(Span::styled(placeholder.collect::<String>(), Style::default().add_modifier(Modifier::DIM)));
            } else {
                let before: String = rename.text[..rename.cursor].iter().collect();
                row.push(Span::raw(before));
                let at = rename.text.get(rename.cursor).copied().unwrap_or(' ');
                row.push(Span::styled(at.to_string(), reversed));
                if rename.cursor + 1 < rename.text.len() {
                    row.push(Span::raw(rename.text[rename.cursor + 1..].iter().collect::<String>()));
                }
            }
            list.push(Line::from(row));
        }
        let shown = if self.rename.is_some() { from..from } else { from..to };
        for index in shown {
            let entry = filtered[index];
            let focused = index == focus;
            let gutter = if focused {
                Span::styled("\u{276f}", if self.searching { dim } else { accent })
            } else if index + 1 == to && to < filtered.len() {
                Span::styled("\u{2193}", dim)
            } else if index == from && from > 0 {
                Span::styled("\u{2191}", dim)
            } else {
                Span::raw(" ")
            };
            list.push(Line::from(vec![
                Span::raw("  "),
                gutter,
                Span::raw(" "),
                Span::styled(truncate(&entry.title, title_cap), if focused && !self.searching { accent } else { Style::default() }),
            ]));
            let age = now.duration_since(entry.modified).map(|age| age.as_secs()).unwrap_or(0);
            let mut meta = vec![ago(age)];
            if entry.background {
                meta.push("bg".into());
            }
            meta.extend(entry.branch.clone());
            meta.push(file_size(entry.size));
            if let Some(agent) = &entry.agent_setting {
                meta.push(format!("@{agent}"));
            }
            if self.all_projects {
                meta.push(entry.cwd.clone());
            }
            for row in ink_wrap(&meta.join(" \u{b7} "), cols.saturating_sub(6)) {
                list.push(Line::from(vec![Span::raw("    "), Span::styled(row, dim)]));
            }
            list.push(Line::default());
        }

        let hint_width = if fullscreen { cols.saturating_sub(2) } else { cols.saturating_sub(4) };
        let footer: Vec<Line<'static>> = ink_wrap(&self.footer_text(hint_width), cols.saturating_sub(4))
            .into_iter()
            .map(|row| Line::from(vec![Span::raw("  "), Span::styled(row, dim)]))
            .collect();

        if fullscreen {
            top.extend(list);
            top.extend(footer);
            return top;
        }
        // The classic picker may take all but three rows, the last of them
        // a spare blank the caller keeps. Past that the list and the key
        // hint shrink in proportion to their heights (Yoga's flex-shrink);
        // the list's rows spill under the hint, which is drawn over them.
        let room = term_rows.saturating_sub(4);
        let (t, l, f) = (top.len(), list.len(), footer.len());
        if t + l + f <= room {
            top.extend(list);
            top.extend(footer);
            return top;
        }
        let overflow = (t + l + f - room) as f64;
        let list_h = l as f64 - overflow * l as f64 / (l + f).max(1) as f64;
        let footer_at = ((t as f64 + list_h) + 0.5).floor().max(0.0) as usize;
        let mut canvas = top;
        canvas.extend(list);
        canvas.truncate(room);
        canvas.resize(room, Line::default());
        for (offset, row) in footer.into_iter().enumerate() {
            let at = footer_at + offset;
            if at < room {
                canvas[at] = overlay(&canvas[at], row);
            }
        }
        canvas
    }

    fn footer_text(&self, width: usize) -> String {
        use super::hints::{list_select, row, Declaration, Hint};
        let filtered = self.filtered().len();
        let listing = self.rename.is_none() && !self.searching;
        let no_sessions = self.listed().next().is_none();
        let mut declarations = Vec::new();
        if filtered == 0 {
            declarations.push(Declaration::empty_list());
        }
        let own = if self.rename.is_some() {
            vec![Hint::action("confirm:no", "Settings", Some("cancel"))]
        } else {
            let mut own = Vec::new();
            if listing || no_sessions {
                own.push(Hint::on("ctrl+a", if self.all_projects { "only show current repo" } else { "show all projects" }));
            }
            if listing {
                own.push(Hint::on("ctrl+b", if self.branch_only { "show all branches" } else { "only show current branch" }));
                if filtered > 0 {
                    own.push(Hint::on("space", "preview"));
                    own.push(Hint::on("ctrl+r", "rename"));
                }
                own.push(Hint::on("Esc", "close"));
            }
            own
        };
        declarations.push(Declaration { typing: self.searching, ..Declaration::inside(own) });
        if self.searching {
            declarations.push(Declaration {
                typing: true,
                ..Declaration::inside(vec![
                    Hint { needs_rows: true, ..Hint::on("down", "navigate") },
                    Hint::on("escape", if self.query.is_empty() { "go back" } else { "clear" }),
                ])
            });
        }
        if listing {
            declarations.push(list_select(filtered));
        }
        let enter = if self.rename.is_some() { "save" } else if filtered > 0 && width >= 60 { "resume" } else { "" };
        row(&declarations, Some(enter), Some(enter), Some(""), Some(width)).text
    }
}

fn window(focus: usize, from: usize, len: usize, visible: usize) -> (usize, usize) {
    let focus = focus.min(len.saturating_sub(1));
    let mut from = from.min(len.saturating_sub(visible));
    if focus < from {
        from = focus;
    } else if focus >= from + visible {
        from = focus + 1 - visible;
    }
    (focus, from)
}

fn ink_wrap(text: &str, cols: usize) -> Vec<String> {
    let cols = cols.max(1);
    let mut rows = vec![String::new()];
    for (index, word) in text.split(' ').enumerate() {
        let mut used = rows.last().map_or(0, |row| row.width());
        if index > 0 {
            if used >= cols {
                rows.push(String::new());
                used = 0;
            }
            rows.last_mut().unwrap().push(' ');
            used += 1;
        }
        let len = word.width();
        if len > cols {
            let room = cols.saturating_sub(used);
            let this_line = 1 + (len.saturating_sub(room).saturating_sub(1)) / cols;
            let next_line = len.saturating_sub(1) / cols;
            if next_line < this_line {
                rows.push(String::new());
            }
            for grapheme in bun_width::graphemes::graphemes(word) {
                let w = bun_width::width(grapheme);
                if rows.last().map_or(0, |row| row.width()) + w > cols {
                    rows.push(String::new());
                }
                rows.last_mut().unwrap().push_str(grapheme);
            }
            continue;
        }
        if used + len > cols && used > 0 && len > 0 {
            rows.push(String::new());
        }
        rows.last_mut().unwrap().push_str(word);
    }
    rows.into_iter().map(|row| row.trim_matches(' ').to_string()).collect()
}

fn overlay(base: &Line<'static>, row: Line<'static>) -> Line<'static> {
    let mut cells: Vec<(String, Style)> = Vec::new();
    for span in &base.spans {
        for c in span.content.chars() {
            cells.push((c.to_string(), span.style));
            for _ in 1..c.width().unwrap_or(0) {
                cells.push((String::new(), span.style));
            }
        }
    }
    let mut col = 0;
    for span in row.spans {
        let paint = !span.content.trim().is_empty();
        for c in span.content.chars() {
            let w = c.width().unwrap_or(0).max(1);
            if paint {
                if cells.len() < col + w {
                    cells.resize(col + w, (" ".to_string(), Style::default()));
                }
                cells[col] = (c.to_string(), span.style);
                for cell in cells.iter_mut().skip(col + 1).take(w - 1) {
                    *cell = (String::new(), span.style);
                }
            }
            col += w;
        }
    }
    let mut spans: Vec<Span<'static>> = Vec::new();
    for (text, style) in cells {
        match spans.last_mut() {
            Some(last) if last.style == style => last.content.to_mut().push_str(&text),
            _ => spans.push(Span::styled(text, style)),
        }
    }
    Line::from(spans)
}

fn truncate_plain(text: &str, cap: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    for grapheme in bun_width::graphemes::graphemes(text) {
        let w = bun_width::width(grapheme);
        if used + w > cap {
            break;
        }
        used += w;
        out.push_str(grapheme);
    }
    out
}

fn truncate(text: &str, cap: usize) -> String {
    if text.width() <= cap {
        return text.to_string();
    }
    let mut out = truncate_plain(text, cap.saturating_sub(1));
    out.push('\u{2026}');
    out
}

fn short_ago(secs: u64) -> String {
    const UNITS: [(u64, &str); 6] = [
        (31_536_000, "y"),
        (2_592_000, "mo"),
        (604_800, "w"),
        (86_400, "d"),
        (3_600, "h"),
        (60, "m"),
    ];
    let (count, unit) = UNITS
        .iter()
        .find(|(size, _)| secs >= *size)
        .map(|(size, unit)| (secs / size, *unit))
        .unwrap_or((secs, "s"));
    format!("{count}{unit} ago")
}

pub(super) fn ago(secs: u64) -> String {
    const UNITS: [(u64, &str); 6] = [
        (31_536_000, "year"),
        (2_592_000, "month"),
        (604_800, "week"),
        (86_400, "day"),
        (3_600, "hour"),
        (60, "minute"),
    ];
    let (count, unit) = UNITS
        .iter()
        .find(|(size, _)| secs >= *size)
        .map(|(size, unit)| (secs / size, *unit))
        .unwrap_or((secs, "second"));
    if secs == 0 {
        return "now".to_string();
    }
    format!("{count} {unit}{} ago", if count == 1 { "" } else { "s" })
}

fn file_size(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} bytes");
    }
    let mut unit = 1024u64;
    let mut suffix = "KB";
    for next in ["MB", "GB"] {
        if bytes < unit * 1024 {
            break;
        }
        unit *= 1024;
        suffix = next;
    }
    let tenths = (u128::from(bytes) * 20 + u128::from(unit)) / (2 * u128::from(unit));
    if tenths % 10 == 0 {
        format!("{}{suffix}", tenths / 10)
    } else {
        format!("{}.{}{suffix}", tenths / 10, tenths % 10)
    }
}

fn sort(entries: &mut [Entry]) {
    let millis = |time: SystemTime| time.duration_since(UNIX_EPOCH).map_or(0, |since| since.as_millis());
    entries.sort_by(|a, b| {
        millis(b.modified)
            .cmp(&millis(a.modified))
            .then_with(|| millis(b.created).cmp(&millis(a.created)))
    });
}

fn load_dir(dir: &Path, local: bool, out: &mut Vec<Entry>) {
    let Ok(read) = std::fs::read_dir(dir) else {
        return;
    };
    for file in read.flatten() {
        let path = file.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
            continue;
        }
        let Some(id) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        if id.parse::<uuid::Uuid>().is_err() {
            continue;
        }
        let Ok(meta) = file.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        if let Some(reason) = crate::session::hidden_from_resume(id, &text) {
            crate::skills::debug_log_line(&reason);
            continue;
        }
        if let Some(kind) = session_kind(&text).filter(|kind| matches!(*kind, "daemon" | "daemon-worker")) {
            crate::skills::debug_log_line(&format!("Session {id} filtered from /resume: sessionKind={kind}"));
            continue;
        }
        let modified = meta.modified().unwrap_or(UNIX_EPOCH);
        let created = meta.created().unwrap_or(modified);
        out.push(parse(id, &text, meta.len(), modified, created, local, dir));
    }
}

fn session_kind(text: &str) -> Option<&'static str> {
    let row = text.split('\n').find(|line| line.contains("\"parentUuid\":")).unwrap_or(text);
    let key = "\"sessionKind\"";
    let value = row[row.find(key)? + key.len()..].trim_start().strip_prefix(':')?.trim_start().strip_prefix('"')?;
    let value = &value[..value.find('"')?];
    ["bg", "daemon", "daemon-worker"].into_iter().find(|kind| *kind == value)
}

fn parse(id: &str, text: &str, size: u64, modified: SystemTime, created: SystemTime, local: bool, dir: &Path) -> Entry {
    let background = session_kind(text) == Some("bg");
    let mut custom = None;
    let mut generated = None;
    let mut last = None;
    let mut first = None;
    let mut cwd = None;
    let mut branch = None;
    let mut agent_setting = None;
    let mut pr_number = None;
    let mut messages = 0;
    for line in text.lines() {
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let field = |key: &str| record.get(key).and_then(Value::as_str).map(str::to_string);
        if cwd.is_none() {
            cwd = field("cwd");
        }
        if let Some(name) = field("gitBranch").filter(|name| !name.is_empty()) {
            branch = Some(name);
        }
        let linked = match record.get("prNumber") {
            Some(Value::Number(number)) => number.as_u64(),
            Some(Value::String(text)) => parse_int(text).filter(|number| *number > 0).map(|number| number as u64),
            _ => None,
        };
        if let Some(number) = linked.filter(|number| *number > 0) {
            pr_number = Some(number);
        }
        let kind = record.get("type").and_then(Value::as_str);
        if matches!(kind, Some("user" | "assistant"))
            && record.get("isMeta").and_then(Value::as_bool) != Some(true)
            && record.get("isSidechain").and_then(Value::as_bool) != Some(true)
        {
            messages += 1;
        }
        match kind {
            Some("custom-title") => custom = field("customTitle").or(custom),
            Some("ai-title") => generated = field("aiTitle").or(generated),
            Some("last-prompt") => last = field("lastPrompt").or(last),
            Some("agent-setting") => agent_setting = field("agentSetting").filter(|name| !name.is_empty()).or(agent_setting),
            Some("user") if first.is_none()
                && record.get("isMeta").and_then(Value::as_bool) != Some(true)
                && record.get("isSidechain").and_then(Value::as_bool) != Some(true) =>
            {
                first = prompt_text(&record);
            }
            _ => {}
        }
    }
    let title = [custom, generated, last, first]
        .into_iter()
        .flatten()
        .map(|text| text.split_whitespace().collect::<Vec<_>>().join(" "))
        .find(|text| !text.is_empty())
        .unwrap_or_else(|| "(session)".to_string());
    let haystack = format!("{}\n{}", title, branch.as_deref().unwrap_or("")).to_lowercase();
    Entry {
        id: id.to_string(),
        path: dir.join(format!("{id}.jsonl")),
        cwd: cwd.unwrap_or_else(|| dir.display().to_string()),
        local,
        title,
        branch,
        agent_setting,
        modified,
        created,
        pr_number,
        background,
        size,
        messages,
        haystack,
    }
}

fn prompt_text(record: &Value) -> Option<String> {
    let content = record.pointer("/message/content")?;
    let text = match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .find(|block| block.get("type").and_then(Value::as_str) == Some("text"))?
            .get("text")?
            .as_str()?
            .to_string(),
        _ => return None,
    };
    let tag = |name: &str| {
        let open = format!("<{name}>");
        let start = text.find(&open)? + open.len();
        let end = text[start..].find(&format!("</{name}>"))? + start;
        Some(text[start..end].trim().to_string())
    };
    if let Some(name) = tag("command-name") {
        let args = tag("command-args").unwrap_or_default();
        return Some(if args.is_empty() { name } else { format!("{name} {args}") });
    }
    let trimmed = text.trim_start();
    if ["<local-command-", "<system-reminder>", "<bash-", "<task-notification>"]
        .iter()
        .any(|prefix| trimmed.starts_with(prefix))
    {
        return None;
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sdk_sessions_and_ones_where_nothing_was_said_are_not_listed() {
        let dir = std::env::temp_dir().join(format!("resume-picker-hidden-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let sdk = uuid::Uuid::new_v4().to_string();
        let empty = uuid::Uuid::new_v4().to_string();
        let titled = uuid::Uuid::new_v4().to_string();
        let real = uuid::Uuid::new_v4().to_string();
        let row = |extra: &str, content: &str| {
            format!(r#"{{"type":"user","uuid":"{}","parentUuid":null,"sessionId":"s","cwd":"/w"{extra},"message":{{"role":"user","content":"{content}"}}}}"#, uuid::Uuid::new_v4())
        };
        std::fs::write(dir.join(format!("{sdk}.jsonl")), row(r#","entrypoint":"sdk-cli""#, "hello") + "\n").unwrap();
        std::fs::write(dir.join(format!("{empty}.jsonl")), row("", "<local-command-stdout>x</local-command-stdout>") + "\n").unwrap();
        let title = format!(r#"{{"type":"custom-title","customTitle":"kept","sessionId":"{titled}"}}"#);
        std::fs::write(dir.join(format!("{titled}.jsonl")), row("", "<local-command-stdout>x</local-command-stdout>") + "\n" + &title + "\n").unwrap();
        std::fs::write(dir.join(format!("{real}.jsonl")), row("", "fix the build") + "\n").unwrap();
        let mut out = Vec::new();
        load_dir(&dir, true, &mut out);
        let _ = std::fs::remove_dir_all(&dir);
        let mut ids: Vec<&str> = out.iter().map(|entry| entry.id.as_str()).collect();
        ids.sort_unstable();
        let mut expected = vec![titled.as_str(), real.as_str()];
        expected.sort_unstable();
        assert_eq!(ids, expected);
    }

    #[test]
    fn background_sessions_are_marked_bg_and_service_sessions_are_left_out() {
        let dir = std::env::temp_dir().join(format!("resume-picker-bg-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let row = |kind: &str| {
            format!(r#"{{"type":"user","uuid":"{}","parentUuid":null,"sessionId":"s","cwd":"/w","sessionKind":"{kind}","userType":"external","message":{{"role":"user","content":"fix the build"}}}}"#, uuid::Uuid::new_v4())
        };
        let (bg, daemon, worker) = (uuid::Uuid::new_v4().to_string(), uuid::Uuid::new_v4().to_string(), uuid::Uuid::new_v4().to_string());
        std::fs::write(dir.join(format!("{bg}.jsonl")), row("bg") + "\n").unwrap();
        std::fs::write(dir.join(format!("{daemon}.jsonl")), row("daemon") + "\n").unwrap();
        std::fs::write(dir.join(format!("{worker}.jsonl")), row("daemon-worker") + "\n").unwrap();
        let mut out = Vec::new();
        load_dir(&dir, true, &mut out);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(out.iter().map(|entry| (entry.id.as_str(), entry.background)).collect::<Vec<_>>(), [(bg.as_str(), true)]);

        let mut list = picker(0);
        out[0].branch = Some("main".into());
        list.local = out;
        let text: Vec<String> = list
            .lines(80, 40, true, &Theme::default())
            .iter()
            .map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect())
            .collect();
        assert!(text.iter().any(|row| row.contains(" \u{b7} bg \u{b7} main \u{b7} ")), "{text:#?}");
    }

    fn picker(entries: usize) -> ResumePicker {
        let entry = |index: usize| Entry {
            id: format!("s{index}"), path: PathBuf::new(), cwd: "/w".into(), local: true, title: format!("t{index}"),
            branch: None, agent_setting: None, modified: SystemTime::now(), created: SystemTime::now(), pr_number: None, background: false, size: 0, messages: 1, haystack: String::new(),
        };
        ResumePicker {
            scroll_floor: std::cell::Cell::new(0), current: "me".into(), project: PathBuf::new(), label: "w".into(),
            branch: "main".into(), local: (0..entries).map(entry).collect(), everywhere: None,
            all_projects: false, branch_only: false, query: String::new(), searching: false, focus: 0, from: 0,
            counter: 1, listed_at: SystemTime::now(), rename: None, preview: None, pr: None, launch: false, mode_pinned: false,
        }
    }

    #[test]
    fn a_typed_burst_filters_and_esc_clears_the_query() {
        let mut list = picker(3);
        for (entry, title) in list.local.iter_mut().zip(["write unit tests", "refactor the database layer", "fix the login bug"]) {
            entry.title = title.into();
            entry.haystack = title.into();
        }
        let theme = Theme::for_name("dark");
        let press = |list: &mut ResumePicker, code: KeyCode| list.key(KeyEvent::new(code, KeyModifiers::NONE), 42, false, true);
        for ch in "data".chars() {
            assert!(matches!(press(&mut list, KeyCode::Char(ch)), KeyOutcome::Stay));
        }
        assert_eq!(list.query, "data");
        assert_eq!(list.filtered().iter().map(|entry| entry.title.as_str()).collect::<Vec<_>>(), ["refactor the database layer"]);
        let lines = list.lines(110, 42, false, &theme);
        let text: Vec<String> = lines.iter().map(|line| line.to_string()).collect();
        assert_eq!(text[1], "  Resume session");
        assert_eq!(text[2], "");
        assert_eq!(text[3], "  \u{2315} data ");
        assert!(!text.iter().any(|row| row.contains('\u{256d}') || row.contains('\u{2502}')), "{text:#?}");
        let row = lines.iter().find(|line| line.to_string().contains("refactor")).expect("the match");
        assert_eq!(row.spans[1].content, "\u{276f}");
        assert_eq!(row.spans[1].style, theme.dim_style());
        assert!(matches!(press(&mut list, KeyCode::Esc), KeyOutcome::Stay));
        assert!(list.query.is_empty() && list.searching);
        assert!(matches!(press(&mut list, KeyCode::Esc), KeyOutcome::Stay));
        assert!(!list.searching);
        assert!(matches!(press(&mut list, KeyCode::Esc), KeyOutcome::Cancel));
    }

    #[test]
    fn the_hint_row_sits_at_the_margin_and_wraps() {
        let list = picker(3);
        let text: Vec<String> = list.lines(110, 42, false, &Theme::for_name("dark")).iter().map(|line| line.to_string()).collect();
        let at = text.iter().position(|row| row.starts_with("  space to preview")).expect("the hint row");
        assert_eq!(text[at].trim_end(), "  space to preview \u{b7} enter to resume \u{b7} ctrl+a to show all projects \u{b7} ctrl+b to only show current branch \u{b7}");
        assert_eq!(text[at + 1].trim_end(), "  ctrl+r to rename \u{b7} esc to close");
    }

    #[test]
    fn the_hint_row_follows_the_declared_hints() {
        let mut list = picker(2);
        assert_eq!(
            list.footer_text(200),
            "\u{2191}/\u{2193} to navigate \u{b7} space to preview \u{b7} enter to resume \u{b7} ctrl+a to show all projects \u{b7} ctrl+b to only show current branch \u{b7} ctrl+r to rename \u{b7} esc to close"
        );
        assert_eq!(
            list.footer_text(56),
            "space to preview \u{b7} ctrl+a to show all projects \u{b7} ctrl+b to only show current branch \u{b7} ctrl+r to rename \u{b7} esc to close"
        );
        list.searching = true;
        assert_eq!(list.footer_text(200), "\u{2193} to navigate \u{b7} esc to go back");
        let mut empty = picker(0);
        assert_eq!(empty.footer_text(200), "ctrl+a to show all projects \u{b7} ctrl+b to only show current branch \u{b7} esc to close");
        empty.searching = true;
        assert_eq!(empty.footer_text(200), "ctrl+a to show all projects \u{b7} esc to go back");
    }

    #[test]
    fn relative_time_uses_the_largest_whole_unit() {
        assert_eq!(ago(36), "36 seconds ago");
        assert_eq!(ago(60), "1 minute ago");
        assert_eq!(ago(7_250), "2 hours ago");
        assert_eq!(ago(86_460), "1 day ago");
        assert_eq!(ago(14 * 86_400), "2 weeks ago");
        assert_eq!(ago(60 * 86_400), "2 months ago");
        assert_eq!(ago(400 * 86_400), "1 year ago");
    }

    #[test]
    fn sizes_round_half_up_and_drop_a_trailing_zero() {
        assert_eq!(file_size(66), "66 bytes");
        assert_eq!(file_size(1280), "1.3KB");
        assert_eq!(file_size(2048), "2KB");
        assert_eq!(file_size(61_133), "59.7KB");
        assert_eq!(file_size(2_200_000), "2.1MB");
    }

    #[test]
    fn titles_prefer_custom_then_generated_then_last_prompt() {
        let text = [
            r#"{"type":"user","message":{"role":"user","content":"first"},"cwd":"/w","gitBranch":"main"}"#,
            r#"{"type":"last-prompt","lastPrompt":"latest"}"#,
        ]
        .join("\n");
        let entry = parse("id", &text, 1, UNIX_EPOCH, UNIX_EPOCH, true, Path::new("/d"));
        assert_eq!(entry.title, "latest");
        assert_eq!(entry.branch.as_deref(), Some("main"));
        let titled = format!("{text}\n{}", r#"{"type":"custom-title","customTitle":"named"}"#);
        assert_eq!(parse("id", &titled, 1, UNIX_EPOCH, UNIX_EPOCH, true, Path::new("/d")).title, "named");
        let command = r#"{"type":"user","message":{"role":"user","content":"<command-name>/model</command-name>\n<command-args></command-args>"}}"#;
        assert_eq!(parse("id", command, 1, UNIX_EPOCH, UNIX_EPOCH, true, Path::new("/d")).title, "/model");
        assert_eq!(parse("id", "", 1, UNIX_EPOCH, UNIX_EPOCH, true, Path::new("/d")).title, "(session)");
    }

    #[test]
    fn sessions_sort_by_millisecond_mtime_then_birth_time() {
        let mut list = picker(4);
        let at = |micros: u64| UNIX_EPOCH + std::time::Duration::from_micros(micros);
        let stamps = [(5_000_100, 5_000_100), (5_000_900, 5_000_900), (5_000_500, 4_000_000), (6_000_000, 6_000_000)];
        for (entry, (modified, created)) in list.local.iter_mut().zip(stamps) {
            entry.modified = at(modified);
            entry.created = at(created);
        }
        sort(&mut list.local);
        assert_eq!(list.local.iter().map(|entry| entry.id.as_str()).collect::<Vec<_>>(), ["s3", "s0", "s1", "s2"]);
    }

    #[test]
    fn from_pr_values_name_a_pull_request() {
        assert_eq!(PrFilter::from_flag(""), Some(PrFilter::Any));
        assert_eq!(PrFilter::from_flag("123"), Some(PrFilter::Number(123)));
        assert_eq!(PrFilter::from_flag(" 42abc"), Some(PrFilter::Number(42)));
        assert_eq!(PrFilter::from_flag("https://github.com/acme/app/pull/77"), Some(PrFilter::Number(77)));
        assert_eq!(PrFilter::from_flag("gitlab.com/acme/app/-/merge_requests/9/diffs"), Some(PrFilter::Number(9)));
        assert_eq!(PrFilter::from_flag("bitbucket.org/acme/app/pull-requests/5"), Some(PrFilter::Number(5)));
        assert_eq!(PrFilter::from_flag("0"), None);
        assert_eq!(PrFilter::from_flag("-3"), None);
        assert_eq!(PrFilter::from_flag("feature"), None);
    }

    #[test]
    fn the_pr_filter_keeps_linked_sessions() {
        let mut list = picker(3);
        list.local[0].pr_number = Some(7);
        list.local[2].pr_number = Some(8);
        list.pr = Some(PrFilter::Any);
        assert_eq!(list.filtered().iter().map(|entry| entry.id.as_str()).collect::<Vec<_>>(), ["s0", "s2"]);
        list.pr = Some(PrFilter::Number(8));
        assert_eq!(list.filtered().iter().map(|entry| entry.id.as_str()).collect::<Vec<_>>(), ["s2"]);
        list.pr = Some(PrFilter::Number(9));
        assert!(list.filtered().is_empty());
        assert_eq!(list.footer_text(200), "ctrl+a to show all projects \u{b7} ctrl+b to only show current branch \u{b7} esc to close");
        let linked = r#"{"type":"pr-link","sessionId":"id","prNumber":31,"prUrl":"https://github.com/a/b/pull/31","prRepository":"a/b"}"#;
        assert_eq!(parse("id", linked, 1, UNIX_EPOCH, UNIX_EPOCH, true, Path::new("/d")).pr_number, Some(31));
    }
}
