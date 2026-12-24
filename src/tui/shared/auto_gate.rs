//! Whether auto mode is open to a session.

use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::Value;

use crate::permissions::Mode;

static FLAG_CLI: AtomicBool = AtomicBool::new(false);

pub fn set_flag_cli() {
    FLAG_CLI.store(true, Ordering::SeqCst);
}

/// Whether the command line asked for auto mode.
pub fn flag_cli() -> bool {
    FLAG_CLI.load(Ordering::SeqCst)
}

pub fn closed_reason(model: &str) -> Option<&'static str> {
    let by_settings = crate::config::with_settings_sources(|sources| sources.iter().any(|(_, source)| crate::classifier_rules::disables_auto_mode(source)));
    let circuit_broken = crate::config::growthbook_feature("tengu_auto_mode_config")
        .and_then(|config| config.get("enabled").and_then(Value::as_str).map(str::to_string))
        .as_deref()
        == Some("disabled");
    if by_settings {
        Some("auto mode disabled by settings")
    } else if circuit_broken {
        Some("auto mode is unavailable for your plan")
    } else if !crate::model::supports_auto_mode(model) {
        Some("auto mode unavailable for this model")
    } else {
        None
    }
}

// A write may still be settling in the watcher. Check the composed policy
// before committing the mode, not just when the next poll observes it.
pub fn managed_entry_disabled() -> bool {
    let current = crate::managed_settings::resolve().map(Value::Object);
    crate::config::with_settings_sources(|sources| managed_disabled(sources, current.as_ref()))
}

pub fn managed_disabled(sources: &[(String, Value)], current: Option<&Value>) -> bool {
    current.is_some_and(crate::classifier_rules::disables_auto_mode)
        || sources.iter().any(|(name, source)| name == "policySettings" && crate::classifier_rules::disables_auto_mode(source))
}

pub fn managed_entry_refusal() -> Option<&'static str> {
    managed_entry_disabled().then_some("auto mode disabled by settings")
}

pub fn entry_refusal(model: &str) -> Option<&'static str> {
    managed_entry_refusal().or_else(|| closed_reason(model))
}

pub fn approval_mode(mode: Mode) -> Mode {
    if mode == Mode::Auto && managed_entry_disabled() {
        super::note_auto_mode_left_by_settings();
        Mode::Manual
    } else {
        mode
    }
}
