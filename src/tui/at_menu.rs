pub use mikmik_core::tui::at_menu::file_index;

use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use bun_width::StringWidth;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use regex::Regex;
use serde_json::{json, Map, Value};
use tokio::sync::oneshot;

use super::markdown::Theme;
use super::shell_complete::{self, ScanCache};

const MAX_ROWS: usize = file_index::LIMIT;
const THRESHOLD: f64 = 0.6;
const RESOURCE_PENALTY: f64 = 0.15;
const HELPER_TIMEOUT: Duration = Duration::from_millis(5_000);
const WEIGHTS: [f64; 6] = [2.0, 3.0, 1.0, 1.0, 3.0, 2.0];
const RESOURCE_NAME: usize = 30;

const TOKEN: &str = r"\p{L}\p{N}\p{M}_\-./\\()\[\]~:";
static AT_QUERY: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!(r#"(?:^|[\s。、？！])@(?:[{TOKEN}]*|"[^"]*"?)$"#)).unwrap());
static AT_HEAD: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!(r"^@[{TOKEN}]*")).unwrap());
static WORD_HEAD: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!(r"^[{TOKEN}]+")).unwrap());
static AT_TAIL: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!(r"(?:@[{TOKEN}]*|[{TOKEN}]+)$")).unwrap());
static WORD_TAIL: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!(r"[{TOKEN}]+$")).unwrap());
static QUOTED_TAIL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"@"[^"]*"?$"#).unwrap());
static QUOTED_REST: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"^[^"]*"?"#).unwrap());
static SPACES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").unwrap());

fn boundary(c: char) -> bool {
    c.is_whitespace() || matches!(c, '。' | '、' | '？' | '！')
}

#[derive(Clone, Debug, PartialEq)]
struct Row {
    id: String,
    display: String,
    description: Option<String>,
    replacement: Option<(String, bool)>,
    dir: bool,
}

impl Row {
    fn file(path: String) -> Self {
        Row { id: format!("file-{path}"), display: path, description: None, replacement: None, dir: false }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Kind {
    #[default]
    None,
    File,
    Directory,
    Emoji,
}

#[derive(Clone, Debug, PartialEq)]
struct Query {
    text: String,
    at: bool,
}

struct Sources {
    cwd: PathBuf,
    additional: Vec<PathBuf>,
    helper: Option<Helper>,
}

struct Helper {
    command: String,
    cwd: PathBuf,
    project: PathBuf,
    session_id: String,
    base: Map<String, Value>,
}

impl Helper {
    async fn lines(&self, query: &str) -> Vec<String> {
        let mut input = self.base.clone();
        input.insert("query".into(), json!(query));
        let input = Value::Object(input).to_string();
        let exit = crate::hooks::run_settings_command(&self.command, &self.cwd, &self.project, &self.session_id, None, &input, HELPER_TIMEOUT).await;
        if exit.status != Some(0) {
            return Vec::new();
        }
        exit.stdout.split('\n').map(str::trim).filter(|line| !line.is_empty()).map(str::to_string).collect()
    }
}

struct Token {
    text: String,
    start: usize,
    quoted: bool,
}

impl Token {
    fn chars(&self) -> usize {
        self.text.chars().count()
    }

    fn query(&self) -> String {
        if self.quoted {
            let inner = &self.text[2..];
            inner.strip_suffix('"').unwrap_or(inner).to_string()
        } else {
            self.text.strip_prefix('@').unwrap_or(&self.text).to_string()
        }
    }
}

fn char_at_byte(text: &str, byte: usize) -> usize {
    text[..byte].chars().count()
}

fn byte_at_char(text: &str, chars: usize) -> usize {
    text.char_indices().nth(chars).map_or(text.len(), |(at, _)| at)
}

fn token_at(text: &str, cursor: usize, at: bool) -> Option<Token> {
    if text.is_empty() {
        return None;
    }
    let (before, after) = text.split_at(byte_at_char(text, cursor));
    let rest = |pattern: &Regex| pattern.find(after).map_or("", |found| found.as_str());
    if at {
        if let Some(found) = QUOTED_TAIL.find(before) {
            let tail = if found.as_str().len() > 2 && found.as_str().ends_with('"') { "" } else { rest(&QUOTED_REST) };
            return Some(Token { text: format!("{}{tail}", found.as_str()), start: char_at_byte(text, found.start()), quoted: true });
        }
        if let Some(sign) = before.rfind('@') {
            if before[..sign].chars().next_back().is_none_or(boundary) {
                let tail = &before[sign..];
                if AT_HEAD.find(tail).is_some_and(|found| found.end() == tail.len()) {
                    return Some(Token { text: format!("{tail}{}", rest(&*WORD_HEAD)), start: char_at_byte(text, sign), quoted: false });
                }
            }
        }
    }
    let found = if at { &*AT_TAIL } else { &*WORD_TAIL }.find(before)?;
    Some(Token { text: format!("{}{}", found.as_str(), rest(&*WORD_HEAD)), start: char_at_byte(text, found.start()), quoted: false })
}

fn written(display: &str, at: bool, quoted: bool, complete: bool) -> String {
    let end = if complete { " " } else { "" };
    // Plain mentions lose their trailing non-word characters. Keep partial
    // completions parseable too, so a second Tab replaces the entire path.
    let plain_end = display.as_bytes().last().is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_');
    if quoted || (!plain_end && (complete || !display.ends_with('/'))) || !WORD_HEAD.find(display).is_some_and(|m| m.end() == display.len()) {
        format!("@\"{display}\"{end}")
    } else if at {
        format!("@{display}{end}")
    } else {
        display.to_string()
    }
}

fn shared_prefix(rows: &[Row]) -> String {
    let Some(first) = rows.first() else { return String::new() };
    let mut prefix: Vec<char> = first.display.chars().collect();
    for row in &rows[1..] {
        let shared = prefix.iter().zip(row.display.chars()).take_while(|(a, b)| **a == *b).count();
        prefix.truncate(shared);
        if prefix.is_empty() {
            break;
        }
    }
    prefix.into_iter().collect()
}

fn first_set<'a>(values: &[Option<&'a str>]) -> &'a str {
    values.iter().flatten().copied().find(|value| !value.is_empty()).unwrap_or("")
}

