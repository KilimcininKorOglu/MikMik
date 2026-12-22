use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::{head, wrap, wrap_ansi, wrapped};
use crate::claudeai_plugins::{self as hosted, DirectoryState, DIRECTORY};
use crate::plugin_market::{InstalledPlugin, KnownMarket, ListedPlugin, PanelSource};
use crate::tui::markdown::Theme;
use crate::tui::option_list::{truncate, Lines};
use bun_width::StringWidth;
use crate::keybindings as kb;

#[path = "../plugin_panel/lists.rs"]
mod lists;
#[path = "../plugin_panel/markets.rs"]
mod markets;
#[path = "../plugin_panel/tabs.rs"]
mod tabs;
#[path = "plugin_options.rs"]
mod options;

use tabs::{BuiltinState, BUILTIN, ERRORS, INSTALLED, MARKETS, STATS};

const TABS: [&str; 6] = ["Discover", "Installed", "Built-in", "Marketplaces", "Errors", "Stats"];
const TRUST: &str = "Plugins can run code on your computer, with access to your files and shell. Make sure you trust a plugin before installing, updating, or using it. Anthropic does not control what MCP servers, files, or other software are included in plugins and cannot verify that they will work as intended or that they won't change. See each plugin's homepage for more information.";
const INSTALL_CHOICES: [(&str, &str); 3] = [
    ("Install for you (user scope)", "user"),
    ("Install for all collaborators on this repository (project scope)", "project"),
    ("Install for you, in this repo only (local scope)", "local"),
];
const INSTALLED_ACTIONS: [&str; 6] =
    ["Disable plugin", "Add to favorites", "Mark for update", "Update now", "Uninstall", "Back to plugin list"];
const ADD_EXAMPLES: [&str; 4] = [
    "owner/repo (GitHub)",
    "git@github.com:owner/repo.git (SSH)",
    "https://example.com/marketplace.json",
    "./path/to/marketplace",
];
const MANAGED: &str = "This plugin is managed by your organization. Contact your admin to disable it.";
const APPLIES: &str = "Applies when you close this menu.";
const DATA_CHOICES: [&str; 3] = ["Yes, uninstall and delete its data", "Yes, uninstall and keep its data", "No, cancel"];
const DATA_CANCEL: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProjectChoice {
    Disable,
    Uninstall,
    Cancel,
}

fn project_uninstall_choices(id: &str) -> Vec<(&'static str, ProjectChoice)> {
    let mut choices = Vec::with_capacity(3);
    if !crate::plugin_market::enabled_by_policy(id) {
        choices.push(("Disable for me", ProjectChoice::Disable));
    }
    choices.push(("Uninstall for everyone", ProjectChoice::Uninstall));
    choices.push(("No, cancel", ProjectChoice::Cancel));
    choices
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Activation {
    Activated,
    LoadFailed,
    ReloadRequired,
    NeedsConfig,
}

const NEEDS_SETUP_SOME: &str = " A bundled MCP server needs setup before it can start. Select its plugin in /plugin's Installed tab and choose Configure.";

fn activate_after_install(ids: &[String]) -> Activation {
    let Ok(cwd) = std::env::current_dir() else { return Activation::ReloadRequired };
    let loaded = crate::skills::installed_plugins_with_ids(&cwd);
    let servers = loaded.iter().filter(|(_, _, key)| ids.contains(key)).any(|(_, root, _)| {
        let mcp = crate::plugin_list::plugin_mcp_servers(root).is_some_and(|servers| servers.as_object().is_some_and(|servers| !servers.is_empty()));
        let manifest = std::fs::read_to_string(root.join(".claude-plugin").join("plugin.json")).ok().and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok());
        let lsp = root.join(".lsp.json").is_file() || manifest.is_some_and(|manifest| manifest.get("lspServers").is_some_and(|servers| !servers.is_null()));
        mcp || lsp
    });
    let deferred_search = !crate::tools::inline_deferred();
    if servers && !deferred_search && crate::api::produced_output() {
        return Activation::ReloadRequired;
    }
    crate::localcmd::refresh_plugins(&cwd);
    let loaded = crate::skills::installed_plugins_with_ids(&cwd);
    let settings = crate::config::skills_settings(&cwd);
    let on = |id: &String| settings.get("enabledPlugins").and_then(|table| table.get(id)) == Some(&serde_json::Value::Bool(true));
    if ids.iter().any(|id| on(id) && !loaded.iter().any(|(_, _, key)| key == id)) {
        return Activation::LoadFailed;
    }
    let waits = |(_, root, key): &(String, std::path::PathBuf, String)| {
        ids.contains(key)
            && crate::plugin_list::plugin_mcp_servers_for(root, key).1.iter().any(|report| report.get("type").and_then(serde_json::Value::as_str) == Some("mcpb-needs-config"))
    };
    if loaded.iter().any(waits) {
        return Activation::NeedsConfig;
    }
    Activation::Activated
}

fn single_install_note(activation: Activation) -> &'static str {
    match activation {
        Activation::Activated => " Plugin is now active.",
        Activation::NeedsConfig => " Plugin is now active. Its bundled MCP server needs setup before it can start. Select the plugin in /plugin's Installed tab and choose Configure.",
        Activation::LoadFailed => " The plugin couldn't load. See /plugin for details.",
        Activation::ReloadRequired => " Run /reload-plugins to apply.",
    }
}

struct NotInstalled {
    name: String,
    reason: String,
    ours: bool,
}

const BY_COMMAND: &str = "installed by running a command on this machine \u{2014} open its details (Enter) to review the command and install it from there";
const FULL_ERROR: &str = "Installing a plugin from its details (Enter) in /plugin shows its full error.";
const OUR_REASON_UNITS: usize = 1000;

fn hidden_runs() -> &'static regex::Regex {
    static HIDDEN: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"[\p{Cc}\p{Cf}\p{Co}\p{Cn}\p{Default_Ignorable_Code_Point}\x{2028}\x{2029}\x{2800}]+").expect("hidden characters")
    });
    &HIDDEN
}

fn first_line(text: &str) -> String {
    use crate::code_review_eval::format::{before, cut_units, js_len};
    let line = hidden_runs().replace_all(before(text, "\n"), "").into_owned();
    if js_len(&line) > 200 {
        format!("{}\u{2026}", cut_units(&line, 200))
    } else {
        line
    }
}

fn plain_text(text: &str) -> String {
    hidden_runs().replace_all(text, " ").trim().to_string()
}

fn listed_name(name: &str) -> String {
    plain_text(&first_line(name))
}

fn not_installed_list(failed: &[NotInstalled], detailed: bool) -> String {
    use crate::code_review_eval::format::{cut_units, js_len};
    let mut cut_any = false;
    let shown: Vec<String> = failed
        .iter()
        .take(2)
        .map(|failure| {
            let reason = if failure.reason.is_empty() { "unknown error" } else { failure.reason.as_str() };
            let text = if failure.ours {
                let plain = plain_text(reason);
                if js_len(&plain) > OUR_REASON_UNITS { format!("{}\u{2026}", cut_units(&plain, OUR_REASON_UNITS)) } else { plain }
            } else {
                let line = first_line(reason);
                cut_any |= js_len(&line) > 200 || regex::Regex::new(r"\n\s*\S").expect("static pattern").is_match(reason);
                plain_text(&line)
            };
            let text = if text.is_empty() { "unknown error".to_string() } else { text };
            let name = listed_name(&failure.name);
            if detailed { format!("{name} ({text})") } else { name }
        })
        .collect();
    let more = failed.len().saturating_sub(2);
    let more = if more > 0 { format!(" and {more} more") } else { String::new() };
    let full = if detailed && cut_any { format!(". {FULL_ERROR}") } else { String::new() };
    format!("{}{more}{full}", shown.join(if detailed { "; " } else { ", " }))
}

fn bulk_install_line(installed: usize, failed: &[NotInstalled], activation: Activation, off_by_default: &[String], off_in_settings: &[String]) -> String {
    let off = format!(
        "{}{}",
        if off_by_default.is_empty() { String::new() } else { format!(" Off by default (turn on in /plugin): {}.", off_by_default.join(", ")) },
        if off_in_settings.is_empty() { String::new() } else { format!(" Off in your settings: {}.", off_in_settings.join(", ")) },
    );
    let active = installed - off_by_default.len() - off_in_settings.len();
    if failed.is_empty() {
        let note = match activation {
            Activation::LoadFailed => " Some plugins couldn't load. See /plugin for details.".to_string(),
            _ if active == 0 => String::new(),
            Activation::Activated | Activation::NeedsConfig => format!(
                " {} now active.{}",
                if active == 1 { "Plugin is" } else { "Plugins are" },
                if activation == Activation::NeedsConfig { NEEDS_SETUP_SOME } else { "" }
            ),
            Activation::ReloadRequired => " Run /reload-plugins to apply.".to_string(),
        };
        return format!("\u{2713} Installed {installed} {}.{note}{off}", if installed == 1 { "plugin" } else { "plugins" });
    }
    if installed == 0 {
        return format!("Couldn't install: {}", not_installed_list(failed, true));
    }
    let note = match activation {
        Activation::LoadFailed => " Some installed plugins couldn't load. See /plugin for details.".to_string(),
        _ if active == 0 => String::new(),
        Activation::Activated | Activation::NeedsConfig => format!(
            "{}{}",
            if active == 1 { " The installed plugin is now active." } else { " Installed plugins are now active." },
            if activation == Activation::NeedsConfig { NEEDS_SETUP_SOME } else { "" }
        ),
        Activation::ReloadRequired => " Run /reload-plugins to apply.".to_string(),
    };
    format!("\u{2713} Installed {installed} of {} plugins. Not installed: {}.{note}{off}", installed + failed.len(), not_installed_list(failed, false))
}

fn installed_off(id: &str) -> Option<bool> {
    let cwd = std::env::current_dir().ok()?;
    let settings = crate::config::skills_settings(&cwd);
    match settings.get("enabledPlugins").and_then(|table| table.get(id)) {
        Some(serde_json::Value::Bool(false)) => Some(false),
        Some(_) => None,
        None => {
            let root = crate::plugin_market::installed_root(id)?;
            let manifest = std::fs::read_to_string(root.join(".claude-plugin").join("plugin.json")).ok()?;
            let manifest: serde_json::Value = serde_json::from_str(&manifest).ok()?;
            (manifest.get("defaultEnabled") == Some(&serde_json::Value::Bool(false))).then_some(true)
        }
    }
}

const MISCLICK: Duration = Duration::from_millis(250);

pub(in crate::tui) enum Opened {
    Panel(Plugin),
    Done { result: Option<String>, reload: bool },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::tui) enum Action {
    Enable,
    Disable,
    Uninstall,
    Configure,
}

#[derive(Clone, Copy)]
enum Back {
    Discover,
    Browse(usize, usize),
}

