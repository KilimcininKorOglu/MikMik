use crate::util::ValueExt;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use super::ServerConfig;

const STEM: &str = "mcp-discover-verdicts";
const MAX_BYTES: u64 = 262_144;
const DAY_MS: i64 = 86_400_000;
const WEEK_MS: i64 = 604_800_000;
const STDIO_PREFIX: &str = "stdio:";
const MODERN_VERSION: &str = "2026-07-28";

static READ: LazyLock<Mutex<Option<(PathBuf, Map<String, Value>)>>> = LazyLock::new(Mutex::default);
static BURNED: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);

fn path() -> PathBuf {
    crate::config::config_dir().join("state").join(format!("{STEM}.json"))
}

pub(crate) fn file() -> PathBuf {
    path()
}

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

fn debug(line: &str) {
    crate::skills::debug_log_line(line);
}

fn enabled() -> bool {
    crate::config::growthbook_feature("tengu_dreamy_sundae").is_none_or(|value| value != Value::Bool(false))
}

pub(crate) fn key(config: &ServerConfig) -> Option<String> {
    match config.transport_name().as_str() {
        "claudeai-proxy" => config.extra.str_at("id").map(str::to_string),
        _ if config.command.is_some() => {
            let project = std::env::current_dir().map(|dir| dir.display().to_string()).unwrap_or_default();
            Some(stdio_key(config.command.as_deref().unwrap_or_default(), &config.args, &config.env, &project))
        }
        _ => None,
    }
}

fn stdio_key(command: &str, args: &[String], env: &std::collections::BTreeMap<String, String>, project: &str) -> String {
    let entries: Vec<Value> = env.iter().map(|(name, value)| json!([name, value])).collect();
    let text = json!([command, args, entries, project]).to_string();
    let digest: String = <sha2::Sha256 as sha2::Digest>::digest(text.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
    format!("{STDIO_PREFIX}{}", &digest[..32])
}

fn ttl(key: &str) -> i64 {
    if key.starts_with(STDIO_PREFIX) { WEEK_MS } else { DAY_MS }
}

fn entry(value: &Value) -> Option<(i64, String)> {
    let observed = value.get("observedAt")?.as_f64()?;
    let version = value.get("modernProtocolVersion")?.as_str()?;
    Some((observed as i64, version.to_string()))
}

fn holds(key: &str, (observed, version): &(i64, String), now: i64) -> bool {
    let age = now - observed;
    version == MODERN_VERSION && (0..ttl(key)).contains(&age)
}

fn pruned(verdicts: &Map<String, Value>, now: i64) -> Map<String, Value> {
    verdicts.iter().filter_map(|(key, value)| {
        let (observed, version) = entry(value)?;
        (0..ttl(key)).contains(&(now - observed))
            .then(|| (key.clone(), json!({"observedAt": observed, "modernProtocolVersion": version})))
    }).collect()
}

fn read_text(path: &Path) -> Option<String> {
    let shown = path.display();
    let ignoring = "servers are probed with server/discover as if nothing was remembered";
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Ok(meta) if !meta.is_file() => {
            debug(&format!("[mcp] {shown} is not a regular file; ignoring it, so {ignoring}"));
            return None;
        }
        _ => {}
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use crate::platform::OpenOptionsExt;
        options.custom_flags(crate::platform::O_NOFOLLOW | crate::platform::O_NONBLOCK);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) if matches!(crate::platform::errno(&error), Some(libc::ELOOP | libc::ENXIO)) => {
            debug(&format!("[mcp] {shown} is not a regular file; ignoring it, so {ignoring}"));
            return None;
        }
        Err(error) => {
            debug(&format!("[mcp] could not read {shown} ({error}); ignoring it, so {ignoring}"));
            return None;
        }
    };
    let size = file.metadata().map(|meta| meta.len()).unwrap_or(0);
    if size > MAX_BYTES {
        debug(&format!("[mcp] {shown} is larger than {MAX_BYTES} bytes; ignoring it, so {ignoring}"));
        return None;
    }
    let mut text = String::new();
    use std::io::Read;
    if let Err(error) = file.take(MAX_BYTES + 1).read_to_string(&mut text) {
        debug(&format!("[mcp] could not read {shown} ({error}); ignoring it, so {ignoring}"));
        return None;
    }
    Some(text)
}

fn load(path: &Path) -> Map<String, Value> {
    read_text(path)
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| match value {
            Value::Object(map) => Some(map),
            _ => None,
        })
        .unwrap_or_default()
}

