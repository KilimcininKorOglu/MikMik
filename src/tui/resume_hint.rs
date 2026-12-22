use std::sync::LazyLock;

use clap::{ArgAction, CommandFactory};

const DROPPED: &[&str] = &[
    "resume", "continue", "from-pr", "fork-session", "session-id", "name", "teleport", "cloud", "remote", "desktop",
    "environment", "pool", "project", "ref", "on-branch", "correlation-id", "metadata", "forward-home-settings",
    "resume-session-at", "resume-drops-turn", "reply-on-resume", "rewind-files", "worktree", "tmux", "background",
    "routine", "file", "init", "init-only", "maintenance", "prefill", "prefill-b64", "deep-link-origin",
    "deep-link-repo", "deep-link-last-fetch", "deep-link-cwd-b64", "watch-artifact", "watch-artifact-no-autoreact",
];

const INTERNAL: &[&str] = &[
    "agent-id", "agent-name", "team-name", "agent-color", "agent-type", "parent-session-id", "lead-verify-key",
    "plan-mode-required", "inherit-permission-mode", "launch-model-request", "agents-view-if-allowed", "attach-serve",
    "session-began-as-copy", "messaging-socket-path", "project-config-root", "instruction-dirs",
    "hold-repository-while-parked", "tree-ready-file",
];

fn word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn launcher_name(text: &str) -> bool {
    let mut chars = text.chars();
    chars.next().is_some_and(word) && chars.all(|c| word(c) || c == '-')
}

fn plain_flag(text: &str) -> bool {
    text.strip_prefix('-').is_some_and(|rest| rest.chars().all(|c| word(c) || "/:@=+-".contains(c)))
}

fn plain_value(text: &str) -> bool {
    let mut chars = text.chars();
    chars.next().is_some_and(|c| word(c) || "./:+".contains(c)) && chars.all(|c| word(c) || "./:@=+-".contains(c))
}

fn device_path(text: &str) -> bool {
    ["/dev/", "/proc/"].iter().any(|root| text.starts_with(root) || text.contains(&format!("={root}")))
}

fn is_option(text: &str) -> bool {
    text.len() > 1 && text.starts_with('-')
}

struct Opt {
    names: Vec<String>,
    required: bool,
    optional: bool,
    variadic: bool,
}

fn lookup(command: &clap::Command, token: &str) -> Option<Opt> {
    let arg = command.get_arguments().filter(|arg| !arg.is_positional()).find(|arg| match token.strip_prefix("--") {
        Some(long) => arg.get_long() == Some(long) || arg.get_all_aliases().is_some_and(|aliases| aliases.contains(&long)),
        None => {
            let mut chars = token.chars().skip(1);
            match (chars.next(), chars.next()) {
                (Some(short), None) => {
                    arg.get_short() == Some(short) || arg.get_all_short_aliases().is_some_and(|aliases| aliases.contains(&short))
                }
                _ => false,
            }
        }
    })?;
    let mut names: Vec<String> = arg.get_long().into_iter().map(str::to_string).collect();
    names.extend(arg.get_all_aliases().unwrap_or_default().into_iter().map(str::to_string));
    let spellings: Vec<String> =
        names.iter().map(|name| format!("--{name}")).chain(arg.get_short().map(|short| format!("-{short}"))).collect();
    let listed = |table: &[&str]| spellings.iter().any(|spelling| table.contains(&spelling.as_str()));
    let (required, optional, variadic) = if listed(crate::PRESCAN_OPTIONAL_VALUE_OPTIONS) {
        (false, true, false)
    } else if listed(crate::PRESCAN_VALUE_OPTIONS) {
        (true, false, listed(crate::PRESCAN_VARIADIC_OPTIONS))
    } else {
        let range = arg.get_num_args();
        let takes = range.map_or_else(|| matches!(arg.get_action(), ArgAction::Set | ArgAction::Append), |range| range.takes_values());
        let min = range.map_or(1, |range| range.min_values());
        let max = range.map_or(1, |range| range.max_values());
        (takes && min > 0, takes && min == 0, takes && max > 1)
    };
    Some(Opt { names, required, optional, variadic })
}

