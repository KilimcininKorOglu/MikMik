use serde_json::{Map, Value};

use super::engines::compare_range;

const PLAN_NAME: &str = "plugin-dependencies";
const PLAN_VERSION: &str = "0.0.0";
const LISTS: [&str; 4] = ["dependencies", "devDependencies", "optionalDependencies", "peerDependencies"];
const ENTRY_LISTS: [&str; 3] = ["dependencies", "optionalDependencies", "peerDependencies"];
const WALK_ORDER: [&str; 4] = ["devDependencies", "optionalDependencies", "dependencies", "peerDependencies"];
const FLAGS: [&str; 4] = ["dev", "optional", "devOptional", "peer"];
const PLATFORM: [&str; 3] = ["os", "cpu", "libc"];
const MAX_DEPTH: usize = 32;
const NOTE_NAMES: usize = 10;
const NODE_MODULES: &str = "node_modules/";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Refusal(pub(crate) String);

type Refused<T> = std::result::Result<T, Refusal>;

fn refuse<T>(message: String) -> Refused<T> {
    Err(Refusal(message))
}

#[derive(Debug, Clone)]
pub(crate) struct Plan {
    pub(crate) package_count: usize,
    pub(crate) left_out_note: Option<String>,
    pub(crate) unmet_dependency: Option<String>,
    pub(crate) package_json: Value,
    pub(crate) lockfile: Value,
}

pub(crate) fn package_name(name: &str) -> bool {
    crate::plugin_npm::npm_name(name)
}

pub(crate) fn version_spec(spec: &str) -> bool {
    crate::plugin_npm::version_spec(spec)
}

pub(crate) fn valid_range(range: &str) -> bool {
    crate::plugin_npm::valid_range(range)
}

pub(crate) fn exact_version(text: &str) -> bool {
    let trimmed = text.trim();
    text.len() <= 256 && !trimmed.starts_with('=') && crate::updater::Version::parse(trimmed).is_some()
}

pub(crate) fn satisfies(version: &str, range: &str) -> bool {
    compare_range(range, version).is_some_and(|(fits, _)| fits)
}

fn object(value: Option<&Value>) -> Option<&Map<String, Value>> {
    value.and_then(Value::as_object)
}

fn strings(value: &Value) -> bool {
    value.as_array().is_some_and(|items| items.iter().all(Value::is_string))
}

pub(crate) fn js_string(value: Option<&Value>) -> String {
    match value {
        None => "undefined".into(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Null) => "null".into(),
        Some(Value::Array(items)) => items.iter().map(|item| match item {
            Value::Null => String::new(),
            other => js_string(Some(other)),
        }).collect::<Vec<_>>().join(","),
        Some(Value::Object(_)) => "[object Object]".into(),
        Some(other) => other.to_string(),
    }
}

pub(crate) fn shown(text: &str, max: usize) -> String {
    super::display_text(text, max)
        .replace(['\u{2bb}', '\u{2bc}', '\''], "\u{2019}")
        .replace('"', "\u{201d}")
}

fn quoted(name: &str) -> String {
    format!("\"{}\"", shown(name, 120))
}

pub(crate) fn parse_object(text: &str, file: &str) -> Refused<Map<String, Value>> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    match serde_json::from_str::<Value>(text) {
        Err(_) => refuse(format!("its {file} is not valid JSON")),
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => refuse(format!("its {file} is not a JSON object")),
    }
}

fn alias(spec: &str) -> Option<(&str, &str)> {
    let rest = spec.strip_prefix("npm:")?;
    let at = rest.rfind('@')?;
    let (name, range) = (&rest[..at], &rest[at + 1..]);
    (!name.is_empty()).then_some((name, range))
}

fn dependency_spec(value: &Value) -> bool {
    let Some(spec) = value.as_str() else { return false };
    match alias(spec) {
        None => version_spec(spec),
        Some((name, range)) => package_name(name) && version_spec(range),
    }
}

fn lists(holder: &Map<String, Value>, keys: &[&str], who: &str) -> Refused<Map<String, Value>> {
    let mut out = Map::new();
    for key in keys {
        let Some(list) = holder.get(*key) else { continue };
        let Some(entries) = list.as_object() else {
            return refuse(format!("{who} has an unreadable {key} list"));
        };
        if let Some((name, _)) = entries.iter().find(|(name, spec)| !package_name(name) || !dependency_spec(spec)) {
            return refuse(format!("{who} has a dependency that is not a registry package and version range: {}", shown(name, 120)));
        }
        out.insert((*key).to_string(), list.clone());
    }
    Ok(out)
}

