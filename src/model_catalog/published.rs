use base64::Engine;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};

pub(crate) const HOSTED_URL: &str = "https://downloads.claude.ai/model-catalog/v1/catalog.json";
const SIDECAR_SUFFIX: &str = ".raw-sig.json";
pub(crate) const SIGNING_CONTEXT: &[u8] = b"claude-code-model-catalog-v1\0";
const RELEASE_ROOT_ID: &str = "claude-code-release-signing-key";
const RELEASE_ROOT_SPKI: &str = "MIICIjANBgkqhkiG9w0BAQEFAAOCAg8AMIICCgKCAgEAp28rSV5I8HmK8CK9GixBUZR/gtJxeOCsRXO4EJiej40jzBmQA3cWXGosVO82ZfFsRKVTtMC5iB/HH9sxjncrmYNWGroJNbx29m/FgYQBgkCXT4AfFl6rnnXqRGLZOerj/4AqE4yQ1GZbhBgR55Z7ro0ieKK8RHYUspBKAFHyWRhCCz6THW6YRbf0p/hG/08TOY6Sj3cJ7/AEoTRf9ZmVNX1k0KvbUSiVGpGY9OIHWgxRJUF2pArU4o/hk+sqGAgEUh8Bjvjwvz6+quLXPg+y0Y8Ugb1Fg6BUppam/zydYY/Q/+yNjnuF154gD1jEeeir8R5czs6zUHSbo2yXUpAsIdWYo5End8vGsluVmFExnUWm/fTVMGoM5Wm3v1VRepMydEnJ+atz4oQdmPQcKNAip5GJO2uyk++xFr9CpKvlR5jral92toYV/m+mur3va8ydamWBo/qG7/wt0sdS81IwH6lcu0SQ39rgKD+bdoPLv05EqVMYTFRI2QZEsWGYTMs0DOrfCIJFH50qyD0x4sWw1gEWeG3jDgY8cj2StZz+zjqzUd05CibcCzEAGm1EQg5y9D40tIsAU1OI7bpgQ9V0lC8lrqE7zJY66UK9Z1daA8jrdDi6migNjHFrXfT3V4QvMthCIO05q05SS3x2G3ZpIgmI+CePUPB1pDf+lhPkU1MCAwEAAQ==";
pub(crate) const MANAGED_ROOT_ID: &str = "managed-model-catalog-public-key";
const MANAGED_KEY_MIN_BITS: usize = 2048;
const DOCUMENT_MAX: usize = 2_097_152;
const SIDECAR_MAX: usize = 16_384;
const FETCH_TIMEOUT_MS: u64 = 10_000;
const MAX_REDIRECTS: usize = 21;
const SCHEMA_VERSION: f64 = 1.0;
const FLOOR_FILE: &str = "published-floor.json";
const FLOOR_FORMAT: f64 = 1.0;
const FLOOR_KEEP: usize = 32;
const FLOOR_MAX: usize = 65_536;
const CACHE_FORMAT: f64 = 2.0;
const STALE_MS: f64 = 3_600_000.0;
const STALE_JITTER: f64 = 0.1;
const CACHE_MAX: usize = DOCUMENT_MAX * 3 + SIDECAR_MAX + 4096;
const HEADLESS_WAIT_MS: u64 = 1500;
const INTERACTIVE_WAIT_MS: u64 = 2000;
const BACKOFF_BASE_MS: f64 = 30_000.0;
const BACKOFF_MAX_MS: f64 = 3_600_000.0;
const BACKOFF_JITTER: f64 = 0.1;
const SLOW_FETCH_MS: u64 = 2000;
const SEED: &str = include_str!("seed.json");

static PENDING_LOG: Mutex<Option<Vec<String>>> = Mutex::new(Some(Vec::new()));

fn log(message: impl Into<String>) {
    let message = message.into();
    let mut pending = PENDING_LOG.lock().unwrap_or_else(|error| error.into_inner());
    match pending.as_mut() {
        Some(lines) => lines.push(message),
        None => {
            drop(pending);
            crate::skills::debug_log_line(&message);
        }
    }
}

