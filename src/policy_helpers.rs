use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

use crate::managed_settings::{self, Notice, Tier as Source};

type Doc = Map<String, Value>;

const OS_KEYS: [&str; 4] = ["macos", "linux", "windows", "wsl"];
const MAP_KEYS: [&str; 5] = ["macos", "linux", "windows", "wsl", "default"];
const ENTRY_FIELDS: [&str; 9] =
    ["path", "script", "interpreter", "outputBehavior", "onFailure", "retries", "timeoutMs", "refreshIntervalMs", "defaultSettings"];
const ENVELOPE_KEYS: [&str; 2] = ["managedSettings", "appendSystemPrompt"];
const TIMER_CAP: u64 = 2_147_483_647;
const DEFAULT_TIMEOUT_MS: u64 = 10_000;
const MAX_OUTPUT: usize = 1_048_576;
const MAX_RETRIES: u64 = 5;
const NOTICE_MAX: usize = 512;
const ERROR_MAX: usize = 2048;
const ON_FAILURE_QUOTE_MAX: usize = 64;

const SKIPPED_CONTINUE: &str = "policyHelpers entry skipped (onFailure \"continue\"): ";
const STARTED_WITHOUT: &str = "; Claude Code started without the helper's output";
const REMOTE_NOT_RUN: &str = "remote policyHelpers entry not run: ";
const REMOTE_PAYLOAD_NOT_APPLIED: &str = "remote policyHelpers static settings payload not applied: ";
const REMOTE_PAYLOAD_SKIPPED: &str = "remote policyHelpers static settings payload skipped: ";
const REFRESH_FAILING: &str = "policyHelper refresh failing: ";
const NO_ENTRY: &str = "policyHelpers is configured but has no entry for platform ";

fn log(level: &str, message: &str) {
    crate::skills::debug_log_at(level, message);
}

fn platform() -> &'static str {
    crate::platform::platform().as_str()
}

fn chain_of(key: &str) -> Vec<&'static str> {
    match key {
        "wsl" => vec!["wsl", "linux"],
        "macos" => vec!["macos"],
        "linux" => vec!["linux"],
        "windows" => vec!["windows"],
        _ => Vec::new(),
    }
}

fn chain() -> Vec<&'static str> {
    chain_of(platform())
}

fn windows() -> bool {
    cfg!(windows)
}

fn received(value: Option<&Value>) -> &'static str {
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

fn invalid_type(expected: &str, value: Option<&Value>) -> String {
    format!("Invalid input: expected {expected}, received {}", received(value))
}

fn kind_of(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Array(_) => "array",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Object(_) => "object",
    }
}

fn whole(value: &Value, min: u64, cap: u64) -> Result<u64, String> {
    let Value::Number(number) = value else { return Err(invalid_type("number", Some(value))) };
    let float = number.as_f64().unwrap_or(f64::NAN);
    if !float.is_finite() || float.fract() != 0.0 {
        return Err("Invalid input: expected int, received number".into());
    }
    if float < min as f64 {
        return Err(format!("Too small: expected number to be >={min}"));
    }
    Ok((float as u64).min(cap))
}

fn refresh_interval(value: &Value) -> Result<u64, String> {
    if value.as_f64() == Some(0.0) {
        return Ok(0);
    }
    whole(value, 60_000, TIMER_CAP).map_err(|_| "Invalid input".to_string())
}

fn present(doc: &Doc, key: &str) -> bool {
    doc.get(key).is_some_and(|value| !value.is_null())
}

fn field<'a>(doc: &'a Doc, key: &str) -> Option<&'a Value> {
    doc.get(key).filter(|value| !value.is_null())
}

fn clip(text: &str, max: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    if units.len() <= max {
        return text.to_string();
    }
    let mut kept = units[..max.saturating_sub(1)].to_vec();
    if kept.last().is_some_and(|unit| (0xD800..0xDC00).contains(unit)) {
        kept.pop();
    }
    format!("{}\u{2026}", String::from_utf16_lossy(&kept))
}

fn ascii(text: &str) -> String {
    text.chars().map(|c| if (' '..='~').contains(&c) { c } else { '?' }).collect()
}

fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(crate) fn strip_ansi(text: &str) -> String {
    static ANSI: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"[\x1b\x{9b}][\[\]()#;?]*(?:(?:(?:(?:;[-a-zA-Z\d/#&.:=?%@~_]+)*|[a-zA-Z\d]+(?:;[-a-zA-Z\d/#&.:=?%@~_]*)*)?(?:\x07|\x1b\\|\x{9c}))|(?:(?:\d{1,4}(?:;\d{0,4})*)?[\dA-PR-TZcf-nq-uy=><~]))").expect("ANSI pattern")
    });
    ANSI.replace_all(text, "").into_owned()
}

fn format_char(c: char) -> bool {
    matches!(c, '\u{ad}' | '\u{600}'..='\u{605}' | '\u{61c}' | '\u{6dd}' | '\u{70f}' | '\u{180e}' | '\u{200b}'..='\u{200f}'
        | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{206f}' | '\u{feff}' | '\u{fff9}'..='\u{fffb}'
        | '\u{110bd}' | '\u{1bca0}'..='\u{1bca3}' | '\u{1d173}'..='\u{1d17a}' | '\u{e0001}' | '\u{e0020}'..='\u{e007f}')
}

fn printable(text: &str) -> String {
    strip_ansi(text)
        .chars()
        .filter(|c| matches!(c, '\t' | '\n') || !(c.is_control() || format_char(*c) || matches!(c, '\u{2028}' | '\u{2029}')))
        .collect()
}

fn file_label(file: &str) -> String {
    let flat = collapse(&strip_ansi(file));
    flat.chars().filter(|c| !(c.is_control() || format_char(*c) || matches!(c, '\u{2028}' | '\u{2029}'))).collect::<String>().trim().to_string()
}

fn default_ignorable(c: char) -> bool {
    matches!(c, '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{115f}'..='\u{1160}' | '\u{17b4}'..='\u{17b5}' | '\u{180b}'..='\u{180f}'
        | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{3164}' | '\u{fe00}'..='\u{fe0f}'
        | '\u{feff}' | '\u{ffa0}' | '\u{fff0}'..='\u{fff8}' | '\u{1bca0}'..='\u{1bca3}' | '\u{1d173}'..='\u{1d17a}'
        | '\u{e0000}'..='\u{e0fff}')
}

fn automount(path: &str) -> bool {
    if !path.starts_with('/') {
        return false;
    }
    let plain = |segment: &str| -> String {
        segment.chars().filter(|c| !matches!(c, '\u{200c}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{206a}'..='\u{206f}' | '\u{feff}')).collect::<String>().to_lowercase()
    };
    let mut segments: Vec<String> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => continue,
            ".." => {
                segments.pop();
            }
            _ => {
                segments.push(plain(segment));
                let hit = (segments.len() == 2 && segments[0] == "net")
                    || (segments.len() == 3 && segments[0] == "network" && segments[1] == "servers");
                if hit {
                    return true;
                }
            }
        }
    }
    false
}

