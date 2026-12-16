use std::collections::HashMap;
use std::sync::LazyLock;

use indexmap::IndexMap;
use serde_json::Value;

use super::js::Js;

const NOT_RECOGNIZED: &str = "ignored: not a recognized sub-key \u{2014} check the spelling, or upgrade if it was added in a newer Claude Desktop release";
const NOT_ACCEPTED: &str = "dropped: not an accepted value \u{2014} fix the spelling, or upgrade if this value was added in a newer Claude Desktop release";
const CUTOFF_TIME: &str = "12:00 PM PT";
const NO_REPLACEMENT: &str = "no longer needed \u{2014} safe to remove";
const DOCUMENT_META: [&str; 2] = ["$schemaVersion", "$schema"];
const PROTOTYPE_NAMES: [&str; 12] = [
    "constructor",
    "__proto__",
    "hasOwnProperty",
    "isPrototypeOf",
    "propertyIsEnumerable",
    "toLocaleString",
    "toString",
    "valueOf",
    "__defineGetter__",
    "__defineSetter__",
    "__lookupGetter__",
    "__lookupSetter__",
];

struct Notice {
    path: String,
    replacement: Option<String>,
    effect: String,
    support_ends: Option<String>,
    matcher: Option<String>,
}

struct Key {
    name: String,
    path: Vec<String>,
    target: Option<String>,
    desktop_reader: bool,
    bootstrapable: bool,
    servable: bool,
    legacy: Option<String>,
    notices: Vec<Notice>,
    fail_closed: bool,
    hybrid_scope: Option<String>,
    reject_loopback: bool,
    origin_pinned: bool,
    mcp_url_hygiene: bool,
    marketplace_url_hygiene: bool,
    check_dropped: Option<Value>,
}

struct Schema {
    keys: Vec<Key>,
    index: HashMap<String, usize>,
    retired: Vec<(String, String, String)>,
    refused: Vec<String>,
    clusters: Vec<String>,
    families: Vec<(String, fancy_regex::Regex, Option<fancy_regex::Regex>)>,
    trees: HashMap<String, Value>,
    tool_names: Vec<String>,
    egress_grammar: String,
    tool_permissions: Vec<String>,
    aux: Value,
}

fn text(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_string)
}

static SCHEMA: LazyLock<Schema> = LazyLock::new(|| {
    {
        let asset: Value = serde_json::from_str(&crate::bundled_assets::DESKTOP_SCHEMA.decode()).expect("desktop_schema.json is JSON");
        let strings = |value: &Value| value.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect::<Vec<_>>();
        let keys: Vec<Key> = asset["keys"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|entry| {
                let remote = &entry["remote"];
                Key {
                    name: text(entry, "key").unwrap_or_default(),
                    path: strings(&entry["path"]),
                    target: text(entry, "target"),
                    desktop_reader: strings(&entry["readers"]).iter().any(|reader| reader == "desktop"),
                    bootstrapable: entry["bootstrapable"] == Value::Bool(true),
                    servable: entry["servable"] == Value::Bool(true),
                    legacy: entry.get("legacy").and_then(|legacy| text(legacy, "name")),
                    notices: entry["deprecations"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|notice| Notice {
                            path: text(notice, "path").unwrap_or_default(),
                            replacement: text(notice, "use"),
                            effect: text(notice, "effect").unwrap_or_default(),
                            support_ends: text(notice, "supportEnds"),
                            matcher: text(notice, "match"),
                        })
                        .collect(),
                    fail_closed: entry["failClosed"] == Value::Bool(true),
                    hybrid_scope: text(remote, "hybridScope"),
                    reject_loopback: remote["rejectLoopback"] == Value::Bool(true),
                    origin_pinned: remote["originPinned"] == Value::Bool(true),
                    mcp_url_hygiene: remote["mcpUrlHygiene"] == Value::Bool(true),
                    marketplace_url_hygiene: remote["marketplaceUrlHygiene"] == Value::Bool(true),
                    check_dropped: entry.get("checkDropped").cloned(),
                }
            })
            .collect();
        let index = keys.iter().enumerate().map(|(at, key)| (key.name.clone(), at)).collect();
        let retired = asset["retired"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|row| (text(row, "name").unwrap_or_default(), text(row, "nestedPath").unwrap_or_default(), text(row, "effect").unwrap_or_default()))
            .collect();
        let families = asset["credentialFamilies"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|row| {
                let name = row.get(0)?.as_str()?.to_string();
                let source = js_pattern(row.get(1)?.as_str()?);
                let exact = fancy_regex::Regex::new(&source).ok()?;
                let folded = if row.get(2) == Some(&Value::Bool(true)) { fancy_regex::Regex::new(&format!("(?i){source}")).ok() } else { None };
                Some((name, exact, folded))
            })
            .collect();
        let trees = asset["schemas"].as_object().map(|trees| trees.iter().map(|(key, tree)| (key.clone(), tree.clone())).collect()).unwrap_or_default();
        Schema {
            keys,
            index,
            retired,
            refused: strings(&asset["refused"]),
            clusters: strings(&asset["clusters"]),
            families,
            trees,
            tool_names: strings(&asset["builtinToolNames"]),
            egress_grammar: text(&asset, "egressEntryGrammar").unwrap_or_default(),
            tool_permissions: strings(&asset["toolPermissions"]),
            aux: asset["aux"].clone(),
        }
    }
});

fn schema() -> &'static Schema {
    &SCHEMA
}

fn key(name: &str) -> Option<&'static Key> {
    let schema = schema();
    schema.index.get(name).map(|at| &schema.keys[*at])
}

fn servable() -> impl Iterator<Item = &'static Key> {
    schema().keys.iter().filter(|key| key.servable)
}

fn off_device(key: &Key) -> bool {
    key.servable && key.target.as_deref().is_some_and(|target| target != "desktop")
}

fn served_keys() -> impl Iterator<Item = &'static Key> {
    servable().filter(|key| !off_device(key))
}

fn retired_effect(name: &str) -> Option<&'static str> {
    schema().retired.iter().find(|(retired, nested, _)| {
        retired.eq_ignore_ascii_case(name) || (!nested.is_empty() && nested.eq_ignore_ascii_case(name))
    }).map(|(_, _, effect)| effect.as_str())
}

fn folded(name: &str) -> String {
    name.chars().filter(|c| *c != '-' && *c != '_').collect::<String>().to_lowercase()
}

fn distance(a: &[u16], b: &[u16], cap: usize) -> usize {
    if a == b {
        return 0;
    }
    let over = cap + 1;
    if a.len().abs_diff(b.len()) > cap {
        return over;
    }
    let width = b.len() + 2;
    let (mut before, mut previous, mut current) = (vec![over; width], vec![over; width], vec![over; width]);
    for (column, cell) in previous.iter_mut().enumerate().take(b.len().min(cap) + 1) {
        *cell = column;
    }
    for row in 1..=a.len() {
        let low = row.saturating_sub(cap).max(1);
        let high = b.len().min(row + cap);
        current[low - 1] = if low == 1 { row.min(over) } else { over };
        let mut best = current[low - 1];
        for column in low..=high {
            let mut cell = (previous[column] + 1).min(current[column - 1] + 1).min(previous[column - 1] + usize::from(a[row - 1] != b[column - 1])).min(over);
            if row > 1 && column > 1 && a[row - 1] == b[column - 2] && a[row - 2] == b[column - 1] {
                cell = cell.min(before[column - 2] + 1);
            }
            current[column] = cell;
            best = best.min(cell);
        }
        current[high + 1] = over;
        if best > cap {
            return over;
        }
        std::mem::swap(&mut before, &mut previous);
        std::mem::swap(&mut previous, &mut current);
    }
    previous[b.len()]
}

fn nearest<'a>(name: &str, candidates: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    let wanted: Vec<u16> = folded(name).encode_utf16().collect();
    let candidates: Vec<&str> = candidates.into_iter().collect();
    let mut seen = std::collections::HashSet::new();
    let mut best: Option<(usize, String)> = None;
    for candidate in &candidates {
        let fold = folded(candidate);
        if !seen.insert(fold.clone()) {
            continue;
        }
        let units: Vec<u16> = fold.encode_utf16().collect();
        if units.len().abs_diff(wanted.len()) > 2 {
            continue;
        }
        let gap = distance(&wanted, &units, 2);
        if gap <= 2 && best.as_ref().is_none_or(|(least, _)| gap < *least) {
            best = Some((gap, fold));
        }
    }
    let (_, fold) = best?;
    candidates.into_iter().find(|candidate| folded(candidate) == fold)
}

fn plain(value: &Js) -> Option<&IndexMap<String, Js>> {
    value.as_obj()
}

fn json_string(value: &Js) -> Js {
    let Js::Str(raw) = value else { return value.clone() };
    let parse = |text: &str| serde_json::from_str::<Value>(text).ok().map(|parsed| Js::from_value(&parsed));
    if let Some(parsed) = parse(raw) {
        return parsed;
    }
    static LONE: LazyLock<fancy_regex::Regex> = LazyLock::new(|| fancy_regex::Regex::new(r#"\\(?!["\\/bfnrtu])"#).unwrap());
    let lone = &*LONE;
    let doubled = lone.replace_all(raw, r"\\\\");
    parse(&doubled).unwrap_or_else(|| value.clone())
}

fn js_pattern(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let mut chars = source.chars().peekable();
    let mut in_class = false;
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some('u') => {
                    let code: String = chars.by_ref().take(4).collect();
                    out.push_str(&format!("\\x{{{code}}}"));
                }
                Some('0') => out.push_str("\\x00"),
                Some('/') => out.push('/'),
                Some('d') => out.push_str(if in_class { "0-9" } else { "[0-9]" }),
                Some('w') => out.push_str(if in_class { "A-Za-z0-9_" } else { "[A-Za-z0-9_]" }),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            },
            '[' if !in_class => {
                in_class = true;
                out.push(c);
            }
            ']' if in_class => {
                in_class = false;
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out
}

fn regex_of(value: &Value) -> Option<fancy_regex::Regex> {
    let source = js_pattern(value.get("re")?.as_str()?);
    let flags = value.get("flags").and_then(Value::as_str).unwrap_or("");
    fancy_regex::Regex::new(&if flags.contains('i') { format!("(?i){source}") } else { source }).ok()
}

fn regex_test(value: &Value, text: &str) -> bool {
    regex_of(value).is_some_and(|re| re.is_match(text).unwrap_or(false))
}

fn url(text: &str) -> Option<reqwest::Url> {
    reqwest::Url::parse(text).ok()
}

fn loopback_host(host: &str) -> bool {
    let host = host.to_lowercase();
    let host = host.trim_end_matches('.');
    if host == "localhost" || host.ends_with(".localhost") {
        return true;
    }
    let parts: Vec<&str> = host.split('.').collect();
    if parts.len() == 4 && parts.iter().all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit())) {
        return parts[0] == "127" || parts[0] == "0";
    }
    if let Some(inner) = host.strip_prefix('[').and_then(|rest| rest.strip_suffix(']')) {
        if inner == "::1" || inner == "::" {
            return true;
        }
        let mapped = inner.strip_prefix("::ffff:").or_else(|| inner.strip_prefix("::"));
        if let Some((high, low)) = mapped.and_then(|rest| rest.split_once(':')) {
            let hex = |part: &str| (1..=4).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_hexdigit());
            if hex(high) && hex(low) && !low.contains(':') {
                let first = u32::from_str_radix(high, 16).unwrap_or(0) >> 8;
                return first == 127 || first == 0;
            }
        }
    }
    false
}

fn loopback_name(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "[::1]")
}

fn hostname(parsed: &reqwest::Url) -> String {
    parsed.host_str().unwrap_or("").to_string()
}

fn raw_authority(text: &str) -> Option<String> {
    static WEB: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?i)^(?:https?|wss?):[/\\]*([^/?#]*)").unwrap());
    static ANY: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?i)^[a-z][a-z0-9+.-]*://([^/?#]*)").unwrap());
    let cleaned: String = text.chars().filter(|c| !matches!(c, '\t' | '\n' | '\r')).collect();
    let trimmed = cleaned.trim_matches(|c: char| (c as u32) <= 32);
    let (web, any) = (&*WEB, &*ANY);
    web.captures(trimmed).or_else(|| any.captures(trimmed)).map(|found| found[1].to_string())
}

fn has_userinfo(text: &str) -> bool {
    if raw_authority(text).is_some_and(|authority| authority.contains(['@', '\\'])) {
        return true;
    }
    url(text).is_some_and(|parsed| !parsed.username().is_empty() || parsed.password().is_some_and(|password| !password.is_empty()))
}

fn credential_family(text: &str) -> Option<&'static str> {
    let with_scheme = if raw_authority(text).is_none() { format!("https://{text}") } else { text.to_string() };
    let authority = raw_authority(&with_scheme)?;
    let families = &schema().families;
    if let Some((name, _, _)) = families.iter().find(|(_, exact, _)| exact.is_match(&authority).unwrap_or(false)) {
        return Some(name);
    }
    let host = hostname(&url(&with_scheme)?);
    families.iter().find(|(_, _, folded)| folded.as_ref().is_some_and(|re| re.is_match(&host).unwrap_or(false))).map(|(name, _, _)| name.as_str())
}

fn carries_credential(text: &str) -> bool {
    has_userinfo(text) || credential_family(text).is_some()
}

fn has_query_or_fragment(text: &str) -> bool {
    let text = super::zod::js_trim(text);
    url(text).is_some_and(|parsed| parsed.query().is_some_and(|query| !query.is_empty()) || parsed.fragment().is_some_and(|hash| !hash.is_empty()) || text.ends_with(['?', '#']))
}

fn insecure_url(text: &str) -> bool {
    url(text).is_none_or(|parsed| parsed.scheme() != "https" || loopback_host(&hostname(&parsed)))
}

#[derive(Clone)]
struct Issue {
    path: Vec<String>,
    code: &'static str,
    message: String,
    values: usize,
    regex: bool,
    discriminator: bool,
    soft: bool,
    errors: Vec<Vec<Issue>>,
}

impl Issue {
    fn new(path: &[String], code: &'static str, message: impl Into<String>) -> Self {
        Issue { path: path.to_vec(), code, message: message.into(), values: 0, regex: false, discriminator: false, soft: false, errors: Vec::new() }
    }

    fn typed(path: &[String], node: &Value, expected: &str, value: &Js) -> Self {
        let message = own_error(&node["err"], value).unwrap_or_else(|| format!("Invalid input: expected {expected}, received {}", received(value)));
        Issue::new(path, "invalid_type", message)
    }

    fn check(path: &[String], code: &'static str, message: String) -> Self {
        let mut issue = Issue::new(path, code, message);
        issue.soft = true;
        issue
    }

    fn render(&self) -> String {
        let at = if self.path.is_empty() { ".".to_string() } else { self.path.join(".") };
        if self.code == "custom" || self.regex {
            return format!("{at}: {}", self.message);
        }
        let code = match self.code {
            "invalid_value" if self.values == 1 => "invalid_literal",
            "invalid_value" => "invalid_enum_value",
            "invalid_format" => "invalid_string",
            "invalid_union" if self.discriminator => "invalid_union_discriminator",
            code => code,
        };
        format!("{at}: {code}")
    }

    fn line(&self) -> String {
        let at = if self.path.is_empty() { ".".to_string() } else { self.path.join(".") };
        format!("{at}: {}", self.message)
    }
}

fn received(value: &Js) -> String {
    match value {
        Js::Num(n) if !n.is_finite() => super::js::number(*n),
        other => other.kind().to_string(),
    }
}

fn primitive(value: &Js) -> String {
    match value {
        Js::Str(text) => format!("\"{text}\""),
        other => other.key_string(),
    }
}

fn own_error(spec: &Value, input: &Js) -> Option<String> {
    if let Some(text) = spec.as_str() {
        return Some(text.to_string());
    }
    if spec["fn"] != "unlisted_tokens" {
        return None;
    }
    let env = &spec["env"];
    let items = input.as_arr().map(Vec::as_slice).unwrap_or(&[]);
    if let (Some(empty), true) = (env["empty"].as_str(), items.is_empty()) {
        return Some(empty.to_string());
    }
    let long = env["long"].as_u64().unwrap_or(0) as usize;
    let keep = env["keep"].as_u64().unwrap_or(0) as usize;
    let fits = |item: &str| {
        if env.get("pattern").is_some() {
            regex_test(&env["pattern"], item)
        } else {
            env["allowed"].as_array().into_iter().flatten().any(|allowed| allowed.as_str() == Some(item))
        }
    };
    let listed: Vec<String> = items
        .iter()
        .map(|item| item.as_str().unwrap_or(""))
        .filter(|item| !fits(item))
        .take(5)
        .map(|item| {
            let units: Vec<u16> = item.encode_utf16().collect();
            if units.len() > long { format!("{}\u{2026}", String::from_utf16_lossy(&units[..keep])) } else { item.to_string() }
        })
        .collect();
    Some(format!("{}{}{}", env["before"].as_str().unwrap_or(""), listed.join(", "), env["after"].as_str().unwrap_or("")))
}

#[derive(Default)]
struct Run {
    issues: Vec<Issue>,
}

impl Run {
    fn aborted_since(&self, mark: usize) -> bool {
        self.issues[mark..].iter().any(|issue| !issue.soft)
    }
}

enum Applied {
    Value(Js),
    Refused(String),
    Unported,
}

fn env<'a>(node: &'a Value, name: &str) -> &'a Value {
    &node["env"][name]
}

fn first_env(node: &Value) -> &Value {
    node["env"].as_object().and_then(|env| env.values().next()).unwrap_or(&Value::Null)
}

