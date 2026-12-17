use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

pub(crate) const EVENTS: [&str; 35] = [
    "PreToolUse", "PostToolUse", "PostToolUseFailure", "PostToolBatch", "Notification", "UserPromptSubmit", "UserPromptExpansion",
    "SessionStart", "SessionEnd", "Stop", "StopFailure", "Interrupt", "SubagentStart", "SubagentStop", "PreCompact", "PostCompact",
    "PreModelSwitch", "PostModelSwitch", "PermissionRequest", "PermissionDenied", "Setup", "TeammateIdle", "TaskCreated",
    "TaskCompleted", "Elicitation", "ElicitationResult", "ConfigChange", "WorktreeCreate", "WorktreeRemove", "InstructionsLoaded",
    "CwdChanged", "FileChanged", "DirectoryAdded", "MessageDisplay", "PreSkillShellCommand",
];

const GUARDS: [&str; 2] = ["PreToolUse", "PermissionRequest"];

const HOOK_TYPES: [&str; 5] = ["command", "prompt", "mcp_tool", "http", "agent"];

pub(crate) fn plugins_dir() -> PathBuf {
    crate::runtime_env::var_os("CLAUDE_CODE_PLUGIN_CACHE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::config::config_dir().join("plugins"))
}

pub fn data_dir(id: &str) -> PathBuf {
    let name: String = id
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' { ch } else { '-' })
        .collect();
    plugins_dir().join("data").join(name)
}

#[derive(Debug)]
pub struct Unloadable;

pub fn load(root: &Path) -> Result<Map<String, Value>, Unloadable> {
    let manifest = std::fs::read_to_string(root.join(".claude-plugin").join("plugin.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok());
    let plugin = manifest.as_ref()
        .and_then(|manifest| manifest.get("name"))
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .or_else(|| root.file_name().and_then(|name| name.to_str()).map(str::to_string))
        .unwrap_or_else(|| "plugin".to_string());
    let declared: Vec<Value> = match manifest.as_ref().and_then(|manifest| manifest.get("hooks")) {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(entries)) => entries.clone(),
        Some(entry) => vec![entry.clone()],
    };
    // The manifest schema: each entry is a `./…json` path or an object.
    let valid = |entry: &Value| match entry {
        Value::String(path) => path.starts_with("./") && path.ends_with(".json"),
        Value::Object(_) => true,
        _ => false,
    };
    if !declared.iter().all(valid) {
        return Err(Unloadable);
    }

    let mut merged: Option<Map<String, Value>> = None;
    let mut standard: HashSet<PathBuf> = HashSet::new();
    let mut loaded: HashSet<PathBuf> = HashSet::new();
    let standard_path = root.join("hooks").join("hooks.json");
    if standard_path.exists() {
        scan_named_module(&plugin, root, &standard_path);
        if let Some(hooks) = load_file(&standard_path)? {
            let real = crate::platform::canonicalize(&standard_path).unwrap_or_else(|_| standard_path.clone());
            if !hooks.is_empty() {
                merged = Some(hooks);
            }
            loaded.insert(real.clone());
            standard.insert(real);
            standard.insert(standard_path.clone());
        }
    }
    for entry in declared {
        match entry {
            Value::String(relative) => {
                let Some((full, real)) = contained(root, &relative) else {
                    continue;
                };
                if !full.exists() {
                    continue;
                }
                let key = real.unwrap_or_else(|| full.clone());
                if standard.contains(&key) || loaded.contains(&key) {
                    continue;
                }
                scan_named_module(&plugin, root, &full);
                if let Some(hooks) = load_file(&full)? {
                    if !hooks.is_empty() {
                        merge(&mut merged, hooks);
                    }
                    loaded.insert(key);
                }
            }
            Value::Object(inline) => {
                if let Some(hooks) = inline_hooks(Value::Object(inline))? {
                    merge(&mut merged, hooks);
                }
            }
            _ => {}
        }
    }
    Ok(merged.unwrap_or_default())
}

#[derive(Default)]
struct InstallRoot {
    children: HashMap<std::ffi::OsString, usize>,
    owner: Option<(usize, usize)>,
}

struct InstallRoots {
    registry: Arc<Value>,
    ids: Vec<String>,
    nodes: Vec<InstallRoot>,
}

impl InstallRoots {
    fn index(registry: Arc<Value>) -> Option<Self> {
        let mut nodes = vec![InstallRoot::default()];
        let plugins = registry.get("plugins")?.as_object()?;
        for (id, records) in plugins.values().enumerate() {
            for record in records.as_array()? {
                let path = Path::new(record.get("installPath")?.as_str()?);
                let mut node = 0;
                for component in path {
                    node = match nodes[node].children.get(component) {
                        Some(&next) => next,
                        None => {
                            let next = nodes.len();
                            nodes[node].children.insert(component.to_owned(), next);
                            nodes.push(InstallRoot::default());
                            next
                        }
                    };
                }
                let length = path.as_os_str().len();
                if nodes[node].owner.is_none_or(|(known, _)| length > known) {
                    nodes[node].owner = Some((length, id));
                }
            }
        }
        let ids = plugins.keys().cloned().collect();
        Some(Self { registry, ids, nodes })
    }

    fn owner(&self, root: &Path) -> Option<String> {
        let mut node = &self.nodes[0];
        let mut best = node.owner;
        for component in root {
            let Some(&next) = node.children.get(component) else { break };
            node = &self.nodes[next];
            if let Some((length, id)) = node.owner {
                if best.is_none_or(|(known, first)| length > known || (length == known && id < first)) {
                    best = Some((length, id));
                }
            }
        }
        Some(self.ids[best?.1].clone())
    }
}

fn installed_id_for(root: &Path) -> Option<String> {
    static INDEX: Mutex<Option<InstallRoots>> = Mutex::new(None);
    let registry = crate::skills::installed_registry()?;
    let mut index = INDEX.lock().unwrap_or_else(|error| error.into_inner());
    if index.as_ref().is_none_or(|old| !Arc::ptr_eq(&old.registry, &registry)) {
        *index = InstallRoots::index(registry);
    }
    index.as_ref()?.owner(root)
}

fn scan_named_module(plugin: &str, root: &Path, hooks_file: &Path) {
    let Some(module) = std::fs::read_to_string(hooks_file).ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| value.get("modules").and_then(Value::as_array).and_then(|modules| modules.first()).and_then(Value::as_str).map(str::to_string))
    else {
        return;
    };
    match crate::hooks_module_scan::scan(plugin, root, &module) {
        Ok(scanned) => {
            let id = installed_id_for(root);
            // The manifest's `userConfig`: its values become `register`'s
            // `options` when the session loads the module.
            let user_config = std::fs::read_to_string(root.join(".claude-plugin").join("plugin.json")).ok()
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                .and_then(|manifest| manifest.get("userConfig").and_then(Value::as_object).cloned())
                .unwrap_or_default();
            crate::mods::declare(plugin, id, root, &module, scanned.files, user_config);
        }
        Err(refusal) => {
            let id = installed_id_for(root).unwrap_or_else(|| plugin.to_string());
            let prefix = format!("{plugin}: ");
            let detail = refusal.strip_prefix(prefix.as_str()).unwrap_or(&refusal);
            crate::skills::debug_log_at("ERROR", &format!("hooks module {id} failed to load: {refusal}"));
            crate::skills::debug_log_at("ERROR", &format!("{plugin}: hooks module did not load: {detail}"));
        }
    }
}

fn merge(into: &mut Option<Map<String, Value>>, other: Map<String, Value>) {
    let Some(base) = into else {
        *into = Some(other);
        return;
    };
    for (event, groups) in other {
        match base.get_mut(&event).and_then(Value::as_array_mut) {
            Some(list) => {
                if let Value::Array(groups) = groups {
                    list.extend(groups);
                }
            }
            None => {
                base.insert(event, groups);
            }
        }
    }
}

pub(crate) fn contained(root: &Path, relative: &str) -> Option<(PathBuf, Option<PathBuf>)> {
    let mut full = PathBuf::new();
    for component in root.join(relative).components() {
        match component {
            Component::ParentDir => {
                full.pop();
            }
            Component::CurDir => {}
            other => full.push(other),
        }
    }
    if !full.starts_with(root) {
        return None;
    }
    let real = crate::platform::canonicalize(&full).ok();
    if let (Some(real), Ok(real_root)) = (&real, crate::platform::canonicalize(root)) {
        if !real.starts_with(&real_root) {
            return None;
        }
    }
    Some((full, real))
}

fn load_file(path: &Path) -> Result<Option<Map<String, Value>>, Unloadable> {
    let Some(mut value) = std::fs::read_to_string(path).ok().and_then(|text| serde_json::from_str::<Value>(&text).ok()) else {
        return Ok(None);
    };
    if top_level_guards(&value) || is_single_matcher(&value) {
        return Err(Unloadable);
    }
    if let Some(hooks) = value.get_mut("hooks") {
        if !hooks.is_null() && !hooks.is_object() {
            return Err(Unloadable);
        }
        if !strip_hooks(hooks) {
            return Err(Unloadable);
        }
    }
    let hooks = value.get("hooks").and_then(Value::as_object).cloned();
    let modules = value.get("modules").and_then(Value::as_array).is_some_and(|modules| !modules.is_empty());
    if hooks.is_none() && !modules {
        if names_guards(value.get("hooks").unwrap_or(&Value::Null)) || names_guards(&value) {
            return Err(Unloadable);
        }
        return Ok(None);
    }
    Ok(Some(hooks.unwrap_or_default()))
}

pub(crate) fn inline_hooks(value: Value) -> Result<Option<Map<String, Value>>, Unloadable> {
    let Value::Object(events) = value else {
        return Ok(None);
    };
    if is_single_matcher(&Value::Object(events.clone())) {
        return Err(Unloadable);
    }
    let mut out = Map::new();
    for (event, mut groups) in events {
        if !EVENTS.contains(&event.as_str()) {
            continue;
        }
        let (stripped, guards) = strip_matchers(&mut groups, &event);
        if guards {
            return Err(Unloadable);
        }
        let Some(list) = groups.as_array() else {
            if GUARDS.contains(&event.as_str()) && !groups.is_null() {
                return Err(Unloadable);
            }
            continue;
        };
        if stripped && !list.iter().any(|group| group.get("hooks").and_then(Value::as_array).is_some_and(|hooks| !hooks.is_empty())) {
            continue;
        }
        out.insert(event, groups);
    }
    Ok((!out.is_empty()).then_some(out))
}

fn strip_hooks(hooks: &mut Value) -> bool {
    if is_single_matcher(hooks) || hooks.as_array().is_some_and(|list| list.iter().any(is_single_matcher)) {
        return false;
    }
    let Some(events) = hooks.as_object_mut() else {
        return true;
    };
    let mut drop = Vec::new();
    for (event, groups) in events.iter_mut() {
        if !EVENTS.contains(&event.as_str()) {
            if holds_guards(groups, 3, !groups.is_array(), false) {
                return false;
            }
            drop.push(event.clone());
            continue;
        }
        if !groups.is_array() {
            if (GUARDS.contains(&event.as_str()) && !groups.is_null()) || holds_guards(groups, 3, false, false) {
                return false;
            }
            drop.push(event.clone());
            continue;
        }
        if strip_matchers(groups, event).1 {
            return false;
        }
    }
    for event in drop {
        events.shift_remove(&event);
    }
    true
}

fn strip_matchers(groups: &mut Value, event: &str) -> (bool, bool) {
    let guarding = GUARDS.contains(&event);
    let Some(list) = groups.as_array_mut() else {
        return (false, false);
    };
    let mut stripped = false;
    let mut index = list.len();
    while index > 0 {
        index -= 1;
        if holds_guards(&list[index], 3, false, false) {
            return (stripped, true);
        }
        let group_ok = list[index].is_object() && list[index].get("hooks").is_some_and(Value::is_array);
        let matcher_ok = list[index].get("matcher").is_none_or(|matcher| matcher.is_string());
        if !group_ok || !matcher_ok {
            if guarding {
                return (stripped, true);
            }
            list.remove(index);
            stripped = true;
            continue;
        }
        let Some(hooks) = list[index].get_mut("hooks").and_then(Value::as_array_mut) else {
            continue;
        };
        let mut hook = hooks.len();
        while hook > 0 {
            hook -= 1;
            if !hook_ok(&hooks[hook]) {
                if guarding {
                    return (stripped, true);
                }
                hooks.remove(hook);
                stripped = true;
            }
        }
    }
    (stripped, false)
}

fn hook_ok(hook: &Value) -> bool {
    let Some(kind) = hook.get("type").and_then(Value::as_str) else {
        return false;
    };
    if !HOOK_TYPES.contains(&kind) {
        return false;
    }
    kind != "command" || hook.get("command").is_some_and(Value::is_string)
}

pub(crate) fn guard_keys(value: &Value) -> bool {
    value.as_object().is_some_and(|map| {
        map.iter().any(|(key, inner)| {
            GUARDS.contains(&key.as_str()) && !inner.is_null() && !inner.as_array().is_some_and(Vec::is_empty)
        })
    })
}

pub(crate) fn is_single_matcher(value: &Value) -> bool {
    let Some(map) = value.as_object() else {
        return false;
    };
    if !map.contains_key("matcher") && map.keys().any(|key| EVENTS.contains(&key.as_str())) {
        return false;
    }
    match map.get("hooks") {
        Some(Value::Array(hooks)) => !hooks.is_empty(),
        Some(hooks @ Value::Object(_)) => map.contains_key("matcher") || hooks.get("type").is_some_and(Value::is_string),
        _ => false,
    }
}

fn holds_guards(value: &Value, depth: u32, matchers_count: bool, in_hooks_list: bool) -> bool {
    if guard_keys(value) || (matchers_count && is_single_matcher(value)) {
        return true;
    }
    if depth == 0 {
        return false;
    }
    match value {
        Value::Array(items) => items.iter().any(|item| holds_guards(item, depth - 1, matchers_count, in_hooks_list)),
        Value::Object(map) => {
            if in_hooks_list && map.get("type").is_some_and(Value::is_string) {
                return false;
            }
            map.iter().any(|(key, inner)| {
                holds_guards(
                    inner,
                    depth - 1,
                    matchers_count && !EVENTS.contains(&key.as_str()),
                    key == "hooks" && inner.is_array(),
                )
            })
        }
        _ => false,
    }
}

fn top_level_guards(value: &Value) -> bool {
    let Some(map) = value.as_object() else {
        return false;
    };
    guard_keys(value)
        || map
            .iter()
            .any(|(key, inner)| key != "hooks" && holds_guards(inner, 3, !EVENTS.contains(&key.as_str()), false))
}

fn names_guards(value: &Value) -> bool {
    if is_single_matcher(value) {
        return true;
    }
    match value {
        Value::Array(items) => items.iter().any(names_guards),
        Value::Object(_) => guard_keys(value),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn module_owner_uses_longest_component_prefix_then_first_record() {
        let roots = InstallRoots::index(Arc::new(json!({"plugins": {
            "first@m": [{"installPath": "/p"}, {"installPath": "/p/nested"}],
            "second@m": [{"installPath": "/p/nested"}, {"installPath": "/p/other"}]
        }}))).unwrap();
        assert_eq!(roots.owner(Path::new("/p/nested/module")).as_deref(), Some("first@m"));
        assert_eq!(roots.owner(Path::new("/p/other")).as_deref(), Some("second@m"));
        assert_eq!(roots.owner(Path::new("/prefix")), None);
        assert!(InstallRoots::index(Arc::new(json!({"plugins":{"invalid":[{}]}}))).is_none());
    }

    struct Dir(PathBuf);

    impl Dir {
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(self.0.parent().unwrap_or(&self.0));
        }
    }

    fn plugin(manifest_hooks: Option<Value>, files: &[(&str, &str)]) -> Dir {
        let root = std::env::temp_dir().join(format!("plugin-hooks-{}", uuid::Uuid::new_v4().simple()));
        let dir = Dir(root.join("plugin"));
        std::fs::create_dir_all(dir.path().join(".claude-plugin")).unwrap();
        let mut manifest = json!({"name": "p", "version": "1.0.0"});
        if let Some(hooks) = manifest_hooks {
            manifest["hooks"] = hooks;
        }
        std::fs::write(dir.path().join(".claude-plugin/plugin.json"), manifest.to_string()).unwrap();
        for (path, body) in files {
            let full = dir.path().join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, body).unwrap();
        }
        dir
    }

    fn group(tag: &str) -> Value {
        json!([{"hooks": [{"type": "command", "command": tag}]}])
    }

    fn commands(map: &Map<String, Value>, event: &str) -> Vec<String> {
        map.get(event)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .flat_map(|group| group["hooks"].as_array().cloned().unwrap_or_default())
            .map(|hook| hook["command"].as_str().unwrap_or_default().to_string())
            .collect()
    }

    #[test]
    fn standard_file_then_manifest_entries_in_order() {
        let std_file = json!({"hooks": {"SessionStart": group("std")}}).to_string();
        let a = json!({"hooks": {"SessionStart": group("a"), "PreToolUse": group("a")}}).to_string();
        let dir = plugin(
            Some(json!(["./a.json", {"SessionStart": group("inline")}, "./hooks/hooks.json", "./a.json"])),
            &[("hooks/hooks.json", &std_file), ("a.json", &a)],
        );
        let map = load(dir.path()).unwrap();
        assert_eq!(commands(&map, "SessionStart"), ["std", "a", "inline"]);
        assert_eq!(commands(&map, "PreToolUse"), ["a"]);
        assert_eq!(map.keys().collect::<Vec<_>>(), ["SessionStart", "PreToolUse"]);
    }

    #[test]
    fn missing_or_broken_files_are_left_out_alone() {
        let b = json!({"hooks": {"Stop": group("b")}}).to_string();
        let dir = plugin(Some(json!(["./nope.json", "./bad.json", "./../out.json", "./b.json"])), &[("bad.json", "{oops"), ("b.json", &b)]);
        assert_eq!(commands(&load(dir.path()).unwrap(), "Stop"), ["b"]);
    }

    #[test]
    fn manifest_shape_and_guard_failures_drop_the_plugin() {
        for hooks in [json!(5), json!("a.json"), json!("./a.txt"), json!([1])] {
            assert!(load(plugin(Some(hooks), &[]).path()).is_err());
        }
        let bare = json!({"PreToolUse": group("x")}).to_string();
        assert!(load(plugin(None, &[("hooks/hooks.json", &bare)]).path()).is_err());
        let not_object = json!({"hooks": [1]}).to_string();
        assert!(load(plugin(Some(json!("./a.json")), &[("a.json", &not_object)]).path()).is_err());
        let bad_guard = json!({"PreToolUse": [{"hooks": [{"type": "nope"}]}]});
        assert!(load(plugin(Some(bad_guard), &[]).path()).is_err());
    }

    #[test]
    fn inline_unknown_events_and_bad_values_are_ignored() {
        let dir = plugin(Some(json!({"Bogus": group("x"), "SessionStart": "x", "Stop": group("stop")})), &[]);
        let map = load(dir.path()).unwrap();
        assert_eq!(map.keys().collect::<Vec<_>>(), ["Stop"]);
        let bare = json!({"SessionStart": group("x")}).to_string();
        assert!(load(plugin(None, &[("hooks/hooks.json", &bare)]).path()).unwrap().is_empty());
    }
}
