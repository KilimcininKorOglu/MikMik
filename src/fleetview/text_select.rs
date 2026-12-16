use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::buffer::Buffer;

use crate::tui::selection::{self, Cell, Range};

#[derive(Default)]
pub(super) struct TextSelection {
    range: Option<Range>,
    start: Option<Cell>,
    dragged: bool,
    multi: bool,
    last_click: Option<(Instant, u16, u16, u8)>,
    copied: bool,
}

#[derive(Debug, PartialEq)]
pub(super) enum Key {
    Pass,
    Taken(Option<String>),
}

fn keeps_selection(key: &KeyEvent) -> bool {
    let modified = key.modifiers.intersects(KeyModifiers::SHIFT | KeyModifiers::META | KeyModifiers::SUPER | KeyModifiers::ALT);
    match key.code {
        KeyCode::Esc | KeyCode::PageUp | KeyCode::PageDown => true,
        KeyCode::Home | KeyCode::End if key.modifiers.contains(KeyModifiers::CONTROL) => true,
        KeyCode::Left | KeyCode::Right | KeyCode::Up | KeyCode::Down | KeyCode::Home | KeyCode::End => modified,
        _ => false,
    }
}

impl TextSelection {
    pub(super) fn activates(&self, mouse: &MouseEvent) -> bool {
        mouse.kind == MouseEventKind::Up(MouseButton::Left)
            && !self.dragged && !self.multi && self.start == Some((mouse.column, mouse.row))
    }

    pub(super) fn range(&self) -> Option<Range> {
        self.range
    }

    fn clear(&mut self) {
        self.range = None;
        self.copied = false;
    }

    pub(super) fn paint(&self, buffer: &mut Buffer, paint: selection::Paint) {
        if let Some(range) = self.range {
            selection::highlight(buffer, range, paint);
        }
    }

    pub(super) fn mouse(&mut self, mouse: &MouseEvent, now: Instant, copy_on_select: bool, screen: impl FnOnce() -> Buffer) -> Option<String> {
        let cell = (mouse.column, mouse.row);
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.clear();
                let clicks = selection::click_count(self.last_click, now, mouse.column, mouse.row);
                self.last_click = Some((now, mouse.column, mouse.row, clicks));
                self.start = Some(cell);
                self.dragged = false;
                self.multi = clicks > 1;
                if self.multi {
                    let buffer = screen();
                    self.range = if clicks == 2 { selection::word_at(&buffer, cell.0, cell.1) } else { Some(selection::line_at(&buffer, cell.1)) };
                }
                None
            }
            MouseEventKind::Drag(MouseButton::Left) if self.start.is_some() && !self.multi => {
                self.dragged = true;
                self.range = self.start.filter(|start| *start != cell).map(|start| (start, cell));
                None
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let start = self.start.take()?;
                let finished = if self.multi {
                    self.range
                } else if self.dragged && start != cell {
                    Some((start, cell))
                } else {
                    None
                };
                self.multi = false;
                self.range = finished;
                let text = selection::text(&screen(), finished?);
                if text.trim().is_empty() || !copy_on_select {
                    return None;
                }
                self.copied = true;
                Some(text)
            }
            _ => None,
        }
    }

    pub(super) fn key(&mut self, key: &KeyEvent, screen: impl FnOnce() -> Buffer) -> Key {
        let Some(range) = self.range else { return Key::Pass };
        if crate::keybindings::action(key, &["Scroll"]).as_deref() == Some("selection:clear") {
            self.clear();
            return Key::Taken(None);
        }
        let copy = key.code == KeyCode::Char('c')
            && !key.modifiers.contains(KeyModifiers::META)
            && key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::SUPER);
        if copy {
            let copied = self.copied;
            self.clear();
            if copied {
                return Key::Taken(None);
            }
            let text = selection::text(&screen(), range);
            return Key::Taken(Some(text).filter(|text| !text.is_empty()));
        }
        if !keeps_selection(key) {
            self.clear();
        }
        Key::Pass
    }
}

#[derive(Debug, PartialEq)]
pub(super) struct Toast {
    pub(super) text: String,
    pub(super) until: Instant,
}

