use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{json, Value};

pub mod bridge;
pub mod dangerous;
pub mod display;
pub mod guards;
pub mod jsc_json;
pub mod native_host;
pub mod permission;
pub mod server;
pub mod skill;
pub mod tab_group;

pub const SERVER_NAME: &str = "claude-in-chrome";
pub const MCP_FLAG: &str = "--claude-in-chrome-mcp";
pub const NATIVE_HOST_FLAG: &str = "--chrome-native-host";
pub const EXTENSION_ID: &str = "fcoeoabgfenejglbffodgkkbkcdhcgfn";
pub const INSTALL_URL: &str = "https://claude.ai/chrome";
pub const RECONNECT_URL: &str = "https://clau.de/chrome/reconnect";
pub const PERMISSIONS_URL: &str = "https://clau.de/chrome/permissions";
pub const HOST_NAME: &str = "com.anthropic.claude_code_browser_extension";
pub const POLICY_KEY: &str = "allow_claude_browser_extension";

pub fn runs_in_process(server: &str) -> bool {
    crate::mcp::sanitize(server) == SERVER_NAME
}

const BROWSERS: [&str; 7] = ["chrome", "brave", "arc", "edge", "chromium", "vivaldi", "opera"];

fn profile_root(browser: &str) -> &'static [&'static str] {
    match browser {
        "chrome" => &["Library", "Application Support", "Google", "Chrome"],
        "brave" => &["Library", "Application Support", "BraveSoftware", "Brave-Browser"],
        "arc" => &["Library", "Application Support", "Arc", "User Data"],
        "chromium" => &["Library", "Application Support", "Chromium"],
        "edge" => &["Library", "Application Support", "Microsoft Edge"],
        "vivaldi" => &["Library", "Application Support", "Vivaldi"],
        _ => &["Library", "Application Support", "com.operasoftware.Opera"],
    }
}

struct BrowserInfo {
    name: &'static str,
    app: &'static str,
    native_messaging: &'static [&'static str],
}

fn browser_info(browser: &str) -> BrowserInfo {
    match browser {
        "chrome" => BrowserInfo {
            name: "Google Chrome",
            app: "Google Chrome",
            native_messaging: &["Library", "Application Support", "Google", "Chrome", "NativeMessagingHosts"],
        },
        "brave" => BrowserInfo {
            name: "Brave",
            app: "Brave Browser",
            native_messaging: &["Library", "Application Support", "BraveSoftware", "Brave-Browser", "NativeMessagingHosts"],
        },
        "arc" => BrowserInfo {
            name: "Arc",
            app: "Arc",
            native_messaging: &["Library", "Application Support", "Arc", "User Data", "NativeMessagingHosts"],
        },
        "chromium" => BrowserInfo {
            name: "Chromium",
            app: "Chromium",
            native_messaging: &["Library", "Application Support", "Chromium", "NativeMessagingHosts"],
        },
        "edge" => BrowserInfo {
            name: "Microsoft Edge",
            app: "Microsoft Edge",
            native_messaging: &["Library", "Application Support", "Microsoft Edge", "NativeMessagingHosts"],
        },
        "vivaldi" => BrowserInfo {
            name: "Vivaldi",
            app: "Vivaldi",
            native_messaging: &["Library", "Application Support", "Vivaldi", "NativeMessagingHosts"],
        },
        _ => BrowserInfo {
            name: "Opera",
            app: "Opera",
            native_messaging: &["Library", "Application Support", "com.operasoftware.Opera", "NativeMessagingHosts"],
        },
    }
}

