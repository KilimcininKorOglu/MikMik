use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub(crate) enum Mode {
    Disabled { reason: String },
    Bundle { cause: &'static str, label: Option<&'static str>, whole_transcript: bool },
    Post,
}

fn environment_refusal(command: &str) -> Option<String> {
    let variable = ["DISABLE_FEEDBACK_COMMAND", "DISABLE_BUG_COMMAND"]
        .into_iter()
        .find(|key| crate::config::env_flag(key) == Some(true))
        .or_else(|| crate::config::essential_traffic_only().then_some("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC"))?;
    Some(format!("{command} has been disabled via the {variable} environment variable"))
}

static REFUSAL: LazyLock<Mutex<Option<(String, Instant)>>> = LazyLock::new(|| Mutex::new(None));

fn principal() -> Option<String> {
    crate::oauth::load().map(|credentials| crate::transcript::digest16(&credentials.access_token))
}

pub(crate) fn record_policy_refusal() {
    if let Some(principal) = principal() {
        *REFUSAL.lock().unwrap() = Some((principal, Instant::now()));
    }
}

pub(crate) fn local_save_allowed() -> bool {
    if environment_refusal("/feedback").is_some() || crate::tips::provider() != "firstParty" {
        return false;
    }
    let Some(principal) = principal() else { return false };
    REFUSAL.lock().unwrap().as_ref().is_some_and(|(recorded, at)| {
        *recorded == principal && at.elapsed() < Duration::from_secs(7 * 24 * 60 * 60)
            && crate::policy_limits::allowed("allow_product_feedback")
    })
}

pub(crate) fn environment_disabled() -> bool {
    environment_refusal("/feedback").is_some()
}

fn entrypoint_allows() -> bool {
    const REMOTE: &[&str] = &[
        "remote", "remote_baku", "remote_cowork", "remote_trigger", "remote_cowork_trigger", "remote_aibo",
        "remote_aibo_trigger", "remote_desktop", "remote_mobile", "remote_projects", "claude_in_slack",
        "claude-in-slack", "claude-in-teams",
    ];
    let entrypoint = crate::runtime_env::var("CLAUDE_CODE_ENTRYPOINT").unwrap_or_default();
    !REMOTE.contains(&entrypoint.as_str()) && !crate::builtin_agents::sdk_entrypoint()
}

pub(crate) fn drafts_enabled(cwd: &std::path::Path, mode: &Mode) -> bool {
    !matches!(mode, Mode::Disabled { .. } | Mode::Bundle { cause: "gateway" | "provider", .. })
        && entrypoint_allows()
        && crate::tips::provider() == "firstParty"
        && crate::env_registry::env_tri("CLAUDE_CODE_SEND_FEEDBACK") != Some(false)
        && crate::config::growthbook_feature("tengu_juniper_relay") == Some(serde_json::Value::Bool(true))
        && crate::config::skills_settings(cwd).get("feedbackDrafts").and_then(serde_json::Value::as_str) != Some("off")
}

pub(crate) fn refusal(command: &str) -> Option<String> {
    environment_refusal(command).or_else(|| {
        (!crate::policy_limits::allowed("allow_product_feedback")).then(|| {
            let mut reason = format!("{command} is disabled by your organization's policy.");
            if crate::policy_limits::taints().is_empty() {
                reason.push_str(" To report a bug, open an issue at https://github.com/anthropics/claude-code/issues. Issues are public, so leave out anything confidential.");
            }
            reason
        })
    })
}

pub(crate) fn policy_cache_miss() -> bool {
    environment_refusal("/feedback").is_none()
        && crate::policy_limits::deny_kind("allow_product_feedback") == Some(crate::policy_limits::DenyKind::CacheMiss)
}

pub(crate) fn select(command: &str) -> Mode {
    let switched = command == "/share" && crate::config::share_bundle_enabled();
    let explicit_full = command == "/share" && crate::env_registry::env_bool("CLAUDE_CODE_ENABLE_SHARE_BUNDLE");
    let disabled = refusal(command);
    if let Some(reason) = disabled {
        if switched && local_save_allowed() {
            return Mode::Bundle { cause: "share_switch", label: None, whole_transcript: true };
        }
        return Mode::Disabled { reason };
    }
    if crate::org_state::residency_restricted() {
        return Mode::Disabled { reason: "Nothing was sent: this session has held a conversation from an organization whose policy disables using it outside that organization. To go on, you can sign in to that organization with no API key or token set in its place, or restart Claude Code.".to_string() };
    }
    if crate::org_state::hybrid_organization() {
        return Mode::Bundle { cause: "hybrid_organization", label: None, whole_transcript: explicit_full };
    }
    let label = match crate::tips::provider() {
        "bedrock" => Some("Amazon Bedrock"),
        "vertex" => Some("Vertex AI"),
        "foundry" => Some("Microsoft Foundry"),
        "anthropicAws" => Some("Claude Platform on AWS"),
        "anthropicGoogleCloud" => Some("Claude Platform on Google Cloud"),
        "mantle" => Some("Amazon Bedrock (Mantle)"),
        "gateway" => Some("an API gateway"),
        _ => None,
    };
    if let Some(label) = label {
        return Mode::Bundle { cause: "provider", label: Some(label), whole_transcript: explicit_full };
    }
    if let Some((cause, label)) = credential_lane() {
        return Mode::Bundle { cause, label: Some(label), whole_transcript: explicit_full };
    }
    if switched {
        return Mode::Bundle { cause: "share_switch", label: None, whole_transcript: true };
    }
    Mode::Post
}

fn credential_lane() -> Option<(&'static str, &'static str)> {
    let base = crate::runtime_env::var("ANTHROPIC_BASE_URL").ok().filter(|s| !s.is_empty());
    let gateway = base.as_deref().is_some_and(|base| !reqwest::Url::parse(base).is_ok_and(|url| url.host_str() == Some("api.anthropic.com")));
    let key = crate::runtime_env::var("ANTHROPIC_API_KEY").ok().filter(|key| !key.is_empty()).or_else(crate::oauth::stored_api_key);
    if crate::oauth::load().is_some() {
        return None;
    }
    match key {
        Some(key) => {
            let key = key.trim();
            (gateway && !key.starts_with("sk-ant-") && !(key.starts_with("sk-") && key.len() == 89 && key[3..].bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')))
                .then_some(("gateway", "an API gateway"))
        }
        None if gateway => Some(("gateway", "an API gateway")),
        None => Some(("no_creds", "no Anthropic credentials")),
    }
}

pub(crate) fn post_available() -> bool {
    refusal("/feedback").is_none() && crate::tips::provider() == "firstParty" && credential_lane().is_none()
}
