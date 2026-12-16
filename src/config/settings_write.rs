use std::io::Read;
use std::path::Path;

use anyhow::{anyhow, Result};
use serde_json::{Map, Value};

use crate::managed_settings::settings_for_write;

pub(crate) fn update_settings_file(
    path: &Path,
    change: impl FnOnce(&mut Map<String, Value>) -> Result<bool>,
) -> Result<bool> {
    edit_settings_file(path, false, &mut crate::util::once_mut(change))
}

pub(super) fn update_settings_object(
    path: &Path,
    change: impl FnOnce(&mut Map<String, Value>) -> Result<bool>,
) -> Result<bool> {
    edit_settings_file(path, true, &mut crate::util::once_mut(change))
}

fn edit_settings_file(
    path: &Path,
    require_object: bool,
    change: &mut dyn FnMut(&mut Map<String, Value>) -> Result<bool>,
) -> Result<bool> {
    let original = read(path)?;
    let (mut settings, array) = match original.clone() {
        Some(Value::Object(object)) => (settings_for_write(object), None),
        Some(_) if require_object => return Err(anyhow!("Settings file is not a JSON object: {}", path.display())),
        Some(array @ Value::Array(_)) => (Map::new(), Some(array)),
        _ => (Map::new(), None),
    };
    if !change(&mut settings)? {
        return Ok(false);
    }
    let root = array.unwrap_or(Value::Object(settings));
    let mut text = serde_json::to_string_pretty(&crate::editor_edits::js_numbers(&root))?;
    text.push('\n');
    if read(path)? != original {
        return Err(anyhow!("Settings changed while editing {}. Read the file again before saving.", path.display()));
    }
    super::write_private_atomic(path, text.as_bytes())?;
    Ok(true)
}

