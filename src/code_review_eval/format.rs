use serde_json::Value;

pub(crate) use crate::plugin_eval::results::{js_number, js_round, to_fixed};

pub(crate) fn plural<'a>(count: f64, one: &'a str, many: &'a str) -> &'a str {
    if count == 1.0 { one } else { many }
}

pub(crate) fn words(count: usize, word: &str) -> String {
    if count == 1 { word.to_string() } else { format!("{word}s") }
}

pub(crate) fn money(value: f64) -> String {
    if value > 0.5 {
        format!("${}", to_fixed(js_round(value * 100.0) / 100.0, 2))
    } else {
        format!("${}", to_fixed(value, 2))
    }
}

pub(crate) fn ef(text: &str) -> String {
    crate::tui::hooks_panel::visible(text)
}

pub(crate) fn vc(text: &str) -> String {
    crate::tui::hooks_panel::single_line(text)
}

pub(crate) fn js_len(text: &str) -> usize {
    text.encode_utf16().count()
}

pub(crate) fn cut_units(text: &str, n: usize) -> String {
    if n == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut units = 0;
    for ch in text.chars() {
        let width = ch.len_utf16();
        if units + width > n {
            break;
        }
        units += width;
        out.push(ch);
    }
    out
}

pub(crate) fn clip(text: &str, n: usize) -> String {
    let total = js_len(text);
    if total <= n {
        return text.to_string();
    }
    let head = cut_units(text, n);
    format!("{head}\u{2026} [+{} chars]", total - js_len(&head))
}

pub(crate) fn before<'a>(text: &'a str, needle: &str) -> &'a str {
    text.find(needle).map_or(text, |at| &text[..at])
}

pub(crate) fn first_line(text: &str) -> &str {
    before(text, "\n")
}

pub(crate) fn count(text: &str, needle: &str) -> usize {
    if needle.is_empty() {
        return 0;
    }
    let mut n = 0;
    let mut from = 0;
    while let Some(at) = text[from..].find(needle) {
        n += 1;
        from += at + needle.chars().next().map_or(1, char::len_utf8);
    }
    n
}

pub(crate) fn regex_escape(text: &str) -> String {
    regex::escape(text)
}

pub(crate) fn row(label: &str, text: &str) -> String {
    format!("{} {text}", pad_end(label, 11))
}

pub(crate) fn pad_end(text: &str, width: usize) -> String {
    let len = js_len(text);
    if len >= width { text.to_string() } else { format!("{text}{}", " ".repeat(width - len)) }
}

pub(crate) fn tenth(value: f64) -> String {
    js_number(js_round(value * 10.0) / 10.0)
}

pub(crate) fn indented(prefix: &str, text: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    ef(text).split('\n').map(|line| format!("{prefix}{line}")).collect()
}

pub(crate) fn because(message: &str) -> String {
    format!("({})", vc(message))
}

pub(crate) fn json_pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_default()
}

pub(crate) fn json(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

pub(crate) fn canonical(value: &Value) -> String {
    let mut out = String::new();
    write_canonical(value, &mut out);
    out
}

fn write_canonical(value: &Value, out: &mut String) {
    match value {
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_canonical(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
            out.push('{');
            for (index, key) in keys.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&json(&Value::String((*key).clone())));
                out.push(':');
                write_canonical(&map[*key], out);
            }
            out.push('}');
        }
        other => out.push_str(&json(other)),
    }
}

pub(crate) fn sha256_hex(text: &str) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(text.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) fn num(value: f64) -> Value {
    if value.fract() == 0.0 && value.abs() < 9_007_199_254_740_992.0 {
        Value::from(value as i64)
    } else {
        serde_json::Number::from_f64(value).map_or(Value::Null, Value::Number)
    }
}

pub(crate) fn percent(value: f64) -> String {
    let rounded = js_round(value * 100.0);
    if rounded == 100.0 && value < 1.0 {
        return "99%".into();
    }
    if rounded == 0.0 && value > 0.0 {
        return "1%".into();
    }
    format!("{}%", js_number(rounded))
}

pub(crate) fn shell_quote(words: &[String]) -> String {
    words
        .iter()
        .map(|word| {
            if word.is_empty() {
                "''".to_string()
            } else if word.chars().all(|c| c.is_ascii_alphanumeric() || "_./:=@+,-".contains(c)) {
                word.clone()
            } else {
                format!("'{}'", word.replace('\'', "'\"'\"'"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) fn dedupe<T: PartialEq + Clone>(items: impl IntoIterator<Item = T>) -> Vec<T> {
    let mut out: Vec<T> = Vec::new();
    for item in items {
        if !out.contains(&item) {
            out.push(item);
        }
    }
    out
}

pub(crate) fn list_and(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [only] => only.clone(),
        [first, second] => format!("{first} and {second}"),
        [rest @ .., last] => format!("{}, and {last}", rest.join(", ")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn money_matches_zk() {
        assert_eq!(money(0.0), "$0.00");
        assert_eq!(money(0.125), "$0.13");
        assert_eq!(money(12.345), "$12.35");
        assert_eq!(money(100.0), "$100.00");
    }

    #[test]
    fn clip_counts_what_is_left() {
        assert_eq!(clip("abcdef", 4), "abcd\u{2026} [+2 chars]");
        assert_eq!(clip("abc", 4), "abc");
    }

    #[test]
    fn canonical_sorts_keys() {
        let value = serde_json::json!({"b": 1, "a": [true, {"d": null, "c": "x"}]});
        assert_eq!(canonical(&value), r#"{"a":[true,{"c":"x","d":null}],"b":1}"#);
    }

    #[test]
    fn percent_never_rounds_to_the_ends() {
        assert_eq!(percent(0.996), "99%");
        assert_eq!(percent(0.001), "1%");
        assert_eq!(percent(0.5), "50%");
        assert_eq!(percent(1.0), "100%");
    }
}
