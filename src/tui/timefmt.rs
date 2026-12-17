use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

use chrono::{DateTime, Datelike, Duration, Offset, Timelike, Utc};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Format {
    Auto,
    TwelveHour,
    TwentyFourHour,
    TwentyFourHourUtc,
    Pattern(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Zone {
    Local,
    Utc,
    Fixed(i32),
    Named(String),
}

impl Zone {
    pub fn parse(raw: &str) -> Option<Zone> {
        let value = raw.trim();
        if value.is_empty() {
            return None;
        }
        let lower = value.to_ascii_lowercase();
        if matches!(lower.as_str(), "utc" | "gmt" | "z" | "etc/utc" | "etc/gmt" | "utc+0" | "utc-0") {
            return Some(Zone::Utc);
        }
        if let Some(offset) = parse_offset(value) {
            return Some(if offset == 0 { Zone::Utc } else { Zone::Fixed(offset) });
        }
        load_named(value).map(|_| Zone::Named(value.to_string()))
    }

    pub fn offset_at(&self, at: DateTime<Utc>) -> (i32, String) {
        match self {
            Zone::Utc => (0, "UTC".to_string()),
            Zone::Fixed(seconds) => (*seconds, gmt_name(*seconds)),
            Zone::Local => {
                let local = at.with_timezone(&chrono::Local);
                let seconds = local.offset().fix().local_minus_utc();
                (seconds, local_abbreviation(at).unwrap_or_else(|| gmt_name(seconds)))
            }
            Zone::Named(name) => match load_named(name) {
                Some(zone) => {
                    let (seconds, abbr) = zone.offset_at(at.timestamp());
                    let abbr = if abbr.is_empty() { gmt_name(seconds) } else { abbr };
                    (seconds, abbr)
                }
                None => (0, "UTC".to_string()),
            },
        }
    }

    pub fn wall(&self, at: DateTime<Utc>) -> DateTime<Utc> {
        at + Duration::seconds(self.offset_at(at).0 as i64)
    }
}

fn gmt_name(seconds: i32) -> String {
    if seconds == 0 {
        return "UTC".to_string();
    }
    let sign = if seconds < 0 { '-' } else { '+' };
    let total = seconds.abs();
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    if minutes == 0 {
        format!("GMT{sign}{hours}")
    } else {
        format!("GMT{sign}{hours}:{minutes:02}")
    }
}

fn parse_offset(raw: &str) -> Option<i32> {
    let mut text = raw;
    for prefix in ["utc", "gmt", "UTC", "GMT"] {
        if let Some(rest) = text.strip_prefix(prefix) {
            text = rest;
            break;
        }
    }
    let sign = match text.chars().next()? {
        '+' => 1,
        '-' => -1,
        _ => return None,
    };
    let digits: String = text[1..].chars().filter(|c| *c != ':').collect();
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let (hours, minutes) = match digits.len() {
        1 | 2 => (digits.parse::<i32>().ok()?, 0),
        3 => (digits[..1].parse().ok()?, digits[1..].parse().ok()?),
        4 => (digits[..2].parse().ok()?, digits[2..].parse().ok()?),
        _ => return None,
    };
    if hours > 23 || minutes > 59 {
        return None;
    }
    Some(sign * (hours * 3600 + minutes * 60))
}

fn zoneinfo_dirs() -> [&'static str; 3] {
    ["/usr/share/zoneinfo", "/var/db/timezone/zoneinfo", "/etc/zoneinfo"]
}

const ZONE_CACHE_LIMIT: usize = 128;

static ZONES: Mutex<Option<HashMap<String, Option<Tzif>>>> = Mutex::new(None);

fn load_named(name: &str) -> Option<Tzif> {
    if name.is_empty()
        || name.starts_with('/')
        || name.split('/').any(|part| part.is_empty() || part == "." || part == "..")
        || !name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '-' | '+'))
    {
        return None;
    }
    if let Ok(mut guard) = ZONES.lock() {
        let cache = guard.get_or_insert_with(HashMap::new);
        if let Some(hit) = cache.get(name) {
            return hit.clone();
        }
        let loaded = read_zone(name);
        if cache.len() >= ZONE_CACHE_LIMIT {
            cache.clear();
        }
        cache.insert(name.to_string(), loaded.clone());
        return loaded;
    }
    read_zone(name)
}

