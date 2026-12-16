use super::*;

#[derive(Clone, Debug)]
pub(crate) struct Older {
    pub version: String,
    pub rejected: Option<String>,
    pub range: String,
}

pub(crate) fn older_note(older: &Older, dependency: Option<&str>) -> String {
    let installed = match dependency {
        Some(name) => format!("\"{}\" {}", display_text(name, 120), older.version),
        None => older.version.clone(),
    };
    let rejected = older.rejected.as_deref().map_or_else(|| "The marketplace's version".to_string(), |version| display_text(version, 100));
    format!("Installed {installed}, the newest that works on your version. {rejected} needs Claude Code {}", display_text(&older.range, 100))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Miss {
    pub range: String,
    pub newer: bool,
}

impl Miss {
    pub(crate) fn text(&self) -> String {
        format!("needs Claude Code {}, this is {}", display_text(&self.range, 100), config::VERSION)
    }

    pub(crate) fn hint(&self) -> &'static str {
        if self.newer { "Run `claude update`" } else { "A newer version of the plugin may fit" }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Stated {
    Fits,
    Unreadable(Option<String>),
    Outside(Miss),
}

pub(crate) fn judge(stated: &Value) -> Stated {
    match engines::check(stated) {
        None => Stated::Unreadable(stated.as_str().map(str::to_string)),
        Some((true, _)) => Stated::Fits,
        Some((false, newer)) => Stated::Outside(Miss { range: stated.as_str().unwrap_or_default().to_string(), newer }),
    }
}

pub(crate) fn miss(stated: &Value) -> Option<Miss> {
    match judge(stated) {
        Stated::Outside(miss) => Some(miss),
        _ => None,
    }
}

pub(crate) fn manifest_range(manifest: &Value) -> Option<&Value> {
    manifest.get("engines").filter(|engines| engines.is_object())?.get("claude-code")
}

pub(crate) fn load_note(stated: &Value, from_folder: bool) -> Option<(&'static str, String)> {
    match judge(stated) {
        Stated::Fits => None,
        Stated::Unreadable(None) => Some(("engine-range-invalid", "Its Claude Code range isn't text, so it's ignored".into())),
        Stated::Unreadable(Some(text)) => Some(("engine-range-invalid", format!("Its Claude Code range \"{}\" isn't a version range, so it's ignored", display_text(&text, 100)))),
        Stated::Outside(miss) if from_folder => Some(("engine-range-exempt", format!("It {}. It loads anyway, because it's read from a local folder", miss.text()))),
        Stated::Outside(_) => None,
    }
}

pub(crate) fn load_note_guidance(kind: &str) -> &'static str {
    if kind == "engine-range-invalid" {
        "If you maintain this plugin, set engines[\"claude-code\"] to a range such as \">=2.1.0\""
    } else {
        "With this range, an installed copy would not load here"
    }
}

pub(crate) fn not_loaded(name: &str, miss: &Miss) -> String {
    format!("Plugin \"{}\" not loaded: {}. {}", display_text(name, 120), miss.text(), miss.hint())
}

pub(crate) fn engine_warnings(cwd: &Path) -> Vec<Value> {
    let enabled = crate::skills::enabled_plugins(cwd);
    let mut warnings = Vec::new();
    for (_, root, id) in crate::skills::inline_entries().filter_map(std::result::Result::ok) {
        let manifest = optional_manifest(&root).unwrap_or(Value::Null);
        let on = match enabled.get(&id) {
            Some(value) => value == &Value::Bool(true),
            None => manifest.get("defaultEnabled") != Some(&Value::Bool(false)),
        };
        let note = manifest_range(&manifest).filter(|_| on).and_then(|stated| load_note(stated, !inline::downloaded(&root)));
        warnings.extend(note.map(|(kind, message)| json!({"plugin": id, "type": kind, "message": message})));
    }
    for plugin in crate::skills::skills_dir_lane(cwd).plugins.iter().filter(|plugin| plugin.enabled) {
        let note = manifest_range(&plugin.manifest).and_then(|stated| load_note(stated, true));
        warnings.extend(note.map(|(kind, message)| json!({"plugin": plugin.id(), "type": kind, "message": message})));
    }
    warnings
}

pub(super) fn refusal(name: &str, value: &Value) -> Option<(String, &'static str)> {
    let miss = miss(value)?;
    Some((format!("\"{}\" was not installed: it {}. {}.", display_text(name, 120), miss.text(), miss.hint()), "engine_range"))
}

pub(super) fn range(folder: &Path, entry: &Value, manifest: &Value) -> Option<Value> {
    const FIELD: &str = "/engines/claude-code";
    if let Some(r) = manifest.pointer(FIELD) { return Some(r.clone()); }
    if entry["source"]["source"] == "npm" {
        if let Some(r) = read_object(&folder.join("package.json")).get("engines").and_then(|e| e.get("claude-code")) { return Some(r.clone()); }
    }
    entry.pointer(FIELD).cloned()
}

pub(crate) fn cached_error(id: &str, root: &Path) -> Option<Value> {
    let miss = cached_miss(id, root, &mut InstallCatalogs::default())?;
    Some(json!({"plugin":id,"type":"engine-range-unsatisfied","message":not_loaded(plugin_name(id), &miss)}))
}

pub(crate) fn cached_miss(id: &str, root: &Path, catalogs: &mut InstallCatalogs) -> Option<Miss> {
    let manifest = read_manifest(root).ok()?.unwrap_or(Value::Null);
    let npm;
    let entry = match catalogs.lookup(id) {
        Some((known, entry)) if entry["source"].is_string() && in_place(known) => return None,
        Some((_, entry)) => entry,
        None if crate::plugin_npm::is_plugin_id(id) => {
            npm = json!({"source":{"source":"npm"}});
            &npm
        }
        None => &Value::Null,
    };
    miss(&range(root, entry, &manifest)?)
}

pub(crate) fn engine_errors(cwd: &Path) -> Vec<Value> {
    engine_misses(cwd).into_iter().map(|(id, miss)| {
        json!({"plugin": id, "type": "engine-range-unsatisfied", "message": not_loaded(plugin_name(&id), &miss)})
    }).collect()
}

pub(crate) fn engine_misses(cwd: &Path) -> Vec<(String, Miss)> {
    engine_misses_in(&crate::skills::enabled_plugins(cwd), &read_installed())
}

fn engine_misses_in(enabled: &Map<String, Value>, installed: &Map<String, Value>) -> Vec<(String, Miss)> {
    let mut misses = Vec::new();
    let mut catalogs = InstallCatalogs::default();
    for (id, on) in enabled {
        if on != &Value::Bool(true) || catalogs.ignored(id) {
            continue;
        }
        let Some(records) = installed.get(id).and_then(Value::as_array) else { continue };
        let miss = records.iter().filter(|record| !super::install_join::held(id, record)).find_map(|record| {
            let root = catalogs.load_root(id, Path::new(record.get("installPath")?.as_str()?));
            cached_miss(id, &root, &mut catalogs)
        });
        misses.extend(miss.map(|miss| (id.clone(), miss)));
    }
    misses
}

pub(crate) fn npm_refusal(name: &str, root: &Path) -> Option<(String,&'static str)> {
    let manifest = optional_manifest(root).ok()?;
    refusal(name, &range(root,&json!({"source":{"source":"npm"}}),&manifest)?)
}

pub(crate) fn npm_range_text(root: &Path) -> Option<String> {
    let manifest = optional_manifest(root).ok()?;
    range(root, &json!({"source":{"source":"npm"}}), &manifest)?.as_str().map(str::to_string)
}

pub(crate) fn older_npm(name: &str, spec: Option<&str>, registry: Option<&str>, work: &Path, below: &str) -> Vec<String> {
    if spec.is_some_and(|s| engines::compare_range(s,below).is_none()) { return Vec::new(); }
    let mut source = json!({"source":"npm","package":name});
    if let Some(registry) = registry { source["registry"] = json!(registry); }
    let mut versions: Vec<_> = candidates(name,&source,work).into_iter().flatten().map(|(v,_)| v).filter(|v|
        !v.contains(['-','+']) && crate::updater::Version::parse(v).is_some_and(|p| p.to_string() == *v)
        && crate::updater::order(v,below).is_lt() && spec.is_none_or(|s| engines::compare_range(s,v).is_some_and(|(fits,_)| fits))).collect();
    versions.sort_by(|a,b| crate::updater::order(b,a)); versions.truncate(5); versions
}

fn selectable_source(entry: &Value, market: &Value) -> Option<Value> {
    let source = &entry["source"];
    if let Some(relative) = source.as_str() {
        let origin = Source::from_json(market.get("source")?)?;
        let (url, reference) = origin.clone_url()?;
        if reference.is_some() { return None; }
        return Some(if matches!(relative, "." | "./") { json!({"source":"url", "url":url}) }
            else { json!({"source":"git-subdir", "url":url, "path":relative.strip_prefix("./")?}) });
    }
    match source["source"].as_str()? {
        "npm" if source.get("version").is_none_or(|s| s.as_str().and_then(|s| engines::compare_range(s, config::VERSION)).is_some()) => Some(source.clone()),
        "github"|"url"|"git-subdir" if source.get("sha").is_none() && source.get("ref").is_none() => Some(source.clone()),
        _ => None,
    }
}

fn candidates(name: &str, source: &Value, work: &Path) -> Option<Vec<(String, Option<String>)>> {
    if source["source"] == "npm" {
        let package = source["package"].as_str()?;
        let versions = crate::plugin_npm::versions(package, source["registry"].as_str(), work).ok()?;
        return Some(versions.into_iter().map(|v| (v,None)).collect());
    }
    let url = match source["source"].as_str()? {
        "github" => github_url(source["repo"].as_str()?),
        _ => { let url = source["url"].as_str()?; if github_shorthand(url) { github_url(url) } else { checked_git_url(url).ok()? } },
    };
    let run = git_env::ls_remote(&url, &["--tags"], &[], Some(Duration::from_secs(30))).ok()?;
    if run.timed_out || !run.output.status.success() { return None; }
    let out = run.output;
    let prefix = format!("refs/tags/{name}--v");
    let mut versions = HashMap::new();
    for line in std::str::from_utf8(&out.stdout).ok()?.lines() {
        let Some((sha, tag)) = line.split_once('\t') else { continue };
        let Some(tag) = tag.strip_prefix(&prefix) else { continue };
        if sha.len() != 40 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) { continue; }
        if let Some(v) = tag.strip_suffix("^{}") { versions.insert(v.to_owned(), Some(sha.to_owned())); }
        else { versions.entry(tag.to_owned()).or_insert_with(|| Some(sha.to_owned())); }
    }
    Some(versions.into_iter().collect())
}

