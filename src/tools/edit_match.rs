use regex::Regex;

const LEFT_SINGLE: char = '\u{2018}';
const RIGHT_SINGLE: char = '\u{2019}';
const LEFT_DOUBLE: char = '\u{201C}';
const RIGHT_DOUBLE: char = '\u{201D}';

pub const ESCAPE_NOTE: &str = "\n(note: Edit also tried swapping \\uXXXX escapes and their characters; neither form matched, so the mismatch is likely elsewhere in old_string. Re-read the file and copy the exact surrounding text.)";

pub fn straighten(text: &str) -> String {
    text.chars()
        .map(|ch| match ch {
            LEFT_SINGLE | RIGHT_SINGLE => '\'',
            LEFT_DOUBLE | RIGHT_DOUBLE => '"',
            other => other,
        })
        .collect()
}

fn has_escape(text: &str) -> bool {
    let bytes = text.as_bytes();
    (0..bytes.len().saturating_sub(5)).any(|at| {
        bytes[at] == b'\\' && bytes[at + 1] == b'u' && bytes[at + 2..at + 6].iter().all(u8::is_ascii_hexdigit)
    })
}

fn has_non_ascii(text: &str) -> bool {
    !text.is_ascii()
}

pub fn mentions_escapes(old: &str) -> bool {
    has_escape(old) || has_non_ascii(old)
}

fn unescape(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut units: Vec<u16> = Vec::new();
    let mut at = 0;
    while at < chars.len() {
        if chars[at] == '\\' && chars.get(at + 1) == Some(&'\\') {
            units.extend_from_slice(&[b'\\' as u16; 2]);
            at += 2;
        } else if chars[at] == '\\'
            && chars.get(at + 1) == Some(&'u')
            && chars.len() >= at + 6
            && chars[at + 2..at + 6].iter().all(char::is_ascii_hexdigit)
        {
            let hex: String = chars[at + 2..at + 6].iter().collect();
            units.push(u16::from_str_radix(&hex, 16).unwrap_or(0));
            at += 6;
        } else {
            let mut buffer = [0u16; 2];
            units.extend_from_slice(chars[at].encode_utf16(&mut buffer));
            at += 1;
        }
    }
    String::from_utf16_lossy(&units)
}

fn escaped_length(text: &str) -> usize {
    text.encode_utf16().map(|unit| if unit < 128 { 1 } else { 6 }).sum()
}

fn escaped_pattern(old: &str) -> Option<String> {
    let mut out = String::new();
    // Only a leading backslash run can depend on bytes outside the match.
    if old.starts_with('\\') || !old.as_bytes()[0].is_ascii() {
        out.push_str(r"(?:\A|[^\\])(?:\\\\)*");
    }
    let mut odd = false;
    for unit in old.encode_utf16() {
        if unit >= 128 {
            if odd {
                return None;
            }
            out.push_str("\\\\u");
            for digit in format!("{unit:04x}").chars() {
                if digit.is_ascii_lowercase() {
                    out.push('[');
                    out.push(digit);
                    out.push(digit.to_ascii_uppercase());
                    out.push(']');
                } else {
                    out.push(digit);
                }
            }
        } else {
            let ch = char::from(unit as u8);
            if regex_syntax::is_meta_character(ch) {
                out.push('\\');
            }
            out.push(ch);
        }
        odd = unit == b'\\' as u16 && !odd;
    }
    (!odd).then_some(out)
}

fn find_escaped(old: &str, file: &str) -> Option<String> {
    let pattern = Regex::new(&escaped_pattern(old)?).ok()?;
    let end = pattern.find(file)?.end();
    let start = end - escaped_length(old);
    let actual = &file[start..end];
    // Replacement targets the first exact spelling, even if it was escaped.
    (file.find(actual) == Some(start)).then(|| actual.to_owned())
}

/// The text an Edit replaces and the byte offset of its first occurrence.
pub struct Found {
    pub actual: String,
    pub at: usize,
}

/// Finds `old`, or the file's spelling of it through the quote and escape
/// fallbacks, which run only after an exact miss.
pub fn find_old(file: &str, old: &str) -> Option<Found> {
    if let Some(at) = memchr::memmem::find(file.as_bytes(), old.as_bytes()) {
        return Some(Found { actual: old.to_string(), at });
    }
    let actual = fallback_old_string(file, old)?;
    let at = memchr::memmem::find(file.as_bytes(), actual.as_bytes())?;
    Some(Found { actual, at })
}

pub fn actual_old_string(file: &str, old: &str) -> Option<String> {
    find_old(file, old).map(|found| found.actual)
}

/// `file.matches(actual).count()`: non-overlapping occurrences, counted on
/// from the first.
pub fn count(file: &str, found: &Found) -> usize {
    let rest = &file.as_bytes()[found.at + found.actual.len()..];
    1 + memchr::memmem::find_iter(rest, found.actual.as_bytes()).count()
}

