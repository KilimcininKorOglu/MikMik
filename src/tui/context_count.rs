use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;

use futures_util::future::join_all;
use serde_json::{json, Value};

use super::{App, ContextUsage};
use crate::api::{ApiClient, ToolDef};

pub(super) type Cache = Arc<Mutex<HashMap<String, u64>>>;

pub(super) struct Inputs {
    pub authority: crate::api::ContextAuthority,
    pub tools: Vec<(ToolDef, bool)>,
    pub system_tools: Vec<ToolDef>,
    pub system_deferred: Vec<ToolDef>,
    pub loaded: Vec<ToolDef>,
}

impl Inputs {
    pub fn capture(app: &App) -> Option<Self> {
        let loaded = app.rt.loaded_tools.lock().ok()?.clone();
        let (authority, eligible) = crate::api::ContextAuthority::capture(app.rt.policy.clone())?;
        let fallback = app.rt.api.tool_search_refused();
        let tools = context_tools(&app.tools, &loaded, &eligible, fallback);
        let mut system_tools = system_tool_candidates(
            &app.tools, &loaded, fallback, crate::tools::is_deferred_schema,
        );
        authority.with_policy_current(|policy| {
            retain_allowed_system_tools(&mut system_tools, policy);
        })?;
        if fallback {
            let candidates = crate::tools::deferred_defs_for(&app.model).into_iter().chain(crate::tools::plan_defs());
            authority.with_policy_current(|policy| {
                for mut def in candidates {
                    if app.rt.enabled_tools.contains(&def.name)
                        && !policy.denies_entire_tool(&def.name)
                        && !system_tools.iter().any(|existing| existing.name == def.name) {
                        def.defer_loading = false;
                        system_tools.push(def);
                    }
                }
            })?;
            for def in &mut system_tools {
                def.defer_loading = false;
            }
            crate::tools::sort_defs(&mut system_tools);
        }
        let mut system_deferred = if !has_deferred_system_catalog(&system_tools, fallback) {
            Vec::new()
        } else {
            let candidates = crate::tools::deferred_defs_for(&app.model).into_iter().chain(crate::tools::plan_defs());
            authority.with_policy_current(|policy| {
                let mut defs = deferred_system_tools(candidates, &app.rt.enabled_tools, &loaded, policy, crate::tools::is_deferred_schema);
                defs.extend(crate::tools::task_list_defs(&app.model).into_iter().filter(|def| !loaded.iter().any(|tool| tool.name == def.name)
                    && !policy.denies_entire_tool(&def.name)));
                defs
            })?
        };
        system_deferred.retain(|def| !system_tools.iter().any(|listed| listed.name == def.name));
        Some(Self { authority, tools, system_tools, system_deferred, loaded })
    }
}

fn has_deferred_system_catalog(system_tools: &[ToolDef], fallback: bool) -> bool {
    !fallback && system_tools.iter().any(|tool| tool.name == "ToolSearch")
}

fn system_tool_candidates(
    listed: &[ToolDef],
    loaded: &[ToolDef],
    fallback: bool,
    is_deferred: impl Fn(&str) -> bool,
) -> Vec<ToolDef> {
    let eligible = |tool: &ToolDef| !tool.name.starts_with("mcp__")
        && (!fallback || !matches!(tool.name.as_str(), "ToolSearch" | "DeferredToolPlaceholder"));
    let mut tools: Vec<ToolDef> = listed.iter()
        .filter(|tool| eligible(tool) && (fallback || !is_deferred(&tool.name)
            || (!tool.defer_loading && tool.name != "DeferredToolPlaceholder")
            || loaded.iter().any(|item| item.name == tool.name)))
        .cloned().collect();
    for tool in loaded.iter().filter(|tool| eligible(tool)) {
        if !tools.iter().any(|item| item.name == tool.name) {
            tools.push(tool.clone());
        }
    }
    crate::tools::sort_defs(&mut tools);
    tools
}

fn retain_allowed_system_tools(
    tools: &mut Vec<ToolDef>,
    policy: &crate::permissions::PermissionPolicy,
) {
    tools.retain(|def| !policy.denies_entire_tool(&def.name));
}