fn without_optional_duplicates(mut found: Map<String, Value>) -> Map<String, Value> {
    let Some(optional) = found.get("optionalDependencies").and_then(Value::as_object).cloned() else { return found };
    if let Some(Value::Object(list)) = found.get_mut("dependencies") {
        list.retain(|name, _| !optional.contains_key(name));
    }
    found
}

fn same_lists(left: &Map<String, Value>, right: &Map<String, Value>) -> bool {
    LISTS.iter().all(|key| {
        let sorted = |map: &Map<String, Value>| {
            let mut entries: Vec<(String, Value)> = map.get(*key).and_then(Value::as_object).map(|list| list.iter().map(|(k, v)| (k.clone(), v.clone())).collect()).unwrap_or_default();
            entries.sort_by(|a, b| a.0.encode_utf16().cmp(b.0.encode_utf16()));
            entries
        };
        sorted(left) == sorted(right)
    })
}

fn optional_meta(meta: &Map<String, Value>) -> Value {
    let mut out = Map::new();
    for (name, entry) in meta {
        if package_name(name) && entry.is_object() {
            out.insert(name.clone(), serde_json::json!({"optional": entry.get("optional") == Some(&Value::Bool(true))}));
        }
    }
    Value::Object(out)
}

fn root_lists(root: &Map<String, Value>, package: &Map<String, Value>, file: &str) -> Refused<Map<String, Value>> {
    let locked = lists(root, &LISTS, &format!("its {file}"))?;
    let declared = without_optional_duplicates(lists(package, &LISTS, "its package.json")?);
    if !same_lists(&locked, &declared) {
        return refuse(format!("its package.json and {file} list different dependencies"));
    }
    let mut out = locked;
    if let Some(meta) = object(package.get("peerDependenciesMeta")) {
        out.insert("peerDependenciesMeta".into(), optional_meta(meta));
    }
    Ok(out)
}

fn segments(key: &str) -> Vec<&str> {
    key.get(NODE_MODULES.len()..).unwrap_or("").split("/node_modules/").collect()
}

fn inside(path: &str) -> bool {
    !path.is_empty() && !path.starts_with('/') && !path.contains(['\\', ':']) && !path.split('/').any(|part| part == "..")
}

fn command_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['\\', '/', ':'])
}

fn bin_links(bin: &Value, who: &str) -> Refused<Value> {
    let fine = match bin {
        Value::String(path) => inside(path),
        Value::Object(map) => map.iter().all(|(name, path)| command_name(name) && path.as_str().is_some_and(inside)),
        _ => false,
    };
    if fine {
        Ok(bin.clone())
    } else {
        refuse(format!("{who} has a bin link that points outside its package or has an invalid command name"))
    }
}

fn integrity_part(part: &str) -> bool {
    static FORM: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"^(sha512|sha384|sha256|sha1)-[A-Za-z0-9+/]+={0,2}$").expect("valid regex"));
    FORM.is_match(part)
}

fn integrity(value: &Value, who: &str, has_link: bool) -> Refused<Value> {
    if value.as_str() == Some("") {
        return refuse(if has_link { format!("{who} has no integrity hash for its download link") } else { format!("{who} has an empty integrity hash") });
    }
    match value.as_str() {
        Some(text) if text.split(' ').all(integrity_part) => Ok(value.clone()),
        _ => refuse(format!("{who} has an unreadable integrity hash")),
    }
}

