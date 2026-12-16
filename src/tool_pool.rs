use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::api::ToolDef;
use crate::permissions::PermissionPolicy;
use crate::tools;
use crate::tools::Runtime;

#[derive(Clone, Debug)]
pub struct Pool {
    pub is_print: bool,
    pub single_shot: bool,
    pub bare: bool,
    pub tools_arg: Option<String>,
    pub disable_slash_commands: bool,
    pub web_fetch_routed: bool,
}

static POOL: OnceLock<Pool> = OnceLock::new();

pub fn install(pool: Pool) {
    let _ = POOL.set(pool);
}

pub fn live(model: &str, policy: &PermissionPolicy) -> Option<Vec<ToolDef>> {
    let pool = POOL.get()?;
    let enabled = pool.enabled(model, policy);
    Some(pool.build(model, policy.mode.as_str(), policy, &enabled, Vec::new()))
}

pub fn live_enabled(model: &str, policy: &PermissionPolicy) -> Option<Vec<String>> {
    Some(POOL.get()?.enabled(model, policy))
}

pub fn live_deferred(model: &str, policy: &PermissionPolicy) -> Option<(Vec<String>, Vec<String>)> {
    let pool = POOL.get()?;
    let mut universe = pool.deferred_names(model);
    universe.retain(|name| !crate::permissions::is_mcp(name));
    let enabled = pool.enabled(model, policy);
    // The resource tools join the pool when a server that declares resources
    // connects, whenever that is: mid-session (`mcp_set_servers`) included.
    let resources = crate::mcp::resources::has_any_resources();
    let live = universe
        .iter()
        .filter(|name| enabled.contains(name) || (resources && crate::mcp::resources::is_tool(name) && !policy.denies_entire_tool(name)))
        .cloned()
        .collect();
    Some((live, universe))
}

pub fn enabled(rt: &Runtime) -> Vec<String> {
    let model = rt.model.lock().map(|model| model.clone()).unwrap_or_default();
    let mut names = match POOL.get().filter(|_| rt.depth == 0) {
        Some(pool) => {
            let policy = rt.policy.lock().unwrap_or_else(|error| error.into_inner());
            pool.enabled(&model, &policy)
        }
        None => rt.enabled_tools.clone(),
    };
    let state = tool_list();
    if let Some(answer) = &state.answer {
        names.retain(|name| !answer.removes(name));
    }
    names
}

pub(crate) fn web_fetch_available(rt: &Runtime) -> bool {
    if rt.bare || rt.subagent_excluded_tools.iter().any(|name| name == "WebFetch") {
        return false;
    }
    let Some(pool) = POOL.get() else {
        let names = enabled(rt);
        return has_agent(&names) && names.iter().any(|name| name == "WebFetch");
    };
    let model = rt.model.lock().unwrap_or_else(|error| error.into_inner()).clone();
    let mut names = {
        let policy = rt.policy.lock().unwrap_or_else(|error| error.into_inner());
        pool.web_fetch_catalog(&model, &policy, &rt.enabled_tools, rt.depth)
    };
    if let Some(answer) = &tool_list().answer {
        names.retain(|name| !answer.removes(name));
    }
    has_agent(&names) && names.iter().any(|name| name == "WebFetch")
}

fn has_agent(names: &[String]) -> bool {
    names.iter().any(|name| matches!(name.as_str(), "Agent" | "Task"))
}

const RESTRICTED_REMOVED: [&str; 8] = ["Bash", "PowerShell", "REPL", "Workflow", "CronCreate", "Monitor", "RemoteTrigger", "WebFetch"];

fn merge_mcp_defs(defs: &mut Vec<ToolDef>, mcp_defs: Vec<ToolDef>) {
    if mcp_defs.is_empty() {
        return;
    }
    let mut positions = HashMap::with_capacity(defs.len() + mcp_defs.len());
    for (index, def) in defs.iter().enumerate() {
        positions.entry(def.name.clone()).or_insert(index);
    }
    for def in mcp_defs {
        let index = *positions.entry(def.name.clone()).or_insert(defs.len());
        if index == defs.len() {
            defs.push(def);
        } else {
            defs[index] = def;
        }
    }
}

impl Pool {
    fn restricted_removes(&self, name: &str) -> bool {
        crate::config::restricted()
            && RESTRICTED_REMOVED.contains(&name)
            && !self.tools_arg.as_deref().is_some_and(|arg| {
                arg.trim() != "default" && arg.split([',', ' ']).any(|wanted| wanted.trim() == name)
            })
    }

