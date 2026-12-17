use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::agents::{AgentDef, AgentSource};

pub const GUIDE: &str = "claude-code-guide";
pub const WEB_FETCH: &str = "web-fetch";

const GUIDE_WHEN_TO_USE: &str = "Use this agent when the user asks questions (\"Can Claude...\", \"Does Claude...\", \"How do I...\") about: (1) Claude Code (the CLI tool) - features, hooks, slash commands, MCP servers, settings, IDE integrations, keyboard shortcuts; (2) Claude Agent SDK - building custom agents; (3) Claude API (formerly Anthropic API) - Messages API for directly passing messages to Claude, Tool Runner (`client.beta.messages.tool_runner`) for running an agentic loop over your own tools, manual tool-use loops, Managed Agents for server-hosted agents with a managed sandbox, prompt caching, and general Anthropic SDK usage; (4) Claude Tag (Claude in Slack) - what it is, setting it up for a Slack workspace, `/install-slack-app`; (5) `claude plugin eval` (writing and running plugin eval suites, its JSON/report, sandbox, CI) and the `/skill-doctor` report. **IMPORTANT:** Before spawning a new agent, check if there is already a running or recently completed claude-code-guide agent that you can continue via SendMessage.";

const GUIDE_PROMPT: &str = include_str!("../assets/main_agent/claude_code_guide.txt");
const PLUGIN_EVAL_REFERENCE: &str = include_str!("../assets/main_agent/plugin_eval_quickref.md");
pub const WEB_FETCH_PROMPT: &str = include_str!("../assets/subagent/web_fetch.txt");
const WEB_FETCH_WHEN_TO_USE: &str = include_str!("../assets/subagent/web_fetch_when_to_use.txt");

static PRINT_MODE: AtomicBool = AtomicBool::new(false);

pub fn set_print_mode(on: bool) {
    PRINT_MODE.store(on, Ordering::Relaxed);
}

pub fn print_mode() -> bool {
    PRINT_MODE.load(Ordering::Relaxed)
}

pub(crate) fn sdk_entrypoint() -> bool {
    let print = PRINT_MODE.load(Ordering::Relaxed);
    match crate::runtime_env::var("CLAUDE_CODE_ENTRYPOINT").ok().filter(|value| !value.is_empty()).as_deref() {
        None | Some("cli") => print,
        Some(entrypoint) => matches!(entrypoint, "sdk-ts" | "sdk-py" | "sdk-cli"),
    }
}

pub fn web_fetch_enabled() -> bool {
    static POLICY_ALLOWED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let requested = crate::env_registry::env_tri("CLAUDE_CODE_WEB_FETCH_AGENT").unwrap_or_else(|| {
        crate::config::growthbook_feature("tengu_clever_orbit") == Some(serde_json::Value::Bool(true))
    });
    if !requested
        || crate::env_registry::env_bool("CLAUDE_CODE_SIMPLE")
        || crate::env_registry::env_bool("CLAUDE_CODE_DISABLE_WEB_FETCH")
    {
        return false;
    }
    let allowed = match POLICY_ALLOWED.get() {
        Some(allowed) => *allowed,
        None => {
            let allowed = crate::policy_limits::allowed("allow_web_fetch");
            if crate::policy_limits::has_verdict() {
                let _ = POLICY_ALLOWED.set(allowed);
            }
            allowed
        }
    };
    allowed && crate::coordinator::builtin_set() == crate::coordinator::BuiltinSet::Default
}

pub fn is_web_fetch(agent: &AgentDef) -> bool {
    agent.source == AgentSource::BuiltIn && agent.agent_type == WEB_FETCH
}

pub fn runs_as_defined(agent: &AgentDef) -> bool {
    agent.source == AgentSource::BuiltIn && matches!(agent.agent_type.as_str(), GUIDE | WEB_FETCH | "statusline-setup" | crate::coordinator::WORKER)
}

