use std::collections::BTreeSet;
use std::sync::{LazyLock, Mutex};
use serde_json::Value;

#[derive(Default)]
struct State {
    history: BTreeSet<String>,
    hybrid_process: BTreeSet<String>,
    hybrid_session: BTreeSet<String>,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| Mutex::new(State::default()));

fn insert_org(set: &mut BTreeSet<String>, value: Option<&Value>) {
    if let Some(id) = value.and_then(Value::as_str).filter(|id| !id.is_empty()) {
        set.insert(id.to_lowercase());
    }
}

impl State {
    fn restore(&mut self, records: &[Value]) {
        self.hybrid_session.clear();
        for row in records {
            match row.get("type").and_then(Value::as_str) {
                Some("hybrid-organization") => insert_org(&mut self.hybrid_session, row.get("organizationUuid")),
                Some("attachment") if row.pointer("/attachment/type").and_then(Value::as_str) == Some("credential_org") => {
                    insert_org(&mut self.history, row.pointer("/attachment/organizationUuid"));
                }
                Some("system") if row.get("subtype").and_then(Value::as_str) == Some("compact_boundary") => {
                    if let Some(orgs) = row.pointer("/compactMetadata/preCompactOrganizations").and_then(Value::as_array) {
                        for org in orgs { insert_org(&mut self.history, Some(org)); }
                    }
                }
                _ => {}
            }
        }
    }

    fn hybrid(&self) -> bool {
        !self.hybrid_process.is_empty() || !self.hybrid_session.is_empty()
    }
}

pub fn uuid(value: &str) -> Option<String> {
    let groups: Vec<&str> = value.split('-').collect();
    let shape = [8usize, 4, 4, 4, 12];
    (groups.len() == shape.len()
        && groups.iter().zip(shape).all(|(group, len)| group.len() == len && group.bytes().all(|b| b.is_ascii_hexdigit())))
    .then(|| value.to_lowercase())
}

fn host_hybrid_organization() -> Option<String> {
    if crate::runtime_env::var("CLAUDE_CODE_ENTRYPOINT").as_deref() != Ok("claude-desktop-3p") {
        return None;
    }
    uuid(&crate::runtime_env::var("CLAUDE_CODE_HOST_HYBRID_ORGANIZATION_UUID").ok()?)
}

fn stored_hybrid_organization() -> Option<String> {
    let credentials = crate::oauth::read_credentials();
    let sign_in = credentials.get("hybridOauth")?;
    let environment = sign_in.get("oauthEnvironment").and_then(Value::as_str);
    let belongs = match environment {
        None => sign_in.get("clientId").and_then(Value::as_str) == Some("c3f71dda-0569-4c4c-8f90-b299477e9f37"),
        Some(name) => name == oauth_environment_suffix(),
    };
    if !belongs { return None; }
    uuid(sign_in.get("organizationUuid")?.as_str()?)
}

pub fn oauth_environment_suffix() -> &'static str {
    if crate::config::env_set("CLAUDE_CODE_CUSTOM_OAUTH_URL") { "-custom-oauth" } else { "" }
}

fn live_hybrid_organization() -> Option<String> {
    host_hybrid_organization().or_else(stored_hybrid_organization)
}

pub fn note_live_hybrid_organization() {
    if let Some(id) = stored_hybrid_organization() {
        STATE.lock().unwrap().hybrid_process.insert(id);
    }
}

/// Why managed settings forbid the organization of the current login, if they do.
pub async fn org_pin_refusal() -> Option<String> {
    let required = match crate::managed_settings::pinned_orgs() {
        Ok(Some(required)) => required,
        Ok(None) | Err(_) => return None,
    };
    if required.is_empty() {
        return Some(
            "forceLoginOrgUUID in managed settings is set to an empty array.\nNo organizations are permitted. This is almost certainly a misconfiguration.\nContact your administrator."
                .into(),
        );
    }
    if !crate::mcp_login::first_party_provider() {
        return None;
    }
    let wanted = if required.len() == 1 {
        format!("organization {}", required[0])
    } else {
        format!("one of these organizations: {}", required.join(", "))
    };
    match crate::oauth::organization_uuid().await {
        None => Some(format!(
            "Unable to verify organization for the current authentication token.\nThis machine requires {wanted} but the token could not be validated.\nThis may be a network error, or the token may have been revoked.\nTry again, or run: mikmik auth login"
        )),
        Some(org) if required.contains(&org) => None,
        Some(org) => Some(format!(
            "Your authentication token belongs to organization {org},\nbut this machine requires {wanted}.\n\nLog in with a permitted organization: mikmik auth login"
        )),
    }
}

