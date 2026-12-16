//! Compact JSON for a `serde_json::Value`: the bytes `serde_json::to_vec`
//! writes (maps keep their insertion order under `preserve_order`), with
//! strings scanned eight bytes at a time for the few bytes JSON escapes. Also
//! the length of those bytes, in bytes and UTF-16 units, without writing them.

use serde_json::Value;

const HEX: &[u8; 16] = b"0123456789abcdef";

/// How serde_json writes each byte of a string: 0 as is, `u` as `\u00XX`,
/// any other letter after a backslash.
static ESCAPE: [u8; 256] = {
    let mut table = [0u8; 256];
    let mut byte = 0;
    while byte < 0x20 {
        table[byte] = b'u';
        byte += 1;
    }
    table[0x08] = b'b';
    table[0x09] = b't';
    table[0x0a] = b'n';
    table[0x0c] = b'f';
    table[0x0d] = b'r';
    table[b'"' as usize] = b'"';
    table[b'\\' as usize] = b'\\';
    table
};

const LO: u64 = 0x0101_0101_0101_0101;
const HI: u64 = 0x8080_8080_8080_8080;

/// The high bit of each byte of `word` (read little-endian) that may need an
/// escape. The lowest marked byte is always exact: a false mark can only sit
/// above a true one, where a borrow from it carried.
#[inline]
fn marks(word: u64) -> u64 {
    let control = word.wrapping_sub(LO * 0x20) & !word;
    let quote = word ^ (LO * u64::from(b'"'));
    let backslash = word ^ (LO * u64::from(b'\\'));
    (control | (quote.wrapping_sub(LO) & !quote) | (backslash.wrapping_sub(LO) & !backslash)) & HI
}

#[inline]
fn word_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().expect("eight bytes"))
}

/// The index of the first byte at or after `at` that JSON escapes.
#[inline]
fn next_escape(bytes: &[u8], mut at: usize) -> Option<usize> {
    while at + 8 <= bytes.len() {
        let found = marks(word_at(bytes, at));
        if found != 0 {
            return Some(at + (found.trailing_zeros() / 8) as usize);
        }
        at += 8;
    }
    bytes[at..].iter().position(|byte| ESCAPE[usize::from(*byte)] != 0).map(|found| at + found)
}

/// `text` as a JSON string, quotes included.
pub(crate) fn write_str(out: &mut Vec<u8>, text: &str) {
    let bytes = text.as_bytes();
    out.reserve(bytes.len() + 2);
    out.push(b'"');
    let mut start = 0;
    while let Some(at) = next_escape(bytes, start) {
        out.extend_from_slice(&bytes[start..at]);
        let byte = bytes[at];
        match ESCAPE[usize::from(byte)] {
            b'u' => out.extend_from_slice(&[b'\\', b'u', b'0', b'0', HEX[usize::from(byte >> 4)], HEX[usize::from(byte & 0xF)]]),
            letter => out.extend_from_slice(&[b'\\', letter]),
        }
        start = at + 1;
    }
    out.extend_from_slice(&bytes[start..]);
    out.push(b'"');
}

/// `value` as compact JSON, appended to `out`.
pub(crate) fn write_value(out: &mut Vec<u8>, value: &Value) {
    match value {
        Value::Null => out.extend_from_slice(b"null"),
        Value::Bool(true) => out.extend_from_slice(b"true"),
        Value::Bool(false) => out.extend_from_slice(b"false"),
        Value::Number(number) => {
            let _ = serde_json::to_writer(&mut *out, number);
        }
        Value::String(text) => write_str(out, text),
        Value::Array(items) => {
            out.push(b'[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(b',');
                }
                write_value(out, item);
            }
            out.push(b']');
        }
        Value::Object(fields) => {
            out.push(b'{');
            for (index, (key, item)) in fields.iter().enumerate() {
                if index > 0 {
                    out.push(b',');
                }
                write_str(out, key);
                out.push(b':');
                write_value(out, item);
            }
            out.push(b'}');
        }
    }
}

/// `serde_json::to_vec(value)`.
pub(crate) fn to_vec(value: &Value) -> Vec<u8> {
    let mut out = Vec::with_capacity(128);
    write_value(&mut out, value);
    out
}

/// The length of a value's compact JSON: bytes, and UTF-16 units of the text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct JsonLen {
    pub bytes: usize,
    pub units: usize,
}

impl JsonLen {
    fn add(&mut self, other: JsonLen) {
        self.bytes += other.bytes;
        self.units += other.units;
    }

    fn ascii(&mut self, count: usize) {
        self.bytes += count;
        self.units += count;
    }
}

fn utf16_units(bytes: &[u8]) -> usize {
    if bytes.is_ascii() {
        return bytes.len();
    }
    // Every character starts with a non-continuation byte; a four-byte one
    // takes two UTF-16 units.
    bytes.iter().map(|byte| usize::from(byte & 0xC0 != 0x80) + usize::from(*byte >= 0xF0)).sum()
}

