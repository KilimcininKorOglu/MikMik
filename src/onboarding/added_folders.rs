use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use super::{plain, wrap};

const LEFT_OUT_ENV: &str = "CLAUDE_CODE_RELAUNCH_FOLDERS_LEFT_OUT";

const SHORT_ROWS: u16 = 30;

pub(super) const ARM_AFTER: std::time::Duration = std::time::Duration::from_millis(500);

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Folder {
    pub path: PathBuf,
    pub repository: Option<PathBuf>,
}

struct Launch {
    values: Vec<String>,
    cwd: PathBuf,
    cannot_leave_out: bool,
}

static LAUNCH: OnceLock<Launch> = OnceLock::new();

fn names_stream(arg: &str) -> bool {
    ["/dev/", "/proc/"].iter().any(|prefix| arg.starts_with(prefix) || arg.contains(&format!("={prefix}")))
}

fn split_add_dir(argv: &[String], leave: &[String]) -> (Vec<String>, Vec<String>) {
    let (mut args, mut given) = (Vec::new(), Vec::new());
    let mut index = 0;
    while index < argv.len() {
        let arg = &argv[index];
        index += 1;
        let values: Vec<String> = if let Some(value) = arg.strip_prefix("--add-dir=") {
            vec![value.to_string()]
        } else if arg == "--add-dir" {
            let start = index;
            while index < argv.len() && !argv[index].starts_with('-') {
                index += 1;
            }
            argv[start..index].to_vec()
        } else {
            args.push(arg.clone());
            continue;
        };
        args.extend(values.iter().filter(|value| !leave.contains(value)).map(|value| format!("--add-dir={value}")));
        given.extend(values);
    }
    (args, given)
}

pub(crate) fn set_launch(values: Vec<String>, cwd: PathBuf, prompt_given: bool) {
    let argv: Vec<String> = crate::argv::args().skip(1).collect();
    let set = |name: &str| crate::env_registry::process_env(name).is_some_and(|value| !value.trim().is_empty());
    let cannot_leave_out = prompt_given
        || !std::io::IsTerminal::is_terminal(&std::io::stdin())
        || split_add_dir(&argv, &[]).1 != values
        || argv.iter().any(|arg| names_stream(arg))
        || [
            "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
            "CLAUDE_CODE_GATEWAY_TOKEN_FILE_DESCRIPTOR",
            "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
            "CLAUDE_CODE_WEBSOCKET_AUTH_FILE_DESCRIPTOR",
            "CCR_AGENT_PROXY_TOKEN_FILE_DESCRIPTOR",
            "CLAUDE_BG_AUTH_SNAPSHOT_PATH",
        ]
        .iter()
        .any(|name| set(name))
        || crate::env_registry::env_bool("CLAUDE_CODE_REMOTE")
        || crate::worktree_launch::launch_dir().is_some()
        || crate::env_registry::env_raw("CLAUDE_CODE_RELAUNCH_RESUME_HINT_FLAGS").is_some()
        || left_out().is_some();
    let _ = LAUNCH.set(Launch { values, cwd, cannot_leave_out });
}

pub(crate) fn left_out() -> Option<String> {
    static LEFT_OUT: std::sync::LazyLock<Option<String>> = std::sync::LazyLock::new(|| crate::env_registry::env_raw(LEFT_OUT_ENV));
    LEFT_OUT.clone()
}

pub(crate) fn left_out_notice() -> Option<String> {
    left_out().map(|folders| format!("Started without --add-dir {folders}"))
}

pub(crate) const LEFT_OUT_HINT: &str = "use /add-dir to add a directory";

fn no_means_exit(onboarding_shown: bool) -> bool {
    onboarding_shown
        || LAUNCH.get().is_none_or(|launch| launch.cannot_leave_out)
        || !crate::flags::on("tengu_curious_valley")
        || crate::main_agent::current().is_some()
}

