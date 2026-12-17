use std::io::{IsTerminal, Write};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use regex::Regex;
use serde_json::{Map, Value};
use bun_width::CharWidth;

use super::markdown::{ansi_color, color, ContextPalette, Theme};
use super::option_list::{self, Item, Row};

const LISTED: usize = 8;
const SUMMARIZED: usize = 8;
const SUMMARY_ROWS: usize = 2;
const PATH_ROWS: usize = 3;
const CHOICE_ROWS: usize = 3;
const GUTTER: i64 = 4;
const TAB: &str = "    ";
const FRESH: Duration = Duration::from_millis(250);
const DOUBLE_PRESS: Duration = Duration::from_millis(800);
const REPLACEMENT: &str = "\u{fffd}";

const HEADER: &str = "Not accepted for cloud sessions yet: ";
const ACCEPT_LABEL: &str = "Accept this version for cloud sessions";
const LATER_LABEL: &str = "Decide later";
const ENLARGE: &str = "Enlarge the terminal (or reduce the font size) and run claude apply-project-settings again to see the whole change before accepting.";
const DIFF_UNAVAILABLE: &str = "The difference could not be computed, so this cannot be accepted here. Compare the file with what you expect yourself.";

pub(crate) struct Entry {
    pub path: String,
    pub current: Option<String>,
    pub proposed: String,
    pub note: &'static str,
}

pub(crate) enum Outcome {
    Applied,
    Conflict,
    Redirected,
    NotWritable,
    Tampered,
    Blocked,
}

fn outcome_text(outcome: &Outcome) -> &'static str {
    match outcome {
        Outcome::Applied => "Accepted. Cloud sessions use this version from the next time this computer starts serving one. A session that is using this computer now keeps the version it started with.",
        Outcome::Conflict => "The file, or what you last accepted, changed while you were looking, so nothing was accepted. Run claude apply-project-settings again to see it as it is now.",
        Outcome::Redirected => "The path no longer leads to the file it did when this was shown, so nothing was accepted.",
        Outcome::NotWritable => "This computer's record of what you accept could not be written, so nothing was accepted.",
        Outcome::Tampered => "The copy shown to your ConfigChange hooks changed while they ran, so nothing was accepted.",
        Outcome::Blocked => "A ConfigChange hook blocked this change (hooks are shown a copy of the new content), so nothing was accepted. The file itself was not touched.",
    }
}

type Cell = (String, Style);

pub(crate) struct Screen {
    theme: Theme,
    grid: Vec<Vec<Cell>>,
    caret: Option<usize>,
    at: (usize, usize),
}

impl Screen {
    pub(crate) fn open() -> Screen {
        let _ = crossterm::terminal::enable_raw_mode();
        let theme = Theme::for_name(&crate::config::global_theme().unwrap_or_else(|| "dark".into()));
        Screen { theme, grid: Vec::new(), caret: None, at: (0, 0) }
    }

    pub(crate) fn open_themed(theme: &str) -> Screen {
        let _ = crossterm::terminal::enable_raw_mode();
        Screen { theme: Theme::for_name(theme), grid: Vec::new(), caret: None, at: (0, 0) }
    }

    pub(crate) fn theme(&self) -> &Theme {
        &self.theme
    }

