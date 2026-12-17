use std::borrow::Cow;
use std::sync::{Mutex, MutexGuard};

use serde_json::{json, Value};

use super::{ContentBlock, MessagesRequest};

pub(super) const CONTEXT_MANAGEMENT: &str = "context-management-2025-06-27";
pub(super) const DISPLAY_UPDATES: &str = "thinking-display-updates-2026-08-18";
pub(super) const THINKING_TOKEN_COUNT: &str = "thinking-token-count-2026-05-13";
pub(super) const PER_TURN_CONTROL: &str = "per-turn-control-2026-07-01";
pub(super) const TOOL_CHANGES: &str = "mid-conversation-tool-changes-2026-07-01";
pub(super) const TOOL_SEARCH: &str = "advanced-tool-use-2025-11-20";
pub(super) const TOOL_PROVENANCE: &str = "tool-provenance-2026-10-26";

const NAMED_REFUSALS: [(&str, fn(&str) -> bool); 4] = [
    (CONTEXT_MANAGEMENT, context_management_refused),
    (DISPLAY_UPDATES, display_input_refused),
    (THINKING_TOKEN_COUNT, never),
    (TOOL_PROVENANCE, provenance_refused),
];

fn context_management_refused(message: &str) -> bool {
    message.contains("context_management: Extra inputs are not permitted")
}

fn provenance_refused(message: &str) -> bool {
    static PATTERN: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"(?:^(?:\d{3} )?|"message":\s*")(?:(?:body\.)?(?:tools\.\d+\.(?:custom\.)?|messages\.\d+\.(?:\w+\.)*tool\.definition\.)ownership_metadata(?:\.\w+)?: |(?:Value error, )?on the (?:ccr_)?tool[_ ]provenance path, )"#).unwrap()
    });
    let end = message.to_ascii_lowercase().find("schema").unwrap_or(message.len());
    PATTERN.is_match(&message[..end])
}

fn never(_: &str) -> bool {
    false
}

const FLOOR_OUTPUT_TOKENS: u64 = 3000;

struct Latches {
    refused_betas: Vec<(String, String)>,
    effort_unsupported: Vec<String>,
    thinking_types: Vec<(String, &'static str)>,
    tool_search_refused: bool,
    disabled_thinking_refused: Vec<String>,
    temperature_refused: Vec<String>,
    structured_outputs_unsupported: Vec<String>,
    eager_input_streaming_refused: Vec<String>,
    learned_max_tokens: Vec<(String, u32)>,
}

static LATCHES: Mutex<Latches> = Mutex::new(Latches {
    refused_betas: Vec::new(),
    effort_unsupported: Vec::new(),
    thinking_types: Vec::new(),
    tool_search_refused: false,
    disabled_thinking_refused: Vec::new(),
    temperature_refused: Vec::new(),
    structured_outputs_unsupported: Vec::new(),
    eager_input_streaming_refused: Vec::new(),
    learned_max_tokens: Vec::new(),
});

fn latches() -> MutexGuard<'static, Latches> {
    LATCHES.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn latch_key(model: &str) -> &str {
    model.trim_end_matches("[1m]")
}

fn mark(list: &mut Vec<String>, model: &str) {
    let model = latch_key(model);
    if !list.iter().any(|m| m == model) {
        list.push(model.to_string());
    }
}

pub(crate) fn disabled_thinking_refused(model: &str) -> bool {
    latches().disabled_thinking_refused.iter().any(|m| m == latch_key(model))
}

pub(crate) fn temperature_refused(model: &str) -> bool {
    latches().temperature_refused.iter().any(|m| m == latch_key(model))
}

pub(super) fn structured_outputs_unsupported(model: &str) -> bool {
    latches().structured_outputs_unsupported.iter().any(|m| m == latch_key(model))
}

/// `eagerInputStreamingRefusedModels`: a model whose Bedrock endpoint refused
/// `tools[].eager_input_streaming` goes without it until Claude Code
/// restarts. A reset such as /clear keeps it.
pub(super) fn eager_input_streaming_refused(model: &str) -> bool {
    latches().eager_input_streaming_refused.iter().any(|m| m == latch_key(model))
}

pub(super) fn select_provider(provider: &str) {
    if provider != "bedrock" {
        #[cfg(test)]
        let _gate = FIELD_LATCH_GATE.read().unwrap_or_else(|error| error.into_inner());
        latches().eager_input_streaming_refused.clear();
    }
}

fn carries_eager_input_streaming(body: &Value) -> bool {
    body.get("tools")
        .and_then(Value::as_array)
        .is_some_and(|tools| tools.iter().any(|tool| tool.get("eager_input_streaming").is_some()))
}

fn strip_eager_input_streaming(body: &mut Value) {
    for tool in body.get_mut("tools").and_then(Value::as_array_mut).into_iter().flatten() {
        if let Some(fields) = tool.as_object_mut() {
            fields.shift_remove("eager_input_streaming");
        }
    }
}

// CLAUDE_CODE_EXTRA_BODY can replace tools after the model defaults were applied.
pub(super) fn apply_eager_input_streaming_latch(body: &mut Value, model: &str) {
    if eager_input_streaming_refused(model) {
        strip_eager_input_streaming(body);
    }
}

/// Why a Bedrock 400 counts as a refusal of `tools[].eager_input_streaming`
/// sent on its body, worded for the `[tool-streaming]` line.
fn eager_input_streaming_refusal(status: u16, message: &str, body: &Value, provider: &str) -> Option<&'static str> {
    static REFUSED: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"tools\.[0-9]+\.(?:custom\.)?eager_input_streaming: Extra inputs are not permitted|extraneous key \[eager_input_streaming\]").unwrap()
    });
    // A JavaScript `.` stops at every line terminator.
    static COUNTED: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"Malformed input request[^\n\r\x{2028}\x{2029}]*schema violations? found").unwrap()
    });
    if status != 400 || provider != "bedrock" || !carries_eager_input_streaming(body) {
        return None;
    }
    if REFUSED.is_match(message) {
        Some("refused tools[].eager_input_streaming")
    } else if COUNTED.is_match(message) {
        Some("counted schema violations while tools carried eager_input_streaming, which is taken as a refusal of that field,")
    } else {
        None
    }
}

