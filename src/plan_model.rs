use parking_lot::RwLock;

use crate::permissions::Mode;
use crate::tools::Runtime;

const OPUS_CONTEXT_LIMIT: u64 = 200_000;

static SETTING: RwLock<Option<String>> = parking_lot::const_rwlock(None);

pub(crate) fn set_setting(model: Option<&str>) {
    *SETTING.write() = model.map(str::to_string);
}

pub(crate) fn setting() -> Option<String> {
    SETTING.read().clone()
}

pub(crate) fn setting_upgrades() -> bool {
    SETTING.read().as_deref().and_then(upgrade).is_some()
}

#[derive(Clone, Copy, PartialEq)]
enum Upgrade {
    Opus,
    Sonnet,
}

fn upgrade(setting: &str) -> Option<Upgrade> {
    match setting {
        "opusplan" | "opusplan[1m]" => Some(Upgrade::Opus),
        "haiku" => Some(Upgrade::Sonnet),
        _ => None,
    }
}

fn family(alias: &str) -> String {
    crate::agent::family_default(alias).unwrap_or_else(|| crate::agent::resolve_model_alias(alias))
}

pub(crate) fn long_context_opt_in(model: &str) -> bool {
    crate::tips::provider() == "firstParty"
        && crate::config::env_flag("CLAUDE_CODE_DISABLE_1M_CONTEXT") != Some(true)
        && crate::agent::one_m_via_beta(model)
}

pub(crate) fn resolve(mode: Mode, base: &str, exceeds_200k: bool) -> String {
    let setting = SETTING.read().clone();
    resolve_with(setting.as_deref(), mode, base, exceeds_200k)
}

pub(crate) fn resolve_with(setting: Option<&str>, mode: Mode, base: &str, exceeds_200k: bool) -> String {
    if mode != Mode::Plan {
        return base.to_string();
    }
    let Some(setting) = setting else {
        return base.to_string();
    };
    let upgrade = match upgrade(setting) {
        None => return base.to_string(),
        Some(Upgrade::Opus) if exceeds_200k => return base.to_string(),
        Some(upgrade) => upgrade,
    };
    let wide = setting == "opusplan[1m]";
    let target = target(upgrade, wide);
    if crate::model::access::permitted(&target) && !crate::model::access::entitlement_refused(&target) {
        return target;
    }
    permitted_instead(upgrade, wide).unwrap_or_else(|| base.to_string())
}

fn target(upgrade: Upgrade, wide: bool) -> String {
    if upgrade == Upgrade::Sonnet {
        return family("sonnet");
    }
    let opus = family("opus");
    if wide || long_context_opt_in(&opus) {
        format!("{}[1m]", opus.trim_end_matches("[1m]"))
    } else {
        opus
    }
}

/// The newest model of the same family that the organization permits.
fn permitted_instead(upgrade: Upgrade, wide: bool) -> Option<String> {
    let (what, family_name, alias) = match upgrade {
        Upgrade::Opus => ("opusplan upgrade", "Opus", if wide { "opus[1m]" } else { "opus" }),
        Upgrade::Sonnet => ("haiku plan upgrade", "Sonnet", "sonnet"),
    };
    let stepped = crate::model::access::step_down(alias);
    let instead = if stepped.is_some() { format!("the newest permitted {family_name}") } else { "the resting model".to_string() };
    warn_once(format!(
        "Plan mode: the {what} model is not permitted by the org model restrictions (availableModels, deniedModels or model_access entitlement); planning uses {instead} instead"
    ));
    stepped
}

fn warn_once(message: String) {
    static WARNED: parking_lot::Mutex<Vec<String>> = parking_lot::const_mutex(Vec::new());
    let mut warned = WARNED.lock();
    if !warned.contains(&message) {
        crate::skills::debug_log_line(&message);
        warned.push(message);
    }
}

pub(crate) fn for_main(rt: &Runtime, base: &str) -> String {
    let mode = rt.policy.lock().unwrap_or_else(|error| error.into_inner()).mode;
    if mode != Mode::Plan {
        return base.to_string();
    }
    let last_tokens = rt.session.lock().ok()
        .and_then(|guard| guard.as_ref().map(|session| session.record.last_usage_tokens))
        .unwrap_or(0);
    resolve(mode, base, last_tokens > OPUS_CONTEXT_LIMIT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_mode_upgrades_the_configured_alias() {
        set_setting(Some("opusplan"));
        assert_eq!(resolve(Mode::Manual, "claude-sonnet-5-5", false), "claude-sonnet-5-5");
        assert_eq!(resolve(Mode::Plan, "claude-sonnet-5-5", true), "claude-sonnet-5-5");
        assert!(resolve(Mode::Plan, "claude-sonnet-5-5", false).starts_with("claude-opus"));
        set_setting(Some("sonnet"));
        assert_eq!(resolve(Mode::Plan, "claude-sonnet-5-5", false), "claude-sonnet-5-5");
        set_setting(None);
    }
}

#[cfg(test)]
#[path = "plan_model_compact_tests.rs"]
mod compact_tests;
