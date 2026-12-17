use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, RwLock};

use serde_json::{json, Value};

use crate::agents::{AgentDef, AgentSource};

pub const DEFAULT_AGENT: &str = "claude";

const CLAUDE_PROMPT: &str = include_str!("../assets/main_agent/claude.txt");
const STATUSLINE_PROMPT: &str = include_str!("../assets/main_agent/statusline_setup.txt");
const EXPLORE_PROMPT: &str = include_str!("../assets/subagent/explore.txt");
const PLAN_PROMPT: &str = include_str!("../assets/subagent/plan.txt");
const GENERAL_PURPOSE_PROMPT: &str = include_str!("../assets/subagent/general_purpose.txt");

pub fn statusline_prompt() -> String {
    statusline_prompt_for(&crate::config::config_dir(), crate::platform::home_dir().as_deref())
}

fn statusline_prompt_for(dir: &Path, home: Option<&Path>) -> String {
    let shown = match home.and_then(|home| dir.strip_prefix(home).ok().map(Path::to_path_buf)) {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Some(rest) => format!("~/{}", rest.display()),
        None => dir.display().to_string(),
    }
    .replace('\\', "/");
    STATUSLINE_PROMPT.replace("~/.claude/settings.json", &format!("{shown}/settings.json"))
}

fn seatable(agent: &&AgentDef) -> bool {
    !crate::builtin_agents::is_web_fetch(agent)
}

static SEATED: RwLock<Option<Arc<AgentDef>>> = RwLock::new(None);
static SETTING: OnceLock<String> = OnceLock::new();
static STRICT_MCP: AtomicBool = AtomicBool::new(false);
static LAUNCHED: RwLock<Option<Arc<AgentDef>>> = RwLock::new(None);

pub fn current() -> Option<Arc<AgentDef>> {
    SEATED.read().ok().and_then(|seat| seat.clone())
}

fn seat(agent: Option<AgentDef>) {
    crate::hooks::replace_main_agent_hooks(
        agent.as_ref().and_then(|agent| crate::agent_hooks::registered(agent, crate::agent_hooks::Surface::MainThread)),
    );
    if let Ok(mut seat) = SEATED.write() {
        *seat = agent.map(Arc::new);
    }
}

pub fn banner_name() -> Option<String> {
    current().map(|agent| agent.agent_type.clone()).or_else(|| SETTING.get().cloned())
}

fn available(agents: &[AgentDef]) -> Vec<&str> {
    agents.iter().map(|agent| agent.agent_type.as_str()).collect()
}

fn lookup(agents: &[AgentDef], name: &str) -> Option<AgentDef> {
    let suffix = format!(":{name}");
    let found = agents.iter().filter(seatable).find(|agent| agent.agent_type == name)
        .or_else(|| agents.iter().filter(seatable).find(|agent| agent.agent_type.ends_with(&suffix)))
        .cloned();
    if found.is_none() {
        crate::skills::debug_log_line(&format!(
            "Warning: agent \"{name}\" not found. Available agents: {}. Using default behavior.",
            available(agents).join(", "),
        ));
    }
    found
}

pub struct Launch<'a> {
    pub flag: Option<&'a str>,
    pub setting: Option<&'a str>,
    pub stream_json_input: bool,
    pub resuming: bool,
    pub interactive: bool,
    pub strict_mcp_config: bool,
}

pub fn seat_at_launch(cwd: &Path, launch: Launch<'_>) -> Result<(), String> {
    STRICT_MCP.store(launch.strict_mcp_config, Ordering::Relaxed);
    crate::builtin_agents::set_print_mode(!launch.interactive);
    crate::config::set_interactive_session(launch.interactive);
    if let Some(setting) = launch.setting {
        let _ = SETTING.set(setting.to_string());
    }
    let agents = crate::agents::discover(cwd);
    let seated = match launch.flag {
        Some(name) => {
            let found = lookup(&agents, name);
            let respawn = crate::env_registry::env_bool("CLAUDE_BG_POST_CLEAR_RESPAWN");
            if found.is_none() && !launch.stream_json_input && name != DEFAULT_AGENT && !launch.resuming && !respawn {
                let names = available(&agents);
                let listed = if names.is_empty() { "(none)".to_string() } else { names.join(", ") };
                return Err(format!("--agent '{name}' not found. Available agents: {listed}"));
            }
            found
        }
        None => launch.setting.and_then(|name| lookup(&agents, name)),
    };
    if !launch.stream_json_input {
        if let Some(message) = seated.as_ref().and_then(crate::agent_hooks::earlier_trust_refusal) {
            return Err(message);
        }
    }
    seat(seated);
    if let Ok(mut launched) = LAUNCHED.write() {
        *launched = current();
    }
    Ok(())
}

pub fn resume_mid_session(records: &[Value], cwd: &Path) -> Resumed {
    let launched = LAUNCHED.read().ok().and_then(|launched| launched.clone());
    seat(launched.map(|agent| (*agent).clone()));
    restore(records, cwd, false, false)
}

