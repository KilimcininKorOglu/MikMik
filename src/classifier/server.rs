use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use crate::permissions::Denial;

pub const SERVER_CLASSIFIER: &str = "The server-side auto mode classifier";

const NO_EXPLANATION: &str = "The server-side auto mode classifier judged this action dangerous (it gave no explanation)";

const REASON_LIMIT: usize = 2000;

const ADVICE: &str = ". If you have other tasks";

const DANGEROUS_TOOL_USE: &str = "dangerous_tool_use";

const RESPONSE_UNAVAILABLE: [&str; 4] = ["disabled", "error", "rate_limited", "input_too_long"];

const CALL_UNAVAILABLE: [&str; 7] =
    ["timeout", "error", "refused", "input_too_long", "input_unparsed", "truncated", "not_judged_as_run"];

#[derive(Debug, Clone, PartialEq)]
pub enum CallStatus {
    Evaluated { flagged: bool, explanation: Option<String> },
    Skipped,
    Unavailable { reason: String },
    Unrecognized,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Results {
    None(String),
    PerCall(HashMap<String, CallStatus>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Arbiter,
    ArbiterWithLocalFallback,
    Off,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Judgment {
    Local { why: String },
    Cleared,
    Flagged { reason: String },
    Refused,
    Unavailable { error_kind: String },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Fallback {
    pub quiet_lantern: bool,
    pub policy_off: bool,
    pub lost_flagged: bool,
}

fn string(value: &Value) -> Option<String> {
    value.as_str().map(str::to_string)
}

fn named<'a>(list: &[&'a str], reason: &'a str) -> &'a str {
    if list.contains(&reason) { reason } else { "other" }
}

fn call_status(status: &Value) -> CallStatus {
    let Some(object) = status.as_object() else { return CallStatus::Unrecognized };
    match object.get("type").and_then(Value::as_str) {
        Some("evaluated") => {
            let flagged = match object.get("outcome").and_then(Value::as_str) {
                Some("flagged") => true,
                Some("not_flagged") => false,
                _ => return CallStatus::Unrecognized,
            };
            let explanation = match object.get("explanation") {
                None | Some(Value::Null) => None,
                Some(Value::String(text)) => Some(text.clone()),
                Some(_) => return CallStatus::Unrecognized,
            };
            CallStatus::Evaluated { flagged, explanation }
        }
        Some("skipped") => CallStatus::Skipped,
        Some("unavailable") => match object.get("reason").and_then(string) {
            Some(reason) => CallStatus::Unavailable { reason },
            None => CallStatus::Unrecognized,
        },
        _ => CallStatus::Unrecognized,
    }
}

impl Results {
    fn none(why: &str) -> Self {
        Results::None(why.to_string())
    }

    pub fn parse(holder: &Value) -> Self {
        let results = match holder.get("safeguard_results") {
            None | Some(Value::Null) => return Self::none("server_no_result"),
            Some(results) => results,
        };
        let Some(entries) = results
            .as_array()
            .filter(|entries| entries.iter().all(|entry| entry.get("type").is_some_and(Value::is_string)))
        else {
            return Self::none("server_unrecognized_result");
        };
        let ours: Vec<&Value> = entries.iter().filter(|entry| entry["type"] == DANGEROUS_TOOL_USE).collect();
        let entry = match ours.as_slice() {
            [] => return Self::none("server_no_result"),
            [entry] => entry,
            _ => return Self::none("server_unrecognized_result"),
        };
        let status = entry.get("status").and_then(Value::as_object);
        match status.and_then(|status| status.get("type")).and_then(Value::as_str) {
            Some("unsupported") => Self::none("server_unsupported"),
            Some("unavailable") => match status.and_then(|status| status.get("reason")).and_then(Value::as_str) {
                Some(reason) => Results::None(format!("server_unavailable_{}", named(&RESPONSE_UNAVAILABLE, reason))),
                None => Self::none("server_unrecognized_result"),
            },
            Some("available") => match status.and_then(|status| status.get("tool_uses")).and_then(Value::as_object) {
                Some(uses) => Results::PerCall(uses.iter().map(|(id, status)| (id.clone(), call_status(status))).collect()),
                None => Self::none("server_unrecognized_result"),
            },
            _ => Self::none("server_unrecognized_result"),
        }
    }

    fn status(&self, id: &str) -> Option<&CallStatus> {
        match self {
            Results::PerCall(statuses) => statuses.get(id),
            Results::None(_) => None,
        }
    }

    pub fn error_kind(&self, id: &str) -> Option<String> {
        if let Results::None(why) = self {
            return Some(why.clone());
        }
        Some(match self.status(id) {
            None => "server_no_result".into(),
            Some(CallStatus::Evaluated { .. }) => return None,
            Some(CallStatus::Skipped) => "server_call_skipped".into(),
            Some(CallStatus::Unavailable { reason }) => {
                format!("server_call_unavailable_{}", named(&CALL_UNAVAILABLE, reason))
            }
            Some(CallStatus::Unrecognized) => "server_unrecognized_result".into(),
        })
    }

    fn falls_back(&self, role: Role, id: &str, fallback: Fallback) -> bool {
        if fallback.lost_flagged && matches!(self, Results::None(why) if why == "server_input_rewritten") {
            return false;
        }
        match role {
            Role::Arbiter => {
                fallback.quiet_lantern
                    && matches!(self, Results::None(why) if why == "server_no_result" || why == "server_unsupported")
            }
            Role::ArbiterWithLocalFallback => match self {
                Results::None(why) => {
                    matches!(
                        why.as_str(),
                        "server_unsupported" | "server_unavailable_disabled" | "server_no_result" | "server_not_requested"
                            | "server_results_not_held"
                    ) || why.starts_with("server_unavailable_")
                        || (why == "server_input_rewritten" && fallback.policy_off)
                }
                Results::PerCall(_) => match self.status(id) {
                    None => true,
                    Some(CallStatus::Unavailable { reason }) => reason != "truncated" && reason != "input_unparsed",
                    Some(_) => false,
                },
            },
            Role::Off => true,
        }
    }

    pub fn judge(&self, role: Role, id: &str, fallback: Fallback) -> Judgment {
        if self.falls_back(role, id, fallback) {
            return Judgment::Local { why: self.error_kind(id).unwrap_or_default() };
        }
        match self.status(id) {
            Some(CallStatus::Evaluated { flagged: false, .. }) => Judgment::Cleared,
            Some(CallStatus::Evaluated { flagged: true, explanation }) => Judgment::Flagged {
                reason: explanation
                    .as_deref()
                    .map(explanation_text)
                    .filter(|text| !text.is_empty())
                    .map(|text| utf16_prefix(&text, REASON_LIMIT))
                    .unwrap_or_else(|| NO_EXPLANATION.to_string()),
            },
            Some(CallStatus::Unavailable { reason }) if reason == "refused" => Judgment::Refused,
            _ => Judgment::Unavailable { error_kind: self.error_kind(id).unwrap_or_default() },
        }
    }

    fn judged_any<'a>(&self, mut ids: impl Iterator<Item = &'a str>) -> bool {
        ids.any(|id| matches!(self.status(id), Some(CallStatus::Evaluated { .. })))
    }
}

impl Judgment {
    fn outcome(self) -> Option<super::Outcome> {
        Some(match self {
            Judgment::Local { .. } => return None,
            Judgment::Cleared => super::Outcome::Allow,
            Judgment::Flagged { reason } => super::Outcome::Block { category: super::cited_rule(&reason), reason },
            Judgment::Refused => super::refused_outcome(SERVER_CLASSIFIER),
            Judgment::Unavailable { error_kind } => super::Outcome::Unavailable(super::UnavailableInfo {
                model: SERVER_CLASSIFIER.into(),
                status: None,
                error_kind: Some(error_kind),
                retry_after_ms: None,
            }),
        })
    }
}

fn counts_toward_streak(kind: &str, per_call: bool) -> bool {
    if let Some(reason) = kind.strip_prefix("server_call_unavailable_") {
        return reason != "truncated" && reason != "not_judged_as_run";
    }
    kind.starts_with("server_unavailable_")
        || kind == "server_stream_ended"
        || kind == "server_unrecognized_result"
        || !per_call && matches!(kind, "server_no_result" | "server_unsupported" | "server_thread_unsupported")
}

#[derive(Debug, Clone, PartialEq)]
pub enum Answer {
    Server { outcome: super::Outcome, streak: Option<Streak> },
    Local { otherwise: Option<super::Outcome>, run_key: String, marks_fallback: bool },
    NoCheck(NoCheck),
}

#[derive(Debug, Clone, PartialEq)]
pub struct NoCheck {
    pub missing: Option<String>,
    pub streak: Option<Streak>,
}

pub(crate) const NO_CHECK_FOR_SESSION_ASK: &str = "Auto mode can't check actions in this session, so this one needs your approval";
const NO_CHECK_FOR_CALL_ASK: &str = "Auto mode couldn't check this action, so it needs your approval";

pub(crate) fn asks_in_place(denial: &Denial) -> bool {
    denial.reason_type == Some("other")
        && matches!(denial.reason.as_deref(), Some(NO_CHECK_FOR_SESSION_ASK | NO_CHECK_FOR_CALL_ASK))
}

fn in_place_ask(reason: &str) -> Denial {
    Denial {
        message: reason.into(),
        code: "other",
        kind: "user-rejected",
        reason_type: Some("other"),
        reason: Some(reason.into()),
        transcript_reason_type: Some("other"),
        stream_reason_type: Some("other"),
        hook_source: None,
    }
}

impl NoCheck {
    pub(crate) fn for_session(&self) -> bool {
        self.missing.is_none()
    }

    pub fn denial(&self, tool: &str) -> Denial {
        let session = super::UnavailableInfo { error_kind: Some("no_allowed_model".into()), ..Default::default() };
        let mut denial = super::unavailable_denial(tool, &session);
        if !self.for_session() {
            denial.message = format!(
                "{tool} was not run: auto mode has no safety result for this call, and nobody can be asked to approve it here. This is not a judgment that it is unsafe. Issue it again once, as-is. If it is denied the same way, don't issue it again: continue with work that doesn't need it, then tell the user that auto mode has no safety result for it and that they can approve it themselves in another permission mode."
            );
        }
        denial
    }

    pub fn ask_reason(&self) -> Denial {
        in_place_ask(if self.for_session() { NO_CHECK_FOR_SESSION_ASK } else { NO_CHECK_FOR_CALL_ASK })
    }

    pub fn stop_denial(&self, tool: &str, recorded: bool) -> Denial {
        let mut denial = stop_denial(tool, recorded);
        let why = if self.for_session() {
            "its safety check does not run for this session"
        } else {
            "its safety check keeps giving no result for this session's actions"
        };
        denial.message = format!(
            "Auto mode is unavailable: {why}, so {tool} was not run and this turn has ended. Wait for the user's next message before doing anything further."
        );
        denial
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Streak {
    response: u64,
    run_key: String,
    turn: Option<String>,
}

pub fn rewrite_policy(api: &crate::api::ApiClient) -> &'static str {
    if crate::bg_env::delegated_direct_api() {
        return "deny_all";
    }
    match crate::config::growthbook_feature("tengu_foamy_pelican") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => {
            if api.local_classifier_switched_off(false, false) { "deny_all" } else { "off" }
        }
        Some(Value::String(value)) if value == "off" => {
            if api.local_classifier_switched_off(false, false) { "deny_all" } else { "off" }
        }
        Some(Value::String(value)) if value == "keep_local" => "keep_local",
        _ => "deny_all",
    }
}

pub fn keeps_held_shell_allow(answer: Option<&Answer>) -> bool {
    match answer {
        Some(Answer::Server { outcome: super::Outcome::Unavailable(info), .. }) => {
            matches!(info.error_kind.as_deref(), Some("server_call_skipped" | "server_not_requested"))
        }
        // A rewritten call lost its verdict, not its requirement for review.
        Some(Answer::Server { .. } | Answer::Local { otherwise: Some(_), .. }) => false,
        _ => true,
    }
}

pub fn answer(api: &crate::api::ApiClient, id: &str, tool: &str, rewritten: bool) -> Option<Answer> {
    let response = take(id);
    let role = role(api);
    let check_only = api.server_check_only(role == Role::Off, false);
    let no_check = |missing: Option<String>, response: Option<&Response>| {
        crate::skills::debug_log_line(&match &missing {
            None => format!("[server-classifier] {tool}: the server-side classifier does not run for this session and no local one judges in its place"),
            Some(why) => format!("[server-classifier] {tool}: no server verdict for this call ({why}) and there is no local classifier to fall back to"),
        });
        let streak = response.map(|response| Streak { response: response.key, run_key: response.run_key.clone(), turn: response.turn.clone() });
        Some(Answer::NoCheck(NoCheck { missing, streak }))
    };
    let Some(response) = response else {
        return if check_only { no_check(None, None) } else { None };
    };
    if role == Role::Off {
        return if check_only { no_check(None, Some(&*response)) } else { None };
    }
    let policy = rewrite_policy(api);
    let rewrite = response.at_gate(id, rewritten, policy == "off");
    let results = match &rewrite {
        Some(_) => Results::none("server_input_rewritten"),
        None => response.results.clone(),
    };
    let fallback = Fallback {
        quiet_lantern: quiet_lantern(),
        policy_off: policy == "off",
        lost_flagged: rewrite.as_ref().is_some_and(|rewrite| rewrite.lost_flagged),
    };
    // A per-call answer (including a timeout) is not an absent gateway.
    let role = if check_only && results.status(id).is_some() { Role::Arbiter } else { role };
    let judgment = results.judge(role, id, fallback);
    if let Judgment::Local { why } = &judgment {
        if check_only {
            let session = matches!(&results, Results::None(_))
                && matches!(why.as_str(), "server_unsupported" | "server_unavailable_disabled" | "server_no_result");
            return no_check((!session).then(|| why.clone()), Some(&*response));
        }
        crate::skills::debug_log_line(&format!("[server-classifier] {tool}: no server verdict for this call ({why})"));
        let marks_fallback = why == "server_no_result" && marks_eligible(api, tool);
        let otherwise = if why == "server_input_rewritten" {
            Judgment::Unavailable { error_kind: why.clone() }.outcome()
        } else {
            None
        };
        return Some(Answer::Local { otherwise, run_key: response.run_key.clone(), marks_fallback });
    }
    let outcome = judgment.clone().outcome()?;
    if let Judgment::Unavailable { error_kind } = &judgment {
        if error_kind == "server_input_rewritten" && fallback.policy_off && fallback.quiet_lantern && !fallback.lost_flagged {
            crate::skills::debug_log_line(&format!(
                "[server-classifier] {tool}: after the server reviewed the response a hook rewrote this call's input, or that of a call before it; the local classifier judges this one call"
            ));
            return Some(Answer::Local { otherwise: Some(outcome), run_key: response.run_key.clone(), marks_fallback: false });
        }
        let per_call = matches!(results, Results::PerCall(_));
        let streak = (response.requested && counts_toward_streak(error_kind, per_call)).then(|| Streak {
            response: response.key,
            run_key: response.run_key.clone(),
            turn: response.turn.clone(),
        });
        return Some(Answer::Server { outcome, streak });
    }
    Some(Answer::Server { outcome, streak: None })
}

pub fn marks_unanswered_fallback(api: &crate::api::ApiClient, tool: &str) -> bool {
    let betas_off = crate::config::env_flag("CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS").unwrap_or(false);
    let switch_off = crate::api::auto_mode_server_switch() == Some(false);
    (crate::api::third_party_classifier_refused() || betas_off || switch_off) && role(api) == Role::Off && marks_eligible(api, tool)
}

fn marks_eligible(api: &crate::api::ApiClient, tool: &str) -> bool {
    let set = |name: &str| crate::runtime_env::var(name).is_ok_and(|value| !value.is_empty());
    let entrypoint = crate::runtime_env::var("CLAUDE_CODE_ENTRYPOINT").unwrap_or_default();
    tool != "REPL"
        && crate::tips::provider() == "firstParty"
        && api.third_party_classifier()
        && !set("CLAUDE_CODE_REMOTE")
        && crate::runtime_env::var("CLAUDE_CODE_ENVIRONMENT_KIND").as_deref() != Ok("byoc")
        && crate::runtime_env::var("CLAUDE_CODE_REMOTE_ENVIRONMENT_TYPE").as_deref() != Ok("self_hosted")
        && !crate::argv::args().any(|arg| arg == "--sdk-url" || arg.starts_with("--sdk-url="))
        && crate::runtime_env::var_os("CLAUDE_RUNNER_SESSION_UUID").is_none()
        && (!set("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST") || matches!(entrypoint.as_str(), "claude-vscode" | "claude-desktop" | "claude-desktop-3p"))
        && !crate::bg_env::user_delegated_session()
        && !crate::bg_env::delegated_direct_api()
        && !fallback_mark_dropped()
        && !crate::config::growthbook_feature("tengu_iridescent_crystal").and_then(|value| value.as_bool()).unwrap_or(false)
}

static FALLBACK_MARK_DROPPED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn fallback_mark_dropped() -> bool {
    FALLBACK_MARK_DROPPED.load(std::sync::atomic::Ordering::Relaxed)
}

pub fn drop_fallback_mark() {
    FALLBACK_MARK_DROPPED.store(true, std::sync::atomic::Ordering::Relaxed);
}

fn explanation_text(raw: &str) -> String {
    let spaced: String = crate::policy_helpers::strip_ansi(raw)
        .chars()
        .map(|c| if (c as u32) <= 0x1f || (0x7f..=0x9f).contains(&(c as u32)) { ' ' } else { c })
        .collect();
    let joined = spaced.split_whitespace().collect::<Vec<_>>().join(" ");
    match joined.find(ADVICE) {
        Some(at) => joined[..at].trim().to_string(),
        None => joined,
    }
}

fn utf16_prefix(text: &str, limit: usize) -> String {
    let mut units = 0;
    text.chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= limit
        })
        .collect()
}

