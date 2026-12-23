use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use super::{empty_tree, Doc, Notice, COMPOSITION_KEYS, RESTRICTIONS};
use crate::config;
use crate::editor_edits::js_trim;

pub(super) mod user_file;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Code {
    InvalidType,
    InvalidValue,
    TooSmall,
    TooBig,
    InvalidFormat,
    Custom,
    InvalidUnion,
}

#[derive(Clone, Debug, PartialEq)]
enum Seg {
    Key(String),
    Index(usize),
}

impl std::fmt::Display for Seg {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Seg::Key(key) => f.write_str(key),
            Seg::Index(index) => write!(f, "{index}"),
        }
    }
}

#[derive(Clone, Debug)]
struct Issue {
    code: Code,
    path: Vec<Seg>,
    message: String,
    expected: Option<&'static str>,
    values: Vec<&'static str>,
    continues: bool,
    note: Option<&'static str>,
    errors: Vec<Vec<Issue>>,
}

impl Issue {
    fn new(code: Code, message: impl Into<String>) -> Issue {
        Issue {
            code,
            path: Vec::new(),
            message: message.into(),
            expected: None,
            values: Vec::new(),
            continues: false,
            note: None,
            errors: Vec::new(),
        }
    }

    fn check(code: Code, message: impl Into<String>) -> Issue {
        Issue { continues: true, ..Issue::new(code, message) }
    }

    fn at(path: &str, message: impl Into<String>) -> Issue {
        Issue { path: path.split('.').map(|part| Seg::Key(part.to_string())).collect(), ..Issue::new(Code::Custom, message) }
    }

    fn under(mut self, seg: Seg) -> Issue {
        self.path.insert(0, seg);
        self
    }