fn fallback_old_string(file: &str, old: &str) -> Option<String> {
    if old.contains(['\'', '"', LEFT_SINGLE, RIGHT_SINGLE, LEFT_DOUBLE, RIGHT_DOUBLE]) {
        let straight_old = straighten(old);
        let straight_file = straighten(file);
        if let Some(found) = straight_file.find(&straight_old) {
            let skip = straight_file[..found].chars().count();
            let take = old.chars().count();
            return Some(file.chars().skip(skip).take(take).collect());
        }
    }
    if has_escape(old) {
        let decoded = unescape(old);
        if decoded != old && file.contains(&decoded) {
            return Some(decoded);
        }
    }
    if has_non_ascii(old) {
        if escaped_length(old) > super::file_io::utf16_units(file) || !file.contains("\\u") {
            return None;
        }
        return find_escaped(old, file);
    }
    None
}

fn opens_quote(chars: &[char], at: usize) -> bool {
    at == 0
        || matches!(
            chars[at - 1],
            ' ' | '\t' | '\n' | '\r' | '(' | '[' | '{' | '\u{2014}' | '\u{2013}'
        )
}

fn curl_double(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    chars
        .iter()
        .enumerate()
        .map(|(at, ch)| match ch {
            '"' if opens_quote(&chars, at) => LEFT_DOUBLE,
            '"' => RIGHT_DOUBLE,
            other => *other,
        })
        .collect()
}

fn curl_single(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    chars
        .iter()
        .enumerate()
        .map(|(at, ch)| {
            if *ch != '\'' {
                return *ch;
            }
            let before = at > 0 && chars[at - 1].is_alphabetic();
            let after = at + 1 < chars.len() && chars[at + 1].is_alphabetic();
            if before && after {
                RIGHT_SINGLE
            } else if opens_quote(&chars, at) {
                LEFT_SINGLE
            } else {
                RIGHT_SINGLE
            }
        })
        .collect()
}

fn match_quote_style(old: &str, actual: &str, new: &str) -> String {
    if old == actual || straighten(old) != straighten(actual) {
        return new.to_string();
    }
    let double = actual.contains(LEFT_DOUBLE) || actual.contains(RIGHT_DOUBLE);
    let single = actual.contains(LEFT_SINGLE) || actual.contains(RIGHT_SINGLE);
    let mut out = new.to_string();
    if double {
        out = curl_double(&out);
    }
    if single {
        out = curl_single(&out);
    }
    out
}

fn match_escape_style(old: &str, actual: &str, new: &str) -> String {
    if old == actual {
        return new.to_string();
    }
    if has_non_ascii(old) && escaped_length(old) == actual.encode_utf16().count() && find_escaped(old, actual).is_some() {
        let mut spelled: std::collections::HashMap<u16, String> = std::collections::HashMap::new();
        let (mut upper, mut lower) = (0, 0);
        let actual_bytes = actual.as_bytes();
        let mut at = 0;
        for unit in old.encode_utf16() {
            if unit >= 128 {
                let digits = std::str::from_utf8(&actual_bytes[at + 2..at + 6]).unwrap_or("0000").to_string();
                for digit in digits.chars() {
                    if ('a'..='f').contains(&digit) {
                        lower += 1;
                    } else if ('A'..='F').contains(&digit) {
                        upper += 1;
                    }
                }
                spelled.insert(unit, digits);
                at += 6;
            } else {
                at += 1;
            }
        }
        let mut out = String::new();
        for unit in new.encode_utf16() {
            if unit < 128 {
                out.push(char::from(unit as u8));
            } else if let Some(digits) = spelled.get(&unit) {
                out.push_str("\\u");
                out.push_str(digits);
            } else {
                let digits = format!("{unit:04x}");
                out.push_str("\\u");
                out.push_str(&if upper > lower { digits.to_ascii_uppercase() } else { digits });
            }
        }
        return out;
    }
    if has_escape(old) && unescape(old) == actual {
        return unescape(new);
    }
    new.to_string()
}

pub fn adapt_new_string(old: &str, actual: &str, new: &str) -> String {
    match_escape_style(old, actual, &match_quote_style(old, actual, new))
}

