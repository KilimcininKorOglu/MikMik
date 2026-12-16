use std::cell::Cell;
use std::rc::Rc;

use ratatui::layout::{Position, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use super::scroll_speed::Wheel;

#[derive(Default)]
pub(super) struct View {
    targets: Vec<(Rect, Rc<Offset>)>,
    wheel: Wheel,
}

struct Offset {
    left: Cell<usize>,
    max: usize,
}

impl View {
    pub(super) fn clear(&mut self) {
        self.targets.clear();
    }

    pub(super) fn scroll(&mut self, x: u16, y: u16, right: bool) {
        if let Some((_, offset)) = self.targets.iter().find(|(rect, _)| rect.contains(Position { x, y })) {
            offset.shift(right, self.wheel.rows(right) as usize);
        }
    }
}

impl Offset {
    fn shift(&self, right: bool, cells: usize) {
        let left = self.left.get();
        self.left.set(if right { left.saturating_add(cells).min(self.max) } else { left.saturating_sub(cells) });
    }
}

// A wide block occupies one terminal row per source line. Keep its uncut spans
// out of the wrapping paragraph, including when only part of the block is visible.
pub(super) struct Block {
    first: usize,
    lines: Vec<Line<'static>>,
    width: usize,
    offset: Rc<Offset>,
}

impl Block {
    pub(super) fn register(&self, view: &mut View, area: Rect, top: usize, start: usize, heights: &[usize]) {
        let first = heights[..start + self.first].iter().sum::<usize>();
        let end = (first + self.lines.len()).min(top + usize::from(area.height));
        let first = first.max(top);
        if end > first {
            let rect = Rect {
                x: area.x + 2,
                y: area.y + (first - top) as u16,
                width: self.width as u16,
                height: (end - first) as u16,
            };
            view.targets.push((rect, self.offset.clone()));
        }
    }

    pub(super) fn paint_scrolled(&self, from: usize, rows: &mut [Line<'static>]) {
        if self.offset.left.get() != 0 {
            self.paint(from, rows);
        }
    }

    fn paint(&self, from: usize, rows: &mut [Line<'static>]) {
        let end = (self.first + self.lines.len()).min(from + rows.len());
        for i in from.max(self.first)..end {
            let line = &self.lines[i - self.first];
            let row = &mut rows[i - from];
            if i == 0 {
                row.spans.truncate(2);
            } else {
                row.spans.clear();
                row.spans.push(Span::raw("  "));
            }
            crop(&line.spans, self.offset.left.get(), self.width, &mut row.spans);
            if i != 0 && row.spans.iter().all(|span| span.content.trim().is_empty()) {
                row.spans.clear();
            }
        }
    }
}

fn crop(spans: &[Span<'static>], left: usize, width: usize, out: &mut Vec<Span<'static>>) {
    let right = left + width;
    let mut x = 0;
    for span in spans {
        let end = x + span.width();
        if end <= left {
            x = end;
            continue;
        }
        if x >= right {
            break;
        }
        if x >= left && end <= right {
            out.push(span.clone());
            x = end;
            continue;
        }
        let mut text = String::new();
        for grapheme in bun_width::graphemes::graphemes(&span.content) {
            let next = x + bun_width::width(grapheme);
            if next > right {
                break;
            }
            if x >= left {
                text.push_str(grapheme);
            } else if next > left {
                text.push(' ');
            }
            x = next;
        }
        if !text.is_empty() {
            out.push(Span::styled(text, span.style));
        }
        x = end;
    }
}

pub(super) fn layout(
    mut markdown: Vec<(Line<'static>, bool)>, bullet: Style, width: usize, prose_width: usize, typing: bool,
) -> (Vec<Line<'static>>, Vec<Block>) {
    let room = width.saturating_sub(2);
    let mut blocks = Vec::new();
    let mut rows = Vec::new();
    let mut i = 0;
    while i < markdown.len() {
        let start = i;
        let prose = markdown[i].1;
        while i < markdown.len() && markdown[i].1 == prose {
            i += 1;
        }
        let tail = typing && i == markdown.len();
        let run = &mut markdown[start..i];
        let max = if prose { 0 } else { run.iter().map(|(line, _)| line.width()).max().unwrap_or(0) };
        if max > room && room > 0 {
            let first = rows.len();
            let count = run.len() - usize::from(tail);
            if count == 0 {
                if start == 0 {
                    rows.push(Line::from(vec![Span::styled("⏺", bullet), Span::raw(" ")]));
                }
                continue;
            }
            let lines = run[..count].iter_mut().map(|(line, _)| std::mem::take(line)).collect();
            rows.resize(first + count, Line::default());
            if start == 0 {
                rows[0] = Line::from(vec![Span::styled("⏺", bullet), Span::raw(" ")]);
            }
            let block = Block { first, lines, width: room, offset: Rc::new(Offset { left: Cell::new(0), max: max - room }) };
            block.paint(0, &mut rows);
            blocks.push(block);
        } else {
            let lines = run.iter_mut().map(std::mem::take).collect();
            super::reply_rows_typed(lines, start, bullet, width, prose_width, tail, &mut rows);
        }
    }
    (rows, blocks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Color;

    #[test]
    fn horizontal_scroll_targets_only_visible_blocks_after_wrapped_prose() {
        use super::super::chat_cache::{ChatCache, Kept, Rows};
        use ratatui::buffer::Buffer;
        use ratatui::widgets::Widget;

        let markdown = vec![
            (Line::from("0123456789"), false),
            (Line::from("abc def ghi"), true),
            (Line::from("abcdefghij"), false),
        ];
        let (rows, blocks) = layout(markdown, Style::default(), 8, 8, false);
        let kept = Kept::with_blocks(rows, blocks);
        let chat = Rows::new(vec![Line::from("before"), Line::default()], vec![(1, kept)]);
        let heights = chat.heights(&ChatCache::default(), 8);
        let area = Rect::new(0, 3, 8, 2);
        let top = heights.iter().sum::<usize>() - 2;
        let mut view = View::default();
        let mut buffer = Buffer::empty(area);
        chat.visible(&heights, top, area, &mut view).render(area, &mut buffer);
        assert_eq!(view.targets.len(), 1);
        assert_eq!(view.targets[0].0, Rect::new(2, 4, 6, 1));
        assert_eq!(buffer[(2, 4)].symbol(), "a");
        view.targets[0].1.shift(true, 4);
        view.clear();
        chat.visible(&heights, top, area, &mut view).render(area, &mut buffer);
        assert_eq!(buffer[(2, 4)].symbol(), "e");
        assert_eq!(buffer[(7, 4)].symbol(), "j");
        view.clear();
        chat.visible(&heights, 0, area, &mut view).render(area, &mut buffer);
        assert_eq!(buffer[(2, 4)].symbol(), "0");
    }

    #[test]
    fn horizontal_scroll_keeps_the_gutter_and_does_not_split_graphemes() {
        let style = Style::default().fg(Color::Red);
        let code = Line::from(vec![Span::raw("界"), Span::styled("e\u{301}xyz", style)]);
        let (rows, blocks) = layout(vec![(code, false), (Line::from("123456"), false)], Style::default(), 6, 6, false);
        let mut view = View::default();
        blocks[0].register(&mut view, Rect::new(0, 4, 6, 1), 1, 0, &[1, 1]);
        assert_eq!(view.targets[0].0, Rect::new(2, 4, 4, 1));
        let offset = &view.targets[0].1;
        offset.shift(true, 1);
        let mut shown = rows.clone();
        blocks[0].paint(0, &mut shown);
        assert_eq!(shown[0].to_string(), "⏺  e\u{301}xy");
        assert_eq!(shown[0].spans.last().unwrap().style, style);
        assert_eq!(shown[1].to_string(), "  2345");
        offset.shift(true, 100);
        let mut last = rows[1..].to_vec();
        blocks[0].paint(1, &mut last);
        assert_eq!(last[0].to_string(), "  3456");
        offset.shift(false, 100);
        assert_eq!(offset.left.get(), 0);
    }
}