impl Toast {
    pub(super) fn copied(copied: &str, now: Instant) -> Toast {
        use crate::terminal_io::clipboard;
        toast(copied, clipboard::predicted_path(), crate::terminal_io::prints_unknown_sequences(),
            clipboard::native_selection_modifier(), clipboard::vscode_mojibake_warning(copied), now)
    }

    pub(super) fn live(&self, now: Instant) -> bool {
        now < self.until
    }

    pub(super) fn paint(&self, buffer: &mut Buffer, row: u16, style: ratatui::style::Style) {
        let area = buffer.area;
        if row < area.y || row >= area.bottom() {
            return;
        }
        let room = (area.width as usize).saturating_sub(3);
        let text = super::truncate(&self.text, room);
        let width = bun_width::width(&text) as u16;
        let x = area.right().saturating_sub(1 + width).max(area.x + 2);
        buffer.set_stringn(x, row, &text, room, style);
    }
}

fn toast(copied: &str, path: crate::terminal_io::clipboard::CopyPath, prints_unknown: bool, modifier: &str, warning: Option<&str>, now: Instant) -> Toast {
    use crate::terminal_io::clipboard::CopyPath;
    let count = bun_width::graphemes::graphemes(copied).into_iter().count();
    let noun = if count == 1 { "char" } else { "chars" };
    let text = match path {
        CopyPath::Native => format!("copied {count} {noun} to clipboard"),
        CopyPath::TmuxBuffer => format!("copied {count} {noun} to tmux buffer \u{b7} paste with prefix + ]"),
        CopyPath::Osc52 | CopyPath::None if prints_unknown => format!("couldn't copy {count} {noun} \u{b7} select with {modifier} held, then use your terminal's Copy"),
        CopyPath::Osc52 | CopyPath::None => format!("sent {count} {noun} via OSC 52 \u{b7} if paste fails, hold {modifier} while selecting for native copy"),
    };
    let (text, millis) = match warning {
        Some(warning) => (format!("\u{26a0} {warning} \u{b7} {text}"), 6000),
        None if path == CopyPath::Native => (text, 2000),
        None => (text, 4000),
    };
    Toast { text, until: now + std::time::Duration::from_millis(millis) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyEventKind;
    use ratatui::layout::Rect;
    use ratatui::style::Style;

    fn screen() -> Buffer {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 30, 3));
        buffer.set_string(0, 0, "  fix the parser  working", Style::default());
        buffer.set_string(0, 1, "  write docs      done", Style::default());
        buffer
    }

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent { kind, column, row, modifiers: KeyModifiers::NONE }
    }

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent { code, modifiers, kind: KeyEventKind::Press, state: crossterm::event::KeyEventState::NONE }
    }

    #[test]
    fn a_drag_in_the_agents_view_selects_and_copies_its_text() {
        let now = Instant::now();
        let mut picked = TextSelection::default();
        assert_eq!(picked.mouse(&mouse(MouseEventKind::Down(MouseButton::Left), 2, 0), now, true, screen), None);
        assert_eq!(picked.mouse(&mouse(MouseEventKind::Drag(MouseButton::Left), 8, 0), now, true, screen), None);
        assert_eq!(picked.range(), Some(((2, 0), (8, 0))));
        assert!(!picked.activates(&mouse(MouseEventKind::Up(MouseButton::Left), 2, 0)));
        assert_eq!(picked.mouse(&mouse(MouseEventKind::Up(MouseButton::Left), 15, 1), now, true, screen).as_deref(), Some("fix the parser  working\n  write docs"));
        assert_eq!(picked.key(&key(KeyCode::Esc, KeyModifiers::NONE), screen), Key::Pass);
        assert!(picked.range().is_some(), "Esc keeps the selection");
        assert_eq!(picked.key(&key(KeyCode::Char('c'), KeyModifiers::CONTROL), screen), Key::Taken(None), "already copied: only cleared");
        assert_eq!(picked.range(), None);
        assert_eq!(picked.key(&key(KeyCode::Char('c'), KeyModifiers::CONTROL), screen), Key::Pass, "nothing selected: Ctrl+C goes on");

        let mut held = TextSelection::default();
        held.mouse(&mouse(MouseEventKind::Down(MouseButton::Left), 2, 1), now, false, screen);
        held.mouse(&mouse(MouseEventKind::Drag(MouseButton::Left), 6, 1), now, false, screen);
        assert_eq!(held.mouse(&mouse(MouseEventKind::Up(MouseButton::Left), 6, 1), now, false, screen), None);
        assert_eq!(held.key(&key(KeyCode::Char('c'), KeyModifiers::CONTROL), screen), Key::Taken(Some("write".into())));

        held.mouse(&mouse(MouseEventKind::Down(MouseButton::Left), 2, 1), now, false, screen);
        held.mouse(&mouse(MouseEventKind::Drag(MouseButton::Left), 6, 1), now, false, screen);
        held.mouse(&mouse(MouseEventKind::Up(MouseButton::Left), 6, 1), now, false, screen);
        assert_eq!(held.key(&key(KeyCode::Char('x'), KeyModifiers::NONE), screen), Key::Pass);
        assert_eq!(held.range(), None, "typing clears the selection");

        let mut click = TextSelection::default();
        click.mouse(&mouse(MouseEventKind::Down(MouseButton::Left), 4, 0), now, true, screen);
        assert_eq!(click.mouse(&mouse(MouseEventKind::Up(MouseButton::Left), 4, 0), now, true, screen), None);
        assert_eq!(click.range(), None, "a click selects nothing");
    }

    #[test]
    fn multi_clicks_select_a_word_then_a_row() {
        let now = Instant::now();
        let mut picked = TextSelection::default();
        for clicks in 1..=2 {
            picked.mouse(&mouse(MouseEventKind::Down(MouseButton::Left), 7, 0), now, true, screen);
            let release = mouse(MouseEventKind::Up(MouseButton::Left), 7, 0);
            assert_eq!(picked.activates(&release), clicks == 1);
            let copied = picked.mouse(&release, now, true, screen);
            if clicks == 2 {
                assert_eq!(copied.as_deref(), Some("the"));
            }
        }
        picked.mouse(&mouse(MouseEventKind::Down(MouseButton::Left), 7, 0), now, true, screen);
        assert_eq!(picked.mouse(&mouse(MouseEventKind::Up(MouseButton::Left), 7, 0), now, true, screen).as_deref(), Some("  fix the parser  working"));
    }

    #[test]
    fn the_copied_toast_says_where_and_goes_on_time() {
        use crate::terminal_io::clipboard::CopyPath;
        use std::time::Duration;
        let now = Instant::now();
        let native = toast("héllo", CopyPath::Native, false, "option", None, now);
        assert_eq!(native.text, "copied 5 chars to clipboard");
        assert!(native.live(now + Duration::from_millis(1999)));
        assert!(!native.live(now + Duration::from_millis(2000)), "a native copy's toast goes after 2 s");
        assert_eq!(toast("x", CopyPath::TmuxBuffer, false, "option", None, now),
            Toast { text: "copied 1 char to tmux buffer \u{b7} paste with prefix + ]".into(), until: now + Duration::from_millis(4000) });
        assert_eq!(toast("ab", CopyPath::Osc52, false, "shift", None, now).text,
            "sent 2 chars via OSC 52 \u{b7} if paste fails, hold shift while selecting for native copy");
        assert_eq!(toast("ab", CopyPath::Osc52, true, "shift", None, now).text,
            "couldn't copy 2 chars \u{b7} select with shift held, then use your terminal's Copy");
        assert_eq!(toast("é", CopyPath::Osc52, false, "shift", Some("mojibake"), now),
            Toast { text: "\u{26a0} mojibake \u{b7} sent 1 char via OSC 52 \u{b7} if paste fails, hold shift while selecting for native copy".into(), until: now + Duration::from_millis(6000) });

        let mut buffer = Buffer::empty(Rect::new(0, 0, 40, 2));
        native.paint(&mut buffer, 1, Style::default());
        let row: String = (0..40).map(|x| buffer[(x, 1)].symbol().to_string()).collect();
        assert_eq!(row, format!("{:>39} ", "copied 5 chars to clipboard"));
    }
}
