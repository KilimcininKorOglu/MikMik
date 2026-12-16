use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, TimeZone, Timelike, Utc};
use indexmap::IndexMap;
use serde_json::{json, Map, Value};

const VERSION: i64 = 5;
const OLDEST_VERSION: f64 = 1.0;
const TOKENS_VERSION: i64 = 5;
const CACHE_FILE: &str = "stats-cache.json";
const TAIL_BYTES: u64 = 104_857_600;
const WATERMARK_SLACK: i64 = 7;
const SYNTHETIC_MODEL: &str = "<synthetic>";
const PROTOTYPE_NAMES: [&str; 12] = [
    "constructor",
    "__defineGetter__",
    "__defineSetter__",
    "hasOwnProperty",
    "__lookupGetter__",
    "__lookupSetter__",
    "isPrototypeOf",
    "propertyIsEnumerable",
    "toString",
    "valueOf",
    "__proto__",
    "toLocaleString",
];
const UNDEFINED: &str = "\u{0}undefined";

fn log(message: &str) {
    crate::skills::debug_log_line(message);
}

fn undefined() -> Value {
    Value::String(UNDEFINED.into())
}

fn is_undefined(value: &Value) -> bool {
    value.as_str() == Some(UNDEFINED)
}

fn num(value: f64) -> Value {
    if value.is_finite() && value.fract() == 0.0 && value.abs() < 9_007_199_254_740_992.0 {
        Value::from(value as i64)
    } else {
        serde_json::Number::from_f64(value).map_or(Value::Null, Value::Number)
    }
}

fn finite(value: Option<&Value>) -> Option<f64> {
    value.and_then(Value::as_f64).filter(|value| value.is_finite())
}

fn object(value: Option<&Value>) -> Option<&Map<String, Value>> {
    value.and_then(Value::as_object)
}

fn prototype_name(name: &str) -> bool {
    PROTOTYPE_NAMES.contains(&name)
}

fn parse_int(text: &str) -> Option<i64> {
    let text = text.trim_start();
    let (negative, digits) = match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    let end = digits.bytes().take_while(u8::is_ascii_digit).count();
    let value: i64 = digits[..end].parse().ok()?;
    Some(if negative { -value } else { value })
}

fn js_key_order(map: Map<String, Value>) -> Map<String, Value> {
    let index = |key: &str| key.parse::<u32>().ok().filter(|value| *value < u32::MAX && value.to_string() == key);
    let mut indexed: Vec<(u32, String, Value)> = Vec::new();
    let mut rest = Map::new();
    for (key, value) in map {
        match index(&key) {
            Some(number) => indexed.push((number, key, value)),
            None => {
                rest.insert(key, value);
            }
        }
    }
    indexed.sort_by_key(|(number, ..)| *number);
    let mut out: Map<String, Value> = indexed.into_iter().map(|(_, key, value)| (key, value)).collect();
    out.extend(rest);
    out
}

fn day(value: Option<&Value>) -> Option<String> {
    let text = value?.as_str()?;
    if text.len() != 10 || !text.bytes().enumerate().all(|(at, byte)| if at == 4 || at == 7 { byte == b'-' } else { byte.is_ascii_digit() }) {
        return None;
    }
    let date = NaiveDate::parse_from_str(text, "%Y-%m-%d").ok()?;
    (date.format("%Y-%m-%d").to_string() == text).then(|| text.to_string())
}

fn instant(text: &str) -> Option<DateTime<Utc>> {
    if let Ok(time) = DateTime::parse_from_rfc3339(text) {
        return Some(time.with_timezone(&Utc));
    }
    if let Ok(date) = NaiveDate::parse_from_str(text, "%Y-%m-%d") {
        return Some(Utc.from_utc_datetime(&date.and_hms_opt(0, 0, 0)?));
    }
    for format in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M"] {
        if let Ok(time) = NaiveDateTime::parse_from_str(text, format) {
            return Local.from_local_datetime(&time).single().map(|time| time.with_timezone(&Utc));
        }
    }
    None
}

fn timestamp(value: Option<&Value>) -> Option<String> {
    let text = value?.as_str()?;
    let prefix = text.as_bytes().get(..10)?;
    let shaped = prefix.iter().enumerate().all(|(at, byte)| if at == 4 || at == 7 { *byte == b'-' } else { byte.is_ascii_digit() });
    (shaped && instant(text).is_some()).then(|| text.to_string())
}

fn utc_day(time: DateTime<Utc>) -> String {
    time.format("%Y-%m-%d").to_string()
}

fn local_day(time: DateTime<Utc>) -> String {
    time.with_timezone(&Local).format("%Y-%m-%d").to_string()
}

fn shift_day(day: &str, offset: i64) -> String {
    NaiveDate::parse_from_str(day, "%Y-%m-%d")
        .ok()
        .and_then(|date| date.checked_add_signed(chrono::Duration::days(offset)))
        .map_or_else(|| day.to_string(), |date| date.format("%Y-%m-%d").to_string())
}

fn utc_midnight(day: &str) -> Option<DateTime<Utc>> {
    let date = NaiveDate::parse_from_str(day, "%Y-%m-%d").ok()?;
    Some(Utc.from_utc_datetime(&date.and_hms_opt(0, 0, 0)?))
}

fn empty_cache() -> Value {
    json!({
        "version": VERSION,
        "lastComputedDate": null,
        "dailyActivity": [],
        "dailyModelTokens": [],
        "dailyModelTokensVersion": TOKENS_VERSION,
        "modelUsage": {},
        "totalSessions": 0,
        "totalMessages": 0,
        "longestSession": null,
        "firstSessionDate": null,
        "hourCounts": {},
    })
}

fn well_formed(cache: &Value) -> bool {
    cache.get("dailyActivity").is_some_and(Value::is_array)
        && cache.get("dailyModelTokens").is_some_and(Value::is_array)
        && cache.get("totalSessions").is_some_and(Value::is_number)
        && cache.get("totalMessages").is_some_and(Value::is_number)
}

