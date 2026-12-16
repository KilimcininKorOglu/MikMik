use std::cell::Cell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, MutexGuard};

use serde_json::{json, Map, Value};

use super::{label, seating_sources, Declared, Engine, Seating, Step, Tier};

#[derive(Default)]
struct Store {
    verdicts: HashMap<String, Option<String>>,
    narrowings: HashMap<String, BTreeMap<PathBuf, Map<String, Value>>>,
    listed: HashMap<(String, String), Value>,
}

impl Store {
    fn shape(&self, source: Option<&str>) -> String {
        let sources: Vec<&str> = match source {
            Some(source) => vec![source],
            None => self.verdicts.keys().chain(self.narrowings.keys()).map(String::as_str).collect::<HashSet<_>>().into_iter().collect(),
        };
        let mut lines: Vec<String> = sources
            .into_iter()
            .flat_map(|source| {
                if matches!(self.verdicts.get(source), Some(Some(_))) {
                    return vec![json!(source).to_string()];
                }
                self.narrowings.get(source).into_iter().flat_map(|roots| roots.values()).filter_map(|narrowed| {
                    let kept: Map<String, Value> = narrowed.iter().filter(|(kind, _)| *kind != "modules").map(|(kind, list)| (kind.clone(), list.clone())).collect();
                    (!kept.is_empty()).then(|| json!([source, kept]).to_string())
                }).collect()
            })
            .collect();
        lines.sort();
        lines.join("\n")
    }
}

static STORE: LazyLock<Mutex<Store>> = LazyLock::new(Default::default);

fn store() -> MutexGuard<'static, Store> {
    STORE.lock().unwrap_or_else(|error| error.into_inner())
}

thread_local! {
    static EVERY: Cell<bool> = const { Cell::new(false) };
}

pub(crate) fn every_plugin<T>(read: impl FnOnce() -> T) -> T {
    let was = EVERY.with(|every| every.replace(true));
    let out = read();
    EVERY.with(|every| every.set(was));
    out
}

pub(crate) fn refused(source: &str) -> bool {
    !EVERY.with(Cell::get) && matches!(store().verdicts.get(source), Some(Some(_)))
}

pub(crate) fn admits(source: &str, kind: &str, entry: Option<&Value>) -> bool {
    let store = store();
    store.narrowings.get(source).is_none_or(|roots| {
        roots.values().all(|narrowed| match narrowed.get(kind).and_then(Value::as_array) {
            None => true,
            Some(kept) => entry.is_some_and(|entry| kept.contains(entry)),
        })
    })
}

pub(crate) fn narrow_hooks(source: &str, mut config: Map<String, Value>) -> Map<String, Value> {
    let narrowed = store().narrowings.get(source).is_some_and(|roots| roots.values().any(|kinds| kinds.contains_key("hooks") || kinds.contains_key("monitors")));
    if !narrowed {
        return config;
    }
    for (event, groups) in config.iter_mut() {
        for group in groups.as_array_mut().into_iter().flatten() {
            let matcher = group.get("matcher").cloned();
            if let Some(hooks) = group.get_mut("hooks").and_then(Value::as_array_mut) {
                hooks.retain(|hook| admits(source, "hooks", hook_entry(event, matcher.as_ref(), hook).as_ref()));
            }
        }
    }
    config
}

pub(crate) fn admits_monitor(source: &str, name: &str, command: &str) -> bool {
    admits(source, "monitors", Some(&json!({ "name": name, "command": command })))
}

pub(crate) fn list_server(source: &str, name: &str, entry: Value) {
    store().listed.insert((source.to_string(), name.to_string()), entry);
}

pub(crate) fn admits_server(source: &str, name: &str) -> bool {
    let entry = store().listed.get(&(source.to_string(), name.to_string())).cloned();
    admits(source, "mcpServers", entry.as_ref())
}

fn effects() -> (String, usize) {
    let store = store();
    (store.shape(None), store.narrowings.len())
}

