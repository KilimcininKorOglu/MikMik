use std::io::{IsTerminal, Write};

pub(crate) fn print_help(text: &str) {
    let width = std::io::stdout().is_terminal()
        .then(|| crossterm::terminal::size().ok())
        .flatten()
        .map_or(80, |(cols, _)| usize::from(cols));
    if width == 80 || width == 0 || !text.starts_with("Usage: ") {
        print!("{text}");
    } else {
        print!("{}", reflow_help(text, width));
    }
}

// Help assets use the 80-column layout. A long option already on its own
// line keeps its hanging indent, even when more room becomes available.
fn reflow_help(text: &str, width: usize) -> String {
    let mut out = String::with_capacity(text.len());
    let mut lines = text.lines().peekable();
    while let Some(line) = lines.next() {
        if line.is_empty() || line.starts_with("Usage: ") || line.ends_with(':') && !line.starts_with(' ') {
            out.push_str(line);
            out.push('\n');
            continue;
        }
        let (term, description) = if let Some(entry) = line.strip_prefix("  ") {
            if let Some((label, rest)) = entry.split_once("  ") {
                (&line[..label.len() + 2], rest.trim_start())
            } else {
                (line, "")
            }
        } else {
            ("", line)
        };
        let indent = if term.is_empty() {
            0
        } else {
            out.push_str(term);
            let column = line.len() - description.len();
            if description.is_empty() || width < column + 30 {
                out.push('\n');
                6
            } else {
                column
            }
        };
        let mut used = if out.ends_with('\n') { 0 } else { term.len() };
        let continuation = std::iter::from_fn(|| lines.next_if(|s| {
            if term.is_empty() { !s.is_empty() && !s.starts_with(' ') } else { s.starts_with("      ") }
        }));
        let mut first = true;
        for word in std::iter::once(description).chain(continuation).flat_map(str::split_whitespace) {
            let cells = bun_width::width(word);
            if !first && used + 1 + cells > width {
                out.push('\n');
                used = 0;
                first = true;
            }
            let spaces = if first { indent.saturating_sub(used) } else { 1 };
            out.extend(std::iter::repeat_n(' ', spaces));
            out.push_str(word);
            used += spaces + cells;
            first = false;
        }
        if !out.ends_with('\n') {
            out.push('\n');
        }
    }
    out
}

fn stderr_colors() -> bool {
    if crate::runtime_env::var_os("FORCE_COLOR").is_some_and(|value| value != "0") {
        return true;
    }
    if crate::runtime_env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty()) {
        return false;
    }
    std::io::stderr().is_terminal()
}

pub fn error(text: &str) {
    let mut err = std::io::stderr().lock();
    let _ = if stderr_colors() {
        writeln!(err, "\x1b[0m\x1b[31m{text}\x1b[0m")
    } else {
        writeln!(err, "{text}")
    };
}

macro_rules! console_error {
    ($($arg:tt)*) => {
        $crate::console::error(&format!($($arg)*))
    };
}

pub fn cli_failure(text: &str) {
    if crate::daemon_client::claude_color_level(std::io::stdout().is_terminal()) > 0 {
        error(&chalk_red(text));
    } else {
        error(text);
    }
}

pub fn yellow_warning(text: &str) {
    if crate::daemon_client::claude_color_level(std::io::stdout().is_terminal()) > 0 && !text.is_empty() {
        eprintln!("\x1b[33m{}\x1b[39m", text.replace('\n', "\x1b[39m\n\x1b[33m"));
    } else {
        eprintln!("{text}");
    }
}

fn chalk_red(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    format!("\x1b[31m{}\x1b[39m", text.replace('\n', "\x1b[39m\n\x1b[31m"))
}

pub(crate) fn write_exit_cause(mut out: impl Write, get: crate::env_registry::Getter<'_>, cause: &str) {
    if crate::env_registry::env_bool_in(get, "CLAUDE_CODE_EXIT_CAUSE_ON_STDERR") {
        let _ = writeln!(out, "\ncli_exit_cause={cause}");
    }
}

// A cause belongs to a CLI refusal, not to every stderr line or nonzero
// process status (in particular, argument parser errors have no cause).
pub(crate) fn exit_cause(cause: &str) {
    write_exit_cause(std::io::stderr(), &crate::env_registry::process_env, cause);
}

macro_rules! cli_error {
    (cause: $cause:expr, $($arg:tt)*) => {{
        $crate::console::cli_failure(&format!($($arg)*));
        $crate::console::exit_cause($cause);
    }};
    ($($arg:tt)*) => {
        $crate::console::cli_error!(cause: "unnamed_cli_error", $($arg)*)
    };
}
pub(crate) use cli_error;
pub(crate) use console_error;

#[cfg(test)]
mod tests {
    use super::chalk_red;

    #[test]
    fn cli_exit_causes_are_opt_in_and_separated_from_the_error() {
        for (value, expected) in [(None, ""), (Some("0"), ""), (Some("1"), "\ncli_exit_cause=cwd_unavailable\n")] {
            let mut output = Vec::new();
            super::write_exit_cause(&mut output, &|name| {
                (name == "CLAUDE_CODE_EXIT_CAUSE_ON_STDERR").then_some(value).flatten().map(str::to_owned)
            }, "cwd_unavailable");
            assert_eq!(output, expected.as_bytes());
        }
    }

    #[test]
    fn help_wraps_at_word_boundaries_without_splitting_long_terms() {
        let help = "Options:\n  -h  A short paragraph with a\n      longword\n";
        assert_eq!(super::reflow_help(help, 36), "Options:\n  -h  A short paragraph with a\n      longword\n");
        assert_eq!(super::reflow_help(help, 16), "Options:\n  -h\n      A short\n      paragraph\n      with a\n      longword\n");
    }

    #[test]
    fn chalk_red_wraps_each_line() {
        assert_eq!(chalk_red(""), "");
        assert_eq!(
            chalk_red("Error: Invalid MCP configuration:\nMCP config file not found: /x.json"),
            "\x1b[31mError: Invalid MCP configuration:\x1b[39m\n\x1b[31mMCP config file not found: /x.json\x1b[39m"
        );
    }
}
