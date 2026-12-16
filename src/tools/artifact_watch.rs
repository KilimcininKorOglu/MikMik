use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::Duration;

use serde_json::{json, Value};

use super::artifact::{frame_send_to, Link};
use super::{Runtime, TaskInfo};

pub(super) const WATCH_CAP: usize = 25;
const BASE_MS: u64 = 1_000;
const CAP_MS: u64 = 30_000;
const MIN_UPTIME_MS: i64 = 60_000;
const MAX_FAILURES: u32 = 10;
const IDLE_TTL_MS: i64 = 12_600_000;
const HANDSHAKE_MS: u64 = 150_000;
const KEEPALIVE_MS: u64 = 25_000;
const KEEPALIVE_DEADLINE_MS: u64 = KEEPALIVE_MS * 3 + 5_000;
const LIVE_PING_MS: u64 = 25_000;
const SYNC_TOKEN_MS: i64 = 900_000;
const LIVE_TOKEN_MS: i64 = 3_600_000;
const SYNC_TOKEN_FLOOR_MS: i64 = 300_000;
const LIVE_TOKEN_FLOOR_MS: i64 = 1_800_000;
const LEASE_MARGIN_MS: i64 = 60_000;
const EXPIRY_SLACK_MS: i64 = 90_000;
const SPREAD_MIN_MS: u64 = 1_000;
const SPREAD_MAX_MS: u64 = 20_000;
const CLOSE_SYNC_STALLED: &str = "4503";
const CLOSE_REVOKED: &str = "4403";
const CLOSE_LIVE_EXPIRED: &str = "4001";
const LINEAGE_EXPIRED: &str = "TOKEN_REFRESH_DECLINED_REASON_LINEAGE_EXPIRED";
const SURFACE_BURST: u32 = 10;
const SURFACE_REFILL_MS: i64 = 2_000;
const VERSION_NOTICES: &str = "passive";
const SYNC_PROTOCOL: &str = "frame-sync.v1";
const LIVE_PROTOCOL: &str = "frame-live.v1";
const SURFACED_KEEP: usize = 8;
const LIFECYCLE: &str = "artifact-watch-lifecycle";
const CLOCK_SKEW_MS: i64 = 600_000;

use crate::util::now_ms_i64 as now_ms;

fn lease_mode() -> bool {
    super::artifact_def::rollout("tengu_slate_lantern_ember", true)
}

struct Bucket {
    tokens: u32,
    last: i64,
}

impl Bucket {
    fn full() -> Bucket {
        Bucket { tokens: SURFACE_BURST, last: now_ms() }
    }

    fn try_consume(&mut self) -> bool {
        let now = now_ms();
        let earned = (now - self.last) / SURFACE_REFILL_MS;
        if earned > 0 {
            self.tokens = SURFACE_BURST.min(self.tokens.saturating_add(earned as u32));
            self.last += earned * SURFACE_REFILL_MS;
        }
        if self.tokens > 0 {
            self.tokens -= 1;
            return true;
        }
        false
    }
}

struct Lease {
    transport: Transport,
    token: String,
    exp_ms: i64,
    ver: String,
    opened: bool,
    failed_dials: u32,
}

impl Lease {
    fn reusable(&self, now: i64) -> bool {
        let margin = match self.transport {
            Transport::Sync => LEASE_MARGIN_MS,
            Transport::Live => HANDSHAKE_MS as i64 + MIN_UPTIME_MS + LEASE_MARGIN_MS,
        };
        self.exp_ms - now >= margin
    }

    fn keeps(&mut self, expired: bool, refused: bool, healthy: bool) -> bool {
        if expired || refused {
            return false;
        }
        if healthy {
            self.failed_dials = 0;
            return true;
        }
        self.failed_dials += 1;
        self.failed_dials < 3
    }
}

fn token_owner(token: &str) -> Option<(String, String)> {
    use base64::Engine as _;
    let mut parts = token.splitn(3, '.');
    let account = parts.next()?;
    let org = parts.next().filter(|org| !org.is_empty())?;
    let decoded = String::from_utf8(base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(account).ok()?).ok()?;
    let lower_uuid = decoded.len() == 36 && is_uuid(&decoded) && decoded.chars().all(|c| !c.is_ascii_uppercase());
    (lower_uuid && base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&decoded) == account).then(|| (decoded, org.to_string()))
}

fn signed_in_owner() -> Option<(String, Option<String>)> {
    let text = std::fs::read_to_string(crate::config::global_config_path()).ok()?;
    let account = serde_json::from_str::<Value>(&text).ok()?.get("oauthAccount")?.clone();
    let uuid = account.get("accountUuid")?.as_str()?.to_string();
    let org = account.get("organizationUuid").and_then(Value::as_str).filter(|org| !org.is_empty()).map(str::to_string);
    Some((uuid, org))
}

fn owned_by_session(token: &str) -> bool {
    match (token_owner(token), signed_in_owner()) {
        (Some((account, org)), Some((signed, signed_org))) => account == signed && Some(org) == signed_org,
        _ => false,
    }
}

fn remote() -> bool {
    crate::env_registry::env_bool("CLAUDE_CODE_REMOTE")
}

pub(super) fn live_on() -> bool {
    super::artifact_def::live_watch()
}

fn presence_on() -> bool {
    crate::env_registry::env_tri("CLAUDE_CODE_ARTIFACT_PRESENCE").unwrap_or_else(|| super::artifact_def::rollout("tengu_brass_plover", true))
}

fn off_reason() -> Option<&'static str> {
    if !live_on() {
        Some("flag_off")
    } else if remote() {
        Some("remote")
    } else {
        None
    }
}

fn sync_live() -> bool {
    live_on() && presence_on() && !remote()
}

pub(super) fn holds_watches(publish_context: &str) -> bool {
    matches!(publish_context, "interactive" | "sdk" | "bg_session")
}

pub(super) fn is_slug(slug: &str) -> bool {
    static SLUG: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$").unwrap());
    SLUG.is_match(slug)
}

fn order(a: &str, b: &str) -> Option<i64> {
    super::artifact_frame::version_order(a, b)
}

fn plausible(ver: &str) -> bool {
    let Some((stamp, _)) = ver.split_once('-') else { return false };
    (1..=15).contains(&stamp.len())
        && stamp.bytes().all(|b| b.is_ascii_digit())
        && stamp.parse::<i64>().is_ok_and(|seconds| seconds.saturating_mul(1000) <= now_ms() + CLOCK_SKEW_MS)
}

fn notice_version(ver: &str) -> bool {
    static VER: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^\d{1,15}-[0-9a-f]{1,32}$").unwrap());
    VER.is_match(ver)
}

fn frame_version(ver: &str) -> bool {
    static VER: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^[A-Za-z0-9._-]{1,64}$").unwrap());
    VER.is_match(ver)
}

