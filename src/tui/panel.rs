use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::dialog_guide::{self, Escape};
use super::markdown::Theme;
use crate::api::Usage;
use crate::keybindings;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Status,
    Config,
    Usage,
    Stats,
}

impl Tab {
    pub fn label(self) -> &'static str {
        match self {
            Tab::Status => "Status",
            Tab::Config => "Config",
            Tab::Usage => "Usage",
            Tab::Stats => "Stats",
        }
    }

    fn index(self) -> usize {
        match self {
            Tab::Status => 0,
            Tab::Config => 1,
            Tab::Usage => 2,
            Tab::Stats => 3,
        }
    }

    fn from_index(index: usize) -> Tab {
        match index {
            1 => Tab::Config,
            2 => Tab::Usage,
            3 => Tab::Stats,
            _ => Tab::Status,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Tabs,
    Search,
    List,
}

pub struct PanelState {
    pub tab: Tab,
    pub focus: Focus,
    pub command: Option<String>,
    pub sel: usize,
    pub filter: String,
    pub filter_cursor: usize,
    pub dialog: Option<DialogState>,
    pub results: Vec<ResultLine>,
    pub changes: Vec<Change>,
    pub model_line: Option<ResultLine>,
    pub notes: Vec<(String, ResultLine)>,
    pub messaging: bool,
    pub thinking_warning: bool,
    pub thinking_initial: Option<bool>,
    pub standalone: bool,
    pub from_key: bool,
    pub scroll: usize,
    pub(in crate::tui) list_scroll: super::option_list::Scroll,
    pub stats: std::sync::OnceLock<super::stats_tab::StatsView>,
    pub limits: super::usage_tab::PlanLimits,
    pub opened_for_cost: bool,
}

impl PanelState {
    fn new(tab: Tab, focus: Focus) -> PanelState {
        PanelState {
            tab,
            focus,
            command: None,
            sel: 0,
            filter: String::new(),
            filter_cursor: 0,
            dialog: None,
            results: Vec::new(),
            changes: Vec::new(),
            model_line: None,
            notes: Vec::new(),
            messaging: false,
            thinking_warning: false,
            thinking_initial: None,
            standalone: false,
            from_key: false,
            scroll: 0,
            list_scroll: super::option_list::Scroll::default(),
            stats: std::sync::OnceLock::new(),
            limits: super::usage_tab::PlanLimits::default(),
            opened_for_cost: false,
        }
    }

    pub fn dialog(id: impl Into<RowId>, spec: DialogSpec) -> PanelState {
        let sel = if spec.current() >= spec.len() {
            0
        } else {
            spec.current()
        };
        let mut state = PanelState::new(Tab::Config, Focus::List);
        state.standalone = true;
        let searching = spec.searchable() && !screen_reader_mode();
        state.dialog = Some(DialogState {
            id: id.into(),
            spec,
            sel,
            input: String::new(),
            input_cursor: 0,
            effort_changed: false,
            input_kill: String::new(),
            searching,
            window: Default::default(),
            more_models: false,
            reader: Default::default(),
        });
        state
    }

    pub fn status(command: String) -> PanelState {
        let mut state = PanelState::new(Tab::Status, Focus::Tabs);
        state.command = Some(command);
        state
    }

    pub fn usage(command: Option<String>) -> PanelState {
        let mut state = PanelState::new(Tab::Usage, Focus::Tabs);
        state.command = command;
        state
    }

    pub fn config(command: String) -> PanelState {
        let mut state = PanelState::new(Tab::Config, Focus::Search);
        state.command = Some(command);
        state
    }

    pub fn record_result(&mut self, result: ResultLine) {
        if result.parts.first().is_some_and(|(text, _)| text.starts_with("Set model to ")) {
            self.model_line = Some(result);
            if let Some(line) = &self.model_line {
                match self.results.first_mut() {
                    Some(first) if first.parts.first().is_some_and(|(text, _)| text.starts_with("Set model to ")) => {
                        first.parts = line.parts.clone();
                    }
                    _ => self.results.insert(0, ResultLine { parts: line.parts.clone() }),
                }
            }
        }
    }

    pub fn note(&mut self, key: &str, text: String, unchanged: bool) {
        if let Some(slot) = self.notes.iter_mut().find(|(existing, _)| existing == key) {
            if !unchanged {
                slot.1 = ResultLine { parts: vec![(text, false)] };
            }
            return;
        }
        self.notes.push((key.to_string(), ResultLine { parts: vec![(text, false)] }));
    }

    fn content_holds_tab_keys(&self) -> bool {
        self.tab == Tab::Config && self.focus != Focus::Tabs
    }

    pub fn next_tab(&mut self) {
        if self.content_holds_tab_keys() {
            return;
        }
        self.tab = Tab::from_index((self.tab.index() + 1) % 4);
        self.focus = Focus::Tabs;
        self.scroll = 0;
    }

    pub fn prev_tab(&mut self) {
        if self.content_holds_tab_keys() {
            return;
        }
        self.tab = Tab::from_index((self.tab.index() + 3) % 4);
        self.focus = Focus::Tabs;
        self.scroll = 0;
    }
}

pub fn paste_text(text: &mut String, cursor: &mut usize, pasted: &str) {
    text.insert_str(*cursor, pasted);
    *cursor += pasted.len();
}

pub fn edit_text(text: &mut String, cursor: &mut usize, key: KeyEvent) -> bool {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Left | KeyCode::Char('b') if key.code == KeyCode::Left || ctrl => {
            *cursor -= bun_width::graphemes::last(&text[..*cursor]).len();
        }
        KeyCode::Right | KeyCode::Char('f') if key.code == KeyCode::Right || ctrl => {
            *cursor += bun_width::graphemes::first(&text[*cursor..]).len();
        }
        KeyCode::Home | KeyCode::Char('a') if key.code == KeyCode::Home || ctrl => *cursor = 0,
        KeyCode::End | KeyCode::Char('e') if key.code == KeyCode::End || ctrl => *cursor = text.len(),
        KeyCode::Backspace => {
            let start = *cursor - bun_width::graphemes::last(&text[..*cursor]).len();
            text.drain(start..*cursor);
            *cursor = start;
        }
        KeyCode::Delete => {
            let end = *cursor + bun_width::graphemes::first(&text[*cursor..]).len();
            text.drain(*cursor..end);
        }
        KeyCode::Char('u') if ctrl => {
            text.drain(..*cursor);
            *cursor = 0;
        }
        KeyCode::Char('k') if ctrl => text.truncate(*cursor),
        KeyCode::Char(ch) if !ctrl => {
            text.insert(*cursor, ch);
            *cursor += ch.len_utf8();
        }
        _ => return false,
    }
    true
}

#[derive(Clone)]
pub enum DiagLine {
    Blank,
    Warn(String),
    Echo(String),
}

#[derive(Clone)]
pub enum RowKind {
    Bool(bool),
    Select {
        ids: Vec<String>,
        labels: Vec<String>,
        index: usize,
    },
    Link,
    LinkQuiet,
}

pub type RowId = std::borrow::Cow<'static, str>;

#[derive(Clone)]
pub struct SettingRow {
    pub id: RowId,
    pub label: String,
    pub search: Option<&'static str>,
    pub extra: Vec<String>,
    pub value: String,
    pub desc: Option<String>,
    pub disabled: bool,
    pub kind: RowKind,
    pub dialog: Option<DialogSpec>,
}

#[derive(Clone)]
pub struct Choice {
    pub id: String,
    pub label: String,
    pub desc: Option<String>,
    pub accent: Option<String>,
}

#[derive(Clone)]
pub enum DialogSpec {
    Pick {
        title: String,
        desc: Option<String>,
        body: Vec<(String, bool)>,
        choices: Vec<Choice>,
        current: usize,
        footer: bool,
    },
    Style {
        title: String,
        desc: String,
        choices: Vec<Choice>,
        current: usize,
    },
    Model {
        title: String,
        desc: String,
        choices: Vec<Choice>,
        current: usize,
        effort: String,
        models: Vec<String>,
        disabled: Vec<bool>,
        overflow: Vec<bool>,
    },
    Language {
        title: String,
        placeholder: String,
        hint: String,
    },
    Theme {
        choices: Vec<Choice>,
        current: usize,
        help: String,
    },
    Info { title: String, body: String, note: String },
    Form { title: String, rows: Vec<SettingRow> },
}

impl DialogSpec {
    pub fn len(&self) -> usize {
        match self {
            DialogSpec::Pick { choices, .. }
            | DialogSpec::Style { choices, .. }
            | DialogSpec::Model { choices, .. }
            | DialogSpec::Theme { choices, .. } => choices.len(),
            DialogSpec::Form { rows, .. } => rows.len(),
            _ => 0,
        }
    }

    pub fn current(&self) -> usize {
        match self {
            DialogSpec::Pick { current, .. }
            | DialogSpec::Style { current, .. }
            | DialogSpec::Model { current, .. }
            | DialogSpec::Theme { current, .. } => *current,
            _ => 0,
        }
    }

    pub fn choice(&self, index: usize) -> Option<&Choice> {
        match self {
            DialogSpec::Pick { choices, .. }
            | DialogSpec::Style { choices, .. }
            | DialogSpec::Model { choices, .. }
            | DialogSpec::Theme { choices, .. } => choices.get(index),
            _ => None,
        }
    }

    pub fn wraps(&self) -> bool {
        !matches!(self, DialogSpec::Theme { .. })
    }

    pub fn searchable(&self) -> bool {
        matches!(self, DialogSpec::Model { choices, overflow, .. } if choices.len() - overflow.iter().filter(|row| **row).count() > MODEL_SEARCH_ROWS)
    }
}

const TAB_KEYS_FOOTER: &str = "\u{2190}/\u{2192} to switch \u{b7} esc to close";

const MODEL_SEARCH_ROWS: usize = 25;

fn search_fold(text: &str) -> String {
    text.to_lowercase().replace('.', "-")
}

fn short_number(word: &str) -> bool {
    let digits = |part: &str, min: usize| (min..=2).contains(&part.len()) && part.bytes().all(|byte| byte.is_ascii_digit());
    match word.split_once('-') {
        Some((head, tail)) => digits(head, 1) && digits(tail, 0),
        None => digits(word, 1),
    }
}

fn strip_prices_and_dates(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < chars.len() {
        if chars[at] == '$' {
            let run = chars[at + 1..].iter().take_while(|ch| ch.is_ascii_digit() || **ch == '-').count();
            if run > 0 {
                at += 1 + run;
                continue;
            }
        }
        if chars.len() - at >= 8 && chars[at..at + 8].iter().all(char::is_ascii_digit) {
            at += 8;
            continue;
        }
        out.push(chars[at]);
        at += 1;
    }
    out
}

pub fn model_matches(choices: &[Choice], query: &str) -> Vec<usize> {
    let folded = search_fold(query);
    let words: Vec<&str> = folded.split_whitespace().collect();
    choices
        .iter()
        .enumerate()
        .filter(|(_, choice)| {
            let text = search_fold(&[choice.label.as_str(), choice.desc.as_deref().unwrap_or(""), choice.id.as_str()].join(" "));
            let bare = strip_prices_and_dates(&text);
            words.iter().all(|word| if short_number(word) { bare.contains(word) } else { text.contains(word) })
        })
        .map(|(index, _)| index)
        .collect()
}

fn grouped_rows(len: usize, current: usize, disabled: &[bool], overflow: &[bool], expanded: bool) -> Vec<usize> {
    let (more, mut rows): (Vec<usize>, Vec<usize>) = (0..len).partition(|&index| index != current && overflow.get(index).copied().unwrap_or(false));
    let pickable = |group: &[usize]| group.iter().filter(|&&index| !disabled.get(index).copied().unwrap_or(false)).count();
    if pickable(&more) < 2 || pickable(&rows) < 2 {
        return (0..len).collect();
    }
    rows.push(len);
    if expanded {
        rows.extend(more);
    }
    rows
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SearchKey {
    Pass,
    Done,
    Moved,
    Pick,
    Chosen,
    Cancel,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ReaderKey {
    Pass,
    Held,
    Submit,
    Cancel,
}

#[derive(Default, Clone)]
pub struct ReaderEntry {
    pub typed: String,
    pub note: Option<String>,
    pub stray: bool,
    pub refused_at: Option<std::time::Instant>,
}

impl ReaderEntry {
    pub fn key(&mut self, key: KeyEvent, len: usize, refuses_stray: bool, disabled: &dyn Fn(usize) -> bool) -> (ReaderKey, Option<usize>) {
        let refused = |entry: &mut ReaderEntry| {
            let within = entry.refused_at.is_some_and(|at| at.elapsed() < std::time::Duration::from_millis(150));
            if within {
                entry.refused_at = Some(std::time::Instant::now());
            }
            within
        };
        let between = format!("Enter a number between 1 and {len}.");
        let ctrl = key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        let held = (ReaderKey::Held, None);
        match key.code {
            KeyCode::Esc => (ReaderKey::Cancel, None),
            KeyCode::Enter => {
                if refused(self) {
                    return held;
                }
                if self.stray {
                    self.stray = false;
                    self.typed.clear();
                    self.note = Some(format!("Nothing was chosen. {between}"));
                    self.refused_at = Some(std::time::Instant::now());
                    return held;
                }
                if self.typed.is_empty() {
                    return held;
                }
                let typed = std::mem::take(&mut self.typed);
                match typed.parse::<usize>() {
                    Ok(number) if (1..=len).contains(&number) && disabled(number - 1) => {
                        self.note = Some(format!("Option {number} is disabled."));
                        held
                    }
                    Ok(number) if (1..=len).contains(&number) => (ReaderKey::Submit, Some(number - 1)),
                    _ => {
                        self.note = Some(if len == 0 {
                            format!("\"{typed}\" isn't an option. Nothing to select.")
                        } else {
                            format!("\"{typed}\" isn't an option. {between}")
                        });
                        held
                    }
                }
            }
            KeyCode::Backspace | KeyCode::Delete => {
                self.typed.pop();
                held
            }
            // The list's own Select is not mounted: nothing moves a focus.
            KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown | KeyCode::Home | KeyCode::End => held,
            KeyCode::Char('n' | 'p') if key.modifiers == KeyModifiers::CONTROL => held,
            KeyCode::Char(c) if !ctrl => {
                if c.is_ascii_digit() {
                    if self.stray {
                        return held;
                    }
                    if refused(self) {
                        self.stray |= refuses_stray;
                        return held;
                    }
                    self.note = None;
                    self.typed.push(c);
                } else if refuses_stray {
                    self.stray = true;
                    self.note = None;
                    self.typed.clear();
                    self.refused_at = Some(std::time::Instant::now());
                }
                held
            }
            _ => (ReaderKey::Pass, None),
        }
    }
}

#[derive(Clone)]
pub struct Change {
    pub id: RowId,
    pub asked: String,
    pub before: String,
}

pub struct DialogState {
    pub id: RowId,
    pub spec: DialogSpec,
    pub sel: usize,
    pub input: String,
    pub input_cursor: usize,
    pub input_kill: String,
    pub effort_changed: bool,
    pub searching: bool,
    pub window: std::cell::Cell<Option<usize>>,
    pub more_models: bool,
    pub reader: ReaderEntry,
}

impl DialogState {
    pub fn reads_as_list(&self) -> bool {
        if !matches!(self.spec, DialogSpec::Pick { .. } | DialogSpec::Style { .. } | DialogSpec::Theme { .. } | DialogSpec::Model { .. } | DialogSpec::Form { .. }) {
            return false;
        }
        lists_read_by_number()
    }

    pub fn is_enum_picker(&self) -> bool {
        matches!(self.spec, DialogSpec::Pick { .. }) && super::config_panel::enum_picker(&self.id)
    }

    pub fn screen_reader_key(&mut self, key: KeyEvent) -> ReaderKey {
        if !self.reads_as_list() {
            return ReaderKey::Pass;
        }
        let rows = self.model_rows();
        let refuses_stray = self.is_enum_picker();
        let none: &[bool] = &[];
        let off = match &self.spec {
            DialogSpec::Model { disabled, .. } => disabled.as_slice(),
            _ => none,
        };
        let (outcome, chosen) = self.reader.key(key, rows.len(), refuses_stray, &|at| off.get(rows[at]).copied().unwrap_or(false));
        if let Some(at) = chosen {
            self.sel = rows[at];
        }
        outcome
    }

    pub fn edit_input(&mut self, key: KeyEvent) -> bool {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('u') => {
                    if self.input_cursor > 0 {
                        self.input_kill = self.input.drain(..self.input_cursor).collect();
                        self.input_cursor = 0;
                    }
                    return true;
                }
                KeyCode::Char('k') => {
                    if self.input_cursor < self.input.len() {
                        self.input_kill = self.input.drain(self.input_cursor..).collect();
                    }
                    return true;
                }
                KeyCode::Char('y') => {
                    self.input.insert_str(self.input_cursor, &self.input_kill);
                    self.input_cursor += self.input_kill.len();
                    return true;
                }
                _ => {}
            }
        }
        edit_text(&mut self.input, &mut self.input_cursor, key)
    }

    pub fn model_rows(&self) -> Vec<usize> {
        match &self.spec {
            DialogSpec::Model { choices, .. } if !self.input.is_empty() => model_matches(choices, &self.input),
            DialogSpec::Model { choices, current, disabled, overflow, .. } => grouped_rows(choices.len(), *current, disabled, overflow, self.more_models),
            spec => (0..spec.len()).collect(),
        }
    }

    pub fn on_more_models(&self) -> bool {
        matches!(self.spec, DialogSpec::Model { .. }) && self.sel == self.spec.len()
    }

    pub fn model_number(&self, n: usize) -> Option<usize> {
        let more = self.spec.len();
        self.model_rows().into_iter().filter(|&index| index != more).nth(n)
    }

    pub fn model_step(&mut self, forward: bool) {
        let rows = self.model_rows();
        if rows.is_empty() {
            return;
        }
        let at = rows.iter().position(|&index| index == self.sel).unwrap_or(0);
        self.sel = rows[if forward { (at + 1) % rows.len() } else { (at + rows.len() - 1) % rows.len() }];
    }

    pub fn toggle_more_models(&mut self) {
        self.more_models = !self.more_models;
        let current = self.spec.current();
        self.sel = if !screen_reader_mode() { self.spec.len() } else if current < self.spec.len() { current } else { 0 };
    }

    fn refocus_search(&mut self) -> SearchKey {
        let rows = self.model_rows();
        if rows.is_empty() || rows.contains(&self.sel) {
            return SearchKey::Done;
        }
        let current = self.spec.current();
        self.sel = if rows.contains(&current) { current } else { rows[0] };
        SearchKey::Moved
    }

    pub fn paste_search(&mut self, text: &str) -> SearchKey {
        let line = text.split(['\r', '\n']).next().unwrap_or("");
        if line.is_empty() {
            return SearchKey::Done;
        }
        paste_text(&mut self.input, &mut self.input_cursor, line);
        self.refocus_search()
    }

    pub fn model_search_key(&mut self, key: KeyEvent, action: Option<&str>) -> SearchKey {
        if !self.spec.searchable() || self.reads_as_list() {
            return SearchKey::Pass;
        }
        let rows = self.model_rows();
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if self.searching {
            let leave = matches!(key.code, KeyCode::Enter | KeyCode::Down) || ctrl && key.code == KeyCode::Char('n');
            if leave && rows.is_empty() {
                return SearchKey::Done;
            }
            if self.input.is_empty() {
                match key.code {
                    KeyCode::Enter => return SearchKey::Pick,
                    KeyCode::Esc => return SearchKey::Cancel,
                    _ if matches!(action, Some("modelPicker:decreaseEffort" | "modelPicker:increaseEffort")) => return SearchKey::Pass,
                    _ => {}
                }
            }
            if leave {
                self.searching = false;
                return SearchKey::Done;
            }
            match key.code {
                KeyCode::Esc => {
                    self.input.clear();
                    self.input_cursor = 0;
                }
                KeyCode::Up | KeyCode::Tab => {}
                _ if !self.edit_input(key) => return SearchKey::Pass,
                _ => {}
            }
            return self.refocus_search();
        }
        let position = rows.iter().position(|&index| index == self.sel);
        match key.code {
            KeyCode::Char('/') if !ctrl => {
                self.searching = true;
                SearchKey::Done
            }
            _ if action == Some("select:previous") => match position {
                Some(at) if at > 0 => {
                    self.sel = rows[at - 1];
                    SearchKey::Moved
                }
                _ => {
                    self.searching = true;
                    SearchKey::Done
                }
            },
            _ if action == Some("select:next") => {
                let Some(&next) = rows.get(position.map_or(0, |at| (at + 1) % rows.len().max(1))) else {
                    return SearchKey::Done;
                };
                self.sel = next;
                SearchKey::Moved
            }
            KeyCode::Char(typed) if !ctrl && matches!(halfwidth(typed), '1'..='9') => match rows.iter().filter(|&&index| index != self.spec.len()).nth(halfwidth(typed) as usize - '1' as usize) {
                Some(&index) => {
                    self.sel = index;
                    SearchKey::Chosen
                }
                None => SearchKey::Done,
            },
            _ => SearchKey::Pass,
        }
    }
}

pub(super) fn halfwidth(typed: char) -> char {
    match typed {
        '\u{ff10}'..='\u{ff19}' => char::from_u32(typed as u32 - 0xfee0).unwrap_or(typed),
        '\u{3000}' => ' ',
        other => other,
    }
}

pub(super) fn select_code(code: KeyCode) -> KeyCode {
    match code {
        KeyCode::Char(typed @ '\u{ff10}'..='\u{ff19}') => KeyCode::Char(halfwidth(typed)),
        other => other,
    }
}

pub fn dialog_feedback(state: &DialogState) -> Option<&'static str> {
    if matches!(state.spec, DialogSpec::Language { .. }) && !state.input_kill.is_empty() {
        Some("Ctrl+Y to paste deleted text")
    } else {
        None
    }
}

pub struct ResultLine {
    pub parts: Vec<(String, bool)>,
}

impl ResultLine {
    pub fn new(parts: Vec<(&str, bool)>) -> ResultLine {
        ResultLine {
            parts: parts.into_iter().map(|(text, bold)| (text.to_string(), bold)).collect(),
        }
    }

    pub fn stdout(results: &[ResultLine]) -> String {
        let mut text = String::new();
        for (index, line) in results.iter().enumerate() {
            if index > 0 { text.push('\n'); }
            for (part, bold) in &line.parts {
                if *bold { text.push_str("\x1b[1m"); }
                text.push_str(part);
                if *bold { text.push_str("\x1b[22m"); }
            }
        }
        text
    }
}

pub struct Ctx<'a> {
    pub width: usize,
    pub height: usize,
    pub theme: &'a Theme,
    pub model: &'a str,
    pub cwd: &'a str,
    pub session_id: &'a str,
    pub session_name: Option<&'a str>,
    pub cloud_session_id: Option<String>,
    pub tmux_session: Option<String>,
    pub channels: Vec<ChannelRef>,
    pub channels_feature: bool,
    pub channels_blocked: bool,
    pub auth_token: bool,
    pub api_key_source: Option<String>,
    pub profile: Option<String>,
    pub base_url: String,
    pub usage: &'a Usage,
    pub cost: f64,
    pub wall_secs: u64,
    pub diags: Vec<DiagLine>,
    pub settings: Vec<SettingRow>,
    pub syntax: bool,
    pub fullscreen: bool,
    pub model_choice: Option<String>,
    pub auto_mode: bool,
    pub theme_name: &'a str,
}