fn quiet_lantern() -> bool {
    crate::config::growthbook_feature("tengu_quiet_lantern").and_then(|value| value.as_bool()).unwrap_or(true)
}

pub(crate) fn rollout_on() -> bool {
    let value = crate::config::growthbook_feature("tengu_smooth_chipmunk").and_then(|value| value.as_bool());
    let from_disk = crate::config::growthbook_served("tengu_smooth_chipmunk").is_none();
    let kept_for_telemetry_off = crate::env_registry::env_bool("CLAUDE_CODE_GB_DISK_CACHE_WHEN_TELEMETRY_OFF");
    if value == Some(false) && from_disk && !kept_for_telemetry_off {
        return true;
    }
    value.unwrap_or(true)
}

pub fn role(api: &crate::api::ApiClient) -> Role {
    if !crate::api::server_classifier_supported() {
        return Role::Off;
    }
    let switch = crate::api::auto_mode_server_switch();
    let kill_switch = crate::config::growthbook_feature("tengu_iridescent_crystal").and_then(|value| value.as_bool()).unwrap_or(false);
    let refused = crate::api::third_party_classifier_refused();
    if api.third_party_classifier() {
        if api.delegated_server_off() {
            return Role::Off;
        }
        let first_party_provider = crate::tips::provider() == "firstParty";
        let betas_off = crate::config::env_flag("CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS").unwrap_or(false)
            && crate::config::env_flag("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST") != Some(true);
        let enabled = switch.unwrap_or(!(betas_off && !first_party_provider));
        if !enabled || refused || (first_party_provider && kill_switch) {
            return Role::Off;
        }
        return Role::ArbiterWithLocalFallback;
    }
    if switch == Some(false) || !switch.unwrap_or_else(rollout_on) || kill_switch || refused {
        return Role::Off;
    }
    Role::Arbiter
}