/// `file.replacen(target, new, 1)`, or `replace` for all, where `at` is the
/// first occurrence of `actual` (from `find_old`). Removing text that does not
/// end a line removes the line break after it when some occurrence has one.
pub fn replace(file: &str, actual: &str, at: usize, new: &str, all: bool) -> String {
    let with_break;
    let (target, at) = if new.is_empty() && !actual.ends_with('\n') {
        with_break = format!("{actual}\n");
        // Every occurrence of the longer text is one of `actual`, so none precedes `at`.
        match memchr::memmem::find(&file.as_bytes()[at..], with_break.as_bytes()) {
            Some(skip) => (with_break.as_str(), at + skip),
            None => (actual, at),
        }
    } else {
        (actual, at)
    };
    let mut out = String::with_capacity(file.len() - target.len() + new.len());
    out.push_str(&file[..at]);
    out.push_str(new);
    let mut start = at + target.len();
    if all {
        let from = start;
        for found in memchr::memmem::find_iter(&file.as_bytes()[from..], target.as_bytes()) {
            out.push_str(&file[start..from + found]);
            out.push_str(new);
            start = from + found + target.len();
        }
    }
    out.push_str(&file[start..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_through_curly_quotes_and_curls_the_replacement() {
        let file = "say \u{201C}hello\u{201D} it\u{2019}s";
        let old = "say \"hello\" it's";
        let actual = actual_old_string(file, old).unwrap();
        assert_eq!(actual, file);
        assert_eq!(adapt_new_string(old, &actual, "say \"bye\" it's"), "say \u{201C}bye\u{201D} it\u{2019}s");
    }

    #[test]
    fn swaps_escapes_both_ways() {
        let file = "name = \"caf\\u00e9\"";
        let old = "name = \"caf\u{e9}\"";
        let actual = actual_old_string(file, old).unwrap();
        assert_eq!(actual, file);
        assert_eq!(adapt_new_string(old, &actual, "tea\u{e9}\u{f1}"), "tea\\u00e9\\u00f1");
        let file = "name = \"caf\u{e9}\"";
        let old = "name = \"caf\\u00e9\"";
        let actual = actual_old_string(file, old).unwrap();
        assert_eq!(actual, file);
        assert_eq!(adapt_new_string(old, &actual, "tea\\u00e9"), "tea\u{e9}");
    }

    #[test]
    fn an_escaped_backslash_is_not_an_escape() {
        assert_eq!(actual_old_string("caf\\\\u00e9", "caf\u{e9}"), None);
    }

    #[test]
    fn escaped_matches_respect_slash_parity_and_the_first_exact_spelling() {
        assert_eq!(actual_old_string(r"\\u00e9 \u00e9", "é"), None);
        assert_eq!(actual_old_string(r"\\u00e9 \u00E9", "é").as_deref(), Some(r"\u00E9"));
        assert_eq!(actual_old_string(r"文\\\u00e9", "é").as_deref(), Some(r"\u00e9"));
        assert_eq!(actual_old_string(r"\\\u00e9", r"\\é").as_deref(), Some(r"\\\u00e9"));
        assert_eq!(actual_old_string(r"ab\\u00e9", r"ab\é"), None);
        assert_eq!(actual_old_string(r"[\uD83D\uDE00].", "[😀].").as_deref(), Some(r"[\uD83D\uDE00]."));
    }

    #[test]
    fn removing_text_removes_its_line_break() {
        let replace = |file: &str, old: &str, new: &str, all: bool| {
            let found = find_old(file, old).unwrap();
            super::replace(file, &found.actual, found.at, new, all)
        };
        assert_eq!(replace("alpha\nbeta\ngamma\n", "beta", "", false), "alpha\ngamma\n");
        assert_eq!(replace("a\nb\n", "b\n", "", false), "a\n");
        assert_eq!(replace("x x", "x", "y", true), "y y");
        assert_eq!(replace("ab ab\n ab", "ab", "", false), "ab  ab");
        assert_eq!(replace("ab ab\n ab\n", "ab", "", true), "ab  ");
    }

    // The match, count and splice against `str`'s own searches, which the
    // single-pass forms replace.
    #[test]
    fn counts_and_replacements_match_str_semantics() {
        for (file, old, new) in [
            ("aaaa", "aa", "x"),
            ("aaa", "aa", ""),
            ("aaaaa", "aa", "b"),
            ("x\ny\nx\ny\n", "x", ""),
            ("x\ny\nx", "x", ""),
            ("caf\u{e9} caf\u{e9}\n", "caf\u{e9}", "tea"),
            ("one\r\ntwo\r\none\r\n", "one\r\n", "1\r\n"),
            ("\u{1F600}a\u{1F600}a", "\u{1F600}a", "b"),
            ("abcabcab", "abcab", ""),
            ("unique line\nother\n", "unique line", "changed"),
        ] {
            let found = find_old(file, old).unwrap();
            assert_eq!(found.at, file.find(old).unwrap(), "{file:?}");
            assert_eq!(count(file, &found), file.matches(old).count(), "{file:?}");
            for all in [false, true] {
                let with_break = format!("{old}\n");
                let target = if new.is_empty() && !old.ends_with('\n') && file.contains(&with_break) { with_break.as_str() } else { old };
                let expected = if all { file.replace(target, new) } else { file.replacen(target, new, 1) };
                assert_eq!(replace(file, &found.actual, found.at, new, all), expected, "{file:?} {all}");
            }
        }
        // A fallback spelling is found at its own first offset.
        let file = "x = \u{201C}a\u{201D}; y = \u{201C}a\u{201D};";
        let found = find_old(file, "\"a\"").unwrap();
        assert_eq!((found.actual.as_str(), found.at), ("\u{201C}a\u{201D}", file.find('\u{201C}').unwrap()));
        assert_eq!(count(file, &found), 2);
    }

    #[test]
    fn the_note_applies_to_escapes_and_non_ascii_only() {
        assert!(mentions_escapes("caf\\u00e9"));
        assert!(mentions_escapes("caf\u{e9}"));
        assert!(!mentions_escapes("plain"));
    }
}
