use regex::Regex;
use std::collections::HashSet;
use std::sync::{LazyLock, Mutex};

pub(crate) const MAX_NAME: usize = 256;

const RULE: &str = "a name may not hold hidden, direction-changing or blank-like characters, < or >, or be over 256 characters";

const MOST_TOLD: usize = 100;

fn class(source: &str) -> Regex {
    Regex::new(&format!(r"\A(?:{source})\z")).expect("static class")
}

struct Classes {
    hidden: Regex,
    mark: Regex,
    nonspacing: Regex,
    letter_number_mark: Regex,
    soft_dotted: Regex,
    inherited: Regex,
    latin_or_common: Regex,
    arabic_or_inherited: Regex,
    ignorable: Regex,
    emoji: Regex,
    presentation: Regex,
    modifier: Regex,
    modifier_base: Regex,
    regional: Regex,
    wide_space: Regex,
}

static CLASSES: LazyLock<Classes> = LazyLock::new(|| Classes {
    hidden: class(concat!(
        r"[\p{Cc}\p{Cf}\p{Co}\p{Cn}\x{2028}\x{2029}",
        r"\x{ad}\x{34f}\x{61c}\x{115f}-\x{1160}\x{17b4}-\x{17b5}\x{180b}-\x{180f}\x{200b}-\x{200f}\x{202a}-\x{202e}",
        r"\x{2060}-\x{206f}\x{3164}\x{fe00}-\x{fe0f}\x{feff}\x{ffa0}\x{fff0}-\x{fffb}\x{1107f}\x{13430}-\x{1343f}",
        r"\x{16fe4}\x{1bca0}-\x{1bca3}\x{1d173}-\x{1d17a}\x{e0000}-\x{e0fff}\x{2800}]"
    )),
    mark: class(r"\p{M}"),
    nonspacing: class(r"\p{Mn}"),
    letter_number_mark: class(r"[\p{L}\p{N}\p{M}]"),
    soft_dotted: class(r"\p{Soft_Dotted}"),
    inherited: class(r"\p{sc=Inherited}"),
    latin_or_common: class(r"[\p{sc=Latin}\p{sc=Common}]"),
    arabic_or_inherited: class(r"[\p{sc=Arabic}\p{sc=Inherited}]"),
    ignorable: class(r"\p{Default_Ignorable_Code_Point}"),
    emoji: class(r"\p{Emoji}"),
    presentation: class(r"\p{Emoji_Presentation}"),
    modifier: class(r"\p{Emoji_Modifier}"),
    modifier_base: class(r"\p{Emoji_Modifier_Base}"),
    regional: class(r"\p{Regional_Indicator}"),
    wide_space: class(r"[\p{Zs}--\x20]"),
});

fn is(re: &Regex, ch: char) -> bool {
    let mut buf = [0u8; 4];
    re.is_match(ch.encode_utf8(&mut buf))
}

