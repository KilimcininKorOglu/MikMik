use serde_json::Value;

use super::{App, UiItem};
use crate::api::ContentBlock;
use crate::bridge::commands::{self, Dispatch};
use crate::bridge::repl::Author;

const RECAP_REFUSED: &str = "/recap only runs when you ask for it yourself in this session: from the terminal, the Claude app or claude.ai/code, or over Remote Control. A message relayed from Slack, Teams or a project thread, or sent by a scheduled task or another program, can't request it.";

const TWIN_TEXT: &[&str] = &[
    "model",
    "config",
    "usage",
    "context",
    "effort",
    "mcp",
    "skill-doctor",
    "list-agents",
    "autocompact",
    "reload-plugins",
    "focus",
    "advisor",
    "fast",
    "usage-credits",
    "extra-usage",
];

pub(super) struct Command {
    name: String,
    args: String,
    dispatch: Dispatch,
}

fn recap_refuses_relayed() -> bool {
    match crate::config::growthbook_feature("tengu_playful_hare") {
        None => true,
        Some(Value::Null | Value::Bool(false)) => false,
        Some(Value::Number(number)) => number.as_f64() != Some(0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(_) => true,
    }
}

impl App {
    fn rc_builtin_command(&self, typed: &str, args: &str) -> Option<Command> {
        let registry = || {
            crate::commands::SLASH_COMMANDS
                .iter()
                .chain(crate::commands::HIDDEN_COMMANDS)
                .chain(crate::commands::open_gated_commands())
        };
        let command = registry()
            .find(|command| command.name.trim_start_matches('/') == typed)
            .or_else(|| registry().collect::<Vec<_>>().into_iter().rev().find(|command| command.aliases.contains(&typed)))
            .filter(|command| command.name != "/remote-control" || crate::cloud::remote_control_command_enabled(self.rt.api.has_auth()))?;
        Some(Command {
            name: command.name.trim_start_matches('/').to_string(),
            args: args.to_string(),
            dispatch: commands::registry_dispatch(command),
        })
    }

    fn rc_custom_or_skill(&self, typed: &str) -> bool {
        crate::commands::find_custom(&self.custom_commands, typed).is_some()
            || crate::skills::discover(&self.cwd)
                .iter()
                .any(|skill| skill.path.is_some() && (skill.name == typed || skill.front_name.as_deref() == Some(typed)))
    }

    pub(super) fn rc_inbound_command(&mut self, raw: &str) -> Option<Command> {
        if self.rt.disable_slash_commands {
            return None;
        }
        let (typed, args) = crate::skills::slash_parts(raw)?;
        if typed.is_empty() {
            return None;
        }
        if let Some(command) = self.rc_builtin_command(typed, args) {
            return Some(command);
        }
        if matches!(typed, "usage-credits" | "extra-usage") && crate::usage_credits::enabled() {
            return Some(Command { name: typed.to_string(), args: args.to_string(), dispatch: commands::dispatch(typed, false) });
        }
        self.refresh_custom_commands();
        self.rc_custom_or_skill(typed).then(|| Command {
            name: typed.to_string(),
            args: args.to_string(),
            dispatch: commands::dispatch(typed, true),
        })
    }

    pub(super) async fn rc_run_inbound_command(&mut self, raw: &str, command: Command, author: Author, sent_uuid: Option<&str>) {
        let logged = super::rename_command_echo(raw).unwrap_or(raw).to_string();
        self.items.push(UiItem::User(super::Prompt::sent_now(logged.clone())));
        match command.dispatch {
            Dispatch::Refuse => self.rc_refuse(raw, &command.name, sent_uuid),
            Dispatch::Run if command.name == "recap" && author != Author::Human && recap_refuses_relayed() => {
                self.finish_recap_command(&command.args, RECAP_REFUSED.to_string(), false);
            }
            Dispatch::Run if command.name == "goal" => self.goal_twin(&command.args, sent_uuid),
            Dispatch::Run if command.name == "clear" => {
                let before = self.session_id.clone();
                self.handle_slash(raw).await;
                if matches!(self.items.last(), Some(UiItem::User(text)) if text.text == raw) {
                    self.items.pop();
                }
                let cleared = self.session_id != before;
                if cleared && !matches!(self.items.last(), Some(UiItem::User(text)) if text == &logged) {
                    self.items.push(UiItem::User(super::Prompt::sent_now(logged.clone())));
                }
                self.repin();
                if cleared {
                    self.rc_mirror_conversation_reset(sent_uuid);
                }
            }
            Dispatch::Run => {
                if !(TWIN_TEXT.contains(&command.name.as_str()) && self.rc_twin(&command.name, &command.args, sent_uuid).await) {
                    self.handle_slash(raw).await;
                }
            }
        }
    }

    fn rc_refuse(&mut self, raw: &str, name: &str, sent_uuid: Option<&str>) {
        let answer = commands::refusal(name);
        let error = match self.rt.session.lock() {
            Ok(mut guard) => guard
                .as_mut()
                .and_then(|session| session.record_refused_command(raw, sent_uuid, &answer).err().map(|error| error.to_string())),
            Err(error) => Some(error.to_string()),
        };
        if let Some(error) = error {
            self.push_notice(format!("Could not record /{name} in the session transcript: {error}"));
        }
        self.context_pending.push(ContentBlock::text(raw.to_string()));
        self.context_pending.push(ContentBlock::text(format!("<local-command-stdout>{answer}</local-command-stdout>\n")));
        self.items.push(UiItem::CommandResult(answer));
        self.hint_at = std::time::Instant::now();
        self.repin();
    }

    pub(super) async fn rc_twin(&mut self, name: &str, args: &str, sent_uuid: Option<&str>) -> bool {
        let mut switched = None;
        let text = if let Some(text) = self.twin_text(name, args).await {
            text
        } else if name == "reload-plugins" {
            crate::localcmd::reload_plugins_text(&self.cwd, args, false)
        } else if name == "model" {
            // The typed switch saves the pick as the new default; the twin
            // answers the same way and persists it.
            let value = args.trim();
            let resolved = if value.is_empty() || value == "default" {
                crate::agent::default_model()
            } else {
                crate::agent::family_default(value).unwrap_or_else(|| crate::agent::resolve_model_alias(value))
            };
            let shown = crate::prompt::model_display_name(&resolved);
            let saved = crate::config::transact_user_settings(|object| {
                let stored = (!value.is_empty()).then(|| Value::String(value.to_string()));
                crate::config::set_path_in(object, &["model"], stored);
                Ok(())
            });
            switched = Some(resolved);
            if saved.is_ok() {
                format!("Set model to `{shown}` and saved as your default for new sessions")
            } else {
                format!("Set model to `{shown}` for this session only")
            }
        } else {
            let is_default = self.model == crate::agent::default_model();
            match crate::localcmd::resolve_hooked(name, args, &self.model, is_default, &self.rt).await {
                Some(turn) => {
                    switched = turn.model;
                    turn.text
                }
                None => return false,
            }
        };
        match name {
            "model" => if let Some(resolved) = switched {
                let previous = std::mem::replace(&mut self.model, resolved.clone());
                self.model_display_id = resolved.clone();
                self.model_choice = (args.trim() != "default").then(|| args.to_string());
                *self.rt.model.lock().unwrap() = resolved.clone();
                crate::tools::retarget(&mut self.tools, &self.rt, &previous, &resolved);
            }
            "effort" if !args.is_empty() => self.effort = Some(args.to_string()),
            "config" => self.reload_panel_config(),
            _ => {}
        }
        let note = crate::localcmd::display_only_note(name, &self.tools);
        let error = match self.rt.session.lock() {
            Ok(mut guard) => guard
                .as_mut()
                .and_then(|session| session.record_interactive_twin(name, args, &text, sent_uuid, note).err().map(|error| error.to_string())),
            Err(error) => Some(error.to_string()),
        };
        if let Some(error) = error {
            self.push_notice(format!("Could not record /{name} in the session transcript: {error}"));
        }
        self.context_pending.push(ContentBlock::text(format!(
            "<command-name>/{name}</command-name>\n            <command-message>{name}</command-message>\n            <command-args>{args}</command-args>"
        )));
        if let Some(note) = note {
            self.context_pending.push(ContentBlock::text(note));
        } else {
            self.context_pending.push(ContentBlock::text(format!("<local-command-stdout>{text}</local-command-stdout>\n")));
        }
        self.items.push(UiItem::CommandResult(text));
        self.hint_at = std::time::Instant::now();
        self.repin();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recap_refusal_is_the_reference_text() {
        assert!(RECAP_REFUSED.contains("or sent by a scheduled task or another program, can't request it."));
        assert!(!RECAP_REFUSED.contains("routine"));
    }

    #[test]
    fn twins_answer_only_for_safe_commands() {
        for name in TWIN_TEXT {
            assert_eq!(commands::dispatch(name, false), Dispatch::Run, "{name}");
        }
    }
}
