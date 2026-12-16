use serde_json::{json, Map, Value};

use crate::editor_edits::{invalid_option, invalid_type, js_string, key, utf16_len, Ctx, Issue, Patch, Seg, Source};

const HOOK_EVENTS: [&str; 35] = [
    "PreToolUse", "PostToolUse", "PostToolUseFailure", "PostToolBatch", "Notification", "UserPromptSubmit", "UserPromptExpansion",
    "SessionStart", "SessionEnd", "Stop", "StopFailure", "Interrupt", "SubagentStart", "SubagentStop", "PreCompact", "PostCompact",
    "PreModelSwitch", "PostModelSwitch", "PermissionRequest", "PermissionDenied", "Setup", "TeammateIdle", "TaskCreated",
    "TaskCompleted", "Elicitation", "ElicitationResult", "ConfigChange", "WorktreeCreate", "WorktreeRemove", "InstructionsLoaded",
    "CwdChanged", "FileChanged", "DirectoryAdded", "MessageDisplay", "PreSkillShellCommand",
];

const FORBIDDEN_KEYS: [&str; 3] = ["__proto__", "constructor", "prototype"];

const PROTOTYPE_NAMES: [&str; 12] = [
    "constructor", "__defineGetter__", "__defineSetter__", "hasOwnProperty", "__lookupGetter__",
    "__lookupSetter__", "isPrototypeOf", "propertyIsEnumerable", "toString", "valueOf", "__proto__",
    "toLocaleString",
];

pub(crate) struct Failure {
    pub(crate) error: String,
    code: &'static str,
    refusal: Option<(&'static str, String)>,
}

impl Failure {
    fn new(code: &'static str, error: String) -> Failure {
        Failure { error, code, refusal: None }
    }

    fn with_file(code: &'static str, error: String, refusal: &'static str, file: &std::path::Path) -> Failure {
        Failure { error, code, refusal: Some((refusal, file.display().to_string())) }
    }