fn migrate(cache: &Value) -> Option<Value> {
    let version = cache.get("version")?.as_f64()?;
    if !(OLDEST_VERSION..=VERSION as f64).contains(&version) || !well_formed(cache) {
        return None;
    }
    let or_null = |key: &str| cache.get(key).filter(|value| !value.is_null()).cloned().unwrap_or(Value::Null);
    let mut out = Map::new();
    out.insert("version".into(), json!(VERSION));
    out.insert("lastComputedDate".into(), or_null("lastComputedDate"));
    out.insert("dailyActivity".into(), cache["dailyActivity"].clone());
    out.insert("dailyModelTokens".into(), cache["dailyModelTokens"].clone());
    out.insert("dailyModelTokensVersion".into(), cache.get("dailyModelTokensVersion").cloned().unwrap_or_else(undefined));
    out.insert("modelUsage".into(), cache.get("modelUsage").filter(|value| !value.is_null()).cloned().unwrap_or_else(|| json!({})));
    out.insert("totalSessions".into(), cache["totalSessions"].clone());
    out.insert("totalMessages".into(), cache["totalMessages"].clone());
    out.insert("longestSession".into(), or_null("longestSession"));
    out.insert("firstSessionDate".into(), or_null("firstSessionDate"));
    out.insert("hourCounts".into(), cache.get("hourCounts").filter(|value| !value.is_null()).cloned().unwrap_or_else(|| json!({})));
    Some(Value::Object(out))
}

const USAGE_FIELDS: [&str; 8] = [
    "inputTokens",
    "outputTokens",
    "cacheReadInputTokens",
    "cacheCreationInputTokens",
    "webSearchRequests",
    "costUSD",
    "contextWindow",
    "maxOutputTokens",
];

fn sanitize(cache: &Value) -> Value {
    let mut usage = Map::new();
    for (model, entry) in object(cache.get("modelUsage")).into_iter().flatten() {
        if prototype_name(model) {
            continue;
        }
        let mut fields = entry.as_object().cloned().unwrap_or_default();
        for field in USAGE_FIELDS {
            let value = finite(entry.get(field)).unwrap_or(0.0);
            fields.insert(field.into(), num(value));
        }
        usage.insert(model.clone(), Value::Object(fields));
    }
    let mut hours = Map::new();
    for (hour, count) in object(cache.get("hourCounts")).into_iter().flatten() {
        let Some(hour) = parse_int(hour) else { continue };
        hours.insert(hour.to_string(), num(finite(Some(count)).unwrap_or(0.0)));
    }
    let hours = js_key_order(hours);
    let mut tokens = Vec::new();
    for entry in cache.get("dailyModelTokens").and_then(Value::as_array).into_iter().flatten() {
        let Some(date) = day(entry.get("date")) else { continue };
        let mut by_model = Map::new();
        for (model, count) in object(entry.get("tokensByModel")).into_iter().flatten() {
            if prototype_name(model) {
                continue;
            }
            by_model.insert(model.clone(), num(finite(Some(count)).unwrap_or(0.0)));
        }
        tokens.push(json!({"date": date, "tokensByModel": Value::Object(js_key_order(by_model))}));
    }
    let mut activity = Vec::new();
    for entry in cache.get("dailyActivity").and_then(Value::as_array).into_iter().flatten() {
        let Some(date) = day(entry.get("date")) else { continue };
        let count = |key: &str| num(finite(entry.get(key)).unwrap_or(0.0));
        activity.push(json!({
            "date": date,
            "messageCount": count("messageCount"),
            "sessionCount": count("sessionCount"),
            "toolCallCount": count("toolCallCount"),
        }));
    }
    let longest = match object(cache.get("longestSession")) {
        Some(session) => json!({
            "sessionId": session.get("sessionId").and_then(Value::as_str).unwrap_or(""),
            "timestamp": timestamp(session.get("timestamp")).unwrap_or_default(),
            "duration": num(finite(session.get("duration")).unwrap_or(0.0)),
            "messageCount": num(finite(session.get("messageCount")).unwrap_or(0.0)),
        }),
        None => Value::Null,
    };
    let version = cache.get("version").cloned().unwrap_or_else(undefined);
    let tokens_version = finite(cache.get("dailyModelTokensVersion")).map_or_else(undefined, num);
    let mut last = day(cache.get("lastComputedDate"));
    if last.is_none() {
        for entry in activity.iter().chain(tokens.iter()) {
            let date = entry["date"].as_str().unwrap_or_default();
            if last.as_deref().is_none_or(|last| last < date) {
                last = Some(date.to_string());
            }
        }
    }
    let Some(last) = last else {
        let shown = match cache.get("lastComputedDate") {
            None => "undefined".to_string(),
            Some(Value::String(text)) => text.clone(),
            Some(other) => other.to_string(),
        };
        log(&format!("Stats cache has no usable date (lastComputedDate: {shown}); resetting aggregates for a full rescan"));
        let mut reset = empty_cache();
        reset["version"] = version;
        reset["dailyModelTokensVersion"] = tokens_version;
        return reset;
    };
    let mut out = Map::new();
    out.insert("version".into(), version);
    out.insert("lastComputedDate".into(), json!(last));
    out.insert("firstSessionDate".into(), timestamp(cache.get("firstSessionDate")).map_or(Value::Null, Value::String));
    out.insert("dailyModelTokensVersion".into(), tokens_version);
    out.insert("dailyModelTokens".into(), Value::Array(tokens));
    out.insert("dailyActivity".into(), Value::Array(activity));
    out.insert("modelUsage".into(), Value::Object(usage));
    out.insert("hourCounts".into(), Value::Object(hours));
    out.insert("totalSessions".into(), num(finite(cache.get("totalSessions")).unwrap_or(0.0)));
    out.insert("totalMessages".into(), num(finite(cache.get("totalMessages")).unwrap_or(0.0)));
    out.insert("longestSession".into(), longest);
    Value::Object(out)
}

fn cache_path(root: &Path) -> PathBuf {
    root.join(CACHE_FILE)
}

