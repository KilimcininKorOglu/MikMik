use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

use super::UiItem;

const WINDOWED: [&str; 9] = ["code", "cursor", "windsurf", "codium", "subl", "atom", "gedit", "notepad++", "notepad"];

static LINE_EDITORS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(vi|vim|nvim|nano|emacs|pico|micro|helix|hx)\b").expect("line editor pattern"));

pub(super) static MEMORY_TAGS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"</?(?:cc-memory|cc_memory|ccmemory|CC-MEMORY|CC_MEMORY|CCMEMORY)(?:>|[\s/][^>]{0,1023}>)").expect("memory tag pattern")
});

pub(super) const REPLY_MARKER: &str =
    "# \u{2500}\u{2500}\u{2500} Write your reply below this line \u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}";

const CONTEXT_LINES: usize = 50;

const CONTEXT_RESPONSES: usize = 8;
const CONTEXT_BYTES: usize = 65536;

pub(super) fn program_name(command: &str) -> String {
    let base = |word: &str| Path::new(word).file_name().and_then(|name| name.to_str()).unwrap_or(word).to_string();
    let words = crate::platform::shell::editor_words(command);
    for word in &words {
        if word.starts_with('/') && !word[1..].is_empty() && !word[1..].contains('/') {
            continue;
        }
        if word.starts_with('-') {
            continue;
        }
        let name = base(word);
        if matches!(name.to_lowercase().as_str(), "start" | "cmd" | "cmd.exe") {
            continue;
        }
        return name;
    }
    base(words.first().map_or(command, String::as_str))
}

pub(super) fn windowed_editor(command: &str) -> Option<&'static str> {
    let name = program_name(command);
    WINDOWED.into_iter().find(|editor| name.contains(editor))
}

pub(super) fn wait_command(editor: &str) -> &str {
    match editor {
        "code" => "code -w",
        "subl" => "subl --wait",
        other => other,
    }
}

fn file_args(editor: &str, file: &str, line: Option<usize>) -> Vec<String> {
    let line = line.filter(|line| *line > 0);
    match (windowed_editor(editor), line) {
        (Some("code" | "cursor" | "windsurf" | "codium"), Some(line)) => vec!["-g".to_string(), format!("{file}:{line}")],
        (Some("subl"), Some(line)) => vec![format!("{file}:{line}")],
        (Some(_), _) | (None, None) => vec![file.to_string()],
        (None, Some(line)) => {
            if LINE_EDITORS.is_match(&program_name(editor)) { vec![format!("+{line}"), file.to_string()] } else { vec![file.to_string()] }
        }
    }
}

pub(super) fn command_line(editor: &str, file: &str, line: Option<usize>) -> Vec<String> {
    let mut argv = crate::platform::shell::editor_words(wait_command(editor));
    if argv.is_empty() {
        argv.push(String::new());
    }
    argv.extend(file_args(editor, file, line));
    argv
}

pub(super) fn shell_line(editor: &str, file: &str, line: Option<usize>) -> String {
    let quoted: Vec<String> = file_args(editor, file, line).iter().map(|arg| format!("\"{arg}\"")).collect();
    format!("{} {}", wait_command(editor), quoted.join(" "))
}

pub(super) fn cmd_metacharacter(path: &str) -> Option<&'static str> {
    path.chars().find_map(|ch| {
        Some(match ch {
            '%' => "%",
            '!' => "!",
            '"' => "\"",
            '&' => "&",
            '|' => "|",
            '<' => "<",
            '>' => ">",
            '^' => "^",
            '\r' => "\\r",
            '\n' => "\\n",
            '\0' => "\\0",
            _ => return None,
        })
    })
}

pub(super) fn cmd_refusal(found: &str, path: &str) -> String {
    format!("Can't open this path on Windows \u{2014} it contains '{found}', which cmd.exe would interpret: {path}")
}

pub(super) fn cmd_refusal_log(found: &str, path: &str) -> String {
    format!("editor: refusing to open path with cmd.exe metacharacter '{found}': {path}")
}

pub(super) fn last_response(items: &[UiItem]) -> Option<String> {
    let mut replies: Vec<&str> = Vec::new();
    let mut bytes = 0;
    for item in items.iter().rev() {
        match item {
            UiItem::Assistant { text, .. } | UiItem::ApiError(text, _) => {
                let text = text.trim();
                if text.is_empty() {
                    continue;
                }
                if replies.len() >= CONTEXT_RESPONSES || (!replies.is_empty() && bytes + text.len() > CONTEXT_BYTES) {
                    break;
                }
                replies.push(text);
                bytes += text.len();
            }
            UiItem::User(_) => break,
            _ => {}
        }
    }
    if replies.is_empty() {
        return None;
    }
    replies.reverse();
    Some(replies.join("\n\n"))
}

pub(super) fn context_block(response: &str) -> String {
    let stripped = MEMORY_TAGS.replace_all(response, "");
    let mut lines: Vec<&str> = stripped.split('\n').collect();
    let mut out = String::from("# \u{2500}\u{2500}\u{2500} Claude's last response (for reference; removed on save) \u{2500}\u{2500}\u{2500}\n");
    if lines.len() > CONTEXT_LINES {
        lines.drain(..lines.len() - CONTEXT_LINES);
        out.push_str("# \u{2026} (earlier output truncated)\n");
    }
    for (index, line) in lines.iter().enumerate() {
        if index > 0 {
            out.push('\n');
        }
        if line.is_empty() {
            out.push('#');
        } else {
            out.push_str("# ");
            out.push_str(line);
        }
    }
    out.push('\n');
    out.push_str(REPLY_MARKER);
    out.push_str("\n\n");
    out
}