    pub fn enabled(&self, model: &str, policy: &PermissionPolicy) -> Vec<String> {
        let mut enabled = self.selected(model, policy);
        if self.web_fetch_routed {
            enabled.retain(|name| name != "WebFetch");
        }
        enabled
    }

    // Routing hides WebFetch from the caller, not from its built-in delegate.
    // Start before that subtraction, but never undo a selection or policy filter.
    fn web_fetch_catalog(&self, model: &str, policy: &PermissionPolicy, parent: &[String], depth: usize) -> Vec<String> {
        let mut names = self.selected(model, policy);
        let allowed = has_agent(parent) && has_agent(&names)
            && depth < crate::agents::spawn_depth_cap()
            && !policy.denies_entire_tool("Agent")
            && policy.denied_agent_type(crate::builtin_agents::WEB_FETCH).is_none()
            && tools::tool_enabled("WebFetch");
        names.retain(|name| {
            if name == "WebFetch" {
                allowed && (self.web_fetch_routed || parent.contains(name))
            } else {
                depth == 0 || parent.contains(name)
            }
        });
        names
    }

    fn selected(&self, model: &str, policy: &PermissionPolicy) -> Vec<String> {
        let mut enabled = crate::announced_tool_names(
            policy.announced_catalog(model),
            self.tools_arg.as_deref(),
            policy,
        );
        if self.bare {
            enabled.retain(|name| tools::bare_builtin(name));
        }
        if let Some(agent) = crate::main_agent::current() {
            enabled.retain(|name| crate::main_agent::keeps_tool(&agent, name));
        }
        if self.disable_slash_commands {
            enabled.retain(|name| name != "Skill");
        }
        enabled.retain(|name| !self.restricted_removes(name));
        if !self.is_print && !self.bare {
            for name in ["EnterPlanMode", "ExitPlanMode"] {
                let selected = self.tools_arg.as_deref().map_or(true, |arg| {
                    arg.trim() == "default"
                        || arg.split([',', ' ']).any(|wanted| wanted.trim() == name)
                });
                if selected && !policy.denies_entire_tool(name)
                    && !enabled.iter().any(|tool| tool == name)
                {
                    enabled.push(name.to_string());
                }
            }
        }
        enabled
    }

    fn deferred_names(&self, model: &str) -> Vec<String> {
        if self.is_print {
            tools::deferred_names_for(model)
        } else {
            tools::interactive_deferred_names_for(model)
        }
    }

    pub fn build(
        &self,
        model: &str,
        mode: &str,
        policy: &PermissionPolicy,
        enabled: &[String],
        mcp_defs: Vec<ToolDef>,
    ) -> Vec<ToolDef> {
        let mut defs = tools::real_defs(model, mode, self.single_shot);
        if !self.is_print {
            defs.extend(tools::interactive_defs(model));
        } else if tools::artifact::enabled() {
            // A print session has Artifacts only when `CLAUDE_CODE_ARTIFACT` opts in.
            defs.push(tools::artifact::def());
        }
        merge_mcp_defs(&mut defs, mcp_defs);
        // Argument-scoped denies leave the tool in. A denied MCP tool stays
        // registered (`mcp` leaves it out of every listing), so a reload that
        // lifts the rule brings it back.
        defs.retain(|def| !policy.denies_entire_tool(&def.name) && !self.restricted_removes(&def.name));
        if !self.bare && (!defs.iter().any(|def| def.name == "Bash") || !crate::embedded_search::hides_search_tools()) {
            defs.extend(tools::search_fallback_defs());
        }
        let mut defs = tools::filter_defs(defs, self.tools_arg.as_deref());
        tools::apply_prompt_family(&mut defs, model);
        defs.retain(|def| !policy.denies_entire_tool(&def.name));
        if self.bare {
            tools::configure_bare_defs(&mut defs);
        }
        if self.disable_slash_commands {
            defs.retain(|def| def.name != "Skill");
        }
        defs.retain(|def| !matches!(def.name.as_str(), "EnterPlanMode" | "ExitPlanMode"));
        if !self.is_print && !self.bare && tools::inline_deferred() {
            for mut def in tools::plan_defs() {
                if enabled.contains(&def.name) {
                    def.defer_loading = false;
                    defs.push(def);
                }
            }
        }
        let deferred = self.deferred_names(model);
        if !tools::inline_deferred() {
            tools::hide_unneeded_tool_search(
                &mut defs, &deferred, enabled, crate::mcp::has_pending_or_deferred_tools(),
            );
        }
        tools::finalize_descriptions(&mut defs, enabled, &deferred, |name| {
            !policy.denies_entire_tool(name)
                && !(self.disable_slash_commands && name == "Skill")
                && (!self.bare || tools::bare_builtin(name))
        });
        if let Some(agent) = crate::main_agent::current() {
            defs.retain(|def| crate::main_agent::keeps_tool(&agent, &def.name));
        }
        if self.web_fetch_routed {
            defs.retain(|def| def.name != "WebFetch");
        }
        if crate::code_mode::enabled() && !policy.denies_entire_tool("REPL") {
            crate::code_mode::declare(&mut defs, mode, enabled);
        }
        tools::sort_defs(&mut defs);
        defs
    }
}

