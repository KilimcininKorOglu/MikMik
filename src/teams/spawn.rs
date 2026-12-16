use super::mailbox::{self};
use super::panes::{self, command, Detection, Kind};
use super::{lead_key, store, text, Member, LEAD};
use crate::agent::AgentEvent;
use crate::tools::{Runtime, ToolOutput};
use serde_json::{json, Map, Value};
use std::sync::Arc;
use tokio::sync::mpsc::UnboundedSender;

pub(crate) const NAME_MESSAGE: &str = "name must start with a letter or digit and contain only letters, digits, underscores, or hyphens (max 64 chars)";
const MAIN_RESERVED: &str = "\"main\" is reserved \u{2014} SendMessage routes it to the main conversation";
const NAME_RESERVED: &str = "name must not be a reserved name (\"main\", \"team-lead\", \"user\" or \"system\", in any spelling) or have the shape of an agent id or a session id \u{2014} those already address a recipient directly";
const NESTED: &str = "Teammates cannot spawn other teammates \u{2014} the team roster is flat. To spawn a subagent instead, omit the `name` parameter.";
const PROTOCOL_PROMPT: &str = "Teammate prompt must not be a mailbox protocol frame (permission/mode/plan/shutdown JSON) \u{2014} pass plain-text instructions";

fn well_formed(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && name.chars().count() <= 64
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

pub(crate) fn reserved_name(name: &str) -> bool {
    let folded: String = name.chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_ascii_lowercase();
    if matches!(folded.as_str(), "main" | "teamlead" | "user" | "system") {
        return true;
    }
    let hex = |text: &str, len: usize| text.len() == len && text.bytes().all(|b| b.is_ascii_hexdigit());
    let agent_id = name.strip_prefix('a').is_some_and(|rest| hex(rest, 16) || rest.rsplit_once('-').is_some_and(|(_, tail)| hex(tail, 16)));
    let uuid = name.len() == 36 && uuid::Uuid::parse_str(name).is_ok();
    let session = name.strip_prefix("session-").is_some_and(|rest| hex(rest, 8));
    agent_id || uuid || session
}

pub fn validate_name(input: &Value) -> Option<ToolOutput> {
    let name = input.get("name").and_then(Value::as_str)?;
    let mut issues: Vec<Value> = Vec::new();
    if well_formed(name) {
        if name == "main" {
            issues.push(json!({ "code": "custom", "path": ["name"], "message": MAIN_RESERVED }));
        }
        if reserved_name(name) {
            issues.push(json!({ "code": "custom", "path": ["name"], "message": NAME_RESERVED }));
        }
    }
    (!issues.is_empty()).then(|| ToolOutput::err(format!("InputValidationError: {}", serde_json::to_string_pretty(&issues).unwrap_or_default())))
}

pub fn is_spawn(rt: &Runtime, input: &Value) -> bool {
    super::enabled()
        && rt.interactive
        && super::current_team().is_some()
        && input.get("name").and_then(Value::as_str).is_some()
        && input.get("isolation").is_none()
        && input.get("cwd").is_none()
        && input.get("subagent_type").and_then(Value::as_str) != Some("fork")
}

pub fn nested(rt: &Runtime, input: &Value) -> Option<ToolOutput> {
    let teammate = super::teammate_of(rt).is_some() || super::teammate_process::identity().is_some();
    (super::enabled() && rt.interactive && input.get("name").and_then(Value::as_str).is_some() && teammate)
        .then(|| ToolOutput::err(NESTED))
}

pub(crate) fn roster_model(rt: &Runtime, definition: Option<&crate::agents::AgentDef>, requested: Option<&str>) -> String {
    crate::tools::task::agent_model_override(requested, definition).unwrap_or_else(|| {
        let configured = rt.configured_model.lock().unwrap_or_else(|error| error.into_inner()).clone();
        configured.unwrap_or_else(|| rt.model.lock().unwrap_or_else(|error| error.into_inner()).clone())
    })
}

fn random_hex16() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..16].to_string()
}

