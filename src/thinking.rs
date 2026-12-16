use std::sync::atomic::{AtomicU8, Ordering};

use serde_json::{json, Value};

const UNREAD: u8 = 0;
const OFF: u8 = 1;
const ON: u8 = 2;

static SESSION: AtomicU8 = AtomicU8::new(UNREAD);

fn off_at_start() -> Option<&'static str> {
    if let Some(tokens) = crate::env_registry::env_int("MAX_THINKING_TOKENS") {
        return (tokens <= 0).then_some("MAX_THINKING_TOKENS");
    }
    crate::config::setting_by_source("alwaysThinkingEnabled")
        .last()
        .is_some_and(|(_, value)| *value == Value::Bool(false))
        .then_some("alwaysThinkingEnabled")
}

fn default_enabled() -> bool {
    off_at_start().is_none()
}

pub fn session_enabled() -> bool {
    match SESSION.load(Ordering::Relaxed) {
        ON => true,
        OFF => false,
        _ => {
            let on = default_enabled();
            let _ = SESSION.compare_exchange(UNREAD, if on { ON } else { OFF }, Ordering::Relaxed, Ordering::Relaxed);
            SESSION.load(Ordering::Relaxed) == ON
        }
    }
}

pub fn set_session_enabled(on: bool) {
    SESSION.store(if on { ON } else { OFF }, Ordering::Relaxed);
}

fn identity(model: &str) -> String {
    crate::model::family_alias(model).map(str::to_string).unwrap_or_else(|| crate::model::canonical(model))
}

pub fn always_on(model: &str) -> bool {
    let id = identity(model);
    crate::model::has_capability(&id, "rejects_disabled_thinking") == Some(true) && crate::model::rejects_disabled_thinking(&id)
}

#[derive(Clone, Copy, Default)]
struct HostBudget {
    tokens: Option<f64>,
    display: Option<&'static str>,
}

static HOST_BUDGET: std::sync::Mutex<HostBudget> = std::sync::Mutex::new(HostBudget { tokens: None, display: None });

pub fn set_host_budget(tokens: Option<Option<u64>>, display: Option<Option<&str>>) {
    let mut held = HOST_BUDGET.lock().unwrap_or_else(|error| error.into_inner());
    if let Some(tokens) = tokens {
        held.tokens = tokens.map(|tokens| tokens as f64);
    }
    if let Some(display) = display {
        held.display = match display {
            Some("summarized") => Some("summarized"),
            Some("highlights") => Some("highlights"),
            _ => None,
        };
    }
}

fn budget_tokens(asked: Option<f64>, ceiling: f64) -> Value {
    let tokens = asked.filter(|tokens| *tokens > 0.0).map_or(ceiling, |tokens| tokens.max(1024.0).min(ceiling));
    if tokens.fract() == 0.0 { json!(tokens as u64) } else { json!(tokens) }
}

pub fn set_from_cli(thinking: Option<&str>, max_tokens: Option<f64>, display: Option<&str>) {
    let mut held = HOST_BUDGET.lock().unwrap_or_else(|error| error.into_inner());
    let mut disabled = false;
    match thinking {
        Some("adaptive" | "enabled") => set_session_enabled(true),
        Some("disabled") => {
            set_session_enabled(false);
            disabled = true;
        }
        _ => {
            let asked = crate::env_registry::env_int("MAX_THINKING_TOKENS").map(|tokens| tokens as f64).or(max_tokens);
            if let Some(tokens) = asked {
                if tokens > 0.0 {
                    held.tokens = Some(tokens);
                } else if tokens == 0.0 {
                    held.tokens = Some(0.0);
                    set_session_enabled(false);
                }
            }
        }
    }
    if !disabled {
        held.display = match display {
            Some("summarized") => Some("summarized"),
            Some("omitted") => Some("omitted"),
            Some("highlights") => Some("highlights"),
            _ => None,
        };
    }
}

pub fn enabled(model: &str) -> bool {
    session_enabled() || always_on(model)
}

pub fn always_on_reason(model: &str) -> Option<String> {
    if !always_on(model) {
        return None;
    }
    let id = identity(model);
    Some(format!("Thinking can't be turned off for {}", crate::model::display(&id).unwrap_or(id)))
}

fn env_truthy(name: &str) -> bool {
    crate::env_registry::env_bool(name)
}