fn bold() -> Style {
    Style::default().add_modifier(Modifier::BOLD)
}

fn matches(row: &SettingRow, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    if row.id.to_lowercase().contains(query)
        || (super::config_panel::sprout() && super::config_panel::is_messaging(&row.id) && "messaging".starts_with(query))
    {
        return true;
    }
    if row.label.to_lowercase().contains(query) || row.search.is_some_and(|text| text.to_lowercase().contains(query)) {
        return true;
    }
    if let RowKind::Select { ids, .. } = &row.kind {
        if ids.iter().any(|option| option.to_lowercase().contains(query)) {
            return true;
        }
    }
    row.extra.iter().any(|option| option.to_lowercase().contains(query))
}

fn ordered(rows: &[SettingRow], filter: &str) -> Vec<usize> {
    let query = filter.to_lowercase();
    let mut kept: Vec<usize> = (0..rows.len()).filter(|index| matches(&rows[*index], &query)).collect();
    if !query.is_empty() && !super::config_panel::grouped() {
        kept.sort_by_key(|index| {
            let row = &rows[*index];
            super::config_panel::sensitive(&row.id) || !row.label.to_lowercase().starts_with(&query)
        });
    }
    kept
}

pub fn filtered<'a>(rows: &'a [SettingRow], filter: &str) -> Vec<&'a SettingRow> {
    ordered(rows, filter).into_iter().map(|index| &rows[index]).collect()
}

pub fn selectable(rows: &[&SettingRow]) -> Vec<usize> {
    (0..rows.len()).collect()
}

pub fn filtered_index(rows: &[SettingRow], filter: &str, position: usize) -> Option<usize> {
    ordered(rows, filter).get(position).copied()
}

pub fn wrap_hard(text: &str, cap: usize) -> Vec<String> {
    let cap = cap.max(1);
    let mut rows: Vec<Vec<char>> = vec![Vec::new()];
    for word in text.split_whitespace() {
        let word: Vec<char> = word.chars().collect();
        let mut row_len = rows.last().map_or(0, Vec::len);
        if row_len > 0 {
            row_len += 1;
        }
        if word.len() > cap {
            let remaining = cap.saturating_sub(row_len);
            let this_row = 1 + (word.len().saturating_sub(remaining + 1)) / cap;
            let next_row = (word.len() - 1) / cap;
            if next_row < this_row || remaining == 0 {
                rows.push(Vec::new());
            } else if row_len > 0 {
                rows.last_mut().unwrap().push(' ');
            }
            for ch in word {
                if rows.last().map_or(0, Vec::len) >= cap {
                    rows.push(Vec::new());
                }
                rows.last_mut().unwrap().push(ch);
            }
            continue;
        }
        if row_len > 0 && row_len + word.len() > cap {
            rows.push(Vec::new());
        } else if row_len > 0 {
            rows.last_mut().unwrap().push(' ');
        }
        rows.last_mut().unwrap().extend(word);
    }
    rows.into_iter().map(|row| row.into_iter().collect()).collect()
}

fn rule(ctx: &Ctx) -> Line<'static> {
    Line::from("─".repeat(ctx.width))
}

fn tab_bar(state: &PanelState, ctx: &Ctx, cursor: &mut Option<(usize, usize)>) -> Vec<Line<'static>> {
    const TABS: [Tab; 4] = [Tab::Status, Tab::Config, Tab::Usage, Tab::Stats];
    let mut lines = Vec::new();
    let mut used = 10;
    let mut spans = vec![Span::raw("  "), Span::styled("Settings", bold())];
    let focused = state.focus == Focus::Tabs;
    for (index, tab) in TABS.into_iter().enumerate() {
        let label = format!(" {} ", tab.label());
        // A wrapped row lines up under the first tab (`narrow.cl:config`:
        // `Stats` under `Status`).
        if used + 1 + label.chars().count() > ctx.width.saturating_sub(2) && used > 10 {
            lines.push(Line::from(std::mem::take(&mut spans)));
            spans.push(Span::raw(" ".repeat(11)));
            used = 11;
        } else {
            spans.push(Span::raw(" "));
            used += 1;
        }
        if focused && tab == state.tab {
            *cursor = Some((lines.len(), used + 1));
        }
        used += label.chars().count();
        let mut keys = match state.stats.get() {
            Some(stats) if !focused && state.tab == Tab::Stats => super::hit::presses(KeyCode::Up, stats.ups_to_settings_tabs()),
            _ if state.content_holds_tab_keys() => {
                let mut keys = Vec::new();
                if state.focus == Focus::List {
                    keys.push(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));
                }
                keys.push(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
                keys
            }
            _ => Vec::new(),
        };
        let steps = super::hit::tab_steps(KeyCode::Tab, state.tab.index(), index, TABS.len());
        if steps.is_empty() && !focused && keys.is_empty() {
            keys = super::hit::presses(KeyCode::Tab, TABS.len());
        }
        keys.extend(steps);
        spans.push(super::hit::tab(tab.label(), tab == state.tab, focused, ctx.theme.suggestion, ctx.theme, Some(keys)));
    }
    lines.push(Line::from(spans));
    lines
}

pub(super) fn grid_value_wraps(lead: usize, inner: usize, value: &str) -> bool {
    lead + bun_width::width(value).clamp(12, 20) > inner
}

fn kv(
    out: &mut Vec<Line<'static>>,
    label: &str,
    value: &str,
    value_style: Style,
    ctx: &Ctx,
) {
    const VALUE_COL: usize = 30;
    if grid_value_wraps(VALUE_COL - 2, ctx.width.saturating_sub(2), value) {
        out.push(Line::from(vec![Span::raw("  "), Span::styled(label.to_string(), bold())]));
        for row in wrap_hard(value, ctx.width.saturating_sub(2).max(1)) {
            out.push(Line::from(vec![Span::raw("  "), Span::styled(row, value_style)]));
        }
        return;
    }
    let cap = ctx.width.saturating_sub(VALUE_COL);
    let rows = wrap_hard(value, cap);
    for (index, row) in rows.into_iter().enumerate() {
        if index == 0 {
            let pad = VALUE_COL.saturating_sub(2 + label.chars().count());
            out.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(label.to_string(), bold()),
                Span::raw(" ".repeat(pad)),
                Span::styled(row, value_style),
            ]));
        } else {
            out.push(Line::from(vec![
                Span::raw(" ".repeat(VALUE_COL)),
                Span::styled(row, value_style),
            ]));
        }
    }
}

fn heading(out: &mut Vec<Line<'static>>, text: &str) {
    out.push(Line::from(vec![
        Span::raw("  "),
        Span::styled(text.to_string(), bold()),
    ]));
}

fn status_proxy() -> Option<String> {
    let value = ["https_proxy", "HTTPS_PROXY", "http_proxy", "HTTP_PROXY"]
        .into_iter()
        .find_map(|key| crate::runtime_env::var(key).ok().filter(|value| !value.is_empty()))?;
    Some(status_proxy_value(&value))
}

fn status_proxy_value(value: &str) -> String {
    let Ok(url) = reqwest::Url::parse(value) else {
        return "<invalid URL> (invalid — ignored; fix or unset the proxy env var)".to_string();
    };
    let Some(host) = url.host_str() else {
        return "<invalid URL> (invalid — ignored; fix or unset the proxy env var)".to_string();
    };
    let port = url.port().map(|port| format!(":{port}")).unwrap_or_default();
    let path = if url.path().is_empty() || url.path() == "/" { "" } else { "/…" };
    format!("{}://{host}{port}{path}", url.scheme())
}

fn status_setting_sources(sources: &[(String, serde_json::Value)]) -> String {
    let helper_serves = crate::managed_settings::last_resolution().is_some_and(|resolution| resolution.helper_serves());
    sources.iter().filter_map(|(name, value)| {
        let shown = value.as_object().is_some_and(|object| !object.is_empty()) || (name == "policySettings" && helper_serves);
        if !shown {
            return None;
        }
        match name.as_str() {
            "userSettings" => Some("User settings".to_string()),
            "projectSettings" => Some("Shared project settings".to_string()),
            "localSettings" => Some("Project local settings".to_string()),
            "flagSettings" => Some("Command line arguments".to_string()),
            "policySettings" => crate::managed_settings::last_resolution().map(|resolution| resolution.status_label()),
            _ => None,
        }
    }).collect::<Vec<_>>().join(", ")
}

pub fn session_kind_label() -> &'static str {
    if !crate::bg_rv::background_session() {
        "interactive"
    } else if crate::bg_rv::attacher().is_some() {
        "background job · attached"
    } else {
        "background job · unattended"
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChannelRef {
    Plugin { name: String, marketplace: String },
    Server { name: String },
}

impl ChannelRef {
    pub fn label(&self) -> String {
        match self {
            ChannelRef::Plugin { name, marketplace } => format!("plugin:{name}@{marketplace}"),
            ChannelRef::Server { name } => format!("server:{name}"),
        }
    }
}

pub fn channel_refs(args: &[String]) -> Vec<ChannelRef> {
    let mut out = Vec::new();
    let mut take = false;
    for arg in args {
        if arg == "--channels" || arg == "--dangerously-load-development-channels" {
            take = true;
            continue;
        }
        if take {
            if arg.starts_with("--") {
                take = false;
                continue;
            }
            out.extend(parse_channel(arg));
        }
    }
    out
}

fn parse_channel(value: &str) -> Option<ChannelRef> {
    if let Some(rest) = value.strip_prefix("server:") {
        return (!rest.is_empty()).then(|| ChannelRef::Server { name: rest.to_string() });
    }
    let rest = value.strip_prefix("plugin:")?;
    let (name, marketplace) = rest.split_once('@')?;
    (!name.is_empty() && !marketplace.is_empty()).then(|| ChannelRef::Plugin {
        name: name.to_string(),
        marketplace: marketplace.to_string(),
    })
}

// `--channels`'s values come one per flag or after it; `channel_refs` reads
// the process arguments once.
pub fn process_channel_refs() -> Vec<ChannelRef> {
    let args: Vec<String> = crate::argv::args().collect();
    channel_refs(&args)
}

pub fn channels_row(channels: &[ChannelRef], feature: bool, blocked: bool) -> Option<String> {
    channels_row_with(channels, crate::tips::provider() != "firstParty", feature, blocked)
}

pub fn channels_row_with(
    channels: &[ChannelRef],
    third_party: bool,
    feature: bool,
    blocked: bool,
) -> Option<String> {
    if channels.is_empty() {
        return None;
    }
    let list = channels.iter().map(ChannelRef::label).collect::<Vec<_>>().join(", ");
    let state = if third_party {
        Some("not available on third-party providers")
    } else if !feature {
        Some("not currently available")
    } else if blocked {
        Some("blocked by org policy")
    } else {
        None
    };
    Some(match state {
        Some(state) => format!("Configured but not active ({state}): {list}"),
        None => format!("Listening for messages from {list}"),
    })
}

pub fn channels_policy_blocked() -> bool {
    let Some(policy) = crate::managed_settings::resolve() else { return false };
    policy.get("channelsEnabled").and_then(serde_json::Value::as_bool) != Some(true)
}

pub fn session_id_rows(session_id: &str, cloud: Option<&str>) -> Vec<(&'static str, String)> {
    let same = cloud == Some(session_id);
    let mut rows = vec![(
        if same { "Cloud session ID" } else { "Session ID" },
        session_id.to_string(),
    )];
    if let Some(cloud) = cloud.filter(|cloud| *cloud != session_id) {
        rows.push(("Cloud session ID", cloud.to_string()));
    }
    rows
}

fn status_lines(ctx: &Ctx) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    let dim = ctx.theme.dim_style();
    kv(&mut out, "Version:", crate::config::VERSION, Style::default(), ctx);
    match ctx.session_name {
        Some(name) => kv(&mut out, "Session name:", name, Style::default(), ctx),
        None => kv(&mut out, "Session name:", "/rename to add a name", dim, ctx),
    }
    // A cloud session's id is its remote id: when they agree there is one
    // row, named for the cloud; otherwise the local id is `Session ID` and
    // the remote one follows.
    for (label, value) in session_id_rows(ctx.session_id, ctx.cloud_session_id.as_deref()) {
        kv(&mut out, &format!("{label}:"), &value, Style::default(), ctx);
    }
    kv(&mut out, "Session kind:", session_kind_label(), Style::default(), ctx);
    if let Some(session) = ctx.tmux_session.as_deref() {
        kv(&mut out, "tmux session:", session, Style::default(), ctx);
    }
    if let Some(channels) =
        channels_row(&ctx.channels, ctx.channels_feature, ctx.channels_blocked)
    {
        kv(&mut out, "Channels:", &channels, Style::default(), ctx);
    }
    let peer = format!("uds:{}", crate::peer::socket_path());
    kv(&mut out, "Peer address:", &peer, Style::default(), ctx);
    kv(&mut out, "cwd:", ctx.cwd, Style::default(), ctx);
    let regimes = crate::policy_limits::configuration_names();
    if !regimes.is_empty() {
        kv(&mut out, "Organization configuration:", &regimes.join(", "), Style::default(), ctx);
        if crate::policy_limits::tainted("hipaa") {
            out.push(Line::from(vec![Span::raw("  "), Span::styled(crate::policy_limits::LIMITED_NOTICE, dim)]));
        }
    }
    let provider = crate::tips::provider();
    let env_value = |name: &str| crate::runtime_env::var(name).ok().filter(|value| !value.is_empty());
    if provider == "firstParty" {
        kv(&mut out, "Auth token:", if ctx.auth_token { "present" } else { "none" }, Style::default(), ctx);
        if let Some(source) = ctx.api_key_source.as_deref() {
            kv(&mut out, "API key:", source, Style::default(), ctx);
        }
        if let Some(profile) = &ctx.profile {
            kv(&mut out, "Profile:", profile, Style::default(), ctx);
        }
        if let Some(project) = crate::api::attribution_project::status_value() {
            kv(&mut out, "claude.ai Project:", &project, Style::default(), ctx);
        }
        let pro_or_max = matches!(crate::usage_limits::plan().as_deref(), Some("pro" | "max"));
        if crate::usage_limits::subscriber() && pro_or_max && crate::commands::web_setup_enabled() {
            match crate::web_setup::connection_peek() {
                Some(crate::web_setup::Connection::Connected) => kv(&mut out, "Cloud sessions:", "GitHub connected", Style::default(), ctx),
                Some(crate::web_setup::Connection::NotConnected) => {
                    kv(&mut out, "Cloud sessions:", "Not set up \u{b7} /web-setup to connect GitHub", Style::default(), ctx)
                }
                _ => {}
            }
        }
        kv(&mut out, "Anthropic base URL:", &ctx.base_url, Style::default(), ctx);
    } else {
        kv(&mut out, "API provider:", crate::command_availability::provider_label(&provider), Style::default(), ctx);
        match provider {
            "bedrock" => {
                if let Some(url) = env_value("ANTHROPIC_BEDROCK_BASE_URL") {
                    kv(&mut out, "Bedrock base URL:", &url, Style::default(), ctx);
                }
                let region = env_value("AWS_REGION").or_else(|| env_value("AWS_DEFAULT_REGION")).unwrap_or_else(|| "us-east-1".into());
                kv(&mut out, "AWS region:", &region, Style::default(), ctx);
                if let Some(tier) = env_value("ANTHROPIC_BEDROCK_SERVICE_TIER") {
                    kv(&mut out, "Bedrock service tier:", &tier, Style::default(), ctx);
                }
                if env_value("CLAUDE_CODE_SKIP_BEDROCK_AUTH").is_some() {
                    kv(&mut out, "", "AWS auth skipped", Style::default(), ctx);
                }
            }
            "vertex" => {
                if let Some(url) = env_value("ANTHROPIC_VERTEX_BASE_URL") {
                    kv(&mut out, "Vertex base URL:", &url, Style::default(), ctx);
                }
                if let Some(project) = env_value("ANTHROPIC_VERTEX_PROJECT_ID") {
                    kv(&mut out, "GCP project:", &project, Style::default(), ctx);
                }
                let region = env_value("CLOUD_ML_REGION").unwrap_or_else(|| "us-east5".into());
                kv(&mut out, "Default region:", &region, Style::default(), ctx);
                if env_value("CLAUDE_CODE_SKIP_VERTEX_AUTH").is_some() {
                    out.push(Line::from(vec![Span::raw("  "), Span::raw("GCP auth skipped")]));
                }
            }
            "foundry" => {
                if let Some(url) = env_value("ANTHROPIC_FOUNDRY_BASE_URL") {
                    kv(&mut out, "Microsoft Foundry base URL:", &url, Style::default(), ctx);
                }
                if let Some(resource) = env_value("ANTHROPIC_FOUNDRY_RESOURCE") {
                    kv(&mut out, "Microsoft Foundry resource:", &resource, Style::default(), ctx);
                }
                if env_value("CLAUDE_CODE_SKIP_FOUNDRY_AUTH").is_some() {
                    out.push(Line::from(vec![Span::raw("  "), Span::raw("Microsoft Foundry auth skipped")]));
                }
            }
            "gateway" => {
                for (label, value) in crate::gateway_signin::status::rows() {
                    kv(&mut out, &format!("{label}:"), &value, Style::default(), ctx);
                }
            }
            _ => {}
        }
    }
    if let Some(proxy) = status_proxy() {
        kv(&mut out, "Proxy:", &proxy, Style::default(), ctx);
    }
    out.push(Line::default());
    let shown = |id: &str| -> String {
        if crate::tips::provider() == "firstParty" { id.to_string() } else { crate::api::lane::Lane::resolve(id).wire_model(id) }
    };
    let mut model = match &ctx.model_choice {
        Some(choice) => format!("{choice} ({})", shown(&ctx.model)),
        None => format!("Default ({})", shown(&ctx.model)),
    };
    // `haiku` and `opusplan` run another model in plan mode, which the row names.
    let plan_family = match ctx.model_choice.as_deref().map(str::to_ascii_lowercase).as_deref() {
        Some("haiku") => Some("sonnet"),
        Some("opusplan") => Some("opus"),
        _ => None,
    };
    if let Some(family) = plan_family {
        model.push_str(&format!(" \u{b7} {} in plan mode", shown(&crate::model::family_default(family))));
    }
    if let Some(previous) = crate::refusal_fallback::switched_from(&ctx.model) {
        let left = match previous {
            Some(previous) => {
                let resolved = crate::requested_model_id(&previous);
                if resolved == previous { resolved } else { format!("{previous} ({resolved})") }
            }
            None => format!("Default ({})", crate::agent::default_model()),
        };
        model.push_str(&format!(" ({})", crate::refusal_fallback::switched_note(&left)));
    }
    kv(&mut out, "Model:", &model, Style::default(), ctx);
    if let Some((text, cross)) = super::misc_panels::ide_install::status_line() {
        let first = out.len();
        kv(&mut out, "IDE:", &if cross { format!("\u{2717} {text}") } else { text }, Style::default(), ctx);
        if cross {
            if let Some(span) = out.get_mut(first).and_then(|line| line.spans.pop()) {
                let rest = span.content.strip_prefix('\u{2717}').unwrap_or(&span.content).to_string();
                let line = &mut out[first];
                line.spans.push(Span::styled("\u{2717}", Style::default().fg(ctx.theme.error)));
                line.spans.push(Span::styled(rest, span.style));
            }
        }
    }
    let marketplaces = super::status_problems::marketplace_lines(&crate::plugin_market::autoupdate::managed_marketplaces_not_updating());
    for (index, line) in marketplaces.iter().enumerate() {
        kv(&mut out, if index == 0 { "Marketplace auto-update:" } else { "" }, line, Style::default(), ctx);
    }
    let sources = crate::config::settings_sources();
    kv(&mut out, "Setting sources:", &status_setting_sources(&sources), Style::default(), ctx);
    let skipped = crate::managed_settings::last_resolution().map(|resolution| resolution.skipped_labels()).unwrap_or_default();
    if !skipped.is_empty() {
        kv(&mut out, "Skipped sources:", &skipped.join(", "), Style::default(), ctx);
    }
    if crate::permissions::managed_permission_rules_only(&sources) {
        kv(&mut out, "Permission rules:", "Managed settings only (allowManagedPermissionRulesOnly)", Style::default(), ctx);
        let ignored = crate::skills::allowed_tools_ignored();
        if !ignored.is_empty() {
            kv(&mut out, "", &format!("allowed-tools ignored this session: {}", ignored.join(", ")), Style::default(), ctx);
        }
    }
    if let Some(remote) = crate::managed_settings::status_line() {
        kv(&mut out, "Managed settings (remote):", &remote, Style::default(), ctx);
    }
    kv(&mut out, "Organization policy:", &crate::policy_limits::status_line(), Style::default(), ctx);
    let auto_server = crate::classifier::server::status_value(ctx.auto_mode, crate::classifier::server::check_declined());
    kv(&mut out, "Auto mode server:", &auto_server, Style::default(), ctx);
    if let Some((label, value)) = crate::code_mode::status_row() {
        kv(&mut out, &format!("{label}:"), &value, Style::default(), ctx);
    }
    let environment = crate::command_availability::Environment::current(
        std::path::Path::new(ctx.cwd),
        false,
        ctx.auth_token || ctx.api_key_source.is_some(),
        ctx.api_key_source.as_deref(),
    );
    if let Some((label, value)) = environment.features_row() {
        kv(&mut out, &format!("{label}:"), &value, Style::default(), ctx);
    }
    if !ctx.diags.is_empty() {
        out.push(Line::default());
        heading(&mut out, "System diagnostics");
    }
    let text_width = ctx.width.saturating_sub(6).max(10);
    let warning = Style::default().fg(ctx.theme.warning);
    let detail = |out: &mut Vec<Line<'static>>, text: &str| {
        for row in wrap_hard(text, text_width) {
            out.push(Line::from(vec![Span::raw("    "), Span::styled(row, ctx.theme.dim_style())]));
        }
    };
    for line in &ctx.diags {
        match line {
            DiagLine::Blank => out.push(Line::default()),
            DiagLine::Warn(text) => {
                let (first, rest) = text.split_once('\n').unwrap_or((text.as_str(), ""));
                for (index, row) in wrap_hard(first, text_width).into_iter().enumerate() {
                    let lead = if index == 0 {
                        vec![Span::raw("  "), Span::styled("⚠", warning), Span::raw(" ")]
                    } else {
                        vec![Span::raw("    ")]
                    };
                    out.push(Line::from(lead.into_iter().chain([Span::styled(row, warning)]).collect::<Vec<_>>()));
                }
                let rest = rest.trim();
                if !rest.is_empty() {
                    detail(&mut out, rest);
                }
            }
            DiagLine::Echo(text) => detail(&mut out, text),
        }
    }
    out
}

fn token_count(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}m", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

pub(crate) const UNKNOWN_MODEL_COST_NOTE: &str = "costs may be inaccurate due to usage of unknown models";
pub(crate) const ORG_MODEL_PRICING_NOTE: &str = "at your organization's configured rates";

pub(crate) fn dollars(usd: f64) -> String {
    if usd > 0.5 {
        format!("${:.2}", (usd * 100.0).round() / 100.0)
    } else {
        format!("${usd:.4}")
    }
}

fn unknown_price(org: Option<&crate::model_switch::OrgPricing>, model: &str) -> bool {
    org.is_none_or(|org| org.row(model).is_none()) && crate::model::info(model).is_none()
}

