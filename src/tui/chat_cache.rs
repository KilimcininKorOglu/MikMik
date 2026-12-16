use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::rc::Rc;

use ratatui::text::Line;
use ratatui::widgets::{Paragraph, Widget, Wrap};

use super::markdown::Progress;

#[derive(Default)]
pub(super) struct ChatCache {
    kept: RefCell<HashMap<u64, (u64, Rc<Kept>)>>,
    heights: RefCell<Heights>,
    pub(super) streaming: RefCell<Option<Streaming>>,
}

pub(super) struct Kept {
    rows: Vec<Line<'static>>,
    heights: RefCell<Option<(u16, Rc<[usize]>)>>,
    wide: Vec<super::horizontal::Block>,
}

impl Kept {
    pub(super) fn new(rows: Vec<Line<'static>>) -> Rc<Kept> {
        Self::with_blocks(rows, Vec::new())
    }

    pub(super) fn with_blocks(rows: Vec<Line<'static>>, wide: Vec<super::horizontal::Block>) -> Rc<Kept> {
        Rc::new(Kept { rows, heights: RefCell::new(None), wide })
    }

    pub(super) fn rows(&self) -> &[Line<'static>] {
        &self.rows
    }

    fn heights(&self, width: u16, measure: &mut Heights) -> Rc<[usize]> {
        let mut kept = self.heights.borrow_mut();
        if let Some((_, heights)) = kept.as_ref().filter(|(at, _)| *at == width) {
            return heights.clone();
        }
        let heights: Rc<[usize]> = self.rows.iter().map(|line| measure.of(line, width)).collect();
        *kept = Some((width, heights.clone()));
        heights
    }
}

pub(super) struct Streaming {
    pub(super) index: usize,
    pub(super) markdown_key: u64,
    pub(super) visible: String,
    pub(super) progress: Progress,
    pub(super) tail: Vec<(Line<'static>, bool)>,
    pub(super) rows_key: u64,
    pub(super) wrapped: usize,
    pub(super) settled: Vec<Rc<Kept>>,
    pub(super) last: Option<(u64, Rc<Kept>)>,
}

#[derive(Default)]
struct Heights {
    now: HashMap<u64, usize>,
    before: HashMap<u64, usize>,
}

impl Heights {
    fn roll(&mut self, rows: usize) {
        if self.now.len() > 4 * rows + 4096 {
            self.before = std::mem::take(&mut self.now);
        }
    }

    fn of(&mut self, line: &Line<'static>, width: u16) -> usize {
        let key = height_key(line, width);
        if let Some(rows) = self.now.get(&key) {
            return *rows;
        }
        let rows = self.before.get(&key).copied().unwrap_or_else(|| Paragraph::new(line.clone()).wrap(Wrap { trim: false }).line_count(width));
        self.now.insert(key, rows);
        rows
    }
}

pub(super) fn fingerprint(value: impl Hash) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

impl ChatCache {
    pub(super) fn kept(&self, revision: u64, key: u64) -> Option<Rc<Kept>> {
        match self.kept.borrow().get(&revision) {
            Some((kept_key, rows)) if *kept_key == key => Some(rows.clone()),
            _ => None,
        }
    }

    pub(super) fn keep(&self, revision: u64, key: u64, rows: Rc<Kept>) {
        self.kept.borrow_mut().insert(revision, (key, rows));
    }

    pub(super) fn keep_only(&self, current: impl Fn(u64) -> bool) {
        self.kept.borrow_mut().retain(|revision, _| current(*revision));
    }

    pub(super) fn kept_count(&self) -> usize {
        self.kept.borrow().len()
    }