pub(super) fn choose(original: Resolved) -> std::result::Result<Resolved, (String, &'static str)> {
    let manifest = optional_manifest(&original.folder).map_err(|e| (e,"invalid_entry"))?;
    let Some(range) = range(&original.folder, &original.entry, &manifest) else { return Ok(original); };
    let Some(failure) = refusal(&original.name, &range) else { return Ok(original); };
    if original.entry["source"].is_string() && in_place(&original.known_entry) { return Ok(original); }
    let below = manifest["version"].as_str().or(original.entry["version"].as_str()).map(str::to_string);
    older(original, &range, below.as_deref(), None, None).ok_or(failure)
}

fn older(original: Resolved, range: &Value, below: Option<&str>, above: Option<&str>, within: Option<&str>) -> Option<Resolved> {
    let source = selectable_source(&original.entry, &original.known_entry).filter(|_| original.market != DIRECTORY)?;
    // The npm lane's already checked private work directory (never run npm in a plugin checkout).
    let work = original.fetched.as_deref().unwrap_or(&original.folder);
    let candidates = older_candidates(candidates(&original.name, &source, work)?, &source, below, above, within);
    for (version,sha) in candidates.into_iter().take(5) {
        let mut pinned = source.clone();
        if let Some(sha) = &sha { pinned["sha"] = json!(sha); } else { pinned["version"] = json!(version); }
        let Ok(files) = fetch_plugin(&original.entry, &pinned, &format!("{}@{}",original.name,original.market)) else { continue };
        let mut entry = original.entry.clone();
        entry["source"] = pinned;
        entry["version"] = json!(version);
        // A catalog range describes the catalog's version, not this older tag.
        if let Some(fields) = entry.as_object_mut() { fields.shift_remove("engines"); }
        let older = Older { version: version.clone(), rejected: below.map(str::to_string), range: range.as_str().unwrap_or_default().to_string() };
        let candidate = Resolved { name: original.name.clone(), market: original.market.clone(), known_entry: original.known_entry.clone(), entry, folder: files.folder, fetched: Some(files.temp), commit: sha, content_sha256: files.content_sha256, producer: None, older: Some(older), pinned: None };
        let Ok(manifest) = read_manifest(&candidate.folder) else { continue };
        if manifest.is_none() && candidate.commit.is_some() { continue; }
        let manifest = manifest.unwrap_or(Value::Null);
        if manifest["version"].as_str().is_some_and(|v| v.trim_start_matches('v') != version) { continue; }
        if self::range(&candidate.folder, &candidate.entry, &manifest).is_some_and(|r| matches!(engines::check(&r), Some((false,_)))) { continue; }
        return Some(candidate);
    }
    None
}

