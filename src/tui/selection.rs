use std::io::IsTerminal;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::style::{Color, Modifier};
use regex::Regex;

use super::notifications::{Notification, Priority, Tone};
use super::App;
use crate::keybindings as kb;
use crate::terminal_io::clipboard::{self, CopyPath};

pub(crate) type Cell = (u16, u16);
pub(crate) type Range = (Cell, Cell);

pub(crate) const MULTI_CLICK: Duration = Duration::from_millis(500);
const CLICK_SLOP: u16 = 1;

const LOGO: &str = "▐▛▜▌█▝▘▀▄▖▗▙▟▞▚";
const LOGO_COLUMNS: u16 = 9;

fn no_select_columns(buffer: &Buffer, row: u16) -> u16 {
    let area = buffer.area;
    let width = LOGO_COLUMNS.min(area.width);
    let logo = (area.x..area.x + width).any(|x| buffer[(x, row)].symbol().chars().any(|ch| LOGO.contains(ch)));
    if logo { width } else { 0 }
}

const GLYPHS: &str = "\u{23fa}\u{25cf}\u{2234}\u{2235}\u{2237}\u{2190}\u{273b}\u{203b}";
const GUTTER: char = '\u{23bf}';

fn blank(symbol: &str) -> bool {
    symbol.chars().all(|ch| ch == ' ' || ch == '\u{a0}')
}

fn no_select_widths(buffer: &Buffer) -> Vec<u16> {
    use bun_width::StringWidth;
    let area = buffer.area;
    let mut widths = Vec::with_capacity(area.height as usize);
    let mut stretch = 0;
    // Blank rows under a stretching box, settled by the next row with text.
    let mut pending: Vec<usize> = Vec::new();
    for y in area.top()..area.bottom() {
        let cell = |x: u16| (x < area.width).then(|| buffer[(area.x + x, y)].symbol());
        let lead = (0..area.width).take_while(|&x| cell(x).is_some_and(blank)).count() as u16;
        if lead == area.width && stretch > 0 {
            pending.push(widths.len());
            widths.push(area.x + no_select_columns(buffer, y).min(area.width));
            continue;
        }
        let first = cell(lead).unwrap_or_default();
        let width = if lead <= 4 && first.starts_with(GUTTER) {
            let pad = (lead + 1..lead + 3).take_while(|&x| cell(x).is_some_and(blank)).count() as u16;
            lead + 1 + pad
        } else if lead == 0 && first.chars().count() == 1 && first.chars().all(|ch| GLYPHS.contains(ch)) {
            let glyph = (first.width() as u16).max(1);
            glyph + u16::from(cell(glyph).is_none_or(blank))
        } else if stretch > 0 && lead >= stretch {
            for row in pending.iter() {
                widths[*row] = widths[*row].max(area.x + stretch.min(area.width));
            }
            stretch
        } else {
            0
        };
        pending.clear();
        stretch = width;
        widths.push(area.x + width.max(no_select_columns(buffer, y)).min(area.width));
    }
    widths
}

#[derive(Clone, Copy)]
pub(super) struct Drag {
    anchor: (u16, usize),
    pointer: Cell,
    next_scroll: Instant,
}

impl Drag {
    pub(super) fn begin(app: &App, at: Cell) -> Option<Self> {
        let body = app.chat_body?;
        if app.dialog_active() || !body.contains(at.into()) || app.chat_view != body.height as usize {
            return None;
        }
        Some(Self {
            anchor: (at.0, app.scroll + usize::from(at.1 - body.y)),
            pointer: at,
            next_scroll: Instant::now(),
        })
    }

    pub(super) fn move_to(&mut self, at: Cell) {
        self.pointer = at;
    }

    pub(super) fn prepend(&mut self, rows: usize) {
        self.anchor.1 += rows;
    }

    pub(super) fn reflow(&mut self, app: &App, width: u16) {
        let Some(body) = app.chat_body else { return };
        if width == 0 || body.width == 0 || width == body.width {
            return;
        }
        let rows = app.chat_rows_with_prompts(body.width, None, None, None);
        let old = rows.heights(&app.chat_cache, body.width);
        let new = rows.heights(&app.chat_cache, width);
        self.anchor = reflow_anchor(self.anchor, &old, &new, body.width, width);
    }

