use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;

use super::markdown::Theme;
use super::option_list;

const SLIDE: Duration = Duration::from_millis(240);
const SLIDE_FRAME: Duration = Duration::from_millis(48);
const HOLD_MOST: Duration = Duration::from_secs(30);
const KEPT_MOST: usize = 50;
const CARD_COLUMNS: usize = 44;
const ROOM_MARGIN: usize = 2;
const FRAME_COLUMNS: usize = 4;
const LINES_MOST: usize = 3;
const CARDS_MOST: usize = 3;

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Card {
    pub id: u64,
    pub owner: String,
    pub is_managed: bool,
    pub text: String,
    pub shown_at: Instant,
    pub leaves_at: Instant,
    pub held_at: Option<Instant>,
    pub leaving: bool,
}

#[derive(Default)]
pub(super) struct Stack {
    pub cards: Vec<Card>,
    paused_at: Option<Instant>,
    next: u64,
    drawn_ids: Vec<u64>,
    rects: Vec<(u64, Rect)>,
    hovered: Option<u64>,
}

fn cap(cards: &mut Vec<Card>) -> Vec<Card> {
    let mut dropped = Vec::new();
    while cards.len() > KEPT_MOST {
        let managed_last = cards.last().is_some_and(|card| card.is_managed);
        let mut owners: Vec<(&str, usize, u64)> = Vec::new();
        for card in cards.iter().filter(|card| managed_last || !card.is_managed) {
            match owners.iter_mut().find(|(owner, ..)| *owner == card.owner) {
                Some(entry) => entry.1 += 1,
                None => owners.push((&card.owner, 1, card.id)),
            }
        }
        // `toSorted` keeps the first owner of the largest group.
        let Some(&(_, _, oldest)) = owners.iter().fold(None, |best: Option<&(&str, usize, u64)>, entry| match best {
            Some(best) if best.1 >= entry.1 => Some(best),
            _ => Some(entry),
        }) else {
            break;
        };
        if let Some(at) = cards.iter().position(|card| card.id == oldest) {
            dropped.push(cards.remove(at));
        }
    }
    dropped
}

impl Stack {
    fn set(&mut self, mut cards: Vec<Card>) {
        let dropped = cap(&mut cards);
        let arrived = dropped.iter().filter(|card| !self.cards.iter().any(|old| old.id == card.id));
        let gone: Vec<(u64, String)> = self.cards.iter().chain(arrived).filter(|card| !cards.iter().any(|kept| kept.id == card.id)).map(|card| (card.id, card.owner.clone())).collect();
        for (id, owner) in gone {
            if let Some(at) = self.drawn_ids.iter().position(|drawn| *drawn == id) {
                self.drawn_ids.remove(at);
            } else {
                crate::skills::debug_log_line(&format!("$.ui.toast ({owner}): {id} left the stack, never drawn"));
                crate::skills::debug_log_line(&format!("{owner}: $.ui.toast: a toast left the stack before it was ever drawn"));
            }
        }
        self.cards = cards;
    }

    pub(super) fn push(&mut self, owner: &str, text: &str, timeout: Duration, is_managed: bool, now: Instant) -> bool {
        self.next += 1;
        let id = self.next;
        let mut cards = self.cards.clone();
        cards.push(Card {
            id,
            owner: owner.to_string(),
            is_managed,
            text: text.to_string(),
            shown_at: now,
            leaves_at: self.paused_at.unwrap_or(now) + timeout,
            held_at: None,
            leaving: false,
        });
        self.set(cards);
        let kept = self.cards.iter().any(|card| card.id == id);
        let said = if kept { "stacked" } else { "not stacked, the stack being full" };
        crate::skills::debug_log_line(&format!("$.ui.toast: {said} ({} up)", self.cards.len()));
        kept
    }

