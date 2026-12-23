use std::sync::{Arc, LazyLock};
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::{json, Map, Value};

use crate::hooks::{HookAttachment, HookEvent, HookRunner};
use crate::permissions::Mode;
use crate::tools::Runtime;

pub(crate) enum Decision {
    Proceed,
    Block(String),
    Ask(Option<String>),
}

pub(crate) struct Verdict {
    pub decision: Decision,
    pub messages: Vec<String>,
    pub skip_confirm: bool,
}

pub(crate) type Ask = (Value, Option<String>);

pub(crate) fn mode_model(setting: Option<&str>, base: &str, mode: Mode) -> String {
    crate::plan_model::resolve_with(setting, mode, base)
}

pub(crate) fn asks(
    rt: &Runtime,
    mode: Mode,
    session: (Option<&str>, &str),
    pick: (Option<&str>, &str),
    source: &str,
    context_tokens: u64,
) -> Vec<Ask> {
    let other = if mode == Mode::Plan { Mode::Default } else { Mode::Plan };
    let mut moves: Vec<(String, String)> = Vec::new();
    for mode in [mode, other] {
        let from = mode_model(session.0, session.1, mode);
        let to = mode_model(pick.0, pick.1, mode);
        if from != to && !moves.iter().any(|(seen_from, seen_to)| *seen_from == from && *seen_to == to) {
            moves.push((from, to));
        }
    }
    moves
        .into_iter()
        .map(|(from, to)| {
            let payload = payload(rt, "PreModelSwitch", &from, &to, pick.0, source, context_tokens);
            (payload, query(&to))
        })
        .collect()
}

pub(crate) fn asked(rt: &Runtime) -> bool {
    rt.hooks.has(HookEvent::PreModelSwitch)
}

fn query(to: &str) -> Option<String> {
    let id = crate::model::canonical(to);
    crate::model::info(&id).is_some().then_some(id)
}

fn payload(rt: &Runtime, event: &str, from: &str, to: &str, requested: Option<&str>, source: &str, context_tokens: u64) -> Value {
    let mut payload = crate::notify::session_fields(rt);
    payload.insert("hook_event_name".into(), json!(event));
    payload.insert("from_model".into(), json!(from));
    payload.insert("to_model".into(), json!(to));
    payload.insert("requested_model".into(), json!(requested));
    payload.insert("source".into(), json!(source));
    payload.extend(recache(rt, to, context_tokens));
    Value::Object(payload)
}

fn recache(rt: &Runtime, to: &str, tokens: u64) -> Map<String, Value> {
    let ttl = cache_ttl(rt);
    let (usd, pricing) = write_cost(to, tokens, ttl);
    let mut fields = Map::new();
    fields.insert("context_tokens".into(), json!(tokens));
    fields.insert("prompt_cache_warm".into(), json!(cache_warm(rt, None)));
    fields.insert("cache_ttl".into(), json!(ttl));
    fields.insert("estimated_cache_write_usd".into(), json!((usd * 1e4).round() / 1e4));
    fields.insert("pricing".into(), json!(pricing));
    fields
}

fn cache_ttl(rt: &Runtime) -> &'static str {
    rt.current_conversation_id()
        .ok()
        .and_then(|session| crate::prompt_cache::summary(&session, crate::transcript::now_millis()))
        .map(|summary| summary.ttl)
        .unwrap_or_else(|| if crate::api::cache_ttl_1h(true, rt.api.cache_1h_eligible()) { "1h" } else { "5m" })
}

const DEFAULT_WRITE_RATES: (f64, f64) = (6.25, 10.0);

