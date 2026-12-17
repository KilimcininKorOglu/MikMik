use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::bridge::{Bridge, CallOptions};
use crate::permissions::{Denial, Mode, PermissionPolicy};

pub const PREFIX: &str = "mcp__claude-in-chrome__";
pub const DOMAIN_TOOL: &str = "ClaudeInChromeDomain";
pub const ASK_MESSAGE: &str = "Claude in Chrome requires permission.";
const NON_WEB: &str = "Can't interact with browser-internal or unparseable URLs. Navigate to a web page first.";
const TAB_UNRESOLVED: &str = "Couldn't determine which page this action targets. Re-read tabs_context_mcp and try again.";
const TAB_LOOKUP_MS: u64 = 5_000;
const TAB_RETRY_MS: u64 = 2_500;
const MAP_CAP: usize = 200;

fn log(level: &str, message: &str) {
    crate::skills::debug_log_at(level, message);
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0 && !n.is_nan()),
        Some(_) => true,
    }
}

const HOST_TOOLS: [&str; 9] = [
    "tabs_context_mcp",
    "tabs_create_mcp",
    "tabs_close_mcp",
    "shortcuts_list",
    "shortcuts_execute",
    "resize_window",
    "switch_browser",
    "list_connected_browsers",
    "gif_creator",
];

fn host_tool(name: &str) -> bool {
    HOST_TOOLS.contains(&name)
}

fn reads_only(name: &str, input: &Value) -> bool {
    match name {
        "list_connected_browsers" | "resize_window" | "shortcuts_list" | "switch_browser" | "tabs_close_mcp" => true,
        "read_console_messages" | "read_network_requests" => !truthy(input.get("clear")),
        "tabs_context_mcp" => !truthy(input.get("createIfEmpty")),
        _ => false,
    }
}

fn tool_verb(name: &str) -> Option<&'static str> {
    Some(match name {
        "navigate" => "navigate",
        "read_page" => "read the page",
        "get_page_text" => "extract page text",
        "find" => "find an element",
        "form_input" => "fill in a form field",
        "javascript_tool" => "run JavaScript",
        "read_console_messages" => "read console messages",
        "read_network_requests" => "read network requests",
        "upload_image" => "upload an image",
        "file_upload" => "upload a file",
        "select_browser" => "select a browser",
        "gif_creator" => "record a GIF of the page",
        "shortcuts_execute" => "run a saved browser shortcut",
        "tabs_create_mcp" => "open a new browser tab",
        _ => return None,
    })
}

fn action_verb(action: &str) -> Option<&'static str> {
    Some(match action {
        "screenshot" => "take a screenshot",
        "left_click" => "click",
        "right_click" => "right-click",
        "middle_click" => "middle-click",
        "double_click" => "double-click",
        "triple_click" => "triple-click",
        "type" => "type text",
        "key" => "press keys",
        "hold_key" => "hold a key",
        "scroll" => "scroll",
        "scroll_to" => "scroll to an element",
        "left_click_drag" => "drag",
        "zoom" => "zoom in",
        "hover" => "hover",
        "mouse_move" => "move the mouse",
        "left_mouse_down" => "press the mouse button",
        "left_mouse_up" => "release the mouse button",
        "cursor_position" => "read the cursor position",
        "wait" => "wait",
        _ => return None,
    })
}

fn join_verbs(verbs: &[String]) -> String {
    let mut shown: Vec<String> = verbs.iter().take(4).cloned().collect();
    let rest = verbs.len() - shown.len();
    if rest > 0 {
        shown.push(format!("{rest} more"));
    }
    match shown.len() {
        1 => shown[0].clone(),
        2 => format!("{} and {}", shown[0], shown[1]),
        _ => {
            let last = shown.pop().unwrap_or_default();
            format!("{}, and {last}", shown.join(", "))
        }
    }
}

fn batch_items(input: &Value) -> Option<Vec<(&str, Value)>> {
    let actions = input.get("actions")?.as_array()?;
    Some(
        actions
            .iter()
            .filter(|action| action.is_object())
            .filter_map(|action| {
                let name = action.get("name")?.as_str()?;
                let input = action.get("input").filter(|input| input.is_object()).cloned().unwrap_or_else(|| json!({}));
                Some((name, input))
            })
            .collect(),
    )
}

fn batch_verbs(input: &Value) -> Vec<String> {
    let mut verbs: Vec<String> = Vec::new();
    for (name, input) in batch_items(input).unwrap_or_default() {
        if name == "browser_batch" || (host_tool(name) && reads_only(name, &input)) {
            continue;
        }
        let verb = verb_phrase(name, &input);
        if !verbs.contains(&verb) {
            verbs.push(verb);
        }
    }
    verbs
}