#[allow(clippy::too_many_arguments)]
fn member_entry(name: &str, agent_id: &str, color: &str, agent_type: Option<&str>, model: &str, plan: bool, cwd: &str, in_process: bool) -> Map<String, Value> {
    let mut member = Map::new();
    member.insert("agentId".into(), json!(agent_id));
    member.insert("name".into(), json!(name));
    member.insert("color".into(), json!(color));
    member.insert("joinedAt".into(), json!(super::now_ms()));
    member.insert("tmuxPaneId".into(), json!(if in_process { "in-process" } else { "" }));
    member.insert("subscriptions".into(), json!([]));
    if let Some(agent_type) = agent_type {
        member.insert("agentType".into(), json!(agent_type));
    }
    member.insert("model".into(), json!(model));
    member.insert("planModeRequired".into(), json!(plan));
    member.insert("cwd".into(), json!(cwd));
    if in_process {
        member.insert("backendType".into(), json!("in-process"));
    }
    member
}

pub async fn spawn(rt: Arc<Runtime>, input: Value, tool_use_id: &str, tx: UnboundedSender<AgentEvent>) -> ToolOutput {
    if input.get("prompt").and_then(Value::as_str).is_some_and(crate::teams::protocol::is_protocol_frame) {
        return ToolOutput::err(PROTOCOL_PROMPT);
    }
    let registry = panes::registry();
    let mode = super::mode();
    if registry.in_process_enabled(rt.interactive, panes::reads_fenced(), &mode) {
        return spawn_in_process(rt, input, tool_use_id, tx).await;
    }
    match registry.detect(&mode, panes::prefer_tmux()).await {
        Ok(detection) => spawn_in_pane(&rt, &input, detection).await,
        Err(error) if mode == "auto" => {
            crate::skills::debug_log_line(&format!("[handleSpawn] No pane backend available, falling back to in-process: {error}"));
            registry.mark_fallback();
            panes::queue_fallback_notice(registry.in_iterm2());
            spawn_in_process(rt, input, tool_use_id, tx).await
        }
        Err(error) => ToolOutput::err(error),
    }
}

struct Reserved<'a> {
    team: &'a str,
    name: &'a str,
    teammate_id: &'a str,
    pane: Option<(Kind, String, bool)>,
}

impl Reserved<'_> {
    async fn undo(&self) {
        if let Some((kind, pane, inside)) = &self.pane {
            panes::registry().kill_pane(*kind, pane, !inside).await;
        }
        lead_key::forget(&store::inbox_path(self.team, self.name));
        store::remove_member(self.team, self.teammate_id);
    }
}

