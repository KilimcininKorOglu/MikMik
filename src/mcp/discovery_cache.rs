use crate::util::ValueExt;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::Result;
use base64::Engine;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::{prompts, resources, ServerConfig, SharedClient};
use crate::api::ToolDef;

const SCHEMA_VERSION: u8 = 1;
const TTL_S: u64 = 900;
const MAX_STALE_S: u64 = 14_400;
const MAX_STALE_CAP_S: u64 = 604_800;
const STRIKES: u64 = 1;
const MAX_BYTES: usize = 8_388_608;
const KEY_LEN: usize = 32;
const NONCE_LEN: usize = 12;
const TAG_LEN: usize = 16;
const SEAL_PREFIX: &str = "v2:";
const AAD_DOMAIN: &[u8] = b"mcp-dc";
const DIGEST_LEN: usize = 16;
const MIN_MATERIAL: usize = 8;
const SCAN_BUDGET: usize = 268_435_456;
const ERAS: [&str; 2] = ["legacy", "modern"];
const ERA: &str = "legacy";
const STORE_KEY: &str = "mcpDiscoveryCacheKey";
const LOCK_STALE: Duration = Duration::from_secs(60);

use crate::util::now_ms_i64 as now_ms;

fn sha256_hex(text: &[u8]) -> String {
    Sha256::digest(text).iter().map(|byte| format!("{byte:02x}")).collect()
}

fn env_int(name: &str) -> Option<u64> {
    crate::env_registry::env_int(name).and_then(|value| u64::try_from(value).ok())
}

static OFF_LATCH: parking_lot::Mutex<Option<&'static str>> = parking_lot::Mutex::new(None);

fn kill_switch() -> Option<bool> {
    static GATE: LazyLock<Option<bool>> = LazyLock::new(|| {
        if cfg!(test) {
            return None;
        }
        match crate::config::growthbook_feature("tengu_mcp_discovery_cache_enable") {
            Some(Value::Bool(on)) => Some(on),
            _ => None,
        }
    });
    *GATE
}

fn off_reason() -> Option<&'static str> {
    let mut latch = OFF_LATCH.lock();
    if latch.is_some() {
        return *latch;
    }
    let env = crate::env_registry::env_tri("MCP_DISCOVERY_CACHE");
    let reason = if env == Some(false) {
        Some("env-disabled")
    } else {
        let gate = kill_switch();
        if gate == Some(false) {
            Some("kill-switch")
        } else if env != Some(true) && gate != Some(true) {
            Some("not-enabled")
        } else {
            None
        }
    };
    *latch = reason;
    reason
}

pub fn on() -> bool {
    off_reason().is_none()
}

fn deletes_allowed() -> bool {
    matches!(off_reason(), None | Some("key-unavailable"))
}

fn latch_key_unavailable() {
    OFF_LATCH.lock().get_or_insert("key-unavailable");
}

static EPOCH: AtomicU64 = AtomicU64::new(0);
static IDENTITY_CHANGED: AtomicBool = AtomicBool::new(false);
static LAST_ACCOUNT: parking_lot::Mutex<Option<String>> = parking_lot::Mutex::new(None);

enum Account {
    LoggedOut,
    Incomplete,
    Resolved(String),
}

fn account() -> Account {
    if !crate::api::claude_ai_login_in_use() {
        return Account::LoggedOut;
    }
    let Some(oauth) = crate::config::global_oauth_account() else {
        return Account::LoggedOut;
    };
    let field = |key: &str| oauth.get(key).and_then(Value::as_str).unwrap_or("").to_string();
    let (account, organization) = (field("accountUuid"), field("organizationUuid"));
    if account.is_empty() {
        return Account::Incomplete;
    }
    Account::Resolved(format!("acct:{account}|org:{organization}"))
}

fn account_token() -> Option<String> {
    let account = account();
    if let Account::Resolved(token) = &account {
        if on() {
            let mut last = LAST_ACCOUNT.lock();
            if last.as_ref().is_some_and(|previous| previous != token) {
                EPOCH.fetch_add(1, Ordering::SeqCst);
                IDENTITY_CHANGED.store(true, Ordering::SeqCst);
            }
            *last = Some(token.clone());
        }
    }
    match account {
        Account::LoggedOut => Some("acct:logged-out".to_string()),
        Account::Incomplete => None,
        Account::Resolved(token) => Some(token),
    }
}

fn epoch() -> u64 {
    let _ = account_token();
    EPOCH.load(Ordering::SeqCst)
}

fn identity_changed() -> bool {
    let _ = account_token();
    IDENTITY_CHANGED.load(Ordering::SeqCst)
}

fn transport(config: &ServerConfig) -> Option<&'static str> {
    match config.transport_name().as_str() {
        "http" | "streamable-http" => Some("http"),
        "sse" => Some("sse"),
        _ => None,
    }
}

fn has_placeholder(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut index = 0;
    while let Some(offset) = text[index..].find("${") {
        let start = index + offset + 2;
        let mut end = start;
        if bytes.get(end).is_some_and(|byte| byte.is_ascii_alphabetic() || *byte == b'_') {
            end += 1;
            while bytes.get(end).is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'_') {
                end += 1;
            }
            match bytes.get(end) {
                Some(b'}') => return true,
                Some(b':') if bytes.get(end + 1) == Some(&b'-') => {
                    if text[end + 2..].contains('}') {
                        return true;
                    }
                }
                _ => {}
            }
        }
        index = start;
    }
    false
}

fn ambient_endpoint(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else { return false };
    if parsed.scheme() != "https" || parsed.host_str() != Some("api.anthropic.com") || parsed.port().is_some() {
        return false;
    }
    let path = parsed.path();
    path.starts_with("/v1/design/") || path == "/v1/claude/test/" || path == "/v1/pages/mcp"
}

fn remote_cache() -> bool {
    crate::tools::agent_prompt::env_bool("CLAUDE_CODE_REMOTE")
        && crate::runtime_env::var_os("CLAUDE_CODE_ENVIRONMENT_KIND").is_none()
        && crate::env_registry::env_tri("MCP_DISCOVERY_CACHE") == Some(true)
}

fn ineligible(config: &ServerConfig) -> Option<&'static str> {
    if let Some(off) = off_reason() {
        return Some(off);
    }
    if identity_changed() {
        return Some("identity-changed");
    }
    transport(config)?;
    let url = config.url.as_deref().unwrap_or("");
    if has_placeholder(url) || config.headers.values().any(|value| has_placeholder(value)) {
        return Some("env-placeholder");
    }
    let authorized = config.headers.keys().any(|key| key.eq_ignore_ascii_case("authorization"));
    if ambient_endpoint(url) && !authorized {
        return Some("ambient-credential");
    }
    if remote_cache() {
        return Some("ambient-credential");
    }
    if config.extra.get("discoveryCache") == Some(&Value::Bool(false)) {
        return Some("opt-out");
    }
    if helper(config) {
        return Some("headers-helper");
    }
    None
}

fn helper(config: &ServerConfig) -> bool {
    config.extra.get("headersHelper").is_some_and(|value| match value {
        Value::Null | Value::Bool(false) => false,
        Value::String(text) => !text.is_empty(),
        _ => true,
    })
}

pub fn eligible(config: &ServerConfig) -> bool {
    ineligible(config).is_none() && transport(config).is_some()
}

fn sorted(value: &Value) -> Value {
    match value {
        Value::Object(object) => {
            let mut keys: Vec<&String> = object.keys().collect();
            keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
            Value::Object(keys.into_iter().map(|key| (key.clone(), sorted(&object[key]))).collect())
        }
        Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
        other => other.clone(),
    }
}

