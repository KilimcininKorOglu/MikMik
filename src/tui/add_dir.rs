use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{json, Value};

use super::{permissions_panel::PermissionsPanel, App, UiItem};
use crate::hooks::HookEvent;
use crate::tools::Runtime;

impl App {
    pub(super) fn add_dir_command(&mut self, args: &str) {
        let dirs: Vec<String> = {
            let policy = self.rt.policy.lock().unwrap_or_else(|error| error.into_inner());
            policy.additional_dirs.iter().map(|dir| dir.display().to_string()).collect()
        };
        match PermissionsPanel::validate_dir(&self.cwd, &dirs, args.trim()) {
            Err(spans) => {
                let text = super::cmd_panels::ansi_text(&spans);
                if let Ok(mut guard) = self.rt.session.lock() {
                    if let Some(session) = guard.as_mut() {
                        let _ = session.record_interactive_local("add-dir", args, &text);
                    }
                }
                self.items.push(UiItem::StyledResult(text, true));
            }
            Ok(path) => self.open_add_dir_for(args.trim(), PathBuf::from(path)),
        }
        self.repin();
    }

    pub(super) fn add_validated_dir(&mut self, path: String, remember: bool) -> String {
        let dir = PathBuf::from(&path);
        let (all, fresh) = {
            let mut policy = self.rt.policy.lock().unwrap_or_else(|error| error.into_inner());
            let fresh = !policy.additional_dirs.contains(&dir);
            if fresh {
                policy.additional_dirs.push(dir.clone());
            }
            (policy.additional_dirs.clone(), fresh)
        };
        if fresh {
            self.reread_instructions("directory_added");
        }
        crate::agent::announce_directories(&self.rt, &[dir], &[], &all);
        directory_added(self.rt.clone(), path.clone());
        let shown = format!("\x1b[1m{path}\x1b[22m");
        let mut text = if remember {
            let saved = crate::config::transact_local_settings(&self.cwd, |object| {
                let permissions = object.entry("permissions").or_insert_with(|| json!({}));
                if !permissions.is_object() {
                    *permissions = json!({});
                }
                let list = permissions
                    .as_object_mut()
                    .expect("object")
                    .entry("additionalDirectories")
                    .or_insert_with(|| json!([]));
                if let Some(list) = list.as_array_mut() {
                    if !list.iter().any(|entry| entry.as_str() == Some(path.as_str())) {
                        list.push(json!(path));
                    }
                }
                Ok(())
            });
            match saved {
                Ok(()) => format!("Added {shown} as a working directory and saved to local settings"),
                Err(error) => format!("Added {shown} as a working directory. Couldn't save it to local settings: {error}"),
            }
        } else {
            format!("Added {shown} as a working directory for this session")
        };
        text.push_str(" \x1b[2m\u{b7} /permissions to manage\x1b[22m");
        text
    }
}

fn directory_added(rt: Arc<Runtime>, directory: String) {
    let mut payload = crate::agent::hook_payload(
        &rt,
        "DirectoryAdded",
        None,
        None,
        vec![("directory", json!(directory)), ("source", json!("slash_command"))],
    );
    if let Value::Object(map) = &mut payload {
        map.shift_remove("permission_mode");
    }
    tokio::spawn(async move {
        let run = rt.hooks.run_event(HookEvent::DirectoryAdded, None, "", &payload).await;
        rt.hooks.stream_progress(&run.records, payload["session_id"].as_str().unwrap_or_default());
        for result in run.results.iter().filter(|result| !result.succeeded && !result.output.is_empty()) {
            crate::skills::debug_log_line(&format!("DirectoryAdded hook failed: {}", result.output));
        }
        let failed = run.results.iter().filter(|result| !result.succeeded).count();
        let mut lines: Vec<String> = run
            .results
            .iter()
            .filter_map(|result| result.system_message.as_deref().filter(|message| !message.is_empty()))
            .map(|message| format!("DirectoryAdded hook: {message}"))
            .collect();
        if failed > 0 {
            let noun = if failed == 1 { "hook" } else { "hooks" };
            lines.push(format!("{failed} DirectoryAdded {noun} failed; output is in the debug log, not shown here"));
        }
        if !lines.is_empty() {
            rt.push_notification(lines.join("\n"), json!({"kind": "task-notification"}));
        }
    });
}