async fn spawn_in_pane(rt: &Arc<Runtime>, input: &Value, detection: Detection) -> ToolOutput {
    let (Some(team), Some(wanted), Some(prompt)) = (
        super::current_team(),
        input.get("name").and_then(Value::as_str),
        input.get("prompt").and_then(Value::as_str),
    ) else {
        return ToolOutput::err("name and prompt are required for spawn operation");
    };
    if panes::has_control(wanted) {
        return ToolOutput::err("Invalid name: control characters are not allowed in agent or team names");
    }
    if panes::has_control(&team) {
        return ToolOutput::err("Invalid team_name: control characters are not allowed in agent or team names");
    }
    let agent_type = input.get("subagent_type").and_then(Value::as_str).map(str::to_string);
    let requested = input.get("model").and_then(Value::as_str);
    let definition = crate::agents::resolve_launch_type(agent_type.as_deref(), &rt.cwd())
        .ok()
        .and_then(|subagent_type| crate::tools::task::team::teammate_definition(rt, &subagent_type));
    let model = roster_model(rt, definition.as_ref(), requested);
    let (leader_mode, root) = {
        let policy = rt.policy.lock().unwrap_or_else(|error| error.into_inner());
        (policy.mode, policy.root.clone())
    };
    let plan = leader_mode == crate::permissions::Mode::Plan;
    let shell_folder = rt.cwd();
    let folder = if crate::flags::on("bot_protected_tengu_mellow_kestrel") { root } else { shell_folder.clone() };
    let folder_text = folder.to_string_lossy().into_owned();
    let reserved = store::reserve_member(&team, wanted, |name, agent_id, color| {
        member_entry(name, agent_id, color, agent_type.as_deref(), &model, plan, &folder_text, false)
    });
    let Some((name, teammate_id, color)) = reserved else {
        return ToolOutput::err("reserveTeammateIdentity: updateTeamFile returned undefined");
    };
    let mut undo = Reserved { team: &team, name: &name, teammate_id: &teammate_id, pane: None };
    super::runtime::forget_requests_to(&name);
    let inbox = store::inbox_path(&team, &name);
    let verify_key = match lead_key::issue(&inbox) {
        Ok(key) => key,
        Err(error) => {
            undo.undo().await;
            return ToolOutput::err(error);
        }
    };
    let registry = panes::registry();
    let inside = registry.inside_tmux();
    let created = match registry.create_pane(detection.backend, &name, color).await {
        Ok(created) => created,
        Err(error) => {
            undo.undo().await;
            return ToolOutput::err(error.0);
        }
    };
    undo.pane = Some((detection.backend, created.pane_id.clone(), inside));
    store::set_member_pane(&team, &teammate_id, &created.pane_id, detection.backend.as_str());
    panes::record_session_pane(detection.backend, &created.pane_id);
    if created.is_first && inside {
        registry.enable_border_status(detection.backend).await;
    }
    let binary = match command::binary() {
        Ok(binary) => binary,
        Err(error) => {
            undo.undo().await;
            return ToolOutput::err(error.0);
        }
    };
    let parent = rt.current_conversation_id().unwrap_or_default();
    let key = verify_key.as_deref().map(lead_key::restamp);
    let identity = command::identity_flags(&command::Identity {
        teammate_id: &teammate_id,
        name: &name,
        team: &team,
        color,
        parent_session_id: &parent,
        verify_key: key.as_deref(),
        plan_required: plan,
        agent_type: agent_type.as_deref(),
    });
    let argv: Vec<String> = crate::argv::args().collect();
    let mut flags = command::permission_flags(leader_mode, plan);
    flags.extend(command::launch_flags(&argv, &shell_folder, input.get("effort").and_then(Value::as_str)));
    let assignments = command::assignments(&command::ProcessEnv, Some(detection.backend));
    let line = command::teammate_line(&folder_text, &assignments, &binary, &identity, &flags, &model);
    mailbox::clear(&name, &team);
    if mailbox::write(&name, &team, &mailbox::Message::new(LEAD, prompt)).is_none() {
        undo.undo().await;
        return ToolOutput::err(format!("Failed to write initial instructions to {name}'s inbox \u{2014} spawn aborted"));
    }
    if let Err(error) = registry.send_command(detection.backend, &created.pane_id, &line, !inside).await {
        undo.undo().await;
        return ToolOutput::err(error.0);
    }
    let description = input.get("description").and_then(Value::as_str).unwrap_or_default().split_whitespace().collect::<Vec<_>>().join(" ");
    super::add_member(Member { name: name.clone(), agent_id: teammate_id.clone(), color: Some(color.to_owned()), task_id: None, description });
    panes::remember_teammate_pane(&name, panes::Pane { kind: detection.backend, pane_id: created.pane_id.clone(), inside_tmux: inside });
    super::runtime::pane_spawned(&name);
    let away = folder != shell_folder;
    let pane = PaneSpawned {
        prompt, model: &model, teammate_id: &teammate_id, name: &name, color, team: &team, plan,
        agent_type: agent_type.as_deref(), pane_id: &created.pane_id, inside_tmux: inside, away,
    };
    let content = spawned_text(&teammate_id, &name, away);
    let mut output = ToolOutput::ok(content.clone());
    output.blocks = Some(json!([{ "type": "text", "text": content }]));
    output.result = Some(pane_result(&pane));
    output
}

fn spawned_text(agent_id: &str, name: &str, away: bool) -> String {
    let mut text = format!(
        "Spawned successfully. (This tool result is internal metadata \u{2014} never quote or paste any part of it, including the ID below, into a user-facing reply.)\nagent_id: {agent_id}\nname: {name}\nThe agent is now running and will receive instructions via mailbox."
    );
    if away {
        text.push_str("\nIt started in the session's own folder, not in the folder the shell has moved to, so that folder's settings and permission rules do not apply to it. Send it the path to work in, and tell the user that /cd moves the session's folder.");
    }
    text
}

struct PaneSpawned<'a> {
    prompt: &'a str,
    model: &'a str,
    teammate_id: &'a str,
    name: &'a str,
    color: &'a str,
    team: &'a str,
    plan: bool,
    agent_type: Option<&'a str>,
    pane_id: &'a str,
    inside_tmux: bool,
    away: bool,
}