    pub(crate) fn show(&mut self, lines: &[Line<'static>], caret: Option<usize>) {
        let (cols, rows) = crossterm::terminal::size().map(|(c, r)| (c as usize, r as usize)).unwrap_or((80, 24));
        self.draw(lines, caret, cols, rows);
    }

    pub(crate) fn review(&mut self, entries: &[Entry], own: bool, accept: &mut dyn FnMut(usize) -> Result<Outcome, String>) -> Option<String> {
        let mut review = Review::new(entries, own);
        loop {
            let (cols, rows) = crossterm::terminal::size().map(|(c, r)| (c as usize, r as usize)).unwrap_or((80, 24));
            let (lines, caret) = review.frame(&self.theme, cols, rows);
            self.draw(&lines, caret, cols, rows);
            let ready = match review.deadline() {
                Some(at) => event::poll(at.saturating_duration_since(Instant::now())).unwrap_or(false),
                None => true,
            };
            if !ready {
                review.tick(Instant::now());
                continue;
            }
            match event::read() {
                Ok(Event::Key(key)) if key.kind != KeyEventKind::Release => match review.key(key, cols, rows) {
                    Step::Continue => {}
                    Step::Done(line) => return line,
                    Step::Accept(index) => {
                        let (lines, caret) = review.frame(&self.theme, cols, rows);
                        self.draw(&lines, caret, cols, rows);
                        return Some(review.accepted(accept(index)));
                    }
                },
                Ok(_) => {}
                Err(_) => return None,
            }
        }
    }

    pub(crate) fn close(self) {
        let mut out = std::io::stdout();
        let _ = out.write_all(b"\x1b[?25h");
        let _ = out.flush();
        let _ = crossterm::terminal::disable_raw_mode();
        if self.caret.is_none() {
            println!();
        }
    }

    fn draw(&mut self, lines: &[Line<'static>], caret: Option<usize>, cols: usize, rows: usize) {
        let cut = lines.len().saturating_sub(rows.max(1));
        let caret = caret.and_then(|row| row.checked_sub(cut));
        let grid: Vec<Vec<Cell>> = lines[cut..].iter().map(|line| cells(line, cols)).collect();
        if grid == self.grid && caret == self.caret && !grid.is_empty() {
            return;
        }
        let previous = std::mem::take(&mut self.grid);
        let mut out = String::from("\x1b[?25l");
        let mut pen: Option<Style> = None;
        let blank: Cell = (" ".into(), Style::default());
        for (row, line) in grid.iter().enumerate() {
            let Some(old) = previous.get(row) else {
                let mut row_pen: Option<Style> = None;
                for (col, (glyph, style)) in line.iter().enumerate() {
                    let hidden = glyph == " " && !shows_on_space(*style) && (*style == Style::default() || row_pen == Some(*style));
                    if glyph.is_empty() || hidden {
                        continue;
                    }
                    self.put(&mut out, &mut pen, row, col, glyph, *style);
                    row_pen = Some(*style);
                }
                continue;
            };
            for col in 0..line.len().max(old.len()) {
                let new = line.get(col).unwrap_or(&blank);
                let changed = old.get(col).unwrap_or(&blank) != new
                    || line.get(col + 1).is_some_and(|next| next.0.is_empty() && old.get(col + 1) != Some(next));
                if changed && !new.0.is_empty() {
                    self.put(&mut out, &mut pen, row, col, &new.0, new.1);
                }
            }
        }
        if pen.take().is_some() {
            out.push_str("\x1b[0m");
        }
        if grid.len() < previous.len() {
            self.go(&mut out, grid.len(), 0);
            out.push_str("\x1b[J");
        }
        let last = grid.len().saturating_sub(1);
        match caret {
            Some(row) => self.go(&mut out, row, 2),
            None => {
                let end = grid.get(last).map_or(0, Vec::len);
                self.go(&mut out, last, end);
            }
        }
        let mut stdout = std::io::stdout();
        let _ = stdout.write_all(out.as_bytes());
        let _ = stdout.flush();
        self.grid = grid;
        self.caret = caret;
    }

    fn put(&mut self, out: &mut String, pen: &mut Option<Style>, row: usize, col: usize, glyph: &str, style: Style) {
        if row > self.at.0 && pen.is_some() {
            // A line feed that scrolls fills the new row with the pen's
            // background.
            out.push_str("\x1b[0m");
            *pen = None;
        }
        self.go(out, row, col);
        if *pen != Some(style) {
            out.push_str(&sgr(style));
            *pen = Some(style);
        }
        out.push_str(glyph);
        self.at.1 += glyph.chars().map(|ch| ch.width().unwrap_or(0)).sum::<usize>().max(1);
    }

    fn go(&mut self, out: &mut String, row: usize, col: usize) {
        if row < self.at.0 {
            out.push_str(&format!("\x1b[{}A", self.at.0 - row));
            self.at.0 = row;
        }
        while self.at.0 < row {
            out.push_str("\r\n");
            self.at = (self.at.0 + 1, 0);
        }
        if self.at.1 != col {
            out.push('\r');
            if col > 0 {
                out.push_str(&format!("\x1b[{col}C"));
            }
            self.at.1 = col;
        }
    }
}

fn cells(line: &Line<'static>, cols: usize) -> Vec<Cell> {
    let mut out = Vec::new();
    for span in &line.spans {
        for ch in span.content.chars() {
            let width = ch.width().unwrap_or(0);
            if width == 0 {
                if let Some(last) = out.last_mut().filter(|cell: &&mut Cell| !cell.0.is_empty()) {
                    last.0.push(ch);
                }
                continue;
            }
            if out.len() + width > cols {
                return out;
            }
            out.push((ch.to_string(), span.style));
            if width == 2 {
                out.push((String::new(), span.style));
            }
        }
    }
    out
}

fn shows_on_space(style: Style) -> bool {
    style.bg.is_some_and(|bg| bg != Color::Reset) || style.add_modifier.intersects(Modifier::UNDERLINED | Modifier::REVERSED | Modifier::CROSSED_OUT)
}

fn sgr(style: Style) -> String {
    let mut codes = vec!["0".to_string()];
    for (modifier, code) in [
        (Modifier::BOLD, "1"),
        (Modifier::DIM, "2"),
        (Modifier::ITALIC, "3"),
        (Modifier::UNDERLINED, "4"),
        (Modifier::REVERSED, "7"),
        (Modifier::CROSSED_OUT, "9"),
    ] {
        if style.add_modifier.contains(modifier) {
            codes.push(code.into());
        }
    }
    let paint = |color: Color, base: u8| -> Option<String> {
        let named = |offset: u8, bright: bool| Some(format!("{}", if bright { base + 60 + offset } else { base + offset }));
        match color {
            Color::Reset => None,
            Color::Black => named(0, false),
            Color::Red => named(1, false),
            Color::Green => named(2, false),
            Color::Yellow => named(3, false),
            Color::Blue => named(4, false),
            Color::Magenta => named(5, false),
            Color::Cyan => named(6, false),
            Color::Gray => named(7, false),
            Color::DarkGray => named(0, true),
            Color::LightRed => named(1, true),
            Color::LightGreen => named(2, true),
            Color::LightYellow => named(3, true),
            Color::LightBlue => named(4, true),
            Color::LightMagenta => named(5, true),
            Color::LightCyan => named(6, true),
            Color::White => named(7, true),
            Color::Indexed(index) => Some(format!("{};5;{index}", base + 8)),
            Color::Rgb(r, g, b) => Some(format!("{};2;{r};{g};{b}", base + 8)),
        }
    };
    codes.extend(style.fg.and_then(|color| paint(color, 30)));
    codes.extend(style.bg.and_then(|color| paint(color, 40)));
    format!("\x1b[{}m", codes.join(";"))
}

#[derive(Clone, Copy, PartialEq)]
enum Choice {
    Accept,
    Later,
}

enum Step {
    Continue,
    Done(Option<String>),
    Accept(usize),
}

struct Open {
    index: usize,
    focus: Choice,
    diff: Diff,
}

struct Diff {
    hunks: Vec<Vec<String>>,
    unavailable: bool,
    summary: Vec<String>,
    hidden: usize,
}

struct Review<'a> {
    entries: &'a [Entry],
    own: bool,
    open: Option<Open>,
    cursor: usize,
    scroll: option_list::Scroll,
    opened: Instant,
    refused: Option<Instant>,
    settle: Option<Instant>,
    armed: [Option<Instant>; 2],
    pending: Option<&'static str>,
    offered: bool,
    busy: bool,
}

impl<'a> Review<'a> {
    fn new(entries: &'a [Entry], own: bool) -> Review<'a> {
        let now = Instant::now();
        let mut review = Review { entries, own, open: None, cursor: 0, scroll: option_list::Scroll::default(), opened: now, refused: None, settle: None, armed: [None, None], pending: None, offered: false, busy: false };
        if entries.len() == 1 {
            review.show(0, now);
        }
        review
    }

    fn show(&mut self, index: usize, now: Instant) {
        let entry = &self.entries[index];
        self.opened = now;
        self.settle = Some(now + FRESH);
        self.open = Some(Open { index, focus: Choice::Later, diff: diff_of(entry) });
    }

    fn deadline(&self) -> Option<Instant> {
        [self.settle, self.armed[0], self.armed[1]].into_iter().flatten().min()
    }

    fn tick(&mut self, now: Instant) {
        if self.settle.is_some_and(|at| at <= now) {
            self.settle = None;
            if let Some(open) = self.open.as_mut() {
                open.focus = Choice::Later;
            }
        }
        for armed in &mut self.armed {
            if armed.is_some_and(|at| at <= now) {
                *armed = None;
                self.pending = None;
            }
        }
    }

    fn key(&mut self, key: KeyEvent, cols: usize, rows: usize) -> Step {
        let now = Instant::now();
        self.tick(now);
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('d')) {
            let which = usize::from(key.code == KeyCode::Char('d'));
            if self.armed[which].is_some() {
                return Step::Done(None);
            }
            self.armed[which] = Some(now + DOUBLE_PRESS);
            self.pending = Some(if which == 0 { "Ctrl-C" } else { "Ctrl-D" });
            return Step::Continue;
        }
        let up = matches!(key.code, KeyCode::Up | KeyCode::Char('k')) && !ctrl || ctrl && key.code == KeyCode::Char('p');
        let down = matches!(key.code, KeyCode::Down | KeyCode::Char('j')) && !ctrl || ctrl && key.code == KeyCode::Char('n');
        if self.open.is_none() {
            let shown = self.entries.len().min(LISTED);
            let Some(key) = option_list::read_key(shown + 1, &self.scroll, &mut self.cursor, key) else { return Step::Continue };
            match key.code {
                _ if up => self.cursor = self.cursor.saturating_sub(1),
                _ if down => self.cursor = (self.cursor + 1).min(shown),
                KeyCode::Home => self.cursor = 0,
                KeyCode::End => self.cursor = shown,
                KeyCode::PageUp | KeyCode::PageDown => {
                    let (list, visible) = self.list_rows(cols.saturating_sub(4).max(8), rows);
                    self.cursor = option_list::page(&list, self.cursor, visible, key.code == KeyCode::PageDown, false, &self.scroll);
                }
                KeyCode::Enter if self.cursor < shown => self.show(self.cursor, now),
                KeyCode::Enter | KeyCode::Esc => return Step::Done(None),
                _ => {}
            }
            return Step::Continue;
        }
        let Some(open) = self.open.as_mut() else { return Step::Continue };
        let choices: Vec<Choice> = if self.offered { vec![Choice::Accept, Choice::Later] } else { vec![Choice::Later] };
        let at = choices.iter().position(|choice| *choice == open.focus).unwrap_or(choices.len() - 1);
        let chosen = match key.code {
            _ if up => {
                open.focus = choices[(at + choices.len() - 1) % choices.len()];
                return Step::Continue;
            }
            _ if down => {
                open.focus = choices[(at + 1) % choices.len()];
                return Step::Continue;
            }
            KeyCode::Home | KeyCode::PageUp => {
                open.focus = choices[0];
                return Step::Continue;
            }
            KeyCode::End | KeyCode::PageDown => {
                open.focus = choices[choices.len() - 1];
                return Step::Continue;
            }
            KeyCode::Enter => choices[at],
            KeyCode::Esc => Choice::Later,
            _ => return Step::Continue,
        };
        if now.duration_since(self.opened) < FRESH || self.refused.is_some_and(|at| now.duration_since(at) < FRESH) {
            self.refused = Some(now);
            if self.settle.is_none() {
                open.focus = Choice::Later;
            }
            self.settle = Some(now + FRESH);
            return Step::Continue;
        }
        match chosen {
            Choice::Later if self.entries.len() == 1 => {
                let label = file_label(&self.entries[open.index].path);
                Step::Done(Some(format!("Left as it is. Cloud sessions keep the version you accepted before. {label}")))
            }
            Choice::Later => {
                self.open = None;
                self.cursor = 0;
                Step::Continue
            }
            Choice::Accept => {
                self.busy = true;
                Step::Accept(open.index)
            }
        }
    }

