use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::{json, Value};
use tokio::task::JoinHandle;

use super::markdown::{ContextPalette, Theme};
use super::shell_complete::{Key as PathKey, PathMenu};
use super::vim::VimMode;
use super::{
    collapsed_result, misc_panels, pretty_json_lines, App, ContentBlock, InputState, Message, QueuedInput,
    SubmissionOrigin, UiItem, LOCAL_COMMAND_CAVEAT,
};
use crate::session::InteractiveMessageOrigin;
use crate::tools::ToolOutput;

const FOOTER: &str = "! for shell mode";
const PASTE_CHUNK: usize = 800;
const SHELL_HISTORY: usize = 50;
const NO_OUTPUT: &str = "(Bash completed with no output)";
const INTERRUPTED: &str = "[Request interrupted by user]";
const CWD_RESET: &str = "Shell cwd was reset to ";

#[derive(Default)]
pub(super) struct Shell {
    bash: bool,
    run: Option<Run>,
    queued: Vec<String>,
    last_id: u64,
    history_bash: bool,
    paths: PathMenu,
}

struct Run {
    id: u64,
    command: String,
    task: JoinHandle<ToolOutput>,
}

impl Shell {
    pub(super) fn is_bash(&self) -> bool {
        self.bash
    }

    pub(super) fn running(&self) -> bool {
        self.run.is_some()
    }

    pub(super) fn set_bash(&mut self, on: bool) {
        self.bash = on;
    }

    pub(super) fn holds_queued(&self, id: &str) -> bool {
        self.queued.iter().any(|queued| queued == id)
    }

    pub(super) fn forget_queued(&mut self, id: &str) {
        self.queued.retain(|queued| queued != id);
    }
}

pub(super) struct ShellItem {
    id: u64,
    command: String,
    outcome: Outcome,
}

enum Outcome {
    Running { tool_use_id: String, started: std::time::Instant },
    Restored,
    Done { stdout: String, stderr: String },
    Interrupted,
}

impl ShellItem {
    pub(super) fn search_text(&self) -> String {
        match &self.outcome {
            Outcome::Done { stdout, stderr } => format!("{}\n{stdout}\n{stderr}", self.command),
            _ => self.command.clone(),
        }
    }
}

struct Ended {
    record: Value,
    block: String,
    outcome: Outcome,
    answers: bool,
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let (entity, ch) = [("&amp;", '&'), ("&lt;", '<'), ("&gt;", '>')]
            .into_iter()
            .find(|(entity, _)| rest.starts_with(entity))
            .unwrap_or(("&", '&'));
        out.push(ch);
        rest = &rest[entity.len()..];
    }
    out.push_str(rest);
    out
}

fn input_block(command: &str) -> String {
    format!("<bash-input>{command}</bash-input>")
}

pub(super) fn input_tag(text: &str) -> Option<&str> {
    text.trim().strip_prefix("<bash-input>")?.strip_suffix("</bash-input>")
}

fn tag_body<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let start = text.find(&open)? + open.len();
    let end = text[start..].find(&format!("</{tag}>"))? + start;
    Some(&text[start..end])
}

fn parse_output(text: &str) -> (String, String) {
    const OPEN: &str = "<bash-stdout>";
    const CLOSE: &str = "</bash-stdout>";
    let (body, after) = match text.rfind(CLOSE).filter(|_| text.starts_with(OPEN)) {
        Some(end) => (&text[OPEN.len()..end], &text[end + CLOSE.len()..]),
        None => ("", text),
    };
    let stdout = match body.strip_prefix("<persisted-output>") {
        Some(inner) => match inner.rfind("</persisted-output>") {
            Some(end) => format!("{}{}", &inner[..end], &inner[end + "</persisted-output>".len()..]),
            None => inner.to_string(),
        },
        None => unescape(body),
    };
    (stdout, unescape(tag_body(after, "bash-stderr").unwrap_or("")))
}

fn with_bang(input: &InputState) -> InputState {
    let mut entry = input.clone();
    entry.text.insert(0, '!');
    entry.cursor += 1;
    for paste in &mut entry.pastes {
        paste.start += 1;
        paste.end += 1;
    }
    entry
}

pub(super) fn without_bang(input: &mut InputState) {
    input.text.remove(0);
    input.cursor = input.cursor.saturating_sub(1);
    for paste in &mut input.pastes {
        paste.start = paste.start.saturating_sub(1);
        paste.end = paste.end.saturating_sub(1);
    }
}

