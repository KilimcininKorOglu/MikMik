//! Whether the diff plugin is on.

use serde_json::Value;

pub const STORE_ID: &str = "cc-plugin-diff@builtin";

static AVAILABLE: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
    let flag = crate::config::growthbook_feature("tengu_quiet_dolphin").and_then(|value| value.as_bool()).unwrap_or(true);
    let disabled = crate::config::read_config_root()
        .get("enabledPlugins")
        .and_then(|plugins| plugins.get(STORE_ID))
        .and_then(Value::as_bool)
        == Some(false);
    flag && !disabled
});

pub fn available() -> bool {
    *AVAILABLE
}
