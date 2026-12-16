use super::protocol;

pub const RESULT_MAX: usize = 4000;
pub const SUMMARY_MAX: usize = 200;
const NAME_MAX: usize = 256;

fn strip_hidden(text: &str, keep_newlines: bool) -> String {
    text.chars()
        .filter(|c| {
            if *c == '\n' || *c == '\t' {
                return keep_newlines;
            }
            !(c.is_control() || matches!(*c, '\u{2028}' | '\u{2029}' | '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{2060}' | '\u{FEFF}'))
        })
        .collect()
}

pub fn clip(text: &str, max: usize) -> String {
    let clean = strip_hidden(text.trim(), true);
    if clean.chars().count() <= max {
        clean
    } else {
        clean.chars().take(max).collect()
    }
}

pub fn label(text: &str, max: usize) -> String {
    clip(text, max).split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn attr(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&apos;")
}

const UNKNOWN_SENDER: &str = "[unknown sender]";

pub fn teammate_message(from: &str, text: &str, color: Option<&str>, summary: Option<&str>, forged: bool) -> String {
    let sender = label(from, NAME_MAX);
    let sender = if sender.is_empty() { UNKNOWN_SENDER.to_string() } else { sender };
    let color = color.filter(|color| super::PALETTE.contains(color) || matches!(*color, "teal" | "violet" | "olive")).map(|color| format!(" color=\"{color}\"")).unwrap_or_default();
    let summary = summary.map(|summary| label(summary, SUMMARY_MAX)).filter(|summary| !summary.is_empty()).map(|summary| format!(" summary=\"{}\"", attr(&summary))).unwrap_or_default();
    let verified = if forged { " verified=\"false\"" } else { "" };
    format!("<teammate-message teammate_id=\"{}\"{color}{summary}{verified}>\n{text}\n</teammate-message>", attr(&sender))
}

pub fn shutdown_instructions(request_id: &str) -> String {
    let well_formed = request_id.strip_prefix("shutdown-").and_then(|rest| rest.split_once('@')).is_some_and(|(digits, who)| {
        (1..=20).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit()) && (1..=64).contains(&who.len())
            && who.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    });
    let id = if well_formed { request_id } else { "<requestId of the shutdown request>" };
    let input = serde_json::json!({ "to": super::LEAD, "message": { "type": "shutdown_response", "request_id": id, "approve": true } });
    let verbatim = if well_formed { "" } else { " and request_id is the request's requestId value, copied verbatim" };
    format!(
        "To approve it, call SendMessage with exactly this input, where \"message\" is a JSON object rather than a string{verbatim}: {input}. Approving ends your process; a plain-text acknowledgment does not shut you down. To decline, for example because you're mid-task, send the same input with \"approve\": false and a \"reason\"."
    )
}

pub fn with_shutdown_instructions(text: &str, from: &str) -> String {
    if from != super::LEAD || !text.contains("\"shutdown_request\"") {
        return text.to_string();
    }
    match protocol::parse_shutdown_request(text) {
        Some(request) => format!("{text}\n\nThis is a shutdown request. {}", shutdown_instructions(&request.request_id)),
        None => text.to_string(),
    }
}

pub struct Rendered<'a> {
    pub from: &'a str,
    pub text: &'a str,
    pub color: Option<&'a str>,
    pub summary: Option<&'a str>,
}

