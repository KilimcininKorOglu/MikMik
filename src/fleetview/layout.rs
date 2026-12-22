//! Pure layout rules of the agents view, ported from 2.1.337.

use bun_width::StringWidth;

/// The home prefix written as `~`: `bs` (324448399) also turns the home
/// folder itself into `~`; the header's `Kr` (324465272) keeps it whole.
pub(super) fn tildify(path: &str, home: Option<&str>, exact: bool) -> String {
    let Some(home) = home.filter(|home| !home.is_empty()) else { return path.to_string() };
    if exact && path == home {
        return "~".to_string();
    }
    match path.strip_prefix(home) {
        Some(rest) if rest.starts_with('/') => format!("~{rest}"),
        _ => path.to_string(),
    }
}

pub(super) fn home() -> Option<String> {
    crate::platform::home_dir().map(|home| home.to_string_lossy().into_owned())
}

/// `Fu` (325619982): the longest grapheme prefix that fits `width` columns.
fn fitting_prefix(text: &str, width: usize) -> &str {
    let mut used = 0;
    let mut end = 0;
    for (offset, grapheme) in bun_width::graphemes::indices(text) {
        let columns = bun_width::width(grapheme);
        if used + columns > width {
            break;
        }
        used += columns;
        end = offset + grapheme.len();
    }
    &text[..end]
}

/// `x6`: cut to `width` columns without a mark.
fn cut(text: &str, width: isize) -> String {
    if text.width() as isize <= width {
        return text.to_string();
    }
    if width <= 0 {
        return String::new();
    }
    fitting_prefix(text, width as usize).to_string()
}

/// `Dt` (325618981): cut to `width` columns ending in `…`.
pub(super) fn truncate_end(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_string();
    }
    if width <= 1 {
        return "\u{2026}".to_string();
    }
    format!("{}\u{2026}", fitting_prefix(text, width - 1))
}

/// `E1t` (350428577): a path cut to `width` columns, keeping its first
/// segment and as many trailing segments as fit around `…`.
pub(super) fn compact_path(path: &str, width: usize) -> String {
    if path.width() <= width {
        return path.to_string();
    }
    let o = width as isize;
    let parts: Vec<&str> = path.split('/').collect();
    let first = parts[0];
    let last = parts.last().copied().unwrap_or_default();
    let (m, d) = (first.width() as isize, last.width() as isize);
    if parts.len() == 1 {
        return truncate_end(path, width);
    }
    if first.is_empty() && 1 + 1 + d >= o {
        return format!("/{}", truncate_end(last, (o - 1).max(1) as usize));
    }
    if !first.is_empty() && 2 + 1 + d >= o {
        return format!("\u{2026}/{}", truncate_end(last, (o - 2).max(1) as usize));
    }
    if parts.len() == 2 {
        return format!("{}\u{2026}/{last}", cut(first, o - 2 - d));
    }
    let mut room = o - m - d - 1 - 2;
    if room <= 0 {
        let keep = (o - d - 1 - 2).max(0);
        return format!("{}/\u{2026}/{last}", cut(first, keep));
    }
    let mut kept: Vec<&str> = Vec::new();
    for part in parts[1..parts.len() - 1].iter().rev() {
        let size = part.width() as isize;
        if !part.is_empty() && size + 1 <= room {
            kept.insert(0, part);
            room -= size + 1;
        } else {
            break;
        }
    }
    if kept.is_empty() {
        return format!("{first}/\u{2026}/{last}");
    }
    format!("{first}/\u{2026}/{}/{last}", kept.join("/"))
}

/// `lf` (350528462): the label column, `min(max(40, ⌊cols/3⌋), max(12, widest))`.
pub(super) fn label_width(columns: usize, widest: usize) -> usize {
    (columns / 3).max(40).min(widest.max(12))
}

/// `OAt` (350058103): the busy spinner's twelve frames, 120 ms each.
pub(super) fn spinner_frame(ghostty: bool, elapsed_ms: u128) -> &'static str {
    const PLAIN: [&str; 6] = ["\u{b7}", "\u{2722}", "\u{2733}", "\u{2736}", "\u{273b}", "\u{273d}"];
    const GHOSTTY: [&str; 6] = ["\u{b7}", "\u{2722}", "\u{2733}", "\u{2736}", "\u{273b}", "\u{273b}"];
    let half = if ghostty { &GHOSTTY } else { &PLAIN };
    let index = (elapsed_ms / SPINNER_MS) as usize % 12;
    if index < 6 { half[index] } else { half[11 - index] }
}

pub(super) const SPINNER_MS: u128 = 120;

/// `Zs` (350474868): how many finished rows fit before the fold.
pub(super) fn done_cap(terminal_rows: usize, running: usize) -> usize {
    let room = |reserve: isize| terminal_rows as isize - 8 - reserve - running as isize;
    let roomy = room(4);
    if roomy >= 3 { roomy as usize } else { room(2).max(0) as usize }
}

