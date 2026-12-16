use super::Session;
use crate::config::{MemoryFile, MemoryKind};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

fn move_input(files: &[MemoryFile]) -> Value {
    let text = crate::prompt::memory_reminder(files).unwrap_or_default();
    let text = text.strip_prefix("<system-reminder>\n").unwrap_or(&text);
    let text = text.strip_suffix("\n</system-reminder>").unwrap_or(text);
    let instructions: Vec<_> = files.iter().map(|file| {
        let kind = match file.kind {
            MemoryKind::Managed | MemoryKind::ManagedUnverified => "managed",
            MemoryKind::User => "user",
            MemoryKind::Project => "project",
            MemoryKind::Local => "local",
            MemoryKind::AutoMem => "memory",
        };
        let mut entry = json!({ "path": file.path.to_string_lossy(), "kind": kind, "content": file.text });
        if let Some(parent) = &file.parent {
            entry["parent"] = json!(parent.to_string_lossy());
        }
        if file.kind == MemoryKind::ManagedUnverified {
            entry["isUnverified"] = json!(true);
        }
        entry
    }).collect();
    json!({ "blocks": [{ "name": "claudeMd", "text": text }], "instructionFiles": instructions })
}

async fn move_answer(engine: &super::Engine, input: Value) -> Result<Value, String> {
    match engine.raise_with("prompt.context", input, |event| async move { (event, ()) }).await {
        Some(raised) => raised.made,
        None => Ok(Value::Null),
    }
}

fn additions(answer: &Value, known: &HashSet<PathBuf>) -> Vec<MemoryFile> {
    let mut added = Vec::new();
    for file in answer.get("instructionFiles").and_then(Value::as_array).into_iter().flatten() {
        let Some(path) = file.get("path").and_then(Value::as_str).map(PathBuf::from) else { continue };
        if known.contains(&path) {
            continue;
        }
        let kind = match file.get("kind").and_then(Value::as_str) {
            // A hook's own claim never confers policy authority.
            Some("managed") => MemoryKind::ManagedUnverified,
            Some("user") => MemoryKind::User,
            Some("project") => MemoryKind::Project,
            Some("local") => MemoryKind::Local,
            Some("memory") => MemoryKind::AutoMem,
            _ => continue,
        };
        let Some(text) = file.get("content").and_then(Value::as_str) else { continue };
        let parent = file.get("parent").and_then(Value::as_str).map(PathBuf::from);
        added.push(MemoryFile { path, kind, text: text.to_string(), parent });
    }
    added
}

// Only additions travel with a move. Neither the stored context nor the
// instruction files collected under the destination's policy are replaced.
pub(crate) fn directory_files(
    cwd: &Path,
    loaded: &[PathBuf],
    destination: &[MemoryFile],
) -> Option<tokio::sync::oneshot::Receiver<Vec<MemoryFile>>> {
    let engine = super::current()?;
    let io = super::IO_RUNTIME.as_ref()?;
    engine.host.state().cwd = cwd.to_path_buf();
    let input = move_input(destination);
    let known = loaded.iter().chain(destination.iter().map(|file| &file.path)).cloned().collect();
    let (tx, rx) = tokio::sync::oneshot::channel();
    io.spawn(async move {
        let files = match tokio::time::timeout(std::time::Duration::from_secs(60), move_answer(&engine, input)).await {
            Ok(Ok(answer)) => additions(&answer, &known),
            Ok(Err(error)) => {
                crate::skills::debug_log_at("ERROR", &format!("directory move: the prompt.context hooks failed, so the new directory's instruction files are sent without them: {error}"));
                Vec::new()
            }
            Err(_) => Vec::new(),
        };
        let _ = tx.send(files);
        crate::tui::wake();
    });
    Some(rx)
}

const ENTRY_CHARS: usize = 100_000;
const DISPATCH_CHARS: usize = 200_000;
const JOIN_FLOOR: usize = 4_000;

fn len16(text: &str) -> usize {
    text.encode_utf16().count()
}

pub(super) fn spill(session: &Session, entries: Vec<String>, event: &str) -> Vec<String> {
    let total: usize = entries.iter().map(|entry| len16(entry)).sum();
    if entries.iter().all(|entry| len16(entry) <= ENTRY_CHARS) && total <= DISPATCH_CHARS {
        return entries;
    }
    let mut out = Vec::new();
    let mut used = 0usize;
    let mut at = 0;
    while at < entries.len() {
        let entry = &entries[at];
        let room = DISPATCH_CHARS.saturating_sub(used);
        let fits = len16(entry) <= ENTRY_CHARS.min(room);
        // With little room left, the entries from here go out together.
        let taken = if fits || room >= JOIN_FLOOR { &entries[at..=at] } else { &entries[at..] };
        let text = if fits { entry.clone() } else { write_out(session, taken, ENTRY_CHARS.min(room), event) };
        used += len16(&text);
        at += taken.len();
        out.push(text);
    }
    out
}