    fn accepted(&self, result: Result<Outcome, String>) -> String {
        let index = self.open.as_ref().map_or(0, |open| open.index);
        let label = file_label(&self.entries[index].path);
        match result {
            Ok(outcome) => format!("{} {label}", outcome_text(&outcome)),
            Err(message) => {
                let message = cut(&QUOTES.replace_all(&plain(&message), "'"), 120, 1).0.into_iter().next().unwrap_or_default();
                format!("Could not accept, so nothing was accepted: \"{message}\" {label}")
            }
        }
    }

    fn footer(&self, open: bool) -> String {
        match self.pending {
            Some(key) => format!("Press {key} again to close"),
            None if open => "Enter to choose \u{b7} Esc to decide later".into(),
            None => "Enter to open \u{b7} Esc to close".into(),
        }
    }

    fn frame(&mut self, theme: &Theme, cols: usize, rows: usize) -> (Vec<Line<'static>>, Option<usize>) {
        let width = cols.saturating_sub(4).max(8);
        let (blocks, focus) = if self.open.is_some() { self.detail(theme, width, rows) } else { self.list(theme, width, rows) };
        let mut out = vec![Line::default(), Line::from(Span::styled("\u{2500}".repeat(cols), Style::default().fg(theme.suggestion)))];
        let mut caret = None;
        for (index, block) in blocks.into_iter().enumerate() {
            if index > 0 {
                out.push(Line::default());
            }
            for (row, line) in block.into_iter().enumerate() {
                if focus == Some((index, row)) {
                    caret = Some(out.len());
                }
                let mut spans = vec![Span::raw("  ")];
                spans.extend(line.spans);
                out.push(Line::from(spans));
            }
        }
        (out, caret)
    }

