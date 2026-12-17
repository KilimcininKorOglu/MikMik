use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use indexmap::IndexMap;
use serde_json::{json, Map, Value};

use super::check::log;
use crate::api::lane::Creds;

pub const SHARED_SESSION: &str = "claude-apps-gateway";
const RENEW_BEFORE: Duration = Duration::from_secs(300);
const INVALIDATE_AFTER: Duration = Duration::from_secs(30);
const MAX_USERS: usize = 10000;
const STS_TIMEOUT: Duration = Duration::from_secs(10);
const EVICT_DEBOUNCE: Duration = Duration::from_secs(10);
pub const COUNT_BLACKOUT: Duration = Duration::from_secs(600);

pub fn credential_error(name: Option<&str>, message: &str) -> bool {
    static EXPIRED: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?i)ExpiredToken|InvalidSignature|SignatureDoesNotMatch|UnrecognizedClient|InvalidClientTokenId|security token.*(invalid|expired)|signature we calculated does not match|Bearer Token has expired|Authentication failed.*API Key|Missing required parameters in the API Key").expect("static regex")
    });
    EXPIRED.is_match(&format!("{} {message}", name.unwrap_or("")))
}

pub fn evict_ambient(region: &str) -> bool {
    static EVICTED: LazyLock<Mutex<HashMap<String, Instant>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
    let key = format!("{}\u{0}{region}", crate::runtime_env::var("AWS_PROFILE").unwrap_or_default());
    let mut evicted = EVICTED.lock().unwrap();
    if evicted.get(&key).is_some_and(|at| at.elapsed() < EVICT_DEBOUNCE) {
        return false;
    }
    evicted.insert(key, Instant::now());
    true
}

pub fn ambient() -> Result<Creds, String> {
    crate::api::lane::chain_creds().ok_or_else(|| "Could not load credentials from any providers".to_string())
}

pub fn session_name(claim: &str) -> Option<String> {
    let mut out = String::new();
    for c in claim.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '_' | '+' | ',' | '.' | '@' | '-') {
            out.push(c);
        } else {
            let mut buffer = [0u8; 4];
            for byte in c.encode_utf8(&mut buffer).bytes() {
                out.push_str(&format!("={byte:02X}"));
            }
        }
    }
    if out.len() > 64 {
        let digest: String = super::session::sha256(claim.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect();
        out = format!("{}=-{}", &out[..42], &digest[..20]);
    }
    (out.len() >= 2).then_some(out)
}

#[derive(Debug, Clone)]
pub struct AwsError {
    pub name: String,
    pub message: String,
    pub status: Option<u16>,
}

