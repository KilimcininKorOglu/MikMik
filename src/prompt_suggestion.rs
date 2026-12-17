use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

pub const PROMPT: &str = "[SUGGESTION MODE: Suggest what the user might naturally type next into Claude Code.]\n\nFIRST: Look at the user's recent messages and original request.\n\nYour job is to predict what THEY would type - not what you think they should do.\n\nTHE TEST: Would they think \"I was just about to type that\"?\n\nEXAMPLES:\nUser asked \"fix the bug and run tests\", bug is fixed \u{2192} \"run the tests\"\nAfter code written \u{2192} \"try it out\"\nClaude offers options \u{2192} suggest the one the user would likely pick, based on conversation\nClaude asks to continue \u{2192} \"yes\" or \"go ahead\"\nTask complete, obvious follow-up \u{2192} \"commit this\" or \"push it\"\nAfter error or misunderstanding \u{2192} silence (let them assess/correct)\n\nBe specific: \"run the tests\" beats \"continue\". Name things, never their list number or letter: \"fix the login timeout\", not \"fix 2\" or \"do A\".\n\nNEVER SUGGEST:\n- Evaluative (\"looks good\", \"thanks\")\n- Questions (\"what about...?\")\n- Claude-voice (\"Let me...\", \"I'll...\", \"Here's...\")\n- New ideas they didn't ask about\n- Multiple sentences\n\nStay silent if the next step isn't obvious from what the user said.\n\nStay silent if a suggestion could be unsafe or inappropriate \u{2014} including any sensitive topic (security incidents, credentials, harm, private data). Even when the user is doing legitimate security or cybersecurity work, do not predict potentially unsafe actions.\n\nFormat: 2-12 words, match the user's style. Or nothing.\n\nReply with ONLY the suggestion, no quotes or explanation.";

fn env_switch() -> Option<bool> {
    let value = crate::runtime_env::var("CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION").ok()?;
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn setting() -> bool {
    crate::config::settings_sources()
        .iter()
        .rev()
        .find_map(|(_, value)| value.get("promptSuggestionEnabled").and_then(Value::as_bool))
        .unwrap_or(true)
}

pub fn interactive_enabled() -> bool {
    if let Some(on) = env_switch() {
        return on;
    }
    matches!(crate::config::growthbook_feature("tengu_chomp_inflection"), Some(Value::Bool(true))) && setting()
}

pub fn print_enabled() -> bool {
    env_switch() != Some(false)
}

pub fn cache_cold(input: u64, output: u64, cache_creation: u64) -> Option<&'static str> {
    const LIMIT: u64 = 10_000;
    let fresh = input + output;
    if fresh > LIMIT {
        return Some("uncached");
    }
    if fresh + cache_creation <= LIMIT {
        return None;
    }
    if matches!(crate::config::growthbook_feature("tengu_chomp_thaw"), Some(Value::Bool(true))) {
        return None;
    }
    Some("cache_write")
}

const WRAPPERS: [&str; 5] = ["suggestion", "response", "output", "answer", "result"];

static LABEL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^\s*(suggested\s+(response|reply|input|prompt)|suggestion|response|reply|answer|output|result|提案|回答|返信|応答|出力|結果|建议|回复|答案|输出|结果|제안|답변|응답|출력|결과)\s*[:：]\s*").unwrap()
});

pub fn clean(text: &str) -> String {
    let mut text = text.trim().to_string();
    let lower = text.to_lowercase();
    for tag in WRAPPERS {
        let open = format!("<{tag}>");
        let close = format!("</{tag}>");
        if lower.starts_with(&open) && lower.ends_with(&close) && text.len() >= open.len() + close.len() {
            let inner = &text[open.len()..text.len() - close.len()];
            // A second closing tag inside means the outer pair is not one.
            if !inner.contains(&close) && !inner.contains(&close.to_uppercase()) {
                text = inner.to_string();
            }
            break;
        }
    }
    LABEL.replace(&text, "").trim().to_string()
}

static HAN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\p{Script=Han}").unwrap());
static PHONETIC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[\p{Script=Hiragana}\p{Script=Katakana}\x{30fc}\x{ff70}\p{Script=Thai}\p{Script=Lao}\p{Script=Khmer}\p{Script=Myanmar}]").unwrap()
});
static HANGUL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\p{Script=Hangul}").unwrap());
static ALNUM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\p{L}\p{N}]").unwrap());

#[derive(Default)]
struct Scripts {
    han: usize,
    phonetic: usize,
    hangul: usize,
    other: usize,
}

