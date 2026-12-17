use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use serde_json::Value;

use super::{names, Bucket, Credentials, Probe};

const SETTING: &str = "syncClaudeAiSkills";
const POLICY: &str = "allow_account_skills_sync";
const FLAG: &str = "tengu_claudeai_skills_sync_enabled";

static VETOED: AtomicBool = AtomicBool::new(false);
static ACCOUNT_ENABLED: AtomicBool = AtomicBool::new(false);

fn env_set(name: &str) -> bool {
    crate::runtime_env::var(name).is_ok_and(|value| !value.is_empty())
}

fn requested() -> bool {
    crate::env_registry::env_bool("CLAUDE_CODE_SYNC_SKILLS")
}

fn remote_workspace() -> bool {
    crate::env_registry::env_bool("CLAUDE_CODE_REMOTE")
}

fn essential_traffic_only() -> bool {
    crate::env_registry::js_truthy("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC")
}

pub(super) fn tier_in_play() -> bool {
    let plugin_only = crate::config::settings_sources().iter().find(|(source, _)| source == "policySettings").is_some_and(|(_, policy)| {
        match policy.get("strictPluginOnlyCustomization") {
            Some(Value::Bool(on)) => *on,
            Some(Value::Array(surfaces)) => surfaces.iter().any(|surface| surface == "skills"),
            _ => false,
        }
    });
    !plugin_only && !(crate::config::safe_mode() || crate::config::bare_session()) && crate::config::setting_source_enabled("userSettings")
}

fn switched_off() -> bool {
    crate::config::settings_sources().iter().any(|(_, settings)| settings.get(SETTING) == Some(&Value::Bool(false)))
}

fn policy_denies() -> bool {
    matches!(crate::policy_limits::deny_kind(POLICY), Some(crate::policy_limits::DenyKind::OrgDenied | crate::policy_limits::DenyKind::Latched))
}

fn veto() -> bool {
    let project_file = crate::plugin_market::cwd().join(".claude").join("settings.json");
    let unparsed = crate::settings_errors::all()
        .iter()
        .any(|error| error.severity == crate::managed_settings::SettingsSeverity::Fatal && std::path::Path::new(&error.file) != project_file);
    switched_off() || policy_denies() || crate::managed_settings::policy_unreadable() || unparsed
}

pub(super) fn sync_off() -> bool {
    switched_off() || policy_denies()
}

fn sync_off_reason() -> String {
    "Skills sync is off (a setting or the organization's policy).".into()
}

pub(super) fn remove_hooks(roots: &std::collections::HashSet<std::path::PathBuf>, reason: &str) -> usize {
    let removed = crate::hooks::remove_skill_roots(roots);
    if removed > 0 {
        crate::skills::debug_log_line(&format!("Hooks of synced skills removed: {removed}. {reason}"));
    }
    removed
}

pub(crate) fn refresh_veto() {
    let vetoed = veto();
    VETOED.store(vetoed, Ordering::Relaxed);
    if vetoed && sync_off() {
        remove_hooks(&crate::hooks::skill_roots_under(&super::synced_root()), &sync_off_reason());
    }
}

pub(crate) fn sync_vetoed() -> bool {
    VETOED.load(Ordering::Relaxed)
}

fn claude_ai_source() -> bool {
    crate::claudeai_plugins::claude_ai_sign_in()
}

fn account_tier() -> bool {
    !switched_off()
        && tier_in_play()
        && crate::tips::provider() == "firstParty"
        && !env_set("ANTHROPIC_UNIX_SOCKET")
        && !remote_workspace()
        && claude_ai_source()
        && !essential_traffic_only()
        && crate::policy_limits::allowed(POLICY)
        && crate::config::growthbook_feature(FLAG) == Some(Value::Bool(true))
}

pub(crate) fn account_sync() -> bool {
    refresh_veto();
    let enabled = account_tier() && !sync_vetoed();
    ACCOUNT_ENABLED.store(enabled, Ordering::Relaxed);
    enabled
}