    fn dotted(&self) -> String {
        self.path.iter().map(Seg::to_string).collect::<Vec<_>>().join(".")
    }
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

fn invalid_type(expected: &'static str, value: Option<&Value>) -> Issue {
    // An absent value has no `input`, which is what a `.catch` reads first.
    Issue {
        expected: value.map(|_| expected),
        ..Issue::new(Code::InvalidType, format!("Invalid input: expected {expected}, received {}", received(value)))
    }
}

fn invalid_value(values: &[&'static str]) -> Issue {
    let message = match values {
        [one] => format!("Invalid input: expected \"{one}\""),
        _ => format!("Invalid option: expected one of {}", values.iter().map(|value| format!("\"{value}\"")).collect::<Vec<_>>().join("|")),
    };
    Issue { values: values.to_vec(), ..Issue::new(Code::InvalidValue, message) }
}

#[derive(Clone, Debug)]
struct Parsed {
    value: Option<Value>,
    issues: Vec<Issue>,
}

impl Parsed {
    fn ok(value: Option<Value>) -> Parsed {
        Parsed { value, issues: Vec::new() }
    }

    fn fail(issue: Issue) -> Parsed {
        Parsed { value: None, issues: vec![issue] }
    }

    fn valid(&self) -> bool {
        self.issues.is_empty()
    }

    fn aborted(&self) -> bool {
        self.issues.iter().any(|issue| !issue.continues)
    }
}

enum TextCheck {
    Min(usize, Option<&'static str>),
    Max(usize, Option<&'static str>),
    Pattern(&'static str, Option<&'static str>),
    StartsWith(&'static str, Option<&'static str>),
    Length(usize),
    Url,
    Holds(fn(&str) -> bool, &'static str),
    Judge(fn(&str) -> Option<String>),
}

impl TextCheck {
    fn test(&self, text: &str) -> Option<Issue> {
        let length = text.encode_utf16().count();
        let issue = |code: Code, message: &Option<&'static str>, default: String| Issue::check(code, message.map_or(default, str::to_string));
        match self {
            TextCheck::Min(least, message) => {
                (length < *least).then(|| issue(Code::TooSmall, message, format!("Too small: expected string to have >={least} characters")))
            }
            TextCheck::Max(most, message) => {
                (length > *most).then(|| issue(Code::TooBig, message, format!("Too big: expected string to have <={most} characters")))
            }
            TextCheck::Pattern(pattern, message) => (!Regex::new(pattern).is_ok_and(|re| re.is_match(text)))
                .then(|| issue(Code::InvalidFormat, message, format!("Invalid string: must match pattern /{pattern}/"))),
            TextCheck::Length(exact) if length < *exact => Some(Issue::check(Code::TooSmall, format!("Too small: expected string to have exactly {exact} characters"))),
            TextCheck::Length(exact) if length > *exact => Some(Issue::check(Code::TooBig, format!("Too big: expected string to have exactly {exact} characters"))),
            TextCheck::Length(_) => None,
            TextCheck::StartsWith(prefix, message) => (!text.starts_with(prefix))
                .then(|| issue(Code::InvalidFormat, message, format!("Invalid string: must start with \"{prefix}\""))),
            TextCheck::Url => reqwest::Url::parse(js_trim(text)).is_err().then(|| Issue::check(Code::InvalidFormat, "Invalid URL")),
            TextCheck::Holds(holds, message) => (!holds(text)).then(|| Issue::check(Code::Custom, *message)),
            TextCheck::Judge(judge) => judge(text).map(|message| Issue::check(Code::Custom, message)),
        }
    }
}

enum NumberCheck {
    Int,
    Gt(f64),
    Gte(f64),
    Lte(f64),
}

impl NumberCheck {
    fn test(&self, x: f64) -> Option<Issue> {
        match self {
            NumberCheck::Int => (x.fract() != 0.0).then(|| Issue {
                expected: Some("int"),
                ..Issue::new(Code::InvalidType, "Invalid input: expected int, received number")
            }),
            NumberCheck::Gt(least) => (x <= *least).then(|| Issue::check(Code::TooSmall, format!("Too small: expected number to be >{}", js_number(*least)))),
            NumberCheck::Gte(least) => (x < *least).then(|| Issue::check(Code::TooSmall, format!("Too small: expected number to be >={}", js_number(*least)))),
            NumberCheck::Lte(most) => (x > *most).then(|| Issue::check(Code::TooBig, format!("Too big: expected number to be <={}", js_number(*most)))),
        }
    }
}

enum S {
    Text(Vec<TextCheck>),
    Number(Vec<NumberCheck>),
    Boolean,
    Undefined,
    Unknown,
    Ref(&'static S),
    Refine(Box<S>, fn(&Value) -> Vec<Issue>),
    Check(fn(Option<&Value>) -> Vec<Issue>),
    OneOf(&'static [&'static str]),
    Literal(&'static str),
    Array(Box<S>, Option<(usize, Option<&'static str>)>),
    Record(Box<S>),
    Object(Vec<(&'static str, S)>, bool),
    Union(Vec<S>),
    Tagged(&'static str, Vec<(&'static str, S)>),
    Optional(Box<S>),
    OrUnset(Box<S>),
    Holds(Box<S>, fn(&Value) -> bool, &'static str),
    Map(Box<S>, fn(Value) -> Value),
    Before(fn(&Value) -> Value, Box<S>),
    Tips,
    WithoutProtoKeys(Box<S>),
    Special,
}

fn text() -> S {
    S::Text(Vec::new())
}

fn number() -> S {
    S::Number(Vec::new())
}

fn boolean() -> S {
    S::Boolean
}

fn literal(value: &'static str) -> S {
    S::Literal(value)
}

fn one_of(values: &'static [&'static str]) -> S {
    S::OneOf(values)
}

fn array(item: S) -> S {
    S::Array(Box::new(item), None)
}

fn record(value: S) -> S {
    S::Record(Box::new(value))
}

fn object(fields: Vec<(&'static str, S)>) -> S {
    S::Object(fields, false)
}

fn loose(fields: Vec<(&'static str, S)>) -> S {
    S::Object(fields, true)
}

fn union(options: Vec<S>) -> S {
    S::Union(options)
}

impl S {
    fn optional(self) -> S {
        S::Optional(Box::new(self))
    }

    fn or_unset(self) -> S {
        S::OrUnset(Box::new(self))
    }

    fn holds(self, holds: fn(&Value) -> bool, message: &'static str) -> S {
        S::Holds(Box::new(self), holds, message)
    }

    fn map(self, map: fn(Value) -> Value) -> S {
        S::Map(Box::new(self), map)
    }

    fn text_check(self, check: TextCheck) -> S {
        match self {
            S::Text(mut checks) => {
                checks.push(check);
                S::Text(checks)
            }
            _ => unreachable!("a string check on a schema that is not a string"),
        }
    }

    fn min(self, least: usize, message: Option<&'static str>) -> S {
        self.text_check(TextCheck::Min(least, message))
    }

    fn max(self, most: usize, message: Option<&'static str>) -> S {
        self.text_check(TextCheck::Max(most, message))
    }

    fn pattern(self, pattern: &'static str, message: Option<&'static str>) -> S {
        self.text_check(TextCheck::Pattern(pattern, message))
    }

    fn starts_with(self, prefix: &'static str, message: Option<&'static str>) -> S {
        self.text_check(TextCheck::StartsWith(prefix, message))
    }

    fn length(self, exact: usize) -> S {
        self.text_check(TextCheck::Length(exact))
    }

    fn url(self) -> S {
        self.text_check(TextCheck::Url)
    }

    fn text_holds(self, holds: fn(&str) -> bool, message: &'static str) -> S {
        self.text_check(TextCheck::Holds(holds, message))
    }

    fn text_judge(self, judge: fn(&str) -> Option<String>) -> S {
        self.text_check(TextCheck::Judge(judge))
    }

    fn number_check(self, check: NumberCheck) -> S {
        match self {
            S::Number(mut checks) => {
                checks.push(check);
                S::Number(checks)
            }
            _ => unreachable!("a number check on a schema that is not a number"),
        }
    }

    fn int(self) -> S {
        self.number_check(NumberCheck::Int)
    }

    fn gt(self, least: f64) -> S {
        self.number_check(NumberCheck::Gt(least))
    }

    fn gte(self, least: f64) -> S {
        self.number_check(NumberCheck::Gte(least))
    }

    fn lte(self, most: f64) -> S {
        self.number_check(NumberCheck::Lte(most))
    }

    fn min_items(self, least: usize, message: Option<&'static str>) -> S {
        match self {
            S::Array(item, _) => S::Array(item, Some((least, message))),
            _ => unreachable!("a length check on a schema that is not an array"),
        }
    }

    fn run(&self, input: Option<&Value>) -> Parsed {
        match self {
            S::Text(checks) => {
                let Some(Value::String(text)) = input else { return Parsed::fail(invalid_type("string", input)) };
                Parsed { value: Some(Value::String(text.clone())), issues: checks.iter().filter_map(|check| check.test(text)).collect() }
            }
            S::Number(checks) => {
                let Some(Value::Number(number)) = input else { return Parsed::fail(invalid_type("number", input)) };
                let x = number.as_f64().unwrap_or_default();
                let mut issues: Vec<Issue> = Vec::new();
                for check in checks {
                    if issues.iter().any(|issue| !issue.continues) {
                        break;
                    }
                    issues.extend(check.test(x));
                }
                Parsed { value: Some(Value::Number(number.clone())), issues }
            }
            S::Boolean => match input {
                Some(value @ Value::Bool(_)) => Parsed::ok(Some(value.clone())),
                _ => Parsed::fail(invalid_type("boolean", input)),
            },
            S::Undefined => match input {
                None => Parsed::ok(None),
                _ => Parsed::fail(invalid_type("undefined", input)),
            },
            S::Unknown | S::Special => Parsed::ok(input.cloned()),
            S::Ref(schema) => schema.run(input),
            S::Refine(inner, refine) => {
                let mut parsed = inner.run(input);
                if !parsed.aborted() {
                    if let Some(value) = &parsed.value {
                        let found = refine(value);
                        parsed.issues.extend(found);
                    }
                }
                parsed
            }
            S::Check(check) => Parsed { value: input.cloned(), issues: check(input) },
            S::OneOf(values) => match input.and_then(Value::as_str) {
                Some(text) if values.contains(&text) => Parsed::ok(input.cloned()),
                _ => Parsed::fail(invalid_value(values)),
            },
            S::Literal(expected) => match input.and_then(Value::as_str) {
                Some(text) if text == *expected => Parsed::ok(input.cloned()),
                _ => Parsed::fail(invalid_value(&[*expected])),
            },
            S::Array(item, least) => {
                let Some(Value::Array(items)) = input else { return Parsed::fail(invalid_type("array", input)) };
                let mut kept = Vec::new();
                let mut issues = Vec::new();
                for (index, entry) in items.iter().enumerate() {
                    let parsed = item.run(Some(entry));
                    issues.extend(parsed.issues.into_iter().map(|issue| issue.under(Seg::Index(index))));
                    kept.extend(parsed.value);
                }
                if let Some((least, message)) = least {
                    if !issues.iter().any(|issue: &Issue| !issue.continues) && items.len() < *least {
                        let message = message.map_or_else(|| format!("Too small: expected array to have >={least} items"), str::to_string);
                        issues.push(Issue::check(Code::TooSmall, message));
                    }
                }
                Parsed { value: Some(Value::Array(kept)), issues }
            }
            S::Record(item) => {
                let Some(Value::Object(entries)) = input else { return Parsed::fail(invalid_type("record", input)) };
                let mut kept = Map::new();
                let mut issues = Vec::new();
                for (key, entry) in entries {
                    let parsed = item.run(Some(entry));
                    issues.extend(parsed.issues.into_iter().map(|issue| issue.under(Seg::Key(key.clone()))));
                    if let Some(value) = parsed.value {
                        kept.insert(key.clone(), value);
                    }
                }
                Parsed { value: Some(Value::Object(kept)), issues }
            }
            S::Object(fields, passes_through) => {
                let Some(Value::Object(entries)) = input else { return Parsed::fail(invalid_type("object", input)) };
                let mut kept = Map::new();
                let mut issues = Vec::new();
                for (key, field) in fields {
                    let parsed = field.run(entries.get(*key));
                    issues.extend(parsed.issues.into_iter().map(|issue| issue.under(Seg::Key(key.to_string()))));
                    if let Some(value) = parsed.value {
                        kept.insert(key.to_string(), value);
                    }
                }
                if *passes_through {
                    for (key, value) in entries {
                        if !fields.iter().any(|(name, _)| name == key) {
                            kept.insert(key.clone(), value.clone());
                        }
                    }
                }
                Parsed { value: Some(Value::Object(kept)), issues }
            }
            S::Union(options) => {
                let results: Vec<Parsed> = options.iter().map(|option| option.run(input)).collect();
                if let Some(found) = results.iter().find(|result| result.valid()) {
                    return found.clone();
                }
                let live: Vec<&Parsed> = results.iter().filter(|result| !result.aborted()).collect();
                if let [only] = live.as_slice() {
                    return (*only).clone();
                }
                let mut issue = Issue::new(Code::InvalidUnion, "Invalid input");
                issue.errors = results.into_iter().map(|result| result.issues).collect();
                Parsed::fail(issue)
            }
            S::Tagged(key, options) => {
                let Some(Value::Object(entries)) = input else { return Parsed::fail(invalid_type("object", input)) };
                let tag = entries.get(*key).and_then(Value::as_str);
                match options.iter().find(|(name, _)| Some(*name) == tag) {
                    Some((_, option)) => option.run(input),
                    None => {
                        let expected = options.iter().map(|(name, _)| format!("'{name}'")).collect::<Vec<_>>().join(" | ");
                        let mut issue = Issue::new(Code::InvalidUnion, format!("Invalid discriminator value. Expected {expected}"));
                        issue.note = Some("No matching discriminator");
                        Parsed::fail(issue.under(Seg::Key(key.to_string())))
                    }
                }
            }
            S::Optional(inner) => match input {
                None => Parsed::ok(None),
                Some(_) => inner.run(input),
            },
            S::OrUnset(inner) => {
                let parsed = inner.run(input);
                if parsed.valid() { parsed } else { Parsed::ok(None) }
            }
            S::Holds(inner, holds, message) => {
                let mut parsed = inner.run(input);
                if !parsed.aborted() && parsed.value.as_ref().is_some_and(|value| !holds(value)) {
                    parsed.issues.push(Issue::check(Code::Custom, *message));
                }
                parsed
            }
            S::Map(inner, map) => {
                let mut parsed = inner.run(input);
                if parsed.valid() {
                    parsed.value = parsed.value.map(map);
                } else {
                    parsed.issues.iter_mut().for_each(|issue| issue.continues = false);
                }
                parsed
            }
            S::Before(prepare, inner) => match input {
                Some(value) => inner.run(Some(&prepare(value))),
                None => inner.run(None),
            },
            S::Tips => Parsed::ok(Some(Value::Array(match input {
                Some(Value::Array(items)) => items.iter().filter(|item| item.is_string() || item.is_object()).cloned().collect(),
                _ => Vec::new(),
            }))),
            S::WithoutProtoKeys(inner) => match input {
                Some(Value::Object(entries)) => {
                    let kept: Map<String, Value> =
                        entries.iter().filter(|(key, _)| !PROTO_KEYS.contains(&key.as_str())).map(|(key, value)| (key.clone(), value.clone())).collect();
                    inner.run(Some(&Value::Object(kept)))
                }
                _ => inner.run(input),
            },
        }
    }
}

const PROTO_KEYS: [&str; 12] = [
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

fn first_cause(issues: &[Issue]) -> Option<String> {
    for issue in issues {
        let prefix = if issue.path.is_empty() { String::new() } else { format!("{}: ", issue.dotted()) };
        if issue.code == Code::InvalidUnion {
            for option in &issue.errors {
                if let Some(cause) = first_cause(option) {
                    return Some(format!("{prefix}{cause}"));
                }
            }
            if let Some(note) = issue.note {
                return Some(format!("{prefix}{note}"));
            }
        }
        if !issue.message.is_empty() {
            return Some(format!("{prefix}{}", issue.message));
        }
    }
    None
}

fn failed_validation(issue: &Issue, skip: usize) -> String {
    let reason = if issue.code == Code::Custom && !issue.message.is_empty() {
        issue.message.clone()
    } else if let Some(expected) = issue.expected {
        format!("expected {expected}")
    } else if !issue.values.is_empty() {
        format!("expected {}", issue.values.iter().map(|value| format!("\"{value}\"")).collect::<Vec<_>>().join(" or "))
    } else {
        "failed validation".into()
    };
    let rest = &issue.path[skip.min(issue.path.len())..];
    if rest.is_empty() {
        reason
    } else if rest.iter().all(|seg| matches!(seg, Seg::Index(_))) {
        format!("{}: {reason}", rest.iter().map(Seg::to_string).collect::<Vec<_>>().join("."))
    } else {
        format!("nested value: {reason}")
    }
}

fn ignored_message(issue: &Issue) -> String {
    match issue.code {
        Code::Custom if !issue.message.is_empty() => issue.message.clone(),
        _ => "Failed schema validation".into(),
    }
}

fn js_number(x: f64) -> String {
    if x == 0.0 {
        return "0".into();
    }
    if x.fract() == 0.0 && x.abs() < 1e21 {
        return format!("{x:.0}");
    }
    if x.abs() >= 1e21 || x.abs() < 1e-6 {
        let text = format!("{x:e}");
        return match text.split_once('e') {
            Some((mantissa, exponent)) if !exponent.starts_with('-') => format!("{mantissa}e+{exponent}"),
            _ => text,
        };
    }
    format!("{x}")
}

fn js_text(value: Option<&Value>) -> String {
    match value {
        None => "undefined".into(),
        Some(Value::Null) => "null".into(),
        Some(Value::Bool(flag)) => flag.to_string(),
        Some(Value::Number(number)) => js_number(number.as_f64().unwrap_or_default()),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(items)) => {
            items.iter().map(|item| if item.is_null() { String::new() } else { js_text(Some(item)) }).collect::<Vec<_>>().join(",")
        }
        Some(Value::Object(_)) => "[object Object]".into(),
    }
}

fn js_type(value: Option<&Value>) -> &'static str {
    match value {
        Some(Value::Object(_)) => "object",
        other => received(other),
    }
}

fn shown(value: &Value) -> String {
    match value {
        Value::String(text) => format!("\"{text}\""),
        other => js_text(Some(other)),
    }
}

fn quotable(key: &str) -> &str {
    let plain = (1..=40).contains(&key.chars().count()) && key.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '$' | '.' | '-'));
    if plain { key } else { "<key>" }
}

use crate::util::plural;

const EFFORT_LEVELS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

fn model_picker_row() -> S {
    object(vec![
        ("model", text()),
        ("label", text().optional()),
        ("description", text().optional()),
        ("behavesAs", text().optional()),
    ])
}

fn pricing_multiplier() -> S {
    number().gt(0.0).lte(10.0).optional()
}

fn pricing_row() -> S {
    let rate = || number().gte(0.0).lte(1e4);
    let long_prompt = object(vec![
        ("input", rate()),
        ("output", rate()),
        ("cacheRead", rate()),
        ("abovePromptTokens", number().int().gt(0.0)),
        ("cacheWrite5m", rate()),
        ("cacheWrite1h", rate()),
    ]);
    object(vec![
        ("input", rate()),
        ("output", rate()),
        ("cacheRead", rate()),
        ("cacheWrite5m", rate().optional()),
        ("cacheWrite1h", rate().optional()),
        ("cacheWrite", rate().optional()),
        ("longPrompt", long_prompt.optional()),
    ])
    .holds(
        |row| {
            let legacy = row.get("cacheWrite").is_some();
            (legacy || row.get("cacheWrite5m").is_some()) && (legacy || row.get("cacheWrite1h").is_some())
        },
        "set cacheWrite5m and cacheWrite1h, or cacheWrite as the price for whichever of them is not set",
    )
}

fn footer_link() -> S {
    union(vec![
        loose(vec![("type", literal("regex")), ("pattern", text()), ("url", text()), ("label", text().optional())]),
        loose(vec![("type", text())]),
    ])
}

fn compact_window() -> S {
    number().int().gte(1e5).lte(1e6).optional().or_unset()
}

static FIELDS: LazyLock<Vec<(&'static str, S)>> = LazyLock::new(|| {
    vec![
        ("$schema", text().optional()),
        ("apiKeyHelper", text().optional()),
        ("customHeadersHelper", text().optional()),
        ("proxyAuthHelper", text().optional()),
        ("awsCredentialExport", text().optional()),
        ("awsAuthRefresh", text().optional()),
        ("gcpAuthRefresh", text().optional()),
        ("processWrapper", text().optional()),
        ("policyHelper", S::Special),
        ("policyHelpers", S::Special),
        ("xaaIdp", object(vec![("issuer", text().url()), ("clientId", text()), ("callbackPort", number().int().gt(0.0).optional())]).optional()),
        ("fileSuggestion", object(vec![("type", literal("command")), ("command", text())]).optional()),
        ("respectGitignore", boolean().optional()),
        ("breakReminder", object(vec![("enabled", boolean().optional()), ("intervalMinutes", number().int().gt(0.0).optional()), ("breakThresholdMinutes", number().int().gt(0.0).optional()), ("message", text().optional())]).optional()),
        ("quietHours", object(vec![("enabled", boolean().optional()), ("start", text().pattern("^([01]?[0-9]|2[0-3]):[0-5][0-9]$", Some("Expected 24-hour local time \"HH:MM\" (e.g. \"22:00\")")).optional()), ("end", text().pattern("^([01]?[0-9]|2[0-3]):[0-5][0-9]$", Some("Expected 24-hour local time \"HH:MM\" (e.g. \"07:00\")")).optional())]).optional()),
        ("cleanupPeriodDays", number().int().gt(0.0).optional()),
        ("desktopSessionCleanupPeriodDays", number().int().gte(0.0).optional()),
        ("syncClaudeAiSkills", boolean().optional()),
        ("syncClaudeAiPlugins", boolean().optional()),
        ("skillListingMaxDescChars", number().int().gt(0.0).optional()),
        ("skillListingBudgetFraction", number().gt(0.0).lte(1.0).optional()),
        ("wslInheritsWindowsSettings", boolean().optional()),
        ("env", S::Special),
        ("attribution", loose(vec![("commit", text().optional()), ("pr", text().optional()), ("sessionUrl", boolean().optional())]).optional()),
        ("attributionProject", text().optional()),
        ("attributionProjectPolicy", object(vec![("default", text().optional())]).optional()),
        ("includeCoAuthoredBy", boolean().optional()),
        ("includeGitInstructions", boolean().optional()),
        ("permissions", permissions().optional()),
        ("additionalDirectoryConfigRoots", record(text().or_unset()).optional().or_unset()),
        ("model", text().optional()),
        ("fallbackModel", array(text()).optional()),
        ("availableModels", array(text()).optional()),
        ("enforceAvailableModels", boolean().optional()),
        ("availableModelsMatch", one_of(&["prefix", "exact"]).optional()),
        ("deniedModels", array(text()).optional()),
        ("modelOverrides", record(text()).optional()),
        ("modelPicker", object(vec![("options", array(model_picker_row())), ("replaceBuiltInOptions", boolean().optional())]).optional()),
        ("modelPricing", object(vec![("multiplier", pricing_multiplier()), ("overrides", record(pricing_row()).optional())]).optional()),
        ("modelCatalogUrl", text().optional()),
        ("modelCatalogPublicKey", text().optional()),
        ("enableAllProjectMcpServers", boolean().optional()),
        ("enabledMcpjsonServers", array(text()).optional()),
        ("disabledMcpjsonServers", array(text()).optional()),
        ("disableClaudeAiConnectors", boolean().optional()),
        ("skillOverrides", record(one_of(&["on", "name-only", "user-invocable-only", "off"])).optional()),
        ("disableBundledSkills", boolean().optional()),
        ("disableDirectMcpSkills", boolean().optional()),
        ("disableMcpEvents", boolean().optional()),
        ("managedMcpServers", S::Special),
        ("allowedMcpServers", S::Special),
        ("deniedMcpServers", S::Special),
        ("hooks", S::Special),
        ("worktree", object(vec![("symlinkDirectories", array(text()).optional()), ("sparsePaths", array(text()).optional()), ("baseRef", one_of(&["fresh", "head"]).optional()), ("bgIsolation", one_of(&["worktree", "none"]).optional().or_unset()), ("location", text().optional().or_unset())]).optional()),
        ("disableAllHooks", boolean().optional()),
        ("disableReplyCheck", boolean().optional()),
        ("disableAgentView", boolean().optional()),
        ("disableRemoteControl", boolean().optional()),
        ("mikmikRelayUrl", text().optional()),
        ("mikmikRelayToken", text().optional()),
        ("disableWorkflows", boolean().optional()),
        ("disableArtifact", boolean().optional()),
        ("enableArtifact", boolean().optional()),
        ("enableWorkflows", boolean().optional()),
        ("workflowSizeGuideline", one_of(&["unrestricted", "small", "medium", "large"]).optional()),
        ("workflowKeywordTriggerEnabled", boolean().optional()),
        ("disableSkillShellExecution", boolean().optional()),
        ("disableWindowsBashCommandSplit", boolean().optional()),
        ("defaultShell", one_of(&["bash", "powershell"]).optional()),
        ("bashEditDiffEnabled", boolean().optional()),
        ("bashOutputMaxChars", number().int().gt(0.0).optional().or_unset()),
        ("taskOutputMaxChars", number().int().gt(0.0).optional().or_unset()),
        ("respondToBashCommands", boolean().optional()),
        ("allowManagedHooksOnly", boolean().optional()),
        ("allowedHttpHookUrls", array(text()).optional()),
        ("httpHookAllowedEnvVars", array(text()).optional()),
        ("allowManagedPermissionRulesOnly", boolean().optional()),
        ("allowManagedMcpServersOnly", boolean().optional()),
        ("disableLocalMcpServers", boolean().optional()),
        ("desktopMcpServersListScope", text().optional().or_unset()),
        ("allowAllClaudeAiMcps", boolean().optional()),
        ("allowClaudeInChromeWithManagedMcp", boolean().optional()),
        ("strictPluginOnlyCustomization", S::Special),
        ("statusLine", object(vec![("type", literal("command")), ("command", text()), ("padding", number().optional()), ("refreshInterval", number().gte(1.0).optional().or_unset()), ("hideVimModeIndicator", boolean().optional())]).optional()),
        ("prUrlTemplate", text().optional()),
        ("footerLinksRegexes", array(footer_link().or_unset()).optional().or_unset()),
        ("subagentStatusLine", object(vec![("type", literal("command")), ("command", text())]).optional().or_unset()),
        ("enabledPlugins", S::Special),
        ("prependPlugins", array(text()).optional().or_unset()),
        ("appendPlugins", array(text()).optional().or_unset()),
        ("extraKnownMarketplaces", S::Special),
        ("additionalMarketplaces", S::Special),
        ("strictKnownMarketplaces", S::Special),
        ("allowedMarketplaces", S::Special),
        ("blockedMarketplaces", S::Special),
        ("disableCommandPluginSources", boolean().optional()),
        ("disableSideloadFlags", boolean().optional()),
        ("pluginSuggestionMarketplaces", array(text()).optional()),
        ("forceLoginMethod", one_of(&["claudeai", "console", "gateway"]).optional().or_unset()),
        ("forceLoginGatewayUrl", text().min(1, None).optional().or_unset()),
        ("gatewayInternalNetworks", S::Special),
        ("parentSettingsBehavior", one_of(&["first-wins", "merge"]).optional()),
        ("managedSourcesBehavior", one_of(&["first-wins", "merge"]).optional()),
        ("forceLoginOrgUUID", union(vec![text(), array(text())]).optional()),
        ("enforceAnthropicSignIn", boolean().optional()),
        ("allowNestedModelAccessUnderForceLogin", boolean().optional()),
        ("allowedProviders", S::Special),
        ("allowedAdminConsoleOrgUUIDs", union(vec![text(), array(text())]).optional()),
        ("forceRemoteSettingsRefresh", boolean().optional()),
        ("otelHeadersHelper", text().optional()),
        ("outputStyle", text().optional()),
        ("viewMode", one_of(&["default", "verbose", "focus"]).optional().or_unset()),
        ("language", text().optional()),
        ("skipWebFetchPreflight", boolean().optional()),
        ("sandbox", sandbox().optional()),
        ("feedbackSurveyRate", number().gte(0.0).lte(1.0).optional()),
        ("feedbackDrafts", one_of(&["notify", "quiet", "off"]).optional()),
        ("spinnerTipsEnabled", boolean().optional()),
        ("clawdFileProgressEnabled", boolean().optional()),
        ("keepAwakeWhileWorking", boolean().optional()),
        ("spinnerVerbs", object(vec![("mode", one_of(&["append", "replace"])), ("verbs", array(text()))]).optional()),
        ("spinnerTipsOverride", loose(vec![("excludeDefault", boolean().optional().or_unset()), ("tips", S::Tips.optional()), ("tipsFile", text().optional().or_unset()), ("label", text().optional().or_unset())]).optional().or_unset()),
        ("syntaxHighlightingDisabled", boolean().optional()),
        ("maxProseWidth", number().int().gte(40.0).optional().or_unset()),
        ("spellcheck", loose(vec![("enabled", boolean().optional().or_unset()), ("checker", text().optional().or_unset()), ("language", text().optional().or_unset()), ("color", text().optional().or_unset())]).optional().or_unset()),
        ("terminalTitleFromRename", boolean().optional()),
        ("promptCacheTtl", one_of(&["5m", "1h"]).optional().or_unset()),
        ("subagentPromptCacheTtl", one_of(&["5m", "1h"]).optional().or_unset()),
        ("alwaysThinkingEnabled", boolean().optional()),
        ("effortLevel", one_of(&["low", "medium", "high", "xhigh"]).optional().or_unset()),
        ("lockedEffortLevel", one_of(EFFORT_LEVELS).optional().or_unset()),
        ("maxEffortLevel", one_of(&["low", "medium", "high", "xhigh", "max"]).optional().or_unset()),
        ("modelSettings", S::WithoutProtoKeys(Box::new(record(loose(vec![("effortLevel", one_of(&["low", "medium", "high", "xhigh"]).optional().or_unset()), ("maxEffortLevel", one_of(EFFORT_LEVELS).optional().or_unset()), ("autoCompactWindow", union(vec![literal("auto"), compact_window()]))]).optional().or_unset()))).optional().or_unset()),
        ("ultracode", boolean().optional().or_unset()),
        ("autoCompactWindow", compact_window()),
        ("advisorModel", text().optional()),
        ("fastMode", boolean().optional()),
        ("fastModePerSessionOptIn", boolean().optional()),
        ("promptSuggestionEnabled", boolean().optional()),
        ("emojiCompletionEnabled", boolean().optional()),
        ("awaySummaryEnabled", boolean().optional()),
        ("responseComparisonEnabled", boolean().optional()),
        ("showClearContextOnPlanAccept", boolean().optional()),
        ("askUserQuestionTimeout", one_of(&["60s", "5m", "10m", "never"]).optional().or_unset()),
        ("dialogExpiry", one_of(&["60s", "5m", "10m", "never"]).optional().or_unset()),
        ("agent", text().optional()),
        ("modelProposedGoals", one_of(&["auto", "alwaysAsk", "disabled"]).optional().or_unset()),
        ("companyAnnouncements", array(text()).optional()),
        ("pluginConfigs", record(union(vec![object(vec![("mcpServers", record(record(union(vec![text(), number(), boolean(), array(text())]))).optional()), ("options", record(union(vec![text(), number(), boolean(), array(text())])).optional())]), S::Undefined])).optional()),
        ("remote", object(vec![("defaultEnvironmentId", text().optional())]).optional()),
        ("autoUpdatesChannel", one_of(&["latest", "stable", "rc"]).optional()),
        ("minimumVersion", text().optional()),
        ("requiredMinimumVersion", text().optional()),
        ("requiredMaximumVersion", text().optional()),
        ("downloadsMirrorUrl", text().optional()),
        ("plansDirectory", text().optional()),
        ("tui", one_of(&["default", "fullscreen"]).optional()),
        ("voice", object(vec![("enabled", boolean().optional()), ("mode", one_of(&["hold", "tap"]).optional()), ("autoSubmit", boolean().optional())]).optional()),
        ("channelsEnabled", boolean().optional()),
        ("allowedChannelPlugins", S::Special),
        ("prefersReducedMotion", boolean().optional()),
        ("timeFormat", union(vec![one_of(&["auto", "12-hour", "24-hour", "24-hour-utc"]), text()]).optional()),
        ("timeZone", text().optional()),
        ("doneMeansMerged", boolean().optional()),
        ("totalTokensReminder", one_of(&["off", "infinite", "fixed", "countdown", "padded-countdown"]).optional()),
        ("totalTokensReminderBudget", number().int().gt(0.0).optional()),
        ("totalTokensReminderAfterUserTurn", boolean().optional()),
        ("autoMemoryEnabled", boolean().optional()),
        ("autoMemoryDirectory", text().optional()),
        ("autoDreamEnabled", boolean().optional()),
        ("showThinkingSummaries", boolean().optional()),
        ("skipDangerousModePermissionPrompt", boolean().optional()),
        ("skipWorkflowUsageWarning", boolean().optional()),
        ("disableAutoMode", one_of(&["disable"]).optional()),
        ("remoteTools", object(vec![("allowUnattendedServing", boolean().optional()), ("allowWithoutSandbox", boolean().optional())]).optional()),
        ("sshConfigs", array(object(vec![("id", text()), ("name", text()), ("sshHost", text()), ("sshPort", number().int().optional()), ("sshIdentityFile", text().optional()), ("startDirectory", text().optional())])).optional()),
        ("sshHostCommands", S::Unknown.optional()),
        ("claudeMd", text().optional()),
        ("claudeMdExcludes", array(text()).optional()),
        ("pluginTrustMessage", text().optional()),
        ("theme", union(vec![one_of(&["auto", "dark", "light", "light-daltonized", "dark-daltonized", "light-ansi", "dark-ansi"]), text().starts_with("custom:", None)]).optional().or_unset()),
        ("editorMode", one_of(&["normal", "vim"]).optional().or_unset()),
        ("keybindingFlavor", one_of(&["classic", "readline"]).optional().or_unset()),
        ("vimInsertModeRemaps", record(S::Unknown).optional().or_unset()),
        ("verbose", boolean().optional()),
        ("preferredNotifChannel", one_of(&["auto", "iterm2", "terminal_bell", "iterm2_with_bell", "kitty", "ghostty", "notifications_disabled"]).optional().or_unset()),
        ("autoCompactEnabled", boolean().optional()),
        ("precomputeCompactionEnabled", boolean().optional()),
        ("precomputeArmTokens", number().int().gt(0.0).optional().or_unset()),
        ("autoCompactRaisedForLoad", boolean().optional().or_unset()),
        ("autoCompactOfferAnswer", object(vec![("model", text().min(1, None).max(200, None)), ("choice", one_of(&["accept", "keep", "undo"])), ("tokens", number().int().gt(0.0)), ("at", number().int().gt(0.0))]).optional().or_unset()),
        ("idleCompaction", boolean().optional()),
        ("switchModelsOnFlag", boolean().optional()),
        ("autoContinueAtUsageLimit", boolean().optional()),
        ("autoScrollEnabled", boolean().optional()),
        ("wheelScrollAccelerationEnabled", boolean().optional()),
        ("fileCheckpointingEnabled", boolean().optional()),
        ("showTurnDuration", boolean().optional()),
        ("showMessageTimestamps", boolean().optional()),
        ("terminalProgressBarEnabled", boolean().optional()),
        ("todoFeatureEnabled", boolean().optional()),
        ("teammateMode", one_of(&["auto", "tmux", "iterm2", "in-process"]).optional().or_unset()),
        ("remoteControlAtStartup", boolean().optional()),
        ("remoteControl", object(vec![("shareHostProfile", one_of(&["off", "basic", "full"]).optional().or_unset())]).optional()),
        ("isolatePeerMachines", boolean().optional()),
        ("daemonColdStart", one_of(&["transient", "ask"]).optional()),
        ("crossSessionInbound", one_of(&["accept", "hold", "refuse"]).optional().or_unset()),
        ("remoteMessageReceipts", one_of(&["on", "always", "off"]).optional().or_unset()),
        ("autoUploadSessions", boolean().optional()),
        ("inputNeededNotifEnabled", boolean().optional()),
        ("agentPushNotifEnabled", boolean().optional()),
        ("skipAutoPermissionPrompt", boolean().optional()),
        ("useAutoModeDuringPlan", boolean().optional()),
        ("autoMode", object(vec![("allow", array(text()).optional()), ("soft_deny", array(text()).optional()), ("hard_deny", array(text()).optional()), ("environment", array(text()).optional()), ("classifyAllShell", boolean().optional())]).optional()),
        ("disableDeepLinkRegistration", one_of(&["disable"]).optional()),
        ("voiceEnabled", boolean().optional()),
        ("defaultView", one_of(&["chat", "transcript"]).optional()),
        ("axScreenReader", boolean().optional()),
        ("pluginDigests", record(S::Unknown).optional().or_unset()),
    ]
});

fn field(key: &str) -> Option<&'static S> {
    FIELDS.iter().find(|(name, _)| *name == key).map(|(_, schema)| schema)
}

fn xaa_enabled() -> bool {
    crate::env_registry::env_bool("CLAUDE_CODE_ENABLE_XAA")
}

fn switch_restrictive(key: &str) -> Option<&'static Value> {
    if matches!(key, "strictPluginOnlyCustomization" | "disableAllHooks") || field(key).map_or(true, |schema| matches!(schema, S::OrUnset(_))) {
        return None;
    }
    RESTRICTIONS
        .iter()
        .find(|restriction| restriction.path.len() == 1 && restriction.path[0] == key)
        .and_then(|restriction| restriction.values.first())
        .filter(|value| value.is_boolean() || value.is_string())
}

fn restrictive_at(path: &str) -> Option<Value> {
    RESTRICTIONS
        .iter()
        .find(|restriction| restriction.path.len() > 1 && restriction.path.join(".") == path)
        .and_then(|restriction| restriction.values.first().cloned())
}

fn locks_under(path: &str) -> bool {
    let prefix = format!("{path}.");
    RESTRICTIONS.iter().any(|restriction| restriction.path.len() > 1 && restriction.path.join(".").starts_with(&prefix))
}

pub(super) fn null_removed(key: &str) -> bool {
    matches!(key, "strictKnownMarketplaces" | "blockedMarketplaces" | "strictPluginOnlyCustomization") || switch_restrictive(key).is_some()
}

const UNSYNTHESIZED: [&str; 2] = ["remoteTools", "remoteControl"];

fn object_shape(schema: &S) -> Option<(&[(&'static str, S)], bool)> {
    match schema {
        S::Optional(inner) | S::OrUnset(inner) => object_shape(inner),
        S::Object(fields, passes_through) => Some((fields.as_slice(), *passes_through)),
        _ => None,
    }
}

fn skeleton(path: &str, fields: &[(&'static str, S)]) -> Map<String, Value> {
    let mut out = Map::new();
    for (name, schema) in fields {
        let at = format!("{path}.{name}");
        if at == CREDENTIALS_PATH {
            out.insert(name.to_string(), credentials_skeleton());
        } else if let Some(value) = restrictive_at(&at) {
            out.insert(name.to_string(), value);
        } else if let Some((inner, _)) = object_shape(schema).filter(|_| locks_under(&at)) {
            out.insert(name.to_string(), Value::Object(skeleton(&at, inner)));
        }
    }
    out
}

fn attribution_strict(value: &Value) -> Option<Value> {
    match value {
        Value::Bool(true) => Some(json!({})),
        Value::Bool(false) => Some(json!({"commit": "", "pr": "", "sessionUrl": false})),
        _ => None,
    }
}

fn one_server_target(entry: &Value) -> bool {
    ["serverName", "serverCommand", "serverUrl"].iter().filter(|key| entry.get(**key).is_some()).count() == 1
}

const ONE_SERVER_TARGET: &str = "Entry must have exactly one of \"serverName\", \"serverCommand\", or \"serverUrl\"";

fn server_command() -> S {
    array(text()).min_items(1, Some("Server command must have at least one element (the command)")).optional()
}

static MCP_ALLOWED: LazyLock<S> = LazyLock::new(|| {
    object(vec![
        (
            "serverName",
            text().pattern("^[a-zA-Z0-9_-]+$", Some("Server name can only contain letters, numbers, hyphens, and underscores")).optional(),
        ),
        ("serverCommand", server_command()),
        ("serverUrl", text().optional()),
    ])
    .holds(one_server_target, ONE_SERVER_TARGET)
});

static MCP_DENIED: LazyLock<S> = LazyLock::new(|| {
    object(vec![
        (
            "serverName",
            text()
                .min(1, Some("Server name must be non-empty"))
                .text_holds(|name| !js_trim(name).is_empty(), "Server name must not be whitespace-only")
                .text_holds(
                    |name| name == js_trim(name),
                    "Server name has leading or trailing whitespace and will never match (names are compared verbatim)",
                )
                .optional(),
        ),
        ("serverCommand", server_command()),
        ("serverUrl", text().optional()),
    ])
    .holds(one_server_target, ONE_SERVER_TARGET)
});

static CONTROL_OR_BIDI: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\p{Cc}\x{200E}\x{200F}\x{202A}-\x{202E}\x{2066}-\x{2069}]").expect("valid regex"));

fn npm_package_name(name: &str) -> bool {
    static PLAIN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9._-]*$").expect("valid regex"));
    static SCOPED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^@[a-z0-9][a-z0-9._-]*/[a-z0-9][a-z0-9._-]*$").expect("valid regex"));
    !name.contains("..") && !name.contains("//") && (SCOPED.is_match(name) || PLAIN.is_match(name))
}

fn plugin_id(id: &str) -> bool {
    static ID: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][-A-Za-z0-9._]*@[A-Za-z0-9][-A-Za-z0-9._]*$").expect("valid regex"));
    ID.is_match(id) || id.strip_suffix("@npm").is_some_and(npm_package_name)
}

fn http_url(text: &str) -> bool {
    static LEAD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^https?://[^/\\]").expect("valid regex"));
    LEAD.is_match(text) && reqwest::Url::parse(text).is_ok_and(|url| matches!(url.scheme(), "http" | "https"))
}

fn headers_helper() -> S {
    text().max(500, Some("headersHelper must not be longer than the install consent UI can display")).text_holds(
        |command| command.chars().all(|c| (' '..='~').contains(&c)) && !command.contains("    "),
        "headersHelper must be printable ASCII (letters, digits, punctuation, single spaces) with no runs of 4 or more spaces",
    )
}

fn reserved_marketplace(name: &str) -> Option<String> {
    let lower = name.to_lowercase();
    let owner = match lower.as_str() {
        "inline" => "--plugin-dir session plugins",
        "builtin" => "built-in plugins",
        "skills-dir" => "plugins auto-loaded from .claude/skills/",
        "synced" => "plugins synced from your claude.ai account",
        "claude-plugin-test" => "plugins loaded by mikmik plugin test",
        _ => return None,
    };
    Some(format!("Marketplace name \"{lower}\" is reserved for {owner}"))
}

fn marketplace_name() -> S {
    text()
        .min(1, Some("Marketplace must have a name"))
        .text_holds(|name| !name.contains(' '), "Marketplace name cannot contain spaces. Use kebab-case (e.g., \"my-marketplace\")")
        .text_holds(|name| !CONTROL_OR_BIDI.is_match(name), "Marketplace name cannot contain control or bidirectional-formatting characters")
        .text_holds(
            |name| !name.contains('/') && !name.contains('\\') && !name.contains("..") && name != ".",
            "Marketplace name cannot contain path separators (/ or \\), \"..\" sequences, or be \".\"",
        )
        .text_judge(reserved_marketplace)
}

fn authored_marketplace_name() -> S {
    marketplace_name()
        .text_judge(|name| crate::plugin_market::impersonates(name).then(|| "Marketplace name impersonates an official Anthropic/Claude marketplace".to_string()))
        .text_holds(
            |name| !crate::plugin_market::RESERVED_MARKETPLACES.contains(&name.to_lowercase().as_str()),
            "Reserved marketplace names cannot be used with settings sources. validateOfficialNameSource only accepts github/git sources from anthropics/* for these names; a settings source would be rejected after loadAndCacheMarketplace has already written to disk with cleanupNeeded=false.",
        )
}

fn plugin_name() -> S {
    text()
        .min(1, Some("Plugin name cannot be empty"))
        .text_holds(|name| !name.contains(' '), "Plugin name cannot contain spaces. Use kebab-case (e.g., \"my-plugin\")")
        .text_holds(|name| !CONTROL_OR_BIDI.is_match(name), "Plugin name cannot contain control or bidirectional-formatting characters")
}

const PLUGIN_SOURCES: [&str; 7] = ["npm", "url", "github", "git-subdir", "archive", "command", "unsupported"];

fn foreign_plugin_source(plugin: &Value) -> bool {
    plugin.get("source").filter(|source| source.is_object()).and_then(|source| source.get("source")).and_then(Value::as_str).is_some_and(|kind| !PLUGIN_SOURCES.contains(&kind))
}

fn commit_sha() -> S {
    text().length(40).pattern("^[a-f0-9]{40}$", Some("Must be a full 40-character lowercase git commit SHA"))
}

static PLUGIN_SOURCE: LazyLock<S> = LazyLock::new(|| {
    let git_reference = || vec![("ref", text().optional()), ("sha", commit_sha().optional())];
    let mut url = vec![("source", literal("url")), ("url", text())];
    url.extend(git_reference());
    let mut github = vec![("source", literal("github")), ("repo", text())];
    github.extend(git_reference());
    let mut subdir = vec![("source", literal("git-subdir")), ("url", text()), ("path", text().min(1, None))];
    subdir.extend(git_reference());
    union(vec![
        S::Before(|path| if path.as_str() == Some(".") { json!("./") } else { path.clone() }, Box::new(text().starts_with("./", None))),
        object(vec![
            ("source", literal("npm")),
            (
                "package",
                union(vec![
                    text()
                        .text_holds(|name| !name.contains("..") && !name.contains("//"), "Package name cannot contain path traversal patterns")
                        .text_holds(npm_package_name, "Invalid npm package name format"),
                    text().text_holds(
                        |reference| {
                            static REMOTE: LazyLock<Regex> = LazyLock::new(|| {
                                Regex::new(r"(?i)^(?:file|https?|git(?:\+https?|\+ssh)?|ssh|github|gitlab|bitbucket):").expect("valid regex")
                            });
                            REMOTE.is_match(reference) || !reference.contains("..")
                        },
                        "Package reference cannot contain \"..\" path segments",
                    ),
                ]),
            ),
            ("version", text().optional()),
            ("registry", text().url().text_holds(http_url, "Registry must be an http(s) URL").optional()),
        ]),
        object(url),
        object(github),
        object(subdir),
        object(vec![
            ("source", literal("archive")),
            (
                "url",
                text().url().text_holds(
                    crate::plugin_validate::archive_url_allowed,
                    "Archive URLs must use https:// and must not point at a loopback, link-local, or cloud-metadata host",
                ),
            ),
            ("sha256", text().pattern("^[0-9a-fA-F]{64}$", Some("Must be a 64-character hex SHA-256 digest")).optional()),
        ]),
        object(vec![
            ("source", literal("command")),
            (
                "command",
                text()
                    .min(1, None)
                    .max(500, Some("command must not be longer than the install consent UI can display"))
                    .text_holds(
                        |command| command.chars().all(|c| (' '..='~').contains(&c)) && !command.contains("    "),
                        "command must be printable ASCII (letters, digits, punctuation, single spaces) with no runs of 4 or more spaces",
                    ),
            ),
            ("timeout", number().int().gt(0.0).lte(600.0).optional()),
            ("mode", one_of(&["copy", "link"]).optional()),
        ]),
        object(vec![("source", literal("unsupported")), ("error", text().optional())]),
    ])
});

fn settings_plugin() -> S {
    object(vec![
        ("name", plugin_name()),
        ("source", S::Ref(&PLUGIN_SOURCE)),
        ("description", text().optional()),
        ("version", text().optional()),
        ("strict", boolean().optional()),
        ("headers", record(text()).optional()),
        ("headersHelper", headers_helper().optional()),
    ])
    .holds(
        |plugin| !plugin.get("source").is_some_and(Value::is_string),
        "Plugins in a settings-sourced marketplace must use remote sources (github, git-subdir, npm, url, archive, command). Relative-path sources like \"./foo\" have no marketplace repository to resolve against.",
    )
    .holds(
        |plugin| plugin.get("source").is_some_and(Value::is_string) || plugin.pointer("/source/source").and_then(Value::as_str) != Some("unsupported"),
        "source.source: 'unsupported' is a parse-time placeholder and cannot be authored. Use a remote source (github, git-subdir, npm, url, archive, command).",
    )
}

fn marketplace_sources(directory_sentinel: bool, authored: bool) -> S {
    let git = |kind: &'static str, location: &'static str| {
        (
            kind,
            object(vec![
                ("source", literal(kind)),
                (location, text()),
                ("ref", text().optional()),
                ("path", text().optional()),
                ("sparsePaths", array(text()).optional()),
                ("skipLfs", boolean().optional()),
            ]),
        )
    };
    let single = |kind: &'static str, key: &'static str| (kind, object(vec![("source", literal(kind)), (key, text())]));
    let mut options = Vec::new();
    if directory_sentinel {
        options.push(("pluginDirectory", object(vec![("source", literal("pluginDirectory"))])));
    }
    options.extend([
        (
            "url",
            object(vec![
                ("source", literal("url")),
                ("url", text().url()),
                ("headers", record(text()).optional()),
                ("headersHelper", headers_helper().optional()),
            ]),
        ),
        git("github", "repo"),
        git("git", "url"),
        (
            "npm",
            object(vec![
                ("source", literal("npm")),
                (
                    "package",
                    union(vec![
                        text()
                            .text_holds(|name| !name.contains("..") && !name.contains("//"), "Package name cannot contain path traversal patterns")
                            .text_holds(npm_package_name, "Invalid npm package name format"),
                        text().pattern(r"^@[a-z0-9][a-z0-9._-]*/\*$", Some("Invalid npm package name format")),
                    ]),
                ),
                ("version", text().optional()),
                ("registry", text().url().text_holds(http_url, "Registry must be an http(s) URL").optional()),
            ]),
        ),
        single("file", "path"),
        single("directory", "path"),
        ("skills-dir", object(vec![("source", literal("skills-dir"))])),
        single("hostPattern", "hostPattern"),
        single("pathPattern", "pathPattern"),
        (
            "settings",
            object(vec![
                ("source", literal("settings")),
                ("name", if authored { authored_marketplace_name() } else { marketplace_name() }),
                ("plugins", array(settings_plugin())),
                (
                    "owner",
                    object(vec![("name", text().min(1, Some("Author name cannot be empty"))), ("email", text().optional()), ("url", text().optional())])
                        .optional(),
                ),
            ]),
        ),
    ]);
    S::Tagged("source", options)
}

static ALLOWED_SOURCE: LazyLock<S> = LazyLock::new(|| marketplace_sources(false, false));
static BLOCKED_SOURCE: LazyLock<S> = LazyLock::new(|| marketplace_sources(true, false));
static DECLARED_SOURCE: LazyLock<S> = LazyLock::new(|| marketplace_sources(false, true));

fn owner_wildcard(repo: &str) -> Option<&str> {
    let owner = repo.strip_suffix("/*")?;
    let plain = !owner.is_empty() && owner.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    (plain && !owner.starts_with('-') && owner != "." && owner != "..").then_some(owner)
}

fn decode_component(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let Some(byte) = text.get(index + 1..index + 3).and_then(|hex| u8::from_str_radix(hex, 16).ok()) else { return text.to_string() };
            out.push(byte);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| text.to_string())
}

fn github_host(host: &str) -> bool {
    let mut host = host.replace(['\t', '\n', '\r'], "").to_lowercase();
    while host.ends_with('.') {
        host.pop();
    }
    if host == "ssh.github.com" {
        return true;
    }
    let mut bare = host.as_str();
    while let Some(rest) = bare.strip_prefix("www.") {
        bare = rest;
    }
    bare == "github.com"
}

fn backslash_authority(url: &str) -> bool {
    let url: String = url.trim_start_matches(|c: char| c <= ' ').chars().filter(|c| !matches!(c, '\t' | '\n' | '\r')).collect();
    let Some(at) = url.find("://") else { return false };
    let scheme = url[..at].to_lowercase();
    let mut rest = &url[at + 3..];
    if matches!(scheme.as_str(), "http" | "https" | "ws" | "wss" | "ftp") {
        let lead = rest.len() - rest.trim_start_matches(['/', '\\']).len();
        if rest[..lead].contains('\\') {
            return true;
        }
        rest = &rest[lead..];
    }
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    rest[..end].contains('\\')
}

fn git_wildcard(url: &str) -> bool {
    if let Some(at) = url.find("://") {
        let rest = &url[at + 3..];
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = &rest[..end];
        if backslash_authority(url) || authority.contains('[') {
            return false;
        }
        let host = authority.rsplit('@').next().unwrap_or(authority);
        let host = host.split(':').next().unwrap_or(host);
        if !github_host(&decode_component(host)) {
            return false;
        }
        let path = rest[end..].split(['?', '#']).next().unwrap_or("");
        return host.contains('*') || decode_component(path).contains('*');
    }
    let Some(colon) = url.find(':') else { return false };
    if url[..colon].contains('/') {
        return false;
    }
    let host = url[..colon].rsplit('@').next().unwrap_or("");
    !host.is_empty() && github_host(host) && decode_component(&url[colon + 1..]).contains('*')
}

fn unenforceable(entry: &Value) -> Option<String> {
    let kind = entry.get("source").and_then(Value::as_str)?;
    let text = |key: &str| entry.get(key).and_then(Value::as_str);
    let pattern = match kind {
        "hostPattern" => text("hostPattern"),
        "pathPattern" => text("pathPattern"),
        _ => None,
    };
    if pattern.is_some_and(|pattern| crate::tools::ajv::plain_regex_error(pattern).is_some()) {
        return Some(format!("{kind}: regex does not compile; the entry cannot be enforced"));
    }
    if kind == "github" && text("repo").is_some_and(|repo| repo.contains('*') && owner_wildcard(repo).is_none()) {
        return Some("github: an owner wildcard must be exactly \"<owner>/*\"; the entry cannot be enforced".into());
    }
    if kind == "git" && text("url").is_some_and(git_wildcard) {
        return Some("git: wildcards are only supported in github-form entries, as \"<owner>/*\"; the entry cannot be enforced".into());
    }
    if matches!(kind, "github" | "git") && text("ref").is_some_and(|reference| reference.contains('*')) {
        return Some(format!("{kind}: ref contains \"*\", which git does not allow in ref names; the entry cannot be enforced"));
    }
    None
}

static CHANNEL_PLUGIN: LazyLock<S> = LazyLock::new(|| {
    S::Before(
        |value| match value.as_str().filter(|id| plugin_id(id)) {
            Some(id) => {
                let (plugin, marketplace) = id.split_once('@').unwrap_or((id, ""));
                json!({"marketplace": marketplace, "plugin": plugin})
            }
            None => value.clone(),
        },
        Box::new(object(vec![("marketplace", text()), ("plugin", text())])),
    )
});

fn channel_plugin_note(raw: &Value, entry: &Value) -> Option<String> {
    let id = raw.as_str()?;
    let field = |key: &str| entry.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
    Some(format!(
        "\"allowedChannelPlugins\" entry \"{id}\" was accepted; prefer the documented object form {{\"plugin\": \"{}\", \"marketplace\": \"{}\"}}.",
        field("plugin"),
        field("marketplace")
    ))
}

const PROVIDERS: [&str; 8] = ["anthropic", "customEndpoint", "bedrock", "vertex", "foundry", "anthropicAws", "mantle", "gateway"];

fn known_provider(value: &Value) -> bool {
    value.as_str().is_some_and(|name| {
        PROVIDERS.contains(&name)
            || (name.len() > 9
                && name.starts_with("anthropic")
                && name[9..].starts_with(|c: char| c.is_ascii_uppercase())
                && name.chars().all(|c| c.is_ascii_alphanumeric()))
    })
}

static PROVIDER: LazyLock<S> = LazyLock::new(|| {
    S::Unknown.holds(known_provider, "not a known provider name (anthropic, customEndpoint, bedrock, vertex, foundry, anthropicAws, mantle, gateway)")
});

const MANAGED_SERVERS_SHAPE: &str = "\"managedMcpServers\" must be an object keyed by server name (the .mcp.json mcpServers shape; Claude Desktop's array form of its same-named key is not accepted here: use the server name as the key and \"type\" instead of \"transport\"). No managed MCP servers are installed from it until it is fixed.";

const SERVER_NAME_RULE: &str = "server names may only contain letters, numbers, hyphens and underscores, and may not be constructor, prototype, __proto__, __defineGetter__, __defineSetter__, __lookupGetter__ or __lookupSetter__";

fn server_name(name: &str) -> bool {
    !name.is_empty()
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        && !matches!(
            name,
            "constructor" | "prototype" | "__proto__" | "__defineGetter__" | "__defineSetter__" | "__lookupGetter__" | "__lookupSetter__"
        )
}

fn https_url(text: &str) -> bool {
    reqwest::Url::parse(text).is_ok_and(|url| url.scheme() == "https" && url.host_str().is_some_and(|host| !host.is_empty()))
}

static INVISIBLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\p{Cc}\p{Cf}\x{2028}\x{2029}]").expect("valid regex"));

static VARIABLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)(?::-[^}]*)?\}").expect("valid regex"));

fn strings_in(value: &Value, prefix: &str, depth: usize, out: &mut Vec<(String, String, bool)>) {
    let visit = |key: String, child: &Value, out: &mut Vec<(String, String, bool)>| {
        let shown = INVISIBLE.replace_all(&key, |found: &regex::Captures| {
            found[0].chars().map(|c| format!("\\u{:04x}", c as u32)).collect::<String>()
        });
        let path = if prefix.is_empty() { shown.into_owned() } else { format!("{prefix}.{shown}") };
        out.push((path.clone(), key, true));
        strings_in(child, &path, depth + 1, out);
    };
    match value {
        Value::String(text) => out.push((prefix.to_string(), text.clone(), false)),
        _ if depth > 4 => {}
        Value::Object(entries) => entries.iter().for_each(|(key, child)| visit(key.clone(), child, out)),
        Value::Array(items) => items.iter().enumerate().for_each(|(index, child)| visit(index.to_string(), child, out)),
        _ => {}
    }
}

fn fold_request_timeout(server: Value) -> Value {
    let Value::Object(mut fields) = server else { return server };
    let wire = fields.remove("request_timeout_ms");
    if !fields.contains_key("timeout") {
        if let Some(wire) = wire.and_then(|wire| wire.as_f64()) {
            fields.insert("timeout".into(), json!(wire.min(300_000.0) as u64));
        }
    }
    Value::Object(fields)
}

fn url_server(kind: S) -> S {
    let positive_int = || number().int().gt(0.0);
    object(vec![
        ("type", kind),
        ("url", text()),
        ("headers", record(text()).optional()),
        ("headersHelper", text().optional()),
        (
            "oauth",
            object(vec![
                ("clientId", text().optional()),
                ("callbackPort", positive_int().optional()),
                ("authServerMetadataUrl", text().url().starts_with("https://", Some("authServerMetadataUrl must use https://")).optional()),
                ("scopes", text().min(1, None).optional()),
                ("xaa", boolean().optional()),
            ])
            .optional(),
        ),
        ("timeout", positive_int().optional()),
        ("request_timeout_ms", positive_int().optional().or_unset()),
        (
            "tools",
            array(object(vec![("name", text()), ("permission_policy", one_of(&["always_allow", "always_ask", "always_deny"]).optional())])).optional(),
        ),
        ("alwaysLoad", boolean().optional()),
        ("bareElicitationCapability", boolean().optional()),
        ("discoveryCache", boolean().optional()),
        ("role", literal("comms").optional().or_unset()),
        ("toolPermissions", record(one_of(&["allow", "ask", "blocked"])).optional()),
    ])
    .map(fold_request_timeout)
}

static MANAGED_SERVER: LazyLock<S> = LazyLock::new(|| {
    union(vec![url_server(one_of(&["http", "streamable-http"]).map(|_| json!("http"))), url_server(literal("sse"))])
});

fn managed_server(server: &Value) -> Result<Value, Issue> {
    let Value::Object(fields) = server else { return Err(invalid_type("record", Some(server))) };
    let mut issues = Vec::new();
    for key in ["command", "args", "env", "headersHelper"] {
        if fields.contains_key(key) {
            issues.push(Issue::at(key, format!("\"{key}\" is not allowed in managed settings: only http/sse URL servers can be delivered this way, and a managed settings document must not name a program to run")));
        }
    }
    if !fields.get("type").and_then(Value::as_str).is_some_and(|kind| matches!(kind, "http" | "streamable-http" | "sse")) {
        issues.push(Issue::at("type", "managed settings can only deliver \"http\" or \"sse\" servers"));
    }
    if fields.get("url").and_then(Value::as_str).is_some_and(|url| !https_url(url)) {
        issues.push(Issue::at("url", "managed settings servers must use a valid https:// url"));
    }
    let mut strings = Vec::new();
    strings_in(server, "", 0, &mut strings);
    for (path, text, is_key) in strings {
        if INVISIBLE.is_match(&text) {
            issues.push(Issue::at(&path, "contains control or invisible format characters (in a key or a value); a managed settings document must not be able to print escape sequences"));
        } else if !is_key && VARIABLE.is_match(&text) {
            issues.push(Issue::at(&path, "${VAR} references are not expanded in managed settings; use a literal value (a managed settings document must not read the user's environment)"));
        }
    }
    if let Some(first) = issues.into_iter().next() {
        return Err(first);
    }
    let parsed = MANAGED_SERVER.run(Some(server));
    match parsed.issues.into_iter().next() {
        None => Ok(parsed.value.unwrap_or(Value::Null)),
        Some(first) => Err(first),
    }
}

const ALIASES: [(&str, &str); 2] = [("additionalMarketplaces", "extraKnownMarketplaces"), ("allowedMarketplaces", "strictKnownMarketplaces")];

fn fold_aliases(doc: &mut Doc, file: &str, notices: &mut Vec<Notice>) {
    for (alias, canonical) in ALIASES {
        let Some(value) = doc.shift_remove(alias) else { continue };
        if value.is_null() {
            continue;
        }
        if doc.get(canonical).is_some_and(|value| !value.is_null()) {
            notices.push(Notice::warning(
                file,
                alias,
                format!("\"{alias}\" is an alias for \"{canonical}\" and this file sets both; the \"{alias}\" value was ignored. Use only \"{canonical}\"."),
            ));
        } else {
            doc.insert(canonical.to_string(), value);
        }
    }
}

fn repair_model_picker(doc: &mut Doc, file: &str, notices: &mut Vec<Notice>) {
    let Some(picker) = doc.get_mut("modelPicker") else { return };
    let Some(Value::Array(options)) = picker.get("options").cloned() else {
        let got = match picker.as_object() {
            Some(fields) => format!("options: {}", js_type(fields.get("options"))),
            None => js_type(Some(&*picker)).to_string(),
        };
        doc.remove("modelPicker");
        notices.push(Notice::warning(file, "modelPicker", format!("\"modelPicker\" must be an object with an \"options\" array of {{ model, label?, description?, behavesAs? }} rows; received {got}. This field was ignored.")));
        return;
    };
    let Some(fields) = picker.as_object_mut() else { return };
    if let Some(replace) = fields.get("replaceBuiltInOptions").filter(|value| !value.is_boolean()) {
        let got = js_type(Some(replace));
        fields.remove("replaceBuiltInOptions");
        notices.push(Notice::warning(file, "modelPicker.replaceBuiltInOptions", format!("\"replaceBuiltInOptions\" must be true or false; received {got}. This entry was ignored (the rows are added to the built-in lineup).")));
    }
    let row = model_picker_row();
    let mut kept = Vec::new();
    for (index, option) in options.iter().enumerate() {
        match row.run(Some(option)).issues.into_iter().next() {
            None => kept.push(option.clone()),
            Some(issue) => {
                let at = if issue.path.is_empty() { String::new() } else { format!("\"{}\" ", issue.dotted()) };
                let described = format!("modelPicker row {at}{}", issue.message);
                notices.push(Notice::warning(file, format!("modelPicker.options.{index}"), format!("{}. This row was ignored; the other rows still apply.", described.trim())));
            }
        }
    }
    if kept.len() != options.len() {
        fields.insert("options".into(), Value::Array(kept));
    }
}

fn repair_model_pricing(doc: &mut Doc, file: &str, notices: &mut Vec<Notice>) {
    let Some(pricing) = doc.get_mut("modelPricing") else { return };
    let Some(fields) = pricing.as_object_mut() else {
        let got = js_type(Some(&*pricing));
        doc.remove("modelPricing");
        notices.push(Notice::warning(file, "modelPricing", format!("\"modelPricing\" must be an object; received {got}. It was ignored.")));
        return;
    };
    if fields.get("multiplier").is_some_and(|multiplier| !pricing_multiplier().run(Some(multiplier)).valid()) {
        fields.remove("multiplier");
        notices.push(Notice::warning(file, "modelPricing.multiplier", "\"multiplier\" must be a number greater than 0 and at most 10. It was ignored.".into()));
    }
    let Some(overrides) = fields.get_mut("overrides") else { return };
    let Some(rows) = overrides.as_object_mut() else {
        let got = js_type(Some(&*overrides));
        fields.remove("overrides");
        notices.push(Notice::warning(file, "modelPricing.overrides", format!("\"overrides\" must be an object mapping model ID to rates; received {got}. It was ignored.")));
        return;
    };
    let row = pricing_row();
    let names: Vec<String> = rows.keys().cloned().collect();
    for name in names {
        let issue = row.run(rows.get(&name)).issues.into_iter().next();
        if issue.is_none() && name != "constructor" && name != "__proto__" {
            continue;
        }
        let reason = match issue {
            Some(issue) => format!("{}: {}", if issue.path.is_empty() { "row".to_string() } else { issue.dotted() }, issue.message),
            None => "not a model ID".into(),
        };
        notices.push(Notice::warning(file, format!("modelPricing.overrides.{}", quotable(&name)), format!("Invalid pricing row was ignored ({reason}).")));
        rows.remove(&name);
    }
}

fn received_value(value: &Value) -> String {
    match value {
        Value::String(text) => format!("\"{}\"", quotable(text).replace("<key>", "<value>")),
        other => js_type(Some(other)).to_string(),
    }
}

fn repair_cross_session(doc: &mut Doc, file: &str, notices: &mut Vec<Notice>) {
    let Some(value) = doc.get("crossSessionInbound") else { return };
    if value.as_str().is_some_and(|mode| matches!(mode, "accept" | "hold" | "refuse")) {
        return;
    }
    let got = received_value(value);
    doc.insert("crossSessionInbound".into(), json!("refuse"));
    notices.push(Notice::status(file, "crossSessionInbound", format!("\"crossSessionInbound\" must be one of \"accept\", \"hold\", \"refuse\"; received {got}. In managed settings an unrecognized value is treated as \"refuse\" (the most restrictive): cross-session messages to this session are turned away until an administrator fixes it.")));
}

fn repair_remote_control(doc: &mut Doc, file: &str, notices: &mut Vec<Notice>) {
    const PATH: &str = "remoteControl.shareHostProfile";
    const THEN: &str = "In managed settings this is treated as \"off\" (the most restrictive): Remote Control environments report nothing about this machine until an administrator fixes it.";
    let Some(value) = doc.get_mut("remoteControl") else { return };
    let say = |notices: &mut Vec<Notice>, what: String| notices.push(Notice::status(file, PATH, format!("{what}. {THEN}")));
    let Some(fields) = value.as_object_mut() else {
        let got = received_value(value);
        *value = json!({"shareHostProfile": "off"});
        say(notices, format!("\"remoteControl\" must be an object like {{ \"shareHostProfile\": \"off\" | \"basic\" | \"full\" }}; received {got}"));
        return;
    };
    let unknown: Vec<String> = fields.keys().filter(|key| *key != "shareHostProfile").map(|key| format!("\"{}\"", quotable(key))).collect();
    if !unknown.is_empty() {
        fields.insert("shareHostProfile".into(), json!("off"));
        say(notices, format!("\"remoteControl\" has an unrecognized key {} (its only key is \"shareHostProfile\")", unknown.join(", ")));
    }
    if let Some(profile) = fields.get("shareHostProfile").filter(|profile| !profile.as_str().is_some_and(|p| matches!(p, "off" | "basic" | "full"))) {
        let got = received_value(profile);
        fields.insert("shareHostProfile".into(), json!("off"));
        say(notices, format!("\"{PATH}\" must be one of \"off\", \"basic\", \"full\"; received {got}"));
    }
}

enum Read {
    Kept(Value),
    Substituted(Value),
    Trimmed(Value),
    Unreadable,
    Absent,
}

struct Sr<'a> {
    file: &'a str,
    notices: &'a mut Vec<Notice>,
    substituted: Vec<&'static str>,
    synthesized: Vec<&'static str>,
}