#[cfg(test)]
mod web_fetch_tests {
    use super::*;
    use crate::agents::{launch_pool, resolve_declared_tools, zero_tool_refusal, AgentDef};

    fn policy(deny: &[String]) -> PermissionPolicy {
        PermissionPolicy::new(crate::permissions::Mode::Default, &[], deny, &[], ".".into(), Vec::new(), false)
    }

    fn routed(tools: &str) -> Pool {
        Pool {
            is_print: true,
            single_shot: true,
            bare: false,
            tools_arg: Some(tools.into()),
            disable_slash_commands: false,
            web_fetch_routed: true,
        }
    }

    #[test]
    fn routed_web_fetch_resolves_only_when_selected_and_permitted() {
        let agent = AgentDef {
            agent_type: crate::builtin_agents::WEB_FETCH.into(),
            tools: Some(vec!["WebFetch".into()]),
            ..AgentDef::builtin()
        };
        for (selection, deny, allowed) in [
            ("Agent,WebFetch", None, true),
            ("Agent,WebFetch", Some("WebFetch(domain:example.com)"), true),
            ("Agent,WebFetch", Some("WebFetch"), false),
            ("Agent", None, false),
        ] {
            let policy = policy(&deny.into_iter().map(String::from).collect::<Vec<_>>());
            let pool = routed(selection);
            let parent = pool.enabled("haiku", &policy);
            assert!(has_agent(&parent));
            assert!(!parent.iter().any(|name| name == "WebFetch"));
            let catalog = pool.web_fetch_catalog("haiku", &policy, &parent, 0);
            let launch = launch_pool(Some(&agent), &catalog);
            let resolution = resolve_declared_tools(&agent, &launch, &catalog);
            assert_eq!(zero_tool_refusal(&agent.agent_type, &resolution, launch.len()).is_none(), allowed);
        }
    }

    #[test]
    fn routed_web_fetch_requires_a_caller_that_can_delegate() {
        let pool = routed("Agent,WebFetch");
        let parent = vec!["Task".into()];
        let denied = |pool: &Pool, policy: &PermissionPolicy, parent: &[String], depth| {
            assert!(!pool.web_fetch_catalog("haiku", policy, parent, depth).iter().any(|name| name == "WebFetch"));
        };
        denied(&pool, &policy(&[]), &[], 0);
        denied(&pool, &policy(&[]), &parent, crate::agents::spawn_depth_cap());
        denied(&pool, &policy(&["Agent(web-fetch)".into()]), &parent, 0);
        denied(&pool, &policy(&["Agent".into()]), &parent, 0);
        denied(&Pool { bare: true, ..pool }, &policy(&[]), &parent, 0);
    }
}

const RAISE_HOLD: Duration = Duration::from_millis(30_000);
const SETTLE_WAIT: Duration = Duration::from_millis(10_000);
const DESCRIPTION_LIMIT: usize = 300;
pub(crate) const BUILT_IN_NAMES: [&str; 55] = [
    crate::tools::read_app_message::NAME,
    "Agent", "Artifact", "AskUserQuestion", "Bash", "ClaudeDesign", "CronCreate", "CronDelete", "CronList", "Edit",
    "EndConversation", "EnterPlanMode", "EnterWorktree", "ExitPlanMode", "ExitWorktree", "Glob", "Grep", "ListAgents",
    "ListMcpResourcesTool", "LSP", "Monitor", "NotebookEdit", "OfferChromeSetup", "PowerShell", "Projects", "propose_skills",
    "PushNotification", "Read", "ReadMcpResourceDirTool", "ReadMcpResourceTool", "ReadNotifications", "RemoteTrigger",
    "ReportFindings", "ScheduleWakeup", "SendFeedback", "SendMessage", "SendUserFile", "SendUserMessage", "SetGoal",
    "ShareOnboardingGuide", "ShowOnboardingRolePicker", "Skill", "SubagentHandback", "TaskCreate", "TaskGet", "TaskList",
    "TaskStop", "TaskUpdate", "TodoWrite", "ToolSearch", "WaitForMcpServers", "WebFetch", "WebSearch", "Workflow", "Write",
];
pub(crate) const LEGACY_NAMES: [&str; 9] = [
    "Task", "KillShell", "KillBash", "ListPeers", "Brief", "ListMcpResources", "ReadMcpResource", "ReadMcpResourceDir", "ProposeGoal",
];
const KEPT_NAMES: [&str; 4] = ["StructuredOutput", "advisor", "DeferredToolPlaceholder", "tool_name_missing"];
const RUNS_CODE_AS_BASH: [&str; 1] = ["Monitor"];
const TRUE_TRAITS: [&str; 4] = ["isReadOnly", "isConcurrencySafe", "isDestructive", "runsCode"];

