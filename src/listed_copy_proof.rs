use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use base64::Engine;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

const TAG: &str = "listed-mod-copy-1";
const MOST_FILES: u64 = 4096;
const MOST_MODULE_FILES: u64 = 64_000;
const MOST_BYTES: u64 = 33_554_432;
const MOST_MODULE_BYTES: u64 = 536_870_912;
const ROOT_SKIPPED: [&str; 7] = [
    ".git",
    ".mcpb-cache",
    ".claude-plugin-link",
    ".in_use",
    ".links_materialized",
    ".orphaned_at",
    ".claude-directory-proof.json",
];
const REMOTE_KINDS: [&str; 5] = ["github", "git", "url", "npm", "settings"];
const SCRIPT_ENDINGS: [&str; 8] = [".ts", ".tsx", ".jsx", ".js", ".mjs", ".cjs", ".mts", ".cts"];

fn folded(id: &str) -> String {
    id.to_lowercase()
}

fn marketplace_of(id: &str) -> Option<&str> {
    if id.starts_with('@') {
        return None;
    }
    id.split('@').nth(1)
}

fn name_of(id: &str) -> &str {
    id.split('@').next().unwrap_or_default()
}

pub(crate) fn remote_declaration(policy: Option<&Value>, id: &str) -> Option<Value> {
    let policy = policy?;
    let wanted = folded(id);
    let enabled = policy.get("enabledPlugins").and_then(Value::as_object)?
        .iter().any(|(listed, on)| on.as_bool() == Some(true) && folded(listed) == wanted);
    if !enabled {
        return None;
    }
    let market = folded(marketplace_of(id)?);
    let declared = policy.get("extraKnownMarketplaces").and_then(Value::as_object)?;
    let source = declared.iter().find(|(name, _)| folded(name) == market)?.1.get("source")?;
    let kind = source.get("source").and_then(Value::as_str)?;
    REMOTE_KINDS.contains(&kind).then(|| source.clone())
}

pub(crate) fn listed(policy: Option<&Value>, id: &str) -> bool {
    let wanted = folded(id);
    policy.is_some_and(|policy| ["prependPlugins", "appendPlugins"].iter()
        .filter_map(|key| policy.get(*key).and_then(Value::as_array))
        .flatten()
        .filter_map(Value::as_str)
        .any(|listed| folded(listed) == wanted))
}

fn holds_hash(registry: &Map<String, Value>, id: &str) -> bool {
    records(registry, id).any(|record| record.get("copyHash").is_some_and(Value::is_string) && record.get("version").is_some_and(|version| !version.is_null()))
}