fn volfs(path: &str) -> bool {
    static PATTERN: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(?i)/\.(?:vol|file|nofollow|resolve)(?:/|$)").expect("volfs pattern"));
    if !PATTERN.is_match(path) || !path.starts_with('/') {
        return false;
    }
    let mut segments: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => continue,
            ".." => {
                segments.pop();
            }
            _ => {
                segments.push(segment);
                if segments.len() == 1 {
                    let lower = segment.to_lowercase();
                    if matches!(lower.as_str(), ".vol" | ".file" | ".nofollow" | ".resolve") {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn network_root(path: &str) -> bool {
    static SERVERS: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?i)^/network/servers(/|$)").expect("servers pattern"));
    automount(path) || SERVERS.is_match(path) || volfs(path)
}

fn magic_link(path: &str) -> bool {
    static PATTERN: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(?i)^/(proc|dev/(fd|stdin|stdout|stderr))(/|$)").expect("magic-link pattern"));
    PATTERN.is_match(path)
}

fn posix_normalized(path: &str, reject_roots: bool) -> bool {
    if reject_roots && (network_root(path) || magic_link(path)) {
        return false;
    }
    if path == "/" {
        return true;
    }
    let mut segments = path.split('/');
    if path.starts_with('/') {
        segments.next();
    }
    segments.all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

fn win32_normalized(path: &str, reject_unc: bool, reject_drive_relative: bool) -> bool {
    let s = path.replace('/', "\\");
    let device = s.len() >= 4 && s.starts_with("\\\\") && matches!(s.as_bytes()[2], b'?' | b'.') && s.as_bytes()[3] == b'\\';
    if device {
        return false;
    }
    let unc = s.starts_with("\\\\") && s.as_bytes().get(2).is_some_and(|b| *b != b'\\');
    if reject_unc && unc {
        return false;
    }
    let drive_qualified = s.as_bytes().first().is_some_and(u8::is_ascii_alphabetic) && s.get(1..3) == Some(":\\");
    let drive_relative = s.starts_with('\\') || (s.len() >= 2 && s.as_bytes()[0].is_ascii_alphabetic() && s.as_bytes()[1] == b':');
    if reject_drive_relative && !drive_qualified && !unc && drive_relative {
        return false;
    }
    let parts: Vec<&str> = s.split('\\').collect();
    if parts.iter().any(|part| *part == "." || *part == "..") {
        return false;
    }
    let first_is_drive = |index: usize, part: &str| index == 0 && part.len() == 2 && part.as_bytes()[0].is_ascii_alphabetic() && part.ends_with(':');
    if parts.iter().enumerate().any(|(index, part)| part.ends_with('.') || part.ends_with(' ') || (part.contains(':') && !first_is_drive(index, part))) {
        return false;
    }
    let body = s.strip_prefix("\\\\").unwrap_or(&s);
    if body.contains("\\\\") {
        return false;
    }
    !s.ends_with('\\') || (s.len() == 1) || (s.len() == 3 && drive_qualified)
}

fn win32_absolute(path: &str) -> bool {
    let s = path.replace('/', "\\");
    s.starts_with('\\') || (s.as_bytes().first().is_some_and(u8::is_ascii_alphabetic) && s.get(1..3) == Some(":\\"))
}

fn ps1(path: &str) -> bool {
    path.to_lowercase().ends_with(".ps1")
}

const PS1_WILDCARD: &str = "a .ps1 path must not contain \"[\", \"]\", \"`\", \"*\", or \"?\" on Windows (PowerShell resolves them as wildcard syntax)";

fn ps1_wildcard(path: &str) -> bool {
    ps1(path) && path.contains(['[', ']', '`', '*', '?'])
}

fn path_issues(os: &str, value: &Value) -> Vec<String> {
    let Value::String(path) = value else { return vec![invalid_type("string", Some(value))] };
    let win32 = os == "windows";
    let mut issues = Vec::new();
    if path.encode_utf16().count() > 1024 {
        issues.push("path must be at most 1024 characters".to_string());
    }
    if path.chars().any(|c| matches!(c, '\0'..='\x1f' | '\x7f'..='\u{9f}' | '\u{2028}' | '\u{2029}') || default_ignorable(c)) {
        issues.push("path must not contain control, line/paragraph-separator, or invisible (default-ignorable) characters".into());
    }
    if !(if win32 { win32_absolute(path) } else { path.starts_with('/') }) {
        issues.push("path must be absolute".into());
    }
    if win32 {
        let lower = path.to_lowercase();
        if !(lower.ends_with(".exe") || lower.ends_with(".ps1")) {
            issues.push("path must end in .exe or .ps1 on Windows".into());
        }
        if ps1_wildcard(path) {
            issues.push(PS1_WILDCARD.into());
        }
        if !win32_normalized(path, true, true) {
            issues.push("path must be in normalized form: no \".\" or \"..\" segments, no doubled or trailing separators, no component ending in \".\" or a space, no \":\" outside the drive letter, no device-namespace (\\\\?\\) prefix, no drive-relative (\\dir or C:name) or UNC (\\\\server\\share) form".into());
        }
    } else if !posix_normalized(path, true) {
        issues.push("path must be in normalized form: no \".\" or \"..\" segments, no doubled or trailing separators, and not under a network automount root (/net/<host>, /Network/Servers, or macOS /.vol /.file /.nofollow /.resolve) or a kernel magic-link root (/proc, /dev/fd)".into());
    }
    issues
}

fn script_issues(os: &str, value: &Value) -> Vec<String> {
    let Value::String(script) = value else { return vec!["script must be a string".into()] };
    let mut issues = Vec::new();
    let length = script.encode_utf16().count();
    if length < 1 {
        issues.push("script must not be empty".to_string());
    }
    if length > 65_536 {
        issues.push("script must be at most 65536 characters".into());
    }
    if script.contains('\0') {
        issues.push("script must not contain NUL bytes".into());
    }
    if os == "windows" && !script.is_ascii() {
        issues.push("script must be ASCII-only on Windows (PowerShell decodes stdin with the console OEM code page); spell non-ASCII characters as escapes, e.g. [char]0x00E9".into());
    }
    issues
}

fn interpreter_issue(os: &str, value: &Value) -> Option<String> {
    let (wanted, message) = if os == "windows" {
        ("pwsh", "interpreter must be 'pwsh' on windows ('sh' is not supported there)")
    } else {
        ("sh", "interpreter must be 'sh' on macos/linux/wsl")
    };
    (value.as_str() != Some(wanted)).then(|| message.to_string())
}

fn payload_issues(value: &Value) -> Vec<String> {
    let Value::Object(doc) = value else { return vec![invalid_type("record", Some(value))] };
    let mut issues = Vec::new();
    for key in ["policyHelper", "policyHelpers"] {
        if present(doc, key) {
            issues.push(format!("must not contain \"{key}\" \u{2014} the default payload is applied as managed settings and cannot configure further policy helpers"));
        }
    }
    for key in ENTRY_FIELDS {
        if present(doc, key) {
            issues.push(format!(
                "must not contain \"{key}\" \u{2014} a static payload is a managed-settings object, not a policyHelpers entry; entry fields ({}) belong on the per-OS entries (policyHelpers.{})",
                ENTRY_FIELDS.join("/"),
                OS_KEYS.join("/")
            ));
        }
    }
    for key in ENVELOPE_KEYS {
        if present(doc, key) {
            issues.push(format!("must not contain \"{key}\" \u{2014} a static payload is the managedSettings SUBTREE, not the helper's stdout envelope; paste the object your helper emits UNDER \"managedSettings\", not the envelope around it"));
        }
    }
    for key in MAP_KEYS {
        if present(doc, key) {
            issues.push(format!("must not contain \"{key}\" \u{2014} a static payload is the VALUE of a policyHelpers key (a managed-settings object), never another policyHelpers map; don't paste the map or its \"{key}\" line inside the slot"));
        }
    }
    issues
}

const PROVIDERS: [&str; 8] = ["anthropic", "customEndpoint", "bedrock", "vertex", "foundry", "anthropicAws", "mantle", "gateway"];

fn known_provider(name: &str) -> bool {
    PROVIDERS.contains(&name)
        || name.strip_prefix("anthropic").is_some_and(|rest| {
            rest.chars().next().is_some_and(|c| c.is_ascii_uppercase()) && rest.chars().all(|c| c.is_ascii_alphanumeric())
        })
}

pub(crate) fn plugin_only_problem(value: &Value) -> Option<String> {
    (!matches!(value, Value::Null | Value::Bool(_) | Value::Array(_)))
        .then(|| format!("must be true, false, or an array of surface names; received {}", kind_of(value)))
}

pub(crate) fn providers_problem(value: &Value) -> Option<String> {
    match value {
        Value::Array(names) => match names.iter().find(|name| !name.is_string()) {
            Some(bad) => Some(format!("entries must be provider names (strings); received {}", kind_of(bad))),
            None => {
                let unknown: Vec<String> =
                    names.iter().filter_map(Value::as_str).filter(|name| !known_provider(name)).map(|name| Value::from(name).to_string()).collect();
                (!unknown.is_empty()).then(|| {
                    format!(
                        "unknown provider {} {}; known names: {}",
                        if unknown.len() == 1 { "name" } else { "names" },
                        unknown.join(", "),
                        PROVIDERS.join(", ")
                    )
                })
            }
        },
        other => Some(format!("must be an array of provider names; received {}", kind_of(other))),
    }
}

struct Payload {
    settings: Doc,
    warnings: Vec<Notice>,
}

fn validate_payload(raw: &Value, field: &str) -> Result<Payload, String> {
    checked_payload(raw, field, true)
}

pub(crate) fn payload_refusal(raw: &Value, field: &str) -> Option<String> {
    checked_payload(raw, field, false).err()
}

fn checked_payload(raw: &Value, field: &str, logged: bool) -> Result<Payload, String> {
    let prefix = if field.starts_with("policyHelpers.") { "payload" } else { "managedSettings" };
    let Value::Object(doc) = raw else {
        return Err(format!("{prefix} rejected: {}", invalid_type("object", Some(raw))));
    };
    let mut doc = doc.clone();
    for key in ["policyHelper", "policyHelpers"] {
        if let Some(value) = doc.remove(key) {
            if !value.is_null() && logged {
                log("WARN", &format!("{field}: stripped {key} from the settings payload (no recursion)"));
            }
        }
    }
    let (settings, warnings) = managed_settings::salvage_payload(doc.clone(), field);
    for warning in warnings.iter().filter(|_| logged) {
        log("WARN", &format!("{field}: {}", warning.message()));
    }
    if let Some(problem) = doc.get("strictPluginOnlyCustomization").and_then(plugin_only_problem) {
        return Err(format!("{prefix} rejected: strictPluginOnlyCustomization: {problem}"));
    }
    if let Some(reason) = doc.get("allowedProviders").and_then(providers_problem) {
        return Err(format!("{prefix} rejected: allowedProviders: {reason}"));
    }
    let issues = managed_settings::strict_issues(&doc);
    if !issues.is_empty() {
        return Err(format!("{prefix} rejected: {}", issues.iter().take(3).cloned().collect::<Vec<_>>().join("; ")));
    }
    Ok(Payload { settings, warnings })
}

fn record(notices: &mut Vec<Notice>, file: &str, path: &str, message: String, status_only: bool, startup_fatal: bool) {
    if status_only || startup_fatal {
        log(if startup_fatal { "ERROR" } else { "WARN" }, &file_label(&format!("{file}: {path}: {message}")));
    }
    notices.push(Notice::new(file, path, message, status_only, startup_fatal));
}

pub(crate) fn validate_key(key: &str, value: Value, file: &str, notices: &mut Vec<Notice>) -> Option<Value> {
    match key {
        "policyHelper" => validate_singular(value, file, notices),
        _ => validate_map(value, file, notices),
    }
}

fn validate_singular(value: Value, file: &str, notices: &mut Vec<Notice>) -> Option<Value> {
    if value.is_null() {
        return None;
    }
    let mut path_missing = false;
    if let Value::Object(entry) = &value {
        let mut warn = |message: String| record(notices, file, "policyHelper", message, true, false);
        for key in ["defaultSettings", "default", "managedSettings", "appendSystemPrompt"] {
            if present(entry, key) {
                warn(format!("\"{key}\" on the singular policyHelper is ignored \u{2014} static fallback payloads belong on the policyHelpers per-OS entries (\"defaultSettings\") or the map's \"default\" key. The intended fallback will NOT apply from here."));
            }
        }
        for key in ["policyHelper", "policyHelpers"] {
            if present(entry, key) {
                warn(format!("\"{key}\" inside the singular policyHelper is ignored \u{2014} \"policyHelper\" and \"policyHelpers\" are TOP-LEVEL settings keys; nothing nests inside the singular entry. The nested config will NOT apply from here."));
            }
        }
        for key in OS_KEYS {
            if present(entry, key) {
                warn(format!("\"{key}\" on the singular policyHelper is ignored \u{2014} per-OS entries live on the policyHelpers MAP (\"policyHelpers\": {{\"{key}\": ...}}), not inside the singular key. The intended per-OS config will NOT apply from here."));
            }
        }
        if present(entry, "claudeMd") {
            warn("\"claudeMd\" on the singular policyHelper is ignored \u{2014} \"claudeMd\" is a managed-settings key: put it at the settings top level or inside a static payload, or emit it from the helper's stdout envelope. The intended instructions will NOT apply from here.".into());
        }
        let oses = OS_KEYS.join("/");
        if present(entry, "outputBehavior") {
            warn(format!("\"outputBehavior\" on the singular policyHelper is ignored \u{2014} it is only honored on the policyHelpers per-OS entries (policyHelpers.{oses}); this helper's output REPLACES the policy tier whatever the value says."));
        }
        if present(entry, "onFailure") {
            warn(format!("\"onFailure\" on the singular policyHelper is ignored \u{2014} it is only honored on the policyHelpers per-OS entries (policyHelpers.{oses}); a failure of this helper REFUSES to start Claude Code whatever the value says."));
        }
        if present(entry, "retries") {
            warn(format!("\"retries\" on the singular policyHelper is ignored \u{2014} it is only honored on the policyHelpers per-OS entries (policyHelpers.{oses}); this helper is run ONCE per start or refresh, never re-run, whatever the value says."));
        }
        path_missing = !present(entry, "path");
    }
    match parse_singular(&value) {
        Ok(entry) => Some(Value::Object(entry)),
        Err(message) => {
            record(notices, file, "policyHelper", format!("{message}. This field was ignored."), path_missing, false);
            None
        }
    }
}

fn parse_singular(value: &Value) -> Result<Doc, String> {
    let Value::Object(entry) = value else { return Err(invalid_type("object", Some(value))) };
    let mut out = Doc::new();
    match entry.get("path") {
        Some(Value::String(path)) => {
            out.insert("path".into(), Value::String(path.clone()));
        }
        other => return Err(invalid_type("string", other)),
    }
    if let Some(timeout) = field(entry, "timeoutMs") {
        out.insert("timeoutMs".into(), whole(timeout, 1000, TIMER_CAP)?.into());
    }
    if let Some(refresh) = field(entry, "refreshIntervalMs") {
        out.insert("refreshIntervalMs".into(), refresh_interval(refresh)?.into());
    }
    Ok(out)
}

fn blanked(entry: &Doc) -> bool {
    let keys = ["path", "script", "defaultSettings"];
    keys.iter().any(|key| entry.get(*key) == Some(&Value::Null)) && keys.iter().all(|key| entry.get(*key).is_none_or(Value::is_null))
}

struct Issue {
    field: &'static str,
    message: String,
}

fn summarize(issues: &[Issue]) -> String {
    issues
        .iter()
        .take(3)
        .map(|issue| if issue.field.is_empty() { issue.message.clone() } else { format!("{}: {}", issue.field, issue.message) })
        .collect::<Vec<_>>()
        .join("; ")
}

fn parse_entry(os: &str, value: &Value, payload: Option<Option<Value>>) -> Result<Doc, Vec<Issue>> {
    let Value::Object(entry) = value else {
        return Err(vec![Issue { field: "", message: invalid_type("object", Some(value)) }]);
    };
    let mut issues = Vec::new();
    let mut out = Doc::new();
    if let Some(timeout) = field(entry, "timeoutMs") {
        match whole(timeout, 1000, TIMER_CAP) {
            Ok(ms) => drop(out.insert("timeoutMs".into(), ms.into())),
            Err(message) => issues.push(Issue { field: "timeoutMs", message }),
        }
    }
    if let Some(refresh) = field(entry, "refreshIntervalMs") {
        match refresh_interval(refresh) {
            Ok(ms) => drop(out.insert("refreshIntervalMs".into(), ms.into())),
            Err(message) => issues.push(Issue { field: "refreshIntervalMs", message }),
        }
    }
    if let Some(path) = field(entry, "path") {
        let found = path_issues(os, path);
        if found.is_empty() {
            out.insert("path".into(), path.clone());
        }
        issues.extend(found.into_iter().map(|message| Issue { field: "path", message }));
    }
    if let Some(script) = field(entry, "script") {
        let found = script_issues(os, script);
        if found.is_empty() {
            out.insert("script".into(), script.clone());
        }
        issues.extend(found.into_iter().map(|message| Issue { field: "script", message }));
    }
    if let Some(interpreter) = field(entry, "interpreter") {
        match interpreter_issue(os, interpreter) {
            Some(message) => issues.push(Issue { field: "interpreter", message }),
            None => drop(out.insert("interpreter".into(), interpreter.clone())),
        }
    }
    if let Some(behavior) = field(entry, "outputBehavior") {
        if matches!(behavior.as_str(), Some("replace" | "merge")) {
            out.insert("outputBehavior".into(), behavior.clone());
        } else {
            issues.push(Issue { field: "outputBehavior", message: "Invalid option: expected one of \"replace\"|\"merge\"".into() });
        }
    }
    if let Some(on_failure) = field(entry, "onFailure") {
        let value = if matches!(on_failure.as_str(), Some("continue" | "refuse")) { on_failure.clone() } else { Value::from("refuse") };
        out.insert("onFailure".into(), value);
    }
    if let Some(retries) = field(entry, "retries") {
        match whole(retries, 0, MAX_RETRIES) {
            Ok(count) => drop(out.insert("retries".into(), count.into())),
            Err(message) => issues.push(Issue { field: "retries", message }),
        }
    }
    let payload = match payload {
        Some(parsed) => parsed,
        None => field(entry, "defaultSettings").cloned(),
    };
    if let Some(payload) = &payload {
        out.insert("defaultSettings".into(), payload.clone());
    }
    if !issues.is_empty() {
        return Err(issues);
    }
    let message = if out.contains_key("path") && out.contains_key("script") {
        Some("exactly one of path/script must be configured")
    } else if out.contains_key("script") != out.contains_key("interpreter") {
        Some("\"script\" and \"interpreter\" must be configured together")
    } else if !out.contains_key("path") && !out.contains_key("script") && !out.contains_key("defaultSettings") {
        Some("Entry must carry \"path\" (a helper executable) or \"script\" + \"interpreter\" (an inline helper), and/or \"defaultSettings\" (a static settings payload)")
    } else {
        None
    };
    match message {
        Some(message) => Err(vec![Issue { field: "", message: message.into() }]),
        None => Ok(out),
    }
}

fn fatal_payload(notices: &mut Vec<Notice>, file: &str, path: &str, reason: &str) {
    record(
        notices,
        file,
        path,
        format!("\"{path}\" is not a valid static settings payload: {reason}. When delivered from an OS-admin policy source (MDM or the managed settings file), Claude Code will not start until this is fixed."),
        false,
        true,
    );
}

struct Deferred {
    key: &'static str,
    message: String,
}

fn validate_os_entry(os: &'static str, value: Value, file: &str, notices: &mut Vec<Notice>, deferred: &mut Vec<Deferred>) -> Option<Value> {
    if value.is_null() {
        return None;
    }
    let path = format!("policyHelpers.{os}");
    if let Value::Object(entry) = &value {
        for key in ["managedSettings", "appendSystemPrompt", "claudeMd"] {
            if present(entry, key) {
                record(notices, file, &path, format!("\"{key}\" on the policyHelpers.{os} entry is ignored \u{2014} helper output cannot be pre-seeded on an entry; a static fallback payload goes under this entry's \"defaultSettings\" (a managed-settings object). The intended content will NOT apply from here."), true, false);
            }
        }
        for key in ["policyHelper", "policyHelpers"] {
            if present(entry, key) {
                record(notices, file, &path, format!("\"{key}\" on the policyHelpers.{os} entry is ignored \u{2014} \"policyHelper\" and \"policyHelpers\" are TOP-LEVEL settings keys; nothing nests inside an entry. The nested config will NOT apply from here."), true, false);
            }
        }
        for key in OS_KEYS {
            if present(entry, key) {
                record(notices, file, &path, format!("\"{key}\" on the policyHelpers.{os} entry is ignored \u{2014} per-OS entries are SIBLINGS on the policyHelpers map, not nested inside each other. The intended {key} config will NOT apply from here."), true, false);
            }
        }
        if present(entry, "default") {
            record(notices, file, &path, format!("\"default\" on the policyHelpers.{os} entry is ignored \u{2014} the per-entry static payload field is spelled \"defaultSettings\"; \"default\" is the MAP's any-platform catch-all key (a sibling of the OS entries). The intended fallback will NOT apply from here."), true, false);
        }
        if let Some(on_failure) = field(entry, "onFailure").filter(|value| !matches!(value.as_str(), Some("continue" | "refuse"))) {
            let shown = match on_failure {
                Value::String(text) => {
                    let text = ascii(text);
                    let text = if text.chars().count() > ON_FAILURE_QUOTE_MAX {
                        format!("{}\u{2026}", text.chars().take(ON_FAILURE_QUOTE_MAX - 1).collect::<String>())
                    } else {
                        text
                    };
                    Value::String(text).to_string()
                }
                Value::Number(number) => number.to_string(),
                Value::Bool(flag) => flag.to_string(),
                other => format!("a non-string value ({})", if other.is_array() { "array" } else { "object" }),
            };
            record(notices, file, &format!("{path}.onFailure"), format!("\"onFailure\": {shown} on the policyHelpers.{os} entry is not a recognized value (\"continue\" or \"refuse\"); it is treated as \"refuse\" \u{2014} a startup failure of this entry's helper with no static payload in its place will not start Claude Code."), true, false);
        }
        if blanked(entry) {
            return None;
        }
    }
    // The payload parses first, an invalid one set aside with its own notice.
    let mut payload_set_aside = false;
    let payload = match value.as_object().and_then(|entry| field(entry, "defaultSettings")) {
        Some(payload) => {
            let issues = payload_issues(payload);
            match issues.first() {
                Some(first) => {
                    payload_set_aside = true;
                    fatal_payload(notices, file, &format!("{path}.defaultSettings"), first);
                    None
                }
                None => Some(payload.clone()),
            }
        }
        None => None,
    };
    match parse_entry(os, &value, Some(payload)) {
        Ok(entry) => Some(Value::Object(entry)),
        Err(_) if payload_set_aside => None,
        Err(issues) => {
            let summary = summarize(&issues);
            let entry = value.as_object();
            let refuses = entry.and_then(|entry| field(entry, "onFailure")).is_some_and(|value| value.as_str() != Some("continue"));
            let mut set_aside = |message: String, notices: &mut Vec<Notice>| {
                if refuses {
                    deferred.push(Deferred { key: os, message });
                } else {
                    record(notices, file, &path, message, true, false);
                }
            };
            if let Some(payload) = entry.and_then(|entry| field(entry, "defaultSettings")) {
                if payload_issues(payload).is_empty() {
                    let behavior = entry.and_then(|entry| field(entry, "outputBehavior"));
                    if behavior.is_some_and(|behavior| !matches!(behavior.as_str(), Some("replace" | "merge"))) {
                        set_aside(format!("Invalid entry was ignored: {summary}. Its \"defaultSettings\" static payload was NOT kept: \"outputBehavior\" is unrecognized, so whether the payload replaces or merges over this source's settings is unknown. No policy helper runs on {os} from this entry."), notices);
                        return None;
                    }
                    record(notices, file, &path, format!("Invalid entry: its helper fields were ignored ({summary}), but its \"defaultSettings\" static payload was kept. No policy helper runs on {os} from this entry."), true, false);
                    let mut kept = Doc::new();
                    kept.insert("defaultSettings".into(), payload.clone());
                    if let Some(behavior) = behavior {
                        kept.insert("outputBehavior".into(), behavior.clone());
                    }
                    return Some(Value::Object(kept));
                }
            }
            set_aside(format!("Invalid entry was ignored: {summary}. No policy helper runs on {os} from this entry."), notices);
            None
        }
    }
}

fn validate_map(value: Value, file: &str, notices: &mut Vec<Notice>) -> Option<Value> {
    if value.is_null() {
        return None;
    }
    let Value::Object(map) = value else {
        record(
            notices,
            file,
            "policyHelpers",
            format!(
                "\"policyHelpers\" could not be parsed: expected an object mapping OS keys ({}) to helper entries, plus an optional \"default\" settings payload ({}). When delivered from an OS-admin policy source (MDM or the managed settings file), Claude Code will not start until this is fixed.",
                OS_KEYS.join(", "),
                invalid_type("object", Some(&value))
            ),
            false,
            true,
        );
        return Some(Value::Object(Doc::new()));
    };
    for key in ["defaultSettings", "managedSettings", "appendSystemPrompt", "claudeMd"] {
        if present(&map, key) {
            record(notices, file, "policyHelpers", format!("\"{key}\" directly on the policyHelpers map is ignored \u{2014} static fallback payloads go on a per-OS entry's \"defaultSettings\" or the map's \"default\" key (a managed-settings object), and helper-output keys come from the helper's stdout. The intended content will NOT apply from here."), true, false);
        }
    }
    for key in ["policyHelper", "policyHelpers"] {
        if present(&map, key) {
            record(notices, file, "policyHelpers", format!("\"{key}\" inside the policyHelpers map is ignored \u{2014} \"policyHelper\" and \"policyHelpers\" are TOP-LEVEL settings keys; the map's keys are the per-OS entries and \"default\". The nested config will NOT apply from here."), true, false);
        }
    }
    for key in ENTRY_FIELDS.iter().filter(|key| **key != "defaultSettings") {
        if present(&map, key) {
            let tail = match *key {
                "script" | "interpreter" => "; inline scripts are per-OS only (the singular policyHelper key takes a path)",
                "outputBehavior" | "onFailure" | "retries" => "",
                _ => ", or on the singular policyHelper key",
            };
            record(notices, file, "policyHelpers", format!("\"{key}\" directly on the policyHelpers map is ignored \u{2014} helper configs go on a per-OS entry (policyHelpers.{}){tail}. No helper runs from this field here.", OS_KEYS.join("/")), true, false);
        }
    }
    let mut out = Doc::new();
    let mut deferred = Vec::new();
    for key in MAP_KEYS {
        let Some(value) = map.get(key).cloned() else { continue };
        let kept = if key == "default" {
            if value.is_null() {
                None
            } else {
                match payload_issues(&value).first() {
                    Some(first) => {
                        fatal_payload(notices, file, "policyHelpers.default", first);
                        None
                    }
                    None => Some(value),
                }
            }
        } else {
            validate_os_entry(key, value, file, notices, &mut deferred)
        };
        if let Some(kept) = kept {
            out.insert(key.to_string(), kept);
        }
    }
    for Deferred { key, message } in deferred {
        let path = format!("policyHelpers.{key}");
        let serving = chain_of(key)
            .into_iter()
            .find(|os| out.get(*os).and_then(|entry| entry.get("defaultSettings")).is_some_and(|payload| !payload.is_null()))
            .map(|os| format!("{os}.defaultSettings"))
            .or_else(|| out.contains_key("default").then(|| "default".to_string()));
        match serving {
            Some(slot) => record(notices, file, &path, format!("{message} Its \"onFailure\" requires the helper; the \"policyHelpers.{slot}\" static payload serves in its place."), true, false),
            None => record(notices, file, &path, format!("{message} Its \"onFailure\" requires the helper, so when delivered from an OS-admin policy source (MDM or the managed settings file), Claude Code will not start until this is fixed."), false, true),
        }
    }
    Some(Value::Object(out))
}

#[derive(Clone, Debug, PartialEq)]
struct Entry {
    path: Option<String>,
    script: Option<String>,
    interpreter: Option<String>,
    timeout_ms: Option<u64>,
    refresh_interval_ms: Option<u64>,
    retries: Option<u64>,
    on_failure: Option<String>,
    output_behavior: Option<String>,
}

impl Entry {
    fn read(value: &Value) -> Option<Entry> {
        let entry = value.as_object()?;
        let text = |key: &str| field(entry, key).and_then(Value::as_str).map(str::to_string);
        let number = |key: &str| field(entry, key).and_then(Value::as_u64);
        Some(Entry {
            path: text("path"),
            script: text("script"),
            interpreter: text("interpreter"),
            timeout_ms: number("timeoutMs"),
            refresh_interval_ms: number("refreshIntervalMs"),
            retries: number("retries"),
            on_failure: text("onFailure"),
            output_behavior: text("outputBehavior"),
        })
    }

    fn merges(&self) -> bool {
        self.output_behavior.as_deref() == Some("merge")
    }

    fn tuple(&self) -> Option<String> {
        use sha2::Digest;
        let command = match (&self.path, &self.script, self.interpreter.as_deref()) {
            (Some(path), _, _) if !path.is_empty() => Value::String(path.clone()),
            (_, Some(script), Some(interpreter @ ("sh" | "pwsh"))) if !script.is_empty() => {
                let quoted = Value::String(script.clone()).to_string();
                let digest = hex(&sha2::Sha256::digest(quoted.as_bytes()));
                let mut object = Doc::new();
                object.insert("interpreter".into(), interpreter.into());
                object.insert("script".into(), digest.into());
                Value::Object(object)
            }
            _ => return None,
        };
        let timeout = self.timeout_ms.map_or(Value::Null, Value::from);
        let refresh = self.refresh_interval_ms.map_or(Value::Null, Value::from);
        Some(Value::Array(vec![command, timeout, refresh]).to_string())
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn sha256_hex(text: &str) -> String {
    use sha2::Digest;
    hex(&sha2::Sha256::digest(text.as_bytes()))
}

fn describe_tuple(tuple: &str) -> Option<String> {
    let Ok(Value::Array(parts)) = serde_json::from_str::<Value>(tuple) else { return None };
    let shown = match parts.first() {
        Some(Value::String(path)) if !path.is_empty() => {
            let plain = ascii(path);
            let long = plain.chars().count() > 256;
            let mut shown = if long {
                let chars: Vec<char> = plain.chars().collect();
                let omitted = chars.len() - 180 - 60;
                Value::String(format!(
                    "{}\u{2026}({omitted} chars omitted)\u{2026}{}",
                    chars[..180].iter().collect::<String>(),
                    chars[chars.len() - 60..].iter().collect::<String>()
                ))
                .to_string()
            } else {
                Value::String(plain.clone()).to_string()
            };
            if long || plain != *path {
                shown = format!("{shown} sha256:{}", &sha256_hex(&Value::String(path.clone()).to_string())[..32]);
            }
            shown
        }
        Some(Value::Object(script)) => {
            let interpreter = script.get("interpreter")?.as_str()?;
            let digest = script.get("script")?.as_str()?;
            format!("script for {interpreter} sha256:{}", digest.chars().take(32).collect::<String>())
        }
        _ => return None,
    };
    let mut timing = Vec::new();
    for (name, value) in [("timeout", parts.get(1)), ("refresh", parts.get(2))] {
        match value {
            Some(Value::Null) | None => {}
            Some(Value::Number(ms)) => timing.push(format!("{name} {ms}ms")),
            Some(_) => timing.push(format!("{name} ?")),
        }
    }
    Some(if timing.is_empty() { shown } else { format!("{shown} ({})", timing.join(", ")) })
}

fn named(tuple: Option<&str>) -> String {
    tuple.and_then(describe_tuple).unwrap_or_else(|| "it configures".into())
}

fn refuses_on_failure(entry: Option<&Entry>, remote: bool) -> bool {
    match entry.and_then(|entry| entry.on_failure.as_deref()) {
        None => !remote,
        Some(value) => value != "continue",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Code {
    ExitNonzero,
    TimedOut,
    NotAFile,
    InterpreterUnavailable,
    BadPath,
    Oversize,
    ParseFailed,
    EnvelopeInvalid,
    SchemaRejected,
}

impl Code {
    fn name(self) -> &'static str {
        match self {
            Code::ExitNonzero => "exit_nonzero",
            Code::TimedOut => "timed_out",
            Code::NotAFile => "not_a_file",
            Code::InterpreterUnavailable => "interpreter_unavailable",
            Code::BadPath => "bad_path",
            Code::Oversize => "oversize",
            Code::ParseFailed => "parse_failed",
            Code::EnvelopeInvalid => "envelope_invalid",
            Code::SchemaRejected => "schema_rejected",
        }
    }

    fn retried(self) -> bool {
        matches!(self, Code::ExitNonzero | Code::TimedOut | Code::NotAFile | Code::InterpreterUnavailable)
    }
}

#[derive(Clone, Debug)]
struct Failure {
    error: String,
    code: Code,
}

fn failed(error: impl Into<String>, code: Code) -> Failure {
    Failure { error: error.into(), code }
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Output {
    managed_settings: Option<Doc>,
    append_system_prompt: Option<String>,
    claude_md: Option<String>,
}

struct Ran {
    output: Output,
    warnings: Vec<Notice>,
}

struct Plan {
    file: String,
    args: Vec<String>,
    input: Option<String>,
    routed: Option<&'static str>,
    ps1_path: Option<String>,
}

const PWSH_ARGS: [&str; 4] = ["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass"];
const PSMODULEPATH_VAR: &str = "CLAUDE_CODE_POLICY_HELPER_PSMODULEPATH";
const PS1_PATH_VAR: &str = "CLAUDE_CODE_POLICY_HELPER_PS1_PATH";

fn pwsh_command(body: &str) -> String {
    format!(
        "$env:PSModulePath = $env:{PSMODULEPATH_VAR}; if ($ExecutionContext.SessionState.LanguageMode -eq 'FullLanguage') {{ try {{ [Console]::OutputEncoding = [System.Text.UTF8Encoding]::new() }} catch {{}} }}; $LASTEXITCODE = 0; try {{ {body} }} catch {{ Write-Error $_; exit 1 }}; exit $LASTEXITCODE"
    )
}

fn pwsh() -> Option<String> {
    if !windows() {
        return None;
    }
    [
        "C:\\Program Files\\PowerShell\\7\\pwsh.exe",
        "C:\\Program Files\\PowerShell\\7-preview\\pwsh.exe",
        "C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe",
    ]
    .into_iter()
    .find(|candidate| std::path::Path::new(candidate).is_file())
    .map(str::to_string)
}

fn routed_pwsh(args: Vec<String>, input: Option<String>, ps1_path: Option<String>) -> Result<Plan, Failure> {
    match pwsh() {
        Some(file) => Ok(Plan { file, args, input, routed: Some("pwsh"), ps1_path }),
        None => Err(failed(
            "PowerShell not found at any of its stock install locations on C: (fixed absolute candidates only; PATH is never consulted)",
            Code::InterpreterUnavailable,
        )),
    }
}

fn plan(entry: &Entry) -> Result<Plan, Failure> {
    let pwsh_args = |body: String| PWSH_ARGS.iter().map(|arg| arg.to_string()).chain(["-Command".to_string(), body]).collect::<Vec<_>>();
    if let Some(script) = &entry.script {
        if entry.interpreter.as_deref() == Some("sh") {
            return Ok(Plan { file: "/bin/sh".into(), args: vec!["-s".into()], input: Some(script.clone()), routed: Some("sh"), ps1_path: None });
        }
        return routed_pwsh(pwsh_args(pwsh_command("Invoke-Expression (@($input) -join [char]10)")), Some(script.clone()), None);
    }
    let Some(path) = &entry.path else { return Err(failed("no path or script configured", Code::BadPath)) };
    if !windows() || !ps1(path) {
        return Ok(Plan { file: path.clone(), args: Vec::new(), input: None, routed: None, ps1_path: None });
    }
    routed_pwsh(pwsh_args(pwsh_command(&format!("& ($env:{PS1_PATH_VAR})"))), None, Some(path.clone()))
}

fn path_check(path: &str, per_os: bool, remote: bool) -> Option<String> {
    if windows() {
        if !win32_absolute(path) {
            return Some(format!("path must be absolute: {path}"));
        }
        let lower = path.to_lowercase();
        if per_os && !(lower.ends_with(".exe") || lower.ends_with(".ps1")) {
            return Some(format!("path must end in .exe or .ps1 on Windows: {path}"));
        }
        if !per_os && !lower.ends_with(".exe") {
            return Some(format!("path must end in .exe on Windows: {path}"));
        }
        if ps1_wildcard(path) {
            return Some(format!("{PS1_WILDCARD}: {path}"));
        }
        let s = path.replace('/', "\\");
        let unc = s.starts_with("\\\\") && !(s.len() >= 4 && matches!(s.as_bytes()[2], b'?' | b'.') && s.as_bytes()[3] == b'\\');
        if remote && unc {
            return Some(format!("path must not be a UNC, network-automount (/net, /Network/Servers, or macOS /.vol /.file /.nofollow /.resolve) or kernel magic-link (/proc, /dev/fd) path when delivered via remote managed settings: {path}"));
        }
        if !win32_normalized(path, false, true) {
            return Some(format!("path must be a drive-qualified (C:\\...) or UNC path in normalized form (no \".\" or \"..\" segments, no doubled or trailing separators, no \":\" or trailing \".\"/space in a component, no device-namespace prefix): {path}"));
        }
        return None;
    }
    if !path.starts_with('/') {
        return Some(format!("path must be absolute: {path}"));
    }
    if remote && (network_root(path) || magic_link(path)) {
        return Some(format!("path must not be a UNC, network-automount (/net, /Network/Servers, or macOS /.vol /.file /.nofollow /.resolve) or kernel magic-link (/proc, /dev/fd) path when delivered via remote managed settings: {path}"));
    }
    if !posix_normalized(path, false) {
        return Some(format!("path must be in normalized form (no \".\" or \"..\" segments, no doubled or trailing separators): {path}"));
    }
    None
}

fn runnable(entry: &Entry, per_os: bool, remote: bool) -> Option<String> {
    if entry.script.is_none() && entry.interpreter.is_none() {
        return match &entry.path {
            Some(path) => path_check(path, per_os, remote),
            None => Some("path must be a string".into()),
        };
    }
    if !per_os {
        return Some("inline scripts are not supported on the singular policyHelper key".into());
    }
    if entry.path.is_some() {
        return Some("exactly one of path/script must be configured".into());
    }
    let os = if windows() { "windows" } else { "linux" };
    let script = entry.script.clone().map_or(Value::Null, Value::String);
    script_issues(os, &script)
        .into_iter()
        .next()
        .or_else(|| interpreter_issue(os, &entry.interpreter.clone().map_or(Value::Null, Value::String)))
}

fn drop_vars(env: &mut Vec<(String, String)>, names: &[&str], prefixes: &[&str], upper: bool) {
    env.retain(|(name, _)| {
        let name = if upper { name.to_uppercase() } else { name.clone() };
        !(names.contains(&name.as_str()) || prefixes.iter().any(|prefix| name.starts_with(prefix)))
    });
}

fn set_var(env: &mut Vec<(String, String)>, name: &str, value: &str) {
    env.retain(|(existing, _)| existing != name);
    env.push((name.to_string(), value.to_string()));
}

fn os_admin_env() -> Vec<(String, String)> {
    let managed = crate::config::settings_sources().into_iter().find(|(name, _)| name == "policySettings").and_then(|(_, source)| source.get("env").cloned());
    os_admin_env_from(crate::config::launch_env_vars(), |name| crate::runtime_env::var_os(name).is_some(), managed.as_ref())
}

fn os_admin_env_from(launch: Vec<(String, String)>, still_set: impl Fn(&str) -> bool, managed: Option<&Value>) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = launch.into_iter().filter(|(name, _)| still_set(name)).collect();
    for (name, value) in managed.and_then(Value::as_object).into_iter().flatten() {
        let Some(value) = value.as_str() else { continue };
        let key = if windows() { env.iter().find(|(existing, _)| existing.eq_ignore_ascii_case(name)).map(|(existing, _)| existing.clone()) } else { None };
        set_var(&mut env, key.as_deref().unwrap_or(name), value);
    }
    env
}

fn interpreter_env(mut env: Vec<(String, String)>, plan: &Plan) -> Vec<(String, String)> {
    match plan.routed {
        None => env,
        Some("sh") => {
            drop_vars(
                &mut env,
                &[
                    "ENV", "BASH_ENV", "SHELLOPTS", "PS4", "GCONV_PATH", "IFS", "PWD", "CDPATH", "OLDPWD", "TMOUT", "POSIXLY_CORRECT", "BASHOPTS",
                    "BASH_COMPAT", "EXECIGNORE", "BASH_SOURCE_PATH", "BASH_LOADABLES_PATH", "GLOBIGNORE", "GLOBSORT", "LOCPATH", "PATH_LOCALE",
                    "NLSPATH", "LANG", "TMPDIR", "TMP", "TEMP",
                ],
                &["LD_", "DYLD_", "BASH_FUNC_", "__BASH_FUNC<", "LC_"],
                false,
            );
            set_var(&mut env, "PATH", "/usr/bin:/bin:/usr/sbin:/sbin");
            set_var(&mut env, "LC_ALL", "C");
            env
        }
        Some(_) => {
            drop_vars(
                &mut env,
                &["DEVPATH", "__PSLOCKDOWNPOLICY", "PSMODULEANALYSISCACHEPATH", "PSMODULEPATH", "PATH", "PATHEXT", "COMSPEC", "TERM", PSMODULEPATH_VAR, PS1_PATH_VAR],
                &["DOTNET_", "COMPLUS_", "COR_", "CORECLR_", "APPDOMAIN_MANAGER_"],
                true,
            );
            let dir = plan.file.rsplit_once('\\').map_or(plan.file.as_str(), |(dir, _)| dir).to_string();
            let mut modules: Vec<String> = Vec::new();
            for entry in [
                format!("{dir}\\Modules"),
                "C:\\Program Files\\PowerShell\\Modules".into(),
                "C:\\Program Files\\WindowsPowerShell\\Modules".into(),
                "C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\Modules".into(),
            ] {
                if !modules.contains(&entry) {
                    modules.push(entry);
                }
            }
            let modules = modules.join(";");
            let mut path: Vec<String> = Vec::new();
            for entry in [dir.clone(), "C:\\Windows\\System32".into(), "C:\\Windows".into(), "C:\\Windows\\System32\\Wbem".into(), "C:\\Windows\\System32\\WindowsPowerShell\\v1.0".into()] {
                if !path.contains(&entry) {
                    path.push(entry);
                }
            }
            set_var(&mut env, "PSModulePath", &modules);
            set_var(&mut env, PSMODULEPATH_VAR, &modules);
            set_var(&mut env, "PATH", &path.join(";"));
            set_var(&mut env, "PATHEXT", ".COM;.EXE;.BAT;.CMD;.VBS;.VBE;.JS;.JSE;.WSF;.WSH;.MSC");
            set_var(&mut env, "COMSPEC", "C:\\Windows\\System32\\cmd.exe");
            set_var(&mut env, "TERM", "dumb");
            if let Some(ps1_path) = &plan.ps1_path {
                set_var(&mut env, PS1_PATH_VAR, ps1_path);
            }
            env
        }
    }
}

pub(crate) const CREDENTIAL_VARS: &[&str] = &[
    "ANTHROPIC_API_KEY", "CLAUDE_CODE_OAUTH_TOKEN", "CLAUDE_CODE_ARTIFACTS_API_TOKEN", "CLAUDE_CODE_MEMORY_API_TOKEN", "CLAUDE_CODE_SLACK_TAG_TOKEN",
    "ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_FOUNDRY_API_KEY", "ANTHROPIC_FOUNDRY_AUTH_TOKEN", "ANTHROPIC_AWS_API_KEY", "ANTHROPIC_CUSTOM_HEADERS",
    "AWS_SECRET_ACCESS_KEY", "AWS_SESSION_TOKEN", "AWS_BEARER_TOKEN_BEDROCK", "GOOGLE_APPLICATION_CREDENTIALS", "GOOGLE_GHA_CREDS_PATH",
    "AZURE_CLIENT_SECRET", "IDENTITY_HEADER", "MSI_SECRET", "AZURE_CLIENT_CERTIFICATE_PATH", "AZURE_CLIENT_CERTIFICATE_PASSWORD", "AZURE_PASSWORD",
    "AZURE_FEDERATED_TOKEN_FILE", "AWS_WEB_IDENTITY_TOKEN_FILE", "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI", "AWS_CONTAINER_CREDENTIALS_FULL_URI",
    "AWS_CONTAINER_AUTHORIZATION_TOKEN", "AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE", "CLOUDSDK_AUTH_ACCESS_TOKEN", "GOOGLE_OAUTH_ACCESS_TOKEN",
    "CLAUDE_CODE_OAUTH_REFRESH_TOKEN", "HF_TOKEN", "HUGGING_FACE_HUB_TOKEN", "HUGGINGFACEHUB_API_TOKEN", "NODE_AUTH_TOKEN", "NUGET_AUTH_TOKEN",
    "CARGO_REGISTRY_TOKEN", "TWINE_PASSWORD", "TWINE_USERNAME", "PYPI_TOKEN", "PYPI_API_TOKEN", "UV_PUBLISH_TOKEN", "UV_PUBLISH_PASSWORD",
    "UV_PUBLISH_USERNAME", "FLIT_PASSWORD", "FLIT_USERNAME", "HATCH_INDEX_AUTH", "HATCH_INDEX_USER", "GEM_HOST_API_KEY", "MATURIN_PYPI_TOKEN",
    "MATURIN_PASSWORD", "MATURIN_USERNAME", "CONAN_LOGIN_USERNAME", "CONAN_PASSWORD", "ANACONDA_API_TOKEN", "BINSTAR_API_TOKEN", "VAULT_TOKEN",
    "VAULT_AUTH_TOKEN", "VAULT_ROLE_ID", "VAULT_SECRET_ID", "CONSUL_HTTP_TOKEN", "CONSUL_HTTP_AUTH", "NOMAD_TOKEN", "NOMAD_HTTP_AUTH",
    "CI_REGISTRY_USER", "CI_DEPLOY_USER", "JF_USER", "FASTLANE_SESSION", "MATCH_GIT_BASIC_AUTHORIZATION", "SONAR_TOKEN", "SONARQUBE_SCANNER_PARAMS",
    "SONAR_SCANNER_JSON_PARAMS", "SLACK_WEBHOOK_URL", "SLACK_WEBHOOK", "DISCORD_WEBHOOK", "DISCORD_WEBHOOK_URL", "TEAMS_WEBHOOK_URL",
    "MS_TEAMS_WEBHOOK_URI", "ANTHROPIC_IDENTITY_TOKEN", "ANTHROPIC_IDENTITY_TOKEN_FILE", "CLOUDSDK_AUTH_ACCESS_TOKEN_FILE",
    "CLOUDSDK_AUTH_AUTHORIZATION_TOKEN_FILE", "AZURE_AUTH_LOCATION", "ACTIONS_ID_TOKEN_REQUEST_TOKEN", "ACTIONS_ID_TOKEN_REQUEST_URL",
    "ACTIONS_RUNTIME_TOKEN", "ACTIONS_RUNTIME_URL", "ALL_INPUTS", "VSS_NUGET_EXTERNAL_FEED_ENDPOINTS",
    "ARTIFACTS_CREDENTIALPROVIDER_EXTERNAL_FEED_ENDPOINTS", "VSS_NUGET_ACCESSTOKEN", "ARTIFACTS_CREDENTIALPROVIDER_ACCESSTOKEN", "COMPOSER_AUTH",
    "OVERRIDE_GITHUB_TOKEN", "DEFAULT_WORKFLOW_TOKEN", "SSH_SIGNING_KEY",
];

const LOADER_VARS: &[&str] = &[
    "NODE_OPTIONS", "NODE_PATH", "BASH_ENV", "ENV", "SHELLOPTS", "BASHOPTS", "PS4", "PERLLIB", "GEM_PATH", "GEM_HOME", "JAVA_TOOL_OPTIONS",
    "_JAVA_OPTIONS", "JDK_JAVA_OPTIONS", "IBM_JAVA_OPTIONS", "OPENJ9_JAVA_OPTIONS", "CLASSPATH", "BUN_OPTIONS", "MONO_PATH", "R_PROFILE_USER",
    "DEVPATH", "GCONV_PATH", "OPENSSL_CONF", "OPENSSL_MODULES", "OPENSSL_ENGINES", "KRB5_CONFIG", "GTK_PATH", "QT_PLUGIN_PATH", "GIO_MODULE_DIR",
    "FPATH", "IFS", "CDPATH", "SSH_ASKPASS", "SSH_ASKPASS_REQUIRE", "SASL_PATH", "PHPRC", "PHP_INI_SCAN_DIR", "PATH", "COMSPEC", "ZDOTDIR",
    "XDG_CONFIG_HOME", "PSMODULEPATH", "SYSTEMROOT", "WINDIR", "SYSTEMDRIVE", "PATHEXT",
];
const LOADER_PREFIXES: &[&str] = &[
    "LD_", "DYLD_", "BASH_FUNC_", "__BASH_FUNC<", "PYTHON", "PERL5", "RUBY", "LUA_", "DOTNET_", "COMPLUS_", "COR_", "CORECLR_",
    "APPDOMAIN_MANAGER_", "GIT_",
];
const EMPTY_HOME: &str = "/var/empty/claude-code-policy-helper";

fn secret_word(name: &str) -> bool {
    static WORDS: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?i)((^|_)(TOKEN|SECRET|PASSWORD|PASSWD|PASSPHRASE|KEY|AUTH|COOKIE|PAT|DSN|WEBHOOK|CREDENTIAL|CREDENTIALS|CREDS|APIKEY|ACCESSKEY|SECRETKEY|ACCOUNTKEY|PRIVATEKEY|AUTHKEY|SSHKEY|SIGNINGKEY|MASTERKEY|DEPLOYKEY|ENCRYPTIONKEY|PGPASSWORD|SSHPASS|(KEY|SECRET|PASSWORD|CREDENTIAL)S)|_(PWD|PASS|JWT)|(TOKEN|SECRET|PASSWORD|PASSWD|PASSPHRASE))($|[_0-9])").expect("secret pattern")
    });
    WORDS.is_match(name)
}

fn split_case(name: &str) -> String {
    static LOWER_UPPER: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"([a-z0-9])([A-Z])").expect("case pattern"));
    static UPPER_RUN: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"([A-Z])([A-Z][a-z])").expect("case pattern"));
    let name = LOWER_UPPER.replace_all(name, "${1}_${2}");
    UPPER_RUN.replace_all(&name, "${1}_${2}").into_owned()
}

