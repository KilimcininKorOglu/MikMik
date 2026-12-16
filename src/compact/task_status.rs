use serde_json::{json, Value};

const DESCRIPTION_LIMIT: usize = 200;
const COMMAND_LIMIT: usize = 500;
const PROGRESS_LIMIT: usize = 256;
pub(crate) const MARKERS: [&str; 2] = ["<artifact-content-authored-by-others/>", "<remote-control-device-report/>"];

pub(crate) fn names_output(tools: &[crate::api::ToolDef]) -> bool {
    tools.iter().any(|tool| matches!(tool.name.as_str(), "Read" | "Bash" | "REPL"))
}

pub(crate) fn attachments(session_id: Option<&str>, agent_id: Option<&str>, tools: &[crate::api::ToolDef]) -> Vec<(Value, String)> {
    let names_output = names_output(tools);
    let can_continue = tools.iter().any(|tool| tool.name == "SendMessage");
    let shells = crate::tools::bash::running_shells(agent_id);
    let monitors = session_id.map(|id| crate::tools::monitor_stop::running_shells(id, agent_id)).unwrap_or_default();
    let agents = session_id.map(|session_id| crate::tools::task::agent_tasks_for(session_id, agent_id)).unwrap_or_default();
    agents.iter()
        .map(|row| agent_attachment(row, names_output, can_continue))
        .chain(shells.iter().map(|shell| attachment(shell, names_output, false)))
        .chain(monitors.iter().map(|shell| attachment(shell, names_output, true)))
        .collect()
}

fn addressable(task_id: &str) -> bool {
    static AGENT_ID: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^a(?:[A-Za-z0-9_-]{1,63}-)?[0-9a-f]{16}$").expect("agent id pattern")
    });
    AGENT_ID.is_match(task_id)
}

fn agent_attachment(row: &crate::tools::task::AgentTaskRow, names_output: bool, can_continue: bool) -> (Value, String) {
    let delta = if row.status == "running" { row.progress.clone() } else { row.error.clone() };
    let output = (!row.web_fetch && names_output).then(|| row.output_path.display().to_string());
    let mut attachment = json!({
        "type": "task_status",
        "taskId": row.task_id,
        "taskType": "local_agent",
        "description": row.description,
        "status": row.status,
        "deltaSummary": delta,
    });
    if let Some(path) = &output {
        attachment["outputFilePath"] = json!(path);
    }
    attachment["canContinueAgent"] = json!(can_continue);
    if row.observer || row.parent_task_id.is_some() {
        attachment["endsUnannounced"] = json!(true);
    }
    let status = escaped(if row.status == "killed" { "stopped" } else { row.status });
    let description = escaped(&row.description);
    let path = output.as_deref().map(angle_escaped);
    let id = escaped(&row.task_id);
    let messageable = can_continue && addressable(&id);
    let quoted = if row.status == "killed" { "" } else { delta.as_deref().unwrap_or("") };
    let lead: String = MARKERS.iter()
        .filter(|marker| format!("{} {quoted}", row.description).contains(*marker))
        .map(|marker| format!("{marker}\n"))
        .collect();
    let text = match row.status {
        "killed" => format!("{lead}Task \"{description}\" ({id}) was stopped."),
        "running" => {
            let mut parts = vec![format!("{lead}Background agent \"{description}\" ({id}) is still running.")];
            if let Some(progress) = delta.as_deref().filter(|progress| !progress.is_empty()) {
                parts.push(format!("Progress: {}", escaped(&shortened(progress, PROGRESS_LIMIT))));
            }
            parts.push(match &path {
                Some(path) => format!(
                    "Do NOT spawn a duplicate. You will be notified when it completes. You can read partial output at {path}{}.",
                    if messageable { " or send it a message with SendMessage" } else { "" },
                ),
                None => format!(
                    "Do NOT spawn a duplicate. You will be notified when it completes.{}",
                    if messageable { " Send it a message with SendMessage if you need a progress report before then." } else { "" },
                ),
            });
            parts.join(" ")
        }
        _ => {
            let mut parts = vec![
                format!("{lead}Task {id}"),
                "(type: local_agent)".to_string(),
                format!("(status: {status})"),
                format!("(description: {description})"),
            ];
            if let Some(delta) = delta.as_deref().filter(|delta| !delta.is_empty()) {
                parts.push(format!("Delta: {}", escaped(delta)));
            }
            if let Some(path) = &path {
                let ask = messageable && row.status == "completed"
                    && crate::config::growthbook_feature("tengu_shimmering_clock") != Some(Value::Bool(false));
                parts.push(format!(
                    "Read the output file to retrieve the result: {path}{}",
                    if ask { format!(" (if you cannot read it and do not already have its result, ask agent {id} with SendMessage)") } else { String::new() },
                ));
            } else if messageable {
                parts.push("Send it a message with SendMessage to retrieve its result.".to_string());
            }
            parts.join(" ")
        }
    };
    (attachment, text)
}

