mod cache;
mod extract;
mod manifest;
pub(crate) mod user_config;

use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub(crate) fn is_bundle(spec: &str) -> bool {
    spec.ends_with(".mcpb") || spec.ends_with(".dxt")
}

fn is_url(spec: &str) -> bool {
    spec.starts_with("http://") || spec.starts_with("https://")
}

pub(super) fn decode_text(bytes: &[u8]) -> String {
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    String::from_utf8_lossy(bytes).into_owned()
}

pub(crate) fn shown(spec: &str) -> String {
    let Ok(mut url) = reqwest::Url::parse(spec) else { return spec.to_string() };
    if !url.has_host() {
        return spec.to_string();
    }
    let credentials = !url.username().is_empty() || url.password().is_some();
    if !credentials && url.query().is_none() && url.fragment().is_none() {
        return spec.to_string();
    }
    if credentials && format!("{}{}", url.path(), url.query().unwrap_or("")).contains('@') {
        return "[redacted URL]".into();
    }
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    url.to_string()
}

pub(crate) fn listed_entry(spec: &str) -> Value {
    let target = if is_url(spec) {
        shown(spec)
    } else {
        let path = shown(spec);
        if path.starts_with("./") { path } else { format!("./{path}") }
    };
    json!({ "name": target, "type": "mcpb", "target": target })
}

fn plugins_dir() -> PathBuf {
    match crate::runtime_env::var("CLAUDE_CODE_PLUGIN_CACHE_DIR").ok().filter(|dir| !dir.is_empty()) {
        Some(dir) => {
            let home = crate::platform::home_dir().map(|home| home.to_string_lossy().into_owned()).unwrap_or_default();
            PathBuf::from(crate::node_path::resolve(&crate::bash_ast::perm::tilde(&dir, &home)))
        }
        None => crate::plugin_market::plugins_dir(),
    }
}

fn env_dir() -> Option<PathBuf> {
    let dir = crate::runtime_env::var("CLAUDE_CODE_PLUGIN_MCPB_DIR").ok().filter(|dir| crate::platform::is_absolute(std::ffi::OsStr::new(dir)))?;
    let dir = PathBuf::from(crate::node_path::resolve(&dir));
    let cwd = std::env::current_dir().ok()?;
    (!cwd.starts_with(&dir) && !dir.starts_with(&cwd)).then_some(dir)
}

pub(crate) fn cache_dir() -> PathBuf {
    env_dir().unwrap_or_else(|| plugins_dir().join("mcpb"))
}

fn zip_cache() -> bool {
    crate::env_registry::env_bool("CLAUDE_CODE_PLUGIN_USE_ZIP_CACHE")
}

fn session_dir() -> Result<PathBuf, String> {
    if zip_cache() {
        return crate::plugin_market::inline::session_cache().map(|dir| dir.join("mcpb"));
    }
    Ok(cache_dir())
}

const DOWNLOAD_TIMEOUT: Duration = Duration::from_millis(120_000);

fn download_client() -> reqwest::ClientBuilder {
    crate::bridge::proxy::configure_for(crate::onboarding::provider::extra_roots(crate::runtime_env::http_builder()), "tengu_smooth_avalanche")
}