pub(crate) fn estimated_cost<'a>(usd: f64, billed: impl IntoIterator<Item = &'a str>) -> String {
    let org = crate::model_switch::OrgPricing::load();
    let unknown = billed.into_iter().any(|model| unknown_price(org.as_ref(), model));
    cost_with_notes(usd, unknown, org.is_some())
}

fn cost_with_notes(usd: f64, unknown: bool, org_priced: bool) -> String {
    let notes: Vec<&str> = [unknown.then_some(UNKNOWN_MODEL_COST_NOTE), org_priced.then_some(ORG_MODEL_PRICING_NOTE)]
        .into_iter()
        .flatten()
        .collect();
    if notes.is_empty() {
        dollars(usd)
    } else {
        format!("{} ({})", dollars(usd), notes.join("; "))
    }
}

fn usage_text(ctx: &Ctx) -> Vec<String> {
    let pad = |label: &str, value: &str| format!("{label:<22} {value}");
    let usage = ctx.usage;
    let total = usage.input_tokens + usage.output_tokens + usage.cache_read_input_tokens + usage.cache_creation_input_tokens;
    let mut lines = vec![
        pad("Estimated cost:", &estimated_cost(ctx.cost, (total > 0).then_some(ctx.model))),
        pad("Total duration (API):", "0s"),
        pad("Total duration (wall):", &format!("{}s", ctx.wall_secs)),
        pad("Total code changes:", "0 lines added, 0 lines removed"),
    ];
    if total == 0 {
        lines.push(pad("Usage:", "0 input, 0 output, 0 cache read, 0 cache write"));
    } else {
        let model = ctx.model.strip_suffix("[1m]").unwrap_or(ctx.model);
        lines.push("Usage by model:".to_string());
        lines.push(format!(
            "{:>21}  {} input, {} output, {} cache read, {} cache write ({})",
            format!("{model}:"),
            token_count(usage.input_tokens),
            token_count(usage.output_tokens),
            token_count(usage.cache_read_input_tokens),
            token_count(usage.cache_creation_input_tokens),
            dollars(ctx.cost),
        ));
    }
    if let Some(value) = crate::prompt_cache::cost_value(ctx.session_id, crate::transcript::now_millis()) {
        lines.push(pad("Prompt cache (main):", &value));
    }
    lines
}

fn usage_split(line: &str) -> Option<(&str, &str)> {
    let line = line.trim_start();
    let first = line.chars().next()?.len_utf8();
    let mut from = first;
    while let Some(at) = line[from..].find(':').map(|at| from + at) {
        let rest = &line[at + 1..];
        if rest.is_empty() || rest.starts_with(' ') {
            return Some((&line[..at], rest.trim_start_matches(' ')));
        }
        from = at + 1;
    }
    None
}

const USAGE_GRID_ROOM: usize = 39;

fn usage_lines(ctx: &Ctx) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    heading(&mut out, "Session");
    let text = usage_text(ctx);
    let inner = ctx.width.saturating_sub(2).max(1);
    let rows: Option<Vec<(&str, &str)>> = text.iter().map(|line| usage_split(line)).collect();
    let Some(rows) = rows.filter(|rows| {
        rows.len() > 1 && rows.iter().all(|(label, _)| bun_width::width(label) + USAGE_GRID_ROOM <= ctx.width)
    }) else {
        let dim = ctx.theme.dim_style();
        for line in &text {
            let wrapped = if bun_width::width(line.as_str()) <= inner { vec![line.clone()] } else { wrap_hard(line, inner) };
            out.extend(wrapped.into_iter().map(|row| Line::from(vec![Span::raw("  "), Span::styled(row, dim)])));
        }
        return out;
    };
    let label_width = rows.iter().map(|(label, _)| bun_width::width(*label) + 1).max().unwrap_or(0);
    for (label, value) in rows {
        let label = format!("{label}:");
        if value.is_empty() {
            out.push(Line::from(vec![Span::raw("  "), Span::styled(label, bold())]));
            continue;
        }
        if grid_value_wraps(label_width + 2, inner, value) {
            out.push(Line::from(vec![Span::raw("  "), Span::styled(label, bold())]));
            out.extend(wrap_hard(value, inner).into_iter().map(|row| Line::from(vec![Span::raw("  "), Span::raw(row)])));
            continue;
        }
        let pad = label_width + 2 - bun_width::width(label.as_str());
        for (index, row) in wrap_hard(value, inner - label_width - 2).into_iter().enumerate() {
            out.push(Line::from(if index == 0 {
                vec![Span::raw("  "), Span::styled(label.clone(), bold()), Span::raw(" ".repeat(pad)), Span::raw(row)]
            } else {
                vec![Span::raw(" ".repeat(2 + label_width + 2)), Span::raw(row)]
            }));
        }
    }
    out
}

fn field_label(row: &SettingRow, width: usize, label_col: usize) -> Vec<String> {
    let room = if stacked_row(width, label_col) { width.saturating_sub(4) } else { label_col };
    super::hard_wrap_width(&row.label, room)
}

fn value_width(row: &SettingRow) -> usize {
    match &row.kind {
        RowKind::Bool(_) => 3,
        RowKind::Select { labels, .. } => {
            labels.iter().map(|label| bun_width::width(label.as_str())).max().unwrap_or(0) + if row.disabled { 0 } else { 4 }
        }
        RowKind::Link if row.value.is_empty() => 1,
        RowKind::Link => bun_width::width(row.value.as_str()) + 2,
        RowKind::LinkQuiet => bun_width::width(row.value.as_str()),
    }
}

fn value_column(rows: &[&SettingRow], width: usize) -> usize {
    let max_label = rows.iter().map(|row| bun_width::width(row.label.as_str())).max().unwrap_or(0);
    let max_value = rows.iter().map(|row| value_width(row)).max().unwrap_or(0);
    let reserve = max_value.max(12);
    let list_width = width.saturating_sub(4);
    let cap = list_width.saturating_sub(4 + reserve).max(32);
    let label_col = max_label.min(cap).max(1);
    4 + label_col + 2
}

pub(super) fn content_height(term_rows: usize) -> usize {
    ((term_rows * 4) / 5).clamp(15, 30)
}

fn capacity(term_rows: usize) -> usize {
    let content = content_height(term_rows);
    let container = (content - 1).min(term_rows.saturating_sub(5));
    container.saturating_sub(6).max(5)
}

pub fn wrap_under(text: &str, cap: usize) -> Vec<String> {
    wrap_under_impl(text, cap, false, false)
}

#[cfg(test)]
thread_local! {
    static SCREEN_READER: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(super) fn set_screen_reader(on: Option<bool>) {
    SCREEN_READER.with(|mode| mode.set(on));
}

pub(super) fn screen_reader_mode() -> bool {
    #[cfg(test)]
    if let Some(on) = SCREEN_READER.with(std::cell::Cell::get) {
        return on;
    }
    crate::terminal_setup::screen_reader()
}

pub(super) fn lists_read_by_number() -> bool {
    #[cfg(test)]
    return SCREEN_READER.with(std::cell::Cell::get).unwrap_or(false);
    #[cfg(not(test))]
    screen_reader_mode()
}

pub(super) fn read_option(number: usize, label: &str, desc: Option<&str>, disabled: bool, selected: bool) -> String {
    const LIMIT: usize = 300;
    let mut text = label.to_string();
    if let Some(desc) = desc.filter(|desc| !desc.is_empty()) {
        text.push_str(" \u{2014} ");
        text.push_str(desc);
    }
    let count = text.chars().count();
    if count > LIMIT {
        text = format!("{} \u{2026} +{} more characters", text.chars().take(LIMIT).collect::<String>(), count - LIMIT);
    }
    let disabled = if disabled { "(disabled) " } else { "" };
    let selected = if selected { "(selected) " } else { "" };
    format!("{number}. {disabled}{selected}{text}")
}

pub(super) fn read_item(number: usize, icon: Option<&str>, label: &str, facts: Option<&str>, desc: Option<&str>) -> String {
    let mut text = format!("{number}.");
    if let Some(icon) = icon.filter(|icon| !icon.is_empty()) {
        text.push(' ');
        text.push_str(icon);
    }
    text.push(' ');
    text.push_str(label);
    if let Some(facts) = facts.filter(|facts| !facts.is_empty()) {
        text.push_str(", ");
        text.push_str(facts);
    }
    if let Some(desc) = desc.filter(|desc| !desc.is_empty()) {
        text.push_str(". ");
        text.push_str(desc);
    }
    text
}

pub(super) fn reader_lines(mut options: Vec<String>, entry: &ReaderEntry, cancels: bool) -> Vec<String> {
    let count = options.len();
    options.extend(entry.note.clone());
    options.push(match (count, cancels) {
        (0, true) => format!("Nothing to select. Escape to cancel: {}", entry.typed),
        (0, false) => format!("Nothing to select: {}", entry.typed),
        (_, true) => format!("Select with numbers [1-{count}]. Then Enter to submit or Escape to cancel: {}", entry.typed),
        (_, false) => format!("Select with numbers [1-{count}]. Then Enter to submit: {}", entry.typed),
    });
    options
}

pub(super) fn wrap_under_styled(text: &str, cap: usize) -> Vec<String> {
    wrap_under_impl(text, cap, true, false)
}

fn wrap_model_description(text: &str, cap: usize) -> Vec<String> {
    wrap_under_impl(text, cap, true, true)
}

fn wrap_under_impl(text: &str, cap: usize, preserve_separators: bool, break_words: bool) -> Vec<String> {
    let width = cap.saturating_sub(1).max(1);
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut used = 0usize;
    for (index, word) in text.split_whitespace().enumerate() {
        let len = if break_words {
            bun_width::width(word)
        } else {
            word.chars().count()
        };
        if index > 0 {
            if used >= width {
                out.push(std::mem::take(&mut cur));
                used = 0;
            }
            used += 1;
            if preserve_separators && !cur.is_empty() {
                cur.push(' ');
            }
            let wrap = if break_words && len > width {
                let remaining = width.saturating_sub(used);
                1 + (len - remaining - 1) / width > (len - 1) / width
            } else {
                used + len > width
            };
            if wrap {
                out.push(std::mem::take(&mut cur));
                used = 0;
            } else if !preserve_separators && !cur.is_empty() {
                cur.push(' ');
            }
        }
        if break_words && len > width {
            for grapheme in bun_width::graphemes::graphemes(word) {
                let cells = bun_width::width(grapheme);
                if used + cells > width && !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                    used = 0;
                }
                cur.push_str(grapheme);
                used += cells;
            }
        } else {
            cur.push_str(word);
            used += len;
        }
    }
    if !cur.is_empty() || out.is_empty() {
        out.push(cur);
    }
    out
}

fn inline_value_budget(width: usize, label_col: usize) -> usize {
    width.saturating_sub(label_col + 8)
}

fn stacked_row(width: usize, label_col: usize) -> bool {
    inline_value_budget(width, label_col) < 12
}

fn truncate_spans(pieces: Vec<(String, Style)>, available: usize) -> Vec<Span<'static>> {
    let total: usize = pieces.iter().map(|(text, _)| bun_width::width(text.as_str())).sum();
    if total <= available {
        return pieces.into_iter().filter(|(text, _)| !text.is_empty()).map(|(text, style)| Span::styled(text, style)).collect();
    }
    let room = available.saturating_sub(1);
    let mut used = 0;
    let mut out = Vec::new();
    let mut last = Style::default();
    'pieces: for (text, style) in pieces {
        last = style;
        let mut kept = String::new();
        for grapheme in bun_width::graphemes::graphemes(&text) {
            let cells = bun_width::width(grapheme);
            if used + cells > room {
                if !kept.is_empty() {
                    out.push(Span::styled(kept, style));
                }
                break 'pieces;
            }
            used += cells;
            kept.push_str(grapheme);
        }
        if !kept.is_empty() {
            out.push(Span::styled(kept, style));
        }
    }
    if available > 0 {
        out.push(Span::styled("\u{2026}", last));
    }
    out
}

fn value_spans(row: &SettingRow, focused: bool, available: usize, theme: &Theme) -> Vec<Span<'static>> {
    let dim = theme.dim_style();
    let text_style = if row.disabled {
        dim
    } else if focused {
        Style::default().fg(theme.suggestion)
    } else {
        Style::default()
    };
    let aside = dim;
    let pieces = match &row.kind {
        RowKind::Bool(on) => vec![(if *on { "on" } else { "off" }.to_string(), text_style)],
        RowKind::Select { labels, index, .. } => {
            let label = labels.get(*index).cloned().unwrap_or_else(|| row.value.clone());
            if focused && !row.disabled {
                vec![("\u{2039} ".to_string(), aside), (label, text_style), (" \u{203a}".to_string(), aside)]
            } else {
                vec![(label, text_style)]
            }
        }
        RowKind::Link if row.value.is_empty() => vec![("\u{203a}".to_string(), aside)],
        RowKind::Link => vec![(row.value.clone(), text_style), (" \u{203a}".to_string(), aside)],
        RowKind::LinkQuiet => vec![(row.value.clone(), text_style)],
    };
    truncate_spans(pieces, available)
}

fn field_lines(row: &SettingRow, list_width: usize, label_col: usize, at_cursor: bool, active: bool, theme: &Theme) -> Vec<Line<'static>> {
    let dim = theme.dim_style();
    let focused = at_cursor && active;
    let label_style = if focused { Style::default().fg(theme.suggestion) } else { Style::default() };
    let pointer = if at_cursor { "\u{276f}" } else { " " };
    let pointer_style = if focused {
        label_style
    } else if at_cursor {
        dim
    } else {
        Style::default()
    };
    let stacked = stacked_row(list_width, label_col);
    let mut spans = vec![Span::raw("  "), Span::styled(pointer, pointer_style), Span::raw(" ")];
    let mut labels = field_label(row, list_width, label_col).into_iter();
    let label = labels.next().unwrap_or_default();
    let label_width = bun_width::width(label.as_str());
    spans.push(Span::styled(label, label_style));
    let mut out = Vec::new();
    if !stacked {
        spans.push(Span::raw(" ".repeat(2 + label_col.saturating_sub(label_width))));
        spans.extend(value_spans(row, focused, inline_value_budget(list_width, label_col), theme));
    }
    out.push(Line::from(spans));
    out.extend(labels.map(|label| Line::from(vec![Span::raw("    "), Span::styled(label, label_style)])));
    if stacked {
        let mut value = vec![Span::raw("      ")];
        value.extend(value_spans(row, focused, list_width.saturating_sub(8), theme));
        out.push(Line::from(value));
    }
    if let Some(text) = &row.desc {
        for line in wrap_under(text, list_width.saturating_sub(5)) {
            out.push(Line::from(vec![Span::raw("    "), Span::styled(line, dim)]));
        }
    }
    out
}

fn spoken_value(row: &SettingRow) -> String {
    let mut text = match &row.kind {
        RowKind::Bool(on) => if *on { "on" } else { "off" }.to_string(),
        RowKind::Select { labels, index, .. } => labels.get(*index).cloned().unwrap_or_else(|| row.value.clone()),
        RowKind::Link if row.value.is_empty() => "opens".to_string(),
        RowKind::Link => format!("{}, opens", row.value),
        RowKind::LinkQuiet if row.value.is_empty() => "button".to_string(),
        RowKind::LinkQuiet => format!("{}, button", row.value),
    };
    if row.disabled {
        text.push_str(", unavailable");
    }
    text
}

fn field_rows(rows: &[&SettingRow], heads: &[Vec<Line<'static>>]) -> Vec<super::option_list::Row> {
    use super::option_list::{Item, Row};
    let mut out = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        for head in heads.get(index).into_iter().flatten() {
            let spans: Vec<Span<'static>> = head.spans.iter().filter(|span| !span.content.trim().is_empty()).cloned().collect();
            out.push(Row::Heading(spans));
        }
        out.push(Row::Item(Item { label: row.label.clone(), meta: vec![spoken_value(row)], description: row.desc.clone(), ..Item::default() }));
    }
    out
}

struct Layout<'a> {
    rows: Vec<&'a SettingRow>,
    starts: Vec<usize>,
    heads: Vec<Vec<Line<'static>>>,
    lines: usize,
}

impl<'a> Layout<'a> {
    fn new(rows: &[&'a SettingRow], width: usize, label_col: usize, heads: Vec<Vec<Line<'static>>>) -> Layout<'a> {
        let mut starts = Vec::with_capacity(rows.len());
        let mut line = 0;
        for (row, head) in rows.iter().zip(&heads) {
            starts.push(line);
            let desc = row.desc.as_ref().map_or(0, |text| wrap_under(text, width.saturating_sub(5)).len());
            let room = if stacked_row(width, label_col) { width.saturating_sub(4) } else { label_col };
            let labels = if row.label.len() <= room { 1 } else { field_label(row, width, label_col).len() };
            line += head.len() + labels + usize::from(stacked_row(width, label_col)) + desc;
        }
        Layout { rows: rows.to_vec(), starts, heads, lines: line }
    }
}

fn headings(rows: &[&SettingRow], messaging: bool, grouped: bool) -> Vec<Vec<Line<'static>>> {
    let heading = |name: &str, note: Option<&str>| {
        let mut spans = vec![Span::raw("    "), Span::styled(name.to_string(), bold())];
        if let Some(note) = note {
            spans.push(Span::styled(format!("  {note}"), Style::default().add_modifier(Modifier::DIM)));
        }
        Line::from(spans)
    };
    let mut out = Vec::with_capacity(rows.len());
    let mut previous: Option<&str> = None;
    for (index, row) in rows.iter().enumerate() {
        let mut head = Vec::new();
        if messaging && index == 0 {
            head.push(heading("Messaging", None));
        }
        if grouped && !messaging {
            let group = super::config_panel::group_of(&row.id);
            if previous != Some(group) {
                if index > 0 {
                    head.push(Line::default());
                }
                head.push(heading(group, super::config_panel::heading_note(group, &row.id)));
            }
            previous = Some(group);
        }
        out.push(head);
    }
    out
}

fn search_line(state: &PanelState, ctx: &Ctx) -> Line<'static> {
    search_field(&state.filter, state.filter_cursor, state.focus == Focus::Search, "Search settings\u{2026}", ctx.theme)
}

pub(super) fn search_field(query: &str, cursor: usize, focused: bool, placeholder: &str, theme: &Theme) -> Line<'static> {
    let mut spans = vec![Span::raw("  ")];
    spans.extend(search_spans(query, cursor, focused, placeholder, theme));
    Line::from(spans)
}

pub(super) fn search_spans(query: &str, cursor: usize, focused: bool, placeholder: &str, theme: &Theme) -> Vec<Span<'static>> {
    let dim = theme.dim_style();
    let inverse = Style::default().add_modifier(Modifier::REVERSED);
    if !focused {
        let text = if query.is_empty() { placeholder } else { query };
        return vec![Span::styled(format!("\u{2315} {text}"), dim)];
    }
    let mut spans = vec![Span::styled("\u{2315}", Style::default().fg(theme.suggestion)), Span::raw(" ")];
    if query.is_empty() {
        let mut chars = placeholder.chars();
        if let Some(first) = chars.next() {
            spans.push(Span::styled(first.to_string(), inverse));
        }
        spans.push(Span::styled(chars.collect::<String>(), dim));
        return spans;
    }
    let cursor = cursor.min(query.len());
    spans.push(Span::raw(query[..cursor].to_string()));
    let after = &query[cursor..];
    match after.chars().next() {
        Some(ch) => {
            spans.push(Span::styled(ch.to_string(), inverse));
            spans.push(Span::raw(after[ch.len_utf8()..].to_string()));
        }
        None => spans.push(Span::styled(" ", inverse)),
    }
    spans
}

fn config_lines(state: &PanelState, ctx: &Ctx, cursor: &mut Option<(usize, usize)>) -> Vec<Line<'static>> {
    let width = ctx.width;
    let dim = ctx.theme.dim_style();
    let mut out = vec![Line::default()];
    if state.focus == Focus::Search {
        let prefix = state.filter.get(..state.filter_cursor).unwrap_or("");
        *cursor = Some((out.len(), 4 + bun_width::width(prefix)));
    }
    out.push(search_line(state, ctx));
    out.push(Line::default());

    let rows = filtered(&ctx.settings, &state.filter);
    let list_width = if state.filter.is_empty() { width.saturating_sub(2) } else { width };
    let total = rows.len();
    let active = state.focus == Focus::List;
    let focused_row = rows.get(state.sel);
    let hints = super::config_panel::hint_line(&super::config_panel::Hints {
        search: state.focus == Focus::Search,
        query_empty: state.filter.is_empty(),
        tabs: state.focus == Focus::Tabs,
        field: focused_row.filter(|row| !row.disabled).map(|row| row.kind.clone()),
        back: state.messaging && state.filter.is_empty(),
        at_end: active && state.sel + 1 >= total,
        searchable: true,
        width: width.saturating_sub(4),
    });
    let footer = dialog_guide::guide(hints, Escape::Close);
    let footer_lines = wrap_under_styled(&footer, width.saturating_sub(3));
    let extra_footer = footer_lines.len().saturating_sub(1);
    let capacity = if ctx.fullscreen {
        ctx.height.saturating_sub(9 + extra_footer).max(1)
    } else {
        capacity(ctx.height).saturating_sub(extra_footer).max(1)
    };
    let grouped = super::config_panel::grouped();
    let heads = || headings(&rows, state.messaging && state.filter.is_empty(), grouped);
    if total > 0 {
        if let Some(read) = super::option_list::read_by_number(|| field_rows(&rows, &heads()), width.saturating_sub(2), &state.list_scroll) {
            out.extend(read.into_iter().map(|line| super::option_list::indent("  ", line)));
            out.push(Line::default());
            out.extend(footer_lines.into_iter().map(|text| Line::from(vec![Span::raw("  "), Span::styled(text, dim)])));
            out.push(Line::default());
            return out;
        }
    }
    let value_col = value_column(&rows, list_width);
    let mut label_col = value_col.saturating_sub(6);
    let mut list = Layout::new(&rows, list_width, label_col, heads());
    let bar = super::hit::tracking() && list.lines > capacity;
    let list_width = if bar { list_width.saturating_sub(2) } else { list_width };
    if bar {
        label_col = value_column(&rows, list_width).saturating_sub(6);
        list = Layout::new(&rows, list_width, label_col, heads());
    }
    let overflow = list.lines > capacity;
    let span = if overflow { capacity.saturating_sub(2).max(1) } else { capacity };
    let inside = overflow && span + 2 == capacity;
    let lines = super::option_list::Lines::new(list.lines, span, usize::from(inside), Default::default(), list.starts.iter().copied().collect());
    let scroll = &state.list_scroll;
    let frame = scroll.frame(lines, list.starts.clone(), state.sel.min(total.saturating_sub(1)), inside.then_some(capacity), inside);
    if total == 0 {
        out.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(format!("No settings match \"{}\"", state.filter), dim),
        ]));
    }
    let more = |text: String, down: bool| {
        let mark = super::hit::mark(super::hit::Target::list_button(scroll, super::option_list::Cmd::Edge(down)));
        Line::from(vec![Span::raw("   "), Span::styled(" ", mark), Span::styled(text, dim.patch(mark))])
    };
    let mut window = Vec::new();
    if frame.above > 0 {
        window.push(more(format!("\u{2191} {} more", frame.above), false));
    }
    let blocks: Vec<Vec<Line<'static>>> = list
        .rows
        .iter()
        .enumerate()
        .map(|(index, row)| {
            let mut block = list.heads[index].clone();
            for head in &mut block {
                super::hit::tag_line(head, &super::hit::Target::area(scroll));
            }
            let mut fields = field_lines(row, list_width, label_col, index == state.sel, active, ctx.theme);
            let target = if active {
                super::hit::Target::list_option("config", scroll, index, vec![KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)])
            } else {
                let into = if state.focus == Focus::Tabs { 2 } else { 1 };
                super::hit::Target {
                    look: super::hit::Look::Option("config"),
                    action: super::hit::Action::Keys(super::hit::presses(KeyCode::Down, into + index)),
                    list: Some(scroll.clone()),
                }
            };
            super::hit::tag_rows(&mut fields, &target, 2, list_width);
            block.extend(fields);
            block
        })
        .collect();
    let first = out.len();
    for line in frame.start..frame.end {
        let index = list.starts.partition_point(|start| *start <= line) - 1;
        let offset = line - list.starts[index];
        if active && index == state.sel && offset == list.heads[index].len() {
            *cursor = Some((first + window.len(), 2));
        }
        window.push(blocks[index].get(offset).cloned().unwrap_or_default());
    }
    window.extend((0..frame.spare).map(|_| Line::default()));
    if frame.below > 0 {
        window.push(more(format!("\u{2193} {} more", frame.below), true));
    }
    if let Some(bar) = scroll.bar().filter(|_| bar) {
        super::option_list::attach_bar(&mut window, list_width, &bar, scroll, ctx.theme);
    }
    out.extend(window);
    out.push(Line::default());
    for text in footer_lines {
        out.push(Line::from(vec![Span::raw("  "), Span::styled(text, dim)]));
    }
    out.push(Line::default());
    out
}