fn later(a: Option<String>, b: Option<String>) -> Option<String> {
    match (a, b) {
        (Some(a), Some(b)) => Some(if order(&a, &b).is_some_and(|gap| gap < 0) { b } else { a }),
        (a, b) => a.or(b),
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Transport {
    Sync,
    Live,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Socket {
    Connecting,
    Open,
    Waiting,
}

struct Supervisor {
    url: String,
    explicit: bool,
    armed_via: &'static str,
    watched_since: i64,
    last_activity_at: i64,
    carried_ver: Option<String>,
    surfaced: Vec<String>,
    task_id: String,
    run_id: String,
    socket: Socket,
    transport: Transport,
    armed_at: i64,
    lease: Option<Lease>,
    renewable: bool,
    booted_version: Option<String>,
    expiry_announced: bool,
    bucket: Bucket,
    rate_suppressed: bool,
    pick_up: bool,
    wire: bool,
    opening: Option<(super::artifact_autoreact::ArmTerms, String)>,
    consecutive_failures: u32,
    stalled_since: Option<i64>,
    last_stalled_at: Option<i64>,
    stall_out_after: Option<i64>,
    next_rewatch_at: Option<i64>,
    last_failure: Option<String>,
    stop: tokio::sync::watch::Sender<bool>,
    rt: Weak<Runtime>,
}

struct Heard {
    ver: String,
    told_to: HashSet<String>,
}

struct Outcome {
    outcome: &'static str,
    reason: String,
    at: i64,
}

#[derive(Default)]
struct Live {
    supervisors: HashMap<String, Supervisor>,
    heard: HashMap<String, Heard>,
    in_flight: HashSet<String>,
    arm_outcomes: HashMap<String, Outcome>,
    announced: HashSet<String>,
    own_vers: HashMap<String, Vec<String>>,
    publishing: HashMap<String, usize>,
    most_recent_publish: Option<String>,
    stopped: HashSet<String>,
    task_stops: Vec<String>,
}

static LIVE: LazyLock<Mutex<Live>> = LazyLock::new(Mutex::default);

fn live<T>(f: impl FnOnce(&mut Live) -> T) -> T {
    f(&mut LIVE.lock().unwrap_or_else(|poisoned| poisoned.into_inner()))
}

static PASSIVE: Mutex<Vec<String>> = Mutex::new(Vec::new());

pub(crate) fn take_passive_notices() -> Vec<String> {
    std::mem::take(&mut *PASSIVE.lock().unwrap_or_else(|poisoned| poisoned.into_inner()))
}

pub(super) fn passive_notice(text: String) {
    PASSIVE.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).push(text);
}

pub(crate) fn pause_auto_replies(chord: bool) -> usize {
    let paused = super::artifact_autoreact::pause_on_interrupt();
    pause_receipt(session_runtime().as_deref(), super::artifact_autoreact::paused_notice(paused, chord, true));
    paused
}

pub(super) fn pause_receipt(rt: Option<&Runtime>, notice: Option<(String, bool)>) {
    match notice {
        Some((text, true)) => passive_notice(text),
        Some((text, false)) => {
            if let Some(rt) = rt {
                rt.push_notification(text, json!({"kind": "task-notification", "source": "artifact-auto-react-stop-disclosure", "nonDurableStop": true}));
            }
        }
        None => {}
    }
}

pub(crate) fn auto_replies_running() -> bool {
    super::artifact_autoreact::replies_running()
}

pub(crate) fn user_turn() {
    super::artifact_autoreact::human_turn();
}

pub(super) fn reply_task(slug: &str) -> Option<(String, bool)> {
    live(|state| state.supervisors.get(slug).filter(|sup| sup.wire && sup.socket != Socket::Waiting).map(|sup| (sup.task_id.clone(), sup.socket == Socket::Open)))
}

pub(super) fn reply_task_open(slug: &str) -> Option<bool> {
    reply_task(slug).map(|(_, open)| open)
}

pub(super) fn resume_replies_in_place(slug: &str) -> Value {
    let Some(rt) = session_runtime() else { return Value::Null };
    let watch = live(|state| state.supervisors.get(slug).filter(|sup| sup.wire && sup.socket != Socket::Waiting).map(|sup| (sup.socket == Socket::Open, sup.url.clone())));
    let url = watch.as_ref().map_or_else(|| super::artifact::artifact_url(slug), |(_, url)| url.clone());
    let name = artifact_name(slug, &url);
    super::artifact_autoreact::resume_in_place(&rt, slug, &url, &name, watch.map(|(open, _)| open)).map_or(Value::Null, |outcome| json!(outcome))
}

pub(crate) fn teardown_for_handoff() {
    super::artifact_autoreact::ledger::retire();
    live(|state| {
        let slugs: Vec<String> = state.supervisors.keys().cloned().collect();
        for slug in slugs {
            retire(state, &slug);
        }
        state.arm_outcomes.clear();
        state.announced.clear();
    });
}

pub(crate) fn ambient(task_id: &str) -> bool {
    live(|state| state.supervisors.values().any(|sup| sup.task_id == task_id))
}

fn hear(state: &mut Live, slug: &str, ver: &str) {
    if !plausible(ver) {
        return;
    }
    let newer = state.heard.get(slug).map_or(Some(1), |heard| order(ver, &heard.ver));
    if newer.is_some_and(|gap| gap > 0) {
        state.heard.insert(slug.to_string(), Heard { ver: ver.to_string(), told_to: HashSet::new() });
    }
}

pub(super) fn known_behind(slug: &str, base: &str) -> Option<String> {
    live(|state| behind(state, slug, base))
}

fn behind(state: &Live, slug: &str, held: &str) -> Option<String> {
    let sup = state.supervisors.get(slug)?;
    let heard = state.heard.get(slug).map(|heard| heard.ver.clone()).filter(|ver| plausible(ver));
    let carried = sup.carried_ver.clone().filter(|ver| plausible(ver));
    let live_ver = later(heard, carried)?;
    if state.publishing.get(slug).is_some_and(|count| *count > 0) || state.own_vers.get(slug).is_some_and(|vers| vers.contains(&live_ver)) {
        return None;
    }
    order(&live_ver, held).filter(|gap| *gap > 0).map(|_| live_ver)
}

fn untold(state: &Live, slug: &str, held: &str, agent: &str) -> Option<String> {
    let live_ver = behind(state, slug, held)?;
    let told = state.heard.get(slug).is_some_and(|heard| heard.ver == live_ver && heard.told_to.contains(agent));
    (!told).then_some(live_ver)
}

fn told(state: &mut Live, slug: &str, ver: &str, agent: &str) {
    if !plausible(ver) {
        return;
    }
    if let Some(heard) = state.heard.get_mut(slug) {
        if heard.ver == ver {
            heard.told_to.insert(agent.to_string());
            return;
        }
        if order(&heard.ver, ver).is_some_and(|gap| gap >= 0) {
            return;
        }
    }
    state.heard.insert(slug.to_string(), Heard { ver: ver.to_string(), told_to: HashSet::from([agent.to_string()]) });
}

pub(super) fn note_own_publish(slug: &str, ver: &str, main_loop: bool) {
    if !frame_version(ver) {
        return;
    }
    live(|state| {
        let vers = state.own_vers.entry(slug.to_string()).or_default();
        if !vers.iter().any(|known| known == ver) {
            vers.push(ver.to_string());
        }
        if let Some(sup) = state.supervisors.get_mut(slug) {
            sup.last_activity_at = now_ms();
        }
        if main_loop {
            state.most_recent_publish = Some(slug.to_string());
        }
    });
}

pub(super) struct Publishing(String);

impl Publishing {
    pub(super) fn begin(slug: &str) -> Publishing {
        live(|state| *state.publishing.entry(slug.to_string()).or_default() += 1);
        Publishing(slug.to_string())
    }
}

impl Drop for Publishing {
    fn drop(&mut self) {
        live(|state| {
            if let Some(count) = state.publishing.get_mut(&self.0) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    state.publishing.remove(&self.0);
                }
            }
        });
    }
}

const NOTICE_ACTIONS: [&str; 22] = [
    "read", "list_files", "read_file", "list_assets", "read_asset", "upload_asset", "delete_asset", "copy_from", "comments", "reply", "resolve",
    "watch", "resume_replies", "verify", "open", "read_db", "write_db", "get_endpoints", "call_endpoint", "run_script", "pin", "unpin",
];

const READ_NEWER: &str = "[This read is of a newer version than the one you had. If you have local edits made from the older version, merge them onto it before you publish.]";

fn published_after(ver: &str) -> String {
    format!("[Version {ver} of this artifact was published after the version you have. Before you publish to it, fetch the artifact's URL again and merge your edits onto that version.]")
}

const NOTICE_ROOM: usize = 100_000;

pub(super) struct Held {
    slug: String,
    held: String,
    is_read: bool,
    agent: String,
}

pub(super) fn held_before(input: &Value, agent: &str) -> Option<Held> {
    let action = input.get("action").and_then(Value::as_str)?;
    if !NOTICE_ACTIONS.contains(&action) {
        return None;
    }
    let slug = super::artifact::slug_of(input.get("url").and_then(Value::as_str)?)?;
    let held = super::artifact_frame::viewed_version(&slug)?;
    if !super::artifact_frame::viewed_by(&slug, &held, agent) {
        return None;
    }
    let is_read = action == "read" && input.get("version").is_none();
    Some(Held { slug, held, is_read, agent: agent.to_string() })
}

pub(super) fn add_notice(held: Option<Held>, output: &mut super::ToolOutput) {
    let Some(held) = held else { return };
    if output.is_error {
        return;
    }
    let delivered = output.result.as_ref().and_then(|data| {
        let read = data.get("read");
        let artifact_read = data.get("artifactRead").or_else(|| read.and_then(|read| read.get("artifactRead")));
        artifact_read.and_then(|read| read.get("ver")).and_then(Value::as_str).map(str::to_string)
    });
    let delivered = delivered.or_else(|| held.is_read.then(|| super::artifact_frame::viewed_version(&held.slug)).flatten());
    if held.is_read {
        let read_ok = output.result.as_ref().and_then(|data| data.get("read")).and_then(|read| read.get("code")) == Some(&json!(200));
        if !read_ok || delivered.as_deref().is_some_and(|ver| !order(ver, &held.held).is_some_and(|gap| gap > 0)) {
            return;
        }
    }
    let live_ver = live(|state| untold(state, &held.slug, &held.held, &held.agent));
    let Some(live_ver) = live_ver else { return };
    let notice = if held.is_read {
        READ_NEWER.to_string()
    } else if notice_version(&live_ver) {
        published_after(&live_ver)
    } else {
        return;
    };
    if output.content.chars().count() + notice.chars().count() + 2 > NOTICE_ROOM {
        return;
    }
    output.content = if output.content.is_empty() { notice } else { format!("{notice}\n\n{}", output.content) };
    if delivered.as_deref().is_none_or(|ver| ver == live_ver || order(ver, &live_ver).is_some_and(|gap| gap > 0)) {
        live(|state| told(state, &held.slug, &live_ver, &held.agent));
    }
}

fn armed_task(how: &str) -> &'static str {
    match how {
        "attach" => "attached via /artifacts",
        "watch" => "watch requested",
        "resume" => "resume requested",
        "session_resume" => "re-armed on session resume",
        "mcp_write" => "presence while editing via MCP",
        "watch_stopped" => "watch requested; auto-replies since stopped",
        _ => "auto-armed on publish",
    }
}

fn armed_idle(how: &str) -> &'static str {
    match how {
        "attach" => "automatically when you attached this artifact from /artifacts",
        "watch" | "watch_stopped" => "when you asked to watch this artifact",
        "resume" => "when you asked to resume its comment auto-replies",
        "session_resume" => "automatically when this session was resumed",
        "mcp_write" => "automatically when this session edited this page through an MCP tool",
        _ => "automatically when you published this artifact",
    }
}

