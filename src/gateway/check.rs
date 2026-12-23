use indexmap::IndexMap;

use super::js::{number, Js};
use super::schema;

#[cfg(test)]
pub static LINES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

pub fn log(level: &str, message: &str) {
    #[cfg(test)]
    LINES.lock().unwrap().push(format!("{level} {message}"));
    let rank = |level: &str| match level {
        "debug" => Some(0),
        "info" => Some(1),
        "warn" => Some(2),
        "error" => Some(3),
        _ => None,
    };
    let floor = crate::env_registry::env_str("CLAUDE_GATEWAY_LOG_LEVEL").and_then(|level| rank(&level.to_lowercase())).unwrap_or(1);
    if rank(level).unwrap_or(0) < floor {
        return;
    }
    let time = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string();
    eprintln!("{}", render(level, message, &time, json_logs()));
}

fn render(level: &str, message: &str, time: &str, json: bool) -> String {
    if json {
        let severity = if level == "warn" { "WARNING".to_string() } else { level.to_uppercase() };
        let line = Js::Obj(
            [("severity", Js::Str(severity)), ("time", Js::Str(time.into())), ("message", Js::Str(message.into()))]
                .into_iter()
                .map(|(key, value)| (key.to_string(), value))
                .collect(),
        );
        escape_log(&line.to_json())
    } else {
        format!("[gateway] {time} {level} {}", escape_log(message))
    }
}

pub fn json_logs() -> bool {
    crate::env_registry::env_str("CLAUDE_GATEWAY_LOG_FORMAT").is_some_and(|format| format.to_lowercase() == "json")
}

fn escape_log(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{0}'..='\u{1f}' | '\u{7f}'..='\u{9f}' | '\u{2028}' | '\u{2029}' => out.push_str(&format!("\\u{:04x}", c as u32)),
            _ => out.push(c),
        }
    }
    out
}

pub(super) fn warn(message: &str) {
    log("warn", message);
}

fn text(value: &Js) -> &str {
    value.as_str().unwrap_or("")
}

fn entries(value: &Js) -> IndexMap<String, Js> {
    value.as_obj().cloned().unwrap_or_default()
}

fn items(value: &Js) -> Vec<Js> {
    value.as_arr().cloned().unwrap_or_default()
}

fn is_object(value: &Js) -> bool {
    matches!(value, Js::Obj(_))
}

#[derive(Clone)]
struct Policy {
    matcher: Js,
    cli: Js,
    under_code: bool,
    desktop: Js,
    serve_to_desktop: Js,
}

pub struct Served {
    pub matcher: Js,
    pub settings: Js,
    pub payload: serde_json::Value,
    pub checksum: String,
    pub available_models: Option<Vec<String>>,
    pub available_models_match: Option<String>,
    pub denied_models: Option<Vec<String>>,
    pub under_code: bool,
    pub desktop: Js,
    pub serve_to_desktop: Js,
    pub desktop_session: bool,
    pub layered: bool,
}

pub struct Policies {
    pub served: Vec<std::sync::Arc<Served>>,
    raw: Vec<Policy>,
    env: Option<IndexMap<String, Js>>,
    pricing: Option<IndexMap<String, Js>>,
    merged: std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<Served>>>,
}

pub struct Matched {
    pub index: usize,
    pub indexes: Option<Vec<usize>>,
    pub policy: std::sync::Arc<Served>,
}

impl Policies {
    pub fn matching(&self, groups: &[String], email: Option<&str>) -> Option<Matched> {
        let domain = email.filter(|email| email.contains('@')).map(|email| email[email.rfind('@').unwrap() + 1..].to_lowercase());
        let mut found: Vec<usize> = Vec::new();
        for (index, policy) in self.served.iter().enumerate() {
            if let Some(wanted) = policy.matcher.get("groups").as_arr() {
                if !wanted.iter().any(|group| group.as_str().is_some_and(|group| groups.iter().any(|own| own == group))) {
                    continue;
                }
            }
            if let Some(wanted) = policy.matcher.get("email_domain").as_str() {
                if domain.as_deref() != Some(wanted) {
                    continue;
                }
            }
            found.push(index);
            if !policy.layered {
                break;
            }
        }
        let first = *found.first()?;
        let first_policy = &self.served[first];
        let second_layered = found.get(1).is_some_and(|second| self.served[*second].layered);
        if !first_policy.layered || !second_layered {
            return Some(Matched { index: first, indexes: None, policy: first_policy.clone() });
        }
        let key = found.iter().map(usize::to_string).collect::<Vec<_>>().join(",");
        let mut cache = self.merged.lock().unwrap();
        if let Some(policy) = cache.get(&key) {
            return Some(Matched { index: first, indexes: Some(found), policy: policy.clone() });
        }
        if cache.len() >= 1024 {
            cache.clear();
        }
        let combined = found.iter().rev().map(|index| self.raw[*index].clone()).reduce(|base, own| merge_policy(&base, &own, true)).expect("at least two");
        let policy = std::sync::Arc::new(serve_policy(&combined, &self.env, &self.pricing, &mut 0, false));
        cache.insert(key, policy.clone());
        Some(Matched { index: first, indexes: Some(found), policy })
    }
}

fn serve_policy(policy: &Policy, env: &Option<IndexMap<String, Js>>, pricing: &Option<IndexMap<String, Js>>, priced: &mut usize, layered: bool) -> Served {
    let mut settings = entries(&policy.cli);
    if let Some(env) = env {
        let mut joined = env.clone();
        joined.extend(entries(policy.cli.get("env")));
        settings.insert("env".into(), Js::Obj(joined));
    }
    let own = policy.cli.get("modelPricing");
    let bare = own.is_undefined() || (is_object(own) && !entries(own).is_empty() && own.get("multiplier").is_undefined() && own.get("overrides").is_undefined());
    if let (Some(pricing), true) = (pricing, bare) {
        let mut joined = entries(own);
        joined.extend(pricing.clone());
        settings.insert("modelPricing".into(), Js::Obj(joined));
        *priced += 1;
    }
    let settings = Js::Obj(settings);
    let desktop_session = if policy.under_code { desktop_relevant(&policy.cli) } else { policy.serve_to_desktop == Js::Bool(true) && !entries(&settings).is_empty() };
    let value = settings.to_value();
    let checksum = crate::managed_settings::checksum(value.as_object().unwrap_or(&serde_json::Map::new()));
    let payload = serde_json::json!({"uuid": checksum, "checksum": checksum, "settings": value});
    let available_models_match = settings.get("availableModelsMatch").as_str().filter(|mode| *mode == "prefix" || *mode == "exact").map(str::to_string);
    Served {
        matcher: policy.matcher.clone(),
        available_models: string_list(&settings, "availableModels"),
        denied_models: string_list(&settings, "deniedModels"),
        available_models_match,
        settings,
        payload,
        checksum,
        under_code: policy.under_code,
        desktop: policy.desktop.clone(),
        serve_to_desktop: policy.serve_to_desktop.clone(),
        desktop_session,
        layered: layered && !catch_all(&policy.matcher),
    }
}

fn catch_all(matcher: &Js) -> bool {
    matcher.get("groups").is_undefined() && matcher.get("email_domain").is_undefined()
}

fn exporter(destinations: &[Js], signal: &str) -> Js {
    Js::Str(if destinations.iter().any(|destination| destination.get(signal).truthy()) { "otlp" } else { "none" }.into())
}

fn telemetry_env(config: &Js) -> Option<IndexMap<String, Js>> {
    let destinations = items(config.get("telemetry").get("forward_to"));
    let attributes = entries(config.get("telemetry").get("resource_attributes"));
    if destinations.is_empty() {
        if !attributes.is_empty() {
            warn("telemetry.resource_attributes is set but telemetry.forward_to is empty, so the labels are not applied");
        }
        return None;
    }
    let endpoint = config.get("listen").get("public_url");
    if !endpoint.truthy() {
        warn("telemetry.forward_to is configured but listen.public_url is not \u{2014} clients will not be told to export OTLP. Set listen.public_url so /managed/settings can push OTEL_EXPORTER_OTLP_ENDPOINT.");
        return None;
    }
    let mut env: IndexMap<String, Js> = [
        ("CLAUDE_CODE_ENABLE_TELEMETRY", Js::Str("1".into())),
        ("OTEL_METRICS_EXPORTER", exporter(&destinations, "metrics")),
        ("OTEL_LOGS_EXPORTER", exporter(&destinations, "logs")),
        ("OTEL_TRACES_EXPORTER", exporter(&destinations, "traces")),
        ("OTEL_EXPORTER_OTLP_ENDPOINT", endpoint.clone()),
        ("OTEL_EXPORTER_OTLP_PROTOCOL", Js::Str("http/protobuf".into())),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_string(), value))
    .collect();
    if !attributes.is_empty() {
        let joined = attributes.iter().map(|(name, value)| format!("{name}={}", value.key_string())).collect::<Vec<_>>().join(",");
        env.insert("OTEL_RESOURCE_ATTRIBUTES".into(), Js::Str(joined));
    }
    Some(env)
}

fn pushed_pricing(config: &Js) -> Option<IndexMap<String, Js>> {
    let pricing = config.get("pricing");
    if pricing.is_undefined() {
        return None;
    }
    let multiplier = pricing.get("multiplier").as_num().unwrap_or(1.0);
    if multiplier == 1.0 {
        return None;
    }
    Some([("multiplier".to_string(), Js::Num(multiplier))].into_iter().collect())
}

fn carve_out(rule: &str) -> bool {
    let rest = rule.strip_prefix("Read(").or_else(|| rule.strip_prefix("Edit("));
    rest.is_some_and(|rest| rest.strip_prefix("./").unwrap_or(rest).starts_with('!'))
}

const HELPER_KEYS: &[&str] = &["policyHelper", "policyHelpers"];

const HOOK_LIMITS: &[&str] = &["disableAllHooks", "allowedHttpHookUrls", "httpHookAllowedEnvVars"];

const RULE_LISTS: &[&str] = &["deny", "ask"];

const SHALLOW_MERGED: &[&str] = &["env", "modelOverrides", "skillOverrides"];