    fn list_title(&self) -> String {
        let count = self.entries.len();
        format!(
            "{count} {}settings {} not what you accepted for cloud sessions",
            if self.own { "" } else { "project " },
            if count == 1 { "file is" } else { "files are" }
        )
    }

    fn list_intro(&self) -> &'static str {
        if self.own {
            "Cloud sessions that use this computer keep the version of each file that you last accepted. A cloud session runs commands here, so look at each change before you accept it. Nothing changes until you do."
        } else {
            "Cloud sessions that use this computer keep the version of each file that you last accepted. A cloud session can write to this folder, so look at each change before you accept it. Nothing changes until you do."
        }
    }

    fn list_more(&self) -> Option<String> {
        let more = self.entries.len().saturating_sub(LISTED);
        (more > 0).then(|| format!("+{more} more not listed; review these first"))
    }

    fn list_rows(&self, width: usize, rows: usize) -> (Vec<Row>, usize) {
        let room = width as i64 - 4;
        let mut list: Vec<Row> = self.entries[..self.entries.len().min(LISTED)]
            .iter()
            .map(|entry| {
                Row::Item(Item {
                    label: cut(&display_path(&entry.path), room, 1).0.into_iter().next().unwrap_or_default(),
                    description: cut(entry.note, room, 1).0.into_iter().next(),
                    ..Item::default()
                })
            })
            .collect();
        list.push(Row::Item(Item { label: "Done".into(), ..Item::default() }));
        let text_rows = |text: &str| option_list::wrap(text, width).len();
        let chrome = 2
            + text_rows(&self.list_title())
            + 1
            + text_rows(self.list_intro())
            + 1
            + self.list_more().map_or(0, |more| 1 + text_rows(&more))
            + 1
            + text_rows(&self.footer(false));
        (list, option_list::visible_rows(rows, chrome, false))
    }

