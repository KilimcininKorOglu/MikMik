use serde_json::{json, Value};

use crate::api::{ContentBlock, Message, ToolDef};

pub const EMPTY_REPL_NOTE: &str = "This REPL context is new: variables, functions and timers from earlier scripts in this conversation don't exist in it, even those a compaction summary lists as still defined. Define again what you need before you use it. Before you repeat an action from an earlier script, such as writing a file, running a command or sending a message, check whether it already happened.";

fn texts(content: &Value) -> Vec<&str> {
    match content {
        Value::String(text) => vec![text.as_str()],
        Value::Array(items) => items.iter().filter_map(|item| item.get("text").and_then(Value::as_str)).collect(),
        _ => Vec::new(),
    }
}

pub fn empty_repl_note(turn_start: bool, in_mode: bool, messages: &[Message], tools: &[ToolDef], model: &str, context_is_new: bool) -> Option<(Value, String)> {
    if !turn_start || !in_mode || !context_is_new || !tools.iter().any(|tool| matches!(tool.name.as_str(), "REPL" | "Eval")) {
        return None;
    }
    let mut scripts = std::collections::HashSet::new();
    let mut owed = false;
    for message in messages {
        for block in &message.content {
            match (message.role.as_str(), block) {
                ("system", ContentBlock::Text { text, .. }) if text.contains(EMPTY_REPL_NOTE) => owed = false,
                ("user", ContentBlock::Text { text, .. }) if crate::compact::summary_start(text).starts_with(crate::compact::LEAD) => owed = true,
                ("assistant", ContentBlock::ToolUse { id, name, .. }) if matches!(name.as_str(), "REPL" | "Eval") => {
                    scripts.insert(id.as_str());
                }
                // A result the script's run produced (not a refusal before it ran).
                ("user", ContentBlock::ToolResult { tool_use_id, content, is_error }) if scripts.contains(tool_use_id.as_str()) => {
                    owed |= *is_error != Some(true) || texts(content).iter().any(|text| text.contains("<repl-output"));
                }
                _ => {}
            }
        }
    }
    if !owed || !crate::model::split_context(model) || !crate::flags::on("tengu_drifting_pine") {
        return None;
    }
    Some((json!({"type": "critical_system_reminder", "content": EMPTY_REPL_NOTE, "onlyAsSystemMessage": true}), EMPTY_REPL_NOTE.to_string()))
}

const MCP_LEAD: &str = "MCP tools:";
const STILL_CONNECTING: &str = "These MCP servers are still connecting:";
const FIND_HINT: &str = " Find a tool with `searchTools`, then call it with the input its match shows.";
const BUILT_INS_LEAD: &str = "These built-in tools can be called from a script too:";
const BUILT_INS_GONE: &str = "The built-in tools that an earlier note named can't be called any more.";
const LISTED: usize = 40;
const BUILT_INS: [&str; 6] = ["ListMcpResourcesTool", "ReadMcpResourceTool", "ReadMcpResourceDirTool", "LSP", "RefreshMcpTools", "WaitForMcpServers"];

fn shown_name(name: &str) -> String {
    let folded = name.replace(['\'', '`', '"', '<', '>', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}'], " ").split_whitespace().collect::<Vec<_>>().join(" ");
    if folded.chars().count() > 64 { format!("{}\u{2026}", folded.chars().take(64).collect::<String>()) } else { folded }
}

fn auth_notice<'a>(messages: &[Message], servers: impl Iterator<Item = (String, &'a str)>) -> Option<(Value, String)> {
    let mut rows = Vec::new();
    let mut lines = Vec::new();
    for (name, tool) in servers {
        let line = format!("MCP server {} needs authentication before its tools answer; its {tool} tool is callable from a script.", shown_name(&name));
        if messages.iter().filter(|message| message.role == "system").flat_map(|message| &message.content)
            .any(|block| matches!(block, ContentBlock::Text { text, .. } if text.lines().any(|seen| seen == line))) {
            continue;
        }
        rows.push(json!({"name": name, "authTool": tool}));
        lines.push(line);
    }
    (!rows.is_empty()).then(|| (json!({"type":"repl_mcp_needs_auth", "servers":rows}), lines.join("\n")))
}

