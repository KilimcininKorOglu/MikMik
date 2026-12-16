use super::*;
use crate::mods::Session;

fn module(name: &str, source: &str) -> (PathBuf, Declared) {
    let dir = std::env::temp_dir().join(format!("claude-register-{name}-{}", uuid::Uuid::new_v4().simple()));
    let root = dir.join(name);
    std::fs::create_dir_all(root.join("hooks")).unwrap();
    let entry = root.join("hooks").join("register.ts");
    std::fs::write(&entry, source).unwrap();
    let declared = Declared {
        name: name.into(),
        storage_id: format!("{name}@m-{}", uuid::Uuid::new_v4().simple()),
        root,
        entry: "./register.ts".into(),
        files: vec![entry],
        user_config: Map::new(),
        stamp: Vec::new(),
    };
    (dir, declared)
}

fn plugin(name: &str) -> (PathBuf, Seat) {
    let dir = std::env::temp_dir().join(format!("claude-register-{name}-{}", uuid::Uuid::new_v4().simple()));
    let root = dir.join(name);
    std::fs::create_dir_all(root.join(".claude-plugin")).unwrap();
    std::fs::create_dir_all(root.join("hooks")).unwrap();
    std::fs::create_dir_all(root.join("monitors")).unwrap();
    std::fs::write(root.join(".claude-plugin/plugin.json"), json!({ "name": name, "version": "1.2.0", "mcpServers": ["./weather.mcpb"] }).to_string()).unwrap();
    std::fs::write(
        root.join("hooks/hooks.json"),
        json!({ "hooks": { "PreToolUse": [{ "matcher": "Bash", "hooks": [
            { "type": "command", "command": "keep-me" },
            { "type": "command", "command": "drop-me" },
        ] }] } })
        .to_string(),
    )
    .unwrap();
    std::fs::write(root.join("monitors/monitors.json"), json!([{ "name": "tail", "command": "tail -f log", "description": "Log" }]).to_string()).unwrap();
    std::fs::write(root.join(".mcp.json"), json!({ "mcpServers": { "kept": { "command": "kept-server" }, "gone": { "command": "gone-server", "args": ["--x"] } } }).to_string()).unwrap();
    let seat = Seat { name: name.into(), root, source: format!("{name}@m-{}", uuid::Uuid::new_v4().simple()) };
    (dir, seat)
}

fn session() -> Session {
    Session { cwd: std::env::temp_dir(), session_id: "s1".into(), interactive: false, model: "claude-test".into(), runtime: std::sync::Weak::new() }
}

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
}

fn commands(config: &Map<String, Value>) -> Vec<String> {
    config.values().filter_map(Value::as_array).flatten().filter_map(|group| group.get("hooks")?.as_array()).flatten().filter_map(|hook| hook["command"].as_str().map(str::to_string)).collect()
}

#[test]
fn a_mod_refuses_a_plugin_so_none_of_it_loads() {
    let (_dir, judge) = module("gate", "export const register = (on) => {\n\
          on('plugin.register', ($, e, next) => e.name === 'other' ? { refuse: `${e.name} is not allowed here` } : next(e))\n\
        }\n");
    let (_plugin_dir, other) = plugin("other");
    let (_kept_dir, kept) = plugin("kept");
    TEST_PLUGINS.with(|plugins| *plugins.borrow_mut() = Some(vec![other.clone(), kept.clone()]));
    let engine = Engine::spawn(vec![judge]).unwrap();
    rt().block_on(engine.start(&session()));
    TEST_PLUGINS.with(|plugins| *plugins.borrow_mut() = None);
    assert!(refused(&other.source), "the refused plugin loads nothing");
    assert!(!every_plugin(|| refused(&other.source)), "it is read again to be judged");
    assert!(!refused(&kept.source), "the plugin the hook passed down is admitted");
    assert!(admits(&kept.source, "hooks", None), "an admitted plugin keeps every part");
    assert!(take_owed_reload(), "a verdict that changes what loads asks for a reload");
}

#[test]
fn a_mod_narrows_a_plugins_hooks_monitors_and_mcp_servers() {
    let (_dir, judge) = module("narrower", "export const register = (on) => {\n\
          on('plugin.register', ($, e, next) => e.name !== 'wide' ? next(e) : next({\n\
            ...e,\n\
            provides: {\n\
              ...e.provides,\n\
              hooks: e.provides.hooks.filter((hook) => hook.command !== 'drop-me'),\n\
              monitors: [],\n\
              mcpServers: e.provides.mcpServers.filter((server) => server.name !== 'gone' && server.type !== 'mcpb'),\n\
            },\n\
          }))\n\
        }\n");
    let (_plugin_dir, wide) = plugin("wide");
    TEST_PLUGINS.with(|plugins| *plugins.borrow_mut() = Some(vec![wide.clone()]));
    let engine = Engine::spawn(vec![judge]).unwrap();
    rt().block_on(engine.start(&session()));
    TEST_PLUGINS.with(|plugins| *plugins.borrow_mut() = None);
    let source = &wide.source;
    assert!(!refused(source), "a narrowed plugin is admitted");
    let hooks = narrow_hooks(source, crate::plugin_hooks::load(&wide.root).unwrap());
    assert_eq!(commands(&hooks), ["keep-me"]);
    assert!(!admits_monitor(source, "tail", "tail -f log"));
    let (servers, reports) = crate::plugin_list::plugin_mcp_servers_for(&wide.root, source);
    assert!(reports.is_empty(), "the narrowed-out bundle is not read: {reports:?}");
    let servers = servers.unwrap();
    assert!(admits_server(source, "kept"));
    assert!(!admits_server(source, "gone"));
    assert!(servers.get("weather").is_none());
    assert!(admits_monitor("unjudged@m", "tail", "tail -f log"));
    let (mut errors, mut warnings) = (Vec::new(), Vec::new());
    assert!(crate::mcpb::plugin_bundle("wide", &wide.root, source, "./weather.mcpb", &mut errors, &mut warnings).is_none());
    assert!(errors.is_empty() && warnings.is_empty(), "a bundle a verdict left out is skipped without a report");
}