    fn list(&self, theme: &Theme, width: usize, rows: usize) -> (Vec<Vec<Line<'static>>>, Option<(usize, usize)>) {
        let dim = theme.dim_style();
        let (list, visible) = self.list_rows(width, rows);
        let rendered = option_list::render(&list, self.cursor, false, visible, width, theme, Style::default().fg(theme.suggestion), &self.scroll);
        let focused = rendered.iter().position(|line| line.spans.first().is_some_and(|span| span.content == "\u{276f}"));
        let mut blocks = vec![
            text(&self.list_title(), width, Style::default().add_modifier(Modifier::BOLD)),
            text(self.list_intro(), width, dim),
            rendered,
        ];
        if let Some(more) = self.list_more() {
            blocks.push(text(&more, width, dim));
        }
        blocks.push(text(&self.footer(false), width, dim));
        (blocks, focused.map(|row| (2, row)))
    }

    fn detail(&mut self, theme: &Theme, width: usize, rows: usize) -> (Vec<Vec<Line<'static>>>, Option<(usize, usize)>) {
        let footer = self.footer(true);
        let Some(open) = self.open.as_ref() else { return (Vec::new(), None) };
        let entry = &self.entries[open.index];
        let diff = &open.diff;
        let dim = theme.dim_style();
        let warning = Style::default().fg(theme.warning);
        let path = display_path(&entry.path);
        let (head, head_cut) = cut(&path, width as i64 - HEADER.len() as i64, PATH_ROWS);
        let summary: Vec<Vec<String>> = diff.summary.iter().take(SUMMARIZED).map(|line| cut(&plain(line), width as i64 - 2, SUMMARY_ROWS).0).collect();
        let unlisted = diff.summary.len() - summary.len();
        let unlisted_note = if unlisted > 0 {
            format!("+{unlisted} more top-level {} changed, not listed; the diff below has them", plural(unlisted, "key", "keys"))
        } else {
            String::new()
        };
        let hidden = diff.hidden;
        let hidden_warning = if hidden > 0 {
            format!(
                "{hidden} {} in this file {} not plain ASCII (such characters may not display as written, or may look like others; controls show here as \u{fffd}). Compare the file yourself before accepting; what you accept is the file as written.",
                plural(hidden, "character", "characters"),
                plural(hidden, "is", "are")
            )
        } else {
            String::new()
        };
        let blocked = if diff.unavailable { DIFF_UNAVAILABLE } else { "" };
        let viewable = blocked.is_empty();
        let accept_warning = if viewable && hidden > 0 {
            format!("Accepting applies {hidden} {} that {} not plain ASCII", plural(hidden, "character", "characters"), plural(hidden, "is", "are"))
        } else {
            String::new()
        };
        let text_rows = |text: &str| if text.is_empty() { 0 } else { option_list::wrap(text, width).len() };
        let block = |rows: usize| if rows > 0 { rows + 1 } else { 0 };
        let changed: usize = diff.hunks.iter().map(Vec::len).sum();
        let chrome = CHOICE_ROWS
            + 2
            + block(head.len() + text_rows(entry.note))
            + block(summary.iter().map(Vec::len).sum::<usize>() + text_rows(&unlisted_note))
            + block(text_rows(&hidden_warning))
            + block(text_rows(&accept_warning))
            + block(0)
            + text_rows(&format!(
                "+{changed} more changed lines are not shown; the path is too long to show whole; the file it points to is too long to show whole \u{2014} {ENLARGE}"
            ))
            + block(3);
        let (shown, unshown) = if viewable { fit(&diff.hunks, rows.saturating_sub(chrome) as i64, width as i64 - GUTTER) } else { (Vec::new(), 0) };
        let whole_path = keeps_all(&collapse(&replace_hidden(&tildify(&entry.path), REPLACEMENT)), &path);
        let mut cuts = Vec::new();
        if unshown > 0 {
            cuts.push(format!("{unshown} more changed {} {} not shown", plural(unshown, "line", "lines"), plural(unshown, "is", "are")));
        }
        if head_cut > 0 || !whole_path {
            cuts.push("the path is too long to show whole".to_string());
        }
        let enlarge = if viewable && !cuts.is_empty() { format!("+{} \u{2014} {ENLARGE}", cuts.join("; ")) } else { String::new() };
        let offered = viewable && cuts.is_empty();

        let bold = Style::default().add_modifier(Modifier::BOLD);
        let mut first = prefixed(HEADER, &head, bold);
        first.extend(text(entry.note, width, dim));
        let mut blocks = vec![first];
        if !summary.is_empty() {
            let mut lines: Vec<Line<'static>> = summary.iter().flat_map(|rows| prefixed("\u{b7} ", rows, Style::default())).collect();
            if !unlisted_note.is_empty() {
                lines.extend(text(&unlisted_note, width, dim));
            }
            blocks.push(lines);
        }
        if !hidden_warning.is_empty() {
            blocks.push(text(&hidden_warning, width, warning));
        }
        if viewable {
            let mut lines = Vec::new();
            for (index, group) in shown.iter().enumerate() {
                if index > 0 {
                    lines.push(Line::from(Span::styled("\u{2502} ...", dim)));
                }
                for (marker, rows) in group {
                    lines.extend(diff_rows(*marker, rows, theme));
                }
            }
            if !enlarge.is_empty() {
                lines.extend(text(&enlarge, width, warning));
            }
            blocks.push(lines);
        } else {
            blocks.push(text(blocked, width, warning));
        }
        if offered && !accept_warning.is_empty() {
            blocks.push(text(&accept_warning, width, warning));
        }
        let accent = Style::default().fg(theme.suggestion);
        let success = Style::default().fg(theme.success);
        let choices: &[(Choice, &str)] = if offered { &[(Choice::Accept, ACCEPT_LABEL), (Choice::Later, LATER_LABEL)] } else { &[(Choice::Later, LATER_LABEL)] };
        let focus = (!self.busy).then(|| (blocks.len(), choices.iter().position(|(choice, _)| *choice == open.focus).unwrap_or(0)));
        blocks.push(
            choices
                .iter()
                .map(|(choice, label)| {
                    if self.busy && *choice == Choice::Accept {
                        Line::from(vec![Span::raw("  "), Span::styled(label.to_string(), success), Span::raw(" "), Span::styled("\u{2714}", success)])
                    } else if !self.busy && *choice == open.focus {
                        Line::from(vec![Span::styled("\u{276f}", accent), Span::raw(" "), Span::styled(label.to_string(), accent)])
                    } else {
                        Line::from(vec![Span::raw("  "), Span::raw(label.to_string())])
                    }
                })
                .collect(),
        );
        blocks.push(text(&footer, width, dim));
        if !offered {
            if let Some(open) = self.open.as_mut() {
                open.focus = Choice::Later;
            }
        }
        self.offered = offered;
        (blocks, focus)
    }
}

