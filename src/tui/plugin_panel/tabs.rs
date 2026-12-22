use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;

use super::lists::{self, Columns, Item, Kind, Tone};
use super::{kb, warning_block, wrapped, Plugin, SearchKey, View, APPLIES};
use crate::plugin_market::builtin::{self, BuiltIn, Category};
use crate::tui::markdown::Theme;
use crate::tui::{hit, option_list};
use crate::terminal_io::screen_reader::spoken;

pub(super) const INSTALLED: usize = 1;
pub(super) const BUILTIN: usize = 2;
pub(super) const MARKETS: usize = 3;
pub(super) const ERRORS: usize = 4;
pub(super) const STATS: usize = 5;

const LOCK_ON: &str = "\u{1f512} required by your organization";
const LOCK_OFF: &str = "\u{1f512} off by your organization";
const DIRECTORY_GUIDANCE: &str =
    "Reopen /plugin later to try again. In Marketplaces you can update it now or turn it off.";

pub(super) struct BuiltinState {
    pub built: &'static BuiltIn,
    pub enabled: bool,
    pub lock: Option<bool>,
}

pub(super) fn builtin_states() -> Vec<BuiltinState> {
    let cwd = std::env::current_dir().unwrap_or_default();
    let user = std::fs::read_to_string(crate::config::config_dir().join("settings.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .unwrap_or(Value::Null);
    let scopes = [crate::config::local_settings(&cwd), crate::config::project_settings(&cwd), user];
    let policy = crate::config::setting_by_source("enabledPlugins")
        .into_iter()
        .rev()
        .find(|(source, _)| source == "policySettings")
        .map(|(_, table)| table);
    let enabled_builtins = crate::config::enabled_builtin_plugins();
    let mut states: Vec<BuiltinState> = builtin::available(true)
        .into_iter()
        .map(|built| {
            let id = built.id();
            let lock = if built.policy_only {
                Some(enabled_builtins.contains(&id.as_str()))
            } else {
                policy.as_ref().and_then(|table| table.get(&id)).and_then(Value::as_bool)
            };
            let setting = scopes.iter().find_map(|doc| doc.get("enabledPlugins")?.get(&id)?.as_bool());
            BuiltinState { built, enabled: lock.or(setting).unwrap_or(built.default_enabled), lock }
        })
        .collect();
    states.sort_by_key(|state| state.built.display_name.to_lowercase());
    states
}

pub(super) fn read_favorites() -> indexmap::IndexSet<String> {
    crate::config::read_global_root()
        .get("favoritePlugins")
        .and_then(Value::as_array)
        .map(|ids| ids.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Entry {
    User(usize),
    BuiltIn(usize),
    Mcp(usize, bool),
    Skill(usize),
    Failed(usize),
    Flagged(usize),
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub(super) enum Row {
    Spacer,
    Heading(String),
    Attention(usize),
    Item(Entry),
    AllBuiltins(usize),
    Disabled(usize, usize),
}

impl Row {
    fn focusable(&self) -> bool {
        matches!(self, Row::Item(_) | Row::AllBuiltins(_) | Row::Disabled(..))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct McpServer {
    pub name: String,
    pub shown: String,
    pub scope: String,
    pub status: String,
    pub plugin: Option<String>,
    pub never_connected: bool,
    pub managed: bool,
    pub dropped: usize,
    pub owner: Option<String>,
}

pub(super) fn mcp_servers() -> Vec<McpServer> {
    let registered: HashMap<_, _> = crate::mods::registered_servers().into_iter().rev().collect();
    crate::mcp::status_rows().into_iter().filter_map(|row| {
        let name = row.get("name")?.as_str()?.to_string();
        let (plugin, shown) = match name.strip_prefix("plugin:") {
            Some(rest) => {
                let (plugin, server) = rest.split_once(':')?;
                (Some(plugin.to_string()), crate::tui::mcp_panel::display(server))
            }
            None => (None, crate::tui::mcp_panel::display(&name)),
        };
        let status = row.get("status").and_then(Value::as_str).unwrap_or("pending");
        let status = if crate::mcp::unconfigured(&name) { "unconfigured" } else { status };
        let scope = row.get("scope").and_then(Value::as_str).unwrap_or("user").to_string();
        let owner = (scope == "dynamic").then(|| {
            crate::mcp::server_config(&name)
                .and_then(|config| config.plugin_source)
                .or_else(|| registered.get(&name).cloned())
        }).flatten();
        Some(McpServer {
            shown,
            scope,
            status: status.to_string(),
            plugin,
            never_connected: row.get("neverConnected") == Some(&Value::Bool(true)),
            managed: crate::mcp::enterprise_managed(&name),
            dropped: crate::mcp::schema_norm::dropped_for(&name).len(),
            owner,
            name,
        })
    }).collect()
}

impl McpServer {
    fn needs_attention(&self) -> bool {
        matches!(self.status.as_str(), "needs-auth" | "failed") && !self.never_connected
    }

    fn unused_connector(&self) -> bool {
        matches!(self.status.as_str(), "needs-auth" | "failed") && self.never_connected
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SkillRow {
    pub name: String,
    pub display_name: Option<String>,
    pub description: String,
    pub when_to_use: Option<String>,
    pub source: &'static str,
    pub state: String,
    pub lock: Option<&'static str>,
    pub tokens: usize,
    pub usage: Option<(i64, i64)>,
    pub root: Option<String>,
}

const SKILL_STATES: [&str; 4] = ["on", "name-only", "user-invocable-only", "off"];

fn source_label(tier: &str) -> &'static str {
    match tier {
        "projectSettings" => "project",
        "localSettings" => "project, gitignored",
        "flagSettings" => "cli flag",
        "policySettings" => "managed",
        _ => "user",
    }
}

pub(super) fn session_skills(cwd: &Path, model: &str) -> Vec<SkillRow> {
    use crate::skills::SkillSource;
    let tiers = crate::config::settings_sources();
    let per = crate::tui::skills_panel::bytes_per_token(model);
    let usage = crate::config::read_global_root().get("skillUsage").and_then(Value::as_object).cloned().unwrap_or_default();
    let now = chrono::Utc::now().timestamp_millis();
    crate::skills::discover_all(cwd).into_iter().filter(|skill| skill.path.is_some() && skill.source != SkillSource::Bundled).map(|skill| {
        let mut set: Option<(String, &str)> = None;
        for (tier, settings) in &tiers {
            if let Some(value) = settings.get("skillOverrides").and_then(|map| map.get(&skill.name)).and_then(Value::as_str) {
                set = Some((value.to_string(), tier.as_str()));
            }
        }
        let held = set.as_ref().and_then(|(_, tier)| match *tier {
            "policySettings" => Some("policy"),
            "flagSettings" => Some("flag"),
            _ => None,
        });
        let reserved = skill.name.chars().any(|ch| matches!(ch, '.' | '#' | '[' | ']' | '/'));
        let lock = held.or_else(|| reserved.then_some("reserved-name")).or_else(|| skill.disable_model_invocation.then_some("author"));
        let value = set.map(|(value, _)| value).filter(|value| SKILL_STATES.contains(&value.as_str())).unwrap_or_else(|| "on".into());
        let value = if lock == Some("author") && value != "off" { "user-invocable-only".to_string() } else { value };
        let source = match skill.source {
            SkillSource::Synced => "claude.ai sync",
            SkillSource::Project => "project",
            SkillSource::Plugin => "plugin",
            _ => source_label("userSettings"),
        };
        let text = [Some(skill.name.as_str()), Some(skill.description.as_str()).filter(|text| !text.is_empty()), skill.when_to_use.as_deref()]
            .into_iter().flatten().collect::<Vec<_>>().join(" ");
        let used = usage.get(&skill.name).map(|entry| {
            let count = entry.get("usageCount").and_then(Value::as_i64).unwrap_or(0);
            let at = entry.get("lastUsedAt").and_then(Value::as_i64).unwrap_or(now);
            (count, (now - at).div_euclid(86_400_000).max(0))
        });
        SkillRow {
            display_name: skill.display_name.clone().filter(|shown| shown != &skill.name),
            description: skill.description.clone(),
            when_to_use: skill.when_to_use.clone(),
            source,
            state: value,
            lock,
            tokens: text.len().div_ceil(per.max(1)).max(1),
            usage: used,
            root: skill.path.as_ref().and_then(|path| path.parent()).map(|root| root.display().to_string()),
            name: skill.name,
        }
    }).collect()
}

impl SkillRow {
    fn next_state(&self) -> &'static str {
        match self.lock {
            Some("policy" | "flag" | "reserved-name") => SKILL_STATES.iter().copied().find(|state| *state == self.state).unwrap_or("on"),
            Some("author") => if self.state == "off" { "user-invocable-only" } else { "off" },
            _ => {
                let at = SKILL_STATES.iter().position(|state| *state == self.state).unwrap_or(0);
                SKILL_STATES[(at + 1) % SKILL_STATES.len()]
            }
        }
    }
}

fn save_skill_state(skill: &SkillRow, state: &str) {
    let Ok(cwd) = std::env::current_dir() else { return };
    let overrides = |tier: &str| crate::config::settings_sources().into_iter()
        .find(|(name, _)| name == tier)
        .and_then(|(_, settings)| settings.get("skillOverrides").and_then(|map| map.get(&skill.name)).and_then(Value::as_str).map(str::to_string));
    let elsewhere = overrides("projectSettings").or_else(|| overrides("userSettings"));
    let default = if skill.lock == Some("author") {
        if elsewhere.as_deref() == Some("off") { "off".to_string() } else { "user-invocable-only".into() }
    } else {
        elsewhere.unwrap_or_else(|| "on".into())
    };
    let value = (state != default).then(|| Value::String(state.to_string()));
    crate::config::set_local_path(&cwd, &["skillOverrides", &skill.name], value);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct FailedPlugin {
    pub id: String,
    pub name: String,
    pub marketplace: String,
    pub scope: String,
    pub errors: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct FlaggedPlugin {
    pub id: String,
    pub name: String,
    pub marketplace: String,
    pub at: String,
}

pub(super) fn flagged_plugins() -> Vec<FlaggedPlugin> {
    crate::plugin_market::flagged_plugins().into_iter().map(|(id, at)| {
        let (name, marketplace) = id.split_once('@').map_or((id.clone(), "unknown".to_string()), |(name, market)| (name.to_string(), market.to_string()));
        FlaggedPlugin { name: if name.is_empty() { id.clone() } else { name }, id, marketplace, at }
    }).collect()
}

fn enabling_scope(id: &str) -> String {
    let mut scope = None;
    for (tier, settings) in crate::config::settings_sources() {
        let Some(on) = settings.get("enabledPlugins").and_then(|plugins| plugins.get(id)).and_then(Value::as_bool) else { continue };
        let named = match tier.as_str() {
            "policySettings" => "managed",
            "projectSettings" => "project",
            "localSettings" => "local",
            "flagSettings" => "user",
            _ => "user",
        };
        scope = on.then(|| named.to_string());
    }
    scope.unwrap_or_else(|| "user".into())
}

pub(super) fn failed_plugins(cwd: &Path, flagged: &[FlaggedPlugin]) -> Vec<FailedPlugin> {
    let mut grouped: Vec<(String, String, Vec<String>)> = Vec::new();
    for issue in crate::skills::skills_dir_lane(cwd).errors {
        let orphan = issue.detail.get("orphan") == Some(&Value::Bool(true));
        let key = if orphan { format!("orphan:{}", issue.source) } else { issue.source.clone() };
        match grouped.iter_mut().find(|(at, _, _)| *at == key) {
            Some((_, _, errors)) => errors.push(issue.message),
            None => grouped.push((key, issue.source, vec![issue.message])),
        }
    }
    grouped.into_iter().filter(|(_, source, _)| !flagged.iter().any(|flag| &flag.id == source)).map(|(id, source, errors)| {
        let (name, marketplace) = source.rsplit_once('@').map_or((source.clone(), "unknown".to_string()), |(name, market)| (name.to_string(), market.to_string()));
        FailedPlugin { scope: enabling_scope(&source), id, name, marketplace, errors }
    }).collect()
}

pub(super) fn install_errors(installed: &[crate::plugin_market::InstalledPlugin]) -> BTreeMap<String, Vec<String>> {
    let cwd = std::env::current_dir().unwrap_or_default();
    installed.iter()
        .map(|plugin| (plugin.id.clone(), crate::plugin_market::app_state::messages_of(&cwd, &plugin.id, &plugin.name)))
        .filter(|(_, errors)| !errors.is_empty())
        .collect()
}

fn scope_label(scope: &str) -> String {
    match scope {
        "flagged" => "Flagged".into(),
        "project" => "Project".into(),
        "local" => "Local".into(),
        "user" => "User".into(),
        "enterprise" => "Enterprise".into(),
        "managed" => "Managed".into(),
        "builtin" | "dynamic" => "Built-in".into(),
        "skills" => "Skills".into(),
        other => other.to_string(),
    }
}

fn scope_rank(scope: &str) -> i8 {
    match scope {
        "flagged" => -1,
        "project" => 0,
        "local" => 1,
        "user" => 2,
        "enterprise" => 3,
        "managed" => 4,
        "dynamic" => 5,
        "builtin" => 6,
        "skills" => 7,
        _ => 99,
    }
}

impl Plugin {
    fn ordered(&self) -> (Vec<Entry>, HashMap<&str, usize>) {
        #[derive(Default)]
        struct Scope {
            plugins: Vec<(String, Entry)>,
            servers: Vec<usize>,
        }

        let mcps = self.mcps.borrow();
        let mut children = HashMap::<&str, Vec<usize>>::new();
        let mut scopes = indexmap::IndexMap::<&str, Scope>::new();
        let mut parents = HashMap::<&str, usize>::new();
        let mut seen = HashSet::new();
        // The last record wins, but equal names keep their original order.
        let mut installs: Vec<_> = self.installed.iter().enumerate().rev().filter(|(_, plugin)| seen.insert(plugin.id.as_str())).collect();
        installs.reverse();
        for (index, plugin) in installs {
            scopes.entry(&plugin.scope).or_default().plugins.push((plugin.name.to_lowercase(), Entry::User(index)));
            let parent = parents.entry(&plugin.name).or_insert(index);
            if scope_rank(&plugin.scope) < scope_rank(&self.installed[*parent].scope) {
                *parent = index;
            }
        }
        for (index, server) in mcps.iter().enumerate() {
            if let Some(name) = server.plugin.as_deref() {
                children.entry(name).or_default().push(index);
            } else if self.builtin_parent(index).is_none() {
                scopes.entry(&server.scope).or_default().servers.push(index);
            }
        }
        for (index, failed) in self.failed.iter().enumerate() {
            scopes.entry(&failed.scope).or_default().plugins.push((failed.name.to_lowercase(), Entry::Failed(index)));
        }
        for (index, flagged) in self.flagged.iter().enumerate() {
            scopes.entry("flagged").or_default().plugins.push((flagged.name.to_lowercase(), Entry::Flagged(index)));
        }
        if !self.skills.is_empty() {
            scopes.entry("skills").or_default();
        }
        scopes.sort_by_key(|scope, _| scope_rank(scope));
        let mut out = Vec::new();
        for (name, mut scope) in scopes {
            scope.plugins.sort_by(|a, b| a.0.cmp(&b.0));
            for (_, entry) in scope.plugins {
                out.push(entry);
                if let Entry::User(index) = entry {
                    if self.entry_enabled(entry) {
                        if let Some(servers) = children.get(self.installed[index].name.as_str()) {
                            out.extend(servers.iter().map(|&at| Entry::Mcp(at, true)));
                        }
                    }
                }
            }
            scope.servers.sort_by_cached_key(|&at| mcps[at].shown.to_lowercase());
            out.extend(scope.servers.into_iter().map(|at| Entry::Mcp(at, false)));
            if name == "skills" {
                let mut skills: Vec<usize> = (0..self.skills.len()).collect();
                skills.sort_by_cached_key(|&at| self.skills[at].name.to_lowercase());
                out.extend(skills.into_iter().map(Entry::Skill));
            }
        }
        (out, parents)
    }

    fn mcp_parent(&self, index: usize, parents: &HashMap<&str, usize>) -> Option<usize> {
        let mcps = self.mcps.borrow();
        parents.get(mcps[index].plugin.as_deref()?).copied()
    }

    fn builtin_parent(&self, index: usize) -> Option<usize> {
        let owner = self.mcps.borrow().get(index)?.owner.clone()?;
        self.builtins.iter().position(|state| state.built.id() == owner && state.lock != Some(false))
    }

    fn mcp_parent_id(&self, index: usize, parents: &HashMap<&str, usize>) -> Option<String> {
        match self.mcp_parent(index, parents) {
            Some(parent) => Some(self.installed[parent].id.clone()),
            None => self.builtin_parent(index).map(|parent| self.builtins[parent].built.id()),
        }
    }

    fn builtin_group(&self) -> Vec<Entry> {
        let count = self.mcps.borrow().len();
        let mut out = Vec::new();
        for index in 0..self.builtins.len() {
            out.push(Entry::BuiltIn(index));
            out.extend((0..count).filter(|at| self.builtin_parent(*at) == Some(index)).map(|at| Entry::Mcp(at, true)));
        }
        out
    }

    pub(super) fn entry_id(&self, entry: Entry) -> String {
        match entry {
            Entry::User(index) => self.installed[index].id.clone(),
            Entry::BuiltIn(index) => self.builtins[index].built.id(),
            Entry::Mcp(index, _) => format!("mcp:{}", self.mcps.borrow()[index].name),
            Entry::Skill(index) => format!("skill:{}:{}", self.skills[index].source, self.skills[index].name),
            Entry::Failed(index) => self.failed[index].id.clone(),
            Entry::Flagged(index) => self.flagged[index].id.clone(),
        }
    }

    fn entry_scope(&self, entry: Entry, parents: &HashMap<&str, usize>) -> String {
        match entry {
            Entry::User(index) => self.installed[index].scope.clone(),
            Entry::BuiltIn(_) => "builtin".into(),
            Entry::Mcp(index, _) => match self.mcp_parent(index, parents) {
                Some(parent) => self.installed[parent].scope.clone(),
                None => self.mcps.borrow()[index].scope.clone(),
            },
            Entry::Skill(_) => "skills".into(),
            Entry::Failed(index) => self.failed[index].scope.clone(),
            Entry::Flagged(_) => "flagged".into(),
        }
    }

    fn entry_enabled(&self, entry: Entry) -> bool {
        match entry {
            Entry::Mcp(index, _) => return self.mcps.borrow()[index].status != "disabled",
            Entry::Skill(index) => return self.skills[index].state != "off",
            Entry::Failed(_) | Entry::Flagged(_) => return true,
            Entry::User(_) | Entry::BuiltIn(_) => {}
        }
        match (self.pending.get(&self.entry_id(entry)), entry) {
            (Some(will_enable), _) => !will_enable,
            (None, Entry::BuiltIn(index)) => self.builtins[index].enabled,
            (None, Entry::User(index)) => self.installed[index].enabled,
            (None, _) => unreachable!("answered above"),
        }
    }

    fn load_errors(&self, entry: Entry) -> usize {
        match entry {
            Entry::User(index) if self.entry_enabled(entry) => self.install_errors.get(&self.installed[index].id).map_or(0, Vec::len),
            _ => 0,
        }
    }

    fn unused_days(&self, entry: Entry) -> Option<i64> {
        let Entry::User(index) = entry else { return None };
        if !self.search.query.is_empty() || !self.entry_enabled(entry) || self.attention(entry) || self.favorites.contains(&self.installed[index].id) {
            return None;
        }
        self.disused.get(&self.installed[index].id).copied()
    }

    fn changed_builtin(&self, index: usize) -> bool {
        let state = &self.builtins[index];
        if state.lock.is_some() {
            return false;
        }
        let shown = match self.pending.get(&state.built.id()) {
            Some(will_enable) => *will_enable,
            None => state.enabled,
        };
        shown != state.built.default_enabled
    }

    fn entry_matches(&self, entry: Entry, query: &str) -> bool {
        let has = |text: &str| text.to_lowercase().contains(query);
        match entry {
            Entry::User(index) => {
                let plugin = &self.installed[index];
                has(&plugin.name) || has(&plugin.description)
            }
            Entry::BuiltIn(index) => {
                let built = self.builtins[index].built;
                has(built.name) || has(built.display_name) || has(built.description) || has(&built.id()) || has(built.summary)
            }
            Entry::Mcp(index, _) => has(&self.mcps.borrow()[index].shown),
            Entry::Skill(index) => {
                let skill = &self.skills[index];
                has(&skill.name) || skill.display_name.as_deref().is_some_and(has) || has(&skill.description)
            }
            Entry::Failed(index) => has(&self.failed[index].name),
            Entry::Flagged(index) => has(&self.flagged[index].name),
        }
    }

    fn attention(&self, entry: Entry) -> bool {
        match entry {
            Entry::Mcp(index, _) => self.mcps.borrow()[index].needs_attention(),
            Entry::User(_) => self.load_errors(entry) > 0,
            Entry::Failed(_) | Entry::Flagged(_) => true,
            Entry::BuiltIn(_) | Entry::Skill(_) => false,
        }
    }

    fn unused_connector(&self, entry: Entry) -> bool {
        matches!(entry, Entry::Mcp(index, _) if self.mcps.borrow()[index].unused_connector())
    }

    fn hoisted(&self, rows: &[Row]) -> usize {
        let mcps = self.mcps.borrow();
        let mut attention = Vec::new();
        let mut inside = false;
        for row in rows {
            match row {
                Row::Attention(_) => inside = true,
                Row::Spacer => inside = false,
                Row::Item(entry) if inside => attention.push(*entry),
                _ => {}
            }
        }
        let signing = attention.iter().all(|entry| matches!(entry, Entry::Mcp(index, _) if mcps[*index].status == "needs-auth"));
        if signing { attention.len() } else { 0 }
    }

    pub(super) fn installed_list(&self) -> Vec<Row> {
        let (items, parents) = self.ordered();
        let group = self.builtin_group();
        let mut rows = Vec::new();
        let query = self.search.query.to_lowercase();
        if !query.is_empty() {
            rows.extend(items.iter().filter(|entry| self.entry_matches(**entry, &query)).map(|entry| Row::Item(*entry)));
            let matched: Vec<Entry> = group.iter().copied().filter(|entry| self.entry_matches(*entry, &query)).collect();
            if !matched.is_empty() {
                if !rows.is_empty() {
                    rows.push(Row::Spacer);
                }
                rows.push(Row::Heading(scope_label("builtin")));
            }
            rows.extend(matched.into_iter().map(Row::Item));
            return rows;
        }
        let builtins: Vec<Entry> = (0..self.builtins.len()).map(Entry::BuiltIn).collect();
        let split = items.iter().position(|entry| scope_rank(&self.entry_scope(*entry, &parents)) > scope_rank("builtin")).unwrap_or(items.len());
        let all = || items[..split].iter().chain(&group).chain(&items[split..]);
        let mut last: Option<(&'static str, String, Entry)> = None;
        let place = |rows: &mut Vec<Row>, last: &mut Option<(&'static str, String, Entry)>, section: &'static str, entry: Entry| {
            let scope = self.entry_scope(entry, &parents);
            let opens = last.as_ref().is_none_or(|(at, _, _)| *at != section);
            if opens {
                if !rows.is_empty() && !matches!(rows.last(), Some(Row::Disabled(..))) {
                    rows.push(Row::Spacer);
                }
                match section {
                    "attention" => rows.push(Row::Attention(0)),
                    "favorites" => rows.push(Row::Heading("Favorites".into())),
                    "disused" => rows.push(Row::Heading("Not used recently".into())),
                    "changed-builtins" => rows.push(Row::Heading("Built-in, changed by you".into())),
                    _ => {}
                }
            }
            if matches!(section, "main" | "disabled") && (opens || last.as_ref().is_some_and(|(_, at, _)| *at != scope)) {
                if !opens {
                    rows.push(Row::Spacer);
                }
                rows.push(Row::Heading(scope_label(&scope)));
            }
            let entry = match entry {
                Entry::Mcp(index, true) => {
                    let parent = self.mcp_parent_id(index, &parents);
                    let follows = !opens && parent.is_some() && match last.as_ref().map(|(_, _, prior)| *prior) {
                        Some(prior @ (Entry::User(_) | Entry::BuiltIn(_))) => Some(self.entry_id(prior)) == parent,
                        Some(Entry::Mcp(prior, true)) => self.mcp_parent_id(prior, &parents) == parent,
                        _ => false,
                    };
                    Entry::Mcp(index, follows)
                }
                other => other,
            };
            rows.push(Row::Item(entry));
            *last = Some((section, scope, entry));
        };
        let mut placed = HashSet::new();
        let mut favored = HashSet::new();
        for entry in all() {
            if self.attention(*entry) {
                place(&mut rows, &mut last, "attention", *entry);
                placed.insert(self.entry_id(*entry));
            }
        }
        for entry in all() {
            let id = self.entry_id(*entry);
            if self.favorites.contains(&id) && !placed.contains(&id) {
                place(&mut rows, &mut last, "favorites", *entry);
                favored.insert(id.clone());
                placed.insert(id);
            }
        }
        for entry in all() {
            let id = self.entry_id(*entry);
            if matches!(entry, Entry::User(_)) && self.entry_enabled(*entry) && self.disused.contains_key(&id) && !placed.contains(&id) {
                place(&mut rows, &mut last, "disused", *entry);
                placed.insert(id);
            }
        }
        let tucked = |entry: Entry| (!self.entry_enabled(entry) || self.unused_connector(entry)) && !self.kept.contains(&self.entry_id(entry));
        for entry in &items {
            if !tucked(*entry) && !placed.contains(&self.entry_id(*entry)) {
                place(&mut rows, &mut last, "main", *entry);
            }
        }
        for entry in &builtins {
            let Entry::BuiltIn(index) = entry else { continue };
            let id = self.entry_id(*entry);
            if (self.changed_builtin(*index) || self.kept.contains(&id)) && !placed.contains(&id) {
                place(&mut rows, &mut last, "changed-builtins", *entry);
                placed.insert(id);
            }
        }
        if !builtins.is_empty() {
            let after_changed = matches!(rows.last(), Some(Row::Item(Entry::BuiltIn(_))))
                && last.as_ref().is_some_and(|(section, _, _)| *section == "changed-builtins");
            if !rows.is_empty() && !after_changed {
                rows.push(Row::Spacer);
            }
            rows.push(Row::AllBuiltins(builtins.len()));
        }
        let disabled: Vec<Entry> =
            items.iter().copied().filter(|entry| tucked(*entry) && !favored.contains(&self.entry_id(*entry))).collect();
        if !disabled.is_empty() {
            if !rows.is_empty() {
                rows.push(Row::Spacer);
            }
            let off = disabled.iter().filter(|entry| !self.entry_enabled(**entry)).count();
            let unused = disabled.iter().filter(|entry| self.unused_connector(**entry)).count();
            rows.push(Row::Disabled(off, unused));
            if self.show_disabled {
                if let Some(prior) = last.as_mut() {
                    prior.0 = "disabled-header";
                }
                for entry in disabled {
                    place(&mut rows, &mut last, "disabled", entry);
                }
            }
        }
        let hoisted = self.hoisted(&rows);
        for row in &mut rows {
            if let Row::Attention(count) = row {
                *count = hoisted;
            }
        }
        rows
    }

    pub(super) fn builtin_list(&self) -> Vec<Row> {
        let query = self.search.query.to_lowercase();
        let group = self.builtin_group();
        let matched: HashSet<usize> = group.iter()
            .filter(|entry| query.is_empty() || self.entry_matches(**entry, &query))
            .filter_map(|entry| match entry {
                Entry::BuiltIn(index) => Some(*index),
                Entry::Mcp(at, _) => self.builtin_parent(*at),
                _ => None,
            })
            .collect();
        let mut rows = Vec::new();
        for category in Category::ALL {
            let shown: Vec<Entry> = group.iter().copied().filter(|entry| {
                let parent = match entry {
                    Entry::BuiltIn(index) => Some(*index),
                    Entry::Mcp(at, _) => self.builtin_parent(*at),
                    _ => None,
                };
                parent.is_some_and(|parent| self.builtins[parent].built.category == category && matched.contains(&parent))
            }).collect();
            if shown.is_empty() {
                continue;
            }
            if !rows.is_empty() {
                rows.push(Row::Spacer);
            }
            rows.push(Row::Heading(category.label().into()));
            rows.extend(shown.into_iter().map(Row::Item));
        }
        rows
    }

    fn list_rows(&self) -> Vec<Row> {
        if self.tab == BUILTIN { self.builtin_list() } else { self.installed_list() }
    }

    fn list_focus(&self) -> usize {
        if self.tab == BUILTIN { self.builtin_row } else { self.installed_row }
    }

    fn set_list_focus(&mut self, focus: usize) {
        if self.tab == BUILTIN {
            self.builtin_row = focus;
        } else {
            self.installed_row = focus;
        }
    }

    fn focused(&self, rows: &[Row]) -> (Vec<usize>, usize) {
        let focusable: Vec<usize> = rows.iter().enumerate().filter(|(_, row)| row.focusable()).map(|(at, _)| at).collect();
        let focus = self.list_focus().min(focusable.len().saturating_sub(1));
        (focusable, focus)
    }

    pub(super) fn reload_mcps(&self) {
        if self.live_mcps {
            *self.mcps.borrow_mut() = mcp_servers();
        }
    }

    pub(super) fn list_key(&mut self, key: KeyEvent, down: bool, up: bool) -> Option<super::Outcome> {
        self.reload_mcps();
        let rows = self.list_rows();
        let (focusable, focus) = self.focused(&rows);
        let row = focusable.get(focus).map(|at| rows[*at].clone());
        if !self.search.focused {
            match key.code {
                KeyCode::Char(' ') => {
                    self.toggle_row(row);
                    return None;
                }
                KeyCode::Char('f') => {
                    if let Some(Row::Item(entry)) = row {
                        let id = self.entry_id(entry);
                        self.toggle_favorite(&id);
                    }
                    return None;
                }
                _ => {}
            }
        }
        match self.search.key(key, focus, focusable.len()) {
            SearchKey::Edited => {
                self.set_list_focus(0);
                self.list_scroll = Default::default();
                return None;
            }
            SearchKey::Kept => return None,
            SearchKey::Passed => {}
        }
        if down {
            self.set_list_focus((focus + 1).min(focusable.len().saturating_sub(1)));
        } else if matches!(key.code, KeyCode::Home | KeyCode::End) {
            self.set_list_focus(if key.code == KeyCode::Home { 0 } else { focusable.len().saturating_sub(1) });
        } else if matches!(key.code, KeyCode::PageDown | KeyCode::PageUp) {
            let target = self.list_scroll.page(focus, key.code == KeyCode::PageDown);
            self.set_list_focus(target);
        } else if up {
            self.set_list_focus(focus.saturating_sub(1));
        } else if key.code == KeyCode::Enter {
            match row {
                Some(Row::Item(Entry::User(index))) => {
                    self.kept.insert(self.installed[index].id.clone());
                    self.view = View::Installed(index, 0);
                    self.notice = None;
                }
                Some(Row::Item(Entry::BuiltIn(index))) => {
                    self.view = View::BuiltIn(index, 0);
                    self.notice = None;
                }
                Some(Row::Item(Entry::Mcp(index, _))) => {
                    self.error = None;
                    self.notice = None;
                    return Some(super::Outcome::OpenMcp(self.mcps.borrow()[index].name.clone()));
                }
                Some(Row::Item(entry @ (Entry::Skill(_) | Entry::Failed(_) | Entry::Flagged(_)))) => {
                    self.error = None;
                    self.notice = None;
                    self.view = View::Page(entry, 0);
                }
                Some(Row::AllBuiltins(_)) => self.open_tab(BUILTIN),
                Some(Row::Disabled(..)) => self.show_disabled = !self.show_disabled,
                _ => {}
            }
        }
        None
    }

    pub(super) fn open_tab(&mut self, tab: usize) {
        self.tab = tab;
        self.search = super::Search::default();
        self.list_scroll = Default::default();
        self.view = View::List;
        self.error = None;
        self.marks = super::markets::Marks::default();
        self.marked.clear();
    }

    fn toggle_row(&mut self, row: Option<Row>) {
        match row {
            Some(Row::Disabled(..)) => self.show_disabled = !self.show_disabled,
            Some(Row::Item(entry)) => self.toggle_entry(entry),
            _ => {}
        }
    }

    fn toggle_mcp(&mut self, index: usize) {
        let Some(server) = self.mcps.borrow().get(index).cloned() else { return };
        self.error = None;
        *self.mcp_error.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        let Ok(handle) = tokio::runtime::Handle::try_current() else { return };
        let failed = self.mcp_error.clone();
        let enable = server.status == "disabled";
        handle.spawn(async move {
            let name = server.name;
            let outcome = if enable {
                match crate::mcp::enable_server(&name).await {
                    Err(error) if error == format!("Failed to reconnect to {name}") => Ok(()),
                    other => other,
                }
            } else {
                crate::mcp::disable_server(&name).await;
                Ok(())
            };
            if let Err(error) = outcome {
                let verb = if enable { "enable" } else { "disable" };
                *failed.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(format!("Couldn't {verb} MCP server \"{}\": {error}", crate::tui::mcp_panel::display(&name)));
            }
        });
    }

    pub(super) fn toggle_entry(&mut self, entry: Entry) {
        match entry {
            Entry::Mcp(index, _) => return self.toggle_mcp(index),
            Entry::Skill(index) => return self.set_skill_state(index, None),
            Entry::Failed(_) | Entry::Flagged(_) => return,
            Entry::User(_) | Entry::BuiltIn(_) => {}
        }
        if let Entry::BuiltIn(index) = entry {
            if self.builtins[index].lock.is_some() {
                return;
            }
        }
        if let Entry::User(index) = entry {
            if !matches!(self.installed[index].scope.as_str(), "user" | "project" | "local") {
                return;
            }
        }
        let id = self.entry_id(entry);
        self.kept.insert(id.clone());
        self.error = None;
        match self.pending.get(&id).copied() {
            Some(will_enable) => match crate::plugin_market::panel_toggle(&id, !will_enable) {
                Ok(()) => {
                    self.pending.remove(&id);
                    self.grant_notices.remove(&id);
                }
                Err(message) => self.error = Some(message),
            },
            None => {
                let enable = !self.entry_enabled(entry);
                match crate::plugin_market::panel_toggle(&id, enable) {
                    Ok(()) => {
                        if matches!(entry, Entry::User(_)) {
                            self.set_grant_notice(&id, enable);
                        }
                        self.pending.insert(id, enable);
                        self.mark_changed(true);
                    }
                    Err(message) => self.error = Some(format!("Couldn't turn the plugin on or off: {message}")),
                }
            }
        }
    }

    pub(super) fn toggle_favorite(&mut self, id: &str) {
        if !self.favorites.shift_remove(id) {
            self.favorites.insert(id.to_string());
        }
        crate::config::set_global_setting("favoritePlugins", serde_json::json!(self.favorites));
    }

    fn mcp_item(&self, index: usize, child: bool) -> Item {
        let server = &self.mcps.borrow()[index];
        let mut details = Vec::new();
        if server.dropped > 0 {
            details.push(format!("{} {} left out", server.dropped, if server.dropped == 1 { "tool" } else { "tools" }));
        }
        if server.managed && server.scope == "claudeai" {
            details.push("managed".into());
        }
        if !child {
            if let Some(plugin) = &server.plugin {
                details.push(format!("from {plugin}"));
            } else if let Some(parent) = self.builtin_parent(index) {
                details.push(format!("from {}", self.builtins[parent].built.display_name));
            }
        }
        let (glyph, tone, status) = match server.status.as_str() {
            "connected" => ("\u{2714}", Tone::Success, None),
            "disabled" => ("\u{25ef}", Tone::Inactive, Some("off".to_string())),
            "needs-auth" => ("\u{26a0}", Tone::Warning, Some(kb::hint("select:accept", "Select", "Enter", "auth"))),
            "unconfigured" => ("\u{25ef}", Tone::Inactive, Some("not configured".to_string())),
            "failed" => ("\u{2718}", Tone::Error, Some("failed".to_string())),
            _ => ("\u{2026}", Tone::Inactive, Some("connecting\u{2026}".to_string())),
        };
        Item { glyph, tone, name: server.shown.clone(), status, details, kind: "MCP", child }
    }

    fn skill_item(&self, index: usize) -> Item {
        let skill = &self.skills[index];
        let (glyph, tone, label) = match skill.state.as_str() {
            "name-only" => ("\u{25cf}", Tone::Plain, "name-only"),
            "user-invocable-only" => ("\u{25ef}", Tone::Warning, "user-only"),
            "off" => ("\u{25ef}", Tone::Inactive, "off"),
            _ => ("\u{2714}", Tone::Success, "on"),
        };
        let shown = skill.state == "on" && skill.lock.is_none();
        let status = (!shown).then(|| format!("{}{label}", if skill.lock.is_some() { "\u{1f512} " } else { "" }));
        let mut details = vec![skill.source.to_string()];
        details.extend(skill.display_name.clone());
        details.push(format!("~{} tok", skill.tokens));
        details.push(match skill.usage {
            Some((count, 0)) => format!("{count}\u{d7} today"),
            Some((count, days)) => format!("{count}\u{d7} {days}d"),
            None => "never used".into(),
        });
        Item { glyph, tone, name: skill.name.clone(), status, details, kind: "Skill", child: false }
    }

    fn item(&self, entry: Entry, with_market: bool) -> Item {
        let plural = |count: usize, noun: &str| format!("{count} {noun}{}", if count == 1 { "" } else { "s" });
        match entry {
            Entry::Mcp(index, child) => return self.mcp_item(index, child),
            Entry::Skill(index) => return self.skill_item(index),
            Entry::Failed(index) => {
                let failed = &self.failed[index];
                let details = vec![plural(failed.errors.len(), "error"), failed.marketplace.clone()];
                return Item { glyph: "\u{2718}", tone: Tone::Error, name: failed.name.clone(), status: Some("couldn't load".into()), details, kind: "Plugin", child: false };
            }
            Entry::Flagged(index) => {
                let flagged = &self.flagged[index];
                return Item { glyph: "\u{26a0}", tone: Tone::Warning, name: flagged.name.clone(), status: Some("removed".into()), details: vec![flagged.marketplace.clone()], kind: "Plugin", child: false };
            }
            Entry::User(_) | Entry::BuiltIn(_) => {}
        }
        let enabled = self.entry_enabled(entry);
        let pending = self.pending.get(&self.entry_id(entry)).copied();
        let (name, mut details, lock, changed) = match entry {
            Entry::User(index) => {
                let plugin = &self.installed[index];
                let details = if with_market { vec![plugin.market.clone()] } else { Vec::new() };
                (plugin.name.clone(), details, None, false)
            }
            Entry::BuiltIn(index) => {
                let state = &self.builtins[index];
                let lock = state.lock.map(|on| if on { LOCK_ON } else { LOCK_OFF }.to_string());
                (state.built.display_name.to_string(), Vec::new(), lock, self.changed_builtin(index))
            }
            _ => unreachable!("drawn above"),
        };
        if let Some(lock) = &lock {
            details.insert(0, lock.clone());
        }
        if let Some(days) = self.unused_days(entry) {
            details.push(format!("not used in {}", plural(days.max(0) as usize, "day")));
        }
        if let Some(will_enable) = pending {
            let status = if will_enable { "will turn on" } else { "will turn off" };
            return Item { glyph: "\u{2192}", tone: Tone::Suggestion, name, status: Some(status.into()), details, kind: "Plugin", child: false };
        }
        let errors = self.load_errors(entry);
        if errors > 0 {
            return Item { glyph: "\u{2718}", tone: Tone::Error, name, status: Some(plural(errors, "error")), details, kind: "Plugin", child: false };
        }
        if !enabled {
            if changed {
                details.insert(0, "on by default".into());
            }
            let status = (lock.is_none()).then(|| "off".to_string());
            return Item { glyph: "\u{25ef}", tone: Tone::Inactive, name, status, details, kind: "Plugin", child: false };
        }
        if changed {
            details.insert(0, "off by default".into());
        }
        Item { glyph: "\u{2714}", tone: Tone::Success, name, status: changed.then(|| "on".to_string()), details, kind: "Plugin", child: false }
    }

    fn set_skill_state(&mut self, index: usize, state: Option<&str>) {
        let Some(skill) = self.skills.get(index).cloned() else { return };
        let state = state.unwrap_or_else(|| skill.next_state());
        if state == skill.state {
            return;
        }
        save_skill_state(&skill, state);
        self.kept.insert(self.entry_id(Entry::Skill(index)));
        self.skills[index].state = state.to_string();
    }

    pub(super) fn list_lines(&self, out: &mut Vec<Line<'static>>, width: usize, fullscreen: bool, height: usize, theme: &Theme) {
        self.reload_mcps();
        let dim = theme.dim_style();
        let inner = width.saturating_sub(4).max(1);
        let builtin_tab = self.tab == BUILTIN;
        if !builtin_tab && !self.flagged.is_empty() && !self.flagged_seen.replace(true) {
            let ids: Vec<String> = self.flagged.iter().map(|flagged| flagged.id.clone()).collect();
            crate::plugin_market::mark_flagged_seen(&ids);
        }
        let close_only = |out: &mut Vec<Line<'static>>| {
            out.push(Line::default());
            let hints = vec![(Kind::Switch, "\u{2190}/\u{2192} to switch".to_string()), (Kind::Escape, super::close_hint())];
            wrapped(out, "  ", &self.hint_line(hints, inner), inner, dim);
        };
        if builtin_tab && self.builtins.is_empty() {
            out.push(Line::from(vec![Span::raw("  "), Span::styled("No built-in plugins in this session", dim)]));
            return close_only(out);
        }
        if !builtin_tab && self.builtins.is_empty() && self.installed.is_empty() && self.skills.is_empty()
            && self.failed.is_empty() && self.flagged.is_empty() && self.mcps.borrow().iter().all(|server| server.plugin.is_some()) {
            if let Some(notice) = &self.notice {
                out.push(Line::from(vec![Span::raw("  "), Span::styled(notice.clone(), Style::default().fg(theme.success))]));
                out.push(Line::default());
            }
            for text in self.warnings() {
                warning_block(out, text, inner, theme);
                out.push(Line::default());
            }
            out.push(Line::from(vec![Span::raw("  "), Span::styled("No plugins or MCP servers yet", dim)]));
            out.push(Line::from(vec![Span::raw("  "), Span::styled("Install one from the Discover tab.", dim)]));
            return close_only(out);
        }
        let things = if builtin_tab { "built-in plugins" } else { "installed items" };
        out.push(lists::search_line(&self.search.query, self.search.cursor, self.search.focused, &format!("Search {things}\u{2026}"), theme));
        out.push(Line::default());
        if let Some(notice) = self.notice.as_ref().filter(|_| !builtin_tab) {
            wrapped(out, "  ", notice, inner, Style::default().fg(theme.success));
            out.push(Line::default());
        }
        for text in self.warnings().filter(|_| !builtin_tab) {
            warning_block(out, text, inner, theme);
            out.push(Line::default());
        }
        let failed = self.mcp_error.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        if let Some(message) = self.error.as_ref().or(failed.as_ref()) {
            wrapped(out, "  ", message, inner, Style::default().fg(theme.error));
            out.push(Line::default());
        }
        let rows = self.list_rows();
        let (focusable, focus) = self.focused(&rows);
        if focusable.is_empty() {
            let text = format!("No {things} match \"{}\"", self.search.query);
            out.push(Line::from(vec![Span::raw("  "), Span::styled(text, dim)]));
        }
        let mut items: Vec<Item> = rows.iter().filter_map(|row| match row {
            Row::Item(entry) => Some(self.item(*entry, !builtin_tab)),
            _ => None,
        }).collect();
        let name = lists::name_width(items.iter().map(|item| bun_width::width(&item.name) + usize::from(item.child) * 2), width);
        let summary = builtin_tab.then(|| {
            let lock = self.builtins.iter().filter_map(|state| state.lock).map(|on| bun_width::width(if on { LOCK_ON } else { LOCK_OFF })).max().unwrap_or(0);
            lists::summary_width(self.builtins.iter().map(|state| state.built.summary), lock, width.saturating_sub(name))
        });
        let columns = Columns { name, summary };
        let focus_line = focusable.get(focus).copied().unwrap_or(0);
        let visible = lists::visible_rows(height, out.len(), fullscreen);
        let overflow = rows.len() > visible;
        let span = if overflow { visible.saturating_sub(2).max(1) } else { visible };
        let markers = usize::from(overflow && span + 2 == visible);
        let headings = rows.iter().enumerate().filter(|(_, row)| !row.focusable()).map(|(at, _)| at).collect();
        let lines = option_list::Lines::new(rows.len(), span, markers, headings, (0..rows.len()).collect());
        let scroll = &self.list_scroll;
        let frame = scroll.frame(lines, focusable.clone(), focus, (markers > 0).then_some(visible.max(1)), markers > 0);
        let (start, end) = (frame.start, frame.end);
        let (above, below) = (frame.above, frame.below);
        let bar = scroll.bar().filter(|_| hit::tracking());
        // `to` keeps a gap and the bar's column beside the rows.
        let width = if bar.is_some() { width.saturating_sub(2) } else { width };
        let mut window = Vec::new();
        if above > 0 {
            window.push(lists::more_line(true, above, scroll, theme));
        }
        let focused_row = !self.search.focused;
        let hoisted = rows.iter().find_map(|row| if let Row::Attention(count) = row { Some(*count) } else { None }).unwrap_or(0);
        let mut in_attention = rows[..start].iter().rev().find_map(|row| match row {
            Row::Attention(_) => Some(true),
            Row::Spacer => Some(false),
            _ => None,
        }).unwrap_or(false);
        let mut item_index = rows[..start].iter().filter(|row| matches!(row, Row::Item(_))).count();
        let mut option_index = above;
        for (at, row) in rows.iter().enumerate().take(end).skip(start) {
            let first = window.len();
            let out = &mut window;
            let focused = focused_row && at == focus_line && !focusable.is_empty();
            match row {
                Row::Spacer => {
                    in_attention = false;
                    out.push(Line::default());
                }
                // A heading at the window's foot with more below draws blank.
                Row::Heading(_) | Row::Attention(_) if at + 1 == end && below > 0 && at > start => out.push(Line::default()),
                Row::Heading(label) => {
                    out.push(Line::from(vec![Span::raw("    "), Span::styled(label.clone(), Style::default().add_modifier(Modifier::BOLD))]))
                }
                Row::Attention(count) => {
                    in_attention = true;
                    let mut spans = vec![Span::raw("    "), Span::styled("Needs attention", Style::default().add_modifier(Modifier::BOLD))];
                    if *count > 0 {
                        spans.push(Span::styled(format!("  {count} to sign in \u{b7} {}", kb::hint("select:accept", "Select", "Enter", "auth")), dim));
                    }
                    out.push(lists::clip(spans, width.saturating_sub(1)));
                }
                Row::Item(entry) => {
                    let item = &mut items[item_index];
                    item_index += 1;
                    if hoisted > 0 && in_attention && !focused {
                        item.status = None;
                    }
                    let text = match entry {
                        Entry::BuiltIn(index) if builtin_tab => Some(self.builtins[*index].built.summary),
                        _ => None,
                    };
                    out.push(lists::item_line(item, text, focused, columns, width.saturating_sub(1), theme));
                }
                Row::AllBuiltins(count) => {
                    let noun = if *count == 1 { "plugin" } else { "plugins" };
                    out.push(label_line(&format!("All {count} built-in {noun} \u{2192}"), focused, theme));
                }
                Row::Disabled(off, unused) => {
                    let verb = if self.show_disabled { "Hide" } else { "Show" };
                    let parts: Vec<String> = [
                        (*off > 0).then(|| format!("disabled ({off})")),
                        (*unused > 0).then(|| format!("unused claude.ai connectors ({unused})")),
                    ].into_iter().flatten().collect();
                    out.push(label_line(&format!("{verb} {}", parts.join(" \u{b7} ")), focused, theme));
                }
            }
            let target = if row.focusable() && !self.search.focused {
                let index = option_index;
                option_index += 1;
                hit::Target::list_option("plugin", scroll, index, hit::presses(KeyCode::Enter, 1))
            } else {
                hit::Target::area(scroll)
            };
            hit::tag_rows(&mut window[first..], &target, 0, width.saturating_sub(1));
        }
        for _ in 0..frame.spare {
            window.push(Line::default());
        }
        if below > 0 {
            window.push(lists::more_line(false, below, scroll, theme));
        }
        if let Some(bar) = bar {
            option_list::attach_bar(&mut window, width, &bar, scroll, theme);
        }
        out.extend(window);
        out.push(Line::default());
        let row = focusable.get(focus).map(|at| &rows[*at]);
        let item = match row {
            Some(Row::Item(entry)) => Some(*entry),
            _ => None,
        };
        let mut hints = Vec::new();
        if self.search.focused {
            hints.push((Kind::Enter, super::pick("select")));
            hints.push((Kind::Escape, super::close_hint()));
        } else {
            hints.push((Kind::Move, lists::navigate(!focusable.is_empty(), focus + 1 < focusable.len())));
            hints.push((Kind::Switch, "\u{2190}/\u{2192} to switch".to_string()));
            let lockable = matches!(item, Some(Entry::BuiltIn(index)) if self.builtins[index].lock.is_some());
            if matches!(row, Some(Row::Item(_) | Row::Disabled(..))) && !lockable {
                hints.push((Kind::Toggle, kb::hint("plugin:toggle", "Plugin", "Space", "toggle")));
            }
            if let Some(entry) = item {
                let verb = if builtin_tab && self.favorites.contains(&self.entry_id(entry)) { "unfavorite" } else { "favorite" };
                hints.push((Kind::Letter, kb::hint("plugin:favorite", "Plugin", "f", verb)));
            }
            hints.push((Kind::Letter, "/ to search".to_string()));
            if !focusable.is_empty() {
                hints.push((Kind::Enter, kb::hint("select:accept", "Select", "Enter", "select")));
            }
            hints.push((Kind::Escape, super::close_hint()));
        }
        wrapped(out, "  ", &self.hint_line(hints, inner), inner, dim);
    }

    fn builtin_actions(&self, index: usize) -> Vec<&'static str> {
        let state = &self.builtins[index];
        let mut actions = Vec::new();
        if state.lock.is_none() {
            actions.push(if self.entry_enabled(Entry::BuiltIn(index)) { "Disable plugin" } else { "Enable plugin" });
        }
        actions.push(if self.favorites.contains(&state.built.id()) { "Remove from favorites" } else { "Add to favorites" });
        actions
    }

    pub(super) fn builtin_detail_key(&mut self, index: usize, choice: usize, key: KeyEvent, down: bool, up: bool) {
        let actions = self.builtin_actions(index);
        match key.code {
            KeyCode::Esc => {
                self.error = None;
                self.view = View::List;
            }
            _ if down => self.view = View::BuiltIn(index, (choice + 1).min(actions.len() - 1)),
            _ if up => self.view = View::BuiltIn(index, choice.saturating_sub(1)),
            KeyCode::Enter => match actions.get(choice).copied() {
                Some("Disable plugin" | "Enable plugin") => {
                    let turning_on = actions[choice] == "Enable plugin";
                    let id = self.builtins[index].built.id();
                    let before = self.pending.get(&id).copied();
                    self.toggle_entry(Entry::BuiltIn(index));
                    if self.error.is_none() && self.pending.get(&id).copied() != before {
                        let verb = if turning_on { "Turned on" } else { "Turned off" };
                        let name = self.builtins[index].built.display_name;
                        self.notice = Some(format!("\u{2714} {verb} {name}. {APPLIES}"));
                        self.view = View::List;
                    }
                }
                Some(_) => {
                    let id = self.builtins[index].built.id();
                    self.toggle_favorite(&id);
                }
                None => {}
            },
            _ => {}
        }
    }

    pub(super) fn builtin_detail_lines(&self, out: &mut Vec<Line<'static>>, index: usize, choice: usize, inner: usize, theme: &Theme) {
        let state = &self.builtins[index];
        let bold = Style::default().add_modifier(Modifier::BOLD);
        out.push(Line::from(vec![Span::raw("  "), Span::styled(state.built.display_name, bold)]));
        out.push(Line::default());
        wrapped(out, "  ", state.built.description, inner, Style::default());
        out.push(Line::default());
        super::menu(out, self.builtin_actions(index).into_iter(), choice, Style::default().fg(theme.suggestion));
        if let Some(message) = &self.error {
            out.push(Line::default());
            wrapped(out, "  ", message, inner, Style::default().fg(theme.error));
        }
        out.push(Line::default());
        let hints = vec![
            (Kind::Move, lists::navigate(choice > 0, choice + 1 < self.builtin_actions(index).len())),
            (Kind::Enter, kb::hint("select:accept", "Select", "Enter", "select")),
            (Kind::Escape, super::go_back()),
        ];
        wrapped(out, "  ", &self.hint_line(hints, inner), inner, theme.dim_style());
    }

    fn page_choices(&self, entry: Entry) -> Vec<&'static str> {
        match entry {
            Entry::Flagged(_) => vec!["Dismiss"],
            Entry::Skill(index) => {
                let skill = &self.skills[index];
                if matches!(skill.lock, Some("policy" | "flag" | "reserved-name")) {
                    return Vec::new();
                }
                let current = SKILL_STATES.iter().copied().find(|state| *state == skill.state).unwrap_or("on");
                std::iter::once(current).chain(SKILL_STATES.iter().copied().filter(|state| *state != current)).collect()
            }
            _ => Vec::new(),
        }
    }

    pub(super) fn page_key(&mut self, entry: Entry, choice: usize, key: KeyEvent, down: bool, up: bool) {
        let choices = self.page_choices(entry);
        let mut choice = choice;
        let key = if matches!(entry, Entry::Skill(_)) && !choices.is_empty() {
            match option_list::read_key(choices.len(), &self.reader, &mut choice, key) {
                Some(key) => key,
                None => return,
            }
        } else {
            key
        };
        match key.code {
            KeyCode::Esc => {
                self.error = None;
                self.view = View::List;
            }
            _ if down => self.view = View::Page(entry, (choice + 1).min(choices.len().saturating_sub(1))),
            _ if up => self.view = View::Page(entry, choice.saturating_sub(1)),
            KeyCode::Enter => match (entry, choices.get(choice).copied()) {
                (Entry::Flagged(index), Some(_)) => {
                    crate::plugin_market::dismiss_flagged(&self.flagged[index].id);
                    self.flagged.remove(index);
                    self.view = View::List;
                }
                (Entry::Skill(index), Some(state)) => {
                    let state = if self.skills[index].lock == Some("author") && state != "off" { "user-invocable-only" } else { state };
                    self.set_skill_state(index, Some(state));
                    self.view = View::Page(entry, 0);
                }
                _ => {}
            },
            _ => {}
        }
    }

    pub(super) fn page_lines(&self, out: &mut Vec<Line<'static>>, entry: Entry, choice: usize, inner: usize, theme: &Theme) {
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let dim = theme.dim_style();
        let field = |out: &mut Vec<Line<'static>>, label: &str, value: &str| wrapped(out, "  ", &format!("{label}: {value}"), inner, dim);
        let choices = self.page_choices(entry);
        match entry {
            Entry::Flagged(index) => {
                let flagged = &self.flagged[index];
                out.push(Line::from(vec![Span::raw("  "), Span::styled(flagged.name.clone(), bold)]));
                out.push(Line::default());
                let warning = Style::default().fg(theme.warning);
                out.push(Line::from(vec![Span::raw("  "), Span::styled("\u{26a0} Removed from its marketplace", warning)]));
                out.push(Line::default());
                field(out, "Marketplace", &flagged.marketplace);
                field(out, "Reason", "delisted");
                let date = chrono::DateTime::parse_from_rfc3339(&flagged.at)
                    .map(|at| at.with_timezone(&chrono::Local).format("%-m/%-d/%Y").to_string())
                    .unwrap_or_else(|_| "Invalid Date".into());
                field(out, "Flagged", &date);
            }
            Entry::Failed(index) => {
                let failed = &self.failed[index];
                out.push(Line::from(vec![Span::raw("  "), Span::styled(failed.name.clone(), bold)]));
                out.push(Line::default());
                let error = failed.errors.first().map_or("Couldn't load", String::as_str);
                wrapped(out, "  ", &format!("\u{2718} {error}"), inner, Style::default().fg(theme.error));
                out.push(Line::default());
                field(out, "Marketplace", &failed.marketplace);
                field(out, "Scope", &failed.scope);
                if failed.scope == "managed" {
                    wrapped(out, "  ", "Managed by your organization \u{2014} contact your admin", inner, dim);
                }
                let copy = match failed.marketplace.as_str() {
                    "inline" => Some("This --plugin-dir copy did not load (see above); nothing is running from it. Fix or drop the directory; edits take effect after /reload-plugins."),
                    "skills-dir" => Some("This skills-directory copy did not load (see above) \u{2014} fix, delete or rename the directory; edits take effect after /reload-plugins."),
                    "synced" => Some("This claude.ai copy did not load (see above) \u{2014} remove or rename the plugin on claude.ai to clear it."),
                    _ => None,
                };
                if let Some(copy) = copy {
                    wrapped(out, "  ", copy, inner, dim);
                }
            }
            Entry::Skill(index) => {
                let skill = &self.skills[index];
                let mut title = vec![Span::raw("  "), Span::styled(skill.name.clone(), bold)];
                if let Some(shown) = &skill.display_name {
                    title.push(Span::styled(format!(" {shown}"), dim));
                }
                out.push(Line::from(title));
                out.push(Line::default());
                if !skill.description.is_empty() {
                    wrapped(out, "  ", &skill.description, inner, Style::default());
                    out.push(Line::default());
                }
                if let Some(when) = &skill.when_to_use {
                    field(out, "When to use", when);
                }
                field(out, "Source", &format!("{} \u{b7} ~{} tokens", skill.source, skill.tokens));
                let usage = match skill.usage {
                    Some((count, 0)) => format!("{count}\u{d7} \u{b7} last used today"),
                    Some((count, days)) => format!("{count}\u{d7} \u{b7} last used {days}d ago"),
                    None => "never used".into(),
                };
                field(out, "Usage", &usage);
                if let Some(root) = &skill.root {
                    field(out, "Path", root);
                }
                match skill.lock {
                    Some(lock @ ("policy" | "flag")) => field(out, "State", &format!("{} (locked by {lock} settings)", skill.state)),
                    Some("reserved-name") => field(out, "State", &format!(
                        "{} (can't be changed here \u{2014} settings can't store an entry named {}; rename the skill's folder or command file to configure it)",
                        skill.state, skill.name,
                    )),
                    _ => {
                        out.push(Line::default());
                        let mut head = vec![Span::raw("  "), Span::styled("State:", bold)];
                        if skill.lock == Some("author") {
                            head.push(Span::styled(" (on/name-only locked by frontmatter disable-model-invocation)", dim));
                        }
                        out.push(Line::from(head));
                        let accent = Style::default().fg(theme.suggestion);
                        let locked = |state: &str| skill.lock == Some("author") && !matches!(state, "user-invocable-only" | "off");
                        let read = option_list::read_by_number(
                            || {
                                choices
                                    .iter()
                                    .map(|state| {
                                        let current = *state == skill.state;
                                        option_list::Row::Item(option_list::Item {
                                            icon: current.then(|| "\u{2714}".to_string()),
                                            icon_style: current.then(|| spoken(CURRENT)),
                                            label: state.to_string(),
                                            meta: if locked(*state) { vec!["locked".to_string()] } else { Vec::new() },
                                            description: None,
                                        })
                                    })
                                    .collect()
                            },
                            inner,
                            &self.reader,
                        );
                        let shown = if read.is_some() { 0 } else { choices.len() };
                        if let Some(read) = read {
                            out.extend(read.into_iter().map(|line| option_list::indent("  ", line)));
                        }
                        for (at, state) in choices.iter().enumerate().take(shown) {
                            let focused = at == choice;
                            let mut spans = vec![Span::raw("  "), if focused { Span::styled("\u{276f}", accent) } else { Span::raw(" ") }, Span::raw(" ")];
                            spans.push(Span::styled(state.to_string(), if focused { accent } else { Style::default() }));
                            if *state == skill.state {
                                spans.push(Span::raw(" "));
                                spans.push(Span::styled("\u{2714}", Style::default().fg(theme.success).patch(spoken(CURRENT))));
                            }
                            if skill.lock == Some("author") && !matches!(*state, "user-invocable-only" | "off") {
                                spans.push(Span::styled(" \u{b7} locked", dim));
                            }
                            let mut line = Line::from(spans);
                            hit::tag_rows(std::slice::from_mut(&mut line), &Self::state_click(choice, at), 2, inner);
                            out.push(line);
                        }
                    }
                }
            }
            Entry::User(_) | Entry::BuiltIn(_) | Entry::Mcp(..) => {}
        }
        if matches!(entry, Entry::Flagged(_)) {
            out.push(Line::default());
            super::menu(out, choices.iter().copied(), choice, Style::default().fg(theme.suggestion));
        }
        if let Some(message) = &self.error {
            out.push(Line::default());
            wrapped(out, "  ", message, inner, Style::default().fg(theme.error));
        }
        out.push(Line::default());
        let mut hints = Vec::new();
        if !choices.is_empty() {
            hints.push((Kind::Move, lists::navigate(choice > 0, choice + 1 < choices.len())));
            hints.push((Kind::Enter, kb::hint("select:accept", "Select", "Enter", "select")));
        }
        hints.push((Kind::Escape, super::go_back()));
        wrapped(out, "  ", &self.hint_line(hints, inner), inner, dim);
    }

    fn state_click(choice: usize, at: usize) -> hit::Target {
        let mut keys = if at >= choice { hit::presses(KeyCode::Down, at - choice) } else { hit::presses(KeyCode::Up, choice - at) };
        keys.extend(hit::presses(KeyCode::Enter, 1));
        hit::Target::option("plugin-skill-state", keys)
    }

    pub(super) fn error_rows(&self) -> Vec<ErrorRow> {
        let mut rows = Vec::new();
        let cwd = std::env::current_dir().unwrap_or_default();
        let mut named: BTreeSet<String> = BTreeSet::new();
        rows.extend(restart_rows(&crate::plugin_market::app_state::errors(&cwd)));
        for status in crate::plugin_market::reconcile::marketplace_status().into_iter().filter(|status| status.status == "failed") {
            named.insert(status.name.clone());
            let (action, guidance) = marketplace_error_action(&status.name, &cwd, true);
            rows.push(ErrorRow {
                label: status.name.clone(),
                message: status.error.unwrap_or_else(|| "Couldn't install".into()),
                guidance,
                advisory: false,
                action,
            });
        }
        for error in crate::plugin_market::app_state::errors(&cwd) {
            let text = |key: &str| error.get(key).and_then(Value::as_str);
            if !matches!(text("type"), Some("marketplace-load-failed" | "marketplace-blocked-by-policy")) || restart_clears(&error) {
                continue;
            }
            let Some(name) = text("marketplace").or(text("source")).map(str::to_string) else { continue };
            if !named.insert(name.clone()) {
                continue;
            }
            let (action, managed) = marketplace_error_action(&name, &cwd, false);
            rows.push(ErrorRow {
                label: name,
                message: text("message").unwrap_or_default().to_string(),
                guidance: managed.or_else(|| error_guidance(&error)),
                advisory: false,
                action,
            });
        }
        if let Some(message) = self.directory().and_then(|dir| dir.failure.as_ref()) {
            rows.push(ErrorRow {
                label: crate::claudeai_plugins::DIRECTORY_TITLE.into(),
                message: message.clone(),
                guidance: Some(DIRECTORY_GUIDANCE.into()),
                advisory: false,
                action: ErrorAction::Directory,
            });
        }
        if let Ok(cwd) = std::env::current_dir() {
            let mut seen = BTreeSet::new();
            for error in crate::plugin_market::app_state::errors(&cwd) {
                let text = |key: &str| error.get(key).and_then(Value::as_str);
                let kind = text("type").unwrap_or_default();
                if matches!(
                    kind,
                    "git-auth-failed"
                        | "git-timeout"
                        | "network-error"
                        | "marketplace-not-found"
                        | "marketplace-load-failed"
                        | "marketplace-blocked-by-policy"
                        | "engine-range-unsatisfied"
                        | "autoupdate-deferred-entry-helper"
                        | "autoupdate-disabled-by-policy"
                        | "autoupdate-blocked-by-engine-range"
                        | "autoupdate-blocked-by-pinner"
                ) {
                    continue;
                }
                let source = text("source").unwrap_or_default().to_string();
                let named = text("pluginId").or(text("plugin")).is_some() || source.find('@').is_some_and(|at| at > 0);
                if !named || !seen.insert(source.clone()) {
                    continue;
                }
                let version_gated = kind == "dependency-unsatisfied" && error.get("needsOtherClaudeCodeVersion") == Some(&Value::Bool(true));
                let action = match self.installed.iter().position(|plugin| plugin.id == source) {
                    Some(index) if !version_gated && source.contains('@') => ErrorAction::Uninstall(index),
                    Some(index) => ErrorAction::Installed(index),
                    None => ErrorAction::None,
                };
                rows.push(ErrorRow {
                    label: source.replacen('@', " @ ", 1),
                    message: text("message").unwrap_or_default().to_string(),
                    guidance: error_guidance(&error),
                    advisory: version_gated,
                    action,
                });
            }
        }
        if let Ok(cwd) = std::env::current_dir() {
            for (id, miss) in crate::plugin_market::compatible::engine_misses(&cwd) {
                rows.push(ErrorRow {
                    label: id.replacen('@', " @ ", 1),
                    message: format!("Not loaded: {}", miss.text()),
                    guidance: Some(format!("{}. The plugin stays installed and loads again when the version fits", miss.hint())),
                    advisory: true,
                    action: ErrorAction::None,
                });
            }
        }
        for held in crate::plugin_market::autoupdate::engine_held() {
            rows.push(ErrorRow {
                label: held.id.replacen('@', " @ ", 1),
                message: crate::plugin_market::compatible::held_message(held.held_at.as_deref(), &held.hold),
                guidance: Some(held.hold.miss.hint().into()),
                advisory: true,
                action: ErrorAction::None,
            });
        }
        for held in crate::plugin_market::autoupdate::pinner_held() {
            let unblock = held.disabled_pinners.first().or(held.blocked_by.first()).map(|pinner| {
                let off = if held.disabled_pinners.is_empty() { "" } else { " (it is currently disabled)" };
                format!("Update or uninstall \"{}\" to unblock{off}", crate::plugin_market::display_text(pinner, 200))
            });
            rows.push(ErrorRow { label: held.id.replacen('@', " @ ", 1), message: held.message(), guidance: unblock, advisory: false, action: ErrorAction::None });
        }
        let mut seen = BTreeSet::new();
        for warning in crate::mcp::plugin_load_warnings() {
            let label = warning.plugin_source.clone().unwrap_or_else(|| warning.source.clone());
            if !seen.insert(label.clone()) {
                continue;
            }
            rows.push(ErrorRow {
                label: label.replacen('@', " @ ", 1),
                message: warning.message(),
                guidance: Some(warning.guidance()),
                advisory: true,
                action: ErrorAction::None,
            });
        }
        if let Ok(cwd) = std::env::current_dir() {
            for warning in crate::plugin_market::compatible::engine_warnings(&cwd) {
                let text = |key: &str| warning.get(key).and_then(serde_json::Value::as_str).unwrap_or_default().to_string();
                rows.push(ErrorRow {
                    label: text("plugin").replacen('@', " @ ", 1),
                    message: text("message"),
                    guidance: Some(crate::plugin_market::compatible::load_note_guidance(&text("type")).into()),
                    advisory: true,
                    action: ErrorAction::None,
                });
            }
        }
        if let Ok(cwd) = std::env::current_dir() {
            for (_, root, id) in crate::skills::installed_plugins_with_ids(&cwd) {
                let manifest = std::fs::read_to_string(root.join(".claude-plugin").join("plugin.json"))
                    .ok()
                    .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok());
                let Some(message) = manifest.as_ref().and_then(crate::plugin_list::manifest_field_note) else { continue };
                rows.push(ErrorRow {
                    label: id.replacen('@', " @ ", 1),
                    message,
                    guidance: Some(crate::plugin_list::MANIFEST_FIELD_GUIDANCE.into()),
                    advisory: true,
                    action: ErrorAction::None,
                });
            }
        }
        for left in crate::plugin_market::hook_names::left_out() {
            rows.push(ErrorRow {
                label: left.source.replacen('@', " @ ", 1),
                message: left.message(),
                guidance: Some(left.guidance()),
                advisory: true,
                action: ErrorAction::None,
            });
        }
        rows
    }

    pub(super) fn error_count() -> usize {
        crate::plugin_market::reconcile::marketplace_status().iter().filter(|status| status.status == "failed").count()
    }

    pub(super) fn errors_key(&mut self, down: bool, up: bool, enter: bool, expand: bool) {
        let rows = self.error_rows();
        let focus = self.error_row.min(rows.len().saturating_sub(1));
        if down {
            self.error_row = (focus + 1).min(rows.len().saturating_sub(1));
        } else if up {
            self.error_row = focus.saturating_sub(1);
        } else if expand {
            self.error_expanded = if self.error_expanded == Some(focus) { None } else { Some(focus) };
        } else if enter {
            match rows.get(focus).map(|row| row.action.clone()) {
                Some(ErrorAction::Directory) => {
                    self.open_tab(MARKETS);
                    self.market_row = 1;
                    self.view = View::Market(0, 0);
                }
                Some(ErrorAction::RemoveMarketplace(name)) => {
                    self.open_tab(MARKETS);
                    if let Some(index) = self.markets.iter().position(|market| market.name == name) {
                        self.view = View::ConfirmRemove { index, choice: 1, back: None };
                    }
                }
                Some(ErrorAction::RemoveExtra { name, scopes, keep }) => {
                    self.view = View::ErrorRemoveExtra { name, scopes, keep, choice: ERROR_UNINSTALL_CANCEL };
                }
                Some(ErrorAction::Installed(index)) => {
                    self.open_tab(INSTALLED);
                    self.view = View::Installed(index, 0);
                }
                Some(ErrorAction::Uninstall(index)) => {
                    let label = rows[focus].label.clone();
                    self.view = View::ErrorUninstall { index, label, choice: ERROR_UNINSTALL_CANCEL };
                }
                _ => {}
            }
        }
    }

    pub(super) fn error_remove_extra_key(&mut self, down: bool, up: bool, code: KeyCode) {
        let View::ErrorRemoveExtra { name, scopes, keep, choice } = &mut self.view else { return };
        match code {
            _ if down || up => *choice = if down { (*choice + 1).min(ERROR_REMOVE.len() - 1) } else { choice.saturating_sub(1) },
            KeyCode::Enter if *choice == 0 => {
                let (name, scopes, keep) = (name.clone(), scopes.clone(), *keep);
                self.view = View::List;
                let cwd = std::env::current_dir().unwrap_or_default();
                match crate::plugin_market::remove_extra_marketplace(&name, &scopes, keep, &cwd) {
                    Ok(()) => {
                        if !keep {
                            crate::plugin_market::app_state::remove_marketplace_errors(&name);
                        }
                        self.acted(removed_extra_notice(&name, &scopes, keep));
                    }
                    Err(error) => self.acted(format!("Couldn't remove \"{name}\": {error}")),
                }
            }
            KeyCode::Enter | KeyCode::Esc => self.view = View::List,
            _ => {}
        }
    }

    pub(super) fn error_remove_extra_lines(&self, name: &str, scopes: &[&'static str], keep: bool, choice: usize, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let inner = width.saturating_sub(4).max(1);
        let mut out = super::head(width, "Remove the entry?", theme.warning);
        out.push(Line::default());
        wrapped(&mut out, "  ", &remove_extra_question(name, scopes, keep), inner, Style::default());
        out.push(Line::default());
        super::menu(&mut out, ERROR_REMOVE.into_iter(), choice, Style::default().fg(theme.suggestion));
        out.push(Line::default());
        let guide = kb::confirm_guide();
        out.push(Line::from(Span::styled(format!("  {guide}"), theme.dim_style().add_modifier(Modifier::ITALIC))));
        out
    }

    pub(super) fn error_uninstall_key(&mut self, index: usize, choice: usize, down: bool, up: bool, code: KeyCode) {
        match code {
            _ if down || up => {
                if let View::ErrorUninstall { choice: at, .. } = &mut self.view {
                    *at = if down { (choice + 1).min(ERROR_UNINSTALL.len() - 1) } else { choice.saturating_sub(1) };
                }
            }
            KeyCode::Enter if choice == 0 => {
                self.open_tab(INSTALLED);
                self.view = View::Installed(index, 0);
                self.run(index, super::Action::Uninstall);
            }
            KeyCode::Enter | KeyCode::Esc => self.view = View::List,
            _ => {}
        }
    }

    pub(super) fn error_uninstall_lines(&self, label: &str, choice: usize, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let inner = width.saturating_sub(4).max(1);
        let mut out = super::head(width, &format!("Uninstall {label}?"), theme.warning);
        out.push(Line::default());
        wrapped(&mut out, "  ", "Uninstalling this plugin clears its error.", inner, Style::default());
        out.push(Line::default());
        super::menu(&mut out, ERROR_UNINSTALL.into_iter(), choice, Style::default().fg(theme.suggestion));
        out.push(Line::default());
        let guide = kb::confirm_guide();
        out.push(Line::from(Span::styled(format!("  {guide}"), theme.dim_style().add_modifier(Modifier::ITALIC))));
        out
    }

    pub(super) fn errors_lines(&self, out: &mut Vec<Line<'static>>, inner: usize, height: usize, theme: &Theme) {
        let dim = theme.dim_style();
        let accent = Style::default().fg(theme.suggestion);
        let rows = self.error_rows();
        if rows.is_empty() {
            out.push(Line::from(vec![Span::raw("  "), Span::styled("No plugin errors", dim)]));
        }
        let focus = self.error_row.min(rows.len().saturating_sub(1));
        let tone = |row: &ErrorRow| if row.advisory { ("\u{26a0}", Style::default().fg(theme.warning)) } else { ("\u{2718}", Style::default().fg(theme.error)) };
        let read = if rows.is_empty() { None } else { option_list::read_by_number(|| error_items(&rows), inner, &self.reader) };
        let reading = read.is_some();
        if let Some(read) = read {
            out.extend(read.into_iter().map(|line| option_list::indent("  ", line)));
        }
        for (at, row) in rows.iter().enumerate().take(if reading { 0 } else { rows.len() }) {
            let focused = at == focus;
            let (glyph, style) = tone(row);
            out.push(Line::from(vec![
                Span::raw("  "),
                if focused { Span::styled("\u{276f}", accent) } else { Span::raw(" ") },
                Span::raw(" "),
                Span::styled(glyph, style),
                Span::raw(" "),
                Span::styled(crate::tui::option_list::truncate(&row.label, inner.saturating_sub(4)), if focused { accent } else { Style::default() }),
            ]));
            if rows.len() > 1 {
                out.push(Line::from(vec![Span::raw("      "), Span::styled(crate::tui::option_list::truncate(&row.message, inner.saturating_sub(4)), dim)]));
            }
        }
        if let Some(row) = rows.get(focus).filter(|_| !reading) {
            out.push(Line::default());
            let (glyph, style) = tone(row);
            let shown = if rows.len() == 1 { 1 } else { (2 * rows.len()).min(ERROR_ROWS_SHOWN).min(height) };
            let max_lines = (self.error_expanded != Some(focus)).then(|| height.saturating_sub(shown + ERROR_DETAIL_RESERVE));
            let (headline, detail, hidden) = folded_message(&row.message, inner.saturating_sub(2).max(1), max_lines);
            for (line, text) in headline.into_iter().chain(detail).enumerate() {
                let lead = if line == 0 { Span::styled(format!("  {glyph} "), style) } else { Span::raw("    ") };
                out.push(Line::from(vec![lead, Span::raw(text)]));
            }
            if hidden > 0 {
                let more = format!("\u{2026} +{hidden} line{} ({} to expand)", if hidden == 1 { "" } else { "s" }, crate::tui::transcript_key());
                out.push(Line::from(vec![Span::raw("    "), Span::styled(more, dim)]));
            }
            if let Some(guidance) = &row.guidance {
                out.push(Line::default());
                wrapped(out, "  ", guidance, inner, Style::default());
            }
        }
        let action = rows.get(focus).is_some_and(|row| !matches!(row.action, ErrorAction::None));
        let hints = vec![
            (Kind::Move, lists::navigate(focus > 0, focus + 1 < rows.len())),
            (Kind::Switch, "\u{2190}/\u{2192} to switch".to_string()),
            (Kind::Enter, if action { kb::hint("select:accept", "Select", "Enter", "resolve") } else { String::new() }),
            (Kind::Escape, super::close_hint()),
        ];
        out.push(Line::default());
        wrapped(out, "  ", &self.hint_line(hints, inner), inner, dim);
    }
}

fn folded_message(message: &str, width: usize, max_lines: Option<usize>) -> (Vec<String>, Vec<String>, usize) {
    let split = message.char_indices().find(|&(at, c)| c == '\n' || (matches!(c, '.' | '!' | '?') && message[at + 1..].starts_with(' ')));
    let (first, rest) = match split {
        Some((at, '\n')) => (&message[..at], &message[at + 1..]),
        Some((at, _)) => (&message[..at + 1], message[at + 1..].trim_start()),
        None => (message, ""),
    };
    let first_lines = super::wrap(first, width);
    let limit = max_lines.map(|max| max.max(ERROR_MIN_LINES));
    let kept = if limit.is_some_and(|limit| first_lines.len() >= limit) { 1 } else { first_lines.len() };
    let mut detail: Vec<String> = first_lines[kept..].to_vec();
    if !rest.trim().is_empty() {
        detail.extend(super::wrap(rest.trim(), width));
    }
    let headline = first_lines[..kept].to_vec();
    let Some(limit) = limit else { return (headline, detail, 0) };
    let room = limit - kept;
    if detail.len() <= room {
        return (headline, detail, 0);
    }
    let shown = room.saturating_sub(1);
    let hidden = detail.len() - shown;
    detail.truncate(shown);
    (headline, detail, hidden)
}

fn error_items(rows: &[ErrorRow]) -> Vec<option_list::Row> {
    rows.iter()
        .map(|row| {
            let text = format!("{} {}", row.message, row.guidance.as_deref().unwrap_or(""));
            option_list::Row::Item(option_list::Item {
                icon: Some(if row.advisory { "\u{26a0}" } else { "\u{2718}" }.to_string()),
                icon_style: None,
                label: row.label.clone(),
                meta: Vec::new(),
                description: Some(text.trim_end().to_string()),
            })
        })
        .collect()
}

const CURRENT: &str = "current:";

fn label_line(label: &str, focused: bool, theme: &Theme) -> Line<'static> {
    let accent = Style::default().fg(theme.suggestion);
    Line::from(vec![
        Span::raw("  "),
        if focused { Span::styled("\u{276f}", accent) } else { Span::raw(" ") },
        Span::raw(" "),
        Span::styled(label.to_string(), if focused { accent } else { Style::default() }),
    ])
}

#[derive(Clone, PartialEq, Eq)]
pub(super) enum ErrorAction {
    None,
    Directory,
    RemoveMarketplace(String),
    RemoveExtra { name: String, scopes: Vec<&'static str>, keep: bool },
    Installed(usize),
    Uninstall(usize),
}

const MANAGED_ONLY: &str = "Managed by your organization \u{2014} contact your admin";
const ERROR_REMOVE: [&str; 2] = ["Yes, remove", "No, cancel"];

fn marketplace_error_action(name: &str, cwd: &Path, declared_failure: bool) -> (ErrorAction, Option<String>) {
    let declared = crate::plugin_market::declared_marketplace(name, cwd);
    if name == crate::claudeai_plugins::DIRECTORY {
        if declared_failure && !declared.removable.is_empty() {
            return (ErrorAction::RemoveExtra { name: name.into(), scopes: declared.removable, keep: true }, None);
        }
        if declared_failure && declared.in_policy {
            return (ErrorAction::None, Some(MANAGED_ONLY.into()));
        }
        return (ErrorAction::Directory, None);
    }
    if !declared.editable.is_empty() {
        return (ErrorAction::RemoveExtra { name: name.into(), scopes: declared.editable, keep: false }, None);
    }
    if declared.in_policy {
        return (ErrorAction::None, Some(MANAGED_ONLY.into()));
    }
    (ErrorAction::RemoveMarketplace(name.into()), None)
}

pub(super) fn scopes_said(scopes: &[&str]) -> String {
    match scopes {
        [] => String::new(),
        [one] => (*one).to_string(),
        [rest @ .., last] => format!("{}{} and {last}", rest.join(", "), if scopes.len() > 2 { "," } else { "" }),
    }
}

fn remove_extra_question(name: &str, scopes: &[&str], keep: bool) -> String {
    let shown = crate::plugin_market::display_text(name, 300);
    let tail = if keep {
        format!("The built-in {} and its plugins are not changed.", crate::claudeai_plugins::DIRECTORY_TITLE)
    } else {
        "Its plugins are also removed from enabledPlugins there.".to_string()
    };
    format!("Remove \"{shown}\" from extraKnownMarketplaces in {} settings? {tail}", scopes_said(scopes))
}

fn removed_extra_notice(name: &str, scopes: &[&str], keep: bool) -> String {
    let shown = crate::plugin_market::display_text(name, 300);
    if keep {
        format!("\u{2714} Removed \"{shown}\" from extraKnownMarketplaces in {} settings. The built-in {} and its plugins are not changed.", scopes_said(scopes), crate::claudeai_plugins::DIRECTORY_TITLE)
    } else {
        format!("\u{2714} Removed \"{shown}\" and its enabledPlugins entries from {} settings", scopes_said(scopes))
    }
}

const ERROR_UNINSTALL: [&str; 2] = ["Yes, uninstall", "No, cancel"];
const ERROR_UNINSTALL_CANCEL: usize = 1;
const ERROR_ROWS_SHOWN: usize = 8;
const ERROR_DETAIL_RESERVE: usize = 4;
const ERROR_MIN_LINES: usize = 3;

fn restart_clears(error: &Value) -> bool {
    let text = |key: &str| error.get(key).and_then(Value::as_str);
    matches!(text("type"), Some("git-auth-failed" | "git-timeout" | "network-error" | "marketplace-not-found"))
        || text("type") == Some("marketplace-load-failed") && text("reason") == Some("cache-miss")
}

fn restart_rows(errors: &[Value]) -> Vec<ErrorRow> {
    errors.iter().filter(|error| restart_clears(error)).map(|error| {
        let text = |key: &str| error.get(key).and_then(Value::as_str);
        ErrorRow {
            label: text("pluginId").or(text("plugin")).or(text("source")).unwrap_or_default().to_string(),
            message: text("message").unwrap_or_default().to_string(),
            guidance: Some(error_guidance(error).unwrap_or_else(|| "Restart to load plugins again".into())),
            advisory: false,
            action: ErrorAction::None,
        }
    }).collect()
}

fn error_guidance(error: &Value) -> Option<String> {
    let text = |key: &str| error.get(key).and_then(Value::as_str);
    let set = |key: &str| error.get(key) == Some(&Value::Bool(true));
    let quoted = |key: &str| crate::plugin_market::display_text(text(key).unwrap_or_default(), 200);
    let held_note = || text("installedListHeldNote").map_or(String::new(), |note| format!(". {note}"));
    let or_drop = || format!("uninstall \"{}\"", quoted("plugin"));
    Some(match text("type")? {
        "path-not-found" => match text("errno") {
            Some(errno) => format!(
                "Couldn't check this path ({}). Look for a symlink that points at itself, a broken network mount, or a permissions problem, then run /reload-plugins",
                crate::plugin_market::display_text(errno, 200)
            ),
            None if error.get("plugin").is_some() => "Check that the path in your manifest or marketplace config is correct".into(),
            None => "Check the plugin path this session was started with".into(),
        },
        "path-traversal" => match (text("reason"), text("component")) {
            (Some(_), _) => "Skipped: couldn't confirm this path is inside the plugin or its local marketplace. With an error code such as EACCES, check that every directory and link in the path exists and is readable. Otherwise tell the plugin's author, or, if it's yours, replace links with copies (or load it from where the real files are) and rename anything with a backslash in its name".into(),
            (None, Some("mcp-servers" | "lsp-servers")) => "Server file paths in the manifest or marketplace config need to be relative to the plugin directory, with no \"..\". If you installed the plugin, tell its author".into(),
            _ => "Paths in plugin.json can't use \"..\" to reference files outside the plugin directory".into(),
        },
        "git-auth-failed" if text("authType") == Some("ssh") => "Set up SSH keys or use an HTTPS URL".into(),
        "git-auth-failed" => "Set up credentials or use an SSH URL".into(),
        "git-timeout" | "network-error" => "Check your internet connection and try again".into(),
        "manifest-parse-error" => "Check manifest file syntax in the plugin directory".into(),
        "manifest-validation-error" if set("containmentRefused") => "A manifest is read only if it's inside the plugin or its local marketplace. With an error code such as EACCES, check that every directory and link in the path exists and is readable. Otherwise tell the plugin's author, or, if it's yours, replace links with copies and rename anything with a backslash in its name".into(),
        "manifest-validation-error" => "Check manifest file follows the required schema".into(),
        "plugin-not-found" if set("removedFromDirectory") => {
            if set("registryReadFailed") {
                format!("Run /reload-plugins. If it is still not loaded, fix or restore installed_plugins.json in the plugins directory, then run it again{}", held_note())
            } else if error.get("directoryRenamedTo").and_then(Value::as_array).is_some_and(|names| !names.is_empty()) {
                "Uninstall it, then install it under its new name from /plugin \u{2192} Discover".into()
            } else if error.get("directoryNotInstallableReason").is_some() {
                "It loads again once the listing can be installed. Uninstall it if you no longer need it".into()
            } else if set("directoryIdentityChanged") {
                "Uninstall it, then install the new listing if you want it".into()
            } else {
                "Uninstall it. If you still need it, install it from another marketplace you trust".into()
            }
        }
        "plugin-not-found" => format!("Plugin may not exist in marketplace \"{}\"", quoted("marketplace")),
        "marketplace-not-found" if set("registryReadFailed") => "Check known_marketplaces.json in the plugins directory, then run /reload-plugins".into(),
        "marketplace-not-found" if error.get("registrationHidden").is_some() => match (text("registrationHidden"), error.get("registrationHiddenReason")) {
            (_, None) => "Remove and re-add the marketplace".into(),
            (Some(hidden), Some(_)) => {
                let fix = match hidden {
                    "network-location" => "re-add the marketplace (one added from a folder or file must be re-added from a copy on this computer), or, to trust a folder on a network drive, declare it under extraKnownMarketplaces in user or managed settings",
                    "source" => "re-add the marketplace with a supported source",
                    "declaration" => "re-add the marketplace from the source that entry lists, or change the entry",
                    _ => return None,
                };
                let mut chars = fix.chars();
                chars.next().map(|first| first.to_uppercase().chain(chars).collect()).unwrap_or_default()
            }
            (None, Some(_)) => return None,
        },
        "marketplace-load-failed" if text("reason") == Some("cache-miss") && error.get("directoryBlockedBy").is_none() && !set("nameRefused") && !set("catalogLeavesClone") => {
            if set("catalogReadFailed") { "The cached marketplace catalog could not be read; run /reload-plugins to refresh it".into() } else { "Run /reload-plugins to refresh the marketplace cache".into() }
        }
        "marketplace-not-found" => match error.get("availableMarketplaces").and_then(Value::as_array).filter(|names| !names.is_empty()) {
            Some(names) => format!(
                "Available marketplaces: {}",
                crate::plugin_market::display_text(&names.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "), 200)
            ),
            None => "Add the marketplace first using /plugin marketplace add".into(),
        },
        "mcp-config-invalid" => "Check MCP server configuration in .mcp.json or manifest".into(),
        "hook-load-failed" => "Check the plugin's hooks configuration and that its hooks file is readable".into(),
        "component-load-failed" if text("component") == Some("mcp-servers") => "After the fix, run /reload-plugins. If the plugin isn't yours, tell its author".into(),
        "component-load-failed" => format!("Check {} directory structure and file permissions", quoted("component")),
        "mcpb-download-failed" => "Check your internet connection and the URL".into(),
        "mcpb-extract-failed" => "Check that the MCPB file isn't damaged".into(),
        "mcpb-invalid-manifest" => "Tell the plugin author about the manifest".into(),
        "dependency-unsatisfied" if set("needsOtherClaudeCodeVersion") => format!("Loads again by itself when \"{}\" does", quoted("dependency")),
        "dependency-unsatisfied" if text("reason") == Some("not-enabled") => format!("Turn on \"{}\" or {}", quoted("dependency"), or_drop()),
        "dependency-unsatisfied" => match text("sameNameSyncedPlugin") {
            Some(_) => format!("Install \"{}\", which then loads instead of \"{}\", or {}", quoted("dependency"), quoted("sameNameSyncedPlugin"), or_drop()),
            None => format!("Install \"{}\" or {}", quoted("dependency"), or_drop()),
        },
        "dependency-version-unsatisfied" => format!("Update \"{}\" to satisfy {}, or {}", quoted("dependency"), quoted("required"), or_drop()),
        "lsp-config-invalid" => "Check LSP server configuration in the plugin manifest".into(),
        "lsp-server-start-failed" | "lsp-server-crashed" | "lsp-request-timeout" | "lsp-request-failed" => "Check LSP server logs with --debug for details".into(),
        "plugin-cache-miss" if set("registryReadFailed") => format!("Fix or restore installed_plugins.json in the plugins directory, then run /reload-plugins{}", held_note()),
        "plugin-cache-miss" => format!("Run /reload-plugins to refresh the plugin cache{}", held_note()),
        "plugin-not-installed" => match text("installedListHeldNote") {
            Some(note) => note.to_string(),
            None => match text("source").filter(|source| source.split('@').all(|part| !part.is_empty() && !part.contains(char::is_whitespace))) {
                Some(source) => format!("Run `mikmik plugin install {source} --scope project` to install it for this project"),
                None => "Install it at project scope to fix this".into(),
            },
        },
        _ => return None,
    })
}

pub(super) struct ErrorRow {
    pub label: String,
    pub message: String,
    pub guidance: Option<String>,
    pub advisory: bool,
    pub action: ErrorAction,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;

    const PROBED: [&str; 12] = [
        "cc-plugin-diff",
        "cc-plugin-promos",
        "cc-plugin-title-mark",
        "cc-plugin-terminal-progress",
        "cc-plugin-keep-awake",
        "cc-plugin-example-prompts",
        "cc-plugin-verbs",
        "cc-plugin-plugin-authoring",
        "cc-plugin-tips",
        "cc-plugin-agents-md",
        "cc-plugin-telemetry",
        "cc-plugin-privacy",
    ];

    const UNREACHABLE: &str = "Anthropic Directory is unavailable: it is not available for your account yet";

    fn panel(tab: usize) -> Plugin {
        let mut builtins: Vec<BuiltinState> = PROBED
            .iter()
            .map(|name| BuiltinState { built: builtin::find(name).expect("catalogued"), enabled: true, lock: None })
            .collect();
        builtins.sort_by_key(|state| state.built.display_name.to_lowercase());
        let mut panel = Plugin { tab, builtins, installed: Vec::new(), favorites: Default::default(), ..Plugin::default() };
        if tab == ERRORS {
            panel.markets = vec![crate::plugin_market::panel_directory(Some(UNREACHABLE.into()))];
        }
        panel
    }

    fn rows(panel: &Plugin, width: usize) -> Vec<String> {
        super::super::super::render_rows(panel.lines(width, false, 45, &Theme::for_name("dark")), width as u16)
    }

    fn press(panel: &mut Plugin, code: KeyCode) {
        panel.key(KeyEvent::new(code, KeyModifiers::NONE), false);
    }

    #[test]
    fn a_long_error_folds_to_the_room_under_the_list_and_unfolds_whole() {
        let message = format!("Plugin failed to load. {}", "word ".repeat(60));
        let (all_head, all, none) = folded_message(&message, 30, None);
        assert_eq!((all_head, none), (vec!["Plugin failed to load.".to_string()], 0));
        assert!(all.len() > 5, "{all:?}");
        let (head, detail, hidden) = folded_message(&message, 30, Some(5));
        assert_eq!(head.len(), 1);
        assert_eq!(detail.len(), 3);
        assert_eq!(detail.len() + hidden, all.len());
        let (_, tiny, tiny_hidden) = folded_message(&message, 30, Some(0));
        assert_eq!((tiny.len(), tiny.len() + tiny_hidden), (1, all.len()));
        assert_eq!(folded_message("Short. Fits.", 30, Some(5)), (vec!["Short.".to_string()], vec!["Fits.".to_string()], 0));
    }

    #[test]
    fn errors_a_restart_clears_come_first_with_their_guidance() {
        let errors = [
            serde_json::json!({"type": "network-error", "source": "lint@acme", "plugin": "lint", "message": "fetch failed"}),
            serde_json::json!({"type": "marketplace-load-failed", "reason": "cache-miss", "catalogReadFailed": true, "source": "acme", "message": "cache gone"}),
            serde_json::json!({"type": "marketplace-not-found", "source": "fmt@gone", "marketplace": "gone", "availableMarketplaces": ["acme"], "message": "missing"}),
            serde_json::json!({"type": "marketplace-load-failed", "source": "acme", "message": "bad catalog"}),
            serde_json::json!({"type": "plugin-cache-miss", "source": "lint@acme", "message": "no cache"}),
        ];
        let rows = restart_rows(&errors);
        let shown: Vec<(&str, &str, &str)> = rows.iter().map(|row| (row.label.as_str(), row.message.as_str(), row.guidance.as_deref().unwrap_or_default())).collect();
        assert_eq!(shown, [
            ("lint", "fetch failed", "Check your internet connection and try again"),
            ("acme", "cache gone", "The cached marketplace catalog could not be read; run /reload-plugins to refresh it"),
            ("fmt@gone", "missing", "Available marketplaces: acme"),
        ]);
        assert!(rows.iter().all(|row| matches!(row.action, ErrorAction::None) && !row.advisory));
    }

    #[test]
    fn built_in_tab_groups_the_built_ins_at_100_columns() {
        let shown = rows(&panel(BUILTIN), 100);
        assert_eq!(shown[1], "  Plugins  Discover   Installed   Built-in   Marketplaces   Errors");
        assert_eq!(
            &shown[3..],
            [
                "  \u{2315} Search built-in plugins\u{2026}",
                "",
                "    Interface",
                "  \u{276f} \u{2714} Example prompts    The example in an empty prompt",
                "    \u{2714} Spinner tips       The tip line under the spinner",
                "    \u{2714} Spinner verbs      The words beside the spinner",
                "    \u{2714} Tab title mark     The busy mark in the tab title",
                "    \u{2714} Terminal progress  The busy bar while MikMik works",
                "",
                "    Commands",
                "    \u{2714} Diff               /diff, changed files and hunks",
                "    \u{2714} Extras             /stickers and other extras",
                "",
                "    What MikMik sees",
                "    \u{2714} AGENTS.md          AGENTS.md as project instructions",
                "    \u{2193} 4 more",
                "",
                "  \u{2190}/\u{2192} to switch \u{b7} space to toggle \u{b7} f to favorite \u{b7} / to search \u{b7} enter to select \u{b7} esc to close",
            ]
        );
    }

    #[test]
    fn built_in_tab_scrolls_to_security_at_60_columns() {
        let mut built = panel(BUILTIN);
        for _ in 0..11 {
            press(&mut built, KeyCode::Down);
            rows(&built, 60);
        }
        let shown = rows(&built, 60);
        assert_eq!(
            &shown[4..],
            [
                "  \u{2315} Search built-in plugins\u{2026}",
                "",
                "    \u{2191} 7 more",
                "",
                "    What MikMik sees",
                "    \u{2714} AGENTS.md          AGENTS.md as project instructions",
                "",
                "    Skills and agents",
                "    \u{2714} Plugin authoring   How to write and debug plugins",
                "",
                "    Background",
                "    \u{2714} Keep awake         No sleep while MikMik works",
                "    \u{2714} Plugin telemetry   Lets plugins log analytics events",
                "",
                "    Security",
                "  \u{276f} \u{2714} Privacy            Blocks your email as a client ID",
                "",
                "  space to toggle \u{b7} f to favorite \u{b7} / to search \u{b7} esc to",
                "  close",
            ]
        );
    }

    #[test]
    fn the_built_in_list_scrolls_apart_from_its_cursor_and_feeds_its_scrollbar() {
        use crate::tui::option_list::Cmd;
        let mut built = panel(BUILTIN);
        rows(&built, 100);
        let total = built.list_rows().len();
        let bar = built.list_scroll.bar().expect("an overflowing list draws a scrollbar");
        assert_eq!((bar.offset, bar.total, bar.arrows), (0, total, true));
        let keys = built.list_scroll.apply(Cmd::Edge(true));
        assert!(keys.iter().all(|key| key.code == KeyCode::Down));
        assert!(!keys.is_empty() && keys.len() < 11);
        for key in keys {
            built.key(key, false);
        }
        let shown = rows(&built, 100);
        assert!(shown.iter().any(|row| row.contains("\u{2191}") && row.ends_with("more")));
        assert!(shown.iter().any(|row| row.contains("Privacy") && !row.contains('\u{276f}')));
        assert!(built.list_scroll.bar().expect("still overflowing").offset > 0);
        assert!(built.list_scroll.apply(Cmd::By(-1)).is_empty());
    }

    #[test]
    fn installed_tab_leads_to_the_built_ins() {
        let mut installed = panel(INSTALLED);
        for width in [100, 60] {
            let shown = rows(&installed, width);
            let search = shown.iter().position(|row| row == "  \u{2315} Search installed items\u{2026}").expect("search row");
            assert_eq!(shown[search + 2], "  \u{276f} All 12 built-in plugins \u{2192}");
        }
        assert_eq!(
            rows(&installed, 100)[7],
            "  \u{2191} to navigate \u{b7} \u{2190}/\u{2192} to switch \u{b7} / to search \u{b7} enter to select \u{b7} esc to close"
        );
        press(&mut installed, KeyCode::Enter);
        assert_eq!(installed.tab, BUILTIN);
    }

    #[test]
    fn a_built_in_turned_off_waits_for_the_reload_and_shows_as_changed() {
        let mut built = panel(BUILTIN);
        press(&mut built, KeyCode::Char(' '));
        let shown = rows(&built, 100);
        assert!(shown.contains(&"  \u{276f} \u{2192} Example prompts    The example in an empty prompt     will turn off".to_string()), "{shown:#?}");
        let user = std::fs::read_to_string(crate::config::config_dir().join("settings.json")).unwrap();
        let user: Value = serde_json::from_str(&user).unwrap();
        assert_eq!(user["enabledPlugins"]["cc-plugin-example-prompts@builtin"], Value::Bool(false));
        built.open_tab(INSTALLED);
        let shown = rows(&built, 100);
        assert_eq!(shown[5], "    Built-in, changed by you");
        assert!(shown[6].ends_with("\u{2192} Example prompts  Plugin  will turn off"), "{shown:#?}");
        assert_eq!(shown[7], "    All 12 built-in plugins \u{2192}");
        built.open_tab(BUILTIN);
        press(&mut built, KeyCode::Char(' '));
        let user: Value = serde_json::from_str(&std::fs::read_to_string(crate::config::config_dir().join("settings.json")).unwrap()).unwrap();
        assert_eq!(user["enabledPlugins"]["cc-plugin-example-prompts@builtin"], Value::Bool(true));
        assert!(rows(&built, 100)[6].ends_with("\u{2714} Example prompts    The example in an empty prompt"));
    }

    #[test]
    fn a_favorite_is_saved_and_listed_first_on_installed() {
        let mut built = panel(BUILTIN);
        press(&mut built, KeyCode::Down);
        press(&mut built, KeyCode::Char('f'));
        assert!(read_favorites().contains(&"cc-plugin-tips@builtin".to_string()));
        assert!(rows(&built, 100).last().unwrap().contains("f to unfavorite"));
        built.open_tab(INSTALLED);
        let shown = rows(&built, 100);
        assert_eq!(shown[5], "    Favorites");
        assert!(shown[6].contains("\u{2714} Spinner tips  Plugin"), "{shown:#?}");
        press(&mut built, KeyCode::Char('f'));
        assert!(!read_favorites().contains(&"cc-plugin-tips@builtin".to_string()));
    }

    #[test]
    fn errors_tab_lists_the_directory_row_with_its_guidance() {
        let mut errors = panel(ERRORS);
        let shown = rows(&errors, 100);
        assert_eq!(shown[3], "  \u{276f} \u{2718} Anthropic Directory");
        assert!(shown.iter().any(|row| row == &format!("  \u{2718} {UNREACHABLE}")));
        assert!(shown.iter().any(|row| row.starts_with("  Reopen /plugin later to try again.")));
        assert!(shown.last().unwrap().ends_with("enter to resolve \u{b7} esc to close"));
        press(&mut errors, KeyCode::Enter);
        assert_eq!(errors.tab, MARKETS);
        assert!(matches!(errors.view, View::Market(0, 0)));
    }

    #[test]
    fn a_screen_reader_reads_the_errors_by_number_and_resolves_the_typed_one() {
        let mut errors = panel(ERRORS);
        crate::tui::panel::set_screen_reader(Some(true));
        let shown = rows(&errors, 100);
        press(&mut errors, KeyCode::Down);
        let held = errors.error_row;
        press(&mut errors, KeyCode::Char('1'));
        press(&mut errors, KeyCode::Enter);
        crate::tui::panel::set_screen_reader(None);
        assert!(shown[3].starts_with("  1. failed: Anthropic Directory. Anthropic Directory is unavailable:"), "{shown:#?}");
        assert!(!shown.iter().any(|row| row == &format!("  \u{2718} {UNREACHABLE}")), "no detail under the list: {shown:#?}");
        assert!(shown.iter().any(|row| row.starts_with("  Select with numbers [1-")), "{shown:#?}");
        assert_eq!(held, 0, "arrows move nothing");
        assert_eq!(errors.tab, MARKETS);
        assert!(matches!(errors.view, View::Market(0, 0)));
    }

    #[test]
    fn a_screen_reader_reads_a_skills_states_by_number() {
        use crate::terminal_io::screen_reader;
        let mut panel = panel(INSTALLED);
        panel.skills = vec![SkillRow {
            name: "review".into(), display_name: None, description: "d".into(), when_to_use: None, source: "user",
            state: "user-invocable-only".into(), lock: Some("author"), tokens: 5, usage: None, root: None,
        }];
        panel.view = View::Page(Entry::Skill(0), 0);
        screen_reader::tag_labels(true);
        crate::tui::panel::set_screen_reader(Some(true));
        let page = rows(&panel, 100);
        press(&mut panel, KeyCode::Down);
        let moved = matches!(panel.view, View::Page(_, 0));
        press(&mut panel, KeyCode::Char('9'));
        press(&mut panel, KeyCode::Enter);
        let refused = rows(&panel, 100);
        crate::tui::panel::set_screen_reader(None);
        screen_reader::tag_labels(false);
        let at = page.iter().position(|row| row.trim() == "State: (on/name-only locked by frontmatter disable-model-invocation)").expect("state heading");
        assert_eq!(page[at + 1], "  1. current: user-invocable-only", "{page:#?}");
        assert_eq!(page[at + 2], "  2. on, locked", "{page:#?}");
        assert!(page.iter().any(|row| row.starts_with("  Select with numbers [1-4]")), "{page:#?}");
        assert!(moved, "arrows move nothing");
        assert!(refused.iter().any(|row| row == "  \"9\" isn't an option. Enter a number between 1 and 4."), "{refused:#?}");
    }

    #[test]
    fn a_built_in_the_organization_locks_says_so_and_does_not_toggle() {
        let mut built = panel(BUILTIN);
        let at = |built: &Plugin, name: &str| built.builtins.iter().position(|state| state.built.display_name == name).expect("catalogued");
        let (prompts, tips) = (at(&built, "Example prompts"), at(&built, "Spinner tips"));
        built.builtins[prompts].lock = Some(true);
        built.builtins[tips].lock = Some(false);
        built.builtins[tips].enabled = false;
        let shown = rows(&built, 100);
        let on = shown.iter().find(|row| row.contains("Example prompts")).expect("example prompts row");
        assert!(on.contains("\u{2714} Example prompts") && on.contains("\u{1f512} required by your organization"), "{shown:#?}");
        let off = shown.iter().find(|row| row.contains("Spinner tips")).expect("spinner tips row");
        assert!(off.contains("\u{25ef} Spinner tips") && off.contains("\u{1f512} off by your organization"), "{shown:#?}");
        press(&mut built, KeyCode::Char(' '));
        assert!(built.pending.is_empty() && !built.changed);
        let settings = std::fs::read_to_string(crate::config::config_dir().join("settings.json")).unwrap_or_default();
        assert!(!settings.contains("cc-plugin-example-prompts@builtin\": false"), "{settings}");
    }

    #[test]
    fn duplicate_installs_keep_the_last_record_and_group_servers_once() {
        let install = |name: &str, scope: &str| crate::plugin_market::InstalledPlugin {
            id: format!("{name}@m"), name: name.into(), market: "m".into(), scope: scope.into(), version: "1".into(),
            description: String::new(), author: None, enabled: true, installed_at: String::new(), root: Default::default(),
            components: Vec::new(), options: Default::default(), used_by: Vec::new(), listing_held: false,
        };
        let mut panel = panel(INSTALLED);
        panel.installed = vec![install("lint", "project"), install("z", "user"), install("lint", "user"), install("alpha", "project")];
        panel.mcps.get_mut().push(McpServer {
            name: "plugin:lint:check".into(), shown: "check".into(), scope: "dynamic".into(),
            status: "connected".into(), plugin: Some("lint".into()), owner: None,
            never_connected: false, managed: false, dropped: 0,
        });
        let rows = panel.installed_list();
        let entries: Vec<_> = rows.iter().filter_map(|row| match row { Row::Item(entry) => Some(*entry), _ => None }).collect();
        assert_eq!(entries, [Entry::User(3), Entry::User(2), Entry::Mcp(0, true), Entry::User(1)]);
    }

    #[test]
    fn installed_lists_mcp_servers_by_scope_with_attention_and_disabled_rows() {
        let server = |name: &str, scope: &str, status: &str| McpServer {
            name: name.into(), shown: name.into(), scope: scope.into(), status: status.into(),
            plugin: None, never_connected: false, managed: false, dropped: 0, owner: None,
        };
        let mut panel = panel(INSTALLED);
        *panel.mcps.borrow_mut() = vec![
            server("zeta", "user", "connected"),
            server("alpha", "user", "connected"),
            server("docs", "project", "connected"),
            server("auth", "user", "needs-auth"),
            server("quiet", "user", "disabled"),
            McpServer { never_connected: true, ..server("gmail", "claudeai", "needs-auth") },
        ];
        let named = |panel: &Plugin| -> Vec<String> {
            panel.installed_list().iter().map(|row| match row {
                Row::Item(Entry::Mcp(index, _)) => panel.mcps.borrow()[*index].name.clone(),
                other => format!("{other:?}"),
            }).collect()
        };
        assert_eq!(named(&panel), [
            "Attention(1)", "auth", "Spacer",
            "Heading(\"Project\")", "docs", "Spacer",
            "Heading(\"User\")", "alpha", "zeta", "Spacer",
            "AllBuiltins(12)", "Spacer", "Disabled(1, 1)",
        ].map(String::from));
        let shown = rows(&panel, 100);
        assert!(shown.iter().any(|line| line.trim_end() == "    Needs attention  1 to sign in \u{b7} enter to auth"), "{shown:#?}");
        assert!(shown.iter().any(|line| line.contains("\u{2714} alpha") && line.trim_end().ends_with("MCP")), "{shown:#?}");
        assert!(shown.iter().any(|line| line.contains("Show disabled (1) \u{b7} unused claude.ai connectors (1)")), "{shown:#?}");
        panel.show_disabled = true;
        let all = named(&panel);
        assert_eq!(all[all.len() - 5..], ["Heading(\"User\")", "quiet", "Spacer", "Heading(\"claudeai\")", "gmail"].map(String::from));
    }

    #[test]
    fn a_built_ins_registered_server_draws_under_it_and_answers_the_installed_search() {
        let served = |name: &str, owner: &str| McpServer {
            name: name.into(), shown: name.into(), scope: "dynamic".into(), status: "connected".into(),
            plugin: None, never_connected: false, managed: false, dropped: 0, owner: Some(owner.into()),
        };
        let mut panel = panel(BUILTIN);
        *panel.mcps.borrow_mut() = vec![served("plugin-authoring", "cc-plugin-plugin-authoring@builtin"), served("zz-mod", "zz-mod@m")];
        let named = |panel: &Plugin, rows: Vec<Row>| -> Vec<String> {
            rows.iter().map(|row| match row {
                Row::Item(Entry::Mcp(index, child)) => format!("{}{}", if *child { "\u{2514} " } else { "" }, panel.mcps.borrow()[*index].name),
                Row::Item(entry) => panel.item(*entry, true).name,
                other => format!("{other:?}"),
            }).collect()
        };
        panel.search.query = "authoring".into();
        assert_eq!(named(&panel, panel.builtin_list()), ["Heading(\"Skills and agents\")", "Plugin authoring", "\u{2514} plugin-authoring"].map(String::from));
        let shown = rows(&panel, 100);
        let line = shown.iter().find(|line| line.contains("\u{2514} plugin-authoring")).unwrap_or_else(|| panic!("{shown:#?}"));
        assert!(line.starts_with("    \u{2714} \u{2514} plugin-authoring") && line.trim_end().ends_with("MCP"), "{shown:#?}");
        panel.open_tab(INSTALLED);
        assert_eq!(named(&panel, panel.installed_list()), ["Heading(\"Built-in\")", "zz-mod", "Spacer", "AllBuiltins(12)"].map(String::from));
        panel.search.query = "authoring".into();
        assert_eq!(named(&panel, panel.installed_list()), ["Heading(\"Built-in\")", "Plugin authoring", "\u{2514} plugin-authoring"].map(String::from));
        panel.search.query.clear();
        panel.favorites.insert("mcp:plugin-authoring".into());
        assert_eq!(
            named(&panel, panel.installed_list()),
            ["Heading(\"Favorites\")", "plugin-authoring", "Spacer", "Heading(\"Built-in\")", "zz-mod", "Spacer", "AllBuiltins(12)"].map(String::from)
        );
        let shown = rows(&panel, 100);
        assert!(shown.iter().any(|line| line.contains("\u{2714} plugin-authoring") && line.trim_end().ends_with("MCP     from Plugin authoring")), "{shown:#?}");
        panel.favorites.clear();
        let at = panel.builtins.iter().position(|state| state.built.name == "cc-plugin-plugin-authoring").expect("catalogued");
        panel.builtins[at].lock = Some(false);
        assert_eq!(named(&panel, panel.installed_list())[..3], ["Heading(\"Built-in\")", "plugin-authoring", "zz-mod"].map(String::from));
    }

    #[test]
    fn a_dynamic_servers_own_row_groups_under_its_built_in_and_enter_opens_its_mcp_page() {
        let key = format!("zz-owned-{}", uuid::Uuid::new_v4().simple());
        let source = "cc-plugin-plugin-authoring@builtin";
        let config = crate::mcp::ServerConfig {
            kind: Some("http".into()),
            url: Some("http://127.0.0.1:9/zz-owned".into()),
            plugin_source: Some(source.into()),
            ..crate::mcp::ServerConfig::default()
        };
        crate::mcp::mount_dynamic_pending(&key, &config);
        let row = mcp_servers().into_iter().find(|server| server.name == key);
        tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime").block_on(crate::mcp::unmount_dynamic(&key));
        let row = row.expect("the server's own row");
        assert_eq!((row.scope.as_str(), row.owner.as_deref()), ("dynamic", Some(source)));
        let mut panel = panel(BUILTIN);
        *panel.mcps.borrow_mut() = vec![row];
        let list = panel.builtin_list();
        let at = list.iter().position(|row| matches!(row, Row::Item(Entry::Mcp(0, true)))).expect("drawn as a child");
        assert!(matches!(list[at - 1], Row::Item(Entry::BuiltIn(index)) if panel.builtins[index].built.name == "cc-plugin-plugin-authoring"), "{list:?}");
        let rows = panel.list_rows();
        let (focusable, _) = panel.focused(&rows);
        let focus = focusable.iter().position(|at| matches!(rows[*at], Row::Item(Entry::Mcp(0, true)))).expect("focusable");
        panel.set_list_focus(focus);
        let outcome = panel.list_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), false, false);
        assert!(matches!(&outcome, Some(super::super::Outcome::OpenMcp(name)) if *name == key));
    }

    #[test]
    fn installed_lists_failed_flagged_errored_disused_and_skill_rows_and_their_pages() {
        let install = |name: &str, root: std::path::PathBuf| crate::plugin_market::InstalledPlugin {
            id: format!("{name}@m"), name: name.into(), market: "m".into(), scope: "user".into(), version: "1.0.0".into(),
            description: String::new(), author: None, enabled: true, installed_at: String::new(), root,
            components: Vec::new(), options: Default::default(), used_by: Vec::new(), listing_held: false,
        };
        let skill = |name: &str, state: &str| SkillRow {
            name: name.into(), display_name: None, description: "d".into(), when_to_use: None, source: "user",
            state: state.into(), lock: None, tokens: 5, usage: None, root: None,
        };
        let mut panel = panel(INSTALLED);
        panel.installed = vec![install("old", std::env::temp_dir()), install("broken", std::env::temp_dir().join("no-such-plugin-cache-1950"))];
        panel.install_errors = BTreeMap::from([("broken@m".to_string(), vec!["Plugin cache not found at path: /no-such-plugin-cache-1950".to_string()])]);
        panel.disused = BTreeMap::from([("old@m".to_string(), 30)]);
        panel.flagged = vec![FlaggedPlugin { id: "gone@market".into(), name: "gone".into(), marketplace: "market".into(), at: "2026-12-01T12:00:00Z".into() }];
        panel.failed = vec![FailedPlugin {
            id: "orphan:dup@skills-dir".into(), name: "dup".into(), marketplace: "skills-dir".into(), scope: "user".into(),
            errors: vec!["Not loaded \u{2014} same name".into()],
        }];
        panel.skills = vec![skill("review", "on"), skill("lint", "off")];
        let named: Vec<String> = panel.installed_list().iter().map(|row| match row {
            Row::Item(entry) => panel.item(*entry, true).name,
            other => format!("{other:?}"),
        }).collect();
        assert_eq!(named, [
            "Attention(0)", "gone", "broken", "dup", "Spacer",
            "Heading(\"Not used recently\")", "old", "Spacer",
            "Heading(\"Skills\")", "review", "Spacer",
            "AllBuiltins(12)", "Spacer", "Disabled(1, 0)",
        ].map(String::from));
        let shown = rows(&panel, 100);
        let line = |name: &str| shown.iter().find(|line| line.contains(name)).unwrap_or_else(|| panic!("{name}: {shown:#?}")).clone();
        assert!(line("\u{26a0} gone").contains("removed \u{b7} market"), "{shown:#?}");
        assert!(line("\u{2718} broken").contains("1 error \u{b7} m"), "{shown:#?}");
        assert!(line("\u{2718} dup").contains("couldn't load \u{b7} 1 error \u{b7} skills-dir"), "{shown:#?}");
        assert!(line("\u{2714} old").contains("m \u{b7} not used in 30 days"), "{shown:#?}");
        assert!(line("\u{2714} review").contains("Skill") && line("\u{2714} review").contains("user \u{b7} ~5 tok \u{b7} never used"), "{shown:#?}");
        press(&mut panel, KeyCode::Enter);
        assert!(matches!(panel.view, View::Page(Entry::Flagged(0), 0)));
        let page = rows(&panel, 100);
        assert!(page.iter().any(|row| row.contains("\u{26a0} Removed from its marketplace")), "{page:#?}");
        assert!(page.iter().any(|row| row.trim() == "Reason: delisted"), "{page:#?}");
        assert!(page.iter().any(|row| row.contains("\u{276f} Dismiss")), "{page:#?}");
        press(&mut panel, KeyCode::Enter);
        assert!(panel.flagged.is_empty() && matches!(panel.view, View::List));
        for _ in 0..3 {
            press(&mut panel, KeyCode::Down);
        }
        press(&mut panel, KeyCode::Enter);
        assert!(matches!(panel.view, View::Page(Entry::Skill(0), 0)), "{:?}", panel.installed_list());
        let page = rows(&panel, 100);
        let at = page.iter().position(|row| row.trim() == "State:").expect("state heading");
        assert!(page[at + 1].contains("\u{276f} on \u{2714}") && page[at + 2].trim() == "name-only", "{page:#?}");
        press(&mut panel, KeyCode::Esc);
        assert!(matches!(panel.view, View::List));
    }

    #[test]
    fn a_click_on_a_skill_state_moves_the_focus_there_and_picks_it() {
        use ratatui::buffer::Buffer;
        use ratatui::layout::Rect;
        use ratatui::widgets::{Paragraph, Widget};
        use std::time::{Duration, Instant};
        let mut panel = panel(INSTALLED);
        panel.skills = vec![SkillRow {
            name: "review".into(), display_name: None, description: "d".into(), when_to_use: None, source: "user",
            state: "user-invocable-only".into(), lock: Some("author"), tokens: 5, usage: None, root: None,
        }];
        panel.view = View::Page(Entry::Skill(0), 0);
        let page = rows(&panel, 100);
        let at = page.iter().position(|row| row.trim() == "State: (on/name-only locked by frontmatter disable-model-invocation)").expect("state heading");
        assert!(page[at + 1].contains("\u{276f} user-invocable-only \u{2714}"), "{page:#?}");
        assert_eq!(page[at + 3].trim(), "name-only \u{b7} locked", "{page:#?}");
        let theme = Theme::for_name("dark");
        let start = Instant::now();
        let mut areas = hit::Areas::default();
        let draw = |areas: &mut hit::Areas| {
            areas.begin(true);
            let row = Line::from(Span::styled("    name-only \u{b7} locked", areas.mark(Plugin::state_click(0, 2))));
            let mut buffer = Buffer::empty(Rect::new(0, 0, 30, 1));
            Paragraph::new(vec![row]).render(buffer.area, &mut buffer);
            areas.finish(&mut buffer, &theme, false, start);
            buffer
        };
        draw(&mut areas);
        assert!(areas.hover(6, 0));
        assert_eq!(draw(&mut areas)[(6, 0)].bg, theme.user_bg);
        let hit::Click::Act(action) = areas.click(6, 0, false, start + Duration::from_millis(300)) else { panic!("the click acts") };
        let keys = action.keys();
        let (enter, moves) = keys.split_last().expect("keys");
        assert_eq!(enter.code, KeyCode::Enter);
        for key in moves {
            panel.key(*key, false);
        }
        let page = rows(&panel, 100);
        assert!(page[at + 3].contains("\u{276f} name-only \u{b7} locked"), "{page:#?}");
        panel.key(*enter, false);
        assert!(matches!(panel.view, View::Page(Entry::Skill(0), 0)));
        assert_eq!(panel.skills[0].state, "user-invocable-only");
        assert!(rows(&panel, 100)[at + 1].contains("\u{276f} user-invocable-only \u{2714}"));
    }
}
