use std::sync::Mutex;

use regex::Regex;

pub const REMINDER: &str = "The user included the keyword \"ultrathink\", requesting deeper reasoning on this turn. Reason as thoroughly as the task warrants.";

pub fn enabled() -> bool {
    !crate::env_registry::env_bool("CLAUDE_CODE_DISABLE_ULTRATHINK")
        && crate::config::growthbook_gate("tengu_turtle_carbon")
}

fn word() -> &'static Regex {
    static WORD: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    WORD.get_or_init(|| Regex::new(r"(?i)(?-u:\b)ultrathink(?-u:\b)").expect("ultrathink pattern"))
}

pub fn plain_keyword(text: &str) -> bool {
    word().is_match(text)
}

pub fn reminder_for(prompt: &str) -> Option<&'static str> {
    (enabled() && plain_keyword(prompt)).then_some(REMINDER)
}

pub fn typed_keyword(text: &str) -> Vec<(usize, usize)> {
    typed_word(text, word())
}

pub fn typed_ultracode(text: &str) -> Vec<(usize, usize)> {
    static WORD: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    typed_word(text, WORD.get_or_init(|| Regex::new(r"(?i)(?-u:\b)ultracode(?-u:\b)").expect("ultracode pattern")))
}

pub fn typed_ultrareview(text: &str) -> Vec<(usize, usize)> {
    static WORD: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r"(?i)(?-u:\b)ultrareview(?-u:\b)").expect("ultrareview pattern"));
    typed_word(text, &WORD)
}

fn typed_word(text: &str, word: &Regex) -> Vec<(usize, usize)> {
    if !word.is_match(text) || text.starts_with('/') {
        return Vec::new();
    }
    let chars: Vec<char> = text.chars().collect();
    let word_char = |c: Option<&char>| c.is_some_and(|c| c.is_alphanumeric() || *c == '_');
    let close = |open: char| match open {
        '`' => Some('`'),
        '"' => Some('"'),
        '<' => Some('>'),
        '{' => Some('}'),
        '[' => Some(']'),
        '(' => Some(')'),
        '\'' => Some('\''),
        _ => None,
    };
    let mut regions: Vec<(usize, usize)> = Vec::new();
    let mut open: Option<char> = None;
    let mut start = 0;
    for (at, &c) in chars.iter().enumerate() {
        if let Some(opener) = open {
            if opener == '[' && c == '[' {
                start = at;
                continue;
            }
            if Some(c) != close(opener) {
                continue;
            }
            if opener == '\'' && word_char(chars.get(at + 1)) {
                continue;
            }
            regions.push((start, at + 1));
            open = None;
        } else if (c == '<' && chars.get(at + 1).is_some_and(|next| next.is_ascii_alphabetic() || *next == '/'))
            || (c == '\'' && !word_char(at.checked_sub(1).and_then(|before| chars.get(before))))
            || (c != '<' && c != '\'' && close(c).is_some())
        {
            open = Some(c);
            start = at;
        }
    }
    let mut found = Vec::new();
    let mut regions = regions.into_iter().peekable();
    let (mut byte, mut scalar) = (0, 0);
    for hit in word.find_iter(text) {
        let first = scalar + text[byte..hit.start()].chars().count();
        let last = first + hit.as_str().chars().count();
        (byte, scalar) = (hit.end(), last);
        while regions.next_if(|&(_, to)| to <= first).is_some() {}
        if regions.peek().is_some_and(|&(from, _)| from <= first) {
            continue;
        }
        let before = first.checked_sub(1).and_then(|at| chars.get(at));
        let after = chars.get(last);
        if matches!(before, Some('/' | '\\' | '-')) || matches!(after, Some('/' | '\\' | '-' | '?')) {
            continue;
        }
        if after == Some(&'.') && word_char(chars.get(last + 1)) {
            continue;
        }
        found.push((first, last));
    }
    found
}

fn model_can_reach_xhigh(model: &str) -> bool {
    crate::model::supports_effort(model)
        && crate::model::supports_xhigh(model)
        && crate::runtime_env::var("CLAUDE_CODE_EFFORT_LEVEL").map_or(true, |value| value.is_empty())
}

pub fn available(model: &str, interactive: bool) -> bool {
    enabled() && interactive && model_can_reach_xhigh(model)
}

pub fn available_to_host(model: &str) -> bool {
    let interactive = crate::transcript::interactive();
    let entry = crate::tools::ask_schema::entrypoint();
    enabled()
        && (interactive || entry == "claude-vscode" || crate::code_mode::startup::desktop_host())
        && model_can_reach_xhigh(model)
}