    pub(super) fn tick(&mut self, app: &mut App, now: Instant) -> bool {
        let Some(body) = app.chat_body.filter(|body| body.height > 0) else { return false };
        let down = self.pointer.1 >= body.bottom() - 1;
        if !down && self.pointer.1 > body.y {
            return false;
        }
        if (down && app.scroll >= app.max_scroll) || (!down && app.scroll == 0) {
            return false;
        }
        if now >= self.next_scroll {
            self.next_scroll = now + Duration::from_millis(50);
            if down {
                app.scroll += 1;
                if app.scroll == app.max_scroll {
                    app.auto_scroll = true;
                    app.unseen = None;
                }
            } else {
                app.mark_unseen();
                app.auto_scroll = false;
                app.scroll -= 1;
            }
            super::frame_clock::changed();
        }
        true
    }

    fn endpoints(self, body: ratatui::layout::Rect, top: usize) -> ((u16, usize), (u16, usize)) {
        let x = self.pointer.0.min(body.right().saturating_sub(1));
        let y = self.pointer.1.saturating_sub(body.y).min(body.height.saturating_sub(1));
        (self.anchor, (x, top + usize::from(y)))
    }

    pub(super) fn visible(self, app: &App) -> Option<Range> {
        let body = app.chat_body.filter(|body| body.height > 0 && body.width > 0)?;
        let ((x, y), (end_x, end_y)) = self.endpoints(body, app.scroll);
        if (x, y) == (end_x, end_y) {
            return None;
        }
        let anchor = if y < app.scroll {
            (body.x, body.y)
        } else if y >= app.scroll + body.height as usize {
            (body.right() - 1, body.bottom() - 1)
        } else {
            (x.min(body.right() - 1), body.y + (y - app.scroll) as u16)
        };
        Some((anchor, (end_x, body.y + (end_y - app.scroll) as u16)))
    }

    pub(super) fn copied(self, app: &App) -> Option<String> {
        let body = app.chat_body.filter(|body| body.height > 0 && body.width > 0)?;
        let (a, b) = self.endpoints(body, app.scroll);
        if a.1 >= app.scroll && a.1 < app.scroll + body.height as usize
            && (app.sticky_prompt.is_none() || a.1.min(b.1) > app.scroll)
        {
            return None;
        }
        let rows = app.chat_rows_with_prompts(body.width, None, None, None);
        let heights = rows.heights(&app.chat_cache, body.width);
        Some(copy_rows(&rows, &heights, body.width, a, b))
    }
}

fn reflow_anchor(anchor: (u16, usize), old: &[usize], new: &[usize], before: u16, after: u16) -> (u16, usize) {
    let mut start = 0;
    let mut target = 0;
    for (&from, &to) in old.iter().zip(new) {
        if anchor.1 < start + from {
            let offset = (anchor.1 - start) * usize::from(before) + usize::from(anchor.0);
            let row = offset / usize::from(after);
            if row >= to {
                return (after - 1, target + to.saturating_sub(1));
            }
            return ((offset % usize::from(after)) as u16, target + row);
        }
        start += from;
        target += to;
    }
    (anchor.0.min(after - 1), target.saturating_sub(1))
}

// Render the selected transcript interval once, not overlapping screen
// snapshots. Sticky prompts and other viewport decorations are not rows.
fn copy_rows(rows: &super::chat_cache::Rows, heights: &[usize], width: u16, a: (u16, usize), b: (u16, usize)) -> String {
    use ratatui::{layout::Rect, widgets::Widget};
    let ((left, first), (right, last)) = if (a.1, a.0) <= (b.1, b.0) { (a, b) } else { (b, a) };
    let end = (last + 1).min(heights.iter().sum());
    let mut out = String::new();
    let mut top = first;
    while top < end {
        let height = (end - top).min(128) as u16;
        let area = Rect::new(0, 0, width, height);
        let mut buffer = Buffer::empty(area);
        rows.visible(heights, top, area, &mut Default::default()).render(area, &mut buffer);
        let start_x = if top == first { left } else { 0 };
        let end_x = if top + height as usize == end { right } else { width - 1 };
        if top != first {
            out.push('\n');
        }
        out.push_str(&text(&buffer, ((start_x, 0), (end_x, height - 1))));
        top += height as usize;
    }
    out
}

