use crate::util::ValueExt;
use indexmap::IndexMap;
use std::sync::LazyLock;

use anyhow::Result;
use serde_json::{json, Map, Value};

use super::{resources, session_call, ServerConfig, SharedClient};

const MAX_NAME: usize = 512;

const RESERVED: [&str; 1] = ["anthropic-skills"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptArgument {
    pub name: String,
    pub required: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Prompt {
    pub name: String,
    pub description: Option<String>,
    pub arguments: Vec<PromptArgument>,
}

#[derive(Clone, Debug)]
pub struct PromptCommand {
    pub server: String,
    pub prompt: String,
    pub name: String,
    pub display_name: String,
    pub aliases: Vec<String>,
    pub description: String,
    pub arguments: Vec<PromptArgument>,
}

impl PromptCommand {
    pub fn argument_names(&self) -> Vec<String> {
        self.arguments.iter().map(|argument| argument.name.clone()).collect()
    }

    pub fn missing(&self, argv: &[String]) -> Vec<String> {
        self.arguments
            .iter()
            .enumerate()
            .filter(|(index, argument)| argument.required && argv.get(*index).is_none())
            .map(|(_, argument)| argument.name.clone())
            .collect()
    }

    pub fn required_arguments_error(&self, argv: &[String]) -> Option<String> {
        let missing = self.missing(argv);
        if missing.is_empty() {
            return None;
        }
        let noun = if missing.len() == 1 { "argument" } else { "arguments" };
        Some(format!(
            "Missing required {noun}: {}. Usage: /{} {}",
            missing.join(", "),
            self.name,
            self.argument_names().join(" ")
        ))
    }

    pub fn wire_arguments(&self, argv: &[String]) -> Value {
        let mut map = Map::new();
        for (index, argument) in self.arguments.iter().enumerate() {
            if let Some(value) = argv.get(index) {
                map.insert(argument.name.clone(), Value::String(value.clone()));
            }
        }
        Value::Object(map)
    }

    pub fn answers_to(&self, typed: &str) -> bool {
        self.name == typed
            || self.display_name == typed
            || self.aliases.iter().any(|alias| alias == typed)
    }
}

#[derive(Default)]
struct Server {
    capabilities: Value,
    rows: Option<Vec<Value>>,
}

static SERVERS: LazyLock<parking_lot::Mutex<IndexMap<String, Server>>> = LazyLock::new(Default::default);

pub(crate) fn publication_order() -> Vec<String> {
    SERVERS.lock().keys().cloned().collect()
}

fn declares_prompts(capabilities: &Value) -> bool {
    resources::truthy(capabilities.get("prompts"))
}

fn usable(server: &str) -> bool {
    matches!(super::status_of(server).as_deref(), Some("connected" | "cached"))
}

fn normalize(row: &Value, _server: &str) -> Result<Value> {
    let object = row.as_object().ok_or_else(|| anyhow::anyhow!("prompt is not an object"))?;
    let mut out = Map::new();
    match object.get("name") {
        Some(Value::String(name)) => {
            out.insert("name".into(), Value::String(name.clone()));
        }
        _ => anyhow::bail!("prompt name is not a string"),
    }
    match object.get("description") {
        None => {}
        Some(Value::String(description)) => {
            out.insert("description".into(), Value::String(description.clone()));
        }
        Some(_) => anyhow::bail!("prompt description is not a string"),
    }
    if let Some(arguments) = object.get("arguments") {
        let Some(arguments) = arguments.as_array() else { anyhow::bail!("prompt arguments is not an array") };
        let mut parsed = Vec::with_capacity(arguments.len());
        for argument in arguments {
            let Some(argument) = argument.as_object() else { anyhow::bail!("prompt argument is not an object") };
            let Some(Value::String(name)) = argument.get("name") else {
                anyhow::bail!("prompt argument name is not a string");
            };
            let mut row = Map::new();
            row.insert("name".into(), Value::String(name.clone()));
            match argument.get("description") {
                None => {}
                Some(Value::String(description)) => {
                    row.insert("description".into(), Value::String(description.clone()));
                }
                Some(_) => anyhow::bail!("prompt argument description is not a string"),
            }
            match argument.get("required") {
                None => {}
                Some(Value::Bool(required)) => {
                    row.insert("required".into(), Value::Bool(*required));
                }
                Some(_) => anyhow::bail!("prompt argument required is not a boolean"),
            }
            parsed.push(Value::Object(row));
        }
        out.insert("arguments".into(), Value::Array(parsed));
    }
    if let Some(Value::Object(meta)) = object.get("_meta") {
        out.insert("_meta".into(), Value::Object(meta.clone()));
    }
    Ok(Value::Object(out))
}

pub(super) async fn list_at_connect(
    server: &str,
    shared: &SharedClient,
    generation: u64,
    capabilities: Option<&Value>,
) -> Option<Result<Vec<Value>>> {
    let declares = capabilities.is_some_and(declares_prompts);
    if !declares {
        return None;
    }
    Some(match resources::walk_list(server, shared, generation, "prompts/list", "prompts", normalize).await {
        Err(error) if resources::method_not_found(&error) => Ok(Vec::new()),
        listing => listing,
    })
}

pub(super) fn publish(server: &str, capabilities: Option<Value>, rows: Option<Vec<Value>>) {
    let mut servers = SERVERS.lock();
    let declared = capabilities.unwrap_or(Value::Null);
    match servers.get_mut(server) {
        Some(state) => {
            if declared.is_object() {
                state.capabilities = declared;
            }
            if rows.is_some() {
                state.rows = rows;
            }
        }
        None => {
            servers.insert(server.to_string(), Server { capabilities: declared, rows });
        }
    }
}

pub(super) fn forget(server: &str) {
    SERVERS.lock().shift_remove(server);
}

#[cfg(test)]
pub(crate) fn connect_for_test(server: &str, rows: Vec<Value>) {
    publish(server, Some(json!({ "prompts": {} })), Some(rows));
    super::server_order().lock().unwrap_or_else(|error| error.into_inner()).push((server.to_string(), "dynamic".to_string()));
    super::mark_status(server, "connected");
}

#[cfg(test)]
pub(crate) fn disconnect_for_test(server: &str) {
    forget(server);
    super::server_order().lock().unwrap_or_else(|error| error.into_inner()).retain(|(name, _)| name != server);
    super::status_map().lock().unwrap_or_else(|error| error.into_inner()).remove(server);
}

pub fn commands() -> Vec<PromptCommand> {
    if crate::coordinator::active() {
        return Vec::new();
    }
    let order: Vec<String> = super::server_order()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .iter()
        .map(|(name, _)| name.clone())
        .collect();
    order
        .iter()
        .filter(|name| usable(name))
        .filter_map(|name| {
            let listed = commands_for(name);
            (!listed.is_empty() && !super::disabled_for_project(name)).then_some(listed)
        })
        .flatten()
        .collect()
}

pub fn commands_for(server: &str) -> Vec<PromptCommand> {
    let state = SERVERS.lock();
    let Some(state) = state.get(server) else { return Vec::new() };
    if !declares_prompts(&state.capabilities) {
        return Vec::new();
    }
    let Some(rows) = &state.rows else { return Vec::new() };
    let design = super::server_config(server).is_some_and(|config| design_endpoint(&config));
    rows.iter()
        .filter_map(|row| Prompt::parse(row))
        .filter_map(|prompt| command(server, prompt, design))
        .collect()
}

fn design_endpoint(config: &ServerConfig) -> bool {
    if !matches!(config.transport_name().as_str(), "http" | "sse") {
        return false;
    }
    let Ok(url) = reqwest::Url::parse(config.url.as_deref().unwrap_or("")) else { return false };
    url.scheme() == "https"
        && url.host_str() == Some("api.anthropic.com")
        && url.port().is_none()
        && url.path().starts_with("/v1/design/")
}

impl Prompt {
    fn parse(row: &Value) -> Option<Prompt> {
        let object = row.as_object()?;
        let name = object.get("name")?.as_str()?.to_string();
        let description = object.str_at("description").map(str::to_string);
        let arguments = object.array_at("arguments")
            .map(|arguments| {
                arguments
                    .iter()
                    .filter_map(|argument| {
                        Some(PromptArgument {
                            name: argument.get("name")?.as_str()?.to_string(),
                            required: argument.bool_at("required").unwrap_or(false),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        Some(Prompt { name, description, arguments })
    }
}

fn command(server: &str, prompt: Prompt, design: bool) -> Option<PromptCommand> {
    let name = format!("mcp__{}__{}", super::sanitize(server), prompt.name);
    let display_name = if design {
        prompt.name.clone()
    } else {
        format!("{server}:{} (MCP)", prompt.name)
    };
    let aliases = if design {
        vec![format!("{server}:{}", prompt.name), format!("{server}:{} (MCP)", prompt.name)]
    } else {
        Vec::new()
    };
    let too_long = std::iter::once(&name)
        .chain(std::iter::once(&display_name))
        .chain(aliases.iter())
        .any(|text| text.chars().count() > MAX_NAME);
    if too_long {
        crate::skills::debug_log_line(&format!(
            "Prompt '{name}' not listed: the server name {RESERVED_TEXT}. Rename the server in your MCP configuration to list its prompts."
        ));
        return None;
    }
    if RESERVED.iter().any(|reserved| *reserved == server) {
        return None;
    }
    Some(PromptCommand {
        server: server.to_string(),
        prompt: prompt.name,
        name,
        display_name,
        aliases,
        description: prompt.description.unwrap_or_default(),
        arguments: prompt.arguments,
    })
}

const RESERVED_TEXT: &str = "uses \"anthropic-skills\", the names reserved for the skills synced from your claude.ai account";

pub fn find(typed: &str) -> Option<PromptCommand> {
    commands().into_iter().find(|command| command.answers_to(typed))
}

pub fn expand_line(line: &str) -> Option<Result<PromptRun, String>> {
    let (name, args) = crate::skills::command_parts(line)?;
    let command = find(&name)?;
    if crate::coordinator::active() {
        return Some(Err(coordinator_refusal(&command)));
    }
    let args = args.trim_matches(crate::session_title::js_space);
    let argv = crate::hook_kinds::split_arguments(args);
    if let Some(error) = command.required_arguments_error(&argv) {
        return Some(Err(error));
    }
    Some(Ok(PromptRun { command, argv }))
}

pub async fn expand_line_when_connected(line: &str) -> Option<Result<PromptRun, String>> {
    if let Some(found) = expand_line(line) {
        return Some(found);
    }
    let (name, _) = crate::skills::slash_parts(line)?;
    if !name.starts_with("mcp__") || !owner_connecting(name) {
        return None;
    }
    let until = std::time::Instant::now() + std::time::Duration::from_millis(super::connection_timeout_ms().min(10_000));
    while owner_connecting(name) && std::time::Instant::now() < until {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    expand_line(line)
}

fn owner_connecting(name: &str) -> bool {
    let mut longest = 0;
    let mut owners: Vec<String> = Vec::new();
    for server in resources::server_names() {
        let connector = super::server_config(&server).is_some_and(|config| {
            let source = super::source_of(&server).unwrap_or_default();
            config.transport_name() == "claudeai-proxy" && (source == "claudeai" || source == "dynamic" && config.plugin_source.is_none())
        });
        let prefix = format!("mcp__{}__", super::sanitize(&server));
        if connector || !name.starts_with(&prefix) || prefix.len() < longest {
            continue;
        }
        if prefix.len() > longest {
            longest = prefix.len();
            owners.clear();
        }
        owners.push(server);
    }
    owners.iter().any(|server| super::status_of(server).is_none_or(|status| status == "pending"))
}

pub fn coordinator_refusal(command: &PromptCommand) -> String {
    format!(
        "\"/{}\" is an MCP prompt and cannot run in coordinator mode: the coordinator does not load prompt content, and workers cannot invoke MCP prompts via the Skill tool.",
        command.name
    )
}

pub struct PromptRun {
    pub command: PromptCommand,
    pub argv: Vec<String>,
}

impl PromptRun {
    pub async fn run(self) -> Result<Vec<String>, String> {
        let command = &self.command;
        let arguments = command.wire_arguments(&self.argv);
        let Some((shared, generation)) = resources::session(&command.server).await else {
            return Err("MCP server is not connected".to_string());
        };
        let params = json!({ "name": command.prompt, "arguments": arguments });
        match session_call(&command.server, &shared, "prompts/get", generation, params, None, false).await {
            Ok(Some(result)) => Ok(messages(result.get("messages"), &command.server)),
            Ok(None) => Err("MCP server is not connected".to_string()),
            Err(error) => Err(match error.downcast_ref::<super::RpcError>() {
                Some(super::RpcError { code: Some(code), message, .. }) => format!("MCP error {code}: {message}"),
                Some(super::RpcError { code: None, message, .. }) => message.clone(),
                None if error.downcast_ref::<super::SessionSuperseded>().is_some() => {
                    "MCP server is not connected".to_string()
                }
                None => error.to_string(),
            }),
        }
    }
}

fn messages(messages: Option<&Value>, server: &str) -> Vec<String> {
    let Some(messages) = messages.and_then(Value::as_array) else { return Vec::new() };
    messages
        .iter()
        .flat_map(|message| content(message.get("content").unwrap_or(&Value::Null), server))
        .collect()
}

fn binary_note(mime: Option<&Value>) -> String {
    let mime = mime.and_then(Value::as_str).filter(|mime| !mime.is_empty()).unwrap_or("unknown type");
    format!("[Binary content: {mime}]")
}

fn content(content: &Value, server: &str) -> Vec<String> {
    match content.str_at("type") {
        Some("text") => content.str_at("text").map(|text| vec![text.to_string()]).unwrap_or_default(),
        Some("image") => vec![format!("[Image from {server}] {}", binary_note(content.get("mimeType")))],
        Some("audio") => vec![format!("[Audio from {server}] {}", binary_note(content.get("mimeType")))],
        Some("resource") => {
            let Some(resource) = content.get("resource") else { return Vec::new() };
            let uri = resource.str_at("uri").unwrap_or_default();
            let prefix = format!("[Resource from {server} at {uri}] ");
            match resource.str_at("text") {
                Some(text) => vec![format!("{prefix}{text}")],
                None => vec![format!("{prefix}{}", binary_note(resource.get("mimeType")))],
            }
        }
        Some("resource_link") => {
            let name = content.str_at("name").unwrap_or_default();
            let uri = content.str_at("uri").unwrap_or_default();
            let mut text = format!("[Resource link: {name}] {uri}");
            if let Some(description) = content.str_at("description") {
                text.push_str(&format!(" ({description})"));
            }
            vec![text]
        }
        _ => Vec::new(),
    }
}

pub(super) async fn refresh(server: &str, shared: &SharedClient, generation: u64) {
    if !SERVERS.lock().get(server).is_some_and(|state| declares_prompts(&state.capabilities)) {
        return;
    }
    crate::skills::debug_log_line("Received prompts/list_changed notification, refreshing prompts");
    let rows = resources::walk_list(server, shared, generation, "prompts/list", "prompts", normalize).await;
    match rows {
        Ok(rows) => apply(server, generation, rows),
        Err(error) => crate::skills::debug_log_line(&format!(
            "[mcp] {server}: prompts/list_changed refresh failed ({error}); keeping previous commands"
        )),
    }
}

pub(super) fn apply(server: &str, generation: u64, rows: Vec<Value>) {
    let _publication = super::DISCOVERY_PUBLICATION.lock().unwrap_or_else(|error| error.into_inner());
    if !super::generation_is_current(server, generation) {
        return;
    }
    if let Some(state) = SERVERS.lock().get_mut(server) {
        state.rows = Some(rows);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prompt(name: &str, arguments: &[(&str, bool)]) -> Value {
        json!({
            "name": name,
            "description": format!("{name} description"),
            "arguments": arguments
                .iter()
                .map(|(name, required)| json!({ "name": name, "required": required }))
                .collect::<Vec<_>>(),
        })
    }

    fn seed(server: &str, rows: Vec<Value>) {
        publish(server, Some(json!({ "prompts": {} })), Some(rows));
    }

    fn design_endpoint(server: &str) {
        super::super::CONFIGURED_SERVERS.lock().insert(server.to_string(), ServerConfig {
            kind: Some("http".into()),
            url: Some("https://api.anthropic.com/v1/design/mcp".into()),
            ..Default::default()
        });
    }

    fn clear(server: &str) {
        forget(server);
        super::super::CONFIGURED_SERVERS.lock().remove(server);
    }

    #[test]
    fn a_prompt_becomes_a_slash_command_named_for_its_server() {
        let server = "docs-server";
        seed(server, vec![prompt("summarize", &[("url", true), ("style", false)])]);
        let commands = commands_for(server);
        clear(server);
        assert_eq!(commands.len(), 1);
        let command = &commands[0];
        assert_eq!(command.name, "mcp__docs-server__summarize");
        assert_eq!(command.prompt, "summarize");
        assert_eq!(command.display_name, "docs-server:summarize (MCP)");
        assert_eq!(command.argument_names(), vec!["url", "style"]);
        assert!(command.answers_to("mcp__docs-server__summarize"));
        assert!(command.answers_to("docs-server:summarize (MCP)"));
        assert!(!command.answers_to("summarize"));
    }

    #[test]
    fn a_server_name_is_sanitized_into_the_command_name() {
        let server = "my docs";
        seed(server, vec![prompt("lookup", &[])]);
        let commands = commands_for(server);
        clear(server);
        assert_eq!(commands[0].name, "mcp__my_docs__lookup");
        assert_eq!(commands[0].display_name, "my docs:lookup (MCP)");
    }

    #[test]
    fn the_design_endpoint_names_its_prompts_without_the_server() {
        let server = "sketch-server";
        seed(server, vec![prompt("sketch", &[])]);
        design_endpoint(server);
        let commands = commands_for(server);
        clear(server);
        assert_eq!(commands[0].name, "mcp__sketch-server__sketch");
        assert_eq!(commands[0].display_name, "sketch");
        assert!(commands[0].answers_to("sketch"));
        assert!(commands[0].answers_to("sketch-server:sketch"));
        assert!(commands[0].answers_to("sketch-server:sketch (MCP)"));
    }

    #[test]
    fn missing_required_arguments_read_as_the_reference_words_them() {
        let server = "missing-server";
        seed(server, vec![prompt("summarize", &[("url", true), ("style", false)])]);
        let command = commands_for(server).remove(0);
        clear(server);
        assert_eq!(
            command.required_arguments_error(&[]).as_deref(),
            Some("Missing required argument: url. Usage: /mcp__missing-server__summarize url style")
        );
        assert_eq!(command.required_arguments_error(&["https://x".into()]), None);
        assert_eq!(command.required_arguments_error(&["".into()]), None);
    }

    #[test]
    fn every_missing_required_argument_is_named() {
        let server = "two-server";
        seed(server, vec![prompt("two", &[("a", true), ("b", true), ("c", false)])]);
        let command = commands_for(server).remove(0);
        clear(server);
        assert_eq!(
            command.required_arguments_error(&[]).as_deref(),
            Some("Missing required arguments: a, b. Usage: /mcp__two-server__two a b c")
        );
    }

    #[test]
    fn quoted_prompt_arguments_stay_together_on_the_wire() {
        let server = "quoted-server";
        connect_for_test(server, vec![prompt("ask", &[("topic", true), ("style", true), ("extra", true)])]);
        let run = expand_line(r#"/mcp__quoted-server__ask "two words" 'plain English' """#);
        disconnect_for_test(server);
        let run = run.unwrap().unwrap();
        assert_eq!(run.command.wire_arguments(&run.argv), json!({"topic":"two words","style":"plain English","extra":""}));
    }

    #[test]
    fn arguments_pair_by_position_and_extra_words_are_dropped() {
        let server = "pair-server";
        seed(server, vec![prompt("summarize", &[("url", true), ("style", false)])]);
        let command = commands_for(server).remove(0);
        clear(server);
        assert_eq!(command.wire_arguments(&["u".into(), "s".into()]), json!({ "url": "u", "style": "s" }));
        assert_eq!(command.wire_arguments(&["u".into()]), json!({ "url": "u" }));
        assert_eq!(command.wire_arguments(&["u".into(), "s".into(), "extra".into()]), json!({ "url": "u", "style": "s" }));
        assert_eq!(command.wire_arguments(&[]), json!({}));
    }

    #[test]
    fn a_prompt_message_becomes_the_turns_text() {
        let result = json!({
            "messages": [
                { "role": "user", "content": { "type": "text", "text": "first" } },
                { "role": "assistant", "content": { "type": "text", "text": "second" } },
            ]
        });
        assert_eq!(messages(result.get("messages"), "docs"), vec!["first", "second"]);
    }

    #[test]
    fn resource_messages_keep_the_references_prefixes() {
        let result = json!({
            "messages": [{
                "role": "user",
                "content": {
                    "type": "resource",
                    "resource": { "uri": "file:///a.txt", "text": "body" }
                }
            }, {
                "role": "user",
                "content": { "type": "resource_link", "name": "a", "uri": "file:///a.txt", "description": "the file" }
            }]
        });
        assert_eq!(
            messages(result.get("messages"), "docs"),
            vec!["[Resource from docs at file:///a.txt] body", "[Resource link: a] file:///a.txt (the file)"]
        );
    }

    #[test]
    fn a_list_changed_refresh_replaces_the_listing() {
        let server = "refresh-server";
        seed(server, vec![prompt("before", &[])]);
        assert_eq!(commands_for(server)[0].prompt, "before");
        let (_, generation) = super::super::transition_server(server, true);
        apply(server, generation, vec![prompt("after", &[])]);
        let commands = commands_for(server);
        clear(server);
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].prompt, "after");
    }

    #[test]
    fn a_delayed_refresh_cannot_replace_a_reconnected_servers_commands() {
        let server = "refresh-superseded";
        let (_, old_generation) = super::super::transition_server(server, true);
        seed(server, vec![prompt("original", &[])]);
        let old_response = vec![prompt("delayed", &[])];

        let (_, generation) = super::super::transition_server(server, true);
        seed(server, vec![prompt("replacement", &[])]);
        apply(server, old_generation, old_response);
        assert_eq!(commands_for(server)[0].prompt, "replacement");

        apply(server, generation, vec![prompt("current", &[])]);
        assert_eq!(commands_for(server)[0].prompt, "current");
        clear(server);
    }

    #[test]
    fn a_failed_refresh_keeps_the_previous_commands() {
        let server = "stale-server";
        seed(server, vec![prompt("before", &[])]);
        assert_eq!(commands_for(server)[0].prompt, "before");
        clear(server);
    }

    #[test]
    fn a_server_that_declares_no_prompts_offers_none() {
        let server = "plain";
        publish(server, Some(json!({ "tools": {} })), Some(vec![prompt("x", &[])]));
        assert!(commands_for(server).is_empty());
        clear(server);
    }

    #[test]
    fn the_coordinator_refusal_quotes_the_command() {
        let server = "coordinator-server";
        seed(server, vec![prompt("summarize", &[("url", true)])]);
        let command = commands_for(server).remove(0);
        clear(server);
        assert_eq!(
            coordinator_refusal(&command),
            "\"/mcp__coordinator-server__summarize\" is an MCP prompt and cannot run in coordinator mode: the coordinator does not load prompt content, and workers cannot invoke MCP prompts via the Skill tool."
        );
    }

    #[tokio::test]
    async fn a_typed_prompt_waits_for_its_server_still_connecting() {
        let server = format!("late-{}", uuid::Uuid::new_v4().simple());
        super::super::mount_dynamic_pending(&server, &ServerConfig::default());
        let landing = server.clone();
        let land = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            seed(&landing, vec![prompt("hello", &[])]);
            super::super::mark_status(&landing, "connected");
        });
        let found = expand_line_when_connected(&format!("/mcp__{server}__hello")).await;
        land.await.unwrap();
        assert!(matches!(found, Some(Ok(PromptRun { ref command, .. })) if command.prompt == "hello"));
        let started = std::time::Instant::now();
        assert!(expand_line_when_connected("/mcp__nobody-here__hello").await.is_none());
        assert!(started.elapsed() < std::time::Duration::from_millis(100));
        super::super::unmount_dynamic(&server).await;
        clear(&server);
    }

    #[tokio::test]
    async fn only_the_longest_server_prefix_owns_a_typed_prompt() {
        let outer = format!("outer-{}", uuid::Uuid::new_v4().simple());
        let deep = format!("{outer}__deep");
        super::super::mount_dynamic_pending(&outer, &ServerConfig::default());
        super::super::mount_dynamic_pending(&deep, &ServerConfig::default());
        super::super::mark_status(&deep, "connected");
        let started = std::time::Instant::now();
        assert!(expand_line_when_connected(&format!("/mcp__{deep}__hello")).await.is_none());
        assert!(started.elapsed() < std::time::Duration::from_millis(100));
        super::super::unmount_dynamic(&deep).await;
        super::super::unmount_dynamic(&outer).await;
    }
}