fn identity_object(config: &ServerConfig) -> Value {
    let mut object = Map::new();
    if let Some(kind) = transport(config) {
        object.insert("type".into(), json!(kind));
    }
    let url = config.url.clone().unwrap_or_default();
    object.insert("url".into(), json!(sorted_query(&url)));
    if !config.headers.is_empty() {
        object.insert("headers".into(), json!(config.headers));
    }
    for key in ["headersHelper", "oauth", "timeout", "alwaysLoad", "bareElicitationCapability", "role", "toolPermissions"] {
        if let Some(value) = config.extra.get(key) {
            object.insert(key.into(), value.clone());
        }
    }
    if url.trim().is_empty() {
        object.insert("unconfigured".into(), json!(true));
    }
    Value::Object(object)
}

fn sorted_query(url: &str) -> String {
    if reqwest::Url::parse(url).is_err() {
        return url.to_string();
    }
    let Some(question) = url.find('?').filter(|at| url.find('#').is_none_or(|hash| *at < hash)) else {
        return url.to_string();
    };
    let (prefix, rest) = url.split_at(question + 1);
    let (query, fragment) = rest.find('#').map_or((rest, ""), |hash| rest.split_at(hash));
    let mut pairs: Vec<&str> = query.split('&').collect();
    pairs.sort_by(|a, b| {
        let name = |pair: &str| pair.split('=').next().unwrap_or("").encode_utf16().collect::<Vec<u16>>();
        name(a).cmp(&name(b))
    });
    format!("{prefix}{}{fragment}", pairs.join("&"))
}

fn cache_key(name: &str, config: &ServerConfig) -> String {
    let text = serde_json::to_string(&sorted(&identity_object(config))).unwrap_or_default();
    format!("{name}-{}", &sha256_hex(text.as_bytes())[..16])
}

enum Grant {
    Absent,
    Degenerate,
    Resolved(String),
}

fn grant(name: &str, config: &ServerConfig) -> Grant {
    let Some(store) = read_store() else { return Grant::Degenerate };
    grant_from_store(&store, &crate::mcp_oauth::server_key(name, config))
}

fn grant_from_store(store: &Value, key: &str) -> Grant {
    let Some(entry) = store.get("mcpOAuth").and_then(|entries| entries.get(key)).filter(|entry| !entry.is_null()) else {
        return Grant::Absent;
    };
    match entry.non_empty_str("refreshToken") {
        Some(token) => Grant::Resolved(sha256_hex(token.as_bytes())[..16].to_string()),
        None => Grant::Degenerate,
    }
}

fn file_name(cache_key: &str, fingerprint: &str, era: &str, ui: bool) -> String {
    let mut parts = vec![cache_key.to_string(), fingerprint.to_string(), format!("era:{era}"), crate::config::VERSION.to_string()];
    if ui {
        parts.push("offer:io.modelcontextprotocol/ui".to_string());
    }
    format!("{}.json", &sha256_hex(parts.join("\0").as_bytes())[..32])
}

fn cache_dir() -> PathBuf {
    crate::config::config_dir().join("mcp-discovery-cache")
}

fn ui_offer() -> bool {
    crate::tools::agent_prompt::env_bool("CLAUDE_CODE_MCP_APPS_HOST")
}

fn aad(cache_key: &str, fingerprint: &str) -> Vec<u8> {
    let mut out = AAD_DOMAIN.to_vec();
    out.push(SCHEMA_VERSION);
    for part in [cache_key, fingerprint] {
        out.extend_from_slice(&(part.len() as u32).to_be_bytes());
        out.extend_from_slice(part.as_bytes());
    }
    out
}

#[derive(Clone)]
struct Slot {
    path: PathBuf,
    fingerprint: String,
    cache_key: String,
    aad: Vec<u8>,
    leg: String,
}

static SLOTS: LazyLock<parking_lot::Mutex<HashMap<String, Slot>>> = LazyLock::new(Default::default);

fn slot(name: &str, config: &ServerConfig) -> Option<Slot> {
    let key = cache_key(name, config);
    let ui = ui_offer();
    let account = account_token()?;
    let memo = format!("{key}\0{account}\0era:{ERA}\0ui:{ui}");
    if let Some(slot) = SLOTS.lock().get(&memo) {
        return Some(slot.clone());
    }
    let slot = bound_slot(key, &account, grant(name, config), ui)?;
    SLOTS.lock().insert(memo, slot.clone());
    Some(slot)
}

fn bound_slot(key: String, account: &str, grant: Grant, ui: bool) -> Option<Slot> {
    let grant = match grant {
        Grant::Absent => "grant:none".to_string(),
        Grant::Resolved(hash) => format!("grant:{hash}"),
        Grant::Degenerate => return None,
    };
    let fingerprint = sha256_hex(format!("{account}\0{grant}").as_bytes());
    Some(Slot {
        path: cache_dir().join(file_name(&key, &fingerprint, ERA, ui)),
        aad: aad(&key, &fingerprint),
        leg: format!("{grant}\0era:{ERA}\0{account}"),
        fingerprint,
        cache_key: key,
    })
}

fn forget_slots(name: &str) {
    let prefix = format!("{name}-");
    SLOTS.lock().retain(|memo, _| {
        let Some(rest) = memo.strip_prefix(&prefix) else { return true };
        !(rest.len() > 16 && rest.as_bytes()[16] == 0 && rest[..16].bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()))
    });
}

fn grant_leg(name: &str, config: &ServerConfig) -> Option<String> {
    on().then(|| slot(name, config).map(|slot| slot.leg)).flatten()
}

static SEALING_KEY: parking_lot::Mutex<Option<[u8; KEY_LEN]>> = parking_lot::Mutex::new(None);

fn parse_key(value: Option<&Value>) -> Option<[u8; KEY_LEN]> {
    let text = value?.as_str()?;
    if text.len() != 44 || !text.ends_with('=') || !text[..43].bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'+' || byte == b'/') {
        return None;
    }
    base64::engine::general_purpose::STANDARD.decode(text).ok()?.try_into().ok()
}

fn read_store() -> Option<Value> {
    match crate::oauth::read_credentials_strict(crate::keychain::Inaccessible::FailureIfTransient) {
        crate::keychain::StrictRead::Failed => None,
        crate::keychain::StrictRead::Present(store) => Some(store),
        crate::keychain::StrictRead::Absent => Some(Value::Null),
    }
}

fn sealing_key() -> Option<[u8; KEY_LEN]> {
    if let Some(key) = *SEALING_KEY.lock() {
        return Some(key);
    }
    let store = read_store()?;
    if let Some(key) = parse_key(store.get(STORE_KEY)) {
        *SEALING_KEY.lock() = Some(key);
        return Some(key);
    }
    let mut fresh = [0u8; KEY_LEN];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut fresh).ok()?;
    let encoded = base64::engine::general_purpose::STANDARD.encode(fresh);
    let stored = crate::oauth::mutate_credentials(|root| {
        if parse_key(root.get(STORE_KEY)).is_some() {
            return false;
        }
        if !root.is_object() {
            *root = json!({});
        }
        root[STORE_KEY] = Value::String(encoded);
        true
    });
    stored.ok()?;
    let key = parse_key(read_store()?.get(STORE_KEY))?;
    *SEALING_KEY.lock() = Some(key);
    Some(key)
}

fn aead_key(key: &[u8; KEY_LEN]) -> ring::aead::LessSafeKey {
    ring::aead::LessSafeKey::new(ring::aead::UnboundKey::new(&ring::aead::AES_256_GCM, key).expect("32-byte key"))
}

fn key_digest(cache_key: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&Sha256::digest(cache_key.as_bytes())[..DIGEST_LEN])
}

