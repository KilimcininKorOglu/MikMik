use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{LazyLock, Mutex};

use serde_json::{Map, Value};

use crate::tools::task::{notice_description, notice_field, notice_reason, push_adopt_notice, NoticeShape};
use crate::tools::Runtime;

static CARRIED: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

const ARGS_MAX: usize = 16_000;

const ARGS_LEFT_OUT: &str = " The launch's args are not in this call: they are not JSON, are too long or too deeply nested for a notice, or hold characters a notice never repeats. Add them as args, or the run resumes without its input.";

const CANNOT_ASK: &str = " This session's permission mode cannot ask for approval, so the run will not continue in this session unless that call is already allowed.";

fn transcript_dir(cwd: &Path, session: &str, run_id: &str) -> PathBuf {
    crate::config::project_dir(cwd).join(session).join("subagents").join("workflows").join(run_id)
}

pub(crate) fn adoptable(rt: &Runtime) -> Vec<Value> {
    if !crate::tools::task::adopt_enabled() {
        return Vec::new();
    }
    let cwd = rt.cwd();
    let registry = super::registry().lock().unwrap_or_else(|error| error.into_inner());
    let mut carried: Vec<Value> = registry
        .iter()
        .filter(|((owner, _), run)| *owner == rt.owner_session_id && run.active && !run.cancel.load(Ordering::SeqCst))
        .filter_map(|((_, run_id), run)| {
            let target = run.resume_target.as_ref()?;
            let dir = transcript_dir(&cwd, &run.progress.session, run_id);
            let mut entry = Map::new();
            entry.insert("taskId".into(), Value::String(run.task_id.clone()));
            entry.insert("workflowRunId".into(), Value::String(run_id.clone()));
            entry.insert("scriptPath".into(), Value::String(target.script.to_string_lossy().into_owned()));
            if let Some(args) = &target.args {
                entry.insert("argsJson".into(), Value::String(args.to_string()));
            }
            entry.insert("description".into(), Value::String(run.description.clone()));
            let dir = crate::platform::canonicalize(&dir).unwrap_or(dir);
            entry.insert("transcriptDir".into(), Value::String(dir.to_string_lossy().into_owned()));
            Some(Value::Object(entry))
        })
        .collect();
    carried.sort_by(|a, b| a["taskId"].as_str().cmp(&b["taskId"].as_str()));
    carried
}

pub(crate) fn checkpoint(rt: &Runtime, task_ids: &[String]) {
    let mut carried = CARRIED.lock().unwrap_or_else(|error| error.into_inner());
    for id in task_ids {
        if super::pause_run(&rt.owner_session_id, id).is_some() {
            carried.insert(id.clone());
        }
    }
}

pub(super) fn take_carried(task_id: &str) -> bool {
    CARRIED.lock().unwrap_or_else(|error| error.into_inner()).remove(task_id)
}

fn in_projects(path: &str) -> Option<PathBuf> {
    let path = PathBuf::from(path);
    let projects = crate::config::config_dir().join("projects");
    let resolved = crate::platform::canonicalize(&projects).unwrap_or_else(|_| projects.clone());
    (path.is_absolute()
        && !path.components().any(|part| matches!(part, Component::ParentDir))
        && (path.starts_with(&projects) || path.starts_with(&resolved)))
        .then_some(path)
}

fn link_transcripts(cwd: &Path, session: &str, run_id: &str, carried: &Path) -> std::io::Result<()> {
    let here = transcript_dir(cwd, session, run_id);
    if here == carried || crate::platform::canonicalize(&here).ok().as_deref() == Some(carried) {
        return Ok(());
    }
    std::fs::metadata(carried.join("journal.jsonl"))?;
    if let Some(parent) = here.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::remove_file(&here) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => {
            if let Err(error) = std::fs::remove_dir(&here) {
                if crate::platform::errno(&error) == Some(libc::ENOTEMPTY) {
                    std::fs::remove_dir_all(&here)?;
                }
            }
        }
    }
    crate::platform::symlink(carried, &here)
}

fn args_part(args_json: Option<&str>) -> String {
    let Some(text) = args_json else { return "}).".into() };
    if text.encode_utf16().count() > ARGS_MAX {
        return format!("}}).{ARGS_LEFT_OUT}");
    }
    match serde_json::from_str::<Value>(text).ok().filter(|value| !value.is_null()) {
        None if text.trim() == "null" => "}).".into(),
        None => format!("}}).{ARGS_LEFT_OUT}"),
        Some(value) => {
            let twice = serde_json::to_string(&value.to_string()).unwrap_or_default();
            match notice_field(&twice, ARGS_MAX, NoticeShape::Quoted) {
                Some(args) => format!(", args: JSON.parse({args})}})."),
                None => format!("}}).{ARGS_LEFT_OUT}"),
            }
        }
    }
}