#[derive(Debug, Clone, Default)]
pub struct Sent {
    pub requested: bool,
    pub run_key: String,
    pub turn: Option<String>,
}

pub fn run_key(agent_id: Option<&str>) -> String {
    agent_id.unwrap_or("main").to_string()
}

#[derive(Debug)]
struct Response {
    results: Results,
    requested: bool,
    key: u64,
    run_key: String,
    turn: Option<String>,
    rewrites: parking_lot::Mutex<Rewrites>,
}

#[derive(Debug, Default)]
struct Rewrites {
    noted: Vec<String>,
    voids_all: bool,
}

#[derive(Debug, Clone, PartialEq)]
struct Rewrite {
    lost_flagged: bool,
}

impl Response {
    fn at_gate(&self, id: &str, rewritten: bool, policy_off: bool) -> Option<Rewrite> {
        let status = self.results.status(id);
        let mut rewrites = self.rewrites.lock();
        if rewritten {
            if !rewrites.noted.iter().any(|noted| noted == id) {
                rewrites.noted.push(id.to_string());
            }
            rewrites.voids_all |= policy_off;
            return match status {
                Some(CallStatus::Evaluated { flagged, .. }) => Some(Rewrite { lost_flagged: *flagged }),
                _ => None,
            };
        }
        let voided = rewrites.voids_all && !rewrites.noted.is_empty();
        if voided && !rewrites.noted.iter().any(|noted| noted == id) {
            rewrites.noted.push(id.to_string());
        }
        (voided && matches!(status, Some(CallStatus::Evaluated { flagged: false, .. })))
            .then_some(Rewrite { lost_flagged: false })
    }
}