fn load(root: &Path) -> Value {
    let text = match std::fs::read_to_string(cache_path(root)) {
        Ok(text) => text,
        Err(error) => {
            log(&format!("Failed to load stats cache: {error}"));
            return empty_cache();
        }
    };
    let cache: Value = match serde_json::from_str(&text) {
        Ok(cache) => cache,
        Err(error) => {
            log(&format!("Failed to load stats cache: {error}"));
            return empty_cache();
        }
    };
    if cache.get("version").and_then(Value::as_f64) != Some(VERSION as f64) {
        let shown = cache.get("version").map_or_else(|| "undefined".to_string(), Value::to_string);
        let Some(migrated) = migrate(&cache) else {
            log(&format!("Stats cache version {shown} not migratable (expected {VERSION}), returning empty cache"));
            return empty_cache();
        };
        log(&format!("Migrated stats cache from v{shown} to v{VERSION}"));
        let clean = sanitize(&migrated);
        save(root, &clean);
        return clean;
    }
    if !well_formed(&cache) {
        log("Stats cache has invalid structure, returning empty cache");
        return empty_cache();
    }
    sanitize(&cache)
}

fn cache_text(cache: &Value) -> String {
    let mut fields: Map<String, Value> = cache.as_object().cloned().unwrap_or_default();
    fields.retain(|_, value| !is_undefined(value));
    fields.insert("shotDistribution".into(), json!({}));
    serde_json::to_string_pretty(&Value::Object(fields)).unwrap_or_default()
}

