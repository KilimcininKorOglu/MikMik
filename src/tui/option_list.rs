use std::collections::HashSet;

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use bun_width::StringWidth;

use crate::tui::markdown::Theme;

pub(super) enum Row {
    Heading(Vec<Span<'static>>),
    Item(Item),
}

#[derive(Default)]
pub(super) struct Item {
    pub icon: Option<String>,
    pub icon_style: Option<Style>,
    pub label: String,
    pub meta: Vec<String>,
    pub description: Option<String>,
}

impl Item {
    fn lines(&self) -> usize {
        if self.description.as_deref().is_some_and(|text| !text.is_empty()) { 2 } else { 1 }
    }

    fn facts(&self) -> Vec<&str> {
        self.meta.iter().map(String::as_str).filter(|text| !text.is_empty()).collect()
    }
}

pub(super) fn visible_rows(term_rows: usize, chrome: usize, fullscreen: bool) -> usize {
    if fullscreen {
        term_rows.saturating_sub(2 + chrome).max(1)
    } else {
        (term_rows / 2).max(7).min(term_rows.saturating_sub(1 + chrome)).max(1)
    }
}

pub(super) fn menu_counts_hidden(fullscreen: bool) -> bool {
    !fullscreen && !crate::terminal_setup::screen_reader()
}

pub(super) fn menu_more_line(above: usize, below: usize, dim: Style) -> Line<'static> {
    let mut spans = vec![Span::raw("  ")];
    for (arrow, more) in [("\u{2191}", above), ("\u{2193}", below)] {
        if more > 0 {
            spans.push(Span::raw("  "));
            spans.push(Span::styled(format!("{arrow} {more} more"), dim));
        }
    }
    Line::from(spans)
}

pub(super) fn indent(indent: &'static str, line: Line<'static>) -> Line<'static> {
    if line.spans.iter().all(|span| span.content.trim().is_empty()) {
        return Line::default();
    }
    let mut spans = vec![Span::raw(indent)];
    spans.extend(line.spans);
    Line::from(spans)
}

struct Layout {
    starts: Vec<usize>,
    item_of_child: Vec<usize>,
    item_heights: Vec<usize>,
    item_starts: Vec<usize>,
    lines: Lines,
    cursor: usize,
}

fn layout(rows: &[Row], cursor: usize, visible: usize, counted: bool) -> Layout {
    let heights: Vec<usize> = rows
        .iter()
        .map(|row| match row {
            Row::Heading(_) => 1,
            Row::Item(item) => item.lines(),
        })
        .collect();
    let total: usize = heights.iter().sum();
    let visible = visible.max(1);
    let overflow = !counted && total > visible;
    let span = if overflow { visible.saturating_sub(2).max(1) } else { visible };
    let markers = usize::from(overflow && span + 2 == visible);
    let mut headings = HashSet::new();
    let mut item_heights = Vec::new();
    let mut starts = Vec::new();
    let mut item_of_child = Vec::new();
    let mut line = 0;
    for (row, height) in rows.iter().zip(&heights) {
        starts.push(line);
        item_of_child.push(item_heights.len());
        match row {
            Row::Heading(_) => {
                headings.insert(line);
                line += 1;
            }
            Row::Item(_) => {
                let height = (*height).min(span);
                item_heights.push(height);
                line += height;
            }
        }
    }
    let line_count = line;
    let mut boundaries = HashSet::new();
    let mut item_starts = Vec::new();
    let mut next = 0;
    for line in 0..line_count {
        if line >= next {
            boundaries.insert(line);
            if !headings.contains(&line) {
                next = line + item_heights[item_starts.len()];
                item_starts.push(line);
            }
        }
    }
    let cursor = cursor.min(item_heights.len().saturating_sub(1));
    let lines = Lines::new(line_count, span, markers, headings, boundaries);
    Layout { starts, item_of_child, item_heights, item_starts, lines, cursor }
}

pub(super) fn page(rows: &[Row], cursor: usize, visible: usize, down: bool, wrap: bool, scroll: &Scroll) -> usize {
    let layout = layout(rows, cursor, visible, false);
    let count = layout.item_heights.len();
    if count == 0 {
        return 0;
    }
    let cursor = layout.cursor;
    let lines = &layout.lines;
    let start = lines.window(layout.item_starts[cursor] as i64, scroll.pin());
    lines.page(&layout.item_starts, cursor, lines.end(start) - start, down, wrap)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn render(
    rows: &[Row], cursor: usize, idle: bool, visible: usize, width: usize, theme: &Theme, accent: Style, scroll: &Scroll,
) -> Vec<Line<'static>> {
    draw(rows, cursor, idle, visible, width, theme, accent, theme.dim_style(), scroll, false)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn render_with_meta_style(
    rows: &[Row], cursor: usize, idle: bool, visible: usize, width: usize, theme: &Theme, accent: Style, meta_style: Style, scroll: &Scroll,
) -> Vec<Line<'static>> {
    draw(rows, cursor, idle, visible, width, theme, accent, meta_style, scroll, false)
}

pub(super) fn render_counted(
    rows: &[Row], cursor: usize, visible: usize, width: usize, theme: &Theme, accent: Style, scroll: &Scroll,
) -> Vec<Line<'static>> {
    draw(rows, cursor, false, visible, width, theme, accent, theme.dim_style(), scroll, true)
}

