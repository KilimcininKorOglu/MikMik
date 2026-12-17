use serde_json::{json, Value};

use super::{
    fold_aliases, foreign_plugin_source, js_type, quotable, received_value, repair_model_picker, repair_model_pricing, strict_run, Code, Doc, Issue, Notice,
    DECLARED_MARKETPLACE, MARKETPLACE_KINDS, MCP_ALLOWED, MCP_DENIED,
};
use crate::agent_hooks::{settings_records, HookSeverity};

pub(crate) const HOOK_EVENTS: [&str; 35] = [
    "PreToolUse", "PostToolUse", "PostToolUseFailure", "PostToolBatch", "Notification", "UserPromptSubmit", "UserPromptExpansion", "SessionStart",
    "SessionEnd", "Stop", "StopFailure", "Interrupt", "SubagentStart", "SubagentStop", "PreCompact", "PostCompact", "PreModelSwitch",
    "PostModelSwitch", "PermissionRequest", "PermissionDenied", "Setup", "TeammateIdle", "TaskCreated", "TaskCompleted", "Elicitation",
    "ElicitationResult", "ConfigChange", "WorktreeCreate", "WorktreeRemove", "InstructionsLoaded", "CwdChanged", "FileChanged",
    "DirectoryAdded", "MessageDisplay", "PreSkillShellCommand",
];

const DOCS: &str = "https://code.claude.com/docs/en";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Severity {
    Warning,
    Error,
    Fatal,
}

#[derive(Clone, Debug)]
pub(crate) struct FileError {
    pub file: String,
    pub path: String,
    pub message: String,
    pub severity: Severity,
    pub invalid_value: Option<String>,
    pub suggestion: Option<String>,
    pub doc_link: Option<String>,
    pub line: Option<usize>,
    pub column: Option<usize>,
}

impl FileError {
    fn new(file: &str, path: impl Into<String>, message: impl Into<String>, severity: Severity) -> FileError {
        FileError { file: file.to_string(), path: path.into(), message: message.into(), severity, invalid_value: None, suggestion: None, doc_link: None, line: None, column: None }
    }

    pub(in crate::managed_settings) fn warning(file: &str, path: impl Into<String>, message: impl Into<String>) -> FileError {
        FileError::new(file, path, message, Severity::Warning)
    }

    fn with_value(mut self, value: impl Into<String>) -> FileError {
        self.invalid_value = Some(value.into());
        self
    }

    fn docs(mut self, page: &str) -> FileError {
        self.doc_link = Some(format!("{DOCS}/{page}"));
        self
    }

    pub(crate) fn stops(&self) -> bool {
        self.severity != Severity::Warning
    }
}

pub(crate) struct FileRead {
    pub doc: Option<Doc>,
    pub errors: Vec<FileError>,
}

pub(crate) fn parse_document(text: &str) -> serde_json::Result<Value> {
    match serde_json::from_str(text) {
        Err(error) if error.to_string().starts_with("recursion limit exceeded") => {}
        result => return result,
    }

    // RawValue validates the entire document with an iterative container stack.
    // Keep the siblings and the information cut_depth needs at the boundary,
    // without ever constructing (or dropping) an arbitrarily deep Value.
    serde_json::from_str::<&serde_json::value::RawValue>(text)?;
    let mut out = String::new();
    let mut depth = 0;
    let mut objects_only = true;
    let mut start = 0;
    let mut at = 0;
    while at < text.len() {
        match text.as_bytes()[at] {
            open @ (b'{' | b'[') => {
                if depth == MAX_DEPTH {
                    out.push_str(&text[start..at]);
                    objects_only = true;
                }
                depth += 1;
                if open == b'[' {
                    objects_only = false;
                }
            }
            b'}' | b']' => {
                depth -= 1;
                if depth == MAX_DEPTH {
                    // Empty objects are omitted, other containers become null.
                    out.push_str(if objects_only { "{}" } else { "[]" });
                    start = at + 1;
                }
            }
            b',' | b':' | b' ' | b'\r' | b'\n' | b'\t' => {}
            _ => {
                // Let serde handle escapes, surrogate pairs and number ranges.
                let mut scalar = serde_json::Deserializer::from_str(&text[at..]).into_iter::<Value>();
                scalar.next().expect("validated scalar")?;
                at += scalar.byte_offset();
                if !text[at..].trim_start().starts_with(':') {
                    objects_only = false;
                }
                continue;
            }
        }
        at += 1;
    }
    out.push_str(&text[start..]);
    serde_json::from_str(&out)
}

