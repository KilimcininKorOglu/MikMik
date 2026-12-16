use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;

use serde_json::{json, Map, Value};

pub(super) fn is_name(name: &str) -> bool {
    (1..=64).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

const ALIASES_MAX: usize = 8;

const TEXT_KEPT: usize = 4096;

const TRAITS: [&str; 7] = ["isReadOnly", "isConcurrencySafe", "isDestructive", "runsCode", "searchHint", "whenToUse", "title"];

const TRUE_TRAITS: [&str; 4] = ["isReadOnly", "isConcurrencySafe", "isDestructive", "runsCode"];

const TEXT_TRAITS: [(&str, usize); 3] = [("searchHint", 256), ("whenToUse", 400), ("title", 64)];

#[derive(Clone, Debug)]
pub(crate) struct Command {
    pub plugin: String,
    pub spec: Value,
}

impl Command {
    pub(crate) fn name(&self) -> &str {
        self.spec.get("name").and_then(Value::as_str).unwrap_or_default()
    }

    pub(crate) fn description(&self) -> &str {
        self.spec.get("description").and_then(Value::as_str).unwrap_or_default()
    }

    pub(crate) fn aliases(&self) -> Vec<String> {
        self.spec.get("aliases").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect()
    }

    fn flag(&self, key: &str) -> bool {
        self.spec.get(key) == Some(&Value::Bool(true))
    }

    pub(crate) fn is_hidden(&self) -> bool {
        self.flag("isHidden")
    }

    pub(crate) fn is_terminal_only(&self) -> bool {
        self.flag("isTerminalOnly")
    }

    pub(crate) fn unanswered(&self) -> String {
        let (plugin, name) = (&self.plugin, self.name());
        format!("{plugin} registered /{name} but no command.run hook answered it: add on(\"command.run\", {{ command: \"{name}\" }}, ($, e) => ({{ text: ... }})) to the plugin.")
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Native {
    pub check: fn(&Value, Value) -> Value,
    pub call: fn(String, Value) -> Called,
}

pub(crate) type Called = Pin<Box<dyn Future<Output = (String, bool)> + Send>>;

#[derive(Clone, Debug)]
pub(crate) struct Tool {
    pub plugin: String,
    pub source: String,
    pub visible: String,
    pub spec: Value,
    pub native: Option<Native>,
}

impl Tool {
    fn name(&self) -> &str {
        self.spec.get("name").and_then(Value::as_str).unwrap_or_default()
    }

    fn trait_set(&self, key: &str) -> bool {
        self.spec.get(key) == Some(&Value::Bool(true))
    }

    pub(crate) fn def(&self) -> crate::api::ToolDef {
        let mut schema = self.spec.get("inputSchema").and_then(Value::as_object).cloned().unwrap_or_default();
        schema.insert("type".into(), json!("object"));
        let always_load = self.spec.get("isDeferred") == Some(&Value::Bool(false));
        crate::api::ToolDef {
            name: self.visible.clone(),
            description: self.spec.get("description").and_then(Value::as_str).unwrap_or_default().to_string(),
            input_schema: Value::Object(schema),
            defer_loading: !always_load && !crate::tools::inline_deferred(),
        }
    }

    pub(crate) fn unanswered(&self) -> String {
        unanswered(&self.plugin, self.name())
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Agent {
    pub plugin: String,
    pub agent_type: String,
    pub spec: Value,
}

static COMMANDS: Mutex<Vec<Command>> = Mutex::new(Vec::new());
static TOOLS: Mutex<Vec<Tool>> = Mutex::new(Vec::new());
static AGENTS: Mutex<Vec<Agent>> = Mutex::new(Vec::new());

fn locked<T>(slot: &'static Mutex<T>) -> std::sync::MutexGuard<'static, T> {
    slot.lock().unwrap_or_else(|error| error.into_inner())
}

fn same_spec(a: &Value, b: &Value) -> bool {
    a.to_string() == b.to_string()
}

fn has_hidden_character(text: &str) -> bool {
    text.chars().any(|ch| {
        ch.is_control()
            || matches!(ch, '\u{00AD}' | '\u{061C}' | '\u{180E}' | '\u{200B}'..='\u{200F}' | '\u{2028}'..='\u{202E}' | '\u{2060}'..='\u{206F}' | '\u{FEFF}')
    })
}

fn named_problem(spec: &Value) -> Option<String> {
    let named = spec.get("name").and_then(Value::as_str).is_some_and(is_name);
    let described = spec.get("description").and_then(Value::as_str).is_some_and(|text| !text.trim().is_empty());
    if !named {
        return Some("name is letters, digits, _ or - (up to 64)".into());
    }
    (!described).then(|| "needs a description".into())
}

fn text_problem(value: Option<&Value>) -> Option<String> {
    value.filter(|value| !value.is_string()).map(|_| "takes a string text".into())
}

fn aliases_problem(spec: &Value) -> Option<String> {
    let aliases = spec.get("aliases")?;
    let Some(list) = aliases.as_array().filter(|list| list.len() <= ALIASES_MAX) else {
        return Some(format!("aliases is a list of up to {ALIASES_MAX} names"));
    };
    let mut seen = vec![spec.get("name").and_then(Value::as_str).unwrap_or_default().to_lowercase()];
    for alias in list {
        let Some(alias) = alias.as_str().filter(|alias| is_name(alias)) else {
            return Some("an alias is letters, digits, _ or - (up to 64)".into());
        };
        if seen.contains(&alias.to_lowercase()) {
            return Some(format!("the alias {alias} repeats the name or another alias"));
        }
        seen.push(alias.to_lowercase());
    }
    None
}

pub(super) fn command_problem(spec: &Value) -> Option<String> {
    let hint = spec.get("argumentHint");
    named_problem(spec)
        .or_else(|| hint.filter(|hint| !hint.is_string()).map(|_| "argumentHint is a string".into()))
        .or_else(|| {
            ["immediate", "isHidden", "isTerminalOnly", "isWorkspaceFree", "isUnnamed"].into_iter()
                .find(|key| spec.get(*key).is_some_and(|value| !value.is_boolean()))
                .map(|key| format!("{key} is true or false"))
        })
        .or_else(|| aliases_problem(spec))
        .or_else(|| text_problem(spec.get("description")))
        .or_else(|| text_problem(hint))
}

fn kept(text: &str) -> String {
    let mut units = 0;
    text.chars().take_while(|ch| {
        units += ch.len_utf16();
        units <= TEXT_KEPT
    }).collect()
}

fn note_long(plugin: &str, spelling: &str, name: &str, texts: &[(&str, Option<&str>)]) {
    for (what, text) in texts {
        let length = text.map_or(0, |text| text.encode_utf16().count());
        if length > TEXT_KEPT {
            crate::skills::debug_log_at("WARN", &format!("{plugin}: $.{spelling}: {name}'s {what} is {length} characters; it is kept up to its first {TEXT_KEPT}"));
        }
    }
}

fn folded(name: &str) -> String {
    name.to_lowercase()
}

pub(super) fn register_command(plugin: &str, mut spec: Value, cwd: &std::path::Path) -> Result<Value, String> {
    let name = spec.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
    if let Some(hint) = spec.get("argumentHint").and_then(Value::as_str) {
        spec["argumentHint"] = json!(kept(hint));
    }
    if let Some(object) = spec.as_object_mut() {
        object.remove("isUnnamed");
    }
    let refused = |spelled: &str, why: String| Err(format!("{plugin}: $.command.register: \"/{spelled}\" refused: {why}"));
    let mut commands = locked(&COMMANDS);
    let holder = commands.iter().find(|held| held.name() == name).map(|held| held.plugin.clone());
    if let Some(holder) = holder.as_deref().filter(|holder| *holder != plugin) {
        return refused(&name, format!("the plugin {holder} registered it already"));
    }
    let prior = commands.iter().find(|held| held.name() == name).cloned();
    if prior.as_ref().is_some_and(|prior| same_spec(&prior.spec, &spec)) {
        crate::skills::debug_log_line(&format!("$.command.register ({plugin}): /{name} unchanged; not re-registered"));
        return Ok(json!({ "command": name }));
    }
    let candidate = Command { plugin: plugin.to_string(), spec: spec.clone() };
    let prior_aliases: Vec<String> = prior.as_ref().map(Command::aliases).unwrap_or_default();
    let new_names: Vec<String> = holder.is_none().then(|| name.clone()).into_iter()
        .chain(candidate.aliases().into_iter().filter(|alias| !prior_aliases.contains(alias)))
        .collect();
    for held in commands.iter().filter(|held| held.name() != name) {
        let spelled: Vec<String> = held.aliases().iter().map(|alias| folded(alias)).collect();
        let clash = new_names.iter().find(|wanted| spelled.contains(&folded(wanted)) || (**wanted != name && folded(wanted) == folded(held.name())));
        if let Some(clash) = clash {
            return refused(clash, format!("the plugin {} registered it for /{}", held.plugin, held.name()));
        }
    }
    for wanted in &new_names {
        if crate::commands::builtin_command(wanted) {
            return refused(wanted, format!("it is the built-in /{}", crate::commands::canonical(wanted)));
        }
        let custom = crate::commands::load_custom_commands(cwd);
        if let Some(command) = custom.iter().find(|command| folded(command.name.trim_start_matches('/')) == folded(wanted)) {
            return refused(wanted, format!("it is the user's /{}", command.name.trim_start_matches('/')));
        }
    }
    note_long(plugin, "command.register", &name, &[
        ("the description", spec.get("description").and_then(Value::as_str)),
        ("the argumentHint", spec.get("argumentHint").and_then(Value::as_str)),
    ]);
    commands.retain(|held| held.name() != name);
    commands.push(candidate);
    drop(commands);
    crate::skills::debug_log_line(&format!("$.command.register ({plugin}): /{name} listed"));
    Ok(json!({ "command": name }))
}

fn kept_traits(plugin: &str, spec: &mut Map<String, Value>) {
    let name = spec.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
    for key in TRAITS.iter().rev() {
        let Some(value) = spec.get(*key).cloned() else { continue };
        let problem = if TRUE_TRAITS.contains(key) {
            if value != Value::Bool(true) {
                Some(format!("{name}'s {key} must be true or left out"))
            } else if *key == "isReadOnly" && (spec.get("isDestructive") == Some(&Value::Bool(true)) || spec.get("runsCode") == Some(&Value::Bool(true))) {
                Some(format!("{name} cannot be isReadOnly and also isDestructive or runsCode"))
            } else {
                None
            }
        } else {
            let limit = TEXT_TRAITS.iter().find(|(text, _)| text == key).map_or(0, |(_, limit)| *limit);
            let fits = value.as_str().is_some_and(|text| text.encode_utf16().count() <= limit && !text.trim().is_empty() && !has_hidden_character(text));
            (!fits).then(|| format!("{name}'s {key} must be one line of text, at most {limit} characters, with no control or invisible character"))
        };
        if let Some(problem) = problem {
            spec.remove(*key);
            crate::skills::debug_log_at("WARN", &format!("{plugin}: $.tool.register dropped: {key} alone: {problem}"));
        }
    }
}

pub(super) fn tool_problem(spec: &Value) -> Option<String> {
    named_problem(spec)
        .or_else(|| (!spec.get("inputSchema").is_some_and(Value::is_object)).then(|| "inputSchema must be a JSON schema object".into()))
        .or_else(|| spec.get("isDeferred").filter(|value| !value.is_boolean()).map(|_| "isDeferred is true or false".into()))
}

fn server_key(plugin: &str) -> String {
    plugin.to_string()
}

fn visible_name(plugin: &str, name: &str) -> String {
    format!("mcp__{}__{}", crate::mcp::sanitize(&server_key(plugin)), crate::mcp::sanitize(name))
}

pub(super) fn unanswered(plugin: &str, name: &str) -> String {
    format!(
        "{plugin} registered the tool {name} but no hook answered this call: add on(\"tool.run\", {{ tool: \"{}\" }}, ($, e) => ({{ result: ... }})) to the plugin.",
        visible_name(plugin, name)
    )
}

const LIST_WAIT: std::time::Duration = std::time::Duration::from_millis(8000);
const LIST_POLL: std::time::Duration = std::time::Duration::from_millis(100);

pub(super) async fn register_tool(plugin: &str, source: &str, spec: Value) -> Result<Value, String> {
    let (made, fresh) = register(plugin, source, spec, None)?;
    if fresh {
        let visible = made.get("tool").and_then(Value::as_str).unwrap_or_default().to_string();
        serve(plugin, &visible).await?;
    }
    Ok(made)
}

pub(crate) fn register_native_tool(plugin: &str, source: &str, spec: Value, native: Native) -> Result<Value, String> {
    let (made, fresh) = register(plugin, source, spec, Some(native))?;
    if let (true, Some(io)) = (fresh, super::IO_RUNTIME.as_ref()) {
        let (plugin, visible) = (plugin.to_string(), made.get("tool").and_then(Value::as_str).unwrap_or_default().to_string());
        io.spawn(async move {
            if let Err(error) = serve(&plugin, &visible).await {
                crate::skills::debug_log_at("ERROR", &format!("$.tool.register ({plugin}): {visible} not served: {error}"));
            }
        });
    }
    Ok(made)
}

pub(super) fn register(plugin: &str, source: &str, spec: Value, native: Option<Native>) -> Result<(Value, bool), String> {
    let name = spec.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
    if crate::mcp::reserved_server_name(plugin) {
        return Err(format!("{plugin}: $.tool.register: \"{plugin}\" is a reserved MCP server name"));
    }
    let Value::Object(mut fields) = spec else {
        return Err(format!("{plugin}: $.tool.register: takes {{ name, description, inputSchema?, isDeferred? }}"));
    };
    kept_traits(plugin, &mut fields);
    let spec = Value::Object(fields);
    let visible = visible_name(plugin, &name);
    let mut tools = locked(&TOOLS);
    if tools.iter().any(|held| held.plugin == plugin && held.name() == name && same_spec(&held.spec, &spec)) && crate::mcp::registered(&visible) {
        crate::skills::debug_log_line(&format!("$.tool.register ({plugin}): {visible} unchanged and listed; not re-registered"));
        return Ok((json!({ "tool": visible }), false));
    }
    // `U.set(name, spec)`: a name registered again keeps its place.
    let tool = Tool { plugin: plugin.to_string(), source: source.to_string(), visible: visible.clone(), spec, native };
    match tools.iter().position(|held| held.plugin == plugin && held.name() == name) {
        Some(at) => tools[at] = tool,
        None => tools.push(tool),
    }
    Ok((json!({ "tool": visible }), true))
}

fn tool_count(plugin: &str) -> usize {
    locked(&TOOLS).iter().filter(|held| held.plugin == plugin).count()
}

async fn serve(plugin: &str, visible: &str) -> Result<(), String> {
    let key = server_key(plugin);
    let count = tool_count(plugin);
    let config = super::loopback::served(plugin, count).await?;
    crate::skills::debug_log_line(&format!("$.tool.register ({plugin}): {visible} ({count} tool(s) on server {}); connecting", Value::from(key.as_str())));
    let started = std::time::Instant::now();
    let _ = tokio::time::timeout(LIST_WAIT, crate::mcp::mount_dynamic(&key, config)).await;
    if crate::mcp::policy_refusal(&key).is_some() || crate::mcp::withheld(visible) {
        crate::skills::debug_log_line(&format!("$.tool.register ({plugin}): {visible} registered; a deny rule or deniedMcpServers withholds it from this session's tools, so not waiting for it to list"));
        return Ok(());
    }
    while started.elapsed() < LIST_WAIT {
        if crate::mcp::registered(visible) {
            crate::skills::debug_log_line(&format!("$.tool.register ({plugin}): {visible} visible after {}ms", started.elapsed().as_millis()));
            return Ok(());
        }
        tokio::time::sleep(LIST_POLL).await;
    }
    crate::skills::debug_log_at("WARN", &format!("$.tool.register ({plugin}): {visible} not yet in the session's tools after {}ms; resolving anyway", LIST_WAIT.as_millis()));
    Ok(())
}

pub(super) async fn dispose_tool(plugin: &str, visible: &str) -> bool {
    let key = server_key(plugin);
    let count = tool_count(plugin);
    let started = std::time::Instant::now();
    if count == 0 {
        let _ = tokio::time::timeout(LIST_WAIT, crate::mcp::unmount_dynamic(&key)).await;
    } else {
        match super::loopback::served(plugin, count).await {
            Ok(config) => {
                let _ = tokio::time::timeout(LIST_WAIT, crate::mcp::mount_dynamic(&key, config)).await;
            }
            Err(error) => crate::skills::debug_log_at("ERROR", &format!("registration.dispose ({plugin}): {visible}: the server was not served again: {error}")),
        }
    }
    while started.elapsed() < LIST_WAIT {
        if !crate::mcp::registered(visible) {
            return true;
        }
        tokio::time::sleep(LIST_POLL).await;
    }
    false
}

pub(super) fn answer(plugin: String, source: String, op: String, args: Value, done: Box<dyn FnOnce(super::engine::Answer) + Send>) {
    let problem = if op == "tool.register" { tool_problem(&args) } else { dispose_problem(&args) };
    if let Some(problem) = problem {
        return done(Err(format!("{plugin}: {op}: {problem} (host check)")));
    }
    let kind = args.get("kind").and_then(Value::as_str).unwrap_or_default().to_string();
    let name = args.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
    if op == "registration.dispose" {
        let visible = (kind == "tool")
            .then(|| locked(&TOOLS).iter().find(|held| held.plugin == plugin && (held.visible == name || held.name() == name)).map(|held| held.visible.clone()))
            .flatten();
        let removed = dispose(&plugin, &kind, &name);
        return match (removed, visible, super::IO_RUNTIME.as_ref()) {
            (true, Some(visible), Some(io)) => {
                io.spawn(async move {
                    dispose_tool(&plugin, &visible).await;
                    done(Ok(None));
                });
            }
            _ => done(Ok(None)),
        };
    }
    let Some(io) = super::IO_RUNTIME.as_ref() else {
        return done(Err(format!("{plugin}: $.tool.register: this host cannot add tools at run time (no in-process MCP server registrar installed)")));
    };
    io.spawn(async move { done(register_tool(&plugin, &source, args).await.map(Some)) });
}

fn dispose_problem(args: &Value) -> Option<String> {
    let kind = args.get("kind").and_then(Value::as_str);
    (!(matches!(kind, Some("agent" | "command" | "tool")) && args.get("name").is_some_and(Value::is_string))).then(|| "takes { kind, name }".to_string())
}

pub(super) fn served_tools(plugin: &str) -> Vec<Value> {
    locked(&TOOLS).iter().filter(|held| held.plugin == plugin).map(|held| {
        let mut schema = held.spec.get("inputSchema").and_then(Value::as_object).cloned().unwrap_or_default();
        schema.insert("type".into(), json!("object"));
        let mut listed = json!({
            "name": held.name(),
            "description": held.spec.get("description").cloned().unwrap_or(Value::Null),
            "inputSchema": schema,
        });
        if let Some(deferred) = held.spec.get("isDeferred").and_then(Value::as_bool) {
            listed["_meta"] = json!({ "anthropic/alwaysLoad": !deferred });
        }
        listed
    }).collect()
}

pub(super) fn agent_problem(spec: &Value) -> Option<String> {
    named_problem(spec)
        .or_else(|| text_problem(spec.get("description")))
        .or_else(|| (!spec.get("prompt").and_then(Value::as_str).is_some_and(|prompt| !prompt.trim().is_empty())).then(|| "prompt is a non-empty string".into()))
}

pub(super) fn register_agent(plugin: &str, spec: Value) -> Result<Value, String> {
    let name = spec.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
    let agent_type = format!("{}:{name}", server_key(plugin));
    let mut fields = spec.as_object().cloned().unwrap_or_default();
    fields.remove("name");
    if let Err(error) = definition(&agent_type, &fields) {
        return Err(format!("{plugin}: $.agent.register: \"{name}\" refused: {error}"));
    }
    let mut agents = locked(&AGENTS);
    let prior = agents.iter().find(|held| held.agent_type == agent_type).cloned();
    if prior.as_ref().is_some_and(|prior| prior.plugin == plugin && same_spec(&prior.spec, &spec)) {
        crate::skills::debug_log_line(&format!("$.agent.register ({plugin}): {agent_type} unchanged; not re-registered"));
        return Ok(json!({ "agent": agent_type }));
    }
    agents.retain(|held| held.agent_type != agent_type);
    agents.push(Agent { plugin: plugin.to_string(), agent_type: agent_type.clone(), spec });
    drop(agents);
    crate::skills::debug_log_line(&format!("$.agent.register ({plugin}): {agent_type} {}", if prior.is_none() { "listed" } else { "replaced" }));
    crate::listing_watch::invalidate();
    Ok(json!({ "agent": agent_type }))
}

fn definition(agent_type: &str, fields: &Map<String, Value>) -> Result<crate::agents::AgentDef, String> {
    let mut definitions = Map::new();
    definitions.insert(agent_type.to_string(), Value::Object(fields.clone()));
    let raw = Value::Object(definitions).to_string();
    let mut parsed = crate::agents::parse_cli_definitions(&[raw]).map_err(|error| {
        let text = error.to_string();
        text.strip_prefix("Error: Invalid --agents configuration:\n").unwrap_or(&text).replace('\n', "; ")
    })?;
    let mut agent = parsed.pop().ok_or_else(|| "the definition was not read".to_string())?;
    agent.source = crate::agents::AgentSource::Plugin;
    Ok(agent)
}

pub(super) fn dispose(plugin: &str, kind: &str, name: &str) -> bool {
    let removed = match kind {
        "command" => {
            let mut commands = locked(&COMMANDS);
            let before = commands.len();
            commands.retain(|held| !(held.plugin == plugin && held.name() == name));
            before != commands.len()
        }
        "tool" => {
            let mut tools = locked(&TOOLS);
            let before = tools.len();
            tools.retain(|held| !(held.plugin == plugin && (held.visible == name || held.name() == name)));
            before != tools.len()
        }
        "agent" => {
            let mut agents = locked(&AGENTS);
            let before = agents.len();
            agents.retain(|held| !(held.plugin == plugin && held.agent_type == name));
            let removed = before != agents.len();
            if removed {
                crate::listing_watch::invalidate();
            }
            removed
        }
        _ => false,
    };
    if removed {
        crate::skills::debug_log_line(&format!("registration.dispose ({plugin}): {kind} {name} taken back"));
    }
    removed
}

pub(super) fn forget(plugin: &str) {
    locked(&COMMANDS).retain(|held| held.plugin != plugin);
    let mut tools = locked(&TOOLS);
    let served = tools.iter().any(|held| held.plugin == plugin);
    tools.retain(|held| held.plugin != plugin);
    drop(tools);
    if let (true, Some(io)) = (served, super::IO_RUNTIME.as_ref()) {
        let key = server_key(plugin);
        io.spawn(async move { crate::mcp::unmount_dynamic(&key).await });
    }
    let mut agents = locked(&AGENTS);
    let before = agents.len();
    agents.retain(|held| held.plugin != plugin);
    if before != agents.len() {
        crate::listing_watch::invalidate();
    }
}

pub(crate) fn command(typed: &str) -> Option<Command> {
    let commands = locked(&COMMANDS);
    commands.iter().find(|held| held.name() == typed)
        .or_else(|| commands.iter().find(|held| held.aliases().iter().any(|alias| alias == typed)))
        .cloned()
}

pub(crate) fn commands() -> Vec<Command> {
    locked(&COMMANDS).clone()
}

pub(crate) fn command_list(cwd: &std::path::Path, model: &str) -> Vec<Value> {
    use crate::commands::CommandScope;
    let registered = commands();
    let custom_commands = crate::commands::load_custom_commands(cwd);
    let custom_skills = crate::commands::load_custom_skills(cwd);
    let prompts: Vec<String> = crate::mcp::prompts::commands().into_iter().map(|prompt| prompt.name).collect();
    let prefix = |name: &str| name.split_once(':').map(|(plugin, _)| plugin.to_string());
    crate::sdk_control::initialize::commands_listing(cwd, model)
        .into_iter()
        .filter_map(|row| {
            let name = row.get("name")?.as_str()?.to_string();
            let scope = custom_commands
                .iter()
                .find(|command| command.name.trim_start_matches('/') == name)
                .map(|command| command.scope)
                .or_else(|| custom_skills.iter().find(|skill| skill.name == name).map(|skill| skill.scope));
            let (source, plugin) = if let Some(held) = registered.iter().find(|held| held.name() == name) {
                ("plugin", Some(held.plugin.clone()))
            } else if prompts.contains(&name) {
                ("mcp", None)
            } else {
                match scope {
                    Some(CommandScope::Plugin) => ("plugin", prefix(&name)),
                    Some(CommandScope::User | CommandScope::Project) => ("user", None),
                    None if name.contains(':') => ("plugin", prefix(&name)),
                    None => ("builtin", None),
                }
            };
            let mut out = Map::new();
            out.insert("name".into(), json!(name));
            out.insert("description".into(), row.get("description").cloned().unwrap_or_else(|| json!("")));
            out.insert("source".into(), json!(source));
            if let Some(plugin) = plugin {
                out.insert("plugin".into(), json!(plugin));
            }
            Some(Value::Object(out))
        })
        .collect()
}

pub(crate) fn tool(name: &str) -> Option<Tool> {
    locked(&TOOLS).iter().find(|held| held.visible == name).cloned()
}

pub(crate) fn tool_defs() -> Vec<crate::api::ToolDef> {
    let mut defs: Vec<crate::api::ToolDef> = locked(&TOOLS).iter().map(Tool::def).collect();
    defs.sort_by(|a, b| a.name.cmp(&b.name));
    defs
}

pub(crate) fn servers() -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for held in locked(&TOOLS).iter() {
        let key = server_key(&held.plugin);
        if !out.iter().any(|(at, _)| *at == key) {
            out.push((key, held.source.clone()));
        }
    }
    out
}

pub(crate) fn tool_trait(name: &str, key: &str) -> bool {
    tool(name).is_some_and(|held| held.trait_set(key))
}

pub(crate) fn agent_defs() -> Vec<crate::agents::AgentDef> {
    locked(&AGENTS).iter().filter_map(|held| {
        let mut fields = held.spec.as_object().cloned().unwrap_or_default();
        fields.remove("name");
        definition(&held.agent_type, &fields).ok()
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_checks_name_description_flags_and_aliases() {
        assert_eq!(command_problem(&json!({ "name": "bad name", "description": "d" })).as_deref(), Some("name is letters, digits, _ or - (up to 64)"));
        assert_eq!(command_problem(&json!({ "name": "go", "description": " " })).as_deref(), Some("needs a description"));
        assert_eq!(command_problem(&json!({ "name": "go", "description": "d", "isHidden": "yes" })).as_deref(), Some("isHidden is true or false"));
        assert_eq!(command_problem(&json!({ "name": "go", "description": "d", "aliases": ["GO"] })).as_deref(), Some("the alias GO repeats the name or another alias"));
        assert_eq!(command_problem(&json!({ "name": "go", "description": "d", "argumentHint": 3 })).as_deref(), Some("argumentHint is a string"));
        assert_eq!(command_problem(&json!({ "name": "go", "description": "d", "aliases": ["g", "gg"] })), None);
    }

    #[test]
    fn a_name_another_plugin_holds_is_refused_and_dispose_frees_it() {
        let cwd = std::env::temp_dir();
        let spec = json!({ "name": "zz-reg-free", "description": "d" });
        assert_eq!(register_command("alpha", spec.clone(), &cwd).unwrap(), json!({ "command": "zz-reg-free" }));
        assert_eq!(
            register_command("beta", spec.clone(), &cwd).unwrap_err(),
            "beta: $.command.register: \"/zz-reg-free\" refused: the plugin alpha registered it already"
        );
        assert!(command("zz-reg-free").is_some_and(|held| held.unanswered().starts_with("alpha registered /zz-reg-free but no command.run hook")));
        assert!(!dispose("beta", "command", "zz-reg-free"), "only the holder takes it back");
        assert!(dispose("alpha", "command", "zz-reg-free"));
        assert!(register_command("beta", spec, &cwd).is_ok());
        forget("beta");
        assert!(command("zz-reg-free").is_none());
    }

    #[test]
    fn a_builtin_name_is_refused() {
        let made = register_command("alpha", json!({ "name": "help", "description": "d" }), &std::env::temp_dir());
        assert_eq!(made.unwrap_err(), "alpha: $.command.register: \"/help\" refused: it is the built-in /help");
    }

    #[test]
    fn tool_traits_that_do_not_hold_are_dropped_alone_and_deferral_follows_is_deferred() {
        let spec = json!({ "name": "lookup", "description": "Look up", "inputSchema": {}, "isReadOnly": true, "runsCode": true, "title": "a\nb", "isDeferred": false });
        let made = register("zz-traits", "zz-traits", spec, None).unwrap().0;
        assert_eq!(made, json!({ "tool": "mcp__zz-traits__lookup" }));
        let held = tool("mcp__zz-traits__lookup").unwrap();
        assert!(held.spec.get("isReadOnly").is_none(), "isReadOnly beside runsCode is dropped");
        assert!(held.spec.get("title").is_none());
        assert!(tool_trait("mcp__zz-traits__lookup", "runsCode"));
        let def = held.def();
        assert!(!def.defer_loading, "isDeferred: false lists the schema from the start");
        assert_eq!(def.input_schema, json!({ "type": "object" }));
        assert!(held.unanswered().contains("on(\"tool.run\", { tool: \"mcp__zz-traits__lookup\" }"));
        assert!(dispose("zz-traits", "tool", "lookup"));
        assert!(tool("mcp__zz-traits__lookup").is_none());
    }

    #[test]
    fn tool_and_agent_host_checks() {
        assert_eq!(tool_problem(&json!({ "name": "t", "description": "d", "inputSchema": [] })).as_deref(), Some("inputSchema must be a JSON schema object"));
        assert_eq!(tool_problem(&json!({ "name": "t", "description": "d", "inputSchema": {}, "isDeferred": 1 })).as_deref(), Some("isDeferred is true or false"));
        assert_eq!(agent_problem(&json!({ "name": "a", "description": "d", "prompt": "" })).as_deref(), Some("prompt is a non-empty string"));
    }
}