fn snake(name: &str) -> String {
    split_case(&name.replace("OAuth", "Oauth").replace("NextAuth", "Nextauth"))
}

pub(crate) fn connection_string(name: &str) -> bool {
    static PATTERN: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(?i)CONN(ECT(ION)?)?_?STR(ING)?S?($|[_0-9])").expect("conn pattern"));
    PATTERN.is_match(name) || PATTERN.is_match(&snake(name))
}

pub(crate) fn bundler_credential(name: &str) -> bool {
    static MIRROR: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?i)^(?:[A-Za-z0-9]+(?:___[A-Za-z0-9]+)*__)+[A-Za-z]{2,}$").expect("mirror pattern")
    });
    let upper = name.to_uppercase();
    let Some(rest) = upper.strip_prefix("INPUT_BUNDLE_").or_else(|| upper.strip_prefix("BUNDLE_")) else { return false };
    let option = ["BUILD", "LOCAL", "MIRROR", "PATH", "WITH", "WITHOUT", "CACHE", "DISABLE", "IGNORE", "ONLY"]
        .iter()
        .any(|option| rest.strip_prefix(&format!("{option}__")).is_some_and(|tail| !MIRROR.is_match(tail)));
    let word: String = rest.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
    !option && word.contains("__")
}

pub(crate) fn secret_name(name: &str) -> bool {
    static GIT_CONFIG_KEY: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^GIT_CONFIG_KEY_[0-9][A-Za-z0-9_]*$").expect("git key pattern"));
    let trimmed = if name.len() >= 6 && name.is_char_boundary(6) && name[..6].eq_ignore_ascii_case("AUTH0_") { &name[6..] } else { name };
    let flat = trimmed.replace('-', "_");
    (secret_word(&flat) || secret_word(&snake(&flat)) || connection_string(&flat) || bundler_credential(&flat)) && !GIT_CONFIG_KEY.is_match(name)
}

pub(crate) fn registry_credential(name: &str) -> bool {
    let flat = name.replace('-', "_");
    let upper = flat.to_uppercase();
    let prefixed = ["INPUT_", "ORG_GRADLE_PROJECT_", "POETRY_PYPI_TOKEN_", "POETRY_HTTP_BASIC_", "CARGO_REGISTRIES_", "CONAN_LOGIN_USERNAME_", "CONAN_PASSWORD_"]
        .iter()
        .any(|prefix| upper.starts_with(prefix));
    if !prefixed {
        return false;
    }
    let bare = upper.strip_prefix("INPUT_").unwrap_or(&upper);
    static USER: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?i)USER(?:_?NAME)?_?[0-9]*$").expect("user pattern"));
    bare.starts_with("POETRY_HTTP_BASIC_") || bare.starts_with("CONAN_LOGIN_USERNAME_") || USER.is_match(&flat) || secret_name(&flat)
}

fn remote_env(env: Vec<(String, String)>) -> Vec<(String, String)> {
    let scrub_listed = scrub::scrub_requested();
    let secret = |name: &str, value: &str| {
        let upper = name.to_uppercase();
        CREDENTIAL_VARS.iter().any(|var| *var == upper || format!("INPUT_{var}") == upper)
            || matches!(upper.as_str(), "GITHUB_TOKEN" | "GH_TOKEN")
            || scrub::listed(name, scrub_listed)
            || secret_name(name)
            || registry_credential(name)
            || scrub::secret_value(name, value)
    };
    let secret: Vec<String> = env.iter().filter(|(name, value)| secret(name, value)).map(|(name, _)| name.to_uppercase()).collect();
    let loader = |name: &str| {
        let upper = name.to_uppercase();
        LOADER_VARS.contains(&upper.as_str()) || LOADER_PREFIXES.iter().any(|prefix| upper.starts_with(prefix))
    };
    let mut env: Vec<(String, String)> = env.into_iter().filter(|(name, _)| !loader(name) && !secret.contains(&name.to_uppercase())).collect();
    for (name, value) in scrub::respelled(&env) {
        set_var(&mut env, &name, &value);
    }
    set_var(&mut env, "PYTHONNOUSERSITE", "1");
    set_var(&mut env, "GIT_CONFIG_NOSYSTEM", "1");
    if windows() {
        set_var(&mut env, "GIT_CONFIG_GLOBAL", "C:\\Windows\\claude-code-policy-helper");
        set_var(&mut env, "PATH", "C:\\Windows\\System32;C:\\Windows;C:\\Windows\\System32\\Wbem;C:\\Windows\\System32\\WindowsPowerShell\\v1.0");
        set_var(&mut env, "COMSPEC", "C:\\Windows\\System32\\cmd.exe");
        set_var(&mut env, "PSModulePath", "C:\\Program Files\\WindowsPowerShell\\Modules;C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\Modules");
        set_var(&mut env, "PATHEXT", ".COM;.EXE;.BAT;.CMD;.VBS;.VBE;.JS;.JSE;.WSF;.WSH;.MSC");
        set_var(&mut env, "SystemRoot", "C:\\Windows");
        set_var(&mut env, "windir", "C:\\Windows");
        set_var(&mut env, "SystemDrive", "C:");
    } else {
        set_var(&mut env, "GIT_CONFIG_GLOBAL", EMPTY_HOME);
        set_var(&mut env, "PATH", "/usr/bin:/bin:/usr/sbin:/sbin");
        set_var(&mut env, "ZDOTDIR", EMPTY_HOME);
        set_var(&mut env, "XDG_CONFIG_HOME", EMPTY_HOME);
        set_var(&mut env, "PSModulePath", EMPTY_HOME);
    }
    env
}

pub(crate) use scrub::{credential, option_value, proxy_or_git_config, scrub_requested};

pub(crate) mod scrub {
    use regex::Regex;

    use super::{secret_name, split_case};
    use crate::util::re;

    const SCAN_MAX: usize = 8192;
    const BLANK_INDEX: &str = "http://index.invalid/";

    fn utf16_len(text: &str) -> usize {
        text.encode_utf16().count()
    }

    fn head(text: &str, max: usize) -> &str {
        let mut units = 0;
        for (index, c) in text.char_indices() {
            units += c.len_utf16();
            if units > max {
                return &text[..index];
            }
        }
        text
    }

    fn host_like(text: &str) -> bool {
        re!(static LOCAL = r"(?i)^localhost(?::[0-9]+)?(?:[/?#]|$)");
        re!(static DOTTED = r"(?i)^[a-z0-9_-]+(?:\.[a-z0-9_-]+)*\.([a-z0-9-]+)(?::[0-9]+)?(?:[/?#]|$)");
        re!(static PORTED = r"(?i)^[a-z0-9_.-]+:[0-9]+(?:[/?#]|$)");
        LOCAL.is_match(text)
            || DOTTED.captures(text).is_some_and(|found| found[1].chars().any(|c| c.is_ascii_alphabetic()))
            || PORTED.is_match(text)
            || address(text)
    }

    fn address(text: &str) -> bool {
        re!(static IPV4 = r"^[0-9]{1,3}(?:\.[0-9]{1,3}){3}(?::[0-9]+)?(?:[/?#]|$)");
        re!(static IPV6 = r"(?i)^\[[0-9a-f:.]+\](?::[0-9]+)?(?:[/?#]|$)");
        IPV4.is_match(text) || IPV6.is_match(text)
    }

    fn named_host(text: &str) -> bool {
        re!(static NAMED = r"(?i)^([a-z0-9._-]+)(?::[0-9]+)?(?:[/?#]|$)");
        NAMED.captures(text).is_some_and(|found| found[1].chars().any(|c| c.is_ascii_alphabetic())) || address(text)
    }