    pub(crate) fn json(&self) -> String {
        let mut out = Map::new();
        out.insert("ok".into(), json!(false));
        out.insert("error".into(), json!(self.error));
        out.insert("code".into(), json!(self.code));
        if let Some((code, file)) = &self.refusal {
            out.insert("refusal".into(), json!({"code": code, "file": file}));
        }
        js_string(&Value::Object(out))
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Literal(&'static str),
    Str,
    NonEmptyStr,
    Url,
    Bool,
    Positive,
    Choice(&'static [&'static str]),
    ChoiceOr(&'static [&'static str], &'static str),
    StrList,
    StrRecord,
    AnyRecord,
}

struct Field {
    name: &'static str,
    kind: Kind,
    required: bool,
}

const fn req(name: &'static str, kind: Kind) -> Field {
    Field { name, kind, required: true }
}

const fn opt(name: &'static str, kind: Kind) -> Field {
    Field { name, kind, required: false }
}

const SHELLS: &[&str] = &["bash", "powershell"];
const ON_FAILURE: &[&str] = &["continue", "block"];
const CLOUD: &[&str] = &["device", "skip"];

const COMMAND: &[Field] = &[
    req("type", Kind::Literal("command")),
    req("command", Kind::Str),
    opt("args", Kind::StrList),
    opt("if", Kind::Str),
    opt("shell", Kind::Choice(SHELLS)),
    opt("timeout", Kind::Positive),
    opt("onFailure", Kind::Choice(ON_FAILURE)),
    opt("statusMessage", Kind::Str),
    opt("once", Kind::Bool),
    opt("async", Kind::Bool),
    opt("asyncRewake", Kind::Bool),
    opt("rewakeMessage", Kind::NonEmptyStr),
    opt("rewakeSummary", Kind::NonEmptyStr),
    opt("cloud", Kind::ChoiceOr(CLOUD, "skip")),
];

const PROMPT: &[Field] = &[
    req("type", Kind::Literal("prompt")),
    req("prompt", Kind::Str),
    opt("if", Kind::Str),
    opt("timeout", Kind::Positive),
    opt("model", Kind::Str),
    opt("continueOnBlock", Kind::Bool),
    opt("statusMessage", Kind::Str),
    opt("once", Kind::Bool),
];

const AGENT: &[Field] = &[
    req("type", Kind::Literal("agent")),
    req("prompt", Kind::Str),
    opt("if", Kind::Str),
    opt("timeout", Kind::Positive),
    opt("model", Kind::Str),
    opt("statusMessage", Kind::Str),
    opt("once", Kind::Bool),
];

const HTTP: &[Field] = &[
    req("type", Kind::Literal("http")),
    req("url", Kind::Url),
    opt("if", Kind::Str),
    opt("timeout", Kind::Positive),
    opt("onFailure", Kind::Choice(ON_FAILURE)),
    opt("headers", Kind::StrRecord),
    opt("allowedEnvVars", Kind::StrList),
    opt("statusMessage", Kind::Str),
    opt("once", Kind::Bool),
    opt("cloud", Kind::ChoiceOr(CLOUD, "skip")),
];

const MCP_TOOL: &[Field] = &[
    req("type", Kind::Literal("mcp_tool")),
    req("server", Kind::Str),
    req("tool", Kind::Str),
    opt("input", Kind::AnyRecord),
    opt("if", Kind::Str),
    opt("timeout", Kind::Positive),
    opt("statusMessage", Kind::Str),
    opt("once", Kind::Bool),
];

const HOOK_TYPES: [(&str, &[Field]); 5] =
    [("command", COMMAND), ("prompt", PROMPT), ("agent", AGENT), ("http", HTTP), ("mcp_tool", MCP_TOOL)];

fn field_value(field: &Field, value: &Value) -> Result<Value, Issue> {
    let path = || key(field.name);
    let expect = |expected: &str| invalid_type(path(), expected, Some(value));
    match field.kind {
        Kind::Literal(literal) => match value.as_str() {
            Some(text) if text == literal => Ok(value.clone()),
            _ => Err(Issue::new(path(), "invalid_value", format!("Invalid input: expected \"{literal}\""))),
        },
        Kind::Str => value.as_str().map(|_| value.clone()).ok_or_else(|| expect("string")),
        Kind::NonEmptyStr => match value.as_str() {
            Some(text) if utf16_len(text) >= 1 => Ok(value.clone()),
            Some(_) => Err(Issue::new(path(), "too_small", "Too small: expected string to have >=1 characters".into())),
            None => Err(expect("string")),
        },
        Kind::Url => {
            let Some(text) = value.as_str() else { return Err(expect("string")) };
            let trimmed = crate::editor_edits::js_trim(text);
            match reqwest::Url::parse(trimmed) {
                Ok(_) => Ok(json!(trimmed)),
                Err(_) => Err(Issue::new(path(), "invalid_format", "Invalid URL".into())),
            }
        }
        Kind::Bool => value.as_bool().map(|_| value.clone()).ok_or_else(|| expect("boolean")),
        Kind::Positive => match value.as_f64() {
            Some(number) if number > 0.0 => Ok(value.clone()),
            Some(_) => Err(Issue::new(path(), "too_small", "Too small: expected number to be >0".into())),
            None => Err(expect("number")),
        },
        Kind::Choice(choices) => match value.as_str() {
            Some(text) if choices.contains(&text) => Ok(value.clone()),
            _ => Err(invalid_option(path(), choices)),
        },
        Kind::ChoiceOr(choices, fallback) => Ok(match value.as_str() {
            Some(text) if choices.contains(&text) => value.clone(),
            _ => json!(fallback),
        }),
        Kind::StrList => {
            let Some(items) = value.as_array() else { return Err(expect("array")) };
            for (index, item) in items.iter().enumerate() {
                if !item.is_string() {
                    return Err(invalid_type(vec![Seg::Key(field.name.into()), Seg::Index(index)], "string", Some(item)));
                }
            }
            Ok(value.clone())
        }
        Kind::StrRecord => {
            let Some(entries) = value.as_object() else { return Err(expect("record")) };
            for (name, item) in entries {
                if !item.is_string() {
                    return Err(invalid_type(vec![Seg::Key(field.name.into()), Seg::Key(name.clone())], "string", Some(item)));
                }
            }
            Ok(value.clone())
        }
        Kind::AnyRecord => value.as_object().map(|_| value.clone()).ok_or_else(|| expect("record")),
    }
}

fn parse_hook(hook: &Value) -> Result<Map<String, Value>, Issue> {
    let Some(object) = hook.as_object() else {
        return Err(invalid_type(Vec::new(), "object", Some(hook)));
    };
    let fields = object.get("type").and_then(Value::as_str).and_then(|kind| {
        HOOK_TYPES.iter().find(|(name, _)| *name == kind).map(|(_, fields)| *fields)
    });
    let Some(fields) = fields else {
        let options = HOOK_TYPES.iter().map(|(name, _)| format!("'{name}'")).collect::<Vec<_>>().join(" | ");
        return Err(Issue::new(key("type"), "invalid_union", format!("Invalid discriminator value. Expected {options}")));
    };
    let mut out = Map::new();
    for field in fields {
        match object.get(field.name) {
            Some(value) => {
                out.insert(field.name.to_string(), field_value(field, value)?);
            }
            None if field.required => {
                let issue = match field.kind {
                    Kind::Url | Kind::Str => invalid_type(key(field.name), "string", None),
                    _ => invalid_type(key(field.name), "unknown", None),
                };
                return Err(issue);
            }
            None => {}
        }
    }
    Ok(out)
}

fn stable(value: &Value) -> String {
    match value {
        Value::Array(items) => format!("[{}]", items.iter().map(stable).collect::<Vec<_>>().join(",")),
        Value::Object(object) => {
            let mut keys: Vec<&String> = object.keys().collect();
            keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
            let parts: Vec<String> = keys.iter().map(|k| format!("{}:{}", js_string(&json!(k)), stable(&object[*k]))).collect();
            format!("{{{}}}", parts.join(","))
        }
        other => js_string(other),
    }
}

fn is_http_with_headers(hook: &Map<String, Value>) -> bool {
    hook.get("type").and_then(Value::as_str) == Some("http") && hook.contains_key("headers")
}

fn without_header_values(hook: &Map<String, Value>) -> Value {
    let mut hook = hook.clone();
    if is_http_with_headers(&hook) {
        if let Some(Value::Object(headers)) = hook.get_mut("headers") {
            for value in headers.values_mut() {
                *value = json!("");
            }
        }
    }
    Value::Object(hook)
}

fn exact_key(hook: &Map<String, Value>) -> String {
    let mut hook = hook.clone();
    if is_http_with_headers(&hook) {
        if let Some(Value::Object(headers)) = hook.get("headers").cloned() {
            let mut lowered = Map::new();
            for (name, value) in headers {
                lowered.insert(name.to_lowercase(), value);
            }
            hook.insert("headers".into(), Value::Object(lowered));
        }
    }
    stable(&Value::Object(hook))
}

fn same_hook(stored: &Value, wanted: &Map<String, Value>) -> bool {
    parse_hook(stored).is_ok_and(|parsed| stable(&without_header_values(&parsed)) == stable(&without_header_values(wanted)))
}

fn group_matcher(group: &Value) -> Option<String> {
    let object = group.as_object()?;
    if !object.get("hooks").is_some_and(Value::is_array) {
        return None;
    }
    match object.get("matcher") {
        None | Some(Value::Null) => Some(String::new()),
        Some(Value::String(matcher)) => Some(matcher.clone()),
        Some(_) => None,
    }
}

fn group_hooks(group: &Value) -> &[Value] {
    group.get("hooks").and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

#[derive(Clone, Copy, PartialEq)]
enum Clash {
    Exact,
    ByHeaders,
}

fn clash(groups: &[Value], matcher: &str, hook: &Map<String, Value>, skip: Option<(usize, usize)>) -> Option<Clash> {
    let parsed = parse_hook(&Value::Object(hook.clone())).ok()?;
    let wanted = exact_key(&parsed);
    let mut by_headers = false;
    for (group_index, group) in groups.iter().enumerate() {
        if group_matcher(group).as_deref() != Some(matcher) {
            continue;
        }
        for (index, stored) in group_hooks(group).iter().enumerate() {
            if skip == Some((group_index, index)) {
                continue;
            }
            if parse_hook(stored).is_ok_and(|stored| exact_key(&stored) == wanted) {
                return Some(Clash::Exact);
            }
            if same_hook(stored, &parsed) {
                by_headers = true;
            }
        }
    }
    by_headers.then_some(Clash::ByHeaders)
}

fn carry_over(stored: &Value, wanted: &Map<String, Value>) -> Map<String, Value> {
    let mut next = wanted.clone();
    let mut kept = Map::new();
    if let (Some(object), Ok(parsed)) = (stored.as_object(), parse_hook(stored)) {
        for (name, value) in object {
            if !parsed.contains_key(name) && !FORBIDDEN_KEYS.contains(&name.as_str()) {
                kept.insert(name.clone(), value.clone());
            }
        }
        let http = |hook: &Map<String, Value>| hook.get("type").and_then(Value::as_str) == Some("http");
        if http(&parsed) && http(&next) {
            let old = parsed.get("headers").and_then(Value::as_object).cloned().unwrap_or_default();
            match next.get("headers").and_then(Value::as_object).cloned() {
                None => {
                    if let Some(headers) = parsed.get("headers") {
                        kept.insert("headers".into(), headers.clone());
                    }
                }
                Some(headers) => {
                    let filled: Map<String, Value> = headers
                        .into_iter()
                        .map(|(name, value)| {
                            let value = if value.as_str() == Some("") {
                                old.get(&name)
                                    .or_else(|| {
                                        let lower = name.to_lowercase();
                                        old.iter().rev().find(|(stored, _)| stored.to_lowercase() == lower).map(|(_, v)| v)
                                    })
                                    .cloned()
                                    .unwrap_or_else(|| json!(""))
                            } else {
                                value
                            };
                            (name, value)
                        })
                        .collect();
                    next.insert("headers".into(), Value::Object(filled));
                }
            }
        }
    }
    for (name, value) in next {
        kept.insert(name, value);
    }
    if kept.get("type").and_then(Value::as_str) == Some("http")
        && kept.get("headers").and_then(Value::as_object).is_some_and(Map::is_empty)
    {
        kept.shift_remove("headers");
    }
    kept
}

fn count_matching(settings: Option<&Map<String, Value>>, target: &Target) -> usize {
    let Some(groups) = settings.and_then(|s| s.get("hooks")).and_then(Value::as_object).and_then(|h| h.get(&target.event)).and_then(Value::as_array) else {
        return 0;
    };
    groups
        .iter()
        .filter(|group| group_matcher(group).as_deref() == Some(target.matcher.as_str()))
        .flat_map(group_hooks)
        .filter(|stored| same_hook(stored, &target.hook))
        .count()
}

#[derive(Clone, Copy, PartialEq)]
enum Op {
    Add,
    Replace,
    Remove,
}

struct Target {
    event: String,
    matcher: String,
    hook: Map<String, Value>,
}

struct Edit {
    op: Op,
    source: Source,
    event: String,
    matcher: String,
    hook: Option<Map<String, Value>>,
    target: Option<Target>,
}

fn matcher_of(value: Option<&Value>, label: &str) -> Result<String, String> {
    match value {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(matcher)) if utf16_len(matcher) > 10000 => Err(format!("edit_hook: {label} is too long")),
        Some(Value::String(matcher)) if PROTOTYPE_NAMES.contains(&matcher.as_str()) => {
            Err(format!("edit_hook: {label} is not allowed"))
        }
        Some(Value::String(matcher)) => Ok(matcher.clone()),
        Some(_) => Err(format!("edit_hook: {label} must be a string")),
    }
}

fn has_forbidden_key(value: &Value) -> bool {
    match value {
        Value::Array(items) => items.iter().any(has_forbidden_key),
        Value::Object(object) => {
            object.iter().any(|(name, item)| FORBIDDEN_KEYS.contains(&name.as_str()) || has_forbidden_key(item))
        }
        _ => false,
    }
}

fn hook_of(value: Option<&Value>, label: &str) -> Result<Map<String, Value>, String> {
    let Some(value) = value.filter(|value| value.is_object()) else {
        return Err(format!("edit_hook: {label} must be an object"));
    };
    if has_forbidden_key(value) {
        return Err(format!("edit_hook: {label} has a key that is not allowed"));
    }
    if utf16_len(&js_string(value)) > 262144 {
        return Err(format!("edit_hook: {label} is too large"));
    }
    parse_hook(value).map_err(|issue| {
        let path = if issue.path.is_empty() { String::new() } else { format!(" ({})", issue.dotted()) };
        format!("edit_hook: {label} is not a valid hook{path}: {}", issue.message)
    })
}

fn event_of(value: Option<&Value>) -> Option<String> {
    value.and_then(Value::as_str).filter(|event| HOOK_EVENTS.contains(event)).map(str::to_string)
}

fn parse_edit(edit: &Map<String, Value>) -> Result<Edit, String> {
    let op = match edit.get("op").and_then(Value::as_str) {
        Some("add") => Op::Add,
        Some("replace") => Op::Replace,
        Some("remove") => Op::Remove,
        _ => return Err("edit_hook: op must be add, replace, or remove".into()),
    };
    let source = edit
        .get("source")
        .and_then(Value::as_str)
        .and_then(Source::parse)
        .ok_or("edit_hook: source must be userSettings, projectSettings, or localSettings")?;
    let event = event_of(edit.get("event")).ok_or("edit_hook: event is not a known hook event")?;
    let matcher = matcher_of(edit.get("matcher"), "matcher")?;
    let hook = match op {
        Op::Add | Op::Replace => Some(hook_of(edit.get("hook"), "hook")?),
        Op::Remove => None,
    };
    let target = match op {
        Op::Add => None,
        Op::Replace | Op::Remove => {
            let Some(target) = edit.get("target").and_then(Value::as_object) else {
                return Err("edit_hook: target must be an object for replace and remove".into());
            };
            let event = event_of(target.get("event")).ok_or("edit_hook: target.event is not a known hook event")?;
            let matcher = matcher_of(target.get("matcher"), "target.matcher")?;
            let hook = hook_of(target.get("hook"), "target.hook")?;
            Some(Target { event, matcher, hook })
        }
    };
    Ok(Edit { op, source, event, matcher, hook, target })
}

fn sanitize(text: &str) -> String {
    static INVISIBLE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"[\p{Cc}\p{Cf}\p{Zl}\p{Zp}\p{Default_Ignorable_Code_Point}\x{2800}]|[\p{Zs}&&[^\x20]]")
            .expect("valid pattern")
    });
    let head: String = {
        let mut units = 0;
        text.chars().take_while(|c| {
            units += c.len_utf16();
            units <= 4096
        }).collect()
    };
    let cleaned = INVISIBLE.replace_all(&head, "");
    let mut units = 0;
    cleaned
        .chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= 1024
        })
        .collect()
}

