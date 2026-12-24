#[path = "env_registry/internal.rs"]
mod internal;
#[path = "env_registry/table.rs"]
mod table;

use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IntSpec {
    pub min: Option<i64>,
    pub max: Option<i64>,
    pub digits_only: bool,
    pub whole_value: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Str,
    RawStr,
    Bool,
    TriBool,
    TriBoolOr(&'static str),
    Int(IntSpec),
    Enum(&'static [&'static str]),
    Names(Option<usize>),
}

#[derive(Clone, Copy, Debug)]
pub struct Entry {
    pub name: &'static str,
    pub kind: Kind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GbMode {
    Tri,
    On,
    Off,
    Enum,
}

#[derive(Clone, Copy, Debug)]
pub struct GbOverride {
    pub gate: &'static str,
    pub env: &'static str,
    pub mode: GbMode,
    pub offset: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Parsed {
    Unset,
    Bool(bool),
    Int(i64),
    Str(String),
    List(Vec<String>),
}

pub fn entries() -> &'static [Entry] {
    table::ENTRIES
}

pub fn lookup(name: &str) -> Option<&'static Entry> {
    table::ENTRIES
        .binary_search_by(|entry| entry.name.cmp(name))
        .ok()
        .map(|index| &table::ENTRIES[index])
}

pub fn is_registered(name: &str) -> bool {
    lookup(name).is_some()
}

fn is_js_space(c: char) -> bool {
    (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}'
}