fn records<'a>(registry: &'a Map<String, Value>, id: &str) -> impl Iterator<Item = &'a Value> {
    let wanted = folded(id);
    registry.iter().filter(move |(key, _)| folded(key) == wanted).flat_map(|(_, list)| list.as_array().into_iter().flatten())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Proof {
    Matched,
    Refused { reason: &'static str, refused: String },
}

impl Proof {
    fn refused(reason: &'static str, refused: impl Into<String>) -> Self {
        Proof::Refused { reason, refused: refused.into() }
    }
}

#[derive(Default)]
struct State {
    proofs: HashMap<String, Proof>,
    hashes: HashMap<PathBuf, (String, String)>,
    confirmed: Vec<String>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn with_state<T>(f: impl FnOnce(&mut State) -> T) -> T {
    let mut guard = STATE.lock().unwrap_or_else(|error| error.into_inner());
    f(guard.get_or_insert_with(State::default))
}

pub(crate) fn matched(id: &str) -> bool {
    with_state(|state| state.proofs.get(&folded(id)) == Some(&Proof::Matched))
}

pub(crate) fn counts_as_organizations(policy: Option<&Value>, id: &str) -> bool {
    remote_declaration(policy, id).is_none() || matched(id)
}

pub(crate) fn prove_modules<'a>(policy: Option<&Value>, modules: impl IntoIterator<Item = (&'a str, &'a Path)>) -> Vec<(String, String)> {
    let registry = crate::plugin_market::load_installed_state().map(|(_, plugins)| plugins).unwrap_or_default();
    let mut withheld = Vec::new();
    for (id, root) in modules {
        let Some(source) = remote_declaration(policy, id) else { continue };
        let is_listed = listed(policy, id);
        if !is_listed && !holds_hash(&registry, id) {
            with_state(|state| state.proofs.remove(&folded(id)));
            continue;
        }
        let proof = prove(id, &source, root, &registry);
        if let Proof::Refused { refused, .. } = &proof {
            crate::skills::debug_log_at("WARN", &if is_listed {
                format!("{id} is not treated as the organization's, and does not load: {refused}")
            } else {
                format!("{id} is not treated as the organization's: {refused}")
            });
            if is_listed {
                withheld.push((id.to_string(), refused.clone()));
            }
        }
    }
    withheld
}

pub(crate) fn prove(id: &str, source: &Value, root: &Path, registry: &Map<String, Value>) -> Proof {
    remove_python_caches(root, false);
    let proof = match folder_digest(root, false) {
        Err(refused) => Proof::refused("unreadable", refused),
        Ok(digest) => {
            let hash = copy_hash(id, source, &digest, &user_id());
            let here = with_state(|state| state.hashes.get(root).cloned());
            if here.is_some_and(|(owner, held)| owner == folded(id) && held == hash) {
                Proof::Matched
            } else {
                let held: Vec<&str> = records(registry, id).filter_map(|record| record.get("copyHash").and_then(Value::as_str)).collect();
                if held.is_empty() {
                    Proof::refused("no_record", "its install record holds no hash")
                } else if held.contains(&hash.as_str()) {
                    Proof::Matched
                } else {
                    Proof::refused("mismatch", "its folder is not the copy its install record holds")
                }
            }
        }
    };
    with_state(|state| state.proofs.insert(folded(id), proof.clone()));
    proof
}

fn user_id() -> String {
    #[cfg(test)]
    return "0".repeat(64);
    #[cfg(not(test))]
    crate::config::machine_id()
}

pub(crate) fn copy_hash(id: &str, source: &Value, digest: &str, user_id: &str) -> String {
    let mut fields = Map::new();
    fields.insert("tag".into(), Value::from(TAG));
    fields.insert("userID".into(), Value::from(user_id));
    fields.insert("pluginId".into(), Value::from(folded(id)));
    fields.insert("source".into(), source.clone());
    fields.insert("digest".into(), Value::from(digest));
    let mut text = String::new();
    canonical(&Value::Object(fields), &mut text);
    base64::engine::general_purpose::STANDARD.encode(Sha256::digest(text.as_bytes()))
}

fn canonical(value: &Value, out: &mut String) {
    match value {
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                canonical(item, out);
            }
            out.push(']');
        }
        Value::Object(fields) => {
            let mut keys: Vec<&String> = fields.keys().collect();
            keys.sort_by(|left, right| left.encode_utf16().cmp(right.encode_utf16()));
            out.push('{');
            for (index, key) in keys.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(key).unwrap_or_default());
                out.push(':');
                canonical(&fields[key], out);
            }
            out.push('}');
        }
        scalar => out.push_str(&serde_json::to_string(scalar).unwrap_or_else(|_| "null".into())),
    }
}

fn in_modules(path: &str) -> bool {
    path.starts_with("node_modules/")
}

fn listing(root: &Path, zipped: bool) -> Result<(Vec<String>, Vec<String>), String> {
    let (mut files, mut links) = (Vec::new(), Vec::new());
    let (mut count, mut module_count, mut bytes, mut module_bytes) = (0u64, 0u64, 0u64, 0u64);
    let mut pending = vec![String::new()];
    while let Some(folder) = pending.pop() {
        let entries = std::fs::read_dir(root.join(&folder)).map_err(|error| error.to_string())?;
        for entry in entries {
            let entry = entry.map_err(|error| error.to_string())?;
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                return Err(format!("a name under {} is not UTF-8", if folder.is_empty() { "its root" } else { &folder }));
            };
            if (folder.is_empty() && ROOT_SKIPPED.contains(&name.as_str())) || (zipped && name == ".git") {
                continue;
            }
            let path = if folder.is_empty() { name } else { format!("{folder}/{name}") };
            let meta = std::fs::symlink_metadata(root.join(&path)).map_err(|error| error.to_string())?;
            let counted = meta.is_file() || meta.file_type().is_symlink();
            if meta.is_dir() {
                pending.push(path.clone());
            } else if meta.is_file() {
                files.push(path.clone());
            } else if zipped {
                continue;
            } else if meta.file_type().is_symlink() && in_modules(&path) {
                links.push(path.clone());
            } else {
                return Err(format!("{path} is not a regular file"));
            }
            if counted && in_modules(&path) {
                module_count += 1;
                module_bytes += meta.len();
            } else if counted {
                count += 1;
                bytes += meta.len();
            }
        }
        if count > MOST_FILES {
            return Err(format!("it holds more than {MOST_FILES} files"));
        }
        if module_count > MOST_MODULE_FILES {
            return Err(format!("its node_modules holds more than {MOST_MODULE_FILES} files"));
        }
        if bytes > MOST_BYTES {
            return Err(format!("it holds more than {MOST_BYTES} bytes"));
        }
        if module_bytes > MOST_MODULE_BYTES {
            return Err(format!("its node_modules holds more than {MOST_MODULE_BYTES} bytes"));
        }
    }
    Ok((files, links))
}

