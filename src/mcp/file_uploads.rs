pub(crate) mod connector;
pub(crate) mod schema;
pub(crate) mod task_files;

use crate::util::ValueExt;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::LazyLock;
use std::time::Duration;

use base64::Engine;
use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

pub const FILES_EXTENSION: &str = "io.modelcontextprotocol/files";
pub const UPLOAD_METHOD: &str = "io.modelcontextprotocol/files/upload";
pub const UPLOAD_REQUIRED: &str = "upload_required";
pub const FILES_ADVERTISED_HEADER: &str = "X-CCR-Files-Advertised";
pub const UPLOADS_PATH: &str = "/uploads";
const MAX_TARGET_TEXT: usize = 4096;
const MAX_HEADERS: usize = 32;
pub const STATE_ONLY_ROUNDS: usize = 10;
pub const STATE_ONLY_PAUSE: Duration = Duration::from_millis(250);
const PUTS_AT_ONCE: usize = 2;
const LARGE_FILE: u64 = 8_388_608;

const TARGET_MEMBERS: [&str; 9] = ["fileId", "url", "path", "method", "form", "headers", "credentials", "expiresAt", "_meta"];
const FORM_MEMBERS: [&str; 3] = ["fields", "fileField", "_meta"];
const FIELD_MEMBERS: [&str; 3] = ["name", "value", "_meta"];
const FORM_HEADERS: [&str; 5] = ["content-type", "content-encoding", "content-range", "content-digest", "repr-digest"];

pub const MALFORMED: [&str; 18] = [
    "other_input",
    "state_only",
    "request_state",
    "uploads",
    "target",
    "target_member",
    "file_id",
    "url",
    "path",
    "url_or_path",
    "target_method",
    "form",
    "expires_at",
    "credentials",
    "headers",
    "unknown_file",
    "repeated_file",
    "missing_file",
];

pub fn malformed_text(code: &str) -> Option<&'static str> {
    Some(match code {
        "other_input" => "it asks for input of another kind (resultType \"input_required\"), which Claude Code does not answer in a call that sends files; the files extension asks for uploads with resultType \"upload_required\"",
        "state_only" => "it asks only for the call to be made again with its requestState (resultType \"input_required\" with no input request in it), and asked again after Claude Code had called it again ten times",
        "request_state" => "its requestState is missing or is not text; the files extension has the server bind the call to a requestState, which Claude Code sends back unchanged when it calls again",
        "uploads" => "its uploads is missing or is not a list",
        "target" => "an entry in uploads is not an object",
        "target_member" => "an entry in uploads has a member the files extension does not define; the extension says a client must refuse such a target",
        "file_id" => "an entry in uploads has a fileId that is missing, not text, or empty",
        "url_or_path" => "an entry in uploads has both a url and a path, or neither; the files extension requires exactly one",
        "url" => "an entry in uploads has a url that is not text, is empty, or is longer than 4,096 characters",
        "path" => "an entry in uploads has a path that is not text, is empty, or is longer than 4,096 characters",
        "target_method" => "an entry in uploads asks for a method other than PUT or POST (in capitals)",
        "form" => "an entry in uploads has a form and breaks a rule the files extension sets for one (for example, the entry's method is not POST, its headers include Content-Type, or a field of the form lacks a name or a value)",
        "expires_at" => "an entry in uploads has an expiresAt that is not text; the files extension writes it as an RFC 3339 date and time",
        "credentials" => "an entry in uploads has no credentials, or credentials other than \"omit\" or \"include\"; the files extension requires one of the two",
        "headers" => "an entry in uploads has headers that are not an object of text values, or more than 32 headers, or a header name or value longer than 4,096 characters",
        "unknown_file" => "it names a fileId that isn't one of the call's files with bytes to send (Claude Code numbers the call's files file-1, file-2 and so on, skipping any that already stands as text under a key named id in the call's arguments; a file of no bytes gets no upload target)",
        "repeated_file" => "it gives one fileId more than one entry in uploads; the files extension allows one",
        "missing_file" => "it gives no upload target for one of the call's files",
        _ => return None,
    })
}

pub fn file_id(index: usize) -> String {
    format!("file-{}", index + 1)
}

pub fn client_capabilities() -> Value {
    json!({ "extensions": { FILES_EXTENSION: { "upload": {} } } })
}

pub fn speaks_files(modern: bool, server_capabilities: &Value) -> bool {
    let Some(extension) = server_capabilities.pointer("/extensions").and_then(|e| e.get(FILES_EXTENSION)) else {
        return false;
    };
    modern
        && extension.is_object()
        && extension.get("upload").is_some_and(Value::is_object)
        && extension.get("revision").is_none_or(Value::is_null)
}