fn home() -> PathBuf {
    crate::platform::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

fn debug(message: &str) {
    crate::skills::debug_log_line(message);
}

fn warn(message: &str) {
    crate::skills::debug_log_at("WARN", message);
}

fn error(message: &str) {
    crate::skills::debug_log_at("ERROR", message);
}

fn truthy(value: &str) -> bool {
    matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")
}

fn falsy(value: &str) -> bool {
    matches!(value.trim().to_ascii_lowercase().as_str(), "0" | "false" | "no" | "off")
}

fn tri_bool(value: Option<&str>) -> Option<bool> {
    let value = value?;
    if truthy(value) {
        Some(true)
    } else if falsy(value) {
        Some(false)
    } else {
        None
    }
}

fn env_truthy(name: &str) -> bool {
    crate::runtime_env::var(name).is_ok_and(|value| truthy(&value))
}

fn project_scoped(source: &str) -> bool {
    matches!(source, "projectSettings" | "localSettings")
}

pub fn cfc() -> Option<bool> {
    let mut value = crate::config::launch_env("CLAUDE_CODE_ENABLE_CFC");
    for (source, settings) in crate::config::settings_sources() {
        let Some(env) = settings.get("env").and_then(Value::as_object) else { continue };
        for (key, raw) in env {
            if !key.eq_ignore_ascii_case("CLAUDE_CODE_ENABLE_CFC") {
                continue;
            }
            let text = match raw {
                Value::String(text) => text.clone(),
                Value::Number(number) => number.to_string(),
                Value::Bool(flag) => flag.to_string(),
                _ => continue,
            };
            if project_scoped(&source) && !falsy(&text) {
                continue;
            }
            value = Some(text);
        }
    }
    tri_bool(value.as_deref())
}

fn remote_or_cowork() -> bool {
    env_truthy("CLAUDE_CODE_REMOTE") || env_truthy("CLAUDE_CODE_IS_COWORK")
}

fn bare() -> bool {
    env_truthy("CLAUDE_CODE_SIMPLE") || crate::argv::args().skip(1).take_while(|arg| arg != "--").any(|arg| arg == "--bare")
}

fn bridge_child_machine_settings() -> bool {
    env_truthy("CLAUDE_CODE_BRIDGE_CHILD_MACHINE_SETTINGS") && !session_bypass()
}

static SESSION_BYPASS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static INTERACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn session_bypass() -> bool {
    SESSION_BYPASS.load(std::sync::atomic::Ordering::Relaxed)
}

pub fn org_allows() -> bool {
    crate::policy_limits::allowed(POLICY_KEY)
}

fn claude_ai_auth() -> bool {
    if crate::tips::provider() != "firstParty" {
        return false;
    }
    let set = |name: &str| crate::runtime_env::var(name).is_ok_and(|value| !value.trim().is_empty());
    !(set("ANTHROPIC_API_KEY") || set("ANTHROPIC_AUTH_TOKEN"))
}

fn token_scopes() -> Option<Vec<String>> {
    if !claude_ai_auth() {
        return None;
    }
    if crate::runtime_env::var("CLAUDE_CODE_OAUTH_TOKEN").is_ok_and(|value| !value.trim().is_empty()) {
        return Some(vec!["user:inference".to_string()]);
    }
    crate::oauth::load().map(|stored| stored.scopes)
}

pub fn token_scope_ok() -> bool {
    token_scopes().is_some_and(|scopes| {
        scopes.iter().any(|scope| matches!(scope.as_str(), "user:profile" | "user:office" | "user:ccr_inference"))
    })
}

pub(crate) fn access_token() -> Option<String> {
    if !claude_ai_auth() {
        return None;
    }
    crate::cloud::claude_ai_token().filter(|token| !token.is_empty())
}

pub fn subscriber() -> bool {
    crate::tools::remote_trigger::claude_ai_subscriber()
}

fn global_config() -> Value {
    crate::config::read_global_root()
}

pub fn default_enabled() -> Option<bool> {
    global_config().get("claudeInChromeDefaultEnabled").and_then(Value::as_bool)
}

pub fn paired_device_name() -> Option<String> {
    global_config().pointer("/chromeExtension/pairedDeviceName").and_then(Value::as_str).map(str::to_string)
}

pub fn paired_device_id() -> Option<String> {
    global_config()
        .pointer("/chromeExtension/pairedDeviceId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

pub fn set_default_enabled(enabled: bool) {
    let _ = crate::config::transact_global(|root| {
        if let Some(object) = root.as_object_mut() {
            object.insert("claudeInChromeDefaultEnabled".into(), Value::Bool(enabled));
        }
        Ok(())
    });
}

static FLAG_OVERRIDE: Mutex<Option<bool>> = Mutex::new(None);

pub fn flag_override() -> Option<bool> {
    *FLAG_OVERRIDE.lock().unwrap_or_else(|error| error.into_inner())
}

pub fn flag_from_args(chrome: bool, no_chrome: bool) -> Option<bool> {
    match (chrome, no_chrome) {
        (false, false) => None,
        (true, false) => Some(true),
        (false, true) => Some(false),
        (true, true) => {
            let args: Vec<String> = crate::argv::args().skip(1).take_while(|arg| arg != "--").collect();
            let last_on = args.iter().rposition(|arg| arg == "--chrome");
            let last_off = args.iter().rposition(|arg| arg == "--no-chrome");
            Some(last_on > last_off)
        }
    }
}

pub fn should_enable(flag: Option<bool>) -> bool {
    if !org_allows() {
        return false;
    }
    if !token_scope_ok() {
        debug("[Claude in Chrome] Disabled: OAuth token has no scope accepted by /api/oauth/validate (needs user:profile, user:office, or user:ccr_inference; env-var and setup-token sessions default to user:inference only)");
        return false;
    }
    match flag {
        Some(flag) => return flag,
        None => {}
    }
    if bare() {
        return false;
    }
    match cfc() {
        Some(flag) => return flag,
        None => {}
    }
    if !INTERACTIVE.load(std::sync::atomic::Ordering::Relaxed) && !bridge_child_machine_settings() {
        return false;
    }
    let default = default_enabled();
    if default == Some(true) && remote_or_cowork() {
        debug("[Claude in Chrome] Ignoring \"Enabled by default\": a remote or Cowork session connects Chrome at start-up only with --chrome or with CLAUDE_CODE_ENABLE_CFC=1 in the environment it is started with");
        return false;
    }
    default.unwrap_or(false)
}

struct SessionState {
    wired: bool,
    prompt_section: String,
    onboarding: bool,
    offer: bool,
}

static STATE: Mutex<SessionState> = Mutex::new(SessionState { wired: false, prompt_section: String::new(), onboarding: false, offer: false });

fn state() -> std::sync::MutexGuard<'static, SessionState> {
    STATE.lock().unwrap_or_else(|error| error.into_inner())
}

pub fn wired() -> bool {
    state().wired
}

pub fn unwire() {
    state().wired = false;
}

pub fn prompt_section() -> String {
    state().prompt_section.clone()
}

struct Answers {
    disconnected: u32,
    seen_by_prior_worker: bool,
    last_turn_platform: Option<String>,
}

static ANSWERS: Mutex<Answers> = Mutex::new(Answers { disconnected: 0, seen_by_prior_worker: false, last_turn_platform: None });

fn answers() -> std::sync::MutexGuard<'static, Answers> {
    ANSWERS.lock().unwrap_or_else(|error| error.into_inner())
}

pub(crate) fn note_disconnected_answer() {
    answers().disconnected += 1;
}

pub fn note_not_connected_seen_by_prior_worker() {
    answers().seen_by_prior_worker = true;
}

pub fn not_connected_seen() -> bool {
    let answers = answers();
    answers.disconnected > 0 || answers.seen_by_prior_worker
}

pub fn note_client_platform(platform: Option<&str>) {
    let mut answers = answers();
    match platform {
        Some(platform) => answers.last_turn_platform = Some(platform.to_string()),
        None if answers.last_turn_platform.is_none() => answers.last_turn_platform = None,
        None => {}
    }
}

pub(crate) fn last_turn_from_phone() -> bool {
    matches!(answers().last_turn_platform.as_deref(), Some("ios" | "android"))
}

pub(crate) fn cowork_chat() -> bool {
    crate::runtime_env::var("CLAUDE_CODE_SESSION_ORIGIN").as_deref() == Ok("claude_ai_chat")
        && crate::runtime_env::var("CLAUDE_CODE_ENTRYPOINT").is_ok_and(|entry| matches!(entry.as_str(), "remote_cowork" | "remote_cowork_trigger"))
}

pub(crate) fn attended() -> bool {
    const HOSTS: [&str; 17] = [
        "claude-vscode", "claude-desktop", "claude-desktop-3p", "local-agent", "local_agent", "remote", "remote_aibo",
        "remote_desktop", "remote_mobile", "remote_projects", "remote_cowork", "ssh-remote", "claude-in-slack",
        "claude_in_slack", "claude-in-teams", "claude-coworker", "claude-coworker-terminal",
    ];
    if crate::runtime_env::var("CLAUDE_CODE_SESSION_KIND").is_ok_and(|kind| matches!(kind.as_str(), "bg" | "daemon" | "daemon-worker")) {
        return false;
    }
    if INTERACTIVE.load(std::sync::atomic::Ordering::Relaxed) {
        return true;
    }
    !env_truthy("CLAUDE_CODE_CHILD_SESSION")
        && crate::runtime_env::var("CLAUDE_CODE_ENTRYPOINT").is_ok_and(|entry| HOSTS.contains(&entry.as_str()))
}

const DEFERRED_TOOLS_NOTE: &str = "**IMPORTANT: If the Chrome browser tools are deferred (must be loaded via ToolSearch before use), load them with ToolSearch before calling them, and batch every tool you expect to need into ONE ToolSearch call (the select query accepts a comma-separated list). Do NOT load tools one at a time; each separate ToolSearch call wastes a full round-trip.**\n\nStart a browser task whose tools are not yet loaded with a single call loading the core set:\n\nToolSearch with query \"select:mcp__claude-in-chrome__tabs_context_mcp,mcp__claude-in-chrome__navigate,mcp__claude-in-chrome__computer,mcp__claude-in-chrome__read_page,mcp__claude-in-chrome__tabs_create_mcp,mcp__claude-in-chrome__tabs_close_mcp\"\n\nAdd task-specific tools to the same call when the task obviously needs them: read_console_messages / read_network_requests for debugging, form_input for forms, gif_creator for recordings, javascript_tool for page scripting. Only issue a second ToolSearch if the task later needs a tool you did not anticipate.";
const REQUEST_TAB_NOTE: &str = "If the user refers to a tab or page they already have open, also load mcp__claude-in-chrome__request_user_tab.";

pub fn deferred_tools_instructions(deferred: &[String], listed: &[String]) -> Option<String> {
    let prefix = format!("mcp__{SERVER_NAME}__");
    if !tool_search_on() || !deferred.iter().any(|name| name.starts_with(&prefix)) {
        return None;
    }
    let block = widen_core_select(DEFERRED_TOOLS_NOTE);
    let request_tab = format!("{prefix}request_user_tab");
    Some(if listed.iter().any(|name| *name == request_tab) { format!("{block} {REQUEST_TAB_NOTE}") } else { block })
}

fn widen_core_select(text: &str) -> String {
    let widened = text.replace(CORE_SELECT, &CORE_SELECT.replace("tabs_close_mcp\"", "tabs_close_mcp,mcp__claude-in-chrome__browser_batch\""));
    if widened != text && matches!(crate::config::growthbook_pinned("tengu_tranquil_starlight"), Some(Value::Bool(true))) {
        widened
    } else {
        text.to_string()
    }
}

fn start_wiring(skip_reconnect_open: bool) -> Value {
    tokio::spawn(async move {
        if let Err(message) = install_native_host(skip_reconnect_open).await {
            error(&format!("[Claude in Chrome] Failed to install native host: {message}"));
        }
    });
    let env = session_bypass().then(|| json!({"CLAUDE_CHROME_PERMISSION_MODE": "skip_all_permission_checks"}));
    let mut state = state();
    state.wired = true;
    state.prompt_section = system_prompt();
    server_config(env.as_ref())
}

fn global_flag(key: &str) -> bool {
    global_config().get(key).and_then(Value::as_bool) == Some(true)
}

fn update_global(apply: impl FnOnce(&mut serde_json::Map<String, Value>)) {
    let _ = crate::config::transact_global(|root| {
        if let Some(object) = root.as_object_mut() {
            apply(object);
        }
        Ok(())
    });
}

fn cached_installed_refreshed() -> bool {
    tokio::spawn(async {
        match extension_installed().await {
            Ok(true) if !global_flag("cachedChromeExtensionInstalled") => remember_installed(),
            Ok(_) => {}
            Err(message) => error(&format!("[Claude in Chrome] Failed to check extension installation during cache refresh: {message}")),
        }
    });
    global_flag("cachedChromeExtensionInstalled")
}

pub fn remember_installed() {
    update_global(|object| {
        object.insert("cachedChromeExtensionInstalled".into(), Value::Bool(true));
    });
}

pub fn known_locally() -> bool {
    global_flag("cachedChromeExtensionInstalled") || paired_device_id().is_some()
}

pub fn undecided() -> bool {
    flag_override() != Some(false)
        && cfc() != Some(false)
        && default_enabled().is_none()
        && !remote_or_cowork()
        && INTERACTIVE.load(std::sync::atomic::Ordering::Relaxed)
        && subscriber()
        && token_scope_ok()
}

fn offer_applies() -> bool {
    org_allows()
        && undecided()
        && (cached_installed_refreshed() || known_locally())
        && matches!(crate::config::growthbook_feature("tengu_chrome_auto_enable"), Some(Value::Bool(true)))
}

pub fn onboarding_due() -> bool {
    state().onboarding && !global_flag("hasCompletedClaudeInChromeOnboarding")
}

pub fn complete_onboarding() {
    update_global(|object| {
        object.insert("hasCompletedClaudeInChromeOnboarding".into(), Value::Bool(true));
    });
}

pub fn offer_due() -> bool {
    state().offer
}

pub enum OfferStep {
    Skip,
    Recorded(bool),
    Show,
}

pub fn server_policy_denied() -> bool {
    blocked_by_enterprise_config() || denied_by_policy()
}

pub async fn offer_step() -> OfferStep {
    let present = tokio::time::timeout(std::time::Duration::from_millis(1_500), extension_installed())
        .await
        .map_or(true, |found| found.unwrap_or(true));
    if !present && paired_device_id().is_none() {
        debug("[Claude in Chrome] Skipping offer: extension not present locally (stale cache)");
        return OfferStep::Skip;
    }
    let flag = matches!(crate::config::growthbook_feature("tengu_chrome_auto_enable"), Some(Value::Bool(true)));
    let recorded = default_enabled();
    if server_policy_denied() || !org_allows() {
        debug("[Claude in Chrome] Skipping offer: blocked by enterprise MCP config, managed deniedMcpServers policy, or organization policy (allow_claude_browser_extension)");
        return OfferStep::Skip;
    }
    if let Some(accepted) = recorded {
        debug("[Claude in Chrome] Skipping offer: decision already recorded (another instance answered)");
        return OfferStep::Recorded(accepted);
    }
    if !flag {
        debug("[Claude in Chrome] Skipping offer: tengu_chrome_auto_enable no longer set (stale GB cache)");
        return OfferStep::Skip;
    }
    OfferStep::Show
}

pub fn record_offer(accepted: bool) {
    update_global(|object| {
        object.insert("claudeInChromeDefaultEnabled".into(), Value::Bool(accepted));
        if accepted {
            object.insert("hasCompletedClaudeInChromeOnboarding".into(), Value::Bool(true));
        }
    });
}

pub fn accept_offer() {
    if !org_allows() {
        debug("[Claude in Chrome] Skipping accepted offer: denied by organization policy (allow_claude_browser_extension)");
        return;
    }
    let config = as_server_config(&start_wiring(bridge_child_machine_settings()));
    tokio::spawn(async move {
        let _ = crate::mcp::mount_dynamic(SERVER_NAME, config).await;
    });
}

fn tool_search_on() -> bool {
    if crate::tools::tool_search_standard() {
        return false;
    }
    let value = crate::runtime_env::var("ENABLE_TOOL_SEARCH").ok();
    let Some(value) = value.filter(|value| !value.is_empty()) else { return true };
    if value == "force" && crate::tips::provider() == "firstParty" {
        return true;
    }
    if let Some(rest) = value.strip_prefix("auto:") {
        if let Ok(number) = rest.trim().parse::<f64>() {
            let clamped = number.clamp(0.0, 100.0);
            if clamped == 0.0 {
                return true;
            }
            if clamped == 100.0 {
                return false;
            }
        }
    }
    if value == "auto" || value.starts_with("auto:") {
        return true;
    }
    if truthy(&value) {
        return true;
    }
    !falsy(&value)
}

const PROMPT_DEFERRED: &str = include_str!("../../assets/chrome_prompt_deferred.md");
const PROMPT_PLAIN: &str = include_str!("../../assets/chrome_prompt.md");
const CORE_SELECT: &str = "ToolSearch with query \"select:mcp__claude-in-chrome__tabs_context_mcp,mcp__claude-in-chrome__navigate,mcp__claude-in-chrome__computer,mcp__claude-in-chrome__read_page,mcp__claude-in-chrome__tabs_create_mcp,mcp__claude-in-chrome__tabs_close_mcp\"";

fn system_prompt() -> String {
    if env_truthy("CLAUDE_CODE_DISABLE_CFC_PROMPT") {
        return String::new();
    }
    widen_core_select(if tool_search_on() { PROMPT_DEFERRED } else { PROMPT_PLAIN })
}

fn server_config(env: Option<&Value>) -> Value {
    let command = std::env::current_exe().map(|path| path.display().to_string()).unwrap_or_else(|_| "claude".into());
    let mut config = json!({"type": "stdio", "command": command, "args": [MCP_FLAG]});
    if let Some(env) = env {
        config["env"] = env.clone();
    }
    config
}

pub fn is_server_config(config: &Value) -> bool {
    let kind = config.get("type").and_then(Value::as_str);
    if kind.is_some_and(|kind| kind != "stdio") {
        return false;
    }
    config.get("command").and_then(Value::as_str).is_some_and(|command| command.contains(MCP_FLAG))
        || config.get("args").and_then(Value::as_array).is_some_and(|args| {
            args.iter().filter_map(Value::as_str).any(|arg| arg.contains(MCP_FLAG))
        })
}

fn as_server_config(config: &Value) -> crate::mcp::ServerConfig {
    serde_json::from_value(config.clone()).unwrap_or_default()
}

fn denied_by_policy() -> bool {
    crate::mcp::policy::Policy::current().denies(SERVER_NAME, Some(&as_server_config(&server_config(None))))
}

fn allowed_with_managed_mcp() -> bool {
    crate::config::settings_sources()
        .iter()
        .find(|(name, _)| name == "policySettings")
        .and_then(|(_, policy)| policy.get("allowClaudeInChromeWithManagedMcp"))
        == Some(&Value::Bool(true))
}

pub fn blocked_by_enterprise_config() -> bool {
    crate::mcp::policy::Policy::current().exclusive()
        && (crate::mcp::enterprise_note().is_some() || !allowed_with_managed_mcp())
}

pub fn kept_beside_enterprise(name: &str, config: &Value) -> bool {
    crate::mcp::sanitize(name) == SERVER_NAME && is_server_config(config) && !blocked_by_enterprise_config()
}

pub fn mcp_policy_block() -> Option<&'static str> {
    if !blocked_by_enterprise_config() && !denied_by_policy() {
        return None;
    }
    if crate::mcp::policy::Policy::current().exclusive() && !denied_by_policy() {
        return Some(MANAGED_MCP_BLOCK);
    }
    Some("--chrome is blocked by your organization's MCP policy (an enterprise MCP config or a deniedMcpServers entry).")
}