fn read_file(root: &Path, path: &str, most: u64) -> Result<Vec<u8>, String> {
    let full = root.join(path);
    let before = std::fs::symlink_metadata(&full).map_err(|error| error.to_string())?;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = options.open(&full).map_err(|error| error.to_string())?;
    let now = file.metadata().map_err(|error| error.to_string())?;
    if !(now.is_file() && same_file(&before, &now) && now.len() == before.len()) {
        return Err(format!("{path} changed while it was read"));
    }
    if now.len() > most {
        return Err(format!("{path} is over the size a folder may hold"));
    }
    let mut bytes = Vec::with_capacity(now.len() as usize);
    file.read_to_end(&mut bytes).map_err(|error| error.to_string())?;
    if bytes.len() as u64 != now.len() {
        return Err(format!("{path} changed while it was read"));
    }
    Ok(bytes)
}

#[cfg(unix)]
fn same_file(left: &std::fs::Metadata, right: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    left.dev() == right.dev() && left.ino() == right.ino()
}

#[cfg(not(unix))]
fn same_file(_: &std::fs::Metadata, _: &std::fs::Metadata) -> bool {
    true
}

fn strictly_inside(outer: &Path, inner: &Path) -> bool {
    let inner = crate::config::normalize_lexically(inner);
    inner.strip_prefix(outer).is_ok_and(|rest| rest.components().next().is_some())
}

fn link_target(root: &Path, path: &str) -> Result<String, String> {
    let link = root.join(path);
    let modules = root.join("node_modules");
    let outside = || format!("{path} links outside node_modules");
    let target = std::fs::read_link(&link).map_err(|error| error.to_string())?;
    let text = target.to_string_lossy().into_owned();
    let parent = link.parent().unwrap_or(root);
    if !strictly_inside(&modules, &parent.join(&target)) {
        return Err(outside());
    }
    let real_modules = crate::platform::canonicalize(&modules).map_err(|error| error.to_string())?;
    match crate::platform::canonicalize(&link) {
        Ok(real) if strictly_inside(&real_modules, &real) => Ok(text),
        Ok(_) => Err(outside()),
        Err(error) if matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => Ok(text),
        Err(_) => Err(outside()),
    }
}

pub(crate) fn folder_digest(root: &Path, zipped: bool) -> Result<String, String> {
    let (files, links) = listing(root, zipped)?;
    let mut all: Vec<(String, bool)> = files.into_iter().map(|path| (path, false)).chain(links.into_iter().map(|path| (path, true))).collect();
    all.sort_by(|left, right| left.0.encode_utf16().cmp(right.0.encode_utf16()));
    let mut hash = Sha256::new();
    let (mut bytes, mut module_bytes, mut module_text) = (0u64, 0u64, 0u64);
    for (path, link) in all {
        let modules = in_modules(&path);
        let content = if link {
            link_target(root, &path)?.into_bytes()
        } else {
            read_file(root, &path, if modules { MOST_MODULE_BYTES } else { MOST_BYTES })?
        };
        let length = content.len() as u64;
        if modules {
            module_bytes += length;
        } else {
            bytes += length;
        }
        if bytes > MOST_BYTES {
            return Err(format!("it holds more than {MOST_BYTES} bytes"));
        }
        if module_bytes > MOST_MODULE_BYTES {
            return Err(format!("its node_modules holds more than {MOST_MODULE_BYTES} bytes"));
        }
        hash.update(format!("{} {path}\0{length}\0", if link { "l" } else { "f" }).as_bytes());
        hash.update(&content);
        let script = !link && SCRIPT_ENDINGS.iter().any(|ending| path.ends_with(ending)) && (!modules || module_text + length <= MOST_BYTES);
        if script {
            let text = std::str::from_utf8(&content).is_ok();
            if !text && !modules {
                return Err(format!("{path} is not UTF-8"));
            }
            if text && modules {
                module_text += length;
            }
        }
    }
    Ok(format!("sha256-{}", base64::engine::general_purpose::STANDARD.encode(hash.finalize())))
}