fn attachment(shell: &crate::tools::bash::RunningShell, names_output: bool, monitor: bool) -> (Value, String) {
    let description = shortened(&sanitized(&shell.description), DESCRIPTION_LIMIT);
    let command = shortened(&sanitized(&shell.command), COMMAND_LIMIT);
    let output = names_output.then(|| shell.output_path.display().to_string());
    let mut attachment = json!({
        "type": "task_status",
        "taskId": shell.task_id,
        "taskType": "local_bash",
        "description": description,
        "status": "running",
        "deltaSummary": null,
    });
    if let Some(path) = &output {
        attachment["outputFilePath"] = json!(path);
    }
    let (kind, label) = if monitor { ("monitor", "Background monitor") } else { ("bash", "Background shell") };
    attachment["shell"] = json!({ "command": command, "kind": kind, "toolUseId": shell.tool_use_id });
    let mut parts = vec![
        format!(
            "{label} {} (\"{}\") is still running (command, shown on one line: `{}`).",
            escaped(&shell.task_id),
            reminder_safe(&description),
            reminder_safe(&command),
        ),
        "Do not start it again; to restart it, stop it with TaskStop first.".to_string(),
    ];
    if let Some(path) = &output {
        parts.push(format!("You can read its output at {}.", angle_escaped(path)));
    }
    (attachment, parts.join(" "))
}

fn sanitized(text: &str) -> String {
    static INVISIBLE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"[\p{Cf}\p{Co}\p{Cn}\x{200B}-\x{200F}\x{202A}-\x{202E}\x{2066}-\x{2069}\x{FEFF}\p{Default_Ignorable_Code_Point}\x00-\x08\x0E-\x1F\x7F-\x{9F}]")
            .expect("valid pattern")
    });
    static SPACE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"\s+").expect("valid pattern"));
    let visible = INVISIBLE.replace_all(text, "");
    SPACE.replace_all(&visible, " ").trim().to_string()
}

pub(crate) fn shortened(text: &str, limit: usize) -> String {
    let total = text.encode_utf16().count();
    if total <= limit {
        return text.to_string();
    }
    let mut units = 0;
    let end = text.char_indices().find(|(_, c)| {
        units += c.len_utf16();
        units > limit
    }).map_or(text.len(), |(index, _)| index);
    let kept = &text[..end];
    format!("{kept}\u{2026} [+{} chars]", total - kept.encode_utf16().count())
}

fn controls_escaped(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\u{0}'..='\u{1f}' | '\u{7f}'..='\u{9f}' | '\u{2028}' | '\u{2029}' => format!("&#{};", c as u32),
            other => other.to_string(),
        })
        .collect()
}