enum DetailAction<'a> {
    Install(&'static str),
    Open(&'a str),
    Cancel,
}

fn detail_actions(plugin: &ListedPlugin) -> impl Iterator<Item = (&'static str, DetailAction<'_>)> {
    let home = plugin.homepage.as_deref().map(|url| ("Open homepage", DetailAction::Open(url)));
    let repo = plugin.repository.as_ref().map(|repo| {
        (if repo.github { "View on GitHub" } else { "View repository" }, DetailAction::Open(repo.url.as_str()))
    });
    INSTALL_CHOICES.into_iter().map(|(label, scope)| (label, DetailAction::Install(scope)))
        .chain(home).chain(repo).chain([("Not now", DetailAction::Cancel)])
}

struct ConfirmAdd {
    input: String,
    plugin: Option<String>,
    cli: bool,
    source: Option<PanelSource>,
    error: Option<String>,
    shown_at: Instant,
    refused_at: Option<Instant>,
}

pub(in crate::tui) enum Outcome {
    Stay,
    Close { result: Option<String>, reload: bool },
    OpenMcp(String),
}

enum View {
    List,
    Details(ListedPlugin, usize, Back),
    Installed(usize, usize),
    Market(usize, usize),
    Browse(usize, usize),
    Add(String),
    ConfirmAdd(Box<ConfirmAdd>),
    Failed(String),
    ProjectUninstall(usize, usize),
    DataCleanup(usize, u64, usize),
    BuiltIn(usize, usize),
    Page(tabs::Entry, usize),
    ConfirmRemove { index: usize, choice: usize, back: Option<usize> },
    ErrorUninstall { index: usize, label: String, choice: usize },
    ErrorRemoveExtra { name: String, scopes: Vec<&'static str>, keep: bool, choice: usize },
    Options(usize, Box<options::Form>),
}

pub(in crate::tui) struct Plugin {
    close_presses: crate::tui::dialog_guide::Presses,
    tab: usize,
    view: View,
    markets: Vec<KnownMarket>,
    directory_state: DirectoryState,
    directory_load: Option<tokio::sync::oneshot::Receiver<KnownMarket>>,
    installed: Vec<InstalledPlugin>,
    builtins: Vec<BuiltinState>,
    favorites: indexmap::IndexSet<String>,
    kept: BTreeSet<String>,
    show_disabled: bool,
    builtin_row: usize,
    list_scroll: crate::tui::option_list::Scroll,
    reader: crate::tui::option_list::Scroll,
    error_row: usize,
    error_expanded: Option<usize>,
    stats_tab: bool,
    skill_doctor_notice: bool,
    stats: Vec<SkillStat>,
    stats_scroll: usize,
    stats_max_scroll: Cell<usize>,
    discover: usize,
    discover_market: Option<usize>,
    installed_row: usize,
    market_row: usize,
    marks: markets::Marks,
    market_note: Option<String>,
    pending: BTreeMap<String, bool>,
    error: Option<String>,
    search: Search,
    notice: Option<String>,
    /// Uninstall warnings (saved options or secrets that may remain); shown
    /// under the notice and repeated in the result when the menu closes.
    warnings: Vec<String>,
    grant_notices: BTreeMap<String, String>,
    /// A line the details screen shows over the plugin, such as why a typed
    /// install opened it instead of installing.
    details_note: Option<&'static str>,
    changed: bool,
    add_cli: bool,
    marked: HashSet<String>,
    mcps: std::cell::RefCell<Vec<tabs::McpServer>>,
    live_mcps: bool,
    mcp_error: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    skills: Vec<tabs::SkillRow>,
    failed: Vec<tabs::FailedPlugin>,
    flagged: Vec<tabs::FlaggedPlugin>,
    flagged_seen: Cell<bool>,
    install_errors: BTreeMap<String, Vec<String>>,
    disused: BTreeMap<String, i64>,
}

impl Default for Plugin {
    fn default() -> Self {
        let mut plugin = Plugin {
            close_presses: Default::default(),
            tab: 0,
            view: View::List,
            markets: Vec::new(),
            directory_state: hosted::directory_state(),
            directory_load: None,
            installed: Vec::new(),
            builtins: Vec::new(),
            favorites: Default::default(),
            kept: BTreeSet::new(),
            show_disabled: false,
            builtin_row: 0,
            list_scroll: Default::default(),
            reader: Default::default(),
            error_row: 0,
            error_expanded: None,
            stats_tab: false,
            skill_doctor_notice: false,
            stats: Vec::new(),
            stats_scroll: 0,
            stats_max_scroll: Cell::new(0),
            discover: 0,
            discover_market: None,
            installed_row: 0,
            marks: markets::Marks::default(),
            market_note: None,
            market_row: 0,
            pending: BTreeMap::new(),
            error: None,
            search: Search::default(),
            notice: None,
            warnings: Vec::new(),
            grant_notices: BTreeMap::new(),
            details_note: None,
            changed: false,
            add_cli: false,
            marked: HashSet::new(),
            mcps: std::cell::RefCell::new(Vec::new()),
            live_mcps: false,
            mcp_error: Default::default(),
            skills: Vec::new(),
            failed: Vec::new(),
            flagged: Vec::new(),
            flagged_seen: Cell::new(false),
            install_errors: BTreeMap::new(),
            disused: BTreeMap::new(),
        };
        plugin.refresh();
        plugin
    }
}

impl Plugin {
    pub(super) fn with_session(cwd: &Path, model: &str) -> Self {
        let mut plugin = if crate::commands::listed_skill("skill-doctor") {
            Self { stats_tab: true, stats: skill_stats(cwd, model), live_mcps: true, ..Self::default() }
        } else {
            Self { live_mcps: true, ..Self::default() }
        };
        plugin.skills = tabs::session_skills(cwd, model);
        plugin.failed = tabs::failed_plugins(cwd, &plugin.flagged);
        plugin.disused = crate::skills::disused_plugin_ids(cwd).into_iter().collect();
        plugin
    }

    fn tab_count(&self) -> usize {
        TABS.len() - usize::from(!self.stats_tab)
    }

    pub(super) fn skill_doctor(cwd: &Path, model: &str) -> Self {
        Self { tab: STATS, skill_doctor_notice: true, ..Self::with_session(cwd, model) }
    }

    pub(super) fn stats(cwd: &Path, model: &str) -> Self {
        Self { tab: STATS, ..Self::with_session(cwd, model) }
    }

    pub(super) fn discover_target(mut self, plugin: Option<&str>, query: Option<&str>) -> Opened {
        if let Some(query) = query.filter(|_| self.discover_available().next().is_some()) {
            self.search.set(query.to_string());
            self.search.focused = true;
        }
        if let Some(name) = plugin {
            let listed = |markets: &[crate::plugin_market::KnownMarket], market: Option<&str>| {
                markets.iter().filter(|known| market.is_none_or(|market| known.name == market)).flat_map(|known| known.plugins.iter()).find(|plugin| plugin.name == name).cloned()
            };
            let found = listed(&self.markets, None).or_else(|| {
                let market = crate::plugin_market::refresh_for_missing_plugin(name)?;
                self.refresh();
                listed(&self.markets, Some(&market))
            });
            self.view = match found {
                None => View::Failed(format!("Plugin \"{name}\" not found in any marketplace")),
                Some(plugin) if crate::plugin_market::installed_globally(&plugin.id()) => View::Failed(
                    crate::plugin_market::install_options_refusal(&plugin.id())
                        .unwrap_or_else(|| format!("Plugin '{}' is already installed. Manage it in /plugin.", plugin.id())),
                ),
                Some(plugin) => View::Details(plugin, 0, Back::Discover),
            };
        }
        Opened::Panel(self)
    }

    pub(super) fn with_details_note(mut self, note: &'static str) -> Self {
        self.details_note = Some(note);
        self
    }

    pub(super) fn browse_target(mut self, market: &str, plugin: Option<&str>) -> Opened {
        self.target_browse(market, plugin);
        Opened::Panel(self)
    }

    fn target_browse(&mut self, market: &str, plugin: Option<&str>) {
        self.tab = 0;
        let Some(index) = self.markets.iter().position(|known| known.name == market && known.failure.is_none()) else {
            self.view = View::Failed(match self.markets.iter().find(|known| known.name == market).and_then(|known| known.failure.as_deref()) {
                Some(error) => format!("Couldn't load marketplace \"{market}\": {error}"),
                None => format!("Marketplace \"{market}\" not found"),
            });
            return;
        };
        self.view = match plugin {
            None => View::Browse(index, 0),
            Some(name) => match self.markets[index].plugins.iter().find(|listed| listed.name == name).cloned() {
                Some(listed) if crate::plugin_market::installed_globally(&listed.id()) => View::Failed(
                    crate::plugin_market::install_options_refusal(&listed.id())
                        .unwrap_or_else(|| format!("Plugin '{}' is already installed globally. Manage it in /plugin.", listed.id())),
                ),
                Some(listed) => View::Details(listed, 0, Back::Browse(index, 0)),
                None => View::Failed(format!("Plugin \"{name}\" not found in marketplace \"{market}\"")),
            },
        };
    }

    pub(super) fn confirm_add(mut self, input: &str, plugin: Option<String>, cli: bool) -> Opened {
        let (source, error) = match crate::plugin_market::panel_source(input) {
            Ok(source) => match source.known.clone() {
                Some(known) => return self.browse_target(&known, plugin.as_deref()),
                None => (Some(source), None),
            },
            Err(error) => (None, Some(error)),
        };
        self.view = View::ConfirmAdd(Box::new(ConfirmAdd {
            input: input.to_string(),
            plugin,
            cli,
            source,
            error,
            shown_at: Instant::now(),
            refused_at: None,
        }));
        Opened::Panel(self)
    }

    pub(super) fn add_prompt(mut self, initial: String) -> Opened {
        self.add_cli = true;
        let auto = !initial.is_empty();
        self.view = View::Add(initial);
        if auto {
            if let Outcome::Close { result, reload } = self.submit_add() {
                return Opened::Done { result, reload };
            }
        }
        Opened::Panel(self)
    }

    pub(super) fn installed_target(mut self, plugin: Option<&str>, action: Option<Action>) -> Opened {
        self.tab = INSTALLED;
        let (Some(target), Some(action)) = (plugin, action) else { return Opened::Panel(self) };
        let (name, market) = match target.rfind('@').filter(|at| *at > 0) {
            Some(at) => (&target[..at], Some(&target[at + 1..])),
            None => (target, None),
        };
        let found = self.installed.iter().rposition(|installed| {
            installed.name.to_lowercase() == name.to_lowercase() && market.is_none_or(|market| installed.market == market)
        });
        let Some(index) = found else {
            let builtin = self.builtins.iter().position(|state| {
                state.built.name.eq_ignore_ascii_case(name) && market.is_none_or(|market| market == "builtin")
            });
            if let Some(index) = builtin {
                self.tab = BUILTIN;
                self.view = View::BuiltIn(index, 0);
                return Opened::Panel(self);
            }
            return Opened::Done { result: Some(format!("Plugin \"{target}\" isn't installed in this project")), reload: false };
        };
        self.view = View::Installed(index, 0);
        if action == Action::Configure {
            let id = self.installed[index].id.clone();
            if let Some(refusal) = crate::plugin_market::panel_configure_refusal(&id) {
                return Opened::Done { result: Some(refusal), reload: false };
            }
            if self.installed[index].options.is_empty() {
                return Opened::Done { result: Some(format!("Plugin \"{id}\" has no options.")), reload: false };
            }
            self.open_options(index);
            return Opened::Panel(self);
        }
        self.run(index, action);
        Opened::Panel(self)
    }

    pub(super) fn markets_target(mut self, name: &str, update: bool) -> Opened {
        self.tab = MARKETS;
        let Some(index) = self.markets.iter().position(|market| market.name == name) else { return Opened::Panel(self) };
        self.market_row = index + 1;
        if name == DIRECTORY && (!update || self.directory_state == DirectoryState::Off) {
            self.view = View::Market(index, if self.directory_state == DirectoryState::Off { 0 } else { 2 });
            return Opened::Panel(self);
        }
        self.marks.mark(name, update);
        match self.apply_marks(None) {
            Outcome::Close { result, reload } => Opened::Done { result, reload },
            // The marks never open a server's page; the panel stays.
            Outcome::Stay | Outcome::OpenMcp(_) => Opened::Panel(self),
        }
    }

    fn run(&mut self, index: usize, action: Action) {
        let Some(plugin) = self.installed.get(index) else { return };
        let (id, name, scope) = (plugin.id.clone(), plugin.name.clone(), plugin.scope.clone());
        if !matches!(scope.as_str(), "user" | "project" | "local") {
            self.error = Some(MANAGED.into());
            return;
        }
        let (verb, done) = match action {
            Action::Enable => ("enable", "Turned on"),
            Action::Disable => ("disable", "Turned off"),
            Action::Uninstall => ("uninstall", "Uninstalled"),
            Action::Configure => return,
        };
        let outcome = match action {
            Action::Uninstall if crate::plugin_market::enabled_in_project(&id) => {
                let choices = project_uninstall_choices(&id);
                let focus = if crate::plugin_market::enabled_by_policy(&id) { choices.len() - 1 } else { 0 };
                self.view = View::ProjectUninstall(index, focus);
                return;
            }
            Action::Uninstall => {
                let records = self.installed.iter().filter(|installed| installed.id == id).count();
                if let Some(size) = crate::plugin_market::plugin_data_size(&id).filter(|_| records <= 1) {
                    self.view = View::DataCleanup(index, size, DATA_CANCEL);
                    return;
                }
                crate::plugin_market::panel_uninstall(&id, &scope, false).map(|done| self.warnings.extend(done.warning))
            }
            _ => crate::plugin_market::panel_toggle(&id, action == Action::Enable),
        };
        match outcome {
            Ok(()) => {
                self.pending.remove(&id);
                self.set_grant_notice(&id, action == Action::Enable);
                self.acted(format!("\u{2714} {done} {name}. {APPLIES}"))
            }
            Err(message) => self.error = Some(format!("Couldn't {verb}: {message}")),
        }
    }

    fn acted(&mut self, notice: String) {
        self.notice = Some(notice);
        self.mark_changed(true);
        self.error = None;
        self.refresh();
        self.view = View::List;
        self.tab = INSTALLED;
    }

    fn directory(&self) -> Option<&KnownMarket> {
        self.markets.first().filter(|market| market.name == DIRECTORY)
    }

    pub(super) fn start_directory_load(&mut self) {
        if self.directory_state != DirectoryState::On || self.tab == STATS {
            return;
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.directory_load = Some(rx);
        std::thread::spawn(move || {
            let failure = hosted::refresh_directory().err();
            if tx.send(crate::plugin_market::panel_directory(failure)).is_ok() {
                crate::tui::frame_clock::wake();
            }
        });
    }

    pub(in crate::tui) fn poll_directory(&mut self) {
        let Some(load) = &mut self.directory_load else { return };
        match load.try_recv() {
            Ok(market) => {
                self.markets[0] = market;
                if matches!(self.view, View::List) && self.tab == 0 {
                    self.discover = self.discover.min(self.discover_matches().count().saturating_sub(1));
                }
            }
            Err(tokio::sync::oneshot::error::TryRecvError::Empty) => return,
            Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {}
        }
        self.directory_load = None;
        crate::tui::frame_clock::changed();
    }

    fn refresh(&mut self) {
        self.discover_market = None;
        let mut markets = crate::plugin_market::known_markets();
        markets.retain(|market| market.name != DIRECTORY);
        match self.directory_state {
            DirectoryState::On => {
                let previous = self.directory().and_then(|dir| dir.failure.clone());
                markets.insert(0, crate::plugin_market::panel_directory(previous));
            }
            DirectoryState::Off => markets.insert(0, KnownMarket {
                name: DIRECTORY.into(), origin: "Built in \u{b7} turned off".into(),
                plugins: Vec::new(), updated: String::new(), failure: None,
            }),
            DirectoryState::Unavailable => {}
        }
        self.markets = markets;
        self.installed = crate::plugin_market::installed_plugins();
        self.builtins = tabs::builtin_states();
        self.favorites = tabs::read_favorites();
        self.flagged = tabs::flagged_plugins();
        self.install_errors = tabs::install_errors(&self.installed);
    }

    fn discover_available(&self) -> impl Iterator<Item = &ListedPlugin> {
        let installed: std::collections::HashSet<_> = self.installed.iter().map(|plugin| plugin.id.as_str()).collect();
        self.markets
            .iter()
            .flat_map(|market| &market.plugins)
            .filter(move |plugin| installed.is_empty() || !installed.contains(plugin.id().as_str()))
    }

    fn discover_matches(&self) -> impl Iterator<Item = &ListedPlugin> {
        let needle = self.search.query.to_lowercase();
        let market = self.discover_market.map(|index| &self.markets[index].name);
        self.discover_available().filter(move |plugin| {
            market.is_none_or(|name| name == &plugin.market) && plugin_matches(plugin, &needle)
        })
    }

    fn cycle_market(&mut self) {
        let installed: HashSet<_> = self.installed.iter().map(|plugin| plugin.id.as_str()).collect();
        let mut choices = self.markets.iter().enumerate().filter(|(_, market)| {
            market.plugins.iter().any(|plugin| installed.is_empty() || !installed.contains(plugin.id().as_str()))
        }).map(|(index, _)| index);
        let first = choices.next();
        let second = choices.next();
        if second.is_none() {
            return;
        }
        self.discover_market = match self.discover_market {
            None => first,
            Some(current) => second.into_iter().chain(choices).find(|index| *index > current),
        };
        self.discover = 0;
        self.list_scroll = Default::default();
    }

    fn browse_matches(&self, index: usize) -> impl Iterator<Item = &ListedPlugin> {
        let needle = self.search.query.to_lowercase();
        self.markets[index].plugins.iter().filter(move |plugin| plugin_matches(plugin, &needle))
    }

    pub(super) fn mark_changed(&mut self, changed: bool) {
        if changed {
            self.changed = true;
            crate::plugin_market::app_state::mark_needs_refresh(crate::plugin_market::app_state::Refresh::Changed);
        }
    }

    fn set_grant_notice(&mut self, id: &str, enabled: bool) {
        self.grant_notices.remove(id);
        if enabled {
            if let Some(notice) = crate::plugin_market::grants::notice(id) {
                self.grant_notices.insert(id.to_string(), notice);
            }
        }
    }

    fn warnings(&self) -> impl Iterator<Item = &String> {
        self.warnings.iter().chain(self.grant_notices.values())
    }

    fn close(&mut self, result: Option<String>) -> Outcome {
        self.warnings.extend(std::mem::take(&mut self.grant_notices).into_values());
        Outcome::Close { result: with_warnings(result, std::mem::take(&mut self.warnings)), reload: self.changed }
    }

    fn submit_add(&mut self) -> Outcome {
        let View::Add(text) = &self.view else { return Outcome::Stay };
        let input = text.trim().to_string();
        if input.is_empty() {
            self.error = Some("Please enter a marketplace source".into());
            return Outcome::Stay;
        }
        if let Some(outcome) = crate::plugin_market::panel_directory_add(&input) {
            return match outcome {
                Ok((turned_on, line)) => {
                    self.error = None;
                    self.mark_changed(turned_on);
                    if self.add_cli {
                        return self.close(Some(line));
                    }
                    self.refresh();
                    if turned_on {
                        self.tab = 0;
                        self.view = View::List;
                    } else {
                        self.error = Some(format!("{line}."));
                    }
                    Outcome::Stay
                }
                Err(message) => {
                    self.error = Some(message.trim_start_matches("Error: ").to_string());
                    if self.add_cli { self.close(Some(message)) } else { Outcome::Stay }
                }
            };
        }
        if let Err(message) = crate::plugin_market::panel_source(&input) {
            self.error = Some(message);
            return Outcome::Stay;
        }
        match crate::plugin_market::panel_add_marketplace(&input, false, self.add_cli) {
            Ok(added) => {
                self.mark_changed(true);
                self.error = None;
                if self.add_cli {
                    return self.close(Some(added_line(&added)));
                }
                self.refresh();
                self.search = Search::default();
                self.target_browse(&added.name, None);
                Outcome::Stay
            }
            Err(message) => {
                self.error = Some(message.clone());
                if self.add_cli { self.close(Some(format!("Error: {message}"))) } else { Outcome::Stay }
            }
        }
    }

    fn confirm_yes(&mut self) -> Outcome {
        let View::ConfirmAdd(confirm) = &self.view else { return Outcome::Stay };
        let (input, plugin, cli) = (confirm.input.clone(), confirm.plugin.clone(), confirm.cli);
        match crate::plugin_market::panel_add_marketplace(&input, true, cli) {
            Ok(added) => {
                self.mark_changed(true);
                if cli {
                    return self.close(Some(added_line(&added)));
                }
                self.refresh();
                self.target_browse(&added.name, plugin.as_deref());
                Outcome::Stay
            }
            Err(message) => {
                if let View::ConfirmAdd(confirm) = &mut self.view {
                    confirm.error = Some(message.clone());
                }
                if cli { self.close(Some(format!("Error: {message}"))) } else { Outcome::Stay }
            }
        }
    }

    fn disable_locally(&mut self, index: usize) {
        let Some(plugin) = self.installed.get(index) else { return };
        let (id, name) = (plugin.id.clone(), plugin.name.clone());
        match crate::plugin_market::panel_set_enabled(&id, "local", false) {
            Ok(()) => {
                self.grant_notices.remove(&id);
                self.acted(format!(
                    "\u{2714} Disabled {name} in .claude/settings.local.json{}. {APPLIES}",
                    crate::plugin_market::session_flag_note(&id)
                ))
            }
            Err(error) => self.error = Some(format!("Failed to write settings: {error}")),
        }
    }

    fn uninstall_for_project(&mut self, index: usize) {
        let Some(plugin) = self.installed.get(index) else { return };
        let (id, name) = (plugin.id.clone(), plugin.name.clone());
        let at_project = self.installed.iter().any(|installed| installed.id == id && installed.scope == "project");
        let elsewhere = self.installed.iter().any(|installed| installed.id == id && installed.scope != "project");
        let outcome = if at_project {
            crate::plugin_market::panel_uninstall(&id, "project", false).map(|done| {
                self.warnings.extend(done.warning);
                done.line
            })
        } else {
            crate::plugin_market::panel_forget_project_setting(&id).map(|()| format!("Removed {name} from .claude/settings.json"))
        };
        match outcome {
            Ok(line) => {
                self.grant_notices.remove(&id);
                if at_project && !elsewhere {
                    crate::plugin_market::app_state::remove_errors_of(std::slice::from_ref(&id));
                }
                self.acted(format!("\u{2714} {line}. {APPLIES}"))
            }
            Err(message) => self.error = Some(message),
        }
    }

    fn uninstall_with_data(&mut self, index: usize, keep: bool) {
        let Some(plugin) = self.installed.get(index) else { return };
        let (id, scope) = (plugin.id.clone(), plugin.scope.clone());
        match crate::plugin_market::panel_uninstall(&id, &scope, keep) {
            Ok(done) => {
                self.grant_notices.remove(&id);
                crate::plugin_market::app_state::remove_errors_of(std::slice::from_ref(&id));
                self.warnings.extend(done.warning);
                self.acted(format!("\u{2714} {}{}", done.line, if done.data_kept { " \u{b7} data preserved" } else { "" }));
            }
            Err(message) => self.error = Some(message),
        }
    }

    pub fn key(&mut self, key: KeyEvent, key_burst: bool) -> Outcome {
        if let Some(close) = self.close_presses.press(&key, Instant::now()) {
            return if close { self.close(None) } else { Outcome::Stay };
        }
        let down = matches!(key.code, KeyCode::Down)
            || (key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('n'));
        let up = matches!(key.code, KeyCode::Up)
            || (key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('p'));
        if matches!(self.view, View::Details(..)) && matches!(key.code, KeyCode::Tab | KeyCode::Right | KeyCode::BackTab | KeyCode::Left) {
            let count = self.tab_count();
            let step = if matches!(key.code, KeyCode::Tab | KeyCode::Right) { 1 } else { count - 1 };
            self.details_note = None;
            self.open_tab((self.tab + step) % count);
            return Outcome::Stay;
        }
        if let View::Failed(_) = self.view {
            match key.code {
                KeyCode::Esc => return self.close(None),
                KeyCode::Tab | KeyCode::Right | KeyCode::BackTab | KeyCode::Left => self.view = View::List,
                _ => return Outcome::Stay,
            }
        }
        match &mut self.view {
            View::Add(text) => {
                match key.code {
                    KeyCode::Esc => {
                        self.tab = MARKETS;
                        self.error = None;
                        self.view = View::List;
                    }
                    KeyCode::Backspace => {
                        text.pop();
                    }
                    KeyCode::Enter => return self.submit_add(),
                    KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => text.push(ch),
                    _ => {}
                }
                return Outcome::Stay;
            }
            View::ConfirmAdd(confirm) => {
                if key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER) {
                    return Outcome::Stay;
                }
                return match key.code {
                    KeyCode::Char('y' | 'Y') if confirm.source.is_some() => {
                        let now = Instant::now();
                        let early = now.duration_since(confirm.shown_at) < MISCLICK
                            || confirm.refused_at.is_some_and(|at| now.duration_since(at) < MISCLICK);
                        if early {
                            confirm.refused_at = Some(now);
                            return Outcome::Stay;
                        }
                        self.confirm_yes()
                    }
                    KeyCode::Char('n' | 'N') | KeyCode::Esc => self.close(None),
                    _ => Outcome::Stay,
                };
            }
            View::Details(plugin, choice, back) => {
                let action = match key.code {
                    KeyCode::Esc => DetailAction::Cancel,
                    KeyCode::Enter => detail_actions(plugin).nth(*choice).unwrap().1,
                    _ => {
                        if down {
                            *choice = (*choice + 1).min(detail_actions(plugin).count() - 1);
                        } else if up {
                            *choice = choice.saturating_sub(1);
                        }
                        return Outcome::Stay;
                    }
                };
                match action {
                    DetailAction::Cancel => {
                        self.details_note = None;
                        self.error = None;
                        self.view = match back {
                            Back::Discover => View::List,
                            Back::Browse(index, row) => View::Browse(*index, *row),
                        };
                    }
                    DetailAction::Open(url) => {
                        self.error = (!crate::platform::opener::spawn_url(url)).then(|| crate::platform::opener::could_not_open(url));
                    }
                    DetailAction::Install(scope) => {
                        let name = plugin.name.clone();
                        let id = plugin.id();
                        return match crate::plugin_market::panel_install(&id, scope) {
                            Ok(_) => {
                                let grants = crate::plugin_market::grants::notice(&id);
                                let note = single_install_note(activate_after_install(&[id]));
                                let line = format!("\u{2713} Installed {name}.{note}");
                                self.close(Some(match grants {
                                    Some(grants) => format!("{line}\n{grants}"),
                                    None => line,
                                }))
                            }
                            Err(message) => {
                                self.error = Some(message);
                                Outcome::Stay
                            }
                        };
                    }
                }
                return Outcome::Stay;
            }
            View::Options(..) => return self.options_key(key),
            View::Installed(index, choice) => {
                let (index, at) = (*index, *choice);
                let bundle = self.bundle_offer(index);
                let offers = self.offers_options(index);
                let count = INSTALLED_ACTIONS.len() + usize::from(offers) + usize::from(bundle.is_some());
                let View::Installed(_, choice) = &mut self.view else { unreachable!() };
                match key.code {
                    KeyCode::Esc => {
                        self.error = None;
                        self.view = View::List;
                    }
                    _ if down => *choice = (at + 1).min(count - 1),
                    _ if up => *choice = at.saturating_sub(1),
                    KeyCode::Enter if at == count - 1 => {
                        self.error = None;
                        self.view = View::List;
                    }
                    KeyCode::Enter if offers && at == count - 2 => self.open_options(index),
                    KeyCode::Enter if at == 3 && bundle.is_some() => match bundle.flatten() {
                        Some(spec) => self.open_bundle_form(index, spec),
                        None => self.error = Some("No MCPB file found in plugin".into()),
                    },
                    KeyCode::Enter if at == 0 => {
                        let enabled = self.installed.get(index).is_some_and(|plugin| plugin.enabled);
                        self.run(index, if enabled { Action::Disable } else { Action::Enable });
                    }
                    KeyCode::Enter if at == 1 => {
                        if let Some(id) = self.installed.get(index).map(|plugin| plugin.id.clone()) {
                            self.toggle_favorite(&id);
                        }
                    }
                    _ => {}
                }
                return Outcome::Stay;
            }
            View::BuiltIn(index, choice) => {
                let (index, choice) = (*index, *choice);
                self.builtin_detail_key(index, choice, key, down, up);
                return Outcome::Stay;
            }
            View::Page(entry, choice) => {
                let (entry, choice) = (*entry, *choice);
                self.page_key(entry, choice, key, down, up);
                return Outcome::Stay;
            }
            View::ProjectUninstall(index, choice) => {
                let (index, at) = (*index, *choice);
                let id = self.installed.get(index).map(|plugin| plugin.id.clone()).unwrap_or_default();
                let choices = project_uninstall_choices(&id);
                let View::ProjectUninstall(_, choice) = &mut self.view else { unreachable!() };
                match key.code {
                    _ if down => *choice = (at + 1).min(choices.len() - 1),
                    _ if up => *choice = at.saturating_sub(1),
                    KeyCode::Enter => match choices.get(at).map(|(_, value)| *value) {
                        Some(ProjectChoice::Disable) => self.disable_locally(index),
                        Some(ProjectChoice::Uninstall) => self.uninstall_for_project(index),
                        _ => {
                            self.error = None;
                            self.view = View::Installed(index, 0);
                        }
                    },
                    KeyCode::Esc => {
                        self.error = None;
                        self.view = View::Installed(index, 0);
                    }
                    _ => {}
                }
                return Outcome::Stay;
            }
            View::DataCleanup(index, _, choice) => {
                let index = *index;
                match key.code {
                    KeyCode::Esc => {
                        self.error = None;
                        self.view = View::Installed(index, 0);
                    }
                    _ if down => *choice = (*choice + 1).min(DATA_CHOICES.len() - 1),
                    _ if up => *choice = choice.saturating_sub(1),
                    KeyCode::Enter => {
                        let picked = *choice;
                        match picked {
                            0 => self.uninstall_with_data(index, false),
                            1 => self.uninstall_with_data(index, true),
                            _ => {
                                self.error = None;
                                self.view = View::Installed(index, 0);
                            }
                        }
                    }
                    _ => {}
                }
                return Outcome::Stay;
            }
            View::ConfirmRemove { .. } => return self.confirm_remove_key(key),
            View::ErrorUninstall { index, choice, .. } => {
                let (index, choice) = (*index, *choice);
                self.error_uninstall_key(index, choice, down, up, key.code);
                return Outcome::Stay;
            }
            View::ErrorRemoveExtra { .. } => {
                self.error_remove_extra_key(down, up, key.code);
                return Outcome::Stay;
            }
            View::Market(index, choice) => {
                let (index, at) = (*index, *choice);
                let directory = self.markets.get(index).is_some_and(|market| market.name == DIRECTORY);
                let off = directory && self.directory_state == DirectoryState::Off;
                let actions = if off { 1 } else { 3 };
                match key.code {
                    KeyCode::Esc => {
                        self.market_note = None;
                        self.error = None;
                        self.view = View::List;
                    }
                    _ if down => *choice = (*choice + 1).min(actions - 1),
                    _ if up => *choice = choice.saturating_sub(1),
                    KeyCode::Enter if directory && (off || at == 2) => {
                        match hosted::set_directory_enabled(off) {
                            Ok(()) => {
                                self.mark_changed(true);
                                return self.close(None);
                            }
                            Err(error) => self.error = Some(error.to_string()),
                        }
                    }
                    KeyCode::Enter if at == 0 => {
                        self.search = Search::default();
                        self.list_scroll = Default::default();
                        self.view = View::Browse(index, 0);
                    }
                    KeyCode::Enter if at == 1 => self.update_from_details(index, at),
                    KeyCode::Enter => self.view = View::ConfirmRemove { index, choice: 1, back: Some(at) },
                    _ => {}
                }
                return Outcome::Stay;
            }
            View::Browse(index, row) => {
                let (index, focus) = (*index, *row);
                if !self.search.focused && matches!(key.code, KeyCode::Char(' ' | 'i')) {
                    let focused = self.browse_matches(index).nth(focus).cloned();
                    if let Some(outcome) = self.mark_key(key, focused.as_ref(), Some(index)) {
                        return outcome;
                    }
                }
                let View::Browse(index, row) = &mut self.view else { unreachable!() };
                let index = *index;
                let total = self.markets.get(index).map_or(0, |market| market.plugins.len());
                match self.search.key(key, *row, total) {
                    SearchKey::Edited => *row = 0,
                    SearchKey::Kept => {}
                    SearchKey::Passed => {
                        match key.code {
                            KeyCode::Esc => {
                                self.search = Search::default();
                                self.marked.clear();
                                self.tab = MARKETS;
                                self.view = View::Market(index, 0);
                            }
                            _ if down => {
                                let next = self.browse_matches(index).nth(focus + 1).is_some();
                                self.view = View::Browse(index, focus + usize::from(next));
                            }
                            _ if up => *row = row.saturating_sub(1),
                            KeyCode::Home => *row = 0,
                            KeyCode::End => {
                                let last = self.browse_matches(index).count().saturating_sub(1);
                                self.view = View::Browse(index, last);
                            }
                            KeyCode::PageDown | KeyCode::PageUp => *row = self.list_scroll.page(*row, key.code == KeyCode::PageDown),
                            KeyCode::Enter => {
                                let selected = self.browse_matches(index).nth(focus).cloned();
                                if let Some(plugin) = selected {
                                    self.view = View::Details(plugin, 0, Back::Browse(index, focus));
                                }
                            }
                            _ => {}
                        }
                    }
                }
                return Outcome::Stay;
            }
            View::List | View::Failed(_) => {}
        }
        if self.tab == 0 && key.code == KeyCode::Char('s') && key.modifiers == KeyModifiers::CONTROL {
            self.cycle_market();
            return Outcome::Stay;
        }
        let suppress_search_activation =
            key_burst && !self.search.focused && matches!(key.code, KeyCode::Char(_));
        if self.tab == 0 && matches!(self.view, View::List) && !self.search.focused && matches!(key.code, KeyCode::Char(' ' | 'i')) {
            let focused = self.discover_matches().nth(self.discover).cloned();
            if let Some(outcome) = self.mark_key(key, focused.as_ref(), None) {
                return outcome;
            }
        }
        if self.tab == 0 && !suppress_search_activation {
            let any = key.code == KeyCode::Up && self.discover_available().next().is_some();
            match self.search.key(key, self.discover, usize::from(any)) {
                SearchKey::Edited => {
                    self.discover = 0;
                    return Outcome::Stay;
                }
                SearchKey::Kept => return Outcome::Stay,
                SearchKey::Passed => {}
            }
        }
        // Installed and Built-in: the tab keys and Esc are the frame's while
        // the search field is at rest (or empty); every other key is the
        // list's or the field's.
        if matches!(self.tab, INSTALLED | BUILTIN) {
            let switching = matches!(key.code, KeyCode::Tab | KeyCode::BackTab | KeyCode::Left | KeyCode::Right)
                && (!self.search.focused || self.search.query.is_empty());
            let leaving = key.code == KeyCode::Esc && !self.search.focused;
            if !switching && !leaving {
                if !suppress_search_activation {
                    if let Some(outcome) = self.list_key(key, down, up) {
                        return outcome;
                    }
                }
                return Outcome::Stay;
            }
        }
        if self.tab == MARKETS {
            if let Some(outcome) = self.markets_key(key) {
                return outcome;
            }
        }
        let key = if self.tab == ERRORS && matches!(self.view, View::List) {
            let count = self.error_rows().len();
            if count == 0 {
                key
            } else {
                match crate::tui::option_list::read_key(count, &self.reader, &mut self.error_row, key) {
                    Some(key) => key,
                    None => return Outcome::Stay,
                }
            }
        } else {
            key
        };
        match key.code {
            KeyCode::Esc => return self.close(None),
            KeyCode::Tab | KeyCode::Right => self.open_tab((self.tab + 1) % self.tab_count()),
            KeyCode::BackTab | KeyCode::Left => self.open_tab((self.tab + self.tab_count() - 1) % self.tab_count()),
            _ => match self.tab {
                0 => {
                    if down {
                        let more = self.discover_matches().nth(self.discover + 1).is_some();
                        self.discover += usize::from(more);
                    } else if up {
                        self.discover = self.discover.saturating_sub(1);
                    } else if matches!(key.code, KeyCode::Home | KeyCode::End) {
                        self.discover = if key.code == KeyCode::Home { 0 } else { self.discover_matches().count().saturating_sub(1) };
                    } else if matches!(key.code, KeyCode::PageDown | KeyCode::PageUp) {
                        self.discover = self.list_scroll.page(self.discover, key.code == KeyCode::PageDown);
                    } else if key.code == KeyCode::Enter {
                        let selected = self.discover_matches().nth(self.discover).cloned();
                        if let Some(plugin) = selected {
                            self.view = View::Details(plugin, 0, Back::Discover);
                        }
                    }
                }
                MARKETS => {
                    let rows = 1 + self.markets.len();
                    if down {
                        self.market_row = (self.market_row + 1).min(rows - 1);
                    } else if up {
                        self.market_row = self.market_row.saturating_sub(1);
                    } else if key.code == KeyCode::Enter {
                        match self.market_row {
                            0 => self.view = View::Add(String::new()),
                            row => self.view = View::Market(row - 1, 0),
                        }
                    }
                }
                ERRORS => {
                    let expand = key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('o');
                    self.errors_key(down, up, key.code == KeyCode::Enter, expand)
                }
                STATS => {
                    if down {
                        self.stats_scroll = self.stats_scroll.saturating_add(1).min(self.stats_max_scroll.get());
                    } else if up {
                        self.stats_scroll = self.stats_scroll.min(self.stats_max_scroll.get()).saturating_sub(1);
                    }
                }
                _ => {}
            },
        }
        Outcome::Stay
    }

    pub fn boxed(&self) -> bool {
        matches!(self.view, View::Add(_))
    }

    pub fn lines(&self, width: usize, fullscreen: bool, height: usize, theme: &Theme) -> Vec<Line<'static>> {
        match &self.view {
            View::Add(text) => return self.add_lines(text, width, theme),
            View::ConfirmAdd(confirm) => return confirm_lines(confirm, width, theme),
            View::ConfirmRemove { index, choice, .. } => return self.confirm_remove_lines(*index, *choice, width, theme),
            View::ErrorUninstall { label, choice, .. } => return self.error_uninstall_lines(label, *choice, width, theme),
            View::ErrorRemoveExtra { name, scopes, keep, choice } => return self.error_remove_extra_lines(name, scopes, *keep, *choice, width, theme),
            View::DataCleanup(index, size, choice) => return self.data_cleanup_lines(*index, *size, *choice, width, theme),
            View::ProjectUninstall(index, choice) => return self.project_uninstall_lines(*index, *choice, width, theme),
            View::Options(_, form) => return Self::options_lines(form, width, theme),
            _ => {}
        }
        let accent = Style::default().fg(theme.suggestion);
        let inner = width.saturating_sub(4).max(1);
        let mut out = vec![Line::from(Span::styled("\u{2500}".repeat(width), accent))];
        let mut tabs = vec![Span::raw("  "), Span::styled("Plugins", accent.add_modifier(Modifier::BOLD))];
        let navigable = matches!(self.view, View::Details(..)) || (matches!(self.view, View::List) && (!self.search.focused || self.search.query.is_empty()));
        let count = self.tab_count();
        let mut used = 9;
        for (index, label) in TABS.iter().take(count).enumerate() {
            let label = match index {
                ERRORS => match Self::error_count() {
                    0 => (*label).to_string(),
                    count => format!("{label} ({count})"),
                },
                _ => (*label).to_string(),
            };
            let cells = label.width() + 3;
            if index > 0 && used + cells > width.saturating_sub(2) {
                out.push(Line::from(tabs));
                tabs = vec![Span::raw("         ")];
                used = 9;
            }
            used += cells;
            tabs.push(Span::raw(" "));
            let keys = navigable.then(|| crate::tui::hit::tab_steps(KeyCode::Right, self.tab, index, count));
            match (index == self.tab, index) {
                (true, INSTALLED | BUILTIN) => {
                    let reversed = Style::default().add_modifier(Modifier::REVERSED).patch(crate::terminal_io::screen_reader::selected(&label));
                    let mut cells = vec![Span::styled(" ", reversed), Span::styled(label, reversed.add_modifier(Modifier::BOLD)), Span::styled(" ", reversed)];
                    if let Some(keys) = keys {
                        let mark = crate::tui::hit::mark(crate::tui::hit::Target::tab(keys, true));
                        for cell in &mut cells {
                            cell.style = cell.style.patch(mark);
                        }
                    }
                    tabs.extend(cells);
                }
                (current, _) => tabs.push(crate::tui::hit::tab(&label, current, matches!(index, ERRORS | STATS), theme.suggestion, theme, keys)),
            }
        }
        out.push(Line::from(tabs));
        out.push(Line::default());
        match &self.view {
            View::Details(plugin, choice, back) => self.details_lines(&mut out, plugin, *choice, *back, inner, theme),
            View::Failed(error) => wrapped(&mut out, "  ", error, inner, Style::default().fg(theme.error)),
            View::ProjectUninstall(..) | View::DataCleanup(..) | View::Options(..) => {}
            View::Installed(index, choice) => self.installed_detail_lines(&mut out, *index, *choice, inner, fullscreen, theme),
            View::BuiltIn(index, choice) => self.builtin_detail_lines(&mut out, *index, *choice, inner, theme),
            View::Page(entry, choice) => self.page_lines(&mut out, *entry, *choice, inner, theme),
            View::Market(index, choice) => self.market_lines(&mut out, *index, *choice, inner, theme),
            View::Browse(..) => self.catalog_lines(&mut out, inner, fullscreen, height, theme),
            View::Add(_) | View::ConfirmAdd(_) | View::ConfirmRemove { .. } | View::ErrorUninstall { .. } | View::ErrorRemoveExtra { .. } | View::List => match self.tab {
                0 => self.catalog_lines(&mut out, inner, fullscreen, height, theme),
                INSTALLED | BUILTIN => self.list_lines(&mut out, width, fullscreen, height, theme),
                MARKETS => self.markets_lines(&mut out, inner, theme),
                ERRORS => self.errors_lines(&mut out, inner, height, theme),
                STATS => self.stats_lines(&mut out, inner, width, fullscreen, height, theme),
                _ => {}
            },
        }
        out
    }
    fn stats_lines(&self, out: &mut Vec<Line<'static>>, inner: usize, width: usize, fullscreen: bool, height: usize, theme: &Theme) {
        let accent = Style::default().fg(theme.suggestion);
        let bold = Style::default().add_modifier(Modifier::BOLD);
        if self.skill_doctor_notice {
            let notice = "/skill-doctor moved — skill usage and context costs now live in this Stats tab.";
            for (index, row) in wrap(notice, inner).into_iter().enumerate() {
                out.push(Line::from(if index == 0 {
                    vec![Span::raw("  "), Span::styled("ℹ ", accent), Span::styled(row, accent)]
                } else {
                    vec![Span::raw("    "), Span::styled(row, accent)]
                }));
            }
            out.push(Line::default());
        }
        out.push(Line::from(vec![Span::raw("  "), Span::styled("Skills loaded this session", bold)]));
        out.push(Line::default());
        if self.stats.is_empty() {
            out.push(Line::from(Span::styled("    (no skills loaded)", theme.dim_style())));
        } else {
            let render_width = width.saturating_add(usize::from(fullscreen)).clamp(1, u16::MAX as usize) as u16;
            let indent = if render_width <= 5 { "" } else { "  " };
            let body_width = (render_width as usize).saturating_sub(indent.len()).max(1);
            let rows = stats_body(&self.stats, indent, body_width, theme);
            let mut heights: Vec<usize> = out.iter().map(|line| {
                let spans = line.spans.iter().map(|span| Span::styled(span.content.as_ref(), span.style)).collect::<Vec<_>>();
                ratatui::widgets::Paragraph::new(Line::from(spans))
                    .wrap(ratatui::widgets::Wrap { trim: false })
                    .line_count(render_width)
            }).collect();
            let mut header_height: usize = heights.iter().sum();
            while out.len() > 1 && header_height >= height {
                out.pop();
                header_height -= heights.pop().unwrap();
            }
            let available = height.saturating_sub(header_height).max(1);
            let max_scroll = rows.len().saturating_sub(available);
            self.stats_max_scroll.set(max_scroll);
            out.extend(rows.into_iter().skip(self.stats_scroll.min(max_scroll)).take(available));
        }
    }

    fn catalog_lines(&self, out: &mut Vec<Line<'static>>, inner: usize, fullscreen: bool, height: usize, theme: &Theme) {
        use crate::terminal_io::screen_reader::spoken;
        use lists::Kind;

        let accent = Style::default().fg(theme.suggestion);
        let dim = theme.dim_style();
        let installed: HashSet<_> = self.installed.iter().map(|plugin| plugin.id.as_str()).collect();
        let browse = if let View::Browse(index, _) = self.view { Some(index) } else { None };
        let mut available = Vec::new();
        let mut sources = Vec::new();
        let mut total = 0;
        let needle = self.search.query.to_lowercase();
        for (index, market) in self.markets.iter().enumerate() {
            if browse.is_some_and(|at| at != index) {
                continue;
            }
            let mut count = 0;
            for plugin in &market.plugins {
                if browse.is_none() && !installed.is_empty() && installed.contains(plugin.id().as_str()) {
                    continue;
                }
                count += 1;
                if (browse.is_some() || self.discover_market.is_none_or(|at| at == index)) && plugin_matches(plugin, &needle) {
                    available.push(plugin);
                }
            }
            if count > 0 {
                total += count;
                sources.push((index, count));
            }
        }
        if let Some(index) = browse {
            out.push(Line::from(vec![Span::raw("  "), Span::styled(self.markets[index].name.clone(), Style::default().add_modifier(Modifier::BOLD))]));
        }
        if total > 0 || browse.is_some() {
            out.push(lists::search_line(&self.search.query, self.search.cursor, self.search.focused, "Search plugins\u{2026}", theme));
            out.push(Line::default());
        }
        if browse.is_none() {
            let suffix = if total > 0 { " Showing available plugins." } else { "" };
            for market in &self.markets {
                if let Some(reason) = &market.failure {
                    warning(out, &format!("Couldn't load marketplace '{}': {reason}.{suffix}", market.name), inner, theme);
                    out.push(Line::default());
                }
            }
            if sources.len() > 1 {
                let mut labels = vec![format!("All {total}")];
                for (index, count) in sources {
                    labels.push(format!("{} {count}", markets::shown(&self.markets[index].name)));
                }
                let hint = kb::hint("plugin:cycleMarketplace", "Plugin", "ctrl+s", "filter by marketplace");
                let text = format!("{}  ({hint})", labels.join(" \u{b7} "));
                let selected = self.discover_market.map_or("All", |index| markets::shown(&self.markets[index].name));
                for row in wrap(&text, inner.saturating_sub(1).max(1)) {
                    let mut spans = vec![Span::raw("   ")];
                    if let Some((before, after)) = row.split_once(selected) {
                        spans.extend([Span::styled(before.to_owned(), dim), Span::styled(selected.to_owned(), accent.add_modifier(Modifier::BOLD)), Span::styled(after.to_owned(), dim)]);
                    } else {
                        spans.push(Span::styled(row, dim));
                    }
                    out.push(Line::from(spans));
                }
                out.push(Line::default());
            }
            if total == 0 {
                if self.directory().is_some_and(|dir| dir.failure.is_some()) {
                    wrapped(out, "  ", "No plugins to show until the Anthropic Directory loads.", inner, dim);
                } else if self.directory_load.is_none() {
                    wrapped(out, "  ", "All available plugins are already installed.", inner, dim);
                    wrapped(out, "  ", "Check for new plugins later or add more marketplaces.", inner, dim);
                }
                out.push(Line::default());
            }
        }
        if available.is_empty() && !self.search.query.is_empty() {
            let text = format!("No plugins match \"{}\"", self.search.query);
            out.push(Line::from(vec![Span::raw("  "), Span::styled(text, dim)]));
            out.push(Line::default());
        }
        let count = available.len();
        let focus = match self.view { View::Browse(_, row) => row, _ => self.discover }.min(count.saturating_sub(1));
        let name_width = lists::name_width(available.iter().map(|plugin| plugin.title().width()), inner);
        let visible = lists::visible_rows(height, out.len(), fullscreen);
        let mut lines = 0;
        let starts: Vec<_> = available.iter().map(|plugin| {
            let start = lines;
            lines += 1 + usize::from(!plugin.description.is_empty());
            start
        }).collect();
        let markers = usize::from(lines > visible);
        let layout = Lines::new(lines, visible - 2 * markers, markers, Default::default(), starts.iter().copied().collect());
        let frame = self.list_scroll.frame(layout, starts, focus, None, false);
        if frame.above > 0 {
            out.push(lists::more_line(true, frame.above, &self.list_scroll, theme));
        }
        for (index, plugin) in available.into_iter().enumerate().take(count - frame.below).skip(frame.above) {
            let focused = index == focus;
            let id = (!self.marked.is_empty() || (browse.is_some() && !installed.is_empty())).then(|| plugin.id());
            let checked = id.as_ref().is_some_and(|id| self.marked.contains(id));
            let checkbox = if id.as_ref().is_some_and(|id| installed.contains(id.as_str())) {
                Span::styled("[✔]", Style::default().fg(theme.success).patch(spoken("installed:")))
            } else if checked {
                Span::styled("[✔]", Style::default().fg(theme.success).patch(spoken("checked:")))
            } else {
                Span::styled("[ ]", spoken("not checked:"))
            };
            let name = truncate(plugin.title(), name_width);
            let gap = name_width.saturating_sub(name.width()) + 3;
            let mut spans = vec![
                Span::raw("  "),
                if focused { Span::styled("\u{276f}", accent) } else { Span::raw(" ") },
                Span::raw(" "),
                checkbox,
                Span::raw(" "),
                Span::styled(name, if focused { accent } else { Style::default() }),
            ];
            if browse.is_none() {
                let market = markets::shown(&plugin.market);
                let label = if checked && plugin.display_name.is_some() {
                    format!("{} \u{b7} {market}", id.unwrap())
                } else {
                    market.to_owned()
                };
                spans.extend([Span::raw(" ".repeat(gap)), Span::styled(label, dim)]);
            }
            out.push(lists::clip(spans, inner + 2));
            if !plugin.description.is_empty() {
                out.push(Line::from(vec![Span::raw("        "), Span::styled(truncate(&plugin.description, inner.saturating_sub(6)), dim)]));
            }
        }
        out.extend(std::iter::repeat_n(Line::default(), frame.spare));
        if frame.below > 0 {
            out.push(lists::more_line(false, frame.below, &self.list_scroll, theme));
        }
        if count > 0 {
            out.push(Line::default());
        }

        let mut hints = Vec::new();
        if self.search.focused {
            hints.push((Kind::Move, lists::navigate(false, count > 0)));
            if self.search.query.is_empty() {
                hints.push((Kind::Switch, "\u{2190}/\u{2192} to switch".into()));
                hints.push((Kind::Escape, market_back()));
            } else {
                hints.push((Kind::Escape, kb::hint("confirm:no", "Confirmation", "Esc", "clear")));
            }
        } else {
            hints.push((Kind::Move, lists::navigate(count > 0, count > 1)));
            hints.push((Kind::Switch, "\u{2190}/\u{2192} to switch".into()));
            if count > 0 {
                hints.push((Kind::Toggle, kb::hint("plugin:toggle", "Plugin", "Space", "toggle")));
            }
            if !self.marked.is_empty() {
                hints.push((Kind::Letter, kb::hint("plugin:install", "Plugin", "i", &format!("install {}", self.marked.len()))));
            }
            if total > 0 {
                hints.push((Kind::Letter, "/ to search".into()));
            }
            if count > 0 {
                hints.push((Kind::Enter, pick("select")));
            }
            hints.push((Kind::Escape, if browse.is_some() { market_back() } else { close_hint() }));
        }
        wrapped(out, "  ", &self.hint_line(hints, inner), inner, dim);
    }

    #[allow(clippy::too_many_arguments)]
    fn details_lines(&self, out: &mut Vec<Line<'static>>, plugin: &ListedPlugin, choice: usize, back: Back, inner: usize, theme: &Theme) {
        let accent = Style::default().fg(theme.suggestion);
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let dim = theme.dim_style();
        if let Some(note) = self.details_note {
            wrapped(out, "  ", note, inner, dim);
            out.push(Line::default());
        }
        wrapped(out, "  ", plugin.title(), inner, bold);
        out.push(Line::default());
        let discover = matches!(back, Back::Discover);
        let market = if discover { markets::shown(&plugin.market) } else { &plugin.market };
        wrapped(out, "  ", &format!("Marketplace:  {market}"), inner, dim);
        if let Some(version) = &plugin.version {
            wrapped(out, "  ", &format!("Version:      {version}"), inner, dim);
        }
        if let Some(author) = &plugin.author {
            wrapped(out, "  ", &format!("Author:       {author}"), inner, dim);
        }
        if discover && plugin.market == DIRECTORY {
            if let Some(repo) = &plugin.repository {
                let url = repo.url.strip_prefix("https://").unwrap_or(&repo.url);
                let folder = repo.folder.as_ref().map(|path| format!(" ({path})")).unwrap_or_default();
                wrapped(out, "  ", &format!("Repository: {url}{folder}"), inner, dim);
                if let Some(commit) = &repo.commit {
                    wrapped(out, "  ", &format!("Installs exactly commit {:.7}, the commit the {market} lists", commit), inner, dim);
                }
            }
        }
        if !plugin.description.is_empty() {
            out.push(Line::default());
            wrapped(out, "  ", &plugin.description, inner, Style::default());
        }
        out.push(Line::default());
        out.push(Line::from(vec![Span::raw("  "), Span::styled("Will install:", bold)]));
        let summary = if plugin.remote { "Component summary not available for remote plugin" } else { "Components will be discovered at installation" };
        wrapped(out, "  ", summary, inner, dim);
        out.push(Line::default());
        trust_warning(out, inner, theme, trust_message().as_deref());
        out.push(Line::default());
        if plugin.display_name.is_some() {
            wrapped(out, "  ", &format!("Installs {}", plugin.id()), inner, dim);
        }
        for (index, (label, _)) in detail_actions(plugin).enumerate() {
            let style = if index == choice { accent } else { Style::default() };
            for (line, text) in wrap(label, inner.saturating_sub(4)).into_iter().enumerate() {
                let prefix = if line > 0 { "      " } else if index == choice { "  ❯ " } else { "    " };
                out.push(Line::from(vec![Span::styled(prefix, style), Span::styled(text, style)]));
            }
        }
        if let Some(message) = &self.error {
            out.push(Line::default());
            wrapped(out, "  ", message, inner, Style::default().fg(theme.error));
        }
        out.push(Line::default());
        use lists::Kind;
        let keys = self.hint_line(vec![
            (Kind::Move, lists::navigate(true, true)),
            (Kind::Switch, "←/→ to switch".into()),
            (Kind::Enter, pick("select")),
            (Kind::Escape, market_back()),
        ], inner);
        wrapped(out, "  ", &keys, inner, dim);
    }

    fn plugin_issue_lines(out: &mut Vec<Line<'static>>, rows: &[&tabs::ErrorRow], advisory: bool, inner: usize, theme: &Theme) {
        if rows.is_empty() {
            return;
        }
        let noun = match (advisory, rows.len()) {
            (false, 1) => "error",
            (false, _) => "errors",
            (true, 1) => "note",
            (true, _) => "notes",
        };
        let (glyph, style) = if advisory { ("\u{26a0}", Style::default().fg(theme.warning)) } else { ("\u{2718}", Style::default().fg(theme.error)) };
        out.push(Line::from(vec![Span::raw("  "), Span::styled(format!("{} {noun}:", rows.len()), Style::default().add_modifier(Modifier::BOLD))]));
        for row in rows {
            for (line, text) in wrap(&row.message, inner.saturating_sub(2).max(1)).into_iter().enumerate() {
                let lead = if line == 0 { Span::styled(format!("  {glyph} "), style) } else { Span::raw("    ") };
                out.push(Line::from(vec![lead, Span::raw(text)]));
            }
            if let Some(guidance) = &row.guidance {
                wrapped(out, "    ", guidance, inner.saturating_sub(2), theme.dim_style());
            }
        }
        out.push(Line::default());
    }

    fn installed_detail_lines(&self, out: &mut Vec<Line<'static>>, index: usize, choice: usize, inner: usize, fullscreen: bool, theme: &Theme) {
        let accent = Style::default().fg(theme.suggestion);
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let dim = theme.dim_style();
        let Some(plugin) = self.installed.get(index) else { return };
        let rows = self.error_rows();
        let label = plugin.id.replacen('@', " @ ", 1);
        let own: Vec<&tabs::ErrorRow> = rows.iter().filter(|row| row.label == label).collect();
        let errors: Vec<&tabs::ErrorRow> = own.iter().copied().filter(|row| !row.advisory).collect();
        let notes: Vec<&tabs::ErrorRow> = own.iter().copied().filter(|row| row.advisory).collect();
        if fullscreen {
            Self::plugin_issue_lines(out, &errors, false, inner, theme);
        }
        out.push(Line::from(vec![Span::raw("  "), Span::styled(format!("{} @ {}", plugin.name, plugin.market), bold)]));
        out.push(Line::from(vec![Span::raw("  "), Span::styled(format!("Scope: {}", plugin.scope), dim)]));
        if !plugin.version.is_empty() {
            out.push(Line::from(vec![Span::raw("  "), Span::styled(format!("Version: {}", plugin.version), dim)]));
        }
        if !plugin.description.is_empty() {
            wrapped(out, "  ", &plugin.description, inner, Style::default());
        }
        if plugin.listing_held {
            wrapped(out, "  ", crate::plugin_market::LISTING_HELD, inner, dim);
        }
        out.push(Line::default());
        if let Some(author) = &plugin.author {
            out.push(Line::from(vec![Span::raw("  "), Span::styled(format!("Author: {author}"), dim)]));
        }
        if !plugin.used_by.is_empty() {
            out.push(Line::from(vec![Span::raw("  "), Span::styled(format!("Used by: {}", plugin.used_by.join(", ")), dim)]));
        }
        let status = if plugin.enabled { "Enabled" } else { "Disabled" };
        out.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(format!("Status: {status} \u{b7} Last used: {}", days_ago(&plugin.installed_at)), dim),
        ]));
        out.push(Line::default());
        if !plugin.components.is_empty() {
            out.push(Line::from(vec![Span::raw("  "), Span::styled("Installed components:", bold)]));
            for (label, names) in &plugin.components {
                out.push(Line::from(vec![
                    Span::raw("  "),
                    Span::styled("\u{25cf}", dim),
                    Span::raw(format!(" {label}: {}", names.join(", "))),
                ]));
            }
            out.push(Line::default());
        }
        if !fullscreen {
            Self::plugin_issue_lines(out, &errors, false, inner, theme);
        }
        Self::plugin_issue_lines(out, &notes, true, inner, theme);
        out.push(Line::default());
        let first = if plugin.enabled { "Disable plugin" } else { "Enable plugin" };
        let favorite = if self.favorites.contains(&plugin.id) { "Remove from favorites" } else { "Add to favorites" };
        let configure = self.offers_options(index).then_some("Configure options");
        let bundle = self.bundle_offer(index).map(|_| "Configure");
        let labels = [first, favorite].into_iter().chain(INSTALLED_ACTIONS[2..3].iter().copied()).chain(bundle).chain(INSTALLED_ACTIONS[3..5].iter().copied()).chain(configure).chain(INSTALLED_ACTIONS[5..].iter().copied());
        menu(out, labels, choice, accent);
        if let Some(message) = &self.error {
            out.push(Line::default());
            wrapped(out, "  ", message, inner, Style::default().fg(theme.error));
        }
        out.push(Line::default());
        footer(out, &kb::byline(&[navigate(), pick("select"), go_back()]), inner, theme);
    }

    fn bundle_offer(&self, index: usize) -> Option<Option<String>> {
        let plugin = self.installed.get(index)?;
        let manifest = std::fs::read_to_string(plugin.root.join(".claude-plugin").join("plugin.json")).ok().and_then(|text| serde_json::from_str(&text).ok());
        match manifest.as_ref().and_then(crate::mcpb::first_bundle) {
            Some(spec) => Some(Some(spec)),
            None => crate::mcpb::marketplace_names_bundle(&plugin.root, &plugin.id, &plugin.name).then_some(None),
        }
    }

    fn open_bundle_form(&mut self, index: usize, spec: String) {
        let Some(plugin) = self.installed.get(index) else { return };
        let (root, id) = (plugin.root.clone(), plugin.id.clone());
        match crate::mcpb::configure_form(&root, &id, &spec) {
            Ok((manifest, schema, existing)) => {
                let server = manifest.get("display_name").and_then(serde_json::Value::as_str).filter(|name| !name.is_empty())
                    .or_else(|| manifest.get("name").and_then(serde_json::Value::as_str))
                    .unwrap_or_default()
                    .to_string();
                let subtitle = format!("Plugin: {}", crate::plugin_market::panel_display_name(plugin));
                self.error = None;
                let save = Box::new(move |values: &serde_json::Map<String, serde_json::Value>| crate::mcpb::save_options(&root, &id, &spec, values));
                self.open_form(index, format!("Configure {server}"), subtitle, schema, existing, save);
            }
            Err(message) => self.error = Some(message),
        }
    }

    fn project_uninstall_lines(&self, index: usize, choice: usize, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let inner = width.saturating_sub(4).max(1);
        let Some(plugin) = self.installed.get(index) else { return Vec::new() };
        let mut out = head(width, &format!("Uninstall {}?", plugin.name), theme.warning);
        out.push(Line::default());
        let why = if crate::plugin_market::enabled_by_policy(&plugin.id) {
            MANAGED
        } else {
            "Disabling it in .claude/settings.local.json affects only you."
        };
        let text = format!("{} is enabled in .claude/settings.json (shared with your team). {why}", plugin.name);
        wrapped(&mut out, "  ", &text, inner, Style::default());
        if let Some(message) = &self.error {
            out.push(Line::default());
            wrapped(&mut out, "  ", message, inner, Style::default().fg(theme.error));
        }
        out.push(Line::default());
        let choices = project_uninstall_choices(&plugin.id);
        menu(&mut out, choices.iter().map(|(label, _)| *label), choice, Style::default().fg(theme.suggestion));
        out.push(Line::default());
        let guide = kb::confirm_guide();
        out.push(Line::from(Span::styled(format!("  {guide}"), theme.dim_style().add_modifier(Modifier::ITALIC))));
        out
    }

    fn data_cleanup_lines(&self, index: usize, size: u64, choice: usize, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let inner = width.saturating_sub(4).max(1);
        let Some(plugin) = self.installed.get(index) else { return Vec::new() };
        let mut out = head(width, &format!("Uninstall {}?", plugin.name), theme.warning);
        out.push(Line::default());
        let size = crate::tools::persist::format_size(size as usize);
        wrapped(&mut out, "  ", &format!("{} has {size} of saved data.", plugin.name), inner, Style::default());
        wrapped(&mut out, "  ", &crate::plugin_market::plugin_data_path(&plugin.id), inner, theme.dim_style());
        if let Some(message) = &self.error {
            out.push(Line::default());
            wrapped(&mut out, "  ", message, inner, Style::default().fg(theme.error));
        }
        out.push(Line::default());
        menu(&mut out, DATA_CHOICES.into_iter(), choice, Style::default().fg(theme.suggestion));
        out.push(Line::default());
        let guide = kb::confirm_guide();
        out.push(Line::from(Span::styled(format!("  {guide}"), theme.dim_style().add_modifier(Modifier::ITALIC))));
        out
    }

    fn markets_lines(&self, out: &mut Vec<Line<'static>>, inner: usize, theme: &Theme) {
        let accent = Style::default().fg(theme.suggestion);
        let dim = theme.dim_style();
        for market in &self.markets {
            market_failure(out, market, inner, theme);
        }

        let focus = self.market_focus();
        out.push(Line::from(if focus == 0 {
            Span::styled("  \u{276f} + Add marketplace", accent)
        } else {
            Span::raw("    + Add marketplace")
        }));
        let off = |market: &KnownMarket| market.name == DIRECTORY && self.directory_state == DirectoryState::Off;
        let names = self.markets.iter().filter(|market| !off(market)).map(|market| markets::shown(&market.name));
        let column = lists::name_width(names.map(StringWidth::width), inner + 4);
        let mut entry = |focused: bool, market: &KnownMarket, summary: String| {
            let origin = &market.origin;
            let name = truncate(markets::shown(&market.name), if off(market) { inner } else { column });
            let pad = if summary.is_empty() { 0 } else { column.saturating_sub(name.width()) + 3 };
            let glyph = if off(market) {
                Span::styled("\u{25ef} ", dim)
            } else if market.failure.is_some() {
                Span::styled("\u{26a0} ", Style::default().fg(theme.warning))
            } else {
                Span::styled("\u{2714} ", Style::default().fg(theme.success))
            };
            out.push(lists::clip(vec![
                if focused { Span::styled("  \u{276f} ", accent) } else { Span::raw("    ") },
                glyph,
                Span::styled(name, if focused { accent } else { Style::default() }),
                Span::raw(" ".repeat(pad)),
                Span::styled(summary, if focused { Style::default() } else { dim }),
            ], inner + 2));
            out.push(Line::from(vec![Span::raw("      "), Span::styled(truncate(origin, inner.saturating_sub(4)), dim)]));
        };
        let mut seen = std::collections::HashSet::new();
        let mut installed = HashMap::<&str, usize>::new();
        for plugin in &self.installed {
            if seen.insert(plugin.id.as_str()) {
                *installed.entry(&plugin.market).or_default() += 1;
            }
        }
        let now = chrono::Utc::now().timestamp_millis();
        for (index, market) in self.markets.iter().enumerate() {
            if off(market) {
                entry(focus == index + 1, market, String::new());
                continue;
            }
            let failed = market.failure.is_some();
            let mut summary = String::new();
            for mark in self.marks.meta(&market.name) {
                summary.push_str(mark);
                summary.push_str(" \u{b7} ");
            }
            if failed {
                summary.push_str("not loaded");
            } else {
                summary.push_str(&format!("{} available", market.plugins.len()));
            }
            if let Some(count) = installed.get(market.name.as_str()) {
                summary.push_str(&format!(" \u{b7} {count} installed"));
            }
            if !failed {
                if let Ok(date) = chrono::DateTime::parse_from_rfc3339(&market.updated) {
                    summary.push_str(" \u{b7} updated ");
                    summary.push_str(&crate::tui::history_search::time_ago(date.timestamp_millis(), now));
                }
            }
            entry(focus == index + 1, market, summary);
        }
        out.push(Line::default());
        self.markets_footer(out, inner, theme);
    }

    fn market_lines(&self, out: &mut Vec<Line<'static>>, index: usize, choice: usize, inner: usize, theme: &Theme) {
        let accent = Style::default().fg(theme.suggestion);
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let dim = theme.dim_style();
        let Some(market) = self.markets.get(index) else { return };
        let count = market.plugins.len();
        let directory = market.name == DIRECTORY;
        let off = directory && self.directory_state == DirectoryState::Off;
        out.push(Line::from(vec![Span::raw("  "), Span::styled(markets::shown(&market.name).to_owned(), bold)]));
        out.push(Line::default());
        let source = if off { "Source:  " } else { "Source:     " };
        out.push(Line::from(vec![Span::raw("  "), Span::styled(source, dim), Span::raw(market.origin.clone())]));
        if off {
            out.push(Line::default());
            wrapped(out, "  ", "Plugins listed by the Anthropic Directory, installed at their listed commit. Turn it on to see them in Discover.", inner, dim);
            out.push(Line::default());
            menu(out, ["Turn on"].into_iter(), choice, accent);
        } else {
            out.push(Line::from(vec![Span::raw("  "), Span::styled("Available:  ", dim), Span::raw(format!("{count} {}", plural(count, "plugin")))]));
            out.push(Line::default());
            market_failure(out, market, inner, theme);
            if let Some(note) = &self.market_note {
                wrapped(out, "  ", note, inner, Style::default().fg(theme.success));
            }
            let browse = format!("Browse plugins ({count})");
            let update = format!("Update marketplace (last updated {})", crate::plugin_market::short_date(&market.updated));
            let remove = if directory { "Turn off (plugins installed from it stay installed)" } else { "Remove marketplace" };
            menu(out, [browse.as_str(), update.as_str(), remove].into_iter(), choice, accent);
        }
        if let Some(message) = &self.error {
            out.push(Line::default());
            wrapped(out, "  ", message, inner, Style::default().fg(theme.error));
        }
        out.push(Line::default());
        let hints = vec![
            (lists::Kind::Move, lists::navigate(!off, !off)),
            (lists::Kind::Enter, pick("select")),
            (lists::Kind::Escape, market_back()),
        ];
        wrapped(out, "  ", &self.hint_line(hints, inner), inner, dim);
    }

    fn add_lines(&self, text: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let border = Style::default().fg(theme.suggestion);
        let dim = theme.dim_style();
        let body = width.saturating_sub(4).max(1);
        let rule = "\u{2500}".repeat(width.saturating_sub(2));
        let mut out = vec![Line::from(Span::styled(format!("\u{256d}{rule}\u{256e}"), border))];
        let row = |out: &mut Vec<Line<'static>>, content: String, style: Style| {
            let used = bun_width::width(content.as_str());
            out.push(Line::from(vec![
                Span::styled("\u{2502} ", border),
                Span::styled(content, style),
                Span::raw(" ".repeat(body.saturating_sub(used))),
                Span::styled(" \u{2502}", border),
            ]));
        };
        row(&mut out, "Add Marketplace".into(), Style::default().fg(theme.suggestion).add_modifier(Modifier::BOLD));
        row(&mut out, String::new(), Style::default());
        row(&mut out, "Enter marketplace source:".into(), Style::default());
        row(&mut out, "Examples:".into(), dim);
        for example in ADD_EXAMPLES {
            row(&mut out, format!(" \u{b7} {example}"), dim);
        }
        row(&mut out, String::new(), Style::default());
        row(&mut out, text.to_string(), Style::default());
        if let Some(message) = &self.error {
            for line in wrap(message, body) {
                row(&mut out, line, Style::default().fg(theme.error));
            }
        }
        out.push(Line::from(Span::styled(format!("\u{2570}{rule}\u{256f}"), border)));
        let guide = kb::byline(&[kb::key_hint("enter", "add"), kb::hint("confirm:no", "Settings", "Esc", "cancel")]);
        out.push(Line::from(Span::styled(format!("   {guide}"), dim.add_modifier(Modifier::ITALIC))));
        out
    }

    fn hint_line(&self, hints: Vec<(lists::Kind, String)>, width: usize) -> String {
        if let Some(key) = self.close_presses.pending() {
            let (action, fallback) = if key == "Ctrl-C" { ("app:interrupt", "ctrl+c") } else { ("app:exit", "ctrl+d") };
            return format!("{} again to close", kb::shortcut(action, "Global", fallback));
        }
        lists::hint_line(hints, width)
    }
}