fn read_zone(name: &str) -> Option<Tzif> {
    zoneinfo_dirs()
        .iter()
        .map(|dir| Path::new(dir).join(name))
        .find(|path| path.exists())
        .and_then(|path| Tzif::read(&path))
}

fn local_abbreviation(at: DateTime<Utc>) -> Option<String> {
    static LOCAL: Mutex<Option<Option<Tzif>>> = Mutex::new(None);
    let mut guard = LOCAL.lock().ok()?;
    if guard.is_none() {
        *guard = Some(read_local_zone());
    }
    let zone = guard.as_ref()?.as_ref()?;
    let (_, abbr) = zone.offset_at(at.timestamp());
    (!abbr.is_empty()).then_some(abbr)
}

fn read_local_zone() -> Option<Tzif> {
    if let Ok(target) = std::fs::read_link("/etc/localtime") {
        if let Some(zone) = Tzif::read(&target) {
            return Some(zone);
        }
    }
    zoneinfo_dirs()
        .iter()
        .map(|dir| Path::new(dir).join("UTC"))
        .find(|path| path.exists())
        .and_then(|path| Tzif::read(&path))
}

#[derive(Clone, Debug)]
struct Tzif {
    transitions: Vec<i64>,
    indices: Vec<u8>,
    types: Vec<(i32, bool, String)>,
}

impl Tzif {
    fn read(path: &Path) -> Option<Tzif> {
        let bytes = std::fs::read(path).ok()?;
        let (header, at) = header_at(&bytes, 0)?;
        if header.version >= b'2' {
            let second = at + block_len(&header, 4);
            let (head, body) = header_at(&bytes, second)?;
            return Tzif::block(&bytes, body, &head, 8);
        }
        Tzif::block(&bytes, at, &header, 4)
    }

    fn block(bytes: &[u8], at: usize, header: &Header, width: usize) -> Option<Tzif> {
        let mut cursor = at;
        let mut transitions = Vec::with_capacity(header.time_count);
        for _ in 0..header.time_count {
            transitions.push(read_int(bytes, cursor, width)?);
            cursor += width;
        }
        let indices = bytes.get(cursor..cursor + header.time_count)?.to_vec();
        cursor += header.time_count;
        let abbreviations_at = cursor + header.type_count * 6;
        let abbreviations = bytes.get(abbreviations_at..abbreviations_at + header.char_count)?;
        let mut types = Vec::with_capacity(header.type_count);
        for index in 0..header.type_count {
            let entry = cursor + index * 6;
            let offset = read_int(bytes, entry, 4)? as i32;
            let is_dst = *bytes.get(entry + 4)? != 0;
            let name_at = *bytes.get(entry + 5)? as usize;
            let name = abbreviations
                .get(name_at..)?
                .split(|byte| *byte == 0)
                .next()
                .map(|name| String::from_utf8_lossy(name).to_string())?;
            types.push((offset, is_dst, name));
        }
        Some(Tzif { transitions, indices, types })
    }

    fn offset_at(&self, seconds: i64) -> (i32, String) {
        let Some(first) = self.types.first() else {
            return (0, "UTC".to_string());
        };
        let chosen = match self.transitions.iter().rposition(|instant| *instant <= seconds) {
            Some(index) => self
                .indices
                .get(index)
                .and_then(|index| self.types.get(*index as usize))
                .unwrap_or(first),
            // Before the first transition the zone runs on its standard time.
            None => self.types.iter().find(|(_, is_dst, _)| !*is_dst).unwrap_or(first),
        };
        (chosen.0, chosen.2.clone())
    }
}

struct Header {
    version: u8,
    isut_count: usize,
    isstd_count: usize,
    leap_count: usize,
    time_count: usize,
    type_count: usize,
    char_count: usize,
}

fn header_at(bytes: &[u8], at: usize) -> Option<(Header, usize)> {
    if bytes.get(at..at + 4)? != b"TZif".as_slice() {
        return None;
    }
    let version = *bytes.get(at + 4)?;
    let mut cursor = at + 20;
    let mut counts = [0usize; 6];
    for count in counts.iter_mut() {
        *count = read_int(bytes, cursor, 4)? as usize;
        cursor += 4;
    }
    Some((
        Header {
            version,
            isut_count: counts[0],
            isstd_count: counts[1],
            leap_count: counts[2],
            time_count: counts[3],
            type_count: counts[4],
            char_count: counts[5],
        },
        cursor,
    ))
}

