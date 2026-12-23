use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::{json, Map, Value};

use super::check::{self, log, shown, Served};
use super::http::{Body, Headers, Response};
use super::js::Js;

const DROPPED: &[&str] = &["content-encoding", "content-length", "transfer-encoding", "connection", "cf-ray", "via", "request-id", "x-gateway-upstream-request-id", "x-gateway-upstream-cloud-request-id"];
pub const UPSTREAM_IDS: &[&str] = &["x-gateway-upstream-request-id", "x-gateway-upstream-cloud-request-id"];
pub const ROUTING: &[&str] = &["x-gateway-upstream", "x-gateway-upstream-kind", "x-gateway-model", "x-gateway-upstream-model", "x-gateway-upstream-request-id", "x-gateway-upstream-cloud-request-id"];
const KEEPALIVE_MS: u64 = 15000;
const PING: &str = "event: ping\ndata: {\"type\": \"ping\"}\n\n";
const SDK_TIMEOUT_MS: u64 = 3600000;
const VERSION: &str = crate::config::VERSION;

pub fn error_type(status: u16) -> &'static str {
    match status {
        400 => "invalid_request_error",
        401 => "authentication_error",
        403 => "permission_error",
        404 => "not_found_error",
        413 => "request_too_large",
        429 => "rate_limit_error",
        501 => "not_supported",
        529 => "overloaded_error",
        _ => "api_error",
    }
}

fn upstream_message(status: u16) -> &'static str {
    match status {
        400 => "upstream rejected the request",
        401 => "upstream authentication failed \u{2014} check the gateway operator",
        403 => "upstream denied the request \u{2014} check the gateway operator",
        404 => "upstream resource not found",
        413 => "request too large for this upstream",
        429 => "upstream rate limit exceeded",
        500 => "upstream error",
        501 => "upstream does not support this endpoint",
        529 => "upstream overloaded",
        _ => "upstream error",
    }
}

const KNOWN_TYPES: &[&str] = &[
    "invalid_request_error",
    "authentication_error",
    "permission_error",
    "not_found_error",
    "request_too_large",
    "rate_limit_error",
    "not_supported",
    "overloaded_error",
    "api_error",
    "billing_error",
    "policy_blocked",
];

pub fn error(status: u16, kind: &str, message: &str, request_id: Option<&str>, headers: &[(&str, String)]) -> Response {
    let mut body = Map::new();
    body.insert("type".into(), json!("error"));
    if let Some(id) = request_id {
        body.insert("request_id".into(), json!(id));
    }
    body.insert("error".into(), json!({"type": kind, "message": message}));
    let mut response = Response::json(status, &Value::Object(body));
    for (name, value) in headers {
        response.headers.set(name, value.clone());
    }
    response
}

pub fn cut(text: &str, limit: usize) -> String {
    let mut units = 0;
    let mut out = String::new();
    for c in text.chars() {
        units += c.len_utf16();
        if units > limit {
            break;
        }
        out.push(c);
    }
    out
}

fn hide_session(text: &str) -> String {
    static SESSION: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r#"(assumed-role/[^/\s]+/)[^\s"']+"#).expect("static regex"));
    SESSION.replace_all(text, "${1}<session>").into_owned()
}

fn sdk_error_message(status: u16, body: Option<&Value>, message: &str, beta: Option<&str>) -> String {
    if status != 400 && status != 413 {
        return upstream_message(status).to_string();
    }
    if let Some(body) = body {
        let inner = body.get("error");
        let text = inner.and_then(|inner| inner.get("message")).and_then(Value::as_str).unwrap_or("");
        let kind = inner.and_then(|inner| inner.get("type")).and_then(Value::as_str).unwrap_or("");
        if body.get("type").and_then(Value::as_str) == Some("error") && !text.is_empty() && KNOWN_TYPES.contains(&kind) {
            return cut(text, 1000);
        }
    }
    if status == 400 && (super::capability::input_too_long(message) || super::capability::request_too_large(message)) {
        return "Input is too long.".into();
    }
    let betas: Vec<&str> = beta.map(|beta| beta.split(',').collect()).unwrap_or_default();
    match super::capability::classify(status, message, &betas) {
        Some(class) => super::capability::rejected(&class),
        None => upstream_message(status).to_string(),
    }
}

#[derive(Clone)]
enum AwsAuth {
    Keys(crate::api::lane::Creds),
    Bearer(String),
    Ambient,
    Role(Arc<super::aws::Role>),
}

impl AwsAuth {
    fn ambient(&self) -> bool {
        matches!(self, AwsAuth::Ambient)
    }
}

#[derive(Clone)]
enum FoundryAuth {
    Key(String),
    Entra(Arc<super::azure::Azure>),
}

#[derive(Clone)]
enum Kind {
    Raw { base_url: String, auth: RawAuth, oauth: bool, forward_identity: bool },
    Bedrock { region: String, base_url: String, explicit_base: bool, auth: AwsAuth, extra: Vec<(String, String)>, counter: Arc<super::aws::Counter> },
    Mantle { region: String, base_url: String, auth: AwsAuth },
    AnthropicAws { region: String, base_url: String, workspace_id: String, auth: Result<String, AwsAuth> },
    Vertex { region: String, project: String, base_url: String, auth: Arc<super::google::Google> },
    GoogleCloud { base_url: String, auth: Arc<super::google::Google> },
    Foundry { base_url: String, auth: FoundryAuth },
    Unsupported(String),
}

#[derive(Clone)]
enum RawAuth {
    Static(String, String),
    Federated(Arc<super::wif::Federation>),
}

pub struct Upstream {
    pub name: String,
    pub provider: String,
    pub config: Js,
    headers: Vec<(String, String)>,
    kind: Kind,
}

impl Upstream {
    pub fn is_raw(&self) -> bool {
        matches!(self.kind, Kind::Raw { .. })
    }

    fn role(&self) -> Option<&Arc<super::aws::Role>> {
        match &self.kind {
            Kind::Bedrock { auth: AwsAuth::Role(role), .. } | Kind::Mantle { auth: AwsAuth::Role(role), .. } => Some(role),
            _ => None,
        }
    }

    fn invalidate(&self) -> Option<bool> {
        match &self.kind {
            Kind::Bedrock { region, auth, .. } | Kind::Mantle { region, auth, .. } if auth.ambient() => Some(super::aws::evict_ambient(region)),
            Kind::AnthropicAws { region, auth: Err(auth), .. } if auth.ambient() => Some(super::aws::evict_ambient(region)),
            _ => None,
        }
    }
}

fn text(value: &Js) -> Option<String> {
    value.as_str().filter(|text| !text.is_empty()).map(str::to_string)
}

fn credential_client() -> reqwest::Client {
    crate::runtime_env::http_builder().timeout(Duration::from_secs(10)).build().unwrap_or_default()
}

