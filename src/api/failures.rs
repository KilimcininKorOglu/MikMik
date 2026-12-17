use reqwest::header::HeaderMap;
use serde_json::Value;

use super::ApiNames;

fn html_title(message: &str) -> Option<String> {
    let lower = message.to_ascii_lowercase();
    if !(lower.contains("<!doctype html") || lower.contains("<html")) {
        return None;
    }
    if let (Some(start), Some(end)) = (lower.find("<title>"), lower.find("</title>")) {
        if start + 7 <= end {
            let title = message[start + 7..end].split_whitespace().collect::<Vec<_>>().join(" ");
            if !title.is_empty() {
                return Some(title.replace('`', "'"));
            }
        }
    }
    Some(String::new())
}

fn status_name(status: u16) -> Option<&'static str> {
    Some(match status {
        100 => "Continue",
        101 => "Switching Protocols",
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        304 => "Not Modified",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        402 => "Payment Required",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        406 => "Not Acceptable",
        407 => "Proxy Authentication Required",
        408 => "Request Timeout",
        409 => "Conflict",
        410 => "Gone",
        411 => "Length Required",
        412 => "Precondition Failed",
        413 => "Payload Too Large",
        414 => "URI Too Long",
        415 => "Unsupported Media Type",
        416 => "Range Not Satisfiable",
        417 => "Expectation Failed",
        418 => "I'm a Teapot",
        421 => "Misdirected Request",
        422 => "Unprocessable Entity",
        423 => "Locked",
        424 => "Failed Dependency",
        425 => "Too Early",
        426 => "Upgrade Required",
        428 => "Precondition Required",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        451 => "Unavailable For Legal Reasons",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        505 => "HTTP Version Not Supported",
        506 => "Variant Also Negotiates",
        507 => "Insufficient Storage",
        508 => "Loop Detected",
        509 => "Bandwidth Limit Exceeded",
        510 => "Not Extended",
        511 => "Network Authentication Required",
        _ => return None,
    })
}

pub(crate) fn sdk_message(status: u16, body: &str) -> String {
    let parsed = serde_json::from_str::<Value>(body).ok().filter(|value| !value.is_null());
    let text = match &parsed {
        Some(value) => match value.get("message").filter(|message| !message.is_null() && message.as_str() != Some("")) {
            Some(Value::String(message)) => message.clone(),
            Some(other) => other.to_string(),
            None => value.to_string(),
        },
        None => body.to_string(),
    };
    if status != 0 && !text.is_empty() {
        format!("{status} {text}")
    } else if status != 0 {
        format!("{status} status code (no body)")
    } else if !text.is_empty() {
        text
    } else {
        "(no status code or body)".to_string()
    }
}

pub(super) fn envelope_message(body: &str) -> Option<String> {
    let parsed = serde_json::from_str::<Value>(body).ok()?;
    parsed.as_object()?;
    let usable = |message: Option<&str>| {
        let message = message.filter(|message| !message.is_empty())?;
        let message = match html_title(message) {
            Some(title) => title,
            None => message.to_string(),
        };
        (!message.is_empty()).then_some(message)
    };
    usable(parsed.pointer("/error/message").and_then(Value::as_str)).or_else(|| usable(parsed.get("message").and_then(Value::as_str)))
}

pub(crate) fn summarize(status: u16, body: &str) -> String {
    let message = sdk_message(status, body);
    let line = if message.contains("{\"") {
        envelope_message(body).map(|inner| if status != 0 { format!("{status} {inner}") } else { inner })
    } else {
        None
    };
    let line = line.unwrap_or_else(|| {
        let page = html_title(&message);
        let looks_like_markup = {
            let rest = message.trim_start_matches(|c: char| c.is_ascii_digit()).trim_start_matches(' ');
            rest.trim_start().starts_with('<')
        };
        match page {
            Some(title) if title.is_empty() && looks_like_markup => match status_name(status) {
                _ if status == 0 => "API error (status unknown)".to_string(),
                Some(name) => format!("{status} {name}"),
                None => status.to_string(),
            },
            Some(title) if !title.is_empty() => {
                let digits = status.to_string();
                if status != 0 && !title.split(|c: char| !c.is_ascii_digit()).any(|run| run == digits) {
                    format!("{digits} {title}")
                } else {
                    title
                }
            }
            _ => message.clone(),
        }
    });
    let cleaned: String = line
        .chars()
        .filter(|c| !(c.is_control() && !matches!(c, '\t' | '\n')) && !matches!(c, '\u{2028}' | '\u{2029}'))
        .collect();
    cleaned.trim_end().to_string()
}

pub(crate) fn summarize_message(status: u16, body: &str) -> String {
    let line = summarize(status, body);
    line.strip_prefix(&format!("{status} ")).map(str::to_string).unwrap_or(line)
}

pub(crate) fn local_spend_reset(message: &str, reset: f64) -> Option<String> {
    use chrono::Datelike;
    let at = chrono::DateTime::from_timestamp_millis((reset * 1000.0) as i64).filter(|at| at.timestamp_millis() > 0)?;
    let mut parts: Vec<String> = message.split(" \u{b7} ").map(str::to_string).collect();
    let day = format!("resets {} {}", at.format("%b"), at.day());
    if parts.first().map(String::as_str) != Some("spend limit reached") || parts.get(1) != Some(&day) {
        return None;
    }
    parts[1] = format!("resets {}", crate::quota_state::reset_time(reset, true, true, false)?);
    Some(parts.join(" \u{b7} "))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Edge {
    Origin,
    Cloudflare,
    Other,
}

pub(crate) fn edge_of(headers: &HeaderMap) -> Edge {
    let get = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
    if get("request-id").is_some_and(|id| super::errors::anthropic_request_id(id.trim())) {
        return Edge::Origin;
    }
    let ray = get("cf-ray").is_some_and(|ray| !ray.is_empty());
    let cloudflare = get("server").is_some_and(|server| server.to_ascii_lowercase().contains("cloudflare"));
    if ray || cloudflare { Edge::Cloudflare } else { Edge::Other }
}

pub(crate) struct Failure<'a> {
    pub status: u16,
    pub body: &'a str,
    pub error_type: Option<&'a str>,
    pub edge: Edge,
    pub first_party: bool,
    pub direct: bool,
    pub non_interactive: bool,
    pub remote: bool,
    pub env_key: bool,
    pub saved_login: bool,
    pub single_exchange: bool,
    pub conversation_tokens: u64,
    pub fallback: Option<String>,
}

fn size(bytes: u64) -> String {
    let kb = bytes as f64 / 1024.0;
    if kb < 1.0 {
        return format!("{bytes} bytes");
    }
    let trim = |value: f64| format!("{value:.1}").trim_end_matches(".0").to_string();
    if (kb * 10.0).round() / 10.0 < 1024.0 {
        return format!("{}KB", trim(kb));
    }
    let mb = kb / 1024.0;
    if (mb * 10.0).round() / 10.0 < 1024.0 {
        return format!("{}MB", trim(mb));
    }
    format!("{}GB", trim(mb / 1024.0))
}

const REQUEST_LIMIT: u64 = 33_554_432;
const PDF_LIMIT: u64 = 20_971_520;
const PDF_PAGES: u32 = 100;
const PROMPT_TOO_LONG: &str = "Prompt is too long";

fn accumulated(non_interactive: bool) -> &'static str {
    if non_interactive {
        "Accumulated images and attachments in the conversation pushed the request over the limit. Remove older images or compact the conversation."
    } else {
        "Accumulated images and attachments in the conversation pushed the request over the limit. Run /compact, or double press esc to go back and remove attachments."
    }
}

fn pdf_too_large(non_interactive: bool) -> String {
    let limits = format!("max {PDF_PAGES} pages, {}", size(PDF_LIMIT));
    if non_interactive {
        format!("PDF too large ({limits}). Try reading the file a different way (e.g., extract text with pdftotext).")
    } else {
        format!("PDF too large ({limits}). Double press esc to go back and try again, or use pdftotext to convert to text first.")
    }
}

fn pdf_password(non_interactive: bool) -> &'static str {
    if non_interactive {
        "PDF is password protected. Try using a CLI tool to extract or convert the PDF."
    } else {
        "PDF is password protected. Please double press esc to edit your message and try again."
    }
}

fn pdf_invalid(non_interactive: bool) -> &'static str {
    if non_interactive {
        "The PDF file was not valid. Try converting it to text first (e.g., pdftotext)."
    } else {
        "The PDF file was not valid. Double press esc to go back and try again with a different file."
    }
}

pub(crate) fn image_too_large(non_interactive: bool) -> &'static str {
    if non_interactive {
        "Image was too large. Try resizing the image or using a different approach."
    } else {
        "Image was too large. Double press esc to go back and try again with a smaller image."
    }
}

pub(super) fn media_removed(kind: &str, non_interactive: bool) -> String {
    let what = if kind == "document" { "a document" } else { "an image" };
    let advice = if non_interactive {
        "Re-read the file with a different approach if you still need it."
    } else {
        "Double press esc to edit your message, or re-read the file if you still need it."
    };
    format!("API Error: {what} in the conversation could not be processed and was removed. {advice}")
}

pub(super) const PDF_UNSUPPORTED: &str = "API Error: this model does not accept PDF documents, so a PDF in the conversation was removed. Ask Claude to read specific pages of the file instead (they are sent as images), or switch to a model that reads PDFs.";

fn names(text: &str, needle: &str) -> bool {
    let mut from = 0;
    while let Some(at) = text[from..].find(needle) {
        let end = from + at + needle.len();
        match text[end..].chars().next() {
            None => return true,
            Some(next) if !(next.is_ascii_alphanumeric() || matches!(next, '_' | ':' | '.' | '-')) => return true,
            _ => from += at + 1,
        }
    }
    false
}

