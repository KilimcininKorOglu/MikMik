use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::Value;
use sha2::{Digest, Sha256};

pub const INLINE_MAX: usize = 1024;

pub const FOLDER: &str = "paste-cache";

pub fn hash(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().take(8).map(|byte| format!("{byte:02x}")).collect()
}

fn valid_hash(hash: &str) -> bool {
    hash.len() == 16 && hash.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub fn path_in(config_dir: &Path, hash: &str) -> Option<PathBuf> {
    valid_hash(hash).then(|| config_dir.join(FOLDER).join(format!("{hash}.txt")))
}

pub fn store(config_dir: &Path, hash: &str, text: &str) -> std::io::Result<()> {
    let Some(path) = path_in(config_dir, hash) else {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid paste-content hash"));
    };
    let folder = path.parent().unwrap_or(config_dir);
    std::fs::create_dir_all(folder)?;
    let temp = folder.join(format!("{hash}.txt.tmp.{}", uuid::Uuid::new_v4().simple()));
    let result = (|| {
        use crate::platform::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temp)?;
        file.write_all(text.as_bytes())?;
        std::fs::rename(&temp, &path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

pub fn load(config_dir: &Path, hash: &str) -> Option<String> {
    std::fs::read_to_string(path_in(config_dir, hash)?).ok()
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

pub fn for_history(config_dir: &Path, pasted: &Value) -> Value {
    let Some(map) = pasted.as_object() else { return pasted.clone() };
    let mut out = serde_json::Map::new();
    for (key, paste) in map {
        let content = paste.get("content").and_then(Value::as_str);
        match (paste.get("type").and_then(Value::as_str), content) {
            (Some("text"), Some(text)) if utf16_len(text) > INLINE_MAX => {
                let hash = hash(text);
                if let Err(error) = store(config_dir, &hash, text) {
                    crate::skills::debug_log_line(&format!("Failed to store paste: {error}"));
                } else {
                    crate::skills::debug_log_line(&format!("Stored paste {hash} to {}", path_in(config_dir, &hash).map(|p| p.display().to_string()).unwrap_or_default()));
                }
                let mut entry = serde_json::Map::new();
                entry.insert("id".into(), paste.get("id").cloned().unwrap_or(Value::Null));
                entry.insert("type".into(), "text".into());
                entry.insert("contentHash".into(), hash.into());
                for extra in ["mediaType", "filename"] {
                    if let Some(value) = paste.get(extra) {
                        entry.insert(extra.into(), value.clone());
                    }
                }
                out.insert(key.clone(), Value::Object(entry));
            }
            _ => {
                out.insert(key.clone(), paste.clone());
            }
        }
    }
    Value::Object(out)
}

pub fn resolve(config_dir: &Path, pasted: &Value) -> Value {
    let Some(map) = pasted.as_object() else { return pasted.clone() };
    let mut out = serde_json::Map::new();
    for (key, paste) in map {
        let has_content = paste.get("content").and_then(Value::as_str).is_some_and(|text| !text.is_empty());
        let Some(hash) = paste.get("contentHash").and_then(Value::as_str).filter(|_| !has_content) else {
            out.insert(key.clone(), paste.clone());
            continue;
        };
        let mut entry = paste.as_object().cloned().unwrap_or_default();
        entry.remove("contentHash");
        match load(config_dir, hash) {
            Some(text) => {
                entry.insert("content".into(), text.into());
            }
            None => {
                entry.insert("content".into(), "".into());
                entry.insert("unavailable".into(), true.into());
            }
        }
        out.insert(key.clone(), Value::Object(entry));
    }
    Value::Object(out)
}

pub fn sweep(config_dir: &Path, cutoff: std::time::SystemTime) -> usize {
    let folder = config_dir.join(FOLDER);
    let Ok(entries) = std::fs::read_dir(&folder) else { return 0 };
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".txt") && !name.contains(".txt.tmp.") {
            continue;
        }
        let old = entry.metadata().and_then(|meta| meta.modified()).is_ok_and(|modified| modified < cutoff);
        if old && std::fs::remove_file(entry.path()).is_ok() {
            crate::skills::debug_log_line(&format!("Cleaned up old paste: {}", entry.path().display()));
            removed += 1;
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    use crate::util::test_kit::scratch;

    #[test]
    fn the_hash_is_sixteen_hex_digits_of_the_sha256() {
        assert_eq!(hash("abc"), "ba7816bf8f01cfea");
        assert!(valid_hash(&hash("x")));
        assert!(!valid_hash("../etc/passwd0000"));
    }

    #[test]
    fn a_long_paste_moves_to_the_store_and_comes_back() {
        let dir = scratch("paste-store");
        let long = "é".repeat(INLINE_MAX + 1);
        let short = "a".repeat(INLINE_MAX);
        let pasted = json!({"1": {"id": 1, "type": "text", "content": long}, "2": {"id": 2, "type": "text", "content": short}});
        let stored = for_history(&dir, &pasted);
        assert_eq!(stored["2"], pasted["2"], "1024 units stay inline");
        assert!(stored["1"].get("content").is_none());
        let hash = stored["1"]["contentHash"].as_str().unwrap().to_string();
        let file = dir.join("paste-cache").join(format!("{hash}.txt"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), long);
        #[cfg(unix)]
        assert_eq!(crate::platform::mode(&std::fs::metadata(&file).unwrap()) & 0o777, 0o600);
        assert_eq!(resolve(&dir, &stored)["1"]["content"], pasted["1"]["content"]);
        std::fs::remove_file(&file).unwrap();
        let lost = resolve(&dir, &stored);
        assert_eq!(lost["1"]["unavailable"], true);
    }

    #[test]
    fn the_threshold_counts_utf16_units_not_characters() {
        let dir = scratch("paste-store");
        let astral = "\u{1F600}".repeat(513);
        let stored = for_history(&dir, &json!({"1": {"id": 1, "type": "text", "content": astral}}));
        assert!(stored["1"].get("contentHash").is_some());
    }

    #[test]
    fn the_sweep_removes_old_pastes_and_staging_files_only() {
        let dir = scratch("paste-store");
        let folder = dir.join("paste-cache");
        std::fs::create_dir_all(&folder).unwrap();
        for name in ["a.txt", "b.txt.tmp.9", "keep.json"] {
            std::fs::write(folder.join(name), "x").unwrap();
        }
        let future = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
        assert_eq!(sweep(&dir, future), 2);
        assert!(folder.join("keep.json").exists());
    }
}