pub fn flush_log() {
    let lines = PENDING_LOG.lock().unwrap_or_else(|error| error.into_inner()).take().unwrap_or_default();
    for line in lines {
        crate::skills::debug_log_line(&line);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Hosted,
    CustomUrl,
    File,
}

impl Kind {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Kind::Hosted => "hosted",
            Kind::CustomUrl => "custom_url",
            Kind::File => "file",
        }
    }

    fn from_name(name: &str) -> Option<Kind> {
        match name {
            "hosted" => Some(Kind::Hosted),
            "custom_url" => Some(Kind::CustomUrl),
            "file" => Some(Kind::File),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Root {
    pub id: String,
    pub spki: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Trust {
    CompiledRoots(Vec<Root>),
    ManagedKey(Vec<Root>),
    Untrusted(&'static str),
}

impl Trust {
    fn roots(&self) -> Option<&[Root]> {
        match self {
            Trust::CompiledRoots(roots) | Trust::ManagedKey(roots) => Some(roots),
            Trust::Untrusted(_) => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Source {
    pub kind: Kind,
    pub url: String,
    pub trust: Trust,
    pub cache_key: String,
}

pub(crate) fn compiled_roots() -> Vec<Root> {
    let spki = base64::engine::general_purpose::STANDARD.decode(RELEASE_ROOT_SPKI).unwrap_or_default();
    vec![Root { id: RELEASE_ROOT_ID.into(), spki }]
}

pub(crate) fn root_kind(root_id: Option<&str>) -> Option<&'static str> {
    root_id.map(|id| if id == MANAGED_ROOT_ID { "managed_key" } else { "compiled_roots" })
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct SourceSettings {
    url: Option<String>,
    public_key: Option<String>,
}

fn trimmed(value: Option<&str>) -> Option<String> {
    value.map(str::trim).filter(|value| !value.is_empty()).map(str::to_string)
}

fn policy_source_settings() -> SourceSettings {
    let policy = |key: &str| {
        crate::config::setting_by_source(key)
            .into_iter()
            .find(|(source, _)| source == "policySettings")
            .and_then(|(_, value)| trimmed(value.as_str()))
    };
    SourceSettings { url: policy("modelCatalogUrl"), public_key: policy("modelCatalogPublicKey") }
}

fn admin_source_settings() -> SourceSettings {
    let settings = policy_source_settings();
    if settings == SourceSettings::default() {
        return settings;
    }
    if !crate::managed_settings::policy_origin_trusted() {
        let origin = crate::managed_settings::policy_origin();
        let unconfirmed = if origin == Some("remote") { ", unconfirmed by the server" } else { "" };
        log(format!(
            "[publishedCatalog] ignoring managed model-catalog source settings from a non-admin policy origin ({}{unconfirmed})",
            origin.unwrap_or("none")
        ));
        return SourceSettings::default();
    }
    settings
}

pub(crate) fn unconfirmed_remote_source() -> bool {
    policy_source_settings() != SourceSettings::default()
        && crate::managed_settings::policy_origin() == Some("remote")
        && !crate::managed_settings::remote_verified()
}

fn unconfirmed_remote_file_source() -> bool {
    unconfirmed_remote_source()
        && policy_source_settings().url.and_then(|url| reqwest::Url::parse(&url).ok()).is_some_and(|url| kind_of(&url) == Some(Kind::File))
}

fn env_url() -> Option<String> {
    trimmed(crate::runtime_env::var("CLAUDE_CODE_MODEL_CATALOG_URL").ok().as_deref())
}

fn file_source() -> bool {
    admin_source_settings()
        .url
        .or_else(env_url)
        .and_then(|url| reqwest::Url::parse(&url).ok())
        .is_some_and(|url| kind_of(&url) == Some(Kind::File))
}

fn managed_url_off_anthropic() -> bool {
    admin_source_settings().url.is_some_and(|url| !anthropic_host(&url))
}

fn host_of(url: &str) -> String {
    let full = if url.starts_with("//") { format!("https:{url}") } else { url.to_string() };
    let host = match reqwest::Url::parse(&full) {
        Ok(parsed) => parsed.host_str().unwrap_or("").to_string(),
        Err(_) => url.split(['/', ':']).next().unwrap_or(url).to_string(),
    };
    host.strip_suffix('.').map(str::to_string).unwrap_or(host)
}

fn anthropic_host(url: &str) -> bool {
    let host = host_of(url).to_ascii_lowercase();
    ["anthropic.com", "claude.ai", "claude.com"].iter().any(|domain| host == *domain || host.ends_with(&format!(".{domain}")))
}

fn downloads_host(url: &str) -> bool {
    let host = host_of(url).to_ascii_lowercase();
    host == "downloads.claude.ai" || host.ends_with(".downloads.claude.ai")
}

fn kind_of(url: &reqwest::Url) -> Option<Kind> {
    match url.scheme() {
        "file" => matches!(url.host_str(), None | Some("") | Some("localhost")).then_some(Kind::File),
        "https" | "http" => Some(if url.as_str() == HOSTED_URL { Kind::Hosted } else { Kind::CustomUrl }),
        _ => None,
    }
}

pub(crate) fn cache_key(url: &str) -> String {
    hex(&Sha256::digest(url.as_bytes()))[..32].to_string()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn spki_pem(text: &str) -> Option<Vec<u8>> {
    let text = text.trim();
    let body = text.strip_prefix("-----BEGIN PUBLIC KEY-----")?.strip_suffix("-----END PUBLIC KEY-----")?;
    let compact: String = body.chars().filter(|c| !c.is_whitespace()).collect();
    let valid = !compact.is_empty() && {
        let digits = compact.trim_end_matches('=');
        !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'+' || byte == b'/')
    };
    if !valid {
        return None;
    }
    let der = base64::engine::general_purpose::STANDARD.decode(&compact).ok()?;
    (!der.is_empty() && base64::engine::general_purpose::STANDARD.encode(&der) == compact).then_some(der)
}

pub(crate) fn managed_key(pem: &str) -> Result<Vec<u8>, &'static str> {
    let der = spki_pem(pem).ok_or("not_spki_pem")?;
    let key = crate::gateway::pem::spki(&der).ok_or("not_spki_pem")?;
    if key.kind != "rsa" {
        return Err("not_rsa");
    }
    match key.rsa {
        Some(rsa) if rsa.bits() >= MANAGED_KEY_MIN_BITS => Ok(der),
        _ => Err("modulus_too_short"),
    }
}

fn trust_for(kind: Kind, settings: &SourceSettings) -> Trust {
    let Some(public_key) = settings.public_key.as_deref().filter(|_| kind != Kind::Hosted) else {
        return Trust::CompiledRoots(compiled_roots());
    };
    if settings.url.is_none() {
        log("[publishedCatalog] a managed catalog public key is set but no managed catalog URL is; the env-named URL verifies against the compiled roots only");
        return Trust::CompiledRoots(compiled_roots());
    }
    match managed_key(public_key) {
        Err(reason) => {
            log(format!(
                "[publishedCatalog] the managed catalog public key is not a PEM SPKI RSA public key of at least {MANAGED_KEY_MIN_BITS} bits ({reason}); custom source refused"
            ));
            Trust::Untrusted("invalid_public_key")
        }
        Ok(der) => {
            let mut roots = compiled_roots();
            roots.push(Root { id: MANAGED_ROOT_ID.into(), spki: der });
            Trust::ManagedKey(roots)
        }
    }
}

pub(crate) fn resolve_source(ignore_env_url: bool) -> Result<Source, &'static str> {
    let settings = admin_source_settings();
    let url = if ignore_env_url { settings.url.clone() } else { settings.url.clone().or_else(env_url) }.unwrap_or_else(|| HOSTED_URL.to_string());
    let Ok(parsed) = reqwest::Url::parse(&url) else {
        log("[publishedCatalog] configured catalog URL is not a URL; published path off");
        return Err("invalid_url");
    };
    let Some(kind) = kind_of(&parsed) else {
        log(format!("[publishedCatalog] configured catalog URL has unsupported scheme {}:; published path off", parsed.scheme()));
        return Err("invalid_url");
    };
    if kind != Kind::File && crate::permissions::local_hosts::loopback_or_metadata(parsed.host_str().unwrap_or("")) {
        log("[publishedCatalog] configured catalog URL names a loopback or metadata host; published path off");
        return Err("invalid_url");
    }
    let url = parsed.to_string();
    Ok(Source { kind, trust: trust_for(kind, &settings), cache_key: cache_key(&url), url })
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Fetched {
    Ok { document: Vec<u8>, sidecar: Value, has_sidecar: bool, etag: Option<String> },
    NotModified,
    Error { reason: &'static str },
}

fn valid_etag(value: &str) -> bool {
    let bytes = value.as_bytes();
    if value.is_empty() || bytes.len() > 256 {
        return false;
    }
    let inner = value.strip_prefix("W/").unwrap_or(value);
    let Some(quoted) = inner.strip_prefix('"').and_then(|rest| rest.strip_suffix('"')) else { return false };
    quoted.chars().all(|c| c == '!' || ('#'..='~').contains(&c) || ('\u{80}'..='\u{ff}').contains(&c))
}

fn parse_json(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).unwrap_or(Value::Null)
}

fn sidecar_url(url: &reqwest::Url) -> reqwest::Url {
    let mut sidecar = url.clone();
    let path = format!("{}{SIDECAR_SUFFIX}", url.path());
    sidecar.set_path(&path);
    sidecar
}

fn redirect_allowed(start: &reqwest::Url, hop: &reqwest::Url) -> bool {
    let pinned_downloads = downloads_host(start.as_str());
    let https = start.scheme().eq_ignore_ascii_case("https");
    let host = hop.host_str().unwrap_or("").to_ascii_lowercase();
    let same_origin = start.origin().is_tuple() && start.origin() == hop.origin();
    let scheme_ok = if https { hop.scheme() == "https" } else { same_origin || hop.scheme() == "https" };
    !host.is_empty()
        && (if pinned_downloads { downloads_host(hop.as_str()) } else { !anthropic_host(hop.as_str()) })
        && scheme_ok
        && (same_origin || !crate::permissions::local_hosts::loopback_or_metadata(&host))
}

#[derive(Debug)]
enum Failure {
    Timeout,
    Network,
    TooLarge,
}

impl Failure {
    fn reason(&self) -> &'static str {
        match self {
            Failure::Timeout => "timeout",
            Failure::Network => "network",
            Failure::TooLarge => "too_large",
        }
    }
}

struct Response {
    status: u16,
    body: Vec<u8>,
    etag: Option<String>,
}

async fn get(client: &reqwest::Client, start: &reqwest::Url, headers: &[(&str, String)], max: usize) -> Result<Response, Failure> {
    let mut hop = start.clone();
    let mut redirects = 0;
    let response = loop {
        let mut request = client
            .get(hop.clone())
            .header(reqwest::header::ACCEPT, "application/json, text/plain, */*")
            .header(reqwest::header::USER_AGENT, "axios/1.15.2");
        for (name, value) in headers {
            request = request.header(*name, value.as_str());
        }
        let response = request.send().await.map_err(|error| if error.is_timeout() { Failure::Timeout } else { Failure::Network })?;
        if matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
            if let Some(location) = response.headers().get(reqwest::header::LOCATION) {
                if redirects >= MAX_REDIRECTS {
                    return Err(Failure::Network);
                }
                let next = location.to_str().ok().and_then(|location| hop.join(location).ok()).filter(|next| redirect_allowed(start, next));
                let Some(next) = next else {
                    log("[publishedCatalog] redirect refused: a hop left the host the request was pinned to");
                    return Err(Failure::Network);
                };
                hop = next;
                redirects += 1;
                continue;
            }
        }
        break response;
    };
    let status = response.status().as_u16();
    let etag = response.headers().get(reqwest::header::ETAG).and_then(|value| value.to_str().ok()).filter(|value| valid_etag(value)).map(str::to_string);
    if response.content_length().is_some_and(|size| size > max as u64) {
        return Err(Failure::TooLarge);
    }
    let mut response = response;
    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if body.len() + chunk.len() > max {
                    return Err(Failure::TooLarge);
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(error) if error.is_timeout() => return Err(Failure::Timeout),
            Err(_) => return Err(Failure::Network),
        }
    }
    Ok(Response { status, body, etag })
}

fn fetch_http(source: &Source, etag: Option<&str>) -> Fetched {
    let Ok(start) = reqwest::Url::parse(&source.url) else { return Fetched::Error { reason: "exception" } };
    let sidecar = sidecar_url(&start);
    let etag = etag.map(str::to_string);
    let outcome = std::thread::spawn(move || -> Result<Fetched, Failure> {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|_| Failure::Network)?;
        runtime.block_on(async {
            let client = crate::onboarding::provider::extra_roots(crate::runtime_env::http_builder())
                .redirect(reqwest::redirect::Policy::none())
                .timeout(std::time::Duration::from_millis(FETCH_TIMEOUT_MS))
                .build()
                .map_err(|_| Failure::Network)?;
            let conditional: Vec<(&str, String)> = etag.iter().map(|etag| ("If-None-Match", etag.clone())).collect();
            let (document, signature) = tokio::join!(get(&client, &start, &conditional, DOCUMENT_MAX), get(&client, &sidecar, &[], SIDECAR_MAX));
            let document = document?;
            if document.status == 304 && etag.is_some() {
                log("[publishedCatalog] fetch: not modified");
                return Ok(Fetched::NotModified);
            }
            if !(200..300).contains(&document.status) {
                log(format!("[publishedCatalog] fetch: HTTP {}", document.status));
                return Ok(Fetched::Error { reason: "http_status" });
            }
            let signature = signature?;
            let (sidecar, has_sidecar) = if (200..300).contains(&signature.status) {
                (parse_json(&signature.body), true)
            } else {
                log(format!("[publishedCatalog] sidecar fetch: HTTP {}", signature.status));
                (Value::Null, false)
            };
            log(format!(
                "[publishedCatalog] fetch ok: {} bytes{}",
                document.body.len(),
                if has_sidecar { ", sidecar present" } else { ", no sidecar" }
            ));
            Ok(Fetched::Ok {
                document: document.body,
                sidecar,
                has_sidecar,
                etag: document.etag,
            })
        })
    })
    .join()
    .unwrap_or(Err(Failure::Network));
    match outcome {
        Ok(fetched) => fetched,
        Err(failure) => {
            log(format!("[publishedCatalog] fetch failed: {}", if matches!(failure, Failure::Timeout) { "timeout" } else { "http" }));
            Fetched::Error { reason: failure.reason() }
        }
    }
}

fn read_capped(path: &std::path::Path, max: usize) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use crate::platform::OpenOptionsExt;
        options.custom_flags(crate::platform::O_NOFOLLOW);
    }
    let mut bytes = Vec::new();
    options.open(path)?.take(max as u64 + 1).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn fetch_file(source: &Source) -> Fetched {
    let Some(path) = reqwest::Url::parse(&source.url).ok().and_then(|url| url.to_file_path().ok()) else {
        return Fetched::Error { reason: "read_failed" };
    };
    let document = match read_capped(&path, DOCUMENT_MAX) {
        Ok(bytes) => bytes,
        Err(error) => {
            let missing = error.kind() == std::io::ErrorKind::NotFound;
            log(format!("[publishedCatalog] file read failed{}", if missing { " (no such file)" } else { "" }));
            return Fetched::Error { reason: "read_failed" };
        }
    };
    if document.len() > DOCUMENT_MAX {
        return Fetched::Error { reason: "too_large" };
    }
    let mut sidecar_path = path.into_os_string();
    sidecar_path.push(SIDECAR_SUFFIX);
    let (sidecar, has_sidecar) = match read_capped(std::path::Path::new(&sidecar_path), SIDECAR_MAX) {
        Ok(bytes) if bytes.len() <= SIDECAR_MAX => (parse_json(&bytes), true),
        Ok(_) => (Value::Null, false),
        Err(error) => {
            if error.kind() != std::io::ErrorKind::NotFound {
                log("[publishedCatalog] sidecar read failed");
            }
            (Value::Null, false)
        }
    };
    log(format!(
        "[publishedCatalog] file read ok: {} bytes{}",
        document.len(),
        if has_sidecar { ", sidecar present" } else { ", no sidecar" }
    ));
    Fetched::Ok { document, sidecar, has_sidecar, etag: None }
}

pub(crate) fn fetch(source: &Source, etag: Option<&str>) -> Fetched {
    match source.kind {
        Kind::File => fetch_file(source),
        Kind::Hosted | Kind::CustomUrl => fetch_http(source, etag),
    }
}

pub(crate) fn verify(document: &[u8], sidecar: &Value, roots: &[Root], context: &[u8]) -> Result<String, &'static str> {
    let fields = sidecar.as_object().ok_or("sidecar_invalid")?;
    let signature = fields.get("signature").and_then(Value::as_str).filter(|text| !text.is_empty());
    let key_hash = fields.get("publicKeySha256").and_then(Value::as_str).filter(|hash| hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)));
    let shaped = fields.get("schema").and_then(Value::as_f64) == Some(1.0)
        && fields.get("algorithm").and_then(Value::as_str) == Some("RSASSA-PKCS1-v1_5-SHA512");
    let (Some(signature), Some(key_hash), true) = (signature, key_hash, shaped) else { return Err("sidecar_invalid") };
    let decoded = base64::engine::general_purpose::STANDARD.decode(signature).ok().filter(|bytes| !bytes.is_empty()).ok_or("sidecar_invalid")?;
    if base64::engine::general_purpose::STANDARD.encode(&decoded) != signature {
        return Err("sidecar_invalid");
    }
    let root = roots.iter().find(|root| hex(&Sha256::digest(&root.spki)) == key_hash).ok_or("unknown_key")?;
    let public = match crate::gateway::pem::spki(&root.spki) {
        Some(key) if key.kind == "rsa" && key.rsa.is_some() => key.public_key,
        _ => {
            log(format!("[publishedCatalog] trust root {} is not an importable RSA key: DataError", root.id));
            return Err("key_unusable");
        }
    };
    let mut message = Vec::with_capacity(context.len() + document.len());
    message.extend_from_slice(context);
    message.extend_from_slice(document);
    ring::signature::UnparsedPublicKey::new(&ring::signature::RSA_PKCS1_2048_8192_SHA512, public)
        .verify(&message, &decoded)
        .map(|_| root.id.clone())
        .map_err(|_| "bad_signature")
}

