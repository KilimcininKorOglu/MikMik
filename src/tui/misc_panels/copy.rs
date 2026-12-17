use std::path::{Path, PathBuf};
use super::{App, UiItem};
use crossterm::event::{KeyCode, KeyEvent};
use pulldown_cmark::{CodeBlockKind, Event, Parser, Tag, TagEnd};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use bun_width::StringWidth;

struct Choice {
    text: String,
    label: String,
    kind: String,
    meta: String,
    filename: String,
}

const LABEL_WIDTH: usize = 120;

const MAX_RESPONSES: usize = 20;

fn block_label(text: &str) -> String {
    let Some(line) = text.split('\n').find(|line| !line.trim().is_empty()) else {
        return "(code block)".into();
    };
    if line.width() <= LABEL_WIDTH {
        return line.to_string();
    }
    format!("{}\u{2026}", clip(line, LABEL_WIDTH - 1))
}

fn extension(language: &str) -> String {
    let cleaned: String = language.chars().filter(char::is_ascii_alphanumeric).collect();
    if cleaned.is_empty() || cleaned == "plaintext" {
        ".txt".into()
    } else {
        format!(".{cleaned}")
    }
}

fn line_count(text: &str) -> usize {
    text.matches('\n').count() + 1
}

fn lines_word(count: usize) -> String {
    format!("{count} {}", if count == 1 { "line" } else { "lines" })
}

pub(crate) struct Picker {
    args: String,
    choices: Vec<Choice>,
    focus: usize,
}

pub(in crate::tui) enum Outcome {
    Stay,
    Cancel,
    Choose { text: String, filename: String, args: String, always: bool, write_only: bool },
}

fn choices(text: &str) -> Vec<Choice> {
    let mut choices = Vec::new();
    let mut current: Option<(String, String, bool)> = None;
    let mut nested = 0usize;
    for event in Parser::new(text) {
        match event {
            Event::Start(Tag::BlockQuote(_)) if current.is_none() => current = Some(("quote".into(), String::new(), true)),
            Event::Start(Tag::CodeBlock(kind)) if current.is_none() => {
                let language = match kind {
                    CodeBlockKind::Fenced(info) => info.split_whitespace().next().unwrap_or("").to_string(),
                    CodeBlockKind::Indented => String::new(),
                };
                current = Some((language, String::new(), false));
            }
            Event::Start(Tag::BlockQuote(_) | Tag::CodeBlock(_)) if current.is_some() => nested += 1,
            Event::End(TagEnd::BlockQuote(_) | TagEnd::CodeBlock) => {
                if nested > 0 {
                    nested -= 1;
                    continue;
                }
                if let Some((kind, text, quote)) = current.take() {
                    let text = text.trim_end_matches('\n').to_string();
                    if !text.is_empty() {
                        let label = block_label(&text);
                        let filename = if quote { "copy.md".to_string() } else { format!("copy{}", extension(&kind)) };
                        let lines = line_count(&text);
                        let meta = [kind.clone(), if lines > 1 { lines_word(lines) } else { String::new() }]
                            .into_iter()
                            .filter(|part| !part.is_empty())
                            .collect::<Vec<_>>()
                            .join(" \u{b7} ");
                        choices.push(Choice { text, label, kind, meta, filename });
                    }
                }
            }
            Event::Text(value) | Event::Code(value) => {
                if let Some((_, text, _)) = &mut current { text.push_str(&value); }
            }
            Event::SoftBreak | Event::HardBreak => {
                if let Some((_, text, _)) = &mut current { text.push('\n'); }
            }
            Event::End(TagEnd::Paragraph) => {
                if let Some((_, text, _)) = &mut current {
                    if !text.ends_with('\n') { text.push('\n'); }
                }
            }
            _ => {}
        }
    }
    choices
}

fn clip(text: &str, width: usize) -> String {
    text.chars().scan(0, |used, ch| {
        let next = bun_width::CharWidth::width(ch).unwrap_or(0);
        if *used + next > width { None } else { *used += next; Some(ch) }
    }).collect()
}