fn seal(key: &[u8; KEY_LEN], slot: &Slot, plaintext: &str) -> Option<String> {
    let mut nonce = [0u8; NONCE_LEN];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut nonce).ok()?;
    let mut body = plaintext.as_bytes().to_vec();
    let tag = aead_key(key)
        .seal_in_place_separate_tag(ring::aead::Nonce::assume_unique_for_key(nonce), ring::aead::Aad::from(slot.aad.as_slice()), &mut body)
        .ok()?;
    let mut sealed = nonce.to_vec();
    sealed.extend_from_slice(&body);
    sealed.extend_from_slice(tag.as_ref());
    Some(format!("{SEAL_PREFIX}{}:{}", key_digest(&slot.cache_key), base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sealed)))
}

fn split_sealed(text: &str) -> Option<(&str, &str)> {
    let rest = text.strip_prefix(SEAL_PREFIX)?;
    let digest_len = (DIGEST_LEN * 4).div_ceil(3);
    if rest.len() <= digest_len || rest.as_bytes()[digest_len] != b':' {
        return None;
    }
    let (digest, body) = (&rest[..digest_len], &rest[digest_len + 1..]);
    let base64url = |part: &str| part.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-');
    (base64url(digest) && base64url(body)).then_some((digest, body))
}

fn open(key: &[u8; KEY_LEN], slot: &Slot, text: &str) -> Result<String, &'static str> {
    if !text.starts_with(SEAL_PREFIX) {
        return Err("v1");
    }
    let (digest, body) = split_sealed(text).ok_or("short")?;
    if digest != key_digest(&slot.cache_key) {
        return Err("header");
    }
    let mut bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(body).map_err(|_| "short")?;
    if bytes.len() < NONCE_LEN + TAG_LEN {
        return Err("short");
    }
    let nonce: [u8; NONCE_LEN] = bytes[..NONCE_LEN].try_into().map_err(|_| "short")?;
    let plain = aead_key(key)
        .open_in_place(ring::aead::Nonce::assume_unique_for_key(nonce), ring::aead::Aad::from(slot.aad.as_slice()), &mut bytes[NONCE_LEN..])
        .map_err(|_| "tag")?;
    String::from_utf8(plain.to_vec()).map_err(|_| "tag")
}

#[derive(Clone)]
pub(super) struct Entry {
    server_name: String,
    cache_key: String,
    saved_at: f64,
    tools_saved_at: Option<f64>,
    failures: u64,
    server_info: Option<Value>,
    era: Option<String>,
    capabilities: Value,
    tools: Vec<Value>,
    commands: Vec<Value>,
    resources: Vec<Value>,
    templates: Option<Vec<Value>>,
}

impl Entry {
    fn parse(value: &Value) -> Option<Entry> {
        let object = value.as_object()?;
        if object.get("v")?.as_u64()? != u64::from(SCHEMA_VERSION) {
            return None;
        }
        let objects = |key: &str| -> Option<Vec<Value>> {
            let items = object.get(key)?.as_array()?;
            items.iter().all(Value::is_object).then(|| items.clone())
        };
        let optional_number = |key: &str| -> Option<Option<f64>> {
            match object.get(key) {
                None => Some(None),
                Some(value) => value.as_f64().map(Some),
            }
        };
        let server_info = match object.get("serverInfo") {
            None => None,
            Some(info) => {
                info.get("name")?.as_str()?;
                info.get("version")?.as_str()?;
                Some(json!({ "name": info["name"], "version": info["version"] }))
            }
        };
        let era = match object.get("negotiatedEra") {
            None => None,
            Some(Value::String(era)) if ERAS.contains(&era.as_str()) => Some(era.clone()),
            Some(_) => return None,
        };
        let capabilities = object.get("capabilities").filter(|value| value.is_object())?.clone();
        Some(Entry {
            server_name: object.get("serverName")?.as_str()?.to_string(),
            cache_key: object.get("cacheKey")?.as_str()?.to_string(),
            saved_at: object.get("savedAt")?.as_f64()?,
            tools_saved_at: optional_number("toolsSavedAt")?,
            failures: object.get("consecutiveRefreshFailures")?.as_u64()?,
            server_info,
            era,
            capabilities,
            tools: objects("tools")?,
            commands: objects("commands")?,
            resources: objects("resources")?,
            templates: match object.get("templates") {
                None => None,
                Some(_) => Some(objects("templates")?),
            },
        })
    }

    fn to_value(&self) -> Value {
        let mut object = Map::new();
        object.insert("v".into(), json!(SCHEMA_VERSION));
        object.insert("serverName".into(), json!(self.server_name));
        object.insert("cacheKey".into(), json!(self.cache_key));
        object.insert("savedAt".into(), number(self.saved_at));
        if let Some(at) = self.tools_saved_at {
            object.insert("toolsSavedAt".into(), number(at));
        }
        object.insert("consecutiveRefreshFailures".into(), json!(self.failures));
        if let Some(info) = &self.server_info {
            object.insert("serverInfo".into(), info.clone());
        }
        if let Some(era) = &self.era {
            object.insert("negotiatedEra".into(), json!(era));
        }
        object.insert("capabilities".into(), self.capabilities.clone());
        object.insert("tools".into(), Value::Array(self.tools.clone()));
        object.insert("commands".into(), Value::Array(self.commands.clone()));
        object.insert("resources".into(), Value::Array(self.resources.clone()));
        if let Some(templates) = &self.templates {
            object.insert("templates".into(), Value::Array(templates.clone()));
        }
        Value::Object(object)
    }

    fn newest(&self) -> f64 {
        self.saved_at.max(self.tools_saved_at.unwrap_or(0.0))
    }

    fn replace_tools(&mut self, tools: Vec<Value>, fetched_at: f64) -> bool {
        if self.newest() > fetched_at { return false; }
        self.tools = tools;
        if fetched_at > self.saved_at { self.tools_saved_at = Some(fetched_at); }
        true
    }
}

fn number(value: f64) -> Value {
    if value.fract() == 0.0 && value.abs() < 9.0e15 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

enum ReadError {
    Refused,
    Io,
}

fn read_entry_file(path: &Path) -> Result<Option<String>, ReadError> {
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(ReadError::Io),
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => return Err(ReadError::Refused),
        Ok(_) => {}
    }
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(ReadError::Io),
    };
    if bytes.len() > MAX_BYTES {
        return Err(ReadError::Refused);
    }
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