fn model_description_lines(
    text: &str, cap: usize, accent: Option<&str>, base: Style, accent_style: Style,
) -> Vec<Line<'static>> {
    let accent = accent.and_then(|a| text.find(a).map(|at| at..at + a.len()));
    let mut source = text.char_indices();
    wrap_model_description(text, cap).into_iter().map(|line| {
        let mut range: Option<std::ops::Range<usize>> = None;
        if let Some(accent) = &accent {
            for (at, ch) in line.char_indices() {
                let (source_at, _) = source.by_ref()
                    .find(|(_, original)| ch.is_whitespace() || !original.is_whitespace())
                    .expect("wrapped model descriptions preserve source characters");
                if accent.contains(&source_at) {
                    let start = range.as_ref().map_or(at, |r| r.start);
                    range = Some(start..at + ch.len_utf8());
                }
            }
        }
        accent_line(line, range, base, accent_style)
    }).collect()
}

fn accent_line(
    text: String, accent: Option<std::ops::Range<usize>>, base: Style, accent_style: Style,
) -> Line<'static> {
    match accent {
        Some(range) => {
            let at = range.start;
            let mut spans = Vec::new();
            if at > 0 {
                spans.push(Span::styled(text[..at].to_string(), base));
            }
            spans.push(Span::styled(text[at..range.end].to_string(), accent_style));
            let rest = &text[range.end..];
            if !rest.is_empty() {
                spans.push(Span::styled(rest.to_string(), base));
            }
            Line::from(spans)
        }
        None => Line::from(Span::styled(text, base)),
    }
}

const EFFORT_LEVELS: [(&str, &str); 5] = [
    ("low", "Low"),
    ("medium", "Medium"),
    ("high", "High"),
    ("xhigh", "xHigh"),
    ("max", "Max"),
];

fn effort_glyph(level: &str) -> &'static str {
    match level {
        "low" | "" => "○",
        "medium" => "◐",
        "high" => "●",
        "xhigh" => "◉",
        "max" => "◈",
        _ => "●",
    }
}

pub fn adjust_effort(model: &str, level: &str, delta: i32) -> String {
    let levels = crate::model::effort_choices(model);
    let level = crate::model::clamp_effort(model, level);
    let at = levels
        .iter()
        .position(|candidate| *candidate == level)
        .unwrap_or(levels.len() - 1) as i32;
    let next = (at + delta).clamp(0, levels.len() as i32 - 1) as usize;
    levels[next].to_string()
}

fn preview_theme_name(dialog: &DialogState) -> Option<&str> {
    let DialogSpec::Theme { choices, current, .. } = &dialog.spec else {
        return None;
    };
    let selected = choices.get(dialog.sel);
    Some(match selected {
        Some(choice) if !choice.id.is_empty() => choice.id.as_str(),
        Some(_) => choices.get(*current).map(|choice| choice.id.as_str()).unwrap_or("dark"),
        None => "dark",
    })
}

fn dialog_lines(dialog: &DialogState, ctx: &Ctx, standalone: bool, fullscreen: bool) -> Vec<Line<'static>> {
    let width = ctx.width;
    let dim = ctx.theme.dim_style();
    let title_style = if standalone {
        Style::default().add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(ctx.theme.suggestion).add_modifier(Modifier::BOLD)
    };
    let pointer_style = Style::default().fg(ctx.theme.suggestion);
    let success = Style::default().fg(ctx.theme.success);
    let plain = Style::default();
    let dim_text = |text: String| Line::from(vec![Span::raw("  "), Span::styled(text, dim)]);
    let footer = |text: &str| dim_text(text.to_string());
    let mut out = Vec::new();
    match &dialog.spec {
        DialogSpec::Pick {
            title,
            desc,
            body,
            choices,
            current,
            footer: guide,
        } => {
            let picker = super::config_panel::enum_picker(&dialog.id);
            let title_style = if picker { Style::default().add_modifier(Modifier::BOLD) } else { title_style };
            out.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(title.clone(), title_style),
            ]));
            let cap = width.saturating_sub(if fullscreen { 5 } else { 3 });
            if let Some(text) = desc {
                for line in wrap_under_styled(text, cap) {
                    out.push(dim_text(line));
                }
            }
            out.push(Line::default());
            for (text, is_dim) in body {
                if *is_dim {
                    out.extend(wrap_under_styled(text, cap).into_iter().map(dim_text));
                } else {
                    out.extend(
                        wrap_under(text, cap)
                            .into_iter()
                            .map(|line| Line::from(vec![Span::raw("  "), Span::raw(line)])),
                    );
                }
                out.push(Line::default());
            }
            if dialog.reads_as_list() {
                let options = choices.iter().enumerate().map(|(index, choice)| read_option(index + 1, &choice.label, choice.desc.as_deref(), false, index == *current)).collect();
                for line in reader_lines(options, &dialog.reader, true) {
                    out.extend(wrap_under(&line, cap).into_iter().map(|line| Line::from(vec![Span::raw("  "), Span::raw(line)])));
                }
            } else {
            let count = if fullscreen {
                ctx.height.saturating_sub(out.len() + 11).max(1).min(choices.len())
            } else {
                choices.len()
            };
            let selected = dialog.sel.min(choices.len().saturating_sub(1));
            let first = selected.saturating_sub(count.saturating_sub(1).min(1)).min(choices.len() - count);
            let last = first + count;
            for (index, choice) in choices.iter().enumerate().skip(first).take(count) {
                let focused = index == selected;
                let arrow = if focused {
                    "❯"
                } else if index == first && first > 0 {
                    "↑"
                } else if index + 1 == last && last < choices.len() {
                    "↓"
                } else {
                    " "
                };
                let mut spans = vec![
                    Span::raw("  "),
                    Span::styled(
                        arrow,
                        if focused { pointer_style } else if arrow != " " { dim } else { plain },
                    ),
                    Span::raw(" "),
                ];
                if !picker {
                    spans.push(Span::styled(format!("{}. ", index + 1), dim));
                }
                if picker {
                    let is_current = index == *current;
                    spans.push(Span::styled(if is_current { "✔" } else { " " }, if is_current { success } else { plain }));
                    spans.push(Span::raw(" "));
                    spans.push(Span::styled(choice.label.clone(), if focused { pointer_style } else { plain }));
                } else if index == *current {
                    spans.push(Span::styled(choice.label.clone(), success));
                    spans.push(Span::raw(" "));
                    spans.push(Span::styled("✔", success));
                } else {
                    spans.push(Span::styled(
                        choice.label.clone(),
                        if focused { pointer_style } else { plain },
                    ));
                }
                let row = out.len();
                out.push(Line::from(spans));
                tag_choice(&mut out[row..], selected, index, width);
            }
            }
            if picker {
                out.push(Line::default());
                out.push(footer(&dialog_guide::guide(super::config_panel::picker_hint(width.saturating_sub(4)), Escape::Named("go back"))));
            } else if *guide {
                out.push(footer(&dialog_guide::guide(confirm_or("Settings", "cancel"), Escape::Cancel)));
            }
        }
        DialogSpec::Style {
            title,
            desc,
            choices,
            current,
        } => {
            out.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(title.clone(), title_style),
            ]));
            for line in wrap_under(desc, width.saturating_sub(3)) {
                out.push(dim_text(line));
            }
            out.push(Line::default());
            if dialog.reads_as_list() {
                let options = choices.iter().enumerate().map(|(index, choice)| read_item(index + 1, (index == *current).then_some("current:"), &choice.label, None, choice.desc.as_deref())).collect();
                for line in reader_lines(options, &dialog.reader, false) {
                    out.extend(wrap_under(&line, width.saturating_sub(3)).into_iter().map(|line| Line::from(vec![Span::raw("  "), Span::raw(line)])));
                }
            }
            let shown = if dialog.reads_as_list() { 0 } else { choices.len() };
            let list_width = width.saturating_sub(if fullscreen { 6 } else { 4 });
            let columns = StyleColumns::new(choices, *current, list_width);
            for (index, choice) in choices.iter().enumerate().take(shown) {
                let row = out.len();
                let focused = index == dialog.sel;
                let label_style = if focused { pointer_style } else { plain };
                let mut spans = vec![
                    Span::raw("  "),
                    Span::styled(if focused { "❯" } else { " " }, if focused { pointer_style } else { plain }),
                    Span::raw(" "),
                ];
                if columns.icon {
                    spans.push(Span::styled(if index == *current { "✔" } else { " " }, if index == *current { success } else { plain }));
                    spans.push(Span::raw(" "));
                }
                let (label, fact, under) = columns.cells(choice);
                let label_width = bun_width::width(label.as_str());
                spans.push(Span::styled(label, label_style));
                if let Some(fact) = fact {
                    spans.push(Span::raw(" ".repeat(columns.name.saturating_sub(label_width) + 3)));
                    spans.push(Span::styled(fact, dim));
                }
                out.push(Line::from(spans));
                if let Some(text) = under {
                    out.push(Line::from(vec![Span::raw(" ".repeat(4 + if columns.icon { 2 } else { 0 })), Span::styled(text, dim)]));
                }
                tag_choice(&mut out[row..], dialog.sel, index, width);
            }
            out.push(Line::default());
            let list = super::hints::list_declaration(choices.len(), true, &[]);
            let hints = super::hints::dialog_row(&[list], Vec::new(), None, Some("go back"), Some(list_width));
            out.push(footer(&dialog_guide::guide(hints, Escape::Named("go back"))));
        }
        DialogSpec::Model {
            title,
            desc,
            choices,
            current,
            effort,
            models,
            disabled,
            ..
        } => {
            out.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(title.clone(), title_style),
            ]));
            let header = if standalone { "Your pick is the default for new sessions. For other models, use --model." } else { desc.as_str() };
            for line in wrap_under_styled(header, width.saturating_sub(if fullscreen { 5 } else { 3 })) {
                out.push(dim_text(line));
            }
            out.push(Line::default());
            let reads = dialog.reads_as_list();
            let searchable = standalone && dialog.spec.searchable() && !reads;
            if searchable {
                out.push(search_field(&dialog.input, dialog.input_cursor, dialog.searching, "Search models\u{2026}", ctx.theme));
            }
            let rows = dialog.model_rows();
            if reads {
                let options = rows
                    .iter()
                    .enumerate()
                    .map(|(at, &index)| match choices.get(index) {
                        Some(choice) => read_option(at + 1, &choice.label, choice.desc.as_deref(), disabled.get(index).copied().unwrap_or(false), index == *current),
                        None => read_option(at + 1, &format!("More models, {}", if dialog.more_models { "expanded" } else { "collapsed" }), None, false, false),
                    })
                    .collect();
                for line in reader_lines(options, &dialog.reader, true) {
                    out.extend(wrap_under(&line, width.saturating_sub(3)).into_iter().map(|line| Line::from(vec![Span::raw("  "), Span::raw(line)])));
                }
            }
            let listed: &[usize] = if reads { &[] } else { &rows };
            let narrow = width < 60 && !screen_reader_mode();
            let name_width = choices
                .iter()
                .enumerate()
                .map(|(index, choice)| {
                    bun_width::width(choice.label.as_str()) + if index == *current { 2 } else { 0 }
                })
                .max()
                .unwrap_or(0);
            let more_row = choices.len();
            let index_width = rows.iter().filter(|&&index| index != more_row).count().to_string().len() + 2;
            let name_width = if fullscreen {
                name_width.min((width.saturating_sub(13) * 3 + 2) / 5)
            } else {
                name_width.min((width * 3 / 5).saturating_sub(2 + index_width))
            };
            let desc_col = 4 + index_width + name_width + 2;
            let choices_start = out.len();
            let mut choice_starts = Vec::with_capacity(rows.len());
            if listed.is_empty() && !reads {
                out.push(Line::from(vec![
                    Span::raw("  "),
                    Span::styled(format!("No models match \"{}\"", dialog.input), dim),
                ]));
            }
            let mut number = 0;
            for (position, &index) in listed.iter().enumerate() {
                choice_starts.push(out.len());
                let focused = index == dialog.sel;
                if index == more_row {
                    let marker = if dialog.more_models { "\u{25be}" } else { "\u{25b8}" };
                    let label = if screen_reader_mode() {
                        format!("More models, {}", if dialog.more_models { "expanded" } else { "collapsed" })
                    } else {
                        "More models".to_string()
                    };
                    out.push(Line::from(vec![
                        Span::raw("  "),
                        Span::styled(if focused { "❯" } else { " " }, if focused { pointer_style } else { plain }),
                        Span::raw(" "),
                        Span::styled(format!("{marker:<index_width$}"), dim),
                        Span::styled(label, if focused { pointer_style } else { plain }),
                    ]));
                    let from = rows.iter().position(|&index| index == dialog.sel).unwrap_or(position);
                    tag_choice(&mut out[choice_starts[position]..], from, position, width);
                    continue;
                }
                number += 1;
                let choice = &choices[index];
                let is_current = index == *current;
                let show_current = is_current && name_width >= 2;
                let budget = name_width.saturating_sub(if show_current { 2 } else { 0 });
                let label = if budget == 0 { String::new() } else { super::truncate_width(&choice.label, budget) };
                let mut used = bun_width::width(label.as_str());
                let mut spans = vec![
                    Span::raw("  "),
                    Span::styled(
                        if focused { "❯" } else { " " },
                        if focused { pointer_style } else { plain },
                    ),
                    Span::raw(" "),
                    Span::styled(format!("{:<index_width$}", format!("{number}.")), dim),
                    Span::styled(
                        label,
                        if disabled.get(index).copied().unwrap_or(false) { dim } else if is_current { success } else if focused { pointer_style }
                        else if choice.accent.as_deref().is_some_and(|name| choice.label.contains(name)) { Style::default().fg(ctx.theme.accent) }
                        else { plain },
                    ),
                ];
                if show_current {
                    spans.push(Span::raw(" "));
                    spans.push(Span::styled("✔", success));
                    used += 2;
                }
                spans.push(Span::raw(" ".repeat(name_width - used)));
                spans.push(Span::raw("  "));
                let desc_style = dim;
                let accent_style = Style::default().fg(ctx.theme.accent);
                let shown = choice.desc.as_deref().map(|text| if narrow { text.split(" \u{b7} ").next().unwrap_or("") } else { text });
                if let Some(text) = shown {
                    let lines = model_description_lines(
                        text, width.saturating_sub(desc_col + 1),
                        choice.accent.as_deref(), desc_style, accent_style,
                    );
                    for (row, line) in lines.into_iter().enumerate() {
                        let prefix = if row == 0 {
                            spans.clone()
                        } else {
                            vec![Span::raw(" ".repeat(desc_col))]
                        };
                        out.push(Line::from(
                            prefix
                                .into_iter()
                                .chain(line.spans)
                                .collect::<Vec<_>>(),
                        ));
                    }
                } else {
                    out.push(Line::from(spans));
                }
                let from = rows.iter().position(|&index| index == dialog.sel).unwrap_or(position);
                tag_choice(&mut out[choice_starts[position]..], from, position, width);
            }
            let fast_on = crate::fast_mode::session_on();
            let fast_note = crate::fast_mode::available() && (fast_on || crate::fast_mode::allowed() && !crate::fast_mode::cooling_down());
            if !choice_starts.is_empty() {
                let field_rows = if searchable { 4 } else { 0 };
                let fast_rows = if fast_note { 3 } else { 0 };
                let cap = if dialog.more_models { usize::MAX } else { 10 };
                let viewport = if fullscreen { ctx.height.saturating_sub(3) } else { ctx.height };
                let count = (viewport.saturating_sub(14 + field_rows + fast_rows) / 2).min(cap).max(2).min(rows.len());
                choice_starts.push(out.len());
                let selected = rows.iter().position(|&index| index == dialog.sel).unwrap_or(0);
                let (first, last) = model_window(selected, rows.len(), count, dialog.window.get());
                dialog.window.set(Some(first));
                if first > 0 || last < rows.len() {
                    let visible = out[choice_starts[first]..choice_starts[last]].to_vec();
                    out.truncate(choices_start);
                    let more = |arrow: &str, count: usize| Line::from(vec![Span::raw("    "), Span::styled(format!("{arrow} {count} more"), dim)]);
                    if first > 0 {
                        if searchable {
                            out.push(more("↑", first));
                        } else if let Some(row) = choices_start.checked_sub(1) {
                            out[row] = more("↑", first);
                        }
                    }
                    out.extend(visible);
                    if last < rows.len() {
                        out.push(more("↓", rows.len() - last));
                    }
                    if last == rows.len() || (searchable && first == 0) {
                        out.push(Line::default());
                    }
                }
            }
            out.push(Line::default());
            if narrow {
                let rest = choices
                    .get(dialog.sel)
                    .filter(|_| rows.contains(&dialog.sel))
                    .and_then(|choice| choice.desc.as_deref())
                    .map(|text| text.split(" \u{b7} ").skip(1).collect::<Vec<_>>().join(" \u{b7} "))
                    .unwrap_or_default();
                if !rest.is_empty() {
                    for line in wrap_under_styled(&rest, width.saturating_sub(if fullscreen { 5 } else { 3 })) {
                        out.push(dim_text(line));
                    }
                }
                out.push(Line::default());
            }
            let focused_model = models.get(dialog.sel).map(String::as_str).unwrap_or("");
            let focused_label = choices
                .get(dialog.sel)
                .map(|choice| choice.label.as_str())
                .unwrap_or("");
            let level = effort.as_str();
            let focus = dialog.sel < choices.len() && rows.contains(&dialog.sel);
            let typing = dialog.searching && !dialog.input.is_empty();
            let text_cap = width.saturating_sub(if fullscreen { 5 } else { 3 });
            let glyph_lines = |glyph: &str, glyph_style: Style, rest: Vec<Span<'static>>| -> Vec<Line<'static>> {
                let text: String = std::iter::once(glyph).chain(rest.iter().map(|span| span.content.as_ref())).collect();
                let wrapped = wrap_under(&text, text_cap);
                if wrapped.len() <= 1 {
                    let mut spans = vec![Span::raw("  "), Span::styled(glyph.to_string(), glyph_style)];
                    spans.extend(rest);
                    return vec![Line::from(spans)];
                }
                wrapped
                    .into_iter()
                    .enumerate()
                    .map(|(row, line)| match line.strip_prefix(glyph).filter(|_| row == 0) {
                        Some(after) => Line::from(vec![Span::raw("  "), Span::styled(glyph.to_string(), glyph_style), Span::styled(after.to_string(), dim)]),
                        None => dim_text(line),
                    })
                    .collect()
            };
            if !focus {
            } else if crate::model::supports_effort(focused_model) {
                let name = EFFORT_LEVELS
                    .iter()
                    .find(|(id, _)| *id == level)
                    .map(|(_, name)| *name)
                    .unwrap_or("Medium");
                let default = if level == crate::model::default_effort(focused_model) {
                    " (default)"
                } else {
                    ""
                };
                out.extend(glyph_lines(
                    effort_glyph(level),
                    Style::default().fg(ctx.theme.accent),
                    vec![
                        Span::styled(format!(" {name} effort{default}"), dim),
                        Span::styled(if typing { "" } else { " ←/→ to adjust" }, dim),
                    ],
                ));
                if level == "max" {
                    for line in wrap_under_styled(
                        "May use excessive tokens resulting in long response times or overthinking. Use sparingly for the hardest tasks.",
                        text_cap,
                    ) {
                        out.push(dim_text(line));
                    }
                }
            } else {
                let suffix = if focused_label.is_empty() {
                    String::new()
                } else {
                    format!(" for {focused_label}")
                };
                out.extend(glyph_lines(
                    effort_glyph(""),
                    Style::default().fg(ctx.theme.subtle),
                    vec![Span::styled(format!(" Effort not supported{suffix}"), dim)],
                ));
            }
            if focus {
                out.push(Line::default());
            }
            if fast_note {
                let bold = dim.add_modifier(ratatui::style::Modifier::BOLD);
                let spans = if fast_on {
                    vec![Span::raw("  "), Span::styled("Fast mode is on (/fast). Switching models can turn it off.", dim)]
                } else {
                    vec![
                        Span::raw("  "),
                        Span::styled("Use ", dim),
                        Span::styled("/fast", bold),
                        Span::styled(format!(" to turn on fast mode ({}).", crate::fast_mode::session_label()), dim),
                    ]
                };
                out.push(Line::from(spans));
                out.push(Line::default());
            }
            let footer_text = if standalone && typing {
                String::new()
            } else if standalone {
                let mut hints = vec!["\u{2191}/\u{2193} to navigate".to_string()];
                if !dialog.searching && focus && !disabled.get(dialog.sel).copied().unwrap_or(false) {
                    hints.push(keybindings::key_hint("s", "use this session only"));
                }
                if !dialog.searching && searchable {
                    hints.push(keybindings::key_hint("/", "search"));
                }
                let enter = match (dialog.on_more_models(), dialog.more_models) {
                    (true, true) => "collapse",
                    (true, false) => "expand",
                    _ => "save",
                };
                hints.push(keybindings::key_hint("enter", enter));
                hints.push(keybindings::hint("select:cancel", "Select", "Esc", "cancel"));
                if bun_width::width(keybindings::byline(&hints).as_str()) >= text_cap {
                    hints.remove(0);
                }
                keybindings::byline(&hints)
            } else {
                confirm_or("Confirmation", "cancel")
            };
            let footer_text = if footer_text.is_empty() {
                footer_text
            } else {
                dialog_guide::guide(footer_text, Escape::Cancel)
            };
            // The guide wraps two columns in, in both renderers.
            for line in wrap_under(&footer_text, text_cap) {
                out.push(footer(&line));
            }
        }
        DialogSpec::Language {
            title,
            placeholder,
            hint,
        } => {
            let field = dialog.id == "language";
            if field {
                out.push(Line::from(vec![Span::raw("  "), Span::styled(title.clone(), title_style)]));
                out.push(Line::default());
                out.push(Line::from(vec![Span::raw("  "), Span::raw("Response and voice language")]));
            } else {
                out.push(Line::from(vec![Span::raw("  "), Span::raw(title.clone())]));
                out.push(Line::default());
            }
            let mut spans = if field {
                vec![Span::raw("  "), Span::styled(">", dim), Span::raw(" ")]
            } else {
                vec![Span::raw("  "), Span::styled("❯ ", Style::default())]
            };
            if dialog.input.is_empty() {
                let mut chars = placeholder.chars();
                if let Some(first) = chars.next() {
                    spans.push(Span::styled(
                        first.to_string(),
                        Style::default().add_modifier(Modifier::REVERSED),
                    ));
                    spans.push(Span::styled(
                        chars.collect::<String>(),
                        Style::default().add_modifier(Modifier::DIM),
                    ));
                }
            } else {
                let before = &dialog.input[..dialog.input_cursor];
                let after = &dialog.input[dialog.input_cursor..];
                spans.push(Span::raw(before.to_string()));
                if let Some(ch) = after.chars().next() {
                    spans.push(Span::styled(
                        ch.to_string(),
                        Style::default().add_modifier(Modifier::REVERSED),
                    ));
                    spans.push(Span::raw(after[ch.len_utf8()..].to_string()));
                } else {
                    spans.push(Span::styled(
                        " ",
                        Style::default().add_modifier(Modifier::REVERSED),
                    ));
                }
            }
            out.push(Line::from(spans));
            if field {
                out.push(dim_text(hint.clone()));
                out.push(Line::default());
                out.push(footer(&dialog_guide::guide(
                    keybindings::byline(&[keybindings::key_hint("enter", "save"), keybindings::hint("confirm:no", "Confirmation", "Esc", "go back")]),
                    Escape::Named("go back"),
                )));
            } else {
                out.push(Line::default());
                out.push(dim_text(hint.clone()));
                out.push(footer(&dialog_guide::guide(confirm_or("Settings", "cancel"), Escape::Cancel)));
            }
        }
        DialogSpec::Theme { choices, current, help } => {
            let preview_theme = preview_theme_name(dialog).unwrap_or("dark");
            let preview = Theme::for_name(preview_theme);
            let pointer_style = Style::default().fg(preview.suggestion);
            out.push(Line::from(vec![
                Span::raw("  "),
                Span::styled("Theme", bold()),
            ]));
            for line in wrap_under_styled(
                "Choose the text style that looks best with your terminal",
                width.saturating_sub(if fullscreen { 5 } else { 3 }),
            ) {
                out.push(Line::from(vec![Span::raw("  "), Span::styled(line, dim)]));
            }
            out.push(Line::default());
            if !help.is_empty() {
                for line in wrap_under_styled(help, width.saturating_sub(if fullscreen { 5 } else { 3 })) {
                    out.push(Line::from(vec![Span::raw("  "), Span::styled(line, dim)]));
                }
                out.push(Line::default());
            }
            if dialog.reads_as_list() {
                let options = choices.iter().enumerate().map(|(index, choice)| read_item(index + 1, (index == *current).then_some("current:"), &choice.label, choice.desc.as_deref(), None)).collect();
                for line in reader_lines(options, &dialog.reader, false) {
                    out.extend(wrap_under(&line, width.saturating_sub(3)).into_iter().map(|line| Line::from(vec![Span::raw("  "), Span::raw(line)])));
                }
            } else {
            // `meta`: a custom theme's origin in a dim column after the
            // widest such label.
            let label_column = choices
                .iter()
                .filter(|choice| choice.desc.is_some())
                .map(|choice| bun_width::width(&choice.label))
                .max()
                .unwrap_or(0)
                .min(50);
            let check = Style::default().fg(preview.success);
            let room = ctx.height.saturating_sub(17).max(1);
            let visible = room.min(7.max(ctx.height / 2));
            let window = list_window(dialog.sel, choices.len(), visible, dialog.window.get());
            dialog.window.set(Some(window.start));
            let (start, rows) = (window.start, window.end - window.start);
            let more = preview.dim_style();
            let edge = |down: bool| {
                let (first, back, steps) = if down {
                    let target = dialog.sel.max(choices.len().saturating_sub(rows));
                    (KeyCode::End, KeyCode::Up, choices.len().saturating_sub(1 + target))
                } else {
                    (KeyCode::Home, KeyCode::Down, dialog.sel.min(rows.saturating_sub(1)))
                };
                let mut keys = super::hit::presses(first, 1);
                keys.extend(super::hit::presses(back, steps));
                super::hit::mark(super::hit::Target::button(keys))
            };
            if start > 0 {
                out.push(Line::from(vec![
                    Span::raw("    "),
                    Span::styled(format!("↑ {start} more"), more.patch(edge(false))),
                ]));
            }
            for (index, choice) in choices.iter().enumerate().skip(start).take(rows) {
                let focused = index == dialog.sel;
                let is_current = index == *current;
                let mut row = vec![
                    Span::raw("  "),
                    Span::styled(
                        if focused { "❯" } else { " " },
                        if focused { pointer_style } else { plain },
                    ),
                    Span::raw(" "),
                    Span::styled(if is_current { "✔" } else { " " }, if is_current { check } else { plain }),
                    Span::raw(" "),
                    Span::styled(
                        choice.label.clone(),
                        if focused { pointer_style } else { plain },
                    ),
                ];
                if let Some(origin) = &choice.desc {
                    let pad = label_column.saturating_sub(bun_width::width(&choice.label));
                    row.push(Span::raw(" ".repeat(pad + 3)));
                    row.push(Span::styled(origin.clone(), dim));
                }
                out.push(Line::from(row));
                let at = out.len() - 1;
                tag_choice(&mut out[at..], dialog.sel, index, width);
            }
            for _ in 0..window.spare {
                out.push(Line::default());
            }
            if start + rows < choices.len() {
                out.push(Line::from(vec![
                    Span::raw("    "),
                    Span::styled(format!("↓ {} more", choices.len() - start - rows), more.patch(edge(true))),
                ]));
            }
            }
            out.push(Line::default());
            let mut sample = super::theme_preview_lines(preview_theme, width as u16 + 2, ctx.syntax);
            for line in &mut sample {
                for span in &mut line.spans {
                    if span.content.starts_with('╌') {
                        span.content = "╌".repeat(width.saturating_sub(4)).into();
                    }
                }
            }
            out.extend(sample);
            out.push(Line::default());
            let mut inside = vec![super::hints::list_declaration(choices.len(), true, &[])];
            let editable = choices.get(dialog.sel).is_some_and(|choice| choice.id.starts_with(crate::theme_custom::PREFIX))
                && choices.iter().any(|choice| choice.id.is_empty());
            if editable {
                inside.insert(0, super::hints::Declaration::inside(vec![super::hints::Hint::action("theme:editCustom", "ThemePicker", Some("edit"))]));
            }
            let (escape, verb) = if standalone { (Escape::Cancel, None) } else { (Escape::Named("go back"), Some("go back")) };
            let hints = super::hints::dialog_row(&inside, Vec::new(), None, verb, Some(width.saturating_sub(if fullscreen { 6 } else { 4 })));
            out.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(dialog_guide::guide(hints, escape), preview.dim_style()),
            ]));
        }
        DialogSpec::Info { title, body, note } => {
            out.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(title.clone(), title_style),
            ]));
            out.push(Line::default());
            for line in wrap_under(body, width.saturating_sub(if fullscreen { 5 } else { 3 })) {
                out.push(Line::from(vec![Span::raw("  "), Span::raw(line)]));
            }
            out.push(Line::default());
            for line in wrap_under(note, width.saturating_sub(if fullscreen { 5 } else { 3 })) {
                out.push(dim_text(line));
            }
            out.push(Line::default());
            out.push(footer(&dialog_guide::guide(keybindings::hint("confirm:no", "Confirmation", "Esc", "go back"), Escape::Named("go back"))));
        }
        DialogSpec::Form { title, rows } => {
            out.push(Line::from(vec![Span::raw("  "), Span::styled(title.clone(), title_style)]));
            out.push(Line::default());
            let fields: Vec<&SettingRow> = rows.iter().collect();
            if dialog.reads_as_list() {
                let options = fields.iter().enumerate().map(|(index, row)| read_item(index + 1, None, &row.label, Some(&spoken_value(row)), row.desc.as_deref())).collect();
                for line in reader_lines(options, &dialog.reader, false) {
                    out.extend(wrap_under(&line, width.saturating_sub(3)).into_iter().map(|line| Line::from(vec![Span::raw("  "), Span::raw(line)])));
                }
            }
            let shown = if dialog.reads_as_list() { 0 } else { fields.len() };
            let list_width = width.saturating_sub(2);
            let label_col = value_column(&fields, list_width).saturating_sub(6);
            for (index, row) in fields.iter().enumerate().take(shown) {
                out.extend(field_lines(row, list_width, label_col, index == dialog.sel, true, ctx.theme));
            }
            let focused = fields.get(dialog.sel).filter(|row| !row.disabled).map(|row| row.kind.clone());
            out.push(Line::default());
            let hints = super::config_panel::hint_line(&super::config_panel::Hints {
                search: false,
                query_empty: true,
                tabs: false,
                field: focused,
                back: true,
                at_end: false,
                searchable: false,
                width: width.saturating_sub(4),
            });
            out.push(footer(&dialog_guide::guide(hints, Escape::Named("go back"))));
        }
    }
    out
}