fn deferred_system_tools(
    candidates: impl Iterator<Item = ToolDef>,
    enabled: &[String],
    loaded: &[ToolDef],
    policy: &crate::permissions::PermissionPolicy,
    is_deferred: impl Fn(&str) -> bool,
) -> Vec<ToolDef> {
    candidates.filter(|def| is_deferred(&def.name)
        && enabled.contains(&def.name)
        && !loaded.iter().any(|tool| tool.name == def.name)
        && !policy.denies_entire_tool(&def.name)).collect()
}

fn context_tools(
    listed: &[ToolDef],
    loaded: &[ToolDef],
    eligible: &[crate::mcp::ContextMcpTool],
    fallback: bool,
) -> Vec<(ToolDef, bool)> {
    let mut tools = Vec::new();
    for prior in listed.iter().chain(loaded.iter()).filter(|tool| tool.name.starts_with("mcp__")) {
        if tools.iter().any(|(tool, _): &(ToolDef, bool)| tool.name == prior.name) {
            continue;
        }
        if let Some(current) = eligible.iter().find(|item| item.definition.name == prior.name) {
            let mut def = current.definition.clone();
            def.defer_loading = prior.defer_loading;
            if current.always_load && def.description.chars().count() > 4096 {
                def.description = format!("{}\u{2026} [truncated]", def.description.chars().take(4096).collect::<String>());
            }
            if fallback { def.defer_loading = false; }
            tools.push((def, current.always_load || fallback));
        }
    }
    for item in eligible {
        if tools.iter().any(|(tool, _)| tool.name == item.definition.name) {
            continue;
        }
        let mut def = item.definition.clone();
        if item.always_load && def.description.chars().count() > 4096 {
            def.description = format!("{}\u{2026} [truncated]", def.description.chars().take(4096).collect::<String>());
        }
        if fallback { def.defer_loading = false; }
        tools.push((def, item.always_load || fallback));
    }
    tools
}

enum Kind {
    System(u64),
    Tools,
    Agent(usize),
    Memory(usize),
    Instructions(u64),
    LoadedMcp(usize),
    EmptyLoadedMcp,
    SlashCommands,
    Messages,
    DeferredMcp(usize),
    DeferredSystem(usize),
}

struct Request {
    kind: Kind,
    body: Value,
}

pub(super) struct Plan {
    authority: crate::api::ContextAuthority,
    scope: crate::api::RequestScope,
    usage: ContextUsage,
    requests: Vec<Request>,
    last_context_tokens: Option<u64>,
    unreported_messages: u64,
    tools_include_skills: bool,
    divisor: u64,
}

fn rough_count(body: &Value, divisor: u64) -> u64 {
    let units = |text: &str| text.encode_utf16().count() as u64;
    let tokens = |text: &str, per: u64| (2 * units(text) + per) / (2 * per);
    fn content(value: &Value, divisor: u64, tokens: &dyn Fn(&str, u64) -> u64) -> u64 {
        match value {
            Value::String(text) => tokens(text, divisor),
            Value::Array(blocks) => blocks.iter().map(|item| block(item, divisor, tokens)).sum(),
            _ => 0,
        }
    }
    fn block(block: &Value, divisor: u64, tokens: &dyn Fn(&str, u64) -> u64) -> u64 {
        let field = |name: &str| block.get(name).and_then(Value::as_str).unwrap_or_default();
        match block.get("type").and_then(Value::as_str) {
            _ if block.is_string() => tokens(block.as_str().unwrap_or_default(), divisor),
            Some("text") => tokens(field("text"), divisor),
            Some("image" | "document") => 2000,
            Some("tool_result") => block.get("content").map_or(0, |inner| content(inner, divisor, tokens)),
            Some("tool_use") => {
                let input = block.get("input").cloned().unwrap_or_else(|| json!({}));
                tokens(&format!("{}{}", field("name"), input), divisor)
            }
            Some("thinking") => tokens(field("thinking"), divisor),
            Some("redacted_thinking") => tokens(field("data"), divisor),
            _ => tokens(&block.to_string(), divisor),
        }
    }
    let messages: u64 = body
        .get("messages")
        .and_then(Value::as_array)
        .map(|messages| messages.iter().map(|message| message.get("content").map_or(0, |value| content(value, divisor, &tokens))).sum())
        .unwrap_or(0);
    let tools = body
        .get("tools")
        .and_then(Value::as_array)
        .filter(|tools| !tools.is_empty())
        .map_or(0, |tools| tokens(&Value::Array(tools.clone()).to_string(), 2) + 500);
    messages + tools
}

