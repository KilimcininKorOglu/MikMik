use std::io::Read;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use super::private_file;
use crate::tools::Runtime;

const MAX_SNAPSHOT_BYTES: u64 = 1024 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Snapshot {
    pub run_id: String,
    pub task_id: String,
    pub workflow_name: Option<String>,
    pub summary: String,
    pub status: String,
    pub start_time: u64,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default)]
    pub agent_count: usize,
    #[serde(default)]
    pub total_tokens: u64,
    #[serde(default)]
    pub progress: super::progress::Rows,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script: Option<super::save::Source>,
}

pub(super) fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

pub(super) fn publish(dir: &Path, row: &Snapshot) -> Result<()> {
    let target = dir.join(format!("{}.json", row.run_id));
    let temporary = dir.join(format!(".{}.tmp", uuid::Uuid::new_v4().simple()));
    let mut file = private_file(&temporary, false, false, true)?;
    let written = (|| -> Result<()> {
        serde_json::to_writer(&mut file, row)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temporary, target)?;
        Ok(())
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(temporary);
    }
    written
}

pub(crate) fn directory(rt: &Runtime, session: &str) -> Option<std::path::PathBuf> {
    uuid::Uuid::parse_str(session).ok()?;
    Some(crate::config::project_dir(&rt.cwd()).join(session).join("workflows"))
}

pub(crate) fn read_directory(dir: &Path) -> Vec<Snapshot> {
    if !std::fs::symlink_metadata(dir).is_ok_and(|meta| meta.is_dir()) {
        return Vec::new();
    }
    let Ok(entries) = dir.read_dir() else { return Vec::new() };
    let mut snapshots = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(run_id) = name.to_str().and_then(|file| file.strip_suffix(".json")) else { continue };
        if !super::valid_run_id(run_id) {
            continue;
        }
        let Ok(file) = private_file(&entry.path(), true, false, false) else { continue };
        let mut bytes = Vec::new();
        if file.take(MAX_SNAPSHOT_BYTES + 1).read_to_end(&mut bytes).is_err() || bytes.len() as u64 > MAX_SNAPSHOT_BYTES {
            continue;
        }
        if let Ok(row) = serde_json::from_slice::<Snapshot>(&bytes) {
            if row.run_id == run_id && matches!(row.status.as_str(), "completed" | "failed" | "killed" | "paused") {
                snapshots.push(row);
            }
        }
    }
    snapshots.sort_unstable_by(|a, b| b.start_time.cmp(&a.start_time).then_with(|| a.run_id.cmp(&b.run_id)));
    snapshots
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::path::PathBuf;

    struct Fixture(PathBuf);

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn newest_summary_replaces_the_paused_run_and_symlinks_are_ignored() {
        let fixture = Fixture(std::env::temp_dir().join(format!("workflow-history-{}", uuid::Uuid::new_v4())));
        let dir = fixture.0.join("workflows");
        super::super::private_directory(&dir).unwrap();
        let mut row = Snapshot {
            run_id: "wf_paused01".into(), task_id: "wpaused01".into(),
            workflow_name: Some("review-notes".into()), summary: "Reviewed notes".into(), status: "paused".into(),
            start_time: 1, duration_ms: 1300, agent_count: 1, total_tokens: 22,
            progress: Default::default(),
            script: None,
        };
        publish(&dir, &row).unwrap();
        assert_eq!(read_directory(&dir)[0].status, "paused");

        row.task_id = "wresumed1".into();
        row.status = "completed".into();
        row.duration_ms = 3400;
        let tracker = crate::workflow::progress::Tracker::new("fixture", None);
        let phase = tracker.phase("Review");
        tracker.queue(0, phase, &serde_json::json!({"label":"Summarize changes"}));
        tracker.done(0, Some((22, 2)));
        tracker.seal(false);
        row.progress = tracker.read(Clone::clone);
        publish(&dir, &row).unwrap();
        let mode = std::fs::metadata(dir.join("wf_paused01.json")).unwrap().permissions().mode();
        row.run_id = "wf_private".into();
        row.start_time = 2;
        publish(&fixture.0, &row).unwrap();
        symlink(fixture.0.join("wf_private.json"), dir.join("wf_private.json")).unwrap();

        let rows = read_directory(&dir);
        assert_eq!(mode & 0o1777, 0o600);
        assert_eq!(rows.iter().map(|row| (row.task_id.as_str(), row.status.as_str(), row.duration_ms)).collect::<Vec<_>>(),
            [("wresumed1", "completed", 3400)]);
        assert_eq!(rows[0].progress.phases, ["Review"]);
        assert_eq!(rows[0].progress.agents[&0].label, "Summarize changes");
        assert_eq!(rows[0].progress.usage(), (22, 2));
    }
}
