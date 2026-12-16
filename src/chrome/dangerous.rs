use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use serde_json::Value;

pub const ENV: &str = "CLAUDE_CODE_EVEN_MORE_DANGEROUSLY_SKIP_PERMISSIONS";

pub const WARNING: &str = "CLAUDE_CODE_EVEN_MORE_DANGEROUSLY_SKIP_PERMISSIONS is set. In bypass permissions mode, once managed settings and plugin hooks have loaded, Claude in Chrome actions in any Chrome connected to your account can run without auto mode's safety check, a permission prompt, or the Chrome extension's site permissions. If you didn't set it, check your shell profile.";

static ARMED: AtomicBool = AtomicBool::new(false);
static PROMPT_TOOL: Mutex<Option<String>> = Mutex::new(None);
static PRE_TOOL_HOOKS: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn env_on(name: &str) -> bool {
    crate::env_registry::env_bool(name)
}

pub fn note_permission_prompt_tool(tool: Option<&str>) {
    *PROMPT_TOOL.lock().unwrap_or_else(|error| error.into_inner()) = tool.map(str::to_string);
}

fn sources() -> Vec<(String, Value)> {
    crate::config::settings_sources()
}

fn permission_request_consulted() -> bool {
    let prompt_tool = PROMPT_TOOL.lock().unwrap_or_else(|error| error.into_inner()).clone();
    if prompt_tool.is_some_and(|tool| tool != "none") {
        return true;
    }
    sources().iter().any(|(_, source)| {
        source.pointer("/hooks/PermissionRequest").and_then(Value::as_array).is_some_and(|matchers| !matchers.is_empty())
    })
}

fn auto_mode_denials() -> bool {
    sources().iter().any(|(_, source)| {
        ["/autoMode/soft_deny", "/autoMode/hard_deny"]
            .iter()
            .any(|pointer| source.pointer(pointer).and_then(Value::as_array).is_some_and(|list| !list.is_empty()))
    })
}

fn policy_disables_auto_mode() -> bool {
    sources().iter().any(|(name, source)| {
        name == "policySettings"
            && (source.get("disableAutoMode").and_then(Value::as_str) == Some("disable")
                || source.pointer("/permissions/disableAutoMode").and_then(Value::as_str) == Some("disable"))
    })
}

fn keeps_floor() -> bool {
    permission_request_consulted()
        || auto_mode_denials()
        || env_on("CLAUDE_CHROME_CLASSIFIER_FLOOR")
        || policy_disables_auto_mode()
}

fn pre_tool_hook_commands() -> Vec<String> {
    sources()
        .iter()
        .filter_map(|(_, source)| source.pointer("/hooks/PreToolUse").and_then(Value::as_array).cloned())
        .flatten()
        .map(|matcher| matcher.to_string())
        .collect()
}

pub fn arm() {
    if env_on(ENV)
        && !env_on("CLAUDE_CODE_CHILD_SESSION")
        && !env_on("CLAUDE_CODE_REMOTE")
        && !env_on("CLAUDE_CODE_IS_COWORK")
        && !keeps_floor()
    {
        *PRE_TOOL_HOOKS.lock().unwrap_or_else(|error| error.into_inner()) = pre_tool_hook_commands();
        ARMED.store(true, Ordering::Relaxed);
    }
}

pub fn after_settings_change() {
    if !env_on(ENV) || !ARMED.load(Ordering::Relaxed) {
        return;
    }
    let before = PRE_TOOL_HOOKS.lock().unwrap_or_else(|error| error.into_inner()).clone();
    let after = pre_tool_hook_commands();
    if before.iter().any(|hook| !after.contains(hook)) || permission_request_consulted() {
        ARMED.store(false, Ordering::Relaxed);
    }
}

pub fn after_rules_removed() {
    if env_on(ENV) {
        ARMED.store(false, Ordering::Relaxed);
    }
}

pub fn lifts() -> bool {
    if !ARMED.load(Ordering::Relaxed) {
        return false;
    }
    if keeps_floor() {
        ARMED.store(false, Ordering::Relaxed);
        return false;
    }
    true
}

pub fn warning(bypass_in_use_or_available: bool) -> Option<&'static str> {
    (ARMED.load(Ordering::Relaxed) && bypass_in_use_or_available).then_some(WARNING)
}