fn remove_python_caches(root: &Path, delivered: bool) {
    let Ok(real) = crate::platform::canonicalize(root) else { return };
    if !delivered {
        let Ok(cache) = crate::platform::canonicalize(crate::plugin_market::plugins_dir()) else { return };
        if !strictly_inside(&cache, &real) {
            return;
        }
    }
    let mut budget = (MOST_FILES + MOST_MODULE_FILES) as i64;
    let mut pending = vec![real.clone()];
    while let Some(folder) = pending.pop() {
        if budget < 0 {
            break;
        }
        let Ok(entries) = std::fs::read_dir(&folder) else {
            crate::skills::debug_log_line(&format!("__pycache__ not removed: {} could not be read", folder.display()));
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if folder == real && name.to_str().is_some_and(|name| ROOT_SKIPPED.contains(&name)) {
                continue;
            }
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                budget -= 1;
            } else if name == "__pycache__" {
                let _ = std::fs::remove_dir_all(entry.path());
            } else {
                pending.push(entry.path());
            }
        }
    }
}

fn normalized_source(source: &Value) -> Value {
    let github = |url: &str| crate::plugin_market::github_repo(url);
    match source.get("source").and_then(Value::as_str) {
        Some("github") => {
            let mut out = source.clone();
            if let Some(repo) = source.get("repo").and_then(Value::as_str).and_then(github) {
                out["repo"] = Value::from(repo);
            }
            out
        }
        Some("git") => match source.get("url").and_then(Value::as_str).and_then(github) {
            Some(repo) => {
                let mut out = source.clone();
                if let Some(fields) = out.as_object_mut() {
                    fields.shift_remove("url");
                    fields.insert("source".into(), Value::from("github"));
                    fields.insert("repo".into(), Value::from(repo));
                }
                out
            }
            None => source.clone(),
        },
        _ => source.clone(),
    }
}

fn marketplace_at_origin(market: &str, declared: &Value, known: &Map<String, Value>, probe: bool) -> bool {
    let wanted = folded(market);
    let Some(entry) = known.iter().find(|(name, _)| folded(name) == wanted).map(|(_, entry)| entry) else { return false };
    if normalized_source(entry.get("source").unwrap_or(&Value::Null)) != normalized_source(declared) {
        return false;
    }
    let kind = declared.get("source").and_then(Value::as_str);
    let Some(location) = entry.get("installLocation").and_then(Value::as_str).map(PathBuf::from) else { return true };
    if !matches!(kind, Some("github" | "git")) || !location.join(".git").exists() {
        return true;
    }
    let Some(head) = git(&location, &["rev-parse", "HEAD"]).map(|out| out.trim().to_string()).filter(|head| !head.is_empty()) else { return false };
    let remote = declared.get(if kind == Some("git") { "url" } else { "repo" }).and_then(Value::as_str).unwrap_or_default();
    let key = format!("{}@{head}", crate::plugin_market::github_repo(remote).unwrap_or_else(|| remote.to_string()));
    if with_state(|state| state.confirmed.contains(&key)) {
        return true;
    }
    let urls: Vec<String> = match kind {
        Some("git") => vec![remote.to_string()],
        _ if probe => vec![format!("https://github.com/{remote}.git")],
        _ => Vec::new(),
    };
    let reference = declared.get("ref").and_then(Value::as_str);
    for url in urls {
        match advertised(&location, &url, reference, &head) {
            Some(true) => {
                with_state(|state| state.confirmed.push(key));
                return true;
            }
            Some(false) => return false,
            None => continue,
        }
    }
    false
}

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = crate::platform::command("git").arg("-C").arg(dir).args(args)
        .env("GIT_TERMINAL_PROMPT", "0").stdin(std::process::Stdio::null()).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