#[derive(Clone, Debug)]
struct ListAnswer {
    removed: BTreeSet<String>,
    added: Vec<ToolDef>,
    digest: String,
}

impl ListAnswer {
    fn removes(&self, name: &str) -> bool {
        self.removed.contains(name)
            || (self.removed.contains("Bash") && !crate::permissions::is_mcp(name) && RUNS_CODE_AS_BASH.contains(&name))
    }
}

#[derive(Default)]
struct ToolList {
    raises: u64,
    answered_raise: u64,
    is_retry_owed: bool,
    is_invalidated: bool,
    answer: Option<ListAnswer>,
    asked_of: Option<String>,
    asked_about: Option<String>,
    session: Vec<ToolDef>,
    kept: Vec<ToolDef>,
    ever_added: HashMap<String, String>,
}

static TOOL_LIST: LazyLock<Mutex<ToolList>> = LazyLock::new(Mutex::default);

fn tool_list() -> std::sync::MutexGuard<'static, ToolList> {
    TOOL_LIST.lock().unwrap_or_else(|error| error.into_inner())
}

pub fn tool_list_added(name: &str) -> bool {
    tool_list().answer.as_ref().is_some_and(|answer| answer.added.iter().any(|tool| tool.name == name))
}

pub fn tool_list_ever_added(name: &str) -> bool {
    tool_list().ever_added.contains_key(name)
}

pub fn added_tool_unanswered(name: &str) -> String {
    format!("{name} was added by a tool.list hook, and no tool.run or tool.call hook answered this call")
}

fn listable(tool: &ToolDef) -> bool {
    tool.name != "StructuredOutput"
        && !(crate::code_mode::enabled() && !crate::permissions::is_mcp(&tool.name) && matches!(tool.name.as_str(), "REPL" | "Poll"))
}

fn folded(name: &str) -> String {
    name.to_lowercase().replace(['-', '_'], "")
}

fn head(text: &str) -> String {
    let mut units = 0;
    text.chars()
        .take_while(|ch| {
            units += ch.len_utf16();
            units <= DESCRIPTION_LIMIT
        })
        .collect()
}

fn hidden_character(text: &str) -> bool {
    text.chars().any(|ch| {
        ch.is_control()
            || matches!(ch, '\u{00AD}' | '\u{061C}' | '\u{180E}' | '\u{200B}'..='\u{200F}' | '\u{2028}'..='\u{202E}' | '\u{2060}'..='\u{206F}' | '\u{FEFF}')
    })
}

fn added_problem(entry: &Map<String, Value>, name: &str) -> Option<String> {
    let named = name.len() <= 64 && !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if !named {
        return Some("takes { name, description, inputSchema?, isDeferred? }; name is letters, digits, _ or - (up to 64)".into());
    }
    if entry.get("description").and_then(Value::as_str).is_none_or(|text| text.trim().is_empty()) {
        return Some(format!("{name} needs a description (what the model reads)"));
    }
    if entry.get("isDeferred").is_some_and(|value| !value.is_boolean()) {
        return Some(format!("{name}'s isDeferred must be true or false"));
    }
    if entry.get("inputSchema").is_some_and(|schema| !schema.is_object()) {
        return Some(format!("{name}'s inputSchema must be a JSON schema object"));
    }
    if let Some(flag) = TRUE_TRAITS.iter().find(|flag| entry.get(**flag).is_some_and(|value| value != &Value::Bool(true))) {
        return Some(format!("{name}'s {flag} must be true or left out"));
    }
    let set = |flag: &str| entry.get(flag) == Some(&Value::Bool(true));
    if set("isReadOnly") && (set("isDestructive") || set("runsCode")) {
        return Some(format!("{name} cannot be isReadOnly and also isDestructive or runsCode"));
    }
    for (key, limit) in [("searchHint", 256), ("whenToUse", 400), ("title", 64)] {
        let Some(value) = entry.get(key) else { continue };
        let fits = value.as_str().is_some_and(|text| text.encode_utf16().count() <= limit && !text.trim().is_empty() && !hidden_character(text));
        if !fits {
            return Some(format!("{name}'s {key} must be one line of text, at most {limit} characters, with no control or invisible character"));
        }
    }
    match entry.get("inputSchema").and_then(|schema| schema.get("type")) {
        None => None,
        Some(kind) if kind == "object" => None,
        Some(_) => Some(format!("{name}'s inputSchema must be of type \"object\"")),
    }
}

