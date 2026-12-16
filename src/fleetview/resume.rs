use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, SystemTime};

use bun_width::StringWidth;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::tui::markdown::Theme;

const LIMIT: usize = 200;
pub(super) const REFUSAL_HOLD: Duration = Duration::from_millis(300);
pub(super) const ALREADY_LISTED: &str = "This session is already in the list. Press Enter on its row";

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Entry {
    pub session_id: String,
    pub path: PathBuf,
    pub title: String,
    pub modified: SystemTime,
    pub cwd: PathBuf,
}

pub(super) struct Picker {
    entries: Option<Vec<Entry>>,
    loading: Option<mpsc::Receiver<Vec<Entry>>>,
    failed: bool,
    focus: usize,
}

#[derive(Debug, PartialEq)]
pub(super) enum Key {
    Close,
    Refused(&'static str),
    Pick(Entry),
}

impl Picker {
    pub(super) fn open(cwd: PathBuf) -> Picker {
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(load(&cwd, &crate::bg::job_session_ids()));
        });
        Picker { entries: None, loading: Some(receiver), failed: false, focus: 0 }
    }

    #[cfg(test)]
    fn listed(entries: Vec<Entry>) -> Picker {
        Picker { entries: Some(entries), loading: None, failed: false, focus: 0 }
    }

    pub(super) fn poll(&mut self) {
        let Some(receiver) = &self.loading else { return };
        match receiver.try_recv() {
            Ok(entries) => {
                self.entries = Some(entries);
                self.loading = None;
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => {
                self.entries = Some(Vec::new());
                self.failed = true;
                self.loading = None;
            }
        }
    }

    pub(super) fn loading(&self) -> bool {
        self.loading.is_some()
    }

    pub(super) fn key(&mut self, key: &KeyEvent, listed: impl FnOnce() -> HashSet<String>) -> Option<Key> {
        if key.code == KeyCode::Esc
            || (key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c'))
            || key.modifiers.intersects(KeyModifiers::ALT | KeyModifiers::META)
        {
            return Some(Key::Close);
        }
        let count = self.entries.as_ref().map_or(0, Vec::len);
        if let Some(next) = super::defaults::step(self.focus, count, key) {
            self.focus = next;
            return None;
        }
        if key.code != KeyCode::Enter {
            return None;
        }
        let entry = self.entries.as_ref()?.get(self.focus)?;
        if listed().contains(&entry.session_id) {
            return Some(Key::Refused(ALREADY_LISTED));
        }
        Some(Key::Pick(entry.clone()))
    }

    pub(super) fn lines(&self, width: usize, theme: Option<&Theme>, now: SystemTime) -> Vec<Line<'static>> {
        let dim = theme.map_or_else(|| Style::default().add_modifier(Modifier::DIM), Theme::dim_style);
        let accent = theme.map_or_else(Style::default, |theme| Style::default().fg(theme.suggestion));
        let inner = width.saturating_sub(4);
        let boxed = |spans: Vec<Span<'static>>| {
            let mut used = 0;
            let mut kept = Vec::new();
            for span in spans {
                let room = inner.saturating_sub(used);
                if room == 0 {
                    break;
                }
                let text = super::truncate(span.content.as_ref(), room);
                used += text.width();
                kept.push(Span::styled(text, span.style));
            }
            let mut line = vec![Span::raw("│ ")];
            line.extend(kept);
            line.push(Span::raw(format!("{} │", " ".repeat(inner.saturating_sub(used)))));
            Line::from(line)
        };
        let mut lines = vec![Line::from(format!("╭{}╮", "─".repeat(width.saturating_sub(2))))];
        lines.push(boxed(vec![Span::styled("Resume a past session".to_string(), Style::default().add_modifier(Modifier::BOLD))]));
        let mut enter = false;
        match &self.entries {
            None => lines.push(boxed(vec![
                Span::raw(crate::tui::login_dialog::spinner_glyph()),
                Span::raw(" Looking for past sessions\u{2026}"),
            ])),
            Some(_) if self.failed => lines.push(boxed(vec![
                Span::styled("Couldn't load past sessions".to_string(), theme.map_or_else(Style::default, |theme| Style::default().fg(theme.error))),
                Span::styled(" \u{b7} Close this and run /resume again".to_string(), dim),
            ])),
            Some(entries) if entries.is_empty() => lines.push(boxed(vec![Span::styled("No past sessions to resume".to_string(), dim)])),
            Some(entries) => {
                enter = true;
                let (start, end) = super::defaults::window_rows(self.focus, entries.len());
                if start > 0 {
                    lines.push(boxed(vec![Span::styled(format!("  \u{2191} {start} more"), dim)]));
                }
                for (at, entry) in entries.iter().enumerate().take(end).skip(start) {
                    let focused = at == self.focus;
                    let age_ms = now.duration_since(entry.modified).map_or(0, |age| age.as_millis() as i64);
                    let age = super::age_text(age_ms);
                    let room = inner.saturating_sub(2 + age.width());
                    let title = super::truncate(&entry.title, room);
                    let gap = room.saturating_sub(title.width());
                    lines.push(boxed(vec![
                        if focused { Span::styled("\u{276f} ", accent) } else { Span::raw("  ") },
                        Span::styled(title, if focused { accent } else { Style::default() }),
                        Span::raw(" ".repeat(gap)),
                        Span::styled(age, dim),
                    ]));
                }
                if end < entries.len() {
                    lines.push(boxed(vec![Span::styled(format!("  \u{2193} {} more", entries.len() - end), dim)]));
                }
            }
        }
        lines.push(boxed(Vec::new()));
        let mut hints = Vec::new();
        if enter {
            hints.push(crate::keybindings::chord_hint(&["up", "down"], "navigate", false));
            hints.push(crate::keybindings::chord_hint(&["enter"], "resume in the background", false));
        }
        hints.push(crate::keybindings::chord_hint(&["escape"], "close", false));
        lines.push(boxed(vec![Span::styled(hints.join(" \u{b7} "), dim)]));
        lines.push(Line::from(format!("╰{}╯", "─".repeat(width.saturating_sub(2)))));
        lines
    }
}