fn flag(node: &Value, name: &str) -> bool {
    env(node, name) == &Value::Bool(true)
}

fn listed(node: &Value, name: &str, value: &Js) -> bool {
    env(node, name).as_array().into_iter().flatten().any(|item| Js::from_value(item) == *value)
}

fn record_of(pairs: impl IntoIterator<Item = (String, Js)>) -> Js {
    Js::Obj(pairs.into_iter().collect())
}

fn transform(node: &Value, value: Js) -> Applied {
    let Some(name) = node["fn"].as_str() else { return Applied::Unported };
    let out = match name {
        "https_default" => match &value {
            Js::Str(raw) => {
                static SCHEME: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?i)^[a-z][a-z0-9+.-]*://").unwrap());
                let scheme = &*SCHEME;
                let trimmed = super::zod::js_trim(raw);
                if !trimmed.is_empty() && !flag(node, "allowHttp") && !scheme.is_match(trimmed) { Js::Str(format!("https://{trimmed}")) } else { Js::Str(trimmed.to_string()) }
            }
            _ => value,
        },
        "drop_undefined" => match value {
            Js::Arr(items) => Js::Arr(items.into_iter().filter(|item| !item.is_undefined()).collect()),
            other => other,
        },
        "drop_null" => match value {
            Js::Arr(items) => Js::Arr(items.into_iter().filter(|item| *item != Js::Null).collect()),
            other => other,
        },
        "to_lower" => match value {
            Js::Str(raw) => Js::Str(raw.to_lowercase()),
            other => other,
        },
        "numeric_string" => match &value {
            Js::Str(raw) if !super::zod::js_trim(raw).is_empty() => Js::Num(super::zod::string_to_number(raw)),
            _ => value,
        },
        "strip_v" => match value {
            Js::Str(raw) => Js::Str(raw.strip_prefix(['v', 'V']).map(str::to_string).unwrap_or(raw)),
            other => other,
        },
        "trim_lower" => match value {
            Js::Str(raw) => Js::Str(super::zod::js_trim(&raw).to_lowercase()),
            other => other,
        },
        "blank_to_undefined" => match &value {
            Js::Str(raw) if super::zod::js_trim(raw).is_empty() => Js::Undefined,
            _ => value,
        },
        "null_or_blank_to_undefined" => match &value {
            Js::Null => Js::Undefined,
            Js::Str(raw) if super::zod::js_trim(raw).is_empty() => Js::Undefined,
            _ => value,
        },
        "path_entries" => match value {
            Js::Arr(items) => Js::Arr(items.into_iter().map(|item| if let Js::Str(path) = item { record_of([("path".to_string(), Js::Str(path))]) } else { item }).collect()),
            other => other,
        },
        "tool_permission_or_blocked" => {
            if value.is_undefined() || listed(node, "yb", &value) {
                value
            } else {
                Js::Str("blocked".into())
            }
        }
        "bool_string" => match value.as_str() {
            Some("true") => Js::Bool(true),
            Some("false") => Js::Bool(false),
            _ => value,
        },
        "enabled_string" => match &value {
            Js::Bool(true) => Js::Str("enabled".into()),
            Js::Bool(false) => Js::Str("disabled".into()),
            Js::Str(raw) if raw == "true" => Js::Str("enabled".into()),
            Js::Str(raw) if raw == "false" => Js::Str("disabled".into()),
            _ => value,
        },
        "split_whitespace" => match value {
            Js::Str(raw) => {
                static SPACE: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"\s+").unwrap());
                Js::Arr(SPACE.split(&raw).map(|part| Js::Str(part.to_string())).collect())
            }
            other => other,
        },
        "join_space" | "join_comma" => match value {
            Js::Arr(items) => Js::Str(items.iter().map(Js::key_string).collect::<Vec<_>>().join(if name == "join_space" { " " } else { "," })),
            other => other,
        },
        "split_comma" => match value {
            Js::Str(raw) => Js::Arr(raw.split(',').map(super::zod::js_trim).filter(|part| !part.is_empty()).map(|part| Js::Str(part.to_string())).collect()),
            other => other,
        },
        "dcr_mode" => record_of([("mode".to_string(), Js::Str("dcr".into()))]),
        "byo_mode" | "oauth_mode" => match value {
            Js::Obj(mut fields) => {
                let byo = name == "byo_mode" || ["scope", "appendOfflineAccess", "additionalRedirectReferrerHosts"].iter().any(|field| fields.get(*field).is_some_and(|value| !value.is_undefined()));
                if byo {
                    fields.insert("mode".into(), Js::Str("byo".into()));
                    Js::Obj(fields)
                } else {
                    record_of([("mode".to_string(), Js::Str("dcr".into()))])
                }
            }
            other => other,
        },
        "url_origin" => match value.as_str().and_then(url) {
            Some(parsed) => Js::Str(parsed.origin().ascii_serialization()),
            None => return Applied::Refused("must use https with a non-loopback host".into()),
        },
        "org_plugin_settings_legacy" => org_plugin_settings(value),
        "lenient_tool_policy" => match value {
            Js::Obj(fields) => Js::Obj(fields.into_iter().map(|(name, permission)| (name, if listed(node, "yb", &permission) { permission } else { Js::Str("blocked".into()) })).collect()),
            Js::Arr(items) => Js::Obj(items.into_iter().enumerate().map(|(at, permission)| (at.to_string(), if listed(node, "yb", &permission) { permission } else { Js::Str("blocked".into()) })).collect()),
            other => other,
        },
        "mcp_entry_legacy" => mcp_entry_legacy(value),
        "mcp_authority_host" => match value {
            Js::Obj(mut fields) if fields.get("authorityHost") == Some(&Js::Null) => {
                fields.shift_remove("authorityHost");
                Js::Obj(fields)
            }
            // `MCP_ENTRY_AUTHORITY_HOST`: a GCC High authority becomes `azureCloud`.
            Js::Obj(mut fields) if fields.get("server").and_then(Js::as_str) == Some("microsoft365") && fields.get("authorityHost").is_some_and(|host| !host.is_undefined()) => {
                let host = fields.shift_remove("authorityHost").unwrap_or(Js::Undefined);
                if fields.get("azureCloud").is_none_or(Js::is_undefined) && host.as_str().is_some_and(|host| host.contains("login.microsoftonline.us")) {
                    fields.insert("azureCloud".into(), Js::Str("us-gov-high".into()));
                }
                Js::Obj(fields)
            }
            other => other,
        },
        "mcp_oauth_clean" => mcp_oauth_clean(value),
        "mcp_as_selection" => match value {
            Js::Obj(mut fields) if fields.get("mode").and_then(Js::as_str) != Some("dcr") => {
                let selection = as_selection(&fields);
                fields.insert("asSelection".into(), selection);
                Js::Obj(fields)
            }
            other => other,
        },
        "code_branch" => match &value {
            Js::Str(raw) => {
                let trimmed = super::zod::js_trim(raw);
                let branch = trimmed.strip_prefix("refs/heads/").unwrap_or(trimmed);
                if !branch_name(branch) {
                    return Applied::Refused("Branch names can only use letters, numbers, and . _ / -".into());
                }
                Js::Str(branch.to_string())
            }
            _ => value,
        },
        "code_repository_url" => match value.as_str().map(repository_url) {
            Some(Ok(address)) => Js::Str(address),
            Some(Err(refused)) => return Applied::Refused(refused),
            None => value,
        },
        "marketplace_unpinned_available" => match value {
            Js::Obj(mut fields) => {
                let preference = fields.get("installationPreference").filter(|preference| !matches!(preference, Js::Undefined | Js::Null)).and_then(Js::as_str).unwrap_or("available").to_string();
                let pinned = if fields.get("source").and_then(Js::as_str) == Some("url") {
                    fields.get("manifestSha256").is_some_and(|sha| !sha.is_undefined())
                } else {
                    let pin = fields.get("ref").and_then(Js::as_str).unwrap_or("");
                    pin.len() == 40 && pin.bytes().all(|b| b.is_ascii_hexdigit())
                };
                if preference != "available" && !pinned {
                    fields.insert("installationPreference".into(), Js::Str("available".into()));
                }
                Js::Obj(fields)
            }
            other => other,
        },
        "disabled_builtin_tools" => match value {
            Js::Arr(items) => {
                let mut seen = Vec::<String>::new();
                for item in items.iter().filter_map(Js::as_str) {
                    let name = canonical_rule(item).to_string();
                    if !seen.contains(&name) {
                        seen.push(name);
                    }
                }
                Js::Arr(seen.into_iter().map(Js::Str).collect())
            }
            other => other,
        },
        "builtin_tool_policy" => match ask_session_to_ask(value) {
            Js::Obj(fields) => {
                let mut out: IndexMap<String, Js> = IndexMap::new();
                for (name, policy) in fields {
                    let canonical = canonical_rule(&name);
                    if parse_rule(canonical).is_none() {
                        continue;
                    }
                    let wanted = if policy.as_str() == Some("allow") { "allow" } else { "ask" };
                    let kept = if out.get(canonical).and_then(Js::as_str) == Some("ask") { "ask" } else { wanted };
                    out.insert(canonical.to_string(), Js::Str(kept.into()));
                }
                Js::Obj(out)
            }
            other => other,
        },
        "egress_hosts" => match value {
            Js::Arr(items) => Js::Arr(items.into_iter().filter(|item| item.as_str().is_some_and(|entry| egress_entry(entry).is_some())).collect()),
            other => other,
        },
        "browser_sites" => match value {
            Js::Arr(items) => {
                let list = env(node, "e").as_str().unwrap_or("");
                Js::Arr(items.into_iter().filter(|item| site_verdict(list, item).is_none_or(|(kind, _)| kind != "drop")).collect())
            }
            other => other,
        },
        _ => return Applied::Unported,
    };
    Applied::Value(out)
}

fn org_plugin_settings(value: Js) -> Js {
    let value = org_plugin_ask(value);
    match &value {
        Js::Obj(_) => super::check::org_plugin_settings_list(&value).unwrap_or(value),
        _ => value,
    }
}

fn org_plugin_ask(value: Js) -> Js {
    let ask = |permission: &Js| if permission.as_str() == Some("ask-session") { Js::Str("ask".into()) } else { permission.clone() };
    match value {
        Js::Arr(entries) => Js::Arr(
            entries
                .into_iter()
                .map(|entry| match entry {
                    Js::Obj(mut fields) => {
                        if let Some(Js::Arr(tools)) = fields.get_mut("tools") {
                            for tool in tools.iter_mut() {
                                if let Js::Obj(tool) = tool {
                                    if let Some(permission) = tool.get_mut("permission") {
                                        *permission = ask(permission);
                                    }
                                }
                            }
                        }
                        Js::Obj(fields)
                    }
                    other => other,
                })
                .collect(),
        ),
        Js::Obj(mut fields) => {
            if let Some(Js::Obj(servers)) = fields.get_mut("mcpServers") {
                for server in servers.values_mut() {
                    if let Js::Obj(server) = server {
                        if let Some(Js::Obj(policy)) = server.get_mut("toolPolicy") {
                            for permission in policy.values_mut() {
                                *permission = ask(permission);
                            }
                        }
                    }
                }
            }
            Js::Obj(fields)
        }
        other => other,
    }
}

fn ask_session_to_ask(value: Js) -> Js {
    match value {
        Js::Obj(fields) => Js::Obj(fields.into_iter().map(|(name, policy)| (name, if policy.as_str() == Some("ask-session") { Js::Str("ask".into()) } else { policy })).collect()),
        other => other,
    }
}

fn mcp_entry_legacy(value: Js) -> Js {
    let Js::Obj(mut entry) = value else { return value };
    let set = |entry: &IndexMap<String, Js>, member: &str| entry.get(member).is_some_and(|value| !value.is_undefined());
    if entry.get("source").and_then(Js::as_str).is_some_and(|source| matches!(source, "managed" | "org-plugin" | "user")) {
        entry.shift_remove("source");
    }
    if let Some(policy) = entry.get_mut("toolPolicy") {
        if plain(policy).is_some_and(|policy| policy.values().any(|permission| permission.as_str() == Some("ask-session"))) {
            *policy = ask_session_to_ask(std::mem::replace(policy, Js::Undefined));
        }
    }
    if entry.get("transport").and_then(Js::as_str) == Some("builtin") && set(&entry, "server") {
        entry.shift_remove("transport");
    }
    if set(&entry, "server") {
        if entry.get("scope").is_some_and(|scope| *scope == Js::Null || scope.as_str().is_some_and(|scope| super::zod::js_trim(scope).is_empty())) {
            entry.shift_remove("scope");
        }
        if entry.get("scopes") == Some(&Js::Null) {
            entry.shift_remove("scopes");
        }
        let server = entry.get("server").and_then(Js::as_str);
        if matches!(server, Some("microsoft365" | "github")) && entry.get("scopes").and_then(string_list).is_some() {
            let joined = entry.shift_remove("scopes").as_ref().and_then(string_list).unwrap_or_default().join(" ");
            if !set(&entry, "scope") && !joined.is_empty() {
                entry.insert("scope".into(), Js::Str(joined));
            }
        }
        return Js::Obj(entry);
    }
    let remote = |entry: &IndexMap<String, Js>| !set(entry, "server") && !matches!(entry.get("transport").and_then(Js::as_str), Some("stdio" | "policy-only"));
    if remote(&entry) && matches!(entry.get("oauth"), Some(Js::Num(_) | Js::Str(_))) {
        if entry.shift_remove("oauth").is_some_and(|oauth| oauth.truthy()) {
            entry.insert("oauth".into(), Js::Bool(true));
        }
    }
    if remote(&entry) {
        if let Some(Js::Obj(oauth)) = entry.get("oauth") {
            if oauth.get("scopes").is_some_and(|scopes| !matches!(scopes, Js::Undefined | Js::Null)) || matches!(oauth.get("scope"), Some(Js::Arr(_))) {
                let folded = oauth_scopes(oauth.clone());
                entry.insert("oauth".into(), folded);
            }
        }
    }
    if !set(&entry, "server") && entry.get("transport").is_none_or(|transport| matches!(transport, Js::Undefined | Js::Null)) {
        entry.insert("transport".into(), Js::Str("http".into()));
    }
    Js::Obj(entry)
}

fn string_list(value: &Js) -> Option<Vec<String>> {
    value.as_arr()?.iter().map(|item| item.as_str().map(str::to_string)).collect()
}

fn oauth_scopes(mut oauth: IndexMap<String, Js>) -> Js {
    let scopes = oauth.shift_remove("scopes").unwrap_or(Js::Undefined);
    if let Some(list) = oauth.get("scope").and_then(string_list) {
        oauth.insert("scope".into(), Js::Str(list.join(" ")));
    }
    let scope_set = oauth.get("scope").is_some_and(|scope| !matches!(scope, Js::Undefined | Js::Null) && !scope.as_str().is_some_and(|scope| super::zod::js_trim(scope).is_empty()));
    if scope_set || matches!(scopes, Js::Undefined | Js::Null) {
        return Js::Obj(oauth);
    }
    if let Some(list) = string_list(&scopes) {
        let joined = list.join(" ");
        if !super::zod::js_trim(&joined).is_empty() {
            oauth.insert("scope".into(), Js::Str(joined));
        }
        return Js::Obj(oauth);
    }
    let member = if matches!(scopes, Js::Arr(_)) { "scopes" } else { "scope" };
    oauth.insert(member.into(), scopes);
    Js::Obj(oauth)
}

fn mcp_oauth_clean(value: Js) -> Js {
    let fields: IndexMap<String, Js> = match value {
        Js::Obj(fields) => fields,
        Js::Arr(items) => items.into_iter().enumerate().map(|(at, item)| (at.to_string(), item)).collect(),
        Js::Bool(false) | Js::Null | Js::Undefined => return Js::Undefined,
        other => return other,
    };
    let mut out: IndexMap<String, Js> = fields.into_iter().filter(|(_, member)| !matches!(member, Js::Null | Js::Undefined)).collect();
    out.shift_remove("asSelection");
    for member in ["scope", "additionalRedirectReferrerHosts"] {
        if out.get(member).and_then(Js::as_str).is_some_and(|text| super::zod::js_trim(text).is_empty()) {
            out.shift_remove(member);
        }
    }
    Js::Obj(out)
}

fn as_selection(oauth: &IndexMap<String, Js>) -> Js {
    let get = |member: &str| oauth.get(member).cloned().unwrap_or(Js::Undefined);
    let mut out = IndexMap::new();
    if get("tenantId").truthy() {
        out.insert("via".into(), Js::Str("tenant".into()));
        out.insert("tenantId".into(), get("tenantId"));
    } else if get("authorizationServer").truthy() && js_length(&get("authorizationServer")) > 0 {
        out.insert("via".into(), Js::Str("issuer".into()));
        out.insert("authorizationServer".into(), get("authorizationServer"));
    } else if get("authorizationUrl").truthy() && get("tokenUrl").truthy() {
        out.insert("via".into(), Js::Str("explicit".into()));
        out.insert("authorizationUrl".into(), get("authorizationUrl"));
        out.insert("tokenUrl".into(), get("tokenUrl"));
    } else {
        out.insert("via".into(), Js::Str("prm".into()));
    }
    Js::Obj(out)
}

fn as_selection_urls(oauth: &Js) -> Vec<String> {
    if oauth.is_undefined() || oauth.get("mode").as_str() == Some("dcr") {
        return Vec::new();
    }
    let selection = oauth.get("asSelection");
    let text = |member: &str| selection.get(member).as_str().map(str::to_string);
    match selection.get("via").as_str() {
        Some("issuer") => selection.get("authorizationServer").as_arr().into_iter().flatten().filter_map(|server| server.as_str().map(str::to_string)).collect(),
        Some("explicit") => [text("authorizationUrl"), text("tokenUrl")].into_iter().flatten().collect(),
        _ => Vec::new(),
    }
}