struct Candidate {
    row: Row,
    resource: bool,
    fields: [Option<String>; 6],
}

fn agents(cwd: &Path, query: &str) -> Vec<Candidate> {
    let lower = query.to_lowercase();
    crate::agents::discover(cwd)
        .into_iter()
        .map(|agent| {
            let display = format!("{} (agent)", agent.agent_type);
            let description = crate::mcp::template_completion::truncate_description(&agent.when_to_use);
            Candidate {
                row: Row { id: format!("agent-{}", agent.agent_type), display: display.clone(), description: Some(description.clone()), replacement: None, dir: false },
                resource: false,
                fields: [Some(display), None, None, Some(description), Some(agent.agent_type), None],
            }
        })
        .filter(|candidate| {
            query.is_empty()
                || candidate.fields[4].as_deref().is_some_and(|kind| kind.to_lowercase().contains(&lower))
                || candidate.row.display.to_lowercase().contains(&lower)
        })
        .collect()
}

fn resources() -> Vec<Candidate> {
    crate::mcp::resources::all_cached()
        .into_iter()
        .filter(|resource| !crate::mcp::resources::is_app_ui(resource))
        .map(|resource| {
            let text = |key: &str| resource.get(key).and_then(Value::as_str);
            let server = text("server").unwrap_or("").to_string();
            let uri = text("uri").unwrap_or("").to_string();
            let display = format!("{server}:{uri}");
            let description = crate::mcp::template_completion::truncate_description(first_set(&[text("description"), text("name"), Some(uri.as_str())]));
            let name = first_set(&[text("name"), Some(uri.as_str())]).to_string();
            Candidate {
                row: Row { id: format!("mcp-resource-{server}__{uri}"), display: display.clone(), description: Some(description.clone()), replacement: None, dir: false },
                resource: true,
                fields: [Some(display), Some(name), Some(server), Some(description), None, None],
            }
        })
        .collect()
}

fn templates() -> Vec<Candidate> {
    use crate::mcp::template_completion::{at_replacement, display_prefix, truncate_description};
    crate::mcp::discovery_cache::templates()
        .into_iter()
        .filter_map(|template| {
            let text = |key: &str| template.get(key).and_then(Value::as_str);
            let uri_template = text("uriTemplate").unwrap_or("").to_string();
            let mut probe = Map::new();
            probe.insert("uri".into(), json!(uri_template));
            if let Some(mime) = template.get("mimeType") {
                probe.insert("mimeType".into(), mime.clone());
            }
            if crate::mcp::resources::is_app_ui(&Value::Object(probe)) {
                return None;
            }
            let server = text("server").unwrap_or("").to_string();
            let display = format!("{server}:{}", display_prefix(&uri_template));
            let description = truncate_description(first_set(&[text("description"), text("name"), Some(uri_template.as_str())]));
            let name = first_set(&[text("name"), Some(uri_template.as_str())]).to_string();
            Some(Candidate {
                row: Row {
                    id: format!("mcp-template::{server}__{uri_template}"),
                    display: display.clone(),
                    description: Some(description.clone()),
                    replacement: Some((at_replacement(&display, true), true)),
                    dir: false,
                },
                resource: false,
                fields: [Some(display), Some(name), Some(server), Some(description), None, Some(uri_template)],
            })
        })
        .collect()
}

fn fuse(candidates: Vec<Candidate>, query: &str) -> Vec<(Candidate, f64)> {
    let total: f64 = WEIGHTS.iter().sum();
    let mut scored: Vec<(usize, f64)> = Vec::new();
    for (position, candidate) in candidates.iter().enumerate() {
        let mut score = 1.0_f64;
        let mut matched = false;
        for (field, weight) in candidate.fields.iter().zip(WEIGHTS) {
            let Some(value) = field.as_deref().filter(|value| !value.trim().is_empty()) else { continue };
            let Some(field_score) = crate::slashmenu::fuse_score(value, query, THRESHOLD) else { continue };
            matched = true;
            let base = if field_score == 0.0 { f64::EPSILON } else { field_score };
            score *= base.powf(weight / total * crate::slashmenu::norm(value));
        }
        if matched {
            scored.push((position, score));
        }
    }
    scored.sort_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(&b.0)));
    scored.truncate(MAX_ROWS);
    let mut slots: Vec<Option<Candidate>> = candidates.into_iter().map(Some).collect();
    scored.into_iter().filter_map(|(position, score)| slots[position].take().map(|candidate| (candidate, score))).collect()
}

