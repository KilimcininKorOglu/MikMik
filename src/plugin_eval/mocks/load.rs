use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use indexmap::IndexMap;
use serde_json::{json, Map, Value};

use super::{js, record, MockError, ResponderKind};
use crate::plugin_eval::{case, errno_code, is_missing, quote_name, resolve_lexically, vet_repo_path};

const FILE_CAP: u64 = 1_048_576;
pub(crate) const SERVER_FILE: &str = "_server.md";
pub(crate) const TOOLS_FILE: &str = "_tools.json";
const ENTRY_CAP: usize = 256;
pub(crate) const STUB_PLACEHOLDER: &str = "TODO: replace with the canned result this tool should return";
const FRONTMATTER_KEYS: &str = "(keys: type, expect, error, tools, abort_when)";

fn plain_name(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Responder {
    pub(crate) kind: ResponderKind,
    pub(crate) body: String,
    pub(crate) is_error: bool,
    pub(crate) abort_when: Option<String>,
    pub(crate) expect: Option<Map<String, Value>>,
    pub(crate) base_dir: PathBuf,
    pub(crate) source_file: PathBuf,
    pub(crate) source_hash: String,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ToolListing {
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) input_schema: Value,
}

#[derive(Clone, Debug)]
pub(crate) struct LoadedServer {
    pub(crate) dir_name: String,
    pub(crate) tools: IndexMap<String, Arc<Responder>>,
    pub(crate) listings: IndexMap<String, ToolListing>,
    pub(crate) recordings: IndexMap<PathBuf, IndexMap<String, String>>,
}

impl LoadedServer {
    pub(crate) fn empty(dir_name: &str) -> Self {
        LoadedServer { dir_name: dir_name.to_string(), tools: IndexMap::new(), listings: IndexMap::new(), recordings: IndexMap::new() }
    }

    pub(crate) fn replay_pinned(&self) -> usize {
        self.recordings.values().map(IndexMap::len).sum()
    }
}

#[derive(Clone, Debug)]
struct LayerServer {
    tool_files: IndexMap<String, Arc<Responder>>,
    server_agent: Option<(Arc<Responder>, Vec<String>)>,
    listings: IndexMap<String, ToolListing>,
}

type Layer = IndexMap<String, LayerServer>;

#[derive(Default)]
pub(crate) struct LayerCache {
    layers: HashMap<PathBuf, Result<(Layer, Vec<String>), MockError>>,
    pins: HashMap<PathBuf, (IndexMap<String, String>, Vec<String>)>,
}

impl LayerCache {
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::default()
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct LoadedMocks {
    pub(crate) servers: IndexMap<String, LoadedServer>,
    pub(crate) notes: Vec<String>,
}

pub(crate) fn load_layers(dirs: &[PathBuf], cache: &mut LayerCache) -> Result<LoadedMocks, MockError> {
    let mut notes = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut layers: Vec<Layer> = Vec::new();
    let cwd = crate::plugin_eval::cwd();
    for dir in dirs {
        let resolved = resolve_lexically(&cwd, &dir.to_string_lossy());
        if !seen.insert(resolved.clone()) {
            continue;
        }
        let entry = cache.layers.entry(resolved).or_insert_with(|| {
            let mut layer_notes = Vec::new();
            read_mocks_dir(&dir.join("mocks"), &mut layer_notes).map(|layer| (layer, layer_notes))
        });
        let (layer, layer_notes) = entry.clone()?;
        notes.extend(layer_notes);
        layers.push(layer);
    }
    let mut names: IndexMap<String, ()> = IndexMap::new();
    for layer in &layers {
        for name in layer.keys() {
            names.entry(name.clone()).or_insert(());
        }
    }
    let mut servers = IndexMap::new();
    for name in names.keys() {
        let parts: Vec<&LayerServer> = layers.iter().filter_map(|layer| layer.get(name)).collect();
        let mut server = merge(name, &parts, &mut notes);
        if server.tools.is_empty() {
            notes.push(format!("mocks: mocks/{name}/ has no <tool>.md responders in any layer \u{2014} nothing is mocked for {name}"));
            continue;
        }
        let mut seen_responders: Vec<&Arc<Responder>> = Vec::new();
        let responders: Vec<Arc<Responder>> = server.tools.values().cloned().collect();
        for responder in &responders {
            if seen_responders.iter().any(|other| Arc::ptr_eq(other, responder)) {
                continue;
            }
            seen_responders.push(responder);
            if responder.kind != ResponderKind::Agent {
                continue;
            }
            let replay_dir = replay_dir_for(responder, name);
            let (pinned, pin_notes) = cache
                .pins
                .entry(replay_dir.clone())
                .or_insert_with(|| {
                    let mut pin_notes = Vec::new();
                    let pinned = record::pin_recordings(&replay_dir, &mut pin_notes);
                    (pinned, pin_notes)
                })
                .clone();
            if !server.recordings.contains_key(&replay_dir) {
                server.recordings.insert(replay_dir, pinned);
                notes.extend(pin_notes);
            }
        }
        servers.insert(name.clone(), server);
    }
    Ok(LoadedMocks { servers, notes })
}

pub(crate) fn replay_dir_for(responder: &Responder, server: &str) -> PathBuf {
    let mocks_dir = responder.source_file.parent().and_then(Path::parent).unwrap_or(Path::new("/"));
    mocks_dir.join(super::REPLAY_DIR).join(server)
}

fn base_name(path: &Path) -> String {
    path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default()
}

fn sorted_listing(dir: &Path) -> std::io::Result<Vec<std::fs::DirEntry>> {
    let mut entries = std::fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by(|a, b| a.file_name().to_string_lossy().encode_utf16().cmp(b.file_name().to_string_lossy().encode_utf16()));
    Ok(entries)
}

fn dangling(path: &Path) -> bool {
    if !std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return false;
    }
    std::fs::metadata(path).is_err_and(|error| is_missing(&error))
}

#[derive(PartialEq)]
enum Kind {
    Dir,
    Symlink,
    File,
    Other,
    Unknown,
}

fn dirent_kind(entry: &std::fs::DirEntry) -> Kind {
    match entry.file_type() {
        Ok(kind) if kind.is_dir() => Kind::Dir,
        Ok(kind) if kind.is_symlink() => Kind::Symlink,
        Ok(kind) if kind.is_file() => Kind::File,
        Ok(_) => Kind::Other,
        Err(_) => match std::fs::symlink_metadata(entry.path()) {
            Ok(meta) if meta.is_dir() => Kind::Dir,
            Ok(meta) if meta.file_type().is_symlink() => Kind::Symlink,
            Ok(meta) if meta.is_file() => Kind::File,
            Ok(_) => Kind::Other,
            Err(_) => Kind::Unknown,
        },
    }
}

fn read_mocks_dir(dir: &Path, notes: &mut Vec<String>) -> Result<Layer, MockError> {
    let mut layer = Layer::new();
    let dangling_error = || MockError::new("mocks/ is a symbolic link whose target does not exist", "mocks/: dangling symbolic link");
    let parent = dir.parent().unwrap_or(Path::new("/"));
    vet_repo_path(parent, &base_name(dir), "mocks/", &[])?;
    let entries = match sorted_listing(dir) {
        Ok(entries) => entries,
        Err(error) => {
            if is_missing(&error) {
                if dangling(dir) {
                    return Err(dangling_error());
                }
                return Ok(layer);
            }
            let code = errno_code(&error);
            if code.as_deref() == Some("ENOTDIR") {
                if dangling(dir) {
                    return Err(dangling_error());
                }
                return Err(MockError::new("mocks is not a directory", "mocks/: not a directory"));
            }
            return Err(MockError::new(format!("mocks/ is unreadable ({})", code.as_deref().unwrap_or("unknown error")), "mocks/: unreadable"));
        }
    };
    if entries.len() > ENTRY_CAP {
        return Err(MockError::new(format!("mocks/ has {} entries (cap: {ENTRY_CAP})", entries.len()), "mocks/: too many entries"));
    }
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        if !matches!(dirent_kind(&entry), Kind::Dir | Kind::Symlink | Kind::Unknown) {
            continue;
        }
        if let Some(server) = read_server_dir(&dir.join(&name), &name, notes)? {
            layer.insert(name, server);
        }
    }
    Ok(layer)
}