fn save(root: &Path, cache: &Value) {
    let written = std::fs::create_dir_all(root)
        .and_then(|()| crate::claudeai_plugins::write_atomic(&cache_path(root), cache_text(cache).as_bytes(), Some(0o600)));
    match written {
        Ok(()) => {
            let last = cache.get("lastComputedDate").and_then(Value::as_str).unwrap_or("null");
            log(&format!("Stats cache saved successfully (lastComputedDate: {last})"));
        }
        Err(error) => crate::skills::debug_log_at("ERROR", &format!("Failed to save stats cache: {error}")),
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
struct ScanUsage {
    input: f64,
    output: f64,
    cache_read: f64,
    cache_creation: f64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Day {
    pub date: String,
    pub messages: f64,
    pub sessions: f64,
    pub tool_calls: f64,
}

#[derive(Clone, Debug, PartialEq)]
struct SessionStat {
    session_id: String,
    duration: f64,
    messages: f64,
    timestamp: String,
}

#[derive(Default)]
struct Scan {
    days: IndexMap<String, Day>,
    tokens: IndexMap<String, IndexMap<String, f64>>,
    usage: IndexMap<String, ScanUsage>,
    sessions: Vec<SessionStat>,
    hours: IndexMap<u32, f64>,
    messages: f64,
}

impl Scan {
    fn found(&self) -> bool {
        !self.sessions.is_empty() || !self.days.is_empty() || !self.tokens.is_empty()
    }

    fn sorted_days(&self) -> Vec<Day> {
        let mut days: Vec<Day> = self.days.values().cloned().collect();
        days.sort_by(|a, b| a.date.cmp(&b.date));
        days
    }

    fn sorted_tokens(&self) -> Vec<(String, IndexMap<String, f64>)> {
        let mut tokens: Vec<_> = self.tokens.iter().map(|(date, models)| (date.clone(), models.clone())).collect();
        tokens.sort_by(|a, b| a.0.cmp(&b.0));
        tokens
    }

    fn hour_entries(&self) -> Vec<(u32, f64)> {
        let mut hours: Vec<(u32, f64)> = self.hours.iter().map(|(hour, count)| (*hour, *count)).collect();
        hours.sort_by_key(|(hour, _)| *hour);
        hours
    }
}

fn transcripts(root: &Path) -> Result<Vec<PathBuf>, String> {
    let projects = root.join("projects");
    let entries = match std::fs::read_dir(&projects) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.to_string()),
    };
    let mut files = Vec::new();
    for entry in entries.filter_map(Result::ok) {
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let project = entry.path();
        let listing = match std::fs::read_dir(&project) {
            Ok(listing) => listing.filter_map(Result::ok).collect::<Vec<_>>(),
            Err(error) => {
                log(&format!("Failed to read project directory {}: {error}", project.display()));
                continue;
            }
        };
        let name = |entry: &std::fs::DirEntry| entry.file_name().to_string_lossy().into_owned();
        for entry in &listing {
            if entry.file_type().is_ok_and(|kind| kind.is_file()) && name(entry).ends_with(".jsonl") {
                files.push(entry.path());
            }
        }
        for entry in &listing {
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let folder = entry.path().join("subagents");
            let Ok(agents) = std::fs::read_dir(&folder) else { continue };
            for agent in agents.filter_map(Result::ok) {
                let file = name(&agent);
                if agent.file_type().is_ok_and(|kind| kind.is_file()) && file.ends_with(".jsonl") && file.starts_with("agent-") {
                    files.push(agent.path());
                }
            }
        }
    }
    Ok(files)
}

fn entries(path: &Path) -> std::io::Result<Vec<Value>> {
    let mut file = std::fs::File::open(path)?;
    let size = file.metadata()?.len();
    let mut bytes = Vec::new();
    if size <= TAIL_BYTES {
        file.read_to_end(&mut bytes)?;
    } else {
        file.seek(SeekFrom::Start(size - TAIL_BYTES))?;
        file.take(TAIL_BYTES).read_to_end(&mut bytes)?;
        if let Some(newline) = bytes.iter().position(|byte| *byte == b'\n') {
            if newline < bytes.len() - 1 {
                bytes.drain(..=newline);
            }
        }
    }
    let text = String::from_utf8_lossy(&bytes);
    Ok(text.split('\n').filter_map(|line| {
        let line = line.trim();
        if line.is_empty() { None } else { serde_json::from_str(line).ok() }
    }).collect())
}

fn record(entry: &Value) -> bool {
    matches!(entry.get("type").and_then(Value::as_str), Some("user" | "assistant" | "attachment" | "system"))
}

fn with_paused(usage: &Value, paused: Option<&Value>) -> Map<String, Value> {
    let mut out = usage.as_object().cloned().unwrap_or_default();
    let Some(paused) = paused.and_then(Value::as_array) else { return out };
    for response in paused {
        for field in ["input_tokens", "output_tokens", "cache_read_input_tokens", "cache_creation_input_tokens"] {
            let base = out.get(field).and_then(Value::as_f64).unwrap_or(0.0);
            let add = response.get("usage").and_then(|usage| usage.get(field)).and_then(Value::as_f64).unwrap_or(0.0);
            out.insert(field.into(), num(base + add));
        }
    }
    out
}

fn scan(files: &[PathBuf], from: Option<DateTime<Utc>>, before: Option<DateTime<Utc>>) -> Scan {
    let mut out = Scan::default();
    let mut seen_ids: HashSet<String> = HashSet::new();
    let separator = std::path::MAIN_SEPARATOR;
    let subagents = format!("{separator}subagents{separator}");
    for path in files {
        if let Some(from) = from {
            let modified = std::fs::metadata(path).and_then(|meta| meta.modified()).ok().map(DateTime::<Utc>::from);
            if modified.is_some_and(|modified| modified < from) {
                continue;
            }
        }
        let all = match entries(path) {
            Ok(all) => all,
            Err(error) => {
                log(&format!("Failed to read session file {}: {error}", path.display()));
                continue;
            }
        };
        let session_id = path.file_name().map(|name| name.to_string_lossy().trim_end_matches(".jsonl").to_string()).unwrap_or_default();
        let records: Vec<&Value> = all.iter().filter(|entry| record(entry)).collect();
        if records.is_empty() {
            continue;
        }
        let agent = path.to_string_lossy().contains(&subagents);
        let kept: Vec<&Value> = if agent {
            records
        } else {
            records.into_iter().filter(|entry| !entry.get("isSidechain").is_some_and(truthy)).collect()
        };
        let (Some(first), Some(last)) = (kept.first(), kept.last()) else { continue };
        let first_text = first.get("timestamp").and_then(Value::as_str).unwrap_or_default();
        let (Some(start), Some(end)) = (
            first.get("timestamp").and_then(Value::as_str).and_then(instant),
            last.get("timestamp").and_then(Value::as_str).and_then(instant),
        ) else {
            log(&format!("Skipping session with invalid timestamp: {}", path.display()));
            continue;
        };
        let start_day = local_day(start);
        if before.is_some_and(|before| start >= before) {
            continue;
        }
        let counted = from.is_none_or(|from| start >= from);
        if !agent && counted {
            out.sessions.push(SessionStat {
                session_id: session_id.clone(),
                duration: (end - start).num_milliseconds() as f64,
                messages: kept.len() as f64,
                timestamp: first_text.to_string(),
            });
            let day = out.days.entry(start_day.clone()).or_insert_with(|| Day { date: start_day.clone(), ..Day::default() });
            day.sessions += 1.0;
            *out.hours.entry(start.with_timezone(&Local).hour()).or_insert(0.0) += 1.0;
        }
        for entry in kept {
            let Some(time) = entry.get("timestamp").and_then(Value::as_str).and_then(instant) else { continue };
            if from.is_some_and(|from| time < from) || before.is_some_and(|before| time >= before) {
                continue;
            }
            let date = local_day(time);
            if !agent && !out.days.contains_key(&date) {
                out.days.insert(date.clone(), Day { date: date.clone(), ..Day::default() });
            }
            if !agent {
                out.messages += 1.0;
                if let Some(day) = out.days.get_mut(&date) {
                    day.messages += 1.0;
                }
            }
            if entry.get("type").and_then(Value::as_str) != Some("assistant") {
                continue;
            }
            let message = entry.get("message");
            if let Some(content) = message.and_then(|message| message.get("content")).and_then(Value::as_array) {
                if let Some(day) = out.days.get_mut(&date) {
                    day.tool_calls += content.iter().filter(|block| block.get("type").and_then(Value::as_str) == Some("tool_use")).count() as f64;
                }
            }
            let Some(usage) = message.and_then(|message| message.get("usage")).filter(|usage| truthy(usage)) else { continue };
            let id = message.and_then(|message| message.get("id")).map(Value::to_string).unwrap_or_else(|| "undefined".into());
            let paused = (!seen_ids.contains(&id)).then(|| message.and_then(|message| message.get("pausedResponses"))).flatten();
            let usage = with_paused(usage, paused);
            seen_ids.insert(id);
            let model = message
                .and_then(|message| message.get("model"))
                .filter(|model| truthy(model))
                .map(|model| model.as_str().map_or_else(|| model.to_string(), str::to_string))
                .unwrap_or_else(|| "unknown".into());
            if model == SYNTHETIC_MODEL || prototype_name(&model) {
                continue;
            }
            let count = |field: &str| finite(usage.get(field)).unwrap_or(0.0);
            let (input, output, read, write) =
                (count("input_tokens"), count("output_tokens"), count("cache_read_input_tokens"), count("cache_creation_input_tokens"));
            let totals = out.usage.entry(model.clone()).or_default();
            totals.input += input;
            totals.output += output;
            totals.cache_read += read;
            totals.cache_creation += write;
            let sum = input + output + read + write;
            if sum > 0.0 {
                *out.tokens.entry(date).or_default().entry(model).or_insert(0.0) += sum;
            }
        }
    }
    out
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0 && !number.is_nan()),
        Value::String(text) => !text.is_empty(),
        _ => true,
    }
}