pub fn build(upstreams: &[Js], sts_endpoint: Option<&str>, imds: Option<&str>, allow_loopback: bool) -> Result<Vec<Arc<Upstream>>, String> {
    let mut out = Vec::new();
    for upstream in upstreams {
        let name = upstream.get("name").key_string();
        let provider = upstream.get("provider").as_str().unwrap_or("").to_string();
        let auth = upstream.get("auth");
        let headers: Vec<(String, String)> = upstream.get("headers").as_obj().map(|map| map.iter().map(|(key, value)| (key.clone(), value.key_string())).collect()).unwrap_or_default();
        let half_keys = |label: &str| -> Result<(), String> {
            let access = text(auth.get("aws_access_key_id")).is_some();
            let secret = text(auth.get("aws_secret_access_key")).is_some();
            if access != secret || (text(auth.get("aws_session_token")).is_some() && !access) {
                return Err(format!("{label} upstream: aws_access_key_id and aws_secret_access_key must be set together (and are required with aws_session_token)"));
            }
            Ok(())
        };
        let keys = || match (text(auth.get("aws_access_key_id")), text(auth.get("aws_secret_access_key"))) {
            (Some(access_key), Some(secret_key)) => Some(crate::api::lane::Creds { access_key, secret_key, session_token: text(auth.get("aws_session_token")) }),
            _ => None,
        };
        let base_url = text(upstream.get("base_url"));
        let region = upstream.get("region").as_str().unwrap_or("").to_string();
        let aws_auth = || -> Result<AwsAuth, String> {
            let assume = upstream.get("assume_role");
            if !assume.is_undefined() {
                if text(auth.get("aws_bearer_token")).is_some() {
                    return Err("assume_role needs SigV4 source credentials (access keys or the ambient AWS chain); aws_bearer_token cannot call sts:AssumeRole".into());
                }
                return Ok(AwsAuth::Role(Arc::new(super::aws::Role::new(&name, &region, assume, keys(), sts_endpoint)?)));
            }
            Ok(if let Some(token) = text(auth.get("aws_bearer_token")) {
                AwsAuth::Bearer(token)
            } else if let Some(creds) = keys() {
                AwsAuth::Keys(creds)
            } else {
                AwsAuth::Ambient
            })
        };
        let google = |label: &str| {
            let source = if let Some(token) = text(auth.get("access_token")) {
                super::google::Source::Token(token)
            } else if let Some(path) = text(auth.get("service_account_json")) {
                super::google::Source::KeyFile(path)
            } else {
                super::google::Source::Default
            };
            Arc::new(super::google::Google::new(source, label, credential_client()))
        };
        let kind = match provider.as_str() {
            "anthropic" => {
                let base_url = base_url.unwrap_or_else(|| "https://api.anthropic.com".into());
                let forward_identity = upstream.get("forward_user_identity") == &Js::Bool(true);
                if let Some(key) = auth.get("api_key").as_str() {
                    Kind::Raw { base_url, auth: RawAuth::Static("x-api-key".into(), key.into()), oauth: false, forward_identity }
                } else if let Some(token) = auth.get("oauth_token").as_str() {
                    Kind::Raw { base_url, auth: RawAuth::Static("authorization".into(), format!("Bearer {token}")), oauth: true, forward_identity }
                } else {
                    let federation = super::wif::Federation::new(&name, &base_url, auth, allow_loopback);
                    Kind::Raw { base_url, auth: RawAuth::Federated(Arc::new(federation)), oauth: true, forward_identity }
                }
            }
            "bedrock" => {
                half_keys("bedrock")?;
                let auth = aws_auth()?;
                let mut extra = Vec::new();
                if let Some(guardrail) = upstream.get("guardrail").as_obj() {
                    extra.push(("x-amzn-bedrock-guardrailidentifier".to_string(), guardrail.get("id").map(Js::key_string).unwrap_or_default()));
                    extra.push(("x-amzn-bedrock-guardrailversion".to_string(), guardrail.get("version").map(Js::key_string).unwrap_or_default()));
                }
                if upstream.get("guardrail_trace").truthy() {
                    extra.push(("x-amzn-bedrock-trace".to_string(), "ENABLED".to_string()));
                }
                let explicit_base = base_url.is_some();
                let base_url = base_url.unwrap_or_else(|| format!("https://bedrock-runtime.{region}.amazonaws.com"));
                Kind::Bedrock { region: region.clone(), base_url, explicit_base, auth, extra, counter: Arc::new(super::aws::Counter::default()) }
            }
            "mantle" => {
                half_keys("mantle")?;
                let auth = aws_auth()?;
                let base_url = base_url.unwrap_or_else(|| format!("https://bedrock-mantle.{region}.api.aws/anthropic"));
                Kind::Mantle { region: region.clone(), base_url, auth }
            }
            "anthropicAws" => {
                let base_url = base_url.unwrap_or_else(|| format!("https://aws-external-anthropic.{region}.api.aws"));
                let auth = match text(auth.get("api_key")) {
                    Some(key) => Ok(key),
                    None if text(auth.get("aws_access_key_id")).is_some() != text(auth.get("aws_secret_access_key")).is_some() => {
                        return Err("`awsAccessKey` and `awsSecretAccessKey` must be provided together. You provided only one.".into());
                    }
                    None => Err(keys().map_or(AwsAuth::Ambient, AwsAuth::Keys)),
                };
                Kind::AnthropicAws { region: region.clone(), base_url, workspace_id: upstream.get("workspace_id").key_string(), auth }
            }
            "anthropicGoogleCloud" => {
                let project = upstream.get("project_id").key_string();
                let location = upstream.get("location").as_str().unwrap_or("global").to_string();
                let workspace = upstream.get("workspace_id").key_string();
                let base_url = base_url.unwrap_or_else(|| format!("https://claude.googleapis.com/v1/projects/{project}/locations/{location}/workspaces/{workspace}/invoke"));
                Kind::GoogleCloud { base_url, auth: google(&name) }
            }
            "vertex" => {
                let project = upstream.get("project_id").as_str().unwrap_or("").to_string();
                let base_url = base_url.unwrap_or_else(|| if region == "global" { "https://aiplatform.googleapis.com/v1".into() } else { format!("https://{region}-aiplatform.googleapis.com/v1") });
                Kind::Vertex { region: region.clone(), project, base_url, auth: google(&name) }
            }
            "foundry" => {
                let base_url = base_url.unwrap_or_else(|| format!("https://{}.services.ai.azure.com/anthropic/", upstream.get("resource").as_str().unwrap_or("")));
                let auth = match text(auth.get("api_key")) {
                    Some(key) => FoundryAuth::Key(key),
                    None => {
                        let azure = super::azure::Azure::new(credential_client());
                        FoundryAuth::Entra(Arc::new(match imds {
                            Some(imds) => azure.with_imds(imds),
                            None => azure,
                        }))
                    }
                };
                Kind::Foundry { base_url, auth }
            }
            other => Kind::Unsupported(format!("the {other} provider is not supported by this build")),
        };
        out.push(Arc::new(Upstream { name, provider, config: upstream.clone(), headers, kind }));
    }
    Ok(out)
}

pub async fn checked(client: &reqwest::Client, request: reqwest::RequestBuilder, url: &str, allow_loopback: bool) -> Result<reqwest::Response, String> {
    let refused_metadata = "ECONNREFUSED_SSRF: blocked (cloud metadata / link-local)";
    let refused_loopback = "ECONNREFUSED_SSRF: blocked (loopback; set CLAUDE_GATEWAY_ALLOW_LOOPBACK=1 in the gateway environment to allow it)";
    let parsed = reqwest::Url::parse(url).map_err(|error| error.to_string())?;
    let loopback = super::net::loopback_url(url);
    let safe = if loopback { allow_loopback && !metadata_host(&parsed) } else { super::net::safe_url(url) };
    if !safe {
        return Err(format!("{}: {url}", if loopback { refused_loopback } else { refused_metadata }));
    }
    let host = parsed.host_str().unwrap_or("").trim_start_matches('[').trim_end_matches(']').trim_end_matches('.').to_string();
    if super::net::parse(&host).is_none() {
        let port = parsed.port_or_known_default().unwrap_or(443);
        let addresses: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host.as_str(), port)).await.map_err(|_| format!("getaddrinfo ENOTFOUND {host}"))?.collect();
        if addresses.is_empty() {
            return Err(format!("getaddrinfo ENOTFOUND {host}"));
        }
        for address in &addresses {
            let ip = address.ip();
            let text = ip.to_string();
            let is_loopback = ip.is_loopback() || ip.is_unspecified();
            if is_loopback && !allow_loopback {
                return Err(format!("{refused_loopback}: {host} \u{2192} {text}"));
            }
            if !is_loopback && crate::permissions::local_hosts::loopback_or_metadata(&text) {
                return Err(format!("{refused_metadata}: {host} \u{2192} {text}"));
            }
        }
    }
    let mut request = request.build().map_err(|error| error.to_string())?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        let derived = client.get(parsed.clone()).build().ok().and_then(|probe| probe.headers().get(reqwest::header::AUTHORIZATION).cloned());
        if let Some(derived) = derived {
            let kept: Vec<reqwest::header::HeaderValue> = request.headers().get_all(reqwest::header::AUTHORIZATION).iter().filter(|value| **value != derived).cloned().collect();
            request.headers_mut().remove(reqwest::header::AUTHORIZATION);
            for value in kept {
                request.headers_mut().append(reqwest::header::AUTHORIZATION, value);
            }
        }
        let _ = request.url_mut().set_username("");
        let _ = request.url_mut().set_password(None);
    }
    client.execute(request).await.map_err(|error| fetch_error(&error))
}

fn metadata_host(url: &reqwest::Url) -> bool {
    let host = url.host_str().unwrap_or("").trim_start_matches('[').trim_end_matches(']').to_string();
    !host.is_empty() && super::net::parse(&host).is_none() && ["metadata.google.internal", "metadata.goog", "metadata", "instance-data", "instance-data.ec2.internal"].contains(&host.as_str())
}

pub fn fetch_error(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        "The operation timed out.".into()
    } else if error.is_connect() {
        format!("Unable to connect. Is the computer able to access the url? ({})", error.url().map(|url| url.as_str()).unwrap_or(""))
    } else {
        error.to_string()
    }
}

const BUILTIN: &[&str] = &["haiku45", "haiku55", "sonnet45", "sonnet46", "sonnet5", "sonnet55", "opus41", "opus46", "opus47", "opus48", "opus5", "opus55", "fable5", "fable51", "fable52"];
const LEADING: [&str; 3] = ["opus46", "sonnet55", "haiku45"];
/// Built-in models that a gateway serves only when its `models` list names them.
pub const LISTED_ONLY: [&str; 2] = ["sonnet56", "opus56"];

pub fn builtin_order() -> Vec<&'static str> {
    let rest = BUILTIN.iter().rev().filter(|key| !LEADING.contains(key)).copied();
    LEADING.into_iter().chain(rest).collect()
}

