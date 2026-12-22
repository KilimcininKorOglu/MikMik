use std::sync::{atomic::AtomicBool, Arc};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::{json, Value};
use tokio::sync::mpsc;

use super::{head, hint, wrap, App, MiscPanel};
use crate::feedback::drafts;
use crate::tui::markdown::Theme;
use crate::tui::option_list::{self, Item, Row};

const TYPES: [&str; 3] = ["bug", "idea", "missing_capability"];
const FAILURE_MODES: [&str; 16] = [
    "instruction_following", "destructive_actions", "code_quality", "repetition_and_looping", "model_regression",
    "overconfidence_and_hallucination", "context_and_memory", "overeager", "over_correction", "stopping_short",
    "dispute_or_decline", "subagent_overspawn", "tone_or_preachiness", "excessive_questions", "unwanted_scope", "other",
];
const TASKS: [&str; 8] = ["code_edit", "debug", "explain", "plan", "shell", "search", "review", "other"];
const DETAILS_LIMIT: usize = 10_240;
const DETAILS_FULL: &str = "That edit would push Details past the 10KB limit. Trim the details first.";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Field { Type, Title, Area, FailureMode, Task, Details, Send }
const FIELDS: [Field; 7] = [Field::Type, Field::Title, Field::Area, Field::FailureMode, Field::Task, Field::Details, Field::Send];

#[derive(Clone, PartialEq)]
struct Edits {
    kind: String,
    title: String,
    area: String,
    failure_mode: Option<String>,
    task: Option<String>,
    details: String,
}

enum View { List, Review, Submitting, Receipt { id: String, without_transcript: bool } }

enum Event {
    Loaded(Vec<Value>),
    Sent { id: String, without_transcript: bool },
    Failed(String),
}

pub(in crate::tui) enum Action { Stay, Close(Option<String>), WriteNew }

pub(in crate::tui) struct Panel {
    drafts: Option<Vec<Value>>,
    session: String,
    focus: usize,
    view: View,
    draft: Option<Value>,
    edits: Option<Edits>,
    field: usize,
    cursor: usize,
    scroll: option_list::Scroll,
    send_choice: usize,
    error: Option<String>,
    cancel: Arc<AtomicBool>,
    sender: mpsc::UnboundedSender<Event>,
    events: mpsc::UnboundedReceiver<Event>,
}

fn label(kind: &str) -> &str {
    match kind { "bug" => "bug", "idea" => "idea", "missing_capability" => "missing capability", other => other }
}

fn underscored(value: &Option<String>) -> String {
    value.as_deref().map_or_else(|| "(none)".to_owned(), |text| text.replace('_', " "))
}

fn age(created: &str) -> String {
    let Ok(at) = chrono::DateTime::parse_from_rfc3339(created) else { return "now".into() };
    let seconds = (chrono::Utc::now() - at.to_utc()).num_milliseconds();
    if seconds < 0 { return "now".into(); }
    let minutes = seconds / 60_000;
    if minutes < 60 { return format!("{}m", minutes.max(1)); }
    let hours = minutes / 60;
    if hours < 24 { format!("{hours}h") } else { format!("{}d", hours / 24) }
}

fn clean_line(text: &str) -> String {
    text.replace(['\r', '\n'], " ")
}

use crate::util::plural_s as plural;

impl Panel {
    pub fn open(app: &App) -> Self {
        let (sender, events) = mpsc::unbounded_channel();
        let panel = Self {
            drafts: None, session: drafts::session_id(&app.rt), focus: 0, view: View::List, draft: None, edits: None,
            field: FIELDS.len() - 1, cursor: 0, scroll: option_list::Scroll::default(), send_choice: 0, error: None, cancel: Arc::new(AtomicBool::new(false)), sender, events,
        };
        panel.reload();
        panel
    }

    fn reload(&self) {
        let sender = self.sender.clone();
        let session = self.session.clone();
        tokio::task::spawn_blocking(move || { let _ = sender.send(Event::Loaded(drafts::list_with_availability(&session))); });
    }

    fn ordered(&self) -> Vec<&Value> {
        let all = self.drafts.as_deref().unwrap_or_default();
        all.iter().filter(|draft| draft["source_session_id"] == self.session.as_str())
            .chain(all.iter().filter(|draft| draft["source_session_id"] != self.session.as_str())).collect()
    }