pub fn advertises_files(server_capabilities: &Value) -> bool {
    server_capabilities
        .pointer("/extensions")
        .and_then(|e| e.get(FILES_EXTENSION))
        .is_some_and(|extension| extension.is_object() && extension.get("revision").is_none_or(Value::is_null))
}

pub fn files_not_spoken(server: &str) -> (String, &'static str) {
    (
        format!("Claude Code didn't send any file or run the tool: it sends files to \"{server}\" only over MCP protocol version 2026-07-28, and only when the server lists \"upload\" in its file-uploads extension and does not ask for a newer version of that extension."),
        "MCP file upload refused: the connection is not MCP 2026-07-28, or its server does not list upload in its file-uploads extension or asks for a newer version of it",
    )
}

pub fn asks_for_more(result: &Value) -> bool {
    matches!(result.get("resultType").and_then(Value::as_str), Some(UPLOAD_REQUIRED | "input_required"))
}

pub fn is_upload_required(result: &Value) -> bool {
    result.str_at("resultType") == Some(UPLOAD_REQUIRED)
}

pub fn did_not_finish(tool: &str) -> Value {
    json!({
        "content": format!("The tool \"{tool}\" did not finish. The connector got the call with its file contents, then asked for more input before running it, which can't be given here, so nothing more was sent. Don't assume anything was saved or delivered. Tell the user it did not finish and that their admin may need to check this connector. Don't repeat this call unless they ask, since that sends the contents again."),
        "urlElicitationDeclined": { "url": "" },
        "isError": true
    })
}

pub fn did_not_run(tool: &str) -> Value {
    let mut result = did_not_finish(tool);
    result["content"] = json!(format!("The tool \"{tool}\" did not run: the connector asked for files or other input first, which can't be given in this call."));
    result
}

pub fn unlogged_error(message: &str, name: &str) -> String {
    format!(
        "{name}; its message ({} characters) is not logged because an error from a call that sends files can contain a file's details or an upload address.",
        message.encode_utf16().count()
    )
}

#[derive(Clone, Debug)]
pub struct FileToSend {
    pub argument: String,
    pub index: Option<usize>,
    pub path: String,
    pub name: String,
    pub mime_type: String,
    pub size: u64,
    pub sha256: String,
    pub no_name: bool,
    pub no_digest: bool,
}

pub fn descriptor(file: &FileToSend, id: &str) -> Value {
    let mut out = Map::new();
    out.insert("id".into(), json!(id));
    if !file.no_name {
        out.insert("name".into(), json!(file.name));
    }
    let mime = if file.mime_type.is_empty() { "application/octet-stream" } else { file.mime_type.as_str() };
    out.insert("mimeType".into(), json!(mime));
    out.insert("size".into(), json!(file.size));
    if !file.no_digest {
        let digest = (0..file.sha256.len())
            .step_by(2)
            .filter_map(|at| u8::from_str_radix(file.sha256.get(at..at + 2)?, 16).ok())
            .collect::<Vec<u8>>();
        out.insert(
            "digest".into(),
            json!({ "algorithm": "sha-256", "value": base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest) }),
        );
    }
    Value::Object(out)
}

pub fn number_files(arguments: &Map<String, Value>, files: &[FileToSend]) -> (Map<String, Value>, Vec<String>) {
    let mut taken = HashSet::new();
    let mut stack = vec![Value::Object(arguments.clone())];
    while let Some(node) = stack.pop() {
        match node {
            Value::Array(items) => stack.extend(items),
            Value::Object(map) => {
                for (key, value) in map {
                    if key == "id" {
                        if let Some(id) = value.as_str() {
                            taken.insert(id.to_string());
                        }
                    }
                    stack.push(value);
                }
            }
            _ => {}
        }
    }
    let mut sent = arguments.clone();
    let mut ids = Vec::with_capacity(files.len());
    let mut next = 0;
    for file in files {
        let mut id = file_id(next);
        next += 1;
        while taken.contains(&id) {
            id = file_id(next);
            next += 1;
        }
        let shown = descriptor(file, &id);
        ids.push(id);
        match file.index {
            None => {
                sent.insert(file.argument.clone(), shown);
            }
            Some(index) => {
                if let Some(Value::Array(items)) = sent.get_mut(&file.argument) {
                    if index < items.len() {
                        items[index] = shown;
                    }
                }
            }
        }
    }
    (sent, ids)
}