fn text_body(model: &str, text: &str) -> Value {
    json!({"model": model, "messages": [{"role": "user", "content": text}], "tools": []})
}

fn tools_body(model: &str, tools: &[ToolDef]) -> Value {
    let tools: Vec<ToolDef> = tools.iter().cloned().map(|mut tool| {
        tool.defer_loading = false;
        tool
    }).collect();
    json!({"model": model, "messages": [{"role": "user", "content": "foo"}], "tools": tools})
}

fn count_message(message: &crate::api::Message) -> Value {
    let mut value = json!(message);
    if message.role == "user" {
        if let Some(blocks) = value.get_mut("content").and_then(Value::as_array_mut) {
            let last = blocks.len().saturating_sub(1);
            let mut index = 0;
            blocks.retain(|block| {
                let memory = index < last && block.get("text").and_then(Value::as_str)
                    .is_some_and(|text| text.starts_with("<system-reminder>\nCodebase and user instructions are shown below."));
                index += 1;
                !memory
            });
        }
    }
    value
}

fn count_messages(messages: &[crate::api::Message]) -> Vec<Value> {
    let mut counted: Vec<Value> = Vec::new();
    let mut system_prefix = 0;
    let mut system_only = false;
    for message in messages {
        match message.role.as_str() {
            "system" => {
                let blocks: Vec<Value> = message.content.iter().map(|block| match block {
                    crate::api::ContentBlock::Text { text, .. } if !text.starts_with("<system-reminder>") =>
                        json!({"type": "text", "text": format!("<system-reminder>\n{text}\n</system-reminder>")}),
                    _ => json!(block),
                }).collect();
                if blocks.is_empty() {
                    continue;
                }
                if counted.last().and_then(|last| last.get("role")).and_then(Value::as_str) == Some("user") {
                    let content = counted.last_mut().and_then(|last| last.get_mut("content"))
                        .and_then(Value::as_array_mut).expect("counted user content is an array");
                    let count = blocks.len();
                    content.splice(system_prefix..system_prefix, blocks);
                    system_prefix += count;
                } else {
                    system_prefix = blocks.len();
                    counted.push(json!({"role": "user", "content": blocks}));
                    system_only = true;
                }
            }
            "user" if system_only => {
                let mut value = count_message(message);
                if let Some(blocks) = value.get_mut("content").and_then(Value::as_array_mut) {
                    counted.last_mut().and_then(|last| last.get_mut("content"))
                        .and_then(Value::as_array_mut).expect("counted user content is an array")
                        .append(blocks);
                }
                system_only = false;
            }
            "user" | "assistant" => {
                counted.push(count_message(message));
                system_prefix = 0;
                system_only = false;
            }
            _ => {}
        }
    }
    counted
}