pub(crate) fn xml_field(text: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let start = text.find(&open)? + open.len();
    let end = text[start..].find(&format!("</{tag}>"))? + start;
    Some(text[start..end].replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&"))
}

pub fn signed_headers(creds: &Creds, region: &str, service: &str, url: &str, headers: &[(String, String)], payload: &[u8]) -> Result<Vec<(String, String)>, String> {
    let parsed = reqwest::Url::parse(url).map_err(|error| error.to_string())?;
    let mut signed: Vec<(String, String)> = headers.iter().map(|(name, value)| (name.to_lowercase(), value.clone())).collect();
    signed.push(("host".into(), crate::api::lane::host_of(&parsed)));
    let path = format!("{}{}", parsed.path(), parsed.query().map(|query| format!("?{query}")).unwrap_or_default());
    let (authorization, date) = crate::api::lane::sign(creds, region, service, "POST", &path, &signed, payload);
    let mut out = vec![("x-amz-date".to_string(), date), ("x-amz-content-sha256".to_string(), crate::api::lane::payload_hash(payload))];
    if let Some(token) = &creds.session_token {
        out.push(("x-amz-security-token".into(), token.clone()));
    }
    out.push(("authorization".into(), authorization));
    Ok(out)
}

struct Session {
    creds: Option<(Creds, chrono::DateTime<chrono::Utc>)>,
    created: Instant,
}

impl Session {
    fn new() -> Session {
        Session { creds: None, created: Instant::now() }
    }
}

pub struct Role {
    upstream: String,
    region: String,
    role_arn: String,
    external_id: Option<String>,
    claim: Option<String>,
    source: Option<Creds>,
    endpoint: String,
    fips: bool,
    shared: tokio::sync::Mutex<Session>,
    users: tokio::sync::Mutex<IndexMap<String, Arc<tokio::sync::Mutex<Session>>>>,
    client: reqwest::Client,
}

pub struct Lease {
    pub creds: Creds,
    session: Option<String>,
}

impl Role {
    pub fn new(upstream: &str, region: &str, assume: &super::js::Js, source: Option<Creds>, sts_endpoint: Option<&str>) -> Result<Role, String> {
        if region.is_empty() || !region.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-') {
            return Err("region is not a plain AWS region name".into());
        }
        let fips = crate::runtime_env::var("AWS_USE_FIPS_ENDPOINT").ok().as_deref() == Some("true") && sts_endpoint.is_none();
        let host = if fips && !region.starts_with("us-gov-") { "sts-fips" } else { "sts" };
        let endpoint = sts_endpoint.map(str::to_string).unwrap_or_else(|| format!("https://{host}.{region}.amazonaws.com"));
        let client = crate::runtime_env::http_builder().timeout(STS_TIMEOUT).build().map_err(|error| error.to_string())?;
        Ok(Role {
            upstream: upstream.to_string(),
            region: region.to_string(),
            role_arn: assume.get("role_arn").key_string(),
            external_id: assume.get("external_id").as_str().map(str::to_string),
            claim: assume.get("session_name").as_str().map(str::to_string),
            source,
            endpoint,
            fips,
            shared: tokio::sync::Mutex::new(Session::new()),
            users: tokio::sync::Mutex::new(IndexMap::new()),
            client,
        })
    }

    pub async fn shared_creds(&self) -> Result<Creds, String> {
        let mut shared = self.shared.lock().await;
        self.renew(&mut shared, SHARED_SESSION).await.map_err(|error| self.failure(SHARED_SESSION, "the shared session", false, error))
    }

    pub async fn lease(&self, user: Option<(&str, Option<&str>)>) -> Result<Lease, String> {
        let per_user = match (&self.claim, user) {
            (Some(claim), Some((sub, email))) => {
                let value = if claim == "sub" { Some(sub) } else { email };
                let name = value.and_then(session_name).filter(|name| name != SHARED_SESSION);
                let Some(name) = name else {
                    return Err(format!("upstream {}: sub={sub} has no usable {claim} claim for assume_role.session_name (set session_name: sub, or oidc.email_claim); request not sent", self.upstream));
                };
                Some((name, sub.to_string()))
            }
            _ => None,
        };
        match per_user {
            None => {
                let mut shared = self.shared.lock().await;
                match self.renew(&mut shared, SHARED_SESSION).await {
                    Ok(creds) => Ok(Lease { creds, session: None }),
                    Err(error) => {
                        if self.source.is_none() && credential_error(Some(&error.name), &error.message) {
                            evict_ambient(&self.region);
                            *shared = Session::new();
                        }
                        Err(self.failure(SHARED_SESSION, "the shared session", false, error))
                    }
                }
            }
            Some((name, sub)) => {
                let session = {
                    let mut users = self.users.lock().await;
                    match users.get(&name) {
                        Some(session) => session.clone(),
                        None => {
                            if users.len() >= MAX_USERS {
                                users.shift_remove_index(0);
                            }
                            let session = Arc::new(tokio::sync::Mutex::new(Session::new()));
                            users.insert(name.clone(), session.clone());
                            session
                        }
                    }
                };
                let mut held = session.lock().await;
                match self.renew(&mut held, &name).await {
                    Ok(creds) => Ok(Lease { creds, session: Some(name) }),
                    Err(error) => {
                        drop(held);
                        if self.source.is_none() && credential_error(Some(&error.name), &error.message) {
                            evict_ambient(&self.region);
                            let mut users = self.users.lock().await;
                            if users.get(&name).is_some_and(|current| Arc::ptr_eq(current, &session)) {
                                users.shift_remove(&name);
                            }
                        }
                        Err(self.failure(&name, &format!("sub={sub}"), true, error))
                    }
                }
            }
        }
    }

    pub async fn invalidate(&self, lease: &Lease) -> bool {
        match &lease.session {
            None => {
                let mut shared = self.shared.lock().await;
                if shared.created.elapsed() < INVALIDATE_AFTER {
                    return false;
                }
                *shared = Session::new();
                true
            }
            Some(name) => {
                let mut users = self.users.lock().await;
                let old = match users.get(name) {
                    Some(session) => session.lock().await.created.elapsed() >= INVALIDATE_AFTER,
                    None => false,
                };
                if old {
                    users.shift_remove(name);
                }
                old
            }
        }
    }

    fn failure(&self, name: &str, whom: &str, per_user: bool, error: AwsError) -> String {
        let message = if per_user { error.message.replace(name, "<session>") } else { error.message };
        let check = if error.name == "EndpointError" {
            "for FIPS endpoints set AWS_USE_FIPS_ENDPOINT=true in the gateway's environment (not use_fips_endpoint in an AWS config file) and unset AWS_ENDPOINT_URL and AWS_ENDPOINT_URL_STS. Dual-stack endpoints are not supported here: unset AWS_USE_DUALSTACK_ENDPOINT".to_string()
        } else {
            format!(
                "the gateway's AWS identity has sts:AssumeRole on that role, the role's trust policy trusts that identity, with the same external ID as external_id if it requires one, and {} is reachable",
                if self.fips { format!("the regional STS FIPS endpoint for {}", self.region) } else { self.endpoint.clone() }
            )
        };
        format!("upstream {}: sts:AssumeRole on {} for {whom} failed ({}: {message}); request not sent; the gateway's own credentials were not used instead. Check: {check}.", self.upstream, self.role_arn, error.name)
    }

    async fn renew(&self, session: &mut Session, name: &str) -> Result<Creds, AwsError> {
        if let Some((creds, expires)) = &session.creds {
            let left = (*expires - chrono::Utc::now()).to_std().unwrap_or_default();
            if left >= RENEW_BEFORE {
                return Ok(creds.clone());
            }
        }
        let fresh = self.assume(name).await?;
        session.creds = Some(fresh.clone());
        Ok(fresh.0)
    }

    async fn assume(&self, name: &str) -> Result<(Creds, chrono::DateTime<chrono::Utc>), AwsError> {
        let source = match &self.source {
            Some(creds) => creds.clone(),
            None => ambient().map_err(|message| AwsError { name: "CredentialsProviderError".into(), message, status: None })?,
        };
        Self::assume_role(&self.client, &self.endpoint, &self.region, &source, &self.role_arn, name, self.external_id.as_deref()).await
    }

    pub(crate) async fn assume_role(
        client: &reqwest::Client,
        endpoint: &str,
        region: &str,
        source: &Creds,
        role_arn: &str,
        name: &str,
        external_id: Option<&str>,
    ) -> Result<(Creds, chrono::DateTime<chrono::Utc>), AwsError> {
        let mut form = reqwest::Url::parse("http://localhost/").expect("static URL");
        {
            let mut pairs = form.query_pairs_mut();
            pairs.append_pair("Action", "AssumeRole").append_pair("Version", "2011-06-15").append_pair("RoleArn", role_arn).append_pair("RoleSessionName", name);
            if let Some(external) = external_id {
                pairs.append_pair("ExternalId", external);
            }
        }
        let payload = form.query().unwrap_or("").as_bytes().to_vec();
        let url = format!("{}/", endpoint.trim_end_matches('/'));
        let headers = vec![("content-type".to_string(), "application/x-www-form-urlencoded".to_string())];
        let signed = signed_headers(source, region, "sts", &url, &headers, &payload).map_err(|message| AwsError { name: "Error".into(), message, status: None })?;
        let mut request = client.post(&url).body(payload);
        for (name, value) in headers.iter().chain(signed.iter()) {
            request = request.header(name.as_str(), value.as_str());
        }
        let response = request.send().await.map_err(|error| AwsError { name: if error.is_timeout() { "TimeoutError".into() } else { "Error".into() }, message: super::upstream::fetch_error(&error), status: None })?;
        let status = response.status().as_u16();
        let text = response.text().await.unwrap_or_default();
        if status >= 300 {
            return Err(AwsError {
                name: xml_field(&text, "Code").unwrap_or_else(|| "Unknown".into()),
                message: xml_field(&text, "Message").unwrap_or_else(|| format!("UnknownError: {status}")),
                status: Some(status),
            });
        }
        let field = |tag: &str| xml_field(&text, tag).ok_or_else(|| AwsError { name: "Error".into(), message: format!("STS AssumeRole answer had no {tag}"), status: Some(status) });
        let creds = Creds { access_key: field("AccessKeyId")?, secret_key: field("SecretAccessKey")?, session_token: Some(field("SessionToken")?) };
        let expires = chrono::DateTime::parse_from_rfc3339(&field("Expiration")?).map(|at| at.with_timezone(&chrono::Utc)).unwrap_or_else(|_| chrono::Utc::now());
        Ok((creds, expires))
    }
}

