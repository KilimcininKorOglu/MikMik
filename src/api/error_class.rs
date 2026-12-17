use std::sync::LazyLock;

use fancy_regex::Regex as Fancy;
use regex::Regex;
use serde_json::Value;

use super::failures;

#[derive(Debug, Clone)]
pub(crate) struct Answer {
    pub status: u16,
    pub message: String,
    pub body: Option<Value>,
    pub text: String,
    pub cloudflare_edge: bool,
}

impl Answer {
    pub(crate) fn new(status: u16, text: &str, cloudflare_edge: bool) -> Answer {
        Answer {
            status,
            message: failures::sdk_message(status, text),
            body: serde_json::from_str::<Value>(text).ok().filter(|body| !body.is_null()),
            text: text.to_string(),
            cloudflare_edge,
        }
    }

    fn as_bad_request(&self) -> Answer {
        let digits = self.message.bytes().take_while(u8::is_ascii_digit).count();
        let rest = match self.message[digits..].strip_prefix(' ') {
            Some(rest) if digits > 0 => rest,
            _ => self.message.as_str(),
        };
        Answer { status: 400, message: format!("400 {rest}"), ..self.clone() }
    }

    fn enveloped(&self) -> bool {
        self.body.as_ref().is_some_and(|body| body.is_object() || body.is_array())
    }

    fn error_code(&self) -> Option<&Value> {
        self.body.as_ref().filter(|_| self.enveloped())?.pointer("/error/details/error_code")
    }

    fn code_is(&self, code: &str) -> bool {
        self.error_code().and_then(Value::as_str) == Some(code)
    }

    fn kind(&self) -> Option<&str> {
        self.body.as_ref()?.pointer("/error/type")?.as_str()
    }

    fn first_line(&self) -> &str {
        let line = match self.body.as_ref().and_then(|body| body.pointer("/error/message")).and_then(Value::as_str) {
            Some(message) => message,
            None => strip_three_digit_status(&self.message),
        };
        line.split('\n').next().unwrap_or_default()
    }

    fn envelope_text(&self) -> Option<String> {
        if !self.enveloped() {
            return None;
        }
        failures::envelope_message(&self.text)
    }

    fn is(&self, status: u16) -> bool {
        self.status == status
    }
}

fn strip_three_digit_status(message: &str) -> &str {
    let bytes = message.as_bytes();
    if bytes.len() >= 4 && bytes[..3].iter().all(u8::is_ascii_digit) && bytes[3] == b' ' {
        &message[4..]
    } else {
        message
    }
}

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("pattern compiles")
}

fn fancy(pattern: &str) -> Fancy {
    Fancy::new(pattern).expect("pattern compiles")
}

fn fancy_match(pattern: &Fancy, text: &str) -> bool {
    pattern.is_match(text).unwrap_or(false)
}

const DANGEROUS_TOOL_USE: &str = "dangerous-tool-use-2026-09-03";
const MID_CONV_SYSTEM: &str = "mid-conversation-system-2026-04-07";
const SIDE_QUERY: &str = "claude-code-side-query-2026-09-29";
const AFK_MODE: &str = "afk-mode-2026-01-31";
const ADVISOR: &str = "advisor-tool-2026-03-01";
const CACHE_KEEPALIVE: &str = "cache-keepalive-2026-09-03";
const PROGRAM_USE_CASE_IDS: &str = "program-use-case-ids-2026-09-17";
const THINKING_RESUMPTION: &str = "thinking-resumption-2026-07-17";
const THINKING_BINDING: &str = "thinking-binding-controls-2026-08-01";
const PER_TURN_CONTROL: &str = "per-turn-control-2026-07-01";
const TIMING: &str = "timing-2026-09-09";
const EFFORT: &str = "effort-2025-11-24";
const STRUCTURED_OUTPUTS: &str = "structured-outputs-2025-12-15";
pub(crate) const TOOL_CHANGES: &str = "mid-conversation-tool-changes-2026-07-01";
pub(crate) const INLINE_TOOLS: &str = "inline-tools-2026-09-15";
const CONTEXT_MANAGEMENT: &str = "context-management-2025-06-27";
const TOOL_SEARCH: &str = "advanced-tool-use-2025-11-20";
const TOOL_SEARCH_TOOL: &str = "tool-search-tool-2025-10-19";
const RESUMPTION: &str = "resumption-2026-10-08";

const BODY_FIELD_BETAS: [(&str, Option<fn(&str) -> bool>); 6] = [
    ("cache-diagnosis-2026-04-07", None),
    (CONTEXT_MANAGEMENT, Some(|message| message.contains("context_management: Extra inputs are not permitted"))),
    ("prompt-caching-evict-2026-05-12", Some(|message| message.contains("evict_on_complete") && message.contains("beta"))),
    ("thinking-display-updates-2026-08-18", Some(display_input_refused)),
    ("thinking-token-count-2026-05-13", None),
    ("tool-provenance-2026-10-26", Some(provenance_refused)),
];

