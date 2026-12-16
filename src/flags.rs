mod table;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};

use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reader {
    Cached,
    Safe,
    Pinned,
    Unset,
}

fn reader(key: &str) -> Reader {
    let find = |table: &[(&str, Reader, u64)]| table.binary_search_by(|(name, _, _)| (*name).cmp(key)).ok().map(|index| table[index].1);
    find(&table::DEFAULT_ON).or_else(|| find(&table::DEFAULT_OFF)).unwrap_or(Reader::Cached)
}

pub(crate) fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0 && !number.is_nan()),
        Value::String(text) => !text.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

pub(crate) fn on(key: &str) -> bool {
    match reader(key) {
        Reader::Safe => crate::config::growthbook_safe_gate(key, true),
        Reader::Cached => crate::config::growthbook_feature(key).map_or(true, |value| truthy(&value)),
        Reader::Pinned => crate::config::growthbook_pinned(key).map_or(true, |value| truthy(&value)),
        Reader::Unset => true,
    }
}

const MCP_SERVE_RESTRICTED: &str = "Error: claude mcp serve cannot enforce restricted mode, so it did not start. To serve every tool, start it without --restricted and set CLAUDE_CODE_RESTRICTED=0 in its environment (the program that starts it may have set the variable).";

pub(crate) fn mcp_serve_restricted_refusal() -> Option<&'static str> {
    let served_off = crate::config::growthbook_feature("tengu_wiggly_teacup") == Some(Value::Bool(false));
    (crate::config::restricted() && !served_off).then_some(MCP_SERVE_RESTRICTED)
}

static OTEL_HELPER_FAILURE: Mutex<Option<String>> = Mutex::new(None);
static OTEL_HELPER_ANNOUNCED: AtomicBool = AtomicBool::new(false);

pub(crate) fn note_otel_helper_failure(message: &str) {
    *OTEL_HELPER_FAILURE.lock().unwrap_or_else(|error| error.into_inner()) = Some(message.to_string());
}

pub(crate) fn otel_helper_notice() -> Option<String> {
    if OTEL_HELPER_ANNOUNCED.load(Ordering::SeqCst) || !on("tengu_quirky_teacup") {
        return None;
    }
    let failure = OTEL_HELPER_FAILURE.lock().unwrap_or_else(|error| error.into_inner()).clone()?;
    OTEL_HELPER_ANNOUNCED.store(true, Ordering::SeqCst);
    Some(format!("otelHeadersHelper failed; telemetry is not being exported. See /status: {}", display_text(&failure, 120)))
}

pub(crate) const OTEL_HELPER_NOTICE_KEY: &str = "otel-headers-helper-failed";
pub(crate) const OTEL_HELPER_NOTICE_MS: u64 = 30_000;

static ANSI: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"\x1b\[[\x30-\x3f]*[\x20-\x2f]*[\x40-\x7e]|\x1b[\]PX^_][^\x1b\x07]*(?:\x07|\x1b\\)").expect("escape pattern")
});
static OPEN_ESCAPE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"\x1b(?:[\]PX^_][^\x1b\x07]*\x1b?|\[[\x30-\x3f]*[\x20-\x2f]*)$").expect("open escape pattern"));
static WHOLE_CSI: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^\x1b\[[\x30-\x3f]*[\x20-\x2f]*[\x40-\x7e]").expect("csi pattern"));
static WHOLE_STRING: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^\x1b[\]PX^_][^\x1b\x07]*(?:\x07|\x1b\\)").expect("string escape pattern"));
static CONTROLS: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"[\p{Cc}\p{Cf}\x{2028}\x{2029}]+").expect("control pattern"));
static SPACES: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r" {2,}").expect("spaces pattern"));
static LONE_MARKS: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"(^|[\s\p{P}])\p{M}+").expect("mark pattern"));

