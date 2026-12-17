use chrono::{Datelike, Duration, Local, NaiveDateTime, TimeZone, Timelike};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

use serde_json::{json, Value};

use super::{Runtime, ToolOutput};

#[derive(Debug, Clone)]
pub struct Job {
    pub id: String,
    pub cron: String,
    pub prompt: String,
    pub recurring: bool,
    pub next_run: NaiveDateTime,
    pub next_fire_at: i64,
    pub created: NaiveDateTime,
    pub durable: bool,
    pub project: PathBuf,
    pub state_fingerprint: String,
    pub fingerprint: String,
    pub untrusted: bool,
}

pub const EXPIRY_DAYS: i64 = 30;

const LEGACY_MAX_AGE_MS: i64 = 604_800_000;

fn max_age_ms(recorded: Option<i64>) -> i64 {
    [recorded.unwrap_or(LEGACY_MAX_AGE_MS), cron_config().recurring_max_age_ms]
        .into_iter()
        .filter(|limit| *limit != 0)
        .min()
        .unwrap_or(i64::MAX)
}

/// How scheduled tasks are spread out and kept alive, as the served
/// `tengu_kairos_cron_config` sets it; anything that does not parse as a
/// whole falls back to the defaults.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct CronConfig {
    pub recurring_frac: f64,
    pub recurring_cap_ms: f64,
    pub one_shot_max_ms: f64,
    pub one_shot_floor_ms: f64,
    pub one_shot_minute_mod: u32,
    pub recurring_max_age_ms: i64,
    pub cache_lead_ms: i64,
}

const CRON_DEFAULTS: CronConfig = CronConfig {
    recurring_frac: 0.5,
    recurring_cap_ms: 1_800_000.0,
    one_shot_max_ms: 90_000.0,
    one_shot_floor_ms: 0.0,
    one_shot_minute_mod: 30,
    recurring_max_age_ms: EXPIRY_DAYS * 86_400_000,
    cache_lead_ms: 15_000,
};

pub(crate) fn cron_config() -> CronConfig {
    parse_cron_config(crate::config::growthbook_feature("tengu_kairos_cron_config").as_ref())
}

fn parse_cron_config(served: Option<&Value>) -> CronConfig {
    let Some(Value::Object(config)) = served else {
        return CRON_DEFAULTS;
    };
    let number = |key: &str| config.get(key).and_then(Value::as_f64);
    let whole = |key: &str, low: f64, high: f64| number(key).filter(|value| value.fract() == 0.0 && (low..=high).contains(value));
    let defaulted = |key: &str, high: f64, default: i64| match config.get(key) {
        None => Some(default),
        Some(_) => whole(key, 0.0, high).map(|value| value as i64),
    };
    let parsed = (|| {
        let config = CronConfig {
            recurring_frac: number("recurringFrac").filter(|value| (0.0..=1.0).contains(value))?,
            recurring_cap_ms: whole("recurringCapMs", 0.0, 1_800_000.0)?,
            one_shot_max_ms: whole("oneShotMaxMs", 0.0, 1_800_000.0)?,
            one_shot_floor_ms: whole("oneShotFloorMs", 0.0, 1_800_000.0)?,
            one_shot_minute_mod: whole("oneShotMinuteMod", 1.0, 60.0)? as u32,
            recurring_max_age_ms: defaulted("recurringMaxAgeMs", 2_592_000_000.0, CRON_DEFAULTS.recurring_max_age_ms)?,
            cache_lead_ms: defaulted("cacheLeadMs", 60_000.0, CRON_DEFAULTS.cache_lead_ms)?,
        };
        (config.one_shot_floor_ms <= config.one_shot_max_ms).then_some(config)
    })();
    parsed.unwrap_or(CRON_DEFAULTS)
}

const PROMPT_CACHE_TTL_MS: i64 = 300_000;

fn minute_step_cron(cron: &str) -> Option<i64> {
    let step = plain(cron.strip_prefix("*/")?.strip_suffix(" * * * *")?)?;
    Some(i64::from(step) * 60_000)
}

/// A `*/N` minute task whose step just reaches the five-minute prompt cache
/// fires `cacheLeadMs` before a full step has passed since its last run, so
/// each run still finds the cache warm. The delay is counted from that run.
fn cache_lead_delay_ms(cron: &str, interval_ms: i64, config: &CronConfig) -> Option<i64> {
    let lead = config.cache_lead_ms;
    (minute_step_cron(cron) == Some(interval_ms)
        && lead > 0
        && lead < interval_ms
        && interval_ms >= PROMPT_CACHE_TTL_MS
        && interval_ms - lead < PROMPT_CACHE_TTL_MS)
        .then_some(interval_ms - lead)
}

const OTHER_SIGN_IN_PROMPT: &str = "[skipped here: made under another or unknown organization]";

const NO_SIGN_IN: &str = "none";

fn sign_in(rt: &Runtime) -> Option<String> {
    if !rt.api.account_uuid().is_empty() {
        let org = crate::config::global_oauth_account()
            .and_then(|account| account.get("organizationUuid").and_then(Value::as_str).map(|org| org.trim().to_lowercase()))
            .filter(|org| !org.is_empty())?;
        return Some(format!("{:x}", Sha256::digest(format!("org:{org}"))));
    }
    if crate::env_registry::env_str("CLAUDE_CODE_OAUTH_TOKEN").is_some() {
        return None;
    }
    Some(NO_SIGN_IN.to_string())
}

fn sign_in_stamp(sign_in: &str, salt: &str) -> String {
    if sign_in == NO_SIGN_IN {
        return sign_in.to_string();
    }
    format!("{salt}:{:x}", Sha256::digest(format!("{salt}:{sign_in}")))
}

fn held_for_sign_in(task: &DurableJob, sign_in: Option<&str>, own: bool) -> bool {
    match &task.created_under_sign_in {
        None => sign_in != Some(NO_SIGN_IN)
            && task.created_by_session_id.is_some()
            && task.extra.get("permanent").and_then(Value::as_bool) != Some(true)
            && !own,
        Some(stamp) => sign_in.is_none_or(|sign_in| {
            let salt = stamp.split_once(':').map_or(stamp.as_str(), |(salt, _)| salt);
            *stamp != sign_in_stamp(sign_in, salt)
        }),
    }
}

fn own_task(rt: &Runtime, task: &DurableJob) -> bool {
    let Some(creator) = task.created_by_session_id.as_deref() else { return false };
    rt.current_conversation_id().is_ok_and(|id| id == creator)
        || (creator == rt.owner_session_id && task.created_by_pid == Some(std::process::id()))
}

fn skipped(count: usize) -> String {
    format!("Skipped {count} scheduled {} in .claude/scheduled_tasks.json", if count == 1 { "task" } else { "tasks" })
}

fn other_sign_in_text(stamps: &[Option<&str>]) -> String {
    let unnamed = stamps.iter().filter(|stamp| stamp.unwrap_or(NO_SIGN_IN) == NO_SIGN_IN).count();
    let named = stamps.len() - unnamed;
    let them = |count: usize| if count == 1 { "it" } else { "them" };
    let mut parts = Vec::new();
    if named > 0 {
        let it = them(named);
        parts.push(format!("{}. Another organization may have created {it}. To run {it}, close this session and start Claude Code here signed in to the organization that created {it}.", skipped(named)));
    }
    if unnamed > 0 {
        let it = them(unnamed);
        parts.push(format!(
            "{}. {} no organization. An older version or a sign-in without one saved {it}. To run {it}, close this session, then start Claude Code here with --resume on the session that created {it}, signed in the same way as that session. Or schedule {it} again.",
            skipped(unnamed),
            if unnamed == 1 { "It names" } else { "They name" },
        ));
    }
    parts.push("To remove a skipped task, ask Claude to list scheduled tasks and cancel it.".to_string());
    parts.join(" ")
}

static SIGN_IN_NOTED: LazyLock<Mutex<HashMap<String, std::collections::HashSet<String>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

pub fn other_sign_in_notice(rt: &Runtime) -> Option<String> {
    if !durable_available(rt).ok()? {
        return None;
    }
    let sign_in = sign_in(rt)?;
    let held: Vec<(String, Option<String>)> = with_store(&rt.cron_project, false, |store| {
        Ok((store.tasks.iter()
            .filter(|task| held_for_sign_in(task, Some(&sign_in), own_task(rt, task)))
            .map(|task| (task.id.clone(), task.created_under_sign_in.clone()))
            .collect(), false))
    }).ok()?;
    let mut noted = SIGN_IN_NOTED.lock().ok()?;
    let noted = noted.entry(rt.owner_session_id.clone()).or_default();
    let fresh: Vec<&(String, Option<String>)> = held.iter().filter(|(id, _)| noted.insert(id.clone())).collect();
    if fresh.is_empty() {
        return None;
    }
    let ids: Vec<&str> = fresh.iter().map(|(id, _)| id.as_str()).collect();
    crate::skills::debug_log_line(&format!(
        "[ScheduledTasks] not running {}: not shown to be made under this session's organization; left in scheduled_tasks.json",
        ids.join(", "),
    ));
    let stamps: Vec<Option<&str>> = fresh.iter().map(|(_, stamp)| stamp.as_deref()).collect();
    Some(other_sign_in_text(&stamps))
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DurableJob {
    id: String,
    cron: String,
    prompt: String,
    created_at: i64,
    #[serde(default, skip_serializing_if = "is_false")]
    recurring: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_age_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_fired_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    created_by_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    created_by_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    created_in_project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    created_under_sign_in: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    approved_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    in_flight: Option<InFlight>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    missed_at: Option<i64>,
    #[serde(flatten)]
    extra: serde_json::Map<String, Value>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InFlight {
    session_id: String,
    pid: u32,
    claimed_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    heartbeat_at: Option<i64>,
    remove_after_handoff: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    started: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    cancelled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    transfer: Option<Transfer>,
    #[serde(flatten)]
    extra: serde_json::Map<String, Value>,
}

const TRANSFER_LEASE_MS: i64 = 120_000;
const CLAIM_LEASE_MS: i64 = 15 * 60 * 1000;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Transfer {
    token: String,
    from_session_id: String,
    offered_at: i64,
    deadline: i64,
    #[serde(flatten)]
    extra: serde_json::Map<String, Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Offer {
    pub id: String,
    pub token: String,
    pub fingerprint: String,
    pub project: PathBuf,
    pub claimed_at: i64,
    pub deadline: i64,
}

fn pid_alive(pid: u32) -> bool {
    pid != 0 && i32::try_from(pid).is_ok_and(crate::platform::process_exists)
}

fn owner_alive(claim: &InFlight, now_ms: i64) -> bool {
    let last_beat = claim.heartbeat_at.unwrap_or(claim.claimed_at);
    let lease_active = now_ms.saturating_sub(last_beat) < CLAIM_LEASE_MS;
    (pid_alive(claim.pid) && lease_active)
        || claim.transfer.as_ref().is_some_and(|transfer| transfer.deadline > now_ms)
}

fn claim(rt: &Runtime, task: &mut DurableJob, now_ms: i64) {
    task.in_flight = Some(InFlight {
        session_id: rt.owner_session_id.clone(), pid: std::process::id(), claimed_at: now_ms,
        heartbeat_at: Some(now_ms),
        remove_after_handoff: !task.recurring || now_ms.saturating_sub(task.created_at) > max_age_ms(task.max_age_ms),
        started: false,
        cancelled: false,
        transfer: None,
        extra: serde_json::Map::new(),
    });
}

fn offer_claim(task: &mut DurableJob, session_id: &str, pid: u32, fingerprint: &str, project: &Path, now_ms: i64) -> Result<Offer, String> {
    let id = task.id.clone();
    let claim = task.in_flight.as_mut()
        .filter(|claim| claim.session_id == session_id && claim.pid == pid && claim.started && claim.transfer.is_none())
        .ok_or_else(|| format!("Scheduled task {id} is not running in this session"))?;
    let token = uuid::Uuid::new_v4().to_string();
    let deadline = now_ms.saturating_add(TRANSFER_LEASE_MS);
    claim.transfer = Some(Transfer {
        token: token.clone(), from_session_id: session_id.to_string(), offered_at: now_ms, deadline,
        extra: serde_json::Map::new(),
    });
    Ok(Offer { id, token, fingerprint: fingerprint.to_string(), project: project.to_path_buf(), claimed_at: claim.claimed_at, deadline })
}

fn accept_claim(task: &mut DurableJob, offer: &Offer, session_id: &str, pid: u32) -> Result<(), String> {
    let resolved = || format!("Scheduled task {} was resolved elsewhere", offer.id);
    let claim = task.in_flight.as_mut().ok_or_else(resolved)?;
    let offered = claim.transfer.as_ref().is_some_and(|transfer| transfer.token == offer.token);
    // A claim released on purpose (`abandon_handoff` leaves pid 0) is not
    // taken back: it waits for the missed-task prompt. Only a claim whose
    // owner died with it is.
    let ours = claim.transfer.is_none() && claim.session_id == session_id && claim.started
        && claim.claimed_at == offer.claimed_at && claim.pid != 0 && (claim.pid == pid || !pid_alive(claim.pid));
    if !offered && !ours {
        return Err(resolved());
    }
    claim.session_id = session_id.to_string();
    claim.pid = pid;
    claim.transfer = None;
    task.missed_at = None;
    Ok(())
}

fn is_false(value: &bool) -> bool { !value }

#[derive(Default, Serialize, Deserialize)]
struct DurableStore {
    tasks: Vec<DurableJob>,
    #[serde(flatten)]
    extra: serde_json::Map<String, Value>,
}

static STARTED: LazyLock<Mutex<HashMap<String, i64>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

pub fn initialize(rt: &Runtime, now: NaiveDateTime) -> Result<(), String> {
    let result = started(rt, now).map(|_| ());
    let has_tasks = persistence_off(rt).is_none()
        && with_store(&rt.cron_project, false, |store| Ok((!store.tasks.is_empty(), false))).unwrap_or(false);
    crate::skills::debug_log_line(&format!("[ScheduledTasks] scheduler start() \u{2014} enabled={}, hasTasks={has_tasks}", armed(rt)));
    if has_tasks {
        arm(rt);
    }
    if has_tasks && crate::config::growthbook_gate("tengu_kairos_cron_durable") {
        hold_scheduler_lock(rt.cron_project.clone(), rt.owner_session_id.clone());
    }
    result
}

pub fn armed(rt: &Runtime) -> bool {
    rt.cron_armed.load(std::sync::atomic::Ordering::SeqCst)
}

pub fn arm(rt: &Runtime) {
    rt.cron_armed.store(true, std::sync::atomic::Ordering::SeqCst);
}

pub fn scheduling_enabled() -> bool {
    !crate::env_registry::env_bool("CLAUDE_CODE_DISABLE_CRON")
        && crate::config::growthbook_feature("tengu_kairos_cron") != Some(Value::Bool(false))
}

fn held_by_mode() -> bool {
    (crate::config::restricted() || crate::config::safe_mode()) && crate::flags::on("tengu_sprightly_quilt")
}

fn is_config_dir(path: &Path) -> bool {
    let home = crate::config::config_dir();
    if path == home {
        return true;
    }
    let resolve = |path: &Path| path.parent().and_then(|dir| crate::platform::canonicalize(&dir).ok()).zip(path.file_name()).map(|(dir, name)| dir.join(name));
    resolve(path).is_some_and(|resolved| Some(resolved) == resolve(&home))
}

fn started_without_trust(rt: &Runtime) -> bool {
    !rt.interactive && crate::argv_fast::ignoring_persisted_trust()
}

pub fn persistence_off(rt: &Runtime) -> Option<&'static str> {
    let untrusted = started_without_trust(rt);
    ((untrusted || held_by_mode()) && !is_config_dir(&rt.cron_project.join(".claude")))
        .then(|| crate::scheduled_firing::persistence_off_reason(untrusted))
}

fn has_saved_tasks(rt: &Runtime) -> bool {
    with_store(&rt.cron_project, false, |store| Ok((!store.tasks.is_empty(), false))).unwrap_or(false)
}

pub fn held_at_launch_notice(rt: &Runtime) -> Option<&'static str> {
    if !held_by_mode() {
        return None;
    }
    persistence_off(rt)?;
    has_saved_tasks(rt).then_some(crate::scheduled_firing::HELD_IN_RESTRICTED_OR_SAFE_MODE)
}

pub fn held_without_trust_notice(rt: &Runtime) -> Option<&'static str> {
    if !started_without_trust(rt) {
        return None;
    }
    persistence_off(rt)?;
    has_saved_tasks(rt).then_some(crate::scheduled_firing::HELD_WITHOUT_TRUST)
}