fn download(url: &str, client: reqwest::ClientBuilder, progress: Option<&dyn Fn(&str)>) -> Result<Vec<u8>, String> {
    let shown_url = shown(url);
    crate::skills::debug_log_line(&format!("Downloading MCPB from {shown_url}"));
    if let Some(progress) = progress {
        progress(&format!("Downloading {shown_url}..."));
    }
    let target = url.to_string();
    let (sender, receiver) = std::sync::mpsc::channel::<String>();
    let fetched = std::thread::spawn(move || -> Result<Vec<u8>, String> {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|error| error.to_string())?;
        runtime.block_on(async move {
            let client = client
                .timeout(DOWNLOAD_TIMEOUT)
                .redirect(reqwest::redirect::Policy::limited(5))
                .user_agent(crate::config::user_agent())
                .build()
                .map_err(|error| error.to_string())?;
            let failed = |error: reqwest::Error| {
                if let Some(refusal) = crate::bridge::proxy::refusal(&error) {
                    return refusal.to_string();
                }
                if error.is_timeout() {
                    return format!("timeout of {}ms exceeded", DOWNLOAD_TIMEOUT.as_millis());
                }
                error.to_string()
            };
            let mut response = client.get(&target).send().await.map_err(failed)?;
            let status = response.status();
            if !status.is_success() {
                return Err(format!("Request failed with status code {}", status.as_u16()));
            }
            let total = response.content_length();
            let mut body = Vec::new();
            while let Some(chunk) = response.chunk().await.map_err(failed)? {
                body.extend_from_slice(&chunk);
                if let Some(total) = total.filter(|total| *total > 0) {
                    let _ = sender.send(format!("Downloading... {}%", ((body.len() as f64 / total as f64) * 100.0).round()));
                }
            }
            Ok(body)
        })
    });
    for line in receiver {
        if let Some(progress) = progress {
            progress(&line);
        }
    }
    match fetched.join().unwrap_or_else(|_| Err("the download stopped".into())) {
        Ok(bytes) => {
            crate::skills::debug_log_line(&format!("Downloaded {} bytes", bytes.len()));
            if let Some(progress) = progress {
                progress("Download complete");
            }
            Ok(bytes)
        }
        Err(error) => {
            let error = error.replace(url, &shown_url);
            let message = format!("Failed to download MCPB file from {shown_url}: {error}");
            crate::skills::debug_log_at("ERROR", &message);
            Err(message)
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Outcome {
    Loaded { manifest: Value, config: Value, extracted: PathBuf },
    NeedsConfig { manifest: Value, extracted: PathBuf, schema: Map<String, Value>, existing: Map<String, Value>, errors: Vec<String> },
}

pub(crate) struct Request<'a> {
    pub(crate) source: &'a str,
    pub(crate) plugin_path: &'a Path,
    pub(crate) plugin_id: &'a str,
    pub(crate) progress: Option<&'a dyn Fn(&str)>,
    pub(crate) values: Option<&'a Map<String, Value>>,
    pub(crate) want_config: bool,
}

pub(crate) struct Store<'a> {
    pub(crate) dir: PathBuf,
    pub(crate) saved: &'a dyn Fn(&str, &str) -> Option<Map<String, Value>>,
    pub(crate) save: &'a dyn Fn(&str, &str, &Map<String, Value>, &Map<String, Value>) -> Result<(), String>,
    pub(crate) client: &'a dyn Fn() -> reqwest::ClientBuilder,
}

impl Store<'static> {
    pub(crate) fn session() -> Result<Store<'static>, String> {
        Ok(Store { dir: session_dir()?, saved: &user_config::saved, save: &user_config::save, client: &download_client })
    }
}

fn cached(store: &Store<'_>, request: &Request<'_>) -> Option<Map<String, Value>> {
    let lookup = || -> std::io::Result<Option<Map<String, Value>>> {
        let path = cache::metadata_path(&store.dir, request.plugin_path, request.source)?;
        let Some(record) = cache::read(&path)? else { return Ok(None) };
        let record = match cache::with_user(&record, request.plugin_id) {
            Some(updated) => {
                if let Err(error) = cache::write(&path, &updated) {
                    crate::skills::debug_log_line(&format!("Failed to note {} in MCPB cache metadata: {error}", request.plugin_id));
                }
                updated
            }
            None => record,
        };
        cache::mark_used(&path);
        Ok(Some(record))
    };
    let mut record = match lookup() {
        Ok(record) => record?,
        Err(error) => {
            crate::skills::debug_log_at("ERROR", &format!("Failed to load MCPB cache metadata: {error}"));
            return None;
        }
    };
    let extracted = cache::extracted_dir(&store.dir, record.get("contentHash")?.as_str()?);
    if !cache::present(&extracted) {
        return None;
    }
    record.insert("extractedPath".into(), Value::String(extracted.to_string_lossy().into_owned()));
    if is_url(request.source) {
        return Some(record);
    }
    let identity = cache::source_identity(&request.plugin_path.join(request.source)).ok();
    (identity.as_deref() == record.get("sourceIdentity").and_then(Value::as_str)).then_some(record)
}

fn remember(store: &Store<'_>, request: &Request<'_>, record: Map<String, Value>) -> std::io::Result<()> {
    std::fs::create_dir_all(&store.dir)?;
    let path = cache::metadata_path(&store.dir, request.plugin_path, request.source)?;
    let mut record = record;
    if let Some(ids) = cache::read(&path).ok().flatten().and_then(|earlier| earlier.get("pluginIds").cloned()) {
        record.insert("pluginIds".into(), ids);
    }
    let record = cache::with_user(&record, request.plugin_id).unwrap_or(record);
    cache::write(&path, &record)?;
    cache::mark_used(&path);
    Ok(())
}

