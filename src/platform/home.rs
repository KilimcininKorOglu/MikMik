use std::path::PathBuf;

fn set(name: &str) -> Option<std::ffi::OsString> {
    crate::runtime_env::var_os(name).filter(|value| !value.is_empty())
}

fn trimmed(name: &str) -> Option<String> {
    crate::runtime_env::var(name).ok().map(|value| value.trim().to_string()).filter(|value| !value.is_empty())
}

pub(crate) fn home_dir() -> Option<PathBuf> {
    let variable = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    set(variable).map(PathBuf::from).or_else(dirs::home_dir)
}

pub(crate) fn home_string() -> String {
    home_dir().map(|home| home.to_string_lossy().into_owned()).unwrap_or_default()
}

pub(crate) fn anthropic_config_dir() -> Option<PathBuf> {
    if let Some(dir) = trimmed("ANTHROPIC_CONFIG_DIR") {
        return Some(dir.into());
    }
    if cfg!(windows) {
        if let Some(app_data) = trimmed("APPDATA") {
            return Some(PathBuf::from(app_data).join("Anthropic"));
        }
        return trimmed("USERPROFILE").map(|profile| PathBuf::from(profile).join("AppData").join("Roaming").join("Anthropic"));
    }
    if let Some(xdg) = trimmed("XDG_CONFIG_HOME") {
        return Some(PathBuf::from(xdg).join("anthropic"));
    }
    trimmed("HOME").map(|home| PathBuf::from(home).join(".config").join("anthropic"))
}