const UNIONED: &[&str] = &["disabledMcpjsonServers", "deniedMcpServers", "blockedMarketplaces", "deniedModels"];

fn union_lists(left: &Js, right: &Js) -> Js {
    let left_items = items(left);
    let right_items = items(right);
    if left_items.is_empty() && right_items.is_empty() {
        return if matches!(left, Js::Arr(_)) || matches!(right, Js::Arr(_)) { Js::Arr(Vec::new()) } else { Js::Undefined };
    }
    let mut seen = std::collections::HashSet::new();
    Js::Arr(left_items.into_iter().chain(right_items).filter(|item| seen.insert(item.to_json())).collect())
}

fn defined(map: IndexMap<String, Js>) -> IndexMap<String, Js> {
    map.into_iter().filter(|(_, value)| !value.is_undefined()).collect()
}

fn merge_rules(left: &Js, right: &Js, keys: Option<&[&str]>) -> Js {
    let left = is_object(left).then(|| entries(left));
    let right = is_object(right).then(|| entries(right));
    if left.is_none() && right.is_none() {
        return Js::Undefined;
    }
    let mut merged = left.clone().unwrap_or_default();
    merged.extend(right.clone().unwrap_or_default());
    let names: Vec<String> = keys.map_or_else(|| merged.keys().cloned().collect(), |keys| keys.iter().map(|key| key.to_string()).collect());
    for name in names {
        let pick = |side: &Option<IndexMap<String, Js>>| side.as_ref().and_then(|map| map.get(&name).cloned()).unwrap_or(Js::Undefined);
        merged.insert(name.clone(), union_lists(&pick(&left), &pick(&right)));
    }
    Js::Obj(defined(merged))
}

fn is_empty(value: &Js) -> bool {
    match value {
        Js::Arr(items) => items.is_empty(),
        Js::Str(text) => text.is_empty(),
        Js::Obj(map) => map.is_empty(),
        _ => true,
    }
}

fn merge_settings(base: &Js, own: &Js, shallow: &[&str]) -> Js {
    let mut merged = entries(base);
    merged.extend(entries(own));
    for key in shallow {
        let (left, right) = (base.get(key), own.get(key));
        if is_object(left) && is_object(right) {
            let mut joined = entries(left);
            joined.extend(entries(right));
            merged.insert(key.to_string(), Js::Obj(joined));
        }
    }
    for key in UNIONED {
        merged.insert(key.to_string(), union_lists(base.get(key), own.get(key)));
    }
    merged.insert("permissions".into(), merge_rules(base.get("permissions"), own.get("permissions"), Some(RULE_LISTS)));
    merged.insert("hooks".into(), merge_rules(base.get("hooks"), own.get("hooks"), None));
    Js::Obj(defined(merged))
}

fn joined_strings(left: &Js, right: &Js) -> Option<Js> {
    let strings = |value: &Js| value.as_arr().filter(|list| list.iter().all(|item| matches!(item, Js::Str(_)))).cloned();
    let (left, right) = (strings(left)?, strings(right)?);
    let mut out: Vec<Js> = Vec::new();
    for item in left.into_iter().chain(right) {
        if !out.contains(&item) {
            out.push(item);
        }
    }
    Some(Js::Arr(out))
}

fn desktop_lists(base: &Js, own: &Js) -> IndexMap<String, Js> {
    let mut out = IndexMap::new();
    if let Some(tools) = joined_strings(base.get("disabledBuiltinTools"), own.get("disabledBuiltinTools")) {
        out.insert("disabledBuiltinTools".to_string(), tools);
    }
    let (left, right) = (base.get("builtinToolPolicy"), own.get("builtinToolPolicy"));
    if is_object(left) && is_object(right) {
        let mut policy = IndexMap::new();
        for (key, value) in entries(left).into_iter().chain(entries(right)) {
            if matches!(value, Js::Str(_)) {
                policy.insert(key, value);
            }
        }
        for (key, value) in entries(left) {
            if value.as_str().is_some_and(|text| text != "allow") {
                policy.insert(key, value);
            }
        }
        out.insert("builtinToolPolicy".to_string(), Js::Obj(policy));
    }
    out
}

pub fn web_search_builtin(servers: &Js) -> Option<&Js> {
    servers.as_arr()?.iter().find(|server| !server.get("server").is_undefined() && server.get("server").as_str() == Some("websearch"))
}

fn desktop_servers(base: &Js, own: &Js) -> IndexMap<String, Js> {
    let (theirs, mine) = (items(base.get("managedMcpServers")), items(own.get("managedMcpServers")));
    if mine.is_empty() {
        return IndexMap::new();
    }
    let replaced = web_search_builtin(own.get("managedMcpServers")).and(web_search_builtin(base.get("managedMcpServers"))).cloned();
    let mut names: Vec<String> = Vec::new();
    let mut servers = Vec::new();
    for server in mine.into_iter().chain(theirs.into_iter().filter(|server| Some(server) != replaced.as_ref())) {
        let name = server.get("name").key_string();
        if !names.contains(&name) {
            names.push(name);
            servers.push(server);
        }
    }
    [("managedMcpServers".to_string(), Js::Arr(servers))].into_iter().collect()
}

fn merge_policy(base: &Policy, own: &Policy, layered: bool) -> Policy {
    let mut shallow = SHALLOW_MERGED.to_vec();
    if layered && !is_empty(own.cli.get("managedMcpServers")) {
        shallow.push("managedMcpServers");
    }
    let desktop = if base.desktop.truthy() || own.desktop.truthy() {
        let mut joined = entries(&base.desktop);
        joined.extend(entries(&own.desktop));
        joined.extend(desktop_lists(&base.desktop, &own.desktop));
        if layered {
            joined.extend(desktop_servers(&base.desktop, &own.desktop));
        }
        Js::Obj(joined)
    } else {
        Js::Undefined
    };
    let serve_to_desktop = match &own.serve_to_desktop {
        Js::Undefined | Js::Null => base.serve_to_desktop.clone(),
        own => own.clone(),
    };
    Policy { matcher: own.matcher.clone(), cli: merge_settings(&base.cli, &own.cli, &shallow), under_code: own.under_code, desktop, serve_to_desktop }
}

fn normal(value: &Js) -> Js {
    match value {
        Js::Arr(items) => {
            let mapped: Vec<Js> = items.iter().map(normal).collect();
            if mapped.iter().all(|item| matches!(item, Js::Str(_))) {
                let mut texts: Vec<String> = Vec::new();
                for item in mapped {
                    let item = item.key_string();
                    if !texts.contains(&item) {
                        texts.push(item);
                    }
                }
                texts.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
                Js::Arr(texts.into_iter().map(Js::Str).collect())
            } else {
                Js::Arr(mapped)
            }
        }
        Js::Obj(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
            Js::Obj(keys.into_iter().map(|key| (key.clone(), normal(&map[key]))).collect())
        }
        other => other.clone(),
    }
}

fn log_changes(label: &str, merged: &Js, own: &Js) {
    let stringify = |value: &Js| (!value.is_undefined()).then(|| normal(value).to_json());
    let changed: Vec<String> =
        entries(merged).iter().filter(|(key, value)| stringify(value) != stringify(own.get(key))).map(|(key, _)| key.clone()).collect();
    if !changed.is_empty() {
        log("info", &format!("{label} \u{2014} changed keys: {}", changed.join(", ")));
    }
}

fn merge_catch_all(policies: Vec<Policy>, layered: bool) -> Vec<Policy> {
    let Some(index) = policies.iter().position(|policy| catch_all(&policy.matcher)) else { return policies };
    if index != policies.len() - 1 {
        warn(&format!(
            "managed.policies[{index}] is a catch-all (match: {{}}) but is not the last entry \u{2014} policies after it will never match. Move it to the end."
        ));
    }
    let base = policies[index].clone();
    policies
        .iter()
        .enumerate()
        .map(|(at, policy)| {
            if at == index {
                return policy.clone();
            }
            let merged = merge_policy(&base, policy, layered);
            log_changes(&format!("managed.policies[{at}] after merge with catch-all base"), &merged.cli, &policy.cli);
            if !merged.desktop.is_undefined() {
                log_changes(&format!("managed.policies[{at}] desktop overlay after merge with catch-all base"), &merged.desktop, &policy.desktop);
            }
            merged
        })
        .collect()
}

fn read_settings_file(path: &str) -> Result<Js, String> {
    if path.is_empty() {
        return Ok(Js::Obj(IndexMap::new()));
    }
    let text = match std::fs::read(path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Js::Obj(IndexMap::new())),
        Err(_) => return Err(super::read_text(path).err().unwrap_or_default()),
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let parsed: serde_json::Value = serde_json::from_str(text)
        .map_err(|_| crate::chrome::jsc_json::parse_error(text).unwrap_or_else(|| "JSON Parse error: Unexpected EOF".into()))?;
    match &parsed {
        serde_json::Value::Object(_) => Ok(Js::from_value(&parsed)),
        other => {
            let kind = match other {
                serde_json::Value::Array(_) => "array",
                serde_json::Value::Null => "object",
                serde_json::Value::Bool(_) => "boolean",
                serde_json::Value::Number(_) => "number",
                _ => "string",
            };
            Err(format!("Managed settings file {path}: expected a JSON object, got {kind}"))
        }
    }
}

fn desktop_relevant(settings: &Js) -> bool {
    fn all_objects(value: &Js) -> bool {
        is_object(value) && entries(value).values().all(all_objects)
    }
    entries(settings).iter().any(|(key, value)| !["managedSourcesBehavior", "wslInheritsWindowsSettings"].contains(&key.as_str()) && !all_objects(value))
}

fn string_list(settings: &Js, key: &str) -> Option<Vec<String>> {
    let list = settings.get(key).as_arr()?;
    list.iter().map(|item| item.as_str().map(str::to_string)).collect()
}