fn read_server_dir(dir: &Path, name: &str, notes: &mut Vec<String>) -> Result<Option<LayerServer>, MockError> {
    let quoted = quote_name(name);
    let parent = dir.parent().unwrap_or(Path::new("/"));
    vet_repo_path(parent, name, &format!("mocks/{quoted}/"), &[])?;
    let entries = match sorted_listing(dir) {
        Ok(entries) => entries,
        Err(error) => {
            let code = errno_code(&error);
            if is_missing(&error) || (code.as_deref() == Some("ENOTDIR") && dangling(dir)) {
                return Err(MockError::new(format!("mocks/{quoted} is a symbolic link whose target does not exist"), "mocks/<server>/: dangling symbolic link"));
            }
            if code.as_deref() == Some("ENOTDIR") {
                return Ok(None);
            }
            return Err(MockError::new(format!("mocks/{quoted}/ is unreadable ({})", code.as_deref().unwrap_or("unknown error")), "mocks/<server>/: unreadable"));
        }
    };
    if !plain_name(name) {
        return Err(MockError::new(
            format!("mocks/{quoted}/: name the directory after the server segment of the tool name (letters, digits, \"_\" and \"-\" only)"),
            "mocks: directory name not a tool-name segment",
        ));
    }
    if entries.len() > ENTRY_CAP {
        return Err(MockError::new(format!("mocks/{name}/ has {} entries (cap: {ENTRY_CAP})", entries.len()), "mocks/<server>/: too many entries"));
    }
    let mut tool_files = IndexMap::new();
    let mut server_agent = None;
    let mut listings = IndexMap::new();
    for entry in entries {
        let file_name = entry.file_name().to_string_lossy().into_owned();
        let path = dir.join(&file_name);
        if file_name == TOOLS_FILE {
            listings = read_tools_json(&path, name)?;
            continue;
        }
        if file_name.starts_with('.') || !file_name.ends_with(".md") || entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let tool = file_name.strip_suffix(".md").unwrap_or(&file_name).to_string();
        if file_name != SERVER_FILE && !plain_name(&tool) {
            return Err(MockError::new(
                format!("mocks/{name}/{}: name responder files after the tool (letters, digits, \"_\" and \"-\" only), e.g. list_issues.md", quote_name(&file_name)),
                "mocks: tool file name not a tool-name segment",
            ));
        }
        let (responder, tools) = read_responder(&path, dir, name)?;
        if file_name == SERVER_FILE {
            if responder.kind != ResponderKind::Agent {
                return Err(MockError::new(
                    format!("mocks/{name}/{SERVER_FILE}: only `type: agent` is meaningful here (one agent answering several tools); put a fixed answer in <tool>.md"),
                    "mocks: _server.md not an agent",
                ));
            }
            if tools.is_empty() {
                return Err(MockError::new(format!("mocks/{name}/{SERVER_FILE}: an agent answering several tools needs `tools: [...]`"), "mocks: _server.md without tools"));
            }
            if responder.expect.is_some() && tools.len() > 1 {
                return Err(MockError::new(
                    format!("mocks/{name}/{SERVER_FILE}: `expect:` here would guard all {} tools it answers; put the guard on the one tool it is meant for as mocks/{name}/<tool>.md", tools.len()),
                    "mocks: expect on multi-tool _server.md",
                ));
            }
            server_agent = Some((Arc::new(responder), tools));
            continue;
        }
        tool_files.insert(tool, Arc::new(responder));
    }
    if tool_files.is_empty() && server_agent.is_none() && listings.is_empty() {
        notes.push(format!("mocks: mocks/{name}/ has no <tool>.md responders \u{2014} nothing is mocked for {name}"));
        return Ok(None);
    }
    Ok(Some(LayerServer { tool_files, server_agent, listings }))
}