fn branch_name(branch: &str) -> bool {
    static NAME: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._/-]{0,199}$").unwrap());
    let full = format!("refs/heads/{branch}");
    let sha = branch.len() == 40 && branch.bytes().all(|b| b.is_ascii_hexdigit());
    branch != "HEAD"
        && !branch.ends_with('.')
        && !sha
        && !branch.starts_with("refs/")
        && NAME.is_match(&full)
        && !full.contains("..")
        && !full.contains("/-")
        && branch.split('/').all(|part| !part.is_empty() && !part.starts_with('.') && !part.ends_with(".lock"))
}

fn repository_url(text: &str) -> Result<String, String> {
    const LIMIT: usize = 2048;
    let too_long = || format!("Must be at most {LIMIT} characters");
    if !text.get(..8).is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://")) {
        return Err("Must be an https:// address".into());
    }
    if super::zod::utf16_len(text) > LIMIT {
        return Err(too_long());
    }
    let Some(parsed) = url(text) else { return Err("Not a valid URL".into()) };
    if text.contains(['?', '#']) {
        return Err("Must not carry a query string or fragment".into());
    }
    let path = parsed.path().trim_end_matches('/');
    if path.is_empty() {
        return Err("Must name a repository after the host".into());
    }
    static ESCAPE: LazyLock<fancy_regex::Regex> = LazyLock::new(|| fancy_regex::Regex::new(r"%(?!20)").unwrap());
    if ESCAPE.is_match(path).unwrap_or(false) {
        return Err("The path may hold no percent-escape but %20".into());
    }
    let host = match parsed.port() {
        Some(port) => format!("{}:{port}", hostname(&parsed)),
        None => hostname(&parsed),
    };
    let address = format!("https://{host}{path}");
    static PLAIN: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^https://[^@?#\s]+$").unwrap());
    if !PLAIN.is_match(&address) {
        return Err("The path must not hold an @".into());
    }
    if super::zod::utf16_len(&address) > LIMIT {
        return Err(too_long());
    }
    static OWNER_REPO: LazyLock<fancy_regex::Regex> = LazyLock::new(|| fancy_regex::Regex::new(r"https?://[^/]+/([^/]+/[^/]+?)(?:\.git)?$").unwrap());
    static PART: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,99}/[A-Za-z0-9][A-Za-z0-9._-]{0,99}$").unwrap());
    if let Some(owner_repo) = OWNER_REPO.captures(&address).ok().flatten().and_then(|found| found.get(1)).map(|found| found.as_str().to_string()) {
        if format!("/{owner_repo}") != path.strip_suffix(".git").unwrap_or(path) {
            return Err("An owner/repo may only be the whole path".into());
        }
        if !PART.is_match(&owner_repo) {
            return Err("A two-part path is an owner and a repository: letters, numbers and . _ - (100 characters each), starting with a letter or number".into());
        }
    }
    Ok(address)
}

const BARE_ONLY: [&str; 2] = ["WebSearch", "WebFetch"];
const PATH_FAMILIES: [(&str, [&str; 3]); 2] = [("Read", ["Read", "Grep", "Glob"]), ("Edit", ["Edit", "Write", "NotebookEdit"])];
const SCOPED_AS_WRITTEN: [&str; 3] = ["Bash", "Task", "Skill"];
const WEB_FETCH_SCOPE: &str = "a scoped entry reaches Code sessions only, never Cowork; allow specific hosts with the egress host settings (coworkEgressAllowedHosts), one list for Cowork and Code";

fn tool_names() -> &'static [String] {
    &schema().tool_names
}

struct RuleGrammar {
    builtin: regex::Regex,
    any: regex::Regex,
}

fn rule_grammar() -> &'static RuleGrammar {
    static GRAMMAR: LazyLock<RuleGrammar> = LazyLock::new(|| {
        let scoped: Vec<String> = tool_names().iter().filter(|name| !BARE_ONLY.contains(&name.as_str())).map(|name| regex::escape(name)).collect();
        let content = r"\((\S[^\r\n]*)\)";
        RuleGrammar {
            builtin: regex::Regex::new(&format!("^(?:({})(?:{content})?|({}))$", scoped.join("|"), BARE_ONLY.join("|"))).unwrap(),
            any: regex::Regex::new(&format!(r"^([^\s()]+)(?:{content})?$")).unwrap(),
        }
    });
    &GRAMMAR
}

fn tool_named(name: &str) -> Option<&'static str> {
    let lower = name.to_lowercase();
    tool_names().iter().find(|tool| tool.to_lowercase() == lower).map(String::as_str)
}

fn rule_segments(rule: &str) -> Vec<String> {
    let chars: Vec<char> = rule.chars().collect();
    let closing = |at: usize, depth: usize| -> Option<usize> {
        let end = chars[at + 1..].iter().position(|c| *c == chars[at]).map(|offset| at + 1 + offset)?;
        let mut depth = depth;
        for c in &chars[at + 1..end] {
            match c {
                '(' => depth += 1,
                ')' if depth > 0 => depth -= 1,
                ',' if depth == 0 => return None,
                _ => {}
            }
        }
        Some(end)
    };
    let (mut out, mut depth, mut current, mut at) = (Vec::new(), 0usize, String::new(), 0);
    while at < chars.len() {
        let c = chars[at];
        match c {
            '"' | '\'' => {
                if let Some(end) = closing(at, depth) {
                    current.extend(&chars[at..=end]);
                    at = end + 1;
                    continue;
                }
            }
            '(' => depth += 1,
            ')' if depth > 0 => depth -= 1,
            ',' if depth == 0 => {
                out.push(std::mem::take(&mut current));
                at += 1;
                continue;
            }
            _ => {}
        }
        current.push(c);
        at += 1;
    }
    out.push(current);
    out
}

fn parse_rule(rule: &str) -> Option<(String, Option<String>)> {
    let found = rule_grammar().builtin.captures(rule)?;
    if rule_segments(rule).len() > 1 {
        return None;
    }
    if let Some(bare) = found.get(3) {
        return Some((bare.as_str().to_string(), None));
    }
    Some((found.get(1)?.as_str().to_string(), found.get(2).map(|content| content.as_str().to_string())))
}

fn canonical_rule(rule: &str) -> &str {
    let Some(found) = rule_grammar().any.captures(rule) else { return rule };
    let tool = found.get(1).map_or("", |tool| tool.as_str());
    if tool_named(tool) != Some(tool) {
        return rule;
    }
    match found.get(2).map(|content| content.as_str()) {
        Some("*") => &rule[..tool.len()],
        Some("**") if tool == "Bash" => &rule[..tool.len()],
        _ => rule,
    }
}

fn rule_warning(rule: &str) -> Option<String> {
    if let Some((tool, content)) = parse_rule(rule) {
        let content = content?;
        if canonical_rule(rule) != rule {
            return Some(format!("\"({content})\" means every call; it is applied as the bare name \"{tool}\""));
        }
        static FIELD: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^[a-z_][a-z0-9_]+:").unwrap());
        if FIELD.is_match(&content) {
            return None;
        }
        if let Some((family, members)) = PATH_FAMILIES.iter().find(|(family, members)| *family != tool && members.contains(&tool.as_str())) {
            return Some(format!("Claude Code matches file-path patterns only on {family}(\u{2026}) rules, which cover {}; use \"{family}({content})\"", members.join("/")));
        }
        if !PATH_FAMILIES.iter().any(|(family, _)| *family == tool) && !SCOPED_AS_WRITTEN.contains(&tool.as_str()) {
            return Some(format!("{tool} matches rule content only in Claude Code's {tool}(<field>:<pattern>) form; use the bare name \"{tool}\" to cover every call"));
        }
        return None;
    }
    if rule_segments(rule).len() > 1 {
        return Some("looks like several rules joined by commas; use one entry per rule".into());
    }
    let Some(found) = rule_grammar().any.captures(rule) else { return Some("malformed rule; expected Tool or Tool(pattern) on one line".into()) };
    let written = found.get(1).map_or("", |tool| tool.as_str());
    let tool = tool_named(written)?;
    if tool != written {
        return Some(format!("tool names are case-sensitive; use \"{tool}\""));
    }
    Some(if tool == "WebFetch" { format!("{tool} takes the bare name only \u{2014} {WEB_FETCH_SCOPE}") } else { format!("{tool} takes the bare name only") })
}

fn egress_entry(entry: &str) -> Option<(String, Option<u32>)> {
    let (mut host, mut port) = (entry, None);
    if let Some(at) = entry.rfind(':') {
        let digits = &entry[at + 1..];
        if digits.is_empty() || digits.len() > 5 || digits.starts_with('0') || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let number: u32 = digits.parse().ok()?;
        if number > 65535 {
            return None;
        }
        port = Some(number);
        host = &entry[..at];
    }
    if host == "*" {
        return port.is_none().then(|| ("*".to_string(), None));
    }
    static NAME: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?i)^[a-z0-9_-]+(?:\.[a-z0-9_-]+)*$").unwrap());
    let bare = host.strip_prefix("*.").unwrap_or(host);
    if host != "localhost" && !(NAME.is_match(bare) && bare.contains('.')) {
        return None;
    }
    Some((host.to_lowercase(), port))
}

fn site_verdict(list: &str, entry: &Js) -> Option<(&'static str, String)> {
    let Some(text) = entry.as_str().filter(|text| !text.is_empty()) else { return Some(("drop", "dropped: entries must be non-empty strings".into())) };
    if list == "allowed" && text == "*" {
        return Some(("drop", "dropped: set builtinBrowserDefaultDomainPolicy to \"allow\" to let Claude open every site".into()));
    }
    match egress_entry(text) {
        None => Some(("unknown", format!("matches nothing as written: must be {}", schema().egress_grammar))),
        Some((host, _)) if host == "localhost" => Some(("unknown", "matches nothing: localhost dev servers are never blocked in the built-in browser".into())),
        Some(_) => None,
    }
}

fn refinement(node: &Value, value: &Js, path: &[String], run: &mut Run) -> Option<bool> {
    let text = value.as_str().unwrap_or("");
    Some(match node["fn"].as_str()? {
        "url_protocol" => url(text).is_some_and(|parsed| {
            let host = hostname(&parsed);
            match parsed.scheme() {
                "https" => !flag(node, "rejectLoopback") || !loopback_host(&host),
                "http" => flag(node, "allowHttp") || (flag(node, "allowLoopbackHttp") && loopback_name(&host)),
                _ => false,
            }
        }),
        "no_userinfo" => !has_userinfo(text),
        "no_credential_in_authority" => credential_family(text).is_none(),
        "no_query_fragment" => !flag(node, "rejectQueryAndFragment") || !has_query_or_fragment(text),
        "matches" => regex_test(first_env(node), text),
        "every_matches" | "nonempty_every_matches" => {
            let items = value.as_arr().map(Vec::as_slice).unwrap_or(&[]);
            (node["fn"] == "every_matches" || !items.is_empty()) && items.iter().all(|item| regex_test(first_env(node), item.as_str().unwrap_or("")))
        }
        "every_in" => value.as_arr().into_iter().flatten().all(|item| first_env(node).as_array().into_iter().flatten().any(|allowed| Js::from_value(allowed) == *item)),
        "tool_permission" => listed(node, "yb", value),
        "unique_names" => {
            let items = value.as_arr().map(Vec::as_slice).unwrap_or(&[]);
            let names: std::collections::HashSet<String> = items.iter().map(|item| item.get("name").to_json()).collect();
            names.len() == items.len()
        }
        "credential_helper_pairing" => {
            let kind = match value.get("credentialKind") {
                Js::Undefined | Js::Null => "anonymous".to_string(),
                kind => kind.key_string(),
            };
            (kind == "credentialHelper") == !value.get("credentialHelper").is_undefined()
        }
        "local_absolute_path" => {
            let env = &node["env"];
            if text != super::zod::js_trim(text) || text.starts_with('~') || regex_test(&env["Db"], text) || regex_test(&env["xb"], text) {
                return Some(false);
            }
            let slashed = text.replace('\\', "/");
            !(slashed.starts_with("//") || slashed.starts_with("/??/") || regex_test(&env["Aa"], &slashed)) && (slashed.starts_with('/') || windows_root(&slashed))
        }
        "command_path" => {
            let env = &node["env"];
            if text.is_empty() || text != super::zod::js_trim(text) || text.starts_with('~') {
                return Some(false);
            }
            if regex_test(&env["Pb"], text) {
                return Some(true);
            }
            let slashed = text.replace('\\', "/");
            !(slashed.starts_with("//") || regex_test(&env["Rb"], &slashed) || regex_test(&env["Aa"], &slashed)) && (slashed.starts_with('/') || windows_root(&slashed))
        }
        "azure_cloud_client_id" => {
            let cloud = value.get("azureCloud");
            if !cloud.is_undefined() && cloud.as_str() != Some("global") && !value.get("clientId").truthy() {
                add_issue(run, path, "clientId", "clientId is required when azureCloud is a US Government cloud");
            }
            true
        }
        "web_search_provider" => {
            let provider = value.get("provider");
            if provider.as_str() == Some("custom") && !value.get("customUrl").truthy() {
                add_issue(run, path, "customUrl", "customUrl is required when provider is custom");
            }
            if provider.as_str() != Some("custom") && !non_empty_object(value.get("headers")) && !value.get("headersHelper").truthy() {
                add_issue(run, path, "headers", &format!("headers or headersHelper is required for provider \"{}\"", provider.key_string()));
            }
            true
        }
        "mcp_byo_oauth" => {
            if value.get("mode").as_str() == Some("byo") {
                byo_oauth_issues(node, value, path, run);
            }
            true
        }
        "one_web_search" => value.as_arr().into_iter().flatten().filter(|entry| !entry.get("server").is_undefined() && entry.get("server").as_str() == Some("websearch")).count() <= 1,
        "guid" => value.as_str().is_some_and(guid),
        "import_endpoint_triple" => {
            let [address, issuer, client] = ["url", "oauthIssuer", "oauthClientId"].map(|member| value.get(member).truthy());
            !(address || issuer || client) || (address && issuer && client)
        }
        _ => return None,
    })
}

fn add_issue(run: &mut Run, path: &[String], member: &str, message: &str) {
    let mut issue = Issue::check(path, "custom", message.to_string());
    issue.path.push(member.to_string());
    run.issues.push(issue);
}

fn non_empty_object(value: &Js) -> bool {
    match value {
        Js::Obj(fields) => !fields.is_empty(),
        Js::Arr(items) => !items.is_empty(),
        _ => false,
    }
}

fn js_length(value: &Js) -> usize {
    match value {
        Js::Arr(items) => items.len(),
        Js::Str(text) => super::zod::utf16_len(text),
        _ => 0,
    }
}

fn guid(text: &str) -> bool {
    static GUID: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$").unwrap());
    GUID.is_match(text)
}

fn byo_oauth_issues(node: &Value, oauth: &Js, path: &[String], run: &mut Run) {
    let set = |member: &str| oauth.get(member).truthy();
    let tenant = oauth.get("tenantId");
    if oauth.get("authFlow").as_str() == Some("broker") {
        if !tenant.truthy() {
            add_issue(run, path, "tenantId", "tenantId is required when authFlow is \"broker\" (OS-brokered sign-in targets the tenant-specific Entra authority of the registered app)");
        }
        if !tenant.is_undefined() && listed(node, "Fo", tenant) {
            add_issue(run, path, "tenantId", "authFlow \"broker\" needs a tenant GUID \u{2014} the \"common\"/\"organizations\"/\"consumers\" aliases are not a tenant the OS broker can sign in against");
        }
    }
    if tenant.truthy() && !set("scope") {
        add_issue(run, path, "scope", "scope is required when tenantId is set (a tenant-pinned app must state its resource scopes explicitly; include offline_access if silent refresh is needed)");
    }
    let servers = js_length(oauth.get("authorizationServer"));
    if !set("clientId") && (set("clientSecret") || set("clientSecretHelper") || tenant.truthy() || set("callbackHost") || !oauth.get("callbackPort").is_undefined() || set("authFlow") || servers > 0) {
        add_issue(run, path, "clientId", "clientId is required when clientSecret/clientSecretHelper/tenantId/callbackHost/callbackPort/authFlow/authorizationServer is set (only scope/appendOfflineAccess/additionalRedirectReferrerHosts can be configured without a pre-registered client)");
    }
    if set("authorizationUrl") != set("tokenUrl") {
        add_issue(run, path, if set("authorizationUrl") { "tokenUrl" } else { "authorizationUrl" }, "both authorizationUrl and tokenUrl are required when either is set (explicit endpoints replace .well-known discovery as a pair)");
    }
    if (set("authorizationUrl") || set("tokenUrl")) && !set("clientId") {
        add_issue(run, path, "clientId", "clientId is required when authorizationUrl/tokenUrl are set (dynamic client registration never runs against manually-configured endpoints)");
    }
    if (set("clientSecret") || set("clientSecretHelper")) && servers == 0 {
        add_issue(run, path, "authorizationServer", "authorizationServer is required when a client secret is configured (for a Google client use [\"https://accounts.google.com\"]; for mcp.box.com, [\"https://api.box.com\"])");
    }
}

fn windows_root(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'/'
}

fn number_of(value: &Value) -> f64 {
    value.as_f64().unwrap_or(f64::NAN)
}