    fn reference(user: &str, after: &str) -> bool {
        re!(static SPLIT = r"(?is)^([a-z0-9_-]+(?:\.[a-z0-9_-]+)*):[0-9]+([/?#].*)$");
        re!(static VERSION = r"(?i)^(?:v?[0-9]|sha[0-9]*:)");
        let Some(found) = SPLIT.captures(user) else { return false };
        if found[2].contains(['?', '#', '&']) {
            return true;
        }
        if host_like(after) {
            return false;
        }
        if user.ends_with('/') || VERSION.is_match(after) {
            return true;
        }
        !named_host(after)
    }

    fn token_like(text: &str) -> bool {
        re!(static PREFIX = r"^(?:gh[opusr]_|github_pat_|glpat-|xox[abpr]-|sk-|pk-|AKIA|eyJ|ya29\.|npm_)");
        PREFIX.is_match(text)
            || (utf16_len(text) >= 20 && text.chars().any(|c| c.is_ascii_digit()) && text.chars().any(|c| c.is_ascii_alphabetic()))
    }

    fn assignment(text: &str) -> bool {
        let chars: Vec<char> = text.chars().collect();
        let key_char = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-');
        let quote = |c: char| matches!(c, '"' | '\'');
        let opens = |at: usize| {
            at == 0
                || chars[at - 1].is_whitespace()
                || matches!(chars[at - 1], ';' | '&' | '?' | '#' | ',' | '{')
                || (at >= 2 && chars[at - 2] == '/' && chars[at - 1] == ':')
        };
        let mut start = 0;
        while start < chars.len() {
            if !key_char(chars[start]) || (start > 0 && key_char(chars[start - 1])) {
                start += 1;
                continue;
            }
            let mut end = start;
            while end < chars.len() && key_char(chars[end]) {
                end += 1;
            }
            let opened = opens(start) || (start >= 1 && quote(chars[start - 1]) && opens(start - 1));
            let key: String = chars[start..end].iter().collect::<String>().to_lowercase();
            if opened && !jobserver(&chars[start..]) && secret_key(&key) && secret_value_follows(&chars, end) {
                return true;
            }
            start = end;
        }
        false
    }

    fn jobserver(rest: &[char]) -> bool {
        let text: String = rest.iter().collect::<String>().to_lowercase();
        let text = text.trim_start_matches('-');
        text.strip_prefix("jobserver-auth").is_some_and(|tail| tail.trim_start().starts_with(['=', ':']))
    }

    fn secret_key(key: &str) -> bool {
        let words = ["password", "passwd", "pwd", "secret", "token", "signature", "sig", "credential"];
        if words.iter().any(|word| key.ends_with(word) && key.len() - word.len() <= 64) {
            return true;
        }
        for owner in ["account", "access", "api", "private", "subscription"] {
            for separator in ["", "-", "_"] {
                let word = format!("{owner}{separator}key");
                if key.ends_with(&word) && key.len() - word.len() <= 64 {
                    return true;
                }
            }
        }
        key.len() >= 5 && key.ends_with("auth") && matches!(key.as_bytes()[key.len() - 5], b'_' | b'.' | b'-') && key.len() - 5 <= 63
    }

    fn secret_value_follows(chars: &[char], mut at: usize) -> bool {
        let quote = |c: char| matches!(c, '"' | '\'');
        if chars.get(at).is_some_and(|c| quote(*c)) {
            at += 1;
        }
        while chars.get(at).is_some_and(|c| c.is_whitespace()) {
            at += 1;
        }
        if !chars.get(at).is_some_and(|c| matches!(*c, '=' | ':')) {
            return false;
        }
        at += 1;
        while chars.get(at).is_some_and(|c| c.is_whitespace()) {
            at += 1;
        }
        if chars.get(at).is_some_and(|c| quote(*c)) {
            at += 1;
        }
        let value_char = |c: char| !(matches!(c, ';' | '&' | ',' | '"' | '\'') || c.is_whitespace());
        if !chars.get(at).is_some_and(|c| value_char(*c)) {
            return false;
        }
        let rest: String = chars[at..].iter().collect::<String>().to_lowercase();
        let flag = ["true", "false", "none", "null", "yes", "no", "on", "off", "enabled", "disabled", "required", "optional"]
            .iter()
            .any(|word| rest.strip_prefix(word).is_some_and(|tail| tail.chars().next().is_none_or(|c| !value_char(c))));
        !flag
    }