impl Sr<'_> {
    fn warn(&mut self, path: impl Into<String>, message: impl Into<String>) {
        self.notices.push(Notice::warning(self.file, path, message.into()));
    }

    fn status(&mut self, path: impl Into<String>, message: impl Into<String>) {
        self.notices.push(Notice::status(self.file, path, message.into()));
    }

    fn removal(&mut self, path: &str, name: &str) {
        self.status(path, format!("\"{name}\" was null, which is read as key removal; this source does not set it."));
    }

    fn field(&mut self, key: &'static str, schema: &S, value: Value) -> Option<Value> {
        match key {
            // Flag settings tolerate unknown levels. Administrators need to know
            // when their policy was ignored rather than silently losing a cap.
            "lockedEffortLevel" | "maxEffortLevel" => self.plain(key, &one_of(EFFORT_LEVELS), value),
            "forceLoginMethod" => self.plain(key, &one_of(&["claudeai", "console", "gateway"]), value),
            "prependPlugins" | "appendPlugins" => self.plugin_order(key, value),
            "wslInheritsWindowsSettings" => self.wsl(value),
            "strictKnownMarketplaces" | "blockedMarketplaces" => self.marketplaces(key, value),
            "allowedMcpServers" | "deniedMcpServers" => self.mcp_servers(key, value),
            "managedMcpServers" => self.managed_servers(value),
            "strictPluginOnlyCustomization" => self.surfaces(value),
            "enabledPlugins" => self.enabled_plugins(value),
            "availableModels" => self.available_models(value),
            "deniedModels" => self.denied_models(value),
            "allowedHttpHookUrls" => Some(self.allowlist(key, value, &text(), "no HTTP hooks may run", None, false)),
            "httpHookAllowedEnvVars" => Some(self.allowlist(key, value, &text(), "no environment variables may be interpolated into HTTP hook headers", None, false)),
            "allowedChannelPlugins" => Some(self.allowlist(key, value, &CHANNEL_PLUGIN, "no channel plugins admitted", Some(channel_plugin_note), false)),
            "allowedProviders" => Some(self.allowlist(key, value, &PROVIDER, "no API provider may be used, so MikMik will not start on this machine", None, true)),
            "gatewayInternalNetworks" => self.gateway_networks(value),
            "forceLoginOrgUUID" | "allowedAdminConsoleOrgUUIDs" => self.org_ids(key, value),
            "policyHelper" | "policyHelpers" => crate::policy_helpers::validate_key(key, value, self.file, &mut *self.notices),
            "env" => self.env(value),
            "permissions" | "attribution" | "worktree" | "remoteTools" | "remoteControl" | "autoMode" | "sandbox" => {
                let (fields, passes_through) = object_shape(schema)?;
                let strict = (key == "attribution").then_some(attribution_strict as fn(&Value) -> Option<Value>);
                let (kept, synthesized) = self.locks(key, fields, passes_through, value, strict);
                if synthesized {
                    self.synthesized.push(key);
                }
                kept
            }
            "hooks" => self.hooks(value),
            "extraKnownMarketplaces" => Some(value),
            _ => match switch_restrictive(key) {
                Some(restrictive) => self.switch(key, schema, value, restrictive),
                None => self.plain(key, schema, value),
            },
        }
    }

    fn plain(&mut self, key: &str, schema: &S, value: Value) -> Option<Value> {
        let parsed = schema.run(Some(&value));
        match parsed.issues.first() {
            None => parsed.value,
            Some(issue) => {
                let message = format!("{}. This field was ignored.", ignored_message(issue));
                self.warn(key, message);
                None
            }
        }
    }

    fn coerce(&mut self, path: &str, restrictive: &Value, value: Value) -> Option<Value> {
        let name = path.rsplit('.').next().unwrap_or(path);
        if restrictive.is_boolean() {
            if let Some(text @ ("true" | "false")) = value.as_str() {
                self.status(path, format!("\"{name}\" holds the string \"{text}\" where a boolean belongs; reading it as {text}. Write it without quotes."));
                return Some(Value::Bool(text == "true"));
            }
        } else if restrictive.as_str() == Some("disable") && (value == Value::Bool(false) || value.as_str() == Some("false")) {
            self.status(path, format!("\"{name}\" was set to false; reading it as absent (the key's only value is \"disable\"). Remove the key instead."));
            return None;
        }
        Some(value)
    }

    fn switch(&mut self, key: &'static str, schema: &S, value: Value, restrictive: &Value) -> Option<Value> {
        if value.is_null() {
            return None;
        }
        let value = self.coerce(key, restrictive, value)?;
        let parsed = schema.run(Some(&value));
        if parsed.valid() {
            return parsed.value;
        }
        self.warn(key, format!("\"{key}\" was present but invalid; treating it as {} (its restrictive value) until it is fixed.", shown(restrictive)));
        self.substituted.push(key);
        Some(restrictive.clone())
    }

    fn locks(
        &mut self,
        path: &str,
        fields: &[(&'static str, S)],
        passes_through: bool,
        value: Value,
        strict: Option<fn(&Value) -> Option<Value>>,
    ) -> (Option<Value>, bool) {
        let name = path.rsplit('.').next().unwrap_or(path);
        if value.is_null() {
            self.removal(path, name);
            return (None, false);
        }
        let value = match strict {
            Some(read) if !value.is_object() => read(&value).unwrap_or(value),
            _ => value,
        };
        let Value::Object(written) = value else {
            let fallback = skeleton(path, fields);
            if fallback.is_empty() {
                self.warn(path, format!("\"{name}\" was present but not an object and was ignored; it cannot take effect until it is fixed."));
                return (None, false);
            }
            let locks = fallback.keys().cloned().collect::<Vec<_>>().join(", ");
            self.warn(path, format!("\"{name}\" was present but not an object; treating its locks as their restrictive values ({locks}) until it is fixed."));
            return (Some(Value::Object(fallback)), !UNSYNTHESIZED.contains(&path));
        };
        for (key, child) in &written {
            let at = format!("{path}.{key}");
            if child.is_null() && (restrictive_at(&at).is_some() || locks_under(&at)) {
                self.removal(&at, key);
            }
        }
        let mut out = Map::new();
        let mut substituted: Vec<&str> = Vec::new();
        let mut unreadable: Vec<&str> = Vec::new();
        let mut trimmed: Vec<&str> = Vec::new();
        for &(key, ref schema) in fields {
            let Some(child) = written.get(key).filter(|child| !child.is_null()).cloned() else { continue };
            let at = format!("{path}.{key}");
            if at == CREDENTIALS_PATH {
                let (kept, degraded) = self.credentials(&at, child);
                if degraded {
                    substituted.push(key);
                }
                out.insert(key.to_string(), kept);
                continue;
            }
            if let Some((inner, inner_passes)) = object_shape(schema).filter(|_| locks_under(&at)) {
                let (kept, synthesized) = self.locks(&at, inner, inner_passes, child, None);
                if let Some(kept) = kept {
                    if synthesized {
                        substituted.push(key);
                    }
                    out.insert(key.to_string(), kept);
                }
                continue;
            }
            match self.read_lock_field(&at, schema, child) {
                Read::Kept(kept) => {
                    out.insert(key.to_string(), kept);
                }
                Read::Substituted(kept) => {
                    substituted.push(key);
                    out.insert(key.to_string(), kept);
                }
                Read::Trimmed(kept) => {
                    trimmed.push(key);
                    out.insert(key.to_string(), kept);
                }
                Read::Unreadable => unreadable.push(key),
                Read::Absent => {}
            }
        }
        if passes_through {
            for (key, child) in &written {
                if !child.is_null() && !fields.iter().any(|(name, _)| name == key) {
                    out.insert(key.clone(), child.clone());
                }
            }
        }
        self.withhold(path, &mut out, &unreadable, &trimmed);
        if out.is_empty() {
            let wrote_a_field = written.keys().any(|key| fields.iter().any(|(name, _)| name == key));
            return (if wrote_a_field { None } else { Some(Value::Object(out)) }, false);
        }
        let synthesized = !UNSYNTHESIZED.contains(&path) && out.iter().all(|(key, value)| substituted.contains(&key.as_str()) || empty_tree(value));
        (Some(Value::Object(out)), synthesized)
    }

    fn read_lock_field(&mut self, path: &str, schema: &S, value: Value) -> Read {
        let name = path.rsplit('.').next().unwrap_or(path).to_string();
        let restrictive = restrictive_at(path);
        let schema = match schema {
            S::OrUnset(inner) => inner.as_ref(),
            other => other,
        };
        let value = match &restrictive {
            Some(restrictive) => match self.coerce(path, restrictive, value) {
                Some(value) => value,
                None => return Read::Absent,
            },
            None => value,
        };
        let parsed = schema.run(Some(&value));
        let Some(first) = parsed.issues.first() else { return parsed.value.map_or(Read::Absent, Read::Kept) };
        let reason = failed_validation(first, 0);
        if let Some(restrictive) = restrictive {
            self.warn(path, format!("\"{name}\" was present but invalid ({reason}); treating it as {}, its restrictive value, until it is fixed.", shown(&restrictive)));
            return Read::Substituted(restrictive);
        }
        if path == "permissions.defaultMode" {
            self.warn(path, format!("\"{name}\" was present but invalid ({reason}); treating it as \"default\" until it is fixed."));
            return Read::Substituted(json!("default"));
        }
        if let (true, Value::Array(items)) = (schema.run(Some(&json!([]))).valid(), &value) {
            let mut bad: Vec<(usize, String)> = Vec::new();
            for issue in &parsed.issues {
                if let Some(Seg::Index(index)) = issue.path.first() {
                    if !bad.iter().any(|(seen, _)| seen == index) {
                        bad.push((*index, failed_validation(issue, 1)));
                    }
                }
            }
            if !bad.is_empty() && bad.len() < items.len() {
                let rest: Vec<Value> = items.iter().enumerate().filter(|(index, _)| !bad.iter().any(|(seen, _)| seen == index)).map(|(_, item)| item.clone()).collect();
                let narrowed = schema.run(Some(&Value::Array(rest)));
                if narrowed.valid() {
                    for (index, reason) in bad {
                        self.warn(format!("{path}[{index}]"), format!("Invalid entry was ignored ({reason}); it cannot take effect until it is fixed."));
                    }
                    return Read::Trimmed(narrowed.value.unwrap_or_else(|| json!([])));
                }
            }
        }
        self.warn(path, format!("\"{name}\" was present but invalid ({reason}) and was ignored; it cannot take effect until it is fixed."));
        Read::Unreadable
    }

    /// `sandbox.credentials` fails closed by its own rules: an unreadable
    /// block becomes the all-deny skeleton, a bad entry stays blocked as a
    /// `deny` entry, and an unreadable preset still hides the known stores.
    fn credentials(&mut self, path: &str, value: Value) -> (Value, bool) {
        let written = match value {
            Value::Object(written) => written,
            other => {
                let message = invalid_type("object", Some(&other)).message;
                self.warn(path, format!("{message}. The credentials block was degraded to a fail-closed skeleton (all-deny sigv4, implicit AWS auto-pairing suppressed, no masking, preset \"standard\") until it is fixed."));
                return (credentials_skeleton(), true);
            }
        };
        let mut out = Map::new();
        for (key, child) in written {
            let at = format!("{path}.{key}");
            if child.is_null() {
                if restrictive_at(&at).is_some() || locks_under(&at) {
                    self.removal(&at, &key);
                }
                continue;
            }
            let kept = match key.as_str() {
                "files" => self.credential_entries(&at, &key, child, &credential_file(), "path"),
                "envVars" => self.credential_entries(&at, &key, child, &credential_variable(), "name"),
                "preset" => Some(self.preset(&at, child)),
                "allowPlaintextInject" => Some(self.plaintext_inject(&at, child)),
                "sigv4" => Some(self.sigv4(&at, child)),
                "awsPairs" => match self.read_lock_field(&at, &array(aws_pair()), child) {
                    Read::Kept(kept) | Read::Substituted(kept) | Read::Trimmed(kept) => Some(kept),
                    Read::Unreadable | Read::Absent => None,
                },
                _ => Some(child),
            };
            out.extend(kept.map(|kept| (key, kept)));
        }
        (Value::Object(out), false)
    }

    fn credential_entries(&mut self, path: &str, name: &str, value: Value, schema: &S, id: &str) -> Option<Value> {
        let blocked = |entry: &Value| {
            let named = entry.get(id).and_then(Value::as_str).filter(|named| !named.is_empty())?;
            Some(Value::Object(Map::from_iter([(id.to_string(), json!(named)), ("mode".to_string(), json!("deny"))])))
        };
        let ignored = format!("\"{name}\" was ignored; these credential entries are NOT protected until it is fixed.");
        match value {
            Value::Array(items) => {
                let mut kept = Vec::with_capacity(items.len());
                for (index, entry) in items.into_iter().enumerate() {
                    let parsed = schema.run(Some(&entry));
                    if parsed.valid() {
                        kept.extend(parsed.value);
                        continue;
                    }
                    let cause = first_cause(&parsed.issues).unwrap_or_else(|| "Failed schema validation".into());
                    let reason = cause.trim_end_matches('.');
                    let at = format!("{path}[{index}]");
                    match blocked(&entry) {
                        Some(deny) => {
                            self.warn(at, format!("Invalid entry was degraded to mode \"deny\": {reason}. The credential stays blocked (not masked) until the entry is fixed."));
                            kept.push(deny);
                        }
                        None => self.warn(at, format!("Invalid entry was ignored: {reason}. This credential is NOT protected until the entry is fixed.")),
                    }
                }
                Some(Value::Array(kept))
            }
            entry @ Value::Object(_) => {
                let parsed = schema.run(Some(&entry));
                if parsed.valid() {
                    self.warn(path, format!("\"{name}\" must be an array; a lone entry object was accepted as a one-element list. Wrap it in [ ] to silence this warning."));
                    return Some(Value::Array(parsed.value.into_iter().collect()));
                }
                let Some(deny) = blocked(&entry) else {
                    self.warn(path, ignored);
                    return None;
                };
                self.warn(path, format!("\"{name}\" must be an array; its lone entry object was invalid and was degraded to mode \"deny\". The credential stays blocked (not masked) until it is fixed."));
                Some(Value::Array(vec![deny]))
            }
            _ => {
                self.warn(path, ignored);
                None
            }
        }
    }

    fn preset(&mut self, path: &str, value: Value) -> Value {
        if value.as_str().is_some_and(|preset| CREDENTIAL_PRESETS.contains(&preset)) {
            return value;
        }
        let message = invalid_value(&CREDENTIAL_PRESETS).message;
        self.warn(path, format!("{message}. \"preset\" was read as \"standard\". Sandboxed commands cannot read the known credential stores until it is fixed."));
        json!("standard")
    }

    fn plaintext_inject(&mut self, path: &str, value: Value) -> Value {
        let value = self.coerce(path, &Value::Bool(false), value).unwrap_or(Value::Bool(false));
        if value.is_boolean() {
            return value;
        }
        let message = invalid_type("boolean", Some(&value)).message;
        self.warn(path, format!("{message}. \"allowPlaintextInject\" was degraded to an explicit false; plaintext credential injection stays disabled (lower-precedence values cannot enable it) until it is fixed."));
        Value::Bool(false)
    }

    fn sigv4(&mut self, path: &str, value: Value) -> Value {
        let mut shapes = match value {
            Value::Object(shapes) => shapes,
            other => {
                let message = invalid_type("object", Some(&other)).message;
                self.warn(path, format!("{message}. \"sigv4\" was degraded to an all-deny block (all shapes stay denied, and lower-precedence sigv4 values cannot take effect) until it is fixed."));
                return all_deny_sigv4();
            }
        };
        for shape in SIGV4_SHAPES {
            let readable = match shapes.get(shape) {
                None => continue,
                Some(Value::Null) => None,
                Some(given) => Some(given.as_str().is_some_and(|given| SIGV4_READINGS.contains(&given))),
            };
            let at = format!("{path}.{shape}");
            match readable {
                None => {
                    self.removal(&at, shape);
                    shapes.shift_remove(shape);
                }
                Some(true) => {}
                Some(false) => {
                    let message = invalid_value(&SIGV4_READINGS).message;
                    self.warn(at, format!("{message}. \"{shape}\" was degraded to an explicit deny; this SigV4 request shape stays denied until it is fixed."));
                    shapes.insert(shape.to_string(), json!("deny"));
                }
            }
        }
        Value::Object(shapes)
    }

    fn withhold(&mut self, path: &str, out: &mut Map<String, Value>, unreadable: &[&str], trimmed: &[&str]) {
        if path != "autoMode" {
            return;
        }
        let causes: Vec<String> = ["soft_deny", "hard_deny", "deny"]
            .iter()
            .filter_map(|list| {
                if unreadable.contains(list) {
                    Some(format!("\"{list}\""))
                } else if trimmed.contains(list) {
                    Some(format!("an entry of \"{list}\""))
                } else {
                    None
                }
            })
            .collect();
        if causes.is_empty() {
            return;
        }
        let because = causes.join(" and ");
        for grant in ["allow", "environment"] {
            if out.remove(grant).is_some() {
                self.warn(format!("{path}.{grant}"), format!("\"{grant}\" was withheld because {because} in the same block could not be read; it takes effect again once that is fixed."));
            }
        }
    }

    fn plugin_order(&mut self, key: &str, value: Value) -> Option<Value> {
        let parsed = array(text()).run(Some(&value));
        match parsed.issues.first() {
            None => parsed.value,
            Some(issue) => {
                let message = format!("{}. This field was ignored; read as unset.", ignored_message(issue));
                self.warn(key, message);
                None
            }
        }
    }

    fn wsl(&mut self, value: Value) -> Option<Value> {
        const KEY: &str = "wslInheritsWindowsSettings";
        if value.is_null() {
            return None;
        }
        let value = match value.as_str() {
            Some(text @ ("true" | "false")) => {
                self.status(KEY, format!("\"{KEY}\" holds the string \"{text}\" where a boolean belongs; reading it as {text}. Write it without quotes."));
                Value::Bool(text == "true")
            }
            _ => value,
        };
        if value.is_boolean() {
            return Some(value);
        }
        self.warn(KEY, "\"wslInheritsWindowsSettings\" was present but invalid (it takes true or false), so this source's WSL opt-in cannot be read until it is fixed. WSL fails it closed: in an administrator source it arms the Windows policy chain with no user-writable source (/etc/claude-code, HKCU) read beneath it; in HKCU it leaves HKCU unapplied.");
        None
    }

    fn marketplaces(&mut self, key: &str, value: Value) -> Option<Value> {
        let blocked = key == "blockedMarketplaces";
        let Value::Array(entries) = value else {
            if value.is_null() {
                return None;
            }
            if blocked {
                self.warn(key, "\"blockedMarketplaces\" was present but invalid and was dropped; its entries cannot be enforced until it is fixed.");
                return None;
            }
            self.warn(key, "\"strictKnownMarketplaces\" was present but invalid; enforcing an empty allowlist (no marketplaces admitted) until it is fixed.");
            return Some(json!([]));
        };
        let schema: &S = if blocked { &BLOCKED_SOURCE } else { &ALLOWED_SOURCE };
        let mut kept = Vec::new();
        for (index, entry) in entries.iter().enumerate() {
            let at = format!("{key}[{index}]");
            let parsed = schema.run(Some(entry));
            if !parsed.valid() {
                let cause = first_cause(&parsed.issues).unwrap_or_else(|| "failed validation".into());
                self.warn(at, format!("Invalid entry was ignored: {cause}"));
                continue;
            }
            let entry = parsed.value.unwrap_or(Value::Null);
            match unenforceable(&entry) {
                Some(reason) if blocked => {
                    self.warn(at, format!("Unenforceable entry was kept: {reason}; it can never match a marketplace source, but marketplace restrictions stay active"));
                    kept.push(entry);
                }
                Some(reason) => self.warn(at, format!("Invalid entry was ignored: {reason}")),
                None => kept.push(entry),
            }
        }
        if blocked && !entries.is_empty() && kept.is_empty() {
            self.warn(key, "Every entry of \"blockedMarketplaces\" was invalid; none of them can be enforced until it is fixed.");
        }
        Some(Value::Array(kept))
    }

    fn mcp_servers(&mut self, key: &str, value: Value) -> Option<Value> {
        let allowed = key == "allowedMcpServers";
        let Value::Array(entries) = value else {
            if allowed {
                self.warn(key, "\"allowedMcpServers\" was present but invalid; enforcing an empty allowlist (no MCP servers admitted) until it is fixed.");
                return Some(json!([]));
            }
            self.warn(key, "\"deniedMcpServers\" was present but invalid and was dropped; its entries cannot be enforced until it is fixed.");
            return None;
        };
        let schema: &S = if allowed { &MCP_ALLOWED } else { &MCP_DENIED };
        let mut kept = Vec::new();
        for entry in &entries {
            let parsed = schema.run(Some(entry));
            match parsed.issues.first() {
                None => kept.extend(parsed.value),
                Some(issue) => {
                    let message = format!("Invalid entry was ignored: {}", issue.message);
                    self.warn(format!("{key}[]"), message);
                }
            }
        }
        Some(Value::Array(kept))
    }

    fn managed_servers(&mut self, value: Value) -> Option<Value> {
        let Value::Object(servers) = value else {
            self.status("managedMcpServers", MANAGED_SERVERS_SHAPE);
            return None;
        };
        let mut kept = Map::new();
        for (name, server) in servers {
            if !server_name(&name) {
                self.status("managedMcpServers.<invalid name>", format!("Managed MCP server was ignored: {SERVER_NAME_RULE}"));
                continue;
            }
            match managed_server(&server) {
                Ok(server) => {
                    kept.insert(name, server);
                }
                Err(issue) => {
                    let reason = [issue.dotted(), issue.message].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join(": ");
                    self.status(format!("managedMcpServers.{name}"), format!("Managed MCP server was ignored: {reason}"));
                }
            }
        }
        Some(Value::Object(kept))
    }

    fn surfaces(&mut self, value: Value) -> Option<Value> {
        const KEY: &str = "strictPluginOnlyCustomization";
        const SURFACES: [&str; 4] = ["skills", "agents", "hooks", "mcp"];
        match value {
            Value::Null => None,
            Value::Bool(_) => Some(value),
            Value::Array(listed) => {
                let known: Vec<Value> = listed.iter().filter(|surface| surface.as_str().is_some_and(|s| SURFACES.contains(&s))).cloned().collect();
                let unknown = listed.len() - known.len();
                if unknown > 0 {
                    self.status(KEY, format!(
                        "\"{KEY}\" lists {unknown} {} this version does not recognize as a surface (known: {}); an unrecognized entry locks nothing, so check it for a typo.",
                        plural(unknown, "entry", "entries"),
                        SURFACES.join(", ")
                    ));
                }
                Some(Value::Array(known))
            }
            _ => {
                self.warn(KEY, "\"strictPluginOnlyCustomization\" was present but invalid; treating it as true (skills, agents, hooks and MCP servers load from managed settings and plugins only) until it is fixed.");
                self.substituted.push(KEY);
                Some(Value::Bool(true))
            }
        }
    }

    fn enabled_plugins(&mut self, value: Value) -> Option<Value> {
        let Value::Object(plugins) = value else {
            self.warn("enabledPlugins", "\"enabledPlugins\" was present but invalid (not a map of plugin ids) and was ignored; no plugin is force-enabled or blocked by it until it is fixed.");
            return None;
        };
        let total = plugins.len();
        let mut kept = Map::new();
        for (id, on) in plugins {
            if on.is_boolean() || on.as_array().is_some_and(|constraints| constraints.iter().all(Value::is_string)) {
                kept.insert(id, on);
                continue;
            }
            let at = if plugin_id(&id) { format!("enabledPlugins.{id}") } else { "enabledPlugins.<invalid id>".into() };
            self.warn(at, "Invalid entry was ignored: the value must be true, false, or a list of version constraints. This plugin is neither force-enabled nor blocked until it is fixed.");
        }
        if total > 0 && kept.is_empty() {
            self.warn("enabledPlugins", "Every entry of \"enabledPlugins\" was invalid; no plugin is force-enabled or blocked by it until it is fixed.");
            return None;
        }
        Some(Value::Object(kept))
    }

    fn available_models(&mut self, value: Value) -> Option<Value> {
        let Value::Array(models) = value else {
            self.warn("availableModels", "\"availableModels\" was present but invalid; enforcing an empty allowlist (only the default model is available) until it is fixed.");
            return Some(json!([]));
        };
        let mut kept = Vec::new();
        for model in models {
            if model.is_string() {
                kept.push(model);
            } else {
                let shown = crate::editor_edits::js_string(&model);
                self.warn("availableModels", format!("\"availableModels\" contained a non-string entry ({shown}); the entry was ignored."));
            }
        }
        Some(Value::Array(kept))
    }

    fn denied_models(&mut self, value: Value) -> Option<Value> {
        let Value::Array(models) = value else {
            self.warn("deniedModels", "\"deniedModels\" was present but is not a list of model names, so it was ignored and blocks no models until it is fixed.");
            return None;
        };
        let mut kept = Vec::new();
        for model in models {
            if model.is_string() {
                kept.push(model);
            } else {
                let kind = if model.is_array() { "object" } else { js_type(Some(&model)) };
                self.warn("deniedModels", format!("\"deniedModels\" contained a non-string entry ({kind}); the entry was ignored."));
            }
        }
        Some(Value::Array(kept))
    }

    fn allowlist(
        &mut self,
        key: &str,
        value: Value,
        entry: &S,
        empty: &str,
        note: Option<fn(&Value, &Value) -> Option<String>>,
        entries_status_only: bool,
    ) -> Value {
        let Value::Array(entries) = value else {
            self.warn(key, format!("\"{key}\" was present but invalid; enforcing an empty allowlist ({empty}) until it is fixed."));
            return json!([]);
        };
        let mut kept = Vec::new();
        for (index, raw) in entries.iter().enumerate() {
            let at = format!("{key}[{index}]");
            let parsed = entry.run(Some(raw));
            match parsed.issues.first() {
                None => {
                    let value = parsed.value.unwrap_or(Value::Null);
                    if let Some(message) = note.and_then(|note| note(raw, &value)) {
                        self.status(at, message);
                    }
                    kept.push(value);
                }
                Some(issue) => {
                    let cause = if issue.path.is_empty() { issue.message.clone() } else { format!("{}: {}", issue.dotted(), issue.message) };
                    let message = format!("Invalid entry was ignored: {cause}");
                    if entries_status_only {
                        self.status(at, message);
                    } else {
                        self.warn(at, message);
                    }
                }
            }
        }
        if !entries.is_empty() && kept.is_empty() {
            self.warn(key, format!("Every entry of \"{key}\" was invalid; enforcing an empty allowlist ({empty}) until it is fixed."));
        }
        Value::Array(kept)
    }

    fn gateway_networks(&mut self, value: Value) -> Option<Value> {
        if value.as_array().is_some_and(|networks| networks.iter().all(Value::is_string)) {
            return Some(value);
        }
        self.warn("gatewayInternalNetworks", "\"gatewayInternalNetworks\" was present but invalid; gateway sign-in governed by this source is refused until it is fixed.");
        Some(json!(["(unreadable)"]))
    }

    fn org_ids(&mut self, key: &str, value: Value) -> Option<Value> {
        if value.is_string() || value.as_array().is_some_and(|ids| ids.iter().all(Value::is_string)) {
            return Some(value);
        }
        if key == "forceLoginOrgUUID" {
            self.warn(key, "\"forceLoginOrgUUID\" was present but invalid; no organization is permitted to log in until it is fixed.");
        } else {
            self.status(key, "\"allowedAdminConsoleOrgUUIDs\" was present but invalid; it names no organization until it is fixed.");
        }
        Some(json!([]))
    }

    fn env(&mut self, value: Value) -> Option<Value> {
        let Value::Object(variables) = value else {
            let message = format!("{}. This field was ignored.", invalid_type("record", Some(&value)).message);
            self.warn("env", message);
            return None;
        };
        Some(Value::Object(variables.into_iter().map(|(name, value)| (name, Value::String(js_text(Some(&value))))).collect()))
    }

    fn hooks(&mut self, value: Value) -> Option<Value> {
        if value.is_object() && serde_json::from_value::<config::Hooks>(value.clone()).is_ok() {
            return Some(value);
        }
        let message = format!("{}. This field was ignored.", invalid_type("object", Some(&value)).message);
        self.warn("hooks", message);
        None
    }

    fn only_substitutes(&mut self, out: &Doc) -> bool {
        let keys: Vec<String> = out
            .iter()
            .filter(|(key, value)| !COMPOSITION_KEYS.contains(&key.as_str()) && !empty_tree(value))
            .map(|(key, _)| key.clone())
            .collect();
        if keys.is_empty() || !keys.iter().all(|key| self.substituted.contains(&key.as_str()) || self.synthesized.contains(&key.as_str())) {
            return false;
        }
        for key in keys {
            self.status(key.clone(), format!("\"{key}\" holds nothing that could be applied as written and is this source's only policy content; its fail-closed reading binds (beside a lower managed settings source's policy, when one supplies it) until it is fixed."));
        }
        true
    }
}

const UNGUARDED_NOTE: &str = "a PreToolUse/PermissionRequest hook that cannot be loaded does not run, nor does any other hook of the document where \"hooks\" is listed here as ignored; fix or remove the entry. The managed settings document is not skipped for it, unlike a user or project settings file";

fn hook_records(doc: &mut Doc, file: &str) -> Vec<Notice> {
    use crate::agent_hooks::{settings_records, HookSeverity, GUARD_NOTE};
    let mut out = Vec::new();
    if crate::agent_hooks::top_level_guards(doc) {
        out.push(Notice::error(file, "hooks", format!("PreToolUse/PermissionRequest hooks are declared outside \"hooks\" (at the top level or under another key) \u{2014} {GUARD_NOTE}.")));
    }
    for record in settings_records(doc, &user_file::HOOK_EVENTS) {
        out.push(match record.severity {
            HookSeverity::Warning => Notice::warning(file, record.path, record.message),
            HookSeverity::Error | HookSeverity::Fatal => Notice::error(file, record.path, record.message),
        });
    }
    out
}

fn unguarded(mut notice: Notice) -> Notice {
    if notice.fatal && notice.message.contains(crate::agent_hooks::GUARD_NOTE) {
        notice.message = notice.message.replace(crate::agent_hooks::GUARD_NOTE, UNGUARDED_NOTE);
        notice.unguarded = true;
    }
    notice
}

pub(super) fn salvage(doc: Doc, file: &str, notices: &mut Vec<Notice>) -> Doc {
    salvage_ranked(doc, file, notices).0
}

pub(super) fn salvage_ranked(mut doc: Doc, file: &str, notices: &mut Vec<Notice>) -> (Doc, bool) {
    fold_aliases(&mut doc, file, notices);
    doc.retain(|key, value| !(value.is_null() && null_removed(key)));
    repair_model_picker(&mut doc, file, notices);
    repair_model_pricing(&mut doc, file, notices);
    repair_cross_session(&mut doc, file, notices);
    repair_permission_rules(&mut doc, file, notices);
    let hooks = hook_records(&mut doc, file);
    let hooks_at = notices.len();
    repair_remote_control(&mut doc, file, notices);
    let mut sr = Sr { file, notices, substituted: Vec::new(), synthesized: Vec::new() };
    let xaa = xaa_enabled();
    let mut out = Doc::new();
    for &(key, ref schema) in FIELDS.iter() {
        if key == "xaaIdp" && !xaa {
            continue;
        }
        let Some(value) = doc.remove(key) else { continue };
        if let Some(kept) = sr.field(key, schema, value) {
            out.insert(key.to_string(), kept);
        }
    }
    out.extend(doc);
    let only_substitutes = sr.only_substitutes(&out);
    let applies = super::applicable(&out) && !only_substitutes;
    notices.splice(hooks_at..hooks_at, hooks.into_iter().map(|notice| if applies { unguarded(notice) } else { notice }));
    (out, only_substitutes)
}

fn custom(path: Vec<Seg>, message: impl Into<String>) -> Issue {
    Issue { path, ..Issue::check(Code::Custom, message) }
}

fn key(name: &str) -> Seg {
    Seg::Key(name.to_string())
}

const PERMISSION_MODES: [&str; 6] = ["acceptEdits", "auto", "bypassPermissions", "default", "dontAsk", "plan"];

const MARKETPLACE_KINDS: [&str; 10] = ["url", "github", "git", "npm", "file", "directory", "skills-dir", "hostPattern", "pathPattern", "settings"];

fn permissions() -> S {
    let rules = || array(text()).optional();
    loose(vec![
        ("allow", rules()),
        ("deny", rules()),
        ("ask", rules()),
        ("webFetchAllowRulesSkipAsk", boolean().optional()),
        (
            "defaultMode",
            S::Before(|mode| if mode.as_str() == Some("manual") { json!("default") } else { mode.clone() }, Box::new(one_of(&PERMISSION_MODES))).optional(),
        ),
        ("disableBypassPermissionsMode", one_of(&["disable"]).optional()),
        ("blockReadsOutsideWorkingDirectories", boolean().optional()),
        ("blockFileToolReadsOutsideWorkingDirectories", boolean().optional()),
        ("blockWritesOutsideWorkingDirectories", boolean().optional()),
        ("blockReadsExemptPaths", array(text().or_unset()).optional().or_unset()),
        ("workingDirectoriesAsGiven", array(text().or_unset()).optional().or_unset()),
        ("workingDirectoriesExclude", array(text().or_unset()).optional().or_unset()),
        ("disableAutoMode", one_of(&["disable"]).optional()),
        ("denyInsteadOfPrompting", boolean().optional()),
        ("additionalDirectories", array(text()).optional()),
    ])
}

fn attribution_issues(input: Option<&Value>) -> Vec<Issue> {
    let received = match input {
        None | Some(Value::Bool(_)) => return Vec::new(),
        Some(value @ Value::Object(_)) => {
            let shape = loose(vec![("commit", text().optional()), ("pr", text().optional()), ("sessionUrl", boolean().optional())]);
            let parsed = shape.run(Some(value));
            let nested: Vec<String> = parsed
                .issues
                .iter()
                .filter(|issue| !issue.path.is_empty())
                .map(|issue| format!("{}: {}", issue.dotted(), issue.message.strip_prefix("Invalid input: ").unwrap_or(&issue.message)))
                .collect();
            if parsed.valid() {
                return Vec::new();
            }
            if !nested.is_empty() {
                return vec![Issue::new(Code::InvalidUnion, nested.join("; "))];
            }
            "object"
        }
        Some(other) => received(Some(other)),
    };
    vec![Issue::new(Code::InvalidUnion, format!("Expected false, true, or an object such as {{ \"commit\": \"\", \"pr\": \"\" }}, but received {received}"))]
}

fn hooks_issues(input: Option<&Value>) -> Vec<Issue> {
    const OPTIONS: [&[&str]; 2] = [&["bash", "powershell"], &["continue", "block"]];
    let Some(hooks) = input else { return Vec::new() };
    crate::agent_hooks::schema_issues(hooks)
        .into_iter()
        .map(|(path, message)| {
            let path: Vec<Seg> = if path.is_empty() { Vec::new() } else { path.split('.').map(key).collect() };
            if let Some(options) = OPTIONS.iter().find(|options| invalid_value(options).message == message) {
                return Issue { path, ..invalid_value(options) };
            }
            if message.starts_with("Too small: expected number to be ") {
                return Issue { path, ..Issue::check(Code::TooSmall, message) };
            }
            custom(path, message)
        })
        .collect()
}

fn variable_name() -> S {
    text().pattern(
        "^[A-Za-z_][A-Za-z0-9_]*$",
        Some("Environment variable name must start with a letter or underscore and contain only letters, digits, and underscores"),
    )
}

fn deny_entry_fields(value: &Value) -> Value {
    let Some(fields) = value.as_object().filter(|fields| fields.get("mode").and_then(Value::as_str) == Some("deny")) else { return value.clone() };
    let strings = |value: &Value| value.as_array().is_some_and(|items| items.iter().all(Value::is_string));
    let mut fields = fields.clone();
    fields.retain(|name, value| match name.as_str() {
        "extract" => value.is_string(),
        "onExtractNoMatch" => matches!(value.as_str(), Some("warn" | "deny" | "error")),
        "decode" => value.as_str() == Some("jwt"),
        "maskClaims" | "injectHosts" => strings(value),
        "maskDuplicates" => value.is_boolean(),
        _ => true,
    });
    Value::Object(fields)
}

fn capture_groups(pattern: &str) -> usize {
    let chars: Vec<char> = pattern.chars().collect();
    let (mut count, mut index, mut in_class) = (0, 0, false);
    while index < chars.len() {
        match chars[index] {
            '\\' => index += 1,
            '[' if !in_class => in_class = true,
            ']' if in_class => in_class = false,
            '(' if !in_class => {
                let plain = chars.get(index + 1) != Some(&'?');
                let named = !plain && chars.get(index + 2) == Some(&'<') && !matches!(chars.get(index + 3), Some('=' | '!'));
                if plain || named {
                    count += 1;
                }
            }
            _ => {}
        }
        index += 1;
    }
    count
}

fn extract_issues(extract: &str) -> Vec<Issue> {
    if let Some(error) = crate::tools::ajv::plain_regex_error(extract) {
        return vec![custom(vec![key("extract")], format!("extract is not a valid regular expression: Invalid regular expression: {error}"))];
    }
    if capture_groups(extract) == 0 {
        return vec![custom(
            vec![key("extract")],
            "extract must contain at least one capturing group \u{2014} group 1 is the credential value to mask (e.g. \"token:\\s*(\\S+)\").",
        )];
    }
    Vec::new()
}

fn claims_issues(claims: &[Value], decode: Option<&Value>) -> Vec<Issue> {
    let mut issues = Vec::new();
    if claims.is_empty() || claims.iter().any(|claim| claim.as_str() == Some("")) {
        issues.push(custom(vec![key("maskClaims")], "maskClaims must name at least one non-empty claim \u{2014} omit maskClaims for whole-token masking."));
    }
    if decode.is_none() {
        issues.push(custom(vec![key("maskClaims")], "maskClaims requires decode \u{2014} without a decode format there is no token to read claims from. Set decode, or omit maskClaims."));
    }
    issues
}

fn mask_issues(entry: &Value) -> Vec<Issue> {
    let mut issues = Vec::new();
    if let Some(extract) = entry.get("extract").and_then(Value::as_str) {
        issues.extend(extract_issues(extract));
    }
    if let Some(claims) = entry.get("maskClaims").and_then(Value::as_array) {
        issues.extend(claims_issues(claims, entry.get("decode")));
    }
    issues
}

fn masks(entry: &Value) -> bool {
    entry.get("mode").and_then(Value::as_str) == Some("mask")
}

fn file_issues(entry: &Value) -> Vec<Issue> {
    if !masks(entry) {
        return Vec::new();
    }
    let mut issues = Vec::new();
    if entry.get("path").and_then(Value::as_str).is_some_and(|path| path.ends_with('/')) {
        issues.push(custom(vec![key("path")], "Credential mode \"mask\" applies to a single file, not a directory. List the specific credential file(s), or use \"deny\" for the directory."));
    }
    issues.extend(mask_issues(entry));
    issues
}

fn variable_issues(entry: &Value) -> Vec<Issue> {
    if !masks(entry) {
        return Vec::new();
    }
    let mut issues = mask_issues(entry);
    let decodes = entry.get("decode").is_some();
    if decodes && entry.get("extract").is_some() {
        issues.push(custom(vec![key("extract")], "extract cannot be combined with decode on an env entry \u{2014} the runtime takes the decode path (whole-value JWT verification) and never consults extract, silently disabling the structured masking. Remove one of the two."));
    }
    if decodes && matches!(entry.get("onExtractNoMatch").and_then(Value::as_str), Some("deny" | "error")) {
        issues.push(custom(vec![key("onExtractNoMatch")], "onExtractNoMatch cannot be honored on an env entry with decode \u{2014} the runtime takes the decode path (which is unconditionally fail-open on verify failure) and never consults extract or onExtractNoMatch. Remove onExtractNoMatch, or drop decode to use extract-based masking (whose no-match handling does honor it)."));
    }
    issues
}

const PAIR_SLOTS: [&str; 3] = ["accessKeyIdVar", "secretAccessKeyVar", "sessionTokenVar"];

fn pair_issues(pair: &Value) -> Vec<Issue> {
    let mut seen: Vec<(&str, &str)> = Vec::new();
    let mut issues = Vec::new();
    for slot in PAIR_SLOTS {
        let Some(name) = pair.get(slot).and_then(Value::as_str) else { continue };
        match seen.iter().find(|(seen_name, _)| *seen_name == name) {
            Some((_, first)) => issues.push(custom(vec![key(slot)], format!("{slot} names the same env var ('{name}') as {first} \u{2014} each pair member must be a distinct variable."))),
            None => seen.push((name, slot)),
        }
    }
    issues
}

fn credentials_issues(credentials: &Value) -> Vec<Issue> {
    let mut earlier: Vec<&str> = Vec::new();
    let mut issues = Vec::new();
    for (index, pair) in credentials.get("awsPairs").and_then(Value::as_array).into_iter().flatten().enumerate() {
        let mut these: Vec<&str> = Vec::new();
        for slot in PAIR_SLOTS {
            let Some(name) = pair.get(slot).and_then(Value::as_str) else { continue };
            if earlier.contains(&name) {
                issues.push(custom(
                    vec![key("awsPairs"), Seg::Index(index), key(slot)],
                    format!("\"{name}\" appears in more than one awsPairs slot (within or across pairs) \u{2014} each variable can fill exactly one slot."),
                ));
            }
            these.push(name);
        }
        earlier.extend(these);
    }
    issues
}

const CREDENTIALS_PATH: &str = "sandbox.credentials";
const CREDENTIAL_PRESETS: [&str; 2] = ["standard", "none"];
const SIGV4_SHAPES: [&str; 3] = ["streaming", "presigned", "sigv4a"];
const SIGV4_READINGS: [&str; 2] = ["deny", "passthrough"];

fn all_deny_sigv4() -> Value {
    json!({"streaming": "deny", "presigned": "deny", "sigv4a": "deny"})
}

fn credentials_skeleton() -> Value {
    json!({"allowPlaintextInject": false, "sigv4": all_deny_sigv4(), "preset": "standard"})
}

fn credential_file() -> S {
    let texts = || array(text()).optional();
    S::Before(
        deny_entry_fields,
        Box::new(S::Refine(
            Box::new(object(vec![
                ("path", text().min(1, None)),
                ("mode", one_of(&["deny", "mask"])),
                ("extract", text().optional()),
                ("onExtractNoMatch", one_of(&["warn", "deny", "error"]).optional()),
                ("decode", one_of(&["jwt"]).optional()),
                ("maskClaims", texts()),
                ("maskDuplicates", boolean().optional()),
                ("injectHosts", texts()),
            ])),
            file_issues,
        )),
    )
}

fn credential_variable() -> S {
    let texts = || array(text()).optional();
    S::Before(
        deny_entry_fields,
        Box::new(S::Refine(
            Box::new(object(vec![
                ("name", variable_name()),
                ("mode", one_of(&["deny", "mask"])),
                ("extract", text().optional()),
                ("onExtractNoMatch", one_of(&["warn", "deny", "error"]).optional()),
                ("decode", one_of(&["jwt"]).optional()),
                ("maskClaims", texts()),
                ("injectHosts", texts()),
            ])),
            variable_issues,
        )),
    )
}

fn aws_pair() -> S {
    S::Refine(
        Box::new(object(vec![
            ("accessKeyIdVar", variable_name()),
            ("secretAccessKeyVar", variable_name()),
            ("sessionTokenVar", variable_name().optional()),
        ])),
        pair_issues,
    )
}

fn sandbox() -> S {
    let flag = || boolean().optional();
    let texts = || array(text()).optional();
    let shape = || one_of(&SIGV4_READINGS).optional();
    let credentials = S::Refine(
        Box::new(loose(vec![
            ("files", array(credential_file()).optional()),
            ("envVars", array(credential_variable()).optional()),
            ("allowPlaintextInject", flag()),
            ("awsPairs", array(aws_pair()).optional()),
            ("sigv4", object(vec![("streaming", shape()), ("presigned", shape()), ("sigv4a", shape())]).optional()),
            ("preset", one_of(&CREDENTIAL_PRESETS).optional()),
        ])),
        credentials_issues,
    );
    let network = loose(vec![
        ("allowedDomains", texts()),
        ("deniedDomains", texts()),
        ("strictAllowlist", flag()),
        ("allowManagedDomainsOnly", flag()),
        ("allowUnixSockets", texts()),
        ("allowAllUnixSockets", flag()),
        ("allowLocalBinding", flag()),
        (
            "allowMachLookup",
            array(text().text_holds(
                |service| !service.strip_suffix('*').unwrap_or(service).contains('*'),
                "Wildcards are only allowed as a single trailing \"*\" (e.g., \"com.example.*\" or \"*\" for all services).",
            ))
            .optional(),
        ),
        ("httpProxyPort", number().optional()),
        ("socksProxyPort", number().optional()),
        ("tlsTerminate", object(vec![("caCertPath", text().min(1, None).optional()), ("caKeyPath", text().min(1, None).optional())]).optional()),
    ]);
    let filesystem = loose(vec![
        ("allowWrite", texts()),
        ("denyWrite", texts()),
        ("denyRead", texts()),
        ("allowRead", texts()),
        ("allowManagedReadPathsOnly", flag()),
        ("disabled", flag()),
    ]);
    loose(vec![
        ("enabled", flag()),
        ("failIfUnavailable", flag()),
        ("autoAllowBashIfSandboxed", flag()),
        ("allowUnsandboxedCommands", flag()),
        ("network", network.optional()),
        ("filesystem", filesystem.optional()),
        ("credentials", credentials.optional()),
        ("windows", loose(vec![("backend", one_of(&["sandboxuser", "mxc"]).optional())]).optional()),
        ("ignoreViolations", record(array(text())).optional()),
        ("enableWeakerNestedSandbox", flag()),
        ("allowNestedUserNamespaces", flag()),
        ("allowNewRepositories", flag()),
        ("enableWeakerNetworkIsolation", flag()),
        ("allowAppleEvents", flag()),
        ("excludedCommands", texts()),
        ("allowManagedExcludedCommandsOnly", flag()),
        ("ripgrep", object(vec![("command", text()), ("args", texts())]).optional()),
        ("bwrapPath", S::Unknown),
        ("socatPath", S::Unknown),
    ])
}

static DECLARED_MARKETPLACE: LazyLock<S> = LazyLock::new(|| {
    object(vec![("source", S::Ref(&DECLARED_SOURCE)), ("installLocation", text().optional()), ("autoUpdate", boolean().optional())])
});

static STRICT: LazyLock<Vec<(&'static str, S)>> = LazyLock::new(|| {
    let marketplaces = || array(S::Ref(&ALLOWED_SOURCE)).optional();
    let declared = || record(S::Ref(&DECLARED_MARKETPLACE)).optional();
    vec![
        ("env", record(S::Unknown).optional()),
        ("attribution", S::Check(attribution_issues)),
        ("permissions", permissions().optional()),
        ("allowedMcpServers", array(S::Ref(&MCP_ALLOWED)).optional()),
        ("deniedMcpServers", array(S::Ref(&MCP_DENIED)).optional()),
        ("hooks", S::Check(hooks_issues)),
        ("enabledPlugins", record(union(vec![array(text()), boolean(), S::Undefined])).optional()),
        ("extraKnownMarketplaces", declared()),
        ("additionalMarketplaces", declared()),
        ("strictKnownMarketplaces", marketplaces()),
        ("allowedMarketplaces", marketplaces()),
        ("blockedMarketplaces", array(S::Ref(&BLOCKED_SOURCE)).optional()),
        ("allowedChannelPlugins", array(object(vec![("marketplace", text()), ("plugin", text())])).optional()),
    ]
});

