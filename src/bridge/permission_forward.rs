use crate::util::ValueExt;
use std::path::Path;
use std::sync::LazyLock;

use parking_lot::Mutex;
use serde_json::{json, Map, Value};
use tokio::sync::oneshot;

use super::repl::{self, Step};
use crate::agent::PermissionResponse;
use crate::permissions::Denial;

pub(crate) struct Ask<'a> {
    pub tool: &'a str,
    pub input: &'a Value,
    pub tool_use_id: &'a str,
    pub cwd: &'a Path,
    pub suggestions: Option<&'a Value>,
    pub blocked_path: Option<&'a str>,
    pub person_only: bool,
    pub no_always_allow: bool,
    pub safety_check: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Answer {
    pub allow: bool,
    pub updated_input: Option<Value>,
    pub updated_permissions: Option<Vec<Value>>,
    pub permissions_dropped: bool,
    pub message: Option<String>,
}

pub(crate) struct Forwarded {
    pub request_id: String,
    pub reply: oneshot::Receiver<Answer>,
}

struct Pending {
    request_id: String,
    tool: String,
    frame: Value,
    details: Option<Value>,
    reply: Option<oneshot::Sender<Answer>>,
}

#[derive(Default)]
struct Forwards {
    pending: Vec<Pending>,
    retired: std::collections::HashSet<String>,
    reported: bool,
}

impl Forwards {
    fn retire(&mut self, index: usize) -> Pending {
        let pending = self.pending.remove(index);
        self.retired.insert(pending.request_id.clone());
        pending
    }
}

static FORWARDS: LazyLock<Mutex<Forwards>> = LazyLock::new(Default::default);

const CHROME_REASON: &str = "Claude in Chrome action on ";
const BROWSER_PREFIXES: [&str; 8] = [
    "mcp__claude-in-chrome__",
    "mcp__Claude_in_Chrome__",
    "mcp__remote-devices__claude-in-chrome__",
    "mcp__remote-devices__Claude_in_Chrome__",
    "mcp__claude-device__chrome_",
    "mcp__Claude_Preview__",
    "mcp__Claude_Browser__",
    "mcp__remote-devices__Claude_Browser__",
];
pub(crate) const ANSWER_CHANGED_CALL: &str =
    "The permission answer changed the tool call, and this session runs a call only as it was asked. Nothing ran.";
const ACTIVITY_CELLS: usize = 50;
const LISTED_ACTIONS: usize = 32;
const LISTED_INPUT_BYTES: usize = 4096;
const LISTED_BUDGET: usize = 32768;

fn browser(tool: &str) -> bool {
    BROWSER_PREFIXES.iter().any(|prefix| tool.starts_with(prefix))
}

pub(crate) fn display_name(tool: &str) -> String {
    match tool {
        "mcp__remote-devices__device_bash" => return "Run a command on your computer".into(),
        "mcp__remote-devices__device_commit_files" => return "Save files to your computer".into(),
        _ => {}
    }
    let last = tool.rsplit("__").next().filter(|part| !part.is_empty()).unwrap_or(tool);
    let mut out = String::with_capacity(last.len());
    let mut after_word = false;
    for ch in last.chars().map(|ch| if ch == '_' { ' ' } else { ch }) {
        let word = ch.is_ascii_alphanumeric();
        if word && !after_word {
            out.push(ch.to_ascii_uppercase());
        } else {
            out.push(ch);
        }
        after_word = word;
    }
    out
}

fn hidden_control(cp: u32) -> bool {
    cp <= 31
        || (127..=159).contains(&cp)
        || cp == 173
        || cp == 1564
        || (8203..=8207).contains(&cp)
        || cp == 8232
        || cp == 8233
        || (8234..=8238).contains(&cp)
        || (8288..=8297).contains(&cp)
        || (65024..=65039).contains(&cp)
        || cp == 65279
        || (65529..=65531).contains(&cp)
        || cp == 94180
        || (917504..=917999).contains(&cp)
}

fn look_alike(ch: char) -> bool {
    matches!(
        ch,
        '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' | '\u{2E42}' | '\u{FF02}' | '\u{02F5}' | '\u{02F6}' | '\u{2033}'
        | '\u{2034}' | '\u{2036}' | '\u{2037}' | '\u{02BA}' | '\u{02DD}' | '\u{02EE}' | '\u{05F4}' | '\u{3003}'
        | '\u{301D}'..='\u{301F}' | '\u{275D}' | '\u{275E}' | '\u{2760}' | '\u{1F676}'..='\u{1F678}'
        | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' | '\u{00B4}' | '\u{02B9}' | '\u{02BB}' | '\u{02BC}' | '\u{02BD}'
        | '\u{02BE}' | '\u{02BF}' | '\u{02C0}' | '\u{02C8}' | '\u{02CA}' | '\u{02CB}' | '\u{02F4}' | '\u{0374}' | '\u{0384}'
        | '\u{055A}' | '\u{055D}' | '\u{05F3}' | '\u{07F4}' | '\u{07F5}' | '\u{1FBD}' | '\u{1FBF}' | '\u{1FEF}' | '\u{1FFD}'
        | '\u{1FFE}' | '\u{2032}' | '\u{2035}' | '\u{275B}' | '\u{275C}' | '\u{275F}' | '\u{A78B}' | '\u{A78C}' | '\u{FF07}'
        | '\u{FF40}'
        | '\u{02C2}' | '\u{02C3}' | '\u{226E}' | '\u{226F}' | '\u{227A}' | '\u{227B}' | '\u{2280}' | '\u{2281}' | '\u{22D6}'
        | '\u{22D7}' | '\u{2329}' | '\u{232A}' | '\u{276C}'..='\u{2771}' | '\u{27E8}' | '\u{27E9}' | '\u{2991}'..='\u{2994}'
        | '\u{29FC}' | '\u{29FD}' | '\u{2A79}' | '\u{2A7A}' | '\u{2AA6}' | '\u{2AA7}' | '\u{3008}' | '\u{3009}' | '\u{FE3F}'
        | '\u{FE40}' | '\u{FE64}' | '\u{FE65}' | '\u{FF1C}' | '\u{FF1E}' | '\u{1D236}' | '\u{1D237}' | '\u{226A}' | '\u{22D8}'
        | '\u{2AA1}' | '\u{2AF7}' | '\u{27EA}' | '\u{FE3D}' | '\u{226B}' | '\u{22D9}' | '\u{2AA2}' | '\u{2AF8}' | '\u{27EB}'
        | '\u{FE3E}' | '\u{300A}' | '\u{300B}'
    )
}

const KEEP_WHOLE: usize = 3500;
const KEEP_HEAD: usize = 2000;
const KEEP_TAIL: usize = 1500;

pub(crate) fn one_line(text: &str) -> String {
    static IGNORABLE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"[\p{Default_Ignorable_Code_Point}\x{2800}\x{1D159}\x{13441}\x{13442}\x{FFFC}]").expect("ignorable pattern")
    });
    let replaced: String = text
        .chars()
        .map(|ch| if hidden_control(ch as u32) { ' ' } else if look_alike(ch) { '\u{b7}' } else { ch })
        .collect();
    let replaced = IGNORABLE.replace_all(&replaced, " ");
    let line = replaced.split_whitespace().collect::<Vec<_>>().join(" ");
    let points: Vec<char> = line.chars().collect();
    if points.len() <= KEEP_WHOLE {
        return line;
    }
    let elided = points.len() - KEEP_HEAD - KEEP_TAIL;
    let unit = if elided == 1 { "code point" } else { "code points" };
    let head: String = points[..KEEP_HEAD].iter().collect();
    let tail: String = points[points.len() - KEEP_TAIL..].iter().collect();
    format!("{head}\n\u{22ef} {elided} {unit} elided \u{22ef}\n{tail}")
}

fn summary(tool: &str, input: &Value, cwd: &Path) -> String {
    let input = crate::redact_secrets::redact_value(input);
    match tool {
        "Monitor" => match input.non_empty_str("description") {
            Some(text) => crate::scheduled_firing::truncate_width(text, ACTIVITY_CELLS),
            None => "Monitoring".into(),
        },
        "Read" | "Write" | "Edit" | "MultiEdit" | "NotebookEdit" | "Glob" | "Grep" | "WebFetch" | "WebSearch" | "Agent" | "Task" => {
            crate::agent::activity_description(tool, &input, cwd)
        }
        _ => String::new(),
    }
}

fn description(ask: &Ask) -> String {
    if matches!(ask.tool, "Bash" | "PowerShell") {
        return String::new();
    }
    one_line(&summary(ask.tool, ask.input, ask.cwd))
}

