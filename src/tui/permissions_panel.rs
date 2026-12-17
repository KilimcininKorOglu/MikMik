use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::{json, Value};
use bun_width::StringWidth;

use crate::permissions::{Mode, PermissionPolicy, Rule};
use crate::tui::markdown::Theme;

pub(super) async fn run_pending_edit(
    app: &mut super::App,
    terminal: &mut ratatui::Terminal<ratatui::backend::CrosstermBackend<crate::ansi::AnsiStdout>>,
) {
    let Some(edit) = app.permissions_panel.as_mut().and_then(|panel| panel.edit.take()) else {
        return;
    };
    match edit {
        PendingEdit::Builtins { section, text } => {
            let path = crate::runtime_env::temp_dir().join(format!("auto-mode-builtins-{}-{}.md", SECTIONS[section], random_hex()));
            let shown = path.display().to_string();
            let status = match write_private(&path, &text) {
                Err(error) => format!("could not write the file: {error}"),
                Ok(()) => match super::memory_panel::editor() {
                    None => format!("wrote {shown} \u{2014} no $VISUAL/$EDITOR set"),
                    Some((command, _)) => {
                        if super::memory_panel::launch(&command, &path, terminal).await {
                            format!("opening {shown}")
                        } else {
                            format!("wrote {shown} \u{2014} the editor could not be launched")
                        }
                    }
                },
            };
            if let Some(panel) = app.permissions_panel.as_mut() {
                panel.builtins_status(status);
            }
        }
        PendingEdit::Environment { draft, expected } => {
            let Some(path) = app.permissions_panel.as_ref().map(PermissionsPanel::environment_file) else {
                return;
            };
            let result = edit_environment(&path, &draft, terminal).await;
            let mut policy = app.rt.policy.lock().unwrap();
            if let Some(panel) = app.permissions_panel.as_mut() {
                panel.finish_environment(result, draft, expected, &mut policy);
            }
        }
    }
    app.repin();
}

use crate::bundled_assets::AUTO_MODE_DEFAULTS as DEFAULTS;
const SPLICE: &str = "$defaults";
const LABEL: usize = 20;
const ENV_PREVIEW: usize = 5;
const VISIBLE: usize = 10;

fn denial_escape(retry: usize, approved: usize, mid_turn: bool) -> Option<String> {
    if retry > 0 {
        Some(if mid_turn { "tell Claude next prompt".to_string() } else { format!("retry {retry} blocked") })
    } else if approved > 0 {
        Some(format!("approve {approved} blocked"))
    } else {
        None
    }
}

const PREVIEW_ROWS: usize = 8;
const PREVIEW_CHARS: usize = 2000;
const WITHHELD_CHARS: usize = 200_000;

fn refused(reason: &str) -> String {
    format!("This row can't be approved here: {reason}")
}

fn unreadable(denial: &crate::classifier::RecentDenial) -> Option<String> {
    match denial.command.as_deref() {
        Some(command) if command.chars().count() > WITHHELD_CHARS => {
            let other = command.chars().count() - PREVIEW_CHARS;
            Some(refused(&format!("the other {} {} can't be read", thousands(other), if other == 1 { "character" } else { "characters" })))
        }
        Some(command) if command.trim().is_empty() => Some(refused("its input can't be read")),
        Some(_) => None,
        None if denial.raw_input.is_none() => Some(refused("its input can't be read in full")),
        None => None,
    }
}

const TOO_SHORT: &str = "this terminal is too short to show it";
const GUTTER_WIDTH: usize = 80;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tab {
    Recent,
    Allow,
    Ask,
    Deny,
    Auto,
    Workspace,
}

const TABS: [Tab; 6] = [Tab::Recent, Tab::Allow, Tab::Ask, Tab::Deny, Tab::Auto, Tab::Workspace];

impl Tab {
    fn title(self) -> &'static str {
        match self {
            Tab::Recent => "Recently blocked",
            Tab::Allow => "Allow",
            Tab::Ask => "Ask",
            Tab::Deny => "Deny",
            Tab::Auto => "Auto mode",
            Tab::Workspace => "Workspace",
        }
    }

    fn behavior(self) -> Option<Behavior> {
        match self {
            Tab::Allow => Some(Behavior::Allow),
            Tab::Ask => Some(Behavior::Ask),
            Tab::Deny => Some(Behavior::Deny),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Behavior {
    Allow,
    Ask,
    Deny,
}

impl Behavior {
    fn name(self) -> &'static str {
        match self {
            Behavior::Allow => "allow",
            Behavior::Ask => "ask",
            Behavior::Deny => "deny",
        }
    }

    fn description(self, auto_mode: bool) -> &'static str {
        match self {
            Behavior::Allow if auto_mode => "Claude Code won't ask for these. Rules off in auto mode aren't listed.",
            Behavior::Allow => "Claude Code won't ask before using allowed tools.",
            Behavior::Ask => "Claude Code will always ask for confirmation before using these tools.",
            Behavior::Deny => "Claude Code will always reject requests to use denied tools.",
        }
    }

    fn rules(self, policy: &mut PermissionPolicy) -> &mut Vec<Rule> {
        match self {
            Behavior::Allow => &mut policy.allow,
            Behavior::Ask => &mut policy.ask,
            Behavior::Deny => &mut policy.deny,
        }
    }
}

const BEHAVIORS: [Behavior; 3] = [Behavior::Allow, Behavior::Ask, Behavior::Deny];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Source {
    User,
    Project,
    Local,
    Flag,
    CliArg,
}

impl Source {
    fn id(self) -> &'static str {
        match self {
            Source::User => "userSettings",
            Source::Project => "projectSettings",
            Source::Local => "localSettings",
            Source::Flag => "flagSettings",
            Source::CliArg => "cliArg",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Source::User => "user settings",
            Source::Project => "shared project settings",
            Source::Local => "project local settings",
            Source::Flag => "command line arguments",
            Source::CliArg => "CLI argument",
        }
    }
}

const DESTINATIONS: [(Source, &str, &str); 3] = [
    (Source::Local, "Project settings (local)", "Saved in .claude/settings.local.json"),
    (Source::Project, "Project settings", "Checked in at .claude/settings.json"),
    (Source::User, "User settings", "Saved in ~/.claude/settings.json"),
];

#[derive(Clone, Debug)]
struct Entry {
    behavior: Behavior,
    source: Source,
    tool: String,
    content: Option<String>,
    text: String,
}

impl Entry {
    fn key(&self) -> String {
        format!("{}:{}:{}", self.source.id(), self.behavior.name(), self.text)
    }
}

const SECTIONS: [&str; 4] = ["allow", "soft_deny", "hard_deny", "environment"];

fn section_title(section: usize) -> &'static str {
    ["Soft allow", "Soft deny", "Hard deny", "Environment"][section]
}

fn section_blurb(section: usize) -> &'static str {
    [
        "Actions the classifier lets run without blocking",
        "Actions the classifier blocks, unless a soft allow rule or your explicit direction applies",
        "Actions the classifier always blocks \u{2014} soft allow rules cannot override",
        "Facts about this machine or project the classifier should take into account",
    ][section]
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum AutoSource {
    User,
    Flag,
    Policy,
}

const AUTO_SOURCES: [AutoSource; 3] = [AutoSource::User, AutoSource::Flag, AutoSource::Policy];

impl AutoSource {
    fn id(self) -> &'static str {
        match self {
            AutoSource::User => "userSettings",
            AutoSource::Flag => "flagSettings",
            AutoSource::Policy => "policySettings",
        }
    }

    fn name(self) -> &'static str {
        match self {
            AutoSource::User => "user settings",
            AutoSource::Flag => "the --settings flag",
            AutoSource::Policy => "managed settings",
        }
    }

    fn tag(self) -> Option<&'static str> {
        match self {
            AutoSource::User => None,
            AutoSource::Flag => Some("flag"),
            AutoSource::Policy => Some("org"),
        }
    }
}

#[derive(Clone, Debug)]
struct AutoEntry {
    section: usize,
    index: usize,
    text: String,
    source: AutoSource,
}

