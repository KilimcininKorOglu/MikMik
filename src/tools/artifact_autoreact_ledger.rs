use std::collections::HashSet;
use std::path::PathBuf;

use indexmap::IndexMap;
use serde_json::{json, Map, Value};

use super::{now_ms, stamp, state, ArtifactState, Latches, State, ThreadState};

pub(crate) const RECORD: &str = "artifact-autoreact-ledger";
const MAX_AGE_MS: i64 = 86_400_000;
const SKEW_MS: i64 = 300_000;
const DEBOUNCE_MS: u64 = 10_000;
const REWRITE_MS: i64 = 3_600_000;
const HOUR_MS: i64 = 3_600_000;
const MAX_ARTIFACTS: usize = 64;
const MAX_THREADS: usize = 2000;
const MAX_IDS: usize = 500;
const MAX_ID: usize = 128;
const MAX_TURNS: usize = 600;
const BUDGET: usize = 163_840;
const THREADS_FLOOR: usize = 32_768;

struct Pending {
    sid: String,
    account: Option<String>,
    slugs: IndexMap<String, Value>,
}

#[derive(Default)]
pub(super) struct Ledger {
    pending: Option<Pending>,
    read_for: Option<String>,
    last_written: Option<String>,
    last_write_at: Option<i64>,
    last_sid: Option<String>,
    last_account: Option<Option<String>>,
    failed: bool,
    timer: bool,
    owner: Option<(String, Option<PathBuf>)>,
    retired: HashSet<String>,
    deferred_since: Option<i64>,
}

fn account() -> Option<String> {
    crate::config::global_oauth_account().and_then(|account| account.get("accountUuid").and_then(Value::as_str).map(str::to_lowercase))
}

fn session() -> Option<(std::sync::Arc<super::Runtime>, String)> {
    let rt = super::super::artifact_watch::session_runtime()?;
    let sid = crate::feedback::drafts::session_id(&rt);
    Some((rt, sid))
}

fn id_ok(value: &Value) -> bool {
    value.as_str().is_some_and(|id| (1..=MAX_ID).contains(&id.encode_utf16().count()))
}

fn date_ok(value: &Value, nullable: bool) -> bool {
    match value {
        Value::Null => nullable,
        Value::String(text) => text.encode_utf16().count() <= MAX_ID && stamp(Some(text)).is_some(),
        _ => false,
    }
}

fn ids_ok(value: Option<&Value>) -> bool {
    value.and_then(Value::as_array).is_some_and(|ids| ids.len() <= MAX_IDS && ids.iter().all(id_ok))
}

fn thread_ok(thread: &Value) -> bool {
    let Some(map) = thread.as_object() else { return false };
    map.get("id").is_some_and(id_ok)
        && map.get("activatedAt").is_some_and(|at| date_ok(at, true))
        && map.get("activatedAtObserved").is_some_and(Value::is_boolean)
        && ids_ok(map.get("seen"))
        && map.get("sent").and_then(Value::as_array).is_some_and(|sent| {
            sent.len() <= MAX_IDS && sent.iter().all(|pair| pair.as_array().is_some_and(|pair| pair.len() == 2 && id_ok(&pair[0]) && date_ok(&pair[1], true)))
        })
        && ids_ok(map.get("ownReplyIds"))
        && map.get("ownReplyIdsIncomplete").is_none_or(|flag| flag == &Value::Bool(true))
}

fn artifact_entry(entry: &Value) -> Option<Value> {
    let map = entry.as_object()?;
    let saved = map.get("savedAt").filter(|at| at.as_f64().is_some_and(f64::is_finite))?;
    let high_water = map.get("stampHighWater").filter(|at| date_ok(at, true))?;
    let ever_baselined = map.get("everBaselined").filter(|flag| flag.is_boolean())?;
    let ever_had_threads = map.get("everHadThreads").filter(|flag| flag.is_boolean())?;
    let turns = map.get("turnTimestamps").and_then(Value::as_array).filter(|turns| turns.len() <= MAX_TURNS && turns.iter().all(|at| at.as_f64().is_some_and(f64::is_finite)))?;
    let threads = match map.get("threads") {
        None => None,
        Some(threads) => Some(threads.as_array().filter(|threads| threads.len() <= MAX_THREADS && threads.iter().all(thread_ok))?),
    };
    let interrupted = match map.get("interrupted") {
        None => false,
        Some(Value::Bool(true)) => true,
        Some(_) => return None,
    };
    let mut out = Map::new();
    out.insert("savedAt".into(), saved.clone());
    out.insert("stampHighWater".into(), high_water.clone());
    out.insert("everBaselined".into(), ever_baselined.clone());
    out.insert("everHadThreads".into(), ever_had_threads.clone());
    out.insert("turnTimestamps".into(), Value::Array(turns.clone()));
    if let Some(threads) = threads {
        out.insert("threads".into(), Value::Array(threads.clone()));
    }
    if interrupted {
        out.insert("interrupted".into(), json!(true));
    }
    Some(Value::Object(out))
}