enum Outcome {
    Applied,
    Duplicate,
    TwinByHeaders,
    NotAList,
    TargetMissing,
}

fn apply(settings: Option<&Map<String, Value>>, edit: &Edit) -> (Option<Patch>, Outcome) {
    let hooks = match settings.and_then(|s| s.get("hooks")) {
        None => Map::new(),
        Some(Value::Object(hooks)) => hooks.clone(),
        Some(_) => return (None, Outcome::NotAList),
    };
    let mut touched: Vec<(String, Vec<Value>)> = Vec::new();
    fn list<'a>(hooks: &Map<String, Value>, touched: &'a mut Vec<(String, Vec<Value>)>, event: &str) -> Option<&'a mut Vec<Value>> {
        let index = match touched.iter().position(|(name, _)| name == event) {
            Some(index) => index,
            None => {
                let groups = match hooks.get(event) {
                    None => Vec::new(),
                    Some(Value::Array(groups)) => groups.clone(),
                    Some(_) => return None,
                };
                touched.push((event.to_string(), groups));
                touched.len() - 1
            }
        };
        Some(&mut touched[index].1)
    }
    let placed: Map<String, Value>;
    match (edit.op, &edit.target) {
        (Op::Add, _) | (_, None) => placed = edit.hook.clone().unwrap_or_default(),
        (op, Some(target)) => {
            let Some(groups) = list(&hooks, &mut touched, &target.event) else {
                return (None, Outcome::NotAList);
            };
            let mut found = None;
            for (group_index, group) in groups.iter().enumerate() {
                if group_matcher(group).as_deref() != Some(target.matcher.as_str()) {
                    continue;
                }
                if let Some(index) = group_hooks(group).iter().position(|stored| same_hook(stored, &target.hook)) {
                    found = Some((group_index, index));
                    break;
                }
            }
            let Some((group_index, index)) = found else {
                return (None, Outcome::TargetMissing);
            };
            let wanted = edit.hook.clone().unwrap_or_default();
            if op == Op::Replace && edit.event == target.event && edit.matcher == target.matcher {
                let stored = group_hooks(&groups[group_index])[index].clone();
                let next = carry_over(&stored, &wanted);
                if let Some(found) = clash(groups, &target.matcher, &next, Some((group_index, index))) {
                    return (None, clash_outcome(found));
                }
                if let Some(Value::Array(items)) = groups[group_index].get_mut("hooks") {
                    items[index] = Value::Object(next);
                }
                return (Some(hooks_patch(&hooks, touched)), Outcome::Applied);
            }
            let mut removed = Value::Null;
            let mut emptied = false;
            if let Some(Value::Array(items)) = groups[group_index].get_mut("hooks") {
                removed = items.remove(index);
                emptied = items.is_empty();
            }
            if emptied {
                groups.remove(group_index);
            }
            if op == Op::Remove {
                return (Some(hooks_patch(&hooks, touched)), Outcome::Applied);
            }
            placed = carry_over(&removed, &wanted);
        }
    }
    let Some(groups) = list(&hooks, &mut touched, &edit.event) else {
        return (None, Outcome::NotAList);
    };
    if let Some(found) = clash(groups, &edit.matcher, &placed, None) {
        return (None, clash_outcome(found));
    }
    let existing = groups.iter().position(|group| group_matcher(group).as_deref() == Some(edit.matcher.as_str()));
    match existing {
        Some(index) => {
            if let Some(Value::Array(items)) = groups[index].get_mut("hooks") {
                items.push(Value::Object(placed));
            }
        }
        None => {
            let mut group = Map::new();
            if !edit.matcher.is_empty() {
                group.insert("matcher".into(), json!(edit.matcher));
            }
            group.insert("hooks".into(), json!([Value::Object(placed)]));
            groups.push(Value::Object(group));
        }
    }
    (Some(hooks_patch(&hooks, touched)), Outcome::Applied)
}