use crate::util::plural;

fn text(text: &str, width: usize, style: Style) -> Vec<Line<'static>> {
    option_list::wrap(text, width).into_iter().map(|row| Line::from(Span::styled(row, style))).collect()
}

fn prefixed(first: &str, rows: &[String], style: Style) -> Vec<Line<'static>> {
    rows.iter()
        .enumerate()
        .map(|(index, row)| {
            let lead = if index == 0 { first.to_string() } else { " ".repeat(first.encode_utf16().count()) };
            Line::from(Span::styled(format!("{lead}{row}"), style))
        })
        .collect()
}

fn diff_rows(marker: char, rows: &[String], theme: &Theme) -> Vec<Line<'static>> {
    let dim = theme.dim_style();
    let body = match marker {
        '+' => Style::default().bg(diff_background(theme, true)),
        '-' => Style::default().bg(diff_background(theme, false)),
        _ => dim,
    };
    rows.iter()
        .enumerate()
        .map(|(index, row)| {
            let lead = if index == 0 { marker } else { ' ' };
            Line::from(vec![Span::styled("\u{2502}", dim), Span::styled(format!("{lead} {row}"), body)])
        })
        .collect()
}

fn diff_background(theme: &Theme, added: bool) -> Color {
    let rgb = |(r, g, b): (u8, u8, u8)| {
        if crate::daemon_client::claude_color_level(std::io::stdout().is_terminal()) >= 3 { Color::Rgb(r, g, b) } else { color(r, g, b) }
    };
    let pick = |a: (u8, u8, u8), r: (u8, u8, u8)| if added { a } else { r };
    match theme.context_palette {
        ContextPalette::Dark => rgb(pick((34, 92, 43), (122, 41, 54))),
        ContextPalette::Light => rgb(pick((105, 219, 124), (255, 168, 180))),
        ContextPalette::DarkDaltonized => rgb(pick((0, 68, 102), (102, 0, 0))),
        ContextPalette::LightDaltonized => rgb(pick((153, 204, 255), (255, 204, 204))),
        ContextPalette::DarkAnsi | ContextPalette::LightAnsi => ansi_color(if added { "green" } else { "red" }),
    }
}

fn file_label(path: &str) -> String {
    format!("File: \"{}\"", tail(&QUOTES.replace_all(&display_path(path), "'"), 60))
}

