use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use futures_util::future::{BoxFuture, FutureExt, Shared};
use serde_json::{json, Map, Value};
use tokio::io::AsyncBufReadExt;
use tokio::sync::mpsc;

use super::bridge::{self, Bridge, CallError, CallOptions, Extension, Pick};

const SERVER: &str = "Claude in Chrome";
const BUG_URL: &str = "https://github.com/anthropics/claude-code/issues/new?labels=bug,claude-in-chrome";
pub const ORG_DENIED: &str = "Claude in Chrome is disabled by your organization policy.";
pub(crate) const CALL_TIMEOUT_MS: u64 = 60_000;
const LONG_CALL_TIMEOUT_MS: u64 = 150_000;
const POLICY_TIMEOUT_MS: u64 = 3_000;
const FRONT_LOAD_MS: u64 = 8_000;
const LATEST_PROTOCOL: &str = "2025-11-25";
const SUPPORTED_PROTOCOLS: [&str; 5] = [LATEST_PROTOCOL, "2025-06-18", "2025-03-26", "2024-11-05", "2024-10-07"];
const CONFIRM_IN_EXTENSIONS: &str = "Open a confirmation screen in every connected Chrome extension and let me select the right one there.";
const ASK_TOOL: &str = "AskUserQuestion";
const SAVED_PREFIX: &str = "Screenshot saved to: ";

fn log(level: &str, message: &str) {
    crate::skills::debug_log_at(level, message);
}

static TOOLS: LazyLock<Vec<Value>> =
    LazyLock::new(|| serde_json::from_str(include_str!("../../assets/chrome_tools.json")).unwrap_or_default());

fn tools() -> &'static Vec<Value> {
    &TOOLS
}

pub(crate) fn serves(name: &str) -> bool {
    tools().iter().any(|tool| tool.get("name").and_then(Value::as_str) == Some(name))
}

fn ask_tool_phrase() -> String {
    format!("the {ASK_TOOL} tool")
}

fn ask_instructions() -> String {
    format!(
        "Before any browser action, you MUST call {} with a question listing EVERY connected browser as a separate option (use the display name as the label, and include the deviceId in parentheses), plus one final option labeled exactly: \"{CONFIRM_IN_EXTENSIONS}\" Do not skip any connected browser and do not pick one yourself. If the user picks a specific browser, call select_browser with that browser's deviceId. If the user picks the final option, call switch_browser \u{2014} this sends a confirmation prompt to every connected Chrome extension and waits for the user to click Connect in the one they want; it also lets them name that browser.",
        ask_tool_phrase()
    )
}

fn list_browsers_note() -> String {
    format!(
        "You do not need to call this before using the browser: when one browser is connected, or one was already chosen for this session, browser tools just work. Only if a browser tool reports that several browsers are connected and none is selected, or the user asks to change browsers, ask with {}: one option per connected browser, the ones on this computer first (display name as the label, deviceId in parentheses), plus a final option labeled exactly: \"{CONFIRM_IN_EXTENSIONS}\" Then call select_browser with the chosen deviceId, or switch_browser for the final option. Never pick one yourself.",
        ask_tool_phrase()
    )
}

fn request_user_tab_tool() -> Value {
    json!({
        "name": "request_user_tab",
        "description": "Ask the user to share a Chrome tab they already have open. Use only when they refer to their own tab or page. If none is shared, say so and don't ask again unless they ask.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "hint": {"type": "string", "description": "A distinctive word or two the user gave for the site or page. Omit if they named none."}
            },
            "required": []
        }
    })
}

fn host_tools() -> Vec<Value> {
    let side_panel = crate::runtime_env::var("CLAUDE_CODE_CHROME_SIDE_PANEL").as_deref() == Ok("1");
    let trigger = crate::runtime_env::var("CLAUDE_CODE_ENTRYPOINT")
        .is_ok_and(|entry| matches!(entry.as_str(), "remote_trigger" | "remote_cowork_trigger" | "remote_aibo_trigger"));
    if side_panel || trigger || !super::attended() {
        return Vec::new();
    }
    if matches!(crate::config::growthbook_feature("tengu_hidden_garden"), Some(Value::Bool(true))) {
        vec![request_user_tab_tool()]
    } else {
        Vec::new()
    }
}

pub fn listed_tools() -> Vec<Value> {
    let note = list_browsers_note();
    tools()
        .iter()
        .map(|tool| {
            if tool.get("name").and_then(Value::as_str) == Some("list_connected_browsers") {
                let mut tool = tool.clone();
                let description = tool.get("description").and_then(Value::as_str).unwrap_or("").to_string();
                tool["description"] = Value::String(format!("{description} {note}"));
                tool
            } else {
                tool.clone()
            }
        })
        .chain(host_tools())
        .collect()
}

enum Policy {
    Denied,
    Unverified(&'static str),
    Verified,
}

fn first_party_base_url() -> bool {
    match crate::runtime_env::var("ANTHROPIC_BASE_URL").ok().filter(|url| !url.is_empty()) {
        None => true,
        Some(url) => reqwest::Url::parse(&url).is_ok_and(|url| url.host_str() == Some("api.anthropic.com") && url.port().is_none()),
    }
}

fn local_oauth() -> bool {
    crate::runtime_env::var("CLAUDE_CODE_CUSTOM_OAUTH_URL").map_or(true, |value| value.is_empty())
        && crate::env_registry::env_bool("USE_LOCAL_OAUTH")
}

fn policy_shortcut() -> Option<Policy> {
    if crate::runtime_env::var("CLAUDE_CODE_CHROME_MCP_ORG_DENIED").is_ok_and(|value| super::truthy(&value)) {
        return Some(Policy::Denied);
    }
    if crate::tips::provider() != "firstParty" {
        return Some(Policy::Unverified("third_party_provider"));
    }
    if !first_party_base_url() || local_oauth() {
        return Some(Policy::Unverified("custom_base_url"));
    }
    None
}

async fn policy_for(token: &str, timeout_ms: u64) -> Policy {
    if let Some(answer) = policy_shortcut() {
        return answer;
    }
    let base = crate::oauth::endpoints().map(|endpoints| endpoints.base_api_url).unwrap_or_else(|_| "https://api.anthropic.com".into());
    let response = crate::cloud::http_client()
        .get(format!("{base}{}", crate::policy_limits::POLICY_PATH))
        .header("Authorization", format!("Bearer {token}"))
        .header("anthropic-beta", "oauth-2025-04-20")
        .timeout(Duration::from_millis(timeout_ms))
        .send()
        .await;
    let body: Option<Value> = match response {
        Ok(response) if response.status().as_u16() == 304 => {
            log("DEBUG", "Policy limits (bearer read): 304 to an unconditional request");
            None
        }
        Ok(response) if response.status().is_success() => match response.json::<Value>().await {
            Ok(body) => Some(body),
            Err(error) => {
                log("DEBUG", &format!("Policy limits (bearer read): fetch failed (other) \u{2014} {error}"));
                None
            }
        },
        Ok(response) => {
            let status = response.status().as_u16();
            log("DEBUG", &format!("Policy limits (bearer read): fetch failed (http {status}) \u{2014} Request failed with status code {status}"));
            None
        }
        Err(error) => {
            log("DEBUG", &format!("Policy limits (bearer read): fetch failed (network) \u{2014} {error}"));
            None
        }
    };
    let Some(body) = body else { return Policy::Unverified("policy_unverified") };
    match crate::policy_limits::body_allows(&body, super::POLICY_KEY) {
        None => {
            log("DEBUG", "Policy limits (bearer read): invalid response format");
            Policy::Unverified("policy_unverified")
        }
        Some(true) => Policy::Verified,
        Some(false) => Policy::Denied,
    }
}

fn unverified_text(reason: &str) -> &'static str {
    match reason {
        "no_oauth_token" => "Organization Claude in Chrome policy not read: no claude.ai sign-in. Continuing; the extension enforces the org setting.",
        "policy_unverified" => "Couldn't read your organization's Claude in Chrome policy (network or server error). Continuing; the extension enforces the org setting.",
        _ => "Organization Claude in Chrome policy not read: third-party provider or custom ANTHROPIC_BASE_URL. Continuing; the extension enforces the org setting.",
    }
}

