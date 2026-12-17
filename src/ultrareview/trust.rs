use std::io::{BufRead, IsTerminal, Write};
use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::onboarding::trust::{join_list, plural, Facts};

pub(crate) const ANSWER_GRACE_MS: u64 = 250;
const TOO_QUICK: &str = "That answer arrived too quickly after the question to count. Please answer again.";
const MAX_REASKS: u32 = 5;
const OPENING: &str = "Ultrareview runs git in this folder to collect your changes:";
const GRANT: &str = "This folder's git settings can make git run other programs. Trusting the folder also applies to Claude Code: sessions started here can read, edit, and execute files, and this folder's project settings (hooks, MCP servers, permission rules, helper commands) apply to them.";
const COMMAND: &str = "claude ultrareview";
const APPLY_NOTE: &str = "These will apply without asking. Only proceed if you trust this configuration.";
const SECURITY_GUIDE: &str = "Security guide: https://code.claude.com/docs/en/security";
const LIST_ROWS: usize = 3;
const ANSWER_TIMEOUT: Duration = Duration::from_millis(300_000);

pub(crate) fn inside_session() -> bool {
    if crate::runtime_env::var_os("CLAUDE_CODE_CHILD_SESSION").is_some_and(|value| !value.is_empty()) {
        return true;
    }
    if crate::runtime_env::var_os("CLAUDECODE").is_none_or(|value| value.is_empty()) {
        return false;
    }
    crate::runtime_env::var_os("CLAUDE_CODE_SKIP_PROMPT_HISTORY").is_some_and(|value| !value.is_empty())
        || (!std::io::stdin().is_terminal() && !std::io::stdout().is_terminal())
}

pub(crate) fn can_prompt() -> bool {
    std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal()
        && !crate::demo_mode::rke()
        && !crate::env_registry::parse_bool(crate::env_registry::process_env("CI").as_deref())
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Answer {
    Yes,
    No,
    TimedOut,
}

pub(crate) fn ask_yes_no(question: &str, grace_ms: u64, preamble: &str, timeout: Option<Duration>) -> Answer {
    let (tx, rx) = mpsc::channel::<Option<String>>();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut lock = stdin.lock();
        loop {
            let mut line = String::new();
            match lock.read_line(&mut line) {
                Ok(0) | Err(_) => {
                    let _ = tx.send(None);
                    return;
                }
                Ok(_) => {
                    if tx.send(Some(line)).is_err() {
                        return;
                    }
                }
            }
        }
    });
    let deadline = timeout.map(|timeout| Instant::now() + timeout);
    let grace = Duration::from_millis(grace_ms);
    if grace_ms > 0 {
        let until = Instant::now() + grace;
        while let Some(left) = until.checked_duration_since(Instant::now()) {
            match rx.recv_timeout(left) {
                Ok(Some(_)) => {}
                Ok(None) | Err(mpsc::RecvTimeoutError::Disconnected) => return Answer::No,
                Err(mpsc::RecvTimeoutError::Timeout) => break,
            }
        }
    }
    let mut reasks = 0;
    loop {
        let asked = Instant::now();
        let mut out = std::io::stdout().lock();
        let _ = write!(out, "{question} [y/N] ");
        let _ = out.flush();
        drop(out);
        let line = match deadline {
            Some(deadline) => match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(line) => line,
                Err(mpsc::RecvTimeoutError::Timeout) => return Answer::TimedOut,
                Err(mpsc::RecvTimeoutError::Disconnected) => None,
            },
            None => rx.recv().ok().flatten(),
        };
        let Some(line) = line else { return Answer::No };
        if grace_ms > 0 && asked.elapsed() < grace {
            reasks += 1;
            if reasks > MAX_REASKS {
                return Answer::No;
            }
            let mut out = std::io::stdout().lock();
            let _ = writeln!(out, "{preamble}{TOO_QUICK}");
            continue;
        }
        let answer = line.trim().to_lowercase();
        return if answer == "y" || answer == "yes" { Answer::Yes } else { Answer::No };
    }
}

fn count_width(text: &str) -> usize {
    let units: usize = text.chars().map(|c| if (c as u32) < 128 { 1 } else { 2 }).sum();
    units.max(bun_width::width(text))
}

fn rows(lines: &[String], columns: usize) -> usize {
    let width = columns.saturating_sub(1).max(1);
    lines.iter().map(|line| count_width(line).div_ceil(width).max(1)).sum()
}

fn cut_to_rows(text: &str, max_rows: usize, columns: usize) -> String {
    let mut limit = (max_rows * columns.saturating_sub(1).max(1)).saturating_sub(1);
    let mut cut = super::ellipsize(text, limit);
    while rows(std::slice::from_ref(&cut), columns) > max_rows && limit > 1 {
        limit -= limit.div_ceil(10).max(1);
        cut = super::ellipsize(text, limit);
    }
    cut
}