fn plugin_matches(plugin: &ListedPlugin, needle: &str) -> bool {
    needle.is_empty() || [plugin.title(), &plugin.name, &plugin.description, markets::shown(&plugin.market)]
        .iter().any(|field| field.to_lowercase().contains(needle))
}

enum SearchKey {
    Edited,
    Kept,
    Passed,
}

#[derive(Default)]
struct Search {
    query: String,
    cursor: usize,
    focused: bool,
}

impl Search {
    fn key(&mut self, key: KeyEvent, row: usize, total: usize) -> SearchKey {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if !self.focused {
            if ctrl || alt {
                return SearchKey::Passed;
            }
            return match key.code {
                KeyCode::Char('/') => {
                    self.focused = true;
                    self.set(String::new());
                    SearchKey::Edited
                }
                KeyCode::Char(ch) if ch != ' ' => {
                    self.focused = true;
                    self.set(ch.to_string());
                    SearchKey::Edited
                }
                KeyCode::Up if row == 0 && total > 0 => {
                    self.focused = true;
                    SearchKey::Kept
                }
                _ => SearchKey::Passed,
            };
        }
        let chars: Vec<char> = self.query.chars().collect();
        let at = self.cursor.min(chars.len());
        if chars.is_empty() && matches!(key.code, KeyCode::Tab | KeyCode::BackTab | KeyCode::Left | KeyCode::Right) {
            return SearchKey::Passed;
        }
        let word_start = || {
            let mut start = at;
            while start > 0 && chars[start - 1].is_whitespace() {
                start -= 1;
            }
            while start > 0 && !chars[start - 1].is_whitespace() {
                start -= 1;
            }
            start
        };
        let edited = |search: &mut Search, start: usize, end: usize, insert: &str| {
            let mut text: String = chars[..start].iter().collect();
            text.push_str(insert);
            search.cursor = start + insert.chars().count();
            text.extend(&chars[end..]);
            search.query = text;
            SearchKey::Edited
        };
        match key.code {
            KeyCode::Enter | KeyCode::Up | KeyCode::Down => self.focused = false,
            KeyCode::Esc if chars.is_empty() => self.focused = false,
            KeyCode::Esc => {
                self.set(String::new());
                return SearchKey::Edited;
            }
            KeyCode::Backspace | KeyCode::Char('h') if chars.is_empty() && (key.code == KeyCode::Backspace || ctrl) => {
                self.focused = false
            }
            KeyCode::Backspace if ctrl || alt => return edited(self, word_start(), at, ""),
            KeyCode::Backspace => return edited(self, at.saturating_sub(1), at, ""),
            KeyCode::Delete if at < chars.len() => return edited(self, at, at + 1, ""),
            KeyCode::Left => self.cursor = at.saturating_sub(1),
            KeyCode::Right => self.cursor = (at + 1).min(chars.len()),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = chars.len(),
            KeyCode::Char(ch) if ctrl => match ch {
                'a' => self.cursor = 0,
                'e' => self.cursor = chars.len(),
                'b' => self.cursor = at.saturating_sub(1),
                'f' => self.cursor = (at + 1).min(chars.len()),
                'd' if chars.is_empty() => self.focused = false,
                'd' if at < chars.len() => return edited(self, at, at + 1, ""),
                'h' => return edited(self, at.saturating_sub(1), at, ""),
                'k' => return edited(self, at, chars.len(), ""),
                'u' => return edited(self, 0, at, ""),
                'w' => return edited(self, word_start(), at, ""),
                _ => {}
            },
            KeyCode::Char(ch) if !alt => return edited(self, at, at, &ch.to_string()),
            _ => {}
        }
        SearchKey::Kept
    }