fn merge(cache: &Value, scan: &Scan, through: &str) -> Value {
    let mut days: IndexMap<String, Value> = IndexMap::new();
    for entry in cache["dailyActivity"].as_array().into_iter().flatten() {
        days.insert(entry["date"].as_str().unwrap_or_default().to_string(), entry.clone());
    }
    for day in scan.days.values() {
        match days.get_mut(&day.date) {
            Some(entry) => {
                for (key, add) in [("messageCount", day.messages), ("sessionCount", day.sessions), ("toolCallCount", day.tool_calls)] {
                    let base = entry.get(key).and_then(Value::as_f64).unwrap_or(0.0);
                    entry[key] = num(base + add);
                }
            }
            None => {
                days.insert(day.date.clone(), day_value(day));
            }
        }
    }
    let mut days: Vec<Value> = days.into_values().collect();
    days.sort_by(|a, b| a["date"].as_str().cmp(&b["date"].as_str()));

    let mut tokens: IndexMap<String, Map<String, Value>> = IndexMap::new();
    for entry in cache["dailyModelTokens"].as_array().into_iter().flatten() {
        tokens.insert(entry["date"].as_str().unwrap_or_default().to_string(), entry["tokensByModel"].as_object().cloned().unwrap_or_default());
    }
    for (date, models) in &scan.tokens {
        match tokens.get_mut(date) {
            Some(existing) => {
                for (model, count) in models {
                    let base = existing.get(model).and_then(Value::as_f64).filter(|value| *value != 0.0).unwrap_or(0.0);
                    existing.insert(model.clone(), num(base + count));
                }
            }
            None => {
                tokens.insert(date.clone(), models.iter().map(|(model, count)| (model.clone(), num(*count))).collect());
            }
        }
    }
    let mut tokens: Vec<Value> = tokens
        .into_iter()
        .map(|(date, models)| json!({"date": date, "tokensByModel": Value::Object(js_key_order(models))}))
        .collect();
    tokens.sort_by(|a, b| a["date"].as_str().cmp(&b["date"].as_str()));

    let mut usage = cache["modelUsage"].as_object().cloned().unwrap_or_default();
    for (model, add) in &scan.usage {
        let added = [add.input, add.output, add.cache_read, add.cache_creation, 0.0, 0.0, 0.0, 0.0];
        let entry = match usage.get(model) {
            Some(existing) if truthy(existing) => {
                let mut fields = Map::new();
                for (index, field) in USAGE_FIELDS.iter().enumerate() {
                    let base = existing.get(*field).and_then(Value::as_f64).unwrap_or(f64::NAN);
                    let value = if index >= 6 { base.max(added[index]) } else { base + added[index] };
                    fields.insert((*field).into(), num(value));
                }
                Value::Object(fields)
            }
            _ => usage_value(add),
        };
        usage.insert(model.clone(), entry);
    }

    let mut hours = cache["hourCounts"].as_object().cloned().unwrap_or_default();
    for (hour, add) in scan.hour_entries() {
        let key = hour.to_string();
        let base = hours.get(&key).and_then(Value::as_f64).filter(|value| *value != 0.0).unwrap_or(0.0);
        hours.insert(key, num(base + add));
    }

    let sessions = cache["totalSessions"].as_f64().unwrap_or(0.0) + scan.sessions.len() as f64;
    let messages = cache["totalMessages"].as_f64().unwrap_or(0.0) + scan.messages;
    let mut longest = cache.get("longestSession").cloned().filter(|value| !is_undefined(value)).unwrap_or(Value::Null);
    for session in &scan.sessions {
        if !truthy(&longest) || session.duration > longest.get("duration").and_then(Value::as_f64).unwrap_or(f64::NAN) {
            longest = session_value(session);
        }
    }
    let mut first = cache.get("firstSessionDate").cloned().filter(|value| !is_undefined(value)).unwrap_or(Value::Null);
    for session in &scan.sessions {
        if !truthy(&first) || first.as_str().is_some_and(|first| session.timestamp.as_str() < first) {
            first = Value::String(session.timestamp.clone());
        }
    }
    let mut out = Map::new();
    out.insert("version".into(), json!(VERSION));
    out.insert("lastComputedDate".into(), json!(through));
    out.insert("dailyActivity".into(), Value::Array(days));
    out.insert("dailyModelTokens".into(), Value::Array(tokens));
    out.insert("dailyModelTokensVersion".into(), cache.get("dailyModelTokensVersion").cloned().unwrap_or_else(undefined));
    out.insert("modelUsage".into(), Value::Object(usage));
    out.insert("totalSessions".into(), num(sessions));
    out.insert("totalMessages".into(), num(messages));
    out.insert("longestSession".into(), longest);
    out.insert("firstSessionDate".into(), first);
    out.insert("hourCounts".into(), Value::Object(js_key_order(hours)));
    Value::Object(out)
}

fn day_value(day: &Day) -> Value {
    json!({"date": day.date, "messageCount": num(day.messages), "sessionCount": num(day.sessions), "toolCallCount": num(day.tool_calls)})
}

fn usage_value(usage: &ScanUsage) -> Value {
    json!({
        "inputTokens": num(usage.input),
        "outputTokens": num(usage.output),
        "cacheReadInputTokens": num(usage.cache_read),
        "cacheCreationInputTokens": num(usage.cache_creation),
        "webSearchRequests": 0,
        "costUSD": 0,
        "contextWindow": 0,
        "maxOutputTokens": 0,
    })
}