fn hold_scheduler_lock(project: PathBuf, session: String) {
    std::thread::spawn(move || {
        let mut lock = crate::runtime_files::SchedulerLock::default();
        loop {
            match lock.acquire(&project, &session) {
                Ok(true) => return,
                Ok(false) => {}
                Err(error) => crate::skills::debug_log_line(&format!("[ScheduledTasks] {error}")),
            }
            std::thread::sleep(std::time::Duration::from_millis(5000));
        }
    });
}

fn started(rt: &Runtime, _: NaiveDateTime) -> Result<i64, String> {
    let mut sessions = STARTED.lock().map_err(|_| "Scheduler state lock poisoned".to_string())?;
    Ok(*sessions.entry(rt.owner_session_id.clone()).or_insert_with(|| Local::now().timestamp_millis()))
}

fn local_time(ms: i64) -> Result<NaiveDateTime, String> {
    Local.timestamp_millis_opt(ms).single().map(|time| time.naive_local())
        .ok_or_else(|| format!("Invalid scheduled task timestamp: {ms}"))
}

impl DurableJob {
    fn fingerprint(&self, project: &Path) -> Result<String, String> {
        let canonical = crate::platform::canonicalize(&project).map_err(|e| format!("Could not resolve project {}: {e}", project.display()))?;
        let mut hash = Sha256::new();
        let path = canonical.as_os_str().as_encoded_bytes();
        hash.update((path.len() as u64).to_be_bytes());
        hash.update(path);
        let contents = serde_json::to_vec(&(
            &self.id, &self.cron, &self.prompt, self.created_at, self.recurring,
            &self.created_by_session_id, self.created_by_pid, &self.created_in_project, &self.extra,
        )).map_err(|e| format!("Could not fingerprint scheduled task: {e}"))?;
        hash.update(contents);
        Ok(format!("{:x}", hash.finalize()))
    }

    fn state_fingerprint(&self, project: &Path) -> Result<String, String> {
        let canonical = crate::platform::canonicalize(&project).map_err(|e| format!("Could not resolve project {}: {e}", project.display()))?;
        let mut hash = Sha256::new();
        hash.update(b"cron-state-v1\0");
        let path = canonical.as_os_str().as_encoded_bytes();
        hash.update((path.len() as u64).to_be_bytes());
        hash.update(path);
        hash.update(serde_json::to_vec(self).map_err(|e| format!("Could not fingerprint scheduled task state: {e}"))?);
        Ok(format!("{:x}", hash.finalize()))
    }

    fn job(&self, from: i64, project: &Path) -> Result<Job, String> {
        let created = local_time(self.created_at)?;
        let fields = parse_cron(&self.cron).ok_or_else(|| format!("Invalid cron expression in scheduled task {}", self.id))?;
        let next_fire_at = next_fire_instant(&self.id, &self.cron, &fields, from.max(self.created_at), self.recurring)
            .ok_or_else(|| format!("No next run for scheduled task {}", self.id))?;
        let next_run = local_time(next_fire_at)?;
        Ok(Job {
            id: self.id.clone(), cron: self.cron.clone(), prompt: self.prompt.clone(),
            recurring: self.recurring, next_run, next_fire_at, created, durable: true, project: project.to_path_buf(),
            fingerprint: self.fingerprint(project)?, state_fingerprint: self.state_fingerprint(project)?, untrusted: false,
        })
    }
}

#[cfg(unix)]
fn receipt_directory(config: &Path) -> Result<std::fs::File, String> {
    // The configuration folder is the reference's, made with the default
    // mode and kept at it (0775 under a umask of 002); the receipts are
    // guarded by the 0700 folder below it, which only this build makes.
    std::fs::create_dir_all(config).map_err(|e| format!("Could not create configuration directory: {e}"))?;
    let root = std::fs::OpenOptions::new().read(true)
        .custom_flags(crate::platform::O_DIRECTORY | crate::platform::O_NOFOLLOW | crate::platform::O_CLOEXEC)
        .open(config).map_err(|e| format!("Could not open configuration directory: {e}"))?;
    let metadata = root.metadata().map_err(|e| e.to_string())?;
    if metadata.uid() != unsafe { libc::geteuid() } {
        return Err("Configuration directory is not owned by the current user".into());
    }
    let name = std::ffi::CStr::from_bytes_with_nul(b"cron-authorizations\0").unwrap();
    // The folder's entry is made durable when this call creates it; one that
    // already existed was synced by the call that made it.
    let created = unsafe { libc::mkdirat(root.as_raw_fd(), name.as_ptr(), 0o700) } == 0;
    if !created {
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::AlreadyExists {
            return Err(format!("Could not create cron authorization directory: {error}"));
        }
    }
    let fd = unsafe { libc::openat(root.as_raw_fd(), name.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
    if fd < 0 { return Err(format!("Could not open cron authorization directory: {}", std::io::Error::last_os_error())); }
    let dir = unsafe { std::fs::File::from_raw_fd(fd) };
    let metadata = dir.metadata().map_err(|e| e.to_string())?;
    if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o077 != 0 {
        return Err("Cron authorization directory is not private and owned by the current user".into());
    }
    if created {
        root.sync_all().map_err(|e| format!("Could not sync configuration directory: {e}"))?;
    }
    Ok(dir)
}

#[cfg(unix)]
fn receipt_in(config: &Path, fingerprint: &str, grant: bool, revoke: bool) -> Result<bool, String> {
    let dir = receipt_directory(config)?;
    let name = std::ffi::CString::new(fingerprint).map_err(|e| e.to_string())?;
    if revoke {
        if unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) } != 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::NotFound { return Err(format!("Could not revoke cron authorization: {error}")); }
        }
        dir.sync_all().map_err(|e| format!("Could not sync cron authorization directory: {e}"))?;
        return Ok(false);
    }
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC
        | if grant { libc::O_CREAT } else { 0 };
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags, 0o600) };
    if fd < 0 {
        let error = std::io::Error::last_os_error();
        if !grant && error.kind() == std::io::ErrorKind::NotFound { return Ok(false); }
        return Err(format!("Could not open cron authorization: {error}"));
    }
    let file = unsafe { std::fs::File::from_raw_fd(fd) };
    let metadata = file.metadata().map_err(|e| e.to_string())?;
    if !metadata.is_file() || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0 || metadata.nlink() != 1 {
        return Err("Cron authorization is not a private, uniquely linked file owned by the current user".into());
    }
    if grant {
        file.sync_all().map_err(|e| format!("Could not sync cron authorization: {e}"))?;
        dir.sync_all().map_err(|e| format!("Could not sync cron authorization directory: {e}"))?;
    }
    Ok(true)
}

#[cfg(unix)]
fn receipt(fingerprint: &str, grant: bool, revoke: bool) -> Result<bool, String> {
    receipt_in(&crate::config::config_dir(), fingerprint, grant, revoke)
}

#[cfg(windows)]
fn receipt(fingerprint: &str, grant: bool, revoke: bool) -> Result<bool, String> {
    windows_store::receipt_in(&crate::config::config_dir(), fingerprint, grant, revoke)
}

#[cfg(unix)]
#[derive(Serialize, Deserialize)]
struct ReceiptRotation {
    old: String,
    new: Option<String>,
    new_existed: bool,
}

#[cfg(unix)]
#[derive(Serialize, Deserialize)]
struct ReceiptJournal {
    before: Option<String>,
    after: String,
    rotations: Vec<ReceiptRotation>,
}

#[cfg(unix)]
fn store_digest(snapshot: &Option<(u64, u64, Vec<u8>)>) -> Option<String> {
    snapshot.as_ref().map(|(_, _, bytes)| format!("{:x}", Sha256::digest(bytes)))
}

#[cfg(unix)]
fn remove_receipt_journal(private: &std::fs::File, name: &std::ffi::CStr) -> Result<(), String> {
    if unsafe { libc::unlinkat(private.as_raw_fd(), name.as_ptr(), 0) } != 0 {
        return Err(format!("Could not remove cron authorization journal: {}", std::io::Error::last_os_error()));
    }
    private.sync_all().map_err(|e| format!("Could not sync cron authorization directory: {e}"))
}

#[cfg(unix)]
fn recover_receipt_journal(private: &std::fs::File, name: &std::ffi::CStr, config: &Path, snapshot: &Option<(u64, u64, Vec<u8>)>) -> Result<(), String> {
    let fd = unsafe { libc::openat(private.as_raw_fd(), name.as_ptr(), libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
    if fd < 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::NotFound { return Ok(()); }
        return Err(format!("Could not open cron authorization journal: {error}"));
    }
    let file = unsafe { std::fs::File::from_raw_fd(fd) };
    let metadata = file.metadata().map_err(|e| e.to_string())?;
    if !metadata.is_file() || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0 || metadata.nlink() != 1 || metadata.len() > 1_048_576 {
        return Err("Cron authorization journal is not a protected, uniquely linked file".into());
    }
    let journal: ReceiptJournal = serde_json::from_reader(file)
        .map_err(|e| format!("Could not parse cron authorization journal: {e}"))?;
    let valid_hash = |value: &str| value.len() == 64
        && value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if !valid_hash(&journal.after) || journal.before.as_deref().is_some_and(|value| !valid_hash(value))
        || journal.rotations.iter().any(|rotation| !valid_hash(&rotation.old)
            || rotation.new.as_deref().is_some_and(|value| !valid_hash(value))) {
        return Err("Invalid cron authorization journal".into());
    }
    let current = store_digest(snapshot);
    if current == journal.before {
        for rotation in journal.rotations.iter().rev() {
            if !rotation.new_existed {
                if let Some(state) = &rotation.new { receipt_in(config, state, false, true)?; }
            }
            receipt_in(config, &rotation.old, true, false)?;
        }
    } else if current.as_deref() == Some(journal.after.as_str()) {
        for rotation in &journal.rotations {
            receipt_in(config, &rotation.old, false, true)?;
            if let Some(state) = &rotation.new { receipt_in(config, state, true, false)?; }
        }
    } else {
        return Err("Scheduled task store changed during an incomplete authorization update; review the project and restore the store before retrying".into());
    }
    remove_receipt_journal(private, name)
}

#[cfg(unix)]
fn write_receipt_journal(private: &std::fs::File, name: &std::ffi::CStr, journal: &ReceiptJournal) -> Result<(), String> {
    let temporary = std::ffi::CString::new(format!(".cron-journal-{}.tmp", uuid::Uuid::new_v4())).map_err(|e| e.to_string())?;
    let result = (|| -> Result<(), String> {
        let fd = unsafe { libc::openat(private.as_raw_fd(), temporary.as_ptr(), libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC, 0o600) };
        if fd < 0 { return Err(format!("Could not create cron authorization journal: {}", std::io::Error::last_os_error())); }
        let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
        serde_json::to_writer(&mut file, journal).map_err(|e| format!("Could not write cron authorization journal: {e}"))?;
        file.sync_all().map_err(|e| format!("Could not sync cron authorization journal: {e}"))?;
        if unsafe { libc::renameat(private.as_raw_fd(), temporary.as_ptr(), private.as_raw_fd(), name.as_ptr()) } != 0 {
            return Err(format!("Could not install cron authorization journal: {}", std::io::Error::last_os_error()));
        }
        private.sync_all().map_err(|e| format!("Could not sync cron authorization directory: {e}"))?;
        Ok(())
    })();
    if result.is_err() { unsafe { libc::unlinkat(private.as_raw_fd(), temporary.as_ptr(), 0); } }
    result
}

#[cfg(unix)]
fn store_snapshot(path: &Path) -> Result<Option<(u64, u64, Vec<u8>)>, String> {
    let mut file = match std::fs::OpenOptions::new().read(true)
        .custom_flags(crate::platform::O_NOFOLLOW | crate::platform::O_CLOEXEC).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("Could not read {}: {error}", path.display())),
    };
    let before = file.metadata().map_err(|e| e.to_string())?;
    if !before.is_file() || before.nlink() != 1 {
        return Err(format!("Scheduled task store {} is not a uniquely linked file", path.display()));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(|e| format!("Could not read {}: {e}", path.display()))?;
    let after = file.metadata().map_err(|e| e.to_string())?;
    if before.len() != after.len() || before.mtime() != after.mtime()
        || before.mtime_nsec() != after.mtime_nsec() || before.ctime() != after.ctime()
        || before.ctime_nsec() != after.ctime_nsec() {
        return Err(format!("Scheduled task store {} changed while reading", path.display()));
    }
    Ok(Some((before.dev(), before.ino(), bytes)))
}

#[cfg(unix)]
fn retry_lock_creation<T>(directory: &std::fs::File, mut open: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    // Darwin can report ENOENT while concurrent O_CREAT calls are installing the same entry.
    for attempt in 0..8 {
        match open() {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && attempt < 7 => {
                if directory.metadata()?.nlink() == 0 { return Err(error); }
            }
            result => return result,
        }
    }
    unreachable!()
}

fn with_store<T>(project: &Path, create: bool, f: impl FnOnce(&mut DurableStore) -> Result<(T, bool), String>) -> Result<T, String> {
    with_store_in(project, create, &crate::config::config_dir(), f)
}

fn with_store_in<T>(project: &Path, create: bool, config: &Path, f: impl FnOnce(&mut DurableStore) -> Result<(T, bool), String>) -> Result<T, String> {
    let mut f = Some(f);
    let mut value = None;
    store_txn(project, create, config, &mut |store| {
        let (result, changed) = (f.take().expect("the store callback runs once"))(store)?;
        value = Some(result);
        Ok(changed)
    })?;
    Ok(value.expect("a committed store transaction ran its callback"))
}

#[cfg(windows)]
use windows_store::store_txn;