fn entry(key: &str, value: &Value, file: &str, default_http: Option<&str>) -> Refused<Value> {
    let who = format!("its {file} entry \"{}\"", shown(key, 120));
    if !key.starts_with(NODE_MODULES) || !segments(key).iter().all(|name| package_name(name)) {
        return refuse(format!("{who} is not a package in node_modules"));
    }
    let Some(source) = value.as_object() else { return refuse(format!("{who} is not an object")) };
    if source.contains_key("link") || source.contains_key("inBundle") {
        return refuse(format!("{who} is a folder link or a bundled copy"));
    }
    let Some(version) = source.get("version").and_then(Value::as_str).filter(|version| exact_version(version)) else {
        return refuse(format!("{who} has no exact version"));
    };
    let mut out = Map::new();
    out.insert("version".into(), Value::String(version.to_string()));
    if let Some(name) = source.get("name") {
        match name.as_str() {
            Some(text) if package_name(text) => {
                out.insert("name".into(), name.clone());
            }
            _ => return refuse(format!("{who} has a name that is not an npm package name")),
        }
    }
    if let Some(resolved) = source.get("resolved") {
        let reason = match resolved.as_str() {
            Some(link) => crate::plugin_npm::link_refusal(link, default_http),
            None => Some("is not text".into()),
        };
        if let Some(reason) = reason {
            return refuse(format!("{who} has a download link that {reason}"));
        }
        out.insert("resolved".into(), resolved.clone());
        if !source.contains_key("integrity") {
            return refuse(format!("{who} has no integrity hash for its download link"));
        }
    }
    if let Some(hash) = source.get("integrity") {
        out.insert("integrity".into(), integrity(hash, &who, source.contains_key("resolved"))?);
    }
    for (key, list) in lists(source, &ENTRY_LISTS, &who)? {
        out.insert(key, list);
    }
    for flag in FLAGS {
        if source.get(flag) == Some(&Value::Bool(true)) {
            out.insert(flag.into(), Value::Bool(true));
        }
    }
    for key in PLATFORM {
        if let Some(list) = source.get(key) {
            if !strings(list) {
                return refuse(format!("{who} has an unreadable {key} list"));
            }
            out.insert(key.into(), list.clone());
        }
    }
    if let Some(bin) = source.get("bin") {
        out.insert("bin".into(), bin_links(bin, &who)?);
    }
    if let Some(meta) = object(source.get("peerDependenciesMeta")) {
        out.insert("peerDependenciesMeta".into(), optional_meta(meta));
    }
    Ok(Value::Object(out))
}

fn tarball_name(name: &str) -> bool {
    static TARBALL: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)[.](?:tgz|tar.gz|tar)$").expect("valid regex"));
    !name.starts_with('@') && TARBALL.is_match(name)
}

fn bundled(raw: Option<&Value>) -> Vec<String> {
    let Some(raw) = object(raw) else { return Vec::new() };
    match (raw.get("bundleDependencies"), object(raw.get("dependencies"))) {
        (Some(Value::Bool(true)), Some(dependencies)) => dependencies.keys().cloned().collect(),
        (Some(list), _) if strings(list) => list.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect(),
        _ => Vec::new(),
    }
}

struct Known {
    version: String,
    has_link: bool,
    usable: bool,
    bundled: Vec<String>,
    optional: bool,
}

#[derive(Default)]
struct Folder {
    parent: Option<usize>,
    subfolders: Vec<(String, usize)>,
    entries: Vec<(String, String)>,
}

fn folder_tree(keys: &[String], file: &str) -> Refused<(Vec<Folder>, std::collections::HashMap<String, usize>)> {
    let mut folders = vec![Folder::default()];
    let mut own = std::collections::HashMap::new();
    own.insert(String::new(), 0);
    for key in keys {
        let names = segments(key);
        if names.len() > MAX_DEPTH {
            return refuse(format!("its {file} nests packages over {MAX_DEPTH} folders deep; regenerate the lockfile"));
        }
        let mut at = 0;
        for (index, name) in names.iter().enumerate() {
            if index == names.len() - 1 {
                let lower = name.to_lowercase();
                let entries = &mut folders[at].entries;
                match entries.iter_mut().find(|(entry, _)| *entry == lower) {
                    Some(slot) => slot.1 = String::new(),
                    None => entries.push((lower, key.clone())),
                }
            }
            let next = match folders[at].subfolders.iter().find(|(sub, _)| sub == name) {
                Some((_, next)) => *next,
                None => {
                    folders.push(Folder { parent: Some(at), ..Folder::default() });
                    let next = folders.len() - 1;
                    folders[at].subfolders.push((name.to_string(), next));
                    next
                }
            };
            at = next;
        }
        own.insert(key.clone(), at);
    }
    Ok((folders, own))
}

fn lookup(folders: &[Folder], from: usize, name: &str) -> Option<(usize, String)> {
    let mut at = Some(from);
    while let Some(index) = at {
        if let Some((_, key)) = folders[index].entries.iter().find(|(entry, _)| entry == name) {
            return Some((index, key.clone()));
        }
        at = folders[index].parent;
    }
    None
}