fn query_rows(query: &Query, files: Option<Vec<String>>, sources: &Sources) -> Vec<Row> {
    if query.text.is_empty() && !query.at {
        return Vec::new();
    }
    let files = match files {
        Some(lines) => file_index::ranked(lines),
        None => file_index::suggestions(&query.text, query.at, &sources.cwd, &sources.additional),
    };
    let mut others = resources();
    others.extend(templates());
    let agents = agents(&sources.cwd, &query.text);
    if query.text.is_empty() {
        let mut rows: Vec<Row> = files.into_iter().map(|(path, _)| Row::file(path)).collect();
        rows.extend(others.into_iter().chain(agents).map(|candidate| candidate.row));
        rows.truncate(MAX_ROWS);
        return rows;
    }
    others.extend(agents);
    let mut scored: Vec<(Row, f64)> = files.into_iter().map(|(path, score)| (Row::file(path), score)).collect();
    for (candidate, score) in fuse(others, &query.text) {
        let penalty = if candidate.resource { RESOURCE_PENALTY } else { 0.0 };
        scored.push((candidate.row, score + penalty));
    }
    scored.sort_by(|a, b| a.1.total_cmp(&b.1));
    scored.into_iter().take(MAX_ROWS).map(|(row, _)| row).collect()
}

async fn run_query(query: Query, sources: Sources) -> Vec<Row> {
    if query.at {
        crate::mcp::discovery_cache::refresh_templates();
        if let Some(rows) = crate::mcp::template_completion::complete(&query.text).await {
            return rows
                .into_iter()
                .map(|row| Row {
                    id: row.id,
                    display: row.display_text,
                    description: Some(row.description).filter(|text| !text.is_empty()),
                    replacement: Some((row.replacement, row.partial)),
                    dir: false,
                })
                .collect();
        }
    }
    let files = match &sources.helper {
        Some(helper) if !query.text.is_empty() || query.at => Some(helper.lines(&query.text).await),
        _ => None,
    };
    tokio::task::spawn_blocking(move || query_rows(&query, files, &sources)).await.unwrap_or_default()
}

struct Edit {
    start: usize,
    end: usize,
    text: String,
}

enum Enter {
    Pass,
    Taken(Option<Edit>),
    Submit,
}

#[derive(Default)]
pub(super) struct AtMenu {
    rows: Vec<Row>,
    selected: Option<usize>,
    kind: Kind,
    seen: Option<String>,
    dismissed: Option<String>,
    pending: Option<Query>,
    running: Option<(Query, oneshot::Receiver<Vec<Row>>)>,
    generation: u64,
    paths: ScanCache,
    warmed: bool,
    hovered: Option<String>,
    hits: Vec<Option<usize>>,
    drawn: Option<Rect>,
}

impl AtMenu {
    pub(super) fn is_open(&self) -> bool {
        !self.rows.is_empty()
    }

    /// Closed with no query out: until the text changes, only a new file
    /// index (which signals the frame clock) can open it.
    pub(super) fn at_rest(&self) -> bool {
        self.rows.is_empty() && self.running.is_none()
    }

    fn clear(&mut self) {
        self.rows.clear();
        self.selected = None;
        self.kind = Kind::None;
        self.hovered = None;
        self.hits.clear();
    }

    fn hovered_index(&self) -> Option<usize> {
        let hovered = self.hovered.as_deref()?;
        self.rows.iter().position(|row| row.id == hovered)
    }

    fn row_at(&self, column: u16, row: u16) -> Option<Option<usize>> {
        if !self.is_open() {
            return None;
        }
        let hit = super::menu_row_at(self.drawn, &self.hits, column, row)?;
        Some(hit.filter(|index| *index < self.rows.len()))
    }