impl Picker {
    fn new(args: &str, text: String, mut parts: Vec<Choice>) -> Self {
        let meta = format!("{} chars \u{b7} {}", text.encode_utf16().count(), lines_word(line_count(&text)));
        parts.insert(0, Choice { text, label: "Full response".into(), kind: String::new(), meta, filename: "response.md".into() });
        Self { args: args.into(), choices: parts, focus: 0 }
    }

    pub fn key(&mut self, key: KeyEvent) -> Outcome {
        match key.code {
            KeyCode::Esc => Outcome::Cancel,
            KeyCode::Up => { self.focus = (self.focus + self.choices.len()) % (self.choices.len() + 1); Outcome::Stay }
            KeyCode::Down => { self.focus = (self.focus + 1) % (self.choices.len() + 1); Outcome::Stay }
            KeyCode::Enter | KeyCode::Char('w') => {
                let always = self.focus == self.choices.len();
                let index = if always { 0 } else { self.focus };
                Outcome::Choose { text: self.choices[index].text.clone(), filename: self.choices[index].filename.clone(), args: self.args.clone(), always, write_only: key.code == KeyCode::Char('w') }
            }
            _ => Outcome::Stay,
        }
    }

    pub fn compact_lines(&self, width: usize, height: usize, theme: &super::Theme) -> Vec<Line<'static>> {
        if height == 0 || width == 0 { return Vec::new(); }
        let label = self.choices.get(self.focus).map(|choice| choice.label.as_str()).unwrap_or("Always copy full response");
        let text = format!("❯ {label}");
        let text = clip(&text, width);
        vec![Line::from(Span::styled(text, Style::default().fg(theme.suggestion)))]
    }

    pub fn lines(&self, width: usize, height: usize, theme: &super::Theme) -> Vec<Line<'static>> {
        let mut out = super::head(width, "Copy response", theme.suggestion);
        out.push(Line::default());
        let cap = width.saturating_sub(8).max(1);
        let label_width = self.choices.iter().map(|choice| choice.label.width()).max().unwrap_or(0).min(cap.saturating_sub(12));
        let count = self.choices.len() + 1;
        let description = height >= count + 6;
        let visible = height.saturating_sub(5 + usize::from(description)).min(count);
        let start = (self.focus + 1).saturating_sub(visible).min(count - visible);
        for index in start..start + visible {
            let selected = self.focus == index;
            let style = if selected { Style::default().fg(theme.suggestion) } else { Style::default() };
            if let Some(choice) = self.choices.get(index) {
                let label = clip(&choice.label, label_width);
                let padding = label_width.saturating_sub(label.width()) + 2;
                let kind = clip(&choice.meta, width.saturating_sub(4 + label.width() + padding));
                out.push(Line::from(vec![
                    Span::styled(if selected { "  ❯ " } else { "    " }, style),
                    Span::styled(label, style),
                    Span::raw(" ".repeat(padding)),
                    Span::styled(kind, theme.dim_style()),
                ]));
            } else {
                let label = if selected { "  ❯ Always copy full response" } else { "    Always copy full response" };
                out.push(Line::from(Span::styled(clip(label, width), style)));
                if description {
                    out.push(Line::from(Span::styled(clip("    Skip this picker in the future (revert via /config)", width), theme.dim_style())));
                }
            }
        }
        out.push(Line::default());
        out.push(super::guide(&clip("Enter to copy · w to write to file · Esc to cancel", width.saturating_sub(2)), crate::tui::dialog_guide::Escape::Cancel, theme));
        out
    }
}

fn response(items: &[UiItem], ordinal: usize) -> Option<&str> {
    items.iter().rev().filter_map(|item| match item {
        UiItem::Assistant { text, streaming: false, .. } if !text.is_empty() => Some(text.as_str()),
        _ => None,
    }).take(MAX_RESPONSES).nth(ordinal.checked_sub(1)?)
}

