mod table;

use std::collections::HashMap;
use std::sync::LazyLock;

use bun_width::StringWidth;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::markdown::Theme;

const LIMIT: usize = 20;

static NAMES: LazyLock<Vec<(&'static str, &'static str)>> = LazyLock::new(|| {
    let table: HashMap<&str, &str> = pairs(table::TABLE_TEXT, &table::TABLE_ENDS).collect();
    let folded = pairs(table::ALIASES_TEXT, &table::ALIASES_ENDS).filter_map(|(alias, name)| {
        let emoji = table.get(name)?;
        (!table.contains_key(alias)).then_some((alias, *emoji))
    });
    pairs(table::TABLE_TEXT, &table::TABLE_ENDS).chain(folded).collect()
});

fn pairs(text: &'static str, ends: &'static [(u16, u16)]) -> impl Iterator<Item = (&'static str, &'static str)> {
    let mut start = 0;
    ends.iter().map(move |&(first_end, end)| {
        let (first_end, end) = (usize::from(first_end), usize::from(end));
        let pair = (&text[start..first_end], &text[first_end..end]);
        start = end;
        pair
    })
}

static LOOKUP: LazyLock<HashMap<&'static str, &'static str>> = LazyLock::new(|| NAMES.iter().copied().collect());

pub(super) fn emoji(name: &str) -> Option<&'static str> {
    LOOKUP.get(name).copied()
}

pub(super) fn suggestions(query: &str) -> Vec<(&'static str, &'static str)> {
    let query = query.to_lowercase();
    let mut found: Vec<(&'static str, &'static str)> = NAMES.iter().copied().filter(|(name, _)| name.contains(&query)).collect();
    found.sort_by_key(|(name, _)| (!name.starts_with(&query), name.len()));
    found.truncate(LIMIT);
    found
}

fn name_byte(byte: u8) -> bool {
    matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'+' | b'-')
}

fn js_space(ch: char) -> bool {
    ch == '\u{feff}' || (ch.is_whitespace() && ch != '\u{85}')
}

fn colon_name(text: &str, min: usize) -> Option<(usize, &str)> {
    let colon = text.rfind(':')?;
    let name = &text[colon + 1..];
    if name.len() < min || !name.bytes().all(name_byte) {
        return None;
    }
    text[..colon].chars().next_back().is_none_or(js_space).then_some((colon, name))
}

pub(super) fn partial(before: &str) -> Option<(usize, &str)> {
    colon_name(before, 2)
}

fn closed(before: &str) -> Option<(usize, &str)> {
    colon_name(before.strip_suffix(':')?, 1)
}

fn just_closed(text: &str, old: &str, cursor: usize) -> bool {
    let Some(added) = text.len().checked_sub(old.len()).filter(|added| *added > 0) else { return false };
    let Some(start) = cursor.checked_sub(added).filter(|start| text.is_char_boundary(*start)) else { return false };
    let typed = &text[start..cursor];
    typed.strip_suffix(':').is_some_and(|name| name.bytes().all(name_byte)) && old.starts_with(&text[..start]) && old[start..] == text[cursor..]
}

pub(super) fn inline(text: &str, old: &str, cursor: usize) -> Option<(usize, &'static str)> {
    if !just_closed(text, old, cursor) {
        return None;
    }
    let (colon, name) = closed(&text[..cursor])?;
    Some((colon, emoji(name)?))
}

pub(super) fn enabled(cwd: &std::path::Path) -> bool {
    crate::config::settings_value(cwd, "emojiCompletionEnabled") != Some(serde_json::Value::Bool(false))
}

fn lane(columns: usize, widest: usize) -> usize {
    widest.min(columns * 4 / 10)
}

fn height(description: &str, columns: usize, lane: usize) -> usize {
    let room = columns as isize - lane as isize - 4;
    if room <= 0 {
        return 1;
    }
    1 + usize::from(description.width() > room as usize)
}

fn row(emoji: &str, description: &str, selected: bool, columns: usize, lane: usize, wraps: bool, theme: &Theme) -> Vec<Line<'static>> {
    let style = if selected { Style::default().fg(theme.suggestion).add_modifier(Modifier::BOLD) } else { Style::default().fg(theme.dim) };
    let pointer = if selected { "\u{276F} " } else { "  " };
    let room = lane.saturating_sub(2);
    let shown = if emoji.width() > room { super::truncate_width(emoji, room) } else { emoji.to_string() };
    let pad = lane.saturating_sub(shown.width() + 2);
    let description = description.trim();
    let room = columns.saturating_sub(lane + 4);
    let (first, rest) = if wraps { super::menu_lanes::wrap(description, room) } else { (super::truncate_width(description, room), None) };
    let mut lines = vec![Line::from(vec![Span::raw("  "), Span::styled(format!("{pointer}{shown}{}{first}", " ".repeat(pad)), style)])];
    if let Some(rest) = rest {
        let rest = super::truncate_width(&rest, columns.saturating_sub(lane + 4));
        lines.push(Line::from(vec![Span::raw(" ".repeat(2 + lane)), Span::styled(rest, style)]));
    }
    lines
}