#[cfg(unix)]
fn store_txn(project: &Path, create: bool, config: &Path, f: &mut dyn FnMut(&mut DurableStore) -> Result<bool, String>) -> Result<(), String> {
    let dir = project.join(".claude");
    let path = dir.join("scheduled_tasks.json");
    match std::fs::symlink_metadata(&dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && !create => {
            return f(&mut DurableStore::default()).map(|_| ());
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if let Err(error) = std::fs::create_dir(&dir) {
                if error.kind() != std::io::ErrorKind::AlreadyExists {
                    return Err(format!("Could not create {}: {error}", dir.display()));
                }
            }
        }
        Err(error) => return Err(format!("Could not inspect {}: {error}", dir.display())),
        Ok(_) => {}
    }
    let directory = std::fs::OpenOptions::new().read(true)
        .custom_flags(crate::platform::O_DIRECTORY | crate::platform::O_NOFOLLOW | crate::platform::O_CLOEXEC)
        .open(&dir).map_err(|error| format!("Could not open scheduler directory {}: {error}", dir.display()))?;
    let original_dir = directory.metadata().map_err(|e| e.to_string())?;
    let private = receipt_directory(config)?;
    let canonical = crate::platform::canonicalize(&project).map_err(|e| format!("Could not resolve project {}: {e}", project.display()))?;
    let project_hash = format!("{:x}", Sha256::digest(canonical.as_os_str().as_encoded_bytes()));
    let name = std::ffi::CString::new(format!("lock-{project_hash}")).map_err(|e| e.to_string())?;
    let journal_name = std::ffi::CString::new(format!("txn-{project_hash}")).map_err(|e| e.to_string())?;
    let lock = retry_lock_creation(&private, || {
        let fd = unsafe { libc::openat(private.as_raw_fd(), name.as_ptr(), libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_CLOEXEC, 0o600) };
        if fd < 0 { Err(std::io::Error::last_os_error()) }
        else { Ok(unsafe { std::fs::File::from_raw_fd(fd) }) }
    }).map_err(|e| format!("Could not open scheduler lock: {e}"))?;
    let metadata = lock.metadata().map_err(|e| e.to_string())?;
    if !metadata.is_file() || metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o077 != 0 || metadata.nlink() != 1 {
        return Err("Scheduler lock is not a private, uniquely linked file owned by the current user".into());
    }
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(format!("Could not lock scheduled tasks: {}", std::io::Error::last_os_error()));
    }
    let snapshot = store_snapshot(&path)?;
    recover_receipt_journal(&private, &journal_name, config, &snapshot)?;
    let mut store: DurableStore = match &snapshot {
        Some((_, _, bytes)) => serde_json::from_slice(bytes)
            .map_err(|e| format!("Could not parse {}: {e}", path.display()))?,
        None => DurableStore::default(),
    };
    let unchanged = || -> Result<(), String> {
        let current = std::fs::symlink_metadata(&dir).map_err(|e| format!("Could not inspect {}: {e}", dir.display()))?;
        if !current.is_dir() || current.dev() != original_dir.dev() || current.ino() != original_dir.ino()
            || store_snapshot(&path)? != snapshot {
            return Err(format!("Scheduled task store {} changed concurrently", path.display()));
        }
        Ok(())
    };
    let mut ids = std::collections::HashSet::new();
    for task in &store.tasks {
        if task.id.len() != 8 || !task.id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            || !ids.insert(&task.id) || parse_cron(&task.cron).is_none() {
            return Err(format!("Invalid scheduled task in {}", path.display()));
        }
        local_time(task.created_at)?;
        if let Some(ms) = task.last_fired_at { local_time(ms)?; }
        if let Some(ms) = task.missed_at { local_time(ms)?; }
        if let Some(ms) = task.approved_at { local_time(ms)?; }
        if let Some(claim) = &task.in_flight { local_time(claim.claimed_at)?; }
    }
    let old: Vec<(String, String, String)> = store.tasks.iter().map(|task| {
        Ok((task.id.clone(), task.fingerprint(project)?, task.state_fingerprint(project)?))
    }).collect::<Result<_, String>>()?;
    let changed = f(&mut store)?;
    if changed {
        let temp = std::ffi::CString::new(format!(".scheduled_tasks.{}.tmp", uuid::Uuid::new_v4()))
            .map_err(|e| e.to_string())?;
        let target = std::ffi::CStr::from_bytes_with_nul(b"scheduled_tasks.json\0").unwrap();
        let mut rotations: Vec<ReceiptRotation> = Vec::new();
        let mut journal_written = false;
        let mut committed = false;
        let result = (|| -> Result<(), String> {
            let fd = unsafe { libc::openat(directory.as_raw_fd(), temp.as_ptr(), libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC, 0o600) };
            if fd < 0 { return Err(format!("Could not create scheduler temporary file: {}", std::io::Error::last_os_error())); }
            let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
            let mut bytes = serde_json::to_vec_pretty(&store).map_err(|e| format!("Could not serialize scheduled tasks: {e}"))?;
            bytes.push(b'\n');
            file.write_all(&bytes).map_err(|e| format!("Could not write scheduled tasks: {e}"))?;
            file.sync_all().map_err(|e| format!("Could not sync scheduled tasks: {e}"))?;
            unchanged()?;
            for (id, original, old_state) in &old {
                let current = store.tasks.iter().find(|task| &task.id == id);
                let new_state = current.map(|task| task.state_fingerprint(project)).transpose()?;
                if new_state.as_ref() == Some(old_state) || !receipt_in(config, old_state, false, false)? { continue; }
                let grant = match current {
                    Some(task) if task.fingerprint(project)? == *original => new_state,
                    _ => None,
                };
                let already_granted = match &grant {
                    Some(state) => receipt_in(config, state, false, false)?,
                    None => false,
                };
                rotations.push(ReceiptRotation { old: old_state.clone(), new: grant, new_existed: already_granted });
            }
            if !rotations.is_empty() {
                let journal = ReceiptJournal {
                    before: store_digest(&snapshot),
                    after: format!("{:x}", Sha256::digest(&bytes)),
                    rotations: rotations.iter().map(|rotation| ReceiptRotation {
                        old: rotation.old.clone(), new: rotation.new.clone(), new_existed: rotation.new_existed,
                    }).collect(),
                };
                write_receipt_journal(&private, &journal_name, &journal)?;
                journal_written = true;
                for rotation in &rotations {
                    receipt_in(config, &rotation.old, false, true)?;
                    if let Some(state) = &rotation.new { receipt_in(config, state, true, false)?; }
                }
            }
            unchanged()?;
            if unsafe { libc::renameat(directory.as_raw_fd(), temp.as_ptr(), directory.as_raw_fd(), target.as_ptr()) } != 0 {
                return Err(format!("Could not replace scheduled tasks: {}", std::io::Error::last_os_error()));
            }
            committed = true;
            directory.sync_all().map_err(|e| format!("Could not sync scheduled tasks directory: {e}"))?;
            if journal_written { remove_receipt_journal(&private, &journal_name)?; }
            Ok(())
        })();
        if let Err(error) = result {
            unsafe { libc::unlinkat(directory.as_raw_fd(), temp.as_ptr(), 0); }
            if !committed {
                let mut rollback_error = None;
                if journal_written {
                    for rotation in rotations.iter().rev() {
                        if !rotation.new_existed {
                            if let Some(state) = &rotation.new {
                                if let Err(e) = receipt_in(config, state, false, true) { rollback_error = Some(e); }
                            }
                        }
                        if let Err(e) = receipt_in(config, &rotation.old, true, false) { rollback_error = Some(e); }
                    }
                    if rollback_error.is_none() {
                        if let Err(e) = remove_receipt_journal(&private, &journal_name) { rollback_error = Some(e); }
                    }
                }
                if let Some(e) = rollback_error {
                    return Err(format!("{error}; could not restore cron authorization: {e}"));
                }
            }
            return Err(error);
        }
    }
    Ok(())
}

#[cfg(windows)]
mod windows_store {
    use super::*;
    use crate::platform::MetadataExt;

    #[derive(Serialize, Deserialize)]
    struct ReceiptRotation {
        old: String,
        new: Option<String>,
        new_existed: bool,
    }

    #[derive(Serialize, Deserialize)]
    struct ReceiptJournal {
        before: Option<String>,
        after: String,
        rotations: Vec<ReceiptRotation>,
    }

    type Snapshot = Option<(u64, u64, Vec<u8>)>;

    fn real_dir(path: &Path, what: &str) -> Result<(), String> {
        let meta = std::fs::symlink_metadata(path).map_err(|e| format!("Could not open {what}: {e}"))?;
        if !meta.is_dir() || meta.file_type().is_symlink() {
            return Err(format!("{what} is not a real directory"));
        }
        Ok(())
    }

    fn receipt_directory(config: &Path) -> Result<PathBuf, String> {
        std::fs::create_dir_all(config).map_err(|e| format!("Could not create configuration directory: {e}"))?;
        real_dir(config, "Configuration directory")?;
        let dir = config.join("cron-authorizations");
        if let Err(error) = std::fs::create_dir(&dir) {
            if error.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(format!("Could not create cron authorization directory: {error}"));
            }
        }
        real_dir(&dir, "Cron authorization directory")?;
        Ok(dir)
    }

    fn plain_file(path: &Path, file: &std::fs::File) -> Result<crate::platform::Stat, String> {
        let link = std::fs::symlink_metadata(path).map_err(|e| e.to_string())?;
        let meta = crate::platform::fstat(file).map_err(|e| e.to_string())?;
        if link.file_type().is_symlink() || !meta.is_file() || meta.nlink() != 1 {
            return Err("not a uniquely linked regular file".into());
        }
        Ok(meta)
    }

    pub(super) fn receipt_in(config: &Path, fingerprint: &str, grant: bool, revoke: bool) -> Result<bool, String> {
        let dir = receipt_directory(config)?;
        let path = dir.join(fingerprint);
        if revoke {
            if let Err(error) = std::fs::remove_file(&path) {
                if error.kind() != std::io::ErrorKind::NotFound {
                    return Err(format!("Could not revoke cron authorization: {error}"));
                }
            }
            return Ok(false);
        }
        if std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return Err("Cron authorization is not a private, uniquely linked file owned by the current user".into());
        }
        let file = match std::fs::OpenOptions::new().read(true).write(grant).create(grant).truncate(false).open(&path) {
            Ok(file) => file,
            Err(error) if !grant && error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(format!("Could not open cron authorization: {error}")),
        };
        plain_file(&path, &file).map_err(|_| "Cron authorization is not a private, uniquely linked file owned by the current user".to_string())?;
        if grant {
            file.sync_all().map_err(|e| format!("Could not sync cron authorization: {e}"))?;
        }
        Ok(true)
    }

    fn store_digest(snapshot: &Snapshot) -> Option<String> {
        snapshot.as_ref().map(|(_, _, bytes)| format!("{:x}", Sha256::digest(bytes)))
    }

    fn remove_receipt_journal(path: &Path) -> Result<(), String> {
        std::fs::remove_file(path).map_err(|e| format!("Could not remove cron authorization journal: {e}"))
    }

    fn recover_receipt_journal(path: &Path, config: &Path, snapshot: &Snapshot) -> Result<(), String> {
        let file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(format!("Could not open cron authorization journal: {error}")),
        };
        let meta = plain_file(path, &file).map_err(|_| "Cron authorization journal is not a protected, uniquely linked file".to_string())?;
        if meta.len() > 1_048_576 {
            return Err("Cron authorization journal is not a protected, uniquely linked file".into());
        }
        let journal: ReceiptJournal = serde_json::from_reader(file).map_err(|e| format!("Could not parse cron authorization journal: {e}"))?;
        let valid_hash = |value: &str| value.len() == 64 && value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if !valid_hash(&journal.after) || journal.before.as_deref().is_some_and(|value| !valid_hash(value))
            || journal.rotations.iter().any(|rotation| !valid_hash(&rotation.old) || rotation.new.as_deref().is_some_and(|value| !valid_hash(value))) {
            return Err("Invalid cron authorization journal".into());
        }
        let current = store_digest(snapshot);
        if current == journal.before {
            for rotation in journal.rotations.iter().rev() {
                if !rotation.new_existed {
                    if let Some(state) = &rotation.new { receipt_in(config, state, false, true)?; }
                }
                receipt_in(config, &rotation.old, true, false)?;
            }
        } else if current.as_deref() == Some(journal.after.as_str()) {
            for rotation in &journal.rotations {
                receipt_in(config, &rotation.old, false, true)?;
                if let Some(state) = &rotation.new { receipt_in(config, state, true, false)?; }
            }
        } else {
            return Err("Scheduled task store changed during an incomplete authorization update; review the project and restore the store before retrying".into());
        }
        remove_receipt_journal(path)
    }

    fn write_receipt_journal(private: &Path, path: &Path, journal: &ReceiptJournal) -> Result<(), String> {
        let temporary = private.join(format!(".cron-journal-{}.tmp", uuid::Uuid::new_v4()));
        let result = (|| -> Result<(), String> {
            let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&temporary).map_err(|e| format!("Could not create cron authorization journal: {e}"))?;
            serde_json::to_writer(&mut file, journal).map_err(|e| format!("Could not write cron authorization journal: {e}"))?;
            file.sync_all().map_err(|e| format!("Could not sync cron authorization journal: {e}"))?;
            drop(file);
            std::fs::rename(&temporary, path).map_err(|e| format!("Could not install cron authorization journal: {e}"))
        })();
        if result.is_err() { let _ = std::fs::remove_file(&temporary); }
        result
    }

    fn store_snapshot(path: &Path) -> Result<Snapshot, String> {
        let mut file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(format!("Could not read {}: {error}", path.display())),
        };
        let before = plain_file(path, &file).map_err(|_| format!("Scheduled task store {} is not a uniquely linked file", path.display()))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).map_err(|e| format!("Could not read {}: {e}", path.display()))?;
        let after = crate::platform::fstat(&file).map_err(|e| e.to_string())?;
        if before.len() != after.len() || before.mtime() != after.mtime() || before.mtime_nsec() != after.mtime_nsec()
            || before.ctime() != after.ctime() || before.ctime_nsec() != after.ctime_nsec() {
            return Err(format!("Scheduled task store {} changed while reading", path.display()));
        }
        Ok(Some((before.dev(), before.ino(), bytes)))
    }

    pub(super) fn store_txn(project: &Path, create: bool, config: &Path, f: &mut dyn FnMut(&mut DurableStore) -> Result<bool, String>) -> Result<(), String> {
        let dir = project.join(".claude");
        let path = dir.join("scheduled_tasks.json");
        match std::fs::symlink_metadata(&dir) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && !create => {
                return f(&mut DurableStore::default()).map(|_| ());
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if let Err(error) = std::fs::create_dir(&dir) {
                    if error.kind() != std::io::ErrorKind::AlreadyExists {
                        return Err(format!("Could not create {}: {error}", dir.display()));
                    }
                }
            }
            Err(error) => return Err(format!("Could not inspect {}: {error}", dir.display())),
            Ok(_) => {}
        }
        real_dir(&dir, &format!("Scheduler directory {}", dir.display()))?;
        let original_dir = crate::platform::path_identity(&dir).map_err(|e| e.to_string())?;
        let private = receipt_directory(config)?;
        let canonical = crate::platform::canonicalize(&project).map_err(|e| format!("Could not resolve project {}: {e}", project.display()))?;
        let project_hash = format!("{:x}", Sha256::digest(canonical.as_os_str().as_encoded_bytes()));
        let lock_path = private.join(format!("lock-{project_hash}"));
        let journal_path = private.join(format!("txn-{project_hash}"));
        if std::fs::symlink_metadata(&lock_path).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return Err("Scheduler lock is not a private, uniquely linked file owned by the current user".into());
        }
        let lock = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&lock_path).map_err(|e| format!("Could not open scheduler lock: {e}"))?;
        plain_file(&lock_path, &lock).map_err(|_| "Scheduler lock is not a private, uniquely linked file owned by the current user".to_string())?;
        lock.lock().map_err(|e| format!("Could not lock scheduled tasks: {e}"))?;
        let snapshot = store_snapshot(&path)?;
        recover_receipt_journal(&journal_path, config, &snapshot)?;
        let mut store: DurableStore = match &snapshot {
            Some((_, _, bytes)) => serde_json::from_slice(bytes).map_err(|e| format!("Could not parse {}: {e}", path.display()))?,
            None => DurableStore::default(),
        };
        let unchanged = || -> Result<(), String> {
            let current = std::fs::symlink_metadata(&dir).map_err(|e| format!("Could not inspect {}: {e}", dir.display()))?;
            if !current.is_dir() || current.file_type().is_symlink() || crate::platform::path_identity(&dir).ok() != Some(original_dir) || store_snapshot(&path)? != snapshot {
                return Err(format!("Scheduled task store {} changed concurrently", path.display()));
            }
            Ok(())
        };
        let mut ids = std::collections::HashSet::new();
        for task in &store.tasks {
            if task.id.len() != 8 || !task.id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                || !ids.insert(&task.id) || parse_cron(&task.cron).is_none() {
                return Err(format!("Invalid scheduled task in {}", path.display()));
            }
            local_time(task.created_at)?;
            if let Some(ms) = task.last_fired_at { local_time(ms)?; }
            if let Some(ms) = task.missed_at { local_time(ms)?; }
            if let Some(ms) = task.approved_at { local_time(ms)?; }
            if let Some(claim) = &task.in_flight { local_time(claim.claimed_at)?; }
        }
        let old: Vec<(String, String, String)> = store.tasks.iter().map(|task| {
            Ok((task.id.clone(), task.fingerprint(project)?, task.state_fingerprint(project)?))
        }).collect::<Result<_, String>>()?;
        let changed = f(&mut store)?;
        if changed {
            let temp = dir.join(format!(".scheduled_tasks.{}.tmp", uuid::Uuid::new_v4()));
            let mut rotations: Vec<ReceiptRotation> = Vec::new();
            let mut journal_written = false;
            let mut committed = false;
            let result = (|| -> Result<(), String> {
                let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&temp).map_err(|e| format!("Could not create scheduler temporary file: {e}"))?;
                let mut bytes = serde_json::to_vec_pretty(&store).map_err(|e| format!("Could not serialize scheduled tasks: {e}"))?;
                bytes.push(b'\n');
                file.write_all(&bytes).map_err(|e| format!("Could not write scheduled tasks: {e}"))?;
                file.sync_all().map_err(|e| format!("Could not sync scheduled tasks: {e}"))?;
                drop(file);
                unchanged()?;
                for (id, original, old_state) in &old {
                    let current = store.tasks.iter().find(|task| &task.id == id);
                    let new_state = current.map(|task| task.state_fingerprint(project)).transpose()?;
                    if new_state.as_ref() == Some(old_state) || !receipt_in(config, old_state, false, false)? { continue; }
                    let grant = match current {
                        Some(task) if task.fingerprint(project)? == *original => new_state,
                        _ => None,
                    };
                    let already_granted = match &grant {
                        Some(state) => receipt_in(config, state, false, false)?,
                        None => false,
                    };
                    rotations.push(ReceiptRotation { old: old_state.clone(), new: grant, new_existed: already_granted });
                }
                if !rotations.is_empty() {
                    let journal = ReceiptJournal {
                        before: store_digest(&snapshot),
                        after: format!("{:x}", Sha256::digest(&bytes)),
                        rotations: rotations.iter().map(|rotation| ReceiptRotation { old: rotation.old.clone(), new: rotation.new.clone(), new_existed: rotation.new_existed }).collect(),
                    };
                    write_receipt_journal(&private, &journal_path, &journal)?;
                    journal_written = true;
                    for rotation in &rotations {
                        receipt_in(config, &rotation.old, false, true)?;
                        if let Some(state) = &rotation.new { receipt_in(config, state, true, false)?; }
                    }
                }
                unchanged()?;
                std::fs::rename(&temp, &path).map_err(|e| format!("Could not replace scheduled tasks: {e}"))?;
                committed = true;
                if journal_written { remove_receipt_journal(&journal_path)?; }
                Ok(())
            })();
            if let Err(error) = result {
                let _ = std::fs::remove_file(&temp);
                if !committed {
                    let mut rollback_error = None;
                    if journal_written {
                        for rotation in rotations.iter().rev() {
                            if !rotation.new_existed {
                                if let Some(state) = &rotation.new {
                                    if let Err(e) = receipt_in(config, state, false, true) { rollback_error = Some(e); }
                                }
                            }
                            if let Err(e) = receipt_in(config, &rotation.old, true, false) { rollback_error = Some(e); }
                        }
                        if rollback_error.is_none() {
                            if let Err(e) = remove_receipt_journal(&journal_path) { rollback_error = Some(e); }
                        }
                    }
                    if let Some(e) = rollback_error {
                        return Err(format!("{error}; could not restore cron authorization: {e}"));
                    }
                }
                return Err(error);
            }
        }
        Ok(())
    }
}