fn message_background(theme: &Theme) -> Color {
    let truecolor = matches!(theme.user_bg, Color::Rgb(..));
    let rgb = |r, g, b| if truecolor { Color::Rgb(r, g, b) } else { super::markdown::color(r, g, b) };
    match theme.context_palette {
        ContextPalette::Light | ContextPalette::LightDaltonized => rgb(250, 245, 250),
        ContextPalette::Dark | ContextPalette::DarkDaltonized => rgb(65, 60, 65),
        ContextPalette::LightAnsi => super::markdown::ansi_color("whiteBright"),
        ContextPalette::DarkAnsi => super::markdown::ansi_color("black"),
    }
}

pub(super) fn assemble_paste_chunks(batch: &mut Vec<Event>) {
    let plain = |event: &Event| -> Option<char> {
        let Event::Key(key) = event else { return None };
        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat)
            || !(key.modifiers - KeyModifiers::SHIFT).is_empty()
        {
            return None;
        }
        match key.code {
            KeyCode::Char(ch) => Some(ch),
            KeyCode::Enter => Some('\r'),
            KeyCode::Tab => Some('\t'),
            _ => None,
        }
    };
    let mut index = 0;
    while index < batch.len() {
        let start = index;
        let mut text = String::new();
        while let Some(ch) = batch.get(index).and_then(plain) {
            text.push(ch);
            index += 1;
        }
        if text.encode_utf16().count() > PASTE_CHUNK {
            batch.splice(start..index, [Event::Paste(text)]);
            index = start + 1;
        } else if index == start {
            index += 1;
        }
    }
}

pub(super) const CHUNK_MARK: char = '\u{FFFF}';

pub(super) fn group_text_chunks(batch: &mut Vec<Event>) {
    let plain = |event: &Event| -> Option<char> {
        let Event::Key(key) = event else { return None };
        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat)
            || !(key.modifiers - KeyModifiers::SHIFT).is_empty()
        {
            return None;
        }
        match key.code {
            KeyCode::Char(ch) if !ch.is_control() => Some(ch),
            _ => None,
        }
    };
    let mut index = 0;
    while index < batch.len() {
        let start = index;
        let mut text = String::from(CHUNK_MARK);
        while let Some(ch) = batch.get(index).and_then(plain) {
            text.push(ch);
            index += 1;
        }
        if index - start > 1 {
            batch.splice(start..index, [Event::Paste(text)]);
            index = start + 1;
        } else if index == start {
            index += 1;
        }
    }
}

pub(super) fn restore_block(text: &str, items: &mut Vec<UiItem>) -> bool {
    if let Some(command) = input_tag(text) {
        items.push(UiItem::Shell(ShellItem { id: 0, command: command.to_string(), outcome: Outcome::Restored }));
        return true;
    }
    let text = text.trim_end_matches('\n');
    if !text.starts_with("<bash-stdout") && !text.starts_with("<bash-stderr") {
        return false;
    }
    if let Some(UiItem::Shell(item)) = items.last_mut() {
        if matches!(item.outcome, Outcome::Restored) {
            let (stdout, stderr) = parse_output(text);
            item.outcome = Outcome::Done { stdout, stderr };
        }
    }
    true
}

pub(super) fn item_lines(item: &ShellItem, width: u16, expanded: bool, theme: &Theme, lines: &mut Vec<Line<'static>>) {
    use bun_width::StringWidth;
    if !lines.is_empty() {
        lines.push(Line::from(""));
    }
    let row_width = width as usize;
    let background = message_background(theme);
    let inner = row_width.saturating_sub(3).max(1);
    let mut first = true;
    for line in item.command.split('\n') {
        for row in misc_panels::wrap_ansi(line, inner, false) {
            let mut spans = Vec::with_capacity(3);
            let lead = if first { "! " } else { "  " };
            first = false;
            spans.push(Span::styled(lead, Style::default().fg(theme.mode).bg(background)));
            let used = 2 + row.width();
            spans.push(Span::styled(row, Style::default().fg(theme.text).bg(background)));
            if used < row_width {
                spans.push(Span::styled(" ".repeat(row_width - used), Style::default().bg(background)));
            }
            lines.push(Line::from(spans));
        }
    }
    let dim = theme.dim_style();
    match &item.outcome {
        Outcome::Restored => {}
        Outcome::Running { tool_use_id, started } => {
            progress_lines(tool_use_id, *started, width, expanded, None, theme, lines);
            background_hint(tool_use_id, theme, lines);
        }
        Outcome::Interrupted => {
            lines.push(Line::from(Span::styled("  ⎿ \u{a0}Interrupted · What should MikMik do instead?", dim)));
        }
        Outcome::Done { stdout, stderr } => {
            let (stderr, cwd_note) = match stderr.rfind(CWD_RESET) {
                Some(at) if (at == 0 || stderr[..at].ends_with('\n')) && !stderr[at..].contains('\n') => {
                    let note = stderr[at..].to_string();
                    (stderr[..at.saturating_sub(1)].trim().to_string(), Some(note))
                }
                _ => (stderr.clone(), None),
            };
            if !stdout.is_empty() {
                output_lines(stdout, Style::default(), width, expanded, theme, lines);
            }
            if !stderr.trim().is_empty() {
                output_lines(&stderr, Style::default().fg(theme.error), width, expanded, theme, lines);
            }
            if let Some(note) = &cwd_note {
                lines.push(Line::from(vec![Span::styled("  ⎿ \u{a0}", dim), Span::styled(note.clone(), dim)]));
            }
            if stdout.is_empty() && stderr.trim().is_empty() && cwd_note.is_none() {
                lines.push(Line::from(Span::styled("  ⎿ \u{a0}(No output)", dim)));
            }
        }
    }
}