pub(crate) fn mcp_auth_note(messages: &[Message], tools: &[ToolDef]) -> Option<(Value, String)> {
    if !super::active() || !crate::transcript::interactive() || !tools.iter().any(|tool| tool.name == super::tool::NAME) {
        return None;
    }
    auth_notice(messages, tools.iter().filter_map(|tool| {
        if !tool.name.ends_with(crate::mcp_oauth::AUTHENTICATE) || !crate::mcp::is_auth_stub(&tool.name) {
            return None;
        }
        let (server, name) = crate::mcp::raw_names_of(&tool.name)?;
        (name == crate::mcp_oauth::AUTHENTICATE && crate::mcp::status_of(&server).as_deref() == Some("needs-auth"))
            .then_some((server, tool.name.as_str()))
    }))
}

#[test]
fn repl_mcp_needs_auth_is_once_per_visible_server() {
    let server = || std::iter::once(("docs".to_owned(), "mcp__docs__authenticate"));
    assert!(auth_notice(&[], std::iter::empty()).is_none());
    let (record, note) = auth_notice(&[], server()).unwrap();
    assert_eq!(record["servers"][0]["name"], "docs");
    assert_eq!(note, "MCP server docs needs authentication before its tools answer; its mcp__docs__authenticate tool is callable from a script.");
    assert!(auth_notice(&[Message::system(note)], server()).is_none());
}

pub fn last_mcp_servers_note(messages: &[Message]) -> String {
    let leads = [MCP_LEAD, STILL_CONNECTING, BUILT_INS_LEAD, BUILT_INS_GONE];
    messages.iter().filter(|message| message.role == "system").flat_map(|message| message.content.iter()).filter_map(|block| match block {
        ContentBlock::Text { text, .. } => text.split("\n\n").filter(|section| leads.iter().any(|lead| section.starts_with(lead))).last(),
        _ => None,
    }).last().unwrap_or_default().to_string()
}