    fn current(&self) -> Option<Field> { self.edits.as_ref().map(|_| FIELDS[self.field]) }

    fn open_review(&mut self, draft: Value) {
        self.edits = Some(Edits {
            kind: draft["type"].as_str().unwrap_or("bug").to_owned(),
            title: clean_line(draft["title"].as_str().unwrap_or_default()),
            area: clean_line(draft.get("area").and_then(Value::as_str).unwrap_or_default()),
            failure_mode: draft.get("failure_mode").and_then(Value::as_str).map(str::to_owned),
            task: draft.get("task_category").and_then(Value::as_str).map(str::to_owned),
            details: draft["details"].as_str().unwrap_or_default().replace("\r\n", "\n"),
        });
        self.draft = Some(draft);
        self.field = FIELDS.len() - 1;
        self.send_choice = 0;
        self.error = None;
        self.view = View::Review;
    }

    fn edited(&self) -> Option<Value> {
        let (draft, edits) = (self.draft.as_ref()?, self.edits.as_ref()?);
        let mut next = draft.clone();
        next["type"] = json!(edits.kind);
        let title = if edits.title.trim().is_empty() { draft["title"].as_str().unwrap_or_default().to_owned() } else { edits.title.trim().to_owned() };
        next["title"] = json!(title);
        match edits.area.trim() {
            "" => { next.as_object_mut()?.remove("area"); }
            area => next["area"] = json!(area),
        }
        for (key, value) in [("failure_mode", &edits.failure_mode), ("task_category", &edits.task)] {
            match value { Some(value) => next[key] = json!(value), None => { next.as_object_mut()?.remove(key); } }
        }
        next["details"] = json!(if edits.details.trim().is_empty() { "" } else { edits.details.as_str() });
        (next != *draft).then_some(next)
    }

    fn back(&mut self) {
        if let Some(next) = self.edited() {
            if let Some(slot) = self.drafts.as_mut().and_then(|all| all.iter_mut().find(|draft| draft["draft_id"] == next["draft_id"])) { *slot = next.clone(); }
            let _ = drafts::save(&next);
        }
        self.view = View::List;
        self.draft = None;
        self.edits = None;
    }

    fn move_field(&mut self, step: isize) {
        self.error = None;
        self.field = (self.field as isize + step).clamp(0, FIELDS.len() as isize - 1) as usize;
        self.cursor = match FIELDS[self.field] {
            Field::Title | Field::Area => self.text().map_or(0, str::len),
            Field::Details => 0,
            _ => 0,
        };
    }

    fn text(&self) -> Option<&str> {
        let edits = self.edits.as_ref()?;
        match FIELDS[self.field] { Field::Title => Some(&edits.title), Field::Area => Some(&edits.area), Field::Details => Some(&edits.details), _ => None }
    }

    fn text_mut(&mut self) -> Option<&mut String> {
        let edits = self.edits.as_mut()?;
        match FIELDS[self.field] { Field::Title => Some(&mut edits.title), Field::Area => Some(&mut edits.area), Field::Details => Some(&mut edits.details), _ => None }
    }

    fn cycle(&mut self, step: isize) {
        let Some(edits) = self.edits.as_mut() else { return };
        let rotate = |options: &[&str], current: &Option<String>, step: isize| {
            let position = current.as_deref().and_then(|value| options.iter().position(|option| *option == value)).map_or(0, |index| index + 1) as isize;
            let next = (position + step).rem_euclid(options.len() as isize + 1) as usize;
            (next > 0).then(|| options[next - 1].to_owned())
        };
        match FIELDS[self.field] {
            Field::Type => {
                let index = TYPES.iter().position(|kind| *kind == edits.kind).unwrap_or(0) as isize;
                edits.kind = TYPES[(index + step).rem_euclid(TYPES.len() as isize) as usize].to_owned();
            }
            Field::FailureMode => edits.failure_mode = rotate(&FAILURE_MODES, &edits.failure_mode, step),
            Field::Task => edits.task = rotate(&TASKS, &edits.task, step),
            _ => {}
        }
    }