pub(super) fn may_sync() -> bool {
    !sync_vetoed() && (requested() || ACCOUNT_ENABLED.load(Ordering::Relaxed))
}

pub(super) fn launch_allows(get: crate::env_registry::Getter<'_>) -> bool {
    crate::env_registry::env_bool_in(get, "CLAUDE_CODE_SYNC_SKILLS")
        && !crate::env_registry::env_str_in(get, "ANTHROPIC_UNIX_SOCKET").is_some_and(|socket| !socket.is_empty())
        && !crate::env_registry::env_bool_in(get, "CLAUDE_CODE_REMOTE")
}

pub(crate) fn interactive_gate() -> bool {
    launch_allows(&crate::env_registry::process_env) && may_sync() && tier_in_play()
}

pub(crate) fn print_gate() -> bool {
    refresh_veto();
    requested() && !sync_vetoed() && tier_in_play()
}

fn uuid(text: Option<String>) -> Option<String> {
    text.filter(|text| names::is_uuid(text))
}

fn account_field(key: &str) -> Option<String> {
    crate::config::global_oauth_account().and_then(|account| account.get(key).and_then(Value::as_str).map(str::to_string))
}

fn organization() -> Option<String> {
    uuid(crate::env_registry::env_str("CLAUDE_CODE_ORGANIZATION_UUID").or_else(|| account_field("organizationUuid")))
}

fn stored_bucket() -> Option<String> {
    let org = organization()?;
    let account = uuid(account_field("accountUuid"))?;
    Some(names::bucket(&org, Some(&account)))
}

pub(super) fn current_bucket() -> Option<Bucket> {
    let org = organization()?;
    let env_account = || uuid(crate::env_registry::env_str("CLAUDE_CODE_ACCOUNT_UUID"));
    let name = if env_set("CLAUDE_CODE_OAUTH_TOKEN") || env_set("CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR") {
        names::bucket(&org, env_account().as_deref())
    } else if crate::oauth::load().is_some_and(|stored| !stored.access_token.is_empty()) {
        stored_bucket()?
    } else if claude_ai_source() {
        return None;
    } else {
        names::bucket(&org, env_account().as_deref())
    };
    let shared = stored_bucket().as_deref() == Some(name.as_str());
    Some(Bucket { name, shared })
}

pub(super) struct SessionProbe;

impl Probe for SessionProbe {
    fn gate_open(&self) -> bool {
        may_sync() && tier_in_play()
    }

    fn policy_pending(&self) -> bool {
        matches!(crate::policy_limits::deny_kind(POLICY), Some(crate::policy_limits::DenyKind::CacheMiss | crate::policy_limits::DenyKind::RouteMissing))
    }

    fn bucket(&self) -> Option<Bucket> {
        current_bucket()
    }

    fn credentials(&self) -> Option<Credentials> {
        Some(Credentials { token: crate::cloud::claude_ai_token().filter(|token| !token.is_empty())?, org: organization()? })
    }

    fn traffic_held(&self) -> Option<&'static str> {
        if essential_traffic_only() {
            return Some("essential-traffic-only");
        }
        (crate::tips::provider() != "firstParty").then_some("data-residency")
    }

    fn flag(&self, name: &str) -> Option<Value> {
        crate::config::growthbook_feature(name)
    }

    fn idle_for(&self, ms: i64) -> bool {
        let since_interaction = crate::notify::last_interaction().elapsed().as_millis() as i64;
        super::activity::idle_for(ms, crate::plugin_watch::turn_running(), since_interaction, super::activity::last_api_completion_ms(), super::store::now_ms())
    }

    fn background_work(&self) -> bool {
        super::activity::background_work()
    }

    fn activity(&self) -> (Instant, u64) {
        (crate::notify::last_interaction(), super::activity::work_starts())
    }
}