const PROGRESS_AFTER: std::time::Duration = std::time::Duration::from_secs(2);
const PROGRESS_ROWS: usize = 5;
const PROGRESS_GUTTER: usize = 5;

fn strip_escapes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\x1b' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('[') => {
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            Some(']') => {
                while let Some(next) = chars.next() {
                    if next == '\x07' || (next == '\x1b' && chars.next_if_eq(&'\\').is_some()) {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out
}

pub(super) fn progress_lines(tool_use_id: &str, started: std::time::Instant, width: u16, expanded: bool, timeout_ms: Option<u64>, theme: &Theme, lines: &mut Vec<Line<'static>>) {
    let dim = theme.dim_style();
    let elapsed = started.elapsed();
    let output = (elapsed >= PROGRESS_AFTER).then(|| crate::tools::bash::output_so_far(tool_use_id)).flatten();
    let Some(output) = output else {
        lines.push(Line::from(Span::styled("  ⎿ \u{a0}Running…", dim)));
        return;
    };
    let clock = super::bash_footer::footer(Some(elapsed.as_secs()), timeout_ms).unwrap_or_default();
    let text = strip_escapes(output.trim()).replace("\r\n", "\n").replace('\r', "\n");
    let all: Vec<&str> = text.split('\n').filter(|line| !line.is_empty()).collect();
    if all.is_empty() {
        lines.push(Line::from(Span::styled(format!("  ⎿ \u{a0}Running… {clock}"), dim)));
        return;
    }
    let (rows, left) = if expanded {
        (all.iter().map(|line| line.to_string()).collect::<Vec<_>>(), 0)
    } else {
        let capacity = (width as usize).saturating_sub(PROGRESS_GUTTER).max(1);
        let mut rows: Vec<String> = Vec::new();
        let mut remaining = all.len();
        while remaining > 0 && rows.len() < PROGRESS_ROWS {
            remaining -= 1;
            let wrapped = super::hard_wrap_width(all[remaining], capacity);
            let room = PROGRESS_ROWS - rows.len();
            if wrapped.len() > room {
                rows.splice(0..0, wrapped[wrapped.len() - room..].iter().cloned());
                break;
            }
            rows.splice(0..0, wrapped);
        }
        (rows, remaining)
    };
    for (index, row) in rows.into_iter().enumerate() {
        let gutter = if index == 0 { "  ⎿ \u{a0}" } else { "     " };
        lines.push(Line::from(vec![Span::styled(gutter, dim), Span::styled(row, dim)]));
    }
    let tail = if left > 0 { format!("+{left} lines {clock}") } else { clock };
    lines.push(Line::from(vec![Span::raw("     "), Span::styled(tail, dim)]));
}

fn background_hint(tool_use_id: &str, theme: &Theme, lines: &mut Vec<Line<'static>>) {
    if !crate::tools::bash::backgroundable(tool_use_id) {
        return;
    }
    let chord = if super::terminal_is_tmux() { "ctrl+b ctrl+b (twice)" } else { "ctrl+b" };
    lines.push(Line::from(Span::styled(format!("     ({chord} to run in background)"), theme.dim_style())));
}

fn output_lines(text: &str, style: Style, width: u16, expanded: bool, theme: &Theme, lines: &mut Vec<Line<'static>>) {
    let text = pretty_json_lines(text);
    let capacity = (width as usize).saturating_sub(10).max(10);
    let (shown, remaining) = if expanded {
        (text.split('\n').map(str::to_string).collect::<Vec<_>>(), 0)
    } else {
        collapsed_result(text.trim_end(), capacity)
    };
    for (index, row) in shown.into_iter().enumerate() {
        let gutter = if index == 0 { Span::styled("  ⎿ \u{a0}", theme.dim_style()) } else { Span::raw("     ") };
        lines.push(Line::from(vec![gutter, Span::styled(row, style)]));
    }
    if remaining > 0 {
        lines.push(Line::from(vec![
            Span::raw("     "),
            Span::styled(super::more_lines_text(remaining), Style::default().add_modifier(Modifier::DIM)),
        ]));
    }
}

fn answers_commands() -> bool {
    crate::config::settings_sources()
        .iter()
        .rev()
        .find_map(|(_, value)| value.get("respondToBashCommands").and_then(Value::as_bool))
        != Some(false)
}

fn without_blank_lead(mut text: &str) -> &str {
    while let Some(newline) = text.find('\n') {
        if !text[..newline].trim().is_empty() {
            break;
        }
        text = &text[newline + 1..];
    }
    text
}

fn output_ended(stdout: String, stderr: String, spawned: bool, answers: bool) -> Ended {
    let record = if spawned {
        format!("<bash-stdout>{}</bash-stdout><bash-stderr>{}</bash-stderr>", escape(&stdout), escape(&stderr))
    } else {
        format!("<bash-stderr>{}</bash-stderr>", escape(&stderr))
    };
    Ended { block: record.clone(), record: json!(record), outcome: Outcome::Done { stdout, stderr }, answers }
}

fn persisted_ended(stand_in: &str, stderr: String, answers: bool) -> Ended {
    let record = format!("<bash-stdout>{stand_in}</bash-stdout><bash-stderr>{}</bash-stderr>", escape(&stderr));
    let (stdout, _) = parse_output(&record);
    Ended { block: record.clone(), record: json!(record), outcome: Outcome::Done { stdout, stderr }, answers }
}

fn persisted_stdout(rt: &crate::tools::Runtime, output: &ToolOutput) -> Option<String> {
    let result = output.result.as_ref()?;
    if output.is_error || result.get("backgroundTaskId").is_some() {
        return None;
    }
    let close = crate::tools::persist::CLOSE;
    if result.get("persistedOutputPath").is_some() {
        let text = output.blocks.as_ref()?.as_str()?;
        return Some(text[..text.find(close)? + close.len()].to_string());
    }
    let stdout = without_blank_lead(result.get("stdout")?.as_str()?).trim_end();
    let session_id = rt.current_conversation_id().ok()?;
    let id = uuid::Uuid::new_v4().to_string();
    match crate::tools::persist::tool_result(rt, &session_id, "Bash", &id, &json!(stdout))? {
        Value::String(text) if text.starts_with(crate::tools::persist::OPEN) => Some(text),
        _ => None,
    }
}

fn ended(output: Result<ToolOutput, String>, answers: bool, persisted: Option<String>) -> Ended {
    let output = match output {
        Ok(output) => output,
        Err(error) => return output_ended(String::new(), format!("Command failed: {error}"), false, answers),
    };
    let result = output.result.as_ref();
    if result.is_some_and(|result| result.get("backgroundTaskId").is_some()) {
        return output_ended(output.content, String::new(), true, false);
    }
    if !output.is_error {
        let field = |name: &str| result.and_then(|result| result.get(name)).and_then(Value::as_str).unwrap_or("");
        let stderr = field("stderr").trim_start_matches('\n').to_string();
        if let Some(stand_in) = persisted {
            return persisted_ended(&stand_in, stderr, answers);
        }
        let stdout = without_blank_lead(field("stdout")).trim_end();
        let stdout = if stdout.is_empty() { NO_OUTPUT.to_string() } else { stdout.to_string() };
        return output_ended(stdout, stderr, true, answers);
    }
    let content = output.content;
    if let Some(rest) = content.strip_prefix("Exit code ") {
        let printed = rest.split_once('\n').map_or("", |(_, printed)| printed);
        return output_ended(String::new(), printed.to_string(), true, answers);
    }
    if content.starts_with("Failed to start command: ") || content.starts_with("Could not obtain conversation ID") {
        return output_ended(String::new(), format!("Command failed: {content}"), false, answers);
    }
    output_ended(String::new(), content, true, answers)
}

fn mark_background_task_used() {
    let _ = crate::config::transact_global(|root| {
        if root.get("hasUsedBackgroundTask").and_then(serde_json::Value::as_bool) != Some(true) {
            if let Some(object) = root.as_object_mut() {
                object.insert("hasUsedBackgroundTask".into(), serde_json::Value::Bool(true));
            }
        }
        Ok(())
    });
}

impl App {
    pub(super) fn shell_mode_key(&mut self, key: KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if self.history_search.is_none() {
            self.shell_refresh_paths();
            match self.shell.paths.key(key, &self.input.text, self.input.cursor) {
                PathKey::Pass => {}
                PathKey::Used => return true,
                PathKey::Take(text, cursor) => {
                    self.input.set(text);
                    self.input.cursor = cursor;
                    return true;
                }
            }
        }
        if self.shell.run.is_some() && (key.code == KeyCode::Esc || (ctrl && key.code == KeyCode::Char('c'))) {
            self.left_defer_turn_stopped();
            self.interrupt_shell_command();
            return true;
        }
        if ctrl && key.code == KeyCode::Char('b') && crate::tools::task::background_foreground_tasks() > 0 {
            mark_background_task_used();
            return true;
        }
        if self.history_search.is_some() {
            return false;
        }
        let vim_mode = self.vim_enabled.then(|| self.vim.mode());
        if !self.shell.bash {
            let typing = vim_mode.is_none_or(|mode| mode == VimMode::Insert);
            if typing && key.code == KeyCode::Char('!') && !ctrl && !alt && self.input.cursor == 0 {
                self.shell.bash = true;
                return true;
            }
            return false;
        }
        let erase = key.code == KeyCode::Backspace || (ctrl && key.code == KeyCode::Char('u'));
        let escape = key.code == KeyCode::Esc && vim_mode.is_none_or(|mode| mode == VimMode::Normal);
        if self.input.cursor == 0 && (erase || escape || key.code == KeyCode::Delete) {
            self.shell.bash = false;
            return erase;
        }
        if key.code == KeyCode::Tab && !key.modifiers.contains(KeyModifiers::SHIFT) {
            if let Some(command) = self.shell_completion() {
                self.input.set(command);
                return true;
            }
        }
        false
    }

    pub(super) fn prompt_glyph(&self, pointer: Style, loading: bool) -> Span<'static> {
        if self.shell.bash {
            let style = Style::default().fg(self.theme.mode);
            Span::styled("!\u{a0}", if loading { style.add_modifier(Modifier::DIM) } else { style })
        } else {
            Span::styled("❯\u{a0}", pointer)
        }
    }

    pub(super) fn draw_shell_status(&self, f: &mut ratatui::Frame, area: ratatui::layout::Rect) -> bool {
        if !self.shell.bash {
            return false;
        }
        let hint = self.mod_prompt_hint(FOOTER, self.mode.label(), (area.width as usize).saturating_sub(2), false);
        let label = if hint.is_some() { String::new() } else { FOOTER.to_string() };
        self.draw_status_right(f, area, Some((label, String::new(), self.theme.mode)), hint);
        true
    }

    fn shell_history(&self) -> Vec<String> {
        history_commands(self.history.iter().rev().map(|entry| entry.text.as_str()))
    }

    fn shell_completion(&self) -> Option<String> {
        let typed = &self.input.text;
        if self.shell.paths.is_open() || self.input.cursor < typed.chars().count() {
            return None;
        }
        extending_command(&self.shell_history(), typed)
    }

    fn shell_refresh_paths(&mut self) {
        let line = self.shell.bash.then_some(self.input.text.as_str());
        let rt = &self.rt;
        self.shell.paths.refresh(line, self.input.cursor, || rt.cwd());
    }

    pub(super) fn shell_menu_lines(&mut self, area: ratatui::layout::Rect) -> Option<Vec<Line<'static>>> {
        if self.history_search.is_some() {
            return None;
        }
        self.shell_refresh_paths();
        self.shell.paths.lines(area.width as usize, area.height as usize, &self.theme)
    }

    pub(super) fn shell_ghost(&self) -> Option<String> {
        self.shell_completion().map(|command| command[self.input.text.len()..].to_string())
    }

    pub(super) fn shell_paste<'a>(&mut self, text: &'a str) -> std::borrow::Cow<'a, str> {
        use std::borrow::Cow;
        let mut text = if text.contains(['\r', '\t']) {
            Cow::Owned(text.replace("\r\n", "\n").replace('\r', "\n").replace('\t', "    "))
        } else {
            Cow::Borrowed(text)
        };
        if !self.input.text.is_empty() || self.dialog_active() {
            return text;
        }
        if self.shell.bash {
            if text.split('\n').all(|line| line.starts_with("  ") || line.trim().is_empty()) {
                let stripped: Vec<&str> = text.split('\n').map(|line| line.strip_prefix("  ").unwrap_or(line)).collect();
                text = Cow::Owned(stripped.join("\n"));
            }
        } else if text.starts_with("  ! ") {
            let note = super::notifications::Notification::text(
                "copied-shell-command",
                "To run a copied command, type ! before you paste it",
                None,
                super::notifications::Priority::Immediate,
            )
            .timeout(std::time::Duration::from_secs(8));
            self.notifications.add(note, std::time::Instant::now());
        }
        match text.strip_prefix('!') {
            Some(rest) => {
                self.shell.bash = true;
                Cow::Owned(rest.to_string())
            }
            None => text,
        }
    }

    pub(super) fn shell_adopt_input(&mut self) {
        if self.input.text.starts_with('!') {
            without_bang(&mut self.input);
            self.shell.bash = true;
        }
    }

    pub(super) fn shell_history_step(&mut self, up: bool) {
        if self.hist_idx.is_none() {
            self.shell.history_bash = self.shell.bash;
        }
        let bang = |entry: &InputState| entry.text.starts_with('!');
        let target = if !self.shell.history_bash {
            None
        } else if up {
            let below = self.hist_idx.unwrap_or(self.history.len());
            match self.history[..below].iter().rposition(bang) {
                Some(index) => Some(Some(index)),
                None => return,
            }
        } else {
            let Some(current) = self.hist_idx else { return };
            Some(self.history.iter().enumerate().skip(current + 1).find(|(_, entry)| bang(entry)).map(|(index, _)| index))
        };
        if std::mem::take(&mut self.shell.bash) {
            self.input = with_bang(&self.input);
        }
        loop {
            let before = self.hist_idx;
            if up {
                self.history_up();
            } else {
                self.history_down();
            }
            if target.is_none_or(|target| self.hist_idx == target) || self.hist_idx == before {
                break;
            }
        }
        self.shell_adopt_input();
    }

    pub(super) fn submit_shell_line(&mut self) {
        let command = self.input.resolved_text().trim_end().to_string();
        if command.trim().is_empty() {
            return;
        }
        let submitted = std::mem::replace(&mut self.input, InputState::new());
        self.shell.bash = false;
        self.submitted = true;
        self.hist_idx = None;
        self.search_hint_at = None;
        self.history_draft = None;
        self.history_draft_dismissed = None;
        self.commit_cleared_draft();
        self.slash_idx = None;
        self.slash_query.clear();
        let entry = with_bang(&submitted);
        let busy = self.streaming || self.agent.is_some() || self.local_command_running()
            || !self.context_jobs.is_empty() || !self.context_queue.is_empty();
        if busy {
            let id = uuid::Uuid::new_v4().to_string();
            self.shell.queued.push(id.clone());
            self.record_queue_row(super::send_now::QueueRow::Enqueue(&command));
            self.context_queue.push_back(QueuedInput::Local(format!("!{command}"), id, Some(entry)));
            self.repin();
            return;
        }
        self.remember_input_state(&entry);
        self.start_shell_command(command);
    }

    pub(super) fn dequeue_shell_line(&mut self, raw: &str, id: &str, input: Option<&InputState>) -> bool {
        let Some(index) = self.shell.queued.iter().position(|queued| queued == id) else { return false };
        self.shell.queued.remove(index);
        match input {
            Some(input) => self.remember_input_state(input),
            None => self.remember_input(raw),
        }
        self.start_shell_command(raw.strip_prefix('!').unwrap_or(raw).to_string());
        true
    }

    fn start_shell_command(&mut self, command: String) {
        self.shell.last_id += 1;
        let id = self.shell.last_id;
        let tool_use_id = format!("{}:inner", uuid::Uuid::new_v4());
        let running = Outcome::Running { tool_use_id: tool_use_id.clone(), started: std::time::Instant::now() };
        self.items.push(UiItem::Shell(ShellItem { id, command: command.clone(), outcome: running }));
        self.repin();
        let rt = self.rt.clone();
        let tx = self.tx.clone();
        let input = json!({"command": command, "dangerouslyDisableSandbox": true});
        let task = tokio::spawn(async move { crate::tools::bash::execute_typed(rt, input, &tool_use_id, tx).await });
        self.shell.run = Some(Run { id, command, task });
    }

    fn interrupt_shell_command(&mut self) {
        let Some(run) = self.shell.run.take() else { return };
        run.task.abort();
        if self.input.text.is_empty() {
            if let Some(index) = self.items.iter().rposition(|item| matches!(item, UiItem::Shell(item) if item.id == run.id)) {
                self.items.remove(index);
            }
            self.input.set(run.command);
            self.shell.bash = true;
            self.repin();
            return;
        }
        let ended = Ended {
            record: json!([{"type": "text", "text": INTERRUPTED}]),
            block: INTERRUPTED.to_string(),
            outcome: Outcome::Interrupted,
            answers: false,
        };
        self.finish_shell_command(run.id, &run.command, ended);
    }

    pub(super) fn cut_shell_command(&mut self) {
        let Some(run) = self.shell.run.take() else { return };
        run.task.abort();
        if let Some(UiItem::Shell(item)) = self.items.find_mut_rev(|item| matches!(item, UiItem::Shell(item) if item.id == run.id)) {
            item.outcome = Outcome::Interrupted;
        }
        self.repin();
    }

    pub(super) async fn reap_shell_command(&mut self) {
        if !self.shell.run.as_ref().is_some_and(|run| run.task.is_finished()) {
            return;
        }
        let Some(run) = self.shell.run.take() else { return };
        super::frame_clock::changed();
        let output = run.task.await.map_err(|error| error.to_string());
        let persisted = output.as_ref().ok().and_then(|output| persisted_stdout(&self.rt, output));
        self.finish_shell_command(run.id, &run.command, ended(output, answers_commands(), persisted));
    }

    fn finish_shell_command(&mut self, id: u64, command: &str, ended: Ended) {
        let input = input_block(command);
        if let Some(UiItem::Shell(item)) = self.items.find_mut_rev(|item| matches!(item, UiItem::Shell(item) if item.id == id)) {
            item.outcome = ended.outcome;
        }
        self.repin();
        if let Some(error) = self.record_shell_rows(&input, ended.record, !ended.answers) {
            self.push_notice(format!("Could not record the shell command in the session transcript: {error}"));
        }
        if !ended.answers {
            self.context_pending.push_meta(ContentBlock::text(LOCAL_COMMAND_CAVEAT));
            self.context_pending.push(ContentBlock::text(format!("{input}\n")));
            self.context_pending.push(ContentBlock::text(format!("{}\n", ended.block)));
            return;
        }
        self.begin_turn();
        if let Err(error) = self.recover_resume_before_model() {
            self.items.push(UiItem::Error(error.to_string()));
            self.streaming = false;
            self.turn_started = None;
            self.finish_turn_tip();
            return;
        }
        self.rt.journal_push_boundary(crate::classifier::user_entry(&input));
        let message = Message::user_blocks(vec![ContentBlock::text(format!("{input}\n")), ContentBlock::text(ended.block)]);
        self.finish_submission(message, 2, SubmissionOrigin::Slash, Vec::new());
    }

    fn record_shell_rows(&self, input: &str, output: Value, caveat: bool) -> Option<String> {
        let permission_mode = self.rt.policy.lock().ok()?.mode.as_str().to_string();
        let mut guard = self.rt.session.lock().ok()?;
        let session = guard.as_mut()?;
        let prompt_id = uuid::Uuid::new_v4().to_string();
        session.record.prompt_id = Some(prompt_id.clone());
        session.record.next_prompt_id = Some(prompt_id);
        if caveat {
            session.record_hook_stop_user(LOCAL_COMMAND_CAVEAT.trim_end());
        }
        let typed = InteractiveMessageOrigin::Typed { permission_mode: &permission_mode };
        if let Err(error) = session.append_message(&Message::user(input), typed) {
            return Some(error.to_string());
        }
        session.record_interrupted_user(None, output).err().map(|error| error.to_string())
    }
}