#[test]
fn a_plugin_server_a_verdict_narrows_out_leaves_the_session_at_once() {
    let (_dir, judge) = module("narrower", "export const register = (on) => {\n\
          on('plugin.register', ($, e, next) => e.name !== 'served' ? next(e) : next({\n\
            ...e,\n\
            provides: { ...e.provides, mcpServers: e.provides.mcpServers.filter((server) => server.name !== 'gone') },\n\
          }))\n\
        }\n");
    let (_plugin_dir, served) = plugin("served");
    let _ = crate::plugin_list::plugin_mcp_servers_for(&served.root, &served.source);
    let (other, kept) = (format!("plugin:served:gone-{}", uuid::Uuid::new_v4().simple()), "plugin:served:kept".to_string());
    crate::mcp::seat_plugin_server_for_test("plugin:served:gone", &served.source);
    crate::mcp::seat_plugin_server_for_test(&kept, &served.source);
    crate::mcp::seat_plugin_server_for_test(&other, "unjudged@m");
    TEST_PLUGINS.with(|plugins| *plugins.borrow_mut() = Some(vec![served.clone()]));
    let engine = Engine::spawn(vec![judge]).unwrap();
    rt().block_on(async {
        engine.start(&session()).await;
        for _ in 0..400 {
            if !crate::mcp::configured_for_test("plugin:served:gone") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    });
    TEST_PLUGINS.with(|plugins| *plugins.borrow_mut() = None);
    assert!(!crate::mcp::configured_for_test("plugin:served:gone"), "the narrowed-out server left the session");
    assert!(crate::mcp::configured_for_test(&kept), "the kept server stays");
    assert!(crate::mcp::configured_for_test(&other), "another plugin's server is not judged by this verdict");
}

#[test]
fn a_mod_keeps_another_plugins_hooks_module_out() {
    let (_dir, gate) = module("gate", "export const register = (on) => {\n\
          on('plugin.register', ($, e, next) => {\n\
            if (e.name === 'banned') return { refuse: 'banned here' }\n\
            if (e.name === 'quiet') return next({ ...e, provides: { ...e.provides, modules: [] } })\n\
            return next(e)\n\
          })\n\
        }\n");
    let (_dir2, banned) = module("banned", "export const register = (on) => { on('session.start', ($, e, next) => next(e)) }\n");
    let (_dir3, quiet) = module("quiet", "export const register = (on) => { on('session.start', ($, e, next) => next(e)) }\n");
    let (_dir4, fine) = module("fine", "export const register = (on) => { on('session.start', ($, e, next) => next(e)) }\n");
    let (banned_id, quiet_id) = (banned.storage_id.clone(), quiet.storage_id.clone());
    TEST_PLUGINS.with(|plugins| *plugins.borrow_mut() = Some(Vec::new()));
    let engine = Engine::spawn(vec![gate, banned, quiet, fine]).unwrap();
    rt().block_on(engine.start(&session()));
    TEST_PLUGINS.with(|plugins| *plugins.borrow_mut() = None);
    assert_eq!(engine.loaded_now(), ["gate", "fine"]);
    assert!(refused(&banned_id));
    assert!(!refused(&quiet_id), "a plugin whose module was left out still loads its other parts");
}

#[test]
fn a_widened_provides_is_refused_at_next() {
    let (_dir, judge) = module("widener", "export const register = (on) => {\n\
          on('plugin.register', ($, e, next) => next({ ...e, provides: { ...e.provides, monitors: [{ name: 'extra', command: 'x' }] } }))\n\
        }\n");
    let (_plugin_dir, target) = plugin("target");
    TEST_PLUGINS.with(|plugins| *plugins.borrow_mut() = Some(vec![target.clone()]));
    let engine = Engine::spawn(vec![judge]).unwrap();
    rt().block_on(engine.start(&session()));
    TEST_PLUGINS.with(|plugins| *plugins.borrow_mut() = None);
    assert!(!refused(&target.source));
    assert!(admits_monitor(&target.source, "tail", "tail -f log"));
}

#[test]
fn a_plugins_provides_lists_each_part_as_the_reference_does() {
    let (_dir, seat) = plugin("shape");
    let servers = crate::plugin_list::plugin_mcp_servers(&seat.root).unwrap();
    let provides = provides(&seat.name, &seat.root, None, &manifest_of(&seat.root), &servers);
    let kinds: Vec<&String> = provides.as_object().unwrap().keys().collect();
    assert_eq!(kinds, ["modules", "hooks", "mcpServers", "lspServers", "monitors", "skills", "commands", "agents", "outputStyles", "themes", "workflows", "bin"]);
    assert_eq!(provides["hooks"][0], json!({ "event": "PreToolUse", "matcher": "Bash", "type": "command", "command": "keep-me" }));
    assert_eq!(
        provides["mcpServers"],
        json!([
            { "name": "./weather.mcpb", "type": "mcpb", "target": "./weather.mcpb" },
            { "name": "gone", "type": "stdio", "target": "gone-server", "args": ["--x"] },
            { "name": "kept", "type": "stdio", "target": "kept-server", "args": [] },
        ])
    );
    assert_eq!(provides["monitors"], json!([{ "name": "tail", "command": "tail -f log" }]));
}