fn display_input_refused(message: &str) -> bool {
    static PATTERN: LazyLock<Regex> = LazyLock::new(|| regex(r"thinking\.(adaptive|enabled)\.display: Input should be "));
    PATTERN.is_match(message)
}

fn provenance_refused(message: &str) -> bool {
    static PATTERN: LazyLock<Regex> = LazyLock::new(|| {
        regex(r#"(?:^(?:\d{3} )?|"message":\s*")(?:(?:body\.)?(?:tools\.\d+\.(?:custom\.)?|messages\.\d+\.(?:\w+\.)*tool\.definition\.)ownership_metadata(?:\.\w+)?: |(?:Value error, )?on the (?:ccr_)?tool[_ ]provenance path, )"#)
    });
    static SCHEMA: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)schema"));
    let head = SCHEMA.split(message).next().unwrap_or_default();
    PATTERN.is_match(head)
}

fn input_tag_pattern(beta: &str) -> Option<&'static Regex> {
    static ADVISOR_TAG: LazyLock<Regex> = LazyLock::new(|| regex(r"^advisor_\d+$"));
    static CLEAR_TAG: LazyLock<Regex> = LazyLock::new(|| regex(r"^clear_(thinking|tool_uses)_\d+$"));
    static DEFINITION_TAG: LazyLock<Regex> = LazyLock::new(|| regex(r"^tool_definition$"));
    static CHANGE_TAG: LazyLock<Regex> = LazyLock::new(|| regex(r"^tool_(addition|removal)$"));
    static REFERENCE_TAG: LazyLock<Regex> = LazyLock::new(|| regex(r"^tool_reference$"));
    Some(match beta {
        ADVISOR => &ADVISOR_TAG,
        CONTEXT_MANAGEMENT => &CLEAR_TAG,
        INLINE_TOOLS => &DEFINITION_TAG,
        TOOL_CHANGES => &CHANGE_TAG,
        TOOL_SEARCH | TOOL_SEARCH_TOOL => &REFERENCE_TAG,
        _ => return None,
    })
}

fn capability(message: &str, key: &str) -> bool {
    super::repair::capability_rejected(message, key)
}

fn names_header(message: &str, header: &str) -> bool {
    static BETA: LazyLock<Regex> = LazyLock::new(|| regex(r"anthropic[-_]beta"));
    message.contains(header) && BETA.is_match(message)
}

fn refuses_beta(message: &str, header: &str) -> bool {
    names_header(message, header) || capability(message, &format!("beta_header:{header}"))
}

static UNEXPECTED_BETAS: LazyLock<Regex> =
    LazyLock::new(|| regex(r"Unexpected value\(s\) ((?:`[^`]+`(?:, )?)+) for the `anthropic[-_]beta`"));

fn lists_beta(answer: &Answer, header: &str) -> bool {
    let quoted = format!("`{header}`");
    let opens = UNEXPECTED_BETAS
        .captures(answer.first_line())
        .is_some_and(|found| found.get(0).is_some_and(|whole| whole.start() == 0) && found.get(1).is_some_and(|list| list.as_str().contains(&quoted)));
    opens || capability(&answer.message, &format!("beta_header:{header}"))
}

fn lists_beta_anywhere(answer: &Answer, header: &str) -> bool {
    answer.is(400)
        && answer.message.contains(header)
        && UNEXPECTED_BETAS
            .captures(&answer.message)
            .and_then(|found| found.get(1))
            .is_some_and(|list| list.as_str().contains(&format!("`{header}`")))
}

fn names_input_tag(beta: &str, message: &str) -> bool {
    static TAG: LazyLock<Regex> = LazyLock::new(|| regex(r"Input tag '([\w.-]+)'"));
    let Some(pattern) = input_tag_pattern(beta) else { return false };
    TAG.captures_iter(message).any(|found| pattern.is_match(&found[1]))
}

fn opens_with_input_tag(beta: &str, answer: &Answer) -> bool {
    static OPENING: LazyLock<Regex> = LazyLock::new(|| regex(r"^(?:[\w.]+: )?Input tag '[\w.-]+'"));
    OPENING.find(answer.first_line()).is_some_and(|found| names_input_tag(beta, found.as_str()))
}

fn beta_refused(answer: &Answer, header: &str) -> bool {
    let body_field = BODY_FIELD_BETAS.iter().find(|(beta, _)| *beta == header).and_then(|(_, test)| *test);
    lists_beta(answer, header)
        || body_field.is_some_and(|test| test(&answer.message))
        || (header == RESUMPTION && answer.message.contains("resumption: Extra inputs are not permitted"))
        || opens_with_input_tag(header, answer)
}

fn plain(message: &str) -> String {
    message.to_lowercase().replace('`', "")
}

fn prompt_too_long_text(message: &str) -> bool {
    let lower = message.to_lowercase();
    lower.contains("prompt is too long") || lower.contains("input is too long for requested model")
}