fn load(cwd: &Path, listed: &HashSet<String>) -> Vec<Entry> {
    crate::session::list_sessions(cwd)
        .into_iter()
        .take(LIMIT)
        .filter(|meta| !listed.contains(&meta.id))
        .filter(|meta| {
            !meta.path.parent().and_then(|dir| crate::session_sidecars::read_archived(dir, &meta.id)).is_some_and(|(archived, _)| archived)
        })
        .filter_map(|meta| {
            let rows = crate::session::read_rows(&meta.path);
            if nothing_said(&rows) {
                return None;
            }
            let recorded = rows.iter().find_map(|row| row.get("cwd").and_then(serde_json::Value::as_str)).map(PathBuf::from);
            Some(Entry {
                title: title(&rows, &meta.id),
                cwd: recorded.unwrap_or_else(|| cwd.to_path_buf()),
                modified: SystemTime::UNIX_EPOCH + Duration::from_secs(meta.modified),
                session_id: meta.id,
                path: meta.path,
            })
        })
        .collect()
}

fn content_text(row: &serde_json::Value) -> Option<String> {
    match row.pointer("/message/content")? {
        serde_json::Value::String(text) => Some(text.clone()),
        serde_json::Value::Array(blocks) => {
            let texts: Vec<&str> = blocks.iter().filter_map(|block| block.get("text").and_then(serde_json::Value::as_str)).collect();
            (!texts.is_empty()).then(|| texts.join("\n"))
        }
        _ => None,
    }
}

fn nothing_said(rows: &[serde_json::Value]) -> bool {
    !rows.iter().any(|row| {
        let kind = row.get("type").and_then(serde_json::Value::as_str);
        let text = content_text(row).unwrap_or_default();
        if text.contains("<command-args>") && !text.contains("<command-args></command-args>") {
            return true;
        }
        matches!(kind, Some("user" | "assistant" | "queued_command"))
            && !(text.starts_with("<local-command-") || text.starts_with("<command-name>/exit<"))
    })
}

fn without_reminders(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("<system-reminder") {
        out.push_str(&rest[..start]);
        match rest[start..].find("</system-reminder>") {
            Some(end) => rest = &rest[start + end + "</system-reminder>".len()..],
            None => {
                rest = "";
                break;
            }
        }
    }
    out.push_str(rest);
    out.trim().to_string()
}