fn tag_choice(rows: &mut [Line<'static>], from: usize, to: usize, width: usize) {
    let (code, count) = if to >= from { (KeyCode::Down, to - from) } else { (KeyCode::Up, from - to) };
    let mut keys = super::hit::presses(code, count);
    keys.push(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    super::hit::tag_rows(rows, &super::hit::Target::option("panel", keys), 2, width.saturating_sub(2));
}

fn confirm_or(context: &str, cancel: &str) -> String {
    keybindings::byline(&[keybindings::key_hint("enter", "confirm"), keybindings::hint("confirm:no", context, "Esc", cancel)])
}

const STYLE_META_NAME: usize = 24;
const STYLE_META_COLUMNS: usize = 60;

struct StyleColumns {
    icon: bool,
    room: usize,
    name: usize,
    facts: usize,
    compact: bool,
}

impl StyleColumns {
    fn new(choices: &[Choice], current: usize, list_width: usize) -> StyleColumns {
        let compact = list_width >= STYLE_META_COLUMNS && !screen_reader_mode();
        let icon = current < choices.len();
        let room = list_width.saturating_sub(2);
        let mut name = 0;
        let mut widest = 0;
        for choice in choices.iter().filter(|choice| compact && Self::meta(choice).is_some_and(|fact| !fact.is_empty())) {
            name = name.max(bun_width::width(choice.label.as_str()));
            widest = widest.max(choice.desc.as_deref().map_or(0, bun_width::width));
        }
        let name = name.min(50) as isize;
        let widest = widest as isize;
        let lane = room as isize - if icon { 2 } else { 0 } - 3;
        let spare = lane - name.min(((lane + 1) / 2).max(lane - widest));
        let facts = if name + widest > lane && lane < 12 { 0 } else { widest.min(spare).max(0) };
        let name = name.min(lane - facts).max(0);
        StyleColumns { icon, room, name: name as usize, facts: facts as usize, compact }
    }

    fn meta(choice: &Choice) -> Option<&str> {
        (bun_width::width(choice.label.as_str()) <= STYLE_META_NAME).then(|| choice.desc.as_deref().unwrap_or(""))
    }

    fn cells(&self, choice: &Choice) -> (String, Option<String>, Option<String>) {
        let cut = |text: &str, max: usize| if max == 0 { String::new() } else { super::truncate_width(text, max) };
        let whole = self.room.saturating_sub(if self.icon { 2 } else { 0 });
        match Self::meta(choice).filter(|_| self.compact) {
            Some(fact) if !fact.is_empty() && self.facts > 0 => (cut(&choice.label, self.name), Some(cut(fact, self.facts)), None),
            Some(_) => (cut(&choice.label, whole), None, None),
            None => (cut(&choice.label, whole), None, choice.desc.as_deref().filter(|text| !text.is_empty()).map(|text| cut(text, whole))),
        }
    }
}

fn model_window(cursor: usize, len: usize, count: usize, previous: Option<usize>) -> (usize, usize) {
    let count = count.clamp(1, len.max(1));
    let end_at = |cursor: usize| (cursor + 1).min(len);
    let start = match previous {
        Some(from) if cursor >= from && cursor < (from + count).min(len) => from,
        Some(from) if cursor < from => cursor,
        Some(_) => end_at(cursor).saturating_sub(count),
        None if cursor >= count => end_at(cursor).saturating_sub(count),
        None => 0,
    };
    let start = start.min(len.saturating_sub(count));
    (start, (start + count).min(len))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ListWindow {
    start: usize,
    end: usize,
    spare: usize,
}

fn list_window(cursor: usize, len: usize, visible: usize, previous: Option<usize>) -> ListWindow {
    let visible = visible.max(1);
    if len <= visible {
        return ListWindow { start: 0, end: len, spare: 0 };
    }
    let markers = usize::from(visible >= 3);
    let span = visible;
    let cursor = cursor.min(len - 1);
    let valid = |start: usize| !(start > 0 && start <= markers);
    let marker_lines = |start: usize, end: usize| usize::from(start > 0) * markers + usize::from(end < len) * markers;
    let end_of = |start: usize| {
        (start + 1..=(start + span).min(len)).rev().find(|&end| end - start + marker_lines(start, end) <= span).unwrap_or((start + 1).min(len))
    };
    let next = |start: usize| {
        let mut at = start + 1;
        while at < len && !valid(at) {
            at += 1;
        }
        at.min(len)
    };
    let last = (0..len).rev().find(|&start| valid(start) && end_of(start) < len).map_or(0, next);
    let mut latest = cursor.min(last);
    while !valid(latest) {
        latest -= 1;
    }
    let mut earliest = latest.min((cursor + 1).saturating_sub(span));
    while earliest < latest && (!valid(earliest) || end_of(earliest) < cursor + 1) {
        earliest += 1;
    }
    let mut start = previous.unwrap_or(earliest).clamp(earliest.min(latest), latest);
    while !valid(start) {
        start -= 1;
    }
    let end = end_of(start);
    ListWindow { start, end, spare: span - marker_lines(start, end) - (end - start) }
}

pub fn theme_picker_lines(
    choices: &[Choice],
    sel: usize,
    current: usize,
    help: &str,
    window: &std::cell::Cell<Option<usize>>,
    reader: &ReaderEntry,
    ctx: &Ctx,
) -> Vec<Line<'static>> {
    let dialog = DialogState {
        id: "theme".into(),
        spec: DialogSpec::Theme { choices: choices.to_vec(), current, help: help.to_string() },
        sel,
        input: String::new(),
        input_cursor: 0,
        effort_changed: false,
        input_kill: String::new(),
        searching: false,
        window: std::cell::Cell::new(window.get()),
        more_models: false,
        reader: reader.clone(),
    };
    let mut out = vec![Line::from("─".repeat(ctx.width))];
    out.extend(dialog_lines(&dialog, ctx, true, false));
    window.set(dialog.window.get());
    out
}

pub fn lines(state: &PanelState, ctx: &Ctx) -> Vec<Line<'static>> {
    lines_with_cursor(state, ctx).0
}

fn lines_with_cursor(state: &PanelState, ctx: &Ctx) -> (Vec<Line<'static>>, Option<(usize, usize)>) {
    let dim = ctx.theme.dim_style();
    let mut out = vec![rule(ctx)];
    if let Some(dialog) = &state.dialog {
        let plain_title = dialog.is_enum_picker() || matches!(dialog.spec, DialogSpec::Theme { .. });
        if !state.standalone && !plain_title {
            out[0] = Line::from(Span::styled("─".repeat(ctx.width), Style::default().fg(ctx.theme.suggestion)));
        }
        out.extend(dialog_lines(dialog, ctx, state.standalone, false));
        return (out, None);
    }
    let mut cursor = None;
    let tabs = tab_bar(state, ctx, &mut cursor);
    if let Some((row, _)) = &mut cursor {
        *row += out.len();
    }
    out.extend(tabs);
    match state.tab {
        Tab::Status => {
            out.push(Line::default());
            out.extend(status_lines(ctx));
            out.push(Line::default());
            out.push(Line::from(vec![Span::raw("  "), Span::styled(TAB_KEYS_FOOTER, dim)]));
        }
        Tab::Usage => {
            out.push(Line::default());
            let view = super::usage_tab::View {
                width: ctx.width,
                theme: ctx.theme,
                theme_name: ctx.theme_name,
                fullscreen: ctx.fullscreen,
                opened_for_cost: state.opened_for_cost,
                model: ctx.model,
                cwd: ctx.cwd,
                screen_reader: crate::terminal_setup::screen_reader(),
            };
            out.extend(super::usage_tab::lines(&state.limits, &view, usage_lines(ctx)));
            out.push(Line::default());
            let mut declared = vec![super::hints::Hint { on: vec!["left".into(), "right".into()], hint: Some("switch".into()), ..Default::default() }];
            declared.extend(state.limits.hints());
            let footer = super::hints::row(&[super::hints::Declaration::inside(declared)], None, None, Some("close"), Some(ctx.width.saturating_sub(2))).text;
            out.push(Line::from(vec![Span::raw("  "), Span::styled(footer, dim)]));
        }
        Tab::Stats => {
            out.push(Line::default());
            out.extend(state.stats.get_or_init(super::stats_tab::StatsView::open).lines(ctx.width, ctx.height, state.focus == Focus::Tabs, ctx.theme));
        }
        Tab::Config => {
            let mut config_cursor = None;
            let config = config_lines(state, ctx, &mut config_cursor);
            if let Some((row, column)) = config_cursor {
                cursor = Some((out.len() + row, column));
            }
            out.extend(config);
        }
    }
    (out, cursor)
}

pub fn fullscreen_frame(classic: Vec<Line<'static>>, term_width: usize, _theme: &Theme) -> Vec<Line<'static>> {
    let mut out = vec![Line::from("\u{2594}".repeat(term_width))];
    out.extend(classic.into_iter().skip(1));
    out
}

pub fn fullscreen_lines(state: &PanelState, ctx: &Ctx, term_width: usize) -> (Vec<Line<'static>>, Option<(usize, usize)>) {
    let Some(dialog) = &state.dialog else {
        let (lines, cursor) = lines_with_cursor(state, ctx);
        return (fullscreen_frame(lines, term_width, ctx.theme), cursor);
    };
    let mut out = vec![Line::from("\u{2594}".repeat(term_width))];
    out.extend(dialog_lines(dialog, ctx, state.standalone, true));
    if out.len() > ctx.height.saturating_sub(2) && !matches!(dialog.spec, DialogSpec::Model { .. }) {
        out.pop();
    }
    (out, None)
}
pub(super) fn fullscreen_cursor_position(
    lines: &[Line<'_>],
    (line, column): (usize, usize),
    width: u16,
    height: u16,
) -> Option<(usize, usize)> {
    use ratatui::widgets::{Paragraph, Widget, Wrap};
    let target = lines.get(line)?;
    if width == 0 || height == 0 {
        return None;
    }
    if lines.iter().take(line + 1).all(|line| {
        line.width() <= width as usize
            && (line.width() == 0 || line.spans.iter().any(|span| !span.content.trim().is_empty()))
    }) {
        return (line < height as usize && column < width as usize).then_some((line, column));
    }

    let preceding = lines[..line].iter().map(|line| {
        Paragraph::new(line.clone()).wrap(Wrap { trim: false }).line_count(width)
    }).sum::<usize>();
    if preceding >= height as usize {
        return None;
    }
    let mut cell = 0;
    let mut found = false;
    let graphemes = target.spans.iter().flat_map(|span| bun_width::graphemes::graphemes(&span.content)).filter(|grapheme| *grapheme != "\n");
    let spans = graphemes.map(|grapheme| {
        let cells = bun_width::width(grapheme);
        let marker = !found && cells > 0 && cell == column;
        found |= marker;
        cell += cells;
        Span::styled(
            grapheme,
            if marker { Style::default().add_modifier(Modifier::HIDDEN) } else { Style::default() },
        )
    }).collect::<Vec<_>>();
    if !found {
        return None;
    }
    let area = ratatui::layout::Rect::new(0, 0, width, height - preceding as u16);
    let mut buffer = ratatui::buffer::Buffer::empty(area);
    Paragraph::new(Line::from(spans)).wrap(Wrap { trim: false }).render(area, &mut buffer);
    for y in 0..area.height {
        for x in 0..area.width {
            if buffer[(x, y)].modifier.contains(Modifier::HIDDEN) {
                return Some((preceding + y as usize, x as usize));
            }
        }
    }
    None
}

#[cfg(test)]
mod cost_tests {
    use super::*;

    #[test]
    fn estimated_cost_carries_the_reference_notes() {
        assert_eq!(dollars(0.0), "$0.0000");
        assert_eq!(dollars(0.12345), "$0.1235");
        assert_eq!(dollars(1.236), "$1.24");
        assert_eq!(cost_with_notes(0.25, false, false), "$0.2500");
        assert_eq!(
            cost_with_notes(0.25, true, false),
            "$0.2500 (costs may be inaccurate due to usage of unknown models)"
        );
        assert_eq!(
            cost_with_notes(2.0, true, true),
            "$2.00 (costs may be inaccurate due to usage of unknown models; at your organization's configured rates)"
        );
        assert_eq!(cost_with_notes(2.0, false, true), "$2.00 (at your organization's configured rates)");
        assert!(!unknown_price(None, "claude-opus-4-1"));
        assert!(unknown_price(None, "my-gateway-model"));
    }
}

#[cfg(test)]
mod fullscreen_cursor_tests {
    use super::*;

    fn context<'a>(width: usize, theme: &'a Theme, usage: &'a Usage) -> Ctx<'a> {
        Ctx {
            width, height: 30, theme, model: "haiku", cwd: "",
            session_id: "", session_name: None, cloud_session_id: None, tmux_session: None,
            channels: Vec::new(), channels_feature: false, channels_blocked: false,
            auth_token: false, api_key_source: None, profile: None,
            base_url: String::new(), usage, cost: 0.0, wall_secs: 0,
            diags: Vec::new(), settings: Vec::new(), syntax: true, fullscreen: true,
            model_choice: None, auto_mode: false, theme_name: "dark",
        }
    }

    fn row(id: &'static str, label: &str) -> SettingRow {
        SettingRow {
            id: id.into(), label: label.into(), search: None, extra: Vec::new(), value: "false".into(),
            desc: None, disabled: false, kind: RowKind::Bool(false), dialog: None,
        }
    }

    #[test]
    fn narrow_config_preserves_long_names_and_the_following_row() {
        let first = row("long", "自動化long-setting-name-ends-here");
        let next = row("next", "next");
        let lines = field_lines(&first, 16, 32, true, true, &Theme::default());
        let layout = Layout::new(&[&first, &next], 16, 32, vec![vec![], vec![]]);
        assert_eq!(layout.starts[1], lines.len());
        let label: String = lines[..lines.len() - 1].iter().map(|line| line.spans.last().unwrap().content.as_ref()).collect();
        assert_eq!(label, first.label);
        assert!(lines.iter().all(|line| line.width() <= 16));
    }

    fn cell_at(lines: &[Line<'_>], (line, column): (usize, usize)) -> Option<(String, bool)> {
        let mut cell = 0;
        for span in &lines.get(line)?.spans {
            for grapheme in bun_width::graphemes::graphemes(&span.content) {
                if cell == column {
                    return Some((grapheme.to_string(), span.style.add_modifier.contains(Modifier::REVERSED)));
                }
                cell += bun_width::width(grapheme);
            }
        }
        None
    }

    #[test]
    fn classic_list_gives_rows_to_a_wrapped_footer() {
        let theme = Theme::for_name("dark");
        let usage = Usage::default();
        let mut ctx = context(40, &theme, &usage);
        ctx.height = 20;
        ctx.fullscreen = false;
        ctx.settings = (0..30).map(|n| row("compact", &format!("Setting {n}"))).collect();
        let text = |line: &Line<'_>| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>();
        let searching = config_lines(&PanelState::new(Tab::Config, Focus::Search), &ctx, &mut None);
        let listing = config_lines(&PanelState::new(Tab::Config, Focus::List), &ctx, &mut None);
        assert!(!searching.iter().any(|line| text(line).trim() == "to close"));
        assert!(listing.iter().any(|line| text(line).trim() == "to close"), "{:?}", listing.iter().map(text).collect::<Vec<_>>());
        assert_eq!(searching.len(), listing.len());
    }

    #[test]
    fn search_list_and_tabs_anchor_to_rendered_focus() {
        let theme = Theme::for_name("dark");
        let usage = Usage::default();
        let mut ctx = context(100, &theme, &usage);
        ctx.settings = vec![row("compact", "Auto-compact"), row("verbose", "Verbose output")];
        let mut state = PanelState::config("/config".into());
        let (lines, cursor) = fullscreen_lines(&state, &ctx, 100);
        assert_eq!(cursor, Some((3, 4)));
        assert_eq!(cell_at(&lines, cursor.unwrap()), Some(("S".to_string(), true)));

        state.filter = "verbose".into();
        state.filter_cursor = state.filter.len();
        let (lines, cursor) = fullscreen_lines(&state, &ctx, 100);
        assert_eq!(cursor, Some((3, 11)));
        assert_eq!(cell_at(&lines, cursor.unwrap()), Some((" ".to_string(), true)));
        state.focus = Focus::List;
        let (lines, cursor) = fullscreen_lines(&state, &ctx, 100);
        let (line, column) = cursor.unwrap();
        let text: String = lines[line].spans.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(text.chars().nth(column), Some('❯'));
        assert!(text.contains("Verbose output"));

        state.focus = Focus::Tabs;
        let (_, cursor) = fullscreen_lines(&state, &ctx, 100);
        assert_eq!(cursor, Some((1, 21)));
        state.tab = Tab::Status;
        let (lines, cursor) = fullscreen_lines(&state, &ctx, 100);
        assert_eq!(cursor, Some((1, 12)));
        let (line, column) = cursor.unwrap();
        let text: String = lines[line].spans.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(text.chars().nth(column), Some('S'));
    }

    #[test]
    fn search_text_finds_a_row_and_label_prefixes_lead() {
        let mut model = row("model", "Model");
        model.search = Some("effort");
        let mut theme = row("theme", "Theme");
        theme.search = Some("dark light");
        let rows = vec![row("verbose", "Verbose output"), model, theme, row("effortHint", "Show effort hint"), row("e", "Effort level")];
        let labels = |filter: &str| filtered(&rows, filter).iter().map(|row| row.label.clone()).collect::<Vec<_>>();
        assert_eq!(labels("effort"), ["Effort level", "Model", "Show effort hint"]);
        assert_eq!(labels("dark"), ["Theme"]);
        assert_eq!(labels("light"), ["Theme"]);
        assert!(labels("ansi").is_empty());
    }

    #[test]
    fn unicode_search_and_wrapped_tabs_use_cell_positions() {
        let theme = Theme::for_name("dark");
        let usage = Usage::default();
        let ctx = context(28, &theme, &usage);
        let mut state = PanelState::config("/config".into());
        state.filter = "é雪".into();
        state.filter_cursor = state.filter.len();
        let (lines, cursor) = fullscreen_lines(&state, &ctx, 28);
        let (line, column) = cursor.unwrap();
        let text: String = lines[line].spans.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(column, bun_width::width("  ⌕ é雪"));
        assert!(text.contains("é雪"));
        assert_eq!(cell_at(&lines, (line, column)), Some((" ".to_string(), true)));

        state.focus = Focus::Tabs;
        let (lines, cursor) = fullscreen_lines(&state, &ctx, 28);
        let (line, column) = cursor.unwrap();
        let text: String = lines[line].spans.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(text.chars().nth(column), Some('C'));
    }

    #[test]
    fn a_click_on_a_setting_row_moves_the_focus_onto_it() {
        use ratatui::buffer::Buffer;
        use ratatui::layout::Rect;
        use ratatui::widgets::{Paragraph, Widget};
        let theme = Theme::for_name("dark");
        let usage = Usage::default();
        let mut ctx = context(80, &theme, &usage);
        ctx.settings = vec![row("compact", "Auto-compact"), row("idle", "Idle compaction"), row("verbose", "Verbose output")];
        let click_on = |state: &PanelState, label: &str| {
            super::super::hit::begin(true);
            let (lines, _) = fullscreen_lines(state, &ctx, 80);
            let y = lines.iter().position(|line| line.to_string().contains(label)).expect("row drawn") as u16;
            let mut buffer = Buffer::empty(Rect::new(0, 0, 80, lines.len() as u16));
            Paragraph::new(lines).render(buffer.area, &mut buffer);
            super::super::hit::finish(&mut buffer, &theme, false);
            std::thread::sleep(std::time::Duration::from_millis(310));
            match super::super::hit::click(6, y, false) {
                super::super::hit::Click::Act(action) => action.keys(),
                other => panic!("the row takes the click: {other:?}"),
            }
        };
        let down = KeyEvent::new(KeyCode::Down, KeyModifiers::NONE);
        let mut state = PanelState::config("/config".into());
        assert!(state.focus == Focus::Search);
        assert_eq!(click_on(&state, "Idle compaction"), vec![down; 2]);
        state.focus = Focus::Tabs;
        assert_eq!(click_on(&state, "Verbose output"), vec![down; 4]);
        state.focus = Focus::List;
        let keys = click_on(&state, "Idle compaction");
        assert_eq!(keys.last(), Some(&KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
    }
    #[test]
    fn projected_cursor_tracks_wrapped_rendered_search_cells() {
        use ratatui::widgets::{Paragraph, Widget, Wrap};

        let theme = Theme::for_name("dark");
        let usage = Usage::default();
        for width in [18, 28] {
            let ctx = context(width, &theme, &usage);
            for (text, cursor, expected) in [
                ("verbose-verbose-verbose-verbose", 0, "v"),
                ("verbose-verbose-verbose-verbose", 31, " "),
                ("é雪-verbose-verbose-verbose", "é".len(), "雪"),
            ] {
                let mut state = PanelState::config("/config".into());
                state.filter = text.into();
                state.filter_cursor = cursor;
                let (lines, logical) = fullscreen_lines(&state, &ctx, width);
                let position = fullscreen_cursor_position(&lines, logical.unwrap(), width as u16, 28).unwrap();
                let area = ratatui::layout::Rect::new(0, 0, width as u16, 28);
                let mut buffer = ratatui::buffer::Buffer::empty(area);
                Paragraph::new(lines).wrap(Wrap { trim: false }).render(area, &mut buffer);
                let cell = &buffer[(position.1 as u16, position.0 as u16)];
                assert_eq!(cell.symbol(), expected);
                assert!(cell.modifier.contains(Modifier::REVERSED));
            }
        }
    }
}

#[cfg(test)]
mod picker_tests {
    use super::*;
    use ratatui::style::Color;

    fn model_picker_lines(width: usize, selected: usize) -> Vec<Line<'static>> {
        let choices = ["Default (recommended)", "Opus", "Fable", "Sonnet"]
            .into_iter()
            .enumerate()
            .map(|(index, label)| Choice {
                id: label.into(),
                label: label.into(),
                desc: (index == 2).then(|| {
                    "Fable 5.2 · Most capable for your hardest and longest-running tasks · $8/$40 per Mtok".into()
                }),
                accent: None,
            })
            .collect();
        let mut state = PanelState::dialog("model", DialogSpec::Model {
            title: "Select model".into(), desc: String::new(), choices, current: 0,
            effort: "medium".into(), models: vec!["haiku".into(); 4], disabled: vec![false; 4], overflow: vec![false; 4],
        });
        let dialog = state.dialog.as_mut().unwrap();
        dialog.sel = selected;
        let theme = Theme::for_name("dark");
        let usage = Usage::default();
        let ctx = Ctx {
            width, height: 80, theme: &theme, model: "haiku", cwd: "",
            session_id: "", session_name: None, cloud_session_id: None, tmux_session: None,
            channels: Vec::new(), channels_feature: false, channels_blocked: false,
            auth_token: false, api_key_source: None, profile: None,
            base_url: String::new(), usage: &usage, cost: 0.0, wall_secs: 0,
            diags: Vec::new(), settings: Vec::new(), syntax: true, fullscreen: true,
            model_choice: None, auto_mode: false, theme_name: "dark",
        };
        dialog_lines(dialog, &ctx, false, true)
    }

    #[test]
    fn model_picker_distinguishes_focused_and_current_labels() {
        let theme = Theme::for_name("dark");
        for width in [50, 60] {
            for selected in [0, 2] {
                let lines = model_picker_lines(width, selected);
                let row = |number: &str| {
                    lines.iter().find(|line| {
                        line.spans.iter().any(|span| span.content == number)
                    }).unwrap()
                };
                let current = row("1. ");
                let focused = row("3. ");
                assert_eq!(current.spans[4].style, Style::default().fg(theme.success));
                assert_eq!(
                    current.spans.iter().find(|span| span.content == "✔").unwrap().style,
                    Style::default().fg(theme.success),
                );
                assert_eq!(
                    focused.spans[4].style,
                    if selected == 2 { Style::default().fg(theme.suggestion) } else { Style::default() },
                );
                assert_eq!(row("2. ").spans[4].style, Style::default());
            }
        }
    }

    #[test]
    fn model_description_wrapping_retains_boundary_rows_and_breaks_long_words() {
        assert_eq!(
            wrap_model_description("hardest and longest-running tasks ·", 12),
            ["hardest and", "longest-ru", "nning tasks", "·"],
        );
        assert_eq!(
            wrap_model_description("hardest and longest-running tasks ·", 14),
            ["hardest and ", "longest-runni", "ng tasks ·"],
        );
        for cap in [9, 14, 40] {
            assert_eq!(
                wrap_model_description("one two three", cap),
                wrap_under_styled("one two three", cap),
            );
        }
        assert_eq!(
            wrap_model_description("Use the default model", 8),
            ["Use the", "", "default", "model"],
        );
        assert_eq!(
            wrap_model_description("Best for everyday, complex tasks", 8),
            ["Best ", "for eve", "ryday, ", "complex", "tasks"],
        );
        assert_eq!(
            wrap_model_description("Best for everyday, complex tasks", 10),
            ["Best for ", "everyday,", "complex ", "tasks"],
        );
        assert_eq!(wrap_model_description("", 12), [""]);
    }

    #[test]
    fn model_description_wrapping_counts_unicode_display_cells() {
        assert_eq!(wrap_model_description("界界界 a", 5), ["界界", "界 a"]);
        assert_eq!(wrap_model_description("界界 a", 6), ["界界 ", "a"]);
        assert_eq!(wrap_model_description("éééé", 4), ["ééé", "é"]);
        assert_eq!(
            wrap_model_description("e\u{301}e\u{301}e\u{301}", 3),
            ["e\u{301}e\u{301}", "e\u{301}"],
        );
    }

    #[test]
    fn model_description_accent_survives_wrapping_without_coloring_closing_punctuation() {
        let base = Style::default().fg(Color::DarkGray);
        let accent = Style::default().fg(Color::Cyan);
        let text = "(currently Opus 5.5) · $4/$20";
        let lines = model_description_lines(text, 18, Some("Opus 5.5"), base, accent);
        assert_eq!(lines, vec![
            Line::from(vec![
                Span::styled("(currently ", base),
                Span::styled("Opus ", accent),
            ]),
            Line::from(vec![
                Span::styled("5.5", accent),
                Span::styled(") · $4/$20", base),
            ]),
        ]);
        assert_eq!(lines.iter().map(Line::to_string).collect::<Vec<_>>(),
            ["(currently Opus ", "5.5) · $4/$20"]);
        assert_eq!(lines.iter().map(Line::width).collect::<Vec<_>>(), [16, 13]);
    }

    #[test]
    fn model_description_accent_keeps_unwrapped_absent_and_first_match_behavior() {
        let base = Style::default().fg(Color::DarkGray);
        let accent = Style::default().fg(Color::Cyan);
        let text = "(currently Opus 5.5) · $4/$20";
        assert_eq!(model_description_lines(text, 80, Some("Opus 5.5"), base, accent),
            vec![Line::from(vec![
                Span::styled("(currently ", base),
                Span::styled("Opus 5.5", accent),
                Span::styled(") · $4/$20", base),
            ])]);
        for missing in [None, Some("Haiku 5.5")] {
            assert_eq!(model_description_lines(text, 80, missing, base, accent),
                vec![Line::from(Span::styled(text, base))]);
            assert_eq!(model_description_lines(text, 18, missing, base, accent), vec![
                Line::from(Span::styled("(currently Opus ", base)),
                Line::from(Span::styled("5.5) · $4/$20", base)),
            ]);
        }
        assert_eq!(model_description_lines("Opus 5.5 Opus 5.5", 13, Some("Opus 5.5"), base, accent),
            vec![
                Line::from(vec![Span::styled("Opus 5.5", accent), Span::styled(" ", base)]),
                Line::from(Span::styled("Opus 5.5", base)),
            ]);
    }

    #[test]
    fn model_description_accent_maps_unicode_source_bytes_across_word_breaks() {
        let base = Style::default().fg(Color::DarkGray);
        let accent = Style::default().fg(Color::Cyan);
        assert_eq!(model_description_lines(
            "界 (currently Ópus 5.5) · $4/$20", 19, Some("Ópus 5.5"), base, accent,
        ), vec![
            Line::from(vec![
                Span::styled("界 (currently ", base),
                Span::styled("Ópus", accent),
            ]),
            Line::from(vec![
                Span::styled("5.5", accent),
                Span::styled(") · $4/$20", base),
            ]),
        ]);
        assert_eq!(model_description_lines(
            "e\u{301}e\u{301}e\u{301})", 3, Some("e\u{301}e\u{301}e\u{301}"), base, accent,
        ), vec![
            Line::from(Span::styled("e\u{301}e\u{301}", accent)),
            Line::from(vec![Span::styled("e\u{301}", accent), Span::styled(")", base)]),
        ]);
    }

    #[test]
    fn one_row_picker_keeps_wrapped_selection_visible() {
        let choices = ["first", "second", "third", "fourth"].into_iter().map(|label| Choice {
            id: label.into(), label: label.into(), desc: None, accent: None,
        }).collect();
        let mut state = PanelState::dialog("test", DialogSpec::Pick {
            title: "Choose".into(), desc: None, body: Vec::new(), choices, current: 0, footer: true,
        });
        let dialog = state.dialog.as_mut().unwrap();
        dialog.sel = 3;
        let theme = Theme::for_name("dark");
        let usage = Usage::default();
        let ctx = Ctx {
            width: 40, height: 14, theme: &theme, model: "haiku", cwd: "",
            session_id: "", session_name: None, cloud_session_id: None, tmux_session: None,
            channels: Vec::new(), channels_feature: false, channels_blocked: false,
            auth_token: false, api_key_source: None, profile: None,
            base_url: String::new(), usage: &usage, cost: 0.0, wall_secs: 0,
            diags: Vec::new(), settings: Vec::new(), syntax: true, fullscreen: true,
            model_choice: None, auto_mode: false, theme_name: "dark",
        };
        let lines = dialog_lines(dialog, &ctx, false, true);
        let rendered: Vec<String> = lines.iter().map(|line| {
            line.spans.iter().map(|span| span.content.as_ref()).collect()
        }).collect();
        assert!(rendered.iter().any(|line| line.contains("❯ 4. fourth")));
        assert!(!rendered.iter().any(|line| line.contains("3. third")));
    }

    #[test]
    fn styled_wrapping_retains_only_separator_cells() {
        let plain = wrap_under("one two three", 9);
        let styled = wrap_under_styled("one two three", 9);
        assert_eq!(plain, ["one two", "three"]);
        assert_eq!(styled, ["one two ", "three"]);
        assert_eq!(
            styled.iter().map(|line| line.trim_end()).collect::<Vec<_>>(),
            plain.iter().map(String::as_str).collect::<Vec<_>>(),
        );
        assert_eq!(wrap_under_styled("one two next", 8), ["one two", "next"]);
    }

    #[test]
    fn narrow_settings_leave_the_extra_label_column() {
        let row = SettingRow {
            id: "pluginInstructionFiles".into(),
            label: "Project instructions · cc-plugin-agents-md".into(),
            search: None,
            extra: Vec::new(),
            value: "claude-md".into(),
            desc: None,
            disabled: false,
            kind: RowKind::Link,
            dialog: None,
        };
        assert_eq!(value_column(&[&row], 58), 44);
    }

    #[test]
    fn language_kill_and_yank_restore_deleted_utf8() {
        let mut state = PanelState::dialog("language", DialogSpec::Language {
            title: String::new(),
            placeholder: String::new(),
            hint: String::new(),
        });
        let dialog = state.dialog.as_mut().unwrap();
        dialog.input = "Español".into();
        dialog.input_cursor = "Españ".len();
        assert_eq!(dialog_feedback(dialog), None);
        assert!(dialog.edit_input(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL)));
        assert_eq!(dialog.input, "ol");
        assert_eq!(dialog.input_cursor, 0);
        assert_eq!(dialog_feedback(dialog), Some("Ctrl+Y to paste deleted text"));
        assert!(dialog.edit_input(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL)));
        assert_eq!(dialog.input, "Español");
        assert_eq!(dialog.input_cursor, "Españ".len());
        assert!(dialog.edit_input(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL)));
        assert_eq!(dialog.input, "Españ");
        assert_eq!(dialog.input_kill, "ol");
        assert!(dialog.edit_input(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL)));
        assert_eq!(dialog.input, "Español");
    }

    fn many_models() -> PanelState {
        let mut choices = vec![Choice {
            id: String::new(),
            label: "Default (recommended)".into(),
            desc: Some("Opus 4.7 · $5/$25 per Mtok".into()),
            accent: None,
        }];
        choices.extend((1..30).map(|index| Choice {
            id: format!("claude-model-{index}-20250514"),
            label: format!("Model {index}"),
            desc: Some(format!("${index}/$40 per Mtok")),
            accent: None,
        }));
        PanelState::dialog("model", DialogSpec::Model {
            title: "Select model".into(), desc: String::new(), choices, current: 0,
            effort: "medium".into(), models: vec!["haiku".into(); 30], disabled: vec![false; 30], overflow: vec![false; 30],
        })
    }

    fn model_screen(dialog: &DialogState, width: u16) -> Vec<String> {
        dialog_screen(dialog, width, true)
    }

    fn dialog_screen(dialog: &DialogState, width: u16, standalone: bool) -> Vec<String> {
        use ratatui::widgets::{Paragraph, Widget};
        let theme = Theme::for_name("dark");
        let usage = Usage::default();
        let ctx = Ctx {
            width: width as usize, height: 80, theme: &theme, model: "haiku", cwd: "",
            session_id: "", session_name: None, cloud_session_id: None, tmux_session: None,
            channels: Vec::new(), channels_feature: false, channels_blocked: false,
            auth_token: false, api_key_source: None, profile: None,
            base_url: String::new(), usage: &usage, cost: 0.0, wall_secs: 0,
            diags: Vec::new(), settings: Vec::new(), syntax: true, fullscreen: false,
            model_choice: None, auto_mode: false, theme_name: "dark",
        };
        let lines = dialog_lines(dialog, &ctx, standalone, false);
        let area = ratatui::layout::Rect::new(0, 0, width, lines.len() as u16);
        let mut buffer = ratatui::buffer::Buffer::empty(area);
        Paragraph::new(lines).render(area, &mut buffer);
        (0..area.height)
            .map(|y| (0..area.width).map(|x| buffer[(x, y)].symbol()).collect::<String>().trim_end().to_string())
            .collect()
    }

    #[test]
    fn a_nested_dialog_title_takes_its_rules_colour_and_a_standalone_one_neither() {
        let theme = Theme::for_name("dark");
        let usage = Usage::default();
        let ctx = Ctx {
            width: 60, height: 80, theme: &theme, model: "haiku", cwd: "",
            session_id: "", session_name: None, cloud_session_id: None, tmux_session: None,
            channels: Vec::new(), channels_feature: false, channels_blocked: false,
            auth_token: false, api_key_source: None, profile: None,
            base_url: String::new(), usage: &usage, cost: 0.0, wall_secs: 0,
            diags: Vec::new(), settings: Vec::new(), syntax: true, fullscreen: false,
            model_choice: None, auto_mode: false, theme_name: "dark",
        };
        let mut state = output_styles();
        state.standalone = false;
        let nested = lines(&state, &ctx);
        assert_eq!(nested[0].spans[0].style.fg, Some(theme.suggestion));
        assert_eq!(nested[1].spans[1].content, "Output style");
        assert_eq!(nested[1].spans[1].style, Style::default().fg(theme.suggestion).add_modifier(Modifier::BOLD));
        state.standalone = true;
        let alone = lines(&state, &ctx);
        assert_eq!(alone[0].spans[0].style.fg, None);
        assert_eq!(alone[1].spans[1].style, Style::default().add_modifier(Modifier::BOLD));
    }

    fn output_styles() -> PanelState {
        let choice = |id: &str, label: &str, desc: &str| Choice { id: id.into(), label: label.into(), desc: Some(desc.into()), accent: None };
        PanelState::dialog("outputStyle", DialogSpec::Style {
            title: "Output style".into(),
            desc: "This changes how Claude Code communicates with you".into(),
            choices: vec![
                choice("default", "Default", "Claude completes coding tasks efficiently and provides concise responses"),
                choice("Explanatory", "Explanatory", "Claude explains its implementation choices and codebase patterns"),
                choice("Learning", "Learning", "Claude pauses and asks you to write small pieces of code for hands-on practice"),
                choice("mine", "A custom style with a long name", "Mine, from .claude/output-styles"),
            ],
            current: 0,
        })
    }

    #[test]
    fn the_output_style_list_carries_descriptions_in_its_rows_from_60_columns() {
        SCREEN_READER.with(|mode| mode.set(Some(false)));
        let state = output_styles();
        let dialog = state.dialog.as_ref().unwrap();
        let wide = dialog_screen(dialog, 80, false);
        assert_eq!(
            wide,
            [
                "  Output style",
                "  This changes how Claude Code communicates with you",
                "",
                "  \u{276f} \u{2714} Default       Claude completes coding tasks efficiently and provides co\u{2026}",
                "      Explanatory   Claude explains its implementation choices and codebase p\u{2026}",
                "      Learning      Claude pauses and asks you to write small pieces of code \u{2026}",
                "      A custom style with a long name",
                "      Mine, from .claude/output-styles",
                "",
                "  \u{2191}/\u{2193} to navigate \u{b7} enter to select \u{b7} esc to go back",
            ],
        );
        let narrow = dialog_screen(dialog, 63, false);
        assert_eq!(
            narrow[3..7],
            [
                "  \u{276f} \u{2714} Default",
                "      Claude completes coding tasks efficiently and provides\u{2026}",
                "      Explanatory",
                "      Claude explains its implementation choices and codebas\u{2026}",
            ],
        );
        SCREEN_READER.with(|mode| mode.set(None));
    }

    #[test]
    fn a_waiting_ctrl_c_says_what_the_second_press_does() {
        SCREEN_READER.with(|mode| mode.set(Some(false)));
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        let theme_list = PanelState::dialog("theme", DialogSpec::Theme {
            choices: ["dark", "light"].into_iter().map(|id| Choice { id: id.into(), label: id.into(), desc: None, accent: None }).collect(),
            current: 0,
            help: String::new(),
        });
        let theme_dialog = theme_list.dialog.as_ref().unwrap();
        let config = dialog_screen(theme_dialog, 80, false);
        assert_eq!(config[..3], ["  Theme", "  Choose the text style that looks best with your terminal", ""]);
        assert_eq!(config.last().unwrap(), "  \u{2191}/\u{2193} to navigate \u{b7} enter to select \u{b7} esc to go back");
        assert_eq!(dialog_screen(theme_dialog, 80, true).last().unwrap(), "  \u{2191}/\u{2193} to navigate \u{b7} enter to select \u{b7} esc to cancel");

        assert_eq!(dialog_guide::press(&ctrl_c, "settings"), Some(false));
        assert_eq!(dialog_screen(theme_dialog, 80, false).last().unwrap(), "  Press Ctrl-C again to go back");
        assert_eq!(dialog_screen(theme_dialog, 80, true).last().unwrap(), "  Press Ctrl-C again to cancel");
        let styles = output_styles();
        assert_eq!(dialog_screen(styles.dialog.as_ref().unwrap(), 80, false).last().unwrap(), "  Press Ctrl-C again to go back");
        assert_eq!(dialog_guide::press(&ctrl_c, "settings"), Some(true));
        assert_eq!(dialog_screen(styles.dialog.as_ref().unwrap(), 80, false).last().unwrap(), "  \u{2191}/\u{2193} to navigate \u{b7} enter to select \u{b7} esc to go back");
        SCREEN_READER.with(|mode| mode.set(None));
    }

    #[test]
    fn the_output_style_list_wraps_and_the_theme_list_clamps() {
        assert!(output_styles().dialog.unwrap().spec.wraps());
        assert!(!DialogSpec::Theme { choices: Vec::new(), current: 0, help: String::new() }.wraps());
    }

    #[test]
    fn a_screen_reader_reads_a_value_list_by_number() {
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let choices = ["12-hour", "24-hour"].into_iter().map(|label| Choice {
            id: label.into(), label: label.into(), desc: None, accent: None,
        }).collect();
        let mut state = PanelState::dialog("timeFormat", DialogSpec::Pick {
            title: "Time format".into(), desc: None, body: Vec::new(), choices, current: 1, footer: true,
        });
        let dialog = state.dialog.as_mut().unwrap();
        SCREEN_READER.with(|mode| mode.set(Some(true)));
        let screen = model_screen(dialog, 80);
        let prompt = "  Select with numbers [1-2]. Then Enter to submit or Escape to cancel:";
        let at = screen.iter().position(|row| row == "  1. 12-hour").expect("numbered rows");
        assert_eq!(screen[at + 1..at + 3], ["  2. (selected) 24-hour".to_string(), prompt.to_string()], "{screen:?}");
        assert_eq!(dialog.screen_reader_key(key(KeyCode::Down)), ReaderKey::Held);
        dialog.screen_reader_key(key(KeyCode::Char('x')));
        dialog.screen_reader_key(key(KeyCode::Char('1')));
        assert_eq!(dialog.screen_reader_key(key(KeyCode::Enter)), ReaderKey::Held);
        assert!(!model_screen(dialog, 80).iter().any(|row| row.contains("Nothing was chosen")));
        dialog.reader.refused_at = None;
        assert_eq!(dialog.screen_reader_key(key(KeyCode::Enter)), ReaderKey::Held);
        assert!(model_screen(dialog, 80).contains(&"  Nothing was chosen. Enter a number between 1 and 2.".to_string()));
        dialog.reader.refused_at = None;
        dialog.screen_reader_key(key(KeyCode::Char('9')));
        assert!(model_screen(dialog, 80).contains(&format!("{prompt} 9")));
        assert_eq!(dialog.screen_reader_key(key(KeyCode::Enter)), ReaderKey::Held);
        assert!(model_screen(dialog, 80).contains(&"  \"9\" isn't an option. Enter a number between 1 and 2.".to_string()));
        dialog.screen_reader_key(key(KeyCode::Char('1')));
        assert_eq!(dialog.screen_reader_key(key(KeyCode::Enter)), ReaderKey::Submit);
        assert_eq!(dialog.sel, 0);
        assert_eq!(dialog.screen_reader_key(key(KeyCode::Esc)), ReaderKey::Cancel);
        SCREEN_READER.with(|mode| mode.set(Some(false)));
        assert_eq!(dialog.screen_reader_key(key(KeyCode::Down)), ReaderKey::Pass);
        assert!(!model_screen(dialog, 80).iter().any(|row| row.contains("1. 12-hour")));
        SCREEN_READER.with(|mode| mode.set(None));
    }

    #[test]
    fn an_enum_picker_leads_the_current_option_with_its_check() {
        let choices = ["auto (400k tokens)", "100k tokens"].into_iter().map(|label| Choice {
            id: label.into(), label: label.into(), desc: None, accent: None,
        }).collect();
        SCREEN_READER.with(|mode| mode.set(Some(false)));
        let mut state = PanelState::dialog("autoCompactWindow", DialogSpec::Pick {
            title: "Auto-compact window".into(), desc: None, body: Vec::new(), choices, current: 0, footer: true,
        });
        let dialog = state.dialog.as_ref().unwrap();
        let screen = dialog_screen(dialog, 80, false);
        assert_eq!(screen[2..4], ["  \u{276f} \u{2714} auto (400k tokens)".to_string(), "      100k tokens".to_string()], "{screen:?}");
        let theme = Theme::for_name("dark");
        let usage = Usage::default();
        let ctx = Ctx {
            width: 80, height: 80, theme: &theme, model: "haiku", cwd: "",
            session_id: "", session_name: None, cloud_session_id: None, tmux_session: None,
            channels: Vec::new(), channels_feature: false, channels_blocked: false,
            auth_token: false, api_key_source: None, profile: None,
            base_url: String::new(), usage: &usage, cost: 0.0, wall_secs: 0,
            diags: Vec::new(), settings: Vec::new(), syntax: true, fullscreen: false,
            model_choice: None, auto_mode: false, theme_name: "dark",
        };
        let rows = dialog_lines(dialog, &ctx, false, false);
        assert_eq!(rows[0].spans[1].style, Style::default().add_modifier(Modifier::BOLD));
        assert_eq!(rows[2].spans[3].style.fg, Some(theme.success));
        assert_eq!(rows[2].spans[5].style.fg, Some(theme.suggestion));
        state.standalone = false;
        assert_eq!(lines(&state, &ctx)[0].spans[0].style.fg, None);
        SCREEN_READER.with(|mode| mode.set(None));
    }

    #[test]
    fn a_screen_reader_reads_the_style_theme_and_model_pickers_by_number() {
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let choice = |id: &str, label: &str, desc: Option<&str>| Choice { id: id.into(), label: label.into(), desc: desc.map(Into::into), accent: None };
        SCREEN_READER.with(|mode| mode.set(Some(true)));
        let mut state = PanelState::dialog("outputStyle", DialogSpec::Style {
            title: "Output style".into(),
            desc: "This changes how Claude Code communicates with you".into(),
            choices: vec![choice("default", "Default", Some("Concise")), choice("Explanatory", "Explanatory", Some("Explains"))],
            current: 0,
        });
        let dialog = state.dialog.as_mut().unwrap();
        let screen = model_screen(dialog, 80);
        let at = screen.iter().position(|row| row == "  1. current: Default. Concise").expect("numbered rows");
        assert_eq!(screen[at + 1..at + 3], ["  2. Explanatory. Explains".to_string(), "  Select with numbers [1-2]. Then Enter to submit:".to_string()], "{screen:?}");
        assert!(!screen.iter().any(|row| row.contains('\u{276f}')), "{screen:?}");
        dialog.screen_reader_key(key(KeyCode::Char('2')));
        assert_eq!(dialog.screen_reader_key(key(KeyCode::Enter)), ReaderKey::Submit);
        assert_eq!(dialog.sel, 1);
        let mut state = PanelState::dialog("theme", DialogSpec::Theme {
            choices: vec![choice("dark", "Dark mode", None), choice("light", "Light mode", None), choice("custom:mine", "Mine", Some("custom"))],
            current: 1,
            help: String::new(),
        });
        let dialog = state.dialog.as_mut().unwrap();
        let screen = model_screen(dialog, 80);
        let at = screen.iter().position(|row| row == "  1. Dark mode").expect("numbered rows");
        assert_eq!(
            screen[at + 1..at + 4],
            ["  2. current: Light mode".to_string(), "  3. Mine, custom".to_string(), "  Select with numbers [1-3]. Then Enter to submit:".to_string()],
            "{screen:?}"
        );
        let mut state = PanelState::dialog("model", DialogSpec::Model {
            title: "Select model".into(),
            desc: String::new(),
            choices: vec![
                choice("", "Default (recommended)", Some("Opus 4.7")),
                choice("sonnet", "Sonnet", Some("Balanced")),
                choice("haiku", "Haiku", Some("Fast")),
                choice("opus-old", "Opus 4", Some("Older")),
                choice("sonnet-old", "Sonnet 4", Some("Older")),
            ],
            current: 0,
            effort: "medium".into(),
            models: vec!["haiku".into(); 5],
            disabled: vec![false, false, true, false, false],
            overflow: vec![false, false, false, true, true],
        });
        let dialog = state.dialog.as_mut().unwrap();
        let screen = model_screen(dialog, 80);
        let at = screen.iter().position(|row| row == "  1. (selected) Default (recommended) \u{2014} Opus 4.7").expect("numbered rows");
        assert_eq!(
            screen[at + 1..at + 5],
            [
                "  2. Sonnet \u{2014} Balanced".to_string(),
                "  3. (disabled) Haiku \u{2014} Fast".to_string(),
                "  4. More models, collapsed".to_string(),
                "  Select with numbers [1-4]. Then Enter to submit or Escape to cancel:".to_string(),
            ],
            "{screen:?}"
        );
        dialog.screen_reader_key(key(KeyCode::Char('3')));
        assert_eq!(dialog.screen_reader_key(key(KeyCode::Enter)), ReaderKey::Held);
        assert!(model_screen(dialog, 80).contains(&"  Option 3 is disabled.".to_string()));
        assert_eq!(dialog.screen_reader_key(key(KeyCode::Right)), ReaderKey::Pass);
        dialog.screen_reader_key(key(KeyCode::Char('4')));
        assert_eq!(dialog.screen_reader_key(key(KeyCode::Enter)), ReaderKey::Submit);
        assert!(dialog.on_more_models());
        dialog.toggle_more_models();
        let screen = model_screen(dialog, 80);
        assert!(screen.contains(&"  4. More models, expanded".to_string()), "{screen:?}");
        assert!(screen.contains(&"  6. Sonnet 4 \u{2014} Older".to_string()), "{screen:?}");
        SCREEN_READER.with(|mode| mode.set(None));
    }

    #[test]
    fn a_narrow_form_stacks_every_value_under_its_label() {
        let row = |id: &'static str, label: &str, value: &str, kind: RowKind| SettingRow {
            id: id.into(), label: label.into(), search: None, extra: Vec::new(), value: value.into(),
            desc: None, disabled: false, kind, dialog: None,
        };
        let mut state = PanelState::dialog("agentsView", DialogSpec::Form {
            title: "Agents view".into(),
            rows: vec![
                row("notifyFinish", "Notify when Claude finishes", "", RowKind::Link),
                row("sound", "Play a sound", "off", RowKind::Bool(false)),
            ],
        });
        let dialog = state.dialog.as_mut().unwrap();
        let screen = model_screen(dialog, 40);
        let at = screen.iter().position(|row| row == "  \u{276f} Notify when Claude finishes").expect("form rows");
        assert_eq!(
            screen[at + 1..at + 4],
            ["      \u{203a}".to_string(), "    Play a sound".to_string(), "      off".to_string()],
            "{screen:?}"
        );
        let screen = model_screen(dialog, 80);
        assert!(screen.iter().any(|row| row.starts_with("  \u{276f} Notify when Claude finishes") && row.ends_with('\u{203a}')), "{screen:?}");
        assert!(screen.iter().any(|row| row.starts_with("    Play a sound") && row.ends_with("off")), "{screen:?}");
    }

    #[test]
    fn a_screen_reader_reads_a_forms_fields_by_number() {
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let row = |id: &'static str, label: &str, value: &str, kind: RowKind| SettingRow {
            id: id.into(), label: label.into(), search: None, extra: Vec::new(), value: value.into(),
            desc: None, disabled: false, kind, dialog: None,
        };
        let mut state = PanelState::dialog("agentsView", DialogSpec::Form {
            title: "Agents view".into(),
            rows: vec![
                row("notifyFinish", "Notify when Claude finishes", "", RowKind::Link),
                row("sound", "Play a sound", "off", RowKind::Bool(false)),
            ],
        });
        let dialog = state.dialog.as_mut().unwrap();
        SCREEN_READER.with(|mode| mode.set(Some(true)));
        let screen = model_screen(dialog, 80);
        assert!(screen.contains(&"  1. Notify when Claude finishes, opens".to_string()), "{screen:?}");
        assert!(screen.contains(&"  2. Play a sound, off".to_string()), "{screen:?}");
        assert!(screen.contains(&"  Select with numbers [1-2]. Then Enter to submit:".to_string()), "{screen:?}");
        assert_eq!(dialog.screen_reader_key(key(KeyCode::Down)), ReaderKey::Held);
        dialog.screen_reader_key(key(KeyCode::Char('2')));
        assert_eq!(dialog.screen_reader_key(key(KeyCode::Enter)), ReaderKey::Submit);
        SCREEN_READER.with(|mode| mode.set(None));
        assert_eq!(dialog.sel, 1);
    }

    #[test]
    fn model_search_matches_words_and_short_versions_without_prices_or_dates() {
        let state = many_models();
        let DialogSpec::Model { choices, .. } = &state.dialog.as_ref().unwrap().spec else { unreachable!() };
        assert_eq!(model_matches(choices, "model 4"), [4, 14, 24]);
        assert_eq!(model_matches(choices, "4.7"), [0]);
        assert_eq!(model_matches(choices, "20250514").len(), 29);
        assert_eq!(model_matches(choices, "MODEL-2-"), [2]);
        assert!(model_matches(choices, "zzz").is_empty());
    }

    #[test]
    fn model_search_field_filters_leaves_and_picks_by_filtered_position() {
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let mut state = many_models();
        let dialog = state.dialog.as_mut().unwrap();
        assert!(dialog.searching, "a searchable picker opens in its field");
        assert_eq!(dialog.model_search_key(key(KeyCode::Left), Some("modelPicker:decreaseEffort")), SearchKey::Pass);
        assert_eq!(dialog.model_search_key(key(KeyCode::Char('1')), None), SearchKey::Moved);
        assert_eq!(dialog.sel, 1);
        assert_eq!(dialog.model_search_key(key(KeyCode::Char('4')), None), SearchKey::Moved);
        assert_eq!((dialog.input.as_str(), dialog.sel), ("14", 14));
        assert_eq!(dialog.model_search_key(key(KeyCode::Left), Some("modelPicker:decreaseEffort")), SearchKey::Done);
        assert_eq!(dialog.input_cursor, 1);
        assert_eq!(dialog.model_search_key(key(KeyCode::Down), Some("select:next")), SearchKey::Done);
        assert!(!dialog.searching);
        assert_eq!(dialog.model_search_key(key(KeyCode::Up), Some("select:previous")), SearchKey::Done);
        assert!(dialog.searching);
        assert_eq!(dialog.model_search_key(key(KeyCode::Esc), Some("select:cancel")), SearchKey::Done);
        assert_eq!(dialog.input, "");
        assert_eq!(dialog.model_search_key(key(KeyCode::Esc), Some("select:cancel")), SearchKey::Cancel);
        for ch in "zzz".chars() {
            dialog.model_search_key(key(KeyCode::Char(ch)), None);
        }
        assert_eq!(dialog.model_search_key(key(KeyCode::Enter), Some("select:accept")), SearchKey::Done);
        assert!(dialog.searching);
        dialog.input = "model 4".into();
        dialog.input_cursor = dialog.input.len();
        assert_eq!(dialog.model_search_key(key(KeyCode::Enter), Some("select:accept")), SearchKey::Done);
        assert!(!dialog.searching);
        assert_eq!(dialog.model_search_key(key(KeyCode::Char('2')), None), SearchKey::Chosen);
        assert_eq!(dialog.sel, 14);
        assert_eq!(dialog.model_search_key(key(KeyCode::Char('9')), None), SearchKey::Done);
        dialog.input.clear();
        dialog.searching = true;
        assert_eq!(dialog.model_search_key(key(KeyCode::Enter), Some("select:accept")), SearchKey::Pick);
    }

    #[test]
    fn model_search_screen_shows_field_filtered_numbers_and_empty_message() {
        let mut state = many_models();
        let dialog = state.dialog.as_mut().unwrap();
        let screen = model_screen(dialog, 60);
        let field = screen.iter().position(|row| row == "  \u{2315} Search models\u{2026}").expect("search field");
        assert_eq!(screen[field - 1], "");
        assert!(screen[field + 1].starts_with("  ❯ 1.  Default (recommended)"), "{screen:?}");
        assert!(screen.iter().any(|row| row.trim() == "↓ 20 more"), "{screen:?}");
        dialog.sel = 29;
        let scrolled = model_screen(dialog, 60);
        assert!(scrolled.iter().any(|row| row.contains("30. Model 29")), "{scrolled:?}");
        dialog.sel = 0;
        let footer = screen.last().unwrap();
        assert!(footer.contains("to navigate") && footer.contains("to save") && !footer.contains("session only"), "{screen:?}");

        dialog.input = "model 4".into();
        dialog.input_cursor = dialog.input.len();
        dialog.sel = 14;
        let screen = model_screen(dialog, 60);
        let field = screen.iter().position(|row| row == "  \u{2315} model 4").expect("typed field");
        assert!(screen[field + 1].starts_with("    1. Model 4 "), "{screen:?}");
        assert!(screen[field + 2].starts_with("  ❯ 2. Model 14"), "{screen:?}");
        assert!(screen[field + 3].starts_with("    3. Model 24"), "{screen:?}");
        assert!(!screen.iter().any(|row| row.contains("4. ") || row.contains("to navigate")), "{screen:?}");

        dialog.searching = false;
        let screen = model_screen(dialog, 80);
        assert!(screen.iter().any(|row| row == "  \u{2315} model 4"));
        let footer = screen.last().unwrap();
        assert!(footer.contains("to use this session only · ") && footer.contains("to search"), "{screen:?}");

        dialog.input = "zzz".into();
        dialog.searching = true;
        let screen = model_screen(dialog, 60);
        let field = screen.iter().position(|row| row == "  \u{2315} zzz").expect("typed field");
        assert_eq!(screen[field + 1], "  No models match \"zzz\"");
        assert!(!screen.iter().any(|row| row.contains("ffort")), "{screen:?}");
    }

    #[test]
    fn model_picker_at_25_rows_has_no_search_field() {
        let mut state = many_models();
        let dialog = state.dialog.as_mut().unwrap();
        if let DialogSpec::Model { choices, .. } = &mut dialog.spec {
            choices.truncate(25);
        }
        assert!(!dialog.spec.searchable());
        dialog.searching = false;
        let screen = model_screen(dialog, 60);
        assert!(!screen.iter().any(|row| row.contains("Search models")));
        assert_eq!(dialog.model_search_key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE), None), SearchKey::Pass);
    }

    fn overflow_models(current: usize) -> PanelState {
        let choices = ["Default (recommended)", "A", "B", "C", "X", "Y", "Z"]
            .into_iter()
            .map(|label| Choice { id: label.into(), label: label.into(), desc: Some(format!("{label} row")), accent: None })
            .collect();
        PanelState::dialog("model", DialogSpec::Model {
            title: "Select model".into(), desc: String::new(), choices, current,
            effort: "medium".into(), models: vec!["haiku".into(); 7], disabled: vec![false; 7],
            overflow: [false, false, false, false, true, true, true].to_vec(),
        })
    }

    #[test]
    fn more_models_row_is_unnumbered_below_the_rest_and_opens_the_overflow_rows() {
        SCREEN_READER.with(|mode| mode.set(Some(false)));
        let mut state = overflow_models(0);
        let dialog = state.dialog.as_mut().unwrap();
        assert_eq!(dialog.model_rows(), [0, 1, 2, 3, 7]);
        let screen = model_screen(dialog, 80);
        let first = screen.iter().position(|row| row.starts_with("  ❯ 1. Default")).expect("first row");
        assert!(screen[first + 3].starts_with("    4. C "), "{screen:?}");
        assert_eq!(screen[first + 4], "    \u{25b8}  More models");
        assert!(!screen.iter().any(|row| row.contains(" X ")), "{screen:?}");
        dialog.model_step(false);
        assert!(dialog.on_more_models());
        assert_eq!(dialog.model_number(3), Some(3));
        assert_eq!(dialog.model_number(4), None);
        let screen = model_screen(dialog, 80);
        assert_eq!(screen[first + 4], "  ❯ \u{25b8}  More models");
        let footer = screen.last().unwrap();
        assert!(footer.contains("to expand") && !footer.contains("session only") && !screen.iter().any(|row| row.contains("effort")), "{screen:?}");
        dialog.toggle_more_models();
        assert!(dialog.on_more_models());
        assert_eq!(dialog.model_rows(), [0, 1, 2, 3, 7, 4, 5, 6]);
        assert_eq!(dialog.model_number(4), Some(4));
        let screen = model_screen(dialog, 80);
        assert_eq!(screen[first + 4], "  ❯ \u{25be}  More models");
        assert!(screen[first + 5].starts_with("    5. X "), "{screen:?}");
        assert!(screen[first + 7].starts_with("    7. Z "), "{screen:?}");
        assert!(screen.last().unwrap().contains("to collapse"), "{screen:?}");
        dialog.model_step(true);
        assert_eq!(dialog.sel, 4);
        SCREEN_READER.with(|mode| mode.set(Some(true)));
        dialog.sel = 7;
        dialog.toggle_more_models();
        assert_eq!((dialog.more_models, dialog.sel), (false, 0));
        assert!(model_screen(dialog, 80).iter().any(|row| row.ends_with("More models, collapsed")));
        SCREEN_READER.with(|mode| mode.set(None));
        let state = overflow_models(5);
        assert_eq!(state.dialog.as_ref().unwrap().model_rows(), [0, 1, 2, 3, 5, 7]);
        let mut state = overflow_models(5);
        let dialog = state.dialog.as_mut().unwrap();
        if let DialogSpec::Model { disabled, .. } = &mut dialog.spec {
            disabled[6] = true;
        }
        assert_eq!(dialog.model_rows(), (0..7).collect::<Vec<_>>());
    }

    #[test]
    fn model_search_counts_only_rows_outside_more_models() {
        let mut state = many_models();
        let dialog = state.dialog.as_mut().unwrap();
        assert!(dialog.spec.searchable());
        if let DialogSpec::Model { overflow, .. } = &mut dialog.spec {
            overflow[25..].fill(true);
        }
        assert!(!dialog.spec.searchable());
    }

    #[test]
    fn list_window_starts_at_the_first_window_holding_the_cursor_and_scrolls_minimally() {
        let at = |cursor, previous| {
            let window = list_window(cursor, 12, 7, previous);
            (window.start, window.end)
        };
        assert_eq!(at(0, None), (0, 6));
        assert_eq!(at(6, None), (2, 7));
        assert_eq!(at(3, Some(2)), (2, 7));
        assert_eq!(at(1, Some(2)), (0, 6));
        assert_eq!(at(11, None), (6, 12));
        assert_eq!(at(0, Some(6)), (0, 6));
        let window = list_window(4, 5, 2, None);
        assert_eq!((window.start, window.end), (3, 5));
        assert_eq!(list_window(3, 6, 7, None), ListWindow { start: 0, end: 6, spare: 0 });
    }

    #[test]
    fn theme_list_screen_sizes_to_the_terminal_and_keeps_its_window() {
        use ratatui::widgets::{Paragraph, Widget};
        let theme = Theme::for_name("dark");
        let usage = Usage::default();
        let ctx = Ctx {
            width: 60, height: 24, theme: &theme, model: "haiku", cwd: "",
            session_id: "", session_name: None, cloud_session_id: None, tmux_session: None,
            channels: Vec::new(), channels_feature: false, channels_blocked: false,
            auth_token: false, api_key_source: None, profile: None,
            base_url: String::new(), usage: &usage, cost: 0.0, wall_secs: 0,
            diags: Vec::new(), settings: Vec::new(), syntax: true, fullscreen: false,
            model_choice: None, auto_mode: false, theme_name: "dark",
        };
        let choices: Vec<Choice> = (0..12)
            .map(|index| Choice { id: "dark".into(), label: format!("Theme {index}"), desc: None, accent: None })
            .collect();
        let window = std::cell::Cell::new(None);
        let screen = |sel: usize| {
            let lines = theme_picker_lines(&choices, sel, 0, "", &window, &ReaderEntry::default(), &ctx);
            let area = ratatui::layout::Rect::new(0, 0, 60, lines.len() as u16);
            let mut buffer = ratatui::buffer::Buffer::empty(area);
            Paragraph::new(lines).render(area, &mut buffer);
            let rows: Vec<String> = (0..area.height)
                .map(|y| (0..area.width).map(|x| buffer[(x, y)].symbol()).collect::<String>().trim_end().to_string())
                .collect();
            let first = rows.iter().position(|row| row.contains("Theme ") || row.contains(" more")).unwrap();
            rows[first..first + 7].to_vec()
        };
        let list = screen(0);
        assert_eq!(list[0], "  ❯ ✔ Theme 0");
        assert_eq!(list[5], "      Theme 5");
        assert_eq!(list[6], "    ↓ 6 more");
        let list = screen(6);
        assert_eq!(list[0], "    ↑ 2 more");
        assert_eq!(list[5], "  ❯   Theme 6");
        assert_eq!(list[6], "    ↓ 5 more");
        let list = screen(3);
        assert_eq!(list[1], "      Theme 2");
        assert_eq!(list[2], "  ❯   Theme 3");
    }

    #[test]
    fn model_picker_under_60_columns_moves_the_focused_description_under_the_list() {
        SCREEN_READER.with(|mode| mode.set(Some(false)));
        let text = |lines: Vec<Line<'static>>| {
            lines.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>()).collect::<Vec<_>>()
        };
        let narrow = text(model_picker_lines(40, 2));
        let row = narrow.iter().find(|row| row.contains("3. Fable")).unwrap();
        assert!(row.trim_end().ends_with("Fable 5.2"), "{narrow:?}");
        let last = narrow.iter().position(|row| row.contains("4. Sonnet")).unwrap();
        assert_eq!(narrow[last + 1].trim(), "");
        let rest: Vec<&str> = narrow[last + 2..].iter().map(|row| row.trim()).take_while(|row| !row.is_empty()).collect();
        assert_eq!(rest.join(" "), "Most capable for your hardest and longest-running tasks · $8/$40 per Mtok");
        let narrow = text(model_picker_lines(40, 1));
        let last = narrow.iter().position(|row| row.contains("4. Sonnet")).unwrap();
        assert!(narrow[last + 1].trim().is_empty() && narrow[last + 2].trim().is_empty(), "{narrow:?}");
        assert!(narrow[last + 3].contains("ffort"), "{narrow:?}");
        let wide = text(model_picker_lines(60, 2));
        let described = wide.iter().position(|row| row.contains("Most capable")).unwrap();
        assert!(described < wide.iter().position(|row| row.contains("4. Sonnet")).unwrap(), "{wide:?}");
        SCREEN_READER.with(|mode| mode.set(None));
    }

    #[test]
    fn a_short_classic_terminal_windows_the_model_list() {
        SCREEN_READER.with(|mode| mode.set(Some(false)));
        let labels = ["Default (recommended)", "Opus", "Fable", "Sonnet", "Haiku"];
        let choices = labels
            .iter()
            .map(|label| Choice { id: (*label).into(), label: (*label).into(), desc: Some(format!("{label} 5.5")), accent: None })
            .collect();
        let state = PanelState::dialog("model", DialogSpec::Model {
            title: "Select model".into(), desc: String::new(), choices, current: 4,
            effort: "medium".into(), models: vec!["haiku".into(); 5], disabled: vec![false; 5], overflow: vec![false; 5],
        });
        let dialog = state.dialog.as_ref().unwrap();
        let theme = Theme::for_name("dark");
        let usage = Usage::default();
        let ctx = Ctx {
            width: 40, height: 20, theme: &theme, model: "haiku", cwd: "",
            session_id: "", session_name: None, cloud_session_id: None, tmux_session: None,
            channels: Vec::new(), channels_feature: false, channels_blocked: false,
            auth_token: false, api_key_source: None, profile: None,
            base_url: String::new(), usage: &usage, cost: 0.0, wall_secs: 0,
            diags: Vec::new(), settings: Vec::new(), syntax: true, fullscreen: false,
            model_choice: None, auto_mode: false, theme_name: "dark",
        };
        let rows: Vec<String> = dialog_lines(dialog, &ctx, true, false)
            .iter()
            .map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>().trim_end().to_string())
            .collect();
        let fast = crate::fast_mode::available()
            && (crate::fast_mode::session_on() || crate::fast_mode::allowed() && !crate::fast_mode::cooling_down());
        let (count_above, first_shown) = if fast {
            ("    \u{2191} 3 more", format!("    4. Sonnet{}Sonnet 5.5", " ".repeat(15)))
        } else {
            ("    \u{2191} 2 more", format!("    3. Fable{}Fable 5.5", " ".repeat(16)))
        };
        let above = rows.iter().position(|row| row == count_above).expect("the count above");
        assert_eq!(rows[above + 1], first_shown, "{rows:?}");
        let haiku = rows.iter().position(|row| row.starts_with("  \u{276f} 5.")).expect("the focused row");
        assert_eq!(rows[haiku], format!("  \u{276f} 5. Haiku \u{2714}{}Haiku 5.5", " ".repeat(14)), "{rows:?}");
        assert!(rows[haiku + 1].is_empty() && rows[haiku + 2].is_empty(), "{rows:?}");
        assert!(!rows.iter().any(|row| row.contains("Opus")), "{rows:?}");
        assert_eq!(rows[rows.len() - 2..], ["  s to use this session only \u{b7} enter", "  to save \u{b7} esc to cancel"]);
        SCREEN_READER.with(|mode| mode.set(None));
    }

    #[test]
    fn the_model_window_holds_until_the_cursor_leaves_it() {
        assert_eq!(model_window(1, 6, 3, None), (0, 3));
        assert_eq!(model_window(4, 6, 3, None), (2, 5));
        assert_eq!(model_window(3, 6, 3, Some(2)), (2, 5));
        assert_eq!(model_window(5, 6, 3, Some(2)), (3, 6));
        assert_eq!(model_window(0, 6, 3, Some(2)), (0, 3));
    }
}