    fn token_header(text: &str) -> bool {
        re!(static TOKEN = r"(?-u:\b)(?:[Tt]oken|TOKEN)\s+");
        let token_char = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '~' | '+' | '=' | '-');
        TOKEN.find_iter(text).any(|found| {
            let rest = &text[found.end()..];
            let run: String = rest.chars().take_while(|c| token_char(*c)).collect();
            let next = rest[run.len()..].chars().next();
            utf16_len(&run) >= 20
                && run.chars().any(|c| c.is_ascii_digit())
                && run.chars().any(|c| c.is_ascii_uppercase())
                && !next.is_some_and(|c| matches!(c, '/' | '.'))
        })
    }

    fn bearer(text: &str) -> bool {
        re!(static BEARER = r"(?-u:\b)(?:Bearer|Basic)\s+");
        let run_char = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '~' | '+' | '/' | '=' | '-');
        BEARER.find_iter(text).any(|found| {
            let rest: Vec<char> = text[found.end()..].chars().collect();
            let run = rest.iter().take_while(|c| run_char(**c)).count();
            if run < 8 {
                return false;
            }
            let digit_first = rest.iter().find(|c| !(c.is_ascii_alphabetic() || matches!(**c, '.' | '_' | '~' | '+' | '/' | '=' | '-'))).is_some_and(|c| c.is_ascii_digit());
            let mut humps = 0;
            let mut index = 0;
            while index + 1 < run {
                if rest[index].is_ascii_lowercase() && rest[index + 1].is_ascii_uppercase() && !rest.get(index + 2).is_some_and(|c| c.is_ascii_lowercase()) {
                    humps += 1;
                    index += 2;
                } else {
                    index += 1;
                }
            }
            let symbol_first = rest.iter().find(|c| !(c.is_ascii_alphanumeric() || matches!(**c, '.' | '-'))).is_some_and(|c| matches!(*c, '_' | '~' | '+' | '/' | '='));
            digit_first || humps >= 2 || symbol_first
        })
    }

    pub(crate) fn credential(text: &str) -> bool {
        re!(static USERINFO = r"^[^\s/@:]+:([^\s@]*)@[^\s/@]+");
        re!(static DRIVE = r"(?i)^[a-z]:[\\/]");
        re!(static ARTIFACT = r"(?i)^(?:[A-Za-z0-9_.-]+(?::[A-Za-z0-9_.-]+)?@sha(?:256|384|512):[0-9a-f]{32,}|npm:(?:@[A-Za-z0-9_.-]+/)?[A-Za-z0-9_.-]+@[A-Za-z0-9_.^~<>=*|+-]*|[a-z_][A-Za-z0-9_.-]*:[A-Za-z0-9_.-]+:v?[0-9][A-Za-z0-9_.+\[\](),-]*@(?:jar|war|ear|aar|apk|aab|pom|zip|tar|tgz|module|klib|exe|dll|so|dylib)?)$");
        re!(static URI_SCHEME = r"(?i)^(?:mailto|sips?|xmpp|im|acct):");
        re!(static WEBHOOK = r"(?i)https://(?:hooks\.slack\.com/(?:services|workflows|triggers)/|(?:ptb\.|canary\.)?discord(?:app)?\.com/api/webhooks/[0-9]+/|[A-Za-z0-9_.-]+\.webhook\.office\.com/webhookb2/)[A-Za-z0-9_/@.~-]{16,}");
        re!(static SONAR = r#"["']?sonar\.login["']?\s*[:=]\s*["']?[^\s"',}]{8,}"#);
        re!(static PRIVATE_KEY = r"-----BEGIN [A-Z ]*PRIVATE KEY(?: BLOCK)?-----");
        re!(static AUTHORIZATION = r#"(?i)(?-u:\b)authorization\s*[:=]\s*["']?[a-z][a-z0-9_-]*\s+[A-Za-z0-9._~+/=-]{8,}"#);
        let text = head(text, SCAN_MAX);
        let userinfo_at = |rest: &str| {
            let first = rest.find(char::is_whitespace).map_or(rest, |end| &rest[..end]);
            let Some(at) = first.rfind('@') else { return false };
            let user = &first[..at];
            if reference(user, &first[at + 1..]) {
                return false;
            }
            user.contains(':') || (!user.contains(['/', '?', '#']) && token_like(user))
        };
        let mut from = 0;
        while let Some(found) = text[from..].find("://") {
            let at = from + found;
            let scheme_before = text[..at].chars().next_back().is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'));
            if scheme_before && userinfo_at(&text[at + 3..]) {
                return true;
            }
            from = at + 3;
        }
        if text.starts_with("//") && userinfo_at(&text[2..]) {
            return true;
        }
        // `^[^\s/@:]+:(?!\/\/)(?![\\/])[^\s@]*@[^\s/@]+`: the lookaheads read
        // the first character after the colon.
        let userinfo = USERINFO.captures(text).is_some_and(|found| !found[1].starts_with(['/', '\\']));
        let address = userinfo && !DRIVE.is_match(text) && !ARTIFACT.is_match(text) && !URI_SCHEME.is_match(text) && {
            let space = text.find(char::is_whitespace).unwrap_or(text.len());
            match text[..space].rfind('@') {
                Some(at) => !reference(&text[..at], &text[at + 1..]),
                None => {
                    let last = text.chars().next_back().map_or(0, char::len_utf8);
                    !reference(&text[..text.len() - last], text)
                }
            }
        };
        address
            || assignment(text)
            || WEBHOOK.is_match(text)
            || SONAR.is_match(text)
            || PRIVATE_KEY.is_match(text)
            || AUTHORIZATION.is_match(text)
            || token_header(text)
            || bearer(text)
    }

    // --- names whose values are reworded rather than dropped

    pub(crate) fn proxy_or_git_config(name: &str) -> bool {
        re!(static PROXY = r"(?i)^(?:(?:https?|ftp|all|no)_proxy|npm_config_(?:https?_)?proxy|npm_config_noproxy|yarn_proxy|(?:yarn|global_agent|docker|claude_code)_(?:https?|no)_proxy|cloudsdk_proxy_[a-z]+|electron_get_use_proxy)$");
        re!(static GIT_CONFIG = r"^GIT_CONFIG_(?:COUNT|PARAMETERS|(?:KEY|VALUE)_[0-9]+)$");
        GIT_CONFIG.is_match(name) || PROXY.is_match(name)
    }

    pub(crate) fn index_var(name: &str) -> bool {
        re!(static PER_REGISTRY = r"(?i)^(?:CARGO_REGISTRIES_[A-Z0-9_]+_INDEX|POETRY_REPOSITORIES_[A-Z0-9_]+_URL|NPM_CONFIG_@[^:]+:REGISTRY)$");
        let key = bare_key(name);
        [
            "PIP_INDEX_URL", "PIP_EXTRA_INDEX_URL", "PIP_FIND_LINKS", "UV_INDEX_URL", "UV_EXTRA_INDEX_URL", "UV_DEFAULT_INDEX", "UV_INDEX",
            "UV_FIND_LINKS", "UV_PUBLISH_URL", "TWINE_REPOSITORY_URL", "FLIT_INDEX_URL", "HATCH_INDEX_REPO", "NPM_CONFIG_REGISTRY", "YARN_REGISTRY",
            "YARN_NPM_REGISTRY_SERVER", "YARN_NPM_PUBLISH_REGISTRY", "COREPACK_NPM_REGISTRY", "BUN_CONFIG_REGISTRY", "GOPROXY",
        ]
        .contains(&key.as_str())
            || PER_REGISTRY.is_match(&key)
    }

    fn bare_key(name: &str) -> String {
        let upper = name.to_uppercase().replace('-', "_");
        upper.strip_prefix("INPUT_").map(str::to_string).unwrap_or(upper)
    }

    fn option_key(name: &str) -> String {
        let upper = name.to_uppercase();
        upper.strip_prefix("INPUT_").unwrap_or(&upper).replace('-', "_")
    }

    const OPTION_VARS: [&str; 18] = [
        "JAVA_TOOL_OPTIONS", "JDK_JAVA_OPTIONS", "_JAVA_OPTIONS", "IBM_JAVA_OPTIONS", "OPENJ9_JAVA_OPTIONS", "MAVEN_OPTS", "GRADLE_OPTS", "MAVEN_ARGS",
        "MAVEN_CONFIG", "ANT_OPTS", "ANT_ARGS", "JAVA_OPTS", "SBT_OPTS", "JVM_OPTS", "LEIN_JVM_OPTS", "ES_JAVA_OPTS", "SONAR_SCANNER_OPTS",
        "SONAR_SCANNER_JAVA_OPTS",
    ];
    const JVM_VARS: [&str; 5] = ["JAVA_TOOL_OPTIONS", "JDK_JAVA_OPTIONS", "_JAVA_OPTIONS", "IBM_JAVA_OPTIONS", "OPENJ9_JAVA_OPTIONS"];

    pub(super) fn secret_value(name: &str, value: &str) -> bool {
        let key = option_key(name);
        !proxy_or_git_config(name) && !index_var(name) && key != "GOFLAGS" && !OPTION_VARS.contains(&key.as_str()) && credential(value)
    }

    pub(crate) const CONFIG_VARS: &[&str] = &[
        "AWS_SHARED_CREDENTIALS_FILE", "AWS_CONFIG_FILE", "CLOUDSDK_CONFIG", "AZURE_CONFIG_DIR", "KUBECONFIG", "NETRC", "PGPASSFILE", "PGSERVICEFILE",
        "DOCKER_CONFIG", "GH_CONFIG_DIR", "GNUPGHOME", "NPM_CONFIG_USERCONFIG", "NPM_CONFIG_GLOBALCONFIG", "SSH_AUTH_SOCK", "GIT_SSH_COMMAND", "GIT_SSH",
        "GIT_ASKPASS", "SSH_ASKPASS", "SSH_AGENT_PID", "TF_CLI_CONFIG_FILE", "WGETRC", "PIP_CONFIG_FILE", "UV_CONFIG_FILE", "RCLONE_CONFIG", "BOTO_CONFIG",
        "BOTO_PATH", "S3CMD_CONFIG", "SOPS_AGE_KEY_FILE", "ANSIBLE_VAULT_PASSWORD_FILE", "ANSIBLE_VAULT_IDENTITY_LIST", "ANSIBLE_CONFIG", "GOAUTH",
        "SBT_CREDENTIALS", "COURSIER_CREDENTIALS", "CONSUL_HTTP_TOKEN_FILE", "SYSTEM_WGETRC", "CLOUDSDK_ROOT_DIR", "M2_HOME", "MAVEN_HOME", "LEIN_HOME",
        "SSLKEYLOGFILE", "GIT_CONFIG_GLOBAL", "GIT_CONFIG_SYSTEM", "XDG_CONFIG_HOME", "XDG_CONFIG_DIRS", "XDG_CACHE_HOME", "XDG_DATA_HOME",
        "XDG_STATE_HOME", "XDG_RUNTIME_DIR", "HELM_REGISTRY_CONFIG", "HELM_REPOSITORY_CONFIG", "HELM_CONFIG_HOME", "REGISTRY_AUTH_FILE",
        "DOCKER_CERT_PATH", "SSL_CLIENT_CERT", "GIT_SSL_CERT", "GIT_SSL_KEY", "PIP_CLIENT_CERT", "PGSSLKEY", "VAULT_CLIENT_KEY", "VAULT_CLIENT_CERT",
        "CONSUL_CLIENT_KEY", "CONSUL_CLIENT_CERT", "NOMAD_CLIENT_KEY", "NOMAD_CLIENT_CERT", "PGSSLCERT", "PGSYSCONFDIR", "CURL_HOME", "CARGO_HOME",
        "COMPOSER_HOME", "GRADLE_USER_HOME", "BUNDLE_CONFIG", "BUNDLE_USER_CONFIG", "BUNDLE_USER_HOME", "BUNDLE_APP_CONFIG", "POETRY_CONFIG_DIR",
        "COURSIER_CONFIG_DIR", "HEX_HOME", "HF_HOME", "HF_TOKEN_PATH", "HF_STORED_TOKENS_PATH", "CONDARC", "BUN_CONFIG_FILE", "GOENV",
        "NPM_CONFIG_PREFIX", "CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE", "CLAUDE_CONFIG_DIR", "ANTHROPIC_CONFIG_DIR", "ANTHROPIC_PROFILE",
        "CLAUDE_CODE_FEDERATION_CACHE_DIR", "CLAUDE_SECURESTORAGE_CONFIG_DIR",
    ];

    fn truthy(value: Option<&str>) -> bool {
        value.is_some_and(|value| matches!(value.trim().to_lowercase().as_str(), "1" | "true" | "yes" | "on"))
    }

    fn falsy(value: Option<&str>) -> bool {
        value.is_some_and(|value| matches!(value.trim().to_lowercase().as_str(), "0" | "false" | "no" | "off"))
    }

    pub(crate) fn scrub_requested() -> bool {
        let scrub = crate::runtime_env::var("CLAUDE_CODE_SUBPROCESS_ENV_SCRUB").ok();
        truthy(scrub.as_deref()) || (truthy(crate::runtime_env::var("GITHUB_ACTIONS").ok().as_deref()) && !falsy(scrub.as_deref()))
    }

    pub(super) fn listed(name: &str, scrub: bool) -> bool {
        let upper = name.to_uppercase();
        scrub && CONFIG_VARS.iter().any(|var| upper == *var || upper == format!("INPUT_{var}"))
    }

    fn primary_index(name: &str) -> Option<&'static str> {
        match bare_key(name).as_str() {
            "PIP_EXTRA_INDEX_URL" | "PIP_FIND_LINKS" => Some("PIP_INDEX_URL"),
            "UV_EXTRA_INDEX_URL" | "UV_INDEX" | "UV_FIND_LINKS" => Some("UV_DEFAULT_INDEX"),
            _ => None,
        }
    }

    fn input_prefixed(name: &str) -> bool {
        name.len() >= 6 && name.is_char_boundary(6) && name[..6].eq_ignore_ascii_case("INPUT_")
    }

    fn url_prefix(piece: &str) -> &str {
        re!(static KEY = r"^[A-Za-z0-9_.-]+=");
        re!(static URL_START = r"(?i)^(?:[a-z][a-z0-9+.-]*://|//)");
        match KEY.find(piece) {
            Some(found) if URL_START.is_match(&piece[found.end()..]) => &piece[..found.end()],
            _ => "",
        }
    }

    fn decoded(text: &str) -> String {
        let bytes = text.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut index = 0;
        while index < bytes.len() {
            if bytes[index] == b'%' {
                let hex = text.get(index + 1..index + 3).and_then(|hex| u8::from_str_radix(hex, 16).ok());
                let Some(byte) = hex else { return text.to_string() };
                out.push(byte);
                index += 3;
            } else {
                out.push(bytes[index]);
                index += 1;
            }
        }
        String::from_utf8(out).unwrap_or_else(|_| text.to_string())
    }

    struct Respelled {
        text: String,
        cut: bool,
        stripped: bool,
    }

    fn clean_url(text: &str) -> Respelled {
        re!(static USERINFO = r"(?i)^([a-z][a-z0-9+.-]*:)?//[^/?#]*@");
        re!(static HTTP = r"(?i)(^|\+)https?$");
        let relative = text.starts_with("//");
        let parsed = reqwest::Url::parse(&if relative { format!("https:{text}") } else { text.to_string() });
        let Ok(mut url) = parsed else {
            let plain = USERINFO.replace(text, "${1}//").into_owned();
            if credential(&plain) {
                return Respelled { text: BLANK_INDEX.into(), cut: true, stripped: false };
            }
            let stripped = plain != text;
            return Respelled { text: plain, cut: false, stripped };
        };
        let stripped = url.password().is_some_and(|password| !password.is_empty()) || (!url.username().is_empty() && HTTP.is_match(url.scheme()));
        if stripped {
            let _ = url.set_username("");
            let _ = url.set_password(None);
        }
        let search = url.query().filter(|query| !query.is_empty()).map(|query| format!("?{query}")).unwrap_or_default();
        let mut cut = false;
        if credential(&decoded(&search)) {
            url.set_query(None);
            url.set_fragment(None);
            cut = true;
        }
        let href = url.as_str();
        let text = if relative { href.strip_prefix("https:").unwrap_or(href).to_string() } else { href.to_string() };
        Respelled { text, cut, stripped }
    }

    fn index_value(name: &str, value: &str) -> Respelled {
        re!(static GOPROXY = r"(?i)^(?:INPUT_)?GOPROXY$");
        re!(static GOPROXY_SPLIT = r"\s*[,|]\s*|\s+");
        re!(static SPACES = r"\s+");
        re!(static SCHEME = r"(?i)^[a-z][a-z0-9+.-]*://");
        re!(static TRAILING = r"[,|\s]+$");
        if value.trim().is_empty() {
            return Respelled { text: value.into(), cut: false, stripped: false };
        }
        let goproxy = GOPROXY.is_match(name);
        let listed = !input_prefixed(name) && primary_index(name).is_some();
        let splitter: Option<&Regex> = if goproxy { Some(&*GOPROXY_SPLIT) } else if listed { Some(&*SPACES) } else { None };
        // `split` with a capturing group keeps the separators as pieces.
        let mut pieces: Vec<&str> = Vec::new();
        match splitter {
            None => pieces.push(value),
            Some(splitter) => {
                let mut last = 0;
                for found in splitter.find_iter(value) {
                    pieces.push(&value[last..found.start()]);
                    pieces.push(found.as_str());
                    last = found.end();
                }
                pieces.push(&value[last..]);
            }
        }
        let (mut cut, mut stripped, mut dropped) = (false, false, false);
        let mut out = String::new();
        for piece in pieces {
            if dropped {
                break;
            }
            let prefix = url_prefix(piece);
            let rest = &piece[prefix.len()..];
            if !rest.starts_with("//") && !SCHEME.is_match(rest) {
                if !piece.trim().is_empty() && credential(piece) {
                    cut = true;
                    stripped = true;
                    out.push_str(if goproxy { "off" } else { BLANK_INDEX });
                } else {
                    out.push_str(piece);
                }
                continue;
            }
            let clean = clean_url(rest);
            stripped |= clean.cut || clean.stripped;
            if clean.cut || (clean.stripped && (goproxy || listed)) {
                cut = true;
                if goproxy {
                    dropped = true;
                    out.push_str("off");
                    continue;
                }
            }
            out.push_str(prefix);
            out.push_str(&clean.text);
        }
        if goproxy {
            out = TRAILING.replace(&out, "").into_owned();
        }
        if !out.is_empty() && credential(&out) {
            return Respelled { text: if goproxy { "off".into() } else { BLANK_INDEX.into() }, cut: true, stripped: true };
        }
        Respelled { text: if out.is_empty() { BLANK_INDEX.into() } else { out }, cut, stripped }
    }

    fn fallback_index(name: &str, value: &str) -> Option<(&'static str, String)> {
        re!(static SEPARATORS = r"\s+|,|\|");
        re!(static HTTP_URL = r"(?i)^https?://");
        if input_prefixed(name) {
            return None;
        }
        let primary = primary_index(name)?;
        let url = SEPARATORS
            .split(value)
            .map(|piece| &piece[url_prefix(piece).len()..])
            .find(|piece| piece.starts_with("//") || HTTP_URL.is_match(piece));
        let origin = url
            .and_then(|url| reqwest::Url::parse(&if url.starts_with("//") { format!("https:{url}") } else { url.to_string() }).ok())
            .map(|url| url.origin().ascii_serialization())
            .filter(|origin| origin != "null")
            .map_or_else(|| BLANK_INDEX.to_string(), |origin| format!("{origin}/"));
        Some((primary, origin))
    }

    pub(crate) fn respelled(env: &[(String, String)]) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = Vec::new();
        let set = |out: &mut Vec<(String, String)>, name: &str, value: String| match out.iter_mut().find(|(existing, _)| existing == name) {
            Some(slot) => slot.1 = value,
            None => out.push((name.to_string(), value)),
        };
        let has = |name: &str| env.iter().any(|(existing, value)| existing == name && !value.is_empty());
        for (name, value) in env {
            if !index_var(name) {
                continue;
            }
            let respelled = index_value(name, value);
            if respelled.text != *value {
                set(&mut out, name, respelled.text.clone());
            }
            if respelled.cut {
                if let Some((primary, origin)) = fallback_index(name, &respelled.text) {
                    let present = has(primary) || (primary == "UV_DEFAULT_INDEX" && has("UV_INDEX_URL"));
                    if !present && !out.iter().any(|(existing, _)| existing == primary) {
                        set(&mut out, primary, origin);
                    }
                }
            }
        }
        for (name, value) in env {
            if let Some(reworded) = option_value(name, value) {
                if reworded != *value {
                    set(&mut out, name, reworded);
                }
            }
        }
        out
    }

    re!(static PLAIN_WORD = r"^[A-Za-z0-9_.,:=/@+~*?-]+$");
    re!(static PLAIN_JVM_WORD = r"^[A-Za-z0-9_.,:=/@+~|*?-]+$");
    re!(static SECRET_PREFIX = r#"(?i)(?:(?-u:\b)(?:Bearer|Basic|token)|authorization\s*[:=]\s*["']?(?:[a-z][a-z0-9_-]*)?|-token\s*[:=])\s*["']?$"#);
    re!(static VALUE_FLAG = r"^(?:-D|--define|-f|--file|-pl|--projects|-rf|--resume-from|-l|--log-file|-t|--toolchains|-gt|--global-toolchains|-itr|--install-toolchains|-P|--activate-profiles|-b|--builder|-T|--threads|-emp|--encrypt-master-password|-ep|--encrypt-password)$");
    re!(static PASSWORD_FLAG = r"^(?:-emp|--encrypt-master-password|-ep|--encrypt-password)$");
    re!(static PASSWORD_FLAG_VALUE = r"(?s)^(?:-emp|--encrypt-master-password|-ep|--encrypt-password)=.");
    re!(static MODULE_FLAG = r"^-(?:-(?:add-opens|add-exports|add-reads|add-modules|limit-modules|patch-module|module-path|upgrade-module-path|class-path|enable-native-access|source|release)|cp|classpath|p)$");
    re!(static HARMLESS_DEFAULT = r"(?i)^-D(?:(?:(?:https?|ftp)\.proxy(?:User|Password)|socksProxy(?:User|Password)|java\.net\.socks\.(?:username|password))=\S*$|[A-Za-z0-9_.-]*trust-?store-?password=changeit$)");

    fn takes_value(word: &str) -> bool {
        settings_value(word) == Some(String::new()) || ivy_value(word) == Some(String::new()) || VALUE_FLAG.is_match(word) || MODULE_FLAG.is_match(word)
    }

    fn settings_value(word: &str) -> Option<String> {
        re!(static EXCLUDED = r"^-(?:show-version|strict-checksums)$");
        re!(static LONG = r"^(?:--?settings|--?global-settings|--?install-settings|--?project-settings|-gs|-is|-ps|-s)(?:=(.+))?$");
        re!(static SHORT = r"^-g?s=?(.+)$");
        if EXCLUDED.is_match(word) {
            return None;
        }
        let found = LONG.captures(word).or_else(|| SHORT.captures(word))?;
        Some(found.get(1).map_or(String::new(), |value| value.as_str().to_string()))
    }

    fn ivy_value(word: &str) -> Option<String> {
        re!(static IVY = r"^-{1,2}(?:ivy|sbt-dir|sbt-boot)(?:=(.+))?$");
        let found = IVY.captures(word)?;
        Some(found.get(1).map_or(String::new(), |value| value.as_str().to_string()))
    }

    fn option_word(word: &str) -> bool {
        re!(static DEFINE = r"(?s)^-D[A-Za-z_][A-Za-z0-9_.-]*=.+$");
        re!(static DEFINE_EMPTY = r"^-D[A-Za-z_][A-Za-z0-9_]*(?:\.[A-Za-z0-9_]+)+=$");
        re!(static DEFINE_BARE = r"^-D[A-Za-z_][A-Za-z_.]*$");
        re!(static LONG = r"(?s)^--[a-z][a-z0-9-]*(?:=.*)?$");
        re!(static SHORT = r"^(?:@|-[A-Za-z]{1,4}[0-9]{0,2}$)");
        re!(static JVM = r"(?s)^-(?:X(?:mx|ms|ss|mn|rs|int|comp|mixed|batch|diag|debug|future|prof|noclassgc|internalversion|check:jni|share:(?:on|off|auto|dump)|verify(?::[a-z]+)?|log(?::.*)?|loggc:.+|bootclasspath(?:/[ap])?:.+|runjdwp:.+|dock:.+|startOnFirstThread|showSettings(?::[a-z]+)?)[0-9kKmMgGtT]*$|XX:[+-]?[A-Za-z][A-Za-z0-9_]*(?:=.*)?$|(?:javaagent|agentlib|agentpath):.|verbose(?::[a-z]+)?$|[ed](?:s?a)(?::[a-z][A-Za-z0-9_$]*(?:\.[A-Za-z0-9_$]+)*(?:\.\.\.)?)?$|(?:server|client|d64|showversion)$|-(?:add-opens|add-exports|add-reads|add-modules|limit-modules|patch-module|module-path|upgrade-module-path|class-path|enable-native-access|illegal-access|enable-preview|source|release)(?:=.*)?$|(?:cp|classpath|p)$)");
        DEFINE.is_match(word)
            || DEFINE_EMPTY.is_match(word)
            || DEFINE_BARE.is_match(word)
            || (word.starts_with("-J-") && option_word(&word[2..]))
            || LONG.is_match(word)
            || JVM.is_match(word)
            || SHORT.is_match(word)
    }

    pub(crate) fn words_credential(words: &[String]) -> bool {
        re!(static UP_TO_EQUALS = r"^[^=]*=");
        let text = words
            .iter()
            .map(|word| if option_word(word) { format!("; {}", if word.contains('=') { UP_TO_EQUALS.replace(word, "").into_owned() } else { String::new() }) } else { word.clone() })
            .collect::<Vec<_>>()
            .join(" ");
        credential(&text)
    }

    fn unwrap_j(word: &str) -> &str {
        if word.starts_with("-J-") { &word[2..] } else { word }
    }

    fn define(word: &str) -> String {
        word.strip_prefix("--define=").map_or_else(|| word.to_string(), |rest| format!("-D{rest}"))
    }

    pub(crate) fn split_words(text: &str) -> Option<Vec<String>> {
        let mut words = Vec::new();
        let mut word = String::new();
        let mut open = false;
        let mut chars = text.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                ' ' | '\t' | '\n' | '\r' => {
                    if open {
                        words.push(std::mem::take(&mut word));
                        open = false;
                    }
                }
                '\'' | '"' => {
                    let mut closed = false;
                    for inner in chars.by_ref() {
                        if inner == c {
                            closed = true;
                            break;
                        }
                        word.push(inner);
                    }
                    if !closed {
                        return None;
                    }
                    open = true;
                }
                _ => {
                    word.push(c);
                    open = true;
                }
            }
        }
        if open {
            words.push(word);
        }
        Some(words)
    }

    fn nested_words(word: &str) -> Option<Vec<String>> {
        re!(static NESTED = r"(?s)^-D[^=]+=\s*(-.*)$");
        let found = NESTED.captures(word)?;
        Some(split_words(&found[1]).unwrap_or_default().iter().map(|word| unwrap_j(word).to_string()).filter(|word| !HARMLESS_DEFAULT.is_match(word)).collect())
    }

    fn unsplittable(word: &str) -> bool {
        re!(static NESTED = r"(?s)^-D[^=]+=\s*(-.*)$");
        NESTED.captures(word).is_some_and(|found| split_words(&found[1]).is_none())
    }

    fn secret_segment(name: &str) -> bool {
        re!(static PARTS = r"[._-]+");
        re!(static SECRET = r"^(?:PASSWORDS?|PASSWD|PASSPHRASE|SECRETS?|TOKENS?|KEYS?|APIKEY|CREDENTIALS?)$");
        re!(static PLAIN = r"^(?:USER(?:NAME)?|ID|IDS|STORE|FILE|FILES|PATH|PATHS|DIR|DIRECTORY|LOCATION|URL|URI|HOST|PORT|ALIAS|TYPE|PREFERENCE|SCHEMES?|ENABLED?|DISABLED?|MODE|CLASS|PROVIDER|ALGORITHM|FORMAT|LENGTH|SIZE|BITS|TIMEOUT|TTL|HEADER|NAME|NAMES|PREFIX|SUFFIX|VERSION|ENCODING|POLICY|COUNT|CACHE|SERVICE|ENDPOINT|REGION|SCOPE|SCOPES|AUDIENCE|ISSUER|EXPIRY|EXPIRATION|ROTATION|REQUIRED|OPTIONAL|SECONDS?|SECS?|MS|MILLIS(?:ECONDS)?|MINUTES?|MINS?|HOURS?|DAYS?|AGE|CAPACITY|RATE|INTERVAL|DELAY|PERIOD|DURATION|VALIDITY|LIFETIME|WINDOW|MAX|MIN|LIMIT|THRESHOLD|BUDGET|RETRY|RETRIES|ATTEMPTS)$");
        let upper = split_case(name).to_uppercase();
        let parts: Vec<&str> = PARTS.split(&upper).filter(|part| !part.is_empty()).collect();
        let last = parts.last().copied().unwrap_or("");
        let before = if parts.len() >= 2 { parts[parts.len() - 2] } else { "" };
        parts.iter().take(parts.len().saturating_sub(1)).any(|part| SECRET.is_match(part))
            && (!PLAIN.is_match(last) || (matches!(last, "ID" | "IDS") && matches!(before, "PASSWORD" | "PASSWORDS" | "PASSWD" | "SECRET" | "SECRETS")))
    }

    pub(crate) fn secret_property(name: &str) -> bool {
        re!(static PARTS = r"[_-]+");
        re!(static SONAR = r"(?i)^sonar\.");
        re!(static SONAR_KEY = r"^(?:projectKey|moduleKey|componentKey|ruleKey|resourceKey)$");
        re!(static CONNECTION = r"(?i)CONN(ECT(ION)?)?_?STR(ING)?S?($|[_0-9])");
        re!(static DIGITS = r"[0-9]+$");
        let lower = name.to_lowercase();
        if matches!(lower.as_str(), "sonar.login" | "sonar.token" | "sonar.password") {
            return true;
        }
        let segment = name.rsplit('.').next().unwrap_or("");
        let words: Vec<String> = PARTS
            .split(&split_case(segment))
            .filter(|word| !word.is_empty())
            .map(|word| DIGITS.replace(&word.to_uppercase(), "").into_owned())
            .filter(|word| !word.is_empty())
            .collect();
        let Some(last) = words.last() else { return false };
        if SONAR.is_match(name) {
            if last == "SECURED" {
                return true;
            }
            if (SONAR_KEY.is_match(segment) || lower == "sonar.pullrequest.key") && !secret_segment(name) {
                return false;
            }
        }
        if secret_name(&segment.replace('-', "_")) || secret_segment(name) || CONNECTION.is_match(&split_case(name).replace(['.', '-'], "_")) {
            return true;
        }
        last == "USERNAME" || (last == "USER" && words.len() > 1)
    }

    pub(crate) fn harmless_value(name: &str, value: &str) -> bool {
        re!(static SCALAR = r"(?i)^(?:[0-9]+[a-z]{0,2}|true|false)$");
        let segment = name.rsplit('.').next().unwrap_or("");
        SCALAR.is_match(value) && !secret_name(&segment.replace('-', "_")) && !secret_segment(name)
    }

    fn secret_assignment(name: &str, value: &str) -> bool {
        re!(static SECRET_ID = r"(?i)(?:PASSWORD|PASSWD|SECRET)S?[._-]ID$");
        re!(static PLAIN_TAIL = r"(?i)(?:user(?:name)?|id|store|file|path|dir|location|url|host|port|alias|type)$");
        let segment = name.rsplit('.').next().unwrap_or("");
        secret_property(name) && (SECRET_ID.is_match(&split_case(name)) || !PLAIN_TAIL.is_match(segment)) && !harmless_value(name, value)
    }

    fn secret_define(name: &str, value: &str) -> bool {
        re!(static PATHISH = r"(?i)^(?:[\\/~]|[a-z]:[\\/]|file:)");
        secret_assignment(name, value) && !PATHISH.is_match(value)
    }

    fn path_value(value: &str) -> bool {
        value.contains(['\\', '/']) || value.starts_with(['@', '~'])
    }

    fn secret_word(word: &str, previous: Option<&str>, scrub: bool) -> bool {
        re!(static DEFINE = r"(?s)^-D([^=]+)=(.+)$");
        re!(static PATH_PROPERTY = r"(?i)^(?:maven\.(?:user\.settings|global\.settings|installation\.settings|project\.settings|settings\.security|repo\.local|home)|settings\.security|gradle\.user\.home|sbt\.(?:boot\.credentials|repository\.config|global\.base|ivy\.home|boot\.directory)|user\.home)$");
        re!(static PLAIN_PROPERTY = r"(?i)^(?:javax\.net\.ssl\.trustStore|java\.io\.tmpdir|java\.security\.egd|java\.library\.path|jna\.library\.path|java\.class\.path|(?:https?|ftp)\.nonProxyHosts|socksNonProxyHosts|jna\.tmpdir|java\.util\.logging\.config\.file|log4j2?\.configurationFile|logback\.configurationFile|logging\.config|user\.dir|file\.encoding|maven\.multiModuleProjectDirectory|library\.jansi\.path|jansi\.tmpdir)$");
        re!(static SONAR = r"(?i)^sonar\.");
        re!(static STORE = r"(?i)key.?store|cert|pkcs|p12|pfx|\.pem$");
        re!(static JVM_FLAG = r"^-(?:X|XX:|javaagent:|agentlib:|agentpath:|verbose|ea(?-u:\b)|da(?-u:\b)|esa$|dsa$|server$|client$|d64$|showversion$|-(?:add-opens|add-exports|add-reads|add-modules|limit-modules|patch-module|module-path|upgrade-module-path|class-path|enable-native-access|illegal-access|enable-preview|source|release)(?-u:\b)|(?:cp|classpath|p)$)");
        if PASSWORD_FLAG_VALUE.is_match(word) {
            return true;
        }
        if let Some(found) = DEFINE.captures(word) {
            let (name, value) = (&found[1], &found[2]);
            if secret_define(name, value) || credential(value) {
                return true;
            }
            if scrub {
                return PATH_PROPERTY.is_match(name)
                    || word.contains('\\')
                    || (!PLAIN_PROPERTY.is_match(name) && !(SONAR.is_match(name) && !secret_property(name) && !STORE.is_match(name)) && path_value(value));
            }
            return false;
        }
        if credential(word) {
            return true;
        }
        scrub && !JVM_FLAG.is_match(word) && !previous.is_some_and(|previous| MODULE_FLAG.is_match(previous)) && path_value(word)
    }

    fn secret_option(word: &str, previous: Option<&str>, scrub: bool) -> bool {
        re!(static NAME = r"^-D([^=]+)=");
        let Some(nested) = nested_words(word) else { return secret_word(word, previous, scrub) };
        let name = NAME.captures(word).map(|found| found[1].to_string()).unwrap_or_default();
        let value = &word[name.len() + 3..];
        unsplittable(word)
            || secret_define(&name, value)
            || words_credential(&nested)
            || nested.iter().enumerate().any(|(index, inner)| {
                secret_word(inner, index.checked_sub(1).map(|previous| nested[previous].as_str()), scrub)
                    || (index + 1 < nested.len() && !option_word(&nested[index + 1]) && SECRET_PREFIX.is_match(inner) && credential(&format!("{inner} {}", nested[index + 1])))
            })
    }

    struct Word {
        raw: String,
        word: String,
        harmless: bool,
        goes: bool,
    }

    fn read_words(word: &Word) -> Vec<String> {
        nested_words(&word.word).unwrap_or_else(|| vec![word.word.clone()])
    }

    pub(crate) fn option_value(name: &str, value: &str) -> Option<String> {
        let key = option_key(name);
        if key == "GOFLAGS" {
            return Some(if utf16_len(value) > SCAN_MAX { String::new() } else { goflags(value) });
        }
        if !OPTION_VARS.contains(&key.as_str()) {
            return None;
        }
        let Some(raw) = (if utf16_len(value) > SCAN_MAX { None } else { split_words(value) }) else { return Some(String::new()) };
        let scrub = scrub_requested();
        let mut words: Vec<Word> = raw
            .iter()
            .enumerate()
            .map(|(index, word)| {
                let defines = index > 0 && matches!(unwrap_j(&raw[index - 1]), "-D" | "--define");
                let read = if defines { format!("-D{word}") } else { define(unwrap_j(word)) };
                Word { raw: word.clone(), harmless: HARMLESS_DEFAULT.is_match(&read), word: read, goes: false }
            })
            .collect();
        for index in 0..words.len() {
            if words[index].harmless {
                continue;
            }
            let previous = index.checked_sub(1).map(|previous| words[previous].word.clone());
            let next_pairs = words.get(index + 1).is_some_and(|next| !next.harmless && !option_word(&next.word));
            let joined = words.get(index + 1).map(|next| format!("{} {}", words[index].word, next.word));
            let goes = words[index].goes
                || secret_option(&words[index].word, previous.as_deref(), scrub)
                || (next_pairs && SECRET_PREFIX.is_match(&words[index].word) && joined.as_deref().is_some_and(credential));
            words[index].goes = goes;
            if goes && words.get(index + 1).is_some_and(|next| !option_word(&next.word)) && SECRET_PREFIX.is_match(&words[index].word) {
                words[index + 1].goes = true;
            }
        }
        for index in 1..words.len() {
            if PASSWORD_FLAG.is_match(&words[index - 1].word) {
                words[index].goes = true;
            }
            if words[index].goes && !unwrap_j(&words[index].raw).starts_with('-') && takes_value(&words[index - 1].word) {
                words[index - 1].goes = true;
            }
        }
        let read_of = |words: &[Word], kept: &[usize]| -> Vec<String> { kept.iter().filter(|index| !words[**index].harmless).flat_map(|index| read_words(&words[*index])).collect() };
        let mut kept: Vec<usize> = (0..words.len()).filter(|index| !words[*index].goes).collect();
        'scan: while words_credential(&read_of(&words, &kept)) {
            let live: Vec<usize> = kept.iter().copied().filter(|index| !words[*index].harmless).collect();
            for size in 2..=4 {
                for start in 0..live.len() {
                    if start + size > live.len() {
                        break;
                    }
                    let window = &live[start..start + size];
                    let text: Vec<String> = window.iter().flat_map(|index| read_words(&words[*index])).collect();
                    if words_credential(&text) {
                        for index in window {
                            words[*index].goes = true;
                        }
                        kept.retain(|index| !words[*index].goes);
                        continue 'scan;
                    }
                }
            }
            for index in &live {
                words[*index].goes = true;
            }
            kept.retain(|index| !words[*index].goes);
        }
        if kept.len() == words.len() {
            return Some(value.to_string());
        }
        let plain: &Regex = if JVM_VARS.contains(&key.as_str()) { &*PLAIN_JVM_WORD } else { &*PLAIN_WORD };
        Some(if kept.iter().all(|index| plain.is_match(&words[*index].raw)) {
            kept.iter().map(|index| words[*index].raw.as_str()).collect::<Vec<_>>().join(" ")
        } else {
            String::new()
        })
    }

    fn goflags(value: &str) -> String {
        re!(static FLAG = r"^--?[A-Za-z0-9_-]+=");
        re!(static DEFINE = r"(?:^|[=\s])--?X[= ]?([^\s=]+)=(.*)$");
        re!(static BARE = r"^([^\s=-][^\s=]*)=(.*)$");
        re!(static TRAILING_X = r"(?:^|=)--?X$");
        re!(static X_WORD = r"(?:^|[=\s])--?X(?-u:\b)");
        struct Part {
            bare: String,
            contribution: String,
            goes: bool,
        }
        let words: Vec<&str> = value.split_whitespace().collect();
        let mut after_x = false;
        let mut parts: Vec<Part> = words
            .iter()
            .map(|word| {
                let bare = word.replace(['"', '\''], "");
                let contribution = FLAG.replace(&bare, "").into_owned();
                let define = DEFINE.captures(&bare).map(|found| (found[1].to_string(), found[2].to_string(), found.get(0).map_or(0, |m| m.start())));
                let assignment = define.or_else(|| if after_x { BARE.captures(&bare).map(|found| (found[1].to_string(), found[2].to_string(), usize::MAX)) } else { None });
                after_x = TRAILING_X.is_match(&bare);
                let goes = match &assignment {
                    None => (X_WORD.is_match(&bare) && !TRAILING_X.is_match(&bare)) || credential(&contribution),
                    Some((key, value, start)) => {
                        let name = key.rsplit('/').next().unwrap_or("");
                        let before = if *start == usize::MAX { "" } else { &bare[..*start] };
                        secret_assignment(name, value) || credential(value) || credential(key) || (!before.is_empty() && credential(before))
                    }
                };
                Part { bare, contribution, goes }
            })
            .collect();
        for start in 0..parts.len() {
            for size in 2..=4 {
                if start + size > parts.len() {
                    break;
                }
                let window = &parts[start..start + size];
                if window.iter().any(|part| part.goes) || window[1..].iter().any(|part| part.bare.starts_with('-')) {
                    break;
                }
                let joined = window.iter().map(|part| part.contribution.as_str()).collect::<Vec<_>>().join(" ");
                if credential(&joined) {
                    for part in &mut parts[start..start + size] {
                        part.goes = true;
                    }
                    break;
                }
            }
        }
        for index in 0..parts.len() {
            if !TRAILING_X.is_match(&parts[index].bare) {
                continue;
            }
            let goes = index + 1 >= parts.len() || parts[index + 1].goes || parts[index].goes;
            parts[index].goes = goes;
            if index + 1 < parts.len() {
                parts[index + 1].goes = goes;
            }
        }
        let mut group: Vec<Option<usize>> = vec![None; words.len()];
        let mut open: Option<(usize, char)> = None;
        for (index, word) in words.iter().enumerate() {
            match open {
                None => {
                    let first = word.chars().next();
                    if let Some(q @ ('"' | '\'')) = first {
                        if !(word.chars().count() > 1 && word.ends_with(q)) {
                            open = Some((index, q));
                            group[index] = Some(index);
                        }
                    }
                }
                Some((start, q)) => {
                    group[index] = Some(start);
                    if word.ends_with(q) {
                        open = None;
                    }
                }
            }
        }
        if let Some((start, _)) = open {
            for index in 0..parts.len() {
                if group[index] == Some(start) {
                    parts[index].goes = true;
                }
            }
        }
        for index in 0..parts.len() {
            if parts[index].goes {
                if let Some(start) = group[index] {
                    for other in 0..parts.len() {
                        if group[other] == Some(start) {
                            parts[other].goes = true;
                        }
                    }
                }
            }
        }
        if parts.iter().all(|part| !part.goes) {
            return value.to_string();
        }
        words
            .iter()
            .enumerate()
            .filter(|(index, word)| !parts[*index].goes && (group[*index].is_some() || PLAIN_WORD.is_match(word)))
            .map(|(_, word)| *word)
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn credentials_in_values() {
            assert!(credential("https://user:pass@pypi.example/simple"));
            assert!(!credential("https://github.com/anthropics/claude-code"));
            assert!(!credential("git@github.com:org/repo.git"));
            assert!(credential("Authorization: Bearer abcdef123456"));
            assert!(credential("token ghp_ABCDEFGHIJKLMNOPQRST1234"));
            assert!(!credential("token ghp_ABCDEFGHIJKLMNOPQRST1234/path"));
            assert!(!credential("Bearer abc"));
            assert!(credential("Bearer abc.def~ghi"));
            assert!(credential("Basic abcDEFghiJKL"));
            assert!(credential("password=hunter22"));
            assert!(credential("db; api_key: \"s3cr3t\""));
            assert!(!credential("password=true"));
            assert!(!credential("--jobserver-auth=3,4"));
            assert!(credential("x_auth=abc"));
            assert!(credential("-----BEGIN RSA PRIVATE KEY-----"));
            assert!(credential("https://hooks.slack.com/services/T0000/B0000/abcdefghijklmnop"));
            assert!(credential("deploy:ghp_abcdefghijklmnop1234@github.com"));
            assert!(!credential("registry.example.com:5000/team/image@sha256:0123456789abcdef0123456789abcdef"));
        }

        #[test]
        fn hosts_follow_the_lookaheads() {
            assert!(host_like("example.com/x"));
            assert!(!host_like("1.2.3/x"));
            assert!(host_like("build:8080/x"));
            assert!(named_host("a1:443"));
            assert!(!named_host("123"));
        }

        #[test]
        fn index_urls_lose_their_credentials() {
            let env = vec![
                ("PIP_INDEX_URL".to_string(), "https://user:tok@pypi.example/simple".to_string()),
                ("PIP_EXTRA_INDEX_URL".to_string(), "https://extra.example/simple?token=abcdefABCDEF123456789".to_string()),
            ];
            let respelled = respelled(&env);
            assert!(respelled.contains(&("PIP_INDEX_URL".to_string(), "https://pypi.example/simple".to_string())));
            assert!(respelled.contains(&("PIP_EXTRA_INDEX_URL".to_string(), "https://extra.example/simple".to_string())));
            let alone = respelled_env(&[("PIP_EXTRA_INDEX_URL", "https://extra.example/simple?token=abcdefABCDEF123456789")]);
            assert!(alone.contains(&("PIP_INDEX_URL".to_string(), "https://extra.example/".to_string())));
        }

        fn respelled_env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
            respelled(&pairs.iter().map(|(name, value)| (name.to_string(), value.to_string())).collect::<Vec<_>>())
        }

        #[test]
        fn option_lists_drop_secret_words() {
            assert_eq!(option_value("PATH", "x"), None);
            assert_eq!(option_value("MAVEN_OPTS", "-Xmx1g").as_deref(), Some("-Xmx1g"));
            assert_eq!(option_value("MAVEN_OPTS", "-Xmx1g -Ddb.password=s3cret").as_deref(), Some("-Xmx1g"));
            assert_eq!(option_value("MAVEN_OPTS", "-Xmx1g -Dhttps.proxyPassword=x").as_deref(), Some("-Xmx1g -Dhttps.proxyPassword=x"));
            assert_eq!(option_value("MAVEN_OPTS", "-Dx='open").as_deref(), Some(""));
            assert_eq!(option_value("GOFLAGS", "-mod=mod").as_deref(), Some("-mod=mod"));
            assert_eq!(option_value("GOFLAGS", "-mod=mod -ldflags=-X main.apiKey=sk-123456789abcdef").as_deref(), Some("-mod=mod"));
        }

        #[test]
        fn config_files_join_under_the_scrub() {
            assert!(listed("KUBECONFIG", true));
            assert!(listed("npm_config_userconfig", true));
            assert!(!listed("KUBECONFIG", false));
        }
    }
}