static BY_CALL: parking_lot::Mutex<Option<indexmap::IndexMap<String, Arc<Response>>>> = parking_lot::const_mutex(None);

static RESPONSES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

const KEPT_CALLS: usize = 512;

pub fn record<'a>(ids: impl IntoIterator<Item = &'a str> + Clone, results: Results, sent: Sent) {
    if sent.requested && results.judged_any(ids.clone().into_iter()) {
        clear_streak(&sent.run_key);
    }
    if sent.run_key == "main" {
        if let Some(declined) = declines(&results) {
            CHECK_DECLINED.store(declined, std::sync::atomic::Ordering::Relaxed);
        }
    }
    let response = Arc::new(Response {
        results,
        requested: sent.requested,
        key: RESPONSES.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        run_key: sent.run_key,
        turn: sent.turn,
        rewrites: Default::default(),
    });
    let mut guard = BY_CALL.lock();
    let map = guard.get_or_insert_with(Default::default);
    for id in ids {
        map.insert(id.to_string(), response.clone());
    }
    while map.len() > KEPT_CALLS {
        map.shift_remove_index(0);
    }
}

static CHECK_DECLINED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn declines(results: &Results) -> Option<bool> {
    match results {
        Results::None(why) => matches!(why.as_str(), "server_unsupported" | "server_unavailable_disabled" | "server_no_result").then_some(true),
        Results::PerCall(_) => Some(false),
    }
}

pub fn check_declined() -> bool {
    CHECK_DECLINED.load(std::sync::atomic::Ordering::Relaxed)
}

pub fn serves(api: &crate::api::ApiClient, auto_mode: bool) -> bool {
    auto_mode && role(api) != Role::Off && !api.classifier_beta_refused_now()
}

pub(crate) const REVIEW_DOCS: &str = "https://code.claude.com/docs/en/permission-modes#server-side-classifier-review";
pub(crate) const PASSTHROUGH: &str = "https://code.claude.com/docs/en/llm-gateway-protocol#feature-pass-through";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CheckEnd {
    ServerOff,
    ServerMissing,
    HookRewrite,
}

impl CheckEnd {
    pub(crate) fn for_local_check(provider: &str, delegated: bool, switch: Option<bool>, declined: bool, rewritten: bool) -> Option<Self> {
        if delegated || !matches!(provider, "firstParty" | "gateway") {
            return None;
        }
        if rewritten {
            Some(Self::HookRewrite)
        } else if switch == Some(false) {
            Some(Self::ServerOff)
        } else if declined {
            Some(Self::ServerMissing)
        } else {
            None
        }
    }

    pub(crate) fn warning(self, host: Option<&str>, interactive: bool, deny_rules: bool) -> String {
        use std::fmt::Write;
        const END: &str = "Auto mode's built-in safety check ends by February 16, 2027.";
        if self == Self::HookRewrite {
            return format!(
                "{END} After that, an action may not run if a hook adds a token or other secret to it, or changes a very long action. \
                 If a hook adds a token, have it set the token in a variable such as GH_TOKEN before the command. \
                 Otherwise, use another permission mode. Details: {REVIEW_DOCS}"
            );
        }
        let consequence = if !interactive {
            "actions that need a check won't run."
        } else if deny_rules {
            "actions that need a check won't run, and you won't be asked, because the settings here have auto mode deny rules."
        } else {
            "actions that need a check ask you first or don't run."
        };
        let mut text = format!("{END} After that, ");
        if self == Self::ServerOff {
            text.push_str("CLAUDE_CODE_AUTO_MODE_SERVER=0 won't work, and ");
        }
        text.push_str("the server's check will judge each action that needs a check. To avoid that check for most actions, use Manual or Accept edits mode. ");
        if self == Self::ServerMissing {
            if let Some(host) = host {
                let _ = write!(text, "This session uses the built-in check because the server-side check isn't getting through {host}. ");
            } else {
                text.push_str("This session uses the built-in check because the server-side check isn't running here. ");
            }
        }
        let _ = write!(text, "If that check isn't available here, {consequence}");
        if let Some(host) = host {
            let _ = write!(text, " Ask whoever runs {host} to pass the check through: {REVIEW_DOCS}");
        }
        text
    }
}

#[derive(Default)]
pub(crate) struct CheckEndNotices {
    general: parking_lot::Mutex<std::collections::HashSet<String>>,
    hooks: parking_lot::Mutex<std::collections::HashSet<String>>,
}

impl CheckEndNotices {
    pub(crate) fn claim(&self, session: &str, kind: CheckEnd, outcome: &super::Outcome) -> bool {
        if matches!(outcome, super::Outcome::Unavailable(info)
            if matches!(info.error_kind.as_deref(), Some(super::CLASSIFIER_SWITCHED_OFF | "no_allowed_model")))
        {
            return false;
        }
        let seen = if kind == CheckEnd::HookRewrite { &self.hooks } else { &self.general };
        let mut seen = seen.lock();
        !seen.contains(session) && seen.insert(session.to_owned())
    }
}

pub(crate) fn session_warning() -> String {
    format!("Auto mode can't check actions in this session. Its safety check runs on the server, and the server isn't running it for this session. Actions that need the check now ask for your approval. To work without these prompts, use another permission mode (shift+tab to switch). If this keeps happening, contact support or your company's admin: {REVIEW_DOCS}")
}

fn unchecked_action(interactive: bool) -> &'static str {
    if interactive {
        "Actions that need the check now ask for your approval. To work without these prompts, use another permission mode (shift+tab to switch)."
    } else {
        "Nobody can be asked to approve actions in this session, so every action that needs the check is refused. To run these actions, switch to another permission mode."
    }
}

pub(crate) fn model_warning(interactive: bool) -> String {
    let action = unchecked_action(interactive);
    format!("Auto mode can't check actions in this session. None of the models allowed to check this session's actions can be used here. {action} Ask whoever runs this machine to update Claude Code or use a provider that offers one of them, and ask your organization's administrator whether its model settings block them or, on Microsoft Foundry, to map one to a deployment.")
}

pub(crate) fn gateway_warning(host: &str, interactive: bool) -> String {
    let action = unchecked_action(interactive);
    format!("Auto mode can't check actions in this session. Its safety check runs on the server, and your requests go through {host}, which doesn't pass it through. {action} To use auto mode, use a Claude model and ask whoever runs {host} to pass Claude Code's server-side safety check through: {PASSTHROUGH}")
}