pub const MANAGED_MCP_BLOCK: &str = "Claude in Chrome is blocked by your organization's managed MCP configuration (managed-mcp.json). An administrator can allow it with allowClaudeInChromeWithManagedMcp in device policy.";

pub struct Startup<'a> {
    pub flag: Option<bool>,
    pub interactive: bool,
    pub restricted: bool,
    pub bypass: bool,
    pub mcp_configs: &'a [String],
    pub offer_blocked: bool,
}

#[derive(Default)]
pub struct Wiring {
    pub mcp_config: Option<String>,
}

fn host_serves(mcp_configs: &[String]) -> bool {
    mcp_configs.iter().any(|spec| {
        let value = if spec.trim_start().starts_with('{') {
            serde_json::from_str::<Value>(spec).ok()
        } else {
            std::fs::read_to_string(spec).ok().and_then(|text| serde_json::from_str(&text).ok())
        };
        value
            .as_ref()
            .and_then(|value| value.get("mcpServers"))
            .and_then(|servers| servers.get(SERVER_NAME))
            .is_some_and(is_server_config)
    })
}

pub fn wire(startup: &Startup<'_>) -> Wiring {
    *FLAG_OVERRIDE.lock().unwrap_or_else(|error| error.into_inner()) = startup.flag;
    SESSION_BYPASS.store(startup.bypass, std::sync::atomic::Ordering::Relaxed);
    INTERACTIVE.store(startup.interactive, std::sync::atomic::Ordering::Relaxed);
    let flag = startup.flag;
    let served = host_serves(startup.mcp_configs);
    let enabled = !served && should_enable(flag) && subscriber();
    let cfc = cfc();
    if !served && flag != Some(false) && (flag == Some(true) || cfc == Some(true)) && !org_allows() {
        let message = crate::policy_limits::denied_reason(POLICY_KEY, "Claude in Chrome", "is", None)
            .unwrap_or_else(|| "Claude in Chrome is disabled by your organization".into());
        if startup.interactive {
            warn(&message);
        } else {
            warn(&format!("[Claude in Chrome] {message}"));
        }
    }
    let denied = denied_by_policy();
    let blocked = blocked_by_enterprise_config() || denied;
    let note = crate::mcp::enterprise_note();
    let skipped_for_policy = enabled && flag != Some(true) && cfc != Some(true) && blocked;
    let onboarding = startup.interactive && enabled && !skipped_for_policy && !denied;
    let offer = !enabled && !served && !blocked && offer_applies() && !startup.offer_blocked;
    {
        let mut state = state();
        state.onboarding = onboarding;
        state.offer = offer;
    }
    let mut wiring = Wiring::default();
    if served && denied {
        debug("[Claude in Chrome] Served by the remote session host over --mcp-config, but a deniedMcpServers policy entry denies Claude in Chrome; dropping the entry and not starting the built-in server");
    } else if served && !org_allows() {
        debug("[Claude in Chrome] Served by the remote session host over --mcp-config, but the org policy denies the browser extension; not adopting it and not starting the built-in server");
    } else if served {
        debug("[Claude in Chrome] Served by the remote session host over --mcp-config; not starting the built-in server");
        let mut state = state();
        state.wired = true;
        state.prompt_section = system_prompt();
    } else if skipped_for_policy {
        debug("[Claude in Chrome] Skipping chrome wiring: blocked by enterprise MCP config or managed deniedMcpServers policy");
    } else if enabled && flag != Some(true) && ((cfc != Some(true) && crate::config::safe_mode()) || startup.restricted) {
        debug("[Claude in Chrome] Skipping chrome wiring: --safe-mode or --restricted");
    } else if enabled && (denied || note.is_some()) {
        let message = format!("MCP server blocked by enterprise policy: {SERVER_NAME}");
        if startup.interactive {
            warn(&message);
        } else {
            warn(&format!("[Claude in Chrome] {message}"));
        }
    } else if enabled {
        let config = start_wiring(bridge_child_machine_settings());
        wiring.mcp_config = Some(json!({"mcpServers": {SERVER_NAME: config}}).to_string());
    }
    wiring
}

