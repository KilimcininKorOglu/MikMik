use regex::{Captures, Regex};
use serde_json::{Map, Value};
use std::sync::LazyLock;

static ESCAPE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\\u([dD][89aAbB][0-9a-fA-F]{2})\\u([dD][c-fC-F][0-9a-fA-F]{2})|\\u([0-9a-fA-F]{4})")
        .expect("escape pattern")
});

static DRIVE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:^|[^A-Za-z])[A-Za-z]:[\\/]").expect("drive pattern"));

fn holds_unc_path(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut start = 0;
    while let Some(found) = text[start..].find("\\\\") {
        let at = start + found;
        start = at + 1;
        let prefix_ok = at == 0 || {
            let before = text[..at].chars().next_back().unwrap_or(' ');
            before.is_whitespace() || matches!(before, '"' | '\'' | '=')
        };
        if !prefix_ok {
            continue;
        }
        let mut cursor = at + 2;
        let host_start = cursor;
        while cursor < bytes.len() {
            let ch = text[cursor..].chars().next().unwrap_or(' ');
            if ch.is_whitespace() || ch == '\\' || ch == '/' {
                break;
            }
            cursor += ch.len_utf8();
        }
        if cursor == host_start || cursor >= bytes.len() || !matches!(bytes[cursor], b'\\' | b'/') {
            continue;
        }
        if bytes.get(cursor + 1) != Some(&b'\\') {
            return true;
        }
    }
    false
}

pub fn repair_string(text: &str, javascript_source: bool) -> Option<String> {
    if !text.contains("\\u") {
        return None;
    }
    let pattern = &*ESCAPE;
    if !pattern.is_match(text) {
        return None;
    }
    if DRIVE.is_match(text) || holds_unc_path(text) {
        return None;
    }
    let bytes = text.as_bytes();
    let repaired = pattern.replace_all(text, |caps: &Captures| {
        let whole = caps.get(0).expect("match");
        let at = whole.start();
        let mut back = at;
        while back > 0 && bytes[back - 1] == b'\\' {
            back -= 1;
        }
        if (at - back) & 1 == 1 {
            return whole.as_str().to_string();
        }
        if let (Some(high), Some(low)) = (caps.get(1), caps.get(2)) {
            let high = u32::from_str_radix(high.as_str(), 16).unwrap_or(0);
            let low = u32::from_str_radix(low.as_str(), 16).unwrap_or(0);
            let combined = 0x10000 + ((high - 0xD800) << 10) + (low - 0xDC00);
            return char::from_u32(combined).map_or_else(|| whole.as_str().to_string(), String::from);
        }
        let unit = u32::from_str_radix(caps.get(3).map_or("", |m| m.as_str()), 16).unwrap_or(0);
        if (0xD800..=0xDFFF).contains(&unit) {
            return whole.as_str().to_string();
        }
        if unit <= 31 || (127..=159).contains(&unit) {
            return whole.as_str().to_string();
        }
        if javascript_source && (unit < 128 || unit == 0x2028 || unit == 0x2029) {
            return whole.as_str().to_string();
        }
        char::from_u32(unit).map_or_else(|| whole.as_str().to_string(), String::from)
    });
    (repaired != text).then(|| repaired.into_owned())
}

pub fn repair_value(value: &Value, javascript_source: bool) -> Option<Value> {
    match value {
        Value::String(text) => repair_string(text, javascript_source).map(Value::String),
        Value::Array(items) => {
            let repaired: Vec<Option<Value>> = items.iter().map(|item| repair_value(item, javascript_source)).collect();
            repaired.iter().any(Option::is_some).then(|| {
                Value::Array(
                    items
                        .iter()
                        .zip(repaired)
                        .map(|(item, fixed)| fixed.unwrap_or_else(|| item.clone()))
                        .collect(),
                )
            })
        }
        Value::Object(map) => {
            let mut changed = map.contains_key("__proto__");
            let mut out = Map::new();
            for (key, item) in map {
                if key == "__proto__" {
                    continue;
                }
                match repair_value(item, javascript_source) {
                    Some(fixed) => {
                        changed = true;
                        out.insert(key.clone(), fixed);
                    }
                    None => {
                        out.insert(key.clone(), item.clone());
                    }
                }
            }
            changed.then(|| Value::Object(out))
        }
        _ => None,
    }
}

pub fn repair_tool_input(name: &str, input: &Value) -> Option<Value> {
    if name.starts_with("mcp__") {
        return None;
    }
    let javascript = matches!(name, "REPL" | "Eval");
    let mut repaired = repair_value(input, false);
    if let (Some(Value::Object(out)), Value::Object(original)) = (repaired.as_mut(), input) {
        if name == "Workflow" {
            if let Some(script) = original.get("script").filter(|value| value.is_string()) {
                out.insert("script".into(), script.clone());
            }
        }
        if javascript {
            if let Some(Value::String(code)) = original.get("code") {
                let code = repair_string(code, true).unwrap_or_else(|| code.clone());
                out.insert("code".into(), Value::String(code));
            }
        }
    } else if javascript {
        if let Value::Object(original) = input {
            if let Some(Value::String(code)) = original.get("code") {
                if let Some(code) = repair_string(code, true) {
                    let mut out = original.clone();
                    out.insert("code".into(), Value::String(code));
                    repaired = Some(Value::Object(out));
                }
            }
        }
    }
    repaired.filter(|fixed| fixed != input)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn decodes_a_plain_escape_and_a_surrogate_pair() {
        assert_eq!(repair_string("caf\\u00e9", false).as_deref(), Some("caf\u{e9}"));
        assert_eq!(repair_string("\\ud83d\\ude00", false).as_deref(), Some("\u{1F600}"));
    }

    #[test]
    fn leaves_escaped_backslashes_controls_paths_and_surrogates() {
        assert_eq!(repair_string("caf\\\\u00e9", false), None);
        assert_eq!(repair_string("a\\u0009b", false), None);
        assert_eq!(repair_string("C:\\Users\\u00e9", false), None);
        assert_eq!(repair_string("\\\\host\\share \\u00e9", false), None);
        assert_eq!(repair_string("\\ud83d alone", false), None);
        assert_eq!(repair_string("plain", false), None);
    }

    #[test]
    fn javascript_source_keeps_ascii_escapes() {
        assert_eq!(repair_string("\\u0041\\u00e9", true).as_deref(), Some("\\u0041\u{e9}"));
        assert_eq!(repair_string("\\u0041\\u00e9", false).as_deref(), Some("A\u{e9}"));
    }

    #[test]
    fn repairs_nested_strings_but_not_keys_and_skips_mcp_tools() {
        let input = json!({"a": ["\\u00e9", 1], "k\\u00e9": "x", "__proto__": {"x": 1}});
        let fixed = repair_tool_input("Write", &input).unwrap();
        assert_eq!(fixed, json!({"a": ["\u{e9}", 1], "k\\u00e9": "x"}));
        assert!(repair_tool_input("mcp__srv__tool", &json!({"a": "\\u00e9"})).is_none());
        let script = json!({"script": "\\u00e9", "other": "\\u00e9"});
        assert_eq!(repair_tool_input("Workflow", &script).unwrap(), json!({"script": "\\u00e9", "other": "\u{e9}"}));
    }
}
