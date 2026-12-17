mod fsx;
mod jsonc;
mod toml;

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::{dim, success, warning};
use fsx::{ReadError, Snapshot, WriteError};
use jsonc::Seg;

const SCROLL_KEY: &str = "terminal.integrated.mouseWheelScrollSensitivity";
const SCROLL_VALUE: u64 = 3;
const GPU_KEY: &str = "terminal.integrated.gpuAcceleration";
const GPU_VALUE: &str = "off";

const REMOTE_MARKERS: &[&str] = &[".vscode-server", ".cursor-server", ".windsurf-server", ".devin-server"];

pub(super) fn run(family: &str) -> Result<String, String> {
    let env = Env::from_process()?;
    let (mut text, installed) = match family {
        "vscode" => vscode_family(&env, Editor::VSCode)?,
        "cursor" => vscode_family(&env, Editor::Cursor)?,
        "windsurf" => vscode_family(&env, Editor::Devin)?,
        "alacritty" => alacritty(&env)?,
        "zed" => zed(&env)?,
        other => return Err(format!("Terminal setup does not configure {other}")),
    };
    if installed {
        if let Err(error) = record_installed() {
            text.push_str(&warning(&format!(
                "Couldn't record the Shift+Enter key binding in {}: {error}",
                crate::config::global_config_path().display()
            )));
            text.push('\n');
        }
    }
    Ok(text)
}

fn record_installed() -> anyhow::Result<()> {
    crate::config::transact_global(|root| {
        if let Some(object) = root.as_object_mut() {
            if object.get("shiftEnterKeyBindingInstalled") != Some(&Value::Bool(true)) {
                object.insert("shiftEnterKeyBindingInstalled".into(), Value::Bool(true));
            }
        }
        Ok(())
    })
}

struct Env {
    home: PathBuf,
    xdg_config_home: Option<PathBuf>,
    appdata: Option<PathBuf>,
    remote: bool,
}

impl Env {
    fn from_process() -> Result<Env, String> {
        let path_of = |name: &str| {
            crate::config::launch_env_os(name).filter(|value| !value.is_empty()).map(PathBuf::from)
        };
        let home = match path_of("HOME") {
            Some(home) => home,
            // Without a launch HOME, a HOME present now came from settings;
            // only the account's own home directory is trusted then.
            None if crate::runtime_env::var_os("HOME").is_some_and(|value| !value.is_empty()) => {
                return Err("Couldn't find your home directory".to_string())
            }
            None => crate::platform::home_dir().ok_or_else(|| "Couldn't find your home directory".to_string())?,
        };
        let markers = |name: &str| match crate::config::launch_env_os(name) {
            None => Some(String::new()),
            Some(raw) => raw.into_string().ok(),
        };
        let remote = match (markers("VSCODE_GIT_ASKPASS_MAIN"), markers("PATH")) {
            (Some(askpass), Some(path)) => {
                REMOTE_MARKERS.iter().any(|marker| askpass.contains(marker) || path.contains(marker))
            }
            _ => true,
        };
        Ok(Env {
            home,
            xdg_config_home: path_of("XDG_CONFIG_HOME"),
            appdata: path_of("APPDATA"),
            remote,
        })
    }
}

fn damaged(failed: String, backup: Option<&Path>) -> String {
    match backup {
        Some(backup) => format!(
            "{failed}: the file was only partly written and could not be restored. The original is saved at {}",
            backup.display()
        ),
        None => format!("{failed}: the file was only partly written and could not be restored."),
    }
}

fn see(path: &Path) -> String {
    dim(&format!("See {}", path.display()))
}

fn split_bom(text: &str) -> (&'static str, &str) {
    match text.strip_prefix('\u{feff}') {
        Some(rest) => ("\u{feff}", rest),
        None => ("", text),
    }
}

fn utf8(snapshot: &Snapshot) -> Option<&str> {
    std::str::from_utf8(&snapshot.bytes).ok()
}

#[derive(Clone, Copy)]
enum Editor {
    VSCode,
    Cursor,
    Devin,
}