fn repair_permission_rules(doc: &mut Doc, file: &str, notices: &mut Vec<Notice>) {
    let Some(Value::Object(permissions)) = doc.get_mut("permissions") else { return };
    for list in ["allow", "deny", "ask"] {
        let Some(Value::Array(rules)) = permissions.get_mut(list) else { continue };
        let mut kept = Vec::with_capacity(rules.len());
        for rule in rules.iter() {
            let message = match rule.as_str() {
                None => Some(format!("Non-string value in {list} array was removed")),
                Some(rule) => crate::editor_permissions::rule_refusal(rule, list).map(|(error, suggestion)| {
                    let mut message = format!("Invalid permission rule \"{rule}\" was skipped: {error}");
                    if let Some(suggestion) = suggestion {
                        message.push_str(". ");
                        message.push_str(&suggestion);
                    }
                    message
                }),
            };
            if let Some(message) = message {
                notices.push(Notice::warning(file, format!("permissions.{list}"), message));
            } else {
                kept.push(rule.clone());
            }
        }
        if list == "allow" || rules.is_empty() || !kept.is_empty() {
            *rules = kept;
        }
    }
}

fn keep_readable_rules(doc: &mut Doc) {
    let Some(Value::Object(permissions)) = doc.get_mut("permissions") else { return };
    let mut unreadable = false;
    for list in ["allow", "deny", "ask"] {
        let Some(Value::Array(rules)) = permissions.get_mut(list) else { continue };
        let written = rules.len();
        rules.retain(|rule| rule.as_str().is_some_and(|rule| crate::editor_permissions::rule_is_valid(rule, list)));
        unreadable |= list != "allow" && written > 0 && rules.is_empty();
    }
    if !unreadable {
        return;
    }
    permissions.remove("allow");
    permissions.remove("additionalDirectories");
    let mode = permissions.get("defaultMode").and_then(Value::as_str).map(|mode| if mode == "manual" { "default" } else { mode });
    let grants = mode.is_some_and(|mode| PERMISSION_MODES.contains(&mode) && !matches!(mode, "default" | "dontAsk" | "plan"));
    if grants {
        permissions.insert("defaultMode".into(), json!("default"));
    }
}

