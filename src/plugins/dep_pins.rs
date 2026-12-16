use std::collections::HashSet;
use std::path::Path;

use serde_json::{Map, Value};

use super::display_text;
use super::npm_lock_plan::{satisfies, valid_range};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Constraint {
    pub version: Option<String>,
    pub sha: Option<String>,
}

pub(crate) fn constraints(manifest: &Value) -> indexmap::IndexMap<String, Constraint> {
    let mut out = indexmap::IndexMap::new();
    for item in manifest.get("dependencies").and_then(Value::as_array).into_iter().flatten() {
        let Some(name) = item.get("name").and_then(Value::as_str).filter(|name| !name.is_empty()) else { continue };
        let version = item.get("version").and_then(Value::as_str).map(str::to_string);
        let sha = item.get("sha").and_then(Value::as_str).map(str::to_string);
        if version.is_none() && sha.is_none() {
            continue;
        }
        let key = match item.get("marketplace").and_then(Value::as_str).filter(|market| !market.is_empty()) {
            Some(market) => format!("{name}@{market}"),
            None => name.to_string(),
        };
        out.insert(key, Constraint { version, sha });
    }
    out
}

pub(crate) fn dependency_id(dependency: &str, declaring: &str) -> String {
    if dependency.rsplit_once('@').is_some_and(|(_, market)| !market.is_empty()) {
        return dependency.to_string();
    }
    match declaring.rsplit_once('@').map(|(_, market)| market) {
        Some(market) if !market.is_empty() && !matches!(market, "inline" | "skills-dir" | "synced") => format!("{dependency}@{market}"),
        _ => dependency.to_string(),
    }
}

fn coerce(text: &str) -> Option<String> {
    let found = regex::Regex::new(r"(?:^|[^\d])(\d{1,16})(?:\.(\d{1,16}))?(?:\.(\d{1,16}))?(?:$|[^\d])").expect("valid regex").captures(text)?;
    let part = |index: usize| found.get(index).map_or("0", |part| part.as_str()).trim_start_matches('0').to_string();
    let number = |index: usize| match part(index) {
        empty if empty.is_empty() => "0".to_string(),
        digits => digits,
    };
    Some(format!("{}.{}.{}", number(1), number(2), number(3)))
}

pub(crate) fn read_version(version: &str) -> Option<String> {
    match crate::updater::Version::parse(version) {
        Some(parsed) => Some(parsed.to_string()),
        None => coerce(version),
    }
}