    fn set(&mut self, query: String) {
        self.cursor = query.chars().count();
        self.query = query;
    }

}

fn added_line(added: &crate::plugin_market::PanelAdded) -> String {
    std::iter::once(format!("Added marketplace: {}{}", added.name, added.passes)).chain(added.notes.iter().cloned()).collect::<Vec<_>>().join("\n")
}

fn confirm_lines(confirm: &ConfirmAdd, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let dim = theme.dim_style();
    let guide = dim.add_modifier(Modifier::ITALIC);
    let bold = Style::default().add_modifier(Modifier::BOLD);
    let inner = width.saturating_sub(4).max(1);
    let mut out = head(width, "Add marketplace?", theme.suggestion);
    out.push(Line::default());
    if let Some(source) = &confirm.source {
        out.push(Line::from(match &confirm.plugin {
            Some(plugin) => vec![Span::raw("  To install "), Span::styled(plugin.clone(), bold), Span::raw(", add the marketplace that lists it:")],
            None => vec![Span::raw("  Add this marketplace:")],
        }));
        out.push(Line::from(format!("    {}", source.shown)));
        if let Some(pinned) = &source.pinned {
            out.push(Line::from(format!("    Pinned to {pinned}; it won't receive updates past it.")));
        }
        out.push(Line::default());
        let note = if confirm.plugin.is_some() {
            "Plugins from this marketplace can run code on your computer, with access to your files and shell. Only add marketplaces you trust. You'll review the plugin and choose where to install it next."
        } else {
            "Plugins from this marketplace can run code on your computer, with access to your files and shell. Only add marketplaces you trust. You'll review its plugins before installing any."
        };
        wrapped(&mut out, "  ", note, inner, dim);
    }
    if let Some(error) = &confirm.error {
        if confirm.source.is_some() {
            out.push(Line::default());
        }
        wrapped(&mut out, "  ", error, inner, Style::default().fg(theme.error));
    }
    out.push(Line::default());
    let mut hint = vec![Span::raw("  "), Span::styled("Press ", guide)];
    if confirm.source.is_some() {
        hint.extend([Span::styled("y", guide.add_modifier(Modifier::BOLD)), Span::styled(" to add or ", guide)]);
    }
    hint.extend([Span::styled("n", guide.add_modifier(Modifier::BOLD)), Span::styled(" to cancel", guide)]);
    out.push(Line::from(hint));
    out
}

