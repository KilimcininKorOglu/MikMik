use super::notifications::{Notification, Priority};
use super::{App, InputState, UiItem};

pub(super) struct Run {
    name: String,
    items: usize,
    context: usize,
    reply: Option<String>,
}

pub(super) struct AfterTurn {
    name: String,
    args: String,
    answers: Vec<UiItem>,
}

impl AfterTurn {
    fn echo(&self) -> String {
        if self.args.is_empty() { format!("/{}", self.name) } else { format!("/{} {}", self.name, self.args) }
    }

    fn stdout(&self) -> String {
        self.answers.iter().filter_map(answer).filter(|text| !text.is_empty()).collect::<Vec<_>>().join("\n")
    }

    fn into_rows(self) -> Vec<UiItem> {
        let mut rows = vec![UiItem::User(self.echo().into())];
        rows.extend(self.answers);
        rows
    }
}

fn take_answers(items: &mut Vec<UiItem>, from: usize, active: &mut Option<usize>) -> Vec<UiItem> {
    let mut answers = Vec::new();
    let mut index = from.min(items.len());
    while index < items.len() {
        if answer(&items[index]).is_some() {
            answers.push(items.remove(index));
            if let Some(at) = active.as_mut().filter(|at| **at > index) {
                *at -= 1;
            }
        } else {
            index += 1;
        }
    }
    answers
}

fn holds_rows_for_turn_end() -> bool {
    crate::config::growthbook_feature("tengu_foamy_spring") != Some(serde_json::Value::Bool(false))
}

pub(super) fn canonical(typed: &str) -> Option<&'static str> {
    let registry = || {
        crate::commands::SLASH_COMMANDS
            .iter()
            .chain(crate::commands::HIDDEN_COMMANDS)
            .chain(crate::commands::open_gated_commands())
    };
    registry()
        .find(|command| command.name.trim_start_matches('/') == typed)
        .or_else(|| registry().collect::<Vec<_>>().into_iter().rev().find(|command| command.aliases.contains(&typed)))
        .map(|command| command.name.trim_start_matches('/'))
}

fn flag(name: &str, args: &str, fullscreen: bool) -> bool {
    let args = args.trim();
    match name {
        "artifacts" | "autocompact" | "brief" | "btw" | "bug" | "color" | "daemon" | "effort" | "exit" | "fast"
        | "feedback" | "focus" | "goal" | "hooks" | "import" | "loops" | "mcp" | "model" | "permissions" | "plugin"
        | "remote-control" | "rename" | "skill-doctor" | "skills" | "status" | "stop" | "tasks" | "usage"
        | "version" | "wellbeing" | "workflows" => true,
        "add-dir" | "advisor" | "config" => !args.is_empty() || fullscreen,
        "help" | "theme" => fullscreen,
        // The plugin's `/diff` registers no `immediate`; only the built-in
        // the plugin replaces was immediate in fullscreen.
        "diff" => fullscreen && !super::diff_pane::available(),
        "background" => args.is_empty(),
        "sandbox" => args.split(' ').next() != Some("install"),
        _ => false,
    }
}

pub(super) fn is_immediate(raw: &str, fullscreen: bool) -> bool {
    crate::skills::slash_parts(raw)
        .and_then(|(typed, args)| canonical(typed).map(|name| flag(name, args, fullscreen)))
        .unwrap_or(false)
}

const REPLY_IMMEDIATE: [&str; 4] = ["effort", "model", "rename", "usage"];

fn reply_names_immediate(text: &str) -> bool {
    text.starts_with('/')
        && crate::skills::slash_parts(text)
            .and_then(|(typed, _)| canonical(typed))
            .is_some_and(|name| REPLY_IMMEDIATE.contains(&name))
}

fn answer(item: &UiItem) -> Option<String> {
    match item {
        UiItem::CommandResult(text)
        | UiItem::DialogResult(text)
        | UiItem::ImportResult(text)
        | UiItem::MemoryResult(text)
        | UiItem::System(text)
        | UiItem::LocalCommand(text) => Some(text.clone()),
        UiItem::ConfigResult(lines) => Some(
            lines.iter().map(|line| line.parts.iter().map(|(text, _)| text.as_str()).collect::<String>()).collect::<Vec<_>>().join("\n"),
        ),
        UiItem::ModelResult(parts) => Some(parts.iter().map(|(text, _)| text.as_str()).collect()),
        _ => None,
    }
}

impl App {
    pub(super) fn runs_beside_turn(&self, raw: &str) -> bool {
        !self.rt.disable_slash_commands
            && (self.streaming || self.agent.is_some() || self.local_command_running() || !self.context_jobs.is_empty())
            && is_immediate(raw, self.fullscreen)
            && !crate::skills::slash_parts(raw).is_some_and(|(typed, _)| canonical(typed) == Some("background"))
    }

    pub(super) async fn run_beside_turn(&mut self, raw: &str, input: &InputState) {
        self.remember_input_state(input);
        let name = crate::skills::slash_parts(raw).and_then(|(typed, _)| canonical(typed)).unwrap_or_default().to_string();
        self.immediate = Some(Run { name, items: self.items.len(), context: self.context_pending.len(), reply: None });
        crate::session::hold_command_rows(true);
        self.handle_slash(raw).await;
        self.service_immediate();
    }