fn literal(value: &Value) -> Js {
    if value.get("undefined") == Some(&Value::Bool(true)) {
        Js::Undefined
    } else {
        Js::from_value(value)
    }
}

fn check_message(check: &Value, input: &Js, fallback: impl FnOnce() -> String) -> String {
    own_error(&check["msg"], input).unwrap_or_else(fallback)
}

fn size_message(code: &str, origin: &str, relation: &str, bound: f64) -> String {
    let unit = match origin {
        "string" => Some("characters"),
        "array" => Some("items"),
        _ => None,
    };
    let (word, bound) = (if code == "too_big" { "Too big" } else { "Too small" }, super::js::number(bound));
    match unit {
        Some(unit) => format!("{word}: expected {origin} to have {relation}{bound} {unit}"),
        None => format!("{word}: expected {origin} to be {relation}{bound}"),
    }
}

fn parse(node: &Value, value: Js, path: &mut Vec<String>, run: &mut Run) -> Js {
    let mark = run.issues.len();
    let out = parse_node(node, value, path, run);
    if !matches!(node["k"].as_str(), Some("string" | "number" | "array" | "object" | "record")) {
        for check in node["checks"].as_array().into_iter().flatten() {
            if run.aborted_since(mark) {
                break;
            }
            refine(check, &out, path, run);
        }
    }
    out
}

fn parse_node(node: &Value, value: Js, path: &mut Vec<String>, run: &mut Run) -> Js {
    let kind = node["k"].as_str().unwrap_or("");
    match kind {
        "optional" if value.is_undefined() => Js::Undefined,
        "nullable" if value == Js::Null => Js::Null,
        "default" if value.is_undefined() => literal(&node["v"]),
        "prefault" if value.is_undefined() => parse(&node["inner"], literal(&node["v"]), path, run),
        "optional" | "nullable" | "default" | "prefault" | "readonly" => parse(&node["inner"], value, path, run),
        "catch" => {
            let mark = run.issues.len();
            let out = parse(&node["inner"], value, path, run);
            if run.issues.len() > mark {
                run.issues.truncate(mark);
                literal(&node["v"])
            } else {
                out
            }
        }
        "pipe" => {
            let input = &node["in"];
            if input["k"] == "transform" {
                return match transform(input, value.clone()) {
                    Applied::Value(out) => parse(&node["out"], out, path, run),
                    Applied::Refused(message) => {
                        run.issues.push(Issue::new(path, "custom", message));
                        value
                    }
                    Applied::Unported => value,
                };
            }
            let mark = run.issues.len();
            let out = parse(input, value, path, run);
            if run.issues.len() > mark {
                return out;
            }
            parse(&node["out"], out, path, run)
        }
        "transform" => match transform(node, value.clone()) {
            Applied::Value(out) => out,
            Applied::Refused(message) => {
                run.issues.push(Issue::new(path, "custom", message));
                value
            }
            Applied::Unported => value,
        },
        "string" => {
            let value = if node["coerce"] == Value::Bool(true) { Js::Str(value.key_string()) } else { value };
            let Js::Str(mut raw) = value else {
                run.issues.push(Issue::typed(path, node, "string", &value));
                return value;
            };
            let mark = run.issues.len();
            for check in node["checks"].as_array().into_iter().flatten() {
                if run.aborted_since(mark) {
                    break;
                }
                let length = super::zod::utf16_len(&raw) as f64;
                let bound = number_of(&check["v"]);
                let input = Js::Str(raw.clone());
                let failed = |code: &'static str, fallback: &dyn Fn() -> String| Issue::check(path, code, check_message(check, &input, fallback));
                match check["c"].as_str().unwrap_or("") {
                    "trim" => raw = super::zod::js_trim(&raw).to_string(),
                    "toLowerCase" => raw = raw.to_lowercase(),
                    "min" if length < bound => run.issues.push(failed("too_small", &|| size_message("too_small", "string", ">=", bound))),
                    "max" if length > bound => run.issues.push(failed("too_big", &|| size_message("too_big", "string", "<=", bound))),
                    "length" if length != bound => {
                        let code = if length < bound { "too_small" } else { "too_big" };
                        run.issues.push(failed(code, &|| size_message(code, "string", "exactly ", bound)));
                    }
                    "regex" if !regex_test(&check["v"], &raw) => {
                        let source = check["v"]["re"].as_str().unwrap_or("");
                        let flags = check["v"]["flags"].as_str().unwrap_or("");
                        let mut issue = failed("invalid_format", &|| format!("Invalid string: must match pattern /{source}/{flags}"));
                        issue.regex = true;
                        run.issues.push(issue);
                    }
                    "url" if url(&raw).is_none() => run.issues.push(failed("invalid_format", &|| "Invalid URL".into())),
                    "guid" if !guid(&raw) => run.issues.push(failed("invalid_format", &|| "Invalid GUID".into())),
                    "refine" | "superRefine" => refine(check, &input, path, run),
                    _ => {}
                }
            }
            Js::Str(raw)
        }
        "number" => {
            let value = if node["coerce"] == Value::Bool(true) { Js::Num(super::zod::to_number(&value)) } else { value };
            let number = match value {
                Js::Num(n) if n.is_finite() => n,
                _ => {
                    run.issues.push(Issue::typed(path, node, "number", &value));
                    return value;
                }
            };
            let input = Js::Num(number);
            let mark = run.issues.len();
            for check in node["checks"].as_array().into_iter().flatten() {
                if run.aborted_since(mark) {
                    break;
                }
                let bound = number_of(&check["v"]);
                let (code, origin, relation, bound) = match check["c"].as_str().unwrap_or("") {
                    "int" if number.fract() != 0.0 => ("invalid_type", "int", "", 0.0),
                    "int" if number.abs() > 9007199254740991.0 => (if number > 0.0 { "too_big" } else { "too_small" }, "int", if number > 0.0 { "<=" } else { ">=" }, 9007199254740991.0_f64.copysign(number)),
                    "gte" | "min" if number < bound => ("too_small", "number", ">=", bound),
                    "gt" if number <= bound => ("too_small", "number", ">", bound),
                    "positive" if number <= 0.0 => ("too_small", "number", ">", 0.0),
                    "nonnegative" if number < 0.0 => ("too_small", "number", ">=", 0.0),
                    "lte" | "max" if number > bound => ("too_big", "number", "<=", bound),
                    "lt" if number >= bound => ("too_big", "number", "<", bound),
                    _ => continue,
                };
                let message = check_message(check, &input, || if code == "invalid_type" { "Invalid input: expected int, received number".into() } else { size_message(code, origin, relation, bound) });
                let mut issue = Issue::new(path, code, message);
                issue.soft = code != "invalid_type";
                run.issues.push(issue);
            }
            Js::Num(number)
        }
        "boolean" => {
            if !matches!(value, Js::Bool(_)) {
                run.issues.push(Issue::typed(path, node, "boolean", &value));
            }
            value
        }
        "never" => {
            run.issues.push(Issue::typed(path, node, "never", &value));
            value
        }
        "enum" | "literal" => {
            let values: Vec<Js> = node["values"].as_array().into_iter().flatten().map(literal).collect();
            if !values.contains(&value) {
                let message = own_error(&node["err"], &value).unwrap_or_else(|| match values.as_slice() {
                    [only] => format!("Invalid input: expected {}", primitive(only)),
                    _ => format!("Invalid option: expected one of {}", values.iter().map(primitive).collect::<Vec<_>>().join("|")),
                });
                let mut issue = Issue::new(path, "invalid_value", message);
                issue.values = values.len();
                run.issues.push(issue);
            }
            value
        }
        "object" => {
            let Some(fields) = plain(&value) else {
                run.issues.push(Issue::typed(path, node, "object", &value));
                return value;
            };
            let mark = run.issues.len();
            let shape = node["shape"].as_object();
            let mut out = IndexMap::new();
            for (name, child) in shape.into_iter().flatten() {
                let given = fields.get(name).cloned().unwrap_or(Js::Undefined);
                let present = fields.contains_key(name);
                path.push(name.clone());
                let parsed = parse(child, given, path, run);
                path.pop();
                if present || !parsed.is_undefined() {
                    out.insert(name.clone(), parsed);
                }
            }
            let unknown: Vec<&String> = fields.keys().filter(|name| shape.is_none_or(|shape| !shape.contains_key(*name))).collect();
            match node["mode"].as_str() {
                Some("strict") if !unknown.is_empty() => {
                    let names: Vec<String> = unknown.iter().map(|name| format!("\"{name}\"")).collect();
                    let plural = if names.len() > 1 { "s" } else { "" };
                    run.issues.push(Issue::new(path, "unrecognized_keys", format!("Unrecognized key{plural}: {}", names.join(", "))));
                }
                Some("passthrough") => {
                    for name in unknown {
                        out.insert(name.clone(), fields[name].clone());
                    }
                }
                _ => {}
            }
            let out = Js::Obj(out);
            for check in node["checks"].as_array().into_iter().flatten() {
                if run.aborted_since(mark) {
                    break;
                }
                refine(check, &out, path, run);
            }
            out
        }
        "array" => {
            let Js::Arr(items) = value else {
                run.issues.push(Issue::typed(path, node, "array", &value));
                return value;
            };
            let mark = run.issues.len();
            let mut out = Vec::with_capacity(items.len());
            for (at, item) in items.into_iter().enumerate() {
                path.push(at.to_string());
                out.push(parse(&node["el"], item, path, run));
                path.pop();
            }
            let out = Js::Arr(out);
            let length = out.as_arr().map_or(0, Vec::len) as f64;
            for check in node["checks"].as_array().into_iter().flatten() {
                if run.aborted_since(mark) {
                    break;
                }
                let bound = number_of(&check["v"]);
                let (code, relation) = match check["c"].as_str().unwrap_or("") {
                    "min" if length < bound => ("too_small", ">="),
                    "max" if length > bound => ("too_big", "<="),
                    "refine" | "superRefine" => {
                        refine(check, &out, path, run);
                        continue;
                    }
                    _ => continue,
                };
                run.issues.push(Issue::check(path, code, check_message(check, &out, || size_message(code, "array", relation, bound))));
            }
            out
        }
        "record" => {
            let Some(fields) = plain(&value) else {
                run.issues.push(Issue::typed(path, node, "record", &value));
                return value;
            };
            let mark = run.issues.len();
            let mut out = IndexMap::new();
            for (name, child) in fields {
                let mut probe = Run::default();
                parse(&node["key"], Js::Str(name.clone()), &mut path.clone(), &mut probe);
                if !probe.issues.is_empty() {
                    let mut issue = Issue::new(path, "invalid_key", "Invalid key in record");
                    issue.path.push(name.clone());
                    run.issues.push(issue);
                    continue;
                }
                path.push(name.clone());
                out.insert(name.clone(), parse(&node["val"], child.clone(), path, run));
                path.pop();
            }
            let out = Js::Obj(out);
            for check in node["checks"].as_array().into_iter().flatten() {
                if run.aborted_since(mark) {
                    break;
                }
                refine(check, &out, path, run);
            }
            out
        }
        "union" => union(node, value, path, run),
        "custom" => {
            if let Some(false) = refinement(node, &value, path, run) {
                run.issues.push(Issue::check(path, "custom", "Invalid input".into()));
            }
            value
        }
        _ => value,
    }
}

fn refine(check: &Value, value: &Js, path: &[String], run: &mut Run) {
    if !matches!(check["c"].as_str(), Some("refine" | "superRefine")) {
        return;
    }
    if let Some(false) = refinement(check, value, path, run) {
        let mut issue = Issue::check(path, "custom", check_message(check, value, || "Invalid input".into()));
        issue.path.extend(check["path"].as_array().into_iter().flatten().map(|member| Js::from_value(member).key_string()));
        run.issues.push(issue);
    }
}

fn tag_values(option: &Value, tag: &str) -> Vec<Js> {
    let mut node = option;
    loop {
        match node["k"].as_str() {
            Some("optional" | "nullable" | "default" | "prefault" | "catch" | "readonly") => node = &node["inner"],
            Some("pipe") => node = if node["out"]["k"] == "transform" { &node["in"] } else { &node["out"] },
            _ => break,
        }
    }
    let mut field = &node["shape"][tag];
    loop {
        match field["k"].as_str() {
            Some("optional" | "nullable" | "default" | "readonly") => field = &field["inner"],
            Some("enum" | "literal") => return field["values"].as_array().into_iter().flatten().map(literal).collect(),
            _ => return Vec::new(),
        }
    }
}

fn union(node: &Value, value: Js, path: &mut Vec<String>, run: &mut Run) -> Js {
    let options = node["options"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    if let Some(tag) = node["disc"].as_str() {
        let Some(fields) = plain(&value) else {
            run.issues.push(Issue::typed(path, node, "object", &value));
            return value;
        };
        let given = fields.get(tag).cloned().unwrap_or(Js::Undefined);
        return match options.iter().find(|option| tag_values(option, tag).contains(&given)) {
            Some(option) => parse(option, value, path, run),
            None => {
                let mut issue = Issue::new(path, "invalid_union", "Invalid input");
                issue.path.push(tag.to_string());
                issue.discriminator = true;
                run.issues.push(issue);
                value
            }
        };
    }
    let mut results = Vec::new();
    for option in options {
        let mut attempt = Run::default();
        let out = parse(option, value.clone(), &mut path.clone(), &mut attempt);
        if attempt.issues.is_empty() {
            return out;
        }
        results.push((out, attempt));
    }
    let unaborted: Vec<usize> = (0..results.len()).filter(|at| !results[*at].1.aborted_since(0)).collect();
    if let [only] = unaborted.as_slice() {
        let (out, attempt) = results.swap_remove(*only);
        run.issues.extend(attempt.issues);
        return out;
    }
    let mut issue = Issue::new(path, "invalid_union", "Invalid input");
    issue.errors = results.into_iter().map(|(_, attempt)| attempt.issues).collect();
    run.issues.push(issue);
    value
}

fn unwrapped(node: &Value) -> &Value {
    let mut node = node;
    loop {
        match node["k"].as_str() {
            Some("optional" | "nullable" | "default" | "prefault" | "catch" | "readonly") => node = &node["inner"],
            Some("pipe") => node = if node["out"]["k"] == "transform" { &node["in"] } else { &node["out"] },
            _ => return node,
        }
    }
}

fn member_path(base: &str, name: &str) -> String {
    static PLAIN: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^[\w$ .:/@+-]{0,48}$").unwrap());
    static IDENT: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^[A-Za-z_$][\w$]*$").unwrap());
    let (plain, ident) = (&*PLAIN, &*IDENT);
    if !plain.is_match(name) || name.chars().any(|c| !c.is_ascii()) {
        format!("{base}[<{}-character name>]", super::zod::utf16_len(name))
    } else if ident.is_match(name) {
        if base.is_empty() { name.to_string() } else { format!("{base}.{name}") }
    } else {
        format!("{base}[{}]", super::js::quote(name))
    }
}

type Reports = Vec<(String, String, &'static str)>;

fn written_node<'a>(node: &'a Value, value: &Js, mut report: Option<(&str, bool, &mut Reports)>) -> Option<(&'a Value, Js)> {
    let mut node = node;
    let mut value = value.clone();
    loop {
        match node["k"].as_str() {
            Some("pipe") => {
                if node["in"]["k"] == "transform" {
                    match transform(&node["in"], value) {
                        Applied::Value(out) => value = out,
                        _ => return None,
                    }
                    node = &node["out"];
                } else {
                    node = &node["in"];
                }
            }
            Some("catch") => {
                let inner = &node["inner"];
                if let Some((at, member, out)) = report.take() {
                    let blank = member && value.as_str().is_some_and(|text| super::zod::js_trim(text).is_empty());
                    let mut run = Run::default();
                    parse(inner, value.clone(), &mut Vec::new(), &mut run);
                    if !blank && !run.issues.is_empty() {
                        let kind = if matches!(accepted_shape(inner)["k"].as_str(), Some("enum" | "literal")) { "unknown" } else { "drop" };
                        out.push((at.to_string(), format!("{at} {NOT_ACCEPTED}"), kind));
                        return None;
                    }
                    return written_node(inner, &value, Some((at, member, out)));
                }
                node = inner;
            }
            Some("optional" | "nullable" | "default" | "prefault" | "readonly") => node = &node["inner"],
            _ => return Some((node, value)),
        }
    }
}

fn accepted_shape(node: &Value) -> &Value {
    let mut node = node;
    loop {
        node = match node["k"].as_str() {
            Some("pipe") => if node["in"]["k"] == "transform" { &node["out"] } else { &node["in"] },
            Some("catch" | "optional" | "nullable" | "default" | "prefault" | "readonly") => &node["inner"],
            _ => return node,
        };
    }
}

fn union_arm<'a>(node: &'a Value, value: &Js) -> Option<&'a Value> {
    let options = node["options"].as_array()?;
    let parses = |option: &&Value| {
        let mut run = Run::default();
        parse(option, value.clone(), &mut Vec::new(), &mut run);
        run.issues.is_empty()
    };
    if let Some(option) = options.iter().find(parses) {
        return Some(option);
    }
    plain(value)?;
    let mut scored: Vec<(usize, &Value)> = options.iter().filter_map(|option| arm_score(option, value).map(|score| (score, option))).collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0));
    match scored.as_slice() {
        [(_, only)] => Some(only),
        [(best, arm), (next, _), ..] if best > next => Some(arm),
        _ => None,
    }
}

