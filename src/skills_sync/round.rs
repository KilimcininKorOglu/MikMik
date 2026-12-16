use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::Value;

use super::land::{self, Cause, Occupant};
use super::plan::{self, Landing};
use super::store::{self, Manifest, Merge, Row};
use super::{api, gates, names, schedule, Engine, Placeholder, Report, RoundRequest, Trigger};

const MARK_LOSER_FLAG: &str = "tengu_jaunty_alpaca";
const CAREFUL_FLAG: &str = "tengu_quizzical_wirth";
const BACKOFF_FLAG: &str = "tengu_placid_noether";
const CONCURRENCY: usize = 15;
const CLAIM_LAPSE_MS: i64 = api::DOWNLOAD_TIMEOUT_MS as i64 + 60_000;
const STARTUP_REUSE_MS: i64 = 60_000;
const LOST_ROWS_RECHECK_MS: u64 = 100;

fn flag_on(engine: &Engine, name: &str) -> bool {
    engine.ctx.probe.flag(name) != Some(Value::Bool(false))
}

fn label(engine: &Engine) -> String {
    engine.ctx.client.entrypoint.clone().unwrap_or_else(|| "none".into())
}

fn owner() -> (u32, Option<String>) {
    static START: OnceLock<Option<String>> = OnceLock::new();
    let pid = std::process::id();
    (pid, START.get_or_init(|| crate::platform::process_start(pid)).clone())
}

fn pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        pid > 1 && i32::try_from(pid).is_ok_and(|pid| unsafe { libc::kill(pid, 0) } == 0)
    }
    #[cfg(not(unix))]
    {
        crate::platform::process_start(pid).is_some()
    }
}

fn claim_live(entry: &str) -> bool {
    let claim = names::parse_claim(entry);
    let Some(pid) = claim.owner_pid else { return false };
    pid != std::process::id()
        && pid_alive(pid)
        && claim.owner_start.as_deref().is_none_or(|start| crate::platform::process_start(pid).as_deref() == Some(start))
}

fn same_file(a: &Path, b: &Path) -> Option<bool> {
    if a == b {
        return Some(true);
    }
    let (left, right) = (std::fs::symlink_metadata(a), std::fs::symlink_metadata(b));
    match (left, right) {
        (Ok(left), Ok(right)) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                Some(left.dev() == right.dev() && left.ino() == right.ino())
            }
            #[cfg(not(unix))]
            {
                let _ = (left, right);
                Some(names::fold(&a.to_string_lossy()) == names::fold(&b.to_string_lossy()))
            }
        }
        (Err(error), _) | (_, Err(error)) if error.kind() == std::io::ErrorKind::NotFound => Some(false),
        _ => None,
    }
}