pub fn count_model(model: &str) -> Option<String> {
    const PREFIXES: [&str; 7] = ["us", "eu", "apac", "jp", "au", "us-gov", "global"];
    let id = if model.starts_with("arn:") { model.rsplit_once('/').map_or(model, |(_, last)| last) } else { model };
    let prefix = PREFIXES.iter().find(|prefix| id.starts_with(&format!("{prefix}.anthropic.")));
    let id = match prefix {
        Some(prefix) => &id[prefix.len() + 1..],
        None => id,
    };
    id.starts_with("anthropic.").then(|| id.to_string())
}

const COUNT_BETAS: [&str; 3] = ["claude-code-20250219", "context-management-2025-06-27", "oauth-2025-04-20"];

#[derive(Default)]
pub struct Counter {
    working: Mutex<std::collections::HashSet<String>>,
    blackout: Mutex<HashMap<String, Instant>>,
}

pub enum Signer {
    Bearer(String),
    Creds(Creds),
}

impl Counter {
    #[allow(clippy::too_many_arguments)]
    pub async fn count(&self, client: &reqwest::Client, upstream: &str, base_url: &str, region: &str, explicit_base: bool, wire: &str, body: Map<String, Value>, signer: impl Future<Output = Result<Signer, String>>, allow_loopback: bool) -> Option<u64> {
        let model = count_model(wire)?;
        if self.blackout.lock().unwrap().get(&model).is_some_and(|until| Instant::now() < *until) {
            return None;
        }
        let mut body = body;
        let tools = body.remove("tools");
        let betas = body.remove("anthropic_beta");
        if let Some(Value::Array(tools)) = tools.filter(|tools| tools.as_array().is_some_and(|list| !list.is_empty())) {
            body.insert("tools".into(), Value::Array(tools));
        }
        let kept: Vec<Value> = betas.and_then(|betas| betas.as_array().cloned()).unwrap_or_default().into_iter().filter(|beta| COUNT_BETAS.contains(&beta.as_str().unwrap_or(""))).collect();
        if !kept.is_empty() {
            body.insert("anthropic_beta".into(), Value::Array(kept));
        }
        let mut inner = Map::new();
        inner.insert("anthropic_version".into(), json!("bedrock-2023-05-31"));
        inner.extend(body);
        let encoded = base64::engine::general_purpose::STANDARD.encode(Value::Object(inner).to_string());
        let payload = json!({"input": {"invokeModel": {"body": encoded}}}).to_string().into_bytes();
        let path_model: String = model.bytes().map(|byte| if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) { (byte as char).to_string() } else { format!("%{byte:02X}") }).collect();
        let url = format!("{}/model/{path_model}/count-tokens", base_url.trim_end_matches('/'));
        let outcome = tokio::time::timeout(Duration::from_secs(10), async {
            let headers = vec![("content-type".to_string(), "application/json".to_string())];
            let mut all = headers.clone();
            match signer.await.map_err(|message| AwsError { name: "CredentialsProviderError".into(), message, status: None })? {
                Signer::Bearer(token) => all.push(("authorization".into(), format!("Bearer {token}"))),
                Signer::Creds(creds) => all.extend(signed_headers(&creds, region, "bedrock", &url, &headers, &payload).map_err(|message| AwsError { name: "Error".into(), message, status: None })?),
            }
            let mut request = client.post(&url).body(payload.clone());
            for (name, value) in &all {
                request = request.header(name.as_str(), value.as_str());
            }
            let response = super::upstream::checked(client, request, &url, allow_loopback).await.map_err(|message| AwsError { name: "Error".into(), message, status: None })?;
            let status = response.status().as_u16();
            let kind = response.headers().get("x-amzn-errortype").and_then(|value| value.to_str().ok()).map(|value| value.split(':').next().unwrap_or("").to_string());
            let text = response.text().await.unwrap_or_default();
            let parsed: Option<Value> = serde_json::from_str(&text).ok();
            if status >= 300 {
                let name = kind.filter(|kind| !kind.is_empty()).or_else(|| parsed.as_ref().and_then(|value| value.get("__type")).and_then(Value::as_str).map(|kind| kind.rsplit('#').next().unwrap_or(kind).to_string())).unwrap_or_else(|| "Unknown".into());
                let message = parsed.as_ref().and_then(|value| value.get("message").or_else(|| value.get("Message"))).and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| "UnknownError".to_string());
                return Err(AwsError { name, message, status: Some(status) });
            }
            let Some(parsed) = parsed else { return Err(AwsError { name: "SyntaxError".into(), message: "Unexpected token".into(), status: Some(status) }) };
            parsed.get("inputTokens").and_then(Value::as_u64).ok_or_else(|| AwsError { name: "Error".into(), message: "the answer had no inputTokens".into(), status: None })
        })
        .await
        .unwrap_or_else(|_| Err(AwsError { name: "Error".into(), message: "no answer in 10 s".into(), status: None }));
        match outcome {
            Ok(tokens) => {
                let back = self.blackout.lock().unwrap().remove(&model).is_some();
                self.working.lock().unwrap().insert(model.clone());
                if back {
                    log("info", &format!("upstream {upstream}: AWS CountTokens works again for {model}"));
                }
                Some(tokens)
            }
            Err(error) => {
                let shown = if error.name == "SyntaxError" || error.name == "Unknown" {
                    "the answer was not from AWS".to_string()
                } else {
                    let first = error.message.lines().next().unwrap_or("");
                    super::upstream::cut(first.strip_suffix('.').unwrap_or(first), 1000)
                };
                let described = match error.status {
                    Some(status) => format!("HTTP {status}: {shown}"),
                    None => shown.clone(),
                };
                let known = self.working.lock().unwrap().contains(&model);
                if known && ((error.status == Some(400) && error.name == "ValidationException") || matches!(error.status, Some(413 | 429))) {
                    log("debug", &format!("upstream {upstream}: AWS CountTokens failed for {model} for one request ({described})"));
                    return None;
                }
                static UNCOUNTED: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?i)^The provided model doesn['\x{2019}]?t support counting tokens").expect("static regex"));
                let hint = if error.name == "AccessDeniedException" {
                    " Check that the identity that signs this upstream's Bedrock calls has bedrock:CountTokens."
                } else if error.name == "ValidationException" && UNCOUNTED.is_match(&shown) {
                    " AWS does not count this model on bedrock-runtime (it counts some newer Claude models only on bedrock-mantle). This is not a missing permission, and it holds until AWS counts this model on bedrock-runtime."
                } else if error.name == "ValidationException" {
                    " AWS refused the model or the request body, so this is not a missing permission."
                } else if explicit_base {
                    " Check that the proxy at base_url passes /model/{id}/count-tokens."
                } else {
                    ""
                };
                let repeated = self.blackout.lock().unwrap().contains_key(&model);
                let minutes = COUNT_BLACKOUT.as_secs() / 60;
                log(
                    if repeated { "debug" } else { "warn" },
                    &format!("upstream {upstream}: AWS CountTokens failed for {model} ({described}). Model requests are not affected. For the next {minutes} minutes, count_tokens for this model goes to the next upstream. If there is none, the client gets a 501, and Claude Code counts with a billed model request or estimates locally. After {minutes} minutes, the gateway asks AWS again on the next count.{hint}"),
                );
                self.blackout.lock().unwrap().insert(model.clone(), Instant::now() + COUNT_BLACKOUT);
                self.working.lock().unwrap().remove(&model);
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_names_escape_and_shorten_like_jf() {
        assert_eq!(session_name("dev@example.com").as_deref(), Some("dev@example.com"));
        assert_eq!(session_name("Ana María").as_deref(), Some("Ana=20Mar=C3=ADa"));
        assert_eq!(session_name("a"), None);
        let long = "x".repeat(70);
        let name = session_name(&long).unwrap();
        assert_eq!(name.len(), 64);
        assert!(name.starts_with(&"x".repeat(42)) && name[42..].starts_with("=-"));
    }

    #[test]
    fn count_tokens_takes_the_base_anthropic_id() {
        assert_eq!(count_model("us.anthropic.claude-sonnet-4-5-20250929-v1:0").as_deref(), Some("anthropic.claude-sonnet-4-5-20250929-v1:0"));
        assert_eq!(count_model("arn:aws:bedrock:us-east-1:123:inference-profile/global.anthropic.claude-opus-4-6-v1").as_deref(), Some("anthropic.claude-opus-4-6-v1"));
        assert_eq!(count_model("my-custom-model"), None);
    }

    #[test]
    fn expired_credentials_are_recognised() {
        assert!(credential_error(Some("ExpiredTokenException"), "The security token included in the request is expired"));
        assert!(credential_error(None, "The request signature we calculated does not match the signature you provided"));
        assert!(!credential_error(Some("AccessDenied"), "User is not authorized"));
    }
}
