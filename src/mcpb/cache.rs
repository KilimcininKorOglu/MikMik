use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

pub(super) fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(super) fn extracted_dir(dir: &Path, content_hash: &str) -> PathBuf {
    dir.join(&content_hash[..content_hash.len().min(20)])
}

pub(super) fn scratch_name() -> String {
    format!("t-{}", &uuid::Uuid::new_v4().simple().to_string()[..8])
}

fn ms_text(value: f64) -> String {
    crate::plugin_eval::results::js_number(value)
}

fn millis(time: std::io::Result<std::time::SystemTime>) -> f64 {
    time.ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0.0, |since| since.as_secs() as f64 * 1000.0 + f64::from(since.subsec_nanos()) / 1e6)
}

pub(super) fn source_identity(path: &Path) -> std::io::Result<String> {
    let meta = std::fs::metadata(path)?;
    #[cfg(unix)]
    let (ino, ctime) = {
        use std::os::unix::fs::MetadataExt;
        (meta.ino(), meta.ctime() as f64 * 1000.0 + meta.ctime_nsec() as f64 / 1e6)
    };
    #[cfg(not(unix))]
    let (ino, ctime) = (0u64, millis(meta.created()));
    Ok(format!("{ino}:{}:{}:{}", meta.len(), ms_text(millis(meta.modified())), ms_text(ctime)))
}

pub(super) fn metadata_path(dir: &Path, plugin_path: &Path, source: &str) -> std::io::Result<PathBuf> {
    let birth = millis(std::fs::metadata(plugin_path)?.created()).floor();
    let resolved = crate::node_path::resolve(&plugin_path.to_string_lossy());
    let key = sha256_hex(format!("{resolved}\0{}\0{source}", ms_text(birth)).as_bytes());
    Ok(dir.join(format!("{}.metadata.json", &key[..16])))
}

pub(super) fn checked(value: &Value) -> Option<Map<String, Value>> {
    let object = value.as_object()?;
    let text = |key: &str| object.get(key).and_then(Value::as_str);
    let hash = text("contentHash")?;
    if hash.len() != 64 || !hash.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    let mut out = Map::new();
    for key in ["source", "contentHash", "extractedPath", "cachedAt", "lastChecked"] {
        out.insert(key.into(), Value::String(text(key)?.to_string()));
    }
    match object.get("sourceIdentity") {
        None => {}
        Some(Value::String(identity)) => { out.insert("sourceIdentity".into(), Value::String(identity.clone())); }
        Some(_) => return None,
    }
    match object.get("pluginIds") {
        None => {}
        Some(Value::Array(ids)) if ids.iter().all(Value::is_string) => { out.insert("pluginIds".into(), Value::Array(ids.clone())); }
        Some(_) => return None,
    }
    Some(out)
}

pub(super) fn read(path: &Path) -> std::io::Result<Option<Map<String, Value>>> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if matches!(crate::node_path::error_code(&error).as_str(), "ENOENT" | "ENOTDIR") => return Ok(None),
        Err(error) => return Err(error),
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        crate::skills::debug_log_at("WARN", &format!("jsonStore: {} is not valid JSON", path.display()));
        return Ok(None);
    };
    let record = checked(&value);
    if record.is_none() {
        crate::skills::debug_log_at("WARN", &format!("jsonStore: {} failed schema validation", path.display()));
    }
    Ok(record)
}

pub(super) fn write(path: &Path, record: &Map<String, Value>) -> std::io::Result<()> {
    let text = serde_json::to_string_pretty(record).map_err(std::io::Error::other)?;
    let temp = PathBuf::from(format!("{}.tmp.{}.{}", path.display(), std::process::id(), &uuid::Uuid::new_v4().simple().to_string()[..8]));
    std::fs::write(&temp, text)?;
    std::fs::rename(&temp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&temp);
    })
}

pub(super) fn plugin_ids(record: &Map<String, Value>) -> Vec<String> {
    record.get("pluginIds").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect()
}

pub(super) fn with_user(record: &Map<String, Value>, plugin_id: &str) -> Option<Map<String, Value>> {
    let mut ids = plugin_ids(record);
    if ids.iter().any(|id| id == plugin_id) {
        return None;
    }
    ids.push(plugin_id.to_string());
    let mut out = record.clone();
    out.insert("pluginIds".into(), Value::Array(ids.into_iter().map(Value::String).collect()));
    Some(out)
}

static USED: std::sync::LazyLock<std::sync::Mutex<std::collections::BTreeSet<PathBuf>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::BTreeSet::new()));

const REMARK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(3600);

fn touch(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let name = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(std::io::Error::other)?;
        // SAFETY: `name` is a valid C string; a null `times` means now.
        if unsafe { libc::utimensat(libc::AT_FDCWD, name.as_ptr(), std::ptr::null(), 0) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let now = std::time::SystemTime::now();
        std::fs::File::options().write(true).open(path)?.set_times(std::fs::FileTimes::new().set_accessed(now).set_modified(now))
    }
}

pub(super) fn mark_used(path: &Path) -> bool {
    static REMARKING: std::sync::Once = std::sync::Once::new();
    USED.lock().unwrap_or_else(|error| error.into_inner()).insert(path.to_path_buf());
    REMARKING.call_once(|| {
        std::thread::spawn(|| loop {
            std::thread::sleep(REMARK_INTERVAL);
            let paths: Vec<PathBuf> = USED.lock().unwrap_or_else(|error| error.into_inner()).iter().cloned().collect();
            for path in paths {
                mark_used(&path);
            }
        });
    });
    match touch(path) {
        Ok(()) => true,
        Err(error) if matches!(crate::node_path::error_code(&error).as_str(), "ENOENT" | "ENOTDIR") => {
            USED.lock().unwrap_or_else(|error| error.into_inner()).remove(path);
            false
        }
        Err(error) => {
            crate::skills::debug_log_line(&format!("Could not mark {} as used: {error}", path.display()));
            true
        }
    }
}

pub(super) fn present(extracted: &Path) -> bool {
    mark_used(&extracted.join("manifest.json"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_record_keeps_its_schema_keys_in_order_and_gains_users_once() {
        let value = json!({"pluginIds": ["a@m"], "lastChecked": "t", "cachedAt": "t", "extractedPath": "/x", "contentHash": "0".repeat(64), "source": "s.mcpb", "extra": 1});
        let record = checked(&value).unwrap();
        assert_eq!(record.keys().collect::<Vec<_>>(), ["source", "contentHash", "extractedPath", "cachedAt", "lastChecked", "pluginIds"]);
        assert!(with_user(&record, "a@m").is_none());
        assert_eq!(plugin_ids(&with_user(&record, "b@m").unwrap()), ["a@m", "b@m"]);
        assert!(checked(&json!({"source": "s", "contentHash": "abc", "extractedPath": "", "cachedAt": "", "lastChecked": ""})).is_none());
    }
}
