use super::{install_jsx, Loader, JSX_RUNTIME};
use crate::mods::{self, Declared, Engine, Step};
use boa_engine::{builtins::promise::PromiseState, js_string, object::builtins::JsFunction, Context, JsString, JsValue, Module, Source};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::{collections::HashMap, rc::Rc, sync::{Arc, Weak, mpsc}, time::{Duration, Instant}};

#[derive(Default)]
pub(crate) struct Clients(Mutex<Registry>);

#[derive(Default)]
struct Registry {
    next: u64,
    instances: HashMap<u64, Mount>,
    tx: Option<mpsc::Sender<Command>>,
    window: Option<(bool, bool)>,
}

#[derive(Clone, Default, PartialEq)]
pub(crate) struct Snapshot {
    pub tree: Arc<Value>,
    pub pointer: bool,
    pub key: bool,
}

struct Mount {
    site: String,
    plugin: String,
    key: String,
    module: String,
    props: Value,
    size: (usize, usize),
    drawn: Snapshot,
}

enum Command {
    Mount(u64, Declared, String, Value),
    Send(u64, &'static str, Value),
    Drop(u64),
}

impl Registry {
    fn remove(&mut self, matches: impl Fn(u64, &Mount) -> bool) {
        self.instances.retain(|id, mount| {
            if !matches(*id, mount) { return true; }
            if let Some(tx) = &self.tx { let _ = tx.send(Command::Drop(*id)); }
            false
        });
    }

    fn attach(&mut self, engine: &Arc<Engine>, site: &str, node: &mut Value, live: &mut Vec<u64>) {
        if node["type"] != "Client" {
            if let Some(children) = node.get_mut("children").and_then(Value::as_array_mut) {
                for child in children { self.attach(engine, site, child, live); }
            }
            return;
        }
        if let Some(obj) = node.as_object_mut() { obj.remove("instance"); }
        let props = &node["props"];
        let (Some(plugin), Some(key), Some(module)) = (node["client"]["plugin"].as_str(), props["key"].as_str(), props["module"].as_str()) else { return };
        let data = &props["props"];
        let id = if let Some((&id, mount)) = self.instances.iter_mut().find(|(_, m)| m.site == site && m.plugin == plugin && m.key == key && m.module == module) {
            if &mount.props != data {
                mount.props = data.clone();
                if let Some(tx) = &self.tx { let _ = tx.send(Command::Send(id, "props", data.clone())); }
            }
            id
        } else {
            let Some(declared) = engine.loaded.lock().unwrap_or_else(|e| e.into_inner()).first(plugin).cloned() else { return };
            if self.tx.is_none() {
                let (tx, rx) = mpsc::channel();
                let weak = Arc::downgrade(engine);
                if let Err(error) = std::thread::Builder::new().name("mod-surfaces".into()).stack_size(64 << 20).spawn(move || run(weak, rx)) {
                    crate::skills::debug_log_at("ERROR", &error.to_string());
                    return;
                }
                self.tx = Some(tx);
            }
            self.next += 1;
            let id = self.next;
            self.instances.insert(id, Mount {
                site: site.into(), plugin: plugin.into(), key: key.into(), module: module.into(), props: data.clone(),
                size: (0, 0), drawn: Snapshot::default(),
            });
            let tx = self.tx.as_ref().unwrap();
            let _ = tx.send(Command::Mount(id, declared, module.into(), data.clone()));
            if let Some(window) = self.window.filter(|w| *w != (true, false)) {
                let _ = tx.send(Command::Send(id, "window", json!(window)));
            }
            id
        };
        node["instance"] = json!(id);
        live.push(id);
    }
}

impl Clients {
    pub(crate) fn reconcile(&self, engine: &Arc<Engine>, site: &str, tree: Option<&mut Value>) {
        let mut registry = self.0.lock();
        let mut live = Vec::new();
        if let Some(tree) = tree { registry.attach(engine, site, tree, &mut live); }
        registry.remove(|id, mount| mount.site == site && !live.contains(&id));
    }