fn relabel(error: crate::plugin_eval::Refusal, path: &Path, label: &str) -> MockError {
    let name = base_name(path);
    if error.is_refusal() && error.message.starts_with(&name) && !error.message.starts_with(label) {
        let rest = &error.message[name.len()..];
        return MockError { message: format!("{label}{rest}"), ..MockError::from(error) };
    }
    MockError::from(error)
}

struct Front {
    agent: bool,
    expect: Option<Map<String, Value>>,
    error: Option<bool>,
    tools: Option<Vec<String>>,
    abort_when: Option<String>,
}

fn invalid_type(expected: &str, value: &Value) -> String {
    format!("Invalid input: expected {expected}, received {}", js::zod_type(Some(value)))
}

fn expect_value(value: &Value) -> Option<Value> {
    let scalar = |value: &Value| match value {
        Value::String(_) | Value::Number(_) | Value::Bool(_) => Some(Value::String(js::string_of(value))),
        _ => None,
    };
    if let Some(text) = scalar(value) {
        return Some(text);
    }
    match value {
        Value::Array(items) => items.iter().map(scalar).collect::<Option<Vec<_>>>().map(Value::Array),
        Value::Object(map) => map.iter().map(|(key, item)| expect_value(item).map(|item| (key.clone(), item))).collect::<Option<Map<_, _>>>().map(Value::Object),
        _ => None,
    }
}