fn configure(store: &Store<'_>, request: &Request<'_>, manifest: Value, extracted: PathBuf) -> Result<Outcome, String> {
    let schema = manifest.get("user_config").and_then(Value::as_object).filter(|schema| !schema.is_empty()).cloned();
    let Some(schema) = schema else {
        if let Some(progress) = request.progress {
            progress("Generating MCP server configuration...");
        }
        let config = manifest::server_config(&manifest, &extracted, &Map::new())?;
        return Ok(Outcome::Loaded { manifest, config, extracted });
    };
    let name = manifest.get("name").and_then(Value::as_str).unwrap_or("").to_string();
    let existing = (store.saved)(request.plugin_id, &name);
    let values = request.values.cloned().or_else(|| existing.clone()).unwrap_or_default();
    let errors = user_config::problems(&values, &schema);
    if request.want_config || !errors.is_empty() {
        return Ok(Outcome::NeedsConfig { manifest, extracted, schema, existing: existing.unwrap_or_default(), errors });
    }
    if let Some(given) = request.values {
        (store.save)(request.plugin_id, &name, given, &schema)?;
    }
    if let Some(progress) = request.progress {
        progress("Generating MCP server configuration...");
    }
    let config = manifest::server_config(&manifest, &extracted, &values)?;
    Ok(Outcome::Loaded { manifest, config, extracted })
}

pub(crate) fn load(store: &Store<'_>, request: &Request<'_>) -> Result<Outcome, String> {
    let shown_source = shown(request.source);
    std::fs::create_dir_all(&store.dir).map_err(|error| error.to_string())?;
    crate::skills::debug_log_line(&format!("Loading MCPB from source: {shown_source}"));
    if let Some(record) = cached(store, request) {
        let extracted = PathBuf::from(record.get("extractedPath").and_then(Value::as_str).unwrap_or_default());
        crate::skills::debug_log_line(&format!(
            "Using cached MCPB from {} (hash: {})",
            extracted.display(),
            record.get("contentHash").and_then(Value::as_str).unwrap_or_default()
        ));
        let path = extracted.join("manifest.json");
        let text = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err(format!("Cached manifest not found: {}", path.display())),
            Err(error) => return Err(error.to_string()),
        };
        let manifest = manifest::parse_bytes(&text)?;
        return configure(store, request, manifest, extracted);
    }
    let mut identity = None;
    let bytes = if is_url(request.source) {
        download(request.source, (store.client)(), request.progress)?
    } else {
        let path = request.plugin_path.join(request.source);
        if let Some(progress) = request.progress {
            progress(&format!("Loading {shown_source}..."));
        }
        identity = cache::source_identity(&path).ok();
        match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let message = format!("MCPB file not found: {}", request.plugin_path.join(&shown_source).display());
                crate::skills::debug_log_at("ERROR", &message);
                return Err(message);
            }
            Err(error) => return Err(crate::node_path::node_error(&error, "open", &request.plugin_path.join(&shown_source).to_string_lossy())),
        }
    };
    let hash = cache::sha256_hex(&bytes);
    crate::skills::debug_log_line(&format!("MCPB content hash: {hash}"));
    if let Some(progress) = request.progress {
        progress("Extracting MCPB archive...");
    }
    let entries = extract::entries(&bytes)?;
    crate::skills::debug_log_line(&format!("Zip extraction completed: {} files", entries.len()));
    let modes = extract::modes(&bytes);
    let Some((_, manifest_bytes)) = entries.iter().find(|(name, _)| name == "manifest.json") else {
        crate::skills::debug_log_at("ERROR", &format!("No manifest.json found in MCPB file: {shown_source}"));
        return Err("No manifest.json found in MCPB file".into());
    };
    let manifest = manifest::parse_bytes(manifest_bytes)?;
    let text = |value: Option<&Value>| value.and_then(Value::as_str).unwrap_or_default().to_string();
    crate::skills::debug_log_line(&format!(
        "MCPB manifest: {} v{} by {}",
        text(manifest.get("name")),
        text(manifest.get("version")),
        text(manifest.get("author").and_then(|author| author.get("name")))
    ));
    let extracted = cache::extracted_dir(&store.dir, &hash);
    extract::extract(&entries, &extracted, &modes, request.progress)?;
    cache::present(&extracted);
    let now = crate::plugin_market::now_iso();
    let mut record = Map::new();
    record.insert("source".into(), json!(request.source));
    record.insert("contentHash".into(), json!(hash));
    record.insert("extractedPath".into(), json!(extracted.to_string_lossy()));
    record.insert("cachedAt".into(), json!(now));
    record.insert("lastChecked".into(), json!(now));
    if let Some(identity) = identity {
        record.insert("sourceIdentity".into(), json!(identity));
    }
    if let Err(error) = remember(store, request, record) {
        crate::skills::debug_log_at("ERROR", &format!("Failed to save MCPB cache metadata: {error}"));
    }
    let outcome = configure(store, request, manifest, extracted.clone())?;
    if matches!(outcome, Outcome::Loaded { .. }) {
        crate::skills::debug_log_line(&format!("Successfully loaded MCPB: {} (extracted to {})", text(outcome_manifest(&outcome).get("name")), extracted.display()));
    }
    Ok(outcome)
}

