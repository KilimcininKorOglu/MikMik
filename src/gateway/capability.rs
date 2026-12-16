use std::sync::LazyLock;

use regex::Regex;

const PREFIX: &str = "capability_rejected: ";
const MID_CONVERSATION_SYSTEM: &str = "mid-conversation-system-2026-04-07";

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("static regex")
}

pub fn rejected(class: &str) -> String {
    format!("{PREFIX}{class}")
}

pub fn prompt_too_long(message: &str) -> bool {
    let lower = message.to_lowercase();
    lower.contains("prompt is too long") || lower.contains("input is too long for requested model")
}

pub fn input_too_long(message: &str) -> bool {
    static FIELD: LazyLock<Regex> = LazyLock::new(|| regex(r#"(?i)"message":\s*"input is too long\.?""#));
    static WHOLE: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)^input is too long\.?$"));
    let text = message.trim();
    let text = text.strip_prefix("400 ").unwrap_or(text);
    if text.starts_with('{') {
        FIELD.is_match(text) && !text.contains("\"policy_blocked\"")
    } else {
        WHOLE.is_match(text)
    }
}

const POLICY_REFUSALS: [&str; 2] = ["policy_blocked", "dlp_request_denied"];

fn policy_refusal(message: &str) -> bool {
    let lower = message.to_lowercase();
    POLICY_REFUSALS.iter().any(|needle| lower.contains(needle))
}

pub fn request_too_large(message: &str) -> bool {
    const SIZE: &str = r"the (?:request|message) size \([0-9]+ bytes\) exceeds [0-9.]+ ?MB limit\.?";
    const ENVELOPE: &str = r#"\[?\{[^{}]*"error":\{[^{}]*"message":""#;
    static TOO_LARGE: LazyLock<Regex> = LazyLock::new(|| regex(&format!(r#"(?i)^400 (?:{SIZE}\s*$|{ENVELOPE}{SIZE}")"#)));
    TOO_LARGE.is_match(message) && !policy_refusal(message)
}

fn context_window(message: &str) -> bool {
    message.to_lowercase().contains("context window")
}

fn max_tokens_overflow(message: &str) -> bool {
    message.to_lowercase().contains("input length and `max_tokens` exceed context limit")
}

const IMAGE_ERRORS: &[&str] = &[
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
const DOCUMENT_ERRORS: &[&str] = &[
    "could not process pdf",
    "pdf pages",
    "the pdf specified was not valid",
    "the pdf specified is password protected",
    "pdf cannot be empty",
    "does not support pdf input",
    "does not support pdfs",
    "too much media",
];

fn thinking_signature(message: &str) -> bool {
    let lower = message.to_lowercase().replace('`', "");
    if lower.contains("signature in thinking block") || lower.contains("invalid data in redacted_thinking block") {
        return true;
    }
    if lower.contains("thinking.signature") && lower.contains("field required") {
        return true;
    }
    (lower.contains("thinking block") || lower.contains("redacted_thinking")) && (lower.contains("cannot be modified") || lower.contains("invalid signature"))
}

fn thinking_type(message: &str) -> Option<String> {
    static NAMED: LazyLock<Regex> = LazyLock::new(|| regex(r"(?is)thinking\.type[^a-z]{1,8}(enabled|adaptive).*?not supported"));
    static ADAPTIVE: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)\b(adaptive) thinking is not supported"));
    NAMED.captures(message).or_else(|| ADAPTIVE.captures(message)).and_then(|captures| captures.get(1)).map(|kind| kind.as_str().to_lowercase())
}

fn thinking_disabled(message: &str) -> bool {
    static DISABLED: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)thinking\.type\.disabled[^a-z]{0,4}is not supported for this model"));
    static BETWEEN: LazyLock<Regex> = LazyLock::new(|| regex(r"(?is)turn thinking off on this model, send.{0,80}between_tools.{0,80}disabled"));
    DISABLED.is_match(message) || BETWEEN.is_match(message)
}

fn temperature_deprecated(message: &str) -> bool {
    static TEMPERATURE: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)temperature[^a-z]{0,4}is deprecated for this model"));
    TEMPERATURE.is_match(message)
}

fn effort_refused(message: &str) -> bool {
    let lower = message.to_lowercase();
    if lower.contains("effort parameter") && lower.contains("not support") {
        return true;
    }
    lower.contains("output_config") && (lower.contains("extra inputs are not permitted") || lower.contains("requires a model that supports"))
}

fn structured_outputs(message: &str) -> bool {
    message.to_lowercase().contains("output_config.format: extra inputs are not permitted")
}

fn media_budget(message: &str) -> bool {
    message.to_lowercase().contains("too much media")
}

fn media_block(message: &str) -> Option<&'static str> {
    static AT: LazyLock<Regex> = LazyLock::new(|| regex(r"messages[.\[]([0-9]+)[\].]+content[.\[]([0-9]+)[\].]+(?:tool_result[.\[]content[.\[]([0-9]+)[\].]+)?(image|document|pdf)"));
    if let Some(captures) = AT.captures(message) {
        return Some(if &captures[4] == "image" { "image" } else { "document" });
    }
    let lower = message.to_lowercase();
    if IMAGE_ERRORS.iter().any(|needle| lower.contains(needle)) {
        return Some("image");
    }
    DOCUMENT_ERRORS.iter().any(|needle| lower.contains(needle)).then_some("document")
}

fn names_beta(message: &str, beta: &str) -> bool {
    static HEADER: LazyLock<Regex> = LazyLock::new(|| regex(r"anthropic[-_]beta"));
    message.contains(beta) && HEADER.is_match(message)
}

fn mid_conversation_system(message: &str) -> bool {
    static SYSTEM: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)system messages?\b|role .{0,2}system"));
    static PLACED: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)(?:messages\.([0-9]{1,6}): )?(?:role .{0,2}system.{0,2} must (?:precede an|follow a)|use the top-level .{0,2}system.{0,2} parameter for the initial system prompt)"));
    static TEXT_ONLY: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)text-only role .{0,2}system.{0,2} messages require"));
    static VARIANT: LazyLock<Regex> = LazyLock::new(|| regex(r#"(?i)(?:unknown variant .{0,2}system\b.{0,2}, expected|Input should be) [\\'"`]{1,2}(?:user|assistant)\b.{0,2} or [\\'"`]{1,2}(?:user|assistant)\b"#));
    static ROLE: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)role .{0,2}system"));
    if names_beta(message, MID_CONVERSATION_SYSTEM) || PLACED.is_match(message) || TEXT_ONLY.is_match(message) {
        return true;
    }
    if (message.contains("Unexpected role") && message.contains("input message role")) || VARIANT.is_match(message) {
        return true;
    }
    if message.contains("cache_control") && SYSTEM.is_match(message) {
        return true;
    }
    message.contains("not supported") && ROLE.is_match(message)
}