const IMAGE_SHAPES: [&str; 10] = [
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
const DOCUMENT_SHAPES: [&str; 7] = [
    "could not process pdf",
    "pdf pages",
    "the pdf specified was not valid",
    "the pdf specified is password protected",
    "pdf cannot be empty",
    "does not support pdf input",
    "does not support pdfs",
];

pub(crate) fn is_media_error(message: &str) -> bool {
    media_kind(message).is_some()
}

pub(super) fn media_kind(message: &str) -> Option<&'static str> {
    if names(message, "image_block") {
        return Some("image");
    }
    if names(message, "document_block") || names(message, "media_budget") {
        return Some("document");
    }
    static PATH: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"messages[.\[](\d+)[\].]+content[.\[](\d+)[\].]+(?:tool_result[.\[]content[.\[](\d+)[\].]+)?(image|document|pdf)").unwrap()
    });
    let path = &*PATH;
    if let Some(found) = path.captures(message) {
        return Some(if &found[4] == "image" { "image" } else { "document" });
    }
    let lower = message.to_lowercase();
    if IMAGE_SHAPES.iter().any(|shape| lower.contains(shape)) {
        return Some("image");
    }
    if DOCUMENT_SHAPES.iter().any(|shape| lower.contains(shape)) || lower.contains("too much media") {
        return Some("document");
    }
    None
}

fn prompt_sizes(message: &str) -> Option<(u64, u64)> {
    static PATTERN: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(?is)prompt is too long.*?(\d+)\s*tokens?\s*>\s*(\d+)").unwrap());
    let pattern = &*PATTERN;
    let found = pattern.captures(message)?;
    Some((found[1].parse().ok()?, found[2].parse().ok()?))
}

fn prompt_too_long(failure: &Failure, sdk: &str, provider_overflow: bool) -> String {
    let Some((actual, limit)) = prompt_sizes(sdk) else {
        if provider_overflow {
            let detail = sdk.find('{').and_then(|start| envelope_message(&sdk[start..]))
                .unwrap_or_else(|| html_title(sdk).unwrap_or_else(|| sdk.to_string()));
            if !detail.is_empty() {
                let (line, more) = detail.split_once('\n').map_or((detail.as_str(), false), |(head, _)| (head, true));
                let clipped = bun_width::width(line) > if more { 299 } else { 300 };
                let line = if clipped {
                    let mut width = 0;
                    let mut end = 0;
                    for cluster in bun_width::graphemes::graphemes(line) {
                        width += bun_width::width(cluster);
                        if width > 299 {
                            break;
                        }
                        end += cluster.len();
                    }
                    &line[..end]
                } else {
                    line
                };
                let suffix = if more || clipped { "\u{2026}" } else { "" };
                return format!("{PROMPT_TOO_LONG} \u{b7} the provider said: {line}{suffix}");
            }
        }
        return format!("{PROMPT_TOO_LONG} \u{b7} this conversation is a single exchange and cannot be compacted \u{2014} the request size comes mostly from system prompt, tool definitions, or attachments.");
    };
    if failure.conversation_tokens as f64 >= actual as f64 * 0.8 {
        return format!(
            "{PROMPT_TOO_LONG} \u{b7} the request is ~{actual} tokens (limit {limit}) and this conversation's own content is most of it. A single-exchange conversation cannot be compacted; start with less content (smaller files or pasted text)."
        );
    }
    format!(
        "{PROMPT_TOO_LONG} \u{b7} the request is ~{actual} tokens (limit {limit}) but this conversation is only ~{} tokens \u{2014} the rest is system prompt, tool definitions, and attachment content. A single-exchange conversation cannot be compacted; reduce attached files/tools or start with less context.",
        failure.conversation_tokens
    )
}

fn prompt_overflow(lower: &str) -> bool {
    lower.contains("prompt is too long")
        || lower.contains("input is too long for requested model")
        || lower.contains("input length and `max_tokens` exceed context limit")
}

pub(super) fn provider_context_overflow(lower: &str, error_type: Option<&str>) -> bool {
    const PHRASES: &[&str] = &[
        "maximum context length", "context_length_exceeded", "exceeds the context window",
        "contextwindowexceedederror", "longer than the maximum model length",
        "longer than the model's context length", "exceeds the available context size",
        "exceeds the maximum number of tokens allowed", "exceeded model token limit",
        "input token length too long", "input tokens exceed the configured limit",
        "maximum context limit", "maximum prompt length", "prompt exceeds max length",
        "tokens in request more than max tokens allowed", "range of input length should be",
        "context window exceeds limit", "but model only supports up to",
        "reduce the length of the messages", "`inputs` tokens + `max_new_tokens` must be",
        "context exceeds your deployment",
    ];
    !prompt_overflow(lower)
        && !matches!(error_type, Some("policy_blocked" | "dlp_request_denied"))
        && !names(lower, "prompt_too_long")
        && !names(lower, "max_tokens_context_overflow")
        && ![
            "policy_blocked", "dlp_request_denied", "string too long. expected a string with maximum length",
            "expected maxlength", "output blocked by content filtering policy",
        ].iter().any(|exclusion| lower.contains(exclusion))
        && PHRASES.iter().any(|phrase| lower.contains(phrase))
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Override {
    pub text: String,
    pub kind: &'static str,
    pub names: ApiNames,
}

impl Override {
    fn new(text: impl Into<String>, kind: &'static str) -> Self {
        Override { text: text.into(), kind, names: ApiNames::default() }
    }

    fn named(mut self, name: &str) -> Self {
        self.names = ApiNames::named(name);
        self
    }

    fn with_params(mut self, params: Value) -> Self {
        self.names.params = Some(params);
        self
    }
}

fn media_removed_names(kind: &str, message: &str, unsupported: bool) -> ApiNames {
    let budget = message.to_lowercase().contains("too much media") || names(message, "media_budget");
    let params = if budget {
        serde_json::json!({ "media_reason": "media_budget" })
    } else {
        serde_json::json!({ "media": kind, "media_reason": if unsupported { "unsupported_by_model" } else { "unprocessable" } })
    };
    ApiNames::named("media_removed").with_params(params)
}

pub(crate) fn override_text(failure: &Failure) -> Option<Override> {
    let sdk = sdk_message(failure.status, failure.body);
    let lower = sdk.to_lowercase();
    let quiet = failure.non_interactive;
    let invalid = "invalid_request";
    let status = failure.status;
    if matches!(status, 400 | 413 | 422) {
        let provider_overflow = provider_context_overflow(&lower, failure.error_type);
        if (prompt_overflow(&lower) && !lower.contains("policy_blocked")) || provider_overflow {
            let text = if failure.single_exchange { prompt_too_long(failure, &sdk, provider_overflow) } else { PROMPT_TOO_LONG.to_string() };
            let over = Override::new(text, invalid);
            let sized = lower.contains("request_too_large") || media_kind(&sdk).is_some();
            return Some(if matches!(status, 400 | 413) && !sized && !failure.single_exchange { over.named("prompt_too_long") } else { over });
        }
    }
    if status == 400 || !(500..600).contains(&status) && status != 429 && status != 401 && status != 403 {
        static PDF_PAGES: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"maximum of \d+ PDF pages").unwrap());
        let pdf_pages = &*PDF_PAGES;
        if pdf_pages.is_match(&sdk) {
            return Some(Override::new(pdf_too_large(quiet), invalid).named("pdf_too_large"));
        }
        if sdk.contains("The PDF specified is password protected") {
            return Some(Override::new(pdf_password(quiet), invalid).named("pdf_password_protected"));
        }
        if sdk.contains("The PDF specified was not valid") {
            return Some(Override::new(pdf_invalid(quiet), invalid));
        }
    }
    if status == 400 {
        if sdk.contains("image exceeds") && sdk.contains("maximum") {
            return Some(Override::new(image_too_large(quiet), invalid));
        }
        if sdk.contains("image dimensions exceed") && sdk.contains("many-image") {
            static PIXELS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"many-image requests: (\d+) pixels").unwrap());
            let pixels = PIXELS.captures(&sdk).map(|found| found[1].to_string());
            let line = format!(
                "An image in the conversation exceeds the dimension limit for many-image requests{}.",
                pixels.map(|pixels| format!(" ({pixels}px)")).unwrap_or_default()
            );
            let compact = !quiet && crate::runtime_env::var("DISABLE_COMPACT").ok().is_none_or(|value| value.trim().is_empty());
            return Some(Override::new(
                if compact {
                    format!("{line} Run /compact to remove old images from context, or start a new session.")
                } else {
                    format!("{line} Start a new session with fewer images.")
                },
                invalid,
            ));
        }
        if let Some(kind) = media_kind(&sdk) {
            let unsupported = kind == "document" && (lower.contains("does not support pdf input") || lower.contains("does not support pdfs"));
            let text = if unsupported { PDF_UNSUPPORTED.to_string() } else { media_removed(kind, quiet) };
            let media_names = media_removed_names(kind, &sdk, unsupported);
            return Some(Override { text, kind: invalid, names: media_names });
        }
    }
    if status == 413 {
        let mut text = format!("Request too large (max {}). {}", size(REQUEST_LIMIT), accumulated(quiet));
        let mut name = "request_too_large";
        if lower.contains("context window") || names(&lower, "prompt_too_long") {
            text = PROMPT_TOO_LONG.to_string();
            name = "prompt_too_long";
        }
        return Some(Override::new(text, invalid).named(name));
    }
    if status == 400 {
        static SIZE_EXCEEDED: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(r"(?i)^400 (?:the (?:request|message) size \(\d+ bytes\) exceeds [\d.]+ ?MB limit\.?\s*$)").unwrap()
        });
        let size_exceeded = &*SIZE_EXCEEDED;
        if size_exceeded.is_match(&sdk) {
            return Some(Override::new(format!("Request too large. {}", accumulated(quiet)), invalid).named("request_too_large"));
        }
        let rewind = if quiet { "" } else { " Run /rewind to recover the conversation." };
        if sdk.contains("`tool_use` ids were found without `tool_result` blocks immediately after") {
            return Some(Override::new(format!("API Error: 400 due to tool use concurrency issues.{rewind}"), invalid).named("tool_history_mismatch"));
        }
        if sdk.contains("unexpected `tool_use_id` found in `tool_result`") {
            return Some(Override::new(format!("API Error: 400 orphaned tool_result in conversation history.{rewind}"), invalid).named("tool_history_mismatch"));
        }
        if sdk.contains("`tool_use` ids must be unique") {
            return Some(Override::new(format!("API Error: 400 duplicate tool_use ID in conversation history.{rewind}"), invalid).named("tool_history_mismatch"));
        }
    }
    if lower.contains("credit balance is too low") {
        if let (Some(tried), true) = (failure.fallback.as_deref(), failure.first_party) {
            let text = if failure.non_interactive {
                format!("Failed to authenticate: your claude.ai login expired. Claude Code tried {tried} instead, but it doesn't have enough credit. Run `claude auth login` to sign in again, or add funds: {BILLING_URL}")
            } else {
                format!("Login expired \u{b7} Claude Code tried {tried} instead, but it doesn't have enough credit \u{b7} Or add funds: {BILLING_URL}")
            };
            return Some(Override::new(text, "authentication_failed"));
        }
        return Some(Override::new("Credit balance is too low", "billing_error"));
    }
    if status == 400 && lower.contains("organization has been disabled") && failure.env_key {
        let inner = envelope_message(failure.body).unwrap_or_else(|| sdk.clone());
        static REFERENCE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"(?:\(Reference: [^)]*\))$").unwrap());
        let reference = REFERENCE.find(inner.lines().next().unwrap_or("")).map(|found| found.as_str().to_string());
        let line = if failure.saved_login {
            "Your ANTHROPIC_API_KEY belongs to a disabled organization \u{b7} Unset the environment variable to use your subscription instead"
        } else {
            "Your ANTHROPIC_API_KEY belongs to a disabled organization \u{b7} Update or unset the environment variable"
        };
        return Some(Override::new(reference.map_or_else(|| line.to_string(), |reference| format!("{line} {reference}")), invalid).named("org_disabled_credential"));
    }
    if status == 403 && lower.contains("api key authentication is disabled") && failure.env_key {
        let line = if failure.saved_login {
            "Your organization has disabled API key authentication \u{b7} Unset ANTHROPIC_API_KEY to use your claude.ai account instead"
        } else {
            "Your organization has disabled API key authentication \u{b7} Unset ANTHROPIC_API_KEY and run /login to sign in with your claude.ai account"
        };
        return Some(Override::new(line, invalid).named("api_key_auth_disabled"));
    }
    let body_typed = serde_json::from_str::<Value>(failure.body).ok().is_some_and(|value| value.get("type").is_some());
    if status == 403
        && failure.first_party
        && !failure.remote
        && failure.error_type == Some("forbidden")
        && !body_typed
        && failure.edge == Edge::Cloudflare
    {
        return Some(Override::new(EDGE_BLOCKED, invalid).named("network_edge_blocked"));
    }
    login_refusal(status, failure.body, failure.first_party && !quiet && !failure.remote, failure.direct)
}