fn armed_shown(explicit: bool, how: &'static str) -> &'static str {
    if explicit {
        "watch"
    } else if how == "watch" {
        "watch_stopped"
    } else {
        how
    }
}

fn task_description(url: &str, explicit: bool, how: &'static str) -> String {
    format!("live updates for artifact {url} ({})", armed_task(armed_shown(explicit, how)))
}

const OTHER_ORG: &str = "this Artifact is in another of the user's organizations, or one they are no longer part of, not the one this session is signed in to";
const RELOGIN: &str = "the user runs /login and signs in to that organization, if they still can";
const PUBLIC_OUTSIDE: &str = "this is a public artifact from outside the user's organization: it can be read, but not watched";
const ORG_POLICY: &str = "disabled by your organization's policy";
const NO_RETURN: &str = "it will not come back on its own \u{2014} watch it again only if the user asks or your current task still depends on its republishes";
const WATCH_NEXT_TIME: &str = "watch it again when you next work on this artifact";
const SWITCHED_OFF: &str = "there is nothing to re-watch while live updates are switched off";
const WATCH_AGAIN: &str = "pass action \"watch\" with its url if you still need that";

pub(super) fn reason_text(reason: &str) -> Option<String> {
    Some(match reason {
        "flag_off" => "live watching is switched off in this session, so this session does not keep track of new versions of this artifact published elsewhere".into(),
        "publish_context" => "only a main-loop session (interactive, SDK, or background) holds the watch, not a subagent, teammate, or print session".into(),
        "stop_latched" => "watching this artifact was stopped earlier in this session; do not retry on your own. If the user asks you to resume watching it, call the watch action (in permission modes that prompt, they confirm it there)".into(),
        "remote" => "remote sessions do not hold the watch".into(),
        "cp_override" => "the artifact control plane is overridden to a local stack, so the live edge is not reachable".into(),
        "egress_denied" => "network egress to the claude.ai edge is denied by policy, so this session does not keep track of new versions of this artifact published elsewhere".into(),
        "not_found" => "no such artifact for this account (it was deleted, or it has not been shared with the user)".into(),
        "other_org" => OTHER_ORG.into(),
        "public_outside_org" => PUBLIC_OUTSIDE.into(),
        "not_editor" => "a restored publish decision does not carry for an artifact this account cannot publish to".into(),
        "no_subscription_token" => "this account cannot get live updates for this artifact (usually because of organization policy or view-only access, not a network problem)".into(),
        "org_policy" => format!("watching this artifact is {ORG_POLICY}"),
        "boot_failed" => "the artifact could not be read right now (network or auth); try again later".into(),
        "watch_cap" => format!("this session already holds its maximum of {WATCH_CAP} artifact watches and none could make room (each is a watch you requested, the artifact you most recently published, or one auto-replying to comments: a new publish can displace an idle one, a watch request cannot; or watch slots are still connecting); unwatch one first"),
        "watch_cap_reconnect" => format!("this session was already holding its maximum of {WATCH_CAP} artifact watches when this one tried to reconnect, and none of the other watches could make room"),
        "invalid_slug" => "that is not an artifact this session can name".into(),
        "cancelled" => "the request was cancelled before the connection opened".into(),
        "ws_open_error" => "the live connection could not be opened from this environment".into(),
        "sync_unavailable" => "the live channel is not available to this session right now".into(),
        _ => return None,
    })
}

fn advice_for(reason: &str) -> Option<String> {
    Some(match reason {
        "not_found" => "there is nothing to retry unless the artifact is shared with the user again".into(),
        "other_org" => format!("there is nothing to retry until {RELOGIN}"),
        "public_outside_org" => "there is nothing to retry: read it instead".into(),
        "no_subscription_token" => "there is nothing to retry unless this account's access changes (reading its comments may be refused too)".into(),
        "org_policy" => "there is nothing to retry (the same policy keeps Claude from reading or answering its comments)".into(),
        _ => return None,
    })
}

fn short_reason(reason: &str) -> &'static str {
    match reason {
        "boot_failed" | "ws_open_error" | "sync_unavailable" => "could not connect",
        "not_found" => "artifact not found",
        "other_org" => "other organization",
        "public_outside_org" => "public, outside your organization",
        "no_subscription_token" => "no live updates for this account",
        "org_policy" => ORG_POLICY,
        "watch_cap" => "watch limit reached",
        _ => "could not reconnect",
    }
}

fn rewatch_advice(reason: &str) -> (String, bool) {
    match reason {
        "not_found" | "other_org" | "public_outside_org" => (advice_for(reason).unwrap_or_default(), false),
        "flag_off" => (SWITCHED_OFF.into(), true),
        "no_subscription_token" | "org_policy" => (advice_for(reason).unwrap_or_default(), true),
        _ => (NO_RETURN.into(), true),
    }
}

fn lifecycle_notice(summary: &str, event: &str) -> String {
    format!("<task-notification>\n<task-type>{LIFECYCLE}</task-type>\n<summary>{summary}</summary>\n<event>{event}</event>\n</task-notification>")
}

fn deliver(rt: &Runtime, text: String, slug: &str, name: &str, passive: bool, flag: &str) {
    if passive {
        PASSIVE.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).push(text);
        return;
    }
    let mut origin = json!({"kind": "task-notification", "source": LIFECYCLE, "slug": slug, "displayName": name});
    origin[flag] = json!(true);
    rt.push_notification(text, origin);
}

pub(super) fn rows(slug: Option<&str>) -> Value {
    live(|state| {
        let mut rows: Vec<(i64, Value)> = state
            .supervisors
            .iter()
            .filter(|(key, sup)| slug.is_none_or(|slug| slug == key.as_str()) && sup.socket != Socket::Waiting)
            .map(|(key, sup)| {
                (
                    sup.watched_since,
                    json!({
                        "slug": key,
                        "taskId": sup.task_id,
                        "since": sup.watched_since,
                        "explicit": sup.explicit,
                        "connected": true,
                        "connecting": sup.socket == Socket::Connecting,
                        "tokenExpiresAt": sup.lease.as_ref().map_or_else(|| sup.armed_at + if sup.transport == Transport::Sync { SYNC_TOKEN_MS } else { LIVE_TOKEN_MS }, |lease| lease.exp_ms),
                        "armedVia": sup.armed_via,
                        "autoReply": super::artifact_autoreact::row_state(key),
                    }),
                )
            })
            .collect();
        rows.sort_by_key(|(since, _)| *since);
        Value::Array(rows.into_iter().map(|(_, row)| row).collect())
    })
}

pub(super) fn arms(slug: Option<&str>) -> Value {
    live(|state| {
        let wanted = |key: &str| slug.is_none_or(|slug| slug == key) && !state.stopped.contains(key);
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for key in &state.in_flight {
            if !wanted(key) || state.supervisors.get(key).is_some_and(|sup| sup.socket != Socket::Waiting) {
                continue;
            }
            seen.insert(key.clone());
            let sup = state.supervisors.get(key);
            let mut row = json!({"slug": key, "state": "arming", "reconnect": sup.is_some(), "failures": sup.map_or(0, |sup| sup.consecutive_failures)});
            if let Some(failure) = sup.and_then(|sup| sup.last_failure.clone()) {
                row["lastFailure"] = json!(failure);
            }
            out.push(row);
        }
        for (key, sup) in &state.supervisors {
            if !wanted(key) || seen.contains(key) || sup.socket != Socket::Waiting {
                continue;
            }
            seen.insert(key.clone());
            let mut row = json!({
                "slug": key,
                "state": "backing_off",
                "failures": sup.consecutive_failures,
                "maxFailures": MAX_FAILURES,
                "nextAt": sup.next_rewatch_at.unwrap_or_else(now_ms),
            });
            if let Some(failure) = &sup.last_failure {
                row["lastFailure"] = json!(failure);
            }
            out.push(row);
        }
        for (key, outcome) in &state.arm_outcomes {
            if !wanted(key) || seen.contains(key) || state.supervisors.contains_key(key) {
                continue;
            }
            out.push(json!({"slug": key, "state": outcome.outcome, "reason": outcome.reason, "at": outcome.at}));
        }
        Value::Array(out)
    })
}

fn retire(state: &mut Live, slug: &str) -> Option<Supervisor> {
    let sup = state.supervisors.remove(slug)?;
    let _ = sup.stop.send(true);
    super::artifact_autoreact::unwire(slug);
    if sup.socket != Socket::Waiting {
        if let Some(rt) = sup.rt.upgrade() {
            rt.task_finished(&sup.task_id);
        }
    }
    Some(sup)
}

pub(super) fn lease_on() -> bool {
    lease_mode()
}

pub(super) fn unwatch(slug: &str) -> bool {
    let was = live(|state| {
        state.arm_outcomes.remove(slug);
        state.announced.retain(|key| !key.starts_with(&format!("{slug}:")));
        state.stopped.insert(slug.to_string());
        let in_flight = state.in_flight.contains(slug);
        retire(state, slug).is_some() || in_flight
    });
    super::artifact_autoreact::ledger::watch_stopped(slug);
    reply_yield::taken_slug_stopped(slug);
    was
}

pub(crate) fn exit_ledger(sid: &str) -> Option<Value> {
    super::artifact_autoreact::ledger::at_exit(sid)
}

