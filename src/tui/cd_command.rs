use std::path::{Path, PathBuf};

use super::cd_mcp::{self, CdMcp};
use super::cd_trust::CdTrust;
use super::cmd_panels::CmdPanel;
use super::misc_panels::MiscPanel;
use super::{App, UiItem};
use crate::api::ContentBlock;
use crate::cd_rules::{self, Check};
use crate::config::MemoryFile;

fn bold(text: &str) -> String {
    format!("\x1b[1m{text}\x1b[22m")
}

fn reminder(text: &str) -> String {
    format!("<system-reminder>\n{text}\n</system-reminder>")
}

enum Target {
    NotFound(PathBuf),
    NotADirectory { path: PathBuf, parent: PathBuf },
    Same(PathBuf),
    Blocked(String),
    Ok(PathBuf),
}

pub(super) fn expand(typed: &str, cwd: &Path) -> PathBuf {
    let path = super::image_paste::command_path(typed);
    let typed = path.as_ref();
    let path = if typed == "~" {
        crate::platform::home_dir().unwrap_or_else(|| PathBuf::from(typed))
    } else if let Some(rest) = typed.strip_prefix("~/") {
        crate::platform::home_dir().map_or_else(|| PathBuf::from(typed), |home| home.join(rest))
    } else {
        PathBuf::from(typed)
    };
    let joined = if path.is_absolute() { path } else { cwd.join(path) };
    normalise(&joined)
}