pub(crate) fn version_fits(version: Option<&str>, range: &str) -> bool {
    version.and_then(read_version).is_some_and(|version| satisfies(&version, range))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Conflict {
    Disjoint,
    TooComplex,
    Invalid,
}

const TOTAL_CHARS: usize = 4096;
const CONJUNCTS: usize = 1024;

fn satisfiable(conjunct: &str) -> bool {
    let bounds = regex::Regex::new(r"(\d+)(?:\.(\d+|[xX*]))?(?:\.(\d+|[xX*]))?").expect("valid regex");
    let mut tried = vec!["0.0.0".to_string()];
    for found in bounds.captures_iter(conjunct) {
        let number = |index: usize| found.get(index).and_then(|part| part.as_str().parse::<u64>().ok()).unwrap_or(0);
        let (major, minor, patch) = (number(1), number(2), number(3));
        tried.extend([
            format!("{major}.{minor}.{patch}"),
            format!("{major}.{minor}.{}", patch + 1),
            format!("{major}.{}.0", minor + 1),
            format!("{}.0.0", major + 1),
        ]);
    }
    tried.iter().any(|version| satisfies(version, conjunct))
}

pub(crate) fn intersect(ranges: &[String]) -> Result<String, Conflict> {
    if ranges.is_empty() {
        return Ok("*".into());
    }
    let total: usize = ranges.iter().map(|range| range.encode_utf16().count()).sum();
    if total > TOTAL_CHARS {
        crate::skills::debug_log_at("WARN", &format!("intersectConstraints: total input {total} chars > {TOTAL_CHARS} \u{2014} treating as too complex"));
        return Err(Conflict::TooComplex);
    }
    let mut alternatives: Vec<Vec<String>> = Vec::new();
    for range in ranges {
        if !valid_range(range) {
            return Err(Conflict::Invalid);
        }
        alternatives.push(range.split("||").map(|part| part.trim().to_string()).filter(|part| !part.is_empty()).collect());
    }
    let mut joined = alternatives[0].clone();
    if joined.len() > CONJUNCTS {
        crate::skills::debug_log_at("WARN", &format!("intersectConstraints: {} conjuncts after 1/{} inputs > {CONJUNCTS} \u{2014} treating as too complex", joined.len(), ranges.len()));
        return Err(Conflict::TooComplex);
    }
    for (index, next) in alternatives.iter().enumerate().skip(1) {
        let count = joined.len() * next.len();
        if count > CONJUNCTS {
            crate::skills::debug_log_at("WARN", &format!("intersectConstraints: {count} conjuncts after {}/{} inputs > {CONJUNCTS} \u{2014} treating as too complex", index + 1, ranges.len()));
            return Err(Conflict::TooComplex);
        }
        joined = joined.iter().flat_map(|left| next.iter().map(move |right| format!("{left} {right}"))).collect();
    }
    let kept: Vec<String> = joined.into_iter().filter(|conjunct| valid_range(conjunct) && satisfiable(conjunct)).collect();
    if kept.is_empty() {
        return Err(Conflict::Disjoint);
    }
    Ok(kept.join(" || "))
}

fn quoted(text: &str) -> String {
    let shown = display_text(text, 64).split_whitespace().collect::<Vec<_>>().join(" ");
    format!("\u{201c}{}\u{201d}", shown.trim())
}

fn shown_range(range: &str) -> String {
    if !range.is_empty() && range.bytes().all(|byte| (0x20..=0x7e).contains(&byte)) && valid_range(range) {
        range.to_string()
    } else {
        quoted(range)
    }
}

fn shown_name(name: &str) -> String {
    let plain = regex::Regex::new(r"^[A-Za-z0-9][-A-Za-z0-9._]*$").expect("valid regex");
    if name.chars().count() <= 64 && plain.is_match(name) { name.to_string() } else { quoted(name) }
}

fn shown_id(id: &str) -> String {
    let shown = match id.rsplit_once('@') {
        Some((name, market)) => format!("{}@{}", shown_name(name), shown_name(market)),
        None => shown_name(id),
    };
    if shown.starts_with('\u{201c}') { shown } else { format!("\"{shown}\"") }
}

fn cut_list(list: &str) -> String {
    const MAX: usize = 200;
    let units: Vec<u16> = list.encode_utf16().collect();
    if units.len() <= MAX {
        return list.to_string();
    }
    let head = String::from_utf16_lossy(&units[..MAX]);
    let kept = match (head.rfind('\u{201c}'), head.rfind('\u{201d}')) {
        (Some(open), close) if close.is_none_or(|close| open > close) => head[..open].to_string(),
        _ => head,
    };
    format!("{kept}\u{2026} (+{} chars)", units.len() - kept.encode_utf16().count())
}

pub(crate) fn conflict_text(subject: &str, id: &str, ranges: &[String], conflict: Conflict) -> String {
    let list = cut_list(&ranges.iter().map(|range| shown_range(range)).collect::<Vec<_>>().join(", "));
    let id = shown_id(id);
    match conflict {
        Conflict::Disjoint => format!("{subject} {id} has conflicting version requirements (no version satisfies all of: {list})"),
        Conflict::TooComplex => format!("{subject} {id} has version requirements too complex to intersect \u{2014} simplify the ranges: {list}"),
        Conflict::Invalid => format!("{subject} {id} has an invalid version requirement among: {list}"),
    }
}

fn shown_version(version: &str) -> String {
    let plain = regex::Regex::new(r"^[0-9A-Za-z][0-9A-Za-z.+-]{0,63}$").expect("valid regex");
    if plain.is_match(version) { version.to_string() } else { quoted(version) }
}

pub(crate) fn unsatisfied_text(subject: &str, id: &str, ranges: &[String], installed: Option<&str>, update: Option<Option<String>>) -> String {
    let list = cut_list(&ranges.iter().map(|range| shown_range(range)).collect::<Vec<_>>().join(", "));
    let at = installed.map_or_else(|| "an unknown version".to_string(), shown_version);
    let advice = match update {
        Some(Some(command)) => format!(". To look for a version in range, run `{command}`"),
        Some(None) => ". To look for a version in range, update that plugin".to_string(),
        None => String::new(),
    };
    format!("{subject} {} is installed at {at}, which does not satisfy: {list}{advice}", shown_id(id))
}

pub(crate) fn no_tag_text(subject: &str, id: &str, range: &str) -> String {
    format!("{subject} {} has no git tag satisfying {}", shown_id(id), cut_list(&shown_range(range)))
}

pub(crate) fn installed_version(id: &str, installed: &Map<String, Value>) -> Option<String> {
    let record = installed.get(id)?.as_array()?.first()?;
    if let Some(version) = record.get("resolvedVersion").and_then(Value::as_str) {
        return Some(version.to_string());
    }
    let manifest = super::read_manifest(Path::new(record.get("installPath")?.as_str()?)).ok().flatten()?;
    manifest.get("version").and_then(Value::as_str).map(str::to_string)
}

pub(crate) fn installed_ranges(id: &str, installed: &Map<String, Value>, closure: &HashSet<String>) -> (Vec<String>, Vec<String>) {
    pinners(id, installed)
        .into_iter()
        .filter(|pinner| !closure.contains(&pinner.source))
        .filter_map(|pinner| Some((pinner.constraint.version?, pinner.source)))
        .unzip()
}

pub(crate) fn force_included(installed: &Map<String, Value>) -> HashSet<String> {
    let mut out = HashSet::new();
    for (source, records) in installed {
        let Some(root) = records.as_array().and_then(|records| records.first()).and_then(|record| record.get("installPath")).and_then(Value::as_str) else { continue };
        let Ok(Some(manifest)) = super::read_manifest(Path::new(root)) else { continue };
        for (dependency, constraint) in constraints(&manifest) {
            let Some(range) = constraint.version else { continue };
            let id = dependency_id(&dependency, source);
            if !version_fits(installed_version(&id, installed).as_deref(), &range) {
                out.insert(id);
            }
        }
    }
    out
}

pub(crate) fn stated_range(root: &Path, declaring: &str, id: &str) -> Option<String> {
    let manifest = super::read_manifest(root).ok().flatten()?;
    constraints(&manifest).into_iter().find(|(key, _)| dependency_id(key, declaring) == id)?.1.version
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Pinner {
    pub source: String,
    pub name: String,
    pub constraint: Constraint,
}

pub(crate) fn pinners(id: &str, installed: &Map<String, Value>) -> Vec<Pinner> {
    let mut out = Vec::new();
    for (source, records) in installed {
        let Some(root) = records.as_array().and_then(|records| records.first()).and_then(|record| record.get("installPath")).and_then(Value::as_str) else { continue };
        let Ok(Some(manifest)) = super::read_manifest(Path::new(root)) else { continue };
        let found = constraints(&manifest).into_iter().find(|(key, _)| dependency_id(key, source) == id);
        if let Some((_, constraint)) = found {
            let name = manifest.get("name").and_then(Value::as_str).map_or_else(|| super::plugin_name(source).to_string(), str::to_string);
            out.push(Pinner { source: source.clone(), name, constraint });
        }
    }
    out
}

#[derive(Default)]
pub(crate) struct VersionChecks<'a> {
    pins: std::collections::HashMap<&'a Path, indexmap::IndexMap<String, Constraint>>,
    registry: Option<Map<String, Value>>,
    versions: std::collections::HashMap<String, Option<String>>,
}

impl<'a> VersionChecks<'a> {
    pub(crate) fn version_miss(&mut self, root: &'a Path, declared: &str, dependency: &str, dependency_root: Option<&Path>) -> Option<(String, Option<String>)> {
        let pins = self.pins.entry(root).or_insert_with(|| {
            super::read_manifest(root).ok().flatten().as_ref().map(constraints).unwrap_or_default()
        });
        let required = pins.get(declared)?.version.as_deref()?;
        let registry = self.registry.get_or_insert_with(super::read_installed);
        let installed = self.versions.entry(dependency.to_string()).or_insert_with(|| {
            registry.get(dependency)
                .and_then(Value::as_array)
                .and_then(|records| records.first())
                .and_then(|record| record.get("resolvedVersion"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| {
                    let manifest = super::read_manifest(dependency_root?).ok().flatten()?;
                    manifest.get("version").and_then(Value::as_str).map(str::to_string)
                })
        });
        (!version_fits(installed.as_deref(), required)).then(|| (required.to_string(), installed.clone()))
    }
}

pub(crate) fn version_miss_message(dependency: &str, required: &str, installed: Option<&str>) -> String {
    format!(
        "Requires \"{}\" {}, installed {}",
        display_text(dependency, 200),
        display_text(required, 200),
        display_text(installed.unwrap_or("version unknown"), 200)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_dependency_names_a_range_or_a_commit_the_last_entry_winning() {
        let manifest = json!({ "dependencies": [
            "plain",
            { "name": "core", "version": "^1.0.0" },
            { "name": "tools", "marketplace": "acme", "sha": "abc" },
            { "name": "bare" },
            { "name": "core", "version": ">=2" },
        ] });
        assert_eq!(constraints(&manifest).into_iter().collect::<Vec<_>>(), vec![
            ("core".to_string(), Constraint { version: Some(">=2".into()), sha: None }),
            ("tools@acme".to_string(), Constraint { version: None, sha: Some("abc".into()) }),
        ]);
    }

    #[test]
    fn requirements_intersect_or_say_why_they_cannot() {
        assert_eq!(intersect(&[]), Ok("*".to_string()));
        assert_eq!(intersect(&["^1.2.0".into(), ">=1.4.0 || ^3.0.0".into()]), Ok("^1.2.0 >=1.4.0".to_string()));
        assert_eq!(intersect(&["^1.0.0".into(), "^2.0.0".into()]), Err(Conflict::Disjoint));
        assert_eq!(intersect(&["^1.0.0".into(), "not a range".into()]), Err(Conflict::Invalid));
        assert_eq!(intersect(&["x".repeat(4097)]), Err(Conflict::TooComplex));
        let id = "core@acme";
        assert_eq!(
            conflict_text("Plugin", id, &["^1.0.0".into(), "^2.0.0".into()], Conflict::Disjoint),
            "Plugin \"core@acme\" has conflicting version requirements (no version satisfies all of: ^1.0.0, ^2.0.0)"
        );
        assert_eq!(
            conflict_text("Plugin", id, &["^1.0.0".into(), "nope!".into()], Conflict::Invalid),
            "Plugin \"core@acme\" has an invalid version requirement among: ^1.0.0, \u{201c}nope!\u{201d}"
        );
    }

    #[test]
    fn a_version_is_read_as_written_or_coerced() {
        assert!(version_fits(Some("1.4.2"), "^1.2.0"));
        assert!(version_fits(Some("v1.4"), "^1.2.0"));
        assert!(!version_fits(Some("2.0.0"), "^1.2.0"));
        assert!(!version_fits(None, "*"));
        assert_eq!(version_miss_message("core@acme", "^2.0.0", None), "Requires \"core@acme\" ^2.0.0, installed version unknown");
    }

    #[test]
    fn the_installed_plugins_naming_a_plugin_pin_it_by_marketplace() {
        let dir = std::env::temp_dir().join(format!("claude-dep-pins-{}", uuid::Uuid::new_v4()));
        let plugin = |name: &str, dependencies: Value| {
            let root = dir.join(name);
            std::fs::create_dir_all(root.join(".claude-plugin")).unwrap();
            std::fs::write(root.join(".claude-plugin/plugin.json"), json!({ "name": name, "dependencies": dependencies }).to_string()).unwrap();
            json!([{ "scope": "user", "installPath": root }])
        };
        let mut installed = Map::new();
        installed.insert("app@acme".into(), plugin("app", json!([{ "name": "core", "version": "^1.0.0" }])));
        installed.insert("tool@acme".into(), plugin("tool", json!([{ "name": "core", "marketplace": "other", "version": "^2.0.0" }])));
        installed.insert("plain@acme".into(), plugin("plain", json!(["core"])));
        let found = pinners("core@acme", &installed);
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(found, vec![Pinner { source: "app@acme".into(), name: "app".into(), constraint: Constraint { version: Some("^1.0.0".into()), sha: None } }]);
    }

    fn folder(dir: &Path, name: &str, manifest: Value) -> std::path::PathBuf {
        let root = dir.join(name);
        std::fs::create_dir_all(root.join(".claude-plugin")).unwrap();
        std::fs::write(root.join(".claude-plugin/plugin.json"), manifest.to_string()).unwrap();
        root
    }

    #[test]
    fn an_install_finds_what_installed_plugins_pin_and_what_they_pin_out_of_range() {
        let dir = std::env::temp_dir().join(format!("claude-dep-pins-install-{}", uuid::Uuid::new_v4()));
        let record = |root: std::path::PathBuf, resolved: Option<&str>| {
            let mut record = json!({ "scope": "user", "installPath": root });
            if let Some(version) = resolved {
                record["resolvedVersion"] = json!(version);
            }
            json!([record])
        };
        let mut installed = Map::new();
        installed.insert("app@acme".into(), record(folder(&dir, "app", json!({ "name": "app", "dependencies": [{ "name": "core", "version": "^2.0.0" }, { "name": "gone", "version": "^1.0.0" }] })), None));
        installed.insert("tool@acme".into(), record(folder(&dir, "tool", json!({ "name": "tool", "dependencies": [{ "name": "core", "version": ">=1.0.0" }] })), None));
        installed.insert("core@acme".into(), record(folder(&dir, "core", json!({ "name": "core", "version": "1.4.0" })), None));
        installed.insert("lib@acme".into(), record(folder(&dir, "lib", json!({ "name": "lib", "version": "0.1.0" })), Some("2.0.0")));
        assert_eq!(installed_version("core@acme", &installed).as_deref(), Some("1.4.0"));
        assert_eq!(installed_version("lib@acme", &installed).as_deref(), Some("2.0.0"));
        let none = HashSet::new();
        assert_eq!(installed_ranges("core@acme", &installed, &none), (vec!["^2.0.0".to_string(), ">=1.0.0".to_string()], vec!["app@acme".to_string(), "tool@acme".to_string()]));
        assert_eq!(installed_ranges("core@acme", &installed, &HashSet::from(["app@acme".to_string()])).0, [">=1.0.0"]);
        let mut forced: Vec<String> = force_included(&installed).into_iter().collect();
        forced.sort();
        assert_eq!(forced, ["core@acme", "gone@acme"]);
        assert_eq!(stated_range(&dir.join("app"), "app@acme", "core@acme").as_deref(), Some("^2.0.0"));
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(
            unsatisfied_text("Dependency", "core@acme", &["^2.0.0".into()], Some("1.4.0"), Some(Some("claude plugin update core@acme".into()))),
            "Dependency \"core@acme\" is installed at 1.4.0, which does not satisfy: ^2.0.0. To look for a version in range, run `claude plugin update core@acme`"
        );
        assert_eq!(
            unsatisfied_text("Dependency", "core@acme", &["^2.0.0".into()], None, None),
            "Dependency \"core@acme\" is installed at an unknown version, which does not satisfy: ^2.0.0"
        );
        assert_eq!(no_tag_text("Plugin", "core@acme", "^9.0.0"), "Plugin \"core@acme\" has no git tag satisfying ^9.0.0");
    }

    #[test]
    fn the_loader_turns_off_a_plugin_whose_dependency_is_outside_its_range() {
        let dir = std::env::temp_dir().join(format!("claude-dep-pins-load-{}", uuid::Uuid::new_v4()));
        let app = folder(&dir, "app", json!({ "name": "app", "dependencies": [{ "name": "core", "version": "^2.0.0" }] }));
        let load = |core_version: &str| {
            let core = folder(&dir, &format!("core-{core_version}"), json!({ "name": "core", "version": core_version }));
            let enabled = vec![("app@pinsmarket".to_string(), app.clone()), ("core@pinsmarket".to_string(), core)];
            crate::skills::unmet_dependencies(&enabled, &HashSet::new())
        };
        let unmet = load("1.4.0");
        assert_eq!(unmet.len(), 1);
        assert_eq!((unmet[0].plugin.as_str(), unmet[0].dependency.as_str(), unmet[0].not_found), ("app@pinsmarket", "core@pinsmarket", false));
        assert_eq!(unmet[0].version, Some(("^2.0.0".to_string(), Some("1.4.0".to_string()))));
        assert_eq!(unmet[0].message(), "Requires \"core@pinsmarket\" ^2.0.0, installed 1.4.0");
        assert!(load("2.3.0").is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }
}