pub fn join(messages: &[Rendered<'_>], recipient_is_lead: bool) -> String {
    messages
        .iter()
        .map(|message| {
            let text = if recipient_is_lead { message.text.to_string() } else { with_shutdown_instructions(message.text, message.from) };
            teammate_message(message.from, &text, message.color, message.summary, false)
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

pub fn cut_result(result: &str, reachable: bool) -> Option<String> {
    let result = strip_hidden(result.trim(), true);
    if result.is_empty() {
        return None;
    }
    if result.chars().count() <= RESULT_MAX {
        return Some(result);
    }
    let head: String = result.chars().take(RESULT_MAX).collect();
    let note = if reachable { "[result truncated \u{2014} ask the agent for the rest via SendMessage]" } else { "[result truncated]" };
    Some(format!("{head}\n{note}"))
}

pub(crate) const TEAMMATE_SECTION: &str = "# Agent Teammate Communication\n\nIMPORTANT: You are running as an agent in a team. To communicate with anyone on your team, use the SendMessage tool with `to: \"<name>\"` to send messages to specific teammates.\n\nJust writing a response in text is not visible to others on your team - you MUST use the SendMessage tool.\n\nThe user interacts primarily with the team lead. Your work is coordinated through the task system and teammate messaging.\n";

/// The reminder on an in-process teammate's first turn: who it is, where the
/// team's config and task list live, and who leads.
pub fn team_context(agent_name: &str, team: &str, config_dir: &std::path::Path, task_list: &str, task_list_tools: bool) -> String {
    let dir = config_dir.display();
    let list = if task_list_tools { format!("\n- Task list: {dir}/tasks/{task_list}/") } else { String::new() };
    let check = if task_list_tools {
        " Check the task list periodically. Create new tasks when work should be divided. Mark tasks resolved when complete."
    } else {
        ""
    };
    format!(
        "<system-reminder>\n# Team Coordination\n\nYou are a teammate in this session's agent team.\n\n**Your Identity:**\n- Name: {agent_name}\n\n**Team Resources:**\n- Team config: {dir}/teams/{team}/config.json{list}\n\n**Team Leader:** The team lead's name is \"team-lead\". Send updates and completion notifications to them.\n\nRead the team config to discover your teammates' names.{check}\n\n**IMPORTANT:** Always refer to active teammates by their NAME (e.g., \"team-lead\", \"analyzer\", \"researcher\"). Use an `agentId` (format `a...-...`, from the spawn result) only to resume a background agent that has already completed. When messaging, use the name directly:\n\n```json\n{{\n  \"to\": \"team-lead\",\n  \"message\": \"Your message here\",\n  \"summary\": \"Brief 5-10 word preview\"\n}}\n```\n</system-reminder>"
    )
}

/// What wakes an idle teammate that claimed an open task.
pub fn open_task_prompt(id: &str, subject: &str, description: &str) -> String {
    let mut text = format!("Complete all open tasks. Start with task #{id}: \n\n {subject}");
    if !description.is_empty() {
        text.push_str("\n\n");
        text.push_str(description);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_first_turn_names_the_team_config_the_task_list_and_the_lead() {
        let text = team_context("researcher", "alpha", std::path::Path::new("/c"), "alpha", true);
        assert!(text.starts_with("<system-reminder>\n# Team Coordination\n\nYou are a teammate in this session's agent team.\n\n**Your Identity:**\n- Name: researcher\n\n**Team Resources:**\n- Team config: /c/teams/alpha/config.json\n- Task list: /c/tasks/alpha/\n\n**Team Leader:** The team lead's name is \"team-lead\"."));
        assert!(text.contains("teammates' names. Check the task list periodically. Create new tasks when work should be divided. Mark tasks resolved when complete.\n\n**IMPORTANT:**"));
        assert!(text.ends_with("  \"summary\": \"Brief 5-10 word preview\"\n}\n```\n</system-reminder>"));
        let without = team_context("researcher", "alpha", std::path::Path::new("/c"), "alpha", false);
        assert!(without.contains("- Team config: /c/teams/alpha/config.json\n\n**Team Leader:**"));
        assert!(without.contains("Read the team config to discover your teammates' names.\n\n**IMPORTANT:**"));
    }

    #[test]
    fn a_claimed_task_wakes_the_teammate_with_its_subject_and_description() {
        assert_eq!(open_task_prompt("3", "Write docs", ""), "Complete all open tasks. Start with task #3: \n\n Write docs");
        assert_eq!(open_task_prompt("3", "Write docs", "Cover the CLI."), "Complete all open tasks. Start with task #3: \n\n Write docs\n\nCover the CLI.");
    }
}