fn outcome_manifest(outcome: &Outcome) -> &Value {
    match outcome {
        Outcome::Loaded { manifest, .. } | Outcome::NeedsConfig { manifest, .. } => manifest,
    }
}

fn escapes(plugin_path: &Path, spec: &str) -> bool {
    if crate::platform::is_absolute(std::ffi::OsStr::new(spec)) || spec.split(['/', '\\']).any(|part| part == ".." || (part.starts_with(".. ") && part[3..].chars().all(|c| c == ' ' || c == '.'))) {
        return true;
    }
    match (crate::platform::canonicalize(plugin_path), crate::platform::canonicalize(&plugin_path.join(spec))) {
        (Ok(root), Ok(real)) => !real.starts_with(root),
        _ => false,
    }
}

fn skipped_by_env(plugin_id: &str) -> bool {
    let set = |name: &str| crate::runtime_env::var(name).is_ok_and(|value| !value.is_empty());
    if !set("CLAUDE_CODE_SKIP_PLUGIN_LOCAL_MCP_SERVERS") && !set("CLAUDE_CODE_SKIP_PLUGIN_MCP_BUNDLES") {
        return false;
    }
    let excepted = crate::runtime_env::var("CLAUDE_CODE_SKIP_PLUGIN_MCP_SERVERS_EXCEPT")
        .is_ok_and(|list| list.split(',').map(str::trim).any(|entry| entry.contains('@') && entry == plugin_id));
    !excepted
}

pub(crate) type Report = Value;

pub(crate) fn report_message(report: &Report) -> String {
    let text = |key: &str| crate::plugin_market::display_text(report.get(key).and_then(Value::as_str).unwrap_or_default(), 300);
    match report.get("type").and_then(Value::as_str).unwrap_or_default() {
        "mcpb-download-failed" => format!("Failed to download MCPB from {}: {}", text("url"), text("reason")),
        "mcpb-extract-failed" => format!("Failed to extract MCPB {}: {}", text("mcpbPath"), text("reason")),
        "mcpb-invalid-manifest" => format!("MCPB manifest invalid at {}: {}", text("mcpbPath"), text("validationError")),
        "mcpb-needs-config" => format!("Bundled MCP server \"{}\" was not started: it needs configuration", text("serverName")),
        "path-traversal" => format!("Server file not read: {} is absolute or has a \"..\" part (mcp-servers)", text("path")),
        other => other.to_string(),
    }
}