pub fn listed_models(models: &[Js], upstreams: &[Arc<Upstream>], auto_include: bool, policy: Option<&Served>) -> Vec<(String, String, Option<String>)> {
    let mut out: Vec<(String, String, Option<String>)> = Vec::new();
    for model in models {
        let id = model.get("id").key_string();
        let label = model.get("label").as_str().map(str::to_string).unwrap_or_else(|| id.clone());
        let description = model.get("description").as_str().filter(|text| !text.is_empty()).map(str::to_string);
        if let Some(existing) = out.iter_mut().find(|row| row.0 == id) {
            *existing = (id, label, description);
        } else {
            out.push((id, label, description));
        }
    }
    if auto_include {
        for key in builtin_order() {
            let Some(row) = crate::model_catalog::by_key(key) else { continue };
            let first_party = row.first_party;
            if out.iter().any(|existing| existing.0 == first_party) {
                continue;
            }
            let served = upstreams.iter().any(|upstream| (upstream.provider == "anthropic" || row.on(&upstream.provider).is_some()) && check::upstream_takes(&upstream.config, first_party));
            if served {
                out.push((first_party.to_string(), first_party.to_string(), None));
            }
        }
    }
    match policy {
        Some(policy) => out.into_iter().filter(|row| role_refusal(&row.0, policy, policy.denied_models.as_ref().and_then(|_| check::model_entry(&row.0, models))).is_none()).collect(),
        None => out,
    }
}

fn certain_window(model: &str) -> Option<Option<u64>> {
    let row = crate::model_catalog::by_provider_id(model)?;
    const OPT_IN: &[&str] = &["sonnet35", "sonnet37", "sonnet40", "sonnet45", "sonnet46", "opus46"];
    if OPT_IN.contains(&row.key) {
        return Some(None);
    }
    Some(Some(if row.native_1m { 1_000_000 } else { 200_000 }))
}

fn max_input_tokens(model: &str, models: &[Js], upstreams: &[Arc<Upstream>], auto_include: bool) -> Option<u64> {
    let mut smallest: Option<u64> = None;
    for upstream in upstreams {
        let route = check::resolve(model, &upstream.config, models, auto_include, false);
        if !route.ok {
            continue;
        }
        let window = certain_window(&route.model)??;
        smallest = Some(smallest.map_or(window, |current| current.min(window)));
    }
    smallest
}

pub fn models_response(models: &[Js], upstreams: &[Arc<Upstream>], auto_include: bool, policy: Option<&Served>, with_windows: bool) -> Response {
    let data: Vec<Value> = listed_models(models, upstreams, auto_include, policy)
        .into_iter()
        .map(|(id, label, description)| {
            let mut row = Map::new();
            row.insert("type".into(), json!("model"));
            row.insert("id".into(), json!(id));
            row.insert("display_name".into(), json!(label));
            if let Some(description) = description {
                row.insert("description".into(), json!(description));
            }
            if with_windows {
                if let Some(window) = max_input_tokens(&id, models, upstreams, auto_include) {
                    row.insert("max_input_tokens".into(), json!(window));
                }
            }
            Value::Object(row)
        })
        .collect();
    Response::json(200, &json!({"data": data, "has_more": false, "first_id": null, "last_id": null}))
}

fn strip_1m(model: &str) -> &str {
    let len = model.len();
    if len >= 4 && model.is_char_boundary(len - 4) && model[len - 4..].eq_ignore_ascii_case("[1m]") {
        &model[..len - 4]
    } else {
        model
    }
}

const FAMILIES: &[&str] = &["sonnet", "opus", "haiku", "fable"];

fn extends(model: &str, prefix: &str) -> bool {
    model.starts_with(prefix) && (model.len() == prefix.len() || model.as_bytes()[prefix.len()] == b'-')
}

fn narrowed(family: &str, entries: &[String]) -> bool {
    entries.iter().filter(|entry| !FAMILIES.contains(&entry.as_str())).any(|entry| entry.find(family).is_some_and(|at| at + family.len() == entry.len() || entry.as_bytes()[at + family.len()] == b'-'))
}

fn has_word(text: &str, word: &str) -> bool {
    let bytes = text.as_bytes();
    text.match_indices(word).any(|(at, _)| {
        let end = at + word.len();
        (at == 0 || !bytes[at - 1].is_ascii_alphanumeric()) && (end == bytes.len() || !bytes[end].is_ascii_alphanumeric())
    })
}

pub fn allowed(model: &str, entries: &[String], mode: Option<&str>) -> bool {
    if entries.is_empty() {
        return false;
    }
    let list: Vec<String> = entries.iter().map(|entry| strip_1m(&entry.trim().to_lowercase()).to_string()).collect();
    let model = strip_1m(&model.trim().to_lowercase()).to_string();
    if list.contains(&model) && (!FAMILIES.contains(&model.as_str()) || !narrowed(&model, &list)) {
        return true;
    }
    if list.iter().any(|entry| FAMILIES.contains(&entry.as_str()) && !narrowed(entry, &list) && has_word(&model, entry)) {
        return true;
    }
    for entry in &list {
        if FAMILIES.contains(&entry.as_str()) {
            continue;
        }
        if mode == Some("exact") && !crate::model::access::exact_entry_names(&model, entry) {
            continue;
        }
        if extends(&model, entry) || (!entry.starts_with("claude-") && extends(&model, &format!("claude-{entry}"))) {
            return true;
        }
    }
    false
}

pub fn role_refusal(model: &str, policy: &Served, entry: Option<&Js>) -> Option<&'static str> {
    if let Some(denied) = &policy.denied_models {
        let mut names = vec![model.to_string()];
        if let Some(mapped) = entry.and_then(|entry| entry.get("upstream_model").as_obj()) {
            names.extend(mapped.values().map(Js::key_string));
        }
        if names.iter().any(|name| crate::model::access::denied_as_typed(name, denied)) {
            return Some("denied");
        }
    }
    match &policy.available_models {
        Some(list) if !allowed(model, list, policy.available_models_match.as_deref()) => Some("unlisted"),
        _ => None,
    }
}

fn not_allowlisted(model: &str) -> String {
    format!("model {} is not in the operator's model allowlist", shown(model))
}

fn role_message(model: &str, policy: Option<&Served>, models: &[Js]) -> Option<String> {
    let policy = policy?;
    let entry = policy.denied_models.as_ref().and_then(|_| check::model_entry(model, models));
    match role_refusal(model, policy, entry)? {
        "denied" => Some(format!("model {} is blocked by your role's deniedModels denylist", shown(model))),
        _ => Some(format!("model {} is not in your role's availableModels allowlist", shown(model))),
    }
}

const OPAQUE: &[&str] = &["input", "input_schema", "input_examples", "output_schema", "output_examples", "schema", "tags", "classifier_context"];

fn nested_model(value: &Value, check: &dyn Fn(&str) -> Option<String>, path: &mut Vec<String>, fields: &mut usize) -> Option<(String, String)> {
    if path.len() >= 1000 {
        return Some((path.join("."), "refused by this gateway: the request JSON is nested more than 1,000 levels deep".into()));
    }
    let fallback = value.get("type").and_then(Value::as_str) == Some("fallback");
    let entries: Vec<(String, &Value)> = match value {
        Value::Array(items) => items.iter().enumerate().map(|(index, item)| (index.to_string(), item)).collect(),
        Value::Object(map) => map.iter().map(|(key, item)| (key.clone(), item)).collect(),
        _ => Vec::new(),
    };
    for (key, child) in entries {
        if key == "model" && child.is_string() {
            if path.is_empty() {
                continue;
            }
            *fields += 1;
            let at = || [path.as_slice(), &[key.clone()]].concat().join(".");
            if *fields > 100 {
                return Some((at(), "refused by this gateway: the request names more than 100 models in `model` fields".into()));
            }
            if let Some(reason) = check(child.as_str().unwrap_or("")) {
                return Some((at(), reason));
            }
        } else if key == "model" && !path.is_empty() && !child.is_object() {
            return Some(([path.as_slice(), &[key.clone()]].concat().join("."), "refused by this gateway: `model` must be a string".into()));
        } else if (child.is_object() || child.is_array()) && !OPAQUE.contains(&key.as_str()) && !(fallback && (key == "from" || key == "to")) {
            path.push(key);
            let found = nested_model(child, check, path, fields);
            path.pop();
            if found.is_some() {
                return found;
            }
        }
    }
    None
}

pub struct Route<'a> {
    pub path: &'a str,
    pub search: &'a str,
    pub method: &'a str,
    pub headers: &'a Headers,
    pub signal: &'a tokio_util::sync::CancellationToken,
    pub upstreams: &'a [Arc<Upstream>],
    pub models: &'a [Js],
    pub auto_include: bool,
    pub policy: Option<&'a Served>,
    pub ttfb_ms: u64,
    pub ttfb_on_sdk: bool,
    pub request_id: &'a str,
    pub user: Option<(&'a str, Option<&'a str>)>,
    pub client: &'a reqwest::Client,
    pub allow_loopback: bool,
    pub load_test: Option<&'a super::load_test::LoadTest>,
}

struct Answer {
    response: Response,
    sdk_error: Option<(Option<String>, String)>,
}

fn model_header(model: &str) -> (&'static str, String) {
    ("x-gateway-model", shown(model))
}

async fn lease(role: Option<&Arc<super::aws::Role>>, user: Option<(&str, Option<&str>)>) -> Result<Option<super::aws::Lease>, String> {
    match role {
        Some(role) => role.lease(user).await.map(Some),
        None => Ok(None),
    }
}