struct Screen {
    rows: usize,
    columns: usize,
    assumed: bool,
}

fn screen() -> Option<Screen> {
    if !std::io::stdout().is_terminal() {
        return None;
    }
    match crossterm::terminal::size() {
        Ok((columns, rows)) if columns > 0 && rows > 0 => Some(Screen { rows: rows as usize, columns: columns as usize, assumed: false }),
        _ => Some(Screen { rows: 24, columns: 80, assumed: true }),
    }
}

struct Warning {
    text: String,
    in_list: bool,
}

fn warnings(facts: &Facts) -> Vec<Warning> {
    let mut lines = Vec::new();
    let mut warn = |text: String, in_list: bool| lines.push(Warning { text: format!("  \u{26a0} {text}"), in_list });
    if !facts.helpers.is_empty() {
        warn(format!("This folder runs credential helper commands (apiKeyHelper, awsAuthRefresh and the like), declared in {}", join_list(&facts.helpers, None)), false);
    }
    if !facts.header_helpers.is_empty() {
        warn(format!("This folder runs commands to mint HTTP headers (headersHelper), declared in {}", join_list(&facts.header_helpers, None)), false);
    }
    if !facts.env_files.is_empty() {
        warn(format!("This folder sets environment variables for every session here (they can redirect requests and credentials, or change which programs run), declared in {}", join_list(&facts.env_files, None)), false);
    }
    if !facts.hook_declarations.is_empty() {
        warn(format!("This folder configures hooks that run commands, declared in {}", join_list(&facts.hook_declarations, None)), false);
    }
    if facts.mcp_unread {
        warn("Couldn't check a .mcp.json path in this folder or above it, so any MCP servers it declares aren't listed. Sessions started here may launch them without asking".to_string(), false);
    }
    if !facts.allow.sources.is_empty() {
        let count = facts.allow.raw_count;
        let rules = if facts.allow.rules.is_empty() { "(rule names contain unprintable characters)".to_string() } else { join_list(&facts.allow.rules, Some(8)) };
        warn(format!("This folder pre-approves {count} {} in {}: {rules}", plural(count, "tool permission", "tool permissions"), join_list(&facts.allow.sources, None)), true);
    }
    if !facts.dirs.sources.is_empty() {
        let count = facts.dirs.raw_count;
        let dirs = if facts.dirs.dirs.is_empty() { "(directory names contain unprintable characters)".to_string() } else { join_list(&facts.dirs.dirs, Some(6)) };
        warn(format!("This folder adds {count} {} to the workspace in {}: {dirs}", plural(count, "directory", "directories"), join_list(&facts.dirs.sources, None)), true);
    }
    if !lines.is_empty() {
        lines.push(Warning { text: APPLY_NOTE.to_string(), in_list: false });
    }
    lines
}

fn fit(warnings: Vec<Warning>, screen: Option<&Screen>, fixed_rows: usize) -> Option<Vec<String>> {
    let Some(screen) = screen else {
        return Some(warnings.into_iter().map(|warning| warning.text).collect());
    };
    if fixed_rows > screen.rows || (screen.assumed && !warnings.is_empty()) {
        return None;
    }
    let Some((last, listed)) = warnings.split_last() else { return Some(Vec::new()) };
    let columns = screen.columns;
    let shown: Vec<String> =
        listed.iter().map(|warning| if warning.in_list { cut_to_rows(&warning.text, LIST_ROWS, columns) } else { warning.text.clone() }).collect();
    let room = screen.rows as isize - fixed_rows as isize - rows(std::slice::from_ref(&last.text), columns) as isize;
    let more = |count: usize| {
        format!(
            "  \u{26a0} {count} more {} fit on this screen: read this folder's .claude/settings.json and .claude/settings.local.json, and the .mcp.json files here or above, before answering",
            if count == 1 { "warning doesn't" } else { "warnings don't" }
        )
    };
    let mut kept: Vec<String> = Vec::new();
    let mut used = 0isize;
    for (index, line) in shown.iter().enumerate() {
        let rest = &shown[index..];
        if used + rows(rest, columns) as isize <= room {
            kept.extend(rest.iter().cloned());
            break;
        }
        let note = rows(&[more(rest.len() - 1)], columns) as isize;
        let own = rows(std::slice::from_ref(line), columns) as isize;
        if used + own + note > room {
            break;
        }
        kept.push(line.clone());
        used += own;
    }
    if kept.is_empty() {
        return None;
    }
    let left = shown.len() - kept.len();
    if left > 0 {
        kept.push(more(left));
    }
    kept.push(last.text.clone());
    Some(kept)
}