pub(super) fn deleted(slug: &str) {
    live(|state| {
        state.arm_outcomes.remove(slug);
        retire(state, slug);
        state.heard.remove(slug);
    });
}

pub(super) fn clear_stop(slug: &str) {
    live(|state| {
        state.stopped.remove(slug);
    });
}

pub(super) fn take_task_stops() -> Vec<String> {
    live(|state| std::mem::take(&mut state.task_stops))
}

pub(crate) fn stop_task(task_id: &str) -> Option<String> {
    let stopped = live(|state| {
        let slug = state.supervisors.iter().find(|(_, sup)| sup.task_id == task_id && sup.socket != Socket::Waiting).map(|(slug, _)| slug.clone())?;
        let sup = retire(state, &slug)?;
        state.stopped.insert(slug.clone());
        state.task_stops.push(slug.clone());
        Some((slug, task_description(&sup.url, sup.explicit, sup.armed_via)))
    })?;
    monitor::stopped(&stopped.0);
    super::artifact_autoreact::ledger::watch_stopped(&stopped.0);
    reply_yield::taken_slug_stopped(&stopped.0);
    Some(stopped.1)
}

pub(super) fn is_stopped(slug: &str) -> bool {
    live(|state| state.stopped.contains(slug))
}

fn latch_restored_stop(slug: &str) {
    live(|state| {
        if state.stopped.insert(slug.to_string()) {
            state.task_stops.push(slug.to_string());
        }
    })
}

pub(super) struct Arm {
    pub slug: String,
    pub url: String,
    pub explicit: bool,
    pub armed_via: &'static str,
    pub announce: bool,
    pub stop_latched: bool,
    pub wire: bool,
    pub require_editor: bool,
}

struct Booted {
    token: Option<String>,
    transport: Transport,
    ver: String,
    token_exp: Option<i64>,
    off_by_org_policy: bool,
    renewable: bool,
    editor: bool,
}

enum BootMiss {
    NotFound,
    OtherOrg,
    PublicOutsideOrg,
    Failed { status: Option<u16>, unavailable: bool },
}

fn busy(status: u16) -> bool {
    status >= 500 || status == 429 || status == 408
}

fn agent_token(token: &str) -> bool {
    static TOKEN: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^[A-Za-z0-9_-]+(?:\.[A-Za-z0-9_-]+){5}$").unwrap());
    static ID: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^[A-Za-z0-9]{24}$").unwrap());
    if token.len() > 1024 || !TOKEN.is_match(token) {
        return false;
    }
    let Some(principal) = token.split('.').nth(2) else { return false };
    let cut = principal.len().saturating_sub(28);
    let principal = if cut > 0 && principal.get(cut..cut + 4) == Some("_id_") {
        if ID.is_match(&principal[cut + 4..]) { &principal[..cut] } else { "" }
    } else {
        principal
    };
    principal.ends_with("_agent")
}

fn token_expiry(token: &str) -> Option<i64> {
    let part = token.split('.').nth(4)?;
    ((1..=12).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_digit())).then(|| part.parse::<i64>().ok()).flatten().filter(|seconds| *seconds > 0)
}

async fn boot(link: &Link, slug: &str, lean: Option<&str>) -> Result<Booted, BootMiss> {
    if let Some(version) = lean {
        match boot_once(link, slug, Some(version)).await? {
            Some(booted) => return Ok(booted),
            None => {}
        }
    }
    boot_once(link, slug, None).await?.ok_or(BootMiss::Failed { status: Some(200), unavailable: false })
}

async fn boot_once(link: &Link, slug: &str, lean: Option<&str>) -> Result<Option<Booted>, BootMiss> {
    let mut query = String::from("via=model_read&bk=probe");
    if let Some(version) = lean {
        query.push_str(&format!("&lean={version}"));
    }
    if sync_live() {
        query.push_str("&peer=agent&live=sync");
    }
    query.push_str(&format!("&vn={VERSION_NOTICES}"));
    let path = format!("/api/frame/{slug}?{query}");
    let answer = match frame_send_to(link, reqwest::Method::GET, &path, None, &[], Duration::from_secs(15)).await {
        Ok(answer) => answer,
        Err(_) => return Err(BootMiss::Failed { status: None, unavailable: false }),
    };
    let data = &answer.data;
    let text = |key: &str| data.get(key).and_then(Value::as_str);
    match answer.status {
        404 => return Err(BootMiss::NotFound),
        403 if text("reason") == Some("org_mismatch") && text("owner_org").is_some_and(|org| is_uuid(org)) => return Err(BootMiss::OtherOrg),
        status if !(200..300).contains(&status) => return Err(BootMiss::Failed { status: Some(status), unavailable: busy(status) }),
        _ => {}
    }
    static VER: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^[A-Za-z0-9_-]{1,64}$").unwrap());
    let public = text("mode") == Some("public") || text("kind") == Some("public");
    let asset_token = text("assetToken").filter(|token| !token.is_empty());
    let Some(ver) = text("ver").filter(|ver| !ver.is_empty() && (asset_token.is_some() || public) && VER.is_match(ver)) else {
        if lean.is_some() {
            return Ok(None);
        }
        return Err(BootMiss::Failed { status: Some(answer.status), unavailable: false });
    };
    const MUST_CARRY: [&str; 6] = ["subscriptionToken", "syncToken", "syncClient", "subscriptionTokenExp", "watchTokenRenewEnabled", "perm"];
    if lean.is_some() && data.get("lean") == Some(&Value::Bool(true)) && !MUST_CARRY.iter().all(|key| data.get(*key).is_some()) {
        return Ok(None);
    }
    if asset_token.is_none() {
        return Err(BootMiss::PublicOutsideOrg);
    }
    let sync_client = data.get("syncClient") == Some(&Value::Bool(true));
    let token = if sync_client {
        text("syncToken").filter(|token| !token.is_empty()).map(str::to_string)
    } else {
        text("subscriptionToken").filter(|token| !token.is_empty()).map(str::to_string)
    };
    Ok(Some(Booted {
        token,
        transport: if sync_client { Transport::Sync } else { Transport::Live },
        ver: ver.to_string(),
        token_exp: if sync_client { None } else { data.get("subscriptionTokenExp").and_then(Value::as_f64).filter(|n| n.is_finite()).map(|n| n as i64) },
        off_by_org_policy: text("liveChannelOff") == Some("org_policy"),
        renewable: !sync_client && data.get("watchTokenRenewEnabled") == Some(&Value::Bool(true)),
        editor: asset_token.is_some() && matches!(data.pointer("/perm/role").and_then(Value::as_str), Some("owner" | "writer")),
    }))
}

async fn renew(link: &Link, slug: &str) -> Result<Booted, Option<u16>> {
    let path = format!("/api/frame/watch-token/{slug}?vn={VERSION_NOTICES}");
    let answer = frame_send_to(link, reqwest::Method::POST, &path, Some(&json!({})), &[], Duration::from_secs(15)).await.map_err(|_| None)?;
    if !(200..300).contains(&answer.status) {
        return Err(Some(answer.status));
    }
    static VER: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^[A-Za-z0-9_-]{1,64}$").unwrap());
    let data = &answer.data;
    let ver = data.get("ver").and_then(Value::as_str).filter(|ver| VER.is_match(ver));
    let token = (data.get("syncClient") != Some(&Value::Bool(true))).then(|| data.get("subscriptionToken").and_then(Value::as_str).filter(|token| !token.is_empty())).flatten();
    match (ver, token) {
        (Some(ver), Some(token)) => Ok(Booted {
            token: Some(token.to_string()),
            transport: Transport::Live,
            ver: ver.to_string(),
            token_exp: data.get("subscriptionTokenExp").and_then(Value::as_f64).filter(|n| n.is_finite()).map(|n| n as i64),
            off_by_org_policy: false,
            renewable: true,
            editor: false,
        }),
        _ => Err(Some(answer.status)),
    }
}

fn is_uuid(text: &str) -> bool {
    static UUID: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$").unwrap());
    UUID.is_match(text)
}

fn expires_at(transport: Transport, seconds: Option<i64>, received: i64) -> i64 {
    let (default, floor) = match transport {
        Transport::Sync => (SYNC_TOKEN_MS, SYNC_TOKEN_FLOOR_MS),
        Transport::Live => (LIVE_TOKEN_MS, LIVE_TOKEN_FLOOR_MS),
    };
    let left = seconds.map_or(default, |seconds| seconds * 1000 - received);
    received + default.min(floor.max(left))
}

fn lease_of(booted: &Booted, token: &str, received: i64) -> Option<Lease> {
    lease_mode().then(|| Lease {
        transport: booted.transport,
        token: token.to_string(),
        exp_ms: expires_at(booted.transport, if booted.transport == Transport::Sync { token_expiry(token) } else { booted.token_exp }, received),
        ver: booted.ver.clone(),
        opened: false,
        failed_dials: 0,
    })
}