pub(crate) fn read_file(file: &str, text: &str) -> FileRead {
    if text.trim().is_empty() {
        return FileRead { doc: Some(Doc::new()), errors: Vec::new() };
    }
    let parsed = parse_document(text);
    let Ok(doc @ Value::Object(_)) = parsed else {
        let error = match parsed {
            Err(_) | Ok(Value::Null) => {
                let mut error = FileError::new(file, "", "Invalid or malformed JSON", Severity::Error).with_value("null");
                if let Err(failure) = parsed {
                    error.line = Some(failure.line());
                    error.column = Some(failure.column() + usize::from(failure.is_eof()));
                }
                error
            }
            Ok(other) => {
                let got = js_type(Some(&other));
                FileError::new(file, "", format!("Expected object, but received {got}"), Severity::Error).with_value(got)
            }
        };
        return FileRead { doc: None, errors: vec![error] };
    };
    let (cut, dropped) = cut_depth(&doc);
    drop(doc);
    let Value::Object(mut doc) = cut else { unreachable!("an object cuts to an object") };
    let mut records = Vec::new();
    set_aside_managed_keys(&mut doc, file, &mut records);
    records.extend(depth_records(&dropped, &doc, file));
    prepass(&mut doc, file, &mut records);
    let issues = strict_run(&doc, &[]);
    let mut errors = records;
    if !issues.is_empty() {
        let found: Vec<FileError> = issues.into_iter().flat_map(|issue| worded(file, issue)).collect();
        errors.extend(found);
        return FileRead { doc: None, errors };
    }
    if errors.iter().any(|error| error.severity == Severity::Fatal) {
        return FileRead { doc: None, errors };
    }
    FileRead { doc: Some(doc), errors }
}

const MAX_DEPTH: usize = 64;

pub(crate) struct Dropped {
    key: String,
    count: usize,
    path: String,
}

fn is_container(value: &Value) -> bool {
    matches!(value, Value::Object(_) | Value::Array(_))
}

fn only_objects(value: &Value) -> bool {
    match value {
        Value::Object(map) => map.values().all(|child| is_container(child) && only_objects(child)),
        _ => false,
    }
}

pub(crate) fn cut_depth(value: &Value) -> (Value, Vec<Dropped>) {
    fn build(node: &Value, depth: usize) -> Value {
        match node {
            Value::Array(items) => Value::Array(
                items.iter().map(|item| if !is_container(item) { item.clone() } else if depth >= MAX_DEPTH { Value::Null } else { build(item, depth + 1) }).collect(),
            ),
            Value::Object(map) => {
                let mut out = serde_json::Map::new();
                for (key, item) in map {
                    if !is_container(item) {
                        out.insert(key.clone(), item.clone());
                    } else if depth >= MAX_DEPTH {
                        if !only_objects(item) {
                            out.insert(key.clone(), Value::Null);
                        }
                    } else {
                        out.insert(key.clone(), build(item, depth + 1));
                    }
                }
                Value::Object(out)
            }
            other => other.clone(),
        }
    }
    if !is_container(value) {
        return (value.clone(), Vec::new());
    }
    let mut dropped: Vec<Dropped> = Vec::new();
    let mut stack: Vec<(&Value, usize, Vec<String>, Option<String>)> = vec![(value, 1, Vec::new(), None)];
    while let Some((node, depth, keys, top)) = stack.pop() {
        let entries: Vec<(String, &Value)> = match node {
            Value::Array(items) => items.iter().enumerate().map(|(index, item)| (index.to_string(), item)).collect(),
            Value::Object(map) => map.iter().map(|(key, item)| (key.clone(), item)).collect(),
            _ => continue,
        };
        for (key, item) in entries {
            let top_key = top.clone().unwrap_or_else(|| key.clone());
            if !is_container(item) {
                continue;
            }
            if depth >= MAX_DEPTH {
                match dropped.iter_mut().find(|seen| seen.key == top_key) {
                    Some(seen) => seen.count += 1,
                    None => {
                        let mut path = keys.clone();
                        path.push(key);
                        dropped.push(Dropped { key: top_key, count: 1, path: path.join(".") });
                    }
                }
            } else {
                let mut path = keys.clone();
                path.push(key);
                stack.push((item, depth + 1, path, Some(top_key)));
            }
        }
    }
    if let Value::Object(root) = value {
        let order: Vec<&String> = root.keys().collect();
        dropped.sort_by_key(|seen| order.iter().position(|key| **key == seen.key).unwrap_or(0));
    }
    (build(value, 1), dropped)
}