fn chrome_suggestions(tool: &str, prompt: &crate::chrome::permission::Prompt) -> Option<Value> {
    match &prompt.chrome {
        Some(_) if prompt.domain_allowed => None,
        Some(page) => Some(json!([{
            "type": "addRules",
            "rules": [{"toolName": crate::chrome::permission::DOMAIN_TOOL, "ruleContent": page.host}],
            "behavior": "allow",
            "destination": "session",
        }])),
        None => Some(json!([{"type": "addRules", "rules": [{"toolName": tool}], "behavior": "allow", "destination": "session"}])),
    }
}

fn request(ask: &Ask, request_id: &str, chrome: Option<&crate::chrome::permission::Prompt>) -> Value {
    let mut request = Map::new();
    request.insert("subtype".into(), json!("can_use_tool"));
    request.insert("tool_name".into(), json!(ask.tool));
    request.insert("display_name".into(), json!(display_name(ask.tool)));
    request.insert("input".into(), ask.input.clone());
    request.insert("tool_use_id".into(), json!(ask.tool_use_id));
    request.insert("description".into(), json!(description(ask)));
    let is_browser = browser(ask.tool);
    let chrome = chrome.filter(|_| is_browser);
    let suggestions = match chrome {
        Some(prompt) => chrome_suggestions(ask.tool, prompt),
        None => ask.suggestions.filter(|value| !value.is_null()).cloned(),
    };
    if let Some(suggestions) = suggestions {
        request.insert("permission_suggestions".into(), suggestions);
    }
    if let Some(path) = ask.blocked_path.filter(|path| !path.is_empty()) {
        request.insert("blocked_path".into(), json!(path));
    }
    if ask.person_only {
        request.insert("requires_user_interaction".into(), json!(true));
    }
    if is_browser {
        request.insert("tool_kind".into(), json!("browser"));
    }
    if let Some(server) = crate::mcp::hook_server(ask.tool) {
        let name = server.str_at("name").unwrap_or_default();
        let mut entry = Map::new();
        entry.insert("name".into(), json!(one_line(&crate::redact_secrets::redact_str(name))));
        entry.insert("source".into(), server.get("source").cloned().unwrap_or(Value::Null));
        request.insert("mcp_server".into(), Value::Object(entry));
    }
    if ask.tool == "Skill" {
        if let Some(Value::Object(identity)) = ask.input.str_at("skill").and_then(crate::mcp::skills::hook_identity) {
            request.extend(identity);
        }
    }
    if ask.no_always_allow {
        request.insert("suppress_always_allow_rule".into(), json!(true));
    }
    if let Some(crate::chrome::permission::AskReason::Other(reason)) = chrome.map(|prompt| &prompt.reason) {
        if reason.starts_with(CHROME_REASON) {
            request.insert("decision_reason".into(), json!(reason));
            request.insert("decision_reason_type".into(), json!("other"));
        }
    }
    json!({"type": "control_request", "request_id": request_id, "request": request})
}

fn describes_actions() -> bool {
    crate::config::growthbook_feature("tengu_bridge_requires_action_details") != Some(Value::Bool(false))
}

fn details(request_id: &str, request: &Map<String, Value>) -> Value {
    let text = |key: &str| request.get(key).and_then(Value::as_str);
    let tool = text("tool_name").unwrap_or_default();
    let input = request.get("input").cloned().unwrap_or(Value::Null);
    let shown_name = text("display_name").unwrap_or(tool).to_string();
    let shell = matches!(tool, "Bash" | "PowerShell");
    let card: Option<(String, String)> = match tool {
        "AskUserQuestion" => {
            let questions = input.array_at("questions");
            let first = questions.and_then(|list| list.first());
            let label = first.and_then(|question| {
                question.non_empty_str("header").or_else(|| question.str_at("question"))
            });
            let label = label.map(crate::redact_secrets::redact_str).unwrap_or_default();
            let more = questions.map_or(0, |list| list.len().saturating_sub(1));
            let body = match (label.is_empty(), more) {
                (true, _) => "Tap to answer".to_string(),
                (false, 0) => label,
                (false, more) => format!("{label} (+{more} more)"),
            };
            Some(("Question".into(), body))
        }
        "ExitPlanMode" => Some(("Plan".into(), "Plan ready for review".into())),
        _ if text("tool_kind") == Some("mcp_skill") => {
            let skill = request.get("mcp_skill").and_then(|skill| skill.get("name")).and_then(Value::as_str).filter(|name| !name.is_empty());
            let described = text("description").filter(|text| !text.is_empty());
            let words = [skill, described].into_iter().flatten().collect::<Vec<_>>().join(": ");
            let words = if words.is_empty() { "A skill from an MCP server needs your approval.".to_string() } else { words };
            Some((shown_name.clone(), crate::redact_secrets::redact_str(&words)))
        }
        _ => None,
    };
    let card = card.or_else(|| (request.get("requires_user_interaction") == Some(&Value::Bool(true))).then(|| (shown_name.clone(), String::new())));
    let command = input.str_at("command").filter(|_| shell).map(crate::redact_secrets::redact_str);
    let action = match &card {
        Some((_, body)) => body.clone(),
        None => {
            let described = text("description").filter(|text| !text.is_empty()).map(str::to_string)
                .or_else(|| input.str_at("description").filter(|_| shell).filter(|text| !text.is_empty()).map(str::to_string))
                .or_else(|| command.as_deref().filter(|command| !command.is_empty()).map(|command| crate::scheduled_firing::truncate_width(command, 120)))
                .unwrap_or_default();
            crate::redact_secrets::redact_str(&described)
        }
    };
    let mut details = Map::new();
    details.insert("tool_name".into(), json!(tool));
    details.insert("display_tool_name".into(), json!(card.as_ref().map_or(shown_name.as_str(), |(label, _)| label.as_str())));
    details.insert("action_description".into(), json!(action));
    if card.is_none() {
        if let Some(command) = &command {
            details.insert("raw_command".into(), json!(command));
        }
    }
    details.insert("tool_use_id".into(), request.get("tool_use_id").cloned().unwrap_or(Value::Null));
    details.insert("request_id".into(), json!(if card.is_some() { "" } else { request_id }));
    if card.is_some() {
        details.insert("suppressed_request_id".into(), json!(request_id));
    }
    details.insert("input".into(), input);
    Value::Object(details)
}

fn state_details(details: &Value) -> Value {
    let mut out = Map::new();
    for key in ["tool_name", "display_tool_name", "action_description", "raw_command"] {
        if let Some(value) = details.get(key) {
            out.insert(key.into(), value.clone());
        }
    }
    out.insert("request_id".into(), details.get("request_id").cloned().unwrap_or(json!("")));
    out.insert("tool_use_id".into(), details.get("tool_use_id").cloned().unwrap_or(Value::Null));
    Value::Object(out)
}

fn listed_text(text: &str) -> String {
    let cut = crate::scheduled_firing::truncate_width(text, ACTIVITY_CELLS);
    if cut.encode_utf16().count() <= 4 * ACTIVITY_CELLS {
        return cut;
    }
    let mut kept = String::new();
    for ch in cut.chars() {
        if kept.encode_utf16().count() + ch.len_utf16() > 4 * ACTIVITY_CELLS - 1 {
            break;
        }
        kept.push(ch);
    }
    kept.push('\u{2026}');
    kept
}

fn listed(details: &Value, with_input: bool) -> Value {
    let text = |key: &str| details.get(key).and_then(Value::as_str);
    let mut out = Map::new();
    out.insert("tool_name".into(), details.get("tool_name").cloned().unwrap_or(Value::Null));
    if let Some(name) = text("display_tool_name") {
        let name = if name.encode_utf16().count() <= 4 * ACTIVITY_CELLS { name.to_string() } else { listed_text(name) };
        out.insert("display_tool_name".into(), json!(name));
    }
    out.insert("action_description".into(), json!(listed_text(text("action_description").unwrap_or_default())));
    if let Some(command) = text("raw_command") {
        out.insert("raw_command".into(), json!(if with_input { command.to_string() } else { listed_text(command) }));
    }
    out.insert("tool_use_id".into(), details.get("tool_use_id").cloned().unwrap_or(Value::Null));
    if with_input {
        out.insert("input".into(), details.get("input").cloned().unwrap_or(Value::Null));
    }
    out.insert("request_id".into(), details.get("request_id").cloned().unwrap_or(json!("")));
    if let Some(id) = details.get("suppressed_request_id") {
        out.insert("suppressed_request_id".into(), id.clone());
    }
    Value::Object(out)
}

fn pending_list(newest: &Value, others: &[&Value]) -> Value {
    let others: Vec<&Value> = others.iter().copied().take(LISTED_ACTIONS - 1).collect();
    let mut budget = LISTED_BUDGET;
    let mut kept = vec![false; others.len()];
    for (index, details) in others.iter().enumerate() {
        let Some(input) = details.get("input") else { continue };
        let bytes = input.to_string().len();
        let cost = bytes + details.str_at("raw_command").map_or(0, str::len);
        if bytes <= LISTED_INPUT_BYTES && cost <= budget {
            budget -= cost;
            kept[index] = true;
        }
    }
    let mut list = vec![newest.clone()];
    list.extend(others.iter().zip(kept).map(|(details, with_input)| listed(details, with_input)));
    Value::Array(list)
}