    pub(super) fn heights(&self, lines: &[Line<'static>], width: u16) -> Vec<usize> {
        let width = width.max(1);
        let mut heights = self.heights.borrow_mut();
        heights.roll(lines.len());
        lines.iter().map(|line| heights.of(line, width)).collect()
    }
}

fn height_key(line: &Line<'_>, width: u16) -> u64 {
    let mut hasher = RowHasher::default();
    width.hash(&mut hasher);
    for span in &line.spans {
        span.content.as_ref().hash(&mut hasher);
    }
    hasher.finish()
}

#[derive(Default)]
struct RowHasher(u64);

impl Hasher for RowHasher {
    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let mut word = [0u8; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            self.0 = (self.0.rotate_left(5) ^ u64::from_le_bytes(word)).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
        }
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct Renderer {
    new_painter: bool,
    new_virtual_list: bool,
}

impl Renderer {
    pub(super) fn from_env() -> Self {
        Self {
            new_painter: crate::config::env_flag("CLAUDE_CODE_NEW_PAINTER") == Some(true),
            new_virtual_list: crate::config::env_flag("CLAUDE_CODE_NEW_VIRTUAL_LIST") == Some(true),
        }
    }

    fn range(self, heights: &[usize], top: usize, height: usize, total: usize) -> (usize, usize, usize) {
        if !self.new_virtual_list || top <= total / 2 {
            return shown(heights, top, height);
        }
        // A bottom-pinned transcript need not walk back through its entire history.
        let mut above = total;
        let mut last = heights.len();
        while last > 0 && above - heights[last - 1] >= top + height {
            last -= 1;
            above -= heights[last];
        }
        let mut first = last;
        while first > 0 && above > top {
            first -= 1;
            above -= heights[first];
        }
        (first, last, top - above)
    }
}

pub(super) struct Rows {
    pub(super) lines: Vec<Line<'static>>,
    splices: Vec<(usize, Rc<Kept>)>,
}

impl Rows {
    pub(super) fn new(lines: Vec<Line<'static>>, splices: Vec<(usize, Rc<Kept>)>) -> Rows {
        debug_assert!(splices.windows(2).all(|pair| pair[0].0 < pair[1].0));
        debug_assert!(splices.last().is_none_or(|(at, _)| *at < lines.len()));
        Rows { lines, splices }
    }

    fn parts(&self) -> impl Iterator<Item = Part<'_>> {
        let mut splices = self.splices.iter().peekable();
        self.lines.iter().enumerate().map(move |(index, line)| match splices.next_if(|(at, _)| *at == index) {
            Some((_, kept)) => Part::Kept(kept),
            None => Part::Own(line),
        })
    }

    pub(super) fn into_lines(self) -> Vec<Line<'static>> {
        if self.splices.is_empty() {
            return self.lines;
        }
        let extra: usize = self.splices.iter().map(|(_, kept)| kept.rows.len()).sum();
        let mut out = Vec::with_capacity(self.lines.len() + extra);
        let mut splices = self.splices.into_iter().peekable();
        for (index, line) in self.lines.into_iter().enumerate() {
            match splices.next_if(|(at, _)| *at == index) {
                Some((_, kept)) => match Rc::try_unwrap(kept) {
                    Ok(kept) => out.extend(kept.rows),
                    Err(kept) => out.extend_from_slice(&kept.rows),
                },
                None => out.push(line),
            }
        }
        out
    }

    pub(super) fn last(&self) -> Option<&Line<'static>> {
        let mut splices = self.splices.iter().rev().peekable();
        for index in (0..self.lines.len()).rev() {
            match splices.next_if(|(at, _)| *at == index) {
                Some((_, kept)) => {
                    if let Some(line) = kept.rows.last() {
                        return Some(line);
                    }
                }
                None => return Some(&self.lines[index]),
            }
        }
        None
    }

    pub(super) fn pop(&mut self) {
        let Some(index) = self.lines.len().checked_sub(1) else { return };
        if self.splices.last().is_some_and(|(at, _)| *at == index) {
            let (_, kept) = self.splices.pop().expect("a splice");
            self.lines.pop();
            match kept.rows.split_last() {
                Some((_, rest)) => self.lines.extend_from_slice(rest),
                None => self.pop(),
            }
        } else {
            self.lines.pop();
        }
    }