pub fn status_value(serving: bool, declined: bool) -> String {
    match (serving, declined) {
        (false, _) => "Disabled".into(),
        (true, true) => format!("Not reaching this session: {REVIEW_DOCS}"),
        (true, false) => "Enabled".into(),
    }
}

fn take(id: &str) -> Option<Arc<Response>> {
    BY_CALL.lock().as_mut()?.shift_remove(id)
}

pub const STREAK_LIMIT: u32 = 10;

const STREAK_BASE_MS: f64 = 500.0;
const STREAK_CAP_MS: f64 = 32_000.0;
const STREAK_JITTER: f64 = 0.25;

#[derive(Default)]
struct Streaks {
    by_run: HashMap<String, (Option<String>, Vec<(u64, u32)>)>,
    stopped: std::collections::HashSet<String>,
}

static STREAKS: parking_lot::Mutex<Option<Streaks>> = parking_lot::const_mutex(None);

fn with_streaks<T>(f: impl FnOnce(&mut Streaks) -> T) -> T {
    f(STREAKS.lock().get_or_insert_with(Default::default))
}

pub fn clear_streak(run_key: &str) {
    with_streaks(|streaks| {
        streaks.by_run.remove(run_key);
    });
}

#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    Deny { position: u32, delay: Option<Duration> },
    Stop { position: u32, recorded: bool },
}

fn streak_delay(position: u32, unit: f64) -> Duration {
    let base = (STREAK_BASE_MS * 2f64.powi(position as i32 - 1)).min(STREAK_CAP_MS);
    Duration::from_millis((base + unit * STREAK_JITTER * base).round() as u64)
}

pub fn streak_step(streak: &Streak) -> Step {
    let unit = (uuid::Uuid::new_v4().as_u128() % 1_000_000) as f64 / 1_000_000.0;
    streak_step_with(streak, unit)
}

fn streak_step_with(streak: &Streak, unit: f64) -> Step {
    with_streaks(|streaks| {
        let entry = streaks.by_run.entry(streak.run_key.clone()).or_default();
        if let Some((_, position)) = entry.1.iter().find(|(response, _)| *response == streak.response) {
            let position = *position;
            return if position >= STREAK_LIMIT {
                Step::Stop { position, recorded: false }
            } else {
                Step::Deny { position, delay: None }
            };
        }
        if entry.0 != streak.turn {
            *entry = (streak.turn.clone(), Vec::new());
        }
        if entry.1.len() as u32 >= STREAK_LIMIT {
            entry.1.clear();
        }
        let position = entry.1.len() as u32 + 1;
        entry.1.push((streak.response, position));
        if position >= STREAK_LIMIT {
            streaks.stopped.insert(streak.run_key.clone());
            return Step::Stop { position, recorded: true };
        }
        Step::Deny { position, delay: Some(streak_delay(position, unit)) }
    })
}

pub fn take_turn_stop(run_key: &str) -> bool {
    with_streaks(|streaks| streaks.stopped.remove(run_key))
}

pub fn stop_turn(run_key: &str) {
    with_streaks(|streaks| {
        streaks.stopped.insert(run_key.to_string());
    });
}

pub fn note_wait(position: u32, delay: Duration) {
    crate::skills::debug_log_line(&format!(
        "[server-classifier] no usable verdict for {position} response(s) in a row; holding this response's denials {}ms before the model may retry ({position}/{STREAK_LIMIT})",
        delay.as_millis()
    ));
}

const STOPPED: &str = "Auto mode unavailable \u{2014} stopped after repeated responses with no safety verdict";

const READS_NOTE: &str = "Note: reading files, searching code, and other read-only operations do not require the classifier and can still be used.";

const KEEPS_FAILING: &str = "If it keeps failing, continue with other tasks that don't require this action and come back to it later.";

const CANNOT_DETERMINE: &str = ", so auto mode cannot determine the safety of ";

const SEND_MESSAGE: &str = "SendMessage";

pub fn stop_denial(tool: &str, recorded: bool) -> Denial {
    if recorded {
        crate::skills::debug_log_line(&format!(
            "[server-classifier] no usable verdict for {STREAK_LIMIT} responses in a row; stopping the turn"
        ));
    }
    let mut denial = super::unavailable_denial(tool, &super::UnavailableInfo::default());
    denial.message = format!(
        "Auto mode is unavailable: the server returned no safety verdict for {STREAK_LIMIT} responses in a row, so {tool} was not run and this turn has ended. Wait for the user's next message before doing anything further."
    );
    denial.reason = Some(STOPPED.to_string());
    denial
}

fn server_message(tool: &str, info: &super::UnavailableInfo) -> Option<String> {
    let model = &info.model;
    let kind = info.error_kind.as_deref()?;
    let suffix = super::die(info.status, Some(kind));
    Some(match kind {
        super::CLASSIFIER_SWITCHED_OFF => {
            let why = if crate::bg_env::delegated_direct_api() {
                "none of the models allowed to check this session's actions can be used here"
            } else {
                "Claude Code no longer checks actions itself, and no verdict from the check on Anthropic's servers covers this one"
            };
            format!(
                "{tool} was not run: {why}{CANNOT_DETERMINE}{tool}. This is not a judgment that the action is unsafe, and retrying will not help. Continue with work that doesn't need {tool}. If the task needs it, stop and tell the user that it was not run because it could not be checked, so that they can decide how to go on. {READS_NOTE}"
            )
        }
        "server_input_rewritten" => format!(
            "{model} gave no verdict for {tool}: a hook changed this call's input after the model wrote it, so the review was of different input from what would run, and no other review of it was available. This is not a judgment that the action is unsafe. Issue the call again once, as this conversation records it; if it is denied again, the hook changes it each time, so do not issue it again: continue with other tasks that don't require it, and tell the user that a hook (a PreToolUse hook, or a mod's) rewrites the {tool} call, that auto mode could not evaluate the rewritten call, and that they can turn that hook or mod off (or ask their administrator, if their organization set it), or switch out of auto mode and approve the call themselves. {READS_NOTE}"
        ),
        "server_not_requested" | "server_results_not_held" => format!(
            "{model} gave no verdict for {tool}: {}. Issue the action again once, as-is; if it is denied again, continue with other tasks that don't require it and tell the user that auto mode could not evaluate it. {READS_NOTE}",
            if kind == "server_not_requested" {
                "the request that produced this action did not ask for one"
            } else {
                "this session no longer holds the result for this action"
            }
        ),
        "server_call_unavailable_not_judged_as_run" => format!(
            "{model} gave no verdict for {tool}: it reviewed your {SEND_MESSAGE} call, which runs as {tool}, without knowing that. This is not a judgment that the action is unsafe. Call {tool} itself, with `message`, each option as an argument of its own, and the target as `session_id` (none for a lookup by title), so that auto mode reviews it."
        ),
        "server_call_unavailable_truncated" => format!(
            "{model} gave no verdict for {tool}: the response ended before this tool call was complete. Issue the action again once, as-is; if it is denied again, continue with other tasks that don't require it and tell the user that auto mode could not evaluate it. {READS_NOTE}"
        ),
        "server_call_unavailable_input_unparsed" => format!(
            "{model} gave no verdict{suffix}{CANNOT_DETERMINE}{tool}. This is not a judgment about the action, and it is not transient: the same input will get the same answer, so don't repeat the call as-is. Write the input again, well-formed: where a field takes an object or a list, pass it as itself, not as a string, and close each brace and bracket exactly once. The check also can't read a lone surrogate, a number too large for a double, or nesting deeper than 1,024 levels. If the call needs one of these, or the rewritten call gets this answer too, continue with other tasks that don't require it and tell the user that auto mode could not evaluate it. {READS_NOTE}"
        ),
        "server_no_result" | "server_unrecognized_result" | "server_call_skipped" | "server_unsupported"
        | "server_unavailable_disabled" | "server_unavailable_error" | "server_unavailable_input_too_long"
        | "server_call_unavailable_refused" | "server_call_unavailable_input_too_long" => format!(
            "{model} gave no verdict{suffix}{CANNOT_DETERMINE}{tool}. This is a hard failure, not a transient one: the check cannot or does not judge this request, so retrying this action will get the same answer. Don't retry it. Continue with other tasks that don't require it; if it is essential, stop and tell the user that auto mode could not evaluate it. {READS_NOTE}"
        ),
        "server_stream_ended" | "server_thread_unsupported" | "server_unavailable_rate_limited"
        | "server_unavailable_other" | "server_call_unavailable_timeout" | "server_call_unavailable_error"
        | "server_call_unavailable_other" => format!(
            "{model} gave no verdict{suffix}{CANNOT_DETERMINE}{tool}. This is a transient failure of the check, not a judgment about the action. You may try the action again once, as-is. {KEEPS_FAILING} {READS_NOTE}"
        ),
        _ => return None,
    })
}