fn older_candidates(mut candidates: Vec<(String, Option<String>)>, source: &Value, below: Option<&str>, above: Option<&str>, within: Option<&str>) -> Vec<(String, Option<String>)> {
    let fits = |range: &str, version: &str| engines::compare_range(range, version).is_some_and(|(fits, _)| fits);
    candidates.retain(|(v, _)| !v.contains(['-', '+']) && crate::updater::Version::parse(v).is_some_and(|parsed| parsed.to_string() == *v)
        && below.is_none_or(|old| crate::updater::order(v, old).is_lt()) && above.is_none_or(|floor| crate::updater::order(v, floor).is_gt())
        && source["version"].as_str().is_none_or(|r| fits(r, v))
        && within.is_none_or(|range| fits(range, v)));
    candidates.sort_by(|a, b| crate::updater::order(&b.0, &a.0));
    candidates
}

pub(crate) struct Pins<'a> {
    pub sha: bool,
    pub within: &'a str,
}

pub(super) fn pinned_tag(resolved: &Resolved, range: &str) -> Option<(String, Option<String>)> {
    let source = selectable_source(&resolved.entry, &resolved.known_entry).filter(|source| source["source"] != "npm")?;
    let tags = candidates(&resolved.name, &source, &resolved.folder)?;
    tags.into_iter()
        .filter(|(version, _)| crate::updater::Version::parse(version).is_some() && engines::compare_range(range, version).is_some_and(|(fits, _)| fits))
        .max_by(|a, b| crate::updater::order(&a.0, &b.0))
}