const CONTEXT_OVERFLOW: [&str; 21] = [
    "maximum context length",
    "context_length_exceeded",
    "exceeds the context window",
    "contextwindowexceedederror",
    "longer than the maximum model length",
    "longer than the model's context length",
    "exceeds the available context size",
    "exceeds the maximum number of tokens allowed",
    "exceeded model token limit",
    "input token length too long",
    "input tokens exceed the configured limit",
    "maximum context limit",
    "maximum prompt length",
    "prompt exceeds max length",
    "tokens in request more than max tokens allowed",
    "range of input length should be",
    "context window exceeds limit",
    "but model only supports up to",
    "reduce the length of the messages",
    "`inputs` tokens + `max_new_tokens` must be",
    "context exceeds your deployment",
];

const POLICY_REFUSALS: [&str; 2] = ["policy_blocked", "dlp_request_denied"];

const NOT_OVERFLOW: [&str; 4] = ["policy_blocked", "dlp_request_denied", "string too long. expected a string with maximum length", "expected maxlength"];

fn provider_overflow(message: &str) -> bool {
    let lower = message.to_lowercase();
    !prompt_too_long_text(message) && CONTEXT_OVERFLOW.iter().any(|shape| lower.contains(shape)) && !NOT_OVERFLOW.iter().any(|shape| lower.contains(shape))
}

fn context_limit(message: &str) -> bool {
    message.to_lowercase().contains("input length and `max_tokens` exceed context limit") || capability(message, "max_tokens_context_overflow")
}

fn policy_blocked(answer: &Answer) -> bool {
    answer.is(400) && answer.enveloped() && answer.kind() == Some("policy_blocked")
}

fn output_filtered(answer: &Answer) -> bool {
    answer.message.contains("Output blocked by content filtering policy") && answer.is(400)
}

fn other_overflow(answer: &Answer) -> bool {
    matches!(answer.status, 400 | 413 | 422)
        && provider_overflow(&answer.message)
        && !capability(&answer.message, "prompt_too_long")
        && !answer.code_is("dlp_request_denied")
        && !policy_blocked(answer)
        && !output_filtered(answer)
        && !context_limit(&answer.message)
}

fn prompt_too_long(answer: &Answer) -> bool {
    prompt_too_long_text(&answer.message) || other_overflow(answer) || capability(&answer.message, "prompt_too_long")
}

fn names_policy(message: &str) -> bool {
    let lower = message.to_lowercase();
    POLICY_REFUSALS.iter().any(|shape| lower.contains(shape))
}