fn skipped(rt: &Runtime, arm: &Arm, reason: &str, unavailable: bool, status: Option<u16>) -> Value {
    let announce = live(|state| {
        state.in_flight.remove(&arm.slug);
        if reason != "cancelled" && !state.stopped.contains(&arm.slug) {
            state.arm_outcomes.insert(arm.slug.clone(), Outcome { outcome: "failed", reason: reason.to_string(), at: now_ms() });
        }
        arm.announce && reason != "cancelled" && !state.stopped.contains(&arm.slug) && state.announced.insert(format!("{}:{reason}", arm.slug))
    });
    if announce {
        let why = reason_text(reason).unwrap_or_else(|| reason.to_string());
        let tail = match advice_for(reason).or_else(|| Some(WATCH_AGAIN.to_string())) {
            Some(advice) => format!("{advice}, and do not claim to be watching it meanwhile"),
            None => "do not claim to be watching it".to_string(),
        };
        let name = artifact_name(&arm.slug, &arm.url);
        let event = format!(
            "The live subscription for {} did not arm \u{2014} {why}. This session is NOT watching it and does not keep track of new versions of it; {tail}.",
            arm.url
        );
        deliver(rt, lifecycle_notice(&format!("Not watching Artifact: {name} ({})", short_reason(reason)), &event), &arm.slug, &name, false, "armFailed");
    }
    let mut out = json!({"outcome": "skipped", "reason": reason});
    if unavailable {
        out["unavailable"] = json!(true);
        if let Some(status) = status {
            out["httpStatus"] = json!(status);
        }
    }
    out
}

fn artifact_name(slug: &str, url: &str) -> String {
    super::artifact::title_of(slug).map_or_else(|| url.to_string(), |title| format!("\"{}\"", title.replace('"', "'")))
}

pub(super) async fn subscribe(rt: &Arc<Runtime>, link: Link, arm: Arm) -> Value {
    if !is_slug(&arm.slug) {
        return json!({"outcome": "skipped", "reason": "invalid_slug"});
    }
    live(|state| {
        state.arm_outcomes.remove(&arm.slug);
        if arm.stop_latched {
            state.stopped.insert(arm.slug.clone());
        } else {
            state.stopped.remove(&arm.slug);
        }
    });
    if arm.stop_latched {
        return json!({"outcome": "skipped", "reason": "stop_latched"});
    }
    if let Some(reason) = off_reason() {
        return json!({"outcome": "skipped", "reason": reason});
    }
    let held = live(|state| {
        let in_flight = state.in_flight.contains(&arm.slug);
        let sup = state.supervisors.get_mut(&arm.slug)?;
        sup.last_activity_at = now_ms();
        sup.explicit |= arm.explicit;
        if arm.armed_via == "publish" {
            sup.armed_via = "publish";
        }
        let running = (sup.socket != Socket::Waiting).then(|| sup.task_id.clone());
        Some((running, in_flight || sup.socket == Socket::Waiting, task_description(&sup.url, sup.explicit, sup.armed_via)))
    });
    if let Some((running, _, description)) = held {
        let mut out = json!({"outcome": "already_watching"});
        if let Some(task_id) = running {
            if let Ok(mut tasks) = rt.tasks.lock() {
                if let Some(task) = tasks.running.iter_mut().find(|task| task.task_id == task_id) {
                    task.description = description;
                }
            }
            out["taskId"] = json!(task_id);
            if arm.armed_via == "publish" && arm.wire {
                super::artifact_autoreact::lift_pause(&arm.slug, reply_task_open(&arm.slug), None);
            }
        }
        return out;
    }
    if live(|state| state.in_flight.contains(&arm.slug)) {
        return json!({"outcome": "already_watching"});
    }
    let full = live(|state| state.supervisors.len() + state.in_flight.len() >= WATCH_CAP);
    if full && !make_room(rt, arm.armed_via == "publish") {
        return skipped(rt, &arm, "watch_cap", false, None);
    }
    live(|state| state.in_flight.insert(arm.slug.clone()));
    let terms = super::artifact_autoreact::arm_terms(&arm.slug, arm.armed_via == "publish", arm.armed_via == "resume", arm.explicit);
    let conversation = crate::feedback::drafts::session_id(rt);
    let booted = boot(&link, &arm.slug, None).await;
    let booted = match booted {
        Ok(booted) => booted,
        Err(BootMiss::NotFound) => return skipped(rt, &arm, "not_found", false, Some(404)),
        Err(BootMiss::OtherOrg) => return skipped(rt, &arm, "other_org", false, Some(403)),
        Err(BootMiss::PublicOutsideOrg) => return skipped(rt, &arm, "public_outside_org", false, None),
        Err(BootMiss::Failed { status, unavailable }) => return skipped(rt, &arm, "boot_failed", unavailable, status),
    };
    if booted.transport == Transport::Sync && booted.token.as_deref().is_none_or(|token| !sync_live() || !agent_token(token)) {
        return skipped(rt, &arm, "sync_unavailable", true, None);
    }
    let degraded = arm.require_editor && !booted.editor;
    let Some(token) = booted.token.clone() else {
        let reason = if degraded {
            "not_editor"
        } else if booted.off_by_org_policy {
            "org_policy"
        } else {
            "no_subscription_token"
        };
        return skipped(rt, &arm, reason, false, None);
    };
    let now = now_ms();
    let (stop, stop_rx) = tokio::sync::watch::channel(false);
    let task_id = super::monitor::ws_task_id();
    let run_id = super::monitor::run_id();
    let description = task_description(&arm.url, arm.explicit, arm.armed_via);
    let started = live(|state| {
        state.in_flight.remove(&arm.slug);
        if state.stopped.contains(&arm.slug) {
            return false;
        }
        hear(state, &arm.slug, &booted.ver);
        state.supervisors.insert(
            arm.slug.clone(),
            Supervisor {
                url: arm.url.clone(),
                explicit: arm.explicit,
                armed_via: arm.armed_via,
                watched_since: now,
                last_activity_at: now,
                carried_ver: Some(booted.ver.clone()),
                surfaced: Vec::new(),
                task_id: task_id.clone(),
                run_id: run_id.clone(),
                socket: Socket::Connecting,
                transport: booted.transport,
                armed_at: now,
                lease: lease_of(&booted, &token, now),
                renewable: booted.renewable,
                booted_version: Some(booted.ver.clone()),
                expiry_announced: false,
                bucket: Bucket::full(),
                rate_suppressed: false,
                pick_up: arm.armed_via == "watch",
                wire: arm.wire && !degraded,
                opening: Some((terms, conversation)),
                consecutive_failures: 0,
                stalled_since: None,
                last_stalled_at: None,
                stall_out_after: None,
                next_rewatch_at: None,
                last_failure: None,
                stop,
                rt: Arc::downgrade(rt),
            },
        );
        true
    });
    if !started {
        return json!({"outcome": "skipped", "reason": "stop_latched"});
    }
    rt.task_started(TaskInfo { task_id: task_id.clone(), run_id, description, task_type: "monitor_ws".into(), subagent_type: None });
    tokio::spawn(hold(Arc::downgrade(rt), link, arm.slug.clone(), booted.transport, token, stop_rx));
    let mut out = json!({"outcome": "armed", "taskId": task_id});
    if degraded {
        out["degraded"] = json!("not_editor");
    }
    out
}

fn make_room(rt: &Runtime, for_publish: bool) -> bool {
    if !for_publish {
        return false;
    }
    let evicted = live(|state| {
        let recent = state.most_recent_publish.clone();
        let slug = state
            .supervisors
            .iter()
            .filter(|(slug, sup)| !sup.explicit && recent.as_deref() != Some(slug.as_str()))
            .min_by_key(|(_, sup)| (sup.last_activity_at, sup.watched_since))
            .map(|(slug, _)| slug.clone())?;
        let replying = super::artifact_autoreact::is_wired(&slug);
        retire(state, &slug).map(|sup| (slug, sup, replying))
    });
    let Some((slug, sup, replying)) = evicted else { return false };
    if replying {
        monitor::forget(std::slice::from_ref(&slug));
    }
    let why = format!(
        "this session reached its limit of {WATCH_CAP} artifact watches and made room to watch a newer one{}",
        if replying { "; it was auto-replying to comments, and that stops until its next publish" } else { "" }
    );
    announce_end(rt, &slug, &sup.url, &why, "made room for a newer watch", if replying { "do not watch it again unless the user asks" } else { WATCH_AGAIN }, false);
    true
}

fn announce_end(rt: &Runtime, slug: &str, url: &str, why: &str, short: &str, advice: &str, passive: bool) {
    if !is_stopped(slug) {
        reply_yield::hand_back_taken(slug);
    }
    let name = artifact_name(slug, url);
    let event = format!("Watch on {url} ended \u{2014} {why}. This session no longer keeps track of new versions of it; {advice}.");
    deliver(rt, lifecycle_notice(&format!("Stopped watching Artifact: {name} ({short})"), &event), slug, &name, passive, "watchEnded");
}

enum Ended {
    Stopped,
    Closed(Closed),
}

struct Closed {
    opened: bool,
    uptime_ms: i64,
    code: Option<String>,
    status: Option<u16>,
    age_ms: i64,
}

fn socket_url(link: &Link, slug: &str, transport: Transport) -> String {
    let (origin, path) = match transport {
        Transport::Sync => (link.base.as_str(), format!("/api/frame/sync?slug={slug}&vn={VERSION_NOTICES}")),
        Transport::Live => (link.edge.as_str(), format!("/edge-api/frame-live/{slug}/ws")),
    };
    let origin = origin.trim_end_matches('/');
    let origin = if let Some(rest) = origin.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = origin.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        origin.to_string()
    };
    format!("{origin}{path}")
}