fn resume_hint(script_path: &str, run_id: &str, args_json: Option<&str>, tail: &str) -> String {
    let (Some(script), Some(run)) = (notice_field(script_path, 4096, NoticeShape::Plain), notice_field(run_id, 128, NoticeShape::Closers)) else {
        return " Its script's file name or run id holds what this notice does not repeat, so no call to resume it is given.".into();
    };
    format!(
        " To resume manually: Workflow({{scriptPath: {}, resumeFromRunId: {}{}{tail}",
        serde_json::to_string(&script).unwrap_or_default(),
        serde_json::to_string(&run).unwrap_or_default(),
        args_part(args_json),
    )
}

fn carried_notice(description: &str, reason: &str, resume: Option<(&str, &str, Option<&str>)>, tail: &str) -> String {
    let hint = resume.map(|(script, run, args)| resume_hint(script, run, args, tail)).unwrap_or_default();
    format!(
        "Background workflow \"{}\" was checkpointed for the background fork but could not be resumed ({}).{hint}",
        notice_description(description),
        notice_reason(reason),
    )
}

pub(crate) fn adopt(rt: &Runtime, entries: &[Value], session_id: &str) {
    let cwd = rt.cwd();
    let dont_ask = rt.policy.lock().unwrap_or_else(|error| error.into_inner()).mode.as_str() == "dontAsk";
    for entry in entries {
        let (Some(task_id), Some(run_id)) = (
            entry.get("taskId").and_then(Value::as_str),
            entry.get("workflowRunId").and_then(Value::as_str).filter(|id| id.len() <= 128 && super::valid_run_id(id)),
        ) else {
            crate::skills::debug_log_line("[adopt] workflow entry dropped");
            continue;
        };
        let description = entry.get("description").and_then(Value::as_str).unwrap_or_default();
        let args = entry.get("argsJson").and_then(Value::as_str);
        let Some(script) = entry.get("scriptPath").and_then(Value::as_str).filter(|path| in_projects(path).is_some()) else {
            crate::skills::debug_log_at("WARN", &format!("[adopt] workflow {task_id} skipped: scriptPath rejected"));
            push_adopt_notice(rt, task_id, &carried_notice(description, "adopt scriptPath rejected", None, ""), "failed");
            continue;
        };
        let linked = entry.get("transcriptDir").and_then(Value::as_str).and_then(in_projects)
            .ok_or_else(|| std::io::Error::other("transcriptDir rejected"))
            .and_then(|carried| link_transcripts(&cwd, session_id, run_id, &carried));
        let notice = match linked {
            Ok(()) => carried_notice(description, "a carried workflow runs again only through the Workflow tool", Some((script, run_id, args)), if dont_ask { CANNOT_ASK } else { "" }),
            Err(error) => {
                crate::skills::debug_log_at("WARN", &format!("[adopt] workflow {task_id} skipped: {error}"));
                carried_notice(description, "transcript link failed", Some((script, run_id, args)), "")
            }
        };
        push_adopt_notice(rt, task_id, &notice, "failed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_carried_workflow_notice_names_the_call_that_resumes_it() {
        assert_eq!(
            carried_notice("Audit docs", "a carried workflow runs again only through the Workflow tool", Some(("/p/s/workflows/scripts/audit-wf_abc123.js", "wf_abc123", Some("{\"n\":1}"))), CANNOT_ASK),
            "Background workflow \"Audit docs\" was checkpointed for the background fork but could not be resumed (a carried workflow runs again only through the Workflow tool). To resume manually: Workflow({scriptPath: \"/p/s/workflows/scripts/audit-wf_abc123.js\", resumeFromRunId: \"wf_abc123\", args: JSON.parse(\"{\\\"n\\\":1}\")}). This session's permission mode cannot ask for approval, so the run will not continue in this session unless that call is already allowed.",
        );
        assert_eq!(args_part(None), "}).");
        assert_eq!(args_part(Some("null")), "}).");
        assert_eq!(args_part(Some("{broken")), format!("}}).{ARGS_LEFT_OUT}"));
        assert_eq!(
            carried_notice("Audit", "adopt scriptPath rejected", None, ""),
            "Background workflow \"Audit\" was checkpointed for the background fork but could not be resumed (adopt scriptPath rejected).",
        );
        assert!(resume_hint("/p/a\u{202e}.js", "wf_abc123", None, "").starts_with(" Its script's file name or run id"));
    }
}