static QUOTES: LazyLock<Regex> = LazyLock::new(|| Regex::new("[\"\u{ab}\u{bb}\u{201c}-\u{201f}\u{2033}\u{2036}\u{301d}-\u{301f}\u{ff02}]").expect("quotes"));
static HIDDEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[\x00-\x08\x0a-\x1f\x7f-\x{9f}\x{2028}\x{2029}\x{2800}\p{Cf}\p{Default_Ignorable_Code_Point}]").expect("hidden characters")
});
static MARK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\p{M}").expect("marks"));
static NONSPACING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\p{Mn}\p{Me}]").expect("nonspacing marks"));
static ELLIPSIS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\x{2026} \[\+\d+ graphemes\]").expect("grapheme ellipsis"));
static SPACES: LazyLock<Regex> = LazyLock::new(|| Regex::new(" +").expect("spaces"));

fn units(ch: char) -> usize {
    if (ch as u32) < 0x80 { 1 } else { 2 }
}

fn chunk_rows(text: &str, width: usize) -> Vec<String> {
    let mut rows = Vec::new();
    let mut row = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let w = units(ch);
        if used + w > width && !row.is_empty() {
            rows.push(std::mem::take(&mut row));
            used = 0;
        }
        row.push(ch);
        used += w;
    }
    rows.push(row);
    rows
}

fn cut(text: &str, width: i64, max: usize) -> (Vec<String>, usize) {
    let rows = chunk_rows(text, width.max(1) as usize);
    if rows.len() <= max {
        return (rows, 0);
    }
    let total = text.chars().count();
    let mut kept = rows[..max].to_vec();
    let suffix = format!(" \u{2026} (+{total} chars)").encode_utf16().count() as i64 + 1;
    let last = chunk_rows(&kept[max - 1], (width - suffix).max(1) as usize).into_iter().next().unwrap_or_default();
    kept[max - 1] = last.clone();
    let left = total - kept.iter().map(|row| row.chars().count()).sum::<usize>();
    kept[max - 1] = format!("{last} \u{2026} (+{left} chars)");
    (kept, left)
}

fn tail(text: &str, budget: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut used = 0;
    let mut start = chars.len();
    while start > 0 {
        let w = units(chars[start - 1]);
        if used + w > budget {
            break;
        }
        used += w;
        start -= 1;
    }
    if start == 0 { text.to_string() } else { format!("\u{2026}{}", chars[start..].iter().collect::<String>()) }
}

pub(crate) fn tildify(path: &str) -> String {
    let Some(home) = crate::platform::home_dir().map(|home| home.to_string_lossy().into_owned()) else { return path.to_string() };
    if path == home {
        "~".into()
    } else if let Some(rest) = path.strip_prefix(&format!("{home}/")) {
        format!("~/{rest}")
    } else {
        path.to_string()
    }
}

fn replace_hidden(text: &str, tab: &str) -> String {
    HIDDEN.replace_all(text, REPLACEMENT).replace('\t', tab)
}

fn zero_width(ch: char) -> bool {
    let mut buf = [0; 4];
    MARK.is_match(ch.encode_utf8(&mut buf)) || matches!(ch, '\u{fe0e}' | '\u{fe0f}' | '\u{180b}'..='\u{180f}') || ch.width().unwrap_or(0) == 0
}

fn limit_stacks(text: &str) -> String {
    let mut out = String::new();
    let mut run = 0;
    let mut dropped = false;
    for ch in text.chars() {
        if ch == '\n' || !zero_width(ch) {
            if dropped {
                out.push_str(REPLACEMENT);
                dropped = false;
            }
            out.push(ch);
            run = 0;
        } else if run < 8 {
            out.push(ch);
            run += 1;
        } else {
            dropped = true;
        }
    }
    if dropped {
        out.push_str(REPLACEMENT);
    }
    out
}

fn visible(text: &str, tab: &str) -> String {
    limit_stacks(&replace_hidden(text, tab))
}

fn collapse(text: &str) -> String {
    SPACES.replace_all(text, " ").into_owned()
}

fn display_path(path: &str) -> String {
    collapse(&visible(&tildify(path), REPLACEMENT))
}

fn plain(text: &str) -> String {
    collapse(&visible(text, REPLACEMENT))
}

fn keeps_all(raw: &str, shown: &str) -> bool {
    let nonspacing = |ch: char| {
        let mut buf = [0; 4];
        NONSPACING.is_match(ch.encode_utf8(&mut buf)) && ch.width().unwrap_or(0) == 0
    };
    let count = |text: &str, keep: &dyn Fn(char) -> bool| text.chars().filter(|ch| keep(*ch)).count();
    let spacing = |ch: char| !nonspacing(ch);
    let stacked = |ch: char| zero_width(ch) && !nonspacing(ch);
    count(shown, &spacing) >= count(raw, &spacing)
        && count(shown, &stacked) == count(raw, &stacked)
        && (!ELLIPSIS.is_match(shown) || ELLIPSIS.is_match(raw))
}