enum Rule {
    Any,
    Str,
    StrMax(usize),
    Version,
    Num,
    Int,
    NonNegInt,
    PosInt,
    PosNum,
    Range(f64, f64),
    Bool,
    Literal(Value),
    Array(Box<Rule>),
    Record(Box<Rule>),
    Object(Vec<(&'static str, Rule)>, bool),
    Optional(Box<Rule>),
    Nullish(Box<Rule>),
    Catch(Box<Rule>, Option<Value>),
    Drop,
    Custom(fn(Option<&Value>) -> Result<Option<Value>, ()>),
}

use Rule::*;

fn opt(rule: Rule) -> Rule {
    Optional(Box::new(rule))
}

fn nullish(rule: Rule) -> Rule {
    Nullish(Box::new(rule))
}

fn catch(rule: Rule, value: Option<Value>) -> Rule {
    Catch(Box::new(rule), value)
}

fn array(rule: Rule) -> Rule {
    Array(Box::new(rule))
}

fn record(rule: Rule) -> Rule {
    Record(Box::new(rule))
}

fn loose(fields: Vec<(&'static str, Rule)>) -> Rule {
    Object(fields, true)
}

fn strict(fields: Vec<(&'static str, Rule)>) -> Rule {
    Object(fields, false)
}

fn safe_integer(value: f64) -> bool {
    value.fract() == 0.0 && value.abs() <= 9_007_199_254_740_991.0
}

fn version_text(text: &str) -> bool {
    let parts: Vec<&str> = text.split('.').collect();
    parts.len() == 3 && parts.iter().all(|part| !part.is_empty() && part.len() <= 9 && part.bytes().all(|byte| byte.is_ascii_digit()))
}

fn check(rule: &Rule, input: Option<&Value>) -> Result<Option<Value>, ()> {
    match rule {
        Optional(inner) => match input {
            None => Ok(None),
            Some(_) => check(inner, input),
        },
        Nullish(inner) => match input {
            None => Ok(None),
            Some(Value::Null) => Ok(Some(Value::Null)),
            Some(_) => check(inner, input),
        },
        Catch(inner, fallback) => Ok(check(inner, input).unwrap_or_else(|_| fallback.clone())),
        Drop => Ok(None),
        Custom(parse) => parse(input),
        Any => Ok(input.cloned()),
        _ => {
            let value = input.ok_or(())?;
            let ok = match rule {
                Str => value.is_string(),
                StrMax(max) => value.as_str().is_some_and(|text| text.encode_utf16().count() <= *max),
                Version => value.as_str().is_some_and(version_text),
                Num => value.is_number(),
                Int => value.as_f64().is_some_and(safe_integer),
                NonNegInt => value.as_f64().is_some_and(|number| safe_integer(number) && number >= 0.0),
                PosInt => value.as_f64().is_some_and(|number| safe_integer(number) && number > 0.0),
                PosNum => value.as_f64().is_some_and(|number| number > 0.0),
                Range(min, max) => value.as_f64().is_some_and(|number| number >= *min && number <= *max),
                Bool => value.is_boolean(),
                Literal(expected) => match (expected.as_f64(), value.as_f64()) {
                    (Some(expected), Some(actual)) => expected == actual,
                    _ => expected == value,
                },
                Array(inner) => {
                    let items = value.as_array().ok_or(())?;
                    let mut out = Vec::with_capacity(items.len());
                    for item in items {
                        out.push(check(inner, Some(item))?.unwrap_or(Value::Null));
                    }
                    return Ok(Some(Value::Array(out)));
                }
                Record(inner) => {
                    let entries = value.as_object().ok_or(())?;
                    let mut out = Map::new();
                    for (key, item) in entries {
                        if let Some(parsed) = check(inner, Some(item))? {
                            out.insert(key.clone(), parsed);
                        }
                    }
                    return Ok(Some(Value::Object(out)));
                }
                Object(fields, keep_unknown) => {
                    let entries = value.as_object().ok_or(())?;
                    let mut out = Map::new();
                    for (key, field) in fields {
                        if let Some(parsed) = check(field, entries.get(*key))? {
                            out.insert((*key).to_string(), parsed);
                        }
                    }
                    if *keep_unknown {
                        for (key, item) in entries {
                            if !fields.iter().any(|(name, _)| name == key) {
                                out.insert(key.clone(), item.clone());
                            }
                        }
                    }
                    return Ok(Some(Value::Object(out)));
                }
                _ => false,
            };
            if ok {
                Ok(Some(value.clone()))
            } else {
                Err(())
            }
        }
    }
}

fn notice_rule() -> Rule {
    loose(vec![
        ("title", nullish(Str)),
        ("text", nullish(Str)),
        ("cta", nullish(loose(vec![("copy", nullish(Str)), ("intent", nullish(Str)), ("redirect_hint", nullish(Str))]))),
        ("is_dismissible", nullish(Bool)),
    ])
}

fn option_rule() -> Rule {
    loose(vec![("id", opt(Str)), ("name", opt(Str)), ("description", opt(Str))])
}

fn pricing_rule() -> Rule {
    let price = || Range(0.005, 1e4);
    let tiers = |extra: Vec<(&'static str, Rule)>| {
        let mut fields = vec![("input", price()), ("output", price()), ("cache_write_5m", price()), ("cache_write_1h", price()), ("cache_read", price())];
        fields.extend(extra);
        fields
    };
    let mut fields = tiers(vec![("web_search", price())]);
    fields.push(("long_prompt", opt(strict({
        let mut long = vec![("above_prompt_tokens", PosInt)];
        long.extend(tiers(Vec::new()));
        long
    }))));
    fields.push(("fast", catch(opt(strict(tiers(vec![("web_search", price())]))), None)));
    loose(fields)
}

fn runtime_rule() -> Rule {
    loose(vec![
        ("max_input_tokens", opt(Num)),
        ("max_output_tokens", opt(Num)),
        ("default_output_tokens", opt(Num)),
        ("default_auto_compact_window", catch(opt(Num), None)),
        ("effort_levels", opt(array(Str))),
        ("default_effort", opt(Str)),
        ("capabilities", opt(array(Str))),
        ("family", opt(Str)),
        ("knowledge_cutoff", opt(Str)),
        ("default_for_family", opt(Str)),
        ("fast_default_for_family", opt(Str)),
        (
            "image_limits",
            catch(
                nullish(loose(vec![
                    ("max_width", catch(opt(Num), None)),
                    ("max_height", catch(opt(Num), None)),
                    ("max_image_tokens", catch(opt(Num), None)),
                ])),
                None,
            ),
        ),
        ("eager_input_streaming", catch(nullish(loose(vec![("bedrock", catch(opt(Bool), None)), ("vertex", catch(opt(Bool), None))])), None)),
        ("pricing", catch(nullish(pricing_rule()), None)),
        ("advisor_capability_rank", catch(opt(Int), None)),
        ("effort_cost_index", catch(opt(record(PosNum)), None)),
        ("client_settings", catch(nullish(record(Any)), None)),
    ])
}

fn row_rule() -> Rule {
    loose(vec![
        ("id", Str),
        ("name", opt(Str)),
        ("short_name", opt(Str)),
        ("description", opt(Str)),
        ("section", opt(Str)),
        ("disabled", opt(Bool)),
        ("confidential", opt(Bool)),
        ("early_access", catch(opt(Bool), Some(Value::Bool(true)))),
        ("notice", nullish(notice_rule())),
        ("selection_notice", nullish(notice_rule())),
        ("badge", nullish(loose(vec![("message", opt(Str)), ("variant", opt(Str))]))),
        ("tooltip", nullish(loose(vec![("content", opt(Str))]))),
        ("program_badge", catch(nullish(loose(vec![("message", opt(Str))])), None)),
        ("capabilities", opt(record(Bool))),
        (
            "thinking",
            opt(loose(vec![
                ("type", opt(Str)),
                ("description", opt(Str)),
                ("effort_options", opt(array(option_rule()))),
                ("mode_options", opt(array(option_rule()))),
                ("always_on", opt(Bool)),
            ])),
        ),
        ("fast_mode", opt(loose(Vec::new()))),
        ("hard_limit", opt(Num)),
        ("context_window", opt(Num)),
        ("quick_select", opt(Bool)),
        ("runtime", opt(runtime_rule())),
        ("behaves_as", nullish(Str)),
        ("provider_ids", nullish(record(nullish(Str)))),
        ("offered_on", catch(nullish(array(Str)), None)),
        ("requires_auto_mode", catch(opt(Bool), None)),
        ("safeguard_fallback_by_category", catch(nullish(record(Str)), None)),
        ("safeguard_fallback_notices", opt(Any)),
        ("min_claude_code_version", catch(nullish(Version), Some(Value::Null))),
    ])
}

static ROW: LazyLock<Rule> = LazyLock::new(row_rule);
static DOCUMENT: LazyLock<Rule> = LazyLock::new(document_rule);

const DROPPED_KEEP: usize = 64;

pub(crate) fn id_key(id: &str) -> String {
    let mut out = String::with_capacity(id.len());
    let mut rest = id;
    while let Some(at) = rest.to_ascii_lowercase().find("[1m]").or_else(|| rest.to_ascii_lowercase().find("[2m]")) {
        out.push_str(&rest[..at]);
        rest = &rest[at + 4..];
    }
    out.push_str(rest);
    out.trim().to_lowercase()
}

fn unique(ids: Vec<String>) -> Vec<String> {
    let mut seen = Vec::new();
    for id in ids {
        if !seen.contains(&id) {
            seen.push(id);
        }
    }
    seen
}

fn config_rule(input: Option<&Value>) -> Result<Option<Value>, ()> {
    static BASE: LazyLock<Rule> = LazyLock::new(|| {
        loose(vec![
            ("id", Str),
            ("models", opt(array(Any))),
            ("description", opt(Str)),
            ("auto_compact_window", opt(Num)),
            (
                "provider_alias_targets",
                catch(
                    nullish(record(catch(
                        nullish(loose(vec![("default", catch(nullish(Str), None)), ("per_provider", catch(nullish(record(catch(nullish(Str), None))), None))])),
                        None,
                    ))),
                    None,
                ),
            ),
            ("safeguard_fallback_notices", opt(Any)),
            ("dropped_model_ids", Drop),
            ("dropped_confidential_ids", Drop),
            ("dropped_unidentified_rows", Drop),
        ])
    });
    let Some(Value::Object(mut config)) = check(&BASE, input)? else { return Err(()) };
    let Some(Value::Array(models)) = config.get("models").cloned() else { return Ok(Some(Value::Object(config))) };
    let mut rows = Vec::new();
    let mut dropped = Vec::new();
    let mut confidential = Vec::new();
    let mut unidentified = 0;
    for model in &models {
        if let Ok(Some(row)) = check(&ROW, Some(model)) {
            rows.push(row);
            continue;
        }
        let id = model.get("id").and_then(Value::as_str).filter(|id| !id_key(id).is_empty());
        match id {
            Some(id) if dropped.len() < DROPPED_KEEP => {
                dropped.push(id.to_string());
                if model.get("confidential") == Some(&Value::Bool(true)) {
                    confidential.push(id.to_string());
                }
            }
            _ => unidentified += 1,
        }
    }
    let invalid = models.len() - rows.len();
    if invalid > 0 {
        let surface = config.get("id").and_then(Value::as_str).unwrap_or("");
        log(format!("[servedCatalog] surface {surface}: {invalid} of {} served rows failed row validation", models.len()));
    }
    let dropped = unique(dropped);
    let kept: Vec<String> = dropped.iter().take(DROPPED_KEEP).cloned().collect();
    let confidential: Vec<String> = unique(confidential).into_iter().filter(|id| kept.contains(id)).collect();
    config.insert("models".into(), Value::Array(rows));
    if !kept.is_empty() {
        config.insert("dropped_model_ids".into(), kept.iter().cloned().map(Value::String).collect());
    }
    if !confidential.is_empty() {
        config.insert("dropped_confidential_ids".into(), confidential.into_iter().map(Value::String).collect());
    }
    if unidentified > 0 || dropped.len() > kept.len() {
        config.insert("dropped_unidentified_rows".into(), Value::Bool(true));
    }
    Ok(Some(Value::Object(config)))
}

fn document_rule() -> Rule {
    let state = loose(vec![
        ("id", Str),
        ("model", opt(Str)),
        ("selection_source", opt(Str)),
        ("org_enforced_default_model", opt(Str)),
        ("thinking", opt(Any)),
        ("thinking_by_model", opt(Any)),
    ]);
    let surface = loose(vec![
        ("model_selector_state", opt(array(state))),
        ("model_selector_config", opt(array(Custom(config_rule)))),
        ("organization_uuid", opt(Str)),
        ("resolution", opt(Str)),
    ]);
    loose(vec![
        ("$schema", opt(Str)),
        ("schema_version", Literal(SCHEMA_VERSION.into())),
        ("version", NonNegInt),
        ("issued_at", opt(Str)),
        ("expires_at", opt(Str)),
        ("key_id", opt(Str)),
        ("hold", catch(opt(array(Str)), Some(Value::Array(vec![Value::String("*".into())])))),
        ("surfaces", record(surface)),
    ])
}

pub(crate) fn parse_document(value: &Value) -> Option<Value> {
    check(&DOCUMENT, Some(value)).ok().flatten()
}

fn schema_version(value: &Value) -> Option<f64> {
    value.as_object()?.get("schema_version")?.as_f64()
}

pub(crate) fn instant(text: Option<&str>) -> Option<f64> {
    let text = text?;
    let bytes = text.as_bytes();
    let shaped = bytes.len() >= 20 && {
        let digits = |range: std::ops::Range<usize>| bytes[range].iter().all(u8::is_ascii_digit);
        digits(0..4) && bytes[4] == b'-' && digits(5..7) && bytes[7] == b'-' && digits(8..10) && matches!(bytes[10], b'T' | b't' | b' ') && digits(11..13) && bytes[13] == b':' && digits(14..16) && bytes[16] == b':' && digits(17..19)
    };
    if !shaped {
        return None;
    }
    let mut rest = &text[19..];
    if let Some(fraction) = rest.strip_prefix('.') {
        let count = fraction.bytes().take_while(u8::is_ascii_digit).count();
        if count == 0 {
            return None;
        }
        rest = &fraction[count..];
    }
    let zone_ok = matches!(rest, "Z" | "z") || {
        let zone = rest.as_bytes();
        zone.len() == 6 && matches!(zone[0], b'+' | b'-') && zone[1..3].iter().all(u8::is_ascii_digit) && zone[3] == b':' && zone[4..6].iter().all(u8::is_ascii_digit)
    };
    if !zone_ok {
        return None;
    }
    let normalized = format!("{}T{}", &text[..10], &text[11..]).replace('z', "Z");
    chrono::DateTime::parse_from_rfc3339(&normalized).ok().map(|time| time.timestamp_millis() as f64)
}

pub(crate) fn expired(document: &Value, now: f64) -> bool {
    instant(document.get("expires_at").and_then(Value::as_str)).is_some_and(|at| now >= at)
}

pub(crate) fn held(document: &Value, provider: &str) -> bool {
    document.get("hold").and_then(Value::as_array).is_some_and(|hold| {
        hold.iter().filter_map(Value::as_str).any(|entry| {
            let entry = entry.trim().to_lowercase();
            entry == "*" || entry == provider
        })
    })
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Catalog {
    pub surface: String,
    pub config: Map<String, Value>,
    pub state: Option<Map<String, Value>>,
}

impl Catalog {
    pub(crate) fn rows(&self) -> &[Value] {
        self.config.get("models").and_then(Value::as_array).map_or(&[], Vec::as_slice)
    }
}

pub(crate) fn surface_catalog(document: &Value, surface: &str) -> Option<Catalog> {
    let surfaces = document.get("surfaces")?.as_object()?;
    for name in [surface, "cc"] {
        let Some(entry) = surfaces.get(name) else { continue };
        let find = |key: &str| {
            entry.get(key).and_then(Value::as_array).and_then(|items| items.iter().find(|item| item.get("id").and_then(Value::as_str) == Some(name))).and_then(Value::as_object).cloned()
        };
        let Some(config) = find("model_selector_config") else { continue };
        let state = find("model_selector_state").map(|mut state| {
            state.remove("org_enforced_default_model");
            state.remove("selection_source");
            state
        });
        return Some(Catalog { surface: surface.to_string(), config, state });
    }
    None
}

fn seed() -> Option<&'static Value> {
    static SEED_DOCUMENT: LazyLock<Option<Value>> = LazyLock::new(|| {
        let parsed = serde_json::from_str::<Value>(SEED).ok().and_then(|value| parse_document(&value));
        if parsed.is_none() {
            log("published model-catalog seed does not parse");
        }
        parsed
    });
    SEED_DOCUMENT.as_ref()
}

fn seed_version() -> f64 {
    seed().and_then(|document| document.get("version")).and_then(Value::as_f64).unwrap_or(0.0)
}

fn cache_dir() -> PathBuf {
    crate::config::config_dir().join("cache").join("model-catalog")
}

use crate::util::now_ms_f64 as now_ms;

fn random() -> f64 {
    (uuid::Uuid::new_v4().as_u128() >> 75) as f64 / (1u64 << 53) as f64
}

fn write_atomic(path: &std::path::Path, value: &Value) -> std::io::Result<()> {
    std::fs::create_dir_all(cache_dir())?;
    crate::config::write_private_atomic(path, value.to_string().as_bytes()).map_err(|error| match error.downcast::<std::io::Error>() {
        Ok(io) => io,
        Err(other) => std::io::Error::other(other.to_string()),
    })
}

#[derive(Default)]
struct State {
    cache: HashMap<String, Option<Value>>,
    floor: Option<HashMap<String, Mark>>,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| Mutex::new(State::default()));

fn state() -> std::sync::MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|error| error.into_inner())
}

#[derive(Clone, Debug, PartialEq)]
struct Mark {
    version: f64,
    issued_at: String,
    recorded_at: f64,
}

fn floor_path() -> PathBuf {
    cache_dir().join(FLOOR_FILE)
}

fn read_floor_file() -> Option<HashMap<String, Mark>> {
    let bytes = match read_capped(&floor_path(), FLOOR_MAX) {
        Ok(bytes) => bytes,
        Err(error) => {
            if error.kind() != std::io::ErrorKind::NotFound {
                log(format!("[publishedCatalog] floor file read failed: {}; no persisted version marks this session", crate::node_path::error_code(&error)));
            }
            return None;
        }
    };
    let oversized = bytes.len() > FLOOR_MAX;
    let rule = strict(vec![
        ("version", Literal(FLOOR_FORMAT.into())),
        ("sources", record(strict(vec![("version", NonNegInt), ("issuedAt", StrMax(64)), ("recordedAt", NonNegInt)]))),
    ]);
    let parsed = (!oversized).then(|| parse_json(&bytes)).and_then(|value| check(&rule, Some(&value)).ok().flatten());
    let keys_ok = parsed
        .as_ref()
        .and_then(|value| value.get("sources")?.as_object())
        .is_some_and(|sources| sources.keys().all(|key| !key.is_empty() && key.encode_utf16().count() <= 64));
    let Some(parsed) = parsed.filter(|_| keys_ok) else {
        log(format!("[publishedCatalog] floor file {}; no persisted version marks this session", if oversized { "oversized" } else { "invalid" }));
        return None;
    };
    let sources = parsed.get("sources").and_then(Value::as_object).cloned().unwrap_or_default();
    Some(
        sources
            .into_iter()
            .map(|(key, mark)| {
                let number = |name: &str| mark.get(name).and_then(Value::as_f64).unwrap_or(0.0);
                (key, Mark { version: number("version"), issued_at: mark.get("issuedAt").and_then(Value::as_str).unwrap_or("").to_string(), recorded_at: number("recordedAt") })
            })
            .collect(),
    )
}

fn merge_marks(into: &mut HashMap<String, Mark>, from: HashMap<String, Mark>) {
    for (key, mark) in from {
        if into.get(&key).is_none_or(|held| mark.version > held.version) {
            into.insert(key, mark);
        }
    }
}

fn with_floor<T>(read: impl FnOnce(&mut HashMap<String, Mark>) -> T) -> T {
    let mut guard = state();
    if guard.floor.is_none() {
        let mut marks = HashMap::new();
        if let Some(file) = read_floor_file() {
            merge_marks(&mut marks, file);
        }
        guard.floor = Some(marks);
    }
    read(guard.floor.as_mut().expect("floor read"))
}

pub(crate) fn floor_version(key: &str) -> f64 {
    with_floor(|marks| marks.get(key).map_or(0.0, |mark| mark.version))
}

fn record_floor(key: &str, document: &Value) {
    let version = document.get("version").and_then(Value::as_f64).unwrap_or(0.0);
    let units: Vec<u16> = document.get("issued_at").and_then(Value::as_str).unwrap_or("").encode_utf16().take(64).collect();
    let issued = String::from_utf16_lossy(&units);
    let changed = with_floor(|marks| {
        if marks.get(key).is_some_and(|mark| mark.version >= version) {
            return false;
        }
        marks.insert(key.to_string(), Mark { version, issued_at: issued, recorded_at: now_ms() });
        true
    });
    if changed {
        write_floor();
    }
}

fn write_floor() {
    let marks = with_floor(|marks| {
        if let Some(file) = read_floor_file() {
            merge_marks(marks, file);
        }
        marks.clone()
    });
    let mut newest: Vec<(String, Mark)> = marks.into_iter().collect();
    newest.sort_by(|(_, a), (_, b)| b.recorded_at.partial_cmp(&a.recorded_at).unwrap_or(std::cmp::Ordering::Equal));
    newest.truncate(FLOOR_KEEP);
    let sources: Map<String, Value> = newest
        .into_iter()
        .map(|(key, mark)| (key, serde_json::json!({"version": mark.version as u64, "issuedAt": mark.issued_at, "recordedAt": mark.recorded_at as u64})))
        .collect();
    if let Err(error) = write_atomic(&floor_path(), &serde_json::json!({"version": 1, "sources": sources})) {
        log(format!("[publishedCatalog] floor file write failed: {}", crate::node_path::error_code(&error)));
    }
}

fn cache_path(key: &str) -> PathBuf {
    cache_dir().join(format!("published-{key}.json"))
}

fn entry_rule() -> Rule {
    strict(vec![
        ("version", Literal(CACHE_FORMAT.into())),
        ("fetchedAt", Num),
        ("staleAt", Num),
        ("etag", opt(Custom(|input| match input.and_then(Value::as_str) {
            Some(etag) if valid_etag(etag) => Ok(input.cloned()),
            _ => Err(()),
        }))),
        ("source", Custom(|input| match input.and_then(Value::as_str).and_then(Kind::from_name) {
            Some(_) => Ok(input.cloned()),
            None => Err(()),
        })),
        ("documentBytes", Str),
        ("sidecar", opt(Any)),
        ("rootId", Str),
        ("document", Custom(|input| input.and_then(parse_document).map(Some).ok_or(()))),
    ])
}

pub(crate) fn read_cache(key: &str) -> Option<Value> {
    if let Some(held) = state().cache.get(key) {
        return held.clone();
    }
    let bytes = match read_capped(&cache_path(key), CACHE_MAX) {
        Ok(bytes) => bytes,
        Err(error) => {
            if error.kind() != std::io::ErrorKind::NotFound {
                log(format!("[publishedCatalog] cache read failed: {}", crate::node_path::error_code(&error)));
            }
            state().cache.insert(key.to_string(), None);
            return None;
        }
    };
    let oversized = bytes.len() > CACHE_MAX;
    let parsed = (!oversized).then(|| parse_json(&bytes)).and_then(|value| check(&entry_rule(), Some(&value)).ok().flatten());
    let Some(entry) = parsed else {
        log(format!("[publishedCatalog] cache file {}, discarding", if oversized { "oversized" } else { "invalid" }));
        delete_cache(key);
        return None;
    };
    state().cache.insert(key.to_string(), Some(entry.clone()));
    Some(entry)
}

fn delete_cache(key: &str) {
    state().cache.insert(key.to_string(), None);
    let _ = std::fs::remove_file(cache_path(key));
}

fn write_cache(key: &str, entry: &Value) {
    state().cache.insert(key.to_string(), Some(entry.clone()));
    if let Err(error) = write_atomic(&cache_path(key), entry) {
        log(format!("[publishedCatalog] cache write failed: {}", crate::node_path::error_code(&error)));
    }
}

fn stale_at(fetched_at: f64, random: f64) -> f64 {
    fetched_at + (STALE_MS * (1.0 + STALE_JITTER * (2.0 * random - 1.0))).round()
}

fn new_entry(document: &Value, bytes: &[u8], sidecar: &Value, etag: Option<&str>, kind: Kind, root_id: &str) -> Value {
    let fetched_at = now_ms();
    let mut entry = Map::new();
    entry.insert("version".into(), 2.into());
    entry.insert("fetchedAt".into(), (fetched_at as u64).into());
    entry.insert("staleAt".into(), (stale_at(fetched_at, random()) as u64).into());
    if let Some(etag) = etag {
        entry.insert("etag".into(), etag.into());
    }
    entry.insert("source".into(), kind.name().into());
    entry.insert("documentBytes".into(), base64::engine::general_purpose::STANDARD.encode(bytes).into());
    entry.insert("sidecar".into(), sidecar.clone());
    entry.insert("rootId".into(), root_id.into());
    entry.insert("document".into(), document.clone());
    Value::Object(entry)
}

fn refreshed(entry: &Value) -> Value {
    let mut entry = entry.clone();
    let fetched_at = now_ms();
    entry["fetchedAt"] = (fetched_at as u64).into();
    entry["staleAt"] = (stale_at(fetched_at, random()) as u64).into();
    entry
}

fn number(entry: &Value, key: &str) -> f64 {
    entry.get(key).and_then(Value::as_f64).unwrap_or(0.0)
}

pub(crate) fn stale(entry: &Value, now: f64) -> bool {
    let fetched_at = number(entry, "fetchedAt");
    let stale_at = number(entry, "staleAt");
    now < fetched_at || now >= stale_at || stale_at > fetched_at + STALE_MS * (1.0 + STALE_JITTER) || entry.get("document").is_some_and(|document| expired(document, now))
}

fn document_version(document: &Value) -> f64 {
    document.get("version").and_then(Value::as_f64).unwrap_or(0.0)
}

fn floor_check(document: &Value, source: &Source, cached: Option<&Value>, root_id: &str) -> Option<&'static str> {
    let compiled = source.kind == Kind::Hosted || root_kind(Some(root_id)) == Some("compiled_roots");
    let cached_version = cached.and_then(|entry| entry.get("document")).map_or(0.0, document_version);
    let floor = cached_version.max(if compiled { seed_version() } else { 0.0 });
    let version = document_version(document);
    if version < floor {
        return Some("replayed_version");
    }
    if version < floor_version(&source.cache_key) {
        return Some("catalog_version_rollback");
    }
    None
}

fn reverify(entry: &Value, source: &Source) -> Result<Value, &'static str> {
    let roots = source.trust.roots().ok_or("untrusted_source")?;
    let encoded = entry.get("documentBytes").and_then(Value::as_str).unwrap_or("");
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .ok()
        .filter(|bytes| base64::engine::general_purpose::STANDARD.encode(bytes) == encoded && !bytes.is_empty() && bytes.len() <= DOCUMENT_MAX)
        .ok_or("undecodable_bytes")?;
    let root_id = verify(&bytes, entry.get("sidecar").unwrap_or(&Value::Null), roots, SIGNING_CONTEXT)?;
    let value = parse_json(&bytes);
    let document = (schema_version(&value) == Some(SCHEMA_VERSION)).then(|| parse_document(&value)).flatten().ok_or("unparseable_document")?;
    if let Some(reason) = floor_check(&document, source, None, &root_id) {
        return Err(reason);
    }
    record_floor(&source.cache_key, &document);
    let mut entry = entry.clone();
    entry["document"] = document;
    entry["rootId"] = root_id.into();
    entry["source"] = source.kind.name().into();
    Ok(entry)
}