fn without_window(model: &str) -> String {
    let mut out = model.to_string();
    for marker in ["[1m]", "[2m]"] {
        while let Some(at) = out.to_ascii_lowercase().find(marker) {
            out.replace_range(at..at + marker.len(), "");
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Rates {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub write_5m: f64,
    pub write_1h: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct PriceRow {
    base: Rates,
    long_prompt: Option<(f64, Rates)>,
}

impl PriceRow {
    fn parse(row: &Value) -> Option<PriceRow> {
        let rate = |value: &Value, key: &str| value.get(key).and_then(Value::as_f64);
        let legacy = rate(row, "cacheWrite");
        let base = Rates {
            input: rate(row, "input")?,
            output: rate(row, "output")?,
            cache_read: rate(row, "cacheRead")?,
            write_5m: rate(row, "cacheWrite5m").or(legacy)?,
            write_1h: rate(row, "cacheWrite1h").or(legacy)?,
        };
        let long_prompt = row.get("longPrompt").and_then(|tier| {
            Some((
                rate(tier, "abovePromptTokens")?,
                Rates {
                    input: rate(tier, "input")?,
                    output: rate(tier, "output")?,
                    cache_read: rate(tier, "cacheRead")?,
                    write_5m: rate(tier, "cacheWrite5m")?,
                    write_1h: rate(tier, "cacheWrite1h")?,
                },
            ))
        });
        Some(PriceRow { base, long_prompt })
    }

    pub(crate) fn tier(&self, prompt_tokens: u64) -> &Rates {
        match &self.long_prompt {
            Some((above, rates)) if prompt_tokens as f64 > *above => rates,
            _ => &self.base,
        }
    }
}

pub(crate) struct OrgPricing {
    pub multiplier: f64,
    exact: std::collections::HashMap<String, PriceRow>,
    builtin: std::collections::HashMap<String, PriceRow>,
    overrides: Map<String, Value>,
}

impl OrgPricing {
    pub(crate) fn load() -> Option<OrgPricing> {
        let source = crate::managed_settings::model_pricing()?;
        let overrides = crate::config::setting_by_source("modelOverrides")
            .into_iter()
            .find(|(source, _)| source == "policySettings")
            .and_then(|(_, value)| value.as_object().cloned())
            .unwrap_or_default();
        Self::compile(&source, overrides)
    }

    pub(crate) fn compile(source: &Value, overrides: Map<String, Value>) -> Option<OrgPricing> {
        let multiplier = source.get("multiplier").and_then(Value::as_f64).unwrap_or(1.0);
        let mut exact = std::collections::HashMap::new();
        let mut builtin = std::collections::HashMap::new();
        for (key, row) in source.get("overrides").and_then(Value::as_object).into_iter().flatten() {
            let Some(row) = PriceRow::parse(row) else { continue };
            let spelled = without_window(key).to_lowercase();
            if exact.contains_key(&spelled) {
                continue;
            }
            exact.insert(spelled.clone(), row);
            let id = crate::model::canonical(&spelled);
            if crate::model::family_alias(&spelled).is_none() && crate::model::info(&id).is_some() {
                builtin.entry(id).or_insert(row);
            }
        }
        if exact.is_empty() && multiplier == 1.0 {
            return None;
        }
        Some(OrgPricing { multiplier, exact, builtin, overrides })
    }

    pub(crate) fn row(&self, model: &str) -> Option<&PriceRow> {
        if let Some(row) = self.exact.get(&without_window(model).to_lowercase()) {
            return Some(row);
        }
        if self.builtin.is_empty() {
            return None;
        }
        let named = self
            .overrides
            .iter()
            .find(|(_, spelling)| spelling.as_str().is_some_and(|spelling| spelling.eq_ignore_ascii_case(model)))
            .map_or(model, |(id, _)| id.as_str());
        self.builtin.get(&crate::model::canonical(named))
    }
}

pub(crate) fn write_cost(model: &str, tokens: u64, ttl: &str) -> (f64, &'static str) {
    write_cost_with(OrgPricing::load().as_ref(), model, tokens, ttl)
}

fn write_cost_with(org: Option<&OrgPricing>, model: &str, tokens: u64, ttl: &str) -> (f64, &'static str) {
    let multiplier = org.map_or(1.0, |org| org.multiplier);
    let millions = tokens as f64 / 1_000_000.0;
    let by_ttl = |rates: (f64, f64)| if ttl == "1h" { rates.1 } else { rates.0 };
    if let Some(rates) = org.and_then(|org| org.row(model)).map(|row| row.tier(tokens)) {
        return (millions * by_ttl((rates.write_5m, rates.write_1h)) * multiplier, "configured");
    }
    match crate::model::cache_write_rates(model, tokens) {
        Some(rates) => (millions * by_ttl(rates) * multiplier, if multiplier != 1.0 { "configured" } else { "catalog" }),
        None => (millions * by_ttl(DEFAULT_WRITE_RATES) * multiplier, "default"),
    }
}

pub(crate) fn caching_disabled_variables() -> Vec<&'static str> {
    [
        "DISABLE_PROMPT_CACHING",
        "DISABLE_PROMPT_CACHING_HAIKU",
        "DISABLE_PROMPT_CACHING_OPUS",
        "DISABLE_PROMPT_CACHING_SONNET",
        "DISABLE_PROMPT_CACHING_FABLE",
    ]
    .into_iter()
    .filter(|name| crate::env_registry::env_bool(name))
    .collect()
}

pub(crate) fn caching(model: &str) -> bool {
    use crate::env_registry::env_bool;
    let same_id = |a: &str, b: &str| crate::model::canonical(a) == crate::model::canonical(b);
    if env_bool("DISABLE_PROMPT_CACHING") {
        return false;
    }
    if env_bool("DISABLE_PROMPT_CACHING_HAIKU") && same_id(model, &crate::model::family_default("haiku")) {
        return false;
    }
    if env_bool("DISABLE_PROMPT_CACHING_SONNET") && same_id(model, &crate::model::family_default("sonnet")) {
        return false;
    }
    if env_bool("DISABLE_PROMPT_CACHING_OPUS") && same_id(model, &crate::model::family_default("opus")) {
        return false;
    }
    if env_bool("DISABLE_PROMPT_CACHING_FABLE")
        && (model.contains("claude-fable-") || same_id(model, &crate::model::family_default("fable")))
    {
        return false;
    }
    !(env_bool("DISABLE_PROMPT_CACHING_MYTHOS") && model.contains("claude-mythos-"))
}

struct Reply {
    model: String,
    at: Option<u128>,
}

fn last_reply(rt: &Runtime) -> Option<Reply> {
    let path = rt.session.lock().ok().and_then(|session| session.as_ref().map(|session| session.path.clone()))?;
    let text = std::fs::read_to_string(path).ok()?;
    text.lines().rev().find_map(|line| {
        let record: Value = serde_json::from_str(line).ok()?;
        if record["type"] != "assistant" || record["isSidechain"] == true {
            return None;
        }
        let model = record.pointer("/message/model")?.as_str().filter(|model| *model != "<synthetic>")?;
        let at = record["timestamp"]
            .as_str()
            .and_then(|stamp| chrono::DateTime::parse_from_rfc3339(stamp).ok())
            .and_then(|stamp| u128::try_from(stamp.timestamp_millis()).ok());
        Some(Reply { model: model.to_string(), at })
    })
}

fn cache_warm(rt: &Runtime, reply: Option<&Reply>) -> bool {
    let model = rt.model.lock().map(|model| model.clone()).unwrap_or_default();
    if !caching(&model) {
        return false;
    }
    let session = rt.current_conversation_id().ok();
    let now = crate::transcript::now_millis();
    let renewed = session.as_deref().and_then(|session| crate::prompt_cache::summary(session, now)).map(|summary| summary.last_activity_at);
    let requested = session.as_deref().and_then(crate::prompt_cache::last_request_at);
    let Some(last_warm) = [reply.and_then(|reply| reply.at), requested, renewed].into_iter().flatten().max() else {
        return false;
    };
    let ttl_ms: u128 = if cache_ttl(rt) == "1h" { 3_600_000 } else { 300_000 };
    now.saturating_sub(last_warm) < ttl_ms
}

static CACHE_MISS_ACKED: Mutex<Option<u64>> = parking_lot::const_mutex(None);

pub(crate) fn ack_cache_miss(rt: &Runtime) {
    *CACHE_MISS_ACKED.lock() = Some(crate::goal::output_tokens(rt));
}

fn spent_since_ack(rt: &Runtime) -> bool {
    let spent = crate::goal::output_tokens(rt);
    spent != 0 && Some(spent) != *CACHE_MISS_ACKED.lock()
}

static SERVED: LazyLock<Mutex<std::collections::HashMap<String, std::collections::HashSet<String>>>> = LazyLock::new(Default::default);

pub(crate) fn note_served(requested: &str, served: &str) {
    let requested = without_window(requested);
    if served.is_empty() || requested == served {
        return;
    }
    SERVED.lock().entry(requested).or_default().insert(served.to_string());
}

fn served_in_place(requested: &str, served: &str) -> bool {
    SERVED.lock().get(requested).is_some_and(|models| models.contains(served))
}

pub(crate) fn cache_miss_ahead(rt: &Runtime, target: &str, current: &str) -> bool {
    let reply = last_reply(rt);
    if !cache_warm(rt, reply.as_ref()) || !spent_since_ack(rt) {
        return false;
    }
    let target = without_window(target);
    if target == without_window(current) {
        return false;
    }
    let requested = rt.current_conversation_id().ok().and_then(|session| crate::prompt_cache::last_request_at(&session));
    let answered = reply.filter(|reply| reply.at.is_some_and(|at| requested.is_none_or(|requested| at >= requested)));
    !answered.is_some_and(|reply| reply.model == target || served_in_place(&target, &reply.model))
}

pub(crate) fn effort_miss_ahead(rt: &Runtime, picked: &str, current: &str, target: &str) -> bool {
    if !cache_warm(rt, last_reply(rt).as_ref()) || !spent_since_ack(rt) || !crate::model::supports_effort(target) {
        return false;
    }
    if crate::api::per_turn_control(target) {
        return false;
    }
    if crate::effort_command::env_override().is_some() || crate::effort_command::locked(target).is_some() {
        return false;
    }
    crate::model::clamp_effort(target, picked) != crate::model::clamp_effort(target, current)
}

pub(crate) async fn ask(hooks: Arc<HookRunner>, asks: Vec<Ask>) -> Verdict {
    let mut messages = Vec::new();
    let mut asked = false;
    let mut ask_reason = None;
    let mut skip_confirm = !asks.is_empty();
    for (payload, query) in asks {
        let session = payload["session_id"].as_str().unwrap_or_default().to_string();
        let tool_use_id = uuid::Uuid::new_v4().to_string();
        let run = hooks.run_event(HookEvent::PreModelSwitch, query.as_deref(), &tool_use_id, &payload).await;
        hooks.stream_progress(&run.records, &session);
        let mut cancelled = None;
        for record in &run.attachments {
            let record = &record.attachment;
            let name = record["hookName"].as_str().unwrap_or_default();
            match record["type"].as_str() {
                Some("hook_system_message") => messages.push(record["content"].as_str().unwrap_or_default().to_string()),
                Some("hook_non_blocking_error") => {
                    let stderr = record["stderr"].as_str().unwrap_or_default().trim();
                    messages.push(if stderr.is_empty() {
                        format!("PreModelSwitch hook {name} failed")
                    } else {
                        format!("PreModelSwitch hook {name} failed: {stderr}")
                    });
                }
                Some("hook_cancelled") => {
                    cancelled.get_or_insert_with(|| format!("PreModelSwitch hook {name} did not respond before its timeout"));
                }
                _ => {}
            }
        }
        if let Some(reason) = run.blocking.or(cancelled) {
            return Verdict { decision: Decision::Block(reason), messages, skip_confirm: false };
        }
        match run.permission {
            Some("ask") => {
                asked = true;
                ask_reason = ask_reason.or(run.permission_reason);
            }
            permission => skip_confirm = skip_confirm && permission == Some("allow"),
        }
    }
    let decision = if asked { Decision::Ask(ask_reason) } else { Decision::Proceed };
    Verdict { decision, messages, skip_confirm }
}

pub(crate) fn display_name(value: Option<&str>, resolved: &str) -> String {
    if let Some(pair) = value.and_then(crate::plan_model::pair) {
        let label = crate::model::family_label;
        return format!("{} in plan mode, else {}", label(pair.plan), label(pair.run));
    }
    match value {
        Some(_) => crate::prompt::model_display_name(resolved),
        None => format!("{} (default)", crate::prompt::model_display_name(resolved)),
    }
}

pub(crate) fn blocked_text(value: Option<&str>, resolved: &str, reason: &str, messages: &[String]) -> String {
    let name = display_name(value, resolved);
    let mut lines = vec![if reason.is_empty() {
        format!("Model switch to {name} was blocked by a PreModelSwitch hook")
    } else {
        format!("Model switch to {name} was blocked by a PreModelSwitch hook: {}", hook_text(reason))
    }];
    lines.extend(messages.iter().map(|message| hook_text(message)));
    lines.join("\n")
}

const TEXT_LIMIT: usize = 2000;

pub(crate) fn hook_text(text: &str) -> String {
    let text = text.trim_end_matches(|ch: char| ch.is_whitespace() || ch == '\u{feff}');
    let mut cut = String::new();
    let mut units = 0;
    for ch in text.chars() {
        units += ch.len_utf16();
        if units > TEXT_LIMIT {
            break;
        }
        cut.push(ch);
    }
    let truncated = cut.len() < text.len();
    let mut cut = cut.replace('\t', " ");
    if truncated {
        cut.push('\u{2026}');
    }
    drawable(&cut).chars().map(|ch| if matches!(ch, '\n' | '\r' | '\u{2028}' | '\u{2029}') { '\u{fffd}' } else { ch }).collect()
}

pub(crate) fn hook_lines(text: &str) -> String {
    let mut cut = String::new();
    let mut units = 0;
    for ch in text.chars() {
        units += ch.len_utf16();
        if units > TEXT_LIMIT {
            break;
        }
        cut.push(ch);
    }
    let truncated = cut.len() < text.len();
    let mut cut = cut.replace('\t', " ");
    if truncated {
        cut.push('\u{2026}');
    }
    safe_lines(&limit_stacks(&drawable(&cut)))
}

static MARK: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^\p{M}$").expect("valid pattern"));

fn limit_stacks(text: &str) -> String {
    let stacking = |ch: char| {
        let mut buf = [0u8; 4];
        let stripped: String = std::iter::once(ch).filter(|ch| !matches!(*ch as u32, 0xFE0E | 0xFE0F | 0x180B..=0x180F)).collect();
        MARK.is_match(ch.encode_utf8(&mut buf)) || bun_width::width(&stripped) == 0
    };
    let mut out = String::new();
    let mut run = 0;
    let mut over = false;
    for ch in text.chars() {
        if ch == '\n' || !stacking(ch) {
            if over {
                out.push('\u{fffd}');
                over = false;
            }
            out.push(ch);
            run = 0;
        } else if run < 8 {
            out.push(ch);
            run += 1;
        } else {
            over = true;
        }
    }
    if over {
        out.push('\u{fffd}');
    }
    out
}

static IGNORABLE_OR_FORMAT: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^[\p{Default_Ignorable_Code_Point}\p{Cf}]$").expect("valid pattern"));

fn drawable(text: &str) -> String {
    let blanked: String = text
        .chars()
        .map(|ch| {
            let code = ch as u32;
            let mut buf = [0u8; 4];
            let listed = IGNORABLE_OR_FORMAT.is_match(ch.encode_utf8(&mut buf))
                || matches!(code, 0x2028 | 0x2029 | 0x2800 | 0x10EEEE);
            let kept = (8204..=8207).contains(&code) || code == 1564 || (65024..=65039).contains(&code)
                || (6155..=6159).contains(&code) || code == 10240;
            if listed && !kept { '\u{fffd}' } else { ch }
        })
        .collect();
    safe_lines(&blanked)
}

fn bidi_control(code: u32) -> bool {
    code == 1564 || (8234..=8238).contains(&code) || (8294..=8297).contains(&code)
}

fn safe_lines(text: &str) -> String {
    let replaced: String = text
        .chars()
        .filter(|ch| !matches!(*ch as u32, 65038 | 65039))
        .map(|ch| {
            let code = ch as u32;
            let control = code != 9 && code != 10 && (code < 32 || (127..=159).contains(&code));
            if control || bidi_control(code) { '\u{fffd}' } else { ch }
        })
        .collect();
    replaced.split('\n').map(|line| if line.is_empty() { String::new() } else { settle(line) }).collect::<Vec<_>>().join("\n")
}

fn expected_width(grapheme: &str) -> i64 {
    if grapheme.encode_utf16().count() == 1 {
        let code = grapheme.chars().next().map_or(0, |ch| ch as u32);
        if code <= 31 {
            return 0;
        }
        if bidi_control(code) {
            return 1;
        }
    }
    bun_width::width(grapheme) as i64
}

fn adds_up(text: &str) -> bool {
    let mut prefix = String::new();
    let mut before = 0i64;
    for grapheme in bun_width::graphemes::graphemes(text) {
        prefix.push_str(grapheme);
        let now = bun_width::width(&prefix) as i64;
        let added = now - before;
        before = now;
        if added != expected_width(grapheme) {
            return false;
        }
    }
    true
}

fn repair(text: &str) -> String {
    let mut out = String::new();
    let mut prefix = String::new();
    let mut before = 0i64;
    for grapheme in bun_width::graphemes::graphemes(text) {
        prefix.push_str(grapheme);
        let now = bun_width::width(&prefix) as i64;
        let added = now - before;
        before = now;
        if added == expected_width(grapheme) {
            out.push_str(grapheme);
        } else {
            out.push('\u{fffd}');
        }
    }
    out
}

fn settle(line: &str) -> String {
    let mut text = line.to_string();
    for _ in 0..16 {
        if adds_up(&text) {
            return text;
        }
        let next = repair(&text);
        if next == text {
            break;
        }
        text = next;
    }
    if adds_up(&text) {
        return text;
    }
    bun_width::graphemes::graphemes(&text).map(|_| '\u{fffd}').collect()
}

pub(crate) fn default_label() -> String {
    let tier = crate::agent::tier_default_model();
    let (setting, source) = crate::model::access::default_setting(tier);
    if source != crate::model::access::DefaultSource::Tier {
        let shown = crate::model::display(&setting).unwrap_or_else(|| crate::prompt::model_display_name(&setting));
        return format!("{shown}{}", crate::model::access::source_suffix(source));
    }
    if opus_tier() {
        let opus = crate::agent::family_default("opus").unwrap_or_else(|| crate::agent::resolve_model_alias("opus"));
        let shown = crate::model::display(&opus).unwrap_or_else(|| "Opus".into());
        let context = if crate::plan_model::long_context_opt_in(&opus) { " with 1M context" } else { "" };
        return format!("{shown}{context} \u{b7} {}", crate::model::slogan("opus"));
    }
    let sonnet = crate::agent::family_default("sonnet").unwrap_or_else(|| crate::agent::resolve_model_alias("sonnet"));
    let shown = crate::model::display(&sonnet).unwrap_or_else(|| "Sonnet".into());
    format!("{shown} \u{b7} {}", crate::model::slogan("sonnet"))
}

fn opus_tier() -> bool {
    let stored = crate::oauth::load();
    let plan = stored.as_ref().and_then(|stored| stored.subscription_type.as_deref().map(str::to_string));
    let tier = stored.as_ref().and_then(|stored| stored.rate_limit_tier.clone());
    let seat = crate::config::global_oauth_account()
        .and_then(|account| account.get("seatTier").and_then(Value::as_str).map(str::to_string));
    match plan.as_deref() {
        Some("max") => true,
        Some("team") if tier.as_deref() == Some("default_claude_max_5x") => true,
        Some("enterprise") if seat.as_deref() == Some("enterprise_usage_based") => true,
        Some("enterprise" | "team" | "pro") => !sonnet_only(),
        _ => false,
    }
}

pub(crate) fn sonnet_only() -> bool {
    let set = |name: &str| crate::runtime_env::var_os(name).is_some();
    set("ANTHROPIC_DEFAULT_SONNET_MODEL") && !set("ANTHROPIC_DEFAULT_OPUS_MODEL") && !crate::model::access::restricted()
}

static PINNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(crate) fn pin_model() {
    PINNED.store(true, std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn pinned() -> bool {
    PINNED.load(std::sync::atomic::Ordering::Relaxed)
}

pub(crate) fn unpin_model() {
    PINNED.store(false, std::sync::atomic::Ordering::Relaxed);
}

static INITIAL: Mutex<Option<String>> = parking_lot::const_mutex(None);

pub(crate) fn note_initial_model(setting: Option<&str>) {
    *INITIAL.lock() = setting.map(str::to_string);
}

static RESUME_WARNING: Mutex<Option<String>> = parking_lot::const_mutex(None);

pub(crate) fn note_resume_warning(text: String) {
    *RESUME_WARNING.lock() = Some(text);
}

pub(crate) fn take_resume_warning() -> Option<String> {
    RESUME_WARNING.lock().take()
}

pub(crate) fn model_pinned() -> bool {
    let set = |name: &str| crate::runtime_env::var(name).is_ok_and(|value| !value.is_empty());
    PINNED.load(std::sync::atomic::Ordering::Relaxed)
        || [
            "ANTHROPIC_MODEL",
            "ANTHROPIC_DEFAULT_FABLE_MODEL",
            "ANTHROPIC_DEFAULT_OPUS_MODEL",
            "ANTHROPIC_DEFAULT_SONNET_MODEL",
            "ANTHROPIC_DEFAULT_HAIKU_MODEL",
        ]
        .into_iter()
        .any(set)
        || env_default_rules()
        || !matches!(crate::tips::provider(), "firstParty" | "anthropicAws" | "anthropicGoogleCloud" | "gateway")
}

fn env_default_rules() -> bool {
    crate::config::setting_by_source("model").pop().and_then(|(_, value)| value.as_str().map(str::to_string)).is_none()
        && crate::model::access::env_default().is_some()
}

const UNKNOWN_FAMILY: &str = "not a model this version of MikMik recognizes";
const NOT_ALLOWED: &str = "not allowed by this account's model settings";
const RETIRED: &str = "retired";

enum Found {
    Nothing,
    ModeDependent,
    Declined(String, &'static str),
    Model(String),
}

fn without_1m(model: &str) -> &str {
    if model.len() >= 4 && model[model.len() - 4..].eq_ignore_ascii_case("[1m]") { &model[..model.len() - 4] } else { model }
}

fn asks_1m(model: &str) -> bool {
    crate::config::env_flag("CLAUDE_CODE_DISABLE_1M_CONTEXT") != Some(true) && model.to_ascii_lowercase().contains("[1m]")
}

pub(crate) fn reply_model(record: &Value, custom_endpoint: bool) -> Option<&str> {
    if record["type"] != "assistant" || record["isMeta"] == true || record["isSidechain"] == true {
        return None;
    }
    let reported = record.pointer("/message/model")?.as_str().filter(|model| *model != "<synthetic>")?;
    // A gateway may report the upstream deployment rather than the routing
    // name it accepts. Never substitute that deployment for a missing route.
    if custom_endpoint {
        record["requestedModel"].as_str().filter(|model| !model.is_empty())
    } else {
        Some(reported)
    }
}

/// Whether a reply of the model `id` may come from either mode of `configured`,
/// a setting that runs another model in plan mode.
fn mode_dependent(configured: Option<&str>, id: &str) -> bool {
    match configured.map(without_1m) {
        Some("haiku") => id.contains("haiku") || id.contains("sonnet"),
        Some(setting) => crate::plan_model::pair(setting).is_some_and(|pair| id.contains(pair.plan) || id.contains(pair.run)),
        None => false,
    }
}

fn decline_reason(model: &str, known: bool) -> Option<&'static str> {
    let is_default = without_1m(&crate::requested_model_id(model)).eq_ignore_ascii_case(without_1m(&crate::agent::default_model()));
    if !known {
        Some(UNKNOWN_FAMILY)
    } else if !is_default && !crate::model::access::allowed(model) {
        Some(NOT_ALLOWED)
    } else if crate::model::deprecation(model).is_some_and(|notice| notice.remapped_to.is_some() || notice.past) {
        Some(RETIRED)
    } else {
        None
    }
}

/// Whether the reply of `model` ran with the 1M window that `setting` asks for.
fn ran_wide(model: &str, id: &str, setting: Option<&str>, resolved: Option<&str>) -> bool {
    if !setting.is_some_and(asks_1m) && !resolved.is_some_and(asks_1m) {
        return false;
    }
    let same = resolved.map(without_window).as_deref() == Some(without_window(model).as_str())
        || setting.is_some_and(|setting| crate::model::canonical(&crate::requested_model_id(&without_window(setting))) == id);
    let paired = resolved.is_some_and(|resolved| without_1m(resolved).eq_ignore_ascii_case(without_1m(model)));
    (same || paired) && crate::agent::one_m_via_beta(model)
}

fn early_access(model: &str) -> bool {
    model.to_ascii_lowercase().split('[').next().is_some_and(|name| name.ends_with("-eap"))
}

fn last_reply_model(records: &[Value], setting: Option<&str>) -> Found {
    let resolved = setting.map(crate::requested_model_id);
    let base = resolved.as_deref().map(without_window);
    let configured = crate::config::setting_by_source("model").pop().and_then(|(_, value)| value.as_str().map(str::to_string));
    let custom_endpoint = !crate::cloud::first_party_base_url();
    let Some(model) = records.iter().rev().find_map(|record| reply_model(record, custom_endpoint)) else {
        return Found::Nothing;
    };
    let id = crate::model::canonical(model);
    let early = early_access(model);
    if !early && mode_dependent(configured.as_deref(), &id) {
        return Found::ModeDependent;
    }
    let known = crate::model::info(&id).is_some() || early || base.as_deref() == Some(without_window(model).as_str())
        || (custom_endpoint && crate::model::gateway_discovery::rows().iter().any(|row| !row.disabled && row.value == model));
    if let Some(reason) = decline_reason(model, known) {
        return Found::Declined(model.to_string(), reason);
    }
    let window = if ran_wide(model, &id, setting, resolved.as_deref()) { "[1m]" } else { "" };
    Found::Model(format!("{model}{window}"))
}

pub(crate) async fn restore_on_resume(api: &crate::api::ApiClient, records: &[Value], setting: Option<&str>, fork: bool) -> (Option<String>, Option<String>) {
    if model_pinned() {
        return (None, None);
    }
    let mut found = last_reply_model(records, setting);
    if let Found::Declined(model, NOT_ALLOWED) = &found {
        let reprobe = crate::model::access::reprobe_entitlement(api, model).await;
        if model_pinned() {
            return (None, None);
        }
        if reprobe == crate::model::access::Reprobe::Overturned {
            found = last_reply_model(records, setting);
        }
    }
    match found {
        Found::Nothing | Found::ModeDependent => (None, None),
        Found::Declined(model, reason) => {
            let using = setting.map(without_window).filter(|setting| !setting.is_empty()).unwrap_or_else(|| "the default model".into());
            (None, Some(format!("Session model {model} could not be restored ({reason}) \u{2014} using {using} instead.")))
        }
        Found::Model(model) => {
            let fallback = records.iter().rev().find(|record| record["type"] == "system" && record["subtype"] == "model_refusal_fallback");
            let fallback_model = fallback.and_then(|record| record["fallbackModel"].as_str()).map(without_window);
            let restored = without_window(&model);
            let fell_back = fallback_model
                .as_deref()
                .is_some_and(|fallback| fallback == restored || crate::model::canonical(fallback) == crate::model::canonical(&restored));
            if !fell_back {
                pin_model();
                return (Some(model), None);
            }
            if fork {
                return (None, None);
            }
            let neutralized = fallback.is_some_and(|record| record["neutralizedByFork"] == true);
            if neutralized && fallback_model.as_deref() == Some(restored.as_str()) {
                return (None, None);
            }
            pin_model();
            let initial = INITIAL.lock().clone();
            crate::refusal_fallback::latch_model(&model, initial, &model, false);
            (Some(model), None)
        }
    }
}

const LANDING_WAIT: Duration = Duration::from_millis(5000);

struct Landing {
    session_id: String,
    to_model: String,
    records: Vec<HookAttachment>,
    key: String,
}

#[derive(Default)]
struct Post {
    next: Option<(&'static str, Option<String>)>,
    landed_on: Option<(String, String)>,
    pending: Vec<Landing>,
    in_flight: usize,
}

static POST: LazyLock<Mutex<Post>> = LazyLock::new(|| Mutex::new(Post::default()));
static LANDED: LazyLock<tokio::sync::Notify> = LazyLock::new(tokio::sync::Notify::new);

pub(crate) fn note_source(moves: bool, source: &'static str, requested: Option<&str>) {
    if moves {
        POST.lock().next = Some((source, requested.map(str::to_string)));
    }
}

pub(crate) fn switched(rt: &Arc<Runtime>, from: String, to: String, context_tokens: u64) {
    let (source, requested) = POST.lock().next.take().unwrap_or(("auto", None));
    let session_id = session_of(rt);
    {
        let mut post = POST.lock();
        post.landed_on = Some((session_id.clone(), to.clone()));
        if !rt.hooks.has(HookEvent::PostModelSwitch) {
            return;
        }
        post.in_flight += 1;
    }
    let payload = payload(rt, "PostModelSwitch", &from, &to, requested.as_deref(), source, context_tokens);
    let hooks = rt.hooks.clone();
    tokio::spawn(async move {
        let query = query(&to);
        let tool_use_id = uuid::Uuid::new_v4().to_string();
        let run = hooks.run_event(HookEvent::PostModelSwitch, query.as_deref(), &tool_use_id, &payload).await;
        hooks.stream_progress(&run.records, &session_id);
        let hook_name = format!("PostModelSwitch:{}", crate::model::canonical(&to));
        let mut contexts = Vec::new();
        let mut records = Vec::new();
        let mut blocks = run.blockings.into_iter().zip(run.blocking_at).peekable();
        let mut file_blocks = |records: &mut Vec<HookAttachment>, read: usize| {
            while let Some(((text, command), _)) = blocks.next_if(|(_, at)| *at <= read) {
                records.push(HookAttachment {
                    attachment: json!({
                        "type": "hook_non_blocking_error",
                        "hookName": hook_name,
                        "toolUseID": uuid::Uuid::new_v4().to_string(),
                        "hookEvent": "PostModelSwitch",
                        "stderr": text,
                        "stdout": "",
                        "exitCode": 2,
                        "command": command,
                    }),
                    rendered: None,
                });
            }
        };
        for (read, record) in run.attachments.into_iter().enumerate() {
            file_blocks(&mut records, read);
            let kind = record.attachment["type"].as_str().map(str::to_string);
            match kind.as_deref() {
                Some("hook_success") => {
                    if let Some(content) = record.attachment["content"].as_str().filter(|content| !content.is_empty()) {
                        contexts.push(content.to_string());
                    }
                    records.push(record);
                }
                Some("hook_additional_context") => {
                    contexts.extend(record.attachment["content"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string));
                }
                Some("hook_blocking_error") => {}
                _ => records.push(record),
            }
        }
        file_blocks(&mut records, usize::MAX);
        let key = serde_json::to_string(&json!([
            contexts,
            records.iter().map(|record| json!([
                record.attachment["type"],
                record.attachment.get("content").cloned().unwrap_or(json!("")),
                record.attachment.get("stderr").cloned().unwrap_or(json!("")),
            ])).collect::<Vec<_>>(),
        ]))
        .unwrap_or_default();
        if !contexts.is_empty() {
            records.push(HookAttachment {
                attachment: json!({
                    "type": "hook_additional_context",
                    "content": contexts,
                    "hookName": "PostModelSwitch",
                    "toolUseID": "PostModelSwitch",
                    "hookEvent": "PostModelSwitch",
                }),
                rendered: Some(format!("PostModelSwitch hook additional context: {}", contexts.join("\n"))),
            });
        }
        let mut post = POST.lock();
        if !records.is_empty() {
            post.pending.push(Landing { session_id, to_model: to, records, key });
        }
        post.in_flight -= 1;
        drop(post);
        LANDED.notify_waiters();
    });
}

fn session_of(rt: &Runtime) -> String {
    crate::notify::session_fields(rt).get("session_id").and_then(Value::as_str).unwrap_or_default().to_string()
}

pub(crate) async fn take_landed(rt: &Runtime) -> Vec<HookAttachment> {
    let session_id = session_of(rt);
    let session_id = session_id.as_str();
    let ours = |post: &Post| post.landed_on.as_ref().is_some_and(|(session, _)| session == session_id);
    let deadline = tokio::time::sleep(LANDING_WAIT);
    tokio::pin!(deadline);
    loop {
        let landed = LANDED.notified();
        {
            let post = POST.lock();
            if post.in_flight == 0 || !ours(&post) {
                break;
            }
        }
        tokio::select! {
            _ = landed => {}
            _ = &mut deadline => break,
        }
    }
    let mut post = POST.lock();
    let landed_to = post.landed_on.as_ref().filter(|(session, _)| session == session_id).map(|(_, to)| to.clone());
    let pending = std::mem::take(&mut post.pending);
    drop(post);
    let mut seen = std::collections::HashSet::new();
    pending
        .into_iter()
        .filter(|landing| landing.session_id == session_id && Some(&landing.to_model) == landed_to.as_ref())
        .filter(|landing| seen.insert(landing.key.clone()))
        .flat_map(|landing| landing.records)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gateway_resume_keeps_the_requested_route_not_the_upstream_deployment() {
        let mut row = json!({"type":"assistant","requestedModel":"team-production","message":{"model":"claude-opus-5-5"}});
        assert_eq!(reply_model(&row, true), Some("team-production"));
        assert_eq!(reply_model(&row, false), Some("claude-opus-5-5"));
        row["requestedModel"] = Value::Null;
        assert_eq!(reply_model(&row, true), None);
    }

    #[test]
    fn hook_text_is_one_safe_line() {
        assert_eq!(hook_text("a\tb\nc\r\n  "), "a b\u{fffd}c");
        assert_eq!(hook_text("x\u{200b}y z\u{fe0f}"), "x\u{fffd}y z");
        assert_eq!(hook_text("\u{1b}[31mred"), "\u{fffd}[31mred");
        let long = "a".repeat(2001);
        assert_eq!(hook_text(&long), format!("{}\u{2026}", "a".repeat(2000)));
    }

    fn pricing(source: Value) -> OrgPricing {
        OrgPricing::compile(&source, Map::new()).expect("managed pricing compiles")
    }

    #[test]
    fn legacy_cache_write_fills_the_unset_lengths() {
        let org = pricing(json!({"overrides": {
            "legacy": {"input": 1, "output": 2, "cacheRead": 0.1, "cacheWrite": 3},
            "split": {"input": 1, "output": 2, "cacheRead": 0.1, "cacheWrite5m": 4, "cacheWrite1h": 8},
            "half": {"input": 1, "output": 2, "cacheRead": 0.1, "cacheWrite1h": 9, "cacheWrite": 5},
            "neither": {"input": 1, "output": 2, "cacheRead": 0.1, "cacheWrite5m": 4},
        }}));
        let writes = |model: &str| org.row(model).map(|row| (row.tier(0).write_5m, row.tier(0).write_1h));
        assert_eq!(writes("legacy"), Some((3.0, 3.0)));
        assert_eq!(writes("split"), Some((4.0, 8.0)));
        assert_eq!(writes("half"), Some((5.0, 9.0)));
        assert_eq!(writes("neither"), None);
        assert_eq!(write_cost_with(Some(&org), "split", 2_000_000, "1h"), (16.0, "configured"));
        assert_eq!(write_cost_with(Some(&org), "split", 2_000_000, "5m"), (8.0, "configured"));
    }

    #[test]
    fn long_prompt_tier_prices_the_whole_request_above_its_threshold() {
        let org = pricing(json!({"multiplier": 2, "overrides": {"gw-model[1m]": {
            "input": 1, "output": 2, "cacheRead": 0.1, "cacheWrite5m": 1.25, "cacheWrite1h": 2,
            "longPrompt": {"input": 2, "output": 4, "cacheRead": 0.2, "abovePromptTokens": 200000, "cacheWrite5m": 2.5, "cacheWrite1h": 4},
        }}}));
        let row = org.row("GW-Model").expect("the window marker and case do not matter");
        assert_eq!(row.tier(200_000).input, 1.0);
        assert_eq!(row.tier(200_001).input, 2.0);
        assert_eq!(write_cost_with(Some(&org), "gw-model", 100_000, "1h"), (0.4, "configured"));
        assert_eq!(write_cost_with(Some(&org), "gw-model", 1_000_000, "1h"), (8.0, "configured"));
    }

    #[test]
    fn a_multiplier_alone_still_prices_and_nothing_at_all_does_not() {
        assert!(OrgPricing::compile(&json!({"overrides": {}}), Map::new()).is_none());
        let org = pricing(json!({"multiplier": 1.5}));
        assert!(org.row("claude-opus-4-8").is_none());
        assert_eq!(write_cost_with(Some(&org), "unknown-model", 1_000_000, "5m"), (6.25 * 1.5, "default"));
    }
}