pub(crate) fn repeatable(command: &clap::Command, args: &[String]) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut t = 0;
    while t < args.len() {
        let n = args[t].clone();
        t += 1;
        if n == "--" {
            break;
        }
        if !is_option(&n) {
            continue;
        }
        let mut values: Vec<String> = Vec::new();
        let option = match lookup(command, &n) {
            Some(option) => {
                if option.required {
                    let Some(value) = args.get(t) else {
                        return String::new();
                    };
                    values.push(value.clone());
                    t += 1;
                } else if option.optional && t < args.len() && !is_option(&args[t]) {
                    values.push(args[t].clone());
                    t += 1;
                }
                if option.variadic {
                    while t < args.len() && !is_option(&args[t]) {
                        values.push(args[t].clone());
                        t += 1;
                    }
                }
                option
            }
            None => {
                let at = if n.starts_with("--") { n.find('=').filter(|at| *at > 2) } else { None };
                match at.and_then(|at| lookup(command, &n[..at])) {
                    Some(option) if option.required || option.optional => option,
                    _ => return String::new(),
                }
            }
        };
        let named = |set: &[&str]| option.names.iter().any(|name| set.contains(&name.as_str()));
        if named(INTERNAL) {
            return String::new();
        }
        if named(DROPPED) {
            continue;
        }
        if !plain_flag(&n) || !values.iter().all(|value| plain_value(value)) || std::iter::once(&n).chain(&values).any(|text| device_path(text)) {
            return String::new();
        }
        if crate::startup_guards::tool_list_swallows(&n, &values) {
            out.extend(values.into_iter().flat_map(|value| [n.clone(), value]));
        } else {
            out.push(n);
            out.extend(values);
        }
    }
    out.join(" ")
}

static LAUNCH_FLAGS: LazyLock<String> = LazyLock::new(|| {
    let mut command = crate::Cli::command();
    command.build();
    match crate::env_registry::env_raw("CLAUDE_CODE_RELAUNCH_RESUME_HINT_FLAGS") {
        Some(handed) => {
            let args: Vec<String> = handed.split(' ').map(str::to_string).collect();
            if repeatable(&command, &args) == handed { handed } else { String::new() }
        }
        None => repeatable(&command, &crate::argv::args().skip(1).collect::<Vec<_>>()),
    }
});

pub(crate) fn launch_flags() -> &'static str {
    &LAUNCH_FLAGS
}

const WORKTREE_ADVICE: [&str; 3] = [
    "This session ran in a worktree",
    "In its folder, run the command below to resume in it",
    "To find that folder, try git worktree list",
];

pub(super) struct Worktree<'a> {
    pub name: &'a str,
    pub record_cleared: bool,
}

pub(super) fn invoked_program_from(arg0: Option<&str>) -> String {
    let Some(raw) = arg0.filter(|s| !s.trim().is_empty()) else {
        return "claude".to_string();
    };
    let name = std::path::Path::new(raw)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(raw);
    let stem = name.strip_suffix(".exe").or_else(|| name.strip_suffix(".EXE")).unwrap_or(name);
    if stem.eq_ignore_ascii_case("mikmik") {
        return "mikmik".to_string();
    }
    if stem.eq_ignore_ascii_case("claude") {
        return "claude".to_string();
    }
    if launcher_name(stem) && !stem.starts_with("claude-") {
        return stem.to_string();
    }
    "claude".to_string()
}

pub(super) fn invoked_program() -> String {
    invoked_program_from(crate::argv::args().next().as_deref())
}

pub(super) fn command(
    session_id: &str,
    worktree: Option<Worktree<'_>>,
    columns: Option<usize>,
    env_assignment: Option<&str>,
    launch_flags: &str,
    launcher: Option<&str>,
) -> (Vec<&'static str>, String) {
    command_with_program("claude", session_id, worktree, columns, env_assignment, launch_flags, launcher)
}

