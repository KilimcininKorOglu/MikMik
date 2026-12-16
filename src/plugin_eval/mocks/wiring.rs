use crate::util::string_enum;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use serde_json::{json, Map, Value};

use super::load::{self, LayerCache, LoadedMocks, LoadedServer, Responder};
use super::relay::{AgentRun, AgentService, AgentSpec, ReplayTally, RelaySpec};
use super::{js, name_segment, server_prefix, tool_full_name, MockError, MockErrorKind, ResponderKind, Unenumerable, UnenumerableReason, MOCK_CONFIG_FILE, STAND_IN_FLAG};
use crate::plugin_eval::{is_within, one_line, vet_repo_path};

pub(crate) const BUDGET_PER_TURN: u32 = 4;
const MCP_KNOBS: [&str; 4] = ["MAX_MCP_OUTPUT_TOKENS", "MCP_TOOL_TIMEOUT", "MCP_TIMEOUT", "CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT"];

pub(crate) fn call_budget(max_turns: u32) -> u32 {
    BUDGET_PER_TURN * max_turns
}

string_enum! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum ServerKind {
        Shadow = "shadow",
        Standalone = "standalone",
    }
}

#[derive(Clone, Debug)]
pub(crate) struct MockServer {
    pub(crate) kind: ServerKind,
    pub(crate) withheld: bool,
    pub(crate) registered_name: String,
    pub(crate) segment: String,
    pub(crate) loaded: LoadedServer,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Declared {
    pub(crate) plugin_name: String,
    pub(crate) server_name: String,
}

type DeclaredSet = (IndexMap<String, Declared>, Vec<Unenumerable>);

#[derive(Default)]
pub(crate) struct PrepareCtx {
    declared: HashMap<String, Result<DeclaredSet, MockError>>,
    layers: LayerCache,
}

impl PrepareCtx {
    pub(crate) fn new() -> Self {
        Self::default()
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Prepared {
    pub(crate) servers: Vec<MockServer>,
    pub(crate) notes: Vec<String>,
}

fn unenumerable(dir_name: &str, reason: UnenumerableReason, message: String, telemetry: &str) -> MockError {
    MockError::of_kind(MockErrorKind::Unenumerable(Unenumerable { dir_name: dir_name.to_string(), reason }), message, telemetry)
}

fn base_name(path: &Path) -> String {
    path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default()
}

fn is_bundle(entry: &str) -> bool {
    entry.ends_with(".mcpb") || entry.ends_with(".dxt")
}

enum Enumerated {
    Servers(IndexMap<String, Declared>),
    Children(Vec<PathBuf>),
}

fn enumerate_plugin(dir: &Path, top_level: bool) -> Result<Enumerated, MockError> {
    let name = base_name(dir);
    if dir.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("zip")) {
        return Err(unenumerable(
            &name,
            UnenumerableReason::Archive,
            format!("mocks: plugin {name} is an archive; record mode cannot enumerate (and so cannot mock or withhold) the MCP servers inside it \u{2014} extract it and point the case at the directory, or pass --allow-real-servers to run whatever servers it contains for real"),
            "mocks: plugin is an archive",
        ));
    }
    if top_level {
        let folder_error = |detail: String| {
            unenumerable(
                &name,
                UnenumerableReason::Folder,
                format!("mocks: the MCP servers under {name} cannot be enumerated ({detail}) \u{2014} fix it, or pass --allow-real-servers to run without enumerating"),
                "mocks: plugin folder not listed",
            )
        };
        if let Err(refusal) = vet_repo_path(dir, ".claude-plugin/plugin.json", "manifest", &[]) {
            return Err(folder_error(refusal.message));
        }
        if let Err(error) = std::fs::read_dir(dir) {
            return Err(folder_error(format!("it cannot be listed: {}", crate::plugin_eval::errno_code(&error).unwrap_or_else(|| "UNKNOWN".into()))));
        }
        if let crate::plugin_market::inline::DirKind::Collection { children, .. } = crate::plugin_market::inline::classify(dir) {
            return Ok(Enumerated::Children(children.into_iter().map(|child| dir.join(child)).collect()));
        }
    }
    let manifest_error = |detail: String| {
        crate::skills::debug_log_at("ERROR", &format!("eval mocks: {name}: manifest does not load: {detail}"));
        unenumerable(
            &name,
            UnenumerableReason::Manifest,
            format!("mocks: plugin {name}'s manifest does not load, so the MCP servers it declares cannot be enumerated (record mode needs that list to mock or withhold them) \u{2014} fix the manifest, or pass --allow-real-servers to run without enumerating"),
            "mocks: plugin manifest does not load",
        )
    };
    let manifest_path = dir.join(".claude-plugin/plugin.json");
    let manifest: Option<Value> = match crate::plugin_eval::case::read_capped_text(&manifest_path, 1_048_576, "plugin manifest") {
        Ok(Some(text)) => Some(serde_json::from_str(text.trim_start_matches('\u{feff}')).map_err(|error| manifest_error(error.to_string()))?),
        Ok(None) => None,
        Err(refusal) => return Err(manifest_error(refusal.message)),
    };
    let plugin_name = crate::plugin_market::inline::load(dir, 0).map_err(|error| manifest_error(error.get("message").and_then(Value::as_str).unwrap_or("invalid manifest").to_string()))?;
    let declared_entries = manifest.as_ref().and_then(|manifest| manifest.get("mcpServers"));
    let bundles: Vec<String> = match declared_entries {
        Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).filter(|entry| is_bundle(entry)).map(str::to_string).collect(),
        Some(Value::String(entry)) if is_bundle(entry) => vec![entry.clone()],
        _ => Vec::new(),
    };
    if !bundles.is_empty() {
        return Err(unenumerable(
            &name,
            UnenumerableReason::Mcpb,
            format!("mocks: plugin {plugin_name} declares MCP servers through an MCPB bundle ({}); mocks can only shadow servers declared inline or in .mcp.json, and record mode cannot withhold a server it cannot enumerate \u{2014} pass --allow-real-servers to run this plugin's real servers", bundles.join(", ")),
            "mocks: plugin uses MCPB",
        ));
    }
    let mut declared = IndexMap::new();
    if let Some(Value::Object(servers)) = crate::plugin_list::plugin_mcp_servers(dir) {
        for server in servers.keys() {
            declared.insert(format!("plugin:{plugin_name}:{server}"), Declared { plugin_name: plugin_name.clone(), server_name: server.clone() });
        }
    }
    Ok(Enumerated::Servers(declared))
}

fn declared_servers(plugin_dirs: &[PathBuf], mut sink: Option<&mut Vec<Unenumerable>>) -> Result<IndexMap<String, Declared>, MockError> {
    let mut declared = IndexMap::new();
    let mut queue: Vec<PathBuf> = plugin_dirs.to_vec();
    let mut index = 0;
    while index < queue.len() {
        let dir = queue[index].clone();
        let top_level = index < plugin_dirs.len();
        index += 1;
        match enumerate_plugin(&dir, top_level) {
            Ok(Enumerated::Children(children)) => queue.extend(children),
            Ok(Enumerated::Servers(servers)) => declared.extend(servers),
            Err(MockError { kind: MockErrorKind::Unenumerable(why), .. }) if sink.is_some() => {
                if let Some(sink) = sink.as_deref_mut() {
                    sink.push(why);
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(declared)
}

fn quoted_list(names: &[String], separator: &str) -> String {
    names.iter().map(|name| format!("\"{name}\"")).collect::<Vec<_>>().join(separator)
}

pub(crate) fn match_servers(loaded: LoadedMocks, declared: &IndexMap<String, Declared>, allow_real_servers: bool, unenumerable: &[Unenumerable]) -> Result<Prepared, MockError> {
    let mut by_segment: IndexMap<String, String> = IndexMap::new();
    let mut by_server: IndexMap<String, Vec<String>> = IndexMap::new();
    for (registered, entry) in declared {
        let segment = name_segment(registered);
        if let Some(first) = by_segment.get(&segment) {
            if loaded.servers.is_empty() {
                continue;
            }
            return Err(MockError::new(
                format!("mocks: the plugins under test declare MCP servers \"{first}\" and \"{registered}\", whose tool names collide ({segment}) \u{2014} mocks cannot tell them apart; rename one"),
                "mocks: declared servers collide after normalization",
            ));
        }
        by_segment.insert(segment, registered.clone());
        by_server.entry(name_segment(&entry.server_name)).or_default().push(registered.clone());
    }
    let mut servers: Vec<MockServer> = Vec::new();
    for (dir_name, server) in loaded.servers {
        let segment = name_segment(&dir_name);
        if segment != dir_name {
            return Err(MockError::new(
                format!("mocks/{dir_name}/: name the directory after the server segment of the tool name (letters, digits, \"_\" and \"-\" only), e.g. mocks/{segment}/"),
                "mocks: directory name not a tool-name segment",
            ));
        }
        if let Some(registered) = by_segment.get(&dir_name) {
            servers.push(MockServer { kind: ServerKind::Shadow, withheld: false, registered_name: registered.clone(), segment: dir_name.clone(), loaded: server });
            continue;
        }
        let candidates = by_server.get(&dir_name).cloned().unwrap_or_default();
        if candidates.len() > 1 {
            let plugins: Vec<String> = candidates.iter().map(|name| declared.get(name).map_or_else(|| name.clone(), |entry| entry.plugin_name.clone())).collect();
            let renames: Vec<String> = candidates.iter().map(|name| format!("mocks/{}/", name_segment(name))).collect();
            return Err(MockError::new(
                format!("ambiguous mock server \"{dir_name}\": declared by plugins {} \u{2014} rename mocks/{dir_name}/ to {}", plugins.join(" and "), renames.join(" or ")),
                "mocks: ambiguous server name",
            ));
        }
        if let Some(registered) = candidates.first() {
            servers.push(MockServer { kind: ServerKind::Shadow, withheld: false, registered_name: registered.clone(), segment: name_segment(registered), loaded: server });
            continue;
        }
        servers.push(MockServer { kind: ServerKind::Standalone, withheld: false, registered_name: dir_name.clone(), segment: name_segment(&dir_name), loaded: server });
    }
    let shadowed: HashSet<String> = servers.iter().filter(|server| server.kind == ServerKind::Shadow).map(|server| server.registered_name.clone()).collect();
    let standalone: Vec<&MockServer> = servers.iter().filter(|server| server.kind == ServerKind::Standalone).collect();
    let unmocked: Vec<String> = declared.keys().filter(|name| !shadowed.contains(*name)).cloned().collect();
    let mut notes = loaded.notes;
    if !standalone.is_empty() && !unmocked.is_empty() {
        let one = standalone.len() == 1;
        notes.push(format!(
            "mocks: {} {} no server the plugins declare, so {} served as standalone \u{2014} rename the directory if that was meant to shadow {}",
            standalone.iter().map(|server| format!("mocks/{}/", server.loaded.dir_name)).collect::<Vec<_>>().join(", "),
            if one { "matches" } else { "match" },
            if one { "it is" } else { "they are" },
            quoted_list(&unmocked, " or "),
        ));
    }
    if !unmocked.is_empty() {
        let names = quoted_list(&unmocked, ", ");
        let one = unmocked.len() == 1;
        if allow_real_servers {
            notes.push(format!(
                "mocks: {names} {} no mock \u{2014} the plugin's REAL server {} (--allow-real-servers), as you, outside the sandbox that confines shell tools",
                if one { "has" } else { "have" },
                if one { "process starts" } else { "processes start" },
            ));
        } else {
            notes.push(format!(
                "mocks: {names} {} no mock and {} NOT started \u{2014} {} tools are unavailable this run; add mocks/<server>/ to mock {}, or pass --allow-real-servers to run the plugin's real {} (as you, outside the sandbox)",
                if one { "has" } else { "have" },
                if one { "is" } else { "are" },
                if one { "its" } else { "their" },
                if one { "it" } else { "them" },
                if one { "server" } else { "servers" },
            ));
            let mut taken: HashSet<String> = servers.iter().map(|server| server.loaded.dir_name.clone()).collect();
            for registered in &unmocked {
                let segment = name_segment(registered);
                let mut dir_name = segment.clone();
                let mut suffix = 2;
                while taken.contains(&dir_name) {
                    dir_name = format!("{segment}~{suffix}");
                    suffix += 1;
                }
                taken.insert(dir_name.clone());
                servers.push(MockServer { kind: ServerKind::Shadow, withheld: true, registered_name: registered.clone(), segment, loaded: LoadedServer::empty(&dir_name) });
            }
        }
    }
    for server in servers.iter().filter(|server| !server.withheld) {
        let dir_name = &server.loaded.dir_name;
        if dir_name.contains("__") {
            return Err(MockError::new(format!("mocks/{dir_name}/: \"__\" is the tool-name separator and cannot appear in a mock directory name"), "mocks: __ in directory name"));
        }
        if let Some(tool) = server.loaded.tools.keys().find(|tool| tool.contains("__")) {
            return Err(MockError::new(format!("mocks/{dir_name}/{tool}.md: \"__\" is the tool-name separator and cannot appear in a mocked tool name"), "mocks: __ in tool name"));
        }
    }
    if !unenumerable.is_empty() {
        if let Some(server) = servers.iter().find(|server| server.kind == ServerKind::Standalone && server.segment.starts_with("plugin_")) {
            return Err(MockError::new(
                format!(
                    "mocks/{}/ names a plugin-scoped server, but plugin {} under test could not be enumerated (--allow-real-servers runs its real servers), so this directory cannot be told apart from one of ITS servers and its tool names would be granted against the real thing \u{2014} extract/fix that plugin so it can be enumerated, or rename the directory",
                    server.loaded.dir_name,
                    unenumerable.iter().map(|entry| entry.dir_name.clone()).collect::<Vec<_>>().join(", "),
                ),
                "mocks: plugin-scoped standalone mock beside an unenumerable plugin",
            ));
        }
    }
    let covered: HashSet<&String> = servers.iter().filter(|server| server.kind == ServerKind::Shadow).map(|server| &server.registered_name).collect();
    let real_prefixes: Vec<String> = declared.keys().filter(|name| !covered.contains(name)).map(|name| server_prefix(name)).collect();
    for server in &servers {
        for tool in server.loaded.tools.keys() {
            let minted = tool_full_name(&server.registered_name, tool);
            if real_prefixes.iter().any(|prefix| minted.starts_with(prefix.as_str())) {
                return Err(MockError::new(
                    format!("mocks/{}/{tool}.md would be served as {minted}, a tool name that belongs to a REAL (unmocked) server the plugins declare \u{2014} rename the directory to shadow that server, or the tool", server.loaded.dir_name),
                    "mocks: minted name collides with a real server",
                ));
            }
        }
    }
    let mut by_mocked_segment: HashMap<&str, &str> = HashMap::new();
    for server in servers.iter().filter(|server| !server.withheld) {
        if let Some(first) = by_mocked_segment.get(server.segment.as_str()) {
            return Err(MockError::new(
                format!("mocks/{first}/ and mocks/{}/ both mock the server \"{}\" \u{2014} keep one", server.loaded.dir_name, server.registered_name),
                "mocks: two directories for one server",
            ));
        }
        by_mocked_segment.insert(&server.segment, &server.loaded.dir_name);
    }
    Ok(Prepared { servers, notes })
}

fn segments(path: &Path) -> Vec<String> {
    path.components().filter_map(|part| match part {
        std::path::Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
        _ => None,
    }).collect()
}

fn layer_top(case_dir: &Path, root: &Path, eval_dir_segments: &[String]) -> PathBuf {
    if !eval_dir_segments.is_empty() {
        let mut found = None;
        let mut current = crate::plugin_eval::resolve_lexically(&crate::plugin_eval::cwd(), &case_dir.to_string_lossy());
        while is_within(&current, root) && current != root {
            if segments(&current).ends_with(eval_dir_segments) {
                found = Some(current.clone());
            }
            match current.parent() {
                Some(parent) if parent != current => current = parent.to_path_buf(),
                _ => break,
            }
        }
        if let Some(found) = found {
            return found;
        }
    }
    root.to_path_buf()
}

fn layer_dirs(case_dir: &Path, top: &Path) -> Vec<PathBuf> {
    let Some(parent) = case_dir.parent() else { return vec![case_dir.to_path_buf()] };
    if !is_within(parent, top) {
        return vec![case_dir.to_path_buf()];
    }
    let mut dirs = Vec::new();
    let mut current = parent;
    loop {
        dirs.push(current.to_path_buf());
        match current.parent() {
            Some(next) if next != current && is_within(next, top) => current = next,
            _ => break,
        }
    }
    dirs.reverse();
    dirs.push(case_dir.to_path_buf());
    dirs
}

pub(crate) fn prepare_case(case_dir: &Path, plugin_dirs: &[PathBuf], root: &Path, eval_dir_segments: &[String], ctx: &mut PrepareCtx, allow_real_servers: bool) -> Result<Prepared, MockError> {
    let dirs = layer_dirs(case_dir, &layer_top(case_dir, root, eval_dir_segments));
    let loaded = load::load_layers(&dirs, &mut ctx.layers)?;
    let key = format!(
        "{}\n{}",
        if allow_real_servers { "tolerant" } else { "strict" },
        plugin_dirs.iter().map(|dir| dir.to_string_lossy().into_owned()).collect::<Vec<_>>().join("\0")
    );
    let entry = ctx.declared.entry(key).or_insert_with(|| {
        let mut sink = Vec::new();
        declared_servers(plugin_dirs, allow_real_servers.then_some(&mut sink)).map(|declared| (declared, sink))
    });
    let (declared, unenumerable) = entry.clone()?;
    let mut notes: Vec<String> = unenumerable
        .iter()
        .map(|entry| format!("mocks: plugin {}'s MCP servers could not be enumerated here ({}); whatever it declares starts for REAL (--allow-real-servers), as you, outside the sandbox that confines shell tools", entry.dir_name, entry.reason.explain()))
        .collect();
    if loaded.servers.is_empty() && allow_real_servers {
        let mut all = loaded.notes;
        all.extend(notes);
        let names: Vec<String> = declared.keys().cloned().collect();
        if !names.is_empty() {
            let one = names.len() == 1;
            all.push(format!(
                "mocks: no mocks/ \u{2014} the plugin's REAL server {} {} {} (--allow-real-servers), as you, outside the sandbox that confines shell tools",
                if one { "process" } else { "processes" },
                quoted_list(&names, ", "),
                if one { "starts" } else { "start" },
            ));
        }
        return Ok(Prepared { servers: Vec::new(), notes: all });
    }
    let matched = match_servers(loaded, &declared, allow_real_servers, &unenumerable)?;
    notes.extend(matched.notes);
    Ok(Prepared { servers: matched.servers, notes })
}

pub(crate) fn summary(servers: &[MockServer]) -> String {
    servers
        .iter()
        .map(|server| {
            if server.withheld {
                return format!("{}[not started: no mock]", server.loaded.dir_name);
            }
            let pinned = server.loaded.replay_pinned();
            format!(
                "{}{}({}{})",
                server.loaded.dir_name,
                if server.kind == ServerKind::Standalone { "[standalone]" } else { "" },
                server.loaded.tools.iter().map(|(tool, responder)| format!("{tool}={}", responder.kind.as_str())).collect::<Vec<_>>().join(", "),
                if pinned > 0 { format!("; replay: {pinned} pinned") } else { String::new() },
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

pub(crate) fn has_agent(servers: &[MockServer]) -> bool {
    servers.iter().any(|server| server.loaded.tools.values().any(|responder| responder.kind == ResponderKind::Agent))
}

pub(crate) fn mocked_tool_names(servers: &[MockServer]) -> Vec<String> {
    servers.iter().flat_map(|server| server.loaded.tools.keys().map(|tool| tool_full_name(&server.registered_name, tool))).collect()
}

pub(crate) fn withheld_segments(servers: &[MockServer]) -> Vec<String> {
    servers.iter().filter(|server| server.withheld).map(|server| server.segment.clone()).collect()
}

pub(crate) fn for_arm(servers: &[MockServer], without: bool) -> Vec<MockServer> {
    servers.iter().filter(|server| !without || server.kind == ServerKind::Standalone).cloned().collect()
}

pub(crate) fn with_only(servers: &[MockServer]) -> bool {
    let served: Vec<&MockServer> = servers.iter().filter(|server| !server.withheld).collect();
    !served.is_empty() && served.iter().all(|server| server.kind != ServerKind::Standalone)
}

pub(crate) fn listing_warnings(servers: &[MockServer]) -> Vec<String> {
    servers
        .iter()
        .filter_map(|server| {
            let tools: Vec<&String> = server.loaded.tools.keys().filter(|tool| !server.loaded.listings.contains_key(*tool)).collect();
            (!tools.is_empty()).then(|| {
                let dir = &server.loaded.dir_name;
                format!(
                    "{dir}: no _tools.json entry for {} \u{2014} served with a permissive schema and no description; save the server's tools/list response as mocks/{dir}/_tools.json so the model sees the real tool",
                    tools.iter().map(|tool| tool.as_str()).collect::<Vec<_>>().join(", ")
                )
            })
        })
        .collect()
}

pub(crate) struct RunMockOptions<'a> {
    pub(crate) max_turns: u32,
    pub(crate) model: Option<String>,
    pub(crate) service: Option<&'a AgentService>,
    pub(crate) self_command: Vec<String>,
}

pub(crate) fn self_command() -> Vec<String> {
    vec![std::env::current_exe().map(|path| path.to_string_lossy().into_owned()).unwrap_or_else(|_| "claude".into())]
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RunServer {
    pub(crate) dir_name: String,
    pub(crate) registered_name: String,
    pub(crate) segment: String,
    pub(crate) kind: ServerKind,
    pub(crate) withheld: bool,
    pub(crate) tools: Vec<String>,
    pub(crate) tool_full_names: BTreeMap<String, String>,
    pub(crate) responder_kinds: BTreeMap<String, ResponderKind>,
    pub(crate) replay_pinned: usize,
    pub(crate) expects: BTreeMap<String, Option<Map<String, Value>>>,
}

pub(crate) struct RunMocks {
    pub(crate) config_path: PathBuf,
    pub(crate) call_log_path: PathBuf,
    pub(crate) nonce: String,
    pub(crate) mocked_tools: Vec<String>,
    pub(crate) agent_run: Option<AgentRun>,
    pub(crate) agent_call_budget: u32,
    pub(crate) servers: Vec<RunServer>,
}

impl RunMocks {
    pub(crate) fn report_json(&self, warnings: &[String], tally: Option<&super::monitor::MockTally>, cost_usd: f64, replay: ReplayTally) -> Value {
        let servers: Vec<Value> = self
            .servers
            .iter()
            .map(|server| {
                let mut entry = Map::new();
                entry.insert("server".into(), json!(server.dir_name));
                entry.insert("kind".into(), json!(server.kind.as_str()));
                if server.withheld {
                    entry.insert("withheld".into(), json!(true));
                }
                if server.replay_pinned > 0 {
                    entry.insert("replayPinned".into(), json!(server.replay_pinned));
                }
                entry.insert(
                    "tools".into(),
                    Value::Array(server.tools.iter().map(|tool| json!({"tool": tool, "responder": server.responder_kinds.get(tool).map_or("fixed", |kind| kind.as_str())})).collect()),
                );
                Value::Object(entry)
            })
            .collect();
        let (total, errors, unmocked) = match tally {
            Some(tally) => (tally.total, tally.errors, tally.unmocked.iter().map(|(tool, count)| json!({"tool": tool, "count": count})).collect()),
            None => (0, 0, Vec::new()),
        };
        json!({
            "servers": servers,
            "warnings": warnings.iter().map(|warning| one_line(warning)).collect::<Vec<_>>(),
            "calls": {"total": total, "errors": errors, "unmocked": unmocked, "costUsd": cost_usd, "replay": {"hits": replay.hits, "misses": replay.misses}},
        })
    }
}

fn managed_env_error(keys: &[&str]) -> MockError {
    let them = js::plural(keys.len(), "it", "them");
    MockError::of_kind(
        MockErrorKind::ManagedEnv,
        format!("mocks: managed settings set {} for every session \u{2014} the eval child would apply {them} over the defaults agent mocks are answered under, and each agent-mock run would fail as not served by its mocks. Remove {them} from managed settings for eval hosts, use fixed (canned) mocks for these tools, or run with --mocks off.", keys.join(", ")),
        "mocks: managed env pins an MCP knob agent mocks depend on",
    )
}

fn policy_blocked_error(names: &[String]) -> MockError {
    let n = names.len();
    MockError::of_kind(
        MockErrorKind::PolicyBlocked,
        format!("mocks: the managed MCP server policy (allowedMcpServers / deniedMcpServers) blocks the mock {} {} \u{2014} the eval child would silently drop {}. Allowlist the stand-in command for eval runs, or run with --mocks off.", js::plural(n, "stand-in", "stand-ins"), quoted_list(names, ", "), js::plural(n, "it", "them")),
        "mocks: stand-in blocked by managed MCP policy",
    )
}

fn withhold_policy_error(names: &[String]) -> MockError {
    let n = names.len();
    MockError::of_kind(
        MockErrorKind::WithholdPolicy,
        format!(
            "mocks: the managed MCP server policy (allowedMcpServers / deniedMcpServers) drops the empty {} record mode registers to keep {} from starting, so {} cannot be withheld here. Allowlist the stand-in command for eval runs, or pass --allow-real-servers to let the plugin's real {} run instead (as you, outside the sandbox; the same policy then applies to {} in the child).",
            js::plural(n, "stand-in", "stand-ins"),
            quoted_list(names, ", "),
            js::plural(n, "it", "they"),
            js::plural(n, "server", "servers"),
            js::plural(n, "it", "them"),
        ),
        "mocks: withheld stand-in blocked by managed MCP policy",
    )
}

fn enterprise_exclusive_error(dirs: &[String]) -> MockError {
    MockError::of_kind(
        MockErrorKind::EnterpriseExclusive,
        format!(
            "mocks: this machine's managed-mcp.json gives the organization exclusive control of MCP servers, so the eval child cannot register the mock {} for {} (nor the plugin's own servers) \u{2014} mocks cannot be served here; run the suite on a machine without managed-mcp.json, or with --mocks off (the plugin's servers still will not load under exclusive control)",
            js::plural(dirs.len(), "stand-in", "stand-ins"),
            dirs.iter().map(|dir| format!("mocks/{dir}/")).collect::<Vec<_>>().join(", "),
        ),
        "mocks: managed-mcp.json exclusive control blocks stand-ins",
    )
}

pub(crate) trait McpPolicy {
    fn exclusive(&self) -> bool;
    fn blocks(&self, name: &str, config: &Value) -> bool;
    fn managed_env_keys(&self) -> Vec<String>;
}

pub(crate) struct SessionPolicy;

impl McpPolicy for SessionPolicy {
    fn exclusive(&self) -> bool {
        crate::mcp::policy::Policy::current().exclusive()
    }

    fn blocks(&self, name: &str, config: &Value) -> bool {
        let Ok(server) = serde_json::from_value::<crate::mcp::ServerConfig>(config.clone()) else { return true };
        let policy = crate::mcp::policy::Policy::current();
        let scope = crate::mcp::policy::Scope::Dynamic;
        policy.blocks(name, &server, scope, false) || !policy.allows(name, Some(&server), Some(scope))
    }

    fn managed_env_keys(&self) -> Vec<String> {
        crate::config::settings_sources()
            .into_iter()
            .find(|(name, _)| name == "policySettings")
            .and_then(|(_, value)| value.get("env").and_then(Value::as_object).map(|env| env.keys().cloned().collect()))
            .unwrap_or_default()
    }
}

struct SpecFile {
    path: PathBuf,
    json: String,
    relay: RelaySpec,
}

fn spec_responder(responder: &Responder, server: &LoadedServer) -> (Value, Option<AgentSpec>) {
    let expect = responder.expect.clone().map_or(Value::Null, Value::Object);
    let base_dir = responder.base_dir.to_string_lossy().into_owned();
    match responder.kind {
        ResponderKind::Fixed => (json!({"kind": "fixed", "body": responder.body, "isError": responder.is_error, "expect": expect, "baseDir": base_dir}), None),
        ResponderKind::Agent => {
            let replay_dir = load::replay_dir_for(responder, &server.dir_name);
            let pinned = server.recordings.get(&replay_dir).cloned().unwrap_or_default();
            let agent = AgentSpec {
                prompt: responder.body.clone(),
                abort_when: responder.abort_when.clone(),
                expect: responder.expect.clone(),
                base_dir: responder.base_dir.clone(),
                mock_hash: responder.source_hash.clone(),
                replay_dir,
                pinned,
            };
            (json!({"kind": "agent", "prompt": responder.body, "abortWhen": responder.abort_when, "expect": expect, "baseDir": base_dir}), Some(agent))
        }
    }
}

pub(crate) fn write_run_mocks(servers: &[MockServer], without: bool, out_dir: &Path, options: RunMockOptions<'_>) -> Result<Option<RunMocks>, MockError> {
    write_run_mocks_under(servers, without, out_dir, options, &SessionPolicy)
}

pub(crate) fn write_run_mocks_under(servers: &[MockServer], without: bool, out_dir: &Path, options: RunMockOptions<'_>, policy: &dyn McpPolicy) -> Result<Option<RunMocks>, MockError> {
    let arm = for_arm(servers, without);
    let exclusive = policy.exclusive();
    let served: Vec<MockServer> = if exclusive { arm.iter().filter(|server| !server.withheld).cloned().collect() } else { arm.clone() };
    if exclusive && !served.is_empty() {
        return Err(enterprise_exclusive_error(&served.iter().map(|server| server.loaded.dir_name.clone()).collect::<Vec<_>>()));
    }
    if exclusive && !arm.is_empty() {
        crate::skills::debug_log_at("DEBUG", &format!("eval mocks: managed-mcp.json has exclusive MCP control; {} withheld stand-in(s) not registered (plugin servers do not load in the child)", arm.len()));
    }
    if served.is_empty() {
        return Ok(None);
    }
    let agents = has_agent(&served);
    let budget = call_budget(options.max_turns);
    let agent_run = if agents {
        let Some(service) = options.service else { return Err(MockError::plain("writeRunMocks: agent responders need the agent service")) };
        Some(service.register_run(options.model.clone(), budget as usize))
    } else {
        None
    };
    let nonce = super::random_hex(6);
    let call_log_path = out_dir.join("mock-calls.jsonl");
    let Some((command, args)) = options.self_command.split_first() else { return Err(MockError::plain("buildRunMockFiles: empty selfCommand")) };
    let mut stdio_configs = Map::new();
    let mut specs: Vec<SpecFile> = Vec::new();
    for server in &served {
        let file_stem = if server.withheld { &server.loaded.dir_name } else { &server.segment };
        let path = out_dir.join("mocks").join(format!("{file_stem}.json"));
        let tools: Vec<Value> = server
            .loaded
            .tools
            .keys()
            .map(|tool| match server.loaded.listings.get(tool) {
                Some(listing) => json!({"name": listing.name, "description": listing.description, "inputSchema": listing.input_schema}),
                None => json!({"name": tool, "description": "", "inputSchema": {"type": "object", "additionalProperties": true}}),
            })
            .collect();
        let mut responders = Map::new();
        let mut relay_responders = IndexMap::new();
        for (tool, responder) in &server.loaded.tools {
            let (written, agent) = spec_responder(responder, &server.loaded);
            responders.insert(tool.clone(), written);
            relay_responders.insert(tool.clone(), agent);
        }
        let agent = agent_run.as_ref().map_or(Value::Null, |run| json!({"socketPath": run.relay().socket_path, "token": run.relay().token}));
        let spec = json!({
            "registeredName": server.registered_name,
            "server": server.loaded.dir_name,
            "nonce": nonce,
            "callLogPath": call_log_path.to_string_lossy(),
            "tools": tools,
            "responders": responders,
            "agent": agent,
        });
        let json = js::stringify(&spec);
        let mut entry = Map::new();
        entry.insert("type".into(), json!("stdio"));
        entry.insert("command".into(), json!(command));
        let mut argv: Vec<String> = args.to_vec();
        argv.extend([STAND_IN_FLAG.to_string(), path.to_string_lossy().into_owned(), js::sha256_hex(&json)]);
        entry.insert("args".into(), json!(argv));
        entry.insert("env".into(), json!({}));
        stdio_configs.insert(server.registered_name.clone(), Value::Object(entry));
        specs.push(SpecFile { path, json, relay: RelaySpec { registered_name: server.registered_name.clone(), server: server.loaded.dir_name.clone(), responders: relay_responders } });
    }
    let config_path = out_dir.join(MOCK_CONFIG_FILE);
    let config_json = js::stringify(&json!({"mcpServers": stdio_configs}));
    let written = (|| -> Result<(), MockError> {
        let blocked = |server: &MockServer| {
            let mut entry = stdio_configs.get(&server.registered_name).cloned().unwrap_or(Value::Null);
            if let Some(object) = entry.as_object_mut() {
                object.insert("scope".into(), json!("dynamic"));
            }
            policy.blocks(&server.registered_name, &entry)
        };
        let withheld: Vec<String> = served.iter().filter(|server| server.withheld && blocked(server)).map(|server| server.registered_name.clone()).collect();
        if !withheld.is_empty() {
            return Err(withhold_policy_error(&withheld));
        }
        let mocked: Vec<String> = served.iter().filter(|server| !server.withheld && blocked(server)).map(|server| server.registered_name.clone()).collect();
        if !mocked.is_empty() {
            return Err(policy_blocked_error(&mocked));
        }
        if let Some(run) = &agent_run {
            run.attach_specs(specs.iter().map(|spec| spec.relay.clone()).collect());
            let keys = policy.managed_env_keys();
            let pinned: Vec<&str> = MCP_KNOBS.iter().copied().filter(|knob| keys.iter().any(|key| key.to_uppercase() == *knob)).collect();
            if !pinned.is_empty() {
                return Err(managed_env_error(&pinned));
            }
        }
        let io = |error: std::io::Error| MockError::plain(error.to_string()).with_code(crate::plugin_eval::errno_code(&error));
        std::fs::create_dir_all(out_dir.join("mocks")).map_err(io)?;
        write_private(&config_path, &config_json).map_err(io)?;
        for spec in &specs {
            write_private(&spec.path, &spec.json).map_err(io)?;
        }
        Ok(())
    })();
    if let Err(error) = written {
        if let Some(run) = &agent_run {
            run.dispose();
        }
        return Err(error);
    }
    let run_servers = served
        .iter()
        .map(|server| RunServer {
            dir_name: server.loaded.dir_name.clone(),
            registered_name: server.registered_name.clone(),
            segment: server.segment.clone(),
            kind: server.kind,
            withheld: server.withheld,
            tools: server.loaded.tools.keys().cloned().collect(),
            tool_full_names: server.loaded.tools.keys().map(|tool| (tool.clone(), tool_full_name(&server.registered_name, tool))).collect(),
            responder_kinds: server.loaded.tools.iter().map(|(tool, responder)| (tool.clone(), responder.kind)).collect(),
            replay_pinned: server.loaded.replay_pinned(),
            expects: server.loaded.tools.iter().map(|(tool, responder)| (tool.clone(), responder.expect.clone())).collect(),
        })
        .collect();
    Ok(Some(RunMocks {
        config_path,
        call_log_path,
        nonce,
        mocked_tools: mocked_tool_names(&served),
        agent_run,
        agent_call_budget: if agents { budget } else { 0 },
        servers: run_servers,
    }))
}

fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    use crate::platform::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?;
    file.write_all(text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin_eval::mocks::load::tests::{put, scratch};
    use crate::plugin_eval::mocks::responder::tests::Scripted;
    use std::sync::Arc;

    fn plugin(root: &Path, name: &str, servers: &[&str]) -> PathBuf {
        let dir = root.join(name);
        put(&dir.join(".claude-plugin/plugin.json"), &format!("{{\"name\": \"{name}\"}}"));
        let entries: Map<String, Value> = servers.iter().map(|server| (server.to_string(), json!({"command": "real-server"}))).collect();
        put(&dir.join(".mcp.json"), &json!({"mcpServers": entries}).to_string());
        dir
    }

    struct Open;
    impl McpPolicy for Open {
        fn exclusive(&self) -> bool {
            false
        }
        fn blocks(&self, _: &str, _: &Value) -> bool {
            false
        }
        fn managed_env_keys(&self) -> Vec<String> {
            Vec::new()
        }
    }

    struct Strict(bool, Vec<String>);
    impl McpPolicy for Strict {
        fn exclusive(&self) -> bool {
            self.0
        }
        fn blocks(&self, _: &str, _: &Value) -> bool {
            true
        }
        fn managed_env_keys(&self) -> Vec<String> {
            self.1.clone()
        }
    }

    #[test]
    fn mocks_shadow_declared_servers_and_unmocked_ones_are_withheld() {
        let root = scratch("wiring");
        let plugin_dir = plugin(&root, "gh", &["github", "slack"]);
        let suite = root.join("evals");
        let case = suite.join("triage");
        put(&suite.join("mocks/github/list_issues.md"), "[]\n");
        put(&case.join("case.yaml"), "x");
        let mut ctx = PrepareCtx::new();
        let prepared = prepare_case(&case, &[plugin_dir.clone()], &suite, &[], &mut ctx, false).unwrap();
        assert_eq!(summary(&prepared.servers), "github(list_issues=fixed), plugin_gh_slack[not started: no mock]");
        assert_eq!(prepared.notes, ["mocks: \"plugin:gh:slack\" has no mock and is NOT started \u{2014} its tools are unavailable this run; add mocks/<server>/ to mock it, or pass --allow-real-servers to run the plugin's real server (as you, outside the sandbox)"]);
        assert_eq!(mocked_tool_names(&prepared.servers), ["mcp__plugin_gh_github__list_issues"]);
        assert_eq!(withheld_segments(&prepared.servers), ["plugin_gh_slack"]);
        assert!(with_only(&prepared.servers));
        assert_eq!(listing_warnings(&prepared.servers), ["github: no _tools.json entry for list_issues \u{2014} served with a permissive schema and no description; save the server's tools/list response as mocks/github/_tools.json so the model sees the real tool"]);
        let tolerant = prepare_case(&case, &[plugin_dir], &suite, &[], &mut ctx, true).unwrap();
        assert_eq!(summary(&tolerant.servers), "github(list_issues=fixed)");
        assert_eq!(tolerant.notes, ["mocks: \"plugin:gh:slack\" has no mock \u{2014} the plugin's REAL server process starts (--allow-real-servers), as you, outside the sandbox that confines shell tools"]);

        let out = root.join("run");
        std::fs::create_dir_all(&out).unwrap();
        let options = RunMockOptions { max_turns: 10, model: None, service: None, self_command: vec!["/bin/claude".into()] };
        let run = write_run_mocks_under(&prepared.servers, false, &out, options, &Open).unwrap().unwrap();
        assert_eq!(run.mocked_tools, ["mcp__plugin_gh_github__list_issues"]);
        assert_eq!(run.agent_call_budget, 0);
        let config: Value = serde_json::from_str(&std::fs::read_to_string(&run.config_path).unwrap()).unwrap();
        let entry = &config["mcpServers"]["plugin:gh:github"];
        assert_eq!(entry["command"], "/bin/claude");
        assert_eq!(entry["args"][0], STAND_IN_FLAG);
        let spec_path = entry["args"][1].as_str().unwrap();
        assert!(Path::new(spec_path).ends_with("mocks/plugin_gh_github.json"), "{spec_path}");
        let spec_text = std::fs::read_to_string(spec_path).unwrap();
        assert_eq!(entry["args"][2], js::sha256_hex(&spec_text));
        let spec: Value = serde_json::from_str(&spec_text).unwrap();
        assert_eq!(spec["responders"]["list_issues"], json!({"kind": "fixed", "body": "[]", "isError": false, "expect": null, "baseDir": suite.join("mocks").join("github").to_string_lossy()}));
        assert_eq!(spec["tools"][0]["inputSchema"], json!({"type": "object", "additionalProperties": true}));
        assert!(Path::new(config["mcpServers"]["plugin:gh:slack"]["args"][1].as_str().unwrap()).ends_with("mocks/plugin_gh_slack.json"));
        let options = RunMockOptions { max_turns: 10, model: None, service: None, self_command: vec!["/bin/claude".into()] };
        assert!(write_run_mocks_under(&prepared.servers, true, &out, options, &Open).unwrap().is_none());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn managed_policy_refusals_use_their_classes() {
        let root = scratch("wiring-policy");
        let plugin_dir = plugin(&root, "gh", &["github"]);
        let suite = root.join("evals");
        put(&suite.join("mocks/github/search.md"), "---\ntype: agent\n---\nYou are GitHub.\n");
        let case = suite.join("c");
        std::fs::create_dir_all(&case).unwrap();
        let prepared = prepare_case(&case, &[plugin_dir], &suite, &[], &mut PrepareCtx::new(), false).unwrap();
        let options = || RunMockOptions { max_turns: 3, model: None, service: None, self_command: vec!["/bin/claude".into()] };
        let exclusive = write_run_mocks_under(&prepared.servers, false, &root, options(), &Strict(true, Vec::new())).err().unwrap();
        assert_eq!(exclusive.kind, MockErrorKind::EnterpriseExclusive);
        assert!(exclusive.message.contains("cannot register the mock stand-in for mocks/github/ (nor the plugin's own servers)"));
        assert_eq!(write_run_mocks_under(&prepared.servers, false, &root, options(), &Open).err().unwrap().message, "writeRunMocks: agent responders need the agent service");
        let service = AgentService::start(Arc::new(Scripted::new(Vec::new()))).unwrap();
        let with_service = || RunMockOptions { max_turns: 3, model: Some("haiku".into()), service: Some(&service), self_command: vec!["/bin/claude".into()] };
        let blocked = write_run_mocks_under(&prepared.servers, false, &root, with_service(), &Strict(false, Vec::new())).err().unwrap();
        assert_eq!(blocked.kind, MockErrorKind::PolicyBlocked);
        assert_eq!(blocked.message, "mocks: the managed MCP server policy (allowedMcpServers / deniedMcpServers) blocks the mock stand-in \"plugin:gh:github\" \u{2014} the eval child would silently drop it. Allowlist the stand-in command for eval runs, or run with --mocks off.");
        let run = write_run_mocks_under(&prepared.servers, false, &root, with_service(), &Open).unwrap().unwrap();
        assert_eq!(run.agent_call_budget, 12);
        let spec: Value = serde_json::from_str(&std::fs::read_to_string(root.join("mocks/plugin_gh_github.json")).unwrap()).unwrap();
        assert_eq!(spec["agent"]["token"], run.agent_run.as_ref().unwrap().relay().token);
        assert!(spec["responders"]["search"].get("replay").is_none());
        assert!(has_agent(&prepared.servers));
        drop(run);
        service.close();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn match_errors_name_the_offending_directory() {
        let mut declared = IndexMap::new();
        declared.insert("plugin:a:db".to_string(), Declared { plugin_name: "a".into(), server_name: "db".into() });
        declared.insert("plugin:b:db".to_string(), Declared { plugin_name: "b".into(), server_name: "db".into() });
        let mut loaded = LoadedMocks::default();
        let mut server = LoadedServer::empty("db");
        server.tools.insert("q".into(), Arc::new(Responder {
            kind: ResponderKind::Fixed,
            body: "x".into(),
            is_error: false,
            abort_when: None,
            expect: None,
            base_dir: PathBuf::from("/m"),
            source_file: PathBuf::from("/m/db/q.md"),
            source_hash: "0".repeat(16),
        }));
        loaded.servers.insert("db".into(), server);
        let error = match_servers(loaded, &declared, false, &[]).err().unwrap();
        assert_eq!(error.message, "ambiguous mock server \"db\": declared by plugins a and b \u{2014} rename mocks/db/ to mocks/plugin_a_db/ or mocks/plugin_b_db/");
        let s = Path::new(if cfg!(windows) { "C:\\s" } else { "/s" });
        assert_eq!(layer_dirs(&s.join("evals/g/c"), &s.join("evals")), [s.join("evals"), s.join("evals/g"), s.join("evals/g/c")]);
        assert_eq!(layer_top(&s.join("q/evals/c"), s, &["q".into(), "evals".into()]), s.join("q/evals"));
    }
}