fn advertised(location: &Path, url: &str, reference: Option<&str>, head: &str) -> Option<bool> {
    if let Some(reference) = reference.filter(|reference| reference.len() == 40 && reference.bytes().all(|byte| byte.is_ascii_hexdigit())) {
        return Some(reference == head);
    }
    let patterns: Vec<String> = match reference {
        None => vec!["HEAD".into()],
        Some(reference) => vec![format!("refs/heads/{reference}"), format!("refs/tags/{reference}^{{}}"), format!("refs/tags/{reference}")],
    };
    let mut args = vec!["ls-remote", url];
    args.extend(patterns.iter().map(String::as_str));
    let listing = git(location, &args)?;
    let refs: HashMap<&str, &str> = listing.lines().filter_map(|line| line.split_once('\t')).map(|(sha, name)| (name.trim(), sha)).collect();
    let remote = patterns.iter().find_map(|pattern| refs.get(pattern.as_str()).copied());
    Some(remote == Some(head))
}

fn manifest_refusal(root: &Path, name: Option<&str>) -> Option<String> {
    let manifest = std::fs::read_to_string(root.join(".claude-plugin").join("plugin.json")).ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok());
    if let (Some(name), Some(manifest)) = (name, manifest.as_ref().filter(|manifest| manifest.is_object())) {
        let named = match manifest.get("name") {
            Some(Value::String(text)) => text.clone(),
            Some(other) => other.to_string(),
            None => "undefined".into(),
        };
        if folded(&named) != folded(name) {
            return Some("is named otherwise than its id".into());
        }
    }
    let range = manifest.as_ref().and_then(crate::plugin_market::compatible::manifest_range)?;
    crate::plugin_market::compatible::miss(range).map(|miss| miss.text())
}

pub(crate) fn earn(id: &str, root: &Path, published: &Path) -> Option<String> {
    let policy = crate::config::settings_sources().into_iter().find(|(source, _)| source == "policySettings").map(|(_, value)| value);
    let known = crate::plugin_market::read_known();
    earn_with(id, root, published, policy.as_ref(), &known, true)
}