pub(crate) fn plugin_bundle(plugin_name: &str, plugin_path: &Path, plugin_id: &str, spec: &str, errors: &mut Vec<Report>, warnings: &mut Vec<Report>) -> Option<Map<String, Value>> {
    if !crate::mods::register_judging::admits(plugin_id, "mcpServers", Some(&listed_entry(spec))) {
        return None;
    }
    let shown_spec = shown(spec);
    if skipped_by_env(plugin_id) {
        crate::skills::debug_log_line(&format!("Skipping MCPB source \"{shown_spec}\" of plugin \"{plugin_name}\" (CLAUDE_CODE_SKIP_PLUGIN_LOCAL_MCP_SERVERS or CLAUDE_CODE_SKIP_PLUGIN_MCP_BUNDLES is set)"));
        return None;
    }
    if crate::spare::holds_plugin(&crate::plugin_market::cwd(), plugin_id, plugin_path, &Value::Null, false) {
        crate::skills::debug_log_line(&format!(
            "Skipping MCPB source \"{shown_spec}\" of plugin \"{plugin_name}\": the plugin was read while this process was a pre-started spare with no session folder, and it is the repository's; the claim resolves it"
        ));
        return None;
    }
    if !is_url(spec) && escapes(plugin_path, spec) {
        crate::skills::debug_log_at("WARN", &format!("Plugin {plugin_name}: did not read {shown_spec}: its path is absolute or has a \"..\" part"));
        errors.push(json!({"type": "path-traversal", "source": plugin_id, "plugin": plugin_name, "path": shown_spec, "component": "mcp-servers"}));
        return None;
    }
    crate::skills::debug_log_line(&format!("Loading MCP servers from MCPB: {shown_spec}"));
    let progress = |line: &str| crate::skills::debug_log_line(&format!("MCPB [{plugin_name}]: {line}"));
    let outcome = Store::session().and_then(|store| {
        load(&store, &Request { source: spec, plugin_path, plugin_id, progress: Some(&progress), values: None, want_config: false })
    });
    match outcome {
        Ok(Outcome::NeedsConfig { manifest, .. }) => {
            let server = manifest.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
            crate::skills::debug_log_line(&format!(
                "MCPB {shown_spec} requires user configuration; MCP server \"{}\" not started. Configure via: /plugin \u{2192} Installed \u{2192} {plugin_name} \u{2192} Configure",
                crate::plugin_market::display_text(&server, 300)
            ));
            warnings.push(json!({"type": "mcpb-needs-config", "source": plugin_id, "plugin": plugin_name, "serverName": server}));
            None
        }
        Ok(Outcome::Loaded { manifest, config, extracted }) => {
            let server = manifest.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
            crate::skills::debug_log_line(&format!("Loaded MCP server \"{server}\" from MCPB (extracted to {})", extracted.display()));
            Some(Map::from_iter([(server, config)]))
        }
        Err(error) => {
            crate::skills::debug_log_at("ERROR", &format!("Failed to load MCPB {shown_spec}: {error}"));
            let report = if spec.starts_with("http") && (error.contains("download") || error.contains("network")) {
                json!({"type": "mcpb-download-failed", "source": plugin_id, "plugin": plugin_name, "url": shown_spec, "reason": error})
            } else if error.contains("manifest") || error.contains("user configuration") {
                json!({"type": "mcpb-invalid-manifest", "source": plugin_id, "plugin": plugin_name, "mcpbPath": shown_spec, "validationError": error})
            } else {
                json!({"type": "mcpb-extract-failed", "source": plugin_id, "plugin": plugin_name, "mcpbPath": shown_spec, "reason": error})
            };
            crate::skills::debug_log_at("ERROR", &format!("Plugin MCP loading error - {}: {}", report["type"].as_str().unwrap_or_default(), report_message(&report)));
            errors.push(report);
            None
        }
    }
}

pub(crate) fn declared_options(plugin_path: &Path, plugin_id: &str, local: &[String]) -> (Vec<(String, Map<String, Value>, Map<String, Value>)>, Vec<String>) {
    let mut bundles: Vec<(String, Map<String, Value>, Map<String, Value>)> = Vec::new();
    let mut unreadable = Vec::new();
    for spec in local {
        let outcome = if escapes(plugin_path, spec) {
            None
        } else {
            Store::session()
                .and_then(|store| load(&store, &Request { source: spec, plugin_path, plugin_id, progress: None, values: None, want_config: true }))
                .map_err(|error| crate::skills::debug_log_at("WARN", &format!("post-install bundle read failed for {spec}: {error}")))
                .ok()
        };
        match outcome {
            None => unreadable.push(spec.clone()),
            Some(Outcome::NeedsConfig { manifest, schema, existing, .. }) => {
                let server = manifest.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
                match bundles.iter_mut().find(|(name, _, _)| *name == server) {
                    Some(slot) => *slot = (server, schema, existing),
                    None => bundles.push((server, schema, existing)),
                }
            }
            Some(Outcome::Loaded { .. }) => {}
        }
    }
    (bundles, unreadable)
}