    fn edit_text(&mut self, key: KeyEvent) {
        let multiline = FIELDS[self.field] == Field::Details;
        let Some(text) = self.text().map(str::to_owned) else { return };
        let mut cursor = self.cursor.min(text.len());
        let mut value = text;
        let mut changed = false;
        let limit = |value: &str| value.len() > DETAILS_LIMIT;
        match key.code {
            KeyCode::Char('j') if key.modifiers.contains(KeyModifiers::CONTROL) && multiline => { value.insert(cursor, '\n'); cursor += 1; changed = true; }
            KeyCode::Enter if key.modifiers.contains(KeyModifiers::SHIFT) && multiline => { value.insert(cursor, '\n'); cursor += 1; changed = true; }
            KeyCode::Enter => { self.move_field(1); return; }
            KeyCode::Up if !multiline || !value[..cursor].contains('\n') => { self.move_field(-1); return; }
            KeyCode::Down if !multiline || !value[cursor..].contains('\n') => { self.move_field(1); return; }
            KeyCode::Up | KeyCode::Down => {
                let lines: Vec<&str> = value.split('\n').collect();
                let before = &value[..cursor];
                let row = before.matches('\n').count();
                let column = before.rsplit('\n').next().map_or(0, |line| line.chars().count());
                let target = if key.code == KeyCode::Up { row - 1 } else { row + 1 };
                let mut offset: usize = lines[..target].iter().map(|line| line.len() + 1).sum();
                offset += lines[target].char_indices().nth(column).map_or(lines[target].len(), |(index, _)| index);
                cursor = offset;
            }
            KeyCode::Left if cursor > 0 => cursor = value[..cursor].char_indices().next_back().map_or(0, |(index, _)| index),
            KeyCode::Right if cursor < value.len() => cursor += value[cursor..].chars().next().map_or(0, char::len_utf8),
            KeyCode::Home => cursor = value[..cursor].rfind('\n').map_or(0, |index| index + 1),
            KeyCode::End => cursor += value[cursor..].find('\n').unwrap_or(value.len() - cursor),
            KeyCode::Backspace if cursor > 0 => {
                let previous = value[..cursor].char_indices().next_back().map_or(0, |(index, _)| index);
                value.drain(previous..cursor);
                cursor = previous;
                changed = true;
            }
            KeyCode::Delete if cursor < value.len() => {
                let next = cursor + value[cursor..].chars().next().map_or(0, char::len_utf8);
                value.drain(cursor..next);
                changed = true;
            }
            KeyCode::Char(ch) if !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => {
                let ch = if ch == '\t' { ' ' } else { ch };
                value.insert(cursor, ch);
                cursor += ch.len_utf8();
                changed = true;
            }
            _ => {}
        }
        if changed && multiline && limit(&value) && value.len() >= self.text().map_or(0, str::len) {
            self.error = Some(DETAILS_FULL.to_owned());
            return;
        }
        if changed {
            if self.error.as_deref() == Some(DETAILS_FULL) { self.error = None; }
            let single_line = !multiline;
            if let Some(slot) = self.text_mut() { *slot = if single_line { clean_line(&value) } else { value }; }
            if single_line { cursor = cursor.min(self.text().map_or(0, str::len)); }
        }
        self.cursor = cursor;
    }

    pub fn key(&mut self, key: KeyEvent) -> Action {
        match &self.view {
            View::Submitting => Action::Stay,
            View::Receipt { id, without_transcript } => {
                let message = format!("Feedback sent{} (receipt {id})", if *without_transcript { " without the transcript" } else { "" });
                if self.drafts.as_ref().is_some_and(|all| !all.is_empty()) {
                    self.view = View::List;
                    self.draft = None;
                    Action::Stay
                } else {
                    Action::Close(Some(message))
                }
            }
            View::List => self.list_key(key),
            View::Review => self.review_key(key),
        }
    }