fn without_threads(entry: &Value) -> Value {
    json!({
        "savedAt": entry["savedAt"],
        "stampHighWater": null,
        "everBaselined": false,
        "everHadThreads": entry["everHadThreads"],
        "turnTimestamps": entry["turnTimestamps"],
        "threads": [],
    })
}

fn foreign(entry: &Value) -> Value {
    let mut out = without_threads(entry);
    if entry.get("interrupted") == Some(&Value::Bool(true)) {
        out["interrupted"] = json!(true);
    }
    out
}

pub(super) fn read(record: &Value, sid: &str, account: Option<&str>) -> IndexMap<String, Value> {
    let mut out = IndexMap::new();
    let Some(map) = record.as_object() else { return out };
    let envelope = map.get("type").and_then(Value::as_str) == Some(RECORD)
        && map.get("v").and_then(Value::as_f64) == Some(1.0)
        && map.get("sessionId").and_then(Value::as_str) == Some(sid)
        && map.get("accountUuid").is_some_and(|uuid| uuid.is_null() || uuid.is_string());
    let Some(artifacts) = map.get("artifacts").and_then(Value::as_object).filter(|_| envelope) else { return out };
    let other = map.get("accountUuid").and_then(Value::as_str).map(str::to_lowercase).as_deref() != account;
    if artifacts.len() > MAX_ARTIFACTS {
        return out;
    }
    for (slug, entry) in artifacts {
        let Some(entry) = artifact_entry(entry).filter(|_| super::super::artifact_watch::is_slug(slug)) else { continue };
        out.insert(slug.clone(), if other { foreign(&entry) } else { entry });
    }
    out
}

pub(super) fn last_record<'a>(rows: impl IntoIterator<Item = &'a Value, IntoIter: DoubleEndedIterator>, sid: &str) -> Option<&'a Value> {
    rows.into_iter().rev().find(|row| row.get("type").and_then(Value::as_str) == Some(RECORD) && row.get("sessionId").and_then(Value::as_str) == Some(sid))
}

fn take_up<'a>(
    ledger: &mut Ledger,
    latches: &mut Latches,
    sid: &str,
    account: Option<&str>,
    rows: Option<impl IntoIterator<Item = &'a Value, IntoIter: DoubleEndedIterator>>,
    path: Option<PathBuf>,
) {
    if ledger.read_for.as_deref() != Some(sid) {
        ledger.read_for = Some(sid.to_string());
        if let Some(record) = rows.and_then(|rows| last_record(rows, sid)) {
            ledger.retired.remove(sid);
            ledger.owner.get_or_insert_with(|| (sid.to_string(), path));
            let slugs = read(record, sid, account);
            for (slug, entry) in &slugs {
                if entry.get("interrupted") == Some(&Value::Bool(true)) {
                    let was = latches.swept.contains(slug);
                    latches.pause(slug);
                    if !was {
                        latches.clock(slug, entry["savedAt"].as_f64().map(|at| at as i64), false);
                    }
                }
            }
            ledger.pending = Some(Pending { sid: sid.to_string(), account: account.map(str::to_string), slugs });
        }
    }
    if let Some(pending) = ledger.pending.as_mut().filter(|pending| pending.sid == sid && pending.account.is_none()) {
        pending.account = account.map(str::to_string);
    }
}

fn take(ledger: &mut Ledger, sid: &str, slug: &str, account: Option<&str>, now: i64) -> Option<Value> {
    let pending = ledger.pending.as_mut().filter(|pending| pending.sid == sid)?;
    let own = pending.account.is_none() || pending.account.as_deref() == account;
    let entry = pending.slugs.shift_remove(slug)?;
    let entry = if own { entry } else { foreign(&entry) };
    let age = now - entry["savedAt"].as_f64().unwrap_or(0.0) as i64;
    if age > MAX_AGE_MS || age < -SKEW_MS {
        return None;
    }
    let mut entry = entry;
    let turns: Vec<Value> = entry["turnTimestamps"].as_array().into_iter().flatten().filter_map(Value::as_f64).map(|at| at as i64).filter(|at| now - at < HOUR_MS).map(|at| json!(at.min(now))).collect();
    entry["turnTimestamps"] = Value::Array(turns);
    Some(entry)
}