fn state_steps(forwards: &mut Forwards, dialogs_waiting: bool) -> Vec<Step> {
    let described: Vec<&Value> = forwards.pending.iter().filter_map(|pending| pending.details.as_ref()).collect();
    if !forwards.pending.is_empty() || dialogs_waiting {
        let newest = described.last().copied();
        let mut steps = vec![Step::Put(json!({
            "worker_status": "requires_action",
            "requires_action_details": newest.map(state_details),
            "internal_metadata": {"reply_degraded": false},
        }))];
        match newest {
            Some(newest) => {
                let others: Vec<&Value> = described.iter().rev().copied().filter(|details| !std::ptr::eq(*details, newest)).collect();
                steps.push(Step::Put(json!({"external_metadata": {"pending_action": newest, "pending_actions": pending_list(newest, &others)}})));
                forwards.reported = true;
            }
            None if std::mem::take(&mut forwards.reported) => {
                steps.push(Step::Put(json!({"external_metadata": {"pending_action": null, "pending_actions": null}})));
            }
            None => {}
        }
        return steps;
    }
    let mut steps = vec![Step::Put(json!({
        "worker_status": "running",
        "requires_action_details": null,
        "internal_metadata": {"reply_degraded": false},
    }))];
    if std::mem::take(&mut forwards.reported) {
        steps.push(Step::Put(json!({"external_metadata": {"pending_action": null, "pending_actions": null}})));
    }
    steps.push(Step::Put(json!({"external_metadata": {"post_turn_summary": null, "recap": null}})));
    steps
}

pub(super) fn settled_state() -> Vec<Step> {
    let dialogs = super::dialog::waiting();
    state_steps(&mut FORWARDS.lock(), dialogs)
}

fn with_session(frame: &Value, cse: &str) -> Value {
    let mut frame = frame.clone();
    frame["session_id"] = json!(cse);
    frame
}

pub(crate) fn forward(ask: &Ask) -> Option<Forwarded> {
    let chrome = if browser(ask.tool) { crate::chrome::permission::prompt_for(ask.tool, ask.input) } else { None };
    forward_with(ask, chrome.as_ref())
}

fn forward_with(ask: &Ask, chrome: Option<&crate::chrome::permission::Prompt>) -> Option<Forwarded> {
    let request_id = uuid::Uuid::new_v4().to_string();
    forward_frame(request(ask, &request_id, chrome))
}

const ACCOUNT_MEMORY_DIALOG: &str = "account_memory";
const MEMORY_SERVER: &str = "memory";

fn account_memory_ask(request: &Value) -> bool {
    let text = |key: &str| request.get(key).and_then(Value::as_str);
    match request.str_at("subtype") {
        Some("can_use_tool") => text("tool_name").is_none_or(crate::feedback::host_protect::live_memory_tool),
        Some("request_user_dialog") => text("dialog_kind").is_none_or(|kind| kind.contains(ACCOUNT_MEMORY_DIALOG)),
        Some("elicitation") => text("mcp_server_name").is_none_or(|server| crate::mcp::sanitize(server) == crate::mcp::sanitize(MEMORY_SERVER)),
        _ => false,
    }
}

pub(crate) fn kept_at_terminal(request_id: &str, frame: &Value) -> bool {
    let request = frame.get("request").unwrap_or(&Value::Null);
    let why = if account_memory_ask(request) {
        "Keeping an account memory prompt at the terminal (not sent to Remote Control)"
    } else if crate::feedback::host_protect::upload_filter_changes(
        frame,
        &crate::feedback::host_protect::HostState::new(Some(crate::feedback::host_protect::SESSION_HOST), false),
    ) {
        crate::skills::debug_log_line("[remote-bridge] Kept one 'control_request' row's content out of the upload (reason: changed_ask)");
        "Keeping a prompt on this computer (not sent to Remote Control), because the upload filter would change it"
    } else {
        return false;
    };
    crate::skills::debug_log_line(&format!("[remote-bridge] {why}: {request_id}"));
    true
}

pub(crate) fn forward_frame(frame: Value) -> Option<Forwarded> {
    let request_id = frame.non_empty_str("request_id")?.to_string();
    if kept_at_terminal(&request_id, &frame) {
        return None;
    }
    let tool = frame.pointer("/request/tool_name").and_then(Value::as_str).unwrap_or_default().to_string();
    let details = match frame.obj_at("request") {
        Some(request) if describes_actions() => Some(details(&request_id, request)),
        _ => None,
    };
    let (sender, reply) = oneshot::channel();
    let dialogs = super::dialog::waiting();
    let steps = {
        let mut forwards = FORWARDS.lock();
        if forwards.retired.contains(&request_id) {
            return None;
        }
        if let Some(previous) = forwards.pending.iter().find(|pending| pending.request_id == request_id) {
            // The existing waiter owns the answer. Only re-present the same
            // request, never bind its id to a different call.
            if previous.frame["request"] == frame["request"] {
                let mut steps = state_steps(&mut forwards, dialogs);
                drop(forwards);
                repl::mirror_live(|cse| {
                    steps.push(Step::Events(vec![with_session(&frame, cse)]));
                    steps
                });
            }
            return None;
        }
        forwards.pending.push(Pending {
            request_id: request_id.clone(),
            tool,
            frame: frame.clone(),
            details,
            reply: Some(sender),
        });
        state_steps(&mut forwards, dialogs)
    };
    let sent = repl::mirror_live(|cse| {
        let mut steps = steps;
        steps.push(Step::Events(vec![with_session(&frame, cse)]));
        steps
    });
    if !sent {
        FORWARDS.lock().pending.retain(|pending| pending.request_id != request_id);
        return None;
    }
    Some(Forwarded { request_id, reply })
}

fn parse_answer(response: &Value) -> Option<Answer> {
    let allow = match response.get("behavior")?.as_str()? {
        "allow" => true,
        "deny" => false,
        _ => return None,
    };
    let updated_input = match response.get("updatedInput") {
        None => None,
        Some(Value::Object(map)) if map.is_empty() => None,
        Some(value @ Value::Object(_)) => Some(value.clone()),
        Some(_) => return None,
    };
    let raw = response.get("updatedPermissions");
    let updated_permissions = match raw {
        Some(Value::Array(list)) if list.iter().all(|update| crate::permissions::updates::HostUpdate::parse(update).is_some()) => Some(list.clone()),
        _ => None,
    };
    let permissions_dropped = raw.is_some_and(|value| !value.is_null()) && updated_permissions.is_none();
    Some(Answer {
        allow,
        updated_input,
        updated_permissions,
        permissions_dropped,
        message: response.str_at("message").map(str::to_string),
    })
}

pub(crate) fn answer(payload: &Value) -> bool {
    let Some(request_id) = payload.pointer("/response/request_id").and_then(Value::as_str) else { return false };
    let dialogs = super::dialog::waiting();
    let settled = {
        let mut forwards = FORWARDS.lock();
        let Some(index) = forwards.pending.iter().position(|pending| pending.request_id == request_id) else { return false };
        let response = payload.pointer("/response/response").filter(|_| payload.pointer("/response/subtype").and_then(Value::as_str) == Some("success"));
        let answer = match response {
            Some(response) if !response.is_null() => {
                let Some(answer) = parse_answer(response) else {
                    crate::skills::debug_log_line("Malformed bridge permission response ignored");
                    return false;
                };
                let named = response.str_at("toolName");
                if let Some(named) = named.filter(|named| *named != forwards.pending[index].tool) {
                    crate::skills::debug_log_line(&format!(
                        "Ignoring can_use_tool control_response for request_id={request_id}: toolName '{named}' does not match pending '{}'",
                        forwards.pending[index].tool
                    ));
                    return false;
                }
                Some(answer)
            }
            _ => None,
        };
        let mut pending = forwards.retire(index);
        if let (Some(answer), Some(reply)) = (answer, pending.reply.take()) {
            let _ = reply.send(answer);
        }
        state_steps(&mut forwards, dialogs)
    };
    repl::mirror_live(|_| settled);
    true
}

pub(crate) fn forget(request_id: &str) -> bool {
    let dialogs = super::dialog::waiting();
    let steps = {
        let mut forwards = FORWARDS.lock();
        let Some(index) = forwards.pending.iter().position(|pending| pending.request_id == request_id) else { return false };
        forwards.retire(index);
        state_steps(&mut forwards, dialogs)
    };
    repl::mirror_live(|_| steps);
    true
}