fn arm_score(option: &Value, value: &Js) -> Option<usize> {
    let (node, written) = written_node(option, value, None)?;
    if node["k"] == "union" {
        return node["options"].as_array()?.iter().filter_map(|inner| arm_score(inner, &written)).max();
    }
    if node["k"] != "object" {
        return None;
    }
    let mut matched = 0;
    for (name, child) in node["shape"].as_object()? {
        let given = written.get(name);
        let Some((leaf, _)) = written_node(child, given, None) else { continue };
        if !matches!(leaf["k"].as_str(), Some("enum" | "literal")) {
            continue;
        }
        let values: Vec<Js> = leaf["values"].as_array().into_iter().flatten().map(literal).collect();
        if given.is_undefined() {
            let mut run = Run::default();
            parse(child, Js::Undefined, &mut Vec::new(), &mut run);
            if !run.issues.is_empty() {
                return None;
            }
        } else if values.contains(given) {
            matched += 1;
        } else {
            return None;
        }
    }
    Some(matched)
}

fn unread(path: &str, node: &Value, value: &Js, values: bool, member: bool, out: &mut Reports) {
    let report = if values { Some((path, member, &mut *out)) } else { None };
    let Some((node, written)) = written_node(node, value, report) else { return };
    match node["k"].as_str() {
        Some("union") => {
            if let Some(arm) = union_arm(node, &written) {
                unread(path, arm, &written, values, false, out);
            }
        }
        Some("object") => {
            let Some(fields) = plain(&written) else { return };
            let open = node["mode"] == "passthrough" || node.get("catchall").is_some_and(|catchall| catchall["k"] != "never");
            for (name, child) in fields {
                match node["shape"].get(name) {
                    None if !open && !child.is_undefined() => {
                        let at = member_path(path, name);
                        out.push((at.clone(), format!("{at} {NOT_RECOGNIZED}"), "unknown"));
                    }
                    Some(shape) if !child.is_undefined() && *child != Js::Null => unread(&member_path(path, name), shape, child, values, true, out),
                    _ => {}
                }
            }
        }
        Some("array") => {
            for (at, item) in written.as_arr().into_iter().flatten().enumerate() {
                if !item.is_undefined() && *item != Js::Null {
                    unread(&format!("{path}[{at}]"), &node["el"], item, values, false, out);
                }
            }
        }
        Some("record") => {
            for (name, child) in plain(&written).into_iter().flatten() {
                if !child.is_undefined() && *child != Js::Null {
                    unread(&member_path(path, name), &node["val"], child, values, false, out);
                }
            }
        }
        _ => {}
    }
}

fn member_names(node: &Value, out: &mut Vec<String>) {
    match node["k"].as_str() {
        Some("object") => {
            for (name, child) in node["shape"].as_object().into_iter().flatten() {
                out.push(name.clone());
                member_names(child, out);
            }
        }
        Some("pipe") => member_names(if node["in"]["k"] == "transform" { &node["out"] } else { &node["in"] }, out),
        Some("optional" | "nullable" | "default" | "prefault" | "catch" | "readonly") => member_names(&node["inner"], out),
        Some("array") => member_names(&node["el"], out),
        Some("record") => member_names(&node["val"], out),
        Some("union") => {
            for option in node["options"].as_array().into_iter().flatten() {
                member_names(option, out);
            }
        }
        _ => {}
    }
}

fn path_segments(path: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut chars = path.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '.' => out.push(std::mem::take(&mut current)),
            '[' => {
                if !current.is_empty() {
                    out.push(std::mem::take(&mut current));
                }
                let mut inside = String::new();
                for c in chars.by_ref() {
                    if c == ']' {
                        break;
                    }
                    inside.push(c);
                }
                let segment = serde_json::from_str::<String>(&inside).unwrap_or(inside);
                out.push(segment);
                if chars.peek() == Some(&'.') {
                    chars.next();
                }
            }
            _ => current.push(c),
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

fn get_path<'a>(value: &'a Js, segments: &[String]) -> &'a Js {
    static UNDEFINED: Js = Js::Undefined;
    let mut at = value;
    for segment in segments {
        at = match at {
            Js::Obj(fields) => fields.get(segment).unwrap_or(&UNDEFINED),
            Js::Arr(items) => segment.parse::<usize>().ok().and_then(|index| items.get(index)).unwrap_or(&UNDEFINED),
            _ => &UNDEFINED,
        };
    }
    at
}

fn remove_path(value: &mut Js, segments: &[String]) {
    let Some((last, parents)) = segments.split_last() else { return };
    let mut at = value;
    for segment in parents {
        at = match at {
            Js::Obj(fields) => match fields.get_mut(segment) {
                Some(next) => next,
                None => return,
            },
            Js::Arr(items) => match segment.parse::<usize>().ok().and_then(|index| items.get_mut(index)) {
                Some(next) => next,
                None => return,
            },
            _ => return,
        };
    }
    if let Js::Obj(fields) = at {
        fields.shift_remove(last);
    }
}

fn set_path(value: &mut Js, segments: &[String], written: Js) {
    let Some((last, parents)) = segments.split_last() else { return };
    let mut at = value;
    for segment in parents {
        at = match at {
            Js::Obj(fields) => fields.entry(segment.clone()).or_insert_with(|| Js::Obj(IndexMap::new())),
            Js::Arr(items) => match segment.parse::<usize>().ok().and_then(|index| items.get_mut(index)) {
                Some(next) => next,
                None => return,
            },
            _ => return,
        };
    }
    if let Js::Obj(fields) = at {
        fields.insert(last.clone(), written);
    }
}

