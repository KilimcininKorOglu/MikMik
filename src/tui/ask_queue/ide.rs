use std::path::{Path, PathBuf};
use std::thread::JoinHandle;

use serde_json::Value;

use super::dialogs::IdeOnboarding;

const JETBRAINS_PLUGIN: &str = "claude-code-jetbrains-plugin";

const IDES: [(&str, bool, &str); 18] = [
    ("cursor", false, "Cursor"),
    ("windsurf", false, "Devin Desktop"),
    ("vscode", false, "VS Code"),
    ("intellij", true, "IntelliJ IDEA"),
    ("pycharm", true, "PyCharm"),
    ("webstorm", true, "WebStorm"),
    ("phpstorm", true, "PhpStorm"),
    ("rubymine", true, "RubyMine"),
    ("clion", true, "CLion"),
    ("goland", true, "GoLand"),
    ("rider", true, "Rider"),
    ("datagrip", true, "DataGrip"),
    ("appcode", true, "AppCode"),
    ("dataspell", true, "DataSpell"),
    ("aqua", true, "Aqua"),
    ("gateway", true, "Gateway"),
    ("fleet", true, "Fleet"),
    ("androidstudio", true, "Android Studio"),
];

const EDITORS: [(&str, &str); 12] = [
    ("code", "VS Code"),
    ("cursor", "Cursor"),
    ("windsurf", "Devin Desktop"),
    ("antigravity", "Antigravity"),
    ("vi", "Vim"),
    ("vim", "Vim"),
    ("nano", "nano"),
    ("notepad", "Notepad"),
    ("start /wait notepad", "Notepad"),
    ("emacs", "Emacs"),
    ("subl", "Sublime Text"),
    ("atom", "Atom"),
];

