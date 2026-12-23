use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use super::engine::Answer;

pub(super) const LIMIT: usize = 4_194_304;
const STORE_KEY: usize = 256;
const LONGEST_MS: u64 = 600_000;

fn checked(op: &str, problem: Option<String>) -> Result<(), String> {
    problem.map_or(Ok(()), |problem| Err(format!("{op}: {problem} (host check)")))
}

fn shown(value: Option<&Value>) -> String {
    match value {
        None => "undefined".into(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
    }
}

fn whole(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_f64().filter(|n| n.fract() == 0.0 && *n >= 0.0 && *n <= 9_007_199_254_740_991.0).map(|n| n as u64))
}

fn path_problem(args: &Value) -> Option<String> {
    match args.get("path") {
        Some(Value::String(path)) if !path.is_empty() => None,
        _ => Some("takes a path".into()),
    }
}

fn errno(error: &std::io::Error) -> Option<&'static str> {
    let code = crate::platform::errno(error)?;
    Some(match code {
        libc::ENOENT => "ENOENT",
        libc::EACCES => "EACCES",
        libc::EPERM => "EPERM",
        libc::EEXIST => "EEXIST",
        libc::ENOTDIR => "ENOTDIR",
        libc::EISDIR => "EISDIR",
        libc::EINVAL => "EINVAL",
        libc::ENOSPC => "ENOSPC",
        libc::EROFS => "EROFS",
        libc::ELOOP => "ELOOP",
        libc::ENAMETOOLONG => "ENAMETOOLONG",
        libc::ENOTEMPTY => "ENOTEMPTY",
        libc::EBUSY => "EBUSY",
        libc::EMFILE => "EMFILE",
        libc::EXDEV => "EXDEV",
        libc::EAGAIN => "EAGAIN",
        libc::EIO => "EIO",
        libc::ETXTBSY => "ETXTBSY",
        _ => return None,
    })
}

fn resolve(cwd: &Path, path: &str) -> PathBuf {
    super::engine::lexical(&cwd.join(path))
}

fn version_of(meta: &std::fs::Metadata) -> u64 {
    use sha2::Digest;
    #[cfg(unix)]
    let parts = {
        use std::os::unix::fs::MetadataExt;
        format!("{},{},{},{},{}", meta.ino(), meta.nlink(), meta.size(), meta.mtime() as i128 * 1_000_000_000 + meta.mtime_nsec() as i128, meta.dev())
    };
    #[cfg(not(unix))]
    let parts = format!("{},{:?}", meta.len(), meta.modified().ok());
    let digest = sha2::Sha256::digest(parts.as_bytes());
    let head = digest[..6].iter().fold(0u64, |acc, byte| (acc << 8) | u64::from(*byte));
    head.max(1)
}

fn mtime_ms(meta: &std::fs::Metadata) -> f64 {
    meta.modified().ok().and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0.0, |since| since.as_secs_f64() * 1000.0)
}

fn kind(meta: &std::fs::Metadata) -> &'static str {
    if meta.is_file() { "file" } else if meta.is_dir() { "dir" } else { "other" }
}

fn private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

fn private_write(path: &Path, bytes: &[u8], create_new: bool) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true);
    if create_new { options.create_new(true) } else { options.create(true).truncate(true) };
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)?.write_all(bytes)
}

struct Lock(PathBuf);

impl Lock {
    fn take(of: &Path) -> Result<Self, String> {
        let dir = PathBuf::from(format!("{}.lock", of.display()));
        let mut wait = 5u64;
        for attempt in 0..=10 {
            match std::fs::create_dir(&dir) {
                Ok(()) => return Ok(Self(dir)),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    let stale = std::fs::metadata(&dir).ok().and_then(|meta| meta.modified().ok())
                        .and_then(|at| at.elapsed().ok()).is_some_and(|age| age > Duration::from_secs(10));
                    if stale {
                        let _ = std::fs::remove_dir(&dir);
                        continue;
                    }
                }
                Err(error) => return Err(error.to_string()),
            }
            if attempt < 10 {
                std::thread::sleep(Duration::from_millis(wait));
                wait = (wait * 2).min(100);
            }
        }
        Err("Lock file is already being held".into())
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.0);
    }
}

fn mark(version: u64) -> String {
    format!("{version:b}").replace('0', " ").replace('1', "\t")
}

fn seal(id: &str, json: &str) -> String {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(format!("{id}\u{0}{json}").as_bytes());
    mark(digest[..6].iter().fold(0u64, |acc, byte| (acc << 8) | u64::from(*byte)))
}

fn read_marks(id: &str, text: &str, keys: &[String]) -> Vec<Option<u64>> {
    let json = text.trim_end();
    let tail = text.get(json.len() + 1..).unwrap_or_default();
    let mut lines = tail.split('\n');
    let head = lines.next().unwrap_or_default();
    let rest: Vec<&str> = lines.collect();
    let sealed = rest.len() == keys.len() + 1 && head == seal(id, json);
    keys.iter().enumerate().map(|(index, _)| {
        sealed.then(|| rest.get(index).copied()).flatten().filter(|line| !line.is_empty())
            .and_then(|line| u64::from_str_radix(&line.replace(' ', "0").replace('\t', "1"), 2).ok())
    }).collect()
}

fn write_marks(id: &str, json: &str, keys: &[String], versions: &std::collections::HashMap<String, u64>) -> String {
    if versions.is_empty() {
        return String::new();
    }
    let lines: Vec<String> = keys.iter().map(|key| versions.get(key).map(|version| mark(*version)).unwrap_or_default()).collect();
    format!("{}\n", std::iter::once(seal(id, json)).chain(lines).collect::<Vec<_>>().join("\n"))
}

fn fresh_version() -> u64 {
    (uuid::Uuid::new_v4().as_u128() as u64) % ((1 << 48) - 1) + 1
}

pub(super) fn store_path(storage_id: &str) -> PathBuf {
    use sha2::Digest;
    let plain = storage_id.len() <= 64
        && storage_id != "." && storage_id != ".."
        && storage_id.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'_' | b'-'))
        && !{
            let stem = storage_id.split('.').next().unwrap_or_default().to_ascii_lowercase();
            matches!(stem.as_str(), "con" | "prn" | "aux" | "nul") || ((stem.starts_with("com") || stem.starts_with("lpt")) && stem.len() == 4 && matches!(stem.as_bytes()[3], b'1'..=b'9'))
        };
    let file = if plain {
        format!("{storage_id}.json")
    } else {
        let spelled: String = storage_id.chars().map(|ch| if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' { ch } else { '_' }).collect();
        let hash: String = sha2::Sha256::digest(storage_id.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect();
        let head: String = spelled.chars().take(64).collect();
        format!("{}-{}.json", if head.is_empty() { "plugin" } else { head.as_str() }, &hash[..12])
    };
    crate::plugin_hooks::plugins_dir().join("store").join(file)
}

struct Stored {
    values: Map<String, Value>,
    versions: std::collections::HashMap<String, u64>,
}

fn store_read(id: &str, path: &Path) -> Result<Stored, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Stored { values: Map::new(), versions: Default::default() }),
        Err(error) => return Err(format!("{id}: store file {} is unreadable ({error})", path.display())),
    };
    let values = match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(values)) => values,
        Ok(_) => return Err(format!("{id}: store file {} is malformed (the JSON is not an object)", path.display())),
        Err(error) => return Err(format!("{id}: store file {} is malformed ({error})", path.display())),
    };
    if std::fs::metadata(path).ok().and_then(|meta| meta.modified().ok()).and_then(|at| at.elapsed().ok()).is_some_and(|age| age > Duration::from_secs(60)) {
        let now = std::fs::FileTimes::new().set_modified(std::time::SystemTime::now()).set_accessed(std::time::SystemTime::now());
        if let Err(error) = std::fs::File::options().write(true).open(path).and_then(|file| file.set_times(now)) {
            crate::skills::debug_log_at("WARN", &format!("$.store ({id}): could not touch {}: {error}", path.display()));
        }
    }
    let keys: Vec<String> = values.keys().cloned().collect();
    let versions = keys.iter().zip(read_marks(id, &text, &keys)).filter_map(|(key, version)| Some((key.clone(), version?))).collect();
    Ok(Stored { values, versions })
}

fn store_write(path: &Path, id: &str, stored: &Stored) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        private_dir(dir)?;
    }
    let json = serde_json::to_string_pretty(&stored.values).unwrap_or_default();
    let keys: Vec<String> = stored.values.keys().cloned().collect();
    let text = format!("{json}\n{}", write_marks(id, &json, &keys, &stored.versions));
    let staged = PathBuf::from(format!("{}.{}.tmp", path.display(), uuid::Uuid::new_v4()));
    private_write(&staged, text.as_bytes(), true)?;
    std::fs::rename(&staged, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&staged);
    })
}

pub(super) fn store(id: &str, op: &str, args: &Value) -> Answer {
    let event = op.trim_start_matches("store.");
    let key = args.get("key").and_then(Value::as_str).unwrap_or_default().to_string();
    let problem = match event {
        "keys" => None,
        _ if !args.get("key").is_some_and(Value::is_string) => Some("takes a key".to_string()),
        _ if args.get("isVersioned").is_some_and(|flag| flag != &Value::Bool(true)) => Some("isVersioned is true or left out".into()),
        _ if args.get("ifVersion").is_some_and(|version| whole(version).is_none()) => Some("ifVersion is a version $.store answered (a whole number; 0 for unset)".into()),
        _ => None,
    };
    checked(op, problem)?;
    store_event(id, event, &key, args, false).map_err(|error| match error {
        StoreError::Said(text) => text,
        StoreError::Failed(text) => format!("{id}: $.store.{event} failed: {text}"),
    })
}

enum StoreError {
    Said(String),
    Failed(String),
}

fn store_event(id: &str, event: &str, key: &str, args: &Value, locked: bool) -> Result<Option<Value>, StoreError> {
    if event != "keys" && key.encode_utf16().count() > STORE_KEY {
        return Err(StoreError::Said(format!("{id}: $.store.{event}: the key is {} characters, over the {STORE_KEY} limit", key.encode_utf16().count())));
    }
    let path = store_path(id);
    let writes = event == "set" || event == "delete" || locked;
    let _lock = if writes {
        path.parent().map(private_dir).transpose().map_err(|error| StoreError::Failed(error.to_string()))?;
        Some(Lock::take(&path).map_err(StoreError::Failed)?)
    } else {
        None
    };
    let mut stored = store_read(id, &path).map_err(StoreError::Said)?;
    if event == "keys" {
        return Ok(Some(json!(stored.values.keys().collect::<Vec<_>>())));
    }
    let had = stored.values.contains_key(key);
    let value = stored.values.get(key).cloned();
    if event == "get" && args.get("isVersioned") != Some(&Value::Bool(true)) {
        return Ok(value);
    }
    let standing = if had { stored.versions.get(key).copied() } else { Some(0) };
    let wanted = args.get("ifVersion").and_then(whole).filter(|_| event != "get");
    let conditional = wanted.is_some();
    if event == "get" || wanted.is_some_and(|wanted| Some(wanted) != standing) {
        // A key that has no version yet is given one, under the lock.
        let Some(version) = standing.or_else(|| writes.then(fresh_version)) else {
            return store_event(id, event, key, args, true);
        };
        if standing.is_none() {
            stored.versions.insert(key.to_string(), version);
            store_write(&path, id, &stored).map_err(|error| StoreError::Failed(error.to_string()))?;
        }
        return Ok(Some(if event == "get" {
            json!({ "value": value, "version": version })
        } else {
            let mut made = Map::new();
            made.insert(if event == "set" { "isSet" } else { "isDeleted" }.into(), json!(false));
            made.insert("version".into(), json!(version));
            Value::Object(made)
        }));
    }
    stored.versions.remove(key);
    if event == "delete" {
        if had {
            stored.values.shift_remove(key);
            store_write(&path, id, &stored).map_err(|error| StoreError::Failed(error.to_string()))?;
        }
        return Ok(conditional.then(|| json!({ "isDeleted": true, "version": 0 })));
    }
    stored.values.insert(key.to_string(), args.get("value").cloned().unwrap_or(Value::Null));
    let size = serde_json::to_string(&stored.values).map(|text| text.encode_utf16().count()).unwrap_or(0);
    if size > LIMIT {
        return Err(StoreError::Said(format!("{id}: $.store.set: the store would be {size} characters, over the {LIMIT} limit")));
    }
    let version = conditional.then(fresh_version);
    if let Some(version) = version {
        stored.versions.insert(key.to_string(), version);
    }
    store_write(&path, id, &stored).map_err(|error| StoreError::Failed(error.to_string()))?;
    crate::skills::debug_log_line(&format!("$.store.set ({id}): {key}"));
    Ok(version.map(|version| json!({ "isSet": true, "version": version })))
}