fn task_info(sup: &Supervisor) -> TaskInfo {
    TaskInfo {
        task_id: sup.task_id.clone(),
        run_id: sup.run_id.clone(),
        description: task_description(&sup.url, sup.explicit, sup.armed_via),
        task_type: "monitor_ws".into(),
        subagent_type: None,
    }
}

enum Next {
    Gone,
    Wait(u64),
    Idle(Supervisor),
    GaveUp(Supervisor),
}

const STALL_THRESHOLD_MS: i64 = 10_000;
const STALL_MIN_MS: u64 = 30_000;
const STALL_MAX_MS: u64 = 60_000;
const LONG_STALL_MIN_MS: u64 = 120_000;
const LONG_STALL_MAX_MS: u64 = 240_000;
const MAX_STALL_MS: i64 = 1_800_000;
const STALL_OUT_JITTER_MS: i64 = 900_000;
const BOOT_TIMEOUT_MS: i64 = 15_000;
const HANDSHAKE_TIMEOUT: &str = "handshake_timeout";

fn after_drop(rt: &Runtime, slug: &str, closed: Option<&Closed>, unavailable: bool, reused: bool) -> Next {
    live(|state| {
        let recent = state.most_recent_publish.as_deref() == Some(slug);
        let Some(sup) = state.supervisors.get_mut(slug) else { return Next::Gone };
        let sync = sup.transport == Transport::Sync;
        let now = now_ms();
        let (mut uptime, mut stalled, mut reuse_refused, mut spread, mut shed) = (0, unavailable, false, false, false);
        if let Some(closed) = closed {
            let code = closed.code.as_deref();
            let expired = if sync {
                code == Some(CLOSE_SYNC_STALLED) && (sup.expiry_announced || sup.lease.as_ref().is_some_and(|lease| now >= lease.exp_ms - EXPIRY_SLACK_MS))
            } else {
                code == Some(CLOSE_LIVE_EXPIRED)
            };
            shed = !closed.opened && closed.status.is_some_and(busy);
            let stalled_sync = sync && ((closed.opened && code == Some(CLOSE_SYNC_STALLED) && !expired) || (!closed.opened && closed.status == Some(404)));
            stalled = stalled_sync || (!closed.opened && (shed || code == Some(HANDSHAKE_TIMEOUT) || closed.age_ms >= STALL_THRESHOLD_MS));
            reuse_refused = !closed.opened && !stalled && reused;
            if sync && code == Some(CLOSE_REVOKED) {
                sup.lease = None;
            }
            let healthy = closed.opened && closed.uptime_ms >= MIN_UPTIME_MS;
            if let Some(lease) = sup.lease.as_mut() {
                if !lease_mode() || (!shed && !stalled_sync && !lease.keeps(expired, reuse_refused, healthy)) {
                    if !lease.opened {
                        sup.renewable = false;
                    }
                    sup.lease = None;
                }
            }
            uptime = if stalled_sync { 0 } else { closed.uptime_ms };
            spread = uptime >= MIN_UPTIME_MS && closed.code.is_some() && !(expired && !sync);
            sup.last_failure = (closed.uptime_ms < MIN_UPTIME_MS).then(|| closed.code.clone().unwrap_or_else(|| "unknown".to_string()));
        }
        let mut stalled_out = false;
        let mut long_stall = false;
        if stalled {
            let continuing = match (sup.stalled_since, sup.last_stalled_at, sup.stall_out_after) {
                (Some(_), Some(last), Some(_)) => now - last <= (LONG_STALL_MAX_MS.max(STALL_MAX_MS) as i64) + 2 * BOOT_TIMEOUT_MS + HANDSHAKE_MS as i64 + 60_000,
                _ => false,
            };
            if !continuing {
                sup.stalled_since = Some(now);
                sup.stall_out_after = Some(MAX_STALL_MS + (rand_unit() * STALL_OUT_JITTER_MS as f64).round() as i64);
            }
            sup.last_stalled_at = Some(now);
            stalled_out = now - sup.stalled_since.unwrap_or(now) >= sup.stall_out_after.unwrap_or(MAX_STALL_MS);
            long_stall = continuing && (shed || !lease_mode() || sup.lease.as_ref().is_none_or(|lease| !lease.reusable(now + STALL_MIN_MS as i64)));
        } else {
            sup.stalled_since = None;
            sup.last_stalled_at = None;
            sup.stall_out_after = None;
            if uptime >= MIN_UPTIME_MS {
                sup.consecutive_failures = 0;
            } else if !reuse_refused {
                sup.consecutive_failures += 1;
            }
        }
        if closed.is_none() && sup.last_failure.is_none() {
            sup.last_failure = Some("unknown".to_string());
        }
        if sup.socket != Socket::Waiting {
            rt.task_finished(&sup.task_id);
            sup.socket = Socket::Waiting;
        }
        let idle = !sup.explicit && !recent && now - sup.last_activity_at >= IDLE_TTL_MS;
        let gave_up = sup.consecutive_failures > MAX_FAILURES || stalled_out;
        let between = |low: u64, high: u64| (low as f64 + rand_unit() * (high - low) as f64).round() as u64;
        let delay = if stalled {
            if long_stall { between(LONG_STALL_MIN_MS, LONG_STALL_MAX_MS) } else { between(STALL_MIN_MS, STALL_MAX_MS) }
        } else if lease_mode() && spread {
            between(SPREAD_MIN_MS, SPREAD_MAX_MS)
        } else {
            let base = (BASE_MS << sup.consecutive_failures.min(5)).min(CAP_MS) as f64;
            let jitter = if lease_mode() { 0.5 } else { 0.25 };
            (base * (1.0 - jitter + rand_unit() * 2.0 * jitter)).round().max(0.0) as u64
        };
        sup.next_rewatch_at = Some(now + delay as i64);
        if idle || gave_up {
            let Some(sup) = retire(state, slug) else { return Next::Gone };
            return if idle { Next::Idle(sup) } else { Next::GaveUp(sup) };
        }
        Next::Wait(delay)
    })
}

enum Rearm {
    Reused(Transport, String),
    Fresh(Booted, bool),
    Miss(BootMiss),
}

async fn rearm(link: &Link, slug: &str) -> Rearm {
    let (leased, renewable, lean) = live(|state| {
        let Some(sup) = state.supervisors.get_mut(slug) else { return (None, false, None) };
        if !lease_mode() {
            sup.lease = None;
            sup.renewable = false;
        }
        let leased = sup
            .lease
            .as_ref()
            .filter(|lease| (lease.transport == Transport::Live || sync_live()) && lease.reusable(now_ms()))
            .map(|lease| (lease.transport, lease.token.clone()));
        (leased, lease_mode() && !sync_live() && sup.renewable, sup.booted_version.clone())
    });
    if let Some((transport, token)) = leased {
        if transport == Transport::Live || owned_by_session(&token) {
            return Rearm::Reused(transport, token);
        }
    }
    if renewable {
        match renew(link, slug).await {
            Ok(booted) => return Rearm::Fresh(booted, true),
            Err(_) => live(|state| {
                if let Some(sup) = state.supervisors.get_mut(slug) {
                    sup.renewable = false;
                }
            }),
        }
    }
    match boot(link, slug, lean.as_deref()).await {
        Ok(booted) => Rearm::Fresh(booted, false),
        Err(miss) => Rearm::Miss(miss),
    }
}