pub fn mcp_servers_note(in_mode: bool, previous: &str, connected: &[(String, Option<String>)], pending: &[String], tools: &[ToolDef]) -> Option<(Value, String)> {
    if !in_mode || !tools.iter().any(|tool| matches!(tool.name.as_str(), "REPL" | "Eval")) {
        return None;
    }
    let first_line = if previous.starts_with(MCP_LEAD) { previous.split('\n').next().unwrap_or_default() } else { "" };
    let quote = |name: &String| format!("\"{}\"", shown_name(name));
    let suffixed = crate::flags::on("tengu_inherited_gosling");
    let pending: Vec<String> = pending.iter().map(quote).collect();
    let mut named: Vec<(String, String)> = Vec::new();
    let mut set = |name: String, suffix: Option<String>| match named.iter_mut().find(|(known, _)| *known == name) {
        Some(entry) => { if let Some(suffix) = suffix { entry.1 = suffix; } }
        None => named.push((name, suffix.unwrap_or_default())),
    };
    let carried: Vec<&String> = pending.iter().filter(|name| first_line.contains(name.as_str())).collect();
    for name in &carried {
        let rest = &first_line[first_line.find(name.as_str()).unwrap_or_default() + name.len()..];
        set((*name).clone(), Some(if suffixed { kept_suffix(rest).to_string() } else { String::new() }));
    }
    for (name, info) in connected {
        let shown = info.as_deref().filter(|_| suffixed).map(shown_name).filter(|shown| !shown.is_empty());
        set(quote(name), shown.map(|shown| format!(" ('{shown}')")));
    }
    let mut servers: Vec<String> = named.iter().map(|(name, suffix)| format!("{name}{suffix}")).collect();
    servers.sort();
    let mut waiting: Vec<String> = pending.iter().filter(|name| !named.iter().any(|(known, _)| known == *name)).cloned().collect();
    waiting.sort();
    waiting.dedup();
    let built_ins: Vec<&str> = tools.iter().map(|tool| tool.name.as_str()).filter(|name| BUILT_INS.contains(name)).collect();
    let mut lines: Vec<String> = Vec::new();
    if !servers.is_empty() {
        let more = servers.len().saturating_sub(LISTED);
        lines.push(format!("{MCP_LEAD} connected servers are {}{}.{FIND_HINT}", servers[..servers.len().min(LISTED)].join(", "), if more > 0 { format!(" and {more} more") } else { String::new() }));
    } else if !first_line.is_empty() || waiting.is_empty() && previous.starts_with(STILL_CONNECTING) {
        lines.push(format!("{MCP_LEAD} no server is connected now."));
    }
    if !waiting.is_empty() {
        lines.push(format!("{STILL_CONNECTING} {}. Their tools can't be found or called yet. If the request may need one, wait a few seconds in a script, then search in the next script.", waiting[..waiting.len().min(LISTED)].join(", ")));
    }
    if !built_ins.is_empty() {
        lines.push(format!("{BUILT_INS_LEAD} {}. Call one as `tools.<name>(input)`; `describeTool(name)` returns its input schema.", built_ins.join(", ")));
    }
    if lines.is_empty() && !previous.is_empty() {
        lines.push(BUILT_INS_GONE.to_string());
    }
    let note = lines.join("\n");
    if note == previous || !carried.is_empty() && lines.first().map(String::as_str) == Some(first_line) {
        return None;
    }
    Some((json!({"type": "repl_mcp_servers", "content": note}), note))
}

fn kept_suffix(rest: &str) -> &str {
    rest.strip_prefix(" ('")
        .and_then(|inner| inner.find('\''))
        .filter(|end| rest[3 + end..].starts_with("')"))
        .map_or("", |end| &rest[..3 + end + 2])
}