fn shown_path(path: &str) -> String {
    let parts: Vec<String> = path.split('.').map(|part| quotable(part).to_string()).collect();
    if parts.len() <= 7 { parts.join(".") } else { format!("{}.\u{2026}", parts[..6].join(".")) }
}

fn depth_records(dropped: &[Dropped], doc: &Doc, file: &str) -> Vec<FileError> {
    dropped
        .iter()
        .map(|cut| {
            let key = quotable(&cut.key);
            let many = cut.count != 1;
            let values = if many { format!("{} values", cut.count) } else { "a value".to_string() };
            if cut.key == "hooks" && doc.get("hooks").is_some_and(Value::is_array) {
                return FileError::new(
                    file,
                    "hooks",
                    format!(
                        "\"hooks\" is written as nested arrays and holds {values} more than {MAX_DEPTH} levels deep that {} left out \u{2014} {}. Write \"hooks\" as an object of event names.",
                        if many { "were" } else { "was" },
                        crate::agent_hooks::GUARD_NOTE
                    ),
                    Severity::Fatal,
                )
                .docs("hooks");
            }
            let them = if many { "them" } else { "it" };
            FileError::warning(
                file,
                shown_path(&cut.path),
                format!(
                    "{} under \"{key}\" {} nested more than {MAX_DEPTH} levels deep, so Claude Code ignores {them}, and leaves {them} out if it saves a setting to this file. Reduce the nesting under \"{key}\".",
                    if many { format!("{} values", cut.count) } else { "A value".to_string() },
                    if many { "are" } else { "is" }
                ),
            )
        })
        .collect()
}

fn set_aside_managed_keys(doc: &mut Doc, file: &str, records: &mut Vec<FileError>) {
    for name in ["managedMcpServers", "isolation", "attributionProjectPolicy", "deniedModels", "availableModelsMatch"] {
        if doc.shift_remove(name).is_none() {
            continue;
        }
        if name == "managedMcpServers" && super::managed_servers_anywhere() {
            continue;
        }
        records.push(FileError::warning(file, name, format!("\"{name}\" is only honored from managed settings and was ignored here.")));
    }
}

fn notice(file: &str, from: Vec<Notice>) -> impl Iterator<Item = FileError> + '_ {
    from.into_iter().map(move |notice| FileError::warning(file, notice.path, notice.message))
}

fn prepass(doc: &mut Doc, file: &str, records: &mut Vec<FileError>) {
    let mut aliases = Vec::new();
    fold_aliases(doc, file, &mut aliases);
    records.extend(notice(file, aliases));
    for name in ["strictKnownMarketplaces", "blockedMarketplaces"] {
        if doc.get(name).is_some_and(Value::is_null) {
            doc.shift_remove(name);
        }
    }
    for name in ["enabledMcpjsonServers", "disabledMcpjsonServers"] {
        if let Some(Value::String(only)) = doc.get(name) {
            if !only.is_empty() && only.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-')) {
                doc.insert(name.to_string(), json!([only]));
            }
        }
    }
    permission_rules(doc, file, records);
    if crate::agent_hooks::top_level_guards(doc) {
        records.push(
            FileError::new(file, "hooks", format!("PreToolUse/PermissionRequest hooks are declared outside \"hooks\" (at the top level or under another key) \u{2014} {}.", crate::agent_hooks::GUARD_NOTE), Severity::Fatal)
                .docs("hooks"),
        );
    }
    for record in settings_records(doc, &HOOK_EVENTS) {
        let severity = match record.severity {
            HookSeverity::Warning => Severity::Warning,
            HookSeverity::Error => Severity::Error,
            HookSeverity::Fatal => Severity::Fatal,
        };
        let mut error = FileError::new(file, record.path, record.message, severity).docs("hooks");
        error.invalid_value = record.invalid_value;
        records.push(error);
    }
    if let Some(value) = doc.get("extraKnownMarketplaces") {
        if !value.is_object() {
            let got = js_type(Some(value)).to_string();
            doc.shift_remove("extraKnownMarketplaces");
            records.push(
                FileError::warning(file, "extraKnownMarketplaces", format!("\"extraKnownMarketplaces\" must be an object mapping marketplace names to declarations; received {got}. This field was ignored."))
                    .with_value(got),
            );
        } else {
            declared_marketplaces(doc, file, records);
        }
    }
    let mut rest = Vec::new();
    repair_model_picker(doc, file, &mut rest);
    repair_model_pricing(doc, file, &mut rest);
    records.extend(notice(file, rest));
    cross_session(doc, file, records);
    remote_control(doc, file, records);
    teammate_mode(doc, file, records);
    mcp_entries(doc, file, records);
}