fn same_dir(root: &Path, a: &str, b: &str) -> bool {
    match (names::dir_for(root, a), names::dir_for(root, b)) {
        (Ok(left), Ok(right)) => left.file_name() == right.file_name() || same_file(&left, &right) == Some(true),
        _ => false,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Liveness {
    Live,
    NotLive,
    Indeterminate,
}

fn liveness(live: &HashMap<String, PathBuf>, dir: &Path) -> Liveness {
    let Some(owned) = live.get(&names::fold(&dir.to_string_lossy())) else { return Liveness::NotLive };
    match same_file(dir, owned) {
        Some(true) => Liveness::Live,
        None => Liveness::Indeterminate,
        Some(false) => match std::fs::symlink_metadata(owned) {
            Ok(_) => Liveness::NotLive,
            Err(_) => Liveness::Indeterminate,
        },
    }
}

fn reuse_window(engine: &Engine, trigger: Trigger, shared: bool, idle: bool) -> Option<i64> {
    let startup = (trigger == Trigger::Startup).then_some(engine.ctx.reuse_within_ms).flatten();
    if !shared || trigger == Trigger::Reload {
        return startup;
    }
    if idle {
        return Some(engine.idle_interval());
    }
    let interval = engine.interval();
    let window = if trigger == Trigger::Startup && (!engine.ctx.headless || engine.ctx.remote_interactive) { STARTUP_REUSE_MS.min(interval) } else { interval };
    Some(window.max(startup.unwrap_or(0)))
}

enum Reuse {
    List,
    Reuse { generation: Option<String>, reload: bool },
}

fn decide_reuse(engine: &Arc<Engine>, synced: &Path, bucket: &super::Bucket, root: &Path, trigger: Trigger, idle: bool) -> Reuse {
    let shared = bucket.shared;
    let Some(within) = reuse_window(engine, trigger, shared, idle) else { return Reuse::List };
    let stop_awaiting = |engine: &Arc<Engine>| engine.lock().awaiting_activity = None;
    if shared && idle {
        let mut state = engine.lock();
        engine.await_activity(&mut state);
    }
    let age = store::stamp_age(root, Some(within), store::now_ms());
    let marked = store::marker_state(synced, &bucket.name) == store::MarkerState::Marked;
    let (Some(age), true) = (age, marked) else {
        stop_awaiting(engine);
        return Reuse::List;
    };
    let stamp = store::read_stamp(root);
    let label = label(engine);
    let mut reload = false;
    if shared {
        let (holds_placeholders, last_generation, awaiting) = {
            let state = engine.lock();
            (!state.placeholders.is_empty(), state.bucket_generation.clone(), state.awaiting_activity.is_some())
        };
        let Some(found) = stamp.as_ref().filter(|stamp| !holds_placeholders && stamp.listed_for.contains(&label)) else {
            stop_awaiting(engine);
            return Reuse::List;
        };
        let waiting = idle && awaiting;
        if idle && !waiting && age >= engine.interval() {
            return Reuse::List;
        }
        reload = Some(&found.token) != last_generation.as_ref() && trigger != Trigger::Startup;
        let span = if waiting { engine.idle_interval() } else { engine.interval() };
        if age < span {
            let mut state = engine.lock();
            engine.rearm(&mut state, span - age + schedule::jitter_ms());
        }
    } else {
        let listed_for = stamp.as_ref().map(|stamp| stamp.listed_for.clone()).unwrap_or_default();
        if !(listed_for.contains(&label) || !listed_for.iter().any(|entry| entry.ends_with(".converted-skills"))) {
            return Reuse::List;
        }
    }
    Reuse::Reuse { generation: stamp.map(|stamp| stamp.token), reload }
}

fn note_generation(engine: &Engine, written: Option<store::Stamp>, previous: Option<&store::Stamp>) {
    let Some(written) = written else { return };
    if previous.is_some_and(|previous| previous.token != written.token) {
        engine.reload_commands();
        return;
    }
    engine.lock().bucket_generation = Some(written.token);
}

struct Inventory {
    buckets: Vec<String>,
    strays: Vec<String>,
    unreadable: Vec<String>,
}

fn inventory(config_home: &Path) -> Option<Inventory> {
    let synced = store::synced_root(config_home);
    if store::root_kind(&synced, config_home) != store::RootKind::Real {
        return None;
    }
    let entries = std::fs::read_dir(&synced).ok()?;
    let mut out = Inventory { buckets: Vec::new(), strays: Vec::new(), unreadable: Vec::new() };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let marked = if entry.file_type().is_ok_and(|kind| kind.is_dir()) && names::is_bucket(&name) {
            store::marker_state(&synced, &name)
        } else {
            store::MarkerState::Unmarked
        };
        match marked {
            store::MarkerState::Marked => out.buckets.push(name),
            store::MarkerState::Unreadable(_) => out.unreadable.push(name),
            store::MarkerState::Unmarked if !names::dot_entry(&name) => out.strays.push(name),
            store::MarkerState::Unmarked => {}
        }
    }
    Some(out)
}

fn trash_strays(config_home: &Path, strays: &[String]) -> usize {
    let synced = store::synced_root(config_home);
    strays.iter().filter(|name| store::trashed(&synced.join(name), config_home)).count()
}

fn trash_recorded(root: &Path, config_home: &Path) -> Option<usize> {
    let path = root.join(names::MANIFEST);
    let text = std::fs::read_to_string(&path).ok()?;
    let manifest = store::parse_manifest(&text)?;
    let synced = store::synced_root(config_home);
    let trash = store::trash_root(config_home);
    let mut moved = 0;
    let (mut rows, mut stale, mut claims) = (Vec::new(), Vec::new(), Vec::new());
    enum Kind {
        Row(Row),
        Stale(String),
        Claim(String),
    }
    let entries = manifest
        .skills
        .iter()
        .cloned()
        .map(|row| (row.name.clone(), Kind::Row(row)))
        .chain(manifest.stale_dirs.clone().unwrap_or_default().into_iter().map(|name| (name.clone(), Kind::Stale(name))))
        .chain(manifest.pending_claims.clone().unwrap_or_default().into_iter().map(|entry| (names::parse_claim(&entry).name, Kind::Claim(entry))));
    for (name, kind) in entries {
        if let Kind::Claim(entry) = &kind {
            if claim_live(entry) {
                claims.push(entry.clone());
                continue;
            }
        }
        let keep = |kind: Kind, rows: &mut Vec<Row>, stale: &mut Vec<String>, claims: &mut Vec<String>| match kind {
            Kind::Row(row) => rows.push(row),
            Kind::Stale(name) => stale.push(name),
            Kind::Claim(entry) => claims.push(entry),
        };
        match names::listed_dir(&name, root) {
            Ok(dir) => {
                if same_file(&dir, &synced) == Some(true) || same_file(&dir, &trash) == Some(true) {
                    continue;
                }
                if store::trashed(&dir, config_home) {
                    moved += 1;
                } else {
                    keep(kind, &mut rows, &mut stale, &mut claims);
                }
            }
            Err(names::NameError::LegacyReserved) => keep(kind, &mut rows, &mut stale, &mut claims),
            Err(names::NameError::Invalid(_)) => {}
        }
    }
    if rows.is_empty() && stale.is_empty() && claims.is_empty() {
        let _ = std::fs::remove_file(&path);
    } else {
        let next = Manifest {
            last_updated: manifest.last_updated,
            skills: rows,
            stale_dirs: (!stale.is_empty()).then_some(stale),
            pending_claims: (!claims.is_empty()).then_some(claims),
            extra: manifest.extra.clone(),
        };
        let mut map = next.extra.clone();
        map.insert("lastUpdated".into(), Value::from(next.last_updated as i64));
        map.insert("skills".into(), Value::Array(next.skills.iter().map(Row::to_json).collect()));
        if let Some(stale) = next.stale_dirs {
            map.insert("staleDirs".into(), Value::from(stale));
        }
        if let Some(claims) = next.pending_claims {
            map.insert("pendingClaims".into(), Value::from(claims));
        }
        let rewritten = serde_json::to_string_pretty(&Value::Object(map)).unwrap_or_default();
        if rewritten != text {
            let _ = crate::claudeai_plugins::write_atomic(&path, rewritten.as_bytes(), None);
        }
    }
    Some(moved)
}

pub(super) fn prune_for_closed_gate(config_home: &Path) -> bool {
    if !gates::sync_off() {
        return false;
    }
    let synced = store::synced_root(config_home);
    let kind = store::root_kind(&synced, config_home);
    if !matches!(kind, store::RootKind::Real | store::RootKind::Absent) {
        return false;
    }
    let mut moved = 0;
    if let Some(found) = (kind == store::RootKind::Real).then(|| inventory(config_home)).flatten() {
        for bucket in &found.buckets {
            let root = synced.join(bucket);
            let _ = std::fs::remove_file(root.join(names::STAMP));
            if let Some(count) = trash_recorded(&root, config_home) {
                moved += count;
                if std::fs::remove_dir(&root).is_ok() {
                    store::remove_marker(&synced, bucket);
                }
            }
        }
        let others: Vec<String> = found.strays.iter().chain(found.unreadable.iter()).cloned().collect();
        moved += trash_strays(config_home, &others);
        let _ = std::fs::remove_dir(&synced);
    }
    moved > 0
}

fn classify_occupant(root: &Path, folder: &str, skill_id: &str, careful: bool) -> Occupant {
    let Some(manifest) = store::read_manifest(root) else { return Occupant::Unattributed };
    let mut another = false;
    for row in &manifest.skills {
        if same_dir(root, &row.name, folder) {
            if row.skill_id == skill_id && !row.collision_loser() {
                return Occupant::Landed;
            }
            another = true;
        }
    }
    if another {
        return Occupant::AnotherSkills;
    }
    for entry in manifest.pending_claims.iter().flatten() {
        if names::parse_claim(entry).name != folder || !claim_live(entry) {
            continue;
        }
        if !careful {
            return Occupant::InFlight;
        }
        let changed = match std::fs::metadata(root.join(folder)) {
            Ok(meta) => changed_ms(&meta),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => i64::MIN,
            Err(_) => i64::MAX,
        };
        if changed == i64::MAX || store::now_ms().saturating_sub(changed) < CLAIM_LAPSE_MS {
            return Occupant::InFlight;
        }
        return Occupant::ClaimLapsed;
    }
    Occupant::Unattributed
}

fn changed_ms(meta: &std::fs::Metadata) -> i64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.ctime() * 1000 + meta.ctime_nsec() / 1_000_000
    }
    #[cfg(not(unix))]
    {
        meta.modified().ok().and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |at| at.as_millis() as i64)
    }
}