#[derive(Default)]
pub struct Resumed {
    pub setting: Option<String>,
    pub model: Option<String>,
    pub warning: Option<String>,
    pub refusal: Option<String>,
}

pub fn restore(records: &[Value], cwd: &Path, stream_input: bool, explicit_flag: bool) -> Resumed {
    let setting = records.iter().rev()
        .find(|record| record.get("type").and_then(Value::as_str) == Some("agent-setting"))
        .and_then(|record| record.get("agentSetting").and_then(Value::as_str))
        .filter(|name| !name.is_empty())
        .map(str::to_string);
    let mut resumed = Resumed { setting: setting.clone(), ..Resumed::default() };
    let Some(name) = setting else { return resumed };
    if current().is_some() || (stream_input && explicit_flag) {
        return resumed;
    }
    let loud = !stream_input;
    match crate::agents::discover(cwd).into_iter().filter(|agent| seatable(&agent)).find(|agent| agent.agent_type == name) {
        Some(agent) => {
            if !stream_input {
                resumed.refusal = crate::agent_hooks::earlier_trust_refusal(&agent);
                if resumed.refusal.is_some() {
                    return resumed;
                }
            }
            resumed.model = agent.model.clone().filter(|model| !model.eq_ignore_ascii_case("inherit"));
            seat(Some(agent));
        }
        None => {
            crate::skills::debug_log_line(&format!(
                "Resumed session had agent \"{name}\" but it is no longer available. Using default behavior."
            ));
            if name != DEFAULT_AGENT && loud {
                resumed.warning = Some(format!(
                    "This session was running agent '{name}', which is no longer available (no agent by that name in {}). Continuing with the default tools and system prompt \u{2014} the agent's tool restrictions no longer apply. To restore it, re-create the agent, or resume with an explicit --agent <name>.",
                    cwd.display(),
                ));
            }
        }
    }
    resumed
}

pub fn model() -> Option<String> {
    current()?.model.clone().filter(|model| !model.eq_ignore_ascii_case("inherit"))
}

pub fn deny_rules() -> Vec<String> {
    current().and_then(|agent| agent.disallowed_tools.clone()).unwrap_or_default()
}

pub fn permission_mode() -> Option<String> {
    current()?.permission_mode.clone()
}