#[cfg(unix)]
fn write_response(root: &Path, filename: &str, text: &str) -> std::io::Result<PathBuf> {
    use std::io::Write;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};

    let uid = unsafe { libc::geteuid() };
    let dir = root.join(format!("claude-{uid}"));
    match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => (),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => (),
        Err(error) => return Err(error),
    }
    let directory = std::fs::OpenOptions::new().read(true)
        .custom_flags(crate::platform::O_DIRECTORY | crate::platform::O_NOFOLLOW | crate::platform::O_CLOEXEC).open(&dir)?;
    let metadata = directory.metadata()?;
    if !metadata.is_dir() || metadata.uid() != uid {
        return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "Temporary directory is not safely owned"));
    }
    // The per-user temp root of ours left open is closed to 0700 again, as
    // the reference does (2.1.337 @325677758).
    if metadata.mode() & 0o777 != 0o700 && unsafe { libc::fchmod(directory.as_raw_fd(), 0o700) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let name = std::ffi::CString::new(filename).map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "Invalid copy filename"))?;
    let fd = unsafe { libc::openat(directory.as_raw_fd(), name.as_ptr(), libc::O_WRONLY | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_CLOEXEC, 0o600) };
    if fd < 0 { return Err(std::io::Error::last_os_error()); }
    let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.uid() != uid || metadata.nlink() != 1 {
        return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "Response file is not uniquely owned"));
    }
    if metadata.mode() & 0o077 != 0 && unsafe { libc::fchmod(file.as_raw_fd(), 0o600) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    file.set_len(0)?;
    file.write_all(text.as_bytes())?;
    Ok(dir.join(filename))
}

#[cfg(not(unix))]
fn write_response(root: &Path, filename: &str, text: &str) -> std::io::Result<PathBuf> {
    let dir = root.join("claude-0");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(filename);
    std::fs::write(&path, text)?;
    Ok(path)
}

pub(super) fn run(app: &mut App, args: &str) {
    let ordinal = if args.is_empty() { Some(1) } else { args.parse::<usize>().ok().filter(|n| *n > 0) };
    let Some(ordinal) = ordinal else {
        let output = format!("Usage: /copy [N] where N is 1 (latest), 2, 3, … Got: {args}");
        record_result(app, args, &output);
        app.items.push(UiItem::CommandResult(output));
        return;
    };
    let Some(text) = response(&app.items, ordinal).map(str::to_owned) else {
        let count = app.items.iter().filter(|item| matches!(item, UiItem::Assistant { text, streaming: false, .. } if !text.is_empty())).count();
        let output = match count.min(MAX_RESPONSES) {
            0 => "No assistant message to copy".to_string(),
            1 => "Only 1 assistant message available to copy".to_string(),
            count => format!("Only {count} assistant messages available to copy"),
        };
        record_result(app, args, &output);
        app.items.push(UiItem::CommandResult(output));
        return;
    };
    let parts = choices(&text);
    let full = crate::config::read_global_root().get("copyFullResponse").and_then(serde_json::Value::as_bool).unwrap_or(false);
    if !parts.is_empty() && !full {
        app.misc_panel = Some(super::MiscPanel::Copy(Picker::new(args, text, parts)));
    } else {
        let output = complete(app, args, &text, "response.md", false, false);
        app.items.push(UiItem::CommandResult(output));
    }
}

pub(super) fn complete(app: &mut App, args: &str, text: &str, filename: &str, always: bool, write_only: bool) -> String {
    let root = crate::runtime_env::var_os("CLAUDE_CODE_TMPDIR").filter(|value| !value.is_empty())
        .map(PathBuf::from).unwrap_or_else(crate::runtime_env::temp_dir);
    let output = if write_only {
        match write_response(&root, filename, text) {
            Ok(path) => format!("Written to {}", path.display()),
            Err(error) => format!("Couldn't write the file: {error}"),
        }
    } else {
        if always && crate::config::read_global_root().get("copyFullResponse").and_then(serde_json::Value::as_bool) != Some(true) {
            crate::config::set_global_path(&["copyFullResponse"], Some(serde_json::Value::Bool(true)));
        }
        let path = crate::terminal_io::clipboard::copy_and_report(text).unwrap_or(crate::terminal_io::clipboard::CopyPath::None);
        let written = write_response(&root, filename, text).ok();
        let result = crate::terminal_io::clipboard::copy_command_result(path, text, written.as_ref().map(|path| path.display().to_string()).as_deref());
        always_result(result, always)
    };
    record_result(app, args, &output);
    output
}