pub async fn send(route: &Route<'_>, body: &[u8], parsed: &Value) -> Response {
    let request_id = Some(route.request_id);
    let Some(object) = parsed.as_object() else {
        return error(400, "invalid_request_error", "request body must be a JSON object", request_id, &[]);
    };
    let model = match object.get("model") {
        None => return error(400, "invalid_request_error", "model is required", request_id, &[]),
        Some(Value::String(model)) if model.is_empty() => return error(400, "invalid_request_error", "model is required", request_id, &[]),
        Some(Value::String(model)) => model.clone(),
        Some(_) => return error(400, "invalid_request_error", "model must be a string", request_id, &[]),
    };
    if let Some(message) = role_message(&model, route.policy, route.models) {
        return error(400, "invalid_request_error", &message, request_id, &[model_header(&model)]);
    }
    if route.upstreams.is_empty() {
        return error(400, "invalid_request_error", "you aren't in a group that can use this gateway. Ask your administrator to add you to one", request_id, &[model_header(&model)]);
    }
    if route.policy.is_some_and(|policy| policy.available_models.is_some() || policy.denied_models.is_some()) || !route.auto_include {
        let check = |nested: &str| -> Option<String> {
            role_message(nested, route.policy, route.models).or_else(|| (!route.auto_include && check::model_entry(nested, route.models).is_none()).then(|| not_allowlisted(nested)))
        };
        if let Some((path, reason)) = nested_model(parsed, &check, &mut Vec::new(), &mut 0) {
            return error(400, "invalid_request_error", &format!("{}: {reason}", shown(&path)), request_id, &[model_header(&model)]);
        }
    }
    let mut failures: Vec<String> = Vec::new();
    let mut tried = false;
    let mut misses: Vec<(String, bool)> = Vec::new();
    let resolution_warning = |misses: &[(String, bool)], tried: bool| {
        let shown: Vec<&str> = misses.iter().filter(|(_, skip)| !tried || !skip).map(|(text, _)| text.as_str()).collect();
        if !shown.is_empty() {
            log("warn", &format!("inference: model resolution failed request_id={}: {}", route.request_id, shown.join("; ")));
        }
    };
    let (mut not_supported, mut limited, mut denied, mut missing, mut with_ids): (Option<Response>, Option<Response>, Option<Response>, Option<Response>, Option<Response>) = (None, None, None, None, None);
    for upstream in route.upstreams {
        if route.signal.is_cancelled() {
            break;
        }
        let resolved = check::resolve(&model, &upstream.config, route.models, route.auto_include, false);
        if !resolved.ok {
            failures.push(resolved.error.clone());
            misses.push((format!("{}: {}", upstream.name, resolved.error), resolved.list_skip));
            continue;
        }
        let wire = resolved.model.clone();
        let mut outgoing = parsed.clone();
        if wire != model {
            outgoing["model"] = json!(wire);
        }
        tried = true;
        let answer = if upstream.is_raw() {
            let bytes = if wire == model { body.to_vec() } else { outgoing.to_string().into_bytes() };
            match raw(route, upstream, &bytes).await {
                Ok(answer) if answer.response.status == 401 => match &upstream.kind {
                    Kind::Raw { auth: RawAuth::Federated(federation), .. } => {
                        federation.invalidate();
                        log("warn", &format!("401 from {}; invalidated WIF bearer cache, retrying request_id={}", upstream.name, route.request_id));
                        raw(route, upstream, &bytes).await
                    }
                    _ => Ok(answer),
                },
                other => other,
            }
        } else {
            let guard_field = if upstream.config.get("guardrail").truthy() || upstream.config.get("guardrail_trace").truthy() {
                if route.path == "/v1/messages" { object.keys().find(|key| key.to_lowercase().starts_with("amazon-bedrock-")).cloned() } else { None }
            } else {
                None
            };
            if let Some(field) = guard_field {
                resolution_warning(&misses, tried);
                return error(400, "invalid_request_error", &format!("{field} is not permitted: this gateway applies a guardrail to Bedrock requests"), request_id, &[model_header(&model)]);
            }
            let outgoing = match upstream.config.get("guardrail").get("input_tagging").as_str() {
                Some(mode) if route.path == "/v1/messages" => tag_inputs(outgoing, mode, &super::session::random_bytes(10).iter().map(|byte| format!("{byte:02x}")).collect::<String>()),
                _ => outgoing,
            };
            let trace = upstream.config.get("guardrail_trace").truthy().then(|| {
                let mut row = Map::new();
                row.insert("request_id".into(), json!(route.request_id));
                if let Some((sub, email)) = route.user {
                    row.insert("sub".into(), json!(sub));
                    if let Some(email) = email {
                        row.insert("email".into(), json!(email));
                    }
                }
                row.insert("upstream".into(), json!(upstream.name));
                row
            });
            let trace = trace.as_ref();
            let counting = route.path == "/v1/messages/count_tokens";
            let user = if counting { None } else { route.user };
            let role = upstream.role().filter(|_| !(counting && upstream.provider == "bedrock"));
            let first = async {
                let held = lease(role, user).await?;
                let answer = sdk(route, upstream, outgoing.clone(), held.as_ref().map(|held| &held.creds), trace).await?;
                Ok::<_, String>((held, answer))
            }
            .await;
            match first {
                Err(message) => Err(message),
                Ok((held, answer)) if matches!(answer.response.status, 401 | 403) => {
                    let expired = answer.sdk_error.as_ref().is_some_and(|(kind, message)| super::aws::credential_error(kind.as_deref(), message));
                    let invalidated = match (&held, role) {
                        (Some(held), Some(role)) => Some(role.invalidate(held).await),
                        _ => upstream.invalidate(),
                    };
                    match invalidated {
                        Some(done) if expired => {
                            log(
                                "warn",
                                &format!("{} from {}; {}, retrying request_id={}", answer.response.status, upstream.name, if done { "invalidated credential cache" } else { "credential invalidation debounced" }, route.request_id),
                            );
                            async {
                                let held = lease(role, user).await?;
                                sdk(route, upstream, outgoing, held.as_ref().map(|held| &held.creds), trace).await
                            }
                            .await
                        }
                        _ => Ok(answer),
                    }
                }
                Ok((_, answer)) => Ok(answer),
            }
        };
        let mut answer = match answer {
            Ok(answer) => answer,
            Err(message) => {
                let line = format!("{}: {}", upstream.name, hide_session(&message));
                if !route.signal.is_cancelled() {
                    log("warn", &format!("upstream failed, trying next request_id={}: {line}", route.request_id));
                }
                failures.push(line);
                continue;
            }
        };
        if upstream.provider == "bedrock" {
            if let Some((_, message)) = &answer.sdk_error {
                let profile_only = message.starts_with(&format!("400 Invocation of model ID {wire} with on-demand throughput isn"));
                if profile_only || message == "400 The provided model identifier is invalid." {
                    let named = shown(&model);
                    log(
                        "warn",
                        &format!(
                            "upstream '{}': AWS says model id {wire} (sent for {named}) {} request_id={}: under models:, map {named} to {}",
                            upstream.name,
                            if profile_only { "runs only through an inference profile here" } else { "is invalid" },
                            route.request_id,
                            if profile_only { "an inference profile this AWS account offers; AWS may then run it in any region that profile spans" } else { "a model id or inference profile this AWS account and region offer" }
                        ),
                    );
                    let mut replaced = error(400, "invalid_request_error", &format!("model {named} is not available on bedrock"), request_id, &[]);
                    for name in ROUTING {
                        if let Some(value) = answer.response.headers.get(name) {
                            replaced.headers.set(name, value);
                        }
                    }
                    answer.response = replaced;
                }
            }
        }
        let mut response = answer.response;
        response.headers.set("x-gateway-upstream", upstream.name.clone());
        response.headers.set("x-gateway-upstream-kind", "operator");
        response.headers.set("x-gateway-model", model.clone());
        response.headers.set("x-gateway-upstream-model", wire.clone());
        let status = response.status;
        let identity_429 = status == 429 && upstream.is_raw() && matches!(&upstream.kind, Kind::Raw { forward_identity: true, .. }) && route.user.and_then(|user| user.1).is_some_and(|email| !email.trim().is_empty());
        if !identity_429 && (status >= 500 || matches!(status, 429 | 401 | 403 | 404)) {
            failures.push(format!("{}: {} {}", upstream.name, status, response.status_text.clone().unwrap_or_else(|| reason_text(status).into())));
            match status {
                501 => not_supported = Some(response),
                429 => limited = Some(response),
                401 | 403 => denied = Some(response),
                404 => missing = Some(response),
                _ if UPSTREAM_IDS.iter().any(|name| response.headers.has(name)) => with_ids = Some(response),
                _ => {}
            }
            continue;
        }
        if status >= 300 {
            resolution_warning(&misses, tried);
        }
        return response;
    }
    if route.signal.is_cancelled() {
        return error(499, "api_error", "client closed request", request_id, &[model_header(&model)]);
    }
    resolution_warning(&misses, tried);
    if !tried {
        return error(400, "invalid_request_error", &failures.join("; "), request_id, &[model_header(&model)]);
    }
    if let Some(response) = limited.or(denied).or(missing).or(not_supported) {
        return response;
    }
    log("warn", &format!("all upstreams failed request_id={}: {}", route.request_id, failures.join("; ")));
    let mut response = error(502, "api_error", &format!("all upstreams failed ({} attempted)", route.upstreams.len()), request_id, &[model_header(&model)]);
    if let Some(with_ids) = with_ids {
        for name in UPSTREAM_IDS {
            if let Some(value) = with_ids.headers.get(name) {
                response.headers.set(name, value);
            }
        }
    }
    response
}