fn input_too_long(message: &str) -> bool {
    static ENVELOPED: LazyLock<Regex> = LazyLock::new(|| regex(r#"(?i)"message":\s*"input is too long\.?""#));
    static BARE: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)^input is too long\.?$"));
    let trimmed = message.trim();
    let rest = trimmed.strip_prefix("400 ").unwrap_or(trimmed);
    if rest.starts_with('{') {
        ENVELOPED.is_match(rest) && !rest.contains("\"policy_blocked\"")
    } else {
        BARE.is_match(rest)
    }
}

const SIZE_EXCEEDED: &str = r"the (?:request|message) size \(\d+ bytes\) exceeds [\d.]+ ?MB limit\.?";

fn size_exceeded(message: &str) -> bool {
    static PATTERN: LazyLock<Regex> = LazyLock::new(|| {
        regex(&format!(r#"(?i)^400 (?:{SIZE_EXCEEDED}\s*$|\[?\{{[^{{}}]*"error":\{{[^{{}}]*"message":"{SIZE_EXCEEDED}")"#))
    });
    PATTERN.is_match(message) && !names_policy(message)
}

fn relayed_size_exceeded(message: &str) -> bool {
    static PATTERN: LazyLock<Fancy> = LazyLock::new(|| {
        fancy(&format!(
            r#"(?i)^400 \[?\{{[^{{}}]*"error":\{{[^{{}}]*"message":"(?:[^"\\]|\\.){{0,300}}\\"error\\": ?\{{(?=[^{{}}]*\\"status\\": ?\\"FAILED_PRECONDITION\\")[^{{}}]*\\"message\\": ?\\"{SIZE_EXCEEDED}\\""#
        ))
    });
    fancy_match(&PATTERN, message) && !names_policy(message)
}

fn request_too_large(answer: &Answer) -> bool {
    answer.is(400) && (input_too_long(&answer.message) || size_exceeded(&answer.message) || relayed_size_exceeded(&answer.message))
}

fn signature_text(message: &str) -> bool {
    let lower = plain(message);
    lower.contains("signature in thinking block")
        || lower.contains("invalid data in redacted_thinking block")
        || (lower.contains("thinking.signature") && lower.contains("field required"))
        || ((lower.contains("thinking block") || lower.contains("redacted_thinking")) && (lower.contains("cannot be modified") || lower.contains("invalid signature")))
}

fn thinking_signature(answer: &Answer) -> bool {
    answer.is(400) && (signature_text(&answer.message) || capability(&answer.message, "thinking_signature"))
}

fn foreign_block(answer: &Answer) -> bool {
    let lower = answer.message.to_lowercase();
    answer.is(400) && (lower.contains("not created in this conversation") || lower.contains("bound to a different conversation"))
}

static SYSTEM_WORDS: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)system messages?\b|role .{0,2}system"));
static SYSTEM_PLACEMENT: LazyLock<Regex> = LazyLock::new(|| {
    regex(r"(?i)(?:messages\.(\d{1,6}): )?(?:role .{0,2}system.{0,2} must (?:precede an|follow a)|use the top-level .{0,2}system.{0,2} parameter for the initial system prompt)")
});

fn system_turns_text(message: &str) -> bool {
    static TEXT_ONLY: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)text-only role .{0,2}system.{0,2} messages require"));
    static ROLES: LazyLock<Regex> = LazyLock::new(|| {
        regex(r#"(?i)(?:unknown variant .{0,2}system\b.{0,2}, expected|Input should be) [\\'"`]{1,2}(?:user|assistant)\b.{0,2} or [\\'"`]{1,2}(?:user|assistant)\b"#)
    });
    static UNSUPPORTED_ROLE: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)role .{0,2}system"));
    names_header(message, MID_CONV_SYSTEM)
        || SYSTEM_PLACEMENT.is_match(message)
        || TEXT_ONLY.is_match(message)
        || (message.contains("Unexpected role") && message.contains("input message role"))
        || ROLES.is_match(message)
        || (message.contains("cache_control") && SYSTEM_WORDS.is_match(message))
        || (message.contains("not supported") && UNSUPPORTED_ROLE.is_match(message))
}

fn system_turns_refused(answer: &Answer) -> bool {
    let message = &answer.message;
    if !matches!(answer.status, 400 | 422)
        && (message.contains("cache_control") || (names_header(message, MID_CONV_SYSTEM) && !lists_beta(answer, MID_CONV_SYSTEM)))
    {
        return false;
    }
    if answer.is(400) && answer.code_is("mid_conversation_tool_changes_not_supported") {
        return false;
    }
    answer.code_is("mid_conversation_system_not_supported")
        || system_turns_text(message)
        || capability(message, "mid_conv_system")
        || capability(message, &format!("beta_header:{MID_CONV_SYSTEM}"))
}

fn system_turn_misplaced(answer: &Answer) -> bool {
    system_turns_refused(answer) && SYSTEM_PLACEMENT.is_match(&answer.message)
}

fn web_search_content(answer: &Answer) -> bool {
    const SHAPES: [&str; 3] = [
        "invalid encrypted_content in search_result block",
        "invalid encrypted_index in text block",
        "failed to decrypt web search result content",
    ];
    let lower = plain(&answer.message);
    answer.is(400) && SHAPES.iter().any(|shape| lower.contains(shape))
}

fn code_execution_output(answer: &Answer) -> bool {
    answer.is(400) && plain(&answer.message).contains("invalid encrypted_stdout in encrypted_code_execution_result block")
}

pub(super) fn verification_message(status: u16, body: Option<&Value>) -> Option<std::borrow::Cow<'_, str>> {
    let error = body?.get("error")?;
    if status != 403 || error.get("type")?.as_str()? != "permission_error"
        || error.pointer("/details/error_code")?.as_str()? != "verification_required"
    {
        return None;
    }
    static SPACES: LazyLock<Regex> = LazyLock::new(|| regex(r"[\p{Cc}\p{Cf}\x{20}\x{2028}\x{2029}]+"));
    let line = SPACES.replace_all(error.get("message")?.as_str()?, " ");
    (!line.trim().is_empty()).then_some(line)
}

fn edge_blocked(answer: &Answer) -> bool {
    answer.is(403)
        && answer.cloudflare_edge
        && answer.kind() == Some("forbidden")
        && !answer.body.as_ref().is_some_and(|body| body.get("type").is_some())
}

fn media_refused(answer: &Answer) -> bool {
    static PLACE: LazyLock<Regex> = LazyLock::new(|| {
        regex(r"messages[.\[](\d+)[\].]+content[.\[](\d+)[\].]+(?:tool_result[.\[]content[.\[](\d+)[\].]+)?(image|document|pdf)")
    });
    const IMAGES: [&str; 10] = [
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
    const DOCUMENTS: [&str; 8] = [
        "could not process pdf",
        "pdf pages",
        "the pdf specified was not valid",
        "the pdf specified is password protected",
        "pdf cannot be empty",
        "does not support pdf input",
        "does not support pdfs",
        "too much media",
    ];
    let message = &answer.message;
    if !answer.is(400) {
        return false;
    }
    let lower = message.to_lowercase();
    ["image_block", "document_block", "media_budget"].iter().any(|key| capability(message, key))
        || PLACE.is_match(message)
        || IMAGES.iter().any(|shape| lower.contains(shape))
        || DOCUMENTS.iter().any(|shape| lower.contains(shape))
}

fn cache_control_field(message: &str) -> bool {
    static SYSTEM_PATH: LazyLock<Regex> = LazyLock::new(|| regex(r"\bsystem\.\d+\."));
    static TTL: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)\bttl\b"));
    if !message.contains("cache_control") || SYSTEM_WORDS.is_match(message) || message.contains("empty text block") {
        return false;
    }
    if SYSTEM_PATH.is_match(message) || message.contains("tool_result") || TTL.is_match(message) {
        return false;
    }
    let lower = message.to_lowercase();
    ["not permitted", "cannot be set", "unknown name", "unknown field", "unrecognized", "additional propert"]
        .iter()
        .any(|shape| lower.contains(shape))
}