pub async fn bridge_token() -> Option<String> {
    let token = super::access_token().unwrap_or_default();
    if token.is_empty() {
        return Some(token);
    }
    // In the session's own process the bearer gate is the organization's
    // policy as the session read it (`bearerGate: async () => L()`).
    if IN_PROCESS.load(Ordering::Relaxed) {
        return Some(if super::org_allows() { token } else { String::new() });
    }
    let gate = gate();
    if gate.verified.lock().unwrap_or_else(|error| error.into_inner()).as_deref() == Some(token.as_str()) {
        return Some(token);
    }
    if gate.refused.lock().unwrap_or_else(|error| error.into_inner()).contains(&token) {
        return Some(String::new());
    }
    match policy_for(&token, CALL_TIMEOUT_MS).await {
        Policy::Denied => {
            gate.refused.lock().unwrap_or_else(|error| error.into_inner()).push(token);
            log("WARN", &format!("[Claude in Chrome] {ORG_DENIED} (bridge token withheld)"));
            Some(String::new())
        }
        Policy::Verified => {
            *gate.verified.lock().unwrap_or_else(|error| error.into_inner()) = Some(token.clone());
            Some(token)
        }
        Policy::Unverified(reason) => {
            log("WARN", &format!("[Claude in Chrome] {}", unverified_text(reason)));
            Some(token)
        }
    }
}

struct Gate {
    verified: Mutex<Option<String>>,
    refused: Mutex<Vec<String>>,
}

static GATE: LazyLock<Gate> = LazyLock::new(|| Gate { verified: Mutex::new(None), refused: Mutex::new(Vec::new()) });

fn gate() -> &'static Gate {
    &GATE
}

fn text(text: impl Into<String>) -> Value {
    json!({"type": "text", "text": text.into()})
}

fn error_result(message: impl Into<String>, meta: Option<Value>) -> Value {
    let mut result = json!({"content": [text(message)], "isError": true});
    if let Some(meta) = meta {
        result["_meta"] = meta;
    }
    result
}

fn quoted_path(path: &str) -> String {
    path.chars().map(|c| if c == '"' || c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') { '\u{FFFD}' } else { c }).collect()
}

fn credential_refusal(path: &str) -> String {
    format!("Cannot upload \"{}\": its name or folder is one that credentials are kept under (such as .env, a .pem or .key file, or .ssh), so it is not uploaded on Claude's word alone. Tell the user it was not uploaded.", quoted_path(path))
}

fn credential_upload(args: &Value) -> Option<String> {
    use crate::cloud_seed::credential::{named_like_credentials, names_credential_store, names_secret_store};
    let secret_stores = crate::flags::on("tengu_squishy_magpie");
    let paths = args.get("paths").and_then(Value::as_array)?;
    paths.iter().filter_map(Value::as_str).find(|path| {
        let real = crate::platform::canonicalize(path).ok().map(|real| real.to_string_lossy().into_owned());
        let spellings: Vec<&str> = std::iter::once(*path).chain(real.as_deref().filter(|real| real != path)).collect();
        spellings.iter().any(|spelling| named_like_credentials(spelling))
            || (secret_stores && spellings.iter().any(|spelling| names_secret_store(spelling) || names_credential_store(spelling)))
    }).map(str::to_string)
}

const ORG_NOTE: &str = " If the user belongs to more than one organization, the extension must also be signed in to the same organization as this conversation. To change the extension's organization, the user logs out in the extension's settings, then logs in and selects this conversation's organization. Logging out erases the shortcuts and scheduled tasks saved in the extension, so suggest it only if the other checks did not help and the user is in more than one organization, and tell the user about that loss first.";
const ALTERNATIVES: &str = "If the user prefers, continue with alternatives (cloud browser, web search, or ask them to do the browser step themselves).";
pub(crate) const OTHER_ORGANIZATION: &str = "Browser extension is not connected. A Chrome on the user's account was connected under another of their organizations, so this conversation could not use it. The extension follows the organization that claude.ai is on in that Chrome. In one or two short sentences, tell the user to open claude.ai in that Chrome and switch to the organization they are using here, and retry once they say they have. Do not suggest logging out of the extension or reinstalling it. If the task does not need their own Chrome, also carry on another way (another browser tool or web search, for example).";
const PHONE: &str = "Browser extension is not connected. The user's last message came from the Claude mobile app, where Claude in Chrome cannot be set up, so give no setup or troubleshooting steps unless they ask. In one or two short sentences, tell them you could not reach Claude in Chrome, perhaps because their computer is asleep, Chrome is closed or the extension is signed out, then carry on another way if you can (cloud browser or web search, for example), and offer to try again once they are at a computer with Chrome open and the Claude in Chrome extension signed in. Unless they say Chrome is now open, do not call a Claude in Chrome tool again in this reply.";
pub(crate) const ANTHROPIC_SIDE: &str = "The link between Claude and the user's browser failed on Anthropic's side. The failure says nothing about that browser or the Claude extension. This call did nothing on any page.";

fn phone_answer() -> Option<&'static str> {
    let remote = crate::env_registry::env_bool("CLAUDE_CODE_REMOTE") && crate::runtime_env::var("CLAUDE_CODE_ENVIRONMENT_KIND").is_err();
    (remote
        && super::cowork_chat()
        && super::last_turn_from_phone()
        && matches!(crate::config::growthbook_feature("tengu_glowing_pancake"), Some(Value::Bool(true))))
    .then_some(PHONE)
}

