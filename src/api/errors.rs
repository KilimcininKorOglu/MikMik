use reqwest::header::HeaderMap;
use serde_json::Value;

pub(crate) fn anthropic_request_id(id: &str) -> bool {
    let Some(rest) = id.strip_prefix("req_") else { return false };
    (1..=36).contains(&rest.len()) && rest.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BodyKind {
    Empty,
    EventStream,
    Html,
    Xml,
    JsonText,
    NotJson,
    JsonNotMessage,
    OtherText,
}

impl BodyKind {
    fn name(self) -> &'static str {
        match self {
            BodyKind::Empty => "empty",
            BodyKind::EventStream => "event-stream",
            BodyKind::Html => "html",
            BodyKind::Xml => "xml",
            BodyKind::JsonText => "json-text",
            BodyKind::NotJson => "not-json",
            BodyKind::JsonNotMessage => "json-not-message",
            BodyKind::OtherText => "other-text",
        }
    }

    fn describe(self) -> &'static str {
        match self {
            BodyKind::Empty => "empty body",
            BodyKind::EventStream => "body is an event stream (the non-streaming request was answered with a stream)",
            BodyKind::Html => "body is an HTML page",
            BodyKind::Xml => "body is an XML document",
            BodyKind::JsonText => "body looks like JSON but does not parse",
            BodyKind::NotJson => "body is not valid JSON",
            BodyKind::JsonNotMessage => "body is JSON but not a Message",
            BodyKind::OtherText => "body is unrecognized text",
        }
    }
}

pub(crate) enum Body {
    Text(String),
    Unparsable,
    Json(Value),
}

fn classify(body: &Body) -> BodyKind {
    match body {
        Body::Text(text) => {
            let head: String = text.trim_start().chars().take(16).collect();
            if head.is_empty() {
                return BodyKind::Empty;
            }
            let field = head.split(':').next().filter(|_| head.contains(':'));
            if matches!(field, Some("" | "event" | "data" | "id" | "retry")) {
                return BodyKind::EventStream;
            }
            if head.starts_with('<') {
                return if head.starts_with("<?xml") { BodyKind::Xml } else { BodyKind::Html };
            }
            if head.starts_with('{') || head.starts_with('[') {
                return BodyKind::JsonText;
            }
            BodyKind::OtherText
        }
        Body::Unparsable => BodyKind::NotJson,
        Body::Json(_) => BodyKind::JsonNotMessage,
    }
}

pub(crate) fn reread(body: Body) -> Body {
    match body {
        Body::Text(text) => {
            let trimmed = text.trim();
            if trimmed.starts_with('{') || trimmed.starts_with('[') {
                if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
                    return Body::Json(value);
                }
            }
            Body::Text(text)
        }
        other => other,
    }
}

pub(crate) fn unexpected_response_names(body: &Body) -> super::ApiNames {
    super::ApiNames::named("unexpected_response").with_params(serde_json::json!({ "body_kind": classify(body).name() }))
}

pub(crate) fn is_message(value: &Value) -> bool {
    value.get("content").is_some_and(Value::is_array)
        && value.get("model").is_some_and(Value::is_string)
        && value.get("usage").is_some_and(Value::is_object)
}