fn write_entry_file(path: &Path, text: &str) -> std::io::Result<()> {
    let dir = cache_dir();
    std::fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    let temp = dir.join(format!(".{}.tmp.{}", path.file_name().and_then(|name| name.to_str()).unwrap_or("entry"), uuid::Uuid::new_v4().simple()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use crate::platform::OpenOptionsExt;
        options.mode(0o600).custom_flags(crate::platform::O_NOFOLLOW);
    }
    let result = (|| {
        use std::io::Write;
        let mut file = options.open(&temp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

fn delete_file(path: &Path) {
    let _ = std::fs::remove_file(path);
}

fn path_lock(path: &Path) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: LazyLock<parking_lot::Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> = LazyLock::new(Default::default);
    LOCKS.lock().entry(path.to_path_buf()).or_default().clone()
}

static TOMBSTONES: LazyLock<parking_lot::Mutex<HashMap<String, u64>>> = LazyLock::new(Default::default);

fn tombstone(cache_key: &str) -> u64 {
    TOMBSTONES.lock().get(cache_key).copied().unwrap_or(0)
}

fn bury(cache_key: &str) {
    *TOMBSTONES.lock().entry(cache_key.to_string()).or_insert(0) += 1;
}

async fn delete_entry(path: &Path) {
    let lock = path_lock(path);
    let _guard = lock.lock().await;
    delete_file(path);
}

fn read_slot(slot: &Slot) -> Option<Entry> {
    let text = match read_entry_file(&slot.path) {
        Ok(Some(text)) => text,
        Ok(None) => return None,
        Err(ReadError::Refused) => {
            delete_file(&slot.path);
            return None;
        }
        Err(ReadError::Io) => return None,
    };
    let Some(key) = sealing_key() else {
        latch_key_unavailable();
        return None;
    };
    let Ok(plain) = open(&key, slot, &text) else {
        delete_file(&slot.path);
        return None;
    };
    match serde_json::from_str::<Value>(&plain).ok().as_ref().and_then(Entry::parse) {
        Some(entry) => Some(entry),
        None => {
            delete_file(&slot.path);
            None
        }
    }
}

pub(super) enum Lookup {
    Fresh(Entry),
    Stale(Entry),
    Miss,
}

fn ttl_ms() -> f64 {
    (env_int("MCP_DISCOVERY_CACHE_TTL_S").unwrap_or(TTL_S) as f64 * 1000.0).min(max_stale_ms())
}

fn max_stale_ms() -> f64 {
    env_int("MCP_DISCOVERY_CACHE_MAX_STALE_S").unwrap_or(MAX_STALE_S).min(MAX_STALE_CAP_S) as f64 * 1000.0
}

fn strikes() -> u64 {
    env_int("MCP_DISCOVERY_CACHE_STRIKES").unwrap_or(STRIKES)
}

fn lookup(name: &str, config: &ServerConfig, now: f64) -> Lookup {
    if let Some(reason) = ineligible(config) {
        if matches!(reason, "opt-out" | "headers-helper") {
            purge_family(name, config);
        }
        return Lookup::Miss;
    }
    let Some(slot) = slot(name, config) else { return Lookup::Miss };
    let text = match read_entry_file(&slot.path) {
        Ok(Some(text)) => text,
        Ok(None) | Err(ReadError::Io) => return Lookup::Miss,
        Err(ReadError::Refused) => {
            delete_file(&slot.path);
            return Lookup::Miss;
        }
    };
    let Some(key) = sealing_key() else {
        latch_key_unavailable();
        return Lookup::Miss;
    };
    let Ok(plain) = open(&key, &slot, &text) else {
        delete_file(&slot.path);
        return Lookup::Miss;
    };
    let Some(entry) = serde_json::from_str::<Value>(&plain).ok().as_ref().and_then(Entry::parse) else {
        delete_file(&slot.path);
        return Lookup::Miss;
    };
    if entry.cache_key != slot.cache_key || entry.failures >= strikes() {
        delete_file(&slot.path);
        return Lookup::Miss;
    }
    let max_stale = max_stale_ms();
    if entry.newest() - now > max_stale {
        delete_file(&slot.path);
        return Lookup::Miss;
    }
    let age = (now - entry.saved_at).max(0.0);
    if age >= max_stale {
        delete_file(&slot.path);
        return Lookup::Miss;
    }
    let empty_tools = truthy(entry.capabilities.get("tools")) && entry.tools.is_empty();
    if age < ttl_ms() && !empty_tools {
        Lookup::Fresh(entry)
    } else {
        Lookup::Stale(entry)
    }
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0 && !n.is_nan()),
        Some(Value::String(text)) => !text.is_empty(),
        Some(_) => true,
    }
}

pub(super) struct Round {
    epoch: u64,
    leg: Option<String>,
    at: i64,
}

impl Round {
    pub(super) fn begin(name: &str, config: &ServerConfig) -> Round {
        forget_slots(name);
        let leg = if eligible(config) { grant_leg(name, config) } else { None };
        Round { epoch: epoch(), leg, at: now_ms() }
    }
}

#[derive(PartialEq)]
enum Verdict {
    Written,
    Superseded,
    Transient,
    Terminal,
}

fn sensitive_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    ["auth", "token", "key", "secret", "cookie", "session", "sig", "pass", "cred", "bearer"].iter().any(|word| lower.contains(word))
}

fn header_materials(name: &str, value: &str, add: &mut dyn FnMut(String)) {
    if !sensitive_name(name) {
        return;
    }
    add(value.trim().to_string());
    let stripped = {
        let trimmed = value.trim_start();
        let scheme_end = trimmed.find(char::is_whitespace);
        match scheme_end {
            Some(end) if trimmed[..end].chars().next().is_some_and(|c| c.is_ascii_alphabetic())
                && trimmed[..end].chars().all(|c| c.is_ascii_alphanumeric() || "!#$%&'*+.^_`|~-".contains(c))
                && !trimmed[end..].trim_start().is_empty() => trimmed[end..].trim_start().to_string(),
            _ => value.to_string(),
        }
    };
    add(stripped.trim().to_string());
    if name.eq_ignore_ascii_case("cookie") {
        for piece in value.split(';') {
            add(piece.split_once('=').map_or(piece, |(_, value)| value).trim().to_string());
        }
    }
}

fn encode_component(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn variants(material: &str) -> Vec<String> {
    let mut out = vec![material.to_string()];
    let escaped = serde_json::to_string(material).unwrap_or_default();
    let inner = escaped[1..escaped.len().saturating_sub(1)].to_string();
    if inner != material {
        out.push(inner);
    }
    let encoded = encode_component(material);
    if encoded != material {
        out.push(encoded);
    }
    out
}

fn oauth_secrets(store: &Value, key: &str) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(entry) = store.get("mcpOAuth").and_then(|entries| entries.get(key)) {
        for field in ["accessToken", "refreshToken", "clientSecret"] {
            if let Some(secret) = entry.get(field).and_then(Value::as_str) {
                out.push(secret.to_string());
            }
        }
    }
    if let Some(secret) = store.pointer(&format!("/mcpOAuthClientConfig/{}/clientSecret", key.replace('~', "~0").replace('/', "~1"))).and_then(Value::as_str) {
        out.push(secret.to_string());
    }
    out
}

fn secret_refusal(serialized: &str, config: &ServerConfig, secrets: &[String]) -> Option<&'static str> {
    let mut materials: HashSet<String> = HashSet::new();
    let mut add = |material: String| {
        if material.len() >= MIN_MATERIAL {
            materials.insert(material);
        }
    };
    for (name, value) in &config.headers {
        header_materials(name, value, &mut add);
    }
    if let Some(url) = config.url.as_deref().and_then(|url| reqwest::Url::parse(url).ok()) {
        for (name, value) in url.query_pairs() {
            if sensitive_name(&name) {
                for variant in variants(&value) {
                    add(variant);
                }
            }
        }
        for pair in url.query().unwrap_or("").split('&') {
            if let Some((name, value)) = pair.split_once('=').filter(|(name, _)| !name.is_empty()) {
                if sensitive_name(name) {
                    add(value.to_string());
                }
            }
        }
        for part in [url.password().unwrap_or(""), url.username()] {
            if !part.is_empty() {
                add(part.to_string());
                if let Ok(decoded) = urlencoding_decode(part) {
                    add(decoded);
                }
            }
        }
    }
    for secret in secrets {
        add(secret.clone());
    }
    if materials.len().saturating_mul(serialized.len()) > SCAN_BUDGET {
        return Some("scan_budget");
    }
    materials.iter().flat_map(|material| variants(material)).any(|variant| serialized.contains(&variant)).then_some("secret_material")
}

fn urlencoding_decode(text: &str) -> Result<String, ()> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = text.get(index + 1..index + 3).ok_or(())?;
            out.push(u8::from_str_radix(hex, 16).map_err(|_| ())?);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).map_err(|_| ())
}