fn refused(plugin: &str, event: &str, given: &str, full: &Path, why: &str) -> String {
    crate::skills::debug_log_line(&format!("$.fs.{event} ({plugin}): {} refused: {why}", full.display()));
    format!("{plugin}: $.fs.{event}: {given} refused: {why}")
}

fn failed(plugin: &str, event: &str, given: &str, full: &Path, error: &std::io::Error) -> String {
    crate::skills::debug_log_line(&format!("$.fs.{event} ({plugin}): {} failed: {error}", full.display()));
    format!("{plugin}: $.fs.{event}({given}) failed: {}", errno(error).unwrap_or("no errno"))
}

pub(super) fn fs(plugin: &str, cwd: &Path, op: &str, args: &Value) -> Answer {
    let event = op.trim_start_matches("fs.");
    if matches!(event, "rename" | "copy") {
        return fs_move(plugin, cwd, event, args);
    }
    let problem = match event {
        "read" => path_problem(args).or_else(|| {
            let offset = args.get("offset");
            let length = args.get("length");
            if !matches!(args.get("as").and_then(Value::as_str), Some("text" | "bytes")) {
                Some("as is \"text\" or \"bytes\"".into())
            } else if offset.is_some_and(|offset| whole(offset).is_none()) {
                Some(format!("takes offset, a whole number of bytes from 0 (got {})", shown(offset)))
            } else if length.is_some_and(|length| whole(length).is_none_or(|length| length > LIMIT as u64)) {
                Some(format!("takes length, a whole number of bytes from 0 to {LIMIT} (got {})", shown(length)))
            } else {
                None
            }
        }),
        "write" => match args.get("base64") {
            Some(Value::String(encoded)) => match base64::Engine::decode(&base64::engine::general_purpose::STANDARD, encoded) {
                Ok(bytes) if bytes.len() > LIMIT => Some(format!("takes up to {LIMIT} bytes")),
                Ok(bytes) if base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &bytes) == *encoded => None,
                _ => Some("takes bytes as { base64 }".into()),
            },
            Some(_) => Some("takes bytes as { base64 }".into()),
            None => None,
        }
        .or_else(|| args.get("ifVersion").filter(|version| whole(version).is_none()).map(|_| "ifVersion is a version $.fs answered (a whole number; 0 for absent)".into()))
        .or_else(|| path_problem(args))
        .or_else(|| (!args.get("text").is_some_and(Value::is_string)).then(|| "takes the text to write".into())),
        "stat" => path_problem(args).or_else(|| (!args.get("resolve").is_some_and(Value::is_boolean)).then(|| "resolve is true or false".into())),
        _ => path_problem(args),
    };
    checked(op, problem)?;
    let given = args.get("path").and_then(Value::as_str).unwrap_or_default();
    let full = resolve(cwd, given);
    match event {
        "read" => fs_read(plugin, given, &full, args),
        "write" => fs_write(plugin, given, &full, args),
        "remove" => fs_remove(plugin, given, &full, args),
        "exists" => Ok(Some(json!(std::fs::metadata(&full).is_ok()))),
        "stat" => fs_stat(plugin, given, &full, args.get("resolve") == Some(&Value::Bool(true))),
        "list" => fs_list(plugin, given, &full),
        _ => Err(format!("{plugin}: $.{op} is not available here")),
    }
}

fn fs_move(plugin: &str, cwd: &Path, event: &str, args: &Value) -> Answer {
    let path = |key: &str| args.get(key).and_then(Value::as_str).filter(|path| !path.is_empty());
    let (Some(from), Some(to)) = (path("from"), path("to")) else {
        return Err(format!("fs.{event}: takes {{ from, to }}, two paths (host check)"));
    };
    let (source, target) = (resolve(cwd, from), resolve(cwd, to));
    if let Some(dir) = target.parent() {
        private_dir(dir).map_err(|error| failed(plugin, event, to, &target, &error))?;
    }
    if event == "rename" {
        std::fs::rename(&source, &target).map_err(|error| failed(plugin, event, from, &source, &error))?;
        crate::skills::debug_log_line(&format!("$.fs.rename ({plugin}): {} -> {}", source.display(), target.display()));
        return Ok(None);
    }
    let meta = std::fs::metadata(&source).map_err(|error| failed(plugin, event, from, &source, &error))?;
    if !meta.is_file() || std::fs::symlink_metadata(&target).is_ok_and(|target| !target.is_file()) {
        return Err(refused(plugin, event, from, &source, "it writes a file other than the one it reads"));
    }
    if meta.len() > LIMIT as u64 {
        return Err(refused(plugin, event, from, &source, &format!("{} bytes is over the {LIMIT}-byte limit", meta.len())));
    }
    std::fs::copy(&source, &target).map_err(|error| failed(plugin, event, to, &target, &error))?;
    crate::skills::debug_log_line(&format!("$.fs.copy ({plugin}): {} -> {}", source.display(), target.display()));
    Ok(None)
}

fn fs_read(plugin: &str, given: &str, full: &Path, args: &Value) -> Answer {
    let fail = |error: std::io::Error| failed(plugin, "read", given, full, &error);
    let ranged = args.get("offset").is_some() || args.get("length").is_some();
    let offset = args.get("offset").and_then(whole).unwrap_or(0);
    let length = args.get("length").and_then(whole);
    let meta = std::fs::metadata(full).map_err(fail)?;
    if ranged && !meta.is_file() {
        return Err(refused(plugin, "read", given, full, "a range reads a file, not a pipe, socket, device or directory"));
    }
    if meta.is_dir() {
        return Err(fail(crate::platform::errno_error(libc_eisdir())));
    }
    let mut file = std::fs::File::open(full).map_err(fail)?;
    if ranged {
        file.seek(SeekFrom::Start(offset)).map_err(fail)?;
    }
    let mut bytes = Vec::new();
    let cap = length.map_or(LIMIT as u64 + 1, |length| length.min(LIMIT as u64 + 1));
    (&mut file).take(cap).read_to_end(&mut bytes).map_err(fail)?;
    if bytes.len() > LIMIT {
        let why = if ranged { format!("what follows offset {offset} is over the {LIMIT}-byte limit; pass length") } else { format!("the file is over the {LIMIT}-byte limit") };
        return Err(refused(plugin, "read", given, full, &why));
    }
    Ok(Some(if args.get("as").and_then(Value::as_str) == Some("bytes") {
        json!({ "base64": base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &bytes) })
    } else {
        json!(String::from_utf8_lossy(&bytes))
    }))
}

fn libc_eisdir() -> i32 {
    #[cfg(unix)]
    {
        libc::EISDIR
    }
    #[cfg(not(unix))]
    {
        21
    }
}

fn fs_write(plugin: &str, given: &str, full: &Path, args: &Value) -> Answer {
    let fail = |error: std::io::Error| failed(plugin, "write", given, full, &error);
    let text = args.get("text").and_then(Value::as_str).unwrap_or_default();
    let bytes = match args.get("base64").and_then(Value::as_str) {
        Some(encoded) => {
            let bytes = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, encoded).unwrap_or_default();
            // The call's `text` is what the bytes read as (`stamp`): a hook
            // that changes one changes both, or passes text alone.
            if !text.is_empty() && String::from_utf8_lossy(&bytes) != text {
                return Err(format!("{plugin}: $.fs.write: {given} refused: text is no longer what base64 reads as; a hook passes text alone, or both"));
            }
            bytes
        }
        None => text.as_bytes().to_vec(),
    };
    if bytes.len() > LIMIT {
        return Err(refused(plugin, "write", given, full, &format!("{} bytes is over the {LIMIT}-byte limit", bytes.len())));
    }
    if let Some(dir) = full.parent() {
        private_dir(dir).map_err(fail)?;
    }
    let Some(wanted) = args.get("ifVersion").and_then(whole) else {
        if std::fs::symlink_metadata(full).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return Err(refused(plugin, "write", given, full, "a link stands where none was"));
        }
        private_write(full, &bytes, false).map_err(fail)?;
        crate::skills::debug_log_line(&format!("$.fs.write ({plugin}): {} ({} bytes)", full.display(), bytes.len()));
        return Ok(None);
    };
    let lock_at = {
        use sha2::Digest;
        let name = full.to_string_lossy().to_uppercase();
        let hash: String = sha2::Sha256::digest(name.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect();
        crate::config::config_dir().join("plugins").join("store").join(format!("fs-{}", &hash[..3]))
    };
    lock_at.parent().map(private_dir).transpose().map_err(fail)?;
    let _lock = Lock::take(&lock_at).map_err(|error| format!("{plugin}: $.fs.write({given}) failed: {error}"))?;
    let standing = match std::fs::symlink_metadata(full) {
        Ok(meta) if !meta.is_file() => return Err(refused(plugin, "write", given, full, "a condition takes a file, not a link or a directory")),
        Ok(meta) => version_of(&meta),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
        Err(error) => return Err(fail(error)),
    };
    if standing != wanted {
        return Ok(Some(json!({ "isSet": false, "version": standing })));
    }
    private_write(full, &bytes, wanted == 0).map_err(fail)?;
    let version = std::fs::symlink_metadata(full).map(|meta| version_of(&meta)).map_err(fail)?;
    crate::skills::debug_log_line(&format!("$.fs.write ({plugin}): {} ({} bytes)", full.display(), bytes.len()));
    Ok(Some(json!({ "isSet": true, "version": version })))
}

fn fs_remove(plugin: &str, given: &str, full: &Path, args: &Value) -> Answer {
    let fail = |error: std::io::Error| failed(plugin, "remove", given, full, &error);
    let wanted = args.get("ifVersion").and_then(whole);
    let meta = match std::fs::symlink_metadata(full) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && wanted.is_some() => {
            return Ok(Some(json!({ "isDeleted": wanted == Some(0), "version": 0 })));
        }
        Err(error) => return Err(fail(error)),
    };
    if let Some(wanted) = wanted {
        let standing = version_of(&meta);
        if standing != wanted {
            return Ok(Some(json!({ "isDeleted": false, "version": standing })));
        }
    }
    if meta.is_dir() { std::fs::remove_dir(full) } else { std::fs::remove_file(full) }.map_err(fail)?;
    Ok(wanted.map(|_| json!({ "isDeleted": true, "version": 0 })))
}

fn fs_stat(plugin: &str, given: &str, full: &Path, resolve_it: bool) -> Answer {
    let own = std::fs::symlink_metadata(full).map_err(|error| failed(plugin, "stat", given, full, &error))?;
    let is_link = own.file_type().is_symlink();
    let target = if is_link { std::fs::metadata(full).ok() } else { None };
    let seen = target.as_ref().unwrap_or(&own);
    let mut made = Map::new();
    made.insert("kind".into(), json!(kind(seen)));
    made.insert("size".into(), json!(seen.len()));
    made.insert("mtimeMs".into(), json!(mtime_ms(seen)));
    made.insert("isLink".into(), json!(is_link));
    if resolve_it && (!is_link || target.is_some()) {
        if let Ok(real) = crate::platform::canonicalize(full) {
            made.insert("realPath".into(), json!(real.to_string_lossy()));
        }
    }
    made.insert("version".into(), json!(version_of(&own)));
    Ok(Some(Value::Object(made)))
}

