use regex::Regex;
use std::sync::LazyLock;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Removed {
    pub total: usize,
    pub tags: usize,
    pub bidi: usize,
    pub zero_width: usize,
    pub selectors: usize,
    pub other: usize,
    pub kept_conditional: usize,
}

impl Removed {
    fn add(&mut self, other: &Removed) {
        self.total += other.total;
        self.tags += other.tags;
        self.bidi += other.bidi;
        self.zero_width += other.zero_width;
        self.selectors += other.selectors;
        self.other += other.other;
        self.kept_conditional += other.kept_conditional;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Edit {
    Remove(usize),
    Newline(usize),
}

const INVISIBLE: [(u32, u32); 20] = [
    (173, 173),
    (847, 847),
    (1564, 1564),
    (4447, 4448),
    (6068, 6069),
    (6155, 6159),
    (8203, 8207),
    (8234, 8238),
    (8288, 8303),
    (12644, 12644),
    (65024, 65039),
    (65279, 65279),
    (65440, 65440),
    (65520, 65531),
    (69759, 69759),
    (78896, 78911),
    (94180, 94180),
    (113824, 113827),
    (119155, 119162),
    (917504, 921599),
];

fn hidden(code: u32) -> bool {
    if code < 160 {
        return (code < 32 && code != 9 && code != 10) || code >= 127;
    }
    if code == 8232 || code == 8233 {
        return true;
    }
    INVISIBLE.iter().any(|(low, high)| (*low..=*high).contains(&code))
}

fn line_break(code: u32) -> bool {
    matches!(code, 10 | 11 | 12 | 13 | 133 | 8232 | 8233)
}

fn class(code: u32) -> &'static str {
    match code {
        917504..=917631 => "tags",
        1564 | 8206 | 8207 | 8234..=8238 | 8294..=8297 => "bidi",
        8203..=8205 | 8288 | 65279 => "zero_width",
        65024..=65039 | 917760..=917999 | 6155..=6157 | 6159 => "selectors",
        _ => "other",
    }
}

fn pattern(source: &str) -> Regex {
    Regex::new(source).expect("static pattern")
}

fn scripts(property: &str, names: &str) -> Regex {
    let set: String = names.split(' ').map(|name| format!("\\p{{{property}={name}}}")).collect();
    pattern(&format!("^[{set}]$"))
}

struct Pair {
    base: Regex,
    mark: Regex,
}

fn er(names: &str) -> Pair {
    Pair { base: scripts("Script", names), mark: scripts("Script_Extensions", names) }
}

fn ut(source: &str) -> Pair {
    Pair { base: pattern(source), mark: pattern(source) }
}

struct Sets {
    letter: Regex,
    mark: Regex,
    space: Regex,
    emoji: Regex,
    pictographic: Regex,
    math: Regex,
    rtl: Regex,
    arabic_like: Regex,
    digit: Regex,
    zwnj: Pair,
    zwj: Pair,
    joining: Pair,
    south_east_asian: Regex,
    south_east_asian_pair: Pair,
    ascii_digit: Regex,
    mongolian: Pair,
    khmer: Pair,
    hieroglyphs: Pair,
    duployan: Pair,
    brahmi: Regex,
    vs1_scripts: Regex,
}

static SETS: LazyLock<Sets> = LazyLock::new(|| Sets {
    letter: pattern(r"^\p{L}$"),
    mark: pattern(r"^\p{M}$"),
    space: pattern(r"^\p{White_Space}$"),
    emoji: pattern(r"^[\p{Emoji}\p{Extended_Pictographic}]$"),
    pictographic: pattern(r"^\p{Extended_Pictographic}$"),
    math: pattern(r"^\p{Sm}$"),
    rtl: scripts("Script", "Arabic Hebrew Syriac Thaana Nko Samaritan Mandaic Adlam Hanifi_Rohingya Yezidi"),
    arabic_like: scripts("Script", "Arabic Syriac Thaana Hanifi_Rohingya"),
    digit: pattern(r"^\p{Nd}$"),
    zwnj: er("Arabic Syriac Nko Mongolian Devanagari Bengali Gurmukhi Gujarati Oriya Tamil Telugu Kannada Malayalam Sinhala Myanmar Khmer Tibetan"),
    zwj: er("Devanagari Bengali Gurmukhi Gujarati Oriya Tamil Telugu Kannada Malayalam Sinhala Myanmar Khmer Tibetan Arabic Syriac Tifinagh"),
    joining: er("Arabic Syriac Mongolian Nko"),
    south_east_asian: scripts("Script", "Khmer Thai Lao Myanmar"),
    south_east_asian_pair: Pair {
        base: scripts("Script", "Khmer Thai Lao Myanmar"),
        mark: scripts("Script", "Khmer Thai Lao Myanmar"),
    },
    ascii_digit: pattern(r"^[0-9]$"),
    mongolian: ut(r"^\p{Script=Mongolian}$"),
    khmer: ut(r"^\p{Script=Khmer}$"),
    hieroglyphs: ut(r"^\p{Script=Egyptian_Hieroglyphs}$"),
    duployan: ut(r"^\p{Script=Duployan}$"),
    brahmi: pattern(r"^\p{Script=Brahmi}$"),
    vs1_scripts: scripts("Script", "Myanmar Phags_Pa Manichaean"),
});

fn is(set: &Regex, code: Option<u32>) -> bool {
    let Some(c) = code.and_then(char::from_u32) else { return false };
    let mut buffer = [0u8; 4];
    set.is_match(c.encode_utf8(&mut buffer))
}

fn letter_of(set: &Regex, code: Option<u32>) -> bool {
    is(&SETS.letter, code) && is(set, code)
}

const RING: usize = 16;

struct Ring {
    ring: [u32; RING],
    next: usize,
    size: usize,
    last_was_hidden: bool,
    kept_conditional: usize,
}

impl Ring {
    fn push(&mut self, code: u32, hidden: bool) {
        self.ring[self.next] = code;
        self.next = (self.next + 1) % RING;
        if self.size < RING {
            self.size += 1;
        }
        self.last_was_hidden = hidden;
        if hidden {
            self.kept_conditional += 1;
        }
    }