fn guarded_write(
    name: &str, config: &ServerConfig, target_slot: &Slot, entry: &Entry, round: &Round,
    generation: u64, lifecycle_generation: Option<u64>,
) -> Verdict {
    if !on() || tombstone(&target_slot.cache_key) != generation || round.epoch != epoch() {
        return Verdict::Superseded;
    }
    let Some(key) = sealing_key() else {
        latch_key_unavailable();
        return Verdict::Superseded;
    };
    let Some(store) = read_store() else { return Verdict::Transient };
    let credential_key = crate::mcp_oauth::server_key(name, config);
    let Some(current) = account_token().and_then(|account| {
        bound_slot(target_slot.cache_key.clone(), &account, grant_from_store(&store, &credential_key), ui_offer())
    }) else { return Verdict::Superseded };
    if !same_write_slot(target_slot, &current, round) { return Verdict::Superseded; }
    let secrets = oauth_secrets(&store, &credential_key);
    let serialized = entry.to_value().to_string();
    if serialized.len() > MAX_BYTES {
        return Verdict::Terminal;
    }
    if !on() {
        return Verdict::Superseded;
    }
    if secret_refusal(&serialized, config, &secrets).is_some() {
        return Verdict::Terminal;
    }
    let Some(sealed) = seal(&key, target_slot, &serialized) else { return Verdict::Transient };
    if sealed.len() > MAX_BYTES {
        return Verdict::Terminal;
    }
    let _publication = lifecycle_generation.map(|_| {
        super::DISCOVERY_PUBLICATION.lock().unwrap_or_else(|error| error.into_inner())
    });
    if lifecycle_generation.is_some_and(|live| !super::generation_is_current(name, live))
        || tombstone(&target_slot.cache_key) != generation || round.epoch != epoch()
    {
        return Verdict::Superseded;
    }
    match write_entry_file(&target_slot.path, &sealed) {
        Ok(()) => Verdict::Written,
        Err(_) => Verdict::Transient,
    }
}

fn same_write_slot(target: &Slot, current: &Slot, round: &Round) -> bool {
    current.path == target.path && Some(&current.leg) == round.leg.as_ref()
}

pub(super) struct Listing {
    pub server_info: Option<Value>,
    pub capabilities: Value,
    pub tools: Option<Vec<Value>>,
    pub prompts: Option<Vec<Value>>,
    pub resources: Option<Vec<Value>>,
    pub templates: Option<Vec<Value>>,
}

async fn write(name: &str, config: &ServerConfig, entry: Entry, round: &Round) -> Verdict {
    let generation = tombstone(&entry.cache_key);
    if round.epoch != epoch() || round.leg.is_none() || !eligible(config) {
        return Verdict::Superseded;
    }
    let Some(slot) = slot(name, config) else { return Verdict::Superseded };
    if Some(&slot.leg) != round.leg.as_ref() {
        return Verdict::Superseded;
    }
    let lock = path_lock(&slot.path);
    let _guard = lock.lock().await;
    if !eligible(config) || matches!(grant(name, config), Grant::Degenerate) {
        return Verdict::Superseded;
    }
    match read_entry_file(&slot.path) {
        Err(ReadError::Io) => return Verdict::Transient,
        Ok(Some(text)) => {
            let existing = sealing_key()
                .and_then(|key| open(&key, &slot, &text).ok())
                .and_then(|plain| serde_json::from_str::<Value>(&plain).ok())
                .and_then(|value| Entry::parse(&value));
            if existing.is_some_and(|existing| existing.newest() > entry.saved_at) {
                return Verdict::Superseded;
            }
        }
        Ok(None) | Err(ReadError::Refused) => {}
    }
    guarded_write(name, config, &slot, &entry, round, generation, None)
}

fn strip_server(rows: &[Value]) -> Vec<Value> {
    rows.iter().map(|row| {
        let mut row = row.clone();
        if let Some(object) = row.as_object_mut() {
            object.remove("server");
        }
        row
    }).collect()
}

fn with_server(rows: &[Value], server: &str) -> Vec<Value> {
    rows.iter().map(|row| {
        let mut row = row.clone();
        if let Some(object) = row.as_object_mut() {
            object.insert("server".into(), Value::String(server.to_string()));
        }
        row
    }).collect()
}

static PERSISTED: LazyLock<parking_lot::Mutex<HashMap<String, bool>>> = LazyLock::new(Default::default);

pub(super) async fn persist_live(name: &str, config: &ServerConfig, round: &Round, listing: Listing) {
    let persisted = persist(name, config, round, listing).await;
    PERSISTED.lock().insert(name.to_string(), persisted);
}

async fn persist(name: &str, config: &ServerConfig, round: &Round, listing: Listing) -> bool {
    if !on() || !eligible(config) || super::disabled_for_project(name) || super::dial_refusal(name, config).is_some() {
        return true;
    }
    if round.epoch != epoch() {
        return true;
    }
    let (Some(tools), Some(commands), Some(resources), Some(templates)) =
        (listing.tools, listing.prompts, listing.resources, listing.templates)
    else {
        return false;
    };
    let server_info = listing.server_info.and_then(|info| {
        Some(json!({ "name": info.get("name")?.as_str()?, "version": info.get("version")?.as_str()? }))
    });
    let entry = Entry {
        server_name: name.to_string(),
        cache_key: cache_key(name, config),
        saved_at: round.at as f64,
        tools_saved_at: None,
        failures: 0,
        server_info,
        era: None,
        capabilities: if listing.capabilities.is_object() { listing.capabilities } else { json!({}) },
        tools,
        commands,
        resources: strip_server(&resources),
        templates: Some(strip_server(&templates)),
    };
    write(name, config, entry, round).await != Verdict::Terminal
}

pub(super) struct ToolsRefresh {
    config: ServerConfig,
    slot: Slot,
    round: Round,
    deletion: u64,
}

impl ToolsRefresh {
    pub(super) fn begin(server: &str) -> Option<Self> {
        if !on() { return None; }
        let config = super::server_config(server)?;
        if !eligible(&config) || super::disabled_for_project(server) || super::dial_refusal(server, &config).is_some() {
            return None;
        }
        let epoch = epoch();
        let account = account_token()?;
        let key = cache_key(server, &config);
        let deletion = tombstone(&key);
        let slot = bound_slot(key, &account, grant(server, &config), ui_offer())?;
        if !std::fs::symlink_metadata(&slot.path).is_ok_and(|meta| meta.is_file()) { return None; }
        let round = Round { epoch, leg: Some(slot.leg.clone()), at: now_ms() };
        Some(Self { config, slot, round, deletion })
    }

    pub(super) async fn persist(self, server: &str, generation: u64, tools: Vec<Value>) {
        let fetched_at = now_ms() as f64;
        let lock = path_lock(&self.slot.path);
        let _guard = lock.lock().await;
        if !super::generation_is_current(server, generation) || self.round.epoch != epoch()
            || tombstone(&self.slot.cache_key) != self.deletion
        {
            return;
        }
        let Some(mut entry) = read_slot(&self.slot) else { return };
        if entry.cache_key != self.slot.cache_key || !entry.replace_tools(tools, fetched_at) { return; }
        guarded_write(server, &self.config, &self.slot, &entry, &self.round, self.deletion, Some(generation));
    }
}

async fn strike(name: &str, config: &ServerConfig, round: &Round) {
    if round.epoch != epoch() || round.leg.is_none() || !eligible(config) {
        return;
    }
    let generation = tombstone(&cache_key(name, config));
    let Some(slot) = slot(name, config) else { return };
    if Some(&slot.leg) != round.leg.as_ref() {
        return;
    }
    let lock = path_lock(&slot.path);
    let _guard = lock.lock().await;
    let Some(mut entry) = read_slot(&slot) else { return };
    entry.failures += 1;
    if entry.failures >= strikes() {
        bury(&slot.cache_key);
        delete_file(&slot.path);
        return;
    }
    guarded_write(name, config, &slot, &entry, round, generation, None);
}