fn ordered((start, end): Range) -> Range {
    if (start.1, start.0) <= (end.1, end.0) { (start, end) } else { (end, start) }
}

pub(crate) fn text(buffer: &Buffer, range: Range) -> String {
    use bun_width::StringWidth;
    let (start, end) = ordered(range);
    let area = buffer.area;
    if area.width == 0 || area.height == 0 {
        return String::new();
    }
    let widths = no_select_widths(buffer);
    let mut rows = Vec::new();
    for y in start.1.max(area.y)..=end.1.min(area.bottom() - 1) {
        let left = if y == start.1 { start.0.clamp(area.x, area.right() - 1) } else { area.x };
        let right = if y == end.1 { end.0.min(area.right() - 1) } else { area.right() - 1 };
        let mut x = left.max(widths[usize::from(y - area.y)]);
        if x > area.x && x == left {
            let previous = buffer[(x - 1, y)].symbol();
            if previous.width() > 1 {
                x += 1;
            }
        }
        let mut row = String::new();
        while x <= right {
            let symbol = buffer[(x, y)].symbol();
            row.push_str(symbol);
            x = x.saturating_add(symbol.width().max(1) as u16);
        }
        rows.push(row.trim_end().to_string());
    }
    rows.join("\n")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Paint {
    Background(Color),
    Inverse,
}

fn paint_for(value: &str, color_level: u8) -> Paint {
    if color_level == 0 || (color_level == 1 && !value.starts_with("ansi")) {
        return Paint::Inverse;
    }
    crate::theme_custom::color_of(value, color_level >= 3).map_or(Paint::Inverse, Paint::Background)
}

pub(crate) fn paint(setting: &str) -> Paint {
    let custom = crate::theme_custom::for_setting(setting);
    let base = custom.as_ref().map_or_else(|| crate::system_theme::resolve(setting), |theme| theme.base);
    let preset = crate::theme_custom::preset(base, "selectionBg").unwrap_or_default();
    let value = custom
        .as_ref()
        .and_then(|theme| {
            theme.overrides.iter().find(|(key, value)| key == "selectionBg" && crate::theme_custom::valid_color(value))
        })
        .map_or(preset, |(_, value)| value.as_str());
    paint_for(value, color_level())
}

fn color_level() -> u8 {
    if crate::bg_rv::background_session() {
        2
    } else {
        crate::daemon_client::claude_color_level(std::io::stdout().is_terminal())
    }
}

pub(crate) fn highlight(buffer: &mut Buffer, range: Range, paint: Paint) {
    let (start, end) = ordered(range);
    let area = buffer.area;
    if area.width == 0 || area.height == 0 {
        return;
    }
    let widths = no_select_widths(buffer);
    for y in start.1.max(area.y)..=end.1.min(area.bottom() - 1) {
        let left = if y == start.1 { start.0.clamp(area.x, area.right() - 1) } else { area.x };
        let right = if y == end.1 { end.0.min(area.right() - 1) } else { area.right() - 1 };
        for x in left.max(widths[usize::from(y - area.y)])..=right {
            let cell = &mut buffer[(x, y)];
            match paint {
                Paint::Background(bg) => {
                    cell.set_bg(bg);
                    cell.modifier.remove(Modifier::REVERSED);
                }
                Paint::Inverse => {
                    cell.set_fg(Color::Reset).set_bg(Color::Reset);
                    cell.modifier.insert(Modifier::REVERSED);
                }
            }
        }
    }
}

static WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\p{L}\p{N}_/.\-+~\\]").unwrap());
static SCHEME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?:https?|file)://").unwrap());

fn class(symbol: &str) -> u8 {
    if symbol == " " || symbol.is_empty() {
        0
    } else if WORD.is_match(symbol) {
        1
    } else {
        2
    }
}

fn spacer(buffer: &Buffer, x: u16, y: u16) -> bool {
    use bun_width::StringWidth;
    x > buffer.area.x && buffer[(x - 1, y)].symbol().width() > 1
}

