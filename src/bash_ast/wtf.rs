use std::borrow::Cow;

const BASE: u32 = 0x10F800;

pub fn lone(unit: u16) -> char {
    char::from_u32(BASE + (unit as u32 - 0xD800)).expect("plane 16 scalar")
}

pub fn unit_of(c: char) -> Option<u16> {
    let v = c as u32;
    (BASE..=0x10FFFF).contains(&v).then(|| (v - BASE + 0xD800) as u16)
}

pub fn has_lone_surrogate(text: &str) -> bool {
    text.chars().any(|c| unit_of(c).is_some())
}

fn hex4(b: &[u8]) -> Option<u16> {
    if b.len() < 4 {
        return None;
    }
    let mut v: u16 = 0;
    for &d in &b[..4] {
        v = v << 4 | (d as char).to_digit(16)? as u16;
    }
    Some(v)
}

pub fn parse_json(text: &str) -> serde_json::Result<serde_json::Value> {
    if !text.contains("\\u") && !text.contains("\\U") {
        return serde_json::from_str(text);
    }
    let b = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    let mut copied = 0;
    while i < b.len() {
        if b[i] != b'\\' {
            i += 1;
            continue;
        }
        // An escape: `\\` skips the next byte; `\u` carries four hex digits.
        if b.get(i + 1) == Some(&b'u') {
            if let Some(unit) = hex4(&b[i + 2..]) {
                if (0xD800..=0xDBFF).contains(&unit) {
                    let low = (b.get(i + 6) == Some(&b'\\') && b.get(i + 7) == Some(&b'u')).then(|| hex4(&b[i + 8..])).flatten();
                    if low.is_some_and(|l| (0xDC00..=0xDFFF).contains(&l)) {
                        i += 12;
                        continue;
                    }
                    out.push_str(&text[copied..i]);
                    out.push(lone(unit));
                    i += 6;
                    copied = i;
                    continue;
                }
                if (0xDC00..=0xDFFF).contains(&unit) {
                    out.push_str(&text[copied..i]);
                    out.push(lone(unit));
                    i += 6;
                    copied = i;
                    continue;
                }
                i += 6;
                continue;
            }
        }
        i += 2;
    }
    out.push_str(&text[copied.min(text.len())..]);
    serde_json::from_str(&out)
}

pub fn escape_line(line: &str) -> Cow<'_, str> {
    // The scalars are F4 8F A0..BF xx in UTF-8.
    if !line.as_bytes().windows(2).any(|w| w == [0xF4, 0x8F]) || !has_lone_surrogate(line) {
        return Cow::Borrowed(line);
    }
    let mut out = String::with_capacity(line.len());
    for c in line.chars() {
        match unit_of(c) {
            Some(u) => out.push_str(&format!("\\u{u:04x}")),
            None => out.push(c),
        }
    }
    Cow::Owned(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lone_surrogate_escape_round_trips_and_a_pair_stays_a_pair() {
        let v = parse_json(r#"{"command":"echo \ud800 \ud83d\ude00 \udfff"}"#).unwrap();
        let s = v["command"].as_str().unwrap();
        assert!(has_lone_surrogate(s));
        assert!(s.contains('\u{1F600}'));
        let line = serde_json::to_string(&v).unwrap();
        assert_eq!(escape_line(&line), r#"{"command":"echo \ud800 😀 \udfff"}"#);
    }

    #[test]
    fn escaped_backslashes_before_u_are_not_escapes() {
        let v = parse_json(r#"{"c":"\\ud800"}"#).unwrap();
        assert_eq!(v["c"], "\\ud800");
    }
}
