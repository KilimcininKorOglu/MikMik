use parking_lot::RwLock;

use crate::permissions::Mode;
use crate::tools::Runtime;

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

pub(crate) fn resolve(mode: Mode, base: &str) -> String {
    // A refusal moved the whole session to `base`, plan mode included.
    if crate::refusal_fallback::switched_from(base).is_some() {
        return base.to_string();
    }
    resolve_with(setting().as_deref(), mode, base)
}

/// The model of a turn in `mode`. The length of the conversation has no part in
/// it: `opusplan` plans with Opus and executes with Sonnet, always.
pub(crate) fn resolve_with(setting: Option<&str>, mode: Mode, base: &str) -> String {
    if mode != Mode::Plan {
        return base.to_string();
    }
    let Some(setting) = setting else {
        return base.to_string();
    };
    let Some(upgrade) = upgrade(setting) else {
        return base.to_string();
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
    resolve(mode, base)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_mode_upgrades_the_configured_alias() {
        set_setting(Some("opusplan"));
        assert_eq!(resolve(Mode::Manual, "claude-sonnet-5-5"), "claude-sonnet-5-5");
        assert!(resolve(Mode::Plan, "claude-sonnet-5-5").starts_with("claude-opus"));
        set_setting(Some("sonnet"));
        assert_eq!(resolve(Mode::Plan, "claude-sonnet-5-5"), "claude-sonnet-5-5");
        set_setting(None);
    }

    #[tokio::test]
    async fn plan_mode_runs_opus_however_long_the_conversation_is() {
        if !crate::runtime_env::alone("plan_model::tests::plan_mode_runs_opus_however_long_the_conversation_is") {
            return;
        }
        let dir = crate::util::test_kit::scratch("plan-model");
        crate::runtime_env::set_var("CLAUDE_CONFIG_DIR", &dir);
        let rt = Runtime::for_test_session(&dir);
        let mut session = crate::session::Session::create(&dir, "claude-sonnet-5-5", None, None).unwrap();
        session.record.last_usage_tokens = 900_000;
        *rt.session.lock().unwrap() = Some(session);

        for setting in ["opusplan", "opusplan[1m]"] {
            set_setting(Some(setting));
            rt.policy.lock().unwrap().mode = Mode::Plan;
            let planning = for_main(&rt, "claude-sonnet-5-5");
            assert!(planning.starts_with("claude-opus"), "{setting} plans with {planning}");
            rt.policy.lock().unwrap().mode = Mode::Default;
            assert_eq!(for_main(&rt, "claude-sonnet-5-5"), "claude-sonnet-5-5", "{setting} executes with Sonnet");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
#[path = "plan_model_compact_tests.rs"]
mod compact_tests;

#[cfg(test)]
#[path = "plan_model_fallback_tests.rs"]
mod fallback_tests;

#[cfg(test)]
#[path = "plan_model_switch_tests.rs"]
mod switch_tests;