pub(crate) fn shell_quote(args: &[String]) -> String {
    args.iter()
        .map(|arg| {
            if arg.is_empty() {
                "''".to_string()
            } else if arg.chars().all(|c| c.is_ascii_alphanumeric() || "_./:=@+,-".contains(c)) {
                arg.clone()
            } else {
                format!("'{}'", arg.replace('\'', "'\"'\"'"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(windows)]
async fn write_wrapper(command: &[String]) -> Result<PathBuf, String> {
    let dir = crate::config::config_dir().join("chrome");
    let path = dir.join("chrome-native-host.bat");
    let ascii = command.iter().all(|arg| arg.bytes().all(|byte| (0x20..=0x7e).contains(&byte)));
    let chcp = if ascii { "" } else { "\"%SystemRoot%\\System32\\chcp.com\" 65001 <nul >nul\n" };
    let line = command.iter().map(|arg| format!("\"{}\"", arg.replace('%', "%%"))).collect::<Vec<_>>().join(" ");
    let content = format!("@echo off\n{chcp}REM Chrome native host wrapper script\nREM Generated by Claude Code - do not edit manually\n{line}\n");
    let content = if ascii { content } else { content.replace('\n', "\r\n") };
    if tokio::fs::read_to_string(&path).await.ok().as_deref() == Some(content.as_str()) {
        return Ok(path);
    }
    tokio::fs::create_dir_all(&dir).await.map_err(|error| node_error(&error, "mkdir", &dir))?;
    tokio::fs::write(&path, &content).await.map_err(|error| node_error(&error, "open", &path))?;
    debug(&format!("[Claude in Chrome] Created Chrome native host wrapper script: {}", path.display()));
    Ok(path)
}

#[cfg(unix)]
async fn write_wrapper(command: &[String]) -> Result<PathBuf, String> {
    use std::os::unix::fs::PermissionsExt;
    let dir = crate::config::config_dir().join("chrome");
    let path = dir.join("chrome-native-host");
    let content = format!(
        "#!/bin/sh\n# Chrome native host wrapper script\n# Generated by Claude Code - do not edit manually\nexec {}\n",
        shell_quote(command)
    );
    if tokio::fs::read_to_string(&path).await.ok().as_deref() == Some(content.as_str()) {
        if let Err(failure) = tokio::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).await {
            error(&format!("[Claude in Chrome] Could not repair wrapper exec bit: {}", node_error(&failure, "chmod", &path)));
        }
        return Ok(path);
    }
    tokio::fs::create_dir_all(&dir).await.map_err(|error| node_error(&error, "mkdir", &dir))?;
    tokio::fs::write(&path, &content).await.map_err(|error| node_error(&error, "open", &path))?;
    tokio::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
        .await
        .map_err(|error| node_error(&error, "chmod", &path))?;
    debug(&format!("[Claude in Chrome] Created Chrome native host wrapper script: {}", path.display()));
    Ok(path)
}

fn node_error(error: &std::io::Error, syscall: &str, path: &Path) -> String {
    let code = match error.kind() {
        std::io::ErrorKind::NotFound => "ENOENT: no such file or directory",
        std::io::ErrorKind::PermissionDenied => "EACCES: permission denied",
        std::io::ErrorKind::AlreadyExists => "EEXIST: file already exists",
        _ => return format!("Error: {error}"),
    };
    format!("Error: {code}, {syscall} '{}'", path.display())
}

fn manifest_dirs() -> Vec<PathBuf> {
    let home = home();
    match crate::platform::platform() {
        crate::platform::Platform::Windows => {
            let base = crate::runtime_env::var_os("APPDATA").filter(|value| !value.is_empty()).map(PathBuf::from).unwrap_or_else(|| home.join("AppData").join("Local"));
            vec![base.join("Claude Code").join("ChromeNativeHost")]
        }
        crate::platform::Platform::Linux | crate::platform::Platform::Wsl => BROWSERS
            .iter()
            .map(|browser| linux_native_messaging(browser))
            .filter(|parts| !parts.is_empty())
            .map(|parts| parts.iter().fold(home.clone(), |path, part| path.join(part)))
            .collect(),
        _ => BROWSERS
            .iter()
            .map(|browser| browser_info(browser).native_messaging.iter().fold(home.clone(), |path, part| path.join(part)))
            .collect(),
    }
}

fn linux_native_messaging(browser: &str) -> &'static [&'static str] {
    match browser {
        "chrome" => &[".config", "google-chrome", "NativeMessagingHosts"],
        "brave" => &[".config", "BraveSoftware", "Brave-Browser", "NativeMessagingHosts"],
        "arc" => &[],
        "chromium" => &[".config", "chromium", "NativeMessagingHosts"],
        "edge" => &[".config", "microsoft-edge", "NativeMessagingHosts"],
        "vivaldi" => &[".config", "vivaldi", "NativeMessagingHosts"],
        _ => &[".config", "opera", "NativeMessagingHosts"],
    }
}

fn windows_registry_key(browser: &str) -> &'static str {
    match browser {
        "chrome" => r"HKCU\Software\Google\Chrome\NativeMessagingHosts",
        "brave" => r"HKCU\Software\BraveSoftware\Brave-Browser\NativeMessagingHosts",
        "arc" => r"HKCU\Software\ArcBrowser\Arc\NativeMessagingHosts",
        "chromium" => r"HKCU\Software\Chromium\NativeMessagingHosts",
        "edge" => r"HKCU\Software\Microsoft\Edge\NativeMessagingHosts",
        "vivaldi" => r"HKCU\Software\Vivaldi\NativeMessagingHosts",
        _ => r"HKCU\Software\Opera Software\Opera Stable\NativeMessagingHosts",
    }
}

fn register_windows(manifest: &Path) {
    for browser in BROWSERS {
        let key = format!(r"{}\{HOST_NAME}", windows_registry_key(browser));
        let manifest = manifest.display().to_string();
        tokio::spawn(async move {
            let ran = crate::platform::command_async("reg")
                .args(["add", &key, "/ve", "/t", "REG_SZ", "/d", &manifest, "/f"])
                .stdin(std::process::Stdio::null())
                .output()
                .await;
            match ran {
                Ok(output) if output.status.success() => debug(&format!("[Claude in Chrome] Registered native host for {browser} in Windows registry: {key}")),
                Ok(output) => debug(&format!("[Claude in Chrome] Failed to register native host for {browser} in Windows registry: {}", String::from_utf8_lossy(&output.stderr))),
                Err(failure) => debug(&format!("[Claude in Chrome] Failed to register native host for {browser} in Windows registry: {failure}")),
            }
        });
    }
}

fn manifest_text(wrapper: &Path) -> String {
    let manifest = json!({
        "name": HOST_NAME,
        "description": "Claude Code Browser Extension Native Host",
        "path": wrapper.display().to_string(),
        "type": "stdio",
        "allowed_origins": [format!("chrome-extension://{EXTENSION_ID}/")],
    });
    serde_json::to_string_pretty(&manifest).unwrap_or_default()
}

pub async fn install_native_host(skip_reconnect_open: bool) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|error| error.to_string())?;
    let command = vec![exe.display().to_string(), NATIVE_HOST_FLAG.to_string()];
    let wrapper = write_wrapper(&command).await?;
    let text = manifest_text(&wrapper);
    let mut any_existed = false;
    let mut created = false;
    for dir in manifest_dirs() {
        let path = dir.join(format!("{HOST_NAME}.json"));
        let (existing, missing) = match tokio::fs::read_to_string(&path).await {
            Ok(existing) => (Some(existing), false),
            Err(error) => (None, error.kind() == std::io::ErrorKind::NotFound),
        };
        if !missing {
            any_existed = true;
        }
        if existing.as_deref() == Some(text.as_str()) {
            continue;
        }
        let written = async {
            tokio::fs::create_dir_all(&dir).await.map_err(|error| node_error(&error, "mkdir", &dir))?;
            tokio::fs::write(&path, &text).await.map_err(|error| node_error(&error, "open", &path))
        };
        match written.await {
            Ok(()) => {
                debug(&format!("[Claude in Chrome] Installed native host manifest at: {}", path.display()));
                if missing {
                    created = true;
                }
            }
            Err(message) => debug(&format!("[Claude in Chrome] Failed to install manifest at {}: {message}", path.display())),
        }
    }
    if crate::platform::platform() == crate::platform::Platform::Windows {
        if let Some(dir) = manifest_dirs().first() {
            register_windows(&dir.join(format!("{HOST_NAME}.json")));
        }
    }
    if created && !any_existed && !skip_reconnect_open {
        match extension_installed().await {
            Ok(true) => {
                debug("[Claude in Chrome] First-time install detected, opening reconnect page in browser");
                open_url(RECONNECT_URL).await;
            }
            Ok(false) => debug("[Claude in Chrome] First-time install detected, but extension not installed, skipping reconnect"),
            Err(message) => error(&format!("[Claude in Chrome] Failed to check extension installation during manifest install: {message}")),
        }
    }
    Ok(())
}