    pub(super) fn reply_runs_beside_turn(&self, text: &str) -> bool {
        !self.rt.disable_slash_commands
            && (self.streaming || self.agent.is_some())
            && self.immediate.is_none()
            && super::background::background_session()
            && crate::flags::on("tengu_humming_locket")
            && reply_names_immediate(text)
    }

    pub(super) async fn run_reply_beside_turn(&mut self, raw: &str) {
        let (name, args) = crate::skills::slash_parts(raw)
            .map(|(typed, args)| (canonical(typed).unwrap_or_default().to_string(), args.trim().to_string()))
            .unwrap_or_default();
        crate::skills::debug_log_line(&format!("tengu_immediate_command_executed commandName={name} fromKeybinding=false peerReply=true"));
        self.immediate = Some(Run { name, items: self.items.len(), context: self.context_pending.len(), reply: Some(args) });
        crate::session::hold_command_rows(true);
        self.handle_slash(raw).await;
        self.service_immediate();
    }

    pub(super) fn beside_turn(&self) -> bool {
        self.immediate.is_some()
    }

    pub(super) fn service_immediate(&mut self) {
        self.release_rows_after_turn();
        if self.immediate.is_none() || self.dialog_active() {
            return;
        }
        let Some(run) = self.immediate.take() else { return };
        crate::session::hold_command_rows(false);
        let answers = take_answers(&mut self.items, run.items, &mut self.active_assistant);
        match run.reply {
            Some(args) => {
                self.rows_after_turn.push(AfterTurn { name: run.name, args, answers });
                self.release_rows_after_turn();
            }
            None => {
                self.context_pending.keep_meta_since(run.context);
                let texts: Vec<String> = answers.iter().filter_map(answer).filter(|text| !text.is_empty()).collect();
                if !texts.is_empty() {
                    let note = Notification::text(format!("immediate-{}", run.name), texts.join("\n"), None, Priority::Immediate);
                    self.notifications.add(note, std::time::Instant::now());
                }
            }
        }
        self.repin();
    }

    fn release_rows_after_turn(&mut self) {
        if self.rows_after_turn.is_empty() || ((self.streaming || self.agent.is_some()) && holds_rows_for_turn_end()) {
            return;
        }
        for rows in std::mem::take(&mut self.rows_after_turn) {
            let stdout = rows.stdout();
            if !stdout.is_empty() {
                let error = match self.rt.session.lock() {
                    Ok(mut guard) => guard.as_mut().and_then(|session| session.record_interactive_local(&rows.name, &rows.args, &stdout).err().map(|error| error.to_string())),
                    Err(error) => Some(error.to_string()),
                };
                if let Some(error) = error {
                    self.push_notice(format!("Could not record /{} in the session transcript: {error}", rows.name));
                }
            }
            self.items.extend(rows.into_rows());
        }
        self.repin();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_follow_the_reference_table() {
        assert!(flag("goal", "", false));
        assert!(flag("mcp", "help", false));
        assert!(!flag("config", "", false));
        assert!(flag("config", "", true));
        assert!(flag("config", "theme", false));
        assert!(!flag("theme", "", false));
        assert!(flag("background", "", false));
        assert!(!flag("background", "task", false));
        assert!(!flag("sandbox", "install now", false));
        assert!(flag("sandbox", "", false));
        assert!(!flag("compact", "", false));
    }

    #[test]
    fn a_reply_runs_at_once_only_for_effort_model_rename_and_usage() {
        assert!(reply_names_immediate("/model sonnet"));
        assert!(reply_names_immediate("/effort high"));
        assert!(reply_names_immediate("/rename build fixer"));
        assert!(reply_names_immediate("/usage"));
        assert!(!reply_names_immediate("/stop"), "the agents view stops a job itself");
        assert!(!reply_names_immediate("/compact"));
        assert!(!reply_names_immediate("/status"), "immediate when typed, but not for a reply");
        assert!(!reply_names_immediate("model sonnet"));
    }

    #[test]
    fn a_replys_answer_leaves_the_turn_and_follows_it_under_the_command() {
        let mut items = vec![
            UiItem::User("fix the build".into()),
            UiItem::Notice("turn row".into()),
            UiItem::CommandResult("Set effort level to high".into()),
            UiItem::Notice("later turn row".into()),
        ];
        let mut active = Some(3);
        let answers = take_answers(&mut items, 1, &mut active);
        assert_eq!(items.len(), 3, "only the answer leaves the turn");
        assert!(matches!(&items[2], UiItem::Notice(text) if text == "later turn row"));
        assert_eq!(active, Some(2), "the streaming reply's index follows the removal");
        let rows = AfterTurn { name: "effort".into(), args: "high".into(), answers };
        assert_eq!(rows.stdout(), "Set effort level to high");
        let rows = rows.into_rows();
        assert!(matches!(&rows[0], UiItem::User(prompt) if *prompt == "/effort high"));
        assert!(matches!(&rows[1], UiItem::CommandResult(text) if text == "Set effort level to high"));
        let bare = AfterTurn { name: "usage".into(), args: String::new(), answers: Vec::new() };
        assert_eq!(bare.stdout(), "");
        assert!(matches!(&bare.into_rows()[..], [UiItem::User(prompt)] if *prompt == "/usage"));
    }
}