fn reestablish(source: &Source) -> Option<Value> {
    if matches!(source.trust, Trust::Untrusted(_)) {
        return None;
    }
    let cached = read_cache(&source.cache_key)?;
    match reverify(&cached, source) {
        Ok(entry) => {
            state().cache.insert(source.cache_key.clone(), Some(entry.clone()));
            Some(entry)
        }
        Err("unknown_key") if source.kind != Kind::Hosted && unconfirmed_remote_source() => {
            log("[publishedCatalog] cached document names a key this session does not hold while server-managed settings are unconfirmed; not using it this session, keeping the file");
            state().cache.insert(source.cache_key.clone(), None);
            None
        }
        Err(reason) => {
            log(format!("[publishedCatalog] cached document not re-established ({reason}); discarding"));
            delete_cache(&source.cache_key);
            None
        }
    }
}

fn accept(source: &Source, cached: Option<&Value>, document_bytes: &[u8], sidecar: &Value, has_sidecar: bool) -> Result<(Value, String), &'static str> {
    let roots = source.trust.roots().ok_or("unsigned")?;
    if !has_sidecar {
        return Err("unsigned");
    }
    let root_id = verify(document_bytes, sidecar, roots, SIGNING_CONTEXT)?;
    let value = parse_json(document_bytes);
    match schema_version(&value) {
        None => return Err("parse_failed"),
        Some(version) if version != SCHEMA_VERSION => return Err("unsupported_schema"),
        Some(_) => {}
    }
    let document = parse_document(&value).ok_or("parse_failed")?;
    if let Some(reason) = floor_check(&document, source, cached, &root_id) {
        return Err(reason);
    }
    record_floor(&source.cache_key, &document);
    Ok((document, root_id))
}