pub(crate) fn available(agent: &AgentDef, rt: &crate::tools::Runtime) -> bool {
    if agent.source != AgentSource::BuiltIn {
        return true;
    }
    if is_web_fetch(agent) {
        return crate::tool_pool::web_fetch_available(rt);
    }
    if agent.agent_type != "statusline-setup" {
        return true;
    }
    let policy = rt.policy.lock().unwrap_or_else(|error| error.into_inner());
    policy.denied_agent_type(&agent.agent_type).is_none()
        && agent.tools.iter().flatten().any(|name| rt.enabled_tools.contains(name) && !policy.denies_entire_tool(name))
}

pub fn web_fetch_routed(pool_has_agent: bool, policy: &crate::permissions::PermissionPolicy, depth: usize, cwd: &Path) -> bool {
    let restricted = crate::env_registry::env_bool("CLAUDE_CODE_RESTRICTED");
    web_fetch_enabled()
        && !(restricted && policy.denies_entire_tool("WebFetch"))
        && pool_has_agent
        && depth < crate::agents::spawn_depth_cap()
        && !policy.denies_entire_tool("Agent")
        && policy.denied_agent_type(WEB_FETCH).is_none()
        && crate::agents::discover(cwd).iter().find(|agent| agent.agent_type == WEB_FETCH).is_some_and(is_web_fetch)
}

pub fn definitions() -> Vec<AgentDef> {
    match crate::coordinator::builtin_set() {
        crate::coordinator::BuiltinSet::None => return Vec::new(),
        crate::coordinator::BuiltinSet::Coordinator => return vec![crate::coordinator::worker_agent()],
        crate::coordinator::BuiltinSet::Default => {}
    }
    let mut out = Vec::new();
    let safe = crate::runtime_env::var("CLAUDE_CODE_SAFE_MODE")
        .is_ok_and(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
        || crate::argv::args().any(|arg| arg == "--safe-mode");
    if !safe {
        out.push(AgentDef {
            agent_type: "statusline-setup".into(),
            when_to_use: "Use this agent to configure the user's Claude Code status line setting.".into(),
            tools: Some(vec!["Read".into(), "Edit".into()]),
            model: Some("sonnet".into()),
            color: Some("orange".into()),
            ..AgentDef::builtin()
        });
    }
    if web_fetch_enabled() {
        out.push(AgentDef {
            agent_type: WEB_FETCH.into(),
            when_to_use: WEB_FETCH_WHEN_TO_USE.replace("{CACHE_TTL}", &crate::tools::web_prompt::cache_ttl_text()),
            tools: Some(vec!["WebFetch".into()]),
            model: Some("inherit".into()),
            max_turns: Some(15),
            omit_claude_md: true,
            color: Some("blue".into()),
            ..AgentDef::builtin()
        });
    }
    if !sdk_entrypoint() {
        out.push(AgentDef {
            agent_type: GUIDE.into(),
            when_to_use: GUIDE_WHEN_TO_USE.into(),
            tools: Some(crate::embedded_search::guide_tools()),
            model: Some("haiku".into()),
            permission_mode: Some("dontAsk".into()),
            ..AgentDef::builtin()
        });
    }
    out
}

pub fn prompt(agent: &AgentDef, cwd: &Path) -> Option<String> {
    if agent.source != AgentSource::BuiltIn {
        return None;
    }
    match agent.agent_type.as_str() {
        GUIDE => Some(guide_prompt(cwd)),
        "statusline-setup" => Some(crate::main_agent::statusline_prompt()),
        WEB_FETCH => Some(WEB_FETCH_PROMPT.to_string()),
        crate::coordinator::WORKER => Some(crate::coordinator::worker_prompt()),
        _ => None,
    }
}

fn feedback_line() -> &'static str {
    let feedback_off = ["DISABLE_FEEDBACK_COMMAND", "DISABLE_BUG_COMMAND", "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC"]
        .iter()
        .any(|name| crate::config::env_flag(name) == Some(true));
    if crate::tips::provider() != "firstParty" || feedback_off || !crate::policy_limits::allowed("allow_product_feedback") {
        "- When you cannot find an answer or the feature doesn't exist, direct the user to report the issue at https://github.com/anthropics/claude-code/issues"
    } else {
        "- When you cannot find an answer or the feature doesn't exist, direct the user to use /feedback to report a feature request or bug"
    }
}