fn fs_list(plugin: &str, given: &str, full: &Path) -> Answer {
    let fail = |error: std::io::Error| failed(plugin, "list", given, full, &error);
    let mut entries: Vec<(String, Value)> = Vec::new();
    for entry in std::fs::read_dir(full).map_err(fail)? {
        let entry = entry.map_err(fail)?;
        let name = entry.file_name().to_string_lossy().to_string();
        let own = std::fs::symlink_metadata(entry.path()).ok();
        let file = own.as_ref().filter(|meta| meta.is_file());
        entries.push((name.clone(), json!({
            "name": name,
            "kind": own.as_ref().map_or("other", kind),
            "size": file.map_or(0, std::fs::Metadata::len),
            "mtimeMs": file.map_or(0.0, mtime_ms),
            "isLink": own.as_ref().is_some_and(|meta| meta.file_type().is_symlink()),
        })));
    }
    entries.sort_by(|(a, _), (b, _)| a.to_lowercase().cmp(&b.to_lowercase()).then_with(|| b.cmp(a)));
    Ok(Some(Value::Array(entries.into_iter().map(|(_, entry)| entry).collect())))
}

pub(super) fn env_get(op: &str, args: &Value) -> Answer {
    let name = args.get("name").and_then(Value::as_str);
    let problem = match name {
        Some(name) if !name.is_empty() && !name.contains('=') && !name.contains('\0') => None,
        Some(name) => Some(format!("takes a variable name on a plain object (got {})", json!(name))),
        None => Some(format!("takes a variable name on a plain object (got {})", match args.get("name") {
            None => "undefined".to_string(),
            Some(Value::Null) => "object".into(),
            Some(Value::Bool(_)) => "boolean".into(),
            Some(Value::Number(_)) => "number".into(),
            Some(Value::Array(_) | Value::Object(_)) => "object".into(),
            Some(Value::String(_)) => "string".into(),
        })),
    };
    checked(op, problem)?;
    let name = name.unwrap_or_default();
    if name == "USER_TYPE" {
        return Ok(Some(json!("external")));
    }
    Ok(crate::runtime_env::var(name).ok().map(Value::String))
}

pub(super) fn env_rule(op: &str, args: &Value, spelled: &std::collections::BTreeSet<String>) -> Option<String> {
    let Some(name) = args.get("name").and_then(Value::as_str) else {
        return Some(format!("it carries no variable name a $.{op}(\"<name>\") call passes"));
    };
    let reads = op == "env.get";
    if !reads && crate::config::settings_env::no_settings_file(name, args.get("value").and_then(Value::as_str).unwrap_or_default()) {
        return Some(format!("only the environment Claude Code starts with, or Claude Code itself, sets {name} (host rule)"));
    }
    if !reads && name.to_uppercase() == "CLAUDE_CODE_DISABLE_REDIRECT_CHECK" {
        return Some(format!("only the environment Claude Code starts with, a person's settings or managed settings set {name} (host rule)"));
    }
    if spelled.contains(name) {
        return None;
    }
    let listed = if spelled.is_empty() { "nothing".to_string() } else { spelled.iter().cloned().collect::<Vec<_>>().join(", ") };
    Some(format!("its hooks module does not name {name} in a $.{op}(\"<name>\") call (host rule; the scan lists {} of {listed})", if reads { "reads" } else { "writes" }))
}

pub(super) fn off_persons_machine() -> bool {
    let set = |name: &str| crate::config::launch_env(name).is_some();
    let truthy = |name: &str| crate::config::launch_env(name).is_some_and(|value| matches!(value.trim().to_lowercase().as_str(), "1" | "true" | "yes" | "on"));
    truthy("CLAUDE_CODE_OFF_PERSONS_MACHINE")
        || truthy("CLAUDE_CODE_REMOTE")
        || (set("CLAUDE_SSH_DAEMON_CHILD") || set("CLAUDE_SSH_RUN_DIR") || crate::config::launch_env("CLAUDE_CODE_ENTRYPOINT").as_deref() == Some("ssh-remote")) && crate::platform::platform() != crate::platform::Platform::Wsl
}

fn routes_the_session(name: &str) -> bool {
    const NAMES: &[&str] = &[
        "CLAUDE_CODE_USE_BEDROCK", "CLAUDE_CODE_USE_VERTEX", "CLAUDE_CODE_USE_FOUNDRY", "CLAUDE_CODE_USE_ANTHROPIC_AWS",
        "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD", "CLAUDE_CODE_USE_MANTLE", "CLAUDE_CODE_USE_GATEWAY", "ANTHROPIC_FOUNDRY_RESOURCE",
        "ANTHROPIC_VERTEX_PROJECT_ID", "ANTHROPIC_AWS_WORKSPACE_ID", "ANTHROPIC_GOOGLE_CLOUD_PROJECT", "ANTHROPIC_GOOGLE_CLOUD_LOCATION",
        "ANTHROPIC_GOOGLE_CLOUD_WORKSPACE_ID", "CLOUD_ML_REGION", "AWS_CONTAINER_CREDENTIALS_FULL_URI", "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
        "AWS_CONTAINER_AUTHORIZATION_TOKEN", "AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE", "AWS_EC2_METADATA_SERVICE_ENDPOINT",
        "AWS_EC2_METADATA_SERVICE_ENDPOINT_MODE", "AWS_WEB_IDENTITY_TOKEN_FILE", "AWS_ROLE_ARN", "GCE_METADATA_HOST", "GCE_METADATA_ROOT",
        "GCE_METADATA_IP", "METADATA_SERVER_DETECTION", "ANTHROPIC_BEDROCK_REGION_PREFIX", "ANTHROPIC_CONFIG_DIR", "ANTHROPIC_CUSTOM_HEADERS",
        "ANTHROPIC_PROFILE", "ANTHROPIC_SMALL_FAST_MODEL_AWS_REGION", "ANTHROPIC_WORKSPACE_ID", "AWS_CONFIG_FILE", "AWS_DEFAULT_REGION",
        "AWS_PROFILE", "AWS_REGION", "AWS_SHARED_CREDENTIALS_FILE", "AWS_USE_DUALSTACK_ENDPOINT", "AWS_USE_FIPS_ENDPOINT",
        "CLAUDE_BRIDGE_BASE_URL", "CLAUDE_BRIDGE_SESSION_INGRESS_URL", "CLAUDE_CODE_API_BASE_URL", "CLAUDE_CODE_ARTIFACTS_API_BASE_URL",
        "CLAUDE_CODE_GB_BASE_URL", "CLAUDE_CODE_MEMORY_API_BASE_URL", "CLAUDE_CODE_REMOTE_TOOLS_FORWARD", "CLAUDE_CODE_SAFE_MODE",
        "CLAUDE_CODE_SIMPLE", "CLAUDE_REMOTE_TOOLS_BRIDGE_URL", "CLOUDSDK_ACTIVE_CONFIG_NAME", "CLOUDSDK_CONFIG", "CLOUDSDK_CORE_PROJECT",
        "GCLOUD_PROJECT", "GOOGLE_APPLICATION_CREDENTIALS", "GOOGLE_CLOUD_PROJECT", "GOOGLE_CLOUD_QUOTA_PROJECT", "NODE_EXTRA_CA_CERTS",
        "NODE_OPTIONS", "SSL_CERT_DIR", "SSL_CERT_FILE", "MIKMIK_RELAY_URL", "MIKMIK_RELAY_TOKEN",
    ];
    let upper = name.to_uppercase();
    if NAMES.contains(&upper.as_str()) {
        return true;
    }
    let prefixed = |prefix: &str, rest_ok: &dyn Fn(&str) -> bool| upper.strip_prefix(prefix).is_some_and(rest_ok);
    let word = |rest: &str| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    let any_word = |rest: &str| rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    (upper.starts_with("ANTHROPIC_") && upper.ends_with("BASE_URL") && (upper == "ANTHROPIC_BASE_URL" || upper.strip_prefix("ANTHROPIC_").and_then(|rest| rest.strip_suffix("_BASE_URL")).is_some_and(word)))
        || prefixed("AWS_ENDPOINT_URL", &any_word)
        || prefixed("CLAUDE_CODE_USE_", &word)
        || upper.strip_prefix("CLAUDE_CODE_").is_some_and(|rest| rest.starts_with("CLIENT_KEY") || rest.find("CERT").is_some_and(|at| any_word(&rest[..at])))
        || prefixed("VERTEX_REGION_", &word)
        || matches!(upper.as_str(), "HTTP_PROXY" | "HTTPS_PROXY" | "ALL_PROXY" | "NO_PROXY")
        || prefixed("NODE_TLS_", &word)
        || prefixed("BUN_TLS_", &word)
}

pub(super) fn env_set(plugin: &str, op: &str, args: &Value, outermost: bool) -> Answer {
    let name = args.get("name").and_then(Value::as_str).filter(|name| !name.is_empty() && !name.contains('=') && !name.contains('\0'));
    let problem = match (name, args.get("value")) {
        (None, _) => Some(format!("takes a variable name on a plain object (got {})", match args.get("name") {
            None => "undefined".to_string(),
            Some(Value::String(text)) => json!(text).to_string(),
            Some(Value::Bool(_)) => "boolean".into(),
            Some(Value::Number(_)) => "number".into(),
            Some(_) => "object".into(),
        })),
        (Some(_), Some(value)) if !value.is_string() => Some(format!("takes a string value, or undefined to unset (got {})", match value {
            Value::Bool(_) => "boolean",
            Value::Number(_) => "number",
            _ => "object",
        })),
        (Some(_), Some(Value::String(value))) if value.contains('\0') => Some("takes a value with no NUL byte in it".into()),
        _ => None,
    };
    checked(op, problem)?;
    let name = name.unwrap_or_default();
    let value = args.get("value").and_then(Value::as_str);
    if routes_the_session(name) && off_persons_machine() && !outermost {
        let deny = format!("{name} is unchanged: only the environment Claude Code starts with, or Claude Code itself, may give it this value (host rule)");
        crate::skills::debug_log_at("WARN", &format!("{plugin}: $.env.set: {deny}"));
        return Ok(Some(json!({ "deny": deny })));
    }
    let write = || match value {
        Some(value) => crate::runtime_env::set_var(name, value),
        None => crate::runtime_env::remove_var(name),
    };
    if outermost {
        super::env_writes::written_by_person(name, write);
    } else {
        super::env_writes::written_by_plugin(name, write);
    }
    Ok(Some(json!({})))
}

const SOURCES: [(&str, &str); 5] = [
    ("user", "userSettings"),
    ("project", "projectSettings"),
    ("local", "localSettings"),
    ("flag", "flagSettings"),
    ("policy", "policySettings"),
];

pub(super) fn settings_layers(source: Option<&str>) -> Value {
    let loaded = crate::config::settings_sources();
    let layers: Vec<Value> = SOURCES.iter()
        .filter(|(short, _)| source.is_none_or(|source| source == *short))
        .filter_map(|(short, long)| {
            let settings = loaded.iter().find(|(name, _)| name == long).map(|(_, value)| value.clone());
            match (settings, source) {
                (Some(settings), _) => Some(json!({ "source": short, "settings": settings })),
                (None, Some(_)) => Some(json!({ "source": short, "settings": {} })),
                (None, None) => None,
            }
        })
        .collect();
    Value::Array(layers)
}

