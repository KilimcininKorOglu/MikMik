use serde_json::{Map, Value};

pub(crate) fn units(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

pub(crate) fn cut(text: &str, limit: usize) -> &str {
    let mut used = 0;
    for (index, ch) in text.char_indices() {
        used += ch.len_utf16();
        if used > limit {
            return &text[..index];
        }
    }
    text
}

pub(crate) fn tail(text: &str, limit: usize) -> &str {
    let mut used = 0;
    for (index, ch) in text.char_indices().rev() {
        used += ch.len_utf16();
        if used > limit {
            return &text[index + ch.len_utf8()..];
        }
    }
    text
}

pub(crate) fn number(value: f64) -> String {
    if value.is_nan() {
        return "NaN".into();
    }
    if value.is_infinite() {
        return if value > 0.0 { "Infinity".into() } else { "-Infinity".into() };
    }
    if value == 0.0 {
        return "0".into();
    }
    let sign = if value < 0.0 { "-" } else { "" };
    let exp_form = format!("{:e}", value.abs());
    let (mantissa, exponent) = exp_form.split_once('e').unwrap_or((&exp_form, "0"));
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let exponent: i64 = exponent.parse().unwrap_or(0);
    let k = digits.len() as i64;
    let n = exponent + 1;
    let body = if k <= n && n <= 21 {
        format!("{digits}{}", "0".repeat((n - k) as usize))
    } else if 0 < n && n <= 21 {
        format!("{}.{}", &digits[..n as usize], &digits[n as usize..])
    } else if -6 < n && n <= 0 {
        format!("0.{}{digits}", "0".repeat((-n) as usize))
    } else {
        let rest = if k > 1 { format!(".{}", &digits[1..]) } else { String::new() };
        let e = n - 1;
        format!("{}{rest}e{}{}", &digits[..1], if e >= 0 { "+" } else { "-" }, e.abs())
    };
    format!("{sign}{body}")
}

fn json_number(number: &serde_json::Number) -> String {
    const SAFE: u64 = 1 << 53;
    if let Some(value) = number.as_u64().filter(|value| *value < SAFE) {
        return value.to_string();
    }
    if let Some(value) = number.as_i64().filter(|value| value.unsigned_abs() < SAFE) {
        return value.to_string();
    }
    let value = number.as_f64().unwrap_or(f64::NAN);
    if value.is_finite() { self::number(value) } else { "null".into() }
}

fn index_key(key: &str) -> Option<u32> {
    if key.is_empty() || key.len() > 10 || (key.len() > 1 && key.starts_with('0')) || !key.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    key.parse::<u64>().ok().filter(|value| *value < u32::MAX as u64).map(|value| value as u32)
}

fn js_keys(map: &Map<String, Value>, sorted: bool) -> Vec<&String> {
    let mut indexes: Vec<(u32, &String)> = Vec::new();
    let mut names: Vec<&String> = Vec::new();
    for key in map.keys() {
        match index_key(key) {
            Some(index) => indexes.push((index, key)),
            None => names.push(key),
        }
    }
    indexes.sort_by_key(|(index, _)| *index);
    if sorted {
        names.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    }
    indexes.into_iter().map(|(_, key)| key).chain(names).collect()
}

fn write_string(out: &mut String, text: &str) {
    out.push_str(&serde_json::to_string(text).unwrap_or_default());
}

fn write(out: &mut String, value: &Value, sorted: bool, indent: Option<usize>, depth: usize) {
    let newline = |out: &mut String, depth: usize| {
        if let Some(width) = indent {
            out.push('\n');
            out.push_str(&" ".repeat(width * depth));
        }
    };
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(flag) => out.push_str(if *flag { "true" } else { "false" }),
        Value::Number(number) => out.push_str(&json_number(number)),
        Value::String(text) => write_string(out, text),
        Value::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                newline(out, depth + 1);
                write(out, item, sorted, indent, depth + 1);
            }
            newline(out, depth);
            out.push(']');
        }
        Value::Object(map) => {
            if map.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push('{');
            for (index, key) in js_keys(map, sorted).into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                newline(out, depth + 1);
                write_string(out, key);
                out.push(':');
                if indent.is_some() {
                    out.push(' ');
                }
                write(out, &map[key.as_str()], sorted, indent, depth + 1);
            }
            newline(out, depth);
            out.push('}');
        }
    }
}