pub(crate) fn word_at(buffer: &Buffer, column: u16, row: u16) -> Option<Range> {
    let area = buffer.area;
    if row < area.y || row >= area.bottom() || column < area.x || column >= area.right() {
        return None;
    }
    let selectable = no_select_widths(buffer)[usize::from(row - area.y)];
    let x = if spacer(buffer, column, row) { column - 1 } else { column };
    if x < selectable {
        return None;
    }
    if let Some((lo, hi)) = url_at(buffer, x, row, selectable) {
        return Some(((lo, row), (hi, row)));
    }
    let class_at = |x: u16| class(buffer[(x, row)].symbol());
    let kind = class_at(x);
    let mut lo = x;
    while lo > area.x {
        let previous = lo - 1;
        if previous < selectable {
            break;
        }
        if spacer(buffer, previous, row) {
            if previous == area.x || previous - 1 < selectable || class_at(previous - 1) != kind {
                break;
            }
            lo = previous - 1;
            continue;
        }
        if class_at(previous) != kind {
            break;
        }
        lo = previous;
    }
    let mut hi = x;
    while hi + 1 < area.right() {
        let next = hi + 1;
        if !spacer(buffer, next, row) && class_at(next) != kind {
            break;
        }
        hi = next;
    }
    Some(((lo, row), (hi, row)))
}

fn url_at(buffer: &Buffer, x: u16, row: u16, selectable: u16) -> Option<(u16, u16)> {
    let area = buffer.area;
    let url_char = |x: u16| {
        if x < selectable {
            return None;
        }
        let mut chars = buffer[(x, row)].symbol().chars();
        let ch = chars.next()?;
        (chars.next().is_none() && ('!'..='~').contains(&ch) && !"<>\"'`".contains(ch)).then_some(ch)
    };
    url_char(x)?;
    let mut lo = x;
    while lo > area.x && url_char(lo - 1).is_some() {
        lo -= 1;
    }
    let mut hi = x;
    while hi + 1 < area.right() && url_char(hi + 1).is_some() {
        hi += 1;
    }
    let text: String = (lo..=hi).filter_map(url_char).collect();
    let offset = usize::from(x - lo);
    let mut start = None;
    let mut end = text.len();
    for found in SCHEME.find_iter(&text) {
        if found.start() > offset {
            end = found.start();
            break;
        }
        start = Some(found.start());
    }
    let start = start?;
    if end == text.len() && hi + 1 < area.right() && buffer[(hi + 1, row)].symbol() == "\u{2026}" {
        return None;
    }
    let mut url = &text[start..end];
    while let Some(last) = url.chars().last() {
        if ".,;:!?".contains(last) {
            url = &url[..url.len() - 1];
            continue;
        }
        let open = match last {
            ')' => '(',
            ']' => '[',
            '}' => '{',
            _ => break,
        };
        let opens = url.chars().filter(|&ch| ch == open).count();
        let closes = url.chars().filter(|&ch| ch == last).count();
        if closes <= opens {
            break;
        }
        url = &url[..url.len() - 1];
    }
    if url.is_empty() || offset >= start + url.len() {
        return None;
    }
    Some((lo + start as u16, lo + (hi - lo).min((start + url.len() - 1) as u16)))
}

pub(crate) fn line_at(buffer: &Buffer, row: u16) -> Range {
    let area = buffer.area;
    let row = row.clamp(area.y, area.bottom().saturating_sub(1));
    ((area.x, row), (area.right().saturating_sub(1), row))
}

pub(crate) fn click_count(last: Option<(Instant, u16, u16, u8)>, now: Instant, column: u16, row: u16) -> u8 {
    match last {
        Some((at, last_column, last_row, count))
            if now.duration_since(at) < MULTI_CLICK
                && last_column.abs_diff(column) <= CLICK_SLOP
                && last_row.abs_diff(row) <= CLICK_SLOP =>
        {
            count.saturating_add(1)
        }
        _ => 1,
    }
}

pub(super) fn shift_range(selected: Option<Range>, kept: Option<Cell>, at: Cell) -> Option<Range> {
    Some((selected.map(|(anchor, _)| anchor).or(kept)?, at))
}

pub(super) fn key_clears_selection(key: &KeyEvent) -> bool {
    let modifiers = key.modifiers;
    match key.code {
        KeyCode::Esc | KeyCode::PageUp | KeyCode::PageDown => false,
        KeyCode::Home | KeyCode::End if modifiers.contains(KeyModifiers::CONTROL) => false,
        KeyCode::Left | KeyCode::Right | KeyCode::Up | KeyCode::Down | KeyCode::Home | KeyCode::End
            if modifiers.intersects(KeyModifiers::SHIFT | KeyModifiers::ALT | KeyModifiers::META | KeyModifiers::SUPER) =>
        {
            false
        }
        _ => true,
    }
}