fn strings_within(value: &Js, path: &str, depth: usize, out: &mut Vec<(String, String, bool)>) {
    if let Js::Str(text) = value {
        out.push((path.to_string(), text.clone(), false));
        return;
    }
    if depth > 4 {
        return;
    }
    let children: Vec<(String, Js)> = match value {
        Js::Obj(map) => map.iter().map(|(key, child)| (key.clone(), child.clone())).collect(),
        Js::Arr(list) => list.iter().enumerate().map(|(index, child)| (index.to_string(), child.clone())).collect(),
        _ => return,
    };
    for (key, child) in children {
        let escaped: String = key
            .chars()
            .map(|c| {
                let format = matches!(c, '\u{ad}' | '\u{600}'..='\u{605}' | '\u{61c}' | '\u{6dd}' | '\u{70f}' | '\u{890}' | '\u{891}' | '\u{8e2}' | '\u{180e}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{206f}' | '\u{feff}' | '\u{fff9}'..='\u{fffb}');
                if c.is_control() || format || c == '\u{2028}' || c == '\u{2029}' { format!("\\u{:04x}", c as u32) } else { c.to_string() }
            })
            .collect();
        let at = if path.is_empty() { escaped } else { format!("{path}.{escaped}") };
        out.push((at.clone(), key, true));
        strings_within(&child, &at, depth + 1, out);
    }
}

fn placeholder_warnings(settings: &Js, label: &str) {
    let mut found = Vec::new();
    strings_within(settings.get("managedMcpServers"), "", 0, &mut found);
    for (path, text, is_key) in found {
        if !is_key && text.contains("${") {
            warn(&format!("{label}: managedMcpServers.{path} contains a \"${{\" placeholder. Nothing fills it in, so Claude Code uses the text as written. Replace it with the actual value."));
        }
    }
}

fn desktop_home_warnings(desktop: &Js, label: &str) {
    if desktop.get("coworkTabEnabled") == &Js::Bool(false) {
        warn(&format!("{label}: from November 10, 2026 (12:00 PM PT), coworkTabEnabled no longer keeps Cowork off while desktopHome is not set: current versions of Claude Desktop then open Unified Claude with Cowork on."));
    }
    let chat = desktop.get("chatSessionRetentionDays");
    if !chat.is_undefined() && desktop.get("coworkSessionRetentionDays") != chat {
        warn(&format!("{label}: from November 10, 2026 (12:00 PM PT), while desktopHome is not set, current versions of Claude Desktop start new conversations as Cowork tasks. chatSessionRetentionDays does not delete Cowork tasks. coworkSessionRetentionDays does. To delete chats and Cowork tasks after the same number of days, set both to the same number."));
    }
}

pub(super) fn org_plugin_settings_list(settings: &Js) -> Option<Js> {
    let Js::Obj(record) = settings else { return None };
    let servers = match record.get("mcpServers") {
        None | Some(Js::Undefined) => IndexMap::new(),
        Some(Js::Obj(servers)) => servers.clone(),
        Some(_) => return None,
    };
    let list = servers
        .into_iter()
        .map(|(server, entry)| {
            let tools = match entry.get("toolPolicy") {
                Js::Obj(policy) => policy
                    .iter()
                    .map(|(tool, permission)| {
                        let permission = match permission.as_str() {
                            Some(value @ ("allow" | "ask" | "blocked")) => value,
                            _ => "blocked",
                        };
                        super::js::obj([("toolName", super::js::s(tool.clone())), ("permission", super::js::s(permission))])
                    })
                    .collect(),
                _ => Vec::new(),
            };
            super::js::obj([("serverName", super::js::s(server)), ("tools", Js::Arr(tools))])
        })
        .collect();
    Some(Js::Arr(list))
}

pub fn policies(config: &Js) -> Result<Option<Policies>, String> {
    let env = telemetry_env(config);
    let pricing = if schema::has_managed(config.get("managed")) { pushed_pricing(config) } else { None };
    let managed = config.get("managed");
    let layered = managed.get("policy_mode").as_str() == Some("layered");
    let mut raw_policies = Vec::new();
    let built: Vec<Policy> = if let Js::Arr(raw) = managed.get("policies") {
        if config.get("listen").get("public_url").is_undefined() && raw.iter().any(|policy| !policy.get("desktop").is_undefined()) {
            warn("managed.policies: listen.public_url is not set \u{2014} origin-pin hygiene is skipped at boot, so an origin-pinned overlay value would be silently dropped by desktops");
        }
        let mut problems = Vec::new();
        let base = raw.iter().find(|policy| catch_all(policy.get("match"))).and_then(|policy| policy.get("desktop").as_obj());
        let public_url = config.get("listen").get("public_url").as_str();
        let gateway_keys = schema::config().shape_keys();
        let policies: Vec<Policy> = raw
            .iter()
            .enumerate()
            .map(|(index, policy)| {
                let under_code = policy.get("underCode") == &Js::Bool(true);
                let label = format!("managed.policies[{index}].{}", if under_code { "code" } else { "cli" });
                let cli = policy.get("cli").clone();
                placeholder_warnings(&cli, &label);
                if layered {
                    for key in HELPER_KEYS {
                        if !cli.get(key).is_undefined() {
                            problems.push(format!("{label}.{key} can't be used with policy_mode: layered. A policy helper's output replaces the settings served here or adds to them, so it could drop another matching policy's deny rules. Remove it, or remove policy_mode."));
                        }
                    }
                    let limits: &[&str] = if catch_all(policy.get("match")) { &[] } else { HOOK_LIMITS };
                    for key in limits {
                        if !cli.get(key).is_undefined() {
                            problems.push(format!("{label}.{key} can't be used in this policy with policy_mode: layered. It limits every hook that a person is served, so it could switch off another matching policy's hooks. Move it to a match: {{}} policy, or remove policy_mode."));
                        }
                    }
                    let permissions = cli.get("permissions");
                    for list in RULE_LISTS {
                        for rule in items(permissions.get(list)) {
                            if let Some(rule) = rule.as_str().filter(|rule| carve_out(rule)) {
                                problems.push(format!("{label}.permissions.{list}: \"{rule}\" can't be used with policy_mode: layered. A rule whose path starts with \"!\" takes paths back out of the rules before it, and under layered those can be another matching policy's rules. Remove it and narrow the rule it carved out of, or remove policy_mode."));
                            }
                        }
                    }
                }
                let desktop = match policy.get("desktop") {
                    Js::Undefined => Js::Undefined,
                    Js::Obj(desktop) => {
                        let base = base.filter(|_| !catch_all(policy.get("match")));
                        let own: Vec<String> = policy.as_obj().into_iter().flat_map(IndexMap::keys).cloned().chain(["settings".to_string(), "code".to_string()]).chain(gateway_keys.iter().map(|key| key.to_string())).collect();
                        match super::desktop::overlay(desktop, &format!("managed.policies[{index}].desktop"), public_url, base, &own) {
                            Ok(served) => Js::Obj(served),
                            Err(error) => {
                                problems.push(error);
                                Js::Undefined
                            }
                        }
                    }
                    desktop => desktop.clone(),
                };
                Policy { matcher: policy.get("match").clone(), cli, under_code, desktop, serve_to_desktop: policy.get("serve_to_desktop").clone() }
            })
            .collect();
        if !problems.is_empty() {
            return Err(problems.join("\n"));
        }
        raw_policies = policies.clone();
        let merged = merge_catch_all(policies, layered);
        for (index, policy) in merged.iter().enumerate() {
            if !policy.desktop.is_undefined() && policy.desktop.get("coworkEgressAllowedHosts").is_undefined() {
                super::desktop::derived_egress_warnings(&policy.cli, &format!("managed.policies[{index}].{}", if policy.under_code { "code" } else { "cli" }));
            }
            if !policy.desktop.is_undefined() && policy.desktop.get("desktopHome").is_undefined() {
                desktop_home_warnings(&policy.desktop, &format!("managed.policies[{index}].desktop"));
            }
        }
        merged
    } else if let Some(path) = managed.get("settings").as_str().filter(|path| !path.is_empty()) {
        let cli = read_settings_file(path)?;
        placeholder_warnings(&cli, "managed settings");
        vec![Policy { matcher: Js::Obj(IndexMap::new()), cli, under_code: false, desktop: Js::Undefined, serve_to_desktop: Js::Undefined }]
    } else if env.is_some() {
        vec![Policy { matcher: Js::Obj(IndexMap::new()), cli: Js::Obj(IndexMap::new()), under_code: false, desktop: Js::Undefined, serve_to_desktop: Js::Undefined }]
    } else {
        return Ok(None);
    };
    let mut priced = 0;
    let total = built.len();
    let served = built.iter().map(|policy| std::sync::Arc::new(serve_policy(policy, &env, &pricing, &mut priced, layered))).collect::<Vec<_>>();
    if let Some(pricing) = &pricing {
        let multiplier = pricing.get("multiplier").and_then(Js::as_num).unwrap_or(1.0);
        log("info", &format!("pricing: pushing modelPricing (0 model(s), multiplier {}) to clients in {priced} of {total} managed policies", number(multiplier)));
    }
    Ok(Some(Policies { served, raw: raw_policies, env, pricing, merged: std::sync::Mutex::new(std::collections::HashMap::new()) }))
}

pub struct Route {
    pub ok: bool,
    pub list_skip: bool,
    pub error: String,
    pub model: String,
}

pub fn shown(model: &str) -> String {
    let printable: String = model.chars().filter(|c| (' '..='~').contains(c)).collect();
    if printable.len() > 128 {
        format!("{}...", &printable[..128])
    } else {
        printable
    }
}

fn base_bedrock_id(id: &str) -> Option<String> {
    let last = if id.starts_with("arn:") { id.rsplit('/').next().unwrap_or(id) } else { id };
    let prefix = ["us", "eu", "apac", "jp", "au", "us-gov", "global"].into_iter().find(|prefix| last.starts_with(&format!("{prefix}.anthropic.")));
    let base = prefix.map_or(last, |prefix| &last[prefix.len() + 1..]);
    base.starts_with("anthropic.").then(|| base.to_string())
}