impl Plan {
    pub(super) fn new(app: &App, usage: ContextUsage, inputs: &Inputs) -> anyhow::Result<Self> {
        let scope = app.rt.api.request_scope()?;
        let model = app.model.strip_suffix("[1m]").unwrap_or(&app.model);
        let divisor = if crate::config::catalog_or_assumed_window(&app.model) >= 1_000_000 { 3 } else { 4 };
        let mut requests = Vec::new();
        let blocks = app.system_blocks();
        let body = if blocks.len() > 2 { 2 } else { blocks.len().saturating_sub(1) };
        for segment in blocks.iter().skip(body).flat_map(|block| crate::prompt::system_segments(&block.text)) {
            requests.push(Request {
                kind: Kind::System(super::ctx_round(segment.chars().count(), divisor)),
                body: text_body(model, &segment),
            });
        }
        let listed = &inputs.system_tools;
        let tools_include_skills = listed.iter().any(|tool| tool.name == "Skill");
        requests.push(Request { kind: Kind::Tools, body: tools_body(model, listed) });
        if let Some(skill) = listed.iter().find(|tool| tool.name == "Skill") {
            requests.push(Request { kind: Kind::SlashCommands, body: tools_body(model, std::slice::from_ref(skill)) });
        }
        let agents = crate::agents::discover(&app.cwd);
        for (index, (name, _, _)) in usage.agents.iter().enumerate() {
            if let Some(agent) = agents.iter().find(|agent| &agent.agent_type == name) {
                let text = format!("{} {}", agent.agent_type, agent.when_to_use);
                requests.push(Request { kind: Kind::Agent(index), body: text_body(model, &text) });
            }
        }
        for (index, file) in app.claude_md.iter().enumerate() {
            requests.push(Request { kind: Kind::Memory(index), body: text_body(model, &file.text) });
        }
        for (name, text) in &inputs.authority.snapshot.instructions {
            requests.push(Request {
                kind: Kind::Instructions(super::ctx_round(text.chars().count(), divisor)),
                body: text_body(model, &format!("## {name}\n{text}")),
            });
        }
        for (index, (name, _)) in usage.mcp_loaded.iter().enumerate() {
            if let Some((tool, _)) = inputs.tools.iter().find(|(tool, _)| &tool.name == name) {
                requests.push(Request { kind: Kind::LoadedMcp(index), body: tools_body(model, std::slice::from_ref(tool)) });
            }
        }
        if usage.mcp_loaded.is_empty() && usage.mcp_deferred.is_empty() {
            requests.push(Request { kind: Kind::EmptyLoadedMcp, body: tools_body(model, &[]) });
        }
        for (index, (name, _)) in usage.mcp_deferred.iter().enumerate() {
            if let Some((tool, _)) = inputs.tools.iter().find(|(tool, _)| &tool.name == name) {
                requests.push(Request { kind: Kind::DeferredMcp(index), body: tools_body(model, std::slice::from_ref(tool)) });
            }
        }
        for (index, (name, _)) in usage.system_deferred.iter().enumerate() {
            if let Some(tool) = inputs.system_deferred.iter().find(|tool| &tool.name == name) {
                requests.push(Request { kind: Kind::DeferredSystem(index), body: tools_body(model, std::slice::from_ref(tool)) });
            }
        }
        let mut messages: Vec<Value> = if app.last_context_tokens.is_none() {
            count_messages(&app.messages)
        } else {
            Vec::new()
        };
        let unreported_messages = if app.last_context_tokens.is_some() {
            let start = app.last_context_message_count.min(app.messages.len());
            unreported_tokens(&app.messages[start..], &app.context_pending, divisor)
        } else {
            0
        };
        if app.last_context_tokens.is_none() && !app.context_pending.is_empty() {
            messages.push(json!({"role": "user", "content": app.context_pending}));
        }
        if messages.is_empty() && app.last_context_tokens.is_none() {
            requests.push(Request { kind: Kind::Messages, body: text_body(model, "foo") });
        } else if !messages.is_empty() {
            requests.push(Request { kind: Kind::Messages, body: json!({"model": model, "messages": messages, "tools": []}) });
        }
        Ok(Self { authority: inputs.authority.clone(), scope, usage, requests, last_context_tokens: app.last_context_tokens, unreported_messages, tools_include_skills, divisor })
    }

    pub(super) fn summary(mut self) -> ContextUsage {
        let requests = std::mem::take(&mut self.requests);
        let divisor = self.divisor;
        let counted = requests.into_iter().map(|request| {
            let count = rough_count(&request.body, divisor);
            (request.kind, Ok(count))
        }).collect();
        self.finish(counted)
    }