fn declared_marketplaces(doc: &mut Doc, file: &str, records: &mut Vec<FileError>) {
    let Some(Value::Object(declared)) = doc.get_mut("extraKnownMarketplaces") else { return };
    let names: Vec<String> = declared.keys().cloned().collect();
    for name in names {
        let entry = &declared[&name];
        let parsed = DECLARED_MARKETPLACE.run(Some(entry));
        let source_kind = entry.pointer("/source/source").and_then(Value::as_str);
        let (reason, reserved) = if !parsed.valid() {
            let foreign_plugin = entry.pointer("/source/plugins").and_then(Value::as_array).is_some_and(|plugins| plugins.iter().any(foreign_plugin_source));
            if source_kind.is_some_and(|kind| !MARKETPLACE_KINDS.contains(&kind)) || foreign_plugin {
                continue;
            }
            let declared_name = entry.pointer("/source/name").and_then(Value::as_str).filter(|_| source_kind == Some("settings"));
            let reserved = parsed.issues.iter().all(|issue| issue.message == IMPERSONATION)
                && declared_name == Some(name.as_str())
                && crate::plugin_market::impersonates(&name);
            (summarized(&parsed.issues), reserved)
        } else if source_kind == Some("settings") && entry.pointer("/source/name").and_then(Value::as_str) != Some(name.as_str()) {
            let named = entry.pointer("/source/name").and_then(Value::as_str).unwrap_or_default();
            (format!("key \"{}\" must match the settings source name \"{}\"", quotable(&name), quotable(named)), false)
        } else {
            continue;
        };
        let message = if reserved {
            "Marketplace entry was ignored: its name reads like an official Anthropic or Claude marketplace. It stays in this file: rename it (the key and the source's name) to use it, or delete it. If /plugin also shows a marketplace of this name as refused, remove that one in /plugin \u{2192} Marketplaces once this entry is renamed or deleted.".to_string()
        } else {
            format!("Invalid marketplace entry was ignored: {reason}")
        };
        records.push(FileError::warning(file, format!("extraKnownMarketplaces.{}", quotable(&name)), message));
        declared.shift_remove(&name);
    }
}

const IMPERSONATION: &str = "Marketplace name impersonates an official Anthropic/Claude marketplace";

fn summarized(issues: &[Issue]) -> String {
    let shown: Vec<String> = issues
        .iter()
        .take(3)
        .map(|issue| {
            let path = issue.path.iter().map(|seg| quotable(&seg.to_string()).to_string()).collect::<Vec<_>>().join(".");
            let message = if issue.message.chars().count() > 160 {
                format!("{}\u{2026}", issue.message.chars().take(160).collect::<String>())
            } else {
                issue.message.clone()
            };
            if path.is_empty() { message } else { format!("{path}: {message}") }
        })
        .collect();
    match issues.len().saturating_sub(3) {
        0 => shown.join(", "),
        more => format!("{} (+{more} more)", shown.join(", ")),
    }
}

fn permission_rules(doc: &mut Doc, file: &str, records: &mut Vec<FileError>) {
    let Some(Value::Object(permissions)) = doc.get_mut("permissions") else { return };
    for list in ["allow", "deny", "ask"] {
        let Some(Value::Array(rules)) = permissions.get(list).cloned() else { continue };
        let path = format!("permissions.{list}");
        let mut kept = Vec::new();
        for rule in rules {
            let Value::String(text) = &rule else {
                records.push(FileError::warning(file, path.clone(), format!("Non-string value in {list} array was removed")).with_value(received_value(&rule)));
                continue;
            };
            if let Some((error, suggestion)) = crate::editor_permissions::rule_refusal(text, list) {
                let mut message = format!("Invalid permission rule \"{text}\" was skipped: {error}");
                if let Some(suggestion) = suggestion {
                    message.push_str(&format!(". {suggestion}"));
                }
                records.push(FileError::warning(file, path.clone(), message).with_value(text.clone()));
                continue;
            }
            kept.push(rule);
        }
        permissions.insert(list.to_string(), Value::Array(kept));
    }
}

fn quoted_list(values: &[&str]) -> String {
    values.iter().map(|value| format!("\"{value}\"")).collect::<Vec<_>>().join(", ")
}

fn cross_session(doc: &mut Doc, file: &str, records: &mut Vec<FileError>) {
    let Some(value) = doc.get("crossSessionInbound") else { return };
    if value.as_str().is_some_and(|mode| matches!(mode, "accept" | "hold" | "refuse")) {
        return;
    }
    let got = received_value(value);
    doc.shift_remove("crossSessionInbound");
    let listed = quoted_list(&["accept", "hold", "refuse"]);
    records.push(FileError::warning(
        file,
        "crossSessionInbound",
        format!("\"crossSessionInbound\" must be one of {listed}; received {got}. This value was ignored; while it is present, cross-session messages are held for your approval instead of being delivered. Set it to one of the values above."),
    ));
}