fn expand_home(value: &str) -> PathBuf {
    match (value.strip_prefix('~'), crate::platform::home_dir()) {
        (Some(""), Some(home)) => home,
        (Some(rest), Some(home)) if rest.starts_with('/') => home.join(&rest[1..]),
        _ => PathBuf::from(value),
    }
}

fn holds(outer: &Path, inner: &Path) -> bool {
    let resolve = |path: &Path| crate::platform::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    resolve(inner).starts_with(resolve(outer))
}

fn untrusted_folder(path: &Path, session_cwd: &Path) -> Option<Folder> {
    if crate::env_registry::env_bool("CLAUDE_CODE_SANDBOXED") || !crate::flags::on("bot_protected_tengu_slate_orchard") {
        return None;
    }
    let real = crate::platform::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let home = crate::platform::home_dir();
    if crate::config::persisted_project_trust(&real)
        || home.as_deref().is_some_and(|home| holds(home, &real) && holds(&real, home) && crate::config::project_trusted(&real))
    {
        return None;
    }
    let repository = crate::config::repository_folder(&real);
    let inside_session = !home.as_deref().is_some_and(|home| holds(session_cwd, home))
        && holds(session_cwd, &real)
        && repository.as_deref().is_none_or(|root| holds(root, session_cwd));
    if inside_session {
        return None;
    }
    Some(Folder { repository: repository.filter(|root| *root != real), path: real })
}

fn folders_for_flag(value: &str, cwd: &Path, session_cwd: &Path) -> Vec<Folder> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    for path in [cwd.join(expand_home(value)), cwd.join(value)] {
        let path = crate::config::normalize_lexically(&path);
        if !candidates.contains(&path) {
            candidates.push(path);
        }
    }
    candidates.iter().filter(|path| path.is_dir()).filter_map(|path| untrusted_folder(path, session_cwd)).collect()
}

fn queue() -> Vec<(String, Folder)> {
    let Some(launch) = LAUNCH.get() else { return Vec::new() };
    if crate::demo_mode::claubbit() {
        return Vec::new();
    }
    let session_cwd = std::env::current_dir().unwrap_or_else(|_| launch.cwd.clone());
    let mut seen: Vec<&String> = Vec::new();
    let mut out = Vec::new();
    for value in &launch.values {
        if seen.contains(&value) {
            continue;
        }
        seen.push(value);
        for folder in folders_for_flag(value, &launch.cwd, &session_cwd).into_iter().take(2) {
            out.push((value.clone(), folder));
        }
    }
    out
}

pub(crate) fn bg_refusal(values: &[String], cwd: &Path) -> Option<String> {
    let folder = values.iter().flat_map(|value| folders_for_flag(value, cwd, cwd)).next()?;
    let named = match &folder.repository {
        None => folder.path.display().to_string(),
        Some(root) => format!("{} (part of the repository at {})", folder.path.display(), root.display()),
    };
    Some(format!(
        "Added folder not trusted: {named}. Leave out its --add-dir or, if you trust it and everything in its repository or below it, start `claude` there once and accept the trust prompt."
    ))
}

fn exit_message(declined: &[String]) -> String {
    let flags: Vec<String> = declined.iter().map(|value| format!("--add-dir {value}")).collect();
    format!(
        "To go on, start again with the same flags but without {}. Add --resume to pick up an earlier conversation.",
        flags.join(" and ")
    )
}

pub(crate) struct StartWithout {
    pub args: Vec<String>,
    pub left_out: String,
    pub note: String,
    pub failed_line: String,
}

impl StartWithout {
    pub const ENV: &'static str = LEFT_OUT_ENV;
}

static START_WITHOUT: std::sync::Mutex<Option<StartWithout>> = std::sync::Mutex::new(None);

fn plan_start_without(declined: &[String]) {
    let argv: Vec<String> = crate::argv::args().skip(1).collect();
    let left_out = declined.join(", ");
    *START_WITHOUT.lock().unwrap_or_else(|error| error.into_inner()) = Some(StartWithout {
        args: split_add_dir(&argv, declined).0,
        note: format!("Starting without {left_out}\u{2026}\n\n"),
        left_out,
        failed_line: format!("Couldn't restart Claude Code. {}", exit_message(declined)),
    });
}