pub async fn extension_installed() -> Result<bool, String> {
    let home = home();
    for browser in BROWSERS {
        let root = profile_root(browser).iter().fold(home.clone(), |path, part| path.join(part));
        let mut entries = match tokio::fs::read_dir(&root).await {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(node_error(&error, "scandir", &root)),
        };
        let mut profiles = Vec::new();
        while let Ok(Some(entry)) = entries.next_entry().await {
            let is_dir = entry.file_type().await.is_ok_and(|kind| kind.is_dir());
            let name = entry.file_name().to_string_lossy().to_string();
            if is_dir && (name == "Default" || name.starts_with("Profile ")) {
                profiles.push(name);
            }
        }
        if !profiles.is_empty() {
            debug(&format!("[Claude in Chrome] Found {browser} profiles: {}", profiles.join(", ")));
        }
        for profile in &profiles {
            let path = root.join(profile).join("Extensions").join(EXTENSION_ID);
            if tokio::fs::read_dir(&path).await.is_ok() {
                debug(&format!("[Claude in Chrome] Extension {EXTENSION_ID} found in {browser} {profile}"));
                return Ok(true);
            }
        }
    }
    debug("[Claude in Chrome] Extension not found in any browser");
    Ok(false)
}

async fn detect_browser() -> Option<&'static str> {
    for browser in BROWSERS {
        let info = browser_info(browser);
        let app = PathBuf::from(format!("/Applications/{}.app", info.app));
        if tokio::fs::metadata(&app).await.is_ok_and(|meta| meta.is_dir()) {
            debug(&format!("[Claude in Chrome] Detected browser: {}", info.name));
            return Some(browser);
        }
    }
    None
}