impl AutoEntry {
    fn key(&self) -> String {
        format!("{}:{}:{}", SECTIONS[self.section], self.source.id(), self.index)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Control {
    Empty,
    User,
    Other(AutoSource),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct BuiltinState {
    enabled: bool,
    control: Control,
}

impl Default for BuiltinState {
    fn default() -> Self {
        BuiltinState { enabled: true, control: Control::Empty }
    }
}

#[derive(Default)]
struct ExitPresses {
    armed: [Option<Instant>; 2],
    shown: Option<(Instant, &'static str)>,
}

const EXIT_WINDOW: Duration = Duration::from_millis(800);

impl ExitPresses {
    fn press(&mut self, index: usize, name: &'static str, now: Instant) -> bool {
        if self.armed[index].is_some_and(|at| now.duration_since(at) < EXIT_WINDOW) {
            self.armed[index] = None;
            self.shown = None;
            return true;
        }
        self.armed[index] = Some(now);
        self.shown = Some((now, name));
        false
    }

    fn shown(&self) -> Option<&'static str> {
        self.shown.filter(|(at, _)| at.elapsed() < EXIT_WINDOW).map(|(_, name)| name)
    }
}

type Message = Vec<(String, bool)>;

fn plain(text: impl Into<String>) -> Message {
    vec![(text.into(), false)]
}

fn named(before: &str, name: &str, after: &str) -> Message {
    let mut out = vec![(before.to_string(), false), (name.to_string(), true)];
    if !after.is_empty() {
        out.push((after.to_string(), false));
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Focus {
    Header,
    List,
    Search,
}

enum View {
    Tabs,
    Delete { entry: Entry, yes: bool },
    Details { entry: Entry },
    AddRule { behavior: Behavior, text: String, cursor: usize, error: Option<String> },
    Destination { behavior: Behavior, tool: String, content: Option<String>, sel: usize },
    AddDir {
        text: String,
        cursor: usize,
        error: Option<Vec<Span<'static>>>,
        suggestions: Vec<(String, String)>,
        pick: usize,
    },
    RemoveDir { path: String, yes: bool },
    AutoPick { sel: usize },
    AutoInput { section: usize, text: String, cursor: usize, error: Option<String>, editing: Option<AutoEntry> },
    AutoDetails { entry: AutoEntry, sel: usize, status: Option<String> },
    AutoDelete { entry: AutoEntry, yes: bool },
    Builtins { section: usize, sel: usize, status: Option<String> },
    BuiltinConfirm { section: usize, yes: bool },
    EnvConfirm { yes: bool },
    EnvProblem { problem: String, draft: Vec<String>, expected: Vec<String>, reopen: bool, sel: usize },
}

pub(super) enum PendingEdit {
    Builtins { section: usize, text: String },
    Environment { draft: Vec<String>, expected: Vec<String> },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum BuiltinOption {
    Toggle,
    Editor,
    Cancel,
}

#[derive(Clone, Debug, PartialEq)]
enum Opt {
    AddRule,
    Rule(usize),
    Dir(String),
    AddDir,
    AutoBuiltins(usize),
    AutoEntry(usize),
    AutoEnv,
    Denial(usize),
}

pub(super) enum KeyOutcome {
    Stay,
    Done(Vec<Message>),
    Dismissed(String),
    Approved { names: Vec<String>, parts: Vec<Vec<(String, bool)>>, stdout: String, granted: String },
    Retry { names: Vec<String>, granted: String },
}

pub(super) struct PermissionsPanel {
    cwd: PathBuf,
    tab: Tab,
    focus: Focus,
    query: String,
    query_cursor: usize,
    sel: usize,
    from: usize,
    landing: Option<String>,
    auto_landing: Option<String>,
    messages: Vec<Message>,
    view: View,
    entries: Vec<Entry>,
    auto_entries: Vec<AutoEntry>,
    auto_user: [Vec<String>; 4],
    controls: [BuiltinState; 4],
    builtins: [Vec<String>; 4],
    session_dir: PathBuf,
    pub(super) edit: Option<PendingEdit>,
    auto_mode: bool,
    dirs: Vec<String>,
    denials: Vec<crate::classifier::RecentDenial>,
    approved: std::collections::BTreeSet<usize>,
    retry: std::collections::BTreeSet<usize>,
    preview: (usize, usize),
    fit: std::cell::Cell<Fit>,
    list_visible: std::cell::Cell<usize>,
    exit: ExitPresses,
    pub(super) mid_turn: std::cell::Cell<bool>,
    size: std::cell::Cell<Option<(usize, usize)>>,
    shrank: std::cell::Cell<bool>,
    unmarked: std::cell::Cell<bool>,
    screen_reader: bool,
}

#[derive(Clone, Copy, Default, PartialEq)]
struct Fit {
    key: (usize, usize, usize, bool),
    listed: usize,
    room: usize,
    short: bool,
}

impl PermissionsPanel {
    pub fn new(cwd: &Path, session_dir: PathBuf, policy: &PermissionPolicy) -> PermissionsPanel {
        let defaults: Value = serde_json::from_str(DEFAULTS).unwrap_or(Value::Null);
        let strings = |key: &str| -> Vec<String> {
            defaults
                .get(key)
                .and_then(Value::as_array)
                .map(|items| items.iter().filter_map(Value::as_str).map(str::to_string).collect())
                .unwrap_or_default()
        };
        let denials = crate::classifier::recent_denials();
        let mut panel = PermissionsPanel {
            cwd: cwd.to_path_buf(),
            // With denials to review the panel opens on them, list focused.
            tab: if denials.is_empty() { Tab::Allow } else { Tab::Recent },
            focus: if denials.is_empty() { Focus::Header } else { Focus::List },
            query: String::new(),
            query_cursor: 0,
            sel: 0,
            from: 0,
            landing: None,
            auto_landing: None,
            messages: Vec::new(),
            view: View::Tabs,
            entries: Vec::new(),
            auto_entries: Vec::new(),
            auto_user: Default::default(),
            controls: Default::default(),
            builtins: SECTIONS.map(strings),
            session_dir,
            edit: None,
            auto_mode: false,
            dirs: Vec::new(),
            denials,
            approved: Default::default(),
            retry: Default::default(),
            preview: (0, 0),
            fit: Default::default(),
            list_visible: std::cell::Cell::new(VISIBLE),
            exit: ExitPresses::default(),
            mid_turn: std::cell::Cell::new(false),
            size: Default::default(),
            shrank: Default::default(),
            unmarked: Default::default(),
            screen_reader: cfg!(not(test)) && crate::terminal_setup::screen_reader(),
        };
        panel.reload(policy);
        panel
    }

    fn user_path(&self) -> PathBuf {
        crate::config::config_dir().join("settings.json")
    }

    fn settings_path(&self, source: Source) -> Option<PathBuf> {
        match source {
            Source::User => Some(self.user_path()),
            Source::Project => Some(self.cwd.join(".claude").join("settings.json")),
            Source::Local => Some(crate::config::local_settings_file(&self.cwd)),
            Source::Flag | Source::CliArg => None,
        }
    }

    fn reload(&mut self, policy: &PermissionPolicy) {
        self.auto_mode = policy.mode == Mode::Auto;
        let mut entries = Vec::new();
        let mut user_settings = Value::Null;
        for source in [Source::User, Source::Project, Source::Local, Source::Flag] {
            let value = match source {
                Source::Flag => crate::config::settings_sources()
                    .into_iter()
                    .find(|(name, _)| name == "flagSettings")
                    .map(|(_, value)| value)
                    .unwrap_or(Value::Null),
                _ => self
                    .settings_path(source)
                    .and_then(|path| std::fs::read_to_string(path).ok())
                    .and_then(|text| serde_json::from_str(&text).ok())
                    .unwrap_or(Value::Null),
            };
            for behavior in BEHAVIORS {
                let rules = value
                    .pointer(&format!("/permissions/{}", behavior.name()))
                    .and_then(Value::as_array);
                for raw in rules.into_iter().flatten().filter_map(Value::as_str) {
                    let (tool, content) = normalize(raw);
                    entries.push(Entry { behavior, source, text: display(&tool, content.as_deref()), tool, content });
                }
            }
            if source == Source::User {
                user_settings = value;
            }
        }
        for behavior in BEHAVIORS {
            let rules = match behavior {
                Behavior::Allow => &policy.allow,
                Behavior::Ask => &policy.ask,
                Behavior::Deny => &policy.deny,
            };
            for rule in rules {
                let (tool, content) = normalize(&rule.raw);
                let text = display(&tool, content.as_deref());
                if !entries.iter().any(|entry| entry.behavior == behavior && entry.text == text) {
                    entries.push(Entry { behavior, source: Source::CliArg, tool, content, text });
                }
            }
        }
        self.entries = entries;
        // The auto mode sections of each source that may set them; a source
        // whose `autoMode` does not have the expected shape is skipped.
        let sources = crate::config::settings_sources();
        let mut values: [[Vec<String>; 4]; 3] = Default::default();
        for (at, source) in AUTO_SOURCES.iter().enumerate() {
            let settings = match source {
                AutoSource::User => Some(&user_settings),
                _ => sources.iter().find(|(name, _)| name == source.id()).map(|(_, value)| value),
            };
            let Some(auto) = settings.and_then(|settings| settings.get("autoMode")) else {
                continue;
            };
            if !auto_mode_shape(auto) {
                continue;
            }
            for (section, key) in SECTIONS.iter().enumerate() {
                values[at][section] = auto
                    .get(*key)
                    .and_then(Value::as_array)
                    .map(|items| items.iter().filter_map(Value::as_str).map(str::to_string).collect())
                    .unwrap_or_default();
            }
        }
        let mut auto_entries = Vec::new();
        for (at, source) in AUTO_SOURCES.iter().enumerate() {
            for (section, list) in values[at].iter().enumerate() {
                for (index, text) in list.iter().enumerate() {
                    if text != SPLICE {
                        auto_entries.push(AutoEntry { section, index, text: text.clone(), source: *source });
                    }
                }
            }
        }
        self.controls = std::array::from_fn(|section| builtin_state(section, &values));
        self.auto_user = std::mem::take(&mut values[0]);
        self.auto_entries = auto_entries;
        self.dirs = policy.additional_dirs.iter().map(|dir| dir.display().to_string()).collect();
    }

    fn tabs(&self) -> Vec<Tab> {
        TABS.to_vec()
    }

    fn rule_options(&self, behavior: Behavior) -> Vec<Opt> {
        let mut out = Vec::new();
        if self.query.is_empty() {
            out.push(Opt::AddRule);
        }
        let mut indices: Vec<usize> = (0..self.entries.len())
            .filter(|&index| {
                let entry = &self.entries[index];
                entry.behavior == behavior
                    && !(behavior == Behavior::Allow && self.auto_mode && dangerous_in_auto(entry))
            })
            .collect();
        indices.sort_by(|a, b| collate(&self.entries[*a].text.to_lowercase(), &self.entries[*b].text.to_lowercase()));
        let query = self.query.to_lowercase();
        for index in indices {
            if !query.is_empty() && !self.entries[index].text.to_lowercase().contains(&query) {
                continue;
            }
            out.push(Opt::Rule(index));
        }
        out
    }

    fn builtin_on(&self, section: usize) -> bool {
        self.controls[section].enabled
    }

    fn auto_options(&self) -> Vec<Opt> {
        let query = self.query.to_lowercase();
        let matching: Vec<usize> = self
            .ordered_auto()
            .into_iter()
            .filter(|&index| self.auto_entries[index].section != 3)
            .filter(|&index| query.is_empty() || self.auto_entries[index].text.to_lowercase().contains(&query))
            .collect();
        if !query.is_empty() {
            let mut out: Vec<Opt> = matching.into_iter().map(Opt::AutoEntry).collect();
            if self.environment_lines().iter().any(|(_, text)| text.to_lowercase().contains(&query)) {
                out.push(Opt::AutoEnv);
            }
            return out;
        }
        let mut out = vec![Opt::AddRule];
        for section in 0..3 {
            // A section another source replaces lists no built-in row.
            let state = self.controls[section];
            if !(matches!(state.control, Control::Other(_)) && !state.enabled) {
                out.push(Opt::AutoBuiltins(section));
            }
            out.extend(matching.iter().copied().filter(|&index| self.auto_entries[index].section == section).map(Opt::AutoEntry));
        }
        out.push(Opt::AutoEnv);
        out
    }

    fn ordered_auto(&self) -> Vec<usize> {
        let mut out = Vec::new();
        for section in 0..4 {
            out.extend((0..self.auto_entries.len()).filter(|&index| self.auto_entries[index].section == section));
        }
        out
    }

    fn environment_lines(&self) -> Vec<(Option<&'static str>, String)> {
        let own: Vec<(Option<&'static str>, String)> = self
            .ordered_auto()
            .into_iter()
            .map(|index| &self.auto_entries[index])
            .filter(|entry| entry.section == 3)
            .map(|entry| (entry.source.tag(), one_line(&entry.text)))
            .collect();
        if own.is_empty() {
            self.builtins[3].iter().map(|text| (None, one_line(&text.replace("**", "")))).collect()
        } else {
            own
        }
    }

    fn options(&self) -> Vec<Opt> {
        match self.tab {
            Tab::Recent => (0..self.denials.len()).map(Opt::Denial).collect(),
            Tab::Allow | Tab::Ask | Tab::Deny => self.rule_options(self.tab.behavior().unwrap()),
            Tab::Auto => self.auto_options(),
            Tab::Workspace => std::iter::once(Opt::AddDir).chain(self.dirs.iter().cloned().map(Opt::Dir)).collect(),
        }
    }

    fn opt_key(&self, opt: &Opt) -> Option<String> {
        match opt {
            Opt::Rule(index) => Some(self.entries[*index].key()),
            Opt::AutoEntry(index) => Some(self.auto_entries[*index].key()),
            _ => None,
        }
    }

    fn land(&mut self, key: Option<String>) {
        let options = self.options();
        let at = key
            .and_then(|key| options.iter().position(|opt| self.opt_key(opt).as_deref() == Some(key.as_str())))
            .unwrap_or(0);
        self.sel = at;
        let visible = options.len().min(VISIBLE).max(1);
        self.from = (at + 1).saturating_sub(visible);
    }

    pub fn key(&mut self, key: KeyEvent, policy: &mut PermissionPolicy) -> KeyOutcome {
        // The marks a shrinking terminal dropped as it drew.
        if self.unmarked.replace(false) {
            self.approved.clear();
            self.retry.clear();
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('d')) {
            if !self.framed() {
                return self.close();
            }
            let (index, name) = if key.code == KeyCode::Char('c') { (0, "Ctrl-C") } else { (1, "Ctrl-D") };
            if self.exit.press(index, name, Instant::now()) {
                return self.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), policy);
            }
            return KeyOutcome::Stay;
        }
        let before = std::mem::discriminant(&self.view);
        match std::mem::replace(&mut self.view, View::Tabs) {
            View::Tabs => return self.tabs_key(key, policy),
            View::Delete { entry, mut yes } => match super::risky_confirm::key(&mut yes, &key) {
                super::risky_confirm::Answer::Stay => self.view = View::Delete { entry, yes },
                super::risky_confirm::Answer::Yes => self.delete_rule(entry, policy),
                super::risky_confirm::Answer::No => self.back(None),
            },
            View::Details { entry } => match key.code {
                KeyCode::Esc => self.back(None),
                _ => self.view = View::Details { entry },
            },
            View::AddRule { behavior, mut text, mut cursor, error } => match key.code {
                KeyCode::Esc => self.back(None),
                KeyCode::Enter => {
                    let trimmed = text.trim();
                    if trimmed.is_empty() {
                        self.view = View::AddRule { behavior, text, cursor, error };
                    } else if let Some(refusal) = add_rule_refusal(trimmed, behavior) {
                        self.view = View::AddRule { behavior, text, cursor, error: Some(refusal) };
                    } else {
                        let (tool, content) = normalize(trimmed);
                        self.view = View::Destination { behavior, tool, content, sel: 0 };
                    }
                }
                _ => {
                    let before = text.clone();
                    super::panel::edit_text(&mut text, &mut cursor, key);
                    if text.contains(['\r', '\n']) {
                        text = NEWLINES.replace_all(&text, " ").into_owned();
                        cursor = cursor.min(text.chars().count());
                    }
                    let error = if text == before { error } else { None };
                    self.view = View::AddRule { behavior, text, cursor, error };
                }
            },
            View::Destination { behavior, tool, content, sel } => match key.code {
                KeyCode::Esc => self.back(None),
                KeyCode::Up | KeyCode::BackTab => {
                    self.view = View::Destination { behavior, tool, content, sel: (sel + 2) % 3 };
                }
                KeyCode::Down | KeyCode::Tab => {
                    self.view = View::Destination { behavior, tool, content, sel: (sel + 1) % 3 };
                }
                KeyCode::Char(ch @ '1'..='3') => {
                    self.add_rule(behavior, tool, content, ch as usize - '1' as usize, policy);
                }
                KeyCode::Enter => self.add_rule(behavior, tool, content, sel, policy),
                _ => self.view = View::Destination { behavior, tool, content, sel },
            },
            View::AddDir { mut text, mut cursor, error, suggestions, pick } => match key.code {
                KeyCode::Esc => self.back(None),
                KeyCode::Enter => match Self::validate_dir(&self.cwd, &self.dirs, &text) {
                    Ok(path) => {
                        policy.additional_dirs.push(PathBuf::from(&path));
                        self.messages.push(named("Added directory ", &path, " to workspace for this session"));
                        self.reload(policy);
                        self.back(None);
                    }
                    Err(error) => self.view = View::AddDir { text, cursor, error: Some(error), suggestions, pick },
                },
                KeyCode::Up if !suggestions.is_empty() => {
                    let pick = (pick + suggestions.len() - 1) % suggestions.len();
                    self.view = View::AddDir { text, cursor, error, suggestions, pick };
                }
                KeyCode::Down if !suggestions.is_empty() => {
                    let pick = (pick + 1) % suggestions.len();
                    self.view = View::AddDir { text, cursor, error, suggestions, pick };
                }
                KeyCode::Tab if !suggestions.is_empty() => {
                    let text = format!("{}/", suggestions[pick].1);
                    let cursor = text.len();
                    let suggestions = self.dir_suggestions(&text);
                    self.view = View::AddDir { text, cursor, error: None, suggestions, pick: 0 };
                }
                _ => {
                    let before = text.clone();
                    super::panel::edit_text(&mut text, &mut cursor, key);
                    let (suggestions, pick) =
                        if text == before { (suggestions, pick) } else { (self.dir_suggestions(&text), 0) };
                    self.view = View::AddDir { text, cursor, error, suggestions, pick };
                }
            },
            View::RemoveDir { path, mut yes } => match super::risky_confirm::key(&mut yes, &key) {
                super::risky_confirm::Answer::Stay => self.view = View::RemoveDir { path, yes },
                super::risky_confirm::Answer::Yes => {
                    policy.additional_dirs.retain(|dir| dir.display().to_string() != path);
                    policy.host_directory_sources.remove(Path::new(&path));
                    self.messages.push(named("Removed directory ", &path, " from workspace"));
                    self.reload(policy);
                    self.back(None);
                }
                super::risky_confirm::Answer::No => self.back(None),
            },
            View::AutoPick { sel } => match key.code {
                KeyCode::Esc => self.back(self.auto_landing.clone()),
                KeyCode::Up | KeyCode::BackTab => self.view = View::AutoPick { sel: (sel + 3) % 4 },
                KeyCode::Down | KeyCode::Tab => self.view = View::AutoPick { sel: (sel + 1) % 4 },
                KeyCode::Enter if sel < 3 => {
                    self.view = View::AutoInput { section: sel, text: String::new(), cursor: 0, error: None, editing: None };
                }
                KeyCode::Enter => self.start_environment(),
                _ => self.view = View::AutoPick { sel },
            },
            View::AutoInput { section, mut text, mut cursor, error, editing } => match key.code {
                KeyCode::Esc => match editing {
                    Some(entry) => self.view = View::AutoDetails { entry, sel: 0, status: None },
                    None => self.back(self.auto_landing.clone()),
                },
                KeyCode::Enter if !ctrl => {
                    let rule = strip_selectors(text.trim());
                    if rule.is_empty() {
                        self.view = View::AutoInput { section, text, cursor, error, editing };
                    } else if let Some(problem) = rule_problem(section, &rule) {
                        self.view = View::AutoInput { section, text, cursor, error: Some(problem), editing };
                    } else if let Some(entry) = editing {
                        self.update_auto_rule(entry, rule, policy);
                    } else {
                        self.add_auto_rule(section, rule, policy);
                    }
                }
                KeyCode::Char('j') if ctrl => {
                    text.insert(cursor, '\n');
                    cursor += 1;
                    self.view = View::AutoInput { section, text, cursor, error: None, editing };
                }
                _ => {
                    super::panel::edit_text(&mut text, &mut cursor, key);
                    self.view = View::AutoInput { section, text, cursor, error: None, editing };
                }
            },
            View::AutoDetails { entry, sel, status } => {
                let options = auto_detail_options(&entry);
                let count = options.len().max(1);
                match key.code {
                    KeyCode::Esc => self.back(self.auto_landing.clone()),
                    KeyCode::Up | KeyCode::BackTab => {
                        self.view = View::AutoDetails { entry, sel: (sel + count - 1) % count, status };
                    }
                    KeyCode::Down | KeyCode::Tab => self.view = View::AutoDetails { entry, sel: (sel + 1) % count, status },
                    KeyCode::Enter => match options.get(sel) {
                        Some(DetailOption::Edit) => {
                            let cursor = entry.text.len();
                            let section = entry.section;
                            let text = entry.text.clone();
                            self.view = View::AutoInput { section, text, cursor, error: None, editing: Some(entry) };
                        }
                        Some(DetailOption::Delete) => self.view = View::AutoDelete { entry, yes: false },
                        Some(DetailOption::Editor) => {
                            self.edit = Some(PendingEdit::Builtins { section: entry.section, text: entry.text.clone() });
                            self.view = View::AutoDetails { entry, sel, status };
                        }
                        Some(DetailOption::Cancel) => self.back(self.auto_landing.clone()),
                        None => self.view = View::AutoDetails { entry, sel, status },
                    },
                    _ => self.view = View::AutoDetails { entry, sel, status },
                }
            }
            View::AutoDelete { entry, mut yes } => match super::risky_confirm::key(&mut yes, &key) {
                super::risky_confirm::Answer::Stay => self.view = View::AutoDelete { entry, yes },
                super::risky_confirm::Answer::Yes => self.delete_auto_rule(entry, policy),
                super::risky_confirm::Answer::No => self.view = View::AutoDetails { entry, sel: 0, status: None },
            },
            View::Builtins { section, sel, status } => {
                let options = self.builtin_options(section);
                match key.code {
                    KeyCode::Esc => self.back_to(Opt::AutoBuiltins(section)),
                    KeyCode::Up | KeyCode::BackTab => {
                        self.view = View::Builtins { section, sel: (sel + options.len() - 1) % options.len(), status };
                    }
                    KeyCode::Down | KeyCode::Tab => {
                        self.view = View::Builtins { section, sel: (sel + 1) % options.len(), status };
                    }
                    KeyCode::Enter => match options[sel] {
                        BuiltinOption::Toggle => self.view = View::BuiltinConfirm { section, yes: false },
                        BuiltinOption::Editor => {
                            let text = self.builtins[section].iter().map(|rule| format!("- {rule}")).collect::<Vec<_>>().join("\n\n");
                            self.edit = Some(PendingEdit::Builtins { section, text });
                            self.view = View::Builtins { section, sel, status };
                        }
                        BuiltinOption::Cancel => self.back_to(Opt::AutoBuiltins(section)),
                    },
                    _ => self.view = View::Builtins { section, sel, status },
                }
            }
            View::BuiltinConfirm { section, mut yes } => match super::risky_confirm::key(&mut yes, &key) {
                super::risky_confirm::Answer::Stay => self.view = View::BuiltinConfirm { section, yes },
                super::risky_confirm::Answer::Yes => self.toggle_builtins(section, policy),
                super::risky_confirm::Answer::No => self.view = View::Builtins { section, sel: 0, status: None },
            },
            View::EnvConfirm { mut yes } => match super::risky_confirm::key(&mut yes, &key) {
                super::risky_confirm::Answer::Stay => self.view = View::EnvConfirm { yes },
                super::risky_confirm::Answer::Yes => {
                    self.edit = Some(PendingEdit::Environment { draft: self.builtins[3].clone(), expected: Vec::new() });
                    self.view = View::EnvConfirm { yes };
                }
                super::risky_confirm::Answer::No => self.back_to(Opt::AutoEnv),
            },
            View::EnvProblem { problem, draft, expected, reopen, sel } => {
                let count = 1 + usize::from(reopen);
                match key.code {
                    KeyCode::Esc => self.back_to(Opt::AutoEnv),
                    KeyCode::Up | KeyCode::BackTab => {
                        self.view = View::EnvProblem { problem, draft, expected, reopen, sel: (sel + count - 1) % count };
                    }
                    KeyCode::Down | KeyCode::Tab => {
                        self.view = View::EnvProblem { problem, draft, expected, reopen, sel: (sel + 1) % count };
                    }
                    KeyCode::Enter if reopen && sel == 0 => {
                        self.edit = Some(PendingEdit::Environment { draft: draft.clone(), expected: expected.clone() });
                        self.view = View::EnvProblem { problem, draft, expected, reopen, sel };
                    }
                    KeyCode::Enter => self.back_to(Opt::AutoEnv),
                    _ => self.view = View::EnvProblem { problem, draft, expected, reopen, sel },
                }
            }
        }
        // A dialog that closes or opens another drops its waiting press.
        if std::mem::discriminant(&self.view) != before {
            self.exit = ExitPresses::default();
        }
        KeyOutcome::Stay
    }

    fn framed(&self) -> bool {
        matches!(
            self.view,
            View::Delete { .. }
                | View::Details { .. }
                | View::AutoDetails { .. }
                | View::AutoDelete { .. }
                | View::Builtins { .. }
                | View::BuiltinConfirm { .. }
                | View::RemoveDir { .. }
                | View::EnvConfirm { .. }
                | View::EnvProblem { .. }
        )
    }

    fn back_to(&mut self, opt: Opt) {
        self.back(None);
        let options = self.options();
        if let Some(at) = options.iter().position(|other| *other == opt) {
            self.sel = at;
            let visible = options.len().min(VISIBLE).max(1);
            self.from = (at + 1).saturating_sub(visible);
        }
    }

    fn builtin_options(&self, section: usize) -> Vec<BuiltinOption> {
        let mut out = Vec::new();
        if self.controls[section].control == Control::User {
            out.push(BuiltinOption::Toggle);
        }
        out.extend([BuiltinOption::Editor, BuiltinOption::Cancel]);
        out
    }

    fn toggle_builtins(&mut self, section: usize, policy: &mut PermissionPolicy) {
        let enable = !self.builtin_on(section);
        let title = section_title(section).to_lowercase();
        let own: Vec<String> = self.auto_user[section].iter().filter(|value| *value != SPLICE).cloned().collect();
        if !enable && own.is_empty() {
            self.messages.push(plain(format!(
                "Could not disable the built-in {title} rules \u{2014} An empty section cannot hold the off state \u{2014} add a rule to this section first."
            )));
        } else {
            let values: Vec<String> = if enable { std::iter::once(SPLICE.to_string()).chain(own).collect() } else { own };
            let key = SECTIONS[section];
            update_settings(&self.user_path(), |root| {
                if !root.get("autoMode").is_some_and(Value::is_object) {
                    root["autoMode"] = json!({});
                }
                root["autoMode"][key] = json!(values);
                true
            });
            self.messages.push(plain(format!(
                "{} the built-in auto mode {title} rules",
                if enable { "Enabled" } else { "Disabled" }
            )));
        }
        self.reload(policy);
        self.back_to(Opt::AutoBuiltins(section));
    }

    fn start_environment(&mut self) {
        let own = self.auto_user[3].clone();
        if own.is_empty() && self.controls[3].enabled {
            self.view = View::EnvConfirm { yes: false };
        } else {
            self.edit = Some(PendingEdit::Environment { draft: own.clone(), expected: own });
            self.view = View::Tabs;
        }
    }

    pub(super) fn builtins_status(&mut self, text: String) {
        if let View::Builtins { status, .. } | View::AutoDetails { status, .. } = &mut self.view {
            *status = Some(text);
        }
    }

    pub(super) fn finish_environment(&mut self, result: Result<String, (String, bool)>, draft: Vec<String>, expected: Vec<String>, policy: &mut PermissionPolicy) {
        let content = match result {
            Ok(content) => content,
            Err((problem, reopen)) => {
                self.view = View::EnvProblem { problem, draft, expected, reopen, sel: 0 };
                return;
            }
        };
        if content.trim_end_matches('\n') == draft.join("\n").trim_end_matches('\n') {
            let problem = "No changes detected \u{2014} nothing was saved. If your editor opened in a separate window without waiting, configure it to wait (for example \"code --wait\"), then reopen.".to_string();
            self.view = View::EnvProblem { problem, draft, expected, reopen: true, sel: 0 };
            return;
        }
        let entries = environment_entries(&content);
        if let Some(problem) = entries_problem("environment", &entries) {
            self.view = View::EnvProblem { problem, draft: content.split('\n').map(str::to_string).collect(), expected, reopen: true, sel: 0 };
            return;
        }
        let mut changed = false;
        update_settings(&self.user_path(), |root| {
            let current: Vec<String> = root
                .pointer("/autoMode/environment")
                .and_then(Value::as_array)
                .map(|items| items.iter().filter_map(Value::as_str).map(str::to_string).collect())
                .unwrap_or_default();
            if current != expected {
                return false;
            }
            if !root.get("autoMode").is_some_and(Value::is_object) {
                root["autoMode"] = json!({});
            }
            root["autoMode"]["environment"] = json!(entries);
            changed = true;
            true
        });
        self.messages.push(plain(if !changed {
            "Could not save the environment \u{2014} The environment changed since this screen loaded \u{2014} reopen the tab to see the current entries."
        } else if expected.is_empty() {
            "Replaced the built-in auto mode environment with your own document"
        } else {
            "Saved your auto mode environment document"
        }));
        self.reload(policy);
        self.back_to(Opt::AutoEnv);
    }

    pub(super) fn environment_file(&self) -> PathBuf {
        self.session_dir.join(format!("auto-mode-env-edit-{}.md", random_hex()))
    }

    fn back(&mut self, key: Option<String>) {
        self.view = View::Tabs;
        self.focus = Focus::List;
        self.land(key);
    }

    fn close(&mut self) -> KeyOutcome {
        if self.messages.is_empty() {
            KeyOutcome::Dismissed("Permissions dialog dismissed".into())
        } else {
            KeyOutcome::Done(std::mem::take(&mut self.messages))
        }
    }

    fn close_esc(&mut self) -> KeyOutcome {
        if self.fit.get().short {
            self.approved.remove(&self.sel);
            self.retry.remove(&self.sel);
        }
        let retry: Vec<usize> = self.retry.iter().copied().collect();
        if !retry.is_empty() {
            return KeyOutcome::Retry { names: self.retry_names(&retry), granted: self.granted(&retry) };
        }
        let approved: Vec<usize> = self.approved.iter().copied().collect();
        if approved.is_empty() {
            return self.close();
        }
        for &index in &approved {
            crate::classifier::remove_recent_denial(self.denials[index].id);
        }
        let stdout = self.messages.iter().map(message_stdout).collect::<Vec<_>>().join("\n");
        KeyOutcome::Approved {
            names: self.retry_names(&approved),
            parts: self.messages.clone(),
            stdout,
            granted: self.granted(&approved),
        }
    }

    fn retry_names(&self, rows: &[usize]) -> Vec<String> {
        rows.iter()
            .map(|&index| {
                let denial = &self.denials[index];
                let text = denial.command.as_deref().map(str::trim).unwrap_or_else(|| denial.display.trim());
                ellipsize(&one_line(text), 200)
            })
            .collect()
    }

    fn granted(&self, rows: &[usize]) -> String {
        static INVISIBLE: std::sync::LazyLock<regex::Regex> =
            std::sync::LazyLock::new(|| regex::Regex::new(r"[\p{C}\p{Z}\p{Default_Ignorable_Code_Point}]").unwrap());
        let denials: Vec<&crate::classifier::RecentDenial> = rows.iter().map(|&index| &self.denials[index]).collect();
        let items: Vec<String> = denials
            .iter()
            .map(|denial| {
                let text = denial.command.as_deref().or(denial.raw_input.as_deref()).unwrap_or(&denial.display);
                let quoted = serde_json::to_string(text).unwrap_or_default();
                INVISIBLE
                    .replace_all(&quoted, |found: &regex::Captures| {
                        let found = &found[0];
                        if found == " " {
                            return found.to_string();
                        }
                        found.encode_utf16().map(|unit| format!("\\u{unit:04x}")).collect::<String>()
                    })
                    .into_owned()
            })
            .collect();
        let kind = if denials.iter().all(|denial| denial.command.is_some()) { "command" } else { "call" };
        let single = denials.len() == 1;
        let these = if single { format!("this exact {kind}") } else { format!("these exact {kind}s") };
        format!(
            "Permission granted for {these} only, {}: {}. This does not approve any other {kind}, any part of {}, or running {} with added options such as turning off the sandbox, extra network access, or running in the background. You may now retry {these} if you would like.",
            if single { "as one whole string" } else { "each as one whole string" },
            items.join(", "),
            if single { "this one" } else { "these" },
            if single { "it" } else { "them" },
        )
    }

    fn unmarkable(&self, index: usize) -> bool {
        self.denials.get(index).and_then(unreadable).is_some() || index == self.sel && self.fit.get().short
    }

    fn toggle_retry(&mut self) {
        let index = self.sel;
        if self.unmarkable(index) {
            return;
        }
        self.shrank.set(false);
        if !self.retry.remove(&index) {
            self.retry.insert(index);
            self.approved.insert(index);
        }
    }

    fn toggle_approved(&mut self, index: usize) {
        if self.unmarkable(index) {
            return;
        }
        self.shrank.set(false);
        if !self.approved.remove(&index) {
            self.approved.insert(index);
        }
        self.retry.remove(&index);
    }

    fn page_preview(&mut self, width: usize) {
        let Some(command) = self.denials.get(self.sel).and_then(|denial| denial.command.clone()) else {
            return;
        };
        let (rows, ..) = preview_rows(&command, width);
        let start = if self.preview.0 == self.sel { self.preview.1 } else { 0 };
        let room = match self.fit.get().room {
            0 => PREVIEW_ROWS,
            room => room,
        };
        self.preview = (self.sel, page(rows.len(), start, room).2);
    }

    fn switch_tab(&mut self, delta: isize) {
        let tabs = self.tabs();
        let at = tabs.iter().position(|tab| *tab == self.tab).unwrap_or(0) as isize;
        let next = (at + delta).rem_euclid(tabs.len() as isize) as usize;
        self.tab = tabs[next];
        self.sel = 0;
        self.from = 0;
        // An empty list hands the focus back to the tab row.
        if self.focus == Focus::List && self.options().is_empty() {
            self.focus = Focus::Header;
        }
    }

    fn tabs_key(&mut self, key: KeyEvent, policy: &mut PermissionPolicy) -> KeyOutcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if self.focus == Focus::Search {
            match key.code {
                KeyCode::Esc if !self.query.is_empty() => {
                    let focused = self.options().get(self.sel).cloned();
                    self.query.clear();
                    self.query_cursor = 0;
                    self.refocus(focused);
                }
                KeyCode::Esc | KeyCode::Down | KeyCode::Enter => {
                    self.focus = if self.options().is_empty() { Focus::Header } else { Focus::List };
                }
                KeyCode::Up => self.focus = Focus::Header,
                _ => {
                    let focused = self.options().get(self.sel).cloned();
                    if super::panel::edit_text(&mut self.query, &mut self.query_cursor, key) {
                        self.refocus(focused);
                    }
                }
            }
            return KeyOutcome::Stay;
        }
        match key.code {
            KeyCode::Esc => return self.close_esc(),
            KeyCode::Left | KeyCode::BackTab => self.switch_tab(-1),
            KeyCode::Right | KeyCode::Tab => self.switch_tab(1),
            KeyCode::Down if self.focus == Focus::Header => {
                if !self.options().is_empty() {
                    self.focus = Focus::List;
                    self.sel = 0;
                    self.from = 0;
                }
            }
            KeyCode::Down | KeyCode::Char('j') if self.focus == Focus::List && !ctrl => self.next(),
            KeyCode::Char('n') if ctrl && self.focus == Focus::List => self.next(),
            KeyCode::Up | KeyCode::Char('k') if self.focus == Focus::List && !ctrl => self.previous(),
            KeyCode::Char('p') if ctrl && self.focus == Focus::List => self.previous(),
            KeyCode::Enter if self.focus == Focus::List => self.select(),
            KeyCode::Char('r') if self.tab == Tab::Recent && self.focus == Focus::List && !ctrl && !alt => {
                self.toggle_retry();
            }
            KeyCode::Char('o') if ctrl && self.tab == Tab::Recent && self.focus == Focus::List => {
                let width = crossterm::terminal::size().map(|(columns, _)| columns as usize).unwrap_or(80);
                self.page_preview(width);
            }
            KeyCode::Char(ch) if !ctrl && !alt => {
                if ch == '/' {
                    self.start_search(None);
                } else if !matches!(ch, 'j' | 'k' | 'm' | 'i' | 'r' | ' ') {
                    self.start_search(Some(ch));
                }
            }
            _ => {}
        }
        let _ = policy;
        KeyOutcome::Stay
    }

    fn start_search(&mut self, first: Option<char>) {
        let focused = self.options().get(self.sel).cloned();
        self.query.clear();
        if let Some(ch) = first {
            self.query.push(ch);
        }
        self.query_cursor = self.query.len();
        self.refocus(focused);
        // A tab without a search box keeps the header focused.
        if matches!(self.tab, Tab::Recent | Tab::Workspace) {
            self.focus = Focus::Header;
        } else {
            self.focus = Focus::Search;
        }
    }

    fn refocus(&mut self, focused: Option<Opt>) {
        let options = self.options();
        self.sel = focused.and_then(|opt| options.iter().position(|other| *other == opt)).unwrap_or(0);
        let visible = self.visible(options.len());
        if self.sel < self.from || self.sel >= self.from + visible {
            self.from = (self.sel + 1).saturating_sub(visible);
        }
        self.from = self.from.min(options.len().saturating_sub(visible));
    }

    fn visible(&self, count: usize) -> usize {
        let fit = self.fit.get();
        if self.tab == Tab::Recent && fit.key.2 == count && fit.listed > 0 {
            fit.listed.min(count)
        } else {
            count.min(self.list_visible.get().max(1)).max(1)
        }
    }

    fn next(&mut self) {
        let count = self.options().len();
        if count == 0 {
            return;
        }
        let visible = self.visible(count);
        self.from = window_from(self.from, self.sel, visible, count);
        if self.sel + 1 >= count {
            self.sel = 0;
            self.from = 0;
        } else {
            self.sel += 1;
            if self.sel >= self.from + visible {
                self.from = self.sel + 1 - visible;
            }
        }
    }

    fn previous(&mut self) {
        if self.sel == 0 {
            self.focus = Focus::Header;
            return;
        }
        let count = self.options().len();
        self.from = window_from(self.from, self.sel, self.visible(count), count);
        self.sel -= 1;
        if self.sel <= self.from {
            self.from = self.from.saturating_sub(1);
        }
    }

    fn select(&mut self) {
        let options = self.options();
        let Some(opt) = options.get(self.sel).cloned() else {
            return;
        };
        match opt {
            Opt::AddRule if self.tab == Tab::Auto => self.view = View::AutoPick { sel: 0 },
            Opt::AddRule => {
                if let Some(behavior) = self.tab.behavior() {
                    self.view = View::AddRule { behavior, text: String::new(), cursor: 0, error: None };
                }
            }
            Opt::Rule(index) => {
                let entry = self.entries[index].clone();
                self.view = if entry.source == Source::Flag {
                    View::Details { entry }
                } else {
                    View::Delete { entry, yes: false }
                };
            }
            Opt::Dir(path) => self.view = View::RemoveDir { path, yes: false },
            Opt::AddDir => {
                self.view = View::AddDir { text: String::new(), cursor: 0, error: None, suggestions: Vec::new(), pick: 0 }
            }
            Opt::AutoEntry(index) => {
                let entry = self.auto_entries[index].clone();
                self.auto_landing = Some(entry.key());
                self.view = View::AutoDetails { entry, sel: 0, status: None };
            }
            Opt::Denial(index) => self.toggle_approved(index),
            Opt::AutoBuiltins(section) => self.view = View::Builtins { section, sel: 0, status: None },
            Opt::AutoEnv => self.start_environment(),
        }
    }

    fn delete_rule(&mut self, entry: Entry, policy: &mut PermissionPolicy) {
        // The list lands on the rule after the deleted one, or the one before
        // when it was the last.
        let keys: Vec<String> = self
            .rule_options(entry.behavior)
            .iter()
            .filter_map(|opt| self.opt_key(opt))
            .collect();
        let at = keys.iter().position(|key| *key == entry.key());
        self.landing = at.and_then(|at| {
            if at + 1 < keys.len() {
                Some(keys[at + 1].clone())
            } else if at > 0 {
                Some(keys[at - 1].clone())
            } else {
                None
            }
        });
        if let Some(path) = self.settings_path(entry.source) {
            let behavior = entry.behavior.name();
            update_settings(&path, |root| {
                let Some(list) = root.pointer_mut(&format!("/permissions/{behavior}")).and_then(Value::as_array_mut)
                else {
                    return false;
                };
                let before = list.len();
                list.retain(|raw| {
                    raw.as_str().map_or(true, |raw| {
                        let (tool, content) = normalize(raw);
                        display(&tool, content.as_deref()) != entry.text
                    })
                });
                list.len() != before
            });
            if entry.source == Source::Local {
                crate::config::queue_local_settings_gitignore_rule(&self.cwd);
            }
        }
        let rules = entry.behavior.rules(policy);
        if let Some(at) = rules.iter().position(|rule| {
            let (tool, content) = normalize(&rule.raw);
            display(&tool, content.as_deref()) == entry.text
        }) {
            rules.remove(at);
            if entry.behavior == Behavior::Deny {
                policy.notify_schema_rules_changed();
            }
        }
        self.messages.push(named(&format!("Deleted {} rule ", entry.behavior.name()), &entry.text, ""));
        self.reload(policy);
        let landing = self.landing.clone();
        self.back(landing);
    }

    fn add_rule(&mut self, behavior: Behavior, tool: String, content: Option<String>, sel: usize, policy: &mut PermissionPolicy) {
        let text = display(&tool, content.as_deref());
        let (source, _, _) = DESTINATIONS[sel];
        if let Some(path) = self.settings_path(source) {
            let name = behavior.name();
            update_settings(&path, |root| {
                let existing: Vec<String> = root
                    .pointer(&format!("/permissions/{name}"))
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(Value::as_str)
                            .map(|raw| {
                                let (tool, content) = normalize(raw);
                                display(&tool, content.as_deref())
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                if existing.contains(&text) {
                    return false;
                }
                if !root.get("permissions").is_some_and(Value::is_object) {
                    root["permissions"] = json!({});
                }
                let permissions = &mut root["permissions"];
                if !permissions.get(name).is_some_and(Value::is_array) {
                    permissions[name] = json!([]);
                }
                if let Some(list) = permissions[name].as_array_mut() {
                    list.push(Value::String(text.clone()));
                }
                true
            });
            if source == Source::Local {
                crate::config::queue_local_settings_gitignore_rule(&self.cwd);
            }
        }
        let rules = behavior.rules(policy);
        if !rules.iter().any(|rule| rule.raw == text) {
            rules.push(Rule::parse(&text));
            if behavior == Behavior::Deny {
                policy.notify_schema_rules_changed();
            }
        }
        self.messages.push(named(&format!("Added {} rule ", behavior.name()), &text, ""));
        self.reload(policy);
        let landing = self.landing.clone();
        self.back(landing);
    }

    fn add_auto_rule(&mut self, section: usize, rule: String, policy: &mut PermissionPolicy) {
        let key = SECTIONS[section];
        let path = self.user_path();
        let mut full = 0;
        update_settings(&path, |root| {
            if !root.get("autoMode").is_some_and(Value::is_object) {
                root["autoMode"] = json!({});
            }
            let auto = &mut root["autoMode"];
            let mut values: Vec<Value> = auto
                .get(key)
                .and_then(Value::as_array)
                .map(|items| items.iter().filter(|item| item.is_string()).cloned().collect())
                .unwrap_or_default();
            let before = own_count(&values);
            if values.is_empty() && section != 3 {
                values.push(Value::String(SPLICE.into()));
            }
            values.push(Value::String(rule.clone()));
            if own_count(&values) > MAX_ENTRIES && own_count(&values) > before {
                full = before;
                return false;
            }
            auto[key] = Value::Array(values);
            true
        });
        self.messages.push(if full > 0 {
            named("Could not add ", &one_line(&rule), &format!(" \u{2014} {}", too_many(key, full)))
        } else {
            named(&format!("Added auto mode {} rule ", section_title(section).to_lowercase()), &one_line(&rule), "")
        });
        self.reload(policy);
        self.back(self.auto_landing.clone());
    }

    fn update_auto_rule(&mut self, entry: AutoEntry, rule: String, policy: &mut PermissionPolicy) {
        if rule == entry.text {
            self.back(self.auto_landing.clone());
            return;
        }
        let key = SECTIONS[entry.section];
        let path = self.user_path();
        let mut found = false;
        update_settings(&path, |root| {
            let Some(list) = root.pointer_mut(&format!("/autoMode/{key}")).and_then(Value::as_array_mut) else {
                return false;
            };
            if list.get(entry.index).and_then(Value::as_str) != Some(entry.text.as_str()) {
                return false;
            }
            list[entry.index] = Value::String(rule.clone());
            found = true;
            true
        });
        self.messages.push(if found {
            named(&format!("Updated auto mode {} rule ", section_title(entry.section).to_lowercase()), &one_line(&rule), "")
        } else {
            named("Could not update ", &one_line(&entry.text), &format!(" \u{2014} {CHANGED_ON_DISK}"))
        });
        self.reload(policy);
        self.back(self.auto_landing.clone());
    }

    fn delete_auto_rule(&mut self, entry: AutoEntry, policy: &mut PermissionPolicy) {
        let ordered: Vec<String> = self
            .ordered_auto()
            .into_iter()
            .filter(|&index| self.auto_entries[index].section != 3)
            .map(|index| self.auto_entries[index].key())
            .collect();
        let at = ordered.iter().position(|key| *key == entry.key()).unwrap_or(0);
        let key = SECTIONS[entry.section];
        let path = self.user_path();
        let mut found = false;
        update_settings(&path, |root| {
            let Some(list) = root.pointer_mut(&format!("/autoMode/{key}")).and_then(Value::as_array_mut) else {
                return false;
            };
            if list.get(entry.index).and_then(Value::as_str) != Some(entry.text.as_str()) {
                return false;
            }
            list.remove(entry.index);
            found = true;
            true
        });
        self.messages.push(if found {
            named(&format!("Deleted auto mode {} rule ", section_title(entry.section).to_lowercase()), &one_line(&entry.text), "")
        } else {
            named("Could not delete ", &one_line(&entry.text), &format!(" \u{2014} {CHANGED_ON_DISK}"))
        });
        self.reload(policy);
        let remaining: Vec<String> = self
            .ordered_auto()
            .into_iter()
            .filter(|&index| self.auto_entries[index].section != 3)
            .map(|index| self.auto_entries[index].key())
            .collect();
        self.auto_landing = if remaining.is_empty() { None } else { Some(remaining[at.min(remaining.len() - 1)].clone()) };
        self.back(self.auto_landing.clone());
    }

    pub(super) fn validate_dir(cwd: &Path, dirs: &[String], raw: &str) -> Result<String, Vec<Span<'static>>> {
        let path = super::image_paste::command_path(raw);
        let raw = path.as_ref();
        let bold = Style::default().add_modifier(Modifier::BOLD);
        if raw.is_empty() {
            return Err(vec![Span::raw("Please provide a directory path.")]);
        }
        let expanded = if raw == "~" {
            crate::platform::home_string()
        } else if let Some(rest) = raw.strip_prefix("~/") {
            format!("{}/{rest}", crate::platform::home_string())
        } else {
            raw.to_string()
        };
        let joined = cwd.join(&expanded);
        let absolute = lexical_normalize(&joined);
        let shown = absolute.display().to_string();
        match std::fs::metadata(&absolute) {
            Err(_) => {
                return Err(vec![Span::raw("Path "), Span::styled(shown, bold), Span::raw(" was not found.")]);
            }
            Ok(meta) if !meta.is_dir() => {
                let parent = absolute.parent().map(|p| p.display().to_string()).unwrap_or_default();
                return Err(vec![
                    Span::styled(raw.to_string(), bold),
                    Span::raw(" is not a directory. Did you mean to add the parent directory "),
                    Span::styled(parent, bold),
                    Span::raw("?"),
                ]);
            }
            Ok(_) => {}
        }
        let roots: Vec<String> = std::iter::once(cwd.display().to_string()).chain(dirs.iter().cloned()).collect();
        for (index, root) in roots.iter().enumerate() {
            let root_path = Path::new(root);
            if absolute.starts_with(root_path) {
                let original = index == 0;
                if absolute == root_path {
                    return Err(vec![
                        Span::styled(raw.to_string(), bold),
                        Span::raw(if original {
                            " is already the current working directory."
                        } else {
                            " is already added as a working directory."
                        }),
                    ]);
                }
                return Err(vec![
                    Span::styled(raw.to_string(), bold),
                    Span::raw(format!(
                        " is already accessible within {} ",
                        if original { "the current working directory" } else { "the additional working directory" }
                    )),
                    Span::styled(root.clone(), bold),
                    Span::raw("."),
                ]);
            }
        }
        Ok(shown)
    }

    pub fn lines(&self, width: usize, height: usize, fullscreen: bool, theme: &Theme) -> Vec<Line<'static>> {
        let accent = Style::default().fg(theme.suggestion);
        let warning = Style::default().fg(theme.warning);
        // The pane's text width: two columns of padding each side, the
        // same in both renderers.
        let pane = width.saturating_sub(4).max(1);
        let (body, rule_style) = match &self.view {
            View::Tabs => (self.tabs_body(width, height, fullscreen, theme), Style::default()),
            View::AddRule { behavior, text, cursor, error } => (self.add_rule_body(*behavior, text, *cursor, error.as_deref(), pane, theme), accent),
            View::Destination { behavior, tool, content, sel } => {
                (self.destination_body(*behavior, tool, content.as_deref(), *sel, pane, theme), accent)
            }
            View::AddDir { text, cursor, error, suggestions, pick } => {
                (self.add_dir_body(text, *cursor, error.as_ref(), suggestions, *pick, pane, theme), accent)
            }
            View::RemoveDir { path, yes } => (self.remove_dir_body(path, *yes, pane, theme), warning),
            View::AutoPick { sel } => (self.auto_pick_body(*sel, pane, theme), accent),
            View::AutoInput { section, text, cursor, error, editing } => {
                (self.auto_input_body(*section, text, *cursor, error.as_deref(), editing.is_some(), pane, theme), accent)
            }
            View::Delete { entry, yes } => (self.delete_body(entry, *yes, pane, theme), warning),
            View::Details { entry } => (self.details_body(entry, pane, theme), Style::default()),
            View::AutoDetails { entry, sel, status } => {
                (self.auto_details_body(entry, *sel, status.as_deref(), pane, theme), Style::default())
            }
            View::AutoDelete { entry, yes } => (self.auto_delete_body(entry, *yes, pane, theme), warning),
            View::Builtins { section, sel, status } => {
                (self.builtins_body(*section, *sel, status.as_deref(), pane, theme), Style::default())
            }
            View::BuiltinConfirm { section, yes } => (self.builtin_confirm_body(*section, *yes, pane, theme), warning),
            View::EnvConfirm { yes } => (self.env_confirm_body(*yes, pane, theme), warning),
            View::EnvProblem { problem, reopen, sel, .. } => (self.env_problem_body(problem, *reopen, *sel, pane, theme), Style::default()),
        };
        let mut out = vec![if fullscreen {
            Line::from(Span::styled("\u{2594}".repeat(width), rule_style))
        } else {
            Line::from(Span::styled("\u{2500}".repeat(width), rule_style))
        }];
        for line in body {
            let line = clip(line, width.saturating_sub(2));
            if line.width() == 0 {
                out.push(Line::default());
                continue;
            }
            let mut spans = vec![Span::raw("  ")];
            spans.extend(line.spans);
            out.push(Line::from(spans));
        }
        out
    }

    fn avail(&self, width: usize) -> usize {
        let text_tab = matches!(self.tab, Tab::Recent | Tab::Auto | Tab::Workspace);
        if text_tab {
            width.saturating_sub(4).max(1)
        } else {
            width.saturating_sub(6).max(1)
        }
    }

    fn header(&self, avail: usize, theme: &Theme) -> Vec<Line<'static>> {
        // The title is bold in the text colour (`permissions.cl`: `2-12 1`).
        let title_style = Style::default().add_modifier(Modifier::BOLD);
        let tabs = self.tabs();
        let at = tabs.iter().position(|tab| *tab == self.tab).unwrap_or(0);
        let mut items: Vec<Span<'static>> = vec![Span::styled("Permissions".to_string(), title_style)];
        for (index, tab) in tabs.iter().enumerate() {
            let steps = super::hit::tab_steps(KeyCode::Right, at, index, tabs.len());
            let mut keys = Vec::new();
            match self.focus {
                Focus::Search => {
                    keys.push(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
                    keys.extend(steps);
                }
                Focus::List => {
                    let climb = if steps.is_empty() { self.sel + 1 } else { 1 };
                    keys.extend(steps);
                    keys.extend(super::hit::presses(KeyCode::Up, climb));
                }
                Focus::Header => keys.extend(steps),
            }
            items.push(super::hit::tab(tab.title(), *tab == self.tab, self.focus == Focus::Header, theme.suggestion, theme, Some(keys)));
        }
        // The tabs wrap in their own column right of the title, so a second
        // row lines up under the first tab (`narrow.*:perm`: `Allow` under
        // `Recently blocked`).
        let column = items[0].width() + 1;
        let mut lines: Vec<Line<'static>> = Vec::new();
        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut used = 0usize;
        for item in items {
            let w = item.width();
            if used > column && used + 1 + w > avail {
                lines.push(Line::from(std::mem::take(&mut spans)));
                spans.push(Span::raw(" ".repeat(column)));
                used = column;
            } else if used > 0 {
                spans.push(Span::raw(" "));
                used += 1;
            }
            spans.push(item);
            used += w;
        }
        lines.push(Line::from(spans));
        lines
    }

    fn footer_text(&self, width: usize) -> String {
        use super::hints::{list_select, row, Declaration, Hint};
        if self.focus == Focus::List && self.tab == Tab::Recent {
            return self.denial_footer();
        }
        let count = self.options().len();
        let mut declarations = Vec::new();
        if self.focus == Focus::Search {
            if count == 0 {
                declarations.push(Declaration::empty_list());
            }
            declarations.push(Declaration {
                typing: true,
                ..Declaration::inside(vec![
                    Hint { needs_rows: true, ..Hint::on("down", "navigate") },
                    Hint::on("escape", if self.query.is_empty() { "go back" } else { "clear" }),
                ])
            });
        } else {
            let mut own = Vec::new();
            if self.focus == Focus::Header && (self.tab != Tab::Recent || !self.denials.is_empty()) {
                own.push(Hint::on("down", "navigate"));
            }
            own.push(Hint { on: vec!["left".into(), "right".into()], hint: Some("switch".into()), ..Hint::default() });
            if !matches!(self.tab, Tab::Recent | Tab::Workspace) {
                own.push(Hint::on("/", "search"));
            }
            if self.tab == Tab::Recent {
                let (approved, retry) = self.marks();
                if let Some(escape) = denial_escape(retry.len(), approved.len(), self.mid_turn.get()) {
                    own.push(Hint::on("escape", &escape));
                }
            }
            declarations.push(Declaration::inside(own));
            if self.focus == Focus::List {
                declarations.push(list_select(count));
            }
        }
        row(&declarations, Some("select"), None, Some("close"), Some(width)).text
    }

    fn marks(&self) -> (&std::collections::BTreeSet<usize>, &std::collections::BTreeSet<usize>) {
        static NONE: std::collections::BTreeSet<usize> = std::collections::BTreeSet::new();
        if self.unmarked.get() { (&NONE, &NONE) } else { (&self.approved, &self.retry) }
    }

    fn note_size(&self, rows: usize, columns: usize) {
        let Some((was_rows, was_columns)) = self.size.replace(Some((rows, columns))) else {
            return;
        };
        let (approved, retry) = self.marks();
        if !self.screen_reader && approved.len() + retry.len() > 0 && (rows < was_rows || columns < was_columns) {
            self.unmarked.set(true);
            self.shrank.set(true);
        }
    }

    fn denial_footer(&self) -> String {
        let (approved, retry) = self.marks();
        let escape = denial_escape(retry.len(), approved.len(), self.mid_turn.get());
        let mut hints = Vec::new();
        if escape.is_none() {
            hints.push("\u{2191}/\u{2193} to navigate".to_string());
        }
        hints.push("r to retry".to_string());
        hints.push("enter to approve".to_string());
        hints.push(format!("esc to {}", escape.as_deref().unwrap_or("close")));
        crate::keybindings::byline(&hints)
    }

    fn select_cap(&self, height: usize, fullscreen: bool) -> usize {
        let viewport = if fullscreen { height.saturating_sub(3) } else { height };
        let reserve = if self.tab == Tab::Auto { 15 } else { 13 };
        let cap = viewport.saturating_sub(reserve).clamp(3, VISIBLE);
        cap.min(viewport.saturating_sub(8).max(1))
    }

    fn tabs_body(&self, width: usize, height: usize, fullscreen: bool, theme: &Theme) -> Vec<Line<'static>> {
        if self.tab == Tab::Recent {
            self.note_size(height, width);
        }
        let dim = theme.dim_style();
        let avail = self.avail(width);
        let pane = width.saturating_sub(4).max(1);
        let mut out = self.header(pane, theme);
        out.push(Line::default());
        let footer = wrap_ansi(&self.footer_text(pane), pane, false);
        let search = |out: &mut Vec<Line<'static>>| {
            out.push(Line::default());
            out.push(Line::from(super::panel::search_spans(&self.query, self.query_cursor, self.focus == Focus::Search, "type to search", theme)));
            out.push(Line::default());
        };
        match self.tab {
            Tab::Recent if !self.denials.is_empty() => {
                // The panel's own rows around the list: the rule, the tabs
                // and the footer with the blanks between.
                let outer = 1 + out.len() + 1 + footer.len();
                out.extend(self.denials_body(width, pane, outer, height, theme));
            }
            Tab::Recent => {
                for row in wrap_ansi(
                    "No recent blocks. Commands auto mode blocks will appear here.",
                    avail,
                    false,
                ) {
                    out.push(Line::from(spaced(row, dim)));
                }
            }
            Tab::Allow | Tab::Ask | Tab::Deny => {
                let behavior = self.tab.behavior().unwrap();
                for row in wrap_ansi(behavior.description(self.auto_mode), avail, false) {
                    out.push(Line::from(row));
                }
                search(&mut out);
                // A plain label longer than the pane wraps under itself.
                out.extend(self.select_rows(&self.options(), width, self.select_cap(height, fullscreen), Some(pane), theme));
            }
            Tab::Auto => {
                let desc = "Extra rules for auto mode. Rules are plain sentences; new rules are saved to your user settings.";
                for row in wrap_ansi(desc, avail, true) {
                    out.push(Line::from(row));
                }
                search(&mut out);
                out.extend(self.select_rows(&self.options(), width, self.select_cap(height, fullscreen), None, theme));
            }
            Tab::Workspace => {
                for row in wrap_ansi(
                    "Claude Code can read files in the workspace, and make edits when auto-accept edits is on.",
                    avail,
                    true,
                ) {
                    out.push(Line::from(row));
                }
                out.push(Line::default());
                out.extend(self.started_in_rows(avail));
                out.push(Line::default());
                out.extend(self.select_rows(&self.options(), width, self.select_cap(height, fullscreen), None, theme));
            }
        }
        out.push(Line::default());
        for row in footer {
            out.push(Line::from(spaced(row, dim)));
        }
        out
    }

    fn denials_body(&self, width: usize, pane: usize, outer: usize, height: usize, theme: &Theme) -> Vec<Line<'static>> {
        let dim = theme.dim_style();
        let accent = Style::default().fg(theme.suggestion);
        let mut out = vec![Line::from("Commands auto mode recently blocked. Approving adds no rule.")];
        let count = self.denials.len();
        let number_width = count.to_string().len() + 1;
        let (approved, retry) = self.marks();
        let suffix = |index: usize| {
            if retry.contains(&index) {
                " (retry)"
            } else if !self.screen_reader {
                ""
            } else if approved.contains(&index) {
                " (approved)"
            } else if self.denials.get(index).and_then(unreadable).is_some() {
                " (can't be approved)"
            } else {
                ""
            }
        };
        let label_width = (0..count)
            .map(|index| 2 + one_line(&self.denials[index].display).width() + suffix(index).width())
            .max()
            .unwrap_or(0);
        let lead = 2 + number_width + 1 + label_width + 2;
        let reasons: Vec<Vec<String>> = self
            .denials
            .iter()
            .map(|denial| {
                let reason = denial.reason.split_whitespace().collect::<Vec<_>>().join(" ");
                if reason.is_empty() { Vec::new() } else { wrap_ansi(&reason, pane.saturating_sub(lead).max(1), false) }
            })
            .collect();
        let pointer = self.focus == Focus::List;
        let calls = |n: usize| if n == 1 { "call" } else { "calls" };
        let escape = if !retry.is_empty() {
            Some(if self.mid_turn.get() {
                format!("   Esc will tell Claude about {} blocked {} at your next prompt", retry.len(), calls(retry.len()))
            } else {
                format!("   Esc will retry {} blocked {}", retry.len(), calls(retry.len()))
            })
        } else if !approved.is_empty() {
            Some(format!("   Esc will approve {} blocked {}", approved.len(), calls(approved.len())))
        } else {
            None
        };
        let pending = usize::from(escape.is_some());
        let command = if pointer && !self.screen_reader { self.denials.get(self.sel).and_then(|denial| denial.command.as_deref()) } else { None };
        let preview = command.map(|command| preview_rows(command, width));
        let refusal = command.and_then(|_| self.denials.get(self.sel)).and_then(unreadable);
        let chrome = |listed: usize| {
            let from = window_from(self.from, self.sel, listed, count);
            let list: usize = reasons[from..from + listed].iter().map(|rows| rows.len().max(1)).sum();
            let more = usize::from(listed < count);
            let preview = preview.as_ref().map_or(0, |_| usize::from(pending == 0) + 2 + usize::from(refusal.is_some()));
            1 + outer + 2 + list + more + usize::from(pending > 0) + preview
        };
        let available = height.saturating_sub(1);
        let key = (height, width, count, preview.is_some());
        let fit = self.fit.get();
        let start = if fit.key == key && fit.listed > 0 { fit.listed.min(count) } else { count.min(VISIBLE) };
        let listed = if preview.is_some() {
            fit_listed(count, start, |listed| (chrome(listed) + 2).saturating_sub(available))
        } else {
            start
        };
        let room = available.saturating_sub(chrome(listed)).clamp(2, PREVIEW_ROWS);
        let short = preview.is_some() && chrome(listed) + 1 > available;
        self.fit.set(Fit { key, listed, room, short });
        let lead_note = format!(
            "{}{}",
            if self.shrank.get() { "Marks cleared: terminal shrank. " } else { "" },
            if short { refused(TOO_SHORT) } else { String::new() }
        );
        let lead_note = lead_note.trim();
        if !lead_note.is_empty() {
            out.insert(0, Line::from(ellipsize(lead_note, pane.max(1))));
        }
        // In screen-reader mode each row's call and refusal come first.
        if self.screen_reader {
            for (index, denial) in self.denials.iter().enumerate() {
                let input = denial.command.as_deref().is_none_or(|command| command.trim().is_empty());
                out.push(Line::from(format!("{} for row {}:", if input { "Input" } else { "Command" }, index + 1)));
                match denial.command.as_deref().filter(|command| !command.trim().is_empty()) {
                    Some(command) => out.extend(preview_rows(command, width).0.into_iter().map(Line::from)),
                    None => out.push(Line::from(denial.raw_input.clone().filter(|_| denial.command.is_none()).unwrap_or_else(|| "Input not shown".into()))),
                }
                if let Some(reason) = unreadable(denial) {
                    out.push(Line::from(reason));
                }
            }
        }
        if lead_note.is_empty() {
            out.push(Line::default());
        }
        let from = window_from(self.from, self.sel, listed, count);
        let to = from + listed;
        for index in from..to {
            let denial = &self.denials[index];
            let focused = pointer && index == self.sel;
            let gutter = if focused {
                Span::styled("\u{276f}", accent)
            } else if index == from && from > 0 {
                Span::styled("\u{2191}", dim)
            } else if index + 1 == to && to < count {
                Span::styled("\u{2193}", dim)
            } else {
                Span::raw(" ")
            };
            let (mark, mark_style) = if approved.contains(&index) {
                ("\u{2714}", Style::default().fg(theme.success))
            } else {
                ("\u{2718}", Style::default().fg(theme.error))
            };
            let name = one_line(&denial.display);
            let used = 2 + name.width() + suffix(index).width();
            let mut spans = vec![
                gutter,
                Span::raw(" "),
                Span::styled(format!("{:<number_width$} ", format!("{}.", index + 1)), dim),
                Span::styled(format!("{mark} "), mark_style),
                Span::styled(name, if focused { accent } else { Style::default() }),
                Span::styled(suffix(index), dim),
            ];
            if let Some(first) = reasons[index].first() {
                spans.push(Span::raw(" ".repeat(label_width - used + 2)));
                spans.push(Span::styled(first.clone(), dim));
            }
            out.push(Line::from(spans));
            for row in reasons[index].iter().skip(1) {
                let mut spans = vec![Span::raw(" ".repeat(lead))];
                spans.extend(spaced(row, dim));
                out.push(Line::from(spans));
            }
        }
        // A cut list keeps a row under it, blank once the last denial shows.
        if listed < count {
            let below = count - to;
            out.push(if below == 0 {
                Line::default()
            } else {
                Line::from(Span::styled(format!("   \u{2026} +{below} blocked {}", if below == 1 { "command" } else { "commands" }), dim))
            });
        }
        if let Some(escape) = escape {
            out.push(Line::from(Span::styled(escape, dim)));
        }
        if let Some((rows, gutter, _, columns)) = preview {
            if pending == 0 {
                out.push(Line::default());
            }
            let rule = Line::from(Span::styled("\u{254c}".repeat(pane), Style::default().fg(theme.subtle)));
            out.push(rule.clone());
            let start = if self.preview.0 == self.sel { self.preview.1 } else { 0 };
            let (start, shown, _) = page(rows.len(), start, room);
            for row in &rows[start..start + shown] {
                let mut spans = vec![Span::raw(" ")];
                if gutter {
                    spans.push(Span::styled("\u{2502}", Style::default().add_modifier(Modifier::DIM)));
                    spans.push(Span::raw(" "));
                }
                spans.push(Span::raw(row.clone()));
                out.push(Line::from(spans));
            }
            let below = rows.len() - start - shown;
            if below > 0 || start > 0 {
                out.push(Line::from(Span::styled(format!(" {}", preview_more(below, start, columns)), dim)));
            }
            if let Some(reason) = &refusal {
                out.push(Line::from(Span::styled(ellipsize(reason, pane.max(1)), dim)));
            }
            out.push(rule);
        }
        out
    }

    fn started_in_rows(&self, avail: usize) -> Vec<Line<'static>> {
        const LABEL_TEXT: &str = "Started in:";
        let column = LABEL_TEXT.width() + 2;
        let cwd = self.cwd.display().to_string();
        wrap_ansi(&cwd, avail.saturating_sub(column).max(1), false)
            .into_iter()
            .enumerate()
            .map(|(row, text)| {
                let lead = if row == 0 {
                    vec![Span::styled(LABEL_TEXT, Style::default().add_modifier(Modifier::BOLD)), Span::raw("  ")]
                } else {
                    vec![Span::raw(" ".repeat(column))]
                };
                Line::from(lead.into_iter().chain(std::iter::once(Span::raw(text))).collect::<Vec<_>>())
            })
            .collect()
    }