/// `retry:eager-input-streaming-refused`: latches the model and says so;
/// true when the request goes again without the field.
pub(super) fn refuse_eager_input_streaming(status: u16, message: &str, body: &Value, model: &str) -> bool {
    let Some(reason) = eager_input_streaming_refusal(status, message, body, crate::tips::provider()) else {
        return false;
    };
    mark(&mut latches().eager_input_streaming_refused, model);
    crate::skills::debug_log_at("WARN", &format!("[tool-streaming] The Bedrock endpoint {reason} (HTTP 400). Sending the request again without it, and leaving it off for this model until Claude Code restarts or the provider changes. Tool input will arrive whole, not streamed."));
    true
}

pub(super) fn clear_thinking_off_field_refusals() {
    #[cfg(test)]
    let _gate = FIELD_LATCH_GATE.read().unwrap_or_else(|error| error.into_inner());
    clear_field_latches();
}

fn clear_field_latches() {
    let mut latches = latches();
    latches.disabled_thinking_refused.clear();
    latches.temperature_refused.clear();
    latches.learned_max_tokens.clear();
}

#[cfg(test)]
static FIELD_LATCH_GATE: std::sync::RwLock<()> = std::sync::RwLock::new(());

pub(super) fn learned_max_tokens(model: &str) -> Option<u32> {
    latches().learned_max_tokens.iter().find(|(m, _)| m == latch_key(model)).map(|(_, limit)| *limit)
}

fn refused_max_tokens_limit(message: &str) -> Option<u64> {
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    let (asked, rest) = message.strip_prefix("max_tokens: ")?.split_once(" > ")?;
    let (limit, model) = rest.split_once(", which is the maximum allowed number of output tokens for ")?;
    // `.+$`: at least one character, none a line terminator.
    let one_line = !model.is_empty() && !model.contains(['\n', '\r', '\u{2028}', '\u{2029}']);
    (digits(asked) && digits(limit) && one_line).then(|| limit.parse().ok()).flatten()
}

const MIN_REFUSED_LIMIT: u64 = 4096;
const ASSUMED_OUTPUT_TOKENS: u64 = 32_000;

fn assumed_output_allowance(model: &str) -> bool {
    crate::model::info(model).is_none()
        && crate::env_registry::env_int("CLAUDE_CODE_MAX_OUTPUT_TOKENS").is_none_or(|value| value <= 0)
}

pub(super) fn beta_refused(model: &str, beta: &str) -> bool {
    latches().refused_betas.iter().any(|(m, b)| m == model && b == beta)
}

fn refuse_beta(model: &str, beta: &str) {
    let mut latches = latches();
    if !latches.refused_betas.iter().any(|(m, b)| m == model && b == beta) {
        latches.refused_betas.push((model.to_string(), beta.to_string()));
    }
}

pub(super) fn tool_search_refused() -> bool {
    latches().tool_search_refused
}

pub(super) fn apply_latches(request: &mut Cow<'_, MessagesRequest>, fresh: bool, dropped: &[&'static str]) {
    let refused = |model: &str, beta: &'static str| dropped.contains(&beta) || beta_refused(model, beta);
    let model = request.model.clone();
    let (effort_unsupported, thinking_type) = {
        let latches = latches();
        (
            latches.effort_unsupported.contains(&model),
            latches.thinking_types.iter().find(|(m, _)| *m == model).map(|(_, kind)| *kind),
        )
    };
    if request.context_management.is_some() && refused(&model, CONTEXT_MANAGEMENT) {
        request.to_mut().context_management = None;
    }
    if display(request) == Some("updates") && refused(&model, DISPLAY_UPDATES) {
        strip_display(request.to_mut());
    }
    let per_message_effort_refused = refused(&model, PER_TURN_CONTROL) || (fresh && effort_unsupported);
    if per_message_effort_refused && request.messages.iter().any(|m| m.output_config.is_some()) {
        let messages = &mut request.to_mut().messages;
        for message in messages.iter_mut() {
            message.output_config = None;
        }
        messages.retain(|message| message.role != "system" || !message.content.is_empty());
    }
    if effort_unsupported && request.output_config.is_some() {
        request.to_mut().output_config = None;
    }
    if let Some(kind) = thinking_type {
        let current = request.thinking.as_ref().and_then(|t| t.get("type")).and_then(Value::as_str);
        if current.is_some_and(|current| current != kind && current != "disabled") {
            let display = request.thinking.as_ref().and_then(|t| t.get("display")).cloned();
            let max_tokens = request.max_tokens;
            let mut thinking = if kind == "enabled" {
                json!({"budget_tokens": max_tokens.saturating_sub(1), "type": "enabled"})
            } else {
                json!({"type": "adaptive"})
            };
            if let Some(display) = display {
                thinking["display"] = display;
            }
            request.to_mut().thinking = Some(thinking);
        }
    }
    let thinking_off = request.thinking.as_ref().and_then(|t| t.get("type")).and_then(Value::as_str) == Some("disabled");
    if thinking_off && disabled_thinking_refused(&model) {
        request.to_mut().thinking = None;
    }
    if request.temperature.is_some() && temperature_refused(&model) {
        request.to_mut().temperature = None;
    }
}

const STRUCTURED_OUTPUTS: &str = "structured-outputs-2025-12-15";

const THINKING_OFF_HEADROOM: u64 = 2048;

const THINKING_OFF_CEILING: u64 = 64_000;

fn body_thinking_off(body: &Value) -> bool {
    body.pointer("/thinking/type").and_then(Value::as_str) == Some("disabled")
}

fn body_has_format(body: &Value) -> bool {
    body.pointer("/output_config/format").is_some()
}