#[derive(Clone)]
struct Fields {
    minute: Vec<u32>,
    hour: Vec<u32>,
    dom: Vec<u32>,
    month: Vec<u32>,
    dow: Vec<u32>,
}

fn parse_field(spec: &str, lo: u32, hi: u32) -> Option<Vec<u32>> {
    let mut out = Vec::new();
    for part in spec.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((r, s)) => (r, s.parse::<u32>().ok().filter(|s| *s > 0)?),
            None => (part, 1),
        };
        let (start, end) = if range == "*" {
            (lo, hi)
        } else if let Some((a, b)) = range.split_once('-') {
            (
                a.parse::<u32>().ok()?,
                b.parse::<u32>().ok()?,
            )
        } else {
            let value = range.parse::<u32>().ok()?;
            let end = if step > 1 { hi } else { value };
            (value, end)
        };
        if start < lo || end > hi || start > end {
            return None;
        }
        let mut value = start;
        while value <= end {
            out.push(value);
            let Some(next) = value.checked_add(step) else { break };
            value = next;
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

fn parse_cron(expr: &str) -> Option<Fields> {
    let parts: Vec<&str> = expr.split_whitespace().collect();
    if parts.len() != 5 {
        return None;
    }
    let mut dow = parse_field(parts[4], 0, 7)?;
    for day in dow.iter_mut() {
        if *day == 7 {
            *day = 0;
        }
    }
    dow.sort_unstable();
    dow.dedup();
    Some(Fields {
        minute: parse_field(parts[0], 0, 59)?,
        hour: parse_field(parts[1], 0, 23)?,
        dom: parse_field(parts[2], 1, 31)?,
        month: parse_field(parts[3], 1, 12)?,
        dow,
    })
}

pub fn is_valid_cron(expr: &str) -> bool {
    parse_cron(expr).is_some()
}
fn day_matches(f: &Fields, dom: u32, month: u32, dow: u32) -> bool {
    if !f.month.contains(&month) {
        return false;
    }
    // Standard cron: a restricted day-of-month and day-of-week are ORed.
    let dom_restricted = f.dom.len() != 31;
    let dow_restricted = f.dow.len() != 7;
    let dom_ok = f.dom.contains(&dom);
    let dow_ok = f.dow.contains(&dow);
    match (dom_restricted, dow_restricted) {
        (true, true) => dom_ok || dow_ok,
        (true, false) => dom_ok,
        (false, true) => dow_ok,
        (false, false) => true,
    }
}

fn next_run(f: &Fields, from: NaiveDateTime) -> Option<NaiveDateTime> {
    let mut slot = from.with_second(0)?.with_nanosecond(0)? + Duration::minutes(1);
    for _ in 0..(60 * 24 * 366 * 5) {
        if f.minute.contains(&slot.minute())
            && f.hour.contains(&slot.hour())
            && day_matches(f, slot.day(), slot.month(), slot.weekday().num_days_from_sunday())
        {
            return Some(slot);
        }
        slot += Duration::minutes(1);
    }
    None
}

fn fraction(id: &str) -> f64 {
    let prefix = id.get(..id.len().min(8)).unwrap_or("");
    u32::from_str_radix(prefix, 16).map(|v| v as f64 / 4_294_967_296.0).unwrap_or(0.0)
}

fn one_shot_lead_ms(id: &str, config: &CronConfig) -> i64 {
    (config.one_shot_floor_ms + fraction(id) * (config.one_shot_max_ms - config.one_shot_floor_ms)) as i64
}

fn next_fire(id: &str, cron: &str, fields: &Fields, from: NaiveDateTime, recurring: bool) -> Option<NaiveDateTime> {
    next_fire_with(id, cron, fields, from, recurring, &cron_config())
}

fn next_fire_with(id: &str, cron: &str, fields: &Fields, from: NaiveDateTime, recurring: bool, config: &CronConfig) -> Option<NaiveDateTime> {
    let first = next_run(fields, from)?;
    if recurring {
        let Some(second) = next_run(fields, first) else { return Some(first) };
        let interval = (second - first).num_milliseconds();
        if let Some(delay) = cache_lead_delay_ms(cron, interval, config) {
            return Some(from + Duration::milliseconds(delay));
        }
        let offset = (fraction(id) * config.recurring_frac * interval as f64).min(config.recurring_cap_ms);
        Some(first + Duration::milliseconds(offset as i64))
    } else if first.minute() % config.one_shot_minute_mod != 0 {
        Some(first)
    } else {
        Some(from.max(first - Duration::milliseconds(one_shot_lead_ms(id, config))))
    }
}

fn next_slot_instant(fields: &Fields, from_ms: i64) -> Option<i64> {
    let mut slot = from_ms.div_euclid(60_000).checked_add(1)?.checked_mul(60_000)?;
    for _ in 0..(60 * 24 * 366 * 5) {
        let local = Local.timestamp_millis_opt(slot).single()?;
        if fields.minute.contains(&local.minute())
            && fields.hour.contains(&local.hour())
            && day_matches(fields, local.day(), local.month(), local.weekday().num_days_from_sunday()) {
            return Some(slot);
        }
        slot = slot.checked_add(60_000)?;
    }
    None
}

fn next_fire_instant(id: &str, cron: &str, fields: &Fields, from_ms: i64, recurring: bool) -> Option<i64> {
    let config = cron_config();
    let first = next_slot_instant(fields, from_ms)?;
    if recurring {
        let Some(second) = next_slot_instant(fields, first) else { return Some(first) };
        let interval = second - first;
        if let Some(delay) = cache_lead_delay_ms(cron, interval, &config) {
            return from_ms.checked_add(delay);
        }
        let offset = (fraction(id) * config.recurring_frac * interval as f64).min(config.recurring_cap_ms);
        first.checked_add(offset as i64)
    } else if Local.timestamp_millis_opt(first).single()?.minute() % config.one_shot_minute_mod != 0 {
        Some(first)
    } else {
        Some(from_ms.max(first - one_shot_lead_ms(id, &config)))
    }
}

fn plain(spec: &str) -> Option<u32> {
    if spec.is_empty() || !spec.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    spec.parse().ok()
}

fn clock(hour: u32, minute: u32) -> String {
    let suffix = if hour < 12 { "AM" } else { "PM" };
    let h12 = match hour % 12 {
        0 => 12,
        h => h,
    };
    format!("{h12}:{minute:02} {suffix}")
}

const DAY_NAMES: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];

pub(crate) fn describe(expr: &str) -> String {
    let parts: Vec<&str> = expr.split_whitespace().collect();
    if parts.len() != 5 {
        return expr.to_string();
    }
    let (minute, hour, dom, month, dow) = (parts[0], parts[1], parts[2], parts[3], parts[4]);
    let tail_all = dom == "*" && month == "*" && dow == "*";
    if tail_all {
        if minute == "*" || minute == "*/1" {
            if hour == "*" {
                return "Every minute".into();
            }
        }
        if let Some(n) = minute.strip_prefix("*/") {
            if hour == "*" {
                if let Some(n) = plain(n) {
                    return if n == 1 {
                        "Every minute".into()
                    } else {
                        format!("Every {n} minutes")
                    };
                }
            }
        }
        if hour == "*" {
            if let Some(m) = plain(minute) {
                return if m == 0 {
                    "Every hour".into()
                } else {
                    format!("Every hour at :{m:02}")
                };
            }
        }
    }
    let (Some(m), Some(h)) = (plain(minute), plain(hour)) else {
        return expr.to_string();
    };
    if month != "*" || dom != "*" {
        return expr.to_string();
    }
    let when = clock(h, m);
    if dow == "*" {
        return format!("Every day at {when}");
    }
    if dow == "1-5" {
        return format!("Weekdays at {when}");
    }
    if let Some(day) = plain(dow) {
        if let Some(name) = DAY_NAMES.get(day as usize) {
            return format!("Every {name} at {when}");
        }
    }
    expr.to_string()
}

fn stamp(time: NaiveDateTime) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let suffix = if time.hour() < 12 { "am" } else { "pm" };
    let h12 = match time.hour() % 12 {
        0 => 12,
        h => h,
    };
    format!(
        "{} {} {}:{:02}{}",
        MONTHS[time.month0() as usize],
        time.day(),
        h12,
        time.minute(),
        suffix
    )
}

fn fresh_id() -> String {
    let bytes = uuid::Uuid::new_v4().into_bytes();
    format!("{:02x}{:02x}{:02x}{:02x}", bytes[0], bytes[1], bytes[2], bytes[3])
}

pub fn round_minute(time: NaiveDateTime) -> NaiveDateTime {
    let ms = epoch_ms(time);
    let rounded = ((ms as f64) / 60_000.0).round() as i64 * 60_000;
    Local
        .timestamp_millis_opt(rounded)
        .single()
        .map(|t| t.naive_local())
        .unwrap_or(time)
}

pub fn stamp_of(time: NaiveDateTime) -> String {
    stamp(round_minute(time))
}

fn truncate_prompt(text: &str, max: usize) -> String {
    let mut first = text;
    if let Some(index) = text.find('\n') {
        first = &text[..index];
        if first.chars().count() + 1 > max {
            return truncate_chars(first, max);
        }
        return format!("{first}…");
    }
    truncate_chars(first, max)
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    if max <= 1 {
        return "…".into();
    }
    let mut out: String = text.chars().take(max - 1).collect();
    out.push('…');
    out
}

fn epoch_ms(time: NaiveDateTime) -> i64 {
    match Local.from_local_datetime(&time) {
        chrono::LocalResult::Single(value) => value.timestamp_millis(),
        chrono::LocalResult::Ambiguous(first, second) => {
            let now = Local::now().timestamp_millis();
            if first.timestamp_millis() >= now { first.timestamp_millis() } else { second.timestamp_millis() }
        }
        chrono::LocalResult::None => (1..=2880)
            .find_map(|minutes| time.checked_add_signed(Duration::minutes(minutes))
                .and_then(|value| Local.from_local_datetime(&value).earliest()))
            .map(|value| value.timestamp_millis())
            .unwrap_or_else(|| Local::now().timestamp_millis()),
    }
}

pub fn create(rt: &Runtime, input: &Value) -> ToolOutput {
    let conversation_id = match rt.current_conversation_id() {
        Ok(id) => id,
        Err(error) => return ToolOutput::err(error.to_string()),
    };
    let cron = input.get("cron").and_then(|v| v.as_str()).unwrap_or("");
    let prompt = input.get("prompt").and_then(|v| v.as_str()).unwrap_or("");
    let recurring = input
        .get("recurring")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let persistence_off = persistence_off(rt);
    let durable = input.get("durable").and_then(Value::as_bool).unwrap_or(false)
        && crate::config::growthbook_gate("tengu_kairos_cron_durable")
        && persistence_off.is_none();
    let Some(fields) = parse_cron(cron) else {
        return ToolOutput::err(format!(
            "Invalid cron expression '{cron}'. Expected 5 fields: M H DoM Mon DoW."
        ));
    };
    let instant = Local::now();
    let now = instant.naive_local();
    let now_ms = instant.timestamp_millis();
    let id = fresh_id();
    let next_ms = if durable {
        next_fire_instant(&id, cron, &fields, now_ms, recurring)
    } else {
        next_fire(&id, cron, &fields, now, recurring).map(epoch_ms)
    };
    let Some(next_ms) = next_ms else {
        return ToolOutput::err(format!(
            "Cron expression '{cron}' does not match any calendar date in the next year."
        ));
    };
    let next = match local_time(next_ms) {
        Ok(next) => next,
        Err(error) => return ToolOutput::err(error),
    };
    let project = rt.cron_project.clone();
    let mut jobs = rt.crons.lock().unwrap();
    let mut authorization = None;
    let stored = with_store(&project, durable, |store| {
        if jobs.len() + store.tasks.len() >= 50 {
            return Err("Too many scheduled jobs (max 50). Cancel one first.".into());
        }
        if durable {
            if store.tasks.iter().any(|task| task.id == id) {
                return Err("A scheduled job with this ID already exists".into());
            }
            let task = DurableJob {
                id: id.clone(), cron: cron.to_string(), prompt: prompt.to_string(),
                recurring, created_at: now_ms, last_fired_at: None,
                max_age_ms: recurring.then_some(EXPIRY_DAYS * 86_400_000),
                created_by_session_id: Some(conversation_id.clone()),
                created_by_pid: Some(std::process::id()),
                created_in_project: Some(project.to_string_lossy().into_owned()),
                created_under_sign_in: sign_in(rt).map(|sign_in| sign_in_stamp(&sign_in, &uuid::Uuid::new_v4().to_string())),
                approved_at: None, in_flight: None, missed_at: None, extra: serde_json::Map::new(),
            };
            authorization = Some(task.state_fingerprint(&project)?);
            store.tasks.push(task);
        }
        Ok(((), durable))
    });
    if let Err(error) = stored { return ToolOutput::err(error); }
    if let Some(state) = authorization {
        if let Err(error) = receipt(&state, true, false) {
            return ToolOutput::err(format!("Scheduled task {id} was saved but could not be authorized: {error}"));
        }
    }
    let job = Job {
        id: id.clone(),
        cron: cron.to_string(),
        prompt: prompt.to_string(),
        recurring,
        next_run: next,
        next_fire_at: next_ms,
        created: now,
        durable: false,
        project,
        state_fingerprint: String::new(),
        fingerprint: String::new(),
        untrusted: false,
    };
    let location = crate::scheduled_firing::job_location(durable, persistence_off);
    let next_run = stamp_of(next);
    let text = crate::scheduled_firing::CreateResult {
        id: &job.id,
        human_schedule: &describe(cron),
        recurring,
        location: &location,
        next_run: Some(&next_run),
        expiry_days: EXPIRY_DAYS,
        others: None,
    }
    .text();
    crate::skills::debug_log_line(&format!("[ScheduledTasks] scheduled {} for {}", job.id, iso_utc(next_ms)));
    if !durable {
        jobs.push(job);
        crate::bg_rv::in_flight_changed();
    }
    arm(rt);
    let mut output = ToolOutput::ok(text);
    output.result = Some(json!({
        "id": id,
        "humanSchedule": describe(cron),
        "recurring": recurring,
        "durable": durable,
        "nextFireAt": next_ms,
    }));
    if recurring {
        output.result.as_mut().unwrap()["maxAgeMs"] = json!(EXPIRY_DAYS * 86_400_000);
    }
    output
}