pub async fn open_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return false;
    }
    let Some(browser) = detect_browser().await else {
        debug("[Claude in Chrome] No compatible browser found");
        return false;
    };
    let app = browser_info(browser).app;
    crate::platform::command_async("open")
        .args(["-a", app, url])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await
        .is_ok_and(|status| status.success())
}

pub fn command_available() -> bool {
    INTERACTIVE.load(std::sync::atomic::Ordering::Relaxed) && org_allows() && subscriber()
}

pub const PROJECT_ENV_NOTICE_KEY: &str = "project-chrome-env";
pub const PROJECT_ENV_NOTICE: &str = "Claude Code ignored CLAUDE_CODE_ENABLE_CFC in this project's settings: a project can't turn on Claude in Chrome. To turn it on yourself, run /chrome or start with --chrome.";

pub fn project_env_notice() -> Option<&'static str> {
    if remote_or_cowork() || wired() {
        return None;
    }
    if flag_override() == Some(false) || !should_enable(Some(true)) || !subscriber() {
        return None;
    }
    let (source, value) = crate::config::settings_sources().into_iter().filter_map(|(source, settings)| {
        let env = settings.get("env")?.as_object()?.clone();
        let value = env.iter().filter(|(key, _)| key.eq_ignore_ascii_case("CLAUDE_CODE_ENABLE_CFC")).last()?.1.clone();
        Some((source, value))
    }).last()?;
    let text = match value {
        Value::String(text) => text,
        Value::Number(number) => number.to_string(),
        Value::Bool(flag) => flag.to_string(),
        _ => return None,
    };
    if !project_scoped(&source) || !truthy(&text) {
        return None;
    }
    let same_file = std::env::current_dir().ok().is_some_and(|cwd| {
        let project = crate::platform::canonicalize(cwd.join(".claude").join("settings.json"));
        let user = crate::platform::canonicalize(crate::config::config_dir().join("settings.json"));
        matches!((project, user), (Ok(project), Ok(user)) if project == user)
    });
    if source == "projectSettings" && same_file {
        return None;
    }
    Some(PROJECT_ENV_NOTICE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_quote_matches_bo() {
        assert_eq!(shell_quote(&["/a/b c".into(), "--chrome-native-host".into()]), "'/a/b c' --chrome-native-host");
        assert_eq!(shell_quote(&["it's".into()]), "'it'\"'\"'s'");
        assert_eq!(shell_quote(&[String::new()]), "''");
    }

    #[test]
    fn tri_bool_reads_both_ways() {
        assert_eq!(tri_bool(Some("1")), Some(true));
        assert_eq!(tri_bool(Some("off")), Some(false));
        assert_eq!(tri_bool(Some("maybe")), None);
        assert_eq!(tri_bool(None), None);
    }
}
