//! Numbers and text as JavaScript prints and measures them.

use crate::agent_hooks::is_format_char;

pub fn js_round(value: f64) -> f64 {
    (value + 0.5).floor()
}

pub fn js_number(value: f64) -> String {
    if value.is_nan() {
        return "NaN".into();
    }
    if value.is_infinite() {
        return if value > 0.0 { "Infinity".into() } else { "-Infinity".into() };
    }
    if value == 0.0 {
        return "0".into();
    }
    if (1e-6..1e21).contains(&value.abs()) {
        return format!("{value}");
    }
    let formatted = format!("{value:e}");
    match formatted.split_once('e') {
        Some((mantissa, exponent)) if !exponent.starts_with('-') => format!("{mantissa}e+{exponent}"),
        _ => formatted,
    }
}

pub fn to_fixed(value: f64, digits: usize) -> String {
    if !value.is_finite() || value.abs() >= 1e21 {
        return js_number(value);
    }
    // `x < 0` keeps the sign even when the digits round to zero; `-0` is
    // not below zero.
    if value < 0.0 {
        return format!("-{}", to_fixed(-value, digits));
    }
    // Every finite double has a terminating decimal expansion of at most
    // 1074 fraction digits; print it whole, then round by its next digit.
    // Rust prints `-0.0` with its sign; `abs` drops it, as JS does.
    let exact = format!("{:.1100}", value.abs());
    let (int_part, frac_part) = exact.split_once('.').unwrap_or((&exact, ""));
    let mut digits_out: Vec<u8> = int_part.bytes().chain(frac_part.bytes().take(digits)).collect();
    let round_up = frac_part.as_bytes().get(digits).is_some_and(|digit| *digit >= b'5');
    if round_up {
        let mut at = digits_out.len();
        loop {
            if at == 0 {
                digits_out.insert(0, b'1');
                break;
            }
            at -= 1;
            if digits_out[at] == b'9' {
                digits_out[at] = b'0';
            } else {
                digits_out[at] += 1;
                break;
            }
        }
    }
    let text = String::from_utf8(digits_out).unwrap_or_default();
    if digits == 0 {
        return text;
    }
    let split = text.len() - digits;
    format!("{}.{}", &text[..split], &text[split..])
}

pub fn format_bytes(bytes: u64) -> String {
    let kib = bytes as f64 / 1024.0;
    if kib < 1.0 {
        return format!("{bytes} bytes");
    }
    let fixed = |value: f64| to_fixed(value, 1);
    let trim = |text: String| text.strip_suffix(".0").map(str::to_string).unwrap_or(text);
    if fixed(kib).parse::<f64>().unwrap_or(f64::MAX) < 1024.0 {
        return format!("{}KB", trim(fixed(kib)));
    }
    let mib = kib / 1024.0;
    if fixed(mib).parse::<f64>().unwrap_or(f64::MAX) < 1024.0 {
        return format!("{}MB", trim(fixed(mib)));
    }
    format!("{}GB", trim(fixed(mib / 1024.0)))
}

pub fn js_len(text: &str) -> usize {
    text.encode_utf16().count()
}

pub fn cut_units(text: &str, n: usize) -> String {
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

pub fn before<'a>(text: &'a str, needle: &str) -> &'a str {
    text.find(needle).map_or(text, |at| &text[..at])
}

pub fn escape_invisible(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if escaped_char(c) {
            let mut units = [0u16; 2];
            for unit in c.encode_utf16(&mut units) {
                out.push_str(&format!("\\u{:04x}", unit));
            }
        } else {
            out.push(c);
        }
    }
    out
}

const DEFAULT_IGNORABLE: [(u32, u32); 20] = [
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

fn escaped_char(c: char) -> bool {
    let code = c as u32;
    (0x7f..=0x9f).contains(&code)
        || matches!(code, 0x2028 | 0x2029)
        || is_format_char(c)
        || (0x600..=0x605).contains(&code)
        || matches!(code, 0x6dd | 0x70f | 0x890 | 0x891 | 0x8e2 | 0x110bd | 0x110cd)
        || DEFAULT_IGNORABLE.iter().any(|(low, high)| (*low..=*high).contains(&code))
}