pub(super) fn extend(range: Range, key: &KeyEvent, size: (u16, u16)) -> Option<Range> {
    let action = kb::action(key, &["Scroll"])?;
    let (anchor, (column, row)) = range;
    let last = (size.0.saturating_sub(1), size.1.saturating_sub(1));
    let focus = match action.as_str() {
        "selection:extendLeft" => match (column, row) {
            (0, 0) => (0, 0),
            (0, row) => (last.0, row - 1),
            (column, row) => (column - 1, row),
        },
        "selection:extendRight" => {
            if column >= last.0 {
                if row >= last.1 { (column, row) } else { (0, row + 1) }
            } else {
                (column + 1, row)
            }
        }
        "selection:extendUp" => (column, row.saturating_sub(1)),
        "selection:extendDown" => (column, (row + 1).min(last.1)),
        "selection:extendLineStart" => (0, row),
        "selection:extendLineEnd" => (last.0, row),
        _ => return None,
    };
    Some((anchor, focus))
}

impl App {
    pub(super) fn selection_paint(&self) -> Paint {
        paint(&self.theme_name)
    }

    pub(super) fn copy_selection(&mut self, copied: &str, automatic: bool) -> std::io::Result<()> {
        clipboard::copy(copied)?;
        self.note_copied(copied, automatic);
        Ok(())
    }

    pub(super) fn note_copied(&mut self, copied: &str, automatic: bool) {
        let path = clipboard::predicted_path();
        let (mut text, mut timeout) = copied_notice(
            copied,
            path,
            crate::terminal_io::prints_unknown_sequences(),
            clipboard::native_selection_modifier(),
            clipboard::vscode_mojibake_warning(copied),
        );
        if automatic && path == CopyPath::Native && crate::config::read_global_root().get("copyOnSelect").is_none() {
            if self.auto_copy_hints.is_none() {
                let due = crate::tips::auto_copy_hint_due();
                if due {
                    crate::tips::note_auto_copy_hint();
                }
                self.auto_copy_hints = Some(if due { 0 } else { AUTO_COPY_HINTS });
            }
            if let Some(shown) = self.auto_copy_hints.as_mut().filter(|shown| **shown < AUTO_COPY_HINTS) {
                *shown += 1;
                text.push_str(" \u{b7} turn off auto-copy in /config");
                timeout = timeout.max(Duration::from_secs(4));
            }
        }
        let note = Notification::text("selection-copied", text, Some(Tone::Suggestion), Priority::Immediate).timeout(timeout);
        self.notifications.add(note, Instant::now());
    }
}

fn copied_notice(copied: &str, path: CopyPath, prints_unknown: bool, modifier: &str, warning: Option<&str>) -> (String, Duration) {
    let count = bun_width::graphemes::graphemes(copied).into_iter().count();
    let noun = if count == 1 { "char" } else { "chars" };
    let text = match path {
        CopyPath::Native => format!("copied {count} {noun} to clipboard"),
        CopyPath::TmuxBuffer => format!("copied {count} {noun} to tmux buffer \u{b7} paste with prefix + ]"),
        CopyPath::Osc52 | CopyPath::None if prints_unknown => {
            format!("couldn't copy {count} {noun} \u{b7} select with {modifier} held, then use your terminal's Copy")
        }
        CopyPath::Osc52 | CopyPath::None => {
            format!("sent {count} {noun} via OSC 52 \u{b7} if paste fails, hold {modifier} while selecting for native copy")
        }
    };
    match warning {
        Some(warning) => (format!("\u{26a0} {warning} \u{b7} {text}"), Duration::from_millis(6000)),
        None if path == CopyPath::Native => (text, Duration::from_millis(2000)),
        None => (text, Duration::from_millis(4000)),
    }
}