fn listed(upstream: &Js, model: &str) -> bool {
    let Some(list) = upstream.get("models").as_arr() else { return true };
    let row = crate::model_catalog::by_provider_id(model).map(|entry| entry.key);
    let lower = model.to_lowercase();
    list.iter().any(|entry| {
        let entry = text(entry);
        let entry_lower = entry.to_lowercase();
        let parts: Vec<&str> = entry_lower.split('*').collect();
        let wildcard = parts.len() == 2 && lower.len() >= parts[0].len() + parts[1].len() && lower.starts_with(parts[0]) && lower.ends_with(parts[1]);
        entry_lower == lower || wildcard || (row.is_some() && crate::model_catalog::by_provider_id(entry).map(|entry| entry.key) == row)
    })
}

fn mapping<'a>(model: &str, models: &'a [Js]) -> Option<&'a Js> {
    let row = crate::model_catalog::by_provider_id(model).map(|entry| entry.key);
    let lower = model.to_lowercase();
    models.iter().find(|entry| {
        let id = text(entry.get("id"));
        id.to_lowercase() == lower || (row.is_some() && crate::model_catalog::by_provider_id(id).map(|entry| entry.key) == row)
    })
}

fn region_group(region: &str) -> &'static str {
    if region.starts_with("us-gov-") {
        "us-gov"
    } else if region.starts_with("us-") {
        "us"
    } else if region.starts_with("eu-") {
        "eu"
    } else if region.starts_with("ap-") {
        "apac"
    } else {
        "global"
    }
}

fn route(model: &str, upstream: &Js, models: &[Js], auto_include: bool) -> Route {
    resolve(model, upstream, models, auto_include, false)
}

/// The built-in row of `model`, if the operator lists the model or the gateway
/// includes it without that.
fn catalog_row(model: &str, listed: bool, auto_include: bool) -> Option<&'static crate::model_catalog::Entry> {
    crate::model_catalog::by_provider_id(model).filter(|row| listed || auto_include && !super::upstream::LISTED_ONLY.contains(&row.key))
}

pub fn resolve(model: &str, upstream: &Js, models: &[Js], auto_include: bool, cri: bool) -> Route {
    let refused = |list_skip: bool, error: String| Route { ok: false, list_skip, error, model: String::new() };
    let name = text(upstream.get("name"));
    if !listed(upstream, model) {
        return refused(true, if cri { format!("model {} is not available on this upstream", shown(model)) } else { format!("model {} is not served by upstream '{name}'", shown(model)) });
    }
    let entry = mapping(model, models);
    if let Some(mapped) = entry.and_then(|entry| entry.get("upstream_model").get(name).as_str()).filter(|mapped| !mapped.is_empty()) {
        return Route { ok: true, list_skip: false, error: String::new(), model: mapped.to_string() };
    }
    let provider = text(upstream.get("provider"));
    if let Some(row) = catalog_row(model, entry.is_some(), auto_include) {
        let region = text(upstream.get("region"));
        let us_like = region.is_empty() || region_group(region) == "us" || region.starts_with("ca-");
        let served = match provider {
            "anthropic" => Some(row.first_party.to_string()),
            "bedrock" if row.bedrock.is_some() && !us_like => row.bedrock.and_then(base_bedrock_id),
            other => row.on(other).map(str::to_string),
        };
        return match served {
            Some(model) => Route { ok: true, list_skip: false, error: String::new(), model },
            None => refused(false, if cri { format!("model {} is not available on this upstream", shown(model)) } else { format!("model {} is not available on {provider}", shown(model)) }),
        };
    }
    if entry.is_some() {
        return refused(false, if cri { format!("model {} is not configured for this upstream", shown(model)) } else { format!("model {} has no upstream_model.{name} configured", shown(model)) });
    }
    refused(false, format!("model {} is not in the operator's model allowlist", shown(model)))
}

pub fn upstream_takes(upstream: &Js, model: &str) -> bool {
    listed(upstream, model)
}

pub fn model_entry<'a>(model: &str, models: &'a [Js]) -> Option<&'a Js> {
    mapping(model, models)
}

const EFFORT_LEVELS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

const ALIASES: &[&str] = &["sonnet", "opus", "haiku", "fable", "best", "sonnet[1m]", "opus[1m]", "fable[1m]", "opusplan"];
const FAMILIES: &[&str] = &["sonnet", "opus", "haiku", "fable"];

fn strip_1m_suffix(model: &str) -> &str {
    match model.len().checked_sub(4) {
        Some(at) if model.is_char_boundary(at) && model[at..].eq_ignore_ascii_case("[1m]") => &model[..at],
        _ => model,
    }
}