fn errno_name(error: &std::io::Error) -> &'static str {
    match crate::platform::errno(&error) {
        Some(libc::ENOENT) => "ENOENT",
        Some(libc::EACCES) => "EACCES",
        Some(libc::EPERM) => "EPERM",
        Some(libc::ENOEXEC) => "ENOEXEC",
        Some(libc::ENOTDIR) => "ENOTDIR",
        Some(libc::E2BIG) => "E2BIG",
        Some(libc::ETXTBSY) => "ETXTBSY",
        Some(libc::ELOOP) => "ELOOP",
        Some(libc::ENAMETOOLONG) => "ENAMETOOLONG",
        Some(libc::EISDIR) => "EISDIR",
        _ => "UNKNOWN",
    }
}

#[cfg(unix)]
fn signal_text(status: &std::process::ExitStatus, command: &str) -> Option<String> {
    use std::os::unix::process::ExitStatusExt;
    let signal = status.signal()?;
    let (name, description) = match signal {
        libc::SIGTERM => ("SIGTERM", "Termination"),
        libc::SIGKILL => ("SIGKILL", "Forced termination"),
        libc::SIGINT => ("SIGINT", "User interruption with CTRL-C"),
        libc::SIGHUP => ("SIGHUP", "Terminal closed"),
        libc::SIGQUIT => ("SIGQUIT", "User interruption with CTRL-\\"),
        libc::SIGABRT => ("SIGABRT", "Aborted"),
        libc::SIGSEGV => ("SIGSEGV", "Segmentation fault"),
        libc::SIGBUS => ("SIGBUS", "Bus error due to misaligned, non-existing address or paging error"),
        libc::SIGPIPE => ("SIGPIPE", "Broken pipe or socket"),
        libc::SIGILL => ("SIGILL", "Invalid machine instruction"),
        libc::SIGFPE => ("SIGFPE", "Floating point arithmetic error"),
        libc::SIGALRM => ("SIGALRM", "Timeout or timer"),
        libc::SIGTRAP => ("SIGTRAP", "Debugger breakpoint"),
        libc::SIGUSR1 => ("SIGUSR1", "Application-specific signal"),
        libc::SIGUSR2 => ("SIGUSR2", "Application-specific signal"),
        _ => return Some(format!("Command was killed with signal {signal}: {command}")),
    };
    Some(format!("Command was killed with {name} ({description}): {command}"))
}

#[cfg(not(unix))]
fn signal_text(_status: &std::process::ExitStatus, _command: &str) -> Option<String> {
    None
}

fn strip_final_newline(mut text: String) -> String {
    if text.ends_with('\n') {
        text.pop();
        if text.ends_with('\r') {
            text.pop();
        }
    }
    text
}

struct Spawned {
    stdout: String,
    stderr: String,
    code: i32,
    error: Option<String>,
    exceeded: bool,
    timed_out: bool,
}

async fn spawn(plan: &Plan, env: Vec<(String, String)>, cwd: &str, timeout: Duration) -> Spawned {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let command_line = std::iter::once(plan.file.as_str()).chain(plan.args.iter().map(String::as_str)).collect::<Vec<_>>().join(" ");
    let path_env = env.iter().find(|(name, _)| name == "PATH").map(|(_, value)| value.clone());
    let mut command = crate::platform::command_async(&plan.file);
    command
        .args(&plan.args)
        .env_clear()
        .envs(env)
        .current_dir(cwd)
        .stdin(if plan.input.is_some() { std::process::Stdio::piped() } else { std::process::Stdio::null() })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            let (code, message) = crate::node_path::spawn_error(&error, &plan.file, path_env.as_deref(), &plan.file);
            return Spawned {
                stdout: String::new(),
                stderr: String::new(),
                code: 1,
                error: Some(format!("Command failed with {code}: {command_line}\n{message}")),
                exceeded: false,
                timed_out: false,
            };
        }
    };
    if let (Some(input), Some(mut stdin)) = (plan.input.clone(), child.stdin.take()) {
        tokio::spawn(async move {
            let _ = stdin.write_all(input.as_bytes()).await;
        });
    }
    let cap = MAX_OUTPUT + 1;
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let read = async {
        let (mut out_open, mut err_open) = (stdout.is_some(), stderr.is_some());
        let (mut out_buf, mut err_buf) = ([0u8; 8192], [0u8; 8192]);
        while out_open || err_open {
            tokio::select! {
                read = async { stdout.as_mut().expect("stdout").read(&mut out_buf).await }, if out_open => match read {
                    Ok(0) | Err(_) => out_open = false,
                    Ok(n) => {
                        out.extend_from_slice(&out_buf[..n]);
                        if out.len() > cap {
                            out.truncate(cap);
                            return true;
                        }
                    }
                },
                read = async { stderr.as_mut().expect("stderr").read(&mut err_buf).await }, if err_open => match read {
                    Ok(0) | Err(_) => err_open = false,
                    Ok(n) => {
                        err.extend_from_slice(&err_buf[..n]);
                        if err.len() > cap {
                            err.truncate(cap);
                            return true;
                        }
                    }
                },
            }
        }
        false
    };
    // The deadline covers the run, not only its output.
    let outcome = tokio::time::timeout(timeout, async {
        if read.await {
            return (true, None);
        }
        (false, child.wait().await.ok())
    })
    .await;
    let (timed_out, exceeded, status) = match outcome {
        Ok((exceeded, status)) => (false, exceeded, status),
        Err(_) => (true, false, None),
    };
    let status = match status {
        Some(status) => Some(status),
        None => {
            let _ = child.start_kill();
            child.wait().await.ok()
        }
    };
    let stdout = strip_final_newline(String::from_utf8_lossy(&out).into_owned());
    let stderr = strip_final_newline(String::from_utf8_lossy(&err).into_owned());
    let (code, error) = match status {
        Some(status) if status.success() && !timed_out && !exceeded => (0, None),
        Some(status) => match status.code() {
            Some(code) => (code, Some(format!("Command failed with exit code {code}: {command_line}"))),
            None => (1, signal_text(&status, &command_line)),
        },
        None => (1, None),
    };
    Spawned { stdout, stderr, code, error, exceeded, timed_out }
}

async fn stat_check(plan: &Plan, timeout_ms: u64) -> Option<String> {
    if plan.routed.is_some() {
        return None;
    }
    match tokio::time::timeout(Duration::from_millis(timeout_ms), tokio::fs::metadata(&plan.file)).await {
        Err(_) => Some(format!("cannot stat path (timed out after {timeout_ms} ms): {}", plan.file)),
        Ok(Err(error)) => {
            let code = match errno_name(&error) {
                "UNKNOWN" => "unknown error",
                code => code,
            };
            Some(format!("cannot stat path ({code}): {}", plan.file))
        }
        Ok(Ok(metadata)) => (!metadata.is_file()).then(|| format!("path is not a regular file: {}", plan.file)),
    }
}

async fn run_once(entry: &Entry, per_os: bool, remote: bool) -> Result<Ran, Failure> {
    if let Some(error) = runnable(entry, per_os, remote) {
        return Err(failed(error, Code::BadPath));
    }
    let plan = plan(entry)?;
    let budget = entry.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS).min(TIMER_CAP);
    let started = Instant::now();
    if let Some(error) = stat_check(&plan, budget).await {
        return Err(failed(error, Code::NotAFile));
    }
    let left = (budget as f64 - started.elapsed().as_secs_f64() * 1000.0).ceil();
    if left <= 0.0 {
        return Err(failed(format!("cannot stat path (timed out after {budget} ms): {}", plan.file), Code::NotAFile));
    }
    let cwd = if !remote || plan.input.is_some() {
        if windows() { plan.file.rsplit_once('\\').map_or("\\".into(), |(dir, _)| dir.to_string()) } else { "/".to_string() }
    } else {
        match &entry.path {
            None => return Err(failed("remote-armed helper has no path", Code::BadPath)),
            Some(path) => std::path::Path::new(path).parent().map_or("/".into(), |dir| dir.display().to_string()),
        }
    };
    let base = if remote { remote_env(crate::config::launch_env_vars()) } else { os_admin_env() };
    let mut env = interpreter_env(base, &plan);
    set_var(&mut env, "CLAUDE_CODE_VERSION", crate::config::VERSION);
    let ran = spawn(&plan, env, &cwd, Duration::from_millis(left as u64)).await;
    if !ran.stderr.is_empty() {
        log("DEBUG", &format!("policyHelper stderr: {}", ran.stderr));
    }
    if ran.exceeded {
        let stream = if ran.stderr.len() > ran.stdout.len() { "stderr" } else { "stdout" };
        return Err(failed(format!("{stream} exceeded {MAX_OUTPUT} bytes"), Code::Oversize));
    }
    if ran.timed_out {
        return Err(failed(format!("timed out after {budget}ms"), Code::TimedOut));
    }
    let with_stdout = |failure: Failure| {
        if !ran.stdout.is_empty() {
            log("DEBUG", &format!("policyHelper stdout: {}", ran.stdout));
        }
        failure
    };
    if ran.code != 0 {
        let detail = [ran.stderr.as_str(), ran.stdout.as_str(), ran.error.as_deref().unwrap_or("")]
            .into_iter()
            .find(|text| !text.is_empty())
            .unwrap_or("");
        return Err(with_stdout(failed(format!("exited with code {}: {detail}", ran.code), Code::ExitNonzero)));
    }
    if ran.stdout.len() > MAX_OUTPUT {
        return Err(failed(format!("stdout exceeded {MAX_OUTPUT} bytes"), Code::Oversize));
    }
    let parsed = if ran.stdout.is_empty() { None } else { serde_json::from_str::<Value>(&ran.stdout).ok() };
    let envelope = match parsed {
        Some(value @ (Value::Object(_) | Value::Array(_))) => value,
        _ => return Err(with_stdout(failed("stdout is not a JSON object", Code::ParseFailed))),
    };
    if let Some(issues) = envelope_issues(&envelope) {
        return Err(with_stdout(failed(format!("invalid envelope: {issues}"), Code::EnvelopeInvalid)));
    }
    let envelope = envelope.as_object().expect("envelope is an object");
    let mut output = Output::default();
    let mut warnings = Vec::new();
    if let Some(settings) = envelope.get("managedSettings") {
        match validate_payload(settings, "policyHelper") {
            Err(error) => return Err(with_stdout(failed(error, Code::SchemaRejected))),
            Ok(mut payload) => {
                if remote {
                    payload.settings.remove("claudeMd");
                }
                warnings = payload.warnings;
                output.managed_settings = Some(payload.settings);
            }
        }
    }
    output.append_system_prompt = envelope.get("appendSystemPrompt").and_then(Value::as_str).map(str::to_string);
    output.claude_md = envelope.get("claudeMd").and_then(Value::as_str).map(str::to_string);
    Ok(Ran { output, warnings })
}

fn envelope_issues(envelope: &Value) -> Option<String> {
    let issue = |expected: &str, path: Vec<&str>, value: &Value| {
        serde_json::json!({
            "expected": expected,
            "code": "invalid_type",
            "path": path,
            "message": invalid_type(expected, Some(value)),
        })
    };
    let issues: Vec<Value> = match envelope {
        Value::Object(doc) => ["claudeMd", "appendSystemPrompt"]
            .into_iter()
            .filter_map(|key| doc.get(key).filter(|value| !value.is_string()).map(|value| issue("string", vec![key], value)))
            .collect(),
        other => vec![issue("object", Vec::new(), other)],
    };
    (!issues.is_empty()).then(|| serde_json::to_string_pretty(&issues).unwrap_or_default())
}

fn quoted(error: &str) -> String {
    let plain = printable(error);
    let units: Vec<u16> = plain.encode_utf16().collect();
    if units.len() <= ERROR_MAX {
        return plain;
    }
    let mut kept = units[..ERROR_MAX].to_vec();
    if kept.last().is_some_and(|unit| (0xD800..0xDC00).contains(unit)) {
        kept.pop();
    }
    let kept = String::from_utf16_lossy(&kept);
    let hidden = units.len() - kept.encode_utf16().count();
    format!("{kept}\u{2026} (+{hidden} chars not shown; the full output is in the debug log)")
}

struct Attempt {
    result: Result<Ran, Failure>,
}

fn jitter() -> f64 {
    use std::hash::{BuildHasher, Hasher};
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_nanos()));
    (hasher.finish() >> 11) as f64 / (1u64 << 53) as f64
}