fn marker_path(cache: &std::path::Path) -> PathBuf {
    let text = cache.to_string_lossy();
    PathBuf::from(format!("{}.headless-failed.json", text.strip_suffix(".json").unwrap_or(&text)))
}

struct Marker {
    failed_at: f64,
    failures: f64,
    timed_out: bool,
}

fn read_marker(cache: &std::path::Path) -> Option<Marker> {
    let bytes = match read_capped(&marker_path(cache), 256) {
        Ok(bytes) => bytes,
        Err(error) => {
            if error.kind() != std::io::ErrorKind::NotFound {
                log(format!("[servedCatalog] headless retry marker read failed: {}", crate::node_path::error_code(&error)));
            }
            return None;
        }
    };
    let value = parse_json(&bytes[..bytes.len().min(256)]);
    let failed_at = value.get("failedAt")?.as_f64()?;
    let failures = value.get("failures").and_then(Value::as_f64).filter(|count| safe_integer(*count) && *count >= 1.0).unwrap_or(1.0);
    Some(Marker { failed_at, failures, timed_out: value.get("timedOut") == Some(&Value::Bool(true)) })
}

fn backoff(failures: f64) -> f64 {
    (BACKOFF_BASE_MS * 2f64.powf(failures.max(1.0) - 1.0)).min(BACKOFF_MAX_MS)
}

