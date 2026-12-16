use regex::Regex;
use std::sync::LazyLock;

const IGNORABLE: &str = "\\x{ad}\\x{34f}\\x{61c}\\x{115f}-\\x{1160}\\x{17b4}-\\x{17b5}\\x{180b}-\\x{180f}\\x{200b}-\\x{200f}\\x{202a}-\\x{202e}\\x{2060}-\\x{206f}\\x{3164}\\x{fe00}-\\x{fe0f}\\x{feff}\\x{ffa0}\\x{fff0}-\\x{fffb}\\x{1107f}\\x{13430}-\\x{1343f}\\x{16fe4}\\x{1bca0}-\\x{1bca3}\\x{1d173}-\\x{1d17a}\\x{e0000}-\\x{e0fff}";

static HIDDEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        "[\\p{{Cc}}\\p{{Cf}}\\p{{Zl}}\\p{{Zp}}{IGNORABLE}\\x{{2800}}]|[^\\P{{Zs}} ]"
    ))
    .expect("hidden characters")
});

pub fn holds_hidden(text: &str) -> bool {
    HIDDEN.is_match(text)
}

pub fn text_or_notice(text: &str, what: &str) -> String {
    if text.split('\n').any(|line| holds_hidden(line.strip_suffix('\r').unwrap_or(line))) {
        format!("{what} is not shown here because it holds hidden or control characters")
    } else {
        text.to_string()
    }
}

/// The text with each hidden or control character replaced by U+FFFD.
pub fn sanitized(text: &str) -> std::borrow::Cow<'_, str> {
    HIDDEN.replace_all(text, "\u{fffd}")
}

pub fn path_or_notice(path: &str) -> String {
    if holds_hidden(path) {
        "a path not shown here because it holds hidden or control characters".to_string()
    } else {
        path.to_string()
    }
}

pub fn escape_controls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        let code = ch as u32;
        if code <= 0x1f || (0x7f..=0x9f).contains(&code) || code == 0x2028 || code == 0x2029 {
            out.push_str(&format!("&#{code};"));
        } else {
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_and_control_characters_are_noticed() {
        assert!(holds_hidden("a\u{200b}b"));
        assert!(holds_hidden("a\u{7}b"));
        assert!(holds_hidden("a\u{a0}b"));
        assert!(holds_hidden("a\u{2800}b"));
        assert!(holds_hidden("tag\u{e0041}"));
        assert!(!holds_hidden("plain path/with spaces.txt"));
        assert!(!holds_hidden("caf\u{e9} \u{1F600}"));
    }

    #[test]
    fn a_hidden_path_is_replaced_by_a_sentence() {
        assert_eq!(path_or_notice("/tmp/a\u{202e}b"), "a path not shown here because it holds hidden or control characters");
        assert_eq!(path_or_notice("/tmp/ok"), "/tmp/ok");
        assert_eq!(
            text_or_notice("ok\nbad\u{7}", "git's error"),
            "git's error is not shown here because it holds hidden or control characters"
        );
    }

    #[test]
    fn control_characters_are_escaped() {
        assert_eq!(escape_controls("a\nb\u{7f}\u{2028}"), "a&#10;b&#127;&#8232;");
    }
}