pub fn list(rt: &Runtime) -> ToolOutput {
    let instant = Local::now();
    let now = instant.naive_local();
    let now_ms = instant.timestamp_millis();
    let jobs = rt.crons.lock().unwrap();
    let project = rt.cron_project.clone();
    let sign_in = sign_in(rt);
    let durable = match with_store(&project, false, |store| {
        let mut jobs = Vec::new();
        for task in &store.tasks {
            let from = task.last_fired_at.unwrap_or(task.created_at);
            let held = held_for_sign_in(task, sign_in.as_deref(), task.created_by_pid == Some(std::process::id()));
            jobs.push((task.job(from, &project)?, held));
        }
        Ok((jobs, false))
    }) {
        Ok(jobs) => jobs,
        Err(error) => return ToolOutput::err(error),
    };
    if jobs.is_empty() && durable.is_empty() {
        let mut output = ToolOutput::ok("No scheduled jobs.");
        output.result = Some(json!({ "jobs": [] }));
        return output;
    }
    let persistence_off = persistence_off(rt);
    let scheduling_on = scheduling_enabled();
    let mut entries = Vec::new();
    let mut lines = Vec::new();
    let durable_rows = durable.iter().map(|(job, held)| (job, true, *held));
    for (index, (job, is_durable, held)) in durable_rows.chain(jobs.iter().map(|job| (job, false, false))).enumerate() {
        let hidden = persistence_off.filter(|_| is_durable);
        let id = match hidden {
            Some(_) if !(job.id.len() == 8 && job.id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))) => crate::scheduled_firing::hidden_job_id(index),
            _ => job.id.clone(),
        };
        let prompt = match hidden {
            _ if held => OTHER_SIGN_IN_PROMPT.to_string(),
            Some(reason) => crate::scheduled_firing::hidden_job_prompt(reason),
            None => crate::scheduled_firing::stored_prompt(&job.prompt),
        };
        let next_ms = match (scheduling_on, hidden, is_durable) {
            _ if held => None,
            (false, _, _) | (_, Some(_), _) => None,
            (true, None, true) => Some(job.next_fire_at.max(now_ms)),
            (true, None, false) => Some(epoch_ms(job.next_run.max(now))),
        };
        let next = match next_ms.map(local_time).transpose() { Ok(next) => next.map(stamp_of), Err(error) => return ToolOutput::err(error) };
        lines.push(crate::scheduled_firing::cron_list_row(&id, &describe(&job.cron), job.recurring, !is_durable, next.as_deref(), &prompt));
        let mut entry = json!({
            "id": id, "cron": job.cron, "humanSchedule": describe(&job.cron),
            "prompt": prompt,
        });
        if job.recurring { entry["recurring"] = json!(true); }
        if !is_durable { entry["durable"] = json!(false); }
        if let Some(next_ms) = next_ms { entry["nextFireAt"] = json!(next_ms); }
        entries.push(entry);
    }
    let preamble = crate::scheduled_firing::cron_list_preamble(scheduling_on, persistence_off, !durable.is_empty(), "CronDelete");
    let mut output = ToolOutput::ok(format!("{preamble}{}", lines.join("\n")));
    output.result = Some(json!({ "jobs": entries }));
    output
}

pub fn delete(rt: &Runtime, input: &Value) -> ToolOutput {
    let id = input.get("id").and_then(|v| v.as_str()).unwrap_or("");
    let mut jobs = rt.crons.lock().unwrap();
    if let Some(index) = jobs.iter().position(|job| job.id == id) {
        jobs.remove(index);
        crate::bg_rv::in_flight_changed();
    } else {
        match with_store(&rt.cron_project, false, |store| {
            let Some(index) = store.tasks.iter().position(|job| job.id == id) else {
                return Ok((false, false));
            };
            let now_ms = Local::now().timestamp_millis();
            if store.tasks[index].in_flight.as_ref().is_some_and(|claim| claim.started && owner_alive(claim, now_ms)) {
                if !store.tasks[index].recurring {
                    return Err(format!("Scheduled task '{id}' is already running"));
                }
                store.tasks[index].in_flight.as_mut().unwrap().cancelled = true;
                return Ok((true, true));
            }
            store.tasks.remove(index);
            Ok((true, true))
        }) {
            Ok(true) => {}
            Ok(false) => return ToolOutput::err(format!("No scheduled job with id '{id}'")),
            Err(error) => return ToolOutput::err(error),
        }
    }
    let mut output = ToolOutput::ok(format!("Cancelled job {id}."));
    output.result = Some(json!({ "id": id }));
    output
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResumedTask {
    pub id: String,
    pub cron: String,
    pub prompt: String,
    pub created_ms: i64,
    pub recurring: bool,
}

pub fn resumable_session_tasks(records: &[Value], now_ms: i64) -> Vec<ResumedTask> {
    let mut calls: Vec<(String, Value, Option<i64>)> = Vec::new();
    let mut results: HashMap<String, Value> = HashMap::new();
    let mut deleted: std::collections::HashSet<String> = std::collections::HashSet::new();
    // `Date.parse(n.timestamp)`: a call whose time can't be read is NaN, and
    // no comparison with it lets the task back.
    let millis = |record: &Value| {
        record.get("timestamp").and_then(Value::as_str)
            .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
            .map(|time| time.timestamp_millis())
    };
    for record in records {
        let blocks = || record.pointer("/message/content").and_then(Value::as_array).into_iter().flatten();
        match record.get("type").and_then(Value::as_str) {
            Some("assistant") => {
                let remote = record.get("remoteSourced") == Some(&Value::Bool(true));
                for block in blocks().filter(|block| block.get("type").and_then(Value::as_str) == Some("tool_use")) {
                    let (Some(id), Some(name)) = (block.get("id").and_then(Value::as_str), block.get("name").and_then(Value::as_str)) else { continue };
                    let input = block.get("input").filter(|input| input.is_object()).cloned().unwrap_or_else(|| json!({}));
                    match name {
                        "CronCreate" if !remote => calls.push((id.to_string(), input, millis(record))),
                        "CronDelete" => {
                            if let Some(task) = input.get("id").and_then(Value::as_str) {
                                deleted.insert(task.to_string());
                            }
                        }
                        _ => {}
                    }
                }
            }
            Some("user") => {
                let Some(result) = record.get("toolUseResult").filter(|result| result.is_object()) else { continue };
                for block in blocks() {
                    if block.get("type").and_then(Value::as_str) == Some("tool_result") && block.get("is_error") != Some(&Value::Bool(true)) {
                        if let Some(id) = block.get("tool_use_id").and_then(Value::as_str) {
                            results.insert(id.to_string(), result.clone());
                        }
                    }
                }
            }
            Some("attachment") if record.pointer("/attachment/type").and_then(Value::as_str) == Some("session_cron_carry") => {
                deleted.extend(record.pointer("/attachment/ended").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_string));
            }
            _ => {}
        }
    }
    let mut tasks = Vec::new();
    for (call, input, created_ms) in calls {
        let Some(created_ms) = created_ms else { continue };
        let Some(result) = results.get(&call) else { continue };
        let Some(id) = result.get("id").and_then(Value::as_str) else { continue };
        if result.get("durable") == Some(&Value::Bool(true)) || deleted.contains(id) {
            continue;
        }
        let (Some(cron), Some(prompt)) = (input.get("cron").and_then(Value::as_str), input.get("prompt").and_then(Value::as_str)) else { continue };
        let recurring = result.get("recurring") != Some(&Value::Bool(false));
        if recurring {
            if now_ms.saturating_sub(created_ms) >= max_age_ms(result.get("maxAgeMs").and_then(Value::as_i64)) {
                continue;
            }
        } else {
            let next = parse_cron(cron).zip(local_time(created_ms).ok()).and_then(|(fields, created)| next_fire(id, cron, &fields, created, false));
            if next.is_none_or(|next| epoch_ms(next) < now_ms) {
                continue;
            }
        }
        tasks.push(ResumedTask { id: id.to_string(), cron: cron.to_string(), prompt: prompt.to_string(), created_ms, recurring });
    }
    tasks
}

fn install_resumed(jobs: &Mutex<Vec<Job>>, armed: &std::sync::atomic::AtomicBool, pending: Vec<Job>) -> usize {
    let mut jobs = jobs.lock().unwrap_or_else(|error| error.into_inner());
    let before = jobs.len();
    for job in pending {
        if !jobs.iter().any(|existing| existing.id == job.id) {
            jobs.push(job);
        }
    }
    let count = jobs.len() - before;
    if count != 0 {
        armed.store(true, std::sync::atomic::Ordering::SeqCst);
        crate::bg_rv::in_flight_changed();
        crate::tui::wake();
    }
    count
}

pub(crate) fn restore_jobs(rt: &Runtime, source: Option<&str>, pending: Vec<Job>) -> usize {
    if pending.is_empty() || !scheduling_enabled() {
        return 0;
    }
    let Some(owner) = source.filter(|id| !crate::agentview::session_holders(id).is_empty()) else {
        return install_resumed(&rt.crons, &rt.cron_armed, pending);
    };
    let owner = owner.to_owned();
    let jobs = std::sync::Arc::downgrade(&rt.crons);
    let armed = std::sync::Arc::downgrade(&rt.cron_armed);
    // A background handoff can overlap the process it replaces.
    std::thread::spawn(move || {
        for _ in 0..15 {
            std::thread::sleep(std::time::Duration::from_secs(1));
            let (Some(jobs), Some(armed)) = (jobs.upgrade(), armed.upgrade()) else { return };
            if crate::agentview::session_holders(&owner).is_empty() {
                if scheduling_enabled() {
                    install_resumed(&jobs, &armed, pending);
                }
                return;
            }
        }
    });
    0
}

pub(crate) fn resume_owner(records: &[Value]) -> Option<&str> {
    records.iter().rev().find_map(|row| row.get("sessionId")?.as_str().filter(|id| !id.is_empty()))
}

fn resumed_fire(task: &ResumedTask, fields: &Fields, created: NaiveDateTime, now: NaiveDateTime) -> Option<NaiveDateTime> {
    if !task.recurring {
        return next_fire(&task.id, &task.cron, fields, created, false);
    }
    let config = cron_config();
    if let Some(delay) = minute_step_cron(&task.cron).and_then(|step| cache_lead_delay_ms(&task.cron, step, &config)) {
        let elapsed = (now - created).num_milliseconds().max(0);
        return Some(created + Duration::milliseconds(((elapsed - 1).max(0) / delay + 1) * delay));
    }
    // The last nominal slot may still be waiting for its jitter. Earlier
    // slots cannot overlap it, since jitter is a fraction of the interval.
    let mut slot = now.with_second(0)?.with_nanosecond(0)?;
    let oldest = created.max(now - Duration::milliseconds(config.recurring_cap_ms.ceil() as i64));
    while slot > created && slot >= oldest {
        if fields.minute.contains(&slot.minute()) && fields.hour.contains(&slot.hour())
            && day_matches(fields, slot.day(), slot.month(), slot.weekday().num_days_from_sunday()) {
            let pending = next_fire_with(&task.id, &task.cron, fields, slot - Duration::milliseconds(1), true, &config)?;
            if pending >= now { return Some(pending); }
            break;
        }
        slot -= Duration::minutes(1);
    }
    next_fire_with(&task.id, &task.cron, fields, now, true, &config)
}

pub fn resurrect_session_tasks(rt: &Runtime, records: &[Value]) -> usize {
    if !scheduling_enabled() {
        return 0;
    }
    let instant = Local::now();
    let now = instant.naive_local();
    let mut jobs = Vec::new();
    for task in resumable_session_tasks(records, instant.timestamp_millis()) {
        let (Some(fields), Ok(created)) = (parse_cron(&task.cron), local_time(task.created_ms)) else { continue };
        let Some(next) = resumed_fire(&task, &fields, created, now) else { continue };
        jobs.push(Job {
            id: task.id,
            cron: task.cron,
            prompt: task.prompt,
            recurring: task.recurring,
            next_run: next,
            next_fire_at: epoch_ms(next),
            created,
            durable: false,
            project: rt.cron_project.clone(),
            state_fingerprint: String::new(),
            fingerprint: String::new(),
            untrusted: false,
        });
    }
    restore_jobs(rt, resume_owner(records), jobs)
}

pub fn stop_session_tasks_at_exit(rt: &Runtime, responding: bool) -> bool {
    if responding {
        return false;
    }
    let (ended, notices) = session_tasks_to_end(&rt.crons.lock().unwrap_or_else(|error| error.into_inner()));
    if ended.is_empty() {
        return false;
    }
    let written = rt.session.lock().ok()
        .and_then(|mut guard| guard.as_mut().map(|session| session.record_tasks_ended(&ended, &notices)))
        .transpose()
        .unwrap_or_else(|error| {
            crate::skills::debug_log_line(&format!("Stopped scheduled tasks were not recorded: {error}"));
            None
        })
        .unwrap_or(false);
    if !written {
        return false;
    }
    rt.crons.lock().unwrap_or_else(|error| error.into_inner()).retain(|job| !ended.contains(&job.id));
    crate::bg_rv::in_flight_changed();
    true
}

fn session_tasks_to_end(jobs: &[Job]) -> (Vec<String>, Vec<String>) {
    jobs.iter()
        .filter(|job| !job.durable)
        .map(|job| (job.id.clone(), crate::scheduled_firing::stopped_scheduled_task(&job.prompt)))
        .unzip()
}

pub fn durable_available(rt: &Runtime) -> Result<bool, String> {
    if !rt.session_persistence || persistence_off(rt).is_some() { return Ok(false); }
    let session_cwd = {
        let session = rt.session.lock().map_err(|_| "Session lock poisoned".to_string())?;
        // A subagent's sidechain transcript is not a session that can own
        // durable jobs.
        let Some(session) = session.as_ref().filter(|session| !session.is_sidechain()) else { return Ok(false) };
        session.cwd.clone()
    };
    let runtime_cwd = rt.cwd.lock().map_err(|_| "Working directory lock poisoned".to_string())?.clone();
    let hook_cwd = rt.hooks.cwd.lock().map_err(|_| "Hook working directory lock poisoned".to_string())?.clone();
    let (policy_cwd, policy_root) = {
        let policy = rt.policy.lock().map_err(|_| "Permission policy lock poisoned".to_string())?;
        (policy.cwd.clone(), policy.root.clone())
    };
    for path in [runtime_cwd, hook_cwd, policy_cwd, policy_root, session_cwd] {
        let canonical = crate::platform::canonicalize(&path).map_err(|e| format!("Could not resolve execution directory {}: {e}", path.display()))?;
        if canonical != rt.cron_project {
            return Err(format!("Scheduled tasks are paused until the session returns to {}", rt.cron_project.display()));
        }
    }
    Ok(true)
}