fn jittered_backoff(failures: f64, random: f64) -> f64 {
    (backoff(failures) * (1.0 + BACKOFF_JITTER * (2.0 * random - 1.0))).round()
}

fn may_retry(cache: &std::path::Path) -> bool {
    let now = now_ms();
    match read_marker(cache) {
        None => true,
        Some(marker) if marker.failed_at > now => true,
        Some(marker) => now - marker.failed_at >= jittered_backoff(marker.failures, random()),
    }
}

fn held_off(cache: &std::path::Path) -> bool {
    let now = now_ms();
    match read_marker(cache) {
        None => false,
        Some(marker) if marker.failed_at > now => false,
        Some(marker) => marker.timed_out || now - marker.failed_at < jittered_backoff(marker.failures, random()),
    }
}

fn write_marker(cache: &std::path::Path, action: &str, timed_out: bool) {
    let path = marker_path(cache);
    if action == "clear" {
        let _ = std::fs::remove_file(&path);
        return;
    }
    let now = now_ms();
    let prior = (action == "back_off").then(|| read_marker(cache)).flatten();
    let failures = match prior {
        Some(marker) if marker.failed_at <= now && now - marker.failed_at < backoff(marker.failures) * (1.0 + BACKOFF_JITTER) + BACKOFF_MAX_MS => marker.failures + 1.0,
        _ => 1.0,
    };
    let mut marker = serde_json::json!({"failedAt": now as u64, "failures": failures as u64});
    if timed_out {
        marker["timedOut"] = true.into();
    }
    if let Err(error) = write_atomic(&path, &marker) {
        log(format!("[servedCatalog] headless retry marker write failed: {}", crate::node_path::error_code(&error)));
    }
}

fn settle_marker(cache: &std::path::Path, outcome: &Outcome) {
    let slow = outcome.reason == Some("timeout") || outcome.fetch_ms.unwrap_or(0) >= SLOW_FETCH_MS;
    match outcome.status {
        "error" | "rejected" => write_marker(cache, "back_off", slow),
        "ok" | "not_modified" => {
            let action = if outcome.entry.as_ref().is_none_or(|entry| stale(entry, now_ms())) { "back_off" } else { "clear" };
            write_marker(cache, action, slow);
        }
        _ => {}
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Outcome {
    pub status: &'static str,
    pub reason: Option<&'static str>,
    pub fetch_ms: Option<u64>,
    pub entry: Option<Value>,
    pub source: Option<Source>,
}

impl Outcome {
    fn new(status: &'static str, source: Option<Source>, entry: Option<Value>) -> Outcome {
        Outcome { status, reason: None, fetch_ms: None, entry, source }
    }
}

pub(crate) fn refresh(allow_network: bool) -> Outcome {
    if off_reason().is_some() {
        return Outcome::new("off", None, None);
    }
    match resolve_source(false) {
        Err(_) => Outcome::new("invalid_url", None, None),
        Ok(source) => refresh_source(source, allow_network),
    }
}

fn refresh_source(source: Source, allow_network: bool) -> Outcome {
    if let Trust::Untrusted(reason) = source.trust {
        log(format!("[publishedCatalog] {} source skipped: {reason}", source.kind.name()));
        let mut outcome = Outcome::new("skipped", Some(source), None);
        outcome.reason = Some(reason);
        return outcome;
    }
    let cached = reestablish(&source);
    let now = now_ms();
    if let Some(entry) = cached.as_ref().filter(|entry| !stale(entry, now)) {
        return Outcome::new("cache_fresh", Some(source.clone()), Some(entry.clone()));
    }
    if cached.as_ref().is_some_and(|entry| entry.get("document").is_some_and(|document| expired(document, now))) {
        log("[publishedCatalog] cached document is past its expires_at; refreshing");
    }
    if !allow_network && source.kind != Kind::File {
        return Outcome::new("cache_only", Some(source), cached);
    }
    let started = std::time::Instant::now();
    let fetched = fetch(&source, cached.as_ref().and_then(|entry| entry.get("etag")).and_then(Value::as_str));
    let fetch_ms = (source.kind != Kind::File).then(|| started.elapsed().as_millis() as u64);
    let mut outcome = match fetched {
        Fetched::NotModified => {
            let entry = cached.as_ref().map(refreshed);
            if let Some(entry) = &entry {
                write_cache(&source.cache_key, entry);
            }
            Outcome::new("not_modified", Some(source), entry)
        }
        Fetched::Error { reason } => {
            let mut outcome = Outcome::new("error", Some(source), cached);
            outcome.reason = Some(reason);
            outcome
        }
        Fetched::Ok { document, sidecar, has_sidecar, etag } => match accept(&source, cached.as_ref(), &document, &sidecar, has_sidecar) {
            Err(reason) => {
                log(format!("[publishedCatalog] document rejected: {reason}; keeping {}", if cached.is_some() { "last good document" } else { "nothing" }));
                let mut outcome = Outcome::new("rejected", Some(source), cached);
                outcome.reason = Some(reason);
                outcome
            }
            Ok((parsed, root_id)) => {
                let entry = new_entry(&parsed, &document, &sidecar, etag.as_deref(), source.kind, &root_id);
                write_cache(&source.cache_key, &entry);
                let past = expired(&parsed, now_ms());
                log(format!(
                    "[publishedCatalog] accepted {} document v{} (verified by {root_id}){}",
                    source.kind.name(),
                    document_version(&parsed),
                    if past { ", past its expires_at" } else { "" }
                ));
                Outcome::new("ok", Some(source), Some(entry))
            }
        },
    };
    outcome.fetch_ms = fetch_ms;
    outcome
}

fn falsy(name: &str) -> bool {
    crate::runtime_env::var(name).is_ok_and(|value| matches!(value.trim().to_lowercase().as_str(), "0" | "false" | "no" | "off"))
}

fn truthy(name: &str) -> bool {
    crate::runtime_env::var(name).is_ok_and(|value| matches!(value.trim().to_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

fn provider() -> &'static str {
    crate::tips::provider()
}

fn first_party_api() -> bool {
    provider() == "firstParty" && crate::tips::first_party_base_url()
}

fn anthropic_cloud(provider: &str) -> bool {
    matches!(provider, "anthropicAws" | "anthropicGoogleCloud")
}

fn cloud_platform(provider: &str) -> bool {
    matches!(provider, "bedrock" | "vertex" | "foundry" | "mantle")
}

const RELEASED_FOR: [&str; 4] = ["bedrock", "vertex", "foundry", "mantle"];

pub(crate) fn hosts_own_catalog() -> bool {
    match provider() {
        "gateway" => true,
        "firstParty" => !first_party_api(),
        other => anthropic_cloud(other),
    }
}

pub(crate) fn facts_only() -> bool {
    hosts_own_catalog() && managed_url_off_anthropic()
}

fn configured_flag() -> &'static str {
    let value = crate::config::growthbook_feature("tengu_delegated_quail").unwrap_or_else(|| serde_json::json!({"mode": "off"}));
    let mode = value.as_object().and_then(|object| object.get("published").and_then(Value::as_str).or_else(|| object.get("mode").and_then(Value::as_str)));
    match mode {
        Some("shadow") => "shadow",
        Some("primary" | "primary_fetch" | "primary_keep_picker") => "primary",
        _ => "off",
    }
}

fn base_off_reason(skip_essential_traffic: bool) -> Option<&'static str> {
    if falsy("CLAUDE_CODE_MODEL_CATALOG") {
        return Some("env_off");
    }
    if crate::config::bare_session() {
        return Some("bare");
    }
    if !skip_essential_traffic && crate::config::essential_traffic_only() {
        return Some("essential_traffic");
    }
    if crate::runtime_env::var("ANTHROPIC_UNIX_SOCKET").is_ok_and(|socket| !socket.is_empty()) {
        return Some("unix_socket");
    }
    if !first_party_api() {
        return Some("not_first_party");
    }
    let claude_ai = crate::usage_limits::claude_ai_login() || crate::runtime_env::var("CLAUDE_CODE_OAUTH_TOKEN").is_ok_and(|token| !token.trim().is_empty());
    if !claude_ai {
        return Some("not_claude_ai_auth");
    }
    if !crate::policy_limits::allowed("allow_model_catalog") {
        return Some("policy");
    }
    None
}

pub(crate) fn off_reason() -> Option<&'static str> {
    let mut reason = base_off_reason(false);
    if reason == Some("essential_traffic") && file_source() {
        reason = base_off_reason(true);
    }
    match reason {
        Some("not_first_party") => third_party_reason(),
        Some("not_claude_ai_auth") => (!crate::policy_limits::allowed("allow_model_catalog")).then_some("policy"),
        // The reference stops here for a claude.ai sign-in, because it downloads
        // a list of its own for the account. MikMik has no such list.
        other => other,
    }
}

fn third_party_reason() -> Option<&'static str> {
    if facts_only() {
        return None;
    }
    let provider = provider();
    if provider == "gateway" {
        return Some("cloud_gateway");
    }
    let cloud = anthropic_cloud(provider);
    let custom_first_party = !cloud && provider == "firstParty";
    let flag_off = if cloud {
        Some("platform_flag_off")
    } else if custom_first_party && !file_source() {
        Some("gateway_flag_off")
    } else {
        None
    };
    if flag_off.is_some() && configured_flag() == "off" {
        return flag_off;
    }
    if cloud || custom_first_party {
        return Some("release_off");
    }
    if cloud_platform(provider) && !(RELEASED_FOR.contains(&provider) || truthy("CLAUDE_CODE_MODEL_CATALOG")) {
        return Some("release_off");
    }
    None
}

fn platform_off(reason: &str) -> bool {
    matches!(reason, "cloud_gateway" | "release_off" | "gateway_flag_off" | "platform_flag_off")
}

fn headless_may_fetch() -> bool {
    first_party_api()
}