    pub(super) fn heights(&self, cache: &ChatCache, width: u16) -> Vec<usize> {
        let width = width.max(1);
        let mut heights = cache.heights.borrow_mut();
        heights.roll(self.lines.len());
        let mut out = Vec::with_capacity(self.lines.len());
        for part in self.parts() {
            match part {
                Part::Own(line) => out.push(heights.of(line, width)),
                Part::Kept(kept) => out.extend_from_slice(&kept.heights(width, &mut heights)),
            }
        }
        out
    }

    pub(super) fn visible(&self, heights: &[usize], top: usize, area: ratatui::layout::Rect, view: &mut super::horizontal::View) -> Paragraph<'static> {
        let range = shown(heights, top, area.height as usize);
        self.viewport(heights, top, area, view, range)
    }

    pub(super) fn paint(
        &self, heights: &[usize], top: usize, total: usize, area: ratatui::layout::Rect,
        view: &mut super::horizontal::View, renderer: Renderer, buffer: &mut ratatui::buffer::Buffer,
    ) {
        let range = renderer.range(heights, top, area.height as usize, total);
        if !renderer.new_painter {
            self.viewport(heights, top, area, view, range).render(area, buffer);
            return;
        }
        // Paint each visible subtree into its own clipped rectangle. A wrap
        // above the viewport belongs only to the first subtree.
        let (first, last, mut skip) = range;
        let mut rest = area;
        self.visit(first, last, |at, rows, blocks, from| {
            let height = (heights[at..at + rows.len()].iter().sum::<usize>() - skip).min(rest.height as usize) as u16;
            let mut lines = rows.to_vec();
            for block in blocks {
                block.register(view, area, top, at - from, heights);
                block.paint_scrolled(from, &mut lines);
            }
            Paragraph::new(lines).wrap(Wrap { trim: false }).scroll((skip.min(u16::MAX as usize) as u16, 0))
                .render(ratatui::layout::Rect { height, ..rest }, buffer);
            rest.y += height;
            rest.height -= height;
            skip = 0;
        });
    }

    fn viewport(
        &self, heights: &[usize], top: usize, area: ratatui::layout::Rect, view: &mut super::horizontal::View,
        (first, last, skip): (usize, usize, usize),
    ) -> Paragraph<'static> {
        let mut lines = Vec::with_capacity(last - first);
        self.visit(first, last, |at, rows, blocks, from| {
            let start = lines.len();
            lines.extend_from_slice(rows);
            for block in blocks {
                block.register(view, area, top, at - from, heights);
                block.paint_scrolled(from, &mut lines[start..]);
            }
        });
        Paragraph::new(lines).wrap(Wrap { trim: false }).scroll((skip.min(u16::MAX as usize) as u16, 0))
    }

    fn visit(&self, first: usize, last: usize, mut draw: impl FnMut(usize, &[Line<'static>], &[super::horizontal::Block], usize)) {
        let mut at = 0;
        for part in self.parts() {
            if at >= last {
                break;
            }
            match part {
                Part::Own(line) => {
                    if at >= first {
                        draw(at, std::slice::from_ref(line), &[], 0);
                    }
                    at += 1;
                }
                Part::Kept(kept) => {
                    let count = kept.rows.len();
                    if at + count > first {
                        let from = first.saturating_sub(at);
                        let rows = &kept.rows[from..(last - at).min(count)];
                        if !rows.is_empty() {
                            draw(at + from, rows, &kept.wide, from);
                        }
                    }
                    at += count;
                }
            }
        }
    }
}

enum Part<'a> {
    Own(&'a Line<'static>),
    Kept(&'a Kept),
}

fn shown(heights: &[usize], top: usize, height: usize) -> (usize, usize, usize) {
    let mut first = 0;
    let mut above = 0;
    while first < heights.len() && above + heights[first] <= top {
        above += heights[first];
        first += 1;
    }
    let mut last = first;
    let mut shown = above;
    while last < heights.len() && shown < top + height {
        shown += heights[last];
        last += 1;
    }
    (first, last, top - above)
}

pub(super) fn visible(lines: Vec<Line<'static>>, heights: &[usize], top: usize, height: usize) -> Paragraph<'static> {
    let (first, last, skip) = shown(heights, top, height);
    let lines: Vec<Line<'static>> = lines.into_iter().skip(first).take(last - first).collect();
    Paragraph::new(lines).wrap(Wrap { trim: false }).scroll((skip.min(u16::MAX as usize) as u16, 0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::style::{Color, Style};
    use ratatui::text::Span;
    use ratatui::widgets::Widget;

    fn sample() -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        for index in 0..40 {
            let words = "word ".repeat(index % 9 + 1);
            lines.push(Line::from(vec![
                Span::styled(format!("{index:02} "), Style::default().fg(Color::Red)),
                Span::raw(words),
                Span::raw(if index % 5 == 0 { "        " } else { "" }),
            ]));
            if index % 7 == 0 {
                lines.push(Line::from(""));
                lines.push(Line::from("   "));
            }
        }
        lines
    }

    fn spliced(lines: &[Line<'static>]) -> Rows {
        let mut own = Vec::new();
        let mut splices = Vec::new();
        let mut index = 0;
        let mut run = 0;
        while index < lines.len() {
            let take = if run % 3 == 1 { run % 6 - 1 } else { run % 6 };
            if run % 3 == 1 {
                let end = (index + take).min(lines.len());
                splices.push((own.len(), Kept::new(lines[index..end].to_vec())));
                own.push(Line::from("stand-in"));
                index = end;
            } else {
                own.extend_from_slice(&lines[index..(index + take.max(1)).min(lines.len())]);
                index = (index + take.max(1)).min(lines.len());
            }
            run += 1;
        }
        Rows::new(own, splices)
    }

    #[test]
    fn heights_add_up_to_the_paragraphs_count() {
        let cache = ChatCache::default();
        for width in [1, 3, 7, 12, 30, 80] {
            let lines = sample();
            let whole = Paragraph::new(lines.clone()).wrap(Wrap { trim: false }).line_count(width);
            assert_eq!(cache.heights(&lines, width).iter().sum::<usize>(), whole, "width {width}");
            assert_eq!(cache.heights(&lines, width).iter().sum::<usize>(), whole, "kept, width {width}");
            let rows = spliced(&lines);
            assert_eq!(rows.heights(&cache, width), cache.heights(&lines, width), "spliced, width {width}");
        }
    }

    #[test]
    fn the_visible_rows_draw_as_the_whole_scrolled_paragraph() {
        let cache = ChatCache::default();
        for width in [5u16, 11, 24] {
            let lines = sample();
            let heights = cache.heights(&lines, width);
            let rows = spliced(&lines);
            let total: usize = heights.iter().sum();
            for height in [1u16, 4, 9] {
                for top in 0..total.saturating_sub(height as usize) + 2 {
                    let area = Rect::new(0, 0, width, height);
                    let mut whole = Buffer::empty(area);
                    Paragraph::new(lines.clone()).wrap(Wrap { trim: false }).scroll((top as u16, 0)).render(area, &mut whole);
                    let mut part = Buffer::empty(area);
                    visible(lines.clone(), &heights, top, height as usize).render(area, &mut part);
                    assert_eq!(part, whole, "width {width} height {height} top {top}");
                    let mut shared = Buffer::empty(area);
                    rows.visible(&heights, top, area, &mut Default::default()).render(area, &mut shared);
                    assert_eq!(shared, whole, "spliced, width {width} height {height} top {top}");
                }
            }
        }
    }

    #[test]
    fn new_painter_clips_wrapped_subtrees_without_moving_the_next_reply() {
        let cache = ChatCache::default();
        let lines = sample();
        let rows = spliced(&lines);
        let area = Rect::new(2, 1, 11, 7);
        let heights = rows.heights(&cache, area.width);
        let total = heights.iter().sum::<usize>();
        for top in 0..=total - area.height as usize {
            let mut expected = Buffer::empty(area);
            rows.visible(&heights, top, area, &mut Default::default()).render(area, &mut expected);
            let mut painted = Buffer::empty(area);
            rows.paint(&heights, top, total, area, &mut Default::default(),
                Renderer { new_painter: true, new_virtual_list: true }, &mut painted);
            assert_eq!(painted, expected, "top {top}");
        }
    }

    #[test]
    fn new_virtual_list_finds_wrapped_tail_and_partial_first_row() {
        let renderer = Renderer { new_virtual_list: true, ..Default::default() };
        let heights = [4, 1, 3, 7, 2, 1, 2];
        for top in 0..=20 {
            for height in 1..=8 {
                assert_eq!(renderer.range(&heights, top, height, 20), shown(&heights, top, height));
            }
        }
    }

    #[test]
    fn spliced_rows_read_as_the_rows_written_out() {
        let lines = sample();
        let mut rows = spliced(&lines);
        assert_eq!(rows.last(), lines.last());
        let mut expected = lines.clone();
        for _ in 0..lines.len() {
            rows.pop();
            expected.pop();
            assert_eq!(rows.last(), expected.last());
        }
        assert_eq!(spliced(&lines).into_lines(), lines);
        let lone = Rows::new(vec![Line::from("a"), Line::from("stand-in")], vec![(1, Kept::new(vec![Line::from("b"), Line::from("c")]))]);
        assert_eq!(lone.last(), Some(&Line::from("c")));
        assert_eq!(lone.into_lines(), vec![Line::from("a"), Line::from("b"), Line::from("c")]);
    }

    #[test]
    fn rows_are_kept_only_for_their_key_and_revision() {
        let cache = ChatCache::default();
        assert!(cache.kept(1, 10).is_none());
        cache.keep(1, 10, Kept::new(vec![Line::from("row")]));
        assert_eq!(cache.kept(1, 10).map(|kept| kept.rows().to_vec()), Some(vec![Line::from("row")]));
        assert!(cache.kept(1, 11).is_none());
        assert!(cache.kept(2, 10).is_none());
        cache.keep(2, 11, Kept::new(Vec::new()));
        cache.keep_only(|revision| revision == 2);
        assert_eq!(cache.kept_count(), 1);
    }
}

#[cfg(test)]
mod streaming_tests {
    use super::super::markdown::Theme;
    use super::super::{reply_markdown, reply_rows, streaming_reply_rows, typing_line};
    use super::*;

    fn fresh(text: &str, active: bool, theme: &Theme, width: usize, prose_width: usize) -> Vec<Line<'static>> {
        let (markdown, bullet) = reply_markdown(text, true, active, theme, true, (width.saturating_sub(2), false));
        if markdown.is_empty() {
            return Vec::new();
        }
        reply_rows(markdown, bullet, width, prose_width, typing_line(text, true))
    }

    #[test]
    fn a_streaming_reply_draws_as_a_fresh_draw_does() {
        let theme = Theme::for_name("dark");
        let cache = ChatCache::default();
        let first = "Intro line that is long enough to wrap at a narrow width.\n\n- item one\n- item two\n\n```rust\nfn main() {}\n```\nAfter the code, a [link](https://example.com).\n| a | b |\n|---|---|\n| 1 | 2 |\nend\n";
        let second = "A different reply.\n\nWith its own lines.\n";
        let mut step = 0;
        for (reply, index) in [(first, 4), (second, 4), (first, 9)] {
            let mut sent = 0;
            while sent <= reply.len() {
                let text = &reply[..sent];
                let width = if step % 37 < 20 { 80 } else { 23 };
                let prose_width = width.min(60);
                let active = step % 11 != 0;
                let rows_key = fingerprint((width, prose_width, active));
                let kept = streaming_reply_rows(&cache, index, text, active, &theme, true, (7, rows_key), width, prose_width);
                let rows: Vec<Line<'static>> = kept.iter().flat_map(|kept| kept.rows().to_vec()).collect();
                assert_eq!(rows, fresh(text, active, &theme, width, prose_width), "step {step} at {sent} width {width}");
                sent += 3;
                step += 1;
            }
        }
    }
}