fn strings(value: &Value) -> impl Iterator<Item = String> + '_ {
    value.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string)
}

fn rehydrate(artifact: &mut ArtifactState, entry: &Value) {
    artifact.stamp_high_water = entry["stampHighWater"].as_str().map(str::to_string);
    artifact.ever_baselined = entry["everBaselined"].as_bool().unwrap_or(false);
    artifact.ever_had_threads = entry["everHadThreads"].as_bool().unwrap_or(false);
    artifact.turn_timestamps = entry["turnTimestamps"].as_array().into_iter().flatten().filter_map(Value::as_f64).map(|at| at as i64).collect();
    artifact.last_scan_at = entry["savedAt"].as_f64().map(|at| at as i64);
    for thread in entry["threads"].as_array().into_iter().flatten() {
        let Some(id) = thread["id"].as_str() else { continue };
        let sent = thread["sent"].as_array().into_iter().flatten().filter_map(|pair| Some((pair.get(0)?.as_str()?.to_string(), pair.get(1)?.as_str().map(str::to_string)))).collect();
        artifact.threads.insert(
            id.to_string(),
            ThreadState {
                activated_at: thread["activatedAt"].as_str().map(str::to_string),
                activated_observed: thread["activatedAtObserved"].as_bool().unwrap_or(false),
                seen: strings(&thread["seen"]).collect(),
                sent,
                own_reply_ids: strings(&thread["ownReplyIds"]).collect(),
                own_reply_ids_incomplete: thread["ownReplyIdsIncomplete"] == Value::Bool(true),
                ..ThreadState::default()
            },
        );
    }
}

fn reset(artifact: &mut ArtifactState) {
    artifact.threads.clear();
    artifact.baselined = false;
    artifact.ever_baselined = false;
    artifact.stamp_high_water = None;
}

pub(super) fn start_over(state: &mut State, slug: &str, account: Option<String>) {
    if let Some(entry) = state.ledger.pending.as_mut().and_then(|pending| pending.slugs.get_mut(slug)) {
        *entry = without_threads(entry);
        state.latches.clock(slug, None, false);
    }
    if let Some(artifact) = state.artifacts.get_mut(slug) {
        reset(artifact);
        if account.is_some() {
            artifact.account = account;
        }
    }
}

pub(super) fn signed_in() -> Option<String> {
    account()
}

pub(super) fn tracked<'a>(state: &'a mut State, slug: &str) -> &'a mut ArtifactState {
    let account = account();
    let State { artifacts, ledger, latches, .. } = state;
    if artifacts.contains_key(slug) {
        let artifact = artifacts.get_mut(slug).expect("present");
        if account.is_some() && artifact.account != account && !artifact.scanning {
            if artifact.account.is_some() {
                reset(artifact);
            }
            artifact.account = account;
        }
        return artifact;
    }
    let mut artifact = ArtifactState { account: account.clone(), ..ArtifactState::default() };
    if let Some(sid) = ledger.read_for.clone() {
        take_up(ledger, latches, &sid, account.as_deref(), None::<&[Value]>, None);
        if let Some(entry) = take(ledger, &sid, slug, account.as_deref(), now_ms()) {
            rehydrate(&mut artifact, &entry);
        }
    }
    artifacts.entry(slug.to_string()).or_insert(artifact)
}

pub(super) fn prepare() {
    let Some((rt, sid)) = session() else { return };
    let account = account();
    let unread = state(|state| state.ledger.read_for.as_deref() != Some(sid.as_str()));
    let path = rt.session.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).as_ref().map(|session| session.path.clone());
    let rows = path.as_deref().filter(|_| unread).map(crate::session::shared_rows);
    state(|state| {
        take_up(&mut state.ledger, &mut state.latches, &sid, account.as_deref(), rows.as_deref(), path.clone());
        if !state.ledger.retired.contains(&sid) {
            state.ledger.owner = Some((sid.clone(), path));
        }
    });
}