fn write_out(session: &Session, entries: &[String], limit: usize, event: &str) -> String {
    let joined = entries.join("\n\n");
    let read = persist(session, &joined, &format!("{event}-{}", uuid::Uuid::new_v4()), "additionalContext", limit);
    let what = if entries.len() == 1 { "a context entry".to_string() } else { format!("{} context entries", entries.len()) };
    let how = if read.starts_with(crate::tools::persist::OPEN) {
        "written to disk, its head and path kept"
    } else {
        "not written to disk (the persist failed), its head kept inline"
    };
    crate::skills::debug_log_line(&format!(
        "{event}: {what} of {} characters {how} ({ENTRY_CHARS} an entry, {DISPATCH_CHARS} a dispatch; nothing refused)",
        len16(&joined)
    ));
    read
}

fn persist(session: &Session, text: &str, name: &str, kind: &str, threshold: usize) -> String {
    let dir = session.runtime.upgrade().map(|rt| crate::tools::persist::results_dir(&rt, &session.session_id));
    crate::hooks::persist_output(dir.as_deref(), text, name, kind, threshold)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session() -> Session {
        Session { cwd: "/work".into(), session_id: "s1".into(), interactive: false, model: String::new(), runtime: std::sync::Weak::new() }
    }

    #[test]
    fn directory_move_accepts_only_new_files_from_the_claude_md_hook() {
        let (dir, engine, rt) = super::super::prompt_box::started("move-context", r#"
            export const register = (on) => {
              on('prompt.context', async ($, e, next) => {
                if (e.blocks.length !== 1 || e.blocks[0].name !== 'claudeMd' ||
                    !e.blocks[0].text.includes('destination') || e.instructionFiles[0].parent !== '/importer') throw Error('wrong context')
                const result = await next(e)
                return { blocks: [{ name: 'other', text: 'ignore me' }], instructionFiles: [
                  { ...result.instructionFiles[0], content: 'rewritten' },
                  { path: '/already', kind: 'local', content: 'changed' },
                  { path: '/added', kind: 'managed', content: 'added', isUnverified: false }
                ] }
              })
            }
        "#);
        let files = [MemoryFile { path: "/new".into(), text: "destination".into(), kind: MemoryKind::Project, parent: Some("/importer".into()) }];
        let added = rt.block_on(super::super::SEATED.scope(std::sync::Arc::new(engine), async {
            let pending = directory_files(&dir, &["/already".into()], &files).unwrap();
            pending.await.unwrap()
        }));
        assert_eq!(added, [MemoryFile { path: "/added".into(), kind: MemoryKind::ManagedUnverified, text: "added".into(), parent: None }]);
        assert!(additions(&json!({ "blocks": [] }), &HashSet::new()).is_empty());
        assert_eq!(move_input(&[])["blocks"], json!([{ "name": "claudeMd", "text": "" }]));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn context_within_its_limits_is_read_as_attached() {
        let entries = vec!["a".repeat(ENTRY_CHARS), "b".repeat(ENTRY_CHARS)];
        assert_eq!(spill(&session(), entries.clone(), "tool.call"), entries);
    }

    #[test]
    fn an_over_long_entry_keeps_its_head_when_it_cannot_be_written() {
        let long = "x".repeat(ENTRY_CHARS + 1);
        let read = spill(&session(), vec!["kept".into(), long], "prompt.submit");
        assert_eq!(read[0], "kept");
        assert_eq!(
            read[1],
            format!("{}\n\n[Hook additionalContext truncated at {ENTRY_CHARS} chars \u{2014} persist-to-disk failed: {}]", "x".repeat(ENTRY_CHARS), crate::hooks::NOT_SAVED)
        );
    }

    #[test]
    fn entries_past_the_dispatch_room_go_out_together() {
        let entries = vec!["a".repeat(ENTRY_CHARS), "b".repeat(ENTRY_CHARS - 2_000), "c".repeat(3_000), "d".repeat(10)];
        let read = spill(&session(), entries, "tool.call");
        assert_eq!(read.len(), 3);
        assert_eq!(read[2], format!("{}\n\n[Hook additionalContext truncated at 2000 chars \u{2014} persist-to-disk failed: {}]", "c".repeat(2_000), crate::hooks::NOT_SAVED));
    }
}