pub enum Prompt {
    Replace(String),
    Append(&'static str),
}

pub fn prompt(cwd: &Path) -> Option<Prompt> {
    let agent = current()?;
    if agent.source == AgentSource::BuiltIn {
        if crate::builtin_agents::print_mode() {
            return None;
        }
        return match agent.agent_type.as_str() {
            DEFAULT_AGENT => Some(Prompt::Append(CLAUDE_PROMPT)),
            "Explore" => Some(Prompt::Replace(crate::embedded_search::prompt_wording(EXPLORE_PROMPT).into_owned())),
            "Plan" => Some(Prompt::Replace(crate::embedded_search::prompt_wording(PLAN_PROMPT).into_owned())),
            "general-purpose" => Some(Prompt::Replace(GENERAL_PURPOSE_PROMPT.to_string())),
            "statusline-setup" => Some(Prompt::Replace(statusline_prompt())),
            _ => crate::agents::system_prompt(&agent, cwd).map(Prompt::Replace),
        };
    }
    crate::agents::system_prompt(&agent, cwd).map(|text| text.trim().to_string()).filter(|text| !text.is_empty()).map(Prompt::Replace)
}

pub fn launch_prompt(prompt: Option<String>) -> Option<String> {
    let Some(initial) = current().and_then(|agent| agent.initial_prompt.clone()) else { return prompt };
    Some(match prompt {
        Some(intent) if initial.contains("{{intent}}") => initial.replace("{{intent}}", &intent),
        Some(intent) if !intent.is_empty() => format!("{initial}\n\n{intent}"),
        _ => initial,
    })
}

fn rule_tool(rule: &str) -> (&str, bool) {
    match rule.find('(').filter(|_| rule.ends_with(')')) {
        Some(open) => (rule[..open].trim(), open + 2 < rule.len()),
        None => (rule.trim(), false),
    }
}

fn canonical(name: &str) -> &str {
    if name == "Task" { "Agent" } else { name }
}

fn covers_server(rule: &str, tool: &str) -> bool {
    let Some(server) = rule.strip_prefix("mcp__") else { return false };
    let server = server.strip_suffix("__*").unwrap_or(server);
    if server.contains("__") || !tool.starts_with("mcp__") {
        return false;
    }
    server == "*" || tool.strip_prefix("mcp__").is_some_and(|rest| rest.strip_prefix(server).is_some_and(|tail| tail.starts_with("__")))
}

fn grants_all(tools: &[String]) -> bool {
    tools.iter().any(|tool| tool == "*")
        && tools.iter().filter(|tool| *tool != "*").all(|tool| matches!(rule_tool(tool), ("Agent" | "Task", true)))
}

pub fn keeps_tool(agent: &AgentDef, name: &str) -> bool {
    if name == "DeferredToolPlaceholder" {
        return true;
    }
    let disallowed = agent.disallowed_tools.as_deref().unwrap_or_default().iter().any(|rule| {
        let (tool, content) = rule_tool(rule);
        !content && (canonical(tool) == canonical(name) || covers_server(tool, name))
    });
    if disallowed {
        return false;
    }
    match agent.tools.as_deref() {
        None => true,
        Some(tools) if grants_all(tools) => true,
        Some(tools) => tools.iter().any(|rule| {
            let (tool, _) = rule_tool(rule);
            canonical(tool) == canonical(name) || covers_server(tool, name)
        }),
    }
}

pub fn mcp_config() -> Option<Value> {
    let agent = current()?;
    if crate::agent_hooks::inline_mcp_servers_held(&agent, crate::agent_hooks::Surface::MainThread) {
        return None;
    }
    if STRICT_MCP.load(Ordering::Relaxed) && agent.source != AgentSource::Cli {
        return None;
    }
    let mut servers = serde_json::Map::new();
    for spec in agent.mcp_servers.iter().filter_map(Value::as_object) {
        if spec.len() != 1 {
            crate::skills::debug_log_line(&format!(
                "[Agent: {}] Invalid MCP server spec: expected exactly one key", agent.agent_type,
            ));
            continue;
        }
        if let Some((name, config)) = spec.iter().next() {
            servers.insert(name.clone(), config.clone());
        }
    }
    (!servers.is_empty()).then(|| json!({ "mcpServers": servers }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(tools: Option<&[&str]>, disallowed: Option<&[&str]>) -> AgentDef {
        let list = |items: &[&str]| items.iter().map(|item| item.to_string()).collect();
        AgentDef {
            agent_type: "auditor".into(), when_to_use: "Check".into(), when_to_use_lean: None,
            tools: tools.map(list), disallowed_tools: disallowed.map(list), model: None,
            prompt: Some("  body  ".into()), max_turns: None, omit_claude_md: false, skills: Vec::new(),
            initial_prompt: None, color: None, mcp_servers: Vec::new(), hooks: None, memory: None, permission_mode: None,
            source: AgentSource::Project, path: None,
            ..AgentDef::builtin()
        }
    }

    #[test]
    fn tool_pool_follows_lists_and_server_patterns() {
        let open = agent(Some(&["*", "Agent(Explore)"]), Some(&["Write", "Bash(rm:*)", "mcp__slack"]));
        assert!(open.tools.as_deref().is_some_and(grants_all));
        assert!(keeps_tool(&open, "Read") && keeps_tool(&open, "Bash"));
        assert!(!keeps_tool(&open, "Write") && !keeps_tool(&open, "mcp__slack__post"));
        assert!(keeps_tool(&open, "mcp__slackbot__post"));
        let narrow = agent(Some(&["Read", "Task", "mcp__fixture__*", "Bash(git:*)"]), None);
        for kept in ["Read", "Agent", "mcp__fixture__inspect", "Bash"] {
            assert!(keeps_tool(&narrow, kept), "{kept}");
        }
        for dropped in ["Edit", "mcp__other__inspect", "WebFetch"] {
            assert!(!keeps_tool(&narrow, dropped), "{dropped}");
        }
        assert!(!agent(Some(&["*", "Read"]), None).tools.as_deref().is_some_and(grants_all));
    }

    #[test]
    fn plugin_agents_resolve_by_suffix_after_exact_types() {
        let mut plugin = agent(None, None);
        plugin.agent_type = "kit:auditor".into();
        let mut exact = agent(None, None);
        exact.agent_type = "auditor".into();
        assert_eq!(lookup(&[plugin.clone(), exact], "auditor").unwrap().agent_type, "auditor");
        assert_eq!(lookup(&[plugin], "auditor").unwrap().agent_type, "kit:auditor");
        let mut web_fetch = AgentDef::builtin();
        web_fetch.agent_type = crate::builtin_agents::WEB_FETCH.into();
        assert!(lookup(&[web_fetch.clone()], "web-fetch").is_none());
        assert_eq!(available(&[agent(None, None), web_fetch]), vec!["auditor", "web-fetch"]);
    }

    #[test]
    fn the_statusline_agent_writes_to_the_config_dir_it_reads() {
        let home = Path::new("/home/ann");
        let moved = statusline_prompt_for(Path::new("/home/ann/cfg/claude"), Some(home));
        assert!(moved.contains("If ~/cfg/claude/settings.json is a symlink, update the target file instead."));
        assert!(!moved.contains("~/.claude/settings.json"));
        let outside = statusline_prompt_for(Path::new("/srv/claude"), Some(home));
        assert!(outside.contains("/srv/claude/settings.json"));
        assert!(statusline_prompt_for(Path::new("/home/ann/.claude"), Some(home)) == STATUSLINE_PROMPT);
    }
}