pub(super) fn command_with_program(
    program_name: &str,
    session_id: &str,
    worktree: Option<Worktree<'_>>,
    columns: Option<usize>,
    env_assignment: Option<&str>,
    launch_flags: &str,
    launcher: Option<&str>,
) -> (Vec<&'static str>, String) {
    let base = if launcher_name(program_name) { program_name } else { "claude" };
    let program = env_assignment.map_or_else(|| base.to_string(), |assignment| format!("{assignment} {base}"));
    let id = format!(" {session_id}");
    if let Some(launcher) = launcher.filter(|launcher| launcher_name(launcher)) {
        return (Vec::new(), format!("{launcher} --resume{id}"));
    }
    let columns = columns.filter(|columns| (1..=8192).contains(columns));
    let fits = |text: &str| columns.is_some_and(|columns| bun_width::width(text) <= columns);
    let with_flags = !launch_flags.is_empty()
        && (!launch_flags.contains(['/', '.']) || fits(&format!("{program} {launch_flags} --resume{id}")));
    let lead = if with_flags { format!("{program} {launch_flags}") } else { program };
    let Some(Worktree { name, record_cleared }) = worktree else {
        return (Vec::new(), format!("{lead} --resume{id}"));
    };
    let printable = !name.starts_with('-') && crate::tools::worktree::name_error(name).is_none();
    if printable {
        let long = format!("{lead} --worktree \"{name}\" --resume{id}");
        let short = format!("{lead} -w \"{name}\" -r{id}");
        if let Some(command) = [long, short].into_iter().find(|command| fits(command)) {
            return (Vec::new(), command);
        }
    }
    let advice = if record_cleared { WORKTREE_ADVICE.to_vec() } else { Vec::new() };
    (advice, format!("{lead} --resume{id}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flags(args: &[&str]) -> String {
        let mut command = crate::Cli::command();
        command.build();
        repeatable(&command, &args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn repeats_plain_launch_flags() {
        assert_eq!(flags(&["--chrome", "--debug", "fix", "the", "bug"]), "--chrome --debug fix");
        assert_eq!(flags(&["--chrome", "--debug"]), "--chrome --debug");
    }

    #[test]
    fn drops_resume_options_and_refuses_internal_ones() {
        assert_eq!(flags(&["--model", "haiku", "--continue"]), "--model haiku");
        assert_eq!(flags(&["--model", "haiku", "--agent-id", "x"]), "");
        assert_eq!(flags(&["--append-system-prompt", "be brief"]), "");
    }

    #[test]
    fn path_flags_need_room() {
        let (_, narrow) = command("abc", None, Some(20), None, "--add-dir /tmp/x", None);
        assert_eq!(narrow, "claude --resume abc");
        let (_, wide) = command("abc", None, Some(80), None, "--add-dir /tmp/x", None);
        assert_eq!(wide, "claude --add-dir /tmp/x --resume abc");
        let (_, launcher) = command("abc", None, Some(80), Some("A=1"), "--chrome", Some("myclaude"));
        assert_eq!(launcher, "myclaude --resume abc");
    }

    #[test]
    fn invoked_program_follows_launch_alias() {
        assert_eq!(invoked_program_from(Some("mikmik")), "mikmik");
        assert_eq!(invoked_program_from(Some("/Users/alice/.local/bin/mikmik")), "mikmik");
        assert_eq!(invoked_program_from(Some("claude")), "claude");
        assert_eq!(invoked_program_from(Some("/usr/local/bin/claude")), "claude");
        assert_eq!(invoked_program_from(Some("target/release/deps/claude-a1b2c3d4")), "claude");
        let (_, mikmik_cmd) = command_with_program("mikmik", "abc", None, Some(80), None, "--chrome", None);
        assert_eq!(mikmik_cmd, "mikmik --chrome --resume abc");
    }
}