pub(super) fn login_refusal(status: u16, body: &str, would_prompt: bool, direct: bool) -> Option<Override> {
    if !matches!(status, 401 | 403) || !would_prompt && !(direct && status == 403) {
        return None;
    }
    let parsed = serde_json::from_str::<Value>(body).ok();
    // A permission refusal is not an authentication failure, even in print
    // mode or through a custom Messages endpoint. Provider lanes have their
    // own credential advice.
    if !would_prompt && parsed.as_ref().and_then(|v| v.pointer("/error/type")).and_then(Value::as_str) != Some("permission_error") {
        return None;
    }
    if let Some(message) = super::error_class::verification_message(status, parsed.as_ref()) {
        return Some(Override::new(format!("API Error: {}", message.trim()), "verification_required"));
    }
    refusal_precludes_login(status, parsed.as_ref(), body)
        .then(|| Override::new(format!("API Error: {}", summarize(status, body)), "authentication_failed"))
}

pub(crate) fn sign_in_cannot_help(body: &str) -> bool {
    let parsed = serde_json::from_str::<Value>(body).ok();
    refusal_precludes_login(401, parsed.as_ref(), body)
}

fn refusal_precludes_login(status: u16, parsed: Option<&Value>, body: &str) -> bool {
    let error = parsed.map(|value| value.get("error").unwrap_or(value));
    let field = |pointer: &str| error.and_then(|error| error.pointer(pointer)).and_then(Value::as_str);
    let code = field("/details/error_code").filter(|code| !code.is_empty());
    let kind = field("/type");
    let scope_unmet = || field("/message").unwrap_or(body).to_ascii_lowercase().contains("oauth token does not meet scope requirement");
    if status == 403 {
        if kind == Some("oauth_scope_insufficient") || code == Some("oauth_scope_insufficient") || scope_unmet() {
            return false;
        }
        return matches!(kind, Some("permission_error" | "ip_not_in_allowed_range" | "account_needs_verification" | "verification_required"))
            || matches!(code, Some("ip_not_in_allowed_range" | "account_needs_verification" | "verification_required"));
    }
    let named = |name| matches!(name, Some("ip_not_in_allowed_range" | "oauth_scope_insufficient" | "account_needs_verification" | "verification_required"));
    named(code) || named(kind) || scope_unmet()
}

const BILLING_URL: &str = "https://platform.claude.com/settings/billing";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Provider {
    Bedrock,
    AnthropicAws,
    Mantle,
    Vertex,
    GoogleCloud,
    Foundry,
    Gateway,
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ProviderContext<'a> {
    pub auth_skipped: bool,
    pub refresh_command: Option<&'a str>,
    pub host_managed: bool,
    pub non_interactive: bool,
}

const HOST_MANAGED: &str = " \u{b7} credentials are managed by this environment \u{2014} retry, or contact your administrator";

pub(crate) fn provider_auth_failure(provider: Provider, status: u16, line: &str, picker: Option<&str>, context: ProviderContext) -> Option<Override> {
    if !matches!(status, 401 | 403) {
        return None;
    }
    let (text, provider_name, remedy) = match provider {
        Provider::Bedrock | Provider::AnthropicAws | Provider::Mantle => {
            let expired = status == 401 && matches!(provider, Provider::AnthropicAws | Provider::Mantle);
            let model_access = provider == Provider::Bedrock && (line.to_lowercase().contains("model id") || access_verdict("bedrock", status, line, None) == Verdict::Refused);
            let title = if expired { "AWS credentials expired or invalid" } else { "AWS authentication failed" };
            let (remedy_text, remedy) = if model_access {
                (
                    format!(
                        " \u{b7} enable this model for your account and region in the Amazon Bedrock console{}",
                        picker.map(|picker| format!(", or run {picker} to pick another model")).unwrap_or_default()
                    ),
                    "model_access",
                )
            } else if context.host_managed {
                (HOST_MANAGED.to_string(), "host_managed")
            } else if let Some(command) = context.refresh_command {
                (
                    if context.non_interactive {
                        format!(" \u{b7} run `{command}` and retry")
                    } else {
                        format!(" \u{b7} run /login and select \"Claude Platform on AWS \u{b7} refresh credentials\", or run `{command}` in another terminal")
                    },
                    "refresh_command",
                )
            } else {
                (" \u{b7} refresh your AWS credentials (SSO sign-in, access keys, API key or proxy token) and retry".to_string(), "refresh_credentials")
            };
            let check = if expired || model_access { "" } else { " \u{b7} if credentials are current, check AWS permissions and model access" };
            let name = match provider {
                Provider::Bedrock => "bedrock",
                Provider::AnthropicAws => "anthropicAws",
                _ => "mantle",
            };
            (format!("{title}{remedy_text}{check} \u{b7} API Error: {line}"), name, remedy)
        }
        Provider::Vertex | Provider::GoogleCloud => {
            let title = if status == 401 { "Google Cloud credentials expired or invalid" } else { "Google Cloud authentication failed" };
            let signs_in = !context.auth_skipped && !context.host_managed;
            let (remedy_text, remedy) = if let Some(command) = context.refresh_command.filter(|_| signs_in) {
                (format!(" \u{b7} run `{command}` and retry"), "refresh_command")
            } else if signs_in {
                (" \u{b7} refresh your Google Cloud credentials (application default sign-in, or the key file in GOOGLE_APPLICATION_CREDENTIALS) and retry".to_string(), "adc")
            } else if context.host_managed {
                (HOST_MANAGED.to_string(), "host_managed")
            } else {
                (" \u{b7} refresh the gateway token provided via ANTHROPIC_AUTH_TOKEN/ANTHROPIC_CUSTOM_HEADERS and retry".to_string(), "gateway_token")
            };
            let check = match (status, provider) {
                (401, _) => "",
                (_, Provider::Vertex) => " \u{b7} if credentials are current, check GCP IAM permissions and Vertex AI model access",
                _ => " \u{b7} if credentials are current, check GCP IAM permissions and workspace access",
            };
            let name = if provider == Provider::Vertex { "vertex" } else { "anthropicGoogleCloud" };
            (format!("{title}{remedy_text}{check} \u{b7} API Error: {line}"), name, remedy)
        }
        Provider::Foundry => {
            let (remedy_text, remedy) = if context.host_managed {
                (HOST_MANAGED, "host_managed")
            } else {
                (" \u{b7} refresh your Foundry credential (ANTHROPIC_FOUNDRY_AUTH_TOKEN, ANTHROPIC_FOUNDRY_API_KEY, Azure sign-in for Entra, or your proxy token) and retry", "refresh_credentials")
            };
            (
                format!("Microsoft Foundry authentication failed{remedy_text} \u{b7} if credentials are current, check access to the Foundry resource \u{b7} API Error: {line}"),
                "foundry",
                remedy,
            )
        }
        // Only a refusal is the gateway's own; a 401 reads as any failed sign-in.
        Provider::Gateway if status == 403 => {
            return Some(Override::new(
                format!("Gateway refused the request \u{b7} signing in again won't change this \u{2014} check with your gateway administrator \u{b7} API Error: {line}"),
                "authentication_failed",
            ));
        }
        Provider::Gateway => return None,
    };
    Some(
        Override::new(text, "authentication_failed")
            .named("provider_credentials")
            .with_params(serde_json::json!({ "provider": provider_name, "remedy": remedy })),
    )
}