pub fn warnings(config: &Js, served: Option<&[std::sync::Arc<Served>]>, get: crate::env_registry::Getter<'_>) -> Vec<String> {
    let mut out = Vec::new();
    let upstreams = items(config.get("upstreams"));
    let models = items(config.get("models"));
    let auto_include = config.get("auto_include_builtin_models").truthy();
    let code_tab = |policy: &Served| policy.under_code && policy.desktop_session;
    if config.get("load_test_mode").get("enabled").truthy() {
        out.push("load_test_mode is on: no model request is sent upstream and every reply is canned. Credential calls, such as AWS STS, still go out. Set load_test_mode.enabled: false (or remove the block) and restart before developers use this gateway".into());
    }
    if served.is_some_and(|served| served.iter().any(|policy| code_tab(policy))) {
        let origin = match config.get("listen").get("public_url") {
            Js::Undefined | Js::Null => Js::Str("<listen.public_url>".into()),
            set => set.clone(),
        };
        let needed = Js::Obj([("forceLoginGatewayUrl".to_string(), origin), ("parentSettingsBehavior".to_string(), Js::Str("merge".into()))].into_iter().collect());
        out.push(format!("settings in a code: block reach Claude Desktop's Code tab only on machines whose own Claude Code managed settings name this gateway and that reach it over HTTPS on a private network. On any other machine the Code tab doesn't start, where Claude Desktop bundles Claude Code v2.1.296 or later. An earlier one starts without them, and the docs list a few more such cases. Each machine's Claude Code managed settings need: {}. See \"Choose cli or code\" in the gateway configuration docs", needed.to_json()));
    }
    if served.is_some_and(|served| served.iter().any(|policy| code_tab(policy) && policy.serve_to_desktop == Js::Bool(false))) {
        out.push("serve_to_desktop: false is ignored in a file that has a code: block, so that policy's settings are served to Claude Desktop's Code tab too. Remove it, or write every block under cli: (terminal Claude Code only)".into());
    }
    let unguarded_bedrock = upstreams.iter().any(|upstream| upstream.get("provider").as_str() == Some("bedrock") && !upstream.get("guardrail").truthy());
    if unguarded_bedrock && served_json(served).to_lowercase().contains("x-amzn-bedrock-guardrailidentifier") {
        out.push("managed settings contain an X-Amzn-Bedrock-GuardrailIdentifier header. The gateway does not forward it to Bedrock and no bedrock upstream sets guardrail:, so the header has no effect. To apply a guardrail, set guardrail: on every bedrock upstream".into());
    }
    let admin = config.get("admin");
    if admin.get("pooled_priority_order").as_arr().is_some_and(|order| !order.is_empty()) && admin.get("pooled_conflict_rule").as_str() != Some("priority_list") {
        out.push("admin.pooled_priority_order is ignored unless admin.pooled_conflict_rule is priority_list".into());
    }
    let vertex: Vec<&str> = upstreams.iter().filter(|upstream| upstream.get("provider").as_str() == Some("vertex")).map(|upstream| text(upstream.get("name"))).collect();
    if !vertex.is_empty() {
        let short_window: Vec<&crate::model_catalog::Entry> = ["sonnet45", "sonnet40"].iter().filter_map(|key| crate::model_catalog::by_key(key)).collect();
        let mut named = Vec::new();
        for model in &models {
            for (upstream, id) in entries(model.get("upstream_model")) {
                let row = crate::model_catalog::by_provider_id(text(&id));
                if vertex.contains(&upstream.as_str()) && row.is_some_and(|row| short_window.iter().any(|short| short.key == row.key)) {
                    named.push(text(model.get("id")).to_string());
                }
            }
        }
        if auto_include
            && upstreams.iter().any(|upstream| {
                upstream.get("provider").as_str() == Some("vertex") && short_window.iter().any(|row| route(row.first_party, upstream, &models, true).ok)
            })
        {
            named.push("claude-sonnet-4-5 (via auto_include_builtin_models)".into());
        }
        if !named.is_empty() {
            let mut unique: Vec<String> = Vec::new();
            for name in named {
                if !unique.contains(&name) {
                    unique.push(name);
                }
            }
            out.push(format!("vertex upstream serves {}: Sonnet 4.5/Sonnet 4 do not support 1M context on Vertex \u{2014} requests with the context-1m beta (the [1m] model suffix) for these models will be rejected with a 400. Vertex 1M lineup: Opus 4.6+/Sonnet 4.6.", unique.join(", ")));
        }
    }
    for upstream in &upstreams {
        let name = text(upstream.get("name"));
        let provider = text(upstream.get("provider"));
        if let Some(list) = upstream.get("models").as_arr() {
            for entry in list.iter().map(text) {
                if entry.contains('*') {
                    let mut only = entries(upstream);
                    only.insert("models".into(), Js::Arr(vec![Js::Str(entry.into())]));
                    let narrowed = Js::Obj(only);
                    let candidates = models.iter().map(|model| text(model.get("id")).to_string()).chain(crate::model_catalog::ENTRIES.iter().map(|row| row.first_party.to_string()));
                    if !candidates.into_iter().any(|candidate| route(&candidate, &narrowed, &models, auto_include).ok) {
                        out.push(format!("upstream '{name}' lists '{entry}' in models, but no model it matches can be sent there. Check the spelling."));
                    }
                    continue;
                }
                let answer = route(entry, upstream, &models, auto_include);
                if !answer.ok {
                    out.push(format!(
                        "upstream '{name}' lists '{entry}' in models, but that entry routes no model there ({}). Check the spelling, list the model as clients name it, or map it with a top-level models[] entry whose upstream_model.{name} is {}.",
                        answer.error.replacen("the operator's", "your", 1),
                        if provider == "mantle" { "its Mantle id" } else { "the id that upstream takes" }
                    ));
                }
            }
        }
        for model in &models {
            if model.get("upstream_model").get(name).is_undefined() {
                continue;
            }
            let id = text(model.get("id"));
            let answer = route(id, upstream, &models, auto_include);
            if !answer.ok && answer.list_skip {
                out.push(format!("models[] entry '{id}' sets upstream_model.{name}, but '{id}' is not in upstream '{name}' models, so that mapping never applies. Add '{id}' to the upstream's models list, or remove that mapping."));
            }
        }
        for other in &upstreams {
            if provider != "mantle" || other.get("provider").as_str() != Some("bedrock") {
                continue;
            }
            let attributed = |upstream: &Js| upstream.get("assume_role").get("session_name").truthy();
            let (set, unset) = if attributed(upstream) { (upstream, other) } else { (other, upstream) };
            if attributed(set) && !attributed(unset) {
                let unset_name = text(unset.get("name"));
                out.push(format!(
                    "upstream '{}' sets assume_role.session_name for per-developer AWS attribution, but upstream '{unset_name}' sets none, so the requests '{unset_name}' serves are not attributed per developer. Set assume_role (role_arn and session_name) on '{unset_name}' too, with a role that allows the {} actions.",
                    text(set.get("name")),
                    if unset.get("provider").as_str() == Some("mantle") { "bedrock-mantle" } else { "bedrock" }
                ));
            }
        }
    }
    let start_model = crate::model_catalog::alias_default("opus", "gateway").and_then(crate::model_catalog::by_provider_id).map(|row| if row.gateway.is_empty() { row.first_party } else { row.gateway });
    let mut left_out = Vec::new();
    for (index, policy) in served.unwrap_or_default().iter().enumerate() {
        let settings = &policy.settings;
        let mut levels: Vec<(String, Js)> = vec![("maxEffortLevel".into(), settings.get("maxEffortLevel").clone())];
        for (model, row) in entries(settings.get("modelSettings")) {
            if is_object(&row) {
                levels.push((format!("modelSettings.{model}.maxEffortLevel"), row.get("maxEffortLevel").clone()));
            }
        }
        for (key, level) in levels {
            if !level.is_undefined() && !level.as_str().is_some_and(|level| EFFORT_LEVELS.contains(&level)) {
                out.push(format!(
                    "managed policy {index} {key} is not one of {}, so Claude Code ignores it. Fix the value, or upgrade the gateway if the level was added in a newer Claude Code.",
                    EFFORT_LEVELS.join(", ")
                ));
            }
        }
        let Some(available) = &policy.available_models else { continue };
        if available.is_empty() {
            out.push(format!("managed policy {index} availableModels is an empty list. Claude Code reads that as \"Default model only\", but the gateway checks requests against the list itself, so every inference request for this role will be rejected, Default included. List the models this role may use."));
            continue;
        }
        let aliases: Vec<&String> = available
            .iter()
            .filter(|entry| {
                let lower = super::zod::js_trim(entry).to_lowercase();
                ALIASES.contains(&lower.as_str()) && !FAMILIES.contains(&lower.as_str())
            })
            .collect();
        if !aliases.is_empty() {
            let effect = if aliases.len() == available.len() {
                "so every inference request for this role will be rejected"
            } else {
                "so these entries never match (other entries in the list still do)"
            };
            out.push(format!(
                "managed policy {index} availableModels contains {} \u{2014} the CLI resolves these aliases when picking a model, but the gateway matches the raw request string, {effect}. List concrete model ids or family aliases (fable/opus/sonnet/haiku) instead.",
                aliases.iter().map(|alias| format!("'{alias}'")).collect::<Vec<_>>().join(", ")
            ));
        }
        let env = settings.get("env");
        let pinned = matches!(settings.get("model"), Js::Str(_))
            || settings.get("enforceAvailableModels") == &Js::Bool(true)
            || settings.get("availableModelsMatch").as_str() == Some("exact")
            || ["ANTHROPIC_MODEL", "ANTHROPIC_DEFAULT_MODEL", "ANTHROPIC_DEFAULT_OPUS_MODEL"].iter().any(|name| matches!(env.get(name), Js::Str(_)));
        if start_model.is_some_and(|start| !pinned && !super::upstream::allowed(start, available, None)) {
            left_out.push(index);
        }
    }
    if let (Some(start), false) = (start_model, left_out.is_empty()) {
        let named = if left_out.len() == 1 { format!("policy {}", left_out[0]) } else { format!("policies {}", left_out.iter().map(usize::to_string).collect::<Vec<_>>().join(", ")) };
        out.push(format!("managed {named}: availableModels leaves out {start}, the model Claude Code (as of this release) starts on when nobody has picked one, and neither model nor enforceAvailableModels is set, so those developers get a 400 on every request until they pick a listed model with /model. Add enforceAvailableModels: true so the Default option resolves to a listed model, or set model."));
    }
    let open: Vec<&Js> = upstreams.iter().filter(|upstream| !upstream.get("groups").truthy()).collect();
    for model in &models {
        let id = text(model.get("id"));
        if crate::model_catalog::by_provider_id(id).is_some()
            || !open.iter().any(|upstream| route(id, upstream, &models, auto_include).ok)
            || upstreams.iter().all(|upstream| model.get("upstream_model").get(text(upstream.get("name"))).truthy())
        {
            continue;
        }
        let lower = id.to_lowercase();
        let (mut listing, mut others) = (Vec::new(), Vec::new());
        for (index, policy) in served.unwrap_or_default().iter().enumerate() {
            let Some(available) = &policy.available_models else { continue };
            if available.iter().any(|entry| strip_1m_suffix(&super::zod::js_trim(entry).to_lowercase()) == lower) {
                listing.push(format!("managed.policies[{index}]"));
            } else if super::upstream::role_refusal(id, policy, Some(model)).is_none() {
                others.push(format!("managed.policies[{index}]"));
            }
        }
        if !listing.is_empty() && !others.is_empty() {
            out.push(format!(
                "model '{id}' is listed by name in availableModels of {}, but developers under {} can use it too. An availableModels entry can also match ids that it does not name: a family word such as opus matches ids with that word in them and, unless availableModelsMatch is exact, a model name matches ids that begin with it. If this model is meant only for the policies that list it, map it only to upstreams that set groups, which serve only the IdP groups they list, or rename it so that no other policy's entries match it.",
                listing.join(", "),
                others.join(", ")
            ));
        }
    }
    let (gov, commercial): (Vec<&Js>, Vec<&Js>) =
        upstreams.iter().partition(|upstream| upstream.as_obj().is_some_and(|map| map.contains_key("region")) && text(upstream.get("region")).starts_with("us-gov-"));
    for upstream in &gov {
        let groups = upstream.get("groups").as_arr();
        let reachable: Vec<&&Js> = commercial
            .iter()
            .filter(|other| match (groups, other.get("groups").as_arr()) {
                (None, _) | (_, None) => true,
                (Some(own), Some(theirs)) => own.iter().any(|group| theirs.contains(group)),
            })
            .collect();
        if !reachable.is_empty() {
            let name = text(upstream.get("name"));
            out.push(format!(
                "upstream '{name}' is in AWS GovCloud (its region starts with us-gov-), but developers it serves can also use these upstreams outside GovCloud: {}. Their whole conversation can go there without notice, for example when they pick a model served there, or when a request or token count for a model both serve fails and the gateway fails over. To keep each developer on one side, set groups on '{name}' and on each upstream named here, so that no group is listed on both sides and no developer belongs to groups on both sides.",
                reachable.iter().map(|other| format!("'{}'", text(other.get("name")))).collect::<Vec<_>>().join(", ")
            ));
        }
    }
    for (provider, variable) in [("bedrock", "ANTHROPIC_BEDROCK_BASE_URL"), ("vertex", "ANTHROPIC_VERTEX_BASE_URL"), ("foundry", "ANTHROPIC_FOUNDRY_BASE_URL")] {
        let defaulted: Vec<&Js> =
            upstreams.iter().filter(|upstream| upstream.get("provider").as_str() == Some(provider) && !upstream.get("base_url").truthy()).collect();
        if crate::env_registry::env_str_in(get, variable).is_some() && !defaulted.is_empty() {
            out.push(format!(
                "{variable} is set in the gateway's environment, but the gateway does not read it. Model requests to every {provider} upstream that has no base_url ({}) go to the provider's default endpoint for that upstream. Earlier gateway versions read it. To send those requests to the variable's URL, copy the URL into base_url on each of these upstreams. Remove the variable to stop this warning.",
                defaulted.iter().map(|upstream| format!("'{}'", text(upstream.get("name")))).collect::<Vec<_>>().join(", ")
            ));
        }
    }
    let forwarding: Vec<&Js> =
        upstreams.iter().filter(|upstream| upstream.get("provider").as_str() == Some("anthropic") && upstream.get("forward_user_identity").truthy()).collect();
    let oidc = config.get("oidc");
    if !oidc.is_undefined() {
        for upstream in &forwarding {
            out.push(format!(
                "upstream '{}' has forward_user_identity: true \u{2014} every forwarded request carries the signed-in developer's IdP subject and email as headers to {} (x-litellm-end-user-id is the email and is omitted for a user whose IdP token has none; set oidc.email_claim if your IdP puts it under another claim name)",
                text(upstream.get("name")),
                upstream.get("base_url").key_string()
            ));
        }
    }
    let cri = config.get("cri");
    if cri.truthy() && !cri.get("enabled").truthy() {
        out.push("a cri: block is present but cri.enabled is not true \u{2014} customer-routed inference is OFF and the block (org_allowlist, policy webhook) is inert".into());
    }
    if oidc.is_undefined() {
        let mut inert = Vec::new();
        if served.is_some_and(|served| !served.is_empty()) {
            inert.push("managed: policies (no session principal can ever reach /managed/settings or /user/bootstrap)".to_string());
        }
        if admin.truthy() {
            inert.push("admin: spend limits (the spend limits it manages bind session principals only, and no session principal can exist)".into());
        }
        if !items(config.get("telemetry").get("forward_to")).is_empty() {
            inert.push("telemetry.forward_to (the OTLP relay sits behind the session wall)".into());
        }
        if !forwarding.is_empty() {
            inert.push(format!(
                "forward_user_identity on upstream {} (identity headers name a signed-in developer, and no session principal can exist, so none are ever sent)",
                forwarding.iter().map(|upstream| format!("'{}'", text(upstream.get("name")))).collect::<Vec<_>>().join(", ")
            ));
        }
        if !config.get("login_notice").is_undefined() {
            inert.push("login_notice (no one can sign in, so no one sees it)".into());
        }
        if !inert.is_empty() {
            out.push(format!(
                "oidc is not configured (CRI-only deployment), so no gateway session JWT can ever be minted and these configured sections are inert: {}. Remove them, or configure oidc if developer sign-in is intended.",
                inert.join("; ")
            ));
        }
    }
    if cri.truthy() {
        for org in items(cri.get("org_allowlist")) {
            let org = text(&org);
            if !uuid_like(org) {
                out.push(format!("cri.org_allowlist entry '{org}' does not look like a UUID (8-4-4-4-12) \u{2014} Anthropic organization identifiers are canonical UUIDs, so this entry will almost certainly never match any caller's signed org claim, and every caller from the intended org will be denied (cri_org_not_allowed)"));
            }
        }
    }
    if let Some(served) = served {
        if !served.iter().any(|policy| !policy.desktop.is_undefined()) {
            out.push("no managed policy carries a desktop: block \u{2014} Claude Desktop clients will be rejected by /user/bootstrap until a policy opts in".into());
        }
        let outside = served.iter().any(|policy| !policy.desktop.is_undefined() && !policy.under_code && !entries(&policy.settings).is_empty());
        if outside && !served.iter().any(|policy| policy.serve_to_desktop == Js::Bool(false)) {
            out.push("Claude Code settings outside a code: block do not reach the Code tab of a Claude Desktop connected through bootstrapUrl, even with serve_to_desktop: true. To reach it, write every policy's block under code:. That also changes how Claude Desktop runs Cowork and Chat: read \"Choose cli or code\" in the gateway configuration docs first. serve_to_desktop: false silences this and serves Claude Desktop sessions nothing".into());
        }
    }
    let multiplier = config.get("pricing").get("multiplier").as_num().unwrap_or(1.0);
    if multiplier > 1.0 {
        let shown = number(multiplier);
        let mut line = format!("pricing.multiplier is {shown}, a markup.");
        if admin.truthy() {
            line.push_str(&format!(" Spend limits count {shown}\u{d7} the price, so developers reach them sooner. Raise the caps if that is not intended."));
        }
        if served.is_some_and(|served| !served.is_empty()) {
            line.push_str(" Claude Code clients older than v2.1.270 ignore a multiplier above 1 and show costs without the markup.");
        }
        out.push(line);
    }
    out
}