fn jetbrains_folders(ide: &str) -> &'static [&'static str] {
    match ide {
        "pycharm" => &["PyCharm"],
        "intellij" => &["IntelliJIdea", "IdeaIC"],
        "webstorm" => &["WebStorm"],
        "phpstorm" => &["PhpStorm"],
        "rubymine" => &["RubyMine"],
        "clion" => &["CLion"],
        "goland" => &["GoLand"],
        "rider" => &["Rider"],
        "datagrip" => &["DataGrip"],
        "appcode" => &["AppCode"],
        "dataspell" => &["DataSpell"],
        "aqua" => &["Aqua"],
        "gateway" => &["Gateway"],
        "fleet" => &["Fleet"],
        "androidstudio" => &["AndroidStudio"],
        _ => &[],
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Platform {
    Mac,
    Windows,
    Wsl,
    Linux,
}

pub(super) fn platform() -> Platform {
    match crate::terminal_io::platform() {
        "macos" => Platform::Mac,
        "windows" => Platform::Windows,
        "wsl" => Platform::Wsl,
        _ => Platform::Linux,
    }
}

fn table(ide: Option<&str>) -> Option<(bool, &'static str)> {
    let ide = ide?;
    IDES.iter().find(|(name, ..)| *name == ide).map(|(_, jetbrains, display)| (*jetbrains, *display))
}

pub(in crate::tui) fn is_vscode(ide: Option<&str>) -> bool {
    table(ide).is_some_and(|(jetbrains, _)| !jetbrains)
}

pub(in crate::tui) fn is_jetbrains(ide: Option<&str>) -> bool {
    table(ide).is_some_and(|(jetbrains, _)| jetbrains)
}

fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

pub(in crate::tui) fn display_name(ide: Option<&str>) -> String {
    let Some(ide) = ide else { return "IDE".to_string() };
    if let Some((_, display)) = table(Some(ide)) {
        return display.to_string();
    }
    let editor = |key: &str| EDITORS.iter().find(|(name, _)| *name == key).map(|(_, display)| display.to_string());
    if let Some(display) = editor(ide.to_lowercase().trim()) {
        return display;
    }
    let words = crate::platform::shell::editor_words(ide);
    let first = words.first().filter(|word| !word.is_empty());
    if let Some(command) = first.and_then(|word| Path::new(word).file_name()).map(|name| name.to_string_lossy().to_lowercase()) {
        return editor(&command).unwrap_or_else(|| capitalize(&command));
    }
    capitalize(&ide.to_lowercase())
}

fn terminal_ide() -> Option<String> {
    let terminal = crate::terminal_io::terminal();
    let supported = is_vscode(terminal.as_deref())
        || is_jetbrains(terminal.as_deref())
        || crate::env_registry::js_truthy("FORCE_CODE_TERMINAL");
    if supported {
        terminal
    } else {
        None
    }
}

fn auto_install_off() -> bool {
    crate::runtime_env::var("CLAUDE_CODE_IDE_SKIP_AUTO_INSTALL").is_ok_and(|value| !value.is_empty())
        || crate::config::read_global_root().get("autoInstallIdeExtension").and_then(Value::as_bool) == Some(false)
}

fn terminal_key() -> String {
    crate::terminal_io::terminal().filter(|name| !name.is_empty()).unwrap_or_else(|| "unknown".to_string())
}

pub(super) fn shown_before() -> bool {
    crate::config::read_global_root().pointer(&format!("/hasIdeOnboardingBeenShown/{}", terminal_key().replace('~', "~0").replace('/', "~1")))
        == Some(&Value::Bool(true))
}

pub(super) fn mark_shown() {
    if shown_before() {
        return;
    }
    let terminal = terminal_key();
    let _ = crate::config::transact_global(|root| {
        if !root.get("hasIdeOnboardingBeenShown").is_some_and(Value::is_object) {
            root["hasIdeOnboardingBeenShown"] = serde_json::json!({});
        }
        root["hasIdeOnboardingBeenShown"][terminal.as_str()] = Value::Bool(true);
        Ok(())
    });
    crate::skills::debug_log_line("onboarding_ide_dialog_shown");
}

fn settings_roots(ide: &str, home: &Path, platform: Platform) -> Vec<PathBuf> {
    let names = jetbrains_folders(ide);
    if names.is_empty() {
        return Vec::new();
    }
    let android = ide == "androidstudio";
    let mut roots = Vec::new();
    match platform {
        Platform::Mac => {
            let support = home.join("Library").join("Application Support");
            roots.push(support.join("JetBrains"));
            roots.push(support.clone());
            if android {
                roots.push(support.join("Google"));
            }
        }
        Platform::Windows => {
            let roaming = crate::runtime_env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(|| home.join("AppData").join("Roaming"));
            let local = crate::runtime_env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(|| home.join("AppData").join("Local"));
            roots.push(roaming.join("JetBrains"));
            roots.push(local.join("JetBrains"));
            roots.push(roaming);
            if android {
                roots.push(local.join("Google"));
            }
        }
        Platform::Linux | Platform::Wsl => {
            roots.push(home.join(".config").join("JetBrains"));
            roots.push(home.join(".local").join("share").join("JetBrains"));
            for name in names {
                roots.push(home.join(format!(".{name}")));
            }
            if android {
                roots.push(home.join(".config").join("Google"));
            }
        }
    }
    roots
}

fn plugin_dirs(ide: &str, home: &Path, platform: Platform) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = Vec::new();
    for root in settings_roots(ide, home, platform) {
        let Ok(entries) = std::fs::read_dir(&root) else { continue };
        let entries: Vec<_> = entries.flatten().collect();
        for prefix in jetbrains_folders(ide) {
            for entry in &entries {
                let name = entry.file_name().to_string_lossy().into_owned();
                let kind = entry.file_type();
                if !name.starts_with(prefix) || !kind.is_ok_and(|kind| kind.is_dir() || kind.is_symlink()) {
                    continue;
                }
                let dir = root.join(&name);
                let linux = matches!(platform, Platform::Linux | Platform::Wsl);
                let plugins = if linux { dir } else { dir.join("plugins") };
                if (linux || plugins.exists()) && !found.contains(&plugins) {
                    found.push(plugins);
                }
            }
        }
    }
    found
}

fn jetbrains_plugin_installed(ide: &str, home: &Path, platform: Platform) -> bool {
    plugin_dirs(ide, home, platform).iter().any(|dir| dir.join(JETBRAINS_PLUGIN).exists())
}

#[derive(Default)]
pub(super) struct Check {
    started: bool,
    lookup: Option<JoinHandle<Option<String>>>,
}

impl Check {
    pub(super) fn service(&mut self, busy: bool) -> Option<IdeOnboarding> {
        if !self.started {
            self.started = true;
            if busy || auto_install_off() {
                return None;
            }
            let ide = terminal_ide().filter(|ide| is_jetbrains(Some(ide)))?;
            if shown_before() {
                return None;
            }
            self.lookup = Some(std::thread::spawn(move || {
                let home = crate::platform::home_dir()?;
                jetbrains_plugin_installed(&ide, &home, platform()).then_some(ide)
            }));
            return None;
        }
        match &self.lookup {
            None => return None,
            // Nothing signals the lookup's end: the loop passes again while
            // it runs.
            Some(lookup) if !lookup.is_finished() => {
                crate::tui::pass_at(std::time::Instant::now() + crate::tui::frame_clock::PASS);
                return None;
            }
            Some(_) => {}
        }
        let ide = self.lookup.take()?.join().ok().flatten()?;
        (!shown_before()).then_some(IdeOnboarding { ide_type: Some(ide), installed_version: None })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ide_names_follow_the_reference_tables() {
        assert_eq!(display_name(None), "IDE");
        assert_eq!(display_name(Some("windsurf")), "Devin Desktop");
        assert_eq!(display_name(Some("androidstudio")), "Android Studio");
        assert_eq!(display_name(Some("subl")), "Sublime Text");
        assert_eq!(display_name(Some("/usr/local/bin/emacs -nw")), "Emacs");
        assert_eq!(display_name(Some("ghostty")), "Ghostty");
        assert!(is_jetbrains(Some("goland")) && !is_vscode(Some("goland")));
        assert!(is_vscode(Some("cursor")) && !is_jetbrains(Some("jetbrains")));
    }

    #[test]
    fn the_jetbrains_plugin_is_found_in_a_versioned_settings_folder() {
        let home = std::env::temp_dir().join(format!("ask-queue-ide-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let plugins = home.join("Library/Application Support/JetBrains/PyCharm2024.3/plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        assert!(!jetbrains_plugin_installed("pycharm", &home, Platform::Mac));
        std::fs::create_dir_all(plugins.join(JETBRAINS_PLUGIN)).unwrap();
        assert!(jetbrains_plugin_installed("pycharm", &home, Platform::Mac));
        assert!(!jetbrains_plugin_installed("goland", &home, Platform::Mac));
        let linux = home.join(".config/JetBrains/GoLand2025.1").join(JETBRAINS_PLUGIN);
        std::fs::create_dir_all(&linux).unwrap();
        assert!(jetbrains_plugin_installed("goland", &home, Platform::Linux));
        let _ = std::fs::remove_dir_all(&home);
    }
}