fn block_len(header: &Header, width: usize) -> usize {
    header.time_count * width
        + header.time_count
        + header.type_count * 6
        + header.char_count
        + header.leap_count * (width + 4)
        + header.isstd_count
        + header.isut_count
}

fn read_int(bytes: &[u8], at: usize, width: usize) -> Option<i64> {
    let slice = bytes.get(at..at + width)?;
    Some(match width {
        4 => i32::from_be_bytes(slice.try_into().ok()?) as i64,
        8 => i64::from_be_bytes(slice.try_into().ok()?),
        _ => return None,
    })
}

fn normalize_pattern(raw: &str) -> String {
    let clean: String = raw
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '\u{2028}' | '\u{2029}'))
        .collect();
    clean.chars().take(100).collect()
}

static ENV_LOCALE: Mutex<Option<Option<String>>> = Mutex::new(None);

pub fn env_locale() -> Option<String> {
    if let Ok(mut guard) = ENV_LOCALE.lock() {
        if guard.is_none() {
            *guard = Some(read_env_locale());
        }
        return guard.as_ref().cloned().flatten();
    }
    read_env_locale()
}

fn read_env_locale() -> Option<String> {
    let raw = ["LC_ALL", "LC_TIME", "LANG"]
        .iter()
        .find_map(|name| crate::runtime_env::var(name).ok().filter(|value| !value.is_empty()))?;
    if raw == "C" || raw == "POSIX" {
        return None;
    }
    let base = raw.split('.').next()?.split('@').next()?.trim();
    if base.is_empty() {
        return None;
    }
    let tag = base.replace('_', "-");
    let language = tag.split('-').next()?;
    if language.len() < 2 || !language.chars().all(|c| c.is_ascii_alphabetic()) {
        return None;
    }
    Some(tag)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Clock {
    pub format: Format,
    pub zone: Zone,
    pub locale: Option<String>,
}

impl Default for Clock {
    fn default() -> Clock {
        Clock { format: Format::Auto, zone: Zone::Local, locale: None }
    }
}

impl Clock {
    pub fn current() -> Clock {
        let setting = |key: &str| {
            crate::config::setting_by_source(key)
                .last()
                .and_then(|(_, value)| value.as_str().map(str::to_string))
        };
        let format = setting("timeFormat");
        let zone = setting("timeZone");
        Clock::new(format.as_deref(), zone.as_deref())
    }

    pub fn from_settings(settings: &serde_json::Value) -> Clock {
        Clock::new(
            settings.get("timeFormat").and_then(serde_json::Value::as_str),
            settings.get("timeZone").and_then(serde_json::Value::as_str),
        )
    }

    pub fn new(format: Option<&str>, time_zone: Option<&str>) -> Clock {
        let raw = format.unwrap_or("auto");
        let preset = match raw {
            "auto" => Some(Format::Auto),
            "12-hour" => Some(Format::TwelveHour),
            "24-hour" => Some(Format::TwentyFourHour),
            "24-hour-utc" => Some(Format::TwentyFourHourUtc),
            _ => None,
        };
        let zone = if matches!(preset, Some(Format::TwentyFourHourUtc)) {
            Zone::Utc
        } else {
            time_zone.and_then(Zone::parse).unwrap_or(Zone::Local)
        };
        let format = match preset {
            Some(preset) => preset,
            None => {
                let pattern = normalize_pattern(raw);
                if pattern.contains('%') {
                    Format::Pattern(pattern)
                } else {
                    Format::Auto
                }
            }
        };
        Clock { format, zone, locale: env_locale() }
    }

    pub fn message_stamp(&self, at: DateTime<Utc>) -> String {
        match &self.format {
            Format::Pattern(pattern) => self.strftime(pattern, at),
            _ => self.preset_time(at, true, Some("en-US")),
        }
    }

    pub fn detail(&self, at: DateTime<Utc>) -> String {
        if let Format::Pattern(pattern) = &self.format {
            return self.strftime(pattern, at);
        }
        let wall = self.zone.wall(at);
        let (_, zone_name) = self.zone.offset_at(at);
        let twelve = matches!(self.format, Format::TwelveHour);
        let hour = if twelve {
            let hour = wall.hour() % 12;
            if hour == 0 { 12 } else { hour }
        } else {
            wall.hour()
        };
        let mut text = format!(
            "{:04}-{:02}-{:02} {hour:02}:{:02}:{:02}",
            wall.year(),
            wall.month(),
            wall.day(),
            wall.minute(),
            wall.second()
        );
        if twelve {
            text.push(' ');
            text.push_str(if wall.hour() < 12 { "AM" } else { "PM" });
        }
        if matches!(self.format, Format::TwentyFourHourUtc) {
            text.push('Z');
        } else {
            text.push(' ');
            text.push_str(&zone_name);
        }
        text
    }

    pub fn done(&self, at: DateTime<Utc>, now: DateTime<Utc>) -> String {
        let days = self.days_between(at, now);
        let bucket = if days == 0 {
            0
        } else if days > 0 && days < 7 {
            1
        } else {
            2
        };
        if let Format::Pattern(pattern) = &self.format {
            let time = self.strftime(pattern, at);
            return match bucket {
                0 => time,
                1 => format!("{} {time}", self.weekday_long(at)),
                _ => format!("{}, {time}", self.month_day(at)),
            };
        }
        let time = self.preset_time(at, false, None);
        match bucket {
            0 => time,
            1 => format!("{} {time}", self.weekday_long(at)),
            _ => format!("{} at {time}", self.month_day(at)),
        }
    }

    pub fn time(&self, at: DateTime<Utc>) -> String {
        match &self.format {
            Format::Pattern(pattern) => self.strftime(pattern, at),
            _ => self.preset_time(at, false, None),
        }
    }

    fn days_between(&self, at: DateTime<Utc>, now: DateTime<Utc>) -> i64 {
        let then = self.zone.wall(at).date_naive();
        let now = self.zone.wall(now).date_naive();
        (now - then).num_days()
    }

    fn weekday_long(&self, at: DateTime<Utc>) -> String {
        let wall = self.zone.wall(at);
        weekday_name(wall.weekday().num_days_from_monday() as usize).to_string()
    }

    fn month_day(&self, at: DateTime<Utc>) -> String {
        let wall = self.zone.wall(at);
        let month = &month_name(wall.month0() as usize)[..3];
        if self.locale.as_deref().is_some_and(lowercase_period) {
            format!("{} {} {month}", self.weekday_long(at), wall.day())
        } else {
            format!("{}, {month} {}", self.weekday_long(at), wall.day())
        }
    }

    fn preset_time(&self, at: DateTime<Utc>, two_digit: bool, locale: Option<&str>) -> String {
        let locale = locale.map(str::to_string).or_else(|| self.locale.clone());
        let wall = self.zone.wall(at);
        let twenty_four = match self.format {
            Format::TwentyFourHour | Format::TwentyFourHourUtc => true,
            Format::TwelveHour => false,
            Format::Auto => locale_prefers_24h(locale.as_deref()),
            Format::Pattern(_) => false,
        };
        let mut text = if twenty_four {
            if two_digit {
                format!("{:02}:{:02}", wall.hour(), wall.minute())
            } else {
                format!("{}:{:02}", wall.hour(), wall.minute())
            }
        } else {
            let hour = wall.hour() % 12;
            let hour = if hour == 0 { 12 } else { hour };
            let period = day_period(wall.hour(), locale.as_deref());
            if two_digit {
                format!("{hour:02}:{:02} {period}", wall.minute())
            } else {
                format!("{hour}:{:02} {period}", wall.minute())
            }
        };
        if matches!(self.format, Format::TwentyFourHourUtc) {
            text.push('Z');
        }
        text
    }

    pub fn strftime(&self, pattern: &str, at: DateTime<Utc>) -> String {
        let wall = self.zone.wall(at);
        let (offset_seconds, zone_name) = self.zone.offset_at(at);
        let hour24 = wall.hour() as i64;
        let hour12 = ((wall.hour() + 11) % 12 + 1) as i64;
        let day = wall.day() as i64;
        let month = wall.month() as i64;
        let year = wall.year() as i64;
        let mut out = String::new();
        let mut chars = pattern.chars();
        while let Some(ch) = chars.next() {
            if ch != '%' {
                out.push(ch);
                continue;
            }
            let mut unpadded = false;
            let code = match chars.next() {
                Some('-') => {
                    unpadded = true;
                    chars.next()
                }
                other => other,
            };
            let Some(code) = code else {
                out.push('%');
                break;
            };
            let pad = |value: i64| {
                if unpadded {
                    value.to_string()
                } else {
                    format!("{value:02}")
                }
            };
            let space = |value: i64| {
                if unpadded {
                    value.to_string()
                } else {
                    format!("{value:>2}")
                }
            };
            let text = match code {
                '%' => "%".to_string(),
                'Y' => year.to_string(),
                'y' => pad(year % 100),
                'C' => pad(year / 100),
                'm' => pad(month),
                'd' => pad(day),
                'e' => space(day),
                'j' => {
                    let ordinal = wall.ordinal() as i64;
                    if unpadded {
                        ordinal.to_string()
                    } else {
                        format!("{ordinal:03}")
                    }
                }
                'u' => wall.weekday().number_from_monday().to_string(),
                'w' => wall.weekday().num_days_from_sunday().to_string(),
                'H' => pad(hour24),
                'k' => space(hour24),
                'I' => pad(hour12),
                'l' => space(hour12),
                'M' => pad(wall.minute() as i64),
                'S' => pad(wall.second() as i64),
                'p' => if wall.hour() < 12 { "AM" } else { "PM" }.to_string(),
                'P' => if wall.hour() < 12 { "am" } else { "pm" }.to_string(),
                's' => at.timestamp().to_string(),
                'a' => weekday_short(wall.weekday().num_days_from_monday() as usize).to_string(),
                'A' => weekday_name(wall.weekday().num_days_from_monday() as usize).to_string(),
                'b' | 'h' => month_name(wall.month0() as usize)[..3].to_string(),
                'B' => month_name(wall.month0() as usize).to_string(),
                'Z' => zone_name.clone(),
                'z' => {
                    let sign = if offset_seconds < 0 { '-' } else { '+' };
                    let total = offset_seconds.abs();
                    format!("{sign}{:02}{:02}", total / 3600, (total % 3600) / 60)
                }
                'F' => format!("{year}-{:02}-{:02}", month, day),
                'D' => format!("{:02}/{:02}/{:02}", month, day, year % 100),
                'T' => format!("{:02}:{:02}:{:02}", hour24, wall.minute(), wall.second()),
                'R' => format!("{:02}:{:02}", hour24, wall.minute()),
                'r' => format!(
                    "{:02}:{:02}:{:02} {}",
                    hour12,
                    wall.minute(),
                    wall.second(),
                    if wall.hour() < 12 { "AM" } else { "PM" }
                ),
                other => {
                    let mut text = String::from("%");
                    if unpadded {
                        text.push('-');
                    }
                    text.push(other);
                    out.push_str(&text);
                    continue;
                }
            };
            out.push_str(&text);
        }
        out
    }
}

fn locale_prefers_24h(locale: Option<&str>) -> bool {
    let Some(locale) = locale else { return false };
    let language = locale.split(['-', '_']).next().unwrap_or("en");
    if language != "en" {
        return true;
    }
    !matches!(
        region_of(locale).as_deref(),
        Some("US" | "CA" | "IN" | "NZ" | "AU" | "PH" | "PR" | "GU" | "VI" | "AS" | "MP" | "BZ" | "JM" | "TT" | "BS" | "BB" | "DM" | "GD" | "KN" | "LC" | "VC" | "AG" | "AI" | "MS" | "VG" | "KY" | "FM" | "MH" | "PW" | "WS" | "TO" | "UM")
    )
}

fn lowercase_period(locale: &str) -> bool {
    matches!(region_of(locale).as_deref(), Some("GB" | "IE" | "AU"))
}

fn region_of(locale: &str) -> Option<String> {
    let mut parts = locale.split(['-', '_']);
    let _language = parts.next()?;
    parts
        .find(|part| part.len() == 2 && part.chars().all(|c| c.is_ascii_uppercase()))
        .map(str::to_string)
}

fn day_period(hour: u32, locale: Option<&str>) -> String {
    let text = if hour < 12 { "AM" } else { "PM" };
    match locale {
        Some(locale) if lowercase_period(locale) => text.to_ascii_lowercase(),
        _ => text.to_string(),
    }
}

fn weekday_name(index: usize) -> &'static str {
    const NAMES: [&str; 7] = ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"];
    NAMES.get(index).copied().unwrap_or("Monday")
}