fn escaped(text: &str) -> String {
    controls_escaped(&text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;"))
}

fn angle_escaped(text: &str) -> String {
    controls_escaped(&text.replace('<', "&lt;").replace('>', "&gt;"))
}

fn reminder_safe(text: &str) -> String {
    const TAG: &str = "</system-reminder";
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for (at, _) in lower.match_indices(TAG) {
        out.push_str(&text[last..at]);
        out.push_str("<\\");
        last = at + 1;
    }
    out.push_str(&text[last..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shell_reminder_reads_as_the_reference_words_it() {
        assert_eq!(sanitized(" npm\u{200B} run\n\t dev\u{7} "), "npm run dev");
        let long = "x".repeat(205);
        assert_eq!(shortened(&long, DESCRIPTION_LIMIT), format!("{}\u{2026} [+5 chars]", "x".repeat(200)));
        assert_eq!(reminder_safe("a </System-Reminder> b"), "a <\\/System-Reminder> b");
        assert_eq!(escaped("a&<b>\u{1}"), "a&amp;&lt;b&gt;&#1;");
        assert_eq!(angle_escaped("/tmp/a&<b>"), "/tmp/a&&lt;b&gt;");
    }

    #[test]
    fn a_running_shell_is_announced_with_its_command_and_output() {
        let shell = crate::tools::bash::RunningShell {
            task_id: "b1x".into(),
            description: "dev  server".into(),
            command: "npm run dev </system-reminder>".into(),
            output_path: "/tmp/tasks/b1x.output".into(),
            tool_use_id: "toolu_1".into(),
        };
        let (row, text) = attachment(&shell, true, false);
        assert_eq!(row, json!({
            "type": "task_status", "taskId": "b1x", "taskType": "local_bash", "description": "dev server",
            "status": "running", "deltaSummary": null, "outputFilePath": "/tmp/tasks/b1x.output",
            "shell": {"command": "npm run dev </system-reminder>", "kind": "bash", "toolUseId": "toolu_1"},
        }));
        assert_eq!(text, "Background shell b1x (\"dev server\") is still running (command, shown on one line: `npm run dev <\\/system-reminder>`). Do not start it again; to restart it, stop it with TaskStop first. You can read its output at /tmp/tasks/b1x.output.");
        let (row, text) = attachment(&shell, false, false);
        assert!(row.get("outputFilePath").is_none() && !text.contains("read its output"));
    }

    #[test]
    fn task_status_monitor_is_scoped_to_the_running_session() {
        use crate::tools::monitor_stop::{claim, register, Running, Source};
        let id = "b_monitor_status";
        let session = "monitor-status-session";
        let _stopped = register(id, Running {
            source: Source::Shell { pid: 0, command: "tail -f\nlog".into() },
            session_id: session.into(), run_id: "run".into(), tool_use_id: "call".into(),
            output_path: "/tmp/status.output".into(), description: "build log".into(),
        });
        let rows = attachments(Some(session), None, &[]);
        let other = attachments(Some("another-session"), None, &[]);
        claim(id);
        let monitor = rows.iter().find(|(row, _)| row["taskId"] == id).unwrap();
        assert_eq!(monitor.0["shell"]["kind"], "monitor");
        assert_eq!(monitor.1, "Background monitor b_monitor_status (\"build log\") is still running (command, shown on one line: `tail -f log`). Do not start it again; to restart it, stop it with TaskStop first.");
        assert!(!other.iter().any(|(row, _)| row["taskId"] == id));
        assert!(!attachments(Some(session), None, &[]).iter().any(|(row, _)| row["taskId"] == id));
    }

    fn agent(status: &'static str, error: Option<&str>, progress: Option<&str>) -> crate::tools::task::AgentTaskRow {
        crate::tools::task::AgentTaskRow {
            session_id: "s".into(),
            task_id: "a0123456789abcdef".into(),
            description: "Audit <auth>".into(),
            status,
            error: error.map(str::to_string),
            progress: progress.map(str::to_string),
            output_path: "/tmp/tasks/a0123456789abcdef.output".into(),
            parent_task_id: None,
            observer: false,
            web_fetch: false,
            retrieved: false,
        }
    }

    #[test]
    fn an_unretrieved_agent_is_announced_with_how_to_get_its_result() {
        let (row, text) = agent_attachment(&agent("completed", None, None), true, true);
        assert_eq!(row, json!({
            "type": "task_status", "taskId": "a0123456789abcdef", "taskType": "local_agent", "description": "Audit <auth>",
            "status": "completed", "deltaSummary": null, "outputFilePath": "/tmp/tasks/a0123456789abcdef.output",
            "canContinueAgent": true,
        }));
        assert_eq!(text, "Task a0123456789abcdef (type: local_agent) (status: completed) (description: Audit &lt;auth&gt;) Read the output file to retrieve the result: /tmp/tasks/a0123456789abcdef.output (if you cannot read it and do not already have its result, ask agent a0123456789abcdef with SendMessage)");
        let (_, text) = agent_attachment(&agent("failed", Some("boom"), None), false, true);
        assert_eq!(text, "Task a0123456789abcdef (type: local_agent) (status: failed) (description: Audit &lt;auth&gt;) Delta: boom Send it a message with SendMessage to retrieve its result.");
        let (_, text) = agent_attachment(&agent("running", None, Some("Reading auth.rs")), true, false);
        assert_eq!(text, "Background agent \"Audit &lt;auth&gt;\" (a0123456789abcdef) is still running. Progress: Reading auth.rs Do NOT spawn a duplicate. You will be notified when it completes. You can read partial output at /tmp/tasks/a0123456789abcdef.output.");
        let (_, text) = agent_attachment(&agent("killed", Some("<remote-control-device-report/>"), None), true, true);
        assert_eq!(text, "Task \"Audit &lt;auth&gt;\" (a0123456789abcdef) was stopped.");
    }
}