fn remote_control(doc: &mut Doc, file: &str, records: &mut Vec<FileError>) {
    const PATH: &str = "remoteControl.shareHostProfile";
    const THEN: &str = "While it is present, Remote Control environments report nothing about this machine.";
    let Some(value) = doc.get_mut("remoteControl") else { return };
    let listed = quoted_list(&["off", "basic", "full"]);
    let say = |records: &mut Vec<FileError>, what: String| records.push(FileError::warning(file, PATH, format!("{what}. {THEN}")));
    let Some(fields) = value.as_object_mut() else {
        let got = received_value(value);
        doc.shift_remove("remoteControl");
        say(records, format!("\"remoteControl\" must be an object like {{ \"shareHostProfile\": {} }}; received {got}", listed.replace(", ", " | ")));
        return;
    };
    let unknown: Vec<String> = fields.keys().filter(|key| *key != "shareHostProfile").map(|key| format!("\"{}\"", quotable(key))).collect();
    if !unknown.is_empty() {
        say(records, format!("\"remoteControl\" has an unrecognized key {} (its only key is \"shareHostProfile\")", unknown.join(", ")));
    }
    if let Some(profile) = fields.get("shareHostProfile").filter(|profile| !profile.as_str().is_some_and(|p| matches!(p, "off" | "basic" | "full"))) {
        let got = received_value(profile);
        fields.shift_remove("shareHostProfile");
        say(records, format!("\"{PATH}\" must be one of {listed}; received {got}"));
    }
}

fn teammate_mode(doc: &mut Doc, file: &str, records: &mut Vec<FileError>) {
    let Some(value) = doc.get("teammateMode") else { return };
    if value.as_str().is_some_and(|mode| matches!(mode, "auto" | "tmux" | "iterm2" | "in-process")) {
        return;
    }
    let got = received_value(value);
    doc.shift_remove("teammateMode");
    let listed = quoted_list(&["auto", "tmux", "iterm2", "in-process"]);
    records.push(FileError::warning(
        file,
        "teammateMode",
        format!("\"teammateMode\" must be one of {listed}; received {got}. This value is ignored and teammates use the mode from your other settings or the default (\"in-process\"); change it to one of the values above."),
    ));
}

fn mcp_entries(doc: &mut Doc, file: &str, records: &mut Vec<FileError>) {
    for (name, schema) in [("allowedMcpServers", &*MCP_ALLOWED), ("deniedMcpServers", &*MCP_DENIED)] {
        let Some(value) = doc.get(name) else { continue };
        let Value::Array(entries) = value else {
            let got = js_type(Some(value)).to_string();
            doc.shift_remove(name);
            records.push(FileError::warning(file, name, format!("\"{name}\" must be an array; received {got}. This field was ignored.")).with_value(got));
            continue;
        };
        let mut kept = Vec::new();
        for (index, entry) in entries.iter().enumerate() {
            match schema.run(Some(entry)).issues.into_iter().next() {
                None => kept.push(entry.clone()),
                Some(issue) => records.push(FileError::warning(file, format!("{name}[{index}]"), format!("Invalid entry was ignored: {}", issue.message)).with_value(entry.to_string())),
            }
        }
        if kept.len() < entries.len() {
            doc.insert(name.to_string(), Value::Array(kept));
        }
    }
}

fn type_words(message: &str) -> Option<(&str, &str)> {
    let rest = message.strip_prefix("Invalid input: expected ")?;
    rest.split_once(", received ")
}

fn number_bound(message: &str) -> Option<(String, bool)> {
    let rest = message.strip_prefix("Too small: expected number to be ")?;
    match rest.strip_prefix(">=") {
        Some(bound) => Some((bound.to_string(), true)),
        None => rest.strip_prefix('>').map(|bound| (bound.to_string(), false)),
    }
}

fn flattened(issue: Issue) -> Vec<Issue> {
    if issue.code != Code::InvalidUnion || issue.dotted() != "attribution" {
        return vec![issue];
    }
    let inner: Vec<Issue> = issue
        .errors
        .iter()
        .flatten()
        .filter(|inner| !inner.path.is_empty())
        .cloned()
        .map(|mut inner| {
            let mut path = issue.path.clone();
            path.append(&mut inner.path);
            inner.path = path;
            inner
        })
        .collect();
    if inner.is_empty() { vec![issue] } else { inner }
}