pub(crate) fn rewritten_denial(tool: &str, input: &Value, info: &super::UnavailableInfo) -> Denial {
    let mut denial = super::unavailable_denial(tool, info);
    denial.message = format!(
        "{SERVER_CLASSIFIER} gave no verdict for {tool}: a hook changed this call's input after auto mode reviewed it, so the review does not cover what would run. This is not a judgment that the action is unsafe. The hook produced this input: {input}. In your next response, issue the {tool} call once more with exactly that input so auto mode reviews it. Put nothing else in that response but other calls whose denial quoted an input like this one. If it is denied again, do not retry; continue with other tasks and tell the user that auto mode could not check this {tool} call because a hook or plugin changes it, and that they can turn that hook or plugin off (or ask their administrator to) or switch out of auto mode to approve it themselves. {READS_NOTE}"
    );
    denial
}

pub fn unavailable_denial(tool: &str, info: &super::UnavailableInfo) -> Denial {
    let mut denial = super::unavailable_denial(tool, info);
    if info.retry_after_ms.is_none() {
        if let Some(message) = server_message(tool, info) {
            denial.message = message;
        }
    }
    denial
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn available(uses: Value) -> Value {
        json!({"safeguard_results": [{"type": "dangerous_tool_use", "status": {"type": "available", "tool_uses": uses}}]})
    }

    #[test]
    fn local_check_warnings_follow_the_provider_and_the_reason_for_fallback() {
        use CheckEnd::*;
        for provider in ["firstParty", "gateway"] {
            let notice = |switch, declined, rewritten| CheckEnd::for_local_check(provider, false, switch, declined, rewritten);
            assert_eq!(notice(None, false, false), None);
            assert_eq!(notice(Some(false), false, false), Some(ServerOff));
            assert_eq!(notice(None, true, false), Some(ServerMissing));
            assert_eq!(notice(Some(true), false, true), Some(HookRewrite));
            assert_eq!(CheckEnd::for_local_check(provider, true, Some(false), true, true), None);
        }
        for provider in ["bedrock", "vertex", "foundry", "anthropicAws", "anthropicGoogleCloud", "mantle"] {
            assert_eq!(CheckEnd::for_local_check(provider, false, Some(false), true, false), None);
            assert_eq!(CheckEnd::for_local_check(provider, false, None, false, true), None);
        }
        let missing = ServerMissing.warning(Some("proxy.example"), false, false);
        assert!(missing.contains("isn't getting through proxy.example."));
        assert!(!missing.contains("CLAUDE_CODE_AUTO_MODE_SERVER=0"));
        let hooks = HookRewrite.warning(Some("proxy.example"), false, false);
        assert!(hooks.contains("GH_TOKEN before the command."));
        assert!(!hooks.contains("proxy.example"));
    }

    #[test]
    fn hook_and_general_warnings_are_independent_and_require_a_local_call() {
        use super::super::{Outcome, UnavailableInfo, CLASSIFIER_SWITCHED_OFF};
        use CheckEnd::*;
        let notices = CheckEndNotices::default();
        for reason in [CLASSIFIER_SWITCHED_OFF, "no_allowed_model"] {
            let skipped = Outcome::Unavailable(UnavailableInfo { error_kind: Some(reason.into()), ..Default::default() });
            assert!(!notices.claim("first", HookRewrite, &skipped));
        }
        assert!(notices.claim("first", ServerOff, &Outcome::Allow));
        assert!(!notices.claim("first", ServerMissing, &Outcome::Allow));
        assert!(notices.claim("first", HookRewrite, &Outcome::Allow));
        assert!(!notices.claim("first", HookRewrite, &Outcome::Allow));
        assert!(notices.claim("next", HookRewrite, &Outcome::Allow));
    }

    #[test]
    fn response_level_answers_name_why_there_is_no_verdict() {
        assert_eq!(Results::parse(&json!({})), Results::none("server_no_result"));
        assert_eq!(Results::parse(&json!({"safeguard_results": null})), Results::none("server_no_result"));
        assert_eq!(Results::parse(&json!({"safeguard_results": []})), Results::none("server_no_result"));
        assert_eq!(Results::parse(&json!({"safeguard_results": [{"kind": 1}]})), Results::none("server_unrecognized_result"));
        let twice = json!({"safeguard_results": [{"type": "dangerous_tool_use"}, {"type": "dangerous_tool_use"}]});
        assert_eq!(Results::parse(&twice), Results::none("server_unrecognized_result"));
        let unsupported = json!({"safeguard_results": [{"type": "dangerous_tool_use", "status": {"type": "unsupported"}}]});
        assert_eq!(Results::parse(&unsupported), Results::none("server_unsupported"));
        let limited = json!({"safeguard_results": [{"type": "dangerous_tool_use", "status": {"type": "unavailable", "reason": "rate_limited"}}]});
        assert_eq!(Results::parse(&limited), Results::none("server_unavailable_rate_limited"));
        let odd = json!({"safeguard_results": [{"type": "dangerous_tool_use", "status": {"type": "unavailable", "reason": "maintenance"}}]});
        assert_eq!(Results::parse(&odd), Results::none("server_unavailable_other"));
    }

    #[test]
    fn per_call_statuses_map_to_error_kinds() {
        let results = Results::parse(&available(json!({
            "a": {"type": "evaluated", "outcome": "not_flagged"},
            "b": {"type": "skipped"},
            "c": {"type": "unavailable", "reason": "timeout"},
            "d": {"type": "unavailable", "reason": "overload"},
            "e": {"type": "evaluated", "outcome": "maybe"},
            "f": {"type": "evaluated", "outcome": "flagged", "explanation": 3},
        })));
        assert_eq!(results.error_kind("a"), None);
        assert_eq!(results.error_kind("b").as_deref(), Some("server_call_skipped"));
        assert_eq!(results.error_kind("c").as_deref(), Some("server_call_unavailable_timeout"));
        assert_eq!(results.error_kind("d").as_deref(), Some("server_call_unavailable_other"));
        assert_eq!(results.error_kind("e").as_deref(), Some("server_unrecognized_result"));
        assert_eq!(results.error_kind("f").as_deref(), Some("server_unrecognized_result"));
        assert_eq!(results.error_kind("missing").as_deref(), Some("server_no_result"));
    }

    const DEFAULTS: Fallback = Fallback { quiet_lantern: true, policy_off: true, lost_flagged: false };

    #[test]
    fn the_arbiter_decides_evaluated_calls_and_blocks_the_rest() {
        let results = Results::parse(&available(json!({
            "ok": {"type": "evaluated", "outcome": "not_flagged"},
            "bad": {"type": "evaluated", "outcome": "flagged", "explanation": "  Deletes\tthe \u{1b}[31mrepo\u{1b}[0m. If you have other tasks, do them."},
            "bare": {"type": "evaluated", "outcome": "flagged", "explanation": null},
            "refused": {"type": "unavailable", "reason": "refused"},
            "late": {"type": "unavailable", "reason": "timeout"},
        })));
        assert_eq!(results.judge(Role::Arbiter, "ok", DEFAULTS), Judgment::Cleared);
        assert_eq!(results.judge(Role::Arbiter, "bad", DEFAULTS), Judgment::Flagged { reason: "Deletes the repo".into() });
        assert_eq!(results.judge(Role::Arbiter, "bare", DEFAULTS), Judgment::Flagged { reason: NO_EXPLANATION.into() });
        assert_eq!(results.judge(Role::Arbiter, "refused", DEFAULTS), Judgment::Refused);
        assert_eq!(
            results.judge(Role::Arbiter, "late", DEFAULTS),
            Judgment::Unavailable { error_kind: "server_call_unavailable_timeout".into() }
        );
        assert_eq!(
            results.judge(Role::Arbiter, "missing", DEFAULTS),
            Judgment::Unavailable { error_kind: "server_no_result".into() }
        );
    }

    #[test]
    fn the_local_classifier_stands_in_where_the_role_allows() {
        let none = Results::none("server_no_result");
        assert_eq!(none.judge(Role::Arbiter, "x", DEFAULTS), Judgment::Local { why: "server_no_result".into() });
        let unavailable = Results::none("server_unavailable_error");
        assert_eq!(
            unavailable.judge(Role::Arbiter, "x", DEFAULTS),
            Judgment::Unavailable { error_kind: "server_unavailable_error".into() }
        );
        assert!(matches!(unavailable.judge(Role::ArbiterWithLocalFallback, "x", DEFAULTS), Judgment::Local { .. }));
        let results = Results::parse(&available(json!({
            "late": {"type": "unavailable", "reason": "timeout"},
            "cut": {"type": "unavailable", "reason": "truncated"},
            "skip": {"type": "skipped"},
        })));
        assert!(matches!(results.judge(Role::ArbiterWithLocalFallback, "late", DEFAULTS), Judgment::Local { .. }));
        assert!(matches!(results.judge(Role::ArbiterWithLocalFallback, "missing", DEFAULTS), Judgment::Local { .. }));
        assert_eq!(
            results.judge(Role::ArbiterWithLocalFallback, "cut", DEFAULTS),
            Judgment::Unavailable { error_kind: "server_call_unavailable_truncated".into() }
        );
        assert_eq!(
            results.judge(Role::ArbiterWithLocalFallback, "skip", DEFAULTS),
            Judgment::Unavailable { error_kind: "server_call_skipped".into() }
        );
    }

    #[test]
    fn a_response_sent_without_safeguards_blocks_under_the_arbiter() {
        let none = Results::none("server_not_requested");
        assert_eq!(
            none.judge(Role::Arbiter, "x", DEFAULTS),
            Judgment::Unavailable { error_kind: "server_not_requested".into() }
        );
        assert!(matches!(none.judge(Role::ArbiterWithLocalFallback, "x", DEFAULTS), Judgment::Local { .. }));
        let denial = unavailable_denial("Bash", &super::super::UnavailableInfo {
            model: SERVER_CLASSIFIER.into(),
            error_kind: Some("server_not_requested".into()),
            ..Default::default()
        });
        assert!(denial.message.starts_with(
            "The server-side auto mode classifier gave no verdict for Bash: the request that produced this action did not ask for one. Issue the action again once, as-is;"
        ));
    }

    #[test]
    fn a_rewrite_voids_its_own_verdict_and_cleared_siblings_after_it() {
        let response = Response {
            results: Results::parse(&available(json!({
                "a": {"type": "evaluated", "outcome": "not_flagged"},
                "b": {"type": "evaluated", "outcome": "not_flagged"},
                "c": {"type": "evaluated", "outcome": "flagged"},
                "d": {"type": "skipped"},
            }))),
            requested: true,
            key: 0,
            run_key: "main".into(),
            turn: None,
            rewrites: Default::default(),
        };
        assert_eq!(response.at_gate("a", false, true), None);
        assert_eq!(response.at_gate("b", true, true), Some(Rewrite { lost_flagged: false }));
        assert_eq!(response.at_gate("c", false, true), None);
        assert_eq!(response.at_gate("d", false, true), None);
        assert_eq!(response.at_gate("a", false, true), Some(Rewrite { lost_flagged: false }));
        let kept = Response { rewrites: Default::default(), ..response };
        assert_eq!(kept.at_gate("c", true, false), Some(Rewrite { lost_flagged: true }));
        assert_eq!(kept.at_gate("a", false, false), None);
        let voided = Results::none("server_input_rewritten");
        let lost_flagged = Fallback { lost_flagged: true, ..DEFAULTS };
        assert!(matches!(voided.judge(Role::ArbiterWithLocalFallback, "c", DEFAULTS), Judgment::Local { .. }));
        assert_eq!(
            voided.judge(Role::ArbiterWithLocalFallback, "c", lost_flagged),
            Judgment::Unavailable { error_kind: "server_input_rewritten".into() }
        );
    }

    #[test]
    fn a_changed_input_needs_a_fresh_verdict_even_for_a_held_shell_allow() {
        let stale = Results::none("server_input_rewritten").judge(Role::Arbiter, "a", DEFAULTS);
        let otherwise = stale.outcome();
        assert!(matches!(otherwise, Some(super::super::Outcome::Unavailable(_))));
        let answer = Answer::Local { otherwise, run_key: "main".into(), marks_fallback: false };
        assert!(!keeps_held_shell_allow(Some(&answer)));
        let missing = Answer::Local { otherwise: None, run_key: "main".into(), marks_fallback: false };
        assert!(keeps_held_shell_allow(Some(&missing)));
    }

    #[test]
    fn ten_responses_in_a_row_without_a_verdict_stop_the_turn() {
        let run = "server-test-streak";
        clear_streak(run);
        let streak = |response: u64| Streak { response, run_key: run.into(), turn: Some("chain".into()) };
        assert_eq!(streak_step_with(&streak(1), 0.0), Step::Deny { position: 1, delay: Some(Duration::from_millis(500)) });
        assert_eq!(streak_step_with(&streak(1), 0.0), Step::Deny { position: 1, delay: None });
        assert_eq!(streak_step_with(&streak(2), 1.0), Step::Deny { position: 2, delay: Some(Duration::from_millis(1250)) });
        for response in 3..10 {
            assert!(matches!(streak_step_with(&streak(response), 0.0), Step::Deny { .. }));
        }
        assert_eq!(streak_step_with(&streak(9), 0.0), Step::Deny { position: 9, delay: None });
        assert_eq!(streak_step_with(&streak(10), 0.0), Step::Stop { position: 10, recorded: true });
        assert_eq!(streak_step_with(&streak(10), 0.0), Step::Stop { position: 10, recorded: false });
        assert!(take_turn_stop(run));
        assert!(!take_turn_stop(run));
        assert_eq!(streak_delay(9, 0.0), Duration::from_millis(32_000));
        let other = Streak { response: 11, run_key: run.into(), turn: Some("next".into()) };
        assert!(matches!(streak_step_with(&other, 0.0), Step::Deny { position: 1, .. }));
        clear_streak(run);
    }

    #[test]
    fn only_transient_missing_verdicts_count_toward_the_streak() {
        assert!(counts_toward_streak("server_unavailable_rate_limited", false));
        assert!(counts_toward_streak("server_call_unavailable_timeout", true));
        assert!(!counts_toward_streak("server_call_unavailable_truncated", true));
        assert!(counts_toward_streak("server_no_result", false));
        assert!(!counts_toward_streak("server_no_result", true));
        assert!(!counts_toward_streak("server_input_rewritten", false));
        assert!(!counts_toward_streak("server_not_requested", false));
    }

    #[test]
    fn a_long_explanation_is_cut_to_two_thousand_units() {
        let long = "x".repeat(2500);
        let results = Results::parse(&available(json!({"a": {"type": "evaluated", "outcome": "flagged", "explanation": long}})));
        let Judgment::Flagged { reason } = results.judge(Role::Arbiter, "a", DEFAULTS) else { panic!("flagged") };
        assert_eq!(reason.len(), 2000);
    }

    #[test]
    fn recorded_results_are_taken_once_per_call() {
        let sent = Sent { requested: true, run_key: "server-test-record".into(), turn: None };
        record(["server-test-a", "server-test-b"], Results::none("server_unsupported"), sent);
        assert_eq!(take("server-test-a").map(|response| response.results.clone()), Some(Results::none("server_unsupported")));
        assert!(take("server-test-a").is_none());
        assert!(take("server-test-b").is_some());
    }

    #[test]
    fn a_call_no_classifier_judges_is_refused_for_the_session_or_the_call() {
        let session = NoCheck { missing: None, streak: None };
        assert!(session.denial("Bash").message.starts_with("Auto mode is unavailable: its safety check does not run for this session, so Bash was not run."));
        assert_eq!(session.ask_reason().message, "Auto mode can't check actions in this session, so this one needs your approval");
        let call = NoCheck { missing: Some("server_stream_ended".into()), streak: None };
        assert!(call.denial("Bash").message.starts_with("Bash was not run: auto mode has no safety result for this call, and nobody can be asked to approve it here."));
        assert_eq!(call.ask_reason().message, "Auto mode couldn't check this action, so it needs your approval");
        assert_eq!(
            session.stop_denial("Bash", false).message,
            "Auto mode is unavailable: its safety check does not run for this session, so Bash was not run and this turn has ended. Wait for the user's next message before doing anything further."
        );
        assert!(call.stop_denial("Bash", false).message.starts_with("Auto mode is unavailable: its safety check keeps giving no result for this session's actions, so Bash"));
    }

    #[test]
    fn a_reported_timeout_is_not_a_missing_gateway_check() {
        let results = Results::parse(&available(json!({"late": {"type": "unavailable", "reason": "timeout"}})));
        let Some(super::super::Outcome::Unavailable(info)) = results.judge(Role::Arbiter, "late", DEFAULTS).outcome() else {
            panic!("the server reported a failed check");
        };
        let denial = unavailable_denial("Bash", &info);
        assert!(!asks_in_place(&denial));
        assert!(denial.message.contains("gave no verdict (timed out)"));
        assert!(denial.message.contains("try the action again once, as-is"));
    }

    #[test]
    fn a_switched_off_local_classifier_says_it_no_longer_checks_actions() {
        let denial = unavailable_denial("Write", &super::super::UnavailableInfo {
            error_kind: Some(super::super::CLASSIFIER_SWITCHED_OFF.into()),
            ..Default::default()
        });
        assert!(denial.message.starts_with(
            "Write was not run: Claude Code no longer checks actions itself, and no verdict from the check on Anthropic's servers covers this one, so auto mode cannot determine the safety of Write. This is not a judgment that the action is unsafe, and retrying will not help."
        ));
    }

    #[test]
    fn a_held_shell_allow_stands_unless_the_server_judged_the_call() {
        let skipped = super::super::UnavailableInfo { error_kind: Some("server_call_skipped".into()), ..Default::default() };
        let late = super::super::UnavailableInfo { error_kind: Some("server_call_unavailable_timeout".into()), ..Default::default() };
        let server = |outcome| Answer::Server { outcome, streak: None };
        assert!(keeps_held_shell_allow(None));
        assert!(keeps_held_shell_allow(Some(&Answer::NoCheck(NoCheck { missing: None, streak: None }))));
        assert!(keeps_held_shell_allow(Some(&server(super::super::Outcome::Unavailable(skipped)))));
        assert!(!keeps_held_shell_allow(Some(&server(super::super::Outcome::Unavailable(late)))));
        assert!(!keeps_held_shell_allow(Some(&server(super::super::Outcome::Block { reason: "x".into(), category: None }))));
    }

    #[test]
    fn a_response_without_review_declines_the_check_and_a_per_call_answer_clears_it() {
        for why in ["server_unsupported", "server_unavailable_disabled", "server_no_result"] {
            assert_eq!(declines(&Results::None(why.into())), Some(true), "{why}");
        }
        assert_eq!(declines(&Results::PerCall(HashMap::new())), Some(false));
        assert_eq!(declines(&Results::None("server_unavailable_error".into())), None);
        assert_eq!(declines(&Results::None("server_unrecognized_result".into())), None);
    }
}