/// `mp` (350475457): where the finished section folds, if it does. `orders`
/// are the rows' state sort orders, newest first; `initial` is the opening
/// row's place among them.
pub(super) fn fold_at(orders: &[f64], cap: usize, initial: Option<usize>) -> Option<usize> {
    const MORE: usize = 3;
    const BATCH_MS: f64 = 60_000.0;
    let count = orders.len();
    if count < cap + MORE {
        return None;
    }
    let mut at = cap.min(count);
    if at > 0 {
        let edge = orders[at - 1];
        while at < count && edge - orders[at] < BATCH_MS {
            at += 1;
        }
    }
    let at = at.max(cap);
    if count - at < MORE || initial.is_some_and(|index| index >= at) {
        return None;
    }
    Some(at)
}

/// `sp` (350469667): the agents view's window title.
pub(super) fn window_title(blocked: usize) -> String {
    if blocked > 0 {
        format!("{blocked} awaiting input \u{b7} mikmik agents")
    } else {
        "mikmik agents".to_string()
    }
}

/// `qv(OS.SET_TITLE_AND_ICON, stripANSI(title))` (333046331): OSC 0 ending in
/// BEL, or in ST under kitty; control characters become spaces.
pub(super) fn title_sequence(text: &str, kitty: bool) -> String {
    let plain: String = crate::policy_helpers::strip_ansi(text)
        .chars()
        .map(|ch| if matches!(ch as u32, 0x00..=0x1f | 0x7f..=0x9f) { ' ' } else { ch })
        .collect();
    format!("\x1b]0;{plain}{}", if kitty { "\x1b\\" } else { "\x07" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_paths_are_tildified_for_the_header_and_repository_labels() {
        let home = Some("/Users/me");
        assert_eq!(tildify("/Users/me/Documents/proj", home, false), "~/Documents/proj");
        assert_eq!(tildify("/Users/me", home, false), "/Users/me");
        assert_eq!(tildify("/Users/me", home, true), "~");
        assert_eq!(tildify("/Users/meow/x", home, true), "/Users/meow/x");
        assert_eq!(tildify("/opt/x", None, true), "/opt/x");
    }

    #[test]
    fn compact_paths_keep_the_first_segment_and_fitting_tail() {
        assert_eq!(compact_path("~/Documents/GitHub/claude-rust", 40), "~/Documents/GitHub/claude-rust");
        assert_eq!(compact_path("~/Documents/GitHub/claude-rust", 22), "~/…/GitHub/claude-rust");
        assert_eq!(compact_path("~/Documents/GitHub/claude-rust", 16), "~/…/claude-rust");
        assert_eq!(compact_path("/Users/me/Documents/proj", 16), "/…/proj");
        assert_eq!(compact_path("/a/b/averyveryverylongname", 10), "/averyver…");
        assert_eq!(compact_path("~/averyveryverylongname", 10), "…/averyve…");
        assert_eq!(compact_path("averylongsegment/x", 10), "averylo…/x");
        assert_eq!(compact_path("nolongslashes", 5), "nolo…");
    }

    #[test]
    fn label_column_grows_with_names_up_to_a_third_of_the_screen() {
        assert_eq!(label_width(100, 3), 12);
        assert_eq!(label_width(100, 30), 30);
        assert_eq!(label_width(100, 60), 40);
        assert_eq!(label_width(140, 60), 46);
    }

    #[test]
    fn spinner_runs_out_and_back_in_twelve_frames() {
        let frames: Vec<&str> = (0..12).map(|index| spinner_frame(false, index * SPINNER_MS)).collect();
        assert_eq!(frames.concat(), "·✢✳✶✻✽✽✻✶✳✢·");
        assert_eq!(spinner_frame(true, 5 * SPINNER_MS), "✻");
        assert_eq!(spinner_frame(false, 12 * SPINNER_MS + 1), "·");
    }

    #[test]
    fn finished_rows_fold_after_the_cap_but_never_hide_the_opening_row() {
        assert_eq!(done_cap(40, 2), 26);
        assert_eq!(done_cap(16, 2), 4);
        assert_eq!(done_cap(10, 5), 0);
        let orders: Vec<f64> = (0..10).map(|index| 1_000_000.0 - index as f64 * 120_000.0).collect();
        assert_eq!(fold_at(&orders, 4, None), Some(4));
        assert_eq!(fold_at(&orders, 8, None), None);
        assert_eq!(fold_at(&orders, 4, Some(6)), None);
        let batched = [500_000.0, 400_000.0, 390_000.0, 380_000.0, 100_000.0, 0.0, -100_000.0, -200_000.0];
        assert_eq!(fold_at(&batched, 2, None), Some(4));
    }

    #[test]
    fn titles_count_blocked_rows_and_strip_control_characters() {
        assert_eq!(window_title(0), "mikmik agents");
        assert_eq!(window_title(2), "2 awaiting input · mikmik agents");
        assert_eq!(title_sequence("a\tb", false), "\x1b]0;a b\x07");
        assert_eq!(title_sequence("x", true), "\x1b]0;x\x1b\\");
    }
}