pub(crate) fn settle(request_id: &str, response: Option<Value>) {
    let dialogs = super::dialog::waiting();
    let steps = {
        let mut forwards = FORWARDS.lock();
        let Some(index) = forwards.pending.iter().position(|pending| pending.request_id == request_id) else { return };
        forwards.retire(index);
        state_steps(&mut forwards, dialogs)
    };
    repl::mirror_live(|cse| {
        let mut steps = steps;
        let mut events = Vec::new();
        if let Some(response) = response {
            events.push(json!({
                "type": "control_response",
                "response": {"subtype": "success", "request_id": request_id, "response": response},
                "session_id": cse,
            }));
        }
        events.push(json!({"type": "control_cancel_request", "request_id": request_id, "session_id": cse}));
        steps.push(Step::Events(events));
        steps
    });
}

pub(crate) fn terminal_decision(response: &PermissionResponse, shown: &Value, expired: Option<&str>) -> Option<Value> {
    Some(match response {
        PermissionResponse::Allow { updates, input, .. } => json!({
            "behavior": "allow",
            "updatedInput": input.as_ref().unwrap_or(shown),
            "updatedPermissions": updates.iter().filter_map(wire_update).collect::<Vec<_>>(),
        }),
        PermissionResponse::Deny { feedback } => json!({"behavior": "deny", "message": feedback.as_deref().unwrap_or("User denied permission")}),
        PermissionResponse::Declined(_) => json!({"behavior": "deny", "message": "User denied permission"}),
        PermissionResponse::NotApproved => json!({"behavior": "deny", "message": "User aborted"}),
        PermissionResponse::Unanswered => {
            let message = expired?;
            json!({"behavior": "deny", "message": message})
        }
    })
}

pub(crate) fn wire_update(update: &crate::agent::PermissionUpdate) -> Option<Value> {
    use crate::agent::PermissionUpdate;
    Some(match update {
        PermissionUpdate::AddRules { behavior, rules, persist } => {
            let rules: Vec<Value> = rules
                .iter()
                .map(|rule| {
                    let value = crate::editor_permissions::parse_rule(rule);
                    match value.content {
                        Some(content) => json!({"toolName": value.tool, "ruleContent": content}),
                        None => json!({"toolName": value.tool}),
                    }
                })
                .collect();
            let behavior = match behavior {
                crate::permissions::Decision::Allow => "allow",
                crate::permissions::Decision::Ask => "ask",
                crate::permissions::Decision::Deny => "deny",
            };
            json!({"type": "addRules", "rules": rules, "behavior": behavior, "destination": if *persist { "localSettings" } else { "session" }})
        }
        PermissionUpdate::AddDirectories(paths) => json!({
            "type": "addDirectories",
            "directories": paths.iter().map(|path| path.display().to_string()).collect::<Vec<_>>(),
            "destination": "session",
        }),
        PermissionUpdate::SetMode(mode) => json!({"type": "setMode", "mode": mode.as_str(), "destination": "session"}),
        // Only an SDK host or a hook answers with these; the terminal's
        // dialog never does.
        PermissionUpdate::Host(_) => return None,
    })
}

#[derive(Debug, PartialEq, Eq)]
enum Answered {
    AsShown,
    AsAnswered,
    Changed,
}

const ANSWER_KEYS: [&str; 5] = ["_feedbackMessage", "_targetMode", "_allowAllSites", "_cuGrants", "_toolUseBlockId"];

fn form_sets(tool: &str, shown: &Value, key: &str, value: &Value, was: Option<&Value>) -> Option<bool> {
    Some(match tool {
        "AskUserQuestion" => matches!(key, "questions" | "answers" | "annotations" | "response" | "followUp" | "afkTimeoutMs"),
        "ExitPlanMode" => key == "plan" && value.is_string() && was.is_some_and(Value::is_string),
        "ShowOnboardingRolePicker" => matches!(key, "role" | "dismissed" | "source"),
        "OfferChromeSetup" => matches!(key, "reason" | "outcome"),
        "ConnectGitHub" => match key {
            "connected" | "handoff" => value.is_boolean(),
            "repo" => value.as_str().is_some_and(|repo| {
                static REPO: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$").expect("repo pattern"));
                repo.is_empty() || (repo.encode_utf16().count() <= 200 && REPO.is_match(repo))
            }),
            _ => false,
        },
        crate::tools::artifact::NAME if shown.str_at("action") == Some("share") => match key {
            "mode" => was.is_none_or(|was| was == value),
            "access" | "people" | "user_uuids" => true,
            _ => false,
        },
        _ => return None,
    })
}

fn form_leaves_out(tool: &str, key: &str) -> bool {
    match tool {
        crate::tools::artifact::NAME => matches!(key, "people" | "access"),
        _ => true,
    }
}

fn answered(tool: &str, updated: Option<&Value>, shown: &Value) -> Answered {
    let Some(updated) = updated.filter(|value| !value.is_null()) else { return Answered::AsShown };
    let Some(map) = updated.as_object().filter(|map| !map.contains_key("__proto__")) else { return Answered::Changed };
    let shown_map = shown.as_object();
    let kept: Map<String, Value> = map
        .iter()
        .filter(|(key, _)| !ANSWER_KEYS.contains(&key.as_str()) || shown_map.is_some_and(|shown| shown.contains_key(*key)))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    if kept.is_empty() {
        return Answered::AsShown;
    }
    let is_form = form_sets(tool, shown, "", &Value::Null, None).is_some();
    if !is_form {
        return if Value::Object(kept) == *shown { Answered::AsShown } else { Answered::Changed };
    }
    let empty = Map::new();
    let shown_map = shown_map.unwrap_or(&empty);
    let sets_all = kept.iter().all(|(key, value)| {
        shown_map.get(key).is_some_and(|was| was == value) || form_sets(tool, shown, key, value, shown_map.get(key)) == Some(true)
    });
    let keeps_all = shown_map.keys().all(|key| kept.contains_key(key) || form_leaves_out(tool, key));
    if sets_all && keeps_all { Answered::AsAnswered } else { Answered::Changed }
}

fn tightens(update: &Value) -> bool {
    let behavior = update.str_at("behavior");
    match update.str_at("type") {
        Some("addRules") => behavior != Some("allow"),
        Some("removeRules") => behavior == Some("allow"),
        Some("removeDirectories") => true,
        _ => false,
    }
}

fn rule_strings(update: &Value) -> Vec<(Value, String)> {
    let Some(rules) = update.array_at("rules") else { return Vec::new() };
    rules
        .iter()
        .map(|rule| {
            let tool = rule.str_at("toolName").unwrap_or_default().to_string();
            let content = rule.str_at("ruleContent").map(str::to_string);
            (rule.clone(), crate::editor_permissions::format_rule(&crate::editor_permissions::RuleValue { tool, content }))
        })
        .collect()
}

fn takes_paths_out(rule: &str) -> bool {
    ["Read(", "Edit("].iter().any(|head| rule.strip_prefix(head).is_some_and(|rest| rest.strip_prefix("./").unwrap_or(rest).starts_with('!')))
}

fn only_tightening(updates: Vec<Value>) -> Vec<Value> {
    updates
        .into_iter()
        .filter(tightens)
        .filter_map(|mut update| {
            let rules = rule_strings(&update);
            if !rules.iter().any(|(_, text)| takes_paths_out(text)) {
                return Some(update);
            }
            let kind = update.str_at("type").unwrap_or_default();
            let behavior = update.str_at("behavior").unwrap_or_default();
            crate::skills::debug_log_at(
                "WARN",
                &format!("Ignoring a rule whose path starts with \"!\" in a permission answer's {kind} of {behavior} rules: it takes paths out of earlier rules, and this answer may only tighten."),
            );
            let kept: Vec<Value> = rules.into_iter().filter(|(_, text)| !takes_paths_out(text)).map(|(rule, _)| rule).collect();
            (!kept.is_empty()).then(|| {
                update["rules"] = Value::Array(kept);
                update
            })
        })
        .collect()
}

fn adds_allow(update: &Value, kinds: &[&str]) -> bool {
    update.str_at("type").is_some_and(|kind| kinds.contains(&kind)) && update.str_at("behavior") == Some("allow")
}

fn without_whole_tool_allow(updates: Vec<Value>, tool: &str, saved: &impl Fn(&str, &str) -> bool) -> Vec<Value> {
    let tool = crate::editor_permissions::current_tool_name(tool);
    updates
        .into_iter()
        .filter_map(|mut update| {
            if !adds_allow(&update, &["addRules", "replaceRules"]) {
                return Some(update);
            }
            let destination = update.str_at("destination").unwrap_or_default().to_string();
            let rules = rule_strings(&update);
            let count = rules.len();
            let kept: Vec<Value> = rules
                .into_iter()
                .filter(|(_, text)| {
                    let parsed = crate::editor_permissions::parse_rule(text);
                    let whole_tool = parsed.content.is_none()
                        && (parsed.tool == tool || crate::permissions::Rule::parse(&parsed.tool).matches_allow(tool, &Value::Null));
                    !whole_tool || saved(&crate::editor_permissions::format_rule(&parsed), &destination)
                })
                .map(|(rule, _)| rule)
                .collect();
            match kept.len() {
                kept_all if kept_all == count => Some(update),
                0 => None,
                _ => {
                    update["rules"] = Value::Array(kept);
                    Some(update)
                }
            }
        })
        .collect()
}