static RELOAD_OWED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(crate) fn take_owed_reload() -> bool {
    RELOAD_OWED.swap(false, std::sync::atomic::Ordering::SeqCst)
}

fn reload_after_verdict() {
    if !crate::config::reload_settings() {
        RELOAD_OWED.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    crate::plugin_monitors::rearm();
    crate::mcp::drop_unadmitted_plugin_servers();
}

fn key(value: &Value) -> String {
    value.to_string()
}

fn unique(entries: Vec<Value>) -> Vec<Value> {
    let mut seen = HashSet::new();
    entries.into_iter().filter(|entry| seen.insert(key(entry))).collect()
}

fn sorted(entries: Vec<Value>) -> Vec<Value> {
    let mut by: BTreeMap<String, Value> = BTreeMap::new();
    for entry in entries {
        by.entry(key(&entry)).or_insert(entry);
    }
    by.into_values().collect()
}

fn listed_url(raw: &str) -> String {
    let shown = crate::mcpb::shown(raw);
    if shown.contains("${") {
        return shown;
    }
    reqwest::Url::parse(&shown).map(String::from).unwrap_or(shown)
}

fn hook_entry(event: &str, matcher: Option<&Value>, hook: &Value) -> Option<Value> {
    let mut entry = Map::new();
    entry.insert("event".into(), json!(event));
    if let Some(matcher) = matcher.filter(|matcher| !matcher.is_null()) {
        entry.insert("matcher".into(), matcher.clone());
    }
    fn copy(entry: &mut Map<String, Value>, hook: &Value, key: &str) {
        if let Some(value) = hook.get(key).filter(|value| !value.is_null()) {
            entry.insert(key.into(), value.clone());
        }
    }
    match hook.get("type").and_then(Value::as_str)? {
        "command" => {
            copy(&mut entry, hook, "type");
            copy(&mut entry, hook, "command");
            copy(&mut entry, hook, "args");
        }
        "script" => {
            let command = hook.get("file").or_else(|| hook.get("script")).cloned().unwrap_or_else(|| json!(""));
            entry.insert("type".into(), json!("command"));
            entry.insert("command".into(), command);
            entry.insert("args".into(), json!([]));
        }
        "http" => {
            entry.insert("type".into(), json!("http"));
            if let Some(url) = hook.get("url").and_then(Value::as_str) {
                entry.insert("url".into(), json!(listed_url(url)));
            }
        }
        kind @ ("prompt" | "agent") => {
            entry.insert("type".into(), json!(kind));
            copy(&mut entry, hook, "prompt");
        }
        "mcp_tool" => {
            entry.insert("type".into(), json!("mcp_tool"));
            copy(&mut entry, hook, "server");
            copy(&mut entry, hook, "tool");
        }
        _ => return None,
    }
    Some(Value::Object(entry))
}

pub(crate) fn hook_entries(config: &Map<String, Value>) -> Vec<Value> {
    config
        .iter()
        .flat_map(|(event, groups)| {
            groups.as_array().into_iter().flatten().flat_map(move |group| {
                let matcher = group.get("matcher");
                group.get("hooks").and_then(Value::as_array).into_iter().flatten().filter_map(move |hook| hook_entry(event, matcher, hook))
            })
        })
        .collect()
}

pub(crate) fn server_entry(name: &str, config: &Value) -> Value {
    if let Some(command) = config.get("command") {
        return json!({ "name": name, "type": "stdio", "target": command, "args": config.get("args").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default() });
    }
    let kind = match config.get("type").and_then(Value::as_str) {
        Some(kind @ ("sse" | "ws")) => kind,
        _ => "http",
    };
    let target = config.get("url").and_then(Value::as_str).map(listed_url).unwrap_or_default();
    json!({ "name": name, "type": kind, "target": target })
}

fn manifest_of(root: &Path) -> Value {
    std::fs::read_to_string(root.join(".claude-plugin").join("plugin.json")).ok().and_then(|text| serde_json::from_str(&text).ok()).unwrap_or(Value::Null)
}

fn files_under(dir: &Path, extension: &str, deep: bool) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    let mut stack = vec![(dir.to_path_buf(), Vec::<String>::new())];
    while let Some((at, parts)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&at) else { continue };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            if path.is_dir() {
                if deep {
                    stack.push((path, [parts.clone(), vec![name]].concat()));
                }
            } else if let Some(stem) = name.strip_suffix(extension) {
                out.push([parts.clone(), vec![stem.to_string()]].concat());
            }
        }
    }
    out
}