pub(crate) fn plugin_eval_available() -> bool {
    crate::config::growthbook_feature("tengu_sharded_snowflake") != Some(serde_json::Value::Bool(true))
}

pub(crate) fn plugin_eval_status() -> &'static str {
    if plugin_eval_available() {
        "`claude plugin eval` is available in this session (generally available; no enablement setting is needed on any client, including Bedrock/Vertex/Foundry, LLM gateways, telemetry-disabled clients and CI runners)."
    } else {
        "`claude plugin eval` is generally available but switched OFF for this session by a server-side kill switch: it exists but prints \"currently unavailable\" here. If the user asks about it, say that plainly rather than that it does not exist; there is no setting or variable that turns it back on, and `claude update` plus a fresh session picks the command up again once the switch is lifted."
    }
}

pub(crate) fn settings_keys() -> Vec<String> {
    let mut keys: Vec<String> = crate::config::settings_sources().iter()
        .filter_map(|(_, settings)| settings.as_object())
        .flat_map(|settings| settings.keys().cloned())
        .collect();
    keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    keys.dedup();
    keys
}

fn plugin_eval_reference() -> String {
    let eval = plugin_eval_status();
    let doctor = if crate::commands::listed_skill("skill-doctor") {
        "`/skill-doctor` is available in this session."
    } else {
        "`/skill-doctor` is NOT available in this session. It is on by default in current releases; a session lacks it on an older release, or when this client does not receive feature settings (Bedrock/Vertex/Foundry, telemetry or non-essential traffic disabled, or a first launch that has not fetched them yet) and no administrator has switched it on. Describe it if asked and suggest updating or asking their administrator, but do not tell the user to run it here."
    };
    format!("# Plugin eval and /skill-doctor (embedded offline reference)\n\nIn THIS session: {eval} {doctor}\n\n{PLUGIN_EVAL_REFERENCE}")
}

pub fn guide_prompt(cwd: &Path) -> String {
    let base = format!("{}\n{}\n\n---\n\n{}", crate::embedded_search::prompt_wording(GUIDE_PROMPT), feedback_line(), plugin_eval_reference());
    let mut sections = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let skills: Vec<crate::skills::Skill> = crate::skills::discover(cwd).into_iter().filter(|skill| seen.insert(skill.name.clone())).collect();
    if !skills.is_empty() {
        let lines: Vec<String> = skills.iter().map(|skill| format!("- /{}: {}", skill.name, skill.description)).collect();
        sections.push(format!("**Available custom skills in this project:**\n{}", lines.join("\n")));
    }
    let agents: Vec<String> = crate::agents::discover(cwd).into_iter()
        .filter(|agent| agent.source != AgentSource::BuiltIn)
        .map(|agent| format!("- {}: {}", agent.agent_type, agent.when_to_use))
        .collect();
    if !agents.is_empty() {
        sections.push(format!("**Available custom agents configured:**\n{}", agents.join("\n")));
    }
    let servers: Vec<String> = crate::mcp::init_servers().iter()
        .filter_map(|server| server.get("name").and_then(serde_json::Value::as_str))
        .map(|name| format!("- {name}"))
        .collect();
    if !servers.is_empty() {
        sections.push(format!("**Configured MCP servers:**\n{}", servers.join("\n")));
    }
    let plugin_skills: Vec<String> = skills.iter()
        .filter(|skill| matches!(skill.source, crate::skills::SkillSource::Plugin))
        .map(|skill| format!("- /{}: {}", skill.name, skill.description))
        .collect();
    if !plugin_skills.is_empty() {
        sections.push(format!("**Available plugin skills:**\n{}", plugin_skills.join("\n")));
    }
    let keys = settings_keys();
    if !keys.is_empty() {
        sections.push(format!("**Settings keys configured (values omitted):** {}. To see values, the user can run the in-session `/config` command or open `~/.claude/settings.json`.", keys.join(", ")));
    }
    if sections.is_empty() {
        return base;
    }
    format!(
        "{base}\n\n---\n\n# User's Current Configuration\n\nThe user has the following custom setup in their environment:\n\n{}\n\nWhen answering questions, consider these configured features and proactively suggest them when relevant.",
        sections.join("\n\n"),
    )
}