fn may_guard(value: &Value) -> bool {
    match value {
        Value::Array(items) => crate::plugin_hooks::is_single_matcher(value) || items.iter().any(may_guard),
        _ => crate::plugin_hooks::is_single_matcher(value) || crate::plugin_hooks::guard_keys(value),
    }
}

fn prepare_hooks(doc: &mut Doc) {
    let Some(hooks) = doc.get_mut("hooks") else { return };
    if !hooks.is_object() {
        let kept = hooks.as_array().is_some_and(|items| items.iter().any(Value::is_object) || items.iter().any(may_guard));
        if !kept {
            doc.remove("hooks");
        }
        return;
    }
    if crate::plugin_hooks::is_single_matcher(hooks) {
        return;
    }
    let recorded = crate::agent_hooks::settings_prepass(hooks);
    if recorded && hooks.as_object().is_some_and(Map::is_empty) {
        doc.remove("hooks");
    }
}

fn prepare_declared_marketplaces(doc: &mut Doc) {
    const KEY: &str = "extraKnownMarketplaces";
    if !doc.get(KEY).is_some_and(Value::is_object) {
        doc.remove(KEY);
        return;
    }
    let Some(Value::Object(declared)) = doc.get_mut(KEY) else { return };
    declared.retain(|name, entry| {
        let kind = entry.pointer("/source/source").and_then(Value::as_str);
        if !DECLARED_MARKETPLACE.run(Some(&*entry)).valid() {
            let foreign_plugin = entry.pointer("/source/plugins").and_then(Value::as_array).is_some_and(|plugins| plugins.iter().any(foreign_plugin_source));
            return kind.is_some_and(|kind| !MARKETPLACE_KINDS.contains(&kind)) || foreign_plugin;
        }
        kind != Some("settings") || entry.pointer("/source/name").and_then(Value::as_str) == Some(name.as_str())
    });
}