fn worded(file: &str, issue: Issue) -> Vec<FileError> {
    flattened(issue).into_iter().map(|issue| word(file, &issue)).collect()
}

fn word(file: &str, issue: &Issue) -> FileError {
    let path = issue.dotted();
    let mut message = issue.message.clone();
    let mut invalid_value = None;
    let mut expected: Option<String> = None;
    let mut received: Option<String> = None;
    let mut code = "other";
    // The hook checks word a wrong type the way zod's own issue does.
    let kind = if matches!(issue.code, Code::Custom) && type_words(&issue.message).is_some() { Code::InvalidType } else { issue.code };
    match kind {
        Code::InvalidValue => {
            code = "invalid_value";
            expected = Some(issue.values.iter().map(|value| format!("\"{value}\"")).collect::<Vec<_>>().join(", "));
            message = format!("Invalid value. Expected one of: {}", expected.clone().unwrap_or_default());
        }
        Code::InvalidType => {
            code = "invalid_type";
            if let Some((want, got)) = type_words(&issue.message) {
                expected = Some(want.to_string());
                received = Some(got.to_string());
                invalid_value = Some(got.to_string());
                message = if want == "object" && got == "null" && path.is_empty() { "Invalid or malformed JSON".to_string() } else { format!("Expected {want}, but received {got}") };
            }
        }
        Code::TooSmall => {
            code = "too_small";
            if let Some((bound, inclusive)) = number_bound(&issue.message) {
                expected = Some(bound.clone());
                message = format!("Number must be {} {bound}", if inclusive { "greater than or equal to" } else { "greater than" });
            }
        }
        _ => {}
    }
    let (suggestion, doc_link) = tip(&path, code, expected.as_deref(), received.as_deref(), !issue.values.is_empty());
    let mut error = FileError::new(file, path, message, Severity::Error);
    error.invalid_value = invalid_value;
    error.suggestion = suggestion.or_else(|| (code == "invalid_value" && !issue.values.is_empty()).then(|| format!("Valid values: {}", expected.clone().unwrap_or_default())));
    error.doc_link = doc_link;
    if error.doc_link.is_none() {
        let page = match error.path.split('.').next().unwrap_or_default() {
            "permissions" => Some("iam#configuring-permissions"),
            "env" => Some("settings#environment-variables"),
            "hooks" => Some("hooks"),
            _ => None,
        };
        error.doc_link = page.filter(|_| !error.path.is_empty()).map(|page| format!("{DOCS}/{page}"));
    }
    error
}

fn tip(path: &str, code: &str, expected: Option<&str>, received: Option<&str>, has_values: bool) -> (Option<String>, Option<String>) {
    let docs = |page: &str| Some(format!("{DOCS}/{page}"));
    let some = |text: &str| Some(text.to_string());
    if path == "permissions.defaultMode" && code == "invalid_value" {
        return (some("Valid modes: \"acceptEdits\" (auto-accept file edits), \"plan\" (analysis only), \"bypassPermissions\" (auto-accept all), or \"default\" (standard behavior)"), docs("iam#permission-modes"));
    }
    if path == "apiKeyHelper" && code == "invalid_type" {
        return (some("Provide a shell command that outputs your API key to stdout. The script should output only the API key. Example: \"/bin/generate_temp_api_key.sh\""), None);
    }
    if path == "cleanupPeriodDays" && code == "too_small" {
        return (some("cleanupPeriodDays must be at least 1. To keep transcripts for a long time, set a large number (e.g. 3650 for ~10 years). To disable transcript writes entirely, remove this setting and use the --no-session-persistence CLI flag or the SDK persistSession:false option instead. (0 is rejected because it previously silently disabled all transcript writes, which users setting it to mean \"never clean up\" did not expect.)"), None);
    }
    if path.starts_with("env.") && code == "invalid_type" {
        return (some("Environment variables must be strings. Wrap numbers and booleans in quotes. Example: \"DEBUG\": \"true\", \"PORT\": \"3000\""), docs("settings#environment-variables"));
    }
    if (path == "permissions.allow" || path == "permissions.deny") && code == "invalid_type" && expected == Some("array") {
        return (some("Permission rules must be in an array. Format: [\"Tool(specifier)\"]. Examples: [\"Bash(npm run build)\", \"Edit(docs/**)\", \"Read(~/.zshrc)\"]. Use * for wildcards."), None);
    }
    let command_missing = {
        let parts: Vec<&str> = path.split('.').collect();
        parts.len() >= 4 && parts[parts.len() - 1] == "command" && parts[parts.len() - 2].chars().all(|c| c.is_ascii_digit()) && parts[parts.len() - 3] == "hooks"
    };
    if command_missing && code == "invalid_type" && received == Some("undefined") {
        return (some("Command hooks require `command`. For exec form (no shell), set `command` to the executable and `args` to its arguments: {\"type\": \"command\", \"command\": \"echo\", \"args\": [\"hi\"]}. For shell form, set `command` to the full shell string: {\"type\": \"command\", \"command\": \"echo hi\"}."), docs("hooks#exec-form-and-shell-form"));
    }
    if path.contains("hooks") && code == "invalid_type" {
        return (some("Hooks use a matcher + hooks array. The matcher is a string: a tool name (\"Bash\"), pipe-separated list (\"Edit|Write\"), or empty to match all. Example: {\"PostToolUse\": [{\"matcher\": \"Edit|Write\", \"hooks\": [{\"type\": \"command\", \"command\": \"echo Done\"}]}]}"), None);
    }
    if code == "invalid_type" && expected == Some("boolean") {
        return (some("Use true or false without quotes. Example: \"includeCoAuthoredBy\": true"), None);
    }
    if code == "invalid_value" && has_values {
        return (None, None);
    }
    if path == "permissions.additionalDirectories" && code == "invalid_type" {
        return (some("Must be an array of directory paths. Example: [\"~/projects\", \"/tmp/workspace\"]. You can also use --add-dir flag or /add-dir command"), docs("iam#working-directories"));
    }
    (None, None)
}