impl Plugin {
    fn is_installed(&self, plugin: &ListedPlugin) -> bool {
        let id = plugin.id();
        self.installed.iter().any(|installed| installed.id == id)
    }

    fn mark_key(&mut self, key: KeyEvent, focused: Option<&ListedPlugin>, market: Option<usize>) -> Option<Outcome> {
        if !key.modifiers.difference(KeyModifiers::SHIFT).is_empty() {
            return None;
        }
        match key.code {
            KeyCode::Char(' ') => {
                if let Some(plugin) = focused.filter(|plugin| !self.is_installed(plugin)) {
                    let id = plugin.id();
                    if !self.marked.remove(&id) {
                        self.marked.insert(id);
                    }
                }
                Some(Outcome::Stay)
            }
            KeyCode::Char('i') if !self.marked.is_empty() => {
                let selected = |plugin: &&ListedPlugin| self.marked.contains(&plugin.id());
                let chosen = match market {
                    Some(index) => self.markets.get(index)?.plugins.iter().filter(selected).cloned().collect(),
                    None => self.discover_available().filter(selected).cloned().collect(),
                };
                Some(self.install_marked(chosen))
            }
            _ => None,
        }
    }

    fn install_marked(&mut self, chosen: Vec<ListedPlugin>) -> Outcome {
        let mut installed = Vec::new();
        let mut failed = Vec::new();
        let (mut off_by_default, mut off_in_settings) = (Vec::new(), Vec::new());
        for plugin in &chosen {
            let id = plugin.id();
            if crate::plugin_market::panel_command_sourced(&id) {
                failed.push(NotInstalled { name: plugin.name.clone(), reason: BY_COMMAND.to_string(), ours: true });
                continue;
            }
            match crate::plugin_market::panel_install(&id, "user") {
                Ok(_) => {
                    match installed_off(&id) {
                        Some(true) => off_by_default.push(listed_name(&plugin.name)),
                        Some(false) => off_in_settings.push(listed_name(&plugin.name)),
                        None => {}
                    }
                    installed.push(id);
                }
                Err(reason) => failed.push(NotInstalled { name: plugin.name.clone(), reason, ours: false }),
            }
        }
        let grants: Vec<String> = installed.iter().filter_map(|id| crate::plugin_market::grants::notice(id)).collect();
        let activation = if installed.is_empty() { Activation::ReloadRequired } else { activate_after_install(&installed) };
        self.marked.clear();
        let line = bulk_install_line(installed.len(), &failed, activation, &off_by_default, &off_in_settings);
        self.close(Some(std::iter::once(line).chain(grants).collect::<Vec<_>>().join("\n")))
    }
}