fn reason_text(status: u16) -> &'static str {
    match status {
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        529 => "",
        _ => "",
    }
}

fn header_identity(value: Option<&str>) -> Option<String> {
    let trimmed = value?.trim();
    let normalized: String = trimmed.chars().collect();
    let mut out = String::new();
    for c in normalized.chars() {
        if ('\u{21}'..='\u{7e}').contains(&c) && c != '%' {
            out.push(c);
        } else {
            let mut buffer = [0u8; 4];
            for byte in c.encode_utf8(&mut buffer).bytes() {
                out.push_str(&format!("%{byte:02X}"));
            }
        }
    }
    (!out.is_empty()).then_some(out)
}

fn passed_headers(headers: &Headers) -> Vec<(String, String)> {
    headers
        .iter()
        .filter(|(name, _)| matches!(*name, "content-type" | "accept" | "anthropic-beta" | "anthropic-version" | "user-agent") || name.starts_with("x-stainless-"))
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect()
}

fn response_from(status: u16, status_text: Option<String>, upstream_headers: &reqwest::header::HeaderMap, body: Body, keep: impl Fn(&str) -> bool) -> Response {
    let mut headers = Headers::new();
    for (name, value) in upstream_headers {
        let name = name.as_str();
        if keep(name) {
            headers.append(name, value.to_str().unwrap_or("").to_string());
        }
    }
    let mut response = Response { status, status_text, headers, body };
    if let Some(id) = upstream_headers.get("request-id").and_then(|value| value.to_str().ok()) {
        response.headers.set("x-gateway-upstream-request-id", id.to_string());
    }
    if let Some(id) = upstream_headers.get("apim-request-id").and_then(|value| value.to_str().ok()) {
        response.headers.set("x-gateway-upstream-cloud-request-id", id.to_string());
    }
    response
}

fn stream_body(response: reqwest::Response) -> Body {
    Body::Stream(response.bytes_stream().map(|chunk| chunk.map(|bytes| bytes.to_vec()).map_err(|error| error.to_string())).boxed())
}

async fn raw(route: &Route<'_>, upstream: &Upstream, body: &[u8]) -> Result<Answer, String> {
    let Kind::Raw { base_url, auth, oauth, forward_identity } = &upstream.kind else { unreachable!("raw upstream") };
    let (auth_name, auth_value) = match auth {
        RawAuth::Static(name, value) => (name.clone(), value.clone()),
        RawAuth::Federated(federation) => ("authorization".to_string(), format!("Bearer {}", federation.token().await?)),
    };
    let url = format!("{}{}{}", base_url.trim_end_matches('/'), route.path, route.search);
    let mut headers = passed_headers(route.headers);
    let agent = headers.iter().find(|(name, _)| name == "user-agent").map(|(_, value)| value.clone());
    headers.retain(|(name, _)| name != "user-agent");
    headers.push(("user-agent".into(), match agent {
        Some(agent) => format!("{agent} cc-gateway/{VERSION}"),
        None => format!("cc-gateway/{VERSION}"),
    }));
    for (name, value) in &upstream.headers {
        headers.retain(|(existing, _)| !existing.eq_ignore_ascii_case(name));
        headers.push((name.to_lowercase(), value.clone()));
    }
    if *forward_identity {
        if let Some((sub, email)) = route.user {
            let email = header_identity(email);
            let sub = header_identity(Some(sub));
            for (name, value) in [("x-litellm-end-user-id", email.clone()), ("x-claude-gateway-user-id", sub), ("x-claude-gateway-user-email", email)] {
                if let Some(value) = value {
                    headers.retain(|(existing, _)| existing != name);
                    headers.push((name.into(), value));
                }
            }
        }
    }
    headers.retain(|(name, _)| name != "authorization" && name != "x-api-key");
    headers.push((auth_name, auth_value));
    if *oauth {
        match headers.iter_mut().find(|(name, _)| name == "anthropic-beta") {
            Some(entry) => entry.1 = format!("{}, {}", entry.1, "oauth-2025-04-20"),
            None => headers.push(("anthropic-beta".into(), "oauth-2025-04-20".into())),
        }
    }
    let method = reqwest::Method::from_bytes(route.method.as_bytes()).unwrap_or(reqwest::Method::POST);
    let mut request = route.client.request(method, &url).body(body.to_vec());
    for (name, value) in &headers {
        request = request.header(name.as_str(), value.as_str());
    }
    let canned = route.load_test.map(|test| test.fetch(&url, body));
    let sent = tokio::time::timeout(Duration::from_millis(route.ttfb_ms), async {
        match canned {
            Some(response) => Ok(response),
            None => checked(route.client, request, &url, route.allow_loopback).await,
        }
    });
    let response = tokio::select! {
        _ = route.signal.cancelled() => return Err("The operation was aborted.".into()),
        sent = sent => match sent {
            Ok(result) => result?,
            Err(_) => return Err("The operation was aborted.".into()),
        },
    };
    let status = response.status().as_u16();
    let status_text = response.status().canonical_reason().map(str::to_string);
    let upstream_headers = response.headers().clone();
    let keep = |name: &str| !DROPPED.contains(&name) && !name.starts_with("anthropic-ratelimit-");
    Ok(Answer { response: response_from(status, status_text, &upstream_headers, stream_body(response), keep), sdk_error: None })
}

fn sdk_message(status: u16, body: Option<&Value>, text: &str) -> String {
    let detail = match body {
        Some(value) => match value.get("message").and_then(Value::as_str) {
            Some(message) => message.to_string(),
            None => value.to_string(),
        },
        None if text.is_empty() => "status code (no body)".to_string(),
        None => text.to_string(),
    };
    format!("{status} {detail}")
}

fn aws_creds(auth: &AwsAuth, lease: Option<&crate::api::lane::Creds>) -> Result<crate::api::lane::Creds, String> {
    match (auth, lease) {
        (_, Some(creds)) => Ok(creds.clone()),
        (AwsAuth::Keys(creds), None) => Ok(creds.clone()),
        (AwsAuth::Role(_), None) => Err("assume_role credentials were not leased".into()),
        _ => super::aws::ambient(),
    }
}