pub(crate) fn edit_problems(value: &Value) -> Vec<String> {
    let (_, dropped) = cut_depth(value);
    if !dropped.is_empty() {
        let keys = dropped.iter().map(|cut| format!("\"{}\"", quotable(&cut.key))).collect::<Vec<_>>().join(", ");
        let verb = if dropped.len() == 1 { "holds" } else { "hold" };
        return vec![format!("- {keys} {verb} objects or arrays nested more than {MAX_DEPTH} levels deep, and Claude Code ignores anything nested that deep; reduce the nesting under {keys}")];
    }
    let mut lines = Vec::new();
    let doc = value.as_object();
    if let Some(doc) = doc {
        lines.extend(same_setting(doc).into_iter().map(|line| format!("- {line}")));
    }
    let issues = match doc {
        Some(doc) => {
            let mut doc = doc.clone();
            doc.retain(|key, value| !(value.is_null() && super::ALIASES.iter().any(|(alias, _)| *alias == key.as_str())));
            let mut issues = strict_run(&doc, &[]);
            if let Some(env) = doc.get("env").filter(|env| !env.is_object()) {
                issues.push(super::invalid_type("record", Some(env)).under(super::Seg::Key("env".into())));
            }
            let place = |issue: &Issue| match issue.path.first() {
                Some(super::Seg::Key(key)) => super::FIELDS.iter().position(|(name, _)| *name == key.as_str()).unwrap_or(usize::MAX),
                _ => usize::MAX,
            };
            issues.sort_by_key(place);
            issues
        }
        None => vec![super::invalid_type("object", Some(value))],
    };
    let worded_issues: Vec<FileError> = issues.into_iter().flat_map(|issue| worded("settings", issue)).collect();
    for error in worded_issues {
        let mut line = format!("- {}: {}", error.path, error.message);
        if let Some(suggestion) = &error.suggestion {
            line.push_str(&format!(". {suggestion}"));
        }
        lines.push(line);
    }
    let Some(doc) = doc else { return lines };
    // `.strict()`: keys the schema does not know, after the shape's issues.
    let unknown: Vec<&str> = doc.keys().map(String::as_str).filter(|key| !super::FIELDS.iter().any(|(name, _)| name == key)).collect();
    if !unknown.is_empty() {
        lines.push(format!("- : Unrecognized {}: {}", if unknown.len() == 1 { "field" } else { "fields" }, unknown.join(", ")));
    }
    if let Some(mode) = doc.get("crossSessionInbound").filter(|mode| !mode.as_str().is_some_and(|mode| matches!(mode, "accept" | "hold" | "refuse"))) {
        let listed = quoted_list(&["accept", "hold", "refuse"]);
        lines.push(format!("- crossSessionInbound: \"crossSessionInbound\" must be one of {listed}; received {}.", received_value(mode)));
    }
    if let Some(problem) = doc.get("strictPluginOnlyCustomization").and_then(crate::policy_helpers::plugin_only_problem) {
        lines.push(format!("- strictPluginOnlyCustomization: \"strictPluginOnlyCustomization\" {problem}."));
    }
    if let Some(problem) = doc.get("allowedProviders").and_then(crate::policy_helpers::providers_problem) {
        lines.push(format!("- allowedProviders: \"allowedProviders\" {problem}."));
    }
    lines.extend(unenforceable_patterns(doc).into_iter().map(|line| format!("- {line}")));
    lines.extend(helper_payload_problems(doc).into_iter().map(|line| format!("- {line}")));
    lines
}

