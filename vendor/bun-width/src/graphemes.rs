//! Extended grapheme clusters (UAX #29): the reference's
//! `new Intl.Segmenter(void 0, {granularity: "grapheme"})` (`Fa`), and the
//! clusters Bun's `stringWidth`, `sliceAnsi` and `wrapAnsi` measure, cut and
//! wrap by.
//!
//! The reference's segmenter is JavaScriptCore's over the system ICU (the
//! 2.1.309 macOS binary links `libicucore.A.dylib` 78.1, Unicode 17.0.0).
//! The tables in `tables.rs` are generated for that version by
//! `scripts/gen_graphemes.py`, which also checks the rules below against
//! GraphemeBreakTest and the system ICU.

mod tables;

#[cfg(test)]
mod break_test;

use tables::CLASSES;

/// A code point's part in the break rules: its Grapheme_Cluster_Break
/// value, with `Extended_Pictographic` and the `Indic_Conjunct_Break`
/// values folded in (no code point has two of these).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Class {
    Other,
    Cr,
    Lf,
    Control,
    /// `Extend` with `InCB=None`.
    Extend,
    /// U+200D, `InCB=Extend` too.
    Zwj,
    RegionalIndicator,
    Prepend,
    SpacingMark,
    L,
    V,
    T,
    Lv,
    Lvt,
    /// `Extended_Pictographic`.
    Pictographic,
    /// `InCB=Consonant`.
    Consonant,
    /// `Extend` with `InCB=Extend`.
    IndicExtend,
    /// `Extend` with `InCB=Linker`.
    Linker,
}

fn class(ch: char) -> Class {
    let cp = ch as u32;
    if cp < 0x7F {
        return match cp {
            0x0A => Class::Lf,
            0x0D => Class::Cr,
            0x00..=0x1F => Class::Control,
            _ => Class::Other,
        };
    }
    let at = CLASSES.partition_point(|&(_, last, _)| last < cp);
    match CLASSES.get(at) {
        Some(&(first, _, class)) if first <= cp => class,
        _ => Class::Other,
    }
}

/// GB11's context: `\p{ExtPict} Extend*`, then its `ZWJ`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Emoji {
    None,
    Pictographic,
    Joined,
}

/// GB9c's context: `InCB=Consonant [InCB=Extend InCB=Linker]*`, then
/// whether a linker is among them.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Conjunct {
    None,
    Consonant,
    Linked,
}

/// What the rules read of the cluster so far. Every context a rule looks
/// back on lies inside the current cluster, so each cluster starts afresh.
struct Cluster {
    last: Class,
    emoji: Emoji,
    conjunct: Conjunct,
    /// GB12/13: an odd run of regional indicators ends the cluster so far.
    odd_flags: bool,
}

impl Cluster {
    fn new(first: Class) -> Self {
        let mut cluster = Cluster { last: first, emoji: Emoji::None, conjunct: Conjunct::None, odd_flags: false };
        cluster.push(first);
        cluster
    }

    /// Whether `next` stays in the cluster: no boundary before it.
    fn joins(&self, next: Class) -> bool {
        use Class::*;
        match (self.last, next) {
            (Cr, Lf) => true,
            (Cr | Lf | Control, _) | (_, Cr | Lf | Control) => false,
            (L, L | V | Lv | Lvt) | (Lv | V, V | T) | (Lvt | T, T) => true,
            (_, Extend | IndicExtend | Linker | Zwj | SpacingMark) | (Prepend, _) => true,
            (_, Consonant) if self.conjunct == Conjunct::Linked => true,
            (Zwj, Pictographic) => self.emoji == Emoji::Joined,
            (RegionalIndicator, RegionalIndicator) => self.odd_flags,
            _ => false,
        }
    }

    fn push(&mut self, next: Class) {
        use Class::*;
        self.emoji = match (next, self.emoji) {
            (Pictographic, _) => Emoji::Pictographic,
            (Extend | IndicExtend | Linker, Emoji::Pictographic) => Emoji::Pictographic,
            (Zwj, Emoji::Pictographic) => Emoji::Joined,
            _ => Emoji::None,
        };
        self.conjunct = match (next, self.conjunct) {
            (Consonant, _) => Conjunct::Consonant,
            (_, Conjunct::None) => Conjunct::None,
            (Linker, _) => Conjunct::Linked,
            (IndicExtend | Zwj, held) => held,
            _ => Conjunct::None,
        };
        self.odd_flags = next == RegionalIndicator && !self.odd_flags;
        self.last = next;
    }
}

/// The byte length of the first cluster of `text`; 0 when it is empty.
fn first_len(text: &str) -> usize {
    // Two ASCII bytes always break between them, except CR LF.
    match text.as_bytes() {
        [] => return 0,
        [b'\r', b'\n', ..] => return 2,
        [a, b, ..] if a.is_ascii() && b.is_ascii() => return 1,
        _ => {}
    }
    let mut chars = text.char_indices();
    let Some((_, first)) = chars.next() else { return 0 };
    let mut cluster = Cluster::new(class(first));
    for (at, ch) in chars {
        let next = class(ch);
        if !cluster.joins(next) {
            return at;
        }
        cluster.push(next);
    }
    text.len()
}

/// The clusters of `text`, in order (`Fa().segment(text)`'s `segment`s).
pub fn graphemes(text: &str) -> Graphemes<'_> {
    Graphemes { rest: text }
}