pub(super) fn has_tag_source(resolved: &Resolved) -> bool {
    selectable_source(&resolved.entry, &resolved.known_entry).is_some_and(|source| source["source"] != "npm")
}

pub(super) fn fetch_tag(resolved: &Resolved, version: &str, sha: Option<&str>) -> std::result::Result<Resolved, (String, &'static str)> {
    let mut pinned = selectable_source(&resolved.entry, &resolved.known_entry).ok_or_else(|| (format!("Plugin \"{}\" has no git source to fetch tag {version} from", resolved.name), "update_failed"))?;
    match sha {
        Some(sha) => pinned["sha"] = json!(sha),
        None => pinned["ref"] = json!(format!("{}--v{version}", resolved.name)),
    }
    let files = fetch_plugin(&resolved.entry, &pinned, &format!("{}@{}", resolved.name, resolved.market))?;
    let mut entry = resolved.entry.clone();
    entry["source"] = pinned;
    entry["version"] = json!(version);
    Ok(Resolved {
        name: resolved.name.clone(),
        market: resolved.market.clone(),
        known_entry: resolved.known_entry.clone(),
        entry,
        folder: files.folder,
        fetched: Some(files.temp),
        commit: sha.map(str::to_string),
        content_sha256: files.content_sha256,
        producer: None,
        older: None,
        pinned: Some(version.to_string()),
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Hold {
    pub listed: Option<String>,
    pub miss: Miss,
}

pub(super) enum UpdatePick {
    Listed(Resolved),
    Older(Resolved, Hold),
    Stays(String, Hold),
}

pub(crate) fn same_release(entry: &Value, record: &Value) -> bool {
    let version = record.get("version").and_then(Value::as_str);
    if version.is_some() && entry.get("version").and_then(Value::as_str) == version {
        return true;
    }
    let source = &entry["source"];
    if !source.is_object() {
        return false;
    }
    let by_version = version.is_some_and(|version| match source["source"].as_str() {
        Some("npm") => source["version"].as_str() == Some(version),
        Some("archive") => source["sha256"].as_str().is_some_and(|sha| sha.to_lowercase().chars().take(12).collect::<String>() == version),
        _ => false,
    });
    by_version || source.get("sha").and_then(Value::as_str).is_some_and(|sha| record.get("gitCommitSha").and_then(Value::as_str) == Some(sha))
}

pub(super) fn in_place_note(resolved: &Resolved) -> Option<String> {
    let manifest = optional_manifest(&resolved.folder).unwrap_or(Value::Null);
    let found = self::range(&resolved.folder, &resolved.entry, &manifest).as_ref().and_then(miss)?;
    Some(format!("Note: \"{}\" {}, but loads anyway because it's read from a local folder", display_text(&resolved.name, 120), found.text()))
}

pub(super) fn read_in_place(resolved: &Resolved) -> bool {
    resolved.entry["source"].is_string() && in_place(&resolved.known_entry)
}

pub(super) fn update_pick(resolved: Resolved, old: &str, record: &Value, pins: &Pins<'_>) -> UpdatePick {
    if read_in_place(&resolved) {
        return UpdatePick::Listed(resolved);
    }
    let listed_version = resolved.entry["version"].as_str().map(str::to_string);
    let same = same_release(&resolved.entry, record);
    let catalog_range = resolved.entry.pointer("/engines/claude-code").filter(|_| !same).cloned();
    let (range, listed) = match catalog_range.filter(|range| miss(range).is_some()) {
        Some(range) => (range, newer_listing(listed_version, old)),
        None => {
            let manifest = optional_manifest(&resolved.folder).unwrap_or(Value::Null);
            let entry = if resolved.entry["source"].is_string() && same { &Value::Null } else { &resolved.entry };
            let Some(range) = self::range(&resolved.folder, entry, &manifest).filter(|range| miss(range).is_some()) else {
                return UpdatePick::Listed(resolved);
            };
            (range, Some(plugin_version(&resolved)).filter(|version| version != "unknown"))
        }
    };
    let Some(found) = miss(&range) else { return UpdatePick::Listed(resolved) };
    let hold = Hold { listed, miss: found };
    let stays = |name: &str, hold: Hold| UpdatePick::Stays(skipped(name, old, &hold), hold);
    let name = resolved.name.clone();
    if crate::updater::Version::parse(old).is_none() || pins.sha {
        return stays(&name, hold);
    }
    let within = (pins.within != "*").then_some(pins.within);
    match older(resolved, &range, hold.listed.as_deref(), Some(old), within) {
        Some(candidate) => UpdatePick::Older(candidate, hold),
        None => stays(&name, hold),
    }
}

pub(crate) fn newer_listing(listed: Option<String>, old: &str) -> Option<String> {
    let old = crate::updater::Version::parse(old)?;
    listed.filter(|listed| crate::updater::Version::parse(listed).is_some_and(|listed| listed.order(&old).is_gt()))
}

pub(crate) fn skipped(name: &str, old: &str, hold: &Hold) -> String {
    let stays = if old == "unknown" { "stays as it is".to_string() } else { format!("stays at {}", display_text(old, 100)) };
    let listed = hold.listed.as_deref().map_or_else(|| "The marketplace's version".to_string(), |listed| format!("Version {}", display_text(listed, 100)));
    format!("Skipped \u{2014} {} {stays}. {listed} {}. {}.", display_text(name, 120), hold.miss.text(), hold.miss.hint())
}

pub(crate) fn newest_that_works(hold: &Hold) -> String {
    let listed = hold.listed.as_deref().map_or_else(|| "the marketplace's version".to_string(), |listed| display_text(listed, 100));
    format!(" It's the newest that works on your version: {listed} {}.", hold.miss.text())
}

pub(crate) fn held_message(held_at: Option<&str>, hold: &Hold) -> String {
    let at = held_at.map_or_else(String::new, |version| format!(" at {}", display_text(version, 100)));
    let listed = hold.listed.as_deref().map_or_else(|| "the marketplace's version".to_string(), |listed| display_text(listed, 100));
    format!("Autoupdate held{at} \u{2014} {listed} {}", hold.miss.text())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_enabled_plugin_outside_its_range_is_an_init_error() {
        let dir = std::env::temp_dir().join(format!("claude-engine-errors-{}", uuid::Uuid::new_v4()));
        let plugin = |name: &str, range: &str| {
            let root = dir.join(name);
            std::fs::create_dir_all(root.join(".claude-plugin")).unwrap();
            std::fs::write(root.join(".claude-plugin/plugin.json"), json!({"name": name, "engines": {"claude-code": range}}).to_string()).unwrap();
            json!([{"scope": "user", "installPath": root}])
        };
        let mut installed = Map::new();
        installed.insert("future@engine-market-test".into(), plugin("future", ">=999.0.0"));
        installed.insert("fits@engine-market-test".into(), plugin("fits", ">=1.0.0"));
        installed.insert("off@engine-market-test".into(), plugin("off", ">=999.0.0"));
        let enabled: Map<String, Value> = [
            ("future@engine-market-test", json!(true)),
            ("fits@engine-market-test", json!(true)),
            ("off@engine-market-test", json!(false)),
            ("missing@engine-market-test", json!(true)),
        ]
        .into_iter()
        .map(|(id, on)| (id.to_string(), on))
        .collect();
        let misses = engine_misses_in(&enabled, &installed);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(misses.len(), 1, "{misses:?}");
        let (id, miss) = &misses[0];
        assert_eq!(id, "future@engine-market-test");
        assert_eq!(
            not_loaded(plugin_name(id), miss),
            format!("Plugin \"future\" not loaded: needs Claude Code >=999.0.0, this is {}. Run `claude update`", config::VERSION)
        );
    }

    #[test]
    fn a_folder_plugin_range_note_says_why_it_is_ignored_or_still_loads() {
        assert_eq!(load_note(&json!(">=1.0.0"), true), None);
        assert_eq!(load_note(&json!(null), true), Some(("engine-range-invalid", "Its Claude Code range isn't text, so it's ignored".into())));
        assert_eq!(
            load_note(&json!("one point oh"), false),
            Some(("engine-range-invalid", "Its Claude Code range \"one point oh\" isn't a version range, so it's ignored".into()))
        );
        assert_eq!(
            load_note(&json!("<1.0.0"), true),
            Some(("engine-range-exempt", format!("It needs Claude Code <1.0.0, this is {}. It loads anyway, because it's read from a local folder", config::VERSION)))
        );
        assert_eq!(load_note(&json!("<1.0.0"), false), None);
        assert_eq!(manifest_range(&json!({"engines": ["claude-code"]})), None);
        assert_eq!(manifest_range(&json!({"engines": {"claude-code": null}})), Some(&Value::Null));
    }

    #[test]
    fn an_update_whose_listed_version_needs_a_newer_release_stays_put() {
        let resolved = |entry: Value| Resolved {
            name: "tool".into(),
            market: "engine-market-test".into(),
            known_entry: json!({}),
            entry,
            folder: std::env::temp_dir().join(format!("claude-engine-update-{}", uuid::Uuid::new_v4())),
            fetched: None,
            commit: None,
            content_sha256: None,
            producer: None,
            older: None,
            pinned: None,
        };
        let archive = json!({"source": "archive", "url": "https://example.invalid/tool.zip"});
        let listed = resolved(json!({"source": archive, "version": "2.0.0", "engines": {"claude-code": ">=999.0.0"}}));
        let free = Pins { sha: false, within: "*" };
        let UpdatePick::Stays(message, hold) = update_pick(listed, "1.0.0", &json!({"version": "1.0.0"}), &free) else { panic!("expected a skip") };
        assert_eq!(message, format!("Skipped \u{2014} tool stays at 1.0.0. Version 2.0.0 needs Claude Code >=999.0.0, this is {}. Run `claude update`.", config::VERSION));
        assert_eq!(
            held_message(Some("1.0.0"), &hold),
            format!("Autoupdate held at 1.0.0 \u{2014} 2.0.0 needs Claude Code >=999.0.0, this is {}", config::VERSION)
        );
        let older = resolved(json!({"source": archive, "version": "0.9.0", "engines": {"claude-code": "<1.0.0"}}));
        let UpdatePick::Stays(message, _) = update_pick(older, "unknown", &json!({}), &free) else { panic!("expected a skip") };
        assert_eq!(message, format!("Skipped \u{2014} tool stays as it is. The marketplace's version needs Claude Code <1.0.0, this is {}. A newer version of the plugin may fit.", config::VERSION));
        let fits = resolved(json!({"source": archive, "version": "2.0.0", "engines": {"claude-code": ">=1.0.0"}}));
        assert!(matches!(update_pick(fits, "1.0.0", &json!({"version": "1.0.0"}), &free), UpdatePick::Listed(_)));
        assert_eq!(
            newest_that_works(&Hold { listed: Some("2.0.0".into()), miss: Miss { range: ">=999.0.0".into(), newer: true } }),
            format!(" It's the newest that works on your version: 2.0.0 needs Claude Code >=999.0.0, this is {}.", config::VERSION)
        );
    }

    #[test]
    fn an_older_version_is_looked_for_between_the_install_and_the_listing_within_the_pins() {
        let tags = || vec![("1.0.0".to_string(), None), ("1.2.0".to_string(), None), ("1.5.0".to_string(), None), ("2.0.0-beta".to_string(), None), ("1.9.0".to_string(), None), ("2.1.0".to_string(), None)];
        let source = json!({"source": "github", "repo": "acme/tool"});
        let versions = |within: Option<&str>| older_candidates(tags(), &source, Some("2.1.0"), Some("1.0.0"), within).into_iter().map(|(version, _)| version).collect::<Vec<_>>();
        assert_eq!(versions(None), ["1.9.0", "1.5.0", "1.2.0"]);
        assert_eq!(versions(Some("<1.5.0")), ["1.2.0"]);
        let resolved = Resolved {
            name: "tool".into(),
            market: "engine-market-test".into(),
            known_entry: json!({}),
            entry: json!({"source": source, "version": "2.1.0", "engines": {"claude-code": ">=999.0.0"}}),
            folder: std::env::temp_dir().join(format!("claude-engine-pinned-{}", uuid::Uuid::new_v4())),
            fetched: None,
            commit: None,
            content_sha256: None,
            producer: None,
            older: None,
            pinned: None,
        };
        let UpdatePick::Stays(message, _) = update_pick(resolved, "1.0.0", &json!({"version": "1.0.0"}), &Pins { sha: true, within: "*" }) else { panic!("expected a skip") };
        assert!(message.starts_with("Skipped \u{2014} tool stays at 1.0.0."), "{message}");
    }

    #[test]
    fn the_catalog_range_skips_an_install_of_the_listed_release() {
        let npm = json!({"source": {"source": "npm", "package": "tool", "version": "1.2.0"}, "version": "9.9.9"});
        assert!(same_release(&npm, &json!({"version": "1.2.0"})));
        assert!(!same_release(&npm, &json!({"version": "1.1.0"})));
        let archive = json!({"source": {"source": "archive", "url": "https://example.invalid/t.zip", "sha256": "ABCDEF0123456789FFFF"}});
        assert!(same_release(&archive, &json!({"version": "abcdef012345"})));
        assert!(!same_release(&archive, &json!({})));
        let git = json!({"source": {"source": "github", "repo": "o/r", "sha": "0123abc"}});
        assert!(same_release(&git, &json!({"gitCommitSha": "0123abc"})));
        assert!(!same_release(&json!({"source": "./tool"}), &json!({"gitCommitSha": "0123abc"})));
        assert!(same_release(&json!({"source": "./tool", "version": "1.0.0"}), &json!({"version": "1.0.0"})));
    }

    #[test]
    fn a_plugin_read_in_place_notes_its_missed_range() {
        let folder = std::env::temp_dir().join(format!("claude-engine-in-place-{}", uuid::Uuid::new_v4()));
        let resolved = |range: &str| Resolved {
            name: "tool".into(),
            market: "local".into(),
            known_entry: json!({"source": {"source": "directory", "path": "/tmp/market"}}),
            entry: json!({"source": "./tool", "engines": {"claude-code": range}}),
            folder: folder.clone(),
            fetched: None,
            commit: None,
            content_sha256: None,
            producer: None,
            older: None,
            pinned: None,
        };
        assert!(read_in_place(&resolved("<1.0.0")));
        assert_eq!(
            in_place_note(&resolved("<1.0.0")),
            Some(format!("Note: \"tool\" needs Claude Code <1.0.0, this is {}, but loads anyway because it's read from a local folder", config::VERSION))
        );
        assert_eq!(in_place_note(&resolved(">=1.0.0")), None);
        assert!(matches!(update_pick(resolved("<1.0.0"), "1.0.0", &json!({"version": "1.0.0"}), &Pins { sha: false, within: "*" }), UpdatePick::Listed(_)));
    }
}
