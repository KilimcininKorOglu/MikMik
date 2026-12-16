use std::collections::HashSet;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::Value;

use super::notifications::{Notification, Priority, Segment, Tone};

fn segment(text: impl Into<String>, tone: Option<Tone>, dim: bool) -> Segment {
    Segment { text: text.into(), tone, dim, bold: false }
}

pub(super) const SUDO_NPM_INSTALL: &str = "sudo-npm-install";

const NO_PERMISSIONS: &str = "no_permissions";

fn update_record(record: &Value) -> Option<(&str, &str, &str)> {
    let text = |key: &str| record.get(key).and_then(Value::as_str);
    let nullable = |key: &str| matches!(record.get(key), Some(Value::Null | Value::String(_)));
    let path = text("path").filter(|path| matches!(*path, "npm-global" | "npm-local" | "native"))?;
    let outcome = text("outcome").filter(|outcome| matches!(*outcome, "success" | "failed"))?;
    let status = text("status")?;
    (text("timestamp").is_some() && text("version_from").is_some() && nullable("version_to") && nullable("error_code"))
        .then_some((path, outcome, status))
}

pub(super) fn last_update_result() -> Option<Value> {
    let text = std::fs::read_to_string(crate::updater::last_result_path()).ok()?;
    serde_json::from_str(&text).ok()
}

pub(super) fn sudo_npm_install(record: Option<&Value>, checks_disabled: bool, seen: u64) -> Option<Notification> {
    if seen >= 1 || checks_disabled {
        return None;
    }
    let (path, outcome, status) = update_record(record?)?;
    if path != "npm-global" || outcome != "failed" || status != NO_PERMISSIONS {
        return None;
    }
    let segments = vec![
        segment("Claude Code can't auto-update", Some(Tone::Warning), false),
        segment(" \u{b7} run `claude doctor`", None, true),
    ];
    Some(Notification::segments(SUDO_NPM_INSTALL, segments, Priority::High).timeout(Duration::from_secs(15)))
}

pub(super) const IDE_INSTALL_ERROR: &str = "ide-status-install-error";

pub(super) fn ide_install_error() -> Notification {
    Notification::text(IDE_INSTALL_ERROR, "couldn't install IDE extension \u{b7} /status for details", Some(Tone::Error), Priority::Medium)
}

const KEPT_AWAKE: &str = "kept-awake";

fn kept_awake(held_ms: u64) -> Notification {
    let held = super::bash_footer::duration_text(held_ms, true);
    Notification::text(KEPT_AWAKE, format!("Claude Code kept this computer awake for {held} while it worked \u{b7} /config to turn off"), None, Priority::Low)
}

/// Once a session, after a long working stretch held the computer awake
/// while `keepAwakeWhileWorking` is unset.
pub(super) fn kept_awake_notice() -> Option<Notification> {
    crate::sleep_inhibitor::take_kept_awake().map(kept_awake)
}

pub(super) fn marketplace_plugin_suggestion(plugin: &str) -> Notification {
    let segments = vec![
        segment(format!("plugin suggestion: {plugin}"), Some(Tone::Suggestion), false),
        segment(" \u{b7} /plugin", None, true),
    ];
    Notification::segments("marketplace-plugin-suggestion", segments, Priority::Low)
}

pub(super) fn usage_credits(name: &str, consented: bool, info_shown: &mut bool) -> Option<Notification> {
    if consented {
        if *info_shown {
            return None;
        }
        *info_shown = true;
        return Some(Notification::text("fable-credits-info", format!("{name} is drawing from usage credits"), None, Priority::Medium));
    }
    Some(Notification::text("fable-usage-credits", format!("Now using usage credits for {name}"), Some(Tone::Error), Priority::Immediate))
}

static CREDITS_INFO_SHOWN: Mutex<bool> = Mutex::new(false);

pub(super) fn usage_credit_notices() -> Vec<Notification> {
    let events = crate::fable_consent::take_overage_events();
    if events.is_empty() {
        return Vec::new();
    }
    let mut shown = CREDITS_INFO_SHOWN.lock().unwrap_or_else(|error| error.into_inner());
    events
        .iter()
        .filter_map(crate::fable_consent::credits_notice)
        .filter_map(|(name, consented)| usage_credits(&name, consented, &mut shown))
        .collect()
}