fn purge_keys(keys: &HashSet<String>) {
    for key in keys {
        bury(key);
    }
    let digests: HashSet<String> = keys.iter().map(|key| key_digest(key)).collect();
    let Ok(entries) = std::fs::read_dir(cache_dir()) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        match read_entry_file(&path) {
            Ok(Some(text)) => match split_sealed(&text) {
                Some((digest, _)) if digests.contains(digest) => delete_file(&path),
                Some(_) => {}
                None => delete_file(&path),
            },
            Ok(None) | Err(ReadError::Io) => {}
            Err(ReadError::Refused) => delete_file(&path),
        }
    }
}

fn purge_family(name: &str, config: &ServerConfig) {
    let mut keys = HashSet::new();
    keys.insert(cache_key(name, config));
    let mut without = config.clone();
    without.extra.remove("headersHelper");
    keys.insert(cache_key(name, &without));
    let Some(fingerprint) = slot(name, config).map(|slot| slot.fingerprint) else {
        purge_keys(&keys);
        return;
    };
    for key in &keys {
        bury(key);
        for era in ERAS {
            for ui in [false, true] {
                delete_file(&cache_dir().join(file_name(key, &fingerprint, era, ui)));
            }
        }
    }
}

pub(super) async fn drop_entry(name: &str, config: &ServerConfig) {
    if transport(config).is_none() || !deletes_allowed() {
        return;
    }
    let key = cache_key(name, config);
    bury(&key);
    let mut keys = HashSet::new();
    keys.insert(key.clone());
    if let Some(slot) = slot(name, config) {
        let mut paths = vec![slot.path.clone()];
        for era in ERAS {
            for ui in [false, true] {
                let path = cache_dir().join(file_name(&key, &slot.fingerprint, era, ui));
                if path != slot.path {
                    paths.push(path);
                }
            }
        }
        for path in paths {
            delete_entry(&path).await;
        }
    }
    purge_keys(&keys);
}

static CACHED_AT: LazyLock<parking_lot::Mutex<HashMap<String, f64>>> = LazyLock::new(Default::default);

pub(super) fn serve_cached(name: &str, config: &ServerConfig, generation: u64) -> Option<Vec<ToolDef>> {
    transport(config)?;
    let (entry, stale) = match lookup(name, config, now_ms() as f64) {
        Lookup::Fresh(entry) => (entry, false),
        Lookup::Stale(entry) => (entry, true),
        Lookup::Miss => return None,
    };
    if truthy(entry.capabilities.pointer("/experimental/claude~1channel")) || super::skills::capable(name, &entry.capabilities) {
        return None;
    }
    let round = Round { epoch: epoch(), leg: grant_leg(name, config), at: now_ms() };
    let defs = {
        let _publication = super::DISCOVERY_PUBLICATION.lock().unwrap_or_else(|error| error.into_inner());
        if !super::generation_is_current(name, generation) {
            return Some(Vec::new());
        }
        let mut defs = super::register_tools(name, entry.tools.clone(), generation);
        let rows = with_server(&entry.resources, name);
        let declares = truthy(entry.capabilities.get("resources")) || !rows.is_empty();
        defs.extend(resources::publish_locked(name, generation, Some(entry.capabilities.clone()), declares.then_some(rows)));
        prompts::publish(name, Some(entry.capabilities.clone()), Some(entry.commands.clone()));
        let templates = with_server(entry.templates.as_deref().unwrap_or(&[]), name);
        if !templates.is_empty() {
            TEMPLATES.lock().insert(name.to_string(), Value::Array(templates));
        }
        CACHED_AT.lock().insert(name.to_string(), entry.saved_at);
        super::FAILURE_DETAILS.lock().remove(name);
        super::status_map().lock().unwrap().insert(name.to_string(), ("cached".to_string(), false, None));
        super::context_schema_changed();
        defs
    };
    if stale {
        let (name, config) = (name.to_string(), config.clone());
        tokio::spawn(async move { revalidate(name, config, round).await });
    }
    Some(defs)
}

fn refresh_lock(name: &str, config: &ServerConfig) -> Option<Box<dyn FnOnce() + Send>> {
    let Some(slot) = slot(name, config) else { return Some(Box::new(|| {})) };
    if std::fs::create_dir_all(cache_dir()).is_err() {
        return Some(Box::new(|| {}));
    }
    let lock = PathBuf::from(format!("{}.lock", slot.path.display()));
    let release = |lock: PathBuf| -> Box<dyn FnOnce() + Send> { Box::new(move || { let _ = std::fs::remove_dir(&lock); }) };
    match std::fs::create_dir(&lock) {
        Ok(()) => Some(release(lock)),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let stale = std::fs::metadata(&lock).and_then(|meta| meta.modified()).ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age > LOCK_STALE);
            if stale && std::fs::remove_dir(&lock).is_ok() && std::fs::create_dir(&lock).is_ok() {
                return Some(release(lock));
            }
            None
        }
        Err(_) => Some(Box::new(|| {})),
    }
}

async fn revalidate(name: String, config: ServerConfig, round: Round) {
    let Some(release) = refresh_lock(&name, &config) else { return };
    if !super::disabled_for_project(&name) && super::dial_refusal(&name, &config).is_none() {
        let landed = adopt(&name, &config, "MCP discovery-cache stale refresh", None).await;
        let persisted = PERSISTED.lock().get(&name).copied().unwrap_or(true);
        if landed.is_err() || !persisted {
            strike(&name, &config, &round).await;
        }
    }
    release();
}

fn dial_timeout() -> Duration {
    Duration::from_millis(env_int("MCP_TIMEOUT").unwrap_or(30_000).min(2_147_483_647))
}

fn needs_auth_message(name: &str) -> String {
    if super::is_reply_server(name) {
        return super::reply_server_note(super::ReplyServerLoss::NeedsAuth);
    }
    format!("MCP server \"{name}\" needs authentication")
}

fn not_connected_message(name: &str) -> String {
    if super::is_reply_server(name) {
        return super::reply_server_note(super::ReplyServerLoss::Failed);
    }
    let failure = super::FAILURE_DETAILS.lock().get(name).and_then(|(_, text)| text.clone());
    let issue = super::status_map().lock().unwrap().get(name).and_then(|(_, _, issue)| issue.clone());
    let detail = failure.or(issue)
        .filter(|_| on())
        .map(|text| crate::mcp_oauth::sanitize_text(&text, 200))
        .filter(|text| !text.is_empty());
    match detail {
        Some(detail) => format!("MCP server \"{name}\" is not connected: {detail}"),
        None => format!("MCP server \"{name}\" is not connected"),
    }
}

fn registered_tools(name: &str) -> Vec<String> {
    let stubs = super::auth_stubs().lock().clone();
    super::tool_map().lock().unwrap().iter()
        .filter(|(full, (owner, _))| owner == name && !resources::is_tool(full) && !stubs.contains(*full))
        .map(|(full, _)| full.clone())
        .collect()
}

fn retire(server: &str, mut names: HashSet<String>) {
    if names.is_empty() {
        return;
    }
    let _publication = super::DISCOVERY_PUBLICATION.lock().unwrap_or_else(|error| error.into_inner());
    {
        let mut tools = super::tool_map().lock().unwrap();
        names.retain(|name| {
            if tools.get(name).is_some_and(|(owner, _)| owner != server) {
                return false;
            }
            tools.remove(name);
            true
        });
    }
    super::SERVER_TOOLS.lock().prune(server, |tool| names.contains(&tool.full_name));
    super::retire_tool_metadata_locked(&names);
    super::context_schema_changed();
}