fn fits(known: &Known, spec: &str) -> bool {
    let range = alias(spec).map_or(spec, |(_, range)| range).trim();
    let range = if range.is_empty() { "*" } else { range };
    if !valid_range(range) {
        return known.has_link;
    }
    range == "*" || satisfies(&known.version, range)
}

fn optional_peer(lists: &Map<String, Value>, list: &str, name: &str) -> bool {
    let meta = object(lists.get("peerDependenciesMeta")).and_then(|meta| object(meta.get(name)));
    list == "peerDependencies"
        && (meta.is_some_and(|meta| meta.get("optional") == Some(&Value::Bool(true)))
            || lists.get("optionalPeers").is_some_and(|peers| strings(peers) && peers.as_array().is_some_and(|peers| peers.iter().any(|peer| peer == name))))
}

fn counted(names: &[String]) -> String {
    let listed = names.iter().take(NOTE_NAMES).map(|name| quoted(name)).collect::<Vec<_>>().join(", ");
    if listed.is_empty() { names.len().to_string() } else { format!("{} ({listed})", names.len()) }
}

fn pinned(spec: &str, version: &str) -> String {
    match alias(spec) {
        Some((name, _)) => format!("npm:{name}@{version}"),
        None => version.to_string(),
    }
}

fn prune(root: &mut Map<String, Value>, packages: &mut Map<String, Value>, raw: &Map<String, Value>, file: &str) -> Refused<(Option<String>, Option<String>)> {
    let keys: Vec<String> = packages.keys().filter(|key| !key.is_empty()).cloned().collect();
    let mut known = std::collections::HashMap::new();
    for key in &keys {
        let Some(entry) = packages.get(key).and_then(Value::as_object) else { continue };
        let version = js_string(entry.get("version"));
        let last = segments(key).last().copied().unwrap_or("");
        let usable = version_spec(&version) && !tarball_name(last) && !tarball_name(&js_string(Some(entry.get("name").unwrap_or(&Value::String(String::new())))));
        known.insert(key.clone(), Known {
            version,
            has_link: entry.contains_key("resolved"),
            usable,
            bundled: bundled(raw.get(key)),
            optional: entry.get("optional") == Some(&Value::Bool(true)),
        });
    }
    let (folders, own) = folder_tree(&keys, file)?;
    let resolve = |from: &str, name: &str, peer: bool| -> Option<String> {
        let start = *own.get(from)?;
        let (folder, key) = lookup(&folders, start, &name.to_lowercase())?;
        let own_folder = peer && folder == start && !from.is_empty();
        Some(if key.ends_with(&format!("/{name}")) && !own_folder { key } else { String::new() })
    };
    let mut reached: Vec<String> = vec![String::new()];
    let mut left_out: Vec<String> = Vec::new();
    let mut unmet: Option<String> = None;
    let mut index = 0;
    while index < reached.len() {
        let from = reached[index].clone();
        index += 1;
        let (bundled, optional) = match known.get(&from) {
            Some(entry) if !from.is_empty() => (entry.bundled.clone(), entry.optional),
            _ => (Vec::new(), false),
        };
        let holder = if from.is_empty() { root.clone() } else { packages.get(&from).and_then(Value::as_object).cloned().unwrap_or_default() };
        let mut seen: Vec<String> = Vec::new();
        for list in WALK_ORDER {
            let Some(entries) = object(holder.get(list)).cloned() else { continue };
            for (name, spec) in entries {
                let lists_of = |root: &mut Map<String, Value>, packages: &mut Map<String, Value>| -> Option<Map<String, Value>> {
                    let holder = if from.is_empty() { Some(root) } else { packages.get_mut(&from).and_then(Value::as_object_mut) }?;
                    holder.get_mut(list).and_then(Value::as_object_mut).map(std::mem::take)
                };
                let put_back = |root: &mut Map<String, Value>, packages: &mut Map<String, Value>, list_map: Map<String, Value>| {
                    let holder = if from.is_empty() { Some(root) } else { packages.get_mut(&from).and_then(Value::as_object_mut) };
                    if let Some(slot) = holder.and_then(|holder| holder.get_mut(list)) {
                        *slot = Value::Object(list_map);
                    }
                };
                let Some(mut list_map) = lists_of(root, packages) else { continue };
                if seen.contains(&name) {
                    list_map.shift_remove(&name);
                    put_back(root, packages, list_map);
                    continue;
                }
                seen.push(name.clone());
                let spec = js_string(Some(&spec));
                let found = resolve(&from, &name, list == "peerDependencies");
                let target = found.as_ref().and_then(|key| known.get(key)).filter(|entry| entry.usable);
                if let (Some(key), Some(target)) = (&found, target) {
                    if !fits(target, &spec) && unmet.is_none() {
                        unmet = Some(quoted(&name));
                    }
                    list_map.insert(name.clone(), Value::String(pinned(&spec, &target.version)));
                    if !reached.contains(key) {
                        reached.push(key.clone());
                    }
                } else if bundled.contains(&name) {
                    list_map.shift_remove(&name);
                    unmet.get_or_insert_with(|| quoted(&name));
                } else if matches!(list, "dependencies" | "devDependencies") && !optional {
                    let lister = if from.is_empty() { "the plugin".to_string() } else { quoted(&from) };
                    return refuse(format!("its {file} has no entry that can be installed for {}, which {lister} lists; check that name and regenerate the lockfile", quoted(&name)));
                } else {
                    list_map.shift_remove(&name);
                    left_out.push(name.clone());
                    if found.is_some() || !optional_peer(&holder, list, &name) {
                        unmet.get_or_insert_with(|| quoted(&name));
                    }
                }
                put_back(root, packages, list_map);
            }
        }
    }
    let removed: Vec<String> = keys.iter().filter(|key| known.contains_key(*key) && !reached.contains(key)).cloned().collect();
    for key in &removed {
        packages.shift_remove(key);
    }
    let note = (left_out.len() + removed.len() > 0).then(|| format!("left out {} and removed {}", counted(&left_out), counted(&removed)));
    let mut sorted: Vec<(String, Value)> = std::mem::take(packages).into_iter().collect();
    sorted.sort_by(|a, b| a.0.encode_utf16().cmp(b.0.encode_utf16()));
    packages.extend(sorted);
    Ok((note, unmet))
}