    pub(super) fn settle(&mut self, now: Instant) {
        if self.paused_at.is_some() {
            return;
        }
        let cards = self.cards.iter().filter_map(|card| {
            let mut card = card.clone();
            if let Some(held) = card.held_at.filter(|held| now.duration_since(*held) >= HOLD_MOST) {
                card.leaves_at += now.duration_since(held);
                card.held_at = None;
            }
            let due = card.held_at.is_none() && card.leaves_at <= now;
            if due && card.leaving {
                return None;
            }
            if due {
                card.leaving = true;
                card.leaves_at = now + SLIDE;
            }
            Some(card)
        });
        let cards: Vec<Card> = cards.collect();
        if cards != self.cards {
            self.set(cards);
        }
    }

    pub(super) fn due(&self) -> Option<Instant> {
        if self.paused_at.is_some() {
            return None;
        }
        self.cards.iter().map(|card| card.held_at.map_or(card.leaves_at, |held| held + HOLD_MOST)).min()
    }

    pub(super) fn dismiss(&mut self, id: u64) {
        if self.cards.iter().any(|card| card.id == id) {
            self.drawn_ids.push(id);
            let cards = self.cards.iter().filter(|card| card.id != id).cloned().collect();
            self.set(cards);
        }
    }

    pub(super) fn hold(&mut self, id: u64, held: bool, now: Instant) {
        for card in self.cards.iter_mut().filter(|card| card.id == id && card.held_at.is_some() != held) {
            match card.held_at.take() {
                Some(at) => card.leaves_at += now.duration_since(at),
                None => {
                    card.leaving = false;
                    card.held_at = Some(now);
                }
            }
        }
    }

    pub(super) fn pause(&mut self, paused: bool, now: Instant) {
        if paused == self.paused_at.is_some() {
            return;
        }
        if paused {
            self.paused_at = Some(now);
            return;
        }
        let Some(at) = self.paused_at.take() else { return };
        let held = now.duration_since(at);
        for card in &mut self.cards {
            card.leaves_at += held;
            if let Some(held_at) = card.held_at.as_mut() {
                *held_at += held;
            }
        }
    }
}

fn ranked(cards: &[Card]) -> Vec<&Card> {
    let mut ranked: Vec<(&Card, usize, usize)> = cards
        .iter()
        .enumerate()
        .map(|(place, card)| {
            let own: Vec<&Card> = cards.iter().filter(|other| other.owner == card.owner).collect();
            let index = own.iter().position(|other| other.id == card.id).unwrap_or(0);
            (card, own.len() - index, place)
        })
        .collect();
    ranked.sort_by(|a, b| a.0.is_managed.cmp(&b.0.is_managed).then(b.1.cmp(&a.1)).then(a.2.cmp(&b.2)));
    ranked.into_iter().map(|(card, ..)| card).collect()
}

fn tops(heights: &[usize], start: usize) -> Vec<usize> {
    heights.iter().scan(start, |top, height| {
        let at = *top;
        *top += height;
        Some(at)
    }).collect()
}