async fn sdk(route: &Route<'_>, upstream: &Upstream, body: Value, lease: Option<&crate::api::lane::Creds>, trace: Option<&Map<String, Value>>) -> Result<Answer, String> {
    let request_id = Some(route.request_id);
    let mut body = match body {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    let tag_stripped = matches!(upstream.provider.as_str(), "bedrock" | "mantle" | "vertex");
    let mut beta = route.headers.get("anthropic-beta");
    if tag_stripped {
        body.remove("tags");
        beta = beta.and_then(|beta| {
            let parts: Vec<&str> = beta.split(',').map(str::trim).collect();
            if !parts.contains(&"request-tags-2026-08-21") {
                return Some(beta.clone());
            }
            let rest: Vec<&str> = parts.into_iter().filter(|part| !part.is_empty() && *part != "request-tags-2026-08-21").collect();
            (!rest.is_empty()).then(|| rest.join(","))
        });
    }
    if upstream.provider == "bedrock" {
        if let Some(header) = beta.take() {
            let mut betas: Vec<Value> = body.get("anthropic_beta").and_then(Value::as_array).cloned().unwrap_or_default();
            for part in header.split(',').map(str::trim).filter(|part| !part.is_empty()) {
                if !betas.iter().any(|known| known.as_str() == Some(part)) {
                    betas.push(json!(part));
                }
            }
            if !betas.is_empty() {
                body.insert("anthropic_beta".into(), Value::Array(betas));
            }
        }
    }
    if let Some(field) = ["workspace_id"].into_iter().find(|field| body.contains_key(*field)) {
        return Ok(Answer { response: error(400, "invalid_request_error", &format!("{field}: not supported through the gateway"), request_id, &[]), sdk_error: None });
    }
    if body.get("user_profile_id").is_some_and(|value| !value.as_str().is_some_and(|text| text.chars().all(|c| c == '\t' || (' '..='~').contains(&c) || ('\u{80}'..='\u{ff}').contains(&c)))) {
        return Ok(Answer { response: error(400, "invalid_request_error", "user_profile_id: must be text that a header can hold", request_id, &[]), sdk_error: None });
    }
    let counting = route.path == "/v1/messages/count_tokens";
    if let (true, Kind::Bedrock { region, base_url, explicit_base, auth, counter, .. }) = (counting, &upstream.kind) {
        let wire = body.remove("model").and_then(|model| model.as_str().map(str::to_string)).unwrap_or_default();
        let budget = body.get("thinking").and_then(|thinking| thinking.get("budget_tokens")).and_then(Value::as_f64);
        let mut counted = Map::new();
        // `typeof B==="number"?B+1:1`: written as JavaScript writes the number.
        let max_tokens = budget.map_or(1.0, |budget| budget + 1.0);
        counted.insert("max_tokens".into(), if max_tokens.fract() == 0.0 && max_tokens.abs() < 9.0e15 { json!(max_tokens as i64) } else { json!(max_tokens) });
        counted.extend(body);
        let signer = async {
            match auth {
                AwsAuth::Bearer(token) => Ok(super::aws::Signer::Bearer(token.clone())),
                AwsAuth::Role(role) => role.shared_creds().await.map(super::aws::Signer::Creds),
                other => aws_creds(other, None).map(super::aws::Signer::Creds),
            }
        };
        // `countTokens` answers nothing under a load test (`!I||t`).
        if route.load_test.is_none() {
            if let Some(tokens) = counter.count(route.client, &upstream.name, base_url, region, *explicit_base, &wire, counted, signer, route.allow_loopback).await {
                return Ok(Answer { response: Response::json(200, &json!({"input_tokens": tokens})), sdk_error: None });
            }
        }
        return Ok(Answer {
            response: error(501, "not_supported", "count_tokens is not available on this Bedrock upstream", request_id, &[("x-should-retry", "false".into())]),
            sdk_error: None,
        });
    }
    let stream = !counting && body.get("stream").and_then(Value::as_bool) == Some(true);
    let model = body.get("model").and_then(Value::as_str).unwrap_or("").to_string();
    let mut headers: Vec<(String, String)> = vec![("content-type".into(), "application/json".into()), ("accept".into(), "application/json".into())];
    for (name, value) in route.headers.iter() {
        if name.starts_with("x-stainless-") {
            headers.push((name.to_string(), value.to_string()));
        }
    }
    if let Some(beta) = &beta {
        headers.push(("anthropic-beta".into(), beta.clone()));
    }
    for (name, value) in &upstream.headers {
        headers.retain(|(existing, _)| !existing.eq_ignore_ascii_case(name));
        headers.push((name.to_lowercase(), value.clone()));
    }
    let messages_url = |base_url: &str| format!("{}/v1/messages{}", base_url.trim_end_matches('/'), if counting { "/count_tokens" } else { "" });
    let (url, payload) = match &upstream.kind {
        Kind::Bedrock { region, base_url, auth, extra, .. } => {
            body.remove("model");
            body.remove("stream");
            body.entry("anthropic_version").or_insert(json!("bedrock-2023-05-31"));
            let encoded: String = model.bytes().map(|byte| if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) { (byte as char).to_string() } else { format!("%{byte:02X}") }).collect();
            let path = format!("/model/{encoded}/{}", if stream { "invoke-with-response-stream" } else { "invoke" });
            let url = format!("{}{path}", base_url.trim_end_matches('/'));
            let payload = Value::Object(body).to_string().into_bytes();
            headers.extend(extra.iter().cloned());
            match auth {
                AwsAuth::Bearer(token) => headers.push(("authorization".into(), format!("Bearer {token}"))),
                other => {
                    let creds = aws_creds(other, lease)?;
                    let signed = super::aws::signed_headers(&creds, region, "bedrock", &url, &headers, &payload)?;
                    headers.extend(signed);
                }
            }
            (url, payload)
        }
        Kind::Mantle { region, base_url, auth } => {
            headers.push(("anthropic-version".into(), "2023-06-01".into()));
            let url = messages_url(base_url);
            let payload = Value::Object(body).to_string().into_bytes();
            match auth {
                AwsAuth::Bearer(token) => headers.push(("authorization".into(), format!("Bearer {token}"))),
                other => {
                    let creds = aws_creds(other, lease)?;
                    let signed = super::aws::signed_headers(&creds, region, "bedrock-mantle", &url, &headers, &payload)?;
                    headers.extend(signed);
                }
            }
            (url, payload)
        }
        Kind::AnthropicAws { region, base_url, workspace_id, auth } => {
            headers.push(("anthropic-version".into(), "2023-06-01".into()));
            headers.push(("anthropic-workspace-id".into(), workspace_id.clone()));
            let url = messages_url(base_url);
            let payload = Value::Object(body).to_string().into_bytes();
            match auth {
                Ok(key) => headers.push(("x-api-key".into(), key.clone())),
                Err(auth) => {
                    let creds = aws_creds(auth, lease)?;
                    let signed = super::aws::signed_headers(&creds, region, "aws-external-anthropic", &url, &headers, &payload)?;
                    headers.extend(signed);
                }
            }
            (url, payload)
        }
        Kind::Vertex { region, project, base_url, auth } => {
            let credential = auth.headers().await?;
            let base = base_url.trim_end_matches('/');
            let url = if counting {
                format!("{base}/projects/{project}/locations/{region}/publishers/anthropic/models/count-tokens:rawPredict")
            } else {
                body.remove("model");
                format!("{base}/projects/{project}/locations/{region}/publishers/anthropic/models/{model}:{}", if stream { "streamRawPredict" } else { "rawPredict" })
            };
            body.entry("anthropic_version").or_insert(json!("vertex-2023-10-16"));
            headers.extend(credential);
            (url, Value::Object(body).to_string().into_bytes())
        }
        Kind::GoogleCloud { base_url, auth } => {
            headers.retain(|(name, _)| name != "authorization");
            let credential = auth.headers().await?;
            headers.push(("anthropic-version".into(), "2023-06-01".into()));
            headers.extend(credential);
            (messages_url(base_url), Value::Object(body).to_string().into_bytes())
        }
        Kind::Foundry { base_url, auth } => {
            match auth {
                FoundryAuth::Key(key) => {
                    headers.retain(|(name, _)| name != "authorization");
                    headers.push(("x-api-key".into(), key.clone()));
                }
                FoundryAuth::Entra(azure) => headers.push(("authorization".into(), format!("Bearer {}", azure.token().await?))),
            }
            headers.push(("anthropic-version".into(), "2023-06-01".into()));
            (messages_url(base_url), Value::Object(body).to_string().into_bytes())
        }
        Kind::Unsupported(message) => return Err(message.clone()),
        Kind::Raw { .. } => unreachable!("sdk upstream"),
    };
    let canned = route.load_test.map(|test| test.fetch(&url, &payload));
    let mut request = route.client.post(&url).body(payload);
    for (name, value) in &headers {
        request = request.header(name.as_str(), value.as_str());
    }
    let limit = if route.ttfb_on_sdk && (route.path != "/v1/messages" || stream) { route.ttfb_ms.min(SDK_TIMEOUT_MS) } else { SDK_TIMEOUT_MS };
    let sent = tokio::time::timeout(Duration::from_millis(limit), async {
        match canned {
            Some(response) => Ok(response),
            None => checked(route.client, request, &url, route.allow_loopback).await,
        }
    });
    let response = tokio::select! {
        _ = route.signal.cancelled() => return Err("Request was aborted.".into()),
        sent = sent => match sent {
            Ok(result) => result.map_err(|message| format!("Connection error. (cause: Error: {message})"))?,
            Err(_) => {
                let note = if route.ttfb_on_sdk && limit == route.ttfb_ms { format!(" (timeouts.upstream_ttfb_ms: {})", route.ttfb_ms) } else { String::new() };
                let status = 504;
                let message = "Request timed out.";
                if !route.signal.is_cancelled() {
                    log("warn", &format!("{} upstream {status} request_id={}: {}: {message}{note}", upstream.provider, route.request_id, upstream.name));
                }
                return Ok(Answer { response: error(status, error_type(status), upstream_message(status), request_id, &[]), sdk_error: Some((None, message.into())) });
            }
        },
    };
    let status = response.status().as_u16();
    let upstream_headers = response.headers().clone();
    if status >= 300 {
        let text = response.text().await.unwrap_or_default();
        let parsed: Option<Value> = serde_json::from_str(&text).ok();
        let message = sdk_message(status, parsed.as_ref(), &text);
        if !route.signal.is_cancelled() {
            log("warn", &format!("{} upstream {status} request_id={}: {}: {}", upstream.provider, route.request_id, upstream.name, hide_session(&message)));
        }
        let shown = sdk_error_message(status, parsed.as_ref(), &message, route.headers.get("anthropic-beta").as_deref());
        let errortype = upstream_headers.get("x-amzn-errortype").and_then(|value| value.to_str().ok()).map(str::to_string);
        let mut answer = error(status, error_type(status), &shown, request_id, &[]);
        if let Some(id) = upstream_headers.get("request-id").and_then(|value| value.to_str().ok()) {
            answer.headers.set("x-gateway-upstream-request-id", id.to_string());
        }
        if let Some(id) = upstream_headers.get("apim-request-id").and_then(|value| value.to_str().ok()) {
            answer.headers.set("x-gateway-upstream-cloud-request-id", id.to_string());
        }
        if status == 429 {
            if let Some(retry) = upstream_headers.get("retry-after").and_then(|value| value.to_str().ok()) {
                answer.headers.set("retry-after", retry.to_string());
            }
        }
        return Ok(Answer { response: answer, sdk_error: Some((errortype, message)) });
    }
    let keep = |_: &str| false;
    if !stream {
        let text = response.text().await.map_err(|error| error.to_string())?;
        let mut value: Value = serde_json::from_str(&text).map_err(|error| error.to_string())?;
        if let Some(row) = trace {
            guardrail_trace(&mut value, row);
        }
        let mut answer = response_from(200, None, &upstream_headers, Body::Full(value.to_string().into_bytes()), keep);
        answer.headers.set("content-type", "application/json;charset=utf-8");
        return Ok(Answer { response: answer, sdk_error: None });
    }
    let events = if upstream.provider == "bedrock" { bedrock_events(response) } else { sse_events(response) };
    let mut answer = response_from(200, None, &upstream_headers, Body::Stream(restream(events, route.request_id.to_string(), upstream.name.clone(), trace.cloned())), keep);
    answer.headers.set("content-type", "text/event-stream");
    answer.headers.set("cache-control", "no-cache");
    answer.headers.set("connection", "keep-alive");
    Ok(Answer { response: answer, sdk_error: None })
}