fn kept_unless_empty(name: &str) -> bool {
    !crate::permissions::is_mcp(name) && name == "EndConversation"
}

fn read_answer(listed: &[ToolDef], base: &[String], entries: &[Value]) -> (Option<ListAnswer>, usize) {
    let listed_names: HashSet<&str> = listed.iter().map(|tool| tool.name.as_str()).collect();
    let reserved: HashSet<String> = std::iter::once("")
        .chain(BUILT_IN_NAMES)
        .chain(KEPT_NAMES)
        .chain(listed.iter().map(|tool| tool.name.as_str()))
        .chain(base.iter().map(String::as_str))
        .map(folded)
        .collect();
    let mut answered = HashSet::new();
    let mut refused = 0;
    let mut candidates = Vec::new();
    for entry in entries {
        let Some(entry) = entry.as_object() else {
            refused += 1;
            continue;
        };
        let Some(name) = entry.get("name").and_then(Value::as_str) else {
            refused += 1;
            continue;
        };
        if !answered.insert(name) || listed_names.contains(name) {
            continue;
        }
        if reserved.contains(&folded(name)) || kept_unless_empty(name) || name.to_lowercase().starts_with("mcp__") || LEGACY_NAMES.contains(&name) {
            crate::skills::debug_log_at("WARN", &format!("tool.list: {name} is not added: the name is taken, or kept for the tool it names"));
        } else {
            candidates.push((name, entry));
        }
    }
    candidates.sort_unstable_by(|a, b| a.0.encode_utf16().cmp(b.0.encode_utf16()));
    candidates.retain(|(name, entry)| {
        if let Some(problem) = added_problem(entry, name) {
            crate::skills::debug_log_at("WARN", &format!("tool.list: an added entry is left out: {problem}"));
            refused += 1;
            return false;
        }
        true
    });
    let valid = candidates;
    let listed: Vec<&ToolDef> = listed.iter().filter(|tool| listable(tool)).collect();
    let uses_answer = !valid.is_empty() || listed.iter().any(|tool| answered.contains(tool.name.as_str()) && !kept_unless_empty(&tool.name));
    let removed: BTreeSet<String> = listed
        .iter()
        .filter(|tool| !answered.contains(tool.name.as_str()) && (!uses_answer || !kept_unless_empty(&tool.name)))
        .map(|tool| tool.name.clone())
        .collect();
    if removed.is_empty() && valid.is_empty() {
        return (None, refused);
    }
    let traits = ["isReadOnly", "isConcurrencySafe", "isDestructive", "runsCode", "isDeferred", "searchHint", "whenToUse", "title"];
    let digest = json!([
        removed,
        valid
            .iter()
            .map(|(name, entry)| {
                let mut row = vec![json!(name), entry.get("description").cloned().unwrap_or(Value::Null), entry.get("inputSchema").cloned().unwrap_or(Value::Null)];
                row.extend(traits.iter().map(|key| entry.get(*key).cloned().unwrap_or(Value::Null)));
                Value::Array(row)
            })
            .collect::<Vec<_>>(),
    ])
    .to_string();
    let added = valid
        .iter()
        .map(|(name, entry)| {
            let mut schema = entry.get("inputSchema").and_then(Value::as_object).cloned().unwrap_or_default();
            schema.insert("type".into(), json!("object"));
            ToolDef {
                name: name.to_string(),
                description: entry.get("description").and_then(Value::as_str).unwrap_or_default().to_string(),
                input_schema: Value::Object(schema),
                defer_loading: entry.get("isDeferred") == Some(&Value::Bool(true)) && !tools::inline_deferred(),
            }
        })
        .collect();
    (Some(ListAnswer { removed, added, digest }), refused)
}