fn thinking_type_refused(answer: &Answer) -> bool {
    static TYPED: LazyLock<Regex> = LazyLock::new(|| regex(r"(?is)thinking\.type[^a-z]{1,8}(enabled|adaptive).*?not supported"));
    static ADAPTIVE: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)\b(adaptive) thinking is not supported"));
    let message = &answer.message;
    answer.is(400)
        && (TYPED.is_match(message)
            || ADAPTIVE.is_match(message)
            || capability(message, "thinking_type:enabled")
            || capability(message, "thinking_type:adaptive"))
}

fn thinking_off_refused(answer: &Answer) -> bool {
    static DISABLED: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)thinking\.type\.disabled[^a-z]{0,4}is not supported for this model"));
    static BETWEEN_TOOLS: LazyLock<Regex> =
        LazyLock::new(|| regex(r"(?is)turn thinking off on this model, send.{0,80}between_tools.{0,80}disabled"));
    let message = &answer.message;
    answer.is(400) && (DISABLED.is_match(message) || BETWEEN_TOOLS.is_match(message) || capability(message, "thinking_disabled_unsupported"))
}

fn structured_outputs_refused(answer: &Answer) -> bool {
    let message = &answer.message;
    answer.is(400)
        && (message.to_lowercase().contains("output_config.format: extra inputs are not permitted")
            || capability(message, "structured_outputs_unsupported")
            || beta_refused(answer, STRUCTURED_OUTPUTS)
            || lists_beta_anywhere(answer, STRUCTURED_OUTPUTS))
}

fn per_turn_refused(answer: &Answer) -> bool {
    static EFFORT_WITHOUT_THINKING: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)effort '([a-z]+)' is not supported when thinking is disabled"));
    static TURN_EFFORT: LazyLock<Regex> = LazyLock::new(|| regex(r"messages\.\d+:\s*output_config\.effort"));
    let message = &answer.message;
    if !answer.is(400) || structured_outputs_refused(answer) || thinking_off_refused(answer) {
        return false;
    }
    if EFFORT_WITHOUT_THINKING.is_match(message) && !TURN_EFFORT.is_match(message) {
        return false;
    }
    if system_turn_misplaced(answer) {
        return false;
    }
    refuses_beta(message, PER_TURN_CONTROL)
        || (message.contains("output_config") && !message.contains("output_config.timing"))
        || capability(message, "effort_unsupported")
}

fn effort_refused(answer: &Answer) -> bool {
    if !answer.is(400) || thinking_type_refused(answer) {
        return false;
    }
    let lower = answer.message.to_lowercase();
    (lower.contains("effort parameter") && lower.contains("not support"))
        || (lower.contains("output_config") && lower.contains("effort") && lower.contains("extra inputs are not permitted"))
        || capability(&answer.message, "effort_unsupported")
        || beta_refused(answer, EFFORT)
}

fn advisor_refused(answer: &Answer) -> bool {
    static MODEL_FIELD: LazyLock<Regex> = LazyLock::new(|| regex(r"tools\.\d+\.(?:advisor_\d+\.)?model: "));
    let message = &answer.message;
    match answer.status {
        400 => {
            answer.code_is("advisor_tool_unavailable")
                || message.contains("the advisor tool is not available")
                || message.contains("cannot be used as an advisor")
                || MODEL_FIELD.is_match(message)
                || names_input_tag(ADVISOR, message)
                || refuses_beta(message, ADVISOR)
        }
        422 => names_input_tag(ADVISOR, message),
        _ => false,
    }
}

fn tool_change_refused(answer: &Answer) -> Option<&'static str> {
    static ADDITION: LazyLock<Regex> = LazyLock::new(|| regex(r"\btool_addition\b"));
    let message = &answer.message;
    if answer.is(400) && answer.code_is("mid_conversation_tool_changes_not_supported") {
        return Some("model_unsupported");
    }
    if matches!(answer.status, 400 | 422) && names_input_tag(TOOL_CHANGES, message) {
        return Some("block_type_unknown");
    }
    if !answer.is(400) {
        return None;
    }
    if refuses_beta(message, TOOL_CHANGES) {
        return Some("header_rejected");
    }
    if !ADDITION.is_match(message) || cache_control_field(message) {
        return None;
    }
    Some(if message.contains("paused assistant turn") {
        "after_paused_turn"
    } else if message.contains("not supported on this model") || message.contains("requires a model that supports") {
        "model_unsupported"
    } else if message.contains("exceed") {
        "too_many_definitions"
    } else if message.contains("PFC-only") {
        "pfc_only"
    } else if message.contains("references") || message.contains("names a declared") {
        "unknown_tool_reference"
    } else {
        "other"
    })
}