use crate::util::plural;

pub(super) fn sandbox_denies_on_another_host(denies: &[String], seen: &mut HashSet<String>) -> Option<Notification> {
    let added = denies.iter().any(|deny| !seen.contains(deny));
    seen.clear();
    seen.extend(denies.iter().cloned());
    if !added {
        return None;
    }
    let count = denies.len();
    let text = format!(
        "{count} sandbox deny {} on another computer {} not enforced \u{b7} /status",
        plural(count, "path", "paths"),
        plural(count, "is", "are")
    );
    Some(Notification::text("sandbox-denies-on-another-host", text, Some(Tone::Warning), Priority::Immediate).requeue_on_preempt())
}

static OTHER_HOST_DENIES: Mutex<Option<HashSet<String>>> = Mutex::new(None);

pub(super) fn sandbox_denies_notice() -> Option<Notification> {
    let policy = crate::sandbox::Policy::session();
    let denies: &[String] = if policy.active() { &policy.denies_on_another_host } else { &[] };
    let mut seen = OTHER_HOST_DENIES.lock().unwrap_or_else(|error| error.into_inner());
    sandbox_denies_on_another_host(denies, seen.get_or_insert_with(HashSet::new))
}

pub(super) const TEAMMATE_AUTO_FALLBACK: &str = "teammate-auto-fallback";

pub(super) fn teammate_auto_fallback(in_iterm2: bool) -> Notification {
    let hint = if in_iterm2 {
        "To force iTerm2 panes, set teammateMode: \"iterm2\" in settings and enable the iTerm2 Python API (Preferences > General > Magic)."
    } else {
        "To use terminal panes, set teammateMode: \"tmux\" in settings."
    };
    let text = format!("couldn't open a teammate pane, so the teammate is running in this session instead. {hint}");
    Notification::text(TEAMMATE_AUTO_FALLBACK, text, Some(Tone::Warning), Priority::High)
}