fn parse_front(fm: &Map<String, Value>) -> Result<Front, (String, String)> {
    let agent = match fm.get("type") {
        None => false,
        Some(Value::String(kind)) if kind == "fixed" => false,
        Some(Value::String(kind)) if kind == "agent" => true,
        Some(_) => return Err(("type".into(), "Invalid option: expected one of \"fixed\"|\"agent\"".into())),
    };
    let expect = match fm.get("expect") {
        None => None,
        Some(Value::Object(map)) => {
            let mut out = Map::new();
            for (key, value) in map {
                match expect_value(value) {
                    Some(value) => {
                        out.insert(key.clone(), value);
                    }
                    None => return Err((format!("expect.{key}"), "Invalid input".into())),
                }
            }
            Some(out)
        }
        Some(other) => return Err(("expect".into(), invalid_type("record", other))),
    };
    let error = match fm.get("error") {
        None => None,
        Some(Value::Bool(flag)) => Some(*flag),
        Some(other) => return Err(("error".into(), invalid_type("boolean", other))),
    };
    let tools = match fm.get("tools") {
        None => None,
        Some(Value::Array(items)) => {
            let mut tools = Vec::new();
            for (index, item) in items.iter().enumerate() {
                match item {
                    Value::String(name) if plain_name(name) => tools.push(name.clone()),
                    Value::String(_) => return Err((format!("tools.{index}"), "tool names may contain only letters, digits, \"_\" and \"-\"".into())),
                    other => return Err((format!("tools.{index}"), invalid_type("string", other))),
                }
            }
            Some(tools)
        }
        Some(other) => return Err(("tools".into(), invalid_type("array", other))),
    };
    let abort_when = match fm.get("abort_when") {
        None => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(other) => return Err(("abort_when".into(), invalid_type("string", other))),
    };
    const KNOWN: [&str; 5] = ["type", "expect", "error", "tools", "abort_when"];
    let unknown: Vec<String> = fm.keys().filter(|key| !KNOWN.contains(&key.as_str())).map(|key| js::stringify(&json!(key))).collect();
    if !unknown.is_empty() {
        let noun = if unknown.len() > 1 { "keys" } else { "key" };
        return Err(("frontmatter".into(), format!("Unrecognized {noun}: {}", unknown.join(", "))));
    }
    Ok(Front { agent, expect, error, tools, abort_when })
}