#[cfg(test)]
mod status_tests {
    use super::*;

    #[test]
    fn auto_mode_server_row_reads_disabled_enabled_or_not_reaching() {
        use crate::classifier::server::status_value;
        assert_eq!(status_value(false, true), "Disabled");
        assert_eq!(status_value(true, false), "Enabled");
        assert_eq!(
            status_value(true, true),
            "Not reaching this session: https://code.claude.com/docs/en/permission-modes#server-side-classifier-review",
        );
    }
    use serde_json::json;

    #[test]
    fn status_sources_only_include_nonempty_loaded_settings() {
        let sources = vec![
            ("userSettings".into(), json!({"model": "haiku"})),
            ("projectSettings".into(), json!({})),
            ("localSettings".into(), json!({"theme": "dark"})),
            ("flagSettings".into(), json!({"model": "sonnet"})),
        ];
        assert_eq!(
            status_setting_sources(&sources),
            "User settings, Project local settings, Command line arguments"
        );
        assert_eq!(status_setting_sources(&[]), "");
    }

    #[test]
    fn session_id_rows_follow_the_cloud_id() {
        assert_eq!(
            session_id_rows("local", None),
            vec![("Session ID", "local".to_string())]
        );
        assert_eq!(
            session_id_rows("local", Some("cloud")),
            vec![
                ("Session ID", "local".to_string()),
                ("Cloud session ID", "cloud".to_string()),
            ]
        );
        assert_eq!(
            session_id_rows("same", Some("same")),
            vec![("Cloud session ID", "same".to_string())]
        );
    }