pub(super) fn teammate_auto_fallback_notice() -> Option<Notification> {
    crate::teams::panes::take_fallback_notice().map(teammate_auto_fallback)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_teammate_fallback_names_the_way_to_panes() {
        let tmux = teammate_auto_fallback(false);
        assert_eq!(tmux.key, "teammate-auto-fallback");
        assert_eq!(
            tmux.plain(),
            "couldn't open a teammate pane, so the teammate is running in this session instead. To use terminal panes, set teammateMode: \"tmux\" in settings."
        );
        assert_eq!(tmux.segments[0].tone, Some(Tone::Warning));
        assert_eq!(tmux.priority, Priority::High);
        assert_eq!(tmux.timeout, super::super::notifications::DEFAULT_TIMEOUT);
        let iterm = teammate_auto_fallback(true);
        assert!(iterm.plain().ends_with(
            "instead. To force iTerm2 panes, set teammateMode: \"iterm2\" in settings and enable the iTerm2 Python API (Preferences > General > Magic)."
        ));
    }

    fn record(path: &str, outcome: &str, status: &str) -> Value {
        json!({
            "timestamp": "2026-12-01T00:00:00.000Z",
            "path": path,
            "outcome": outcome,
            "status": status,
            "version_from": "2.1.337",
            "version_to": null,
            "error_code": null,
        })
    }

    #[test]
    fn a_global_npm_install_that_could_not_update_says_so_once() {
        let failed = record("npm-global", "failed", "no_permissions");
        let note = sudo_npm_install(Some(&failed), false, 0).expect("the notice");
        assert_eq!(note.key, "sudo-npm-install");
        assert_eq!(note.plain(), "Claude Code can't auto-update \u{b7} run `claude doctor`");
        assert_eq!(note.segments[0].tone, Some(Tone::Warning));
        assert!(note.segments[1].dim);
        assert_eq!(note.priority, Priority::High);
        assert_eq!(note.timeout, Duration::from_secs(15));
        assert!(note.is_warning());
        assert!(sudo_npm_install(Some(&failed), false, 1).is_none());
        assert!(sudo_npm_install(Some(&failed), true, 0).is_none());
    }

    #[test]
    fn only_a_failed_global_npm_update_for_permissions_counts() {
        for (path, outcome, status) in [
            ("native", "failed", "no_permissions"),
            ("npm-local", "failed", "no_permissions"),
            ("npm-global", "failed", "install_failed"),
            ("npm-global", "success", "no_permissions"),
        ] {
            assert!(sudo_npm_install(Some(&record(path, outcome, status)), false, 0).is_none(), "{path} {outcome} {status}");
        }
        assert!(sudo_npm_install(None, false, 0).is_none());
        let mut partial = record("npm-global", "failed", "no_permissions");
        partial.as_object_mut().unwrap().remove("version_to");
        assert!(sudo_npm_install(Some(&partial), false, 0).is_none());
        let unknown = record("homebrew", "failed", "no_permissions");
        assert!(sudo_npm_install(Some(&unknown), false, 0).is_none());
    }

    #[test]
    fn the_ide_install_error_is_a_medium_error() {
        let note = ide_install_error();
        assert_eq!(note.key, "ide-status-install-error");
        assert_eq!(note.plain(), "couldn't install IDE extension \u{b7} /status for details");
        assert_eq!(note.segments[0].tone, Some(Tone::Error));
        assert_eq!(note.priority, Priority::Medium);
    }

    #[test]
    fn the_kept_awake_notice_names_the_held_time_and_how_to_turn_it_off() {
        let note = kept_awake(725_000);
        assert_eq!(note.key, "kept-awake");
        assert_eq!(note.plain(), "Claude Code kept this computer awake for 12m 5s while it worked \u{b7} /config to turn off");
        assert!(!note.is_warning());
        assert_eq!(kept_awake(3_600_000).plain(), "Claude Code kept this computer awake for 1h while it worked \u{b7} /config to turn off");
    }

    #[test]
    fn the_plugin_suggestion_names_the_plugin_and_where_to_get_it() {
        let note = marketplace_plugin_suggestion("stripe-tools@acme");
        assert_eq!(note.key, "marketplace-plugin-suggestion");
        assert_eq!(note.plain(), "plugin suggestion: stripe-tools@acme \u{b7} /plugin");
        assert_eq!(note.segments[0].tone, Some(Tone::Suggestion));
        assert!(note.segments[1].dim);
        assert_eq!(note.priority, Priority::Low);
        assert!(!note.is_warning());
    }

    #[test]
    fn credits_without_consent_warn_every_time_and_with_it_inform_once() {
        let mut shown = false;
        for _ in 0..2 {
            let warning = usage_credits("Fable 5", false, &mut shown).expect("a warning each time");
            assert_eq!(warning.key, "fable-usage-credits");
            assert_eq!(warning.plain(), "Now using usage credits for Fable 5");
            assert_eq!(warning.segments[0].tone, Some(Tone::Error));
            assert_eq!(warning.priority, Priority::Immediate);
        }
        assert!(!shown);
        let info = usage_credits("Fable 5", true, &mut shown).expect("the first consented answer");
        assert_eq!(info.key, "fable-credits-info");
        assert_eq!(info.plain(), "Fable 5 is drawing from usage credits");
        assert_eq!(info.segments[0].tone, None);
        assert_eq!(info.priority, Priority::Medium);
        assert!(usage_credits("Fable 5", true, &mut shown).is_none());
    }

    #[test]
    fn a_new_deny_on_another_computer_counts_them_all() {
        let mut seen = HashSet::new();
        let one = vec!["read deny \"/net/files/secrets\" from projectSettings".to_string()];
        let note = sandbox_denies_on_another_host(&one, &mut seen).expect("a new entry");
        assert_eq!(note.key, "sandbox-denies-on-another-host");
        assert_eq!(note.plain(), "1 sandbox deny path on another computer is not enforced \u{b7} /status");
        assert_eq!(note.priority, Priority::Immediate);
        assert!(note.requeue_on_preempt);
        assert!(note.is_warning());
        assert!(sandbox_denies_on_another_host(&one, &mut seen).is_none());
        let two = vec![one[0].clone(), "write deny \"/net/files/out\" from localSettings".to_string()];
        let note = sandbox_denies_on_another_host(&two, &mut seen).expect("a second entry");
        assert_eq!(note.plain(), "2 sandbox deny paths on another computer are not enforced \u{b7} /status");
        assert!(sandbox_denies_on_another_host(&[], &mut seen).is_none());
        assert!(sandbox_denies_on_another_host(&one, &mut seen).is_some());
    }
}