fn same_setting(doc: &Doc) -> Vec<String> {
    super::ALIASES
        .iter()
        .filter(|(alias, canonical)| doc.get(*alias).is_some_and(|value| !value.is_null()) && doc.get(*canonical).is_some_and(|value| !value.is_null()))
        .map(|(alias, canonical)| format!("\"{alias}\" and \"{canonical}\" are the same setting; keep only \"{canonical}\""))
        .collect()
}

fn unenforceable_patterns(doc: &Doc) -> Vec<String> {
    let mut lines = Vec::new();
    for list in ["strictKnownMarketplaces", "blockedMarketplaces"] {
        let Some(Value::Array(entries)) = doc.get(list) else { continue };
        for (index, entry) in entries.iter().enumerate() {
            let parsed = super::ALLOWED_SOURCE.run(Some(entry));
            let Some(reason) = parsed.value.as_ref().filter(|_| parsed.valid()).and_then(super::unenforceable) else { continue };
            let tiers = if list == "blockedMarketplaces" { "clients keep it with a warning, but it can never match, so it blocks nothing" } else { "clients silently strip it at load" };
            lines.push(format!("{list}[{index}]: {reason} \u{2014} on policy tiers (managed settings) {tiers}; in user/project/local files the key is inert; fix or remove the entry"));
        }
    }
    lines
}

fn helper_payload_problems(doc: &Doc) -> Vec<String> {
    let Some(Value::Object(helpers)) = doc.get("policyHelpers") else { return Vec::new() };
    let mut payloads: Vec<(String, &Value)> = Vec::new();
    if let Some(payload) = helpers.get("default").filter(|payload| !payload.is_null()) {
        payloads.push(("policyHelpers.default".to_string(), payload));
    }
    for system in ["macos", "linux", "windows", "wsl"] {
        if let Some(payload) = helpers.get(system).and_then(Value::as_object).and_then(|entry| entry.get("defaultSettings")).filter(|payload| !payload.is_null()) {
            payloads.push((format!("policyHelpers.{system}.defaultSettings"), payload));
        }
    }
    let mut lines = Vec::new();
    for (label, payload) in payloads {
        if let Value::Object(fields) = payload {
            lines.extend(same_setting(fields).into_iter().map(|line| format!("{label}: {line}")));
            lines.extend(unenforceable_patterns(fields).into_iter().map(|line| format!("{label}.{line}")));
        }
        if let Some(refusal) = crate::policy_helpers::payload_refusal(payload, &label) {
            lines.push(format!("{label}: not a valid static settings payload \u{2014} Claude Code refuses to start on it when delivered from an OS-admin policy source ({refusal})"));
        }
    }
    lines
}

#[cfg(test)]
mod depth_tests {
    use super::*;

    #[test]
    fn deep_settings_preserve_siblings_but_never_skip_syntax_errors() {
        let nested = |leaf: &str| format!(r#"{{"customThing":{}{leaf}{},"verbose":true}}"#, "[".repeat(20_000), "]".repeat(20_000));
        let read = read_file("/s.json", &nested(r#"{"quoted":"\"[}"}"#));
        assert_eq!(read.doc.unwrap()["verbose"], true);
        assert_eq!(read.errors.len(), 1);
        assert_eq!(read.errors[0].severity, Severity::Warning);
        for bad in ["1,", r#""\ud800""#, "1e999"] {
            assert!(read_file("/s.json", &nested(bad)).doc.is_none());
        }
    }

    #[test]
    fn a_document_nested_past_the_parser_limit_is_cut_like_any_deep_one() {
        for levels in [70usize, 200, 1500] {
            let text = format!(r#"{{"customThing":{}1{},"verbose":true}}"#, "{\"k\":".repeat(levels), "}".repeat(levels));
            let read = read_file("/s.json", &text);
            let doc = read.doc.expect("the file still loads");
            assert_eq!(doc.get("verbose"), Some(&Value::Bool(true)));
            assert!(read.errors.iter().any(|error| error.message.contains("nested more than 64 levels deep")), "{levels}: {:?}", read.errors.iter().map(|e| &e.message).collect::<Vec<_>>());
            assert!(read.errors.iter().all(|error| !error.message.contains("recursion limit")));
        }
    }
}