    fn start(&mut self, query: Query, sources: Sources) {
        self.pending = Some(query.clone());
        let (send, receive) = oneshot::channel();
        let job = query.clone();
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn(async move {
                    let _ = send.send(run_query(job, sources).await);
                });
            }
            Err(_) => return,
        }
        self.running = Some((query, receive));
    }

    fn reap(&mut self) {
        let Some((query, receive)) = self.running.as_mut() else { return };
        let rows = match receive.try_recv() {
            Ok(rows) => rows,
            Err(oneshot::error::TryRecvError::Empty) => return,
            Err(oneshot::error::TryRecvError::Closed) => {
                self.running = None;
                return;
            }
        };
        let query = query.clone();
        self.running = None;
        if self.pending.as_ref() != Some(&query) {
            return;
        }
        if rows.is_empty() {
            self.clear();
            return;
        }
        let kept = if self.kind == Kind::File { self.selected.and_then(|index| self.rows.get(index)).map(|row| row.id.clone()) } else { None };
        self.selected = kept.and_then(|id| rows.iter().position(|row| row.id == id));
        self.rows = rows;
        self.kind = Kind::File;
    }

    fn refresh(&mut self, line: Option<(&str, usize)>, cwd: &Path, sources: &dyn Fn() -> Sources, emoji: &dyn Fn() -> bool) -> Option<Edit> {
        let Some((text, cursor)) = line else {
            self.clear();
            self.seen = None;
            self.pending = None;
            self.running = None;
            return None;
        };
        let mut edit = None;
        if self.seen.as_deref() != Some(text) && self.dismissed.as_deref() != Some(text) {
            let old = self.seen.replace(text.to_string());
            self.dismissed = None;
            self.pending = None;
            edit = self.rework(text, cursor, old.as_deref(), cwd, sources, emoji);
        }
        let generation = file_index::generation();
        if generation != self.generation {
            self.generation = generation;
            if let Some(query) = self.pending.clone() {
                self.start(query, sources());
            }
        }
        self.reap();
        edit
    }

    fn emoji_rework(&mut self, text: &str, cursor: usize, old: Option<&str>) -> Option<Option<Edit>> {
        let at = byte_at_char(text, cursor);
        if let Some((colon, emoji)) = old.and_then(|old| super::emoji::inline(text, old, at)) {
            self.clear();
            return Some(Some(Edit { start: char_at_byte(text, colon), end: cursor, text: emoji.to_string() }));
        }
        let (_, name) = super::emoji::partial(&text[..at])?;
        let found = super::emoji::suggestions(name);
        if found.is_empty() {
            return None;
        }
        let rows: Vec<Row> = found
            .into_iter()
            .map(|(name, emoji)| Row { id: format!("emoji:{name}"), display: emoji.to_string(), description: Some(format!(":{name}:")), replacement: None, dir: false })
            .collect();
        let kept = self.selected.and_then(|index| self.rows.get(index)).map(|row| row.id.clone());
        self.selected = Some(kept.and_then(|id| rows.iter().position(|row| row.id == id)).unwrap_or(0));
        self.rows = rows;
        self.kind = Kind::Emoji;
        self.running = None;
        Some(None)
    }

    fn rework(&mut self, text: &str, cursor: usize, old: Option<&str>, cwd: &Path, sources: &dyn Fn() -> Sources, emoji: &dyn Fn() -> bool) -> Option<Edit> {
        if text.contains(':') && emoji() {
            if let Some(edit) = self.emoji_rework(text, cursor, old) {
                return edit;
            }
        }
        if self.kind == Kind::Emoji {
            self.clear();
        }
        let kind = self.kind;
        let before = &text[..byte_at_char(text, cursor)];
        if AT_QUERY.is_match(before) {
            if let Some(token) = token_at(text, cursor, true).filter(|token| token.text.starts_with('@')) {
                let query = token.query();
                if shell_complete::starts_path(&query) {
                    let rows = self.folder_rows(&query, cwd);
                    if !rows.is_empty() {
                        let kept = self.selected.and_then(|index| self.rows.get(index)).map(|row| row.id.clone());
                        self.selected = Some(kept.and_then(|id| rows.iter().position(|row| row.id == id)).unwrap_or(0));
                        self.rows = rows;
                        self.kind = Kind::Directory;
                        return None;
                    }
                }
                self.start(Query { text: query, at: true }, sources());
                return None;
            }
        }
        if kind == Kind::File {
            match token_at(text, cursor, true) {
                Some(token) => self.start(Query { text: token.query(), at: false }, sources()),
                None => self.clear(),
            }
            return None;
        }
        if kind == Kind::Directory {
            self.clear();
        }
        None
    }

    fn folder_rows(&mut self, word: &str, cwd: &Path) -> Vec<Row> {
        let lead = word.rfind('/').map_or("", |at| &word[..=at]);
        let strip = if lead.starts_with("./") { 2 } else { 0 };
        shell_complete::path_rows(&mut self.paths, word, cwd)
            .into_iter()
            .map(|row| Row { id: row.id[strip..].to_string(), display: row.display[strip..].to_string(), description: None, replacement: None, dir: row.dir })
            .collect()
    }

    fn step(&mut self, down: bool) {
        self.hovered = None;
        let last = self.rows.len() - 1;
        self.selected = Some(match (down, self.selected) {
            (false, None | Some(0)) => last,
            (false, Some(index)) => index - 1,
            (true, Some(index)) if index < last => index + 1,
            (true, _) => 0,
        });
    }

    fn take_row(&mut self, index: usize, token: &Token) -> Edit {
        let row = &self.rows[index];
        let (text, partial) = match &row.replacement {
            Some((replacement, partial)) => (format!("{replacement}{}", if *partial { "" } else { " " }), *partial),
            None => (written(&row.display, token.text.starts_with('@'), token.quoted, true), false),
        };
        if !partial {
            self.clear();
        }
        Edit { start: token.start, end: token.start + token.chars(), text }
    }

    fn take_path(&self, index: usize, text: &str, cursor: usize) -> Option<Edit> {
        let token = token_at(text, cursor, true).or_else(|| token_at(text, cursor, false))?;
        let row = &self.rows[index];
        Some(Edit {
            start: token.start,
            end: token.start + token.chars(),
            text: if row.dir {
                written(&format!("{}/", row.id), true, token.quoted, false)
            } else {
                written(&row.id, true, token.quoted, true)
            },
        })
    }

    fn take_emoji(&mut self, index: usize, text: &str, cursor: usize) -> Option<Edit> {
        let emoji = self.rows.get(index).map(|row| format!("{} ", row.display));
        self.clear();
        let (colon, _) = super::emoji::partial(&text[..byte_at_char(text, cursor)])?;
        Some(Edit { start: char_at_byte(text, colon), end: cursor, text: emoji? })
    }

    fn tab(&mut self, text: &str, cursor: usize) -> Option<Edit> {
        let index = self.hovered_index().or(self.selected).unwrap_or(0);
        match self.kind {
            Kind::Directory => {
                let edit = self.take_path(index, text, cursor);
                if edit.is_none() || !self.rows[index].dir {
                    self.clear();
                }
                edit
            }
            Kind::File => {
                let Some(token) = token_at(text, cursor, true) else {
                    self.clear();
                    return None;
                };
                let prefix = if self.rows.iter().any(|row| row.replacement.is_some()) { String::new() } else { shared_prefix(&self.rows) };
                let at = token.text.starts_with('@');
                let typed = if token.quoted {
                    let inner = &token.text[2..];
                    inner.strip_suffix('"').unwrap_or(inner).encode_utf16().count()
                } else if at {
                    token.text.encode_utf16().count() - 1
                } else {
                    token.text.encode_utf16().count()
                };
                if prefix.encode_utf16().count() > typed {
                    let text = written(&prefix, at, token.quoted, false);
                    return Some(Edit { start: token.start, end: token.start + token.chars(), text });
                }
                (index < self.rows.len()).then(|| self.take_row(index, &token))
            }
            Kind::Emoji => self.take_emoji(index, text, cursor),
            Kind::None => None,
        }
    }

    fn enter(&mut self, text: &str, cursor: usize) -> Enter {
        if self.rows.is_empty() {
            return Enter::Pass;
        }
        let Some(index) = self.hovered_index().or(self.selected) else {
            if self.kind == Kind::File {
                self.clear();
                return Enter::Submit;
            }
            return Enter::Taken(None);
        };
        match self.kind {
            Kind::None => Enter::Pass,
            _ => Enter::Taken(self.take_at(index, text, cursor)),
        }
    }

    fn take_at(&mut self, index: usize, text: &str, cursor: usize) -> Option<Edit> {
        match self.kind {
            Kind::File => token_at(text, cursor, true).map(|token| self.take_row(index, &token)),
            Kind::Directory => {
                let edit = self.take_path(index, text, cursor);
                self.clear();
                edit
            }
            Kind::Emoji => self.take_emoji(index, text, cursor),
            Kind::None => None,
        }
    }

    fn lines(&mut self, columns: usize, height: usize, counted: bool, theme: &Theme) -> Option<Vec<Line<'static>>> {
        self.hits.clear();
        if self.rows.is_empty() {
            return None;
        }
        if self.kind == Kind::Emoji {
            let rows: Vec<(&str, &str)> = self.rows.iter().map(|row| (row.display.as_str(), row.description.as_deref().unwrap_or(""))).collect();
            return Some(super::emoji::lines(&rows, self.selected.unwrap_or(0), columns, height, counted, theme));
        }
        let m = super::menu_rows(height);
        let overflow = counted && m >= 3 && self.rows.len() > m;
        let shown = if overflow { m - 1 } else { m };
        let index = self.selected.unwrap_or(0).min(self.rows.len() - 1);
        let from = index.saturating_sub(shown);
        let to = (index + shown + 1).min(self.rows.len());
        let (start, end) = shell_complete::window(index - from, to - from, shown);
        let lane = self.rows.iter().map(|row| row.display.width()).max().unwrap_or(0) + 5;
        let described = described_name_width(&self.rows);
        let reader = crate::terminal_setup::screen_reader();
        let highlighted = self.hovered_index().or(self.selected);
        let mut lines: Vec<Line<'static>> = self.rows[from + start..from + end]
            .iter()
            .enumerate()
            .map(|(offset, row)| {
                let selected = highlighted == Some(from + start + offset);
                if self.kind == Kind::Directory {
                    shell_complete::row_line(&row.display, selected, lane, columns, theme)
                } else {
                    row_line(row, selected, described, columns, reader, theme)
                }
            })
            .collect();
        self.hits.extend((from + start..from + end).map(Some));
        if overflow {
            lines.push(super::option_list::menu_more_line(from + start, self.rows.len() - from - end, Style::default().fg(theme.dim)));
        }
        lines.resize(m, Line::raw(""));
        self.hits.resize(lines.len(), None);
        Some(lines)
    }
}