pub(crate) fn lsp_servers(root: &Path, manifest: &Value) -> Vec<(String, Value)> {
    let mut tables = Vec::new();
    match manifest.get("lspServers") {
        Some(Value::Object(table)) => tables.push(table.clone()),
        Some(Value::String(relative)) => {
            if let Some(Value::Object(table)) = std::fs::read_to_string(root.join(relative)).ok().and_then(|text| serde_json::from_str(&text).ok()) {
                tables.push(table);
            }
        }
        _ => {}
    }
    if let Some(Value::Object(table)) = std::fs::read_to_string(root.join(".lsp.json")).ok().and_then(|text| serde_json::from_str(&text).ok()) {
        tables.push(table);
    }
    tables.into_iter().flatten().collect()
}

fn lsp_entries(root: &Path, manifest: &Value) -> Vec<Value> {
    lsp_servers(root, manifest)
        .into_iter()
        .map(|(name, config)| {
            let mut entry = json!({ "name": name, "command": config.get("command").cloned().unwrap_or(Value::Null) });
            if let Some(args) = config.get("args") {
                entry["args"] = args.clone();
            }
            entry
        })
        .collect()
}

fn module_entry(root: &Path, module: &str) -> Value {
    let path = if Path::new(module).is_absolute() {
        Path::new(module).strip_prefix(root).unwrap_or(Path::new(module)).components().collect::<PathBuf>().to_string_lossy().replace('\\', "/")
    } else {
        module.split_once('/').map_or(module, |(_, rest)| rest).to_string()
    };
    json!({ "path": path })
}

pub(crate) fn provides(name: &str, root: &Path, module: Option<&str>, manifest: &Value, configs: &Value) -> Value {
    let names = |list: Vec<String>| sorted(list.into_iter().map(Value::String).collect());
    let namespaced = |dir: &str, extension: &str, deep: bool| names(files_under(&root.join(dir), extension, deep).into_iter().map(|parts| format!("{name}:{}", parts.join(":"))).collect());
    let hooks = crate::plugin_hooks::load(root).map(|config| hook_entries(&config)).unwrap_or_default();
    let mut servers: Vec<Value> = configs.as_object().into_iter().flatten()
        .map(|(server, config)| server_entry(server, config))
        .collect();
    let specs = match manifest.get("mcpServers") {
        Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).collect::<Vec<_>>(),
        Some(Value::String(spec)) => vec![spec.as_str()],
        _ => Vec::new(),
    };
    servers.extend(specs.into_iter().filter(|spec| crate::mcpb::is_bundle(spec)).map(crate::mcpb::listed_entry));
    let monitors = crate::plugin_monitors::declared(name, root, manifest).into_iter().map(|spec| json!({ "name": spec.name, "command": spec.command })).collect();
    let skills = std::fs::read_dir(root.join("skills"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.path().join("SKILL.md").is_file())
        .map(|entry| format!("{name}:{}", entry.file_name().to_string_lossy()))
        .collect();
    let agents = files_under(&root.join("agents"), ".md", true).into_iter().map(|parts| {
        let relative = format!("agents/{}.md", parts.join("/"));
        let declared = crate::plugin_hooks::contained(root, &relative)
            .and_then(|(path, _)| crate::plugin_validate::read_bounded(&path, crate::agent_import::MAX_SKILL_BYTES).ok())
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .filter(|text| !crate::agent_import::frontmatter::over_limits(text))
            .and_then(|text| crate::skills::split_frontmatter(&text).0.remove("name"))
            .filter(|value| !value.trim().is_empty());
        format!("{name}:{}", declared.unwrap_or_else(|| parts.join(":")))
    }).collect();
    let workflows = files_under(&root.join("workflows"), ".js", false).into_iter().filter_map(|parts| {
        let (path, _) = crate::plugin_hooks::contained(root, &format!("workflows/{}.js", parts[0]))?;
        let script = crate::workflow::read_script(&path)?;
        let meta = crate::workflow_metadata::parse(&script).ok()?;
        Some(format!("{name}:{}", meta.get("name")?.as_str()?))
    }).collect();
    let bin = std::fs::read_dir(root.join("bin")).into_iter().flatten().flatten().filter(|entry| !entry.path().is_dir()).map(|entry| entry.file_name().to_string_lossy().into_owned()).collect();
    let themes = files_under(&root.join("themes"), ".json", false).into_iter().map(|parts| parts.join("/")).collect();
    json!({
        "modules": module.map(|module| vec![module_entry(root, module)]).unwrap_or_default(),
        "hooks": unique(hooks),
        "mcpServers": sorted(servers),
        "lspServers": sorted(lsp_entries(root, manifest)),
        "monitors": unique(monitors),
        "skills": names(skills),
        "commands": namespaced("commands", ".md", true),
        "agents": names(agents),
        "outputStyles": namespaced("output-styles", ".md", true),
        "themes": names(themes),
        "workflows": names(workflows),
        "bin": names(bin),
    })
}