fn title(rows: &[serde_json::Value], session_id: &str) -> String {
    let last = |kind: &str, key: &str| {
        rows.iter()
            .rev()
            .filter(|row| row.get("type").and_then(serde_json::Value::as_str) == Some(kind))
            .find_map(|row| row.get(key).and_then(serde_json::Value::as_str))
            .filter(|text| !text.trim().is_empty())
            .map(str::to_string)
    };
    let first_prompt = rows
        .iter()
        .filter(|row| row.get("type").and_then(serde_json::Value::as_str) == Some("user"))
        .filter(|row| row.get("isMeta").and_then(serde_json::Value::as_bool) != Some(true))
        .filter(|row| row.get("isSidechain").and_then(serde_json::Value::as_bool) != Some(true))
        .filter(|row| row.get("toolUseResult").is_none())
        .find_map(content_text);
    let autonomous = first_prompt.as_deref().is_some_and(|text| text.starts_with("<tick>"));
    let prompt = first_prompt.as_deref().map(without_reminders).filter(|text| !text.is_empty() && !autonomous);
    let name = last("agent-name", "agentName")
        .or_else(|| last("custom-title", "customTitle"))
        .or_else(|| last("ai-title", "aiTitle"))
        .or_else(|| last("summary", "summary"))
        .or(prompt)
        .or_else(|| autonomous.then(|| "Autonomous session".to_string()))
        .unwrap_or_else(|| session_id.chars().take(8).collect());
    name.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(super) fn promote(entry: &Entry, launcher_cwd: &Path) -> Result<String, String> {
    if !crate::agentview::session_holders(&entry.session_id).is_empty() {
        return Err(crate::bg::RUNNING_IN_ANOTHER_TERMINAL.to_string());
    }
    let short: String = entry.session_id.chars().take(8).collect();
    if crate::bg::job_exists(&short) || crate::bg::job_session_ids().contains(&entry.session_id) {
        return Err(ALREADY_LISTED.to_string());
    }
    if std::fs::metadata(&entry.path).is_err() {
        return Err("This session's file is no longer on disk. It may have been cleaned up".to_string());
    }
    let cwd = if entry.cwd.is_absolute() && entry.cwd.is_dir() { entry.cwd.as_path() } else { launcher_cwd };
    crate::bg::promote_session(&entry.session_id, &entry.title, cwd, &entry.path).map_err(|error| format!("Couldn't open {}: {error}", entry.title))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn entry(id: &str, title: &str, age: u64) -> Entry {
        Entry {
            session_id: id.to_string(),
            path: PathBuf::from(format!("/nonexistent/{id}.jsonl")),
            title: title.to_string(),
            modified: SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000 - age),
            cwd: PathBuf::from("/nonexistent"),
        }
    }

    fn text(lines: &[Line<'_>]) -> Vec<String> {
        lines.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect()).collect()
    }

    #[test]
    fn the_picker_lists_past_sessions_with_their_age_and_refuses_one_already_listed() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let mut picker = Picker::listed(vec![entry("aaaa1111", "fix the parser", 3 * 3600), entry("bbbb2222", "write docs", 120)]);
        let rows = text(&picker.lines(80, None, now));
        assert_eq!(rows[1], "│ Resume a past session                                                        │");
        assert_eq!(rows[2], "│ ❯ fix the parser                                                          3h │");
        assert_eq!(rows[3], "│   write docs                                                              2m │");
        assert!(rows[5].contains("to resume in the background") && rows[5].contains("to close"), "{rows:?}");
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        assert_eq!(picker.key(&key(KeyCode::Down), HashSet::new), None);
        assert_eq!(picker.key(&key(KeyCode::Enter), || HashSet::from(["bbbb2222".to_string()])), Some(Key::Refused(ALREADY_LISTED)));
        assert_eq!(picker.key(&key(KeyCode::Enter), HashSet::new), Some(Key::Pick(entry("bbbb2222", "write docs", 120))));
        assert_eq!(picker.key(&key(KeyCode::Esc), HashSet::new), Some(Key::Close));
    }

    #[test]
    fn an_empty_list_offers_only_close() {
        let rows = text(&Picker::listed(Vec::new()).lines(80, None, SystemTime::now()));
        assert!(rows[2].contains("No past sessions to resume"), "{rows:?}");
        assert!(!rows[4].contains("resume in the background") && rows[4].contains("to close"), "{rows:?}");
        let mut empty = Picker::listed(Vec::new());
        assert_eq!(empty.key(&KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), HashSet::new), None);
    }

    #[test]
    fn a_title_follows_names_then_titles_then_the_first_prompt() {
        let prompt = json!({"type": "user", "message": {"content": "<system-reminder>x</system-reminder>  fix the\nparser "}});
        assert_eq!(title(&[prompt.clone()], "0123456789"), "fix the parser");
        assert_eq!(title(&[prompt.clone(), json!({"type": "ai-title", "aiTitle": "Parser fix"})], "0123456789"), "Parser fix");
        assert_eq!(
            title(&[prompt.clone(), json!({"type": "ai-title", "aiTitle": "Parser fix"}), json!({"type": "custom-title", "customTitle": "mine"})], "0123456789"),
            "mine"
        );
        assert_eq!(title(&[json!({"type": "user", "message": {"content": "<tick>wake</tick>"}})], "0123456789"), "Autonomous session");
        assert_eq!(title(&[], "0123456789"), "01234567");
    }

    #[test]
    fn a_session_where_nothing_was_said_is_left_out() {
        assert!(nothing_said(&[json!({"type": "user", "message": {"content": "<command-name>/exit</command-name>"}})]));
        assert!(nothing_said(&[json!({"type": "custom-title", "customTitle": "x"})]));
        assert!(!nothing_said(&[json!({"type": "user", "message": {"content": "hello"}})]));
    }
}