pub(crate) fn inline_tools_refusal(answer: &Answer) -> Option<&'static str> {
    static DEFINITION_TEXT: LazyLock<Regex> = LazyLock::new(|| regex(r"tool definitions|tool_addition"));
    static DEFINITION_PATH: LazyLock<Regex> = LazyLock::new(|| regex(r"tool\.definition|tool_addition"));
    static FIELD: LazyLock<Regex> =
        LazyLock::new(|| regex(r"^(?:body\.)?messages\.(\d+)\.((?:(?:content|tool_changes)\.\d+\.)*)tool\.definition\.(\w+)"));
    let message = &answer.message;
    if matches!(answer.status, 400 | 422) && names_input_tag(INLINE_TOOLS, message) {
        return Some("unsupported_on_platform");
    }
    if !answer.is(400) {
        return None;
    }
    if refuses_beta(message, INLINE_TOOLS) {
        return Some("header_rejected");
    }
    if message.contains("are not available on this platform") && DEFINITION_TEXT.is_match(message) {
        return Some("unsupported_on_platform");
    }
    if message.contains("cannot yet be defined in a message") {
        return Some("kind_not_enabled");
    }
    if message.contains("is already used by a") && DEFINITION_PATH.is_match(message) {
        return Some("name_conflict");
    }
    FIELD
        .captures(answer.first_line())
        .and_then(|found| found.get(3))
        .filter(|field| field.as_str() != "ownership_metadata")
        .map(|_| "definition_refused")
}

pub(crate) fn inline_tools_strip_cause(answer: &Answer) -> Option<&'static str> {
    if system_turns_refused(answer) || tool_change_refused(answer) == Some("header_rejected") {
        return None;
    }
    inline_tools_refusal(answer)
}