fn is_home(dir: &Path) -> bool {
    let home = crate::platform::home_dir().and_then(|home| crate::platform::canonicalize(home).ok());
    home.is_some_and(|home| crate::platform::canonicalize(dir).is_ok_and(|resolved| resolved == home))
}

fn too_small(screen: &Screen, shown: &str, home: bool) -> String {
    let tail = if home { "." } else { ", or run `claude` there once to review the trust dialog." };
    if screen.assumed {
        format!("Error: Workspace not trusted. This terminal did not report its size, so the warnings for {shown} can't be fitted to the screen. Run `{COMMAND}` again in a normal terminal window{tail}")
    } else {
        format!(
            "Error: Workspace not trusted. This terminal ({} columns \u{d7} {} rows) is too small to show what trusting {shown} turns on. Enlarge it and run `{COMMAND}` again{tail}",
            screen.columns, screen.rows
        )
    }
}

pub(crate) enum Trust {
    Trusted,
    Refused(String),
}

pub(crate) fn offer(cwd: &Path, can_ask: bool) -> Trust {
    let dir = crate::platform::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let shown = dir.to_string_lossy().into_owned();
    let home = is_home(cwd);
    let remedy = if inside_session() {
        ""
    } else {
        " Or, in a script or CI job, pass `--trust-workspace` to trust the folder for this run only."
    };
    let refusal = if home {
        format!("Error: Workspace not trusted. {shown} is your home directory, and for security home-directory trust is never saved, so running `claude` here first won't help. Run `{COMMAND}` from a project directory instead (run `claude` there once to accept the trust dialog).{remedy}")
    } else {
        format!("Error: Workspace not trusted. Please run `claude` in {shown} first to review and accept the workspace trust dialog.{remedy}")
    };
    if !can_ask {
        return Trust::Refused(refusal);
    }
    let name = dir.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_else(|| shown.clone());
    let facts = Facts::gather(cwd);
    let head = vec![
        String::new(),
        OPENING.to_string(),
        format!("  {shown}"),
        String::new(),
        format!("Quick safety check: is this a project you created or one you trust? {GRANT}"),
    ];
    let mut tail = Vec::new();
    if !home {
        if let Some(repository) = facts.repository.as_deref() {
            tail.push(format!("This folder is part of the repository at {repository}; trusting it trusts that whole repository, including when you run `claude` there."));
        }
    } else {
        tail.push("This is your home directory, so trust lasts for this run only and is not saved.".to_string());
    }
    tail.push(SECURITY_GUIDE.to_string());
    let question = format!("Trust {name}?");
    let screen = screen();
    let fixed = screen.as_ref().map_or(0, |screen| {
        let mut all = head.clone();
        all.extend(tail.iter().cloned());
        all.push(TOO_QUICK.to_string());
        all.push(format!("{question} [y/N] "));
        rows(&all, screen.columns)
    });
    let Some(listed) = fit(warnings(&facts), screen.as_ref(), fixed) else {
        let screen = screen.unwrap_or(Screen { rows: 24, columns: 80, assumed: true });
        return Trust::Refused(too_small(&screen, &shown, home));
    };
    let preamble: String = head.iter().chain(listed.iter()).chain(tail.iter()).map(|line| format!("{line}\n")).collect();
    {
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(preamble.as_bytes());
        let _ = out.flush();
    }
    match ask_yes_no(&question, ANSWER_GRACE_MS, &preamble, Some(ANSWER_TIMEOUT)) {
        Answer::TimedOut => Trust::Refused(format!("\nNo answer in time.\n{refusal}")),
        Answer::No => Trust::Refused(format!("Ultrareview did not start: {shown} is not trusted. Run `{COMMAND}` again to trust it.")),
        Answer::Yes => {
            if !home {
                crate::config::trust_project(cwd);
            }
            crate::config::trust_session();
            Trust::Trusted
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fitting() {
        let screen = Screen { rows: 10, columns: 40, assumed: false };
        let lines = vec![
            Warning { text: "a".into(), in_list: false },
            Warning { text: "b".into(), in_list: false },
            Warning { text: APPLY_NOTE.into(), in_list: false },
        ];
        let fitted = fit(lines, Some(&screen), 4).unwrap();
        assert_eq!(fitted.first().map(String::as_str), Some("a"));
        assert_eq!(fitted.last().map(String::as_str), Some(APPLY_NOTE));
        let tiny = Screen { rows: 3, columns: 40, assumed: false };
        assert!(fit(vec![Warning { text: "a".into(), in_list: false }], Some(&tiny), 4).is_none());
    }
}