fn remote_unreachable() -> String {
    let text = format!("Browser extension is not connected. Chrome on the user's computer could not be reached from this session. That computer may be closed or asleep, Chrome may not be running there, the Claude extension there may be signed out or not installed ({}), or this session may not be able to connect to Chrome; this result does not say which. Tell the user these possible causes, and ask them to make sure that computer is awake, Chrome is open there and the Claude extension is installed and signed in to the same claude.ai account they use here. Once they have, retry.{ORG_NOTE}", super::INSTALL_URL);
    if super::cowork_chat() {
        format!("{text} {ALTERNATIVES}")
    } else {
        text
    }
}

pub(crate) fn disconnected_text(bridge: &Bridge) -> String {
    super::note_disconnected_answer();
    if bridge.account_mismatch() {
        return format!("Browser extension is not connected: the OAuth token Claude Code is using belongs to a different claude.ai account than the one Claude Code is logged in as. If CLAUDE_CODE_OAUTH_TOKEN is set in your shell or CI profile, unset it (or re-mint it for this account), then run /logout and /login in Claude Code and make sure the browser extension is signed into the same claude.ai account. If you continue to experience issues, please report a bug: {BUG_URL}");
    }
    if bridge.browser_in_other_organization() {
        return OTHER_ORGANIZATION.to_string();
    }
    if let Some(text) = phone_answer() {
        return text.to_string();
    }
    let env_paired = crate::runtime_env::var("CLAUDE_CHROME_PAIRED_DEVICE_ID").ok().filter(|id| valid_device_env(id));
    if env_paired.is_some() && super::paired_device_id().is_none() {
        return format!("Browser extension is not connected. The browser chosen for this session could not be reached. The computer running it may be closed or asleep, Chrome may not be running there, the Claude extension there may be signed out, or this session may not be able to connect to Chrome; this result does not say which. Tell the user these possible causes, and ask them to make sure that computer is awake, Chrome is open there and the extension is signed in to the same claude.ai account they use here. Once they have, retry.{ORG_NOTE} {ALTERNATIVES}");
    }
    let remote = crate::env_registry::env_bool("CLAUDE_CODE_REMOTE") && crate::runtime_env::var("CLAUDE_CODE_ENVIRONMENT_KIND").is_err();
    if remote {
        return remote_unreachable();
    }
    format!("Browser extension is not connected. Please ensure the Claude browser extension is installed and running ({}), and that you are logged into claude.ai with the same account as Claude Code. If this is your first time connecting to Chrome, you may need to restart Chrome for the installation to take effect. If you continue to experience issues, please report a bug: {BUG_URL}", super::INSTALL_URL)
}