pub(crate) struct BedrockContext<'a> {
    pub wire: &'a dyn Fn(&str) -> String,
    pub session_model: Option<&'a str>,
    pub main_thread: bool,
    pub stepped_from_session: bool,
    pub profiles: Option<&'a [String]>,
    pub region_prefix: &'a str,
    pub suggestion: Option<String>,
}

pub(crate) fn bedrock_model_failure(status: u16, line: &str, model: &str, picker: Option<&str>, context: &BedrockContext<'_>) -> Option<Override> {
    let refused = access_verdict("bedrock", status, line, None) == Verdict::Refused;
    if !line.to_lowercase().contains("model id") && !refused {
        return None;
    }
    let api_error = |name: &str| format!("API Error ({name}): {}.", line.trim_end_matches(['.', '!', '?', '\u{2026}']));
    let switch = |target: Option<&str>| match (target, picker) {
        (Some(target), Some(picker)) => format!(" Try {picker} to switch to {target}."),
        (Some(target), None) => format!(" Try switching to {target}."),
        (None, Some(picker)) => format!(" Run {picker} to pick a different model."),
        (None, None) => String::new(),
    };
    let mut named = model.to_string();
    if status == 400 && refused {
        let failed = match context.session_model {
            Some(session) if context.main_thread && context.stepped_from_session => session,
            _ => model,
        };
        let id = (context.wire)(failed);
        if let Some(found) = unconfirmed_profile(&id, context.profiles, context.region_prefix) {
            let listed = context.suggestion.as_deref()
                .filter(|suggestion| context.profiles.is_some_and(|ids| ids.iter().any(|known| known == without_tag(suggestion))));
            let mut choose = switch(listed);
            if choose.is_empty() {
                choose = " Choose a different model.".to_string();
            }
            let session_failed = context.session_model.map_or(true, |session| (context.wire)(session) == id);
            let text = format!("{} {}", api_error(&id), unconfirmed_profile_text(&found, &id, failed, &choose, picker, session_failed, context.profiles.is_none()));
            return Some(Override::new(text, "model_not_found"));
        }
        let wire = (context.wire)(model);
        if !wire.starts_with("arn:") {
            named = wire;
        }
    }
    Some(Override::new(format!("{}{}", api_error(&named), switch(context.suggestion.as_deref())), "model_not_found"))
}

fn without_tag(model: &str) -> &str {
    let lower = model.to_ascii_lowercase();
    ["[1m]", "[2m]"].into_iter().find(|tag| lower.ends_with(tag)).map_or(model, |tag| &model[..model.len() - tag.len()])
}

#[derive(Debug, PartialEq, Eq)]
enum Unconfirmed {
    Prefix(&'static str),
    ListedAs(String),
    NotListed,
}

fn unconfirmed_profile(id: &str, profiles: Option<&[String]>, region_prefix: &str) -> Option<Unconfirmed> {
    let prefix = crate::model::served::bedrock_profile_prefix(id)?;
    if id.starts_with("arn:") || profiles.is_some_and(|ids| ids.iter().any(|known| known == id)) {
        return None;
    }
    if let Some(ids) = profiles.filter(|ids| !ids.is_empty()) {
        static VERSION: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"-v\d+(:\d+)?$").unwrap());
        let needle = VERSION.replace(&id[prefix.len() + 1..], "");
        return Some(match super::bedrock_profiles::listed(ids, &needle, Some(region_prefix)) {
            Some(listed) => Unconfirmed::ListedAs(listed.to_string()),
            None => Unconfirmed::NotListed,
        });
    }
    (prefix != "us").then_some(Unconfirmed::Prefix(prefix))
}

fn unconfirmed_profile_text(found: &Unconfirmed, id: &str, failed: &str, choose: &str, picker: Option<&str>, session_failed: bool, unsettled: bool) -> String {
    let suffix = &failed[without_tag(failed).len()..];
    let set = |id: String| match (session_failed, picker) {
        (false, _) => format!("put {id} wherever this model is set"),
        (true, Some(picker)) => format!("run {picker} {id}"),
        (true, None) => format!("set the model to {id}"),
    };
    let prefix = match found {
        Unconfirmed::ListedAs(listed) => {
            return format!("Your Bedrock inference profiles list this model as {listed}{suffix}. To use it, {}.", set(format!("{listed}{suffix}")));
        }
        Unconfirmed::NotListed => {
            return format!(
                "Your Bedrock inference profiles for this region don't include this model.{}",
                if session_failed { choose } else { " Choose a different model." }
            );
        }
        Unconfirmed::Prefix(prefix) => *prefix,
    };
    let regional = prefix != "global" && prefix != "us-gov";
    let env_set = |name: &str| crate::runtime_env::var(name).is_ok_and(|value| !value.is_empty());
    let global = if regional {
        let via_env = session_failed && crate::runtime_env::var("ANTHROPIC_BEDROCK_REGION_PREFIX").as_deref() != Ok("global");
        format!(
            " If it has global.* profiles, {}{}.",
            set(crate::model::served::with_bedrock_profile_prefix(id, "global") + suffix),
            if via_env {
                ", or set ANTHROPIC_BEDROCK_REGION_PREFIX=global and start a new session (this skips IDs you set yourself, including with /model)"
            } else {
                ""
            }
        )
    } else {
        String::new()
    };
    let checkable = unsettled
        && !env_set("ANTHROPIC_BEDROCK_BASE_URL")
        && !env_set("AWS_ENDPOINT_URL")
        && !env_set("AWS_ENDPOINT_URL_BEDROCK_RUNTIME")
        && crate::config::env_flag("CLAUDE_CODE_SKIP_BEDROCK_AUTH") != Some(true);
    let allow = if checkable {
        format!(" {} bedrock:ListInferenceProfiles so a new session can check this ID.", if regional { "Otherwise allow" } else { "Allow" })
    } else {
        String::new()
    };
    let tail = if session_failed {
        choose.to_string()
    } else {
        format!(" {} a different model.", if global.is_empty() && allow.is_empty() { "Choose" } else { "Or choose" })
    };
    format!("Claude Code couldn't confirm that your account has this {prefix}.* profile.{global}{allow}{tail}")
}

pub(crate) fn suggested_replacement(model: &str, id_for: &dyn Fn(&crate::model_catalog::Entry) -> String, retired: &dyn Fn(&str) -> bool) -> Option<String> {
    use crate::model_catalog::{Entry, ENTRIES};
    const RANKS: [&str; 3] = ["fable", "opus", "sonnet"];
    let rank = |family: &str| RANKS.iter().position(|known| *known == family).unwrap_or(RANKS.len());
    let version = |entry: &Entry| -> Vec<i64> {
        let rest = entry.id.strip_prefix("claude-").unwrap_or(entry.id).replacen(entry.family, "", 1);
        rest.trim_matches('-').split('-').map(|part| part.parse().unwrap_or(-1)).collect()
    };
    let mut ordered: Vec<&Entry> = ENTRIES.iter().filter(|entry| entry.fallback_3p.is_some()).collect();
    ordered.sort_by(|a, b| {
        rank(a.family).cmp(&rank(b.family)).then_with(|| a.family.cmp(b.family)).then_with(|| {
            let (a, b) = (version(a), version(b));
            (0..a.len().max(b.len()))
                .map(|index| b.get(index).copied().unwrap_or(-1).cmp(&a.get(index).copied().unwrap_or(-1)))
                .find(|order| order.is_ne())
                .unwrap_or(std::cmp::Ordering::Equal)
        })
    });
    // `alt`: a needle ending in a version digit must not run on into a
    // three-digit date.
    let spells = |text: &str, needle: &str| {
        let versioned = needle.as_bytes().last().is_some_and(u8::is_ascii_digit) && needle.len() >= 2 && matches!(needle.as_bytes()[needle.len() - 2], b'-' | b'_');
        text.match_indices(needle).any(|(at, _)| {
            let rest = text[at + needle.len()..].as_bytes();
            !versioned || !(rest.len() >= 3 && rest[..3].iter().all(u8::is_ascii_digit))
        })
    };
    let lower = model.to_lowercase();
    let found = ordered.into_iter().find(|entry| {
        let needle = entry.id.strip_prefix("claude-").unwrap_or(entry.id);
        spells(&lower, needle) || spells(&lower, &needle.replace('-', "_"))
    })?;
    let fallback = crate::model_catalog::by_id(found.fallback_3p?);
    if found.family == "fable" && fallback.is_some_and(|entry| entry.family == "opus") {
        if let Ok(opus) = crate::runtime_env::var("ANTHROPIC_DEFAULT_OPUS_MODEL") {
            return Some(opus);
        }
        return fallback.map(id_for);
    }
    fallback.map(id_for).filter(|id| !retired(id))
}

pub(crate) fn bedrock_region_prefix(region: &str) -> String {
    if region.starts_with("us-gov-") {
        return "us-gov".to_string();
    }
    crate::runtime_env::var("ANTHROPIC_BEDROCK_REGION_PREFIX").unwrap_or_else(|_| {
        match () {
            _ if region.starts_with("us-") => "us",
            _ if region.starts_with("eu-") => "eu",
            _ if region.starts_with("ap-") => "apac",
            _ => "global",
        }
        .to_string()
    })
}