    fn select_rows(&self, options: &[Opt], width: usize, cap: usize, wrap_at: Option<usize>, theme: &Theme) -> Vec<Line<'static>> {
        const LEAD: usize = 2;
        let dim = theme.dim_style();
        let accent = Style::default().fg(theme.suggestion);
        let count = options.len();
        if count == 0 {
            self.list_visible.set(cap.max(1));
            return Vec::new();
        }
        let fit = count.min(cap.max(1));
        let more_rows = fit < count && fit >= 3;
        let visible = if more_rows { fit - 1 } else { fit };
        self.list_visible.set(visible);
        let from = self.from.min(count - visible);
        let to = from + visible;
        let env_width = width.saturating_sub(4).saturating_sub(4 + count.to_string().len() + 2 + LABEL).max(1);
        let mut out = Vec::new();
        if more_rows && from > 0 {
            let mut spans = vec![Span::raw("  ")];
            spans.extend(spaced(format!("\u{2191} {from} more"), dim));
            out.push(Line::from(spans));
        }
        for index in from..to {
            let focused = self.focus == Focus::List && index == self.sel;
            let idle = self.focus == Focus::Header && index == self.sel;
            let gutter = if focused {
                Span::styled("\u{276f}", accent)
            } else if idle {
                Span::styled("\u{276f}", dim)
            } else if !more_rows && index == from && from > 0 {
                Span::styled("\u{2191}", dim)
            } else if !more_rows && index + 1 == to && to < count {
                Span::styled("\u{2193}", dim)
            } else {
                Span::raw(" ")
            };
            let mut label_rows = self.option_label(&options[index], focused, env_width, theme);
            if let (Some(cap), [only]) = (wrap_at, label_rows.as_slice()) {
                let style = only.first().map_or(Style::default(), |span| span.style);
                let text: String = only.iter().map(|span| span.content.as_ref()).collect();
                let room = cap.saturating_sub(LEAD).max(1);
                if text.width() > room {
                    label_rows = wrap_ansi(&text, room, false).into_iter().map(|row| spaced(row, style)).collect();
                }
            }
            let mut rows = Vec::new();
            for (row, label) in label_rows.into_iter().enumerate() {
                let mut spans = if row == 0 { vec![gutter.clone(), Span::raw(" ")] } else { vec![Span::raw(" ".repeat(LEAD))] };
                spans.extend(label);
                rows.push(Line::from(spans));
            }
            super::hit::tag_rows(&mut rows, &super::hit::Target::option("permissions", self.option_keys(index)), 0, 0);
            out.extend(rows);
        }
        if more_rows && to < count {
            let mut spans = vec![Span::raw("  ")];
            spans.extend(spaced(format!("\u{2193} {} more", count - to), dim));
            out.push(Line::from(spans));
        }
        out
    }

    fn option_keys(&self, index: usize) -> Vec<KeyEvent> {
        let (mut keys, from) = match self.focus {
            Focus::List => (Vec::new(), self.sel),
            Focus::Search => (super::hit::presses(KeyCode::Down, 1), self.sel),
            Focus::Header => (super::hit::presses(KeyCode::Down, 1), 0),
        };
        if index >= from {
            keys.extend(super::hit::presses(KeyCode::Down, index - from));
        } else {
            keys.extend(super::hit::presses(KeyCode::Up, from - index));
        }
        keys.push(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        keys
    }

    fn option_label(&self, opt: &Opt, focused: bool, env_width: usize, theme: &Theme) -> Vec<Vec<Span<'static>>> {
        let dim = theme.dim_style();
        let label_style = if focused { Style::default().fg(theme.suggestion) } else { Style::default() };
        let section_style = |section: usize| match section {
            0 => Style::default().fg(theme.success),
            1 => Style::default().fg(theme.warning),
            2 => Style::default().fg(theme.error),
            _ => Style::default(),
        };
        match opt {
            Opt::Denial(index) => vec![vec![Span::styled(one_line(&self.denials[*index].display), label_style)]],
            Opt::AddRule => vec![vec![Span::styled("Add a new rule\u{2026}", label_style)]],
            Opt::Rule(index) => vec![vec![Span::styled(one_line(&self.entries[*index].text), label_style)]],
            Opt::Dir(path) => vec![vec![Span::styled(one_line(path), label_style)]],
            Opt::AddDir => vec![vec![Span::styled("Add directory\u{2026}", label_style)]],
            Opt::AutoBuiltins(section) => {
                let state = self.controls[*section];
                let from = match state.control {
                    Control::Other(source) => format!(" \u{b7} from {}", source.name()),
                    Control::Empty | Control::User => String::new(),
                };
                let (glyph, glyph_style) = if state.enabled { ("\u{2714}", Style::default().fg(theme.success)) } else { ("\u{25ef}", Style::default()) };
                vec![vec![
                    Span::styled(format!("{:<LABEL$}", section_title(*section)), section_style(*section)),
                    Span::styled(glyph, glyph_style),
                    Span::raw(" Built-in rules"),
                    Span::styled(
                        format!(
                            " \u{b7} {} \u{b7} {}{from}",
                            self.builtins[*section].len(),
                            if state.enabled { "on" } else { "off" }
                        ),
                        dim,
                    ),
                ]]
            }
            Opt::AutoEntry(index) => {
                let entry = &self.auto_entries[*index];
                let mut rows = word_rows(&one_line(&entry.text), env_width);
                if rows.len() > 3 {
                    let extra = rows.len() - 3;
                    rows.truncate(3);
                    rows.push(more_lines(extra));
                }
                let title = section_title(entry.section);
                let label = match entry.source.tag() {
                    Some(tag) => vec![
                        Span::styled(title, section_style(entry.section)),
                        Span::styled(format!("{:<width$}", format!(" \u{b7} {tag}"), width = LABEL.saturating_sub(title.width())), dim),
                    ],
                    None => vec![Span::styled(format!("{title:<LABEL$}"), section_style(entry.section))],
                };
                rows.into_iter()
                    .enumerate()
                    .map(|(row, text)| {
                        if row == 0 {
                            let mut spans = label.clone();
                            spans.push(Span::raw(text));
                            spans
                        } else {
                            vec![Span::raw(" ".repeat(LABEL)), Span::raw(text)]
                        }
                    })
                    .collect()
            }
            Opt::AutoEnv => {
                let lines = self.environment_lines();
                let state = self.controls[3];
                let sources: Vec<AutoSource> = AUTO_SOURCES
                    .into_iter()
                    .filter(|source| self.auto_entries.iter().any(|entry| entry.section == 3 && entry.source == *source))
                    .collect();
                let summary = if sources.is_empty() {
                    let kept = match state.control {
                        Control::Other(source) => format!(" \u{b7} kept by {}", source.name()),
                        Control::Empty | Control::User => String::new(),
                    };
                    format!("Built-in default document{kept} \u{b7} enter to edit")
                } else {
                    let action = if !sources.iter().any(|source| *source != AutoSource::User) {
                        "enter to edit"
                    } else if sources.contains(&AutoSource::User) {
                        "enter to edit your entries"
                    } else {
                        "enter to add your own"
                    };
                    format!(
                        "{} the built-in default \u{b7} from {} \u{b7} {action}",
                        if state.enabled { "Extends" } else { "Replaces" },
                        sources.iter().map(|source| source.name()).collect::<Vec<_>>().join(" and ")
                    )
                };
                let mut rows = vec![vec![
                    Span::raw(format!("{:<LABEL$}", "Environment")),
                    Span::styled(ellipsize(&summary, env_width), dim),
                ]];
                for (tag, text) in lines.iter().take(ENV_PREVIEW) {
                    let lead = match tag {
                        Some(tag) => format!("{:<LABEL$}", format!(" \u{b7} {tag}")),
                        None => " ".repeat(LABEL),
                    };
                    rows.push(vec![Span::styled(format!("{lead}{}", ellipsize(text, env_width)), dim)]);
                }
                if lines.len() > ENV_PREVIEW {
                    let rest = lines.len() - ENV_PREVIEW;
                    rows.push(vec![Span::styled(format!("{}{}", " ".repeat(LABEL), more_lines(rest)), dim)]);
                }
                rows
            }
        }
    }

    fn title(&self, text: &str, style: Style) -> Vec<Line<'static>> {
        vec![Line::from(Span::styled(text.to_string(), style.add_modifier(Modifier::BOLD))), Line::default()]
    }

    fn input_box(&self, text: &str, cursor: usize, placeholder: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let dim = theme.dim_style();
        let border = Style::default().add_modifier(Modifier::DIM);
        let inner = width.saturating_sub(2);
        let room = inner.saturating_sub(2).max(1);
        let reversed = Style::default().add_modifier(Modifier::REVERSED);
        let mut rows: Vec<Vec<Span<'static>>> = Vec::new();
        if text.is_empty() {
            let mut chars = placeholder.chars();
            let first = chars.next().map(String::from).unwrap_or_default();
            rows.push(vec![Span::styled(first, reversed), Span::styled(chars.as_str().to_string(), dim)]);
        } else {
            let mut current: Vec<Span<'static>> = Vec::new();
            let mut used = 0;
            let mut offset = 0;
            for grapheme in bun_width::graphemes::graphemes(text) {
                if grapheme == "\n" {
                    if offset == cursor {
                        current.push(Span::styled(" ", reversed));
                    }
                    rows.push(std::mem::take(&mut current));
                    used = 0;
                    offset += 1;
                    continue;
                }
                let w = bun_width::width(grapheme);
                if used + w > room {
                    rows.push(std::mem::take(&mut current));
                    used = 0;
                }
                let style = if offset == cursor { reversed } else { Style::default() };
                current.push(Span::styled(grapheme.to_string(), style));
                used += w;
                offset += grapheme.len();
            }
            if cursor >= text.len() {
                if used + 1 > room {
                    rows.push(std::mem::take(&mut current));
                }
                current.push(Span::styled(" ", reversed));
            }
            rows.push(current);
        }
        let mut out = vec![Line::from(Span::styled(format!("\u{256d}{}\u{256e}", "\u{2500}".repeat(inner)), border))];
        for row in rows {
            let used: usize = row.iter().map(|span| span.content.width()).sum();
            let mut spans = vec![Span::styled("\u{2502}", border), Span::raw(" ")];
            spans.extend(row);
            spans.push(Span::raw(" ".repeat(inner.saturating_sub(1 + used))));
            spans.push(Span::styled("\u{2502}", border));
            out.push(Line::from(spans));
        }
        out.push(Line::from(Span::styled(format!("\u{2570}{}\u{256f}", "\u{2500}".repeat(inner)), border)));
        out
    }

    fn guide(&self, text: &str, theme: &Theme) -> Line<'static> {
        Line::from(Span::styled(text.to_string(), theme.dim_style().add_modifier(Modifier::ITALIC)))
    }

    fn add_rule_body(&self, behavior: Behavior, text: &str, cursor: usize, error: Option<&str>, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let avail = width.max(1);
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let mut out = self.title(&format!("Add {} permission rule", behavior.name()), Style::default().fg(theme.suggestion));
        for row in wrap_ansi("Permission rules are a tool name, optionally followed by a specifier in parentheses.", avail, false) {
            out.push(Line::from(row));
        }
        out.push(Line::from(vec![
            Span::raw("e.g., "),
            Span::styled("WebFetch", bold),
            Span::raw(" or "),
            Span::styled("Bash(ls *)", bold),
        ]));
        out.push(Line::default());
        out.extend(self.input_box(text, cursor, "Enter permission rule\u{2026}", avail, theme));
        if let Some(error) = error {
            out.extend(wrap_spans(&[Span::raw(error.to_string())], avail, Style::default().fg(theme.error)));
        }
        out.push(Line::default());
        out.push(Line::default());
        out.push(self.guide("enter to submit \u{b7} esc to cancel", theme));
        out
    }

    fn rule_description(&self, tool: &str, content: Option<&str>, theme: &Theme) -> Option<Line<'static>> {
        let dim = theme.dim_style();
        let bold = dim.add_modifier(Modifier::BOLD);
        let (prefix, emphasis, suffix) = describe(tool, content)?;
        let mut spans = vec![Span::styled(prefix, dim)];
        if let Some(emphasis) = emphasis {
            spans.push(Span::styled(emphasis, bold));
        }
        if let Some(suffix) = suffix {
            spans.push(Span::styled(suffix, dim));
        }
        Some(Line::from(spans))
    }

    fn destination_body(&self, behavior: Behavior, tool: &str, content: Option<&str>, sel: usize, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let dim = theme.dim_style();
        let accent = Style::default().fg(theme.suggestion);
        let mut out = self.title(&format!("Add {} permission rule", behavior.name()), Style::default().fg(theme.suggestion));
        out.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(one_line(&display(tool, content)), Style::default().add_modifier(Modifier::BOLD)),
        ]));
        if let Some(line) = self.rule_description(tool, content, theme) {
            let mut spans = vec![Span::raw("  ")];
            spans.extend(line.spans);
            out.push(Line::from(spans));
        }
        out.push(Line::default());
        out.push(Line::default());
        out.push(Line::from("Where should this rule be saved?"));
        let label_width = DESTINATIONS.iter().map(|(_, label, _)| label.width()).max().unwrap_or(0);
        let lead = 2 + 3 + label_width + 2;
        for (index, (_, label, description)) in DESTINATIONS.iter().enumerate() {
            let focused = index == sel;
            let first = out.len();
            for (row, text) in wrap_ansi(description, width.saturating_sub(lead).max(1), false).into_iter().enumerate() {
                if row > 0 {
                    out.push(Line::from(vec![Span::raw(" ".repeat(lead)), Span::styled(text, dim)]));
                    continue;
                }
                out.push(Line::from(vec![
                    if focused { Span::styled("\u{276f}", accent) } else { Span::raw(" ") },
                    Span::raw(" "),
                    Span::styled(format!("{}. ", index + 1), dim),
                    Span::styled(format!("{label:<label_width$}"), if focused { accent } else { Style::default() }),
                    Span::raw("  "),
                    Span::styled(text, dim),
                ]));
            }
            let digit = char::from(b'1' + index as u8);
            super::hit::tag_rows(&mut out[first..], &super::hit::Target::option("permissions-destination", vec![KeyEvent::new(KeyCode::Char(digit), KeyModifiers::NONE)]), 0, 0);
        }
        out.push(Line::default());
        out.push(Line::default());
        out.push(self.guide(&crate::keybindings::confirm_guide(), theme));
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn add_dir_body(
        &self,
        text: &str,
        cursor: usize,
        error: Option<&Vec<Span<'static>>>,
        suggestions: &[(String, String)],
        pick: usize,
        width: usize,
        theme: &Theme,
    ) -> Vec<Line<'static>> {
        let dim = theme.dim_style();
        let accent = Style::default().fg(theme.suggestion);
        let avail = width.max(1);
        let mut out = self.title("Add directory to workspace", Style::default().fg(theme.suggestion));
        for row in wrap_ansi(
            "Claude Code will be able to read files in this directory and make edits when auto-accept edits is on.",
            avail,
            false,
        ) {
            out.push(Line::from(spaced(row, dim)));
        }
        out.push(Line::default());
        out.push(Line::from("Enter the path to the directory:"));
        out.push(Line::default());
        out.extend(self.input_box(text, cursor, "Directory path\u{2026}", avail, theme));
        if !suggestions.is_empty() {
            let name_width = suggestions.iter().map(|(name, _)| name.width() + 1).max().unwrap_or(0) + 3;
            for (index, (name, _)) in suggestions.iter().enumerate() {
                let focused = index == pick;
                out.push(Line::from(vec![
                    if focused { Span::styled("\u{276f}", accent) } else { Span::raw(" ") },
                    Span::raw(" "),
                    Span::styled(
                        format!("{:<name_width$}", format!("{}/", one_line(name))),
                        if focused { accent } else { Style::default() },
                    ),
                    Span::styled("directory", dim),
                ]));
            }
            out.push(Line::default());
        }
        if let Some(error) = error {
            out.extend(wrap_spans(error, avail, Style::default().fg(theme.error)));
        }
        out.push(Line::default());
        out.push(self.guide("tab to complete \u{b7} enter to add \u{b7} esc to cancel", theme));
        out
    }

    fn dir_suggestions(&self, text: &str) -> Vec<(String, String)> {
        if text.is_empty() {
            return Vec::new();
        }
        let expanded = if text == "~" {
            format!("{}/", crate::platform::home_string())
        } else if let Some(rest) = text.strip_prefix("~/") {
            format!("{}/{rest}", crate::platform::home_string())
        } else {
            text.to_string()
        };
        let (dir, prefix) = match expanded.rfind('/') {
            Some(at) => (expanded[..=at].to_string(), expanded[at + 1..].to_string()),
            None => (String::new(), expanded.clone()),
        };
        let dir = lexical_normalize(&self.cwd.join(&dir));
        let prefix = prefix.to_lowercase();
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return Vec::new();
        };
        entries
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
            .filter(|name| !name.starts_with('.') && name.to_lowercase().starts_with(&prefix))
            .take(10)
            .map(|name| {
                let path = dir.join(&name).display().to_string();
                (name, path)
            })
            .collect()
    }

    fn choices(&self, labels: &[&str], sel: usize, theme: &Theme) -> Vec<Line<'static>> {
        let accent = Style::default().fg(theme.suggestion);
        labels
            .iter()
            .enumerate()
            .map(|(index, label)| {
                let focused = index == sel;
                Line::from(vec![
                    if focused { Span::styled("\u{276f}", accent) } else { Span::raw(" ") },
                    Span::raw(" "),
                    Span::styled(label.to_string(), if focused { accent } else { Style::default() }),
                ])
            })
            .collect()
    }

    fn yes_no(&self, yes_label: &str, yes: bool, theme: &Theme) -> Vec<Line<'static>> {
        self.choices(&[yes_label, "No, cancel"], usize::from(!yes), theme)
    }

    fn footer(&self, hints: String, escape: &str, theme: &Theme) -> Line<'static> {
        let text = match self.exit.shown() {
            Some(name) => format!("Press {name} again to {escape}"),
            None => hints,
        };
        Line::from(spaced(text, theme.dim_style()))
    }

    fn risky_footer(&self, width: usize, theme: &Theme) -> Line<'static> {
        let hints = super::hints::dialog_row(&[super::hints::list_select(2)], Vec::new(), None, None, Some(width));
        self.footer(hints, "cancel", theme)
    }

    fn back_footer(&self, options: usize, width: usize, theme: &Theme) -> Line<'static> {
        let inside = if options == 0 { Vec::new() } else { vec![super::hints::list_select(options)] };
        let enter = (options > 0).then_some("select");
        let hints = super::hints::dialog_row(&inside, Vec::new(), enter, Some("go back"), Some(width));
        self.footer(hints, "go back", theme)
    }

    fn remove_dir_body(&self, path: &str, yes: bool, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let avail = width.max(1);
        let mut out = self.title("Remove directory from workspace?", Style::default().fg(theme.warning));
        out.push(Line::from(vec![Span::raw("  "), Span::styled(one_line(path), Style::default().add_modifier(Modifier::BOLD))]));
        out.push(Line::default());
        for row in wrap_ansi("Claude Code will no longer have access to files in this directory.", avail, false) {
            out.push(Line::from(row));
        }
        out.push(Line::default());
        out.extend(self.yes_no("Yes, remove", yes, theme));
        out.push(Line::default());
        out.push(self.risky_footer(avail, theme));
        out
    }

    fn auto_pick_body(&self, sel: usize, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let dim = theme.dim_style();
        let accent = Style::default().fg(theme.suggestion);
        let avail = width.max(1);
        let mut out = self.title("Add auto mode rule", Style::default().fg(theme.suggestion));
        out.push(Line::from("What kind of rule is this?"));
        out.push(Line::default());
        out.push(Line::default());
        let label_width = (0..4).map(|section| section_title(section).width()).max().unwrap_or(0);
        let lead = 2 + 3 + label_width + 2;
        for section in 0..4 {
            let focused = section == sel;
            let rows = wrap_ansi(section_blurb(section), avail.saturating_sub(lead).max(1), true);
            for (row, text) in rows.into_iter().enumerate() {
                if row == 0 {
                    out.push(Line::from(vec![
                        if focused { Span::styled("\u{276f}", accent) } else { Span::raw(" ") },
                        Span::raw(" "),
                        Span::styled(format!("{}. ", section + 1), dim),
                        Span::styled(format!("{:<label_width$}", section_title(section)), if focused { accent } else { Style::default() }),
                        Span::raw("  "),
                        Span::styled(text, dim),
                    ]));
                } else {
                    out.push(Line::from(vec![Span::raw(" ".repeat(lead)), Span::styled(text, dim)]));
                }
            }
        }
        out.push(Line::default());
        out.push(self.guide(&crate::keybindings::confirm_guide(), theme));
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn auto_input_body(
        &self,
        section: usize,
        text: &str,
        cursor: usize,
        error: Option<&str>,
        editing: bool,
        width: usize,
        theme: &Theme,
    ) -> Vec<Line<'static>> {
        let avail = width.max(1);
        let mut out = self.title(
            &format!("{} {} rule", if editing { "Edit" } else { "Add" }, section_title(section).to_lowercase()),
            Style::default().fg(theme.suggestion),
        );
        for row in wrap_ansi("Write the rule as a plain sentence. A short label up front helps, e.g.,", avail, false) {
            out.push(Line::from(row));
        }
        let example = if section == 3 {
            "Deploys from this machine only reach the staging cluster."
        } else {
            "Database Writes: UPDATE statements against the local dev database."
        };
        for row in wrap_ansi(example, avail, false) {
            out.push(Line::from(Span::styled(row, Style::default().add_modifier(Modifier::BOLD))));
        }
        out.push(Line::default());
        out.extend(self.input_box(text, cursor, "Enter rule\u{2026}", avail, theme));
        out.push(Line::default());
        if let Some(error) = error {
            for row in wrap_ansi(error, avail, true) {
                out.push(Line::from(Span::styled(row, Style::default().fg(theme.error))));
            }
        }
        out.push(Line::from(Span::styled("Saved to your user settings file", theme.dim_style())));
        out.push(Line::default());
        out.push(self.guide("enter to save \u{b7} ctrl+j to new line \u{b7} esc to cancel", theme));
        out
    }

    fn block_rows(spans: Vec<Span<'static>>, width: usize) -> Vec<Line<'static>> {
        wrap_spans(&spans, width.saturating_sub(4).max(1), Style::default())
            .into_iter()
            .map(|line| {
                let mut row = vec![Span::raw("  ")];
                row.extend(line.spans);
                Line::from(row)
            })
            .collect()
    }

    fn rule_block(&self, entry: &Entry, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let dim = theme.dim_style();
        let mut out = Self::block_rows(
            vec![Span::styled(one_line(&entry.text), Style::default().add_modifier(Modifier::BOLD))],
            width,
        );
        if let Some(line) = self.rule_description(&entry.tool, entry.content.as_deref(), theme) {
            out.extend(Self::block_rows(line.spans, width));
        }
        out.extend(Self::block_rows(vec![Span::styled(format!("From {}", entry.source.label()), dim)], width));
        out
    }

    fn delete_body(&self, entry: &Entry, yes: bool, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let mut out = self.title(&format!("Delete {} rule?", entry.behavior.name()), Style::default().fg(theme.warning));
        out.extend(self.rule_block(entry, width, theme));
        out.push(Line::default());
        out.extend(wrap_ansi("Claude Code stops applying this rule.", width, false).into_iter().map(Line::from));
        out.push(Line::default());
        out.extend(self.yes_no("Yes, delete", yes, theme));
        out.push(Line::default());
        out.push(self.risky_footer(width, theme));
        out
    }

    fn details_body(&self, entry: &Entry, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let mut out = self.title(&format!("{} rule", capitalized(entry.behavior.name())), Style::default());
        out.extend(self.rule_block(entry, width, theme));
        out.push(Line::default());
        out.extend(
            wrap_ansi("This rule comes from a read-only source (the --settings flag) and cannot be modified here.", width, false)
                .into_iter()
                .map(Line::from),
        );
        out.push(Line::default());
        out.push(self.back_footer(0, width, theme));
        out
    }

    fn auto_entry_block(&self, entry: &AutoEntry, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let dim = theme.dim_style();
        let color = match entry.section {
            0 => Style::default().fg(theme.success),
            1 => Style::default().fg(theme.warning),
            2 => Style::default().fg(theme.error),
            _ => Style::default(),
        };
        let mut out = Vec::new();
        for line in entry.text.lines() {
            out.extend(Self::block_rows(
                vec![Span::styled(one_line(line), Style::default().add_modifier(Modifier::BOLD))],
                width,
            ));
        }
        out.extend(Self::block_rows(
            vec![
                Span::styled(section_title(entry.section), color),
                Span::styled(format!(" rule for auto mode \u{b7} From {}", entry.source.name()), dim),
            ],
            width,
        ));
        out
    }

    fn auto_details_body(&self, entry: &AutoEntry, sel: usize, status: Option<&str>, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let dim = theme.dim_style();
        let mut out = self.title("Auto mode rule", Style::default());
        out.extend(self.auto_entry_block(entry, width, theme));
        let note = match entry.source {
            AutoSource::Policy => Some(
                "This rule is configured by managed settings and cannot be modified.\nContact your system administrator for more information."
                    .to_string(),
            ),
            AutoSource::Flag => {
                Some("This rule comes from a read-only source (the --settings flag) and cannot be modified here.".to_string())
            }
            AutoSource::User => rule_problem(entry.section, &entry.text).map(|problem| {
                format!("This rule cannot be edited here: {problem}\nEdit it in your settings file, or delete it here.")
            }),
        };
        if let Some(note) = note {
            out.push(Line::default());
            out.extend(wrap_ansi(&note, width, false).into_iter().map(Line::from));
        }
        let editor = super::memory_panel::editor().map(|(command, _)| editor_name(&command));
        let labels: Vec<String> = auto_detail_options(entry)
            .into_iter()
            .map(|option| match option {
                DetailOption::Edit => "Edit".to_string(),
                DetailOption::Delete => "Delete".to_string(),
                DetailOption::Editor => match &editor {
                    Some(command) => format!("View the full text in editor ({command})"),
                    None => "View the full text in editor".to_string(),
                },
                DetailOption::Cancel => "Cancel".to_string(),
            })
            .collect();
        if !labels.is_empty() {
            out.push(Line::default());
            out.extend(self.choices(&labels.iter().map(String::as_str).collect::<Vec<_>>(), sel, theme));
        }
        if let Some(status) = status {
            out.push(Line::default());
            out.extend(wrap_ansi(status, width, true).into_iter().map(|row| Line::from(Span::styled(row, dim))));
        }
        out.push(Line::default());
        out.push(self.back_footer(labels.len(), width, theme));
        out
    }

    fn builtins_body(&self, section: usize, sel: usize, status: Option<&str>, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        const BUDGET: usize = 3200;
        let dim = theme.dim_style();
        let color = match section {
            0 => Style::default().fg(theme.success),
            1 => Style::default().fg(theme.warning),
            2 => Style::default().fg(theme.error),
            _ => Style::default(),
        };
        let rules = &self.builtins[section];
        let on = self.builtin_on(section);
        let mut out = self.title("Built-in rules", Style::default());
        out.push(Line::from(vec![
            Span::styled(section_title(section), color),
            Span::styled(
                format!(
                    " \u{b7} {} built-in {} \u{b7} {}",
                    rules.len(),
                    if rules.len() == 1 { "rule" } else { "rules" },
                    if on { "in effect" } else { "switched off" }
                ),
                dim,
            ),
        ]));
        out.push(Line::default());
        let mut shown: Vec<String> = Vec::new();
        let mut used = 0;
        for rule in rules {
            if used + rule.chars().count() > BUDGET && !shown.is_empty() {
                break;
            }
            used += rule.chars().count();
            shown.push(rule.clone());
        }
        // One rule over the budget shows its start and `ok`'s count.
        if let [only] = shown.as_mut_slice() {
            let total = only.chars().count();
            if total > BUDGET {
                let more = total - BUDGET;
                *only = format!(
                    "{}\u{2026} +{more} {} \u{b7} view in editor for the full text",
                    only.chars().take(BUDGET).collect::<String>(),
                    if more == 1 { "character" } else { "characters" }
                );
            }
        }
        let rows_width = width.saturating_sub(4).max(1);
        let rule_style = if on { dim } else { dim.add_modifier(Modifier::CROSSED_OUT) };
        for (at, rule) in shown.iter().enumerate() {
            if at > 0 {
                out.push(Line::default());
            }
            for row in wrap_ansi(&format!("- {rule}"), rows_width, true) {
                let mut spans = vec![Span::raw("  ")];
                spans.extend(spaced(row, rule_style));
                out.push(Line::from(spans));
            }
        }
        let rest = rules.len() - shown.len();
        if rest > 0 {
            out.push(Line::default());
            let more = format!(
                "\u{2026} +{rest} more {} \u{2014} run `claude auto-mode defaults` to print the full set.",
                if rest == 1 { "rule" } else { "rules" }
            );
            for row in wrap_ansi(&more, rows_width, true) {
                let mut spans = vec![Span::raw("  ")];
                spans.extend(spaced(row, dim));
                out.push(Line::from(spans));
            }
        }
        let note = match self.controls[section] {
            BuiltinState { control: Control::Empty, .. } => {
                Some("This section has no configured rules, so the built-ins apply. Add a rule to customize it.".to_string())
            }
            BuiltinState { control: Control::Other(source), enabled: true } => {
                Some(format!("Kept on by {} \u{2014} it cannot be switched off here.", source.name()))
            }
            BuiltinState { control: Control::Other(source), enabled: false } => Some(format!(
                "Replaced by rules from {}. This control follows that configuration; add your own rules to customize the section.",
                source.name()
            )),
            BuiltinState { control: Control::User, .. } => None,
        };
        if let Some(note) = note {
            out.push(Line::default());
            out.extend(wrap_ansi(&note, width, true).into_iter().map(Line::from));
        }
        let editor = super::memory_panel::editor().map(|(command, _)| editor_name(&command));
        let labels: Vec<String> = self
            .builtin_options(section)
            .into_iter()
            .map(|option| match option {
                BuiltinOption::Toggle if on => "Disable built-in rules for this section".to_string(),
                BuiltinOption::Toggle => "Enable built-in rules for this section".to_string(),
                BuiltinOption::Editor => match &editor {
                    Some(command) => format!("View in editor ({command})"),
                    None => "View in editor".to_string(),
                },
                BuiltinOption::Cancel => "Cancel".to_string(),
            })
            .collect();
        out.push(Line::default());
        out.extend(self.choices(&labels.iter().map(String::as_str).collect::<Vec<_>>(), sel, theme));
        if let Some(status) = status {
            out.push(Line::default());
            out.extend(wrap_ansi(status, width, true).into_iter().map(|row| Line::from(Span::styled(row, dim))));
        }
        out.push(Line::default());
        out.push(self.back_footer(labels.len(), width, theme));
        out
    }

    fn builtin_confirm_body(&self, section: usize, yes: bool, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let on = self.builtin_on(section);
        let title = if on { "Disable built-in rules?" } else { "Enable built-in rules?" };
        let mut out = self.title(title, Style::default().fg(theme.warning));
        let text = format!(
            "Auto mode {} applying its built-in {} rules on your next request. Your own rules still apply.",
            if on { "stops" } else { "starts" },
            section_title(section).to_lowercase()
        );
        out.extend(wrap_ansi(&text, width, false).into_iter().map(Line::from));
        out.push(Line::default());
        out.extend(self.yes_no(if on { "Yes, disable" } else { "Yes, enable" }, yes, theme));
        out.push(Line::default());
        out.push(self.risky_footer(width, theme));
        out
    }

    fn env_confirm_body(&self, yes: bool, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let mut out = self.title("Replace the built-in environment?", Style::default().fg(theme.warning));
        for row in wrap_ansi(
            "Writing your own environment replaces the built-in default document \u{2014} the auto mode context that defines trusted hosts, sensitive targets, and repository scope. The editor starts from the full default text so you can edit rather than rewrite; deleting all your environment entries later restores the default.",
            width.max(1),
            true,
        ) {
            out.push(Line::from(row));
        }
        out.push(Line::default());
        out.extend(self.yes_no("Yes, replace", yes, theme));
        out.push(Line::default());
        out.push(self.risky_footer(width, theme));
        out
    }

    fn env_problem_body(&self, problem: &str, reopen: bool, sel: usize, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let dim = theme.dim_style();
        let accent = Style::default().fg(theme.suggestion);
        let mut out = self.title("Edit environment", Style::default());
        for row in wrap_ansi(problem, width.max(1), true) {
            out.push(Line::from(Span::styled(row, Style::default().fg(theme.error))));
        }
        out.push(Line::default());
        let mut labels = Vec::new();
        if reopen {
            let editor = super::memory_panel::editor().map_or_else(|| "your editor".to_string(), |(command, _)| editor_name(&command));
            labels.push(format!("Reopen in {editor}"));
        }
        labels.push("Cancel".to_string());
        let count = labels.len();
        for (index, label) in labels.into_iter().enumerate() {
            let focused = index == sel;
            out.push(Line::from(vec![
                if focused { Span::styled("\u{276f}", accent) } else { Span::raw(" ") },
                Span::raw(" "),
                Span::styled(format!("{}. ", index + 1), dim),
                Span::styled(label, if focused { accent } else { Style::default() }),
            ]));
        }
        out.push(Line::default());
        let hints = super::hints::dialog_row(&[super::hints::list_select(count)], Vec::new(), None, None, Some(width));
        out.push(self.footer(hints, "cancel", theme));
        out
    }

    fn auto_delete_body(&self, entry: &AutoEntry, yes: bool, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let mut out = self.title("Delete auto mode rule?", Style::default().fg(theme.warning));
        out.extend(self.auto_entry_block(entry, width, theme));
        out.push(Line::default());
        let last = self
            .auto_entries
            .iter()
            .filter(|other| other.section == entry.section && other.source == AutoSource::User)
            .count()
            == 1;
        let mut text = String::from("Auto mode stops applying this rule on your next request.");
        if last {
            text.push_str(&format!(
                " This is your last {} rule \u{2014} without it, only the built-in rules apply for this section.",
                section_title(entry.section).to_lowercase()
            ));
        }
        out.extend(wrap_ansi(&text, width, false).into_iter().map(Line::from));
        out.push(Line::default());
        out.extend(self.yes_no("Yes, delete", yes, theme));
        out.push(Line::default());
        out.push(self.risky_footer(width, theme));
        out
    }
}