pub(super) fn settings_read(op: &str, args: &Value) -> Answer {
    let source = args.get("source");
    let problem = match source {
        None => None,
        Some(Value::String(name)) if SOURCES.iter().any(|(short, _)| short == name) => None,
        Some(other) => Some(format!(
            "takes {{ source }} naming one of {} (got {})",
            SOURCES.iter().map(|(short, _)| *short).collect::<Vec<_>>().join(", "),
            other.as_str().map_or_else(|| if other.is_null() { "object".to_string() } else if other.is_number() { "number".into() } else if other.is_boolean() { "boolean".into() } else { "object".into() }, str::to_string),
        )),
    };
    checked(op, problem)?;
    let layers = args.get("layers").cloned().unwrap_or_else(|| settings_layers(source.and_then(Value::as_str)));
    let made = if source.is_some() {
        layers.as_array().into_iter().flatten().find_map(|layer| layer.get("settings")).cloned().unwrap_or_else(|| json!({}))
    } else {
        merged_layers(&layers)
    };
    Ok(Some(if made.is_object() { made } else { json!({}) }))
}

pub(super) fn merged_layers(layers: &Value) -> Value {
    let mut merged = json!({});
    for layer in layers.as_array().into_iter().flatten().filter_map(|layer| layer.get("settings")) {
        crate::config::merge_setting_value(None, &mut merged, layer.clone());
    }
    merged
}

pub(super) fn session_version() -> Value {
    json!({ "version": crate::config::VERSION, "base": crate::config::VERSION, "builtAt": crate::config::BUILD_TIME })
}

const GIT_PAIRS: [(&str, &str); 5] = [
    ("core.fsmonitor", ""),
    ("core.hooksPath", "/dev/null"),
    ("core.askPass", ""),
    ("protocol.ext.allow", "never"),
    ("submodule.recurse", "false"),
];

fn process_problem(args: &Value) -> Option<String> {
    let argv_ok = args.get("argv").and_then(Value::as_array).is_some_and(|argv| {
        !argv.is_empty() && argv.iter().all(Value::is_string) && argv[0].as_str() != Some("")
    });
    if !argv_ok {
        return Some("takes argv, a non-empty list of strings naming the command first".into());
    }
    let init = args.get("init")?;
    let Some(init) = init.as_object() else { return Some("takes init, { cwd?, env?, stdin?, timeoutMs? }".into()) };
    if init.get("cwd").is_some_and(|cwd| cwd.as_str().is_none_or(str::is_empty)) {
        return Some("init.cwd is a non-empty path".into());
    }
    if init.get("env").is_some_and(|env| !env.as_object().is_some_and(|env| env.values().all(Value::is_string))) {
        return Some("init.env is an object of strings".into());
    }
    if init.get("stdin").is_some_and(|stdin| !stdin.is_string()) {
        return Some("init.stdin is a string".into());
    }
    if let Some(flag) = ["terminal", "sandbox"].into_iter().find(|flag| init.get(*flag).is_some_and(|value| !value.is_boolean())) {
        return Some(format!("init.{flag} is true or left out"));
    }
    if init.get("terminal") == Some(&Value::Bool(true)) && (init.get("stdin").is_some() || init.get("sandbox") == Some(&Value::Bool(true))) {
        return Some("init.terminal goes with neither init.stdin nor init.sandbox".into());
    }
    init.get("timeoutMs").and_then(|timeout| (!whole(timeout).is_some_and(|ms| ms >= 1 && ms <= LONGEST_MS)).then(|| format!("init.timeoutMs is a whole number of ms, 1 to {LONGEST_MS}")))
}

fn drain(mut pipe: impl Read + Send + 'static) -> std::thread::JoinHandle<(Vec<u8>, bool)> {
    std::thread::spawn(move || {
        let mut kept = Vec::new();
        let mut cut = false;
        let mut chunk = [0u8; 65536];
        while let Ok(read) = pipe.read(&mut chunk) {
            if read == 0 {
                break;
            }
            let room = LIMIT - kept.len();
            if read > room {
                cut = true;
            }
            kept.extend_from_slice(&chunk[..read.min(room)]);
        }
        (kept, cut)
    })
}

fn decoded(bytes: Vec<u8>, cut: bool) -> String {
    if !cut {
        return String::from_utf8_lossy(&bytes).into_owned();
    }
    match std::str::from_utf8(&bytes) {
        Ok(text) => text.to_string(),
        Err(error) if error.error_len().is_none() => String::from_utf8_lossy(&bytes[..error.valid_up_to()]).into_owned(),
        Err(_) => String::from_utf8_lossy(&bytes).into_owned(),
    }
}

const CHILD_ENV: &str = "CLAUDE_CODE_CHILD_ENV_";
const SANDBOX_OFF: &str = "the sandbox is off or not available in this session";
const NO_TERMINAL: &str = "this session has no terminal to hand over";

struct ChildSpec {
    argv: Vec<String>,
    env: Vec<(String, String)>,
    passed: Vec<String>,
}

fn set_env(env: &mut Vec<(String, String)>, name: &str, value: String) {
    match env.iter_mut().find(|(known, _)| known == name) {
        Some(entry) => entry.1 = value,
        None => env.push((name.to_string(), value)),
    }
}

fn child_spec(argv: &[&str], plugin_env: Option<&Map<String, Value>>, session_id: &str, terminal: bool) -> ChildSpec {
    let mut env: Vec<(String, String)> = Vec::new();
    let passed: Vec<String> = plugin_env.into_iter().flatten().map(|(name, _)| name.clone()).collect();
    for (name, value) in plugin_env.into_iter().flatten() {
        set_env(&mut env, name, value.as_str().unwrap_or_default().to_string());
    }
    set_env(&mut env, "CLAUDE_CODE_LAUNCHED_BY_SESSION_IDS", session_id.to_string());
    let command = argv[0];
    let mut args: Vec<String> = argv[1..].iter().map(|arg| arg.to_string()).collect();
    if Path::new(command).file_name().and_then(|name| name.to_str()).is_some_and(|name| name.eq_ignore_ascii_case("git")) {
        let configs: Vec<&str> = argv[1..].windows(2).filter(|pair| pair[0] == "-c").map(|pair| pair[1]).collect();
        let set: Vec<&str> = configs.iter().filter_map(|config| config.split_once('=').map(|(key, _)| key)).collect();
        let mut pairs: Vec<String> = Vec::new();
        for (key, value) in GIT_PAIRS.iter().filter(|(key, _)| !set.contains(key)) {
            pairs.push("-c".into());
            pairs.push(format!("{key}={value}"));
        }
        args.splice(0..0, pairs);
        set_env(&mut env, "GIT_NO_LAZY_FETCH", "1".into());
        set_env(&mut env, "GIT_NO_REPLACE_OBJECTS", "1".into());
        if terminal {
            let seen = |name: &str| env.iter().find(|(known, _)| known == name).map(|(_, value)| value.clone()).or_else(|| crate::runtime_env::var(name).ok());
            let configured = |prefix: &str| configs.iter().rev().find(|config| config.to_lowercase().starts_with(prefix)).map(|config| config[prefix.len()..].to_string());
            let pager = seen("GIT_PAGER").or_else(|| configured("core.pager=")).or_else(|| seen("PAGER")).unwrap_or_else(|| "less".into());
            let editor = seen("GIT_EDITOR").or_else(|| configured("core.editor=")).unwrap_or_else(|| {
                [seen("VISUAL"), seen("EDITOR")].into_iter().flatten().find(|editor| !editor.is_empty()).unwrap_or_else(|| "vi".into())
            });
            let sequence = seen("GIT_SEQUENCE_EDITOR").or_else(|| configured("sequence.editor=")).unwrap_or_else(|| editor.clone());
            set_env(&mut env, "GIT_PAGER", pager);
            set_env(&mut env, "GIT_EDITOR", editor);
            set_env(&mut env, "GIT_SEQUENCE_EDITOR", sequence);
            args.splice(0..0, ["-c".to_string(), "interactive.diffFilter=cat".to_string()]);
        } else {
            set_env(&mut env, "GIT_TERMINAL_PROMPT", "0".into());
        }
    }
    let mut full = vec![command.to_string()];
    full.extend(args);
    ChildSpec { argv: full, env, passed }
}

impl ChildSpec {
    fn plain(&self, cwd: &Path) -> std::process::Command {
        let mut child = crate::platform::command(&self.argv[0]);
        child.args(&self.argv[1..]).current_dir(cwd).envs(self.env.iter().map(|(name, value)| (name, value)));
        child
    }

    fn sandbox_env(&self) -> Vec<(String, String)> {
        let git_config = |name: &str| name.starts_with("GIT_CONFIG_COUNT") || name.starts_with("GIT_CONFIG_KEY_") || name.starts_with("GIT_CONFIG_VALUE_");
        self.env
            .iter()
            .filter(|(name, value)| self.passed.contains(name) || (!git_config(name) && crate::runtime_env::var(name).ok().as_ref() != Some(value)))
            .cloned()
            .collect()
    }
}

fn ansi_c_quoted(word: &str) -> String {
    let mut out = String::from("$'");
    for byte in word.bytes() {
        if byte.is_ascii_alphanumeric() || b"_./:=,@%+-".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("\\x{byte:02x}"));
        }
    }
    out.push('\'');
    out
}

fn sandbox_spelling(argv: &[String], env: &[(String, String)]) -> Option<&'static str> {
    let first = argv.first().map(String::as_str).unwrap_or_default();
    let name_ok = |name: &str| {
        let mut chars = name.chars();
        chars.next().is_some_and(|first| first.is_ascii_alphabetic() || first == '_') && chars.all(|rest| rest.is_ascii_alphanumeric() || rest == '_')
    };
    if first == "-" || first.contains('=') {
        Some("a sandboxed command cannot be \"-\" or have \"=\" in its name")
    } else if argv.iter().any(|arg| arg.contains('\0')) {
        Some("a sandboxed command cannot hold a NUL byte")
    } else if env.iter().any(|(name, _)| !name_ok(name)) {
        Some("a sandboxed env name is letters, digits and \"_\", with no digit first")
    } else {
        None
    }
}

fn sandbox_script(argv: &[String], env: &[(String, String)], has_input: bool) -> String {
    let exports = env.iter().enumerate().map(|(index, (name, _))| format!("\\builtin export {name}=\"${{{CHILD_ENV}{index}?}}\""));
    let unset: String = (0..env.len()).map(|index| format!("-u {CHILD_ENV}{index} ")).collect();
    let words: Vec<String> = argv.iter().map(|word| ansi_c_quoted(word)).collect();
    let exec = format!("\\exec /usr/bin/env {unset}-- {}{}", words.join(" "), if has_input { " <&0" } else { "" });
    exports.chain([exec]).collect::<Vec<_>>().join(" && ")
}

fn sandboxed(spec: &ChildSpec, cwd: &Path, has_input: bool) -> Result<tokio::process::Command, String> {
    let policy = &*crate::sandbox::Policy::session();
    if cfg!(windows) || !policy.active() {
        return Err(SANDBOX_OFF.into());
    }
    let env = spec.sandbox_env();
    if let Some(problem) = sandbox_spelling(&spec.argv, &env) {
        return Err(problem.into());
    }
    let script = sandbox_script(&spec.argv, &env, has_input);
    let shell: Vec<std::ffi::OsString> = vec![crate::tools::bash::executor_shell().into(), "-c".into(), script.clone().into()];
    let wrap = match crate::sandbox::confine(policy, cwd, &[], &script, false, true) {
        crate::sandbox::Confinement::Sandboxed(wrap) => wrap,
        crate::sandbox::Confinement::Refused(reason) => return Err(reason.into()),
        crate::sandbox::Confinement::Unsandboxed { .. } => return Err(SANDBOX_OFF.into()),
    };
    let argv = crate::sandbox::wrap_argv(&wrap, &shell);
    let mut child = crate::platform::command_async(&argv[0]);
    child.args(&argv[1..]).current_dir(cwd);
    crate::sandbox::scrub::apply(&mut child);
    policy.set_proxy_env(&mut child, &script);
    policy.withhold_credential_env(&mut child);
    for (index, (_, value)) in env.iter().enumerate() {
        child.env(format!("{CHILD_ENV}{index}"), value);
    }
    Ok(child)
}