fn valid_device_env(id: &str) -> bool {
    (1..=128).contains(&id.len()) && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn disconnected(bridge: &Bridge) -> Value {
    json!({"content": [text(disconnected_text(bridge))]})
}

fn failure_result(error: CallError, tool: &str, bridge: &Bridge) -> Value {
    log("INFO", &format!("[{SERVER}] Error calling tool: {error:?}"));
    match error {
        CallError::NoExtension(_) => disconnected(bridge),
        CallError::RosterUnavailable => error_result(
            "Claude in Chrome did not answer in time",
            Some(json!({"toolCallFailureCause": "relay_unreachable"})),
        ),
        CallError::Socket(_) => error_result(
            format!("The \"{tool}\" tool call failed unexpectedly. This is usually transient \u{2014} retry the same call in a few seconds."),
            Some(json!({"toolCallFailureCause": "connection_lost_before_call"})),
        ),
        CallError::ConnectionLost => error_result(
            format!("The \"{tool}\" tool call was sent, but the connection was lost before its result came back. The action may have happened, may still be in progress or waiting for the user in Chrome, or may not have happened. If the call only reads the page, call it again. Otherwise do not repeat it yet: first check the page's current state (for example with \"get_page_text\" or a screenshot), and repeat the action only if it clearly did not take effect."),
            Some(json!({"toolCallFailureCause": "connection_lost_mid_call"})),
        ),
        CallError::Timeout(_, Some(false)) => error_result(
            format!("The \"{tool}\" call was never delivered to the Chrome extension: the computer running that browser appears to be offline or asleep, or Chrome is not running there. This is a connection problem, not a permission or site-access issue. Ask the user to make sure that computer is awake and Chrome is open with the Claude extension, then retry."),
            Some(json!({"isBridgeTimeout": true, "toolCallFailureCause": "bridge_timeout_not_acked"})),
        ),
        CallError::Timeout(_, routed) => {
            let lead = format!("The \"{tool}\" tool did not respond in time.");
            let message = if routed.is_none() {
                format!("{lead} The page or Chrome may be unresponsive, or Chrome may be waiting for the user. Try a lighter operation (e.g., \"get_page_text\" instead of a screenshot), or ask the user to check Chrome.")
            } else {
                format!("{lead} If Chrome is on another computer, that computer may be closed or asleep. The page may also be loading or unresponsive, or Chrome may be waiting for the user. Try a lighter operation (e.g., \"get_page_text\" instead of a screenshot) once. If that also gets no response, ask the user to check that the computer running Chrome is awake, that Chrome is open, and that nothing in Chrome is waiting for them.")
            };
            let cause = if routed.is_some() { "bridge_timeout_acked" } else { "bridge_timeout_ack_unavailable" };
            error_result(message, Some(json!({"isBridgeTimeout": true, "toolCallFailureCause": cause})))
        }
        CallError::Disconnected(_) => error_result(
            format!("The \"{tool}\" tool call failed because the Chrome extension disconnected mid-operation. This is usually transient (Chrome service worker restart, tab closed, network blip) and the extension often reconnects automatically. Retry the same tool call in a few seconds. If it keeps failing, ask the user to switch to Chrome (which wakes the extension) or check that the extension is still logged in."),
            None,
        ),
    }
}

fn content_text(content: &Value) -> String {
    match content {
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::String(text) => text.clone(),
                Value::Object(object) => object.get("text").and_then(Value::as_str).unwrap_or("").to_string(),
                _ => String::new(),
            })
            .collect::<Vec<_>>()
            .join(" "),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn needs_reauth(content: &Value) -> bool {
    content_text(content).to_lowercase().contains("re-authenticated")
}

fn reauth_warning() {
    log("WARN", "Authentication error occurred. Please ensure you are logged into the Claude browser extension with the same claude.ai account as Claude Code.");
}

fn shape(answer: &Value) -> Value {
    let notices = answer.get("notices").filter(|notices| notices.as_array().is_some_and(|items| !items.is_empty())).cloned();
    let with_meta = |mut value: Value| {
        if let Some(notices) = &notices {
            value["_meta"] = json!({"notices": notices});
        }
        value
    };
    let error = answer.get("error").filter(|error| !error.is_null() && error != &&Value::Bool(false));
    let payload = error.or_else(|| answer.get("result").filter(|result| !result.is_null() && result != &&Value::Bool(false)));
    let Some(payload) = payload else {
        return with_meta(json!({"content": [text("Tool execution completed")]}));
    };
    let failed = error.is_some();
    if failed && payload.get("content").is_some_and(needs_reauth) {
        reauth_warning();
    }
    match payload.get("content") {
        Some(Value::Array(items)) => {
            let content: Vec<Value> = items
                .iter()
                .map(|item| {
                    if !failed {
                        if let Some(source) = item.get("source").filter(|_| item.get("type").and_then(Value::as_str) == Some("image")) {
                            if let Some(data) = source.get("data") {
                                let mime = source.get("media_type").and_then(Value::as_str).filter(|mime| !mime.is_empty()).unwrap_or("image/png");
                                return json!({"type": "image", "data": data, "mimeType": mime});
                            }
                        }
                    }
                    if item.get("type").is_some() {
                        item.clone()
                    } else {
                        text(match item {
                            Value::String(text) => text.clone(),
                            other => other.to_string(),
                        })
                    }
                })
                .collect();
            with_meta(json!({"content": content, "isError": failed}))
        }
        Some(Value::String(content)) => with_meta(json!({"content": [text(content.clone())], "isError": failed})),
        _ => {
            log("WARN", &format!("[{SERVER}] Unexpected result format from socket bridge"));
            with_meta(json!({"content": [text(answer.to_string())], "isError": failed}))
        }
    }
}

fn strip_save(tool: &str, args: &Value) -> (Value, bool) {
    let Some(object) = args.as_object() else { return (args.clone(), false) };
    if tool == "browser_batch" && object.get("actions").is_some_and(Value::is_array) {
        let mut rest = object.clone();
        let mut wants = rest.remove("save_to_disk") == Some(Value::Bool(true));
        let actions: Vec<Value> = object["actions"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|action| {
                let Some(input) = action.get("input").and_then(Value::as_object) else { return action.clone() };
                let mut input = input.clone();
                if input.remove("save_to_disk") == Some(Value::Bool(true)) && action.get("name").and_then(Value::as_str) == Some("computer") {
                    wants = true;
                }
                let mut action = action.clone();
                action["input"] = Value::Object(input);
                action
            })
            .collect();
        rest.insert("actions".into(), Value::Array(actions));
        return (Value::Object(rest), wants);
    }
    if !object.contains_key("save_to_disk") {
        return (args.clone(), false);
    }
    let mut rest = object.clone();
    let save = rest.remove("save_to_disk") == Some(Value::Bool(true));
    (Value::Object(rest), tool == "computer" && save)
}

fn screenshot_dir() -> Result<std::path::PathBuf, String> {
    static DIR: Mutex<Option<std::path::PathBuf>> = Mutex::new(None);
    let mut slot = DIR.lock().unwrap_or_else(|error| error.into_inner());
    if let Some(dir) = slot.as_ref() {
        use crate::platform::MetadataExt;
        if crate::platform::lstat(dir).is_ok_and(|meta| meta.is_dir() && Some(meta.uid()) == crate::platform::getuid() && meta.mode() & 0o777 == 0o700) {
            return Ok(dir.clone());
        }
    }
    let base = crate::runtime_env::temp_dir();
    for _ in 0..16 {
        let suffix: String = uuid::Uuid::new_v4().simple().to_string().chars().take(6).collect();
        let dir = base.join(format!("claude-chrome-screenshots-{suffix}"));
        let mut builder = std::fs::DirBuilder::new();
        crate::platform::DirBuilderExt::mode(&mut builder, 0o700);
        match builder.create(&dir) {
            Ok(()) => {
                *slot = Some(dir.clone());
                return Ok(dir);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.to_string()),
        }
    }
    Err("could not create a directory".into())
}

fn save_screenshots(result: Value) -> Value {
    if result.get("isError") == Some(&Value::Bool(true)) {
        return result;
    }
    let Some(content) = result.get("content").and_then(Value::as_array).cloned() else { return result };
    if !content.iter().any(|item| item.get("type").and_then(Value::as_str) == Some("image")) {
        return result;
    }
    let dir = match screenshot_dir() {
        Ok(dir) => dir,
        Err(message) => {
            log("WARN", &format!("[{SERVER}] save_to_disk: could not prepare screenshot directory: {message}"));
            let mut result = result;
            let mut items = content;
            items.push(text("Note: save_to_disk failed \u{2014} the screenshot directory could not be created. The image is included inline above."));
            result["content"] = Value::Array(items);
            return result;
        }
    };
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let mut out = Vec::new();
    let (mut saved, mut failed) = (false, false);
    for item in content {
        out.push(item.clone());
        if item.get("type").and_then(Value::as_str) != Some("image") {
            continue;
        }
        let extension = match item.get("mimeType").and_then(Value::as_str) {
            Some("image/jpeg") => "jpg",
            Some("image/webp") => "webp",
            Some("image/gif") => "gif",
            _ => "png",
        };
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|elapsed| elapsed.as_millis()).unwrap_or(0);
        let path = dir.join(format!("screenshot-{now}-{}.{extension}", COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        let data = item.get("data").and_then(Value::as_str).unwrap_or("");
        let bytes = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, data).unwrap_or_default();
        let written = {
            use crate::platform::OpenOptionsExt;
            std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path).and_then(|mut file| file.write_all(&bytes))
        };
        match written {
            Ok(()) => {
                saved = true;
                out.push(text(format!("{SAVED_PREFIX}{}", path.display())));
            }
            Err(error) => {
                failed = true;
                log("WARN", &format!("[{SERVER}] save_to_disk: failed to write screenshot: {error}"));
            }
        }
    }
    if saved {
        out.push(text("Include the saved path(s) in your response so they can be attached for the user."));
    }
    if failed {
        out.push(text("Note: save_to_disk failed for at least one screenshot \u{2014} it could not be written to disk. The image is included inline above."));
    }
    let mut result = result;
    result["content"] = Value::Array(out);
    result
}

