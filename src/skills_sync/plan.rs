use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use super::names;
use super::store::{Row, COLLISION_LOSER};

#[derive(Debug, Clone)]
pub(super) struct Landing {
    pub item: Row,
    pub prev: Option<Row>,
}

#[derive(Debug, Default)]
pub(super) struct Plan {
    pub to_download: Vec<Landing>,
    pub to_remove: Vec<Row>,
    pub carryover: Vec<Row>,
    pub live_dirs: Vec<PathBuf>,
    pub carryover_owning_live_dir: HashSet<String>,
}

fn carry(prev: &Row, listed: &Row) -> Row {
    Row { backing_plugin_id: listed.backing_plugin_id.clone(), is_own: listed.is_own, ..prev.clone() }
}

pub(super) fn plan(root: &Path, listed: &[Row], saved: &[Row], mark_loser: bool) -> Plan {
    let saved_by_id: HashMap<&str, &Row> = saved.iter().map(|row| (row.skill_id.as_str(), row)).collect();
    let listed_ids: HashSet<&str> = listed.iter().map(|row| row.skill_id.as_str()).collect();
    let mut folded = HashSet::new();
    let mut out = Plan::default();
    for item in listed {
        let prev = saved_by_id.get(item.skill_id.as_str()).map(|prev| carry(prev, item));
        let Ok(dir) = names::dir_for(root, &item.name) else {
            out.carryover.extend(prev);
            continue;
        };
        let key = names::fold(&dir.to_string_lossy());
        if folded.contains(&key) {
            if let Some(prev) = prev {
                out.carryover.push(if mark_loser { Row { updated_at: Some(COLLISION_LOSER.into()), ..prev } } else { prev });
            }
            continue;
        }
        out.live_dirs.push(dir);
        folded.insert(key);
        match prev {
            Some(prev) if prev.updated_at == item.updated_at && prev.name == item.name && prev.requested_version == item.requested_version => {
                out.carryover_owning_live_dir.insert(prev.skill_id.clone());
                out.carryover.push(prev);
            }
            prev => out.to_download.push(Landing { item: item.clone(), prev }),
        }
    }
    out.to_remove = saved.iter().filter(|row| !listed_ids.contains(row.skill_id.as_str())).cloned().collect();
    out
}

pub(super) fn reattribute(saved: &[Row], current: &[Row]) -> (Vec<Row>, bool) {
    let by_id: HashMap<&str, &Row> = current.iter().map(|row| (row.skill_id.as_str(), row)).collect();
    let mut moved = false;
    let rows = saved
        .iter()
        .map(|row| match by_id.get(row.skill_id.as_str()) {
            None => row.clone(),
            Some(now) => {
                if !(row.backing_plugin_id == now.backing_plugin_id && row.is_own == now.is_own && row.collision_loser() == now.collision_loser()) {
                    moved = true;
                }
                (*now).clone()
            }
        })
        .collect();
    (rows, moved)
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct FailedLanding {
    pub version: String,
    pub failures: u32,
    pub failed_at_ms: i64,
}

pub(super) fn version_of(row: &Row) -> String {
    serde_json::json!([row.updated_at, row.requested_version, row.name]).to_string()
}

pub(super) fn note_failure(failed: &mut HashMap<String, FailedLanding>, row: &Row, now: i64) {
    let version = version_of(row);
    let failures = failed.get(&row.skill_id).filter(|known| known.version == version).map_or(1, |known| known.failures + 1);
    failed.insert(row.skill_id.clone(), FailedLanding { version, failures, failed_at_ms: now });
}

const NO_COPY_CAP_MS: i64 = 3_600_000;
const WITH_COPY_CAP_MS: i64 = 21_600_000;

pub(super) fn due_landings(
    failed: &mut HashMap<String, FailedLanding>,
    landings: Vec<Landing>,
    interval_ms: i64,
    backoff_on: bool,
    now: i64,
    has_copy: impl Fn(&Landing) -> bool,
) -> (Vec<Landing>, Vec<Landing>) {
    let versions: HashMap<String, String> = landings.iter().map(|landing| (landing.item.skill_id.clone(), version_of(&landing.item))).collect();
    failed.retain(|id, record| versions.get(id) == Some(&record.version));
    let (mut due, mut held) = (Vec::new(), Vec::new());
    for landing in landings {
        let Some(record) = failed.get(&landing.item.skill_id).filter(|_| backoff_on) else {
            due.push(landing);
            continue;
        };
        let mut wait = interval_ms.saturating_mul(1i64 << (record.failures.saturating_sub(1)).min(40));
        if wait > NO_COPY_CAP_MS {
            wait = if has_copy(&landing) { wait.min(WITH_COPY_CAP_MS) } else { NO_COPY_CAP_MS };
        }
        if (now - record.failed_at_ms).abs() < wait {
            held.push(landing);
        } else {
            due.push(landing);
        }
    }
    (due, held)
}