    fn get(&self, back: usize) -> Option<u32> {
        (back < self.size).then(|| self.ring[(self.next + 2 * RING - 1 - back) % RING])
    }

    fn after(&self, set: &Regex) -> bool {
        self.size > 0 && !self.last_was_hidden && is(set, self.get(0))
    }

    fn within(&self, pair: &Pair, any_base: bool) -> bool {
        if self.last_was_hidden {
            return false;
        }
        for back in 0..self.size {
            let code = self.get(back);
            if is(&SETS.mark, code) {
                if !is(&pair.mark, code) {
                    return false;
                }
                continue;
            }
            return if any_base { is(&pair.base, code) } else { letter_of(&pair.base, code) };
        }
        false
    }
}

fn next_is(code: Option<u32>, set: &Regex) -> bool {
    code.is_some_and(|code| !hidden(code)) && is(set, code)
}

fn next_letter_of(code: Option<u32>, pair: &Pair) -> bool {
    code.is_some_and(|code| !hidden(code)) && letter_of(&pair.base, code)
}

fn skin_tone(code: u32) -> bool {
    (127995..=127999).contains(&code)
}

fn keycap_base(code: u32) -> bool {
    (48..=57).contains(&code) || code == 35 || code == 42
}

fn line_has(set: &Regex, chars: &[char], from: usize) -> bool {
    for c in &chars[from..] {
        let code = *c as u32;
        if line_break(code) {
            return false;
        }
        let rtl_range = (1424..=2303).contains(&code)
            || (64285..=65023).contains(&code)
            || (65136..=65279).contains(&code)
            || (67584..=69631).contains(&code)
            || (124928..=126975).contains(&code);
        if rtl_range && letter_of(set, Some(code)) {
            return true;
        }
    }
    false
}

fn arabic_joining(code: Option<u32>) -> bool {
    code == Some(1600) || is(&SETS.rtl, code)
}

fn between_same(ring: &Ring, next: Option<u32>) -> bool {
    let letter = is(&SETS.letter, next);
    if !letter && !is(&SETS.digit, next) {
        return false;
    }
    for back in 0..ring.size {
        let code = ring.get(back);
        if code.is_some_and(hidden) {
            return true;
        }
        if is(&SETS.mark, code) {
            continue;
        }
        return if letter { is(&SETS.letter, code) && arabic_joining(code) == arabic_joining(next) } else { is(&SETS.digit, code) };
    }
    ring.size >= RING
}

const FLAG_TAGS: [&str; 3] = ["gbeng", "gbsct", "gbwls"];

fn flag_sequence(chars: &[char]) -> Option<usize> {
    let mut name = String::new();
    for (index, c) in chars.iter().enumerate().skip(1).take(6) {
        let code = *c as u32;
        if code == 917631 {
            return FLAG_TAGS.contains(&name.as_str()).then_some(index);
        }
        if !(917601..=917626).contains(&code) {
            return None;
        }
        name.push(char::from_u32(code - 917504)?);
    }
    None
}

fn non_ascii_text(text: &str) -> bool {
    text.chars().any(|c| !(c == '\t' || c == '\n' || (' '..='~').contains(&c)))
}

pub(super) fn scan(text: &str) -> (Vec<Edit>, Removed) {
    let mut removed = Removed::default();
    let mut edits = Vec::new();
    if !non_ascii_text(text) || !text.chars().any(|c| hidden(c as u32) && !matches!(c, '\t' | '\n')) {
        return (edits, removed);
    }
    let chars: Vec<char> = text.chars().collect();
    let mut ring = Ring { ring: [0; RING], next: 0, size: 0, last_was_hidden: false, kept_conditional: 0 };
    let mut line_start = 0;
    let mut rtl_line: Option<bool> = None;
    let mut arabic_line: Option<bool> = None;
    let mut index = 0;
    while index < chars.len() {
        let code = chars[index] as u32;
        if !hidden(code) {
            if code == 10 {
                line_start = index + 1;
                rtl_line = None;
                arabic_line = None;
            } else if code == 127988 {
                let window = &chars[index..chars.len().min(index + 7)];
                if let Some(end) = flag_sequence(window) {
                    ring.push(code, false);
                    for tag in &window[1..=end] {
                        ring.push(*tag as u32, true);
                    }
                    index += end + 1;
                    continue;
                }
            }
            ring.push(code, false);
            index += 1;
            continue;
        }
        if line_break(code) {
            let crlf = code == 13 && chars.get(index + 1) == Some(&'\n');
            if crlf {
                edits.push(Edit::Remove(index));
            } else {
                edits.push(Edit::Newline(index));
                removed.total += 1;
                removed.other += 1;
                ring.push(10, false);
                line_start = index + 1;
                rtl_line = None;
                arabic_line = None;
            }
            index += 1;
            continue;
        }
        let next = chars.get(index + 1).map(|c| *c as u32);
        let previous = ring.get(0);
        let after_hidden = ring.last_was_hidden;
        let sets = &*SETS;
        let keep = match code {
            8204 | 8205 => {
                let mut keep = ring.within(if code == 8204 { &sets.zwnj } else { &sets.zwj }, false);
                if !keep && code == 8205 {
                    let mut base = previous;
                    if base.is_some_and(|base| base == 65039 || skin_tone(base)) {
                        base = ring.get(1);
                        if base.is_some_and(|base| base == 65039 || skin_tone(base)) {
                            base = ring.get(2);
                        }
                    }
                    keep = previous.is_some_and(|previous| previous != 8205) && is(&sets.pictographic, base) && next_is(next, &sets.pictographic);
                }
                if !keep && previous.is_some() && !after_hidden {
                    keep = if code == 8204 {
                        next_letter_of(next, &sets.zwnj) && !is(&sets.space, previous) && !is(&sets.mark, previous)
                    } else {
                        next_letter_of(next, &sets.joining) && !is(&sets.letter, previous) && !is(&sets.digit, previous) && !is(&sets.mark, previous)
                    };
                }
                keep
            }
            8203 => {
                let within = ring.within(&sets.south_east_asian_pair, true);
                let before = next_is(next, &sets.south_east_asian) && !is(&sets.mark, next);
                (within && (before || next_is(next, &sets.ascii_digit))) || (before && ring.after(&sets.ascii_digit))
            }
            65038 | 65039 => {
                previous.is_some()
                    && !after_hidden
                    && ((previous.unwrap_or(0) >= 169 && is(&sets.emoji, previous)) || (previous.is_some_and(keycap_base) && next == Some(8419)))
            }
            65024..=65026 => {
                previous.is_some()
                    && !after_hidden
                    && (is(&sets.hieroglyphs.base, previous)
                        || (code == 65024
                            && ((previous.is_some_and(|p| (8704..=11007).contains(&p)) && is(&sets.math, previous))
                                || is(&sets.vs1_scripts, previous))))
            }
            8206 | 8207 | 1564 => {
                let direction = if code == 1564 {
                    *arabic_line.get_or_insert_with(|| line_has(&sets.arabic_like, &chars, line_start))
                } else {
                    *rtl_line.get_or_insert_with(|| line_has(&sets.rtl, &chars, line_start))
                };
                direction
                    && !after_hidden
                    && (next.is_none() || next.is_some_and(line_break) || (next.is_some_and(|n| !hidden(n)) && !is(&sets.mark, next)))
                    && !between_same(&ring, next)
            }
            847 => ring.after(&sets.mark) || (!after_hidden && next_is(next, &sets.mark)),
            6068 | 6069 => ring.within(&sets.khmer, false),
            6155..=6159 => ring.within(&sets.mongolian, false) || (!after_hidden && next_letter_of(next, &sets.mongolian)),
            69759 => ring.after(&sets.brahmi) && next_is(next, &sets.brahmi),
            78896..=78911 => ring.within(&sets.hieroglyphs, false) || (!after_hidden && next_letter_of(next, &sets.hieroglyphs)),
            113824..=113827 => ring.within(&sets.duployan, false) || (!after_hidden && next_letter_of(next, &sets.duployan)),
            _ => false,
        };
        if keep {
            ring.push(code, true);
        } else {
            edits.push(Edit::Remove(index));
            removed.total += 1;
            match class(code) {
                "tags" => removed.tags += 1,
                "bidi" => removed.bidi += 1,
                "zero_width" => removed.zero_width += 1,
                "selectors" => removed.selectors += 1,
                _ => removed.other += 1,
            }
        }
        index += 1;
    }
    removed.kept_conditional = ring.kept_conditional;
    (edits, removed)
}

fn enabled() -> bool {
    !matches!(crate::config::growthbook_feature("tengu_tranquil_cloud"), Some(serde_json::Value::Bool(false)))
}

pub(super) fn strip(text: &str) -> (String, Vec<Edit>, Removed) {
    let (edits, removed) = scan(text);
    if edits.is_empty() || !enabled() {
        return (text.to_string(), Vec::new(), Removed::default());
    }
    (apply(text, &edits), edits, removed)
}

fn apply(text: &str, edits: &[Edit]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending = edits.iter().peekable();
    for (index, c) in text.chars().enumerate() {
        match pending.peek() {
            Some(Edit::Remove(at)) if *at == index => {
                pending.next();
            }
            Some(Edit::Newline(at)) if *at == index => {
                pending.next();
                out.push('\n');
            }
            _ => out.push(c),
        }
    }
    out
}

pub(super) fn ordered_shift(edits: &[Edit]) -> impl FnMut(usize) -> usize + '_ {
    let mut removals = edits.iter().filter_map(|edit| match edit {
        Edit::Remove(at) => Some(*at),
        Edit::Newline(_) => None,
    }).peekable();
    let mut removed = 0;
    move |position| {
        while removals.next_if(|&at| at < position).is_some() {
            removed += 1;
        }
        position - removed
    }
}