fn normalize(raw: &str) -> (String, Option<String>) {
    let raw = raw.trim();
    if let Some(open) = raw.find('(') {
        if raw.ends_with(')') && open > 0 {
            let tool = raw[..open].to_string();
            let content = &raw[open + 1..raw.len() - 1];
            if content.is_empty() || content == "*" {
                return (tool, None);
            }
            return (tool, Some(content.to_string()));
        }
    }
    (raw.to_string(), None)
}

static NEWLINES: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"[\r\n]+").expect("static regex"));

const SUGGESTABLE_TOOLS: [&str; 54] = [
    "Agent", "Artifact", "AskUserQuestion", "Bash", "ClaudeDesign", "CronCreate", "CronDelete", "CronList", "Edit", "EndConversation",
    "EnterPlanMode", "EnterWorktree", "ExitPlanMode", "ExitWorktree", "Glob", "Grep", "ListAgents", "ListMcpResourcesTool", "LSP", "Monitor",
    "NotebookEdit", "OfferChromeSetup", "PowerShell", "Projects", "propose_skills", "PushNotification", "Read", "ReadMcpResourceDirTool",
    "ReadMcpResourceTool", "ReadNotifications", "RemoteTrigger", "ReportFindings", "ScheduleWakeup", "SendFeedback", "SendMessage", "SendUserFile",
    "SendUserMessage", "SetGoal", "ShareOnboardingGuide", "ShowOnboardingRolePicker", "Skill", "SubagentHandback", "TaskCreate", "TaskGet",
    "TaskList", "TaskStop", "TaskUpdate", "TodoWrite", "ToolSearch", "WaitForMcpServers", "WebFetch", "WebSearch", "Workflow", "Write",
];

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map(|first| first.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

fn add_rule_refusal(rule: &str, behavior: Behavior) -> Option<String> {
    let (error, suggestion) = crate::editor_permissions::rule_refusal(rule, behavior.name())?;
    let tool = crate::editor_permissions::parse_rule(rule).tool;
    let suggestion = match suggestion {
        Some(text) if text == format!("Use \"{}\"", capitalized(&tool)) && !SUGGESTABLE_TOOLS.contains(&capitalized(rule).as_str()) => {
            Some("Use a rule like Bash(ls *) or Edit(src/**)".to_string())
        }
        other => other,
    };
    let text = match suggestion {
        Some(suggestion) => format!("{error}. {suggestion}"),
        None => error,
    };
    Some(if text.chars().count() > 300 { format!("{}\u{2026}", text.chars().take(300).collect::<String>()) } else { text })
}

fn display(tool: &str, content: Option<&str>) -> String {
    match content {
        Some(content) => format!("{tool}({content})"),
        None => tool.to_string(),
    }
}

fn spaced(text: impl AsRef<str>, style: Style) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    let mut word = String::new();
    for (index, ch) in text.as_ref().chars().enumerate() {
        if ch == ' ' && index > 0 && style.bg.is_none() {
            if !word.is_empty() {
                out.push(Span::styled(std::mem::take(&mut word), style));
            }
            out.push(Span::raw(" "));
        } else {
            word.push(ch);
        }
    }
    if !word.is_empty() {
        out.push(Span::styled(word, style));
    }
    out
}