    pub(super) async fn run(mut self, api: ApiClient, cache: Cache) -> Option<ContextUsage> {
        let requests = std::mem::take(&mut self.requests);
        // Identical bodies are one request: in a session with no messages
        // the message placeholder is the empty MCP set's own body.
        let firsts: Vec<usize> = requests.iter().enumerate()
            .map(|(index, request)| requests[..index].iter().position(|other| other.body == request.body).unwrap_or(index))
            .collect();
        let unique = requests.iter().enumerate().filter(|(index, _)| firsts[*index] == *index).map(|(index, request)| {
            let api = api.clone();
            let cache = cache.clone();
            let authority = self.authority.clone();
            let scope = self.scope.clone();
            let body = request.body.clone();
            async move {
                let key = authority.cache_key(&body);
                let cached = {
                    let cache = cache.lock().await;
                    authority.with_current(|| cache.get(&key).copied()).flatten()
                };
                let result = if let Some(count) = cached {
                    Ok(count)
                } else {
                    let result = api.count_tokens_checked(&body, &authority, Some(&scope)).await;
                    if let Ok(count) = &result {
                        let mut cache = cache.lock().await;
                        authority.with_current(|| cache.insert(key, *count));
                    }
                    result
                };
                (index, result)
            }
        });
        let fetched: Vec<(usize, anyhow::Result<u64>)> = join_all(unique).await;
        let counted = requests.into_iter().enumerate().map(|(index, request)| {
            let result = match fetched.iter().find(|(fetched_index, _)| *fetched_index == firsts[index]) {
                Some((_, Ok(count))) => Ok(*count),
                Some((_, Err(error))) => Err(anyhow::anyhow!("{error}")),
                None => Err(anyhow::anyhow!("token count was not requested")),
            };
            (request.kind, result)
        }).collect();
        let authority = self.authority.clone();
        authority.with_current(|| self.finish(counted))
    }

    fn finish(mut self, counted: Vec<(Kind, anyhow::Result<u64>)>) -> ContextUsage {
        let mut tools = None;
        let mut loaded = Vec::new();
        let mut empty_mcp = 0;
        let mut system = 0;
        let mut instructions = 0;
        let mut message_count = None;
        let mut messages_failed = false;
        for (kind, result) in counted {
            let count = match result {
                Ok(count) => Some(count),
                Err(error) => {
                    crate::skills::debug_log_line(&format!("Context token counting failed: {error}"));
                    if self.usage.count_error.is_none() {
                        self.usage.count_error = Some(error.to_string());
                    }
                    None
                }
            };
            match kind {
                Kind::System(fallback) => system += count.unwrap_or(fallback),
                Kind::Tools => tools = count,
                Kind::Agent(index) => if let Some(count) = count { self.usage.agents[index].2 = count; },
                Kind::Memory(index) => if let Some(count) = count { self.usage.memory[index].1 = count; },
                Kind::Instructions(fallback) => instructions += count.unwrap_or(fallback),
                Kind::LoadedMcp(index) => loaded.push((index, count)),
                Kind::EmptyLoadedMcp => if crate::tools::inline_deferred() {
                    empty_mcp = count.unwrap_or(0).saturating_sub(500);
                },
                Kind::SlashCommands => {}
                Kind::Messages => {
                    messages_failed = count.is_none();
                    message_count = count;
                }
                Kind::DeferredMcp(index) => if let Some(count) = count { self.usage.mcp_deferred[index].1 = count.saturating_sub(500); },
                Kind::DeferredSystem(index) => if let Some(count) = count { self.usage.system_deferred[index].1 = count.saturating_sub(500); },
            }
        }
        let skill_tokens: u64 = self.usage.skills.iter().map(|row| row.2).sum();
        let system_tools = tools.map(|count| {
            if self.tools_include_skills { count.saturating_sub(skill_tokens) } else { count }
        }).unwrap_or_else(|| category(&self.usage, "System tools"));
        // The analyzer subtracts the 500-token tool-block allowance from each MCP schema.
        for (index, count) in loaded {
            if let Some(count) = count {
                self.usage.mcp_loaded[index].1 = count.saturating_sub(500);
            }
        }
        let agent_tokens: u64 = self.usage.agents.iter().map(|row| row.2).sum();
        let memory_tokens: u64 = self.usage.memory.iter().map(|row| row.1).sum();
        let mcp_tokens: u64 = self.usage.mcp_loaded.iter().map(|row| row.1).sum::<u64>() + empty_mcp;
        let subtotal = system + system_tools + mcp_tokens + instructions + agent_tokens + memory_tokens + skill_tokens;
        let messages = if !messages_failed {
            self.last_context_tokens.map(|total| total.saturating_sub(subtotal)
                .saturating_add(message_count.unwrap_or(0))
                .saturating_add(self.unreported_messages))
                .or(message_count)
                .unwrap_or_else(|| category(&self.usage, "Messages"))
        } else {
            category(&self.usage, "Messages")
        };
        self.usage.categories = [
            ("System prompt", system),
            ("System tools", system_tools),
            ("MCP tools", mcp_tokens),
            ("MCP server instructions", instructions),
            ("Custom agents", agent_tokens),
            ("Memory files", memory_tokens),
            ("Skills", skill_tokens),
            ("Messages", messages),
        ].into_iter().filter(|(_, count)| *count > 0).map(|(name, count)| (name.to_string(), count)).collect();
        self.usage.used = self.usage.categories.iter().map(|(_, count)| count).sum();
        self.usage.free = self.usage.window.saturating_sub(self.usage.used + self.usage.buffer);
        self.usage
    }
}