fn display_name(extension: &Extension, index: usize) -> String {
    match extension.name.as_deref().map(str::trim).filter(|name| !name.is_empty()) {
        Some(name) => {
            let units: Vec<u16> = name.encode_utf16().collect();
            if units.len() > 50 {
                format!("{}\u{2026}", String::from_utf16_lossy(&units[..50]))
            } else {
                name.to_string()
            }
        }
        None => format!("Browser {}", index + 1),
    }
}

fn quoted_name(extension: &Extension, index: usize) -> String {
    let base = display_name(extension, index);
    let blanked: String = base
        .chars()
        .map(|c| if c.is_control() || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2064}' | '\u{feff}') { ' ' } else { c })
        .collect();
    let quoted: String = blanked
        .chars()
        .map(|c| if matches!(c, '"' | '\'' | '\u{2018}' | '\u{2019}' | '\u{201c}' | '\u{201d}' | '\u{ab}' | '\u{bb}' | '\u{2033}' | '\u{3003}' | '\u{2ba}' | '\u{2dd}' | '\u{2ee}' | '\u{5f4}') { '\'' } else { c })
        .collect();
    let mut collapsed = String::new();
    let mut last_quote = false;
    for c in quoted.chars() {
        if c == '\'' {
            if !last_quote {
                collapsed.push(c);
            }
            last_quote = true;
        } else {
            collapsed.push(c);
            last_quote = false;
        }
    }
    let spaced = collapsed.split_whitespace().collect::<Vec<_>>().join(" ");
    let lowered = spaced.to_lowercase();
    let mut out = spaced.clone();
    if let Some(at) = lowered.find("this computer").or_else(|| lowered.find("thiscomputer")) {
        let span = if lowered[at..].starts_with("this computer") { 13 } else { 12 };
        out = format!("{}[?]{}", &spaced[..at], &spaced[at + span..]);
    }
    let out = out.trim().to_string();
    if out.is_empty() {
        format!("Browser {}", index + 1)
    } else {
        out
    }
}

fn os_label(platform: Option<&str>) -> Option<&'static str> {
    match platform? {
        "macOS" | "MacIntel" => Some("macOS"),
        "Windows" | "Win32" => Some("Windows"),
        "Linux" | "Linux x86_64" | "Linux aarch64" | "Linux armv8l" => Some("Linux"),
        "Chrome OS" => Some("Chrome OS"),
        "Chromium OS" => Some("Chromium OS"),
        "Android" => Some("Android"),
        "iOS" => Some("iOS"),
        _ => None,
    }
}

async fn browser_question(bridge: &Arc<Bridge>, tool: &str) -> Option<Value> {
    if bridge.has_active_selection() {
        return None;
    }
    let listed = match bridge.query_extensions().await {
        Ok(listed) => listed,
        Err(error) => return Some(failure_result(error, tool, bridge)),
    };
    if listed.is_empty() {
        return None;
    }
    let selected = bridge.selected_device();
    let (candidates, local_count) = match bridge::pick(&listed, selected.as_deref(), None) {
        Pick::Ask(candidates, local_count) => (candidates, local_count),
        _ => return None,
    };
    let shown: Vec<&Extension> = candidates.iter().take(8).collect();
    let line = |extension: &Extension, index: usize| {
        format!(
            "{}. \"{}\" ({}) \u{2014} deviceId: {}",
            index + 1,
            quoted_name(extension, index),
            os_label(extension.os_platform.as_deref()).unwrap_or("unknown OS"),
            extension.device_id
        )
    };
    let here: Vec<String> = shown.iter().take(local_count).enumerate().map(|(index, extension)| line(extension, index)).collect();
    let others: Vec<String> = shown
        .iter()
        .skip(local_count)
        .enumerate()
        .map(|(index, extension)| line(extension, index + here.len()))
        .collect();
    let listing = if local_count > 0 {
        format!(
            "Browsers on this computer:\n{}\n\nOther connected browsers:\n{}",
            here.join("\n"),
            if others.is_empty() { if candidates.len() == local_count { "(none)".to_string() } else { String::new() } } else { others.join("\n") }
        )
    } else {
        format!("Connected browsers:\n{}", others.join("\n"))
    };
    let more = if candidates.len() > shown.len() { format!("\n\u{2026}and {} more not shown", candidates.len() - shown.len()) } else { String::new() };
    let lead = if local_count > 0 {
        format!("{} Chrome browsers are connected to this account, {local_count} of them on this computer, and none has been selected for this session. ", candidates.len())
    } else {
        "Multiple Chrome browsers are connected to this account and none has been selected for this session. ".to_string()
    };
    let order = if local_count > 0 { " List the browsers on this computer first, in the order below." } else { "" };
    Some(error_result(format!("{lead}{}{order}\n\n{listing}{more}", ask_instructions()), None))
}

async fn list_browsers(bridge: &Arc<Bridge>) -> Value {
    if !bridge.ensure_connected().await {
        return disconnected(bridge);
    }
    let listed = match bridge.list_connected().await {
        Ok(listed) => listed,
        Err(error) => return failure_result(error, "list_connected_browsers", bridge),
    };
    let extensions: Vec<Extension> = listed.iter().map(|(extension, _)| extension.clone()).collect();
    let selected = bridge.selected_device();
    let pick = bridge::pick(&extensions, selected.as_deref(), None);
    let in_use = match &pick {
        Pick::Select(extension, _) if selected.as_ref().is_none_or(|id| id == &extension.device_id) => Some(extension.device_id.clone()),
        _ => None,
    };
    let rows: Vec<Value> = listed
        .iter()
        .enumerate()
        .map(|(index, (extension, local))| {
            let mut row = Map::new();
            row.insert("deviceId".into(), Value::String(extension.device_id.clone()));
            row.insert("name".into(), Value::String(display_name(extension, index)));
            if let Some(platform) = extension.os_platform.as_deref() {
                if let Some(label) = os_label(Some(platform)) {
                    row.insert("osPlatform".into(), Value::String(label.into()));
                }
            }
            row.insert("connectedAt".into(), json!(extension.connected_at));
            row.insert("isLocal".into(), Value::Bool(*local));
            if in_use.as_deref() == Some(extension.device_id.as_str()) {
                row.insert("inUse".into(), Value::Bool(true));
            }
            Value::Object(row)
        })
        .collect();
    let mut content = vec![text(Value::Array(rows).to_string())];
    if listed.len() > 1 {
        let note = match &pick {
            Pick::Select(extension, reason) => {
                let index = extensions.iter().position(|candidate| candidate.device_id == extension.device_id).unwrap_or(0);
                let how = if *reason == "persisted" {
                    if bridge.has_active_selection() { "is the one in use for this session" } else { "is the one picked last and will be used" }
                } else {
                    "is the one on this computer and will be used"
                };
                format!(
                    "{} browsers are connected; \"{}\" (deviceId {}) {how}. No question is needed unless the user wants a different browser (then select_browser with its deviceId, or switch_browser).",
                    listed.len(),
                    quoted_name(extension, index),
                    extension.device_id
                )
            }
            Pick::Ask(_, local) if *local > 0 => format!(
                "{} browsers are connected, {local} of them on this computer (onThisComputer: true), and none is selected for this session. {} List the browsers on this computer first.",
                listed.len(),
                ask_instructions()
            ),
            _ => format!("{} browsers are connected and none is selected for this session. {}", listed.len(), ask_instructions()),
        };
        content.push(text(note));
    }
    json!({"content": content})
}