async fn adopt(name: &str, config: &ServerConfig, context: &str, own_strike: Option<&Round>) -> Result<(), String> {
    let lazy = own_strike.is_some();
    let lock = super::lifecycle_lock(name);
    let guard = lock.lock_owned().await;
    match super::status_of(name).as_deref() {
        Some("cached") => {}
        Some("connected") => return Ok(()),
        Some("needs-auth") => return Err(needs_auth_message(name)),
        _ => return Err(not_connected_message(name)),
    }
    let generation = super::lifecycle_state(name).borrow().generation;
    let cached = registered_tools(name);
    let (server, config_owned) = (name.to_string(), config.clone());
    let strike_round = own_strike.map(|round| Round { epoch: round.epoch, leg: round.leg.clone(), at: round.at });
    let dial = tokio::spawn(async move {
        let _guard = guard;
        super::connect_server_inner(server.clone(), config_owned.clone(), generation, None).await;
        let status = super::status_of(&server);
        let live: HashSet<String> = super::SERVER_TOOLS.lock().by_server.get(&server)
            .map(|tools| tools.iter().map(|tool| tool.full_name.clone()).collect())
            .unwrap_or_default();
        let connected = status.as_deref() == Some("connected");
        retire(&server, cached.into_iter().filter(|full| !connected || !live.contains(full)).collect());
        TEMPLATES.lock().remove(&server);
        CACHED_AT.lock().remove(&server);
        if status.as_deref() == Some("failed") {
            if let Some(round) = &strike_round {
                strike(&server, &config_owned, round).await;
            }
        }
        status
    });
    let joined = if lazy {
        match tokio::time::timeout(dial_timeout(), dial).await {
            Ok(joined) => joined,
            Err(_) if super::is_reply_server(name) => return Err(super::reply_server_note(super::ReplyServerLoss::FailedRetrying)),
            Err(_) => return Err(format!("{context} for '{name}' timed out connecting")),
        }
    } else {
        dial.await
    };
    let status = joined.unwrap_or(None);
    match status.as_deref() {
        Some("connected") => Ok(()),
        Some("needs-auth") => Err(needs_auth_message(name)),
        _ => Err(not_connected_message(name)),
    }
}

pub(crate) async fn ensure_connected(name: &str, context: &str) -> Result<(), String> {
    if super::status_of(name).as_deref() != Some("cached") {
        return Ok(());
    }
    let Some(config) = super::CONFIGURED_SERVERS.lock().get(name).cloned() else {
        return Err(not_connected_message(name));
    };
    if super::dial_refusal(name, &config).is_some() {
        return Err(format!("MCP server \"{name}\" is blocked by managed policy"));
    }
    if super::disabled_for_project(name) {
        return Err(format!("MCP server \"{name}\" is disabled \u{2014} re-enable it via /mcp to use its tools"));
    }
    let round = Round { epoch: epoch(), leg: grant_leg(name, &config), at: now_ms() };
    adopt(name, &config, context, Some(&round)).await
}

pub fn status_text(name: &str, tools: usize) -> Option<String> {
    let saved = *CACHED_AT.lock().get(name)?;
    let plural = if tools == 1 { "tool" } else { "tools" };
    Some(format!("cached {} \u{b7} connects on first use \u{b7} {tools} {plural}", narrow_ago(now_ms() as f64 - saved)))
}

fn narrow_ago(elapsed_ms: f64) -> String {
    let seconds = (elapsed_ms / 1000.0).trunc() as i64;
    const UNITS: [(i64, &str); 7] = [(31_536_000, "y"), (2_592_000, "mo"), (604_800, "w"), (86_400, "d"), (3_600, "h"), (60, "m"), (1, "s")];
    for (size, unit) in UNITS {
        if seconds.abs() >= size {
            let count = seconds / size;
            return if seconds < 0 { format!("in {}{unit}", count.abs()) } else { format!("{count}{unit} ago") };
        }
    }
    if seconds <= 0 { "0s ago".to_string() } else { "in 0s".to_string() }
}

static TEMPLATES: LazyLock<parking_lot::Mutex<Map<String, Value>>> = LazyLock::new(Default::default);
static TEMPLATE_LISTS: LazyLock<parking_lot::Mutex<HashMap<String, Vec<Value>>>> = LazyLock::new(Default::default);
static REFRESHING: LazyLock<parking_lot::Mutex<HashSet<String>>> = LazyLock::new(Default::default);

pub fn templates() -> Vec<Value> {
    TEMPLATES.lock().values().filter_map(Value::as_array).flatten().cloned().collect()
}

pub(super) fn server_templates(name: &str) -> Option<Vec<Value>> {
    TEMPLATES.lock().get(name).and_then(Value::as_array).cloned()
}

pub(super) fn forget_templates(name: &str) {
    TEMPLATES.lock().remove(name);
    TEMPLATE_LISTS.lock().remove(name);
    CACHED_AT.lock().remove(name);
}

fn normalize_template(template: &Value, server: &str) -> Result<Value> {
    let object = template.as_object().ok_or_else(|| anyhow::anyhow!("resource template is not an object"))?;
    let string = |key: &str, required: bool| -> Result<Option<Value>> {
        match object.get(key) {
            Some(Value::String(text)) => Ok(Some(Value::String(text.clone()))),
            None if !required => Ok(None),
            _ => anyhow::bail!("resource template {key} is not a string"),
        }
    };
    let mut out = Map::new();
    let mut put = |key: &str, value: Option<Value>| {
        if let Some(value) = value {
            out.insert(key.to_string(), value);
        }
    };
    put("name", string("name", true)?);
    put("title", string("title", false)?);
    put("icons", match object.get("icons") {
        None => None,
        Some(Value::Array(icons)) => Some(Value::Array(icons.iter().map(resources::icon).collect::<Result<_>>()?)),
        Some(_) => anyhow::bail!("resource template icons is not an array"),
    });
    put("uriTemplate", string("uriTemplate", true)?);
    put("description", string("description", false)?);
    put("mimeType", string("mimeType", false)?);
    put("annotations", match object.get("annotations") {
        None => None,
        Some(annotations) => Some(resources::normalize_annotations(annotations)?),
    });
    put("_meta", match object.get("_meta") {
        None => None,
        Some(meta @ Value::Object(_)) => Some(meta.clone()),
        Some(_) => anyhow::bail!("resource template _meta is not an object"),
    });
    out.insert("server".into(), Value::String(server.to_string()));
    Ok(Value::Object(out))
}

async fn fetch_templates(server: &str, shared: &SharedClient, generation: u64) -> Result<Vec<Value>> {
    match resources::walk_list(server, shared, generation, "resources/templates/list", "resourceTemplates", normalize_template).await {
        Err(error) if resources::method_not_found(&error) => Ok(Vec::new()),
        result => result,
    }
}

pub(super) async fn refresh_server_templates(server: &str, shared: &SharedClient, generation: u64) {
    let Ok(rows) = fetch_templates(server, shared, generation).await else { return };
    let _publication = super::DISCOVERY_PUBLICATION.lock().unwrap_or_else(|error| error.into_inner());
    if !super::generation_is_current(server, generation) { return; }
    TEMPLATE_LISTS.lock().insert(server.to_string(), rows.clone());
    TEMPLATES.lock().insert(server.to_string(), Value::Array(rows));
}

async fn list_templates(server: &str, shared: &SharedClient, generation: u64) -> Result<Vec<Value>> {
    if let Some(rows) = TEMPLATE_LISTS.lock().get(server) {
        return Ok(rows.clone());
    }
    let rows = fetch_templates(server, shared, generation).await?;
    let _publication = super::DISCOVERY_PUBLICATION.lock().unwrap_or_else(|error| error.into_inner());
    if super::generation_is_current(server, generation) {
        TEMPLATE_LISTS.lock().insert(server.to_string(), rows.clone());
    }
    Ok(rows)
}