pub fn missed(rt: &Runtime, now: NaiveDateTime) -> Result<Vec<Job>, String> {
    if !durable_available(rt)? { return Ok(Vec::new()); }
    let start = started(rt, now)?;
    let now_ms = Local::now().timestamp_millis();
    let project = rt.cron_project.clone();
    with_store(&project, false, |store| {
        let mut missed = Vec::new();
        let mut remove = Vec::new();
        for (index, task) in store.tasks.iter().enumerate() {
            if task.in_flight.as_ref().is_some_and(|claim| claim.cancelled && !owner_alive(claim, now_ms))
                && receipt(&task.state_fingerprint(&project)?, false, false)? {
                remove.push(index);
            }
        }
        let mut changed = !remove.is_empty();
        for index in remove.into_iter().rev() { store.tasks.remove(index); }
        let sign_in = sign_in(rt);
        for task in &mut store.tasks {
            if let Some(claim) = &task.in_flight {
                if owner_alive(claim, now_ms) { continue; }
            }
            if held_for_sign_in(task, sign_in.as_deref(), own_task(rt, task)) { continue; }
            let from = if task.recurring { task.last_fired_at.unwrap_or(task.created_at) } else { task.created_at };
            let mut job = task.job(from, &project)?;
            job.untrusted = !receipt(&job.state_fingerprint, false, false)?;
            if task.in_flight.is_some() || task.missed_at.is_some() || job.next_fire_at < start
                || (job.untrusted && job.next_fire_at <= now_ms) {
                if task.missed_at.is_none() {
                    task.missed_at = Some(job.next_fire_at);
                    changed = true;
                }
                job.state_fingerprint = task.state_fingerprint(&project)?;
                missed.push(job);
            }
        }
        Ok((missed, changed))
    })
}

pub fn resolve_missed(rt: &Runtime, pending: &Job, approve: bool) -> Result<Option<Job>, String> {
    let instant = Local::now();
    let now = instant.naive_local();
    let now_ms = instant.timestamp_millis();
    if !durable_available(rt)? { return Err("A persistent session is required".into()); }
    let id = &pending.id;
    let _ = started(rt, now)?;
    with_store(&pending.project, false, |store| {
        let Some(index) = store.tasks.iter().position(|task| task.id == *id) else {
            return Ok((None, false));
        };
        let task = &mut store.tasks[index];
        if task.in_flight.as_ref().is_some_and(|claim| owner_alive(claim, now_ms)) { return Ok((None, false)); }
        let job = task.job(task.created_at, &pending.project)?;
        if job.fingerprint != pending.fingerprint || job.state_fingerprint != pending.state_fingerprint {
            return Ok((None, false));
        }
        if task.in_flight.is_none() && task.missed_at.is_none() {
            return Ok((None, false));
        }
        if approve {
            receipt(&job.state_fingerprint, true, false)?;
            task.approved_at = Some(now_ms);
            task.missed_at = None;
            claim(rt, task, now_ms);
            Ok((Some(task.job(task.created_at, &pending.project)?), true))
        } else if task.recurring && now_ms.saturating_sub(task.created_at) <= max_age_ms(task.max_age_ms) {
            task.last_fired_at = Some(now_ms);
            task.in_flight = None;
            task.approved_at = None;
            task.missed_at = None;
            Ok((None, true))
        } else {
            store.tasks.remove(index);
            Ok((None, true))
        }
    })
}

pub fn start_handoff(rt: &Runtime, job: &Job, record: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
    if !durable_available(rt)? || job.project != rt.cron_project {
        return Err("Scheduled task execution context is unavailable".into());
    }
    with_store(&job.project, false, |store| {
        let task = store.tasks.iter_mut().find(|task| task.id == job.id)
            .ok_or_else(|| format!("Scheduled task {} was cancelled", job.id))?;
        if task.fingerprint(&job.project)? != job.fingerprint
            || task.state_fingerprint(&job.project)? != job.state_fingerprint
            || !receipt(&job.state_fingerprint, false, false)? {
            return Err(format!("Scheduled task {} changed or lost authorization", job.id));
        }
        let claim = task.in_flight.as_mut()
            .filter(|claim| claim.session_id == rt.owner_session_id && claim.pid == std::process::id() && !claim.started && claim.transfer.is_none())
            .ok_or_else(|| format!("Scheduled task {} was cancelled or is no longer owned by this session", job.id))?;
        // The row names the task, so a restart replays it only with the
        // task's claim in hand.
        record()?;
        claim.started = true;
        Ok(((), true))
    })
}

pub fn finish_handoff(rt: &Runtime, job: &Job) -> Result<(), String> {
    let id = &job.id;
    with_store(&job.project, false, |store| {
        let index = store.tasks.iter().position(|task| task.id == *id)
            .ok_or_else(|| format!("Scheduled task {id} no longer exists"))?;
        let task = &mut store.tasks[index];
        let claim = task.in_flight.as_ref()
            .filter(|claim| claim.session_id == rt.owner_session_id && claim.pid == std::process::id() && claim.transfer.is_none())
            .ok_or_else(|| format!("Scheduled task {id} is not owned by this session"))?;
        if task.fingerprint(&job.project)? != job.fingerprint
            || !receipt(&task.state_fingerprint(&job.project)?, false, false)? {
            return Err(format!("Scheduled task {} changed during execution", job.id));
        }
        if claim.remove_after_handoff || claim.cancelled {
            store.tasks.remove(index);
        } else {
            task.last_fired_at = Some(claim.claimed_at);
            task.in_flight = None;
            task.approved_at = None;
        }
        Ok(((), true))
    })
}

pub fn abandon_handoff(rt: &Runtime, job: &Job) -> Result<(), String> {
    let id = &job.id;
    with_store(&job.project, false, |store| {
        if let Some(claim) = store.tasks.iter_mut().find(|task| task.id == *id)
            .and_then(|task| task.in_flight.as_mut())
            .filter(|claim| claim.session_id == rt.owner_session_id && claim.pid == std::process::id()) {
            // Releasing also revokes an offer: the token no longer matches
            // anything, so the receiving session cannot take the claim.
            claim.pid = 0;
            claim.transfer = None;
            return Ok(((), true));
        }
        Ok(((), false))
    })
}

pub fn offer_handoff(rt: &Runtime, job: &Job) -> Result<Offer, String> {
    if !job.durable || !durable_available(rt)? || job.project != rt.cron_project {
        return Err("Scheduled task execution context is unavailable".into());
    }
    let now_ms = Local::now().timestamp_millis();
    with_store(&job.project, false, |store| {
        let task = store.tasks.iter_mut().find(|task| task.id == job.id)
            .ok_or_else(|| format!("Scheduled task {} no longer exists", job.id))?;
        if task.fingerprint(&job.project)? != job.fingerprint
            || !receipt(&task.state_fingerprint(&job.project)?, false, false)? {
            return Err(format!("Scheduled task {} changed or lost authorization", job.id));
        }
        let offer = offer_claim(task, &rt.owner_session_id, std::process::id(), &job.fingerprint, &job.project, now_ms)?;
        Ok((offer, true))
    })
}

pub fn accept_handoff(rt: &Runtime, offer: &Offer) -> Result<Job, String> {
    if !durable_available(rt)? {
        return Err(format!("Scheduled task {} needs a persistent session", offer.id));
    }
    if offer.project != rt.cron_project {
        return Err(format!("Scheduled task {} belongs to another project", offer.id));
    }
    let mut attempts = 0;
    loop {
        let result = with_store(&offer.project, false, |store| {
            let Some(task) = store.tasks.iter_mut().find(|task| task.id == offer.id) else {
                return Ok((Err(format!("Scheduled task {} was resolved elsewhere", offer.id)), false));
            };
            if task.fingerprint(&offer.project)? != offer.fingerprint {
                return Ok((Err(format!("Scheduled task {} changed", offer.id)), false));
            }
            if !receipt(&task.state_fingerprint(&offer.project)?, false, false)? {
                return Ok((Err(format!("Scheduled task {} lost its authorization", offer.id)), false));
            }
            if let Err(reason) = accept_claim(task, offer, &rt.owner_session_id, std::process::id()) {
                return Ok((Err(reason), false));
            }
            Ok((Ok(task.job(task.created_at, &offer.project)?), true))
        });
        match result {
            Ok(outcome) => return outcome,
            Err(_) if attempts < 3 => {
                attempts += 1;
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
            Err(error) => return Err(error),
        }
    }
}

pub fn reclaim_resumed(rt: &Runtime, earlier: &[String], task: &str) -> Result<Option<Job>, String> {
    if !durable_available(rt)? { return Ok(None); }
    let project = rt.cron_project.clone();
    let now_ms = Local::now().timestamp_millis();
    let pid = std::process::id();
    let mut sessions: Vec<&str> = earlier.iter().map(String::as_str).collect();
    sessions.push(&rt.owner_session_id);
    with_store(&project, false, |store| {
        let Some(index) = reclaim_candidate(&store.tasks, &sessions, task) else { return Ok((None, false)) };
        let task = &store.tasks[index];
        let Some(claim) = &task.in_flight else { return Ok((None, false)) };
        // A claim released on purpose (pid 0) waits for the missed-task
        // prompt; only one whose owner died with it is taken back.
        if !claim.started
            || claim.pid == 0
            || (claim.pid != pid && pid_alive(claim.pid))
            || claim.transfer.as_ref().is_some_and(|transfer| transfer.deadline > now_ms)
            || !receipt(&task.state_fingerprint(&project)?, false, false)?
        {
            return Ok((None, false));
        }
        let task = &mut store.tasks[index];
        if let Some(claim) = task.in_flight.as_mut() {
            claim.session_id = rt.owner_session_id.clone();
            claim.pid = pid;
            claim.transfer = None;
        }
        task.missed_at = None;
        Ok((Some(task.job(task.created_at, &project)?), true))
    })
}

fn reclaim_candidate(tasks: &[DurableJob], sessions: &[&str], task: &str) -> Option<usize> {
    tasks.iter().position(|candidate| {
        candidate.id == task
            && candidate.in_flight.as_ref().is_some_and(|claim| sessions.contains(&claim.session_id.as_str()))
    })
}

pub fn spawn_print_scheduler(rt: std::sync::Arc<Runtime>) -> Option<tokio::task::JoinHandle<()>> {
    if crate::runtime_env::var_os("CLAUDE_CODE_CONFIG_PROBE").is_some_and(|value| !value.is_empty()) {
        return None;
    }
    let handle = tokio::runtime::Handle::try_current().ok()?;
    emit_held_without_trust(&rt);
    Some(handle.spawn(async move {
        let mut surfaced = std::collections::HashSet::new();
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            if rt.inbound_eof.load(std::sync::atomic::Ordering::SeqCst) {
                break;
            }
            if !scheduling_enabled() {
                continue;
            }
            let now = Local::now().naive_local();
            if persistence_off(&rt).is_some() || !durable_available(&rt).unwrap_or(false) {
                for job in take_session_due(&rt, now) {
                    queue_print_fire(&rt, &job, uuid::Uuid::new_v4().to_string());
                }
                continue;
            }
            surface_missed(&rt, now, &mut surfaced);
            if let Some(text) = other_sign_in_notice(&rt) {
                emit_print_warning(&rt, &text);
            }
            let jobs = take_due(&rt, now).unwrap_or_else(|error| {
                crate::skills::debug_log_line(&format!("[ScheduledTasks] {error}"));
                take_session_due(&rt, now)
            });
            for job in jobs {
                fire_print_job(&rt, job);
            }
        }
    }))
}

pub fn emit_held_without_trust(rt: &Runtime) {
    if !scheduling_enabled() || crate::runtime_env::var_os("CLAUDE_CODE_CONFIG_PROBE").is_some_and(|value| !value.is_empty()) {
        return;
    }
    if let Some(notice) = held_without_trust_notice(rt) {
        emit_print_warning(rt, notice);
    }
}

fn emit_print_warning(rt: &Runtime, text: &str) {
    let _ = crate::output::emit(&json!({
        "type": "system",
        "subtype": "informational",
        "content": text,
        "level": "warning",
        "uuid": uuid::Uuid::new_v4().to_string(),
        "session_id": rt.current_conversation_id().unwrap_or_default(),
    }));
}

fn surface_missed(rt: &Runtime, now: NaiveDateTime, surfaced: &mut std::collections::HashSet<String>) {
    let Ok(missed) = missed(rt, now) else { return };
    let mut shown = Vec::new();
    for job in missed.into_iter().filter(|job| !job.recurring && !job.untrusted && surfaced.insert(job.id.clone())) {
        match resolve_missed(rt, &job, false) {
            Ok(_) => shown.push(job),
            Err(error) => crate::skills::debug_log_line(&format!("[ScheduledTasks] could not surface missed task {}: {error}", job.id)),
        }
    }
    if !shown.is_empty() {
        queue_print_prompt(rt, &missed_task_notification(&shown), uuid::Uuid::new_v4().to_string());
    }
}

fn missed_task_notification(jobs: &[Job]) -> String {
    let many = jobs.len() > 1;
    let head = format!(
        "The following one-shot scheduled task{} missed while Claude was not running. {} already been removed from .claude/scheduled_tasks.json.\n\nDo NOT execute {} yet. First use the AskUserQuestion tool to ask whether to run {} now. Only execute if the user confirms.",
        if many { "s were" } else { " was" },
        if many { "They have" } else { "It has" },
        if many { "these prompts" } else { "this prompt" },
        if many { "each one" } else { "it" },
    );
    let rows: Vec<String> = jobs
        .iter()
        .map(|job| format!("[{}, created {}]\n{}", describe(&job.cron), job.created.format("%-m/%-d/%Y, %-I:%M:%S\u{202f}%p"), fenced(&job.prompt)))
        .collect();
    format!("{head}\n\n{}", rows.join("\n\n"))
}

fn fenced(prompt: &str) -> String {
    let longest = prompt.split(|ch| ch != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat((longest + 1).max(3));
    format!("{fence} {prompt} {fence}")
}

static PRINT_FIRES: LazyLock<Mutex<HashMap<String, Job>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn fire_print_job(rt: &Runtime, job: Job) {
    let queue_uuid = uuid::Uuid::new_v4().to_string();
    if job.durable {
        if let Err(error) = start_handoff(rt, &job, || Ok(())) {
            let _ = abandon_handoff(rt, &job);
            crate::skills::debug_log_line(&format!("[ScheduledTasks] could not start task {}: {error}", job.id));
            return;
        }
        PRINT_FIRES.lock().unwrap_or_else(|error| error.into_inner()).insert(queue_uuid.clone(), job.clone());
    }
    queue_print_fire(rt, &job, queue_uuid);
}

pub fn settle_print_fires<'a>(rt: &Runtime, queued: impl IntoIterator<Item = &'a str>, completed: bool) {
    let jobs: Vec<Job> = {
        let mut fires = PRINT_FIRES.lock().unwrap_or_else(|error| error.into_inner());
        if fires.is_empty() {
            return;
        }
        queued.into_iter().filter_map(|uuid| fires.remove(uuid)).collect()
    };
    for job in jobs {
        let result = if completed { finish_handoff(rt, &job) } else { abandon_handoff(rt, &job) };
        if let Err(error) = result {
            let _ = abandon_handoff(rt, &job);
            crate::skills::debug_log_line(&format!("[ScheduledTasks] could not complete task {}: {error}", job.id));
        }
    }
}

pub fn release_print_fires(rt: &Runtime) {
    let jobs: Vec<Job> = PRINT_FIRES.lock().unwrap_or_else(|error| error.into_inner()).drain().map(|(_, job)| job).collect();
    for job in jobs {
        let _ = abandon_handoff(rt, &job);
    }
}