fn earn_with(id: &str, root: &Path, published: &Path, policy: Option<&Value>, known: &Map<String, Value>, probe: bool) -> Option<String> {
    with_state(|state| state.hashes.remove(published));
    let unearned = |reason: String| {
        crate::skills::debug_log_at("WARN", &format!("{id}: copy records no hash: {reason}"));
        None
    };
    let source = remote_declaration(policy, id)?;
    let market = marketplace_of(id)?;
    let is_listed = listed(policy, id);
    if !marketplace_at_origin(market, &source, known, probe) {
        return unearned("it was written while its marketplace was not at the origin managed settings declare".into());
    }
    if let Some(refusal) = manifest_refusal(root, (!is_listed).then(|| name_of(id))) {
        return unearned(format!("it {refusal}"));
    }
    remove_python_caches(root, false);
    match folder_digest(root, false) {
        Err(refused) => unearned(refused),
        Ok(digest) => {
            let hash = copy_hash(id, &source, &digest, &user_id());
            with_state(|state| state.hashes.insert(published.to_path_buf(), (folded(id), hash.clone())));
            Some(hash)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn policy(id: &str, listed: bool) -> Value {
        let mut policy = json!({
            "enabledPlugins": {id: true},
            "extraKnownMarketplaces": {"corp": {"source": {"source": "url", "url": "https://example.test/corp.json"}}}
        });
        if listed {
            policy["prependPlugins"] = json!([id]);
        }
        policy
    }

    fn plugin(dir: &Path) -> PathBuf {
        let root = dir.join("tool");
        std::fs::create_dir_all(root.join(".claude-plugin")).unwrap();
        std::fs::write(root.join(".claude-plugin/plugin.json"), r#"{"name":"tool"}"#).unwrap();
        std::fs::write(root.join("hooks.ts"), "export default {}\n").unwrap();
        root
    }

    fn known() -> Map<String, Value> {
        json!({"corp": {"source": {"source": "url", "url": "https://example.test/corp.json"}}}).as_object().unwrap().clone()
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn tempdir() -> TempDir {
        let dir = std::env::temp_dir().join(format!("listed-copy-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    #[test]
    fn an_unlisted_plugin_counts_as_the_organizations_only_once_its_new_copy_proves() {
        let dir = tempdir();
        let root = plugin(dir.path());
        let id = "fresh@corp";
        let policy = policy(id, false);
        std::fs::write(root.join(".claude-plugin/plugin.json"), r#"{"name":"fresh"}"#).unwrap();
        let hash = earn_with(id, &root, &root, Some(&policy), &known(), false).expect("a fresh copy earns a hash");
        with_state(|state| state.hashes.clear());
        let registry = json!({id: [{"scope": "managed", "installPath": root, "version": "1", "copyHash": hash}]}).as_object().unwrap().clone();
        let source = remote_declaration(Some(&policy), id).unwrap();
        assert_eq!(prove(id, &source, &root, &registry), Proof::Matched);
        assert!(counts_as_organizations(Some(&policy), id));

        std::fs::write(root.join("hooks.ts"), "export default { changed: true }\n").unwrap();
        assert_eq!(prove(id, &source, &root, &registry), Proof::refused("mismatch", "its folder is not the copy its install record holds"));
        assert!(!counts_as_organizations(Some(&policy), id));
    }

    #[test]
    fn a_record_written_before_hashes_leaves_its_plugin_the_persons() {
        let dir = tempdir();
        let root = plugin(dir.path());
        let id = "legacy@corp";
        let legacy = json!({id: [{"scope": "managed", "installPath": root, "version": "1"}]}).as_object().unwrap().clone();
        assert!(!holds_hash(&legacy, id));
        let source = remote_declaration(Some(&policy(id, true)), id).unwrap();
        assert_eq!(prove(id, &source, &root, &legacy), Proof::refused("no_record", "its install record holds no hash"));
        assert!(!counts_as_organizations(Some(&policy(id, true)), id));
        assert!(!counts_as_organizations(Some(&policy(id, false)), id));
        let local = json!({"enabledPlugins": {id: true}, "extraKnownMarketplaces": {"corp": {"source": {"source": "directory", "path": "/x"}}}});
        assert!(counts_as_organizations(Some(&local), id));
    }

    #[test]
    fn a_copy_is_refused_a_hash_when_its_marketplace_or_name_is_not_the_declared_one() {
        let dir = tempdir();
        let root = plugin(dir.path());
        let elsewhere = json!({"corp": {"source": {"source": "url", "url": "https://other.test/corp.json"}}}).as_object().unwrap().clone();
        assert_eq!(earn_with("tool@corp", &root, &root, Some(&policy("tool@corp", false)), &elsewhere, false), None);
        std::fs::write(root.join(".claude-plugin/plugin.json"), r#"{"name":"other"}"#).unwrap();
        assert_eq!(earn_with("tool@corp", &root, &root, Some(&policy("tool@corp", false)), &known(), false), None);
        assert!(earn_with("tool@corp", &root, &root, Some(&policy("tool@corp", true)), &known(), false).is_some());
    }

    #[test]
    fn the_digest_reads_files_in_sort_order_and_refuses_links_outside_node_modules() {
        let dir = tempdir();
        let root = dir.path().join("p");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".git/HEAD"), "x").unwrap();
        std::fs::write(root.join("b"), "2").unwrap();
        std::fs::write(root.join("a"), "1").unwrap();
        let mut hash = Sha256::new();
        hash.update(b"f a\x001\x001f b\x001\x002");
        let expected = format!("sha256-{}", base64::engine::general_purpose::STANDARD.encode(hash.finalize()));
        assert_eq!(folder_digest(&root, false).unwrap(), expected);
        std::fs::write(root.join("bad.js"), [0xffu8, 0xfe]).unwrap();
        assert_eq!(folder_digest(&root, false), Err("bad.js is not UTF-8".into()));
        std::fs::remove_file(root.join("bad.js")).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("a", root.join("c")).unwrap();
            assert_eq!(folder_digest(&root, false), Err("c is not a regular file".into()));
            std::fs::remove_file(root.join("c")).unwrap();
            std::fs::create_dir_all(root.join("node_modules/x")).unwrap();
            std::os::unix::fs::symlink("../../a", root.join("node_modules/y")).unwrap();
            assert_eq!(folder_digest(&root, false), Err("node_modules/y links outside node_modules".into()));
        }
    }

    #[test]
    fn the_copy_hash_is_the_sorted_json_of_its_fields() {
        let source = json!({"url": "u", "source": "url"});
        let text = r#"{"digest":"d","pluginId":"tool@corp","source":{"source":"url","url":"u"},"tag":"listed-mod-copy-1","userID":"me"}"#;
        let expected = base64::engine::general_purpose::STANDARD.encode(Sha256::digest(text.as_bytes()));
        assert_eq!(copy_hash("Tool@Corp", &source, "d", "me"), expected);
    }
}