pub fn restore(records: &[Value]) {
    STATE.lock().unwrap().restore(records);
}

pub fn live_hybrid_organizations() -> Vec<String> {
    #[cfg(test)]
    if let Some(org) = TEST_LIVE_HYBRID.with(|org| org.borrow().clone()) {
        return vec![org];
    }
    live_hybrid_organization().into_iter().collect()
}

// A test names the organization sign-in its own thread runs under.
#[cfg(test)]
thread_local! {
    static TEST_LIVE_HYBRID: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub fn set_live_hybrid_for_test(org: Option<&str>) {
    TEST_LIVE_HYBRID.with(|live| *live.borrow_mut() = org.map(str::to_owned));
}

pub fn note_session_hybrid_organization(id: &str) {
    if !id.is_empty() { STATE.lock().unwrap().hybrid_session.insert(id.to_lowercase()); }
}

pub fn note_credential_org(id: &str) {
    if !id.is_empty() { STATE.lock().unwrap().history.insert(id.to_lowercase()); }
}

pub struct OrgRecord<'a> {
    pub last: Option<&'a str>,
    pub named: &'a [String],
    pub unproven_start: bool,
}

pub fn claude_ai_auth() -> bool {
    crate::tips::claude_ai_signed_in()
        || (crate::tips::provider() == "firstParty"
            && crate::config::env_set("CLAUDE_CODE_OAUTH_TOKEN")
            && !crate::config::env_set("ANTHROPIC_API_KEY")
            && !crate::config::env_set("ANTHROPIC_AUTH_TOKEN"))
}

fn residency_seen() -> bool {
    crate::policy_limits::residency_evidence("").0
}

fn residency_current_org() -> Option<String> {
    if crate::config::env_set("ANTHROPIC_API_KEY") || crate::config::env_set("ANTHROPIC_AUTH_TOKEN") {
        return None;
    }
    crate::oauth::load().and_then(|credential| credential.organization_uuid).map(|id| id.to_lowercase())
        .or_else(|| crate::runtime_env::var("CLAUDE_CODE_ORGANIZATION_UUID").ok().map(|id| id.to_lowercase()))
}

pub fn current_credential_org() -> Option<String> {
    if !claude_ai_auth() {
        return None;
    }
    let raw = if crate::config::env_set("CLAUDE_CODE_OAUTH_TOKEN") {
        crate::runtime_env::var("CLAUDE_CODE_ORGANIZATION_UUID").ok()
    } else {
        crate::config::global_oauth_account()
            .and_then(|account| account.get("organizationUuid").and_then(Value::as_str).map(str::to_owned))
    };
    let org = raw.as_deref().and_then(uuid);
    if !residency_seen() {
        return org;
    }
    residency_current_org().or_else(|| org.filter(|org| !crate::policy_limits::residency_evidence(org).1))
}

pub fn credential_org_marks(record: &OrgRecord<'_>) -> Vec<String> {
    for org in record.named { note_credential_org(org); }
    if residency_restricted() {
        if !residency_seen() { return Vec::new(); }
        let every = record.named.is_empty() && !record.unproven_start;
        let current = residency_current_org();
        let history: Vec<String> = STATE.lock().unwrap().history.iter().cloned().collect();
        return history.into_iter()
            .filter(|org| crate::policy_limits::residency_evidence(org).1 && !record.named.contains(org) && (every || current.as_ref() == Some(org)))
            .collect();
    }
    let marks = org_change(record.last, current_credential_org());
    for org in &marks { note_credential_org(org); }
    marks
}

fn org_change(last: Option<&str>, current: Option<String>) -> Vec<String> {
    current.filter(|current| last != Some(current.as_str())).into_iter().collect()
}