fn session_value(session: &SessionStat) -> Value {
    json!({"sessionId": session.session_id, "duration": num(session.duration), "messageCount": num(session.messages), "timestamp": session.timestamp})
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Usage {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_creation: f64,
}

impl Usage {
    pub fn total(&self) -> f64 {
        self.input + self.output + self.cache_read + self.cache_creation
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Stats {
    pub total_sessions: f64,
    pub total_messages: f64,
    pub total_days: f64,
    pub active_days: usize,
    pub current_streak: u64,
    pub longest_streak: u64,
    pub daily_activity: Vec<Day>,
    pub daily_model_tokens: Vec<(String, IndexMap<String, f64>)>,
    pub longest_session: Option<f64>,
    pub model_usage: IndexMap<String, Usage>,
    pub peak_day: Option<String>,
    pub peak_hour: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Range {
    All,
    Week,
    Month,
}

impl Range {
    pub const ORDER: [Range; 3] = [Range::All, Range::Week, Range::Month];

    pub fn label(self) -> &'static str {
        match self {
            Range::All => "All time",
            Range::Week => "Last 7 days",
            Range::Month => "Last 30 days",
        }
    }

    pub fn next(self) -> Range {
        let at = Range::ORDER.iter().position(|range| *range == self).unwrap_or(0);
        Range::ORDER[(at + 1) % Range::ORDER.len()]
    }
}

fn day_span(days: &[Day]) -> f64 {
    let (Some(first), Some(last)) = (days.first(), days.last()) else { return 0.0 };
    match (utc_midnight(&first.date), utc_midnight(&last.date)) {
        (Some(first), Some(last)) => (last - first).num_milliseconds() as f64 / 86_400_000.0 + 1.0,
        _ => f64::NAN,
    }
}

fn streaks(days: &[Day], today: &str) -> (u64, u64) {
    if days.is_empty() {
        return (0, 0);
    }
    let set: HashSet<&str> = days.iter().map(|day| day.date.as_str()).collect();
    let mut current = 0;
    let mut cursor = today.to_string();
    while set.contains(cursor.as_str()) {
        current += 1;
        cursor = shift_day(&cursor, -1);
    }
    let mut sorted: Vec<&str> = set.into_iter().collect();
    sorted.sort_unstable();
    let mut longest = 0;
    let mut run = 1;
    for pair in sorted.windows(2) {
        let gap = match (utc_midnight(pair[0]), utc_midnight(pair[1])) {
            (Some(a), Some(b)) => ((b - a).num_milliseconds() as f64 / 86_400_000.0).round(),
            _ => f64::NAN,
        };
        if gap == 1.0 {
            run += 1;
        } else {
            longest = longest.max(run);
            run = 1;
        }
    }
    (current, longest.max(run))
}

fn peak_day(days: &[Day]) -> Option<String> {
    let mut best: Option<&Day> = None;
    for day in days {
        if best.is_none_or(|best| day.messages > best.messages) {
            best = Some(day);
        }
    }
    best.map(|day| day.date.clone())
}

fn usage_of(entry: &Value) -> Usage {
    let field = |key: &str| entry.get(key).and_then(Value::as_f64).unwrap_or(0.0);
    Usage {
        input: field("inputTokens"),
        output: field("outputTokens"),
        cache_read: field("cacheReadInputTokens"),
        cache_creation: field("cacheCreationInputTokens"),
    }
}

fn days_of(cache: &Value) -> Vec<Day> {
    cache["dailyActivity"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|entry| Day {
            date: entry["date"].as_str().unwrap_or_default().to_string(),
            messages: entry["messageCount"].as_f64().unwrap_or(0.0),
            sessions: entry["sessionCount"].as_f64().unwrap_or(0.0),
            tool_calls: entry["toolCallCount"].as_f64().unwrap_or(0.0),
        })
        .collect()
}

fn tokens_of(cache: &Value) -> Vec<(String, IndexMap<String, f64>)> {
    cache["dailyModelTokens"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|entry| {
            let models = entry["tokensByModel"]
                .as_object()
                .into_iter()
                .flatten()
                .map(|(model, count)| (model.clone(), count.as_f64().unwrap_or(0.0)))
                .collect();
            (entry["date"].as_str().unwrap_or_default().to_string(), models)
        })
        .collect()
}

fn all_time(cache: &Value, today: &Scan, today_local: &str) -> Stats {
    let merged = merge(cache, today, &utc_day(Utc::now()));
    let days = days_of(&merged);
    let mut hours: IndexMap<i64, f64> = IndexMap::new();
    for (hour, count) in cache["hourCounts"].as_object().into_iter().flatten() {
        if let Some(hour) = parse_int(hour) {
            hours.insert(hour, count.as_f64().unwrap_or(f64::NAN));
        }
    }
    for (hour, count) in today.hour_entries() {
        *hours.entry(i64::from(hour)).or_insert(0.0) += count;
    }
    let mut peak_hour: Option<(i64, f64)> = None;
    for (hour, count) in &hours {
        if peak_hour.is_none_or(|(_, best)| *count > best) {
            peak_hour = Some((*hour, *count));
        }
    }
    let (current_streak, longest_streak) = streaks(&days, today_local);
    Stats {
        total_sessions: merged["totalSessions"].as_f64().unwrap_or(0.0),
        total_messages: merged["totalMessages"].as_f64().unwrap_or(0.0),
        total_days: day_span(&days),
        active_days: days.len(),
        current_streak,
        longest_streak,
        peak_day: peak_day(&days),
        daily_model_tokens: tokens_of(&merged),
        longest_session: merged.get("longestSession").filter(|value| truthy(value)).and_then(|session| session.get("duration")).and_then(Value::as_f64),
        model_usage: merged["modelUsage"].as_object().into_iter().flatten().map(|(model, entry)| (model.clone(), usage_of(entry))).collect(),
        daily_activity: days,
        peak_hour: peak_hour.map(|(hour, _)| hour),
    }
}

fn ranged(scan: &Scan, today_local: &str) -> Stats {
    let days = scan.sorted_days();
    let mut longest: Option<&SessionStat> = None;
    for session in &scan.sessions {
        if longest.is_none_or(|longest| session.duration > longest.duration) {
            longest = Some(session);
        }
    }
    let mut peak_hour: Option<(u32, f64)> = None;
    for (hour, count) in scan.hour_entries() {
        if peak_hour.is_none_or(|(_, best)| count > best) {
            peak_hour = Some((hour, count));
        }
    }
    let (current_streak, longest_streak) = streaks(&days, today_local);
    Stats {
        total_sessions: scan.sessions.len() as f64,
        total_messages: scan.messages,
        total_days: day_span(&days),
        active_days: scan.days.len(),
        current_streak,
        longest_streak,
        peak_day: peak_day(&days),
        daily_model_tokens: scan.sorted_tokens(),
        longest_session: longest.map(|session| session.duration),
        model_usage: scan
            .usage
            .iter()
            .map(|(model, usage)| {
                (model.clone(), Usage { input: usage.input, output: usage.output, cache_read: usage.cache_read, cache_creation: usage.cache_creation })
            })
            .collect(),
        daily_activity: days,
        peak_hour: peak_hour.map(|(hour, _)| i64::from(hour)),
    }
}

static CACHE_LOCK: Mutex<()> = Mutex::new(());

fn all_time_stats(root: &Path, files: &[PathBuf], now: DateTime<Utc>) -> Stats {
    let today = utc_day(now);
    let cache = {
        let _guard = CACHE_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let mut cache = load(root);
        let yesterday = shift_day(&today, -1);
        let last = cache["lastComputedDate"].as_str().map(str::to_string);
        let ahead = last.as_deref().is_some_and(|last| last >= today.as_str() && last <= shift_day(&today, WATERMARK_SLACK).as_str());
        if ahead {
            log(&format!("Stats watermark {} is ahead of {today}; skipping the dailyModelTokens rebuild until the clock catches up", last.as_deref().unwrap_or_default()));
        }
        if finite(cache.get("dailyModelTokensVersion")).unwrap_or(0.0) < TOKENS_VERSION as f64 && !ahead {
            let through = match &last {
                Some(last) if yesterday.as_str() < last.as_str() => Some(yesterday.clone()),
                other => other.clone(),
            };
            let mut tokens = Value::Array(Vec::new());
            if let Some(through) = &through {
                log(&format!("Rebuilding stats dailyModelTokens through {through}"));
                let before = utc_midnight(&shift_day(through, 1));
                let rebuilt = scan(files, None, before);
                tokens = Value::Array(
                    rebuilt.sorted_tokens().into_iter().map(|(date, models)| {
                        let models: Map<String, Value> = models.into_iter().map(|(model, count)| (model, num(count))).collect();
                        json!({"date": date, "tokensByModel": Value::Object(js_key_order(models))})
                    }).collect(),
                );
            }
            cache["lastComputedDate"] = through.map_or(Value::Null, Value::String);
            cache["dailyModelTokens"] = tokens;
            cache["dailyModelTokensVersion"] = json!(TOKENS_VERSION);
            save(root, &cache);
        }
        match cache["lastComputedDate"].as_str().map(str::to_string) {
            None => {
                log("Stats cache empty, processing all historical data");
                let found = scan(files, None, utc_midnight(&today));
                if found.found() {
                    cache = merge(&cache, &found, &yesterday);
                    save(root, &cache);
                }
            }
            Some(last) if last < yesterday => {
                let start = shift_day(&last, 1);
                log(&format!("Stats cache stale ({last}), processing {start} to {yesterday}"));
                let found = scan(files, utc_midnight(&start), utc_midnight(&today));
                if found.found() {
                    cache = merge(&cache, &found, &yesterday);
                } else {
                    cache["lastComputedDate"] = json!(yesterday);
                }
                save(root, &cache);
            }
            Some(_) => {}
        }
        cache
    };
    let found = scan(files, utc_midnight(&today), utc_midnight(&shift_day(&today, 1)));
    all_time(&cache, &found, &local_day(now))
}

pub(super) fn load_stats(range: Range) -> Result<Stats, String> {
    let root = crate::config::config_dir();
    let files = transcripts(&root)?;
    if files.is_empty() {
        return Ok(Stats::default());
    }
    let now = Utc::now();
    match range {
        Range::All => Ok(all_time_stats(&root, &files, now)),
        Range::Week | Range::Month => {
            let days = if range == Range::Week { 7 } else { 30 };
            let start = Local::now().date_naive() - chrono::Duration::days(days - 1);
            let from = start.and_hms_opt(0, 0, 0).and_then(|time| Local.from_local_datetime(&time).earliest()).map(|time| time.with_timezone(&Utc));
            Ok(ranged(&scan(&files, from, None), &local_day(now)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(value: Value) -> String {
        format!("{value}\n")
    }

    #[test]
    fn a_scan_counts_sessions_messages_tools_and_tokens_by_local_day() {
        let dir = std::env::temp_dir().join(format!("stats-scan-{}", uuid::Uuid::new_v4().simple()));
        let project = dir.join("projects").join("-repo");
        std::fs::create_dir_all(project.join("s1").join("subagents")).unwrap();
        let start = Local.with_ymd_and_hms(2026, 3, 4, 10, 0, 0).unwrap().with_timezone(&Utc);
        let at = |minutes: i64| (start + chrono::Duration::minutes(minutes)).to_rfc3339();
        let main = [
            line(json!({"type": "user", "timestamp": at(0)})),
            line(json!({"type": "assistant", "timestamp": at(5), "message": {"id": "m1", "model": "claude-opus-4-5", "content": [{"type": "tool_use"}, {"type": "text"}],
                "usage": {"input_tokens": 10, "output_tokens": 5, "cache_read_input_tokens": 1, "cache_creation_input_tokens": 0},
                "pausedResponses": [{"usage": {"input_tokens": 100}}]}})),
            line(json!({"type": "assistant", "timestamp": at(6), "isSidechain": true, "message": {"id": "m2", "model": "claude-opus-4-5", "usage": {"input_tokens": 999}}})),
            "not json\n".to_string(),
            line(json!({"type": "summary", "timestamp": at(7)})),
            line(json!({"type": "assistant", "timestamp": at(30), "message": {"id": "m3", "model": "<synthetic>", "usage": {"input_tokens": 50}}})),
        ]
        .concat();
        std::fs::write(project.join("s1.jsonl"), main).unwrap();
        std::fs::write(
            project.join("s1").join("subagents").join("agent-a.jsonl"),
            line(json!({"type": "assistant", "timestamp": at(10), "message": {"id": "a1", "model": "claude-haiku-4-5", "content": [{"type": "tool_use"}], "usage": {"output_tokens": 7}}})),
        )
        .unwrap();

        let files = transcripts(&dir).unwrap();
        assert_eq!(files.len(), 2);
        let found = scan(&files, None, None);
        let date = local_day(start);
        assert_eq!(found.sessions, vec![SessionStat { session_id: "s1".into(), duration: 1_800_000.0, messages: 3.0, timestamp: at(0) }]);
        assert_eq!(found.days.get(&date), Some(&Day { date: date.clone(), messages: 3.0, sessions: 1.0, tool_calls: 2.0 }));
        assert_eq!(found.messages, 3.0);
        assert_eq!(found.usage["claude-opus-4-5"], ScanUsage { input: 110.0, output: 5.0, cache_read: 1.0, cache_creation: 0.0 });
        assert_eq!(found.usage["claude-haiku-4-5"].output, 7.0);
        assert!(!found.usage.contains_key(SYNTHETIC_MODEL));
        assert_eq!(found.tokens[&date].get("claude-opus-4-5"), Some(&116.0));
        assert_eq!(found.hours.get(&start.with_timezone(&Local).hour()), Some(&1.0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn r_steps_through_all_time_7_and_30_days_and_a_range_drops_earlier_days() {
        let steps: Vec<&str> = std::iter::successors(Some(Range::All), |range| Some(range.next())).take(4).map(Range::label).collect();
        assert_eq!(steps, ["All time", "Last 7 days", "Last 30 days", "All time"]);

        let dir = std::env::temp_dir().join(format!("stats-range-{}", uuid::Uuid::new_v4().simple()));
        let project = dir.join("projects").join("-repo");
        std::fs::create_dir_all(&project).unwrap();
        let day = |d: u32| Local.with_ymd_and_hms(2026, 3, d, 10, 0, 0).unwrap().with_timezone(&Utc);
        let old = [line(json!({"type": "user", "timestamp": day(1).to_rfc3339()})), line(json!({"type": "user", "timestamp": day(1).to_rfc3339()}))].concat();
        std::fs::write(project.join("old.jsonl"), old).unwrap();
        std::fs::write(project.join("new.jsonl"), line(json!({"type": "user", "timestamp": day(10).to_rfc3339()}))).unwrap();
        let files = transcripts(&dir).unwrap();
        let from = Local.with_ymd_and_hms(2026, 3, 4, 0, 0, 0).unwrap().with_timezone(&Utc);
        let found = scan(&files, Some(from), None);
        assert_eq!(found.messages, 1.0);
        assert_eq!(found.days.keys().cloned().collect::<Vec<_>>(), vec![local_day(day(10))]);
        assert_eq!(found.sessions.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cache_is_cleaned_and_written_with_the_reference_key_order() {
        let cache = json!({
            "version": 5,
            "lastComputedDate": "2026-02-30",
            "dailyActivity": [{"date": "2026-01-02", "messageCount": 3, "sessionCount": 1, "toolCallCount": "x"}, {"date": "nope"}],
            "dailyModelTokens": [{"date": "2026-01-03", "tokensByModel": {"m": 4, "toString": 1}}],
            "modelUsage": {"m": {"extra": true, "inputTokens": 2.5}},
            "totalSessions": 1,
            "totalMessages": 3,
            "hourCounts": {"10": 2, "9": 1, " 7x": 4},
        });
        let clean = sanitize(&cache);
        assert_eq!(clean["lastComputedDate"], "2026-01-03");
        assert_eq!(clean["dailyActivity"], json!([{"date": "2026-01-02", "messageCount": 3, "sessionCount": 1, "toolCallCount": 0}]));
        assert_eq!(clean["dailyModelTokens"], json!([{"date": "2026-01-03", "tokensByModel": {"m": 4}}]));
        assert_eq!(clean["hourCounts"], json!({"7": 4, "9": 1, "10": 2}));
        let text = cache_text(&clean);
        assert!(text.starts_with("{\n  \"version\": 5,\n  \"lastComputedDate\": \"2026-01-03\",\n  \"firstSessionDate\": null,\n  \"dailyModelTokens\""));
        assert!(text.contains("\"modelUsage\": {\n    \"m\": {\n      \"extra\": true,\n      \"inputTokens\": 2.5,\n      \"outputTokens\": 0,"));
        assert!(text.ends_with("\"longestSession\": null,\n  \"shotDistribution\": {}\n}"));
    }

    #[test]
    fn merging_adds_days_models_and_hours_and_keeps_the_longest_session() {
        let cache = sanitize(&json!({
            "version": 5, "lastComputedDate": "2026-01-01", "totalSessions": 2, "totalMessages": 10,
            "dailyActivity": [{"date": "2026-01-01", "messageCount": 10, "sessionCount": 2, "toolCallCount": 1}],
            "dailyModelTokens": [], "modelUsage": {"m": {"inputTokens": 1, "contextWindow": 9}},
            "hourCounts": {"5": 1}, "longestSession": {"sessionId": "a", "timestamp": "2026-01-01T00:00:00Z", "duration": 60000, "messageCount": 4},
        }));
        let mut found = Scan::default();
        found.days.insert("2026-01-02".into(), Day { date: "2026-01-02".into(), messages: 4.0, sessions: 1.0, tool_calls: 0.0 });
        found.usage.insert("m".into(), ScanUsage { input: 2.0, ..ScanUsage::default() });
        found.hours.insert(5, 2.0);
        found.sessions.push(SessionStat { session_id: "b".into(), duration: 120_000.0, messages: 4.0, timestamp: "2026-01-02T00:00:00Z".into() });
        found.messages = 4.0;
        let merged = merge(&cache, &found, "2026-01-02");
        assert_eq!(merged["totalSessions"], 3);
        assert_eq!(merged["totalMessages"], 14);
        assert_eq!(merged["dailyActivity"].as_array().unwrap().len(), 2);
        assert_eq!(merged["modelUsage"]["m"]["inputTokens"], 3);
        assert_eq!(merged["modelUsage"]["m"]["contextWindow"], 9);
        assert_eq!(merged["hourCounts"], json!({"5": 3}));
        assert_eq!(merged["longestSession"]["sessionId"], "b");
        assert_eq!(merged["firstSessionDate"], "2026-01-02T00:00:00Z");
    }

    #[test]
    fn streaks_count_back_from_today_and_find_the_longest_run() {
        let days: Vec<Day> = ["2026-01-01", "2026-01-02", "2026-01-03", "2026-01-05", "2026-01-06"]
            .iter()
            .map(|date| Day { date: (*date).into(), ..Day::default() })
            .collect();
        assert_eq!(streaks(&days, "2026-01-06"), (2, 3));
        assert_eq!(streaks(&days, "2026-01-07"), (0, 3));
        assert_eq!(day_span(&days), 6.0);
    }
}