fn always_result(result: String, always: bool) -> String {
    if always {
        format!("{result}\n/copy now skips this picker. Change it in /config")
    } else {
        result
    }
}

fn record_result(app: &mut App, args: &str, output: &str) {
    let command = format!("<command-name>/copy</command-name>\n            <command-message>copy</command-message>\n            <command-args>{args}</command-args>");
    let mut turn = crate::localcmd::LocalTurn {
        text: output.to_string(), record_text: output.to_string(), result_text: output.to_string(),
        stream: crate::localcmd::Stream::Stdout, id: None, run: None, run_form: None, outcome: None,
        prompt_failed: false,
        title: None, reset: false, reset_session_id: None, assistant: false,
        user_lines: vec![command.clone()], records: crate::localcmd::Records::UserOutput,
        last_prompt: Some(String::new()), command_user_uuid: None, source_uuid: None,
        agent_color: None, context_usage: None, query: None, prompt_id: None, parent: None,
        events: Vec::new(), model: None, attachments: Vec::new(), request_route: None, sent_line: None,
    };
    if let Ok(mut guard) = app.rt.session.lock() {
        if let Some(session) = guard.as_mut() {
            turn.parent = session.record.last_uuid.clone();
            session.record_local_command(&format!("/copy {args}"), "copy", &mut turn, true);
        }
    }
    app.context_pending.push_meta(crate::api::ContentBlock::text(super::super::LOCAL_COMMAND_CAVEAT));
    app.context_pending.push(crate::api::ContentBlock::text(format!("{command}\n")));
    app.context_pending.push(crate::api::ContentBlock::text(format!("<local-command-stdout>{output}</local-command-stdout>\n")));
}

#[cfg(test)]
mod tests {
    use super::*;
    fn assistant(text: &str) -> UiItem {
        UiItem::Assistant { text: text.into(), thinking: String::new(), streaming: false, header: String::new(), restored: false }
    }
    #[test]
    fn selects_raw_assistant_text_newest_first() {
        let items = vec![
            assistant("older\n"),
            UiItem::User("question".into()),
            assistant("```rust\nlet café = 1;\n```\n"),
            assistant(""),
            UiItem::Assistant { text: "pending".into(), thinking: String::new(), streaming: true, header: String::new(), restored: false },
        ];
        assert_eq!(response(&items, 1), Some("```rust\nlet café = 1;\n```\n"));
        assert_eq!(response(&items, 2), Some("older\n"));
        assert_eq!(response(&items, 0), None);
        assert_eq!(response(&items, 3), None);
    }

    #[test]
    fn picker_offers_quote_and_fenced_code_in_document_order() {
        let text = "Intro\n> Quoted text: café 雪\n\n```python\nprint(\"café 雪\")\n```\n\n```javascript\nconsole.log(\"λ\");\n```\n";
        let parts = choices(text);
        assert_eq!(parts.len(), 3);
        assert_eq!((&parts[0].text[..], &parts[0].kind[..]), ("Quoted text: café 雪", "quote"));
        assert_eq!((&parts[1].text[..], &parts[1].kind[..]), ("print(\"café 雪\")", "python"));
        assert_eq!((&parts[2].text[..], &parts[2].kind[..]), ("console.log(\"λ\");", "javascript"));
        assert_eq!(parts[0].filename, "copy.md");
        assert_eq!(parts[1].filename, "copy.python");
        assert_eq!(parts[2].filename, "copy.javascript");
        let mut picker = Picker::new("", text.into(), parts);
        picker.key(KeyEvent::from(KeyCode::Down));
        picker.key(KeyEvent::from(KeyCode::Down));
        assert!(matches!(picker.key(KeyEvent::from(KeyCode::Enter)), Outcome::Choose { text, filename, always: false, .. } if text == "print(\"café 雪\")" && filename == "copy.python"));
        assert!(matches!(picker.key(KeyEvent::from(KeyCode::Esc)), Outcome::Cancel));
    }