pub(super) fn strip_context(text: &str) -> &str {
    static AFTER_MARKER: LazyLock<Regex> = LazyLock::new(|| Regex::new("^\r?\n\r?\n?").expect("marker break pattern"));
    let Some(at) = text.find(REPLY_MARKER) else {
        return text;
    };
    let rest = &text[at + REPLY_MARKER.len()..];
    let skip = AFTER_MARKER.find(rest).map_or(0, |found| found.end());
    &rest[skip..]
}

pub(super) fn trim_final_break(mut text: String) -> String {
    let line_break = if text.ends_with("\r\n") { "\r\n" } else { "\n" };
    if text.ends_with(line_break) && !text.ends_with(&line_break.repeat(2)) {
        text.truncate(text.len() - line_break.len());
    }
    text
}

pub(super) fn thrown(error: impl std::fmt::Display) -> String {
    format!("couldn't use the external editor: {error}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn quoted_editor_and_its_arguments_stay_separate_from_the_file() {
        let editor = r#""/My Programs/nvim" -c 'set nowrap' --cmd "echo \"text\"""#;
        assert_eq!(program_name(editor), "nvim");
        assert_eq!(command_line(editor, "/t/draft file", Some(7)),
            ["/My Programs/nvim", "-c", "set nowrap", "--cmd", "echo \"text\"", "+7", "/t/draft file"]);
        assert_eq!(command_line(r#"'/Apps/My IDE/code' --profile 'work one'"#, "/a b", Some(2)),
            ["/Apps/My IDE/code", "--profile", "work one", "-g", "/a b:2"]);
    }

    #[test]
    fn line_arguments_follow_the_editor() {
        assert_eq!(command_line("code", "/t/p.md", Some(4)), ["code", "-w", "-g", "/t/p.md:4"]);
        assert_eq!(command_line("subl", "/t/p.md", Some(4)), ["subl", "--wait", "/t/p.md:4"]);
        assert_eq!(command_line("/usr/bin/nvim", "/t/p.md", Some(7)), ["/usr/bin/nvim", "+7", "/t/p.md"]);
        assert_eq!(command_line("vim -u NONE", "/t/p.md", Some(2)), ["vim", "-u", "NONE", "+2", "/t/p.md"]);
        assert_eq!(command_line("ed", "/t/p.md", Some(2)), ["ed", "/t/p.md"]);
        assert_eq!(command_line("gedit", "/t/p.md", Some(2)), ["gedit", "/t/p.md"]);
        assert_eq!(windowed_editor("start /wait notepad"), Some("notepad"));
    }

    #[test]
    fn the_windows_line_quotes_file_arguments_and_cmd_characters_are_refused() {
        assert_eq!(shell_line("code", r"C:\t\p.md", Some(4)), r#"code -w "-g" "C:\t\p.md:4""#);
        assert_eq!(shell_line("notepad", r"C:\t\p.md", None), r#"notepad "C:\t\p.md""#);
        assert_eq!(cmd_metacharacter(r"C:\a&b\p.md"), Some("&"));
        assert_eq!(cmd_metacharacter("C:\\a\nb"), Some("\\n"));
        assert_eq!(cmd_metacharacter(r"C:\Users\me (1)\p.md"), None);
        assert_eq!(cmd_refusal("%", "C:\\100%"), "Can't open this path on Windows \u{2014} it contains '%', which cmd.exe would interpret: C:\\100%");
    }

    #[test]
    fn a_hand_off_that_throws_says_the_external_editor_could_not_be_used() {
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert_eq!(thrown(&denied), format!("couldn't use the external editor: {denied}"));
    }

    #[test]
    fn context_block_comments_out_the_last_fifty_lines() {
        let response: Vec<String> = (1..=52).map(|n| if n == 51 { String::new() } else { format!("l{n} <cc-memory id=\"x\">m</cc-memory>") }).collect();
        let block = context_block(&response.join("\n"));
        let rows: Vec<&str> = block.split('\n').collect();
        assert_eq!(rows[0], "# \u{2500}\u{2500}\u{2500} Claude's last response (for reference; removed on save) \u{2500}\u{2500}\u{2500}");
        assert_eq!(rows[1], "# \u{2026} (earlier output truncated)");
        assert_eq!(rows[2], "# l3 m");
        assert_eq!(rows[50], "#");
        assert_eq!(rows[51], "# l52 m");
        assert_eq!(rows[52], REPLY_MARKER);
        assert!(block.ends_with(&format!("{REPLY_MARKER}\n\n")));
        assert_eq!(strip_context(&format!("{block}fix it\n")), "fix it\n");
        assert_eq!(strip_context(&format!("{REPLY_MARKER}\r\n\nx")), "x");
        assert_eq!(strip_context(&format!("{REPLY_MARKER}\n\n\ny")), "\ny");
        assert_eq!(strip_context("marker removed"), "marker removed");
        assert_eq!(trim_final_break("a\n".into()), "a");
        assert_eq!(trim_final_break("a\n\n".into()), "a\n\n");
    }
}