pub(crate) fn bedrock_catalog_id(entry: &crate::model_catalog::Entry, profiles: Option<&[String]>, region_prefix: &str) -> String {
    let overridden = crate::config::merged_setting("modelOverrides")
        .and_then(|overrides| overrides.get(entry.first_party).and_then(Value::as_str).filter(|id| !id.is_empty()).map(str::to_string));
    if let Some(id) = overridden {
        return id;
    }
    let listed = profiles.filter(|ids| !ids.is_empty()).and_then(|ids| super::bedrock_profiles::listed(ids, entry.first_party, Some(region_prefix)));
    match (listed, entry.bedrock) {
        (Some(listed), _) => listed.to_string(),
        (None, Some(bedrock)) => crate::model::served::with_bedrock_profile_prefix(bedrock, region_prefix),
        (None, None) => entry.first_party.to_string(),
    }
}

pub(crate) fn retired_id(id: &str) -> bool {
    crate::model::deprecation(id).is_some_and(|deprecation| deprecation.remapped_to.is_some() || deprecation.past)
}

const EDGE_BLOCKED: &str = "API Error: Request blocked before it reached Anthropic's API (HTTP 403) \u{b7} the network this request came from isn't allowed: usually an unsupported region, or a VPN, proxy or hosting network \u{b7} signing in again won't change this \u{b7} check your VPN or network and retry \u{b7} supported regions: https://anthropic.com/supported-countries";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    Credential,
    Outdated,
    Refused,
    Denied,
    Unknown,
}

const AWS_CREDENTIAL_ERRORS: [&str; 6] = [
    "UnrecognizedClientException",
    "ExpiredTokenException",
    "InvalidSignatureException",
    "RequestTimeTooSkewed",
    "TokenRefreshRequired",
    "CredentialsProviderError",
];

fn aws_credential_failure(error_type: Option<&str>, message: &str) -> bool {
    static CREDENTIAL: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)ExpiredToken|InvalidSignature|SignatureDoesNotMatch|UnrecognizedClient|InvalidClientTokenId|security token.*(invalid|expired)|signature we calculated does not match|Bearer Token has expired|Authentication failed.*API Key|Missing required parameters in the API Key").unwrap()
    });
    let text = format!("{} {message}", error_type.unwrap_or(""));
    CREDENTIAL.is_match(&text)
}

pub(crate) fn access_verdict(provider: &str, status: u16, message: &str, error_type: Option<&str>) -> Verdict {
    let credential = aws_credential_failure(error_type, message)
        || AWS_CREDENTIAL_ERRORS.iter().any(|name| message.contains(name) || error_type.is_some_and(|kind| kind.contains(name)));
    if matches!(provider, "bedrock" | "mantle") && credential {
        return Verdict::Credential;
    }
    if status == 401 {
        return Verdict::Credential;
    }
    let lower = message.to_lowercase();
    if status == 400 && crate::thinking::needs_newer_version(message) {
        return Verdict::Outdated;
    }
    match provider {
        "bedrock" => {
            static UNAVAILABLE: std::sync::LazyLock<regex::Regex> =
                std::sync::LazyLock::new(|| regex::Regex::new(r"\banthropic\.\S+ is not available for this account").unwrap());
            let unavailable = UNAVAILABLE.is_match(&lower);
            if status == 403
                && (lower.contains("you don't have access to the model with the specified model id")
                    || unavailable
                    || lower.contains("marketplace subscription for this model cannot be completed"))
            {
                return Verdict::Refused;
            }
            if status == 400 && lower.contains("the provided model identifier is invalid") && !lower.contains("on-demand throughput") {
                return Verdict::Refused;
            }
            static NOT_AUTHORIZED: std::sync::LazyLock<regex::Regex> =
                std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)is not authorized to perform: bedrock:InvokeModel").unwrap());
            if status == 403 && NOT_AUTHORIZED.is_match(message) {
                return Verdict::Denied;
            }
            Verdict::Unknown
        }
        "vertex" => {
            if status == 404 && lower.contains("publisher model") && lower.contains("not found") {
                return Verdict::Refused;
            }
            if status == 400
                && lower.contains("failed_precondition")
                && (lower.contains("publisher model") && lower.contains("is not servable in region")
                    || lower.contains("model does not serve requests restricted by vpcsc"))
            {
                return Verdict::Refused;
            }
            Verdict::Unknown
        }
        "foundry" if status == 404 && foundry_deployment_missing(message) => Verdict::Refused,
        _ => Verdict::Unknown,
    }
}

fn foundry_deployment_missing(body_or_message: &str) -> bool {
    let json = body_or_message.find('{').map_or(body_or_message, |at| &body_or_message[at..]);
    serde_json::from_str::<Value>(json)
        .ok()
        .and_then(|value| value.get("error").and_then(|error| error.get("code")).and_then(Value::as_str).map(|code| code == "DeploymentNotFound"))
        .unwrap_or(false)
}

pub(crate) fn access_refusal_is_final(provider: &str, status: u16, message: &str) -> bool {
    matches!(access_verdict(provider, status, message, None), Verdict::Refused | Verdict::Denied)
}

const CONNECTION_CODES: [&str; 18] = [
    "ECONNREFUSED", "ConnectionRefused", "ENOTFOUND", "EAI_AGAIN", "ENETUNREACH", "ENETDOWN", "EHOSTUNREACH", "EHOSTDOWN",
    "FailedToOpenSocket", "ERR_PROXY_TUNNEL", "ECONNRESET", "EPIPE", "ConnectionClosed", "ERR_SOCKET_CLOSED", "UND_ERR_SOCKET",
    "Malformed_HTTP_Response", "ETIMEDOUT", "ECONNABORTED",
];

/// The typed kind of a TLS failure's API error (2.1.337 @338503999
/// [337-flow]): the untrusted-authority codes, a failed certificate signature,
/// then any other certificate code; a handshake failure has none.
pub(crate) fn tls_failure_names(code: Option<&str>) -> ApiNames {
    match code {
        Some(
            "UNABLE_TO_VERIFY_LEAF_SIGNATURE"
            | "UNABLE_TO_GET_ISSUER_CERT"
            | "UNABLE_TO_GET_ISSUER_CERT_LOCALLY"
            | "DEPTH_ZERO_SELF_SIGNED_CERT"
            | "SELF_SIGNED_CERT_IN_CHAIN",
        ) => ApiNames::named("tls_untrusted_ca"),
        Some("CERT_SIGNATURE_FAILURE") => ApiNames::named("tls_cert_signature_failure"),
        Some(code) if super::is_certificate_code(code) => ApiNames::named("tls_cert_invalid"),
        _ => ApiNames::default(),
    }
}