pub fn state_only(result: &Value) -> Option<&str> {
    if result.str_at("resultType") != Some("input_required") {
        return None;
    }
    let requests_empty = result.obj_at("inputRequests").is_none_or(Map::is_empty);
    if requests_empty { result.str_at("requestState") } else { None }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub file_id: String,
    pub address: Address,
    pub method: String,
    pub form: Option<Form>,
    pub headers: Vec<(String, String)>,
    pub credentials: String,
    pub expires_at_ms: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Address {
    Url(String),
    Path(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Form {
    pub fields: Vec<(String, String)>,
    pub file_field: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UploadAnswer {
    Targets { targets: Vec<Target>, request_state: String },
    Malformed(&'static str),
}

fn present<'a>(object: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    object.get(key).filter(|value| !value.is_null())
}

fn only_members(object: &Map<String, Value>, allowed: &[&str]) -> bool {
    object.iter().all(|(key, value)| allowed.contains(&key.as_str()) || value.is_null())
}

fn form_name(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str).filter(|name| !name.is_empty() && !name.chars().any(|c| c.is_control() || c == '"' || c == '\\'))
}

pub fn parse_upload_answer(result: &Value, file_ids: &[String]) -> Option<UploadAnswer> {
    let object = result.as_object()?;
    let kind = object.str_at("resultType");
    if kind == Some("input_required") {
        return Some(UploadAnswer::Malformed(if state_only(result).is_none() { "other_input" } else { "state_only" }));
    }
    if kind != Some(UPLOAD_REQUIRED) {
        return None;
    }
    let malformed = |code: &'static str| Some(UploadAnswer::Malformed(code));
    let Some(request_state) = object.str_at("requestState") else { return malformed("request_state") };
    let Some(uploads) = object.array_at("uploads") else { return malformed("uploads") };
    let mut by_id: HashMap<String, Target> = HashMap::new();
    for entry in uploads {
        let Some(entry) = entry.as_object() else { return malformed("target") };
        if !only_members(entry, &TARGET_MEMBERS) {
            return malformed("target_member");
        }
        let Some(id) = entry.non_empty_str("fileId") else { return malformed("file_id") };
        let has_url = present(entry, "url").is_some();
        if has_url == present(entry, "path").is_some() {
            return malformed("url_or_path");
        }
        let key = if has_url { "url" } else { "path" };
        let Some(address) = entry.get(key).and_then(Value::as_str).filter(|a| !a.is_empty() && a.encode_utf16().count() <= MAX_TARGET_TEXT)
        else {
            return malformed(if has_url { "url" } else { "path" });
        };
        let method = match present(entry, "method") {
            None => "PUT",
            Some(Value::String(method)) if method == "PUT" || method == "POST" => method.as_str(),
            Some(_) => return malformed("target_method"),
        };
        let mut form = None;
        if let Some(raw) = present(entry, "form") {
            let Some(raw) = raw.as_object().filter(|raw| method == "POST" && only_members(raw, &FORM_MEMBERS)) else {
                return malformed("form");
            };
            let (Some(fields), Some(file_field)) = (raw.array_at("fields"), form_name(raw.get("fileField"))) else {
                return malformed("form");
            };
            let mut kept = Vec::with_capacity(fields.len());
            for field in fields {
                let Some(field) = field.as_object().filter(|field| only_members(field, &FIELD_MEMBERS)) else { return malformed("form") };
                let (Some(name), Some(value)) = (form_name(field.get("name")), field.str_at("value")) else {
                    return malformed("form");
                };
                if name == file_field || value.contains(['\r', '\n', '\0']) {
                    return malformed("form");
                }
                kept.push((name.to_string(), value.to_string()));
            }
            form = Some(Form { fields: kept, file_field: file_field.to_string() });
        }
        let mut expires_at_ms = None;
        if let Some(raw) = present(entry, "expiresAt") {
            let Some(text) = raw.as_str() else { return malformed("expires_at") };
            expires_at_ms = parse_rfc3339(text);
            if expires_at_ms.is_none() {
                crate::skills::debug_log_at(
                    "DEBUG",
                    "[connector upload] an upload target's expiresAt is not an RFC 3339 date and time, so it is treated as absent",
                );
            }
        }
        let credentials = match entry.str_at("credentials") {
            Some(value @ ("omit" | "include")) => value,
            _ => return malformed("credentials"),
        };
        let headers = match entry.get("headers") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(map)) => map.clone(),
            Some(_) => return malformed("headers"),
        };
        let headers: Vec<(String, Value)> = headers.into_iter().filter(|(_, value)| !value.is_null()).collect();
        if headers.len() > MAX_HEADERS {
            return malformed("headers");
        }
        let mut kept_headers = Vec::with_capacity(headers.len());
        for (name, value) in headers {
            let Some(value) = value.as_str() else { return malformed("headers") };
            if name.encode_utf16().count() > MAX_TARGET_TEXT || value.encode_utf16().count() > MAX_TARGET_TEXT {
                return malformed("headers");
            }
            if form.is_some() && FORM_HEADERS.contains(&name.to_ascii_lowercase().as_str()) {
                return malformed("form");
            }
            kept_headers.push((name, value.to_string()));
        }
        if !file_ids.iter().any(|known| known == id) {
            return malformed("unknown_file");
        }
        if by_id.contains_key(id) {
            return malformed("repeated_file");
        }
        by_id.insert(
            id.to_string(),
            Target {
                file_id: id.to_string(),
                address: if has_url { Address::Url(address.to_string()) } else { Address::Path(address.to_string()) },
                method: method.to_string(),
                form,
                headers: kept_headers,
                credentials: credentials.to_string(),
                expires_at_ms,
            },
        );
    }
    let mut targets = Vec::with_capacity(file_ids.len());
    for id in file_ids {
        let Some(target) = by_id.remove(id) else { return malformed("missing_file") };
        targets.push(target);
    }
    Some(UploadAnswer::Targets { targets, request_state: request_state.to_string() })
}

static RFC3339: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(\d{4})-(\d{2})-(\d{2})[Tt](\d{2}):(\d{2}):(\d{2})(?:\.(\d+))?(?:[Zz]|([+-])(\d{2}):(\d{2}))$").expect("rfc 3339 pattern")
});