async fn select_browser(bridge: &Arc<Bridge>, args: &Value) -> Value {
    let device = args.get("deviceId").and_then(Value::as_str).unwrap_or("").to_string();
    if device.is_empty() {
        return json!({"content": [text("select_browser requires a bridge connection and a deviceId argument.")], "isError": true});
    }
    if !bridge.ensure_connected().await {
        return disconnected(bridge);
    }
    let listed = match bridge.list_connected().await {
        Ok(listed) => listed,
        Err(error) => return failure_result(error, "select_browser", bridge),
    };
    let Some(index) = listed.iter().position(|(extension, _)| extension.device_id == device) else {
        return json!({"content": [text(format!("No connected browser has deviceId \"{device}\". Call list_connected_browsers to see currently connected browsers."))], "isError": true});
    };
    let extension = &listed[index].0;
    bridge.select_by_id(&device, &display_name(extension, index));
    json!({"content": [text(format!("Selected browser \"{}\".", quoted_name(extension, index)))]})
}

async fn switch_browser(bridge: &Arc<Bridge>) -> Value {
    if !bridge.ensure_connected().await {
        return disconnected(bridge);
    }
    match bridge.switch_browser().await {
        Err(CallError::NoExtension(_)) => json!({"content": [text("No other browsers available to switch to. Open Chrome with the Claude extension in another browser to switch.")], "isError": false}),
        Err(error) => failure_result(error, "switch_browser", bridge),
        Ok(Some((device, name))) => {
            let extension = Extension { device_id: device, name: Some(name), os_platform: None, connected_at: 0.0 };
            json!({"content": [text(format!("Selected browser \"{}\".", quoted_name(&extension, 0)))]})
        }
        Ok(None) => json!({"content": [text("No browser responded within the timeout. Make sure Chrome is open with the Claude extension installed, then try again.")], "isError": true}),
    }
}

fn timeout_for(tool: &str) -> u64 {
    if tool == "browser_batch" || tool == "request_user_tab" {
        LONG_CALL_TIMEOUT_MS
    } else {
        CALL_TIMEOUT_MS
    }
}

fn without_host_only_args(value: &Value) -> Value {
    match value {
        Value::Object(object) => Value::Object(
            object
                .iter()
                .filter(|(key, _)| !matches!(key.as_str(), "includePermissionState" | "checkUrls"))
                .map(|(key, value)| (key.clone(), without_host_only_args(value)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(without_host_only_args).collect()),
        other => other.clone(),
    }
}

type TabLookup = Shared<BoxFuture<'static, Result<Value, Value>>>;
static FRONT_LOADS: LazyLock<Mutex<HashMap<(usize, String), TabLookup>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Default)]
struct FrontLoad {
    tab_context: Option<String>,
    tab_group: Option<f64>,
}

fn first_tab(answer: &Value) -> (Option<Value>, Option<f64>, Option<String>) {
    let Some(items) = answer.pointer("/result/content").and_then(Value::as_array) else { return (None, None, None) };
    for item in items {
        let Some(text) = item.get("text").and_then(Value::as_str).filter(|_| item.get("type").and_then(Value::as_str) == Some("text")) else {
            continue;
        };
        let Ok(parsed) = serde_json::from_str::<Value>(text) else { continue };
        let Some(tabs) = parsed.get("availableTabs").and_then(Value::as_array) else { continue };
        let tab = tabs.iter().find_map(|tab| tab.get("tabId").filter(|id| id.is_number()).cloned());
        let group = parsed.get("tabGroupId").and_then(Value::as_f64);
        return (tab, group, Some(text.to_string()));
    }
    (None, None, None)
}

async fn front_load(bridge: &Arc<Bridge>, args: &mut Value, options: Option<&CallOptions>) -> Result<FrontLoad, Value> {
    let url = args.get("url").and_then(Value::as_str).map(|url| url.trim().to_lowercase()).unwrap_or_default();
    if url == "back" || url == "forward" {
        return Err(error_result("tabId is required for url:\"back\"/\"forward\". Call tabs_context_mcp first to get a tab ID.", None));
    }
    let Some(options) = options else { return Ok(FrontLoad::default()) };
    let Some(scope) = options.session_scope.clone().filter(|_| !url.is_empty()) else { return Ok(FrontLoad::default()) };
    let lookup = {
        let mut loads = FRONT_LOADS.lock().unwrap_or_else(|error| error.into_inner());
        let key = (Arc::as_ptr(bridge) as usize, scope);
        loads
            .entry(key.clone())
            .or_insert_with(|| {
                let bridge = bridge.clone();
                let options = CallOptions { permission_mode: Some("ask".into()), ..options.clone() };
                let task = tokio::spawn(async move {
                    let answer = bridge.call_tool("tabs_context_mcp", &json!({"createIfEmpty": true}), CALL_TIMEOUT_MS, &options).await;
                    FRONT_LOADS.lock().unwrap_or_else(|error| error.into_inner()).remove(&key);
                    answer.map_err(|error| failure_result(error, "navigate", &bridge))
                });
                async move { task.await.unwrap_or_else(|_| Err(error_result("The \"navigate\" tool call failed unexpectedly. This is usually transient \u{2014} retry the same call in a few seconds.", None))) }
                    .boxed()
                    .shared()
            })
            .clone()
    };
    let answer = match tokio::time::timeout(Duration::from_millis(FRONT_LOAD_MS), lookup).await {
        Err(_) => {
            return Err(error_result(
                format!("The hidden tabs_context_mcp lookup did not respond within {}s. The Chrome extension may be slow to start, or the computer running that browser may be offline or asleep. Retry navigate, or call tabs_context_mcp explicitly to get a tabId first.", FRONT_LOAD_MS / 1000),
                Some(json!({"isFrontLoadBoundExceeded": true})),
            ))
        }
        Ok(Err(failure)) => return Err(failure),
        Ok(Ok(answer)) => answer,
    };
    if let Some(error) = answer.get("error").filter(|error| !error.is_null() && **error != Value::Bool(false)) {
        let content = match error.get("content") {
            Some(Value::Array(items)) => Value::Array(items.clone()),
            _ => json!([text("tabs_context_mcp returned an error.")]),
        };
        if needs_reauth(&content) {
            reauth_warning();
        }
        return Err(json!({"content": content, "isError": true}));
    }
    let (tab, group, context) = first_tab(&answer);
    let Some(tab) = tab else { return Ok(FrontLoad { tab_context: None, tab_group: group }) };
    args["tabId"] = tab;
    Ok(FrontLoad { tab_context: context, tab_group: group })
}