#[allow(clippy::too_many_arguments)]
fn draw(
    rows: &[Row], cursor: usize, idle: bool, visible: usize, width: usize, theme: &Theme, accent: Style, meta_style: Style,
    scroll: &Scroll, counted: bool,
) -> Vec<Line<'static>> {
    use super::hit::Target;
    if super::panel::lists_read_by_number() {
        return read_lines(rows, width, scroll);
    }
    let dim = theme.dim_style();
    let Layout { starts, item_of_child, item_heights, item_starts, lines, cursor } = layout(rows, cursor, visible, counted);
    let inside = lines.markers > 0;
    let frame = scroll.frame(lines, item_starts, cursor, if inside { Some(visible.max(1)) } else { None }, inside);
    let bar = scroll.bar().filter(|_| super::hit::tracking());
    let content = if bar.is_some() { width.saturating_sub(2) } else { width };
    let columns = Columns::new(rows, content);
    let marker = |text: String, count: usize, down: bool| {
        let mark = super::hit::mark(Target::list_button(scroll, Cmd::Edge(down)));
        let said = crate::terminal_io::screen_reader::spoken(&crate::terminal_io::screen_reader::more(count, down));
        Line::from(vec![Span::raw(" "), Span::styled(" ", mark), Span::styled(text, meta_style.patch(mark).patch(said))])
    };
    let mut above = Vec::new();
    let mut window = Vec::new();
    let mut below = Vec::new();
    if frame.above > 0 {
        let line = marker(format!("\u{2191} {} more", frame.above), frame.above, false);
        if inside { window.push(line) } else { above.push(line) }
    }
    for (index, row) in rows.iter().enumerate() {
        if starts[index] < frame.start || starts[index] >= frame.end {
            continue;
        }
        match row {
            Row::Heading(spans) => {
                let mut line = if spans.is_empty() {
                    Line::default()
                } else {
                    let mut line = vec![Span::raw("  ")];
                    line.extend(truncate_spans(spans, content.saturating_sub(2)));
                    Line::from(line)
                };
                super::hit::tag_line(&mut line, &Target::area(scroll));
                window.push(line);
            }
            Row::Item(item) => {
                let index = item_of_child[index];
                let focused = index == cursor;
                let hidden = crate::terminal_io::screen_reader::spoken(crate::terminal_io::screen_reader::HIDDEN);
                let gutter = if !focused {
                    vec![Span::styled("  ", hidden)]
                } else {
                    vec![Span::styled("\u{276f}", (if idle { dim } else { accent }).patch(hidden)), Span::raw(" ")]
                };
                let label_style = if focused && !idle { accent } else { Style::default() };
                let mut item_lines = columns.item(item, gutter, label_style, item_heights[index], dim, meta_style);
                let target = if idle {
                    Target::area(scroll)
                } else {
                    Target::list_option("list", scroll, index, super::hit::presses(crossterm::event::KeyCode::Enter, 1))
                };
                super::hit::tag_rows(&mut item_lines, &target, 0, content);
                window.extend(item_lines);
            }
        }
    }
    for _ in 0..frame.spare {
        window.push(Line::default());
    }
    if frame.below > 0 {
        let line = marker(format!("\u{2193} {} more", frame.below), frame.below, true);
        if inside { window.push(line) } else { below.push(line) }
    }
    if let Some(bar) = bar {
        attach_bar(&mut window, content, &bar, scroll, theme);
    }
    above.extend(window);
    above.extend(below);
    above
}

fn read_lines(rows: &[Row], width: usize, scroll: &Scroll) -> Vec<Line<'static>> {
    let mut headings: Vec<(usize, Line<'static>)> = Vec::new();
    let mut options = Vec::new();
    for row in rows {
        match row {
            Row::Heading(spans) => headings.push((options.len(), Line::from(spans.clone()))),
            Row::Item(item) => {
                let facts = item.facts().join(" \u{b7} ");
                options.push(super::panel::read_item(options.len() + 1, said_icon(item).as_deref(), &item.label, Some(&facts), item.description.as_deref()));
            }
        }
    }
    if options.is_empty() {
        return Vec::new();
    }
    let count = options.len();
    let entry = scroll.0.lock().reader.clone();
    let mut headings = headings.into_iter().peekable();
    let mut out = Vec::new();
    for (index, text) in super::panel::reader_lines(options, &entry, false).into_iter().enumerate() {
        while let Some((_, heading)) = headings.next_if(|(at, _)| *at == index.min(count)) {
            out.push(heading);
        }
        out.extend(super::panel::wrap_under(&text, width + 1).into_iter().map(Line::from));
    }
    out
}

fn said_icon(item: &Item) -> Option<String> {
    use crate::terminal_io::screen_reader::{said, Status};
    let icon = item.icon.as_deref()?;
    item.icon_style.and_then(said).or_else(|| Status::of_icon(icon).map(|status| status.label().to_string())).or_else(|| Some(icon.trim().to_string()))
}

pub(super) fn read_by_number(rows: impl FnOnce() -> Vec<Row>, width: usize, scroll: &Scroll) -> Option<Vec<Line<'static>>> {
    super::panel::lists_read_by_number().then(|| read_lines(&rows(), width, scroll))
}

pub(super) fn read_key(count: usize, scroll: &Scroll, cursor: &mut usize, key: crossterm::event::KeyEvent) -> Option<crossterm::event::KeyEvent> {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use super::panel::ReaderKey;
    if !super::panel::lists_read_by_number() {
        return Some(key);
    }
    let typed = matches!(key.code, KeyCode::Char(c) if !c.is_ascii_digit() && c != ' ' && !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT));
    if key.code == KeyCode::Esc || typed {
        return Some(key);
    }
    match scroll.0.lock().reader.key(key, count, false, &|_| false) {
        (ReaderKey::Submit, Some(at)) => {
            *cursor = at;
            Some(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
        }
        (ReaderKey::Pass | ReaderKey::Cancel, _) => Some(key),
        _ => None,
    }
}