fn describe(tool: &str, content: Option<&str>) -> Option<(String, Option<String>, Option<String>)> {
    if tool == "Bash" {
        return Some(match content {
            None => ("Any Bash command".into(), None, None),
            Some(content) if content.ends_with(":*") || content.ends_with(" *") => (
                "Any Bash command starting with ".into(),
                Some(content[..content.len() - 2].to_string()),
                None,
            ),
            Some(content) => ("The Bash command ".into(), Some(content.to_string()), None),
        });
    }
    match content {
        None => Some(("Any use of the ".into(), Some(tool.to_string()), Some(" tool".into()))),
        Some(_) => None,
    }
}

fn dangerous_in_auto(entry: &Entry) -> bool {
    const INTERPRETERS: [&str; 27] = [
        "python", "python3", "python2", "node", "deno", "tsx", "ruby", "perl", "php", "lua", "npx", "bunx",
        "npm run", "yarn run", "pnpm run", "bun run", "bash", "sh", "ssh", "zsh", "fish", "eval", "exec", "env",
        "xargs", "sudo", "powershell",
    ];
    match entry.tool.as_str() {
        "Agent" | "Task" => true,
        "Bash" | "PowerShell" => match entry.content.as_deref() {
            None => true,
            Some(content) if content.trim_matches(|c: char| c.is_whitespace() || c == '*').is_empty() => true,
            Some(content) => INTERPRETERS.iter().any(|name| {
                content.strip_prefix(name).is_some_and(|rest| matches!(rest, "" | ":*" | " *" | "*"))
            }),
        },
        _ => false,
    }
}