pub(super) async fn templates_at_connect(server: &str, config: &ServerConfig, shared: &SharedClient, generation: u64, init: Option<&Value>) -> Option<Vec<Value>> {
    let declares = truthy(init.and_then(|init| init.pointer("/capabilities/resources")));
    if !declares || !eligible(config) {
        return Some(Vec::new());
    }
    list_templates(server, shared, generation).await.ok()
}

pub fn refresh_templates() {
    let order: Vec<String> = super::server_order().lock().unwrap_or_else(|error| error.into_inner())
        .iter().map(|(name, _)| name.clone()).collect();
    let connected: Vec<String> = order.into_iter().filter(|name| super::status_of(name).as_deref() == Some("connected")).collect();
    if connected.is_empty() {
        return;
    }
    let wanted: Vec<String> = {
        let known = TEMPLATES.lock();
        let mut refreshing = REFRESHING.lock();
        connected.into_iter().filter(|name| !known.contains_key(name) && refreshing.insert(name.clone())).collect()
    };
    if wanted.is_empty() {
        return;
    }
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        REFRESHING.lock().retain(|name| !wanted.contains(name));
        return;
    };
    runtime.spawn(async move {
        let listings = futures_util::future::join_all(wanted.iter().map(|name| async move {
            let rows = match session(name).await {
                Some((shared, generation)) if declares_resources(name) => list_templates(name, &shared, generation).await.unwrap_or_default(),
                _ => Vec::new(),
            };
            (name.clone(), rows)
        })).await;
        let mut known = TEMPLATES.lock();
        for (name, rows) in listings {
            REFRESHING.lock().remove(&name);
            if known.contains_key(&name) || super::status_of(&name).as_deref() != Some("connected") {
                continue;
            }
            known.insert(name, Value::Array(rows));
        }
    });
}

fn declares_resources(name: &str) -> bool {
    resources::capabilities(name).is_some_and(|caps| truthy(caps.get("resources")))
}

async fn session(server: &str) -> Option<(SharedClient, u64)> {
    let shared = super::clients().lock().await.get(server).cloned()?;
    let generation = super::lifecycle_state(server).borrow().generation;
    Some((shared, generation))
}

pub(super) async fn complete_template(server: &str, uri_template: &str, argument: &str, value: &str, resolved: &Map<String, Value>) -> Vec<String> {
    if !resources::capabilities(server).is_some_and(|caps| truthy(caps.get("completions"))) {
        return Vec::new();
    }
    let Some((shared, generation)) = session(server).await else { return Vec::new() };
    let mut params = json!({
        "ref": { "type": "ref/resource", "uri": uri_template },
        "argument": { "name": argument, "value": value },
    });
    if !resolved.is_empty() {
        params["context"] = json!({ "arguments": resolved });
    }
    match super::session_call(server, &shared, "completion/complete", generation, params, None, false).await {
        Ok(Some(result)) => result.pointer("/completion/values").and_then(Value::as_array)
            .filter(|values| values.iter().all(Value::is_string))
            .map(|values| values.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(url: &str) -> ServerConfig {
        ServerConfig { kind: Some("http".into()), url: Some(url.into()), ..Default::default() }
    }

    #[test]
    fn placeholders_match_the_reference_pattern() {
        assert!(has_placeholder("https://x/${TOKEN}"));
        assert!(has_placeholder("${A_1:-fallback}"));
        assert!(!has_placeholder("${1A}"));
        assert!(!has_placeholder("$TOKEN"));
    }

    #[test]
    fn query_parameters_sort_by_name() {
        assert_eq!(sorted_query("https://h/p?b=2&a=1#f"), "https://h/p?a=1&b=2#f");
    }

    #[test]
    fn cache_key_is_name_and_digest() {
        let key = cache_key("docs", &config("https://h/mcp"));
        assert!(key.starts_with("docs-"));
        assert_eq!(key.len(), "docs-".len() + 16);
        assert_eq!(key, cache_key("docs", &config("https://h/mcp")));
        assert_ne!(key, cache_key("docs", &config("https://h/other")));
    }

    #[test]
    fn sealed_entries_open_only_for_their_slot() {
        let slot = Slot {
            path: PathBuf::from("/nonexistent"),
            fingerprint: "fp".into(),
            cache_key: "docs-0123456789abcdef".into(),
            aad: aad("docs-0123456789abcdef", "fp"),
            leg: String::new(),
        };
        let key = [7u8; KEY_LEN];
        let sealed = seal(&key, &slot, "{\"v\":1}").unwrap();
        assert!(sealed.starts_with("v2:"));
        assert_eq!(open(&key, &slot, &sealed).unwrap(), "{\"v\":1}");
        let other = Slot { aad: aad("docs-0123456789abcdef", "other"), ..slot.clone() };
        assert_eq!(open(&key, &other, &sealed), Err("tag"));
        assert_eq!(open(&key, &slot, "plain"), Err("v1"));
    }

    #[test]
    fn narrow_ages_use_the_largest_unit() {
        assert_eq!(narrow_ago(0.0), "0s ago");
        assert_eq!(narrow_ago(59_000.0), "59s ago");
        assert_eq!(narrow_ago(300_000.0), "5m ago");
        assert_eq!(narrow_ago(7_200_000.0), "2h ago");
    }

    #[test]
    fn credentials_in_the_entry_refuse_the_write() {
        let mut server = config("https://h/mcp?api_key=supersecretvalue");
        server.headers.insert("Authorization".into(), "Bearer abcdefghijkl".into());
        assert_eq!(secret_refusal("{\"x\":\"abcdefghijkl\"}", &server, &[]), Some("secret_material"));
        assert_eq!(secret_refusal("{\"x\":\"supersecretvalue\"}", &server, &[]), Some("secret_material"));
        assert_eq!(secret_refusal("{\"x\":\"harmless\"}", &server, &[]), None);
    }

    #[test]
    fn a_tool_refresh_only_changes_tools_and_refuses_to_replace_a_newer_listing() {
        let value = json!({
            "v":SCHEMA_VERSION,"serverName":"docs","cacheKey":"docs-fixture","savedAt":10,
            "consecutiveRefreshFailures":2,"capabilities":{"resources":{}},
            "tools":[{"name":"old"}],"commands":[{"name":"prompt"}],
            "resources":[{"uri":"file:///one"}],"templates":[{"uriTemplate":"file:///{id}"}]
        });
        let mut entry = Entry::parse(&value).unwrap();
        assert!(entry.replace_tools(vec![json!({"name":"fresh"})], 12.0));
        assert!(!entry.replace_tools(vec![json!({"name":"stale"})], 11.0));
        let mut expected = value;
        expected["tools"] = json!([{"name":"fresh"}]);
        expected["toolsSavedAt"] = json!(12);
        assert_eq!(entry.to_value(), expected);
    }

    #[test]
    fn an_existing_tool_cache_cannot_be_rebound_to_a_new_account_or_grant() {
        let slot = |account, refresh| {
            let store = json!({"mcpOAuth":{"fixture":{"refreshToken":refresh}}});
            bound_slot("docs-fixture".into(), account, grant_from_store(&store, "fixture"), false).unwrap()
        };
        let original = slot("acct:first|org:one", "original-grant");
        let round = Round { epoch:0, leg:Some(original.leg.clone()), at:10 };
        assert!(same_write_slot(&original, &slot("acct:first|org:one", "original-grant"), &round));
        assert!(!same_write_slot(&original, &slot("acct:second|org:one", "original-grant"), &round));
        assert!(!same_write_slot(&original, &slot("acct:first|org:one", "changed-grant"), &round));
    }
}