pub(super) fn attach_bar(lines: &mut [Line<'static>], content: usize, bar: &Bar, scroll: &Scroll, theme: &Theme) {
    use super::hit::{Part, Target};
    let parts = bar_parts(bar);
    let dim = theme.dim_style();
    for (line, part) in lines.iter_mut().zip(parts) {
        let used = line.width();
        if used < content {
            line.spans.push(Span::raw(" ".repeat(content - used)));
        }
        line.spans.push(Span::styled(" ", super::hit::mark(Target::bar(Part::Gap, scroll))));
        let (glyph, style) = match part {
            Part::Up => ("\u{2191}", dim),
            Part::Down => ("\u{2193}", dim),
            Part::Thumb => ("\u{2503}", Style::default()),
            Part::Track | Part::Gap => ("\u{2502}", dim),
        };
        line.spans.push(Span::styled(glyph, style.patch(super::hit::mark(Target::bar(part, scroll)))));
    }
}

pub(super) fn bar_parts(bar: &Bar) -> Vec<super::hit::Part> {
    use super::hit::Part;
    if bar.total <= bar.visible || bar.height < 1 {
        return Vec::new();
    }
    let arrows = bar.arrows && bar.height >= 5;
    let track = if arrows { bar.height - 2 } else { bar.height };
    let (top, size) = thumb(bar.offset, bar.visible, bar.total, track);
    let mut parts = Vec::with_capacity(bar.height);
    if arrows {
        parts.push(Part::Up);
    }
    parts.extend(std::iter::repeat_n(Part::Track, top));
    parts.extend(std::iter::repeat_n(Part::Thumb, size));
    parts.extend(std::iter::repeat_n(Part::Track, track - top - size));
    if arrows {
        parts.push(Part::Down);
    }
    parts
}

fn js_round(value: f64) -> i64 {
    (value + 0.5).floor() as i64
}

pub(super) fn thumb(offset: usize, visible: usize, total: usize, height: usize) -> (usize, usize) {
    let height = height as i64;
    let size = js_round(visible as f64 / total as f64 * height as f64).clamp(1, (height - 1).max(1));
    let room = height - size;
    let scrollable = total as i64 - visible as i64;
    let offset = offset as i64;
    let top = if offset <= 0 {
        0
    } else if offset >= scrollable {
        room
    } else {
        let top = js_round(offset as f64 / scrollable as f64 * room as f64);
        if room < 2 { top } else { top.clamp(1, room - 1) }
    };
    (top.max(0) as usize, size as usize)
}

pub(super) fn bar_offset(top: i64, visible: usize, total: usize, height: usize) -> usize {
    let (_, size) = thumb(0, visible, total, height);
    let room = height as i64 - size as i64;
    let scrollable = total as i64 - visible as i64;
    let offset = if top <= 0 {
        0
    } else if top >= room {
        scrollable
    } else {
        let offset = js_round(top as f64 / room as f64 * scrollable as f64);
        if scrollable < 2 { offset } else { offset.clamp(1, scrollable - 1) }
    };
    offset.max(0) as usize
}

fn before(item_starts: &[usize], count: usize) -> Vec<usize> {
    let mut out = Vec::with_capacity(count + 1);
    let mut seen = 0;
    for line in 0..=count {
        while seen < item_starts.len() && item_starts[seen] < line {
            seen += 1;
        }
        out.push(seen);
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Cmd {
    Edge(bool),
    By(i64),
    Bar(usize),
    Select(usize),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Bar {
    pub offset: usize,
    pub visible: usize,
    pub total: usize,
    pub height: usize,
    pub arrows: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Frame {
    pub start: usize,
    pub end: usize,
    pub spare: usize,
    pub fits: bool,
    pub above: usize,
    pub below: usize,
}

struct Drawn {
    lines: Lines,
    item_starts: Vec<usize>,
    before: Vec<usize>,
    cursor: usize,
    bar: Bar,
    fits: bool,
    page_size: i64,
}

#[derive(Default)]
struct ScrollState {
    pane: Option<(String, Bar)>,
    pin: Option<i64>,
    drawn: Option<Drawn>,
    reader: super::panel::ReaderEntry,
}

#[derive(Clone, Default)]
pub(super) struct Scroll(std::sync::Arc<parking_lot::Mutex<ScrollState>>);

impl PartialEq for Scroll {
    fn eq(&self, other: &Scroll) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for Scroll {}

impl std::fmt::Debug for Scroll {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Scroll").field(&self.pin()).finish()
    }
}

impl Scroll {
    fn pin(&self) -> Option<i64> {
        self.0.lock().pin
    }

    pub(super) fn frame(&self, lines: Lines, item_starts: Vec<usize>, cursor: usize, bar_height: Option<usize>, arrows: bool) -> Frame {
        let mut state = self.0.lock();
        let count = lines.count as usize;
        let before = before(&item_starts, count);
        let items = item_starts.len();
        if count == 0 || items == 0 {
            state.drawn = None;
            return Frame { fits: true, ..Frame::default() };
        }
        let cursor = cursor.min(items - 1);
        let line = item_starts[cursor] as i64;
        state.pin = state.pin.map(|pin| lines.window(line, Some(pin)));
        let start = state.pin.unwrap_or_else(|| lines.window(line, None));
        let end = lines.end(start);
        let fits = end - start >= lines.count;
        let spare = if fits { 0 } else { (lines.capacity - lines.marker_lines(start, end) - end + start).max(0) };
        let (start, end, spare) = (start as usize, end as usize, spare as usize);
        let visible = end - start + spare;
        let bar = Bar { offset: start, visible, total: count, height: bar_height.unwrap_or(visible), arrows };
        let frame = Frame { start, end, spare, fits, above: before[start], below: items - before[end] };
        state.drawn = Some(Drawn { lines, item_starts, before, cursor, bar, fits, page_size: (end - start) as i64 });
        frame
    }

    pub(super) fn page(&self, cursor: usize, down: bool) -> usize {
        let state = self.0.lock();
        let Some(drawn) = &state.drawn else { return cursor };
        drawn.lines.page(&drawn.item_starts, cursor, drawn.page_size, down, false)
    }

    pub(super) fn is_pane(&self) -> bool {
        self.0.lock().pane.is_some()
    }

    pub(super) fn pane(&self, id: &str, offset: usize, visible: usize, total: usize) {
        let mut state = self.0.lock();
        let bar = Bar { offset, visible, total, height: visible, arrows: true };
        if let Some((_, previous)) = state.pane.as_mut().filter(|(name, _)| name == id) {
            *previous = bar;
        } else {
            state.pane = Some((id.into(), bar));
        }
    }

    pub(super) fn bar(&self) -> Option<Bar> {
        let state = self.0.lock();
        state.pane.as_ref().map(|(_, bar)| *bar).or_else(|| state.drawn.as_ref().filter(|drawn| !drawn.fits).map(|drawn| drawn.bar))
    }

    pub(super) fn apply(&self, cmd: Cmd) -> Vec<crossterm::event::KeyEvent> {
        use crossterm::event::KeyCode;
        let mut state = self.0.lock();
        if let Some((id, bar)) = &mut state.pane {
            let last = bar.total.saturating_sub(bar.visible);
            bar.offset = match cmd {
                Cmd::By(delta) => bar.offset.saturating_add_signed(delta as isize),
                Cmd::Bar(offset) => offset,
                Cmd::Edge(down) => if down { last } else { 0 },
                Cmd::Select(_) => return Vec::new(),
            }.min(last);
            crate::mods::ui::scroll_pane(id, bar.offset as u64);
            return Vec::new();
        }
        let pin = state.pin;
        let Some(drawn) = state.drawn.as_mut() else { return Vec::new() };
        let line = drawn.item_starts[drawn.cursor] as i64;
        let lines = &drawn.lines;
        let (target, cursor) = match cmd {
            Cmd::Select(index) => (Some(lines.window(line, pin)), index.min(drawn.item_starts.len() - 1)),
            cmd => {
                let moved = match cmd {
                    Cmd::Edge(down) => Some(lines.scroll_to(line, pin, if down { lines.count } else { 0 })),
                    Cmd::By(delta) => lines.scroll_by(line, pin, delta),
                    Cmd::Bar(offset) => {
                        let to = if offset + drawn.bar.visible >= drawn.bar.total { lines.latest } else { offset as i64 };
                        Some(lines.scroll_to(line, pin, to))
                    }
                    Cmd::Select(_) => None,
                };
                match moved {
                    Some((start, from, to)) => {
                        let first = drawn.before[from as usize] as i64;
                        let last = drawn.before[to as usize] as i64 - 1;
                        let now = drawn.cursor as i64;
                        (Some(start), if first > last { now } else { now.clamp(first, last) } as usize)
                    }
                    None => (None, drawn.cursor),
                }
            }
        };
        let from = drawn.cursor;
        drawn.cursor = cursor;
        if target.is_some() {
            state.pin = target;
        }
        if cursor >= from {
            super::hit::presses(KeyCode::Down, cursor - from)
        } else {
            super::hit::presses(KeyCode::Up, from - cursor)
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct Lines {
    count: i64,
    capacity: i64,
    markers: i64,
    headings: HashSet<usize>,
    boundaries: HashSet<usize>,
    first: i64,
    last: i64,
    latest: i64,
}

impl Lines {
    pub(super) fn new(count: usize, visible: usize, markers: usize, headings: HashSet<usize>, boundaries: HashSet<usize>) -> Lines {
        let count = count as i64;
        let mut lines = Lines {
            count,
            capacity: (visible + 2 * markers) as i64,
            markers: markers as i64,
            headings,
            boundaries,
            first: 0,
            last: 0,
            latest: 0,
        };
        let mut first = 0;
        while first < count && lines.heading(first) {
            first += 1;
        }
        let mut last = count - 1;
        while last >= 0 && lines.heading(last) {
            last -= 1;
        }
        lines.first = first;
        lines.last = last;
        let mut start = count - 1;
        while start >= 0 {
            if lines.can_start(start) && lines.end(start) < count {
                lines.latest = lines.step(start, 1);
                break;
            }
            start -= 1;
        }
        lines
    }

    pub(super) fn rows(count: usize, visible: usize, markers: usize) -> Lines {
        Lines::new(count, visible, markers, HashSet::new(), (0..count).collect())
    }

    fn heading(&self, line: i64) -> bool {
        line >= 0 && self.headings.contains(&(line as usize))
    }

    fn marker_lines(&self, start: i64, end: i64) -> i64 {
        (if start > self.first { self.markers } else { 0 }) + (if end <= self.last { self.markers } else { 0 })
    }

    fn page(&self, starts: &[usize], cursor: usize, size: i64, down: bool, wrap: bool) -> usize {
        if size >= self.count {
            return cursor;
        }
        let last = starts.len() - 1;
        let cursor = cursor.min(last);
        if self.capacity - 2 * self.markers == 1 {
            return match (down, wrap) {
                (true, true) => (cursor + 1) % starts.len(),
                (true, false) => (cursor + 1).min(last),
                (false, true) => (cursor + last) % starts.len(),
                (false, false) => cursor.saturating_sub(1),
            };
        }
        let from = starts[cursor] as i64;
        let mut line = (from + if down { size } else { -size }).clamp(0, self.count - 1);
        while !self.boundary(line) {
            line -= 1;
        }
        if down {
            starts.partition_point(|&start| start <= line as usize).saturating_sub(1).max(cursor + 1).min(last)
        } else {
            starts.partition_point(|&start| start < line as usize).min(cursor.saturating_sub(1))
        }
    }

    fn boundary(&self, line: i64) -> bool {
        line <= 0 || line >= self.count || self.boundaries.contains(&(line as usize)) || self.heading(line)
    }

    fn next(&self, line: i64) -> i64 {
        let mut next = (line + 1).min(self.count);
        while !self.boundary(next) {
            next += 1;
        }
        next
    }

    fn can_start(&self, line: i64) -> bool {
        self.boundary(line) && !(line > self.first && line <= self.first + self.markers)
    }

    fn step(&self, line: i64, by: i64) -> i64 {
        let mut at = line + by;
        while at > 0 && at < self.count && !self.can_start(at) {
            at += by;
        }
        at.clamp(0, self.count)
    }

    fn end(&self, start: i64) -> i64 {
        let mut end = (start + self.capacity).min(self.count);
        while end > start {
            if self.boundary(end) && end - start + self.marker_lines(start, end) <= self.capacity {
                return end;
            }
            end -= 1;
        }
        self.next(start)
    }

    fn ends_on_heading(&self, start: i64) -> bool {
        let end = self.end(start);
        self.heading(end - 1) && end < self.count
    }

    fn shows_item(&self, start: i64) -> bool {
        (start..self.end(start)).any(|line| !self.heading(line))
    }

    fn window(&self, line: i64, pin: Option<i64>) -> i64 {
        let mut row = line.clamp(0, (self.count - 1).max(0));
        while !self.boundary(row) {
            row -= 1;
        }
        let row_end = self.next(row);
        let need = if row_end > self.last { self.count } else { row_end };
        let mut top = row.min(self.latest);
        while !self.can_start(top) {
            top -= 1;
        }
        let mut lowest = if row <= self.first { 0 } else { top };
        while lowest < top && self.end(lowest) < row_end {
            lowest = self.step(lowest, 1);
        }
        let mut earliest = top.min((need - self.capacity).max(0));
        while earliest < top && (!self.can_start(earliest) || self.end(earliest) < need) {
            earliest += 1;
        }
        let mut start = pin.unwrap_or(earliest).clamp(earliest.min(lowest), lowest);
        while !self.can_start(start) {
            start -= 1;
        }
        if pin.is_some_and(|pin| pin > row) {
            let mut earlier = self.step(start, -1);
            while earlier < start && self.end(earlier) >= need && (self.heading(start - 1) || self.ends_on_heading(start)) {
                start = earlier;
                earlier = self.step(earlier, -1);
            }
        }
        start
    }

    fn scroll_to(&self, line: i64, pin: Option<i64>, target: i64) -> (i64, i64, i64) {
        let now = self.window(line, pin);
        let mut start = target.clamp(0, self.latest);
        while !self.can_start(start) {
            start -= 1;
        }
        let way = if start < now { -1 } else { 1 };
        while start != now
            && start > 0
            && start < self.latest
            && ((self.heading(start - 1) && (way < 0 || !self.heading(start))) || self.ends_on_heading(start) || !self.shows_item(start))
        {
            start = self.step(start, way);
        }
        let start = if self.shows_item(start) { start } else { now };
        let mut from = start;
        let mut to = self.end(start);
        while from < to && self.window(from, Some(start)) != start {
            from += 1;
        }
        while to > from && self.window(to - 1, Some(start)) != start {
            to -= 1;
        }
        (start, from, to)
    }

    fn scroll_by(&self, line: i64, pin: Option<i64>, delta: i64) -> Option<(i64, i64, i64)> {
        if delta == 0 {
            return None;
        }
        let mut start = self.window(line, pin);
        for _ in 0..delta.abs() {
            start = self.step(start, delta.signum());
        }
        Some(self.scroll_to(line, pin, start))
    }
}

struct Columns {
    row_width: usize,
    icon: usize,
    name: usize,
    facts: usize,
}

impl Columns {
    fn new(rows: &[Row], width: usize) -> Columns {
        let items: Vec<&Item> = rows
            .iter()
            .filter_map(|row| match row {
                Row::Item(item) => Some(item),
                Row::Heading(_) => None,
            })
            .collect();
        let row_width = width.saturating_sub(2);
        let icon = items.iter().map(|item| item.icon.as_deref().map_or(0, bun_width::width)).max().unwrap_or(0);
        let with_facts: Vec<&&Item> = items.iter().filter(|item| !item.facts().is_empty()).collect();
        let labels = with_facts.iter().map(|item| item.label.width()).max().unwrap_or(0).min(50);
        let facts_width = with_facts.iter().map(|item| item.facts().join(" \u{b7} ").width()).max().unwrap_or(0);
        let room = row_width as i64 - if icon > 0 { icon as i64 + 1 } else { 0 } - 3;
        let half = (room + 1).div_euclid(2);
        let facts_cap = room - (labels as i64).min(half.max(room - facts_width as i64));
        let facts = if (labels + facts_width) as i64 > room && room < 12 {
            0
        } else {
            let widest = with_facts
                .iter()
                .map(|item| fit_facts(&item.facts(), facts_cap.max(0) as usize).width())
                .max()
                .unwrap_or(0) as i64;
            facts_cap.min(widest).max(0)
        };
        let name = (labels as i64).min(room - facts).max(0) as usize;
        Columns { row_width, icon, name, facts: facts as usize }
    }

    fn item(&self, item: &Item, gutter: Vec<Span<'static>>, label_style: Style, height: usize, dim: Style, meta_style: Style) -> Vec<Line<'static>> {
        let mut spans = gutter;
        let icon_room = if self.icon > 0 && item.icon.is_some() { self.icon + 1 } else { 0 };
        if let Some(icon) = item.icon.clone().filter(|_| self.icon > 0) {
            let pad = self.icon.saturating_sub(icon.width());
            let style = item.icon_style.unwrap_or(dim);
            let said = match crate::terminal_io::screen_reader::said(style) {
                Some(_) => Style::default(),
                None => crate::terminal_io::screen_reader::Status::of_icon(&icon).map_or_else(Style::default, |status| crate::terminal_io::screen_reader::spoken(status.label())),
            };
            spans.push(Span::styled(icon, style.patch(said)));
            spans.push(Span::raw(" ".repeat(pad + 1)));
        }
        let facts = item.facts();
        if self.facts > 0 && !facts.is_empty() {
            let label = truncate(&item.label, self.name);
            let pad = self.name.saturating_sub(label.width());
            spans.push(Span::styled(label, label_style));
            spans.push(Span::raw(" ".repeat(pad + 3)));
            spans.push(Span::styled(truncate(&fit_facts(&facts, self.facts), self.facts), meta_style));
        } else {
            spans.push(Span::styled(truncate(&item.label, self.row_width.saturating_sub(icon_room)), label_style));
        }
        let mut out = vec![Line::from(spans)];
        if height > 1 {
            if let Some(description) = item.description.as_deref().filter(|text| !text.is_empty()) {
                out.push(Line::from(vec![
                    Span::raw(" ".repeat(2 + icon_room)),
                    Span::styled(truncate(description, self.row_width.saturating_sub(icon_room)), dim),
                ]));
            }
        }
        out
    }
}

fn fit_facts(facts: &[&str], width: usize) -> String {
    let mut best = String::new();
    for index in 0..facts.len() {
        let joined = facts[..=index].join(" \u{b7} ");
        if index == 0 || joined.width() <= width {
            best = joined;
        }
    }
    best
}

pub(super) fn truncate(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0;
    for grapheme in bun_width::graphemes::graphemes(text) {
        let w = bun_width::width(grapheme);
        if used + w > width - 1 {
            break;
        }
        out.push_str(grapheme);
        used += w;
    }
    out.push('\u{2026}');
    out
}

pub(super) fn truncate_spans(spans: &[Span<'static>], width: usize) -> Vec<Span<'static>> {
    let total: usize = spans.iter().map(|span| span.content.width()).sum();
    if total <= width {
        return spans.to_vec();
    }
    let mut out = Vec::new();
    let mut left = width.saturating_sub(1);
    for span in spans {
        if left == 0 {
            break;
        }
        let text = span.content.as_ref();
        if text.width() <= left {
            left -= text.width();
            out.push(span.clone());
        } else {
            let mut cut = String::new();
            for grapheme in bun_width::graphemes::graphemes(text) {
                let w = bun_width::width(grapheme);
                if w > left {
                    break;
                }
                cut.push_str(grapheme);
                left -= w;
            }
            out.push(Span::styled(cut, span.style));
            left = 0;
        }
    }
    let style = spans.last().map(|span| span.style).unwrap_or_default();
    out.push(Span::styled("\u{2026}", style));
    out
}

pub(super) fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut out = Vec::new();
    for paragraph in text.split('\n') {
        let mut line = String::new();
        let mut used = 0;
        for word in paragraph.split(' ') {
            let w = word.width();
            if used > 0 && used + 1 + w > width {
                out.push(std::mem::take(&mut line));
                used = 0;
            } else if used > 0 || (!line.is_empty()) {
                line.push(' ');
                used += 1;
            }
            if w > width {
                for grapheme in bun_width::graphemes::graphemes(word) {
                    let cw = bun_width::width(grapheme);
                    if used + cw > width {
                        out.push(std::mem::take(&mut line));
                        used = 0;
                    }
                    line.push_str(grapheme);
                    used += cw;
                }
            } else {
                line.push_str(word);
                used += w;
            }
        }
        out.push(line);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(label: &str, description: Option<&str>) -> Row {
        Row::Item(Item { label: label.into(), description: description.map(str::to_string), ..Item::default() })
    }

    fn text(lines: &[Line]) -> Vec<String> {
        lines.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>().trim_end().to_string()).collect()
    }

    #[test]
    fn two_line_rows_leave_a_spare_line_before_the_more_row() {
        let rows: Vec<Row> = (0..33).map(|index| item(&format!("E{index}"), Some("summary"))).collect();
        let theme = Theme::default();
        let lines = render(&rows, 0, false, 22, 74, &theme, Style::default().fg(theme.suggestion), &Scroll::default());
        assert_eq!(lines.len(), 22);
        let text = text(&lines);
        assert_eq!(text[0], "\u{276f} E0");
        assert_eq!(text[19], "  summary");
        assert_eq!(text[20], "");
        assert_eq!(text[21], "  \u{2193} 23 more");
    }

    #[test]
    fn labels_and_facts_share_columns() {
        let rows = vec![
            Row::Item(Item { label: "User instructions".into(), meta: vec!["Saved in ~/.claude/CLAUDE.md".into()], ..Item::default() }),
            Row::Item(Item { label: "Project instructions".into(), meta: vec!["Saved in ./CLAUDE.md".into()], ..Item::default() }),
            Row::Item(Item { label: "Open auto-memory folder".into(), meta: vec![String::new()], ..Item::default() }),
        ];
        let theme = Theme::default();
        let text = text(&render(&rows, 0, false, 15, 76, &theme, Style::default().fg(theme.suggestion), &Scroll::default()));
        assert_eq!(text[0], "\u{276f} User instructions      Saved in ~/.claude/CLAUDE.md");
        assert_eq!(text[1], "  Project instructions   Saved in ./CLAUDE.md");
        assert_eq!(text[2], "  Open auto-memory folder");
    }

    #[test]
    fn supplied_focus_style_only_applies_to_focused_pointer_and_label() {
        let theme = Theme::default();
        let focus = Style::default().fg(ratatui::style::Color::Rgb(177, 185, 249));
        let rows = vec![
            Row::Item(Item { label: "Alpha".into(), meta: vec!["read-only".into()], description: Some("summary".into()), ..Item::default() }),
            item("Beta", None),
        ];
        let span = |lines: Vec<Line<'static>>, value: &str| {
            lines.into_iter().flat_map(|line| line.spans).find(|span| span.content == value).unwrap().style
        };
        let render_at = |cursor, idle| render(&rows, cursor, idle, 15, 76, &theme, focus, &Scroll::default());
        assert_eq!(span(render_at(0, false), "❯"), focus);
        assert_eq!(span(render_at(0, false), "Alpha"), focus);
        assert_eq!(span(render_at(0, false), "read-only"), theme.dim_style());
        assert_eq!(span(render_at(0, false), "summary"), theme.dim_style());
        assert_eq!(span(render_at(1, false), "Alpha"), Style::default());
        assert_eq!(span(render_at(1, false), "Beta"), focus);
        assert_eq!(span(render_at(0, true), "❯"), theme.dim_style());
        assert_eq!(span(render_at(0, true), "Alpha"), Style::default());

        let meta = Style::default().fg(ratatui::style::Color::Rgb(153, 153, 153));
        let custom = || render_with_meta_style(&rows, 0, false, 15, 76, &theme, focus, meta, &Scroll::default());
        assert_eq!(span(custom(), "read-only"), meta);
        assert_eq!(span(custom(), "summary"), theme.dim_style());
        assert_eq!(span(custom(), "❯"), focus);
        assert_eq!(span(custom(), "Alpha"), focus);

        let many: Vec<Row> = (0..33).map(|index| item(&format!("E{index}"), Some("summary"))).collect();
        assert_eq!(span(render(&many, 0, false, 22, 74, &theme, focus, &Scroll::default()), "↓ 23 more"), theme.dim_style());
    }

    #[test]
    fn page_moves_by_the_window_and_stays_when_the_list_fits() {
        let rows: Vec<Row> = (0..24).map(|index| item(&format!("T{index}"), None)).collect();
        let scroll = Scroll::default();
        assert_eq!(page(&rows, 0, 15, true, true, &scroll), 14);
        assert_eq!(page(&rows, 14, 15, false, true, &scroll), 1);
        assert_eq!(page(&rows, 23, 15, true, true, &scroll), 23);
        assert_eq!(page(&rows[..5], 2, 15, true, true, &scroll), 2);
        assert_eq!(page(&rows, 23, 3, true, true, &scroll), 0);
    }

    fn moves(keys: &[crossterm::event::KeyEvent]) -> i64 {
        keys.iter().map(|key| if key.code == crossterm::event::KeyCode::Down { 1 } else { -1 }).sum()
    }

    #[test]
    fn the_more_rows_scroll_to_their_end_and_the_cursor_stays_inside_the_window() {
        let rows: Vec<Row> = (0..33).map(|index| item(&format!("E{index}"), Some("summary"))).collect();
        let theme = Theme::default();
        let accent = Style::default().fg(theme.suggestion);
        let scroll = Scroll::default();
        render(&rows, 0, false, 22, 74, &theme, accent, &scroll);
        let keys = scroll.apply(Cmd::Edge(true));
        assert_eq!(moves(&keys), 23);
        let text = text(&render(&rows, 23, false, 22, 74, &theme, accent, &scroll));
        assert_eq!(text.len(), 22);
        assert_eq!(text[0], "  \u{2191} 23 more");
        assert_eq!(text[1], "\u{276f} E23");
        assert_eq!(text[19], "  E32");
        assert_eq!(text[21], "");
        let text_down = super::tests::text(&render(&rows, 24, false, 22, 74, &theme, accent, &scroll));
        assert_eq!(text_down[1], "  E23");
        let keys = scroll.apply(Cmd::Edge(false));
        assert_eq!(moves(&keys), 9 - 24);
        let text = super::tests::text(&render(&rows, 9, false, 22, 74, &theme, accent, &scroll));
        assert_eq!(text[0], "  E0");
        assert_eq!(text[18], "\u{276f} E9");
    }

    #[test]
    fn the_wheel_moves_the_window_a_row_and_the_cursor_follows_into_it() {
        let rows: Vec<Row> = (0..30).map(|index| item(&format!("T{index}"), None)).collect();
        let theme = Theme::default();
        let accent = Style::default().fg(theme.suggestion);
        let scroll = Scroll::default();
        render(&rows, 0, false, 12, 74, &theme, accent, &scroll);
        assert_eq!(moves(&scroll.apply(Cmd::By(1))), 2);
        let text = text(&render(&rows, 2, false, 12, 74, &theme, accent, &scroll));
        assert_eq!(text[0], "  \u{2191} 2 more");
        assert_eq!(text[1], "\u{276f} T2");
        assert_eq!(moves(&scroll.apply(Cmd::Select(8))), 6);
        let text = super::tests::text(&render(&rows, 8, false, 12, 74, &theme, accent, &scroll));
        assert_eq!(text[1], "  T2");
        assert_eq!(text[7], "\u{276f} T8");
        assert_eq!(moves(&scroll.apply(Cmd::Bar(29))), 11);
        let text = super::tests::text(&render(&rows, 19, false, 12, 74, &theme, accent, &scroll));
        assert_eq!(text[0], "  \u{2191} 19 more");
        assert_eq!(text[1], "\u{276f} T19");
        assert_eq!(text[11], "  T29");
    }

    #[test]
    fn a_counted_list_keeps_its_count_rows_outside_the_window() {
        let theme = Theme::default();
        let accent = Style::default().fg(theme.suggestion);
        let mut rows = vec![Row::Heading(vec![Span::raw("This session")])];
        rows.extend((0..10).map(|index| item(&format!("E{index}"), None)));
        rows.push(Row::Heading(Vec::new()));
        rows.push(item("+ Write new feedback", None));
        let scroll = Scroll::default();
        let text = text(&render_counted(&rows, 0, 6, 74, &theme, accent, &scroll));
        assert_eq!(text, ["  This session", "\u{276f} E0", "  E1", "  E2", "  E3", "  E4", "  \u{2193} 6 more"]);
        assert_eq!(moves(&scroll.apply(Cmd::Edge(true))), 6);
        let text = super::tests::text(&render_counted(&rows, 6, 6, 74, &theme, accent, &scroll));
        assert_eq!(text, ["  \u{2191} 6 more", "\u{276f} E6", "  E7", "  E8", "  E9", "", "  + Write new feedback"]);
        assert_eq!(scroll.bar(), Some(Bar { offset: 7, visible: 6, total: 13, height: 6, arrows: false }));
    }

    #[test]
    fn a_docked_mod_scrollbar_tracks_the_visible_rows_between_its_arrows() {
        use super::super::hit::Part;
        let scroll = Scroll::default();
        scroll.pane("pane", 0, 23, 42);
        let glyphs: String = bar_parts(&scroll.bar().unwrap()).into_iter().map(|part| match part {
            Part::Up => '↑', Part::Down => '↓', Part::Thumb => '┃', Part::Track => '│', Part::Gap => ' ',
        }).collect();
        assert_eq!(glyphs, "↑┃┃┃┃┃┃┃┃┃┃┃┃│││││││││↓");
    }

    #[test]
    fn a_mod_scrollbar_moves_the_pane_without_sending_keys_to_the_prompt() {
        let scroll = Scroll::default();
        let pane = format!("panel-{}", uuid::Uuid::new_v4());
        scroll.pane(&pane, 2, 3, 9);
        assert!(scroll.apply(Cmd::By(1)).is_empty());
        assert_eq!(scroll.bar().unwrap().offset, 3);
        assert!(scroll.apply(Cmd::Bar(9)).is_empty());
        assert_eq!(scroll.bar().unwrap().offset, 6);
    }

    #[test]
    fn the_scrollbar_thumb_follows_the_window_between_its_arrows() {
        use super::super::hit::Part;
        assert_eq!(thumb(0, 20, 66, 20), (0, 6));
        assert_eq!(thumb(46, 20, 66, 20), (14, 6));
        assert_eq!(thumb(1, 20, 66, 20), (1, 6));
        assert_eq!(bar_offset(7, 20, 66, 20), 23);
        assert_eq!(bar_offset(-2, 20, 66, 20), 0);
        assert_eq!(bar_offset(30, 20, 66, 20), 46);
        let parts = bar_parts(&Bar { offset: 0, visible: 21, total: 66, height: 22, arrows: true });
        assert_eq!(parts.len(), 22);
        assert_eq!(parts[0], Part::Up);
        assert_eq!(parts[1..7], [Part::Thumb; 6]);
        assert_eq!(parts[7], Part::Track);
        assert_eq!(parts[21], Part::Down);
        assert_eq!(bar_parts(&Bar { offset: 2, visible: 3, total: 8, height: 4, arrows: true }), [Part::Track, Part::Thumb, Part::Thumb, Part::Track]);
        assert!(bar_parts(&Bar { offset: 0, visible: 8, total: 8, height: 8, arrows: true }).is_empty());
    }

    #[test]
    fn a_list_read_by_number_says_each_row_and_takes_a_typed_number() {
        use crate::terminal_io::screen_reader::{self, spoken, HIDDEN};
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        screen_reader::tag_labels(true);
        let rows = vec![
            Row::Heading(vec![Span::raw("Running")]),
            Row::Item(Item { icon: Some("\u{2714}".into()), label: "build".into(), meta: vec!["done".into(), String::new()], ..Item::default() }),
            Row::Item(Item {
                icon: Some("\u{26a0}".into()),
                icon_style: Some(Style::default().patch(spoken("stopped:"))),
                label: "lint".into(),
                meta: vec!["stopped".into()],
                description: Some("exit 1".into()),
            }),
            Row::Heading(Vec::new()),
            Row::Item(Item { icon: Some("\u{25ef}".into()), icon_style: Some(Style::default().patch(spoken(HIDDEN))), label: "nightly".into(), meta: vec!["in 2h".into()], ..Item::default() }),
        ];
        let theme = Theme::default();
        let scroll = Scroll::default();
        let lines = render(&rows, 0, false, 10, 60, &theme, Style::default(), &scroll);
        let area = ratatui::layout::Rect::new(0, 0, 60, lines.len() as u16);
        let mut buffer = ratatui::buffer::Buffer::empty(area);
        ratatui::widgets::Widget::render(ratatui::widgets::Paragraph::new(lines), area, &mut buffer);
        let said = screen_reader::window_rows(&buffer);
        assert!(said[1].starts_with("done: build"), "{said:?}");
        assert!(said[2].starts_with("stopped: lint"), "{said:?}");
        super::super::panel::set_screen_reader(Some(true));
        let read = |scroll: &Scroll| text(&render(&rows, 0, false, 10, 60, &theme, Style::default(), scroll));
        assert_eq!(
            read(&scroll),
            ["Running", "1. done: build, done", "2. stopped: lint, stopped. exit 1", "", "3. nightly, in 2h", "Select with numbers [1-3]. Then Enter to submit:"],
        );
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let mut cursor = 0;
        assert_eq!(read_key(3, &scroll, &mut cursor, key(KeyCode::Down)), None, "arrows move nothing");
        assert_eq!(read_key(3, &scroll, &mut cursor, key(KeyCode::Char('x'))), Some(key(KeyCode::Char('x'))), "the dialog's keys pass");
        assert_eq!(read_key(3, &scroll, &mut cursor, key(KeyCode::Esc)), Some(key(KeyCode::Esc)));
        assert_eq!(read_key(3, &scroll, &mut cursor, key(KeyCode::Char('9'))), None);
        assert_eq!(read_key(3, &scroll, &mut cursor, key(KeyCode::Enter)), None);
        assert_eq!(read(&scroll)[5], "\"9\" isn't an option. Enter a number between 1 and 3.");
        assert_eq!(read_key(3, &scroll, &mut cursor, key(KeyCode::Char('2'))), None);
        assert_eq!(read(&scroll).last().map(String::as_str), Some("Select with numbers [1-3]. Then Enter to submit: 2"));
        assert_eq!(read_key(3, &scroll, &mut cursor, key(KeyCode::Enter)), Some(key(KeyCode::Enter)));
        super::super::panel::set_screen_reader(None);
        screen_reader::tag_labels(false);
        assert_eq!(cursor, 1, "Enter on `2` chose the second row");
    }

    #[test]
    fn wrap_breaks_at_spaces() {
        assert_eq!(wrap("aaa bbb ccc", 7), vec!["aaa bbb", "ccc"]);
        assert_eq!(wrap("abcdefghij", 4), vec!["abcd", "efgh", "ij"]);
    }
}