/// The Claude API always uses the list. A remote feature flag decides this in
/// the reference, and MikMik does not fetch those flags.
fn configured_mode() -> &'static str {
    let flagged = !first_party_api() && (provider() == "firstParty" || anthropic_cloud(provider()));
    if flagged && !facts_only() {
        configured_flag()
    } else {
        "primary"
    }
}

pub(crate) fn mode() -> &'static str {
    if off_reason().is_some() {
        "off"
    } else {
        configured_mode()
    }
}

fn surface() -> &'static str {
    if truthy("CLAUDE_CODE_REMOTE") {
        "ccr"
    } else if crate::api::desktop_entrypoint() {
        "ccd"
    } else {
        "cc"
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Active {
    pub catalog: Option<Arc<Catalog>>,
    pub facts_only: bool,
}

static ACTIVE: Mutex<Option<Arc<Active>>> = Mutex::new(None);

pub(crate) fn active() -> Option<Arc<Active>> {
    ACTIVE.lock().unwrap_or_else(|error| error.into_inner()).clone()
}

pub(crate) fn install(catalog: Option<Catalog>, facts_only: bool) {
    let active = Active { facts_only: facts_only && catalog.is_some(), catalog: catalog.map(Arc::new) };
    *ACTIVE.lock().unwrap_or_else(|error| error.into_inner()) = Some(Arc::new(active));
}

fn unavailable(detail: &str) {
    install(None, false);
    log(format!("[publishedCatalog] primary: published rows unavailable ({detail}); using compiled behavior"));
}

fn wait_for(allow_network: bool, wait_ms: u64) -> Option<Outcome> {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(refresh(allow_network));
    });
    receiver.recv_timeout(std::time::Duration::from_millis(wait_ms)).ok()
}

/// Chooses the list for this process and renews the saved copy. Every process
/// that resolves a model name calls this before it does so.
pub fn start(headless: bool) {
    decide(headless);
    refresh_in_background(!headless);
}