async fn hold(rt: Weak<Runtime>, link: Link, slug: String, transport: Transport, token: String, mut stop: tokio::sync::watch::Receiver<bool>) {
    let mut dial = Some((transport, token, false));
    let mut unavailable = false;
    loop {
        let mut reused = false;
        let closed = match dial.take() {
            Some((transport, token, leased)) => {
                reused = leased;
                match connect_once(&link, &slug, transport, &token, &mut stop).await {
                    Ended::Stopped => return,
                    Ended::Closed(closed) => Some(closed),
                }
            }
            None => None,
        };
        let Some(runtime) = rt.upgrade() else { return };
        match after_drop(&runtime, &slug, closed.as_ref(), unavailable, reused) {
            Next::Gone => return,
            Next::Idle(sup) => {
                let why = format!(
                    "it was armed {} and has seen no activity for over 3.5h {}",
                    armed_idle(sup.armed_via),
                    if sup.armed_via == "watch" { "(your watch request was later stopped; idle auto-armed watches are retired)" } else { "(idle auto-armed watches are retired)" }
                );
                announce_end(&runtime, &slug, &sup.url, &why, "idle", WATCH_NEXT_TIME, true);
                return;
            }
            Next::GaveUp(sup) => {
                announce_end(&runtime, &slug, &sup.url, "the live connection kept failing and reconnecting has stopped", "connection lost", NO_RETURN, true);
                return;
            }
            Next::Wait(delay) => {
                drop(runtime);
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(delay)) => {}
                    _ = stop.changed() => return,
                }
            }
        }
        unavailable = false;
        let rearmed = rearm(&link, &slug).await;
        if *stop.borrow() {
            return;
        }
        let Some(runtime) = rt.upgrade() else { return };
        let reason = match &rearmed {
            Rearm::Reused(..) => None,
            Rearm::Fresh(booted, _) if booted.transport == Transport::Sync && booted.token.as_deref().is_none_or(|token| !sync_live() || !agent_token(token)) => Some("sync_unavailable"),
            Rearm::Fresh(booted, _) if booted.token.is_none() => Some(if booted.off_by_org_policy { "org_policy" } else { "no_subscription_token" }),
            Rearm::Fresh(..) => None,
            Rearm::Miss(BootMiss::NotFound) => Some("not_found"),
            Rearm::Miss(BootMiss::OtherOrg) => Some("other_org"),
            Rearm::Miss(BootMiss::PublicOutsideOrg) => Some("public_outside_org"),
            Rearm::Miss(BootMiss::Failed { unavailable: busy, .. }) => {
                unavailable = *busy;
                Some("boot_failed")
            }
        };
        match (reason, rearmed) {
            (None, Rearm::Reused(transport, token)) => {
                let resumed = live(|state| {
                    let sup = state.supervisors.get_mut(&slug)?;
                    sup.socket = Socket::Connecting;
                    sup.transport = transport;
                    sup.next_rewatch_at = None;
                    sup.bucket = Bucket::full();
                    sup.rate_suppressed = false;
                    Some(task_info(sup))
                });
                let Some(info) = resumed else { return };
                runtime.task_started(info);
                dial = Some((transport, token, true));
            }
            (None, Rearm::Fresh(booted, renewed)) => {
                let token = booted.token.clone().unwrap_or_default();
                let resumed = live(|state| {
                    hear(state, &slug, &booted.ver);
                    let sup = state.supervisors.get_mut(&slug)?;
                    let now = now_ms();
                    sup.socket = Socket::Connecting;
                    sup.transport = booted.transport;
                    sup.next_rewatch_at = None;
                    sup.armed_at = now;
                    sup.expiry_announced = false;
                    sup.bucket = Bucket::full();
                    sup.rate_suppressed = false;
                    if !renewed {
                        sup.booted_version = Some(booted.ver.clone());
                    }
                    sup.lease = lease_of(&booted, &token, now);
                    sup.renewable = sup.lease.is_some() && booted.renewable;
                    Some(task_info(sup))
                });
                let Some(info) = resumed else { return };
                runtime.task_started(info);
                dial = Some((booted.transport, token, false));
            }
            (Some(reason @ ("boot_failed" | "sync_unavailable")), _) => {
                if reason == "sync_unavailable" {
                    unavailable = true;
                }
                live(|state| {
                    if let Some(sup) = state.supervisors.get_mut(&slug) {
                        sup.last_failure = Some(reason.to_string());
                    }
                });
            }
            (Some(reason), _) => {
                let Some(sup) = live(|state| retire(state, &slug)) else { return };
                let why = reason_text(reason).unwrap_or_else(|| reason.to_string());
                let (advice, passive) = rewatch_advice(reason);
                announce_end(&runtime, &slug, &sup.url, &why, short_reason(reason), &advice, passive);
                return;
            }
            (None, Rearm::Miss(_)) => return,
        }
    }
}

fn rand_unit() -> f64 {
    (uuid::Uuid::new_v4().as_u128() as u64 >> 11) as f64 / (1u64 << 53) as f64
}

fn refused_status(error: &anyhow::Error) -> Option<u16> {
    error.to_string().strip_prefix("Unexpected server response: ")?.trim().parse().ok()
}

async fn connect_once(link: &Link, slug: &str, transport: Transport, token: &str, stop: &mut tokio::sync::watch::Receiver<bool>) -> Ended {
    let url = socket_url(link, slug, transport);
    let protocols = match transport {
        Transport::Sync => format!("{SYNC_PROTOCOL}, {token}"),
        Transport::Live => format!("{LIVE_PROTOCOL}, {token}"),
    };
    let headers = match transport {
        Transport::Sync => vec![("User-Agent", super::artifact::user_agent())],
        Transport::Live => Vec::new(),
    };
    let dialed_at = now_ms();
    let never_opened = |code: Option<&str>, status: Option<u16>| {
        Ended::Closed(Closed { opened: false, uptime_ms: 0, code: code.map(str::to_string), status, age_ms: now_ms() - dialed_at })
    };
    let dial = tokio::time::timeout(Duration::from_millis(HANDSHAKE_MS), crate::ws::connect(&url, &protocols, &headers));
    let (mut reader, mut writer) = tokio::select! {
        opened = dial => match opened {
            Ok(Ok(pair)) => pair,
            Ok(Err(error)) => return never_opened(None, refused_status(&error)),
            Err(_) => return never_opened(Some(HANDSHAKE_TIMEOUT), None),
        },
        _ = stop.changed() => return Ended::Stopped,
    };
    let opened_at = now_ms();
    let opened = live(|state| match state.supervisors.get_mut(slug) {
        Some(sup) => {
            sup.socket = Socket::Open;
            sup.last_failure = None;
            sup.stalled_since = None;
            sup.last_stalled_at = None;
            sup.stall_out_after = None;
            if let Some(lease) = sup.lease.as_mut() {
                lease.opened = true;
            }
            Some((sup.url.clone(), std::mem::take(&mut sup.pick_up), sup.wire, sup.opening.take(), sup.rt.clone()))
        }
        None => None,
    });
    let Some((url, pick_up, wire, opening, owner)) = opened else {
        let _ = writer.close().await;
        return Ended::Stopped;
    };
    if wire && super::artifact_autoreact::enabled() {
        if let Some(rt) = owner.upgrade() {
            super::artifact_autoreact::wire(slug, &url);
            let (terms, conversation) = opening.unwrap_or_else(|| (super::artifact_autoreact::arm_terms(slug, false, false, false), crate::feedback::drafts::session_id(&rt)));
            let name = artifact_name(slug, &url);
            if super::artifact_autoreact::opened(&rt, slug, &url, &name, terms, pick_up, is_stopped(slug)) {
                tokio::spawn(reply_yield::claim_replies(slug.to_string(), url.clone(), name, conversation));
            }
        }
    }
    let dropped = |code: Option<String>| Ended::Closed(Closed { opened: true, uptime_ms: now_ms() - opened_at, code, status: None, age_ms: now_ms() - dialed_at });
    if transport == Transport::Live {
        for frame in ["ping", "hb"] {
            if writer.text(frame).await.is_err() {
                return dropped(None);
            }
        }
    }
    let mut activity = (transport == Transport::Sync).then(Activity::default);
    if let Some(busy_s) = activity.as_mut().and_then(|activity| activity.open(crate::plugin_watch::turn_running(), tokio::time::Instant::now())) {
        if writer.text(&activity_frame(slug, busy_s)).await.is_err() {
            return dropped(None);
        }
    }
    let mut activity_tick = tokio::time::interval(Duration::from_millis(ACTIVITY_POLL_MS));
    let ping_every = Duration::from_millis(if transport == Transport::Sync { KEEPALIVE_MS } else { LIVE_PING_MS });
    let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + ping_every, ping_every);
    let mut heard_at = tokio::time::Instant::now();
    let ping = match transport {
        Transport::Sync => json!({"kind": "ping", "slug": slug}).to_string(),
        Transport::Live => "ping".to_string(),
    };
    loop {
        tokio::select! {
            incoming = reader.next() => {
                heard_at = tokio::time::Instant::now();
                match incoming {
                    Ok(crate::ws::Incoming::Text(text)) => match transport {
                        Transport::Sync => sync_frame(slug, &text),
                        Transport::Live => live_frame(slug, &text),
                    },
                    Ok(crate::ws::Incoming::Ping(payload)) => {
                        let _ = writer.pong(&payload).await;
                    }
                    Ok(crate::ws::Incoming::Close(close)) => return dropped(close.map(|(code, _)| code.to_string())),
                    Err(_) => return dropped(None),
                }
            }
            _ = ticker.tick() => {
                if transport == Transport::Sync && heard_at.elapsed() >= Duration::from_millis(KEEPALIVE_DEADLINE_MS) {
                    let _ = writer.close().await;
                    return dropped(None);
                }
                if writer.text(&ping).await.is_err() {
                    return dropped(None);
                }
            }
            _ = activity_tick.tick(), if activity.is_some() => {
                let now = tokio::time::Instant::now();
                if let Some(busy_s) = activity.as_mut().and_then(|activity| activity.poll(crate::plugin_watch::turn_running(), now)) {
                    if writer.text(&activity_frame(slug, busy_s)).await.is_err() {
                        return dropped(None);
                    }
                }
            }
            _ = stop.changed() => {
                let _ = writer.close().await;
                return Ended::Stopped;
            }
        }
    }
}

const BUSY_S: u64 = 120;
const ACTIVITY_EDGE_MS: u64 = 100;
const ACTIVITY_REFRESH_MS: u64 = 30_000;
const ACTIVITY_POLL_MS: u64 = 25;

#[derive(Default)]
struct Activity {
    shown: bool,
    edge_since: Option<tokio::time::Instant>,
    next_refresh: Option<tokio::time::Instant>,
}

impl Activity {
    fn open(&mut self, busy: bool, now: tokio::time::Instant) -> Option<u64> {
        if !busy {
            return None;
        }
        self.shown = true;
        self.next_refresh = Some(now + Duration::from_millis(ACTIVITY_REFRESH_MS));
        Some(BUSY_S)
    }