pub(crate) fn transport_failure(code: Option<&str>, line: &str) -> (String, ApiNames) {
    let names = match code {
        Some(code) if CONNECTION_CODES.contains(&code) => ApiNames::named("connection_failed"),
        _ => ApiNames::default(),
    };
    let mut hint = String::new();
    let dropped = code.is_some_and(|code| line == format!("Connection dropped ({code})"));
    if dropped
        && !crate::env_registry::env_bool("CLAUDE_CODE_REMOTE")
        && crate::tips::provider() == "firstParty"
        && crate::runtime_env::var_os("ANTHROPIC_UNIX_SOCKET").is_none()
    {
        let mut suspects = Vec::new();
        let proxy = ["https_proxy", "HTTPS_PROXY", "http_proxy", "HTTP_PROXY"]
            .into_iter()
            .find(|name| crate::runtime_env::var(name).is_ok_and(|value| !value.is_empty()));
        if let Some(source) = proxy {
            let base = crate::runtime_env::var("ANTHROPIC_BASE_URL").ok().filter(|url| !url.is_empty()).unwrap_or_else(|| super::DEFAULT_BASE_URL.to_string());
            let host = reqwest::Url::parse(&base).ok().and_then(|url| url.host_str().map(str::to_string)).unwrap_or_default();
            let no_proxy = ["no_proxy", "NO_PROXY"]
                .into_iter()
                .filter_map(|name| crate::runtime_env::var(name).ok().filter(|value| !value.is_empty()))
                .collect::<Vec<_>>()
                .join(",");
            if !crate::hook_kinds::no_proxy_matches(&host, &no_proxy) {
                suspects.push(format!("the proxy set in {source}"));
            }
        }
        if crate::runtime_env::var("ANTHROPIC_BASE_URL").ok().filter(|url| !url.is_empty()).is_some_and(|url| {
            reqwest::Url::parse(&url).ok().and_then(|url| url.host_str().map(str::to_string)).is_some_and(|host| host != "api.anthropic.com")
        }) {
            suspects.push("the gateway set in ANTHROPIC_BASE_URL".to_string());
        }
        hint = if suspects.is_empty() {
            ". A VPN, firewall, or security software can cause this. Check those or switch networks, then try again.".to_string()
        } else {
            format!(". Check {}, then try again.", suspects.join(" and "))
        };
    }
    (format!("API Error: {line}{hint}"), names)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failure<'a>(status: u16, body: &'a str) -> Failure<'a> {
        Failure {
            status,
            body,
            error_type: None,
            edge: Edge::Origin,
            first_party: false,
            direct: false,
            non_interactive: true,
            remote: false,
            env_key: true,
            saved_login: false,
            single_exchange: false,
            conversation_tokens: 0,
            fallback: None,
        }
    }

    fn envelope(kind: &str, message: &str) -> String {
        serde_json::json!({"type": "error", "error": {"type": kind, "message": message}}).to_string()
    }

    #[test]
    fn a_page_is_named_by_its_title_or_the_status() {
        assert_eq!(summarize(403, "<html><head><title>Access Denied</title></head></html>"), "403 Access Denied");
        assert_eq!(summarize(502, "<html><title>502 Bad Gateway</title></html>"), "502 Bad Gateway");
        assert_eq!(summarize(502, "<!DOCTYPE html><body>x</body>"), "502 Bad Gateway");
        assert_eq!(summarize(499, "<html></html>"), "499");
    }

    #[test]
    fn an_empty_body_and_a_plain_text_body_are_reported_as_sent() {
        assert_eq!(summarize(500, ""), "500 status code (no body)");
        assert_eq!(summarize_message(400, "plain text error"), "plain text error");
        assert_eq!(summarize_message(429, &envelope("rate_limit_error", "Slow down")), "Slow down");
        assert_eq!(summarize_message(400, "{\"x\":1}"), "{\"x\":1}");
        assert_eq!(summarize_message(400, "{\"message\":\"top level\"}"), "top level");
    }

    #[test]
    fn a_gateway_spend_reset_on_the_header_day_is_shown_in_local_time() {
        let local = local_spend_reset("spend limit reached \u{b7} resets Aug 8 \u{b7} request an increase", 1786147200.0).unwrap();
        assert!(local.starts_with("spend limit reached \u{b7} resets ") && local.ends_with(") \u{b7} request an increase"), "{local}");
        assert!(!local.contains("resets Aug 8 \u{b7}"), "{local}");
        assert_eq!(local_spend_reset("spend limit reached \u{b7} resets Aug 9", 1786147200.0), None);
        assert_eq!(local_spend_reset("Slow down", 1786147200.0), None);
        assert_eq!(local_spend_reset("spend limit reached \u{b7} resets Jan 1", 0.0), None);
    }

    #[test]
    fn media_the_api_could_not_read_is_named_and_removed() {
        let body = envelope("invalid_request_error", "messages.0.content.0.image: Could not process image");
        let Override { text, .. } = override_text(&failure(400, &body)).unwrap();
        assert_eq!(
            text,
            "API Error: an image in the conversation could not be processed and was removed. Re-read the file with a different approach if you still need it."
        );
        let body = envelope("invalid_request_error", "too much media: 120 images");
        let mut interactive = failure(400, &body);
        interactive.non_interactive = false;
        let Override { text, .. } = override_text(&interactive).unwrap();
        assert!(text.starts_with("API Error: a document in the conversation") && text.ends_with("or re-read the file if you still need it."), "{text}");
        let body = envelope("invalid_request_error", "messages.0.content.1.document: this model does not support PDF input");
        assert!(override_text(&failure(400, &body)).unwrap().text.contains("does not accept PDF documents"));
    }

    #[test]
    fn pdf_and_image_limits_have_their_own_lines() {
        let line = |message: &str| override_text(&failure(400, &envelope("invalid_request_error", message))).unwrap().text;
        assert_eq!(
            line("A maximum of 100 PDF pages may be provided."),
            "PDF too large (max 100 pages, 20MB). Try reading the file a different way (e.g., extract text with pdftotext)."
        );
        assert!(line("The PDF specified is password protected.").starts_with("PDF is password protected."));
        assert!(line("The PDF specified was not valid.").starts_with("The PDF file was not valid."));
        assert!(line("messages.0.content.1.image.source.base64: image exceeds 5 MB maximum: 6 > 5").starts_with("Image was too large."));
        assert_eq!(
            line("image dimensions exceed max allowed size for many-image requests: 2000 pixels"),
            "An image in the conversation exceeds the dimension limit for many-image requests (2000px). Start a new session with fewer images."
        );
    }

    #[test]
    fn tool_history_the_api_refused_is_named() {
        let line = |message: &str| override_text(&failure(400, &envelope("invalid_request_error", message))).unwrap().text;
        assert_eq!(
            line("messages.1: `tool_use` ids were found without `tool_result` blocks immediately after: toolu_01"),
            "API Error: 400 due to tool use concurrency issues."
        );
        assert_eq!(line("unexpected `tool_use_id` found in `tool_result` blocks"), "API Error: 400 orphaned tool_result in conversation history.");
        assert_eq!(line("messages.1.content.1: `tool_use` ids must be unique"), "API Error: 400 duplicate tool_use ID in conversation history.");
        let body = envelope("invalid_request_error", "`tool_use` ids must be unique");
        let mut interactive = failure(400, &body);
        interactive.non_interactive = false;
        assert!(override_text(&interactive).unwrap().text.ends_with(" Run /rewind to recover the conversation."));
    }

    #[test]
    fn a_request_the_api_found_too_large_names_the_limit() {
        let Override { text, .. } = override_text(&failure(413, &envelope("request_too_large", "Request too large"))).unwrap();
        assert_eq!(
            text,
            "Request too large (max 32MB). Accumulated images and attachments in the conversation pushed the request over the limit. Remove older images or compact the conversation."
        );
    }

    #[test]
    fn billing_and_organization_refusals_name_the_credential() {
        let Override { text, kind, .. } = override_text(&failure(400, &envelope("invalid_request_error", "Your credit balance is too low to access the API"))).unwrap();
        assert_eq!((text.as_str(), kind), ("Credit balance is too low", "billing_error"));
        let body = envelope("invalid_request_error", "This organization has been disabled. (Reference: abc-123)");
        let Override { text, .. } = override_text(&failure(400, &body)).unwrap();
        assert_eq!(text, "Your ANTHROPIC_API_KEY belongs to a disabled organization \u{b7} Update or unset the environment variable (Reference: abc-123)");
        let mut signed_in = failure(400, &body);
        signed_in.saved_login = true;
        assert!(override_text(&signed_in).unwrap().text.contains("to use your subscription instead"));
        let body = envelope("permission_error", "API key authentication is disabled for this organization");
        assert!(override_text(&failure(403, &body)).unwrap().text.ends_with("sign in with your claude.ai account"));
    }

    #[test]
    fn a_refusal_that_signing_in_cannot_change_drops_the_login_prompt() {
        let interactive = |status: u16, body: &str| {
            let mut refused = failure(status, body);
            refused.first_party = true;
            refused.non_interactive = false;
            override_text(&refused).map(|over| (over.text, over.kind))
        };
        let blocked = r#"{"type":"error","error":{"type":"permission_error","message":"Your IP address is not allowed","details":{"error_code":"ip_not_in_allowed_range"}}}"#;
        assert_eq!(interactive(403, blocked), Some(("API Error: 403 Your IP address is not allowed".to_string(), "authentication_failed")));
        let denied = blocked.replace("permission_error", "authentication_error");
        assert_eq!(interactive(403, &denied), interactive(403, blocked));
        let scope = envelope("permission_error", "OAuth token does not meet scope requirement user:inference");
        assert_eq!(interactive(403, &scope), None);
        assert_eq!(interactive(403, &envelope("oauth_scope_insufficient", "Missing permission")), None);
        let coded_scope = r#"{"error":{"type":"permission_error","message":"Missing permission","details":{"error_code":"oauth_scope_insufficient"}}}"#;
        assert_eq!(interactive(403, coded_scope), None);
        assert_eq!(login_refusal(401, coded_scope, true, true).unwrap().text, "API Error: 401 Missing permission");
        assert!(login_refusal(401, coded_scope, false, true).is_none());
        assert!(login_refusal(400, coded_scope, true, true).is_none());
        let verification = r#"{"type":"error","error":{"type":"account_needs_verification","message":"Verify your account to continue"}}"#;
        assert_eq!(interactive(403, verification).unwrap().0, "API Error: 403 Verify your account to continue");
        let unverified = r#"{"type":"error","error":{"type":"permission_error","message":"Verify your email","details":{"error_code":"verification_required"}}}"#;
        assert_eq!(interactive(403, unverified), Some(("API Error: Verify your email".to_string(), "verification_required")));
        assert_eq!(interactive(401, unverified).unwrap().0, "API Error: 401 Verify your email");
        assert_eq!(interactive(403, &envelope("permission_error", "Request not allowed")).unwrap().0, "API Error: 403 Request not allowed");
        assert_eq!(interactive(403, &envelope("authentication_error", "Request not allowed")), None);
        assert_eq!(interactive(401, &envelope("authentication_error", "invalid x-api-key")), None);
        let mut quiet = failure(403, blocked);
        quiet.direct = true;
        for first_party in [false, true] {
            quiet.first_party = first_party;
            assert_eq!(override_text(&quiet).unwrap().text, "API Error: 403 Your IP address is not allowed");
        }
        assert!(login_refusal(403, &denied, false, true).is_none());
        assert!(login_refusal(403, &scope, false, true).is_none());
        assert_eq!(login_refusal(403, unverified, false, true).unwrap().text, "API Error: Verify your email");
        let mut provider = failure(403, blocked);
        provider.non_interactive = false;
        assert!(override_text(&provider).is_none(), "a provider lane keeps its own credential advice");
    }

    #[test]
    fn interactive_permission_errors_use_both_the_code_and_the_server_message() {
        let shown = |code: &str, message: &str| {
            let body = serde_json::json!({"type":"error","error":{"type":"permission_error","message":message,"details":{"error_code":code}}}).to_string();
            let mut refused = failure(403, &body);
            refused.first_party = true;
            refused.non_interactive = false;
            override_text(&refused).map(|over| over.text).unwrap_or_else(|| super::super::auth_refused_text(403, message, true))
        };
        assert_eq!(shown("other_policy", "Not allowed"), "API Error: 403 Not allowed");
        assert_eq!(shown("ip_not_in_allowed_range", "Not allowed"), "API Error: 403 Not allowed");
        assert_eq!(shown("oauth_scope_insufficient", "Not allowed"), "Please run /login · API Error: 403 Not allowed");
        let scope = "OAuth token does not meet scope requirement user:inference";
        assert_eq!(shown("oauth_scope_insufficient", scope), format!("Please run /login · API Error: 403 {scope}"));
        assert_eq!(shown("verification_required", "Not allowed"), "API Error: Not allowed");
    }

    #[test]
    fn a_403_from_a_hop_in_front_of_the_api_is_not_a_permission_error() {
        let body = r#"{"error":{"type":"forbidden","message":"Request not allowed"}}"#;
        let mut hop = failure(403, body);
        hop.first_party = true;
        hop.error_type = Some("forbidden");
        hop.edge = Edge::Cloudflare;
        assert!(override_text(&hop).unwrap().text.starts_with("API Error: Request blocked before it reached Anthropic's API (HTTP 403)"));
        hop.edge = Edge::Origin;
        assert!(override_text(&hop).is_none());
        hop.edge = Edge::Cloudflare;
        hop.remote = true;
        assert!(override_text(&hop).is_none());
        hop.remote = false;
        hop.first_party = false;
        assert!(override_text(&hop).is_none());
    }

    #[test]
    fn a_prompt_that_cannot_be_compacted_reports_where_the_size_went() {
        let body = envelope("invalid_request_error", "prompt is too long: 210000 tokens > 200000 maximum");
        let mut single = failure(400, &body);
        single.single_exchange = true;
        single.conversation_tokens = 2524;
        assert_eq!(
            override_text(&single).unwrap().text,
            "Prompt is too long \u{b7} the request is ~210000 tokens (limit 200000) but this conversation is only ~2524 tokens \u{2014} the rest is system prompt, tool definitions, and attachment content. A single-exchange conversation cannot be compacted; reduce attached files/tools or start with less context."
        );
        assert_eq!(override_text(&single).unwrap().names.api_error, None);
        assert_eq!(override_text(&failure(400, &body)).unwrap().text, "Prompt is too long");
        assert_eq!(override_text(&failure(400, &body)).unwrap().names.api_error.as_deref(), Some("prompt_too_long"));
    }

    #[test]
    fn provider_context_errors_show_only_the_first_line_within_the_width_limit() {
        let phrase = "The maximum context length was exceeded.";
        for (status, detail, expected) in [
            (400, format!("{phrase}\nsecond line"), format!("{phrase}\u{2026}")),
            (413, format!("{phrase} {}", "\u{754c}".repeat(150)), format!("{phrase} {}\u{2026}", "\u{754c}".repeat(129))),
            (422, phrase.to_string(), phrase.to_string()),
        ] {
            let body = envelope("invalid_request_error", &detail);
            let mut failure = failure(status, &body);
            let later = override_text(&failure).unwrap();
            assert_eq!(later.text, "Prompt is too long");
            assert_eq!(later.names.api_error.as_deref(), (status != 422).then_some("prompt_too_long"));
            failure.single_exchange = true;
            let single = override_text(&failure).unwrap();
            assert_eq!(single.text, format!("Prompt is too long \u{b7} the provider said: {expected}"));
            assert_eq!(single.names.api_error, None);
        }
    }

    #[test]
    fn provider_refusal_for_an_unrelated_limit_is_not_reported_as_context_overflow() {
        for (kind, detail) in [
            ("invalid_request_error", "String too long. Expected a string with maximum length. Field label: maximum context length"),
            ("policy_blocked", "The policy rejects requests exceeding maximum context length"),
            ("dlp_request_denied", "The maximum context length was exceeded"),
        ] {
            let body = envelope(kind, detail);
            let mut failure = failure(400, &body);
            failure.single_exchange = true;
            assert!(override_text(&failure).is_none(), "{kind}: {detail}");
        }
    }

    fn refused(provider: Provider, status: u16, line: &str, picker: Option<&str>, context: ProviderContext) -> Option<Override> {
        provider_auth_failure(provider, status, line, picker, context)
    }

    fn remedy(over: &Override) -> String {
        over.names.params.as_ref().unwrap()["remedy"].as_str().unwrap().to_string()
    }

    #[test]
    fn a_provider_refusal_names_the_credential_to_refresh() {
        let plain = ProviderContext { non_interactive: true, ..Default::default() };
        let aws = refused(Provider::Bedrock, 403, "403 no", Some("--model"), plain).unwrap();
        assert_eq!(
            aws.text,
            "AWS authentication failed \u{b7} refresh your AWS credentials (SSO sign-in, access keys, API key or proxy token) and retry \u{b7} if credentials are current, check AWS permissions and model access \u{b7} API Error: 403 no"
        );
        assert_eq!(aws.names.api_error.as_deref(), Some("provider_credentials"));
        assert_eq!(aws.names.params, Some(serde_json::json!({ "provider": "bedrock", "remedy": "refresh_credentials" })));
        let expired = refused(Provider::AnthropicAws, 401, "401 no", None, plain).unwrap();
        assert_eq!(
            expired.text,
            "AWS credentials expired or invalid \u{b7} refresh your AWS credentials (SSO sign-in, access keys, API key or proxy token) and retry \u{b7} API Error: 401 no"
        );
        assert_eq!(expired.names.params.as_ref().unwrap()["provider"], "anthropicAws");
        let access = refused(Provider::Bedrock, 403, "403 You don't have access to the model with the specified model ID.", Some("/model"), plain).unwrap();
        assert_eq!(
            access.text,
            "AWS authentication failed \u{b7} enable this model for your account and region in the Amazon Bedrock console, or run /model to pick another model \u{b7} API Error: 403 You don't have access to the model with the specified model ID."
        );
        assert_eq!(remedy(&access), "model_access");
        let skipped = ProviderContext { auth_skipped: true, ..plain };
        let vertex = refused(Provider::Vertex, 403, "403 no", None, skipped).unwrap();
        assert!(vertex.text.starts_with("Google Cloud authentication failed \u{b7} refresh the gateway token") && vertex.text.contains("Vertex AI model access"), "{}", vertex.text);
        assert_eq!(remedy(&vertex), "gateway_token");
        assert!(refused(Provider::GoogleCloud, 403, "403 no", None, plain).unwrap().text.contains("workspace access"));
        assert_eq!(remedy(&refused(Provider::GoogleCloud, 403, "403 no", None, plain).unwrap()), "adc");
        let foundry = refused(Provider::Foundry, 401, "401 no", None, plain).unwrap();
        assert!(foundry.text.starts_with("Microsoft Foundry authentication failed"));
        assert_eq!(foundry.names.params, Some(serde_json::json!({ "provider": "foundry", "remedy": "refresh_credentials" })));
        let gateway = refused(Provider::Gateway, 403, "403 no", None, plain).unwrap();
        assert!(gateway.text.starts_with("Gateway refused the request"));
        assert_eq!(gateway.names, ApiNames::default());
        assert_eq!(refused(Provider::Gateway, 401, "401 no", None, plain), None);
        assert_eq!(refused(Provider::Bedrock, 400, "400 no", None, plain), None);
    }

    #[test]
    fn a_refresh_command_is_named_in_the_refusal_that_follows_it() {
        let command = ProviderContext { non_interactive: true, refresh_command: Some("aws sso login"), ..Default::default() };
        let aws = refused(Provider::Bedrock, 403, "403 no", None, command).unwrap();
        assert!(aws.text.starts_with("AWS authentication failed \u{b7} run `aws sso login` and retry \u{b7} if credentials are current"), "{}", aws.text);
        assert_eq!(remedy(&aws), "refresh_command");
        let gcp = refused(Provider::Vertex, 401, "401 no", None, ProviderContext { refresh_command: Some("gcloud auth login"), ..command }).unwrap();
        assert!(gcp.text.starts_with("Google Cloud credentials expired or invalid \u{b7} run `gcloud auth login` and retry"), "{}", gcp.text);
        let skipped = refused(Provider::Vertex, 401, "401 no", None, ProviderContext { auth_skipped: true, ..command }).unwrap();
        assert_eq!(remedy(&skipped), "gateway_token");
        let host = refused(Provider::Bedrock, 403, "403 no", None, ProviderContext { host_managed: true, ..command }).unwrap();
        assert_eq!(remedy(&host), "host_managed");
        let interactive = refused(Provider::Bedrock, 403, "403 no", None, ProviderContext { non_interactive: false, ..command }).unwrap();
        assert!(interactive.text.contains("run /login and select \"Claude Platform on AWS \u{b7} refresh credentials\", or run `aws sso login` in another terminal"), "{}", interactive.text);
    }

    #[test]
    fn a_failure_is_named_as_the_reference_names_it() {
        let name = |status: u16, kind: &str, message: &str| override_text(&failure(status, &envelope(kind, message))).map(|over| (over.names.api_error, over.names.params));
        assert_eq!(name(400, "invalid_request_error", "prompt is too long: 9 tokens > 5 maximum").unwrap().0.as_deref(), Some("prompt_too_long"));
        assert_eq!(name(413, "request_too_large", "Request too large").unwrap().0.as_deref(), Some("request_too_large"));
        assert_eq!(name(400, "invalid_request_error", "A maximum of 100 PDF pages may be provided.").unwrap().0.as_deref(), Some("pdf_too_large"));
        assert_eq!(name(400, "invalid_request_error", "The PDF specified is password protected.").unwrap().0.as_deref(), Some("pdf_password_protected"));
        assert_eq!(name(400, "invalid_request_error", "The PDF specified was not valid.").unwrap().0, None);
        assert_eq!(name(400, "invalid_request_error", "`tool_use` ids must be unique").unwrap().0.as_deref(), Some("tool_history_mismatch"));
        assert_eq!(
            name(400, "invalid_request_error", "messages.0.content.0.image: Could not process image").unwrap(),
            (Some("media_removed".to_string()), Some(serde_json::json!({ "media": "image", "media_reason": "unprocessable" })))
        );
        assert_eq!(
            name(400, "invalid_request_error", "too much media: 120 images").unwrap().1,
            Some(serde_json::json!({ "media_reason": "media_budget" }))
        );
        assert_eq!(
            name(400, "invalid_request_error", "messages.0.content.1.document: this model does not support PDF input").unwrap().1,
            Some(serde_json::json!({ "media": "document", "media_reason": "unsupported_by_model" }))
        );
        assert_eq!(name(400, "invalid_request_error", "Your credit balance is too low to access the API").unwrap().0, None);
    }

    #[test]
    fn a_login_that_cannot_pay_names_the_credential_it_tried() {
        let body = envelope("invalid_request_error", "Your credit balance is too low to access the API");
        let mut silent = failure(400, &body);
        silent.first_party = true;
        silent.fallback = Some("your saved Claude Console API key".into());
        let over = override_text(&silent).unwrap();
        assert_eq!(
            (over.text.as_str(), over.kind),
            (
                "Failed to authenticate: your claude.ai login expired. Claude Code tried your saved Claude Console API key instead, but it doesn't have enough credit. Run `claude auth login` to sign in again, or add funds: https://platform.claude.com/settings/billing",
                "authentication_failed"
            )
        );
        silent.non_interactive = false;
        assert_eq!(
            override_text(&silent).unwrap().text,
            "Login expired \u{b7} Claude Code tried your saved Claude Console API key instead, but it doesn't have enough credit \u{b7} Or add funds: https://platform.claude.com/settings/billing"
        );
        silent.first_party = false;
        assert_eq!(override_text(&silent).unwrap().text, "Credit balance is too low");
    }

    #[test]
    fn sizes_read_like_the_reference() {
        assert_eq!(size(33_554_432), "32MB");
        assert_eq!(size(20_971_520), "20MB");
        assert_eq!(size(1536), "1.5KB");
        assert_eq!(size(500), "500 bytes");
    }

    fn bedrock_failure(model: &str, picker: Option<&str>, profiles: Option<&[String]>, region_prefix: &str, session: Option<(&str, bool, bool)>, suggestion: Option<&str>) -> String {
        let wire = |name: &str| match name {
            "haiku" => "us.anthropic.claude-haiku-4-5-20251001-v1:0".to_string(),
            _ => without_tag(name).to_string(),
        };
        let context = BedrockContext {
            wire: &wire,
            session_model: session.map(|(model, _, _)| model),
            main_thread: session.is_some_and(|(_, main, _)| main),
            stepped_from_session: session.is_some_and(|(_, _, stepped)| stepped),
            profiles,
            region_prefix,
            suggestion: suggestion.map(str::to_string),
        };
        let line = "400 The provided model identifier is invalid.";
        let failure = bedrock_model_failure(400, line, model, picker, &context).unwrap();
        assert_eq!(failure.kind, "model_not_found");
        failure.text
    }

    #[test]
    fn a_refused_regional_profile_says_it_could_not_be_confirmed() {
        let eu = "eu.anthropic.claude-sonnet-4-5-20250929-v1:0";
        assert_eq!(
            bedrock_failure(&format!("{eu}[1m]"), Some("/model"), None, "eu", None, None),
            "API Error (eu.anthropic.claude-sonnet-4-5-20250929-v1:0): 400 The provided model identifier is invalid. Claude Code couldn't confirm that your account has this eu.* profile. If it has global.* profiles, run /model global.anthropic.claude-sonnet-4-5-20250929-v1:0[1m], or set ANTHROPIC_BEDROCK_REGION_PREFIX=global and start a new session (this skips IDs you set yourself, including with /model). Otherwise allow bedrock:ListInferenceProfiles so a new session can check this ID. Run /model to pick a different model."
        );
        let global = "global.anthropic.claude-opus-4-8-v1";
        assert_eq!(
            bedrock_failure(global, None, None, "us", None, None),
            "API Error (global.anthropic.claude-opus-4-8-v1): 400 The provided model identifier is invalid. Claude Code couldn't confirm that your account has this global.* profile. Allow bedrock:ListInferenceProfiles so a new session can check this ID. Choose a different model."
        );
        assert_eq!(
            bedrock_failure("haiku", Some("--model"), None, "us", None, None),
            "API Error (us.anthropic.claude-haiku-4-5-20251001-v1:0): 400 The provided model identifier is invalid. Run --model to pick a different model."
        );
        let us = "us.anthropic.claude-sonnet-4-5-20250929-v1:0";
        let older = "us.anthropic.claude-sonnet-4-20250514-v1:0";
        assert_eq!(
            bedrock_failure(us, Some("/model"), None, "us", None, Some(older)),
            "API Error (us.anthropic.claude-sonnet-4-5-20250929-v1:0): 400 The provided model identifier is invalid. Try /model to switch to us.anthropic.claude-sonnet-4-20250514-v1:0."
        );
        let listed = [us.to_string()];
        assert_eq!(
            bedrock_failure(&format!("{eu}[1m]"), Some("/model"), Some(&listed), "eu", None, None),
            "API Error (eu.anthropic.claude-sonnet-4-5-20250929-v1:0): 400 The provided model identifier is invalid. Your Bedrock inference profiles list this model as us.anthropic.claude-sonnet-4-5-20250929-v1:0[1m]. To use it, run /model us.anthropic.claude-sonnet-4-5-20250929-v1:0[1m]."
        );
        let both = [eu.to_string(), format!("global.{}", &eu[3..])];
        assert_eq!(
            bedrock_failure("jp.anthropic.claude-sonnet-4-5-20250929-v1:0", None, Some(&both), "global", Some(("x", false, false)), None),
            "API Error (jp.anthropic.claude-sonnet-4-5-20250929-v1:0): 400 The provided model identifier is invalid. Your Bedrock inference profiles list this model as global.anthropic.claude-sonnet-4-5-20250929-v1:0. To use it, put global.anthropic.claude-sonnet-4-5-20250929-v1:0 wherever this model is set."
        );
        let other = [older.to_string()];
        assert_eq!(
            bedrock_failure(us, Some("/model"), Some(&other), "us", None, Some(older)),
            "API Error (us.anthropic.claude-sonnet-4-5-20250929-v1:0): 400 The provided model identifier is invalid. Your Bedrock inference profiles for this region don't include this model. Try /model to switch to us.anthropic.claude-sonnet-4-20250514-v1:0."
        );
        assert_eq!(
            bedrock_failure(us, Some("/model"), Some(&other), "us", Some(("claude-opus-4-8", true, false)), Some(older)),
            "API Error (us.anthropic.claude-sonnet-4-5-20250929-v1:0): 400 The provided model identifier is invalid. Your Bedrock inference profiles for this region don't include this model. Choose a different model."
        );
        assert_eq!(
            bedrock_failure(&format!("{eu}[1m]"), Some("/model"), None, "us", Some(("claude-opus-4-8", true, false)), None),
            "API Error (eu.anthropic.claude-sonnet-4-5-20250929-v1:0): 400 The provided model identifier is invalid. Claude Code couldn't confirm that your account has this eu.* profile. If it has global.* profiles, put global.anthropic.claude-sonnet-4-5-20250929-v1:0[1m] wherever this model is set. Otherwise allow bedrock:ListInferenceProfiles so a new session can check this ID. Or choose a different model."
        );
        assert_eq!(
            bedrock_failure(eu, Some("/model"), Some(&[]), "us", None, None),
            "API Error (eu.anthropic.claude-sonnet-4-5-20250929-v1:0): 400 The provided model identifier is invalid. Claude Code couldn't confirm that your account has this eu.* profile. If it has global.* profiles, run /model global.anthropic.claude-sonnet-4-5-20250929-v1:0, or set ANTHROPIC_BEDROCK_REGION_PREFIX=global and start a new session (this skips IDs you set yourself, including with /model). Run /model to pick a different model."
        );
        assert_eq!(
            bedrock_failure("eu.anthropic.claude-opus-4-7-v1", Some("/model"), None, "us", Some(("eu.anthropic.claude-opus-4-8-v1[1m]", true, true)), None),
            "API Error (eu.anthropic.claude-opus-4-8-v1): 400 The provided model identifier is invalid. Claude Code couldn't confirm that your account has this eu.* profile. If it has global.* profiles, run /model global.anthropic.claude-opus-4-8-v1[1m], or set ANTHROPIC_BEDROCK_REGION_PREFIX=global and start a new session (this skips IDs you set yourself, including with /model). Otherwise allow bedrock:ListInferenceProfiles so a new session can check this ID. Run /model to pick a different model."
        );
        let context = BedrockContext { wire: &|name: &str| name.to_string(), session_model: None, main_thread: true, stepped_from_session: false, profiles: None, region_prefix: "us", suggestion: None };
        assert_eq!(
            bedrock_model_failure(404, "404 No model id matched.", "my-model", Some("/model"), &context).unwrap().text,
            "API Error (my-model): 404 No model id matched. Run /model to pick a different model."
        );
        assert!(bedrock_model_failure(400, "400 messages: too many", "haiku", Some("/model"), &context).is_none());
    }

    #[test]
    fn a_failed_model_suggests_the_older_one_its_catalog_falls_to() {
        let id_for = |entry: &crate::model_catalog::Entry| format!("ID:{}", entry.id);
        let retired = |id: &str| id == "ID:claude-opus-4-1";
        let cases = [
            ("eu.anthropic.claude-sonnet-4-5-20250929-v1:0", Some("ID:claude-sonnet-4-0")),
            ("us.anthropic.claude-opus-4-8-v1", Some("ID:claude-opus-4-7")),
            ("claude-opus-4-5-20251101", None),
            ("anthropic.claude_sonnet_5_5", Some("ID:claude-sonnet-5")),
            ("claude-fable-5-2", Some("ID:claude-fable-5-1")),
            ("claude-haiku-5-5", Some("ID:claude-haiku-4-5")),
            ("claude-sonnet-4-6", Some("ID:claude-sonnet-4-5")),
            ("opus-4-50", None),
            ("claude-opus-4-1-20250805", None),
            ("claude-3-7-sonnet", None),
        ];
        for (model, expected) in cases {
            assert_eq!(suggested_replacement(model, &id_for, &retired).as_deref(), expected, "{model}");
        }
    }
}