const IMPLIED: [(&str, &[&str]); 6] = [
    ("fs.copy", &["fs.read", "fs.write"]),
    ("fs.remove", &["fs.write"]),
    ("fs.rename", &["fs.read", "fs.write"]),
    ("http.stream", &["http.fetch"]),
    ("model.stream", &["model.complete"]),
    ("ui.browse", &["process.run"]),
];

fn uses(events: Vec<String>, calls: Vec<String>) -> Value {
    let mut all: std::collections::BTreeSet<String> = calls.iter().cloned().collect();
    for call in &calls {
        if let Some((_, implied)) = IMPLIED.iter().find(|(name, _)| name == call) {
            all.extend(implied.iter().map(|call| call.to_string()));
        }
    }
    json!({ "events": events, "calls": all.into_iter().collect::<Vec<_>>() })
}

const PROCESS_CALLS: [&str; 4] = ["process.run", "process.spawn", "process.open", "process.send"];
const RUNNING_CALLS: [&str; 4] = ["agent.call", "agent.register", "command.run", "tool.call"];

pub(crate) const HOST_LIST_LIMIT: usize = 256;

pub(crate) fn valid_declared_host(entry: &str) -> bool {
    use crate::sandbox::network;
    if !entry.is_ascii() || !network::valid_allowed_entry(entry) {
        return false;
    }
    let (host, _) = network::parse_entry(entry);
    if entry.starts_with('[') {
        return network::ip_family(&host) == 6 && entry.strip_prefix('[').and_then(|s| s.split_once(']'))
            .is_some_and(|(raw, _)| raw.eq_ignore_ascii_case(&host));
    }
    let bare = host.strip_prefix("*.").unwrap_or(&host);
    !bare.contains("..") && network::valid_host(bare)
        && network::canonical_host(bare).is_some_and(|canonical| canonical.eq_ignore_ascii_case(bare))
}