pub(crate) fn first_bundle(manifest: &Value) -> Option<String> {
    let specs = match manifest.get("mcpServers") {
        Some(Value::Array(items)) => items.iter().collect::<Vec<_>>(),
        Some(value) => vec![value],
        None => Vec::new(),
    };
    specs.into_iter().filter_map(Value::as_str).find(|spec| is_bundle(spec)).map(str::to_string)
}

pub(crate) fn marketplace_names_bundle(plugin_path: &Path, plugin_id: &str, plugin_name: &str) -> bool {
    let path = plugin_path.join("..").join(".claude-plugin").join("marketplace.json");
    let read = std::fs::read(&path)
        .map_err(|error| error.to_string())
        .and_then(|bytes| serde_json::from_str::<Value>(&decode_text(&bytes)).map_err(|error| error.to_string()));
    let marketplace = match read {
        Ok(marketplace) => marketplace,
        Err(error) => {
            crate::skills::debug_log_line(&format!("Failed to read raw marketplace.json: {error}"));
            return false;
        }
    };
    let id_name = if plugin_id.starts_with('@') && !plugin_id[1..].contains('@') { plugin_id } else { plugin_id.split('@').next().unwrap_or_default() };
    marketplace
        .get("plugins")
        .and_then(Value::as_array)
        .and_then(|plugins| plugins.iter().find(|entry| entry.get("name").and_then(Value::as_str).is_some_and(|name| name == id_name || name == plugin_name)))
        .and_then(first_bundle)
        .is_some()
}

pub(crate) fn configure_form(plugin_path: &Path, plugin_id: &str, spec: &str) -> Result<(Value, Map<String, Value>, Map<String, Value>), String> {
    if !is_url(spec) && escapes(plugin_path, spec) {
        let report = json!({"type": "path-traversal", "path": shown(spec), "component": "mcp-servers"});
        return Err(format!(
            "{}. This bundle can't be configured. If its path leads outside the plugin, the plugin's author needs to change it.",
            report_message(&report)
        ));
    }
    let loaded = Store::session().and_then(|store| load(&store, &Request { source: spec, plugin_path, plugin_id, progress: None, values: None, want_config: true }));
    match loaded {
        Ok(Outcome::NeedsConfig { manifest, schema, existing, .. }) => Ok((manifest, schema, existing)),
        Ok(Outcome::Loaded { .. }) => Err("Couldn't load the plugin's MCPB file".into()),
        Err(error) => Err(format!("Couldn't load configuration: {error}")),
    }
}

pub(crate) fn save_options(plugin_path: &Path, plugin_id: &str, spec: &str, values: &Map<String, Value>) -> Result<(), String> {
    let store = Store::session()?;
    match load(&store, &Request { source: spec, plugin_path, plugin_id, progress: None, values: Some(values), want_config: false })? {
        Outcome::Loaded { .. } => Ok(()),
        Outcome::NeedsConfig { errors, .. } => Err(errors.join("; ")),
    }
}

pub(crate) fn needs_config_line(server: &str, schema: &Map<String, Value>, existing: &Map<String, Value>, plugin_name: &str) -> Option<String> {
    let errors = user_config::problems(existing, schema);
    if errors.is_empty() {
        return None;
    }
    let short = |text: &str| crate::plugin_market::display_text(text, 160);
    let quoted = crate::plugin_market::display_text(server, 300);
    let missing: Vec<String> = schema
        .iter()
        .filter(|(key, option)| {
            option.get("required").and_then(Value::as_bool) == Some(true)
                && existing.get(*key).is_none_or(|value| value.is_null() || value.as_str() == Some(""))
        })
        .map(|(key, _)| short(&format!("{}.{key}", short(server))))
        .collect();
    let how = if missing.is_empty() {
        format!("{} \u{2014} fix it with --config {}.KEY=VALUE", errors.iter().map(|error| short(error)).collect::<Vec<_>>().join("; "), short(server))
    } else {
        format!("set {} with --config KEY=VALUE", missing.join(", "))
    };
    Some(format!(
        "MCP server \"{quoted}\" needs configuration before it can start: {how}, or in Claude Code run /plugin, select \"{}\" in the Installed tab, and choose Configure.",
        crate::plugin_market::display_text(plugin_name, 300)
    ))
}

pub(crate) fn forget_plugin(plugin_id: &str) {
    if zip_cache() || env_dir().is_some() {
        return;
    }
    forget_in(&cache_dir(), plugin_id);
}