fn to_boolean(value: &Js) -> Option<bool> {
    match value {
        Js::Bool(flag) => Some(*flag),
        Js::Num(n) if *n == 1.0 => Some(true),
        Js::Num(n) if *n == 0.0 => Some(false),
        Js::Str(raw) => match raw.trim().replace('\r', "").to_lowercase().as_str() {
            "true" | "1" => Some(true),
            "false" | "0" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn entry_count(value: &Js) -> i64 {
    match value {
        Js::Arr(items) => items.len() as i64,
        Js::Obj(fields) => fields.len() as i64,
        _ => -1,
    }
}

struct Invalid {
    message: String,
    drop: Option<&'static str>,
}

fn parse_key(key: &Key, raw: &Js, out: &mut IndexMap<String, Js>, findings: &mut Vec<Invalid>) {
    if matches!(raw, Js::Undefined | Js::Null) || raw.as_str() == Some("") {
        return;
    }
    let Some(tree) = schema().trees.get(&key.name) else { return };
    let name = &key.name;
    let shape = unwrapped(tree);
    if shape["k"] == "boolean" {
        match to_boolean(raw) {
            Some(flag) => {
                out.insert(name.clone(), Js::Bool(flag));
            }
            None => findings.push(Invalid { message: format!("Managed config \"{name}\" is not a valid boolean"), drop: None }),
        }
        return;
    }
    let value = if matches!(shape["k"].as_str(), Some("string" | "enum")) { raw.clone() } else { json_string(raw) };
    let mut run = Run::default();
    let parsed = parse(tree, value.clone(), &mut Vec::new(), &mut run);
    let success = run.issues.is_empty();
    if success {
        if !parsed.is_undefined() {
            out.insert(name.clone(), parsed.clone());
        }
    } else {
        let rendered: Vec<String> = run.issues.iter().map(Issue::render).collect();
        findings.push(Invalid { message: format!("Failed to parse managed config \"{name}\": {}", rendered.join("; ")), drop: None });
    }
    // `reportUnread`, reporting dropped values only where the key has no
    // `checkDropped` of its own.
    let mut unknown = Vec::new();
    unread(name, tree, &value, success && key.check_dropped.is_none(), false, &mut unknown);
    for (_, message, drop) in unknown {
        findings.push(Invalid { message, drop: Some(drop) });
    }
    if let Some(check) = &key.check_dropped {
        check_dropped(check, tree, &value, &mut |message, drop| findings.push(Invalid { message, drop: Some(drop) }));
    }
    let given = entry_count(&value);
    if success && key.fail_closed && given > 0 && matches!(value, Js::Arr(_)) == matches!(parsed, Js::Arr(_)) && entry_count(&parsed) == 0 {
        findings.push(Invalid { message: format!("Failed to parse managed config \"{name}\": none of its {given} entries could be read"), drop: None });
    }
}

type Report<'a> = dyn FnMut(String, &'static str) + 'a;

fn safe_parse(node: &Value, value: &Js) -> Result<Js, Vec<Issue>> {
    let mut run = Run::default();
    let out = parse(node, value.clone(), &mut Vec::new(), &mut run);
    if run.issues.is_empty() { Ok(out) } else { Err(run.issues) }
}

fn entry_schema(tree: &Value) -> &Value {
    let mut node = unwrapped(tree);
    if node["k"] == "array" {
        node = &node["el"];
    }
    while matches!(node["k"].as_str(), Some("catch" | "nullable")) {
        node = &node["inner"];
    }
    node
}

fn joined(issues: &[Issue]) -> String {
    issues.iter().map(Issue::line).collect::<Vec<_>>().join("; ")
}

fn type_name(value: &Js) -> &'static str {
    match value {
        Js::Undefined => "undefined",
        Js::Bool(_) => "boolean",
        Js::Num(_) => "number",
        Js::Str(_) => "string",
        Js::Null | Js::Arr(_) | Js::Obj(_) => "object",
    }
}

fn check_dropped(check: &Value, tree: &Value, value: &Js, report: &mut Report) {
    match check["fn"].as_str().unwrap_or("") {
        "disabled_builtin_tools" => {
            for (at, entry) in value.as_arr().into_iter().flatten().enumerate() {
                let Some(rule) = entry.as_str() else {
                    let got = match entry {
                        Js::Null => "null",
                        Js::Arr(_) => "array",
                        other => type_name(other),
                    };
                    report(format!("disabledBuiltinTools[{at}] dropped: entries must be strings (got {got})"), "drop");
                    continue;
                };
                let bare = canonical_rule(rule);
                if bare != rule {
                    report(format!("disabledBuiltinTools entry {}: \"{}\" means every call; applied as the bare name \"{bare}\"", entry.to_json(), &rule[bare.len()..]), "clamp");
                }
            }
        }
        "builtin_tool_policy" => {
            let policy = ask_session_to_ask(value.clone());
            let entries: Vec<(String, Js)> = match policy {
                Js::Obj(fields) => fields.into_iter().collect(),
                Js::Arr(items) => items.into_iter().enumerate().map(|(at, item)| (at.to_string(), item)).collect(),
                _ => return,
            };
            for (rule, permission) in entries {
                let bare = canonical_rule(&rule);
                if bare != rule {
                    report(format!("builtinToolPolicy[\"{rule}\"]: \"{}\" means every call; applied as the bare name \"{bare}\"", &rule[bare.len()..]), "clamp");
                }
                if parse_rule(bare).is_none() {
                    report(format!("builtinToolPolicy[\"{rule}\"] dropped: {}", rule_warning(&rule).unwrap_or_else(|| "unknown built-in tool".into())), "drop");
                } else if permission.as_str() == Some("blocked") {
                    report(format!("builtinToolPolicy[\"{rule}\"]: \"blocked\" is not a built-in tool policy; treated as \"ask\" (use disabledBuiltinTools to remove the tool)"), "drop");
                } else if !matches!(permission.as_str(), Some("allow" | "ask")) {
                    report(format!("builtinToolPolicy[\"{rule}\"]: unrecognized policy {}; treated as \"ask\"", permission.to_json()), "drop");
                }
            }
        }
        "egress_hosts" => egress_drops(value, report),
        "browser_sites" => {
            let list = check["env"]["e"].as_str().unwrap_or("");
            for entry in value.as_arr().into_iter().flatten() {
                if let Some((kind, why)) = site_verdict(list, entry) {
                    report(format!("built-in browser {list}-sites entry {} {why}", entry.to_json()), kind);
                }
            }
        }
        "marketplaces" => {
            let node = entry_schema(tree);
            static REPO: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^[^\s/]+/[^\s/]+$").unwrap());
            for (at, entry) in value.as_arr().into_iter().flatten().enumerate() {
                let named = entry.get("repo").as_str().filter(|repo| REPO.is_match(repo)).map_or_else(|| format!("[{at}]"), |repo| format!("\"{repo}\""));
                match safe_parse(node, entry) {
                    Ok(read) => {
                        if let Some(written) = entry.get("installationPreference").as_str() {
                            let kept = read.get("installationPreference").as_str().unwrap_or("available");
                            if written != kept {
                                let pin = if read.get("source").as_str() == Some("url") { "`manifestSha256`" } else { "a full 40-character commit SHA in `ref`" };
                                report(format!("allowedPluginMarketplaces entry {named}: {written} requires {pin}; showing as available instead"), "clamp");
                            }
                        }
                    }
                    Err(issues) => report(format!("allowedPluginMarketplaces entry {named} dropped \u{2014} {}", joined(&issues)), "drop"),
                }
            }
        }
        // `codeAllowedRepositories`' own check: each entry the element schema refuses.
        "code_repositories" => {
            let node = unwrapped(entry_schema(tree));
            for (at, entry) in value.as_arr().into_iter().flatten().enumerate() {
                if let Err(issues) = safe_parse(node, entry) {
                    report(format!("codeAllowedRepositories[{at}] dropped: {}", joined(&issues)), "drop");
                }
            }
        }
        "managed_mcp_servers" => {
            let node = entry_schema(tree);
            for (at, entry) in value.as_arr().into_iter().flatten().enumerate() {
                let Err(issues) = safe_parse(node, entry) else { continue };
                let named = entry.get("name").as_str().map_or_else(|| format!("[{at}]"), |name| format!("\"{name}\""));
                report(format!("managedMcpServers entry {named} dropped \u{2014} {}", joined(&mcp_entry_issues(issues, entry))), "drop");
            }
        }
        "org_plugin_settings" => org_plugin_drops(value, report),
        _ => {}
    }
}

fn egress_drops(value: &Js, report: &mut Report) {
    for entry in value.as_arr().into_iter().flatten() {
        if entry.as_str().and_then(egress_entry).is_none() {
            report(format!("coworkEgressAllowedHosts entry {} dropped: must be {}", entry.to_json(), schema().egress_grammar), "drop");
        }
    }
}

fn mcp_entry_issues(issues: Vec<Issue>, entry: &Js) -> Vec<Issue> {
    let builtin = !entry.get("server").is_undefined() || entry.get("transport").as_str() == Some("builtin");
    let arm = match entry.get("server").as_str() {
        Some("websearch") => 1,
        Some("github") => 2,
        _ => 0,
    };
    fn narrow(issues: Vec<Issue>, depth: usize, builtin: bool, arm: usize) -> Vec<Issue> {
        issues
            .into_iter()
            .flat_map(|issue| {
                if issue.code != "invalid_union" {
                    return vec![issue];
                }
                let pick = if depth == 0 { usize::from(!builtin) } else { arm };
                let mut errors = issue.errors.clone();
                let chosen = if pick < errors.len() { errors.swap_remove(pick) } else if !errors.is_empty() { errors.swap_remove(0) } else { return vec![issue] };
                narrow(chosen, depth + 1, builtin, arm)
            })
            .collect()
    }
    let narrowed = narrow(issues, 0, builtin, arm);
    let Some(first) = narrowed.iter().position(|issue| issue.path.first().map(String::as_str) == Some("oauth")) else { return narrowed };
    if builtin {
        return narrowed;
    }
    let folded = mcp_entry_legacy(entry.clone());
    let oauth = mcp_oauth_clean(if plain(&folded).is_some() { folded.get("oauth").clone() } else { Js::Undefined });
    let arms = schema().aux["mcpOauthArms"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let form = match &oauth {
        Js::Obj(fields) if fields.contains_key("mode") => 3,
        Js::Obj(fields) if fields.keys().any(|member| schema().aux["mcpOauthByoKeys"].as_array().into_iter().flatten().any(|byo| byo.as_str() == Some(member.as_str()))) => 2,
        Js::Obj(_) | Js::Arr(_) => 1,
        _ => 0,
    };
    let Some(node) = arms.get(form) else { return narrowed };
    let Err(oauth_issues) = safe_parse(node, &oauth) else { return narrowed };
    let oauth_issues = narrow(oauth_issues, 1, builtin, arm);
    if oauth_issues.is_empty() {
        return narrowed;
    }
    narrowed
        .into_iter()
        .enumerate()
        .flat_map(|(at, issue)| {
            if issue.path.first().map(String::as_str) != Some("oauth") {
                vec![issue]
            } else if at == first {
                oauth_issues
                    .iter()
                    .map(|inner| {
                        let mut inner = inner.clone();
                        inner.path.insert(0, "oauth".into());
                        inner
                    })
                    .collect()
            } else {
                Vec::new()
            }
        })
        .collect()
}

fn org_plugin_drops(value: &Js, report: &mut Report) {
    let aux = &schema().aux;
    let permitted = |permission: &Js| permission.as_str().is_some_and(|permission| schema().tool_permissions.iter().any(|allowed| allowed == permission));
    let unrecognized = |at: String, permission: &Js| format!("{at}: {} is not a recognized permission \u{2014} treated as \"blocked\"", permission.to_json());
    let settings = org_plugin_ask(value.clone());
    if let Js::Arr(entries) = &settings {
        for (at, entry) in entries.iter().enumerate() {
            let named = entry.get("serverName").as_str().filter(|name| !name.is_empty()).map_or_else(|| format!("[{at}]"), |name| format!("\"{name}\""));
            if let Err(issues) = safe_parse(&aux["orgPluginEntry"], entry) {
                for issue in issues {
                    let at = issue.path.join(".");
                    report(if at.is_empty() { format!("orgPluginSettings entry {named} dropped \u{2014} {}", issue.message) } else { format!("orgPluginSettings entry {named}.{at} dropped \u{2014} {}", issue.message) }, "drop");
                }
            }
            if safe_parse(&aux["orgPluginEntryLenient"], entry).is_err() {
                continue;
            }
            for (index, tool) in entry.get("tools").as_arr().into_iter().flatten().enumerate() {
                if plain(tool).is_some() && !permitted(tool.get("permission")) && safe_parse(&aux["orgPluginTool"], tool).is_ok() {
                    report(unrecognized(format!("orgPluginSettings entry {named}.tools.{index}.permission"), tool.get("permission")), "drop");
                }
            }
        }
        return;
    }
    let Js::Obj(_) = &settings else { return };
    let mut unknown = Vec::new();
    unread("orgPluginSettings", &aux["orgPluginRecordForm"], &settings, false, false, &mut unknown);
    for (_, message, kind) in unknown {
        report(message, kind);
    }
    let Js::Obj(servers) = settings.get("mcpServers") else { return };
    for (name, server) in servers {
        if let Some(policy) = plain(server).and_then(|_| plain(server.get("toolPolicy"))) {
            for (tool, permission) in policy {
                if !permitted(permission) {
                    report(unrecognized(format!("orgPluginSettings.mcpServers[\"{name}\"].toolPolicy.{tool}"), permission), "drop");
                }
            }
        }
        let Err(issues) = safe_parse(&aux["orgPluginServer"], server) else { continue };
        for issue in issues {
            if issue.path.first().map(String::as_str) == Some("toolPolicy") && issue.path.len() == 2 {
                continue;
            }
            let at = issue.path.join(".");
            if at.is_empty() {
                report(format!("orgPluginSettings.mcpServers[\"{name}\"] reset to {{}} \u{2014} {}", issue.message), "reset");
            } else {
                report(format!("orgPluginSettings.mcpServers[\"{name}\"].{at} dropped \u{2014} {}", issue.message), "drop");
            }
        }
    }
}

const MONTHS: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];

fn long_date(date: &str) -> String {
    let parts: Vec<&str> = date.split('-').collect();
    match parts.as_slice() {
        [year, month, day] if year.len() == 4 && month.len() == 2 && day.len() == 2 => match (month.parse::<usize>().ok().and_then(|m| MONTHS.get(m.wrapping_sub(1))), day.parse::<u32>()) {
            (Some(name), Ok(day)) => format!("{name} {day}, {year}"),
            _ => date.to_string(),
        },
        _ => date.to_string(),
    }
}

fn cutoff_ms(date: &str) -> Option<i64> {
    use chrono::Datelike;
    let day = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
    let sunday_from = |month: u32, from: u32| {
        let start = chrono::NaiveDate::from_ymd_opt(day.year(), month, from)?;
        let offset = (7 - start.weekday().num_days_from_sunday()) % 7;
        start.checked_add_days(chrono::Days::new(u64::from(offset)))
    };
    let summer = matches!((sunday_from(3, 8), sunday_from(11, 1)), (Some(begin), Some(end)) if day >= begin && day < end);
    let utc = day.and_hms_opt(20, 0, 0)?.and_utc().timestamp_millis();
    Some(if summer { utc - 3_600_000 } else { utc })
}

fn sentence(text: &str) -> String {
    let mut chars = text.chars();
    let capital = chars.next().map(|first| first.to_uppercase().collect::<String>() + chars.as_str()).unwrap_or_default();
    if capital.ends_with('.') { capital } else { format!("{capital}.") }
}

fn describe(notice: &Notice, now: i64) -> String {
    let replacement = notice.replacement.as_ref().map_or_else(|| NO_REPLACEMENT.to_string(), |using| format!("use {using}"));
    let Some(ends) = &notice.support_ends else {
        return format!("{} is deprecated; {replacement}. {}", notice.path, sentence(&notice.effect));
    };
    let date = long_date(ends);
    let past = cutoff_ms(ends).is_some_and(|cutoff| now >= cutoff);
    let state = if past { format!("has not been accepted since {date}") } else { format!("is deprecated and stops being accepted on {date}") };
    let effect = if past { format!("while it is present, {}", notice.effect) } else { format!("if it is still present after that, {}", notice.effect) };
    format!("{} {state} ({CUTOFF_TIME}); {replacement}. {}", notice.path, sentence(&effect))
}

fn notice_applies(notice: &Notice, value: &Js) -> bool {
    match notice.matcher.as_deref() {
        None => !(matches!(value, Js::Undefined | Js::Null) || value.as_str() == Some("")),
        Some("plain_object") => plain(value).is_some(),
        Some("org_plugin_ask_session") => {
            let asks = |policy: &Js| plain(policy).is_some_and(|policy| policy.values().any(|permission| permission.as_str() == Some("ask-session")));
            match value {
                Js::Arr(entries) => entries.iter().any(|entry| entry.get("tools").as_arr().is_some_and(|tools| tools.iter().any(|tool| plain(tool).is_some() && tool.get("permission").as_str() == Some("ask-session")))),
                Js::Obj(_) => value.get("mcpServers").as_obj().is_some_and(|servers| servers.values().any(|server| asks(server.get("toolPolicy")))),
                _ => false,
            }
        }
        Some("value_ask_session") => plain(value).is_some_and(|fields| fields.values().any(|permission| permission.as_str() == Some("ask-session"))),
        // `MANAGED_MCP_SERVERS_DEPRECATIONS`: a list with a plain entry the
        // wrapped entry notice matches.
        Some(other) => other.strip_prefix("mcp_entry:").is_some_and(|name| value.as_arr().is_some_and(|entries| entries.iter().any(|entry| plain(entry).is_some() && mcp_entry_notice_applies(name, entry)))),
    }
}

fn mcp_entry_notice_applies(name: &str, entry: &Js) -> bool {
    let absent = |member: &str| matches!(entry.get(member), Js::Undefined | Js::Null);
    let server = !entry.get("server").is_undefined();
    let remote = || !server && !matches!(entry.get("transport").as_str(), Some("stdio" | "policy-only"));
    match name {
        "scopes_list" => matches!(entry.get("server").as_str(), Some("microsoft365" | "github")) && entry.get("scopes").as_arr().is_some_and(|scopes| scopes.iter().all(|scope| scope.as_str().is_some())),
        "transport_builtin" => entry.get("transport").as_str() == Some("builtin") && server,
        "authority_host" => entry.get("server").as_str() == Some("microsoft365") && !absent("authorityHost"),
        "source" => matches!(entry.get("source").as_str(), Some("managed" | "org-plugin" | "user")),
        "oauth_scalar" => remote() && matches!(entry.get("oauth"), Js::Num(_) | Js::Str(_)),
        "oauth_scopes_list" => {
            let oauth = entry.get("oauth");
            remote() && plain(oauth).is_some() && (!matches!(oauth.get("scopes"), Js::Undefined | Js::Null) || matches!(oauth.get("scope"), Js::Arr(_)))
        }
        "transport_missing" => !server && absent("transport"),
        "tool_policy_ask_session" => plain(entry.get("toolPolicy")).is_some_and(|policy| policy.values().any(|permission| permission.as_str() == Some("ask-session"))),
        _ => false,
    }
}

fn deprecations(record: &IndexMap<String, Js>) -> Vec<(&'static Key, &'static Notice)> {
    let mut out = Vec::new();
    for key in servable() {
        let Some(raw) = record.get(&key.name) else { continue };
        if matches!(raw, Js::Undefined | Js::Null) || raw.as_str() == Some("") {
            continue;
        }
        let shape = schema().trees.get(&key.name).map(unwrapped);
        let value = if shape.is_some_and(|shape| matches!(shape["k"].as_str(), Some("string" | "enum"))) { raw.clone() } else { json_string(raw) };
        for notice in &key.notices {
            if notice_applies(notice, &value) {
                out.push((key, notice));
            }
        }
    }
    out
}

#[derive(PartialEq)]
enum Severity {
    Warn,
    Error,
}

struct Finding {
    key: String,
    kind: &'static str,
    message: String,
    severity: Severity,
}

fn unknown_reason(name: &str) -> String {
    if let Some(effect) = retired_effect(name) {
        return format!("this key has been retired \u{2014} {effect}; current Claude Desktop releases ignore it, so remove it from the overlay");
    }
    if let Some(current) = schema().keys.iter().find(|key| key.desktop_reader && key.legacy.as_deref() == Some(name)) {
        let current = &current.name;
        return if key(current).is_some_and(|key| key.servable) {
            format!("deprecated name for {current} \u{2014} use {current}")
        } else {
            format!("deprecated name for {current}, which is not operator-settable here")
        };
    }
    "unknown desktop key \u{2014} fix the typo, or upgrade the gateway if this key was added in a newer Claude Desktop release".into()
}

fn refused_reason(key: &Key) -> String {
    if key.desktop_reader && !key.bootstrapable {
        return "not deliverable via bootstrap \u{2014} set it through MDM/local managed configuration instead".into();
    }
    let nested = key.path.join(".");
    let prefix = schema().refused.iter().find(|prefix| nested == **prefix || nested.starts_with(&format!("{prefix}.")));
    match prefix {
        Some(prefix) if prefix == "otlp" || prefix.starts_with("otlp.") => "set by the gateway \u{2014} it relays OTLP itself; configure `telemetry.forward_to` instead".into(),
        Some(prefix) if prefix.starts_with("inference") || prefix == "models.list" => "set by the gateway from its own configuration \u{2014} configure `upstreams:`/`models:` instead".into(),
        _ => "not operator-settable through the gateway desktop: overlay".into(),
    }
}

fn off_device_reason(name: &str) -> String {
    format!("{name}: this gateway does not serve settings that run Claude Desktop sessions off the device (such as a self-hosted session host), because they make Claude Desktop ignore the gateway as its inference provider and stop applying its on-device settings (disabledBuiltinTools and coworkEgressAllowedHosts among them); remove the key")
}

fn sent_as_written(name: &str, own: &[String]) -> bool {
    let schema = schema();
    if key(name).is_some() || PROTOTYPE_NAMES.contains(&name) || own.iter().any(|own| own == name) {
        return false;
    }
    let fold = folded(name);
    if fold.starts_with("inference") || fold.starts_with("otlp") || fold.starts_with("selfhosted") {
        return false;
    }
    if retired_effect(name).is_some() {
        return true;
    }
    if nearest(name, servable().map(|key| key.name.as_str())).is_some() {
        return false;
    }
    !(DOCUMENT_META.contains(&name) || name == "expiresAt" || schema.clusters.iter().any(|cluster| cluster == name) || schema.keys.iter().any(|key| key.legacy.as_deref() == Some(name)))
}

fn intake_rejections(record: &IndexMap<String, Js>, origin: Option<&str>) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for key in schema().keys.iter().filter(|key| key.bootstrapable) {
        let Some(value) = record.get(&key.name) else { continue };
        let name = &key.name;
        if key.hybrid_scope.as_deref() == Some("only") {
            out.push((name.clone(), format!("Bootstrap intake dropped \"{name}\": only honored when delivered by the Anthropic-hosted control plane")));
            continue;
        }
        let urls: Vec<String> = match value {
            Js::Str(text) => vec![text.clone()],
            Js::Arr(items) => items.iter().filter_map(|item| item.as_str().map(str::to_string).or_else(|| item.get("url").as_str().map(str::to_string))).collect(),
            other => other.get("url").as_str().map(str::to_string).into_iter().collect(),
        };
        if key.reject_loopback && urls.iter().any(|url| insecure_url(url)) {
            out.push((name.clone(), format!("Bootstrap intake dropped \"{name}\": loopback or non-https URL")));
            continue;
        }
        if key.origin_pinned {
            if let (Some(origin), Js::Str(text)) = (origin, value) {
                if url(text).is_none_or(|parsed| parsed.origin().ascii_serialization() != origin) {
                    out.push((name.clone(), format!("Bootstrap intake dropped \"{name}\": origin does not match the bootstrap server")));
                    continue;
                }
            }
        }
        if let Js::Arr(entries) = value {
            let dropped = if key.mcp_url_hygiene {
                entries
                    .iter()
                    .filter(|entry| {
                        let builtin = !entry.get("server").is_undefined();
                        let target = if builtin { entry.get("customUrl") } else if entry.get("transport").as_str() == Some("stdio") { &Js::Undefined } else { entry.get("url") };
                        target.as_str().is_some_and(insecure_url) || (!builtin && entry.get("transport").as_str() != Some("stdio") && as_selection_urls(entry.get("oauth")).iter().any(|endpoint| insecure_url(endpoint)))
                    })
                    .count()
            } else if key.marketplace_url_hygiene {
                entries.iter().filter(|entry| plain(entry).is_some() && entry.get("url").as_str().is_some_and(insecure_url)).count()
            } else {
                0
            };
            if dropped > 0 {
                let noun = if entries.len() == 1 { "y" } else { "ies" };
                out.push((name.clone(), format!("{dropped} of {} \"{name}\" bootstrap entr{noun} dropped for loopback/non-https URL", entries.len())));
            }
        }
    }
    out
}

fn banner_findings(banner: &Js, findings: &mut Vec<Finding>) {
    let hex = |color: &Js| color.as_str().is_some_and(|text| text.len() == 7 && text.starts_with('#') && text[1..].bytes().all(|b| b.is_ascii_hexdigit()));
    let link_ok = |link: &Js| link.as_str().is_some_and(|text| text.starts_with("https://") && !carries_credential(text) && url(text).is_some());
    let fields = plain(banner);
    let absent = fields.is_none_or(IndexMap::is_empty);
    let disabled = !absent && banner.get("enabled") != &Js::Bool(true);
    if !absent && !disabled {
        let text = banner.get("text").as_str().map(super::zod::js_trim).unwrap_or("");
        let length = super::zod::utf16_len(text);
        let defaulted = |field: &str, fallback: &str| match banner.get(field) {
            Js::Undefined | Js::Null => Js::Str(fallback.into()),
            value => value.clone(),
        };
        let invalid = if length == 0 || length > 200 {
            Some("text")
        } else if !hex(&defaulted("backgroundColor", "#F5F5F5")) {
            Some("backgroundColor")
        } else if !hex(&defaulted("textColor", "#000000")) {
            Some("textColor")
        } else {
            None
        };
        if let Some(field) = invalid {
            findings.push(Finding {
                key: "banner".into(),
                kind: "banner-suppressed",
                message: format!("banner: every desktop would suppress this banner (invalid {field} \u{2014} colors are six-digit hex; text has a hard length cap)"),
                severity: Severity::Error,
            });
        }
    }
    let link = banner.get("linkUrl");
    if !disabled && !link.is_undefined() && !link_ok(link) {
        findings.push(Finding { key: "banner".into(), kind: "banner-link-invalid", message: "banner.linkUrl: every desktop would drop this link (must be an https URL)".into(), severity: Severity::Error });
    }
    if disabled && !banner.get("text").is_undefined() {
        findings.push(Finding {
            key: "banner".into(),
            kind: "banner-text-unused",
            message: "banner.text is set but the banner is not enabled \u{2014} it renders nowhere; set banner.enabled: true if it should show".into(),
            severity: Severity::Warn,
        });
    }
}

fn serving_findings(overlay: &IndexMap<String, Js>, origin: Option<&str>) -> Vec<Finding> {
    let mut findings = Vec::new();
    let mut record = IndexMap::new();
    for (name, value) in overlay {
        if value.is_undefined() {
            continue;
        }
        match key(name) {
            Some(known) if known.servable => {
                if *value == Js::Null || value.as_str() == Some("") {
                    findings.push(Finding {
                        key: name.clone(),
                        kind: "explicit-empty",
                        message: format!("{name}: explicitly empty \u{2014} set a value, or remove the key to use the Desktop default"),
                        severity: Severity::Error,
                    });
                } else {
                    record.insert(name.clone(), value.clone());
                }
            }
            Some(known) => findings.push(Finding { key: name.clone(), kind: "refused-key", message: format!("{name}: {}", refused_reason(known)), severity: Severity::Error }),
            None => findings.push(Finding { key: name.clone(), kind: "unknown-key", message: format!("{name}: {}", unknown_reason(name)), severity: Severity::Error }),
        }
    }
    for (key, notice) in deprecations(&record) {
        let described = describe(notice, 0);
        let message = if notice.path.starts_with(&key.name) { described } else { format!("{}: {described}", key.name) };
        findings.push(Finding { key: key.name.clone(), kind: "deprecated", message, severity: Severity::Warn });
    }
    let mut parsed = IndexMap::new();
    let mut failed = std::collections::HashSet::new();
    for key in servable() {
        let Some(raw) = record.get(&key.name) else { continue };
        let mut invalid = Vec::new();
        parse_key(key, raw, &mut parsed, &mut invalid);
        for Invalid { message, drop } in invalid {
            match drop {
                None => {
                    failed.insert(key.name.clone());
                    findings.push(Finding { key: key.name.clone(), kind: "parse-error", message, severity: Severity::Error });
                }
                Some(drop) => findings.push(Finding { key: key.name.clone(), kind: "drop-report", message, severity: if drop == "clamp" { Severity::Warn } else { Severity::Error } }),
            }
        }
    }
    for name in record.keys() {
        if failed.contains(name) || parsed.contains_key(name) || findings.iter().any(|finding| finding.key == *name && finding.severity == Severity::Error) {
            continue;
        }
        findings.push(Finding {
            key: name.clone(),
            kind: "not-representable",
            message: format!("{name}: value not representable \u{2014} the desktop parser dropped it"),
            severity: Severity::Error,
        });
    }
    let blocked = |findings: &[Finding]| findings.iter().any(|finding| finding.severity == Severity::Error);
    if !blocked(&findings) {
        for (name, message) in intake_rejections(&parsed, origin) {
            findings.push(Finding { key: name, kind: "intake-rejection", message, severity: Severity::Error });
        }
        if !blocked(&findings) {
            if let Some(banner) = parsed.get("banner") {
                banner_findings(banner, &mut findings);
            }
        }
    }
    findings
}