enum Stop {
    Refused(String),
    Unexpected,
}

impl From<std::io::Error> for Stop {
    fn from(_: std::io::Error) -> Stop {
        Stop::Unexpected
    }
}

#[derive(Default)]
struct Tail {
    listed: bool,
    marked: bool,
    root: Option<PathBuf>,
    listed_dirs: Option<HashSet<PathBuf>>,
    removal_tried: HashSet<PathBuf>,
    started_pending: Vec<String>,
    changed: bool,
    target_destroyed: bool,
    refused_by_list: bool,
}

fn report(outcome: &'static str) -> Report {
    Report { outcome, ..Report::default() }
}

pub(super) fn run(engine: &Arc<Engine>, request: RoundRequest) -> Report {
    let mut tail = Tail::default();
    engine.lock().last_round_no_changes = None;
    let answer = round(engine, request, &mut tail);
    let report = match answer {
        Ok(report) => report,
        Err(stop) => {
            if tail.changed || tail.target_destroyed {
                engine.reload_commands();
            }
            match stop {
                // `skills_sync_root_refused_round` / `skills_sync_late_root_refusal`
                Stop::Refused(reason) => {
                    crate::skills::debug_log_at("WARN", &format!("skills sync: sync root refused ({reason})"));
                    tail.marked = false;
                    report("root_refused")
                }
                Stop::Unexpected => {
                    if !tail.refused_by_list {
                        engine.lock().consecutive_failed_rounds += 1;
                    }
                    report("unexpected_error")
                }
            }
        }
    };
    if tail.listed {
        engine.rearm_after_round();
    }
    for folder in &tail.started_pending {
        engine.settle_download(folder, Err("skills sync failed".into()));
    }
    engine.resolve_first_list();
    if let (Some(listed), Some(root)) = (tail.listed_dirs.as_ref(), tail.root.as_ref()) {
        remove_gone_hooks(engine, root, listed, &tail.removal_tried);
    }
    if tail.marked {
        if let Some(root) = &tail.root {
            if store::verify_root(root, &engine.ctx.config_home) {
                let _ = std::fs::remove_dir_all(store::staging(root));
            }
        }
    }
    report
}