    fn poll(&mut self, busy: bool, now: tokio::time::Instant) -> Option<u64> {
        if busy == self.shown {
            self.edge_since = None;
        } else {
            let since = *self.edge_since.get_or_insert(now);
            if now.duration_since(since) >= Duration::from_millis(ACTIVITY_EDGE_MS) {
                self.edge_since = None;
                self.shown = busy;
                self.next_refresh = busy.then(|| now + Duration::from_millis(ACTIVITY_REFRESH_MS));
                return Some(if busy { BUSY_S } else { 0 });
            }
            return None;
        }
        match self.next_refresh {
            Some(due) if self.shown && now >= due => {
                self.next_refresh = Some(due + Duration::from_millis(ACTIVITY_REFRESH_MS));
                Some(BUSY_S)
            }
            _ => None,
        }
    }
}

fn activity_frame(slug: &str, busy_s: u64) -> String {
    json!({"kind": "activity", "slug": slug, "payload": {"busyS": busy_s}}).to_string()
}

fn sync_frame(slug: &str, text: &str) {
    if !text.starts_with('{') {
        return;
    }
    let Ok(Value::Object(frame)) = serde_json::from_str::<Value>(text) else { return };
    let Some(kind) = frame.get("kind").and_then(Value::as_str) else { return };
    if frame.get("slug").is_some_and(|value| !value.is_string()) || frame.get("actor").is_some_and(|value| !value.is_string()) {
        return;
    }
    if frame.contains_key("actor") || frame.get("slug").and_then(Value::as_str).is_some_and(|other| other != slug) {
        return;
    }
    let payload = frame.get("payload");
    let field = |key: &str| payload.and_then(|payload| payload.get(key)).and_then(Value::as_str);
    match kind {
        "ctrl:comment" => comment(slug),
        "ctrl:invalidate" => {
            let (Some(tag), Some(ver)) = (field("tag"), field("ver")) else { return };
            match tag {
                "INVALIDATE_TAG_LIVE" | "INVALIDATE_TAG_SHARED" => version(slug, ver),
                "INVALIDATE_TAG_HEAD" if ver.len() <= 15 && !ver.is_empty() && ver.bytes().all(|b| b.is_ascii_digit()) => activity(slug),
                _ => {}
            }
        }
        "ctrl:token_refresh" => {
            let (Some(cap), Some(exp)) = (field("cap"), payload.and_then(|payload| payload.get("exp")).and_then(Value::as_f64)) else { return };
            if agent_token(cap) {
                live(|state| {
                    let Some(lease) = state.supervisors.get_mut(slug).and_then(|sup| sup.lease.as_mut()) else { return };
                    if token_owner(&lease.token).is_some() && token_owner(&lease.token) == token_owner(cap) {
                        lease.token = cap.to_string();
                        lease.exp_ms = expires_at(lease.transport, Some(exp as i64), now_ms());
                        lease.failed_dials = 0;
                    }
                });
            }
        }
        "ctrl:token_refresh_declined" => {
            if field("reason") == Some(LINEAGE_EXPIRED) {
                live(|state| {
                    if let Some(sup) = state.supervisors.get_mut(slug) {
                        sup.expiry_announced = true;
                    }
                });
            }
        }
        _ => {}
    }
}

fn live_frame(slug: &str, text: &str) {
    if !text.starts_with('{') {
        return;
    }
    let Ok(Value::Object(frame)) = serde_json::from_str::<Value>(text) else { return };
    match frame.get("kind").and_then(Value::as_str) {
        Some("comment") => comment(slug),
        Some("summon") => {}
        _ => {
            if let Some(ver) = frame.get("ver").and_then(Value::as_str) {
                version(slug, ver);
            }
        }
    }
}

fn activity(slug: &str) {
    live(|state| {
        let in_flight = state.in_flight.contains(slug);
        if let Some(sup) = state.supervisors.get_mut(slug).filter(|_| !in_flight) {
            sup.last_activity_at = now_ms();
        }
    });
}

fn comment(slug: &str) {
    activity(slug);
    super::artifact_autoreact::comment(slug);
}

fn version(slug: &str, ver: &str) {
    if !frame_version(ver) {
        return;
    }
    let known = super::artifact_frame::viewed_version(slug);
    live(|state| {
        hear(state, slug, ver);
        let own = state.own_vers.get(slug).is_some_and(|vers| vers.iter().any(|own| own == ver));
        let publishing = state.publishing.get(slug).is_some_and(|count| *count > 0);
        let Some(sup) = state.supervisors.get_mut(slug) else { return };
        if sup.surfaced.iter().any(|seen| seen == ver) || own || known.as_deref() == Some(ver) || publishing {
            return;
        }
        if !sup.bucket.try_consume() {
            // `ver_rate_suppressed`, noted once per run of suppressions.
            sup.rate_suppressed = true;
            return;
        }
        sup.rate_suppressed = false;
        sup.surfaced.push(ver.to_string());
        if sup.surfaced.len() > SURFACED_KEEP {
            sup.surfaced.remove(0);
        }
        sup.carried_ver = Some(ver.to_string());
        sup.last_activity_at = now_ms();
    });
}

fn publish_state(slug: &str, publish_context: &str) -> String {
    live(|state| {
        if state.stopped.contains(slug) {
            return "stop_latched".to_string();
        }
        if !holds_watches(publish_context) {
            return "publish_context".to_string();
        }
        if let Some(reason) = off_reason() {
            return reason.to_string();
        }
        if state.supervisors.get(slug).is_some_and(|sup| sup.socket != Socket::Waiting) {
            return "connected".to_string();
        }
        state
            .announced
            .iter()
            .filter_map(|key| key.strip_prefix(&format!("{slug}:")))
            .find(|reason| matches!(*reason, "org_policy" | "no_subscription_token"))
            .map_or_else(|| "arming".to_string(), str::to_string)
    })
}

static SESSION_RUNTIME: Mutex<Weak<Runtime>> = Mutex::new(Weak::new());

pub(super) fn note_runtime(rt: &Arc<Runtime>) {
    if rt.depth == 0 {
        *SESSION_RUNTIME.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Arc::downgrade(rt);
    }
}

pub(super) fn session_runtime() -> Option<Arc<Runtime>> {
    SESSION_RUNTIME.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).upgrade()
}

pub(super) fn armed_via(name: &str) -> &'static str {
    match name {
        "attach" => "attach",
        "watch" => "watch",
        "resume" => "resume",
        "session_resume" => "session_resume",
        "mcp_write" => "mcp_write",
        _ => "publish",
    }
}

pub(super) fn after_publish(handle: &tokio::runtime::Handle, slug: &str, url: &str, version: Option<&str>, title: Option<&str>, publish_context: &str) -> String {
    let main_loop = holds_watches(publish_context);
    if let Some(version) = version {
        note_own_publish(slug, version, main_loop);
    }
    let state = publish_state(slug, publish_context);
    if main_loop && state != "stop_latched" && off_reason().is_none() {
        if let (Ok(link), Some(rt)) = (Link::current(), session_runtime()) {
            let arm = Arm { slug: slug.to_string(), url: url.to_string(), explicit: false, armed_via: "publish", announce: true, stop_latched: false, wire: true, require_editor: false };
            let (slug, title) = (slug.to_string(), title.map(str::to_string));
            handle.spawn(async move {
                let out = subscribe(&rt, link, arm).await;
                let armed = match out.get("outcome").and_then(Value::as_str) {
                    Some("armed") => out.get("degraded").is_none(),
                    Some("skipped") | None => false,
                    Some(_) => true,
                };
                if armed && super::artifact_autoreact::enabled() {
                    monitor::armed(&slug, title.as_deref());
                }
            });
        }
    }
    state
}

fn comment_reach() -> &'static str {
    if super::artifact_def::GATES.comments {
        "; a comment on it sent to Claude reaches this session while this artifact's status row says auto-replies armed, and plain comments never notify \u{2014} read them with action \"comments\" when asked"
    } else {
        ""
    }
}

pub(super) fn publish_line(state: &str) -> String {
    let comments = super::artifact_def::GATES.comments;
    match state {
        "arming" => format!("Live subscription: arming in the background \u{2014} not connected yet, so this is not a watch until `status` shows it connected (you are told if it cannot connect, unless this turn is interrupted first). Once connected, this session keeps track of new versions of this artifact published elsewhere; a new version starts no turn and sends no notification{}.", comment_reach()),
        "no_subscription_token" | "org_policy" => format!(
            "Live subscription: not watching \u{2014} {}. Unless `status` later shows it connected, this session does not keep track of new versions{}; {}.",
            reason_text(state).unwrap_or_default(),
            if comments { " and comments sent to Claude do not reach it" } else { "" },
            advice_for(state).unwrap_or_default()
        ),
        "connected" => format!("Live subscription: already connected from earlier in this session \u{2014} this session keeps track of new versions of this artifact published elsewhere; a new version starts no turn and sends no notification{}.", comment_reach()),
        "publish_context" => "Live subscription: none \u{2014} this is a print (-p), cloud, subagent, or teammate session, which does not keep track of new versions of this artifact published elsewhere (only the main conversation of a local interactive, background, or TypeScript/Python Agent SDK session does). Expected; not an error.".into(),
        other => match reason_text(other) {
            Some(text) => format!("Live subscription: skipped \u{2014} {text}."),
            None => format!("Live subscription: skipped ({}).", other.chars().take(64).collect::<String>()),
        },
    }
}

#[path = "artifact_monitor.rs"]
pub(crate) mod monitor;

#[path = "artifact_yield.rs"]
pub(crate) mod reply_yield;

#[cfg(test)]
#[path = "artifact_watch_tests.rs"]
mod tests;