fn pane_result(spawned: &PaneSpawned<'_>) -> Value {
    let mut result = Map::new();
    result.insert("status".into(), json!("teammate_spawned"));
    result.insert("prompt".into(), json!(spawned.prompt));
    result.insert("agentId".into(), json!(spawned.teammate_id));
    result.insert("resolvedModel".into(), json!(spawned.model));
    result.insert("teammate_id".into(), json!(spawned.teammate_id));
    result.insert("agent_id".into(), json!(spawned.teammate_id));
    if let Some(agent_type) = spawned.agent_type {
        result.insert("agent_type".into(), json!(agent_type));
    }
    result.insert("model".into(), json!(spawned.model));
    result.insert("name".into(), json!(spawned.name));
    result.insert("color".into(), json!(spawned.color));
    let (session, window) = if spawned.inside_tmux { ("current", "current") } else { (panes::tmux::SWARM_SESSION, panes::tmux::SWARM_WINDOW) };
    result.insert("tmux_session_name".into(), json!(session));
    result.insert("tmux_window_name".into(), json!(window));
    result.insert("tmux_pane_id".into(), json!(spawned.pane_id));
    result.insert("team_name".into(), json!(spawned.team));
    result.insert("is_splitpane".into(), json!(true));
    result.insert("plan_mode_required".into(), json!(spawned.plan));
    if spawned.away {
        result.insert("started_away_from_shell".into(), json!(true));
    }
    Value::Object(result)
}

async fn spawn_in_process(rt: Arc<Runtime>, input: Value, tool_use_id: &str, tx: UnboundedSender<AgentEvent>) -> ToolOutput {
    let (Some(team), Some(wanted), Some(prompt)) = (
        super::current_team(),
        input.get("name").and_then(Value::as_str),
        input.get("prompt").and_then(Value::as_str),
    ) else {
        return ToolOutput::err("name and prompt are required for spawn operation");
    };
    let description = input.get("description").and_then(Value::as_str).unwrap_or_default().split_whitespace().collect::<Vec<_>>().join(" ");
    if crate::teams::protocol::is_protocol_frame(prompt) {
        return ToolOutput::err(PROTOCOL_PROMPT);
    }
    let agent_type = input.get("subagent_type").and_then(Value::as_str).map(str::to_string);
    let requested = input.get("model").and_then(Value::as_str);
    let definition = crate::agents::resolve_launch_type(agent_type.as_deref(), &rt.cwd())
        .ok()
        .and_then(|subagent_type| crate::tools::task::team::teammate_definition(&rt, &subagent_type));
    let model = roster_model(&rt, definition.as_ref(), requested);
    let plan = rt.policy.lock().unwrap_or_else(|error| error.into_inner()).mode == crate::permissions::Mode::Plan;
    let cwd = rt.cwd().to_string_lossy().into_owned();
    let reserved = store::reserve_member(&team, wanted, |name, agent_id, color| {
        member_entry(name, agent_id, color, agent_type.as_deref(), &model, plan, &cwd, true)
    });
    let Some((name, teammate_id, color)) = reserved else {
        return ToolOutput::err("reserveTeammateIdentity: updateTeamFile returned undefined");
    };
    super::runtime::forget_requests_to(&name);
    let task_id = format!("a{name}-{}", random_hex16());
    mailbox::clear(&name, &team);
    let opening = text::teammate_message(LEAD, prompt, None, Some(&description).filter(|text| !text.is_empty()).map(String::as_str), false);
    super::add_member(Member {
        name: name.clone(),
        agent_id: teammate_id.clone(),
        color: Some(color.to_owned()),
        task_id: Some(task_id.clone()),
        description: description.clone(),
    });
    let spec = crate::tools::task::team::Spec {
        name: name.clone(),
        task_id: task_id.clone(),
        description: description.clone(),
        prompt: opening,
        subagent_type: agent_type.clone(),
        model: input.get("model").and_then(Value::as_str).map(str::to_string),
    };
    let (output_file, launched) = match crate::tools::task::team::launch(&rt, &tx, tool_use_id, spec) {
        Ok(launch) => launch,
        Err(error) => {
            super::remove_member(&name);
            store::remove_member(&team, &teammate_id);
            let _ = std::fs::remove_file(store::inbox_path(&team, &name));
            crate::skills::debug_log_line(&format!("[handleSpawnInProcess] spawn failed: {error}"));
            return ToolOutput::err("Failed to spawn in-process teammate");
        }
    };
    super::runtime::register(&rt, &tx, &name, &task_id);
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), launched.notified()).await;
    let content = format!(
        "Spawned successfully. (This tool result is internal metadata \u{2014} never quote or paste any part of it, including the ID below, into a user-facing reply.)\nagent_id: {task_id}\nname: {name}\nThe agent is now running and will receive instructions via mailbox."
    );
    let mut output = ToolOutput::ok(content.clone());
    output.blocks = Some(json!([{ "type": "text", "text": content }]));
    output.result = Some(spawned_result(&Spawned {
        prompt, task_id: &task_id, model: &model, teammate_id: &teammate_id, name: &name, color,
        team: &team, plan, output_file: &output_file.to_string_lossy(), agent_type: agent_type.as_deref(),
    }));
    output
}