fn clash_outcome(found: Clash) -> Outcome {
    match found {
        Clash::Exact => Outcome::Duplicate,
        Clash::ByHeaders => Outcome::TwinByHeaders,
    }
}

fn hooks_patch(hooks: &Map<String, Value>, touched: Vec<(String, Vec<Value>)>) -> Patch {
    let remaining = hooks.keys().any(|name| match touched.iter().find(|(event, _)| event == name) {
        None => true,
        Some((_, groups)) => !groups.is_empty(),
    });
    let kept = touched.iter().any(|(_, groups)| !groups.is_empty());
    if !remaining && !kept {
        return Patch::object(vec![("hooks", Patch::Remove)]);
    }
    let entries = touched
        .into_iter()
        .map(|(event, groups)| (event, if groups.is_empty() { Patch::Remove } else { Patch::Put(Value::Array(groups)) }))
        .collect();
    Patch::object(vec![("hooks", Patch::Merge(entries))])
}

fn policy_refusal(ctx: &Ctx) -> Option<&'static str> {
    let policy = ctx.policy.as_ref();
    let flag = |name: &str| policy.and_then(|p| p.get(name)) == Some(&Value::Bool(true));
    if flag("disableAllHooks") {
        return Some("edit_hook: hooks are disabled by managed settings");
    }
    if flag("allowManagedHooksOnly") {
        return Some("edit_hook: managed settings allow managed hooks only");
    }
    let plugin_only = match policy.and_then(|p| p.get("strictPluginOnlyCustomization")) {
        Some(Value::Bool(true)) => true,
        Some(Value::Array(surfaces)) => surfaces.iter().any(|surface| surface.as_str() == Some("hooks")),
        _ => false,
    };
    if plugin_only {
        return Some("edit_hook: managed settings restrict hooks to plugin sources");
    }
    if ctx.policy_unreadable {
        return Some("edit_hook: managed settings could not be read, so hooks cannot be edited");
    }
    None
}