type Events = futures_util::stream::BoxStream<'static, Result<Value, String>>;

fn sse_events(response: reqwest::Response) -> Events {
    let bytes = response.bytes_stream();
    futures_util::stream::unfold((bytes, String::new(), false), |(mut bytes, mut buffer, done)| async move {
        if done {
            return None;
        }
        loop {
            if let Some(end) = buffer.find("\n\n") {
                let block: String = buffer.drain(..end + 2).collect();
                let mut event = None;
                let mut data = String::new();
                for line in block.lines() {
                    if let Some(name) = line.strip_prefix("event:") {
                        event = Some(name.trim().to_string());
                    } else if let Some(value) = line.strip_prefix("data:") {
                        data.push_str(value.strip_prefix(' ').unwrap_or(value));
                    }
                }
                match event.as_deref() {
                    Some("ping") => continue,
                    Some("error") => return Some((Err(format!("SSE Error: {data}")), (bytes, buffer, true))),
                    _ if data.is_empty() => continue,
                    _ => return Some((serde_json::from_str(&data).map_err(|error| error.to_string()), (bytes, buffer, false))),
                }
            }
            match bytes.next().await {
                Some(Ok(chunk)) => buffer.push_str(&String::from_utf8_lossy(&chunk).replace("\r\n", "\n")),
                Some(Err(error)) => return Some((Err(error.to_string()), (bytes, buffer, true))),
                None => return None,
            }
        }
    })
    .boxed()
}

fn bedrock_events(response: reqwest::Response) -> Events {
    let bytes = response.bytes_stream();
    let decoder = crate::api::eventstream::Decoder::default();
    futures_util::stream::unfold((bytes, decoder, std::collections::VecDeque::<Result<Value, String>>::new(), false), |(mut bytes, mut decoder, mut queue, mut done)| async move {
        loop {
            if let Some(next) = queue.pop_front() {
                return Some((next, (bytes, decoder, queue, done)));
            }
            if done {
                return None;
            }
            match bytes.next().await {
                Some(Ok(chunk)) => {
                    let mut out = Vec::new();
                    let step = decoder.push(&chunk, &mut out);
                    for block in String::from_utf8_lossy(&out).split("\n\n").filter(|block| !block.is_empty()) {
                        let event = block.lines().find_map(|line| line.strip_prefix("event: ")).unwrap_or("");
                        let data = block.lines().find_map(|line| line.strip_prefix("data: ")).unwrap_or("");
                        if event == "error" {
                            queue.push_back(Err(format!("SSE Error: {data}")));
                            done = true;
                        } else if let Ok(value) = serde_json::from_str(data) {
                            queue.push_back(Ok(value));
                        }
                    }
                    match step {
                        Ok(crate::api::eventstream::Step::Ended) => done = true,
                        Ok(crate::api::eventstream::Step::More) => {}
                        Err(message) => {
                            queue.push_back(Err(message));
                            done = true;
                        }
                    }
                }
                Some(Err(error)) => {
                    queue.push_back(Err(error.to_string()));
                    done = true;
                }
                None => {
                    if let Err(message) = decoder.finish() {
                        queue.push_back(Err(message));
                    }
                    done = true;
                }
            }
        }
    })
    .boxed()
}

fn restream(events: Events, request_id: String, upstream: String, trace: Option<Map<String, Value>>) -> futures_util::stream::BoxStream<'static, Result<Vec<u8>, String>> {
    futures_util::stream::unfold((events, false), move |(mut events, finished)| {
        let request_id = request_id.clone();
        let upstream = upstream.clone();
        let trace = trace.clone();
        async move {
            if finished {
                return None;
            }
            let next = match tokio::time::timeout(Duration::from_millis(KEEPALIVE_MS), events.next()).await {
                Err(_) => return Some((Ok(PING.as_bytes().to_vec()), (events, false))),
                Ok(next) => next,
            };
            match next {
                None => None,
                Some(Ok(mut event)) => {
                    if let Some(row) = &trace {
                        guardrail_trace(&mut event, row);
                    }
                    let kind = event.get("type").and_then(Value::as_str).unwrap_or("").to_string();
                    Some((Ok(format!("event: {kind}\ndata: {event}\n\n").into_bytes()), (events, false)))
                }
                Some(Err(message)) => {
                    log("warn", &format!("upstream stream error request_id={request_id}: {upstream}: {}", hide_session(&message)));
                    let body = json!({"type": "error", "request_id": request_id, "error": {"type": "api_error", "message": "upstream error"}});
                    Some((Ok(format!("event: error\ndata: {body}\n\n").into_bytes()), (events, true)))
                }
            }
        }
    })
    .boxed()
}

const TRACE_POLICIES: [(&str, &str, &[&str]); 7] = [
    ("topicPolicy", "topics", &["name", "type"]),
    ("contentPolicy", "filters", &["type", "confidence", "filterStrength"]),
    ("wordPolicy", "customWords", &[]),
    ("wordPolicy", "managedWordLists", &["type"]),
    ("sensitiveInformationPolicy", "piiEntities", &["type"]),
    ("sensitiveInformationPolicy", "regexes", &["name"]),
    ("contextualGroundingPolicy", "filters", &["type", "score", "threshold"]),
];

fn trace_filters(side: &str, assessments: Option<&Value>) -> Vec<Value> {
    let mut out = Vec::new();
    let Some(Value::Object(assessments)) = assessments else { return out };
    for (guardrail, assessment) in assessments {
        for (group, list, fields) in TRACE_POLICIES {
            let found = assessment.get(group).and_then(|policy| policy.get(list)).and_then(Value::as_array);
            for item in found.into_iter().flatten() {
                let Value::Object(item) = item else { continue };
                if item.get("detected") == Some(&Value::Bool(false)) {
                    continue;
                }
                let mut row = Map::new();
                row.insert("side".into(), json!(side));
                row.insert("guardrail".into(), json!(guardrail));
                row.insert("policy".into(), json!(format!("{group}.{list}")));
                for key in std::iter::once(&"action").chain(fields.iter()) {
                    if let Some(value) = item.get(*key).filter(|value| value.is_string() || value.is_number()) {
                        row.insert(key.to_string(), value.clone());
                    }
                }
                out.push(Value::Object(row));
            }
        }
    }
    out
}

fn guardrail_trace(event: &mut Value, row: &Map<String, Value>) {
    let trace = event.get("amazon-bedrock-trace").cloned();
    let kind = event.get("type").and_then(Value::as_str);
    if trace.is_none() && kind != Some("message") && kind != Some("message_stop") {
        return;
    }
    if let Some(map) = event.as_object_mut() {
        map.remove("amazon-bedrock-trace");
    }
    let action = event.get("amazon-bedrock-guardrailAction").and_then(Value::as_str).map(str::to_string);
    let guardrail = trace.as_ref().and_then(|trace| trace.get("guardrail"));
    let mut filters = trace_filters("input", guardrail.and_then(|guardrail| guardrail.get("input")));
    for output in guardrail.and_then(|guardrail| guardrail.get("outputs")).and_then(Value::as_array).into_iter().flatten() {
        filters.extend(trace_filters("output", Some(output)));
    }
    let mut seen = std::collections::HashSet::new();
    filters.retain(|filter| seen.insert(filter.to_string()));
    if filters.is_empty() && action.as_deref() != Some("INTERVENED") {
        return;
    }
    let mut fields = row.clone();
    if let Some(action) = action {
        fields.insert("action".into(), json!(action));
    }
    fields.insert("filters".into(), Value::Array(filters));
    super::serve::audit("guardrail.trace", Value::Object(fields));
}

fn tag_text(text: &str, suffix: &str, used: &mut bool) -> String {
    if super::zod::js_trim(text).is_empty() {
        return text.to_string();
    }
    *used = true;
    format!("<amazon-bedrock-guardrails-guardContent_{suffix}>{text}</amazon-bedrock-guardrails-guardContent_{suffix}>")
}

fn tag_content(content: &Value, suffix: &str, used: &mut bool) -> Value {
    match content {
        Value::String(text) => json!(tag_text(text, suffix, used)),
        Value::Array(blocks) => Value::Array(blocks.iter().map(|block| tag_block(block, suffix, used)).collect()),
        other => other.clone(),
    }
}

fn tag_inner(value: &Value, suffix: &str, used: &mut bool) -> Value {
    let mut value = value.clone();
    if let Some(map) = value.as_object_mut() {
        if let Some(content) = map.get("content").cloned() {
            map.insert("content".into(), tag_content(&content, suffix, used));
        }
    }
    value
}