    #[test]
    fn the_channels_row_says_why_channels_are_inactive() {
        let channels = vec![
            ChannelRef::Plugin { name: "slack".into(), marketplace: "acme".into() },
            ChannelRef::Server { name: "support".into() },
        ];
        let list = "plugin:slack@acme, server:support";
        assert_eq!(channels_row_with(&[], false, true, false), None);
        assert_eq!(
            channels_row_with(&channels, false, true, false),
            Some(format!("Listening for messages from {list}"))
        );
        assert_eq!(
            channels_row_with(&channels, true, true, false),
            Some(format!(
                "Configured but not active (not available on third-party providers): {list}"
            ))
        );
        assert_eq!(
            channels_row_with(&channels, false, false, false),
            Some(format!("Configured but not active (not currently available): {list}"))
        );
        assert_eq!(
            channels_row_with(&channels, false, true, true),
            Some(format!("Configured but not active (blocked by org policy): {list}"))
        );
    }

    #[test]
    fn channel_arguments_name_plugins_and_servers() {
        let args: Vec<String> = ["claude", "--channels", "plugin:slack@acme", "server:support", "--model", "haiku"]
            .iter()
            .map(|arg| arg.to_string())
            .collect();
        assert_eq!(
            channel_refs(&args),
            vec![
                ChannelRef::Plugin { name: "slack".into(), marketplace: "acme".into() },
                ChannelRef::Server { name: "support".into() },
            ]
        );
        assert!(channel_refs(&["claude".to_string()]).is_empty());
    }