fn threads_of(artifact: &ArtifactState) -> Vec<Value> {
    artifact
        .threads
        .iter()
        .map(|(id, thread)| {
            let mut out = json!({
                "id": id,
                "activatedAt": thread.activated_at,
                "activatedAtObserved": thread.activated_observed,
                "seen": thread.seen.iter().collect::<Vec<_>>(),
                "sent": thread.sent.iter().map(|(id, at)| json!([id, at])).collect::<Vec<_>>(),
                "ownReplyIds": thread.own_reply_ids.iter().collect::<Vec<_>>(),
            });
            if thread.own_reply_ids_incomplete {
                out["ownReplyIdsIncomplete"] = json!(true);
            }
            out
        })
        .filter(thread_ok)
        .collect()
}

fn recent_turns(turns: impl Iterator<Item = i64>, now: i64) -> Vec<i64> {
    turns.filter(|at| now - at < HOUR_MS).collect()
}

fn live_entry(state: &State, slug: &str, artifact: &ArtifactState, now: i64, account: Option<&str>) -> Value {
    let interrupted = !state.disarmed && state.latches.swept.contains(slug);
    let cleared = state.disarmed || artifact.account.is_some() && artifact.account.as_deref() != account || state.latches.stopped.contains(slug) && !interrupted;
    let mut turns = recent_turns(artifact.turn_timestamps.iter().copied(), now);
    if turns.len() > MAX_TURNS {
        turns.drain(..turns.len() - MAX_TURNS);
    }
    let saved = artifact.last_scan_at.unwrap_or(now).max(state.latches.latch_changed_at.get(slug).copied().unwrap_or(0));
    let mut entry = json!({
        "savedAt": saved.max(0),
        "stampHighWater": if cleared { None } else { artifact.stamp_high_water.clone() },
        "everBaselined": !cleared && artifact.ever_baselined,
        "everHadThreads": artifact.ever_had_threads,
        "turnTimestamps": turns,
        "threads": if cleared { Vec::new() } else { threads_of(artifact) },
    });
    if interrupted {
        entry["interrupted"] = json!(true);
    }
    entry
}

fn bare_paused(now: i64) -> Value {
    json!({"savedAt": now, "stampHighWater": null, "everBaselined": false, "everHadThreads": false, "turnTimestamps": [], "threads": [], "interrupted": true})
}

