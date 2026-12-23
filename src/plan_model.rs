use std::sync::atomic::{AtomicBool, Ordering};

use parking_lot::RwLock;

use crate::permissions::Mode;
use crate::tools::Runtime;

static SETTING: RwLock<Option<String>> = parking_lot::const_rwlock(None);

/// The user declined the plan model, so the execution model plans too until the
/// next choice of a model.
static DECLINED: AtomicBool = AtomicBool::new(false);

pub(crate) fn set_setting(model: Option<&str>) {
    *SETTING.write() = model.map(str::to_string);
    DECLINED.store(false, Ordering::SeqCst);
}

pub(crate) fn setting() -> Option<String> {
    SETTING.read().clone()
}

pub(crate) fn setting_upgrades() -> bool {
    SETTING.read().as_deref().and_then(planner).is_some()
}

pub(crate) fn decline() {
    DECLINED.store(true, Ordering::SeqCst);
}

/// A model setting that plans with one family and executes with another.
pub(crate) struct Pair {
    pub setting: &'static str,
    pub label: &'static str,
    pub plan: &'static str,
    pub run: &'static str,
}

const PAIRS: [Pair; 3] = [
    Pair { setting: "opusplan", label: "Opus Plan", plan: "opus", run: "sonnet" },
    Pair { setting: "fableplan", label: "Fable Plan", plan: "fable", run: "opus" },
    Pair { setting: "fablesonnet", label: "Fable Plan with Sonnet", plan: "fable", run: "sonnet" },
];

/// The pair that `setting` names, in lower case and without `[1m]`.
pub(crate) fn pair(setting: &str) -> Option<&'static Pair> {
    PAIRS.iter().find(|pair| pair.setting == setting)
}

impl Pair {
    pub(crate) fn uses(&self, family: &str) -> bool {
        self.plan == family || self.run == family
    }
}

struct Planner {
    name: &'static str,
    family: &'static str,
    wide: bool,
}

fn planner(setting: &str) -> Option<Planner> {
    let lower = setting.trim().to_ascii_lowercase();
    let base = lower.strip_suffix("[1m]").unwrap_or(&lower);
    if let Some(pair) = pair(base) {
        return Some(Planner { name: pair.setting, family: pair.plan, wide: base != lower });
    }
    (lower == "haiku").then_some(Planner { name: "haiku plan", family: "sonnet", wide: false })
}

/// The family that plans under `setting`, when that is not the execution model.
pub(crate) fn plan_family(setting: &str) -> Option<&'static str> {
    planner(setting).filter(|_| !DECLINED.load(Ordering::SeqCst)).map(|planner| planner.family)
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
    if DECLINED.load(Ordering::SeqCst) || crate::refusal_fallback::switched_from(base).is_some() {
        return base.to_string();
    }
    resolve_with(setting().as_deref(), mode, base)
}

/// The model of a turn in `mode`. The length of the conversation has no part in
/// it: a setting of `PAIRS` plans with one family and executes with the other,
/// always.
pub(crate) fn resolve_with(setting: Option<&str>, mode: Mode, base: &str) -> String {
    if mode != Mode::Plan {
        return base.to_string();
    }
    let Some(planner) = setting.and_then(planner) else {
        return base.to_string();
    };
    let target = target(&planner);
    if crate::model::access::permitted(&target) && !crate::model::access::entitlement_refused(&target) {
        return target;
    }
    permitted_instead(&planner).unwrap_or_else(|| base.to_string())
}

fn target(planner: &Planner) -> String {
    let model = family(planner.family);
    if planner.wide || pair(planner.name).is_some() && long_context_opt_in(&model) {
        format!("{}[1m]", model.trim_end_matches("[1m]"))
    } else {
        model
    }
}

/// The newest model of the same family that the organization permits.
fn permitted_instead(planner: &Planner) -> Option<String> {
    let Planner { name, family, wide } = planner;
    let stepped = crate::model::access::step_down(&format!("{family}{}", if *wide { "[1m]" } else { "" }));
    let instead = if stepped.is_some() {
        format!("the newest permitted {}", crate::model::family_label(family))
    } else {
        "the resting model".to_string()
    };
    warn_once(format!(
        "Plan mode: the {name} upgrade model is not permitted by the org model restrictions (availableModels, deniedModels or model_access entitlement); planning uses {instead} instead"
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
#[path = "plan_model_pair_tests.rs"]
mod pair_tests;

#[cfg(test)]
#[path = "plan_model_switch_tests.rs"]
mod switch_tests;