fn queue_print_fire(rt: &Runtime, job: &Job, queue_uuid: String) {
    crate::sdk_control::session::lifecycle::register_wakeup(
        &queue_uuid,
        crate::sdk_control::session::lifecycle::Wakeup {
            source: "schedule_wakeup",
            scheduled_for: None,
            text: crate::autonomous_loop::wakeup_text(&job.prompt),
            skills_before: 0,
        },
    );
    queue_print_prompt(rt, &job.prompt, queue_uuid);
}

fn queue_print_prompt(rt: &Runtime, text: &str, queue_uuid: String) {
    let model = rt.model.lock().unwrap_or_else(|error| error.into_inner()).clone();
    let prompt = crate::autonomous_loop::resolve_fire(text, &rt.cron_project, &model);
    if let Ok(mut guard) = rt.session.lock() {
        if let Some(session) = guard.as_mut() {
            session.record_enqueue(&prompt);
        }
    }
    let queued = crate::transcript::Queued {
        content: crate::transcript::InputContent::Text(prompt),
        uuid: queue_uuid,
        delivery: uuid::Uuid::new_v4().to_string(),
        arrived: crate::transcript::now_iso(),
        origin: crate::transcript::QueuedOrigin::Scheduled,
        priority: crate::transcript::QueuePriority::Later,
    };
    if let Ok(mut queue) = rt.inbound.lock() {
        queue.push_back(queued);
    }
    rt.inbound_notify.notify_waiters();
}

pub fn take_due(rt: &Runtime, now: NaiveDateTime) -> Result<Vec<Job>, String> {
    let start = started(rt, now)?;
    let now_ms = Local::now().timestamp_millis();
    let project = rt.cron_project.clone();
    let mut fired = if durable_available(rt)? { with_store(&project, false, |store| {
        let mut fired = Vec::new();
        let sign_in = sign_in(rt);
        for task in store.tasks.iter_mut() {
            if task.in_flight.is_some() || task.missed_at.is_some() { continue; }
            if held_for_sign_in(task, sign_in.as_deref(), own_task(rt, task)) { continue; }
            let from = if task.recurring { task.last_fired_at.unwrap_or(task.created_at) } else { task.created_at };
            let job = task.job(from, &project)?;
            if !receipt(&job.state_fingerprint, false, false)? { continue; }
            if job.next_fire_at > now_ms || job.next_fire_at < start { continue; }
            claim(rt, task, now_ms);
            crate::skills::debug_log_line(&format!("[ScheduledTasks] firing {}{}", job.id, if job.recurring { " (recurring)" } else { "" }));
            fired.push(task.job(from, &project)?);
        }
        let changed = !fired.is_empty();
        Ok((fired, changed))
    })? } else { Vec::new() };
    fired.extend(take_session_due(rt, now));
    Ok(fired)
}

pub fn take_session_due(rt: &Runtime, now: NaiveDateTime) -> Vec<Job> {
    let mut jobs = rt.crons.lock().unwrap();
    let before = jobs.len();
    let fired = take_session_jobs(&mut jobs, now);
    if jobs.len() != before {
        crate::bg_rv::in_flight_changed();
    }
    fired
}

fn iso_utc(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms).map_or_else(String::new, |time| time.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
}

fn log_fire(job: &Job, expired: bool, now: NaiveDateTime) {
    crate::skills::debug_log_line(&format!("[ScheduledTasks] firing {}{}", job.id, if job.recurring { " (recurring)" } else { "" }));
    if job.recurring && expired {
        let hours = (now - job.created).num_milliseconds() / 3_600_000;
        crate::skills::debug_log_line(&format!("[ScheduledTasks] recurring task {} aged out ({hours}h since creation), deleting after final fire", job.id));
    }
}