fn read(path: &Path) -> Result<Option<Value>> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use crate::platform::OpenOptionsExt;
        options.custom_flags(crate::platform::O_NOFOLLOW);
    }
    let unreadable = |error: std::io::Error| anyhow!("Failed to read raw settings from {}: {error}", path.display());
    let mut text = String::new();
    match options.open(path) {
        Ok(mut file) => file.read_to_string(&mut text).map_err(unreadable)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(unreadable(error)),
    };
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(&text);
    if text.trim().is_empty() {
        return Ok(None);
    }
    serde_json::from_str(text)
        .map(Some)
        .map_err(|_| anyhow!("Invalid JSON syntax in settings file at {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn keys(value: &Map<String, Value>) -> Vec<&str> {
        value.keys().map(String::as_str).collect()
    }

    fn object(value: Value) -> Map<String, Value> {
        let Value::Object(object) = value else { unreachable!() };
        object
    }

    struct Dir(std::path::PathBuf);

    impl Dir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("settings-write-{}", uuid::Uuid::new_v4().simple()));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_valid_file_is_read_back_in_schema_order() {
        let settings = settings_for_write(object(json!({
            "disableDeepLinkRegistration": "disable",
            "spinnerTipsEnabled": false,
            "zzUnknown": 1,
            "autoMode": {"environment": ["a"], "deny": ["x"], "allow": ["$defaults"]},
            "permissions": {"extra": true, "allow": ["Read(src/**)"]},
            "awaySummaryEnabled": true,
        })));
        assert_eq!(keys(&settings), ["permissions", "spinnerTipsEnabled", "awaySummaryEnabled", "autoMode", "disableDeepLinkRegistration", "zzUnknown"]);
        assert_eq!(settings["autoMode"], json!({"allow": ["$defaults"], "environment": ["a"]}));
        assert_eq!(keys(settings["permissions"].as_object().unwrap()), ["allow", "extra"]);
    }

    #[test]
    fn unknown_and_nested_values_keep_their_order() {
        let settings = settings_for_write(object(json!({
            "unknownZ": {"z": 1, "a": 2},
            "effortLevel": "max",
            "model": "haiku",
            "language": "French",
            "unknownA": [3, 2, 1],
        })));
        assert_eq!(keys(&settings), ["model", "language", "unknownZ", "unknownA"]);
        assert_eq!(keys(settings["unknownZ"].as_object().unwrap()), ["z", "a"]);
        assert_eq!(settings["unknownA"], json!([3, 2, 1]));
    }

    #[test]
    fn a_file_that_fails_the_schema_or_holds_a_managed_key_keeps_its_order() {
        let invalid = settings_for_write(object(json!({"zz": 1, "model": 5, "language": "French"})));
        assert_eq!(keys(&invalid), ["zz", "model", "language"]);
        let managed = settings_for_write(object(json!({"zz": 1, "deniedModels": ["x"], "model": "haiku"})));
        assert_eq!(keys(&managed), ["zz", "deniedModels", "model"]);
    }

    #[test]
    fn aliases_fold_and_bare_server_names_become_lists_on_either_path() {
        let settings = settings_for_write(object(json!({"zz": 1, "additionalMarketplaces": {}, "enabledMcpjsonServers": "github", "model": 5})));
        assert_eq!(keys(&settings), ["zz", "enabledMcpjsonServers", "model", "extraKnownMarketplaces"]);
        assert_eq!(settings["enabledMcpjsonServers"], json!(["github"]));
    }

    #[test]
    fn a_new_key_appends_until_the_next_write() {
        let dir = Dir::new();
        let file = dir.0.join("settings.json");
        std::fs::write(&file, r#"{"unknownZ":1,"effortLevel":"max","unknownA":2,"model":"haiku"}"#).unwrap();
        let written = |file: &Path| -> Vec<String> {
            let value: Value = serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
            value.as_object().unwrap().keys().cloned().collect()
        };
        update_settings_file(&file, |settings| {
            settings.insert("language".into(), json!("Spanish"));
            Ok(true)
        }).unwrap();
        assert_eq!(written(&file), ["model", "unknownZ", "unknownA", "language"]);
        update_settings_file(&file, |settings| {
            settings.insert("language".into(), json!("French"));
            Ok(true)
        }).unwrap();
        assert_eq!(written(&file), ["model", "language", "unknownZ", "unknownA"]);
        assert!(std::fs::read_to_string(&file).unwrap().ends_with("}\n"));
    }

    #[test]
    fn external_edits_win_and_unrelated_writes_preserve_mistyped_rules() {
        let dir = Dir::new();
        let file = dir.0.join("settings.json");
        let external = json!({"permissions":{"allow":["Read", 42, "Bash("]}, "language":"French"});
        let result = update_settings_file(&file, |settings| {
            settings.insert("language".into(), json!("English"));
            std::fs::write(&file, external.to_string())?;
            Ok(true)
        });
        assert!(result.is_err());
        assert_eq!(read(&file).unwrap(), Some(external.clone()));
        update_settings_file(&file, |settings| {
            settings.insert("model".into(), json!("haiku"));
            Ok(true)
        }).unwrap();
        assert_eq!(read(&file).unwrap().unwrap()["permissions"], external["permissions"]);
    }

    #[test]
    fn invalid_json_and_declined_changes_leave_the_file_alone() {
        let dir = Dir::new();
        let file = dir.0.join("settings.json");
        std::fs::write(&file, "{invalid").unwrap();
        let error = update_settings_file(&file, |_| Ok(true)).unwrap_err();
        assert_eq!(error.to_string(), format!("Invalid JSON syntax in settings file at {}", file.display()));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{invalid");
        std::fs::write(&file, r#"{"zz":1,"model":"haiku"}"#).unwrap();
        assert!(!update_settings_file(&file, |_| Ok(false)).unwrap());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), r#"{"zz":1,"model":"haiku"}"#);
    }

    #[test]
    fn an_array_is_written_back_and_a_scalar_reads_as_empty() {
        let dir = Dir::new();
        let file = dir.0.join("settings.json");
        std::fs::write(&file, "[1,2]").unwrap();
        update_settings_file(&file, |settings| {
            settings.insert("model".into(), json!("haiku"));
            Ok(true)
        }).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "[\n  1,\n  2\n]\n");
        std::fs::write(&file, "7").unwrap();
        update_settings_file(&file, |settings| {
            settings.insert("model".into(), json!("haiku"));
            Ok(true)
        }).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{\n  \"model\": \"haiku\"\n}\n");
    }
}