pub(crate) fn class_of(answer: &Answer) -> &'static str {
    static TOOL_SCHEMA: LazyLock<Regex> = LazyLock::new(|| regex(r"\btools\.\d+\.(?:custom\.)?input_schema\b"));
    static PDF_PAGES: LazyLock<Regex> = LazyLock::new(|| regex(r"maximum of \d+ PDF pages"));
    static BAD_SIGNATURE: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)invalid `?signature`? in `?thinking`? block"));
    static USAGE_CAP: LazyLock<Regex> = LazyLock::new(|| regex(r"reached your specified[\w\s-]*?usage limits"));
    static FEATURE_OFF: LazyLock<Regex> = LazyLock::new(|| regex(r"is not enabled for (this|your) organization"));
    static BLOCKS_MODIFIED: LazyLock<Regex> = LazyLock::new(|| {
        regex(r"(?i)`?(thinking|redacted_thinking)`?\s+(or\s+`?redacted_thinking`?\s+)?blocks?\s+.{0,60}cannot be modified")
    });
    let message = answer.message.as_str();
    let lower = message.to_lowercase();
    let bad_request = answer.is(400);
    if answer.code_is("dlp_request_denied") {
        return "dlp_request_denied";
    }
    if answer.code_is("claude_code_version_too_old") {
        return "claude_code_version_too_old";
    }
    if verification_message(answer.status, answer.body.as_ref()).is_some() {
        return "verification_required";
    }
    if message.contains("Repeated 529 Overloaded errors") {
        return "repeated_529";
    }
    if message.contains("Opus is experiencing high load, please use /model to switch to Sonnet")
        || message.contains("Fable is experiencing high load, please use /model to switch to Sonnet")
    {
        return "capacity_off_switch";
    }
    if answer.is(429) {
        return "rate_limit";
    }
    if answer.is(529) || message.contains("\"type\":\"overloaded_error\"") {
        return "server_overload";
    }
    if lower.contains("prompt is too long") || prompt_too_long(answer) || context_limit(message) {
        return "prompt_too_long";
    }
    if PDF_PAGES.is_match(message) {
        return "pdf_too_large";
    }
    if message.contains("The PDF specified is password protected") {
        return "pdf_password_protected";
    }
    if bad_request
        && ((message.contains("image exceeds") && message.contains("maximum"))
            || (message.contains("image dimensions exceed") && message.contains("many-image")))
    {
        return "image_too_large";
    }
    if bad_request && message.contains("Could not process image") {
        return "image_unprocessable";
    }
    if bad_request && TOOL_SCHEMA.is_match(message) {
        return "tool_schema_invalid";
    }
    if bad_request {
        for (key, class) in [
            ("image_block", "image_unprocessable"),
            ("document_block", "document_unprocessable"),
            ("media_budget", "media_budget_exceeded"),
            ("thinking_signature", "invalid_thinking_signature"),
        ] {
            if capability(message, key) {
                return class;
            }
        }
    }
    if answer.is(413) {
        return if lower.contains("context window") || capability(message, "prompt_too_long") { "prompt_too_long" } else { "request_too_large" };
    }
    if request_too_large(answer) {
        return "request_too_large";
    }
    if bad_request {
        if message.contains("`tool_use` ids were found without `tool_result` blocks immediately after") {
            return "tool_use_mismatch";
        }
        if message.contains("unexpected `tool_use_id` found in `tool_result`") {
            return "unexpected_tool_result";
        }
        if message.contains("`tool_use` ids must be unique") {
            return "duplicate_tool_use_id";
        }
        if lower.contains("invalid model name") {
            return "invalid_model";
        }
    }
    if answer.is(404) && message.contains("not_found_error") && message.contains("\"model: ") {
        return "model_not_found";
    }
    if bad_request {
        if BAD_SIGNATURE.is_match(message) {
            return "invalid_thinking_signature";
        }
        if message.contains("text content blocks must be non-empty") || message.contains("text content blocks must contain non-whitespace text") {
            return "empty_text_block";
        }
        if message.contains("diagnostics.previous_message_id") {
            return "previous_message_id_invalid";
        }
        if message.contains(".tool_use_id") && message.contains("String should match pattern") {
            return "tool_use_id_invalid";
        }
        if message.contains("Grammar compilation") {
            return "grammar_compile_error";
        }
        if lower.contains("request body is not valid json") {
            return "request_body_invalid_json";
        }
    }
    if lower.contains("credit balance is too low") {
        return "credit_balance_low";
    }
    if lower.contains("x-api-key") || lower.contains("not a valid api key for this workspace") {
        return "invalid_api_key";
    }
    if (answer.is(403) && message.contains("OAuth token has been revoked")) || (answer.is(401) && message.contains("OAuth access token has been revoked")) {
        return "token_revoked";
    }
    if matches!(answer.status, 401 | 403) && message.contains("OAuth authentication is currently not allowed for this organization") {
        return "oauth_org_not_allowed";
    }
    if edge_blocked(answer) {
        return "network_edge_blocked";
    }
    if matches!(answer.status, 401 | 403) {
        return "auth_error";
    }
    if output_filtered(answer) {
        return "output_content_filtered";
    }
    if lower.contains("domains are not accessible to our user agent") {
        return "webfetch_domain_blocked";
    }
    if lower.contains("organization has been disabled") {
        return "org_disabled";
    }
    if lower.contains("updated our consumer terms") {
        return "terms_not_accepted";
    }
    if lower.contains("web search is not enabled for this organization") || FEATURE_OFF.is_match(&lower) {
        return "feature_not_enabled_for_org";
    }
    if USAGE_CAP.is_match(&lower) {
        return "usage_cap_reached";
    }
    if system_turn_misplaced(answer) {
        return "system_role_misplaced";
    }
    if system_turns_refused(answer) {
        return "system_role_unsupported";
    }
    if web_search_content(answer) {
        return "web_search_content_rejected";
    }
    if code_execution_output(answer) {
        return "code_execution_output_rejected";
    }
    if bad_request && BLOCKS_MODIFIED.is_match(message) {
        return "thinking_blocks_modified";
    }
    match answer.status {
        500.. => "server_error",
        400.. => "client_error",
        _ => "unknown",
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Query<'a> {
    pub main_thread: bool,
    pub carried_check: bool,
    pub entry_on_wire: bool,
    pub runner_refusal: bool,
    pub source: &'a str,
    pub model: &'a str,
    pub fast: bool,
    pub fast_refused_before: bool,
}

fn side_query_refused(answer: &Answer) -> bool {
    !foreign_block(answer)
        && !thinking_signature(answer)
        && (lists_beta(answer, SIDE_QUERY) || (answer.is(400) && refuses_beta(&answer.message, SIDE_QUERY)))
}

fn named_by_retry_loop(answer: &Answer, source: &str) -> bool {
    let message = &answer.message;
    let named = (foreign_block(answer))
        || prompt_too_long(answer)
        || context_limit(message)
        || request_too_large(answer)
        || message.to_lowercase().contains("credit balance is too low")
        || message.to_lowercase().contains("organization has been disabled")
        || (answer.is(400) && message.contains("Fast mode is not enabled"))
        || (answer.is(400) && message.contains("cannot be used as an advisor when the request model is"))
        || answer.code_is("dlp_request_denied")
        || policy_blocked(answer)
        || output_filtered(answer)
        || (answer.is(400)
            && answer.envelope_text().as_deref() == Some("Invalid effort level")
            && !crate::config::growthbook_feature("tengu_eager_quilt").and_then(|value| value.as_bool()).unwrap_or(false))
        || system_turns_refused(answer)
        || web_search_content(answer)
        || code_execution_output(answer)
        || side_query_refused(answer);
    named || (answer.code_is("internal_policy_refused") && !matches!(source, "hook_prompt" | "hook_agent"))
}