pub(crate) fn read_body(content_type: Option<&str>, text: String) -> Body {
    let kind = content_type.unwrap_or("").split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    let json = kind.contains("application/json") || kind.ends_with("+json");
    if json && !text.is_empty() {
        return match serde_json::from_str::<Value>(&text) {
            Ok(value) => Body::Json(value),
            Err(_) => Body::Unparsable,
        };
    }
    reread(Body::Text(text))
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Originating {
    pub request_id: Option<String>,
    pub cause: String,
    pub error_name: Option<String>,
    pub connection_code: Option<String>,
    pub events_received: u64,
    pub ms_to_first_event: Option<u64>,
    pub ms_since_last_event: Option<u64>,
}

const INTERMEDIARY_HEADERS: [&str; 26] = [
    "via", "x-cache", "x-cache-hits", "x-served-by", "x-varnish", "age", "cf-ray", "cf-cache-status",
    "x-request-id", "x-correlation-id", "x-forwarded-for", "x-powered-by", "x-squid-error",
    "proxy-authenticate", "proxy-connection", "www-authenticate", "server-timing", "retry-after",
    "x-should-retry", "content-encoding", "transfer-encoding", "x-accel-buffering", "traceparent",
    "x-cloud-trace-context", "cf-mitigated", "x-iinfo",
];
const VENDOR_PREFIXES: [&str; 16] = [
    "anthropic-", "x-amz-", "x-amzn-", "x-ms-", "x-azure-", "x-goog-", "x-envoy-", "x-apigee-",
    "x-akamai-", "x-zscaler-", "x-databricks-", "x-litellm-", "helicone-", "x-portkey-", "cf-aig-",
    "x-kong-",
];
const MORE_PREFIXES: [&str; 2] = ["x-bt-", "x-bifrost-"];

fn server_name(server: Option<&str>) -> &'static str {
    let Some(server) = server.filter(|server| !server.is_empty()) else { return "absent" };
    let lower = server.to_ascii_lowercase();
    let table: [(&str, &[&str]); 22] = [
        ("cloudflare", &["cloudflare"]),
        ("envoy", &["envoy", "istio"]),
        ("nginx", &["nginx", "openresty"]),
        ("apigee", &["apigee"]),
        ("akamai", &["akamai"]),
        ("aws", &["awselb", "amazon", "cloudfront"]),
        ("azure", &["azure"]),
        ("google", &["google"]),
        ("iis", &["microsoft-iis"]),
        ("apache", &["apache"]),
        ("zscaler", &["zscaler"]),
        ("netskope", &["netskope"]),
        ("bluecoat", &["bluecoat", "symantec"]),
        ("forcepoint", &["forcepoint", "websense"]),
        ("f5", &["big-ip", "bigip", "f5"]),
        ("netscaler", &["netscaler", "citrix"]),
        ("squid", &["squid"]),
        ("haproxy", &["haproxy"]),
        ("traefik", &["traefik"]),
        ("kestrel", &["kestrel"]),
        ("python", &["uvicorn", "gunicorn", "hypercorn"]),
        ("gws", &["gws", "gfe", "esf", "gse"]),
    ];
    for (name, needles) in table {
        let hit = if name == "gws" {
            ["gws", "gfe", "esf", "gse"].iter().any(|prefix| lower.starts_with(prefix))
        } else {
            needles.iter().any(|needle| lower.contains(needle))
        };
        if hit {
            return if name == "gws" { "google" } else { name };
        }
    }
    "other"
}

fn content_type_name(content_type: Option<&str>) -> &'static str {
    let kind = content_type.unwrap_or("").split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    match kind.as_str() {
        "" => "none",
        "application/json" => "json",
        "text/event-stream" => "event-stream",
        "text/html" | "application/xhtml+xml" => "html",
        "text/plain" => "text",
        "application/xml" | "text/xml" => "xml",
        "application/vnd.amazon.eventstream" => "aws-eventstream",
        other if other.ends_with("+json") => "json",
        _ => "other",
    }
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

fn intermediary_headers(headers: &HeaderMap) -> Vec<String> {
    let mut found = std::collections::BTreeSet::new();
    for name in headers.keys() {
        let name = name.as_str();
        if INTERMEDIARY_HEADERS.contains(&name) {
            found.insert(name.to_string());
        } else if let Some(prefix) = VENDOR_PREFIXES.iter().chain(MORE_PREFIXES.iter()).find(|prefix| name.starts_with(**prefix)) {
            found.insert(format!("{prefix}*"));
        }
    }
    found.into_iter().collect()
}