fn drop_thinking_off(body: &mut Value) {
    let Some(fields) = body.as_object_mut() else { return };
    fields.remove("thinking");
    let model = fields.get("model").and_then(Value::as_str).unwrap_or_default();
    let upper = u64::from(crate::config::max_output_tokens(model));
    if let Some(max) = fields.get("max_tokens").and_then(Value::as_u64) {
        fields.insert("max_tokens".into(), json!(max.max((max + THINKING_OFF_HEADROOM).min(upper).min(THINKING_OFF_CEILING))));
    }
}

fn drop_format(body: &mut Value, betas: &mut Vec<String>) {
    if let Some(fields) = body.as_object_mut() {
        if let Some(config) = fields.get_mut("output_config").and_then(Value::as_object_mut) {
            config.remove("format");
            if config.is_empty() {
                fields.remove("output_config");
            }
        }
    }
    betas.retain(|beta| beta != STRUCTURED_OUTPUTS);
}

pub(super) fn apply_side_latches(body: &mut Cow<'_, Value>, betas: &mut Vec<String>) {
    let model = body.get("model").and_then(Value::as_str).unwrap_or_default().to_string();
    if body_thinking_off(body) && disabled_thinking_refused(&model) {
        drop_thinking_off(body.to_mut());
    }
    if body.get("temperature").is_some() && temperature_refused(&model) {
        if let Some(fields) = body.to_mut().as_object_mut() {
            fields.remove("temperature");
        }
    }
    if body_has_format(body) && (structured_outputs_unsupported(&model) || !structured_outputs_allowed(&model)) {
        drop_format(body.to_mut(), betas);
    }
    if carries_eager_input_streaming(body) && eager_input_streaming_refused(&model) {
        strip_eager_input_streaming(body.to_mut());
    }
}

pub(super) fn structured_outputs_allowed(model: &str) -> bool {
    let disabled = crate::runtime_env::var_os("CLAUDE_CODE_DISABLE_STRUCTURED_OUTPUTS").is_some_and(|value| !value.is_empty());
    structured_outputs_allowed_by(crate::tips::provider(), super::experimental_betas_off(), disabled, model)
}

fn structured_outputs_allowed_by(provider: &str, betas_off: bool, disabled: bool, model: &str) -> bool {
    let canonical = crate::model::canonical(model);
    let older = canonical.contains("claude-3-") || matches!(canonical.as_str(), "claude-opus-4-0" | "claude-sonnet-4-0");
    matches!(provider, "firstParty" | "anthropicAws" | "anthropicGoogleCloud" | "foundry" | "mantle")
        && !betas_off
        && !disabled
        && !older
        && crate::model::served::capability(model, "structured_outputs") != Some(false)
}

pub(super) fn repair_side_body(status: u16, message: &str, body: &mut Cow<'_, Value>, betas: &mut Vec<String>) -> bool {
    if status != 400 {
        return false;
    }
    let model = body.get("model").and_then(Value::as_str).unwrap_or_default().to_string();
    if body_thinking_off(body) && thinking_off_refused(message) {
        mark(&mut latches().disabled_thinking_refused, &model);
        crate::skills::debug_log_at("WARN", &format!("[thinking] side query: the API refused thinking:{{type:'disabled'}} for model {model}. Sending the request again without the thinking field, so the model may think; Claude Code will not send 'disabled' to this model again until a provider or route switch or a reset such as /clear, /compact, /cd, a worktree switch or resume."));
        drop_thinking_off(body.to_mut());
        return true;
    }
    if body.get("temperature").is_some() && temperature_deprecated(message) {
        mark(&mut latches().temperature_refused, &model);
        crate::skills::debug_log_at("WARN", &format!("[temperature] side query: the API refused temperature for model {model} as deprecated. Sending the request again without it; Claude Code will not send temperature to this model again until a provider or route switch or a reset such as /clear, /compact, /cd, a worktree switch or resume."));
        if let Some(fields) = body.to_mut().as_object_mut() {
            fields.remove("temperature");
        }
        return true;
    }
    if body_has_format(body) && structured_outputs_refused(message) {
        mark(&mut latches().structured_outputs_unsupported, &model);
        crate::skills::debug_log_at("WARN", &format!("[structured-outputs] model {model} rejected output_config.format (side query); latching unsupported and retrying without it."));
        drop_format(body.to_mut(), betas);
        return true;
    }
    if refuse_eager_input_streaming(status, message, body, &model) {
        strip_eager_input_streaming(body.to_mut());
        return true;
    }
    false
}

pub(super) fn capability_rejected(message: &str, key: &str) -> bool {
    let token = format!("capability_rejected: {key}");
    message.match_indices(&token).any(|(at, _)| {
        message[at + token.len()..]
            .chars()
            .next()
            .is_none_or(|next| !(next.is_ascii_alphanumeric() || matches!(next, '_' | ':' | '.' | '-')))
    })
}

fn thinking_off_refused(message: &str) -> bool {
    static PATTERNS: std::sync::LazyLock<[regex::Regex; 2]> = std::sync::LazyLock::new(|| {
        [
            regex::Regex::new(r"(?i)thinking\.type\.disabled[^a-z]{0,4}is not supported for this model").unwrap(),
            regex::Regex::new(r"(?is)turn thinking off on this model, send.{0,80}between_tools.{0,80}disabled").unwrap(),
        ]
    });
    PATTERNS.iter().any(|pattern| pattern.is_match(message)) || capability_rejected(message, "thinking_disabled_unsupported")
}

fn temperature_deprecated(message: &str) -> bool {
    static PATTERN: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)temperature[^a-z]{0,4}is deprecated for this model").unwrap());
    PATTERN.is_match(message) || capability_rejected(message, "temperature_unsupported")
}