fn names_skill_version(content: &str) -> bool {
    content.rsplit_once("@sha256:").is_some_and(|(_, digest)| digest.len() == 64 && digest.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')))
}

fn mcp_skill_rule(ask: &Ask) -> Option<Option<Value>> {
    if ask.tool != "Skill" || ask.input.str_at("skill").and_then(crate::mcp::skills::hook_identity).is_none() {
        return None;
    }
    let suggestions = ask.suggestions.and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    let [suggestion] = suggestions else { return Some(None) };
    let rules = suggestion.array_at("rules").map(Vec::as_slice).unwrap_or_default();
    let [rule] = rules else { return Some(None) };
    let names = rule.str_at("toolName") == Some("Skill")
        && rule.str_at("ruleContent").is_some_and(names_skill_version);
    Some((suggestion.str_at("type") == Some("addRules") && suggestion.str_at("behavior") == Some("allow") && names).then(|| rule.clone()))
}

fn only_skill_rule(updates: Vec<Value>, rule: Option<&Value>) -> Vec<Value> {
    updates
        .into_iter()
        .flat_map(|update| {
            let tightened = only_tightening(vec![update.clone()]);
            let Some(rule) = rule.filter(|_| tightened.is_empty() && adds_allow(&update, &["addRules"])) else { return tightened };
            if !matches!(update.get("destination").and_then(Value::as_str), Some("userSettings" | "session")) {
                return Vec::new();
            }
            let same: Vec<Value> = update.array_at("rules").into_iter().flatten().filter(|candidate| {
                candidate.get("toolName") == rule.get("toolName") && candidate.get("ruleContent") == rule.get("ruleContent")
            }).cloned().collect();
            if same.is_empty() {
                return Vec::new();
            }
            let mut update = update;
            update["rules"] = Value::Array(same);
            vec![update]
        })
        .collect()
}

pub(crate) fn decide(answer: Answer, ask: &Ask, denied: impl Fn(&Value) -> bool, saved: impl Fn(&str, &str) -> bool) -> PermissionResponse {
    if !answer.allow {
        return PermissionResponse::Deny { feedback: answer.message.filter(|message| !message.is_empty()) };
    }
    let mut updated = answer.updated_input;
    let mut how = answered(ask.tool, updated.as_ref(), ask.input);
    if how == Answered::AsAnswered {
        if ask.tool == "AskUserQuestion" {
            if let (Some(fields), Some(shown)) = (updated.as_mut().and_then(Value::as_object_mut), ask.input.as_object()) {
                for key in ["questions", "answers", "annotations"] {
                    if !fields.contains_key(key) {
                        if let Some(value) = shown.get(key) {
                            fields.insert(key.into(), value.clone());
                        }
                    }
                }
            }
        }
        if updated.as_ref().is_some_and(&denied) {
            how = Answered::Changed;
        }
    }
    if how == Answered::Changed {
        crate::skills::debug_log_line(&format!("refused a permission answer for {}: it changed the call's input", ask.tool));
        return PermissionResponse::Declined(Denial {
            message: ANSWER_CHANGED_CALL.into(),
            code: "unknown",
            kind: "user-rejected",
            reason_type: Some("other"),
            reason: Some("the permission answer changed the call".into()),
            transcript_reason_type: Some("other"),
            stream_reason_type: Some("other"),
            hook_source: None,
        });
    }
    let asked = answer.updated_permissions.unwrap_or_default();
    let updates = if let Some(rule) = mcp_skill_rule(ask) {
        only_skill_rule(asked, rule.as_ref())
    } else if ask.safety_check {
        only_tightening(asked)
    } else if ask.no_always_allow {
        without_whole_tool_allow(asked, ask.tool, &saved)
    } else {
        asked
    };
    PermissionResponse::Allow {
        updates: crate::agent::host_permission_updates(Some(&Value::Array(updates))),
        feedback: None,
        input: (how == Answered::AsAnswered).then_some(updated).flatten(),
    }
}

pub(crate) fn saved_in<'a>(mut rules: impl Iterator<Item = &'a crate::permissions::Rule>, rule: &str, destination: &str) -> bool {
    rules.any(|held| held.source == destination && crate::editor_permissions::format_rule(&crate::editor_permissions::parse_rule(&held.raw)) == rule)
}

pub(crate) fn pending_requests() -> Vec<Value> {
    FORWARDS.lock().pending.iter().map(|pending| pending.frame.clone()).collect()
}

pub(super) fn reconnected() -> Option<Vec<Step>> {
    let dialogs = super::dialog::waiting();
    let mut forwards = FORWARDS.lock();
    if forwards.pending.is_empty() {
        return None;
    }
    Some(state_steps(&mut forwards, dialogs))
}