fn base_sets(base: Option<&IndexMap<String, Js>>, name: &str) -> bool {
    base.and_then(|base| base.get(name)).is_some_and(|value| !matches!(value, Js::Undefined | Js::Null) && value.as_str() != Some(""))
}

pub fn overlay(desktop: &IndexMap<String, Js>, label: &str, public_url: Option<&str>, base: Option<&IndexMap<String, Js>>, own: &[String]) -> Result<IndexMap<String, Js>, String> {
    let origin = public_url.and_then(url).map(|parsed| parsed.origin().ascii_serialization());
    let (written, checked): (Vec<(&String, &Js)>, Vec<(&String, &Js)>) = desktop.iter().partition(|(name, _)| sent_as_written(name, own));
    let mut nested = Vec::new();
    for key in served_keys() {
        let (Some(tree), Some(value)) = (schema().trees.get(&key.name), desktop.get(&key.name)) else { continue };
        let mut unknown = Vec::new();
        unread(&key.name, tree, value, false, false, &mut unknown);
        let mut names = Vec::new();
        member_names(tree, &mut names);
        for (at, _, _) in unknown {
            let last = path_segments(&at).pop().unwrap_or_default();
            if sent_as_written(&last, own) && nearest(&last, names.iter().map(String::as_str)).is_none() {
                nested.push(at);
            }
        }
    }
    let unknown_note = |name: &str, extra: &str| super::check::warn(&format!("{label}: {name}: unknown to the apps gateway's bundled Claude Desktop schema (it may be newer). Sent to Claude Desktop as written.{extra}"));
    for (name, _) in &written {
        if let Some(effect) = retired_effect(name) {
            super::check::warn(&format!("{label}: {name}: this key has been retired \u{2014} {effect}. The gateway still sends the key as written, because older releases may read it. Remove the key once everyone has updated Claude Desktop."));
        } else {
            unknown_note(name, "");
        }
    }
    let mut checked: IndexMap<String, Js> = checked.into_iter().filter(|(name, _)| !key(name).is_some_and(off_device)).map(|(name, value)| (name.clone(), value.clone())).collect();
    for at in &nested {
        let segments = path_segments(at);
        if let Some((first, rest)) = segments.split_first() {
            if let Some(value) = checked.get_mut(first) {
                remove_path(value, rest);
            }
        }
    }
    let mut served = IndexMap::new();
    for key in served_keys() {
        if let Some(raw) = checked.get(&key.name) {
            parse_key(key, raw, &mut served, &mut Vec::new());
        }
    }
    let dated: HashMap<String, String> = deprecations(&served)
        .into_iter()
        .filter(|(_, notice)| notice.support_ends.is_some())
        .map(|(_, notice)| {
            (
                describe(notice, 0),
                format!("{} Only Claude Desktop enforces that date. This version of the gateway does not refuse the key or stop sending it because of that date, so it stays in this policy until you remove it.", describe(notice, chrono::Utc::now().timestamp_millis())),
            )
        })
        .collect();
    let mut findings: Vec<(String, Severity)> = serving_findings(&checked, origin.as_deref())
        .into_iter()
        .map(|finding| {
            let near = if finding.message.contains("unknown desktop key") { nearest(&finding.key, servable().map(|key| key.name.as_str())) } else { None };
            let name = &finding.key;
            let message = if finding.kind == "explicit-empty" && base_sets(base, name) {
                format!("{name}: explicitly empty \u{2014} a role policy cannot unset a key the catch-all base sets; set an explicit value here, or remove the key to inherit the base value")
            } else if own.iter().any(|own| own == name) {
                format!("{name}: one of gateway.yaml's own keys, not a desktop setting \u{2014} check the indentation")
            } else if let Some(near) = near.filter(|near| key(near).is_some_and(off_device)) {
                format!("{name}: unknown desktop key, and the nearest one, {near}, runs Claude Desktop sessions off the device, which this gateway does not serve; remove the key")
            } else if folded(name).starts_with("selfhosted") {
                off_device_reason(name)
            } else if let Some(near) = near {
                format!("{name}: unknown desktop key \u{2014} did you mean {near}?")
            } else {
                dated.get(&finding.message).cloned().unwrap_or(finding.message)
            };
            (message, finding.severity)
        })
        .collect();
    for key in servable().filter(|key| off_device(key)) {
        if desktop.get(&key.name).is_some_and(|value| !value.is_undefined()) {
            findings.push((off_device_reason(&key.name), Severity::Error));
        }
    }
    for (message, severity) in &findings {
        if *severity == Severity::Warn {
            super::check::warn(&format!("{label}: {message}"));
        }
    }
    let errors: Vec<&String> = findings.iter().filter(|(_, severity)| *severity == Severity::Error).map(|(message, _)| message).collect();
    if !errors.is_empty() {
        return Err(format!("{label} invalid:\n{}", errors.iter().map(|message| format!("  {message}")).collect::<Vec<_>>().join("\n")));
    }
    if desktop.get("orgPluginSettings").is_some_and(|value| !value.is_undefined()) {
        super::check::warn(&format!("{label}: orgPluginSettings is served in the array form, read by Claude Desktop 1.15200.0 and later; older desktops ignore it and enforce no plugin tool policy"));
    }
    if served.get("dictationEnabled") == Some(&Js::Bool(true)) {
        super::check::warn(&format!("{label}: dictationEnabled is set, but this gateway has no dictation route, so the dictation control in Claude Desktop will fail; remove the key"));
    }
    if served.get("codeAllowedRepositories").is_some_and(|value| !value.is_undefined()) {
        super::check::warn(&format!("{label}: codeAllowedRepositories is served, but Claude Desktop does not apply it yet where sessions run on the device, as every session of this gateway does; it does not limit which repositories Claude Code works in"));
    }
    if !nested.is_empty() {
        let before = reparsed(&served);
        let mut with = Js::Obj(served.clone());
        for at in &nested {
            let segments = path_segments(at);
            set_path(&mut with, &segments, get_path(&Js::Obj(desktop.clone()), &segments).clone());
        }
        let Js::Obj(with) = with else { unreachable!("an object stays an object") };
        if reparsed(&with) != before {
            return Err(format!(
                "{label} invalid:\n  {}: unknown to the apps gateway's bundled Claude Desktop schema, and Claude Desktop would drop or misread the entry or key that holds such a field; check the spelling, or upgrade the gateway if the field is new",
                nested.join(", ")
            ));
        }
        served = with;
        for at in &nested {
            unknown_note(at, " This gateway did not check its value.");
        }
    }
    let mut out: IndexMap<String, Js> = written.into_iter().map(|(name, value)| (name.clone(), value.clone())).collect();
    for (name, value) in served {
        out.insert(name, value);
    }
    Ok(out)
}

fn reparsed(record: &IndexMap<String, Js>) -> IndexMap<String, Js> {
    let mut out = IndexMap::new();
    for key in served_keys() {
        if let Some(raw) = record.get(&key.name) {
            parse_key(key, raw, &mut out, &mut Vec::new());
        }
    }
    out
}