    pub(crate) fn remove_site(&self, site: &str) { self.0.lock().remove(|_, m| m.site == site); }
    pub(crate) fn forget(&self, plugin: &str) { self.0.lock().remove(|_, m| m.plugin == plugin); }
}

pub(crate) fn window(focused: bool, reduced: bool) {
    let Some(engine) = mods::current() else { return };
    let mut registry = engine.clients.0.lock();
    if registry.window.replace((focused, reduced)) == Some((focused, reduced)) { return; }
    if let Some(tx) = &registry.tx {
        for id in registry.instances.keys() {
            let _ = tx.send(Command::Send(*id, "window", json!([focused, reduced])));
        }
    }
}

pub(crate) fn snapshot(id: u64) -> Option<Snapshot> {
    let engine = mods::current()?;
    let registry = engine.clients.0.lock();
    Some(registry.instances.get(&id)?.drawn.clone())
}

pub(crate) fn resize(id: u64, columns: usize, rows: usize) {
    let Some(engine) = mods::current() else { return };
    let mut registry = engine.clients.0.lock();
    let Some(mount) = registry.instances.get_mut(&id) else { return };
    if mount.size != (columns, rows) {
        mount.size = (columns, rows);
        if let Some(tx) = &registry.tx { let _ = tx.send(Command::Send(id, "size", json!([columns, rows]))); }
    }
}

pub(crate) fn send(id: u64, kind: &'static str, value: Value) {
    let Some(engine) = mods::current() else { return };
    let registry = engine.clients.0.lock();
    if let Some(tx) = &registry.tx { let _ = tx.send(Command::Send(id, kind, value)); }
}

// A surface has its own loader and globals. No hooks host operations, even
// for modules imported by both halves of a plugin.
struct Surface {
    context: Context,
    call: JsFunction,
    module: String,
    due: Option<Instant>,
}

impl Surface {
    fn load(plugin: &Declared, module: &str) -> Result<Self, String> {
        if !(module.starts_with("./") || module.starts_with("../")) || !crate::hooks_module_scan::CODE_EXTENSIONS.iter().any(|ext| module.ends_with(ext)) {
            return Err(format!("Client module \"{module}\" is not relative or not named like code"));
        }
        let mut entry = None;
        for path in &plugin.files {
            let source = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
            let compiled = crate::hooks_module_depth::compiled(&plugin.name, path, &source)?;
            if mods::scan::names_client(&compiled, module) {
                let file = crate::hooks_module_scan::lexical(&path.parent().unwrap().join(module));
                entry = Some(file.strip_prefix(&plugin.root).map_err(|_| format!("Client module \"{module}\" leaves the plugin's folder"))?.to_string_lossy().replace('\\', "/"));
                break;
            }
        }
        let module = entry.ok_or_else(|| format!("{}: Client {module}: the plugin loaded no surface module at that path", plugin.name))?;
        let files = crate::hooks_module_scan::scan(&plugin.name, &plugin.root, &format!("../{module}"))?.files;
        let loader = Rc::new(Loader::default());
        let fail = |error: boa_engine::JsError| error.to_string();
        let mut context = Context::builder().module_loader(loader.clone()).build().map_err(fail)?;
        context.runtime_limits_mut().set_recursion_limit(512);
        context.runtime_limits_mut().set_loop_iteration_limit(1_000_000);
        let runtime = context.eval(Source::from_bytes(JSX_RUNTIME)).map_err(fail)?;
        let table = runtime.as_object().ok_or("the JSX runtime made no table")?;
        let h = table.get(js_string!("h"), &mut context).map_err(fail)?;
        let fragment = table.get(js_string!("Fragment"), &mut context).map_err(fail)?;
        install_jsx(&mut context, &h, &fragment).map_err(fail)?;
        let factory = context.eval(Source::from_bytes(include_str!("client.js"))).map_err(fail)?;
        let package = Module::parse(Source::from_bytes(mods::transform::CLAUDE_CODE_MODULE), None, &mut context).map_err(fail)?;
        loader.packages.borrow_mut().push((plugin.root.clone(), package));
        for path in &files {
            let source = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
            let compiled = crate::hooks_module_depth::compiled(&plugin.name, path, &source)?;
            let parsed = Module::parse(Source::from_bytes(compiled.as_bytes()).with_path(path), None, &mut context).map_err(fail)?;
            loader.files.borrow_mut().insert(path.clone(), parsed);
        }
        let entry = loader.files.borrow()[&files[0]].clone();
        let ready = entry.load_link_evaluate(&mut context);
        context.run_jobs().map_err(fail)?;
        match ready.state() {
            PromiseState::Fulfilled(_) => {}
            PromiseState::Rejected(error) => return Err(error.display().to_string()),
            PromiseState::Pending => return Err("the surface module did not load: its top level did not settle".into()),
        }
        let render = entry.namespace(&mut context).get(js_string!("default"), &mut context).map_err(fail)?;
        if !render.is_callable() { return Err("the surface module export is not a function".into()); }
        let call = factory.as_callable().unwrap().call(&JsValue::undefined(), &[render], &mut context).map_err(fail)?;
        let call = JsFunction::from_object(call.as_object().unwrap()).unwrap();
        Ok(Self { context, call, module, due: None })
    }