pub(crate) fn unexpected_response(body: &Body, status: u16, headers: &HeaderMap, originating: Option<&Originating>) -> String {
    let kind = classify(body);
    let size = match body {
        Body::Text(text) => Some(text.len() as u64),
        _ if kind == BodyKind::Empty => Some(0),
        _ => header(headers, "content-length").and_then(|value| value.trim().parse::<u64>().ok()),
    };
    let request_id = header(headers, "request-id");
    let request_id_text = match request_id {
        Some(id) if anthropic_request_id(id) => id.to_string(),
        Some(_) => "present but not Anthropic-issued".to_string(),
        None => "absent".to_string(),
    };
    let server = server_name(header(headers, "server"));
    let mut parts = vec![
        format!(" Response: content-type {}", content_type_name(header(headers, "content-type"))),
        kind.describe().to_string(),
        size.map_or("size unknown".to_string(), |size| format!("{size} bytes")),
        format!("request-id {request_id_text}"),
    ];
    if server != "absent" {
        parts.push(format!("server {server}"));
    }
    let intermediaries = intermediary_headers(headers);
    if !intermediaries.is_empty() {
        parts.push(format!("intermediary headers {}", intermediaries.join(" ")));
    }
    let mut summary = format!("{}.", parts.join(", "));
    if let Some(origin) = originating {
        let named: Vec<&str> = [Some(origin.cause.as_str()), origin.error_name.as_deref(), origin.connection_code.as_deref()]
            .into_iter()
            .flatten()
            .filter(|name| !name.is_empty() && *name != "Error")
            .collect();
        let mut stall = vec![format!(
            "{} stream {} received",
            origin.events_received,
            if origin.events_received == 1 { "event" } else { "events" }
        )];
        if let Some(ms) = origin.ms_to_first_event {
            stall.push(format!("first after {ms} ms"));
        }
        if let Some(ms) = origin.ms_since_last_event {
            stall.push(format!("none in the final {ms} ms"));
        }
        let id = origin.request_id.as_deref().filter(|id| anthropic_request_id(id)).unwrap_or("(no Anthropic request-id)");
        summary.push_str(&format!(
            " This was the non-streaming retry of streaming request {id}, which failed with: {}; {}.",
            named.join(", "),
            stall.join(", ")
        ));
    }
    let status = if status == 0 { "unknown".to_string() } else { status.to_string() };
    format!(
        "API returned an empty or malformed response (HTTP {status}) \u{2014} check for a proxy or gateway intercepting the request.{summary}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::{HeaderName, HeaderValue};

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(HeaderName::from_bytes(name.as_bytes()).unwrap(), HeaderValue::from_str(value).unwrap());
        }
        map
    }

    #[test]
    fn a_body_is_named_by_its_first_characters() {
        let kind = |text: &str| classify(&Body::Text(text.to_string()));
        assert_eq!(kind(""), BodyKind::Empty);
        assert_eq!(kind("  \n"), BodyKind::Empty);
        assert_eq!(kind("event: message_start\n"), BodyKind::EventStream);
        assert_eq!(kind("data: {}"), BodyKind::EventStream);
        assert_eq!(kind(": ping"), BodyKind::EventStream);
        assert_eq!(kind("<html>"), BodyKind::Html);
        assert_eq!(kind("<?xml version"), BodyKind::Xml);
        assert_eq!(kind("{\"a\":"), BodyKind::JsonText);
        assert_eq!(kind("hello"), BodyKind::OtherText);
        assert_eq!(classify(&Body::Unparsable), BodyKind::NotJson);
        assert_eq!(classify(&Body::Json(serde_json::json!({}))), BodyKind::JsonNotMessage);
    }

    #[test]
    fn a_message_has_content_model_and_usage() {
        assert!(is_message(&serde_json::json!({"content": [], "model": "m", "usage": {}})));
        assert!(!is_message(&serde_json::json!({"content": [], "model": "m"})));
        assert!(!is_message(&serde_json::json!({"content": "x", "model": "m", "usage": {}})));
    }

    #[test]
    fn json_served_as_text_is_read_as_json() {
        let body = read_body(Some("text/plain"), "{\"content\":[],\"model\":\"m\",\"usage\":{}}".into());
        assert!(matches!(&body, Body::Json(value) if is_message(value)));
        assert!(matches!(read_body(Some("application/json"), "{nope".into()), Body::Unparsable));
    }

    #[test]
    fn the_description_names_the_response_and_the_stream_that_failed_before_it() {
        let origin = Originating {
            request_id: Some("req_abc".into()),
            cause: "stream_truncated".into(),
            error_name: Some("StreamTruncatedError".into()),
            connection_code: Some("StreamTruncated".into()),
            events_received: 3,
            ms_to_first_event: Some(9),
            ms_since_last_event: Some(2),
        };
        let text = unexpected_response(
            &Body::Text("event: ping\n\n".into()),
            200,
            &headers(&[("content-type", "text/event-stream"), ("request-id", "req_xyz"), ("server", "BaseHTTP/0.6 Python/3.11")]),
            Some(&origin),
        );
        assert_eq!(
            text,
            "API returned an empty or malformed response (HTTP 200) \u{2014} check for a proxy or gateway intercepting the request. \
             Response: content-type event-stream, body is an event stream (the non-streaming request was answered with a stream), \
             13 bytes, request-id req_xyz, server other. This was the non-streaming retry of streaming request req_abc, \
             which failed with: stream_truncated, StreamTruncatedError, StreamTruncated; 3 stream events received, \
             first after 9 ms, none in the final 2 ms."
        );
    }

    #[test]
    fn hop_headers_and_a_foreign_request_id_are_named() {
        let text = unexpected_response(
            &Body::Text(String::new()),
            502,
            &headers(&[("request-id", "abc"), ("via", "1.1 proxy"), ("x-amz-id", "1"), ("cf-ray", "r"), ("server", "cloudflare")]),
            None,
        );
        assert!(text.contains("empty body, 0 bytes, request-id present but not Anthropic-issued, server cloudflare"), "{text}");
        assert!(text.ends_with("intermediary headers cf-ray via x-amz-*."), "{text}");
    }
}