fn fitting(heights: &[usize], room_rows: usize) -> usize {
    let newest: Vec<usize> = heights.iter().rev().take(CARDS_MOST).copied().collect();
    let at = tops(&newest, 0);
    let fit = newest.iter().enumerate().filter(|(index, height)| at[*index] + *height + usize::from(heights.len() > index + 1) <= room_rows).count();
    heights.len().min(fit.max(1))
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Shape {
    pub columns: usize,
    pub lines: Vec<String>,
    pub rows: usize,
}

pub(super) fn shape(plugin: &str, text: &str, room_columns: usize, framed: bool) -> Shape {
    let frame = if framed { FRAME_COLUMNS } else { 0 };
    let most = room_columns.min(CARD_COLUMNS).max(1);
    let wrapped = option_list::wrap(text, most.saturating_sub(frame).max(1));
    let mut lines: Vec<String> = wrapped.iter().take(LINES_MOST - 1).cloned().collect();
    lines.push(wrapped.iter().skip(LINES_MOST - 1).cloned().collect::<Vec<_>>().join(" "));
    let lines: Vec<String> = lines.into_iter().enumerate().filter(|(index, line)| *index == 0 || !line.is_empty()).map(|(_, line)| line).collect();
    let widest = lines.iter().map(|line| bun_width::width(line)).chain([bun_width::width(plugin)]).max().unwrap_or(0);
    Shape { columns: most.min(widest + frame), rows: lines.len() + 1 + if framed { 2 } else { 0 }, lines }
}

fn slide(shown_at: Instant, columns: usize, still: bool, now: Instant) -> usize {
    let since = now.saturating_duration_since(shown_at);
    if still || since >= SLIDE {
        return 0;
    }
    (columns as f64 * (1.0 - since.as_secs_f64() / SLIDE.as_secs_f64())).ceil() as usize
}

fn put(buffer: &mut Buffer, clip: Rect, x: i64, y: u16, text: &str, style: Style) {
    let mut column = x;
    for grapheme in bun_width::graphemes::graphemes(text) {
        let width = bun_width::width(grapheme) as i64;
        if column >= i64::from(clip.x) && column + width <= i64::from(clip.right()) {
            if let Some(cell) = buffer.cell_mut((column as u16, y)) {
                cell.set_symbol(grapheme).set_style(style);
            }
        }
        column += width;
    }
}

impl Stack {
    pub(super) fn draw(&mut self, buffer: &mut Buffer, area: Rect, top: usize, framed: bool, still: bool, theme: &Theme, now: Instant) {
        self.rects.clear();
        if self.paused_at.is_some() || self.cards.is_empty() || area.width == 0 || area.height == 0 {
            return;
        }
        let room_columns = (area.width as usize).saturating_sub(ROOM_MARGIN).max(1);
        let ranked = ranked(&self.cards);
        let heights: Vec<usize> = ranked.iter().map(|card| shape(&card.owner, &card.text, room_columns, framed).rows).collect();
        let room_rows = (area.height as usize).saturating_sub(top);
        let shown_ids: Vec<u64> = ranked[ranked.len() - fitting(&heights, room_rows)..].iter().map(|card| card.id).collect();
        let shown: Vec<Card> = self.cards.iter().filter(|card| shown_ids.contains(&card.id)).cloned().collect();
        let hidden = self.cards.len() - shown.len();
        let dim = theme.dim_style();
        let right = i64::from(area.right());
        if hidden > 0 {
            let more = format!(" +{hidden} more ");
            let y = area.y + top as u16;
            if y < area.bottom() {
                put(buffer, area, right - bun_width::width(&more) as i64, y, &more, dim);
            }
        }
        let shapes: Vec<Shape> = shown.iter().map(|card| shape(&card.owner, &card.text, room_columns, framed)).collect();
        let at = tops(&shapes.iter().map(|shape| shape.rows).collect::<Vec<_>>(), top + usize::from(hidden > 0));
        let mut sliding = false;
        for ((card, shape), top) in shown.iter().zip(&shapes).zip(at) {
            let offset = slide(card.shown_at, shape.columns, still, now);
            sliding |= offset > 0;
            let left = right - shape.columns as i64 + offset as i64;
            let y0 = area.y as usize + top;
            let border = if self.hovered == Some(card.id) { Style::default() } else { dim };
            let inner = shape.columns.saturating_sub(if framed { FRAME_COLUMNS } else { 0 });
            let text_style = if card.leaving { dim } else { Style::default() };
            let rows = std::iter::once((option_list::truncate(&card.owner, inner), dim))
                .chain(shape.lines.iter().map(|line| (option_list::truncate(line, inner), text_style)));
            for (index, (text, style)) in rows.enumerate() {
                let y = y0 + index + usize::from(framed);
                if y >= area.bottom() as usize {
                    break;
                }
                put(buffer, area, left, y as u16, &" ".repeat(shape.columns), Style::default());
                if framed {
                    put(buffer, area, left, y as u16, "\u{2502}", border);
                    put(buffer, area, left + shape.columns as i64 - 1, y as u16, "\u{2502}", border);
                    put(buffer, area, left + 2, y as u16, &text, style);
                } else {
                    put(buffer, area, left, y as u16, &text, style);
                }
            }
            if framed {
                let rule = "\u{2500}".repeat(shape.columns.saturating_sub(2));
                for (edge, y) in [(format!("\u{256d}{rule}\u{256e}"), y0), (format!("\u{2570}{rule}\u{256f}"), y0 + shape.rows - 1)] {
                    if y < area.bottom() as usize {
                        put(buffer, area, left, y as u16, &edge, border);
                    }
                }
            }
            let x = left.max(i64::from(area.x)) as u16;
            let width = (right.min(left + shape.columns as i64) - i64::from(x)).max(0) as u16;
            let height = (shape.rows as u16).min(area.bottom().saturating_sub(y0 as u16));
            self.rects.push((card.id, Rect { x, y: y0 as u16, width, height }));
            if !self.drawn_ids.contains(&card.id) {
                self.drawn_ids.push(card.id);
            }
        }
        if sliding {
            super::frame_clock::redraw_at(now + SLIDE_FRAME);
        }
        if let Some(due) = self.due() {
            super::frame_clock::redraw_at(due);
        }
    }

    pub(super) fn card_at(&self, x: u16, y: u16) -> Option<u64> {
        self.rects.iter().rev().find(|(_, rect)| rect.contains(ratatui::layout::Position { x, y })).map(|(id, _)| *id)
    }

    pub(super) fn hover(&mut self, x: u16, y: u16, now: Instant) -> bool {
        let over = self.card_at(x, y);
        if over == self.hovered {
            return false;
        }
        if let Some(left) = self.hovered.take() {
            self.hold(left, false, now);
        }
        if let Some(over) = over {
            self.hold(over, true, now);
        }
        self.hovered = over;
        true
    }

    pub(super) fn click(&mut self, x: u16, y: u16) -> bool {
        let Some(id) = self.card_at(x, y) else { return false };
        if self.hovered == Some(id) {
            self.hovered = None;
        }
        self.dismiss(id);
        true
    }
}

static STACK: LazyLock<Mutex<Stack>> = LazyLock::new(Default::default);

pub(super) fn stack() -> std::sync::MutexGuard<'static, Stack> {
    STACK.lock().unwrap_or_else(|error| error.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_of(buffer: &Buffer, y: u16) -> String {
        (0..buffer.area.width).map(|x| buffer[(x, y)].symbol().to_string()).collect::<String>().trim_end().to_string()
    }

    #[test]
    fn a_card_wraps_its_text_to_three_lines_under_its_plugins_name() {
        let short = shape("ci", "build passed", 60, true);
        assert_eq!(short, Shape { columns: 16, lines: vec!["build passed".into()], rows: 4 });
        let long = "one two three four five six seven eight nine ten eleven twelve thirteen fourteen fifteen sixteen seventeen eighteen";
        let wide = shape("ci", long, 60, true);
        assert_eq!(wide.columns, 44);
        assert_eq!(wide.lines.len(), 3);
        assert_eq!(wide.rows, 6);
        assert!(wide.lines[2].ends_with("eighteen"), "{wide:?}");
        assert_eq!(shape("ci", "ok", 60, false), Shape { columns: 2, lines: vec!["ok".into()], rows: 2 });
    }

    #[test]
    fn the_organizations_cards_stay_and_the_rest_are_counted() {
        let now = Instant::now();
        let mut stack = Stack::default();
        stack.push("org", "managed", Duration::from_secs(4), true, now);
        for n in 0..3 {
            stack.push("band", &format!("t{n}"), Duration::from_secs(4), false, now);
        }
        let order: Vec<&str> = ranked(&stack.cards).iter().map(|card| card.text.as_str()).collect();
        assert_eq!(order, ["t0", "t1", "t2", "managed"]);
        assert_eq!(fitting(&[4, 4, 4, 4], 40), 3);
        assert_eq!(fitting(&[4, 4, 4, 4], 9), 2);
        assert_eq!(fitting(&[4], 2), 1);
        let theme = Theme::for_name("dark");
        let mut buffer = Buffer::empty(Rect::new(0, 0, 40, 20));
        stack.draw(&mut buffer, Rect::new(0, 0, 40, 20), 0, true, true, &theme, now);
        assert_eq!(text_of(&buffer, 0).trim_start(), "+1 more");
        assert_eq!(text_of(&buffer, 1).trim_start(), format!("\u{256d}{}\u{256e}", "\u{2500}".repeat(9)));
        assert_eq!(text_of(&buffer, 2).trim_start(), "\u{2502} org     \u{2502}");
        assert_eq!(text_of(&buffer, 3).trim_start(), "\u{2502} managed \u{2502}");
        assert_eq!(text_of(&buffer, 5).trim_start(), format!("\u{256d}{}\u{256e}", "\u{2500}".repeat(6)));
        assert_eq!(text_of(&buffer, 6).trim_start(), "\u{2502} band \u{2502}");
        assert_eq!(text_of(&buffer, 7).trim_start(), "\u{2502} t1   \u{2502}");
        assert_eq!(text_of(&buffer, 11).trim_start(), "\u{2502} t2   \u{2502}");
        assert_eq!((0..20).rev().find(|y| !text_of(&buffer, *y).is_empty()), Some(12));
        assert_eq!(buffer[(39, 6)].symbol(), "\u{2502}");
    }

    #[test]
    fn a_card_leaves_when_its_time_is_up_unless_held_and_goes_at_a_click() {
        let now = Instant::now();
        let mut stack = Stack::default();
        stack.push("band", "one", Duration::from_secs(1), false, now);
        stack.push("band", "two", Duration::from_secs(1), false, now);
        let one = stack.cards[0].id;
        stack.hold(one, true, now);
        let later = now + Duration::from_secs(2);
        stack.settle(later);
        assert!(!stack.cards[0].leaving && stack.cards[1].leaving);
        stack.settle(later + SLIDE);
        assert_eq!(stack.cards.iter().map(|card| card.id).collect::<Vec<_>>(), [one]);
        stack.hold(one, false, later);
        assert_eq!(stack.cards[0].leaves_at, now + Duration::from_secs(3));
        stack.pause(true, later);
        stack.settle(later + Duration::from_secs(5));
        assert!(!stack.cards[0].leaving);
        stack.pause(false, later + Duration::from_secs(5));
        assert_eq!(stack.cards[0].leaves_at, now + Duration::from_secs(8));
        let theme = Theme::for_name("dark");
        let mut buffer = Buffer::empty(Rect::new(0, 0, 30, 10));
        stack.draw(&mut buffer, Rect::new(0, 0, 30, 10), 0, true, true, &theme, later);
        assert!(!stack.click(0, 0));
        assert!(stack.click(29, 1));
        assert!(stack.cards.is_empty());
    }

    #[test]
    fn a_full_stack_drops_the_oldest_of_the_plugin_with_most() {
        let now = Instant::now();
        let mut stack = Stack::default();
        for n in 0..KEPT_MOST {
            stack.push(if n % 5 == 0 { "few" } else { "many" }, &format!("{n}"), Duration::from_secs(4), false, now);
        }
        assert!(stack.push("few", "new", Duration::from_secs(4), false, now));
        assert_eq!(stack.cards.len(), KEPT_MOST);
        assert_eq!(stack.cards[0].text, "0");
        assert!(!stack.cards.iter().any(|card| card.text == "1"));
    }
}