fn collate(a: &str, b: &str) -> std::cmp::Ordering {
    let class = |ch: char| -> (u8, char) {
        if ch.is_alphabetic() {
            (2, ch)
        } else if ch.is_ascii_digit() {
            (1, ch)
        } else {
            (0, ch)
        }
    };
    a.chars().map(class).cmp(b.chars().map(class))
}

fn update_settings(path: &Path, change: impl FnOnce(&mut Value) -> bool) {
    let _ = crate::config::update_settings_file(path, |settings| {
        let mut root = Value::Object(std::mem::take(settings));
        let changed = change(&mut root);
        if let Value::Object(object) = root {
            *settings = object;
        }
        Ok(changed)
    });
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn one_line(text: &str) -> String {
    text.chars()
        .map(|ch| if ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}') { '\u{fffd}' } else { ch })
        .collect()
}

fn more_lines(count: usize) -> String {
    format!("\u{2026} +{count} {}", if count == 1 { "line" } else { "lines" })
}

fn ellipsize(text: &str, max: usize) -> String {
    if text.width() <= max {
        return text.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for grapheme in bun_width::graphemes::graphemes(text) {
        let w = bun_width::width(grapheme);
        if used + w > max.saturating_sub(1) {
            break;
        }
        out.push_str(grapheme);
        used += w;
    }
    out.push('\u{2026}');
    out
}

fn word_rows(text: &str, width: usize) -> Vec<String> {
    let mut rows = Vec::new();
    let mut current = String::new();
    let mut used = 0;
    for word in text.split(' ') {
        let mut pieces = Vec::new();
        if word.width() > width {
            let mut piece = String::new();
            let mut w = 0;
            for grapheme in bun_width::graphemes::graphemes(word) {
                let cw = bun_width::width(grapheme);
                if w + cw > width && !piece.is_empty() {
                    pieces.push(std::mem::take(&mut piece));
                    w = 0;
                }
                piece.push_str(grapheme);
                w += cw;
            }
            pieces.push(piece);
        } else {
            pieces.push(word.to_string());
        }
        for piece in pieces {
            let w = piece.width();
            if used == 0 && current.is_empty() {
                current = piece;
                used = w;
            } else if used + 1 + w <= width {
                current.push(' ');
                current.push_str(&piece);
                used += 1 + w;
            } else {
                rows.push(std::mem::take(&mut current));
                current = piece;
                used = w;
            }
        }
    }
    if !current.is_empty() {
        rows.push(current);
    }
    rows
}

fn preview_rows(command: &str, width: usize) -> (Vec<String>, bool, usize, usize) {
    let total = command.chars().count();
    let (text, cut) = if total > WITHHELD_CHARS {
        let end = command.char_indices().nth(PREVIEW_CHARS).map_or(command.len(), |(at, _)| at);
        (format!("{}\u{2026}", &command[..end]), total - PREVIEW_CHARS)
    } else {
        (command.to_string(), 0)
    };
    let gutter = text.contains('\n') || text.width() > GUTTER_WIDTH;
    let columns = width.saturating_sub(6).max(20) - if gutter { 2 } else { 0 };
    (wrap_ansi(&text, columns, false), gutter, cut, columns)
}

fn page(len: usize, start: usize, limit: usize) -> (usize, usize, usize) {
    let limit = limit.max(2);
    if len <= limit {
        return (0, len, 0);
    }
    let shown = limit - 1;
    let start = start.min(len - shown);
    let below = len - start - shown;
    (start, shown, if below == 0 { 0 } else { start + shown })
}

fn preview_more(below: usize, above: usize, columns: usize) -> String {
    let lines = |count: usize| format!("\u{2026} +{count} {}", if count == 1 { "line" } else { "lines" });
    let forms = if above == 0 {
        vec![lines(below)]
    } else if below == 0 {
        vec![format!("{} above", lines(above)), format!("\u{2026} +{above} above"), format!("\u{2191}{above}")]
    } else {
        vec![
            format!("{}, +{above} above", lines(below)),
            format!("\u{2026} +{below}, +{above} above"),
            format!("\u{2191}{above} \u{2193}{below}"),
        ]
    };
    let text = match forms.iter().find(|form| form.width() <= columns) {
        Some(form) => form.clone(),
        None => ellipsize(forms.last().unwrap(), columns),
    };
    let rest = columns as isize - text.width() as isize - 1;
    if rest < 6 {
        return text;
    }
    let key = crate::tui::transcript_key();
    let hint = if below > 0 { format!("({key} to see more)") } else { format!("({key} to see the first lines)") };
    format!("{text} {}", ellipsize(&hint, rest as usize))
}

fn window_from(from: usize, sel: usize, visible: usize, count: usize) -> usize {
    let visible = visible.max(1);
    let from = from.min(count.saturating_sub(visible));
    if sel >= from + visible {
        sel + 1 - visible
    } else {
        from.min(sel)
    }
}

fn fit_listed(count: usize, mut listed: usize, short: impl Fn(usize) -> usize) -> usize {
    while listed > 1 && short(listed) > 0 {
        listed -= 1;
    }
    if count == 2 && listed == 1 && short(1) > 0 && short(1) >= short(2) {
        listed = 2;
    }
    listed
}

fn environment_entries(content: &str) -> Vec<String> {
    let lines: Vec<String> = content.split('\n').map(strip_selectors).filter(|line| !line.is_empty()).collect();
    lines
        .iter()
        .enumerate()
        .filter(|(at, line)| !line.starts_with("### ") || lines.get(at + 1).is_some_and(|next| !next.starts_with("### ")))
        .map(|(_, line)| line.clone())
        .collect()
}

const MAX_ENTRIES: usize = 200;
const MAX_ENTRY_CHARS: usize = 10_000;

const CHANGED_ON_DISK: &str =
    "That rule changed on disk while the dialog was open \u{2014} close and reopen /permissions, then try again.";

fn own_count(values: &[Value]) -> usize {
    values.iter().filter(|value| value.as_str() != Some(SPLICE)).count()
}

fn too_many(key: &str, count: usize) -> String {
    format!("autoMode.{key} already has {count} entries; the maximum is {MAX_ENTRIES}.")
}

fn strip_selectors(text: &str) -> String {
    text.chars().filter(|ch| !matches!(ch, '\u{fe00}'..='\u{fe0f}' | '\u{e0100}'..='\u{e01ef}')).collect()
}

fn js_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn invisible(ch: char) -> bool {
    matches!(
        ch,
        '\u{ad}'
            | '\u{34f}'
            | '\u{600}'..='\u{605}'
            | '\u{61c}'
            | '\u{6dd}'
            | '\u{70f}'
            | '\u{890}'..='\u{891}'
            | '\u{8e2}'
            | '\u{115f}'..='\u{1160}'
            | '\u{17b4}'..='\u{17b5}'
            | '\u{180b}'..='\u{180f}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{2800}'
            | '\u{3164}'
            | '\u{fe00}'..='\u{fe0f}'
            | '\u{feff}'
            | '\u{ffa0}'
            | '\u{fff0}'..='\u{fffb}'
            | '\u{110bd}'
            | '\u{110cd}'
            | '\u{13430}'..='\u{1343f}'
            | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0000}'..='\u{e0fff}'
    )
}

fn entries_problem(key: &str, entries: &[String]) -> Option<String> {
    const TAGS: [&str; 4] = [
        "user_allow_rules_to_replace",
        "user_soft_deny_rules_to_replace",
        "user_hard_deny_rules_to_replace",
        "user_environment_to_replace",
    ];
    if entries.len() > MAX_ENTRIES {
        return Some(format!("{key} has {} entries; the maximum is {MAX_ENTRIES}.", entries.len()));
    }
    for entry in entries {
        let entry = strip_selectors(entry);
        if entry.trim().is_empty() {
            return Some(format!("{key} contains an empty entry."));
        }
        let len = js_len(&entry);
        if len > MAX_ENTRY_CHARS {
            return Some(format!("{key} contains an entry of {len} characters; the maximum is {MAX_ENTRY_CHARS}."));
        }
        if entry.chars().any(|ch| (ch < ' ' && ch != '\t') || ('\u{7f}'..='\u{9f}').contains(&ch) || ch == '\u{2028}' || ch == '\u{2029}') {
            return Some(format!("{key} contains an entry with a control character; entries must be single-line text."));
        }
        if entry.chars().any(invisible) {
            return Some(format!(
                "{key} contains an entry with an invisible or bidirectional character; entries must be plainly renderable text."
            ));
        }
        if entry.contains("<settings_") || TAGS.iter().any(|tag| entry.contains(&format!("<{tag}")) || entry.contains(&format!("</{tag}"))) {
            return Some(format!(
                "{key} contains an entry with a literal \"<settings_\" template token; entries must not contain classifier template tokens."
            ));
        }
        if entry.contains("<cc_automode") || entry.contains("</cc_automode") {
            return Some(format!(
                "{key} contains an entry with a literal \"cc_automode\" region tag; entries must not contain classifier region markers."
            ));
        }
    }
    None
}

fn rule_problem(section: usize, rule: &str) -> Option<String> {
    let rule = strip_selectors(rule);
    if rule == SPLICE {
        return Some(format!("\"{SPLICE}\" is reserved \u{2014} it splices the built-in rules in and cannot be added as a rule."));
    }
    let len = js_len(&rule);
    if len > MAX_ENTRY_CHARS {
        return Some(format!("the rule is {len} characters; the maximum is {MAX_ENTRY_CHARS}."));
    }
    let lines: Vec<String> = rule.split('\n').map(str::to_string).collect();
    if section == 3 && lines.iter().any(|line| line.starts_with("### ")) {
        return Some(
            "'### ' lines are environment section headers (structure, not entries) and cannot be written here.".to_string(),
        );
    }
    entries_problem(SECTIONS[section], &lines)
}

fn auto_mode_shape(auto: &Value) -> bool {
    let Some(object) = auto.as_object() else {
        return false;
    };
    ["allow", "soft_deny", "hard_deny", "deny", "environment"].iter().all(|key| match object.get(*key) {
        None => true,
        Some(Value::Array(items)) => items.iter().all(Value::is_string),
        Some(_) => false,
    })
}

fn builtin_state(section: usize, values: &[[Vec<String>; 4]; 3]) -> BuiltinState {
    let configured: Vec<(AutoSource, &Vec<String>)> = AUTO_SOURCES
        .iter()
        .zip(values.iter())
        .map(|(source, lists)| (*source, &lists[section]))
        .filter(|(_, list)| !list.is_empty())
        .collect();
    let splices = |list: &Vec<String>| list.iter().any(|value| value == SPLICE);
    let Some((first, _)) = configured.first() else {
        return BuiltinState { enabled: true, control: Control::Empty };
    };
    if section == 3 {
        return match configured.iter().find(|(_, list)| splices(list)) {
            Some((source, _)) => BuiltinState { enabled: true, control: Control::Other(*source) },
            None => BuiltinState { enabled: false, control: Control::Other(*first) },
        };
    }
    if let Some((source, _)) = configured.iter().find(|(source, list)| *source != AutoSource::User && splices(list)) {
        return BuiltinState { enabled: true, control: Control::Other(*source) };
    }
    let user = &values[0][section];
    if !user.is_empty() {
        return BuiltinState { enabled: splices(user), control: Control::User };
    }
    BuiltinState { enabled: false, control: Control::Other(*first) }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum DetailOption {
    Edit,
    Delete,
    Editor,
    Cancel,
}

fn auto_detail_options(entry: &AutoEntry) -> Vec<DetailOption> {
    if entry.source != AutoSource::User {
        return if js_len(&entry.text) > PREVIEW_CHARS { vec![DetailOption::Editor, DetailOption::Cancel] } else { Vec::new() };
    }
    if rule_problem(entry.section, &entry.text).is_some() {
        return vec![DetailOption::Delete, DetailOption::Cancel];
    }
    vec![DetailOption::Edit, DetailOption::Delete, DetailOption::Cancel]
}

fn message_stdout(message: &Message) -> String {
    message
        .iter()
        .map(|(text, bold)| if *bold { format!("\u{1b}[1m{text}\u{1b}[22m") } else { text.clone() })
        .collect()
}

fn editor_name(command: &str) -> String {
    let program = command.split_whitespace().next().unwrap_or(command);
    Path::new(program).file_name().and_then(|name| name.to_str()).unwrap_or(program).to_string()
}

pub(super) fn random_hex() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..16].to_string()
}