pub fn js_trim(text: &str) -> &str {
    text.trim_matches(is_js_space)
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

pub fn parse_bool(value: Option<&str>) -> bool {
    match value {
        None | Some("") => false,
        Some(text) => matches!(js_trim(&text.to_lowercase()), "1" | "true" | "yes" | "on"),
    }
}

fn is_false_word(value: Option<&str>) -> bool {
    match value {
        None => false,
        Some(text) => matches!(js_trim(&text.to_lowercase()), "0" | "false" | "no" | "off"),
    }
}

pub fn defined_falsy(value: Option<&str>) -> bool {
    matches!(value.map(|v| v.trim().to_lowercase()).as_deref(), Some("0" | "false" | "no" | "off"))
}

pub fn parse_tri(value: Option<&str>) -> Option<bool> {
    if parse_bool(value) {
        Some(true)
    } else if is_false_word(value) {
        Some(false)
    } else {
        None
    }
}

pub fn parse_tri_or(value: Option<&str>, word: &str) -> Option<Result<bool, ()>> {
    if value.is_some_and(|text| js_trim(text).to_lowercase() == word) {
        return Some(Err(()));
    }
    parse_tri(value).map(Ok)
}

pub fn parse_str(value: Option<&str>) -> Option<String> {
    let trimmed = js_trim(value?);
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

pub fn parse_enum(value: Option<&str>, values: &[&'static str]) -> Option<&'static str> {
    let trimmed = js_trim(value?);
    values.iter().copied().find(|candidate| *candidate == trimmed)
}

pub fn parse_names(value: Option<&str>, limit: Option<usize>) -> Option<Vec<String>> {
    let mut names: Vec<String> = Vec::new();
    for part in value?.split(',') {
        let name = js_trim(part);
        if !name.is_empty() && !names.iter().any(|seen| seen == name) {
            names.push(name.to_string());
        }
        if Some(names.len()) == limit {
            break;
        }
    }
    (!names.is_empty()).then_some(names)
}

fn is_signed_digits(text: &str) -> bool {
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
}

fn is_sci_notation(text: &str) -> bool {
    let rest = text.strip_prefix(['+', '-']).unwrap_or(text);
    let Some(exp_at) = rest.find(['e', 'E']) else {
        return false;
    };
    let (mantissa, exponent) = (&rest[..exp_at], &rest[exp_at + 1..]);
    let exponent = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
    if exponent.is_empty() || !exponent.bytes().all(|byte| byte.is_ascii_digit()) {
        return false;
    }
    match mantissa.split_once('.') {
        Some((whole, fraction)) => {
            let digits = |part: &str| part.bytes().all(|byte| byte.is_ascii_digit());
            digits(whole) && digits(fraction) && !(whole.is_empty() && fraction.is_empty())
        }
        None => !mantissa.is_empty() && mantissa.bytes().all(|byte| byte.is_ascii_digit()),
    }
}

fn is_group_separator(c: char) -> bool {
    matches!(c, '_' | ',' | '\u{a0}' | '\u{202f}' | ' ')
}

fn is_grouped_integer(text: &str) -> bool {
    let rest = text.strip_prefix(['+', '-']).unwrap_or(text);
    let mut chars = rest.chars().peekable();
    let mut lead = 0;
    while lead < 3 && chars.peek().is_some_and(char::is_ascii_digit) {
        chars.next();
        lead += 1;
    }
    if lead == 0 {
        return false;
    }
    let Some(separator) = chars.next().filter(|c| is_group_separator(*c)) else {
        return false;
    };
    let mut groups = 0;
    loop {
        for _ in 0..3 {
            if !chars.next().is_some_and(|c| c.is_ascii_digit()) {
                return false;
            }
        }
        groups += 1;
        match chars.next() {
            None => return groups >= 1,
            Some(c) if c == separator => continue,
            Some(_) => return false,
        }
    }
}

fn parse_int_prefix(text: &str) -> f64 {
    let text = text.trim_start_matches(is_js_space);
    let (negative, rest) = match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    let end = rest.bytes().take_while(u8::is_ascii_digit).count();
    if end == 0 {
        return f64::NAN;
    }
    let value: f64 = rest[..end].parse().unwrap_or(f64::NAN);
    if negative { -value } else { value }
}

fn parse_special_int(text: &str) -> Option<f64> {
    if utf16_len(text) > 32 {
        return None;
    }
    if let Some(mantissa) = text.strip_suffix(['k', 'K']) {
        let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, "0"));
        if !whole.is_empty() && !fraction.is_empty()
            && whole.bytes().chain(fraction.bytes()).all(|c| c.is_ascii_digit())
        {
            let scaled = mantissa.parse::<f64>().ok()? * 1000.0;
            return Some(if scaled.fract() == 0.0 { scaled } else { f64::NAN });
        }
    }
    if is_sci_notation(text) {
        let number: f64 = text.parse().unwrap_or(f64::NAN);
        return Some(if number.is_finite() && number.fract() == 0.0 { number } else { f64::NAN });
    }
    if is_grouped_integer(text) {
        let stripped: String = text.chars().filter(|c| !is_group_separator(*c)).collect();
        return Some(parse_int_prefix(&stripped));
    }
    None
}

fn has_duration_unit(text: &str) -> bool {
    let number = text.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    matches!(&text[number.len()..], "ms" | "s" | "m" | "h" | "d")
        && number.trim_end().ends_with(|c: char| c.is_ascii_digit())
}

const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

pub fn parse_int(value: Option<&str>, spec: &IntSpec) -> Option<i64> {
    let text = value?;
    let trimmed = js_trim(text);
    if spec.digits_only && !is_signed_digits(trimmed) {
        return None;
    }
    let number = if let Some(number) = parse_special_int(trimmed) {
        number
    } else if (spec.whole_value && !is_signed_digits(trimmed)) || has_duration_unit(trimmed) {
        return None;
    } else {
        parse_int_prefix(trimmed)
    };
    if !number.is_finite() {
        return None;
    }
    if spec.min.is_some_and(|min| number < min as f64) || spec.max.is_some_and(|max| number > max as f64) {
        return None;
    }
    Some(number.clamp(-MAX_SAFE_INTEGER, MAX_SAFE_INTEGER) as i64)
}

pub fn parse(kind: &Kind, value: Option<&str>) -> Parsed {
    match kind {
        Kind::Str => parse_str(value).map_or(Parsed::Unset, Parsed::Str),
        Kind::RawStr => value.map_or(Parsed::Unset, |text| Parsed::Str(text.to_string())),
        Kind::Bool => Parsed::Bool(parse_bool(value)),
        Kind::TriBool => parse_tri(value).map_or(Parsed::Unset, Parsed::Bool),
        Kind::TriBoolOr(word) => match parse_tri_or(value, word) {
            Some(Err(())) => Parsed::Str((*word).to_string()),
            Some(Ok(flag)) => Parsed::Bool(flag),
            None => Parsed::Unset,
        },
        Kind::Int(spec) => parse_int(value, spec).map_or(Parsed::Unset, Parsed::Int),
        Kind::Enum(values) => parse_enum(value, values).map_or(Parsed::Unset, |text| Parsed::Str(text.to_string())),
        Kind::Names(limit) => parse_names(value, *limit).map_or(Parsed::Unset, Parsed::List),
    }
}

pub type Getter<'a> = &'a dyn Fn(&str) -> Option<String>;

pub fn process_env(name: &str) -> Option<String> {
    crate::runtime_env::var_os(name).map(|value| value.to_string_lossy().into_owned())
}

pub fn js_truthy_in(get: Getter<'_>, name: &str) -> bool {
    debug_assert!(is_registered(name), "env_registry: {name} is not a registered name");
    get(name).is_some_and(|value| !value.is_empty())
}

pub fn js_truthy(name: &str) -> bool {
    js_truthy_in(&process_env, name)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wanted {
    Bool,
    TriBool,
    TriBoolOr,
    Int,
    Str,
    RawStr,
    Enum,
    Names,
}

impl Wanted {
    fn matches(self, kind: &Kind) -> bool {
        matches!(
            (self, kind),
            (Wanted::Bool, Kind::Bool)
                | (Wanted::TriBool, Kind::TriBool)
                | (Wanted::TriBoolOr, Kind::TriBoolOr(_))
                | (Wanted::Int, Kind::Int(_))
                | (Wanted::Str, Kind::Str)
                | (Wanted::RawStr, Kind::RawStr)
                | (Wanted::Enum, Kind::Enum(_))
                | (Wanted::Names, Kind::Names(_))
        )
    }

    fn fallback(self) -> Kind {
        match self {
            Wanted::Bool => Kind::Bool,
            Wanted::TriBool => Kind::TriBool,
            Wanted::TriBoolOr => Kind::TriBool,
            Wanted::Int => Kind::Int(IntSpec { min: None, max: None, digits_only: false, whole_value: false }),
            Wanted::Str => Kind::Str,
            Wanted::RawStr => Kind::RawStr,
            Wanted::Enum => Kind::Enum(&[]),
            Wanted::Names => Kind::Names(None),
        }
    }
}

fn kind_for(name: &str, wanted: Wanted) -> Kind {
    match lookup(name) {
        Some(entry) if wanted.matches(&entry.kind) => entry.kind,
        Some(entry) => {
            debug_assert!(false, "env_registry: {name} is registered as {:?}, read as {wanted:?}", entry.kind);
            entry.kind
        }
        None => {
            debug_assert!(false, "env_registry: {name} is not a registered name");
            wanted.fallback()
        }
    }
}

pub fn env_bool_in(get: Getter<'_>, name: &str) -> bool {
    match parse(&kind_for(name, Wanted::Bool), get(name).as_deref()) {
        Parsed::Bool(flag) => flag,
        Parsed::Int(number) => number != 0,
        Parsed::Str(text) => parse_bool(Some(&text)),
        Parsed::List(names) => !names.is_empty(),
        Parsed::Unset => false,
    }
}

pub fn env_bool(name: &str) -> bool {
    env_bool_in(&process_env, name)
}

pub fn env_tri_in(get: Getter<'_>, name: &str) -> Option<bool> {
    match kind_for(name, Wanted::TriBool) {
        Kind::TriBool => parse_tri(get(name).as_deref()),
        kind => match parse(&kind, get(name).as_deref()) {
            Parsed::Bool(flag) => Some(flag),
            _ => parse_tri(get(name).as_deref()),
        },
    }
}

pub fn env_tri(name: &str) -> Option<bool> {
    env_tri_in(&process_env, name)
}

pub fn env_int_in(get: Getter<'_>, name: &str) -> Option<i64> {
    match parse(&kind_for(name, Wanted::Int), get(name).as_deref()) {
        Parsed::Int(number) => Some(number),
        _ => None,
    }
}

pub fn env_int(name: &str) -> Option<i64> {
    env_int_in(&process_env, name)
}

pub fn env_str_in(get: Getter<'_>, name: &str) -> Option<String> {
    match parse(&kind_for(name, Wanted::Str), get(name).as_deref()) {
        Parsed::Str(text) => Some(text),
        _ => parse_str(get(name).as_deref()),
    }
}

pub fn env_str(name: &str) -> Option<String> {
    env_str_in(&process_env, name)
}

pub fn env_raw_in(get: Getter<'_>, name: &str) -> Option<String> {
    kind_for(name, Wanted::RawStr);
    get(name)
}

pub fn env_raw(name: &str) -> Option<String> {
    env_raw_in(&process_env, name)
}

pub fn env_enum_in(get: Getter<'_>, name: &str) -> Option<&'static str> {
    match kind_for(name, Wanted::Enum) {
        Kind::Enum(values) => parse_enum(get(name).as_deref(), values),
        _ => None,
    }
}

pub fn env_enum(name: &str) -> Option<&'static str> {
    env_enum_in(&process_env, name)
}

pub fn env_names_in(get: Getter<'_>, name: &str) -> Option<Vec<String>> {
    match kind_for(name, Wanted::Names) {
        Kind::Names(limit) => parse_names(get(name).as_deref(), limit),
        _ => None,
    }
}

pub fn env_names(name: &str) -> Option<Vec<String>> {
    env_names_in(&process_env, name)
}

pub fn env_tri_or_in(get: Getter<'_>, name: &str) -> Option<Result<bool, &'static str>> {
    match kind_for(name, Wanted::TriBoolOr) {
        Kind::TriBoolOr(word) => parse_tri_or(get(name).as_deref(), word).map(|parsed| parsed.map_err(|()| word)),
        _ => parse_tri(get(name).as_deref()).map(Ok),
    }
}

pub fn env_tri_or(name: &str) -> Option<Result<bool, &'static str>> {
    env_tri_or_in(&process_env, name)
}

pub fn env_parsed_in(get: Getter<'_>, name: &str) -> Parsed {
    match lookup(name) {
        Some(entry) => parse(&entry.kind, get(name).as_deref()),
        None => {
            debug_assert!(false, "env_registry: {name} is not a registered name");
            Parsed::Unset
        }
    }
}

pub fn env_parsed(name: &str) -> Parsed {
    env_parsed_in(&process_env, name)
}

pub fn is_internal(name: &str) -> bool {
    internal::INTERNAL.binary_search_by(|(row, _)| (*row).cmp(name)).is_ok()
}

pub fn env_internal(name: &str) -> Parsed {
    debug_assert!(is_internal(name), "env_registry: {name} is not read through the internal shape Xr");
    Parsed::Unset
}

pub fn gb_override_in(get: Getter<'_>, gate: &str) -> Option<Value> {
    let index = table::GB_OVERRIDES.binary_search_by(|row| row.gate.cmp(gate)).ok()?;
    let row = &table::GB_OVERRIDES[index];
    match row.mode {
        GbMode::Tri => env_tri_in(get, row.env).map(Value::Bool),
        GbMode::On => env_bool_in(get, row.env).then_some(Value::Bool(true)),
        GbMode::Off => env_bool_in(get, row.env).then_some(Value::Bool(false)),
        GbMode::Enum => env_enum_in(get, row.env).map(|value| Value::String(value.to_string())),
    }
}

pub fn gb_override(gate: &str) -> Option<Value> {
    gb_override_in(&process_env, gate)
}

pub fn gb_overrides() -> &'static [GbOverride] {
    table::GB_OVERRIDES
}

#[cfg(test)]
#[path = "env_registry/tests.rs"]
mod tests;