pub(super) fn derived_egress_warnings(cli: &Js, label: &str) {
    let Some(domains) = plain(cli.get("sandbox")).and_then(|_| plain(cli.get("sandbox").get("network"))).map(|network| network.get("allowedDomains").cloned().unwrap_or(Js::Undefined)) else { return };
    let Js::Arr(entries) = &domains else { return };
    if entries.is_empty() {
        super::check::warn(&format!("{label}: sandbox.network.allowedDomains is explicitly empty \u{2014} the derived coworkEgressAllowedHosts is not served (desktops treat absent and empty identically; a desktop: overlay value, when set, still serves); remove the key, or list the domains to allow"));
        return;
    }
    egress_drops(&domains, &mut |message, _| super::check::warn(&format!("{label}: desktop intake of the derived coworkEgressAllowedHosts \u{2014} {message} (the CLI sandbox still honors the entry; only desktops drop it)")));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(yaml: &str) -> IndexMap<String, Js> {
        match super::super::yaml::parse(yaml) {
            Ok(Js::Obj(fields)) => fields,
            other => panic!("not a mapping: {other:?}"),
        }
    }

    fn said(line: &str) -> bool {
        super::super::check::LINES.lock().unwrap().iter().any(|said| said.contains(line))
    }

    #[test]
    fn the_bundled_schema_knows_the_newer_desktop_keys_and_serves_them_parsed() {
        let own = vec!["match".to_string(), "cli".to_string()];
        let served = overlay(
            &object("userPluginMarketplacesEnabled: 'true'\nuserPluginUploadsEnabled: false\nblockReadsOutsideWorkingDirectories: true\ndisableBypassPermissionsMode: '1'\nchatSessionRetentionDays: '30'\n"),
            "managed.policies[0].desktop",
            None,
            None,
            &own,
        )
        .expect("every key is one the gateway serves");
        assert_eq!(
            Js::Obj(served).to_json(),
            r#"{"chatSessionRetentionDays":30,"userPluginMarketplacesEnabled":true,"userPluginUploadsEnabled":false,"disableBypassPermissionsMode":true,"blockReadsOutsideWorkingDirectories":true}"#,
            "booleans and numbers are read the way Claude Desktop reads them, in the schema's key order"
        );
    }

    #[test]
    fn a_misspelt_desktop_key_stops_the_gateway_with_the_nearest_key() {
        let own = vec!["match".to_string(), "cli".to_string(), "upstreams".to_string()];
        let error = overlay(&object("chatTabEnable: true\nupstreams: []\nisDxtEnabled: true\ncoworkVmWindowsShareFallbackEnabled: true\nselfHostedUrl: https://host.example.com\n"), "managed.policies[1].desktop", None, None, &own).unwrap_err();
        assert_eq!(
            error,
            "managed.policies[1].desktop invalid:\n  chatTabEnable: unknown desktop key \u{2014} did you mean chatTabEnabled?\n  upstreams: one of gateway.yaml's own keys, not a desktop setting \u{2014} check the indentation\n  isDxtEnabled: deprecated name for isDesktopExtensionEnabled \u{2014} use isDesktopExtensionEnabled\n  selfHostedUrl: this gateway does not serve settings that run Claude Desktop sessions off the device (such as a self-hosted session host), because they make Claude Desktop ignore the gateway as its inference provider and stop applying its on-device settings (disabledBuiltinTools and coworkEgressAllowedHosts among them); remove the key"
        );
    }

    #[test]
    fn retired_desktop_keys_warn_and_reach_older_clients_without_allowing_off_device_keys() {
        let label = "managed.policies[7].desktop";
        let served = overlay(&object("coworkVmWindowsShareFallbackEnabled: false\nchatTabEnabled: true\n"), label, None, None, &[]).unwrap();
        assert_eq!(served["coworkVmWindowsShareFallbackEnabled"], Js::Bool(false));
        assert_eq!(served["chatTabEnabled"], Js::Bool(true));
        assert!(said("managed.policies[7].desktop: coworkVmWindowsShareFallbackEnabled: this key has been retired \u{2014} the Windows VM file-share fallback it switched was removed once Microsoft fixed the underlying Windows regression (KB5129195); nothing replaces it. The gateway still sends the key as written, because older releases may read it. Remove the key once everyone has updated Claude Desktop."));
        assert!(overlay(&object("selfHostedOidcTokenStorage: true\n"), label, None, None, &[]).is_err());
    }

    #[test]
    fn a_new_desktop_key_is_sent_as_written_with_a_warning() {
        let served = overlay(&object("someFutureDesktopToggle: {a: 1}\nchatTabEnabled: false\n"), "managed.policies[2].desktop", None, None, &[]).unwrap();
        assert_eq!(Js::Obj(served).to_json(), r#"{"someFutureDesktopToggle":{"a":1},"chatTabEnabled":false}"#);
        assert!(said("managed.policies[2].desktop: someFutureDesktopToggle: unknown to the apps gateway's bundled Claude Desktop schema (it may be newer). Sent to Claude Desktop as written."));
    }

    #[test]
    fn values_the_desktop_parser_refuses_stop_the_gateway_with_its_wording() {
        let error = overlay(
            &object("chatTabEnabled: maybe\nchatSessionRetentionDays: 0\ndesktopHome: elsewhere\nmodelCatalogUrl: http://catalog.example.com/models\ndisableAutoUpdates: ''\nsshHostAllowlist: [{}]\n"),
            "managed.policies[3].desktop",
            None,
            None,
            &[],
        )
        .unwrap_err();
        let lines: Vec<&str> = error.lines().collect();
        assert_eq!(lines[0], "managed.policies[3].desktop invalid:");
        assert!(lines.contains(&"  disableAutoUpdates: explicitly empty \u{2014} set a value, or remove the key to use the Desktop default"), "{error}");
        assert!(lines.contains(&"  Managed config \"chatTabEnabled\" is not a valid boolean"), "{error}");
        assert!(lines.contains(&"  Failed to parse managed config \"chatSessionRetentionDays\": .: too_small"), "{error}");
        assert!(lines.contains(&"  Failed to parse managed config \"desktopHome\": .: invalid_enum_value"), "{error}");
        assert!(lines.contains(&"  Failed to parse managed config \"modelCatalogUrl\": .: must use https (or http on loopback)"), "{error}");
    }

    #[test]
    fn a_did_you_mean_reaches_two_edits_and_a_swap() {
        let keys = ["coworkTabEnabled", "chatTabEnabled", "desktopHome"];
        assert_eq!(nearest("cowrokTabEnabled", keys), Some("coworkTabEnabled"));
        assert_eq!(nearest("chat_tab_enabled", keys), Some("chatTabEnabled"));
        assert_eq!(nearest("desktopHomePage", keys), None);
    }

    #[test]
    fn an_unknown_member_inside_a_known_key_is_sent_with_a_warning() {
        let served = overlay(&object("banner: {enabled: true, text: Hello, futureStyle: bold}\n"), "managed.policies[4].desktop", None, None, &[]).unwrap();
        assert_eq!(served.get("banner").unwrap().to_json(), r#"{"enabled":true,"text":"Hello","futureStyle":"bold"}"#);
        assert!(said("managed.policies[4].desktop: banner.futureStyle: unknown to the apps gateway's bundled Claude Desktop schema (it may be newer). Sent to Claude Desktop as written. This gateway did not check its value."));
    }

    #[test]
    fn a_deprecated_key_is_served_with_its_dated_notice() {
        let served = overlay(&object("allowOptionalClientAuth: true\n"), "managed.policies[5].desktop", None, None, &[]).unwrap();
        assert_eq!(served.get("allowOptionalClientAuth"), Some(&Js::Bool(true)));
        assert!(said("managed.policies[5].desktop: allowOptionalClientAuth has not been accepted since November 17, 2026 (12:00 PM PT); use Claude Desktop 1.49585.0 or later on every device, then remove the key. While it is present, the value will be reported as an unreadable setting"));
        assert!(said("Only Claude Desktop enforces that date. This version of the gateway does not refuse the key or stop sending it because of that date, so it stays in this policy until you remove it."));
    }

    #[test]
    fn a_hybrid_only_key_is_refused_by_the_intake() {
        let error = overlay(&object("usageMetricsEnabled: true\n"), "managed.policies[6].desktop", None, None, &[]).unwrap_err();
        assert_eq!(error, "managed.policies[6].desktop invalid:\n  Bootstrap intake dropped \"usageMetricsEnabled\": only honored when delivered by the Anthropic-hosted control plane");
    }

    fn read(name: &str, json: &str) -> (String, Vec<(Option<&'static str>, String)>) {
        let raw = Js::from_value(&serde_json::from_str(json).expect("test JSON"));
        let (mut out, mut findings) = (IndexMap::new(), Vec::new());
        parse_key(key(name).expect("a servable key"), &raw, &mut out, &mut findings);
        (out.get(name).map_or_else(|| "undefined".to_string(), Js::to_json), findings.into_iter().map(|finding| (finding.drop, finding.message)).collect())
    }

    #[test]
    fn tool_rules_fold_to_bare_names_and_say_what_desktop_drops() {
        let (served, reports) = read("disabledBuiltinTools", r#"["Bash(*)","Read",3,"Read"]"#);
        assert_eq!(served, r#"["Bash","Read"]"#);
        assert_eq!(
            reports,
            [
                (Some("clamp"), "disabledBuiltinTools entry \"Bash(*)\": \"(*)\" means every call; applied as the bare name \"Bash\"".to_string()),
                (Some("drop"), "disabledBuiltinTools[2] dropped: entries must be strings (got number)".to_string()),
            ]
        );
        let (served, reports) = read("builtinToolPolicy", r#"{"WebFetch(*)":"allow","Bash(**)":"ask-session","Grep(src/**)":"blocked","bash":"allow","Edit":"maybe"}"#);
        assert_eq!(served, r#"{"WebFetch":"allow","Bash":"ask","Grep(src/**)":"ask","Edit":"ask"}"#);
        let messages: Vec<&str> = reports.iter().map(|(_, message)| message.as_str()).collect();
        assert_eq!(
            messages,
            [
                "builtinToolPolicy[\"WebFetch(*)\"]: \"(*)\" means every call; applied as the bare name \"WebFetch\"",
                "builtinToolPolicy[\"Bash(**)\"]: \"(**)\" means every call; applied as the bare name \"Bash\"",
                "builtinToolPolicy[\"Grep(src/**)\"]: \"blocked\" is not a built-in tool policy; treated as \"ask\" (use disabledBuiltinTools to remove the tool)",
                "builtinToolPolicy[\"bash\"] dropped: tool names are case-sensitive; use \"Bash\"",
                "builtinToolPolicy[\"Edit\"]: unrecognized policy \"maybe\"; treated as \"ask\"",
            ]
        );
        assert_eq!(reports.iter().map(|(kind, _)| kind.unwrap_or("")).collect::<Vec<_>>(), ["clamp", "clamp", "drop", "drop", "drop"]);
    }

    #[test]
    fn egress_hosts_and_browser_sites_desktop_cannot_read_are_dropped_and_named() {
        let grammar = "`*`, `localhost`, `host[:port]`, or `*.host[:port]` (port 1-65535; no port on bare `*`; no scheme, path, or IPv6 literal)";
        let (served, reports) = read("coworkEgressAllowedHosts", r#"["*.example.com:443","https://x.com","*",5,"api.example.com:0"]"#);
        assert_eq!(served, r#"["*.example.com:443","*"]"#);
        assert_eq!(reports, ["\"https://x.com\"", "5", "\"api.example.com:0\""].map(|entry| (Some("drop"), format!("coworkEgressAllowedHosts entry {entry} dropped: must be {grammar}"))));
        let (served, reports) = read("builtinBrowserAllowedDomains", r#"["*","localhost","bad host","example.com",""]"#);
        assert_eq!(served, r#"["localhost","bad host","example.com"]"#);
        assert_eq!(
            reports,
            [
                (Some("drop"), "built-in browser allowed-sites entry \"*\" dropped: set builtinBrowserDefaultDomainPolicy to \"allow\" to let Claude open every site".to_string()),
                (Some("unknown"), "built-in browser allowed-sites entry \"localhost\" matches nothing: localhost dev servers are never blocked in the built-in browser".to_string()),
                (Some("unknown"), format!("built-in browser allowed-sites entry \"bad host\" matches nothing as written: must be {grammar}")),
                (Some("drop"), "built-in browser allowed-sites entry \"\" dropped: entries must be non-empty strings".to_string()),
            ]
        );
        assert_eq!(read("builtinBrowserBlockedDomains", r#"["*"]"#), (r#"["*"]"#.to_string(), Vec::new()), "a blocked-sites `*` is read");
    }

    #[test]
    fn marketplace_and_repository_entries_are_rewritten_or_dropped_with_their_reasons() {
        let (served, reports) = read(
            "allowedPluginMarketplaces",
            r#"[{"source":"github","repo":"Acme/Plugins","installationPreference":"required"},{"source":"git","url":"http://x.example.com/repo.git"},{"source":"url","url":"https://m.example.com/marketplace.json","credentialKind":"credentialHelper"}]"#,
        );
        assert_eq!(served, r#"[{"source":"github","repo":"acme/plugins","installationPreference":"available"}]"#);
        assert_eq!(
            reports,
            [
                (Some("clamp"), "allowedPluginMarketplaces entry \"Acme/Plugins\": required requires a full 40-character commit SHA in `ref`; showing as available instead".to_string()),
                (Some("drop"), "allowedPluginMarketplaces entry [1] dropped \u{2014} url: must use https (or http on loopback)".to_string()),
                (Some("drop"), "allowedPluginMarketplaces entry [2] dropped \u{2014} credentialHelper: Credential helper is required when Auth is credentialHelper, and must be empty otherwise".to_string()),
            ]
        );
        let (served, reports) = read(
            "codeAllowedRepositories",
            r#"[{"source":"github","repo":"acme/app","ref":"refs/heads/main"},{"source":"git","url":"https://git.example.com/team/app.git?x=1"},{"source":"git","url":"https://git.example.com/a/b/c","ref":"bad..name"},{"source":"git","url":"https://git.example.com/team/app.git/"}]"#,
        );
        assert_eq!(served, r#"[{"source":"github","repo":"acme/app","ref":"main"},{"source":"git","url":"https://git.example.com/team/app.git"}]"#);
        assert_eq!(
            reports,
            [
                (Some("drop"), "codeAllowedRepositories[1] dropped: url: Must not carry a query string or fragment".to_string()),
                (Some("drop"), "codeAllowedRepositories[2] dropped: ref: Branch names can only use letters, numbers, and . _ / -".to_string()),
            ]
        );
    }

    #[test]
    fn a_value_a_catch_would_replace_is_reported_where_the_key_has_no_drop_check() {
        let not_accepted = "dropped: not an accepted value \u{2014} fix the spelling, or upgrade if this value was added in a newer Claude Desktop release";
        let (served, reports) = read("claudeAiImport", r#"{"url":"https://e.example.com","oauthIssuer":"https://id.example.com","oauthClientId":"c","allowedOrganizationUuids":["not-a-uuid","00000000-0000-0000-0000-00000000000A"],"bannerBehavior":"loud"}"#);
        assert_eq!(served, r#"{"url":"https://e.example.com","oauthIssuer":"https://id.example.com","oauthClientId":"c","enabled":false,"allowedOrganizationUuids":["00000000-0000-0000-0000-00000000000a"],"exportEnabled":false}"#);
        assert_eq!(reports, [(Some("drop"), format!("claudeAiImport.allowedOrganizationUuids[0] {not_accepted}")), (Some("unknown"), format!("claudeAiImport.bannerBehavior {not_accepted}"))]);
        let (_, reports) = read("claudeAiImport", r#"{"url":"https://e.example.com"}"#);
        assert_eq!(reports, [(None, "Failed to parse managed config \"claudeAiImport\": .: url, oauthIssuer and oauthClientId are required together (an import endpoint is unusable without all three)".to_string())]);
        let (served, reports) = read("allowedPluginMcpServers", r#"[{"serverUrl":"x"},{"serverUrl":1},{"serverUrl":"y","extra":true}]"#);
        assert_eq!(served, r#"[{"serverUrl":"x"}]"#);
        assert_eq!(reports, [1, 2].map(|at| (Some("drop"), format!("allowedPluginMcpServers[{at}] {not_accepted}"))));
    }

    #[test]
    fn managed_mcp_servers_are_folded_and_a_refused_entry_names_the_arm_it_was_written_for() {
        let (served, reports) = read(
            "managedMcpServers",
            r#"[{"name":"docs","url":"mcp.example.com","source":"managed","toolPolicy":{"search":"ask-session"},"oauth":{"clientId":"abc","authorizationServer":["https://auth.example.com"]}},{"name":"m365","server":"microsoft365","tenantId":"common","clientId":"x","authorityHost":"https://login.microsoftonline.us","scopes":["Mail.Read","Bogus.Scope"]},{"name":"ws","server":"websearch","provider":"brave"},{"name":"bad","transport":"http","url":"https://x.example.com","oauth":{"clientSecret":"s"}},{"transport":"stdio","command":"relative/cmd"}]"#,
        );
        assert_eq!(
            served,
            r#"[{"name":"docs","transport":"http","url":"https://mcp.example.com","oauth":{"mode":"byo","clientId":"abc","authorizationServer":["https://auth.example.com"],"asSelection":{"via":"issuer","authorizationServer":["https://auth.example.com"]}},"toolPolicy":{"search":"ask"}}]"#
        );
        let messages: Vec<&str> = reports.iter().map(|(_, message)| message.as_str()).collect();
        assert_eq!(
            messages,
            [
                "managedMcpServers entry \"m365\" dropped \u{2014} scope: unknown scope(s) Bogus.Scope \u{2014} grantable scopes: User.Read, offline_access, Mail.Read, Mail.Read.Shared, Calendars.Read, Calendars.Read.Shared, Files.Read.All, Sites.Read.All, Chat.Read, ChannelMessage.Read.All, OnlineMeetings.Read, OnlineMeetingTranscript.Read.All, MailboxSettings.Read, People.Read, Team.ReadBasic.All, Channel.ReadBasic.All, Mail.Send, Mail.ReadWrite, Calendars.ReadWrite, Files.ReadWrite.All, Sites.ReadWrite.All, ChatMessage.Send, ChannelMessage.Send, Chat.Create, MailboxSettings.ReadWrite",
                "managedMcpServers entry \"ws\" dropped \u{2014} headers: headers or headersHelper is required for provider \"brave\"",
                "managedMcpServers entry \"bad\" dropped \u{2014} oauth.clientId: clientId must be a non-empty string (a pre-registered client requires it; for automatic registration use `\"oauth\": true` or an object with only scope/appendOfflineAccess/additionalRedirectReferrerHosts)",
                "managedMcpServers entry [4] dropped \u{2014} name: Invalid input: expected string, received undefined; command: must be a bare command name (e.g. npx) or a local absolute path (Windows: C:/... or C:\\...); no ~, .., UNC, or control characters",
            ]
        );
        assert!(reports.iter().all(|(kind, _)| *kind == Some("drop")));
    }

    #[test]
    fn org_plugin_settings_reports_name_the_entry_tool_or_server_desktop_changes() {
        let (served, reports) = read("orgPluginSettings", r#"[{"serverName":"s","tools":[{"toolName":"t","permission":"maybe"},{"toolName":"","permission":"allow"}]},{"tools":5}]"#);
        assert_eq!(served, r#"[{"serverName":"s","tools":[{"toolName":"t","permission":"blocked"}]}]"#);
        assert_eq!(
            reports.into_iter().map(|(_, message)| message).collect::<Vec<_>>(),
            [
                "orgPluginSettings entry \"s\".tools.1.toolName dropped \u{2014} Too small: expected string to have >=1 characters",
                "orgPluginSettings entry \"s\".tools.0.permission: \"maybe\" is not a recognized permission \u{2014} treated as \"blocked\"",
                "orgPluginSettings entry [1].serverName dropped \u{2014} Invalid input: expected string, received undefined",
                "orgPluginSettings entry [1].tools dropped \u{2014} Invalid input: expected array, received number",
            ]
        );
        let (served, reports) = read("orgPluginSettings", r#"{"mcpServers":{"a":{"toolPolicy":{"x":"nope","y":"ask-session"},"extra":1},"b":5},"other":2}"#);
        assert_eq!(served, r#"[{"serverName":"a","tools":[{"toolName":"x","permission":"blocked"},{"toolName":"y","permission":"ask"}]},{"serverName":"b","tools":[]}]"#);
        let ignored = "ignored: not a recognized sub-key \u{2014} check the spelling, or upgrade if it was added in a newer Claude Desktop release";
        assert_eq!(
            reports,
            [
                (Some("unknown"), format!("orgPluginSettings.mcpServers.a.extra {ignored}")),
                (Some("unknown"), format!("orgPluginSettings.other {ignored}")),
                (Some("drop"), "orgPluginSettings.mcpServers[\"a\"].toolPolicy.x: \"nope\" is not a recognized permission \u{2014} treated as \"blocked\"".to_string()),
                (Some("reset"), "orgPluginSettings.mcpServers[\"b\"] reset to {} \u{2014} Invalid input: expected object, received number".to_string()),
            ]
        );
    }

    #[test]
    fn a_clamp_is_served_with_a_warning_and_a_drop_stops_the_gateway() {
        let served = overlay(&object("builtinToolPolicy: {\"Read(*)\": allow}\n"), "managed.policies[7].desktop", None, None, &[]).unwrap();
        assert_eq!(served.get("builtinToolPolicy").map(Js::to_json).as_deref(), Some(r#"{"Read":"allow"}"#));
        assert!(said("managed.policies[7].desktop: builtinToolPolicy[\"Read(*)\"]: \"(*)\" means every call; applied as the bare name \"Read\""));
        let error = overlay(&object("disabledBuiltinTools: [Bash, 7]\n"), "managed.policies[8].desktop", None, None, &[]).unwrap_err();
        assert_eq!(error, "managed.policies[8].desktop invalid:\n  disabledBuiltinTools[1] dropped: entries must be strings (got number)");
    }

    #[test]
    fn an_mcp_entry_whose_oauth_endpoint_is_on_loopback_is_refused_by_the_intake() {
        let error = overlay(
            &object("managedMcpServers:\n  - {name: docs, url: \"https://mcp.example.com\", oauth: {clientId: abc, authorizationUrl: \"https://127.0.0.1/authorize\", tokenUrl: \"https://auth.example.com/token\"}}\n  - {name: ok, url: \"https://ok.example.com\"}\n"),
            "managed.policies[9].desktop",
            None,
            None,
            &[],
        )
        .unwrap_err();
        assert_eq!(error, "managed.policies[9].desktop invalid:\n  1 of 2 \"managedMcpServers\" bootstrap entries dropped for loopback/non-https URL");
    }

    #[test]
    fn an_mcp_entry_whose_env_helper_is_an_nt_object_path_stops_the_gateway() {
        let unsafe_message = "envHelper: must be a local absolute path (Windows: C:/... or C:\\...) with no ~, .., UNC or \\??\\ prefix, not containing \" % CR LF NUL, and not ending with a dot or space";
        for helper in ["'\\??\\C:\\tools\\env.exe'", "/??/C:/tools/env.exe"] {
            let yaml = format!("managedMcpServers:\n  - {{name: vault, transport: stdio, command: /usr/local/bin/vault-mcp, envHelper: {helper}}}\n");
            let error = overlay(&object(&yaml), "managed.policies[10].desktop", None, None, &[]).unwrap_err();
            assert!(error.starts_with("managed.policies[10].desktop invalid:\n  managedMcpServers entry \"vault\" dropped \u{2014} "), "{helper}: {error}");
            assert!(error.contains(unsafe_message), "{helper}: {error}");
        }
        let kept = overlay(
            &object("managedMcpServers:\n  - {name: vault, transport: stdio, command: /usr/local/bin/vault-mcp, envHelper: /opt/vault/env-helper}\n"),
            "managed.policies[11].desktop",
            None,
            None,
            &[],
        );
        assert!(kept.as_ref().err().is_none_or(|error| !error.contains("envHelper")), "{kept:?}");
    }

    #[test]
    fn legacy_managed_mcp_server_entries_are_served_with_their_deprecation_notices() {
        let notices = |json: &str| {
            let Js::Obj(record) = Js::from_value(&serde_json::from_str(json).expect("test JSON")) else { unreachable!() };
            deprecations(&record).into_iter().map(|(_, notice)| describe(notice, 0)).collect::<Vec<_>>()
        };
        let rejected = "the entry will be rejected as invalid and that connector will be unavailable until the entry is rewritten";
        let until = "is deprecated and stops being accepted on October 7, 2026 (12:00 PM PT);";
        assert_eq!(
            notices(r#"{"managedMcpServers":[{"name":"docs","url":"https://mcp.example.com","source":"user","oauth":"yes"},{"name":"m365","server":"microsoft365","transport":"builtin","authorityHost":"https://login.microsoftonline.us","scopes":["Mail.Read"],"toolPolicy":{"a":"ask-session"}},{"name":"gh","url":"https://g.example.com","transport":"sse","oauth":{"scope":["read","write"]}},5,{"name":"stdio","transport":"stdio","command":"npx","oauth":1}]}"#),
            [
                format!("managedMcpServers[].scopes {until} use scope (one space-separated string, for example \"Mail.Read Calendars.Read\"). If it is still present after that, {rejected}."),
                format!("managedMcpServers[].toolPolicy: \"ask-session\" {until} use \"ask\". If it is still present after that, {rejected}."),
                format!("managedMcpServers[].transport: \"builtin\" {until} no longer needed \u{2014} safe to remove. If it is still present after that, {rejected}."),
                format!("managedMcpServers[].authorityHost {until} use azureCloud: \"us-gov-high\" for a GCC High tenant; otherwise nothing. If it is still present after that, {rejected} \u{2014} the Microsoft 365 connector will disappear rather than guess a cloud."),
                format!("managedMcpServers[].source {until} no longer needed \u{2014} safe to remove. If it is still present after that, it will be treated as any unrecognised entry member \u{2014} ignored by the desktop (the connector still loads; the app assigns each connector's provenance itself) and refused by a customer-run Apps Gateway serving the configuration."),
                format!("managedMcpServers[].oauth as a number or string {until} use true (automatic registration) or an oauth object. If it is still present after that, it will be treated as any wrong-typed member: {rejected}."),
                format!("managedMcpServers[].oauth.scopes (or oauth.scope as a list) {until} use oauth.scope as one space-separated string, for example \"read write\". If it is still present after that, it will be treated as any wrong-typed member: {rejected}."),
                format!("managedMcpServers[] entry without transport {until} use transport: \"http\" (or \"sse\" / \"stdio\") on every entry that is not a built-in server. If it is still present after that, {rejected}."),
            ]
        );
        assert_eq!(
            notices(r#"{"managedMcpServers":[{"name":"a","transport":"http","url":"https://a.example.com","oauth":true},{"name":"s","transport":"stdio","command":"npx","oauth":1},{"name":"g","server":"github","scopes":["repo",2],"transport":null},{"name":"p","transport":"policy-only","oauth":{"scopes":"x"}}]}"#),
            Vec::<String>::new()
        );
        let served = overlay(&object("managedMcpServers:\n  - {name: docs, url: \"https://mcp.example.com\", toolPolicy: {search: ask-session}}\n"), "managed.policies[10].desktop", None, None, &[]).unwrap();
        assert!(served.contains_key("managedMcpServers"));
        assert!(said(&format!("managed.policies[10].desktop: managedMcpServers[].toolPolicy: \"ask-session\" {until} use \"ask\".")));
        assert!(said(&format!("managed.policies[10].desktop: managedMcpServers[] entry without transport {until}")));
        assert!(!said("managed.policies[10].desktop: managedMcpServers[].oauth"));
    }
}