pub(super) fn lines(rows: &[(&str, &str)], selected: usize, columns: usize, height_rows: usize, counted: bool, theme: &Theme) -> Vec<Line<'static>> {
    let menu = super::menu_rows(height_rows);
    let count = rows.len();
    let widest = rows.iter().map(|(emoji, _)| emoji.width()).max().unwrap_or(0) + 5;
    let lane = lane(columns, widest);
    let overflow = counted && menu >= 3 && count > menu;
    let shown = if overflow { menu - 1 } else { menu };
    let current = selected.min(count.saturating_sub(1));
    let from = current.saturating_sub(shown);
    let window = &rows[from..(current + shown + 1).min(count)];
    let at = current - from;
    let wrap_any = shown >= 2;
    let natural: Vec<usize> =
        window.iter().enumerate().map(|(index, (_, description))| if wrap_any && (!overflow || index == at) { height(description, columns, lane) } else { 1 }).collect();
    let wrap_all = !counted || (!overflow && natural.iter().sum::<usize>() <= shown);
    let wrap_current = overflow || count < shown;
    let wraps = |index: usize| wrap_all || (wrap_current && index == at);
    let heights: Vec<usize> = natural.iter().enumerate().map(|(index, rows)| if wraps(index) { *rows } else { 1 }).collect();
    let (mut start, mut end, mut used, mut above) = (at, at + 1, heights[at], 0);
    while start > 0 && used < shown && above + heights[start - 1] <= shown / 2 {
        start -= 1;
        above += heights[start];
    }
    used += above;
    while end < heights.len() && used + heights[end] <= shown {
        used += heights[end];
        end += 1;
    }
    while start > 0 && used + heights[start - 1] <= shown {
        start -= 1;
        used += heights[start];
    }
    let mut lines: Vec<Line<'static>> = window[start..end]
        .iter()
        .enumerate()
        .flat_map(|(offset, (emoji, description))| {
            let index = start + offset;
            row(emoji, description, index == at, columns, lane, wrap_any && wraps(index), theme)
        })
        .collect();
    if overflow {
        lines.push(super::option_list::menu_more_line(from + start, count - from - end, Style::default().fg(theme.dim)));
    }
    lines.resize(lines.len() + shown.saturating_sub(used), Line::raw(""));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(query: &str) -> Vec<&'static str> {
        suggestions(query).into_iter().map(|(name, _)| name).collect()
    }

    #[test]
    fn the_table_is_the_references() {
        assert_eq!(table::TABLE_ENDS.len(), 1566);
        assert_eq!(table::ALIASES_ENDS.len(), 46);
        assert_eq!(table::TABLE_ENDS.last().map(|&(_, end)| usize::from(end)), Some(table::TABLE_TEXT.len()));
        assert_eq!(table::ALIASES_ENDS.last().map(|&(_, end)| usize::from(end)), Some(table::ALIASES_TEXT.len()));
        assert_eq!(NAMES.len(), 1612);
        assert_eq!(&NAMES[..4], &[("100", "\u{1F4AF}"), ("1234", "\u{1F522}"), ("-1", "\u{1F44E}"), ("+1", "\u{1F44D}")]);
        assert_eq!(NAMES[1566], ("bee", "\u{1F41D}"));
        assert_eq!(NAMES.last(), Some(&("woman_with_veil", "\u{1F470}")));
    }

    #[test]
    fn aliases_fold_into_their_names() {
        assert_eq!(emoji("thumbsup"), emoji("+1"));
        assert_eq!(emoji("thumbs_down"), Some("\u{1F44E}"));
        assert_eq!(emoji("hundred"), Some("\u{1F4AF}"));
        assert_eq!(emoji("orange"), emoji("tangerine"));
        assert_eq!(emoji("copyright"), Some("\u{A9}\u{FE0F}"));
        assert_eq!(emoji("Smile"), None);
        assert_eq!(emoji("not_an_emoji"), None);
    }

    #[test]
    fn names_starting_with_the_query_rank_first_then_shorter() {
        assert_eq!(
            names("smi"),
            [
                "smile",
                "smirk",
                "smiley",
                "smile_cat",
                "smirk_cat",
                "smiley_cat",
                "smiling_imp",
                "smiling_face_with_three_hearts",
                "sweat_smile",
                "kissing_smiling_eyes",
                "slightly_smiling_face",
            ]
        );
        assert_eq!(
            names("heart"),
            [
                "heart",
                "hearts",
                "heartbeat",
                "heart_eyes",
                "heartpulse",
                "heart_eyes_cat",
                "heart_decoration",
                "blue_heart",
                "gift_heart",
                "two_hearts",
                "black_heart",
                "green_heart",
                "broken_heart",
                "orange_heart",
                "purple_heart",
                "yellow_heart",
                "kissing_heart",
                "sparkling_heart",
                "revolving_hearts",
                "heavy_heart_exclamation",
            ]
        );
        assert_eq!(names("thumbs"), ["thumbsup", "thumbs_up", "thumbsdown", "thumbs_down"]);
        assert_eq!(names("+1"), ["+1"]);
        assert_eq!(names("HEART"), names("heart"));
    }

    #[test]
    fn a_colon_after_a_boundary_and_two_name_characters_opens_the_list() {
        assert_eq!(partial(":sm"), Some((0, "sm")));
        assert_eq!(partial("hi :+1"), Some((3, "+1")));
        assert_eq!(partial("a\u{3000}:ok"), Some((4, "ok")));
        assert_eq!(partial(":s"), None);
        assert_eq!(partial("hi:sm"), None);
        assert_eq!(partial(":Sm"), None);
        assert_eq!(partial(":sm "), None);
        assert_eq!(partial(":smile:"), None);
        assert_eq!(partial("a\u{85}:sm"), None);
    }

    #[test]
    fn typing_the_closing_colon_of_a_known_name_replaces_it() {
        assert_eq!(inline("hi :smile:", "hi :smile", 10), Some((3, "\u{1F604}")));
        assert_eq!(inline(":thumbsup: x", ":thumbsup x", 10), Some((0, "\u{1F44D}")));
        assert_eq!(inline(":tada:", ":", 6), Some((0, "\u{1F389}")));
        assert_eq!(inline(":tada:", "", 6), None);
        assert_eq!(inline("x :tada:", "x", 8), None);
        assert_eq!(inline(":nope:", ":nope", 6), None);
        assert_eq!(inline("a:tada:", "a:tada", 7), None);
        assert_eq!(inline(":tada:", ":tada:x", 6), None);
    }

    fn text(line: &Line) -> String {
        line.spans.iter().map(|span| span.content.as_ref()).collect()
    }

    #[test]
    fn rows_put_the_emoji_in_a_lane_before_the_name() {
        let theme = Theme::for_name_with_color_level("dark", 3);
        let rows = [("\u{1F604}", ":smile:"), ("\u{1F60F}", ":smirk:")];
        let lines = lines(&rows, 0, 80, 24, true, &theme);
        assert_eq!(lines.len(), 12);
        assert_eq!(text(&lines[0]), "  \u{276F} \u{1F604}   :smile:");
        assert_eq!(text(&lines[1]), "    \u{1F60F}   :smirk:");
        assert!(lines[0].spans[1].style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(lines[1].spans[1].style.fg, Some(theme.dim));
    }

    #[test]
    fn a_long_list_keeps_the_selection_in_view_and_counts_the_rest() {
        let theme = Theme::for_name_with_color_level("dark", 3);
        let found = suggestions("heart");
        let rows: Vec<(&str, String)> = found.iter().map(|(name, emoji)| (*emoji, format!(":{name}:"))).collect();
        let rows: Vec<(&str, &str)> = rows.iter().map(|(emoji, name)| (*emoji, name.as_str())).collect();
        let lines = lines(&rows, 10, 80, 24, true, &theme);
        assert_eq!(lines.len(), 12);
        assert_eq!(text(&lines[0]), "    \u{1F63B}   :heart_eyes_cat:");
        assert_eq!(text(&lines[5]), "  \u{276F} \u{1F5A4}   :black_heart:");
        assert_eq!(text(&lines[11]), "    \u{2191} 5 more  \u{2193} 4 more");
        let lines = super::lines(&rows, 19, 80, 24, true, &theme);
        assert!(text(&lines[10]).starts_with("  \u{276F} \u{2763}"));
        assert!(text(&lines[10]).ends_with(" :heavy_heart_exclamation:"));
        assert_eq!(text(&lines[11]), "    \u{2191} 9 more");
        let lines = super::lines(&rows, 10, 80, 24, false, &theme);
        assert_eq!(lines.len(), 12);
        assert!(lines.iter().all(|line| !text(line).contains(" more")), "{:?}", lines.iter().map(text).collect::<Vec<_>>());
        assert!(lines.iter().any(|line| text(line).contains(":black_heart:")));
    }

    #[test]
    fn only_an_explicit_false_turns_the_list_off() {
        let project = |name: &str, value: bool| {
            let dir = std::env::temp_dir().join(format!("emoji-setting-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join(".claude")).unwrap();
            std::fs::write(dir.join(".claude/settings.local.json"), format!("{{\"emojiCompletionEnabled\": {value}}}")).unwrap();
            dir
        };
        let off = project("off", false);
        let on = project("on", true);
        assert!(!enabled(&off));
        assert!(enabled(&on));
        let _ = std::fs::remove_dir_all(&off);
        let _ = std::fs::remove_dir_all(&on);
    }
}