impl Editor {
    fn name(self) -> &'static str {
        match self {
            Editor::VSCode => "VSCode",
            Editor::Cursor => "Cursor",
            Editor::Devin => "Devin Desktop",
        }
    }

    fn user_dir(self, env: &Env) -> PathBuf {
        let under = |dir: &str| {
            if cfg!(windows) {
                env.home.join("AppData").join("Roaming").join(dir).join("User")
            } else if cfg!(target_os = "macos") {
                env.home.join("Library").join("Application Support").join(dir).join("User")
            } else {
                env.home.join(".config").join(dir).join("User")
            }
        };
        match self {
            Editor::VSCode => under("Code"),
            Editor::Cursor => under("Cursor"),
            Editor::Devin => {
                let devin = under("Devin");
                if devin.exists() {
                    devin
                } else {
                    under("Windsurf")
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct WheelSensitivity {
    pub editor: &'static str,
    pub sensitivity: Option<f64>,
    pub recommended: u64,
}

pub(crate) fn wheel_sensitivity() -> Option<WheelSensitivity> {
    let editor = match crate::daemon_client::terminal_name().as_deref() {
        Some("vscode") => Editor::VSCode,
        Some("cursor") => Editor::Cursor,
        Some("windsurf") => Editor::Devin,
        _ => return None,
    };
    let env = Env::from_process().ok()?;
    if env.remote {
        return None;
    }
    let path = editor.user_dir(&env).join("settings.json");
    let sensitivity = std::fs::read_to_string(path).ok().and_then(|raw| {
        match jsonc::parse(split_bom(&raw).1, false).value() {
            Some(Value::Object(settings)) => settings.get(SCROLL_KEY).and_then(Value::as_f64),
            _ => None,
        }
    });
    Some(WheelSensitivity { editor: editor.name(), sensitivity, recommended: SCROLL_VALUE })
}

fn vscode_family(env: &Env, editor: Editor) -> Result<(String, bool), String> {
    let (mut text, installed) = keybinding(env, editor)?;
    text.push_str(&setting(env, editor, Setting::Scroll));
    text.push_str(&setting(env, editor, Setting::Gpu));
    Ok((text, installed))
}

fn vscode_binding() -> Value {
    json!({
        "key": "shift+enter",
        "command": "workbench.action.terminal.sendSequence",
        "args": { "text": "\u{1b}\r" },
        "when": "terminalFocus"
    })
}

fn remote_keybinding_text(name: &str) -> String {
    format!(
        "{}\n\n{name} keybindings must be installed on your local machine, not the remote server.\n\nTo install the Shift+Enter keybinding:\n1. Open {name} on your local machine (not connected to remote)\n2. Open the Command Palette (Cmd/Ctrl+Shift+P) \u{2192} \"Preferences: Open Keyboard Shortcuts (JSON)\"\n3. Add this keybinding (the file must be a JSON array):\n\n{}\n",
        warning(&format!("Cannot install keybindings from a remote {name} session.")),
        dim("[\n  {\n    \"key\": \"shift+enter\",\n    \"command\": \"workbench.action.terminal.sendSequence\",\n    \"args\": { \"text\": \"\\u001b\\r\" },\n    \"when\": \"terminalFocus\"\n  }\n]"),
    )
}

enum Bindings {
    Blank,
    CommentsOnly,
    List(Vec<Value>),
}

fn keybinding(env: &Env, editor: Editor) -> Result<(String, bool), String> {
    let name = editor.name();
    if env.remote {
        return Ok((remote_keybinding_text(name), false));
    }
    let failed = || format!("Failed to install {name} terminal Shift+Enter key binding");
    let dir = editor.user_dir(env);
    let path = dir.join("keybindings.json");
    fsx::make_dirs(&dir).map_err(|_| failed())?;
    let see = see(&path);
    let installed = format!("{}\n{see}\n", success(&format!("Installed {name} terminal Shift+Enter key binding")));
    let changed = format!(
        "{}\n{see}\n",
        warning(&format!("{name} keybindings.json changed while it was being updated, so it was left unchanged."))
    );
    let unreadable = format!(
        "{}\n{see}\n",
        warning(&format!("{name} keybindings.json isn't a readable list of keybindings, so it was left unchanged."))
    );
    let finish = |result: Result<(), WriteError>, backup: Option<&Path>| match result {
        Ok(()) => Ok((installed.clone(), true)),
        Err(WriteError::Conflict) => Ok((changed.clone(), false)),
        Err(WriteError::Io) => Err(failed()),
        Err(WriteError::Damaged) => Err(damaged(failed(), backup)),
    };

    let snapshot = match fsx::read(&path) {
        Ok(snapshot) => snapshot,
        Err(ReadError::NotFound) => {
            let text = jsonc::modify("[]", &[Seg::Index(0)], vscode_binding(), 4, true).map_err(|_| failed())?;
            return finish(fsx::create(&path, text.as_bytes()), None);
        }
        Err(ReadError::Other) => return Err(failed()),
    };
    let Some(raw) = utf8(&snapshot) else {
        return Ok((unreadable, false));
    };
    let (bom, body) = split_bom(raw);
    let current = if body.trim().is_empty() {
        Bindings::Blank
    } else {
        let parsed = jsonc::parse(body, true);
        match parsed.value() {
            Some(Value::Array(items)) if parsed.errors == 0 => Bindings::List(items),
            None if parsed.only_trivia => Bindings::CommentsOnly,
            _ => return Ok((unreadable, false)),
        }
    };

    let backup = fsx::backup_path(&path);
    if fsx::write_backup(&snapshot, &backup).is_err() {
        return Ok((
            format!(
                "{}\n{see}\n{}\n",
                warning(&format!("Error backing up existing {name} terminal keybindings. Bailing out.")),
                dim(&format!("Backup path: {}", backup.display())),
            ),
            false,
        ));
    }

    let wanted = vscode_binding();
    let fresh = || jsonc::pretty(&Value::Array(vec![vscode_binding()]), 4);
    let new_body = match current {
        Bindings::Blank => fresh(),
        Bindings::CommentsOnly => {
            let separator = if body.ends_with('\n') { "" } else { "\n" };
            format!("{body}{separator}{}", fresh())
        }
        Bindings::List(items) => {
            let existing = items.iter().find(|item| {
                ["key", "command", "when"].iter().all(|field| item.get(field).is_some() && item.get(field) == wanted.get(field))
            });
            if let Some(existing) = existing {
                let same = existing.get("args").and_then(|args| args.get("text")) == wanted["args"].get("text");
                return Ok(if same {
                    (format!("{}\n{see}\n", success(&format!("{name} terminal Shift+Enter key binding already configured"))), true)
                } else {
                    let message = format!(
                        "{}\n{see}\n",
                        warning(&format!("{name} already has a Shift+Enter terminal binding with different args; leaving it as-is."))
                    );
                    (message, false)
                });
            }
            jsonc::modify(body, &[Seg::Index(items.len())], vscode_binding(), 4, true).map_err(|_| failed())?
        }
    };
    let check = jsonc::parse(&new_body, true);
    let holds_binding = check.errors == 0
        && check.value().and_then(|value| value.as_array().map(|items| items.contains(&wanted))) == Some(true);
    if !holds_binding {
        let message = format!(
            "{}\n{see}\n",
            warning(&format!("Couldn't update {name} keybindings.json, so it was left unchanged."))
        );
        return Ok((message, false));
    }
    finish(fsx::replace(&snapshot, format!("{bom}{new_body}").as_bytes()), Some(backup.as_path()))
}

#[derive(Clone, Copy)]
enum Setting {
    Scroll,
    Gpu,
}

fn set_top_level(raw: &str, key: &str, value: Value) -> Option<String> {
    let (bom, body) = split_bom(raw);
    if body.trim().is_empty() {
        let mut object = serde_json::Map::new();
        object.insert(key.to_string(), value);
        return Some(jsonc::pretty(&Value::Object(object), 4));
    }
    let parsed = jsonc::parse(body, false);
    if parsed.errors > 0 || !matches!(parsed.value(), Some(Value::Object(_))) {
        return None;
    }
    let updated = jsonc::modify(body, &[Seg::Key(key.to_string())], value, 4, false).ok()?;
    Some(format!("{bom}{updated}"))
}

fn setting(env: &Env, editor: Editor, setting: Setting) -> String {
    let name = editor.name();
    let hint = match setting {
        Setting::Scroll => dim(&format!("For smoother scrolling, set \"{SCROLL_KEY}\": {SCROLL_VALUE} in {name} settings.")),
        Setting::Gpu => dim(&format!(
            "To fix garbled text, set \"{GPU_KEY}\": \"{GPU_VALUE}\" in {name} settings (undo: set it back to \"auto\")."
        )),
    };
    if env.remote {
        return format!("{hint}\n");
    }
    let path = editor.user_dir(env).join("settings.json");
    let see = see(&path);
    let couldnt = || format!("{}\n{hint}\n", warning(&format!("Couldn't update {name} settings.json.")));

    let snapshot = match fsx::read(&path) {
        Ok(snapshot) => Some(snapshot),
        Err(ReadError::NotFound) => None,
        Err(ReadError::Other) => return couldnt(),
    };
    let raw = match &snapshot {
        Some(snapshot) => match utf8(snapshot) {
            Some(raw) => raw,
            None => return couldnt(),
        },
        None => "{}",
    };
    let current = if raw.is_empty() { None } else { jsonc::parse(split_bom(raw).1, false).value() };
    let Some(Value::Object(current)) = current else {
        return format!("{}\n{hint}\n", warning(&format!("{name} settings.json isn't a JSON object; not modifying it.")));
    };
    let (key, value) = match setting {
        Setting::Scroll => {
            if current.contains_key(SCROLL_KEY) {
                return format!("{}\n{see}\n", success(&format!("{name} {SCROLL_KEY} already set; leaving as-is")));
            }
            (SCROLL_KEY, json!(SCROLL_VALUE))
        }
        Setting::Gpu => {
            if current.get(GPU_KEY).and_then(Value::as_str) == Some(GPU_VALUE) {
                return format!("{}\n{see}\n", success(&format!("{name} GPU acceleration already off; leaving as-is")));
            }
            (GPU_KEY, json!(GPU_VALUE))
        }
    };
    let Some(updated) = set_top_level(raw, key, value).filter(|updated| updated != raw) else {
        return couldnt();
    };
    let backup = fsx::backup_path(&path);
    if let Some(snapshot) = &snapshot {
        if fsx::write_backup(snapshot, &backup).is_err() {
            return format!("{}\n{hint}\n", warning(&format!("Couldn't back up {name} settings.json; not modifying it.")));
        }
    }
    let written = match &snapshot {
        Some(snapshot) => fsx::replace(snapshot, updated.as_bytes()),
        None => fsx::create(&path, updated.as_bytes()),
    };
    match written {
        Ok(()) => match setting {
            Setting::Scroll => {
                format!("{}\n{see}\n", success(&format!("Set {name} terminal scroll sensitivity to {SCROLL_VALUE}")))
            }
            Setting::Gpu => format!(
                "{}\n{}\n{see}\n",
                success(&format!("Turned off {name} GPU acceleration to fix garbled text")),
                dim(&format!("Reload the {name} window to apply. Undo: set \"{GPU_KEY}\" back to \"auto\".")),
            ),
        },
        Err(WriteError::Conflict) => format!(
            "{}\n{hint}\n",
            warning(&format!("{name} settings.json changed while it was being updated, so it was left unchanged."))
        ),
        Err(WriteError::Io) => couldnt(),
        Err(WriteError::Damaged) => format!(
            "{}\n{hint}\n",
            warning(&format!(
                "{name} settings.json was only partly written and could not be restored. The original is saved at {}",
                backup.display()
            ))
        ),
    }
}

fn alacritty(env: &Env) -> Result<(String, bool), String> {
    let failed = || "Failed to install Alacritty Shift+Enter key binding".to_string();
    let config = env.xdg_config_home.clone().unwrap_or_else(|| env.home.join(".config"));
    let mut candidates = vec![config.join("alacritty").join("alacritty.toml")];
    if cfg!(windows) {
        if let Some(appdata) = &env.appdata {
            candidates.push(appdata.join("alacritty").join("alacritty.toml"));
        }
    }
    let mut found = None;
    for candidate in &candidates {
        match fsx::read(candidate) {
            Ok(snapshot) => {
                found = Some((candidate.clone(), snapshot));
                break;
            }
            Err(ReadError::NotFound) => {}
            Err(ReadError::Other) => return Err(failed()),
        }
    }
    let path = found.as_ref().map_or_else(|| candidates[0].clone(), |(path, _)| path.clone());
    let see = see(&path);
    let installed = format!(
        "{}\n{}\n{see}\n",
        success("Installed Alacritty Shift+Enter key binding"),
        success("Restart Alacritty if Shift+Enter doesn't work yet"),
    );
    let changed = format!(
        "{}\n{see}\n",
        warning("Your Alacritty config changed while it was being updated, so it was left unchanged.")
    );
    let manual = dim(&format!("To add the binding yourself, add this to {}:\n{}", path.display(), toml::BLOCK));
    let left = |problem: &str| (format!("{}\n{manual}\n", warning(problem)), false);
    let finish = |result: Result<(), WriteError>, backup: Option<&Path>| match result {
        Ok(()) => Ok((installed.clone(), true)),
        Err(WriteError::Conflict) => Ok((changed.clone(), false)),
        Err(WriteError::Io) => Err(failed()),
        Err(WriteError::Damaged) => Err(damaged(failed(), backup)),
    };

    let Some((_, snapshot)) = found else {
        let parent = path.parent().ok_or_else(failed)?;
        fsx::make_dirs(parent).map_err(|_| failed())?;
        return finish(fsx::create(&path, toml::append("").as_bytes()), None);
    };
    let Some(text) = utf8(&snapshot) else {
        return Ok(left("Couldn't read your Alacritty config, so it was left unchanged."));
    };
    let Ok(doc) = toml::scan(text) else {
        return Ok(left("Couldn't parse your Alacritty config, so it was left unchanged."));
    };
    match doc.existing() {
        toml::Existing::Ours => {
            let message = format!("{}\n{see}\n", success("Alacritty Shift+Enter key binding already configured"));
            return Ok((message, true));
        }
        toml::Existing::Other => {
            let message = format!(
                "{}\n{see}\n",
                warning("Alacritty already has a Shift+Enter key binding with a different action; leaving it as-is.")
            );
            return Ok((message, false));
        }
        toml::Existing::None => {}
    }
    let updated = match toml::plan(text, &doc) {
        toml::Plan::Append => toml::append(text),
        toml::Plan::Text(updated) => updated,
        toml::Plan::Unsupported => {
            return Ok(left(
                "Your Alacritty config defines keyboard bindings in a form this command can't extend, so it was left unchanged.",
            ))
        }
    };
    if !toml::scan(&updated).is_ok_and(|doc| doc.existing() == toml::Existing::Ours) {
        return Ok(left("Couldn't update your Alacritty config, so it was left unchanged."));
    }
    let backup = fsx::backup_path(&path);
    if fsx::write_backup(&snapshot, &backup).is_err() {
        let message = format!(
            "{}\n{see}\n{}\n",
            warning("Couldn't back up your Alacritty config, so nothing was changed."),
            dim(&format!("Backup path: {}", backup.display())),
        );
        return Ok((message, false));
    }
    finish(fsx::replace(&snapshot, updated.as_bytes()), Some(backup.as_path()))
}

fn zed_binding() -> Value {
    json!(["terminal::SendText", "\u{1b}\r"])
}

fn zed_terminal_shift_enter(entry: &Value) -> bool {
    entry.get("context").and_then(Value::as_str) == Some("Terminal")
        && entry.get("bindings").and_then(Value::as_object).is_some_and(|bindings| bindings.contains_key("shift-enter"))
}

fn zed(env: &Env) -> Result<(String, bool), String> {
    let failed = || "Failed to install Zed Shift+Enter key binding".to_string();
    let dir = match &env.xdg_config_home {
        Some(xdg) if cfg!(target_os = "linux") => xdg.join("zed"),
        _ => env.home.join(".config").join("zed"),
    };
    let path = dir.join("keymap.json");
    let see = see(&path);
    let manual = dim(&format!(
        "To add the binding yourself, add this block to the keymap array in {}:\n{{ \"context\": \"Terminal\", \"bindings\": {{ \"shift-enter\": [\"terminal::SendText\", \"\\u001b\\r\"] }} }}",
        path.display()
    ));
    let installed = format!("{}\n{see}\n", success("Installed Zed Shift+Enter key binding"));
    let left = |problem: &str| (format!("{}\n{manual}\n", warning(problem)), false);
    let finish = |result: Result<(), WriteError>, backup: Option<&Path>| match result {
        Ok(()) => Ok((installed.clone(), true)),
        Err(WriteError::Conflict) => Ok(left("Your Zed keymap changed while it was being updated, so it was left unchanged.")),
        Err(WriteError::Io) => Err(failed()),
        Err(WriteError::Damaged) => Err(damaged(failed(), backup)),
    };
    let fresh = || {
        let keymap = json!([{ "context": "Terminal", "bindings": { "shift-enter": zed_binding() } }]);
        format!("{}\n", jsonc::pretty(&keymap, 2))
    };

    fsx::make_dirs(&dir).map_err(|_| failed())?;
    let snapshot = match fsx::read(&path) {
        Ok(snapshot) => snapshot,
        Err(ReadError::NotFound) => return finish(fsx::create(&path, fresh().as_bytes()), None),
        Err(ReadError::Other) => return Ok(left("Couldn't read your Zed keymap, so it was left unchanged.")),
    };
    let Some(raw) = utf8(&snapshot) else {
        return Ok(left("Couldn't read your Zed keymap, so it was left unchanged."));
    };
    let (bom, body) = split_bom(raw);
    if body.trim().is_empty() {
        return finish(fsx::replace(&snapshot, fresh().as_bytes()), None);
    }
    let parsed = jsonc::parse(body, true);
    let items = match parsed.value() {
        Some(Value::Array(items)) if parsed.errors == 0 => items,
        _ => return Ok(left("Your Zed keymap isn't a readable list of keybindings, so it was left unchanged.")),
    };
    if items.iter().any(zed_terminal_shift_enter) {
        return Ok((format!("{}\n{see}\n", success("Zed Shift+Enter key binding already configured")), true));
    }
    let backup = fsx::backup_path(&path);
    if fsx::write_backup(&snapshot, &backup).is_err() {
        return Ok(left("Couldn't back up your Zed keymap; not modifying it."));
    }
    let terminal = items.iter().position(|entry| {
        entry.get("context").and_then(Value::as_str) == Some("Terminal")
            && entry.get("bindings").is_some_and(Value::is_object)
    });
    let edited = match terminal {
        Some(index) => jsonc::modify(
            body,
            &[Seg::Index(index), Seg::Key("bindings".into()), Seg::Key("shift-enter".into())],
            zed_binding(),
            2,
            false,
        ),
        None => jsonc::modify(
            body,
            &[Seg::Index(items.len())],
            json!({ "context": "Terminal", "bindings": { "shift-enter": zed_binding() } }),
            2,
            true,
        ),
    };
    let updated = edited.ok().filter(|updated| {
        let check = jsonc::parse(updated, true);
        check.errors == 0
            && matches!(check.value(), Some(Value::Array(items)) if items.iter().any(zed_terminal_shift_enter))
    });
    let Some(updated) = updated else {
        return Ok(left("Couldn't update your Zed keymap, so it was left unchanged."));
    };
    finish(fsx::replace(&snapshot, format!("{bom}{updated}").as_bytes()), Some(backup.as_path()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn home(name: &str) -> Env {
        let home = std::env::temp_dir().join(format!("terminal-setup-editor-{name}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&home).unwrap();
        Env { home, xdg_config_home: None, appdata: None, remote: false }
    }

    fn backups(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".bak"))
            .collect();
        names.sort();
        names
    }

    const REFERENCE_KEYBINDINGS: &str = "[\n    {\n        \"key\": \"shift+enter\",\n        \"command\": \"workbench.action.terminal.sendSequence\",\n        \"args\": {\n            \"text\": \"\\u001b\\r\"\n        },\n        \"when\": \"terminalFocus\"\n    }\n]";
    const REFERENCE_SETTINGS: &str = "{\n    \"terminal.integrated.mouseWheelScrollSensitivity\": 3,\n    \"terminal.integrated.gpuAcceleration\": \"off\"\n}";

    #[test]
    fn fresh_cursor_files_match_the_reference() {
        let env = home("cursor-fresh");
        let (text, installed) = vscode_family(&env, Editor::Cursor).unwrap();
        assert!(installed);
        let dir = Editor::Cursor.user_dir(&env);
        assert_eq!(fs::read_to_string(dir.join("keybindings.json")).unwrap(), REFERENCE_KEYBINDINGS);
        assert_eq!(fs::read_to_string(dir.join("settings.json")).unwrap(), REFERENCE_SETTINGS);
        assert!(text.contains("Installed Cursor terminal Shift+Enter key binding"));
        assert!(text.contains("Set Cursor terminal scroll sensitivity to 3"));
        assert!(text.contains("Turned off Cursor GPU acceleration to fix garbled text"));
        assert_eq!(backups(&dir).len(), 1);
        fs::remove_dir_all(&env.home).unwrap();
    }

    #[test]
    fn existing_vscode_files_keep_their_comments() {
        let env = home("vscode-existing");
        let dir = Editor::VSCode.user_dir(&env);
        fs::create_dir_all(&dir).unwrap();
        let keybindings = "// Place your key bindings in this file to override the defaults\n[\n    {\n        \"key\": \"ctrl+k\",\n        \"command\": \"workbench.action.terminal.clear\"\n    },\n]\n";
        let settings = "{\n    // editor\n    \"editor.fontSize\": 13,\n    \"terminal.integrated.gpuAcceleration\": \"auto\"\n}\n";
        fs::write(dir.join("keybindings.json"), keybindings).unwrap();
        fs::write(dir.join("settings.json"), settings).unwrap();
        let (text, installed) = vscode_family(&env, Editor::VSCode).unwrap();
        assert!(installed);
        assert!(text.contains("Installed VSCode terminal Shift+Enter key binding"), "{text}");
        let new_keybindings = fs::read_to_string(dir.join("keybindings.json")).unwrap();
        assert!(new_keybindings.starts_with("// Place your key bindings in this file to override the defaults\n[\n    {\n        \"key\": \"ctrl+k\","));
        assert!(new_keybindings.contains("\"text\": \"\\u001b\\r\""));
        let new_settings = fs::read_to_string(dir.join("settings.json")).unwrap();
        assert_eq!(
            new_settings,
            "{\n    // editor\n    \"editor.fontSize\": 13,\n    \"terminal.integrated.gpuAcceleration\": \"off\",\n    \"terminal.integrated.mouseWheelScrollSensitivity\": 3\n}\n"
        );
        assert_eq!(backups(&dir).len(), 3);

        let (again, installed) = vscode_family(&env, Editor::VSCode).unwrap();
        assert!(installed);
        assert!(again.contains("VSCode terminal Shift+Enter key binding already configured"));
        assert!(again.contains("already set; leaving as-is"));
        assert!(again.contains("GPU acceleration already off; leaving as-is"));
        assert_eq!(fs::read_to_string(dir.join("settings.json")).unwrap(), new_settings);
        fs::remove_dir_all(&env.home).unwrap();
    }

    #[test]
    fn unreadable_keybindings_are_left_alone() {
        let env = home("vscode-object");
        let dir = Editor::VSCode.user_dir(&env);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("keybindings.json"), "{ \"not\": \"a list\" }").unwrap();
        let (text, installed) = keybinding(&env, Editor::VSCode).unwrap();
        assert!(!installed);
        assert!(text.contains("isn't a readable list of keybindings"));
        assert_eq!(fs::read_to_string(dir.join("keybindings.json")).unwrap(), "{ \"not\": \"a list\" }");
        assert!(backups(&dir).is_empty());
        fs::remove_dir_all(&env.home).unwrap();
    }

    #[test]
    fn zed_fresh_and_existing_keymaps() {
        let env = home("zed");
        let (text, installed) = zed(&env).unwrap();
        assert!(installed && text.contains("Installed Zed Shift+Enter key binding"));
        let path = env.home.join(".config").join("zed").join("keymap.json");
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[\n  {\n    \"context\": \"Terminal\",\n    \"bindings\": {\n      \"shift-enter\": [\n        \"terminal::SendText\",\n        \"\\u001b\\r\"\n      ]\n    }\n  }\n]\n"
        );
        let (text, installed) = zed(&env).unwrap();
        assert!(installed && text.contains("already configured"));

        fs::write(&path, "// mine\n[\n  { \"context\": \"Editor\", \"bindings\": { \"ctrl-k\": \"editor::Cut\" } },\n]\n").unwrap();
        let (_, installed) = zed(&env).unwrap();
        assert!(installed);
        let updated = fs::read_to_string(&path).unwrap();
        assert!(updated.starts_with("// mine\n[\n"));
        assert!(updated.contains("\"ctrl-k\": \"editor::Cut\""));
        assert!(updated.contains("\"terminal::SendText\""));

        fs::write(&path, "not json").unwrap();
        let (text, installed) = zed(&env).unwrap();
        assert!(!installed && text.contains("isn't a readable list"));
        assert_eq!(fs::read_to_string(&path).unwrap(), "not json");
        fs::remove_dir_all(&env.home).unwrap();
    }

    #[test]
    fn alacritty_fresh_existing_and_conflicting() {
        let mut env = home("alacritty");
        env.xdg_config_home = Some(env.home.join("xdg"));
        let path = env.home.join("xdg").join("alacritty").join("alacritty.toml");
        let (text, installed) = alacritty(&env).unwrap();
        assert!(installed && text.contains("Installed Alacritty Shift+Enter key binding"));
        assert_eq!(fs::read_to_string(&path).unwrap(), format!("\n{}\n", toml::BLOCK));
        let (text, installed) = alacritty(&env).unwrap();
        assert!(installed && text.contains("already configured"));

        let mine = "[font]\nsize = 13 # big\n\n[keyboard]\nbindings = [\n  { key = \"Return\", mods = \"Shift\", action = \"ToggleViMode\" },\n]\n";
        fs::write(&path, mine).unwrap();
        let (text, installed) = alacritty(&env).unwrap();
        assert!(!installed && text.contains("different action"));
        assert_eq!(fs::read_to_string(&path).unwrap(), mine);

        let other = "[font]\nsize = 13\n\n[keyboard]\nbindings = [\n  { key = \"N\", mods = \"Control\", action = \"SpawnNewInstance\" },\n]\n";
        fs::write(&path, other).unwrap();
        let (text, installed) = alacritty(&env).unwrap();
        assert!(installed && text.contains("Installed Alacritty"));
        let updated = fs::read_to_string(&path).unwrap();
        assert!(updated.starts_with("[font]\nsize = 13\n\n[keyboard]\nbindings = [\n  { key = \"N\""));
        assert!(updated.contains("chars = \"\\u001B\\r\" },\n]"));
        fs::remove_dir_all(&env.home).unwrap();
    }
}