    fn list_key(&mut self, key: KeyEvent) -> Action {
        if self.drafts.is_none() { return Action::Stay; }
        let count = self.ordered().len();
        if matches!(key.code, KeyCode::Char('w' | 'W')) { return Action::WriteNew; }
        if count == 0 {
            return match key.code {
                KeyCode::Up | KeyCode::Down => Action::Stay,
                KeyCode::Enter => Action::WriteNew,
                _ => Action::Close(None),
            };
        }
        let Some(key) = option_list::read_key(count + 1, &self.scroll, &mut self.focus, key) else { return Action::Stay };
        match key.code {
            KeyCode::Up => self.focus = self.focus.saturating_sub(1),
            KeyCode::Down => self.focus = (self.focus + 1).min(count),
            KeyCode::Esc => return Action::Close(None),
            KeyCode::Enter => match self.ordered().get(self.focus).map(|draft| (*draft).clone()) {
                Some(draft) => self.open_review(draft),
                None => return Action::WriteNew,
            },
            KeyCode::Char('d' | 'D') if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(draft) = self.ordered().get(self.focus).map(|draft| (*draft).clone()) { self.discard(&draft); }
            }
            _ => {}
        }
        Action::Stay
    }

    fn discard(&mut self, draft: &Value) {
        let id = draft["draft_id"].as_str().unwrap_or_default().to_owned();
        match drafts::discard(&id) {
            Ok(removed) => {
                drafts::clear_notice(Some(&id));
                if removed && draft["source_session_id"] == self.session.as_str() { drafts::note_removed(1); }
                if let Some(all) = self.drafts.as_mut() { all.retain(|item| item["draft_id"] != id.as_str()); }
                let last = self.ordered().len();
                self.focus = self.focus.min(last);
                if matches!(self.view, View::Review) { self.view = View::List; self.draft = None; self.edits = None; }
            }
            Err(_) => self.error = Some("Couldn't discard the draft. Try again.".into()),
        }
    }

    fn review_key(&mut self, key: KeyEvent) -> Action {
        let Some(field) = self.current() else { return Action::Stay };
        if matches!(field, Field::Title | Field::Area | Field::Details) {
            if key.code == KeyCode::Esc {
                // Esc on a text field puts the saved text back and moves to Send.
                if let (Some(draft), Some(edits)) = (self.draft.as_ref(), self.edits.as_mut()) {
                    match field {
                        Field::Title => edits.title = clean_line(draft["title"].as_str().unwrap_or_default()),
                        Field::Area => edits.area = clean_line(draft.get("area").and_then(Value::as_str).unwrap_or_default()),
                        _ => edits.details = draft["details"].as_str().unwrap_or_default().replace("\r\n", "\n"),
                    }
                }
                self.field = FIELDS.len() - 1;
                self.error = self.error.take().filter(|error| error != DETAILS_FULL);
            } else {
                self.edit_text(key);
            }
            return Action::Stay;
        }
        match key.code {
            KeyCode::Esc => self.back(),
            KeyCode::Up => self.move_field(-1),
            KeyCode::Down => self.move_field(1),
            KeyCode::Left | KeyCode::Right if field != Field::Send => self.cycle(if key.code == KeyCode::Left { -1 } else { 1 }),
            KeyCode::Enter if field != Field::Send => self.move_field(1),
            KeyCode::Char('d' | 'D') if field == Field::Send && !key.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(draft) = self.draft.clone() { self.discard(&draft); }
            }
            _ => {}
        }
        if field == Field::Send {
            let options = self.send_options().len();
            match key.code {
                KeyCode::Down => { self.field = FIELDS.len() - 1; self.send_choice = (self.send_choice + 1).min(options - 1); }
                KeyCode::Up if self.send_choice > 0 => { self.field = FIELDS.len() - 1; self.send_choice -= 1; }
                KeyCode::Enter => return self.choose(),
                _ => {}
            }
        }
        Action::Stay
    }

    fn send_options(&self) -> Vec<&'static str> {
        let transcript = self.draft.as_ref().is_some_and(|draft| draft["transcriptAvailable"] == true);
        let mut options = vec!["Not now", "Send feedback, report only"];
        if transcript { options.push("Send feedback with transcript"); }
        options
    }

    fn choose(&mut self) -> Action {
        if self.send_choice == 0 {
            self.back();
            return Action::Stay;
        }
        if self.edits.as_ref().is_some_and(|edits| edits.title.trim().is_empty()) {
            self.error = Some("Title is blank. Type a title, or press esc on the field to restore it.".into());
            return Action::Stay;
        }
        if let Some(next) = self.edited() {
            if let Some(slot) = self.drafts.as_mut().and_then(|all| all.iter_mut().find(|draft| draft["draft_id"] == next["draft_id"])) { *slot = next.clone(); }
            if drafts::save(&next).is_err() { self.error = Some("Could not save the draft to disk.".into()); return Action::Stay; }
            self.draft = Some(next);
        }
        self.error = None;
        self.view = View::Submitting;
        Action::Stay
    }

    pub fn lines(&self, width: usize, rows: usize, fullscreen: bool, theme: &Theme) -> Vec<Line<'static>> {
        let accent = theme.suggestion;
        let mut out = head(width, "Feedback drafts", accent);
        out.push(Line::default());
        let dim = theme.dim_style();
        match &self.view {
            View::Submitting => out.push(Line::from("  Sending feedback…")),
            View::Receipt { id, without_transcript } => {
                if *without_transcript {
                    out.push(Line::from(vec![Span::styled("  ! ", Style::default().fg(theme.warning)), Span::styled("Feedback sent without the transcript", Style::default().fg(theme.warning)), Span::styled(format!(" · Receipt {id}"), dim)]));
                } else {
                    out.push(Line::from(vec![Span::styled("  ✔ ", Style::default().fg(theme.success)), Span::styled(format!("Feedback sent (receipt {id}). Thanks!"), Style::default().fg(theme.success))]));
                }
            }
            View::List => self.list_lines(width, rows, fullscreen, theme, &mut out),
            View::Review => self.review_lines(width, theme, &mut out),
        }
        out
    }

    fn list_lines(&self, width: usize, rows: usize, fullscreen: bool, theme: &Theme, out: &mut Vec<Line<'static>>) {
        let accent = theme.suggestion;
        let dim = theme.dim_style();
        let Some(_) = &self.drafts else { out.push(Line::from("  Loading drafts…")); return };
        let ordered = self.ordered();
        if ordered.is_empty() {
            out.push(Line::from("  No feedback drafts yet"));
            out.push(Line::from(vec![Span::raw("  "), Span::styled("When MikMik drafts feedback, it appears here for your review", dim)]));
            out.push(Line::default());
            out.push(Line::from(vec![Span::raw("  "), Span::styled("❯ + Write new feedback", Style::default().fg(accent))]));
            out.push(Line::default());
            out.push(Line::from(vec![Span::raw("  "), Span::styled("/bug works anytime. Any other key closes this panel.", dim)]));
            out.push(Line::default());
            out.push(hint("Enter to write new feedback · Esc to close", theme));
            return;
        }
        let own = ordered.iter().filter(|draft| draft["source_session_id"] == self.session.as_str()).count();
        let item = |draft: &&Value| {
            let transcript = if draft["transcriptAvailable"] == true { "transcript available" } else if draft["transcriptTooLarge"] == true { "transcript too large" } else { "transcript expired (report only)" };
            Row::Item(Item {
                label: clean_line(draft["title"].as_str().unwrap_or_default()),
                meta: vec![
                    label(draft["type"].as_str().unwrap_or("bug")).to_owned(),
                    age(draft["created_at"].as_str().unwrap_or_default()),
                    clean_line(draft["cwd"].as_str().unwrap_or_default()),
                    transcript.to_owned(),
                ],
                ..Item::default()
            })
        };
        let heading = |text: &'static str| Row::Heading(vec![Span::styled(text, Style::default().add_modifier(Modifier::BOLD))]);
        let mut list = Vec::new();
        if own > 0 {
            list.push(heading("This session"));
            list.extend(ordered[..own].iter().map(item));
        }
        if ordered.len() > own {
            list.push(heading("Other sessions"));
            list.extend(ordered[own..].iter().map(item));
        }
        list.push(Row::Heading(Vec::new()));
        list.push(Row::Item(Item { label: "+ Write new feedback".into(), ..Item::default() }));
        let count = usize::from(own > 0) + usize::from(ordered.len() > own) + ordered.len() + 2;
        let most = rows.saturating_sub(3 + if fullscreen { 0 } else { 6 }).max(5);
        let visible = if count > most { most - 2 } else { most };
        for line in option_list::render_counted(&list, self.focus, visible, width.saturating_sub(2), theme, Style::default().fg(accent), &self.scroll) {
            out.push(option_list::indent("  ", line));
        }
        out.push(Line::default());
        for text in wrap("Drafts live only on this machine and are never sent without you. Unsent drafts expire after 30 days.", width.saturating_sub(4).max(1)) {
            out.push(Line::from(vec![Span::raw("  "), Span::styled(text, dim)]));
        }
        out.push(Line::default());
        let on_draft = self.focus < ordered.len();
        out.push(hint(if on_draft { "↑/↓ to navigate · d to discard · Enter to review · Esc to close" } else { "↑/↓ to navigate · Enter to write new feedback · Esc to close" }, theme));
    }

    fn review_lines(&self, width: usize, theme: &Theme, out: &mut Vec<Line<'static>>) {
        let (Some(draft), Some(edits)) = (self.draft.as_ref(), self.edits.as_ref()) else { return };
        let accent = theme.suggestion;
        let dim = theme.dim_style();
        let focus_of = |field: Field| self.current() == Some(field);
        let pointer = |field: Field| Span::styled(if focus_of(field) { "❯ " } else { "  " }, Style::default().fg(accent));
        let text_width = width.saturating_sub(8).max(1);
        let cycler = |field: Field, name: &str, value: String| {
            let mut spans = vec![Span::raw("  "), pointer(field), Span::raw(format!("{name}: "))];
            if focus_of(field) {
                spans.push(Span::styled("◂ ", dim));
                spans.push(Span::raw(value));
                spans.push(Span::styled(" ▸", dim));
            } else {
                spans.push(Span::styled(value, dim));
            }
            Line::from(spans)
        };
        out.push(cycler(Field::Type, "Type", label(&edits.kind).to_owned()));
        let editor = |out: &mut Vec<Line<'static>>, field: Field, name: &str, value: &str, bold: bool, multiline: bool| {
            out.push(Line::from(vec![Span::raw("  "), pointer(field), Span::raw(name.to_owned())]));
            let style = if bold { Style::default().add_modifier(Modifier::BOLD) } else if multiline || field == Field::Area { dim } else { Style::default() };
            if focus_of(field) {
                let before = &value[..self.cursor.min(value.len())];
                let after = &value[self.cursor.min(value.len())..];
                let mut rows: Vec<String> = format!("{before}\u{0}{after}").split('\n').map(str::to_owned).collect();
                if rows.is_empty() { rows.push("\u{0}".into()); }
                for row in rows {
                    let mut spans = vec![Span::raw(if multiline { "      │ " } else { "      " })];
                    let mut parts = row.splitn(2, '\u{0}');
                    let head = parts.next().unwrap_or_default().to_owned();
                    spans.push(Span::raw(head));
                    if let Some(tail) = parts.next() {
                        let mut chars = tail.chars();
                        let under: String = chars.next().map_or(" ".to_owned(), |ch| ch.to_string());
                        spans.push(Span::styled(under, Style::default().add_modifier(Modifier::REVERSED)));
                        spans.push(Span::raw(chars.collect::<String>()));
                    }
                    out.push(Line::from(spans));
                }
            } else if multiline {
                // The preview renders the details as markdown: `**bold**` is bold.
                for row in value.split('\n').flat_map(|line| wrap(&line.replace("**", "\u{1}"), text_width.saturating_sub(2).max(1))) {
                    let mut spans = vec![Span::raw("      "), Span::styled("│ ", style)];
                    let mut bold = false;
                    for part in row.split('\u{1}') {
                        if !part.is_empty() { spans.push(Span::styled(part.to_owned(), if bold { style.add_modifier(Modifier::BOLD) } else { style })); }
                        bold = !bold;
                    }
                    out.push(Line::from(spans));
                }
            } else {
                for row in wrap(value, text_width) {
                    if !row.is_empty() { out.push(Line::from(vec![Span::raw("      "), Span::styled(row, style)])); }
                }
            }
        };
        editor(out, Field::Title, "Title:", &edits.title, true, false);
        editor(out, Field::Area, "Area:", &edits.area, false, false);
        out.push(cycler(Field::FailureMode, "Failure mode", underscored(&edits.failure_mode)));
        out.push(cycler(Field::Task, "Task", underscored(&edits.task)));
        editor(out, Field::Details, "Details:", &edits.details, false, true);
        out.push(Line::default());
        let requests = draft.get("request_ids").and_then(Value::as_array).map_or(0, |ids| ids.iter().filter(|id| id.is_string()).count().min(5));
        let mut info = format!("Environment info ({}, v{}, {}", clean_line(draft["os"].as_str().unwrap_or_default()), clean_line(draft["cli_version"].as_str().unwrap_or_default()), clean_line(draft["model"].as_str().unwrap_or_default()));
        if let Some(effort) = draft.get("effort").and_then(Value::as_str) { info.push_str(&format!(", effort {}", clean_line(effort))); }
        if let Some(kind) = draft.get("thinking_type").and_then(Value::as_str) {
            info.push_str(&format!(", thinking {kind}"));
            if let Some(budget) = draft.get("thinking_budget").and_then(Value::as_u64) { info.push_str(&format!(" (budget {budget})")); }
        }
        if let Some(turns) = draft.get("assistant_turn_count").and_then(Value::as_u64) {
            info.push_str(&format!(", turn {turns}"));
            if let Some(messages) = draft.get("message_count").and_then(Value::as_u64) { info.push_str(&format!("/{messages}")); }
            if let Some(subagents) = draft.get("subagent_count").and_then(Value::as_u64).filter(|count| *count > 0) {
                info.push_str(&format!(" with {subagents} {}", plural(subagents as usize, "subagent")));
            }
        }
        info.push_str(&format!(", drafted {} ago)", age(draft["created_at"].as_str().unwrap_or_default())));
        if requests > 0 { info.push_str(&format!(" and {requests} API request {} are", plural(requests, "id"))); } else { info.push_str(" is"); }
        info.push_str(" always attached.");
        let trigger = draft["trigger"].as_str().unwrap_or_default();
        if trigger != "model_judgment" { info.push_str(&format!(" The report is tagged \"{}\".", trigger.replace('_', " "))); }
        for row in wrap(&info, width.saturating_sub(6).max(1)) { out.push(Line::from(vec![Span::raw("    "), Span::styled(row, dim)])); }
        if let Some(error) = &self.error {
            out.push(Line::default());
            let (first, rest) = match error.split_once(". ") { Some((first, rest)) => (format!("{first}."), Some(rest.to_owned())), None => (error.clone(), None) };
            out.push(Line::from(vec![Span::raw("  "), Span::styled("✘ ", Style::default().fg(theme.error)), Span::styled(first, Style::default().fg(theme.error))]));
            if let Some(rest) = rest {
                for row in wrap(&rest, width.saturating_sub(4).max(1)) { out.push(Line::from(vec![Span::raw("    "), Span::styled(row, Style::default().fg(theme.error))])); }
            }
        }
        out.push(Line::default());
        for row in wrap("We may use these reports to debug related issues and improve Claude Code. Turn off Claude-drafted feedback anytime in /config.", width.saturating_sub(4).max(1)) {
            out.push(Line::from(vec![Span::raw("  "), Span::styled(row, dim)]));
        }
        out.push(Line::default());
        let live = focus_of(Field::Send);
        let options = self.send_options();
        for (index, option) in options.iter().enumerate() {
            let focus = live && index == self.send_choice;
            out.push(Line::from(vec![Span::raw("  "), Span::styled(if focus { "❯ " } else { "  " }, Style::default().fg(accent)), Span::styled(*option, if focus { Style::default().fg(accent) } else { Style::default() })]));
            let note = match index {
                1 if draft["transcriptAvailable"] != true => Some(if draft["transcriptTooLarge"] == true { "The transcript is too large (over 4MB)".to_owned() } else { "The transcript has expired".to_owned() }),
                2 => Some(if draft["source_session_id"] == self.session.as_str() { "Sends this conversation to Anthropic".to_owned() } else { format!("Sends that conversation to Anthropic: session {}, from {}", clean_line(draft["source_session_id"].as_str().unwrap_or_default()), clean_line(draft["cwd"].as_str().unwrap_or_default())) }),
                _ => None,
            };
            if let Some(note) = note {
                for row in wrap(&note, width.saturating_sub(8).max(1)) { out.push(Line::from(vec![Span::raw("      "), Span::styled(row, dim)])); }
            }
        }
        out.push(Line::default());
        let field = FIELDS[self.field];
        let mut parts = vec!["↑/↓ to move".to_owned()];
        if matches!(field, Field::Type | Field::FailureMode | Field::Task) { parts.push("←/→ to change".into()); }
        if field == Field::Send { parts.push("d to discard".into()); }
        parts.push(format!("Enter to {}", if field == Field::Send { "confirm" } else { "next" }));
        if field == Field::Details { parts.push("ctrl+j to new line".into()); }
        parts.push(if matches!(field, Field::Title | Field::Area | Field::Details) { "Esc to cancel edit".into() } else { "Esc to go back".into() });
        out.push(hint(&parts.join(" · "), theme));
    }
}