fn keep_tail(text: &str, max: isize) -> String {
    if text.width() as isize <= max {
        return text.to_string();
    }
    if max <= 1 {
        return "…".to_string();
    }
    let graphemes: Vec<&str> = bun_width::graphemes::graphemes(text).collect();
    let mut start = graphemes.len();
    let mut used = 0;
    for grapheme in graphemes.iter().rev() {
        let cost = bun_width::width(grapheme);
        if (used + cost) as isize > max - 1 {
            break;
        }
        used += cost;
        start -= 1;
    }
    format!("…{}", graphemes[start..].concat())
}

fn iconed(id: &str) -> bool {
    id.starts_with("file-") || id.starts_with("mcp-resource-") || id.starts_with("mcp-template") || id.starts_with("agent-")
}

fn row_description(row: &Row) -> Option<&str> {
    row.description.as_deref().filter(|description| !description.is_empty())
}

fn described_name_width(rows: &[Row]) -> usize {
    rows.iter()
        .filter(|row| row_description(row).is_some() && iconed(&row.id))
        .map(|row| {
            let width = row.display.width();
            if row.id.starts_with("mcp-resource-") { width.min(RESOURCE_NAME) } else { width }
        })
        .max()
        .unwrap_or(0)
}

fn row_line(row: &Row, selected: bool, described: usize, columns: usize, reader: bool, theme: &Theme) -> Line<'static> {
    let id = row.id.as_str();
    let icon = if id.starts_with("mcp-resource-") || id.starts_with("mcp-template") {
        "\u{25C7}"
    } else if id.starts_with("agent-") {
        "*"
    } else {
        "+"
    };
    let pointer = if reader {
        ""
    } else if selected {
        "❯ "
    } else {
        "  "
    };
    let gutter = pointer.width() as isize;
    let about = row_description(row);
    let lead = if about.is_some() { 3 } else { 0 };
    let f = columns as isize;
    let value = id.starts_with("mcp-template-value::");
    let text = if id.starts_with("file-") || id.starts_with("mcp-template::") || value {
        let reserved = about.map_or(0, |about| about.width().min(20)) as isize;
        let room = f - gutter - 2 - 4 - lead - reserved;
        if value {
            keep_tail(&row.display, room)
        } else {
            super::truncate_path(&row.display, room.max(0) as usize)
        }
    } else if id.starts_with("mcp-resource-") {
        super::truncate_width(&row.display, RESOURCE_NAME)
    } else {
        row.display.clone()
    };
    let line = match about {
        Some(about) => {
            let drawn = text.width();
            let name = if reader { drawn } else { drawn.max(described.min((columns as f64 * 0.4).floor() as usize)) };
            let gap = if reader { " \u{2013} ".to_string() } else { " ".repeat(name - drawn + lead as usize) };
            let room = (f - gutter - 2 - name as isize - lead - 4).max(0) as usize;
            let about = super::truncate_width(&SPACES.replace_all(about, " "), room);
            format!("{pointer}{icon} {text}{gap}{about}")
        }
        None => format!("{pointer}{icon} {text}"),
    };
    let line = super::truncate_width(&line, (f - 4).max(0) as usize);
    let style = if selected { Style::default().fg(theme.suggestion) } else { Style::default().fg(theme.dim) };
    if reader { Line::styled(line, style) } else { Line::from(vec![Span::raw("  "), Span::styled(line, style)]) }
}