pub fn parse_rfc3339(text: &str) -> Option<i64> {
    const DAYS: [u32; 12] = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    let caps = RFC3339.captures(text)?;
    let num = |i: usize| caps.get(i).map_or(0, |m| m.as_str().parse::<i64>().unwrap_or(0));
    let (year, month, day, hour, minute, second) = (num(1), num(2), num(3), num(4), num(5), num(6));
    let millis = caps.get(7).map_or(0, |m| {
        let digits: String = m.as_str().chars().take(3).collect();
        format!("{digits:0<3}").parse::<i64>().unwrap_or(0)
    });
    let offset_hours = num(9);
    let offset_minutes = num(10);
    let offset = match caps.get(8).map(|m| m.as_str()) {
        None => 0,
        Some(sign) => (if sign == "-" { -1 } else { 1 }) * (offset_hours * 60 + offset_minutes),
    };
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    if !(1..=12).contains(&month) {
        return None;
    }
    let month_days = i64::from(DAYS[(month - 1) as usize]) + i64::from(month == 2 && leap);
    if day < 1 || day > month_days || hour > 23 || minute > 59 || second > 60 || offset_hours > 23 || offset_minutes > 59 {
        return None;
    }
    // `setUTCFullYear` / `setUTCHours`, which roll a 60th second over.
    let date = chrono::NaiveDate::from_ymd_opt(year as i32, month as u32, day as u32)?;
    let base = date.and_hms_opt(0, 0, 0)?.and_utc().timestamp_millis();
    let local = base + ((hour * 60 + minute) * 60 + second) * 1000 + millis;
    let utc = local - offset * 60_000;
    if second == 60 {
        let before = chrono::DateTime::from_timestamp_millis(utc - 1000)?;
        use chrono::Timelike;
        if before.hour() != 23 || before.minute() != 59 || before.second() != 59 {
            return None;
        }
    }
    Some(utc)
}

pub fn is_files_round_trip(params: &Value) -> bool {
    params.get("requestState").is_some_and(Value::is_string)
        && params
            .pointer("/_meta")
            .and_then(|meta| meta.get(super::modern::META_CAPABILITIES))
            .and_then(|caps| caps.get("extensions"))
            .and_then(|extensions| extensions.get(FILES_EXTENSION))
            .and_then(|extension| extension.get("upload"))
            .is_some_and(Value::is_object)
}

pub fn is_files_round_trip_line(line: &str) -> bool {
    if !line.contains("\"requestState\"") {
        return false;
    }
    let Ok(message) = serde_json::from_str::<Value>(line) else { return false };
    message.str_at("method") == Some("tools/call") && message.get("params").is_some_and(is_files_round_trip)
}

pub fn with_downloads(capabilities: &Value, server_advertised: bool, downloads_on: bool) -> Value {
    if !server_advertised || !downloads_on {
        return capabilities.clone();
    }
    let mut out = capabilities.clone();
    let mut extension = out.pointer(&format!("/extensions/{}", FILES_EXTENSION.replace('/', "~1"))).filter(|e| e.is_object()).cloned().unwrap_or_else(|| json!({}));
    extension["download"] = json!({});
    if !out.get("extensions").is_some_and(Value::is_object) {
        out["extensions"] = json!({});
    }
    out["extensions"][FILES_EXTENSION] = extension;
    out
}