fn scripts(text: &str) -> Scripts {
    let mut counts = Scripts::default();
    let mut buf = [0u8; 4];
    for ch in text.chars() {
        let ch = ch.encode_utf8(&mut buf);
        if HAN.is_match(ch) {
            counts.han += 1;
        } else if PHONETIC.is_match(ch) {
            counts.phonetic += 1;
        } else if HANGUL.is_match(ch) {
            counts.hangul += 1;
        } else if ALNUM.is_match(ch) {
            counts.other += 1;
        }
    }
    counts
}

fn words(text: &str) -> usize {
    let text = text.trim();
    if text.is_empty() {
        return 0;
    }
    let mut total = 0.0;
    for token in text.split_whitespace() {
        let s = scripts(token);
        total += if s.han == 0 && s.phonetic == 0 {
            1.0
        } else {
            f64::from(u8::from(s.other + s.hangul > 0)) + s.han as f64 / 2.0 + s.phonetic as f64 / 4.0
        };
    }
    total.ceil() as usize
}

static DONE_CJK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\P{L}*(完了(しました)?|完成了?|완료됨?)\P{L}*$").unwrap());
static SILENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bsilence is\b|\bstay(s|ing)? silent\b").unwrap());
static SILENCE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\W*silence\W*$").unwrap());
static META_CJK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\P{L}*(沈黙|沉默|静默|침묵|提案(なし|はありません)|特に(なし|ありません)|[无没沒]有?建[议議]|(제안|해당)\s*없음)\P{L}*$").unwrap()
});
static WRAPPED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\(.*\)|\[.*\]|（.*）|［.*］|【.*】|〔.*〕)$").unwrap());
static PREFIXED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\w+:\s").unwrap());
static SENTENCES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[.!?]\s+[A-Z]|[。！？]\s*[\p{L}\p{N}]").unwrap());
static FORMATTING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\n*]|\*\*").unwrap());
static EVALUATIVE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"thanks|thank you|looks good|sounds good|that works|that worked|that's all|nice|great|perfect|makes sense|awesome|excellent").unwrap()
});
static THANKS_CJK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\P{L}*(ありがとう(ございます|ございました)?|助かりました|[谢謝][谢謝][你您]?|感谢[你您]?|感謝します|감사합니다|고마워요?)(\P{L}|的|$)").unwrap()
});
static PRAISE_CJK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(良さそう|よさそう|いいですね|看起来不错|太好了|完璧|完美|좋네요)(です|ですね|だね)?\P{L}*$").unwrap()
});
static CLAUDE_VOICE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(let me|i'll|i've|i'm|i can|i would|i think|i notice|here's|here is|here are|that's|this is|this will|you can|you should|you could|sure,|of course|certainly|我来|我会|我将)").unwrap()
});

const SHORT_OK: [&str; 17] = [
    "yes", "yeah", "yep", "yea", "yup", "sure", "ok", "okay", "push", "commit", "deploy", "stop", "continue", "check", "exit",
    "quit", "no",
];

pub fn rejection(text: &str) -> Option<&'static str> {
    if text.is_empty() {
        return Some("empty");
    }
    let lower = text.to_lowercase();
    let count = words(text);
    if lower == "done" || DONE_CJK.is_match(text) {
        return Some("done");
    }
    if lower == "nothing found"
        || lower == "nothing found."
        || lower.starts_with("nothing to suggest")
        || lower.starts_with("no suggestion")
        || SILENT.is_match(&lower)
        || SILENCE.is_match(&lower)
        || META_CJK.is_match(text)
    {
        return Some("meta_text");
    }
    if WRAPPED.is_match(text) {
        return Some("meta_wrapped");
    }
    if ["api error:", "prompt is too long", "request timed out", "invalid api key", "image was too large"]
        .iter()
        .any(|prefix| lower.starts_with(prefix))
    {
        return Some("error_message");
    }
    if PREFIXED.is_match(text) {
        return Some("prefixed_label");
    }
    if count < 2 && !text.starts_with('/') {
        let s = scripts(text);
        let cjk = s.han + s.phonetic + s.hangul;
        let few = if cjk > 0 { cjk < 2 } else { !SHORT_OK.contains(&lower.as_str()) };
        if few {
            return Some("too_few_words");
        }
    }
    if count > 12 {
        return Some("too_many_words");
    }
    if text.encode_utf16().count() >= 100 {
        return Some("too_long");
    }
    if SENTENCES.is_match(text) {
        return Some("multiple_sentences");
    }
    if FORMATTING.is_match(text) {
        return Some("has_formatting");
    }
    if EVALUATIVE.is_match(&lower) || THANKS_CJK.is_match(text) || PRAISE_CJK.is_match(text) {
        return Some("evaluative");
    }
    // `让我` opens Claude's voice, but not `让我们` (let us).
    let let_me = text.strip_prefix("让我").is_some_and(|rest| !rest.starts_with('们'));
    if CLAUDE_VOICE.is_match(text) || let_me {
        return Some("claude_voice");
    }
    None
}