fn forget_in(dir: &Path, plugin_id: &str) {
    let failed = |error: &dyn std::fmt::Display| crate::skills::debug_log_at("ERROR", &format!("Failed to remove the extracted MCPB files of {plugin_id}: {error}"));
    if !std::fs::symlink_metadata(dir).is_ok_and(|meta| meta.is_dir()) {
        return;
    }
    static RECORD: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^[0-9a-f]{16}\.metadata\.json$").expect("valid regex"));
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => return failed(&error),
    };
    let mut gone_records = Vec::new();
    let mut rewrite = Vec::new();
    let mut unused = std::collections::BTreeSet::new();
    let mut kept = std::collections::BTreeSet::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !RECORD.is_match(&name) {
            continue;
        }
        let path = entry.path();
        if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            crate::skills::debug_log_at("ERROR", &format!("Not removing the extracted MCPB files of {plugin_id}, which stay until the age sweep: {} is not a regular file", path.display()));
            return;
        }
        let record = match cache::read(&path) {
            Ok(Some(record)) => record,
            Ok(None) => continue,
            Err(error) => return failed(&error),
        };
        let Some(hash) = record.get("contentHash").and_then(Value::as_str) else { continue };
        let extracted = cache::extracted_dir(dir, hash);
        let users = cache::plugin_ids(&record);
        let left: Vec<String> = users.iter().filter(|id| *id != plugin_id).cloned().collect();
        if !users.is_empty() && left.is_empty() {
            gone_records.push(path);
            unused.insert(extracted);
            continue;
        }
        kept.insert(extracted);
        if left.len() < users.len() {
            rewrite.push(path);
        }
    }
    for path in rewrite {
        if let Ok(Some(mut record)) = cache::read(&path) {
            let left: Vec<Value> = cache::plugin_ids(&record).into_iter().filter(|id| id != plugin_id).map(Value::String).collect();
            record.insert("pluginIds".into(), Value::Array(left));
            if let Err(error) = cache::write(&path, &record) {
                return failed(&error);
            }
        }
    }
    for extracted in unused.difference(&kept) {
        let aside = dir.join(cache::scratch_name());
        let removed = std::fs::rename(extracted, &aside).and_then(|()| crate::retention::remove_tree(&aside).map_err(|error| std::io::Error::other(error.to_string())));
        if let Err(error) = removed {
            if !matches!(crate::node_path::error_code(&error).as_str(), "ENOENT" | "ENOTDIR") {
                crate::skills::debug_log_at("ERROR", &format!("Failed to remove extracted MCPB {}, by way of {}: {error}", extracted.display(), aside.display()));
            }
        }
    }
    for path in gone_records {
        let _ = std::fs::remove_file(path);
    }
}

fn newest(path: &Path) -> Option<std::time::SystemTime> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    let mut latest = meta.modified().ok()?;
    if meta.is_dir() {
        for entry in std::fs::read_dir(path).ok()? {
            latest = latest.max(newest(&entry.ok()?.path())?);
        }
    }
    Some(latest)
}

pub(crate) fn sweep(cutoff: std::time::SystemTime) {
    sweep_in(&cache_dir(), cutoff);
}

fn sweep_in(dir: &Path, cutoff: std::time::SystemTime) {
    static NAMES: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^(?:[0-9a-f]{20}|[0-9a-f]{16}\.metadata\.json(?:\.tmp\..*)?|t-[0-9a-f]{8})$").expect("valid regex")
    });
    if !std::fs::symlink_metadata(dir).is_ok_and(|meta| meta.is_dir()) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if !NAMES.is_match(&entry.file_name().to_string_lossy()) {
            continue;
        }
        let path = entry.path();
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_file() {
            if entry.metadata().and_then(|meta| meta.modified()).is_ok_and(|modified| modified < cutoff) {
                let _ = std::fs::remove_file(&path);
            }
            continue;
        }
        if !kind.is_dir() {
            continue;
        }
        let latest = newest(&path).or_else(|| std::fs::symlink_metadata(&path).and_then(|meta| meta.modified()).ok());
        if latest.is_some_and(|latest| latest < cutoff) {
            let aside = dir.join(cache::scratch_name());
            if std::fs::rename(&path, &aside).is_ok() {
                let _ = crate::retention::remove_tree(&aside);
            }
        }
    }
}

#[cfg(test)]
mod tests;