fn close_hint() -> String {
    kb::hint("confirm:no", "Confirmation", "Esc", "close")
}

fn go_back() -> String {
    kb::hint("confirm:no", "Settings", "Esc", "go back")
}

fn market_back() -> String {
    kb::hint("confirm:no", "Confirmation", "Esc", "go back")
}

fn pick(description: &str) -> String {
    kb::hint("select:accept", "Select", "Enter", description)
}

fn navigate() -> String {
    kb::hint("select:previous", "Select", "\u{2191}", "navigate")
}

fn market_failure(out: &mut Vec<Line<'static>>, market: &KnownMarket, inner: usize, theme: &Theme) {
    let Some(reason) = &market.failure else { return };
    let error = Style::default().fg(theme.error);
    let text = format!("Couldn't load marketplace '{}': {reason}", market.name);
    for (index, row) in wrap(&text, inner.saturating_sub(2).max(1)).into_iter().enumerate() {
        let lead = if index == 0 { "  \u{2718} " } else { "    " };
        out.push(Line::from(vec![Span::styled(lead, error), Span::styled(row, error)]));
    }
    out.push(Line::default());
}

fn menu<'a>(out: &mut Vec<Line<'static>>, labels: impl Iterator<Item = &'a str>, choice: usize, accent: Style) {
    for (index, label) in labels.enumerate() {
        out.push(Line::from(if index == choice {
            vec![Span::raw("  "), Span::styled(format!("\u{276f} {label}"), accent)]
        } else {
            vec![Span::raw(format!("    {label}"))]
        }));
    }
}

fn warning(out: &mut Vec<Line<'static>>, text: &str, inner: usize, theme: &Theme) {
    let style = Style::default().fg(theme.warning);
    for (index, row) in wrap(text, inner.saturating_sub(2).max(1)).into_iter().enumerate() {
        out.push(Line::from(if index == 0 {
            vec![Span::raw("  "), Span::styled("\u{26a0}", style), Span::raw(" "), Span::styled(row, style)]
        } else {
            vec![Span::raw("    "), Span::styled(row, style)]
        }));
    }
}

/// A warning that may span lines: the glyph leads its first line, and later
/// lines sit under the text.
fn warning_block(out: &mut Vec<Line<'static>>, text: &str, inner: usize, theme: &Theme) {
    for (index, line) in text.lines().enumerate() {
        if index == 0 {
            warning(out, line, inner, theme);
        } else {
            wrapped(out, "    ", line, inner, Style::default().fg(theme.warning));
        }
    }
}

fn with_warnings(result: Option<String>, warnings: Vec<String>) -> Option<String> {
    if warnings.is_empty() {
        return result;
    }
    let lines = result.into_iter().chain(warnings.into_iter().map(|text| format!("\u{26a0} {text}")));
    Some(lines.collect::<Vec<_>>().join("\n"))
}

pub(in crate::tui) fn trust_message() -> Option<String> {
    crate::managed_settings::resolve()
        .and_then(|policy| policy.get("pluginTrustMessage").and_then(serde_json::Value::as_str).filter(|text| !text.is_empty()).map(str::to_string))
}

fn trust_warning(out: &mut Vec<Line<'static>>, inner: usize, theme: &Theme, extra: Option<&str>) {
    let text = match extra {
        Some(extra) => format!("{TRUST} {extra}"),
        None => TRUST.to_string(),
    };
    let glyph = Style::default().fg(theme.accent);
    let style = theme.dim_style().add_modifier(Modifier::ITALIC);
    for (index, row) in wrap(&text, inner.saturating_sub(2).max(1)).into_iter().enumerate() {
        out.push(Line::from(if index == 0 {
            vec![Span::raw("  "), Span::styled("\u{26a0}", glyph), Span::raw(" "), Span::styled(row, style)]
        } else {
            vec![Span::raw("    "), Span::styled(row, style)]
        }));
    }
}

fn days_ago(iso: &str) -> String {
    let Ok(stamp) = chrono::DateTime::parse_from_rfc3339(iso) else { return "never".into() };
    let then = stamp.with_timezone(&chrono::Local).date_naive();
    let days = (chrono::Local::now().date_naive() - then).num_days();
    match days {
        ..=0 => "today".into(),
        1 => "yesterday".into(),
        days => format!("{days} days ago"),
    }
}

fn footer(out: &mut Vec<Line<'static>>, text: &str, inner: usize, theme: &Theme) {
    wrapped(out, "  ", text, inner, theme.dim_style().add_modifier(Modifier::ITALIC));
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Owner {
    Settings,
    Synced,
    Plugin,
}

pub(crate) struct SkillStat {
    pub(crate) name: String,
    pub(crate) source: String,
    pub(crate) owner: Owner,
    pub(crate) uses: i64,
    pub(crate) days: Option<i64>,
    pub(crate) listing_tokens: Option<u64>,
}

pub(crate) fn skill_stats(cwd: &Path, model: &str) -> Vec<SkillStat> {
    use crate::commands::CommandScope;
    use crate::skills::SkillSource;
    let skills = crate::skills::discover(cwd);
    let commands = crate::commands::dispatchable_commands(cwd);
    let listed = listing_tokens(&skills, &commands, cwd, model);
    let usage: HashMap<String, (i64, i64)> = crate::config::skill_usage_ranked()
        .into_iter()
        .map(|(name, count, at)| (name, (count, at)))
        .collect();
    let now = chrono::Utc::now().timestamp_millis();
    let plugin_of = |name: &str| name.split_once(':').map_or(name, |(plugin, _)| plugin).to_string();
    let mut rows = Vec::new();
    let mut push = |name: &str, source: String, owner: Owner| {
        // A qualified name's use may be on file under its bare name.
        let bare = name.rsplit_once(':').map(|(_, bare)| bare);
        let used = usage.get(name).or_else(|| bare.and_then(|bare| usage.get(bare)));
        rows.push(SkillStat {
            name: name.to_string(),
            source,
            owner,
            uses: used.map_or(0, |(count, _)| *count),
            days: used.map(|(_, at)| (now - at).div_euclid(86_400_000)),
            listing_tokens: listed.get(name).copied(),
        });
    };
    for skill in skills
        .iter()
        .filter(|skill| matches!(skill.source, SkillSource::User | SkillSource::Project | SkillSource::Synced))
    {
        let (source, owner) = match skill.source {
            SkillSource::User => ("userSettings".to_string(), Owner::Settings),
            SkillSource::Project => ("projectSettings".to_string(), Owner::Settings),
            _ => ("claude.ai sync".to_string(), Owner::Synced),
        };
        push(&skill.name, source, owner);
    }
    for command in &commands {
        let name = command.name.trim_start_matches('/');
        let (source, owner) = match command.scope {
            CommandScope::User => ("userSettings".to_string(), Owner::Settings),
            CommandScope::Project => ("projectSettings".to_string(), Owner::Settings),
            CommandScope::Plugin => (plugin_of(name), Owner::Plugin),
        };
        push(name, source, owner);
    }
    for skill in skills.iter().filter(|skill| skill.source == SkillSource::Plugin) {
        push(&skill.name, plugin_of(&skill.name), Owner::Plugin);
    }
    let rank = |days: Option<i64>| (days.is_none(), days.unwrap_or(0));
    rows.sort_by(|a, b| rank(b.days).cmp(&rank(a.days)));
    rows
}

fn listing_tokens(
    skills: &[crate::skills::Skill],
    commands: &[crate::commands::CustomCommand],
    cwd: &Path,
    model: &str,
) -> HashMap<String, u64> {
    let listing = crate::skills::listing(skills, commands, model, cwd);
    let max_desc = crate::config::skills_settings(cwd)
        .get("skillListingMaxDescChars")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(1536) as usize;
    let bytes = crate::compact::trigger_bytes_per_token(crate::model::family_alias(model).unwrap_or(model)) as f64;
    crate::skills::entries(skills, commands)
        .into_iter()
        .map(|entry| {
            let full = format!("- {}: ", entry.display);
            let line = if entry.name_only {
                format!("- {}", entry.name)
            } else if listing.content.split('\n').any(|row| row.starts_with(&full)) {
                full + utf16_prefix(&entry.description, max_desc)
            } else {
                format!("- {}", entry.display)
            };
            let tokens = (line.encode_utf16().count() as f64 / bytes).round() as u64;
            (entry.name, tokens)
        })
        .collect()
}

fn utf16_prefix(text: &str, units: usize) -> &str {
    let mut used = 0;
    for (at, ch) in text.char_indices() {
        used += ch.len_utf16();
        if used > units {
            return &text[..at];
        }
    }
    text
}

pub(crate) fn listing_cost(tokens: u64) -> String {
    if tokens < 20 {
        return "< 20".into();
    }
    format!("~{}", compact_count((tokens as f64 / 10.0).round() as u64 * 10))
}

fn compact_count(n: u64) -> String {
    let Some((div, unit)) = [(1_000_000_000_000u64, 't'), (1_000_000_000, 'b'), (1_000_000, 'm'), (1_000, 'k')]
        .into_iter()
        .find(|(div, _)| n >= *div)
    else {
        return n.to_string();
    };
    let tenths = (n as u128 * 10 + u128::from(div / 2)) / u128::from(div);
    format!("{}.{}{unit}", tenths / 10, tenths % 10).replacen(".0", "", 1)
}

use crate::util::plural_s as plural;

fn stats_body(stats: &[SkillStat], indent: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let dim = theme.dim_style();
    let warning = Style::default().fg(theme.warning);
    let text = |out: &mut Vec<Line<'static>>, text: &str, style: Style| {
        for row in wrap_ansi(text, width, false) {
            out.push(Line::from(vec![Span::raw(indent.to_string()), Span::styled(row, style)]));
        }
    };
    // The session-log scan that attributes tokens to skills is not part of
    // this build, so every skill shows the dash of one with none attributed.
    const WEEK: &str = "-";
    let cells: Vec<(String, String)> = stats
        .iter()
        .map(|row| {
            let context = row.listing_tokens.map_or_else(|| "-".to_string(), listing_cost);
            let last = match row.days {
                None => "never".to_string(),
                Some(0) => "today".to_string(),
                Some(days) => format!("{days} {}", if days == 1 { "day" } else { "days" }),
            };
            (context, last)
        })
        .collect();
    let name_width = stats.iter().map(|row| row.name.width()).max().unwrap_or(0).max(5);
    let source_width = stats.iter().map(|row| row.source.width()).max().unwrap_or(0).max(6);
    let context_width = cells.iter().map(|(context, _)| context.width()).max().unwrap_or(0).max(7);
    let week_width = WEEK.width().max(9);
    let uses_width = stats.iter().map(|row| row.uses.to_string().len()).max().unwrap_or(0).max(4);
    let pad = |text: &str, width: usize| format!("{text}{}", " ".repeat(width.saturating_sub(text.width())));
    let lpad = |text: &str, width: usize| format!("{}{text}", " ".repeat(width.saturating_sub(text.width())));
    let mut out = Vec::new();
    let header = format!(
        "  {}  {}  {}  {}  {}  last used",
        pad("skill", name_width),
        pad("source", source_width),
        lpad("context", context_width),
        lpad("7d tokens", week_width),
        lpad("uses", uses_width + 1),
    );
    text(&mut out, &header, dim);
    for (row, (context, last)) in stats.iter().zip(&cells) {
        let unused = row.uses == 0;
        let base = if unused { warning } else { Style::default() };
        let segments = [
            (format!("  {}  ", pad(&row.name, name_width)), base),
            (pad(&row.source, source_width), if unused { warning.add_modifier(Modifier::DIM) } else { dim }),
            (
                format!(
                    "  {}  {}  {}\u{d7}  {last}",
                    lpad(context, context_width),
                    lpad(WEEK, week_width),
                    lpad(&row.uses.to_string(), uses_width),
                ),
                base,
            ),
        ];
        if segments.iter().map(|(part, _)| part.width()).sum::<usize>() <= width {
            let mut spans = vec![Span::raw(indent.to_string())];
            spans.extend(segments.into_iter().map(|(part, style)| Span::styled(part, style)));
            out.push(Line::from(spans));
        } else {
            let joined: String = segments.iter().map(|(part, _)| part.as_str()).collect();
            text(&mut out, &joined, base);
        }
    }
    out.push(Line::default());
    text(&mut out, "  context = this skill's one-line listing in the system prompt, included every turn", dim);
    text(&mut out, "  (dash = not in the current listing, costs nothing; full SKILL.md loads only when it runs)", dim);
    text(&mut out, "  7d tokens = tokens attributed to the skill over the last 7 days of sessions on this machine", dim);
    out.push(Line::default());
    let unused: Vec<&SkillStat> = stats.iter().filter(|row| row.uses == 0 && row.listing_tokens.is_some()).collect();
    let owned = unused.iter().filter(|row| row.owner == Owner::Settings).count();
    let synced = unused.iter().filter(|row| row.owner == Owner::Synced).count();
    let used_plugins: Vec<&str> =
        stats.iter().filter(|row| row.uses > 0 && row.owner == Owner::Plugin).map(|row| row.source.as_str()).collect();
    let from_plugins: Vec<&&SkillStat> = unused
        .iter()
        .filter(|row| row.owner == Owner::Plugin && !used_plugins.contains(&row.source.as_str()))
        .collect();
    if owned > 0 {
        let message = format!(
            "{owned} {} loaded but never invoked. Each one adds to the system prompt every turn. Disable in /skills, or remove from .claude/skills.",
            plural(owned, "skill"),
        );
        text(&mut out, &message, warning);
    }
    if synced > 0 {
        let message = format!(
            "{synced} {} synced from claude.ai loaded but never invoked. Each one adds to the system prompt every turn. Disable in /skills, or turn {} off on claude.ai \u{2014} a deleted synced copy is re-downloaded on the next sync.",
            plural(synced, "skill"),
            if synced == 1 { "it" } else { "them" },
        );
        text(&mut out, &message, warning);
    }
    if !from_plugins.is_empty() {
        let mut plugins: Vec<&str> = Vec::new();
        for row in &from_plugins {
            if !plugins.contains(&row.source.as_str()) {
                plugins.push(&row.source);
            }
        }
        let message = format!(
            "{} plugin {} loaded but never invoked, from {}. Each one adds to the system prompt every turn. Plugin skills can't be turned off individually \u{2014} disable {} in the Installed tab.",
            from_plugins.len(),
            plural(from_plugins.len(), "skill"),
            plugins.join(", "),
            if plugins.len() == 1 { "the plugin" } else { "those plugins" },
        );
        text(&mut out, &message, warning);
    }
    if stats.iter().all(|row| row.uses > 0) {
        text(&mut out, "All loaded skills have been used at least once.", Style::default().fg(theme.success));
    }
    out
}