static MODEL: Mutex<String> = Mutex::new(String::new());

pub fn note_model(model: &str) {
    let mut held = MODEL.lock().unwrap_or_else(|error| error.into_inner());
    if held.as_str() != model {
        *held = model.to_string();
    }
}

pub fn submitted_words(text: &str) -> Vec<(usize, usize)> {
    let model = MODEL.lock().unwrap_or_else(|error| error.into_inner()).clone();
    if model.is_empty() || !available(&model, true) {
        return Vec::new();
    }
    typed_keyword(text)
}

pub fn raises(model: &str, session_effort: &str) -> bool {
    available(model, true) && matches!(session_effort, "low" | "medium" | "high")
}

static TURN_EFFORT: Mutex<Option<&'static str>> = Mutex::new(None);

struct Noted {
    text: String,
    in_environment: bool,
}

static NOTED: Mutex<Option<Noted>> = Mutex::new(None);

pub fn note_prompt(text: String, in_environment: bool) {
    crate::effort_command::note_typed_prompt(&text);
    *NOTED.lock().unwrap_or_else(|error| error.into_inner()) = Some(Noted { text, in_environment });
}

pub fn take_later_reminder() -> Option<&'static str> {
    let noted = NOTED.lock().unwrap_or_else(|error| error.into_inner()).take()?;
    if noted.in_environment {
        return None;
    }
    reminder_for(&noted.text)
}

pub fn raise_next_turn() {
    *TURN_EFFORT.lock().unwrap_or_else(|error| error.into_inner()) = Some("xhigh");
}

pub fn take_turn_effort() -> Option<&'static str> {
    TURN_EFFORT.lock().unwrap_or_else(|error| error.into_inner()).take()
}

pub struct TurnEffort<'a> {
    effort: &'a std::sync::Mutex<String>,
    raised: &'static str,
    session: String,
}

static RAISED: Mutex<Option<(&'static str, String)>> = Mutex::new(None);

impl<'a> TurnEffort<'a> {
    pub fn begin(effort: &'a std::sync::Mutex<String>, raised: &'static str) -> Self {
        let mut level = effort.lock().unwrap_or_else(|error| error.into_inner());
        let session = std::mem::replace(&mut *level, raised.to_string());
        *RAISED.lock().unwrap_or_else(|error| error.into_inner()) = Some((raised, session.clone()));
        Self { effort, raised, session }
    }
}

impl Drop for TurnEffort<'_> {
    fn drop(&mut self) {
        let mut level = self.effort.lock().unwrap_or_else(|error| error.into_inner());
        *RAISED.lock().unwrap_or_else(|error| error.into_inner()) = None;
        // A level the user chose while the turn ran stays.
        if level.as_str() == self.raised {
            *level = std::mem::take(&mut self.session);
        }
    }
}

pub fn session_level(effort: &std::sync::Mutex<String>) -> String {
    let level = effort.lock().unwrap_or_else(|error| error.into_inner()).clone();
    match &*RAISED.lock().unwrap_or_else(|error| error.into_inner()) {
        Some((raised, session)) if level == *raised => session.clone(),
        _ => level,
    }
}

static LAST_EFFORT: Mutex<Option<String>> = Mutex::new(None);

pub fn effort_changed(effort: &str) -> bool {
    let mut last = LAST_EFFORT.lock().unwrap_or_else(|error| error.into_inner());
    let changed = last.as_deref().is_some_and(|previous| previous != effort);
    *last = Some(effort.to_string());
    changed
}

static CLAIM: Mutex<Option<String>> = Mutex::new(None);

pub fn note_typed_claim(frame: &serde_json::Value, text: &str) {
    let absent = |key: &str| frame.get(key).is_none_or(serde_json::Value::is_null);
    let flag = |key: &str| frame.get(key) == Some(&serde_json::Value::Bool(true));
    if frame.pointer("/origin/kind").and_then(serde_json::Value::as_str) != Some("human")
        || flag("is_meta")
        || flag("seeded_summon")
        || flag("client_composed")
        || !absent("inbound_origin")
        || !absent("client_platform")
    {
        return;
    }
    *CLAIM.lock().unwrap_or_else(|error| error.into_inner()) = Some(text.to_string());
}

pub fn take_claimed_raise(model: &str, session_effort: &str) -> Option<&'static str> {
    let text = CLAIM.lock().unwrap_or_else(|error| error.into_inner()).take()?;
    claimed_raise(&text, available_to_host(model), session_effort)
}