pub(crate) fn take_start_without() -> Option<StartWithout> {
    START_WITHOUT.lock().unwrap_or_else(|error| error.into_inner()).take()
}

pub(super) enum Answer {
    Next,
    Exit,
}

#[derive(Default)]
pub(super) struct Prompts {
    queue: Option<Vec<(String, Folder)>>,
    at: usize,
    pub choice: usize,
    accepted: Vec<PathBuf>,
    declined: Vec<String>,
    shown_at: Option<std::time::Instant>,
    pub leave_out: bool,
    pub exit_line: Option<String>,
}

impl Prompts {
    pub(super) fn due() -> bool {
        !queue().is_empty()
    }

    pub(super) fn next(&mut self, onboarding_shown: bool) -> bool {
        let queue = self.queue.get_or_insert_with(queue);
        while let Some((value, folder)) = queue.get(self.at) {
            if self.accepted.contains(&folder.path) || self.declined.contains(value) {
                self.at += 1;
                continue;
            }
            self.choice = 0;
            self.shown_at = Some(std::time::Instant::now());
            self.leave_out = !no_means_exit(onboarding_shown);
            return true;
        }
        false
    }

    pub(super) fn current(&self) -> Option<&Folder> {
        self.queue.as_ref()?.get(self.at).map(|(_, folder)| folder)
    }

    pub(super) fn armed(&self) -> bool {
        self.shown_at.is_some_and(|at| at.elapsed() >= ARM_AFTER)
    }

    pub(super) fn answer(&mut self, yes: bool, picked_row: bool) -> Answer {
        let Some((value, folder)) = self.queue.as_ref().and_then(|queue| queue.get(self.at)).cloned() else { return Answer::Next };
        if yes {
            self.accepted.push(folder.path);
        } else if self.leave_out && picked_row {
            self.declined.push(value);
        } else {
            let mut declined = self.declined.clone();
            declined.push(value);
            self.exit_line = Some(exit_message(&declined));
            return Answer::Exit;
        }
        self.at += 1;
        Answer::Next
    }

    pub(super) fn start_without(&self) -> bool {
        if self.declined.is_empty() {
            return false;
        }
        plan_start_without(&self.declined);
        true
    }
}

pub(super) struct Screen<'a> {
    pub folder: &'a Folder,
    pub leave_out: bool,
    pub choice: usize,
    pub notice: Option<&'a str>,
    pub width: u16,
    pub height: u16,
    pub accent: Color,
    pub selected: Color,
    pub hint: Color,
    pub hint_mod: Modifier,
}