pub fn request_field(model: &str, max_tokens: u32, display: Value) -> Option<Value> {
    if !crate::model::supports_thinking(model) || env_truthy("CLAUDE_CODE_DISABLE_THINKING") {
        return None;
    }
    let held = *HOST_BUDGET.lock().unwrap_or_else(|error| error.into_inner());
    let display = held.display.map_or(display, |shown| json!(shown));
    let adaptive = crate::model::adaptive_thinking(model);
    // A host's `set_max_thinking_tokens`: zero turns thinking off, a number
    // sets the budget of a budgeted model; an adaptive one takes neither.
    if !adaptive && held.tokens == Some(0.0) {
        return Some(json!({ "type": "disabled" }));
    }
    if enabled(model) {
        return Some(if adaptive {
            json!({ "type": "adaptive", "display": display })
        } else {
            json!({
                "budget_tokens": budget_tokens(held.tokens, f64::from(crate::model::thinking_budget(model, max_tokens))),
                "type": "enabled",
                "display": display,
            })
        });
    }
    (crate::tips::provider() == "firstParty" && !crate::model::rejects_disabled_thinking(&identity(model)))
        .then(|| json!({ "type": "disabled" }))
}

pub fn held_effort(model: &str, thinking: Option<&Value>, level: String) -> String {
    let disabled = thinking.and_then(|thinking| thinking.get("type")).and_then(Value::as_str) == Some("disabled");
    let id = identity(model);
    let caps = crate::model::has_capability(&id, "thinking_disabled_effort_cap") == Some(true) || id == "claude-opus-5";
    if disabled && caps && matches!(level.as_str(), "xhigh" | "max") {
        "high".to_string()
    } else {
        level
    }
}

pub fn effort_refused_text(message: &str) -> Option<String> {
    const LEAD: &str = "effort '";
    const TAIL: &str = "' is not supported when thinking is disabled";
    let lower = message.to_ascii_lowercase();
    let mut from = 0;
    let effort = loop {
        let start = from + lower[from..].find(LEAD)? + LEAD.len();
        let len = lower[start..].bytes().take_while(u8::is_ascii_lowercase).count();
        if len > 0 && lower[start + len..].starts_with(TAIL) {
            break &message[start..start + len];
        }
        from = start;
    };
    let lower_effort = if crate::builtin_agents::print_mode() {
        "use --effort high (or the effortLevel setting)"
    } else {
        "run /effort high to continue"
    };
    let back_on = match off_at_start() {
        Some("MAX_THINKING_TOKENS") => "unset MAX_THINKING_TOKENS=0",
        Some(_) => "remove \"alwaysThinkingEnabled\": false from settings",
        None => "start the session without thinking disabled",
    };
    Some(format!(
        "API Error: Effort '{effort}' isn't available with thinking turned off on this model \u{b7} {lower_effort}, or turn thinking back on ({back_on})"
    ))
}

pub fn needs_newer_version(message: &str) -> bool {
    static RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"\bClaude Code \S+ (?:does not support this model; version \S+ or newer is required|is older than the minimum version required by your organization's policy|or later is required for your organization)").unwrap()
    });
    RE.is_match(message)
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn models_that_refuse_disabled_thinking_keep_it_on() {
        assert!(always_on("claude-opus-5-5"));
        assert!(always_on("haiku"));
        assert!(!always_on("claude-opus-5"));
        assert!(!always_on("claude-haiku-4-5"));
        assert!(!always_on("claude-unknown-9"));
        assert_eq!(always_on_reason("haiku").as_deref(), Some("Thinking can't be turned off for Haiku 5.5"));
        assert_eq!(always_on_reason("claude-haiku-4-5"), None);
    }

    #[test]
    fn effort_is_held_only_beside_disabled_thinking_on_capped_models() {
        let off = json!({"type": "disabled"});
        assert_eq!(held_effort("claude-opus-5", Some(&off), "xhigh".into()), "high");
        assert_eq!(held_effort("claude-opus-5", Some(&off), "medium".into()), "medium");
        assert_eq!(held_effort("claude-opus-5", None, "max".into()), "max");
        assert_eq!(held_effort("claude-haiku-4-5", Some(&off), "max".into()), "max");
    }

    #[test]
    fn a_budget_is_held_between_1024_and_the_ceiling() {
        assert_eq!(budget_tokens(None, 31999.0), json!(31999));
        assert_eq!(budget_tokens(Some(100.0), 31999.0), json!(1024));
        assert_eq!(budget_tokens(Some(40000.0), 31999.0), json!(31999));
        assert_eq!(budget_tokens(Some(5000.7), 31999.0), json!(5000.7));
        assert_eq!(budget_tokens(Some(-5.0), 31999.0), json!(31999));
    }

    #[test]
    fn reads_the_effort_the_api_refused() {
        let text = effort_refused_text("output_config: Effort 'xhigh' is not supported when thinking is disabled").unwrap();
        assert!(text.starts_with("API Error: Effort 'xhigh' isn't available with thinking turned off on this model \u{b7} "));
        assert_eq!(effort_refused_text("effort 'high' is fine"), None);
    }
}