fn save(path: &Path, verdicts: &Map<String, Value>) -> Result<(), String> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use crate::platform::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(parent).map_err(|error| error.to_string())?;
    let temp = parent.join(format!(".{STEM}.json.tmp.{}", uuid::Uuid::new_v4().simple()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use crate::platform::OpenOptionsExt;
        options.mode(0o600).custom_flags(crate::platform::O_NOFOLLOW);
    }
    let written = (|| -> std::io::Result<()> {
        use std::io::Write;
        let mut file = options.open(&temp)?;
        file.write_all(Value::Object(verdicts.clone()).to_string().as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&temp, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written.map_err(|error| error.to_string())
}

fn cached<'a>(read: &'a mut Option<(PathBuf, Map<String, Value>)>, path: &Path) -> &'a mut Map<String, Value> {
    if read.as_ref().is_none_or(|(cached, _)| cached != path) {
        *read = Some((path.to_path_buf(), load(path)));
    }
    &mut read.as_mut().expect("just filled").1
}

fn update(path: &Path, change: impl FnOnce(&Map<String, Value>) -> Option<Map<String, Value>>) {
    let mut read = READ.lock().unwrap_or_else(|error| error.into_inner());
    let Some(next) = change(cached(&mut read, path)) else { return };
    match save(path, &next) {
        Ok(()) => *read = Some((path.to_path_buf(), next)),
        Err(error) => {
            *read = None;
            debug(&format!("[mcp] could not save the remembered discover verdicts ({error}); the change is dropped and storage is read again at the next use"));
        }
    }
}

fn burned(key: &str) -> bool {
    BURNED.lock().unwrap_or_else(|error| error.into_inner()).contains(key)
}

pub(crate) fn remembered_legacy(config: &ServerConfig) -> bool {
    let Some(key) = key(config) else { return false };
    let transport = config.transport_name();
    if transport == "claudeai-proxy"
        && (config.extra.get("stateless") == Some(&Value::Bool(true))
            || config.extra.str_at("discoverSupport") == Some("supported"))
    {
        return false;
    }
    if transport == "stdio" && crate::env_registry::env_str("MCP_PROTOCOL_NEGOTIATION").as_deref() == Some("auto") {
        return false;
    }
    if burned(&key) || !enabled() {
        return false;
    }
    let path = path();
    let mut read = READ.lock().unwrap_or_else(|error| error.into_inner());
    cached(&mut read, &path).get(&key).and_then(entry).is_some_and(|verdict| holds(&key, &verdict, now_ms()))
}

pub(crate) fn remember_legacy(config: &ServerConfig) {
    let Some(key) = key(config) else { return };
    let stateless = config.transport_name() == "claudeai-proxy" && config.extra.get("stateless") == Some(&Value::Bool(true));
    if stateless || burned(&key) || !enabled() {
        return;
    }
    remember_at(&path(), &key, now_ms());
}

fn remember_at(path: &Path, key: &str, now: i64) {
    update(path, |verdicts| {
        if verdicts.get(key).and_then(entry).is_some_and(|verdict| holds(key, &verdict, now)) {
            return None;
        }
        let mut next = pruned(verdicts, now);
        next.insert(key.to_string(), json!({"observedAt": now, "modernProtocolVersion": MODERN_VERSION}));
        Some(next)
    });
}

pub(crate) fn forget(config: &ServerConfig) {
    let Some(key) = key(config) else { return };
    forget_at(&path(), &key, now_ms());
}

fn forget_at(path: &Path, key: &str, now: i64) {
    update(path, |verdicts| {
        if !verdicts.contains_key(key) {
            return None;
        }
        let mut next = pruned(verdicts, now);
        next.shift_remove(key);
        Some(next)
    });
}

pub(crate) fn burn(config: &ServerConfig) {
    let Some(key) = key(config) else { return };
    BURNED.lock().unwrap_or_else(|error| error.into_inner()).insert(key.clone());
    forget_at(&path(), &key, now_ms());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch() -> PathBuf {
        std::env::temp_dir().join(format!("discover-verdicts-{}", uuid::Uuid::new_v4())).join("state").join("mcp-discover-verdicts.json")
    }

    #[test]
    fn a_legacy_verdict_is_kept_for_its_time_and_forgotten_on_request() {
        let path = scratch();
        let env: std::collections::BTreeMap<String, String> = [("B", "2"), ("A", "1")].into_iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        let key = stdio_key("node", &["srv.js".into()], &env, "/proj");
        assert_eq!(key, "stdio:a7aba496cd45203f76c130ee584bdb01");
        assert_ne!(key, stdio_key("node", &["srv.js".into()], &env, "/other"));

        let now = 1_800_000_000_000;
        remember_at(&path, &key, now);
        let written: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(written, json!({ key.clone(): {"observedAt": now, "modernProtocolVersion": "2026-07-28"} }));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let verdicts = load(&path);
        let verdict = entry(&verdicts[&key]).unwrap();
        assert!(holds(&key, &verdict, now + WEEK_MS - 1));
        assert!(!holds(&key, &verdict, now + WEEK_MS));
        assert!(!holds("connector-id", &verdict, now + DAY_MS));
        remember_at(&path, "connector-id", now + WEEK_MS + 5);
        let verdicts = load(&path);
        assert!(!verdicts.contains_key(&key) && verdicts.contains_key("connector-id"));
        forget_at(&path, "connector-id", now + WEEK_MS + 6);
        assert_eq!(load(&path), Map::new());
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn a_file_that_is_too_large_or_not_json_remembers_nothing() {
        let path = scratch();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "not json").unwrap();
        assert_eq!(load(&path), Map::new());
        std::fs::write(&path, format!("{{\"k\":\"{}\"}}", "x".repeat(MAX_BYTES as usize))).unwrap();
        assert_eq!(load(&path), Map::new());
        std::fs::write(&path, r#"{"k": {"observedAt": "soon", "modernProtocolVersion": "2026-07-28"}}"#).unwrap();
        assert!(entry(&load(&path)["k"]).is_none());
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }
}
