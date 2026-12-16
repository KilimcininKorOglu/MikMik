use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::{json, Value};
use bun_width::StringWidth;

use super::hints::{Declaration, Hint};
use super::markdown::Theme;
use super::option_list::{self, Lines, Row, Scroll};
use super::UiItem;
use crate::diff_panel::{self as git, DiffSource, Mode};

const VISIBLE: usize = 7;
const LINE_LIMIT: u64 = 400;
const PREVIEW_CHARS: usize = 30;
pub(super) const DISMISSED: &str = "Diff dialog dismissed";

#[derive(Clone, Debug, Default, PartialEq)]
struct FileRow {
    path: String,
    added: u64,
    removed: u64,
    is_binary: bool,
    is_large_file: bool,
    is_truncated: bool,
    is_untracked: bool,
}

#[derive(Clone, Debug, PartialEq)]
enum Against {
    WorkingTree,
    Branch(String),
}

#[derive(Clone, Debug)]
struct Data {
    stats: Option<(u64, u64, u64)>,
    files: Vec<FileRow>,
    hunks: HashMap<String, Vec<git::Hunk>>,
    loading: bool,
    against: Against,
    no_commits: bool,
}

impl Data {
    fn loading() -> Data {
        Data { stats: None, files: Vec::new(), hunks: HashMap::new(), loading: true, against: Against::WorkingTree, no_commits: false }
    }