fn tag_block(block: &Value, suffix: &str, used: &mut bool) -> Value {
    let Value::Object(map) = block else { return block.clone() };
    let kind = map.get("type").and_then(Value::as_str);
    if kind == Some("text") {
        if let Some(Value::String(text)) = map.get("text") {
            let mut out = map.clone();
            out.insert("text".into(), json!(tag_text(text, suffix, used)));
            return Value::Object(out);
        }
    }
    if kind == Some("document") {
        if let Some(source) = map.get("source").filter(|source| source.is_object()) {
            let mut out = map.clone();
            if let Some(Value::String(context)) = map.get("context") {
                out.insert("context".into(), json!(tag_text(context, suffix, used)));
            }
            let tagged = match (source.get("type").and_then(Value::as_str), source.get("data")) {
                (Some("text"), Some(Value::String(data))) => {
                    let mut source = source.clone();
                    source["data"] = json!(tag_text(data, suffix, used));
                    source
                }
                _ => tag_inner(source, suffix, used),
            };
            out.insert("source".into(), tagged);
            return Value::Object(out);
        }
    }
    if matches!(kind, Some("tool_result" | "search_result" | "mcp_tool_result")) {
        return tag_inner(block, suffix, used);
    }
    block.clone()
}

fn tag_inputs(body: Value, mode: &str, suffix: &str) -> Value {
    let Some(messages) = body.get("messages").and_then(Value::as_array).cloned() else { return body };
    let assistant = |message: &Value| message.is_object() && message.get("role").and_then(Value::as_str) == Some("assistant");
    let end = messages.iter().rposition(|message| !assistant(message)).map_or(0, |at| at + 1);
    let start = messages[..end].iter().rposition(assistant).map_or(0, |at| at + 1);
    let mut used = false;
    let mut out = body.clone();
    let everything = mode == "all_messages_and_system";
    if everything {
        if let Some(system) = body.get("system") {
            out["system"] = tag_content(system, suffix, &mut used);
        }
    }
    let tag_message = |message: &Value, used: &mut bool| tag_inner(message, suffix, used);
    let tagged: Vec<Value> = messages
        .iter()
        .enumerate()
        .map(|(at, message)| {
            let role = message.get("role").and_then(Value::as_str);
            let chosen = message.is_object()
                && (everything
                    || (role != Some("system")
                        && (mode == "all_messages" || if mode == "user_messages" { !assistant(message) } else { at >= start && at < end })));
            if chosen { tag_message(message, &mut used) } else { message.clone() }
        })
        .collect();
    out["messages"] = Value::Array(tagged);
    out["amazon-bedrock-guardrailConfig"] = json!({"tagSuffix": suffix});
    if !used && mode == "last_message" {
        let fallback: Vec<Value> = messages
            .iter()
            .enumerate()
            .map(|(at, message)| if message.is_object() && message.get("role").and_then(Value::as_str) == Some("system") && at >= start && at < end { tag_message(message, &mut used) } else { message.clone() })
            .collect();
        out["messages"] = Value::Array(fallback);
    }
    if used { out } else { body }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_builtin_list_leads_with_opus_4_6_then_sonnet_5_5() {
        assert_eq!(
            builtin_order(),
            ["opus46", "sonnet55", "haiku45", "fable52", "fable51", "fable5", "opus55", "opus5", "opus48", "opus47", "opus41", "sonnet5", "sonnet46", "sonnet45", "haiku55"]
        );
    }

    #[test]
    fn allowlists_take_families_prefixes_and_exact_names() {
        let list = |items: &[&str]| items.iter().map(|item| item.to_string()).collect::<Vec<_>>();
        assert!(allowed("claude-opus-4-6", &list(&["opus"]), None));
        assert!(!allowed("claude-sonnet-4-6", &list(&["opus"]), None));
        assert!(allowed("claude-sonnet-4-6-20260101", &list(&["claude-sonnet-4-6"]), None));
        assert!(allowed("claude-haiku-4-5", &list(&["haiku-4-5"]), None));
        assert!(!allowed("claude-opus-4-6", &list(&["opus", "opus-4-7"]), None), "a versioned entry narrows the family word");
        assert!(!allowed("anything", &[], None));
    }

    #[test]
    fn nested_models_are_checked_outside_opaque_fields() {
        let body = json!({"model": "a", "tools": [{"input_schema": {"model": 1}}], "context_management": {"edits": [{"model": "bad"}]}});
        let check = |model: &str| (model == "bad").then(|| "no".to_string());
        assert_eq!(nested_model(&body, &check, &mut Vec::new(), &mut 0), Some(("context_management.edits.0.model".into(), "no".into())));
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_upstream_stream_gets_a_ping_after_fifteen_seconds() {
        let events: Events = futures_util::stream::iter(vec![Ok(json!({"type": "message_start", "message": {"id": "m"}}))]).chain(futures_util::stream::pending()).boxed();
        let mut stream = restream(events, "req".into(), "bedrock".into(), None);
        let first = String::from_utf8(stream.next().await.unwrap().unwrap()).unwrap();
        assert!(first.starts_with("event: message_start\ndata: "));
        let started = tokio::time::Instant::now();
        let second = String::from_utf8(stream.next().await.unwrap().unwrap()).unwrap();
        assert_eq!(second, "event: ping\ndata: {\"type\": \"ping\"}\n\n");
        assert_eq!(started.elapsed(), Duration::from_millis(KEEPALIVE_MS));
    }

    #[test]
    fn max_input_tokens_is_stated_only_when_every_upstream_is_certain() {
        let built = |upstreams: Value| build(&Js::from_value(&upstreams).as_arr().cloned().unwrap(), None, None, false).unwrap();
        let rows = |response: Response| -> Vec<Value> {
            let Body::Full(bytes) = response.body else { panic!("a JSON body") };
            serde_json::from_slice::<Value>(&bytes).unwrap()["data"].as_array().unwrap().clone()
        };
        let window = |rows: &[Value], id: &str| rows.iter().find(|row| row["id"] == id).unwrap().get("max_input_tokens").cloned();
        let one = built(json!([{"provider": "anthropic", "name": "first", "auth": {"api_key": "k"}}]));
        let listed = rows(models_response(&[], &one, true, None, true));
        assert_eq!(window(&listed, "claude-sonnet-5-5"), Some(json!(1000000)));
        assert_eq!(window(&listed, "claude-opus-4-6"), None, "Opus 4.6's 1M window is opt-in");
        assert_eq!(window(&rows(models_response(&[], &one, true, None, false)), "claude-sonnet-5-5"), None, "a policy that disables 1M context states no window");
        let two = built(json!([{"provider": "anthropic", "name": "first", "auth": {"api_key": "k"}}, {"provider": "anthropic", "name": "second", "auth": {"api_key": "k"}}]));
        let models = vec![Js::from_value(&json!({"id": "claude-sonnet-5-5", "upstream_model": {"second": "claude-opus-4-6"}}))];
        assert_eq!(window(&rows(models_response(&models, &two, true, None, true)), "claude-sonnet-5-5"), None, "one upstream maps it to a model whose window is not certain");
    }

    #[test]
    fn input_tagging_modes_wrap_the_turn_the_users_or_everything() {
        let tag = |text: &str| format!("<amazon-bedrock-guardrails-guardContent_s1>{text}</amazon-bedrock-guardrails-guardContent_s1>");
        let body = json!({
            "model": "m",
            "system": [{"type": "text", "text": "sys"}],
            "messages": [
                {"role": "user", "content": "old"},
                {"role": "assistant", "content": "reply"},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t", "content": [{"type": "text", "text": "out"}]}]},
                {"role": "user", "content": [{"type": "document", "context": "ctx", "source": {"type": "text", "media_type": "text/plain", "data": "doc"}}, {"type": "image", "source": {"type": "base64", "data": "AAAA"}}]}
            ]
        });
        let last = tag_inputs(body.clone(), "last_message", "s1");
        assert_eq!(last["messages"][0]["content"], "old");
        assert_eq!(last["messages"][1]["content"], "reply");
        assert_eq!(last["messages"][2]["content"][0]["content"][0]["text"], json!(tag("out")));
        assert_eq!(last["messages"][3]["content"][0], json!({"type": "document", "context": tag("ctx"), "source": {"type": "text", "media_type": "text/plain", "data": tag("doc")}}));
        assert_eq!(last["messages"][3]["content"][1]["source"]["data"], "AAAA");
        assert_eq!(last["system"], body["system"]);
        assert_eq!(last["amazon-bedrock-guardrailConfig"], json!({"tagSuffix": "s1"}));
        let users = tag_inputs(body.clone(), "user_messages", "s1");
        assert_eq!((users["messages"][0]["content"].clone(), users["messages"][1]["content"].clone()), (json!(tag("old")), json!("reply")));
        let all = tag_inputs(body.clone(), "all_messages", "s1");
        assert_eq!((all["messages"][1]["content"].clone(), all["system"].clone()), (json!(tag("reply")), body["system"].clone()));
        let everything = tag_inputs(body.clone(), "all_messages_and_system", "s1");
        assert_eq!(everything["system"][0]["text"], json!(tag("sys")));
        let blank = json!({"messages": [{"role": "user", "content": "   "}]});
        assert_eq!(tag_inputs(blank.clone(), "all_messages", "s1"), blank, "nothing tagged leaves the request as it was");
        let system_turn = json!({"messages": [{"role": "assistant", "content": "a"}, {"role": "system", "content": "s"}]});
        assert_eq!(tag_inputs(system_turn, "last_message", "s1")["messages"][1]["content"], json!(tag("s")));
    }
}
