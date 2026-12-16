use std::sync::Mutex;

use serde_json::Value;

use super::{managed_consent, App};
use crate::terminal_io::program_status as ps;

const HIDDEN: &str = "[hidden for privacy]";

#[derive(Default)]
pub(super) struct Inputs {
    pub queued_elicitation: bool,
    pub top_dialog: Option<&'static str>,
    pub local_jsx: bool,
    pub turn: bool,
    pub delegated: bool,
}

fn waiting_for(inputs: &Inputs) -> Option<&'static str> {
    if inputs.queued_elicitation {
        return Some("input needed");
    }
    if let Some(waiting) = inputs.top_dialog {
        return Some(waiting);
    }
    if inputs.local_jsx && !inputs.turn && !inputs.delegated {
        return Some("dialog open");
    }
    None
}

pub(super) fn presence(inputs: &Inputs) -> (&'static str, Option<&'static str>) {
    if let Some(waiting) = waiting_for(inputs) {
        return ("waiting", Some(waiting));
    }
    (if inputs.turn || inputs.delegated { "busy" } else { "idle" }, None)
}

pub(super) fn written_status(status: &'static str, background_shell: bool) -> &'static str {
    if status == "idle" && background_shell { "shell" } else { status }
}

static WRITTEN: Mutex<Option<(&'static str, Option<&'static str>)>> = Mutex::new(None);

const DELEGATED: [&str; 4] = ["local_agent", "remote_agent", "in_process_teammate", "local_workflow"];

impl App {
    fn presence_inputs(&self) -> Inputs {
        let top_dialog = if managed_consent::session_active() || self.notice.is_some() {
            Some("dialog open")
        } else if let Some(prompt) = &self.permission {
            Some(if prompt.ask.is_some() || prompt.tool == "AskUserQuestion" { "input needed" } else { "permission prompt" })
        } else if self.elicitation.is_some() {
            Some("input needed")
        } else {
            None
        };
        let local_jsx = self.show_help
            || self.mcp_selection.is_some()
            || self.workflows.open
            || self.panel.is_some()
            || self.theme_picker.is_some()
            || self.import_picker.is_some()
            || self.rewind_picker.is_some()
            || self.permissions_panel.is_some()
            || self.misc_panel.is_some()
            || self.resume_picker.is_some()
            || self.memory_panel.is_some()
            || self.hooks_panel.is_some()
            || self.login.active()
            || self.worktree_exit.is_some()
            || self.rc_dialog_shown()
            || self.ur_dialog_active()
            || self.background_active();
        Inputs {
            queued_elicitation: self.elicitation_terminal.as_ref().is_some_and(|terminal| terminal.holds_request()),
            top_dialog,
            local_jsx,
            turn: self.agent.is_some(),
            delegated: DELEGATED.iter().any(|kind| self.rt.running_task_count(kind) > 0),
        }
    }

    pub(super) fn service_presence(&mut self) {
        self.service_idle_notices();
        self.write_presence();
    }

    /// The session's presence on its pid file (2.1.337 `Lue`'s effect
    /// @360102800): written at mount, before an initial prompt goes out,
    /// and again on every change.
    pub(super) fn write_presence(&mut self) {
        let (status, waiting) = presence(&self.presence_inputs());
        self.service_program_status(status, waiting);
        let status = written_status(status, self.rt.running_task_count("local_bash") > 0);
        crate::peer::idle::note_queued(!self.context_queue.is_empty());
        let mut written = WRITTEN.lock().unwrap_or_else(|error| error.into_inner());
        if *written == Some((status, waiting)) {
            return;
        }
        *written = Some((status, waiting));
        drop(written);
        let idle = matches!(status, "idle" | "shell");
        if idle {
            crate::peer::idle::set_last_turn_text(crate::peer::idle::last_turn_text(&self.messages));
        }
        crate::peer::idle::note_status(idle, status == "busy");
        crate::peer::update_session_status(status, waiting);
    }

    fn service_idle_notices(&mut self) {
        let rt = self.rt.clone();
        let lines = crate::peer::idle::take_for_tui(|| rt.current_conversation_id().unwrap_or_default());
        if !lines.is_empty() {
            self.items.extend(lines.into_iter().map(super::UiItem::Notice));
            self.repin();
        }
        let ready = self.agent.is_none()
            && !self.streaming
            && self.context_queue.is_empty()
            && self.context_jobs.is_empty()
            && !self.dialog_active()
            && !self.local_command_running();
        if let Some(prompt) = ready.then(crate::peer::idle::next_tui_prompt).flatten() {
            self.submit_blocks(String::new(), vec![prompt], super::SubmissionOrigin::IdleNotice, None);
        }
    }

    fn service_program_status(&self, status: &'static str, waiting: Option<&'static str>) {
        use crate::terminal_io::program_status::{self as ps, Mode};
        if !super::term_query::program_status() {
            ps::report(Mode::KeepNone, None);
            return;
        }
        let mode = Mode::KeepAll;
        let running = self.rt.running_tasks();
        // Shells' and monitors' starts and commands, as the goal check-in
        // keeps them (`startTime`, `kind`, `command`).
        let views = crate::goal_checkin::running_tasks(&self.rt);
        let tasks: Vec<ps::Task<'_>> = running
            .iter()
            .filter(|task| !self.rt.observers.is_observer_agent(Some(&task.task_id)))
            .map(|task| {
                let view = views.iter().find(|view| view.id == task.task_id);
                let shell = task.task_type == "local_bash";
                ps::Task {
                    id: &task.task_id,
                    kind: &task.task_type,
                    description: &task.description,
                    monitor: shell && view.is_some_and(|view| view.label == "monitor"),
                    stops_on_exit: crate::plugin_monitors::stops_on_exit(&task.task_id),
                    ambient: crate::tools::artifact_watch::ambient(&task.task_id),
                    started_ms: view.map_or(0, |view| view.started_ms),
                    command: view.filter(|view| shell && view.label == "shell").map(|view| view.text.as_str()),
                    main_session: task.subagent_type.as_deref() == Some("main-session"),
                    paused: task.task_type == "local_workflow"
                        && super::workflow_rows::tracked(&self.rt, &task.task_id).is_some_and(|(_, tracker, _)| tracker.limit_wait().is_some()),
                }
            })
            .collect();
        let todos = self.rt.todos_snapshot();
        let progress = (!todos.is_empty()).then(|| 100.0 * todos.iter().filter(|todo| todo.status == "completed").count() as f64 / todos.len() as f64);
        let awaited = (status != "busy")
            .then(|| {
                let since = ps::last_submit_ms();
                let pills: Vec<super::agents_panel::PillTask<'_>> = tasks
                    .iter()
                    .filter(|task| ps::awaited(task, since))
                    .map(|task| super::agents_panel::PillTask { kind: task.kind, monitor: task.monitor, ..Default::default() })
                    .collect();
                super::agents_panel::pill(&pills).map(|words| format!("{words} still running"))
            })
            .flatten();
        let mcp = || self.elicitation.as_ref().map(|prompt| format!("MCP input: {}", prompt.request.server));
        let blocked_text = match waiting {
            Some("permission prompt" | "input needed") => mcp().or_else(|| self.permission.as_ref().map(|prompt| self.ask_words(prompt))),
            _ => None,
        };
        let last = ps::last_turn_end();
        let root = ps::derive(&ps::Inputs {
            status,
            blocked_on: waiting,
            blocked_text,
            queued: !self.context_queue.is_empty(),
            last_turn_end: last.as_ref(),
            signed_in_since: ps::signed_in_since(),
            awaited,
            working_detail: ps::working_detail(status == "waiting"),
            done_detail: ps::done_detail(),
            progress,
        });
        let children = ps::children(&tasks);
        let marks_on = crate::terminal_io::screen_reader::prompt_marks(crate::terminal_setup::screen_reader(), self.fullscreen, crate::terminal_io::terminal().as_deref());
        let drops = if marks_on { crate::terminal_io::screen_reader::marks_written() } else { 0 };
        ps::report(mode, Some(&ps::Report { root, children, drops }));
    }

    fn asking_tool_id(&self) -> Option<&str> {
        let prompt = self.permission.as_ref().filter(|prompt| !prompt.subagent)?;
        self.items.iter().rev().find_map(|item| match item {
            super::UiItem::Tool { id, name, input, done: false, .. } if *name == prompt.tool && *input == prompt.input => Some(id.as_str()),
            _ => None,
        })
    }

    fn ask_words(&self, prompt: &super::PendingPermission) -> String {
        let text = match prompt.tool.as_str() {
            "AskUserQuestion" => question_words(&prompt.input),
            "ExitPlanMode" => "approve plan".to_string(),
            tool => {
                let shown = if crate::tool_pool::tool_list_ever_added(tool) { tool.to_string() } else { super::tool_display_name(tool, &prompt.input).trim().to_string() };
                let name = if shown.is_empty() { tool } else { shown.as_str() };
                let field = |key: &str| prompt.input.get(key).and_then(Value::as_str);
                let target = field("command").or_else(|| field("file_path")).or_else(|| field("url")).unwrap_or_default();
                if !target.is_empty() && !name.contains(target) { ps::one_line(&format!("approve {name}: {target}")) } else { format!("approve {name}") }
            }
        };
        ps::ask_text(self.asking_tool_id(), text)
    }

    pub(super) fn classify_tools_starting(&self, message: &crate::api::Message) {
        if !self.fullscreen || !message.content.iter().any(|block| matches!(block, crate::api::ContentBlock::ToolUse { .. })) {
            return;
        }
        ps::tools_starting(|| task_detail(&message.content, &self.cwd));
    }

    pub(super) fn note_hook_record(&self, record: &Value) {
        let field = |key: &str| record.get(key).and_then(Value::as_str);
        let event = field("hookEvent").unwrap_or_default();
        if field("type") != Some("hook_non_blocking_error") || !matches!(event, "PreToolUse" | "PermissionRequest") {
            return;
        }
        if let Some(id) = field("toolUseID").filter(|id| !id.is_empty()) {
            ps::note_hook_failure(id, ps::hook_failure_text(event, field("stderr").unwrap_or_default()), self.asking_tool_id());
        }
    }
}

fn question_words(input: &Value) -> String {
    let questions = input.get("questions").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    let first = questions.iter().find_map(|question| question.get("question").and_then(Value::as_str)).unwrap_or_default();
    let labels = questions
        .iter()
        .filter(|question| question.get("question").is_some_and(Value::is_string))
        .map(|question| {
            question.get("options").and_then(Value::as_array).into_iter().flatten().filter_map(|option| option.get("label").and_then(Value::as_str)).collect::<Vec<_>>()
        })
        .find(|labels| !labels.is_empty())
        .map(|labels| labels.join(" \u{b7} "))
        .unwrap_or_default();
    match (first.is_empty(), labels.is_empty()) {
        (true, _) => "answer question".to_string(),
        (false, true) => ps::one_line(&format!("answer: {first}")),
        (false, false) => ps::one_line(&format!("answer: {first} ({labels})")),
    }
}

fn plain(text: &str) -> String {
    crate::redact_secrets::redact_str(text).split_whitespace().collect::<Vec<_>>().join(" ")
}

fn task_detail(blocks: &[crate::api::ContentBlock], cwd: &std::path::Path) -> String {
    for block in blocks.iter().rev() {
        match block {
            crate::api::ContentBlock::Text { text, .. } => {
                let said = plain(text);
                if said.encode_utf16().count() > 8 {
                    return crate::tui::agents_panel::cap_units(&said, crate::tui::agents_panel::FIELD_UNITS);
                }
            }
            crate::api::ContentBlock::ToolUse { name, input, .. } => return call_detail(name, input, cwd),
            _ => {}
        }
    }
    String::new()
}

fn call_detail(name: &str, input: &Value, cwd: &std::path::Path) -> String {
    let question = input.get("questions").and_then(Value::as_array).and_then(|questions| questions.first()).and_then(|question| question.get("question")).and_then(Value::as_str);
    let description = input.get("description").and_then(Value::as_str).unwrap_or_default();
    let said = match question {
        Some(question) => question.to_string(),
        None => super::verbs::running_description(description)
            .or_else(|| (!description.is_empty()).then(|| description.to_string()))
            .or_else(|| activity(name, input, cwd))
            .unwrap_or_default(),
    };
    if said.is_empty() {
        return String::new();
    }
    let mut said = plain(&said);
    if let Some(command) = input.get("command").and_then(Value::as_str).filter(|_| said.contains(HIDDEN)) {
        let warning = match name {
            "Bash" => crate::bash_guards::destructive::bash_warning(command),
            "PowerShell" => crate::bash_guards::destructive::powershell_warning(command),
            _ => None,
        };
        if let Some(warning) = warning {
            said = format!("{said}. {warning}");
        }
    }
    crate::tui::agents_panel::cap_units(&said, crate::tui::agents_panel::FIELD_UNITS)
}

const ACTIVITY_CELLS: usize = 50;

fn activity(name: &str, input: &Value, cwd: &std::path::Path) -> Option<String> {
    let field = |key: &str| input.get(key).and_then(Value::as_str).filter(|value| !value.is_empty());
    let cut = |text: &str| crate::scheduled_firing::truncate_width(text, ACTIVITY_CELLS);
    let path = |key: &str| field(key).map(|path| super::header_path(path, cwd));
    Some(match name {
        "Read" => path("file_path").map_or("Reading file".into(), |path| format!("Reading {path}")),
        "Write" => path("file_path").map_or("Writing file".into(), |path| format!("Writing {path}")),
        "Edit" | "MultiEdit" => path("file_path").map_or("Editing file".into(), |path| format!("Editing {path}")),
        "NotebookEdit" => path("notebook_path").map_or("Editing notebook".into(), |path| format!("Editing notebook {path}")),
        "Glob" => field("pattern").map_or("Finding files".into(), |pattern| format!("Finding {}", cut(pattern))),
        "Grep" => field("pattern").map_or("Searching".into(), |pattern| format!("Searching for {}", cut(pattern))),
        "WebFetch" => field("url").map_or("Fetching web page".into(), |url| format!("Fetching {url}")),
        "WebSearch" => field("query").map_or("Searching the web".into(), |query| format!("Searching for {query}")),
        "Bash" | "PowerShell" => field("command").map_or("Running command".into(), |command| format!("Running {}", cut(command))),
        "Monitor" => "Monitoring".into(),
        "Agent" | "Task" => "Running task".into(),
        "TaskCreate" => format!("Adding task: {}", input.get("subject").and_then(Value::as_str).filter(|subject| !subject.trim().is_empty())?),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_dialog_waits_unless_a_turn_or_delegated_task_runs() {
        let open = Inputs { local_jsx: true, ..Inputs::default() };
        assert_eq!(presence(&open), ("waiting", Some("dialog open")));
        let turn = Inputs { local_jsx: true, turn: true, ..Inputs::default() };
        assert_eq!(presence(&turn), ("busy", None));
        let delegated = Inputs { local_jsx: true, delegated: true, ..Inputs::default() };
        assert_eq!(presence(&delegated), ("busy", None));
    }

    #[test]
    fn a_queued_question_outranks_the_top_dialog_which_outranks_a_turn() {
        let queued = Inputs { queued_elicitation: true, top_dialog: Some("permission prompt"), local_jsx: true, ..Inputs::default() };
        assert_eq!(presence(&queued), ("waiting", Some("input needed")));
        let prompt = Inputs { top_dialog: Some("permission prompt"), turn: true, ..Inputs::default() };
        assert_eq!(presence(&prompt), ("waiting", Some("permission prompt")));
        assert_eq!(presence(&Inputs::default()), ("idle", None));
    }

    #[test]
    fn an_idle_session_with_a_background_shell_reads_shell() {
        assert_eq!(written_status("idle", true), "shell");
        assert_eq!(written_status("busy", true), "busy");
        assert_eq!(written_status("waiting", true), "waiting");
    }

    #[test]
    fn an_answers_newest_block_names_the_task_and_an_ask_reads_as_its_words() {
        use crate::api::ContentBlock;
        let cwd = std::path::Path::new("/work");
        let call = |name: &str, input: Value| ContentBlock::ToolUse { id: "toolu_1".into(), name: name.into(), input };
        let text = |text: &str| ContentBlock::Text { text: text.into(), cache_control: None };
        let blocks = [text("Let me run the suite now."), call("Bash", serde_json::json!({"command": "cargo test", "description": "Run tests"}))];
        assert_eq!(task_detail(&blocks, cwd), "Running tests");
        assert_eq!(task_detail(&[call("Read", serde_json::json!({"file_path": "/work/src/a.rs"}))], cwd), "Reading src/a.rs");
        assert_eq!(task_detail(&[call("TodoWrite", serde_json::json!({"todos": []}))], cwd), "");
        let said = [call("Grep", serde_json::json!({"pattern": "x"})), text("ok"), text("Checking   the\nparser")];
        assert_eq!(task_detail(&said, cwd), "Checking the parser");
        assert_eq!(task_detail(&[call("Grep", serde_json::json!({"pattern": "fn main"})), text("ok")], cwd), "Searching for fn main");
        let asked = serde_json::json!({"questions": [
            {"question": "Which branch?"},
            {"question": "Keep it?", "options": [{"label": "Yes"}, {"label": "No"}]}
        ]});
        assert_eq!(question_words(&asked), "answer: Which branch? (Yes \u{b7} No)");
        assert_eq!(question_words(&serde_json::json!({})), "answer question");
        assert_eq!(call_detail("AskUserQuestion", &asked, cwd), "Which branch?");
    }
}