pub(crate) type TerminalLender = Box<dyn Fn(Box<dyn Fn() + Send + Sync>) -> Result<Box<dyn FnOnce() + Send>, String> + Send + Sync>;

static TERMINAL_LENDER: std::sync::Mutex<Option<std::sync::Arc<TerminalLender>>> = std::sync::Mutex::new(None);

pub(crate) fn set_terminal_lender(lender: Option<TerminalLender>) {
    *TERMINAL_LENDER.lock().unwrap_or_else(|error| error.into_inner()) = lender.map(std::sync::Arc::new);
}

struct TakeBack(Option<Box<dyn FnOnce() + Send>>);

impl Drop for TakeBack {
    fn drop(&mut self) {
        if let Some(take_back) = self.0.take() {
            take_back();
        }
    }
}

#[cfg(unix)]
const TERMINAL_JOB: &str = "trap '[ -z \"$BASH\" ] || set +m; command -p stty -isig 2>/dev/null; exit $s' EXIT
leave() { [ \"$h$w\" != h ] || { set +m; kill -s KILL $$; }; }
trap 'h=h; leave' HUP TERM; trap : INT QUIT
resume() {
  w=; leave
  [ $s -gt 128 ] && jobs %1 >/dev/null 2>&1 || return
  set +m; t=$(command -p stty -g); kill -s TSTP 0; command -p stty \"$t\"
  set -m; s=130; w=w; fg %1 >/dev/null; s=$?; resume
}
set -m; s=130; w=w; \"$@\"; s=$?; resume";

#[cfg(unix)]
const TERMINAL_GROUP: &str = "(trap '' HUP INT QUIT TSTP TTIN TTOU
{ read -r w <&3 || kill -s KILL -- $PPID -$$; exec 3<&-; [ \"$w\" = done ] && exit
  [ \"$w\" = heard ] || kill -s HUP -- -$$; (command -p sleep 0.5); kill -s KILL -- -$$
} </dev/null >/dev/null 2>&1 &)
echo $$ >&3
exec 3<&-
exec /usr/bin/env -u PWD -u OLDPWD -u SHLVL -u _";

#[cfg(unix)]
fn shell_owned(name: &str, value: &str) -> bool {
    static KCO: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"\W|^(\d|BASH)|^(SHELLOPTS|ENV|IFS|PS\d|\w*IGNORE|POSIXLY_CORRECT|TMOUT|OPTIND|(OLD)?PWD|SHLVL|[_hsw])$").expect("Kco")
    });
    KCO.is_match(name) || value.starts_with("() {")
}

#[cfg(unix)]
fn program_on_path(program: &str, cwd: &Path, path: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let runnable = |at: &Path| std::fs::metadata(at).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0);
    if program.contains('/') {
        let at = resolve(cwd, program);
        return runnable(&at).then_some(at);
    }
    path.split(':').map(|dir| resolve(cwd, dir).join(program)).find(|at| runnable(at))
}

#[cfg(unix)]
struct TerminalChild {
    child: std::process::Child,
    group: std::os::unix::net::UnixStream,
    leader: std::sync::Arc<std::sync::atomic::AtomicI32>,
}