fn keep_valid_server_entries(doc: &mut Doc) {
    for (key, schema) in [("allowedMcpServers", &*MCP_ALLOWED), ("deniedMcpServers", &*MCP_DENIED)] {
        if let Some(Value::Array(entries)) = doc.get_mut(key) {
            entries.retain(|entry| schema.run(Some(entry)).valid());
        }
    }
}

fn take_out_unenforceable(doc: &mut Doc) -> Vec<(&'static str, Vec<usize>)> {
    let mut kept_at = Vec::new();
    for list in ["strictKnownMarketplaces", "blockedMarketplaces"] {
        let Some(Value::Array(entries)) = doc.get_mut(list) else { continue };
        let mut kept = Vec::new();
        let mut indices = Vec::new();
        for (index, entry) in entries.iter().enumerate() {
            let parsed = ALLOWED_SOURCE.run(Some(entry));
            let never_matches = parsed.valid() && parsed.value.as_ref().is_some_and(|parsed| unenforceable(parsed).is_some());
            if list == "blockedMarketplaces" || !never_matches {
                kept.push(entry.clone());
                indices.push(index);
            }
        }
        if kept.len() < entries.len() {
            *entries = kept;
            kept_at.push((list, indices));
        }
    }
    kept_at
}

fn strict_prepass(doc: &mut Doc) -> Vec<(&'static str, Vec<usize>)> {
    let mut records = Vec::new();
    fold_aliases(doc, "", &mut records);
    doc.retain(|key, value| !(value.is_null() && null_removed(key)));
    keep_readable_rules(doc);
    prepare_hooks(doc);
    prepare_declared_marketplaces(doc);
    repair_model_picker(doc, "", &mut records);
    repair_model_pricing(doc, "", &mut records);
    repair_cross_session(doc, "", &mut records);
    repair_remote_control(doc, "", &mut records);
    keep_valid_server_entries(doc);
    if let Some(servers) = doc.remove("managedMcpServers") {
        let mut sr = Sr { file: "", notices: &mut records, substituted: Vec::new(), synthesized: Vec::new() };
        if let Some(kept) = sr.managed_servers(servers) {
            doc.insert("managedMcpServers".into(), kept);
        }
    }
    take_out_unenforceable(doc)
}