fn units(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

pub(crate) fn plain(name: &str) -> bool {
    !name.is_empty()
        && units(name) <= MAX_NAME
        && !name.chars().any(|ch| matches!(ch, '\0'..='\x1f' | '\x7f'..='\u{9f}' | '\u{2028}' | '\u{2029}' | '<' | '>'))
}

fn combining(ch: char) -> bool {
    matches!(ch, '\u{1160}'..='\u{11ff}' | '\u{d7b0}'..='\u{d7ff}') || is(&CLASSES.mark, ch)
}

fn may_join(name: &str) -> bool {
    name.chars().any(|ch| matches!(ch, '\u{200c}' | '\u{200d}' | '\u{fe0f}' | '\u{e007f}'))
}

fn emoji_element(chars: &[char], at: usize) -> Option<usize> {
    let classes = &*CLASSES;
    let ch = *chars.get(at)?;
    let next = chars.get(at + 1).copied();
    if is(&classes.modifier_base, ch) && next.is_some_and(|next| is(&classes.modifier, next)) {
        return Some(2);
    }
    if is(&classes.regional, ch) || matches!(ch, '0'..='9' | '#' | '*') {
        return None;
    }
    if is(&classes.presentation, ch) {
        return Some(1);
    }
    (is(&classes.emoji, ch) && next == Some('\u{fe0f}')).then_some(2)
}

fn rgi_emoji(chars: &[char], at: usize) -> Option<usize> {
    let ch = *chars.get(at)?;
    let next = chars.get(at + 1).copied();
    if is(&CLASSES.regional, ch) {
        return next.is_some_and(|next| is(&CLASSES.regional, next)).then_some(2);
    }
    if matches!(ch, '0'..='9' | '#' | '*') {
        return (next == Some('\u{fe0f}') && chars.get(at + 2) == Some(&'\u{20e3}')).then_some(3);
    }
    if ch == '\u{1f3f4}' {
        for tag in ["gbeng", "gbsct", "gbwls"] {
            let spelled: Vec<char> = tag.chars().map(|letter| char::from_u32(0xe0000 + letter as u32).unwrap_or(letter)).chain(['\u{e007f}']).collect();
            if chars.get(at + 1..at + 1 + spelled.len()) == Some(&spelled[..]) {
                return Some(1 + spelled.len());
            }
        }
    }
    let mut end = at + emoji_element(chars, at)?;
    while chars.get(end) == Some(&'\u{200d}') {
        let Some(more) = emoji_element(chars, end + 1) else { break };
        end += 1 + more;
    }
    Some(end - at)
}

fn indic_joiner(chars: &[char], at: usize) -> bool {
    const BLOCKS: [u32; 7] = [0x900, 0x980, 0xa80, 0xb00, 0xc00, 0xc80, 0xd00];
    let code = |offset: usize| at.checked_sub(offset).and_then(|index| chars.get(index)).map(|ch| *ch as u32);
    let after = chars.get(at + 1).map(|ch| *ch as u32);
    BLOCKS.iter().any(|&block| {
        let consonant = |code: Option<u32>| code.is_some_and(|code| (block + 0x15..=block + 0x39).contains(&code));
        code(1) == Some(block + 0x4d)
            && consonant(after)
            && (consonant(code(2)) || (block != 0xd00 && code(2) == Some(block + 0x3c) && consonant(code(3))))
    })
}

fn sinhala_joiner(chars: &[char], at: usize) -> bool {
    let consonant = |index: Option<usize>| index.and_then(|index| chars.get(index)).is_some_and(|ch| ('\u{d9a}'..='\u{dc6}').contains(ch));
    chars[at] == '\u{200d}'
        && at.checked_sub(1).and_then(|index| chars.get(index)) == Some(&'\u{dca}')
        && consonant(at.checked_sub(2))
        && consonant(Some(at + 1))
}

const JOINS_FORWARD: &[(u32, u32)] = &[
    (0x620, 0x620), (0x626, 0x626), (0x628, 0x628), (0x62a, 0x62e), (0x633, 0x63f), (0x641, 0x647), (0x649, 0x64a),
    (0x66e, 0x66f), (0x678, 0x687), (0x69a, 0x6bf), (0x6c1, 0x6c2), (0x6cc, 0x6cc), (0x6ce, 0x6ce), (0x6d0, 0x6d1),
    (0x6fa, 0x6fc), (0x6ff, 0x6ff), (0x750, 0x758), (0x75c, 0x76a), (0x76d, 0x770), (0x772, 0x772), (0x775, 0x777),
    (0x77a, 0x77f), (0x886, 0x886), (0x889, 0x88d), (0x88f, 0x88f), (0x8a0, 0x8a9), (0x8af, 0x8b0), (0x8b3, 0x8b8),
    (0x8ba, 0x8c8),
];

const JOINS_BACK: &[(u32, u32)] = &[
    (0x620, 0x620), (0x622, 0x63f), (0x641, 0x64a), (0x66e, 0x66f), (0x671, 0x673), (0x675, 0x6d3), (0x6d5, 0x6d5),
    (0x6ee, 0x6ef), (0x6fa, 0x6fc), (0x6ff, 0x6ff), (0x750, 0x77f), (0x870, 0x882), (0x886, 0x886), (0x889, 0x88f),
    (0x8a0, 0x8ac), (0x8ae, 0x8c8),
];

fn within(ranges: &[(u32, u32)], ch: char) -> bool {
    ranges.iter().any(|&(low, high)| (low..=high).contains(&(ch as u32)))
}

fn arabic_joiner(chars: &[char], at: usize) -> bool {
    if chars[at] != '\u{200c}' || !chars.get(at + 1).is_some_and(|ch| within(JOINS_BACK, *ch)) {
        return false;
    }
    let classes = &*CLASSES;
    let arabic_mark = |ch: char| is(&classes.arabic_or_inherited, ch) && !is(&classes.ignorable, ch) && is(&classes.nonspacing, ch);
    for marks in 0..=8 {
        let Some(letter) = at.checked_sub(1 + marks) else { return false };
        if within(JOINS_FORWARD, chars[letter]) {
            return true;
        }
        if !arabic_mark(chars[letter]) {
            return false;
        }
    }
    false
}

fn folded(name: &str) -> Vec<char> {
    let chars: Vec<char> = name.chars().collect();
    if !may_join(name) {
        return chars;
    }
    let mut out = Vec::with_capacity(chars.len());
    let mut at = 0;
    while at < chars.len() {
        match rgi_emoji(&chars, at) {
            Some(length) => {
                out.push('\u{263a}');
                at += length;
            }
            None => {
                out.push(chars[at]);
                at += 1;
            }
        }
    }
    (0..out.len())
        .filter(|&at| !(matches!(out[at], '\u{200c}' | '\u{200d}') && (indic_joiner(&out, at) || sinhala_joiner(&out, at) || arabic_joiner(&out, at))))
        .map(|at| out[at])
        .collect()
}

fn blank_like(name: &str) -> bool {
    name.starts_with(' ')
        || name.ends_with(' ')
        || name.chars().any(|ch| matches!(ch, '\u{fffc}' | '\u{1d159}' | '\u{13441}' | '\u{13442}' | '\u{16910}' | '\u{16fe4}') || is(&CLASSES.wide_space, ch))
}

fn clean(name: &str) -> bool {
    if !plain(name) {
        return false;
    }
    let chars = folded(name);
    if chars.iter().any(|&ch| is(&CLASSES.hidden, ch)) {
        return false;
    }
    if chars.iter().enumerate().any(|(at, &ch)| ch == '\u{20e3}' || (ch == '\u{263a}' && chars.get(at + 1).is_some_and(|&next| combining(next)))) {
        return false;
    }
    let raw: Vec<char> = name.chars().collect();
    if raw.windows(2).any(|pair| pair[0] == '\u{fe0f}' && ('\u{1f3fb}'..='\u{1f3ff}').contains(&pair[1])) {
        return false;
    }
    !blank_like(name)
}

fn stray_mark(chars: &[char]) -> bool {
    let classes = &*CLASSES;
    let mut run = 0;
    for (at, &ch) in chars.iter().enumerate() {
        let mark = combining(ch);
        run = if mark { run + 1 } else { 0 };
        if run >= 9 {
            return true;
        }
        if mark && (at == 0 || !is(&classes.letter_number_mark, chars[at - 1])) {
            return true;
        }
        if is(&classes.soft_dotted, ch) && chars[at + 1..].iter().take_while(|&&next| is(&classes.mark, next)).any(|&next| next == '\u{307}') {
            return true;
        }
        if matches!(ch, '\u{131}' | '\u{237}') && chars.get(at + 1).is_some_and(|&next| is(&classes.mark, next)) {
            return true;
        }
        if mark && !is(&classes.inherited, ch) {
            for &before in chars[..at].iter().rev() {
                if is(&classes.latin_or_common, before) {
                    return true;
                }
                if !combining(before) {
                    break;
                }
            }
        }
    }
    false
}

pub(crate) fn shown(name: &str) -> bool {
    clean(name) && !name.contains("  ") && !stray_mark(&folded(name))
}

fn strict() -> bool {
    !matches!(crate::config::growthbook_feature("tengu_slate_wicket"), Some(serde_json::Value::Bool(false)))
}

pub(crate) fn showable(name: &str) -> bool {
    shown(name) || (plain(name) && !strict())
}

fn colon_spaced(name: &str) -> bool {
    name.starts_with(' ')
        || name.ends_with(' ')
        || name.starts_with(':')
        || name.ends_with(':')
        || name.contains(": ")
        || name.contains(" :")
}

pub(crate) fn offered(name: &str) -> bool {
    (shown(name) && !colon_spaced(name)) || (plain(name) && !strict())
}

static TOLD: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

fn told_key(name: &str, why: &str) -> String {
    let visible = crate::code_review_eval::format::vc(&crate::code_review_eval::format::cut_units(name, 200));
    let spelled: String = visible
        .chars()
        .map(|ch| {
            if ch != ' ' && (is(&CLASSES.wide_space, ch) || matches!(ch, '\u{2028}' | '\u{2029}')) {
                format!("\\u{{{:X}}}", ch as u32)
            } else {
                ch.to_string()
            }
        })
        .collect();
    format!("{spelled} {why}")
}

pub(crate) fn refuse(name: &str, why: &str) {
    let key = told_key(name, why);
    let mut told = TOLD.lock().unwrap_or_else(|error| error.into_inner());
    if told.contains(&key) || told.len() >= MOST_TOLD {
        return;
    }
    told.insert(key.clone());
    let last = if told.len() == MOST_TOLD { ". No more are told" } else { "" };
    crate::skills::debug_log_at("WARN", &format!("[names] {key}: {RULE}{last}"));
}

pub(crate) fn agent_name_problem(name: &str) -> Option<String> {
    if name.starts_with('-') {
        return Some("Invalid \"name\": names must not start with \"-\"".to_string());
    }
    if units(name) > MAX_NAME {
        return Some(format!("Invalid \"name\": names must be at most {MAX_NAME} characters"));
    }
    if crate::unicode_norm::nfkc(name).contains(':') {
        return Some("Invalid \"name\": names must not contain \":\" (reserved for plugin namespacing)".to_string());
    }
    None
}

pub(crate) fn one_line(text: &str) -> String {
    static CONTROL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\p{Cc}\p{Cf}]").expect("static class"));
    let spaced = CONTROL.replace_all(text, " ");
    let collapsed = spaced.split_whitespace().collect::<Vec<_>>().join(" ");
    crate::code_review_eval::format::cut_units(&collapsed, 200)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_names_and_emoji_sequences_are_shown() {
        for name in ["deploy", "my-skill:sub", "caf\u{e9}", "cafe\u{301}", "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}", "\u{2764}\u{fe0f}", "1\u{fe0f}\u{20e3}", "\u{1f44d}\u{1f3fd}", "\u{915}\u{94d}\u{200d}\u{937}", "\u{645}\u{200c}\u{627}", "\u{1f3f4}\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}", "a b"] {
            assert!(shown(name), "{name:?} should be shown");
        }
    }

    #[test]
    fn hidden_direction_changing_and_blank_like_names_are_refused() {
        for name in [
            "",
            "evil\u{202e}gpj",
            "zero\u{200b}width",
            "a\u{200d}b",
            "tag\u{e0041}",
            "lt<gt",
            "line\nbreak",
            "nbsp\u{a0}here",
            " leading",
            "trailing ",
            "two  spaces",
            "\u{301}starts-with-mark",
            "i\u{307}dot",
            "\u{131}\u{301}",
            "a\u{93f}",
            "1\u{20e3}",
            "\u{2764}\u{fe0f}\u{1f3fb}",
            "\u{1f600}\u{fe0f}",
            "braille\u{2800}blank",
            "obj\u{fffc}",
            "a\u{300}\u{300}\u{300}\u{300}\u{300}\u{300}\u{300}\u{300}\u{300}",
        ] {
            assert!(!shown(name), "{name:?} should be refused");
        }
        assert!(!shown(&"x".repeat(257)));
        assert!(shown(&"x".repeat(256)));
        assert!(shown(&"\u{1f600}".repeat(128)));
        assert!(!shown(&"\u{1f600}".repeat(129)));
    }

    #[test]
    fn offered_names_keep_spaces_away_from_colons() {
        assert!(offered("plugin:skill"));
        assert!(offered("my skill"));
        assert!(!offered("plugin: skill"));
        assert!(!offered("plugin :skill"));
        assert!(!offered(":skill"));
        assert!(!offered("skill:"));
        assert!(showable("plugin: skill"));
        assert!(!showable("x\u{202e}y"));
    }

    #[test]
    fn agent_names_over_256_units_are_rejected() {
        assert_eq!(agent_name_problem(&"a".repeat(256)), None);
        assert_eq!(agent_name_problem(&"a".repeat(257)).as_deref(), Some("Invalid \"name\": names must be at most 256 characters"));
        assert_eq!(agent_name_problem("-x").as_deref(), Some("Invalid \"name\": names must not start with \"-\""));
        assert_eq!(agent_name_problem("a\u{ff1a}b").as_deref(), Some("Invalid \"name\": names must not contain \":\" (reserved for plugin namespacing)"));
    }

    #[test]
    fn a_refusal_line_spells_out_hidden_characters_and_separators() {
        assert_eq!(told_key("a\u{202e}b\u{3000}c", "is not offered"), "a\\u{202E}b\\u{3000}c is not offered");
    }
}