fn with_front_load(front: &FrontLoad, mut result: Value) -> Value {
    if let Some(context) = front.tab_context.as_ref().filter(|_| result.get("isError") != Some(&Value::Bool(true))) {
        let mut content = result.get("content").and_then(Value::as_array).cloned().unwrap_or_default();
        content.push(text(format!("\nTab context (from front-loaded tabs_context_mcp):\n{context}\nTabs in this group were opened for this task and are yours to clean up: close each with tabs_close_mcp once you no longer need it and before finishing, unless the user asked to see it or wants it kept open.")));
        result["content"] = Value::Array(content);
    }
    if let Some(group) = front.tab_group {
        let mut meta = result.get("_meta").and_then(Value::as_object).cloned().unwrap_or_default();
        meta.insert("frontLoadedTabGroupId".into(), json!(group));
        result["_meta"] = Value::Object(meta);
    }
    result
}

async fn call(bridge: &Arc<Bridge>, tool: &str, raw: &Value, options: Option<&CallOptions>) -> Value {
    log("INFO", &format!("[{SERVER}] Executing tool: {}", bridge::js_quote(tool)));
    let (mut args, wants_save) = strip_save(tool, raw);
    match tool {
        "switch_browser" => return switch_browser(bridge).await,
        "list_connected_browsers" => return list_browsers(bridge).await,
        "select_browser" => return select_browser(bridge, &args).await,
        _ => {}
    }
    if tool == "file_upload" {
        if let Some(refused) = credential_upload(&args) {
            log("DEBUG", &format!("[chrome file_upload] rejected path: {refused} (the name or the place of a credential)"));
            return error_result(credential_refusal(&refused), None);
        }
    }
    let connected = bridge.ensure_connected().await;
    log("DEBUG", &format!("[{SERVER}] Server is connected: {connected}. Received tool call: {} with args: {}.", bridge::js_quote(tool), elided(&args)));
    if !connected {
        return disconnected(bridge);
    }
    if let Some(question) = browser_question(bridge, tool).await {
        return question;
    }
    let front = if tool == "navigate" && args.get("tabId").is_none_or(Value::is_null) {
        match front_load(bridge, &mut args, options).await {
            Ok(front) => front,
            Err(failure) => return failure,
        }
    } else {
        FrontLoad::default()
    };
    let defaults = CallOptions::default();
    let answer = match bridge.call_tool(tool, &args, timeout_for(tool), options.unwrap_or(&defaults)).await {
        Ok(answer) => answer,
        Err(error) => return with_front_load(&front, failure_result(error, tool, bridge)),
    };
    log("DEBUG", &format!("[{SERVER}] Received result from socket bridge: {}", elided(&answer)));
    let result = shape(&answer);
    let result = if wants_save { save_screenshots(result) } else { result };
    with_front_load(&front, result)
}

async fn session_call(bridge: &Arc<Bridge>, tool: &str, raw: &Value, params: &Value) -> Value {
    let Some(id) = params.get("_meta").and_then(|meta| meta.get("claudecode/toolUseId")).and_then(Value::as_str) else {
        return call(bridge, tool, raw, None).await;
    };
    if let Some(message) = super::permission::call_time_denial(Some(id)) {
        // The call's state is taken all the same (`resolvedHostByToolUseId`).
        let _ = super::permission::call_options(Some(id));
        super::permission::after_call(Some(id));
        return error_result(message, None);
    }
    let options = super::permission::call_options(Some(id));
    let session = bridge.for_session(options.session_scope.as_deref().unwrap_or_default());
    let result = call(&session, tool, &without_host_only_args(raw), Some(&options)).await;
    super::permission::after_call(Some(id));
    result
}

fn elided(value: &Value) -> String {
    fn walk(value: &Value) -> Value {
        match value {
            Value::String(text) if text.chars().count() > 256 => Value::String(format!("<{} chars elided>", text.encode_utf16().count())),
            Value::Array(items) => Value::Array(items.iter().map(walk).collect()),
            Value::Object(object) => Value::Object(object.iter().map(|(key, value)| (key.clone(), walk(value))).collect()),
            other => other.clone(),
        }
    }
    walk(value).to_string()
}

static OUT: LazyLock<Mutex<std::io::Stdout>> = LazyLock::new(|| Mutex::new(std::io::stdout()));
static IN_PROCESS: AtomicBool = AtomicBool::new(false);

fn send(bridge: &Bridge, message: Value) {
    if let Some(sink) = &bridge.responses {
        let _ = sink.send(message);
        return;
    }
    let mut out = OUT.lock().unwrap_or_else(|error| error.into_inner());
    let _ = writeln!(out, "{message}");
    let _ = out.flush();
}

pub fn forward_notification(bridge: &Bridge, message: &Value) {
    let method = message.get("method").and_then(Value::as_str).unwrap_or("");
    log("INFO", &format!("[{SERVER}] Forwarding MCP notification: {}", bridge::js_quote(method)));
    let mut notification = json!({"method": method, "jsonrpc": "2.0"});
    if let Some(params) = message.get("params").filter(|params| !params.is_null()) {
        notification["params"] = params.clone();
    }
    send(bridge, notification);
}

fn reply(bridge: &Bridge, id: &Value, result: Result<Value, (i64, String)>) {
    let message = match result {
        Ok(result) => json!({"result": result, "jsonrpc": "2.0", "id": id}),
        Err((code, message)) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}),
    };
    send(bridge, message);
}

fn handle(bridge: &Arc<Bridge>, message: Value) {
    let Some(object) = message.as_object() else { return };
    let Some(method) = object.get("method").and_then(Value::as_str).map(str::to_string) else { return };
    let Some(id) = object.get("id").cloned() else { return };
    let params = object.get("params").cloned().unwrap_or(Value::Null);
    match method.as_str() {
        "initialize" => {
            let asked = params.get("protocolVersion").and_then(Value::as_str).unwrap_or("");
            let version = if SUPPORTED_PROTOCOLS.contains(&asked) { asked } else { LATEST_PROTOCOL };
            reply(
                bridge,
                &id,
                Ok(json!({
                    "protocolVersion": version,
                    "capabilities": {"tools": {"listChanged": true}, "logging": {}},
                    "serverInfo": {"name": SERVER, "version": "1.0.0"},
                })),
            );
        }
        "ping" | "logging/setLevel" => reply(bridge, &id, Ok(Value::Object(Map::new()))),
        "tools/list" => reply(bridge, &id, Ok(json!({"tools": listed_tools()}))),
        "tools/call" => {
            let bridge = bridge.clone();
            tokio::spawn(async move {
                let tool = params.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                let args = params.get("arguments").filter(|args| !args.is_null()).cloned().unwrap_or_else(|| json!({}));
                let result = if bridge.responses.is_some() {
                    session_call(&bridge, &tool, &args, &params).await
                } else {
                    call(&bridge, &tool, &args, None).await
                };
                reply(&bridge, &id, Ok(result));
            });
        }
        _ => reply(bridge, &id, Err((-32601, "Method not found".into()))),
    }
}