fn normalise(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn resolve(typed: &str, cwd: &Path) -> Target {
    let path = expand(typed, cwd);
    match std::fs::metadata(&path) {
        Ok(meta) if !meta.is_dir() => {
            let parent = path.parent().map(Path::to_path_buf).unwrap_or_else(|| path.clone());
            return Target::NotADirectory { path, parent };
        }
        Ok(_) => {}
        Err(_) => return Target::NotFound(path),
    }
    let canonical = crate::platform::canonicalize(&path).unwrap_or_else(|_| path.clone());
    let current = crate::platform::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    if canonical == current {
        return Target::Same(canonical);
    }
    match cd_rules::check(&path, &canonical, cwd) {
        Check::Allowed => Target::Ok(canonical),
        blocked => Target::Blocked(cd_rules::refusal(&canonical.display().to_string(), &blocked, bold)),
    }
}

pub(super) struct Moved {
    pub(super) dir: PathBuf,
    pub(super) typed: String,
    notice: String,
    gated_notice: String,
    previous_files: Vec<PathBuf>,
    pub(super) gated: bool,
    grants_dropped: bool,
    pub(super) pending: Vec<String>,
}

pub(super) struct PendingMove {
    moved: Moved,
    files: tokio::sync::oneshot::Receiver<Vec<MemoryFile>>,
}

pub(super) enum Next {
    Panel(CmdPanel),
    Done,
}

impl App {
    pub(super) fn cd_command(&mut self, args: &str) {
        let typed = args.trim();
        let text = if typed.is_empty() {
            "Usage: /cd <path>".to_string()
        } else {
            match resolve(typed, &self.cwd) {
                Target::NotFound(path) => format!("Couldn't find a directory at {}.", bold(&path.display().to_string())),
                Target::NotADirectory { path, parent } => format!(
                    "{} isn't a directory. Did you mean {}?",
                    bold(&path.display().to_string()),
                    bold(&parent.display().to_string())
                ),
                Target::Same(dir) => format!("Already in {}.", bold(&dir.display().to_string())),
                Target::Blocked(message) => message,
                Target::Ok(dir) => {
                    if crate::config::project_trusted(&dir) {
                        let moved = self.cd_relocate(typed, dir);
                        match self.cd_next(moved) {
                            Next::Panel(panel) => {
                                self.notifications.remove("effort-level", std::time::Instant::now());
                                self.misc_panel = Some(MiscPanel::Cmd(panel));
                                self.repin();
                            }
                            Next::Done => {}
                        }
                    } else {
                        self.notifications.remove("effort-level", std::time::Instant::now());
                        self.misc_panel = Some(MiscPanel::Cmd(CmdPanel::CdTrust(CdTrust::new(dir, typed.to_string()))));
                        self.repin();
                    }
                    return;
                }
            }
        };
        self.cd_finish(args, text);
    }

    pub(super) fn cd_finish(&mut self, args: &str, text: String) {
        self.record_command_result("cd", args, &text);
        self.notifications.remove("effort-level", std::time::Instant::now());
        self.items.push(UiItem::StyledResult(text, true));
        self.repin();
    }

    pub(super) fn cd_relocate(&mut self, typed: &str, dir: PathBuf) -> Moved {
        let previous_files: Vec<PathBuf> = self.claude_md.iter().map(|file| file.path.clone()).collect();
        // A move reloads folder instructions, not the session's persistent memory.
        let previous = std::mem::replace(&mut self.cwd, dir.clone());
        self.pre_cd_project.get_or_insert(previous);
        self.cwd_changed_to(&dir);
        let grants_dropped = {
            let mut policy = self.rt.policy.lock().unwrap_or_else(|error| error.into_inner());
            policy.cwd = dir.clone();
            policy.root = dir.clone();
            policy.drop_claude_session_grants() > 0
        };
        crate::bg::rehome_job(&dir);
        let launch = crate::worktree_launch::launch_dir().map(Path::to_path_buf);
        let launched_here = launch.as_deref().is_some_and(|launch| same_folder(launch, &dir));
        let explicit = crate::config::explicitly_trusted(&dir)
            && launch.as_deref().is_none_or(|launch| same_folder(launch, &dir) || crate::config::explicitly_trusted(launch));
        let gated = !launched_here && !explicit && crate::config::declares_gated_grants(&dir);
        if gated {
            crate::config::gate_folder(&dir);
        } else {
            crate::config::lift_folder_gate(&dir);
        }
        let pending = crate::mcp::relocate::relocate_project(&dir);
        crate::sandbox::root_move_hold::release();
        crate::config::reload_settings();
        // The new folder's instruction files are read once its settings are in
        // force: its `claudeMdExcludes`, its Read deny rules and the AGENTS.md
        // plugin's `instructionFiles` choice.
        self.claude_md = crate::config::collect_memory(&self.cwd, self.rt.bare);

        let shown = dir.display().to_string();
        let launched_from = crate::config::project_config_root().map(|root| root.display().to_string());
        let notice = reminder(&format!(
            "The session's working directory has changed to {shown} (via /cd). The environment block at the start of this conversation still names the previous directory \u{2014} that information is stale. All tool calls and relative paths now resolve from {shown}. {}",
            match &launched_from {
                None => format!("Project settings (permission rules, hooks), project MCP servers, and project skills now come from {shown}; its CLAUDE.md, if any, follows below. Environment variables set by the previous directory's settings stay in effect for this process \u{2014} they cannot be unset \u{2014} and the new directory's settings env is applied on top of them."),
                Some(root) => format!("Project settings (permission rules, hooks), project MCP servers, and project skills still come from {root}, where this session was launched, and not from {shown}, whose CLAUDE.md, if any, follows below."),
            }
        ));
        let gated_notice = if !gated {
            String::new()
        } else {
            reminder(&match &launched_from {
                None => format!("Note: {shown} declares project permission rules and/or additional directories in its settings, but they are NOT applied \u{2014} the workspace is trusted only through a parent directory's grant, and project-scoped grants require trusting this directory explicitly. Tool calls those rules would have pre-approved will ask for permission."),
                Some(root) => format!("Note: {root} declares project permission rules and/or additional directories in its settings, but they are NOT applied \u{2014} while the session is outside {root}, they count only if both it and {shown} have been trusted explicitly. Tool calls those rules would have pre-approved will ask for permission."),
            })
        };
        let notice = [notice.as_str(), gated_notice.as_str()]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        Moved { dir, typed: typed.to_string(), notice, gated_notice, previous_files, gated, grants_dropped, pending }
    }

    fn cd_memory_context(&self, loaded: &[PathBuf], added: Vec<MemoryFile>) -> String {
        let files: Vec<MemoryFile> = self
            .claude_md
            .iter()
            .filter(|file| matches!(file.kind, crate::config::MemoryKind::Project | crate::config::MemoryKind::Local))
            .filter(|file| !loaded.contains(&file.path))
            .cloned()
            .chain(added)
            .collect();
        let Some(text) = crate::prompt::memory_reminder(&files) else { return String::new() };
        text.strip_prefix("<system-reminder>\n")
            .and_then(|text| text.strip_suffix("\n</system-reminder>"))
            .map(str::to_string)
            .unwrap_or_default()
    }

    pub(super) fn cd_next(&mut self, moved: Moved) -> Next {
        if moved.gated {
            return Next::Panel(CmdPanel::CdTrust(CdTrust::backstop(moved)));
        }
        self.cd_next_servers(moved)
    }

    fn cd_next_servers(&mut self, moved: Moved) -> Next {
        if moved.pending.is_empty() {
            self.cd_complete(moved, None);
            return Next::Done;
        }
        Next::Panel(CmdPanel::CdMcp(CdMcp::new(moved.pending.clone(), moved)))
    }

    pub(super) fn cd_backstop_answer(&mut self, moved: Moved, accept: bool) -> Next {
        if accept {
            crate::config::trust_project(&moved.dir);
            crate::config::lift_folder_gate(&moved.dir);
            crate::config::reload_settings();
        }
        let mut moved = moved;
        if accept {
            moved.notice = moved.notice.replace(
                &moved.gated_notice,
                &reminder("The user trusted this directory explicitly: its project permission rules and additional directories are now applied."),
            );
        }
        self.cd_next_servers(moved)
    }

    pub(super) fn cd_accept(&mut self, typed: &str, dir: &Path) -> Next {
        let home = crate::platform::home_dir().and_then(|home| crate::platform::canonicalize(home).ok());
        if home.as_deref() == crate::platform::canonicalize(dir).ok().as_deref() {
            crate::config::trust_session();
        } else {
            crate::config::trust_project(dir);
        }
        let moved = self.cd_relocate(typed, dir.to_path_buf());
        self.cd_next(moved)
    }

    pub(super) fn cd_stay(&self) -> String {
        format!("Staying in {}", bold(&self.cwd.display().to_string()))
    }

    pub(super) fn cd_complete(&mut self, moved: Moved, choice: Option<cd_mcp::Choice>) {
        if let Some(choice) = choice {
            crate::mcp::resolve_held_servers(&moved.dir, &choice.approved, choice.enable_all);
        }
        if !self.startup_context_pending && crate::mods::may_hear("prompt.context") && self.cd_context_allowed() {
            if let Some(files) = crate::mods::directory_files(&moved.dir, &moved.previous_files, &self.claude_md) {
                // Keep the next submission behind the move, but let the event
                // loop answer a hook's own prompt.read or prompt.fill.
                self.streaming = true;
                self.pending_move = Some(PendingMove { moved, files });
                return;
            }
        }
        self.publish_move(moved, Vec::new());
    }

    fn cd_context_allowed(&self) -> bool {
        !self.rt.bare && !self.remote_attached() && !crate::config::safe_mode()
            && !crate::env_registry::env_bool("CLAUDE_CODE_DISABLE_CLAUDE_MDS")
            && self.rt.hooks.workspace_trusted() && crate::config::project_trusted(&self.cwd)
    }

    pub(super) fn service_cd_context(&mut self) {
        let Some(pending) = self.pending_move.as_mut() else { return };
        if !self.streaming || pending.moved.dir != self.cwd {
            self.pending_move = None;
            return;
        }
        let mut added = match pending.files.try_recv() {
            Ok(files) => files,
            Err(tokio::sync::oneshot::error::TryRecvError::Empty) => return,
            Err(tokio::sync::oneshot::error::TryRecvError::Closed) => Vec::new(),
        };
        self.service_mod_logs();
        let Some(PendingMove { moved, .. }) = self.pending_move.take() else { return };
        self.streaming = false;
        if !added.is_empty() {
            if self.cd_context_allowed() {
                self.filter_move_files(&mut added);
            } else {
                added.clear();
            }
        }
        self.publish_move(moved, added);
        super::frame_clock::changed();
    }

    fn filter_move_files(&self, added: &mut Vec<MemoryFile>) {
        let excludes = crate::config::settings_value(&self.cwd, "claudeMdExcludes");
        let patterns: Vec<_> = excludes.as_ref().and_then(serde_json::Value::as_array).into_iter().flatten()
            .filter_map(serde_json::Value::as_str)
            .filter_map(|pattern| globset::GlobBuilder::new(pattern.trim()).literal_separator(true).build().ok())
            .map(|glob| glob.compile_matcher())
            .collect();
        let managed_only = crate::config::agents_md_mode() == Some("managed-only");
        let readable = |path: &Path| {
            !patterns.iter().any(|pattern| pattern.is_match(path)) && !crate::turn_reminders::read_denied(&self.rt, path)
        };
        let allowed = |path: &Path| {
            if !path.is_absolute() || !readable(path) {
                return false;
            }
            match crate::platform::canonicalize(path) {
                Ok(real) => real == path || readable(&real),
                Err(error) => error.kind() == std::io::ErrorKind::NotFound,
            }
        };
        added.retain(|file| {
            let enabled = match file.kind {
                crate::config::MemoryKind::AutoMem => crate::config::auto_memory_enabled() && !crate::memory_recall::replaces_index(),
                _ => !managed_only,
            };
            enabled && allowed(&file.path) && file.parent.as_deref().is_none_or(allowed)
        });
    }

    fn publish_move(&mut self, mut moved: Moved, added: Vec<MemoryFile>) {
        let memory = self.cd_memory_context(&moved.previous_files, added);
        if !memory.is_empty() {
            moved.notice.push_str("\n\n");
            moved.notice.push_str(&memory);
        }
        let mut lines = vec![format!("Moved to {}", bold(&moved.dir.display().to_string()))];
        if moved.grants_dropped {
            lines.push("Permission to edit the previous directory's .claude files ended with the move".to_string());
        }
        let text = lines.join("\n");
        // The move stamps the request route, then writes the command's rows
        // and the notice the model reads as a meta row.
        let (provider, credential) = self.rt.api.request_route();
        if let Ok(mut guard) = self.rt.session.lock() {
            if let Some(session) = guard.as_mut() {
                session.record_api_request_route(provider, credential);
                let _ = session.record_interactive_local_notice("cd", &moved.typed, &text, &moved.notice);
            }
        }
        self.carry_command_rows("cd", &moved.typed, &text);
        let mut notice = moved.notice;
        notice.push('\n');
        self.context_pending.push_meta(ContentBlock::text(notice));
        self.items.push(UiItem::MovedResult(text));
        self.repin();
    }
}

#[tokio::test]
async fn cd_includes_new_agents_instructions_without_repeating_the_previous_folder() {
    let cwd = std::env::temp_dir().join(format!("cd-agents-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&cwd).unwrap();
    let (mut app, _events) = App::for_test(&cwd);
    let instruction = |path: &str, text: &str| MemoryFile {
        path: cwd.join(path), kind: crate::config::MemoryKind::Project, parent: None, text: text.into(),
    };
    app.claude_md = vec![instruction("AGENTS.md", "previous notes"), instruction("sub/AGENTS.md", "new folder notes")];
    let context = app.cd_memory_context(&[cwd.join("AGENTS.md")], Vec::new());
    assert!(context.contains("new folder notes"));
    assert!(!context.contains("previous notes"));
    std::mem::forget(app);
    std::fs::remove_dir_all(cwd).unwrap();
}

fn same_folder(a: &Path, b: &Path) -> bool {
    crate::platform::canonicalize(a).unwrap_or_else(|_| a.to_path_buf()) == crate::platform::canonicalize(b).unwrap_or_else(|_| b.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::MemoryKind;

    #[tokio::test]
    async fn directory_move_keeps_native_memory_and_filters_denied_mod_files_and_imports() {
        let cwd = crate::platform::canonicalize(&std::env::temp_dir()).unwrap().join(format!("move-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        let (mut app, _events) = App::for_test(&cwd);
        app.rt.policy.lock().unwrap().add_turn_rules(&[], &["Read(./secret/**)".into()]);
        let file = |name: &str, text: &str| MemoryFile {
            path: cwd.join(name), text: text.into(), kind: MemoryKind::Project, parent: None,
        };
        let old = file("old.md", "already sent");
        app.claude_md = vec![old.clone(), file("CLAUDE.md", "native instructions")];
        let denied = file("secret/hidden.md", "hidden instructions");
        let imported = MemoryFile { parent: Some(denied.path.clone()), ..file("imported.md", "hidden import") };
        let mut added = vec![denied, imported, file("extra.md", "hook instructions")];
        app.filter_move_files(&mut added);
        let text = app.cd_memory_context(&[old.path], added);
        assert!(text.contains("native instructions"));
        assert!(text.contains("hook instructions"));
        assert!(!text.contains("hidden"));
        assert!(!text.contains("already sent"));
        assert_eq!(app.claude_md.len(), 2);
        let _ = std::fs::remove_dir_all(cwd);
    }
}