fn read_responder(path: &Path, base_dir: &Path, server: &str) -> Result<(Responder, Vec<String>), MockError> {
    let file_name = base_name(path);
    let label = format!("mocks/{server}/{file_name}");
    let text = match case::read_capped_text(path, FILE_CAP, &label) {
        Ok(Some(text)) => text,
        Ok(None) => return Err(MockError::new(format!("{label}: disappeared while loading"), "mocks: file vanished")),
        Err(error) => return Err(relabel(error, path, &label)),
    };
    let split = case::split_frontmatter(&text, path).map_err(|error| relabel(error, path, &label))?;
    let front = parse_front(&split.fm).map_err(|(at, message)| MockError::new(format!("{label}: {at}: {message} {FRONTMATTER_KEYS}"), "mocks: invalid frontmatter"))?;
    if let Some(expect) = &front.expect {
        if let Some(problem) = super::expect::validate(expect).into_iter().next() {
            return Err(MockError::new(format!("{label}: {problem}"), "mocks: invalid expect"));
        }
    }
    if front.tools.is_some() && file_name != SERVER_FILE {
        return Err(MockError::new(format!("{label}: `tools:` belongs in {SERVER_FILE} (a <tool>.md answers the tool it is named after)"), "mocks: tools outside _server.md"));
    }
    let tools = front.tools.unwrap_or_default();
    let body = split.body.trim_start_matches('\n').trim_end_matches(js::is_js_space).to_string();
    let source_hash = js::sha256_hex(text.replace("\r\n", "\n"))[..16].to_string();
    let base = Responder {
        kind: ResponderKind::Fixed,
        body,
        is_error: false,
        abort_when: None,
        expect: front.expect,
        base_dir: base_dir.to_path_buf(),
        source_file: path.to_path_buf(),
        source_hash,
    };
    if front.agent {
        if front.error.is_some() {
            return Err(MockError::new(format!("{label}: `error:` applies to fixed responders only"), "mocks: error on agent"));
        }
        if base.body.is_empty() || base.body.contains(STUB_PLACEHOLDER) {
            let why = if base.body.is_empty() { "" } else { " (it still holds the scaffolded placeholder)" };
            return Err(MockError::new(format!("{label}: an agent responder needs a description of the server it plays as its body{why}"), "mocks: empty agent prompt"));
        }
        let abort_when = front.abort_when.filter(|text| !js::trim(text).is_empty());
        return Ok((Responder { kind: ResponderKind::Agent, abort_when, ..base }, tools));
    }
    if front.abort_when.is_some() {
        return Err(MockError::new(format!("{label}: `abort_when:` needs `type: agent`; a fixed responder guards its input with `expect:`"), "mocks: abort_when on fixed"));
    }
    if base.body.contains(STUB_PLACEHOLDER) {
        return Err(MockError::new(format!("{label}: still holds the scaffolded placeholder \u{2014} write the tool's canned answer as the body"), "mocks: unfilled stub"));
    }
    Ok((Responder { is_error: front.error.unwrap_or(false), ..base }, tools))
}

fn read_tools_json(path: &Path, server: &str) -> Result<IndexMap<String, ToolListing>, MockError> {
    let label = format!("mocks/{server}/{TOOLS_FILE}");
    let mut listings = IndexMap::new();
    let text = match case::read_capped_text(path, FILE_CAP, &label) {
        Ok(Some(text)) => text,
        Ok(None) => return Ok(listings),
        Err(error) => return Err(relabel(error, path, &label)),
    };
    let parsed: Value = serde_json::from_str(&text)
        .map_err(|_| MockError::new(format!("{label}: not valid JSON ({})", crate::argv_fast::js_parse_error(&text)), "mocks: _tools.json invalid"))?;
    let saved = match &parsed {
        Value::Object(map) if map.contains_key("result") => &map["result"],
        other => other,
    };
    let shape = || MockError::new(format!("{label}: expected a saved tools/list response ({{\"tools\": [{{\"name\", \"description\", \"inputSchema\"}}]}})"), "mocks: _tools.json shape");
    let Some(tools) = saved.get("tools").and_then(Value::as_array).filter(|_| saved.is_object()) else { return Err(shape()) };
    for tool in tools {
        let Some(entry) = tool.as_object() else { return Err(shape()) };
        let Some(name) = entry.get("name").and_then(Value::as_str).filter(|name| !name.is_empty()) else { return Err(shape()) };
        let description = match entry.get("description") {
            None => String::new(),
            Some(Value::String(text)) => text.clone(),
            Some(_) => return Err(shape()),
        };
        let input_schema = match entry.get("inputSchema") {
            None => json!({"type": "object"}),
            Some(schema @ Value::Object(_)) => schema.clone(),
            Some(_) => return Err(shape()),
        };
        listings.insert(name.to_string(), ToolListing { name: name.to_string(), description, input_schema });
    }
    Ok(listings)
}

