use ratatui::backend::CrosstermBackend;
use ratatui::buffer::Buffer;
use ratatui::Terminal;

use super::{App, QueuedInput};

impl App {
    pub(super) fn has_line_to_send_now(&self) -> bool {
        self.streaming && self.context_queue.iter().any(|queued| matches!(queued, QueuedInput::Local(..) | QueuedInput::CommandQuery { .. }))
    }
}

pub(super) const GUTTER: &str = "  \u{23bf}  ";

fn on_hint(buffer: &Buffer, hint: &str, column: u16, row: u16) -> bool {
    let area = buffer.area;
    if row < area.y || row >= area.y + area.height {
        return false;
    }
    let text: String = (area.x..area.x + area.width).map(|x| buffer[(x, row)].symbol()).collect();
    let labelled = format!("{GUTTER}Queued \u{b7} ");
    let (lead, rest) = match text.strip_prefix(labelled.as_str()) {
        Some(rest) => (bun_width::width(&labelled) as u16, rest),
        None => match text.strip_prefix("  ") {
            Some(rest) => (2, rest),
            None => return false,
        },
    };
    if rest.trim_end() != hint {
        return false;
    }
    let start = area.x + lead;
    column >= start && column < start + bun_width::width(hint) as u16
}

pub(super) fn click(
    app: &mut App,
    terminal: &mut Terminal<CrosstermBackend<crate::ansi::AnsiStdout>>,
    column: u16,
    row: u16,
) -> std::io::Result<bool> {
    if !app.fullscreen || !app.has_line_to_send_now() {
        return Ok(false);
    }
    let Some(hint) = crate::keybindings::send_now_hint(true) else { return Ok(false) };
    let frame = terminal.draw(|f| app.draw(f))?;
    let hit = on_hint(frame.buffer, &hint, column, row);
    super::place_prompt_cursor(terminal, app)?;
    Ok(hit && app.click_send_now())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::layout::Rect;

    #[test]
    fn only_a_click_on_the_hint_text_counts() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 40, 3));
        buffer.set_string(0, 0, "❯ fix the tests", ratatui::style::Style::default());
        buffer.set_string(2, 1, "click to send now", ratatui::style::Style::default());
        assert!(on_hint(&buffer, "click to send now", 2, 1));
        assert!(on_hint(&buffer, "click to send now", 18, 1));
        assert!(!on_hint(&buffer, "click to send now", 19, 1), "past the text");
        assert!(!on_hint(&buffer, "click to send now", 1, 1), "the indent");
        assert!(!on_hint(&buffer, "click to send now", 4, 0), "the queued prompt's own row");
        assert!(!on_hint(&buffer, "click to send now", 4, 7), "off the screen");
        let mut labelled = Buffer::empty(Rect::new(0, 0, 60, 1));
        labelled.set_string(0, 0, "  \u{23bf}  Queued \u{b7} click to send now", ratatui::style::Style::default());
        assert!(on_hint(&labelled, "click to send now", 14, 0));
        assert!(!on_hint(&labelled, "click to send now", 5, 0), "the Queued label");
    }
}