fn entries(state: &State, sid: &str, now: i64, account: Option<&str>) -> Map<String, Value> {
    let pending: Vec<(String, Value)> = match state.ledger.pending.as_ref().filter(|pending| pending.sid == sid) {
        Some(pending) => {
            let own = pending.account.is_none() || pending.account.as_deref() == account;
            pending.slugs.iter().map(|(slug, entry)| (slug.clone(), if own { entry.clone() } else { foreign(entry) })).collect()
        }
        None => Vec::new(),
    };
    let latches = &state.latches;
    let known: HashSet<&String> = state.artifacts.keys().chain(pending.iter().map(|(slug, _)| slug)).collect();
    let bare: Vec<(String, Value)> = if state.disarmed {
        Vec::new()
    } else {
        latches.swept.iter().filter(|slug| !known.contains(slug) && !latches.left_behind(slug)).map(|slug| (slug.clone(), bare_paused(now))).collect()
    };
    let mut rows: Vec<(String, Value)> = state.artifacts.iter().rev().map(|(slug, artifact)| (slug.clone(), live_entry(state, slug, artifact, now, account))).collect();
    let mut carried: Vec<(String, Value)> = pending
        .into_iter()
        .chain(bare)
        .filter(|(slug, _)| !state.artifacts.contains_key(slug))
        .filter_map(|(slug, mut entry)| {
            let interrupted = entry.as_object_mut().and_then(|entry| entry.shift_remove("interrupted")) == Some(Value::Bool(true));
            let paused = !state.disarmed && latches.swept.contains(&slug);
            let stopped = !paused && latches.stopped.contains(&slug);
            let saved = entry["savedAt"].as_f64().unwrap_or(0.0) as i64;
            let ahead = saved - now > SKEW_MS;
            let fresh = now - saved <= MAX_AGE_MS && !ahead;
            if !fresh && !paused && !interrupted {
                return None;
            }
            let mut kept = if fresh && !stopped { entry.clone() } else { without_threads(&entry) };
            let clock = latches.latch_changed_at.get(&slug).copied().unwrap_or(0);
            kept["savedAt"] = json!(if ahead { now } else { saved }.max(clock).max(0));
            let turns: Vec<i64> = recent_turns(entry["turnTimestamps"].as_array().into_iter().flatten().filter_map(Value::as_f64).map(|at| at as i64), now).into_iter().map(|at| at.min(now)).collect();
            kept["turnTimestamps"] = json!(turns);
            if paused {
                kept["interrupted"] = json!(true);
            }
            Some((slug, kept))
        })
        .collect();
    carried.sort_by_key(|(_, entry)| std::cmp::Reverse(entry["savedAt"].as_i64().unwrap_or(0)));
    rows.extend(carried);
    // An artifact handed to another session is that session's to record.
    rows.retain(|(slug, _)| !latches.yielded.contains_key(slug));
    let interrupted = |entry: &Value| entry.get("interrupted") == Some(&Value::Bool(true));
    rows.sort_by_key(|(_, entry)| std::cmp::Reverse(interrupted(entry)));
    rows.truncate(MAX_ARTIFACTS);

    let threads_cap = THREADS_FLOOR.max((BUDGET / rows.len().max(1)).saturating_sub(1024));
    let mut out = Map::new();
    let mut size = 2;
    let mut with_threads: Vec<(String, usize)> = Vec::new();
    for (slug, mut entry) in rows.iter().cloned() {
        let threads = entry.as_object_mut().and_then(|entry| entry.shift_remove("threads"));
        let threads_len = threads.as_ref().map_or(0, |threads| threads.to_string().len());
        let keep = threads.as_ref().is_some_and(|threads| threads.as_array().is_some_and(|list| list.len() <= MAX_THREADS) && threads_len <= threads_cap);
        size += entry.to_string().len() + slug.len() + 4;
        if keep {
            entry["threads"] = threads.unwrap_or_default();
            with_threads.push((slug.clone(), threads_len));
            size += threads_len + 12;
        }
        out.insert(slug, entry);
    }
    with_threads.sort_by_key(|(_, len)| std::cmp::Reverse(*len));
    for (slug, len) in with_threads {
        if size <= BUDGET {
            break;
        }
        if let Some(entry) = out.get_mut(&slug).and_then(Value::as_object_mut) {
            entry.shift_remove("threads");
        }
        size -= len + 12;
    }
    for (slug, _) in rows.iter().rev() {
        if size <= BUDGET {
            break;
        }
        let Some(entry) = out.get(slug) else { continue };
        let len = entry.to_string().len();
        if interrupted(entry) {
            let lean = json!({"savedAt": entry["savedAt"], "stampHighWater": null, "everBaselined": false, "everHadThreads": entry["everHadThreads"], "turnTimestamps": [], "interrupted": true});
            let lean_len = lean.to_string().len();
            if lean_len < len {
                out.insert(slug.clone(), lean);
                size -= len - lean_len;
            }
        } else {
            out.shift_remove(slug);
            size -= len + slug.len() + 4;
        }
    }
    out
}

fn record(state: &State, sid: &str, now: i64, account: Option<&str>) -> Option<Value> {
    let artifacts = entries(state, sid, now, account);
    (!artifacts.is_empty()).then(|| json!({"type": RECORD, "v": 1, "sessionId": sid, "accountUuid": account, "artifacts": artifacts}))
}

fn digest(record: &Value) -> String {
    let artifacts: Vec<Value> = record["artifacts"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(slug, entry)| {
            let mut entry = entry.clone();
            entry["savedAt"] = json!(0);
            if let Some(threads) = entry.get_mut("threads").and_then(Value::as_array_mut) {
                for thread in threads {
                    thread["seen"] = json!(thread["seen"].as_array().is_some_and(|seen| !seen.is_empty()));
                    let sent: Vec<Value> = thread["sent"].as_array().into_iter().flatten().filter(|pair| !pair[1].is_null()).cloned().collect();
                    thread["sent"] = Value::Array(sent);
                }
            }
            json!([slug, entry])
        })
        .collect();
    Value::Array(artifacts).to_string()
}

fn due(state: &mut State, sid: &str, now: i64, at_exit: bool) -> Option<Value> {
    if state.ledger.retired.contains(sid) {
        return None;
    }
    let account = account();
    let record = record(state, sid, now, account.as_deref())?;
    let print = digest(&record);
    let ledger = &mut state.ledger;
    let unchanged = ledger.last_written.as_deref() == Some(print.as_str())
        && ledger.last_sid.as_deref() == Some(sid)
        && ledger.last_account.as_ref() == Some(&account)
        && !ledger.failed
        && now - ledger.last_write_at.unwrap_or(0) < REWRITE_MS;
    if !at_exit && unchanged {
        return None;
    }
    ledger.last_written = Some(print);
    ledger.last_write_at = Some(now);
    ledger.last_sid = Some(sid.to_string());
    ledger.last_account = Some(account);
    if ledger.owner.is_none() {
        ledger.owner = Some((sid.to_string(), None));
    }
    Some(record)
}