fn decide(headless: bool) {
    let may_fetch = !headless || headless_may_fetch();
    let waits = may_fetch && first_party_api();
    let unconfirmed = hosts_own_catalog() && unconfirmed_remote_source();
    let budget = if !(waits || unconfirmed) {
        0
    } else if headless {
        HEADLESS_WAIT_MS
    } else {
        INTERACTIVE_WAIT_MS
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(budget);
    let reason = off_reason();
    let deciding = reason.is_none()
        || reason == Some("essential_traffic") && unconfirmed_remote_file_source()
        || unconfirmed && reason.is_some_and(platform_off);
    let unconfirmed_settings = deciding && (unconfirmed || configured_mode() == "primary") && unconfirmed_remote_source();
    if unconfirmed_settings {
        log("[publishedCatalog] server-managed settings name managed model-catalog source settings the server has not confirmed; deciding this session without them");
    }
    if let Some(reason) = reason {
        if unconfirmed_settings && (reason == "essential_traffic" || platform_off(reason)) {
            log(format!(
                "[publishedCatalog] primary: off ({reason}) and the server-managed catalog source is not yet confirmed by the server; published path off this session"
            ));
        }
        return;
    }
    let mode = mode();
    let source = match resolve_source(false) {
        Ok(source) => source,
        Err(_) => {
            if mode == "primary" {
                unavailable("configured catalog URL is unusable");
            }
            return;
        }
    };
    if let Trust::Untrusted(reason) = source.trust {
        if mode == "primary" {
            unavailable(&format!("custom source is untrusted ({reason})"));
        }
        return;
    }
    if mode != "primary" {
        read_cache(&source.cache_key);
        return;
    }
    let surface = surface();
    let facts = facts_only();
    let mut entry = reestablish(&source);
    let mut via = if entry.is_none() { "nothing cached, no request".to_string() } else { "cache".to_string() };
    let file = source.kind == Kind::File;
    let fetches = waits || file;
    let waits_full = (headless || !waits) && file;
    let marker = (waits && !file).then(|| cache_path(&source.cache_key));
    let wait = || -> (Option<Outcome>, String, u64) {
        let started = std::time::Instant::now();
        let wait_ms = if waits_full { INTERACTIVE_WAIT_MS } else { deadline.saturating_duration_since(std::time::Instant::now()).as_millis() as u64 };
        let outcome = wait_for(may_fetch, wait_ms);
        let status = outcome.as_ref().map_or("timeout", |outcome| outcome.status).to_string();
        if let (Some(marker), Some(outcome)) = (&marker, &outcome) {
            settle_marker(marker, outcome);
        } else if let (Some(marker), None) = (&marker, &outcome) {
            write_marker(marker, "back_off", true);
        }
        (outcome, status, started.elapsed().as_millis() as u64)
    };
    let now = now_ms();
    let refresh_due = match &entry {
        None => fetches,
        Some(cached) => stale(cached, now) && if headless { waits_full } else { fetches },
    };
    let mut held_back = false;
    if refresh_due && marker.as_ref().is_some_and(|marker| if headless { !may_retry(marker) } else { held_off(marker) }) {
        held_back = true;
        if !headless {
            std::thread::spawn(move || {
                let _ = refresh(true);
            });
        }
        via = format!(
            "{}, {}",
            if entry.is_none() { "nothing cached" } else { "stale cache" },
            if headless {
                "no request: a recent headless request failed and its hold-off has not passed"
            } else {
                "not waiting: the last request timed out or failed recently, so this one runs in the background"
            }
        );
    } else if refresh_due && entry.is_none() {
        let (outcome, status, waited) = wait();
        entry = outcome.and_then(|outcome| outcome.entry);
        via = format!("fetch:{status} after {waited}ms");
    } else if refresh_due {
        let (outcome, status, waited) = wait();
        if let Some(fresh) = outcome.and_then(|outcome| outcome.entry) {
            entry = Some(fresh);
        }
        let kept = entry.as_ref().is_some_and(|entry| stale(entry, now_ms()));
        via = format!("stale cache: waited {waited}ms for refresh \u{2192} {} (fetch:{status})", if kept { "kept stale" } else { "refreshed" });
    }
    let document = entry.as_ref().and_then(|entry| entry.get("document")).or(if facts { None } else { seed() });
    if document.is_some_and(|document| held(document, crate::model_catalog::catalog_provider(provider()))) {
        unavailable("the publisher holds this backend on compiled behavior");
        return;
    }
    let (catalog, kind) = match &entry {
        Some(entry) => (
            entry.get("document").and_then(|document| surface_catalog(document, surface)),
            entry.get("source").and_then(Value::as_str).unwrap_or("hosted").to_string(),
        ),
        None => ((!facts).then(|| seed().and_then(|seed| surface_catalog(seed, surface))).flatten(), "seed".to_string()),
    };
    let Some(catalog) = catalog else {
        if entry.is_some() {
            unavailable("document serves this surface no rows");
        } else if held_back {
            unavailable(&format!("no seed, {via}"));
        } else if fetches {
            unavailable(&format!("nothing cached and no seed, {via} produced no rows"));
        } else {
            unavailable(&format!(
                "nothing cached, {}, no seed",
                if may_fetch { "a third-party launch does not wait for the fetch" } else { "this headless launch may not fetch" }
            ));
        }
        return;
    };
    if kind == "seed" {
        if let Some((family, compiled, seed_id)) = crate::model::served::seed_stale(&catalog) {
            unavailable(&format!("{via}; compiled seed resolves {family} to {seed_id}, this build to {compiled}"));
            return;
        }
        if !first_party_api() {
            if let Some((what, seed_id, compiled)) = crate::model::served::seed_moves_model(&catalog) {
                let compiled = compiled.map_or_else(String::new, |compiled| format!(", this build's table says {compiled}"));
                unavailable(&format!("compiled seed would move {what} to {seed_id}{compiled}"));
                return;
            }
        }
    }
    if !facts && crate::model::served::offered_rows(&catalog).is_empty() {
        let rows = catalog.rows().len();
        unavailable(&format!("published rows hold no model this build offers ({rows} rows via {kind})"));
        return;
    }
    let stale_entry = entry.as_ref().is_some_and(|entry| stale(entry, now_ms()));
    let rows = catalog.rows().len();
    install(Some(catalog), facts);
    log(format!(
        "[publishedCatalog] primary: using {kind} rows{} ({rows} rows via {via}{})",
        if facts { " for per-model facts only" } else { "" },
        if stale_entry { ", stale" } else { "" }
    ));
}

fn refresh_in_background(interactive: bool) {
    if off_reason().is_some() {
        return;
    }
    let headless = !interactive;
    let allow_network = interactive || headless_may_fetch();
    std::thread::spawn(move || {
        let gated = headless || first_party_api() && mode() == "primary";
        let marker = match resolve_source(false) {
            Ok(source) if allow_network && gated && source.kind != Kind::File && !matches!(source.trust, Trust::Untrusted(_)) => Some(cache_path(&source.cache_key)),
            _ => None,
        };
        let network = allow_network && marker.as_ref().is_none_or(|marker| !headless || may_retry(marker));
        let outcome = refresh(network);
        if let (Some(marker), true) = (&marker, network) {
            settle_marker(marker, &outcome);
        }
        if outcome.status != "off" {
            let rows = outcome
                .entry
                .as_ref()
                .and_then(|entry| entry.get("document"))
                .and_then(|document| surface_catalog(document, surface()))
                .map_or(0, |catalog| catalog.rows().len());
            log(format!("[publishedCatalog] shadow compare logged (fetch={}, rows={rows}, source={})", outcome.status, if active().is_some_and(|active| active.catalog.is_some()) { "published" } else { "compiled" }));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_KEY_PKCS8: &str = include_str!("fixtures/test-key.pk8.b64");

    fn test_key() -> ring::signature::RsaKeyPair {
        let der = base64::engine::general_purpose::STANDARD.decode(TEST_KEY_PKCS8.trim()).unwrap();
        ring::signature::RsaKeyPair::from_pkcs8(&der).unwrap()
    }

    fn test_spki() -> Vec<u8> {
        let public = test_key().public().as_ref().to_vec();
        let mut bits = vec![0u8];
        bits.extend_from_slice(&public);
        let algorithm = [0x30, 0x0d, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01, 0x05, 0x00];
        let mut body = algorithm.to_vec();
        body.extend(der_element(0x03, &bits));
        der_element(0x30, &body)
    }

    fn der_element(tag: u8, contents: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        let length = contents.len();
        if length < 0x80 {
            out.push(length as u8);
        } else {
            let bytes: Vec<u8> = length.to_be_bytes().into_iter().skip_while(|byte| *byte == 0).collect();
            out.push(0x80 | bytes.len() as u8);
            out.extend(bytes);
        }
        out.extend_from_slice(contents);
        out
    }

    fn sign(document: &[u8], spki: &[u8]) -> Value {
        let key = test_key();
        let mut message = SIGNING_CONTEXT.to_vec();
        message.extend_from_slice(document);
        let mut signature = vec![0u8; key.public().modulus_len()];
        key.sign(&ring::signature::RSA_PKCS1_SHA512, &ring::rand::SystemRandom::new(), &message, &mut signature).unwrap();
        serde_json::json!({
            "schema": 1,
            "algorithm": "RSASSA-PKCS1-v1_5-SHA512",
            "signature": base64::engine::general_purpose::STANDARD.encode(signature),
            "publicKeySha256": hex(&Sha256::digest(spki)),
        })
    }

    #[test]
    fn signature_verifies_against_the_root_the_sidecar_names() {
        let spki = test_spki();
        let roots = vec![compiled_roots().remove(0), Root { id: MANAGED_ROOT_ID.into(), spki: spki.clone() }];
        let document = br#"{"schema_version":1,"version":7000,"surfaces":{}}"#;
        let sidecar = sign(document, &spki);
        assert_eq!(verify(document, &sidecar, &roots, SIGNING_CONTEXT), Ok(MANAGED_ROOT_ID.to_string()));
        assert_eq!(verify(br#"{"schema_version":1,"version":7001,"surfaces":{}}"#, &sidecar, &roots, SIGNING_CONTEXT), Err("bad_signature"));
        assert_eq!(verify(document, &sidecar, &compiled_roots(), SIGNING_CONTEXT), Err("unknown_key"));
        let mut padded = sidecar.clone();
        padded["signature"] = format!("{}\n", sidecar["signature"].as_str().unwrap()).into();
        assert_eq!(verify(document, &padded, &roots, SIGNING_CONTEXT), Err("sidecar_invalid"));
        let mut other_algorithm = sidecar.clone();
        other_algorithm["algorithm"] = "RSASSA-PSS-SHA512".into();
        assert_eq!(verify(document, &other_algorithm, &roots, SIGNING_CONTEXT), Err("sidecar_invalid"));
        assert_eq!(verify(document, &sidecar, &roots, b"claude-code-client-data-v1\0"), Err("bad_signature"));
    }

    #[test]
    fn managed_keys_must_be_rsa_spki_pem_of_2048_bits() {
        let spki = test_spki();
        let pem = format!("-----BEGIN PUBLIC KEY-----\n{}\n-----END PUBLIC KEY-----\n", base64::engine::general_purpose::STANDARD.encode(&spki));
        assert_eq!(managed_key(&pem), Ok(spki));
        assert_eq!(managed_key("-----BEGIN PUBLIC KEY-----\n!!\n-----END PUBLIC KEY-----"), Err("not_spki_pem"));
        assert_eq!(managed_key("not a key"), Err("not_spki_pem"));
        let ec = "MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAEzfi4tVYv3whmdP97zJS7oSnYjiUisBl+6kNmqxmO3z9IJxvu6np70YCCiS/Dt1ccUns/+/XXFx1kK3IcCHheEg==";
        assert_eq!(managed_key(&format!("-----BEGIN PUBLIC KEY-----\n{ec}\n-----END PUBLIC KEY-----")), Err("not_rsa"));
    }

    #[test]
    fn source_kinds_and_cache_keys_follow_the_url() {
        let kind = |url: &str| kind_of(&reqwest::Url::parse(url).unwrap());
        assert_eq!(kind(HOSTED_URL), Some(Kind::Hosted));
        assert_eq!(kind("https://catalog.example.com/c.json"), Some(Kind::CustomUrl));
        assert_eq!(kind("file:///etc/catalog.json"), Some(Kind::File));
        assert_eq!(kind("file://server/share/catalog.json"), None);
        assert_eq!(kind("ftp://example.com/c.json"), None);
        assert_eq!(cache_key(HOSTED_URL), hex(&Sha256::digest(HOSTED_URL.as_bytes()))[..32]);
        assert_eq!(cache_key(HOSTED_URL).len(), 32);
    }

    #[test]
    fn redirects_stay_on_the_pinned_host() {
        let url = |text: &str| reqwest::Url::parse(text).unwrap();
        let hosted = url(HOSTED_URL);
        assert!(redirect_allowed(&hosted, &url("https://downloads.claude.ai/model-catalog/v1/catalog-6900.json")));
        assert!(!redirect_allowed(&hosted, &url("https://cdn.example.com/catalog.json")));
        assert!(!redirect_allowed(&hosted, &url("http://downloads.claude.ai/model-catalog/v1/catalog.json")));
        let custom = url("https://catalog.example.com/c.json");
        assert!(redirect_allowed(&custom, &url("https://mirror.example.org/c.json")));
        assert!(!redirect_allowed(&custom, &url("https://api.anthropic.com/c.json")));
        assert!(!redirect_allowed(&custom, &url("https://169.254.169.254/latest")));
        assert!(!redirect_allowed(&custom, &url("http://mirror.example.org/c.json")));
        let plain = url("http://catalog.example.com/c.json");
        assert!(redirect_allowed(&plain, &url("http://catalog.example.com/other.json")));
        assert!(!redirect_allowed(&plain, &url("http://mirror.example.org/c.json")));
        assert_eq!(sidecar_url(&hosted).as_str(), "https://downloads.claude.ai/model-catalog/v1/catalog.json.raw-sig.json");
    }

    #[test]
    fn documents_keep_valid_rows_and_name_the_dropped_ones() {
        let document = serde_json::json!({
            "schema_version": 1,
            "version": 7000,
            "hold": "everything",
            "surfaces": {"cc": {
                "model_selector_state": [{"id": "cc", "model": "claude-opus-5-5", "selection_source": "org_configuration"}],
                "model_selector_config": [{"id": "cc", "models": [
                    {"id": "claude-opus-5-5", "early_access": "yes", "min_claude_code_version": "2.1"},
                    {"id": "claude-new-1", "disabled": "no", "confidential": true},
                    {"name": "no id"}
                ]}]
            }}
        });
        let parsed = parse_document(&document).unwrap();
        assert_eq!(parsed["hold"], serde_json::json!(["*"]));
        let config = &parsed["surfaces"]["cc"]["model_selector_config"][0];
        assert_eq!(config["models"].as_array().unwrap().len(), 1);
        assert_eq!(config["models"][0]["early_access"], Value::Bool(true));
        assert_eq!(config["models"][0]["min_claude_code_version"], Value::Null);
        assert_eq!(config["dropped_model_ids"], serde_json::json!(["claude-new-1"]));
        assert_eq!(config["dropped_confidential_ids"], serde_json::json!(["claude-new-1"]));
        assert_eq!(config["dropped_unidentified_rows"], Value::Bool(true));
        assert!(held(&parsed, "bedrock"));
        let catalog = surface_catalog(&parsed, "ccd").unwrap();
        assert_eq!(catalog.surface, "ccd");
        assert!(catalog.state.as_ref().is_some_and(|state| !state.contains_key("selection_source") && state["model"] == "claude-opus-5-5"));
        assert!(parse_document(&serde_json::json!({"schema_version": 2, "version": 1, "surfaces": {}})).is_none());
        assert!(parse_document(&serde_json::json!({"schema_version": 1, "version": -1, "surfaces": {}})).is_none());
    }

    #[test]
    fn every_claude_api_sign_in_uses_the_list_unless_a_switch_turns_it_off() {
        if !crate::runtime_env::alone("model_catalog::published::tests::every_claude_api_sign_in_uses_the_list_unless_a_switch_turns_it_off") {
            return;
        }
        let dir = crate::util::test_kit::scratch("catalog-switches");
        crate::runtime_env::set_var("CLAUDE_CONFIG_DIR", &dir);
        let sign_ins = [("CLAUDE_CODE_OAUTH_TOKEN", "test-token"), ("ANTHROPIC_API_KEY", "test-key")];
        let switches = [
            ("CLAUDE_CODE_MODEL_CATALOG", "off", "env_off"),
            ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1", "essential_traffic"),
            ("ANTHROPIC_UNIX_SOCKET", "/tmp/example.sock", "unix_socket"),
            ("ANTHROPIC_BASE_URL", "https://example.com", "gateway_flag_off"),
        ];
        for (sign_in, secret) in sign_ins {
            crate::runtime_env::set_var(sign_in, secret);
            assert_eq!((off_reason(), mode(), headless_may_fetch()), (None, "primary", true), "{sign_in}");
            for (switch, value, reason) in switches {
                crate::runtime_env::set_var(switch, value);
                assert_eq!((off_reason(), mode()), (Some(reason), "off"), "{sign_in} with {switch}");
                crate::runtime_env::remove_var(switch);
            }
            crate::runtime_env::remove_var(sign_in);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_seed_parses_and_serves_the_cli_surface() {
        let seed = seed().expect("seed parses");
        assert_eq!(seed_version(), 6806.0);
        let catalog = surface_catalog(seed, "cc").unwrap();
        assert!(catalog.rows().iter().any(|row| row["id"] == "claude-opus-5-5"));
        assert!(!held(seed, "bedrock"));
    }

    #[test]
    fn expiry_and_staleness_follow_the_clock() {
        assert_eq!(instant(Some("2026-12-11T01:53:23Z")), Some(1_796_954_003_000.0));
        assert_eq!(instant(Some("2026-12-11 01:53:23.5+01:00")), Some(1_796_950_403_500.0));
        assert_eq!(instant(Some("2026-12-11")), None);
        let document = serde_json::json!({"expires_at": "2026-12-11T01:53:23Z"});
        assert!(!expired(&document, 1_796_954_002_999.0));
        assert!(expired(&document, 1_796_954_003_000.0));
        let entry = serde_json::json!({"fetchedAt": 1000.0, "staleAt": 1000.0 + STALE_MS, "document": {}});
        assert!(!stale(&entry, 2000.0));
        assert!(stale(&entry, 500.0));
        assert!(stale(&entry, 1000.0 + STALE_MS));
        let stretched = serde_json::json!({"fetchedAt": 1000.0, "staleAt": 1000.0 + STALE_MS * 2.0, "document": {}});
        assert!(stale(&stretched, 2000.0));
        assert_eq!(stale_at(0.0, 0.0), 3_240_000.0);
        assert_eq!(stale_at(0.0, 1.0), 3_960_000.0);
    }

    #[test]
    fn etags_must_be_quoted_and_short() {
        assert!(valid_etag("\"abc\""));
        assert!(valid_etag("W/\"abc\""));
        assert!(!valid_etag("abc"));
        assert!(!valid_etag("\"a b\""));
        assert!(!valid_etag(&format!("\"{}\"", "a".repeat(300))));
    }
}