fn weekday_short(index: usize) -> &'static str {
    const NAMES: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
    NAMES.get(index).copied().unwrap_or("Mon")
}

fn month_name(index: usize) -> &'static str {
    const NAMES: [&str; 12] = [
        "January", "February", "March", "April", "May", "June",
        "July", "August", "September", "October", "November", "December",
    ];
    NAMES.get(index).copied().unwrap_or("January")
}

pub fn stamped(kind: StampKind, transcript: bool, setting: bool, split_continuation: bool) -> bool {
    match kind {
        StampKind::Assistant { has_text } => (transcript || setting) && has_text,
        StampKind::User { compact_summary } => setting && !compact_summary && !split_continuation,
        StampKind::QueuedCommand => transcript,
        StampKind::Other => false,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StampKind {
    Assistant { has_text: bool },
    User { compact_summary: bool },
    QueuedCommand,
    Other,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clock(format: &str, zone: Option<&str>) -> Clock {
        let mut clock = Clock::new(Some(format), Some(zone.unwrap_or("UTC")));
        clock.locale = Some("en-US".to_string());
        clock
    }

    fn at() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-11-09T18:05:03Z")
            .expect("rfc3339")
            .with_timezone(&Utc)
    }

    #[test]
    fn presets_follow_the_reference_clock_shapes() {
        assert_eq!(clock("auto", None).message_stamp(at()), "06:05 PM");
        assert_eq!(clock("12-hour", None).message_stamp(at()), "06:05 PM");
        assert_eq!(clock("24-hour", None).message_stamp(at()), "18:05");
        assert_eq!(clock("24-hour-utc", None).message_stamp(at()), "18:05Z");
        assert_eq!(clock("auto", None).time(at()), "6:05 PM");
        assert_eq!(clock("24-hour", None).time(at()), "18:05");
        assert_eq!(clock("24-hour-utc", None).time(at()), "18:05Z");
    }

    #[test]
    fn a_locale_with_a_lowercase_day_period_keeps_a_twelve_hour_preset() {
        let mut uk = clock("12-hour", None);
        uk.locale = Some("en-GB".to_string());
        assert_eq!(uk.message_stamp(at()), "06:05 PM");
        assert_eq!(uk.time(at()), "6:05 pm");
        let mut auto = clock("auto", None);
        auto.locale = Some("en-GB".to_string());
        assert_eq!(auto.time(at()), "18:05");
        let mut au = clock("auto", None);
        au.locale = Some("en-AU".to_string());
        assert_eq!(au.time(at()), "6:05 pm");
    }

    #[test]
    fn patterns_replace_the_clock_and_honour_padding_flags() {
        assert_eq!(clock("%H:%M", None).time(at()), "18:05");
        assert_eq!(clock("%I:%M %p", None).time(at()), "06:05 PM");
        assert_eq!(clock("%I:%M %P", None).time(at()), "06:05 pm");
        assert_eq!(clock("%-I:%M %P", None).time(at()), "6:05 pm");
        assert_eq!(clock("%Y-%m-%d", None).message_stamp(at()), "2026-11-09");
        assert_eq!(clock("%F %T", None).time(at()), "2026-11-09 18:05:03");
        assert_eq!(clock("%D %R", None).time(at()), "11/09/26 18:05");
        assert_eq!(clock("%a %A %b %B", None).time(at()), "Mon Monday Nov November");
        assert_eq!(clock("%j %u %w", None).time(at()), "313 1 1");
        assert_eq!(clock("%r", None).time(at()), "06:05:03 PM");
        assert_eq!(clock("%Q", None).time(at()), "%Q");
        assert_eq!(clock("%%", None).time(at()), "%");
        assert_eq!(clock("%-e", None).time(at()), "9");
        assert_eq!(clock("%e", None).time(at()), " 9");
    }

    #[test]
    fn the_zone_setting_moves_the_clock_and_names_its_offset() {
        assert_eq!(clock("%H:%M", Some("UTC")).time(at()), "18:05");
        assert_eq!(clock("%H:%M %z %Z", Some("+02:00")).time(at()), "20:05 +0200 GMT+2");
        assert_eq!(clock("%H:%M %z", Some("UTC-0530")).time(at()), "12:35 -0530");
        assert_eq!(clock("24-hour", Some("UTC")).time(at()), "18:05");
        assert_eq!(clock("24-hour", Some("UTC")).detail(at()), "2026-11-09 18:05:03 UTC");
        assert_eq!(clock("24-hour-utc", Some("+02:00")).time(at()), "18:05Z");
        assert_eq!(clock("%s", Some("Not/AZone")).time(at()), at().timestamp().to_string());
    }

    #[test]
    fn detail_headers_carry_the_date_and_period() {
        assert_eq!(clock("24-hour", Some("UTC")).detail(at()), "2026-11-09 18:05:03 UTC");
        assert_eq!(clock("24-hour-utc", None).detail(at()), "2026-11-09 18:05:03Z");
        assert_eq!(clock("12-hour", Some("UTC")).detail(at()), "2026-11-09 06:05:03 PM UTC");
        assert_eq!(clock("auto", Some("UTC")).detail(at()), "2026-11-09 18:05:03 UTC");
    }

    #[test]
    fn completion_times_bucket_by_day() {
        let now = DateTime::parse_from_rfc3339("2026-11-09T20:00:00Z")
            .expect("rfc3339")
            .with_timezone(&Utc);
        assert_eq!(clock("auto", Some("UTC")).done(at(), now), "6:05 PM");
        assert_eq!(clock("24-hour", Some("UTC")).done(at(), now), "18:05");
        assert_eq!(clock("24-hour-utc", None).done(at(), now), "18:05Z");
        let friday = DateTime::parse_from_rfc3339("2026-11-06T18:05:03Z")
            .expect("rfc3339")
            .with_timezone(&Utc);
        assert_eq!(clock("auto", Some("UTC")).done(friday, now), "Friday 6:05 PM");
        let older = DateTime::parse_from_rfc3339("2026-10-30T18:05:03Z")
            .expect("rfc3339")
            .with_timezone(&Utc);
        assert_eq!(clock("auto", Some("UTC")).done(older, now), "Friday, Oct 30 at 6:05 PM");
        assert_eq!(clock("%H:%M", Some("UTC")).done(at(), now), "18:05");
        assert_eq!(clock("%H:%M", Some("UTC")).done(friday, now), "Friday 18:05");
        assert_eq!(clock("%H:%M", Some("UTC")).done(older, now), "Friday, Oct 30, 18:05");
        let mut uk = clock("24-hour", Some("UTC"));
        uk.locale = Some("en-GB".to_string());
        assert_eq!(uk.done(older, now), "Friday 30 Oct at 18:05");
    }

    #[test]
    fn a_pattern_keeps_only_its_first_hundred_characters() {
        let long = format!("%H{}", "x".repeat(200));
        match Clock::new(Some(&long), None).format {
            Format::Pattern(pattern) => assert_eq!(pattern.chars().count(), 100),
            other => panic!("expected a pattern, got {other:?}"),
        }
        let controlled = "a\u{7}b\u{2028}c%H";
        assert_eq!(Clock::new(Some(controlled), None).format, Format::Pattern("abc%H".to_string()));
        assert_eq!(Clock::new(Some("nonsense"), None).format, Format::Auto);
        assert_eq!(Clock::new(Some("auto"), Some("Bogus/Zone")).zone, Zone::Local);
    }

    #[test]
    fn default_zone_is_local_and_an_unknown_format_reads_as_auto() {
        assert_eq!(Clock::new(Some("auto"), None).zone, Zone::Local);
        assert_eq!(Clock::new(Some("%H:%M"), None).zone, Zone::Local);
        assert_eq!(locale_prefers_24h(Some("en-US")), false);
        assert!(locale_prefers_24h(Some("en-GB")));
        assert!(!locale_prefers_24h(Some("en-AU")));
    }

    #[test]
    fn the_stamping_rule_matches_the_reference() {
        let assistant = StampKind::Assistant { has_text: true };
        let assistant_empty = StampKind::Assistant { has_text: false };
        let user = StampKind::User { compact_summary: false };
        let summary = StampKind::User { compact_summary: true };
        assert!(!stamped(assistant, false, false, false));
        assert!(stamped(assistant, true, false, false));
        assert!(stamped(assistant, false, true, false));
        assert!(!stamped(assistant_empty, true, true, false));
        assert!(!stamped(user, false, false, false));
        assert!(stamped(user, false, true, false));
        assert!(!stamped(summary, true, true, false));
        assert!(!stamped(user, true, true, true));
        assert!(!stamped(StampKind::Other, true, true, true));
    }
}