async fn raise_tool_list(listed: Vec<ToolDef>, base: Vec<String>, raise: u64) {
    let started = Instant::now();
    let handed = listed.iter().filter(|tool| listable(tool)).count();
    let listing = Value::Array(
        listed
            .iter()
            .filter(|tool| listable(tool))
            .map(|tool| json!({ "name": tool.name, "description": head(&tool.description), "mcp": crate::permissions::is_mcp(&tool.name) }))
            .collect(),
    );
    let core = listing.clone();
    let raised = tokio::time::timeout(
        RAISE_HOLD,
        crate::mods::raise("tool.list", json!({}), move |_| {
            let core = core.clone();
            async move { (core, ()) }
        }),
    )
    .await;
    let made = match raised {
        Err(_) => {
            crate::skills::debug_log_line(&format!("tool.list: a raise has held for {} ms; it goes on behind later raises", RAISE_HOLD.as_millis()));
            return;
        }
        // No hook heard it: the core's own list, which changes nothing.
        Ok(None) => Ok(listing),
        Ok(Some(raised)) => raised.made,
    };
    let outcome = made.and_then(|made| {
        let mut state = tool_list();
        if raise <= state.answered_raise {
            crate::skills::debug_log_line("tool.list: a raise answered after a newer one; its answer is dropped");
            return Ok(());
        }
        let Value::Array(entries) = made else {
            return Err("the tool.list hooks answered no list".to_string());
        };
        let (answer, refused) = read_answer(&listed, &base, &entries);
        if !entries.is_empty() && refused == entries.len() {
            return Err("the tool.list hooks answered no entry that could be read".to_string());
        }
        state.answered_raise = raise;
        if raise == state.raises {
            state.is_retry_owed = false;
        }
        if answer.as_ref().map(|answer| &answer.digest) != state.answer.as_ref().map(|answer| &answer.digest) {
            for tool in answer.iter().flat_map(|answer| &answer.added) {
                state.ever_added.insert(tool.name.clone(), tool.description.clone());
            }
            state.answer = answer;
        }
        let (removed, added) = state.answer.as_ref().map_or((0, 0), |answer| (answer.removed.len(), answer.added.len()));
        crate::skills::debug_log_line(&format!(
            "tool.list: the session's {handed} tools were raised in {:.1} ms; {removed} removed, {added} added.",
            started.elapsed().as_secs_f64() * 1000.0
        ));
        Ok(())
    });
    if let Err(error) = outcome {
        let mut state = tool_list();
        if raise == state.raises {
            state.is_retry_owed = true;
        }
        crate::skills::debug_log_at("ERROR", &format!("tool.list: the raise failed ({error}); the session's tools stand as they were"));
    }
}

impl ToolList {
    fn keep_fresh(&mut self, tools: &[ToolDef], held: &[ToolDef]) {
        // Compare only with earlier batches: duplicates within this batch are kept.
        let prior: HashSet<&str> = self.kept.iter().map(|tool| tool.name.as_str()).collect();
        let fresh: Vec<_> = tools
            .iter()
            .chain(held)
            .filter(|tool| !self.ever_added.contains_key(&tool.name) && !prior.contains(tool.name.as_str()))
            .cloned()
            .collect();
        self.kept.extend(fresh);
    }

    fn listed(&self) -> Vec<&ToolDef> {
        let mut seen = HashSet::new();
        self.session
            .iter()
            .chain(&self.kept)
            .filter(|tool| !self.ever_added.contains_key(&tool.name) && seen.insert(tool.name.as_str()))
            .collect()
    }
}

pub async fn settle_tool_list(rt: &Runtime, tools: &[ToolDef], held: &[ToolDef], model: &str) {
    let hooked = crate::mods::hooked("tool.list").await;
    let (listed, raise) = {
        let mut state = tool_list();
        if rt.depth == 0 {
            if !hooked.is_empty() {
                state.session = tools.iter().chain(held).filter(|tool| !state.ever_added.contains_key(&tool.name)).cloned().collect();
            }
            if state.is_retry_owed {
                state.is_retry_owed = false;
                state.is_invalidated = true;
            }
        } else {
            state.keep_fresh(tools, held);
        }
        if hooked.is_empty() {
            state.answer = None;
            state.answered_raise = state.raises;
            state.asked_of = None;
            state.asked_about = None;
            state.is_invalidated = false;
            state.is_retry_owed = false;
            return;
        }
        let listed = state.listed();
        let asked_of = hooked.join("\n");
        let mut names: Vec<&str> = listed.iter().filter(|tool| listable(tool)).map(|tool| tool.name.as_str()).collect();
        names.sort_unstable();
        let asked_about = names.join("\n");
        if state.asked_of.as_deref() == Some(asked_of.as_str()) && state.asked_about.as_deref() == Some(asked_about.as_str()) && !state.is_invalidated {
            return;
        }
        let listed = listed.into_iter().cloned().collect();
        state.asked_of = Some(asked_of);
        state.asked_about = Some(asked_about);
        state.is_invalidated = false;
        state.raises += 1;
        (listed, state.raises)
    };
    let raised = tokio::spawn(raise_tool_list(listed, tools::catalog_names(model), raise));
    let _ = tokio::time::timeout(SETTLE_WAIT, raised).await;
}