    #[test]
    fn nested_quote_keeps_content_after_inner_blocks() {
        let parts = choices("> Before\n>\n> ```python\n> nested()\n> ```\n>\n> > Inner\n>\n> After\n");
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].kind, "quote");
        assert!(parts[0].text.contains("Before"));
        assert!(parts[0].text.contains("nested()"));
        assert!(parts[0].text.contains("Inner"));
        assert!(parts[0].text.contains("After"));
    }

    #[test]
    fn block_files_take_their_language_and_rows_show_line_counts() {
        let text = format!("```{}\ntext\n```\n\n```c++\nx\ny\n```\n\n```\n\n  first line\n```\n", "x".repeat(65));
        let parts = choices(&text);
        assert_eq!(parts[0].filename, format!("copy.{}", "x".repeat(65)));
        assert_eq!((parts[1].filename.as_str(), parts[1].meta.as_str()), ("copy.c", "c++ \u{b7} 2 lines"));
        assert_eq!((parts[2].filename.as_str(), parts[2].label.as_str()), ("copy.txt", "  first line"));
        let long = format!("```\n{}\n```\n", "y".repeat(130));
        assert_eq!(choices(&long)[0].label, format!("{}\u{2026}", "y".repeat(119)));
        let picker = Picker::new("", "a".into(), Vec::new());
        assert_eq!(picker.choices[0].meta, "1 chars \u{b7} 1 line");
    }

    #[test]
    fn focused_choice_stays_visible_in_short_picker() {
        let text = (0..12).map(|n| format!("```rust\nitem{n}\n```\n\n")).collect::<String>();
        let mut picker = Picker::new("", text.clone(), choices(&text));
        let theme = super::super::Theme::for_name("dark");
        for _ in 0..10 { picker.key(KeyEvent::from(KeyCode::Down)); }
        let rows = super::super::render_rows(picker.lines(80, 8, &theme), 80);
        assert!(rows.len() <= 8);
        assert!(rows.iter().any(|row| row.contains("❯ item9")));
        let compact = super::super::render_rows(picker.compact_lines(80, 1, &theme), 80);
        assert!(compact[0].contains("❯ item9"));
        for _ in 0..3 { picker.key(KeyEvent::from(KeyCode::Down)); }
        let rows = super::super::render_rows(picker.lines(30, 7, &theme), 30);
        assert!(rows.len() <= 7);
        assert!(rows.iter().any(|row| row.contains("❯ Always copy full response")));
    }

    #[test]
    fn always_choice_says_the_picker_is_skipped_from_now_on() {
        assert_eq!(always_result("Copied".into(), false), "Copied");
        assert_eq!(always_result("Copied".into(), true), "Copied\n/copy now skips this picker. Change it in /config");
    }

    #[cfg(unix)]
    #[test]
    fn response_file_is_private_replaced_and_does_not_follow_symlinks() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let root = std::env::temp_dir().join(format!("copy-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let path = write_response(&root, "response.md", "first").unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_response(&root, "response.md", "é\n").unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read(&path).unwrap(), "é\n".as_bytes());
        std::fs::remove_file(&path).unwrap();
        let target = root.join("outside");
        std::fs::write(&target, "unchanged").unwrap();
        symlink(&target, &path).unwrap();
        assert!(write_response(&root, "response.md", "changed").is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "unchanged");
        std::fs::remove_dir_all(root).unwrap();
    }
}
