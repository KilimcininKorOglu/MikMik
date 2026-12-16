use std::path::Path;

use crate::commands::{CommandGroup, SlashCommand};

const QUIT_WORDS: [&str; 6] = ["exit", "quit", ":q", ":q!", ":wq", ":wq!"];

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Slash {
    Quit,
    Logout,
    Heapdump,
    Login,
    Setting,
    Resume(String),
    Unavailable(String),
}

fn builtin(name: &str) -> Option<(&'static SlashCommand, bool)> {
    let hidden = crate::commands::hidden_commands();
    let registry = || {
        crate::commands::SLASH_COMMANDS.iter()
            .chain(crate::commands::open_gated_commands())
            .chain(hidden.iter().copied())
    };
    registry()
        .find(|command| command.name.trim_start_matches('/') == name)
        .or_else(|| registry().find(|command| command.aliases.contains(&name)))
        .filter(|command| crate::commands::command_is_enabled(command.name))
        .map(|command| (command, hidden.iter().any(|row| std::ptr::eq(*row, command))))
}

fn prompt_named(name: &str, cwd: &Path) -> bool {
    crate::commands::dispatchable_commands(cwd).iter().any(|command| command.name.trim_start_matches('/') == name)
        || crate::commands::load_custom_skills(cwd).iter().any(|skill| skill.name == name)
}

fn unavailable(name: &str) -> String {
    if name == "config"
        && crate::config::read_global_root().get("defaultToAgentsView") == Some(&serde_json::Value::Bool(true))
    {
        "Run /config in a session. /config defaultToAgentsView=false stops opening here".to_string()
    } else {
        format!("/{name} isn't available in agent view. Open a session and run it there")
    }
}

pub(super) fn typed(query: &str, cwd: &Path, suggested: Option<&str>) -> Option<Slash> {
    let lowered = query.trim().to_lowercase();
    if QUIT_WORDS.contains(&lowered.as_str()) {
        return Some(Slash::Quit);
    }
    let body = lowered.strip_prefix('/')?;
    let (name, rest) = body.split_once(char::is_whitespace).unwrap_or((body, ""));
    // /stop is registered only inside a background session, never in the launcher.
    if name == "stop" {
        return Some(Slash::Unavailable(unavailable(name)));
    }
    let (command, hidden) = builtin(name)?;
    let canonical = command.name.trim_start_matches('/');
    match canonical {
        "exit" => return Some(Slash::Quit),
        "logout" => return Some(Slash::Logout),
        "heapdump" => return Some(Slash::Heapdump),
        "login" => return Some(Slash::Login),
        "model" => return None,
        _ => {}
    }
    if command.group != CommandGroup::Builtin
        || prompt_named(name, cwd)
        || suggested.is_some_and(|suggested| suggested != canonical && !hidden)
    {
        return None;
    }
    match canonical {
        "effort" | "fast" => Some(Slash::Setting),
        // A bare `/resume` opens the view's past-session picker, unless the
        // view is scoped by `--cwd` or in safe mode: then it is refused.
        "resume" if rest.trim().is_empty() => Some(Slash::Resume(unavailable(canonical))),
        _ => Some(Slash::Unavailable(unavailable(canonical))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_never_dispatches_a_new_session() {
        let cwd = Path::new("/nonexistent-agents-view-test");
        for query in ["/stop", " /STOP ", "/stop now"] {
            assert!(matches!(typed(query, cwd, None), Some(Slash::Unavailable(_))));
        }
        assert_eq!(typed("/stopwatch", cwd, None), None);
    }

    #[test]
    fn quit_words_and_session_commands() {
        let cwd = Path::new("/nonexistent-agents-view-test");
        assert_eq!(typed("  :WQ ", cwd, None), Some(Slash::Quit));
        assert_eq!(typed("/quit", cwd, None), Some(Slash::Quit));
        assert_eq!(typed("/logout", cwd, None), Some(Slash::Logout));
        assert_eq!(typed("/LOGIN", cwd, None), Some(Slash::Login));
        assert_eq!(typed("/EFFORT high", cwd, Some("effort")), Some(Slash::Setting));
        assert_eq!(
            typed("/clear now", cwd, None),
            Some(Slash::Unavailable("/clear isn't available in agent view. Open a session and run it there".into()))
        );
        assert_eq!(
            typed("/new", cwd, None),
            Some(Slash::Unavailable("/clear isn't available in agent view. Open a session and run it there".into()))
        );
        assert_eq!(typed("/new", cwd, Some("news")), None);
        assert_eq!(
            typed("/resume", cwd, None),
            Some(Slash::Resume("/resume isn't available in agent view. Open a session and run it there".into()))
        );
        assert_eq!(
            typed("/continue abc", cwd, None),
            Some(Slash::Unavailable("/resume isn't available in agent view. Open a session and run it there".into()))
        );
        assert_eq!(typed("/init", cwd, None), None);
        assert_eq!(typed("/no-such-command", cwd, None), None);
        assert_eq!(typed("exit the loop early", cwd, None), None);
    }
}
