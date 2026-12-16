use parking_lot::Mutex;
use serde_json::{json, Value};

use crate::config::MemoryFile;
use crate::hooks::HookEvent;
use crate::tools::Runtime;

static NEXT: Mutex<Option<&'static str>> = Mutex::new(Some("session_start"));
static REPORTS: std::sync::LazyLock<tokio_util::task::TaskTracker> = std::sync::LazyLock::new(tokio_util::task::TaskTracker::new);

pub(crate) async fn finish_print_reports() {
    REPORTS.close();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(1), REPORTS.wait()).await;
}

pub fn arm(reason: &'static str) {
    *NEXT.lock() = Some(reason);
    // The conversation's read state and announcements start over with it.
    crate::nested_memory::reset();
    crate::memory_extract::reset();
    crate::memory_recall::reset();
}

pub fn eager_load(rt: &Runtime, files: &[MemoryFile]) {
    if rt.depth != 0 || !rt.hooks.workspace_trusted() {
        return;
    }
    let Some(reason) = NEXT.lock().take() else { return };
    if !rt.hooks.has(HookEvent::InstructionsLoaded) {
        return;
    }
    for file in files {
        if !reportable(file) {
            continue;
        }
        let mut fields = vec![
            ("file_path", json!(file.path)),
            ("memory_type", json!(file.kind.as_str())),
            ("load_reason", json!(if file.parent.is_some() { "include" } else { reason })),
        ];
        if let Some(parent) = &file.parent {
            fields.push(("parent_file_path", json!(parent)));
        }
        spawn(rt, fields, false);
    }
}

fn reportable(file: &MemoryFile) -> bool {
    file.kind.reported_to_hooks() && !file.path.to_string_lossy().starts_with('<')
}

fn nested_fields(file: &MemoryFile, globs: Option<&[String]>, trigger: &std::path::Path) -> Vec<(&'static str, Value)> {
    let reason = if globs.is_some() {
        "path_glob_match"
    } else if file.parent.is_some() {
        "include"
    } else {
        "nested_traversal"
    };
    let mut fields = vec![
        ("file_path", json!(file.path)),
        ("memory_type", json!(file.kind.as_str())),
        ("load_reason", json!(reason)),
    ];
    if let Some(globs) = globs {
        fields.push(("globs", json!(globs)));
    }
    fields.push(("trigger_file_path", json!(trigger)));
    if let Some(parent) = &file.parent {
        fields.push(("parent_file_path", json!(parent)));
    }
    fields
}

pub fn report_nested(rt: &Runtime, file: &MemoryFile, globs: Option<&[String]>, trigger: &std::path::Path) {
    if rt.depth != 0 || !rt.hooks.workspace_trusted() || !reportable(file) || !rt.hooks.has(HookEvent::InstructionsLoaded) {
        return;
    }
    spawn(rt, nested_fields(file, globs, trigger), true);
}

#[test]
fn nested_agents_instructions_report_the_trigger_and_import_parent() {
    let mut file = MemoryFile {
        path: "app/AGENTS.md".into(), kind: crate::config::MemoryKind::Project, parent: None, text: "instructions".into(),
    };
    let fields = |file: &MemoryFile| nested_fields(file, None, std::path::Path::new("app/main.rs")).into_iter().collect::<std::collections::HashMap<_, _>>();
    assert!(reportable(&file));
    let loaded = fields(&file);
    assert_eq!(loaded["load_reason"], "nested_traversal");
    assert_eq!(loaded["trigger_file_path"], "app/main.rs");
    assert_eq!(loaded["file_path"], "app/AGENTS.md");
    file.parent = Some(file.path.clone());
    file.path = "app/conventions.md".into();
    let imported = fields(&file);
    assert_eq!(imported["load_reason"], "include");
    assert_eq!(imported["parent_file_path"], "app/AGENTS.md");
}

fn spawn(rt: &Runtime, fields: Vec<(&str, Value)>, with_effort: bool) {
    let effort = with_effort
        .then(|| rt.effort.lock().ok().map(|level| level.clone()).filter(|level| !level.is_empty()))
        .flatten();
    let mut payload = crate::agent::hook_payload(rt, "InstructionsLoaded", None, effort.as_deref(), fields);
    if let Value::Object(map) = &mut payload {
        map.shift_remove("permission_mode");
    }
    let runner = rt.hooks.clone();
    // Keep nested discoveries asynchronous, but deliver imports before their
    // parent. Separate spawned tasks otherwise race even within a single read.
    static NESTED_TAIL: Mutex<Option<tokio::sync::oneshot::Receiver<()>>> = Mutex::new(None);
    let ordered = with_effort.then(|| {
        let (done, next) = tokio::sync::oneshot::channel();
        (NESTED_TAIL.lock().replace(next), done)
    });
    REPORTS.spawn(async move {
        let _done = if let Some((previous, done)) = ordered {
            if let Some(previous) = previous {
                let _ = previous.await;
            }
            Some(done)
        } else {
            None
        };
        let run = runner.run_event(HookEvent::InstructionsLoaded, None, "", &payload).await;
        runner.stream_progress(&run.records, payload["session_id"].as_str().unwrap_or_default());
    });
}

pub fn eager_load_pending(rt: &Runtime) {
    if NEXT.lock().is_none() || rt.depth != 0 || !rt.hooks.workspace_trusted() {
        return;
    }
    let files = crate::config::collect_memory(&rt.cwd(), rt.bare);
    eager_load(rt, &files);
}