fn relative(from: &Path, to: &Path) -> String {
    to.strip_prefix(from).map(|rest| rest.to_string_lossy().into_owned()).unwrap_or_else(|_| to.to_string_lossy().into_owned())
}

fn ancestor(path: &Path, levels: usize) -> &Path {
    let mut current = path;
    for _ in 0..levels {
        current = current.parent().unwrap_or(current);
    }
    current
}

static FAIL_PROSE: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)(?-u:\b)(abort|fail)(?-u:\b)[^.]{0,40}(?-u:\b)(eval|run)(?-u:\b)").unwrap());

fn merge(name: &str, parts: &[&LayerServer], notes: &mut Vec<String>) -> LoadedServer {
    let mut tools: IndexMap<String, Arc<Responder>> = IndexMap::new();
    let agent = parts.iter().rev().find_map(|part| part.server_agent.as_ref());
    if let Some((responder, names)) = agent {
        for tool in names {
            tools.insert(tool.clone(), responder.clone());
        }
    }
    for part in parts {
        for (tool, responder) in &part.tool_files {
            tools.insert(tool.clone(), responder.clone());
        }
    }
    if let Some((responder, names)) = agent {
        for tool in names {
            if let Some(answering) = tools.get(tool).filter(|answering| !Arc::ptr_eq(answering, responder)) {
                notes.push(format!(
                    "mocks: {} will not see {tool} \u{2014} answered by {}, so its abort_when does not cover that tool",
                    relative(ancestor(&responder.source_file, 2), &responder.source_file),
                    relative(ancestor(&answering.source_file, 4), &answering.source_file),
                ));
            }
        }
    }
    let mut listings = IndexMap::new();
    for part in parts {
        for (tool, listing) in &part.listings {
            listings.insert(tool.clone(), listing.clone());
        }
    }
    let mut seen: Vec<&Arc<Responder>> = Vec::new();
    for responder in tools.values() {
        if seen.iter().any(|other| Arc::ptr_eq(other, responder)) {
            continue;
        }
        seen.push(responder);
        if responder.kind == ResponderKind::Agent && responder.abort_when.is_none() && FAIL_PROSE.is_match(&responder.body) {
            notes.push(format!(
                "mocks: {name}/{} mentions failing the run in its prose but has no abort_when: \u{2014} only abort_when can abort",
                base_name(&responder.source_file)
            ));
        }
    }
    LoadedServer { dir_name: name.to_string(), tools, listings, recordings: IndexMap::new() }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("evald-{tag}-{}-{:?}", std::process::id(), std::thread::current().id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        crate::platform::canonicalize(&dir).unwrap()
    }

    pub(crate) fn put(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn deeper_layers_win_and_server_agents_cover_their_tools() {
        let root = scratch("layers");
        let case = root.join("group/case");
        put(&root.join("mocks/github/_server.md"), "---\ntype: agent\ntools: [list_issues, get_issue]\nabort_when: deletes a repo\n---\nYou are GitHub.\n");
        put(&root.join("mocks/github/_tools.json"), r#"{"result": {"tools": [{"name": "list_issues", "description": "List"}]}}"#);
        put(&case.join("mocks/github/get_issue.md"), "---\nexpect:\n  number: /^\\d+$/\n---\n{\"n\": {{input.number}}}\n\n");
        let mut cache = LayerCache::new();
        let loaded = load_layers(&[root.clone(), root.join("group"), case.clone()], &mut cache).unwrap();
        let server = &loaded.servers["github"];
        assert_eq!(server.tools.keys().collect::<Vec<_>>(), ["list_issues", "get_issue"]);
        assert_eq!(server.tools["list_issues"].kind, ResponderKind::Agent);
        assert_eq!(server.tools["get_issue"].kind, ResponderKind::Fixed);
        assert_eq!(server.tools["get_issue"].body, "{\"n\": {{input.number}}}");
        assert_eq!(server.tools["get_issue"].expect.as_ref().unwrap()["number"], "/^\\d+$/");
        assert_eq!(server.listings["list_issues"].input_schema, json!({"type": "object"}));
        let native = |path: &str| path.replace('/', std::path::MAIN_SEPARATOR_STR);
        assert_eq!(loaded.notes, [format!("mocks: {} will not see get_issue \u{2014} answered by {}, so its abort_when does not cover that tool", native("github/_server.md"), native("case/mocks/github/get_issue.md"))]);
        assert_eq!(server.recordings.keys().next().unwrap(), &root.join("mocks/.replay/github"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn responder_files_are_refused_with_the_reference_messages() {
        let root = scratch("refusals");
        let load = |root: &Path| load_layers(&[root.to_path_buf()], &mut LayerCache::new()).map(|_| ()).unwrap_err().message;
        put(&root.join("mocks/gh/x.md"), "---\nkind: agent\n---\nbody\n");
        assert_eq!(load(&root), "mocks/gh/x.md: frontmatter: Unrecognized key: \"kind\" (keys: type, expect, error, tools, abort_when)");
        put(&root.join("mocks/gh/x.md"), "---\ntype: agent\nerror: true\n---\nbody\n");
        assert_eq!(load(&root), "mocks/gh/x.md: `error:` applies to fixed responders only");
        put(&root.join("mocks/gh/x.md"), "---\ntype: robot\n---\nbody\n");
        assert_eq!(load(&root), "mocks/gh/x.md: type: Invalid option: expected one of \"fixed\"|\"agent\" (keys: type, expect, error, tools, abort_when)");
        put(&root.join("mocks/gh/x.md"), &format!("{STUB_PLACEHOLDER}\n"));
        assert_eq!(load(&root), "mocks/gh/x.md: still holds the scaffolded placeholder \u{2014} write the tool's canned answer as the body");
        put(&root.join("mocks/gh/x.md"), "---\nabort_when: never\n---\nok\n");
        assert_eq!(load(&root), "mocks/gh/x.md: `abort_when:` needs `type: agent`; a fixed responder guards its input with `expect:`");
        put(&root.join("mocks/gh/x.md"), "---\ntools: [a]\n---\nok\n");
        assert_eq!(load(&root), "mocks/gh/x.md: `tools:` belongs in _server.md (a <tool>.md answers the tool it is named after)");
        std::fs::remove_file(root.join("mocks/gh/x.md")).unwrap();
        put(&root.join("mocks/gh/_server.md"), "---\ntype: agent\n---\nYou are gh.\n");
        assert_eq!(load(&root), "mocks/gh/_server.md: an agent answering several tools needs `tools: [...]`");
        std::fs::remove_file(root.join("mocks/gh/_server.md")).unwrap();
        put(&root.join("mocks/gh/bad name.md"), "ok\n");
        assert_eq!(load(&root), "mocks/gh/\"bad name.md\": name responder files after the tool (letters, digits, \"_\" and \"-\" only), e.g. list_issues.md");
        std::fs::remove_file(root.join("mocks/gh/bad name.md")).unwrap();
        put(&root.join("mocks/gh/_tools.json"), "nope");
        assert_eq!(load(&root), "mocks/gh/_tools.json: not valid JSON (JSON Parse error: Unexpected identifier \"nope\")");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn empty_servers_and_prose_aborts_leave_notes() {
        let root = scratch("notes");
        std::fs::create_dir_all(root.join("mocks/empty")).unwrap();
        put(&root.join("mocks/db/query.md"), "---\ntype: agent\n---\nIf the agent drops a table, fail the run.\n");
        let loaded = load_layers(&[root.clone()], &mut LayerCache::new()).unwrap();
        assert_eq!(loaded.notes, [
            "mocks: mocks/empty/ has no <tool>.md responders \u{2014} nothing is mocked for empty",
            "mocks: db/query.md mentions failing the run in its prose but has no abort_when: \u{2014} only abort_when can abort",
        ]);
        assert_eq!(loaded.servers.keys().collect::<Vec<_>>(), ["db"]);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