const AUTO_COPY_HINTS: u8 = 5;

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::layout::Rect;
    use ratatui::style::Style;

    const DARK_256: Paint = Paint::Background(Color::Indexed(66));

    #[test]
    fn dragging_back_over_the_edge_copies_each_row_once_in_document_order() {
        let lines = (0..260).map(|i| ratatui::text::Line::from(format!("row {i}"))).collect();
        let rows = super::super::chat_cache::Rows::new(lines, Vec::new());
        let expected = (1..=258).map(|i| format!("row {i}")).collect::<Vec<_>>().join("\n");
        for (a, b) in [((0, 1), (6, 258)), ((6, 258), (0, 1))] {
            assert_eq!(copy_rows(&rows, &[1; 260], 12, a, b), expected);
        }
    }

    #[test]
    fn shrinking_the_view_clamps_the_pointer_not_the_document_anchor() {
        assert_eq!(reflow_anchor((15, 3), &[1, 2, 1], &[2, 4, 2], 20, 10), (5, 7));
        assert_eq!(reflow_anchor((5, 7), &[2, 4, 2], &[1, 2, 1], 10, 20), (15, 3));
        let drag = Drag { anchor: (3, 72), pointer: (98, 30), next_scroll: Instant::now() };
        assert_eq!(drag.endpoints(Rect::new(0, 2, 40, 8), 90), ((3, 72), (39, 97)));
        assert_eq!(drag.endpoints(Rect::new(0, 2, 40, 8), 65), ((3, 72), (39, 72)));
    }

    #[test]
    fn copies_wide_cells_in_both_directions() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 8, 2));
        buffer.set_string(0, 0, "A界B", Style::default());
        assert_eq!(text(&buffer, ((0, 0), (3, 0))), "A界B");
        assert_eq!(text(&buffer, ((3, 0), (0, 0))), "A界B");
        assert_eq!(text(&buffer, ((1, 0), (2, 0))), "界");
        assert_eq!(text(&buffer, ((2, 0), (3, 0))), "B");
        highlight(&mut buffer, ((3, 0), (1, 0)), DARK_256);
        assert_eq!(buffer[(0, 0)].bg, Color::Reset);
        assert_eq!(buffer[(1, 0)].bg, Color::Indexed(66));
        assert_eq!(buffer[(2, 0)].bg, Color::Indexed(66));
        assert_eq!(buffer[(3, 0)].bg, Color::Indexed(66));
        assert_eq!(buffer[(4, 0)].bg, Color::Reset);
    }

    #[test]
    fn the_logo_box_is_not_selectable_text() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 40, 3));
        buffer.set_string(0, 0, " ▐▛███▛█   Claude Code v2.1.337", Style::default());
        assert_eq!(text(&buffer, ((2, 0), (19, 0))), "  Claude Co");
        highlight(&mut buffer, ((2, 0), (19, 0)), DARK_256);
        assert_eq!(buffer[(8, 0)].bg, Color::Reset);
        assert_eq!(buffer[(9, 0)].bg, Color::Indexed(66));
        buffer.set_string(0, 1, format!("{}  ~/project", crate::tui::markdown::Theme::dario_logo_plain(2)), Style::default());
        assert_eq!(text(&buffer, ((0, 1), (39, 1))), "  ~/project");
        assert_eq!(word_at(&buffer, 3, 1), None);
    }

    #[test]
    fn a_copy_leaves_out_message_glyphs_and_gutters() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 30, 7));
        for (row, text) in [
            "\u{2234} Thinking about it",
            "  and wrapping on",
            "",
            "\u{23fa} Bash(npm test)",
            "  \u{23bf} \u{a0}ok 3 tests",
            "     second line",
            "\u{276f} my prompt",
        ]
        .into_iter()
        .enumerate()
        {
            buffer.set_string(0, row as u16, text, Style::default());
        }
        assert_eq!(
            text(&buffer, ((0, 0), (29, 6))),
            "Thinking about it\nand wrapping on\n\nBash(npm test)\nok 3 tests\nsecond line\n\u{276f} my prompt"
        );
        highlight(&mut buffer, ((0, 4), (29, 4)), DARK_256);
        assert_eq!(buffer[(2, 4)].bg, Color::Reset);
        assert_eq!(buffer[(4, 4)].bg, Color::Reset);
        assert_eq!(buffer[(5, 4)].bg, Color::Indexed(66));
        assert_eq!(word_at(&buffer, 0, 3), None);
        assert_eq!(word_at(&buffer, 2, 4), None);
        assert_eq!(word_at(&buffer, 5, 4), Some(((5, 4), (6, 4))));
    }

    #[test]
    fn only_blank_rows_inside_a_message_keep_its_glyph_box() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 30, 5));
        for (row, text) in ["\u{23fa} Visit the page", "", "  Second paragraph", "", "\u{273b} Crunched"].into_iter().enumerate() {
            buffer.set_string(0, row as u16, text, Style::default());
        }
        highlight(&mut buffer, ((0, 1), (2, 3)), DARK_256);
        assert_eq!(buffer[(1, 1)].bg, Color::Reset);
        assert_eq!(buffer[(2, 1)].bg, Color::Indexed(66));
        assert_eq!(buffer[(1, 2)].bg, Color::Reset);
        for x in 0..=2 {
            assert_eq!(buffer[(x, 3)].bg, Color::Indexed(66));
        }
        assert_eq!(buffer[(3, 3)].bg, Color::Reset);
    }

    #[test]
    fn a_double_click_takes_the_run_of_one_class() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 30, 3));
        buffer.set_string(0, 0, "say hello_x, now", Style::default());
        assert_eq!(word_at(&buffer, 6, 0), Some(((4, 0), (10, 0))));
        assert_eq!(word_at(&buffer, 3, 0), Some(((3, 0), (3, 0))));
        assert_eq!(word_at(&buffer, 11, 0), Some(((11, 0), (11, 0))));
        assert_eq!(word_at(&buffer, 5, 2), Some(((0, 2), (29, 2))));
        assert_eq!(line_at(&buffer, 0), ((0, 0), (29, 0)));
        buffer.set_string(0, 1, "open src/tui/a-b+c~d.rs: ok 界面x", Style::default());
        assert_eq!(word_at(&buffer, 8, 1), Some(((5, 1), (22, 1))));
        assert_eq!(word_at(&buffer, 23, 1), Some(((23, 1), (23, 1))));
        assert_eq!(word_at(&buffer, 29, 1), Some(((28, 1), (29, 1))));
        assert_eq!(word_at(&buffer, 30, 1), None);
    }

    #[test]
    fn a_double_click_on_a_url_takes_the_url() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 50, 3));
        buffer.set_string(0, 0, "see (https://example.com/a_(b)/x?q=1).", Style::default());
        assert_eq!(word_at(&buffer, 20, 0), Some(((5, 0), (35, 0))));
        assert_eq!(word_at(&buffer, 1, 0), Some(((0, 0), (2, 0))));
        buffer.set_string(0, 1, "go file:///tmp/a.txt,https://b.io/c", Style::default());
        assert_eq!(word_at(&buffer, 6, 1), Some(((3, 1), (19, 1))));
        assert_eq!(word_at(&buffer, 25, 1), Some(((21, 1), (34, 1))));
        buffer.set_string(0, 2, "https://example.com/long\u{2026}", Style::default());
        assert_eq!(word_at(&buffer, 10, 2), Some(((6, 2), (23, 2))));
    }

    #[test]
    fn the_selection_paints_the_theme_colour_or_inverse() {
        assert_eq!(paint_for("rgb(38, 79, 120)", 3), Paint::Background(Color::Rgb(38, 79, 120)));
        assert_eq!(paint_for("rgb(38, 79, 120)", 2), DARK_256);
        assert_eq!(paint_for("rgb(38, 79, 120)", 1), Paint::Inverse);
        assert_eq!(paint_for("rgb(180, 213, 255)", 3), Paint::Background(Color::Rgb(180, 213, 255)));
        let blue = crate::theme_custom::color_of("ansi:blue", false).expect("an ANSI colour");
        assert_eq!(paint_for("ansi:blue", 1), Paint::Background(blue));
        assert_eq!(paint_for("ansi:blue", 0), Paint::Inverse);
        assert_eq!(crate::theme_custom::preset("dark", "selectionBg"), Some("rgb(38, 79, 120)"));
        assert_eq!(crate::theme_custom::preset("light-ansi", "selectionBg"), Some("ansi:cyan"));

        let mut buffer = Buffer::empty(Rect::new(0, 0, 4, 1));
        buffer.set_string(0, 0, "ab", Style::default().fg(Color::Red).bg(Color::Green).add_modifier(Modifier::REVERSED));
        highlight(&mut buffer, ((0, 0), (0, 0)), Paint::Inverse);
        highlight(&mut buffer, ((1, 0), (1, 0)), Paint::Background(Color::Rgb(38, 79, 120)));
        assert_eq!((buffer[(0, 0)].fg, buffer[(0, 0)].bg), (Color::Reset, Color::Reset));
        assert!(buffer[(0, 0)].modifier.contains(Modifier::REVERSED));
        assert_eq!((buffer[(1, 0)].fg, buffer[(1, 0)].bg), (Color::Red, Color::Rgb(38, 79, 120)));
        assert!(!buffer[(1, 0)].modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn presses_count_within_the_gap_and_slop() {
        let start = Instant::now();
        let later = |millis| start + Duration::from_millis(millis);
        assert_eq!(click_count(None, start, 4, 4), 1);
        assert_eq!(click_count(Some((start, 4, 4, 1)), later(450), 5, 3), 2);
        assert_eq!(click_count(Some((start, 4, 4, 3)), later(100), 4, 4), 4);
        assert_eq!(click_count(Some((start, 4, 4, 2)), later(500), 4, 4), 1);
        assert_eq!(click_count(Some((start, 4, 4, 2)), later(10), 6, 4), 1);
    }

    #[test]
    fn a_shift_click_extends_from_the_anchor_or_the_last_click() {
        assert_eq!(shift_range(None, None, (9, 4)), None);
        assert_eq!(shift_range(None, Some((2, 1)), (9, 4)), Some(((2, 1), (9, 4))));
        assert_eq!(shift_range(None, Some((9, 4)), (2, 1)), Some(((9, 4), (2, 1))));
        assert_eq!(shift_range(Some(((5, 0), (7, 0))), Some((2, 1)), (1, 3)), Some(((5, 0), (1, 3))));
        let mut buffer = Buffer::empty(Rect::new(0, 0, 12, 2));
        buffer.set_string(0, 0, "first line", Style::default());
        buffer.set_string(0, 1, "second", Style::default());
        let range = shift_range(None, Some((6, 0)), (2, 1)).unwrap();
        assert_eq!(text(&buffer, range), "line\nsec");
    }

    #[test]
    fn scrolling_and_extending_keys_keep_the_selection() {
        let key = |code, modifiers| KeyEvent::new(code, modifiers);
        assert!(!key_clears_selection(&key(KeyCode::Esc, KeyModifiers::NONE)));
        assert!(!key_clears_selection(&key(KeyCode::PageDown, KeyModifiers::NONE)));
        assert!(!key_clears_selection(&key(KeyCode::End, KeyModifiers::CONTROL)));
        assert!(!key_clears_selection(&key(KeyCode::Left, KeyModifiers::SHIFT)));
        assert!(!key_clears_selection(&key(KeyCode::Up, KeyModifiers::ALT)));
        assert!(key_clears_selection(&key(KeyCode::Up, KeyModifiers::NONE)));
        assert!(key_clears_selection(&key(KeyCode::Home, KeyModifiers::NONE)));
        assert!(key_clears_selection(&key(KeyCode::Char('a'), KeyModifiers::NONE)));
    }

    #[test]
    fn the_copy_notice_says_where_the_copy_went() {
        let native = copied_notice("he\u{301}llo", CopyPath::Native, false, "option", None);
        assert_eq!(native, ("copied 5 chars to clipboard".to_string(), Duration::from_millis(2000)));
        assert_eq!(
            copied_notice("x", CopyPath::TmuxBuffer, false, "option", None),
            ("copied 1 char to tmux buffer \u{b7} paste with prefix + ]".to_string(), Duration::from_millis(4000)),
        );
        assert_eq!(
            copied_notice("ab", CopyPath::Osc52, false, "shift", None).0,
            "sent 2 chars via OSC 52 \u{b7} if paste fails, hold shift while selecting for native copy",
        );
        assert_eq!(
            copied_notice("ab", CopyPath::Osc52, true, "shift", None).0,
            "couldn't copy 2 chars \u{b7} select with shift held, then use your terminal's Copy",
        );
        assert_eq!(
            copied_notice("\u{e9}", CopyPath::Osc52, false, "shift", Some("mojibake")),
            (
                "\u{26a0} mojibake \u{b7} sent 1 char via OSC 52 \u{b7} if paste fails, hold shift while selecting for native copy".to_string(),
                Duration::from_millis(6000),
            ),
        );
    }
}