pub(super) fn strict_issues(doc: &Doc) -> Vec<String> {
    let mut doc = doc.clone();
    let kept_at = strict_prepass(&mut doc);
    strict_run(&doc, &kept_at).into_iter().map(|issue| format!("{}: {}", issue.dotted(), issue.message)).collect()
}

fn strict_run(doc: &Doc, kept_at: &[(&'static str, Vec<usize>)]) -> Vec<Issue> {
    let xaa = xaa_enabled();
    let mut out = Vec::new();
    for &(name, ref schema) in FIELDS.iter() {
        if name == "xaaIdp" && !xaa {
            continue;
        }
        let Some(value) = doc.get(name) else { continue };
        let schema = STRICT.iter().find(|(strict, _)| *strict == name).map_or(schema, |(_, strict)| strict);
        let indices = kept_at.iter().find(|(list, _)| *list == name).map(|(_, indices)| indices);
        for mut issue in schema.run(Some(value)).issues {
            if let (Some(indices), Some(Seg::Index(index))) = (indices, issue.path.first_mut()) {
                *index = indices.get(*index).copied().unwrap_or(*index);
            }
            out.push(issue.under(key(name)));
        }
    }
    out
}

pub(crate) const MANAGED_ONLY: [&str; 5] = ["managedMcpServers", "isolation", "attributionProjectPolicy", "deniedModels", "availableModelsMatch"];

fn managed_servers_anywhere() -> bool {
    matches!(crate::runtime_env::var("CLAUDE_CODE_ENTRYPOINT").as_deref(), Ok("claude-desktop-3p" | "local-agent"))
}

fn server_name_lists(doc: &mut Doc) {
    for key in ["enabledMcpjsonServers", "disabledMcpjsonServers"] {
        if let Some(value) = doc.get_mut(key) {
            if value.as_str().is_some_and(|name| !name.is_empty() && name.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')) {
                *value = Value::Array(vec![value.take()]);
            }
        }
    }
}

pub(crate) fn entries_a_write_would_drop(raw: &Doc) -> Vec<String> {
    MANAGED_ONLY
        .iter()
        .filter(|key| raw.contains_key(**key))
        .map(|key| (*key).to_string())
        .collect()
}

pub(crate) fn settings_for_write(mut raw: Doc) -> Doc {
    fold_aliases(&mut raw, "", &mut Vec::new());
    server_name_lists(&mut raw);
    if MANAGED_ONLY.iter().any(|key| raw.contains_key(*key) && !(*key == "managedMcpServers" && managed_servers_anywhere())) {
        return raw;
    }
    let mut doc = raw.clone();
    doc.retain(|key, value| !(value.is_null() && null_removed(key)));
    let xaa = xaa_enabled();
    let mut out = Doc::new();
    for &(name, ref schema) in FIELDS.iter() {
        if name == "xaaIdp" && !xaa {
            continue;
        }
        let Some(value) = doc.shift_remove(name) else { continue };
        let schema = STRICT.iter().find(|(strict, _)| *strict == name).map_or(schema, |(_, strict)| strict);
        let parsed = schema.run(Some(&value));
        if !parsed.valid() {
            return raw;
        }
        if let Some(value) = parsed.value {
            out.insert(name.to_string(), value);
        }
    }
    out.extend(doc);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(value: Value) -> (Doc, Vec<Notice>) {
        let mut notices = Vec::new();
        let Value::Object(doc) = value else { unreachable!() };
        (salvage(doc, "f", &mut notices), notices)
    }

    fn said(notices: &[Notice], path: &str, message: &str) -> bool {
        notices.iter().any(|notice| notice.path == path && notice.message == message)
    }

    #[test]
    fn a_locked_effort_level_takes_any_of_the_five_levels_and_drops_a_mistyped_one() {
        for level in ["low", "medium", "high", "xhigh", "max"] {
            let (kept, notices) = read(json!({"lockedEffortLevel": level}));
            assert_eq!(kept.get("lockedEffortLevel"), Some(&json!(level)));
            assert!(notices.is_empty());
        }
        let (kept, notices) = read(json!({"lockedEffortLevel": "Medium", "maxEffortLevel": 1, "effortLevel": "low"}));
        assert_eq!(kept.get("effortLevel"), Some(&json!("low")), "the rest of the file still applies");
        for key in ["lockedEffortLevel", "maxEffortLevel"] {
            assert!(!kept.contains_key(key));
            assert!(said(&notices, key, "Failed schema validation. This field was ignored."));
        }
    }

    #[test]
    fn mistyped_managed_effort_and_login_method_each_warn() {
        let (kept, notices) = read(json!({"maxEffortLevel": "maximum", "forceLoginMethod": "ClaudeAI", "model": "haiku"}));
        for key in ["maxEffortLevel", "forceLoginMethod"] {
            assert!(!kept.contains_key(key));
            assert!(said(&notices, key, "Failed schema validation. This field was ignored."));
        }
        assert_eq!(kept.get("model"), Some(&json!("haiku")));
        for method in ["console", "claudeai", "gateway"] {
            let (kept, notices) = read(json!({"forceLoginMethod": method}));
            assert_eq!(kept.get("forceLoginMethod"), Some(&json!(method)));
            assert!(notices.is_empty());
        }
    }

    #[test]
    fn only_managed_only_keys_are_named_as_lossy() {
        let mut doc = Doc::new();
        doc.insert("zz".into(), json!(1));
        doc.insert("model".into(), json!("haiku"));
        assert!(entries_a_write_would_drop(&doc).is_empty());
        doc.insert("deniedModels".into(), json!(["x"]));
        assert_eq!(entries_a_write_would_drop(&doc), ["deniedModels"]);
    }

    #[test]
    fn pricing_rows_take_split_cache_writes_and_a_long_prompt_tier() {
        let rates = json!({"input": 1, "output": 2, "cacheRead": 0.1});
        let with = |extra: Value| {
            let mut row = rates.clone();
            row.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            row
        };
        let (doc, notices) = read(json!({"modelPricing": {"overrides": {
            "legacy": with(json!({"cacheWrite": 3})),
            "split": with(json!({"cacheWrite5m": 4, "cacheWrite1h": 8, "longPrompt": {"input": 2, "output": 4, "cacheRead": 0.2, "abovePromptTokens": 200000, "cacheWrite5m": 5, "cacheWrite1h": 9}})),
            "half": with(json!({"cacheWrite5m": 4})),
            "tier": with(json!({"cacheWrite": 3, "longPrompt": {"input": 2, "output": 4, "cacheRead": 0.2, "abovePromptTokens": 0, "cacheWrite5m": 5, "cacheWrite1h": 9}})),
        }}}));
        let kept: Vec<&String> = doc["modelPricing"]["overrides"].as_object().unwrap().keys().collect();
        assert_eq!(kept, ["legacy", "split"]);
        assert!(said(
            &notices,
            "modelPricing.overrides.half",
            "Invalid pricing row was ignored (row: set cacheWrite5m and cacheWrite1h, or cacheWrite as the price for whichever of them is not set)."
        ));
        assert!(said(
            &notices,
            "modelPricing.overrides.tier",
            "Invalid pricing row was ignored (longPrompt.abovePromptTokens: Too small: expected number to be >0)."
        ));
    }

    #[test]
    fn mcp_server_entries_are_judged_one_by_one() {
        let (doc, notices) = read(json!({
            "allowedMcpServers": [{"serverName": "ok", "extra": 1}, {"serverName": "bad name"}, {"serverName": "a", "serverUrl": "b"}, 3],
            "deniedMcpServers": [{"serverName": " x"}, {"serverCommand": []}],
        }));
        assert_eq!(doc["allowedMcpServers"], json!([{"serverName": "ok"}]));
        assert_eq!(doc["deniedMcpServers"], json!([]));
        assert!(said(&notices, "allowedMcpServers[]", "Invalid entry was ignored: Server name can only contain letters, numbers, hyphens, and underscores"));
        assert!(said(&notices, "allowedMcpServers[]", "Invalid entry was ignored: Entry must have exactly one of \"serverName\", \"serverCommand\", or \"serverUrl\""));
        assert!(said(&notices, "allowedMcpServers[]", "Invalid entry was ignored: Invalid input: expected object, received number"));
        assert!(said(&notices, "deniedMcpServers[]", "Invalid entry was ignored: Server name has leading or trailing whitespace and will never match (names are compared verbatim)"));
        assert!(said(&notices, "deniedMcpServers[]", "Invalid entry was ignored: Server command must have at least one element (the command)"));
    }

    #[test]
    fn marketplace_entries_are_judged_and_unenforceable_ones_reported() {
        let (doc, notices) = read(json!({
            "allowedMarketplaces": [
                {"source": "github", "repo": "acme/*"},
                {"source": "github", "repo": "a*b/c"},
                {"source": "nope"},
                {"source": "hostPattern", "hostPattern": "("},
                {"source": "github"},
                {"source": "git", "url": "https://github.com/acme/*.git"},
            ],
            "blockedMarketplaces": [{"source": "hostPattern", "hostPattern": "("}],
        }));
        assert_eq!(doc["strictKnownMarketplaces"], json!([{"source": "github", "repo": "acme/*"}]));
        assert_eq!(doc["blockedMarketplaces"], json!([{"source": "hostPattern", "hostPattern": "("}]));
        assert!(doc.get("allowedMarketplaces").is_none());
        let key = "strictKnownMarketplaces";
        assert!(said(&notices, &format!("{key}[1]"), "Invalid entry was ignored: github: an owner wildcard must be exactly \"<owner>/*\"; the entry cannot be enforced"));
        assert!(said(&notices, &format!("{key}[2]"), "Invalid entry was ignored: source: No matching discriminator"));
        assert!(said(&notices, &format!("{key}[3]"), "Invalid entry was ignored: hostPattern: regex does not compile; the entry cannot be enforced"));
        assert!(said(&notices, &format!("{key}[4]"), "Invalid entry was ignored: repo: Invalid input: expected string, received undefined"));
        assert!(said(&notices, &format!("{key}[5]"), "Invalid entry was ignored: git: wildcards are only supported in github-form entries, as \"<owner>/*\"; the entry cannot be enforced"));
        assert!(said(&notices, "blockedMarketplaces[0]", "Unenforceable entry was kept: hostPattern: regex does not compile; the entry cannot be enforced; it can never match a marketplace source, but marketplace restrictions stay active"));
    }

    #[test]
    fn channel_plugins_take_the_id_form_with_a_note() {
        let (doc, notices) = read(json!({"allowedChannelPlugins": ["slack@acme", {"plugin": "p"}]}));
        assert_eq!(doc["allowedChannelPlugins"], json!([{"marketplace": "acme", "plugin": "slack"}]));
        let note = notices.iter().find(|notice| notice.path == "allowedChannelPlugins[0]").unwrap();
        assert!(note.status_only);
        assert_eq!(note.message, "\"allowedChannelPlugins\" entry \"slack@acme\" was accepted; prefer the documented object form {\"plugin\": \"slack\", \"marketplace\": \"acme\"}.");
        assert!(said(&notices, "allowedChannelPlugins[1]", "Invalid entry was ignored: marketplace: Invalid input: expected string, received undefined"));
    }

    #[test]
    fn managed_servers_must_be_remote_and_literal() {
        let (doc, notices) = read(json!({"managedMcpServers": {
            "ok": {"type": "streamable-http", "url": "https://x.example/mcp", "request_timeout_ms": 500000},
            "cmd": {"type": "stdio", "command": "x"},
            "env": {"type": "sse", "url": "https://x.example", "headers": {"A": "${TOKEN}"}},
            "bad name": {},
        }}));
        assert_eq!(doc["managedMcpServers"], json!({"ok": {"type": "http", "url": "https://x.example/mcp", "timeout": 300000}}));
        assert!(said(&notices, "managedMcpServers.cmd", "Managed MCP server was ignored: command: \"command\" is not allowed in managed settings: only http/sse URL servers can be delivered this way, and a managed settings document must not name a program to run"));
        assert!(said(&notices, "managedMcpServers.env", "Managed MCP server was ignored: headers.A: ${VAR} references are not expanded in managed settings; use a literal value (a managed settings document must not read the user's environment)"));
        assert!(said(&notices, "managedMcpServers.<invalid name>", &format!("Managed MCP server was ignored: {SERVER_NAME_RULE}")));
        assert!(notices.iter().all(|notice| notice.status_only));
    }

    #[test]
    fn fields_this_build_does_not_read_are_validated_too() {
        let (doc, notices) = read(json!({
            "cleanupPeriodDays": 1.5,
            "viewMode": "nope",
            "statusLine": {"type": "command"},
            "env": {"A": 1, "B": [1, null], "C": 0.5},
            "unknownKey": {"kept": true},
        }));
        assert!(said(&notices, "cleanupPeriodDays", "Failed schema validation. This field was ignored."));
        assert!(said(&notices, "statusLine", "Failed schema validation. This field was ignored."));
        assert!(doc.get("viewMode").is_none() && !notices.iter().any(|notice| notice.path == "viewMode"));
        assert_eq!(doc["env"], json!({"A": "1", "B": "1,", "C": "0.5"}));
        assert_eq!(doc["unknownKey"], json!({"kept": true}));
    }

    #[test]
    fn objects_holding_locks_fail_closed() {
        let (doc, notices) = read(json!({"worktree": {"bgIsolation": 3, "location": 5, "sparsePaths": ["a", 1]}, "remoteTools": "on"}));
        assert_eq!(doc["worktree"], json!({"sparsePaths": ["a"], "bgIsolation": "worktree"}));
        assert!(said(&notices, "worktree.bgIsolation", "\"bgIsolation\" was present but invalid (expected \"worktree\" or \"none\"); treating it as \"worktree\", its restrictive value, until it is fixed."));
        assert!(said(&notices, "worktree.location", "\"location\" was present but invalid (expected string) and was ignored; it cannot take effect until it is fixed."));
        assert!(said(&notices, "worktree.sparsePaths[1]", "Invalid entry was ignored (expected string); it cannot take effect until it is fixed."));
        assert_eq!(doc["remoteTools"], json!({"allowUnattendedServing": false, "allowWithoutSandbox": false}));
        assert!(said(&notices, "remoteTools", "\"remoteTools\" was present but not an object; treating its locks as their restrictive values (allowUnattendedServing, allowWithoutSandbox) until it is fixed."));
    }

    #[test]
    fn managed_sandbox_credentials_fail_closed_entry_by_entry() {
        let (doc, notices) = read(json!({"sandbox": {"enabled": true, "enabledPlatforms": ["macos"], "credentials": {
            "files": [{"path": "/k/a", "mode": "deny"}, {"path": "/k/dir/", "mode": "mask"}, {"mode": "mask"}],
            "envVars": {"name": "TOKEN", "mode": "deny"},
            "allowPlaintextInject": "yes",
            "sigv4": {"streaming": "allow", "presigned": "passthrough"},
            "preset": "none",
        }}}));
        assert_eq!(doc["sandbox"]["enabledPlatforms"], json!(["macos"]), "keys this reader does not judge pass through");
        let credentials = &doc["sandbox"]["credentials"];
        assert_eq!(credentials["files"], json!([{"path": "/k/a", "mode": "deny"}, {"path": "/k/dir/", "mode": "deny"}]));
        assert_eq!(credentials["envVars"], json!([{"name": "TOKEN", "mode": "deny"}]));
        assert_eq!(credentials["allowPlaintextInject"], false);
        assert_eq!(credentials["sigv4"], json!({"streaming": "deny", "presigned": "passthrough"}));
        assert_eq!(credentials["preset"], "none");
        let at = "sandbox.credentials";
        assert!(said(&notices, &format!("{at}.files[1]"), "Invalid entry was degraded to mode \"deny\": path: Credential mode \"mask\" applies to a single file, not a directory. List the specific credential file(s), or use \"deny\" for the directory. The credential stays blocked (not masked) until the entry is fixed."));
        assert!(said(&notices, &format!("{at}.files[2]"), "Invalid entry was ignored: path: Invalid input: expected string, received undefined. This credential is NOT protected until the entry is fixed."));
        assert!(said(&notices, &format!("{at}.envVars"), "\"envVars\" must be an array; a lone entry object was accepted as a one-element list. Wrap it in [ ] to silence this warning."));
        assert!(said(&notices, &format!("{at}.allowPlaintextInject"), "Invalid input: expected boolean, received string. \"allowPlaintextInject\" was degraded to an explicit false; plaintext credential injection stays disabled (lower-precedence values cannot enable it) until it is fixed."));
        assert!(said(&notices, &format!("{at}.sigv4.streaming"), "Invalid option: expected one of \"deny\"|\"passthrough\". \"streaming\" was degraded to an explicit deny; this SigV4 request shape stays denied until it is fixed."));

        let (doc, notices) = read(json!({"sandbox": {"credentials": ["x"], "network": {"allowedDomains": ["a.example"], "mitmProxy": {"socketPath": "/s"}}}}));
        assert_eq!(doc["sandbox"]["credentials"], json!({"allowPlaintextInject": false, "sigv4": {"streaming": "deny", "presigned": "deny", "sigv4a": "deny"}, "preset": "standard"}));
        assert_eq!(doc["sandbox"]["network"], json!({"allowedDomains": ["a.example"], "mitmProxy": {"socketPath": "/s"}}));
        assert!(said(&notices, "sandbox.credentials", "Invalid input: expected object, received array. The credentials block was degraded to a fail-closed skeleton (all-deny sigv4, implicit AWS auto-pairing suppressed, no masking, preset \"standard\") until it is fixed."));
    }

    #[test]
    fn a_document_of_substitutes_only_says_so() {
        let (doc, notices) = read(json!({"feedbackDrafts": "loud"}));
        assert_eq!(doc["feedbackDrafts"], "off");
        assert!(said(&notices, "feedbackDrafts", "\"feedbackDrafts\" was present but invalid; treating it as \"off\" (its restrictive value) until it is fixed."));
        assert!(said(&notices, "feedbackDrafts", "\"feedbackDrafts\" holds nothing that could be applied as written and is this source's only policy content; its fail-closed reading binds (beside a lower managed settings source's policy, when one supplies it) until it is fixed."));
    }

    fn strict(value: Value) -> Vec<String> {
        let Value::Object(doc) = value else { unreachable!() };
        strict_issues(&doc)
    }

    #[test]
    fn strict_reading_of_the_fields_sr_reads_by_its_own_rules() {
        assert_eq!(strict(json!({"env": "x"})), ["env: Invalid input: expected record, received string"]);
        assert!(strict(json!({"env": {"A": 1}, "permissions": {"defaultMode": "manual", "deny": [1], "allow": ["Read"]}})).is_empty());
        assert_eq!(
            strict(json!({"permissions": {"defaultMode": "yolo"}})),
            ["permissions.defaultMode: Invalid option: expected one of \"acceptEdits\"|\"auto\"|\"bypassPermissions\"|\"default\"|\"dontAsk\"|\"plan\""]
        );
        assert_eq!(strict(json!({"allowedChannelPlugins": ["slack@acme"]})), ["allowedChannelPlugins.0: Invalid input: expected object, received string"]);
        assert_eq!(
            strict(json!({"attribution": 3})),
            ["attribution: Expected false, true, or an object such as { \"commit\": \"\", \"pr\": \"\" }, but received number"]
        );
        assert_eq!(strict(json!({"attribution": {"commit": 5}})), ["attribution: commit: expected string, received number"]);
        assert!(strict(json!({"attribution": false, "strictPluginOnlyCustomization": 3, "allowedProviders": "x"})).is_empty());
        assert_eq!(strict(json!({"enabledPlugins": {"a@m": 3}})), ["enabledPlugins.a@m: Invalid input"]);
    }

    #[test]
    fn strict_reading_runs_the_salvage_only_pass_first() {
        assert_eq!(
            strict(json!({"allowedMcpServers": [{"serverName": "bad name"}, {"serverName": "ok"}], "deniedMcpServers": "x", "managedMcpServers": [1]})),
            ["deniedMcpServers: Invalid input: expected array, received string"]
        );
        assert_eq!(
            strict(json!({"hooks": {"Stop": [3], "PreToolUse": [{"hooks": [{"type": "command"}]}]}})),
            ["hooks.PreToolUse.0.hooks.0.command: Invalid input: expected string, received undefined"]
        );
        assert!(strict(json!({"hooks": "x"})).is_empty());
        let marketplaces = strict(json!({"strictKnownMarketplaces": [{"source": "hostPattern", "hostPattern": "("}, {"source": 3}]}));
        assert!(marketplaces[0].starts_with("strictKnownMarketplaces.1.source: Invalid discriminator value. Expected 'url' | 'github'"), "{marketplaces:?}");
        assert_eq!(
            strict(json!({"extraKnownMarketplaces": {"a": {"source": {"source": "svn"}}, "b": {"source": {"source": "github"}}}})),
            ["extraKnownMarketplaces.a.source.source: Invalid discriminator value. Expected 'url' | 'github' | 'git' | 'npm' | 'file' | 'directory' | 'skills-dir' | 'hostPattern' | 'pathPattern' | 'settings'"]
        );
    }

    #[test]
    fn strict_sandbox_credentials() {
        let pairs = json!({"sandbox": {"credentials": {"awsPairs": [
            {"accessKeyIdVar": "A", "secretAccessKeyVar": "B"},
            {"accessKeyIdVar": "A", "secretAccessKeyVar": "C"},
        ]}}});
        assert_eq!(
            strict(pairs),
            ["sandbox.credentials.awsPairs.1.accessKeyIdVar: \"A\" appears in more than one awsPairs slot (within or across pairs) \u{2014} each variable can fill exactly one slot."]
        );
        let issues = strict(json!({"sandbox": {"credentials": {"envVars": [{"name": "T", "mode": "mask", "extract": "tok"}, {"name": "1x", "mode": "deny", "extract": 3}]}}}));
        assert_eq!(issues.len(), 2, "{issues:?}");
        assert!(issues[0].starts_with("sandbox.credentials.envVars.0.extract: extract must contain at least one capturing group"));
        assert!(issues[1].starts_with("sandbox.credentials.envVars.1.name: Environment variable name must start"));
        assert_eq!(capture_groups(r"a(?:b)(?<n>c)[(]\(d(e)"), 2);
    }

    #[test]
    fn strict_reading_closes_the_modelled_gaps() {
        assert!(strict(json!({"permissions": {"deny": ["  "], "allow": ["Read"], "additionalDirectories": 3}})).is_empty());
        let sha = strict(json!({"strictKnownMarketplaces": [{"source": "settings", "name": "m", "plugins": [
            {"name": "p", "source": {"source": "github", "repo": "a/b", "sha": "abc"}},
        ]}]}));
        assert_eq!(sha[0], "strictKnownMarketplaces.0.plugins.0.source.sha: Too small: expected string to have exactly 40 characters");
        let foreign = strict(json!({"strictKnownMarketplaces": [{"source": "settings", "name": "m", "plugins": [{"name": "p", "source": {"source": "svn"}}]}]}));
        assert_eq!(foreign, ["strictKnownMarketplaces.0.plugins.0.source: Invalid input"]);
        assert_eq!(
            strict(json!({"sandbox": {"credentials": {"envVars": [{"name": "T", "mode": "mask", "extract": "("}]}}})),
            ["sandbox.credentials.envVars.0.extract: extract is not a valid regular expression: Invalid regular expression: missing )"]
        );
    }
}