fn structured_outputs_refused(message: &str) -> bool {
    static UNEXPECTED: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"Unexpected value\(s\) ((?:`[^`]+`(?:, )?)+) for the `anthropic[-_]beta`").unwrap()
    });
    message.to_lowercase().contains("output_config.format: extra inputs are not permitted")
        || capability_rejected(message, "structured_outputs_unsupported")
        || capability_rejected(message, &format!("beta_header:{STRUCTURED_OUTPUTS}"))
        || UNEXPECTED
            .captures(message)
            .and_then(|captures| captures.get(1))
            .is_some_and(|named| named.as_str().contains(&format!("`{STRUCTURED_OUTPUTS}`")))
}

pub(super) fn display(request: &MessagesRequest) -> Option<&str> {
    request.thinking.as_ref().and_then(|t| t.get("display")).and_then(Value::as_str)
}

pub(super) fn strip_display(request: &mut MessagesRequest) {
    if let Some(thinking) = request.thinking.as_mut().and_then(Value::as_object_mut) {
        thinking.remove("display");
    }
}

pub(super) enum Repair {
    Resend,
    ToolSearch,
    Thinking,
    SystemTurns,
}

#[derive(Default)]
pub(super) struct QueryRepairs {
    used: Vec<&'static str>,
    pub drop_thinking_token_count: bool,
    dropped: Vec<&'static str>,
    pub tool_search_named: bool,
    pub max_tokens: Option<u32>,
    lowered_output: Option<u32>,
}

impl QueryRepairs {
    fn take(&mut self, key: &'static str) -> bool {
        if self.used.contains(&key) {
            return false;
        }
        self.used.push(key);
        true
    }

    pub(super) fn repair(&mut self, status: u16, message: &str, request: &MessagesRequest, betas: &[String]) -> Option<Repair> {
        if status != 400 {
            return None;
        }
        let model = request.model.as_str();
        let carries = |beta: &str| betas.iter().any(|b| b == beta);
        if !request.fold_system
            && system_role_refused(message)
            && request.messages.iter().any(|m| m.role == "system" && !m.content.is_empty())
            && self.take("mid-conv-system")
        {
            return Some(Repair::SystemTurns);
        }
        if let Some(refused) = thinking_type_refused(message) {
            if self.take("thinking-type") {
                let other = if refused == "enabled" { "adaptive" } else { "enabled" };
                let mut latches = latches();
                latches.thinking_types.retain(|(m, _)| m != model);
                latches.thinking_types.push((model.to_string(), other));
                return Some(Repair::Resend);
            }
        }
        if effort_refused(message) && self.take("effort-unsupported") {
            let mut latches = latches();
            if !latches.effort_unsupported.iter().any(|m| m == model) {
                latches.effort_unsupported.push(model.to_string());
            }
            return Some(Repair::Resend);
        }
        let thinking_off = request.thinking.as_ref().and_then(|t| t.get("type")).and_then(Value::as_str) == Some("disabled");
        let credit_retry = request.refusal_fallback.as_ref().is_some_and(|stamp| stamp.credit_token.is_some());
        if thinking_off && !credit_retry && thinking_off_refused(message) && self.take("thinking-disabled-refused") {
            mark(&mut latches().disabled_thinking_refused, model);
            crate::skills::debug_log_at("WARN", &format!("[thinking] the API refused thinking:{{type:'disabled'}} for model {model}. Sending the request again without the thinking field, so the model may think; Claude Code will not send 'disabled' to this model again until a provider or route switch or a reset such as /clear, /compact, /cd, a worktree switch or resume."));
            return Some(Repair::Resend);
        }
        if message.to_lowercase().contains("invalid beta flag") && carries(THINKING_TOKEN_COUNT) && self.take("thinking-token-count-beta") {
            self.drop_thinking_token_count = true;
            return Some(Repair::Resend);
        }
        if !binding_refused(message) && !signature_refused(message) {
            let named: Vec<&str> = NAMED_REFUSALS
                .iter()
                .filter(|(beta, refused)| carries(beta) && (names_beta(message, beta) || refused(message)))
                .map(|(beta, _)| *beta)
                .collect();
            if !named.is_empty() && self.take("beta-rejected") {
                self.dropped.extend(named);
                return Some(Repair::Resend);
            }
            if carries(TOOL_SEARCH) && names_beta(message, TOOL_SEARCH) {
                self.tool_search_named = true;
                return Some(Repair::ToolSearch);
            }
        }
        if signature_refused(message) && has_thinking(request) && self.take("thinking-signature-strip") {
            return Some(Repair::Thinking);
        }
        if carries(TOOL_CHANGES) && names_beta(message, TOOL_CHANGES) && self.take("tool-change-strip") {
            refuse_beta(model, TOOL_CHANGES);
            return Some(Repair::Resend);
        }
        if carries(PER_TURN_CONTROL) && names_beta(message, PER_TURN_CONTROL) && self.take("per-turn-strip") {
            self.dropped.push(PER_TURN_CONTROL);
            return Some(Repair::Resend);
        }
        None
    }

    pub(super) fn shrink_max_tokens(&mut self, status: u16, message: &str) -> Option<u32> {
        let (input, _, limit) = context_overflow(status, message)?;
        let available = limit.saturating_sub(input).saturating_sub(1000);
        if available < FLOOR_OUTPUT_TOKENS {
            return None;
        }
        let available = u32::try_from(available).ok()?;
        if self.max_tokens.is_some_and(|current| available >= current) {
            return None;
        }
        self.max_tokens = Some(available);
        Some(available)
    }

    pub(super) fn lower_output_limit(&mut self, message: &str, model: &str, current: u32) -> Option<u32> {
        if self.lowered_output.is_some() {
            return None;
        }
        let ceiling = match refused_max_tokens_limit(message) {
            Some(limit) if limit >= MIN_REFUSED_LIMIT => limit,
            _ if assumed_output_allowance(model) => ASSUMED_OUTPUT_TOKENS,
            _ => return None,
        };
        if ceiling >= u64::from(current) {
            return None;
        }
        let ceiling = u32::try_from(ceiling).ok()?;
        let lowered = learned_max_tokens(model).map_or(ceiling, |learned| learned.min(ceiling));
        self.lowered_output = Some(lowered);
        self.max_tokens = Some(self.max_tokens.map_or(lowered, |max| max.min(lowered)));
        Some(lowered)
    }