    fn empty() -> Data {
        Data { loading: false, ..Data::loading() }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct TurnFile {
    path: String,
    truncated: bool,
    hunks: Vec<git::Hunk>,
    added: u64,
    removed: u64,
}

#[derive(Clone, Debug, PartialEq)]
struct Turn {
    index: usize,
    preview: String,
    files: Vec<TurnFile>,
}

enum Event<'a> {
    Prompt(&'a str),
    Result(&'a Value),
}

fn preview(prompt: &str) -> String {
    if prompt.chars().count() <= PREVIEW_CHARS {
        return prompt.to_string();
    }
    format!("{}\u{2026}", prompt.chars().take(PREVIEW_CHARS - 1).collect::<String>())
}

fn count(lines: &[String], sign: char) -> u64 {
    lines.iter().filter(|line| line.starts_with(sign)).count() as u64
}

fn turns_of<'a>(events: impl IntoIterator<Item = Event<'a>>) -> Vec<Turn> {
    let mut turns: Vec<Turn> = Vec::new();
    let mut current: Option<Turn> = None;
    let mut last = 0;
    for event in events {
        match event {
            Event::Prompt(prompt) => {
                turns.extend(current.take().filter(|turn| !turn.files.is_empty()));
                last += 1;
                current = Some(Turn { index: last, preview: preview(prompt), files: Vec::new() });
            }
            Event::Result(result) => {
                let Some(turn) = current.as_mut() else { continue };
                if result.get("staged") == Some(&Value::Bool(true)) {
                    continue;
                }
                let Some(path) = result.get("filePath").and_then(Value::as_str) else { continue };
                let patch: Vec<git::Hunk> = result
                    .get("structuredPatch")
                    .and_then(Value::as_array)
                    .map(|patch| {
                        patch
                            .iter()
                            .map(|hunk| git::Hunk {
                                old_start: hunk.get("oldStart").and_then(Value::as_i64).unwrap_or(0),
                                new_start: hunk.get("newStart").and_then(Value::as_i64).unwrap_or(0),
                                lines: hunk.get("lines").and_then(Value::as_array).map(|lines| lines.iter().filter_map(|line| line.as_str().map(str::to_string)).collect()).unwrap_or_default(),
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let created = result.get("type").and_then(Value::as_str) == Some("create");
                let content = result.get("content").and_then(Value::as_str).filter(|_| created);
                if patch.is_empty() && content.is_none() {
                    continue;
                }
                let at = match turn.files.iter().position(|file| file.path == path) {
                    Some(at) => at,
                    None => {
                        turn.files.push(TurnFile { path: path.to_string(), truncated: false, hunks: Vec::new(), added: 0, removed: 0 });
                        turn.files.len() - 1
                    }
                };
                let file = &mut turn.files[at];
                match (patch.is_empty(), content) {
                    (true, Some(content)) => {
                        file.added += content.split('\n').count() as u64;
                        let lines = content.split('\n').take(git::LINE_LIMIT + 1).map(|line| format!("+{line}")).collect();
                        file.hunks.push(git::Hunk { old_start: 0, new_start: 1, lines });
                    }
                    _ => {
                        for hunk in &patch {
                            file.added += count(&hunk.lines, '+');
                            file.removed += count(&hunk.lines, '-');
                        }
                        file.hunks.extend(patch);
                    }
                }
                let (mut hunks, truncated) = git::capped(std::mem::take(&mut file.hunks));
                hunks.retain(|hunk| !hunk.lines.is_empty());
                file.hunks = hunks;
                file.truncated |= truncated;
            }
        }
    }
    turns.extend(current.filter(|turn| !turn.files.is_empty()));
    turns.reverse();
    turns
}

fn by_path(a: &str, b: &str) -> std::cmp::Ordering {
    a.to_lowercase().cmp(&b.to_lowercase()).then_with(|| b.cmp(a))
}

fn turn_data(turn: &Turn) -> Data {
    let mut files: Vec<FileRow> = turn.files.iter().map(|file| FileRow { path: file.path.clone(), added: file.added, removed: file.removed, is_truncated: file.truncated, ..FileRow::default() }).collect();
    files.sort_by(|a, b| by_path(&a.path, &b.path));
    let added = turn.files.iter().map(|file| file.added).sum();
    let removed = turn.files.iter().map(|file| file.removed).sum();
    Data {
        stats: Some((turn.files.len() as u64, added, removed)),
        files,
        hunks: turn.files.iter().map(|file| (file.path.clone(), file.hunks.clone())).collect(),
        loading: false,
        against: Against::WorkingTree,
        no_commits: false,
    }
}

fn read_working_tree(cwd: &Path) -> Data {
    let Ok(Some(source)) = DiffSource::resolve(cwd) else { return Data::empty() };
    let mut data = match source.fetch_diff(Mode::Uncommitted, 0.0) {
        git::Outcome::Data(data) => data,
        git::Outcome::NoRepository | git::Outcome::Unavailable => return Data::empty(),
    };
    if data.stats.files_count == 0 && !data.is_unborn {
        if let git::Outcome::Data(branch) = source.fetch_diff(Mode::Branch, 0.0) {
            if branch.stats.files_count > 0 && matches!(branch.source, git::Source::Branch { .. }) {
                data = branch;
            }
        }
    }
    let bodies = source.fetch_hunks(&data, &data.files);
    let mut files = Vec::new();
    let mut hunks = HashMap::new();
    for file in &data.files {
        let path = git::display_path(file);
        let body = bodies.get(&file.path).cloned().flatten();
        let is_large_file = body.as_ref().is_some_and(|body| body.is_large);
        let capped = body.as_ref().is_some_and(|body| body.is_truncated);
        files.push(FileRow {
            path: path.clone(),
            added: file.added,
            removed: file.removed,
            is_binary: file.is_binary,
            is_large_file,
            is_truncated: !is_large_file && !file.is_binary && (file.added + file.removed > LINE_LIMIT || capped),
            is_untracked: file.is_untracked,
        });
        hunks.insert(path, body.map(|body| body.hunks).unwrap_or_default());
    }
    files.sort_by(|a, b| by_path(&a.path, &b.path));
    let against = match &data.source {
        git::Source::Branch { base_branch } => Against::Branch(base_branch.clone()),
        git::Source::WorkingTree { .. } => Against::WorkingTree,
    };
    Data {
        stats: Some((data.stats.files_count, data.stats.lines_added, data.stats.lines_removed)),
        files,
        hunks,
        loading: false,
        against,
        no_commits: data.is_unborn,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    List,
    Detail,
}

pub(super) enum Outcome {
    Stay,
    Close(&'static str),
}

pub(super) struct Dialog {
    current: Arc<Mutex<Data>>,
    turns: Vec<Turn>,
    cwd: PathBuf,
    view: View,
    source: usize,
    focus: (usize, usize),
    scroll: Scroll,
    reader: Scroll,
}

impl Dialog {
    pub(super) fn open(cwd: PathBuf, items: &[UiItem]) -> Dialog {
        let current = Arc::new(Mutex::new(Data::loading()));
        let slot = Arc::clone(&current);
        let at = cwd.clone();
        std::thread::spawn(move || {
            let data = read_working_tree(&at);
            *slot.lock().unwrap_or_else(|error| error.into_inner()) = data;
        });
        let events = items.iter().filter_map(|item| match item {
            UiItem::User(text) if !text.is_empty() => Some(Event::Prompt(text.as_str())),
            UiItem::Tool { result_json: Some(result), subagent, .. } if subagent.is_empty() => Some(Event::Result(result)),
            _ => None,
        });
        Dialog::with(current, turns_of(events), cwd)
    }

    fn with(current: Arc<Mutex<Data>>, turns: Vec<Turn>, cwd: PathBuf) -> Dialog {
        Dialog { current, turns, cwd, view: View::List, source: 0, focus: (0, 0), scroll: Scroll::default(), reader: Scroll::default() }
    }

    fn sources(&self) -> usize {
        self.turns.len() + 1
    }

    fn turn(&self) -> Option<&Turn> {
        self.source.checked_sub(1).and_then(|at| self.turns.get(at))
    }

    fn data(&self) -> Data {
        match self.turn() {
            Some(turn) => turn_data(turn),
            None => self.current.lock().unwrap_or_else(|error| error.into_inner()).clone(),
        }
    }

    fn index(&self) -> usize {
        if self.focus.0 == self.source { self.focus.1 } else { 0 }
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> Outcome {
        let data = self.data();
        let count = data.files.len();
        let key = if self.view == View::List && count > 0 {
            let mut at = self.index();
            let Some(key) = option_list::read_key(count, &self.reader, &mut at, key) else { return Outcome::Stay };
            self.focus = (self.source, at);
            key
        } else {
            key
        };
        if !key.modifiers.difference(KeyModifiers::SHIFT).is_empty() {
            return Outcome::Stay;
        }
        match (self.view, key.code) {
            (View::Detail, KeyCode::Esc) => self.view = View::List,
            (View::List, KeyCode::Esc) => return Outcome::Close(DISMISSED),
            (View::List, KeyCode::Left | KeyCode::Right) if self.sources() > 1 => {
                let step = if key.code == KeyCode::Left { self.sources() - 1 } else { 1 };
                self.source = (self.source + step) % self.sources();
            }
            (View::List, KeyCode::Up | KeyCode::Char('k')) if count > 0 => self.focus = (self.source, self.index().saturating_sub(1)),
            (View::List, KeyCode::Down | KeyCode::Char('j')) if count > 0 => self.focus = (self.source, (self.index() + 1).min(count - 1)),
            (View::List, KeyCode::Enter) if count > 0 => {
                self.view = View::Detail;
            }
            _ => {}
        }
        Outcome::Stay
    }

    pub(super) fn lines(&self, width: usize, accent: Color, theme: &Theme) -> Vec<Line<'static>> {
        let data = self.data();
        let dim = theme.dim_style();
        let turn = self.turn();
        let no_commits = turn.is_none() && data.no_commits;
        let (title, detail) = match (turn, &data.against) {
            (Some(turn), _) => (format!("Turn {}", turn.index), if turn.preview.is_empty() { String::new() } else { format!("\"{}\"", turn.preview) }),
            (None, _) if no_commits => ("Staged and new files".to_string(), "(no commits yet)".to_string()),
            (None, Against::Branch(base)) => ("Branch changes".to_string(), format!("(vs {base})")),
            (None, Against::WorkingTree) => ("Uncommitted changes".to_string(), "(git diff HEAD)".to_string()),
        };
        let mut out = vec![Line::from(Span::styled("\u{2500}".repeat(width), Style::default().fg(accent)))];
        let mut heading = vec![Span::raw("  "), Span::styled(title, Style::default().fg(accent).add_modifier(Modifier::BOLD))];
        if !detail.is_empty() {
            heading.push(Span::styled(format!(" {detail}"), dim));
        }
        out.push(Line::from(heading));
        out.push(Line::default());
        let inner = width.saturating_sub(4).max(1);
        if self.sources() > 1 {
            let mut tabs = vec![Span::raw("  ")];
            let navigable = self.view == View::List;
            for at in 0..self.sources() {
                if at > 0 {
                    tabs.push(Span::raw(" "));
                }
                let label = match at {
                    0 => "Current".to_string(),
                    _ => format!("T{}", self.turns[at - 1].index),
                };
                let keys = navigable.then(|| super::hit::tab_steps(KeyCode::Right, self.source, at, self.sources()));
                tabs.push(super::hit::tab(&label, at == self.source, navigable, theme.suggestion, theme, keys));
            }
            out.push(Line::from(tabs));
            out.push(Line::default());
        }
        if let Some((files, added, removed)) = data.stats {
            let mut spans = vec![Span::raw("  "), Span::styled(format!("{files} {} changed", if files == 1 { "file" } else { "files" }), dim)];
            let stats = counts(added, removed, false, theme);
            if !stats.is_empty() {
                spans.push(Span::styled(" ", dim));
                spans.extend(stats);
            }
            out.push(Line::from(spans));
            out.push(Line::default());
        }
        let file = data.files.get(self.index());
        if data.files.is_empty() {
            if data.loading {
                out.push(Line::from(vec![Span::raw("  "), Span::raw(format!("{} ", super::spinner_glyph())), Span::raw("Loading diff\u{2026}")]));
            } else {
                let empty = if turn.is_some() {
                    "No file changes in this turn"
                } else if data.stats.is_some_and(|(files, _, _)| files > 0) {
                    "Too many files to display details"
                } else {
                    "No changes yet"
                };
                out.push(Line::from(vec![Span::raw("  "), Span::styled(empty, dim)]));
            }
        } else if self.view == View::List {
            out.extend(self.list_lines(&data, width.saturating_sub(2), theme).into_iter().map(|line| option_list::indent("  ", line)));
        } else if let Some(file) = file {
            out.extend(self.detail_lines(file, data.hunks.get(&file.path).map(Vec::as_slice).unwrap_or(&[]), inner, theme));
        }
        out.push(Line::default());
        let close = if self.view == View::List { "close" } else { "go back" };
        let mut said = Vec::new();
        if !data.files.is_empty() {
            said.push(Hint { on: vec!["up".into(), "down".into()], hint: Some((if self.view == View::List { "navigate" } else { "scroll" }).into()), ..Hint::default() });
        }
        said.push(Hint::action("diff:dismiss", "DiffDialog", Some(close)));
        let mut declarations = vec![Declaration::inside(said)];
        if self.sources() > 1 && self.view == View::List {
            declarations.push(Declaration::inside(vec![
                Hint::on("down", ""),
                Hint::action("tabs:previous", "Tabs", None),
                Hint::action("tabs:next", "Tabs", None),
            ]));
        }
        if self.view == View::List {
            declarations.push(super::hints::list_declaration(data.files.len(), true, &[]));
        }
        let guide = super::hints::dialog_row(&declarations, Vec::new(), Some("view"), Some(close), Some(inner));
        out.push(Line::from(vec![Span::raw("  "), Span::styled(guide, dim)]));
        out
    }

    fn list_lines(&self, data: &Data, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let files: Vec<(String, &FileRow)> = data.files.iter().map(|file| (super::header_path(&file.path, &self.cwd), file)).collect();
        let rows = || {
            files
                .iter()
                .map(|(path, file)| {
                    let label = format!("{path} {}", said_counts(file)).trim_end().to_string();
                    Row::Item(option_list::Item { label, ..option_list::Item::default() })
                })
                .collect()
        };
        if let Some(read) = option_list::read_by_number(rows, width, &self.reader) {
            return read;
        }
        let cursor = self.index().min(files.len().saturating_sub(1));
        let shown = files.len();
        let overflow = shown > VISIBLE;
        let span = if overflow { VISIBLE - 2 } else { VISIBLE };
        let frame = self.scroll.frame(Lines::rows(shown, span, usize::from(overflow)), (0..shown).collect(), cursor, overflow.then_some(VISIBLE), overflow);
        let dim = theme.dim_style();
        let accent = Style::default().fg(theme.suggestion);
        let hidden = crate::terminal_io::screen_reader::spoken(crate::terminal_io::screen_reader::HIDDEN);
        let mut out = Vec::new();
        if frame.above > 0 {
            out.push(Line::from(vec![Span::raw("  "), Span::styled(format!("\u{2191} {} more", frame.above), dim)]));
        }
        for (at, (path, file)) in files.iter().enumerate().take(frame.end).skip(frame.start) {
            let focused = at == cursor;
            let stats = file_counts(file, focused, theme);
            let used: usize = stats.iter().map(|span| span.content.width()).sum();
            let room = width.saturating_sub(2 + used + 1).max(1);
            let shown_path = truncate_start(path, room);
            let pad = room.saturating_sub(shown_path.width());
            let mut spans = vec![
                if focused { Span::styled("\u{276f} ", accent.patch(hidden)) } else { Span::styled("  ", hidden) },
                Span::styled(shown_path, if focused { accent } else { Style::default() }),
                Span::raw(" ".repeat(pad + 1)),
            ];
            spans.extend(stats);
            out.push(Line::from(spans));
        }
        out.extend((0..frame.spare).map(|_| Line::default()));
        if frame.below > 0 {
            out.push(Line::from(vec![Span::raw("  "), Span::styled(format!("\u{2193} {} more", frame.below), dim)]));
        }
        out
    }

    fn detail_lines(&self, file: &FileRow, hunks: &[git::Hunk], width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let dim = theme.dim_style();
        let shown = super::header_path(&file.path, &self.cwd);
        let note = if file.is_untracked {
            Some("New file not yet staged.")
        } else if file.is_binary {
            Some("Binary file - cannot display diff")
        } else if file.is_large_file {
            Some("Large file - diff exceeds 1 MB limit")
        } else if hunks.is_empty() {
            Some("No diff content")
        } else {
            None
        };
        let truncated = note.is_none() && file.is_truncated;
        let mut head = vec![Span::raw("  "), Span::styled(shown.clone(), Style::default().add_modifier(Modifier::BOLD))];
        if file.is_untracked {
            head.push(Span::styled(" (untracked)", dim));
        }
        if truncated {
            head.push(Span::styled(" (truncated)", dim));
        }
        let mut out = vec![Line::from(head), Line::from(vec![Span::raw("  "), Span::styled("\u{2500}".repeat(width), dim)])];
        match note {
            Some(note) => {
                out.push(Line::from(vec![Span::raw("  "), Span::styled(note, dim)]));
                if file.is_untracked {
                    out.push(Line::from(vec![Span::raw("  "), Span::styled(format!("Run `git add :/{shown}` to see line counts."), dim)]));
                }
            }
            None => {
                let absolute = self.cwd.join(&file.path);
                let first = std::fs::File::open(&absolute).ok().and_then(|file| {
                    use std::io::{BufRead, BufReader, Read};
                    BufReader::new(file.take(4096)).lines().next()?.ok()
                });
                let patch: Vec<Value> = hunks.iter().map(|hunk| json!({"oldStart": hunk.old_start, "newStart": hunk.new_start, "lines": hunk.lines})).collect();
                out.extend(super::patch_preview(&patch, width + 2, 2, Some((&absolute.to_string_lossy(), first.as_deref())), theme));
                if truncated {
                    out.push(Line::from(vec![Span::raw("  "), Span::styled("\u{2026} diff truncated (exceeded 400 line limit)", dim.add_modifier(Modifier::ITALIC))]));
                }
            }
        }
        out
    }
}

fn counts(added: u64, removed: u64, bold: bool, theme: &Theme) -> Vec<Span<'static>> {
    let (green, red) = super::focus_view::diff_word_colors(theme);
    let weight = if bold { Modifier::BOLD } else { Modifier::empty() };
    let mut spans = Vec::new();
    if added > 0 {
        spans.push(Span::styled(format!("+{added}"), Style::default().fg(green).add_modifier(weight)));
    }
    if added > 0 && removed > 0 {
        spans.push(Span::raw(" "));
    }
    if removed > 0 {
        spans.push(Span::styled(format!("-{removed}"), Style::default().fg(red).add_modifier(weight)));
    }
    spans
}

fn file_counts(file: &FileRow, focused: bool, theme: &Theme) -> Vec<Span<'static>> {
    let dim = if focused { Style::default() } else { theme.dim_style() };
    if let Some(kind) = kind(file) {
        return vec![Span::styled(kind, dim.add_modifier(Modifier::ITALIC))];
    }
    let mut spans = counts(file.added, file.removed, focused, theme);
    if file.is_truncated {
        spans.push(Span::styled(" (truncated)", dim));
    }
    spans
}

fn kind(file: &FileRow) -> Option<&'static str> {
    if file.is_untracked {
        Some("untracked")
    } else if file.is_binary {
        Some("Binary file")
    } else if file.is_large_file {
        Some("Large file modified")
    } else {
        None
    }
}

fn said_counts(file: &FileRow) -> String {
    if let Some(kind) = kind(file) {
        return kind.to_string();
    }
    let mut parts = Vec::new();
    if file.added > 0 {
        parts.push(format!("+{}", file.added));
    }
    if file.removed > 0 {
        parts.push(format!("-{}", file.removed));
    }
    let mut text = parts.join(" ");
    if file.is_truncated {
        text.push_str(" (truncated)");
    }
    text
}

fn truncate_start(text: &str, room: usize) -> String {
    if text.width() <= room {
        return text.to_string();
    }
    let mut kept: Vec<char> = Vec::new();
    let mut used = 1;
    for ch in text.chars().rev() {
        let cells = ch.to_string().width();
        if used + cells > room {
            break;
        }
        used += cells;
        kept.push(ch);
    }
    kept.reverse();
    format!("\u{2026}{}", kept.into_iter().collect::<String>())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, added: u64, removed: u64) -> FileRow {
        FileRow { path: path.into(), added, removed, ..FileRow::default() }
    }

    fn hunk(lines: &[&str]) -> git::Hunk {
        git::Hunk { old_start: 1, new_start: 1, lines: lines.iter().map(|line| line.to_string()).collect() }
    }

    fn dialog(data: Data, turns: Vec<Turn>) -> Dialog {
        Dialog::with(Arc::new(Mutex::new(data)), turns, PathBuf::from("/work/app"))
    }

    fn working(files: Vec<FileRow>) -> Data {
        let added = files.iter().map(|file| file.added).sum();
        let removed = files.iter().map(|file| file.removed).sum();
        let hunks = files.iter().map(|file| (file.path.clone(), vec![hunk(&["-old", "+new"])])).collect();
        Data { stats: Some((files.len() as u64, added, removed)), files, hunks, loading: false, against: Against::WorkingTree, no_commits: false }
    }

    fn rows(dialog: &Dialog) -> Vec<String> {
        use ratatui::widgets::{Paragraph, Widget, Wrap};
        let paragraph = Paragraph::new(dialog.lines(80, Color::Reset, &Theme::for_name("dark"))).wrap(Wrap { trim: false });
        let area = ratatui::layout::Rect::new(0, 0, 80, paragraph.line_count(80) as u16);
        let mut buffer = ratatui::buffer::Buffer::empty(area);
        paragraph.render(area, &mut buffer);
        (0..area.height).map(|y| (0..80).map(|x| buffer[(x, y)].symbol().to_string()).collect::<String>().trim_end().to_string()).collect()
    }

    fn press(dialog: &mut Dialog, code: KeyCode) -> Outcome {
        dialog.key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    #[test]
    fn a_screen_reader_reads_the_changed_files_by_number_and_opens_the_typed_one() {
        let untracked = FileRow { is_untracked: true, ..file("src/new.rs", 0, 0) };
        let mut dialog = dialog(working(vec![file("src/a.rs", 3, 1), untracked]), Vec::new());
        crate::tui::panel::set_screen_reader(Some(true));
        let list = rows(&dialog);
        press(&mut dialog, KeyCode::Char('2'));
        press(&mut dialog, KeyCode::Enter);
        let detail = rows(&dialog);
        crate::tui::panel::set_screen_reader(None);
        for want in ["  Uncommitted changes (git diff HEAD)", "  2 files changed +3 -1", "  1. src/a.rs +3 -1", "  2. src/new.rs untracked", "  Select with numbers [1-2]. Then Enter to submit:"] {
            assert!(list.iter().any(|row| row == want), "{want:?} in {list:?}");
        }
        assert!(detail.iter().any(|row| row == "  src/new.rs (untracked)"), "{detail:?}");
        assert!(detail.iter().any(|row| row == "  New file not yet staged."), "{detail:?}");
        assert!(detail.iter().any(|row| row == "  Run `git add :/src/new.rs` to see line counts."), "{detail:?}");
        assert!(matches!(press(&mut dialog, KeyCode::Esc), Outcome::Stay));
        assert!(matches!(press(&mut dialog, KeyCode::Esc), Outcome::Close(DISMISSED)));
    }

    #[test]
    fn a_screen_reader_marks_the_selected_source_not_the_last_opened_file() {
        use crate::terminal_io::screen_reader;
        use ratatui::widgets::{Paragraph, Widget, Wrap};
        let said = |dialog: &Dialog| {
            let paragraph = Paragraph::new(dialog.lines(80, Color::Reset, &Theme::for_name("dark"))).wrap(Wrap { trim: false });
            let area = ratatui::layout::Rect::new(0, 0, 80, paragraph.line_count(80) as u16);
            let mut buffer = ratatui::buffer::Buffer::empty(area);
            paragraph.render(area, &mut buffer);
            screen_reader::window_rows(&buffer)
        };
        let turn = Turn { index: 2, preview: "fix it".into(), files: vec![TurnFile { path: "/work/app/z.rs".into(), truncated: false, hunks: vec![hunk(&["+z"])], added: 1, removed: 0 }] };
        let untracked = FileRow { is_untracked: true, ..file("src/new.rs", 0, 0) };
        let mut dialog = dialog(working(vec![file("src/a.rs", 3, 1), untracked]), vec![turn]);
        screen_reader::tag_labels(true);
        crate::tui::panel::set_screen_reader(Some(true));
        let opened = said(&dialog);
        press(&mut dialog, KeyCode::Char('2'));
        press(&mut dialog, KeyCode::Enter);
        press(&mut dialog, KeyCode::Esc);
        let back = said(&dialog);
        press(&mut dialog, KeyCode::Right);
        let turn = said(&dialog);
        crate::tui::panel::set_screen_reader(None);
        screen_reader::tag_labels(false);
        assert!(opened.iter().any(|row| row == "  Current (selected)   T2"), "{opened:?}");
        assert!(opened.iter().any(|row| row == "  2. src/new.rs untracked"), "nothing is opened yet: {opened:?}");
        assert!(back.iter().any(|row| row == "  1. src/a.rs +3 -1"), "{back:?}");
        assert!(back.iter().any(|row| row == "  2. src/new.rs untracked"), "{back:?}");
        assert!(turn.iter().any(|row| row == "   Current  T2 (selected)"), "{turn:?}");
        assert!(turn.iter().any(|row| row == "  1. z.rs +1"), "another tab opened nothing: {turn:?}");
        assert!(!rows(&dialog).iter().any(|row| row.contains("(selected)")), "the labels are spoken, not drawn");
    }

    #[test]
    fn large_turn_diff_keeps_totals_but_bounds_the_preview() {
        let create = json!({"filePath":"notes", "type":"create", "content":"line\n".repeat(2000)});
        let turns = turns_of([Event::Prompt("write"), Event::Result(&create)]);
        let data = turn_data(&turns[0]);
        assert_eq!(data.stats, Some((1, 2001, 0)));
        assert!(data.files[0].is_truncated);
        assert_eq!(data.hunks["notes"][0].lines.len(), git::LINE_LIMIT);
    }

    #[test]
    fn the_turns_are_each_prompts_edits_newest_first() {
        let edit = json!({"filePath": "/work/app/src/a.rs", "structuredPatch": [{"oldStart": 1, "newStart": 1, "lines": ["-a", "+b", "+c"]}]});
        let create = json!({"type": "create", "filePath": "/work/app/notes.md", "content": "one\ntwo", "structuredPatch": []});
        let staged = json!({"filePath": "/work/app/x.rs", "staged": true, "structuredPatch": [{"oldStart": 1, "newStart": 1, "lines": ["+x"]}]});
        let turns = turns_of([
            Event::Prompt("look around"),
            Event::Prompt("fix the bug in the parser before lunch please"),
            Event::Result(&edit),
            Event::Result(&staged),
            Event::Prompt("write notes"),
            Event::Result(&create),
            Event::Result(&edit),
        ]);
        assert_eq!(turns.iter().map(|turn| (turn.index, turn.preview.as_str())).collect::<Vec<_>>(), [(3, "write notes"), (2, "fix the bug in the parser bef\u{2026}")]);
        let notes = &turns[0].files[0];
        assert_eq!((notes.path.as_str(), notes.added, notes.removed), ("/work/app/notes.md", 2, 0));
        assert_eq!(notes.hunks[0].lines, ["+one", "+two"]);
        assert_eq!(turns[1].files.len(), 1, "a staged edit is left out");
        assert_eq!((turns[1].files[0].added, turns[1].files[0].removed), (2, 1));
    }

    #[test]
    fn the_arrows_move_between_the_working_tree_and_each_turn() {
        let turn = Turn {
            index: 2,
            preview: "fix it".into(),
            files: vec![
                TurnFile { path: "/work/app/z.rs".into(), truncated: false, hunks: vec![hunk(&["+z"])], added: 1, removed: 0 },
                TurnFile { path: "/work/app/b.rs".into(), truncated: false, hunks: vec![hunk(&["-b"])], added: 0, removed: 1 },
            ],
        };
        let mut dialog = dialog(Data::empty(), vec![turn]);
        let current = rows(&dialog);
        assert!(current.iter().any(|row| row == "   Current   T2"), "{current:?}");
        assert!(current.iter().any(|row| row == "  No changes yet"), "{current:?}");
        press(&mut dialog, KeyCode::Left);
        let shown = rows(&dialog);
        assert!(shown.iter().any(|row| row == "  Turn 2 \"fix it\""), "{shown:?}");
        assert!(shown.iter().any(|row| row == "  2 files changed +1 -1"), "{shown:?}");
        let b = shown.iter().position(|row| row.starts_with("  \u{276f} b.rs")).expect("b.rs focused first");
        assert!(shown[b].ends_with("-1") && shown[b + 1].starts_with("    z.rs") && shown[b + 1].ends_with("+1"), "{shown:?}");
        press(&mut dialog, KeyCode::Right);
        assert!(rows(&dialog).iter().any(|row| row == "  Uncommitted changes (git diff HEAD)"));
    }
}