pub fn verb_phrase(tool: &str, input: &Value) -> String {
    let name = tool.strip_prefix(PREFIX).unwrap_or(tool);
    match name {
        "computer" => input
            .get("action")
            .and_then(Value::as_str)
            .and_then(action_verb)
            .unwrap_or("use the browser")
            .to_string(),
        "browser_batch" => {
            let verbs = batch_verbs(input);
            if verbs.is_empty() {
                "use the browser".into()
            } else {
                join_verbs(&verbs)
            }
        }
        "tabs_context_mcp" if truthy(input.get("createIfEmpty")) => "create a browser window and read your tabs".into(),
        "tabs_context_mcp" => "read your browser tabs".into(),
        other => tool_verb(other).unwrap_or("use the browser").to_string(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub host: String,
    pub url: String,
}

fn url_host(url: &reqwest::Url) -> Option<String> {
    let host = url.host_str()?;
    if host.is_empty() {
        return None;
    }
    Some(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    })
}

fn default_ignorable(c: char) -> bool {
    matches!(c as u32,
        0x00AD | 0x034F | 0x061C | 0x115F..=0x1160 | 0x17B4..=0x17B5 | 0x180B..=0x180F
        | 0x200B..=0x200F | 0x202A..=0x202E | 0x2060..=0x206F | 0x3164 | 0xFE00..=0xFE0F
        | 0xFEFF | 0xFFA0 | 0xFFF0..=0xFFF8 | 0x1BCA0..=0x1BCA3 | 0x1D173..=0x1D17A
        | 0xE0000..=0xE0FFF)
}

fn bare_host_port(text: &str) -> bool {
    let Some(colon) = text.find(':') else { return false };
    let (host, rest) = (&text[..colon], &text[colon + 1..]);
    let host_ok = host.eq_ignore_ascii_case("localhost")
        || host.split_once('.').is_some_and(|(label, tail)| {
            !label.is_empty()
                && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
                && !tail.is_empty()
                && tail.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
        });
    let digits = rest.chars().take_while(char::is_ascii_digit).count();
    host_ok && digits > 0 && rest[digits..].chars().next().is_none_or(|c| matches!(c, '/' | '?' | '#'))
}

fn scheme_only(text: &str) -> bool {
    let head: String = text.chars().take_while(|c| !matches!(c, '/' | '\\' | '?' | '#')).collect();
    head.char_indices().filter(|(_, c)| *c == ':').any(|(at, _)| {
        text[at + 1..].chars().next().is_none_or(|c| matches!(c, '/' | '\\' | '?' | '#'))
    })
}

fn scheme_word(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    ["https", "http", "wss", "ws", "ftp", "file"].iter().any(|scheme| {
        lower.strip_prefix(scheme).is_some_and(|rest| {
            let rest = rest.trim_start_matches('.');
            rest.chars().next().is_none_or(|c| matches!(c, '\\' | '?' | '#'))
        })
    })
}

pub fn web_target(raw: &str) -> Option<Target> {
    let stripped: String = raw.chars().filter(|c| !matches!(c, '\t' | '\n' | '\r')).collect();
    let text = stripped.trim_matches(|c: char| c <= '\u{20}');
    let mut parsed = match reqwest::Url::parse(text) {
        Ok(url) if matches!(url.scheme(), "http" | "https") => Some(url),
        Ok(_) => {
            if !bare_host_port(text) {
                return None;
            }
            None
        }
        Err(_) => None,
    };
    if parsed.is_none() {
        if scheme_only(text) {
            return None;
        }
        parsed = Some(reqwest::Url::parse(&format!("https://{text}")).ok()?);
        let visible: String = text.chars().filter(|c| !default_ignorable(*c)).collect();
        if scheme_word(&visible) {
            return None;
        }
    }
    let url = parsed?;
    let host = url_host(&url)?;
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    Some(Target { host, url: url.as_str().to_string() })
}

fn host_with_port(target: &Target) -> String {
    match reqwest::Url::parse(&target.url) {
        Ok(url) if url.scheme() == "http" && url.port().is_none() => format!("{}:80", target.host),
        _ => target.host.clone(),
    }
}

fn without_port(host: &str) -> &str {
    if host.starts_with('[') {
        return match host.find(']') {
            Some(end) => &host[..=end],
            None => host,
        };
    }
    match host.rfind(':') {
        Some(at) => &host[..at],
        None => host,
    }
}

fn ascii_punctuation(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\u{3002}' | '\u{FF0E}' | '\u{FF61}' => '.',
            '\u{FF1A}' | '\u{FE55}' | '\u{FE13}' => ':',
            other => other,
        })
        .collect()
}

fn domain_to_ascii(host: &str) -> String {
    if host.chars().any(|c| (c as u32) <= 0x20 || matches!(c, '\u{7f}' | '#' | '%' | '/' | '<' | '>' | '?' | '@' | '\\' | '^' | '|')) {
        return String::new();
    }
    reqwest::Url::parse(&format!("http://{host}/")).ok().and_then(|url| url.host_str().map(str::to_string)).unwrap_or_default()
}

pub fn normalize_host(host: &str) -> String {
    static TRAILING_DOTS: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"\.+($|:)").unwrap());
    static DOTTED_QUAD: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"^(0|[1-9]\d{0,2})(\.(0|[1-9]\d{0,2})){3}$").unwrap());
    let text = ascii_punctuation(host).to_lowercase();
    let text = TRAILING_DOTS.replace(&text, "$1").into_owned();
    let name = without_port(&text).to_string();
    let port = &text[name.len()..];
    let ascii = match domain_to_ascii(&name) {
        ascii if ascii.is_empty() => name,
        ascii if DOTTED_QUAD.is_match(&ascii) && ascii != name.trim_end_matches('.') => name.trim_end_matches('.').to_string(),
        ascii => ascii,
    };
    let joined = format!("{}{port}", ascii.trim_end_matches('.'));
    match joined.get(..4) {
        Some(prefix) if prefix.eq_ignore_ascii_case("www.") => joined[4..].to_string(),
        _ => joined,
    }
}

fn history_move(url: &str) -> bool {
    matches!(url.trim().to_lowercase().as_str(), "back" | "forward")
}

#[derive(Debug, Default, Clone)]
pub struct SiteRules {
    pub allowed: HashSet<String>,
    pub denied: HashSet<String>,
    pub allowed_raw: Vec<String>,
    pub source_of: HashMap<String, &'static str>,
}

fn rule_site(raw: &str) -> Option<&str> {
    let inner = raw.strip_prefix(DOMAIN_TOOL)?.strip_prefix('(')?.strip_suffix(')')?;
    (!inner.is_empty() && !inner.contains(')')).then_some(inner)
}

fn listed(set: &HashSet<String>, host: &str) -> bool {
    set.contains(host) || set.contains(without_port(host))
}

impl SiteRules {
    fn of(view: &View) -> SiteRules {
        let mut rules = SiteRules::default();
        for (raw, source) in &view.deny {
            if let Some(site) = rule_site(raw) {
                let host = normalize_host(site);
                if rules.denied.insert(host.clone()) {
                    rules.source_of.insert(host, source);
                }
            }
        }
        for (raw, source) in &view.allow {
            if let Some(site) = rule_site(raw) {
                let host = normalize_host(site);
                if listed(&rules.denied, &host) || rules.allowed.contains(&host) {
                    continue;
                }
                rules.allowed.insert(host.clone());
                rules.source_of.insert(host, source);
                rules.allowed_raw.push(site.to_string());
            }
        }
        rules
    }