    pub(super) fn dropped(&self) -> &[&'static str] {
        &self.dropped
    }

    pub(super) fn commit(&self, model: &str) {
        for beta in &self.dropped {
            refuse_beta(model, beta);
        }
        let Some(limit) = self.lowered_output else { return };
        let mut latches = latches();
        let key = latch_key(model);
        if latches.learned_max_tokens.iter().any(|(m, learned)| m == key && *learned == limit) {
            return;
        }
        latches.learned_max_tokens.retain(|(m, _)| m != key);
        latches.learned_max_tokens.push((key.to_string(), limit));
        drop(latches);
        crate::skills::debug_log_at("WARN", &format!("[max_tokens] A request for {model} failed, and a reply began when it was sent again with max_tokens set to {limit}. Until the next /clear, compaction, resume or provider change, max_tokens for this model is capped at {limit}. Set CLAUDE_CODE_MAX_OUTPUT_TOKENS to pick a different limit."));
    }
}

pub(super) fn refuse_tool_search() {
    latches().tool_search_refused = true;
}

pub(super) fn keep_beta(model: &str, beta: &str, repairs: &QueryRepairs, drop_thinking_token_count: bool) -> bool {
    let drop_count = drop_thinking_token_count || repairs.drop_thinking_token_count;
    !(drop_count && beta == THINKING_TOKEN_COUNT) && !repairs.dropped.contains(&beta) && !beta_refused(model, beta)
}

fn has_thinking(request: &MessagesRequest) -> bool {
    request.messages.iter().any(|message| {
        message.role == "assistant"
            && message.content.iter().any(|block| matches!(block, ContentBlock::Thinking { .. }))
    })
}

pub fn strip_thinking(messages: &mut [super::Message]) {
    for message in messages.iter_mut().filter(|message| message.role == "assistant") {
        message.content.retain(|block| !matches!(block, ContentBlock::Thinking { .. }));
    }
}

fn names_beta(message: &str, beta: &str) -> bool {
    message.contains(beta) && (message.contains("anthropic-beta") || message.contains("anthropic_beta"))
}

fn display_input_refused(message: &str) -> bool {
    ["thinking.adaptive.display: Input should be ", "thinking.enabled.display: Input should be "]
        .iter()
        .any(|shape| message.contains(shape))
}

#[derive(Debug, Default)]
pub(super) struct ShortSchemas {
    session: Option<std::sync::Arc<str>>,
    names: std::collections::HashSet<String>,
}

fn definitions(body: &mut Value) -> impl Iterator<Item = &mut Value> {
    let (tools, messages) = match body.as_object_mut() {
        Some(map) => {
            let mut tools = None;
            let mut messages = None;
            for (key, value) in map {
                match key.as_str() {
                    "tools" => tools = value.as_array_mut(),
                    "messages" => messages = value.as_array_mut(),
                    _ => {}
                }
            }
            (tools, messages)
        }
        None => (None, None),
    };
    tools.into_iter().flatten().chain(messages.into_iter().flatten()
        .flat_map(|message| message.get_mut("content").and_then(Value::as_array_mut).into_iter().flatten())
        .filter(|block| block["type"] == "tool_addition" && block["tool"]["type"] == "tool_definition")
        .filter_map(|block| block.pointer_mut("/tool/definition")))
}

fn shorten_schema(tool: &mut Value) {
    let schema = &mut tool["input_schema"];
    let prefix: String = schema.to_string().chars().take(1024).collect();
    let mut properties = serde_json::Map::new();
    for (key, field) in schema.get("properties").and_then(Value::as_object).into_iter().flatten() {
        let summary = match field.get("type").and_then(Value::as_str) {
            Some(kind @ ("object" | "array" | "string" | "number" | "integer" | "boolean" | "null")) => json!({"type":kind}),
            _ => json!({}),
        };
        properties.insert(key.clone(), summary);
    }
    *schema = json!({"type":"object", "properties":properties});
    let description = tool["description"].as_str().unwrap_or("");
    tool["description"] = json!(format!("{description}\n\nParameters of this tool, as a JSON schema (the API does not check calls against it):\n{prefix}…"));
}

impl ShortSchemas {
    pub(super) fn apply(&self, session: Option<&str>, body: &mut Value) {
        if !self.names.is_empty() && self.session.as_deref() == session {
            for tool in definitions(body) {
                if tool["name"].as_str().is_some_and(|name| self.names.contains(name)) {
                    shorten_schema(tool);
                }
            }
        }
    }

    pub(super) fn recover(&mut self, session: Option<&str>, body: &mut Value, limit: u64) -> bool {
        if self.session.as_deref() != session {
            self.session = session.map(Into::into);
            self.names.clear();
        }
        let mut largest = None;
        let mut total = 0;
        for tool in definitions(body) {
            let Some(name) = tool["name"].as_str().filter(|name| name.starts_with("mcp__")) else { continue };
            if self.names.contains(name) { continue; }
            let size = tool["input_schema"].to_string().len();
            total += size;
            if size > 1024 && largest.is_none_or(|(previous, _)| size > previous) {
                largest = Some((size, name));
            }
        }
        let Some((_, name)) = largest else { return false };
        if total as u64 <= limit.saturating_mul(4) { return false; }
        self.names.insert(name.to_string())
    }
}

fn binding_refused(message: &str) -> bool {
    let lower = message.to_lowercase();
    lower.contains("not created in this conversation") || lower.contains("bound to a different conversation")
}