pub(crate) fn stringify(value: &Value) -> String {
    let mut out = String::new();
    write(&mut out, value, false, None, 0);
    out
}

pub(crate) fn stringify_pretty(value: &Value) -> String {
    let mut out = String::new();
    write(&mut out, value, false, Some(2), 0);
    out
}

const CANONICAL_DEPTH: usize = 64;

fn depth_ok(value: &Value, depth: usize) -> bool {
    if depth > CANONICAL_DEPTH {
        return false;
    }
    match value {
        Value::Array(items) => items.iter().all(|item| depth_ok(item, depth + 1)),
        Value::Object(map) => map.values().all(|item| depth_ok(item, depth + 1)),
        _ => true,
    }
}

pub(crate) fn canonical(value: &Value) -> Result<String, String> {
    if !depth_ok(value, 0) {
        return Err("value nested too deep to canonicalize".into());
    }
    let mut out = String::new();
    write(&mut out, value, true, None, 0);
    Ok(out)
}

pub(crate) fn string_of(value: &Value) -> String {
    match value {
        Value::Null => "null".into(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => json_number(number),
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .map(|item| if item.is_null() { String::new() } else { string_of(item) })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".into(),
    }
}

pub(crate) fn zod_type(value: Option<&Value>) -> &'static str {
    match value {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    }
}

pub(crate) fn lookup<'a>(root: &'a Value, path: &str) -> Option<&'a Value> {
    let mut cursor = root;
    for step in path.split('.') {
        cursor = match cursor {
            Value::Array(items) => {
                if step.is_empty() || !step.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                items.get(step.parse::<usize>().ok()?)?
            }
            Value::Object(map) => map.get(step)?,
            _ => return None,
        };
    }
    Some(cursor)
}

pub(crate) fn is_js_space(ch: char) -> bool {
    matches!(ch, '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
}

pub(crate) fn trim(text: &str) -> &str {
    text.trim_matches(is_js_space)
}

pub(crate) fn sha256_hex(bytes: impl AsRef<[u8]>) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes.as_ref()).iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) use crate::util::plural;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn numbers_print_as_javascript_does() {
        assert_eq!(number(1.0), "1");
        assert_eq!(number(1.5), "1.5");
        assert_eq!(number(1e21), "1e+21");
        assert_eq!(number(1e-7), "1e-7");
        assert_eq!(number(0.000001), "0.000001");
        assert_eq!(number(-123456789012345680000.0), "-123456789012345680000");
        assert_eq!(stringify(&json!({"a": 1.0, "b": [2.50, null]})), r#"{"a":1,"b":[2.5,null]}"#);
    }

    #[test]
    fn canonical_sorts_keys_but_lists_indexes_first() {
        let value: Value = serde_json::from_str(r#"{"b":1,"a":{"z":true,"y":null},"10":0,"2":0}"#).unwrap();
        assert_eq!(canonical(&value).unwrap(), r#"{"2":0,"10":0,"a":{"y":null,"z":true},"b":1}"#);
        assert_eq!(stringify(&value), r#"{"2":0,"10":0,"b":1,"a":{"z":true,"y":null}}"#);
        let mut deep = json!(1);
        for _ in 0..66 {
            deep = json!([deep]);
        }
        assert_eq!(canonical(&deep).unwrap_err(), "value nested too deep to canonicalize");
    }

    #[test]
    fn cuts_count_utf16_units() {
        assert_eq!(cut("ab😀c", 3), "ab");
        assert_eq!(cut("ab😀c", 4), "ab😀");
        assert_eq!(tail("a😀bc", 3), "bc");
        assert_eq!(units("😀"), 2);
        assert_eq!(string_of(&json!([1, null, "x"])), "1,,x");
    }
}
