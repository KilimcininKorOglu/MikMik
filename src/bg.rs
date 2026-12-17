use anyhow::{Context, Result};
use serde_json::{json, Map, Value};
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use uuid::Uuid;

fn job_dir(id: &str) -> PathBuf {
    crate::config::config_dir().join("jobs").join(id)
}

fn state_path(id: &str) -> PathBuf {
    job_dir(id).join("state.json")
}

fn timeline_path(id: &str) -> PathBuf {
    job_dir(id).join("timeline.jsonl")
}

fn read_state(id: &str) -> Option<Map<String, Value>> {
    if id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_') {
        return None;
    }
    read_record(&state_path(id))
}

const LIFECYCLE_KEYS: [&str; 7] = ["workerPid", "workerIdentity", "workerAlive", "workerLost", "workerExited", "openedSessionId", "stopRequested"];

fn lifecycle_path(record: &Path) -> Option<PathBuf> {
    let dir = record.parent()?;
    let jobs = dir.parent()?;
    if jobs.file_name()? != "jobs" {
        return None;
    }
    Some(jobs.parent()?.join("daemon").join("lifecycle").join(format!("{}.json", dir.file_name()?.to_str()?)))
}

fn lifecycle_owner(record: &Path, state: &Map<String, Value>) -> Option<Value> {
    let (device, inode) = crate::platform::path_identity(record.parent()?).ok()?;
    Some(json!({"device": device, "inode": inode, "createdAt": state.get("createdAt"),
        "resumeSessionId": state.get("resumeSessionId")}))
}

fn read_record(path: &Path) -> Option<Map<String, Value>> {
    let text = std::fs::read_to_string(path).ok()?;
    let Value::Object(mut state) = serde_json::from_str::<Value>(&text).ok()? else { return None };
    merge_lifecycle(path, &mut state);
    Some(state)
}

fn merge_lifecycle(path: &Path, state: &mut Map<String, Value>) {
    let Some(side) = lifecycle_path(path) else { return };
    let sidecar = std::fs::read_to_string(&side).ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| value.as_object().cloned());
    let owner = lifecycle_owner(path, state);
    if let Some(sidecar) = sidecar.filter(|sidecar| sidecar.get("for").is_some() && sidecar.get("for") == owner.as_ref()) {
        for key in LIFECYCLE_KEYS {
            if let Some(value) = sidecar.get(key) {
                state.insert(key.to_string(), value.clone());
            }
        }
    }
}

fn write_record(path: &Path, state: &Map<String, Value>) -> std::io::Result<()> {
    let Some(side) = lifecycle_path(path) else { return write_private(path, &Value::Object(state.clone())) };
    let mut lifecycle = Map::new();
    for key in LIFECYCLE_KEYS {
        if let Some(value) = state.get(key) {
            lifecycle.insert(key.to_string(), value.clone());
        }
    }
    if lifecycle.is_empty() {
        match std::fs::remove_file(&side) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
    } else {
        let owner = lifecycle_owner(path, state).ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "job folder missing"))?;
        let mut sidecar = Map::new();
        sidecar.insert("for".into(), owner);
        sidecar.extend(lifecycle);
        if let Some(parent) = side.parent() {
            create_private_dirs(parent)?;
        }
        write_private(&side, &Value::Object(sidecar))?;
    }
    let record: Map<String, Value> = state.iter()
        .filter(|(key, _)| !LIFECYCLE_KEYS.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    write_private(path, &Value::Object(record))
}

fn remove_job_files(dir: &Path) -> std::io::Result<()> {
    let side = lifecycle_path(&dir.join("state.json"));
    let trash = dir.parent().and_then(Path::parent).unwrap_or(dir).join(".jobs-trash");
    std::fs::create_dir_all(&trash)?;
    let name = dir.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    let tombstone = trash.join(format!("{name}-{}", Uuid::new_v4()));
    std::fs::rename(dir, &tombstone)?;
    std::fs::remove_dir_all(&tombstone)?;
    if let Some(side) = side {
        match std::fs::remove_file(side) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
    }
    Ok(())
}

pub(crate) fn job_record(id: &str) -> Option<Map<String, Value>> {
    read_state(id)
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct JobIdentity {
    device: u64,
    inode: u64,
    session: Option<String>,
    created: Option<String>,
}

impl JobIdentity {
    pub(crate) fn wire(&self) -> Value {
        json!({"device": self.device, "inode": self.inode, "session": self.session, "created": self.created})
    }
}

fn identity_in(dir: &Path, state: &Map<String, Value>) -> std::io::Result<JobIdentity> {
    let (device, inode) = crate::platform::path_identity(dir)?;
    Ok(JobIdentity {
        device,
        inode,
        session: state.get("sessionId").and_then(Value::as_str).map(str::to_owned),
        created: state.get("createdAt").and_then(Value::as_str).map(str::to_owned),
    })
}

pub(crate) fn job_identity(id: &str) -> Option<JobIdentity> {
    let state = read_state(id)?;
    identity_in(&job_dir(id), &state).ok()
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct JobStatus {
    state: Option<Value>,
    tempo: Option<Value>,
    worker_pid: Option<Value>,
    worker_identity: Option<Value>,
}

fn status_of(state: &Map<String, Value>) -> JobStatus {
    JobStatus {
        state: state.get("state").cloned(), tempo: state.get("tempo").cloned(),
        worker_pid: state.get("workerPid").cloned(), worker_identity: state.get("workerIdentity").cloned(),
    }
}

pub(crate) fn job_status(id: &str) -> Option<JobStatus> {
    read_state(id).as_ref().map(status_of)
}

#[derive(Clone, Debug)]
pub(crate) struct JobVersion {
    #[cfg(unix)]
    _file: std::sync::Arc<std::fs::File>,
    stamp: (u64, u64, i64, i64, i64, i64, u64),
    lifecycle_stamp: Option<(u64, u64, i64, i64, i64, i64, u64)>,
    pub(crate) status: JobStatus,
}

impl PartialEq for JobVersion {
    fn eq(&self, other: &Self) -> bool {
        self.stamp == other.stamp && self.lifecycle_stamp == other.lifecycle_stamp && self.status == other.status
    }
}
impl Eq for JobVersion {}

impl JobVersion {
    pub(crate) fn wire(&self) -> Value {
        json!({"stamp": self.stamp, "lifecycleStamp": self.lifecycle_stamp, "state": self.status.state, "tempo": self.status.tempo,
            "workerPid": self.status.worker_pid, "workerIdentity": self.status.worker_identity})
    }
}

fn state_stamp(metadata: &crate::platform::Stat) -> (u64, u64, i64, i64, i64, i64, u64) {
    use crate::platform::MetadataExt;
    (metadata.dev(), metadata.ino(), metadata.ctime(), metadata.ctime_nsec(),
        metadata.mtime(), metadata.mtime_nsec(), metadata.len())
}

pub(crate) fn job_version(id: &str) -> Option<JobVersion> {
    if id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_') {
        return None;
    }
    version_at(&state_path(id))
}

fn version_at(path: &Path) -> Option<JobVersion> {
    let side_stamp = || lifecycle_path(path).and_then(|side| crate::platform::stat(side).ok()).map(|metadata| state_stamp(&metadata));
    let lifecycle_stamp = side_stamp();
    let file = std::sync::Arc::new(std::fs::File::open(path).ok()?);
    let stamp = state_stamp(&crate::platform::fstat(&file).ok()?);
    let Value::Object(mut state) = serde_json::from_reader(&*file).ok()? else { return None };
    merge_lifecycle(path, &mut state);
    let status = status_of(&state);
    if state_stamp(&crate::platform::fstat(&file).ok()?) != stamp || state_stamp(&crate::platform::stat(path).ok()?) != stamp
        || side_stamp() != lifecycle_stamp {
        return None;
    }
    Some(JobVersion { #[cfg(unix)] _file: file, stamp, lifecycle_stamp, status })
}

fn version_matches(path: &Path, expected: &JobVersion) -> bool {
    version_at(path).as_ref() == Some(expected)
}

fn write_state(id: &str, state: &Map<String, Value>) -> Result<()> {
    let path = state_path(id);
    if let Some(parent) = path.parent() {
        create_private_dirs(parent)?;
    }
    write_record(&path, state)?;
    Ok(())
}

fn create_private_dirs(path: &Path) -> std::io::Result<()> {
    use crate::platform::DirBuilderExt;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(path)
}

fn create_private_dir(path: &Path) -> std::io::Result<()> {
    use crate::platform::DirBuilderExt;
    std::fs::DirBuilder::new().mode(0o700).create(path)
}

fn create_timeline(id: &str) -> std::io::Result<()> {
    use crate::platform::OpenOptionsExt;
    std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(timeline_path(id)).map(drop)
}

fn write_private(path: &Path, value: &Value) -> std::io::Result<()> {
    let bytes = serde_json::to_vec_pretty(value).map_err(std::io::Error::other)?;
    write_private_bytes(path, &bytes)
}

fn write_private_bytes(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use crate::platform::OpenOptionsExt;
    let temp = path.with_extension(format!("{}.tmp", Uuid::new_v4().simple()));
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)
        .and_then(|mut file| file.write_all(bytes))
        .and_then(|()| std::fs::rename(&temp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written
}
#[derive(serde::Serialize)]
struct FleetDraft<'a> {
    q: &'a str,
    collapsed: &'a [&'a str],
    ts: i64,
}

fn save_fleet_draft_at(jobs: &Path, cwd: &str, q: Option<&str>, blocked: Option<bool>) -> std::io::Result<()> {
    write_fleet_draft_at(jobs, cwd, q, blocked, true)
}

fn write_fleet_draft_at(jobs: &Path, cwd: &str, q: Option<&str>, blocked: Option<bool>, remove_empty: bool) -> std::io::Result<()> {
    let path = jobs.join(format!(".draft-{}", crate::transcript::sha256_prefix(cwd, 8)));
    let mut existing = Vec::new();
    let mut previous_q = String::new();
    match std::fs::symlink_metadata(&path) {
        Ok(metadata) => {
            if !metadata.file_type().is_file() || !crate::platform::owned_by_euid(&metadata) {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "fleet draft is not an owned regular file"));
            }
            use crate::platform::OpenOptionsExt;
            let file = std::fs::OpenOptions::new().read(true).custom_flags(crate::platform::O_NOFOLLOW).open(&path)?;
            let value: Value = serde_json::from_reader(file).map_err(std::io::Error::other)?;
            let valid = value.as_object().is_some_and(|object| {
                object.len() == 3 && object.get("q").is_some_and(Value::is_string)
                    && object.get("ts").is_some_and(Value::is_i64)
                    && object.get("collapsed").and_then(Value::as_array)
                        .is_some_and(|items| items.iter().all(Value::is_string))
            });
            if !valid {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "unrecognized fleet draft"));
            }
            previous_q = value["q"].as_str().unwrap().to_owned();
            existing.extend(value["collapsed"].as_array().unwrap().iter().filter_map(Value::as_str).map(str::to_owned));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let q = q.unwrap_or(&previous_q);
    if let Some(blocked) = blocked {
        existing.retain(|key| key != "state:blocked");
        if blocked { existing.push("state:blocked".to_string()); }
    }
    if remove_empty && q.is_empty() && existing.is_empty() {
        return match std::fs::remove_file(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            result => result,
        };
    }
    create_private_dirs(jobs)?;
    let collapsed: Vec<_> = existing.iter().map(String::as_str).collect();
    let draft = FleetDraft { q, collapsed: &collapsed, ts: chrono::Utc::now().timestamp_millis() };
    let bytes = serde_json::to_vec(&draft).map_err(std::io::Error::other)?;
    write_private_bytes(&path, &bytes)
}

pub(crate) fn save_fleet_draft(cwd: &str, q: Option<&str>, blocked: Option<bool>) -> std::result::Result<(), String> {
    save_fleet_draft_at(&crate::config::config_dir().join("jobs"), cwd, q, blocked)
        .map_err(|error| format!("Couldn't save fleet draft: {error}"))
}

pub(crate) fn save_dispatched_fleet_draft(cwd: &str) -> std::result::Result<(), String> {
    write_fleet_draft_at(&crate::config::config_dir().join("jobs"), cwd, Some(""), None, false)
        .map_err(|error| format!("Couldn't save fleet draft: {error}"))
}

fn read_pins(jobs: &Path) -> std::result::Result<Vec<String>, String> {
    let path = jobs.join("pins.json");
    match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| format!("Reading {}: {error}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(format!("Reading {}: {error}", path.display())),
    }
}

pub(crate) fn load_pins() -> std::result::Result<Vec<String>, String> {
    let jobs = crate::config::config_dir().join("jobs");
    let pins = read_pins(&jobs)?;
    if pins.is_empty() && jobs.is_dir() && !jobs.join("pins.json").exists() {
        let _ = init_pins(&jobs);
    }
    Ok(pins)
}

struct DirLock(PathBuf);

impl DirLock {
    fn acquire(path: PathBuf, mut retries: u32) -> std::io::Result<DirLock> {
        let mut delay = std::time::Duration::from_millis(20);
        loop {
            match std::fs::create_dir(&path) {
                Ok(()) => return Ok(DirLock(path)),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    let stale = std::fs::metadata(&path).and_then(|meta| meta.modified()).ok()
                        .and_then(|modified| modified.elapsed().ok())
                        .is_some_and(|age| age > std::time::Duration::from_secs(5));
                    if stale && std::fs::remove_dir(&path).is_ok() {
                        continue;
                    }
                    if retries == 0 {
                        return Err(std::io::Error::new(std::io::ErrorKind::WouldBlock, "Lock file is already being held"));
                    }
                    retries -= 1;
                    std::thread::sleep(delay);
                    delay *= 2;
                }
                Err(error) => return Err(error),
            }
        }
    }
}

impl Drop for DirLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.0);
    }
}

fn lock_pins(jobs: &Path, nonblocking: bool) -> std::result::Result<DirLock, String> {
    create_private_dirs(jobs).map_err(|error| format!("Creating {}: {error}", jobs.display()))?;
    let lock_path = jobs.join("pins.json.lock");
    DirLock::acquire(lock_path.clone(), if nonblocking { 0 } else { 5 })
        .map_err(|error| format!("Locking {}: {error}", lock_path.display()))
}

fn init_pins(jobs: &Path) -> std::result::Result<(), String> {
    let _lock = lock_pins(jobs, true)?;
    let path = jobs.join("pins.json");
    let temp = jobs.join(format!(".pins-{}.json", Uuid::new_v4().simple()));
    write_private(&temp, &json!([])).map_err(|error| format!("Writing {}: {error}", temp.display()))?;
    let linked = match std::fs::hard_link(&temp, &path) {
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        result => result,
    };
    let removed = std::fs::remove_file(&temp);
    linked.and(removed).map_err(|error| format!("Initializing {}: {error}", path.display()))
}

fn toggle_pin_in(jobs: &Path, id: &str) -> std::result::Result<Vec<String>, String> {
    if !valid_job_id(id) {
        return Err("Invalid job id".into());
    }
    let _lock = lock_pins(jobs, false)?;
    let mut pins = read_pins(jobs)?;
    if pins.iter().any(|pin| pin == id) {
        pins.retain(|pin| pin != id);
        let order = jobs.join(id).join("order");
        match std::fs::remove_file(&order) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(format!("Removing {}: {error}", order.display()));
            }
            _ => {}
        }
    } else {
        pins.push(id.to_owned());
    }
    let path = jobs.join("pins.json");
    write_private(&path, &json!(pins)).map_err(|error| format!("Writing {}: {error}", path.display()))?;
    Ok(pins)
}

pub(crate) fn toggle_pin_checked(id: &str, identity: &JobIdentity) -> std::result::Result<Vec<String>, String> {
    let _serial = lock_wake(id).map_err(|_| format!("Cannot pin {id}: the job is missing."))?;
    if job_identity(id).as_ref() != Some(identity) {
        return Err(format!("Cannot pin {id}: the job has changed."));
    }
    toggle_pin_in(&crate::config::config_dir().join("jobs"), id)
}

fn js_number_text(value: f64) -> String {
    if value == 0.0 {
        "0".to_string()
    } else if value.fract() == 0.0 && value.abs() < 1e21 {
        format!("{value:.0}")
    } else {
        value.to_string()
    }
}

pub(crate) fn write_sort_orders(orders: &[(String, f64)], state: bool) -> std::result::Result<(), String> {
    use crate::platform::OpenOptionsExt;
    let jobs = crate::config::config_dir().join("jobs");
    std::fs::create_dir_all(&jobs).map_err(|error| error.to_string())?;
    let _lock = DirLock::acquire(jobs.join(".order.lock"), 5).map_err(|error| error.to_string())?;
    let name = if state { "stateOrder" } else { "order" };
    for (id, value) in orders {
        if !valid_job_id(id) {
            return Err(format!("Invalid job id {id}"));
        }
        let path = job_dir(id).join(name);
        let temp = path.with_extension(format!("{}.tmp", Uuid::new_v4().simple()));
        let written = match std::fs::remove_file(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => std::fs::OpenOptions::new().write(true).create_new(true).mode(0o666).open(&temp)
                .and_then(|mut file| file.write_all(js_number_text(*value).as_bytes()))
                .and_then(|()| std::fs::rename(&temp, &path)),
        };
        if let Err(error) = written {
            let _ = std::fs::remove_file(&temp);
            return Err(format!("{error}: {}", path.display()));
        }
    }
    Ok(())
}

fn valid_job_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

pub(crate) struct JobLock {
    path: PathBuf,
    _file: std::fs::File,
}

impl Drop for JobLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn lock_job_in(dir: &Path, name: &str) -> std::io::Result<JobLock> {
    use crate::platform::OpenOptionsExt;
    let path = dir.join(name);
    loop {
        let file = std::fs::OpenOptions::new().read(true).write(true).create(true).mode(0o600).open(&path)?;
        file.lock()?;
        let held = crate::platform::file_identity(&file)?;
        match crate::platform::link_identity(&path) {
            Ok(current) if current == held => {
                return Ok(JobLock { path, _file: file });
            }
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && dir.is_dir() => continue,
            Err(error) => return Err(error),
        }
    }
}

fn lock_job(id: &str, name: &str) -> Option<JobLock> {
    if !valid_job_id(id) {
        return None;
    }
    lock_job_in(&job_dir(id), name).ok()
}

const REFERENCE_STATE_KEYS: &[&str] = &[
    "state", "detail", "tempo", "inFlight", "selfWake", "fan", "tokens", "needs_you", "needs", "block",
    "suggestedReply", "needsOverlay", "output", "structuredResult", "children", "linkScanOffset",
    "linkScanPath", "template", "routine", "respawnFlags", "bgIsolation", "providerEnv",
    "sessionPermissionRules", "memoryToggledOff", "autoMemoryOffThisSession", "forkSourceAlive",
    "forkBoundaryAt", "forkSessionId", "forkParentSessionId", "interactiveLineage", "intent",
    "displayIntent", "initialPrompt", "queuedPrompt", "name", "nameSource", "color", "sessionId",
    "resumeSessionId", "daemonShort", "cliVersion", "cwd", "createdAt", "updatedAt", "firstTerminalAt",
    "lastTerminalAt", "worktreePath", "worktreeBranch", "worktreeHookBased", "originCwd", "bridgeSessionId",
    "bridgeOwnerAccountUuid", "bridgeOwnerOrganizationUuid", "bridgeNoHistoryBackfill", "bridgeOutboundOnly",
    "bridgeSessionGroupingId", "bridgeSessionSeq", "backend", "sock", "pid", "keptBy", "sortOrder",
    "stateSortOrder", "group", "pinned", "reapedMidWorkAt", "reapedUnsettledAt", "deadEpochReapedAt",
    "sessionIdTaken", "replayOwed",
];

fn reference_record(raw: &Map<String, Value>) -> Map<String, Value> {
    let defaults = [
        ("output", Value::Null), ("children", Value::Null), ("linkScanOffset", json!(0)),
        ("respawnFlags", json!([])), ("firstTerminalAt", Value::Null), ("backend", json!("daemon")),
    ];
    let mut record: Map<String, Value> = raw.iter()
        .filter(|(key, _)| !REFERENCE_STATE_KEYS.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    for key in REFERENCE_STATE_KEYS.iter().filter(|key| **key != "needs_you") {
        let value = raw.get(*key).cloned()
            .or_else(|| defaults.iter().find(|(name, _)| name == key).map(|(_, value)| value.clone()));
        if let Some(value) = value {
            record.insert((*key).to_string(), value);
        }
    }
    record
}

fn write_reference_record(path: &Path, record: Map<String, Value>) -> std::io::Result<()> {
    let finished = matches!(state_str(&record, "state"), "done" | "failed" | "stopped") && state_str(&record, "tempo") != "active";
    let flight = record.get("inFlight");
    let cron = flight.and_then(|value| value.get("kinds")).and_then(Value::as_array)
        .is_some_and(|kinds| kinds.iter().any(|kind| kind == "session_cron"));
    let wakes = cron && flight.and_then(|flight| flight.get("wake")).is_none_or(|wake| {
        wake.get("fires").and_then(Value::as_f64).is_some_and(|fires| fires >= 1.0) && wake.get("keepalive") != Some(&Value::Bool(true))
    });
    let gains_wake = wakes && record.get("selfWake") != Some(&Value::Bool(true));
    let mut record: Map<String, Value> = record.into_iter()
        .filter(|(key, _)| !matches!(key.as_str(), "pinned" | "sortOrder" | "stateSortOrder" | "group"))
        .filter(|(key, _)| !(key == "selfWake" && finished && !cron))
        .filter(|(key, _)| !(key == "lastTerminalAt" && !finished))
        .collect();
    if gains_wake {
        record.insert("selfWake".into(), Value::Bool(true));
    }
    if finished && record.get("lastTerminalAt").is_none_or(Value::is_null) {
        let updated = record.get("updatedAt").cloned().unwrap_or(Value::Null);
        record.insert("lastTerminalAt".into(), updated);
    }
    write_record(path, &record)
}

fn rename_job_in(dir: &Path, id: &str, identity: &JobIdentity, name: &str) -> std::result::Result<(), String> {
    if name.is_empty() {
        return Ok(());
    }
    if !valid_job_id(id) {
        return Err("Invalid job id".into());
    }
    let _wake = lock_job_in(dir, ".wake.lock").map_err(|error| format!("Cannot rename {id}: {error}"))?;
    let _state = lock_job_in(dir, ".state.lock").map_err(|error| format!("Cannot rename {id}: {error}"))?;
    let path = dir.join("state.json");
    let state = read_record(&path).ok_or_else(|| format!("Reading {}: the record is missing or unreadable", path.display()))?;
    let actual = identity_in(dir, &state).map_err(|error| format!("Cannot rename {id}: {error}"))?;
    if &actual != identity {
        return Err(format!("Cannot rename {id}: the job has changed."));
    }
    let mut record = reference_record(&state);
    record.insert("name".into(), json!(name));
    record.insert("nameSource".into(), json!("user"));
    record.insert("updatedAt".into(), json!(now_iso()));
    write_reference_record(&path, record).map_err(|error| format!("Writing {}: {error}", path.display()))
}

pub(crate) fn rename_job_checked(id: &str, identity: &JobIdentity, name: &str) -> std::result::Result<(), String> {
    rename_job_in(&job_dir(id), id, identity, name)
}

fn reply_unsendable(text: &str, state: Option<&Map<String, Value>>) -> bool {
    let text = text.trim_start();
    text.starts_with('!')
        || text.starts_with('/')
        || state.is_some_and(|state| {
            state_str(state, "tempo") == "blocked"
                && state.get("block").and_then(|block| block.get("questions")).and_then(Value::as_array).is_some_and(|questions| !questions.is_empty())
        })
}

fn queued_reply(state: &Map<String, Value>) -> Option<&str> {
    state.get("queuedPrompt").and_then(Value::as_str).filter(|text| !reply_unsendable(text, None))
}

pub(crate) fn queue_reply(id: &str, text: &str) -> bool {
    if !valid_job_id(id) {
        return false;
    }
    let mut saved = false;
    update_state(id, |state| {
        if reply_unsendable(text, Some(state)) {
            return false;
        }
        if let Some(queued) = queued_reply(state) {
            saved = queued == text;
            return false;
        }
        state.insert("queuedPrompt".into(), json!(text));
        state.insert("updatedAt".into(), json!(now_iso()));
        saved = true;
        true
    });
    saved
}

pub(crate) fn reply_delivered(id: &str, text: &str) {
    if !valid_job_id(id) {
        return;
    }
    update_state(id, |state| {
        if state.get("queuedPrompt").and_then(Value::as_str) != Some(text) {
            return false;
        }
        state.remove("queuedPrompt");
        true
    });
}

pub(crate) fn mark_session_parked(job: &str) {
    let path = crate::config::config_dir().join("sessions").join(format!("{}.json", std::process::id()));
    let Ok(text) = std::fs::read_to_string(&path) else { return };
    let Ok(Value::Object(mut record)) = serde_json::from_str::<Value>(&text) else { return };
    record.insert("parkedJobId".into(), json!(job));
    record.insert("updatedAt".into(), json!(chrono::Utc::now().timestamp_millis()));
    if let Err(error) = std::fs::write(&path, serde_json::to_string(&record).unwrap_or_default()) {
        crate::skills::debug_log_line(&format!("[concurrentSessions] updatePidFile failed: {error}"));
    }
}

fn name_overwritable(state: &Map<String, Value>, accepted: Option<&[String]>) -> bool {
    let Some(accepted) = accepted else { return true };
    let name = state_str(state, "name");
    name.is_empty()
        || matches!(state_str(state, "nameSource"), "auto" | "collision")
        || accepted.iter().any(|candidate| candidate == name)
}

pub(crate) fn sync_own_job_name(name: &str, source: &str, accepted: Option<&[String]>) {
    let Some(id) = crate::bg_rv::job_id() else { return };
    update_state(id, |state| {
        if state_str(state, "name") == name || (source == "auto" && !state_str(state, "name").is_empty()) {
            return false;
        }
        if !name_overwritable(state, accepted) {
            return false;
        }
        state.insert("name".into(), json!(name));
        state.insert("nameSource".into(), json!(source));
        state.insert("updatedAt".into(), json!(now_iso()));
        true
    });
}

pub(crate) fn sync_own_job_color(color: Option<&str>) {
    let Some(id) = crate::bg_rv::job_id() else { return };
    update_state(id, |state| {
        if state.get("color").and_then(Value::as_str) == color {
            return false;
        }
        match color {
            Some(color) => state.insert("color".into(), json!(color)),
            None => state.remove("color"),
        };
        state.insert("updatedAt".into(), json!(now_iso()));
        true
    });
}

fn flag_words(flag: &str, value: &str) -> Vec<String> {
    static JOINED: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"^-|^[A-Za-z][A-Za-z0-9+.-]+://").expect("valid pattern"));
    if value.is_empty() {
        Vec::new()
    } else if !JOINED.is_match(value) && !value.contains('\0') {
        vec![flag.to_string(), value.to_string()]
    } else {
        vec![format!("{flag}={value}")]
    }
}

fn replace_flag(flags: &[String], flag: &str, aliases: &[&str], value: Option<&str>) -> Vec<String> {
    let names: Vec<&str> = std::iter::once(flag).chain(aliases.iter().copied()).collect();
    let mut kept = Vec::new();
    let mut index = 0;
    while index < flags.len() {
        let word = &flags[index];
        if names.iter().any(|name| word == name || word.starts_with(&format!("{name}="))) {
            if !word.contains('=') && index + 1 < flags.len() {
                index += 1;
            }
        } else {
            kept.push(word.clone());
        }
        index += 1;
    }
    if let Some(value) = value {
        kept.extend(flag_words(flag, value));
    }
    kept
}

pub(crate) fn sync_respawn_flag(flag: &str, aliases: &[&str], value: Option<&str>, extra: Option<&Map<String, Value>>, accepted: Option<&[String]>) {
    let Some(id) = crate::bg_rv::job_id() else { return };
    update_state(id, |state| {
        let Some(Value::Array(current)) = state.get("respawnFlags") else { return false };
        let current: Vec<String> = current.iter().filter_map(Value::as_str).map(str::to_string).collect();
        let next = replace_flag(&current, flag, aliases, value);
        if next == current {
            return false;
        }
        if let Some(extra) = extra.filter(|_| name_overwritable(state, accepted)) {
            for (key, value) in extra {
                state.insert(key.clone(), value.clone());
            }
        }
        state.insert("respawnFlags".into(), json!(next));
        state.insert("updatedAt".into(), json!(now_iso()));
        true
    });
}

fn update_state(id: &str, change: impl FnOnce(&mut Map<String, Value>) -> bool) -> Option<(Map<String, Value>, Map<String, Value>)> {
    let _lock = lock_job(id, ".state.lock")?;
    let before = read_state(id)?;
    let mut state = before.clone();
    if !change(&mut state) {
        return None;
    }
    write_state(id, &state).ok()?;
    Some((before, state))
}

pub(crate) fn rehome_job(cwd: &Path) {
    if !crate::bg_rv::background_session() {
        return;
    }
    let Some(id) = crate::bg_rv::job_id() else { return };
    let moved = cwd.display().to_string();
    update_state(id, |state| {
        let in_worktree = state.get("worktreePath").is_some_and(|path| !path.is_null() && path != &json!(false));
        let origin = if in_worktree { state.get("originCwd").cloned().unwrap_or_else(|| json!(moved)) } else { json!(moved) };
        if state.get("cwd").and_then(Value::as_str) == Some(moved.as_str()) && state.get("originCwd") == Some(&origin) {
            return false;
        }
        state.insert("cwd".into(), json!(moved));
        state.insert("originCwd".into(), origin);
        state.insert("updatedAt".into(), json!(now_iso()));
        true
    });
}

pub fn mark_running(id: &str, _pid: u32) {
    update_state(id, |state| {
        state.insert("state".into(), json!("working"));
        state.insert("workerAlive".into(), json!(true));
        state.remove("workerLost");
        state.insert("backend".into(), json!("daemon"));
        state.insert("daemonShort".into(), json!(id));
        state.insert("updatedAt".into(), json!(now_iso()));
        true
    });
}

pub(crate) fn record_worker(id: &str, pid: u32, identity: &str) {
    update_state(id, |state| {
        state.insert("workerPid".into(), json!(pid));
        state.insert("workerIdentity".into(), json!(identity));
        true
    });
}

fn lifecycle_ended(state: &Map<String, Value>) -> Option<bool> {
    match state.get("workerAlive")? {
        Value::Bool(false) => Some(true),
        Value::Bool(true) if state.get("workerLost") == Some(&Value::Bool(true)) => Some(worker_gone(state)),
        Value::Bool(true) => Some(false),
        _ => None,
    }
}

fn settled_without_process(state: &Map<String, Value>) -> bool {
    lifecycle_ended(state).is_none()
        && state.get("workerPid").and_then(Value::as_u64).and_then(|pid| u32::try_from(pid).ok()).unwrap_or(0) == 0
        && state.get("workerIdentity").is_none_or(Value::is_null)
        && matches!(state_str(state, "state"), "done" | "failed" | "stopped")
}

fn worker_gone(state: &Map<String, Value>) -> bool {
    let pid = state.get("workerPid").and_then(Value::as_u64).and_then(|pid| u32::try_from(pid).ok()).unwrap_or(0);
    pid != 0 && crate::bg_service::process_gone(pid, state_str(state, "workerIdentity"))
}

pub(crate) fn worker_ended(id: &str, state: &Map<String, Value>) -> bool {
    liveness(id, state) == Liveness::Gone
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Liveness {
    Gone,
    Running,
    Unknown,
}

fn host_held(id: &str) -> Option<bool> {
    let reply = crate::daemon_client::request(&json!({"proto": 1, "op": "has", "short": id}));
    if reply.get("ok") == Some(&Value::Bool(true)) {
        return reply.get("present").and_then(Value::as_bool);
    }
    let error = reply.get("error").and_then(Value::as_str).unwrap_or_default();
    let no_service = reply.get("code").and_then(Value::as_str) == Some("ENOCONN")
        && (error.starts_with("connect ENOENT") || error.starts_with("connect ECONNREFUSED"));
    if !no_service {
        return None;
    }
    match crate::bg_service::roster_host_gone(id)? {
        true => Some(false),
        false => None,
    }
}

fn liveness(id: &str, state: &Map<String, Value>) -> Liveness {
    let lifecycle = lifecycle_ended(state);
    if lifecycle == Some(false) {
        return Liveness::Running;
    }
    match host_held(id) {
        Some(true) => return Liveness::Running,
        None => return Liveness::Unknown,
        Some(false) => {}
    }
    if lifecycle == Some(true) {
        return Liveness::Gone;
    }
    let exited = state.get("workerExited") == Some(&Value::Bool(true))
        || worker_gone(state)
        || crate::bg_service::roster_worker_gone(id) == Some(true);
    if exited {
        Liveness::Gone
    } else {
        Liveness::Unknown
    }
}

fn legacy_worker_gone(id: &str, state: &Map<String, Value>) -> bool {
    worker_gone(state) || crate::bg_service::roster_worker_gone(id) == Some(true)
}

pub(crate) const NEEDS_PROMPT: &str = "send a prompt to start";

pub fn apply_state(id: &str, patch: &Map<String, Value>, text: Option<&str>) {
    apply_state_if(id, patch, text, |_| true);
}

pub(crate) fn apply_state_if(
    id: &str,
    patch: &Map<String, Value>,
    text: Option<&str>,
    keep: impl FnOnce(&Map<String, Value>) -> bool,
) -> bool {
    let updated = update_state(id, |state| {
        if !keep(state) {
            return false;
        }
        for (key, value) in patch {
            if value.is_null() {
                state.remove(key);
            } else {
                state.insert(key.clone(), value.clone());
            }
        }
        state.insert("updatedAt".into(), json!(now_iso()));
        true
    });
    let Some((before, state)) = updated else { return false };
    if text.is_some() || state_str(&state, "state") != state_str(&before, "state") {
        append_timeline(id, state_str(&state, "state"), state_str(&state, "detail"), text.unwrap_or_default());
    }
    true
}

pub(crate) struct ClassifierFacts {
    pub in_flight: Value,
    pub tokens: u64,
    pub session_id: String,
    pub transcript: Option<PathBuf>,
}

const CLASSIFIER_RECORD_KEYS: &[&str] = &[
    "state", "detail", "tempo", "inFlight", "fan", "tokens", "needs", "block", "output", "structuredResult",
    "children", "linkScanOffset", "linkScanPath", "template", "routine", "selfWake", "respawnFlags", "intent",
    "displayIntent", "initialPrompt", "name", "nameSource", "color", "sessionId", "resumeSessionId", "daemonShort",
    "cliVersion", "cwd", "worktreePath", "worktreeBranch", "worktreeHookBased", "originCwd", "bridgeSessionId",
    "bridgeOutboundOnly", "bridgeSessionSeq", "bridgeSessionGroupingId", "bridgeOwnerAccountUuid",
    "bridgeOwnerOrganizationUuid", "bridgeNoHistoryBackfill", "queuedPrompt", "bgIsolation", "providerEnv",
    "sessionPermissionRules", "memoryToggledOff", "autoMemoryOffThisSession", "forkSourceAlive", "forkBoundaryAt",
    "forkSessionId", "forkParentSessionId", "interactiveLineage", "backend", "createdAt", "updatedAt",
    "firstTerminalAt", "lastTerminalAt",
];

const LINK_SCAN_MAX_BYTES: u64 = 4 * 1024 * 1024;

struct LinkScan {
    children: Value,
    offset: u64,
    worktree: Option<Option<Map<String, Value>>>,
}

fn scan_link_records(path: &Path, children: &Value, offset: u64) -> LinkScan {
    use std::io::{Read, Seek, SeekFrom};
    let unchanged = |offset| LinkScan { children: children.clone(), offset, worktree: None };
    let Ok(mut file) = std::fs::File::open(path) else { return unchanged(offset) };
    let Ok(size) = file.metadata().map(|meta| meta.len()) else { return unchanged(offset) };
    if size == offset {
        return unchanged(size);
    }
    let mut start = if size < offset { 0 } else { offset };
    if size - start > LINK_SCAN_MAX_BYTES {
        start = size - LINK_SCAN_MAX_BYTES;
    }
    let mut bytes = Vec::with_capacity((size - start) as usize);
    if file.seek(SeekFrom::Start(start)).is_err() || file.take(size - start).read_to_end(&mut bytes).is_err() {
        return unchanged(start);
    }
    let Some(last) = bytes.iter().rposition(|byte| *byte == b'\n') else { return unchanged(start) };
    let text = String::from_utf8_lossy(&bytes[..last]);
    let key = |child: &Value| {
        let href = child.get("href").and_then(Value::as_str).unwrap_or_default();
        if child.get("kind").and_then(Value::as_str) == Some("frame") { frame_key(href) } else { href.to_string() }
    };
    let mut merged: Vec<(String, Value)> = Vec::new();
    for child in children.as_array().into_iter().flatten() {
        let known = key(child);
        match merged.iter_mut().find(|(other, _)| *other == known) {
            Some(entry) => entry.1 = child.clone(),
            None => merged.push((known, child.clone())),
        }
    }
    let mut worktree = None;
    for line in text.split('\n') {
        if !line.contains("\"pr-link\"") && !line.contains("\"worktree-state\"") && !line.contains("\"frame-link\"") {
            continue;
        }
        let Ok(Value::Object(row)) = serde_json::from_str::<Value>(line) else { continue };
        let field = |key: &str| row.get(key).and_then(Value::as_str).filter(|value| !value.is_empty());
        match row.get("type").and_then(Value::as_str) {
            Some("pr-link") => if let Some(url) = field("prUrl") {
                let id = match row.get("prNumber") {
                    Some(Value::Number(number)) => number.to_string(),
                    Some(Value::String(number)) => number.clone(),
                    _ => url.to_string(),
                };
                let child = json!({"id": id, "href": url, "kind": "pr"});
                match merged.iter_mut().find(|(known, _)| known == url) {
                    Some(entry) => entry.1 = child,
                    None => merged.push((url.to_string(), child)),
                }
            },
            Some("worktree-state") => worktree = Some(row.get("worktreeSession").and_then(Value::as_object).cloned()),
            Some("frame-link") => if let (Some(url), Some(path)) = (field("frameUrl"), field("path")) {
                let id = path.rsplit(['/', '\\']).next().unwrap_or(path);
                let mut child = json!({"id": id, "href": url, "kind": "frame"});
                if let Some(title) = field("title") {
                    child["title"] = json!(title.chars().take(120).collect::<String>());
                }
                let frame = frame_key(url);
                merged.retain(|(known, _)| *known != frame);
                merged.push((frame, child));
            },
            _ => {}
        }
    }
    LinkScan {
        children: if merged.is_empty() { children.clone() } else { Value::Array(merged.into_iter().map(|(_, child)| child).collect()) },
        offset: start + last as u64 + 1,
        worktree,
    }
}

fn frame_key(href: &str) -> String {
    format!("frame:{}", artifact_slug(href).unwrap_or_else(|| href.to_string()))
}

const ARTIFACT_UUID: &str = "[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}";

fn artifact_slug(href: &str) -> Option<String> {
    use std::sync::LazyLock;
    static PAGE: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(&format!(
        r"^https://(?:[a-z0-9-]+\.)?claude\.ai/(?:artifact|code/(?:artifact|frame))/(?:([A-Za-z0-9_-]*)-)?({ARTIFACT_UUID}|[1-9A-HJ-NP-Za-km-z]{{22}})(?:[/?#]|$)"
    )).expect("valid pattern"));
    static FRAME: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(&format!(
        r"^https://({ARTIFACT_UUID})\.frame\.(staging\.)?claudeusercontent\.com(?:[/?#]|$)"
    )).expect("valid pattern"));
    static STUB: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(&format!(
        r"^eval-stub://artifact/({ARTIFACT_UUID})(?:[/?#]|$)"
    )).expect("valid pattern"));
    let page = PAGE.captures(href).and_then(|found| found.get(2)).and_then(|id| match id.as_str() {
        short if short.len() == 22 => short_id_uuid(short),
        id => Some(id.to_string()),
    });
    page.or_else(|| FRAME.captures(href).map(|found| found[1].to_string()))
        .or_else(|| {
            crate::runtime_env::var("CLAUDE_CODE_EVAL_ARTIFACT_STUB_DIR").ok().filter(|dir| !dir.is_empty())?;
            STUB.captures(href).map(|found| found[1].to_string())
        })
}

fn short_id_uuid(short: &str) -> Option<String> {
    const ALPHABET: &str = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
    let mut value: u128 = 0;
    for letter in short.chars() {
        let digit = ALPHABET.find(letter)? as u128;
        value = value.checked_mul(58)?.checked_add(digit)?;
    }
    let hex = format!("{value:032x}");
    Some(format!("{}-{}-{}-{}-{}", &hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..]))
}

pub(crate) fn write_classification(
    id: &str,
    patch: &Map<String, Value>,
    facts: &ClassifierFacts,
    keep: impl FnOnce(&Map<String, Value>) -> bool,
) -> Option<Map<String, Value>> {
    let _lock = lock_job(id, ".state.lock")?;
    let before = read_state(id)?;
    if !keep(&before) {
        return None;
    }
    let now = now_iso();
    let transcript = facts.transcript.as_ref().map(|path| path.display().to_string());
    let previous_offset = if before.get("linkScanPath").and_then(Value::as_str).is_some_and(|path| Some(path) != transcript.as_deref()) {
        0
    } else {
        before.get("linkScanOffset").and_then(Value::as_u64).unwrap_or(0)
    };
    let children = before.get("children").cloned().unwrap_or(Value::Null);
    let scan = match &facts.transcript {
        Some(path) => scan_link_records(path, &children, previous_offset),
        None => LinkScan { children, offset: previous_offset, worktree: None },
    };
    let state = patch.get("state").and_then(Value::as_str).unwrap_or_else(|| state_str(&before, "state")).to_string();
    let finished = matches!(state.as_str(), "done" | "failed" | "stopped");
    let mut values = Map::new();
    for key in ["state", "detail", "tempo", "needs", "output"] {
        match patch.get(key) {
            Some(Value::Null) => {}
            Some(value) => { values.insert(key.into(), value.clone()); }
            None => if let Some(value) = before.get(key) { values.insert(key.into(), value.clone()); },
        }
    }
    values.entry("output").or_insert(Value::Null);
    values.insert("inFlight".into(), facts.in_flight.clone());
    values.insert("tokens".into(), json!(before.get("tokens").and_then(Value::as_u64).unwrap_or(0).max(facts.tokens)));
    values.insert("children".into(), scan.children);
    values.insert("linkScanOffset".into(), json!(scan.offset));
    if let Some(path) = &transcript {
        values.insert("linkScanPath".into(), json!(path));
    }
    values.insert("template".into(), before.get("template").cloned().unwrap_or_else(|| json!("bg")));
    values.insert("respawnFlags".into(), before.get("respawnFlags").cloned().unwrap_or_else(|| json!([])));
    if before.get("sessionId").is_none() {
        values.insert("sessionId".into(), json!(facts.session_id));
    }
    values.insert("resumeSessionId".into(), json!(facts.session_id));
    values.insert("cliVersion".into(), json!(crate::config::VERSION));
    match &scan.worktree {
        Some(Some(session)) if session.get("enteredExisting") != Some(&Value::Bool(true)) => {
            for (key, field) in [("worktreePath", "worktreePath"), ("worktreeBranch", "worktreeBranch"), ("worktreeHookBased", "hookBased")] {
                if let Some(value) = session.get(field) {
                    values.insert(key.into(), value.clone());
                }
            }
        }
        Some(_) => {
            for key in ["worktreePath", "worktreeBranch", "worktreeHookBased"] {
                values.insert(key.into(), Value::Null);
            }
        }
        None => {}
    }
    values.insert("backend".into(), before.get("backend").cloned().unwrap_or_else(|| json!("daemon")));
    values.insert("createdAt".into(), before.get("createdAt").cloned().unwrap_or_else(|| json!(now)));
    values.insert("updatedAt".into(), json!(now));
    let first = before.get("firstTerminalAt").filter(|value| !value.is_null()).cloned();
    values.insert("firstTerminalAt".into(), match first {
        Some(value) => value,
        None if finished => json!(now),
        None => Value::Null,
    });
    let mut record = Map::new();
    for key in CLASSIFIER_RECORD_KEYS {
        // `needs` comes from the classification alone, and a finish drops
        // a pending question block; every other key is carried over.
        let value = match values.get(*key) {
            Some(value) => Some(value.clone()),
            None if *key == "needs" || (*key == "block" && finished) => None,
            None => before.get(*key).cloned(),
        };
        match value {
            Some(Value::Null) if matches!(*key, "worktreePath" | "worktreeBranch" | "worktreeHookBased" | "lastTerminalAt") => {}
            Some(value) => { record.insert((*key).to_string(), value); }
            None => {}
        }
    }
    for (key, value) in &before {
        if !REFERENCE_STATE_KEYS.contains(&key.as_str()) && !record.contains_key(key) {
            record.insert(key.clone(), value.clone());
        }
    }
    write_reference_record(&state_path(id), record).ok()?;
    if state != state_str(&before, "state") {
        append_timeline(id, &state, patch.get("detail").and_then(Value::as_str).unwrap_or_default(), "");
    }
    Some(before)
}

pub(crate) fn unfinished_job_names() -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(crate::config::config_dir().join("jobs")) else { return Vec::new() };
    entries.flatten()
        .filter_map(|entry| read_state(entry.file_name().to_str()?))
        .filter(|state| !matches!(state_str(state, "state"), "done" | "failed" | "stopped"))
        .filter_map(|state| state.get("name").and_then(Value::as_str).filter(|name| !name.is_empty()).map(str::to_string))
        .collect()
}

pub(crate) fn write_auto_name(id: &str, name: &str) -> bool {
    let Some(_lock) = lock_job(id, ".state.lock") else { return false };
    let Some(raw) = read_state(id) else { return false };
    if raw.get("name").and_then(Value::as_str).is_some_and(|name| !name.is_empty()) {
        return false;
    }
    let mut record = reference_record(&raw);
    record.insert("name".into(), json!(name));
    record.insert("nameSource".into(), json!("auto"));
    record.insert("updatedAt".into(), json!(now_iso()));
    write_reference_record(&state_path(id), record).is_ok()
}

pub fn mark_ended(id: &str, outcome: &str, detail: &str, text: &str, worker_exited: bool) {
    let written = update_state(id, |state| {
        let now = now_iso();
        state.insert("state".into(), json!(outcome));
        state.insert("detail".into(), json!(detail));
        state.insert("tempo".into(), json!("idle"));
        state.insert("updatedAt".into(), json!(now));
        note_worker_end(state, worker_exited);
        if state.get("firstTerminalAt").map_or(true, Value::is_null) {
            state.insert("firstTerminalAt".into(), json!(now));
        }
        true
    });
    if written.is_some() {
        append_timeline(id, outcome, detail, text);
    }
}

fn note_worker_end(state: &mut Map<String, Value>, worker_exited: bool) {
    state.insert("workerExited".into(), json!(worker_exited));
    if worker_exited || worker_gone(state) {
        state.insert("workerAlive".into(), json!(false));
        state.remove("workerLost");
    } else if state.get("workerAlive") == Some(&Value::Bool(true)) {
        state.insert("workerLost".into(), json!(true));
    }
}

pub(crate) const ABANDONED_WORKER_MS: i64 = 172_800_000;

const DEAD_EPOCH_DETAIL: &str = "ended while the background service was off";

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Reaped {
    None,
    Settled,
    DeadEpoch,
}

pub(crate) fn write_reaped_end(id: &str, outcome: &str, detail: &str, auto_resume: bool) -> Reaped {
    let now = chrono::Utc::now();
    let mut reaped = Reaped::None;
    let written = update_state(id, |state| {
        reaped = reap_record(state, outcome, detail, auto_resume, now);
        reaped != Reaped::None
    });
    if let Some((_, state)) = written {
        append_timeline(id, state_str(&state, "state"), state_str(&state, "detail"), "");
    }
    reaped
}

fn reap_record(state: &mut Map<String, Value>, outcome: &str, detail: &str, auto_resume: bool, now: chrono::DateTime<chrono::Utc>) -> Reaped {
    let terminal = matches!(state_str(state, "state"), "done" | "failed" | "stopped");
    if terminal && state_str(state, "tempo") != "active" {
        return Reaped::None;
    }
    if outcome == "failed" && state_str(state, "state") == "blocked" && !exec_job(Some(state)) {
        return Reaped::None;
    }
    let updated_at = state_str(state, "updatedAt").to_string();
    let untouched_ms = chrono::DateTime::parse_from_rfc3339(&updated_at)
        .map_or(i64::MIN, |at| now.timestamp_millis() - at.timestamp_millis());
    let dead_epoch = auto_resume
        && outcome == "failed"
        && !exec_job(Some(state))
        && untouched_ms > ABANDONED_WORKER_MS;
    let stamp = now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let new_state = if dead_epoch { "stopped" } else if outcome == "crashed" { "failed" } else { outcome };
    let new_detail = if dead_epoch {
        DEAD_EPOCH_DETAIL.to_string()
    } else if outcome == "stopped" {
        "stopped".to_string()
    } else if outcome == "failed" {
        let base = Some(state_str(state, "detail")).filter(|text| !text.is_empty()).unwrap_or(detail);
        base.strip_suffix("; respawning").unwrap_or(base).to_string()
    } else {
        detail.to_string()
    };
    let ended_at = if dead_epoch { updated_at.clone() } else { stamp.clone() };
    state.insert("state".into(), json!(new_state));
    state.insert("detail".into(), json!(new_detail));
    state.insert("tempo".into(), json!("idle"));
    state.remove("inFlight");
    state.remove("needs");
    state.insert("updatedAt".into(), json!(stamp));
    if state.get("firstTerminalAt").map_or(true, Value::is_null) {
        state.insert("firstTerminalAt".into(), json!(ended_at));
    }
    state.insert("lastTerminalAt".into(), json!(ended_at));
    if auto_resume && outcome == "failed" {
        if dead_epoch {
            state.insert("deadEpochReapedAt".into(), json!(stamp));
        } else {
            state.insert("reapedMidWorkAt".into(), json!(updated_at));
        }
    }
    note_worker_end(state, false);
    if dead_epoch { Reaped::DeadEpoch } else { Reaped::Settled }
}

fn now_iso() -> String {
    crate::transcript::now_iso()
}

fn append_timeline(id: &str, state: &str, detail: &str, text: &str) {
    let path = timeline_path(id);
    let record = json!({
        "at": now_iso(),
        "state": state,
        "detail": detail,
        "text": text,
    });
    let opened = {
        use crate::platform::OpenOptionsExt;
        std::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(&path)
    };
    if let Ok(mut file) = opened {
        let _ = writeln!(file, "{record}");
    }
}

/// What `claude --bg` prints for the session it started (2.1.337 `UJt`,
/// chunk@349174271): its name when given one, and the idle note when it
/// waits for a prompt.
fn print_started(id: &str, prompt: &str, flags: &[String]) {
    let idle = prompt.is_empty() && !crate::bg_argv::replies_on_resume(flags);
    let note = idle.then(|| format!("(idle \u{2014} {NEEDS_PROMPT})"));
    write_handle_with(id, false, note.as_deref(), crate::bg_argv::name(flags).as_deref());
}

pub fn print_background_handle(id: &str) {
    let tty = std::io::stdout().is_terminal();
    write_handle(id, crate::daemon_client::color_level(tty) > 0);
}

fn write_handle(id: &str, styled: bool) {
    write_handle_with(id, styled, None, None);
}

fn write_handle_with(id: &str, styled: bool, note: Option<&str>, name: Option<&str>) {
    let name = name.map(|name| format!(" \u{b7} {name}")).unwrap_or_default();
    let note = note.map(|note| if styled { format!("\x1b[2m {note}\x1b[22m") } else { format!(" {note}") }).unwrap_or_default();
    if styled {
        println!("backgrounded \u{b7} \x1b[36m{id}\x1b[39m{name}{note}");
    } else {
        println!("backgrounded \u{b7} {id}{name}{note}");
    }
    let row = |command: &str, description: &str| {
        if styled {
            println!("\x1b[2m  {command:<26}{description}\x1b[22m");
        } else {
            println!("  {command:<26}{description}");
        }
    };
    row("claude agents", "list sessions");
    row(&format!("claude attach {id}"), "open in this terminal");
    row(&format!("claude logs {id}"), "show recent output");
    row(&format!("claude stop {id}"), "stop this session");
}

fn untrusted_message(cwd: &str) -> String {
    format!("Workspace not trusted. Run `claude` in {cwd} once and accept the trust prompt, then retry.")
}

fn reply_error(reply: &Value) -> String {
    reply.get("error").and_then(Value::as_str).unwrap_or("no reply").to_string()
}

fn overlay_restrictions(provider: &Map<String, Value>, restrictions: &Map<String, Value>) -> Map<String, Value> {
    let mut env = provider.clone();
    env.extend(restrictions.clone());
    env
}

fn initial_launch(session_id: &str, prompt: &str, flags: &[String]) -> (Value, Vec<String>) {
    let mut args = vec!["--session-id".to_string(), session_id.to_string()];
    args.extend(flags.iter().cloned());
    if !prompt.is_empty() {
        args.extend(["--".to_string(), prompt.to_string()]);
    }
    (json!({"mode": "prompt", "args": args, "restoresTranscript": false}), flags.to_vec())
}

fn delegated_background_refusal() -> Option<&'static str> {
    crate::bg_env::user_delegated_session().then_some(
        "Background sessions are unavailable in a user delegated session, so nothing was started. Run the task in this session instead.",
    )
}

pub async fn start(line: &[String], cwd: &Path) -> Result<i32> {
    let prompt = crate::bg_argv::prompt_text(line);
    match launch(&prompt, cwd, line, LaunchTemplate::Background)? {
        LaunchOutcome::Started(id) => { print_started(&id, &prompt, line); Ok(0) }
        LaunchOutcome::Failed(error) | LaunchOutcome::Unconfirmed(_, error) => {
            eprintln!("{error}");
            Ok(1)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CopyReason {
    Running,
    OpenElsewhere,
    HandleTaken,
    Unresolved,
    Unverified,
    Unreadable,
    OwnOptions,
    Restricted,
}

#[derive(Debug, PartialEq)]
pub(crate) enum ResumePlan {
    Copy { reason: CopyReason, original: Option<String> },
    Continue { session_id: String, wake: Option<String> },
}

fn live_holder(session_id: &str) -> Option<CopyReason> {
    if let Err(error) = std::fs::read_dir(crate::config::config_dir().join("sessions")) {
        if error.kind() != std::io::ErrorKind::NotFound {
            return Some(CopyReason::Unverified);
        }
    }
    let holders = crate::agentview::session_holders(session_id);
    if holders.is_empty() {
        return None;
    }
    Some(if holders.iter().any(|holder| !holder.interactive) { CopyReason::Running } else { CopyReason::OpenElsewhere })
}

fn record_unreadable(short: &str) -> bool {
    match std::fs::read_dir(job_dir(short)) {
        Ok(entries) => entries.flatten().any(|entry| entry.file_name() == "state.json"),
        Err(error) => error.kind() != std::io::ErrorKind::NotFound,
    }
}

pub(crate) fn resume_plan(target: Option<&str>, restricted: bool, own_options: bool) -> ResumePlan {
    let copy = |reason, original: Option<&str>| ResumePlan::Copy { reason, original: original.map(str::to_string) };
    let Some(session_id) = target.filter(|id| id.len() == 36 && Uuid::parse_str(id).is_ok() && *id == id.to_ascii_lowercase()) else {
        return copy(CopyReason::Unresolved, None);
    };
    let short = &session_id[..8];
    if let Some(reason) = live_holder(session_id) {
        return copy(reason, Some(short));
    }
    let state = read_state(short);
    if state.is_none() && record_unreadable(short) {
        return copy(CopyReason::Unreadable, Some(short));
    }
    if let Some(state) = &state {
        let exec = state_str(state, "template") == "exec" && state.get("respawnFlags").and_then(Value::as_array).is_none_or(Vec::is_empty);
        if state_str(state, "sessionId") != session_id || exec {
            return copy(CopyReason::HandleTaken, Some(short));
        }
        let resumes = state_str(state, "resumeSessionId");
        if !resumes.is_empty() && resumes != session_id {
            if let Some(reason) = live_holder(resumes) {
                return copy(reason, Some(short));
            }
        }
    }
    let daemon_short = state.as_ref().map(|state| state_str(state, "daemonShort")).filter(|id| !id.is_empty()).unwrap_or(short);
    let mut shorts = vec![short];
    if daemon_short != short {
        shorts.push(daemon_short);
    }
    if shorts.into_iter().any(|id| host_held(id) == Some(true)) {
        return copy(CopyReason::Running, Some(short));
    }
    if state.is_some() {
        if restricted {
            return copy(CopyReason::Restricted, Some(short));
        }
        if own_options {
            return copy(CopyReason::OwnOptions, Some(short));
        }
    }
    ResumePlan::Continue { session_id: session_id.to_string(), wake: state.is_some().then(|| short.to_string()) }
}

pub(crate) fn copy_note(reason: CopyReason, original: Option<&str>, short: &str) -> String {
    let original = original.unwrap_or_default();
    match reason {
        CopyReason::Running => format!("note: session {original} is already running in the background, so this started a copy as {short}. `claude attach {original}` opens the original."),
        CopyReason::OpenElsewhere => format!("note: session {original} is open in another Claude Code process, so this started a copy as {short}. The original conversation is unchanged."),
        CopyReason::HandleTaken => format!("note: another background session already uses the id {original}, so this started a copy as {short}."),
        CopyReason::Unresolved => format!("note: started a copy of that conversation as {short}. To continue a session under its own id, pass its full session id (lowercase, as `claude agents --json` prints it) to --resume."),
        CopyReason::Unverified => format!("note: could not check whether session {original} is running, so this started a copy as {short}."),
        CopyReason::Unreadable => format!("note: could not read the saved state of background session {original}, so this started a copy as {short}."),
        CopyReason::OwnOptions => format!("note: background session {original} keeps its own saved options, so the flags you passed started a copy as {short}. Without flags, the same command continues {original} itself."),
        CopyReason::Restricted => format!("note: a restricted shell does not wake background session {original} in place, so this started a restricted copy as {short}."),
    }
}

const SAVED_BARE_FLAGS: &[&str] = &[
    "--dangerously-skip-permissions", "--allow-dangerously-skip-permissions", "--strict-mcp-config", "--dangerously-allow-browser-network-access",
    "--restricted", "--disable-slash-commands", "--include-unsupported-models", "--verbose", "--reply-on-resume", "--ide", "--chrome", "--no-chrome",
    "--bare", "--safe-mode", "--brief", "--remote-control", "--rc", "--local", "--unsandboxed", "--personal", "--allow-other-models",
];
const SAVED_VALUE_FLAGS: &[&str] = &[
    "--model", "-m", "--permission-mode", "--inherit-permission-mode", "--launch-model-request", "--proactivity", "--agent", "--agents", "--routine",
    "--effort", "--fast-mode", "--add-dir", "--mcp-config", "--settings", "--setting-sources", "--managed-settings", "--client-data-url",
    "--system-prompt", "--system-prompt-file", "--append-system-prompt", "--append-system-prompt-file", "--system-prompt-snapshot",
    "--append-subagent-system-prompt", "--append-subagent-system-prompt-file", "--fallback-model", "--advisor", "--channels", "--watch-artifact",
    "--watch-artifact-no-autoreact", "--permission-prompt-tool", "--permission-prompts", "--allowed-tools", "--allowedTools", "--disallowed-tools",
    "--disallowedTools", "--tools", "--session-id", "--debug-file", "-n", "--name", "--autocompact", "--betas", "--file", "--max-budget-usd",
    "--max-thinking-tokens", "--max-turns", "--task-budget", "--plan-mode-instructions", "--plugin-dir", "--plugin-dir-no-mcp", "--plugin-url",
    "--rewind-files", "--thinking", "--thinking-display", "--remote-control-session-name-prefix", "--json-schema",
];

fn saved_option_names(flags: &[String]) -> Vec<String> {
    static FLAG: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^(--?[A-Za-z][A-Za-z0-9-]{0,40})(?:=|$)").unwrap());
    let mut names: Vec<String> = Vec::new();
    let mut index = 0;
    while index < flags.len() {
        let flag = &flags[index];
        index += 1;
        let Some(name) = FLAG.captures(flag).map(|found| found[1].to_string()) else { continue };
        let takes_value = SAVED_VALUE_FLAGS.contains(&name.as_str());
        if takes_value && !flag.contains('=') && index < flags.len() {
            index += 1;
        }
        if (takes_value || SAVED_BARE_FLAGS.contains(&name.as_str())) && !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

pub async fn start_resumed(line: &[String], cwd: &Path, target: Option<&str>, source: &str, own_options: bool) -> Result<i32> {
    let prompt = crate::bg_argv::prompt_text(line);
    let prompt = prompt.as_str();
    let restricted = crate::env_registry::env_bool("CLAUDE_CODE_RESTRICTED");
    let plan = resume_plan(target, restricted, own_options);
    let (resume, note) = match &plan {
        ResumePlan::Continue { wake: Some(job), .. } => return Ok(wake_resumed(job, prompt)),
        ResumePlan::Continue { session_id, wake: None } => (ResumeLaunch { source: session_id, keep_id: true }, None),
        ResumePlan::Copy { reason, original } => (ResumeLaunch { source, keep_id: false }, Some((*reason, original.as_deref()))),
    };
    match launch_with(prompt, cwd, line, LaunchTemplate::Background, Some(resume))? {
        LaunchOutcome::Started(id) => {
            if let Some((reason, original)) = note {
                eprintln!("{}", copy_note(reason, original, &id));
            }
            print_started(&id, prompt, line);
            Ok(0)
        }
        LaunchOutcome::Failed(error) | LaunchOutcome::Unconfirmed(_, error) => {
            eprintln!("{error}");
            Ok(1)
        }
    }
}

fn wake_resumed(job: &str, prompt: &str) -> i32 {
    let queued = read_state(job).is_some_and(|state| queued_reply(&state).is_some());
    let woken = if prompt.is_empty() { wake(job) } else { wake_with_prompt(job, prompt) };
    if let Err(error) = woken {
        eprintln!("{error}");
        return 1;
    }
    let state = read_state(job).unwrap_or_default();
    let saved: Vec<String> = state.get("respawnFlags").and_then(Value::as_array).map(|flags| flags.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
    let names = saved_option_names(&saved);
    if !names.is_empty() {
        eprintln!("note: woke session {job} with its saved options ({}).", names.join(", "));
    }
    let idle = (prompt.is_empty() && !queued).then(|| format!("(idle \u{2014} {NEEDS_PROMPT})"));
    let name = Some(state_str(&state, "name")).filter(|name| !name.is_empty());
    write_handle_with(job, false, idle.as_deref(), name);
    0
}

pub(crate) enum LaunchOutcome {
    Started(String),
    Unconfirmed(String, String),
    Failed(String),
}

#[derive(Clone, Copy)]
pub(crate) enum LaunchTemplate<'a> {
    Background,
    Fleet { agent: &'a str, staged: Option<&'a std::sync::mpsc::Sender<String>> },
    Spare { session_id: &'a str },
}

pub(crate) fn launch(prompt: &str, cwd: &Path, flags: &[String], template: LaunchTemplate<'_>) -> Result<LaunchOutcome> {
    launch_with(prompt, cwd, flags, template, None)
}

#[derive(Clone, Copy)]
struct ResumeLaunch<'a> {
    source: &'a str,
    keep_id: bool,
}

fn resumed_launch(session_id: &str, resume: ResumeLaunch<'_>, line: &[String], cwd: &Path) -> (Value, Vec<String>) {
    let flag_args = crate::bg_argv::resume_flag_args(line);
    let mut launch = json!({"mode": "resume", "sessionId": resume.source, "fork": !resume.keep_id, "flagArgs": flag_args, "restoresTranscript": true});
    if resume.keep_id {
        launch["transcriptPath"] = json!(crate::config::project_dir(cwd).join(format!("{session_id}.jsonl")));
    }
    (launch, crate::bg_argv::respawn_flags(line))
}

fn launch_with(prompt: &str, cwd: &Path, flags: &[String], template: LaunchTemplate<'_>, resume: Option<ResumeLaunch<'_>>) -> Result<LaunchOutcome> {
    if prompt.trim().is_empty() && matches!(template, LaunchTemplate::Fleet { agent: "claude", .. }) {
        return Ok(LaunchOutcome::Failed("error: missing required argument 'prompt'".into()));
    }
    if let Some(reason) = delegated_background_refusal() {
        return Ok(LaunchOutcome::Failed(reason.into()));
    }
    let background = matches!(template, LaunchTemplate::Background);
    if !background {
        if let Err(error) = check_worker_flags(flags, false) {
            return Ok(LaunchOutcome::Failed(format!("Couldn't start the session \u{2014} {error}")));
        }
    }
    let cwd_text = cwd.display().to_string();
    if !crate::config::project_trusted(cwd) {
        return Ok(LaunchOutcome::Failed(untrusted_message(&cwd_text)));
    }
    if background && crate::bg_argv::gives_session_id(flags) {
        eprintln!("warning: --bg manages the session id; ignoring --session-id (use --resume <id> to continue an existing session)");
    }
    let session_id = match (resume, template) {
        (Some(resume), _) if resume.keep_id => resume.source.to_string(),
        (_, LaunchTemplate::Spare { session_id }) => session_id.to_string(),
        _ => Uuid::new_v4().to_string(),
    };
    let (launch, respawn_flags) = match resume {
        Some(resume) => resumed_launch(&session_id, resume, flags, cwd),
        None if background => (
            json!({"mode": "prompt", "args": crate::bg_argv::launch_args(&session_id, flags), "restoresTranscript": false}),
            crate::bg_argv::respawn_flags(flags),
        ),
        None => initial_launch(&session_id, prompt, flags),
    };
    let name = if background { crate::bg_argv::name(flags) } else { None };
    let idle = prompt.is_empty() && !(background && crate::bg_argv::replies_on_resume(flags));
    let id: String = session_id.chars().filter(|c| *c != '-').take(8).collect();
    let dir = job_dir(&id);
    create_private_dirs(&crate::config::config_dir().join("jobs")).context("creating the jobs directory")?;
    if resume.is_some_and(|resume| resume.keep_id) {
        create_private_dirs(&dir.join("tmp")).context("creating the job directory")?;
    } else {
        create_private_dir(&dir).context("creating the job directory")?;
        create_private_dir(&dir.join("tmp")).context("creating the job directory")?;
    }
    create_timeline(&id)?;
    let same_folder = std::env::current_dir().is_ok_and(|here| here == cwd);
    let mut provider_env = crate::bg_env::dispatch_env(same_folder, false);
    if matches!(template, LaunchTemplate::Background) {
        shell_settings_unpin(flags, &mut provider_env);
    }
    let restrictions = crate::bg_env::restriction_env();
    let mut env = overlay_restrictions(&provider_env, &restrictions);
    pin_config_dir(&mut env, false);
    pin_dispatch_credential(&mut env, same_folder);
    let now = now_iso();
    let mut state = match template {
        LaunchTemplate::Background => json!({
            "state": "working",
            "detail": if idle { "(idle \u{2014} send a prompt to start)" } else { "starting\u{2026}" },
            "tempo": if idle { "blocked" } else { "active" },
            "output": null,
            "children": null,
            "linkScanOffset": 0,
            "template": "bg",
            "respawnFlags": crate::bg_argv::saved_respawn_flags(flags),
            "providerEnv": provider_env,
            "restrictionEnv": restrictions,
            "intent": prompt,
            "sessionId": session_id,
            "resumeSessionId": session_id,
            "daemonShort": id,
            "cwd": cwd_text,
            "createdAt": now,
            "updatedAt": now,
            "firstTerminalAt": null,
            "backend": "daemon",
        }),
        LaunchTemplate::Fleet { agent, .. } => Value::Object(fleet_record(agent, &respawn_flags, &restrictions, prompt, &session_id, &cwd_text, &now)),
        LaunchTemplate::Spare { .. } => Value::Null,
    };
    if idle && background {
        state["needs"] = json!(NEEDS_PROMPT);
    }
    if let Some(name) = &name {
        state["name"] = json!(name);
        state["nameSource"] = json!("user");
    }
    if let Value::Object(state) = &state {
        write_state(&id, state)?;
    }
    let _ = init_pins(&crate::config::config_dir().join("jobs"));
    if let LaunchTemplate::Fleet { staged: Some(tx), .. } = template {
        let _ = tx.send(id.clone());
    }
    let failed = |error: String| {
        let _ = remove_job_files(&dir);
        Ok(LaunchOutcome::Failed(error))
    };
    let quiet = !background;
    if let Err(reason) = if quiet {
        crate::daemon_client::ensure_up_quiet(true)
    } else {
        crate::daemon_client::ensure_up(true)
    } {
        return failed(format!(
            "Couldn't reach the {} ({reason}){}",
            crate::daemon_client::service_name(),
            crate::daemon_cli::hint("status")
        ));
    }
    if let Some(reason) = launch_credential_refusal(flags) {
        return failed(format!("Couldn't start a background session: {reason}."));
    }
    let mut dispatch = json!({
        "proto": 1,
        "short": id,
        "nonce": nonce(),
        "sessionId": session_id,
        "createdAt": chrono::Utc::now().timestamp_millis(),
        "source": match template {
            LaunchTemplate::Background => "shell",
            LaunchTemplate::Fleet { .. } => "fleet",
            LaunchTemplate::Spare { .. } => "spare",
        },
        "cwd": cwd_text,
        "launch": launch,
        "env": env,
    });
    // The view's dispatch carries no seed; the record it wrote is the job's.
    if background {
        dispatch["seed"] = json!({"intent": prompt});
        if let Some(name) = &name {
            dispatch["seed"]["name"] = json!(name);
        }
    }
    if !respawn_flags.is_empty() {
        dispatch["respawnFlags"] = json!(respawn_flags);
    }
    match send_dispatch(&dispatch, quiet) {
        Sent::Started => Ok(LaunchOutcome::Started(id)),
        Sent::AlreadyRunning => failed(format!("Couldn't start the session \u{2014} session {id} is already running")),
        Sent::Refused(reply) => failed(format!("Couldn't start the session \u{2014} {}", reply_error(&reply))),
        // It may yet start: its job is kept for `claude agents` to show.
        Sent::Unconfirmed(reply) => {
            Ok(LaunchOutcome::Unconfirmed(id.clone(), format!("Couldn't confirm the session started ({}) \u{2014} check `claude agents` for {id}", reply_error(&reply))))
        }
    }
}

fn fleet_record(agent: &str, respawn_flags: &[String], restrictions: &Map<String, Value>, intent: &str, session_id: &str, cwd: &str, now: &str) -> Map<String, Value> {
    let id: String = session_id.chars().filter(|c| *c != '-').take(8).collect();
    let mut state = Map::new();
    for (key, value) in [
        ("state", json!("working")),
        ("detail", json!("starting\u{2026}")),
        ("tempo", json!("active")),
        ("output", Value::Null),
        ("children", Value::Null),
        ("linkScanOffset", json!(0)),
        ("template", json!(agent)),
        ("respawnFlags", json!(respawn_flags)),
        ("providerEnv", Value::Object(crate::bg_env::provider_env())),
    ] {
        state.insert(key.into(), value);
    }
    if !restrictions.is_empty() {
        state.insert("restrictionEnv".into(), Value::Object(restrictions.clone()));
    }
    for (key, value) in [
        ("intent", json!(intent)),
        ("sessionId", json!(session_id)),
        ("resumeSessionId", json!(session_id)),
        ("daemonShort", json!(id)),
        ("cwd", json!(cwd)),
        ("createdAt", json!(now)),
        ("updatedAt", json!(now)),
        ("firstTerminalAt", Value::Null),
        ("originCwd", json!(cwd)),
        ("backend", json!("daemon")),
    ] {
        state.insert(key.into(), value);
    }
    state
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SpareJob {
    pub(crate) job_id: String,
    pub(crate) session_id: String,
    pub(crate) cwd: PathBuf,
    pub(crate) ready: bool,
    pub(crate) agent: String,
    pub(crate) flags: Vec<String>,
}

#[derive(Default)]
struct SpareState {
    spare: Option<SpareJob>,
    ensuring: bool,
    discarded: bool,
    generation: u64,
}

#[derive(Default)]
struct SparePool {
    state: std::sync::Mutex<SpareState>,
    settled: std::sync::Condvar,
}

struct SpareOps<'a> {
    exiting: &'a (dyn Fn() -> bool + Sync),
    low_memory: &'a (dyn Fn() -> bool + Sync),
    spawn: &'a (dyn Fn(&str, &Path, &[String]) -> bool + Sync),
    delete: &'a (dyn Fn(&str, bool) + Sync),
    reply: &'a (dyn Fn(&str, &str) -> std::result::Result<(), bool> + Sync),
    record: &'a (dyn Fn(&SpareJob, &str) -> Result<()> + Sync),
    cold: &'a (dyn Fn(&str, &Path, &str, &[String]) -> Result<LaunchOutcome> + Sync),
}

impl SparePool {
    fn lock(&self) -> std::sync::MutexGuard<'_, SpareState> {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn settle<'a>(&self, state: std::sync::MutexGuard<'a, SpareState>) -> std::sync::MutexGuard<'a, SpareState> {
        self.settled.wait_while(state, |state| state.ensuring).unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn spare(&self) -> Option<SpareJob> {
        self.lock().spare.clone()
    }

    fn take(&self) -> Option<SpareJob> {
        self.lock().spare.take()
    }

    fn mark_ready(&self, session_id: &str) {
        if let Some(spare) = self.lock().spare.as_mut().filter(|spare| spare.session_id == session_id) {
            spare.ready = true;
        }
    }

    fn retire(&self) -> Option<SpareJob> {
        let mut state = self.lock();
        state.generation += 1;
        state.spare.take()
    }

    fn discard(&self) -> Option<SpareJob> {
        let mut state = self.lock();
        state.discarded = true;
        self.settle(state).spare.take()
    }

    fn ensure(&self, cwd: &Path, agent: &str, flags: &[String], revive: bool, ops: &SpareOps<'_>) {
        if (ops.exiting)() {
            return;
        }
        let mut state = self.lock();
        if revive {
            state.discarded = false;
        }
        if state.spare.is_none() && state.ensuring {
            state = self.settle(state);
            if state.spare.is_none() {
                return;
            }
        }
        if state.spare.as_ref().is_some_and(|spare| spare.agent != agent || spare.flags != flags) {
            if let Some(stale) = state.spare.take() {
                drop(state);
                (ops.delete)(&stale.job_id, false);
                state = self.lock();
            }
        }
        if state.spare.is_some() || state.ensuring || state.discarded || (ops.low_memory)() {
            return;
        }
        let generation = state.generation;
        state.ensuring = true;
        drop(state);
        let session_id = Uuid::new_v4().to_string();
        let job_id = session_id[..8].to_string();
        let started = (ops.spawn)(&session_id, cwd, flags);
        let mut state = self.lock();
        state.ensuring = false;
        let kept = started && !state.discarded && generation == state.generation && !(ops.exiting)();
        if kept {
            state.spare = Some(SpareJob {
                job_id: job_id.clone(),
                session_id,
                cwd: cwd.to_path_buf(),
                ready: false,
                agent: agent.to_string(),
                flags: flags.to_vec(),
            });
        }
        drop(state);
        self.settled.notify_all();
        if !kept {
            (ops.delete)(&job_id, false);
        }
    }

    fn claim(&self, intent: &str, cwd: &Path, agent: &str, flags: &[String], ops: &SpareOps<'_>) -> Result<LaunchOutcome> {
        let Some(spare) = self.take() else {
            return (ops.cold)(intent, cwd, agent, flags);
        };
        if spare.agent != agent || spare.flags != flags {
            (ops.delete)(&spare.job_id, false);
            return (ops.cold)(intent, &spare.cwd, agent, flags);
        }
        if let Err(known_gone) = (ops.reply)(&spare.job_id, intent) {
            (ops.delete)(&spare.job_id, known_gone);
            return (ops.cold)(intent, &spare.cwd, agent, flags);
        }
        if let Err(error) = (ops.record)(&spare, intent) {
            crate::skills::debug_log_line(&format!("bg: the claimed spare {}'s record was not written: {error:#}", spare.job_id));
        }
        Ok(LaunchOutcome::Started(spare.job_id))
    }
}

static SPARE_POOL: std::sync::LazyLock<SparePool> = std::sync::LazyLock::new(SparePool::default);

static LIVE_SPARE_OPS: SpareOps<'static> = SpareOps {
    exiting: &crate::daemon_client::exiting,
    low_memory: &crate::daemon::memory::low_memory,
    spawn: &spawn_spare,
    delete: &delete_spare_job,
    reply: &reply_to_spare,
    record: &write_claimed_record,
    cold: &cold_dispatch,
};

fn spawn_spare(session_id: &str, cwd: &Path, flags: &[String]) -> bool {
    matches!(launch("", cwd, flags, LaunchTemplate::Spare { session_id }), Ok(LaunchOutcome::Started(_)))
}

fn cold_dispatch(intent: &str, cwd: &Path, agent: &str, flags: &[String]) -> Result<LaunchOutcome> {
    launch(intent, cwd, flags, LaunchTemplate::Fleet { agent, staged: None })
}

fn reply_to_spare(job_id: &str, intent: &str) -> std::result::Result<(), bool> {
    let response = crate::daemon_client::reply_with_ensure(job_id, intent, false);
    if response.get("ok") == Some(&Value::Bool(true)) {
        return Ok(());
    }
    Err(match response.get("code").and_then(Value::as_str) {
        Some("ENOJOB") => true,
        Some("ENOCONN") => crate::bg_service::roster_lists(job_id) && crate::bg_service::roster_host_gone(job_id) == Some(true),
        _ => false,
    })
}

fn write_claimed_record(spare: &SpareJob, intent: &str) -> Result<()> {
    let restrictions = crate::bg_env::restriction_env();
    let cwd = spare.cwd.display().to_string();
    let mut record = fleet_record(&spare.agent, &spare.flags, &restrictions, intent, &spare.session_id, &cwd, &now_iso());
    record.insert("detail".into(), json!(claimed_detail(intent)));
    write_state(&spare.job_id, &record)
}

fn claimed_detail(intent: &str) -> String {
    const CAP: usize = 800;
    let folded = intent.split_whitespace().collect::<Vec<_>>().join(" ");
    if folded.encode_utf16().count() <= CAP {
        return folded;
    }
    let mut units = 0;
    let mut cut = String::new();
    for character in folded.chars() {
        units += character.len_utf16();
        if units > CAP - 1 {
            break;
        }
        cut.push(character);
    }
    cut.push('\u{2026}');
    cut
}

fn delete_spare_job(id: &str, known_gone: bool) {
    if !valid_job_id(id) {
        return;
    }
    let reply = crate::daemon_client::kill(id, crate::daemon_client::KillMode::Stop);
    let code = reply.get("code").and_then(Value::as_str).unwrap_or_default();
    let confirmed = known_gone
        || reply.get("ok") == Some(&Value::Bool(true))
        || code == "ENOJOB"
        || (code == "ENOCONN" && crate::bg_service::stop_unserved(id));
    if !confirmed {
        crate::skills::debug_log_line(&format!("deleteJob: kill unconfirmed for {id} \u{2014} skipping jobdir/worktree removal to avoid stranding a live worker"));
        return;
    }
    let _ = remove_job_files(&job_dir(id));
}

fn session_live_in(sessions: &Path, session_id: &str) -> bool {
    let Ok(entries) = std::fs::read_dir(sessions) else { return false };
    entries.flatten().any(|entry| {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|name| name.strip_suffix(".json")).and_then(|pid| pid.parse::<i32>().ok()) else {
            return false;
        };
        std::fs::read_to_string(entry.path())
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .is_some_and(|record| record.get("sessionId").and_then(Value::as_str) == Some(session_id))
            && crate::platform::process_exists(pid)
    })
}

#[allow(dead_code)] // Called by the agents view once it is wired (bench-bg-warm-spares).
pub(crate) fn ensure_spare(cwd: &Path, agent: &str, flags: &[String], revive: bool) {
    let (cwd, agent, flags) = (cwd.to_path_buf(), agent.to_string(), flags.to_vec());
    std::thread::spawn(move || {
        let cwd = crate::platform::canonicalize(&cwd).unwrap_or(cwd);
        SPARE_POOL.ensure(&cwd, &agent, &flags, revive, &LIVE_SPARE_OPS);
    });
}

#[allow(dead_code)] // Called by the agents view once it is wired (bench-bg-warm-spares).
pub(crate) fn note_spare_live() {
    let Some(spare) = SPARE_POOL.spare().filter(|spare| !spare.ready) else { return };
    if session_live_in(&crate::config::config_dir().join("sessions"), &spare.session_id) {
        SPARE_POOL.mark_ready(&spare.session_id);
    }
}

#[allow(dead_code)] // Called by the agents view once it is wired (bench-bg-warm-spares).
pub(crate) fn spare_takes(cwd: &Path, agent: &str, flags: &[String], text: &str) -> bool {
    let cwd = crate::platform::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    SPARE_POOL.spare().is_some_and(|spare| spare.ready && spare.cwd == cwd && spare.agent == agent && spare.flags == flags)
        && !text.contains('\n')
        && text.encode_utf16().count() <= 800
}

#[allow(dead_code)] // Called by the agents view once it is wired (bench-bg-warm-spares).
pub(crate) fn claim_spare(intent: &str, cwd: &Path, agent: &str, flags: &[String]) -> Result<LaunchOutcome> {
    SPARE_POOL.claim(intent, cwd, agent, flags, &LIVE_SPARE_OPS)
}

#[allow(dead_code)] // Called by the agents view once it is wired (bench-bg-warm-spares).
pub(crate) fn retire_spare() {
    if let Some(spare) = SPARE_POOL.retire() {
        std::thread::spawn(move || delete_spare_job(&spare.job_id, false));
    }
}

#[allow(dead_code)] // Called by the agents view once it is wired (bench-bg-warm-spares).
pub(crate) fn discard_spare() {
    if let Some(spare) = SPARE_POOL.discard() {
        delete_spare_job(&spare.job_id, false);
    }
}

#[allow(dead_code)] // Held by the agents view once it is wired (bench-bg-warm-spares).
pub(crate) struct SpareDiscard;

impl Drop for SpareDiscard {
    fn drop(&mut self) {
        discard_spare();
    }
}

const WORKER_VALUE_FLAGS: &[&str] = &[
    "--model",
    "--permission-mode",
    "--effort",
    "--fallback-model",
    "--settings",
    "--setting-sources",
    "--add-dir",
    "--mcp-config",
    "--plugin-dir",
    "--agent",
    "--allowedTools",
    "--allowed-tools",
    "--disallowedTools",
    "--disallowed-tools",
    "--tools",
    "--channels",
];

const WORKER_FLAGS: &[&str] = &[
    "--strict-mcp-config",
    "--dangerously-skip-permissions",
    "--allow-dangerously-skip-permissions",
    "--safe-mode",
    "--restricted",
    "--bare",
    "--disable-slash-commands",
    "--reply-on-resume",
];

fn without_channels(flags: &[String]) -> Vec<String> {
    let mut kept = Vec::with_capacity(flags.len());
    let mut index = 0;
    while index < flags.len() {
        let flag = &flags[index];
        if flag == "--channels" {
            index += 2;
            continue;
        }
        if !flag.starts_with("--channels=") {
            kept.push(flag.clone());
        }
        index += 1;
    }
    kept
}

pub(crate) fn check_inline_agents(value: &str) -> std::result::Result<(), String> {
    match serde_json::from_str::<serde_json::Value>(value) {
        Ok(serde_json::Value::Object(_)) => Ok(()),
        _ => Err("--agents must be an inline JSON object in a background session".into()),
    }
}

pub(crate) fn check_worker_flags(args: &[String], prompt: bool) -> std::result::Result<(), String> {
    let mut index = 0;
    while index < args.len() {
        let flag = args[index].as_str();
        if flag == "--" {
            return match &args[index + 1..] {
                [text] if prompt && !text.trim().is_empty() => Ok(()),
                _ if !prompt => Err("a prompt can't be passed here".into()),
                _ => Err("`--` must be followed by exactly one prompt".into()),
            };
        }
        if let Some((name, value)) = flag.split_once('=') {
            if name == "--agents" {
                check_inline_agents(value)?;
                index += 1;
                continue;
            }
            if matches!(name, "--settings" | "--setting-sources") {
                index += 1;
                continue;
            }
            return Err(format!("{name} can't be passed to a background session"));
        }
        if WORKER_FLAGS.contains(&flag) {
            index += 1;
            continue;
        }
        if !WORKER_VALUE_FLAGS.contains(&flag) && flag != "--agents" {
            return Err(format!("{flag} can't be passed to a background session"));
        }
        let value = match args.get(index + 1) {
            Some(value) if !value.starts_with('-') => value,
            _ => return Err(format!("{flag} needs one value")),
        };
        if flag == "--agents" {
            check_inline_agents(value)?;
        }
        if flag == "--permission-mode" && crate::permissions::Mode::parse(value).is_none() {
            return Err(format!("unknown permission mode {value}"));
        }
        index += 2;
    }
    Ok(())
}

pub(crate) fn owned_transcript(path: &Path, cwd: &Path) -> std::result::Result<String, String> {
    let refuse = || format!("{} is not a saved conversation of {}", path.display(), cwd.display());
    if !path.is_absolute() || path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
        return Err(refuse());
    }
    let stem = path.file_stem().and_then(|stem| stem.to_str()).ok_or_else(refuse)?;
    let id = stem
        .parse::<Uuid>()
        .ok()
        .filter(|id| id.hyphenated().to_string() == stem)
        .ok_or_else(refuse)?;
    let meta = std::fs::symlink_metadata(path).map_err(|_| refuse())?;
    if !meta.file_type().is_file() || !crate::platform::owned_by_euid(&meta) {
        return Err(refuse());
    }
    let folder = path.parent().and_then(|parent| crate::platform::canonicalize(&parent).ok());
    let project = crate::platform::canonicalize(&crate::config::project_dir(cwd)).ok();
    if folder.is_none() || folder != project {
        return Err(refuse());
    }
    Ok(id.to_string())
}

pub struct Handoff {
    pub source_session_id: String,
    pub transcript: PathBuf,
    pub cwd: PathBuf,
    pub prompt: Option<String>,
    pub reply_on_resume: bool,
    pub source_reply: Option<String>,
    pub flag_args: Vec<String>,
    pub intent: String,
    pub name: Option<String>,
    pub cols: u16,
    pub rows: u16,
    pub adopt: Option<Value>,
    pub keep_parent: bool,
    pub fork_boundary_at: Option<String>,
    pub resume_at_leaf: Option<String>,
    pub extra_env: Vec<(String, String)>,
}

pub struct Backgrounded {
    pub short: String,
    pub session_id: String,
}

pub enum HandoffError {
    Refused(String),
    Unconfirmed { short: String, session_id: String, message: String },
}

impl HandoffError {
    pub fn message(&self) -> &str {
        match self {
            HandoffError::Refused(message) | HandoffError::Unconfirmed { message, .. } => message,
        }
    }
}

impl From<String> for HandoffError {
    fn from(message: String) -> Self {
        HandoffError::Refused(message)
    }
}

enum Sent {
    Started,
    AlreadyRunning,
    Refused(Value),
    Unconfirmed(Value),
}

const DISPATCH_SETTLE: std::time::Duration = std::time::Duration::from_secs(60);

fn maybe_delivered(reply: &Value) -> bool {
    let error = reply.get("error").and_then(Value::as_str).unwrap_or_default();
    match reply.get("code").and_then(Value::as_str) {
        Some("ENOCONN") => !(error.starts_with("connect ") || error.starts_with("refusing ")),
        _ => true,
    }
}

fn send_dispatch(dispatch: &Value, quiet: bool) -> Sent {
    let _lease = crate::daemon_client::lease("cli-bg-dispatch");
    let deadline = std::time::Instant::now() + DISPATCH_SETTLE;
    let mut delivered = false;
    loop {
        let reply = crate::daemon_client::dispatch(dispatch.clone());
        if reply.get("ok") == Some(&Value::Bool(true)) {
            return Sent::Started;
        }
        let code = reply.get("code").and_then(Value::as_str).unwrap_or_default().to_string();
        // The service failed the start after its worker may have begun.
        if code == crate::bg_service::UNSETTLED {
            return Sent::Unconfirmed(reply);
        }
        if code == "EALIVE" {
            // After a send that may have been delivered, the session holding
            // the id may be this dispatch's (on a service that doesn't
            // replay dispatches): not knowing, it is unconfirmed.
            return if delivered { Sent::Unconfirmed(reply) } else { Sent::AlreadyRunning };
        }
        if !matches!(code.as_str(), "ETIMEOUT" | "ENOCONN" | "EPENDING") {
            let replayed = reply.get("replayed") == Some(&Value::Bool(true));
            return if delivered && !replayed { Sent::Unconfirmed(reply) } else { Sent::Refused(reply) };
        }
        delivered |= maybe_delivered(&reply);
        if std::time::Instant::now() >= deadline {
            return if delivered { Sent::Unconfirmed(reply) } else { Sent::Refused(reply) };
        }
        if code == "ENOCONN" {
            let _ = if quiet {
                crate::daemon_client::ensure_up_quiet(true)
            } else {
                crate::daemon_client::ensure_up(true)
            };
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
}

fn name_generation(name: &str) -> (&str, u32) {
    static NUMBERED: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"^(.*\S) \((\d{1,6})\)$").expect("valid pattern"));
    match NUMBERED.captures(name) {
        Some(found) => (
            found.get(1).map_or(name, |base| base.as_str()),
            found.get(2).and_then(|number| number.as_str().parse().ok()).unwrap_or(1),
        ),
        None => (name, 1),
    }
}

fn job_states() -> Vec<(String, Map<String, Value>)> {
    let Ok(entries) = std::fs::read_dir(crate::config::config_dir().join("jobs")) else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter_map(|id| read_state(&id).map(|state| (id, state)))
        .collect()
}

fn unique_name(name: &str) -> (String, bool) {
    let key = |text: &str| text.trim().to_lowercase();
    let (base, _) = name_generation(name);
    let base_key = key(base);
    let mut taken = std::collections::HashSet::new();
    let mut highest = 1;
    for (_, state) in job_states() {
        let other = state_str(&state, "name");
        if other.is_empty() {
            continue;
        }
        taken.insert(key(other));
        let (other_base, generation) = name_generation(other);
        if key(other_base) == base_key {
            highest = highest.max(generation);
        }
    }
    if !taken.contains(&key(name)) {
        return (name.to_string(), false);
    }
    (highest + 1..)
        .map(|generation| format!("{base} ({generation})"))
        .find(|candidate| !taken.contains(&key(candidate)))
        .map_or_else(|| (name.to_string(), false), |candidate| (candidate, true))
}

fn source_detail(reply: &str) -> String {
    let mut detail = String::with_capacity(reply.len().min(480));
    let mut units = 0;
    let mut space = false;
    for ch in reply.chars() {
        if crate::agent_import::is_js_space(ch) {
            space = !detail.is_empty();
            continue;
        }
        if space {
            if units == 120 {
                break;
            }
            detail.push(' ');
            units += 1;
            space = false;
        }
        if units + ch.len_utf16() > 120 {
            break;
        }
        detail.push(ch);
        units += ch.len_utf16();
    }
    crate::agentview::redact(&detail)
}

pub struct ForkPlan {
    to: Option<PathBuf>,
    briefing: Option<String>,
}

enum LaunchCheckout {
    MainMatches(PathBuf),
    NoRepository,
    Mismatch,
    FolderGone,
}

fn launch_checkout(cwd: &Path, main: &str) -> LaunchCheckout {
    use crate::bash_guards::worktree::paths;
    if let Err(error) = crate::platform::canonicalize(cwd) {
        return if error.kind() == std::io::ErrorKind::NotFound { LaunchCheckout::FolderGone } else { LaunchCheckout::Mismatch };
    }
    let Some(root) = paths::git_root(&cwd.to_string_lossy()) else { return LaunchCheckout::NoRepository };
    let checkout = paths::canonical_root(&root);
    if paths::git_root(&checkout).as_deref() != Some(checkout.as_str()) {
        return LaunchCheckout::Mismatch;
    }
    match crate::platform::canonicalize(main) {
        Ok(real) if real == Path::new(&checkout) => LaunchCheckout::MainMatches(real),
        _ => LaunchCheckout::Mismatch,
    }
}

pub fn fork_plan(cwd: &Path, worktree: Option<&crate::tools::worktree::WorktreeSession>) -> std::result::Result<ForkPlan, String> {
    use crate::bash_guards::worktree::paths;
    let here = cwd.to_string_lossy();
    let to = match worktree {
        Some(session) => Some(session.original_cwd.clone()),
        None if !paths::linked_worktree(&here) => None,
        None => match paths::main_checkout(&here).filter(|main| paths::git_root(main).as_deref() == Some(main.as_str())) {
            None => None,
            Some(main) => {
                let checked = crate::config::growthbook_feature("bot_protected_tengu_abundant_spark") != Some(Value::Bool(false));
                let found = if checked { launch_checkout(cwd, &main) } else { LaunchCheckout::MainMatches(PathBuf::from(&main)) };
                let shown = crate::bg_service::home_relative(&here);
                match found {
                    LaunchCheckout::MainMatches(main) => Some(main),
                    LaunchCheckout::NoRepository => None,
                    LaunchCheckout::Mismatch => return Err(format!(
                        "Couldn't fork \u{2014} {shown} doesn't match the worktree this session started in. If you didn't change it, check it before you start a new session there."
                    )),
                    LaunchCheckout::FolderGone => return Err(format!("Couldn't fork \u{2014} {shown} no longer exists. Start a new session in your main checkout.")),
                }
            }
        },
    };
    let in_place = crate::config::settings_value(cwd, "worktree")
        .and_then(|settings| settings.get("bgIsolation").and_then(Value::as_str).map(|isolation| isolation == "none"))
        .unwrap_or(false);
    let briefing = match &to {
        Some(to) => {
            let source = worktree.map_or_else(|| here.to_string(), |session| session.worktree_path.display().to_string());
            let branch = worktree.map(|session| session.worktree_branch.as_str()).filter(|branch| !branch.is_empty());
            let named = branch.map(|branch| format!(" (branch {branch})")).unwrap_or_default();
            let advice = if in_place {
                String::new()
            } else {
                let base = branch.map(|branch| format!(
                    ", and if the task builds on the original's work, base your new branch on {branch} rather than checking that branch out (it stays checked out in the original's worktree)"
                )).unwrap_or_default();
                format!("; before making code changes, create a new worktree of your own with EnterWorktree instead of reusing the original's{base}")
            };
            Some(format!(
                "This conversation was forked out of {source}{named}, a linked worktree the original session is still working in \u{2014} never edit files, run commands, or enter that worktree with EnterWorktree. You are in {}{advice}.",
                to.display()
            ))
        }
        None if paths::git_root(&here).is_none() || paths::linked_worktree(&here) || in_place => None,
        None => Some(format!(
            "This conversation was forked from a session that is still working in this checkout ({here}). Before making code changes, create a new worktree of your own with EnterWorktree so your edits don't land where the original session is editing."
        )),
    };
    Ok(ForkPlan { to, briefing })
}

fn with_briefing(flags: Vec<String>, briefing: &str) -> Vec<String> {
    let join = |value: &str| match value {
        "" => briefing.to_string(),
        value if value.contains(briefing) => value.to_string(),
        value => format!("{value}\n\n{briefing}"),
    };
    let mut out = Vec::with_capacity(flags.len() + 2);
    let mut joined = false;
    let mut flags = flags.into_iter();
    while let Some(flag) = flags.next() {
        if !joined && flag == "--append-system-prompt" {
            if let Some(value) = flags.next() {
                out.extend([flag, join(&value)]);
                joined = true;
                continue;
            }
        } else if let Some(value) = flag.strip_prefix("--append-system-prompt=").filter(|_| !joined) {
            out.push(format!("--append-system-prompt={}", join(value)));
            joined = true;
            continue;
        }
        out.push(flag);
    }
    if !joined {
        out.extend(["--append-system-prompt".to_string(), briefing.to_string()]);
    }
    out
}

const FORK_SNAPSHOT: &str = "parent-transcript.jsonl";

fn fork_parent(text: &str) -> Option<String> {
    let mut parent = None;
    let mut conversation = false;
    for line in text.lines() {
        let Ok(row) = serde_json::from_str::<Value>(line) else { continue };
        let kind = row.get("type").and_then(Value::as_str);
        if !matches!(kind, Some("user" | "assistant" | "attachment" | "system"))
            || row.get("isSidechain").and_then(Value::as_bool) == Some(true)
        {
            continue;
        }
        if row.pointer("/attachment/type").and_then(Value::as_str) == Some("hook_success")
            && row.pointer("/attachment/content").is_none_or(|content| content.as_str().is_some_and(str::is_empty) || content.is_null())
            && row.pointer("/attachment/stdout").and_then(Value::as_str).is_none_or(|out| out.trim().is_empty())
            && row.pointer("/attachment/stderr").and_then(Value::as_str).is_none_or(|err| err.trim().is_empty())
        {
            continue;
        }
        let Some(uuid) = row.get("uuid").and_then(Value::as_str) else { continue };
        parent = Some(uuid.to_string());
        conversation |= matches!(kind, Some("user" | "assistant"));
    }
    parent.filter(|_| conversation)
}

fn fork_exchange(text: &str, question: &str, answer: &str, session: &str, cwd: &Path) -> [Value; 2] {
    let mut parent = fork_parent(text);
    [("user", question), ("assistant", answer)].map(|(role, content)| {
        let uuid = Uuid::new_v4().to_string();
        let row = json!({
            "type": role, "message": {"role": role, "content": [{"type": "text", "text": content}]},
            "uuid": uuid, "parentUuid": parent, "isSidechain": false, "sessionId": session,
            "cwd": cwd, "timestamp": crate::transcript::now_iso(), "version": crate::config::VERSION,
            "userType": "external", "entrypoint": crate::transcript::entrypoint()
        });
        parent = Some(uuid);
        row
    })
}

fn fork_briefing_row(text: &str, briefing: &str, source_session_id: &str, cwd: &Path) -> Option<Value> {
    let parent = fork_parent(text)?;
    let mut row = json!({
        "parentUuid": parent,
        "isSidechain": false,
        "attachment": {"type": "fork_briefing", "text": briefing},
        "type": "attachment",
        "uuid": Uuid::new_v4().to_string(),
        "timestamp": crate::transcript::now_iso(),
        "rendered": [{"content": format!("<system-reminder>\n{}\n</system-reminder>", crate::agent::escape_reminder_tags(briefing))}],
        "renderedRole": "user",
    });
    if let Some(kind) = crate::runtime_env::var("CLAUDE_CODE_SESSION_KIND").ok().filter(|kind| matches!(kind.as_str(), "bg" | "daemon" | "daemon-worker")) {
        row["sessionKind"] = json!(kind);
    }
    row["userType"] = json!("external");
    row["entrypoint"] = json!(crate::transcript::entrypoint());
    row["cwd"] = json!(cwd.display().to_string());
    row["sessionId"] = json!(source_session_id);
    row["version"] = json!(crate::config::VERSION);
    Some(row)
}

fn write_fork_snapshot(dir: &Path, transcript: &Path, text: &str, required: &[Value], row: Option<&Value>) -> std::io::Result<PathBuf> {
    use crate::platform::OpenOptionsExt;
    let path = dir.join(FORK_SNAPSHOT);
    std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path)?.write_all(text.as_bytes())?;
    crate::session::copy_safety_audit(transcript, &path)?;
    if !required.is_empty() {
        let lines: Vec<String> = required.iter().map(Value::to_string).collect();
        let appended = std::fs::OpenOptions::new().append(true).open(&path)
            .and_then(|mut file| file.write_all(format!("\n{}\n", lines.join("\n")).as_bytes()));
        if let Err(error) = appended {
            crate::skills::debug_log_at("ERROR", &format!("[bg] fork point not written to snapshot: {error}"));
            return Err(std::io::Error::other("the fork point could not be written to the snapshot"));
        }
    }
    if let Some(row) = row {
        let appended = std::fs::OpenOptions::new().append(true).open(&path)
            .and_then(|mut file| file.write_all(format!("\n{row}\n").as_bytes()));
        if let Err(error) = appended {
            crate::skills::debug_log_at("WARN", &format!("[bg] fork briefing not written to snapshot: {error}"));
        }
    }
    Ok(path)
}

pub(crate) fn owned_fork_snapshot(path: &Path) -> std::result::Result<String, String> {
    let refuse = || format!("{} is not a fork snapshot", path.display());
    let short = path.parent().filter(|_| path.file_name().and_then(|name| name.to_str()) == Some(FORK_SNAPSHOT))
        .and_then(|dir| dir.file_name()).and_then(|name| name.to_str()).ok_or_else(refuse)?;
    if short.len() != 8 || !short.bytes().all(|byte| byte.is_ascii_hexdigit()) || job_dir(short).join(FORK_SNAPSHOT) != path {
        return Err(refuse());
    }
    let meta = std::fs::symlink_metadata(path).map_err(|_| refuse())?;
    if !meta.file_type().is_file() || !crate::platform::owned_by_euid(&meta) {
        return Err(refuse());
    }
    Ok(path.display().to_string())
}

pub(crate) fn fork_source(path: &Path, cwd: &Path) -> std::result::Result<String, String> {
    owned_fork_snapshot(path).or_else(|_| owned_transcript(path, cwd))
}

pub fn background_session(handoff: &Handoff) -> std::result::Result<Backgrounded, HandoffError> {
    *HANDED_FOLDER.lock().unwrap_or_else(|error| error.into_inner()) = Some(handoff.cwd.clone());
    start_background(handoff, None, None)
}

static HANDED_FOLDER: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

pub(crate) fn handed_folder() -> Option<PathBuf> {
    HANDED_FOLDER.lock().unwrap_or_else(|error| error.into_inner()).clone()
}

pub fn fork_session(handoff: &Handoff, plan: ForkPlan) -> std::result::Result<Backgrounded, HandoffError> {
    start_background(handoff, Some(plan), None)
}

pub(crate) fn fork_answered(handoff: &Handoff, plan: ForkPlan, question: &str, answer: &str) -> std::result::Result<Backgrounded, HandoffError> {
    start_background(handoff, Some(plan), Some((question, answer)))
}

fn start_background(handoff: &Handoff, fork: Option<ForkPlan>, exchange: Option<(&str, &str)>) -> std::result::Result<Backgrounded, HandoffError> {
    if let Some(reason) = delegated_background_refusal() {
        return Err(reason.to_string().into());
    }
    let (to, briefing) = fork.map_or((None, None), |plan| (plan.to, plan.briefing));
    let cwd = to.as_deref().unwrap_or(&handoff.cwd);
    let cwd_text = cwd.display().to_string();
    if !cwd.is_absolute() || !cwd.is_dir() {
        return Err(format!("Couldn't background \u{2014} {cwd_text} no longer exists").into());
    }
    if !crate::config::project_trusted(cwd) {
        return Err(untrusted_message(&cwd_text).into());
    }
    let source_id = owned_transcript(&handoff.transcript, &handoff.cwd).map_err(|error| format!("Couldn't background \u{2014} {error}"))?;
    if handoff.source_session_id.parse::<Uuid>().ok().map(|id| id.to_string()) != Some(source_id.clone()) {
        return Err(format!("Couldn't background \u{2014} {} is not session {}", handoff.transcript.display(), handoff.source_session_id).into());
    }
    if handoff.flag_args.iter().any(|flag| flag == "--reply-on-resume") {
        return Err(String::from("Couldn't background \u{2014} --reply-on-resume is set by the handoff").into());
    }
    check_worker_flags(&handoff.flag_args, false).map_err(|error| format!("Couldn't background \u{2014} {error}"))?;
    let mut respawn_flags = Vec::new();
    if handoff.reply_on_resume {
        respawn_flags.push("--reply-on-resume".to_string());
    }
    let snapshot = if handoff.keep_parent {
        crate::session::unresolved_safety(&handoff.transcript).map_err(|error| format!("Couldn't fork \u{2014} {error}"))?;
        let mut text = std::fs::read_to_string(&handoff.transcript).map_err(|error| format!("Couldn't fork \u{2014} {error}"))?;
        let here = std::env::current_dir().unwrap_or_else(|_| handoff.cwd.clone());
        if let Some((question, answer)) = exchange {
            for row in fork_exchange(&text, question, answer, &source_id, &here) {
                text.push('\n');
                text.push_str(&row.to_string());
            }
            text.push('\n');
        }
        let row = briefing.as_deref().and_then(|briefing| fork_briefing_row(&text, briefing, &source_id, &here));
        Some((text, row))
    } else {
        None
    };
    if let Some((_, row)) = &snapshot {
        let kept = without_channels(&handoff.flag_args);
        respawn_flags.extend(match briefing.as_deref().filter(|_| row.is_none()) {
            Some(briefing) => with_briefing(kept, briefing),
            None => kept,
        });
    } else {
        respawn_flags.extend(handoff.flag_args.iter().cloned());
    }
    let prompt = handoff.prompt.as_deref().map(str::trim).filter(|prompt| !prompt.is_empty());
    let mut flag_args = respawn_flags.clone();
    if let Some(prompt) = prompt {
        flag_args.extend(["--".to_string(), prompt.to_string()]);
    }
    if let Err(reason) = crate::daemon_client::ensure_up_quiet(true) {
        return Err(format!(
            "Couldn't reach the {} ({reason}){}",
            crate::daemon_client::service_name(),
            crate::daemon_cli::hint("status")
        )
        .into());
    }
    // The fork's id names its job: a fresh one whose job folder and
    // conversation do not exist yet, the folder taken by creating it.
    let jobs = crate::config::config_dir().join("jobs");
    create_private_dirs(&jobs).map_err(|error| format!("Couldn't background \u{2014} creating {}: {error}", jobs.display()))?;
    let project = crate::config::project_dir(cwd);
    let (session_id, short) = (0..16)
        .find_map(|_| {
            let session_id = Uuid::new_v4().to_string();
            let short: String = session_id.chars().take(8).collect();
            if project.join(format!("{session_id}.jsonl")).exists() {
                return None;
            }
            create_private_dir(&job_dir(&short)).ok().map(|()| (session_id, short))
        })
        .ok_or_else(|| "Couldn't background \u{2014} no free job id".to_string())?;
    let dir = job_dir(&short);
    let fail = |error: String| -> std::result::Result<Backgrounded, HandoffError> {
        let _ = remove_job_files(&dir);
        Err(HandoffError::Refused(error))
    };
    if let Err(error) = create_private_dir(&dir.join("tmp")).and_then(|()| create_timeline(&short)) {
        return fail(format!("Couldn't background \u{2014} creating the job: {error}"));
    }
    let snapshot = match &snapshot {
        Some((text, row)) => {
            let required: Vec<Value> = handoff.resume_at_leaf.iter()
                .map(|leaf| json!({"type": "last-prompt", "sessionId": source_id, "leafUuid": leaf, "explicit": true}))
                .collect();
            match write_fork_snapshot(&dir, &handoff.transcript, text, &required, row.as_ref()) {
                Ok(path) => Some(path),
                Err(error) => return fail(format!("Couldn't fork \u{2014} {error}")),
            }
        }
        None => None,
    };
    let same_folder = std::env::current_dir().is_ok_and(|here| here == cwd);
    let provider_env = crate::bg_env::dispatch_env(same_folder, true);
    let restrictions = crate::bg_env::restriction_env();
    let mut env = overlay_restrictions(&provider_env, &restrictions);
    pin_config_dir(&mut env, false);
    pin_dispatch_credential(&mut env, true);
    for (key, value) in &handoff.extra_env {
        env.insert(key.clone(), json!(value));
    }
    if !handoff.keep_parent {
        env.insert("CLAUDE_BG_ISOLATION".into(), json!("none"));
    }
    let name = handoff.name.as_deref().map(str::trim).filter(|name| !name.is_empty()).map(unique_name);
    // A `/fork` copy resumes its snapshot (`--resume <snapshot>`), and so
    // does a restart before its first request saved the copy.
    let transcript = snapshot.as_deref().unwrap_or(&handoff.transcript).display().to_string();
    let now = now_iso();
    let mut state = Map::new();
    for (key, value) in [
        ("state", json!("working")),
        ("detail", handoff.source_reply.as_deref().map_or_else(|| json!(format!("(idle \u{2014} {NEEDS_PROMPT})")), |reply| json!(source_detail(reply)))),
        ("tempo", json!("blocked")),
        ("needs", json!(NEEDS_PROMPT)),
        ("inFlight", json!({"tasks": 0, "queued": 0, "kinds": []})),
        ("output", Value::Null),
        ("children", Value::Null),
        ("linkScanOffset", json!(0)),
        ("template", json!("bg")),
        ("respawnFlags", json!(respawn_flags)),
        ("bgIsolation", json!(if handoff.keep_parent { "default" } else { "none" })),
        ("providerEnv", Value::Object(provider_env)),
        ("interactiveLineage", json!(true)),
        ("intent", json!(handoff.intent)),
    ] {
        state.insert(key.into(), value);
    }
    if !restrictions.is_empty() {
        state.insert("restrictionEnv".into(), Value::Object(restrictions));
    }
    if let Some((name, renumbered)) = &name {
        state.insert("name".into(), json!(name));
        state.insert("nameSource".into(), json!(if *renumbered { "collision" } else { "auto" }));
    }
    for (key, value) in [
        ("sessionId", json!(session_id)),
        ("resumeSessionId", json!(session_id)),
        ("daemonShort", json!(short)),
        ("cwd", json!(cwd_text)),
        // Until the fork's first request saves the conversation it forked
        // into its own transcript, a restart forks again.
        ("forkedFrom", json!(transcript)),
        ("createdAt", json!(now)),
        ("updatedAt", json!(now)),
        ("firstTerminalAt", Value::Null),
        ("backend", json!("daemon")),
    ] {
        state.insert(key.into(), value);
    }
    if let Some(prompt) = prompt {
        state.insert("forkPrompt".into(), json!(prompt));
    }
    if handoff.keep_parent {
        if let Some(boundary) = &handoff.fork_boundary_at {
            state.insert("forkSourceAlive".into(), json!(true));
            state.insert("forkBoundaryAt".into(), json!(boundary));
            state.insert("forkSessionId".into(), json!(session_id));
            state.insert("forkParentSessionId".into(), json!(handoff.source_session_id));
        }
    }
    if let Err(error) = write_state(&short, &state) {
        return fail(format!("Couldn't background \u{2014} recording the job: {error}"));
    }
    if let Some(adopt) = &handoff.adopt {
        if !adopt.is_object() {
            return fail("Couldn't background \u{2014} the carried tasks are malformed".into());
        }
        if let Err(error) = write_private(&dir.join("adopt.json"), adopt) {
            return fail(format!("Couldn't background \u{2014} recording the carried tasks: {error}"));
        }
    }
    let _ = init_pins(&jobs);
    let mut seed = Map::new();
    seed.insert("intent".into(), json!(handoff.intent));
    if let Some((name, _)) = &name {
        seed.insert("name".into(), json!(name));
    }
    let mut dispatch = json!({
        "proto": 1,
        "short": short,
        "nonce": nonce(),
        "sessionId": session_id,
        "createdAt": chrono::Utc::now().timestamp_millis(),
        "source": "slash",
        "cwd": cwd_text,
        "launch": {"mode": "resume", "sessionId": transcript, "fork": true, "flagArgs": flag_args, "restoresTranscript": true},
        "env": env,
        "isolation": "none",
        "respawnFlags": respawn_flags,
        "seed": seed,
        "cols": handoff.cols,
        "rows": handoff.rows,
    });
    if handoff.keep_parent {
        dispatch.as_object_mut().map(|object| object.remove("isolation"));
    }
    match send_dispatch(&dispatch, true) {
        Sent::Started => match await_worker(&short, &session_id) {
            // It ended before it could take the conversation over: the
            // conversation stays here, and its job, which ran nothing, goes.
            // Refused promises nothing will ever start this fork, so the job
            // is only removed while no restart of it is under way or done
            // (its restart lock held, the record still ended, the service
            // holding no process for it); otherwise it is unconfirmed.
            WorkerStart::Died { detail, last } => {
                let why = if last.is_empty() { detail } else { format!("{detail}: {last}") };
                let message = format!("Couldn't background \u{2014} the background session exited as it started ({why})");
                let settled = lock_wake(&short).ok().filter(|_| {
                    read_state(&short).is_some_and(|state| {
                        matches!(state_str(&state, "state"), "done" | "failed")
                            && state.get("workerExited") == Some(&Value::Bool(true))
                            && state_str(&state, "openedSessionId") != session_id
                    })
                        && crate::daemon_client::session_absent(&short)
                });
                match settled {
                    Some(_serial) => fail(message),
                    None => Err(HandoffError::Unconfirmed {
                        message: format!("{message} \u{2014} check `claude agents` for {short}, or resume this conversation with `claude --resume {source_id}`"),
                        short,
                        session_id,
                    }),
                }
            }
            WorkerStart::Ambiguous { detail } => Err(HandoffError::Unconfirmed {
                message: format!(
                    "Couldn't confirm the background session started ({detail}) \u{2014} check `claude agents` for {short}, or resume this conversation with `claude --resume {source_id}`"
                ),
                short,
                session_id,
            }),
            WorkerStart::Up | WorkerStart::Unknown => Ok(Backgrounded { short, session_id }),
        },
        // A refusal while the fork shows it ran (it opened its conversation,
        // its transcript exists, or its host reported its exit) answers some
        // other attempt, say a resend to a service that restarted after the
        // worker opened: this dispatch may well have started it.
        Sent::AlreadyRunning | Sent::Refused(_) if fork_ran(&short, &project.join(format!("{session_id}.jsonl")), &session_id) => {
            Err(HandoffError::Unconfirmed {
                message: format!(
                    "Couldn't confirm the background session started \u{2014} check `claude agents` for {short}, or resume this conversation with `claude --resume {source_id}`"
                ),
                short,
                session_id,
            })
        }
        // Another session under this fresh id is not this one.
        Sent::AlreadyRunning => fail(format!("Couldn't background \u{2014} session {short} is already running")),
        Sent::Refused(reply) => fail(format!("Couldn't background \u{2014} {}", reply_error(&reply))),
        Sent::Unconfirmed(reply) => Err(HandoffError::Unconfirmed {
            message: format!(
                "Couldn't confirm the background session started ({}) \u{2014} check `claude agents` for {short}, or resume this conversation with `claude --resume {source_id}`",
                reply_error(&reply)
            ),
            short,
            session_id,
        }),
    }
}

pub(crate) fn promote_session(session_id: &str, title: &str, cwd: &Path, transcript: &Path) -> std::result::Result<String, String> {
    let short: String = session_id.chars().take(8).collect();
    let jobs = crate::config::config_dir().join("jobs");
    create_private_dirs(&jobs).map_err(|error| format!("creating {}: {error}", jobs.display()))?;
    let dir = job_dir(&short);
    create_private_dir(&dir).map_err(|error| format!("creating {}: {error}", dir.display()))?;
    if let Err(error) = create_private_dir(&dir.join("tmp")).and_then(|()| create_timeline(&short)) {
        let _ = remove_job_files(&dir);
        return Err(format!("creating the job: {error}"));
    }
    let same_folder = std::env::current_dir().is_ok_and(|here| here == cwd);
    let restrictions = crate::bg_env::restriction_env();
    let now = now_iso();
    let mut state = Map::new();
    for (key, value) in [
        ("state", json!("working")),
        ("detail", json!(format!("(idle \u{2014} {NEEDS_PROMPT})"))),
        ("tempo", json!("blocked")),
        ("needs", json!(NEEDS_PROMPT)),
        ("inFlight", json!({"tasks": 0, "queued": 0, "kinds": []})),
        ("output", Value::Null),
        ("children", Value::Null),
        ("linkScanOffset", json!(0)),
        ("linkScanPath", json!(transcript.display().to_string())),
        ("template", json!("bg")),
        ("respawnFlags", json!([])),
        ("bgIsolation", json!("none")),
        ("providerEnv", Value::Object(crate::bg_env::dispatch_env(same_folder, true))),
        ("interactiveLineage", json!(true)),
        ("intent", json!(title)),
        ("name", json!(title)),
        ("sessionId", json!(session_id)),
        ("resumeSessionId", json!(session_id)),
        ("daemonShort", json!(short)),
        ("cwd", json!(cwd.display().to_string())),
        ("createdAt", json!(now)),
        ("updatedAt", json!(now)),
        ("firstTerminalAt", Value::Null),
        ("backend", json!("daemon")),
    ] {
        state.insert(key.into(), value);
    }
    if !restrictions.is_empty() {
        state.insert("restrictionEnv".into(), Value::Object(restrictions));
    }
    if let Err(error) = write_state(&short, &state) {
        let _ = remove_job_files(&dir);
        return Err(error.to_string());
    }
    let _ = init_pins(&jobs);
    Ok(short)
}

pub(crate) fn job_session_ids() -> std::collections::HashSet<String> {
    job_states()
        .into_iter()
        .flat_map(|(_, state)| [state_str(&state, "sessionId").to_string(), state_str(&state, "resumeSessionId").to_string()])
        .filter(|id| !id.is_empty())
        .collect()
}

pub(crate) fn job_exists(short: &str) -> bool {
    read_state(short).is_some()
}

fn fork_ran(short: &str, transcript: &Path, session_id: &str) -> bool {
    transcript.exists()
        || read_state(short).is_some_and(|state| {
            state_str(&state, "openedSessionId") == session_id || state.get("workerExited") == Some(&Value::Bool(true))
        })
}

enum WorkerStart {
    Up,
    Died { detail: String, last: String },
    Ambiguous { detail: String },
    Unknown,
}

const WORKER_START_WAIT: std::time::Duration = std::time::Duration::from_secs(15);

fn await_worker(short: &str, session_id: &str) -> WorkerStart {
    let deadline = std::time::Instant::now() + WORKER_START_WAIT;
    loop {
        if let Some(state) = read_state(short) {
            // Once opened it took the conversation over, however it went on.
            if state_str(&state, "openedSessionId") == session_id {
                return WorkerStart::Up;
            }
            if matches!(state_str(&state, "state"), "done" | "failed" | "stopped") {
                let detail = state_str(&state, "detail").to_string();
                if state.get("workerExited") != Some(&Value::Bool(true)) || state_str(&state, "state") == "stopped" {
                    return WorkerStart::Ambiguous { detail };
                }
                // The ending's timeline record follows its state by a moment.
                std::thread::sleep(std::time::Duration::from_millis(100));
                let last = last_timeline_text(short).lines().last().map(|line| one_line(line)).unwrap_or_default();
                return WorkerStart::Died { detail, last };
            }
        }
        if std::time::Instant::now() >= deadline {
            return WorkerStart::Unknown;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

fn last_timeline_text(id: &str) -> String {
    std::fs::read_to_string(timeline_path(id))
        .ok()
        .and_then(|text| text.lines().filter_map(|line| serde_json::from_str::<Value>(line).ok()).last())
        .and_then(|record| record.get("text").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_default()
}

fn transcript_rows(path: &Path) -> impl Iterator<Item = Value> {
    use std::io::BufRead;
    std::fs::File::open(path)
        .ok()
        .into_iter()
        .flat_map(|file| std::io::BufReader::new(file).lines().map_while(std::result::Result::ok))
        .filter_map(|line| serde_json::from_str::<Value>(&line).ok())
}

fn is_turn(row: &Value) -> bool {
    matches!(row.get("type").and_then(Value::as_str), Some("user" | "assistant"))
}

pub(crate) fn has_conversation(path: &Path) -> bool {
    transcript_rows(path).any(|row| is_turn(&row))
}

fn conversation_saved_in(state: &Map<String, Value>, transcript: &Path) -> bool {
    if state_str(state, "forkedFrom").is_empty() {
        return has_conversation(transcript);
    }
    transcript_rows(transcript).any(|row| {
        row.get("type").and_then(Value::as_str) == Some("api-request") && row.get("isSidechain") != Some(&Value::Bool(true))
    })
}

pub(crate) fn conversation_saved(id: &str, transcript: &Path) -> bool {
    read_state(id).is_some_and(|state| conversation_saved_in(&state, transcript))
}

pub(crate) fn fresh_fork_id(cwd: &Path) -> String {
    let project = crate::config::project_dir(cwd);
    loop {
        let id = Uuid::new_v4().to_string();
        if !project.join(format!("{id}.jsonl")).exists() {
            return id;
        }
    }
}

const FORK_ID_KEYS: &[&str] = &["sessionId", "resumeSessionId", "linkScanOffset", "priorSessionIds"];

pub(crate) fn record_fork_id(id: &str, session_id: &str) -> Option<Map<String, Value>> {
    let (before, _) = update_state(id, |state| {
        let previous = state_str(state, "sessionId").to_string();
        let mut prior: Vec<Value> = state.get("priorSessionIds").and_then(Value::as_array).cloned().unwrap_or_default();
        if !previous.is_empty() && !prior.iter().any(|known| known.as_str() == Some(previous.as_str())) {
            prior.push(json!(previous));
        }
        state.insert("priorSessionIds".into(), Value::Array(prior));
        state.insert("sessionId".into(), json!(session_id));
        state.insert("resumeSessionId".into(), json!(session_id));
        state.insert("linkScanOffset".into(), json!(0));
        true
    })?;
    Some(before)
}

pub(crate) fn restore_fork_ids(id: &str, session_id: &str, before: &Map<String, Value>) {
    update_state(id, |state| {
        if state_str(state, "sessionId") != session_id {
            return false;
        }
        for key in FORK_ID_KEYS {
            match before.get(*key) {
                Some(value) => state.insert((*key).into(), value.clone()),
                None => state.remove(*key),
            };
        }
        true
    });
}

pub fn session_in_background(session_id: &str) -> Option<String> {
    job_states().into_iter().find_map(|(id, state)| {
        let prior = state
            .get("priorSessionIds")
            .and_then(Value::as_array)
            .is_some_and(|ids| ids.iter().any(|known| known.as_str() == Some(session_id)));
        let ours = prior || [state_str(&state, "sessionId"), state_str(&state, "resumeSessionId")].contains(&session_id);
        // Running by its lifecycle: a live session its classifier called
        // done still holds the conversation.
        (ours && !worker_ended(&id, &state)).then_some(id)
    })
}

pub enum HeldResume {
    Opened(i32),
    Refused(String),
}

#[derive(Debug, PartialEq)]
enum HeldOpen {
    NotOpenable,
    Undelivered { detail: String, delivery: Delivery },
    OpenFailed { detail: String, prompt_sent: bool },
}

#[derive(Debug, PartialEq)]
enum Delivery {
    Queued,
    Unconfirmed,
    Failed,
}

pub(crate) fn background_holder(session_id: &str) -> Option<Option<String>> {
    let holder = crate::agentview::session_holders(session_id).into_iter().find(|holder| !holder.interactive)?;
    Some(holder.job.filter(|job| {
        valid_job_id(job)
            && read_state(job).is_some_and(|state| {
                [state_str(&state, "sessionId"), state_str(&state, "resumeSessionId")]
                    .iter()
                    .any(|id| !id.is_empty() && id.eq_ignore_ascii_case(session_id))
            })
    }))
}

pub fn resume_held(session_id: &str, title: Option<&str>, prompt: Option<&str>) -> Option<HeldResume> {
    let job = background_holder(session_id)?;
    let opened = match &job {
        Some(job) => open_held(job, prompt),
        None => Err(HeldOpen::NotOpenable),
    };
    Some(match opened {
        Ok(code) => HeldResume::Opened(code),
        Err(handoff) => HeldResume::Refused(held_refusal(title, job.as_deref(), &handoff, true)),
    })
}

pub(crate) fn held_refusal_in_session(title: Option<&str>, job: Option<&str>) -> String {
    held_refusal(title, job, &HeldOpen::NotOpenable, false)
}

pub(crate) fn quoted_title(title: &str) -> String {
    let plain: String = title
        .chars()
        .filter(|c| !c.is_control())
        .map(|c| if matches!(c, '"' | '\u{2BA}' | '\u{2EE}' | '\u{5F4}' | '\u{201C}'..='\u{201F}' | '\u{2033}' | '\u{2036}' | '\u{301D}'..='\u{301F}' | '\u{FF02}') { '\'' } else { c })
        .collect();
    format!("\"{}\"", crate::scheduled_firing::truncate_width(&plain, 60))
}

fn held_refusal(title: Option<&str>, job: Option<&str>, handoff: &HeldOpen, can_fork: bool) -> String {
    let named = title.map(quoted_title);
    let outcome = match handoff {
        HeldOpen::NotOpenable => String::new(),
        HeldOpen::Undelivered { delivery: Delivery::Queued, .. } => " Your prompt was saved and will be sent to it when you next restart it.".into(),
        HeldOpen::Undelivered { detail, delivery: Delivery::Unconfirmed } => format!(" Your prompt may not have reached it: {detail}."),
        HeldOpen::Undelivered { detail, delivery: Delivery::Failed } => format!(" Your prompt was not sent to it: {detail}."),
        HeldOpen::OpenFailed { detail, prompt_sent: true } => format!(" Your prompt was sent to it, but it could not be opened here: {detail}."),
        HeldOpen::OpenFailed { detail, prompt_sent: false } => format!(" It could not be opened here: {detail}."),
    };
    let (at, run) = match job {
        Some(job) => (format!(" ({job})"), format!("Run `claude attach {job}` to open it, or `claude stop {job}` first to resume it here.")),
        None => (String::new(), "Run `claude agents` to find it and open it, or stop it there first to resume it here.".into()),
    };
    let fork = if can_fork { " Add --fork-session to branch off a copy instead." } else { "" };
    format!("{} is running in the background{at}.{outcome} {run}{fork}", named.as_deref().unwrap_or("That session"))
}

fn open_held(job: &str, prompt: Option<&str>) -> std::result::Result<i32, HeldOpen> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal()
        || matches!(crate::runtime_env::var("CLAUDE_CODE_SESSION_KIND").as_deref(), Ok("bg" | "daemon" | "daemon-worker"))
    {
        return Err(HeldOpen::NotOpenable);
    }
    let dim = |line: String| {
        if crate::daemon_client::color_level(true) > 0 {
            println!("\x1b[2m{line}\x1b[22m");
        } else {
            println!("{line}");
        }
    };
    let prompt = prompt.filter(|text| !text.trim().is_empty());
    if let Some(text) = prompt {
        held_prompt_check(text, read_state(job).as_ref())?;
        dim(format!("Sending your prompt to the background session ({job})\u{2026}"));
        send_held_prompt(job, text)?;
        dim(format!("Sent your prompt to the background session ({job}); opening it\u{2026}"));
    } else {
        dim(format!("Opening the background session ({job})\u{2026}"));
    }
    attach_impl(job, false).map_err(|detail| HeldOpen::OpenFailed { detail, prompt_sent: prompt.is_some() })
}

fn held_prompt_check(text: &str, state: Option<&Map<String, Value>>) -> std::result::Result<(), HeldOpen> {
    let start = text.trim_start();
    if let Some(mark) = ['!', '/'].into_iter().find(|mark| start.starts_with(*mark)) {
        return Err(HeldOpen::Undelivered { detail: format!("a prompt starting with {mark} would run as a command there"), delivery: Delivery::Failed });
    }
    if state.and_then(|state| state.get("block")).is_some_and(|block| !block.is_null()) {
        return Err(HeldOpen::Undelivered { detail: "it is waiting on your answer to a question".into(), delivery: Delivery::Failed });
    }
    Ok(())
}

fn send_held_prompt(job: &str, text: &str) -> std::result::Result<(), HeldOpen> {
    let response = crate::daemon_client::reply_with_ensure(job, text, true);
    held_reply_outcome(job, text, &response, |job, text| queue_reply(job, text))
}

fn held_reply_outcome(job: &str, text: &str, response: &Value, queue: impl FnOnce(&str, &str) -> bool) -> std::result::Result<(), HeldOpen> {
    if response.get("ok") == Some(&Value::Bool(true)) {
        reply_delivered(job, text);
        return Ok(());
    }
    const SAVED: &str = " \u{2014} your message was saved and will be sent when you next restart this session";
    let connected = response.get("connected") == Some(&Value::Bool(true));
    let code = response.get("code").and_then(Value::as_str).unwrap_or_default();
    let error = response.get("error").and_then(Value::as_str).unwrap_or("no reply");
    let (detail, queued, reached_service) = match code {
        "ESKEW" => (error.to_string(), false, false),
        "ENOJOB" => ("it is no longer running".to_string(), false, false),
        "ENOCONN" if crate::bg_service::roster_lists(job) && crate::bg_service::roster_host_gone(job) == Some(true) => {
            ("it is no longer running".to_string(), false, false)
        }
        "ENOCONN" | "ETIMEOUT" => {
            let queued = code == "ENOCONN" && !connected && queue(job, text);
            if connected {
                ("its background service didn't answer".to_string(), queued, true)
            } else {
                (format!("its background service didn't answer{}", if queued { SAVED } else { "" }), queued, false)
            }
        }
        _ => {
            let queued = !connected && queue(job, text);
            (format!("Couldn't send your message \u{2014} {error}{}", if queued { SAVED } else { "" }), queued, false)
        }
    };
    let delivery = if queued {
        Delivery::Queued
    } else if reached_service {
        Delivery::Unconfirmed
    } else {
        Delivery::Failed
    };
    Err(HeldOpen::Undelivered { detail, delivery })
}

fn respawn_flag_filter(flags: &[String]) -> Vec<String> {
    let mut kept = Vec::new();
    let mut index = 0;
    while index < flags.len() {
        let flag = flags[index].as_str();
        if flag == "--" {
            kept.extend(flags[index..].iter().cloned());
            break;
        }
        if flag.starts_with("--environment=") || flag.starts_with("--pool=") {
            index += 1;
            continue;
        }
        if flag == "--environment" || flag == "--pool" {
            index += match flags.get(index + 1) {
                Some(value) if !value.starts_with('-') => 2,
                _ => 1,
            };
            continue;
        }
        kept.push(flags[index].clone());
        index += 1;
    }
    kept
}

pub(crate) fn saved_launch_flags(flags: &[String]) -> std::result::Result<Vec<String>, String> {
    let redirect = flags.iter()
        .take_while(|flag| flag.as_str() != "--")
        .map(|flag| flag.split_once('=').map_or(flag.as_str(), |(name, _)| name))
        .find(|name| matches!(*name, "--resume" | "-r" | "--continue" | "-c" | "--fork-session" | "--session-id"));
    if redirect.is_some() {
        return Err("that job's saved flags would change the conversation it resumes".into());
    }
    Ok(respawn_flag_filter(flags))
}

fn job_flags(state: &Map<String, Value>) -> std::result::Result<Vec<String>, String> {
    let flags: Vec<String> = match state.get("respawnFlags") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(items)) if items.iter().all(Value::is_string) => {
            items.iter().filter_map(Value::as_str).map(str::to_string).collect()
        }
        Some(_) => return Err("Can't respawn \u{2014} that job's launch flags are unreadable".into()),
    };
    saved_launch_flags(&flags).map_err(|error| format!("Can't respawn \u{2014} {error}"))
}

struct Wake {
    dispatch: Value,
    fork_id: Option<String>,
    resumes: Option<String>,
}

pub(crate) const RUNNING_IN_ANOTHER_TERMINAL: &str = "Can't open \u{2014} this session is running in another terminal";

fn resume_conflict(id: &str, holders: &[crate::agentview::Holder]) -> Option<&'static str> {
    let others: Vec<&crate::agentview::Holder> = holders.iter().filter(|holder| holder.job.as_deref() != Some(id)).collect();
    let holder = others.iter().find(|holder| holder.interactive).or(others.first())?;
    Some(if holder.interactive {
        RUNNING_IN_ANOTHER_TERMINAL
    } else {
        "This conversation is already open in another running Claude session \u{2014} use that one, or close it and try again"
    })
}

pub(crate) fn held_in_terminal(id: &str) -> bool {
    let Some(state) = read_state(id) else { return false };
    let session = [state_str(&state, "resumeSessionId"), state_str(&state, "sessionId")].into_iter().find(|value| !value.is_empty());
    session.is_some_and(|session| crate::agentview::session_holders(session).iter().any(|holder| holder.interactive))
}

fn plan_wake(id: &str, initial_prompt: Option<&str>) -> std::result::Result<Wake, String> {
    let Some(state) = read_state(id) else {
        return Err("Can't respawn \u{2014} that job's saved state is missing".into());
    };
    let cwd = state_str(&state, "cwd").to_string();
    if !crate::config::project_trusted(Path::new(&cwd)) {
        return Err(untrusted_message(&cwd));
    }
    // A process whose host was lost may still run it: starting another
    // would run the conversation twice.
    if state.get("workerLost") == Some(&Value::Bool(true)) && !worker_gone(&state) {
        let pid = state.get("workerPid").and_then(Value::as_u64).map_or_else(|| "unknown".to_string(), |pid| pid.to_string());
        return Err(format!("Can't respawn \u{2014} its earlier process (pid {pid}) may still be running; stop it first"));
    }
    let flags = job_flags(&state)?;
    let queued = queued_reply(&state);
    if queued != state.get("queuedPrompt").and_then(Value::as_str) {
        crate::skills::debug_log_at("WARN", &format!("bg: respawn of {id} \u{2014} the saved reply starts with / or !, so no restart sends it"));
    }
    let prompt = initial_prompt.or(queued);
    let with_prompt = |mut args: Vec<String>, fallback: &str| {
        if let Some(text) = prompt.filter(|prompt| !prompt.is_empty()).or(Some(fallback).filter(|text| !text.is_empty())) {
            args.extend(["--".to_string(), text.to_string()]);
        }
        args
    };
    let mut session_id = [state_str(&state, "resumeSessionId"), state_str(&state, "sessionId")]
        .into_iter()
        .find(|value| !value.is_empty())
        .unwrap_or_default()
        .to_string();
    let transcript = crate::config::project_dir(Path::new(&cwd)).join(format!("{session_id}.jsonl"));
    let forked_from = state_str(&state, "forkedFrom");
    let mut fork_id = None;
    let mut resumes = None;
    let launch = if conversation_saved_in(&state, &transcript) {
        resumes = Some(session_id.clone());
        json!({"mode": "resume", "sessionId": session_id, "transcriptPath": transcript, "fork": false, "flagArgs": with_prompt(flags.clone(), ""), "restoresTranscript": true})
    } else if !forked_from.is_empty() {
        fork_source(Path::new(forked_from), Path::new(&cwd)).map_err(|error| format!("Can't respawn \u{2014} {error}"))?;
        if transcript.exists() {
            session_id = fresh_fork_id(Path::new(&cwd));
            fork_id = Some(session_id.clone());
        }
        let flag_args = with_prompt(flags.clone(), state_str(&state, "forkPrompt"));
        json!({"mode": "resume", "sessionId": forked_from, "fork": true, "flagArgs": flag_args, "restoresTranscript": true})
    } else {
        if transcript.is_file() && !crate::session::transcript_has_content(&transcript) {
            crate::session::quarantine_job_transcript(&transcript);
        }
        let mut args = vec!["--session-id".to_string(), session_id.clone()];
        args.extend(flags.iter().cloned());
        args.extend(["--".to_string(), wake_prompt(&state, prompt).to_string()]);
        json!({"mode": "prompt", "args": args, "restoresTranscript": false})
    };
    let same_folder = std::env::current_dir().is_ok_and(|here| here == Path::new(&cwd));
    let (provider_env, fresh) = match state.get("providerEnv") {
        Some(Value::Object(saved)) => (saved.clone(), false),
        _ => (crate::bg_env::dispatch_env(same_folder, false), true),
    };
    let mut env = match state.get("restrictionEnv") {
        Some(Value::Object(restrictions)) => overlay_restrictions(&provider_env, restrictions),
        _ => provider_env,
    };
    pin_config_dir(&mut env, !fresh);
    if fresh {
        pin_dispatch_credential(&mut env, same_folder);
    }
    let mut dispatch = json!({
        "proto": 1,
        "short": id,
        "nonce": nonce(),
        "sessionId": session_id,
        "createdAt": chrono::Utc::now().timestamp_millis(),
        "source": "fleet",
        "cwd": cwd,
        "launch": launch,
        "env": env,
        "respawnFlags": flags,
        "seed": {"intent": state_str(&state, "intent"), "name": state_str(&state, "name")},
    });
    if state_str(&state, "bgIsolation") == "none" {
        dispatch["isolation"] = json!("none");
    }
    Ok(Wake { dispatch, fork_id, resumes })
}

pub(crate) fn lock_wake(id: &str) -> std::result::Result<JobLock, String> {
    lock_job(id, ".wake.lock").ok_or_else(|| "Can't respawn \u{2014} that job's saved state is missing".into())
}

fn wake_prompt<'a>(state: &'a Map<String, Value>, prompt: Option<&'a str>) -> &'a str {
    // A resumed session's intent labels the row, not a request to repeat.
    let previous = state_str(state, "resumeSessionId");
    prompt.unwrap_or_else(|| if !previous.is_empty() && previous != state_str(state, "sessionId") { "" } else { state_str(state, "intent") })
}

pub(crate) const SIDECAR_WAIT: std::time::Duration = std::time::Duration::from_millis(3500);

fn prepare_wake(id: &str) -> Result<JobLock, String> {
    let serial = lock_wake(id)?;
    let Some(state) = read_state(id) else { return Ok(serial) };
    if records_no_process(&state) && crate::agentview::live_job_session(id) && host_held(id) == Some(false) {
        let expected = identity_in(&job_dir(id), &state).map_err(|error| error.to_string())?;
        if crate::bg_service::roster_lists(id) {
            return Err("the job has changed".into());
        }
        let pid = signal_sidecar(&crate::config::config_dir(), id, &state)?;
        let deadline = std::time::Instant::now() + SIDECAR_WAIT;
        while crate::platform::process_exists(pid as i32) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        if job_identity(id).as_ref() != Some(&expected) {
            return Err("Can't respawn \u{2014} the session changed".into());
        }
        create_private_dirs(&job_dir(id).join("tmp")).map_err(|error| error.to_string())?;
    }
    Ok(serial)
}

fn wake(id: &str) -> Result<(), String> {
    let _serial = prepare_wake(id)?;
    wake_locked(id, None)
}

fn signal_sidecar(root: &Path, id: &str, state: &Map<String, Value>) -> Result<u32, String> {
    let failure = "session may still be running";
    let entries = std::fs::read_dir(root.join("sessions")).map_err(|_| failure)?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") { continue; }
        let Ok(meta) = path.symlink_metadata() else { continue };
        if !meta.is_file() || !crate::platform::owned_by_euid(&meta) || !crate::platform::mode_clear(&meta, 0o022) {
            continue;
        }
        let Some(session) = std::fs::read(&path).ok().and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok()) else { continue };
        if session["kind"] != "bg" || session["jobId"] != id { continue; }
        let Some(pid) = session["pid"].as_u64().and_then(|pid| u32::try_from(pid).ok()) else { continue };
        let Some(started) = session["startedAt"].as_u64() else { continue };
        let Some(sid) = session["sessionId"].as_str().filter(|sid| !sid.is_empty()) else { continue };
        if path.file_stem().and_then(|s| s.to_str()).and_then(|s| s.parse::<u32>().ok()) != Some(pid)
            || ![state_str(state, "sessionId"), state_str(state, "resumeSessionId")].contains(&sid)
            || session["pidDomain"].as_str().is_some_and(|domain| domain != crate::peer::pid_domain())
        {
            continue;
        }
        if crate::bg_service::signal_session(pid, started, session["procStart"].as_str()) {
            return Ok(pid);
        }
    }
    Err(failure.into())
}

pub(crate) fn stop_sidecar(id: &str, expected: &JobIdentity) -> Result<u32, String> {
    let _serial = lock_wake(id)?;
    let state = read_state(id).ok_or("the job has changed")?;
    if !records_no_process(&state) || job_identity(id).as_ref() != Some(expected)
        || host_held(id) != Some(false) || crate::bg_service::roster_lists(id)
    {
        return Err("the job has changed".into());
    }
    signal_sidecar(&crate::config::config_dir(), id, &state)
}

pub(crate) fn wake_with_prompt(id: &str, prompt: &str) -> std::result::Result<(), String> {
    let _serial = lock_wake(id)?;
    wake_locked(id, Some(prompt))
}

fn wake_locked(id: &str, initial_prompt: Option<&str>) -> std::result::Result<(), String> {
    let plan = plan_wake(id, initial_prompt)?;
    // A conversation another live session holds is not resumed beside it;
    // the reply the restart would have sent is kept for the next one.
    if let Some(refusal) = plan.resumes.as_deref().and_then(|session| resume_conflict(id, &crate::agentview::session_holders(session))) {
        if let Some(prompt) = initial_prompt {
            queue_reply(id, prompt);
        }
        return Err(refusal.to_string());
    }
    // The record names the new fork before it can start, so a session
    // whose start is never confirmed is still found under its id.
    let before = match &plan.fork_id {
        Some(fork_id) => Some(record_fork_id(id, fork_id).ok_or("Can't respawn \u{2014} couldn't record the job's new session")?),
        None => None,
    };
    let undo = || {
        if let (Some(fork_id), Some(before)) = (&plan.fork_id, &before) {
            restore_fork_ids(id, fork_id, before);
        }
    };
    let Some((waking_before, waking_written)) = update_state(id, |state| {
        state.remove("stopRequested");
        waking_record(state);
        true
    }) else {
        undo();
        return Err("Can't respawn — couldn't record the job's restart".into());
    };
    let unwake = || restore_waking(id, &waking_before, &waking_written);
    match send_dispatch(&plan.dispatch, true) {
        Sent::Started => Ok(()),
        Sent::AlreadyRunning => {
            undo();
            unwake();
            Ok(())
        }
        Sent::Refused(reply) => {
            undo();
            unwake();
            if reply.get("code").and_then(Value::as_str) == Some("ENOCONN") {
                Err(format!(
                    "Couldn't reach the {} ({}){}",
                    crate::daemon_client::service_name(),
                    reply_error(&reply),
                    crate::daemon_cli::hint("status")
                ))
            } else {
                Err(reply_error(&reply))
            }
        }
        Sent::Unconfirmed(reply) => Err(format!("{id}: couldn't confirm the session restarted ({})", reply_error(&reply))),
    }
}

const WAKING_KEYS: &[&str] = &["state", "tempo", "needs", "detail", "firstTerminalAt", "inFlight", "queuedPrompt"];

fn waking_record(state: &mut Map<String, Value>) {
    state.remove("queuedPrompt");
    let current = state_str(state, "state").to_string();
    if matches!(current.as_str(), "failed" | "stopped") {
        state.insert("state".into(), json!("starting"));
        state.insert("tempo".into(), json!("idle"));
        state.insert("detail".into(), json!(""));
        state.remove("needs");
        state.insert("firstTerminalAt".into(), Value::Null);
        state.insert("inFlight".into(), json!({"tasks": 0, "queued": 0, "kinds": []}));
    } else if state_str(state, "tempo") == "active" {
        if state.contains_key("routine") {
            state.insert("tempo".into(), json!("idle"));
        } else {
            state.insert("tempo".into(), json!("blocked"));
            state.insert("needs".into(), json!(NEEDS_PROMPT));
            if matches!(current.as_str(), "starting" | "resuming" | "adopted" | "crashed") {
                state.insert("state".into(), json!("working"));
            }
        }
    }
}

fn restore_waking(id: &str, before: &Map<String, Value>, written: &Map<String, Value>) {
    update_state(id, |state| {
        for key in WAKING_KEYS {
            if state.get(*key) != written.get(*key) {
                continue;
            }
            match before.get(*key) {
                Some(value) => state.insert((*key).into(), value.clone()),
                None => state.remove(*key),
            };
        }
        true
    });
}

pub fn warn_extra_arguments() -> bool {
    let args: Vec<String> = crate::argv::args().skip(1).collect();
    // `session_verb_index` is the dispatch that got here. Behind root options
    // the warning only looks past a literal job id, not `respawn --all`.
    let Some(command) = crate::session_verb_index(&args).filter(|&command| {
        matches!(args[command].as_str(), "logs" | "attach" | "stop" | "kill" | "respawn")
            && (command == 0 || args[command + 1] != "--all")
    }) else {
        return false;
    };
    // For `stop` (`kill`) and `respawn`, a `--` right after the command only
    // separates it from the target the handler acts on; the extras are what
    // follows that target. `logs` and `attach` keep counting from the `--`.
    let separated = matches!(args[command].as_str(), "stop" | "kill" | "respawn")
        && args.get(command + 1).is_some_and(|arg| arg == "--");
    let target = if separated { command + 2 } else { command + 1 };
    let mut skipped = std::collections::HashSet::new();
    let mut index = 0;
    while index < args.len() && args[index] != "--" {
        if args[index].starts_with("--setting-sources=") {
            skipped.insert(index);
        } else if args[index] == "--setting-sources" && index + 1 < args.len() {
            skipped.extend([index, index + 1]);
            index += 1;
        }
        index += 1;
    }
    let mut extras = Vec::new();
    let mut index = target + 1;
    while index < args.len() {
        let arg = args[index].as_str();
        if skipped.contains(&index)
            || matches!(arg, "--debug" | "-d" | "--debug-to-stderr" | "-d2e")
            || arg.starts_with("--debug=")
            || arg.starts_with("--debug-file=")
        {
            index += 1;
            continue;
        }
        if arg == "--debug-file" && index + 1 < args.len() {
            index += 2;
            continue;
        }
        extras.push(arg);
        index += 1;
    }
    if extras.is_empty() {
        return false;
    }
    eprintln!("warning: extra arguments ignored: {}", extras.join(" "));
    true
}

struct Resolved {
    id: String,
    by_name: bool,
    name_lines: String,
}

fn is_hex(text: &str) -> bool {
    text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn js_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn js_truncate(text: &str, limit: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    if units.len() <= limit {
        return text.to_string();
    }
    let mut cut = limit - 1;
    if (0xd800..=0xdbff).contains(&units[cut - 1]) {
        cut -= 1;
    }
    format!("{}\u{2026}", String::from_utf16_lossy(&units[..cut]))
}

fn job_label(text: &str) -> String {
    static CONTROLS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"[\x00-\x08\x0e-\x1f\x7f-\x{9f}]").expect("valid pattern")
    });
    static SPACES: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"\s+").expect("valid pattern"));
    static INVISIBLE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"[\p{Cc}\p{Cf}\p{Default_Ignorable_Code_Point}\x{2028}\x{2029}]").expect("valid pattern")
    });
    let squash = |text: &str| SPACES.replace_all(&CONTROLS.replace_all(text, ""), " ").trim().to_string();
    if js_len(text) > 65536 {
        return "\u{2026}".into();
    }
    let line = squash(&INVISIBLE.replace_all(&squash(text), ""));
    if js_len(&line) > 4096 {
        return "\u{2026}".into();
    }
    js_truncate(&line, 32)
}

fn state_str<'a>(state: &'a Map<String, Value>, key: &str) -> &'a str {
    state.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn display_text(state: &Map<String, Value>) -> &str {
    ["name", "displayIntent", "intent"]
        .iter()
        .map(|key| state_str(state, key))
        .find(|text| !text.is_empty())
        .unwrap_or_default()
}

fn name_rank(state: &Map<String, Value>, query: &str) -> u8 {
    if query.is_empty() {
        return 0;
    }
    let name = state_str(state, "name").to_lowercase();
    if name == query {
        3
    } else if name.contains(query) {
        2
    } else if state_str(state, "displayIntent").to_lowercase().contains(query)
        || state_str(state, "intent").to_lowercase().contains(query)
    {
        1
    } else {
        0
    }
}

fn settled(state: &Map<String, Value>) -> bool {
    let terminal = matches!(state_str(state, "state"), "done" | "failed" | "stopped");
    let finished = terminal && state_str(state, "tempo") != "active";
    let loops = |key: &str| state_str(state, key).trim().to_lowercase().starts_with("/loop");
    let wakes = state.contains_key("routine")
        || state.get("selfWake") == Some(&Value::Bool(true))
        || state
            .get("inFlight")
            .and_then(|flight| flight.get("kinds"))
            .and_then(Value::as_array)
            .is_some_and(|kinds| kinds.iter().any(|kind| kind == "session_cron"))
        || loops("intent")
        || loops("initialPrompt");
    finished && !(state_str(state, "state") == "done" && wakes)
}

pub(crate) const LEFTOVER_KINDS: [&str; 5] = ["local_bash", "in_process_teammate", "dream", "auto_mode_scan", "post_turn_memory"];

pub(crate) fn in_flight_holds(state: &Map<String, Value>) -> bool {
    let flight = state.get("inFlight");
    let count = |key: &str| flight.and_then(|flight| flight.get(key)).and_then(Value::as_i64).unwrap_or(0);
    let drainable = count("drainableMonitors");
    let kinds: Vec<&str> = flight
        .and_then(|flight| flight.get("kinds"))
        .and_then(Value::as_array)
        .map(|kinds| kinds.iter().filter_map(Value::as_str).filter(|kind| *kind != "artifact_watch" || drainable == 0).collect())
        .unwrap_or_default();
    let finished = matches!(state_str(state, "state"), "done" | "failed" | "stopped") && state_str(state, "tempo") != "active";
    let leftovers = finished && !kinds.is_empty() && kinds.iter().all(|kind| LEFTOVER_KINDS.contains(kind));
    count("queued") > 0 || (count("tasks") - drainable > 0 && !leftovers) || kinds.contains(&"session_cron")
}

#[derive(Debug, PartialEq)]
pub(crate) enum InFlightRefresh {
    Hold(Option<&'static str>),
    Write(Value),
}

fn has_session_cron(flight: Option<&Value>) -> bool {
    flight.and_then(|flight| flight.get("kinds")).and_then(Value::as_array)
        .is_some_and(|kinds| kinds.iter().any(|kind| kind == "session_cron"))
}

pub(crate) fn in_flight_refresh(record: &Map<String, Value>, live: &Value, busy: bool, agent_running: bool, second_clean: bool) -> InFlightRefresh {
    let recorded = record.get("inFlight").filter(|flight| !flight.is_null());
    let live_cron = has_session_cron(Some(live));
    let recorded_cron = has_session_cron(recorded);
    let stale = recorded_cron && !live_cron;
    let pending = busy || agent_running;
    let hold = stale && (pending || !second_clean);
    let tempo = state_str(record, "tempo");
    let wake_at = |flight: Option<&Value>| flight.and_then(|flight| flight.get("wake")).and_then(|wake| wake.get("at")).cloned();
    let settled = hold
        || tempo == "active"
        || recorded.is_none()
        || (live_cron == recorded_cron && wake_at(Some(live)) == wake_at(recorded));
    if settled {
        return InFlightRefresh::Hold((hold && tempo != "active").then_some(if pending { "pending" } else { "clean" }));
    }
    let mut written = live.clone();
    if stale {
        if let Some(flight) = written.as_object_mut() {
            flight.insert("queued".into(), json!(0));
        }
    }
    InFlightRefresh::Write(written)
}

pub(crate) fn refresh_in_flight(id: &str, live: &Value, busy: bool, agent_running: bool, second_clean: bool) -> Option<&'static str> {
    let _lock = lock_job(id, ".state.lock")?;
    let raw = read_state(id)?;
    match in_flight_refresh(&raw, live, busy, agent_running, second_clean) {
        InFlightRefresh::Hold(tick) => tick,
        InFlightRefresh::Write(flight) => {
            let blocked = state_str(&raw, "tempo") == "blocked";
            let mut record = reference_record(&raw);
            record.insert("inFlight".into(), flight);
            if !blocked {
                record.insert("updatedAt".into(), json!(now_iso()));
            }
            let _ = write_reference_record(&state_path(id), record);
            None
        }
    }
}

pub(crate) fn mark_retired(id: &str, worker_exited: bool, delete: bool) {
    if delete {
        if valid_job_id(id) {
            let _ = remove_job_files(&job_dir(id));
        }
        return;
    }
    let _ = update_state(id, |state| {
        note_worker_end(state, worker_exited);
        true
    });
}

fn plural(count: usize, word: &str) -> String {
    if count == 1 {
        word.to_string()
    } else {
        format!("{word}s")
    }
}

fn resolve(arg: &str, usage: &str, extras: bool, names: bool) -> Option<Resolved> {
    if arg.starts_with('-') {
        eprintln!("unknown option '{arg}'\nUsage: {usage}");
        return None;
    }
    if arg.is_empty() {
        eprintln!("Usage: {usage}");
        return None;
    }
    let folders: Vec<String> = std::fs::read_dir(crate::config::config_dir().join("jobs"))
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok())
                .filter_map(|entry| entry.file_name().into_string().ok())
                .filter(|name| name.len() == 8 && is_hex(name))
                .collect()
        })
        .unwrap_or_default();
    let ids: Vec<&String> = folders.iter().filter(|name| name.starts_with(arg)).collect();
    if let [only] = ids.as_slice() {
        return Some(Resolved { id: (*only).clone(), by_name: false, name_lines: String::new() });
    }
    let query = arg.trim().to_lowercase();
    let hexlike = (1..=8).contains(&query.len()) && is_hex(&query);
    if names && !hexlike && !extras {
        let matches: Vec<(String, Map<String, Value>, u8)> = folders
            .iter()
            .filter_map(|id| {
                let state = read_state(id).filter(|state| state.get("intent").is_some_and(Value::is_string))?;
                let rank = name_rank(&state, &query);
                (rank != 0).then(|| (id.clone(), state, rank))
            })
            .collect();
        let named = matches.iter().any(|(_, _, rank)| *rank >= 2);
        let open: Vec<&(String, Map<String, Value>, u8)> =
            matches.iter().filter(|(_, state, rank)| *rank != 1 || !settled(state)).collect();
        if let ([(id, state, _)], true) = (open.as_slice(), named) {
            let mut others: Vec<&(String, Map<String, Value>, u8)> =
                matches.iter().filter(|(other, _, _)| other != id).collect();
            others.sort_by(|(a_id, a, _), (b_id, b, _)| {
                let (a_at, b_at) = (state_str(a, "lastTerminalAt"), state_str(b, "lastTerminalAt"));
                b_at.cmp(a_at).then_with(|| a_id.cmp(b_id))
            });
            let shown: String = others
                .iter()
                .take(3)
                .map(|(other, state, _)| format!("  {other}  {}\n", job_label(display_text(state))))
                .collect();
            let more = others.len().saturating_sub(3);
            let also = if others.is_empty() {
                String::new()
            } else {
                format!(
                    "The task text of {} finished {} has '{}' too:\n{shown}{}",
                    others.len(),
                    plural(others.len(), "session"),
                    job_label(arg),
                    if more > 0 { format!("  \u{2026} and {more} more\n") } else { String::new() }
                )
            };
            let lines = format!("Session {id} \u{b7} {}\n{also}", job_label(state_str(state, "name")));
            eprint!("{lines}");
            return Some(Resolved { id: id.clone(), by_name: true, name_lines: lines });
        }
        if !matches.is_empty() {
            let mut listed: Vec<&(String, Map<String, Value>, u8)> = matches.iter().collect();
            listed.sort_by(|(a_id, _, a), (b_id, _, b)| (*a == 1).cmp(&(*b == 1)).then_with(|| a_id.cmp(b_id)));
            let rows: String = listed
                .iter()
                .take(20)
                .map(|(id, state, rank)| {
                    let tag = if named && *rank == 1 { "  (task text)" } else { "" };
                    format!("  {id}  {}{tag}\n", job_label(display_text(state)))
                })
                .collect();
            let more = matches.len().saturating_sub(20);
            let label = job_label(arg);
            let head = if named {
                format!("{} sessions match '{label}'", matches.len())
            } else {
                format!(
                    "No session name matches '{label}'.\nThe task text of {} {} has it",
                    matches.len(),
                    plural(matches.len(), "session")
                )
            };
            let advice = if !named {
                "Use the id, or a session name."
            } else if matches.iter().any(|(_, _, rank)| *rank == 2) {
                "Use more of the name, or the id."
            } else {
                "Use the id."
            };
            let tail = if more > 0 { format!("  \u{2026} and {more} more\n") } else { String::new() };
            eprint!("{head}:\n{rows}{tail}{advice}\n");
            return None;
        }
    }
    if !ids.is_empty() {
        let joined: Vec<&str> = ids.iter().map(|id| id.as_str()).collect();
        eprintln!("'{arg}' matches more than one session: {}", joined.join(", "));
        return None;
    }
    let exact_id = query.len() == 8 && is_hex(&query);
    let hint = if exact_id || !names {
        ""
    } else if extras {
        "A name must be the only argument. Put a name with spaces in quotes.\n"
    } else if !hexlike {
        ""
    } else {
        // Text that could still be the start of an id is never read as a name.
        "Text that can be the start of an id is not read as a name. Use more of the name.\n"
    };
    eprint!("No session matching '{arg}'. Run 'claude agents' to list running sessions.\n{hint}");
    None
}

pub fn logs(arg: &str, extras: bool) -> i32 {
    let Some(Resolved { id, name_lines, .. }) = resolve(arg, "claude logs <id|name>", extras, true) else {
        return 1;
    };
    let tail = match crate::daemon_client::snapshot_tail(&id, 500) {
        Ok(tail) => tail,
        Err(error) => {
            eprintln!("Couldn't read logs for {id} \u{2014} {error}");
            return 1;
        }
    };
    let (replay, addressed) = crate::daemon_client::replay(&tail.concat());
    let mut out = replay;
    let tty = std::io::stdout().is_terminal();
    if tty {
        out.push_str("\x1b[0m");
        if addressed {
            let rows = crossterm::terminal::size().map(|(_, rows)| rows).ok().filter(|rows| *rows > 0).unwrap_or(9999);
            out.push_str(&format!("\x1b[{rows};1H\n"));
        }
    }
    {
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(out.as_bytes());
        let _ = stdout.flush();
    }
    // A name lookup is restated under the output, where it is still visible.
    if !name_lines.is_empty() && tty && std::io::stderr().is_terminal() {
        eprint!("{}\x1b[J{name_lines}", if addressed { "" } else { "\n" });
    }
    0
}

fn one_line(text: &str) -> String {
    static ANSI: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"[\x1b\x{9b}][\[\]()#;?]*(?:(?:(?:(?:;[-a-zA-Z\d/#&.:=?%@~_]+)*|[a-zA-Z\d]+(?:;[-a-zA-Z\d/#&.:=?%@~_]*)*)?\x07)|(?:(?:\d{1,4}(?:;\d{0,4})*)?[\dA-PR-TZcf-nq-uy=><~]))",
        )
        .expect("valid pattern")
    });
    static RUNS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"[\s\x00-\x1f\x7f-\x{9f}]+").expect("valid pattern")
    });
    let stripped = ANSI.replace_all(text, "");
    let folded = RUNS.replace_all(&stripped, " ");
    let line = folded.trim();
    let units: Vec<u16> = line.encode_utf16().collect();
    if units.len() <= 200 {
        return line.to_string();
    }
    let mut cut = 199;
    if (0xd800..=0xdbff).contains(&units[cut - 1]) {
        cut -= 1;
    }
    format!("{}\u{2026}", String::from_utf16_lossy(&units[..cut]))
}

fn failed_detail(state: &Map<String, Value>) -> Option<&str> {
    (state.get("state").and_then(Value::as_str) == Some("failed"))
        .then(|| state.get("detail").and_then(Value::as_str))
        .flatten()
}

fn exec_job(state: Option<&Map<String, Value>>) -> bool {
    state.is_some_and(|state| {
        state.get("template").and_then(Value::as_str) == Some("exec")
            && state.get("respawnFlags").and_then(Value::as_array).is_some_and(Vec::is_empty)
    })
}

const EXEC_HOST_DIED_DETAIL: &str = "terminal host process died \u{2014} its output is gone; the command was not run again";

fn view_gone_reason(id: &str) -> Option<String> {
    gone_reason(read_state(id).as_ref(), |state| {
        let session = [state_str(state, "resumeSessionId"), state_str(state, "sessionId")]
            .into_iter()
            .find(|value| !value.is_empty())
            .unwrap_or_default();
        !session.is_empty()
            && has_conversation(&crate::config::project_dir(Path::new(state_str(state, "cwd"))).join(format!("{session}.jsonl")))
    })
}

fn gone_reason(state: Option<&Map<String, Value>>, resumable: impl FnOnce(&Map<String, Value>) -> bool) -> Option<String> {
    use crate::daemon_client as daemon;
    let Some(state) = state else { return Some("That session was removed".into()) };
    match state_str(state, "state") {
        "stopped" => Some("That session was stopped".into()),
        "blocked" => Some("That session is blocked".into()),
        "done" => Some(if !exec_job(Some(state)) && resumable(state) {
            "That session exited. Press Enter to resume it".into()
        } else {
            "That session ended".into()
        }),
        "failed" => {
            let detail = state_str(state, "detail");
            if detail == EXEC_HOST_DIED_DETAIL || (detail == daemon::HOST_DIED_DETAIL && exec_job(Some(state))) {
                return Some("This command's terminal host process died \u{2014} its output is gone and the command was not run again".into());
            }
            if detail == daemon::HOST_DIED_DETAIL {
                return Some("This session's terminal host process died (the conversation is saved). Press Enter to restart it".into());
            }
            static BEFORE_INIT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
                regex::Regex::new(r"^[^\x{2014}:]*? before init(?: \x{2014} )?").expect("valid pattern")
            });
            static ERROR: std::sync::LazyLock<regex::Regex> =
                std::sync::LazyLock::new(|| regex::Regex::new(r"^Error:\s*").expect("valid pattern"));
            let cleaned = ERROR.replace(&BEFORE_INIT.replace(detail, ""), "").into_owned();
            let reason = [cleaned.as_str(), detail].into_iter().find(|text| !text.is_empty()).unwrap_or("it crashed repeatedly");
            Some(format!("Session can't start \u{2014} {reason}"))
        }
        _ => None,
    }
}

fn view_lost_reason(id: &str) -> String {
    view_gone_reason(id).unwrap_or_else(|| {
        format!("{} lost track of this session. Press Enter to restart it", crate::daemon_client::service_title())
    })
}

fn view_crashed_reason(id: &str) -> String {
    view_gone_reason(id).unwrap_or_else(|| "Session crashed. Press Enter to restart it".into())
}

const ENOJOB: &str = "ENOJOB: probe found no handle \u{2014} worker retired or settled";

fn restart_message(msg: &str) -> Option<String> {
    let respawning = msg.contains("ERESPAWNING");
    if !respawning && !msg.contains("ESTARTING") {
        return None;
    }
    let lower = msg.to_lowercase();
    Some(if respawning {
        if msg.contains("updated Claude Code") || lower.contains("upgrad") {
            "Agent is updating to the new Claude Code\u{2026}".into()
        } else if msg.contains("stalled") {
            "Session not responding \u{2014} restarting it\u{2026}".into()
        } else if msg.contains("legacy") {
            "Migrating job to attachable PTY\u{2026}".into()
        } else {
            "Session is restarting\u{2026}".into()
        }
    } else {
        format!("{} is starting\u{2026}", crate::daemon_client::service_title())
    })
}

fn connection_error(msg: &str) -> bool {
    static CONNECTION: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"\bE(?:NOENT|CONNREFUSED|CONNRESET)\b|control socket closed").expect("valid pattern")
    });
    CONNECTION.is_match(msg)
}

fn coded(msg: &str) -> bool {
    static CODED: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"^E[A-Z]+:").expect("valid pattern"));
    CODED.is_match(msg)
}

fn attach_with_retry(terminal: &mut crate::daemon_client::Terminal, id: &str) -> Result<crate::daemon_client::Ended, String> {
    use crate::daemon_client::Outcome;
    crate::away_summary::request_on_attach(&job_dir(id));
    let tty = std::io::stderr().is_terminal();
    let mut status_shown = false;
    let mut last_status = String::new();
    let mut ended = terminal.attach(id);
    let mut waited = 0u64;
    let mut attempt = 0u32;
    while waited < 60_000 {
        let Some(msg) = ended.msg.clone() else { break };
        let restarting = msg.contains("ERESPAWNING") || msg.contains("ESTARTING");
        let dropped = !restarting && ended.outcome == Outcome::Error && connection_error(&msg) && !coded(&msg);
        if !restarting && !dropped {
            break;
        }
        if dropped {
            crate::daemon_client::ensure_up_quiet(false)?;
        }
        let delay = 2000u64.min(250u64 << attempt.min(4));
        if msg.contains("ERESPAWNING") || waited + delay > 2000 {
            let label = restart_message(&msg)
                .unwrap_or_else(|| format!("{} is restarting\u{2026}", crate::daemon_client::service_title()));
            let seconds = (waited as f64 / 1000.0).round() as u64;
            let shown = if seconds >= 5 { format!("{label} ({seconds}s)") } else { label.clone() };
            if tty {
                eprint!("\r\x1b[2K{shown}");
                status_shown = true;
            } else if label != last_status {
                eprintln!("{shown}");
            }
            last_status = label;
        }
        std::thread::sleep(std::time::Duration::from_millis(delay));
        waited += delay;
        attempt += 1;
        if status_shown {
            eprint!("\r\x1b[2K");
            status_shown = false;
        }
        ended = terminal.attach(id);
    }
    Ok(ended)
}

pub fn attach(arg: &str, extras: bool) -> i32 {
    crate::daemon_client::exit_on_signals();
    match attach_impl(arg, extras) {
        Ok(code) => code,
        Err(error) => { eprintln!("{error}"); 1 }
    }
}

fn attach_impl(arg: &str, extras: bool) -> std::result::Result<i32, String> {
    let Some(attach) = prepare_attach(arg, extras, false)? else { return Ok(1); };
    attach()
}

fn attach_unavailable(from_view: bool, reason: &str) -> String {
    let service = crate::daemon_client::service_name();
    if from_view {
        format!("Couldn't reach the {service} ({reason}){}", crate::daemon_cli::hint("status"))
    } else {
        format!("Couldn't attach \u{2014} {service} is unavailable ({reason})")
    }
}

// Keep the agents view in raw mode until a service is ready to take over.
pub(crate) fn prepare_attach(arg: &str, extras: bool, from_view: bool)
    -> Result<Option<impl FnOnce() -> Result<i32, String>>, String>
{
    use crate::daemon_client as daemon;
    let Some(job) = resolve(arg, "claude attach <id|name>", extras, true) else {
        return Ok(None);
    };
    match daemon::ensure_up_or_stand_down(true, from_view) {
        Ok(started) => started.map_err(|reason| attach_unavailable(from_view, &reason))?,
        Err(stood_down) => daemon::hold_at_exit("first_attach", Some(stood_down)),
    }
    // Keep the opening row and Escape active during the sidecar grace period.
    // Cancelling drops the lock without dispatching a new worker.
    let prepared = if from_view && !job.by_name
        && read_state(&job.id).is_some_and(|state| records_no_process(&state) && state_str(&state, "state") != "failed")
        && crate::agentview::live_job_session(&job.id) && daemon::session_absent(&job.id)
    {
        Some(prepare_wake(&job.id)?)
    } else {
        None
    };
    Ok(Some(move || attach_ready(job, from_view, prepared)))
}

fn attach_ready(Resolved { id, by_name, .. }: Resolved, from_view: bool, prepared: Option<JobLock>) -> Result<i32, String> {
    use crate::daemon_client::{self as daemon, Outcome};
    let mut terminal = daemon::Terminal::start();
    let absent = daemon::session_absent(&id);
    let prepared = prepared.filter(|_| absent);
    let mut ended = if absent {
        daemon::Ended::error(ENOJOB)
    } else {
        match attach_with_retry(&mut terminal, &id) {
            Ok(ended) => ended,
            Err(reason) => return Err(attach_unavailable(from_view, &reason)),
        }
    };
    if ended.outcome == Outcome::Error && ended.msg.as_deref().is_some_and(|msg| msg.contains("ENOJOB")) {
        if let Some(state) = read_state(&id) {
            if state.get("state").and_then(Value::as_str) == Some("failed") {
                let detail = state.get("detail").and_then(Value::as_str).unwrap_or_default();
                let exec = exec_job(Some(&state));
                let reaped = !exec
                    && (state.contains_key("reapedMidWorkAt") || state.contains_key("reapedUnsettledAt"));
                let host_died = !exec && detail == daemon::HOST_DIED_DETAIL;
                if !reaped && !host_died {
                    if from_view {
                        return Err(view_lost_reason(&id));
                    }
                    let reason = one_line(detail);
                    let reason = if reason.is_empty() { "it crashed repeatedly".to_string() } else { reason };
                    return Err(format!("Session {id} can't start \u{2014} {reason}"));
                }
            }
        }
        if by_name {
            return Err(format!("The background service has no process for session {id}.\nA name opens only a running session. Use the id: `claude attach {id}`"));
        }
        let state = read_state(&id);
        let failed = state.as_ref().is_some_and(|state| state_str(state, "state") == "failed" && !exec_job(Some(state)));
        let reaped = failed
            && state.as_ref().is_some_and(|state| state.contains_key("reapedMidWorkAt") || state.contains_key("reapedUnsettledAt"));
        let host_died = failed && state.as_ref().is_some_and(|state| state_str(state, "detail") == daemon::HOST_DIED_DETAIL);
        let epoch_reaped = state
            .as_ref()
            .is_some_and(|state| state.contains_key("deadEpochReapedAt") && !exec_job(Some(state)));
        if reaped {
            eprintln!("Session {id} was interrupted while unattended \u{2014} resuming it\u{2026}");
        } else if host_died {
            eprintln!("Session {id}'s terminal host died \u{2014} restarting it on a fresh one\u{2026}");
        } else if epoch_reaped {
            eprintln!("Session {id} ended while the background service was off; looking for its saved conversation to resume\u{2026}");
        } else if prepared.is_none() {
            eprintln!("Waking session {id}\u{2026}");
        }
        let result = match prepared {
            Some(_serial) => wake_locked(&id, None),
            None => wake(&id),
        };
        if let Err(error) = result {
            return Err(if reaped {
                format!("Couldn't resume {id} after the interruption \u{2014} {error}")
            } else {
                format!("Couldn't wake {id} \u{2014} {error}")
            });
        }
        ended = match attach_with_retry(&mut terminal, &id) {
            Ok(ended) => ended,
            Err(reason) => return Err(attach_unavailable(from_view, &reason)),
        };
        if from_view && ended.outcome == Outcome::Error && ended.msg.as_deref().is_some_and(|msg| msg.contains("ENOJOB")) {
            return Err(view_lost_reason(&id));
        }
    }
    while ended.outcome == Outcome::Disconnected {
        if daemon::exiting() {
            daemon::hold_at_exit("loop_head", None);
        }
        match daemon::ensure_up_or_stand_down(false, true) {
            Ok(Ok(())) => {}
            Ok(Err(reason)) => return Err(format!("Couldn't restart the {} \u{2014} {reason}", daemon::service_name())),
            Err(stood_down) => daemon::hold_at_exit("reconnect", Some(stood_down)),
        }
        if daemon::session_absent(&id) {
            break;
        }
        if from_view {
            use std::io::Write;
            const BANNER: &str = " Reconnecting\u{2026} ";
            let columns = crossterm::terminal::size().map_or(80, |(columns, _)| columns as usize);
            let at = columns.saturating_sub(BANNER.encode_utf16().count()).max(1);
            let mut out = std::io::stdout();
            let _ = write!(out, "\x1b7\x1b[1;{at}H\x1b[2;7m{BANNER}\x1b[0m\x1b8");
            let _ = out.flush();
        } else {
            eprintln!("Reconnecting to {id}\u{2026}");
        }
        ended = match attach_with_retry(&mut terminal, &id) {
            Ok(ended) => ended,
            Err(reason) => return Err(format!("Couldn't restart the {} \u{2014} {reason}", daemon::service_name())),
        };
        if ended.outcome == Outcome::Error && ended.msg.as_deref().is_some_and(|msg| msg.contains("ENOJOB")) {
            ended = daemon::Ended { outcome: Outcome::Disconnected, msg: None, via_apc: false };
            break;
        }
    }
    let msg = ended.msg.clone();
    if ended.outcome == Outcome::Detached {
        if let Some(msg) = msg.as_deref() {
            let stalled = ["ESTALLED", "EUNVERIFIED", "EHOSTDEAD"].iter().any(|code| msg.contains(code));
            if stalled || msg.contains("ERESPAWNING") || msg.contains("ESTARTING") {
                static CODE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
                    regex::Regex::new(r"^E(STALLED|RESPAWNING|STARTING):\s*").expect("valid pattern")
                });
                return Err(CODE.replace(msg, "").into_owned());
            }
        }
        let back_to_view = ended.via_apc
            && msg.as_deref().map_or(true, |msg| !coded(msg))
            && std::io::stdout().is_terminal()
            && std::io::stdin().is_terminal();
        if back_to_view {
            if from_view {
                return Ok(0);
            }
            terminal.stop();
            return match crate::agentview::parse_args(&[]) {
                Ok(args) => Ok(crate::fleetview::run_selected(&args, &id)),
                Err(error) => Err(error),
            };
        }
        if let Some(msg) = msg.as_deref() {
            static KICKED: std::sync::LazyLock<regex::Regex> =
                std::sync::LazyLock::new(|| regex::Regex::new(r"^EKICKED:\s*").expect("valid pattern"));
            let message = KICKED.replace(msg, "").into_owned();
            if from_view {
                return Err(message);
            }
            eprintln!("{message}");
        }
        return Ok(0);
    }
    if ended.outcome == Outcome::Disconnected {
        if from_view {
            return Err(view_crashed_reason(&id));
        }
        let state = read_state(&id);
        let detail = state.as_ref().and_then(failed_detail);
        let message = if detail == Some(daemon::HOST_DIED_DETAIL) {
            format!("Session {id}'s terminal host died \u{2014} run `claude attach {id}` again to restart it on a fresh host.")
        } else {
            let suffix = detail
                .filter(|detail| !detail.is_empty())
                .map(|detail| format!(" ({})", one_line(detail)))
                .unwrap_or_default();
            format!("Session {id} has exited{suffix}.")
        };
        eprintln!("{message}");
        return Ok(0);
    }
    let msg = msg.unwrap_or_else(|| "unknown".into());
    let host_dead = msg.starts_with("EHOSTDEAD:");
    let silent = msg.starts_with("ENORESPONSE:");
    let exec = (host_dead || silent) && exec_job(read_state(&id).as_ref());
    let reason = if host_dead {
        if exec {
            "This command's terminal host process died \u{2014} its output is gone and the command was not run again.".to_string()
        } else {
            format!("This session's terminal host process died (the conversation is saved) \u{2014} run `claude attach {id}` again to restart it on a fresh host.")
        }
    } else if silent {
        if exec {
            format!("{} \u{2014} `claude stop {id}` stops it (it runs a shell command, which is not run again for you).", daemon::NOT_RESPONDING)
        } else {
            format!("{} \u{2014} `claude stop {id}`, then `claude attach {id}` restarts it (the conversation is saved).", daemon::NOT_RESPONDING)
        }
    } else if msg.contains("ERESPAWNING") {
        "Job is respawning after an upgrade \u{2014} try attach again in a moment.".to_string()
    } else if connection_error(&msg) || msg.contains("ESTARTING") {
        format!("{} is restarting \u{2014} try again in a moment.", daemon::service_title())
    } else {
        msg
    };
    Err(format!("Couldn't attach to {id} \u{2014} {reason}"))
}

pub fn stop(arg: &str) -> i32 {
    let Some(Resolved { id, .. }) = resolve(arg, "claude stop <id>", false, false) else {
        return 1;
    };
    match stop_job(&id) {
        Ok(()) => { println!("stopped {id}"); 0 }
        Err(error) => { eprintln!("{error}"); 1 }
    }
}

pub(crate) fn stop_job(id: &str) -> std::result::Result<(), String> {
    stop_job_checked(id, None, None, None, None).map(|_| ())
}

pub(crate) fn stop_job_checked(id: &str, identity: Option<&JobIdentity>, status: Option<&JobStatus>, version: Option<&JobVersion>, group_unchanged: Option<&dyn Fn() -> bool>) -> std::result::Result<Option<JobVersion>, String> {
    // A restart under way finishes first, and none starts until the stop's
    // outcome is recorded, so a session woken meanwhile can't outlive a
    // stop reported as done.
    let _serial = lock_wake(id)
        .map_err(|_| format!("couldn't confirm {id} was stopped \u{2014} its job record is missing"))?;
    if identity.is_some_and(|expected| job_identity(id).as_ref() != Some(expected)) {
        return Err(format!("Cannot stop {id}: the job has changed."));
    }
    if status.is_some_and(|expected| job_status(id).as_ref() != Some(expected))
        || version.is_some_and(|expected| !version_matches(&state_path(id), expected))
        || group_unchanged.is_some_and(|check| !check()) {
        return Err(format!("Cannot stop {id}: the job or group has changed."));
    }
    if !read_state(&id).is_some_and(|state| settled_without_process(&state)) {
        request_stop(&id);
    }
    let reply = crate::daemon_client::kill(&id, crate::daemon_client::KillMode::Stop);
    let code = reply.get("code").and_then(Value::as_str).unwrap_or_default();
    let mut confirmed = reply.get("ok") == Some(&Value::Bool(true)) || code == "ENOJOB";
    // With no service, a host an earlier one left running is ended directly.
    if code == "ENOCONN" {
        confirmed = crate::bg_service::stop_unserved(&id);
    }
    // When no service held the session (it answered it has none, or none
    // runs), that proves only that no host is held: the session's process
    // may have outlived a lost host. Unless its lifecycle shows it ended,
    // it is ended through its recorded pid, only while that pid is still the
    // very same process, and the stop counts only once it is certainly gone.
    let mut lost_running = None;
    let unserved = code == "ENOJOB" || code == "ENOCONN";
    if confirmed && unserved {
        if let Some(state) = read_state(&id) {
            let pid = state.get("workerPid").and_then(Value::as_u64).and_then(|pid| u32::try_from(pid).ok()).unwrap_or(0);
            let ended = match lifecycle_ended(&state) {
                Some(ended) => ended,
                None => settled_without_process(&state)
                    || state.get("workerExited") == Some(&Value::Bool(true))
                    || legacy_worker_gone(&id, &state)
                    || unrecorded_and_unclaimed(&id, &state),
            };
            if !ended && !crate::bg_service::end_lost_worker(pid, state_str(&state, "workerIdentity")) {
                confirmed = false;
                lost_running = Some(pid);
            }
        }
    }
    if !confirmed {
        return Err(if let Some(pid) = lost_running {
            let pid = if pid == 0 { "unknown".to_string() } else { pid.to_string() };
            format!("couldn't confirm {id} was stopped \u{2014} its process (pid {pid}) lost its terminal host and may still be running")
        } else if code == "ETIMEOUT" {
            format!("couldn't confirm {id} was stopped \u{2014} the background service may be restarting. Try again in a moment.")
        } else if code == "ENOCONN" {
            format!("couldn't confirm {id} was stopped \u{2014} its terminal host didn't answer; it is stopped when the background service next settles it")
        } else {
            format!("couldn't confirm {id} was stopped \u{2014} {}", reply_error(&reply))
        });
    }
    let reference_shaped = read_state(id).is_some_and(|state| lifecycle_ended(&state).is_none() && records_no_process(&state));
    if reference_shaped {
        mark_stopped_reference(id);
    } else {
        mark_stopped(id);
    }
    Ok(version.and_then(|_| job_version(id)))
}

fn records_no_process(state: &Map<String, Value>) -> bool {
    state.get("workerPid").and_then(Value::as_u64).unwrap_or(0) == 0
        && state.get("workerIdentity").is_none_or(Value::is_null)
}

fn unrecorded_and_unclaimed(id: &str, state: &Map<String, Value>) -> bool {
    records_no_process(state)
        && !crate::bg_service::roster_lists(id)
        && !crate::agentview::live_job_session(id)
}

fn mark_stopped_reference(id: &str) {
    let Some(_lock) = lock_job(id, ".state.lock") else { return };
    let Some(raw) = read_state(id) else { return };
    let requested = raw.contains_key("stopRequested");
    let raw: Map<String, Value> = raw.into_iter().filter(|(key, _)| key != "stopRequested").collect();
    let finished = matches!(state_str(&raw, "state"), "done" | "failed" | "stopped") && state_str(&raw, "tempo") != "active";
    if !finished {
        let now = now_iso();
        let mut record = reference_record(&raw);
        record.insert("state".into(), json!("stopped"));
        record.insert("detail".into(), json!("stopped"));
        record.insert("tempo".into(), json!("idle"));
        record.insert("updatedAt".into(), json!(now));
        if record.get("firstTerminalAt").is_none_or(Value::is_null) {
            record.insert("firstTerminalAt".into(), json!(now));
        }
        let _ = write_reference_record(&state_path(id), record);
    } else if requested {
        let _ = write_record(&state_path(id), &raw);
    }
}

pub(crate) fn stop_from_session(id: &str) {
    let Some(_lock) = lock_job(id, ".state.lock") else { return };
    let Some(raw) = read_state(id) else { return };
    let finished = matches!(state_str(&raw, "state"), "done" | "failed" | "stopped") && state_str(&raw, "tempo") != "active";
    let bare_exec = state_str(&raw, "template") == "exec"
        && raw.get("respawnFlags").and_then(Value::as_array).is_none_or(Vec::is_empty);
    if finished && (state_str(&raw, "state") == "stopped" || bare_exec) {
        return;
    }
    let now = now_iso();
    let mut record = reference_record(&raw);
    record.insert("state".into(), json!("stopped"));
    record.insert("updatedAt".into(), json!(now));
    if !finished {
        record.insert("detail".into(), json!("stopped from session"));
        record.insert("tempo".into(), json!("idle"));
        for key in ["needs", "block", "inFlight"] {
            record.remove(key);
        }
        if record.get("firstTerminalAt").is_none_or(Value::is_null) {
            record.insert("firstTerminalAt".into(), json!(now));
        }
    }
    let _ = write_reference_record(&state_path(id), record);
}

pub(crate) fn request_stop(id: &str) -> bool {
    update_state(id, |state| {
        state.insert("stopRequested".into(), Value::Bool(true));
        true
    }).is_some()
}

pub(crate) fn request_stop_guarded(id: &str, identity: &JobIdentity, version: &JobVersion) -> std::result::Result<(), String> {
    if !valid_job_id(id) { return Err("invalid job id".into()); }
    request_stop_guarded_in(&job_dir(id), identity, version)
}

fn request_stop_guarded_in(dir: &Path, identity: &JobIdentity, version: &JobVersion) -> std::result::Result<(), String> {
    let _state = lock_job_in(dir, ".state.lock").map_err(|_| "couldn't lock the job record".to_string())?;
    let path = dir.join("state.json");
    let mut state = read_record(&path).ok_or_else(|| "job record is missing or unreadable".to_string())?;
    if identity_in(dir, &state).ok().as_ref() != Some(identity) || !version_matches(&path, version) {
        return Err("job record changed since confirmation".into());
    }
    state.insert("stopRequested".into(), Value::Bool(true));
    write_record(&path, &state).map_err(|error| format!("couldn't record the stop request: {error}"))
}

pub(crate) fn stop_requested(id: &str) -> bool {
    read_state(id).is_some_and(|state| state.get("stopRequested") == Some(&Value::Bool(true)))
}

pub fn mark_stopped(id: &str) {
    let mut ended = false;
    update_state(id, |state| {
        // Finished for good only when its process ended as done or failed;
        // a live session's classified `done` is no ending.
        let process_ended = lifecycle_ended(state).unwrap_or(true);
        ended = !(process_ended && matches!(state_str(state, "state"), "done" | "failed" | "stopped") && state_str(state, "tempo") != "active");
        state.remove("stopRequested").is_some()
    });
    if ended {
        mark_ended(id, "stopped", "stopped", "", false);
    }
}

fn nonce() -> String {
    Uuid::new_v4().simple().to_string()[..8].to_string()
}

fn bulk_respawn_refusal(state: &Map<String, Value>) -> Option<&'static str> {
    if exec_job(Some(state)) || state.get("launch").and_then(|launch| launch.get("mode")).and_then(Value::as_str) == Some("exec") {
        return Some("left running: a restart would run the shell command again");
    }
    if state_str(state, "tempo") == "active" || in_flight_holds(state)
        || (!matches!(state_str(state, "state"), "done" | "failed" | "stopped") && state_str(state, "tempo") != "idle")
    {
        return Some("may be busy, so not restarted");
    }
    None
}

fn respawn_one(id: &str, bulk: bool) -> std::result::Result<(), String> {
    use crate::daemon_client as daemon;
    if crate::bg_rv::job_id() == Some(id) {
        return Err(format!("{id}: can't be restarted from inside itself. Run claude respawn {id} in another terminal"));
    }
    let _serial = lock_wake(id)?;
    let state = read_state(id).ok_or("Can't respawn \u{2014} that job's saved state is missing")?;
    if bulk {
        if let Some(reason) = bulk_respawn_refusal(&state) {
            eprintln!("{id}: {reason}. To restart it anyway, run claude respawn {id}");
            return Ok(());
        }
    }
    let cwd = state_str(&state, "cwd").to_string();
    if !crate::config::project_trusted(Path::new(&cwd)) {
        return Err(untrusted_message(&cwd));
    }
    let exec = state.get("launch").and_then(|launch| launch.get("mode")).and_then(Value::as_str) == Some("exec");
    if !exec && daemon::session_alive(id) {
        if let Some(refusal) = crate::daemon::gateway::refuse_respawn(id, &cwd) {
            return Err(refusal);
        }
    }
    plan_wake(id, None)?;
    if daemon::session_alive(id) {
        let still = || format!("{id}: still running \u{2014} couldn't confirm restart, retry in a moment");
        if daemon::kill(id, daemon::KillMode::Stop).get("ok") != Some(&Value::Bool(true)) {
            return Err(still());
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while daemon::session_alive(id) {
            if std::time::Instant::now() >= deadline {
                return Err(still());
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
    wake_locked(id, None)?;
    println!("restarted {id}");
    Ok(())
}

pub fn respawn(arg: &str) -> i32 {
    use crate::daemon_client as daemon;
    if arg.starts_with('-') && arg != "--all" {
        eprintln!("unknown option '{arg}'\nUsage: claude respawn <id>|--all");
        return 1;
    }
    if arg.is_empty() {
        eprintln!("usage: claude respawn <id>|--all");
        return 1;
    }
    let hex = |name: &String| name.len() == 8 && is_hex(name);
    let folders: Vec<String> = std::fs::read_dir(crate::config::config_dir().join("jobs"))
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok())
                .filter_map(|entry| entry.file_name().into_string().ok())
                .filter(hex)
                .collect()
        })
        .unwrap_or_default();
    let selected = if arg == "--all" {
        None
    } else {
        let ids: Vec<&String> = folders.iter().filter(|name| name.starts_with(arg)).collect();
        match ids.as_slice() {
            [only] => Some((*only).clone()),
            [] => {
                eprintln!("No session matching '{arg}'");
                return 1;
            }
            many => {
                let joined: Vec<&str> = many.iter().map(|id| id.as_str()).collect();
                eprintln!("'{arg}' matches more than one session: {}", joined.join(", "));
                return 1;
            }
        }
    };
    if let Err(reason) = daemon::ensure_up(true) {
        eprintln!("Couldn't restart \u{2014} {} is unavailable ({reason}){}", daemon::service_name(), crate::daemon_cli::hint("status"));
        return 1;
    }
    if arg == "--all" {
        let live: Vec<String> = folders
            .into_iter()
            .filter(|id| {
                read_state(id).is_some_and(|state| liveness(id, &state) == Liveness::Running)
            })
            .collect();
        if live.is_empty() {
            println!("no running sessions to restart");
            return 0;
        }
        let mut code = 0;
        for id in live {
            match respawn_one(&id, true) {
                Ok(()) => {}
                Err(error) => {
                    code = 1;
                    if error.starts_with(&format!("{id}:")) {
                        eprintln!("{error}");
                    } else {
                        eprintln!("{id}: {error}");
                    }
                }
            }
        }
        return code;
    }
    let id = selected.expect("a single session was selected");
    if read_state(&id).is_none() {
        eprintln!("Can't respawn \u{2014} that job's saved state is missing");
        return 1;
    }
    if let Err(error) = respawn_one(&id, false) {
        eprintln!("{error}");
        return 1;
    }
    0
}

pub(crate) const OAUTH_TOKEN_UNREACHABLE: &str = "CLAUDE_CODE_OAUTH_TOKEN wouldn't reach a background session, which would use another sign-in, such as your saved login. Keep working in this terminal, or start Claude Code without that variable";

fn token_verdict(held: Option<bool>, saved_login_takes_over: impl FnOnce() -> bool) -> Option<&'static str> {
    if held.unwrap_or_else(|| !saved_login_takes_over()) { None } else { Some(OAUTH_TOKEN_UNREACHABLE) }
}

#[derive(Clone, Copy)]
struct TokenCheckGate<'a> {
    explicit_profile: bool,
    saved_organization: Option<&'a str>,
    answering_organization: Option<&'a str>,
    pin_env_oauth: bool,
    steady_anchor: bool,
    first_party: bool,
    remote_session: bool,
    host_routed: bool,
}

fn token_check_wanted(gate: &TokenCheckGate<'_>) -> bool {
    let elsewhere = gate.explicit_profile
        || matches!((gate.saved_organization, gate.answering_organization), (Some(saved), Some(answering)) if !saved.eq_ignore_ascii_case(answering));
    elsewhere && gate.pin_env_oauth && gate.steady_anchor && gate.first_party && !gate.remote_session && !gate.host_routed
}

pub(crate) const BARE_KEY_NOT_CARRIED: &str = "a background session started from here isn't --bare, so it can't use this session's API key, which nobody approved. Run it in this terminal. A new one started with claude --bare --bg gets the key only if the background service has it or isn't running yet";

pub(crate) const SERVICE_LACKS_CREDENTIAL: &str = "the background service doesn't have this session's API key, token or workload identity, so run it in this terminal. Or, unless the service was set up with claude daemon install, run claude daemon stop --any, which stops every project's background sessions, and try again from here; other background sessions may then use this key, token or identity instead of their own sign-in";

const PIN_VARIABLES: [(&str, &[&str]); 4] = [
    ("env-key", &["ANTHROPIC_API_KEY"]),
    ("env-token", &["ANTHROPIC_AUTH_TOKEN"]),
    ("env-setup", &["CLAUDE_CODE_OAUTH_TOKEN"]),
    ("env-federation", &["ANTHROPIC_FEDERATION_RULE_ID", "ANTHROPIC_ORGANIZATION_ID"]),
];

fn digest_pin(pin: &str) -> Option<(&str, &str, &str)> {
    let mut parts = pin.splitn(3, ':');
    let (kind, salt, digest) = (parts.next()?, parts.next()?, parts.next()?);
    let hex = |text: &str, len: usize| text.len() == len && text.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
    let named = kind.strip_prefix("env-").is_some_and(|name| (1..=16).contains(&name.len()) && name.bytes().all(|byte| byte.is_ascii_lowercase()));
    (named && hex(salt, 16) && hex(digest, 32)).then_some((kind, salt, digest))
}

fn pin_variables(kind: &str) -> Option<&'static [&'static str]> {
    PIN_VARIABLES.iter().find(|(name, _)| *name == kind).map(|(_, vars)| *vars)
}

fn pin_secret(values: &[String]) -> String {
    match values {
        [one] => one.clone(),
        many => serde_json::to_string(many).unwrap_or_default(),
    }
}

fn pin_digest(salt: &str, secret: &str) -> String {
    scrypt(secret.as_bytes(), salt.as_bytes(), 16_384, 8, 1, 16).iter().map(|byte| format!("{byte:02x}")).collect()
}

fn make_pin(kind: &str, secret: &str) -> String {
    let salt: String = Uuid::new_v4().as_bytes()[..8].iter().map(|byte| format!("{byte:02x}")).collect();
    let digest = pin_digest(&salt, secret);
    format!("{kind}:{salt}:{digest}")
}

fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut block = [0u8; 64];
    if key.len() > 64 {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let pad = |byte: u8| block.iter().map(|value| value ^ byte).collect::<Vec<u8>>();
    let inner = Sha256::new().chain_update(pad(0x36)).chain_update(message).finalize();
    Sha256::new().chain_update(pad(0x5c)).chain_update(inner).finalize().into()
}

fn pbkdf2_once(password: &[u8], salt: &[u8], len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len + 32);
    let mut index = 1u32;
    while out.len() < len {
        let mut message = salt.to_vec();
        message.extend_from_slice(&index.to_be_bytes());
        out.extend_from_slice(&hmac_sha256(password, &message));
        index += 1;
    }
    out.truncate(len);
    out
}

fn salsa20_8(block: &mut [u32; 16]) {
    const COLUMNS: [(usize, usize, usize, u32); 16] = [(4, 0, 12, 7), (8, 4, 0, 9), (12, 8, 4, 13), (0, 12, 8, 18), (9, 5, 1, 7), (13, 9, 5, 9), (1, 13, 9, 13), (5, 1, 13, 18), (14, 10, 6, 7), (2, 14, 10, 9), (6, 2, 14, 13), (10, 6, 2, 18), (3, 15, 11, 7), (7, 3, 15, 9), (11, 7, 3, 13), (15, 11, 7, 18)];
    const ROWS: [(usize, usize, usize, u32); 16] = [(1, 0, 3, 7), (2, 1, 0, 9), (3, 2, 1, 13), (0, 3, 2, 18), (6, 5, 4, 7), (7, 6, 5, 9), (4, 7, 6, 13), (5, 4, 7, 18), (11, 10, 9, 7), (8, 11, 10, 9), (9, 8, 11, 13), (10, 9, 8, 18), (12, 15, 14, 7), (13, 12, 15, 9), (14, 13, 12, 13), (15, 14, 13, 18)];
    let mut x = *block;
    for _ in 0..4 {
        for (a, b, c, d) in COLUMNS.into_iter().chain(ROWS) {
            x[a] ^= x[b].wrapping_add(x[c]).rotate_left(d);
        }
    }
    for (word, mixed) in block.iter_mut().zip(x) {
        *word = word.wrapping_add(mixed);
    }
}

fn block_mix(input: &[u32], output: &mut [u32], r: usize) {
    let mut x = [0u32; 16];
    x.copy_from_slice(&input[(2 * r - 1) * 16..]);
    for i in 0..2 * r {
        for (word, value) in x.iter_mut().zip(&input[i * 16..(i + 1) * 16]) {
            *word ^= value;
        }
        salsa20_8(&mut x);
        let at = if i % 2 == 0 { i / 2 } else { r + i / 2 };
        output[at * 16..(at + 1) * 16].copy_from_slice(&x);
    }
}

fn scrypt(password: &[u8], salt: &[u8], n: usize, r: usize, p: usize, len: usize) -> Vec<u8> {
    let words = 32 * r;
    let mut bytes = pbkdf2_once(password, salt, p * 128 * r);
    let mut v = vec![0u32; n * words];
    let (mut x, mut y) = (vec![0u32; words], vec![0u32; words]);
    for chunk in bytes.chunks_mut(128 * r) {
        for (word, raw) in x.iter_mut().zip(chunk.chunks(4)) {
            *word = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
        }
        for i in 0..n {
            v[i * words..(i + 1) * words].copy_from_slice(&x);
            block_mix(&x, &mut y, r);
            std::mem::swap(&mut x, &mut y);
        }
        for _ in 0..n {
            let j = x[(2 * r - 1) * 16] as usize % n;
            for (word, value) in x.iter_mut().zip(&v[j * words..(j + 1) * words]) {
                *word ^= value;
            }
            block_mix(&x, &mut y, r);
            std::mem::swap(&mut x, &mut y);
        }
        for (raw, word) in chunk.chunks_mut(4).zip(&x) {
            raw.copy_from_slice(&word.to_le_bytes());
        }
    }
    pbkdf2_once(password, &bytes, len)
}

pub(crate) fn pin_held_in(pin: &str, env: crate::env_registry::Getter<'_>) -> Option<bool> {
    let (kind, salt, digest) = digest_pin(pin)?;
    let vars = pin_variables(kind)?;
    let values: Option<Vec<String>> = vars.iter().map(|name| env(name).map(|value| value.trim().to_string()).filter(|value| !value.is_empty())).collect();
    let Some(values) = values else { return Some(false) };
    let computed = pin_digest(salt, &pin_secret(&values));
    Some(computed.len() == digest.len() && computed.bytes().zip(digest.bytes()).fold(0u8, |diff, (a, b)| diff | (a ^ b)) == 0)
}

pub(crate) fn pin_held(pin: &str) -> Option<bool> {
    pin_held_in(pin, &|name| crate::runtime_env::var(name).ok())
}

fn own_pin() -> Option<String> {
    crate::bg_rv::background_session().then(|| crate::runtime_env::var("CLAUDE_BG_SESSION_CREDENTIAL").ok()).flatten().filter(|pin| valid_pin(pin))
}

pub(crate) const SESSION_PROFILE_HELD: &str = "Nothing was sent: this session's profile isn't here, changed organization, or is overruled by settings. Sign in to that profile again, or stop this session first and reopen it as you started it.";

pub(crate) const SESSION_PROFILE_ADDRESS_HELD: &str = "Nothing was sent: ANTHROPIC_BASE_URL (see /status) was changed from what Claude Code started with. It usually comes from the \"env\" block of a settings file. Remove it there, then exit and run claude --resume. If you resume before removing it, this session and its sign-in may go to the new address.";

const UNNAMED_ORGANIZATION: &str = "unnamed";

static PROFILE_HOLD_ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn profile_hold_on() -> bool {
    let gate = crate::config::growthbook_feature("tengu_tethered_buoy") != Some(Value::Bool(false));
    PROFILE_HOLD_ON.fetch_or(gate, std::sync::atomic::Ordering::SeqCst) || gate
}

fn held_to_start_address() -> bool {
    crate::policy_limits::tainted("ldr")
}

fn held_to_start() -> bool {
    !own_pin().is_some_and(|pin| pin.starts_with("env-"))
        && held_to_start_address()
        && crate::config::growthbook_feature("tengu_snappy_hammock") != Some(Value::Bool(false))
}

fn start_address_counts() -> bool {
    !own_pin().is_some_and(|pin| pin.starts_with("profile:")) || held_to_start_address()
}

fn api_address(url: &str) -> String {
    let url = url.trim();
    if url.is_empty() { "https://api.anthropic.com" } else { url }.trim_end_matches('/').to_string()
}

fn session_address(url: Option<&str>) -> String {
    match url.map(str::trim).filter(|url| !url.is_empty()) {
        Some(url) => api_address(url),
        None => api_address(&crate::wif::profile_base_url().unwrap_or_default()),
    }
}

fn watches_start_address() -> bool {
    start_address_counts() && crate::config::growthbook_feature("tengu_moored_lantern") != Some(Value::Bool(false))
}

fn start_address() -> String {
    session_address(crate::config::launch_env("ANTHROPIC_BASE_URL").as_deref())
}

fn address_moved() -> bool {
    start_address_counts() && session_address(crate::runtime_env::var("ANTHROPIC_BASE_URL").ok().as_deref()) != start_address() && watches_start_address()
}

fn resolved_address_moved() -> bool {
    if !crate::wif::in_use() {
        return false;
    }
    let resolved = crate::runtime_env::var("ANTHROPIC_BASE_URL").ok().filter(|url| !url.is_empty()).or_else(crate::wif::profile_base_url).unwrap_or_default();
    start_address_counts() && api_address(&resolved) != start_address() && watches_start_address()
}

fn custom_api_keys(headers: &str) -> Vec<String> {
    headers
        .split('\n')
        .filter_map(|line| {
            let line = line.strip_suffix('\r').unwrap_or(line);
            let (name, value) = line.split_once(':')?;
            (name.trim().eq_ignore_ascii_case("x-api-key") && !value.trim().is_empty()).then(|| value.trim().to_string())
        })
        .collect()
}

fn keys_added() -> bool {
    if !start_address_counts() {
        return false;
    }
    let started = custom_api_keys(&crate::config::launch_env("ANTHROPIC_CUSTOM_HEADERS").unwrap_or_default());
    custom_api_keys(&crate::runtime_env::var("ANTHROPIC_CUSTOM_HEADERS").unwrap_or_default()).iter().any(|key| !started.contains(key))
}

fn pin_organization(id: &str) -> bool {
    id != UNNAMED_ORGANIZATION && (1..=64).contains(&id.len()) && id.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn profile_pin_hash(dir: &str, profile: &str) -> String {
    use sha2::{Digest, Sha256};
    let place = serde_json::to_string(&[dir, profile]).unwrap_or_default();
    Sha256::digest(place.as_bytes()).iter().take(8).map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) struct ProfileSelection {
    pub(crate) dir: String,
    pub(crate) profile: String,
}

pub(crate) fn profile_selection() -> Option<ProfileSelection> {
    let dir = crate::oauth::anthropic_config_dir()?;
    let dir = crate::config::normalize_lexically(&std::path::absolute(&dir).unwrap_or(dir));
    let profile = crate::runtime_env::var("ANTHROPIC_PROFILE")
        .ok()
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| crate::oauth::active_profile(&dir));
    Some(ProfileSelection { dir: dir.display().to_string(), profile })
}

fn profile_pin_organization(dir: &Path, profile: &str) -> Option<String> {
    let config = std::fs::read_to_string(dir.join("configs").join(format!("{profile}.json"))).ok().and_then(|text| serde_json::from_str::<Value>(&text).ok());
    let trimmed = |value: Option<&Value>| value.and_then(Value::as_str).map(str::trim).filter(|value| !value.is_empty()).map(str::to_string);
    let federation = config
        .as_ref()
        .filter(|config| config.pointer("/authentication/type").and_then(Value::as_str) == Some("oidc_federation"))
        .filter(|config| trimmed(config.pointer("/authentication/federation_rule_id")).is_some())
        .and_then(|config| trimmed(config.get("organization_id")));
    let organization = federation.or_else(|| {
        let path = config
            .as_ref()
            .and_then(|config| config.pointer("/authentication/credentials_path"))
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .unwrap_or_else(|| dir.join("credentials").join(format!("{profile}.json")));
        let record: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
        record.get("organization_uuid").and_then(Value::as_str).map(str::to_string)
    })?;
    pin_organization(&organization).then_some(organization)
}

fn profile_pin_of(dir: &str, profile: &str) -> String {
    let organization = profile_pin_organization(Path::new(dir), profile).unwrap_or_default();
    format!("profile:{organization}:{}", profile_pin_hash(dir, profile))
}

fn api_key_helper_set() -> bool {
    let cwd = std::env::current_dir().unwrap_or_default();
    crate::config::load_settings(&cwd, None, None, false).merged.api_key_helper.is_some_and(|helper| !helper.trim().is_empty())
}

fn api_key_in_use() -> bool {
    (crate::runtime_env::var("ANTHROPIC_API_KEY").is_ok_and(|key| !key.is_empty()) && (crate::config::bare_session() || crate::config::env_key_approved()))
        || crate::oauth::stored_api_key().is_some()
}

fn current_profile_pin(even_if_yields: bool) -> Option<(String, String)> {
    use crate::wif::{Kind, Precedence};
    let precedence = crate::wif::precedence()?;
    if !matches!(precedence, Precedence::ProfileExplicit | Precedence::ProfileImplicit) {
        return None;
    }
    let kind = crate::wif::active(api_key_helper_set())?;
    if !even_if_yields && precedence == Precedence::ProfileImplicit && kind == Kind::UserOauth && !held_to_start() {
        return None;
    }
    if api_key_in_use() {
        return None;
    }
    let selection = profile_selection()?;
    Some((profile_pin_of(&selection.dir, &selection.profile), selection.profile))
}

fn profile_pin_parts(pin: &str) -> (&str, &str) {
    let mut parts = pin.split(':').skip(1);
    (parts.next().unwrap_or(""), parts.next().unwrap_or(""))
}

fn profile_pin_refused(pin: &str, first_party: bool, moved: bool, current: impl FnOnce() -> Option<String>) -> bool {
    if !first_party || moved {
        return true;
    }
    let Some(current) = current() else { return true };
    profile_pin_parts(&current) != profile_pin_parts(pin)
}

fn profile_pin_hold(pin: &str, first_party: bool) -> Option<&'static str> {
    if !profile_hold_on() {
        return None;
    }
    let address = address_moved() || resolved_address_moved();
    let refused = profile_pin_refused(pin, first_party, address || keys_added(), || current_profile_pin(false).map(|(pin, _)| pin));
    refused.then_some(if address { SESSION_PROFILE_ADDRESS_HELD } else { SESSION_PROFILE_HELD })
}

fn unnamed_profile_pin(pin: &str) -> String {
    match pin.strip_prefix("profile:").and_then(|rest| rest.split_once(':')) {
        Some((_, place)) => format!("profile:{UNNAMED_ORGANIZATION}:{place}"),
        None => pin.to_string(),
    }
}

pub(crate) const SESSION_ENVIRONMENT_HELD: &str = "Nothing was sent: this background session can't use its API key, token or workload identity here. To go on, stop it, then run claude --resume in a terminal that has it.";

static ENVIRONMENT_HOLD_ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(crate) fn session_sign_in_hold(first_party: bool) -> Option<&'static str> {
    let own = own_pin()?;
    if own.starts_with("profile:") {
        return profile_pin_hold(&own, first_party);
    }
    let pin = Some(own).filter(|pin| digest_pin(pin).is_some())?;
    let gate = crate::config::growthbook_feature("tengu_steady_anchor") != Some(Value::Bool(false));
    if !ENVIRONMENT_HOLD_ON.fetch_or(gate, std::sync::atomic::Ordering::SeqCst) && !gate {
        return None;
    }
    let current = || {
        let cwd = std::env::current_dir().unwrap_or_default();
        let helper = crate::config::load_settings(&cwd, None, None, false).merged.api_key_helper.is_some_and(|helper| !helper.trim().is_empty());
        environment_credential(helper).or_else(|| {
            (!helper && crate::wif::precedence() == Some(crate::wif::Precedence::EnvQuad)).then(|| {
                let ids = ["ANTHROPIC_FEDERATION_RULE_ID", "ANTHROPIC_ORGANIZATION_ID"].map(|name| crate::runtime_env::var(name).unwrap_or_default());
                ("env-federation", pin_secret(&ids))
            })
        })
    };
    environment_pin_refused(&pin, first_party, current).then_some(SESSION_ENVIRONMENT_HELD)
}

fn environment_pin_refused(pin: &str, first_party: bool, current: impl FnOnce() -> Option<(&'static str, String)>) -> bool {
    let Some((kind, salt, digest)) = digest_pin(pin) else { return false };
    if !first_party {
        return true;
    }
    !current().is_some_and(|(held, secret)| held == kind && memo_digest(salt, &secret) == digest)
}

fn memo_digest(salt: &str, secret: &str) -> String {
    use sha2::{Digest, Sha256};
    static LAST: std::sync::Mutex<Option<(String, String)>> = std::sync::Mutex::new(None);
    let key = format!("{salt} {:x}", Sha256::digest(secret.as_bytes()));
    let mut last = LAST.lock().unwrap_or_else(|error| error.into_inner());
    if let Some((_, digest)) = last.as_ref().filter(|(known, _)| *known == key) {
        return digest.clone();
    }
    let digest = pin_digest(salt, secret);
    *last = Some((key, digest.clone()));
    digest
}

fn environment_credential(api_key_helper: bool) -> Option<(&'static str, String)> {
    let set = |name: &str| crate::runtime_env::var(name).ok().filter(|value| !value.trim().is_empty());
    if let Some(token) = set("ANTHROPIC_AUTH_TOKEN") {
        return Some(("env-token", token));
    }
    if api_key_helper {
        return None;
    }
    if let Some(key) = set("ANTHROPIC_API_KEY").filter(|_| crate::config::bare_session() || crate::config::env_key_approved()) {
        return Some(("env-key", key));
    }
    set("CLAUDE_CODE_OAUTH_TOKEN").map(|token| ("env-oauth", token))
}

fn session_pin() -> Option<String> {
    if crate::config::growthbook_feature("tengu_steady_anchor") == Some(Value::Bool(false)) {
        return None;
    }
    if let Some(pin) = crate::runtime_env::var("CLAUDE_BG_SESSION_CREDENTIAL").ok().filter(|pin| digest_pin(pin).is_some()) {
        return Some(pin);
    }
    if !crate::tips::first_party_backend() || crate::runtime_env::var("CLAUDE_CODE_REMOTE_SESSION_ID").is_ok_and(|value| !value.is_empty()) || current_profile_pin(false).is_some() {
        return None;
    }
    let (kind, secret) = environment_credential(api_key_helper_set())?;
    (kind != "env-oauth").then(|| make_pin(kind, &secret))
}

pub(crate) const SAVED_LOGIN_PIN: &str = "env-login";

pub(crate) fn valid_pin(pin: &str) -> bool {
    let lower_hex = |text: &str, len: usize| text.len() == len && text.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
    if pin == "none" {
        return true;
    }
    if let Some(rest) = pin.strip_prefix("profile:") {
        return rest.split_once(':').is_some_and(|(name, hash)| {
            name.len() <= 64 && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-') && lower_hex(hash, 16)
        });
    }
    match pin.split_once(':') {
        None => pin.strip_prefix("env-").is_some_and(|name| (1..=16).contains(&name.len()) && name.bytes().all(|byte| byte.is_ascii_lowercase())),
        Some(_) => digest_pin(pin).is_some(),
    }
}

pub(crate) fn pin_kind(pin: &str) -> &str {
    match pin.split_once(':') {
        Some((kind, _)) if kind.strip_prefix("env-").is_some_and(|name| !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_lowercase())) => kind,
        _ => pin,
    }
}

fn on_saved_login(api_key_helper: bool) -> bool {
    let set = |name: &str| crate::runtime_env::var(name).ok().is_some_and(|value| !value.is_empty());
    if crate::runtime_env::var("ANTHROPIC_PROFILE").ok().is_some_and(|value| !value.trim().is_empty())
        || !crate::tips::first_party_backend()
        || crate::runtime_env::var_os("CLAUDE_CODE_REMOTE_SESSION_ID").is_some()
        || set("ANTHROPIC_UNIX_SOCKET")
        || set("CLAUDE_CODE_HOST_AUTH_ENV_VAR")
        || crate::runtime_env::var("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST").is_ok_and(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
        || api_key_helper
        || (set("ANTHROPIC_API_KEY") && (crate::config::bare_session() || crate::config::env_key_approved()))
    {
        return false;
    }
    crate::oauth::load().is_some_and(|stored| crate::oauth::inference_scope(&stored.scopes) && !stored.access_token.is_empty())
        && crate::oauth::stored_api_key().is_none()
}

pub(crate) struct DispatchPin {
    pub(crate) pin: String,
    pub(crate) profile: Option<String>,
}

pub(crate) fn dispatch_pin() -> DispatchPin {
    let own = own_pin();
    if let Some(own) = own.as_deref().filter(|pin| digest_pin(pin).is_some()) {
        return DispatchPin { pin: pin_kind(own).to_string(), profile: None };
    }
    if let Some(own) = own.as_deref().filter(|pin| pin.starts_with("profile:")) {
        let pin = if address_moved() || keys_added() { unnamed_profile_pin(own) } else { own.to_string() };
        return DispatchPin { pin, profile: profile_selection().map(|selection| selection.profile) };
    }
    if let Some((pin, profile)) = current_profile_pin(false) {
        let pin = if held_to_start() && (pin.starts_with("profile::") || address_moved() || keys_added()) { unnamed_profile_pin(&pin) } else { pin };
        return DispatchPin { pin, profile: Some(profile) };
    }
    let helper = api_key_helper_set();
    let pin = match environment_credential(helper) {
        Some((kind, _)) => kind.to_string(),
        None if on_saved_login(helper) => SAVED_LOGIN_PIN.to_string(),
        None => "none".to_string(),
    };
    DispatchPin { pin, profile: None }
}

pub(crate) fn pin_config_dir(env: &mut Map<String, Value>, kept_record: bool) {
    let profile = env.get("CLAUDE_BG_SESSION_CREDENTIAL").and_then(Value::as_str).is_some_and(|pin| pin.starts_with("profile:"));
    let dir = if profile {
        profile_selection().map(|selection| selection.dir)
    } else if kept_record {
        None
    } else {
        crate::config::launch_env("ANTHROPIC_CONFIG_DIR").map(|dir| dir.trim().to_string())
    };
    if let Some(dir) = dir.filter(|dir| !dir.is_empty()) {
        env.insert("ANTHROPIC_CONFIG_DIR".into(), Value::from(dir));
    }
}

fn credential_pin_override(kind: &str, pin: Option<String>, same_folder: bool, launch: crate::env_registry::Getter<'_>, env: crate::env_registry::Getter<'_>) -> Option<String> {
    let pin = pin.filter(|_| kind.starts_with("env-"))?;
    let moved = !same_folder && digest_pin(&pin).and_then(|(kind, _, _)| pin_variables(kind)).is_some_and(|vars| vars.iter().any(|name| launch(name) != env(name)));
    (!moved).then_some(pin)
}

pub(crate) fn pin_dispatch_credential(env: &mut Map<String, Value>, same_folder: bool) {
    let kind = env.get("CLAUDE_BG_SESSION_CREDENTIAL").and_then(Value::as_str).unwrap_or("").to_string();
    if !kind.starts_with("env-") {
        return;
    }
    if let Some(pin) = credential_pin_override(&kind, session_pin(), same_folder, &crate::config::launch_env, &|name| crate::runtime_env::var(name).ok()) {
        env.insert("CLAUDE_BG_SESSION_CREDENTIAL".into(), Value::from(pin));
    }
}

fn settings_flag(args: &[String]) -> Option<&str> {
    let mut args = args.iter().take_while(|arg| arg.as_str() != "--");
    while let Some(arg) = args.next() {
        if arg == "--settings" {
            return args.next().map(String::as_str);
        }
        if let Some(value) = arg.strip_prefix("--settings=") {
            return Some(value);
        }
    }
    None
}

const PROVIDER_SELECTORS: [&str; 14] = [
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_ANTHROPIC_AWS",
    "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD",
    "CLAUDE_CODE_USE_MANTLE",
    "CLAUDE_CODE_USE_GATEWAY",
    "ANTHROPIC_FOUNDRY_RESOURCE",
    "ANTHROPIC_VERTEX_PROJECT_ID",
    "ANTHROPIC_AWS_WORKSPACE_ID",
    "ANTHROPIC_GOOGLE_CLOUD_PROJECT",
    "ANTHROPIC_GOOGLE_CLOUD_LOCATION",
    "ANTHROPIC_GOOGLE_CLOUD_WORKSPACE_ID",
    "CLOUD_ML_REGION",
];

const SIGN_IN_VARIABLES: [&str; 6] = [
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_FEDERATION_RULE_ID",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "ANTHROPIC_PROFILE",
    "ANTHROPIC_CONFIG_DIR",
];

fn settings_supply_credential(settings: &Value, dispatch: &Map<String, Value>, env: crate::env_registry::Getter<'_>) -> bool {
    if settings.get("apiKeyHelper").is_some() {
        return true;
    }
    let pinned = dispatch
        .get("CLAUDE_BG_SESSION_CREDENTIAL")
        .and_then(Value::as_str)
        .and_then(|pin| pin_variables(pin_kind(pin)))
        .unwrap_or(&[]);
    let Some(vars) = settings.get("env").and_then(Value::as_object) else { return false };
    vars.iter().any(|(name, value)| {
        let text = match value {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        let differs = match name.as_str() {
            "ANTHROPIC_PROFILE" => Some(value) != dispatch.get("ANTHROPIC_PROFILE"),
            "ANTHROPIC_CONFIG_DIR" => true,
            _ => SIGN_IN_VARIABLES.contains(&name.as_str()) || pinned.iter().any(|var| var == name && env(var).as_deref() != Some(text.trim())),
        };
        differs || (PROVIDER_SELECTORS.contains(&name.as_str()) && matches!(text.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
    })
}

fn shell_settings_unpin(args: &[String], dispatch: &mut Map<String, Value>) {
    if dispatch.get("CLAUDE_BG_SESSION_CREDENTIAL").and_then(Value::as_str) == Some("none") {
        return;
    }
    let Some(flag) = settings_flag(args) else { return };
    let text = if flag.trim_start().starts_with('{') {
        Some(flag.to_string())
    } else {
        std::env::current_dir().ok().and_then(|cwd| std::fs::read_to_string(cwd.join(flag)).ok())
    };
    let Some(settings) = text.and_then(|text| serde_json::from_str::<Value>(&text).ok()) else { return };
    if settings_supply_credential(&settings, dispatch, &|name| crate::runtime_env::var(name).ok()) {
        dispatch.insert("CLAUDE_BG_SESSION_CREDENTIAL".into(), Value::from("none"));
    }
}

fn launch_is_bare(args: &[String], settings_env: &std::collections::BTreeMap<String, String>) -> bool {
    args.iter().take_while(|arg| arg.as_str() != "--").any(|arg| arg == "--bare")
        || settings_env
            .get("CLAUDE_CODE_SIMPLE")
            .is_some_and(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

struct PinCheck<'a> {
    bare: bool,
    key_approved: bool,
    env: crate::env_registry::Getter<'a>,
    settings_env: &'a std::collections::BTreeMap<String, String>,
}

fn pin_refusal_in(pin: &str, args: &[String], check: &PinCheck<'_>, holds: impl FnOnce(&str) -> Option<bool>) -> Option<&'static str> {
    let (kind, _, _) = digest_pin(pin)?;
    let vars = pin_variables(kind)?;
    if vars.contains(&"ANTHROPIC_API_KEY") && check.bare && !check.key_approved && !launch_is_bare(args, check.settings_env) {
        return Some(BARE_KEY_NOT_CARRIED);
    }
    if vars.iter().any(|name| (check.env)(name).is_some_and(|value| check.settings_env.get(*name) == Some(&value))) {
        return None;
    }
    (holds(pin) == Some(false)).then_some(SERVICE_LACKS_CREDENTIAL)
}

fn pin_refusal(pin: &str, args: &[String]) -> Option<&'static str> {
    let cwd = std::env::current_dir().unwrap_or_default();
    let settings_env = crate::config::load_settings(&cwd, None, None, false).merged.env;
    let check = PinCheck {
        bare: crate::config::bare_session(),
        key_approved: crate::config::env_key_approved(),
        env: &|name| crate::runtime_env::var(name).ok(),
        settings_env: &settings_env,
    };
    pin_refusal_in(pin, args, &check, crate::daemon_client::holds_credential)
}

pub(crate) fn environment_credential_refusal() -> Option<&'static str> {
    oauth_token_refusal().or_else(|| session_pin().and_then(|pin| pin_refusal(&pin, &[])))
}

fn launch_credential_refusal(args: &[String]) -> Option<&'static str> {
    session_pin().and_then(|pin| pin_refusal(&pin, args))
}

fn oauth_token_refusal() -> Option<&'static str> {
    let token = crate::runtime_env::var("CLAUDE_CODE_OAUTH_TOKEN").ok().filter(|token| !token.is_empty())?;
    let set = |name: &str| crate::runtime_env::var(name).ok().is_some_and(|value| !value.is_empty());
    let saved_organization = crate::oauth::load().and_then(|credentials| credentials.organization_uuid);
    let answering_organization = crate::api::answering_organization();
    let gate = TokenCheckGate {
        explicit_profile: set("ANTHROPIC_PROFILE"),
        saved_organization: saved_organization.as_deref(),
        answering_organization: answering_organization.as_deref(),
        pin_env_oauth: !set("ANTHROPIC_AUTH_TOKEN") && !set("ANTHROPIC_API_KEY"),
        steady_anchor: crate::config::growthbook_feature("tengu_steady_anchor") != Some(Value::Bool(false)),
        first_party: crate::tips::first_party_backend(),
        remote_session: crate::runtime_env::var_os("CLAUDE_CODE_REMOTE_SESSION_ID").is_some(),
        host_routed: set("ANTHROPIC_UNIX_SOCKET")
            || crate::env_registry::env_bool("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST")
            || set("CLAUDE_CODE_HOST_AUTH_ENV_VAR"),
    };
    if !token_check_wanted(&gate) {
        return None;
    }
    let held = crate::daemon_client::holds_credential(&crate::daemon_client::credential_pin(&token));
    token_verdict(held, || {
        !cfg!(target_os = "macos")
            && crate::oauth::read_credentials().pointer("/claudeAiOauth/refreshToken").and_then(Value::as_str).is_some_and(|token| !token.is_empty())
    })
}

const RM_USAGE: &str = "Usage: claude rm <id> [--discard-unpushed <commit>@<worktree-id>] [--force-remove-worktree <worktree-id>]\n";

pub fn remove_cli(args: &[String]) -> i32 {
    let parsed = match parse_rm_args(args) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprint!("{error}{RM_USAGE}");
            return 1;
        }
    };
    let jobs: Vec<String> = std::fs::read_dir(crate::config::config_dir().join("jobs"))
        .map(|entries| entries.flatten().filter_map(|entry| entry.file_name().into_string().ok()).filter(|name| valid_job_id(name)).collect())
        .unwrap_or_default();
    let matching: Vec<&String> = jobs.iter().filter(|name| name.starts_with(&parsed.id)).collect();
    let id = match matching.as_slice() {
        [only] => (*only).clone(),
        [] => {
            eprintln!("No session matching '{}'", parsed.id);
            return 1;
        }
        many => {
            eprintln!("'{}' matches more than one session: {}", parsed.id, many.iter().map(|id| id.as_str()).collect::<Vec<_>>().join(", "));
            return 1;
        }
    };
    match remove_job_with_worktree(&id, parsed.discard.as_ref()) {
        Ok((worktree, shared)) => {
            let mut out = format!("removed {id}");
            if let Some(path) = worktree {
                out.push_str(&format!("\n  worktree: “{path}”"));
            }
            if let Some(other) = shared {
                out.push_str(&format!("\n  worktree kept because session {other} also uses it"));
            }
            println!("{out}");
            0
        }
        Err(RmRefusal::Kept { path, reason }) => {
            let text = kept_text(&reason, &id);
            print!("kept {id} \u{2014} its worktree is still at “{path}”\n  {}\n  {}\n", text.cli[0], text.cli[1]);
            1
        }
        Err(RmRefusal::Error(error)) => {
            eprintln!("{error}");
            1
        }
    }
}

struct RmArgs {
    id: String,
    discard: Option<(String, String)>,
}

fn worktree_id_shape(text: &str) -> bool {
    text.len() == 32 && text.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn parse_rm_args(args: &[String]) -> std::result::Result<RmArgs, String> {
    let mut id = None;
    let mut discard = None;
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        let value = |index: &mut usize, flag: &str| -> String {
            if arg == flag {
                *index += 1;
                args.get(*index).cloned().unwrap_or_default()
            } else {
                arg[flag.len() + 1..].to_string()
            }
        };
        if arg == "--discard-unpushed" || arg.starts_with("--discard-unpushed=") {
            let text = value(&mut index, "--discard-unpushed").to_lowercase();
            let parts: Vec<&str> = text.split('@').collect();
            let commit_ok = parts.first().is_some_and(|sha| sha.len() == 40 && sha.bytes().all(|byte| byte.is_ascii_hexdigit()));
            if parts.len() != 2 || !commit_ok || !worktree_id_shape(parts[1]) {
                return Err("option '--discard-unpushed' takes the <commit>@<worktree-id> value shown by a previous 'claude rm <id>' refusal\n".into());
            }
            discard = Some((parts[0].to_string(), parts[1].to_string()));
        } else if arg == "--force-remove-worktree" || arg.starts_with("--force-remove-worktree=") {
            let text = value(&mut index, "--force-remove-worktree").to_lowercase();
            if !worktree_id_shape(&text) {
                return Err("option '--force-remove-worktree' takes the <worktree-id> value shown by a previous 'claude rm <id>' refusal\n".into());
            }
        } else if arg.starts_with('-') {
            return Err(format!("unknown option '{arg}'\n"));
        } else if id.is_none() {
            id = Some(arg.to_string());
        }
        index += 1;
    }
    id.map(|id| RmArgs { id, discard }).ok_or_else(String::new)
}

#[derive(Debug, Clone, PartialEq)]
enum KeptReason {
    Dirty,
    Unpushed { unpushed: Unpushed, digest: String },
    InUse(Option<String>),
    Shared,
    UncheckedFiles,
    /// A sibling record, or the jobs folder, couldn't be read (`records_unreadable`).
    RecordsUnreadable,
    /// A live session works in the worktree (`occupied`), named when known.
    Occupied(String),
    RemoveFailed(String),
}

#[derive(Debug, Clone, PartialEq)]
struct Unpushed {
    branch: Option<String>,
    count: usize,
    head_sha: String,
    short_sha: String,
    subject: String,
}

const UNPUSHED_CAP: usize = 1000;

enum RmRefusal {
    Kept { path: String, reason: KeptReason },
    Error(String),
}

fn unpushed_summary(unpushed: &Unpushed) -> String {
    let plus = if unpushed.count >= UNPUSHED_CAP { "+" } else { "" };
    format!("{}{plus} unpushed {} on {}", unpushed.count, if unpushed.count == 1 { "commit" } else { "commits" }, unpushed.branch.as_deref().unwrap_or("detached HEAD"))
}

fn unpushed_detail(unpushed: &Unpushed) -> String {
    let plus = if unpushed.count >= UNPUSHED_CAP { "+" } else { "" };
    let more = if unpushed.count > 1 { format!(" and {}{plus} more", unpushed.count - 1) } else { String::new() };
    let newest: Vec<&str> = [unpushed.short_sha.as_str(), unpushed.subject.as_str()].into_iter().filter(|part| !part.is_empty()).collect();
    format!("{}: {}{more}", unpushed_summary(unpushed), newest.join(" "))
}

struct KeptText {
    row: String,
    cli: [String; 2],
}

fn kept_text(reason: &KeptReason, id: &str) -> KeptText {
    let again = format!("run 'claude rm {id}' again");
    let text = |row: String, what: String, why: Option<String>, cli_next: String| KeptText {
        row,
        cli: [why.map_or_else(|| what.clone(), |why| format!("{what} {why}")), cli_next],
    };
    match reason {
        KeptReason::Dirty => text(
            "worktree has uncommitted changes \u{2014} ctrl+x again discards them".into(),
            "The worktree has uncommitted changes.".into(),
            Some("Deleting it would lose them.".into()),
            format!("commit or stash them and {again}, or remove the session from 'claude agents' (ctrl+x twice) to discard them"),
        ),
        KeptReason::Unpushed { unpushed, digest } => {
            let (them, exist) = if unpushed.count == 1 { ("it", "It exists") } else { ("them", "They exist") };
            text(
                format!("{} \u{2014} ctrl+x again discards {them}", unpushed_summary(unpushed)),
                format!("{}.", unpushed_detail(unpushed)),
                Some(format!("{exist} on no remote, so deleting the worktree would lose {them}.")),
                format!("push {them} and {again}, or discard the worktree and its commits: claude rm {id} --discard-unpushed {}@{digest}", unpushed.head_sha),
            )
        }
        KeptReason::InUse(holder) => {
            let named = holder.as_ref().map_or_else(String::new, |holder| format!(" ({holder})"));
            text(
                format!("worktree claimed by {} \u{2014} stop or remove that session first", holder.as_ref().map_or_else(|| "another running session".to_string(), |holder| format!("running session {holder}"))),
                format!("Another running background session{named} claims this worktree, so it isn't this session's to remove."),
                None,
                format!("stop that session{} or wait for it to finish, then {again}", holder.as_ref().map_or_else(String::new, |holder| format!(" ('claude stop {holder}')"))),
            )
        }
        KeptReason::Shared => text(
            "worktree also recorded by another session \u{2014} remove it yourself if you don't need it".into(),
            "Another session's record also names this directory.".into(),
            Some("The files in it may be that session's only output, so they aren't deleted on this session's behalf.".into()),
            format!("if you don't need what's in it, remove the directory yourself, then {again}"),
        ),
        KeptReason::UncheckedFiles => text(
            "worktree has unchecked files \u{2014} ctrl+x again discards them".into(),
            "The worktree has files that weren't checked against a repository (it has none of its own, or a hook manages it).".into(),
            Some("They may be unsaved work.".into()),
            format!("if you don't need them, remove the directory yourself and {again}, or remove the session from 'claude agents' (ctrl+x twice) to delete them"),
        ),
        KeptReason::RecordsUnreadable => text(
            "couldn't verify no other session owns the worktree \u{2014} ctrl+x again retries".into(),
            "Couldn't verify that no other session's record names this directory (a session record, or the directory itself, couldn't be read).".into(),
            None,
            format!("{again}; if it keeps failing, check that ~/.claude/jobs and the worktree's parent are readable"),
        ),
        KeptReason::Occupied(holder) => text(
            format!("worktree is the working directory of a live session ({holder}) \u{2014} exit it first"),
            format!("A live Claude Code session ({holder}) is using the worktree as its working directory."),
            None,
            format!("exit that session ('claude stop <id>' if it runs in the background), then {again}"),
        ),
        KeptReason::RemoveFailed(summary) => {
            let mut summary = if summary.is_empty() { "the removal failed".to_string() } else { summary.clone() };
            if let Some(first) = summary.chars().next().filter(|c| c.is_lowercase()) {
                summary.replace_range(..first.len_utf8(), &first.to_uppercase().collect::<String>());
            }
            text(
                format!("worktree not removed \u{2014} {summary}"),
                "Worktree not removed.".into(),
                Some(format!("{summary}. The session stays until the directory is gone.")),
                format!("remove the directory yourself if you don't need it, then {again}"),
            )
        }
    }
}

fn worktree_digest(real: &Path) -> String {
    use sha2::{Digest, Sha256};
    let hex: String = Sha256::digest(real.to_string_lossy().as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect();
    hex[..32].to_string()
}

fn worktree_git(dir: &Path, args: &[&str]) -> Option<(bool, String, String)> {
    let output = crate::sandbox::helper_env::launch(crate::platform::command("git")
        .arg("-C").arg(dir)
        .args(["-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=false"])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null()))
        .output()
        .ok()?;
    Some((output.status.success(), String::from_utf8_lossy(&output.stdout).into_owned(), String::from_utf8_lossy(&output.stderr).into_owned()))
}

fn read_unpushed(dir: &Path) -> Option<Unpushed> {
    let (ok, log, _) = worktree_git(dir, &["log", "--no-show-signature", &format!("--max-count={UNPUSHED_CAP}"), "--format=%H%x00%s", "HEAD", "--not", "--remotes", "--"])?;
    if !ok {
        return None;
    }
    let commits: Vec<(&str, &str)> = log.lines().filter_map(|line| line.split_once('\0')).filter(|(sha, _)| !sha.is_empty()).collect();
    let (head, subject) = *commits.first()?;
    let branch = worktree_git(dir, &["symbolic-ref", "-q", "--short", "HEAD"])
        .filter(|(ok, _, _)| *ok)
        .map(|(_, out, _)| out.trim().to_string())
        .filter(|branch| !branch.is_empty());
    Some(Unpushed { branch, count: commits.len(), head_sha: head.to_string(), short_sha: head.chars().take(7).collect(), subject: subject.to_string() })
}

/// `root` is the config folder whose `jobs` and `sessions` are checked for
/// other sessions that use the worktree.
fn remove_worktree_checked(root: &Path, id: &str, state: &Map<String, Value>, discard: Option<&(String, String)>) -> std::result::Result<Option<String>, KeptReason> {
    let path = Path::new(state_str(state, "worktreePath"));
    if path.as_os_str().is_empty() || !path.try_exists().map_err(|_| KeptReason::RecordsUnreadable)? {
        return Ok(None);
    }
    let real = crate::platform::canonicalize(path).map_err(|_| KeptReason::RecordsUnreadable)?;
    if let Some(other) = sibling_claim(&root.join("jobs"), id, path, &real)? {
        return Ok(Some(other));
    }
    if let Some(holder) = crate::agentview::worktree_occupant(root, id, &real, path) {
        return Err(KeptReason::Occupied(holder));
    }
    if !real.parent().is_some_and(|dir| dir.ends_with(".claude/worktrees")) {
        return Err(KeptReason::RemoveFailed("It isn't directly under a .claude/worktrees directory, so it is never deleted automatically".into()));
    }
    if !real.join(".git").exists() {
        return Err(KeptReason::UncheckedFiles);
    }
    let digest = worktree_digest(&real);
    let consented = discard.is_some_and(|(sha, pin)| {
        *pin == digest && worktree_git(&real, &["rev-parse", "HEAD"]).is_some_and(|(ok, out, _)| ok && out.trim() == sha)
    });
    let status = worktree_git(&real, &["status", "--porcelain"]);
    let dirty = status.as_ref().is_none_or(|(ok, out, _)| !ok || !out.trim().is_empty());
    if dirty && !consented {
        return Err(KeptReason::Dirty);
    }
    if !consented {
        if let Some(unpushed) = read_unpushed(&real) {
            return Err(KeptReason::Unpushed { unpushed, digest });
        }
    }
    let mut remove = vec!["worktree", "remove"];
    if consented {
        remove.push("--force");
    }
    let target = real.to_string_lossy().into_owned();
    remove.push(&target);
    let common = worktree_git(&real, &["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .filter(|(ok, _, _)| *ok)
        .map(|(_, out, _)| PathBuf::from(out.trim()));
    let root = common.as_deref().and_then(Path::parent).map(Path::to_path_buf).unwrap_or_else(|| real.clone());
    match worktree_git(&root, &remove) {
        Some((true, _, _)) => {
            let branch = state_str(state, "worktreeBranch");
            if !branch.is_empty() {
                let _ = worktree_git(&root, &["branch", if consented { "-D" } else { "-d" }, branch]);
            }
            Ok(None)
        }
        Some((false, _, stderr)) => Err(KeptReason::RemoveFailed(stderr.lines().next().unwrap_or_default().trim().trim_start_matches("fatal: ").to_string())),
        None => Err(KeptReason::RemoveFailed("git could not be run".into())),
    }
}

// Only an identical saved path transfers ownership. An alias to the same
// directory protects the files but cannot establish who owns them.
fn sibling_claim(jobs: &Path, id: &str, recorded: &Path, real: &Path) -> std::result::Result<Option<String>, KeptReason> {
    let entries = match std::fs::read_dir(jobs) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(KeptReason::RecordsUnreadable),
    };
    let mut refusal = None;
    for entry in entries {
        let entry = entry.map_err(|_| KeptReason::RecordsUnreadable)?;
        let other = entry.file_name();
        if other == id || !entry.file_type().map_err(|_| KeptReason::RecordsUnreadable)?.is_dir() {
            continue;
        }
        let record = entry.path().join("state.json");
        let Some(state) = read_record(&record) else {
            if !matches!(std::fs::metadata(&record), Err(error) if error.kind() == std::io::ErrorKind::NotFound) {
                refusal.get_or_insert(KeptReason::RecordsUnreadable);
            }
            continue;
        };
        let path = Path::new(state_str(&state, "worktreePath"));
        if path.as_os_str().is_empty() {
            continue;
        }
        let name = other.to_str().filter(|name| valid_job_id(name));
        if path.as_os_str() == recorded.as_os_str() {
            return name.map(|s| Some(s.to_string())).ok_or(KeptReason::RecordsUnreadable);
        }
        if path == real || crate::platform::canonicalize(path).is_ok_and(|resolved| resolved == real) {
            if !settled(&state) {
                refusal = Some(KeptReason::InUse(name.map(str::to_string)));
            } else if !matches!(refusal, Some(KeptReason::InUse(_))) {
                refusal = Some(KeptReason::Shared);
            }
        }
    }
    refusal.map_or(Ok(None), Err)
}

fn remove_job_with_worktree(id: &str, discard: Option<&(String, String)>) -> std::result::Result<(Option<String>, Option<String>), RmRefusal> {
    let missing = || RmRefusal::Error(format!("No session matching '{id}'"));
    let _serial = lock_wake(id).map_err(|_| missing())?;
    let _state_serial = lock_job(id, ".state.lock").ok_or_else(missing)?;
    let state = read_state(id).ok_or_else(missing)?;
    if !worker_ended(id, &state) && !settled_without_process(&state) {
        return Err(RmRefusal::Error(format!("Cannot remove {id}: the worker has not been stopped.")));
    }
    let path = state_str(&state, "worktreePath");
    let shared = remove_worktree_checked(&crate::config::config_dir(), id, &state, discard)
        .map_err(|reason| RmRefusal::Kept { path: path.to_string(), reason })?;
    remove_job_files(&job_dir(id)).map_err(|_| RmRefusal::Error(format!("Failed to remove job '{id}'")))?;
    Ok(((!path.is_empty()).then(|| path.to_string()), shared))
}
pub(crate) enum RemoveError {
    Changed(String),
    Other(String),
}

impl From<String> for RemoveError {
    fn from(error: String) -> Self { Self::Other(error) }
}

pub(crate) fn remove_job(id: &str) -> std::result::Result<(), String> {
    remove_job_checked(id, None, None, None).map_err(|error| match error {
        RemoveError::Changed(message) | RemoveError::Other(message) => message,
    })
}

fn guarded_evict_result(reply: &Value) -> std::result::Result<(), String> {
    if reply.get("ok") == Some(&Value::Bool(true))
        && reply.get("op").and_then(Value::as_str) == Some("guarded-evict-v1")
        && reply.get("evicted") == Some(&Value::Bool(true)) {
        return Ok(());
    }
    let error = reply_error(reply);
    if matches!(reply.get("code").and_then(Value::as_str), Some("ETIMEOUT" | "ENOCONN")) {
        Err(format!("Couldn't confirm removal \u{2014} {error}; the service may have accepted the request"))
    } else if reply.get("accepted") == Some(&Value::Bool(true)) {
        Err(format!("Removal was accepted but not completed \u{2014} {error}"))
    } else {
        Err(format!("Couldn't remove \u{2014} {error}"))
    }
}

pub(crate) fn guarded_evict_job(id: &str, identity: &JobIdentity, version: &JobVersion) -> std::result::Result<(), String> {
    let identity = identity.wire();
    let version = version.wire();
    let reply = crate::daemon_client::kill(id, crate::daemon_client::KillMode::GuardedEvict {
        identity: &identity, version: &version,
    });
    guarded_evict_result(&reply)
}

pub(crate) fn remove_job_checked(id: &str, identity: Option<&JobIdentity>, status: Option<&JobStatus>, group_unchanged: Option<&dyn Fn() -> bool>) -> std::result::Result<(), RemoveError> {
    let missing = || {
        let message = format!("No session matching '{id}'");
        if identity.is_some() { RemoveError::Changed(message) } else { RemoveError::Other(message) }
    };
    if !valid_job_id(id) || read_state(id).is_none() {
        return Err(missing());
    }
    // Held from the liveness check through the delete: no wake (an attach
    // or respawn) can start a session for the job meanwhile, and one waiting
    // finds the job gone.
    let _serial = lock_wake(id).map_err(|_| missing())?;
    remove_job_locked(id, identity, status, group_unchanged)
}

pub(crate) fn remove_job_locked(id: &str, identity: Option<&JobIdentity>, status: Option<&JobStatus>, group_unchanged: Option<&dyn Fn() -> bool>) -> std::result::Result<(), RemoveError> {
    let missing = || {
        let message = format!("No session matching '{id}'");
        if identity.is_some() { RemoveError::Changed(message) } else { RemoveError::Other(message) }
    };
    let _state_serial = if status.is_some() {
        Some(lock_job(id, ".state.lock").ok_or_else(missing)?)
    } else {
        None
    };
    let state = read_state(id).ok_or_else(missing)?;
    if identity.is_some_and(|expected| job_identity(id).as_ref() != Some(expected)) {
        return Err(RemoveError::Changed(format!("Cannot remove {id}: the job has changed.")));
    }
    if status.is_some_and(|expected| &status_of(&state) != expected) {
        return Err(RemoveError::Changed(format!("Cannot remove {id}: its state has changed.")));
    }
    if !worker_ended(id, &state) && !settled_without_process(&state) {
        return Err(RemoveError::Other(format!("Cannot remove {id}: the worker has not been stopped.")));
    }
    if group_unchanged.is_some_and(|check| !check()) {
        return Err(RemoveError::Changed(format!("Cannot remove {id}: the group has changed.")));
    }
    // The session's worktree goes first, behind the same safety checks as
    // `claude rm`; the agents view shows why one is kept.
    if let Err(reason) = remove_worktree_checked(&crate::config::config_dir(), id, &state, None) {
        return Err(RemoveError::Other(kept_text(&reason, id).row));
    }
    let dir = job_dir(id);
    remove_job_files(&dir).map_err(|_| format!("Failed to remove job '{id}'"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_promoted_past_session_waits_for_a_prompt_under_its_own_id() {
        let session = Uuid::new_v4().to_string();
        let cwd = std::env::temp_dir();
        let transcript = cwd.join(format!("{session}.jsonl"));
        let short = promote_session(&session, "fix the parser", &cwd, &transcript).unwrap();
        assert_eq!(short, session[..8]);
        let state = read_state(&short).unwrap();
        for (key, value) in [
            ("state", json!("working")),
            ("detail", json!("(idle \u{2014} send a prompt to start)")),
            ("tempo", json!("blocked")),
            ("needs", json!("send a prompt to start")),
            ("inFlight", json!({"tasks": 0, "queued": 0, "kinds": []})),
            ("output", Value::Null),
            ("children", Value::Null),
            ("linkScanOffset", json!(0)),
            ("linkScanPath", json!(transcript.display().to_string())),
            ("template", json!("bg")),
            ("respawnFlags", json!([])),
            ("bgIsolation", json!("none")),
            ("interactiveLineage", json!(true)),
            ("intent", json!("fix the parser")),
            ("name", json!("fix the parser")),
            ("sessionId", json!(session)),
            ("resumeSessionId", json!(session)),
            ("daemonShort", json!(short)),
            ("cwd", json!(cwd.display().to_string())),
            ("firstTerminalAt", Value::Null),
            ("backend", json!("daemon")),
        ] {
            assert_eq!(state.get(key), Some(&value), "{key}");
        }
        assert!(state.get("providerEnv").is_some_and(Value::is_object));
        assert!(promote_session(&session, "again", &cwd, &transcript).is_err());
        let _ = remove_job_files(&job_dir(&short));
    }
    #[test]
    fn a_shell_oauth_token_is_refused_only_when_the_running_service_lacks_it() {
        assert_eq!(token_verdict(Some(true), || true), None);
        assert_eq!(token_verdict(Some(false), || false), Some(OAUTH_TOKEN_UNREACHABLE));
        assert_eq!(token_verdict(None, || true), Some(OAUTH_TOKEN_UNREACHABLE));
        assert_eq!(token_verdict(None, || false), None);
    }

    #[test]
    fn a_shell_oauth_token_is_checked_only_when_it_may_sign_in_elsewhere() {
        let base = TokenCheckGate {
            explicit_profile: true,
            saved_organization: None,
            answering_organization: None,
            pin_env_oauth: true,
            steady_anchor: true,
            first_party: true,
            remote_session: false,
            host_routed: false,
        };
        assert!(token_check_wanted(&base));
        let implicit = TokenCheckGate { explicit_profile: false, ..base };
        assert!(!token_check_wanted(&implicit));
        assert!(token_check_wanted(&TokenCheckGate { saved_organization: Some("ORG-A"), answering_organization: Some("org-b"), ..implicit }));
        assert!(!token_check_wanted(&TokenCheckGate { saved_organization: Some("ORG-A"), answering_organization: Some("org-a"), ..implicit }));
        for gate in [
            TokenCheckGate { pin_env_oauth: false, ..base },
            TokenCheckGate { steady_anchor: false, ..base },
            TokenCheckGate { first_party: false, ..base },
            TokenCheckGate { remote_session: true, ..base },
            TokenCheckGate { host_routed: true, ..base },
        ] {
            assert!(!token_check_wanted(&gate));
        }
    }
    #[test]
    fn rm_without_an_id_or_with_a_bad_value_prints_its_usage() {
        let args = |words: &[&str]| words.iter().map(|word| word.to_string()).collect::<Vec<_>>();
        assert_eq!(parse_rm_args(&[]).err().as_deref(), Some(""));
        assert_eq!(format!("{}{RM_USAGE}", parse_rm_args(&[]).err().unwrap()), "Usage: claude rm <id> [--discard-unpushed <commit>@<worktree-id>] [--force-remove-worktree <worktree-id>]\n");
        assert_eq!(
            parse_rm_args(&args(&["abcd", "--discard-unpushed", "nope"])).err().as_deref(),
            Some("option '--discard-unpushed' takes the <commit>@<worktree-id> value shown by a previous 'claude rm <id>' refusal\n")
        );
        assert_eq!(parse_rm_args(&args(&["abcd", "--bogus"])).err().as_deref(), Some("unknown option '--bogus'\n"));
        let sha = "a".repeat(40);
        let pin = "b".repeat(32);
        let parsed = parse_rm_args(&args(&["abcd", &format!("--discard-unpushed={sha}@{pin}")])).ok().unwrap();
        assert_eq!((parsed.id.as_str(), parsed.discard), ("abcd", Some((sha, pin))));
    }
    #[test]
    fn rm_keeps_a_worktree_with_work_and_removes_it_once_the_discard_is_confirmed() {
        let root = std::env::temp_dir().join(format!("bg-rm-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |dir: &Path, args: &[&str]| assert!(std::process::Command::new("git").env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1").arg("-C").arg(dir).args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null"]).args(args).output().unwrap().status.success());
        git(&repo, &["init", "-q"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "base"]);
        let tree = repo.join(".claude/worktrees/wt");
        git(&repo, &["worktree", "add", "-q", "-b", "job-branch", tree.to_str().unwrap()]);
        let state: Map<String, Value> = serde_json::from_value(json!({"worktreePath": tree, "worktreeBranch": "job-branch"})).unwrap();
        std::fs::write(tree.join("notes.txt"), "work").unwrap();
        let dirty = remove_worktree_checked(&root, "abcd1234", &state, None).unwrap_err();
        assert_eq!(dirty, KeptReason::Dirty);
        assert_eq!(kept_text(&dirty, "abcd1234").cli[0], "The worktree has uncommitted changes. Deleting it would lose them.");
        git(&tree, &["add", "notes.txt"]);
        git(&tree, &["commit", "-q", "-m", "add notes"]);
        let KeptReason::Unpushed { unpushed, digest } = remove_worktree_checked(&root, "abcd1234", &state, None).unwrap_err() else { panic!("expected unpushed") };
        assert_eq!(unpushed.count, 2);
        assert_eq!(unpushed_summary(&unpushed), "2 unpushed commits on job-branch");
        let text = kept_text(&KeptReason::Unpushed { unpushed: unpushed.clone(), digest: digest.clone() }, "abcd1234");
        assert_eq!(text.cli[0], format!("2 unpushed commits on job-branch: {} add notes and 1 more. They exist on no remote, so deleting the worktree would lose them.", unpushed.short_sha));
        assert!(text.cli[1].ends_with(&format!("claude rm abcd1234 --discard-unpushed {}@{digest}", unpushed.head_sha)));
        let stale = ("0".repeat(40), digest.clone());
        assert!(remove_worktree_checked(&root, "abcd1234", &state, Some(&stale)).is_err());
        assert_eq!(remove_worktree_checked(&root, "abcd1234", &state, Some(&(unpushed.head_sha.clone(), digest))), Ok(None));
        assert!(!tree.exists());
        let _ = std::fs::remove_dir_all(&root);
    }
    #[test]
    fn a_worktree_another_session_records_survives_even_a_confirmed_discard() {
        let root = std::env::temp_dir().join(format!("bg-rm-shared-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |dir: &Path, args: &[&str]| assert!(std::process::Command::new("git").env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1").arg("-C").arg(dir).args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null"]).args(args).output().unwrap().status.success());
        git(&repo, &["init", "-q"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "base"]);
        let tree = repo.join(".claude/worktrees/wt");
        git(&repo, &["worktree", "add", "-q", "-b", "job-branch", tree.to_str().unwrap()]);
        std::fs::write(tree.join("notes.txt"), "the other session's work").unwrap();
        let state: Map<String, Value> = serde_json::from_value(json!({"worktreePath": tree, "worktreeBranch": "job-branch"})).unwrap();
        let jobs = root.join("jobs");
        let record = |id: &str, body: &str| {
            std::fs::create_dir_all(jobs.join(id)).unwrap();
            std::fs::write(jobs.join(id).join("state.json"), body).unwrap();
        };
        // The record being deleted is not its own sibling.
        record("abcd1234", &json!({"worktreePath": tree, "state": "done", "tempo": "idle"}).to_string());
        let (_, sha, _) = worktree_git(&tree, &["rev-parse", "HEAD"]).unwrap();
        let consent = (sha.trim().to_string(), worktree_digest(&crate::platform::canonicalize(&tree).unwrap()));
        // A finished session that names the tree, by a path that resolves to it.
        record("eeee0001", &json!({"worktreePath": tree.join("../wt"), "state": "done", "tempo": "idle"}).to_string());
        let shared = remove_worktree_checked(&root, "abcd1234", &state, Some(&consent)).unwrap_err();
        assert_eq!(shared, KeptReason::Shared);
        assert_eq!(kept_text(&shared, "abcd1234").row, "worktree also recorded by another session \u{2014} remove it yourself if you don't need it");
        // A running one claims it before any finished record counts.
        record("eeee0002", &json!({"worktreePath": tree, "state": "working", "tempo": "active"}).to_string());
        assert_eq!(remove_worktree_checked(&root, "abcd1234", &state, Some(&consent)), Ok(Some("eeee0002".into())));
        assert_eq!(std::fs::read_to_string(tree.join("notes.txt")).unwrap(), "the other session's work");
        std::fs::remove_dir_all(jobs.join("eeee0001")).unwrap();
        std::fs::remove_dir_all(jobs.join("eeee0002")).unwrap();
        // A record that can't be read may name the tree.
        record("eeee0003", "{not json");
        assert_eq!(remove_worktree_checked(&root, "abcd1234", &state, Some(&consent)), Err(KeptReason::RecordsUnreadable));
        assert!(tree.join("notes.txt").exists());
        std::fs::remove_dir_all(jobs.join("eeee0003")).unwrap();
        // A live session working inside the tree keeps it too.
        let sessions = root.join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let mut neighbour = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        std::fs::write(sessions.join(format!("{}.json", neighbour.id())),
            json!({"kind": "interactive", "cwd": tree.join("src"), "sessionId": Uuid::new_v4().to_string()}).to_string()).unwrap();
        let occupied = remove_worktree_checked(&root, "abcd1234", &state, Some(&consent));
        let _ = neighbour.kill();
        let _ = neighbour.wait();
        assert_eq!(occupied, Err(KeptReason::Occupied(format!("pid {}, interactive", neighbour.id()))));
        std::fs::remove_dir_all(&sessions).unwrap();
        assert_eq!(remove_worktree_checked(&root, "abcd1234", &state, Some(&consent)), Ok(None));
        assert!(!tree.exists());
        let _ = std::fs::remove_dir_all(&root);
    }
    #[test]
    fn a_respawn_refuses_a_conversation_another_live_session_holds() {
        use crate::agentview::Holder;
        let bg = |job: &str| Holder { interactive: false, job: Some(job.to_string()) };
        let terminal = Holder { interactive: true, job: None };
        assert_eq!(resume_conflict("abcd1234", &[bg("abcd1234")]), None);
        assert_eq!(
            resume_conflict("abcd1234", &[bg("ffff0000")]),
            Some("This conversation is already open in another running Claude session \u{2014} use that one, or close it and try again")
        );
        assert_eq!(resume_conflict("abcd1234", &[bg("ffff0000"), terminal]), Some("Can't open \u{2014} this session is running in another terminal"));
    }
    #[test]
    fn fleet_draft_uses_native_path_and_transition_shape() {
        let jobs = std::env::temp_dir().join(format!("bg-draft-{}", Uuid::new_v4()));
        let cwd = "/private/tmp/ibg-cqr93egd/cwd";
        let path = jobs.join(".draft-44579e74");
        save_fleet_draft_at(&jobs, cwd, Some("n:"), None).unwrap();
        #[cfg(unix)]
        assert_eq!(crate::platform::mode(&std::fs::metadata(&path).unwrap()) & 0o777, 0o600);
        let read = || serde_json::from_slice::<Value>(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(read()["q"], "n:");
        assert_eq!(read()["collapsed"], json!([]));
        assert!(read()["ts"].as_i64().unwrap() > 0);
        save_fleet_draft_at(&jobs, cwd, Some("n:main"), None).unwrap();
        assert_eq!(read()["q"], "n:main");
        save_fleet_draft_at(&jobs, cwd, Some("main"), None).unwrap();
        assert_eq!(read()["q"], "main");
        save_fleet_draft_at(&jobs, cwd, Some(""), None).unwrap();
        assert!(!path.exists());
        save_fleet_draft_at(&jobs, cwd, None, Some(true)).unwrap();
        assert_eq!(read()["collapsed"], json!(["state:blocked"]));
        assert_eq!(read()["q"], "");
        std::fs::write(&path, br#"{"q":"old","collapsed":["future:key","state:blocked"],"ts":1}"#).unwrap();
        save_fleet_draft_at(&jobs, cwd, Some("n:main"), None).unwrap();
        assert_eq!(read()["collapsed"], json!(["future:key", "state:blocked"]));
        save_fleet_draft_at(&jobs, cwd, None, Some(false)).unwrap();
        assert_eq!(read()["collapsed"], json!(["future:key"]));
        assert_eq!(read()["q"], "n:main");
        save_fleet_draft_at(&jobs, cwd, Some(""), None).unwrap();
        assert_eq!(read()["collapsed"], json!(["future:key"]));
        std::fs::remove_dir_all(&jobs).unwrap();
        std::fs::write(&jobs, "not a directory").unwrap();
        assert!(save_fleet_draft_at(&jobs, cwd, Some("n:"), None).is_err());
        std::fs::remove_file(&jobs).unwrap();
    }

    #[test]
    fn fleet_draft_preserves_unexpected_files_and_symlinks() {
        let jobs = std::env::temp_dir().join(format!("bg-draft-{}", Uuid::new_v4()));
        std::fs::create_dir(&jobs).unwrap();
        let cwd = "/private/tmp/ibg-cqr93egd/cwd";
        let path = jobs.join(".draft-44579e74");
        std::fs::write(&path, b"not a draft").unwrap();
        assert!(save_fleet_draft_at(&jobs, cwd, Some("n:"), None).is_err());
        assert!(save_fleet_draft_at(&jobs, cwd, Some(""), None).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"not a draft");
        std::fs::remove_file(&path).unwrap();
        let target = jobs.join("foreign");
        std::fs::write(&target, b"foreign").unwrap();
        crate::platform::symlink(&target, &path).unwrap();
        assert!(save_fleet_draft_at(&jobs, cwd, Some("n:"), None).is_err());
        assert!(save_fleet_draft_at(&jobs, cwd, Some(""), None).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"foreign");
        assert!(std::fs::symlink_metadata(&path).unwrap().file_type().is_symlink());
        std::fs::remove_dir_all(&jobs).unwrap();
    }

    #[test]
    fn guarded_evict_reports_refusal_partial_and_unknown_truthfully() {
        assert!(guarded_evict_result(&json!({"ok": true, "op": "guarded-evict-v1", "evicted": true})).is_ok());
        assert_eq!(guarded_evict_result(&json!({"ok": false, "code": "EFIXTURE", "error": "refused"})).unwrap_err(),
            "Couldn't remove — refused");
        assert!(guarded_evict_result(&json!({"ok": false, "accepted": true, "error": "worker pending"}))
            .unwrap_err().contains("accepted but not completed"));
        assert!(guarded_evict_result(&json!({"ok": false, "code": "ETIMEOUT", "error": "timeout"}))
            .unwrap_err().contains("may have accepted"));
        assert!(guarded_evict_result(&json!({"ok": true, "op": "kill"})).is_err());
    }

    #[test]
    fn guarded_stop_refuses_replaced_record_without_marking_it() {
        let dir = std::env::temp_dir().join(format!("bg-evict-{}", Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("state.json");
        let initial = json!({"sessionId": "first", "createdAt": "original", "state": "blocked"});
        write_private(&path, &initial).unwrap();
        let identity = identity_in(&dir, initial.as_object().unwrap()).unwrap();
        let frozen = version_at(&path).unwrap();
        write_private(&path, &initial).unwrap();
        let before = std::fs::read(&path).unwrap();
        assert!(request_stop_guarded_in(&dir, &identity, &frozen).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let current = version_at(&path).unwrap();
        request_stop_guarded_in(&dir, &identity, &current).unwrap();
        let after: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(after["stopRequested"], true);
        assert_eq!(after["sessionId"], "first");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn checked_status_distinguishes_worker_generations() {
        let first = json!({"state": "blocked", "tempo": "idle", "workerPid": 42, "workerIdentity": "first"});
        let restarted = json!({"state": "blocked", "tempo": "idle", "workerPid": 42, "workerIdentity": "second"});
        let later_pid = json!({"state": "blocked", "tempo": "idle", "workerPid": 43, "workerIdentity": "first"});
        let status = status_of(first.as_object().unwrap());
        assert_ne!(status, status_of(restarted.as_object().unwrap()));
        assert_ne!(status, status_of(later_pid.as_object().unwrap()));
    }

    #[test]
    fn checked_version_rejects_same_content_atomic_replacement() {
        let dir = std::env::temp_dir().join(format!("bg-version-{}", Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("state.json");
        let replacement = dir.join("replacement");
        let data = br#"{"state":"blocked","tempo":"idle"}"#;
        std::fs::write(&path, data).unwrap();
        let frozen = version_at(&path).unwrap();
        assert_eq!(frozen, version_at(&path).unwrap());
        assert!(version_matches(&path, &frozen));
        std::fs::write(&replacement, data).unwrap();
        std::fs::rename(&replacement, &path).unwrap();
        assert_ne!(frozen, version_at(&path).unwrap());
        assert!(!version_matches(&path, &frozen));
        std::fs::remove_file(&path).unwrap();
        assert!(version_at(&path).is_none());
        assert!(!version_matches(&path, &frozen));
        std::fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn checked_rename_preserves_state_and_refuses_a_reused_identity() {
        let dir = std::env::temp_dir().join(format!("bg-rename-{}", Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("state.json");
        let initial = json!({
            "sessionId": "first", "createdAt": "original", "name": "old",
            "updatedAt": "old", "state": "blocked", "backend": "custom",
            "children": ["child"], "linkScanOffset": 42, "output": "kept",
            "respawnFlags": ["--model", "haiku"], "unknown": {"nested": true}
        });
        std::fs::write(&path, serde_json::to_vec(&initial).unwrap()).unwrap();
        let identity = identity_in(&dir, initial.as_object().unwrap()).unwrap();
        let lock = lock_job_in(&dir, ".state.lock").unwrap();
        let other_dir = dir.clone();
        let other_identity = identity.clone();
        let thread = std::thread::spawn(move || rename_job_in(&other_dir, "job", &other_identity, "漢字 é Å"));
        let mut concurrent = initial.clone();
        concurrent["state"] = json!("running");
        std::fs::write(&path, serde_json::to_vec(&concurrent).unwrap()).unwrap();
        drop(lock);
        thread.join().unwrap().unwrap();
        let mut actual: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(actual["name"], "漢字 é Å");
        assert_eq!(actual["nameSource"], "user");
        assert_ne!(actual["updatedAt"], "old");
        #[cfg(unix)]
        assert_eq!(crate::platform::mode(&std::fs::metadata(&path).unwrap()) & 0o777, 0o600);
        actual["name"] = json!("old");
        actual["updatedAt"] = json!("old");
        actual.as_object_mut().unwrap().remove("nameSource");
        assert_eq!(actual["firstTerminalAt"], Value::Null);
        actual.as_object_mut().unwrap().remove("firstTerminalAt");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "lock files are gone once released");
        assert_eq!(actual, concurrent);

        concurrent["sessionId"] = json!("replacement");
        let replacement = serde_json::to_vec(&concurrent).unwrap();
        std::fs::write(&path, &replacement).unwrap();
        assert!(rename_job_in(&dir, "job", &identity, "wrong").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), replacement);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn checked_rename_adds_native_defaults_and_empty_or_invalid_state_never_writes() {
        let dir = std::env::temp_dir().join(format!("bg-rename-{}", Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("state.json");
        let initial = json!({"sessionId": "first", "createdAt": "original", "name": "old"});
        let bytes = serde_json::to_vec(&initial).unwrap();
        std::fs::write(&path, &bytes).unwrap();
        let identity = identity_in(&dir, initial.as_object().unwrap()).unwrap();
        rename_job_in(&dir, "job", &identity, "").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        rename_job_in(&dir, "job", &identity, "new").unwrap();
        let actual: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(actual["backend"], "daemon");
        assert_eq!(actual["children"], Value::Null);
        assert_eq!(actual["linkScanOffset"], 0);
        assert_eq!(actual["output"], Value::Null);
        assert_eq!(actual["respawnFlags"], json!([]));
        assert_eq!(actual["nameSource"], "user");
        std::fs::write(&path, b"{bad").unwrap();
        assert!(rename_job_in(&dir, "job", &identity, "new").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"{bad");
        std::fs::remove_file(&path).unwrap();
        assert!(rename_job_in(&dir, "job", &identity, "new").is_err());
        assert!(!path.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn worker_lifecycle_lives_in_a_sidecar_bound_to_its_job() {
        let root = std::env::temp_dir().join(format!("bg-lifecycle-{}", Uuid::new_v4()));
        let dir = root.join("jobs").join("abcd1234");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");
        let side = root.join("daemon").join("lifecycle").join("abcd1234.json");
        assert_eq!(lifecycle_path(&path), Some(side.clone()));
        let mut state = json!({"state": "working", "createdAt": "c", "workerPid": 7, "workerAlive": true, "stopRequested": true})
            .as_object().unwrap().clone();
        write_record(&path, &state).unwrap();
        let stored: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(stored, json!({"state": "working", "createdAt": "c"}));
        assert_eq!(read_record(&path).unwrap(), state);
        let before = version_at(&path).unwrap();
        state.insert("workerAlive".into(), json!(false));
        state.remove("stopRequested");
        write_record(&path, &state).unwrap();
        assert!(version_at(&path).unwrap() != before);
        assert_eq!(read_record(&path).unwrap()["workerAlive"], false);
        assert!(read_record(&path).unwrap().get("stopRequested").is_none());
        std::fs::write(&path, br#"{"state":"working","createdAt":"other"}"#).unwrap();
        assert!(read_record(&path).unwrap().get("workerPid").is_none());
        std::fs::write(&path, br#"{"state":"working","createdAt":"c"}"#).unwrap();
        state.retain(|key, _| !LIFECYCLE_KEYS.contains(&key.as_str()));
        write_record(&path, &state).unwrap();
        assert!(!side.exists());
        state.insert("workerPid".into(), json!(9));
        write_record(&path, &state).unwrap();
        remove_job_files(&dir).unwrap();
        assert!(!dir.exists() && !side.exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn frame_links_are_keyed_by_the_artifact_they_name() {
        let id = "0123abcd-0000-4000-8000-00000000beef";
        let key = format!("frame:{id}");
        assert_eq!(frame_key(&format!("https://claude.ai/code/artifact/my-chart-{id}?sk=x")), key);
        assert_eq!(frame_key(&format!("https://www.claude.ai/artifact/{id}")), key);
        assert_eq!(frame_key(&format!("https://{id}.frame.claudeusercontent.com/index.html")), key);
        assert_eq!(frame_key("https://claude.ai/artifact/1111111111111111111111"),
            "frame:00000000-0000-0000-0000-000000000000");
        let overflow = format!("https://claude.ai/artifact/{}", "z".repeat(22));
        assert_eq!(frame_key(&overflow), format!("frame:{overflow}"));
        assert_eq!(frame_key("https://example.com/a"), "frame:https://example.com/a");
    }

    #[test]
    fn link_scan_reads_to_the_last_full_line_and_merges_links() {
        let path = std::env::temp_dir().join(format!("bg-scan-{}.jsonl", Uuid::new_v4()));
        let first = "{\"type\":\"user\"}\n{\"type\":\"pr-link\",\"prUrl\":\"https://x/pr/7\",\"prNumber\":7}\n";
        std::fs::write(&path, format!("{first}{{\"type\":\"partial")).unwrap();
        let scan = scan_link_records(&path, &Value::Null, 0);
        assert_eq!(scan.offset, first.len() as u64);
        assert_eq!(scan.children, json!([{"id": "7", "href": "https://x/pr/7", "kind": "pr"}]));
        assert!(scan.worktree.is_none());
        let again = scan_link_records(&path, &scan.children, scan.offset);
        assert_eq!(again.offset, first.len() as u64);
        assert_eq!(again.children, scan.children);
        std::fs::write(&path, "{\"type\":\"worktree-state\",\"worktreeSession\":null}\n").unwrap();
        let left = scan_link_records(&path, &scan.children, 0);
        assert_eq!(left.worktree, Some(None));
        assert_eq!(left.children, scan.children);
        let unchanged = scan_link_records(&path.with_extension("missing"), &Value::Null, 5);
        assert_eq!(unchanged.offset, 5);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn pin_initialization_preserves_an_uncoordinated_existing_file() {
        let jobs = std::env::temp_dir().join(format!("bg-pins-{}", Uuid::new_v4()));
        std::fs::create_dir(&jobs).unwrap();
        let path = jobs.join("pins.json");
        std::fs::write(&path, b"[\"native\"]").unwrap();
        init_pins(&jobs).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"[\"native\"]");
        assert_eq!(std::fs::read_dir(&jobs).unwrap().count(), 1);
        std::fs::remove_dir_all(&jobs).unwrap();
    }

    #[test]
    fn pin_initialization_never_overwrites_a_toggle() {
        let jobs = std::env::temp_dir().join(format!("bg-pins-{}", Uuid::new_v4()));
        let lock = lock_pins(&jobs, false).unwrap();
        assert!(init_pins(&jobs).is_err());
        assert!(!jobs.join("pins.json").exists());
        drop(lock);
        assert_eq!(toggle_pin_in(&jobs, "81d8c33c").unwrap(), vec!["81d8c33c"]);
        init_pins(&jobs).unwrap();
        assert_eq!(read_pins(&jobs).unwrap(), vec!["81d8c33c"]);
        std::fs::remove_file(jobs.join("pins.json")).unwrap();
        init_pins(&jobs).unwrap();
        assert_eq!(toggle_pin_in(&jobs, "81d8c33c").unwrap(), vec!["81d8c33c"]);
        std::fs::remove_dir_all(&jobs).unwrap();
    }

    #[test]
    fn pins_round_trip_and_reject_corrupt_files() {
        let jobs = std::env::temp_dir().join(format!("bg-pins-{}", Uuid::new_v4()));
        assert!(read_pins(&jobs).unwrap().is_empty());
        assert_eq!(toggle_pin_in(&jobs, "81d8c33c").unwrap(), vec!["81d8c33c"]);
        let path = jobs.join("pins.json");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[\n  \"81d8c33c\"\n]");
        #[cfg(unix)]
        assert_eq!(crate::platform::mode(&std::fs::metadata(&path).unwrap()) & 0o777, 0o600);
        assert!(toggle_pin_in(&jobs, "81d8c33c").unwrap().is_empty());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[]");
        std::fs::write(&path, b"{bad").unwrap();
        assert!(read_pins(&jobs).is_err());
        assert!(toggle_pin_in(&jobs, "other").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"{bad");
        assert!(toggle_pin_in(&jobs, "../bad").is_err());
        std::fs::remove_dir_all(&jobs).unwrap();
    }

    #[test]
    fn concurrent_pin_updates_keep_each_other() {
        let jobs = std::env::temp_dir().join(format!("bg-pins-{}", Uuid::new_v4()));
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let threads: Vec<_> = (0..8).map(|index| {
            let jobs = jobs.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                loop {
                    match toggle_pin_in(&jobs, &format!("job{index}")) {
                        Ok(_) => break,
                        Err(error) if error.starts_with("Locking ") && error.contains("Lock file is already being held") => std::thread::yield_now(),
                        Err(error) => panic!("{error}"),
                    }
                }
            })
        }).collect();
        for thread in threads {
            thread.join().unwrap();
        }
        let mut pins = read_pins(&jobs).unwrap();
        pins.sort();
        assert_eq!(pins, (0..8).map(|index| format!("job{index}")).collect::<Vec<_>>());
        std::fs::remove_dir_all(&jobs).unwrap();
    }

    #[test]
    fn source_detail_folds_js_spaces_before_redaction_and_utf16_cut() {
        assert_eq!(source_detail("  SOURCE_SAFE \t password=synthetic_secret_8F2E  "), "SOURCE_SAFE password=[REDACTED]");
        assert_eq!(source_detail(&format!("SOURCE_UTF16 {}", "😀".repeat(80))), format!("SOURCE_UTF16 {}", "😀".repeat(53)));
        assert_eq!(source_detail(&format!("{}   word", "a".repeat(119))), format!("{} ", "a".repeat(119)));
        assert_eq!(source_detail("a\u{feff}b"), "a b");
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    #[test]
    fn initial_background_prompt_cannot_enable_permission_bypass() {
        use clap::Parser;

        let typed = strings(&[
            "--bg", "--disallowedTools", "Bash", "--settings", "settings.json",
            "--setting-sources", "project", "--disable-slash-commands", "--model", "haiku",
            "--permission-mode", "plan", "--session-id", "outer", "--", "--dangerously-skip-permissions",
        ]);
        let (cwd, settings) = if cfg!(windows) { ("C:\\w", "C:\\w\\settings.json") } else { ("/w", "/w/settings.json") };
        let line = crate::bg_argv::absolute_paths(&crate::bg_argv::rewrite(&typed, false).line, Path::new(cwd));
        let args = crate::bg_argv::launch_args("session", &line);
        let worker = crate::Cli::try_parse_from(std::iter::once("claude").chain(args.iter().map(String::as_str))).unwrap();
        assert_eq!(worker.prompt, strings(&["--dangerously-skip-permissions"]));
        assert!(!worker.dangerously_skip_permissions);
        assert_eq!(worker.session_id.as_deref(), Some("session"));
        assert_eq!(worker.settings.as_deref(), Some(settings));
        assert!(!worker.background);
    }

    #[test]
    fn saved_flags_cannot_override_the_resume_target() {
        let invalid = json!({"respawnFlags": ["--disable-slash-commands", "--resume", "other"]});
        assert!(job_flags(invalid.as_object().unwrap()).is_err());
    }

    #[test]
    fn initial_restrictions_are_saved_and_overlay_provider_on_restart() {
        let provider = json!({"CLAUDE_CODE_SAFE_MODE": "0", "ANTHROPIC_MODEL": "haiku"});
        let restrictions = json!({"CLAUDE_CODE_SAFE_MODE": "1", "CLAUDE_CODE_RESTRICTED": "1"});
        let launch_env = overlay_restrictions(provider.as_object().unwrap(), restrictions.as_object().unwrap());
        let state = json!({"providerEnv": provider, "restrictionEnv": restrictions});
        let restart_env = overlay_restrictions(state["providerEnv"].as_object().unwrap(), state["restrictionEnv"].as_object().unwrap());
        assert_eq!(launch_env, restart_env);
        let accepted = crate::bg_env::accepted_dispatch_env(Some(&Value::Object(restart_env)));
        assert_eq!(accepted.get("CLAUDE_CODE_SAFE_MODE").map(String::as_str), Some("1"));
        assert_eq!(accepted.get("CLAUDE_CODE_RESTRICTED").map(String::as_str), Some("1"));
        assert_eq!(accepted.get("ANTHROPIC_MODEL").map(String::as_str), Some("haiku"));
        let refused = crate::bg_env::accepted_dispatch_env(Some(&json!({
            "CLAUDE_CODE_SAFE_MODE": "0", "ARBITRARY_ENV": "1"
        })));
        assert!(refused.is_empty());
    }

    #[test]
    fn background_prompt_is_not_routed_as_a_subcommand() {
        use clap::Parser;

        for prompt in ["agents", "gateway", "respawn", "--help"] {
            let (launch, _) = initial_launch("session", prompt, &[]);
            let args: Vec<String> = serde_json::from_value(launch["args"].clone()).unwrap();
            assert_eq!(crate::root_subcommand_index_for_session(&args, true).0, None);
            let worker = crate::Cli::try_parse_from(std::iter::once("claude").chain(args.iter().map(String::as_str))).unwrap();
            assert_eq!(worker.prompt, strings(&[prompt]));
            assert!(worker.command.is_none());
        }
    }

    #[test]
    fn kept_parent_fork_drops_channels() {
        let flags = strings(&["--model", "haiku", "--channels", "server:a", "--channels=plugin:b@m", "--add-dir", "/a"]);
        assert!(check_worker_flags(&flags[..4], false).is_ok());
        assert_eq!(without_channels(&flags), strings(&["--model", "haiku", "--add-dir", "/a"]));
    }

    #[test]
    fn worker_flags_take_only_the_allowed_launch_settings() {
        let kept = strings(&["--reply-on-resume", "--model", "haiku", "--permission-mode", "auto", "--add-dir", "/a", "--add-dir", "/b"]);
        assert!(check_worker_flags(&kept, false).is_ok());
        assert!(check_worker_flags(&strings(&["--disable-slash-commands"]), false).is_ok());
        let mut prompted = kept.clone();
        prompted.extend(strings(&["--", "say hello"]));
        assert!(check_worker_flags(&prompted, true).is_ok());
        assert!(check_worker_flags(&prompted, false).is_err());
        assert!(check_worker_flags(&strings(&["--", "one", "two"]), true).is_err());
        assert!(check_worker_flags(&strings(&["--", " "]), true).is_err());
        assert!(check_worker_flags(&strings(&["--resume", "x"]), true).is_err());
        assert!(check_worker_flags(&strings(&["--model"]), false).is_err());
        assert!(check_worker_flags(&strings(&["--model", "--dangerously-skip-permissions"]), false).is_err());
        assert!(check_worker_flags(&strings(&["--permission-mode", "yolo"]), false).is_err());
        assert!(check_worker_flags(&strings(&["--model=haiku"]), false).is_err());
        assert!(check_worker_flags(&strings(&["--settings=--dangerously-skip-permissions", "--setting-sources="]), false).is_ok());
        assert!(check_worker_flags(&strings(&["--resume=other"]), false).is_err());
        assert!(check_worker_flags(&strings(&["--settings=ok", "--resume=other"]), false).is_err());
        assert!(check_worker_flags(&strings(&[r#"--agents={"x":{}}"#]), false).is_ok());
        assert!(check_worker_flags(&strings(&["--agents", "{}"]), false).is_ok());
        assert!(check_worker_flags(&strings(&["--agents", "agents.json"]), false).is_err());
        assert!(check_worker_flags(&strings(&["--agents=[]"]), false).is_err());
        assert!(check_worker_flags(&strings(&["--agents={"]), false).is_err());
        assert!(check_worker_flags(&strings(&["--", "--agents=agents.json"]), true).is_ok());
        assert_eq!(
            job_flags(json!({"respawnFlags": ["--agents=agents.json", "--allowed-tools", "Bash(git *)"]}).as_object().unwrap()).unwrap(),
            strings(&["--agents=agents.json", "--allowed-tools", "Bash(git *)"]),
        );
    }

    #[test]
    fn a_respawn_drops_only_environment_and_pool_flags() {
        assert_eq!(
            respawn_flag_filter(&strings(&["--model", "haiku", "--environment", "e1", "--pool=p", "--environment", "--allowed-tools", "Read"])),
            strings(&["--model", "haiku", "--allowed-tools", "Read"]),
        );
        assert_eq!(
            respawn_flag_filter(&strings(&["--pool", "p1", "--", "--environment=x", "prompt"])),
            strings(&["--", "--environment=x", "prompt"]),
        );
        assert_eq!(respawn_flag_filter(&strings(&[])), Vec::<String>::new());
    }

    #[test]
    fn a_fork_counts_as_saved_once_its_first_request_is() {
        let path = std::env::temp_dir().join(format!("bg-fork-{}.jsonl", Uuid::new_v4()));
        let mut state = Map::new();
        state.insert("forkedFrom".into(), json!("/source.jsonl"));
        std::fs::write(&path, "{\"type\":\"ai-title\"}\n{\"type\":\"user\",\"isMeta\":true}\n{\"type\":\"assistant\"}\n").unwrap();
        assert!(!conversation_saved_in(&state, &path));
        std::fs::write(&path, "{\"type\":\"user\"}\n{\"type\":\"api-request\",\"id\":\"r\",\"tail\":[]}\n").unwrap();
        assert!(conversation_saved_in(&state, &path));
        state.remove("forkedFrom");
        std::fs::write(&path, "{\"type\":\"user\"}\n").unwrap();
        assert!(conversation_saved_in(&state, &path));
        let _ = std::fs::remove_file(&path);
        assert!(!conversation_saved_in(&state, &path));
    }

    #[test]
    fn a_fork_with_only_title_rows_holds_no_conversation() {
        let path = std::env::temp_dir().join(format!("bg-conversation-{}.jsonl", Uuid::new_v4()));
        std::fs::write(&path, "{\"type\":\"ai-title\",\"aiTitle\":\"user\"}\n{\"type\":\"agent-name\",\"agentName\":\"assistant\"}\n").unwrap();
        assert!(!has_conversation(&path));
        std::fs::write(&path, "{\"type\":\"ai-title\"}\n{\"type\": \"user\", \"message\": {}}\n").unwrap();
        assert!(has_conversation(&path));
        let _ = std::fs::remove_file(&path);
        assert!(!has_conversation(&path));
    }

    #[test]
    fn repeated_names_are_numbered_like_the_reference() {
        assert_eq!(name_generation("Fix login (3)"), ("Fix login", 3));
        assert_eq!(name_generation("Fix login"), ("Fix login", 1));
        assert_eq!(name_generation("(3)"), ("(3)", 1));
    }

    #[test]
    fn bulk_respawn_refreshes_finished_workers_without_replaying_shell_commands() {
        let refused = |state: Value| bulk_respawn_refusal(state.as_object().unwrap()).is_some();
        assert!(refused(json!({"state":"done","template":"exec","respawnFlags":[]})));
        assert!(refused(json!({"tempo":"idle","launch":{"mode":"exec"}})));
        assert!(refused(json!({"state":"working","tempo":"active"})));
        assert!(!refused(json!({"state":"done","workerAlive":true})));
        assert!(!refused(json!({"state":"working","tempo":"idle"})));
    }

    #[cfg(unix)]
    #[test]
    fn a_live_sidecar_keeps_the_worktree_when_terminated() {
        use std::os::unix::process::ExitStatusExt;
        let root = std::env::temp_dir().join(format!("bg-sidecar-{}", Uuid::new_v4()));
        let sessions = root.join("sessions");
        let tree = root.join("worktree");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir(&tree).unwrap();
        std::fs::write(tree.join("draft"), "keep").unwrap();
        let mut child = std::process::Command::new("/bin/sleep").arg("10").current_dir(&tree).spawn().unwrap();
        let pid = child.id();
        let record = json!({"pid":pid, "jobId":"abcd1234", "sessionId":"previous", "kind":"bg",
            "startedAt":chrono::Utc::now().timestamp_millis()});
        write_private(&sessions.join(format!("{pid}.json")), &record).unwrap();
        let state = json!({"sessionId":"current","resumeSessionId":"previous","worktreePath":tree});
        let result = signal_sidecar(&root, "abcd1234", state.as_object().unwrap());
        if result.is_err() { let _ = child.kill(); }
        let status = child.wait().unwrap();
        assert_eq!(result, Ok(pid));
        assert_eq!(status.signal(), Some(libc::SIGTERM));
        assert_eq!(std::fs::read_to_string(tree.join("draft")).unwrap(), "keep");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn entering_a_resumed_job_without_a_transcript_does_not_send_its_label() {
        let state = json!({"sessionId":"current", "resumeSessionId":"previous", "intent":"Resumed task"});
        let state = state.as_object().unwrap();
        assert_eq!(wake_prompt(state, None), "");
        assert_eq!(wake_prompt(state, Some("actual reply")), "actual reply");
    }

    #[test]
    fn agents_view_says_why_a_job_cannot_open() {
        let record = |value: Value| value.as_object().cloned().unwrap();
        assert_eq!(gone_reason(None, |_| true).as_deref(), Some("That session was removed"));
        assert_eq!(gone_reason(Some(&record(json!({"state": "stopped"}))), |_| true).as_deref(), Some("That session was stopped"));
        assert_eq!(gone_reason(Some(&record(json!({"state": "blocked"}))), |_| true).as_deref(), Some("That session is blocked"));
        let done = record(json!({"state": "done"}));
        assert_eq!(gone_reason(Some(&done), |_| true).as_deref(), Some("That session exited. Press Enter to resume it"));
        assert_eq!(gone_reason(Some(&done), |_| false).as_deref(), Some("That session ended"));
        let exec = record(json!({"state": "done", "template": "exec", "respawnFlags": []}));
        assert_eq!(gone_reason(Some(&exec), |_| true).as_deref(), Some("That session ended"));
        let failed = |detail: &str| record(json!({"state": "failed", "detail": detail}));
        assert_eq!(
            gone_reason(Some(&failed("worker exited before init \u{2014} Error: boom")), |_| true).as_deref(),
            Some("Session can't start \u{2014} boom")
        );
        assert_eq!(gone_reason(Some(&failed("")), |_| true).as_deref(), Some("Session can't start \u{2014} it crashed repeatedly"));
        assert_eq!(
            gone_reason(Some(&failed(crate::daemon_client::HOST_DIED_DETAIL)), |_| true).as_deref(),
            Some("This session's terminal host process died (the conversation is saved). Press Enter to restart it")
        );
        assert_eq!(gone_reason(Some(&record(json!({"state": "working"}))), |_| true), None);
    }

    #[test]
    fn saved_replies_skip_commands_and_open_questions() {
        assert!(reply_unsendable("  /compact", None));
        assert!(reply_unsendable("!ls", None));
        assert!(!reply_unsendable("keep going", None));
        let asking = json!({"tempo": "blocked", "block": {"questions": [{"question": "which?"}]}});
        assert!(reply_unsendable("keep going", asking.as_object()));
        let saved = json!({"queuedPrompt": "/clear"});
        assert_eq!(queued_reply(saved.as_object().unwrap()), None);
        let saved = json!({"queuedPrompt": "carry on"});
        assert_eq!(queued_reply(saved.as_object().unwrap()), Some("carry on"));
    }

    #[test]
    fn resume_bg_continues_under_its_own_id_or_says_why_it_copied() {
        let copy = |reason, original: Option<&str>| ResumePlan::Copy { reason, original: original.map(str::to_string) };
        assert_eq!(resume_plan(None, false, false), copy(CopyReason::Unresolved, None));
        assert_eq!(resume_plan(Some("fix the parser"), false, false), copy(CopyReason::Unresolved, None));
        let upper = Uuid::new_v4().to_string().to_ascii_uppercase();
        assert_eq!(resume_plan(Some(&upper), false, false), copy(CopyReason::Unresolved, None));
        let fresh = Uuid::new_v4().to_string();
        assert_eq!(resume_plan(Some(&fresh), true, true), ResumePlan::Continue { session_id: fresh.clone(), wake: None });
        let own = Uuid::new_v4().to_string();
        let short = &own[..8];
        let record = |session: &str, template: &str, flags: Value| {
            let Value::Object(state) = json!({"sessionId": session, "resumeSessionId": session, "template": template, "respawnFlags": flags, "daemonShort": &session[..8]}) else { unreachable!() };
            write_state(&session[..8], &state).unwrap();
        };
        record(&own, "bg", json!([]));
        assert_eq!(resume_plan(Some(&own), false, false), ResumePlan::Continue { session_id: own.clone(), wake: Some(short.to_string()) });
        assert_eq!(resume_plan(Some(&own), true, false), copy(CopyReason::Restricted, Some(short)));
        assert_eq!(resume_plan(Some(&own), false, true), copy(CopyReason::OwnOptions, Some(short)));
        let exec = Uuid::new_v4().to_string();
        record(&exec, "exec", json!([]));
        assert_eq!(resume_plan(Some(&exec), false, false), copy(CopyReason::HandleTaken, Some(&exec[..8])));
        let other = Uuid::new_v4().to_string();
        let taken = format!("{}{}", &other[..8], &Uuid::new_v4().to_string()[8..]);
        record(&other, "bg", json!([]));
        assert_eq!(resume_plan(Some(&taken), false, false), copy(CopyReason::HandleTaken, Some(&other[..8])));
        let broken = Uuid::new_v4().to_string();
        create_private_dirs(&job_dir(&broken[..8])).unwrap();
        std::fs::write(state_path(&broken[..8]), "{not json").unwrap();
        assert_eq!(resume_plan(Some(&broken), false, false), copy(CopyReason::Unreadable, Some(&broken[..8])));
        assert_eq!(
            copy_note(CopyReason::Running, Some("abcd1234"), "ffff0000"),
            "note: session abcd1234 is already running in the background, so this started a copy as ffff0000. `claude attach abcd1234` opens the original."
        );
        assert_eq!(
            copy_note(CopyReason::Unresolved, None, "ffff0000"),
            "note: started a copy of that conversation as ffff0000. To continue a session under its own id, pass its full session id (lowercase, as `claude agents --json` prints it) to --resume."
        );
        assert_eq!(
            copy_note(CopyReason::OwnOptions, Some("abcd1234"), "ffff0000"),
            "note: background session abcd1234 keeps its own saved options, so the flags you passed started a copy as ffff0000. Without flags, the same command continues abcd1234 itself."
        );
        assert_eq!(
            copy_note(CopyReason::Restricted, Some("abcd1234"), "ffff0000"),
            "note: a restricted shell does not wake background session abcd1234 in place, so this started a restricted copy as ffff0000."
        );
        let saved: Vec<String> = ["--model", "opus", "--permission-mode", "plan", "--bare", "--model=sonnet", "--add-dir", "--weird"].map(String::from).to_vec();
        assert_eq!(saved_option_names(&saved), ["--model", "--permission-mode", "--bare", "--add-dir"]);
        for session in [&own, &exec, &other, &broken] {
            let _ = remove_job_files(&job_dir(&session[..8]));
        }
    }

    #[test]
    fn resuming_a_background_held_session_says_what_became_of_the_prompt() {
        assert_eq!(
            held_refusal(None, Some("ab12cd34"), &HeldOpen::NotOpenable, true),
            "That session is running in the background (ab12cd34). Run `claude attach ab12cd34` to open it, or `claude stop ab12cd34` first to resume it here. Add --fork-session to branch off a copy instead."
        );
        assert_eq!(
            held_refusal(Some("say \u{201C}hi\u{201D}"), None, &HeldOpen::Undelivered { detail: "x".into(), delivery: Delivery::Queued }, true),
            "\"say 'hi'\" is running in the background. Your prompt was saved and will be sent to it when you next restart it. Run `claude agents` to find it and open it, or stop it there first to resume it here. Add --fork-session to branch off a copy instead."
        );
        assert_eq!(
            held_prompt_check("  /compact", None),
            Err(HeldOpen::Undelivered { detail: "a prompt starting with / would run as a command there".into(), delivery: Delivery::Failed })
        );
        let asking = json!({"block": {"questions": []}});
        assert_eq!(
            held_prompt_check("go on", asking.as_object()),
            Err(HeldOpen::Undelivered { detail: "it is waiting on your answer to a question".into(), delivery: Delivery::Failed })
        );
        let skew = json!({"ok": false, "code": "ESKEW", "error": "its background service runs a different Claude Code version"});
        let outcome = held_reply_outcome("nojob", "go on", &skew, |_, _| panic!("a skewed service is not queued"));
        assert_eq!(
            held_refusal(None, Some("nojob"), &outcome.unwrap_err(), true),
            "That session is running in the background (nojob). Your prompt was not sent to it: its background service runs a different Claude Code version. Run `claude attach nojob` to open it, or `claude stop nojob` first to resume it here. Add --fork-session to branch off a copy instead."
        );
        assert_eq!(
            held_refusal_in_session(Some("fix the build"), Some("ab12cd34")),
            "\"fix the build\" is running in the background (ab12cd34). Run `claude attach ab12cd34` to open it, or `claude stop ab12cd34` first to resume it here."
        );
        let timeout = json!({"ok": false, "code": "ETIMEOUT", "error": "timed out", "connected": true});
        assert_eq!(
            held_reply_outcome("nojob", "go on", &timeout, |_, _| panic!("a reply the session took is not queued")),
            Err(HeldOpen::Undelivered { detail: "its background service didn't answer".into(), delivery: Delivery::Unconfirmed })
        );
        let gone = json!({"ok": false, "code": "ETIMEOUT", "error": "timed out"});
        assert_eq!(
            held_reply_outcome("nojob", "go on", &gone, |_, _| true),
            Err(HeldOpen::Undelivered { detail: "its background service didn't answer".into(), delivery: Delivery::Failed })
        );
    }

    #[test]
    fn workers_gone_unwatched_are_reaped_like_the_reference() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-03-10T00:00:00Z").unwrap().with_timezone(&chrono::Utc);
        let record = |value: Value| value.as_object().cloned().unwrap();
        let mid_work = || record(json!({"state": "working", "tempo": "active", "detail": "editing; respawning", "needs": "x",
            "inFlight": {"tasks": 1}, "updatedAt": "2026-03-09T23:00:00.000Z", "firstTerminalAt": null}));

        let mut state = mid_work();
        assert_eq!(reap_record(&mut state, "failed", "process gone while supervisor was down", true, now), Reaped::Settled);
        assert_eq!(state["state"], "failed");
        assert_eq!(state["detail"], "editing");
        assert_eq!(state["tempo"], "idle");
        assert_eq!(state["reapedMidWorkAt"], "2026-03-09T23:00:00.000Z");
        assert_eq!(state["firstTerminalAt"], "2026-03-10T00:00:00.000Z");
        assert!(!state.contains_key("needs") && !state.contains_key("inFlight") && !state.contains_key("deadEpochReapedAt"));

        let mut abandoned = mid_work();
        abandoned.insert("updatedAt".into(), json!("2026-03-07T23:59:59.000Z"));
        assert_eq!(reap_record(&mut abandoned, "failed", "gone", true, now), Reaped::DeadEpoch);
        assert_eq!(abandoned["state"], "stopped");
        assert_eq!(abandoned["detail"], DEAD_EPOCH_DETAIL);
        assert_eq!(abandoned["deadEpochReapedAt"], "2026-03-10T00:00:00.000Z");
        assert_eq!(abandoned["lastTerminalAt"], "2026-03-07T23:59:59.000Z");

        let mut settled = record(json!({"state": "done", "tempo": "idle", "updatedAt": "2026-03-01T00:00:00.000Z"}));
        assert_eq!(reap_record(&mut settled, "failed", "gone", true, now), Reaped::None);
        let mut asking = record(json!({"state": "blocked", "tempo": "blocked", "updatedAt": "2026-03-01T00:00:00.000Z"}));
        assert_eq!(reap_record(&mut asking, "failed", "gone", true, now), Reaped::None);
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[test]
    fn a_background_session_sends_only_with_the_credential_it_was_pinned_to() {
        let pin = make_pin("env-key", "sk-ant-pinned");
        let with = |kind: &'static str, secret: &str| { let secret = secret.to_string(); move || Some((kind, secret)) };
        assert!(!environment_pin_refused(&pin, true, with("env-key", "sk-ant-pinned")));
        assert!(environment_pin_refused(&pin, true, with("env-key", "sk-ant-other")));
        assert!(environment_pin_refused(&pin, true, with("env-token", "sk-ant-pinned")));
        assert!(environment_pin_refused(&pin, true, || None));
        assert!(environment_pin_refused(&pin, false, with("env-key", "sk-ant-pinned")));
        assert!(!environment_pin_refused("env-key", true, || None));
    }

    #[test]
    fn a_background_session_pinned_to_a_profile_never_sends_on_another_profile_or_credential() {
        assert_eq!(profile_pin_hash("/home/u/.config/anthropic", "work"), "c9c2f7be958ebf0c");
        let dir = std::env::temp_dir().join(format!("bg-profile-pin-{}", Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("credentials")).unwrap();
        std::fs::create_dir_all(dir.join("configs")).unwrap();
        let place = dir.display().to_string();
        let sign_in = |profile: &str, organization: &str| {
            let record = json!({"organization_uuid": organization, "access_token": "token"}).to_string();
            std::fs::write(dir.join("credentials").join(format!("{profile}.json")), record).unwrap();
        };
        sign_in("work", "org-a");
        sign_in("home", "org-a");
        let pin = profile_pin_of(&place, "work");
        assert_eq!(pin, format!("profile:org-a:{}", profile_pin_hash(&place, "work")));
        assert!(valid_pin(&pin));
        let now = |profile: &'static str| {
            let place = place.clone();
            move || Some(profile_pin_of(&place, profile))
        };
        assert!(!profile_pin_refused(&pin, true, false, now("work")));
        assert!(profile_pin_refused(&pin, false, false, now("work")));
        assert!(profile_pin_refused(&pin, true, true, now("work")));
        assert!(profile_pin_refused(&pin, true, false, || None));
        assert!(profile_pin_refused(&pin, true, false, now("home")));
        let elsewhere = format!("{place}-elsewhere");
        assert!(profile_pin_refused(&pin, true, false, || Some(profile_pin_of(&elsewhere, "work"))));
        sign_in("work", "org-b");
        assert!(profile_pin_refused(&pin, true, false, now("work")));
        let federation = json!({"authentication": {"type": "oidc_federation", "federation_rule_id": "fdrl_1"}, "organization_id": " org-a "});
        std::fs::write(dir.join("configs").join("work.json"), federation.to_string()).unwrap();
        assert!(!profile_pin_refused(&pin, true, false, now("work")));
        sign_in("home", "org.with.dots");
        assert_eq!(profile_pin_parts(&profile_pin_of(&place, "home")).0, "");
        assert_eq!(unnamed_profile_pin(&pin), format!("profile:unnamed:{}", profile_pin_hash(&place, "work")));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn only_non_empty_x_api_key_custom_headers_count_as_keys() {
        assert_eq!(custom_api_keys("X-Api-Key: one\r\nx-api-key:\nauthorization: two\n x-api-key : three "), ["one", "three"]);
        assert_eq!(api_address(" https://gw.example/// "), "https://gw.example");
        assert_eq!(api_address(""), "https://api.anthropic.com");
    }

    #[test]
    fn scrypt_matches_the_rfc_vectors() {
        assert_eq!(
            hex(&scrypt(b"", b"", 16, 1, 1, 64)),
            "77d6576238657b203b19ca42c18a0497f16b4844e3074ae8dfdffa3fede21442fcd0069ded0948f8326a753a0fc81f17e8d3e0fb2e0d3628cf35e20c38d18906"
        );
        assert_eq!(
            hex(&scrypt(b"password", b"NaCl", 1024, 8, 16, 64)),
            "fdbabe1c9d3472007856e7190d01e9fe7c6ad7cbc8237830e77376634b3731622eaf30d92e22a3886ff109279d9830dac727afb94a83ee6d8360cbdfa2cc0640"
        );
    }

    #[test]
    fn a_key_pin_is_held_only_by_an_environment_with_the_same_key() {
        let pin = make_pin("env-key", "sk-ant-test-key");
        let (kind, salt, digest) = digest_pin(&pin).expect("well-formed pin");
        assert_eq!((kind, salt.len(), digest.len()), ("env-key", 16, 32));
        let same = |name: &str| (name == "ANTHROPIC_API_KEY").then(|| " sk-ant-test-key ".to_string());
        let other = |name: &str| (name == "ANTHROPIC_API_KEY").then(|| "sk-ant-other".to_string());
        assert_eq!(pin_held_in(&pin, &same), Some(true));
        assert_eq!(pin_held_in(&pin, &other), Some(false));
        assert_eq!(pin_held_in(&pin, &|_| None), Some(false));
        assert_eq!(pin_held_in("env-oauth", &same), None);
    }

    #[test]
    fn a_bare_sessions_unapproved_key_stays_unless_the_new_session_is_bare() {
        let pin = "env-key:0123456789abcdef:0123456789abcdef0123456789abcdef";
        let none = std::collections::BTreeMap::new();
        let key = |name: &str| (name == "ANTHROPIC_API_KEY").then(|| "sk-ant-x".to_string());
        let check = PinCheck { bare: true, key_approved: false, env: &key, settings_env: &none };
        assert_eq!(pin_refusal_in(pin, &[], &check, |_| Some(true)), Some(BARE_KEY_NOT_CARRIED));
        let bare_args = vec!["--bare".to_string()];
        assert_eq!(pin_refusal_in(pin, &bare_args, &check, |_| Some(false)), Some(SERVICE_LACKS_CREDENTIAL));
        assert_eq!(pin_refusal_in(pin, &bare_args, &check, |_| Some(true)), None);
        assert_eq!(pin_refusal_in(pin, &bare_args, &check, |_| None), None);
        let approved = PinCheck { bare: true, key_approved: true, env: &key, settings_env: &none };
        assert_eq!(pin_refusal_in(pin, &[], &approved, |_| Some(false)), Some(SERVICE_LACKS_CREDENTIAL));
        let settings: std::collections::BTreeMap<String, String> = [("ANTHROPIC_API_KEY".to_string(), "sk-ant-x".to_string())].into();
        let supplied = PinCheck { bare: false, key_approved: true, env: &key, settings_env: &settings };
        assert_eq!(pin_refusal_in(pin, &[], &supplied, |_| Some(false)), None);
    }

    #[test]
    fn a_dispatch_swaps_its_credential_kind_for_the_digest_unless_the_folder_moved_it() {
        let pin = format!("env-key:{}:{}", "0".repeat(16), "a".repeat(32));
        let same = |_: &str| Some("sk-1".to_string());
        assert_eq!(credential_pin_override("env-key", Some(pin.clone()), true, &same, &same), Some(pin.clone()));
        assert_eq!(credential_pin_override("env-key", Some(pin.clone()), false, &same, &same), Some(pin.clone()));
        let launched = |_: &str| Some("sk-0".to_string());
        assert_eq!(credential_pin_override("env-key", Some(pin.clone()), false, &launched, &same), None);
        assert_eq!(credential_pin_override("env-key", Some(pin.clone()), true, &launched, &same), Some(pin.clone()));
        assert_eq!(credential_pin_override("none", Some(pin), true, &same, &same), None);
        assert_eq!(credential_pin_override("env-login", None, true, &same, &same), None);
        assert_eq!(pin_kind(&format!("env-token:{}:{}", "1".repeat(16), "b".repeat(32))), "env-token");
        assert_eq!(pin_kind("env-login"), "env-login");
        assert_eq!(pin_kind("profile:work:0123456789abcdef"), "profile:work:0123456789abcdef");
    }

    #[test]
    fn shell_settings_that_bring_their_own_sign_in_unpin_the_launch() {
        let dispatch = |pin: &str| -> Map<String, Value> {
            [("CLAUDE_BG_SESSION_CREDENTIAL".to_string(), json!(pin)), ("ANTHROPIC_PROFILE".to_string(), json!("work"))].into_iter().collect()
        };
        let env = |name: &str| (name == "ANTHROPIC_ORGANIZATION_ID").then(|| "org-1".to_string());
        let supplies = |settings: Value, pin: &str| settings_supply_credential(&settings, &dispatch(pin), &env);
        assert!(supplies(json!({"apiKeyHelper": "/bin/key"}), "env-login"));
        assert!(supplies(json!({"env": {"ANTHROPIC_API_KEY": "sk"}}), "env-login"));
        assert!(supplies(json!({"env": {"ANTHROPIC_CONFIG_DIR": "/p"}}), "env-login"));
        assert!(supplies(json!({"env": {"CLAUDE_CODE_USE_BEDROCK": "1"}}), "env-login"));
        assert!(!supplies(json!({"env": {"CLAUDE_CODE_USE_BEDROCK": "0"}}), "env-login"));
        assert!(!supplies(json!({"env": {"ANTHROPIC_PROFILE": "work", "FOO": "1"}}), "env-login"));
        assert!(supplies(json!({"env": {"ANTHROPIC_PROFILE": "other"}}), "env-login"));
        assert!(!supplies(json!({"env": {"ANTHROPIC_ORGANIZATION_ID": " org-1 "}}), "env-federation"));
        assert!(supplies(json!({"env": {"ANTHROPIC_ORGANIZATION_ID": "org-2"}}), "env-federation"));
        assert!(!supplies(json!({"env": {"ANTHROPIC_ORGANIZATION_ID": "org-2"}}), "env-login"));
        let args = |list: &[&str]| list.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();
        assert_eq!(settings_flag(&args(&["--bare", "--settings", "s.json"])), Some("s.json"));
        assert_eq!(settings_flag(&args(&["--settings={}"])), Some("{}"));
        assert_eq!(settings_flag(&args(&["--", "--settings", "s.json"])), None);
    }

    #[test]
    fn a_pending_loop_wakeup_or_queued_work_holds_a_session_through_an_update() {
        let state = |value: Value| value.as_object().cloned().unwrap_or_default();
        assert!(in_flight_holds(&state(json!({"state": "working", "tempo": "idle", "inFlight": {"tasks": 1, "queued": 0, "kinds": ["session_cron"]}}))));
        assert!(in_flight_holds(&state(json!({"state": "done", "tempo": "idle", "inFlight": {"tasks": 0, "queued": 0, "kinds": ["session_cron"]}}))));
        assert!(in_flight_holds(&state(json!({"state": "working", "tempo": "idle", "inFlight": {"tasks": 0, "queued": 1, "kinds": []}}))));
        assert!(in_flight_holds(&state(json!({"state": "working", "tempo": "idle", "inFlight": {"tasks": 1, "queued": 0, "kinds": ["local_bash"]}}))));
        assert!(!in_flight_holds(&state(json!({"state": "done", "tempo": "idle", "inFlight": {"tasks": 1, "queued": 0, "kinds": ["local_bash"]}}))));
        assert!(!in_flight_holds(&state(json!({"state": "working", "tempo": "idle", "inFlight": {"tasks": 1, "queued": 0, "kinds": ["artifact_watch"], "drainableMonitors": 1}}))));
        assert!(!in_flight_holds(&state(json!({"state": "working", "tempo": "idle"}))));
    }

    #[test]
    fn a_vanished_scheduled_task_leaves_the_record_on_the_second_clean_tick() {
        let record = json!({"state": "done", "tempo": "idle", "inFlight": {"tasks": 1, "queued": 2, "kinds": ["session_cron"]}});
        let record = record.as_object().unwrap();
        let live = json!({"tasks": 0, "queued": 2, "kinds": [], "drainableMonitors": 0});
        assert_eq!(in_flight_refresh(record, &live, false, false, false), InFlightRefresh::Hold(Some("clean")));
        assert_eq!(in_flight_refresh(record, &live, true, false, true), InFlightRefresh::Hold(Some("pending")));
        assert_eq!(in_flight_refresh(record, &live, false, true, true), InFlightRefresh::Hold(Some("pending")));
        assert_eq!(in_flight_refresh(record, &live, false, false, true),
            InFlightRefresh::Write(json!({"tasks": 0, "queued": 0, "kinds": [], "drainableMonitors": 0})));
        let fresh = json!({"state": "working", "tempo": "idle", "inFlight": {"tasks": 0, "queued": 0, "kinds": []}});
        let armed = json!({"tasks": 1, "queued": 0, "kinds": ["session_cron"]});
        assert_eq!(in_flight_refresh(fresh.as_object().unwrap(), &armed, false, false, false), InFlightRefresh::Write(armed.clone()));
        let held = json!({"state": "working", "tempo": "idle", "inFlight": armed.clone()});
        assert_eq!(in_flight_refresh(held.as_object().unwrap(), &armed, false, false, false), InFlightRefresh::Hold(None));
        let active = json!({"state": "working", "tempo": "active", "inFlight": {"tasks": 1, "queued": 0, "kinds": ["session_cron"]}});
        assert_eq!(in_flight_refresh(active.as_object().unwrap(), &live, false, false, true), InFlightRefresh::Hold(None));
    }

    #[test]
    fn a_session_cron_marks_the_record_self_waking_until_it_is_gone() {
        let dir = std::env::temp_dir().join(format!("bg-selfwake-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");
        let write = |record: Value| {
            write_reference_record(&path, record.as_object().cloned().unwrap()).unwrap();
            read_record(&path).unwrap()
        };
        let armed = write(json!({"state": "done", "tempo": "idle", "updatedAt": "2026-01-01T00:00:00Z",
            "inFlight": {"tasks": 1, "queued": 0, "kinds": ["session_cron"]}}));
        assert_eq!(armed.get("selfWake"), Some(&json!(true)));
        let keepalive = write(json!({"state": "working", "tempo": "idle",
            "inFlight": {"tasks": 1, "queued": 0, "kinds": ["session_cron"], "wake": {"at": 1, "fires": 3, "keepalive": true}}}));
        assert_eq!(keepalive.get("selfWake"), None);
        let unfired = write(json!({"state": "working", "tempo": "idle",
            "inFlight": {"tasks": 1, "queued": 0, "kinds": ["session_cron"], "wake": {"at": 1, "fires": 0}}}));
        assert_eq!(unfired.get("selfWake"), None);
        let gone = write(json!({"state": "done", "tempo": "idle", "selfWake": true, "updatedAt": "2026-01-01T00:00:00Z",
            "inFlight": {"tasks": 0, "queued": 0, "kinds": []}}));
        assert_eq!(gone.get("selfWake"), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_fork_is_told_to_make_its_own_worktree() {
        let root = crate::platform::canonicalize(std::env::temp_dir()).unwrap().join(format!("bg-fork-{}", Uuid::new_v4()));
        let main = root.join("main");
        let linked = root.join("linked");
        let plain = root.join("plain");
        for dir in [main.join(".git/worktrees/linked"), linked.clone(), plain.clone()] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(main.join(".git/worktrees/linked/commondir"), "../..\n").unwrap();
        std::fs::write(main.join(".git/worktrees/linked/gitdir"), format!("{}\n", linked.join(".git").display())).unwrap();
        std::fs::write(linked.join(".git"), format!("gitdir: {}\n", main.join(".git/worktrees/linked").display())).unwrap();

        let own = fork_plan(&main, None).unwrap();
        assert_eq!(own.to, None);
        assert_eq!(own.briefing.as_deref(), Some(format!(
            "This conversation was forked from a session that is still working in this checkout ({}). Before making code changes, create a new worktree of your own with EnterWorktree so your edits don't land where the original session is editing.",
            main.display()
        ).as_str()));
        let none = fork_plan(&plain, None).unwrap();
        assert!(none.to.is_none() && none.briefing.is_none(), "outside a repository nothing is said");

        let launched = fork_plan(&linked, None).unwrap();
        assert_eq!(launched.to.as_deref(), Some(main.as_path()));
        assert_eq!(launched.briefing.as_deref(), Some(format!(
            "This conversation was forked out of {}, a linked worktree the original session is still working in \u{2014} never edit files, run commands, or enter that worktree with EnterWorktree. You are in {}; before making code changes, create a new worktree of your own with EnterWorktree instead of reusing the original's.",
            linked.display(), main.display()
        ).as_str()));

        let entered = crate::tools::worktree::WorktreeSession {
            original_cwd: main.clone(),
            pre_enter_original_cwd: main.clone(),
            worktree_path: linked.clone(),
            worktree_name: "linked".into(),
            worktree_branch: "worktree-linked".into(),
            original_branch: None,
            original_head_commit: None,
            entered_existing: false,
            hook_based: false,
            session_id: Uuid::new_v4().to_string(),
        };
        let plan = fork_plan(&main, Some(&entered)).unwrap();
        assert_eq!(plan.to.as_deref(), Some(main.as_path()));
        let briefing = plan.briefing.unwrap();
        assert!(briefing.starts_with(&format!("This conversation was forked out of {} (branch worktree-linked), a linked worktree", linked.display())), "{briefing}");
        assert!(briefing.ends_with(", and if the task builds on the original's work, base your new branch on worktree-linked rather than checking that branch out (it stays checked out in the original's worktree)."), "{briefing}");

        let flags = |list: &[&str]| list.iter().map(|flag| flag.to_string()).collect::<Vec<_>>();
        assert_eq!(with_briefing(flags(&["--model", "opus"]), "B"), flags(&["--model", "opus", "--append-system-prompt", "B"]));
        assert_eq!(with_briefing(flags(&["--append-system-prompt", "mine", "--model", "opus"]), "B"), flags(&["--append-system-prompt", "mine\n\nB", "--model", "opus"]));
        assert_eq!(with_briefing(flags(&["--append-system-prompt=mine"]), "B"), flags(&["--append-system-prompt=mine\n\nB"]));
        assert_eq!(with_briefing(flags(&["--append-system-prompt", "mine\n\nB"]), "B"), flags(&["--append-system-prompt", "mine\n\nB"]), "said once");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_btw_fork_ends_with_the_answer_not_a_second_request() {
        let [question, answer] = fork_exchange(r#"{"type":"user","uuid":"original"}"#, "why?", "because", "id", Path::new("/here"));
        assert_eq!(question["parentUuid"], "original");
        assert_eq!(question["message"]["content"][0]["text"], "why?");
        assert_eq!(answer["parentUuid"], question["uuid"]);
        assert_eq!(answer["message"]["role"], "assistant");
        assert_eq!(answer["message"]["content"][0]["text"], "because");
    }

    #[test]
    fn a_fork_snapshot_carries_its_briefing_row() {
        let root = std::env::temp_dir().join(format!("bg-snapshot-{}", Uuid::new_v4()));
        std::fs::create_dir_all(root.join("job")).unwrap();
        let source = Uuid::new_v4().to_string();
        let transcript = root.join(format!("{source}.jsonl"));
        let text = [
            json!({"type": "user", "uuid": "u1", "parentUuid": null, "message": {"role": "user", "content": "hi"}}),
            json!({"type": "assistant", "uuid": "a1", "parentUuid": "u1", "message": {"role": "assistant", "content": []}}),
            json!({"type": "attachment", "uuid": "h1", "parentUuid": "a1", "attachment": {"type": "hook_success", "content": ""}}),
            json!({"type": "user", "uuid": "s1", "parentUuid": "a1", "isSidechain": true, "message": {"role": "user", "content": "side"}}),
            json!({"type": "custom-title", "customTitle": "t"}),
        ].iter().map(|row| format!("{row}\n")).collect::<String>();
        std::fs::write(&transcript, &text).unwrap();
        std::fs::write(root.join(format!(".session-audit-{source}")), "{}\n").unwrap();
        let kept = crate::session::safety_records_dir(&transcript).unwrap();
        std::fs::create_dir_all(&kept).unwrap();
        std::fs::write(kept.join(format!(".session-audit-{source}")), "{\"kept\":1}\n").unwrap();

        let row = fork_briefing_row(&text, "Make <system-reminder> a worktree.", &source, Path::new("/here")).unwrap();
        let keys: Vec<&str> = row.as_object().unwrap().keys().map(String::as_str).collect();
        let stamp_at = keys.iter().position(|key| *key == "userType").unwrap();
        assert_eq!(keys[..8], ["parentUuid", "isSidechain", "attachment", "type", "uuid", "timestamp", "rendered", "renderedRole"]);
        assert_eq!(keys[stamp_at..], ["userType", "entrypoint", "cwd", "sessionId", "version"]);
        assert_eq!(row["parentUuid"], "a1", "under the last kept main-chain row");
        assert_eq!(row["attachment"], json!({"type": "fork_briefing", "text": "Make <system-reminder> a worktree."}));
        assert_eq!(row["rendered"], json!([{"content": "<system-reminder>\nMake &lt;system-reminder> a worktree.\n</system-reminder>"}]));
        assert_eq!(row["renderedRole"], "user");
        assert_eq!(row["sessionId"], json!(source));
        assert!(fork_briefing_row(&format!("{}\n", json!({"type": "system", "uuid": "x"})), "B", &source, Path::new("/here")).is_none(),
            "no user or assistant row: no briefing row");

        let snapshot = write_fork_snapshot(&root.join("job"), &transcript, &text, &[], Some(&row)).unwrap();
        assert_eq!(snapshot, root.join("job/parent-transcript.jsonl"));
        assert_eq!(std::fs::read_to_string(&snapshot).unwrap(), format!("{text}\n{row}\n"));
        let copied = crate::session::safety_records_dir(&snapshot).unwrap().join(".session-audit-parent-transcript");
        let expected = if cfg!(unix) { "{\"kept\":1}\n{}\n" } else { "{\"kept\":1}\n" };
        assert_eq!(std::fs::read_to_string(copied).unwrap(), expected, "the audit kept for the transcript, then one an earlier build left beside it");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&snapshot).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert!(write_fork_snapshot(&root.join("job"), &transcript, &text, &[], None).is_err(), "the snapshot is created once");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[derive(Default)]
    struct SpareWorld {
        spawned: std::sync::Mutex<Vec<(String, Vec<String>)>>,
        deleted: std::sync::Mutex<Vec<(String, bool)>>,
        replies: std::sync::Mutex<Vec<(String, String)>>,
        records: std::sync::Mutex<Vec<String>>,
        cold: std::sync::Mutex<Vec<(String, PathBuf)>>,
    }

    fn with_spare_ops<R>(
        world: &SpareWorld,
        low_memory: bool,
        reply: std::result::Result<(), bool>,
        during_spawn: &(dyn Fn() + Sync),
        run: impl FnOnce(&SpareOps<'_>) -> R,
    ) -> R {
        let exiting = || false;
        let low = move || low_memory;
        let spawn = |session_id: &str, _cwd: &Path, flags: &[String]| {
            world.spawned.lock().unwrap().push((session_id.to_string(), flags.to_vec()));
            during_spawn();
            true
        };
        let delete = |id: &str, known_gone: bool| world.deleted.lock().unwrap().push((id.to_string(), known_gone));
        let answer = |id: &str, text: &str| {
            world.replies.lock().unwrap().push((id.to_string(), text.to_string()));
            reply
        };
        let record = |spare: &SpareJob, _intent: &str| -> Result<()> {
            world.records.lock().unwrap().push(spare.job_id.clone());
            Ok(())
        };
        let cold = |intent: &str, cwd: &Path, _agent: &str, _flags: &[String]| -> Result<LaunchOutcome> {
            world.cold.lock().unwrap().push((intent.to_string(), cwd.to_path_buf()));
            Ok(LaunchOutcome::Started("c01d0000".into()))
        };
        run(&SpareOps { exiting: &exiting, low_memory: &low, spawn: &spawn, delete: &delete, reply: &answer, record: &record, cold: &cold })
    }

    fn view_flags(agent: &str, model: &str) -> Vec<String> {
        vec!["--agent".into(), agent.into(), "--model".into(), model.into()]
    }

    #[test]
    fn a_dispatch_on_the_view_spare_sends_the_task_to_it() {
        let pool = SparePool::default();
        let world = SpareWorld::default();
        let flags = view_flags("general-purpose", "haiku");
        with_spare_ops(&world, false, Ok(()), &|| {}, |ops| {
            pool.ensure(Path::new("/w"), "general-purpose", &flags, true, ops);
            pool.ensure(Path::new("/w"), "general-purpose", &flags, false, ops);
            assert_eq!(world.spawned.lock().unwrap().len(), 1);
            let spare = pool.spare().expect("a spare");
            assert_eq!(spare.job_id, spare.session_id[..8]);
            assert_eq!((spare.cwd.as_path(), spare.flags.as_slice(), spare.ready), (Path::new("/w"), flags.as_slice(), false));
            pool.mark_ready(&spare.session_id);
            assert!(pool.spare().unwrap().ready);
            let outcome = pool.claim("Fix the build", Path::new("/w"), "general-purpose", &flags, ops).unwrap();
            assert!(matches!(&outcome, LaunchOutcome::Started(id) if *id == spare.job_id));
            assert_eq!(*world.replies.lock().unwrap(), vec![(spare.job_id.clone(), "Fix the build".to_string())]);
            assert_eq!(*world.records.lock().unwrap(), vec![spare.job_id.clone()]);
            assert!(world.cold.lock().unwrap().is_empty());
            assert!(world.deleted.lock().unwrap().is_empty());
            assert!(pool.spare().is_none());
        });
    }

    #[test]
    fn a_spare_started_with_other_flags_is_restarted_or_bypassed() {
        let pool = SparePool::default();
        let world = SpareWorld::default();
        let (haiku, sonnet) = (view_flags("general-purpose", "haiku"), view_flags("general-purpose", "sonnet"));
        with_spare_ops(&world, false, Ok(()), &|| {}, |ops| {
            pool.ensure(Path::new("/w"), "general-purpose", &haiku, true, ops);
            let first = pool.spare().unwrap();
            pool.ensure(Path::new("/w"), "general-purpose", &sonnet, false, ops);
            let second = pool.spare().unwrap();
            assert_ne!(first.job_id, second.job_id);
            assert_eq!(second.flags, sonnet);
            assert_eq!(*world.deleted.lock().unwrap(), vec![(first.job_id.clone(), false)]);
            assert!(matches!(&pool.claim("Write the docs", Path::new("/w"), "general-purpose", &haiku, ops), Ok(LaunchOutcome::Started(id)) if id == "c01d0000"));
            assert!(world.replies.lock().unwrap().is_empty());
            assert_eq!(world.deleted.lock().unwrap().last(), Some(&(second.job_id.clone(), false)));
            assert_eq!(*world.cold.lock().unwrap(), vec![("Write the docs".to_string(), PathBuf::from("/w"))]);
        });
    }

    #[test]
    fn a_spare_that_cannot_take_the_task_falls_back_to_a_cold_dispatch() {
        let pool = SparePool::default();
        let world = SpareWorld::default();
        let flags = view_flags("general-purpose", "haiku");
        with_spare_ops(&world, false, Err(true), &|| {}, |ops| {
            pool.ensure(Path::new("/w"), "general-purpose", &flags, true, ops);
            let spare = pool.spare().unwrap();
            assert!(pool.claim("Ship it", Path::new("/w"), "general-purpose", &flags, ops).is_ok());
            assert_eq!(*world.deleted.lock().unwrap(), vec![(spare.job_id, true)]);
            assert_eq!(*world.cold.lock().unwrap(), vec![("Ship it".to_string(), PathBuf::from("/w"))]);
            assert!(world.records.lock().unwrap().is_empty());
        });
    }

    #[test]
    fn the_view_spare_respects_low_memory_discard_and_retire() {
        let flags = view_flags("general-purpose", "haiku");
        let world = SpareWorld::default();
        let pool = SparePool::default();
        with_spare_ops(&world, true, Ok(()), &|| {}, |ops| pool.ensure(Path::new("/w"), "general-purpose", &flags, true, ops));
        assert!(world.spawned.lock().unwrap().is_empty() && pool.spare().is_none());
        with_spare_ops(&world, false, Ok(()), &|| {}, |ops| {
            assert!(pool.discard().is_none());
            pool.ensure(Path::new("/w"), "general-purpose", &flags, false, ops);
            assert!(world.spawned.lock().unwrap().is_empty());
            pool.ensure(Path::new("/w"), "general-purpose", &flags, true, ops);
            assert!(pool.spare().is_some());
        });
        let world = SpareWorld::default();
        let pool = SparePool::default();
        let retire = || {
            pool.retire();
        };
        with_spare_ops(&world, false, Ok(()), &retire, |ops| pool.ensure(Path::new("/w"), "general-purpose", &flags, true, ops));
        let started = world.spawned.lock().unwrap()[0].0[..8].to_string();
        assert!(pool.spare().is_none());
        assert_eq!(*world.deleted.lock().unwrap(), vec![(started, false)]);
    }

    #[test]
    fn a_claimed_spare_shows_the_task_on_one_line() {
        assert_eq!(claimed_detail("  Fix\n the\tbuild  "), "Fix the build");
        let long = "a".repeat(801);
        assert_eq!(claimed_detail(&long), format!("{}\u{2026}", "a".repeat(799)));
        let pair = format!("{}\u{1F600}b", "a".repeat(798));
        assert_eq!(claimed_detail(&pair), format!("{}\u{2026}", "a".repeat(798)));
    }

    #[cfg(unix)]
    #[test]
    fn the_spare_is_ready_once_a_live_session_names_it() {
        let dir = std::env::temp_dir().join(format!("spare-live-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("{}.json", std::process::id())), r#"{"sessionId":"live-session"}"#).unwrap();
        std::fs::write(dir.join(format!("{}.json", i32::MAX)), r#"{"sessionId":"gone-session"}"#).unwrap();
        assert!(session_live_in(&dir, "live-session"));
        assert!(!session_live_in(&dir, "gone-session"));
        assert!(!session_live_in(&dir, "other-session"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