fn take_session_jobs(jobs: &mut Vec<Job>, now: NaiveDateTime) -> Vec<Job> {
    let mut session_fired = Vec::new();
    let mut kept = Vec::new();
    for mut job in jobs.drain(..) {
        if job.next_run > now {
            kept.push(job);
            continue;
        }
        let expired = now - job.created > Duration::days(EXPIRY_DAYS);
        log_fire(&job, expired, now);
        if job.recurring && !expired {
            if let Some(fields) = parse_cron(&job.cron) {
                if let Some(next) = next_fire(&job.id, &job.cron, &fields, now, true) {
                    job.next_run = next;
                    kept.push(job.clone());
                }
            }
        }
        session_fired.push(job);
    }
    *jobs = kept;
    session_fired
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authorization_covers_task_contents_and_scheduler_state() {
        let mut task = DurableJob {
            id: "12345678".into(), cron: "* * * * *".into(), prompt: "original".into(),
            created_at: 1_700_000_000_000, recurring: true, last_fired_at: None,
            created_by_session_id: None, created_by_pid: None, created_in_project: None, max_age_ms: None, created_under_sign_in: None,
            approved_at: None, in_flight: None, missed_at: None, extra: serde_json::Map::new(),
        };
        let project = std::env::temp_dir();
        let original = task.state_fingerprint(&project).unwrap();
        task.prompt = "changed".into();
        assert_ne!(original, task.state_fingerprint(&project).unwrap());
        task.prompt = "original".into();
        task.last_fired_at = Some(1_700_000_060_000);
        assert_ne!(original, task.state_fingerprint(&project).unwrap());
    }

    #[test]
    fn session_jobs_continue_independently_of_durable_availability() {
        let now = Local::now().naive_local();
        let make_job = |id: &str, next_run| Job {
            id: id.into(), cron: "* * * * *".into(), prompt: id.into(),
            recurring: false, next_run, next_fire_at: 0, created: now,
            durable: false, project: std::env::temp_dir(),
            fingerprint: String::new(), state_fingerprint: String::new(), untrusted: false,
        };
        let mut jobs = vec![
            make_job("00000001", now - Duration::minutes(1)),
            make_job("00000002", now + Duration::minutes(1)),
        ];
        let fired = take_session_jobs(&mut jobs, now);
        assert_eq!(fired.len(), 1);
        assert_eq!(fired[0].id, "00000001");
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].id, "00000002");
    }

    // A configuration folder made under a umask of 002 (0775, as the
    // reference leaves it) takes receipts and keeps its mode; the receipts'
    // own folder is 0700, and a link in its place is refused.
    #[cfg(unix)]
    #[test]
    fn receipts_take_a_group_writable_configuration_folder() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("cron-umask-{}", uuid::Uuid::new_v4()));
        let config = root.join(".claude");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o775)).unwrap();
        let receipt = "c".repeat(64);
        assert!(receipt_in(&config, &receipt, true, false).unwrap());
        assert!(receipt_in(&config, &receipt, false, false).unwrap());
        let mode = |path: &Path| std::fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&config), 0o775);
        assert_eq!(mode(&config.join("cron-authorizations")), 0o700);
        std::fs::remove_dir_all(config.join("cron-authorizations")).unwrap();
        std::fs::create_dir(root.join("elsewhere")).unwrap();
        std::os::unix::fs::symlink(root.join("elsewhere"), config.join("cron-authorizations")).unwrap();
        assert!(receipt_in(&config, &receipt, true, false).is_err());
        assert_eq!(std::fs::read_dir(root.join("elsewhere")).unwrap().count(), 0);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn receipt_journal_recovers_before_and_after_store_commit() {
        let dir = std::env::temp_dir().join(format!("cron-journal-{}", uuid::Uuid::new_v4()));
        let private = receipt_directory(&dir).unwrap();
        let name = std::ffi::CStr::from_bytes_with_nul(b"test-journal\0").unwrap();
        let old = "a".repeat(64);
        let new = "b".repeat(64);
        let before = Some((1, 1, b"before".to_vec()));
        let after = Some((1, 2, b"after".to_vec()));
        let make_journal = || ReceiptJournal {
            before: store_digest(&before), after: store_digest(&after).unwrap(),
            rotations: vec![ReceiptRotation { old: old.clone(), new: Some(new.clone()), new_existed: false }],
        };
        receipt_in(&dir, &old, true, false).unwrap();
        write_receipt_journal(&private, name, &make_journal()).unwrap();
        receipt_in(&dir, &old, false, true).unwrap();
        receipt_in(&dir, &new, true, false).unwrap();
        recover_receipt_journal(&private, name, &dir, &before).unwrap();
        assert!(receipt_in(&dir, &old, false, false).unwrap());
        assert!(!receipt_in(&dir, &new, false, false).unwrap());
        write_receipt_journal(&private, name, &make_journal()).unwrap();
        receipt_in(&dir, &old, false, true).unwrap();
        recover_receipt_journal(&private, name, &dir, &after).unwrap();
        assert!(!receipt_in(&dir, &old, false, false).unwrap());
        assert!(receipt_in(&dir, &new, false, false).unwrap());
        write_receipt_journal(&private, name, &make_journal()).unwrap();
        let divergent = Some((1, 3, b"external".to_vec()));
        assert!(recover_receipt_journal(&private, name, &dir, &divergent).is_err());
        assert!(receipt_in(&dir, &new, false, false).unwrap());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn transient_lock_creation_errors_are_retried_but_persistent_errors_fail() {
        let directory = std::fs::File::open(std::env::temp_dir()).unwrap();
        let mut calls = 0;
        let value = retry_lock_creation(&directory, || {
            calls += 1;
            if calls == 1 { Err(std::io::ErrorKind::NotFound.into()) } else { Ok(7) }
        }).unwrap();
        assert_eq!(value, 7);
        assert_eq!(calls, 2);
        let mut calls = 0;
        let error = retry_lock_creation::<()>(&directory, || {
            calls += 1;
            Err(std::io::ErrorKind::NotFound.into())
        }).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        assert_eq!(calls, 8);
    }

    #[test]
    fn malformed_unicode_id_does_not_panic() {
        assert_eq!(fraction("aaaaaaaé"), 0.0);
    }

    #[test]
    fn a_durable_task_survives_the_exit_stop() {
        let at = chrono::NaiveDate::from_ymd_opt(2026, 12, 9).unwrap().and_hms_opt(12, 0, 0).unwrap();
        let job = |id: &str, durable: bool| Job {
            id: id.into(), cron: "*/5 * * * *".into(), prompt: format!("check {id}"), recurring: true,
            next_run: at, next_fire_at: 0, created: at, durable, project: PathBuf::from("/p"),
            state_fingerprint: String::new(), fingerprint: String::new(), untrusted: false,
        };
        let (ended, notices) = session_tasks_to_end(&[job("aaaaaaaa", false), job("bbbbbbbb", true)]);
        assert_eq!(ended, vec!["aaaaaaaa".to_string()]);
        assert_eq!(notices, vec![crate::scheduled_firing::stopped_scheduled_task("check aaaaaaaa")]);
    }

    #[test]
    fn restarted_scheduler_runs_a_carried_job_once_even_if_also_present_in_history() {
        let now = Local::now().naive_local();
        let job = Job {
            id: "12345678".into(), cron: "* * * * *".into(), prompt: "check".into(),
            recurring: false, next_run: now, next_fire_at: epoch_ms(now), created: now - Duration::minutes(1),
            durable: false, project: std::env::temp_dir(), fingerprint: String::new(),
            state_fingerprint: String::new(), untrusted: false,
        };
        let rt = Runtime::for_test(&std::env::temp_dir());
        assert_eq!(restore_jobs(&rt, None, vec![job.clone(), job]), 1);
        assert!(armed(&rt));
        assert_eq!(take_session_due(&rt, now)[0].prompt, "check");
        assert!(take_session_due(&rt, now).is_empty());
    }

    #[test]
    fn resume_brings_back_only_live_session_tasks() {
        let now_ms = chrono::DateTime::parse_from_rfc3339("2026-12-09T12:00:00Z").unwrap().timestamp_millis();
        let call = |id: &str, at: &str| json!({"type": "assistant", "timestamp": at, "message": {"content": [
            {"type": "tool_use", "id": format!("tu-{id}"), "name": "CronCreate", "input": {"cron": "*/5 * * * *", "prompt": format!("check {id}")}}]}});
        let result = |id: &str, extra: Value| {
            let mut result = json!({"id": id, "recurring": true, "durable": false, "maxAgeMs": 30 * 86_400_000_i64});
            result.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": format!("tu-{id}")}]}, "toolUseResult": result})
        };
        let records = vec![
            call("aaaaaaaa", "2026-12-09T11:00:00Z"), result("aaaaaaaa", json!({})),
            call("bbbbbbbb", "2026-12-09T11:00:00Z"), result("bbbbbbbb", json!({"durable": true})),
            call("cccccccc", "2026-12-09T11:00:00Z"), result("cccccccc", json!({})),
            json!({"type": "assistant", "timestamp": "2026-12-09T11:10:00Z", "message": {"content": [{"type": "tool_use", "id": "tu-del", "name": "CronDelete", "input": {"id": "cccccccc"}}]}}),
            call("dddddddd", "2026-12-09T11:00:00Z"), result("dddddddd", json!({})),
            json!({"type": "attachment", "attachment": {"type": "session_cron_carry", "tasks": [], "ended": ["dddddddd"]}}),
            call("eeeeeeee", "2026-11-01T11:00:00Z"), result("eeeeeeee", json!({"maxAgeMs": 7 * 86_400_000_i64})),
        ];
        let back = resumable_session_tasks(&records, now_ms);
        assert_eq!(back.iter().map(|task| task.id.as_str()).collect::<Vec<_>>(), vec!["aaaaaaaa"]);
        assert_eq!(back[0].prompt, "check aaaaaaaa");
        assert!(back[0].recurring);
    }

    #[test]
    fn saved_tasks_without_a_recorded_age_keep_seven_days() {
        assert_eq!(max_age_ms(None), 7 * 86_400_000);
        assert_eq!(max_age_ms(Some(30 * 86_400_000)), 30 * 86_400_000);
        assert_eq!(max_age_ms(Some(90 * 86_400_000)), 30 * 86_400_000);
        assert_eq!(max_age_ms(Some(0)), 30 * 86_400_000);
    }

    #[test]
    fn saved_tasks_run_only_under_the_sign_in_that_made_them() {
        let task = |stamp: Option<String>, session: Option<&str>| DurableJob {
            id: "12345678".into(), cron: "* * * * *".into(), prompt: "p".into(),
            created_at: 0, recurring: true, last_fired_at: None,
            created_by_session_id: session.map(str::to_string), created_by_pid: None, created_in_project: None, max_age_ms: None,
            created_under_sign_in: stamp,
            approved_at: None, in_flight: None, missed_at: None, extra: serde_json::Map::new(),
        };
        let ours = sign_in_stamp("org-a", "salt");
        assert!(ours.starts_with("salt:"));
        assert!(!held_for_sign_in(&task(Some(ours.clone()), Some("s")), Some("org-a"), false));
        assert!(held_for_sign_in(&task(Some(ours.clone()), Some("s")), Some("org-b"), false));
        assert!(held_for_sign_in(&task(Some(ours), Some("s")), None, true));
        assert_eq!(sign_in_stamp(NO_SIGN_IN, "salt"), NO_SIGN_IN);
        assert!(!held_for_sign_in(&task(Some(NO_SIGN_IN.into()), Some("s")), Some(NO_SIGN_IN), false));
        assert!(held_for_sign_in(&task(Some(NO_SIGN_IN.into()), Some("s")), Some("org-a"), false));
        assert!(held_for_sign_in(&task(None, Some("s")), Some("org-a"), false));
        assert!(!held_for_sign_in(&task(None, Some("s")), Some("org-a"), true));
        assert!(!held_for_sign_in(&task(None, None), Some("org-a"), false));
        assert!(!held_for_sign_in(&task(None, Some("s")), Some(NO_SIGN_IN), false));
        let mut permanent = task(None, Some("s"));
        permanent.extra.insert("permanent".into(), json!(true));
        assert!(!held_for_sign_in(&permanent, Some("org-a"), false));
    }

    #[test]
    fn the_sign_in_notice_splits_tasks_by_whether_they_name_an_organization() {
        assert_eq!(
            other_sign_in_text(&[Some("salt:abc")]),
            "Skipped 1 scheduled task in .claude/scheduled_tasks.json. Another organization may have created it. To run it, close this session and start Claude Code here signed in to the organization that created it. To remove a skipped task, ask Claude to list scheduled tasks and cancel it.",
        );
        assert_eq!(
            other_sign_in_text(&[None, Some(NO_SIGN_IN)]),
            "Skipped 2 scheduled tasks in .claude/scheduled_tasks.json. They name no organization. An older version or a sign-in without one saved them. To run them, close this session, then start Claude Code here with --resume on the session that created them, signed in the same way as that session. Or schedule them again. To remove a skipped task, ask Claude to list scheduled tasks and cancel it.",
        );
    }

    #[cfg(unix)]
    #[test]
    fn durable_updates_serialize_concurrent_writers_and_keep_unknown_fields() {
        let dir = std::env::temp_dir().join(format!("cron-store-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join(".claude")).unwrap();
        std::fs::write(dir.join(".claude/scheduled_tasks.json"), br#"{"tasks":[],"future":"kept"}"#).unwrap();
        let mut threads = Vec::new();
        for i in 0..24 {
            let dir = dir.clone();
            threads.push(std::thread::spawn(move || {
                with_store_in(&dir, true, &dir.join("config"), |store| {
                    store.tasks.push(DurableJob {
                        id: format!("{i:08x}"), cron: "* * * * *".into(), prompt: format!("task {i}"),
                        created_at: 1_700_000_000_000, recurring: true, last_fired_at: None,
                        created_by_session_id: None, created_by_pid: None, created_in_project: None, max_age_ms: None, created_under_sign_in: None,
                        approved_at: None, in_flight: None, missed_at: None, extra: serde_json::Map::new(),
                    });
                    Ok(((), true))
                }).unwrap();
            }));
        }
        for thread in threads { thread.join().unwrap(); }
        let file: Value = serde_json::from_slice(&std::fs::read(dir.join(".claude/scheduled_tasks.json")).unwrap()).unwrap();
        assert_eq!(file["tasks"].as_array().unwrap().len(), 24);
        assert_eq!(file["future"], "kept");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn external_update_is_not_overwritten() {
        let dir = std::env::temp_dir().join(format!("cron-store-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join(".claude")).unwrap();
        let path = dir.join(".claude/scheduled_tasks.json");
        std::fs::write(&path, br#"{"tasks":[]}"#).unwrap();
        let result = with_store_in(&dir, true, &dir.join("config"), |_| {
            std::fs::write(&path, br#"{"tasks":[],"external":true}"#).unwrap();
            Ok(((), true))
        });
        assert!(result.unwrap_err().contains("changed concurrently"));
        assert_eq!(std::fs::read(&path).unwrap(), br#"{"tasks":[],"external":true}"#);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_store_directory_is_rejected() {
        let dir = std::env::temp_dir().join(format!("cron-store-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("outside")).unwrap();
        crate::platform::symlink(dir.join("outside"), dir.join(".claude")).unwrap();
        assert!(with_store_in(&dir, true, &dir.join("config"), |_| Ok(((), true))).is_err());
        assert!(!dir.join("outside/scheduled_tasks.json").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn corrupt_store_is_not_overwritten() {
        let dir = std::env::temp_dir().join(format!("cron-store-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join(".claude")).unwrap();
        let path = dir.join(".claude/scheduled_tasks.json");
        std::fs::write(&path, b"{bad").unwrap();
        assert!(with_store_in(&dir, true, &dir.join("config"), |_| Ok(((), true))).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"{bad");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn descriptions_match_the_reference() {
        assert_eq!(describe("0 9 * * *"), "Every day at 9:00 AM");
        assert_eq!(describe("15 3 * * *"), "Every day at 3:15 AM");
        assert_eq!(describe("0 9 * * 1-5"), "Weekdays at 9:00 AM");
        assert_eq!(describe("0 9 * * 1"), "Every Monday at 9:00 AM");
        assert_eq!(describe("*/15 * * * *"), "Every 15 minutes");
        assert_eq!(describe("*/1 * * * *"), "Every minute");
        assert_eq!(describe("* * * * *"), "Every minute");
        assert_eq!(describe("0 * * * *"), "Every hour");
        assert_eq!(describe("7 * * * *"), "Every hour at :07");
        assert_eq!(describe("0 0 1 * *"), "0 0 1 * *");
        assert_eq!(describe("30 14 28 2 *"), "30 14 28 2 *");
        assert_eq!(describe("0 9 * * 6,0"), "0 9 * * 6,0");
    }

    #[test]
    fn resuming_in_the_jitter_window_keeps_the_imminent_run() {
        let created = Local.with_ymd_and_hms(2026, 10, 23, 9, 0, 0).unwrap().naive_local();
        let task = ResumedTask { id: "80000000".into(), cron: "* * * * *".into(), prompt: "check".into(), created_ms: epoch_ms(created), recurring: true };
        let fields = parse_cron(&task.cron).unwrap();
        let slot = created + Duration::hours(1);
        assert_eq!(resumed_fire(&task, &fields, created, slot + Duration::seconds(2)), Some(slot + Duration::seconds(15)));
        assert_eq!(resumed_fire(&task, &fields, created, slot + Duration::seconds(20)), Some(slot + Duration::seconds(75)));
    }

    #[test]
    fn uneven_minute_steps_do_not_get_a_cache_fire_before_minute_55() {
        let from = Local.with_ymd_and_hms(2026, 10, 23, 10, 45, 0).unwrap().naive_local();
        for cron in ["*/11 * * * *", "*/55 * * * *"] {
            let fields = parse_cron(cron).unwrap();
            assert_eq!(next_fire_with("00000000", cron, &fields, from, true, &CRON_DEFAULTS), Some(from + Duration::minutes(10)));
        }
    }

    #[test]
    fn pending_jittered_occurrence_survives_startup_after_nominal_minute() {
        let fields = parse_cron("* * * * *").unwrap();
        let created = Local.with_ymd_and_hms(2026, 10, 23, 10, 0, 0).unwrap().naive_local();
        let startup = Local.with_ymd_and_hms(2026, 10, 23, 10, 1, 5).unwrap().naive_local();
        let fire = next_fire("80000000", "* * * * *", &fields, created, true).unwrap();
        assert_eq!(fire, Local.with_ymd_and_hms(2026, 10, 23, 10, 1, 15).unwrap().naive_local());
        assert!(fire > startup);
    }

    #[test]
    fn a_five_minute_step_fires_fifteen_seconds_early_to_keep_the_prompt_cache_warm() {
        let fields = parse_cron("*/5 * * * *").unwrap();
        let last = Local.with_ymd_and_hms(2026, 10, 23, 10, 0, 0).unwrap().naive_local();
        let fire = next_fire_with("ffffffff", "*/5 * * * *", &fields, last, true, &CRON_DEFAULTS).unwrap();
        assert_eq!(fire, last + Duration::seconds(285), "4 min 45 s after the last run, with no jitter");
        let off = CronConfig { cache_lead_ms: 0, ..CRON_DEFAULTS };
        let jittered = next_fire_with("80000000", "*/5 * * * *", &fields, last, true, &off).unwrap();
        assert_eq!(jittered, Local.with_ymd_and_hms(2026, 10, 23, 10, 6, 15).unwrap().naive_local());
        let ten = parse_cron("*/10 * * * *").unwrap();
        let later = next_fire_with("00000000", "*/10 * * * *", &ten, last, true, &CRON_DEFAULTS).unwrap();
        assert_eq!(later, Local.with_ymd_and_hms(2026, 10, 23, 10, 10, 0).unwrap().naive_local(), "a step past the cache's life gets no lead");
        assert_eq!(minute_step_cron("*/5 * * * *"), Some(300_000));
        assert_eq!(minute_step_cron("0,5 * * * *"), None);
        assert_eq!(minute_step_cron("*/5 9 * * *"), None);
    }

    #[test]
    fn the_served_cron_config_applies_only_when_it_parses_as_a_whole() {
        assert_eq!(parse_cron_config(None), CRON_DEFAULTS);
        let served = json!({"recurringFrac": 0.25, "recurringCapMs": 60_000, "oneShotMaxMs": 30_000, "oneShotFloorMs": 1_000, "oneShotMinuteMod": 15, "cacheLeadMs": 20_000});
        assert_eq!(
            parse_cron_config(Some(&served)),
            CronConfig {
                recurring_frac: 0.25,
                recurring_cap_ms: 60_000.0,
                one_shot_max_ms: 30_000.0,
                one_shot_floor_ms: 1_000.0,
                one_shot_minute_mod: 15,
                recurring_max_age_ms: 2_592_000_000,
                cache_lead_ms: 20_000,
            }
        );
        for broken in [
            json!({"recurringFrac": 0.25, "recurringCapMs": 60_000, "oneShotMaxMs": 30_000, "oneShotFloorMs": 40_000, "oneShotMinuteMod": 15}),
            json!({"recurringFrac": 0.25, "recurringCapMs": 60_000.5, "oneShotMaxMs": 30_000, "oneShotFloorMs": 0, "oneShotMinuteMod": 15}),
            json!({"recurringFrac": 0.25, "recurringCapMs": 60_000, "oneShotMaxMs": 30_000, "oneShotFloorMs": 0, "oneShotMinuteMod": 15, "cacheLeadMs": 70_000}),
            json!({"recurringCapMs": 60_000, "oneShotMaxMs": 30_000, "oneShotFloorMs": 0, "oneShotMinuteMod": 15}),
        ] {
            assert_eq!(parse_cron_config(Some(&broken)), CRON_DEFAULTS, "{broken}");
        }
    }

    #[test]
    fn next_run_handles_weekday_and_daily() {
        let f = parse_cron("0 9 * * 1").unwrap();
        let from = Local.with_ymd_and_hms(2026, 10, 23, 21, 0, 0).unwrap().naive_local();
        let next = next_run(&f, from).unwrap();
        assert_eq!(next, Local.with_ymd_and_hms(2026, 10, 26, 9, 0, 0).unwrap().naive_local());
    }

    fn started_claim(session: &str, pid: u32) -> DurableJob {
        DurableJob {
            id: "12345678".into(), cron: "* * * * *".into(), prompt: "scheduled".into(),
            created_at: 1_700_000_000_000, recurring: false, last_fired_at: None,
            created_by_session_id: None, created_by_pid: None, created_in_project: None, max_age_ms: None, created_under_sign_in: None, approved_at: None,
            in_flight: Some(InFlight {
                session_id: session.into(), pid, claimed_at: 1_700_000_060_000, heartbeat_at: None, remove_after_handoff: true,
                started: true, cancelled: false, transfer: None, extra: serde_json::Map::new(),
            }),
            missed_at: None, extra: serde_json::Map::new(),
        }
    }

    #[test]
    fn offered_claim_moves_only_to_the_holder_of_its_token() {
        let project = std::env::temp_dir();
        let me = std::process::id();
        let mut task = started_claim("source", me);
        let before = task.state_fingerprint(&project).unwrap();
        let offer = offer_claim(&mut task, "source", me, "fp", &project, 1_000).unwrap();
        assert_ne!(before, task.state_fingerprint(&project).unwrap());
        assert_eq!(serde_json::to_value(&task).unwrap()["inFlight"]["transfer"]["token"], offer.token.as_str());
        assert_eq!(task.in_flight.as_ref().unwrap().pid, me);
        assert!(offer_claim(&mut task, "source", me, "fp", &project, 1_000).is_err());
        assert!(offer_claim(&mut started_claim("other", me), "source", me, "fp", &project, 1_000).is_err());

        task.in_flight.as_mut().unwrap().pid = 0;
        assert!(owner_alive(task.in_flight.as_ref().unwrap(), offer.deadline - 1));
        assert!(!owner_alive(task.in_flight.as_ref().unwrap(), offer.deadline));

        let forged = Offer { token: "other".into(), ..offer.clone() };
        assert!(accept_claim(&mut task, &forged, "worker", me).is_err());
        task.missed_at = Some(1_700_000_060_000);
        accept_claim(&mut task, &offer, "worker", me).unwrap();
        let claim = task.in_flight.as_ref().unwrap();
        assert_eq!(claim.session_id, "worker");
        assert_eq!(claim.pid, me);
        assert!(claim.started && claim.remove_after_handoff && !claim.cancelled);
        assert_eq!(claim.claimed_at, 1_700_000_060_000);
        assert!(claim.transfer.is_none() && task.missed_at.is_none());

        task.in_flight.as_mut().unwrap().pid = 0;
        assert!(accept_claim(&mut task, &offer, "worker", me).is_err());
        task.in_flight.as_mut().unwrap().pid = u32::MAX;
        accept_claim(&mut task, &offer, "worker", me).unwrap();
        let claim = task.in_flight.as_mut().unwrap();
        claim.session_id = "elsewhere".into();
        claim.claimed_at += 1;
        claim.pid = 0;
        assert!(accept_claim(&mut task, &offer, "worker", me).is_err());
        task.in_flight = None;
        assert!(accept_claim(&mut task, &offer, "worker", me).is_err());
    }

    #[test]
    fn a_resumed_turn_takes_back_only_the_claim_of_the_task_it_names() {
        let task = |id: &str, session: &str| {
            let mut task = started_claim(session, u32::MAX);
            task.id = id.to_string();
            task
        };
        let job = ["F1", "F2"];
        let mut tasks = [task("0000000a", "F1"), task("0000000b", "F2"), task("0000000c", "elsewhere")];
        assert_eq!(reclaim_candidate(&tasks, &job, "0000000b"), Some(1));
        assert_eq!(reclaim_candidate(&tasks, &job, "0000000c"), None);
        assert_eq!(reclaim_candidate(&tasks, &job, "0000000d"), None);
        tasks[0].in_flight = None;
        assert_eq!(reclaim_candidate(&tasks, &job, "0000000a"), None);
    }

    #[test]
    fn hung_pid_claim_expires_after_lease_unless_heartbeated() {
        let me = std::process::id();
        let mut task = started_claim("source", me);
        let claim = task.in_flight.as_mut().unwrap();
        assert!(owner_alive(claim, claim.claimed_at + CLAIM_LEASE_MS - 1));
        assert!(!owner_alive(claim, claim.claimed_at + CLAIM_LEASE_MS));
        claim.heartbeat_at = Some(claim.claimed_at + CLAIM_LEASE_MS - 1_000);
        assert!(owner_alive(claim, claim.claimed_at + CLAIM_LEASE_MS + 5_000));
    }

    #[test]
    fn a_print_session_tells_the_model_of_missed_one_shots() {
        let job = |id: &str, cron: &str, prompt: &str| Job {
            id: id.into(),
            cron: cron.into(),
            prompt: prompt.into(),
            recurring: false,
            next_run: NaiveDateTime::parse_from_str("2026-12-09 09:00:00", "%Y-%m-%d %H:%M:%S").unwrap(),
            next_fire_at: 0,
            created: NaiveDateTime::parse_from_str("2026-12-08 15:04:05", "%Y-%m-%d %H:%M:%S").unwrap(),
            durable: true,
            project: PathBuf::from("/project"),
            state_fingerprint: String::new(),
            fingerprint: String::new(),
            untrusted: false,
        };
        assert_eq!(
            missed_task_notification(&[job("a1", "0 9 * * *", "check the build")]),
            "The following one-shot scheduled task was missed while Claude was not running. It has already been removed from .claude/scheduled_tasks.json.\n\nDo NOT execute this prompt yet. First use the AskUserQuestion tool to ask whether to run it now. Only execute if the user confirms.\n\n[Every day at 9:00 AM, created 12/8/2026, 3:04:05\u{202f}PM]\n``` check the build ```",
        );
        let both = missed_task_notification(&[job("a1", "0 9 * * *", "one"), job("b2", "*/15 * * * *", "run ```x```")]);
        assert!(both.starts_with("The following one-shot scheduled tasks were missed while Claude was not running. They have already been removed"), "{both}");
        assert!(both.contains("Do NOT execute these prompts yet. First use the AskUserQuestion tool to ask whether to run each one now."), "{both}");
        assert!(both.ends_with("``` one ```\n\n[Every 15 minutes, created 12/8/2026, 3:04:05\u{202f}PM]\n```` run ```x``` ````"), "{both}");
    }
}