fn claimed_raise(text: &str, host_available: bool, session_effort: &str) -> Option<&'static str> {
    (host_available && matches!(session_effort, "low" | "medium" | "high") && !typed_keyword(text).is_empty()).then_some("xhigh")
}

static NOTICE_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub fn count_changed(count: usize) -> bool {
    NOTICE_COUNT.swap(count, std::sync::atomic::Ordering::Relaxed) != count
}

static ULTRAREVIEW_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub fn ultrareview_count_changed(count: usize) -> bool {
    ULTRAREVIEW_COUNT.swap(count, std::sync::atomic::Ordering::Relaxed) != count
}

pub const NOTICE: &str = "Deeper reasoning requested for this turn";

static GLIMMER: Mutex<Option<(String, std::time::Instant)>> = Mutex::new(None);

pub fn glimmer(text: &str, words: &[(usize, usize)]) -> Option<i64> {
    let (first, last) = (words.first()?.0 as i64, words.last()?.1 as i64);
    let mut held = GLIMMER.lock().unwrap_or_else(|error| error.into_inner());
    let since = match held.as_ref() {
        Some((seen, at)) if seen == text => *at,
        _ => {
            let now = std::time::Instant::now();
            *held = Some((text.to_string(), now));
            now
        }
    };
    let steps = (since.elapsed().as_millis() / 50) as i64;
    let at = first - 10 + steps % (last - first + 20);
    (at >= first - 1 && at <= last).then_some(at)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(text: &str) -> Vec<(usize, usize)> {
        typed_keyword(text)
    }

    #[test]
    fn typed_word_counts_where_a_person_would_write_it() {
        assert_eq!(words("please ultrathink about it"), vec![(7, 17)]);
        assert_eq!(words("ULTRATHINK."), vec![(0, 10)]);
        assert_eq!(words("ultrathink?"), Vec::new());
        assert_eq!(words("a ultrathink-ed plan"), Vec::new());
        assert_eq!(words("use `ultrathink` here"), Vec::new());
        assert_eq!(words("it's ultrathink time"), vec![(5, 15)]);
        assert_eq!(words("/ultrathink now"), Vec::new());
        assert_eq!(words("see src/ultrathink/x"), Vec::new());
        assert_eq!(words("ultrathinking"), Vec::new());
        assert_eq!(words("ultrathink.rs and ultrathink. x"), vec![(18, 28)]);
        assert_eq!(words("甲 `ultrathink` ultrathink [ultrathink] ultrathink"), vec![(15, 25), (39, 49)]);
    }

    #[test]
    fn a_raised_turn_hands_the_session_level_back() {
        let effort = Mutex::new("medium".to_string());
        {
            let _turn = TurnEffort::begin(&effort, "xhigh");
            assert_eq!(effort.lock().unwrap().as_str(), "xhigh");
        }
        assert_eq!(effort.lock().unwrap().as_str(), "medium");
        {
            let _turn = TurnEffort::begin(&effort, "xhigh");
            *effort.lock().unwrap() = "low".into();
        }
        assert_eq!(effort.lock().unwrap().as_str(), "low");
    }

    #[test]
    fn a_typed_sdk_prompt_runs_its_turn_at_xhigh_only_from_a_persons_keyboard() {
        let frame = |extra: serde_json::Value| {
            let mut frame = serde_json::json!({"type": "user", "origin": {"kind": "human"}});
            frame.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            frame
        };
        let take = || CLAIM.lock().unwrap().take();
        note_typed_claim(&frame(serde_json::json!({})), "please ultrathink this");
        let claimed = take().expect("a person's typed frame is claimed");
        assert_eq!(claimed_raise(&claimed, true, "medium"), Some("xhigh"));
        assert_eq!(claimed_raise(&claimed, true, "xhigh"), None, "an xhigh session stays as it is");
        assert_eq!(claimed_raise(&claimed, true, "max"), None);
        assert_eq!(claimed_raise(&claimed, false, "low"), None, "a host without system:init's ultrathink_typed_raises is not raised");
        assert_eq!(claimed_raise("use `ultrathink` here", true, "low"), None, "a quoted word is not typed");
        for marked in [
            serde_json::json!({"is_meta": true}),
            serde_json::json!({"client_composed": true}),
            serde_json::json!({"seeded_summon": true}),
            serde_json::json!({"inbound_origin": "slack"}),
            serde_json::json!({"client_platform": "ios"}),
            serde_json::json!({"origin": {"kind": "task-notification"}}),
        ] {
            note_typed_claim(&frame(marked.clone()), "ultrathink");
            assert_eq!(take(), None, "{marked} is not a person's typing");
        }
    }
}