    #[test]
    fn status_proxy_redacts_credentials_paths_and_invalid_values() {
        assert_eq!(status_proxy_value("http://127.0.0.1:1"), "http://127.0.0.1:1");
        assert_eq!(
            status_proxy_value("http://user:secret@proxy.example:8080/private?token=secret"),
            "http://proxy.example:8080/…"
        );
        assert_eq!(
            status_proxy_value("not-a-url secret"),
            "<invalid URL> (invalid — ignored; fix or unset the proxy env var)"
        );
    }

    fn status_rows(width: u16, label: &str, value: &str) -> Vec<String> {
        use ratatui::widgets::{Paragraph, Widget};
        let theme = Theme::for_name("dark");
        let usage = Usage::default();
        let ctx = Ctx {
            width: width as usize, height: 40, theme: &theme, model: "haiku", cwd: "",
            session_id: "", session_name: None, cloud_session_id: None, tmux_session: None,
            channels: Vec::new(), channels_feature: false, channels_blocked: false,
            auth_token: false, api_key_source: None, profile: None,
            base_url: String::new(), usage: &usage, cost: 0.0, wall_secs: 0,
            diags: Vec::new(), settings: Vec::new(), syntax: true, fullscreen: false,
            model_choice: None, auto_mode: false, theme_name: "dark",
        };
        let mut lines = Vec::new();
        kv(&mut lines, label, value, Style::default(), &ctx);
        let area = ratatui::layout::Rect::new(0, 0, width, lines.len() as u16);
        let mut buffer = ratatui::buffer::Buffer::empty(area);
        Paragraph::new(lines).render(area, &mut buffer);
        (0..area.height)
            .map(|y| (0..area.width).map(|x| buffer[(x, y)].symbol()).collect::<String>().trim_end().to_string())
            .collect()
    }

    #[test]
    fn a_status_value_without_room_beside_its_label_goes_under_it() {
        let id = "0123456789abcdef";
        assert_eq!(status_rows(60, "Session ID:", id), [format!("  Session ID:{}{id}", " ".repeat(17))]);
        assert_eq!(status_rows(40, "Session ID:", id), ["  Session ID:".to_string(), format!("  {id}")]);
        let long = "a".repeat(30);
        assert_eq!(status_rows(50, "cwd:", &long), [format!("  cwd:{}{}", " ".repeat(24), "a".repeat(20)), format!("{}{}", " ".repeat(30), "a".repeat(10))]);
        assert_eq!(status_rows(45, "cwd:", &long), ["  cwd:".to_string(), format!("  {}", "a".repeat(30))]);
    }
}

#[cfg(test)]
mod config_render_tests {
    use super::*;

    fn context<'a>(width: usize, theme: &'a Theme, usage: &'a Usage, settings: Vec<SettingRow>) -> Ctx<'a> {
        Ctx {
            width, height: 30, theme, model: "haiku", cwd: "",
            session_id: "", session_name: None, cloud_session_id: None, tmux_session: None,
            channels: Vec::new(), channels_feature: false, channels_blocked: false,
            auth_token: false, api_key_source: None, profile: None,
            base_url: String::new(), usage, cost: 0.0, wall_secs: 0,
            diags: Vec::new(), settings, syntax: true, fullscreen: false,
            model_choice: None, auto_mode: false, theme_name: "dark",
        }
    }

    fn rows() -> Vec<SettingRow> {
        let row = |id: &'static str, label: &str, kind: RowKind, value: &str| SettingRow {
            id: id.into(), label: label.into(), search: None, extra: Vec::new(), value: value.into(),
            desc: None, disabled: false, kind, dialog: None,
        };
        let mut verbose = row("verbose", "Verbose output", RowKind::Bool(false), "false");
        verbose.desc = Some("Show full tool output and thinking in the transcript instead of summaries".into());
        vec![
            row("autoCompactEnabled", "Auto-compact", RowKind::Bool(true), "true"),
            verbose,
            row(
                "theme",
                "Theme",
                RowKind::Select { ids: vec!["dark".into(), "light".into()], labels: vec!["Dark mode".into(), "Light mode".into()], index: 0 },
                "dark",
            ),
            row("outputStyle", "Output style", RowKind::Link, "default"),
        ]
    }

    fn text(lines: &[Line<'static>]) -> Vec<String> {
        lines.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect()).collect()
    }

    #[test]
    fn config_panel_at_100_columns() {
        let theme = Theme::for_name("dark");
        let usage = Usage::default();
        let ctx = context(100, &theme, &usage, rows());
        let mut state = PanelState::config("/config".into());
        state.focus = Focus::List;
        let lines = lines(&state, &ctx);
        assert_eq!(
            text(&lines),
            [
                "\u{2500}".repeat(100).as_str(),
                "  Settings  Status   Config   Usage   Stats ",
                "",
                "  \u{2315} Search settings\u{2026}",
                "",
                "  \u{276f} Auto-compact    on",
                "    Verbose output  off",
                "    Show full tool output and thinking in the transcript instead of summaries",
                "    Theme           Dark mode",
                "    Output style    default \u{203a}",
                "",
                "  \u{2191}/\u{2193} to navigate \u{b7} space to toggle \u{b7} / to search \u{b7} esc to close",
                "",
            ]
        );
        let focused = &lines[5].spans;
        assert_eq!(focused[3].style.fg, Some(theme.suggestion));
        assert_eq!(focused.last().unwrap().style.fg, Some(theme.suggestion));
    }

    #[test]
    fn config_panel_at_60_columns() {
        let theme = Theme::for_name("dark");
        let usage = Usage::default();
        let ctx = context(60, &theme, &usage, rows());
        let mut state = PanelState::config("/config".into());
        state.focus = Focus::List;
        state.sel = 2;
        let lines = lines(&state, &ctx);
        assert_eq!(
            text(&lines),
            [
                "\u{2500}".repeat(60).as_str(),
                "  Settings  Status   Config   Usage   Stats ",
                "",
                "  \u{2315} Search settings\u{2026}",
                "",
                "    Auto-compact    on",
                "    Verbose output  off",
                "    Show full tool output and thinking in the transcript",
                "    instead of summaries",
                "  \u{276f} Theme           \u{2039} Dark mode \u{203a}",
                "    Output style    default \u{203a}",
                "",
                "  \u{2190}/\u{2192} to adjust \u{b7} / to search \u{b7} esc to close",
                "",
            ]
        );
        let focused = &lines[9].spans;
        let arrows: Vec<&Span> = focused.iter().filter(|span| span.content.contains('\u{2039}') || span.content.contains('\u{203a}')).collect();
        assert!(arrows.iter().all(|span| span.style == theme.dim_style()));
        assert!(focused.iter().any(|span| span.content == "Dark mode" && span.style.fg == Some(theme.suggestion)));
    }

    #[test]
    fn a_screen_reader_reads_the_settings_by_number() {
        let theme = Theme::for_name("dark");
        let usage = Usage::default();
        let mut settings = rows();
        settings[3].disabled = true;
        let ctx = context(100, &theme, &usage, settings);
        let mut state = PanelState::config("/config".into());
        state.focus = Focus::List;
        set_screen_reader(Some(true));
        let shown = text(&lines(&state, &ctx));
        set_screen_reader(None);
        for want in [
            "  1. Auto-compact, on",
            "  2. Verbose output, off. Show full tool output and thinking in the transcript instead of summaries",
            "  3. Theme, Dark mode",
            "  4. Output style, default, opens, unavailable",
            "  Select with numbers [1-4]. Then Enter to submit:",
        ] {
            assert!(shown.iter().any(|line| line == want), "{want:?} in {shown:?}");
        }
    }
}

#[cfg(test)]
mod gateway_status_tests {
    use super::*;

    #[test]
    fn status_names_the_gateway_and_its_account() {
        crate::gateway_signin::hold(Some(crate::gateway_signin::GatewayAuth {
            url: "https://ops:secret@gw.example".into(),
            jwt: "jwt".into(),
            expires_at: i64::MAX,
            token_endpoint: None,
            revocation_endpoint: None,
            idp_refresh_token: None,
            email: Some("dev@corp.example".into()),
            vouched_at_login: None,
            organization_uuid: None,
            unpinned: false,
            host_verdict: None,
        }));
        let theme = Theme::for_name("dark");
        let usage = Usage::default();
        let ctx = Ctx {
            width: 120, height: 80, theme: &theme, model: "haiku", cwd: "",
            session_id: "", session_name: None, cloud_session_id: None, tmux_session: None,
            channels: Vec::new(), channels_feature: false, channels_blocked: false,
            auth_token: false, api_key_source: None, profile: None,
            base_url: String::new(), usage: &usage, cost: 0.0, wall_secs: 0,
            diags: Vec::new(), settings: Vec::new(), syntax: true, fullscreen: true,
            model_choice: None, auto_mode: false, theme_name: "dark",
        };
        let text: Vec<String> = status_lines(&ctx).iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>().trim_end().to_string()).collect();
        crate::gateway_signin::hold(None);
        let row = |label: &str| text.iter().find(|line| line.trim_start().starts_with(label)).map(|line| line.trim_start()[label.len()..].trim().to_string());
        assert_eq!(row("API provider:").as_deref(), Some("Cloud gateway"));
        assert_eq!(row("Gateway URL:").as_deref(), Some("https://***@gw.example/"));
        assert_eq!(row("Gateway account:").as_deref(), Some("dev@corp.example"));
    }

    #[test]
    fn status_names_the_claude_ai_project_after_the_account_rows() {
        use ratatui::widgets::{Paragraph, Widget};
        let theme = Theme::for_name("dark");
        let usage = Usage::default();
        let ctx = Ctx {
            width: 120, height: 80, theme: &theme, model: "haiku", cwd: "",
            session_id: "", session_name: None, cloud_session_id: None, tmux_session: None,
            channels: Vec::new(), channels_feature: false, channels_blocked: false,
            auth_token: true, api_key_source: None, profile: Some("acme".into()),
            base_url: "https://api.anthropic.com".into(), usage: &usage, cost: 0.0, wall_secs: 0,
            diags: Vec::new(), settings: Vec::new(), syntax: true, fullscreen: true,
            model_choice: None, auto_mode: false, theme_name: "dark",
        };
        let drawn = |resolution: Option<crate::api::attribution_project::Resolution>| {
            crate::api::attribution_project::STATUS_RESOLUTION.with(|slot| *slot.borrow_mut() = Some(resolution));
            let lines = status_lines(&ctx);
            crate::api::attribution_project::STATUS_RESOLUTION.with(|slot| *slot.borrow_mut() = None);
            let area = ratatui::layout::Rect::new(0, 0, 120, lines.len() as u16);
            let mut buffer = ratatui::buffer::Buffer::empty(area);
            Paragraph::new(lines).render(area, &mut buffer);
            (0..area.height).map(|y| (0..area.width).map(|x| buffer[(x, y)].symbol()).collect::<String>().trim_end().to_string()).collect::<Vec<_>>()
        };
        let resolution = crate::api::attribution_project::Resolution {
            project: Some(crate::api::attribution_project::Project { tagged_id: "claude_proj_01YcVfxkQb6JRzqk5kF2tNLv".into(), source: "managed" }),
            written: Some("claude_proj_01YcVfxkQb6JRzqk5kF2tNLv".into()),
            ignored: Vec::new(),
            server_stated: false,
        };
        let rows = drawn(Some(resolution));
        let at = |label: &str| rows.iter().position(|row| row.trim_start().starts_with(label));
        let project = at("claude.ai Project:").expect("a project row");
        assert_eq!(rows[project].trim_start().strip_prefix("claude.ai Project:").map(str::trim), Some("claude_proj_01YcVfxkQb6JRzqk5kF2tNLv (managed settings)"));
        assert_eq!(at("Profile:"), Some(project - 1));
        assert!(at("Anthropic base URL:").is_some_and(|base| base > project));
        assert!(at("Auth token:").is_some_and(|auth| auth < project));
        let ignored = crate::api::attribution_project::Resolution { ignored: vec!["user"], ..Default::default() };
        assert!(!drawn(Some(ignored)).iter().any(|row| row.contains("claude.ai Project")));
        assert!(!drawn(None).iter().any(|row| row.contains("claude.ai Project")));
    }
}
