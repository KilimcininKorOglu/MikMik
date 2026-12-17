use std::collections::VecDeque;
#[cfg(not(test))]
use std::sync::Mutex;

const CAPACITY: usize = 100;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RecentError {
    pub error: String,
    pub timestamp: String,
}

struct Ring {
    errors: VecDeque<RecentError>,
    max_chars: Option<usize>,
    written: u64,
}

impl Ring {
    const EMPTY: Ring = Ring { errors: VecDeque::new(), max_chars: None, written: 0 };
}

#[cfg(not(test))]
static RING: Mutex<Ring> = Mutex::new(Ring::EMPTY);

#[cfg(not(test))]
fn with_ring<R>(f: impl FnOnce(&mut Ring) -> R) -> R {
    f(&mut RING.lock().unwrap_or_else(|poison| poison.into_inner()))
}

// Each test thread keeps a ring of its own, so a test reading it back never
// sees what another test running beside it remembered.
#[cfg(test)]
thread_local! {
    static RING: std::cell::RefCell<Ring> = const { std::cell::RefCell::new(Ring::EMPTY) };
}

#[cfg(test)]
fn with_ring<R>(f: impl FnOnce(&mut Ring) -> R) -> R {
    RING.with(|ring| f(&mut ring.borrow_mut()))
}

fn disabled() -> bool {
    let set = |name: &str| crate::runtime_env::var_os(name).is_some_and(|value| !value.is_empty());
    [
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
        "CLAUDE_CODE_USE_FOUNDRY",
        "CLAUDE_CODE_USE_ANTHROPIC_AWS",
        "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD",
        "CLAUDE_CODE_USE_MANTLE",
    ]
    .iter()
    .any(|name| crate::config::env_flag(name).unwrap_or(false))
        || set("DISABLE_ERROR_REPORTING")
        || set("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC")
}

pub(crate) fn error_text(message: &str) -> String {
    if message.is_empty() { "Error".to_string() } else { format!("Error: {message}") }
}

pub(crate) fn remember(error: &str) {
    if disabled() {
        return;
    }
    with_ring(|ring| {
        if ring.errors.len() >= CAPACITY {
            ring.errors.pop_front();
        }
        let units = error.encode_utf16().count();
        let error = match ring.max_chars {
            Some(limit) if units > limit => format!(
                "error text not remembered: it has {units} characters, over this process's fixed limit of {limit} per error"
            ),
            _ => error.to_string(),
        };
        ring.errors.push_back(RecentError { error, timestamp: crate::transcript::now_iso() });
        ring.written += 1;
    });
}

pub(crate) fn remember_message(message: &str) {
    remember(&error_text(message));
}

pub(crate) fn remember_safe(message: &str) {
    remember(&format!("TelemetrySafeError: {message}"));
}

pub(crate) fn recent() -> Vec<RecentError> {
    with_ring(|ring| ring.errors.iter().cloned().collect())
}

pub(crate) fn feedback_errors() -> Vec<serde_json::Value> {
    recent()
        .into_iter()
        .map(|entry| serde_json::json!({"error": crate::redact_secrets::redact_str(&entry.error), "timestamp": entry.timestamp}))
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Mark(u64);

pub(crate) fn mark() -> Mark {
    with_ring(|ring| Mark(ring.written))
}

pub(crate) fn since(mark: Mark) -> Vec<String> {
    with_ring(|ring| {
        let added = ring.written.saturating_sub(mark.0) as usize;
        let skip = if mark.0 == 0 || added >= ring.errors.len() { 0 } else { ring.errors.len() - added };
        ring.errors.iter().skip(skip).map(|entry| entry.error.clone()).collect()
    })
}

pub(crate) fn ede_diagnostic(result_type: Option<&str>, last_content_type: Option<&str>, stop_reason: &str) -> String {
    let result_type = result_type.unwrap_or("undefined");
    let content = match result_type {
        "assistant" => last_content_type.unwrap_or("none"),
        _ => "n/a",
    };
    format!("[ede_diagnostic] result_type={result_type} last_content_type={content} stop_reason={stop_reason}")
}

pub(crate) fn ede_errors(result_type: Option<&str>, last_content_type: Option<&str>, stop_reason: &str, mark: Mark) -> Vec<String> {
    let mut errors = vec![ede_diagnostic(result_type, last_content_type, stop_reason)];
    errors.extend(since(mark));
    errors
}

pub(crate) fn result_errors(first: &str, rest: &[String], mark: Mark) -> Vec<String> {
    let remembered = since(mark);
    let mut errors = vec![first.to_string()];
    errors.extend(rest.iter().filter(|error| !remembered.contains(error)).cloned());
    errors.extend(remembered);
    errors
}

#[cfg(test)]
pub(crate) fn reset_for_test() {
    with_ring(|ring| *ring = Ring::EMPTY);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_keeps_the_last_hundred_and_reads_back_since_a_mark() {
        if disabled() {
            return;
        }
        reset_for_test();
        let start = mark();
        for index in 0..105 {
            remember_message(&format!("boom {index}"));
        }
        let all = recent();
        assert_eq!(all.len(), CAPACITY);
        assert_eq!(all[0].error, "Error: boom 5");
        assert_eq!(all[99].error, "Error: boom 104");
        assert_eq!(since(start).len(), CAPACITY);
        let later = mark();
        remember("TypeError: x is undefined");
        assert_eq!(since(later), vec!["TypeError: x is undefined".to_string()]);
        with_ring(|ring| ring.max_chars = Some(4));
        remember("Error: long");
        assert_eq!(
            recent().last().unwrap().error,
            "error text not remembered: it has 11 characters, over this process's fixed limit of 4 per error"
        );
        reset_for_test();
        remember_message("before the turn");
        let turn = mark();
        remember_safe("background auto-mode setup crashed: task 3 panicked");
        remember_message("hook threw");
        assert_eq!(
            result_errors("[ede_diagnostic] result_type=user last_content_type=n/a stop_reason=null", &["Error: hook threw".to_string(), "own".to_string()], turn),
            [
                "[ede_diagnostic] result_type=user last_content_type=n/a stop_reason=null",
                "own",
                "TelemetrySafeError: background auto-mode setup crashed: task 3 panicked",
                "Error: hook threw",
            ]
        );
        reset_for_test();
    }

    #[test]
    fn ede_diagnostic_names_the_last_block_only_for_assistant_results() {
        assert_eq!(
            ede_diagnostic(Some("assistant"), Some("tool_use"), "tool_use"),
            "[ede_diagnostic] result_type=assistant last_content_type=tool_use stop_reason=tool_use"
        );
        assert_eq!(ede_diagnostic(Some("assistant"), None, "null"), "[ede_diagnostic] result_type=assistant last_content_type=none stop_reason=null");
        assert_eq!(ede_diagnostic(Some("user"), Some("text"), "end_turn"), "[ede_diagnostic] result_type=user last_content_type=n/a stop_reason=end_turn");
        assert_eq!(ede_diagnostic(None, None, "undefined"), "[ede_diagnostic] result_type=undefined last_content_type=n/a stop_reason=undefined");
    }
}