fn cut_utf16(text: &str, max: usize) -> &str {
    let mut units = 0;
    for (index, c) in text.char_indices() {
        units += c.len_utf16();
        if units > max {
            return &text[..index];
        }
    }
    text
}

fn head(text: &str, max: usize) -> &str {
    let cut = cut_utf16(text, max.saturating_mul(8));
    if cut.len() == text.len() {
        return cut;
    }
    let Some(open) = OPEN_ESCAPE.find(cut) else { return cut };
    let rest = &text[open.start()..];
    let whole = if rest.as_bytes().get(1) == Some(&b'[') { WHOLE_CSI.is_match(rest) } else { WHOLE_STRING.is_match(rest) };
    if whole { &cut[..open.start()] } else { cut }
}

fn strip_escapes(text: &str) -> String {
    let mut current = text.to_string();
    for _ in 0..4 {
        let next = ANSI.replace_all(&current, "").into_owned();
        if next == current {
            break;
        }
        current = next;
    }
    current
}

pub(crate) fn display_text(text: &str, max: usize) -> String {
    let stripped = strip_escapes(head(text, max));
    let spaced = CONTROLS.replace_all(&stripped, " ");
    let single = SPACES.replace_all(&spaced, " ");
    let normalized = crate::unicode_norm::nfc(single.trim());
    let quoted: String = normalized
        .chars()
        .map(|c| if matches!(c, '`' | '\u{ff40}' | '\u{02cb}' | '\u{1fef}' | '\u{2035}') { '\'' } else { c })
        .collect();
    let marked = LONE_MARKS.replace_all(&quoted, "$1");
    let shown = cut_utf16(&marked, max);
    if shown.len() == marked.len() {
        marked.into_owned()
    } else {
        format!("{shown}\u{2026}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_is_sorted_for_lookup() {
        assert!(table::DEFAULT_ON.windows(2).all(|pair| pair[0].0 < pair[1].0));
        assert!(table::DEFAULT_OFF.windows(2).all(|pair| pair[0].0 < pair[1].0));
        assert!(table::DEFAULT_OFF.iter().all(|(key, _, _)| table::DEFAULT_ON.binary_search_by(|(name, _, _)| name.cmp(key)).is_err()));
    }

    #[test]
    fn a_gate_the_bundle_holds_in_a_constant_keeps_its_reader_and_default() {
        assert_eq!(reader("bot_protected_tengu_rosy_fog"), Reader::Safe);
        assert_eq!(reader("bot_protected_tengu_recursive_coral"), Reader::Safe);
        assert_eq!(reader("tengu_sorted_waterfall"), Reader::Unset);
        assert!(table::DEFAULT_OFF.iter().any(|(key, _, offset)| *key == "tengu_sorted_waterfall" && *offset == 326034168));
    }

    #[test]
    fn each_key_keeps_its_reader() {
        assert_eq!(reader("tengu_gentle_donut"), Reader::Safe);
        assert_eq!(reader("tengu_saffron_wren"), Reader::Cached);
        assert_eq!(reader("tengu_rippling_sketch"), Reader::Pinned);
        assert_eq!(reader("not_a_key"), Reader::Cached);
    }

    #[test]
    fn served_falsy_values_turn_a_cached_gate_off() {
        assert!(!truthy(&Value::from(0)));
        assert!(!truthy(&Value::from("")));
        assert!(truthy(&Value::from("off")));
        assert!(truthy(&serde_json::json!({})));
    }

    #[test]
    fn notice_text_is_flattened_and_cut() {
        assert_eq!(display_text("exited 3:\x1b[31m boom\x1b[0m\nnext  line", 120), "exited 3: boom next line");
        assert_eq!(display_text("use `rm`", 120), "use 'rm'");
        assert_eq!(display_text(&"x".repeat(130), 120), format!("{}\u{2026}", "x".repeat(120)));
        assert_eq!(display_text("\u{301}a. \u{301}b", 120), "a. b");
    }
}