pub(crate) fn hosts(provides: &Value, uses: Option<&Value>, manifest: &Value, servers: &Value) -> Value {
    let list = |kind: &str| provides.get(kind).and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    fn text(entry: &Value, key: &str) -> String {
        entry.get(key).and_then(Value::as_str).unwrap_or_default().to_string()
    }
    use super::scan::host_of;
    let events: Vec<String> = uses.and_then(|uses| uses.get("events")).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect();
    let calls: Vec<String> = uses.and_then(|uses| uses.get("calls")).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect();
    let runs = calls.iter().any(|call| PROCESS_CALLS.contains(&call.as_str()) || RUNNING_CALLS.contains(&call.as_str()))
        || events.iter().any(|event| PROCESS_CALLS.iter().any(|call| super::pattern_selects(event, call)));
    let mut reached: Vec<(Option<String>, Value, Value)> = Vec::new();
    for hook in list("hooks").iter().filter(|hook| text(hook, "type") == "http") {
        let mut source = json!({ "type": "hook", "event": text(hook, "event") });
        if let Some(matcher) = hook.get("matcher") {
            source["matcher"] = matcher.clone();
        }
        reached.push((host_of(&text(hook, "url")), source, json!({ "kind": "hooks", "name": text(hook, "event"), "reason": "url" })));
    }
    for server in list("mcpServers") {
        let (kind, target) = (text(server, "type"), text(server, "target"));
        if if kind == "mcpb" { target.starts_with("./") } else { kind == "stdio" } {
            continue;
        }
        let name = text(server, "name");
        let host = if servers.get(&name).and_then(|config| config.get("socketPath")).is_some() { None } else { host_of(&target) };
        reached.push((host, json!({ "type": "mcp", "name": name }), json!({ "kind": "mcpServers", "name": name, "reason": "url" })));
    }
    let mut named: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    let mut unread = Vec::new();
    let names = |kind: &str, field: &str| list(kind).iter().map(|entry| if field.is_empty() { entry.clone() } else { entry.get(field).cloned().unwrap_or(Value::Null) }).collect::<Vec<_>>();
    let processes: [(&str, Vec<Value>); 8] = [
        ("modules", if runs { names("modules", "path") } else { Vec::new() }),
        ("hooks", list("hooks").iter().filter(|hook| text(hook, "type") == "command").map(|hook| json!(text(hook, "event"))).collect()),
        ("mcpServers", list("mcpServers").iter().filter(|server| matches!(text(server, "type").as_str(), "stdio" | "mcpb")).map(|server| json!(text(server, "name"))).collect()),
        ("lspServers", names("lspServers", "name")),
        ("monitors", names("monitors", "name")),
        ("skills", names("skills", "")),
        ("commands", names("commands", "")),
        ("bin", names("bin", "")),
    ];
    for (kind, entries) in processes {
        unread.extend(entries.into_iter().map(|name| json!({ "kind": kind, "name": name, "reason": "process" })));
    }
    for (host, source, part) in reached {
        match host {
            Some(host) => named.entry(host).or_default().push(source),
            None => unread.push(part),
        }
    }
    for module in list("modules") {
        let path = &module["path"];
        let Some(uses) = uses else {
            unread.push(json!({"kind": "modules", "name": path, "reason": "unlisted"}));
            continue;
        };
        for host in uses.pointer("/hosts/named").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
            named.entry(host.to_owned()).or_default().push(json!({"type": "module", "path": path}));
        }
        if uses.pointer("/hosts/unread").and_then(Value::as_array).is_some_and(|calls| !calls.is_empty()) {
            unread.push(json!({"kind": "modules", "name": path, "reason": "url"}));
        }
    }
    let mut declarations = Vec::new();
    let mut total = 0;
    let mut plugin = false;
    let mut server_names = Vec::new();
    let local = list("mcpServers").iter().filter(|server| server["type"] == "stdio")
        .filter_map(|server| server["name"].as_str().and_then(|name| servers.get(name).map(|config| (Some(name), config))));
    for (server, config) in std::iter::once((None, manifest)).chain(local) {
        let Some(entries) = config.pointer("/network/hosts").and_then(Value::as_array) else { continue };
        let mut valid = entries.iter().take(HOST_LIST_LIMIT).filter_map(Value::as_str).filter(|entry| valid_declared_host(entry)).peekable();
        if !entries.is_empty() && valid.peek().is_none() {
            continue;
        }
        let mut source = json!({"type":"declared"});
        if let Some(server) = server {
            server_names.push(server);
            source["server"] = json!(server);
        } else {
            plugin = true;
        }
        // Each list includes an empty-host row marking the declaration, even for [].
        let row = r#"{"host":"","sources":[]}"#.len() + source.to_string().encode_utf16().count();
        total += row;
        for host in valid {
            total += row + host.len();
            if total > 131_072 {
                break;
            }
            declarations.push((host.to_ascii_lowercase(), source.clone()));
        }
        if total > 131_072 {
            break;
        }
    }
    let declared = (total <= 131_072).then(|| {
        for (host, source) in declarations {
            named.entry(host).or_default().push(source);
        }
        json!({"plugin":plugin,"servers":server_names})
    });
    let mut report = json!({
        "named": named.into_iter().map(|(host, sources)| json!({ "host": host, "sources": unique(sources) })).collect::<Vec<_>>(),
        "unread": unique(unread),
    });
    if let Some(declared) = declared {
        report["declared"] = declared;
    }
    report
}