pub(super) fn total(parts: &[Removed]) -> Removed {
    let mut sum = Removed::default();
    for part in parts {
        sum.add(part);
    }
    sum
}

pub(super) fn needs_review(cleaned: &str, removed: &Removed, prompt_mode: bool) -> bool {
    const EXIT_WORDS: [&str; 6] = ["exit", "quit", ":q", ":q!", ":wq", ":wq!"];
    let trimmed = cleaned.trim();
    !prompt_mode
        || trimmed.is_empty()
        || removed.bidi > 0
        || trimmed.starts_with('/')
        || trimmed.starts_with('!')
        || EXIT_WORDS.contains(&trimmed)
}

pub(super) fn feedback(count: usize, category: &str) -> String {
    let lead = if count == 1 { "Removed 1 invisible character".to_string() } else { format!("Removed {count} invisible characters") };
    match category {
        "review_typed" => format!("{lead} \u{b7} piped text not kept \u{b7} review and press Enter to send"),
        "review" => format!("{lead} \u{b7} review and press Enter to send"),
        "empty" => format!("{lead} \u{b7} nothing left to send"),
        "sent" => format!("{lead} from the launch prompt before sending it"),
        _ => format!("{lead} from your prompt"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cleaned(text: &str) -> (String, Removed) {
        let (edits, removed) = scan(text);
        (apply(text, &edits), removed)
    }

    #[test]
    fn hidden_characters_go_and_are_counted_by_class() {
        let (text, removed) = cleaned("fix\u{200b} the \u{e0041}\u{e0042}bug\u{202e}\u{7}");
        assert_eq!(text, "fix the bug");
        assert_eq!(removed, Removed { total: 5, tags: 2, bidi: 1, zero_width: 1, selectors: 0, other: 1, kept_conditional: 0 });
        assert_eq!(cleaned("plain ascii\ttext\n").1.total, 0);
    }

    #[test]
    fn joiners_an_emoji_or_script_needs_are_kept() {
        let family = "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}";
        assert_eq!(cleaned(family), (family.to_string(), Removed { kept_conditional: 2, ..Removed::default() }));
        assert_eq!(cleaned("\u{2764}\u{fe0f}").0, "\u{2764}\u{fe0f}");
        assert_eq!(cleaned("a\u{fe0f}").0, "a");
        let persian = "\u{645}\u{6cc}\u{200c}\u{62e}\u{648}\u{627}\u{647}\u{645}";
        assert_eq!(cleaned(persian).0, persian);
        let wales = "\u{1f3f4}\u{e0067}\u{e0062}\u{e0077}\u{e006c}\u{e0073}\u{e007f}";
        assert_eq!(cleaned(wales).0, wales);
    }

    #[test]
    fn line_breaks_are_spelled_as_line_feeds() {
        let (text, removed) = cleaned("a\u{2028}b\r\nc\u{b}d\u{200b}");
        assert_eq!(text, "a\nb\nc\nd");
        assert_eq!((removed.total, removed.other, removed.zero_width), (3, 2, 1));
    }

    #[test]
    fn the_feedback_says_what_happens_to_the_prompt() {
        let removed = Removed { total: 2, zero_width: 2, ..Removed::default() };
        assert!(!needs_review("fix the bug", &removed, true));
        assert!(needs_review("/model", &removed, true));
        assert!(needs_review("exit", &removed, true));
        assert!(needs_review("ls", &removed, false));
        assert!(needs_review("text", &Removed { bidi: 1, ..removed }, true));
        assert_eq!(feedback(2, "cleaned"), "Removed 2 invisible characters from your prompt");
        assert_eq!(feedback(1, "review"), "Removed 1 invisible character \u{b7} review and press Enter to send");
        assert_eq!(feedback(3, "empty"), "Removed 3 invisible characters \u{b7} nothing left to send");
        assert_eq!(feedback(1, "sent"), "Removed 1 invisible character from the launch prompt before sending it");
    }

    #[test]
    fn positions_follow_the_removed_characters() {
        let (edits, _) = scan("\u{200b}ab\u{200b}[Pasted text #1]");
        let shift = ordered_shift(&edits);
        assert_eq!([0, 1, 3, 4, 4, 6].map(shift), [0, 0, 2, 2, 2, 4]);
    }

    #[test]
    fn a_piped_launch_command_put_up_for_review_says_the_pipe_is_dropped() {
        assert_eq!(feedback(2, "review_typed"), "Removed 2 invisible characters \u{b7} piped text not kept \u{b7} review and press Enter to send");
        assert_eq!(feedback(1, "sent"), "Removed 1 invisible character from the launch prompt before sending it");
    }
}