struct Spawned<'a> {
    prompt: &'a str,
    task_id: &'a str,
    model: &'a str,
    teammate_id: &'a str,
    name: &'a str,
    color: &'a str,
    team: &'a str,
    plan: bool,
    output_file: &'a str,
    agent_type: Option<&'a str>,
}

fn spawned_result(spawned: &Spawned<'_>) -> Value {
    let mut result = json!({
        "status": "teammate_spawned",
        "prompt": spawned.prompt,
        "agentId": spawned.task_id,
        "resolvedModel": spawned.model,
        "teammate_id": spawned.teammate_id,
        "agent_id": spawned.task_id,
        "model": spawned.model,
        "name": spawned.name,
        "color": spawned.color,
        "tmux_session_name": "in-process",
        "tmux_window_name": "in-process",
        "tmux_pane_id": "in-process",
        "team_name": spawned.team,
        "is_splitpane": false,
        "plan_mode_required": spawned.plan,
        "outputFile": spawned.output_file,
    });
    if let (Some(agent_type), Some(map)) = (spawned.agent_type, result.as_object_mut()) {
        map.insert("agent_type".into(), json!(agent_type));
    }
    result
}

#[cfg(test)]
mod spawned_result_tests {
    #[test]
    fn the_agent_id_is_the_task_and_the_address_is_the_teammate_id() {
        let result = super::spawned_result(&super::Spawned {
            prompt: "go", task_id: "aresearcher-0123456789abcdef", model: "claude-opus-5", teammate_id: "researcher@session-1a2b3c4d",
            name: "researcher", color: "blue", team: "session-1a2b3c4d", plan: false, output_file: "/tmp/out", agent_type: None,
        });
        assert_eq!(result["agent_id"], "aresearcher-0123456789abcdef");
        assert_eq!(result["agentId"], result["agent_id"]);
        assert_eq!(result["teammate_id"], "researcher@session-1a2b3c4d");
        assert!(result.get("agent_type").is_none());
    }

    #[test]
    fn a_leader_on_model_haiku_names_haiku_in_the_roster_and_the_spawn_result() {
        let dir = std::env::temp_dir().join(format!("teams-model-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let rt = crate::tools::Runtime::for_test(&dir);
        assert_eq!(super::roster_model(&rt, None, None), "claude-haiku-5-5");
        *rt.configured_model.lock().unwrap() = Some("haiku".into());
        let model = super::roster_model(&rt, None, None);
        assert_eq!(model, "haiku");
        let entry = super::member_entry("researcher", "researcher@session-1a2b3c4d", "blue", None, &model, false, "/w", true);
        assert_eq!(entry["model"], "haiku");
        let result = super::spawned_result(&super::Spawned {
            prompt: "go", task_id: "aresearcher-0123456789abcdef", model: &model, teammate_id: "researcher@session-1a2b3c4d",
            name: "researcher", color: "blue", team: "session-1a2b3c4d", plan: false, output_file: "/tmp/out", agent_type: None,
        });
        assert_eq!((&result["model"], &result["resolvedModel"]), (&serde_json::json!("haiku"), &serde_json::json!("haiku")));
        let pane = super::pane_result(&super::PaneSpawned {
            prompt: "go", model: &model, teammate_id: "researcher@session-1a2b3c4d", name: "researcher", color: "blue",
            team: "session-1a2b3c4d", plan: false, agent_type: None, pane_id: "%7", inside_tmux: true, away: false,
        });
        assert_eq!(pane["model"], "haiku");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