fn cache_control_field(message: &str) -> bool {
    static SYSTEM: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)system messages?\b|role .{0,2}system"));
    static SYSTEM_BLOCK: LazyLock<Regex> = LazyLock::new(|| regex(r"\bsystem\.[0-9]+\."));
    static TTL: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)\bttl\b"));
    if !message.contains("cache_control") || SYSTEM.is_match(message) || message.contains("empty text block") {
        return false;
    }
    if SYSTEM_BLOCK.is_match(message) || message.contains("tool_result") || TTL.is_match(message) {
        return false;
    }
    let lower = message.to_lowercase();
    ["not permitted", "cannot be set", "unknown name", "unknown field", "unrecognized", "additional propert"].iter().any(|needle| lower.contains(needle))
}

pub fn classify(status: u16, message: &str, betas: &[&str]) -> Option<String> {
    if status == 413 {
        return (context_window(message) || prompt_too_long(message)).then(|| "prompt_too_long".into());
    }
    if status != 400 {
        return None;
    }
    let fixed = if mid_conversation_system(message) {
        "mid_conv_system"
    } else if cache_control_field(message) {
        "cache_control_field"
    } else if thinking_signature(message) {
        "thinking_signature"
    } else if thinking_disabled(message) {
        "thinking_disabled_unsupported"
    } else if temperature_deprecated(message) {
        "temperature_unsupported"
    } else if let Some(kind) = thinking_type(message) {
        return Some(format!("thinking_type:{kind}"));
    } else if structured_outputs(message) {
        "structured_outputs_unsupported"
    } else if effort_refused(message) {
        "effort_unsupported"
    } else if media_budget(message) {
        "media_budget"
    } else if let Some(kind) = media_block(message) {
        return Some(if kind == "image" { "image_block" } else { "document_block" }.into());
    } else if prompt_too_long(message) {
        "prompt_too_long"
    } else if max_tokens_overflow(message) {
        "max_tokens_context_overflow"
    } else {
        return betas.iter().map(|beta| beta.trim()).find(|beta| !beta.is_empty() && names_beta(message, beta)).map(|beta| format!("beta_header:{beta}"));
    };
    Some(fixed.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classes_follow_the_reference_order() {
        assert_eq!(classify(413, "prompt is too long: 300000 tokens", &[]).as_deref(), Some("prompt_too_long"));
        assert_eq!(classify(413, "request entity too large", &[]), None);
        assert_eq!(classify(400, "messages.3: role 'system' must precede an assistant turn", &[]).as_deref(), Some("mid_conv_system"));
        assert_eq!(classify(400, "messages.0.content.0.text.cache_control: Extra inputs are not permitted", &[]).as_deref(), Some("cache_control_field"));
        assert_eq!(classify(400, "messages.1.content.0: Invalid `signature` in `thinking` block", &[]).as_deref(), Some("thinking_signature"));
        assert_eq!(classify(400, "thinking.type.disabled is not supported for this model", &[]).as_deref(), Some("thinking_disabled_unsupported"));
        assert_eq!(classify(400, "`temperature` is deprecated for this model", &[]).as_deref(), Some("temperature_unsupported"));
        assert_eq!(classify(400, "thinking.type: 'adaptive' is not supported on this model", &[]).as_deref(), Some("thinking_type:adaptive"));
        assert_eq!(classify(400, "output_config.format: Extra inputs are not permitted", &[]).as_deref(), Some("structured_outputs_unsupported"));
        assert_eq!(classify(400, "This model does not support the effort parameter", &[]).as_deref(), Some("effort_unsupported"));
        assert_eq!(classify(400, "too much media in this request", &[]).as_deref(), Some("media_budget"));
        assert_eq!(classify(400, "messages.2.content.1.image.source: could not process image", &[]).as_deref(), Some("image_block"));
        assert_eq!(classify(400, "The PDF specified was not valid", &[]).as_deref(), Some("document_block"));
        assert_eq!(classify(400, "prompt is too long: 210000 tokens > 200000 maximum", &[]).as_deref(), Some("prompt_too_long"));
        assert_eq!(classify(400, "input length and `max_tokens` exceed context limit: 190000 + 32000 > 200000", &[]).as_deref(), Some("max_tokens_context_overflow"));
        assert_eq!(classify(400, "Unexpected value(s) `fast-mode-2026-02-01` for the `anthropic-beta` header", &["context-1m-2025-08-07", " fast-mode-2026-02-01"]).as_deref(), Some("beta_header:fast-mode-2026-02-01"));
        assert_eq!(classify(400, "something else", &[]), None);
        assert_eq!(classify(500, "prompt is too long", &[]), None);
        assert_eq!(rejected("prompt_too_long"), "capability_rejected: prompt_too_long");
    }

    #[test]
    fn too_long_answers_are_recognised_without_policy_refusals() {
        assert!(input_too_long("400 Input is too long."));
        assert!(input_too_long("400 {\"type\":\"error\",\"error\":{\"message\": \"Input is too long\"}}"));
        assert!(!input_too_long("400 {\"error\":{\"type\":\"policy_blocked\",\"message\":\"Input is too long.\"}}"));
        assert!(request_too_large("400 The request size (40000000 bytes) exceeds 32 MB limit."));
        assert!(request_too_large("400 {\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"the message size (40000000 bytes) exceeds 20.5MB limit\""));
        assert!(!request_too_large("400 The request size (40000000 bytes) exceeds 32 MB limit. dlp_request_denied"));
        assert!(!request_too_large("413 The request size (40000000 bytes) exceeds 32 MB limit."));
    }
}