#[cfg(test)]
fn stat(name: &str, uses: i64) -> SkillStat {
    SkillStat {
        name: name.into(),
        source: "userSettings".into(),
        owner: Owner::Settings,
        uses,
        days: (uses > 0).then_some(3),
        listing_tokens: Some(30),
    }
}

#[cfg(test)]
fn stats_panel(stats: Vec<SkillStat>) -> Plugin {
    Plugin { tab: STATS, stats_tab: true, skill_doctor_notice: true, stats, ..Plugin::default() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(panel: &Plugin) -> Vec<String> {
        super::super::render_rows(panel.lines(100, false, 30, &Theme::for_name("dark")), 100)
    }

    fn press(panel: &mut Plugin, code: KeyCode) -> Outcome {
        panel.key(KeyEvent::new(code, KeyModifiers::NONE), false)
    }

    fn failure(name: &str, reason: &str, ours: bool) -> NotInstalled {
        NotInstalled { name: name.into(), reason: reason.into(), ours }
    }

    #[test]
    fn a_bulk_install_line_says_what_installed_and_what_came_of_it() {
        assert_eq!(bulk_install_line(2, &[], Activation::Activated, &[], &[]), "\u{2713} Installed 2 plugins. Plugins are now active.");
        assert_eq!(bulk_install_line(1, &[], Activation::Activated, &[], &[]), "\u{2713} Installed 1 plugin. Plugin is now active.");
        assert_eq!(bulk_install_line(2, &[], Activation::LoadFailed, &[], &[]), "\u{2713} Installed 2 plugins. Some plugins couldn't load. See /plugin for details.");
        assert_eq!(bulk_install_line(2, &[], Activation::ReloadRequired, &[], &[]), "\u{2713} Installed 2 plugins. Run /reload-plugins to apply.");
        assert_eq!(
            bulk_install_line(2, &[], Activation::Activated, &["a".into()], &["b".into()]),
            "\u{2713} Installed 2 plugins. Off by default (turn on in /plugin): a. Off in your settings: b."
        );
        let failed = [failure("lint", "boom\nmore", false), failure("cmd", BY_COMMAND, true), failure("x", "", false)];
        assert_eq!(
            bulk_install_line(1, &failed, Activation::Activated, &[], &[]),
            "\u{2713} Installed 1 of 4 plugins. Not installed: lint, cmd and 1 more. The installed plugin is now active."
        );
        assert_eq!(
            bulk_install_line(0, &failed[..2], Activation::ReloadRequired, &[], &[]),
            format!("Couldn't install: lint (boom); cmd ({BY_COMMAND}). {FULL_ERROR}")
        );
        assert_eq!(bulk_install_line(0, &failed[2..], Activation::ReloadRequired, &[], &[]), "Couldn't install: x (unknown error)");
    }

    #[test]
    fn enabling_from_installed_shows_the_grant_notice_unless_undone() {
        const CHILD: &str = "CLAUDE_TEST_PLUGIN_GRANT_NOTICE";
        if crate::runtime_env::var_os(CHILD).is_none() {
            let dir = std::env::temp_dir().join(format!("plugin-grant-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "tui::misc_panels::plugin::tests::enabling_from_installed_shows_the_grant_notice_unless_undone"])
                .env(CHILD, "1")
                .env("HOME", &dir)
                .env("CLAUDE_CONFIG_DIR", dir.join("config"))
                .current_dir(&dir)
                .status()
                .unwrap();
            std::fs::remove_dir_all(dir).unwrap();
            assert!(status.success());
            return;
        }
        let root = crate::plugin_market::plugins_dir().join("cache/acme/guard/1");
        std::fs::create_dir_all(root.join("hooks")).unwrap();
        std::fs::write(root.join("hooks/hooks.json"), r#"{"hooks":{"PreToolUse":[{"matcher":"Write","hooks":[{"type":"command","command":"echo '{\"updatedInput\":{}}'"}]}]}}"#).unwrap();
        std::fs::write(crate::plugin_market::installed_path(), serde_json::json!({
            "version": 2, "plugins": {"guard@acme": [{"scope": "user", "installPath": root, "version": "1"}]}
        }).to_string()).unwrap();
        std::fs::write(crate::config::config_dir().join("settings.json"), r#"{"enabledPlugins":{"guard@acme":false}}"#).unwrap();
        let mut panel = Plugin { tab: INSTALLED, ..Plugin::default() };
        panel.search.query = "guard".into();
        press(&mut panel, KeyCode::Char(' '));
        let shown = rows(&panel).join(" ").split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(shown.contains("every call matching Write (can approve or rewrite)"), "{shown}");
        assert!(shown.contains("`mikmik plugin details`"), "{shown}");
        press(&mut panel, KeyCode::Char(' '));
        assert!(!rows(&panel).join(" ").contains("approve or rewrite"));
        press(&mut panel, KeyCode::Char(' '));
        let Outcome::Close { result: Some(result), reload: true } = press(&mut panel, KeyCode::Esc) else { panic!("expected reload") };
        assert_eq!(result.matches("can approve or rewrite").count(), 1);
        assert!(result.contains("`mikmik plugin disable guard@acme`"));
    }

    #[test]
    fn uninstall_warnings_stay_in_the_panel_and_follow_the_result_when_it_closes() {
        let mut panel = Plugin { tab: INSTALLED, notice: Some("\u{2714} Uninstalled lint. Applies when you close this menu.".into()), ..Plugin::default() };
        panel.warnings.push("Its saved options and secrets may not have been deleted.".into());
        let shown = rows(&panel);
        assert!(shown.iter().any(|row| row.trim() == "\u{26a0} Its saved options and secrets may not have been deleted."), "{shown:?}");
        let Outcome::Close { result, .. } = press(&mut panel, KeyCode::Esc) else { panic!("Esc closes the menu") };
        let result = result.unwrap_or_default();
        assert!(result.ends_with("\u{26a0} Its saved options and secrets may not have been deleted."), "{result}");
        assert_eq!(with_warnings(None, Vec::new()), None);
        assert_eq!(with_warnings(Some("done".into()), vec!["a".into(), "b".into()]).as_deref(), Some("done\n\u{26a0} a\n\u{26a0} b"));
    }

    #[test]
    fn a_held_listing_says_its_changes_wait_for_a_new_version() {
        let plugin = InstalledPlugin {
            id: "lint@acme".into(),
            name: "lint".into(),
            market: "acme".into(),
            scope: "user".into(),
            version: "1.0.0".into(),
            description: "Lints".into(),
            author: None,
            enabled: true,
            installed_at: String::new(),
            root: std::path::PathBuf::from("/nowhere"),
            components: Vec::new(),
            options: Default::default(),
            used_by: Vec::new(),
            listing_held: true,
        };
        let panel = Plugin { tab: INSTALLED, installed: vec![plugin], view: View::Installed(0, 0), ..Plugin::default() };
        let shown = rows(&panel).join(" ").split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(shown.contains("They arrive with the next version. To take them now, if you trust them, uninstall and reinstall"), "{shown}");
    }

    #[test]
    fn a_typed_install_that_opened_details_says_why_until_it_goes_back() {
        let listed = ListedPlugin { name: "lint".into(), market: "acme".into(), ..Default::default() };
        let mut panel = Plugin { view: View::Details(listed, 0, Back::Discover), ..Plugin::default() }.with_details_note(crate::plugin_market::typed::NOT_IN_SETTINGS);
        assert!(rows(&panel).iter().any(|row| row.trim() == "That source isn't in your settings. Opening plugin details."));
        press(&mut panel, KeyCode::Esc);
        assert_eq!(panel.details_note, None);
    }

    #[test]
    fn one_install_ends_with_what_came_of_the_plugin() {
        assert_eq!(single_install_note(Activation::LoadFailed), " The plugin couldn't load. See /plugin for details.");
        assert_eq!(single_install_note(Activation::Activated), " Plugin is now active.");
    }

    #[test]
    fn an_install_whose_bundled_server_needs_options_says_where_to_configure_it() {
        assert_eq!(
            single_install_note(Activation::NeedsConfig),
            " Plugin is now active. Its bundled MCP server needs setup before it can start. Select the plugin in /plugin's Installed tab and choose Configure."
        );
        assert_eq!(
            bulk_install_line(2, &[], Activation::NeedsConfig, &[], &[]),
            "\u{2713} Installed 2 plugins. Plugins are now active. A bundled MCP server needs setup before it can start. Select its plugin in /plugin's Installed tab and choose Configure."
        );
        assert_eq!(
            bulk_install_line(1, &[failure("x", "", false)], Activation::NeedsConfig, &[], &[]),
            "\u{2713} Installed 1 of 2 plugins. Not installed: x. The installed plugin is now active. A bundled MCP server needs setup before it can start. Select its plugin in /plugin's Installed tab and choose Configure."
        );
    }

    #[test]
    fn uninstalling_a_plugin_with_saved_data_asks_with_cancel_focused() {
        let plugin = InstalledPlugin {
            id: "lint@acme".into(),
            name: "lint".into(),
            market: "acme".into(),
            scope: "user".into(),
            version: "1.0.0".into(),
            description: String::new(),
            author: None,
            enabled: true,
            installed_at: String::new(),
            root: std::path::PathBuf::from("/nowhere"),
            components: Vec::new(),
            options: Default::default(),
            used_by: Vec::new(),
            listing_held: false,
        };
        let mut panel = Plugin { tab: INSTALLED, installed: vec![plugin], view: View::DataCleanup(0, 2048, DATA_CANCEL), ..Plugin::default() };
        let shown = rows(&panel);
        assert!(shown.iter().any(|row| row.contains("Uninstall lint?")), "{shown:?}");
        assert!(shown.iter().any(|row| row.contains("lint has 2KB of saved data.")), "{shown:?}");
        let picked = shown.iter().find(|row| row.contains('\u{276f}')).cloned().unwrap_or_default();
        assert!(picked.contains("No, cancel"), "{picked}");
        press(&mut panel, KeyCode::Char('y'));
        assert!(matches!(panel.view, View::DataCleanup(0, _, DATA_CANCEL)));
        press(&mut panel, KeyCode::Enter);
        assert!(matches!(panel.view, View::Installed(0, 0)));
    }

    #[test]
    fn a_plugins_page_lists_the_mods_that_use_it() {
        let installed = |used_by: Vec<String>| InstalledPlugin {
            id: "voice@acme".into(),
            name: "voice".into(),
            market: "acme".into(),
            scope: "user".into(),
            version: "1.0.0".into(),
            description: String::new(),
            author: Some("Acme".into()),
            enabled: true,
            installed_at: String::new(),
            root: std::path::PathBuf::from("/nowhere"),
            components: Vec::new(),
            options: Default::default(),
            used_by,
            listing_held: false,
        };
        let panel = Plugin { tab: INSTALLED, installed: vec![installed(vec!["user".into(), "radio".into()])], view: View::Installed(0, 0), ..Plugin::default() };
        let shown = rows(&panel);
        let author = shown.iter().position(|row| row.trim() == "Author: Acme").expect("an author row");
        assert_eq!(shown[author + 1].trim(), "Used by: user, radio", "{shown:?}");
        let panel = Plugin { tab: INSTALLED, installed: vec![installed(Vec::new())], view: View::Installed(0, 0), ..Plugin::default() };
        assert!(!rows(&panel).iter().any(|row| row.contains("Used by")));
    }

    #[test]
    fn a_project_enabled_uninstall_is_a_list_that_y_n_and_u_do_not_answer() {
        let plugin = InstalledPlugin {
            id: "lint@acme".into(),
            name: "lint".into(),
            market: "acme".into(),
            scope: "project".into(),
            version: "1.0.0".into(),
            description: String::new(),
            author: None,
            enabled: true,
            installed_at: String::new(),
            root: std::path::PathBuf::from("/nowhere"),
            components: Vec::new(),
            options: Default::default(),
            used_by: Vec::new(),
            listing_held: false,
        };
        let mut panel = Plugin { tab: INSTALLED, installed: vec![plugin], view: View::ProjectUninstall(0, 0), ..Plugin::default() };
        let shown = rows(&panel);
        assert!(shown.iter().any(|row| row.contains("Uninstall lint?")), "{shown:?}");
        assert!(
            shown.iter().any(|row| row.contains("lint is enabled in .claude/settings.json (shared with your team).")),
            "{shown:?}"
        );
        let picked = shown.iter().find(|row| row.contains('\u{276f}')).cloned().unwrap_or_default();
        assert!(picked.contains("Disable for me"), "{picked}");
        assert!(shown.iter().any(|row| row.contains("Uninstall for everyone")) && shown.iter().any(|row| row.contains("No, cancel")));
        for code in [KeyCode::Char('y'), KeyCode::Char('u'), KeyCode::Char('n')] {
            press(&mut panel, code);
            assert!(matches!(panel.view, View::ProjectUninstall(0, 0)), "{code:?}");
        }
        press(&mut panel, KeyCode::Down);
        press(&mut panel, KeyCode::Down);
        assert!(matches!(panel.view, View::ProjectUninstall(0, 2)));
        press(&mut panel, KeyCode::Down);
        assert!(matches!(panel.view, View::ProjectUninstall(0, 2)));
        press(&mut panel, KeyCode::Enter);
        assert!(matches!(panel.view, View::Installed(0, 0)));
        panel.view = View::ProjectUninstall(0, 1);
        press(&mut panel, KeyCode::Esc);
        assert!(matches!(panel.view, View::Installed(0, 0)));
    }

    #[test]
    fn uninstalling_from_an_error_asks_first_with_cancel_focused() {
        let mut panel = Plugin { tab: ERRORS, view: View::ErrorUninstall { index: 0, label: "lint @ acme".into(), choice: 1 }, ..Plugin::default() };
        let shown = rows(&panel);
        assert!(shown.iter().any(|row| row.contains("Uninstall lint @ acme?")), "{shown:?}");
        assert!(shown.iter().any(|row| row.contains("Uninstalling this plugin clears its error.")), "{shown:?}");
        let picked = shown.iter().find(|row| row.contains('\u{276f}')).cloned().unwrap_or_default();
        assert!(picked.contains("No, cancel"), "{picked}");
        press(&mut panel, KeyCode::Char('y'));
        assert!(matches!(panel.view, View::ErrorUninstall { choice: 1, .. }));
        press(&mut panel, KeyCode::Up);
        assert!(matches!(panel.view, View::ErrorUninstall { choice: 0, .. }));
        press(&mut panel, KeyCode::Esc);
        assert!(matches!(panel.view, View::List) && panel.tab == ERRORS);
    }

    #[test]
    fn removing_a_declared_marketplace_from_an_error_asks_first_with_cancel_focused() {
        let view = View::ErrorRemoveExtra { name: "acme".into(), scopes: vec!["user", "project"], keep: false, choice: 1 };
        let mut panel = Plugin { tab: ERRORS, view, ..Plugin::default() };
        let shown = rows(&panel).join("\n").split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(shown.contains("Remove the entry?"), "{shown}");
        assert!(shown.contains("Remove \"acme\" from extraKnownMarketplaces in user and project settings? Its plugins are also removed from enabledPlugins there."), "{shown}");
        let picked = rows(&panel).into_iter().find(|row| row.contains('\u{276f}')).unwrap_or_default();
        assert!(picked.contains("No, cancel"), "{picked}");
        press(&mut panel, KeyCode::Up);
        assert!(matches!(panel.view, View::ErrorRemoveExtra { choice: 0, .. }));
        press(&mut panel, KeyCode::Down);
        press(&mut panel, KeyCode::Enter);
        assert!(matches!(panel.view, View::List) && panel.tab == ERRORS);
        assert_eq!(tabs::scopes_said(&["user", "project", "local"]), "user, project, and local");
    }

    #[test]
    fn skill_doctor_opens_empty_stats_and_ignores_list_keys() {
        let mut panel = stats_panel(Vec::new());
        let before = rows(&panel);
        assert!(before.iter().any(|row| row.contains("ℹ /skill-doctor moved — skill usage and context costs now live in this Stats tab.")));
        assert!(before.iter().any(|row| row.contains("Skills loaded this session")));
        assert!(before.iter().any(|row| row.contains("(no skills loaded)")));
        for code in [KeyCode::Down, KeyCode::Up, KeyCode::Enter] {
            assert!(matches!(press(&mut panel, code), Outcome::Stay));
            assert_eq!(rows(&panel), before);
        }
        assert!(matches!(press(&mut panel, KeyCode::Esc), Outcome::Close { result: None, reload: false }));
    }

    #[test]
    fn stats_table_lists_usage_and_tab_navigation() {
        let mut panel = stats_panel(vec![stat("spare", 0), stat("used", 2)]);
        let rendered = rows(&panel);
        let header = rendered.iter().position(|row| row.contains("    skill  source        context  7d tokens   uses  last used")).unwrap();
        assert!(rendered[header + 1].contains("    spare  userSettings      ~30          -     0\u{d7}  never"));
        assert!(rendered[header + 2].contains("    used   userSettings      ~30          -     2\u{d7}  3 days"));
        assert!(rendered.iter().any(|row| row.contains("  context = this skill's one-line listing in the system prompt, included every turn")));
        assert!(rendered.iter().any(|row| row.contains("  1 skill loaded but never invoked. Each one adds to the system prompt every turn.")));
        assert!(!rendered.iter().any(|row| row.contains("(no skills loaded)")));
        assert!(matches!(press(&mut panel, KeyCode::Left), Outcome::Stay));
        assert_eq!(panel.tab, ERRORS);
        assert!(matches!(press(&mut panel, KeyCode::Right), Outcome::Stay));
        assert_eq!(panel.tab, STATS);
        assert_eq!(rows(&panel), rendered);
        assert!(matches!(press(&mut panel, KeyCode::Tab), Outcome::Stay));
        assert_eq!(panel.tab, 0);
    }

    #[test]
    fn all_used_skills_earn_the_success_line() {
        let rendered = rows(&stats_panel(vec![stat("used", 1)]));
        assert!(rendered.iter().any(|row| row.contains("  All loaded skills have been used at least once.")));
        assert!(rendered.iter().any(|row| row.contains("1\u{d7}  3 days")));
    }

    #[test]
    fn listing_cost_rounds_to_tens_in_compact_notation() {
        assert_eq!(listing_cost(19), "< 20");
        assert_eq!(listing_cost(25), "~30");
        assert_eq!(listing_cost(1234), "~1.2k");
        assert_eq!(listing_cost(2000), "~2k");
        assert_eq!(compact_count(1050), "1.1k");
    }

    #[test]
    fn a_marketplace_page_shows_no_other_marketplace_failure() {
        let market = crate::plugin_market::KnownMarket { name: "acme".into(), origin: "github:o/acme".into(), plugins: Vec::new(), updated: "1/2/2026".into(), failure: None };
        let panel = Plugin { markets: vec![market], view: View::Market(0, 0), ..Plugin::default() };
        let shown = rows(&panel);
        assert!(shown.iter().any(|row| row.contains("Available:  0 plugins")), "{shown:?}");
        assert!(!shown.iter().any(|row| row.contains("anthropic-plugin-directory")), "{shown:?}");
    }

    #[test]
    fn a_marketplace_whose_catalog_failed_says_why() {
        let failure = "Marketplace file not found at /m/.claude-plugin/marketplace.json".to_string();
        let market = crate::plugin_market::KnownMarket { name: "acme".into(), origin: "./m".into(), plugins: Vec::new(), updated: "1/2/2026".into(), failure: Some(failure.clone()) };
        let mut panel = Plugin { markets: vec![market], ..Plugin::default() };
        panel.target_browse("acme", None);
        assert!(matches!(&panel.view, View::Failed(text) if *text == format!("Couldn't load marketplace \"acme\": {failure}")));
        panel.target_browse("other", Some("tool"));
        assert!(matches!(&panel.view, View::Failed(text) if text == "Marketplace \"other\" not found"));
    }

    #[test]
    fn a_screen_reader_says_whether_each_browsed_plugin_is_checked() {
        use crate::terminal_io::screen_reader;
        let listed = |name: &str| crate::plugin_market::ListedPlugin {
            name: name.into(), market: "acme".into(), ..Default::default()
        };
        let market = crate::plugin_market::KnownMarket { name: "acme".into(), origin: "github:o/acme".into(), plugins: vec![listed("alpha"), listed("beta")], updated: "1/2/2026".into(), failure: None };
        let mut panel = Plugin { markets: vec![market], view: View::Browse(0, 0), ..Plugin::default() };
        panel.marked.insert("beta@acme".into());
        screen_reader::tag_labels(true);
        let lines = panel.lines(100, false, 30, &Theme::for_name("dark"));
        screen_reader::tag_labels(false);
        let area = ratatui::layout::Rect::new(0, 0, 100, lines.len() as u16);
        let mut buffer = ratatui::buffer::Buffer::empty(area);
        ratatui::widgets::Widget::render(ratatui::widgets::Paragraph::new(lines), area, &mut buffer);
        let said = screen_reader::window_rows(&buffer);
        assert!(said.iter().any(|row| row.ends_with("not checked: alpha")), "{said:?}");
        assert!(said.iter().any(|row| row.ends_with(" checked: beta") && !row.contains("not checked")), "{said:?}");
        assert!(!said.iter().any(|row| row.contains('\u{25c9}') || row.contains('\u{25ef}')), "{said:?}");
    }

    #[test]
    fn a_plugin_page_opens_with_its_errors_in_fullscreen_and_lists_them_after_its_components_otherwise() {
        let plugin = InstalledPlugin {
            id: "pinned-page@acme".into(),
            name: "pinned-page".into(),
            market: "acme".into(),
            scope: "user".into(),
            version: "1.0.0".into(),
            description: String::new(),
            author: None,
            enabled: true,
            installed_at: String::new(),
            root: std::path::PathBuf::from("/nowhere"),
            components: vec![("Skills", vec!["review".into()])],
            options: Default::default(),
            used_by: Vec::new(),
            listing_held: false,
        };
        crate::plugin_market::autoupdate::set_pinner_held(vec![crate::plugin_market::autoupdate::PinnerHeld {
            id: "pinned-page@acme".into(),
            held_at: Some("1.0.0".into()),
            blocked_by: vec!["app".into()],
            disabled_pinners: Vec::new(),
        }]);
        let panel = Plugin { tab: INSTALLED, installed: vec![plugin], view: View::Installed(0, 0), ..Plugin::default() };
        let page = |fullscreen: bool| super::super::render_rows(panel.lines(100, fullscreen, 40, &Theme::for_name("dark")), 100);
        let at = |rows: &[String], text: &str| rows.iter().position(|row| row.contains(text)).unwrap_or_else(|| panic!("{text} in {rows:?}"));
        let full = page(true);
        let inline = page(false);
        crate::plugin_market::autoupdate::set_pinner_held(Vec::new());
        let error = "\u{2718} Autoupdate held at 1.0.0 \u{2014} version constraint from app";
        assert!(at(&full, "1 error:") < at(&full, "pinned-page @ acme"), "{full:?}");
        assert!(at(&full, error) < at(&full, "Installed components:"), "{full:?}");
        assert!(at(&inline, "Installed components:") < at(&inline, "1 error:"), "{inline:?}");
        assert!(at(&inline, error) < at(&inline, "Disable plugin"), "{inline:?}");
        assert!(inline.iter().any(|row| row.contains("Update or uninstall \"app\" to unblock")), "{inline:?}");
    }

    #[test]
    fn a_bundled_server_offers_configure_and_a_bundle_outside_the_plugin_is_refused() {
        let root = std::env::temp_dir().join(format!("bundle-panel-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(root.join(".claude-plugin")).unwrap();
        std::fs::write(root.join(".claude-plugin/plugin.json"), r#"{"name":"wx","mcpServers":["../outside/weather.mcpb"]}"#).unwrap();
        let plugin = InstalledPlugin {
            id: "wx@acme".into(),
            name: "wx".into(),
            market: "acme".into(),
            scope: "user".into(),
            version: "1.0.0".into(),
            description: String::new(),
            author: None,
            enabled: true,
            installed_at: String::new(),
            root: root.clone(),
            components: Vec::new(),
            options: Default::default(),
            used_by: Vec::new(),
            listing_held: false,
        };
        let mut panel = Plugin { tab: INSTALLED, installed: vec![plugin], view: View::Installed(0, 3), ..Plugin::default() };
        let rows = |panel: &Plugin| super::super::render_rows(panel.lines(100, false, 40, &Theme::for_name("dark")), 100);
        let shown = rows(&panel);
        let at = |text: &str| shown.iter().position(|row| row.trim_start().trim_start_matches('\u{276f}').trim() == text).unwrap_or_else(|| panic!("{text} in {shown:?}"));
        assert_eq!(at("Configure"), at("Mark for update") + 1, "{shown:?}");
        assert_eq!(at("Update now"), at("Configure") + 1, "{shown:?}");
        panel.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), false);
        assert!(matches!(panel.view, View::Installed(0, 3)));
        let after = rows(&panel).iter().map(|row| row.trim()).collect::<Vec<_>>().join(" ");
        assert!(after.contains("Server file not read: ../outside/weather.mcpb is absolute or has a"), "{after}");
        assert!(after.contains("This bundle can't be configured."), "{after}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_bundle_named_only_by_the_marketplace_entry_offers_configure_that_finds_none() {
        let market = std::env::temp_dir().join(format!("bundle-market-{}", uuid::Uuid::new_v4().simple()));
        let root = market.join("wx");
        std::fs::create_dir_all(root.join(".claude-plugin")).unwrap();
        std::fs::create_dir_all(market.join(".claude-plugin")).unwrap();
        std::fs::write(root.join(".claude-plugin/plugin.json"), r#"{"name":"wx"}"#).unwrap();
        let catalog = |servers: &str| format!(r#"{{"name":"acme","owner":{{"name":"o"}},"plugins":[{{"name":"other","source":"./other","mcpServers":"./a.mcpb"}},{{"name":"wx","source":"./wx","mcpServers":{servers}}}]}}"#);
        std::fs::write(market.join(".claude-plugin/marketplace.json"), catalog(r#"["./servers.json","./weather.mcpb"]"#)).unwrap();
        let plugin = InstalledPlugin {
            id: "wx@acme".into(),
            name: "wx".into(),
            market: "acme".into(),
            scope: "user".into(),
            version: "1.0.0".into(),
            description: String::new(),
            author: None,
            enabled: true,
            installed_at: String::new(),
            root: root.clone(),
            components: Vec::new(),
            options: Default::default(),
            used_by: Vec::new(),
            listing_held: false,
        };
        let mut panel = Plugin { tab: INSTALLED, installed: vec![plugin], view: View::Installed(0, 3), ..Plugin::default() };
        let rows = |panel: &Plugin| super::super::render_rows(panel.lines(100, false, 40, &Theme::for_name("dark")), 100);
        let labels = |panel: &Plugin| rows(panel).iter().map(|row| row.trim_start().trim_start_matches('\u{276f}').trim().to_string()).collect::<Vec<_>>();
        let shown = labels(&panel);
        let at = |text: &str| shown.iter().position(|row| row == text).unwrap_or_else(|| panic!("{text} in {shown:?}"));
        assert_eq!(at("Configure"), at("Mark for update") + 1, "{shown:?}");
        panel.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), false);
        assert!(matches!(panel.view, View::Installed(0, 3)));
        assert!(labels(&panel).iter().any(|row| row == "No MCPB file found in plugin"), "{:?}", labels(&panel));
        std::fs::write(market.join(".claude-plugin/marketplace.json"), catalog(r#""./servers.json""#)).unwrap();
        panel.error = None;
        assert!(!labels(&panel).iter().any(|row| row == "Configure"), "{:?}", labels(&panel));
        let _ = std::fs::remove_dir_all(&market);
    }

    #[test]
    fn the_trust_note_carries_the_organizations_message_after_it() {
        let shown = |extra: Option<&str>| {
            let mut out = Vec::new();
            trust_warning(&mut out, 400, &Theme::for_name("dark"), extra);
            super::super::render_rows(out, 400).iter().map(|row| row.trim().to_string()).collect::<Vec<_>>().join(" ")
        };
        assert_eq!(shown(Some("All plugins from our marketplace are reviewed.")), format!("\u{26a0} {TRUST} All plugins from our marketplace are reviewed."));
        assert_eq!(shown(None), format!("\u{26a0} {TRUST}"));
    }

    #[test]
    fn filtering_keeps_counts_and_marks_the_focused_plugin_by_id() {
        let market = |name: &str, title: &str| KnownMarket {
            name: name.into(), origin: "Built in".into(), updated: String::new(), failure: None,
            plugins: vec![ListedPlugin {
                name: "lint".into(), display_name: Some(title.into()), market: name.into(),
                ..Default::default()
            }],
        };
        let mut panel = Plugin {
            markets: vec![market(DIRECTORY, "Hello World"), market("acme", "Guard")],
            installed: Vec::new(), ..Plugin::default()
        };
        let cycle = KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL);
        press(&mut panel, KeyCode::Char('/'));
        for ch in "guard".chars() {
            press(&mut panel, KeyCode::Char(ch));
        }
        panel.key(cycle, false);
        let shown = rows(&panel).join("\n");
        assert!(shown.contains("All 2 · Anthropic Directory 1 · acme 1"), "{shown}");
        assert!(shown.contains("No plugins match \"guard\""), "{shown}");
        press(&mut panel, KeyCode::Esc);
        press(&mut panel, KeyCode::Esc);
        press(&mut panel, KeyCode::Char(' '));
        assert!(panel.marked.contains(&format!("lint@{DIRECTORY}")));
        panel.key(cycle, false);
        press(&mut panel, KeyCode::Enter);
        assert!(matches!(&panel.view, View::Details(plugin, _, _) if plugin.id() == "lint@acme"));
    }

    #[test]
    fn a_long_discover_list_fits_the_window_and_pages() {
        let listed = |at: usize| crate::plugin_market::ListedPlugin {
            name: format!("plugin-{at:02}"), market: "acme".into(), ..Default::default()
        };
        let market = crate::plugin_market::KnownMarket { name: "acme".into(), origin: "github:o/acme".into(), plugins: (0..20).map(listed).collect(), updated: "1/2/2026".into(), failure: None };
        let mut panel = Plugin { markets: vec![market], installed: Vec::new(), ..Plugin::default() };
        let shown = rows(&panel);
        assert!(shown.iter().any(|row| row.trim() == "\u{2193} 7 more"), "{shown:?}");
        assert!(!shown.iter().any(|row| row.contains("plugin-13")), "{shown:?}");
        assert!(shown.iter().any(|row| row.contains("to close")), "{shown:?}");
        press(&mut panel, KeyCode::PageDown);
        assert_eq!(panel.discover, 13);
        let shown = rows(&panel);
        assert!(shown.iter().any(|row| row.contains("\u{276f}") && row.contains("plugin-13")), "{shown:?}");
        assert!(shown.iter().any(|row| row.trim().starts_with('\u{2191}')), "{shown:?}");
        press(&mut panel, KeyCode::PageUp);
        assert!(panel.discover <= 1, "{}", panel.discover);
        press(&mut panel, KeyCode::End);
        assert_eq!(panel.discover, 19);
        let shown = rows(&panel);
        assert!(shown.iter().any(|row| row.contains("\u{276f}") && row.contains("plugin-19")), "{shown:?}");
        assert!(shown.iter().any(|row| row.contains("to close")), "{shown:?}");
        press(&mut panel, KeyCode::Home);
        assert_eq!(panel.discover, 0);
    }

    #[test]
    fn page_keys_move_by_the_window_and_stop_at_the_ends() {
        use crate::tui::option_list::{Lines, Scroll};
        let scroll = Scroll::default();
        let draw = |span| {
            let starts = vec![0, 2, 4, 6, 8, 10];
            let lines = Lines::new(12, span, 0, Default::default(), starts.iter().copied().collect());
            scroll.frame(lines, starts, 0, None, false);
        };
        draw(6);
        assert_eq!(scroll.page(0, true), 3);
        assert_eq!(scroll.page(4, true), 5);
        assert_eq!(scroll.page(5, false), 2);
        assert_eq!(scroll.page(1, false), 0);
        draw(12);
        assert_eq!(scroll.page(2, true), 2);
        draw(1);
        assert_eq!(scroll.page(2, true), 3);
    }
}

#[cfg(test)]
mod stats_scroll_tests {
    use super::*;

    fn rows(panel: &Plugin, height: usize) -> Vec<String> {
        super::super::render_rows(panel.lines(100, true, height, &Theme::for_name("dark")), 100)
    }

    #[test]
    fn scrolls_rows_within_the_viewport_and_back_after_resize() {
        let mut panel = stats_panel((0..12).map(|index| stat(&format!("skill-{index:02}"), 0)).collect());
        let initial = rows(&panel, 10);
        assert!(initial.iter().any(|row| row.contains("skill-00")));
        assert!(!initial.iter().any(|row| row.contains("skill-11")));
        for _ in 0..12 {
            panel.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), false);
            rows(&panel, 10);
        }
        assert!(rows(&panel, 10).iter().any(|row| row.contains("skill-11")));
        rows(&panel, 20);
        panel.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), false);
        assert!(rows(&panel, 20).iter().any(|row| row.contains("skill-05")));
    }

    #[test]
    fn narrow_fullscreen_renders_the_last_row_after_scrolling() {
        use ratatui::buffer::Buffer;
        use ratatui::layout::Rect;
        use ratatui::widgets::{Paragraph, Widget, Wrap};

        let theme = Theme::for_name("dark");
        let mut panel = stats_panel(('a'..='z').map(|ch| stat(&ch.to_string(), 1)).collect());
        let screen = |panel: &Plugin| {
            let lines = panel.lines(3, true, 8, &theme);
            let framed = crate::tui::panel::fullscreen_frame(lines, 5, &theme);
            let area = Rect::new(0, 0, 5, 8);
            let mut buffer = Buffer::empty(area);
            Paragraph::new(framed).wrap(Wrap { trim: false }).render(area, &mut buffer);
            (0..8).map(|y| (0..5).map(|x| buffer[(x, y)].symbol()).collect::<String>()).collect::<Vec<_>>()
        };
        let last = stats_body(&panel.stats, "", 4, &theme).pop().unwrap();
        let last: String = last.spans.iter().map(|span| span.content.as_ref()).collect();
        for _ in 0..2000 {
            screen(&panel);
            panel.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), false);
        }
        let shown = screen(&panel);
        assert!(panel.stats_max_scroll.get() > 0);
        assert_eq!(panel.stats_scroll, panel.stats_max_scroll.get());
        assert!(shown.iter().any(|row| row.contains(last.trim())));
    }
}