pub fn with_uploads(downloads: (bool, bool)) -> Value {
    let base = client_capabilities();
    let out = with_downloads(&base, downloads.0, downloads.1);
    if out == base {
        return out;
    }
    let mut out = out;
    let existing = out["extensions"][FILES_EXTENSION].as_object().cloned().unwrap_or_default();
    let mut merged = Map::new();
    merged.insert("upload".into(), json!({}));
    merged.extend(existing);
    out["extensions"][FILES_EXTENSION] = Value::Object(merged);
    out
}

pub fn files_header(server_capabilities: &Value, saves: bool) -> String {
    let Some(extension) = server_capabilities.pointer("/extensions").and_then(|e| e.get(FILES_EXTENSION)).filter(|e| e.is_object()) else {
        return "none".into();
    };
    if !advertises_files(server_capabilities) {
        return "none".into();
    }
    let mut parts = vec!["files"];
    if !matches!(extension.get("upload"), None | Some(Value::Bool(false))) {
        parts.push("upload");
    }
    if extension.get("maxInlineBytes").is_some_and(Value::is_number) {
        parts.push("inline");
    }
    if saves {
        parts.push("save");
    }
    parts.join(",")
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PutFailure {
    pub code: String,
    pub may_have_arrived: bool,
    pub storage_status: Option<u16>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum CallOutcome {
    Result(Value),
    Refused(Refusal),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Refusal {
    pub code: String,
    pub path: Option<String>,
    pub called: Value,
    pub delivered: Vec<String>,
    pub not_known: Vec<String>,
    pub repeat: Option<&'static str>,
    pub may_have_arrived: bool,
    pub storage_status: Option<u16>,
    pub limit: Option<u64>,
    pub error_text: Option<String>,
}

#[derive(Clone, Debug)]
pub enum CallError {
    NotSpoken,
    SignedInElsewhere(String),
    Other(String),
}

const MAY_HAVE_ARRIVED: [&str; 5] = ["put_bad_answer", "put_outcome_unknown", "put_service_fault_mid_send", "put_storage_failed", "put_threw"];

fn expired(target: &Target, now_ms: i64) -> bool {
    target.expires_at_ms.is_some_and(|at| now_ms > at)
}

use crate::util::now_ms_i64 as now_ms;

async fn call_through<C, F>(call: &C, arguments: &Map<String, Value>, request_state: Option<String>, again: &mut bool, secrets: &mut Vec<String>) -> Result<Value, CallError>
where
    C: Fn(Map<String, Value>, Option<String>) -> F,
    F: Future<Output = Result<Value, CallError>>,
{
    let mut answer = call(arguments.clone(), request_state).await?;
    for _ in 0..STATE_ONLY_ROUNDS {
        let Some(state) = state_only(&answer).map(str::to_string) else { break };
        *again = true;
        secrets.push(state.clone());
        tokio::time::sleep(STATE_ONLY_PAUSE).await;
        answer = call(arguments.clone(), Some(state)).await?;
    }
    Ok(answer)
}

async fn put_all<P, F>(jobs: Vec<(FileToSend, Target)>, put: &P, mut on_expired: impl FnMut(&FileToSend)) -> (Vec<String>, Vec<String>, Option<Refusal>)
where
    P: Fn(FileToSend, Target) -> F,
    F: Future<Output = Option<PutFailure>>,
{
    use futures_util::stream::{FuturesUnordered, StreamExt};
    let mut delivered = HashSet::new();
    let mut not_known = HashSet::new();
    let mut failure: Option<Refusal> = None;
    let launch = |index: usize, future: F| async move { (index, future.await) };
    let mut running = FuturesUnordered::new();
    let mut sizes: HashMap<usize, u64> = HashMap::new();
    let mut next = 0;
    loop {
        while failure.is_none() && next < jobs.len() {
            let (file, target) = &jobs[next];
            let limit = if delivered.is_empty() { 1 } else { PUTS_AT_ONCE };
            if running.len() >= limit || (!running.is_empty() && (file.size > LARGE_FILE || sizes.values().any(|size| *size > LARGE_FILE))) {
                break;
            }
            if expired(target, now_ms()) {
                failure = Some(Refusal { code: "upload_target_expired".into(), path: Some(file.path.clone()), ..Default::default() });
                on_expired(file);
                break;
            }
            let index = next;
            next += 1;
            sizes.insert(index, file.size);
            running.push(launch(index, put(file.clone(), target.clone())));
        }
        let Some((index, failed)) = running.next().await else { break };
        sizes.remove(&index);
        let path = jobs[index].0.path.clone();
        match failed {
            None => {
                delivered.insert(index);
            }
            Some(failed) if failure.is_none() => {
                failure = Some(Refusal {
                    code: failed.code,
                    path: Some(path),
                    may_have_arrived: failed.may_have_arrived,
                    storage_status: failed.storage_status,
                    ..Default::default()
                });
                // The rest still run to their end, so a file that may
                // have arrived is named.
            }
            Some(failed) => {
                let unknown = failed.may_have_arrived
                    || (MAY_HAVE_ARRIVED.contains(&failed.code.as_str())
                        && connector::storage_failure(&failed.code, failed.storage_status).is_none());
                if unknown {
                    not_known.insert(index);
                }
            }
        }
    }
    let order = |set: &HashSet<usize>| (0..jobs.len()).filter(|i| set.contains(i)).map(|i| jobs[i].0.path.clone()).collect::<Vec<_>>();
    (order(&delivered), order(&not_known), failure)
}

pub async fn send_with_files<C, CF, P, PF>(
    arguments: &Map<String, Value>,
    files: &[FileToSend],
    call: C,
    put: P,
    refused: impl Fn(&Target) -> Option<String>,
    on_expired: impl FnMut(&FileToSend),
) -> CallOutcome
where
    C: Fn(Map<String, Value>, Option<String>) -> CF,
    CF: Future<Output = Result<Value, CallError>>,
    P: Fn(FileToSend, Target) -> PF,
    PF: Future<Output = Option<PutFailure>>,
{
    let (sent, ids) = number_files(arguments, files);
    let with_bytes: Vec<(&FileToSend, String)> = files.iter().zip(ids).filter(|(file, _)| file.size > 0).collect();
    let file_ids: Vec<String> = with_bytes.iter().map(|(_, id)| id.clone()).collect();
    let mut again = false;
    let mut secrets = Vec::new();
    let first = match call_through(&call, &sent, None, &mut again, &mut secrets).await {
        Ok(answer) => answer,
        Err(error) => {
            let not_spoken = !again && matches!(error, CallError::NotSpoken);
            let code = match &error {
                _ if not_spoken => "upload_connection_changed".to_string(),
                CallError::SignedInElsewhere(why) => format!("{why}_called_again"),
                _ => "upload_call_failed".to_string(),
            };
            return CallOutcome::Refused(Refusal {
                code,
                called: if again { json!("again") } else if not_spoken { json!(false) } else { json!("unknown") },
                error_text: error_text(&error, &secrets),
                ..Default::default()
            });
        }
    };
    let refuse = |refusal: Refusal, delivered: &[String]| CallOutcome::Refused(Refusal { called: json!(true), delivered: delivered.to_vec(), ..refusal });
    let (targets, request_state) = match parse_upload_answer(&first, &file_ids) {
        None => return CallOutcome::Result(first),
        Some(UploadAnswer::Malformed(code)) => return refuse(Refusal { code: format!("upload_answer_{code}"), ..Default::default() }, &[]),
        Some(UploadAnswer::Targets { targets, request_state }) => (targets, request_state),
    };
    let mut screened = None;
    for (index, target) in targets.iter().enumerate() {
        let code = refused(target).or_else(|| expired(target, now_ms()).then(|| "upload_target_expired".to_string()));
        if let Some(code) = code {
            screened = Some(Refusal { code, path: Some(with_bytes[index].0.path.clone()), ..Default::default() });
            break;
        }
    }
    let mut delivered = Vec::new();
    if let Some(refusal) = screened {
        return refuse(refusal, &delivered);
    }
    let jobs: Vec<(FileToSend, Target)> = with_bytes.iter().map(|(file, _)| (*file).clone()).zip(targets.iter().cloned()).collect();
    let (sent_paths, not_known, failure) = put_all(jobs, &put, on_expired).await;
    delivered.extend(sent_paths);
    if let Some(mut failure) = failure {
        failure.not_known = not_known;
        return refuse(failure, &delivered);
    }
    secrets.push(request_state.clone());
    for target in &targets {
        secrets.push(match &target.address {
            Address::Url(url) => url.clone(),
            Address::Path(path) => path.clone(),
        });
        secrets.extend(target.headers.iter().map(|(_, value)| value.clone()));
    }
    let mut again = false;
    let second = match call_through(&call, &sent, Some(request_state), &mut again, &mut secrets).await {
        Ok(answer) => answer,
        Err(error) => {
            let changed = !again && matches!(error, CallError::NotSpoken | CallError::SignedInElsewhere(_));
            let code = match &error {
                CallError::SignedInElsewhere(why) => format!("{why}_after_files"),
                _ if changed => "upload_connection_changed".into(),
                _ => "upload_repeat_failed".into(),
            };
            return refuse(
                Refusal { code, repeat: Some(if changed { "unsent" } else { "sent" }), error_text: error_text(&error, &secrets), ..Default::default() },
                &delivered,
            );
        }
    };
    if parse_upload_answer(&second, &file_ids).is_none() {
        return CallOutcome::Result(second);
    }
    let code = if is_upload_required(&second) {
        "upload_asked_twice"
    } else if state_only(&second).is_none() {
        "upload_answer_after_files"
    } else {
        "upload_answer_state_only"
    };
    refuse(Refusal { code: code.into(), repeat: Some("sent"), ..Default::default() }, &delivered)
}

fn error_text(error: &CallError, secrets: &[String]) -> Option<String> {
    match error {
        CallError::Other(text) => Some(redact(text, secrets)),
        _ => None,
    }
}

pub fn redact(error: &str, secrets: &[String]) -> String {
    let mut secrets: Vec<&String> = secrets.iter().filter(|secret| secret.encode_utf16().count() >= 4).collect();
    secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
    secrets.into_iter().fold(error.to_string(), |text, secret| text.replace(secret.as_str(), "[redacted]"))
}

static MIME_TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[\w!#$%&'*+.^`|~-]+/[\w!#$%&'*+.^`|~-]+$").expect("mime pattern"));

pub fn multipart_form(form: &Form, file_name: &str, mime_type: &str) -> (String, Vec<u8>, Vec<u8>) {
    let boundary: String = (0..16).map(|_| format!("{:02x}", rand_byte())).collect();
    let last = file_name.rsplit(['/', '\\']).next().unwrap_or_default();
    let name = if matches!(last, "" | "." | "..") {
        "file".to_string()
    } else {
        last.replace('"', "%22").replace('\r', "%0D").replace('\n', "%0A")
    };
    let mut head = String::new();
    for (field, value) in &form.fields {
        head.push_str(&format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{field}\"\r\n\r\n{value}\r\n"));
    }
    let content_type = if MIME_TOKEN.is_match(mime_type) { mime_type } else { "application/octet-stream" };
    head.push_str(&format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"{}\"; filename=\"{name}\"\r\nContent-Type: {content_type}\r\n\r\n",
        form.file_field
    ));
    (format!("multipart/form-data; boundary={boundary}"), head.into_bytes(), format!("\r\n--{boundary}--\r\n").into_bytes())
}

fn rand_byte() -> u8 {
    uuid::Uuid::new_v4().as_bytes()[0]
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

pub fn consent_refusal(reason: &str) -> &'static str {
    match reason {
        "nobody_to_ask" => "No file was sent: the first time that Claude Code sends a file to a connector, it asks the user, and here it cannot. Tell the user: Claude Code can send it where it can ask: in a terminal, VS Code, or the desktop app, in a mode other than Don't Ask. After one Yes there, new sessions on this computer follow the tool's own setting, if they are signed in with /login and not with a token.",
        _ => "No file was sent: the arguments of this call changed after Claude Code had listed its files for the user. Make the call again.",
    }
}

const BASE58: &str = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";

pub fn server_uuid(id: &str) -> Option<String> {
    let tail = &id[id.rfind('_')? + 1..];
    let digits = tail.strip_prefix("01")?;
    if digits.chars().count() != 22 {
        return None;
    }
    let mut value: u128 = 0;
    for ch in digits.chars() {
        let digit = BASE58.find(ch)? as u128;
        value = value.checked_mul(58)?.checked_add(digit)?;
    }
    let hex = format!("{value:032x}");
    if hex.len() != 32 {
        return None;
    }
    Some(format!("{}-{}-{}-{}-{}", &hex[0..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..32]))
}

pub fn consent_key(account: Option<&str>, organization: Option<&str>, server: &str) -> String {
    let server = server_uuid(server).unwrap_or_else(|| server.to_string());
    format!("{}/{}/{server}", account.unwrap_or_default(), organization.unwrap_or_default())
}

fn storable(key: &str) -> bool {
    !key.starts_with('/')
        && !key.contains("//")
        && !crate::env_registry::env_bool("CLAUDE_CODE_IGNORE_PERSISTED_TRUST")
        && !crate::argv::args().any(|arg| arg == "--ignore-persisted-trust")
}

const CONSENT_KEY: &str = "connectorFileSendsAllowedV1";

fn stored_consents(root: &Value) -> Vec<String> {
    root.get(CONSENT_KEY).and_then(Value::as_array).map(|items| items.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default()
}

fn signed_in() -> (Option<String>, Option<String>) {
    let account = crate::config::global_oauth_account();
    let text = |key: &str| account.as_ref().and_then(|a| a.get(key)).and_then(Value::as_str).map(str::to_string);
    (text("accountUuid"), text("organizationUuid"))
}

pub fn consent_given(server: &str) -> bool {
    let (account, organization) = signed_in();
    let key = consent_key(account.as_deref(), organization.as_deref(), server);
    storable(&key) && stored_consents(&crate::config::read_global_root()).contains(&key)
}

pub fn remember_consent(server: &str) -> anyhow::Result<()> {
    let (account, organization) = signed_in();
    let key = consent_key(account.as_deref(), organization.as_deref(), server);
    if !storable(&key) {
        return Ok(());
    }
    crate::config::transact_global(|root| {
        let mut list = stored_consents(root);
        if !list.contains(&key) {
            list.push(key);
            root[CONSENT_KEY] = json!(list);
        }
        Ok(())
    })
}

pub fn forget_other_consents(current_servers: &[String]) -> anyhow::Result<()> {
    let (account, organization) = signed_in();
    let prefix = consent_key(account.as_deref(), organization.as_deref(), "");
    if !storable(&prefix) {
        return Ok(());
    }
    let keep: HashSet<String> =
        current_servers.iter().map(|server| consent_key(account.as_deref(), organization.as_deref(), server)).collect();
    let stale: HashSet<String> = stored_consents(&crate::config::read_global_root())
        .into_iter()
        .filter(|key| key.starts_with(&prefix) && !keep.contains(key))
        .collect();
    if stale.is_empty() {
        return Ok(());
    }
    crate::config::transact_global(|root| {
        let list: Vec<String> = stored_consents(root).into_iter().filter(|key| !stale.contains(key)).collect();
        root[CONSENT_KEY] = json!(list);
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(argument: &str, index: Option<usize>, size: u64) -> FileToSend {
        FileToSend {
            argument: argument.into(),
            index,
            path: format!("/tmp/{argument}"),
            name: "a.txt".into(),
            mime_type: "text/plain".into(),
            size,
            sha256: sha256_hex(b"hello"),
            no_name: false,
            no_digest: false,
        }
    }

    #[test]
    fn numbering_skips_ids_the_arguments_already_hold() {
        let mut args = Map::new();
        args.insert("meta".into(), json!({ "id": "file-1" }));
        args.insert("docs".into(), json!(["x", "y"]));
        let (sent, ids) = number_files(&args, &[file("docs", Some(1), 5)]);
        assert_eq!(ids, ["file-2"]);
        assert_eq!(sent["docs"][1]["id"], "file-2");
        assert_eq!(sent["docs"][1]["digest"]["value"], "LPJNul-wow4m6DsqxbninhsWHlwfp0JecwQzYpOLmCQ");
    }

    #[test]
    fn an_upload_answer_is_checked_member_by_member() {
        let ids = vec!["file-1".to_string()];
        let answer = |target: Value| json!({ "resultType": "upload_required", "requestState": "s", "uploads": [target] });
        let base = json!({ "fileId": "file-1", "url": "https://u", "credentials": "omit" });
        assert!(matches!(parse_upload_answer(&answer(base.clone()), &ids), Some(UploadAnswer::Targets { .. })));
        let mut both = base.clone();
        both["path"] = json!("/p");
        assert_eq!(parse_upload_answer(&answer(both), &ids), Some(UploadAnswer::Malformed("url_or_path")));
        let mut form = base.clone();
        form["form"] = json!({ "fields": [], "fileField": "f" });
        assert_eq!(parse_upload_answer(&answer(form), &ids), Some(UploadAnswer::Malformed("form")));
        let mut extra = base;
        extra["other"] = json!(1);
        assert_eq!(parse_upload_answer(&answer(extra), &ids), Some(UploadAnswer::Malformed("target_member")));
        assert_eq!(
            parse_upload_answer(&json!({ "resultType": "input_required", "requestState": "s" }), &ids),
            Some(UploadAnswer::Malformed("state_only"))
        );
    }

    #[test]
    fn rfc3339_rejects_a_leap_second_that_is_not_at_midnight() {
        assert_eq!(parse_rfc3339("2026-01-01T00:00:00Z"), Some(1_767_225_600_000));
        assert_eq!(parse_rfc3339("2016-12-31T23:59:60Z"), Some(1_483_228_800_000));
        assert_eq!(parse_rfc3339("2016-12-31T12:00:60Z"), None);
        assert_eq!(parse_rfc3339("2025-02-29T00:00:00Z"), None);
    }

    #[test]
    fn a_server_id_decodes_to_its_uuid() {
        assert_eq!(server_uuid("mcpsrv_011111111111111111111111").as_deref(), Some("00000000-0000-0000-0000-000000000000"));
        assert_eq!(server_uuid("plain"), None);
    }
}