fn uuid_like(text: &str) -> bool {
    let groups: Vec<&str> = text.split('-').collect();
    groups.len() == 5
        && groups.iter().zip([8, 4, 4, 4, 12]).all(|(group, length)| group.len() == length && group.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
}

fn served_json(served: Option<&[std::sync::Arc<Served>]>) -> String {
    let Some(served) = served else { return "null".into() };
    Js::Arr(
        served
            .iter()
            .map(|policy| {
                Js::Obj(
                    [("match", policy.matcher.clone()), ("settings", policy.settings.clone()), ("desktop", policy.desktop.clone())]
                        .into_iter()
                        .map(|(key, value)| (key.to_string(), value))
                        .collect(),
                )
            })
            .collect(),
    )
    .to_json()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn yaml(text: &str) -> Js {
        super::super::yaml::parse(text).unwrap()
    }

    #[test]
    fn a_catch_all_merge_names_the_keys_it_changed() {
        let base = Policy { matcher: yaml("{}"), cli: yaml("{env: {A: '1'}, deniedModels: [x]}"), under_code: false, desktop: Js::Undefined, serve_to_desktop: Js::Undefined };
        let own = Policy { matcher: yaml("{groups: [g]}"), cli: yaml("{env: {B: '2'}, model: opus}"), under_code: false, desktop: Js::Undefined, serve_to_desktop: Js::Undefined };
        let merged = merge_policy(&base, &own, false);
        assert_eq!(merged.cli.to_json(), r#"{"env":{"A":"1","B":"2"},"deniedModels":["x"],"model":"opus"}"#);
        assert!(carve_out("Read(./!secret/**)") && carve_out("Edit(!x)") && !carve_out("Read(x)"));
    }

    #[test]
    fn routing_follows_the_upstream_models_list() {
        let upstream = yaml("{name: v, provider: vertex, region: us-east5, project_id: p, models: ['claude-sonnet-4-5*']}");
        assert!(route("claude-sonnet-4-5", &upstream, &[], true).ok);
        let miss = route("claude-opus-4-1", &upstream, &[], true);
        assert!(!miss.ok && miss.list_skip && miss.error == "model claude-opus-4-1 is not served by upstream 'v'");
        assert!(uuid_like("123e4567-e89b-12d3-a456-426614174000") && !uuid_like("acme"));
    }

    #[test]
    fn a_gateway_serves_the_5_6_models_only_when_its_models_list_names_them() {
        let upstream = yaml("{name: a, provider: anthropic}");
        for model in ["claude-opus-5-6", "claude-sonnet-5-6"] {
            assert!(!route(model, &upstream, &[], true).ok, "{model} is not listed");
            let served = route(model, &upstream, &[yaml(&format!("{{id: {model}}}"))], true);
            assert!(served.ok && served.model == model, "{model}: {}", served.error);
        }
        assert!(route("claude-opus-5-5", &upstream, &[], true).ok);
    }

    #[test]
    fn a_cri_only_config_hears_the_reference_warnings_in_order() {
        let text = "listen: {host: 127.0.0.1}\nupstreams:\n  - {provider: anthropic, auth: {api_key: k}}\n  - {provider: bedrock, name: gov, region: us-gov-west-1}\nsession: {jwt_secret: \"0123456789abcdef0123456789abcdef\"}\nstore: {postgres_url: postgres://db/gw}\ncri: {enabled: true, audience: [a], org_allowlist: [acme]}\nload_test_mode: {enabled: true}\nadmin: {pooled_priority_order: [g]}\n";
        let config = super::super::schema::config().parse(&yaml(text)).unwrap();
        let served = policies(&config).unwrap();
        assert!(served.is_none());
        let found = warnings(&config, None, &|_| None);
        let found: Vec<&str> = found.iter().map(String::as_str).collect();
        assert_eq!(
            found,
            [
                "load_test_mode is on: no model request is sent upstream and every reply is canned. Credential calls, such as AWS STS, still go out. Set load_test_mode.enabled: false (or remove the block) and restart before developers use this gateway",
                "admin.pooled_priority_order is ignored unless admin.pooled_conflict_rule is priority_list",
                "upstream 'gov' is in AWS GovCloud (its region starts with us-gov-), but developers it serves can also use these upstreams outside GovCloud: 'anthropic'. Their whole conversation can go there without notice, for example when they pick a model served there, or when a request or token count for a model both serve fails and the gateway fails over. To keep each developer on one side, set groups on 'gov' and on each upstream named here, so that no group is listed on both sides and no developer belongs to groups on both sides.",
                "oidc is not configured (CRI-only deployment), so no gateway session JWT can ever be minted and these configured sections are inert: admin: spend limits (the spend limits it manages bind session principals only, and no session principal can exist). Remove them, or configure oidc if developer sign-in is intended.",
                "cri.org_allowlist entry 'acme' does not look like a UUID (8-4-4-4-12) \u{2014} Anthropic organization identifiers are canonical UUIDs, so this entry will almost certainly never match any caller's signed org claim, and every caller from the intended org will be denied (cri_org_not_allowed)",
            ]
        );
    }

    #[test]
    fn json_log_lines_carry_severity_time_and_message() {
        assert_eq!(render("warn", "two\nlines", "2026-12-09T00:00:00.000Z", true), r#"{"severity":"WARNING","time":"2026-12-09T00:00:00.000Z","message":"two\nlines"}"#);
        assert_eq!(render("info", "ok", "2026-12-09T00:00:00.000Z", true), r#"{"severity":"INFO","time":"2026-12-09T00:00:00.000Z","message":"ok"}"#);
        assert_eq!(render("error", "two\nlines", "2026-12-09T00:00:00.000Z", false), "[gateway] 2026-12-09T00:00:00.000Z error two\\nlines");
    }

    fn loaded(upstreams: &str, extra: &str) -> Js {
        let text = format!("listen: {{host: 127.0.0.1}}\nupstreams:\n{upstreams}session: {{jwt_secret: \"0123456789abcdef0123456789abcdef\"}}\nstore: {{postgres_url: postgres://db/gw}}\noidc: {{issuer: https://idp.example.com, client_id: gw, client_secret: s}}\n{extra}");
        super::super::schema::config().parse(&yaml(&text)).unwrap()
    }

    const ANTHROPIC: &str = "  - {provider: anthropic, auth: {api_key: k}}\n";

    fn said(needle: &str) -> bool {
        LINES.lock().unwrap().iter().any(|line| line.contains(needle))
    }

    fn groups(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn a_record_form_org_plugin_settings_is_served_as_the_desktop_list() {
        use super::super::js::{obj, s};
        let extra = "managed:\n  policies:\n    - match: {}\n      cli: {}\n      desktop:\n        orgPluginSettings: {mcpServers: {github: {toolPolicy: {create_issue: allow, delete_repo: ask-session}}, odd: {}}}\n        dictationEnabled: true\n";
        let served = policies(&loaded(ANTHROPIC, extra)).unwrap().unwrap();
        assert_eq!(
            served.raw[0].desktop.get("orgPluginSettings").to_json(),
            r#"[{"serverName":"github","tools":[{"toolName":"create_issue","permission":"allow"},{"toolName":"delete_repo","permission":"ask"}]},{"serverName":"odd","tools":[]}]"#
        );
        assert_eq!(served.raw[0].desktop.get("dictationEnabled"), &Js::Bool(true));
        assert!(said("managed.policies[0].desktop: orgPluginSettings is served in the array form, read by Claude Desktop 1.15200.0 and later; older desktops ignore it and enforce no plugin tool policy"));
        assert!(said("managed.policies[0].desktop: dictationEnabled is set, but this gateway has no dictation route, so the dictation control in Claude Desktop will fail; remove the key"));
        assert!(said("managed.policies[0].desktop: orgPluginSettings as a {\"mcpServers\": {…}} record is deprecated and stops being accepted on October 7, 2026 (12:00 PM PT); use the array form"));
        let list = Js::Arr(vec![obj([("serverName", s("x")), ("tools", Js::Arr(Vec::new()))])]);
        assert_eq!(org_plugin_settings_list(&list), None, "the list form is served as written");
        assert_eq!(org_plugin_settings_list(&obj([("mcpServers", Js::Arr(Vec::new()))])), None, "a record that does not parse is served as written");
    }

    #[test]
    fn layered_policies_merge_every_match_over_the_ones_below_it() {
        let listed = "  policies:\n    - match: {groups: [eng]}\n      cli: {env: {TEAM: eng}, model: opus, permissions: {deny: [\"Bash(rm *)\"]}}\n    - match: {groups: [oncall]}\n      cli: {env: {PAGER: '1'}, model: sonnet, permissions: {deny: [WebFetch]}}\n    - match: {}\n      cli: {env: {ORG: acme}}\n";
        let layered = policies(&loaded(ANTHROPIC, &format!("managed:\n  policy_mode: layered\n{listed}"))).unwrap().unwrap();
        let matched = layered.matching(&groups(&["eng", "oncall"]), None).unwrap();
        assert_eq!((matched.index, matched.indexes.clone()), (0, Some(vec![0, 1, 2])));
        let settings = &matched.policy.settings;
        assert_eq!(settings.get("env").to_json(), r#"{"ORG":"acme","PAGER":"1","TEAM":"eng"}"#);
        assert_eq!(settings.get("model").as_str(), Some("opus"));
        assert_eq!(settings.get("permissions").get("deny").to_json(), r#"["WebFetch","Bash(rm *)"]"#);
        let first = policies(&loaded(ANTHROPIC, &format!("managed:\n{listed}"))).unwrap().unwrap();
        let matched = first.matching(&groups(&["eng", "oncall"]), None).unwrap();
        assert_eq!((matched.index, matched.indexes.clone()), (0, None));
        assert_eq!(matched.policy.settings.get("env").to_json(), r#"{"ORG":"acme","TEAM":"eng"}"#);
        let refused = policies(&loaded(ANTHROPIC, "managed:\n  policy_mode: layered\n  policies:\n    - match: {groups: [eng]}\n      cli: {disableAllHooks: true, permissions: {deny: [\"Read(!./secret/**)\"]}}\n")).err().unwrap();
        assert_eq!(refused, "managed.policies[0].cli.disableAllHooks can't be used in this policy with policy_mode: layered. It limits every hook that a person is served, so it could switch off another matching policy's hooks. Move it to a match: {} policy, or remove policy_mode.\nmanaged.policies[0].cli.permissions.deny: \"Read(!./secret/**)\" can't be used with policy_mode: layered. A rule whose path starts with \"!\" takes paths back out of the rules before it, and under layered those can be another matching policy's rules. Remove it and narrow the rule it carved out of, or remove policy_mode.");
    }

    #[test]
    fn layered_managed_mcp_servers_add_up_over_every_match_the_catch_all_included() {
        let listed = "  policies:\n    - match: {groups: [eng]}\n      cli: {managedMcpServers: {docs: {type: http, url: \"https://docs.example.com/mcp\"}}}\n      desktop: {managedMcpServers: [{name: docs, url: \"https://docs.example.com/mcp\"}, {name: mysearch, server: websearch, provider: exa, headersHelper: /opt/exa-key}], disabledBuiltinTools: [Bash], builtinToolPolicy: {WebFetch: allow, Write: ask}}\n    - match: {groups: [oncall]}\n      cli: {managedMcpServers: {pager: {type: http, url: \"https://pager.example.com/mcp\"}}}\n    - match: {}\n      cli: {managedMcpServers: {wiki: {type: http, url: \"https://wiki.example.com/mcp\"}}}\n      desktop: {managedMcpServers: [{name: wiki, url: \"https://wiki.example.com/mcp\"}, {name: search, server: websearch, provider: brave, headersHelper: /opt/brave-key}], disabledBuiltinTools: [WebFetch], builtinToolPolicy: {WebFetch: ask, Write: allow}}\n";
        let names_of = |servers: &Js| items(servers).iter().map(|server| server.get("name").key_string()).collect::<Vec<_>>();
        let layered = policies(&loaded(ANTHROPIC, &format!("managed:\n  policy_mode: layered\n{listed}"))).unwrap().unwrap();
        let matched = layered.matching(&groups(&["eng", "oncall"]), None).unwrap();
        let servers: Vec<String> = entries(matched.policy.settings.get("managedMcpServers")).keys().cloned().collect();
        assert_eq!(servers, ["wiki", "pager", "docs"]);
        let desktop = &matched.policy.desktop;
        assert_eq!(names_of(desktop.get("managedMcpServers")), ["docs", "mysearch", "wiki"], "the policy's own web search built-in replaces the base's");
        assert_eq!(desktop.get("disabledBuiltinTools").to_json(), r#"["WebFetch","Bash"]"#);
        assert_eq!(desktop.get("builtinToolPolicy").to_json(), r#"{"WebFetch":"ask","Write":"ask"}"#);
        let first = policies(&loaded(ANTHROPIC, &format!("managed:\n{listed}"))).unwrap().unwrap();
        let matched = first.matching(&groups(&["eng", "oncall"]), None).unwrap();
        let servers: Vec<String> = entries(matched.policy.settings.get("managedMcpServers")).keys().cloned().collect();
        assert_eq!(servers, ["docs"], "first_match: the policy's own servers replace the catch-all's");
        assert_eq!(names_of(matched.policy.desktop.get("managedMcpServers")), ["docs", "mysearch"]);
    }

    #[test]
    fn a_guardrail_header_in_managed_settings_without_a_bedrock_guardrail_is_warned_about() {
        let managed = "managed:\n  policies:\n    - match: {}\n      cli: {env: {ANTHROPIC_CUSTOM_HEADERS: \"X-Amzn-Bedrock-GuardrailIdentifier: gr-9\"}}\n";
        let message = "managed settings contain an X-Amzn-Bedrock-GuardrailIdentifier header. The gateway does not forward it to Bedrock and no bedrock upstream sets guardrail:, so the header has no effect. To apply a guardrail, set guardrail: on every bedrock upstream".to_string();
        let config = loaded("  - {provider: bedrock, name: bed, region: us-east-1}\n", managed);
        let served = policies(&config).unwrap().unwrap();
        assert!(warnings(&config, Some(served.served.as_slice()), &|_| None).contains(&message));
        let guarded = loaded("  - {provider: bedrock, name: bed, region: us-east-1, guardrail: {id: gr-9, version: \"1\"}}\n", managed);
        let served = policies(&guarded).unwrap().unwrap();
        assert!(!warnings(&guarded, Some(served.served.as_slice()), &|_| None).contains(&message));
    }

    #[test]
    fn provider_base_url_variables_are_named_as_unread_where_an_upstream_has_no_base_url() {
        let upstreams = "  - {provider: vertex, name: v1, region: us-east5, project_id: p, auth: {access_token: t}}\n  - {provider: vertex, name: v2, region: us-east5, project_id: p, base_url: \"https://proxy.example.com/v1\", auth: {access_token: t}}\n  - {provider: bedrock, name: b1, region: us-east-1}\n";
        let config = loaded(upstreams, "");
        let env = |name: &str| (name == "ANTHROPIC_VERTEX_BASE_URL").then(|| "https://vertex-proxy.example.com".to_string());
        let found = warnings(&config, None, &env);
        assert!(found.contains(&"ANTHROPIC_VERTEX_BASE_URL is set in the gateway's environment, but the gateway does not read it. Model requests to every vertex upstream that has no base_url ('v1') go to the provider's default endpoint for that upstream. Earlier gateway versions read it. To send those requests to the variable's URL, copy the URL into base_url on each of these upstreams. Remove the variable to stop this warning.".to_string()));
        assert!(!found.iter().any(|line| line.starts_with("ANTHROPIC_BEDROCK_BASE_URL")));
        assert!(!warnings(&config, None, &|_| None).iter().any(|line| line.contains("_BASE_URL is set")));
    }

    #[test]
    fn govcloud_upstreams_reachable_beside_commercial_ones_are_named() {
        let mixed = loaded("  - {provider: bedrock, name: gov, region: us-gov-west-1}\n  - {provider: bedrock, name: com, region: us-east-1}\n  - {provider: anthropic, name: api, auth: {api_key: k}, groups: [eng]}\n", "");
        let found = warnings(&mixed, None, &|_| None);
        assert!(found.iter().any(|line| line.starts_with("upstream 'gov' is in AWS GovCloud (its region starts with us-gov-), but developers it serves can also use these upstreams outside GovCloud: 'com', 'api'. Their whole conversation can go there without notice")));
        let split = loaded("  - {provider: bedrock, name: gov, region: us-gov-west-1, groups: [fed]}\n  - {provider: bedrock, name: com, region: us-east-1, groups: [eng]}\n", "");
        assert!(!warnings(&split, None, &|_| None).iter().any(|line| line.contains("AWS GovCloud")));
        let env = |name: &str| (name == "ANTHROPIC_BEDROCK_BASE_URL").then(|| "https://b.example.com".to_string());
        assert!(warnings(&split, None, &env).iter().any(|line| line.starts_with("ANTHROPIC_BEDROCK_BASE_URL is set in the gateway's environment, but the gateway does not read it. Model requests to every bedrock upstream that has no base_url ('gov', 'com')")));
    }

    #[test]
    fn available_models_that_are_empty_or_leave_out_the_start_up_model_are_warned_about() {
        let managed = "managed:\n  policies:\n    - match: {groups: [a]}\n      cli: {availableModels: []}\n    - match: {groups: [b]}\n      cli: {availableModels: [claude-sonnet-5-5]}\n    - match: {groups: [c]}\n      cli: {availableModels: [claude-sonnet-5-5], model: claude-sonnet-5-5}\n    - match: {groups: [d]}\n      cli: {availableModels: [opus]}\n    - match: {groups: [e]}\n      cli: {availableModels: [haiku], env: {ANTHROPIC_MODEL: claude-haiku-4-5}}\n    - match: {}\n      cli: {availableModels: [claude-haiku-4-5]}\n";
        let config = loaded(ANTHROPIC, managed);
        let served = policies(&config).unwrap().unwrap();
        let found = warnings(&config, Some(served.served.as_slice()), &|_| None);
        assert!(found.contains(&"managed policy 0 availableModels is an empty list. Claude Code reads that as \"Default model only\", but the gateway checks requests against the list itself, so every inference request for this role will be rejected, Default included. List the models this role may use.".to_string()));
        assert!(found.contains(&"managed policies 1, 5: availableModels leaves out claude-opus-5-5, the model Claude Code (as of this release) starts on when nobody has picked one, and neither model nor enforceAvailableModels is set, so those developers get a 400 on every request until they pick a listed model with /model. Add enforceAvailableModels: true so the Default option resolves to a listed model, or set model.".to_string()), "{found:#?}");
    }

    #[test]
    fn a_custom_model_listed_by_name_but_reachable_from_another_policy_is_named() {
        let upstreams = "  - {provider: anthropic, name: main, auth: {api_key: k}}\n  - {provider: anthropic, name: side, groups: [x], auth: {api_key: k}}\n";
        let managed = "models:\n  - {id: acme-coder, upstream_model: {main: acme-coder-v1}}\nmanaged:\n  policies:\n    - match: {groups: [a]}\n      cli: {availableModels: [acme-coder]}\n    - match: {groups: [b]}\n      cli: {availableModels: [acme]}\n    - match: {groups: [c]}\n      cli: {availableModels: [claude-haiku-4-5]}\n";
        let config = loaded(upstreams, managed);
        let served = policies(&config).unwrap().unwrap();
        let found = warnings(&config, Some(served.served.as_slice()), &|_| None);
        let named: Vec<&String> = found.iter().filter(|line| line.starts_with("model 'acme-coder' is listed by name")).collect();
        assert_eq!(named.len(), 1, "{found:#?}");
        assert!(named[0].starts_with("model 'acme-coder' is listed by name in availableModels of managed.policies[0], but developers under managed.policies[1] can use it too. An availableModels entry can also match ids that it does not name:"));
        let mapped = loaded(upstreams, &managed.replace("{main: acme-coder-v1}", "{main: acme-coder-v1, side: acme-coder-v2}"));
        let served = policies(&mapped).unwrap().unwrap();
        assert!(!warnings(&mapped, Some(served.served.as_slice()), &|_| None).iter().any(|line| line.starts_with("model 'acme-coder'")), "every upstream maps it");
    }

    #[test]
    fn a_pricing_multiplier_up_to_ten_is_a_markup_the_gateway_names() {
        let config = loaded(ANTHROPIC, "admin: {}\npricing: {multiplier: 10}\nmanaged:\n  policies:\n    - match: {}\n      cli: {}\n");
        let served = policies(&config).unwrap().unwrap();
        assert!(warnings(&config, Some(served.served.as_slice()), &|_| None).contains(&"pricing.multiplier is 10, a markup. Spend limits count 10\u{d7} the price, so developers reach them sooner. Raise the caps if that is not intended. Claude Code clients older than v2.1.270 ignore a multiplier above 1 and show costs without the markup.".to_string()));
        let text = format!("listen: {{host: 127.0.0.1}}\nupstreams:\n{ANTHROPIC}session: {{jwt_secret: \"0123456789abcdef0123456789abcdef\"}}\nstore: {{postgres_url: postgres://db/gw}}\nadmin: {{}}\npricing: {{multiplier: 10.5}}\n");
        assert!(super::super::schema::config().parse(&yaml(&text)).err().unwrap().contains("multiplier"));
        let mut doc = serde_json::Map::new();
        doc.insert("modelPricing".into(), serde_json::json!({"multiplier": 10}));
        let (kept, notices) = crate::managed_settings::salvage_payload(doc, "managed-settings.json");
        assert_eq!(kept["modelPricing"]["multiplier"], 10);
        assert!(!notices.iter().any(|notice| notice.message().contains("multiplier")));
        let mut doc = serde_json::Map::new();
        doc.insert("modelPricing".into(), serde_json::json!({"multiplier": 11}));
        let (kept, notices) = crate::managed_settings::salvage_payload(doc, "managed-settings.json");
        assert!(kept["modelPricing"].get("multiplier").is_none());
        assert!(notices.iter().any(|notice| notice.message() == "\"multiplier\" must be a number greater than 0 and at most 10. It was ignored."));
    }

    #[test]
    fn gateway_pricing_is_pushed_to_clients_as_model_pricing() {
        let config = loaded(ANTHROPIC, "pricing: {multiplier: 1.25}\nmanaged:\n  policies:\n    - match: {groups: [own]}\n      cli: {modelPricing: {multiplier: 2}}\n    - match: {}\n      cli: {model: claude-sonnet-5-5}\n");
        let served = policies(&config).unwrap().unwrap();
        assert_eq!(served.served[0].payload["settings"]["modelPricing"]["multiplier"].as_f64(), Some(2.0), "a policy's own multiplier stays");
        assert_eq!(served.served[1].payload["settings"]["modelPricing"]["multiplier"].as_f64(), Some(1.25));
        assert!(said("info pricing: pushing modelPricing (0 model(s), multiplier 1.25) to clients in 1 of 2 managed policies"));
    }

    #[test]
    fn a_managed_mcp_server_placeholder_nothing_fills_is_warned_about() {
        let managed = "managed:\n  policies:\n    - match: {groups: [p154]}\n      cli: {managedMcpServers: {docs154: {type: http, url: \"https://docs.example.com/mcp\", headers: {Authorization: \"Bearer ${env:TOKEN}\", \"${KEY}\": plain}}}}\n";
        policies(&loaded(ANTHROPIC, managed)).unwrap();
        assert!(said("warn managed.policies[0].cli: managedMcpServers.docs154.headers.Authorization contains a \"${\" placeholder. Nothing fills it in, so Claude Code uses the text as written. Replace it with the actual value."));
        assert!(!said("managedMcpServers.docs154.headers.${KEY} contains"), "a key is not a value");
        assert!(!said("managedMcpServers.docs154.url contains"));
    }

    #[test]
    fn cowork_tab_off_without_desktop_home_is_warned_about() {
        let managed = "managed:\n  policies:\n    - match: {groups: [a]}\n      cli: {}\n    - match: {groups: [b]}\n      cli: {}\n    - match: {groups: [c]}\n      cli: {}\n      desktop: {coworkTabEnabled: false}\n    - match: {groups: [d]}\n      cli: {}\n      desktop: {coworkTabEnabled: false, desktopHome: standard}\n";
        policies(&loaded(ANTHROPIC, managed)).unwrap();
        assert!(said("warn managed.policies[2].desktop: from November 10, 2026 (12:00 PM PT), coworkTabEnabled no longer keeps Cowork off while desktopHome is not set: current versions of Claude Desktop then open Unified Claude with Cowork on."));
        assert!(!said("managed.policies[3].desktop: from November 10, 2026"));
    }

    #[test]
    fn chat_retention_without_desktop_home_is_warned_about_unless_cowork_retention_matches() {
        let managed = "managed:\n  policies:\n    - match: {groups: [a]}\n      cli: {}\n    - match: {groups: [b]}\n      cli: {}\n    - match: {groups: [c]}\n      cli: {}\n    - match: {groups: [d]}\n      cli: {}\n    - match: {groups: [e]}\n      cli: {}\n      desktop: {chatSessionRetentionDays: 30}\n    - match: {groups: [f]}\n      cli: {}\n      desktop: {chatSessionRetentionDays: 30, coworkSessionRetentionDays: 30}\n    - match: {groups: [g]}\n      cli: {}\n      desktop: {chatSessionRetentionDays: 30, desktopHome: simple}\n";
        policies(&loaded(ANTHROPIC, managed)).unwrap();
        assert!(said("warn managed.policies[4].desktop: from November 10, 2026 (12:00 PM PT), while desktopHome is not set, current versions of Claude Desktop start new conversations as Cowork tasks. chatSessionRetentionDays does not delete Cowork tasks. coworkSessionRetentionDays does. To delete chats and Cowork tasks after the same number of days, set both to the same number."));
        assert!(!said("managed.policies[5].desktop: from November 10, 2026"));
        assert!(!said("managed.policies[6].desktop: from November 10, 2026"));
    }

    #[test]
    fn sandbox_domains_desktop_intake_would_drop_are_warned_about_when_they_become_the_egress_list() {
        let managed = "managed:\n  policies:\n    - match: {groups: [fl1]}\n      cli: {sandbox: {network: {allowedDomains: [\"https://fl1.example.com\", \"ok.fl1.example.com\"]}}}\n      desktop: {chatTabEnabled: false}\n    - match: {groups: [fl2]}\n      cli: {sandbox: {network: {allowedDomains: [\"https://fl2.example.com\"]}}}\n      desktop: {coworkEgressAllowedHosts: [fl2.example.com]}\n    - match: {groups: [fl3]}\n      cli: {sandbox: {network: {allowedDomains: []}}}\n      desktop: {chatTabEnabled: true}\n";
        policies(&loaded(ANTHROPIC, managed)).unwrap();
        assert!(said("warn managed.policies[0].cli: desktop intake of the derived coworkEgressAllowedHosts \u{2014} coworkEgressAllowedHosts entry \"https://fl1.example.com\" dropped: must be `*`, `localhost`, `host[:port]`, or `*.host[:port]` (port 1-65535; no port on bare `*`; no scheme, path, or IPv6 literal) (the CLI sandbox still honors the entry; only desktops drop it)"));
        assert!(!said("\"ok.fl1.example.com\" dropped"));
        assert!(!said("\"https://fl2.example.com\" dropped"), "an overlay coworkEgressAllowedHosts is served instead");
        assert!(said("warn managed.policies[2].cli: sandbox.network.allowedDomains is explicitly empty \u{2014} the derived coworkEgressAllowedHosts is not served"));
    }
}