fn permission_mode(value: Option<String>) -> Option<String> {
    match value.filter(|mode| !mode.is_empty()) {
        Some(mode) if matches!(mode.as_str(), "ask" | "skip_all_permission_checks" | "follow_a_plan") => Some(mode),
        Some(mode) => {
            log("WARN", &format!("Invalid CLAUDE_CHROME_PERMISSION_MODE \"{mode}\". Valid values: ask, skip_all_permission_checks, follow_a_plan"));
            None
        }
        None => None,
    }
}

fn paired_device(value: Option<String>) -> Option<String> {
    match value.filter(|id| !id.is_empty()) {
        Some(id) if valid_device_env(&id) => Some(id),
        Some(_) => {
            log("WARN", "Ignoring CLAUDE_CHROME_PAIRED_DEVICE_ID: not a browser extension device id");
            None
        }
        None => None,
    }
}

pub fn start_in_process(env: &BTreeMap<String, String>, responses: mpsc::UnboundedSender<Value>) -> mpsc::UnboundedSender<Value> {
    IN_PROCESS.store(true, Ordering::Relaxed);
    let read = |name: &str| env.get(name).cloned().or_else(|| crate::runtime_env::var(name).ok());
    let permission_mode = permission_mode(read("CLAUDE_CHROME_PERMISSION_MODE"));
    let paired = paired_device(read("CLAUDE_CHROME_PAIRED_DEVICE_ID"));
    log("INFO", &format!("Bridge URL: {}", bridge::bridge_url()));
    let bridge = Bridge::with_transport(permission_mode, paired, Some(responses), read("CLAUDE_CHROME_TAB_GROUP_KEY"));
    super::permission::bind(bridge.clone());
    super::tab_group::register();
    let (writes, mut incoming) = mpsc::unbounded_channel::<Value>();
    tokio::spawn(async move {
        while let Some(message) = incoming.recv().await {
            handle(&bridge, message);
        }
    });
    writes
}

pub async fn run() -> i32 {
    let policy = match policy_shortcut() {
        Some(policy) => policy,
        None => match super::access_token() {
            None => Policy::Unverified("no_oauth_token"),
            Some(token) => policy_for(&token, POLICY_TIMEOUT_MS).await,
        },
    };
    match policy {
        Policy::Denied => {
            eprintln!("{ORG_DENIED}");
            return 1;
        }
        Policy::Unverified(reason) => log("WARN", &format!("[Claude in Chrome] {}", unverified_text(reason))),
        Policy::Verified => {}
    }
    let permission_mode = permission_mode(crate::runtime_env::var("CLAUDE_CHROME_PERMISSION_MODE").ok());
    let paired = paired_device(crate::runtime_env::var("CLAUDE_CHROME_PAIRED_DEVICE_ID").ok());
    log("INFO", &format!("Bridge URL: {}", bridge::bridge_url()));
    let bridge = Bridge::new(permission_mode, paired);
    log("DEBUG", "[Claude in Chrome] Starting MCP server");
    log("DEBUG", "[Claude in Chrome] MCP server started");
    let mut lines = tokio::io::BufReader::new(tokio::io::stdin()).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(message) = serde_json::from_str::<Value>(line.trim_end_matches('\r')) else { continue };
        handle(&bridge, message);
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn stalled_roster_is_not_an_empty_browser_list() {
        let bridge = Bridge::new(None, Some("work".into()));
        let mut frames = bridge.test_socket();
        let stalled = list_browsers(&bridge).await;
        assert_eq!(stalled["isError"], true);
        assert_eq!(stalled["content"][0]["text"], "Claude in Chrome did not answer in time");
        assert_eq!(stalled["_meta"]["toolCallFailureCause"], "relay_unreachable");
        assert!(frames.try_recv().is_ok());

        let (empty, ()) = tokio::join!(list_browsers(&bridge), async {
            let frame: Value = serde_json::from_str(&frames.recv().await.unwrap()).unwrap();
            assert_eq!(frame["type"], "list_extensions");
            bridge.on_text(r#"{"type":"extensions_list","extensions":[]}"#);
        });
        assert_eq!(empty["content"][0]["text"], "[]");
    }

    #[test]
    fn credential_files_are_not_uploaded() {
        assert_eq!(credential_upload(&json!({"paths": ["/tmp/report.pdf", "/work/app/.env"]})).as_deref(), Some("/work/app/.env"));
        assert_eq!(credential_upload(&json!({"paths": ["/home/u/.ssh/id_ed25519"]})).as_deref(), Some("/home/u/.ssh/id_ed25519"));
        assert_eq!(credential_upload(&json!({"paths": ["/tmp/report.pdf"]})), None);
        assert!(credential_refusal("/a/\"b\".env").starts_with("Cannot upload \"/a/\u{FFFD}b\u{FFFD}.env\": its name or folder"));
    }

    #[test]
    fn the_list_carries_every_tool_and_the_browser_note() {
        let listed = listed_tools();
        assert_eq!(listed.len(), 20);
        let browsers = listed.iter().find(|tool| tool["name"] == "list_connected_browsers").unwrap();
        assert!(browsers["description"].as_str().unwrap().ends_with("Never pick one yourself."));
    }

    #[test]
    fn save_flags_come_off_the_arguments() {
        let (args, save) = strip_save("computer", &json!({"action": "screenshot", "save_to_disk": true, "tabId": 1}));
        assert!(save);
        assert_eq!(args, json!({"action": "screenshot", "tabId": 1}));
        let (_, save) = strip_save("read_page", &json!({"save_to_disk": true}));
        assert!(!save);
    }

    #[test]
    fn answers_take_the_mcp_shape() {
        assert_eq!(shape(&json!({})), json!({"content": [{"type": "text", "text": "Tool execution completed"}]}));
        assert_eq!(
            shape(&json!({"result": {"content": "done"}})),
            json!({"content": [{"type": "text", "text": "done"}], "isError": false})
        );
    }
}