fn append_to(path: &std::path::Path, record: &Value) -> bool {
    use std::io::{Read, Seek, SeekFrom, Write};
    let Ok(mut file) = std::fs::OpenOptions::new().read(true).append(true).open(path) else { return false };
    let torn = match file.metadata() {
        Ok(meta) if meta.len() > 0 => {
            let mut last = [0u8; 1];
            file.seek(SeekFrom::End(-1)).and_then(|_| file.read_exact(&mut last)).map_or(true, |_| last[0] != b'\n')
        }
        Ok(_) => false,
        Err(_) => return false,
    };
    file.write_all(format!("{}{record}\n", if torn { "\n" } else { "" }).as_bytes()).and_then(|_| file.flush()).is_ok()
}

fn write_now(urgent: bool) {
    let Some((rt, sid)) = session() else { return };
    let now = now_ms();
    let (owner, deferred) = state(|state| {
        state.ledger.timer = false;
        let owner = state.ledger.owner.clone().unwrap_or_else(|| (sid.clone(), None));
        if owner.0 != sid && !urgent {
            let since = *state.ledger.deferred_since.get_or_insert(now);
            return (owner, Some(now - since < REWRITE_MS));
        }
        state.ledger.deferred_since = None;
        (owner, None)
    });
    if let Some(rearm) = deferred {
        if rearm {
            schedule(false);
        }
        return;
    }
    let mut targets = vec![owner];
    if targets[0].0 != sid {
        targets.push((sid.clone(), None));
    }
    for (target, path) in targets {
        let Some(record) = state(|state| due(state, &target, now, false)) else { continue };
        let written = if target == sid {
            rt.session.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).as_mut().map(|session| session.write_record(record)).is_some()
        } else {
            path.is_some_and(|path| append_to(&path, &record))
        };
        state(|state| {
            state.ledger.failed = !written;
            if !written {
                state.ledger.last_written = None;
                state.ledger.last_write_at = None;
            }
        });
    }
}

pub(crate) fn retire() {
    write_now(true);
    let sid = session().map(|(_, sid)| sid);
    state(|state| {
        retire_in(state, sid);
        super::cancel_wakes(state, None);
        state.latches.scan_generation += 1;
    });
}

fn retire_in(state: &mut State, sid: Option<String>) {
    {
        let ledger = &mut state.ledger;
        if let Some((owner, _)) = ledger.owner.take() {
            ledger.retired.insert(owner);
        }
        if let Some(sid) = sid {
            ledger.retired.insert(sid);
        }
        ledger.pending = None;
        ledger.timer = false;
        ledger.last_written = None;
        ledger.last_write_at = None;
        ledger.last_sid = None;
        ledger.last_account = None;
        ledger.failed = false;
        ledger.deferred_since = None;
        state.artifacts.clear();
        let swept: Vec<String> = state.latches.swept.iter().cloned().collect();
        state.latches.orphaned.extend(swept);
    }
}

pub(super) fn schedule(flush: bool) {
    if flush {
        write_now(true);
        return;
    }
    if state(|state| std::mem::replace(&mut state.ledger.timer, true)) {
        return;
    }
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        state(|state| state.ledger.timer = false);
        return;
    };
    handle.spawn(async {
        tokio::time::sleep(std::time::Duration::from_millis(DEBOUNCE_MS)).await;
        write_now(false);
    });
}

pub(crate) fn watch_stopped(slug: &str) {
    prepare();
    if let Some((_, sid)) = session() {
        state(|state| {
            if let Some(entry) = state.ledger.pending.as_mut().filter(|pending| pending.sid == sid).and_then(|pending| pending.slugs.get_mut(slug)) {
                *entry = without_threads(entry);
            }
        });
    }
    schedule(true);
}

pub(crate) fn at_exit(sid: &str) -> Option<Value> {
    state(|state| {
        let record = due(state, sid, now_ms(), true);
        if record.is_some() {
            state.ledger.failed = false;
        }
        record
    })
}

#[cfg(test)]
#[path = "artifact_autoreact_ledger_tests.rs"]
mod tests;