pub fn hybrid_organization() -> bool {
    STATE.lock().unwrap().hybrid() || live_hybrid_organization().is_some()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HybridSide {
    SignIn,
    EarlierSignIn,
}

fn hybrid_side_of(live: bool, used_earlier: bool) -> Option<HybridSide> {
    if live {
        Some(HybridSide::SignIn)
    } else if used_earlier {
        Some(HybridSide::EarlierSignIn)
    } else {
        None
    }
}

fn hybrid_side() -> Option<HybridSide> {
    let used_earlier = !STATE.lock().unwrap().hybrid_process.is_empty();
    hybrid_side_of(live_hybrid_organization().is_some(), used_earlier)
}

impl HybridSide {
    fn start_refusal(self) -> &'static str {
        match self {
            HybridSide::SignIn => "Remote Control needs a claude.ai login. It is not available under an organization sign-in.",
            HybridSide::EarlierSignIn => "Remote Control is not available until you restart MikMik because this session used an organization sign-in.",
        }
    }

    fn turned_off(self) -> &'static str {
        match self {
            HybridSide::SignIn => "Remote Control was turned off because this session now uses an organization sign-in (not a claude.ai login).",
            HybridSide::EarlierSignIn => "Remote Control was turned off because this session used an organization sign-in.",
        }
    }
}

pub fn remote_control_hybrid_reason() -> Option<&'static str> {
    hybrid_side().map(HybridSide::start_refusal)
}

pub fn connected_bridge_hybrid_refusal() -> Option<&'static str> {
    hybrid_side().map(HybridSide::turned_off)
}

pub fn residency_restricted() -> bool {
    if matches!(crate::tips::provider(), "bedrock" | "vertex" | "foundry" | "mantle")
        || !crate::config::growthbook_safe_gate("tengu_humble_pond", true) {
        return false;
    }
    let current = residency_current_org();
    let state = STATE.lock().unwrap();
    let prior: Vec<_> = state.history.iter().filter(|id| crate::policy_limits::residency_evidence(id).1).collect();
    if prior.is_empty() { return false; }
    prior.iter().any(|id| current.as_ref() != Some(*id)) && !crate::policy_limits::residency_covered(current.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn resume_restores_hybrid_and_credential_marks() {
        let mut state = State::default();
        state.restore(&[
            json!({"type":"hybrid-organization","organizationUuid":"Hybrid-Org"}),
            json!({"type":"attachment","attachment":{"type":"credential_org","organizationUuid":"Old-Org"}}),
            json!({"type":"system","subtype":"compact_boundary","compactMetadata":{"preCompactOrganizations":["Earlier-Org"]}}),
        ]);
        assert!(state.hybrid());
        assert!(state.history.contains("old-org"));
        assert!(state.history.contains("earlier-org"));
        state.restore(&[]);
        assert!(!state.hybrid());
        assert!(state.history.contains("old-org"));
    }

    #[test]
    fn an_organization_sign_in_keeps_remote_control_off_and_says_why() {
        assert_eq!(hybrid_side_of(false, false), None);
        let now = hybrid_side_of(true, true).unwrap();
        assert_eq!(now.start_refusal(), "Remote Control needs a claude.ai login. It is not available under an organization sign-in.");
        assert_eq!(now.turned_off(), "Remote Control was turned off because this session now uses an organization sign-in (not a claude.ai login).");
        let earlier = hybrid_side_of(false, true).unwrap();
        assert_eq!(earlier.start_refusal(), "Remote Control is not available until you restart MikMik because this session used an organization sign-in.");
        assert_eq!(earlier.turned_off(), "Remote Control was turned off because this session used an organization sign-in.");
    }

    #[test]
    fn a_credential_org_attachment_is_written_when_the_signed_in_org_changes() {
        const A: &str = "aaaaaaaa-0000-4000-8000-000000000001";
        const B: &str = "bbbbbbbb-0000-4000-8000-000000000002";
        let mut record = crate::transcript::Recorder::default();
        let mark = |record: &crate::transcript::Recorder, current: &str| org_change(record.org_record().last, Some(current.to_string()));
        assert_eq!(mark(&record, A), [A]);
        record.observe(&json!({"type":"attachment","attachment":{"type":"credential_org","organizationUuid":A}}));
        assert!(mark(&record, A).is_empty());
        assert_eq!(mark(&record, B), [B]);
        assert_eq!(org_change(record.org_record().last, None), Vec::<String>::new());
        record.observe(&json!({"type":"system","subtype":"compact_boundary","compactMetadata":{"preCompactOrganizations":[B],"preCompactOrganizationsCoverStart":true}}));
        let view = record.org_record();
        assert_eq!((view.last, view.named, view.unproven_start), (None, &[B.to_string()][..], false));
        assert_eq!(mark(&record, A), [A]);
        record.observe(&json!({"type":"system","subtype":"compact_boundary","compactMetadata":{}}));
        record.observe(&json!({"type":"assistant","message":{"model":"claude-haiku-5-5","content":[]}}));
        assert!(record.org_record().unproven_start);
    }
}