fn remove_gone_hooks(engine: &Engine, root: &Path, listed: &HashSet<PathBuf>, tried: &HashSet<PathBuf>) {
    let lead = format!("{}{}", root.to_string_lossy(), std::path::MAIN_SEPARATOR);
    let gone: HashSet<PathBuf> = crate::hooks::skill_roots_under(&store::synced_root(&engine.ctx.config_home))
        .into_iter()
        .filter(|dir| !dir.to_string_lossy().starts_with(&lead) || !listed.contains(dir) && (tried.contains(dir) || store::skill_file_gone(dir)))
        .collect();
    gates::remove_hooks(&gone, "Those skills are gone from this account's list or from the disk.");
}

fn round(engine: &Arc<Engine>, request: RoundRequest, tail: &mut Tail) -> Result<Report, Stop> {
    let config_home = engine.ctx.config_home.clone();
    let probe = Arc::clone(&engine.ctx.probe);
    if !probe.gate_open() {
        let mut state = engine.lock();
        state.failed_landings.clear();
        let had = !state.placeholders.is_empty();
        state.placeholders.clear();
        drop(state);
        if had {
            engine.reload_commands();
        }
        return Ok(report("gate_closed"));
    }
    if probe.policy_pending() {
        return Ok(report("policy_verdict_pending"));
    }
    let Some(bucket) = probe.bucket() else {
        return Ok(report("bucket_unresolved"));
    };
    let synced = store::synced_root(&config_home);
    let root = synced.join(&bucket.name);
    tail.root = Some(root.clone());
    let idle = request.trigger == Trigger::Resync && !request.woken && engine.lock().consecutive_failed_rounds == 0 && !engine.ctx.env_sync && engine.idle_now();

    if let Reuse::Reuse { generation, reload } = decide_reuse(engine, &synced, &bucket, &root, request.trigger, idle) {
        engine.lock().bucket_generation = generation;
        if reload {
            tail.listed_dirs = Some(HashSet::new());
            engine.reload_commands();
        }
        return Ok(Report { outcome: "success", reused: true, ..Report::default() });
    }

    tail.listed = true;
    let credentials = probe.credentials();
    let listed = engine.ctx.client.list(credentials.as_ref(), probe.traffic_held());
    let not_entitled = listed.as_ref().err().is_some_and(api::ListError::not_entitled);
    tail.refused_by_list = not_entitled;
    let listed = match listed {
        Ok(rows) => rows,
        // `skills_sync_list_refused`: an account without synced skills
        // lists none.
        Err(_) if not_entitled => Vec::new(),
        Err(error) => {
            engine.lock().consecutive_failed_rounds += 1;
            crate::skills::debug_log_at("WARN", &format!("skills sync: list failed ({}{})", error.kind, error.status.map(|status| format!(", {status}")).unwrap_or_default()));
            return Ok(report("list_failed"));
        }
    };
    {
        let mut state = engine.lock();
        state.consecutive_failed_rounds = if not_entitled { state.consecutive_failed_rounds + 1 } else { 0 };
    }

    let marker = store::marker_state(&synced, &bucket.name);
    if marker == store::MarkerState::Unmarked && std::fs::symlink_metadata(&root).is_ok_and(|meta| meta.is_dir()) {
        store::trashed(&root, &config_home);
    }
    store::check_root(&root, &store::trash_root(&config_home), &config_home).map_err(|refused| Stop::Refused(refused.0))?;
    if let store::MarkerState::Unreadable(code) = marker {
        return Err(Stop::Refused(format!("unverified:{code}")));
    }
    store::ensure_marker(&synced, &bucket.name)?;
    tail.marked = true;
    let previous_stamp = store::take_stamp(&root);
    let generation = engine.lock().bucket_generation.clone();
    if bucket.shared && previous_stamp.as_ref().zip(generation.as_ref()).is_some_and(|(stamp, generation)| &stamp.token != generation) {
        engine.reload_commands();
    }
    if let Some(found) = inventory(&config_home) {
        trash_strays(&config_home, &found.strays);
    }
    let saved = store::read_manifest(&root);
    let saved_rows = saved.as_ref().map(|saved| saved.skills.clone()).unwrap_or_default();
    let mut planned = plan::plan(&root, &listed, &saved_rows, flag_on(engine, MARK_LOSER_FLAG));
    let live: HashMap<String, PathBuf> = planned.live_dirs.iter().map(|dir| (names::fold(&dir.to_string_lossy()), dir.clone())).collect();
    let owners: HashMap<String, Row> = planned
        .to_download
        .iter()
        .map(|landing| landing.item.clone())
        .chain(planned.carryover.iter().filter(|row| planned.carryover_owning_live_dir.contains(&row.skill_id)).cloned())
        .filter_map(|row| names::dir_for(&root, &row.name).ok().map(|dir| (names::fold(&dir.to_string_lossy()), row)))
        .collect();
    let landed_ids: Mutex<HashSet<String>> = Mutex::new(HashSet::new());
    let mut kept_live: HashSet<String> = HashSet::new();

    let retire = |name: &str, kept_live: &mut HashSet<String>, tried: &mut HashSet<PathBuf>| -> bool {
        let dir = match names::listed_dir(name, &root) {
            Ok(dir) => dir,
            Err(names::NameError::LegacyReserved) => return false,
            Err(names::NameError::Invalid(_)) => return true,
        };
        match liveness(&live, &dir) {
            Liveness::Live => {
                if let Some(owner) = owners.get(&names::fold(&dir.to_string_lossy())) {
                    if landed_ids.lock().unwrap_or_else(|error| error.into_inner()).contains(&owner.skill_id) {
                        return true;
                    }
                    let row = store::read_manifest(&root).and_then(|manifest| manifest.skills.into_iter().find(|row| row.skill_id == owner.skill_id));
                    if row.is_some_and(|row| !row.collision_loser() && same_dir(&root, &row.name, &owner.name)) {
                        return true;
                    }
                }
                kept_live.insert(name.to_string());
                false
            }
            Liveness::Indeterminate => false,
            Liveness::NotLive => {
                tried.insert(dir.clone());
                store::trashed(&dir, &config_home)
            }
        }
    };

    let live_names: HashSet<String> = planned.live_dirs.iter().filter_map(|dir| dir.file_name()).map(|name| name.to_string_lossy().into_owned()).collect();
    let live_folded: HashSet<String> = live_names.iter().map(|name| names::fold(name)).collect();
    {
        let mut state = engine.lock();
        let before = state.placeholders.len();
        state.placeholders.retain(|key, _| live_folded.contains(key));
        state.pending_downloads.retain(|key, _| live_folded.contains(key));
        let dropped = before - state.placeholders.len();
        drop(state);
        if dropped > 0 {
            engine.reload_commands();
        }
    }
    tail.listed_dirs = Some(planned.live_dirs.iter().cloned().collect());

    // A kept skill whose file went missing lands again.
    let mut missing: HashSet<String> = HashSet::new();
    for row in &planned.carryover {
        if !planned.carryover_owning_live_dir.contains(&row.skill_id) {
            continue;
        }
        let Ok(dir) = names::dir_for(&root, &row.name) else { continue };
        if !store::has_skill_file(&dir) {
            if let Some(item) = listed.iter().find(|item| item.skill_id == row.skill_id) {
                missing.insert(row.skill_id.clone());
                planned.to_download.push(Landing { item: item.clone(), prev: None });
            }
            continue;
        }
        let folder = dir.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
        let had = engine.lock().placeholders.remove(&names::fold(&folder)).is_some();
        if had {
            engine.settle_download(&folder, Ok(()));
            crate::listing_watch::invalidate();
            tail.changed = true;
        }
    }
    let kept: Vec<Row> = planned.carryover.iter().filter(|row| !missing.contains(&row.skill_id)).cloned().collect();
    let missing_rows: HashMap<String, Row> = planned.carryover.iter().filter(|row| missing.contains(&row.skill_id)).map(|row| (row.skill_id.clone(), row.clone())).collect();

    let mut stale: indexmap::IndexSet<String> = saved.as_ref().and_then(|saved| saved.stale_dirs.clone()).unwrap_or_default().into_iter().collect();
    let mut stale_done: HashSet<String> = HashSet::new();
    let mut claims_done: HashSet<String> = HashSet::new();
    let (pid, proc_start) = owner();
    let mut dead_claims: Vec<String> = Vec::new();
    if let Some(claims) = saved.as_ref().and_then(|saved| saved.pending_claims.clone()) {
        let mut held: HashSet<String> = HashSet::new();
        for entry in &claims {
            if claim_live(entry) {
                held.insert(names::parse_claim(entry).name);
            } else {
                dead_claims.push(entry.clone());
            }
        }
        for entry in &dead_claims {
            let name = names::parse_claim(entry).name;
            if held.contains(&name) || live_names.contains(&name) {
                continue;
            }
            stale.insert(name);
            claims_done.insert(entry.clone());
        }
    }
    for name in stale.clone() {
        if retire(&name, &mut kept_live, &mut tail.removal_tried) {
            stale.shift_remove(&name);
            stale_done.insert(name);
        }
    }
    if !stale_done.is_empty() || !claims_done.is_empty() {
        tail.changed = true;
    }
    let current: Vec<Row> = planned.carryover.iter().cloned().chain(planned.to_download.iter().filter_map(|landing| landing.prev.clone())).collect();
    let (attributed, attribution_moved) = plan::reattribute(&saved_rows, &current);
    let interval = engine.interval();
    let to_download = std::mem::take(&mut planned.to_download);
    let (due, held_back) = {
        let mut state = engine.lock();
        plan::due_landings(&mut state.failed_landings, to_download, interval, flag_on(engine, BACKOFF_FLAG), store::now_ms(), |landing| {
            landing.prev.as_ref().and_then(|prev| names::dir_for(&root, &prev.name).ok()).is_some_and(|dir| store::has_skill_file(&dir))
        })
    };
    let label = label(engine);
    let stale_list = |stale: &indexmap::IndexSet<String>| (!stale.is_empty()).then(|| stale.iter().cloned().collect::<Vec<_>>());

    if due.is_empty() && planned.to_remove.is_empty() {
        if tail.changed {
            engine.reload_commands();
        }
        if let Some(saved) = &saved {
            if !stale_done.is_empty() || !claims_done.is_empty() || attribution_moved {
                let next = Manifest { last_updated: saved.last_updated, skills: attributed.clone(), stale_dirs: stale_list(&stale), pending_claims: None, extra: Default::default() };
                let empty = HashSet::new();
                store::write_manifest(&root, &next, &Merge { stale_dirs_done: Some(&stale_done), claims_done: Some(&claims_done), removed_ids: Some(&empty), ..Merge::default() })?;
            }
            store::touch_manifest(&root);
        }
        let previous = if tail.changed { None } else { previous_stamp.as_ref() };
        let complete = stale.is_empty() && held_back.is_empty() && !not_entitled;
        note_generation(engine, store::finish_stamp(&root, complete, previous, &label), previous);
        engine.lock().last_round_no_changes = Some(true);
        let outcome = if not_entitled {
            "not_entitled"
        } else if !held_back.is_empty() {
            "landing_held_back"
        } else {
            "success"
        };
        return Ok(Report { outcome, no_changes: true, held_back: held_back.len(), total: listed.len(), ..Report::default() });
    }
    engine.lock().last_round_no_changes = Some(false);

    let mut placed = 0;
    for landing in due.iter().filter(|landing| landing.prev.is_none()) {
        let Ok(dir) = names::dir_for(&root, &landing.item.name) else { continue };
        let folder = dir.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
        let mut state = engine.lock();
        state.placeholders.insert(
            names::fold(&folder),
            Placeholder {
                name: folder.clone(),
                description: landing.item.description.clone(),
                user_invocable: landing.item.user_invocable.unwrap_or(true),
                disable_model_invocation: landing.item.disable_model_invocation.unwrap_or(false),
                dir,
            },
        );
        engine.begin_download(&mut state, &folder);
        drop(state);
        tail.started_pending.push(folder);
        placed += 1;
    }
    if placed > 0 {
        engine.reload_commands();
    }
    let claims: Vec<String> = due.iter().filter_map(|landing| names::dir_name(&root, &landing.item.name)).map(|folder| names::claim(&folder, pid, proc_start.as_deref())).collect();
    let claims_written = claims.is_empty() || {
        let next = Manifest {
            last_updated: saved.as_ref().map_or(0.0, |saved| saved.last_updated),
            skills: attributed.clone(),
            stale_dirs: stale_list(&stale),
            pending_claims: Some(claims),
            extra: Default::default(),
        };
        let empty = HashSet::new();
        store::write_manifest(&root, &next, &Merge { stale_dirs_done: Some(&stale_done), claims_done: Some(&claims_done), removed_ids: Some(&empty), ..Merge::default() }).is_ok()
    };
    engine.resolve_first_list();
    if !claims_written {
        if tail.changed {
            engine.reload_commands();
        }
        return Ok(report("pending_claims_write_failed"));
    }

    let careful = flag_on(engine, CAREFUL_FLAG);
    let held_files: Vec<bool> = due.iter().map(|landing| careful && names::dir_for(&root, &landing.item.name).ok().and_then(|dir| store::skill_file(&dir)).is_some()).collect();
    let destroyed = AtomicBool::new(false);
    let bytes = AtomicU64::new(0);
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<Option<Result<(), land::Failure>>>> = Mutex::new(vec![None; due.len()]);
    std::thread::scope(|scope| {
        for _ in 0..CONCURRENCY.min(due.len()) {
            scope.spawn(|| loop {
                let at = next.fetch_add(1, Ordering::SeqCst);
                let Some(landing) = due.get(at) else { break };
                let item = &landing.item;
                let replaces_own_copy = landing.prev.as_ref().is_some_and(|prev| !prev.collision_loser() && same_dir(&root, &prev.name, &item.name)) || missing_rows.contains_key(&item.skill_id);
                let classify = |folder: &str| classify_occupant(&root, folder, &item.skill_id, careful);
                let mark = || destroyed.store(true, Ordering::SeqCst);
                let note = |count: u64| {
                    bytes.fetch_add(count, Ordering::SeqCst);
                };
                let job = land::Job {
                    root: &root,
                    config_home: &config_home,
                    client: &engine.ctx.client,
                    credentials: credentials.as_ref(),
                    replaces_own_copy,
                    target_held_skill_file: held_files[at],
                    classify: &classify,
                    mark_target_destroyed: &mark,
                    note_downloaded_bytes: &note,
                };
                let answer = land::land(item, &job);
                let folder = names::dir_name(&root, &item.name).unwrap_or_default();
                match &answer {
                    Ok(()) => {
                        landed_ids.lock().unwrap_or_else(|error| error.into_inner()).insert(item.skill_id.clone());
                        engine.lock().placeholders.remove(&names::fold(&folder));
                        crate::listing_watch::invalidate();
                        engine.settle_download(&folder, Ok(()));
                    }
                    Err(failure) => engine.settle_download(&folder, Err(failure.cause.reason().to_string())),
                }
                results.lock().unwrap_or_else(|error| error.into_inner())[at] = Some(answer);
            });
        }
    });
    tail.target_destroyed = destroyed.load(Ordering::SeqCst);
    let results = results.into_inner().unwrap_or_else(|error| error.into_inner());

    let mut landed: Vec<Row> = Vec::new();
    let mut kept_rows: Vec<Row> = held_back.iter().filter_map(|landing| landing.prev.clone().or_else(|| missing_rows.get(&landing.item.skill_id).cloned())).collect();
    let mut deferred_rows: Vec<Row> = Vec::new();
    let (mut deferred, mut renamed_deferred) = (0usize, 0usize);
    let mut failures: HashMap<&'static str, usize> = HashMap::new();
    for (landing, answer) in due.iter().zip(results) {
        let item = &landing.item;
        match answer.unwrap_or_else(|| Err(land::download_failed())) {
            Ok(()) => {
                landed.push(item.clone());
                engine.lock().failed_landings.remove(&item.skill_id);
                if let Some(prev) = landing.prev.as_ref().filter(|prev| prev.name != item.name) {
                    if !retire(&prev.name, &mut kept_live, &mut tail.removal_tried) {
                        stale.insert(prev.name.clone());
                    }
                }
            }
            Err(failure) => {
                match failure.cause.outcome() {
                    None => deferred += 1,
                    Some(outcome) => *failures.entry(outcome).or_default() += 1,
                }
                if matches!(failure.cause, Cause::Extract | Cause::Local) {
                    plan::note_failure(&mut engine.lock().failed_landings, item, store::now_ms());
                }
                let previous = landing.prev.clone().or_else(|| missing_rows.get(&item.skill_id).cloned());
                match previous {
                    Some(previous) if failure.cause == Cause::Deferred => {
                        deferred_rows.push(previous);
                        if let Some(prev) = landing.prev.as_ref().filter(|prev| prev.name != item.name) {
                            stale.insert(prev.name.clone());
                            renamed_deferred += 1;
                        }
                    }
                    Some(previous) => kept_rows.push(previous),
                    None => {
                        if let Ok(dir) = names::dir_for(&root, &item.name) {
                            if std::fs::symlink_metadata(&dir).is_err() {
                                let folder = dir.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
                                claims_done.insert(names::claim(&folder, pid, proc_start.as_deref()));
                            }
                        }
                    }
                }
            }
        }
    }
    for name in kept_live.clone() {
        if stale.contains(&name) && retire(&name, &mut kept_live, &mut tail.removal_tried) {
            stale.shift_remove(&name);
            stale_done.insert(name);
        }
    }
    let mut remove_failed: Vec<Row> = Vec::new();
    for row in &planned.to_remove {
        if !retire(&row.name, &mut kept_live, &mut tail.removal_tried) {
            remove_failed.push(row.clone());
        }
    }
    let mut removed_ids: HashSet<String> = planned.to_remove.iter().map(|row| row.skill_id.clone()).collect();
    for row in &remove_failed {
        removed_ids.remove(&row.skill_id);
    }
    let disk_changed = tail.target_destroyed || remove_failed.len() < planned.to_remove.len() || !stale_done.is_empty() || !claims_done.is_empty();
    let rows_changed = !landed.is_empty() || disk_changed;
    let write_rows = rows_changed || renamed_deferred > 0 || attribution_moved;
    if !removed_ids.is_empty() {
        crate::listing_watch::invalidate();
    }
    if disk_changed || tail.changed {
        engine.reload_commands();
    }
    let mut rows_lost = false;
    if write_rows {
        let rows: Vec<Row> = kept.iter().chain(landed.iter()).chain(kept_rows.iter()).chain(remove_failed.iter()).cloned().collect();
        let settled: HashSet<String> = rows.iter().chain(deferred_rows.iter()).filter_map(|row| names::dir_name(&root, &row.name)).collect();
        for folder in &settled {
            claims_done.insert(names::claim(folder, pid, proc_start.as_deref()));
        }
        for entry in &dead_claims {
            if settled.contains(&names::parse_claim(entry).name) {
                claims_done.insert(entry.clone());
            }
        }
        let write = |rows: &[Row], only_over_readable: bool| {
            let next = Manifest { last_updated: store::now_ms() as f64, skills: rows.to_vec(), stale_dirs: stale_list(&stale), pending_claims: None, extra: Default::default() };
            store::write_manifest(
                &root,
                &next,
                &Merge { stale_dirs_done: Some(&stale_done), claims_done: Some(&claims_done), removed_ids: Some(&removed_ids), deferred_rows: &deferred_rows, only_over_readable },
            )
        };
        let written = write(&rows, false);
        if !landed.is_empty() {
            engine.reload_commands();
        }
        written?;
        // A landed row another process's write dropped is written again.
        let rechecks = if !landed.is_empty() && careful { 2 } else { 0 };
        for _ in 0..rechecks {
            std::thread::sleep(Duration::from_millis((LOST_ROWS_RECHECK_MS as f64 * (1.0 + schedule::rand_unit())) as u64));
            let found = store::read_manifest(&root);
            let ids: HashSet<String> = found.iter().flat_map(|manifest| manifest.skills.iter().map(|row| row.skill_id.clone())).collect();
            rows_lost = !landed.iter().all(|row| ids.contains(&row.skill_id));
            if !rows_lost {
                break;
            }
            if found.is_none() {
                continue;
            }
            if write(&landed, true).is_err() {
                break;
            }
        }
    }
    let failed = due.len() - landed.len() - deferred;
    let removed = planned.to_remove.len() - remove_failed.len();
    let complete = !not_entitled && failed == 0 && held_back.is_empty() && deferred == 0 && !rows_lost && remove_failed.is_empty() && stale.is_empty();
    let previous = if rows_changed || tail.changed { None } else { previous_stamp.as_ref() };
    note_generation(engine, store::finish_stamp(&root, complete, previous, &label), previous);
    let unremoved = remove_failed.iter().filter(|row| !kept_live.contains(&row.name)).count();
    let outcome = if failed > 0 {
        "download_failed"
    } else if not_entitled {
        "not_entitled"
    } else if !held_back.is_empty() {
        "landing_held_back"
    } else if unremoved > 0 {
        "remove_failed"
    } else {
        "success"
    };
    Ok(Report {
        outcome,
        reused: false,
        no_changes: false,
        downloaded: landed.len(),
        removed,
        failed,
        held_back: held_back.len(),
        deferred,
        total: listed.len(),
    })
}