impl Screen<'_> {
    pub(super) fn labels(&self) -> [&'static str; 2] {
        [if self.leave_out { "No, start without it" } else { "No, exit" }, "Yes, add it"]
    }

    pub(super) fn lines(&self) -> Vec<Line<'static>> {
        let short = self.height < SHORT_ROWS;
        let mut lines = self.build(short);
        if lines.len().saturating_sub(1) > self.height as usize {
            lines.push(Line::from(vec![Span::styled(
                format!(" Adding: {}", self.folder.path.display()),
                Style::default().add_modifier(Modifier::BOLD),
            )]));
        }
        lines
    }

    fn build(&self, short: bool) -> Vec<Line<'static>> {
        let accent = Style::default().fg(self.accent);
        let dim = Style::default().fg(self.hint).add_modifier(self.hint_mod);
        let text_width = (self.width as usize).saturating_sub(2).max(1);
        let rows = |text: &str, strong: Option<&str>| -> Vec<Line<'static>> { styled_rows(text, strong, text_width) };

        let path = self.folder.path.display().to_string();
        let mut blocks: Vec<Vec<Line<'static>>> = vec![styled_rows(&path, Some(&path), text_width)];
        if let Some(root) = &self.folder.repository {
            let root = root.display().to_string();
            blocks.push(rows(
                &format!(
                    "This directory is part of the repository at {root}. Trusting it trusts that whole repository, including its other worktrees and subdirectories."
                ),
                Some(&root),
            ));
        }
        let mut sentence = String::from(
            "Claude Code'll be able to read, edit, and execute files here. Its skills, commands, and agents load and can run commands, and so can the git settings of its repository. Your answer holds for this session.",
        );
        if !short {
            sentence.push_str(" Starting Claude Code in this directory and trusting it there lasts, and covers its whole repository or everything below it.");
        }
        let mut body = rows("This session hasn't worked here before. Is this a directory you created or one you trust?", None);
        body.extend(rows(&sentence, None));
        blocks.push(body);
        blocks.push(vec![Line::from(vec![Span::raw(" "), Span::styled("Security guide", dim.underline_color(Color::Indexed(1)))])]);
        let mut choices = Vec::new();
        for (index, label) in self.labels().iter().enumerate() {
            if index == self.choice {
                choices.push(Line::from(vec![
                    Span::raw(" "),
                    Span::styled("\u{276F}", Style::default().fg(self.selected)),
                    Span::raw(" "),
                    Span::styled((*label).to_string(), Style::default().fg(self.selected)),
                ]));
            } else {
                choices.push(plain(format!("   {label}")));
            }
        }
        blocks.push(choices);
        let footer = match self.notice {
            Some(key) => format!("Press {key} again to exit"),
            None => "enter to confirm \u{00B7} esc to exit".to_string(),
        };
        blocks.push(vec![Line::from(vec![Span::raw(" "), Span::styled(footer, dim)])]);

        let mut lines: Vec<Line<'static>> = vec![
            plain(""),
            Line::from(Span::styled("\u{2500}".repeat(self.width as usize), accent)),
            Line::from(vec![Span::raw(" "), Span::styled("Adding a new directory:", accent.add_modifier(Modifier::BOLD))]),
        ];
        for block in blocks {
            if !short {
                lines.push(plain(""));
            }
            lines.extend(block);
        }
        lines.push(plain(""));
        lines
    }
}

fn styled_rows(text: &str, strong: Option<&str>, width: usize) -> Vec<Line<'static>> {
    let bold = strong.and_then(|part| text.find(part).map(|at| (at, at + part.len())));
    let mut offset = 0;
    let mut out = Vec::new();
    for row in wrap(text, width) {
        let start = text[offset..].find(&row).map_or(offset, |at| offset + at);
        let end = start + row.len();
        offset = end;
        let mut spans = vec![Span::raw(" ")];
        match bold.filter(|(from, to)| *from < end && *to > start) {
            Some((from, to)) => {
                let (from, to) = (from.max(start), to.min(end));
                if from > start {
                    spans.push(Span::raw(text[start..from].to_string()));
                }
                spans.push(Span::styled(text[from..to].to_string(), Style::default().add_modifier(Modifier::BOLD)));
                if to < end {
                    spans.push(Span::raw(text[to..end].to_string()));
                }
            }
            None => spans.push(Span::raw(row)),
        }
        out.push(Line::from(spans));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    #[test]
    fn a_declined_value_leaves_its_group_and_the_rest_stay() {
        let argv = strings(&["--model", "haiku", "--add-dir", "a", "b", "--add-dir=c", "--debug"]);
        let (args, given) = split_add_dir(&argv, &strings(&["b"]));
        assert_eq!(args, strings(&["--model", "haiku", "--add-dir=a", "--add-dir=c", "--debug"]));
        assert_eq!(given, strings(&["a", "b", "c"]));
    }

    #[test]
    fn the_exit_names_every_declined_flag() {
        assert_eq!(
            exit_message(&strings(&["../one", "/two"])),
            "To go on, start again with the same flags but without --add-dir ../one and --add-dir /two. Add --resume to pick up an earlier conversation."
        );
    }

    #[test]
    fn a_stream_argument_cannot_be_read_again() {
        assert!(names_stream("/dev/fd/63"));
        assert!(names_stream("--settings=/proc/self/fd/3"));
        assert!(!names_stream("./dev/notes"));
    }
}