pub struct Graphemes<'a> {
    rest: &'a str,
}

impl<'a> Iterator for Graphemes<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<&'a str> {
        let len = first_len(self.rest);
        if len == 0 {
            return None;
        }
        let (cluster, rest) = self.rest.split_at(len);
        self.rest = rest;
        Some(cluster)
    }
}

/// The clusters of `text` with their byte offsets (`segment`, `index`).
pub fn indices(text: &str) -> Indices<'_> {
    Indices { text, at: 0 }
}

pub struct Indices<'a> {
    text: &'a str,
    at: usize,
}

impl<'a> Iterator for Indices<'a> {
    type Item = (usize, &'a str);

    fn next(&mut self) -> Option<(usize, &'a str)> {
        let start = self.at;
        let len = first_len(&self.text[start..]);
        if len == 0 {
            return None;
        }
        self.at = start + len;
        Some((start, &self.text[start..self.at]))
    }
}

/// The first cluster, empty for empty text (`wZ`).
pub fn first(text: &str) -> &str {
    &text[..first_len(text)]
}

/// The last cluster, empty for empty text (`BY`).
pub fn last(text: &str) -> &str {
    graphemes(text).last().unwrap_or("")
}

/// The last grapheme boundary before char index `at`, as a char index
/// (`Cursor.prevOffset`); 0 at the start.
pub fn boundary_before(text: &str, at: usize) -> usize {
    let mut start = 0;
    for grapheme in graphemes(text) {
        let end = start + grapheme.chars().count();
        if end >= at {
            break;
        }
        start = end;
    }
    start
}

/// The first grapheme boundary after char index `at`, as a char index
/// (`Cursor.nextOffset`); the char count at the end.
pub fn boundary_after(text: &str, at: usize) -> usize {
    let mut end = 0;
    for grapheme in graphemes(text) {
        end += grapheme.chars().count();
        if end > at {
            break;
        }
    }
    end
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_are_for_the_reference_unicode() {
        assert_eq!(tables::UNICODE_VERSION, "17.0.0");
    }

    #[test]
    fn every_grapheme_break_test_case_splits_as_listed() {
        for (text, clusters) in break_test::CASES {
            assert_eq!(graphemes(text).collect::<Vec<_>>(), *clusters, "{text:?}");
            let starts: Vec<usize> = clusters.iter().scan(0, |at, cluster| {
                let start = *at;
                *at += cluster.len();
                Some(start)
            }).collect();
            assert_eq!(indices(text).map(|(at, _)| at).collect::<Vec<_>>(), starts, "{text:?}");
        }
    }

    #[test]
    fn clusters_the_terminal_meets() {
        let split = |text: &str| graphemes(text).collect::<Vec<_>>();
        assert_eq!(split("a\r\nb\n\n"), ["a", "\r\n", "b", "\n", "\n"]);
        assert_eq!(split("e\u{301}x"), ["e\u{301}", "x"]);
        assert_eq!(split("\u{1F469}\u{200D}\u{1F4BB}!"), ["\u{1F469}\u{200D}\u{1F4BB}", "!"]);
        assert_eq!(split("\u{1F44D}\u{1F3FD}"), ["\u{1F44D}\u{1F3FD}"]);
        assert_eq!(split("\u{1F1EF}\u{1F1F5}\u{1F1FA}"), ["\u{1F1EF}\u{1F1F5}", "\u{1F1FA}"]);
        assert_eq!(split("\u{915}\u{94D}\u{937}\u{93F}"), ["\u{915}\u{94D}\u{937}\u{93F}"]);
        assert_eq!(split("\u{1100}\u{1161}\u{11A8}"), ["\u{1100}\u{1161}\u{11A8}"]);
        assert_eq!(split("1\u{FE0F}\u{20E3}"), ["1\u{FE0F}\u{20E3}"]);
        assert_eq!(split("\u{2764}\u{FE0F}"), ["\u{2764}\u{FE0F}"]);
        assert!(split("").is_empty());
    }

    #[test]
    fn first_and_last() {
        assert_eq!(first("\u{1F44D}\u{1F3FD}ab"), "\u{1F44D}\u{1F3FD}");
        assert_eq!(last("ab\u{1F44D}\u{1F3FD}"), "\u{1F44D}\u{1F3FD}");
        assert_eq!(last("x\r\n"), "\r\n");
        assert_eq!(first(""), "");
        assert_eq!(last(""), "");
    }

    #[test]
    fn char_boundaries_step_over_whole_clusters() {
        // a, e + acute, woman + ZWJ + laptop, b: boundaries at chars 0, 1, 3, 6, 7.
        let text = "ae\u{301}\u{1F469}\u{200D}\u{1F4BB}b";
        assert_eq!(boundary_after(text, 1), 3);
        assert_eq!(boundary_after(text, 3), 6);
        assert_eq!(boundary_after(text, 4), 6);
        assert_eq!(boundary_after(text, 7), 7);
        assert_eq!(boundary_before(text, 6), 3);
        assert_eq!(boundary_before(text, 5), 3);
        assert_eq!(boundary_before(text, 3), 1);
        assert_eq!(boundary_before(text, 1), 0);
        assert_eq!(boundary_before(text, 0), 0);
    }
}