fn category(usage: &ContextUsage, name: &str) -> u64 {
    usage.categories.iter().find(|(label, _)| label == name).map(|(_, count)| *count).unwrap_or(0)
}

fn unreported_tokens(messages: &[crate::api::Message], pending: &[crate::api::ContentBlock], divisor: u64) -> u64 {
    let block_chars = |block: &crate::api::ContentBlock| match block {
        crate::api::ContentBlock::Text { text, .. } => text.chars().count(),
        crate::api::ContentBlock::Thinking { thinking, .. } => thinking.chars().count(),
        crate::api::ContentBlock::Image { .. } | crate::api::ContentBlock::Document { .. } =>
            2000usize.saturating_mul(usize::try_from(divisor).unwrap_or(usize::MAX)),
        crate::api::ContentBlock::ToolUse { name, input, .. } => name.chars().count() + input.to_string().chars().count(),
        crate::api::ContentBlock::ToolResult { content, .. } => content.as_str()
            .map(|text| text.chars().count()).unwrap_or_else(|| content.to_string().chars().count()),
        crate::api::ContentBlock::ToolAddition { tool, .. } => tool.to_string().chars().count(),
        crate::api::ContentBlock::RedactedThinking { .. } | crate::api::ContentBlock::ServerToolUse { .. } | crate::api::ContentBlock::AdvisorToolResult { .. } => serde_json::to_string(block).map_or(0, |s| s.chars().count()),
    };
    let mut chars: usize = pending.iter().map(&block_chars).sum();
    for message in messages {
        for block in &message.content {
            chars += block_chars(block);
            if message.role == "system" {
                if let crate::api::ContentBlock::Text { text, .. } = block {
                    if !text.starts_with("<system-reminder>") {
                        chars += "<system-reminder>\n".len() + "\n</system-reminder>".len();
                    }
                }
            }
        }
    }
    super::ctx_round(chars, divisor)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mcp_tool(name: &str, inline: bool, description: &str) -> crate::mcp::ContextMcpTool {
        crate::mcp::ContextMcpTool {
            server: "server".into(),
            generation: 1,
            definition: ToolDef {
                name: name.into(),
                description: description.into(),
                input_schema: json!({"type": "object"}),
                defer_loading: !inline,
            },
            always_load: inline,
        }
    }

    #[test]
    fn deferred_catalog_follows_session_registry_across_model_changes() {
        let legacy_registry = vec![mcp_tool("Read", true, "read").definition];
        let modern_registry = vec![mcp_tool("ToolSearch", true, "search").definition];
        assert!(!has_deferred_system_catalog(&legacy_registry, false));
        assert!(has_deferred_system_catalog(&modern_registry, false));
        assert!(!has_deferred_system_catalog(&modern_registry, true));
        let mut policy = crate::permissions::PermissionPolicy::new(
            crate::permissions::Mode::Default, &[], &[], &[], ".".into(), vec![], true,
        );
        policy.deny.push(crate::permissions::Rule::parse("ToolSearch"));
        let mut denied_registry = modern_registry;
        retain_allowed_system_tools(&mut denied_registry, &policy);
        assert!(!has_deferred_system_catalog(&denied_registry, false));
    }

    #[test]
    fn denied_deferred_system_tool_is_not_counted() {
        let mut policy = crate::permissions::PermissionPolicy::new(
            crate::permissions::Mode::Default, &[], &[], &[], ".".into(), vec![], true,
        );
        let tool = ToolDef {
            name: "KillShell".into(),
            description: "example".into(),
            input_schema: json!({"type": "object"}),
            defer_loading: true,
        };
        let enabled = vec![tool.name.clone()];
        assert_eq!(deferred_system_tools(vec![tool.clone()].into_iter(), &enabled, &[], &policy, |_| true).len(), 1);
        policy.deny.push(crate::permissions::Rule::parse("KillShell"));
        assert!(deferred_system_tools(vec![tool].into_iter(), &enabled, &[], &policy, |_| true).is_empty());
    }

    #[test]
    fn listed_and_loaded_system_schemas_follow_policy() {
        let mut policy = crate::permissions::PermissionPolicy::new(
            crate::permissions::Mode::Default, &[], &[], &[], ".".into(), vec![], true,
        );
        let listed = mcp_tool("Read", true, "listed").definition;
        let loaded = mcp_tool("KillShell", false, "loaded").definition;
        let mut tools = system_tool_candidates(
            &[listed, loaded.clone()], &[loaded], false, |name| name == "KillShell",
        );
        assert_eq!(tools.len(), 2);
        assert!(tools.iter().any(|tool| tool.name == "KillShell"));
        retain_allowed_system_tools(&mut tools, &policy);
        assert_eq!(tools_body("model", &tools)["tools"].as_array().unwrap().len(), 2);
        policy.deny.push(crate::permissions::Rule::parse("Read"));
        policy.deny.push(crate::permissions::Rule::parse("KillShell"));
        retain_allowed_system_tools(&mut tools, &policy);
        assert!(tools.is_empty());
        assert!(tools_body("model", &tools)["tools"].as_array().unwrap().is_empty());
    }

    #[test]
    fn legacy_inline_system_tool_is_not_deferred_by_name() {
        let inline = mcp_tool("CronCreate", true, "legacy inline").definition;
        let deferred = mcp_tool("WebSearch", false, "deferred").definition;
        let tools = system_tool_candidates(&[inline, deferred], &[], false, |_| true);
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "CronCreate");
        assert_eq!(tools_body("model", &tools)["tools"][0]["name"], "CronCreate");
    }

    #[test]
    fn late_inline_and_deferred_tools_are_counted_from_one_snapshot() {
        let inline = mcp_tool("mcp__server__inline", true, &"x".repeat(4097));
        let deferred = mcp_tool("mcp__server__deferred", false, &"y".repeat(4097));
        let tools = context_tools(&[], &[], &[inline, deferred], false);
        assert_eq!(tools.len(), 2);
        assert!(tools[0].1);
        assert!(tools[0].0.description.ends_with("… [truncated]"));
        assert!(!tools[1].1);
        assert_eq!(tools[1].0.description.chars().count(), 4097);
        assert_eq!(tools_body("model", &[tools[0].0.clone()])["tools"][0]["name"], "mcp__server__inline");
    }

    #[test]
    fn stale_or_denied_prior_tools_are_not_resurrected_and_loaded_tools_deduplicate() {
        let current = mcp_tool("mcp__server__current", false, "new");
        let stale = mcp_tool("mcp__server__old", true, "old").definition;
        let loaded = current.definition.clone();
        let tools = context_tools(&[stale, loaded.clone()], &[loaded], &[current], false);
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].0.name, "mcp__server__current");
        assert_eq!(tools[0].0.description, "new");
        assert!(!tools[0].1);
    }

    #[test]
    fn refused_tool_search_loads_and_normalizes_deferred_mcp() {
        let deferred = mcp_tool("mcp__server__deferred", false, &"y".repeat(4097));
        let tools = context_tools(&[], &[], &[deferred], true);
        assert!(tools[0].1);
        assert!(!tools[0].0.defer_loading);
        assert_eq!(tools[0].0.description.chars().count(), 4097);
        let existing = mcp_tool("mcp__server__loaded", false, &"z".repeat(4097));
        let loaded = existing.definition.clone();
        let tools = context_tools(&[], &[loaded], &[existing], true);
        assert_eq!(tools[0].0.description.chars().count(), 4097);
        assert!(!tools[0].0.defer_loading);
    }

    #[test]
    fn count_requests_use_text_and_inline_schema() {
        let text = text_body("claude-haiku-5-5", "example");
        assert_eq!(text, json!({
            "model": "claude-haiku-5-5",
            "messages": [{"role": "user", "content": "example"}],
            "tools": []
        }));
        let tool = ToolDef {
            name: "sample".into(),
            description: "example".into(),
            input_schema: json!({"type": "object"}),
            defer_loading: true,
        };
        let body = tools_body("claude-haiku-5-5", &[tool]);
        assert_eq!(body["messages"][0]["content"], "foo");
        assert_eq!(body["tools"][0]["name"], "sample");
        assert!(body["tools"][0].get("defer_loading").is_none());
    }

    #[test]
    fn message_counts_exclude_memory_reminders_but_keep_user_text() {
        let memory = "<system-reminder>\nCodebase and user instructions are shown below. example";
        let message = crate::api::Message::user_blocks(vec![
            crate::api::ContentBlock::text(memory),
            crate::api::ContentBlock::text("ordinary prompt"),
        ]);
        let counted = count_message(&message);
        assert_eq!(counted["content"].as_array().unwrap().len(), 1);
        assert_eq!(counted["content"][0]["text"], "ordinary prompt");
        let literal = crate::api::Message::user(memory);
        assert_eq!(count_message(&literal)["content"][0]["text"], memory);
    }

    #[test]
    fn message_counts_include_system_history_as_user_reminders() {
        let messages = vec![
            crate::api::Message::user("question"),
            crate::api::Message::system("# Environment\nsaved environment and skills"),
            crate::api::Message::system("later system addition"),
            crate::api::Message::assistant_blocks(vec![crate::api::ContentBlock::text("answer")]),
        ];
        let counted = count_messages(&messages);
        assert_eq!(counted.len(), 2);
        assert_eq!(counted[0]["role"], "user");
        assert_eq!(counted[0]["content"][0]["text"], "<system-reminder>\n# Environment\nsaved environment and skills\n</system-reminder>");
        assert_eq!(counted[0]["content"][1]["text"], "<system-reminder>\nlater system addition\n</system-reminder>");
        assert_eq!(counted[0]["content"][2]["text"], "question");
        assert_eq!(counted[1]["role"], "assistant");
    }

    #[test]
    fn pending_context_uses_model_divisor_and_unicode_characters() {
        let blocks = vec![
            crate::api::ContentBlock::text("abc⛶"),
            crate::api::ContentBlock::text("de"),
        ];
        assert_eq!(unreported_tokens(&[], &blocks, 3), 2);
        assert_eq!(unreported_tokens(&[], &blocks, 4), 2);
    }

    #[test]
    fn unreported_resume_counts_system_reminder_and_synthetic_response() {
        let messages = vec![
            crate::api::Message::user("z".repeat(90)),
            crate::api::Message::system("<total_tokens>15000000 tokens left</total_tokens>"),
            crate::session::no_response_message(),
        ];
        assert_eq!(unreported_tokens(&messages, &[], 3), 66);
    }
}