pub fn mcp_servers_note_now(in_mode: bool, messages: &[Message], tools: &[ToolDef]) -> Option<(Value, String)> {
    if !in_mode {
        return None;
    }
    let configured = crate::mcp::resources::server_names();
    let connected: Vec<(String, Option<String>)> = configured.iter().filter(|name| {
        let prefix = format!("mcp__{}__", crate::mcp::sanitize(name));
        tools.iter().any(|tool| tool.name.starts_with(&prefix))
    }).map(|name| {
        let info = crate::mcp::note_server_info_name(name).map(|info| crate::agent_summary::one_line(&info)).filter(|info| !info.is_empty());
        (name.clone(), info)
    }).collect();
    let pending: Vec<String> = configured.into_iter()
        .filter(|name| crate::mcp::status_of(name).unwrap_or_else(|| "pending".to_string()) == "pending")
        .collect();
    mcp_servers_note(in_mode, &last_mcp_servers_note(messages), &connected, &pending, tools)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repl() -> Vec<ToolDef> {
        vec![ToolDef { name: "REPL".into(), description: String::new(), input_schema: json!({"type":"object"}), defer_loading: false }]
    }

    fn call(id: &str) -> Message {
        let mut message = Message::user("");
        message.role = "assistant".into();
        message.content = vec![ContentBlock::ToolUse { id: id.into(), name: "REPL".into(), input: json!({"code":"1"}) }];
        message
    }

    fn result(id: &str, text: &str, is_error: bool) -> Message {
        Message::user_blocks(vec![ContentBlock::tool_result(id, text, is_error)])
    }

    #[test]
    fn resumed_script_history_is_told_once_at_turn_start() {
        let model = "claude-opus-5-5";
        let ran = vec![Message::user("go"), call("a"), result("a", "<repl-output>\n<result>1</result>\n</repl-output>", false), Message::user("again")];
        let (attachment, text) = empty_repl_note(true, true, &ran, &repl(), model, true).unwrap();
        assert_eq!(text, EMPTY_REPL_NOTE);
        assert_eq!(attachment, json!({"type":"critical_system_reminder","content":EMPTY_REPL_NOTE,"onlyAsSystemMessage":true}));
        assert!(empty_repl_note(false, true, &ran, &repl(), model, true).is_none());
        assert!(empty_repl_note(true, true, &ran, &repl(), model, false).is_none());
        assert!(empty_repl_note(true, false, &ran, &repl(), model, true).is_none());
        assert!(empty_repl_note(true, true, &ran, &repl(), "claude-3-5-sonnet", true).is_none());
        let mut told = ran.clone();
        told.insert(3, Message::system(EMPTY_REPL_NOTE));
        assert!(empty_repl_note(true, true, &told, &repl(), model, true).is_none());
        let refused = vec![call("b"), result("b", "Permission denied", true)];
        assert!(empty_repl_note(true, true, &refused, &repl(), model, true).is_none());
        let compacted = vec![Message::user(format!("{}\nsummary", crate::compact::LEAD))];
        assert!(empty_repl_note(true, true, &compacted, &repl(), model, true).is_some());
    }

    #[test]
    fn mcp_servers_note_follows_the_server_list() {
        let mut tools = repl();
        tools.push(ToolDef { name: "WaitForMcpServers".into(), description: String::new(), input_schema: json!({}), defer_loading: false });
        let names = |list: &[&str]| list.iter().map(|name| name.to_string()).collect::<Vec<_>>();
        let servers = |list: &[&str]| list.iter().map(|name| (name.to_string(), None)).collect::<Vec<_>>();
        let (_, first) = mcp_servers_note(true, "", &servers(&["slack"]), &names(&["jira"]), &tools).unwrap();
        assert_eq!(first, "MCP tools: connected servers are \"slack\". Find a tool with `searchTools`, then call it with the input its match shows.\nThese MCP servers are still connecting: \"jira\". Their tools can't be found or called yet. If the request may need one, wait a few seconds in a script, then search in the next script.\nThese built-in tools can be called from a script too: WaitForMcpServers. Call one as `tools.<name>(input)`; `describeTool(name)` returns its input schema.");
        assert!(mcp_servers_note(true, &first, &servers(&["slack"]), &names(&["jira"]), &tools).is_none());
        let (_, joined) = mcp_servers_note(true, &first, &servers(&["slack", "jira"]), &[], &tools).unwrap();
        assert!(joined.starts_with("MCP tools: connected servers are \"jira\", \"slack\"."));
        let (_, gone) = mcp_servers_note(true, &joined, &[], &[], &repl()).unwrap();
        assert_eq!(gone, "MCP tools: no server is connected now.");
        assert!(mcp_servers_note(false, "", &servers(&["slack"]), &[], &tools).is_none());
        let history = vec![Message::system(format!("Other reminder\n\n{first}"))];
        assert_eq!(last_mcp_servers_note(&history), first);
    }

    #[test]
    fn servers_with_a_claude_ai_name_say_their_own_name() {
        let connected = vec![("gdrive".to_string(), Some("Google 'Drive'".to_string())), ("slack".to_string(), None)];
        let (attachment, note) = mcp_servers_note(true, "", &connected, &[], &repl()).unwrap();
        assert_eq!(note, "MCP tools: connected servers are \"gdrive\" ('Google Drive'), \"slack\". Find a tool with `searchTools`, then call it with the input its match shows.");
        assert_eq!(attachment["content"], json!(note));
        let reconnecting = vec![("slack".to_string(), None)];
        assert!(mcp_servers_note(true, &note, &reconnecting, &["gdrive".to_string()], &repl()).is_none());
        assert_eq!(kept_suffix(" ('Google Drive'), \"slack\"."), " ('Google Drive')");
        assert_eq!(kept_suffix(", \"slack\"."), "");
    }
}
