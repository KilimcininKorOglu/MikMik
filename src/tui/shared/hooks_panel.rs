//! How text of a configured hook is shown: its hidden characters are visible.

pub fn visible(text: &str) -> String {
    use regex::Regex;
    use std::sync::LazyLock;
    static HIDDEN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"[\p{Cc}\p{Cf}\p{Default_Ignorable_Code_Point}\x{2028}\x{2029}]").expect("hidden characters")
    });
    static EMOJI: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\p{Extended_Pictographic}|\p{Regional_Indicator}|^[#*0-9]\x{FE0F}?\x{20E3}$").expect("emoji")
    });
    static TAG_FLAG: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^\x{1F3F4}[\x{E0030}-\x{E0039}\x{E0061}-\x{E007A}]{1,6}\x{E007F}$").expect("tag flag")
    });
    if !HIDDEN.is_match(text) {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    for grapheme in bun_width::graphemes::graphemes(text) {
        let emoji = EMOJI.is_match(grapheme);
        let tag_flag = TAG_FLAG.is_match(grapheme);
        let mut kept_to = 0;
        for found in HIDDEN.find_iter(grapheme) {
            out.push_str(&grapheme[kept_to..found.start()]);
            kept_to = found.end();
            let hidden = found.as_str();
            let code = hidden.chars().next().map_or(0, u32::from);
            let part_of_emoji = emoji
                && (matches!(hidden, "\u{FE0F}" | "\u{FE0E}" | "\u{20E3}")
                    || hidden == "\u{200D}" && found.end() < grapheme.len()
                    || tag_flag && (0xE0020..=0xE007F).contains(&code));
            match code {
                _ if matches!(hidden, "\n" | "\t") || part_of_emoji => out.push_str(hidden),
                0x1B => out.push('\u{241B}'),
                0x00..=0x1F => out.extend(char::from_u32(0x2400 + code)),
                0x7F => out.push('\u{2421}'),
                _ => out.push_str(&format!("\\u{{{code:X}}}")),
            }
        }
        out.push_str(&grapheme[kept_to..]);
    }
    out
}

pub fn single_line(text: &str) -> String {
    visible(text).replace('\n', "\u{2424}").replace('\t', "\u{2409}")
}
