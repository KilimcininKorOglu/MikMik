use serde_json::Value;

pub const STOP_EARLY_AFTER: u32 = 3;
const WRITE_TOOLS: [&str; 4] = ["write", "str_replace", "append", "delete"];
pub const TOOL_PREFIX: &str = "mcp__memory__memory_";
const BUILT_IN_WRITE: &str = "memory_write";
pub const FIRST_LOOK_TIMEOUT_MS: u64 = 20_000;
pub const FIRST_LOOK_MAX_TOKENS: u64 = 64;
pub const FIRST_LOOK_QUESTION: &str = "Answer with JSON only: {\"write_likely\": true} or {\"write_likely\": false}.";

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ProseGate {
    Legacy,
    Chat,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum WhenOverage {
    Run,
    FirstLook,
    Skip,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum FirstLookMode {
    Off,
    Shadow,
    Enforce,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FirstLook {
    pub mode: FirstLookMode,
    pub instruction: String,
    pub model: Option<String>,
    pub max_input_chars: usize,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SmallerPassMode {
    Off,
    Shadow,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SmallerPassForm {
    Turns,
    Inline,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SmallerPass {
    pub mode: SmallerPassMode,
    pub model: String,
    pub max_input_chars: usize,
    pub form: SmallerPassForm,
}

fn parse_smaller_pass(value: &Value) -> Option<SmallerPass> {
    let mode = match value.get("mode")?.as_str()? {
        "off" => SmallerPassMode::Off,
        "shadow" => SmallerPassMode::Shadow,
        _ => return None,
    };
    let max_input_chars = match value.get("max_input_chars") {
        None | Some(Value::Null) => 20_000,
        Some(other) => int_in(other, 500, 20_000)? as usize,
    };
    // `.catch("turns")`: a form that is not one of the two reads as `turns`.
    let form = match value.get("form").and_then(Value::as_str) {
        Some("inline") => SmallerPassForm::Inline,
        _ => SmallerPassForm::Turns,
    };
    Some(SmallerPass { mode, model: length_in(value.get("model")?, 1, 200)?, max_input_chars, form })
}

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub instruction: String,
    pub every_n_turns: u32,
    pub max_turns: u32,
    pub idle_flush_seconds: u32,
    pub idle_flush_min_turns: u32,
    pub prose_gate: ProseGate,
    pub min_prose_words: u32,
    pub review_window: u32,
    pub when_overage: WhenOverage,
    pub first_look: Option<FirstLook>,
    pub smaller_pass: Option<SmallerPass>,
    pub stale_note: bool,
    pub listing_note: bool,
    pub declare_task: bool,
    pub carry_across_restarts: bool,
    pub max_pass_seconds: Option<u32>,
    pub sync: bool,
}

fn int_in(value: &Value, min: i64, max: i64) -> Option<i64> {
    let number = value.as_f64()?;
    (number.fract() == 0.0 && number >= min as f64 && number <= max as f64).then_some(number as i64)
}

fn length_in(value: &Value, min: usize, max: usize) -> Option<String> {
    let text = value.as_str()?;
    let length = text.encode_utf16().count();
    (length >= min && length <= max).then(|| text.to_string())
}

fn parse_first_look(value: &Value) -> Option<FirstLook> {
    let mode = match value.get("mode")?.as_str()? {
        "off" => FirstLookMode::Off,
        "shadow" => FirstLookMode::Shadow,
        "enforce" => FirstLookMode::Enforce,
        _ => return None,
    };
    let max_input_chars = match value.get("max_input_chars") {
        None | Some(Value::Null) => 12_000,
        Some(other) => int_in(other, 500, 50_000)? as usize,
    };
    let model = match value.get("model") {
        None | Some(Value::Null) => None,
        Some(other) => Some(length_in(other, 1, 200)?),
    };
    Some(FirstLook { mode, instruction: length_in(value.get("instruction")?, 1, 8192)?, model, max_input_chars })
}

impl Config {
    pub fn from_env() -> Option<Config> {
        if !crate::env_registry::env_bool("CLAUDE_CODE_POST_TURN_MEMORY") {
            return None;
        }
        let text = crate::runtime_env::var("CLAUDE_CODE_POST_TURN_MEMORY_CONFIG").ok()?;
        Config::parse(&text, crate::env_registry::env_bool("CLAUDE_CODE_POST_TURN_MEMORY_SYNC"))
    }

    pub fn parse(text: &str, sync: bool) -> Option<Config> {
        let value: Value = serde_json::from_str(text).ok()?;
        value.as_object()?;
        let instruction = length_in(value.get("instruction")?, 1, 49_152)?;
        // `.default(n)`: absent takes the default, a wrong value fails.
        let strict = |key: &str, min: i64, max: i64, default: i64| -> Option<i64> {
            match value.get(key) {
                None => Some(default),
                Some(other) => int_in(other, min, max),
            }
        };
        let lenient = |key: &str, min: i64, max: i64, default: i64| -> i64 { value.get(key).and_then(|v| int_in(v, min, max)).unwrap_or(default) };
        let every_n_turns = strict("every_n_turns", 1, 100, 5)? as u32;
        let max_turns = strict("max_turns", 1, 8, 4)? as u32;
        let idle_flush_seconds = strict("idle_flush_s", 0, 86_400, 120)? as u32;
        if let Some(transport) = value.get("extract_transport") {
            if !matches!(transport.as_str(), Some("tools" | "text" | "tools_cached")) {
                return None;
            }
        }
        let flag = |key: &str| value.get(key).and_then(Value::as_bool).unwrap_or(false);
        let review_window = value.get("review_window").and_then(|v| int_in(v, 1, 100)).unwrap_or(0) as u32;
        Some(Config {
            instruction,
            every_n_turns: if sync { 1 } else { every_n_turns },
            max_turns,
            idle_flush_seconds: if sync { 0 } else { idle_flush_seconds },
            idle_flush_min_turns: lenient("idle_flush_min_turns", 1, 20, 1) as u32,
            prose_gate: match value.get("prose_gate").and_then(Value::as_str) {
                Some("chat") => ProseGate::Chat,
                _ => ProseGate::Legacy,
            },
            min_prose_words: lenient("min_prose_words", 1, 50, 3) as u32,
            review_window: review_window.max(every_n_turns).max(1),
            when_overage: match value.get("when_overage").and_then(Value::as_str) {
                Some("first_look") => WhenOverage::FirstLook,
                Some("skip") => WhenOverage::Skip,
                _ => WhenOverage::Run,
            },
            first_look: value.get("first_look").and_then(parse_first_look),
            smaller_pass: value.get("smaller_pass").and_then(parse_smaller_pass),
            stale_note: flag("stale_note"),
            listing_note: flag("listing_note"),
            declare_task: flag("declare_task"),
            carry_across_restarts: !sync && flag("carry_across_restarts"),
            max_pass_seconds: value.get("max_pass_s").and_then(|v| int_in(v, 1, i64::MAX)).map(|seconds| seconds.min(600) as u32),
            sync,
        })
    }
}

#[derive(Clone, Debug, Default)]
pub struct ToolUse {
    pub id: String,
    pub name: String,
    pub file_path: Option<String>,
    pub in_memory_folder: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Turn {
    pub id: String,
    pub assistant: bool,
    pub user: bool,
    pub typed: Option<String>,
    pub blocks: Vec<String>,
    pub text: Option<String>,
    pub tool_uses: Vec<ToolUse>,
    pub ok_results: Vec<String>,
    pub api_error: bool,
    pub refusal: bool,
    pub task_notification: bool,
    pub own_words: bool,
    pub origin_known: bool,
    pub max_turns_reached: bool,
    pub opens_live_range: bool,
}

fn words(text: &str) -> usize {
    text.split_whitespace().filter(|word| !word.is_empty()).count()
}

fn spaceless_characters(text: &str) -> usize {
    text.chars()
        .filter(|ch| {
            matches!(*ch as u32,
                0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0x20000..=0x2A6DF | 0xF900..=0xFAFF
                | 0x3040..=0x309F | 0x30A0..=0x30FF
                | 0x0E00..=0x0E7F | 0x0E80..=0x0EFF | 0x1780..=0x17FF | 0x1000..=0x109F | 0x0F00..=0x0FFF)
        })
        .count()
}

pub fn enough_words(text: &str, wanted: u32) -> bool {
    words(text) >= wanted as usize || spaceless_characters(text) >= wanted as usize * 2
}

pub fn prose_words(text: &str) -> usize {
    words(text).max(spaceless_characters(text) / 2)
}

pub fn words_bucket(count: usize) -> &'static str {
    match count {
        0..=2 => "0-2",
        3..=9 => "3-9",
        10..=39 => "10-39",
        _ => "40+",
    }
}

pub fn messages_since(turns: &[Turn], cursor: Option<&str>) -> usize {
    let counted = |turn: &&Turn| turn.user || turn.assistant;
    match cursor.and_then(|id| turns.iter().position(|turn| turn.id == id)) {
        Some(at) => turns[at + 1..].iter().filter(counted).count(),
        None => turns.iter().filter(counted).count(),
    }
}

pub fn legacy_prose(turns: &[Turn], cursor: Option<&str>) -> bool {
    let after = |turns: &[Turn]| turns.iter().any(|turn| turn.user && turn.blocks.iter().any(|block| words(block) >= 3));
    match cursor {
        None => after(turns),
        Some(id) => match turns.iter().position(|turn| turn.id == id) {
            Some(at) => after(&turns[at + 1..]),
            None => after(turns),
        },
    }
}

fn asks(text: &str) -> bool {
    for ch in text.chars().rev() {
        if matches!(ch, '?' | '\u{FF1F}' | '\u{061F}') {
            return true;
        }
        let ignorable = ch.is_whitespace() || ch.is_ascii_punctuation() || (!ch.is_alphanumeric() && !ch.is_control());
        if !ignorable {
            return false;
        }
    }
    false
}

fn typed_window(turns: &[Turn], window: usize) -> String {
    let typed: Vec<&str> = turns.iter().filter_map(|turn| turn.typed.as_deref()).collect();
    typed[typed.len().saturating_sub(window.max(1))..].join("\n")
}

pub fn chat_prose(turns: &[Turn], min_words: u32, window: usize) -> bool {
    let Some((last, _)) = turns.iter().enumerate().rev().find(|(_, turn)| turn.typed.is_some()) else { return false };
    if enough_words(&typed_window(turns, window), min_words) {
        return true;
    }
    let text = turns[last].typed.as_deref().unwrap_or("");
    // A short answer to a question the assistant just asked counts.
    !text.trim().is_empty() && answers_a_question(turns, last)
}

fn answers_a_question(turns: &[Turn], at: usize) -> bool {
    for turn in turns[..at].iter().rev() {
        if turn.typed.is_some() {
            return false;
        }
        if let Some(text) = turn.text.as_deref().filter(|text| !text.trim().is_empty()) {
            return asks(text);
        }
    }
    false
}

#[derive(Debug, Default, PartialEq)]
pub struct Range {
    pub user_turns: usize,
    pub own_words_turns: usize,
    pub own_words_chars: usize,
    pub task_notification_turns: usize,
    pub unstamped_turns: usize,
    pub prose_words: usize,
}

pub fn range_stats(turns: &[Turn], cursor: Option<&str>) -> Range {
    let after = match cursor.and_then(|id| turns.iter().position(|turn| turn.id == id)) {
        Some(at) => &turns[at + 1..],
        None => turns,
    };
    let typed: Vec<&Turn> = after.iter().filter(|turn| turn.typed.is_some()).collect();
    let own: Vec<&&Turn> = typed.iter().filter(|turn| turn.own_words).collect();
    Range {
        user_turns: typed.len(),
        own_words_turns: own.len(),
        own_words_chars: own.iter().map(|turn| turn.typed.as_deref().unwrap_or("").encode_utf16().count()).sum(),
        task_notification_turns: typed.iter().filter(|turn| turn.task_notification).count(),
        unstamped_turns: typed.iter().filter(|turn| !turn.origin_known).count(),
        prose_words: prose_words(&typed.iter().filter_map(|turn| turn.typed.as_deref()).collect::<Vec<_>>().join("\n")),
    }
}

fn wrote_memory(turns: &[Turn], hosted: bool) -> bool {
    let mut memory_tool_calls: Vec<&str> = Vec::new();
    for turn in turns {
        if turn.user {
            if turn.ok_results.iter().any(|id| memory_tool_calls.contains(&id.as_str())) {
                return true;
            }
            continue;
        }
        if !turn.assistant {
            continue;
        }
        for call in &turn.tool_uses {
            if hosted && write_tool(&call.name) {
                return true;
            }
            if call.name == BUILT_IN_WRITE {
                memory_tool_calls.push(&call.id);
                continue;
            }
            if call.in_memory_folder {
                return true;
            }
        }
    }
    false
}

pub fn write_tool(name: &str) -> bool {
    name.strip_prefix(TOOL_PREFIX).is_some_and(|rest| WRITE_TOOLS.contains(&rest))
}

pub fn already_wrote(turns: &[Turn], cursor: Option<&str>, hosted: bool, from_live_range: bool) -> bool {
    if let Some(at) = cursor.and_then(|id| turns.iter().position(|turn| turn.id == id)) {
        return wrote_memory(&turns[at + 1..], hosted);
    }
    if hosted {
        let start = if from_live_range { turns.iter().rposition(|turn| turn.opens_live_range).unwrap_or(0) } else { 0 };
        return wrote_memory(&turns[start..], true);
    }
    cursor.is_none() && wrote_memory(turns, false)
}

pub fn reached_cap(pass: &[Turn]) -> bool {
    pass.iter().any(|turn| turn.max_turns_reached)
}

pub fn ended_in_api_error(pass: &[Turn]) -> bool {
    pass.iter().rev().find(|turn| turn.assistant).is_some_and(|turn| turn.api_error)
}

pub struct Exchanges {
    pub text: String,
    pub user_turns: usize,
}

pub fn first_look_exchanges(turns: &[Turn], cursor: Option<&str>, window: usize, max_chars: usize) -> Exchanges {
    struct Piece {
        user: bool,
        fresh: bool,
        body: String,
    }
    let fresh_from = cursor.and_then(|id| turns.iter().position(|turn| turn.id == id)).map(|at| at as isize).unwrap_or(-1);
    let mut pieces: Vec<Piece> = Vec::new();
    let mut user_turns = 0;
    for (at, turn) in turns.iter().enumerate().rev() {
        let said = if turn.assistant {
            if turn.api_error || turn.refusal { None } else { turn.text.clone() }
        } else if turn.task_notification {
            None
        } else {
            turn.typed.clone()
        };
        let Some(said) = said.filter(|said| !said.trim().is_empty()) else { continue };
        pieces.push(Piece { user: !turn.assistant, fresh: at as isize > fresh_from, body: said.trim().to_string() });
        if !turn.assistant {
            user_turns += 1;
            if user_turns >= window {
                break;
            }
        }
    }
    if !pieces.first().is_some_and(|piece| piece.fresh) {
        return Exchanges { text: String::new(), user_turns: 0 };
    }
    let separator = "\n\n";
    let mut placed: Vec<Option<String>> = vec![None; pieces.len()];
    let mut left = max_chars as isize;
    let mut count = 0;
    'fill: for (fresh, user) in [(true, true), (true, false), (false, true), (false, false)] {
        for (at, piece) in pieces.iter().enumerate() {
            if piece.fresh != fresh || piece.user != user {
                continue;
            }
            let label = if user { "User: " } else { "Assistant: " };
            let cost = (if count > 0 { separator.len() } else { 0 } + label.len()) as isize;
            let length = piece.body.encode_utf16().count() as isize;
            if cost + length <= left {
                placed[at] = Some(format!("{label}{}", piece.body));
                left -= cost + length;
                count += 1;
                continue;
            }
            let room = left - cost - 1;
            if room > 0 {
                placed[at] = Some(format!("{label}\u{2026}{}", last_chars(&piece.body, room as usize)));
            }
            break 'fill;
        }
    }
    let text = placed.into_iter().rev().flatten().collect::<Vec<_>>();
    // The pieces run newest first; the text reads oldest first.
    Exchanges { text: text.join(separator), user_turns }
}

fn last_chars(text: &str, count: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    if units.len() <= count {
        return text.to_string();
    }
    let mut tail = &units[units.len() - count..];
    if tail.first().is_some_and(|unit| (0xDC00..=0xDFFF).contains(unit)) {
        tail = &tail[1..];
    }
    String::from_utf16_lossy(tail)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Verdict {
    Yes,
    No,
    Empty,
    Error,
}

pub fn first_look_verdict(answer: &str) -> Verdict {
    let value: Option<Value> = serde_json::from_str(answer.trim()).ok();
    match value.as_ref().and_then(|value| value.get("write_likely")).and_then(Value::as_bool) {
        Some(true) => Verdict::Yes,
        Some(false) => Verdict::No,
        None => Verdict::Error,
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Place {
    pub turns: u32,
    pub cursor: Option<String>,
    pub tail: Option<String>,
    pub pass_at: Option<f64>,
}

impl Place {
    pub fn parse(value: &Value) -> Option<Place> {
        let id = |key: &str| -> Option<Option<String>> {
            match value.get(key) {
                None | Some(Value::Null) => Some(None),
                Some(other) => length_in(other, 1, 100).map(Some),
            }
        };
        let pass_at = match value.get("passAt") {
            None | Some(Value::Null) => None,
            Some(other) => Some(other.as_f64()?),
        };
        Some(Place { turns: int_in(value.get("turns")?, 0, 100)? as u32, cursor: id("cursor")?, tail: id("tail")?, pass_at })
    }

    pub fn to_json(&self) -> Value {
        serde_json::json!({ "turns": self.turns, "cursor": self.cursor, "tail": self.tail, "passAt": self.pass_at })
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Skip {
    Withheld,
    DirectWrite,
    NoProse,
    Cadence,
    NewerTurn,
    ToolsHeld,
    Billing,
    FirstLook(Verdict),
}

#[derive(Debug, PartialEq)]
pub enum Plan {
    Skip(Skip),
    Run { turns_since_last_pass: u32, look: Option<FirstLookMode> },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct IdleFlush {
    pub due_at_ms: u64,
}

pub struct TurnEnd<'a> {
    pub turns: &'a [Turn],
    pub now_ms: u64,
    pub trigger: Option<Trigger>,
    pub session: &'a str,
    pub withheld: bool,
    pub tools_held: bool,
    pub overage_in_use: bool,
    pub advisor_stays_on: bool,
    pub newer_turn: bool,
    pub from_live_range: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Trigger {
    IdleFlush,
    Trailing,
}

pub struct Extractor {
    pub config: Config,
    cursor: Option<String>,
    held_in: Option<String>,
    stopped_early: u32,
    turns: u32,
    running: bool,
    idle: Option<IdleFlush>,
    restored: bool,
    pub resumed_turns: Option<u32>,
    pub resumed_pass_counted: bool,
    pub started_pass_tail: Option<String>,
    pub place_out: Option<Place>,
}

pub struct PassEnd {
    pub written: usize,
    pub superseded: usize,
    pub ended_in_api_error: bool,
    pub reached_cap: bool,
    pub cut_short: bool,
    pub timed_out: bool,
    pub allowed_writes: usize,
    pub threw: bool,
}

impl Extractor {
    pub fn new(config: Config) -> Self {
        Extractor {
            config,
            cursor: None,
            held_in: None,
            stopped_early: 0,
            turns: 0,
            running: false,
            idle: None,
            restored: false,
            resumed_turns: None,
            resumed_pass_counted: false,
            started_pass_tail: None,
            place_out: None,
        }
    }

    pub fn cursor(&self) -> Option<&str> {
        self.cursor.as_deref()
    }

    pub fn turns(&self) -> u32 {
        self.turns
    }

    pub fn is_running(&self) -> bool {
        self.running
    }

    pub fn idle_flush(&self) -> Option<IdleFlush> {
        self.idle
    }

    fn moved_on(&mut self, to: Option<&str>) {
        if let Some(to) = to {
            self.cursor = Some(to.to_string());
            self.held_in = None;
            self.stopped_early = 0;
        }
    }

    fn save_place(&mut self, turns: &[Turn], pass_at: Option<u64>) {
        self.place_out = Some(Place {
            turns: self.turns,
            cursor: self.cursor.clone(),
            tail: turns.last().map(|turn| turn.id.clone()),
            pass_at: pass_at.map(|at| at as f64),
        });
    }

    pub fn restore(&mut self, saved: Option<&Place>, saved_at_ms: u64, turns: &[Turn]) {
        if self.restored {
            return;
        }
        self.restored = true;
        let Some(place) = saved else { return };
        let due = place.pass_at.is_some_and(|at| saved_at_ms as f64 >= at);
        let from = if due { place.tail.clone() } else { place.cursor.clone() };
        self.turns = if due { 0 } else { place.turns };
        self.resumed_turns = Some(self.turns);
        self.resumed_pass_counted = due;
        if let Some(id) = from.filter(|id| turns.iter().any(|turn| &turn.id == id)) {
            self.cursor = Some(id);
        }
    }

    fn arm_idle(&mut self, now_ms: u64, armed: bool) {
        self.idle = None;
        let seconds = self.config.idle_flush_seconds;
        if seconds == 0 {
            return;
        }
        self.idle = Some(IdleFlush { due_at_ms: if armed { now_ms + seconds as u64 * 1000 } else { u64::MAX } });
    }

    pub fn disarm_idle(&mut self) {
        self.idle = None;
    }

    fn overage(&self, overage_in_use: bool) -> WhenOverage {
        if overage_in_use { self.config.when_overage } else { WhenOverage::Run }
    }

    pub fn stash_while_running(&mut self, turns: &[Turn], now_ms: u64, overage_in_use: bool, advisor_stays_on: bool) {
        let c = &self.config;
        if !c.carry_across_restarts {
            return;
        }
        let will_flush = (c.every_n_turns <= 1 || c.idle_flush_seconds > 0) && self.overage(overage_in_use) != WhenOverage::Skip && !advisor_stays_on;
        let at = will_flush.then(|| now_ms + c.idle_flush_seconds as u64 * 1000);
        self.save_place(turns, at);
    }

    pub fn turn_ended(&mut self, end: &TurnEnd) -> Plan {
        let carry = self.config.carry_across_restarts && end.trigger.is_none();
        let last = end.turns.last().map(|turn| turn.id.clone());
        if self.withheld_check(end, carry, &last) {
            return Plan::Skip(Skip::Withheld);
        }
        if self.held_in.as_deref().is_some_and(|held| held != end.session) {
            self.held_in = None;
            self.stopped_early = 0;
        }
        if self.held_in.is_none() && already_wrote(end.turns, self.cursor.as_deref(), true, end.from_live_range) {
            self.moved_on(last.as_deref());
            if carry {
                self.save_place(end.turns, None);
            }
            return Plan::Skip(Skip::DirectWrite);
        }
        let stats = range_stats(end.turns, self.cursor.as_deref());
        let chat = self.config.prose_gate == ProseGate::Chat;
        let window = if chat { self.config.review_window.max(stats.user_turns as u32) as usize } else { 0 };
        let prose = if chat { chat_prose(end.turns, self.config.min_prose_words, window) } else { legacy_prose(end.turns, self.cursor.as_deref()) };
        if !prose {
            self.moved_on(last.as_deref());
            if carry {
                self.save_place(end.turns, None);
            }
            return Plan::Skip(Skip::NoProse);
        }
        let billing = self.overage(end.overage_in_use);
        let hold = billing == WhenOverage::Skip || end.advisor_stays_on;
        if end.trigger.is_none() {
            self.turns += 1;
            if self.turns < self.config.every_n_turns {
                let armed = self.turns >= self.config.idle_flush_min_turns;
                self.arm_idle(end.now_ms, armed);
                if carry {
                    let at = (armed && self.config.idle_flush_seconds > 0 && !hold).then(|| end.now_ms + self.config.idle_flush_seconds as u64 * 1000);
                    self.save_place(end.turns, at);
                }
                return Plan::Skip(Skip::Cadence);
            }
        }
        let since_last_pass = self.turns;
        self.turns = 0;
        if carry {
            self.save_place(end.turns, Some(end.now_ms));
        }
        self.running = true;
        if end.newer_turn {
            self.running = false;
            return Plan::Skip(Skip::NewerTurn);
        }
        if end.tools_held {
            self.running = false;
            if carry {
                self.save_place(end.turns, None);
            }
            return Plan::Skip(Skip::ToolsHeld);
        }
        if hold {
            self.held_in = Some(end.session.to_string());
            self.running = false;
            if carry {
                self.save_place(end.turns, None);
            }
            return Plan::Skip(Skip::Billing);
        }
        let look = match &self.config.first_look {
            None => None,
            Some(first) => {
                let mode = if billing == WhenOverage::FirstLook { FirstLookMode::Enforce } else { first.mode };
                (mode != FirstLookMode::Off).then_some(mode)
            }
        };
        Plan::Run { turns_since_last_pass: since_last_pass, look }
    }

    fn withheld_check(&mut self, end: &TurnEnd, carry: bool, last: &Option<String>) -> bool {
        if !end.withheld {
            return false;
        }
        self.moved_on(last.as_deref());
        if carry {
            self.save_place(end.turns, None);
        }
        true
    }

    pub fn first_look_answered(&mut self, verdict: Verdict, turns: &[Turn], newer_turn: bool, tools_held: bool, turns_before: u32) -> Option<Skip> {
        if newer_turn {
            self.turns = turns_before;
            self.running = false;
            return Some(Skip::NewerTurn);
        }
        if tools_held {
            self.running = false;
            return Some(Skip::ToolsHeld);
        }
        self.started_pass_tail = turns.last().map(|turn| turn.id.clone());
        if matches!(verdict, Verdict::No | Verdict::Empty) {
            self.running = false;
            return Some(Skip::FirstLook(verdict));
        }
        None
    }

    pub fn pass_ended(&mut self, turns: &[Turn], end: &PassEnd, session: &str) -> bool {
        let last = turns.last().map(|turn| turn.id.clone());
        self.running = false;
        if end.threw {
            if end.timed_out && end.allowed_writes > 0 {
                self.moved_on(last.as_deref());
            } else {
                self.stopped(false, last.as_deref(), session);
            }
            return true;
        }
        let unfinished = end.ended_in_api_error || (end.written == 0 && (end.reached_cap || end.cut_short));
        if end.written > 0 || (end.timed_out && end.allowed_writes > 0) || (end.superseded == 0 && !unfinished) {
            self.moved_on(last.as_deref());
        } else {
            self.stopped(!unfinished, last.as_deref(), session);
        }
        unfinished
    }

    fn stopped(&mut self, refused_for_now: bool, last: Option<&str>, session: &str) {
        if !refused_for_now {
            self.stopped_early += 1;
            if self.stopped_early >= STOP_EARLY_AFTER {
                self.moved_on(last);
                return;
            }
        }
        self.held_in = Some(session.to_string());
    }

    pub fn stopped_early(&self) -> u32 {
        self.stopped_early
    }

    pub fn trailing_after_pass(&mut self, stashed: bool, now_ms: u64) -> bool {
        if !stashed {
            return false;
        }
        if self.config.every_n_turns <= 1 {
            return true;
        }
        self.arm_idle(now_ms, true);
        false
    }

    pub fn idle_flush_due(&mut self, armed_for_latest_turn: bool) -> bool {
        let flush = self.idle.take();
        flush.is_some() && !self.running && armed_for_latest_turn
    }

    pub fn place_at_shutdown(&mut self, saved: Option<&Place>, now_ms: u64, current_cursor_tail: Option<&str>) -> Option<(Place, bool, bool)> {
        let saved = saved?;
        let pass_at = saved.pass_at?;
        if self.running || self.idle.is_some_and(|flush| flush.due_at_ms != u64::MAX) {
            return None;
        }
        if self.started_pass_tail == saved.tail {
            return None;
        }
        if saved.tail.is_some() && self.cursor.as_deref() == saved.tail.as_deref() {
            return None;
        }
        let timer_armed = self.idle.is_some();
        self.disarm_idle();
        let _ = current_cursor_tail;
        let place = Place { turns: self.turns, cursor: self.cursor.clone(), pass_at: None, tail: saved.tail.clone() };
        Some((place, timer_armed, now_ms as f64 >= pass_at))
    }
}

use crate::agent::RunOptions;
use crate::api::{ContentBlock, Message};
use crate::tools::Runtime;
use serde_json::json;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

struct Host {
    extractor: Option<Extractor>,
    generation: u64,
    stash: Option<Snapshot>,
    latest: Option<Snapshot>,
}

#[derive(Clone)]
struct Snapshot {
    rt: Arc<Runtime>,
    opts: RunOptions,
    messages: Vec<Message>,
    scope: crate::api::RequestScope,
}

static HOST: Mutex<Host> = Mutex::new(Host { extractor: None, generation: 0, stash: None, latest: None });

fn host() -> MutexGuard<'static, Host> {
    HOST.lock().unwrap_or_else(|error| error.into_inner())
}

pub fn reset() {
    let mut host = host();
    host.extractor = None;
    host.stash = None;
    host.latest = None;
    host.generation += 1;
}

use crate::util::now_ms;

fn ingress_origin() -> Option<String> {
    let url = crate::runtime_env::var("SESSION_INGRESS_URL").or_else(|_| crate::runtime_env::var("ANTHROPIC_BASE_URL")).ok()?;
    let url = reqwest::Url::parse(&url).ok()?;
    matches!(url.scheme(), "http" | "https").then(|| url.origin().ascii_serialization())
}

fn is_memory_server_address(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else { return false };
    if Some(parsed.origin().ascii_serialization()) != ingress_origin() || !parsed.username().is_empty() || parsed.password().is_some() || parsed.fragment().is_some() {
        return false;
    }
    let path = parsed.path();
    let id = path.strip_prefix("/v2/ccr-sessions/").and_then(|rest| rest.strip_suffix("/memory/mcp"));
    id.is_some_and(|id| !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')) && parsed.query().is_none()
}

pub fn server_ready() -> bool {
    let Some(config) = crate::mcp::server_config("memory") else { return false };
    crate::mcp::source_of("memory").as_deref() == Some("dynamic")
        && config.url.as_deref().is_some_and(is_memory_server_address)
        && crate::mcp::status_of("memory").as_deref() == Some("connected")
        && crate::mcp::registered(&format!("{TOOL_PREFIX}write"))
}

fn turns_of(messages: &[Message], cwd: &Path) -> Vec<Turn> {
    messages
        .iter()
        .enumerate()
        .map(|(at, message)| {
            let mut turn = Turn { id: format!("m{at}"), ..Turn::default() };
            let texts: Vec<&str> = message
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text { text, .. } if !text.trim_start().starts_with("<system-reminder>") => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            match message.role.as_str() {
                "user" => {
                    turn.user = true;
                    let only_results = !message.content.is_empty() && message.content.iter().all(|block| matches!(block, ContentBlock::ToolResult { .. }));
                    if !only_results && !texts.is_empty() {
                        turn.typed = Some(texts.join("\n"));
                        turn.blocks = texts.iter().map(|text| text.to_string()).collect();
                        turn.own_words = true;
                        turn.origin_known = true;
                        turn.opens_live_range = true;
                    }
                    turn.ok_results = message
                        .content
                        .iter()
                        .filter_map(|block| match block {
                            ContentBlock::ToolResult { tool_use_id, is_error, .. } if *is_error != Some(true) => Some(tool_use_id.clone()),
                            _ => None,
                        })
                        .collect();
                }
                "assistant" => {
                    turn.assistant = true;
                    if !texts.is_empty() {
                        turn.text = Some(texts.join("\n"));
                    }
                    turn.tool_uses = message
                        .content
                        .iter()
                        .filter_map(|block| match block {
                            ContentBlock::ToolUse { id, name, input } => {
                                let file_path = matches!(name.as_str(), "Write" | "Edit").then(|| input.get("file_path").and_then(Value::as_str).map(str::to_string)).flatten();
                                let in_memory_folder = file_path.as_deref().is_some_and(|path| crate::memory_stamp::is_note(cwd, path));
                                Some(ToolUse { id: id.clone(), name: name.clone(), file_path, in_memory_folder })
                            }
                            _ => None,
                        })
                        .collect();
                }
                _ => {}
            }
            turn
        })
        .collect()
}

fn gate(name: &str, _input: &Value) -> Result<(), String> {
    match name.strip_prefix(TOOL_PREFIX) {
        Some("read" | "write" | "str_replace" | "append") => Ok(()),
        _ => Err(format!("this background memory pass may only call {0}read, {0}write, {0}str_replace, {0}append", TOOL_PREFIX)),
    }
}

fn hook_refusal(run: &crate::hooks::HookRun) -> Option<&'static str> {
    if run.permission_source.as_ref().is_some_and(|(_, plugin)| plugin.is_some())
        && matches!(run.permission, Some("ask" | "deny" | "defer"))
    {
        return Some("a plugin's check did not allow this call, and no one can confirm it during background memory work. Do not retry it; go on without it.");
    }
    if matches!(run.permission, Some("ask" | "defer")) {
        return Some("this call is denied: a hook requires a person to confirm it, and no one can answer during a background memory pass. Do not retry it; go on without it.");
    }
    None
}

pub(crate) async fn check_call(rt: &Arc<Runtime>, id: &str, name: &str, input: &mut Value) -> Result<(), String> {
    use crate::hooks::HookEvent;
    gate(name, input)?;
    if rt.hooks.has(HookEvent::PreToolUse) {
        let mut fields = vec![
            ("tool_name", Value::from(name)),
            ("tool_input", input.clone()),
            ("tool_use_id", Value::from(id)),
        ];
        fields.extend(crate::mcp::hook_server(name).map(|server| ("mcp_server", server)));
        let payload = crate::agent::hook_payload(rt, "PreToolUse", None, None, fields);
        let turn = crate::hook_kinds::HookTurn { rt, agent_id: None, messages: &[] };
        let run = rt.hooks.run_event_in(HookEvent::PreToolUse, Some(name), id, &payload, Some(&turn)).await;
        if let Some(message) = hook_refusal(&run) {
            return Err(message.into());
        }
        if let Some(block) = run.blocking {
            return Err(format!("PreToolUse:{name} hook error: {block}"));
        }
        if run.permission == Some("deny") || run.prevent_continuation || run.attachments.iter().any(|a| a.attachment["type"] == "hook_cancelled") {
            return Err(run.permission_reason.or(run.stop_reason).unwrap_or_else(|| format!("PreToolUse:{name} hook denied this call")));
        }
        if let Some(updated) = run.updated_input {
            *input = updated;
        }
    }
    if !server_ready() {
        return Err("the session has no CCR memory server; this background memory pass cannot run".into());
    }
    Ok(())
}

fn prompt_index(rt: &Runtime) -> Option<u64> {
    rt.session.lock().ok()?.as_ref().map(|session| session.record.prompt_index)
}

async fn first_look(rt: Arc<Runtime>, scope: crate::api::RequestScope, config: FirstLook, turns: Vec<Turn>, cursor: Option<String>, window: usize) -> Verdict {
    let exchanges = first_look_exchanges(&turns, cursor.as_deref(), window, config.max_input_chars);
    if exchanges.text.is_empty() {
        return Verdict::Empty;
    }
    let model = config
        .model
        .clone()
        .or_else(|| crate::runtime_env::var("ANTHROPIC_SMALL_FAST_MODEL").ok().filter(|model| !model.is_empty()))
        .or_else(|| crate::agent::family_default("haiku"))
        .unwrap_or_else(|| crate::agent::resolve_model_alias("haiku"));
    let rejects = crate::model::rejects_disabled_thinking(&model);
    let mut body = json!({
        "model": model,
        "max_tokens": FIRST_LOOK_MAX_TOKENS + if rejects { 2048 } else { 0 },
        "system": [{"type": "text", "text": config.instruction}],
        "messages": [{"role": "user", "content": [{"type": "text", "text": format!("<exchanges>\n{}\n</exchanges>\n\n{FIRST_LOOK_QUESTION}", exchanges.text)}]}],
        "output_config": {"format": {"type": "json_schema", "schema": {
            "type": "object",
            "properties": {"write_likely": {"type": "boolean"}},
            "required": ["write_likely"],
            "additionalProperties": false,
        }}},
    });
    if !rejects {
        body["thinking"] = json!({"type": "disabled"});
    }
    let betas = vec!["structured-outputs-2025-12-15".to_string()];
    let ask = rt.api.side_message(&body, &betas, Some(&scope));
    match tokio::time::timeout(std::time::Duration::from_millis(FIRST_LOOK_TIMEOUT_MS), ask).await {
        Ok(Ok(reply)) => {
            rt.add_aux_usage(&reply.usage, if reply.model.is_empty() { &model } else { &reply.model });
            first_look_verdict(&reply.text)
        }
        _ => Verdict::Error,
    }
}

pub async fn after_turn(config: Config, rt: Arc<Runtime>, opts: RunOptions, messages: Vec<Message>, scope: crate::api::RequestScope) {
    if rt.depth != 0 || opts.task.is_some() || !server_ready() {
        return;
    }
    let now = Snapshot { rt, opts, messages, scope };
    {
        let mut host = host();
        host.generation += 1;
        let extractor = host.extractor.get_or_insert_with(|| Extractor::new(config.clone()));
        if extractor.is_running() {
            let cwd = now.rt.cwd();
            let turns = turns_of(&now.messages, &cwd);
            extractor.stash_while_running(&turns, now_ms(), false, false);
            host.stash = Some(now);
            return;
        }
        host.latest = Some(now.clone());
    }
    run(now, None).await;
}

async fn run(mut snapshot: Snapshot, mut trigger: Option<Trigger>) {
    loop {
        let cwd = snapshot.rt.cwd();
        let turns = turns_of(&snapshot.messages, &cwd);
        let session = snapshot.rt.api.current_session_id().unwrap_or_default();
        let (plan, config, generation, cursor) = {
            let mut host = host();
            let generation = host.generation;
            let Some(extractor) = host.extractor.as_mut() else { return };
            extractor.disarm_idle();
            let end = TurnEnd {
                turns: &turns,
                now_ms: now_ms(),
                trigger,
                session: &session,
                withheld: false,
                tools_held: false,
                overage_in_use: false,
                advisor_stays_on: false,
                newer_turn: false,
                from_live_range: crate::config::growthbook_feature("tengu_mellow_ember") == Some(Value::Bool(true)),
            };
            let plan = extractor.turn_ended(&end);
            (plan, extractor.config.clone(), generation, extractor.cursor().map(str::to_string))
        };
        match plan {
            Plan::Skip(Skip::Cadence) => {
                arm_idle_flush(&config, generation);
                return;
            }
            Plan::Skip(_) => return,
            Plan::Run { look, .. } => {
                let chat_window = config.review_window.max(range_stats(&turns, cursor.as_deref()).user_turns as u32) as usize;
                if let (Some(mode), Some(first)) = (look, config.first_look.as_ref()) {
                    let looked = first_look(snapshot.rt.clone(), snapshot.scope.clone(), first.clone(), turns.clone(), cursor.clone(), chat_window);
                    if mode == FirstLookMode::Enforce {
                        let verdict = looked.await;
                        let mut host = host();
                        let Some(extractor) = host.extractor.as_mut() else { return };
                        let before = extractor.turns();
                        if extractor.first_look_answered(verdict, &turns, false, false, before).is_some() {
                            return;
                        }
                    } else {
                        // A shadow look runs beside the pass; its answer only
                        // goes to the log.
                        tokio::spawn(looked);
                    }
                }
                let rounds = config.max_turns as usize;
                let initial_prompt = prompt_index(&snapshot.rt);
                let superseded = std::sync::atomic::AtomicUsize::new(0);
                let allowed_writes = std::sync::atomic::AtomicUsize::new(0);
                let pass_gate = |name: &str, input: &Value| {
                    gate(name, input)?;
                    if write_tool(name) {
                        if !crate::config::auto_memory_enabled() {
                            return Err("Auto memory is disabled.".to_string());
                        }
                        if initial_prompt.zip(prompt_index(&snapshot.rt)).is_some_and(|(initial, current)| current != initial) {
                            superseded.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            return Err("a newer user turn has started; this background memory pass may no longer write".to_string());
                        }
                        allowed_writes.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    Ok(())
                };
                let fork = crate::memory_extract::run_fork_gated(&snapshot.rt, &snapshot.opts, &snapshot.messages, &snapshot.scope, config.instruction.clone(), "", rounds, &pass_gate);
                let limit = config.max_pass_seconds.map(|seconds| std::time::Duration::from_secs(seconds as u64));
                let (fork, timed_out) = match limit {
                    Some(limit) => match tokio::time::timeout(limit, fork).await {
                        Ok(fork) => (Some(fork), false),
                        Err(_) => (None, true),
                    },
                    None => (Some(fork.await), false),
                };
                let written = fork.as_ref().map_or(0, |fork| fork.memory_server_writes);
                let end = PassEnd {
                    written,
                    superseded: superseded.load(std::sync::atomic::Ordering::Relaxed),
                    ended_in_api_error: fork.as_ref().is_some_and(|fork| fork.failed),
                    reached_cap: fork.as_ref().is_some_and(|fork| fork.reached_cap),
                    cut_short: timed_out,
                    timed_out,
                    allowed_writes: allowed_writes.load(std::sync::atomic::Ordering::Relaxed),
                    threw: false,
                };
                let (next, again) = {
                    let mut host = host();
                    let Some(extractor) = host.extractor.as_mut() else { return };
                    extractor.pass_ended(&turns, &end, &session);
                    let stashed = host.stash.take();
                    let extractor = host.extractor.as_mut().expect("extractor was just used");
                    let run_now = extractor.trailing_after_pass(stashed.is_some(), now_ms());
                    (stashed.filter(|_| run_now), host.generation)
                };
                match next {
                    Some(stashed) => {
                        snapshot = stashed;
                        trigger = Some(Trigger::Trailing);
                    }
                    None => {
                        arm_idle_flush(&config, again);
                        return;
                    }
                }
            }
        }
    }
}

fn arm_idle_flush(config: &Config, generation: u64) {
    let Some(flush) = host().extractor.as_ref().and_then(Extractor::idle_flush).filter(|flush| flush.due_at_ms != u64::MAX) else { return };
    let wait = std::time::Duration::from_millis(flush.due_at_ms.saturating_sub(now_ms()));
    let _ = config;
    tokio::spawn(async move {
        tokio::time::sleep(wait).await;
        flush_now(generation).await;
    });
}

async fn flush_now(generation: u64) {
    let snapshot = {
        let mut host = host();
        let current = host.generation == generation;
        let Some(extractor) = host.extractor.as_mut() else { return };
        if !extractor.idle_flush_due(current) {
            return;
        }
        host.latest.clone()
    };
    if let Some(snapshot) = snapshot {
        run(snapshot, Some(Trigger::IdleFlush)).await;
    }
}

pub async fn drain() {
    let generation = host().generation;
    if host().extractor.as_ref().is_some_and(|extractor| extractor.idle_flush().is_some()) {
        flush_now(generation).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn hosted_memory_refuses_confirmation_without_echoing_plugin_text() {
        let mut run = crate::hooks::HookRun::default();
        run.permission = Some("ask");
        run.permission_reason = Some("private".into());
        assert_eq!(hook_refusal(&run), Some("this call is denied: a hook requires a person to confirm it, and no one can answer during a background memory pass. Do not retry it; go on without it."));
        run.permission_source = Some(("plugin".into(), Some("check@example".into())));
        assert_eq!(hook_refusal(&run), Some("a plugin's check did not allow this call, and no one can confirm it during background memory work. Do not retry it; go on without it."));
        run.permission = Some("allow");
        assert_eq!(hook_refusal(&run), None);
    }

    #[test]
    fn hosted_pass_only_allows_the_four_memory_server_tools() {
        for name in ["read", "write", "str_replace", "append"] {
            assert!(gate(&format!("{TOOL_PREFIX}{name}"), &Value::Null).is_ok());
        }
        assert!(gate(&format!("{TOOL_PREFIX}delete"), &Value::Null).is_err());
        assert!(gate("Read", &Value::Null).is_err());
    }

    fn config(extra: Value) -> Config {
        let mut value = json!({"instruction": "save what matters"});
        for (key, field) in extra.as_object().unwrap() {
            value[key] = field.clone();
        }
        Config::parse(&value.to_string(), false).unwrap()
    }

    fn person(id: &str, text: &str) -> Turn {
        Turn {
            id: id.into(),
            user: true,
            typed: Some(text.into()),
            blocks: vec![text.into()],
            own_words: true,
            origin_known: true,
            ..Turn::default()
        }
    }

    fn assistant(id: &str, text: &str) -> Turn {
        Turn { id: id.into(), assistant: true, text: Some(text.into()), ..Turn::default() }
    }

    fn end<'a>(turns: &'a [Turn], now_ms: u64) -> TurnEnd<'a> {
        TurnEnd {
            turns,
            now_ms,
            trigger: None,
            session: "s1",
            withheld: false,
            tools_held: false,
            overage_in_use: false,
            advisor_stays_on: false,
            newer_turn: false,
            from_live_range: false,
        }
    }

    #[test]
    fn the_config_takes_defaults_and_clamps_what_the_schema_catches() {
        let c = config(json!({}));
        assert_eq!((c.every_n_turns, c.max_turns, c.idle_flush_seconds, c.idle_flush_min_turns), (5, 4, 120, 1));
        assert_eq!((c.prose_gate, c.min_prose_words, c.when_overage), (ProseGate::Legacy, 3, WhenOverage::Run));
        let c = config(json!({"prose_gate": "bogus", "idle_flush_min_turns": 99, "min_prose_words": 0, "when_overage": 4, "max_pass_s": 9000}));
        assert_eq!((c.prose_gate, c.idle_flush_min_turns, c.min_prose_words, c.when_overage, c.max_pass_seconds), (ProseGate::Legacy, 1, 3, WhenOverage::Run, Some(600)));
        assert!(Config::parse(r#"{"instruction":"x","every_n_turns":0}"#, false).is_none());
        assert!(Config::parse(r#"{"instruction":""}"#, false).is_none());
        assert!(Config::parse(r#"{"instruction":"x","extract_transport":"smoke"}"#, false).is_none());
        assert!(Config::parse("not json", false).is_none());
    }

    #[test]
    fn the_review_window_is_at_least_the_cadence_and_sync_turns_cadence_off() {
        assert_eq!(config(json!({"every_n_turns": 7, "review_window": 3})).review_window, 7);
        assert_eq!(config(json!({"review_window": 30})).review_window, 30);
        let sync = Config::parse(r#"{"instruction":"x","every_n_turns":9,"idle_flush_s":50,"carry_across_restarts":true}"#, true).unwrap();
        assert_eq!((sync.every_n_turns, sync.idle_flush_seconds, sync.carry_across_restarts), (1, 0, false));
    }

    #[test]
    fn a_first_look_that_does_not_parse_is_dropped_not_fatal() {
        assert!(config(json!({"first_look": {"mode": "enforce"}})).first_look.is_none());
        let looked = config(json!({"first_look": {"mode": "enforce", "instruction": "judge", "max_input_chars": 100}}));
        assert!(looked.first_look.is_none(), "max_input_chars below 500 fails the first look only");
        let looked = config(json!({"first_look": {"mode": "shadow", "instruction": "judge"}}));
        assert_eq!(looked.first_look.unwrap().max_input_chars, 12_000);
    }

    #[test]
    fn a_pass_runs_every_nth_turn_and_arms_the_idle_flush_in_between() {
        let mut extractor = Extractor::new(config(json!({"every_n_turns": 3, "idle_flush_s": 60, "idle_flush_min_turns": 2})));
        let turns = vec![person("u1", "please remember that I prefer tabs")];
        assert_eq!(extractor.turn_ended(&end(&turns, 1_000)), Plan::Skip(Skip::Cadence));
        assert_eq!(extractor.idle_flush(), Some(IdleFlush { due_at_ms: u64::MAX }));
        assert_eq!(extractor.turn_ended(&end(&turns, 2_000)), Plan::Skip(Skip::Cadence));
        assert_eq!(extractor.idle_flush(), Some(IdleFlush { due_at_ms: 62_000 }));
        assert_eq!(extractor.turn_ended(&end(&turns, 3_000)), Plan::Run { turns_since_last_pass: 3, look: None });
        assert_eq!(extractor.turns(), 0);
        assert!(extractor.is_running());
    }

    #[test]
    fn an_idle_flush_runs_a_pass_without_counting_a_turn() {
        let mut extractor = Extractor::new(config(json!({"every_n_turns": 5})));
        let turns = vec![person("u1", "please remember that I prefer tabs")];
        extractor.turn_ended(&end(&turns, 1_000));
        let mut flush = end(&turns, 61_000);
        flush.trigger = Some(Trigger::IdleFlush);
        assert_eq!(extractor.turns(), 1);
        assert!(matches!(extractor.turn_ended(&flush), Plan::Run { turns_since_last_pass: 1, .. }));
        assert_eq!(extractor.turns(), 0);
    }

    #[test]
    fn a_turn_stashed_during_a_pass_runs_after_it_or_arms_the_flush() {
        let mut every = Extractor::new(config(json!({"every_n_turns": 1})));
        assert!(every.trailing_after_pass(true, 0));
        assert!(!every.trailing_after_pass(false, 0));
        let mut spaced = Extractor::new(config(json!({"every_n_turns": 4, "idle_flush_s": 30})));
        assert!(!spaced.trailing_after_pass(true, 1_000));
        assert_eq!(spaced.idle_flush(), Some(IdleFlush { due_at_ms: 31_000 }));
    }

    #[test]
    fn a_flush_does_not_fire_while_a_pass_runs_or_for_an_older_turn() {
        let mut extractor = Extractor::new(config(json!({"every_n_turns": 5})));
        let turns = vec![person("u1", "please remember that I prefer tabs")];
        extractor.turn_ended(&end(&turns, 1_000));
        assert!(extractor.idle_flush_due(true));
        extractor.turn_ended(&end(&turns, 2_000));
        assert!(!extractor.idle_flush_due(false));
        extractor.turn_ended(&end(&turns, 3_000));
        extractor.running = true;
        assert!(!extractor.idle_flush_due(true));
    }

    #[test]
    fn a_range_with_no_prose_or_a_direct_write_is_passed_over() {
        let mut extractor = Extractor::new(config(json!({"every_n_turns": 1})));
        let short = vec![person("u1", "ok"), assistant("a1", "done")];
        assert_eq!(extractor.turn_ended(&end(&short, 0)), Plan::Skip(Skip::NoProse));
        assert_eq!(extractor.cursor(), Some("a1"));

        let mut wrote = vec![person("u2", "remember that I prefer tabs please")];
        wrote.push(Turn {
            id: "a2".into(),
            assistant: true,
            tool_uses: vec![ToolUse { id: "t".into(), name: format!("{TOOL_PREFIX}write"), ..ToolUse::default() }],
            ..Turn::default()
        });
        let mut all = short.clone();
        all.extend(wrote);
        assert_eq!(extractor.turn_ended(&end(&all, 0)), Plan::Skip(Skip::DirectWrite));
        assert_eq!(extractor.cursor(), Some("a2"));
    }

    #[test]
    fn the_chat_gate_counts_the_review_window_and_short_answers_to_a_question() {
        let turns = vec![person("u1", "I always use tabs"), assistant("a1", "Noted."), person("u2", "ok")];
        assert!(chat_prose(&turns, 3, 2), "two typed turns together make four words");
        assert!(!chat_prose(&turns, 6, 1));
        let asked = vec![assistant("a1", "Should I use tabs or spaces?"), person("u1", "tabs")];
        assert!(chat_prose(&asked, 3, 1), "a one-word answer to a question counts");
        let told = vec![assistant("a1", "I used tabs."), person("u1", "tabs")];
        assert!(!chat_prose(&told, 3, 1));
    }

    #[test]
    fn billing_holds_the_pass_in_this_session_and_a_new_session_releases_it() {
        let mut extractor = Extractor::new(config(json!({"every_n_turns": 1, "when_overage": "skip"})));
        let turns = vec![person("u1", "please remember that I prefer tabs")];
        let mut billed = end(&turns, 0);
        billed.overage_in_use = true;
        assert_eq!(extractor.turn_ended(&billed), Plan::Skip(Skip::Billing));
        assert_eq!(extractor.cursor(), None, "the turns wait for the next pass");
        assert!(!extractor.is_running());
        assert!(extractor.held_in.is_some());
    }

    #[test]
    fn an_enforced_first_look_that_says_no_leaves_the_cursor_and_the_count_reset() {
        let mut extractor = Extractor::new(config(json!({
            "every_n_turns": 2, "first_look": {"mode": "enforce", "instruction": "judge"}
        })));
        let turns = vec![person("u1", "please remember that I prefer tabs")];
        extractor.turn_ended(&end(&turns, 0));
        let plan = extractor.turn_ended(&end(&turns, 1));
        assert_eq!(plan, Plan::Run { turns_since_last_pass: 2, look: Some(FirstLookMode::Enforce) });
        let skipped = extractor.first_look_answered(Verdict::No, &turns, false, false, 2);
        assert_eq!(skipped, Some(Skip::FirstLook(Verdict::No)));
        assert_eq!((extractor.cursor(), extractor.turns(), extractor.is_running()), (None, 0, false));
        assert_eq!(extractor.started_pass_tail.as_deref(), Some("u1"));
        extractor.turn_ended(&end(&turns, 2));
        extractor.turn_ended(&end(&turns, 3));
        assert_eq!(extractor.first_look_answered(Verdict::Yes, &turns, true, false, 2), Some(Skip::NewerTurn));
        assert_eq!(extractor.turns(), 2);
        assert_eq!(extractor.first_look_answered(Verdict::Error, &turns, false, false, 2), None);
    }

    #[test]
    fn when_overage_first_look_makes_the_look_enforce_when_the_turn_was_billed_to_extra_usage() {
        let mut extractor = Extractor::new(config(json!({
            "every_n_turns": 1, "when_overage": "first_look", "first_look": {"mode": "shadow", "instruction": "judge"}
        })));
        let turns = vec![person("u1", "please remember that I prefer tabs")];
        assert_eq!(extractor.turn_ended(&end(&turns, 0)), Plan::Run { turns_since_last_pass: 1, look: Some(FirstLookMode::Shadow) });
        let mut billed = end(&turns, 0);
        billed.overage_in_use = true;
        assert_eq!(extractor.turn_ended(&billed), Plan::Run { turns_since_last_pass: 1, look: Some(FirstLookMode::Enforce) });
    }

    #[test]
    fn a_pass_that_saves_moves_the_cursor_and_one_that_stops_early_three_times_does_too() {
        let mut extractor = Extractor::new(config(json!({"every_n_turns": 1})));
        let turns = vec![person("u1", "please remember that I prefer tabs"), assistant("a1", "ok")];
        let saved = PassEnd { written: 1, superseded: 0, ended_in_api_error: false, reached_cap: false, cut_short: false, timed_out: false, allowed_writes: 1, threw: false };
        assert!(!extractor.pass_ended(&turns, &saved, "s1"));
        assert_eq!(extractor.cursor(), Some("a1"));

        let capped = PassEnd { written: 0, reached_cap: true, ..saved };
        let mut extractor = Extractor::new(config(json!({"every_n_turns": 1})));
        assert!(extractor.pass_ended(&turns, &capped, "s1"));
        assert_eq!((extractor.cursor(), extractor.stopped_early()), (None, 1));
        extractor.pass_ended(&turns, &capped, "s1");
        assert_eq!((extractor.cursor(), extractor.stopped_early()), (None, 2));
        extractor.pass_ended(&turns, &capped, "s1");
        assert_eq!((extractor.cursor(), extractor.stopped_early()), (Some("a1"), 0));
    }
    #[test]
    fn superseded_writes_hold_the_cursor_for_the_trailing_pass() {
        let mut extractor = Extractor::new(config(json!({"every_n_turns": 1})));
        let turns = vec![person("u1", "please remember my preference")];
        let end = PassEnd { written: 0, superseded: 1, ended_in_api_error: false, reached_cap: false, cut_short: false, timed_out: false, allowed_writes: 0, threw: false };
        assert!(!extractor.pass_ended(&turns, &end, "s1"));
        assert_eq!(extractor.cursor(), None);
        assert_eq!(extractor.stopped_early(), 0);
    }

    #[test]
    fn a_pass_with_nothing_to_save_that_finished_moves_on_and_a_throw_does_not() {
        let mut extractor = Extractor::new(config(json!({"every_n_turns": 1})));
        let turns = vec![person("u1", "please remember that I prefer tabs")];
        let nothing = PassEnd { written: 0, superseded: 0, ended_in_api_error: false, reached_cap: false, cut_short: false, timed_out: false, allowed_writes: 0, threw: false };
        assert!(!extractor.pass_ended(&turns, &nothing, "s1"));
        assert_eq!(extractor.cursor(), Some("u1"));
        let mut extractor = Extractor::new(config(json!({"every_n_turns": 1})));
        assert!(extractor.pass_ended(&turns, &PassEnd { threw: true, ..nothing }, "s1"));
        assert_eq!((extractor.cursor(), extractor.stopped_early()), (None, 1));
    }

    #[test]
    fn a_restarted_worker_resumes_from_the_saved_place() {
        let turns = vec![person("u1", "please remember that I prefer tabs"), assistant("a1", "ok"), person("u2", "and spaces in markdown")];
        let place = Place { turns: 2, cursor: Some("u1".into()), tail: Some("a1".into()), pass_at: Some(5_000.0) };
        let mut late = Extractor::new(config(json!({"carry_across_restarts": true})));
        late.restore(Some(&place), 6_000, &turns);
        assert_eq!((late.cursor(), late.turns(), late.resumed_pass_counted), (Some("a1"), 0, true));
        let mut early = Extractor::new(config(json!({"carry_across_restarts": true})));
        early.restore(Some(&place), 4_000, &turns);
        assert_eq!((early.cursor(), early.turns(), early.resumed_pass_counted), (Some("u1"), 2, false));
        let mut gone = Extractor::new(config(json!({"carry_across_restarts": true})));
        gone.restore(Some(&place), 4_000, &turns[1..]);
        assert_eq!((gone.cursor(), gone.turns()), (None, 2));
        early.restore(None, 0, &turns);
        assert_eq!(early.cursor(), Some("u1"));
    }

    #[test]
    fn a_worker_that_carries_across_restarts_reports_where_it_is() {
        let mut extractor = Extractor::new(config(json!({"every_n_turns": 3, "idle_flush_s": 60, "carry_across_restarts": true})));
        let turns = vec![person("u1", "please remember that I prefer tabs")];
        extractor.turn_ended(&end(&turns, 1_000));
        assert_eq!(extractor.place_out, Some(Place { turns: 1, cursor: None, tail: Some("u1".into()), pass_at: Some(61_000.0) }));
        extractor.turn_ended(&end(&turns, 2_000));
        extractor.turn_ended(&end(&turns, 3_000));
        assert_eq!(extractor.place_out.as_ref().unwrap().pass_at, Some(3_000.0), "the pass starts now");
        extractor.stash_while_running(&turns, 4_000, false, false);
        assert_eq!(extractor.place_out.as_ref().unwrap().pass_at, Some(64_000.0));
        extractor.stash_while_running(&turns, 4_000, false, true);
        assert_eq!(extractor.place_out.as_ref().unwrap().pass_at, None);
    }

    #[test]
    fn at_shutdown_a_place_that_owes_a_pass_is_resent_with_nothing_owed() {
        let mut extractor = Extractor::new(config(json!({"every_n_turns": 5, "carry_across_restarts": true})));
        let turns = vec![person("u1", "please remember that I prefer tabs")];
        extractor.turn_ended(&end(&turns, 1_000));
        let saved = extractor.place_out.clone();
        assert!(extractor.place_at_shutdown(saved.as_ref(), 500_000, None).is_none());
        extractor.disarm_idle();
        let (place, _timer_armed, past_due) = extractor.place_at_shutdown(saved.as_ref(), 500_000, None).unwrap();
        assert_eq!((place.pass_at, past_due), (None, true));
        let mut caught_up = Extractor::new(config(json!({"carry_across_restarts": true})));
        caught_up.cursor = Some("u1".into());
        assert!(caught_up.place_at_shutdown(saved.as_ref(), 500_000, None).is_none());
    }

    #[test]
    fn a_place_the_schema_rejects_is_not_taken() {
        let ok = Place::parse(&json!({"turns": 2, "cursor": "u1", "tail": null, "passAt": 5.5})).unwrap();
        assert_eq!((ok.turns, ok.cursor.as_deref(), ok.tail.clone(), ok.pass_at), (2, Some("u1"), None, Some(5.5)));
        assert!(Place::parse(&json!({"turns": 101})).is_none());
        assert!(Place::parse(&json!({"turns": 1, "cursor": ""})).is_none());
        assert_eq!(Place::parse(&ok.to_json()), Some(ok));
    }

    #[test]
    fn the_first_look_reads_the_newest_exchanges_that_fit() {
        let turns = vec![
            person("u0", "old question here"),
            assistant("a0", "old answer"),
            person("u1", "new fact: I prefer tabs"),
            assistant("a1", "Noted, tabs it is."),
        ];
        let seen = first_look_exchanges(&turns, Some("a0"), 1, 12_000);
        assert_eq!(seen.text, "User: new fact: I prefer tabs\n\nAssistant: Noted, tabs it is.");
        assert_eq!(seen.user_turns, 1);
        let wide = first_look_exchanges(&turns, Some("a0"), 5, 12_000);
        assert_eq!(wide.text, "User: old question here\n\nAssistant: old answer\n\nUser: new fact: I prefer tabs\n\nAssistant: Noted, tabs it is.");
        assert_eq!(wide.user_turns, 2);
        let stale = first_look_exchanges(&turns, Some("a1"), 5, 12_000);
        assert_eq!((stale.text.as_str(), stale.user_turns), ("", 0));
        let tight = first_look_exchanges(&turns, Some("a0"), 5, 50);
        assert!(tight.text.starts_with("User: new fact: I prefer tabs"), "{}", tight.text);
        assert!(tight.text.ends_with("Assistant: \u{2026} it is."), "{}", tight.text);
        assert!(!tight.text.contains("old"));
    }

    #[test]
    fn the_first_look_answer_is_a_boolean_or_an_error() {
        assert_eq!(first_look_verdict("{\"write_likely\": true}"), Verdict::Yes);
        assert_eq!(first_look_verdict(" {\"write_likely\":false} "), Verdict::No);
        assert_eq!(first_look_verdict("{\"write_likely\":\"yes\"}"), Verdict::Error);
        assert_eq!(first_look_verdict("maybe"), Verdict::Error);
    }

    #[test]
    fn word_counts_buckets_and_spaceless_scripts() {
        assert!(enough_words("one two three", 3));
        assert!(!enough_words("one two", 3));
        assert!(enough_words("\u{4f60}\u{597d}\u{4e16}\u{754c}\u{5417}\u{5462}", 3), "six characters of Han count as three words");
        assert_eq!(prose_words("\u{4f60}\u{597d}\u{4e16}\u{754c}"), 2);
        assert_eq!([2, 3, 9, 10, 39, 40].map(words_bucket), ["0-2", "3-9", "3-9", "10-39", "10-39", "40+"]);
        assert!(write_tool("mcp__memory__memory_str_replace"));
        assert!(!write_tool("mcp__memory__memory_read"));
        assert!(!write_tool("memory_write"));
    }

    #[test]
    fn a_pass_that_ended_in_an_api_error_or_hit_its_cap_is_unfinished() {
        let capped = vec![Turn { max_turns_reached: true, ..Turn::default() }];
        assert!(reached_cap(&capped));
        let errored = vec![assistant("a1", "ok"), Turn { api_error: true, ..assistant("a2", "boom") }];
        assert!(ended_in_api_error(&errored));
        assert!(!ended_in_api_error(&[Turn { api_error: true, ..assistant("a2", "boom") }, assistant("a3", "fine")]));
    }
}