fn custom_speed() -> bool {
    if crate::policy_limits::tainted("hipaa") {
        return false;
    }
    crate::runtime_env::var("CLAUDE_CODE_EXTRA_BODY")
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|extra| extra.get("speed").and_then(Value::as_str).map(str::to_string))
        .is_some_and(|speed| !["", "fast", "standard"].contains(&speed.as_str()))
}

fn fast_mode_refused(answer: &Answer, query: &Query<'_>) -> bool {
    static SPEED: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)\bspeed\b|fast mode"));
    (query.fast && custom_speed() && answer.is(400) && SPEED.is_match(&answer.message))
        || (answer.is(400) && crate::fast_mode::refuses_speed(&answer.message, query.model) && query.fast_refused_before)
}

fn known_bad_request(answer: &Answer) -> bool {
    let message = &answer.message;
    let bad_request = answer.is(400);
    let body_field_beta = !foreign_block(answer)
        && !thinking_signature(answer)
        && BODY_FIELD_BETAS.iter().any(|(header, _)| {
            beta_refused(answer, header) || lists_beta_anywhere(answer, header) || (bad_request && refuses_beta(message, header))
        });
    (bad_request && refuses_beta(message, AFK_MODE))
        || (bad_request
            && (message.contains("Advisor tool result content could not be processed") || message.contains("found in advisor_tool_result blocks")))
        || advisor_refused(answer)
        || web_search_content(answer)
        || code_execution_output(answer)
        || media_refused(answer)
        || body_field_beta
        || (bad_request && refuses_beta(message, CACHE_KEEPALIVE))
        || (bad_request && refuses_beta(message, PROGRAM_USE_CASE_IDS))
        || (bad_request && answer.code_is("program_use_case_not_held"))
        || (bad_request && refuses_beta(message, THINKING_RESUMPTION))
        || (bad_request && !thinking_signature(answer) && !foreign_block(answer) && {
            static BINDING: LazyLock<Regex> = LazyLock::new(|| {
                regex(r"thinking\.(adaptive|enabled)\.block_binding(\.prefix_mismatch_behavior)?: Extra inputs are not permitted")
            });
            refuses_beta(message, THINKING_BINDING) || BINDING.is_match(message)
        })
        || thinking_type_refused(answer)
        || thinking_signature(answer)
        || system_turns_refused(answer)
        || tool_change_refused(answer).is_some()
        || inline_tools_refusal(answer).is_some()
        || (bad_request && (cache_control_field(message) || capability(message, "cache_control_field")))
        || per_turn_refused(answer)
        || (bad_request && (refuses_beta(message, TIMING) || message.contains("output_config.timing")))
        || effort_refused(answer)
        || thinking_off_refused(answer)
        || structured_outputs_refused(answer)
}

fn refuses_safeguards(answer: &Answer) -> bool {
    static SAFEGUARDS: LazyLock<Regex> = LazyLock::new(|| regex(r"\bsafeguards\b"));
    static BLOCK_SAFEGUARDS: LazyLock<Regex> = LazyLock::new(|| regex(r"^messages\.\d+\.content\.\d+(?:\.\w+)*\.safeguards\b"));
    answer.is(400)
        && (refuses_beta(&answer.message, DANGEROUS_TOOL_USE)
            || (SAFEGUARDS.is_match(&answer.message) && !BLOCK_SAFEGUARDS.is_match(answer.first_line())))
}

pub(crate) fn refused_on_route(answer: &Answer, query: &Query<'_>) -> bool {
    if !query.main_thread || !query.carried_check || !query.entry_on_wire || !query.runner_refusal {
        return false;
    }
    let copy = if answer.status < 500 { answer.as_bad_request() } else { answer.clone() };
    let generic = |answer: &Answer| matches!(class_of(answer), "client_error" | "auth_error" | "server_error");
    generic(answer)
        && generic(&copy)
        && (refuses_safeguards(&copy) || !(named_by_retry_loop(&copy, query.source) || fast_mode_refused(&copy, query) || known_bad_request(&copy)))
}

const REFUSALS_BEFORE_BLOCK: u32 = 3;

#[derive(Debug, Default)]
pub(crate) struct RouteRefusals(u32);

impl RouteRefusals {
    pub(crate) fn observe(&mut self, status: Option<u16>, refused: bool) {
        self.0 = if status.is_some_and(|status| status >= 500) && refused { self.0 + 1 } else { 0 };
    }

    pub(crate) fn check_block(&self) -> Option<&'static str> {
        (self.0 >= REFUSALS_BEFORE_BLOCK).then_some("refused_on_route")
    }
}

#[cfg(test)]
#[path = "error_class_tests.rs"]
mod tests;