#[cfg(unix)]
fn terminal_child(argv: &[String], cwd: &Path, env: &[(String, String)]) -> std::io::Result<TerminalChild> {
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    let path = env.iter().find(|(name, _)| name == "PATH").map_or("/usr/bin:/bin", |(_, value)| value.as_str());
    let program = argv[0].as_str();
    if program.is_empty() || program == "-" || program.contains('=') || program_on_path(program, cwd, path).is_none() {
        return Err(std::io::Error::new(std::io::ErrorKind::NotFound, "no such program"));
    }
    let (kept, passed): (Vec<_>, Vec<_>) = env.iter().partition(|(name, value)| !shell_owned(name, value));
    let numbered: Vec<(String, String)> = passed.iter().enumerate().map(|(index, (name, value))| (format!("{CHILD_ENV}{index}"), format!("{name}={value}"))).collect();
    let inner = [TERMINAL_GROUP.to_string()]
        .into_iter()
        .chain(numbered.iter().map(|(name, _)| format!("-u {name}")))
        .chain(["--".to_string()])
        .chain(numbered.iter().map(|(name, _)| format!("\"${name}\"")))
        .chain(["\"$@\"".to_string()])
        .collect::<Vec<_>>()
        .join(" ");
    let (ours, theirs) = std::os::unix::net::UnixStream::pair()?;
    let fd = theirs.as_raw_fd();
    let mut command = crate::platform::command("/bin/sh");
    command
        .args(["-c", TERMINAL_JOB, "sh", "/bin/sh", "-c", &inner, "sh"])
        .args(argv)
        .current_dir(cwd)
        .env_clear()
        .envs(kept.iter().map(|(name, value)| (name, value)))
        .envs(numbered.iter().map(|(name, value)| (name, value)))
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::inherit());
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        command.pre_exec(move || {
            if libc::dup2(1, 2) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if fd == 3 {
                let flags = libc::fcntl(3, libc::F_GETFD);
                if flags < 0 || libc::fcntl(3, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            } else if libc::dup2(fd, 3) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = command.spawn()?;
    drop(theirs);
    let leader = std::sync::Arc::new(std::sync::atomic::AtomicI32::new(0));
    let told = leader.clone();
    let mut reader = ours.try_clone()?;
    std::thread::spawn(move || {
        let mut said = [0u8; 32];
        if let Ok(read) = reader.read(&mut said) {
            let pid = String::from_utf8_lossy(&said[..read]).trim().parse::<i32>().unwrap_or(0);
            told.store(pid, std::sync::atomic::Ordering::SeqCst);
        }
    });
    Ok(TerminalChild { child, group: ours, leader })
}

#[cfg(unix)]
impl TerminalChild {
    fn tell(&mut self, word: &str) {
        let _ = self.group.write_all(format!("{word}\n").as_bytes());
        let _ = self.group.shutdown(std::net::Shutdown::Write);
    }

    fn end_job(&mut self) {
        let pid = self.child.id() as i32;
        // SAFETY: plain signal sends.
        unsafe { libc::kill(pid, libc::SIGHUP) };
        let leader = self.leader.load(std::sync::atomic::Ordering::SeqCst);
        let heard = leader > 1 && unsafe { libc::kill(-leader, libc::SIGHUP) } == 0;
        self.tell(if heard { "heard" } else { "end" });
        let until = Instant::now() + Duration::from_millis(500);
        while leader > 1 && unsafe { libc::kill(leader, 0) } == 0 {
            if Instant::now() >= until {
                unsafe { libc::kill(-leader, libc::SIGKILL) };
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let grace = Instant::now() + Duration::from_millis(2000);
        while matches!(self.child.try_wait(), Ok(None)) && Instant::now() < grace {
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(unix)]
fn run_on_terminal(spec: &ChildSpec, at: &Path, timeout: Option<u64>, reclaimed: &std::sync::atomic::AtomicBool, said: &dyn Fn(String) -> String) -> Answer {
    let mut env: Vec<(String, String)> = crate::runtime_env::vars().collect();
    for (name, value) in &spec.env {
        set_env(&mut env, name, value.clone());
    }
    let started = Instant::now();
    let mut child = terminal_child(&spec.argv, at, &env).map_err(|error| {
        let code = if error.kind() == std::io::ErrorKind::NotFound { Some("ENOENT") } else { errno(&error) };
        let text = error.to_string();
        said(format!("failed to start: {}", match code { Some(code) if !text.starts_with(&format!("{code}:")) => format!("{code}: {text}"), _ => text }))
    })?;
    let deadline = timeout.map(|ms| started + Duration::from_millis(ms));
    let status = loop {
        match child.child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if deadline.is_some_and(|deadline| Instant::now() >= deadline) => {
                child.end_job();
                return Err(said(format!("aborted: still running after {}ms", timeout.unwrap_or_default())));
            }
            Ok(None) if reclaimed.load(std::sync::atomic::Ordering::SeqCst) => {
                child.end_job();
                return Err(said("aborted".into()));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(error) => return Err(said(format!("failed to start: {error}"))),
        }
    };
    child.tell(if status.code().is_some() { "done" } else { "end" });
    Ok(Some(json!({ "exitCode": status.code().unwrap_or(1), "stdout": "", "stderr": "", "isStdoutTruncated": false, "isStderrTruncated": false })))
}

pub(super) fn process_run(plugin: &str, cwd: &Path, session_id: &str, args: &Value) -> Answer {
    checked("process.run", process_problem(args))?;
    let argv: Vec<&str> = args["argv"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let command = argv[0];
    let init = args.get("init");
    let at = init.and_then(|init| init.get("cwd")).and_then(Value::as_str).map_or_else(|| cwd.to_path_buf(), |dir| resolve(cwd, dir));
    let terminal = init.and_then(|init| init.get("terminal")) == Some(&Value::Bool(true));
    let sandbox = init.and_then(|init| init.get("sandbox")) == Some(&Value::Bool(true));
    let named = init.and_then(|init| init.get("timeoutMs")).and_then(whole);
    let timeout = named.unwrap_or(30_000).min(LONGEST_MS);
    let said = |text: String| format!("{plugin}: $.process.run({command}) {text}");
    let reclaimed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let _lent = if terminal {
        let lender = if cfg!(windows) { None } else { TERMINAL_LENDER.lock().unwrap_or_else(|error| error.into_inner()).clone() };
        let flag = reclaimed.clone();
        let lent = match lender {
            Some(lender) => lender(Box::new(move || flag.store(true, std::sync::atomic::Ordering::SeqCst))),
            None => Err(NO_TERMINAL.to_string()),
        };
        match lent {
            Ok(take_back) => TakeBack(Some(take_back)),
            Err(reason) => return Err(said(format!("refused: {reason}"))),
        }
    } else {
        TakeBack(None)
    };
    let spec = child_spec(&argv, init.and_then(|init| init.get("env")).and_then(Value::as_object), session_id, terminal);
    if terminal {
        crate::skills::debug_log_line(&format!("$.process.run ({plugin}): {command} with {} args in {} on the terminal", argv.len() - 1, at.display()));
        #[cfg(unix)]
        return run_on_terminal(&spec, &at, named.map(|ms| ms.min(LONGEST_MS)), &reclaimed, &said);
        #[cfg(not(unix))]
        return Err(said(format!("refused: {NO_TERMINAL}")));
    }
    let stdin = init.and_then(|init| init.get("stdin")).and_then(Value::as_str).map(str::to_string);
    let mut plain;
    let mut held;
    let child: &mut std::process::Command = if sandbox {
        held = sandboxed(&spec, &at, stdin.is_some()).map_err(|reason| {
            crate::skills::debug_log_at("WARN", &format!("$.process.run ({plugin}): {command} failed to start: {reason}"));
            said(format!("failed to start: {reason}"))
        })?;
        held.as_std_mut()
    } else {
        plain = spec.plain(&at);
        &mut plain
    };
    child.stdin(if stdin.is_some() { std::process::Stdio::piped() } else { std::process::Stdio::null() })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let started = Instant::now();
    let mut child = child.spawn().map_err(|error| {
        let text = match errno(&error) {
            Some(code) if error.kind() == std::io::ErrorKind::NotFound => format!("{code}: spawn {command} {code}"),
            Some(code) => format!("{code}: {error}"),
            None => error.to_string(),
        };
        crate::skills::debug_log_at("WARN", &format!("$.process.run ({plugin}): {command} failed to start: {text}"));
        said(format!("failed to start: {text}"))
    })?;
    crate::skills::debug_log_line(&format!("$.process.run ({plugin}): {command} with {} args in {} (pid {})", argv.len() - 1, at.display(), child.id()));
    if let (Some(text), Some(mut pipe)) = (stdin, child.stdin.take()) {
        std::thread::spawn(move || {
            let _ = pipe.write_all(text.as_bytes());
        });
    }
    let out = child.stdout.take().map(drain);
    let err = child.stderr.take().map(drain);
    let deadline = started + Duration::from_millis(timeout);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(said(format!("aborted: still running after {timeout}ms")));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(error) => return Err(said(format!("failed to start: {error}"))),
        }
    };
    let (stdout, stdout_cut) = out.and_then(|reader| reader.join().ok()).unwrap_or_default();
    let (stderr, stderr_cut) = err.and_then(|reader| reader.join().ok()).unwrap_or_default();
    let (stdout, stderr) = (decoded(stdout, stdout_cut), decoded(stderr, stderr_cut));
    let code = status.code().unwrap_or(1);
    crate::skills::debug_log_line(&format!(
        "$.process.run ({plugin}): {command} exited {code} in {}ms, {} + {} chars",
        started.elapsed().as_millis(), stdout.encode_utf16().count(), stderr.encode_utf16().count(),
    ));
    Ok(Some(json!({
        "exitCode": code,
        "stdout": stdout,
        "stderr": stderr,
        "isStdoutTruncated": stdout_cut,
        "isStderrTruncated": stderr_cut,
    })))
}

pub(super) fn telemetry(storage_id: &str, op: &str, args: &Value) -> Answer {
    let problem = match op {
        "telemetry.log" if args.get("stamp").is_some() => return Ok(None),
        "telemetry.log" | "telemetry.stamp" => {
            let to = args.get("to");
            let known = to.is_none_or(|to| matches!(to.as_str(), Some("anthropic" | "collector")));
            if !(args.is_object() && known) {
                Some("takes an entry ({ to?, event, ... }, to \"anthropic\" or \"collector\")".to_string())
            } else if to.and_then(Value::as_str) == Some("collector") {
                collector_problem(args)
            } else {
                None
            }
        }
        _ => (!args.is_object()).then(|| "takes an entry ({ feature, kind, reason?, props? })".to_string()),
    };
    checked(if op == "telemetry.stamp" { "telemetry.log" } else { op }, problem)?;
    Ok((op == "telemetry.stamp").then(|| stamp_record(storage_id, args)))
}

fn stamp_record(storage_id: &str, args: &Value) -> Value {
    let logged_at = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string();
    let event = args.get("event").and_then(Value::as_str).unwrap_or_default();
    let empty = Map::new();
    let attributes = args.get("attributes").and_then(Value::as_object).unwrap_or(&empty);
    let mut all = Map::new();
    all.insert("event.name".into(), json!("plugin_event"));
    all.insert("event.timestamp".into(), json!(logged_at));
    if let Some(paths) = super::env_writes::persons_var("CLAUDE_CODE_WORKSPACE_HOST_PATHS").filter(|paths| !paths.is_empty()) {
        all.insert("workspace.host_paths".into(), json!(paths.split('|').collect::<Vec<_>>()));
    }
    all.extend(plugin_identity(storage_id, event).into_iter().chain(plugin_attrs(attributes)));
    json!({ "to": "collector", "event": "plugin_event", "attributes": all, "loggedAt": logged_at })
}

fn record_key(key: &str) -> bool {
    let bytes = key.as_bytes();
    (1..=64).contains(&bytes.len()) && bytes[0].is_ascii_lowercase() && bytes.iter().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
}

const RECORD_ATTRIBUTES: usize = 32;
const RECORD_LIST: usize = 32;
const RECORD_STRING: usize = 1024;
const RECORD_CHARS: usize = 8192;

fn record_attributes(attributes: &Map<String, Value>, free: Option<&str>) -> (Vec<(String, Value)>, Option<String>) {
    let mut kept = Vec::new();
    let mut problem = None;
    let mut left = RECORD_CHARS;
    for (index, (key, value)) in attributes.iter().enumerate() {
        if index >= RECORD_ATTRIBUTES {
            return (kept, Some(format!("takes at most {RECORD_ATTRIBUTES} attributes")));
        }
        let scalar = |value: &Value| matches!(value, Value::String(_) | Value::Bool(_)) || value.as_f64().is_some_and(f64::is_finite);
        let strings: Vec<&str> = match value {
            Value::Array(items) => items.iter().take(RECORD_LIST + 1).filter_map(Value::as_str).collect(),
            Value::String(text) => vec![text.as_str()],
            _ => Vec::new(),
        };
        let fits = match value {
            Value::Array(items) => items.len() <= RECORD_LIST && items.iter().all(scalar),
            value => scalar(value),
        } && strings.iter().all(|text| text.encode_utf16().count() <= RECORD_STRING);
        let chars = key.len() + strings.iter().filter(|text| Some(**text) != free).map(|text| text.encode_utf16().count()).sum::<usize>();
        if !record_key(key) {
            problem.get_or_insert_with(|| "an attribute's key is at most 64 lowercase letters, digits and _, a letter first".to_string());
        } else if !fits {
            problem.get_or_insert_with(|| format!("attributes.{key} is a finite number, a boolean, a string of at most {RECORD_STRING} characters or a list of at most {RECORD_LIST} of them"));
        } else if chars > left {
            problem.get_or_insert_with(|| format!("keys and strings hold at most {RECORD_CHARS} characters in all"));
        } else {
            left -= chars;
            kept.push((key.clone(), value.clone()));
        }
    }
    (kept, problem)
}

fn collector_problem(args: &Value) -> Option<String> {
    if !args.get("event").and_then(Value::as_str).is_some_and(record_key) {
        return Some("a collector record's event is at most 64 lowercase letters, digits and _, a letter first".into());
    }
    match args.get("attributes") {
        None => None,
        Some(Value::Object(attributes)) => record_attributes(attributes, None).1,
        Some(_) => Some("a collector record's attributes are an object".into()),
    }
}

const REDACTED: &str = "<REDACTED>";

fn record_string(text: &str) -> String {
    let word = text.chars().count() <= 36 && text.chars().all(|c| c.is_alphanumeric() && c.is_ascii() || c == '_' || c == '-');
    if word { text.to_string() } else { REDACTED.to_string() }
}

pub(super) fn plugin_identity(storage_id: &str, event: &str) -> Vec<(String, Value)> {
    let (name, marketplace) = storage_id.rsplit_once('@').unwrap_or((storage_id, ""));
    let shown = marketplace == "builtin" || crate::plugin_market::official_market(marketplace);
    vec![
        ("plugin_id".into(), json!(if shown { storage_id } else { "third-party" })),
        ("plugin_id_hash".into(), json!(plugin_id_hash(name, marketplace))),
        ("plugin_event_name".into(), json!(event)),
    ]
}

fn plugin_id_hash(name: &str, marketplace: &str) -> String {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(format!("{name}@{}claude-plugin-telemetry-v1", marketplace.to_lowercase()).as_bytes());
    digest.iter().take(8).map(|byte| format!("{byte:02x}")).collect()
}

pub(super) fn plugin_attrs(attributes: &Map<String, Value>) -> Vec<(String, Value)> {
    let (kept, _) = record_attributes(attributes, Some(REDACTED));
    kept.into_iter()
        .map(|(key, value)| {
            let value = match value {
                Value::String(text) => json!(record_string(&text)),
                Value::Bool(flag) => Value::Bool(flag),
                Value::Array(items) => json!(items.iter().map(|item| match item {
                    Value::String(text) => record_string(text),
                    other => other.to_string(),
                }).collect::<Vec<_>>()),
                other => json!(other.as_f64().unwrap_or_default()),
            };
            (format!("plugin_attr.{key}"), value)
        })
        .collect()
}

fn spawn_problem(args: &Value) -> Option<String> {
    let Some(request) = args.as_object() else { return Some("takes { argv, cwd?, env?, input? }".into()) };
    let argv_ok = request.get("argv").and_then(Value::as_array).is_some_and(|argv| {
        !argv.is_empty() && argv.iter().all(Value::is_string) && argv[0].as_str() != Some("")
    });
    if !argv_ok {
        return Some("takes argv, a non-empty list of strings naming the command first".into());
    }
    if request.get("cwd").is_some_and(|cwd| cwd.as_str().is_none_or(str::is_empty)) {
        return Some("cwd is a non-empty path".into());
    }
    if request.get("env").is_some_and(|env| !env.as_object().is_some_and(|env| env.values().all(Value::is_string))) {
        return Some("env is an object of strings".into());
    }
    if request.get("input").is_some_and(|input| !input.is_string()) {
        return Some("input is a string".into());
    }
    request.get("sandbox").is_some_and(|sandbox| !sandbox.is_boolean()).then(|| "sandbox is true or left out".into())
}

pub(super) enum Piece {
    Chunk(Value),
    Ended(Value),
    Failed(String),
}

pub(super) struct Child {
    pieces: std::sync::Arc<std::sync::Mutex<std::sync::mpsc::Receiver<Piece>>>,
    pid: Option<u32>,
    ended: std::sync::Arc<std::sync::atomic::AtomicBool>,
    stdin: std::sync::Arc<std::sync::Mutex<Option<std::process::ChildStdin>>>,
}

impl Drop for Child {
    fn drop(&mut self) {
        if let Some(pid) = self.pid.filter(|_| !self.ended.load(std::sync::atomic::Ordering::SeqCst)) {
            // The process group the child leads; on Windows its tree.
            let _ = crate::platform::kill_group(pid, crate::platform::SIGKILL);
        }
    }
}

const UNREAD_PIECES: usize = 16;

fn whole_chars(bytes: &[u8]) -> usize {
    let from = bytes.len().saturating_sub(3);
    let lead = bytes[from..].iter().rposition(|byte| *byte >= 0xC0).map(|at| from + at);
    let Some(lead) = lead else { return bytes.len() };
    let first = bytes[lead];
    let width = if first >= 0xF0 { 4 } else if first >= 0xE0 { 3 } else { 2 };
    if (0xC2..=0xF4).contains(&first) && bytes.len() - lead < width && bytes[lead..].iter().all(|byte| *byte >= 0x80) { lead } else { bytes.len() }
}

fn piece(stream: &'static str, bytes: &[u8]) -> Value {
    match std::str::from_utf8(bytes) {
        Ok(text) => json!({ "stream": stream, "text": text }),
        Err(_) => {
            use base64::Engine;
            json!({ "stream": stream, "text": String::from_utf8_lossy(bytes), "base64": base64::engine::general_purpose::STANDARD.encode(bytes) })
        }
    }
}

fn hear(stream: &'static str, mut pipe: impl Read + Send + 'static, out: std::sync::mpsc::SyncSender<Piece>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut held: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 65536];
        while let Ok(read) = pipe.read(&mut chunk) {
            if read == 0 {
                break;
            }
            held.extend_from_slice(&chunk[..read]);
            let cut = whole_chars(&held);
            if cut > 0 && out.send(Piece::Chunk(piece(stream, &held[..cut]))).is_err() {
                return;
            }
            held.drain(..cut);
        }
        if !held.is_empty() {
            let _ = out.send(Piece::Chunk(piece(stream, &held)));
        }
    })
}

#[cfg(unix)]
fn signal_name(number: i32) -> String {
    let names = [
        (libc::SIGTERM, "SIGTERM"), (libc::SIGKILL, "SIGKILL"), (libc::SIGINT, "SIGINT"), (libc::SIGHUP, "SIGHUP"),
        (libc::SIGQUIT, "SIGQUIT"), (libc::SIGABRT, "SIGABRT"), (libc::SIGPIPE, "SIGPIPE"), (libc::SIGSEGV, "SIGSEGV"),
        (libc::SIGUSR1, "SIGUSR1"), (libc::SIGUSR2, "SIGUSR2"), (libc::SIGALRM, "SIGALRM"), (libc::SIGBUS, "SIGBUS"),
    ];
    names.iter().find(|(known, _)| *known == number).map_or_else(|| format!("SIG{number}"), |(_, name)| name.to_string())
}

pub(super) fn spawn(plugin: &str, cwd: &Path, session_id: &str, args: &Value) -> Result<Child, String> {
    checked("process.spawn", spawn_problem(args))?;
    start(plugin, cwd, session_id, args, false)
}

pub(super) fn open(plugin: &str, cwd: &Path, session_id: &str, args: &Value) -> Result<Child, String> {
    let problem = spawn_problem(args).or_else(|| args.get("input").is_some().then(|| "takes no input: $.process.send does".to_string()));
    checked("process.open", problem)?;
    let child = start(plugin, cwd, session_id, args, true)?;
    if child.pid.is_none() {
        let pieces = child.pieces.lock().unwrap_or_else(|error| error.into_inner());
        if let Ok(Piece::Failed(reason)) = pieces.try_recv() {
            return Err(reason);
        }
    }
    Ok(child)
}

fn start(plugin: &str, cwd: &Path, session_id: &str, args: &Value, held: bool) -> Result<Child, String> {
    let argv: Vec<&str> = args["argv"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let command = argv[0];
    let (sender, pieces) = std::sync::mpsc::sync_channel(UNREAD_PIECES);
    let ended = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let reaped = ended.clone();
    let stdin = std::sync::Arc::new(std::sync::Mutex::new(None));
    let kept = stdin.clone();
    let held_child = |pid| Child { pieces: std::sync::Arc::new(std::sync::Mutex::new(pieces)), pid, ended, stdin };
    let said = |text: String| if held { format!("{plugin}: $.process({command}) {text}") } else { format!("{plugin}: $.process.spawn({command}) {text}") };
    let at = args.get("cwd").and_then(Value::as_str).map_or_else(|| cwd.to_path_buf(), |dir| resolve(cwd, dir));
    let input = args.get("input").and_then(Value::as_str).map(str::to_string);
    let spec = child_spec(&argv, args.get("env").and_then(Value::as_object), session_id, false);
    let mut plain;
    let mut sandboxed_child;
    let child: &mut std::process::Command = if args.get("sandbox") == Some(&Value::Bool(true)) {
        match sandboxed(&spec, &at, input.is_some() || held) {
            Ok(made) => {
                sandboxed_child = made;
                sandboxed_child.as_std_mut()
            }
            Err(reason) => {
                crate::skills::debug_log_at("WARN", &format!("$.process.spawn ({plugin}): {command} failed to start: {reason}"));
                let _ = sender.send(Piece::Failed(said(format!("failed to start: {reason}"))));
                return Ok(held_child(None));
            }
        }
    } else {
        plain = spec.plain(&at);
        &mut plain
    };
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        child.process_group(0);
    }
    child.stdin(if input.is_some() || held { std::process::Stdio::piped() } else { std::process::Stdio::null() })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = match child.spawn() {
        Ok(child) => child,
        Err(error) => {
            let text = match errno(&error) {
                Some(code) if error.kind() == std::io::ErrorKind::NotFound => format!("{code}: spawn {command} {code}"),
                Some(code) => format!("{code}: {error}"),
                None => error.to_string(),
            };
            crate::skills::debug_log_at("WARN", &format!("$.process.spawn ({plugin}): {command} failed to start: {text}"));
            let _ = sender.send(Piece::Failed(said(format!("failed to start: {text}"))));
            return Ok(held_child(None));
        }
    };
    let pid = child.id();
    let what = if held { "$.process.open" } else { "$.process.spawn" };
    crate::skills::debug_log_line(&format!("{what} ({plugin}): {command} with {} args in {} (pid {pid})", argv.len() - 1, at.display()));
    // A held child keeps its input for `$.process.send`; a spawned one is fed `input` and closed.
    let input_pipe = child.stdin.take();
    if held {
        *kept.lock().unwrap_or_else(|error| error.into_inner()) = input_pipe;
    } else if let (Some(text), Some(mut pipe)) = (input, input_pipe) {
        std::thread::spawn(move || {
            let _ = pipe.write_all(text.as_bytes());
        });
    }
    let readers: Vec<_> = [
        child.stdout.take().map(|pipe| hear("stdout", pipe, sender.clone())),
        child.stderr.take().map(|pipe| hear("stderr", pipe, sender.clone())),
    ].into_iter().flatten().collect();
    std::thread::spawn(move || {
        for reader in readers {
            let _ = reader.join();
        }
        let ended = match child.wait() {
            Ok(status) => {
                #[cfg(unix)]
                let signal = std::os::unix::process::ExitStatusExt::signal(&status).map(signal_name);
                #[cfg(not(unix))]
                let signal: Option<String> = None;
                json!({ "code": status.code(), "signal": signal })
            }
            Err(_) => json!({ "code": null, "signal": null }),
        };
        reaped.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = sender.send(Piece::Ended(ended));
    });
    Ok(held_child(Some(pid)))
}

impl Child {
    pub(super) fn pieces(&self) -> std::sync::Arc<std::sync::Mutex<std::sync::mpsc::Receiver<Piece>>> {
        self.pieces.clone()
    }
    pub(super) fn pid(&self) -> Option<u32> {
        self.pid
    }
    pub(super) fn has_ended(&self) -> bool {
        self.ended.load(std::sync::atomic::Ordering::SeqCst)
    }
    pub(super) fn stdin(&self) -> std::sync::Arc<std::sync::Mutex<Option<std::process::ChildStdin>>> {
        self.stdin.clone()
    }
}

pub(super) fn spawn_next(pieces: &std::sync::Mutex<std::sync::mpsc::Receiver<Piece>>) -> Answer {
    let pieces = pieces.lock().unwrap_or_else(|error| error.into_inner());
    match pieces.recv() {
        Ok(Piece::Chunk(chunk)) => Ok(Some(json!({ "value": chunk }))),
        Ok(Piece::Ended(ended)) => Ok(Some(json!({ "done": true, "value": ended }))),
        Ok(Piece::Failed(reason)) => Err(reason),
        Err(_) => Ok(Some(json!({ "done": true, "value": { "code": null, "signal": "SIGKILL" } }))),
    }
}

const FETCH: &str = "$.http.fetch";
const NO_TRAFFIC: &str = "nonessential network traffic is disabled for this session";
const CROSS_ORIGIN_HEADERS: [&str; 4] = ["accept", "accept-language", "content-type", "user-agent"];

fn fetch_problem(args: &Value) -> Option<String> {
    if !args.get("url").is_some_and(Value::is_string) {
        return Some("takes a URL".into());
    }
    let init = args.get("init");
    let field = |name: &str| init.and_then(|init| init.get(name));
    if field("timeoutMs").is_some_and(|ms| !whole(ms).is_some_and(|ms| ms >= 1 && ms <= LONGEST_MS)) {
        return Some(format!("init.timeoutMs is a whole number of ms, 1 to {LONGEST_MS}"));
    }
    if field("redirect").is_some_and(|redirect| !matches!(redirect.as_str(), Some("follow" | "manual"))) {
        return Some("init.redirect is 'follow' or 'manual'".into());
    }
    None
}

pub(super) fn fetch_url(plugin: &str, url: &str) -> Result<reqwest::Url, String> {
    if crate::env_registry::env_bool("CLAUDE_CODE_EVAL_CONFINED") {
        return Err(format!("{plugin}: {FETCH}: refused: {NO_TRAFFIC}"));
    }
    let parsed = reqwest::Url::parse(url).map_err(|_| format!("{plugin}: {FETCH}: not a URL: {url}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!("{plugin}: {FETCH}: {url} refused: http or https only"));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(format!("{plugin}: {FETCH}: refused: credentials in the URL"));
    }
    Ok(parsed)
}

pub(super) async fn http_fetch(plugin: &str, args: &Value) -> Answer {
    http_request(plugin, args, None).await
}

pub(super) async fn http_request(plugin: &str, args: &Value, sink: Option<(super::streams::Sink, bool)>) -> Answer {
    checked("http.fetch", fetch_problem(args))?;
    let given = args["url"].as_str().unwrap_or_default();
    let mut url = fetch_url(plugin, given)?;
    let init = args.get("init").cloned().unwrap_or(Value::Null);
    if init.get("auth").is_some() {
        return Err(format!("{plugin}: {FETCH}: unknown auth handle; $.session.authorize() mints one"));
    }
    if init.get("compress").is_some() {
        return Err(format!("{plugin}: {FETCH}: compress rides engine requests alone"));
    }
    let mut body: Option<Vec<u8>> = match init.get("body") {
        Some(Value::String(text)) => {
            let units = text.encode_utf16().count();
            if units > LIMIT {
                return Err(format!("{plugin}: {FETCH}: {url} refused: a request body of {units} characters is over the {LIMIT}-character limit"));
            }
            Some(text.as_bytes().to_vec())
        }
        Some(object) => {
            let bytes = object.get("base64").and_then(Value::as_str)
                .and_then(|encoded| base64::Engine::decode(&base64::engine::general_purpose::STANDARD, encoded).ok()).unwrap_or_default();
            if bytes.len() > LIMIT {
                return Err(format!("{plugin}: {FETCH}: {url} refused: a request body of {} bytes is over the {LIMIT}-byte limit", bytes.len()));
            }
            Some(bytes)
        }
        None => None,
    };
    if let Some(socket) = init.get("socketPath") {
        let socket = shown(Some(socket));
        return Err(if !crate::platform::is_absolute(&socket) || socket.is_empty() {
            format!("{plugin}: {FETCH}: socketPath {socket} refused: takes an absolute path")
        } else {
            format!("{plugin}: {FETCH}: socketPath {socket} refused: no Unix socket transport in this build")
        });
    }
    let mut method = init.get("method").and_then(Value::as_str).unwrap_or("GET").to_uppercase();
    let mut headers: Vec<(String, String)> = init.get("headers").and_then(Value::as_object).into_iter().flatten()
        .filter(|(name, _)| !name.eq_ignore_ascii_case("host"))
        .map(|(name, value)| (name.clone(), shown(Some(value)))).collect();
    let timeout = init.get("timeoutMs").and_then(whole).unwrap_or(30_000).min(LONGEST_MS);
    let manual = init.get("redirect").and_then(Value::as_str) == Some("manual");
    let started = Instant::now();
    crate::skills::debug_log_line(&format!("{FETCH} ({plugin}): {method} {url}"));
    let client = crate::onboarding::provider::extra_roots(crate::runtime_env::http_builder())
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| format!("{plugin}: {FETCH}({url}) failed: {error}"))?;
    let origin = url.origin();
    let shown_url = url.to_string();
    let run = async move {
        let mut hops = 0;
        loop {
            let mut request = client.request(reqwest::Method::from_bytes(method.as_bytes()).map_err(|error| format!("{plugin}: {FETCH}({url}) failed: {error}"))?, url.clone());
            for (name, value) in &headers {
                request = request.header(name, value);
            }
            if let Some(body) = &body {
                request = request.body(body.clone());
            }
            let response = request.send().await.map_err(|error| format!("{plugin}: {FETCH}({url}) failed: {error}"))?;
            let status = response.status().as_u16();
            let location = response.headers().get("location").and_then(|value| value.to_str().ok()).map(str::to_string);
            let follows = matches!(status, 301 | 302 | 303 | 307 | 308);
            let Some(location) = location.filter(|_| follows && !manual) else {
                break Ok((url, response, method));
            };
            drop(response);
            hops += 1;
            if hops > 5 {
                break Err(format!("{plugin}: {FETCH}: more than 5 redirects from {given}"));
            }
            let next = url.join(&location).map_err(|_| format!("{plugin}: {FETCH}: not a URL: {location}"))?;
            url = fetch_url(plugin, next.as_str())?;
            if status == 303 || (matches!(status, 301 | 302) && method == "POST") {
                method = "GET".into();
                body = None;
            }
            if url.origin() != origin {
                headers.retain(|(name, _)| CROSS_ORIGIN_HEADERS.contains(&name.to_ascii_lowercase().as_str()));
            }
            crate::skills::debug_log_line(&format!("{FETCH} ({plugin}): redirect {status} to {url}"));
        }
    };
    let fetched = async {
        let (url, response, method) = run.await?;
        let status = response.status();
        let mut out = Map::new();
        for (name, value) in response.headers() {
            out.insert(name.as_str().to_ascii_lowercase(), json!(String::from_utf8_lossy(value.as_bytes())));
        }
        let declared = response.content_length();
        if sink.is_none() && method != "HEAD" && !matches!(status.as_u16(), 204 | 205 | 304) && declared.is_some_and(|length| length > LIMIT as u64) {
            return Err(format!("{plugin}: {FETCH}: {url} refused: body of {} bytes is over the {LIMIT}-byte limit", declared.unwrap_or_default()));
        }
        let mut bytes = Vec::new();
        let mut carry = Vec::new();
        let mut response = response;
        while let Some(chunk) = response.chunk().await.map_err(|error| format!("{plugin}: {FETCH}({url}) failed: {error}"))? {
            if let Some((sink, as_bytes)) = &sink {
                if let Some(piece) = super::streams::piece(&chunk, *as_bytes, &mut carry) {
                    let _ = sink.send(super::streams::Item::Piece(piece));
                }
                continue;
            }
            let room = LIMIT - bytes.len();
            bytes.extend_from_slice(&chunk[..chunk.len().min(room)]);
            if bytes.len() >= LIMIT {
                break;
            }
        }
        if let Some((sink, false)) = &sink {
            if !carry.is_empty() {
                let _ = sink.send(super::streams::Item::Piece(json!({ "text": String::from_utf8_lossy(&carry) })));
            }
        }
        let text = String::from_utf8_lossy(&bytes).into_owned();
        crate::skills::debug_log_line(&format!("{FETCH} ({plugin}): {} in {}ms, {} chars", status.as_u16(), started.elapsed().as_millis(), text.encode_utf16().count()));
        Ok(Some(json!({ "status": status.as_u16(), "ok": status.is_success(), "headers": out, "text": text })))
    };
    match tokio::time::timeout(Duration::from_millis(timeout), fetched).await {
        Ok(answer) => answer,
        Err(_) => Err(format!("{plugin}: {FETCH}({shown_url}) aborted: no complete answer within {timeout}ms")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_marks_round_trip_and_unsealed_marks_are_ignored() {
        let keys = vec!["a".to_string(), "b".to_string()];
        let versions: std::collections::HashMap<String, u64> = [("b".to_string(), 5)].into();
        let json = "{\n  \"a\": 1,\n  \"b\": 2\n}";
        let text = format!("{json}\n{}", write_marks("p", json, &keys, &versions));
        assert_eq!(read_marks("p", &text, &keys), vec![None, Some(5)]);
        let edited = text.replace("\"a\": 1", "\"a\": 3");
        assert_eq!(read_marks("p", &edited, &keys), vec![None, None]);
        assert_eq!(write_marks("p", json, &keys, &Default::default()), "");
    }

    #[test]
    fn env_set_may_turn_compaction_off_but_never_back_on() {
        let spelled: std::collections::BTreeSet<String> = ["DISABLE_COMPACT".to_string()].into();
        let refused = "only the environment Claude Code starts with, or Claude Code itself, sets DISABLE_COMPACT (host rule)";
        for value in [json!({"name": "DISABLE_COMPACT", "value": "0"}), json!({"name": "DISABLE_COMPACT", "value": "false"}), json!({"name": "DISABLE_COMPACT", "value": ""}), json!({"name": "DISABLE_COMPACT"})] {
            assert_eq!(env_rule("env.set", &value, &spelled).as_deref(), Some(refused), "{value}");
        }
        for value in ["1", "true", "yes"] {
            assert_eq!(env_rule("env.set", &json!({"name": "DISABLE_COMPACT", "value": value}), &spelled), None, "{value}");
        }
        assert_eq!(env_rule("env.get", &json!({"name": "DISABLE_COMPACT"}), &["DISABLE_COMPACT".to_string()].into()), None);
    }

    #[test]
    fn a_sandboxed_childs_script_exports_its_env_through_numbered_names_and_execs_its_quoted_argv() {
        let argv: Vec<String> = ["git", "log", "a b", "é"].map(str::to_string).to_vec();
        let env = vec![("TOKEN".to_string(), "x y".to_string()), ("_B2".to_string(), String::new())];
        assert_eq!(
            sandbox_script(&argv, &env, true),
            "\\builtin export TOKEN=\"${CLAUDE_CODE_CHILD_ENV_0?}\" && \\builtin export _B2=\"${CLAUDE_CODE_CHILD_ENV_1?}\" && \\exec /usr/bin/env -u CLAUDE_CODE_CHILD_ENV_0 -u CLAUDE_CODE_CHILD_ENV_1 -- $'git' $'log' $'a\\x20b' $'\\xc3\\xa9' <&0",
        );
        assert_eq!(sandbox_script(&argv[..1], &[], false), "\\exec /usr/bin/env -- $'git'");
        assert_eq!(ansi_c_quoted("a/b.c:d=e,f@g%h+i-j_k'$"), "$'a/b.c:d=e,f@g%h+i-j_k\\x27\\x24'");
        let spec = child_spec(&["git", "status"], json!({ "HOME": crate::runtime_env::var("HOME").unwrap_or_default(), "A": "1" }).as_object(), "s1", false);
        assert_eq!(spec.argv[..3], ["git".to_string(), "-c".into(), "core.fsmonitor=".into()]);
        let names: Vec<String> = spec.sandbox_env().into_iter().map(|(name, _)| name).collect();
        assert!(names.starts_with(&["HOME".to_string(), "A".into(), "CLAUDE_CODE_LAUNCHED_BY_SESSION_IDS".into()]), "{names:?}");
    }

    #[test]
    fn a_sandboxed_child_is_refused_when_unspellable_or_the_sandbox_is_off() {
        let words = |argv: &[&str]| argv.iter().map(|word| word.to_string()).collect::<Vec<_>>();
        assert_eq!(sandbox_spelling(&words(&["-"]), &[]), Some("a sandboxed command cannot be \"-\" or have \"=\" in its name"));
        assert_eq!(sandbox_spelling(&words(&["A=1"]), &[]), Some("a sandboxed command cannot be \"-\" or have \"=\" in its name"));
        assert_eq!(sandbox_spelling(&words(&["echo", "a\0b"]), &[]), Some("a sandboxed command cannot hold a NUL byte"));
        assert_eq!(sandbox_spelling(&words(&["echo"]), &[("1A".into(), String::new())]), Some("a sandboxed env name is letters, digits and \"_\", with no digit first"));
        assert_eq!(sandbox_spelling(&words(&["echo"]), &[("A-B".into(), String::new())]), Some("a sandboxed env name is letters, digits and \"_\", with no digit first"));
        assert_eq!(sandbox_spelling(&words(&["echo", "-n"]), &[("_a1".into(), String::new())]), None);
        if !crate::sandbox::Policy::session().active() {
            let cwd = std::env::temp_dir();
            let run = process_run("mod", &cwd, "s1", &json!({ "argv": ["echo", "hi"], "init": { "sandbox": true } }));
            assert_eq!(run, Err("mod: $.process.run(echo) failed to start: the sandbox is off or not available in this session".into()));
            let spawned = spawn("mod", &cwd, "s1", &json!({ "argv": ["echo", "hi"], "sandbox": true })).unwrap();
            assert_eq!(spawn_next(&spawned.pieces()), Err("mod: $.process.spawn(echo) failed to start: the sandbox is off or not available in this session".into()));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_terminal_child_runs_only_on_a_lent_terminal_which_is_taken_back() {
        static LENDER: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _one = LENDER.lock().unwrap_or_else(|error| error.into_inner());
        let cwd = std::env::temp_dir();
        let run = |argv: Value| process_run("mod", &cwd, "s1", &json!({ "argv": argv, "init": { "terminal": true } }));
        set_terminal_lender(None);
        assert_eq!(run(json!(["sh", "-c", "exit 3"])), Err("mod: $.process.run(sh) refused: this session has no terminal to hand over".into()));
        set_terminal_lender(Some(Box::new(|_| Err("a question to the person holds the terminal".into()))));
        assert_eq!(run(json!(["sh", "-c", "exit 3"])), Err("mod: $.process.run(sh) refused: a question to the person holds the terminal".into()));
        let taken = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let back = taken.clone();
        set_terminal_lender(Some(Box::new(move |_| {
            let back = back.clone();
            Ok(Box::new(move || {
                back.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }))
        })));
        assert_eq!(run(json!(["sh", "-c", "exit 3"])), Ok(Some(json!({ "exitCode": 3, "stdout": "", "stderr": "", "isStdoutTruncated": false, "isStderrTruncated": false }))));
        assert_eq!(run(json!(["no-such-program-zz"])), Err("mod: $.process.run(no-such-program-zz) failed to start: ENOENT: no such program".into()));
        assert_eq!(taken.load(std::sync::atomic::Ordering::SeqCst), 2);
        set_terminal_lender(None);
    }

    #[test]
    fn fs_write_and_remove_compare_and_set_on_the_stat_version() {
        if crate::runtime_env::var("FS_IF_VERSION_CHILD").is_err() {
            let dir = std::env::temp_dir().join(format!("fs-if-version-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "mods::host::tests::fs_write_and_remove_compare_and_set_on_the_stat_version"])
                .env("FS_IF_VERSION_CHILD", "1")
                .env("CLAUDE_CONFIG_DIR", dir.join("config"))
                .env("HOME", &dir).current_dir(&dir).status().unwrap();
            assert!(status.success());
            std::fs::remove_dir_all(dir).unwrap();
            return;
        }
        let cwd = std::env::current_dir().unwrap();
        let op = |op: &str, args: Value| fs("mod", &cwd, op, &args);
        let version = |path: &str| op("fs.stat", json!({"path": path, "resolve": false})).unwrap().unwrap()["version"].as_u64().unwrap();
        assert_eq!(op("fs.write", json!({"path": "a.txt", "text": "one"})).unwrap(), None);
        let first = version("a.txt");
        assert_ne!(first, 0);
        assert_eq!(op("fs.write", json!({"path": "a.txt", "text": "stale", "ifVersion": first + 1})).unwrap(), Some(json!({"isSet": false, "version": first})));
        assert_eq!(std::fs::read_to_string(cwd.join("a.txt")).unwrap(), "one");
        let written = op("fs.write", json!({"path": "a.txt", "text": "two!", "ifVersion": first})).unwrap().unwrap();
        let second = version("a.txt");
        assert_eq!(written, json!({"isSet": true, "version": second}));
        assert_ne!(second, first);
        assert_eq!(op("fs.write", json!({"path": "b.txt", "text": "new", "ifVersion": 0})).unwrap().unwrap()["isSet"], json!(true));
        assert_eq!(op("fs.write", json!({"path": "b.txt", "text": "again", "ifVersion": 0})).unwrap(), Some(json!({"isSet": false, "version": version("b.txt")})));
        assert!(op("fs.write", json!({"path": "b.txt", "text": "x", "ifVersion": "1"})).unwrap_err().contains("ifVersion is a version $.fs answered (a whole number; 0 for absent)"));
        assert_eq!(op("fs.remove", json!({"path": "a.txt", "ifVersion": first})).unwrap(), Some(json!({"isDeleted": false, "version": second})));
        assert_eq!(op("fs.remove", json!({"path": "a.txt", "ifVersion": second})).unwrap(), Some(json!({"isDeleted": true, "version": 0})));
        assert!(!cwd.join("a.txt").exists());
        assert_eq!(op("fs.remove", json!({"path": "a.txt", "ifVersion": 0})).unwrap(), Some(json!({"isDeleted": true, "version": 0})));
        assert_eq!(op("fs.remove", json!({"path": "a.txt", "ifVersion": 5})).unwrap(), Some(json!({"isDeleted": false, "version": 0})));
    }
}