pub(super) async fn edit_environment(
    path: &Path,
    draft: &[String],
    terminal: &mut ratatui::Terminal<ratatui::backend::CrosstermBackend<crate::ansi::AnsiStdout>>,
) -> Result<String, (String, bool)> {
    let Some((command, _)) = super::memory_panel::editor() else {
        return Err((
            "No editor is configured \u{2014} set $VISUAL or $EDITOR, then reopen /permissions to edit the environment.".into(),
            false,
        ));
    };
    if let Err(error) = write_private(path, &draft.join("\n")) {
        return Err((format!("could not write the file: {error}"), true));
    }
    if !super::memory_panel::launch(&command, path, terminal).await {
        return Err((format!("Couldn't open {command}"), true));
    }
    match std::fs::read_to_string(path) {
        Ok(content) => Ok(content.replace("\r\n", "\n").replace('\r', "\n")),
        Err(_) => Err(("the editor returned no content \u{2014} reopen to try again.".into(), true)),
    }
}

pub(super) fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use crate::platform::OpenOptionsExt;
        options.mode(0o600).custom_flags(crate::platform::O_NOFOLLOW);
    }
    options.open(path)?.write_all(text.as_bytes())
}

fn thousands(value: usize) -> String {
    let digits = value.to_string();
    let mut out = String::new();
    for (at, ch) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn wrap_ansi(text: &str, columns: usize, trim: bool) -> Vec<String> {
    let columns = columns.max(1);
    let mut out = Vec::new();
    for paragraph in text.split('\n') {
        let mut rows: Vec<String> = vec![String::new()];
        for (index, word) in paragraph.split(' ').enumerate() {
            if trim {
                let last = rows.last_mut().unwrap();
                *last = last.trim_start().to_string();
            }
            let mut row_len = rows.last().unwrap().width();
            if index != 0 {
                if row_len >= columns && !trim {
                    // A full row ends at its last word; the separator goes
                    // with it.
                    rows.push(String::new());
                    row_len = 0;
                } else if row_len > 0 || !trim {
                    rows.last_mut().unwrap().push(' ');
                    row_len += 1;
                }
            }
            let len = word.width();
            if len > columns {
                let remaining = columns.saturating_sub(row_len);
                let this_line = 1 + (len.saturating_sub(remaining).saturating_sub(1)) / columns;
                let next_line = (len - 1) / columns;
                if next_line < this_line {
                    rows.push(String::new());
                }
                for grapheme in bun_width::graphemes::graphemes(word) {
                    let w = bun_width::width(grapheme);
                    if rows.last().unwrap().width() + w > columns {
                        rows.push(String::new());
                    }
                    rows.last_mut().unwrap().push_str(grapheme);
                }
                continue;
            }
            if row_len + len > columns && row_len > 0 && len > 0 {
                rows.push(String::new());
            }
            rows.last_mut().unwrap().push_str(word);
        }
        if trim {
            for row in &mut rows {
                *row = row.trim_end().to_string();
            }
        }
        out.extend(rows);
    }
    out
}

pub(super) fn wrap_spans(spans: &[Span<'static>], columns: usize, base: Style) -> Vec<Line<'static>> {
    let chars: Vec<(char, Style)> = spans
        .iter()
        .flat_map(|span| span.content.chars().map(move |ch| (ch, base.patch(span.style))))
        .collect();
    let text: String = chars.iter().map(|(ch, _)| *ch).collect();
    let mut at = 0;
    let mut out = Vec::new();
    for row in wrap_ansi(&text, columns, false) {
        let mut line: Vec<Span<'static>> = Vec::new();
        for ch in row.chars() {
            // A separator the wrap dropped at a row edge has no character
            // here; skip past it.
            while at < chars.len() && chars[at].0 != ch {
                at += 1;
            }
            let style = chars.get(at).map_or(base, |(_, style)| *style);
            at += 1;
            match line.last_mut() {
                Some(last) if last.style == style => last.content.to_mut().push(ch),
                _ => line.push(Span::styled(ch.to_string(), style)),
            }
        }
        out.push(Line::from(line));
    }
    out
}

fn clip(line: Line<'static>, max: usize) -> Line<'static> {
    let mut used = 0;
    let mut spans = Vec::new();
    for span in line.spans {
        let w = span.content.width();
        if used + w <= max {
            used += w;
            spans.push(span);
            continue;
        }
        let mut text = String::new();
        for grapheme in bun_width::graphemes::graphemes(&span.content) {
            let cw = bun_width::width(grapheme);
            if used + cw > max {
                break;
            }
            text.push_str(grapheme);
            used += cw;
        }
        if !text.is_empty() {
            spans.push(Span::styled(text, span.style));
        }
        break;
    }
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rule_that_would_be_skipped_at_start_is_refused_with_its_reason() {
        assert_eq!(
            add_rule_refusal("rm -rf", Behavior::Deny).as_deref(),
            Some("Tool names must start with uppercase. Use a rule like Bash(ls *) or Edit(src/**)")
        );
        assert_eq!(add_rule_refusal("bash", Behavior::Allow).as_deref(), Some("Tool names must start with uppercase. Use \"Bash\""));
        assert_eq!(add_rule_refusal("Bash(git *)", Behavior::Allow), None);
    }

    #[test]
    fn deny_mutations_notify_and_invalidate_through_aba() {
        let cwd = std::env::temp_dir().join(format!(
            "permissions-panel-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let mut policy = PermissionPolicy::new(
            Mode::Default, &[], &[], &[], cwd.clone(), Vec::new(), true,
        );
        let mut panel = PermissionsPanel::new(&cwd, cwd.clone(), &policy);
        let mut changes = policy.subscribe_schema_changes();
        let mut delayed_changes = policy.subscribe_schema_changes();
        let original = policy.schema_revision();
        assert!(!changes.has_changed().unwrap());

        panel.add_rule(Behavior::Deny, "mcp__server__tool".into(), None, 0, &mut policy);
        assert!(policy.denies_entire_tool("mcp__server__tool"));
        assert!(changes.has_changed().unwrap());
        let added = *changes.borrow_and_update();
        assert_ne!(added, original);
        assert_eq!(added, policy.schema_revision());

        panel.add_rule(Behavior::Deny, "mcp__server__tool".into(), None, 0, &mut policy);
        panel.add_rule(Behavior::Allow, "Read".into(), None, 0, &mut policy);
        assert_eq!(policy.schema_revision(), added);
        assert!(!changes.has_changed().unwrap());

        let entry = Entry {
            behavior: Behavior::Deny,
            source: Source::Local,
            tool: "mcp__server__tool".into(),
            content: None,
            text: "mcp__server__tool".into(),
        };
        panel.delete_rule(entry.clone(), &mut policy);
        assert!(!policy.denies_entire_tool("mcp__server__tool"));
        assert!(changes.has_changed().unwrap());
        let removed = *changes.borrow_and_update();
        assert_ne!(removed, original);
        assert_ne!(removed, added);
        assert_eq!(removed, policy.schema_revision());
        assert!(delayed_changes.has_changed().unwrap());
        assert_eq!(*delayed_changes.borrow_and_update(), removed);
        assert!(!delayed_changes.has_changed().unwrap());

        panel.delete_rule(entry, &mut policy);
        assert_eq!(policy.schema_revision(), removed);
        assert!(!changes.has_changed().unwrap());
        std::fs::remove_dir_all(cwd).unwrap();
    }

    #[test]
    fn remove_directory_question_jumps_to_no_and_removes_only_on_yes() {
        let cwd = std::env::temp_dir().join(format!("permissions-panel-dir-{}", std::process::id()));
        let mut policy = PermissionPolicy::new(Mode::Default, &[], &[], &[], cwd.clone(), Vec::new(), true);
        policy.additional_dirs.push(PathBuf::from("/extra"));
        let mut panel = PermissionsPanel::new(&cwd, cwd.clone(), &policy);
        let press = |code| KeyEvent::new(code, KeyModifiers::NONE);
        panel.view = View::RemoveDir { path: "/extra".into(), yes: false };
        let shown: Vec<String> = panel
            .lines(80, 30, false, &Theme::for_name("dark"))
            .iter()
            .map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>().trim().to_string())
            .collect();
        assert!(shown.iter().any(|row| row == "Yes, remove"), "{shown:#?}");
        assert!(shown.iter().any(|row| row == "\u{276f} No, cancel"), "{shown:#?}");
        for code in [KeyCode::Home, KeyCode::PageUp, KeyCode::End, KeyCode::Char('y')] {
            panel.key(press(KeyCode::Up), &mut policy);
            panel.key(press(code), &mut policy);
            assert!(matches!(panel.view, View::RemoveDir { yes: false, .. }), "{code:?} lands on No");
        }
        panel.key(press(KeyCode::Enter), &mut policy);
        assert!(matches!(panel.view, View::Tabs));
        assert_eq!(policy.additional_dirs, vec![PathBuf::from("/extra")], "No keeps the directory");
        panel.view = View::RemoveDir { path: "/extra".into(), yes: false };
        panel.key(press(KeyCode::Up), &mut policy);
        panel.key(press(KeyCode::Enter), &mut policy);
        assert!(policy.additional_dirs.is_empty());
    }

    #[test]
    fn wraps_like_ink() {
        assert_eq!(
            wrap_ansi("Claude Code can read files in the workspace, and make edits when auto-accept edits is on.", 74, true),
            vec!["Claude Code can read files in the workspace, and make edits when", "auto-accept edits is on."]
        );
        assert_eq!(wrap_ansi("-  /private/tmp/vpp-p0pq1uz0/pp60x24f/cwd", 30, false)[0], "-  /private/tmp/vpp-p0pq1uz0/p");
    }

    #[test]
    fn describes_rules() {
        assert_eq!(describe("Bash", Some("npm *")).unwrap().1.as_deref(), Some("npm"));
        assert_eq!(describe("Bash", Some("git status")).unwrap().0, "The Bash command ");
        assert!(describe("Edit", Some("src/**")).is_none());
        assert_eq!(normalize("Bash(*)"), ("Bash".to_string(), None));
    }

    #[test]
    fn denial_list_fits_the_screen() {
        let short = |rows: usize| move |n: usize| (11 + 2 * n + usize::from(n < 10) + 2).saturating_sub(rows - 1);
        assert_eq!(fit_listed(10, 10, short(24)), 4);
        assert_eq!(fit_listed(10, 10, short(25)), 5);
        assert_eq!(fit_listed(10, 10, short(30)), 7);
        assert_eq!(fit_listed(10, 10, short(40)), 10);
        assert_eq!(fit_listed(10, 4, short(40)), 4);
        assert_eq!(fit_listed(2, 2, |n| 10 - n), 2);
        assert_eq!(fit_listed(2, 2, |n| if n == 2 { 3 } else { 0 }), 1);
    }

    #[test]
    fn denial_window_scrolls_like_the_reference() {
        assert_eq!(window_from(0, 4, 4, 10), 1);
        assert_eq!(window_from(1, 2, 4, 10), 1);
        assert_eq!(window_from(6, 3, 4, 10), 3);
        assert_eq!(window_from(9, 9, 4, 10), 6);
        assert_eq!(window_from(0, 0, 0, 0), 0);
    }

    #[test]
    fn preview_pages_and_more_line() {
        assert_eq!(page(14, 0, 8), (0, 7, 7));
        assert_eq!(page(14, 7, 8), (7, 7, 0));
        assert_eq!(page(14, 0, 2), (0, 1, 1));
        assert_eq!(page(5, 3, 8), (0, 5, 0));
        assert_eq!(preview_more(7, 0, 92), "\u{2026} +7 lines (ctrl+o to see more)");
        assert_eq!(preview_more(0, 7, 92), "\u{2026} +7 lines above (ctrl+o to see the first lines)");
        assert_eq!(preview_more(1, 7, 92), "\u{2026} +1 line, +7 above (ctrl+o to see more)");
        assert_eq!(preview_more(1, 7, 10), "\u{2191}7 \u{2193}1");
    }

    #[test]
    fn retry_note_grants_only_the_exact_calls() {
        let cwd = std::env::temp_dir().join("permissions-panel-retry-note");
        let policy = PermissionPolicy::new(Mode::Default, &[], &[], &[], cwd.clone(), Vec::new(), true);
        let mut panel = PermissionsPanel::new(&cwd, cwd.clone(), &policy);
        let denial = |command: Option<&str>, raw: Option<&str>| crate::classifier::RecentDenial {
            id: 0,
            tool: "Bash".into(),
            display: "List files".into(),
            command: command.map(str::to_string),
            raw_input: raw.map(str::to_string),
            input_key: String::new(),
            reason: String::new(),
            tool_use_id: String::new(),
        };
        panel.denials = vec![denial(Some("ls\u{a0}-la"), None), denial(None, Some("{\"tool\":\"X\"}"))];
        assert_eq!(
            panel.granted(&[0]),
            "Permission granted for this exact command only, as one whole string: \"ls\\u00a0-la\". This does not approve any other command, any part of this one, or running it with added options such as turning off the sandbox, extra network access, or running in the background. You may now retry this exact command if you would like."
        );
        assert!(panel.granted(&[0, 1]).starts_with(
            "Permission granted for these exact calls only, each as one whole string: \"ls\\u00a0-la\", \"{\\\"tool\\\":\\\"X\\\"}\". This does not approve any other call, any part of these, or running them"
        ));
        assert_eq!(panel.retry_names(&[0, 1]), vec!["ls\u{a0}-la".to_string(), "List files".to_string()]);
    }

    #[test]
    fn recently_blocked_refuses_rows_it_cannot_show_in_full() {
        let cwd = std::env::temp_dir().join("permissions-panel-refusal");
        let mut policy = PermissionPolicy::new(Mode::Default, &[], &[], &[], cwd.clone(), Vec::new(), true);
        let mut panel = PermissionsPanel::new(&cwd, cwd.clone(), &policy);
        let theme = Theme::for_name("dark");
        let denial = |command: Option<String>| crate::classifier::RecentDenial {
            id: 0,
            tool: "Bash".into(),
            display: "Run it".into(),
            command,
            raw_input: None,
            input_key: String::new(),
            reason: String::new(),
            tool_use_id: String::new(),
        };
        let long = "x".repeat(WITHHELD_CHARS + 1);
        panel.denials = vec![denial(Some(long)), denial(Some("ls -la".into())), denial(None)];
        panel.tab = Tab::Recent;
        panel.focus = Focus::List;
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);

        panel.sel = 0;
        let rows = shown(&panel.lines(120, 40, false, &theme));
        assert!(rows.iter().any(|row| row.trim() == "This row can't be approved here: the other 198,001 characters can't be read"), "{rows:#?}");
        assert!(!rows.iter().any(|row| row.contains("approving grants")), "{rows:#?}");
        panel.key(enter, &mut policy);
        assert!(panel.approved.is_empty());

        panel.sel = 2;
        panel.key(enter, &mut policy);
        assert!(panel.approved.is_empty(), "an input that isn't shown can't be approved");

        panel.sel = 1;
        let rows = shown(&panel.lines(120, 40, false, &theme));
        assert!(!rows.iter().any(|row| row.contains("can't be approved")), "{rows:#?}");
        panel.key(enter, &mut policy);
        assert!(panel.approved.contains(&1));
        panel.key(enter, &mut policy);

        let rows = shown(&panel.lines(120, 6, false, &theme));
        assert!(rows.iter().any(|row| row.trim() == "This row can't be approved here: this terminal is too short to show it"), "{rows:#?}");
        panel.key(enter, &mut policy);
        assert!(panel.approved.is_empty());
    }

    #[test]
    fn recently_blocked_clears_marks_on_shrink_and_words_states_for_a_screen_reader() {
        let cwd = std::env::temp_dir().join("permissions-panel-shrink");
        let mut policy = PermissionPolicy::new(Mode::Default, &[], &[], &[], cwd.clone(), Vec::new(), true);
        let mut panel = PermissionsPanel::new(&cwd, cwd.clone(), &policy);
        let theme = Theme::for_name("dark");
        let denial = |command: &str| crate::classifier::RecentDenial {
            id: 0,
            tool: "Bash".into(),
            display: "Run it".into(),
            command: Some(command.into()),
            raw_input: None,
            input_key: String::new(),
            reason: String::new(),
            tool_use_id: String::new(),
        };
        panel.denials = vec![denial("ls -la"), denial(" ")];
        panel.tab = Tab::Recent;
        panel.focus = Focus::List;
        panel.screen_reader = false;
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let has = |rows: &[String], text: &str| rows.iter().any(|row| row.trim() == text);

        let rows = shown(&panel.lines(120, 40, false, &theme));
        assert!(has(&rows, "Commands auto mode recently blocked. Approving adds no rule."), "{rows:#?}");
        panel.key(enter, &mut policy);
        let rows = shown(&panel.lines(120, 40, false, &theme));
        assert!(has(&rows, "Esc will approve 1 blocked call"), "{rows:#?}");
        assert!(!rows.iter().any(|row| row.contains("(approved)")), "{rows:#?}");

        let rows = shown(&panel.lines(100, 40, false, &theme));
        assert!(has(&rows, "Marks cleared: terminal shrank."), "{rows:#?}");
        assert!(!rows.iter().any(|row| row.contains("Esc will")), "{rows:#?}");
        let rows = shown(&panel.lines(120, 40, false, &theme));
        assert!(has(&rows, "Marks cleared: terminal shrank."), "growing back keeps the note");
        panel.key(enter, &mut policy);
        assert_eq!(panel.approved.iter().copied().collect::<Vec<_>>(), [0]);
        let rows = shown(&panel.lines(120, 40, false, &theme));
        assert!(!rows.iter().any(|row| row.contains("Marks cleared")), "{rows:#?}");

        panel.screen_reader = true;
        let rows = shown(&panel.lines(100, 30, false, &theme));
        assert!(!rows.iter().any(|row| row.contains("Marks cleared")), "{rows:#?}");
        for text in [
            "Command for row 1:",
            "ls -la",
            "Input for row 2:",
            "Input not shown",
            "This row can't be approved here: its input can't be read",
        ] {
            assert!(has(&rows, text), "{text}: {rows:#?}");
        }
        assert!(rows.iter().any(|row| row.ends_with("Run it (approved)")), "{rows:#?}");
        assert!(rows.iter().any(|row| row.ends_with("Run it (can't be approved)")), "{rows:#?}");
        assert!(!panel.unmarked.get(), "a shrink keeps a screen reader's marks");
    }

    fn shown(lines: &[Line<'static>]) -> Vec<String> {
        lines.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>().trim_end().to_string()).collect()
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    #[test]
    fn delete_question_is_a_standard_dialog_and_ctrl_c_twice_cancels_it() {
        let cwd = std::env::temp_dir().join(format!("permissions-panel-frame-{}", std::process::id()));
        let mut policy = PermissionPolicy::new(Mode::Default, &[], &[], &[], cwd.clone(), Vec::new(), true);
        let mut panel = PermissionsPanel::new(&cwd, cwd.clone(), &policy);
        let theme = Theme::for_name("dark");
        let entry = Entry {
            behavior: Behavior::Allow,
            source: Source::Local,
            tool: "Bash".into(),
            content: Some("git status".into()),
            text: "Bash(git status)".into(),
        };
        panel.view = View::Delete { entry, yes: false };
        let lines = panel.lines(60, 40, false, &theme);
        assert_eq!(lines[0].spans[0].content, "\u{2500}".repeat(60));
        assert_eq!(lines[0].spans[0].style.fg, Some(theme.warning));
        let rows = shown(&lines);
        assert_eq!(rows[1], "  Delete allow rule?");
        assert!(rows.iter().any(|row| row == "    Bash(git status)"), "{rows:#?}");
        assert!(rows.iter().any(|row| row == "  \u{276f} No, cancel"), "{rows:#?}");
        assert!(!rows.iter().any(|row| row.contains('\u{256d}')), "{rows:#?}");
        assert_eq!(rows.last().unwrap(), "  enter to confirm \u{b7} esc to cancel");

        assert!(matches!(panel.key(ctrl('c'), &mut policy), KeyOutcome::Stay));
        assert!(matches!(panel.view, View::Delete { .. }));
        assert_eq!(shown(&panel.lines(60, 40, false, &theme)).last().unwrap(), "  Press Ctrl-C again to cancel");
        assert!(matches!(panel.key(ctrl('c'), &mut policy), KeyOutcome::Stay));
        assert!(matches!(panel.view, View::Tabs));
        assert!(matches!(panel.key(ctrl('c'), &mut policy), KeyOutcome::Dismissed(_)));
    }

    #[test]
    fn switching_built_in_rules_asks_first_and_ctrl_d_twice_goes_back() {
        let cwd = std::env::temp_dir().join(format!("permissions-panel-builtins-{}", std::process::id()));
        let mut policy = PermissionPolicy::new(Mode::Default, &[], &[], &[], cwd.clone(), Vec::new(), true);
        let mut panel = PermissionsPanel::new(&cwd, cwd.clone(), &policy);
        let theme = Theme::for_name("dark");
        let press = |code| KeyEvent::new(code, KeyModifiers::NONE);
        panel.controls[1] = BuiltinState { control: Control::User, enabled: true };
        panel.view = View::Builtins { section: 1, sel: 0, status: None };
        let lines = panel.lines(80, 60, false, &theme);
        assert_eq!(lines[0].spans[0].style.fg, None, "B0 has no colour");
        let rows = shown(&lines);
        assert_eq!(rows[1], "  Built-in rules");
        assert!(rows.iter().any(|row| row == "  \u{276f} Disable built-in rules for this section"), "{rows:#?}");
        assert!(rows.iter().any(|row| row == "    Cancel"), "{rows:#?}");
        assert_eq!(rows.last().unwrap(), "  \u{2191}/\u{2193} to navigate \u{b7} enter to select \u{b7} esc to go back");

        panel.key(press(KeyCode::Enter), &mut policy);
        assert!(matches!(panel.view, View::BuiltinConfirm { section: 1, yes: false }));
        let rows = shown(&panel.lines(80, 60, false, &theme));
        assert_eq!(rows[1], "  Disable built-in rules?");
        assert!(rows[3].starts_with("  Auto mode stops applying its built-in soft deny rules on your next"), "{rows:#?}");
        assert!(rows.iter().any(|row| row == "    Yes, disable"), "{rows:#?}");
        assert!(rows.iter().any(|row| row == "  \u{276f} No, cancel"), "{rows:#?}");
        panel.key(press(KeyCode::Esc), &mut policy);
        assert!(matches!(panel.view, View::Builtins { section: 1, sel: 0, .. }));
        assert!(panel.builtin_on(1), "No leaves the built-ins on");

        panel.key(ctrl('d'), &mut policy);
        assert_eq!(shown(&panel.lines(80, 60, false, &theme)).last().unwrap(), "  Press Ctrl-D again to go back");
        panel.key(ctrl('d'), &mut policy);
        assert!(matches!(panel.view, View::Tabs));
    }

    #[test]
    fn exit_presses_count_per_key_inside_the_window() {
        let mut exit = ExitPresses::default();
        let start = Instant::now();
        assert!(!exit.press(0, "Ctrl-C", start));
        assert!(!exit.press(1, "Ctrl-D", start + Duration::from_millis(100)));
        assert!(exit.press(0, "Ctrl-C", start + Duration::from_millis(700)));
        assert!(!exit.press(0, "Ctrl-C", start + Duration::from_millis(1600)));
        assert!(!exit.press(0, "Ctrl-C", start + Duration::from_millis(2500)));
    }

    #[test]
    fn recently_blocked_footer_says_what_esc_does_with_marked_rows() {
        let cwd = std::env::temp_dir().join(format!("permissions-panel-recent-{}", std::process::id()));
        let policy = PermissionPolicy::new(Mode::Default, &[], &[], &[], cwd.clone(), Vec::new(), true);
        let mut panel = PermissionsPanel::new(&cwd, cwd.clone(), &policy);
        assert_eq!(Tab::Recent.title(), "Recently blocked");
        panel.tab = Tab::Recent;
        panel.focus = Focus::List;
        assert_eq!(panel.footer_text(200), "\u{2191}/\u{2193} to navigate \u{b7} r to retry \u{b7} enter to approve \u{b7} esc to close");
        panel.approved.extend([0, 1]);
        assert_eq!(panel.footer_text(200), "r to retry \u{b7} enter to approve \u{b7} esc to approve 2 blocked");
        panel.retry.insert(1);
        assert_eq!(panel.footer_text(200), "r to retry \u{b7} enter to approve \u{b7} esc to retry 1 blocked");
        panel.mid_turn.set(true);
        assert_eq!(panel.footer_text(200), "r to retry \u{b7} enter to approve \u{b7} esc to tell Claude next prompt");
    }

    #[test]
    fn the_tabs_follow_the_reference_layout() {
        let cwd = std::env::temp_dir().join(format!("permissions-panel-layout-{}", std::process::id()));
        let mut policy = PermissionPolicy::new(Mode::Default, &[], &[], &[], cwd.clone(), Vec::new(), true);
        let mut panel = PermissionsPanel::new(&cwd, cwd.clone(), &policy);
        let theme = Theme::for_name("dark");
        panel.tab = Tab::Allow;
        panel.focus = Focus::Header;
        panel.sel = 0;
        let lines = panel.lines(110, 42, false, &theme);
        let rows = shown(&lines);
        assert!(lines[0].spans.iter().all(|span| span.style == Style::default()), "the rule is uncoloured");
        let title = lines[1].spans.iter().find(|span| span.content == "Permissions").expect("the title");
        assert_eq!(title.style, Style::default().add_modifier(Modifier::BOLD));
        let search = rows.iter().position(|row| row == "  \u{2315} type to search").expect("the search line");
        assert_eq!((rows[search - 1].as_str(), rows[search + 1].as_str()), ("", ""));
        assert_eq!(rows[search + 2], "  \u{276f} Add a new rule\u{2026}");
        assert_eq!(lines[search + 2].spans[1].style, theme.dim_style(), "the idle pointer is dim");
        assert!(!rows.iter().any(|row| row.contains('\u{256d}') || row.contains("1. ")), "{rows:#?}");
        assert_eq!(rows.last().unwrap(), "  \u{2193} to navigate \u{b7} \u{2190}/\u{2192} to switch \u{b7} / to search \u{b7} esc to close");

        panel.tab = Tab::Auto;
        let rows = shown(&panel.lines(110, 60, false, &theme));
        assert!(rows.iter().any(|row| row.starts_with("  Extra rules for auto mode. Rules are plain sentences;")), "{rows:#?}");
        assert!(rows.iter().any(|row| row.contains(" Built-in rules \u{b7} ") && (row.contains('\u{2714}') || row.contains('\u{25ef}'))), "{rows:#?}");
        assert!(!rows.iter().any(|row| row.contains("**") || row.contains("[x]")), "{rows:#?}");
        assert!(rows.iter().any(|row| row.trim_start().starts_with("\u{2026} +") && row.ends_with("lines")), "{rows:#?}");

        panel.tab = Tab::Workspace;
        let rows = shown(&panel.lines(110, 42, false, &theme));
        let started = rows.iter().position(|row| row == &format!("  Started in:  {}", cwd.display())).expect("the started-in row");
        assert_eq!(rows[started + 1], "");
        assert_eq!(rows[started + 2], "  \u{276f} Add directory\u{2026}");
        assert_eq!(rows.last().unwrap(), "  \u{2193} to navigate \u{b7} \u{2190}/\u{2192} to switch \u{b7} esc to close");
        panel.focus = Focus::List;
        let lines = panel.lines(110, 42, false, &theme);
        assert_eq!(lines[started + 2].spans[1].style, Style::default().fg(theme.suggestion));
        assert_eq!(shown(&lines).last().unwrap(), "  \u{2190}/\u{2192} to switch \u{b7} enter to select \u{b7} esc to close");
        assert!(matches!(panel.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), &mut policy), KeyOutcome::Dismissed(text) if text == "Permissions dialog dismissed"));
    }

    #[test]
    fn narrow_fullscreen_caps_allow_list_with_more_row() {
        let cwd = std::env::temp_dir().join(format!("permissions-narrow-{}", std::process::id()));
        let policy = PermissionPolicy::new(Mode::Default, &[], &[], &[], cwd.clone(), Vec::new(), true);
        let mut panel = PermissionsPanel::new(&cwd, cwd.clone(), &policy);
        panel.entries = ["Bash", "Edit", "Read", "Write"]
            .into_iter()
            .map(|tool| Entry {
                behavior: Behavior::Allow,
                source: Source::Project,
                tool: tool.into(),
                content: None,
                text: tool.into(),
            })
            .collect();
        let theme = Theme::for_name("dark");
        panel.tab = Tab::Allow;
        panel.focus = Focus::Header;
        panel.sel = 0;
        let fs_rows = shown(&panel.lines(40, 20, true, &theme));
        assert_eq!(fs_rows.len(), 16, "{fs_rows:#?}");
        assert!(fs_rows.contains(&"    \u{2193} 2 more".to_string()), "{fs_rows:#?}");
        assert!(!fs_rows.iter().any(|row| row.contains("Read") || row.contains("Write")), "{fs_rows:#?}");
        let cl_rows = shown(&panel.lines(40, 20, false, &theme));
        assert!(!cl_rows.iter().any(|row| row.contains("more")), "{cl_rows:#?}");
        assert!(cl_rows.iter().any(|row| row.contains("Write")), "{cl_rows:#?}");
    }
}