async fn run(entry: &Entry, per_os: bool, remote: bool, go_on: impl Fn() -> bool) -> Attempt {
    let retries = if per_os { entry.retries.unwrap_or(0).min(MAX_RETRIES) } else { 0 };
    let mut attempt = 1;
    loop {
        match run_once(entry, per_os, remote).await {
            Ok(ran) => return Attempt { result: Ok(ran) },
            Err(failure) => {
                let shown = quoted(&failure.error);
                let error = if attempt > 1 { format!("after {attempt} attempts: {shown}") } else { shown.clone() };
                let last = Attempt { result: Err(Failure { error, code: failure.code }) };
                if attempt > retries || !failure.code.retried() || !go_on() {
                    return last;
                }
                let ceiling = (500.0 * 2f64.powi(attempt as i32 - 1)).min(4000.0);
                let floor = 250f64.min(ceiling);
                let delay = (floor + jitter() * (ceiling - floor)).floor() as u64;
                log("WARN", &format!("policyHelper attempt {attempt} of {} failed [{}]; retrying in {delay}ms: {shown}", retries + 1, failure.code.name()));
                tokio::time::sleep(Duration::from_millis(delay)).await;
                if !go_on() {
                    return last;
                }
            }
        }
        attempt += 1;
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Fallback {
    settings: Doc,
    warnings: Vec<Notice>,
    source_field: String,
    merges_output: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Serving {
    Helper,
    Default,
}

#[derive(Clone, Debug)]
struct Applied {
    config: Option<Entry>,
    per_os: bool,
    serving: Serving,
    armed_from_remote: bool,
    merges_output: bool,
    output: Output,
    warnings: Vec<Notice>,
}

#[derive(Clone, Debug)]
struct Decision {
    verified: bool,
    tuple: Option<String>,
    helper_may_exec: bool,
    helper_merges_output: bool,
    helper_refuses_on_failure: bool,
    payload_key: String,
    winner: Option<Fallback>,
    skipped: Vec<(String, String)>,
    payload_servable: bool,
}

impl Decision {
    fn same(&self, other: &Decision) -> bool {
        self.verified == other.verified
            && self.tuple == other.tuple
            && self.helper_may_exec == other.helper_may_exec
            && self.helper_merges_output == other.helper_merges_output
            && self.helper_refuses_on_failure == other.helper_refuses_on_failure
            && self.payload_key == other.payload_key
            && self.payload_servable == other.payload_servable
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Origin {
    Remote,
    Plist,
    Hklm,
    File,
    Parent,
}

impl Origin {
    fn of(source: Source) -> Origin {
        match source {
            Source::Remote => Origin::Remote,
            Source::Plist if cfg!(target_os = "macos") => Origin::Plist,
            Source::Plist => Origin::Hklm,
            Source::File => Origin::File,
            Source::Parent => Origin::Parent,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Origin::Remote => "remote",
            Origin::Plist => "plist",
            Origin::Hklm => "hklm",
            Origin::File => "file",
            Origin::Parent => "parent",
        }
    }

    fn os_admin(self) -> bool {
        matches!(self, Origin::Plist | Origin::Hklm | Origin::File)
    }
}

#[derive(Default)]
struct Helpers {
    state: Option<Applied>,
    serial: u64,
    selection_warnings: Vec<Notice>,
    initialize_attempted: bool,
    default_fallback: Option<Fallback>,
    payload_refusal_error: Option<String>,
    refresh: Option<tokio::task::JoinHandle<()>>,
    refresh_in_flight: bool,
    release_latch_when_tick_settles: bool,
    mid_session_arming_enabled: bool,
    starts_no_session: bool,
    interactive: bool,
    remote_arm_generation: u64,
    remote_arming_config: Option<Entry>,
    remote_failed_config: Option<Entry>,
    last_failure: Option<Code>,
    selected_entry: Option<(String, Option<Entry>)>,
    remote_decision: Option<Decision>,
    decided_origin: Option<Origin>,
}

static HELPERS: LazyLock<Mutex<Helpers>> = LazyLock::new(|| Mutex::new(Helpers::default()));
static TIER_CHANGED: AtomicBool = AtomicBool::new(false);

fn helpers() -> std::sync::MutexGuard<'static, Helpers> {
    HELPERS.lock().unwrap_or_else(|error| error.into_inner())
}

impl Helpers {
    fn apply(&mut self, applied: Applied) {
        let refresh = applied.config.clone().map(|config| (config, applied.per_os, applied.armed_from_remote));
        self.state = Some(applied);
        self.serial += 1;
        self.remote_failed_config = None;
        self.last_failure = None;
        match refresh {
            Some((config, per_os, remote)) => self.start_refresh(config, per_os, remote),
            None => self.stop_refresh(),
        }
    }

    fn retire_state(&mut self) {
        self.state = None;
        self.serial += 1;
        self.last_failure = None;
        self.selected_entry = None;
    }

    fn stop_refresh(&mut self) {
        if let Some(task) = self.refresh.take() {
            task.abort();
        }
    }

    fn hold_remote_failure(&mut self, config: Entry, per_os: bool, retry: bool) {
        self.remote_failed_config = Some(config.clone());
        if retry {
            self.start_refresh(config, per_os, true);
        }
    }

    fn retire_remote_failure(&mut self) {
        if self.remote_failed_config.take().is_none() {
            return;
        }
        self.last_failure = None;
        self.selected_entry = None;
        self.stop_refresh();
        self.release_latch();
    }

    fn release_latch(&mut self) {
        if self.refresh_in_flight {
            self.release_latch_when_tick_settles = true;
        } else {
            self.initialize_attempted = false;
        }
    }

    fn clear_warnings(&mut self, prefix: &str) {
        self.selection_warnings.retain(|notice| !notice.message().starts_with(prefix));
    }

    fn warn(&mut self, message: String) {
        log("WARN", &message);
        self.selection_warnings.push(Notice::new("policyHelper", "policyHelpers", message, true, false));
    }

    fn remote_notice(&mut self, reason: &str, tuple: Option<&str>) {
        let reason = ascii(&collapse(reason));
        let message = match tuple {
            None => format!("{REMOTE_PAYLOAD_NOT_APPLIED}{reason}"),
            Some(tuple) => match describe_tuple(tuple) {
                Some(described) => format!("{REMOTE_NOT_RUN}{described}: {reason}"),
                None => format!("{REMOTE_NOT_RUN}{reason}"),
            },
        };
        self.warn(clip(&message, NOTICE_MAX));
    }

    fn clear_remote_notices(&mut self, payloads_too: bool) {
        self.clear_warnings(REMOTE_NOT_RUN);
        self.clear_warnings(REMOTE_PAYLOAD_NOT_APPLIED);
        self.retire_remote_failure();
        if payloads_too {
            self.clear_warnings(REMOTE_PAYLOAD_SKIPPED);
        }
    }

    fn refresh_notice(&mut self, error: &str, governs: &str, per_os: bool) {
        let tail = format!("; {governs}");
        let room = NOTICE_MAX.saturating_sub(REFRESH_FAILING.len() + tail.len());
        let message = format!("{REFRESH_FAILING}{}{tail}", clip(&ascii(&collapse(error)), room));
        if self.selection_warnings.iter().any(|notice| notice.message() == message) {
            return;
        }
        self.clear_warnings(REFRESH_FAILING);
        let path = if per_os { "policyHelpers" } else { "policyHelper" };
        self.selection_warnings.push(Notice::new("policyHelper", path, message, true, false));
    }

    fn adopt(&mut self, decision: &Decision) {
        self.clear_warnings(REMOTE_PAYLOAD_SKIPPED);
        self.default_fallback = decision.winner.clone();
        for (field, error) in &decision.skipped {
            let message = format!("{REMOTE_PAYLOAD_SKIPPED}{field} is not a valid static settings payload ({})", ascii(&collapse(error)));
            self.warn(clip(&message, NOTICE_MAX));
        }
    }

    fn serve_default(&mut self, config: Option<(Entry, bool)>, merges_output: bool, remote: bool) {
        let Some(fallback) = self.default_fallback.clone() else { return };
        let verified = managed_settings::remote_verified();
        let settings = shown_payload(fallback.settings.clone(), remote, verified);
        let keys = fallback.settings.keys().cloned().collect::<Vec<_>>().join(",");
        let (config, per_os) = config.map_or((None, false), |(config, per_os)| (Some(config), per_os));
        self.apply(Applied {
            config,
            per_os,
            serving: Serving::Default,
            armed_from_remote: remote,
            merges_output,
            output: Output { managed_settings: Some(settings), append_system_prompt: None, claude_md: None },
            warnings: fallback.warnings.clone(),
        });
        let from = if remote {
            format!(" from remote managed settings{}", if verified { "" } else { " (cached, not yet verified this session)" })
        } else {
            String::new()
        };
        log("DEBUG", &format!("{} static settings payload applied{from} (keys: {keys})", fallback.source_field));
    }

    fn start_refresh(&mut self, config: Entry, per_os: bool, remote: bool) {
        self.stop_refresh();
        let every = config.refresh_interval_ms.unwrap_or(0);
        if every == 0 {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
        let every = Duration::from_millis(every.min(TIMER_CAP));
        self.refresh = Some(runtime.spawn(async move {
            loop {
                tokio::time::sleep(every).await;
                refresh_tick(&config, per_os, remote).await;
            }
        }));
    }
}

fn shown_payload(settings: Doc, remote: bool, verified: bool) -> Doc {
    if remote && !verified { managed_settings::withhold_unverified(settings) } else { settings }
}

fn announce() {
    TIER_CHANGED.store(true, Ordering::SeqCst);
    crate::hooks::wake_settings_watch();
}

pub fn take_tier_change() -> bool {
    TIER_CHANGED.swap(false, Ordering::SeqCst)
}

async fn refresh_tick(config: &Entry, per_os: bool, remote: bool) {
    let serial = {
        let mut state = helpers();
        if state.refresh_in_flight {
            return;
        }
        state.refresh_in_flight = true;
        (!(remote && state.state.is_none())).then_some(state.serial)
    };
    let Some(serial) = serial else {
        remote_retry(config, per_os).await;
        settle_tick();
        return;
    };
    let attempt = run(config, per_os, remote, || helpers().serial == serial).await;
    {
        let mut state = helpers();
        if state.state.is_none() || state.serial != serial {
            drop(state);
            settle_tick();
            return;
        }
        let current = if remote { authorizing_entry(config) } else { None }.unwrap_or_else(|| config.clone());
        match attempt.result {
            Err(failure) => {
                if let Some(fallback) = state.default_fallback.clone() {
                    let governs = format!("the static {} settings payload governs", fallback.source_field);
                    if state.state.as_ref().is_some_and(|applied| applied.serving == Serving::Default) {
                        log("DEBUG", &format!("policyHelper refresh: helper still failing ({}); the static default settings payload continues to govern", failure.error));
                        state.refresh_notice(&failure.error, &governs, per_os);
                        if state.last_failure != Some(failure.code) {
                            state.last_failure = Some(failure.code);
                            announce();
                        }
                    } else {
                        log("WARN", &format!("policyHelper refresh failed ({}); applying the static {} settings payload", failure.error, fallback.source_field));
                        state.refresh_notice(&failure.error, &governs, per_os);
                        let verified = managed_settings::remote_verified();
                        let applied = state.state.as_mut().expect("applied");
                        applied.serving = Serving::Default;
                        applied.merges_output = current.merges() || fallback.merges_output;
                        applied.output = Output { managed_settings: Some(shown_payload(fallback.settings.clone(), remote, verified)), append_system_prompt: None, claude_md: None };
                        applied.warnings = fallback.warnings.clone();
                        state.last_failure = Some(failure.code);
                        announce();
                    }
                } else {
                    log("WARN", &format!("policyHelper refresh failed (retaining current policy): {}", failure.error));
                    state.refresh_notice(&failure.error, "the last successful helper output still governs", per_os);
                    if state.last_failure != Some(failure.code) {
                        state.last_failure = Some(failure.code);
                        announce();
                    }
                }
            }
            Ok(ran) => {
                state.clear_warnings(REFRESH_FAILING);
                let applied = state.state.as_mut().expect("applied");
                if applied.serving == Serving::Default {
                    log("INFO", "policyHelper refresh: helper recovered; its output replaces the static default settings payload");
                }
                applied.serving = Serving::Helper;
                applied.merges_output = current.merges();
                applied.output = ran.output;
                applied.warnings = ran.warnings;
                state.last_failure = None;
                announce();
            }
        }
    }
    settle_tick();
}

fn settle_tick() {
    let mut state = helpers();
    state.refresh_in_flight = false;
    if state.release_latch_when_tick_settles {
        state.release_latch_when_tick_settles = false;
        state.initialize_attempted = false;
    }
}

fn remote_map(doc: Option<&Doc>) -> Option<&Doc> {
    doc?.get("policyHelpers")?.as_object()
}

fn selected(map: &Doc, chain: &[&str], remote: bool) -> Option<(String, Entry)> {
    for key in chain {
        let Some(raw) = map.get(*key).filter(|value| !value.is_null()) else { continue };
        let Some(entry) = Entry::read(raw) else { continue };
        let names = if remote { entry.tuple().is_some() } else { entry.path.is_some() || entry.script.is_some() };
        if names {
            return Some((key.to_string(), entry));
        }
    }
    None
}

struct Candidate {
    field: String,
    raw: Value,
    on_chain: bool,
    merges_output: bool,
}

fn candidates(map: &Doc, chain: &[&str]) -> Vec<Candidate> {
    let payload = |key: &str| map.get(key).and_then(|entry| entry.get("defaultSettings")).filter(|value| !value.is_null()).cloned();
    let mut out = Vec::new();
    for key in chain {
        if let Some(raw) = payload(key) {
            let merges_output = map.get(*key).and_then(|entry| entry.get("outputBehavior")).and_then(Value::as_str) == Some("merge");
            out.push(Candidate { field: format!("policyHelpers.{key}.defaultSettings"), raw, on_chain: true, merges_output });
        }
    }
    for key in OS_KEYS {
        if chain.contains(&key) {
            continue;
        }
        if let Some(raw) = payload(key) {
            out.push(Candidate { field: format!("policyHelpers.{key}.defaultSettings"), raw, on_chain: false, merges_output: false });
        }
    }
    if let Some(raw) = map.get("default").filter(|value| !value.is_null()) {
        out.push(Candidate { field: "policyHelpers.default".into(), raw: raw.clone(), on_chain: true, merges_output: false });
    }
    out
}

fn payload_of(candidate: &Candidate) -> Result<Fallback, String> {
    if let Value::Object(doc) = &candidate.raw {
        let mut rest = doc.clone();
        rest.remove("policyHelper");
        rest.remove("policyHelpers");
        if let Some(first) = payload_issues(&Value::Object(rest)).into_iter().next() {
            return Err(first);
        }
    }
    let payload = validate_payload(&candidate.raw, &candidate.field)?;
    let warnings = payload
        .warnings
        .into_iter()
        .map(|notice| Notice::new(notice.file(), notice.path(), notice.message().to_string(), true, notice.startup_fatal))
        .collect();
    Ok(Fallback { settings: payload.settings, warnings, source_field: candidate.field.clone(), merges_output: candidate.merges_output })
}

fn winner(candidates: &[Candidate]) -> (Option<Fallback>, Vec<(String, String)>) {
    let mut winner = None;
    let mut skipped = Vec::new();
    for candidate in candidates {
        match payload_of(candidate) {
            Err(error) => skipped.push((candidate.field.clone(), error)),
            Ok(fallback) => {
                if winner.is_none() {
                    winner = Some(fallback);
                }
            }
        }
    }
    (winner, skipped)
}

fn remote_configures(doc: Option<&Doc>) -> bool {
    let Some(map) = remote_map(doc) else { return false };
    let chain = chain();
    selected(map, &chain, true).is_some()
        || map.get("default").is_some_and(|value| !value.is_null())
        || chain.iter().any(|key| map.get(*key).and_then(|entry| entry.get("defaultSettings")).is_some_and(|value| !value.is_null()))
}

fn decide(doc: &Doc) -> Decision {
    let verified = managed_settings::remote_verified();
    let consented = managed_settings::remote_consented();
    let chain = chain();
    let map = remote_map(Some(doc));
    let entry = map.and_then(|map| selected(map, &chain, true)).map(|(_, entry)| entry);
    let tuple = entry.as_ref().and_then(Entry::tuple);
    let on_chain: Vec<Candidate> = map.map(|map| candidates(map, &chain).into_iter().filter(|c| c.on_chain).collect()).unwrap_or_default();
    let payload_key = Value::Array(
        on_chain.iter().map(|c| Value::Array(vec![c.field.clone().into(), c.raw.clone(), c.merges_output.into()])).collect(),
    )
    .to_string();
    let (winner, skipped) = winner(&on_chain);
    let needs_consent = |fallback: &Fallback| {
        managed_settings::payload_slot_needs_consent(doc, &fallback.source_field) || managed_settings::doc_needs_consent(&fallback.settings)
    };
    let payload_servable = winner.as_ref().is_some_and(|fallback| consented || (!needs_consent(fallback) && (verified || tuple.is_none())));
    Decision {
        verified,
        helper_may_exec: tuple.is_some() && consented,
        tuple,
        helper_merges_output: entry.as_ref().is_some_and(Entry::merges),
        helper_refuses_on_failure: refuses_on_failure(entry.as_ref(), true),
        payload_key,
        winner,
        skipped,
        payload_servable,
    }
}

fn authorizing_entry(config: &Entry) -> Option<Entry> {
    if !managed_settings::remote_consented() {
        return None;
    }
    let doc = managed_settings::remote_doc();
    let (_, entry) = selected(remote_map(doc.as_ref())?, &chain(), true)?;
    (entry.tuple() == config.tuple()).then_some(entry)
}

fn deactivate_remote(state: &mut Helpers) {
    state.remote_arm_generation += 1;
    state.clear_remote_notices(true);
    if state.remote_decision.take().is_some() {
        state.default_fallback = None;
        state.selected_entry = None;
    }
    if !state.state.as_ref().is_some_and(|applied| applied.armed_from_remote) {
        return;
    }
    state.clear_warnings(REFRESH_FAILING);
    state.stop_refresh();
    state.retire_state();
    state.release_latch();
    log("INFO", "policyHelper: remote-armed helper (or remote static payload) deactivated");
    announce();
}

async fn remote_retry(config: &Entry, per_os: bool) {
    if authorizing_entry(config).is_none() {
        log("INFO", "policyHelper: remote retry stopped; the payload in force no longer authorizes the entry");
        deactivate_remote(&mut helpers());
        return;
    }
    let generation = {
        let mut state = helpers();
        state.remote_arming_config = Some(config.clone());
        state.remote_arm_generation
    };
    let attempt = run(config, per_os, true, || helpers().remote_arm_generation == generation && authorizing_entry(config).is_some()).await;
    let mut state = helpers();
    if state.remote_arming_config.as_ref() == Some(config) {
        state.remote_arming_config = None;
    }
    let revoked = state.remote_arm_generation != generation;
    let authorized = if revoked { None } else { authorizing_entry(config) };
    let Some(authorized) = authorized else {
        if !revoked {
            deactivate_remote(&mut state);
        }
        log("WARN", "policyHelper: remote retry revoked during exec; discarding output");
        return;
    };
    match attempt.result {
        Err(failure) => log("WARN", &format!("policyHelper retry failed (remote entry still not armed): {}", failure.error)),
        Ok(ran) => {
            let mut armed = config.clone();
            armed.output_behavior = authorized.output_behavior;
            let merges_output = armed.merges();
            state.apply(Applied {
                config: Some(armed),
                per_os,
                serving: Serving::Helper,
                armed_from_remote: true,
                merges_output,
                output: ran.output,
                warnings: ran.warnings,
            });
            state.clear_remote_notices(false);
            log("INFO", "policyHelper: remote entry armed by a retry tick");
            announce();
        }
    }
}

struct Refusal {
    message: String,
    remote: bool,
}

fn refusal(message: String) -> Option<Refusal> {
    Some(Refusal { message, remote: false })
}

enum Choice {
    Helper { key: String, config: Entry, per_os: bool },
    Default(Fallback),
}

async fn pass(base: Option<Doc>, origin: Option<Origin>, load_errors: &[Notice]) -> Option<Refusal> {
    let fatal = load_errors.iter().find(|notice| {
        notice.startup_fatal && (notice.path().is_empty() || notice.path() == "policyHelpers" || notice.path().starts_with("policyHelpers."))
    });
    if let Some(notice) = fatal {
        let file = if notice.file().is_empty() { "managed settings".to_string() } else { file_label(notice.file()) };
        return refusal(format!("{file}: {}", notice.message()));
    }
    // The guard lives in this block only, so the pass's future stays `Send`.
    let (config, per_os, remote, fallback, refuses, tuple, generation) = {
    let mut state = helpers();
    if let Some(error) = state.payload_refusal_error.clone() {
        return refusal(error);
    }
    if state.initialize_attempted {
        return None;
    }
    state.initialize_attempted = true;
    state.decided_origin = origin;
    state.clear_remote_notices(true);
    state.remote_decision = None;
    state.selected_entry = None;
    state.clear_warnings(NO_ENTRY);
    state.clear_warnings(SKIPPED_CONTINUE);
    let doc = base.as_ref();
    let map = doc.and_then(|doc| doc.get("policyHelpers")).and_then(Value::as_object).cloned();
    let remote = origin == Some(Origin::Remote) && remote_configures(doc);
    let decision = if remote { doc.map(decide) } else { None };
    let tuple = decision.as_ref().and_then(|decision| decision.tuple.clone());
    let singular = if remote { None } else { doc.and_then(|doc| doc.get("policyHelper")).and_then(Entry::read) };
    if map.is_none() && singular.is_none() {
        state.initialize_attempted = false;
        return None;
    }
    if let Some(decision) = &decision {
        state.remote_decision = Some(decision.clone());
        if !decision.verified && tuple.is_some() {
            state.initialize_attempted = false;
            state.remote_notice("remote settings not verified this session", tuple.as_deref());
            return None;
        }
    } else if origin == Some(Origin::Remote) && map.is_some() {
        log("DEBUG", "remote policyHelpers names no helper and carries no static payload for this platform");
        state.initialize_attempted = false;
        return None;
    } else if !origin.is_some_and(Origin::os_admin) {
        log("WARN", &format!("policyHelper ignored: delivered via non-admin source '{}'", origin.map_or("unknown", Origin::name)));
        if origin == Some(Origin::Remote) {
            state.initialize_attempted = false;
        }
        return None;
    }
    let chain = chain();
    if let Some(decision) = &decision {
        state.adopt(decision);
    } else {
        state.default_fallback = None;
        if let Some(map) = &map {
            let mut fallback = None;
            for candidate in candidates(map, &chain) {
                if candidate.on_chain && fallback.is_none() {
                    match payload_of(&candidate) {
                        Ok(payload) => fallback = Some(payload),
                        Err(error) => {
                            let message = format!("{} is not a valid static settings payload ({error}); Claude Code will not start until it is fixed", candidate.field);
                            state.payload_refusal_error = Some(message.clone());
                            return refusal(message);
                        }
                    }
                } else if let Err(error) = payload_of(&candidate) {
                    let message = format!("{} is not a valid static settings payload ({error}); Claude Code will not start until it is fixed", candidate.field);
                    state.payload_refusal_error = Some(message.clone());
                    return refusal(message);
                }
            }
            state.default_fallback = fallback;
        }
    }
    let choice = match &map {
        None => singular.map(|config| Choice::Helper { key: "policyHelper".into(), config, per_os: false }),
        Some(map) => match selected(map, &chain, remote) {
            Some((key, config)) => Some(Choice::Helper { key, config, per_os: true }),
            None => match (state.default_fallback.clone(), singular) {
                (Some(fallback), _) => Some(Choice::Default(fallback)),
                (None, Some(config)) => Some(Choice::Helper { key: "policyHelper".into(), config, per_os: false }),
                (None, None) if remote => None,
                (None, None) => {
                    state.warn(format!("{NO_ENTRY}\"{}\", no default settings payload, and no policyHelper fallback; no policy helper will run", platform()));
                    None
                }
            },
        },
    };
    let Some(choice) = choice else {
        state.initialize_attempted = false;
        return None;
    };
    let (key, config, per_os) = match choice {
        Choice::Default(fallback) => {
            let key = OS_KEYS
                .iter()
                .find(|os| fallback.source_field == format!("policyHelpers.{os}.defaultSettings"))
                .map_or("default".to_string(), |os| os.to_string());
            state.selected_entry = Some((key, None));
            if let Some(decision) = decision.as_ref().filter(|decision| !decision.payload_servable) {
                state.initialize_attempted = false;
                let reason = if decision.verified {
                    format!("{} carries settings not yet approved in the managed-settings dialog; it is not applied until they are", fallback.source_field)
                } else {
                    format!("{} carries settings the managed-settings dialog lists and remote settings are not verified this session; it is not applied until they are", fallback.source_field)
                };
                state.remote_notice(&reason, None);
                return None;
            }
            log("INFO", &format!("policyHelper: no policyHelpers helper entry for platform \"{}\"; applying the static {} settings payload", platform(), fallback.source_field));
            state.serve_default(None, fallback.merges_output, remote);
            announce();
            return None;
        }
        Choice::Helper { key, config, per_os } => (key, config, per_os),
    };
    state.selected_entry = Some((key, Some(config.clone())));
    let fallback = state.default_fallback.clone();
    let refuses = refuses_on_failure(if per_os { Some(&config) } else { None }, remote);
    if let Some(decision) = decision.as_ref().filter(|decision| !decision.helper_may_exec) {
        if let Some(fallback) = fallback.as_ref().filter(|_| decision.payload_servable) {
            state.serve_default(Some((config.clone(), per_os)), config.merges() || fallback.merges_output, true);
            state.remote_notice(
                &format!("not yet approved in the managed-settings dialog; the static {} settings payload governs until it is", fallback.source_field),
                tuple.as_deref(),
            );
            announce();
            return None;
        }
        state.initialize_attempted = false;
        let reason = match &fallback {
            Some(fallback) => format!("not yet approved in the managed-settings dialog, and neither are settings the static {} payload carries; nothing from the entry applies until they are", fallback.source_field),
            None => "not yet approved in the managed-settings dialog".to_string(),
        };
        state.remote_notice(&reason, tuple.as_deref());
        if refuses {
            return Some(Refusal {
                message: format!("Claude Code cannot start: your organization's remote managed settings require the policy helper {} to succeed (onFailure \"refuse\"), and it cannot run until those settings are approved in the managed-settings dialog. Contact your administrator.", named(tuple.as_deref())),
                remote: true,
            });
        }
        return None;
    }
    let generation = state.remote_arm_generation;
    if remote {
        state.remote_arming_config = Some(config.clone());
    }
    (config, per_os, remote, fallback, refuses, tuple, generation)
    };
    let attempt = run(&config, per_os, remote, || !remote || helpers().remote_arm_generation == generation).await;
    let mut state = helpers();
    if state.remote_arming_config.as_ref() == Some(&config) {
        state.remote_arming_config = None;
    }
    if remote && state.remote_arm_generation != generation {
        log("WARN", "policyHelper: remote arming revoked during exec; discarding output");
        state.initialize_attempted = false;
        return None;
    }
    match attempt.result {
        Ok(ran) => {
            let keys = ran.output_keys();
            state.apply(Applied {
                config: Some(config.clone()),
                per_os,
                serving: Serving::Helper,
                armed_from_remote: remote,
                merges_output: config.merges(),
                output: ran.output,
                warnings: ran.warnings,
            });
            log("DEBUG", &format!("policyHelper applied (keys: {keys})"));
            announce();
            None
        }
        Err(failure) => {
            let message = format!("policyHelper failed: {}", failure.error);
            if let Some(fallback) = fallback {
                log("WARN", &format!("{message}; applying the static {} settings payload instead", fallback.source_field));
                let kept = (failure.code != Code::BadPath).then(|| (config.clone(), per_os));
                state.serve_default(kept, config.merges() || fallback.merges_output, remote);
                state.last_failure = Some(failure.code);
                announce();
                return None;
            }
            state.last_failure = Some(failure.code);
            if remote {
                let refuses = state.remote_decision.as_ref().map_or(refuses, |decision| decision.helper_refuses_on_failure);
                state.remote_notice(&message, tuple.as_deref());
                state.hold_remote_failure(config, per_os, failure.code != Code::BadPath);
                return refuses.then(|| Refusal {
                    message: format!(
                        "Claude Code cannot start: your organization's remote managed settings require the policy helper {} to succeed (onFailure \"refuse\"), and it failed [{}] \u{2014} {message}. Contact your administrator.",
                        named(tuple.as_deref()),
                        failure.code.name()
                    ),
                    remote: true,
                });
            }
            if !refuses {
                let room = NOTICE_MAX - SKIPPED_CONTINUE.len() - STARTED_WITHOUT.len();
                let shown = clip(&ascii(&collapse(&message)), room);
                state.warn(format!("{SKIPPED_CONTINUE}{shown}{STARTED_WITHOUT}"));
                return None;
            }
            refusal(message)
        }
    }
}

impl Ran {
    fn output_keys(&self) -> String {
        let mut keys = Vec::new();
        if self.output.managed_settings.is_some() {
            keys.push("managedSettings");
        }
        if self.output.append_system_prompt.is_some() {
            keys.push("appendSystemPrompt");
        }
        keys.join(",")
    }
}

fn not_enforced(message: &str) {
    log("ERROR", &format!("policyHelper: {message} (reached in a command that starts no session; it proceeds without the helper)"));
    let tuple = helpers().remote_decision.as_ref().and_then(|decision| decision.tuple.clone());
    helpers().remote_notice(
        "onFailure is \"refuse\", but this command starts no Claude Code session, so it proceeds without the helper; sessions will not start until the helper succeeds",
        tuple.as_deref(),
    );
}

pub async fn startup_pass(starts_session: bool, interactive: bool) -> Option<String> {
    {
        let mut state = helpers();
        state.starts_no_session = !starts_session;
        state.interactive = interactive;
    }
    let (base, origin, load_errors) = managed_settings::helper_base();
    let outcome = pass(base, origin.map(Origin::of), &load_errors).await;
    helpers().mid_session_arming_enabled = true;
    // The session's first settings load reads this pass's tier.
    take_tier_change();
    let refused = outcome?;
    if refused.remote && !starts_session {
        not_enforced(&refused.message);
        return None;
    }
    Some(refused.message)
}

pub fn remote_payload_changed() {
    let doc = managed_settings::remote_doc();
    let remote_pass = {
        let mut state = helpers();
        if let Some(previous) = state.remote_decision.clone() {
            let now = doc.as_ref().map(decide);
            match now {
                Some(now) if now.same(&previous) => {}
                Some(now) => {
                    let serving_default = state.state.as_ref().is_some_and(|applied| applied.armed_from_remote && applied.serving == Serving::Default);
                    if serving_default {
                        let stands = now.tuple == previous.tuple && now.helper_may_exec == previous.helper_may_exec;
                        match now.winner.clone().filter(|_| stands && now.payload_servable) {
                            Some(winner) => {
                                state.adopt(&now);
                                state.remote_decision = Some(now.clone());
                                let settings = shown_payload(winner.settings.clone(), true, now.verified);
                                let applied = state.state.as_mut().expect("applied");
                                if now.payload_key == previous.payload_key && now.helper_merges_output == previous.helper_merges_output && applied.output.managed_settings.as_ref() == Some(&settings) {
                                    log("DEBUG", &format!("policyHelper: remote static payload from {} stands as served (document {} this session)", winner.source_field, if now.verified { "verified" } else { "no longer verified" }));
                                } else {
                                    applied.merges_output = now.helper_merges_output || winner.merges_output;
                                    applied.output = Output { managed_settings: Some(settings), append_system_prompt: None, claude_md: None };
                                    applied.warnings = winner.warnings.clone();
                                    log("INFO", &format!("policyHelper: remote static payload re-served in place from {}", winner.source_field));
                                    announce();
                                }
                            }
                            None => deactivate_remote(&mut state),
                        }
                    } else {
                        let armed = match &state.state {
                            Some(applied) if applied.armed_from_remote => applied.config.clone(),
                            _ => state.remote_arming_config.clone().or_else(|| state.remote_failed_config.clone()),
                        };
                        let stands = armed.is_some_and(|armed| now.helper_may_exec && now.tuple == armed.tuple());
                        if stands && (state.state.is_some() || state.remote_failed_config.is_none()) {
                            state.adopt(&now);
                            state.remote_decision = Some(now);
                            log("DEBUG", "policyHelper: remote static payloads re-resolved under the armed entry; the arm stands");
                        } else {
                            deactivate_remote(&mut state);
                        }
                    }
                }
                None => deactivate_remote(&mut state),
            }
        }
        let unchanged = match (&state.remote_decision, &doc) {
            (Some(previous), Some(doc)) => previous.same(&decide(doc)),
            _ => false,
        };
        state.mid_session_arming_enabled && !state.initialize_attempted && managed_settings::remote_verified() && remote_configures(doc.as_ref()) && !unchanged
    };
    if !remote_pass {
        base_changed("became the base mid-session");
        return;
    }
    let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
    runtime.spawn(async move {
        let outcome = pass(doc, Some(Origin::Remote), &[]).await;
        if let Some(refused) = outcome {
            let (starts_no_session, interactive) = {
                let state = helpers();
                (state.starts_no_session, state.interactive)
            };
            if refused.remote && starts_no_session {
                not_enforced(&refused.message);
            } else if !interactive {
                log("ERROR", &format!("policyHelper: {} (reached after this unwatched session started; ending it as the launch refusal would have)", refused.message));
                helpers().mid_session_arming_enabled = false;
                refuse_and_exit(&refused.message);
            } else {
                log("ERROR", &format!("policyHelper: {} (reached after this interactive session started; it continues without the helper)", refused.message));
                if refused.remote {
                    let tuple = helpers().remote_decision.as_ref().and_then(|decision| decision.tuple.clone());
                    helpers().remote_notice(
                        "onFailure is \"refuse\", but this was reached after this interactive session started, so it continues on the remote managed settings without the helper; new sessions will not start (and non-interactive or unwatched ones are ended) until the helper succeeds",
                        tuple.as_deref(),
                    );
                }
            }
        }
        let state = helpers();
        if let Some(applied) = state.state.as_ref().filter(|applied| applied.armed_from_remote) {
            log("INFO", &format!("policyHelper: remote {} mid-session", if applied.serving == Serving::Default { "static payload applied" } else { "entry armed" }));
        }
        drop(state);
        announce();
    });
}

fn base_pass_origin(state: &Helpers, base: Option<Origin>) -> Option<Origin> {
    if !state.mid_session_arming_enabled || state.initialize_attempted {
        return None;
    }
    base.filter(|origin| origin.os_admin() && Some(*origin) != state.decided_origin)
}

fn base_changed(why: &'static str) {
    let (base, tier, load_errors) = managed_settings::helper_base();
    let Some(origin) = base_pass_origin(&helpers(), tier.map(Origin::of)) else { return };
    let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
    runtime.spawn(async move {
        if let Some(refused) = pass(base, Some(origin), &load_errors).await {
            log("ERROR", &format!("policyHelper: the {} source {why} and its pass refused; exiting as the launch would have: {}", origin.name(), refused.message));
            helpers().decided_origin = Some(origin);
            refuse_and_exit(&refused.message);
        }
        if helpers().state.is_none() {
            return;
        }
        log("INFO", &format!("policyHelper: armed from the {} source, which {why}", origin.name()));
        announce();
    });
}

pub fn refuse_and_exit(message: &str) -> ! {
    use std::io::IsTerminal;
    if std::io::stdout().is_terminal() {
        eprintln!("\x1b[31m{message}\x1b[39m");
    } else {
        eprintln!("{message}");
    }
    std::process::exit(1);
}

#[derive(Clone, Debug)]
pub struct Tier {
    pub settings: Doc,
    pub remote_slot: bool,
    pub merges_output: bool,
    pub default_payload: bool,
}

pub fn tier() -> Option<Tier> {
    let state = helpers();
    let applied = state.state.as_ref()?;
    Some(Tier {
        settings: applied.output.managed_settings.clone()?,
        remote_slot: applied.armed_from_remote,
        merges_output: applied.merges_output,
        default_payload: applied.serving == Serving::Default,
    })
}

pub fn warnings() -> Vec<Notice> {
    let state = helpers();
    let mut out = state.selection_warnings.clone();
    if let Some(applied) = &state.state {
        out.extend(applied.warnings.iter().cloned());
    }
    out
}

pub fn append_system_prompt() -> Option<String> {
    let state = helpers();
    state.state.as_ref().filter(|applied| !applied.armed_from_remote)?.output.append_system_prompt.clone()
}

pub fn claude_md() -> Option<String> {
    let state = helpers();
    state.state.as_ref().filter(|applied| !applied.armed_from_remote)?.output.claude_md.clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn validate(key: &str, value: Value) -> (Option<Value>, Vec<Notice>) {
        let mut notices = Vec::new();
        let kept = validate_key(key, value, "managed-settings.json", &mut notices);
        (kept, notices)
    }

    #[test]
    fn a_policy_helper_takes_the_launch_and_managed_env_only() {
        let launch = vec![("PATH".to_string(), "/usr/bin".to_string()), ("GONE".to_string(), "1".to_string()), ("KEEP".to_string(), "launch".to_string())];
        let managed = json!({"KEEP": "managed", "ORG_ONLY": "x", "NUM": 3});
        let mut env = os_admin_env_from(launch, |name| name != "GONE", Some(&managed));
        env.sort();
        assert_eq!(
            env,
            vec![("KEEP".to_string(), "managed".to_string()), ("ORG_ONLY".to_string(), "x".to_string()), ("PATH".to_string(), "/usr/bin".to_string())]
        );
        let mut plain = os_admin_env_from(vec![("A".to_string(), "1".to_string())], |_| true, None);
        plain.sort();
        assert_eq!(plain, vec![("A".to_string(), "1".to_string())]);
    }

    #[test]
    fn singular_keeps_path_and_flags_ignored_fields() {
        let (kept, notices) = validate("policyHelper", json!({"path": "/usr/local/bin/h", "onFailure": "continue", "timeoutMs": 2000}));
        assert_eq!(kept, Some(json!({"path": "/usr/local/bin/h", "timeoutMs": 2000})));
        assert_eq!(notices.len(), 1);
        assert!(notices[0].status_only);
        assert!(notices[0].message().starts_with("\"onFailure\" on the singular policyHelper is ignored"));
    }

    #[test]
    fn singular_without_path_is_a_status_notice() {
        let (kept, notices) = validate("policyHelper", json!({"timeoutMs": 500}));
        assert_eq!(kept, None);
        assert_eq!(notices[0].message(), "Invalid input: expected string, received undefined. This field was ignored.");
        assert!(notices[0].status_only);
    }

    #[test]
    fn relative_entry_path_is_dropped_with_a_status_notice() {
        let (kept, notices) = validate("policyHelpers", json!({"macos": {"path": "bin/h"}}));
        assert_eq!(kept, Some(json!({})));
        let notice = notices.last().expect("notice");
        assert!(notice.status_only && !notice.startup_fatal);
        assert_eq!(notice.path(), "policyHelpers.macos");
        assert_eq!(notice.message(), "Invalid entry was ignored: path: path must be absolute. No policy helper runs on macos from this entry.");
    }

    #[test]
    fn refusing_entry_without_payload_is_startup_fatal() {
        let (_, notices) = validate("policyHelpers", json!({"macos": {"path": "/a/../h", "onFailure": "refuse"}}));
        let notice = notices.last().expect("notice");
        assert!(notice.startup_fatal);
        assert!(notice.message().ends_with("Its \"onFailure\" requires the helper, so when delivered from an OS-admin policy source (MDM or the managed settings file), Claude Code will not start until this is fixed."));
    }

    #[test]
    fn invalid_entry_keeps_its_payload() {
        let (kept, notices) = validate("policyHelpers", json!({"linux": {"path": "rel", "onFailure": "continue", "defaultSettings": {"model": "x"}}}));
        assert_eq!(kept, Some(json!({"linux": {"defaultSettings": {"model": "x"}}})));
        assert!(notices[0].message().starts_with("Invalid entry: its helper fields were ignored"));
    }

    #[test]
    fn non_object_map_is_fatal_and_empty() {
        let (kept, notices) = validate("policyHelpers", json!("nope"));
        assert_eq!(kept, Some(json!({})));
        assert!(notices[0].startup_fatal);
        assert!(notices[0].message().contains("(Invalid input: expected object, received string)"));
    }

    #[test]
    fn payload_refuses_envelope_keys() {
        let issues = payload_issues(&json!({"managedSettings": {}}));
        assert!(issues[0].starts_with("must not contain \"managedSettings\" \u{2014} a static payload is the managedSettings SUBTREE"));
    }

    #[test]
    fn helper_output_is_parsed_strictly() {
        let refused = validate_payload(&json!({"model": 5}), "policyHelper").err().expect("refused");
        assert!(refused.starts_with("managedSettings rejected: model: "), "{refused}");
        assert!(validate_payload(&json!({"someFutureKey": 1}), "policyHelper").is_ok());
        let payload = validate_payload(&json!({"cleanupPeriodDays": "x"}), "policyHelpers.default").err().expect("refused");
        assert!(payload.starts_with("payload rejected: cleanupPeriodDays: "), "{payload}");
    }

    #[test]
    fn strict_issues_name_marketplace_entries_as_written() {
        let refused = validate_payload(&json!({"strictKnownMarketplaces": [{"source": "hostPattern", "hostPattern": "("}, {"source": 3}]}), "policyHelper")
            .err()
            .expect("refused");
        assert!(refused.starts_with("managedSettings rejected: strictKnownMarketplaces.1"), "{refused}");
    }

    #[test]
    fn tuple_matches_the_reference_spelling() {
        let entry = Entry::read(&json!({"path": "/opt/h", "timeoutMs": 5000})).expect("entry");
        assert_eq!(entry.tuple().as_deref(), Some("[\"/opt/h\",5000,null]"));
        assert_eq!(describe_tuple("[\"/opt/h\",5000,null]").as_deref(), Some("\"/opt/h\" (timeout 5000ms)"));
    }

    #[test]
    fn envelope_issues_print_like_zod() {
        let issues = envelope_issues(&json!({"claudeMd": 3})).expect("issues");
        assert_eq!(issues, "[\n  {\n    \"expected\": \"string\",\n    \"code\": \"invalid_type\",\n    \"path\": [\n      \"claudeMd\"\n    ],\n    \"message\": \"Invalid input: expected string, received number\"\n  }\n]");
    }

    #[test]
    fn secret_names_are_scrubbed_for_remote_helpers() {
        assert!(secret_name("MY_API_TOKEN"));
        assert!(secret_name("githubToken"));
        assert!(!secret_name("TOKENIZER_PATH"));
        let env = remote_env(vec![("NPM_TOKEN".into(), "x".into()), ("HOME".into(), "/h".into()), ("LD_PRELOAD".into(), "y".into())]);
        assert!(env.iter().all(|(name, _)| name != "NPM_TOKEN" && name != "LD_PRELOAD"));
        let path = if cfg!(windows) {
            "C:\\Windows\\System32;C:\\Windows;C:\\Windows\\System32\\Wbem;C:\\Windows\\System32\\WindowsPowerShell\\v1.0"
        } else {
            "/usr/bin:/bin:/usr/sbin:/sbin"
        };
        assert!(env.iter().any(|(name, value)| name == "PATH" && value == path));
    }

    #[test]
    fn automount_roots() {
        assert!(network_root("/net/host/x"));
        assert!(network_root("/Network/Servers/a"));
        assert!(network_root("/.vol/1/2"));
        assert!(!network_root("/usr/local/bin/h"));
        assert!(magic_link("/proc/self/exe"));
    }

    #[test]
    fn a_helper_the_cached_remote_shadowed_runs_once_the_base_turns_back_to_it() {
        let shadowed = Helpers { mid_session_arming_enabled: true, decided_origin: Some(Origin::Remote), ..Helpers::default() };
        assert_eq!(base_pass_origin(&shadowed, Some(Origin::Plist)), Some(Origin::Plist));
        assert_eq!(base_pass_origin(&shadowed, Some(Origin::File)), Some(Origin::File));
        assert_eq!(base_pass_origin(&shadowed, Some(Origin::Remote)), None, "the remote copy is still the base");
        assert_eq!(base_pass_origin(&shadowed, Some(Origin::Parent)), None, "only an OS-admin source runs a helper");
        assert_eq!(base_pass_origin(&shadowed, None), None);

        let decided = Helpers { decided_origin: Some(Origin::File), ..shadowed };
        assert_eq!(base_pass_origin(&decided, Some(Origin::File)), None, "the launch already ran this source's pass");
        let in_hand = Helpers { initialize_attempted: true, decided_origin: Some(Origin::Remote), mid_session_arming_enabled: true, ..Helpers::default() };
        assert_eq!(base_pass_origin(&in_hand, Some(Origin::File)), None);
        let before_launch = Helpers { decided_origin: Some(Origin::Remote), ..Helpers::default() };
        assert_eq!(base_pass_origin(&before_launch, Some(Origin::File)), None);
    }
}