pub(crate) fn run(ctx: &Ctx, edit: &Value) -> Result<(), Failure> {
    if let Some(refusal) = policy_refusal(ctx) {
        return Err(Failure::new("policy_locked", refusal.to_string()));
    }
    let Some(object) = edit.as_object() else {
        return Err(Failure::new("bad_request", "edit_hook: the edit must be a JSON object".into()));
    };
    let edit = parse_edit(object).map_err(|error| Failure::new("bad_request", sanitize(&error)))?;
    let source = edit.source;
    if !ctx.enabled(source) {
        return Err(Failure::new(
            "source_disabled",
            format!("edit_hook: the {} source is disabled for this session (--setting-sources)", source.name()),
        ));
    }
    let path = ctx.path(source);
    let settings = ctx.settings(source);
    if settings.is_none() && ctx.has_errors(source) {
        return Err(Failure::with_file(
            "file_unloadable",
            format!("edit_hook: the {} file has errors and could not be loaded; fix it by hand first", source.name()),
            "unloadable",
            &path,
        ));
    }
    let missing = || {
        Failure::new(
            "target_missing",
            format!("edit_hook: that hook is no longer in {}; it may have been changed outside this dialog", source.name()),
        )
    };
    if let Some(target) = &edit.target {
        match count_matching(settings.as_ref(), target) {
            0 => return Err(missing()),
            1 => {}
            _ => {
                return Err(Failure::with_file(
                    "target_ambiguous",
                    format!(
                        "edit_hook: more than one identical hook is configured for {} in {}; edit the file by hand",
                        edit.event,
                        source.name()
                    ),
                    "twins",
                    &path,
                ));
            }
        }
    }
    let mut outcome = Outcome::TargetMissing;
    let written = ctx.update(source, |settings| {
        let (patch, result) = apply(settings, &edit);
        outcome = result;
        patch
    });
    if let Err(error) = written {
        return Err(Failure::new("write_failed", format!("edit_hook: the settings write failed: {}", sanitize(&error))));
    }
    let (event, name) = (&edit.event, source.name());
    match outcome {
        Outcome::Applied => Ok(()),
        Outcome::Duplicate => Err(Failure::new(
            "duplicate",
            format!("edit_hook: an identical hook is already configured for {event} in {name}"),
        )),
        Outcome::TwinByHeaders => Err(Failure::new(
            "twin_by_headers",
            format!("edit_hook: a hook that differs from this one only in header values is already configured for {event} in {name}; this dialog could not tell the two apart afterwards, so edit the file by hand to keep both"),
        )),
        Outcome::NotAList => Err(Failure::with_file(
            "not_a_list",
            format!("edit_hook: the {event} entry in {name} is not a list; fix the file by hand"),
            "not-a-list",
            &path,
        )),
        Outcome::TargetMissing => Err(missing()),
    }
}