pub(crate) fn plan(package_json: &str, lockfile: &str, file: &str, default_http: Option<&str>, pruned: bool) -> Refused<Plan> {
    let package = parse_object(package_json, "package.json")?;
    let locked = parse_object(lockfile, file)?;
    if !matches!(locked.get("lockfileVersion").and_then(Value::as_f64), Some(version) if version == 2.0 || version == 3.0) {
        return refuse(format!("its {file} is in an old format; regenerate it with npm 7 or later"));
    }
    if package.contains_key("overrides") {
        return refuse("its package.json sets overrides, which this install does not apply".into());
    }
    let Some(raw) = object(locked.get("packages")).filter(|packages| object(packages.get("")).is_some()) else {
        return refuse(format!("its {file} has no packages section with the plugin in it"));
    };
    let mut root = root_lists(object(raw.get("")).expect("checked above"), &package, file)?;
    let mut packages = Map::new();
    packages.insert(String::new(), Value::Null);
    for (key, value) in raw {
        if !key.is_empty() {
            packages.insert(key.clone(), entry(key, value, file, default_http)?);
        }
    }
    let (left_out_note, unmet_dependency) = if pruned { prune(&mut root, &mut packages, raw, file)? } else { (None, None) };
    let with_name = |lists: &Map<String, Value>| {
        let mut out = Map::new();
        out.insert("name".into(), Value::String(PLAN_NAME.into()));
        out.insert("version".into(), Value::String(PLAN_VERSION.into()));
        out.extend(lists.clone());
        Value::Object(out)
    };
    packages.insert(String::new(), with_name(&root));
    let mut lock = Map::new();
    lock.insert("name".into(), Value::String(PLAN_NAME.into()));
    lock.insert("version".into(), Value::String(PLAN_VERSION.into()));
    lock.insert("lockfileVersion".into(), Value::from(3));
    lock.insert("requires".into(), Value::Bool(true));
    lock.insert("packages".into(), Value::Object(packages.clone()));
    Ok(Plan {
        package_count: packages.len() - 1,
        left_out_note,
        unmet_dependency,
        package_json: with_name(&root),
        lockfile: Value::Object(lock),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const INTEGRITY: &str = "sha512-AAAA";

    fn package(deps: Value) -> String {
        json!({"name": "made-lockfile", "dependencies": deps}).to_string()
    }

    fn lock(packages: Value) -> String {
        json!({"lockfileVersion": 3, "packages": packages}).to_string()
    }

    fn registry(name: &str, version: &str) -> Value {
        json!({"version": version, "resolved": format!("https://registry.npmjs.org/{name}/-/{name}-{version}.tgz"), "integrity": INTEGRITY})
    }

    #[test]
    fn a_plan_renames_the_root_and_pins_what_it_reaches() {
        let mut leaf = registry("leaf", "2.0.0");
        leaf["dependencies"] = json!({});
        let mut top = registry("top", "1.0.0");
        top["dependencies"] = json!({"leaf": "^2.0.0"});
        let plan = plan(
            &package(json!({"top": "1.0.0"})),
            &lock(json!({"": {"dependencies": {"top": "1.0.0"}}, "node_modules/top": top, "node_modules/leaf": leaf, "node_modules/stray": registry("stray", "1.0.0")})),
            "package-lock.json",
            None,
            true,
        )
        .unwrap();
        assert_eq!(plan.package_count, 2);
        assert_eq!(plan.left_out_note.as_deref(), Some("left out 0 and removed 1 (\"node_modules/stray\")"));
        assert_eq!(plan.unmet_dependency, None);
        assert_eq!(plan.package_json, json!({"name": "plugin-dependencies", "version": "0.0.0", "dependencies": {"top": "1.0.0"}}));
        let packages = plan.lockfile["packages"].as_object().unwrap();
        assert_eq!(packages.keys().collect::<Vec<_>>(), ["", "node_modules/leaf", "node_modules/top"]);
        assert_eq!(packages["node_modules/top"]["dependencies"], json!({"leaf": "2.0.0"}));
        assert_eq!(plan.lockfile["lockfileVersion"], json!(3));
    }

    #[test]
    fn refusals_name_the_file_and_entry() {
        let old = json!({"lockfileVersion": 1, "packages": {"": {}}}).to_string();
        assert_eq!(plan("{}", &old, "package-lock.json", None, true).unwrap_err().0, "its package-lock.json is in an old format; regenerate it with npm 7 or later");
        assert_eq!(plan("[]", &old, "package-lock.json", None, true).unwrap_err().0, "its package.json is not a JSON object");
        let differs = lock(json!({"": {"dependencies": {"a": "1.0.0"}}}));
        assert_eq!(plan(&package(json!({"b": "1.0.0"})), &differs, "package-lock.json", None, true).unwrap_err().0, "its package.json and package-lock.json list different dependencies");
        let linked = lock(json!({"": {"dependencies": {"a": "1.0.0"}}, "node_modules/a": {"version": "1.0.0", "link": true}}));
        assert_eq!(
            plan(&package(json!({"a": "1.0.0"})), &linked, "package-lock.json", None, true).unwrap_err().0,
            "its package-lock.json entry \"node_modules/a\" is a folder link or a bundled copy"
        );
        let missing = lock(json!({"": {"dependencies": {"a": "1.0.0"}}}));
        assert_eq!(
            plan(&package(json!({"a": "1.0.0"})), &missing, "package-lock.json", None, true).unwrap_err().0,
            "its package-lock.json has no entry that can be installed for \"a\", which the plugin lists; check that name and regenerate the lockfile"
        );
        let no_hash = lock(json!({"": {"dependencies": {"a": "1.0.0"}}, "node_modules/a": {"version": "1.0.0", "resolved": "https://registry.npmjs.org/a/-/a-1.0.0.tgz"}}));
        assert_eq!(
            plan(&package(json!({"a": "1.0.0"})), &no_hash, "package-lock.json", None, true).unwrap_err().0,
            "its package-lock.json entry \"node_modules/a\" has no integrity hash for its download link"
        );
    }

    #[test]
    fn an_optional_peer_without_an_entry_is_left_out_quietly() {
        let mut top = registry("top", "1.0.0");
        top["peerDependencies"] = json!({"peer": "*"});
        top["peerDependenciesMeta"] = json!({"peer": {"optional": true}});
        let plan = plan(&package(json!({"top": "1.0.0"})), &lock(json!({"": {"dependencies": {"top": "1.0.0"}}, "node_modules/top": top})), "package-lock.json", None, true).unwrap();
        assert_eq!(plan.left_out_note.as_deref(), Some("left out 1 (\"peer\") and removed 0"));
        assert_eq!(plan.unmet_dependency, None);
        assert_eq!(plan.lockfile["packages"]["node_modules/top"]["peerDependencies"], json!({}));
    }
}