/// The length of `text` written as a JSON string, quotes included.
pub(crate) fn str_len(text: &str) -> JsonLen {
    let bytes = text.as_bytes();
    // Each escape stands for one ASCII byte and writes 2 or 6.
    let mut extra = 0;
    let mut at = 0;
    while at + 8 <= bytes.len() {
        if marks(word_at(bytes, at)) != 0 {
            extra += bytes[at..at + 8].iter().map(|byte| escape_extra(*byte)).sum::<usize>();
        }
        at += 8;
    }
    extra += bytes[at..].iter().map(|byte| escape_extra(*byte)).sum::<usize>();
    JsonLen { bytes: bytes.len() + 2 + extra, units: utf16_units(bytes) + 2 + extra }
}

#[inline]
fn escape_extra(byte: u8) -> usize {
    match ESCAPE[usize::from(byte)] {
        0 => 0,
        b'u' => 5,
        _ => 1,
    }
}

/// The length of `serde_json::to_vec(value)`, without writing it.
pub(crate) fn json_len(value: &Value) -> JsonLen {
    let mut length = JsonLen::default();
    match value {
        Value::Null => length.ascii(4),
        Value::Bool(true) => length.ascii(4),
        Value::Bool(false) => length.ascii(5),
        Value::Number(number) => length.ascii(serde_json::to_vec(number).map_or(0, |text| text.len())),
        Value::String(text) => length = str_len(text),
        Value::Array(items) => {
            length.ascii(2 + items.len().saturating_sub(1));
            for item in items {
                length.add(json_len(item));
            }
        }
        Value::Object(fields) => {
            length.ascii(2 + fields.len().saturating_sub(1) + fields.len());
            for (key, item) in fields {
                length.add(str_len(key));
                length.add(json_len(item));
            }
        }
    }
    length
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A small deterministic generator (xorshift) so the cases are the same
    /// on every run.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }

        fn text(&mut self) -> String {
            const PIECES: [&str; 22] = [
                "a", "Z", " ", "\"", "\\", "/", "\n", "\t", "\r", "\u{8}", "\u{c}", "\u{0}", "\u{1f}", "\u{7f}", "\u{e9}", "\u{2028}",
                "\u{1F600}", "\u{FFFD}", "<system-reminder>", "     1\tfn main() {}\n", "x-anthropic-billing-header: ", "\u{10FFFF}",
            ];
            let len = self.below(40);
            (0..len).map(|_| PIECES[self.below(PIECES.len() as u64) as usize]).collect()
        }

        fn value(&mut self, depth: u32) -> Value {
            match self.below(if depth > 4 { 5 } else { 8 }) {
                0 => Value::Null,
                1 => Value::Bool(self.below(2) == 0),
                2 => match self.below(5) {
                    0 => json!(self.next()),
                    1 => json!(-(self.below(1 << 40) as i64)),
                    2 => json!((self.next() as f64) / 7.0),
                    3 => json!(-1.5e-300),
                    _ => json!(u64::MAX),
                },
                3 | 4 => Value::String(self.text()),
                5 | 6 => Value::Object((0..self.below(6)).map(|_| (self.text(), self.value(depth + 1))).collect()),
                _ => Value::Array((0..self.below(6)).map(|_| self.value(depth + 1)).collect()),
            }
        }
    }

    #[test]
    fn the_bytes_and_their_length_are_serde_jsons() {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let mut values = vec![
            json!(""),
            json!("\u{0}\u{1}\u{2}\u{3}\u{4}\u{5}\u{6}\u{7}\u{8}\u{9}\u{a}\u{b}\u{c}\u{d}\u{e}\u{f}\u{10}\u{11}\u{12}\u{13}\u{14}\u{15}\u{16}\u{17}\u{18}\u{19}\u{1a}\u{1b}\u{1c}\u{1d}\u{1e}\u{1f} !\"#\\\u{7f}"),
            json!({"model": "m", "max_tokens": 32000, "messages": [{"role": "user", "content": [{"type": "text", "text": "hi\n"}]}], "metadata": {"user_id": "{\"a\":1}"}}),
            json!([1.0, 0.1, 1e300, -0.0, 12345678901234567890u64, -9223372036854775808i64]),
        ];
        // Every byte value at every offset of a word.
        for byte in 0u8..0x80 {
            for offset in 0..9 {
                let mut text = "a".repeat(offset);
                text.push(char::from(byte));
                text.push_str("bcdefghijk");
                values.push(Value::String(text));
            }
        }
        values.extend((0..3000).map(|_| rng.value(0)));
        for value in &values {
            let expected = serde_json::to_vec(value).unwrap();
            assert_eq!(to_vec(value), expected, "{value}");
            let text = String::from_utf8(expected).unwrap();
            assert_eq!(json_len(value), JsonLen { bytes: text.len(), units: text.encode_utf16().count() }, "{value}");
        }
    }
}