    fn source(&self, host: &str) -> &'static str {
        self.source_of.get(host).or_else(|| self.source_of.get(without_port(host))).copied().unwrap_or("session")
    }

    fn denial(&self, host: &str) -> Option<Denial> {
        let normalized = normalize_host(host);
        listed(&self.denied, &normalized).then(|| {
            let source = self.source(&normalized);
            Denial {
                message: format!("Claude in Chrome is denied on {host}."),
                code: crate::permissions::rule_code(source),
                kind: "permission-rule",
                reason_type: Some("rule"),
                reason: None,
                transcript_reason_type: Some("rule"),
                stream_reason_type: Some("rule"),
                hook_source: None,
            }
        })
    }
}

#[derive(Debug, Clone)]
pub struct View {
    pub mode: Mode,
    pub allow: Vec<(String, &'static str)>,
    pub deny: Vec<(String, &'static str)>,
    pub model: String,
}

impl View {
    pub fn of(policy: &PermissionPolicy) -> View {
        let rules = |list: &[crate::permissions::Rule]| list.iter().map(|rule| (rule.raw.clone(), rule.source)).collect();
        View { mode: policy.mode, allow: rules(&policy.allow), deny: rules(&policy.deny), model: policy.model.clone() }
    }

    fn whole_tool_allowed(&self, tool: &str) -> bool {
        let server = PREFIX.trim_end_matches('_');
        let every = format!("{PREFIX}*");
        self.allow.iter().any(|(raw, _)| {
            let raw = raw.strip_suffix("(*)").or_else(|| raw.strip_suffix("()")).unwrap_or(raw);
            raw == tool || raw == server || raw == every
        })
    }

    fn effective_mode(&self, floor: bool) -> Mode {
        if matches!(self.mode, Mode::BypassPermissions | Mode::Auto) && floor && !self.floor_lifted() {
            return if can_classify(&self.model) { Mode::Auto } else { Mode::Default };
        }
        self.mode
    }

    fn floor_lifted(&self) -> bool {
        self.mode == Mode::BypassPermissions && super::dangerous::lifts()
    }
}

pub fn classifier_floor() -> bool {
    if let Some(flag) = super::tri_bool(crate::runtime_env::var("CLAUDE_CHROME_CLASSIFIER_FLOOR").ok().as_deref()) {
        return flag;
    }
    if crate::env_registry::env_bool("CLAUDE_CODE_REMOTE") {
        return crate::config::growthbook_safe_gate("tengu_cowork_chrome_automode_default", true);
    }
    matches!(crate::config::growthbook_feature("tengu_cowork_chrome_automode_default"), Some(Value::Bool(true)))
}

fn navigation_classifier() -> bool {
    crate::config::growthbook_feature("tengu_auto_mode_config").and_then(|config| config.get("chromeNavigation").cloned())
        == Some(Value::Bool(true))
}

fn can_classify(model: &str) -> bool {
    crate::tui::auto_gate::closed_reason(model).is_none()
}

pub fn governs(tool: &str) -> bool {
    tool.starts_with(PREFIX)
        && crate::mcp::server_config(super::SERVER_NAME)
            .is_some_and(|config| config.kind.as_deref().or(config.transport.as_deref()).is_none_or(|kind| kind.eq_ignore_ascii_case("stdio")))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AskReason {
    Other(String),
    CrossSite,
}

#[derive(Debug, Clone)]
pub struct Prompt {
    pub verb: String,
    pub chrome: Option<Target>,
    pub domain_allowed: bool,
    pub classifier_unavailable: bool,
    pub reason: AskReason,
}

#[derive(Debug, Clone)]
pub enum Check {
    Allow(Option<&'static str>),
    Deny(Denial),
    Ask(Prompt),
    Passthrough,
}

fn safety_denial(message: &str, reason: String) -> Check {
    Check::Deny(Denial {
        message: message.to_string(),
        code: "safetyCheck",
        kind: "user-rejected",
        reason_type: Some("safetyCheck"),
        reason: Some(reason),
        transcript_reason_type: Some("safetyCheck"),
        stream_reason_type: Some("safetyCheck"),
        hook_source: None,
    })
}

const UNJUDGEABLE: &str = "Can't run this Claude in Chrome action: its input couldn't be safely checked.";
const BATCH_UPLOAD: &str = "file_upload cannot run inside browser_batch in this session, and nothing in this call ran. If file_upload is among your tools, call it on its own.";

fn unjudgeable(name: &str, input: &Value) -> Option<Check> {
    let refuse = |what: &str| Some(safety_denial(UNJUDGEABLE, format!("Claude in Chrome: {what}")));
    match name {
        "navigate" if !input.get("url").is_some_and(Value::is_string) => refuse("navigate url is not a string"),
        "browser_batch" => {
            let actions = match input.get("actions") {
                None => return None,
                Some(Value::Array(actions)) => actions,
                Some(_) => return refuse("batch actions is not an array"),
            };
            for action in actions {
                let Some(step) = action.as_object().and_then(|step| step.get("name")).and_then(Value::as_str) else {
                    return refuse("unreadable batch item");
                };
                if step == "browser_batch" {
                    return refuse("nested batch");
                }
                if !super::server::serves(step) {
                    return refuse("unrecognized batch item name");
                }
                if step == "file_upload" {
                    return Some(safety_denial(BATCH_UPLOAD, "Claude in Chrome: a file_upload that cannot be served".into()));
                }
                if step == "navigate" && !action.get("input").and_then(Value::as_object).is_some_and(|step| step.get("url").is_some_and(Value::is_string)) {
                    return refuse("batch navigate url is not a string");
                }
            }
            None
        }
        _ => None,
    }
}

fn classifier_denial(code: &str) -> &'static str {
    match code {
        "tab_missing" => "Couldn't determine which page this action targets. Pass the tabId from tabs_context_mcp and try again.",
        "batch_multiple_tabs" => "Claude in Chrome: a browser_batch must act on one tab. Pass the same tabId on every action.",
        "batch_after_navigate" => "Claude in Chrome: a browser_batch cannot act on a page after navigating to it. Issue the navigate on its own, then batch the actions on the loaded page.",
        "batch_browser_switch" => "Claude in Chrome: switch browsers in its own call, not inside a browser_batch.",
        _ => "Claude in Chrome: a browser_batch action must be {name, input} and cannot nest another browser_batch.",
    }
}

enum TabPlan {
    Deny(&'static str),
    None,
    Tab(i64),
}

fn tab_plan(name: &str, input: &Value) -> TabPlan {
    const NO_TAB: [&str; 6] = ["tabs_context_mcp", "tabs_create_mcp", "tabs_close_mcp", "resize_window", "shortcuts_list", "list_connected_browsers"];
    let mut steps: Vec<(String, Value)> = Vec::new();
    if name == "browser_batch" {
        let Some(actions) = input.get("actions").and_then(Value::as_array) else { return TabPlan::Deny("batch_malformed_item") };
        for action in actions {
            let Some(step) = action.as_object() else { return TabPlan::Deny("batch_malformed_item") };
            let Some(step_name) = step.get("name").and_then(Value::as_str).filter(|name| *name != "browser_batch") else {
                return TabPlan::Deny("batch_malformed_item");
            };
            let step_input = step.get("input").filter(|input| input.is_object()).cloned().unwrap_or_else(|| json!({}));
            steps.push((step_name.to_string(), step_input));
        }
    } else {
        steps.push((name.to_string(), input.clone()));
    }
    let mut tabs: Vec<i64> = Vec::new();
    let mut navigated = false;
    let count = steps.len();
    for (step, step_input) in &steps {
        if step == "navigate" {
            navigated = true;
            continue;
        }
        if matches!(step.as_str(), "switch_browser" | "select_browser") {
            if count > 1 {
                return TabPlan::Deny("batch_browser_switch");
            }
            continue;
        }
        if NO_TAB.contains(&step.as_str()) {
            continue;
        }
        if navigated {
            return TabPlan::Deny("batch_after_navigate");
        }
        let Some(tab) = step_input.get("tabId").filter(|tab| tab.is_number()).and_then(Value::as_f64) else {
            return TabPlan::Deny("tab_missing");
        };
        if !tabs.contains(&(tab as i64)) {
            tabs.push(tab as i64);
        }
    }
    match tabs.len() {
        0 => TabPlan::None,
        1 => TabPlan::Tab(tabs[0]),
        _ => TabPlan::Deny("batch_multiple_tabs"),
    }
}

fn batch_target(input: &Value) -> Option<(String, Value)> {
    for (name, step) in batch_items(input)? {
        if host_tool(name) && reads_only(name, &step) {
            continue;
        }
        let url = step.get("url").and_then(Value::as_str);
        if name == "navigate" && url.is_some_and(history_move) {
            continue;
        }
        if (name == "navigate" && url.is_some()) || step.get("tabId").is_some_and(Value::is_number) {
            return Some((name.to_string(), step));
        }
    }
    None
}

fn batch_hosts(input: &Value) -> Result<Vec<String>, ()> {
    let mut hosts = Vec::new();
    let Some(actions) = input.get("actions").and_then(Value::as_array) else { return Ok(hosts) };
    for action in actions.iter().filter(|action| action.is_object()) {
        let step = action.get("input").filter(|input| input.is_object()).cloned().unwrap_or_else(|| json!({}));
        if action.get("name").and_then(Value::as_str) == Some("browser_batch") {
            hosts.extend(batch_hosts(&step)?);
            continue;
        }
        if action.get("name").and_then(Value::as_str) != Some("navigate") {
            continue;
        }
        let Some(url) = step.get("url").and_then(Value::as_str) else { continue };
        if history_move(url) {
            continue;
        }
        let target = web_target(url).ok_or(())?;
        hosts.push(target.host.clone());
        hosts.push(host_with_port(&target));
    }
    Ok(hosts)
}

fn batch_changes(input: &Value) -> bool {
    let Some(actions) = input.get("actions").and_then(Value::as_array) else { return false };
    actions.iter().any(|action| {
        let Some(name) = action.get("name").and_then(Value::as_str).filter(|_| action.is_object()) else { return true };
        let step = action.get("input").filter(|input| input.is_object()).cloned().unwrap_or_else(|| json!({}));
        name == "browser_batch" || (host_tool(name) && !reads_only(name, &step))
    })
}

#[derive(Debug, Clone, Default)]
struct Lookups {
    tabs: HashMap<i64, Result<String, String>>,
    no_browser: Option<String>,
    bound: bool,
    floor: bool,
    navigation: bool,
}

impl Lookups {
    fn gated() -> Lookups {
        Lookups { floor: classifier_floor(), navigation: navigation_classifier(), ..Lookups::default() }
    }
}

fn other_site(from: &str, to: &str) -> bool {
    let origin = |raw: &str| {
        let url = reqwest::Url::parse(raw).ok()?;
        let host = url_host(&url)?;
        Some(format!("{}://{}", url.scheme(), normalize_host(&host)))
    };
    match (origin(from), origin(to)) {
        (Some(from), Some(to)) => from != to,
        _ => true,
    }
}

#[derive(Default)]
struct Calls {
    hosts: HashMap<String, Target>,
    urls: HashMap<String, String>,
    views: HashMap<String, View>,
    last_tab_url: HashMap<String, String>,
    prepared: HashMap<String, Check>,
    scopes: HashMap<String, String>,
}

static CALLS: LazyLock<Mutex<Calls>> = LazyLock::new(|| Mutex::new(Calls::default()));

fn calls() -> std::sync::MutexGuard<'static, Calls> {
    CALLS.lock().unwrap_or_else(|error| error.into_inner())
}

fn key(tool: &str, input: &Value) -> String {
    format!("{tool}\u{0}{input}")
}

fn capped<V>(map: &mut HashMap<String, V>, id: &str, value: V) {
    if map.len() >= MAP_CAP {
        map.clear();
    }
    map.insert(id.to_string(), value);
}

fn decide(view: &View, tool: &str, input: &Value, id: Option<&str>, scope: &str, lookups: &Lookups) -> Check {
    let name = tool.strip_prefix(PREFIX).unwrap_or(tool);
    if let Some(refused) = unjudgeable(name, input) {
        return refused;
    }
    let host_call = host_tool(name);
    if host_call && reads_only(name, input) {
        return Check::Allow(None);
    }
    let changes = (host_call && !reads_only(name, input)) || (name == "browser_batch" && batch_changes(input));
    if name == "navigate" && input.get("url").and_then(Value::as_str).is_some_and(history_move) {
        return Check::Allow(None);
    }
    let acted = if name == "browser_batch" { batch_target(input) } else { Some((name.to_string(), input.clone())) };
    let mut target: Option<Target> = None;
    if let Some((acted_name, acted_input)) = &acted {
        if let (true, Some(url)) = (acted_name == "navigate", acted_input.get("url").and_then(Value::as_str)) {
            match web_target(url) {
                Some(page) => target = Some(page),
                None => return safety_denial(NON_WEB, "Claude in Chrome: non-web or unparseable URL".into()),
            }
        } else if let Some(tab) = acted_input.get("tabId").filter(|tab| tab.is_number()).and_then(Value::as_f64) {
            match lookups.tabs.get(&(tab as i64)) {
                Some(Ok(url)) => match web_target(url) {
                    Some(page) => target = Some(page),
                    None => return safety_denial(NON_WEB, "Claude in Chrome: non-web or unparseable tab URL".into()),
                },
                Some(Err(reason)) if reason == "relay_unreachable" => {
                    return safety_denial(super::server::ANTHROPIC_SIDE, "Claude in Chrome: tab URL unresolved".into());
                }
                _ => return safety_denial(TAB_UNRESOLVED, "Claude in Chrome: tab URL unresolved".into()),
            }
        }
    }
    let floor = lookups.floor;
    let mode = view.effective_mode(floor);
    let bypass = mode == Mode::BypassPermissions;
    let classify = lookups.navigation && !bypass && (floor || mode == Mode::Auto);
    let mut navigation: Option<(String, String)> = None;
    let mut resolved_url: Option<String> = None;
    if classify {
        match tab_plan(name, input) {
            TabPlan::Deny(code) => return safety_denial(classifier_denial(code), format!("Claude in Chrome: {code}")),
            TabPlan::Tab(tab) => {
                let same = target.as_ref().filter(|_| {
                    acted.as_ref().is_some_and(|(acted_name, acted_input)| {
                        acted_name != "navigate" && acted_input.get("tabId").and_then(Value::as_f64) == Some(tab as f64)
                    })
                });
                let page = match same {
                    Some(page) => Some(page.url.clone()),
                    None => lookups.tabs.get(&tab).and_then(|found| found.as_ref().ok()).cloned(),
                };
                let Some(page) = page.and_then(|url| web_target(&url)) else {
                    return safety_denial(TAB_UNRESOLVED, "Claude in Chrome: tab URL unresolved".into());
                };
                navigation = calls().last_tab_url.get(scope).filter(|from| other_site(from, &page.url)).map(|from| (from.clone(), page.url.clone()));
                if !(changes && view.mode == Mode::Plan) {
                    resolved_url = Some(page.url);
                }
            }
            TabPlan::None => {}
        }
    }
    if let Some(id) = id {
        let mut calls = calls();
        match resolved_url {
            Some(url) => capped(&mut calls.urls, id, url),
            None => {
                calls.urls.remove(id);
            }
        }
    }
    let batch = if name == "browser_batch" {
        match batch_hosts(input) {
            Ok(hosts) => hosts,
            Err(()) => return safety_denial(NON_WEB, "Claude in Chrome: non-web or unparseable URL".into()),
        }
    } else {
        Vec::new()
    };
    let rules = SiteRules::of(view);
    let hosts = target.iter().flat_map(|page| [page.host.clone(), host_with_port(page)]).chain(batch);
    for host in hosts {
        if let Some(denial) = rules.denial(&host) {
            return Check::Deny(denial);
        }
    }
    let mut domain_allowed = false;
    if let Some(page) = &target {
        let host = normalize_host(&page.host);
        domain_allowed = rules.allowed.contains(&host);
        let source = domain_allowed.then(|| rules.source(&host));
        if domain_allowed && navigation.is_none() && !floor && !changes {
            if let Some(id) = id {
                capped(&mut calls().hosts, id, page.clone());
            }
            return Check::Allow(source);
        }
        if let Some(id) = id.filter(|_| domain_allowed || floor || !view.whole_tool_allowed(tool)) {
            capped(&mut calls().hosts, id, page.clone());
        }
    }
    if let Some(text) = &lookups.no_browser {
        if id.is_some() && lookups.bound && !bypass && !(!floor && view.whole_tool_allowed(tool)) {
            return Check::Deny(Denial {
                message: text.clone(),
                code: "unknown",
                kind: "user-rejected",
                reason_type: Some("other"),
                reason: Some("Claude in Chrome: no browser connected".into()),
                transcript_reason_type: Some("other"),
                stream_reason_type: Some("other"),
                hook_source: None,
            });
        }
    }
    if changes && view.mode == Mode::Plan {
        return Check::Passthrough;
    }
    let reason = if navigation.is_some() {
        AskReason::CrossSite
    } else {
        AskReason::Other(match &target {
            Some(page) => format!("Claude in Chrome action on {}", page.host),
            None => "Claude in Chrome action".into(),
        })
    };
    let classifier_unavailable = domain_allowed && floor && !can_classify(&view.model);
    Check::Ask(Prompt { verb: verb_phrase(name, input), chrome: target, domain_allowed, classifier_unavailable, reason })
}

pub fn session_rule(prompt: &Prompt, tool: &str) -> String {
    match &prompt.chrome {
        Some(page) => format!("{DOMAIN_TOOL}({})", page.host),
        None => tool.to_string(),
    }
}

pub fn check(policy: &PermissionPolicy, tool: &str, input: &Value) -> Check {
    if let Some(prepared) = calls().prepared.get(&key(tool, input)).cloned() {
        return prepared;
    }
    decide(&View::of(policy), tool, input, None, "", &Lookups::gated())
}

pub fn prompt_for(tool: &str, input: &Value) -> Option<Prompt> {
    match calls().prepared.get(&key(tool, input)) {
        Some(Check::Ask(prompt)) => Some(prompt.clone()),
        _ => None,
    }
}

static BINDING: LazyLock<Mutex<Option<Arc<Bridge>>>> = LazyLock::new(|| Mutex::new(None));

pub fn bind(bridge: Arc<Bridge>) {
    *BINDING.lock().unwrap_or_else(|error| error.into_inner()) = Some(bridge);
}

pub(crate) fn binding() -> Option<Arc<Bridge>> {
    BINDING.lock().unwrap_or_else(|error| error.into_inner()).clone()
}

async fn tab_list(bridge: &Arc<Bridge>, scope: &str, cap_ms: u64, sent: Option<tokio::sync::oneshot::Sender<()>>) -> Result<Vec<Value>, String> {
    let started = std::sync::OnceLock::<bool>::new();
    let lookup = async {
        if !bridge.ensure_connected().await {
            return Err("not_connected".to_string());
        }
        let selected = bridge.has_active_selection();
        let _ = started.set(selected);
        if selected {
            if let Some(sent) = sent {
                let _ = sent.send(());
            }
        }
        let options = CallOptions { permission_mode: Some("ask".into()), session_scope: Some(scope.to_string()), ..CallOptions::default() };
        let answer = bridge
            .call_tool("tabs_context_mcp", &json!({"createIfEmpty": false, "includePermissionState": false}), super::server::CALL_TIMEOUT_MS, &options)
            .await
            .map_err(|error| match error {
                super::bridge::CallError::Socket(_) | super::bridge::CallError::ConnectionLost => "connection_lost",
                super::bridge::CallError::RosterUnavailable => "relay_unreachable",
                super::bridge::CallError::NoExtension(_) => "no_extension",
                super::bridge::CallError::Disconnected(_) => "extension_disconnected",
                super::bridge::CallError::Timeout(..) => "call_threw",
            }
            .to_string())?;
        if answer.get("error").is_some_and(|error| !error.is_null()) {
            return Err("tool_error".into());
        }
        let text = answer
            .pointer("/result/content/0/text")
            .and_then(Value::as_str)
            .ok_or_else(|| "no_text".to_string())?;
        let parsed: Value = serde_json::from_str(text).map_err(|_| if text.contains("createIfEmpty") { "no_tab_group" } else { "not_json" }.to_string())?;
        parsed.get("availableTabs").and_then(Value::as_array).cloned().ok_or_else(|| "no_tab_list".to_string())
    };
    match tokio::time::timeout(Duration::from_millis(cap_ms), lookup).await {
        Ok(found) => found,
        Err(_) => Err(match started.get() {
            None => "connect_timeout",
            Some(_) if !bridge.has_active_selection() => "no_browser_selected_timeout",
            Some(false) => "browser_selected_late_timeout",
            Some(true) => "answer_timeout",
        }
        .into()),
    }
}

fn tab_page(tabs: Result<Vec<Value>, String>, tab: i64) -> Result<String, String> {
    let tabs = tabs?;
    match tabs.iter().find(|entry| entry.is_null() || entry.get("tabId").and_then(Value::as_f64) == Some(tab as f64)) {
        None if tabs.is_empty() => Err("empty_tab_list".into()),
        None => Err("tab_not_listed".into()),
        Some(entry) => match entry.get("url").and_then(Value::as_str) {
            None => Err("malformed_tab_list".into()),
            Some("") => Err("tab_url_empty".into()),
            Some(url) => Ok(url.to_string()),
        },
    }
}

async fn tab_url(bridge: &Arc<Bridge>, tab: i64, scope: &str) -> Result<String, String> {
    let started = Instant::now();
    let retried = std::sync::atomic::AtomicBool::new(false);
    let (sent, reached) = tokio::sync::oneshot::channel();
    let first = async { tab_page(tab_list(bridge, scope, TAB_LOOKUP_MS, Some(sent)).await, tab) };
    let retry = async {
        if reached.await.is_err() {
            std::future::pending::<()>().await;
        }
        tokio::time::sleep(Duration::from_millis(TAB_RETRY_MS)).await;
        let left = TAB_LOOKUP_MS.saturating_sub(started.elapsed().as_millis() as u64);
        if left == 0 || !bridge.is_connected() || !bridge.has_active_selection() {
            return None;
        }
        retried.store(true, std::sync::atomic::Ordering::Relaxed);
        tab_page(tab_list(bridge, scope, left, None).await, tab).ok().filter(|url| web_target(url).is_some())
    };
    tokio::pin!(first, retry);
    let found = tokio::select! {
        found = &mut first => found,
        rescued = &mut retry => match rescued {
            Some(url) => return Ok(url),
            None => first.await,
        },
    };
    match found {
        Err(failure) if failure == "answer_timeout" && retried.load(std::sync::atomic::Ordering::Relaxed) => Err("answer_timeout_after_retry".into()),
        found => found,
    }
}

async fn no_browser(bridge: &Arc<Bridge>) -> Option<String> {
    if bridge.has_active_selection() || matches!(crate::config::growthbook_feature("tengu_hushed_lantern"), Some(Value::Bool(false))) {
        return None;
    }
    bridge.persisted_device()?;
    let started = Instant::now();
    if !matches!(tokio::time::timeout(Duration::from_millis(4_000), bridge.ensure_connected()).await, Ok(true)) {
        return None;
    }
    let listed = |bridge: Arc<Bridge>| async move {
        let found = tokio::time::timeout(Duration::from_millis(1_000), bridge.query_extensions()).await;
        if !bridge.is_connected() {
            return None;
        }
        found.ok()?.ok().map(|list| !list.is_empty())
    };
    if listed(bridge.clone()).await != Some(false) {
        return None;
    }
    let left = 5_000u64.saturating_sub(started.elapsed().as_millis() as u64).saturating_sub(250).min(4_000);
    if left < 1_000 {
        return None;
    }
    if bridge.wait_for_peer(left).await {
        return None;
    }
    if listed(bridge.clone()).await != Some(false) {
        return None;
    }
    Some(super::server::disconnected_text(bridge))
}

pub async fn prepare(policy: View, tool: &str, input: &Value, id: &str, scope: &str) {
    let name = tool.strip_prefix(PREFIX).unwrap_or(tool);
    let mut lookups = Lookups::gated();
    let bridge = binding().map(|root| root.for_session(scope));
    lookups.bound = bridge.is_some();
    let read_only = host_tool(name) && reads_only(name, input);
    if let Some(bridge) = bridge.as_ref().filter(|_| !read_only) {
        let acted = if name == "browser_batch" { batch_target(input) } else { Some((name.to_string(), input.clone())) };
        let mut tabs: Vec<i64> = Vec::new();
        if let Some((acted_name, acted_input)) = &acted {
            let navigates = acted_name == "navigate" && acted_input.get("url").is_some_and(Value::is_string);
            if let Some(tab) = acted_input.get("tabId").filter(|tab| tab.is_number() && !navigates).and_then(Value::as_f64) {
                tabs.push(tab as i64);
            }
        }
        if lookups.navigation {
            if let TabPlan::Tab(tab) = tab_plan(name, input) {
                if !tabs.contains(&tab) {
                    tabs.push(tab);
                }
            }
        }
        for tab in tabs {
            let found = tab_url(bridge, tab, scope).await;
            if let Err(failure) = &found {
                log("DEBUG", &format!("[Claude in Chrome] tab lookup failed: {failure}"));
            }
            lookups.tabs.insert(tab, found);
        }
        if view_mode_prompts(&policy, lookups.floor) {
            lookups.no_browser = no_browser(bridge).await;
        }
    }
    let decided = decide(&policy, tool, input, Some(id), scope, &lookups);
    let mut calls = calls();
    capped(&mut calls.views, id, policy);
    capped(&mut calls.scopes, id, scope.to_string());
    if calls.prepared.len() >= MAP_CAP {
        calls.prepared.clear();
    }
    calls.prepared.insert(key(tool, input), decided);
}

fn view_mode_prompts(view: &View, floor: bool) -> bool {
    view.effective_mode(floor) != Mode::BypassPermissions
}

fn answer_site_question(allowed: HashSet<String>, denied: HashSet<String>) -> Arc<dyn Fn(&str) -> bool + Send + Sync> {
    Arc::new(move |raw: &str| {
        let Some(url) = reqwest::Url::parse(raw).ok() else { return false };
        let Some(host) = url_host(&url) else { return false };
        let page = Target { host: host.clone(), url: url.as_str().to_string() };
        let ok = allowed.contains(&normalize_host(&host)) && !listed(&denied, &normalize_host(&host_with_port(&page)));
        if !ok {
            log("DEBUG", "[Claude in Chrome] chrome_permission_prompt: stale_host_mismatch");
        }
        ok
    })
}

pub fn call_options(id: Option<&str>) -> CallOptions {
    let (view, pinned, scope) = {
        let mut calls = calls();
        let view = id.and_then(|id| calls.views.remove(id));
        let pinned = id.and_then(|id| calls.hosts.remove(id));
        (view, pinned, id.and_then(|id| calls.scopes.get(id).cloned()))
    };
    let scope = scope.filter(|scope| !scope.is_empty());
    let Some(view) = view else {
        return CallOptions { permission_mode: Some("ask".into()), session_scope: scope, ..CallOptions::default() };
    };
    let rules = SiteRules::of(&view);
    let mut allowed = rules.allowed.clone();
    let mut allowed_raw = rules.allowed_raw.clone();
    if let Some(page) = &pinned {
        if allowed.insert(normalize_host(&page.host)) {
            allowed_raw.push(page.host.clone());
        }
    }
    let mode = view.effective_mode(classifier_floor());
    let classified = id.is_some_and(crate::classifier::was_classified);
    let waived = classifier_floor() && view.floor_lifted();
    if waived {
        log("DEBUG", "[Claude in Chrome] permission_bypass_chrome_floor_waived");
    }
    let skip = (mode == Mode::BypassPermissions && !(waived && !rules.denied.is_empty()))
        || (mode == Mode::Auto && classified && pinned.is_some() && rules.denied.is_empty());
    if skip {
        return CallOptions { permission_mode: Some("skip_all_permission_checks".into()), session_scope: scope, ..CallOptions::default() };
    }
    if pinned.is_some() {
        return CallOptions {
            permission_mode: Some("follow_a_plan".into()),
            allowed_domains: allowed_raw,
            on_permission: Some(answer_site_question(allowed, rules.denied)),
            session_scope: scope,
            tab_group: None,
        };
    }
    if !allowed_raw.is_empty() {
        return CallOptions { permission_mode: Some("follow_a_plan".into()), allowed_domains: allowed_raw, session_scope: scope, ..CallOptions::default() };
    }
    CallOptions { permission_mode: Some("ask".into()), session_scope: scope, ..CallOptions::default() }
}

pub fn call_time_denial(id: Option<&str>) -> Option<String> {
    let calls = calls();
    let id = id?;
    let view = calls.views.get(id)?;
    let page = calls.hosts.get(id)?;
    let rules = SiteRules::of(view);
    [page.host.clone(), host_with_port(page)].iter().find_map(|host| rules.denial(host)).map(|denial| denial.message)
}

pub fn after_call(id: Option<&str>) {
    let mut calls = calls();
    let Some(id) = id else { return };
    if let (Some(scope), Some(url)) = (calls.scopes.remove(id), calls.urls.remove(id)) {
        calls.last_tab_url.insert(scope, url);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(allow: &[&str], deny: &[&str]) -> View {
        View {
            mode: Mode::Default,
            allow: allow.iter().map(|rule| (rule.to_string(), "session")).collect(),
            deny: deny.iter().map(|rule| (rule.to_string(), "userSettings")).collect(),
            model: "claude-opus-4-6".into(),
        }
    }

    #[test]
    fn interleaved_tab_calls_keep_their_session_until_completion() {
        let first = "chrome-scope-test-first";
        let second = "chrome-scope-test-second";
        {
            let mut state = calls();
            for (id, session) in [(first, "work"), (second, "home")] {
                state.scopes.insert(id.into(), session.into());
                state.urls.insert(id.into(), format!("https://{session}.example/"));
            }
        }
        assert_eq!(call_options(Some(first)).session_scope.as_deref(), Some("work"));
        assert_eq!(call_options(Some(second)).session_scope.as_deref(), Some("home"));
        after_call(Some(second));
        after_call(Some(first));
        let mut state = calls();
        assert_eq!(state.last_tab_url.remove("work").as_deref(), Some("https://work.example/"));
        assert_eq!(state.last_tab_url.remove("home").as_deref(), Some("https://home.example/"));
    }

    #[test]
    fn verbs_follow_cqt() {
        assert_eq!(verb_phrase("mcp__claude-in-chrome__navigate", &json!({"url": "x"})), "navigate");
        assert_eq!(verb_phrase("mcp__claude-in-chrome__computer", &json!({"action": "left_click"})), "click");
        assert_eq!(verb_phrase("mcp__claude-in-chrome__computer", &json!({"action": "nope"})), "use the browser");
        assert_eq!(verb_phrase("mcp__claude-in-chrome__tabs_context_mcp", &json!({"createIfEmpty": true})), "create a browser window and read your tabs");
        let batch = json!({"actions": [
            {"name": "navigate", "input": {"url": "a"}},
            {"name": "computer", "input": {"action": "left_click"}},
            {"name": "computer", "input": {"action": "type"}},
            {"name": "find", "input": {}},
            {"name": "read_page", "input": {}},
            {"name": "tabs_context_mcp", "input": {}},
        ]});
        assert_eq!(verb_phrase("mcp__claude-in-chrome__browser_batch", &batch), "navigate, click, type text, find an element, and 1 more");
        let two = json!({"actions": [{"name": "navigate", "input": {}}, {"name": "find", "input": {}}]});
        assert_eq!(verb_phrase("mcp__claude-in-chrome__browser_batch", &two), "navigate and find an element");
    }

    #[test]
    fn urls_parse_like_qmt() {
        assert_eq!(web_target("example.com").unwrap(), Target { host: "example.com".into(), url: "https://example.com/".into() });
        assert_eq!(web_target("http://example.com:8080/a").unwrap().host, "example.com:8080");
        assert_eq!(web_target("localhost:3000").unwrap().url, "https://localhost:3000/");
        assert!(web_target("chrome://settings").is_none());
        assert!(web_target("about:blank").is_none());
        assert!(web_target("https://user:pw@example.com").is_none());
        assert!(web_target("https").is_none());
    }

    #[test]
    fn hosts_normalize_like_gz() {
        assert_eq!(normalize_host("WWW.Example.COM."), "example.com");
        assert_eq!(normalize_host("example.com.:8080"), "example.com:8080");
        assert_eq!(host_with_port(&web_target("http://example.com").unwrap()), "example.com:80");
    }

    #[test]
    fn site_rules_allow_deny_and_ask() {
        let tool = "mcp__claude-in-chrome__navigate";
        let input = json!({"url": "https://www.example.com/x"});
        let allowed = decide(&view(&["ClaudeInChromeDomain(example.com)"], &[]), tool, &input, None, "", &Lookups::default());
        assert!(matches!(allowed, Check::Allow(Some("session"))));
        let denied = decide(&view(&[], &["ClaudeInChromeDomain(example.com)"]), tool, &input, None, "", &Lookups::default());
        match denied {
            Check::Deny(denial) => assert_eq!(denial.message, "Claude in Chrome is denied on www.example.com."),
            other => panic!("{other:?}"),
        }
        match decide(&view(&[], &[]), tool, &input, None, "", &Lookups::default()) {
            Check::Ask(prompt) => {
                assert_eq!(prompt.verb, "navigate");
                assert_eq!(prompt.chrome.unwrap().host, "www.example.com");
                assert_eq!(prompt.reason, AskReason::Other("Claude in Chrome action on www.example.com".into()));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn tabs_without_a_lookup_are_refused() {
        let check = decide(&view(&[], &[]), "mcp__claude-in-chrome__computer", &json!({"action": "left_click", "tabId": 3}), None, "", &Lookups::default());
        match check {
            Check::Deny(denial) => assert_eq!(denial.message, TAB_UNRESOLVED),
            other => panic!("{other:?}"),
        }
        let mut lookups = Lookups::default();
        lookups.tabs.insert(3, Ok("https://a.test/".into()));
        let check = decide(&view(&[], &[]), "mcp__claude-in-chrome__computer", &json!({"action": "left_click", "tabId": 3}), None, "", &lookups);
        assert!(matches!(check, Check::Ask(Prompt { chrome: Some(Target { ref host, .. }), .. }) if host == "a.test"));
    }

    #[test]
    fn read_only_host_calls_and_history_moves_run() {
        let tool = "mcp__claude-in-chrome__tabs_context_mcp";
        assert!(matches!(decide(&view(&[], &[]), tool, &json!({}), None, "", &Lookups::default()), Check::Allow(None)));
        let back = decide(&view(&[], &[]), "mcp__claude-in-chrome__navigate", &json!({"url": " Back "}), None, "", &Lookups::default());
        assert!(matches!(back, Check::Allow(None)));
        let blank = decide(&view(&[], &[]), "mcp__claude-in-chrome__navigate", &json!({"url": "about:blank"}), None, "", &Lookups::default());
        assert!(matches!(blank, Check::Deny(Denial { ref message, .. }) if message == NON_WEB));
    }

    #[test]
    fn unreadable_inputs_are_refused_before_any_lookup() {
        let refused = |tool: &str, input: Value| match decide(&view(&[], &[]), &format!("{PREFIX}{tool}"), &input, None, "", &Lookups::default()) {
            Check::Deny(denial) => (denial.message, denial.reason.unwrap_or_default()),
            other => panic!("{other:?}"),
        };
        assert_eq!(refused("navigate", json!({"url": 7})), (UNJUDGEABLE.to_string(), "Claude in Chrome: navigate url is not a string".to_string()));
        assert_eq!(refused("browser_batch", json!({"actions": {}})).1, "Claude in Chrome: batch actions is not an array");
        assert_eq!(refused("browser_batch", json!({"actions": ["find"]})).1, "Claude in Chrome: unreadable batch item");
        assert_eq!(refused("browser_batch", json!({"actions": [{"name": "browser_batch", "input": {}}]})).1, "Claude in Chrome: nested batch");
        assert_eq!(refused("browser_batch", json!({"actions": [{"name": "shortcuts_list", "input": {}}]})).1, "Claude in Chrome: unrecognized batch item name");
        assert_eq!(refused("browser_batch", json!({"actions": [{"name": "navigate", "input": {}}]})).1, "Claude in Chrome: batch navigate url is not a string");
        assert_eq!(refused("browser_batch", json!({"actions": [{"name": "file_upload", "input": {}}]})).0, BATCH_UPLOAD);
    }
}