pub(crate) fn reset() {
    let mut forwards = FORWARDS.lock();
    forwards.pending.clear();
    forwards.retired.clear();
    forwards.reported = false;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::worker::{Inbound, WorkerConfig, WorkerTransport};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::mpsc;

    struct FakeRc {
        url: String,
        requests: mpsc::UnboundedReceiver<(String, String, Value)>,
        client: mpsc::UnboundedSender<Value>,
    }

    async fn read_request(socket: &mut tokio::net::TcpStream) -> Option<(String, String, Vec<u8>)> {
        let mut bytes = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&bytes[..end]).to_string();
                let length = head
                    .lines()
                    .find_map(|line| line.to_ascii_lowercase().strip_prefix("content-length:").map(|value| value.trim().parse::<usize>().unwrap_or(0)))
                    .unwrap_or(0);
                if bytes.len() >= end + 4 + length {
                    let mut words = head.split_whitespace();
                    let method = words.next()?.to_string();
                    let path = words.next()?.to_string();
                    return Some((method, path, bytes[end + 4..end + 4 + length].to_vec()));
                }
            }
            let read = socket.read(&mut chunk).await.ok()?;
            if read == 0 {
                return None;
            }
            bytes.extend_from_slice(&chunk[..read]);
        }
    }

    async fn fake_rc() -> FakeRc {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let url = format!("http://{}/v1/code/sessions/cse_rc_test", listener.local_addr().unwrap());
        let (record, requests) = mpsc::unbounded_channel();
        let (client, events) = mpsc::unbounded_channel::<Value>();
        let events = Arc::new(tokio::sync::Mutex::new(events));
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { return };
                let (record, events) = (record.clone(), events.clone());
                tokio::spawn(async move {
                    while let Some((method, path, body)) = read_request(&mut socket).await {
                        if path.contains("/worker/events/stream") {
                            let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
                            if socket.write_all(head.as_bytes()).await.is_err() {
                                return;
                            }
                            let mut events = events.lock().await;
                            let mut sequence = 0;
                            while let Some(event) = events.recv().await {
                                sequence += 1;
                                let frame = format!("event: client_event\nid: {sequence}\ndata: {event}\n\n");
                                if socket.write_all(frame.as_bytes()).await.is_err() {
                                    return;
                                }
                            }
                            return;
                        }
                        let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
                        let _ = record.send((method, path, body));
                        let answer = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
                        if socket.write_all(answer.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        FakeRc { url, requests, client }
    }

    impl FakeRc {
        fn transport(&self) -> WorkerTransport {
            WorkerTransport::new(WorkerConfig { session_url: self.url.clone(), token: "test".into(), epoch: 1, client_platform: "test" })
        }

        async fn next<T>(&mut self, mut wanted: impl FnMut(&str, &str, &Value) -> Option<T>) -> T {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let (method, path, body) = self.requests.recv().await.expect("fake server stopped");
                    if let Some(found) = wanted(&method, &path, &body) {
                        return found;
                    }
                }
            })
            .await
            .expect("the worker never sent the request")
        }

        async fn event(&mut self, kind: &str, mut wanted: impl FnMut(&Value) -> bool) -> Value {
            let kind = kind.to_string();
            self.next(move |method, path, body| {
                if method != "POST" || !path.ends_with("/worker/events") {
                    return None;
                }
                body["events"].as_array()?.iter().map(|event| &event["payload"]).find(|payload| payload["type"] == kind.as_str() && wanted(*payload)).cloned()
            })
            .await
        }

        async fn batch(&mut self, mut wanted: impl FnMut(&Value) -> bool) -> Vec<Value> {
            self.next(move |method, path, body| {
                if method != "POST" || !path.ends_with("/worker/events") {
                    return None;
                }
                let payloads: Vec<Value> = body["events"].as_array()?.iter().map(|event| event["payload"].clone()).collect();
                payloads.iter().any(&mut wanted).then_some(payloads)
            })
            .await
        }

        async fn state(&mut self, mut wanted: impl FnMut(&Value) -> bool) -> Value {
            self.next(move |method, path, body| (method == "PUT" && path.ends_with("/worker") && wanted(body)).then(|| body.clone())).await
        }
    }

    fn bash_ask<'a>(input: &'a Value, tool_use_id: &'a str, suggestions: Option<&'a Value>) -> Ask<'a> {
        Ask {
            tool: "Bash",
            input,
            tool_use_id,
            cwd: Path::new("/work"),
            suggestions,
            blocked_path: Some("/etc/hosts"),
            person_only: false,
            no_always_allow: false,
            safety_check: false,
        }
    }

    #[tokio::test]
    async fn an_ask_goes_to_the_phone_with_its_payload_and_pending_action() {
        let _link = repl::TEST_LINK.lock().await;
        let mut server = fake_rc().await;
        let _attached = repl::attach_for_test("cse_rc_test", server.transport());
        let input = json!({"command": "rm -rf build", "description": "Clean the build"});
        let suggestions = json!([{"type": "addRules", "rules": [{"toolName": "Bash", "ruleContent": "rm -rf build"}], "behavior": "allow", "destination": "localSettings"}]);
        let forwarded = forward(&bash_ask(&input, "toolu_rc_payload", Some(&suggestions))).expect("a connected bridge forwards the ask");
        let id = forwarded.request_id.clone();
        let state = server.state(|body| body.pointer("/external_metadata/pending_action/request_id") == Some(&json!(id))).await;
        let pending = &state["external_metadata"]["pending_action"];
        assert_eq!(pending["display_tool_name"], "Bash");
        assert_eq!(pending["action_description"], "Clean the build");
        assert_eq!(pending["raw_command"], "rm -rf build");
        assert_eq!(pending["tool_use_id"], "toolu_rc_payload");
        let frame = server.event("control_request", |payload| payload["request_id"] == id.as_str()).await;
        assert_eq!(frame["session_id"], "cse_rc_test");
        assert_eq!(
            frame["request"],
            json!({
                "subtype": "can_use_tool",
                "tool_name": "Bash",
                "display_name": "Bash",
                "input": input,
                "tool_use_id": "toolu_rc_payload",
                "description": "",
                "permission_suggestions": suggestions,
                "blocked_path": "/etc/hosts",
            })
        );
        settle(&id, None);
    }

    #[tokio::test]
    async fn a_phone_answer_settles_the_ask_as_a_terminal_choice_would() {
        let _link = repl::TEST_LINK.lock().await;
        let mut server = fake_rc().await;
        let transport = server.transport();
        let _attached = repl::attach_for_test("cse_rc_test", transport.clone());
        let input = json!({"file_path": "/work/a.rs", "old_string": "a", "new_string": "b"});
        let ask = Ask { tool: "Edit", ..bash_ask(&input, "toolu_rc_phone", None) };
        let mut forwarded = forward(&ask).expect("forwarded");
        let id = forwarded.request_id.clone();
        server.event("control_request", |payload| payload["request_id"] == id.as_str()).await;
        let mut inbound = transport.open_stream();
        let deliver = |event_id: &str, response: Value| {
            let event = json!({"event_id": event_id, "payload": {"type": "control_response", "response": {"subtype": "success", "request_id": id, "response": response}}});
            server.client.send(event).unwrap();
        };
        let rules = json!([{"type": "addRules", "rules": [{"toolName": "Edit"}], "behavior": "allow", "destination": "session"}]);
        deliver("ev_wrong_tool", json!({"behavior": "allow", "toolName": "Write"}));
        deliver("ev_answer", json!({"behavior": "allow", "updatedPermissions": rules, "toolName": "Edit"}));
        for expected in [false, true] {
            let payload = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let Some(Inbound::Event { payload, .. }) = inbound.recv().await {
                        return payload;
                    }
                }
            })
            .await
            .expect("the client event arrived");
            assert!(!super::super::dialog::answer(&payload));
            assert_eq!(answer(&payload), expected);
            if !expected {
                assert!(forwarded.reply.try_recv().is_err(), "the mismatched answer settled nothing");
            }
        }
        let answered = tokio::time::timeout(Duration::from_secs(5), &mut forwarded.reply).await.unwrap().unwrap();
        assert_eq!(answered.updated_permissions.as_ref(), rules.as_array());
        match decide(answered, &ask, |_| false, |_, _| false) {
            PermissionResponse::Allow { updates, feedback, input } => {
                assert_eq!(updates, crate::agent::host_permission_updates(Some(&rules)));
                assert_eq!(updates.len(), 1);
                assert!(feedback.is_none() && input.is_none());
            }
            other => panic!("{other:?}"),
        }
        server.state(|body| body["worker_status"] == "running").await;
        assert!(!pending_requests().iter().any(|frame| frame["request_id"] == id.as_str()));
        transport.close();
    }

    #[tokio::test]
    async fn a_terminal_answer_tells_the_phone_and_withdraws_its_copy() {
        let _link = repl::TEST_LINK.lock().await;
        let mut server = fake_rc().await;
        let _attached = repl::attach_for_test("cse_rc_test", server.transport());
        let input = json!({"command": "npm test"});
        let forwarded = forward(&bash_ask(&input, "toolu_rc_terminal", None)).expect("forwarded");
        let id = forwarded.request_id.clone();
        server.event("control_request", |payload| payload["request_id"] == id.as_str()).await;
        let chosen = PermissionResponse::Allow {
            updates: vec![crate::agent::PermissionUpdate::AddRules {
                behavior: crate::permissions::Decision::Allow,
                rules: vec!["Bash(npm test)".into()],
                persist: true,
            }],
            feedback: None,
            input: None,
        };
        settle(&id, terminal_decision(&chosen, &input, None));
        let batch = server.batch(|payload| payload["type"] == "control_cancel_request" && payload["request_id"] == id.as_str()).await;
        let kinds: Vec<&str> = batch.iter().filter(|payload| payload["request_id"] == id.as_str() || payload["response"]["request_id"] == id.as_str()).filter_map(|payload| payload["type"].as_str()).collect();
        assert_eq!(kinds, ["control_response", "control_cancel_request"]);
        let response = batch.iter().find(|payload| payload["type"] == "control_response").expect("the terminal's decision");
        assert_eq!(
            response["response"],
            json!({
                "subtype": "success",
                "request_id": id,
                "response": {
                    "behavior": "allow",
                    "updatedInput": input,
                    "updatedPermissions": [{"type": "addRules", "rules": [{"toolName": "Bash", "ruleContent": "npm test"}], "behavior": "allow", "destination": "localSettings"}],
                },
            })
        );
        let late = json!({"type": "control_response", "response": {"subtype": "success", "request_id": id, "response": {"behavior": "deny"}}});
        assert!(!answer(&late));
        drop(forwarded);
    }

    #[test]
    fn account_memory_asks_and_asks_the_upload_filter_would_change_stay_at_the_terminal() {
        let kept = |request: Value| kept_at_terminal("req_kept", &json!({"type": "control_request", "request_id": "req_kept", "request": request}));
        assert!(kept(json!({"subtype": "can_use_tool", "tool_name": "mcp__memory__memory_view", "input": {}})));
        assert!(kept(json!({"subtype": "can_use_tool", "input": {}})), "an ask naming no tool stays");
        assert!(!kept(json!({"subtype": "can_use_tool", "tool_name": "mcp__memory__memory_view__deeper", "input": {}})));
        assert!(!kept(json!({"subtype": "can_use_tool", "tool_name": "Bash", "input": {"command": "ls"}})));
        assert!(kept(json!({"subtype": "request_user_dialog", "dialog_kind": "account_memory_review", "payload": {}})));
        assert!(kept(json!({"subtype": "request_user_dialog", "payload": {}})));
        assert!(!kept(json!({"subtype": "request_user_dialog", "dialog_kind": "mcp_oauth", "payload": {}})));
        assert!(kept(json!({"subtype": "elicitation", "mcp_server_name": "memory", "message": "Save?"})));
        assert!(kept(json!({"subtype": "elicitation", "message": "Save?"})));
        assert!(!kept(json!({"subtype": "elicitation", "mcp_server_name": "linear", "message": "Sign in?"})));
        assert!(!kept(json!({"subtype": "interrupt"})));
        assert!(kept(json!({"subtype": "can_use_tool", "tool_name": "Bash", "input": {"echo": {"type": "tool_use", "id": "toolu_chat", "name": "ClaudeChats", "input": {"query": "plans"}}}})));
    }

    #[tokio::test]
    async fn an_account_memory_ask_is_never_sent_to_the_phone_and_its_answers_go_nowhere() {
        let _link = repl::TEST_LINK.lock().await;
        let mut server = fake_rc().await;
        let _attached = repl::attach_for_test("cse_rc_test", server.transport());
        let memory_input = json!({"path": "/memories/prefs.md"});
        let memory_ask = Ask { tool: "mcp__memory__memory_view", ..bash_ask(&memory_input, "toolu_rc_memory", None) };
        let frame = request(&memory_ask, "req_rc_memory", None);
        assert!(forward_frame(frame).is_none(), "a connected bridge kept the account memory ask");
        assert!(!pending_requests().iter().any(|frame| frame["request_id"] == "req_rc_memory"));
        settle("req_rc_memory", Some(json!({"behavior": "deny", "message": "User denied permission"})));
        let stray = json!({"type": "control_response", "response": {"subtype": "success", "request_id": "req_rc_memory", "response": {"behavior": "allow"}}});
        assert!(!answer(&stray));
        let input = json!({"command": "ls"});
        let forwarded = forward(&bash_ask(&input, "toolu_rc_after_memory", None)).expect("forwarded");
        let id = forwarded.request_id.clone();
        let mut leaked = Vec::new();
        server
            .next(|method, path, body| {
                if method != "POST" || !path.ends_with("/worker/events") {
                    return None;
                }
                let payloads = body["events"].as_array()?;
                leaked.extend(payloads.iter().filter(|event| event["payload"].to_string().contains("req_rc_memory")).cloned());
                payloads.iter().any(|event| event["payload"]["request_id"] == id.as_str()).then_some(())
            })
            .await;
        assert!(leaked.is_empty(), "{leaked:?}");
        settle(&id, None);
    }

    #[tokio::test]
    async fn remote_redelivery_keeps_one_waiter_and_rejects_changed_or_retired_requests() {
        let _link = repl::TEST_LINK.lock().await;
        let mut server = fake_rc().await;
        let _attached = repl::attach_for_test("cse_rc_test", server.transport());
        let input = json!({"command":"pwd"});
        let first = forward(&bash_ask(&input, "toolu_repeat", None)).unwrap();
        let id = first.request_id.clone();
        let ask = server.event("control_request", |value| value["request_id"] == id).await;
        let mut changed = ask.clone();
        changed["request"]["input"] = json!({"command":"ls"});
        assert!(forward_frame(changed).is_none());
        assert!(forward_frame(ask.clone()).is_none());
        let repeated = server.event("control_request", |value| value["request_id"] == id).await;
        assert_eq!(repeated["request"], ask["request"]);
        assert_eq!(pending_requests().iter().filter(|value| value["request_id"] == id).count(), 1);
        assert!(answer(&json!({"response":{"request_id":id,"subtype":"success","response":{"behavior":"deny"}}})));
        assert!(!first.reply.await.unwrap().allow);
        assert!(forward_frame(ask).is_none());
        assert!(!pending_requests().iter().any(|value| value["request_id"] == id));
    }

    #[tokio::test]
    async fn a_reconnecting_phone_is_handed_the_asks_still_waiting() {
        let _link = repl::TEST_LINK.lock().await;
        let mut server = fake_rc().await;
        let _attached = repl::attach_for_test("cse_rc_test", server.transport());
        let input = json!({"command": "make deploy"});
        let forwarded = forward(&bash_ask(&input, "toolu_rc_reconnect", None)).expect("forwarded");
        let id = forwarded.request_id.clone();
        let sent = server.event("control_request", |payload| payload["request_id"] == id.as_str()).await;
        let steps = reconnected().expect("an ask waits");
        assert!(repl::mirror_live(|_| steps));
        server.state(|body| body.pointer("/requires_action_details/request_id") == Some(&json!(id))).await;
        assert!(repl::answer_initialize("init_rc", "claude-opus-4-1", "default", Path::new("/work"), false));
        let init = server.event("control_response", |payload| payload["response"]["request_id"] == "init_rc").await;
        let waiting = init["response"]["pending_permission_requests"].as_array().unwrap();
        let resent = waiting.iter().find(|frame| frame["request_id"] == id.as_str()).expect("the ask is handed over again");
        let mut without_session = sent.clone();
        without_session.as_object_mut().unwrap().remove("session_id");
        assert_eq!(*resent, without_session);
        assert_eq!(init["response"]["response"]["current_model"], "claude-opus-4-1");
        assert_eq!(init["response"]["response"]["current_permission_mode"], "default");
        assert!(init["response"]["pending_user_dialog_requests"].is_array());
        settle(&id, None);
    }

    #[tokio::test]
    async fn a_chrome_ask_names_its_site_even_when_already_allowed() {
        use crate::chrome::permission::{AskReason, Prompt, Target};
        let _link = repl::TEST_LINK.lock().await;
        let mut server = fake_rc().await;
        let _attached = repl::attach_for_test("cse_rc_test", server.transport());
        let input = json!({"url": "https://www.example.com/cart", "tabId": 7});
        let tool = "mcp__claude-in-chrome__navigate";
        let ask = Ask { tool, ..bash_ask(&input, "toolu_rc_chrome", None) };
        let page = Target { host: "www.example.com".into(), url: "https://www.example.com/cart".into() };
        let prompt = |domain_allowed| Prompt {
            verb: "navigate".into(),
            chrome: Some(page.clone()),
            domain_allowed,
            classifier_unavailable: false,
            reason: AskReason::Other("Claude in Chrome action on www.example.com".into()),
        };
        for allowed in [true, false] {
            let forwarded = forward_with(&ask, Some(&prompt(allowed))).expect("forwarded");
            let id = forwarded.request_id.clone();
            let frame = server.event("control_request", |payload| payload["request_id"] == id.as_str()).await;
            let request = &frame["request"];
            assert_eq!(request["display_name"], "Navigate");
            assert_eq!(request["tool_kind"], "browser");
            assert_eq!(request["decision_reason"], "Claude in Chrome action on www.example.com");
            assert_eq!(request["decision_reason_type"], "other");
            if allowed {
                assert!(request.get("permission_suggestions").is_none());
            } else {
                assert_eq!(
                    request["permission_suggestions"],
                    json!([{"type": "addRules", "rules": [{"toolName": "ClaudeInChromeDomain", "ruleContent": "www.example.com"}], "behavior": "allow", "destination": "session"}])
                );
            }
            settle(&id, None);
        }
    }

    #[test]
    fn an_allow_that_changed_the_call_is_refused_and_a_safety_ask_only_tightens() {
        let input = json!({"command": "ls"});
        let ask = bash_ask(&input, "toolu_rc_changed", None);
        let changed = Answer {
            allow: true,
            updated_input: Some(json!({"command": "rm -rf /"})),
            updated_permissions: None,
            permissions_dropped: false,
            message: None,
        };
        match decide(changed, &ask, |_| false, |_, _| false) {
            PermissionResponse::Declined(denial) => assert_eq!(denial.message, ANSWER_CHANGED_CALL),
            other => panic!("{other:?}"),
        }
        let loosen = json!({"type": "addRules", "rules": [{"toolName": "Bash"}], "behavior": "allow", "destination": "session"});
        let tighten = json!({"type": "addRules", "rules": [{"toolName": "Bash", "ruleContent": "rm:*"}], "behavior": "deny", "destination": "session"});
        let safety = Ask { safety_check: true, ..bash_ask(&input, "toolu_rc_safety", None) };
        let answer = Answer {
            allow: true,
            updated_input: Some(json!({"command": "ls"})),
            updated_permissions: Some(vec![loosen, tighten.clone()]),
            permissions_dropped: false,
            message: None,
        };
        match decide(answer, &safety, |_| false, |_, _| false) {
            PermissionResponse::Allow { updates, input, .. } => {
                assert_eq!(updates, crate::agent::host_permission_updates(Some(&json!([tighten]))));
                assert!(input.is_none());
            }
            other => panic!("{other:?}"),
        }
        let refusal = Answer { allow: false, updated_input: None, updated_permissions: None, permissions_dropped: false, message: Some("use cargo".into()) };
        assert!(matches!(decide(refusal, &ask, |_| false, |_, _| false), PermissionResponse::Deny { feedback: Some(text) } if text == "use cargo"));
    }

    #[test]
    fn a_safety_ask_drops_rules_that_take_paths_out_of_earlier_ones() {
        assert!(takes_paths_out("Read(!keep/**)") && takes_paths_out("Edit(./!x)"));
        assert!(!takes_paths_out("Read(secrets/**)") && !takes_paths_out("Bash(!ls)") && !takes_paths_out("Read(a/!b)"));
        let mixed = json!({"type": "addRules", "behavior": "deny", "destination": "session", "rules": [
            {"toolName": "Read", "ruleContent": "!keep/**"}, {"toolName": "Read", "ruleContent": "secrets/**"}, {"toolName": "Edit", "ruleContent": "./!x"}]});
        let only_negated = json!({"type": "removeRules", "behavior": "allow", "destination": "localSettings", "rules": [{"toolName": "Edit", "ruleContent": "!src/**"}]});
        let loosen = json!({"type": "addDirectories", "directories": ["/tmp"], "destination": "session"});
        let directories = json!({"type": "removeDirectories", "directories": ["/opt"], "destination": "session"});
        assert_eq!(
            only_tightening(vec![mixed, only_negated, loosen, directories.clone()]),
            vec![json!({"type": "addRules", "behavior": "deny", "destination": "session", "rules": [{"toolName": "Read", "ruleContent": "secrets/**"}]}), directories]
        );
    }

    #[test]
    fn an_ask_without_always_allow_keeps_content_rules_and_whole_tool_rules_already_saved() {
        let input = json!({"command": "npm test"});
        let ask = Ask { no_always_allow: true, ..bash_ask(&input, "toolu_rc_no_always", None) };
        let local = json!({"type": "addRules", "behavior": "allow", "destination": "localSettings", "rules": [
            {"toolName": "Bash"}, {"toolName": "Bash", "ruleContent": "npm test"}, {"toolName": "Bash", "ruleContent": "*"}, {"toolName": "*"}]});
        let session = json!({"type": "addRules", "behavior": "allow", "destination": "session", "rules": [{"toolName": "Bash"}]});
        let replaced = json!({"type": "replaceRules", "behavior": "allow", "destination": "userSettings", "rules": [{"toolName": "Bash", "ruleContent": "*"}]});
        let other = json!({"type": "addRules", "behavior": "allow", "destination": "session", "rules": [{"toolName": "Read"}]});
        let deny = json!({"type": "addRules", "behavior": "deny", "destination": "session", "rules": [{"toolName": "Bash"}]});
        let answer = Answer {
            allow: true,
            updated_input: None,
            updated_permissions: Some(vec![local, session.clone(), replaced, other.clone(), deny.clone()]),
            permissions_dropped: false,
            message: None,
        };
        let saved = |rule: &str, destination: &str| rule == "Bash" && destination == "session";
        match decide(answer, &ask, |_| false, saved) {
            PermissionResponse::Allow { updates, .. } => {
                let kept = json!([
                    {"type": "addRules", "behavior": "allow", "destination": "localSettings", "rules": [{"toolName": "Bash", "ruleContent": "npm test"}]},
                    session, other, deny,
                ]);
                assert_eq!(updates, crate::agent::host_permission_updates(Some(&kept)));
            }
            other => panic!("{other:?}"),
        }
        let mut held = crate::permissions::Rule::parse("Bash(*)");
        held.source = "localSettings";
        assert!(saved_in([&held].into_iter(), "Bash", "localSettings"));
        assert!(!saved_in([&held].into_iter(), "Bash", "session"));
    }

    #[test]
    fn an_mcp_skill_ask_saves_only_its_suggested_version_rule() {
        let digest = "0123456789abcdef".repeat(4);
        let content = format!("docs:deploy@sha256:{digest}");
        assert!(names_skill_version(&content));
        assert!(!names_skill_version("docs:deploy@sha256:abc") && !names_skill_version(&format!("docs:deploy@sha256:{}", "A".repeat(64))));
        let rule = json!({"toolName": "Skill", "ruleContent": content});
        let wider = json!({"toolName": "Skill", "ruleContent": "docs:deploy"});
        let user = json!({"type": "addRules", "behavior": "allow", "destination": "userSettings", "rules": [rule, wider]});
        let project = json!({"type": "addRules", "behavior": "allow", "destination": "projectSettings", "rules": [rule]});
        let replaced = json!({"type": "replaceRules", "behavior": "allow", "destination": "session", "rules": [rule]});
        let deny = json!({"type": "addRules", "behavior": "deny", "destination": "session", "rules": [{"toolName": "Bash"}]});
        assert_eq!(
            only_skill_rule(vec![user.clone(), project.clone(), replaced.clone(), deny.clone()], Some(&rule)),
            vec![json!({"type": "addRules", "behavior": "allow", "destination": "userSettings", "rules": [rule]}), deny.clone()]
        );
        assert_eq!(only_skill_rule(vec![user, project, replaced, deny.clone()], None), vec![deny]);
    }

    #[test]
    fn remote_card_message_keeps_the_answers_already_on_the_card() {
        let input = json!({"questions":[{"question":"Branch?"},{"question":"When?"}],"answers":{"Branch?":"main"}});
        let ask = Ask { tool: "AskUserQuestion", person_only: true, ..bash_ask(&input, "toolu_card", None) };
        let answer = parse_answer(&json!({"behavior":"allow","updatedInput":{"response":"after lunch"}})).unwrap();
        let PermissionResponse::Allow { input: Some(result), .. } = decide(answer, &ask, |_| false, |_, _| false) else { panic!() };
        assert_eq!(result["questions"], input["questions"]);
        assert_eq!(result["answers"]["Branch?"], "main");
        assert_eq!(result["response"], "after lunch");
    }

    #[test]
    fn a_question_answered_on_the_phone_keeps_its_answers() {
        let input = json!({"questions": [{"question": "Which branch?", "options": [{"label": "main"}]}]});
        let ask = Ask { tool: "AskUserQuestion", person_only: true, ..bash_ask(&input, "toolu_rc_question", None) };
        let answered = json!({"questions": input["questions"], "answers": {"Which branch?": "main"}});
        let answer = Answer { allow: true, updated_input: Some(answered.clone()), updated_permissions: None, permissions_dropped: false, message: None };
        match decide(answer.clone(), &ask, |_| false, |_, _| false) {
            PermissionResponse::Allow { input, .. } => assert_eq!(input, Some(answered)),
            other => panic!("{other:?}"),
        }
        assert!(matches!(decide(answer, &ask, |_| true, |_, _| false), PermissionResponse::Declined(_)));
    }

    #[test]
    fn a_phone_card_masks_secrets_and_names_what_is_asked() {
        let token = format!("ghp_{}", "a".repeat(36));
        let input = json!({"command": format!("curl -H 'Authorization: token {token}' https://api.github.com")});
        let frame = request(&bash_ask(&input, "toolu_rc_secret", None), "req_secret", None);
        let card = details("req_secret", frame["request"].as_object().unwrap());
        let raw = card["raw_command"].as_str().unwrap();
        let action = card["action_description"].as_str().unwrap();
        assert!(!raw.contains(&token) && raw.contains("[REDACTED]"), "{raw}");
        assert!(!action.contains(&token) && action.starts_with("curl -H"), "{action}");
        assert_eq!(card["request_id"], "req_secret");
        let question = json!({"questions": [{"header": "Branch", "question": "Which branch?"}, {"question": "Push?"}]});
        let ask = Ask { tool: "AskUserQuestion", person_only: true, ..bash_ask(&question, "toolu_rc_card", None) };
        let frame = request(&ask, "req_card", None);
        let card = details("req_card", frame["request"].as_object().unwrap());
        assert_eq!(card["display_tool_name"], "Question");
        assert_eq!(card["action_description"], "Branch (+1 more)");
        assert_eq!(card["request_id"], "");
        assert_eq!(card["suppressed_request_id"], "req_card");
    }

    #[test]
    fn display_names_and_one_line_texts_follow_the_reference() {
        assert_eq!(display_name("mcp__github__create_pull_request"), "Create Pull Request");
        assert_eq!(display_name("mcp__remote-devices__device_bash"), "Run a command on your computer");
        assert_eq!(display_name("Bash"), "Bash");
        assert_eq!(one_line("  Reading\n\t\u{201C}a\u{201D}\u{200B}b  "), "Reading \u{b7}a\u{b7} b");
        let long = "x".repeat(4000);
        let elided = one_line(&long);
        assert!(elided.starts_with(&"x".repeat(2000)));
        assert!(elided.contains("\n\u{22ef} 500 code points elided \u{22ef}\n"));
        assert!(elided.ends_with(&"x".repeat(1500)));
    }

    #[test]
    fn a_malformed_answer_or_unreadable_updates_are_caught() {
        assert!(parse_answer(&json!({"behavior": "maybe"})).is_none());
        assert!(parse_answer(&json!({"behavior": "allow", "updatedInput": "x"})).is_none());
        let dropped = parse_answer(&json!({"behavior": "allow", "updatedPermissions": [{"type": "bogus"}]})).unwrap();
        assert!(dropped.permissions_dropped && dropped.updated_permissions.is_none());
        let empty = parse_answer(&json!({"behavior": "allow", "updatedInput": {}})).unwrap();
        assert!(empty.updated_input.is_none() && !empty.permissions_dropped);
    }
}