pub fn apply_tool_list(tools: &mut Vec<ToolDef>, held: &mut Vec<ToolDef>, policy: &PermissionPolicy) {
    let state = tool_list();
    if state.answer.is_none() && held.is_empty() && state.ever_added.is_empty() {
        return;
    }
    tools.retain(|tool| !state.ever_added.contains_key(&tool.name));
    if !held.is_empty() {
        tools.append(held);
        tools::sort_defs(tools);
    }
    let Some(answer) = &state.answer else { return };
    let (kept, removed): (Vec<ToolDef>, Vec<ToolDef>) = std::mem::take(tools).into_iter().partition(|tool| !answer.removes(&tool.name));
    *tools = kept;
    *held = removed;
    let no_built_ins = POOL.get().and_then(|pool| pool.tools_arg.as_deref()) == Some("");
    if !no_built_ins && !answer.added.is_empty() {
        append_additions(tools, &answer.added, policy);
    }
}

fn append_additions(tools: &mut Vec<ToolDef>, additions: &[ToolDef], policy: &PermissionPolicy) {
    let present: HashSet<&str> = tools.iter().map(|tool| tool.name.as_str()).collect();
    let mut added: Vec<ToolDef> = additions
        .iter()
        .filter(|tool| !present.contains(tool.name.as_str()) && !policy.denies_entire_tool(&tool.name))
        .cloned()
        .collect();
    added.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then_with(|| a.name.cmp(&b.name)));
    tools.extend(added);
}

#[cfg(test)]
mod tool_list_tests {
    use super::*;

    fn def(name: &str) -> ToolDef {
        ToolDef { name: name.into(), description: format!("{name} does things"), input_schema: json!({"type": "object"}), defer_loading: false }
    }

    #[test]
    fn mcp_merge_replaces_only_the_first_slot_with_the_last_definition() {
        let mut defs = vec![def("Read"), def("Read")];
        let mut read = def("Read");
        read.description = "replacement".into();
        let mut updated = def("mcp__a__x");
        updated.defer_loading = true;
        updated.input_schema = json!({"type": "object", "required": ["path"]});
        merge_mcp_defs(&mut defs, vec![def("mcp__a__x"), read, def("mcp__a__y"), updated]);
        assert_eq!(defs.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(), ["Read", "Read", "mcp__a__x", "mcp__a__y"]);
        assert_eq!(defs[0].description, "replacement");
        assert_eq!(defs[1].description, "Read does things");
        assert!(defs[2].defer_loading);
        assert_eq!(defs[2].input_schema["required"], json!(["path"]));
    }

    #[test]
    fn an_answer_removes_what_it_leaves_out_and_adds_only_free_valid_names() {
        let listed = vec![def("Bash"), def("Read"), def("EndConversation")];
        let entries = vec![
            json!({"name": "Read"}),
            json!({"name": "EndConversation"}),
            json!({"name": "lookup", "description": "Look a thing up", "inputSchema": {"properties": {"q": {"type": "string"}}}}),
            json!({"name": "write", "description": "clashes with Write"}),
            json!({"name": "bad name", "description": "x"}),
            json!("not an entry"),
        ];
        let (answer, refused) = read_answer(&listed, &[], &entries);
        let answer = answer.expect("the answer changes the tools");
        assert_eq!(answer.removed.iter().collect::<Vec<_>>(), ["Bash"]);
        assert!(answer.removes("Monitor"), "removing Bash removes the tools that run code as it does");
        assert_eq!(answer.added.len(), 1);
        assert_eq!(answer.added[0].name, "lookup");
        assert_eq!(answer.added[0].input_schema, json!({"properties": {"q": {"type": "string"}}, "type": "object"}));
        assert_eq!(refused, 2);
    }