fn unusual(text: &str, path: bool) -> usize {
    text.chars().filter(|ch| (*ch as u32) >= 0x7f || ((*ch as u32) < 0x20 && (path || !matches!(ch, '\t' | '\n')))).count()
}

fn diff_of(entry: &Entry) -> Diff {
    let old = entry.current.as_deref().unwrap_or("");
    let limits = crate::jsdiff::Limits { max_edit_length: None, timeout: Some(Duration::from_secs(5)) };
    let hunks: Vec<Vec<String>> = crate::jsdiff::structured_patch(old, &entry.proposed, 3, limits)
        .unwrap_or_default()
        .into_iter()
        .map(|hunk| hunk.lines)
        .collect();
    let summary = summarize(entry.current.as_deref(), &entry.proposed);
    let hidden = unusual(&entry.path, true) + unusual(&entry.proposed, false) + summary.iter().map(|line| unusual(line, true)).sum::<usize>();
    Diff { unavailable: hunks.is_empty() && old != entry.proposed, hunks, summary, hidden }
}

fn fit(hunks: &[Vec<String>], budget: i64, width: i64) -> (Vec<Vec<(char, Vec<String>)>>, usize) {
    let mut shown = Vec::new();
    let mut left = budget;
    let mut hidden = 0;
    let mut full = false;
    for hunk in hunks {
        if full {
            hidden += hunk.len();
            continue;
        }
        if !shown.is_empty() {
            left -= 1;
        }
        let mut lines = Vec::new();
        for line in hunk {
            if full {
                hidden += 1;
                continue;
            }
            let mut chars = line.chars();
            let marker = chars.next().unwrap_or(' ');
            let raw: String = chars.collect();
            let shown_text = visible(&raw, TAB);
            let rows = chunk_rows(&shown_text, width.max(0) as usize);
            if rows.len() as i64 <= left && keeps_all(&replace_hidden(&raw, TAB), &shown_text) {
                left -= rows.len() as i64;
                lines.push((if matches!(marker, '+' | '-') { marker } else { ' ' }, rows));
            } else {
                full = true;
                hidden += 1;
            }
        }
        if !lines.is_empty() {
            shown.push(lines);
        }
    }
    (shown, hidden)
}

pub(crate) fn normalize_text(text: &str) -> String {
    text.strip_prefix('\u{feff}').unwrap_or(text).replace("\r\n", "\n")
}

pub(crate) fn js_ordered(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let index = |key: &str| key.parse::<u32>().is_ok_and(|n| n < u32::MAX && n.to_string() == key);
            let (mut numeric, named): (Vec<_>, Vec<_>) = map.into_iter().partition(|(key, _)| index(key));
            numeric.sort_by_key(|(key, _)| key.parse::<u32>().unwrap_or(0));
            Value::Object(numeric.into_iter().chain(named).map(|(key, value)| (key, js_ordered(value))).collect())
        }
        Value::Array(items) => Value::Array(items.into_iter().map(js_ordered).collect()),
        other => other,
    }
}

fn summarize(old: Option<&str>, new: &str) -> Vec<String> {
    let object = |text: Option<&str>| -> Option<Map<String, Value>> {
        let Some(text) = text else { return Some(Map::new()) };
        match serde_json::from_str::<Value>(&normalize_text(text)).map(js_ordered) {
            Ok(Value::Object(map)) => Some(map),
            _ => None,
        }
    };
    let (before, after) = (object(old), object(Some(new)));
    let Some(after) = after else { return vec!["not valid JSON".into()] };
    let Some(before) = before else { return vec!["replaces a file that was not valid JSON".into()] };
    let mut keys: Vec<&String> = before.keys().collect();
    keys.extend(after.keys().filter(|key| !before.contains_key(*key)));
    keys.into_iter()
        .filter_map(|key| match (before.get(key), after.get(key)) {
            (None, _) => Some(format!("adds {key}")),
            (_, None) => Some(format!("removes {key}")),
            (Some(a), Some(b)) if serde_json::to_string(a).ok() != serde_json::to_string(b).ok() => Some(format!("changes {key}")),
            _ => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_text_is_cut_with_a_count() {
        let (rows, left) = cut("abcdefghijklmnopqrstuvwxyz", 10, 1);
        assert_eq!(rows, vec!["a \u{2026} (+25 chars)"]);
        assert_eq!(left, 25);
    }

    #[test]
    fn summary_names_top_level_keys() {
        assert_eq!(summarize(Some("{\"a\":1,\"b\":2}"), "{\"b\":3,\"c\":1}"), vec!["removes a", "changes b", "adds c"]);
        assert_eq!(summarize(None, "nope"), vec!["not valid JSON"]);
    }
}