fn helper_command(trusted: bool) -> Option<String> {
    let hooks = crate::config::setting_by_source("disableAllHooks");
    let managed_off = hooks.iter().any(|(name, value)| name == "policySettings" && *value == Value::Bool(true));
    if managed_off || !trusted {
        return None;
    }
    let hooks_off = hooks.last().is_some_and(|(_, value)| *value == Value::Bool(true));
    let managed_only = crate::config::safe_mode()
        || crate::config::setting_by_source("allowManagedHooksOnly").iter().any(|(name, value)| name == "policySettings" && *value == Value::Bool(true))
        || hooks_off;
    let mut merged: Option<Map<String, Value>> = None;
    for (source, value) in crate::config::setting_by_source("fileSuggestion") {
        if managed_only && source != "policySettings" {
            continue;
        }
        if let Value::Object(fields) = value {
            merged.get_or_insert_with(Map::new).extend(fields);
        }
    }
    let merged = merged?;
    (merged.get("type").and_then(Value::as_str) == Some("command")).then(|| merged.get("command").and_then(Value::as_str).map(str::to_string))?
}

impl super::App {
    fn at_helper(&self) -> Option<Helper> {
        let command = helper_command(self.rt.hooks.workspace_trusted())?;
        let session_id = self.rt.current_conversation_id().unwrap_or_default();
        let cwd = self.rt.cwd();
        let (transcript, prompt_id) = self
            .rt
            .session
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().map(|session| (session.path.to_string_lossy().into_owned(), session.record.prompt_id.clone())))
            .unwrap_or_else(|| (crate::config::project_dir(&self.cwd).join(format!("{session_id}.jsonl")).to_string_lossy().into_owned(), None));
        let mut base = Map::new();
        base.insert("session_id".into(), json!(session_id));
        base.insert("transcript_path".into(), json!(transcript));
        base.insert("cwd".into(), json!(cwd.to_string_lossy()));
        if let Some(dir) = crate::scratchpad::field_for(&session_id) {
            base.insert("scratchpad_dir".into(), json!(dir));
        }
        if let Some(prompt_id) = prompt_id {
            base.insert("prompt_id".into(), json!(prompt_id));
        }
        if let Some(agent) = crate::main_agent::current() {
            base.insert("agent_type".into(), json!(agent.agent_type));
        }
        Some(Helper { command, cwd, project: self.cwd.clone(), session_id, base })
    }

    fn at_refresh(&mut self) {
        let cwd = self.rt.cwd();
        let additional = self.rt.additional_dirs.clone();
        if !self.at_menu.warmed {
            self.at_menu.warmed = true;
            file_index::prewarm(&cwd, &additional);
        }
        let open = self.history_search.is_none() && !self.shell.is_bash() && !self.slash_menu_active();
        let mut menu = std::mem::take(&mut self.at_menu);
        let line = open.then_some((self.input.text.as_str(), self.input.cursor));
        let sources = || Sources { cwd: cwd.clone(), additional: additional.clone(), helper: self.at_helper() };
        let emoji = || super::emoji::enabled(&self.cwd);
        let edit = menu.refresh(line, &cwd, &sources, &emoji);
        self.at_menu = menu;
        self.apply_at_edit(edit);
    }

    pub(super) fn at_menu_lines(&mut self, area: Rect) -> Option<Vec<Line<'static>>> {
        self.at_refresh();
        let counted = super::option_list::menu_counts_hidden(self.fullscreen);
        self.at_menu.lines(area.width as usize, area.height as usize, counted, &self.theme)
    }

    pub(super) fn at_menu_drawn(&mut self, rect: Option<Rect>) {
        self.at_menu.drawn = rect;
    }

    pub(super) fn at_menu_clickable(&self, column: u16, row: u16) -> bool {
        self.at_menu.row_at(column, row).flatten().is_some()
    }

    pub(super) fn at_menu_hover(&mut self, column: u16, row: u16) -> bool {
        let Some(hit) = self.at_menu.row_at(column, row) else {
            self.at_menu.hovered = None;
            return false;
        };
        self.at_menu.hovered = hit.map(|index| self.at_menu.rows[index].id.clone());
        true
    }

    pub(super) fn at_menu_click(&mut self, column: u16, row: u16) -> bool {
        let Some(Some(index)) = self.at_menu.row_at(column, row) else { return false };
        let edit = self.at_menu.take_at(index, &self.input.text, self.input.cursor);
        self.apply_at_edit(edit);
        true
    }

    fn apply_at_edit(&mut self, edit: Option<Edit>) {
        if let Some(edit) = edit {
            self.input.replace(edit.start, edit.end, &edit.text);
        }
    }

    pub(super) fn at_menu_action(&mut self, action: &str) -> bool {
        if !self.at_menu.is_open() {
            return false;
        }
        match action {
            "autocomplete:accept" => {
                let edit = self.at_menu.tab(&self.input.text, self.input.cursor);
                self.apply_at_edit(edit);
            }
            "autocomplete:dismiss" => {
                self.at_menu.clear();
                self.at_menu.dismissed = Some(self.input.text.clone());
                self.esc_clear.disarm();
            }
            "autocomplete:previous" => self.at_menu.step(false),
            "autocomplete:next" => self.at_menu.step(true),
            _ => return false,
        }
        true
    }

    pub(super) fn at_menu_key(&mut self, key: KeyEvent) -> bool {
        if !self.at_menu.is_open() {
            return false;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let meta = key.modifiers.intersects(KeyModifiers::ALT | KeyModifiers::META);
        match key.code {
            KeyCode::Char('n') if ctrl => self.at_menu.step(true),
            KeyCode::Char('p') if ctrl => self.at_menu.step(false),
            KeyCode::Enter if !shift && !meta => match self.at_menu.enter(&self.input.text, self.input.cursor) {
                Enter::Pass => return false,
                Enter::Taken(edit) => self.apply_at_edit(edit),
                Enter::Submit => return false,
            },
            _ => return false,
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_found_around_the_cursor() {
        let token = token_at("see @src/ma", 11, true).unwrap();
        assert_eq!((token.text.as_str(), token.start, token.query().as_str()), ("@src/ma", 4, "src/ma"));
        let token = token_at("see @src/ma.rs now", 9, true).unwrap();
        assert_eq!(token.text, "@src/ma.rs");
        let token = token_at("@\"my fi", 7, true).unwrap();
        assert!(token.quoted);
        assert_eq!(token.query(), "my fi");
        assert!(token_at("@src/a.rs ", 10, true).is_none());
    }

    #[test]
    fn the_line_suffix_closes_the_token() {
        assert!(!AT_QUERY.is_match("@src/a.rs#"));
        assert!(token_at("@src/a.rs#", 10, true).is_none());
        assert!(AT_QUERY.is_match("look at @src/a"));
        assert!(!AT_QUERY.is_match("mail@host"));
    }

    #[test]
    fn taken_rows_write_their_text() {
        assert_eq!(written("src/a.rs", true, false, true), "@src/a.rs ");
        assert_eq!(written("my file.md", true, false, true), "@\"my file.md\" ");
        assert_eq!(written("src/", true, false, false), "@src/");
    }

    #[test]
    fn selected_file_round_trips_through_attachment_extraction() {
        for path in ["src/数据", "src/name+", "src/x⭐", "my file.md", "a\tb", "src/é.rs"] {
            let mut menu = AtMenu { kind: Kind::File, rows: vec![Row::file(path.into())], ..AtMenu::default() };
            let prefix = menu.tab("@", 1).unwrap().text;
            assert_eq!(crate::file_mentions::extract(&prefix), [path]);
            let edit = menu.take_at(0, &format!("{prefix} next"), prefix.chars().count()).unwrap();
            assert_eq!((edit.start, edit.end), (0, prefix.chars().count()));
            assert_eq!(crate::file_mentions::extract(&edit.text), [path]);
            let row = Row { id: path.into(), ..Row::file(path.into()) };
            let menu = AtMenu { kind: Kind::Directory, rows: vec![row], ..AtMenu::default() };
            assert_eq!(crate::file_mentions::extract(&menu.take_path(0, "@", 1).unwrap().text), [path]);
        }
    }

    #[test]
    fn the_shared_prefix_stops_at_the_first_difference() {
        let rows = vec![Row::file("src/main.rs".into()), Row::file("src/mod.rs".into())];
        assert_eq!(shared_prefix(&rows), "src/m");
    }

    #[test]
    fn reader_file_suggestions_start_at_the_left_margin() {
        let row = Row::file("fixture.txt".into());
        let theme = Theme::for_name("dark");
        assert_eq!(row_line(&row, true, 0, 80, true, &theme).to_string(), "+ fixture.txt");
    }

    #[test]
    fn arrows_wrap_from_nothing_picked() {
        let mut menu = AtMenu { rows: vec![Row::file("a".into()), Row::file("b".into()), Row::file("c".into())], kind: Kind::File, ..AtMenu::default() };
        menu.step(false);
        assert_eq!(menu.selected, Some(2));
        menu.selected = None;
        menu.step(true);
        assert_eq!(menu.selected, Some(0));
    }

    #[test]
    fn enter_with_nothing_picked_sends_the_prompt() {
        let mut menu = AtMenu { rows: vec![Row::file("a.rs".into())], kind: Kind::File, ..AtMenu::default() };
        assert!(matches!(menu.enter("@a", 2), Enter::Submit));
        assert!(!menu.is_open());
    }

    fn no_sources() -> Sources {
        unreachable!("emoji rows ask no file query")
    }

    fn emoji_refresh(menu: &mut AtMenu, text: &str, cursor: usize, on: bool) -> Option<Edit> {
        menu.refresh(Some((text, cursor)), Path::new("/nonexistent"), &no_sources, &|| on)
    }

    #[test]
    fn a_colon_name_lists_emoji_and_tab_writes_the_picked_one() {
        let mut menu = AtMenu::default();
        assert!(emoji_refresh(&mut menu, "hi :sm", 6, true).is_none());
        assert_eq!(menu.kind, Kind::Emoji);
        assert_eq!(menu.selected, Some(0));
        assert_eq!(menu.rows[0].id, "emoji:smile");
        menu.step(true);
        assert!(emoji_refresh(&mut menu, "hi :smi", 7, true).is_none());
        assert_eq!(menu.rows[menu.selected.unwrap()].id, "emoji:smirk");
        let edit = menu.tab("hi :smi there", 7).unwrap();
        assert_eq!((edit.start, edit.end, edit.text.as_str()), (3, 7, "\u{1F60F} "));
        assert!(!menu.is_open());
    }

    #[test]
    fn enter_takes_the_first_emoji_without_arrows() {
        let mut menu = AtMenu::default();
        emoji_refresh(&mut menu, ":tada", 5, true);
        let Enter::Taken(Some(edit)) = menu.enter(":tada", 5) else { panic!("enter did not take the row") };
        assert_eq!((edit.start, edit.end, edit.text.as_str()), (0, 5, "\u{1F389} "));
    }

    #[test]
    fn the_closing_colon_replaces_a_known_name_inline() {
        let mut menu = AtMenu::default();
        emoji_refresh(&mut menu, "ok :+1", 6, true);
        assert!(menu.is_open());
        let edit = emoji_refresh(&mut menu, "ok :+1:", 7, true).unwrap();
        assert_eq!((edit.start, edit.end, edit.text.as_str()), (3, 7, "\u{1F44D}"));
        assert!(!menu.is_open());
    }

    #[test]
    fn the_setting_and_the_trigger_rules_keep_the_rows_away() {
        let mut menu = AtMenu::default();
        assert!(emoji_refresh(&mut menu, ":sm", 3, false).is_none());
        assert!(!menu.is_open());
        for (text, cursor) in [(":s", 2), ("a:sm", 4), (":zzzzzz", 7), (":sm x", 5)] {
            emoji_refresh(&mut menu, text, cursor, true);
            assert!(!menu.is_open(), "{text}");
        }
        emoji_refresh(&mut menu, ":sm", 3, true);
        assert!(menu.is_open());
        emoji_refresh(&mut menu, ":sm ", 4, true);
        assert!(!menu.is_open());
    }

    #[test]
    fn a_long_file_list_counts_its_hidden_rows_unless_uncounted() {
        let theme = Theme::for_name("dark");
        let text = |line: &Line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>();
        let mut menu = AtMenu { kind: Kind::File, rows: (0..20).map(|n| Row::file(format!("src/file{n:02}.rs"))).collect(), ..AtMenu::default() };
        menu.selected = Some(2);
        let lines = menu.lines(80, 24, true, &theme).unwrap();
        assert_eq!(lines.len(), 12);
        assert!(text(&lines[0]).contains("src/file00.rs"), "{:?}", text(&lines[0]));
        assert!(text(&lines[10]).contains("src/file10.rs"));
        assert_eq!(text(&lines[11]), "    \u{2193} 9 more");
        assert_eq!(lines[11].spans[2].style.fg, Some(theme.dim));
        menu.selected = Some(15);
        let lines = menu.lines(80, 24, true, &theme).unwrap();
        assert!(text(&lines[10]).contains("src/file19.rs"));
        assert_eq!(text(&lines[11]), "    \u{2191} 9 more");
        let lines = menu.lines(80, 24, false, &theme).unwrap();
        assert_eq!(lines.len(), 12);
        assert!(lines.iter().all(|line| text(line).contains("src/file")), "{:?}", lines.iter().map(text).collect::<Vec<_>>());
    }

    fn line_text(line: &Line) -> String {
        line.spans.iter().map(|span| span.content.as_ref()).collect()
    }

    #[test]
    fn described_rows_share_the_reference_name_column() {
        let theme = Theme::for_name("dark");
        let agent = |name: &str| Row {
            id: format!("agent-{name}"),
            display: format!("{name} (agent)"),
            description: Some("Catch-all for any task that needs several steps".into()),
            replacement: None,
            dir: false,
        };
        let mut menu = AtMenu { kind: Kind::File, rows: vec![Row::file("README.md".into()), agent("general-purpose"), agent("claude-code-guide")], ..AtMenu::default() };
        let lines = menu.lines(60, 24, true, &theme).unwrap();
        let rows: Vec<String> = lines.iter().map(line_text).collect();
        assert_eq!(rows[0], "    + README.md");
        assert_eq!(rows[1], "    * general-purpose (agent)    Catch-all for any task t\u{2026}");
        assert_eq!(rows[2], "    * claude-code-guide (agent)   Catch-all for any task \u{2026}");
        assert_eq!(rows[1].find("Catch"), Some(33));
        assert_eq!(rows[2].find("Catch"), Some(34));
    }

    #[test]
    fn the_pointer_hovers_and_takes_the_drawn_rows() {
        let theme = Theme::for_name("dark");
        let mut menu = AtMenu { kind: Kind::File, rows: ["a.rs", "b.rs", "c.rs"].map(|name| Row::file(name.into())).to_vec(), ..AtMenu::default() };
        menu.drawn = Some(Rect { x: 0, y: 10, width: 60, height: 3 });
        menu.lines(60, 24, true, &theme).unwrap();
        assert_eq!(menu.row_at(5, 11), Some(Some(1)));
        assert_eq!(menu.row_at(5, 13), None, "below the drawn rows");
        menu.hovered = Some("file-b.rs".into());
        let lines = menu.lines(60, 24, true, &theme).unwrap();
        assert_eq!(line_text(&lines[1]), "  \u{276f} + b.rs");
        assert_eq!(lines[1].spans[1].style.fg, Some(theme.suggestion));
        let Enter::Taken(Some(edit)) = menu.enter("@", 1) else { panic!("enter did not take the hovered row") };
        assert_eq!((edit.start, edit.end, edit.text.as_str()), (0, 1, "@b.rs "));
        let mut menu = AtMenu { kind: Kind::File, rows: ["a.rs", "b.rs", "c.rs"].map(|name| Row::file(name.into())).to_vec(), hovered: Some("file-c.rs".into()), ..AtMenu::default() };
        menu.step(true);
        assert_eq!((menu.hovered.as_deref(), menu.selected), (None, Some(0)));
        let edit = menu.take_at(1, "see @b", 6).unwrap();
        assert_eq!((edit.start, edit.end, edit.text.as_str()), (4, 6, "@b.rs "));
    }
}