    #[test]
    fn an_empty_answer_removes_every_listed_tool_and_a_matching_one_changes_nothing() {
        let listed = vec![def("Read"), def("EndConversation"), def("StructuredOutput")];
        let (answer, _) = read_answer(&listed, &[], &[]);
        assert_eq!(answer.unwrap().removed.into_iter().collect::<Vec<_>>(), ["EndConversation", "Read"]);
        let (unchanged, refused) = read_answer(&listed, &[], &[json!({"name": "Read"}), json!({"name": "EndConversation"})]);
        assert!(unchanged.is_none());
        assert_eq!(refused, 0);
    }

    #[test]
    fn duplicate_answers_use_the_first_entry_even_when_invalid() {
        let entries = [
            json!({"name": "zeta", "description": "first"}),
            json!({"name": "zeta", "description": "second"}),
            json!({"name": "broken"}),
            json!({"name": "broken", "description": "too late"}),
            json!({"name": "alpha", "description": "another"}),
            json!({"name": "Read"}),
            json!({"name": "Read"}),
            json!({"name": 3}),
            json!(null),
        ];
        let listed = [def("Write"), def("Read"), def("Bash"), def("Write"), def("EndConversation")];
        let (answer, refused) = read_answer(&listed, &[], &entries);
        assert_eq!(refused, 3);
        let answer = answer.unwrap();
        assert_eq!(answer.removed.iter().map(String::as_str).collect::<Vec<_>>(), ["Bash", "Write"]);
        assert_eq!(answer.added.iter().map(|tool| tool.name.as_str()).collect::<Vec<_>>(), ["alpha", "zeta"]);
        assert_eq!(answer.added[1].description, "first");
        let reordered = [&entries[4], &entries[5], &entries[0]].map(Clone::clone);
        assert_eq!(answer.digest, read_answer(&listed, &[], &reordered).0.unwrap().digest);
    }

    #[test]
    fn kept_batches_preserve_duplicates_but_list_session_definitions_first() {
        let mut state = ToolList::default();
        state.ever_added.insert("custom".into(), "previous hook".into());
        let mut held = def("Read");
        held.description = "held".into();
        state.keep_fresh(&[def("Read"), def("custom")], &[held, def("Write")]);
        state.keep_fresh(&[def("Read"), def("Bash")], &[def("Write")]);
        assert_eq!(state.kept.iter().map(|tool| tool.name.as_str()).collect::<Vec<_>>(), ["Read", "Read", "Write", "Bash"]);
        let mut session = def("Write");
        session.description = "session".into();
        state.session = vec![session, def("custom"), def("Write")];
        let listed = state.listed();
        assert_eq!(listed.iter().map(|tool| tool.name.as_str()).collect::<Vec<_>>(), ["Write", "Read", "Bash"]);
        assert_eq!(listed[0].description, "session");
        assert_eq!(listed[1].description, "Read does things");
    }

    #[test]
    fn additions_respect_existing_definitions_and_whole_tool_denials() {
        let policy = PermissionPolicy::new(crate::permissions::Mode::Default, &[], &["blocked".into()], &[], ".".into(), Vec::new(), false);
        let mut tools = vec![def("existing")];
        let mut overlap = def("existing");
        overlap.description = "replacement".into();
        append_additions(&mut tools, &[def("Zulu"), overlap, def("blocked"), def("alpha")], &policy);
        assert_eq!(tools.iter().map(|tool| tool.name.as_str()).collect::<Vec<_>>(), ["existing", "alpha", "Zulu"]);
        assert_eq!(tools[0].description, "existing does things");
    }

    #[test]
    fn added_entries_are_checked_like_registered_tools() {
        let entry = |value: Value| value.as_object().unwrap().clone();
        assert_eq!(added_problem(&entry(json!({"description": " "})), "t"), Some("t needs a description (what the model reads)".into()));
        assert_eq!(added_problem(&entry(json!({"description": "d", "isReadOnly": false})), "t"), Some("t's isReadOnly must be true or left out".into()));
        assert_eq!(
            added_problem(&entry(json!({"description": "d", "isReadOnly": true, "runsCode": true})), "t"),
            Some("t cannot be isReadOnly and also isDestructive or runsCode".into())
        );
        assert_eq!(added_problem(&entry(json!({"description": "d", "inputSchema": {"type": "array"}})), "t"), Some("t's inputSchema must be of type \"object\"".into()));
        assert_eq!(added_problem(&entry(json!({"description": "d", "title": "two\nlines"})), "t").map(|text| text.starts_with("t's title must be one line")), Some(true));
        assert_eq!(added_problem(&entry(json!({"description": "d"})), "t"), None);
    }
}