#[derive(Clone, Debug)]
pub(crate) struct Seat {
    pub name: String,
    pub root: PathBuf,
    pub source: String,
}

fn argument(seat: &Seat, tier: Tier, module: Option<(&str, &super::scan::ModuleScan)>, required: bool) -> Value {
    let manifest = manifest_of(&seat.root);
    let servers = crate::plugin_list::plugin_mcp_servers(&seat.root).unwrap_or_default();
    let provides = provides(&seat.name, &seat.root, module.map(|(path, _)| path), &manifest, &servers);
    let uses = match module {
        Some((_, scan)) => {
            let mut summary = uses(scan.hooks.iter().map(|hook| hook.pattern.clone()).collect(), scan.calls.iter().cloned().collect());
            summary["hosts"] = scan.hosts();
            summary["env"] = json!({"reads": scan.env_reads, "writes": scan.env_writes});
            summary["state"] = scan.state();
            summary
        }
        None => uses(Vec::new(), Vec::new()),
    };
    let hosts = hosts(&provides, module.is_some().then_some(&uses), &manifest, &servers);
    let mut e = json!({ "name": seat.name, "tier": tier.name(), "root": seat.root.to_string_lossy() });
    if let Some(version) = manifest.get("version").filter(|version| version.is_string()) {
        e["version"] = version.clone();
    }
    e["provenance"] = json!(seat.source);
    if required {
        e["requiredByOrganization"] = json!(true);
    }
    e["uses"] = uses;
    e["provides"] = provides;
    e["unread"] = json!([]);
    e["hosts"] = hosts;
    e
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Refusal {
    pub by: Option<String>,
    pub reason: Option<String>,
}

fn refusal_text(refusal: &Refusal) -> String {
    let by = refusal.by.as_ref().map_or_else(|| "at plugin.register".to_string(), |by| format!("by {by}"));
    match &refusal.reason {
        None => format!("hooks module left out {by}"),
        Some(reason) => format!("refused {by}: {}", reason.chars().take(4096).collect::<String>()),
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Judgment {
    pub refusal: Option<Refusal>,
    pub narrowed: Map<String, Value>,
}

fn admitted() -> Value {
    json!({ "allow": true })
}

impl Engine {
    async fn judge(&self, e: Value, judges: Vec<String>) -> Judgment {
        let heading = |heard: &[String]| {
            let by = if heard.is_empty() { "core alone".to_string() } else { heard.join(", ") };
            format!("plugin.register: {} ({}, {}), judged by {by}: ", e["name"].as_str().unwrap_or_default(), e["tier"].as_str().unwrap_or_default(), e["provenance"].as_str().unwrap_or_default())
        };
        let made = match judges.is_empty() {
            true => None,
            false => self.dispatch_full("plugin.register", e.clone(), None, Some(judges)).await,
        };
        let Some(mut dispatch) = made else {
            crate::skills::debug_log_line(&format!("{}admitted", heading(&[])));
            return Judgment::default();
        };
        let made = loop {
            match dispatch.step().await {
                Step::Core { call, .. } => dispatch.reply(call, Ok(admitted())),
                Step::Done(made) => break made,
            }
        };
        let made = match made {
            Ok(made) => made,
            Err(error) => {
                // The chain failed outside any hook's own answer: the plugin
                // is not admitted on a judgment that did not finish.
                let refusal = Refusal { by: None, reason: Some(error) };
                crate::skills::debug_log_at("ERROR", &format!("{}{}", heading(&[]), refusal_text(&refusal)));
                return Judgment { refusal: Some(refusal), narrowed: Map::new() };
            }
        };
        let heard: Vec<String> = made.get("judges").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect();
        let text = |key: &str| made.get(key).and_then(Value::as_str).map(str::to_string);
        if let Some(reason) = made.get("answer").and_then(|answer| answer.get("refuse")).and_then(Value::as_str) {
            let refusal = Refusal { by: text("by"), reason: Some(reason.to_string()) };
            crate::skills::debug_log_line(&format!("{}{}", heading(&heard), refusal_text(&refusal)));
            return Judgment { refusal: Some(refusal), narrowed: Map::new() };
        }
        let before = e.get("provides").and_then(Value::as_object).cloned().unwrap_or_default();
        let after = made.get("provides").and_then(Value::as_object).cloned().unwrap_or_default();
        let count = |provides: &Map<String, Value>, kind: &str| provides.get(kind).and_then(Value::as_array).map_or(0, Vec::len);
        let narrowed: Map<String, Value> = after.iter().filter(|(kind, _)| count(&after, kind) < count(&before, kind)).map(|(kind, kept)| (kind.clone(), kept.clone())).collect();
        let refusal = narrowed.contains_key("modules").then(|| Refusal { by: text("modulesBy"), reason: None });
        let kinds: Vec<&str> = narrowed.keys().map(String::as_str).filter(|kind| *kind != "modules").collect();
        let verdict = refusal.as_ref().map_or_else(|| "admitted".to_string(), refusal_text);
        let narrowing = if kinds.is_empty() { String::new() } else { format!("; narrowed: {}", kinds.join(", ")) };
        crate::skills::debug_log_line(&format!("{}{verdict}{narrowing}", heading(&heard)));
        Judgment { refusal, narrowed }
    }
}

fn record(source: &str, root: &Path, judgment: &Judgment) {
    let mut store = store();
    let roots = store.narrowings.entry(source.to_string()).or_default();
    if judgment.narrowed.is_empty() {
        roots.remove(root);
    } else {
        roots.insert(root.to_path_buf(), judgment.narrowed.clone());
    }
    if roots.is_empty() {
        store.narrowings.remove(source);
    }
    let reason = judgment.refusal.as_ref().and_then(|refusal| refusal.reason.clone());
    store.verdicts.insert(source.to_string(), reason);
}

fn rank(tier: Tier) -> u8 {
    u8::from(tier != Tier::User)
}

#[cfg(test)]
thread_local! {
    pub(super) static TEST_PLUGINS: std::cell::RefCell<Option<Vec<Seat>>> = const { std::cell::RefCell::new(None) };
}

fn enabled_plugins(cwd: &Path) -> Vec<Seat> {
    #[cfg(test)]
    if let Some(plugins) = TEST_PLUGINS.with(|plugins| plugins.borrow().clone()) {
        return plugins;
    }
    every_plugin(|| crate::skills::installed_plugins_with_ids(cwd))
        .into_iter()
        .map(|(name, root, source)| {
            let name = manifest_of(&root).get("name").and_then(Value::as_str).map_or(name, str::to_string);
            Seat { name, root, source }
        })
        .collect()
}

impl Engine {
    pub(super) async fn judge_seated(&self, fresh: &[String], cwd: &Path) -> Vec<(String, String)> {
        let before = effects();
        let seated = self.modules.lock().unwrap_or_else(|error| error.into_inner()).clone();
        let loaded = self.loaded_now();
        let seating = Seating::read(&seating_sources());
        let persons = self.host.state().persons.clone();
        let hooked = self.hooked("plugin.register").await;
        // A module already loaded before this pass stands admitted.
        let mut admitted: Vec<usize> = seated.iter().enumerate().filter(|(_, (_, module))| loaded.contains(&module.name) && !fresh.contains(&module.name)).map(|(index, _)| index).collect();
        let mut order: Vec<usize> = seated.iter().enumerate().filter(|(_, (_, module))| fresh.contains(&module.name) && loaded.contains(&module.name)).map(|(index, _)| index).collect();
        order.sort_by_key(|index| std::cmp::Reverse(rank(seated[*index].0)));
        let mut left_out = Vec::new();
        for index in order {
            let (tier, module) = &seated[index];
            let managed = seating.is_managed(&module.storage_id.to_lowercase());
            let judges: Vec<String> = admitted
                .iter()
                .filter(|at| if **at < index { rank(seated[**at].0) >= rank(*tier) } else { rank(seated[**at].0) > rank(*tier) })
                .map(|at| seated[*at].1.name.clone())
                .filter(|name| !(managed && persons.contains(name)) && hooked.contains(name))
                .collect();
            let seat = Seat { name: module.name.clone(), root: module.root.clone(), source: module.storage_id.clone() };
            let judgment = if judges.is_empty() {
                crate::skills::debug_log_line(&format!("plugin.register: {} ({}, {}), judged by core alone: admitted", seat.name, tier.name(), seat.source));
                Judgment::default()
            } else {
                let scan = super::scan::scan_files(&module.name, &module.files).unwrap_or_default();
                self.judge(argument(&seat, *tier, Some((module.entry.as_str(), &scan)), false), judges).await
            };
            record(&seat.source, &seat.root, &judgment);
            match &judgment.refusal {
                None => admitted.push(index),
                Some(refusal) => {
                    self.unload(&module.name).await;
                    let why = refusal_text(refusal);
                    crate::skills::debug_log_at("WARN", &format!("hooks module {}: {why}", label(&module.name, &module.storage_id)));
                    left_out.push((module.name.clone(), why));
                }
            }
        }
        let judges: Vec<(Tier, Declared)> = admitted.iter().map(|at| seated[*at].clone()).collect();
        self.judge_moduleless(&judges, &seated, &seating, &persons, cwd).await;
        if effects() != before {
            reload_after_verdict();
        }
        left_out
    }

    async fn judge_moduleless(&self, admitted: &[(Tier, Declared)], seated: &[(Tier, Declared)], seating: &Seating, persons: &HashSet<String>, cwd: &Path) {
        let hooked = self.hooked("plugin.register").await;
        let heard = admitted.iter().any(|(_, module)| hooked.contains(&module.name));
        let plugins = enabled_plugins(cwd);
        for seat in plugins.into_iter().filter(|plugin| !seated.iter().any(|(_, module)| module.root == plugin.root)) {
            if !heard {
                record(&seat.source, &seat.root, &Judgment::default());
                continue;
            }
            let id = seat.source.to_lowercase();
            let tier = seating.tier(&id);
            let managed = seating.is_managed(&id);
            let judges: Vec<String> = admitted
                .iter()
                .filter(|(judge, _)| rank(*judge) >= rank(tier))
                .map(|(_, module)| module.name.clone())
                .filter(|name| !(managed && persons.contains(name)) && hooked.contains(name))
                .collect();
            let judgment = if judges.is_empty() { Judgment::default() } else { self.judge(argument(&seat, tier, None, managed), judges).await };
            record(&seat.source, &seat.root, &judgment);
        }
    }
}

#[cfg(test)]
mod tests;