    fn act(&mut self, kind: &str, data: Value) -> Result<Value, String> {
        let fail = |error: boa_engine::JsError| error.to_string();
        let value = JsValue::from_json(&data, &mut self.context).map_err(fail)?;
        let output = self.call.call(&JsValue::undefined(), &[JsString::from(kind).into(), value], &mut self.context).map_err(fail)?;
        self.context.run_jobs().map_err(fail)?;
        let text = output.as_string().ok_or("the module returned no tree")?.to_std_string_lossy();
        let output: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        if let Some(tree) = output.get("tree") { check_tree(tree, 0)?; }
        self.due = output["wait"].as_f64().map(|ms| Instant::now() + Duration::from_millis(ms.clamp(1.0, 2_147_483_647.0) as u64));
        Ok(output)
    }
}

fn check_tree(node: &Value, depth: usize) -> Result<(), String> {
    if node.is_string() { return Ok(()); }
    if depth > 48 || !matches!(node["type"].as_str(), Some("Box" | "Text" | "Button" | "Input" | "Select" | "Link" | "Code" | "Markdown")) {
        return Err("invalid surface tree".into());
    }
    for child in node["children"].as_array().into_iter().flatten() { check_tree(child, depth + 1)?; }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_state_survives_props_and_size_but_not_remount() {
        let (dir, engine, _) = mods::prompt_box::started("surface", r#"
            export const register = on => on('ui.render', {component:'BesidePrompt'}, ($, e) => {
                const {Client} = $.ui.resolve(e)
                return Client({module:'./board.tsx', key:'board'})
            })
        "#);
        std::fs::write(dir.join("surface/hooks/board.tsx"), r#"
            export default function draw(props, surface) {
                const {Text} = surface.elements
                surface.onPointer(e => {
                    if (e.type === 'up') {
                        surface.setState((surface.state ?? 0) + 1)
                        surface.post({x:e.x, y:e.y})
                    }
                })
                return <Text>{`${props.name}:${surface.state ?? 0}/${surface.columns}`}</Text>
            }
        "#).unwrap();
        let plugin = engine.loaded.lock().unwrap().first("surface").unwrap().clone();
        let mut board = Surface::load(&plugin, "./board.tsx").unwrap();
        assert_eq!(board.act("props", json!({"name":"A"})).unwrap()["tree"]["children"], json!(["A:0/0"]));
        let up = board.act("pointer", json!({"type":"up","x":3,"y":1})).unwrap();
        assert_eq!(up["posts"], json!([{"x":3,"y":1}]));
        assert_eq!(board.act("size", json!([20, 2])).unwrap()["tree"]["children"], json!(["A:1/20"]));
        assert_eq!(board.act("props", json!({"name":"B"})).unwrap()["tree"]["children"], json!(["B:1/20"]));
        let mut next = Surface::load(&plugin, "./board.tsx").unwrap();
        assert_eq!(next.act("props", json!({"name":"B"})).unwrap()["tree"]["children"], json!(["B:0/0"]));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn only_literal_client_paths_can_mount() {
        assert!(mods::scan::names_client("h(Client, {module:'./a.tsx'})", "./a.tsx"));
        assert!(!mods::scan::names_client("Client({module:path})", "./a.tsx"));
        assert!(!mods::scan::names_client("Client({module:'./a.tsx', ...props})", "./a.tsx"));
        assert!(!mods::scan::names_client("Text({module:'./a.tsx'})", "./a.tsx"));
    }
}

fn run(engine: Weak<Engine>, rx: mpsc::Receiver<Command>) {
    let mut mounted = HashMap::<u64, Surface>::new();
    loop {
        let next = mounted.iter().filter_map(|(&id, s)| Some((s.due?, id))).min();
        let command = if let Some((at, id)) = next {
            match rx.recv_timeout(at.saturating_duration_since(Instant::now())) {
                Ok(cmd) => cmd,
                Err(mpsc::RecvTimeoutError::Timeout) => Command::Send(id, "tick", Value::Null),
                Err(_) => break,
            }
        } else if let Ok(cmd) = rx.recv() { cmd } else { break };
        let (id, result) = match command {
            Command::Mount(id, plugin, module, props) => (id, Surface::load(&plugin, &module).and_then(|mut surface| {
                let result = surface.act("props", props)?;
                mounted.insert(id, surface);
                Ok(result)
            })),
            Command::Send(id, kind, value) => {
                let Some(surface) = mounted.get_mut(&id) else { continue };
                (id, surface.act(kind, value))
            }
            Command::Drop(id) => { mounted.remove(&id); continue; }
        };
        let Some(engine) = engine.upgrade() else { break };
        let mut registry = engine.clients.0.lock();
        let Some(mount) = registry.instances.get_mut(&id) else { continue };
        let mut out = match result {
            Ok(out) => out,
            Err(error) => {
                mounted.remove(&id);
                crate::skills::debug_log_at("ERROR", &error);
                json!({"tree":{"type":"Text","props":{"dimColor":true,"wrap":"truncate-end"},"children":[error]}})
            }
        };
        if let Some(tree) = out.get("tree") {
            let drawn = Snapshot { tree: Arc::new(mods::ui::clip_text(tree).0), pointer: out["pointer"] == true, key: out["key"] == true };
            if mount.drawn != drawn {
                mount.drawn = drawn;
                mods::ui::changed();
            }
        }
        if let Some(posts) = out.get_mut("posts").and_then(Value::as_array_mut).filter(|posts| !posts.is_empty()) {
            let Some((component, request)) = mount.site.split_once('\0') else { continue };
            let Some(io) = mods::IO_RUNTIME.as_ref() else { continue };
            for data in posts.drain(..) {
                let message = json!({"surface":"terminal","component":component,"requestId":request,"element":mount.key,"module":mounted[&id].module,"data":data});
                let engine = engine.clone();
                let plugin = mount.plugin.clone();
                io.spawn(async move {
                    let Some(mut chain) = engine.dispatch_full("ui.message", message, Some(json!("client")), Some(vec![plugin])).await else { return };
                    loop {
                        match chain.step().await {
                            Step::Core { call, .. } => chain.reply(call, Ok(json!({}))),
                            Step::Done(result) => {
                                if let Some(props) = result.ok().and_then(|mut answer| answer.get_mut("props").map(Value::take)) {
                                    if let Some(tx) = &engine.clients.0.lock().tx { let _ = tx.send(Command::Send(id, "props", props)); }
                                }
                                break;
                            }
                        }
                    }
                });
            }
        }
    }
}
