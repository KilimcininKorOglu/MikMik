use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;

use serde_json::Value;

use crate::compact::tasks::{self, RestorePlan};

pub(crate) fn restore_runner_list(rt: &super::Runtime, session: &str, rows: Vec<Value>, state: &Value) -> io::Result<()> {
    if !rt.session_persistence || rt.abort.load(std::sync::atomic::Ordering::Relaxed)
        || super::list_id(rt) != session || uuid::Uuid::parse_str(session).is_err()
    {
        return Ok(());
    }
    let self_hosted = crate::config::env_flag("CLAUDE_CODE_REMOTE") == Some(true)
        && crate::runtime_env::var("CLAUDE_CODE_ENVIRONMENT_KIND").as_deref() == Ok("byoc")
        && crate::runtime_env::var("CLAUDE_CODE_REMOTE_ENVIRONMENT_TYPE").as_deref() == Ok("self_hosted");
    let rollout = crate::config::growthbook_feature("tengu_velvety_robin") == Some(Value::Bool(true));
    if let Some(plan) = tasks::restore_plan(rows, state, self_hosted, rollout) {
        publish(&super::list_dir(session), &plan)?;
    }
    Ok(())
}

fn create_private(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use crate::platform::OpenOptionsExt;
        options.mode(0o600).custom_flags(crate::platform::O_NOFOLLOW);
    }
    options.open(path)
}

fn publish(dir: &Path, plan: &RestorePlan) -> io::Result<()> {
    if !plan.restore_empty && !dir.exists() {
        return Ok(());
    }
    fs::create_dir_all(dir)?;
    if !fs::symlink_metadata(dir)?.is_dir() {
        return Err(io::Error::other("task list is not a directory"));
    }
    let lock = dir.join(".lock");
    if fs::symlink_metadata(lock).is_ok_and(|entry| !entry.is_file()) {
        return Err(io::Error::other("task list lock is not a regular file"));
    }
    let _guard = super::lock_dir(dir)?;
    for entry in fs::read_dir(dir)? {
        if entry?.path().extension().is_some_and(|extension| extension == "json") {
            return if plan.reserve_existing_ids { raise_mark(dir, plan.list.highest_id) } else { Ok(()) };
        }
    }
    if !plan.restore_empty {
        return Ok(());
    }
    let mut written = Vec::new();
    let applied = (|| -> io::Result<()> {
        for task in &plan.list.tasks {
            let path = dir.join(format!("{}.json", task.id));
            let file = create_private(&path)?;
            written.push(path);
            serde_json::to_writer_pretty(file, &task.to_json())?;
        }
        raise_mark(dir, plan.list.highest_id)
    })();
    if applied.is_err() {
        for path in written {
            let _ = fs::remove_file(path);
        }
    } else if !plan.list.tasks.is_empty() {
        super::updated();
    }
    applied
}

fn raise_mark(dir: &Path, highest: u64) -> io::Result<()> {
    let path = dir.join(".highwatermark");
    let current = match fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_file() && meta.len() <= 32 => {
            let mut options = OpenOptions::new();
            options.read(true);
            #[cfg(unix)]
            {
                use crate::platform::OpenOptionsExt;
                options.custom_flags(crate::platform::O_NOFOLLOW | crate::platform::O_NONBLOCK);
            }
            let mut text = String::new();
            options.open(&path)?.take(33).read_to_string(&mut text)?;
            text.trim().parse::<u64>().map_err(io::Error::other)?
        }
        Ok(_) => return Err(io::Error::other("task list high-water mark is not a small regular file")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
        Err(error) => return Err(error),
    };
    if highest <= current {
        return Ok(());
    }
    let stage = dir.join(format!(".restore-{}.tmp", uuid::Uuid::new_v4().simple()));
    let mut file = create_private(&stage)?;
    let result = (|| {
        write!(file, "{highest}")?;
        drop(file);
        fs::rename(&stage, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(stage);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            Self(std::env::temp_dir().join(format!("task-restore-{}", uuid::Uuid::new_v4())))
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
    }

    fn request(highest: u64) -> Value {
        json!({"worker":{"external_metadata":{"task_list_restore":{"highest_id":highest}}}})
    }

    fn rows() -> Vec<Value> {
        vec![json!({"type":"system","subtype":"compact_boundary","uuid":"compact-1","compactMetadata":{
            "durationMs":5,"preCompactTaskList":{"tasks":[{"id":"3","subject":"Review draft","status":"in_progress"}],"highestId":5}
        }})]
    }

    #[test]
    fn compacted_runner_restores_the_task_and_reserves_the_host_counter() {
        let dir = Fixture::new();
        let plan = tasks::restore_plan(rows(), &request(9), false, false).unwrap();
        publish(&dir.0, &plan).unwrap();
        let path = dir.0.join("3.json");
        let restored = super::super::parse(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(restored["subject"], "Review draft");
        assert_eq!(restored["status"], "in_progress");
        assert_eq!(fs::read_to_string(dir.0.join(".highwatermark")).unwrap(), "9");
    }

    #[test]
    fn a_nonempty_list_is_preserved_even_if_transcript_tasks_collide() {
        let dir = Fixture::new();
        fs::create_dir_all(&dir.0).unwrap();
        let existing = dir.0.join("3.json");
        fs::write(&existing, b"live task contents").unwrap();
        let plan = tasks::restore_plan(rows(), &request(9), false, false).unwrap();
        publish(&dir.0, &plan).unwrap();
        assert_eq!(fs::read(&existing).unwrap(), b"live task contents");
        assert_eq!(fs::read_to_string(dir.0.join(".highwatermark")).unwrap(), "9");
        let stale_request = tasks::restore_plan(rows(), &request(6), false, false).unwrap();
        publish(&dir.0, &stale_request).unwrap();
        assert_eq!(fs::read_to_string(dir.0.join(".highwatermark")).unwrap(), "9");
    }

    #[test]
    fn a_request_without_compacted_history_cannot_create_an_empty_store() {
        let dir = Fixture::new();
        let plan = tasks::restore_plan(Vec::new(), &request(9), false, false).unwrap();
        publish(&dir.0, &plan).unwrap();
        assert!(!dir.0.exists());
        assert!(tasks::restore_plan(rows(), &json!({"readFailed":true}), true, true).is_none());
        assert!(tasks::restore_plan(rows(), &json!({}), false, false).is_none());
        let implicit = tasks::restore_plan(rows(), &json!({"worker":{}}), true, false).unwrap();
        assert_eq!(implicit.list.highest_id, 5);
    }

    #[cfg(unix)]
    #[test]
    fn a_refused_counter_rolls_back_tasks_without_touching_its_link_target() {
        let root = Fixture::new();
        let dir = root.0.join("tasks");
        fs::create_dir_all(&dir).unwrap();
        let target = root.0.join("unrelated");
        fs::write(&target, b"99").unwrap();
        crate::platform::symlink(&target, dir.join(".highwatermark")).unwrap();
        let plan = tasks::restore_plan(rows(), &request(9), false, false).unwrap();
        assert!(publish(&dir, &plan).is_err());
        assert!(!dir.join("3.json").exists());
        assert_eq!(fs::read(&target).unwrap(), b"99");
    }
}