fn start_send(app: &mut App) {
    let Some(MiscPanel::FeedbackDrafts(panel)) = app.misc_panel.as_mut() else { return };
    let Some(draft) = panel.draft.clone() else { return };
    let with_transcript = panel.send_choice == 2;
    let sender = panel.sender.clone();
    let cancel = panel.cancel.clone();
    let rt = app.rt.clone();
    let messages = app.messages.clone();
    let id = draft["draft_id"].as_str().unwrap_or_default().to_owned();
    tokio::spawn(async move {
        let request = json!({"attach_transcript": with_transcript, "surface": "cli"});
        let (result, left_out) = crate::feedback::send::submit_draft_detailed(&rt, &id, &request, Some(&messages), &cancel).await;
        let event = match result.get("feedback_id").and_then(Value::as_str) {
            Some(feedback_id) => Event::Sent { id: feedback_id.to_owned(), without_transcript: left_out },
            None => Event::Failed(result.get("failure_reason").and_then(Value::as_str).unwrap_or("Couldn't send feedback. The draft is still queued. Try again later.").to_owned()),
        };
        let _ = sender.send(event);
    });
}

pub(super) fn key(app: &mut App, key: KeyEvent) {
    let Some(MiscPanel::FeedbackDrafts(panel)) = app.misc_panel.as_mut() else { return };
    let before = matches!(panel.view, View::Submitting);
    match panel.key(key) {
        Action::Stay => {}
        Action::Close(message) => {
            app.misc_panel = None;
            if let Some(text) = message { app.push_system(text); }
        }
        Action::WriteNew => {
            app.misc_panel = Some(MiscPanel::Feedback(super::feedback::Dialog::new("", false, false)));
        }
    }
    if !before && matches!(app.misc_panel, Some(MiscPanel::FeedbackDrafts(Panel { view: View::Submitting, .. }))) {
        start_send(app);
    }
    app.repin();
}

pub(super) fn service(app: &mut App) {
    let Some(MiscPanel::FeedbackDrafts(panel)) = app.misc_panel.as_mut() else { return };
    let Ok(event) = panel.events.try_recv() else { return };
    match event {
        Event::Loaded(all) => {
            let last = all.len();
            panel.drafts = Some(all);
            panel.focus = panel.focus.min(last);
        }
        Event::Sent { id, without_transcript } => {
            if panel.draft.as_ref().is_some_and(|draft| draft["source_session_id"] == panel.session.as_str()) { drafts::note_removed(1); }
            if let Some(draft_id) = panel.draft.as_ref().and_then(|draft| draft["draft_id"].as_str()).map(str::to_owned) {
                drafts::clear_notice(Some(&draft_id));
                if let Some(all) = panel.drafts.as_mut() { all.retain(|draft| draft["draft_id"] != draft_id.as_str()); }
            }
            panel.edits = None;
            panel.view = View::Receipt { id, without_transcript };
        }
        Event::Failed(message) => {
            panel.error = Some(message);
            panel.view = View::Review;
            panel.field = FIELDS.len() - 1;
            // The options list remounts: the cursor is back on "Not now".
            panel.send_choice = 0;
        }
    }
    app.repin();
}