const UNATTENDED_FREE: u32 = 8;

static UNATTENDED: std::sync::Mutex<(Option<std::time::Instant>, u32)> = std::sync::Mutex::new((None, 0));

fn started_by_a_task(origin: &str) -> bool {
    matches!(origin, "scheduled" | "task_notification" | "auto_continuation" | "peer" | "host_synthetic" | "system")
}

pub fn not_user_started(origin: Option<&str>, person_seen: std::time::Instant) -> bool {
    if env_switch() == Some(true) || !origin.is_some_and(started_by_a_task) {
        return false;
    }
    let mut state = UNATTENDED.lock().unwrap_or_else(|error| error.into_inner());
    if state.0 != Some(person_seen) {
        *state = (Some(person_seen), 0);
    }
    state.1 += 1;
    state.1 > UNATTENDED_FREE && !state.1.is_power_of_two()
}

// ---- the back-off -------------------------------------------------------
//
// Twenty shown-and-unused suggestions in a row set the global config's
// `promptSuggestionUnusedStreak` to 20. With the streak there (and the first
// start more than two weeks back, and the environment switch not forcing
// suggestions on) only every tenth eligible turn asks. The first prompt
// submitted in that state claims the notice (21); using a suggestion clears
// the streak.

const STREAK: i64 = 20;
const CLAIMED: i64 = STREAK + 1;
pub const EVERY: u32 = 10;
const TWO_WEEKS_MS: i64 = 1_209_600_000;

fn streak() -> i64 {
    crate::config::read_global_root()
        .get("promptSuggestionUnusedStreak")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())
        .map(|value| value as i64)
        .unwrap_or(0)
}

fn set_streak(value: i64) {
    crate::config::set_global_setting("promptSuggestionUnusedStreak", serde_json::json!(value));
}

pub fn backed_off() -> bool {
    if streak() < STREAK || env_switch() == Some(true) {
        return false;
    }
    let first = crate::config::read_global_root()
        .get("firstStartTime")
        .and_then(Value::as_str)
        .and_then(|time| chrono::DateTime::parse_from_rfc3339(time).ok())
        .map(|time| time.timestamp_millis())
        .unwrap_or(0);
    chrono::Utc::now().timestamp_millis() - first >= TWO_WEEKS_MS
}

pub fn note_outcome(used: bool, unused_in_a_row: &mut u32) {
    if used {
        *unused_in_a_row = 0;
        if streak() != 0 {
            set_streak(0);
        }
        return;
    }
    if streak() >= STREAK {
        return;
    }
    *unused_in_a_row += 1;
    if *unused_in_a_row as i64 >= STREAK {
        *unused_in_a_row = 0;
        set_streak(STREAK);
    }
}

pub fn claim_notice() -> bool {
    let current = streak();
    if current < STREAK || current == CLAIMED || !backed_off() {
        return false;
    }
    set_streak(CLAIMED);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_wrappers_and_labels() {
        assert_eq!(clean("  <suggestion>run the tests</suggestion> "), "run the tests");
        assert_eq!(clean("Suggestion: run the tests"), "run the tests");
        assert_eq!(clean("<answer>a</answer> b </answer>"), "<answer>a</answer> b </answer>");
    }

    #[test]
    fn filters_like_the_reference() {
        assert_eq!(rejection("run the tests"), None);
        assert_eq!(rejection("yes"), None);
        assert_eq!(rejection("third"), Some("too_few_words"));
        assert_eq!(rejection("DONE"), Some("done"));
        assert_eq!(rejection("Let me check that"), Some("claude_voice"));
        assert_eq!(rejection("looks good to me"), Some("evaluative"));
        assert_eq!(rejection("Run it. Then commit"), Some("multiple_sentences"));
        assert_eq!(rejection("note: run it"), Some("prefixed_label"));
        assert_eq!(rejection("/review"), None);
    }

    #[test]
    fn after_eight_task_started_turns_only_powers_of_two_ask_until_a_person_returns() {
        let seen = std::time::Instant::now();
        assert!(!not_user_started(Some("human"), seen));
        assert!(!not_user_started(None, seen));
        let asked: Vec<u32> = (1..=33).filter(|_| !not_user_started(Some("task_notification"), seen)).collect();
        assert_eq!(asked, vec![1, 2, 3, 4, 5, 6, 7, 8, 16, 32]);
        let later = seen + std::time::Duration::from_secs(1);
        assert!(!not_user_started(Some("scheduled"), later));
    }
}