fn history_commands<'a>(newest_first: impl Iterator<Item = &'a str>) -> Vec<String> {
    static REF: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"\[(?:Pasted text|Image|\.\.\.Truncated text|\x{2726} Team setup guide) #\d+(?: \+\d+ lines)?\.*\]").expect("valid regex")
    });
    let mut commands: Vec<String> = Vec::new();
    for text in newest_first {
        let Some(command) = text.strip_prefix('!') else { continue };
        if REF.find_iter(text).any(|found| !found.as_str().starts_with("[Image")) {
            continue;
        }
        let command = command.trim();
        if !command.is_empty() && !commands.iter().any(|known| known == command) {
            commands.push(command.to_string());
        }
        if commands.len() >= SHELL_HISTORY {
            break;
        }
    }
    commands
}

fn extending_command(commands: &[String], typed: &str) -> Option<String> {
    if typed.encode_utf16().count() < 2 || typed.trim().is_empty() {
        return None;
    }
    commands.iter().find(|command| command.starts_with(typed) && *command != typed).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escaping_round_trips_through_the_output_row() {
        let stdout = "a < b && c > d &amp;";
        let row = format!("<bash-stdout>{}</bash-stdout><bash-stderr>{}</bash-stderr>", escape(stdout), escape("x<y"));
        assert_eq!(row, "<bash-stdout>a &lt; b &amp;&amp; c &gt; d &amp;amp;</bash-stdout><bash-stderr>x&lt;y</bash-stderr>");
        assert_eq!(parse_output(&row), (stdout.to_string(), "x<y".to_string()));
        assert_eq!(parse_output("<bash-stderr>Command failed: boom</bash-stderr>"), (String::new(), "Command failed: boom".to_string()));
    }

    #[test]
    fn input_tag_reads_only_a_whole_row() {
        assert_eq!(input_tag("<bash-input>ls -la</bash-input>\n"), Some("ls -la"));
        assert_eq!(input_tag("say <bash-input>ls</bash-input>"), None);
    }

    #[test]
    fn a_long_unbracketed_run_becomes_one_paste() {
        let key = |code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE));
        let mut batch: Vec<Event> = (0..801).map(|_| key(KeyCode::Char('a'))).collect();
        batch.insert(400, key(KeyCode::Enter));
        batch.push(Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)));
        assemble_paste_chunks(&mut batch);
        assert_eq!(batch.len(), 2);
        assert!(matches!(&batch[0], Event::Paste(text) if text.len() == 802 && text.contains('\r')));
        let mut short: Vec<Event> = (0..800).map(|_| key(KeyCode::Char('a'))).collect();
        assemble_paste_chunks(&mut short);
        assert_eq!(short.len(), 800);
    }

    #[test]
    fn exit_codes_and_empty_output_record_as_the_reference_does() {
        let failed = ToolOutput::err("Exit code 2\nls: nope");
        let row = ended(Ok(failed), true, None);
        assert_eq!(row.block, "<bash-stdout></bash-stdout><bash-stderr>ls: nope</bash-stderr>");
        assert!(row.answers);
        let mut quiet = ToolOutput::ok("(Bash completed with no output)");
        quiet.result = Some(json!({"stdout": "", "stderr": ""}));
        assert_eq!(ended(Ok(quiet), false, None).block, "<bash-stdout>(Bash completed with no output)</bash-stdout><bash-stderr></bash-stderr>");
        let mut padded = ToolOutput::ok("x");
        padded.result = Some(json!({"stdout": "\n\n  x\n", "stderr": ""}));
        assert_eq!(ended(Ok(padded), true, None).block, "<bash-stdout>  x</bash-stdout><bash-stderr></bash-stderr>");
    }

    #[test]
    fn a_saved_stdout_goes_in_unescaped() {
        let stand_in = "<persisted-output>\nOutput too large (39.1KB). Full output saved to: /t/b1.txt\n\nPreview (first 2KB):\na<b\n...\n</persisted-output>";
        let mut large = ToolOutput::ok("ignored");
        large.result = Some(json!({"stdout": "a<b", "stderr": ""}));
        let row = ended(Ok(large), true, Some(stand_in.to_string()));
        assert_eq!(row.block, format!("<bash-stdout>{stand_in}</bash-stdout><bash-stderr></bash-stderr>"));
        assert!(matches!(row.outcome, Outcome::Done { ref stdout, .. } if stdout.starts_with("\nOutput too large")));
    }

    #[test]
    fn tab_takes_the_newest_earlier_command_the_line_begins() {
        let history = ["!git status", "!git stash  ", "plain prompt", "!cat [Pasted text #1 +3 lines]", "!open [Image #2]", "!git stash", "!"];
        let commands = history_commands(history.iter().rev().copied());
        assert_eq!(commands, ["git stash", "open [Image #2]", "git status"]);
        assert_eq!(extending_command(&commands, "git st").as_deref(), Some("git stash"));
        assert_eq!(extending_command(&commands, "git stat").as_deref(), Some("git status"));
        assert_eq!(extending_command(&commands, "git stash"), None, "the line itself is no completion");
        assert_eq!(extending_command(&commands, "g"), None, "one character is too few");
        assert_eq!(extending_command(&commands, "  "), None);
        assert_eq!(extending_command(&commands, "ca"), None, "a line with pasted text is left out");
    }

    #[tokio::test]
    async fn shell_mode_leads_the_prompt_with_a_bash_border_bang() {
        let cwd = std::env::temp_dir().join(format!("shell-glyph-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        let (mut app, _events) = App::for_test(&cwd);
        let pointer = app.theme.dim_style();
        assert_eq!(app.prompt_glyph(pointer, true), Span::styled("❯\u{a0}", pointer));
        assert!(app.shell_mode_key(KeyEvent::new(KeyCode::Char('!'), KeyModifiers::NONE)));
        let bang = Style::default().fg(app.theme.mode);
        assert_eq!(app.prompt_glyph(Style::default(), false), Span::styled("!\u{a0}", bang));
        assert_eq!(app.prompt_glyph(pointer, true), Span::styled("!\u{a0}", bang.add_modifier(Modifier::DIM)));
        assert!(app.shell_mode_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE)));
        assert_eq!(app.prompt_glyph(Style::default(), false), Span::styled("❯\u{a0}", Style::default()));
        let _ = std::fs::remove_dir_all(&cwd);
    }
}
