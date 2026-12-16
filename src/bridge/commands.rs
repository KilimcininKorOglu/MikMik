use crate::commands::{CommandGroup, SlashCommand};

pub const BRIDGE_SAFE_COMMANDS: &[&str] = &[
    "auto-mode-setup",
    "compact",
    "autocompact",
    "clear",
    "usage",
    "context",
    "config",
    "output-style",
    "goal",
    "exit",
    "stop",
    "version",
    "usage-credits",
    "extra-usage",
    "rename",
    "color",
    "fast",
    "focus",
    "effort",
    "advisor",
    "model",
    "mcp",
    "skill-doctor",
    "recap",
    "list-agents",
    "reload-plugins",
    "reload-skills",
];

const BRIDGE_INVOCATION_DISABLED: &[&str] = &["claude-api"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dispatch {
    Run,
    Refuse,
}

pub fn registry_dispatch(command: &SlashCommand) -> Dispatch {
    dispatch(command.name.trim_start_matches('/'), command.group == CommandGroup::Skill)
}

pub fn dispatch(name: &str, prompt: bool) -> Dispatch {
    let runs = if prompt {
        !BRIDGE_INVOCATION_DISABLED.contains(&name)
    } else {
        BRIDGE_SAFE_COMMANDS.contains(&name)
    };
    if runs { Dispatch::Run } else { Dispatch::Refuse }
}

pub fn advertised(name: &str) -> bool {
    let builtin = crate::commands::SLASH_COMMANDS
        .iter()
        .chain(crate::commands::hidden_commands())
        .chain(crate::commands::open_gated_commands())
        .find(|command| command.name.trim_start_matches('/') == name);
    match builtin {
        Some(command) => registry_dispatch(command) == Dispatch::Run,
        None => dispatch(name, true) == Dispatch::Run,
    }
}

pub fn refusal(name: &str) -> String {
    format!("/{name} isn't available over Remote Control.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_ins_run_only_from_the_safe_set() {
        assert_eq!(dispatch("model", false), Dispatch::Run);
        assert_eq!(dispatch("recap", false), Dispatch::Run);
        assert_eq!(dispatch("permissions", false), Dispatch::Refuse);
        assert_eq!(dispatch("restart", false), Dispatch::Refuse);
        assert_eq!(dispatch("diff", false), Dispatch::Refuse);
    }

    #[test]
    fn prompt_commands_run_unless_they_opt_out() {
        assert_eq!(dispatch("init", true), Dispatch::Run);
        assert_eq!(dispatch("my-skill", true), Dispatch::Run);
        assert_eq!(dispatch("claude-api", true), Dispatch::Refuse);
    }

    #[test]
    fn the_listing_drops_what_cannot_run() {
        assert!(advertised("model"));
        assert!(advertised("statusline"));
        assert!(advertised("artifact-capabilities"));
        assert!(!advertised("diff"));
        assert!(!advertised("help"));
        assert!(!advertised("claude-api"));
    }

    #[test]
    fn refusal_names_the_command() {
        assert_eq!(refusal("permissions"), "/permissions isn't available over Remote Control.");
    }
}