pub(super) fn thinking_type_refused(message: &str) -> Option<&'static str> {
    let lower = message.to_lowercase();
    if let Some(at) = lower.find("thinking.type") {
        let rest = &lower[at + "thinking.type".len()..];
        let gap = rest.chars().take_while(|c| !c.is_ascii_lowercase()).count();
        if (1..=8).contains(&gap) {
            let after = &rest[gap..];
            for kind in ["enabled", "adaptive"] {
                if after.starts_with(kind) && after[kind.len()..].contains("not supported") {
                    return Some(kind);
                }
            }
        }
    }
    let word_before = |at: usize| lower[..at].chars().next_back().is_some_and(|c| c.is_alphanumeric() || c == '_');
    lower
        .match_indices("adaptive thinking is not supported")
        .any(|(at, _)| !word_before(at))
        .then_some("adaptive")
}

pub(super) fn effort_refused(message: &str) -> bool {
    if thinking_type_refused(message).is_some() {
        return false;
    }
    let lower = message.to_lowercase();
    (lower.contains("effort parameter") && lower.contains("not support"))
        || (lower.contains("output_config") && lower.contains("effort") && lower.contains("extra inputs are not permitted"))
}

pub(super) fn signature_refused(message: &str) -> bool {
    let lower = message.to_lowercase().replace('`', "");
    lower.contains("signature in thinking block")
        || lower.contains("invalid data in redacted_thinking block")
        || (lower.contains("thinking.signature") && lower.contains("field required"))
        || ((lower.contains("thinking block") || lower.contains("redacted_thinking"))
            && (lower.contains("cannot be modified") || lower.contains("invalid signature")))
}

pub(super) fn context_overflow(status: u16, message: &str) -> Option<(u64, u64, u64)> {
    if status != 400 || !message.to_lowercase().contains("input length and `max_tokens` exceed context limit") {
        return None;
    }
    let pattern = regex::Regex::new(r"input length and `max_tokens` exceed context limit: (\d+) \+ (\d+) > (\d+)").ok()?;
    let captures = pattern.captures(message)?;
    let number = |index: usize| captures.get(index)?.as_str().parse::<u64>().ok();
    Some((number(1)?, number(2)?, number(3)?))
}

const IMAGE_ERRORS: [&str; 10] = [
    "could not process image",
    "image exceeds",
    "image dimensions exceed",
    "image does not match the provided media type",
    "image cannot be empty",
    "exceeds api limit",
    "images exceed the api limit",
    "unable to resize image",
    "unable to compress image",
    "image file is empty",
];

pub(super) fn recognised(message: &str, error_type: Option<&str>) -> bool {
    let lower = message.to_lowercase();
    let named_beta = NAMED_REFUSALS
        .iter()
        .any(|(beta, refused)| names_beta(message, beta) || refused(message));
    named_beta
        || thinking_type_refused(message).is_some()
        || effort_refused(message)
        || thinking_off_refused(message)
        || temperature_deprecated(message)
        || structured_outputs_refused(message)
        || signature_refused(message)
        || binding_refused(message)
        || context_overflow(400, message).is_some()
        || names_beta(message, TOOL_CHANGES)
        || names_beta(message, PER_TURN_CONTROL)
        || (lower.contains("output_config") && !lower.contains("output_config.timing"))
        || lower.contains("output_config.timing")
        || lower.contains("prompt is too long")
        || lower.contains("input is too long for requested model")
        || super::failures::provider_context_overflow(&lower, error_type)
        || lower.contains("credit balance is too low")
        || lower.contains("organization has been disabled")
        || message.contains("Fast mode is not enabled")
        || message.contains("Output blocked by content filtering policy")
        || message.contains("the advisor tool is not available")
        || message.contains("cannot be used as an advisor")
        || IMAGE_ERRORS.iter().any(|shape| lower.contains(shape))
        || lower.contains("does not support pdf")
        || lower.contains("could not process pdf")
        || lower.contains("pdf pages")
        || lower.contains("the pdf specified")
        || lower.contains("too much media")
        || lower.contains("image_block")
        || lower.contains("document_block")
        || lower.contains("media_budget")
        || error_type == Some("policy_blocked")
        || system_role_refused(message)
}

fn system_role_refused(message: &str) -> bool {
    let role_system = regex::Regex::new(r"(?i)role .{0,2}system").ok();
    let names_role = |text: &str| role_system.as_ref().is_some_and(|pattern| pattern.is_match(text));
    let must = regex::Regex::new(r"role .{0,2}system.{0,2} must (?:precede an|follow a)|use the top-level .{0,2}system")
        .ok()
        .is_some_and(|pattern| pattern.is_match(message));
    must
        || names_beta(message, "mid-conversation-system-2026-04-07")
        || (message.contains("Unexpected role") && message.contains("input message role"))
        || (message.contains("not supported") && names_role(message))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_mcp_schemas_shrink_only_for_the_refused_conversation() {
        let big = json!({"type":"object","properties":{"path":{"type":"string","description":"x".repeat(6000)}}});
        let tool = json!({"name":"mcp__files__open","input_schema":big,"description":"Open a file"});
        let mut body = json!({
            "tools":[{"name":"Read","input_schema":big}],
            "messages":[{"content":[{"type":"tool_addition","tool":{"type":"tool_definition","definition":tool}}]}]
        });
        let mut shortened = ShortSchemas::default();
        assert!(!shortened.recover(Some("one"), &mut body, 2000));
        assert!(shortened.recover(Some("one"), &mut body, 1000));
        shortened.apply(Some("two"), &mut body);
        assert_eq!(body["messages"][0]["content"][0]["tool"]["definition"], tool);
        shortened.apply(Some("one"), &mut body);
        let sent = &body["messages"][0]["content"][0]["tool"]["definition"];
        assert_eq!(sent["input_schema"]["properties"]["path"], json!({"type":"string"}));
        assert!(sent.to_string().len() < 4000);
        assert_eq!(body["tools"][0]["input_schema"], big);
        assert!(!shortened.recover(Some("one"), &mut body, 1000));
    }

    #[test]
    fn reads_refused_thinking_types() {
        assert_eq!(thinking_type_refused("thinking.type: 'adaptive' is not supported for this model"), Some("adaptive"));
        assert_eq!(thinking_type_refused("adaptive thinking is not supported on this model"), Some("adaptive"));
        assert_eq!(thinking_type_refused("thinking.type: enabled is not supported"), Some("enabled"));
        assert_eq!(thinking_type_refused("probe bad request"), None);
        assert!(!effort_refused("thinking.type: 'adaptive' is not supported; effort parameter not supported"));
        assert!(effort_refused("This model does not support the effort parameter."));
        assert!(effort_refused("output_config.effort: Extra inputs are not permitted"));
    }

    #[test]
    fn overflow_shrinks_once_per_allowance() {
        let message = "input length and `max_tokens` exceed context limit: 190000 + 128000 > 200000, decrease input length or `max_tokens` and try again";
        let mut repairs = QueryRepairs::default();
        assert_eq!(repairs.shrink_max_tokens(400, message), Some(9000));
        assert_eq!(repairs.shrink_max_tokens(400, message), None);
        assert_eq!(QueryRepairs::default().shrink_max_tokens(400, "input length and `max_tokens` exceed context limit: 198000 + 128000 > 200000"), None);
    }

    #[test]
    fn signature_and_named_betas() {
        assert!(signature_refused("messages.1.content.0: Invalid `signature` in `thinking` block"));
        assert!(names_beta("Unexpected value(s) `context-management-2025-06-27` for the `anthropic-beta` header.", CONTEXT_MANAGEMENT));
        assert!(!names_beta("context-management-2025-06-27", CONTEXT_MANAGEMENT));
        assert!(provenance_refused("400 tools.0.ownership_metadata: Extra inputs are not permitted"));
        assert!(provenance_refused(r#"400 {"error":{"message":"on the tool_provenance path, invalid value"}}"#));
        assert!(!provenance_refused("schema: tools.0.ownership_metadata: invalid"));
        assert!(!provenance_refused("other tools.0.ownership_metadata: invalid"));
        assert!(recognised("prompt is too long: 250000 tokens > 200000 maximum", None));
        assert!(recognised("The maximum context length was exceeded", Some("invalid_request_error")));
        assert!(!recognised("String too long. Expected a string with maximum length. Field label: maximum context length", None));
        assert!(!recognised("probe bad request", None));
        assert!(!recognised("Request rejected as unprocessable by the model (too many or oversized images, or unsupported parameters)", None));
    }

    #[test]
    fn side_query_field_refusals_latch_the_model_until_a_reset() {
        let _gate = FIELD_LATCH_GATE.write().unwrap_or_else(|error| error.into_inner());
        let model = "claude-side-latch-probe";
        let mut betas = vec!["effort-2025-11-24".to_string(), STRUCTURED_OUTPUTS.to_string()];
        let sent = json!({"model": model, "max_tokens": 1000, "thinking": {"type": "disabled"}, "temperature": 1,
            "output_config": {"effort": "low", "format": {"type": "json_schema"}}});
        let mut body = Cow::Borrowed(&sent);
        assert!(!repair_side_body(400, "probe bad request", &mut body, &mut betas));
        assert!(repair_side_body(400, "thinking.type.disabled is not supported for this model", &mut body, &mut betas));
        assert!(body.get("thinking").is_none());
        assert_eq!(body["max_tokens"], 3048);
        assert!(repair_side_body(400, "temperature: is deprecated for this model", &mut body, &mut betas));
        assert!(body.get("temperature").is_none());
        assert!(repair_side_body(400, "output_config.format: Extra inputs are not permitted", &mut body, &mut betas));
        assert_eq!(body["output_config"], json!({"effort": "low"}));
        assert_eq!(betas, ["effort-2025-11-24"]);
        assert!(disabled_thinking_refused(model) && temperature_refused(model));
        assert!(crate::model::rejects_disabled_thinking(model) && !crate::model::accepts_temperature(model));
        let mut betas = vec![STRUCTURED_OUTPUTS.to_string()];
        let mut body = Cow::Borrowed(&sent);
        apply_side_latches(&mut body, &mut betas);
        assert_eq!(*body, json!({"model": model, "max_tokens": 3048, "output_config": {"effort": "low"}}));
        assert!(betas.is_empty());
        clear_field_latches();
        let mut body = Cow::Borrowed(&sent);
        apply_side_latches(&mut body, &mut Vec::new());
        assert_eq!(body["thinking"], json!({"type": "disabled"}));
        assert_eq!(body["temperature"], 1);
        assert!(body["output_config"].get("format").is_none());
        assert!(capability_rejected("capability_rejected: thinking_disabled_unsupported", "thinking_disabled_unsupported"));
        assert!(!capability_rejected("capability_rejected: thinking_disabled_unsupported_x", "thinking_disabled_unsupported"));
    }

    #[test]
    fn a_bedrock_refusal_of_eager_input_streaming_names_its_reason() {
        let carried = json!({"tools": [{"name": "Read", "input_schema": {}, "eager_input_streaming": true}]});
        let bare = json!({"tools": [{"name": "Read", "input_schema": {}}]});
        let refused = "tools.3.custom.eager_input_streaming: Extra inputs are not permitted";
        let field = Some("refused tools[].eager_input_streaming");
        let counted = Some("counted schema violations while tools carried eager_input_streaming, which is taken as a refusal of that field,");
        assert_eq!(eager_input_streaming_refusal(400, refused, &carried, "bedrock"), field);
        assert_eq!(eager_input_streaming_refusal(400, "tools.0.eager_input_streaming: Extra inputs are not permitted", &carried, "bedrock"), field);
        assert_eq!(eager_input_streaming_refusal(400, r#"{"message":"Malformed input request: #/tools/0: extraneous key [eager_input_streaming] is not permitted, please reformat your input and try again."}"#, &carried, "bedrock"), field);
        assert_eq!(eager_input_streaming_refusal(400, "Malformed input request: 2 schema violations found, please reformat your input and try again.", &carried, "bedrock"), counted);
        assert_eq!(eager_input_streaming_refusal(400, "Malformed input request: #: 1 schema violation found", &carried, "bedrock"), counted);
        // `.` does not cross a line, and `\d` is ASCII only.
        assert_eq!(eager_input_streaming_refusal(400, "Malformed input request\n2 schema violations found", &carried, "bedrock"), None);
        assert_eq!(eager_input_streaming_refusal(400, "tools.\u{0663}.eager_input_streaming: Extra inputs are not permitted", &carried, "bedrock"), None);
        // The refusal counts only for a Bedrock 400 whose tools carried the field.
        assert_eq!(eager_input_streaming_refusal(400, refused, &bare, "bedrock"), None);
        assert_eq!(eager_input_streaming_refusal(422, refused, &carried, "bedrock"), None);
        assert_eq!(eager_input_streaming_refusal(400, refused, &carried, "vertex"), None);
        assert_eq!(eager_input_streaming_refusal(400, "probe bad request", &carried, "bedrock"), None);
    }

    #[test]
    fn an_eager_input_streaming_refusal_outlasts_a_reset() {
        let _gate = FIELD_LATCH_GATE.write().unwrap_or_else(|error| error.into_inner());
        let model = "us.anthropic.claude-haiku-4-5-eager-probe-v1:0";
        let other = "eu.anthropic.claude-haiku-4-5-eager-probe-v1:0";
        let sent = json!({"model": model, "tools": [{"name": "Read", "eager_input_streaming": true, "input_schema": {}}, {"name": "Bash", "input_schema": {}}]});
        let mut body = Cow::Borrowed(&sent);
        apply_side_latches(&mut body, &mut Vec::new());
        assert!(matches!(body, Cow::Borrowed(_)));
        mark(&mut latches().eager_input_streaming_refused, &format!("{model}[1m]"));
        assert!(eager_input_streaming_refused(model));
        clear_field_latches();
        assert!(eager_input_streaming_refused(model));
        apply_side_latches(&mut body, &mut Vec::new());
        assert_eq!(*body, json!({"model": model, "tools": [{"name": "Read", "input_schema": {}}, {"name": "Bash", "input_schema": {}}]}));
        let mut other_body = sent.clone();
        other_body["model"] = json!(other);
        let mut side = Cow::Borrowed(&other_body);
        apply_side_latches(&mut side, &mut Vec::new());
        assert_eq!(side["tools"], sent["tools"]);
        apply_eager_input_streaming_latch(&mut other_body, other);
        assert_eq!(other_body["tools"], sent["tools"]);

        select_provider("bedrock");
        let mut replaced = json!({"tools": [
            {"name": "Read", "eager_input_streaming": true, "input_schema": {"properties": {"eager_input_streaming": {}}}},
            {"name": "Bash", "eager_input_streaming": false}
        ]});
        apply_eager_input_streaming_latch(&mut replaced, model);
        assert_eq!(replaced["tools"], json!([
            {"name": "Read", "input_schema": {"properties": {"eager_input_streaming": {}}}},
            {"name": "Bash"}
        ]));
        assert_eq!(eager_input_streaming_refusal(400, "Malformed input request: 2 schema violations found", &replaced, "bedrock"), None);

        mark(&mut latches().eager_input_streaming_refused, other);
        for profile in [model, other] {
            let mut next_turn = json!({"tools": [{"name": "Edit", "input_schema": {}, "eager_input_streaming": true}]});
            apply_eager_input_streaming_latch(&mut next_turn, profile);
            assert_eq!(next_turn["tools"], json!([{"name": "Edit", "input_schema": {}}]));
        }
        drop(_gate);
        select_provider("vertex");
        assert!(!eager_input_streaming_refused(model));
        assert!(!eager_input_streaming_refused(other));
    }

    #[test]
    fn structured_outputs_follow_the_provider_the_switch_and_the_model() {
        assert!(structured_outputs_allowed_by("firstParty", false, false, "claude-opus-4-1"));
        assert!(structured_outputs_allowed_by("mantle", false, false, "claude-sonnet-4-5"));
        assert!(!structured_outputs_allowed_by("bedrock", false, false, "claude-sonnet-4-5"));
        assert!(!structured_outputs_allowed_by("vertex", false, false, "claude-sonnet-4-5"));
        assert!(!structured_outputs_allowed_by("firstParty", true, false, "claude-sonnet-4-5"));
        assert!(!structured_outputs_allowed_by("firstParty", false, true, "claude-sonnet-4-5"));
        assert!(!structured_outputs_allowed_by("firstParty", false, false, "claude-opus-4-0"));
        assert!(!structured_outputs_allowed_by("firstParty", false, false, "claude-3-5-haiku-20241022"));
    }

    #[test]
    fn a_max_tokens_refusal_names_the_ceiling_the_resend_takes() {
        let message = "max_tokens: 64000 > 32768, which is the maximum allowed number of output tokens for claude-gateway-model";
        assert_eq!(refused_max_tokens_limit(message), Some(32_768));
        assert_eq!(refused_max_tokens_limit("max_tokens: 64000 > 32768, which is the maximum allowed number of output tokens for "), None);
        assert_eq!(refused_max_tokens_limit("max_tokens: 64000 > 32768, which is the maximum allowed number of output tokens for a\nb"), None);
        assert_eq!(refused_max_tokens_limit("error: max_tokens: 1 > 2, which is the maximum allowed number of output tokens for m"), None);
        let mut repairs = QueryRepairs::default();
        assert_eq!(repairs.lower_output_limit("max_tokens: 64000 > 2048, which is the maximum allowed number of output tokens for m", "claude-opus-4-7", 64_000), None);
        assert_eq!(repairs.lower_output_limit(message, "claude-opus-4-7", 32_768), None);
        assert_eq!(repairs.lower_output_limit(message, "claude-opus-4-7", 64_000), Some(32_768));
        assert_eq!(repairs.max_tokens, Some(32_768));
        assert_eq!(repairs.lower_output_limit(message, "claude-opus-4-7", 64_000), None);
    }
}
