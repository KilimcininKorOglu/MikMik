use super::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MarketplaceStatus {
    pub name: String,
    pub status: &'static str,
    pub error: Option<String>,
}

static STATUS: std::sync::Mutex<Vec<MarketplaceStatus>> = std::sync::Mutex::new(Vec::new());

pub(crate) fn marketplace_status() -> Vec<MarketplaceStatus> {
    STATUS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
}

fn set_pending(names: &[String]) {
    *STATUS.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
        names.iter().map(|name| MarketplaceStatus { name: name.clone(), status: "pending", error: None }).collect();
}

fn set_status(name: &str, status: &'static str, error: Option<String>) {
    for entry in STATUS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter_mut().filter(|entry| entry.name == name) {
        entry.status = status;
        entry.error = error.clone();
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Outcome {
    pub installed: Vec<String>,
    pub updated: Vec<String>,
    pub failed: Vec<(String, String)>,
    pub up_to_date: Vec<String>,
    pub skipped: Vec<String>,
}

#[derive(Debug, Default, PartialEq)]
struct Diff {
    missing: Vec<String>,
    source_changed: Vec<(String, Value)>,
    up_to_date: Vec<String>,
}

pub(super) fn declared() -> Map<String, Value> {
    let trusted = config::persisted_project_trust(&cwd());
    let repo = |source: &str| matches!(source, "projectSettings" | "localSettings");
    let mut enabled = config::add_dir_plugins::enabled_plugins();
    for (source, value) in config::setting_by_source("enabledPlugins") {
        if trusted || !repo(&source) {
            enabled.extend(value.as_object().cloned().unwrap_or_default());
        }
    }
    let mut merged = Map::new();
    let official = crate::official_marketplace::NAME;
    if enabled.iter().any(|(id, on)| js_truthy(on) && id.rsplit_once('@').is_some_and(|(_, market)| market == official)) {
        merged.insert(official.into(), json!({"source": {"source": "github", "repo": "anthropics/claude-plugins-official"}, "sourceIsFallback": true}));
    }
    if trusted {
        let expand = crate::flags::on("tengu_wild_pike");
        for (name, mut entry) in config::add_dir_plugins::marketplaces() {
            if let Some(source) = entry.get_mut("source").filter(|_| expand) {
                expand_home(source);
            }
            merged.insert(name, entry);
        }
    }
    for (source, value) in config::setting_by_source("extraKnownMarketplaces") {
        if !trusted && repo(&source) {
            continue;
        }
        for (name, entry) in value.as_object().into_iter().flatten() {
            let mut entry = entry.clone();
            if let Some(source) = entry.get_mut("source") {
                expand_home(source);
            }
            merged.insert(name.clone(), entry);
        }
    }
    merged
}

fn js_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(on) => *on,
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0 && !number.is_nan()),
        Value::String(text) => !text.is_empty(),
        _ => true,
    }
}

pub(super) fn local(source: &Value) -> bool {
    matches!(source.get("source").and_then(Value::as_str), Some("directory" | "file"))
}

pub(super) fn local_path(source: &Value) -> Option<&str> {
    local(source).then(|| source.get("path").and_then(Value::as_str)).flatten()
}

pub(super) fn expand_home(source: &mut Value) {
    let Some(path) = local_path(source) else { return };
    if path != "~" && !path.starts_with("~/") {
        return;
    }
    let home = crate::platform::home_dir().unwrap_or_default();
    let expanded = format!("{}{}", home.display(), &path[1..]);
    source["path"] = json!(expanded);
}

fn tilde_refused(source: &Value) -> bool {
    local_path(source).is_some_and(|path| path.starts_with('~')) && crate::flags::on("tengu_wild_pike")
}

fn resolve(source: &Value, root: &Path) -> Value {
    match local_path(source) {
        Some(path) if !Path::new(path).is_absolute() && !tilde_refused(source) => {
            let mut resolved = source.clone();
            resolved["path"] = json!(config::normalize_lexically(&root.join(path)).display().to_string());
            resolved
        }
        _ => source.clone(),
    }
}

pub(super) fn same_source(declared: &Value, materialized: &Value) -> bool {
    if declared == materialized {
        return true;
    }
    if materialized.get("source").and_then(Value::as_str) != Some("github") || declared.get("path") != materialized.get("path") {
        return false;
    }
    match (Source::from_json(declared), Source::from_json(materialized)) {
        (Some(declared), Some(materialized)) => declared.canonical() == materialized.canonical(),
        _ => false,
    }
}

fn diff(declared: &Map<String, Value>, known: &Map<String, Value>, root: &Path) -> Diff {
    let mut out = Diff::default();
    for (name, entry) in declared {
        let source = resolve(entry.get("source").unwrap_or(&Value::Null), root);
        match known.get(name) {
            None => out.missing.push(name.clone()),
            Some(_) if entry.get("sourceIsFallback").and_then(Value::as_bool) == Some(true) => out.up_to_date.push(name.clone()),
            Some(materialized) if !same_source(&source, materialized.get("source").unwrap_or(&Value::Null)) => {
                out.source_changed.push((name.clone(), source))
            }
            Some(_) => out.up_to_date.push(name.clone()),
        }
    }
    out
}

fn directory_auto_update_declared() -> bool {
    let mut entry = None;
    for (source, value) in config::setting_by_source("extraKnownMarketplaces") {
        if matches!(source.as_str(), "userSettings" | "flagSettings" | "policySettings") {
            if let Some(declared) = value.get(DIRECTORY) {
                entry = Some(declared.clone());
            }
        }
    }
    entry.is_some_and(|entry| entry.get("autoUpdate").is_some_and(|auto| !auto.is_null()))
}

fn reserved_spelling(name: &str) -> Option<&'static str> {
    let lower = name.to_lowercase();
    RESERVED_MARKETPLACES.into_iter().find(|reserved| *reserved != DIRECTORY && lower != *reserved && spells_reserved(name, reserved))
}

enum Refusal {
    Skip(String),
    Fail(String),
}

fn refusal(name: &str, source: &Value, update: bool) -> Option<Refusal> {
    if name == DIRECTORY && directory_auto_update_declared() {
        return Some(Refusal::Skip(format!(
            "[reconcile] '{name}' is the built-in {DIRECTORY_TITLE}'s name: a settings entry under it adds no marketplace. Only an autoUpdate from user settings, --settings and managed settings counts, and only while the Directory is turned on."
        )));
    }
    let spelled = reserved_spelling(name);
    if spells_reserved(name, DIRECTORY) || spelled.is_some() {
        let reserved = format!("\"{name}\" is a reserved marketplace name.");
        let why = match spelled {
            None | Some("claude-plugin-directory") => reserved,
            Some(spelled) if regex::Regex::new(r"^\w[\w.@-]*$").expect("valid regex").is_match(name) => {
                format!("\"{name}\" is another spelling of \"{spelled}\", a reserved marketplace name.")
            }
            Some(spelled) => format!(
                "This marketplace's name is another spelling of \"{spelled}\", a reserved marketplace name. It is not exactly the reserved name it appears to be."
            ),
        };
        return Some(Refusal::Fail(format!("{why} This marketplace was not added. Remove it from extraKnownMarketplaces in settings.")));
    }
    if claudeai_prefixed(name) {
        return Some(Refusal::Fail(format!(
            "not materialized: names starting with \"{CLAUDEAI_PREFIX}\" are reserved for marketplaces hosted on claude.ai \u{2014} rename the declaration"
        )));
    }
    if tilde_refused(source) {
        return Some(Refusal::Fail(format!(
            "{}: its path in extraKnownMarketplaces starts with \"~\", and only \"~/\" means your home folder. Write the full path, or put \"./\" in front for a folder in the project.",
            if update { "not updated" } else { "not added" }
        )));
    }
    None
}

fn materialize(source: &Value) -> std::result::Result<(), String> {
    let kind = source.get("source").and_then(Value::as_str).unwrap_or("");
    let parsed = match kind {
        "npm" => return Err("NPM marketplace sources not yet implemented".into()),
        "settings" => {
            let name = source.get("name").and_then(Value::as_str).unwrap_or("");
            if !safe_component(name) {
                return Err(format!("Marketplace name {} is not a plain directory name; refusing to cache it", serde_json::to_string(name).unwrap_or_default()));
            }
            let folder = plugins_dir().join("marketplaces").join(name);
            let manifest = json!({
                "name": name,
                "owner": source.get("owner").cloned().unwrap_or_else(|| json!({"name": "settings"})),
                "plugins": source.get("plugins").cloned().unwrap_or(Value::Null),
            });
            let file = folder.join(".claude-plugin").join("marketplace.json");
            std::fs::create_dir_all(folder.join(".claude-plugin")).and_then(|()| std::fs::write(&file, pretty(&manifest))).map_err(|error| format!("Failed to write marketplace manifest: {error}"))?;
            Source::Directory(folder.display().to_string())
        }
        _ => Source::from_json(source).ok_or_else(|| "Unsupported marketplace source type".to_string())?,
    };
    match add_source(parsed, Some(source.clone()), None, false, false) {
        Ok(_) => Ok(()),
        Err(AddError::Source(message) | AddError::Failed(message) | AddError::Collision(message)) => Err(message),
        Err(AddError::Scope(scope)) => Err(format!("Invalid scope '{scope}'")),
    }
}

pub(crate) fn reconcile(mut progress: impl FnMut(&str, &'static str, Option<&str>)) -> Outcome {
    let declared = declared();
    let mut outcome = Outcome::default();
    if declared.is_empty() {
        return outcome;
    }
    let known = match load_object(&known_path()) {
        Ok((_, known)) => hosted::with_hosted(known),
        Err(error) => {
            crate::skills::debug_log_at("ERROR", &format!("reconciler: failed to load known_marketplaces.json, treating as empty: {error}"));
            Map::new()
        }
    };
    let split = diff(&declared, &known, &cwd());
    let root = cwd();
    let candidates: Vec<(String, Value, bool)> = split
        .missing
        .iter()
        .map(|name| (name.clone(), resolve(declared[name].get("source").unwrap_or(&Value::Null), &root), false))
        .chain(split.source_changed.iter().map(|(name, source)| (name.clone(), source.clone(), true)))
        .collect();
    let mut pending = Vec::new();
    for (name, source, update) in candidates {
        match refusal(&name, &source, update) {
            Some(Refusal::Skip(note)) => {
                debug_note(&note);
                outcome.skipped.push(name);
                continue;
            }
            Some(Refusal::Fail(message)) => {
                crate::skills::debug_log_at("WARN", &format!("[reconcile] '{name}' {message}"));
                progress(&name, "failed", Some(&message));
                outcome.failed.push((name, message));
                continue;
            }
            None => {}
        }
        if update && local_path(&source).is_some_and(|path| !Path::new(path).exists()) {
            debug_note(&format!("[reconcile] '{name}' declared path does not exist; keeping materialized entry"));
            outcome.skipped.push(name);
            continue;
        }
        pending.push((name, source, update));
    }
    if !pending.is_empty() {
        let listed: Vec<String> = pending.iter().map(|(name, _, update)| format!("{name}({})", if *update { "update" } else { "install" })).collect();
        debug_note(&format!("[reconcile] {} marketplace(s): {}", pending.len(), listed.join(", ")));
        for (name, source, update) in pending {
            progress(&name, "installing", None);
            match materialize(&source) {
                Ok(()) => {
                    if update { outcome.updated.push(name.clone()) } else { outcome.installed.push(name.clone()) }
                    progress(&name, "installed", None);
                }
                Err(message) => {
                    progress(&name, "failed", Some(&message));
                    crate::skills::debug_log_at(
                        "ERROR",
                        &format!("[reconcile] failed to {} marketplace '{name}': {message}", if update { "update" } else { "install" }),
                    );
                    outcome.failed.push((name, message));
                }
            }
        }
    }
    super::autoupdate::sync_declared_auto_update();
    outcome.up_to_date = split.up_to_date;
    outcome
}

pub(crate) fn startup() {
    let outcome = startup_checks();
    managed_sync::marketplaces_ready(&outcome.failed);
}

fn startup_checks() -> Outcome {
    if crate::builtin_agents::print_mode() {
        debug_note("installPluginsForHeadless: starting");
        if sync_seeds() {
            clear_plugin_cache("headlessPluginInstall: seed marketplaces registered");
        }
        if declared().is_empty() {
            debug_note("installPluginsForHeadless: no marketplaces declared");
            return Outcome::default();
        }
        let outcome = reconcile(|name, status, error| match (status, error) {
            ("installed", _) => debug_note(&format!("installPluginsForHeadless: installed marketplace {name}")),
            ("failed", Some(error)) => debug_note(&format!("installPluginsForHeadless: failed to install marketplace {name}: {error}")),
            _ => {}
        });
        if !outcome.installed.is_empty() || !outcome.updated.is_empty() {
            clear_plugin_cache("headlessPluginInstall: marketplaces reconciled");
        }
        return outcome;
    }
    debug_note("performStartupChecks called");
    if !config::project_trusted(&cwd()) {
        debug_note("Trust not accepted for current directory - skipping plugin installations");
        return Outcome::default();
    }
    debug_note("Starting background plugin installations");
    if sync_seeds() {
        clear_plugin_cache("performStartupChecks: seed marketplaces changed");
    }
    debug_note("performBackgroundPluginInstallations called");
    let declared = declared();
    let known = load_object(&known_path()).map(|(_, known)| hosted::with_hosted(known)).unwrap_or_default();
    let split = diff(&declared, &known, &cwd());
    let pending: Vec<String> = split.missing.iter().cloned().chain(split.source_changed.iter().map(|(name, _)| name.clone())).collect();
    set_pending(&pending);
    if !pending.is_empty() {
        debug_note(&format!("Installing {} marketplace(s) in background", pending.len()));
    }
    let outcome = reconcile(|name, status, error| set_status(name, status, error.map(str::to_string)));
    let done: Vec<String> = outcome.installed.iter().chain(&outcome.updated).cloned().collect();
    let stale_refreshed = super::autoupdate::refresh_on_miss(&done);
    if !outcome.installed.is_empty() || !stale_refreshed.is_empty() {
        debug_note(&format!(
            "Auto-refreshing plugins (installed: {}, stale-refreshed: {}, missed at session start: 0, copy held out: false)",
            outcome.installed.len(),
            stale_refreshed.len()
        ));
        crate::listing_watch::invalidate();
    } else if !outcome.updated.is_empty() {
        clear_plugin_cache("performBackgroundPluginInstallations: marketplaces reconciled");
    }
    outcome
}

fn clear_plugin_cache(reason: &str) {
    debug_note(&format!("clearPluginCache: invalidating loadAllPlugins cache ({reason})"));
    crate::listing_watch::invalidate();
}

pub(super) fn seed_dirs() -> Vec<PathBuf> {
    let Some(seeds) = crate::runtime_env::var_os("CLAUDE_CODE_PLUGIN_SEED_DIR") else { return Vec::new() };
    std::env::split_paths(&seeds).filter(|dir| !dir.as_os_str().is_empty()).map(|dir| normalize(&cwd().join(dir))).collect()
}

fn seeded_marketplaces(seeds: &[PathBuf]) -> Vec<(String, Value)> {
    let managed: Map<String, Value> = config::setting_by_source("extraKnownMarketplaces")
        .into_iter()
        .filter(|(source, _)| source == "policySettings")
        .filter_map(|(_, value)| value.as_object().cloned())
        .flatten()
        .collect();
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for seed in seeds {
        let file = seed.join("known_marketplaces.json");
        let text = match std::fs::read_to_string(&file) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                crate::skills::debug_log_at("WARN", &format!("Failed to read seed known_marketplaces.json at {}: {error}", seed.display()));
                continue;
            }
        };
        let entries = match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(entries)) => entries,
            Ok(_) => {
                crate::skills::debug_log_at("WARN", &format!("Seed known_marketplaces.json invalid at {}: expected an object", seed.display()));
                continue;
            }
            Err(error) => {
                crate::skills::debug_log_at("WARN", &format!("Failed to read seed known_marketplaces.json at {}: {error}", seed.display()));
                continue;
            }
        };
        for (name, entry) in entries {
            if seen.contains(&name) {
                continue;
            }
            let folder = seed.join("marketplaces");
            let Some(location) = [folder.join(&name), folder.join(format!("{name}.json"))].into_iter().find(|path| path.exists()) else {
                crate::skills::debug_log_at("WARN", &format!("Seed marketplace '{name}' not found under {}/marketplaces/, skipping", seed.display()));
                continue;
            };
            let mut record = Map::new();
            if let Some(source) = entry.get("source") {
                record.insert("source".into(), source.clone());
            }
            record.insert("installLocation".into(), json!(location.display().to_string()));
            if let Some(updated) = entry.get("lastUpdated") {
                record.insert("lastUpdated".into(), updated.clone());
            }
            record.insert("autoUpdate".into(), json!(false));
            if managed.get(&name).and_then(|declared| declared.get("source")).is_some_and(|declared| Some(declared) != entry.get("source")) {
                continue;
            }
            seen.insert(name.clone());
            out.push((name, Value::Object(record)));
        }
    }
    out
}

pub(super) fn official_seed() -> Option<Value> {
    seeded_marketplaces(&seed_dirs()).into_iter().find_map(|(name, entry)| {
        (name == crate::official_marketplace::NAME && reserved_source_refusal(&name, &entry["source"]).is_none()).then_some(entry)
    })
}

fn sync_seeds() -> bool {
    let seeded = seeded_marketplaces(&seed_dirs());
    if seeded.is_empty() {
        return false;
    }
    let Ok((before, mut known)) = load_object(&known_path()) else { return false };
    let mut changed = 0;
    for (name, record) in seeded {
        if known.get(&name) == Some(&record) {
            continue;
        }
        known.insert(name, record);
        changed += 1;
    }
    if changed == 0 {
        return false;
    }
    let write = Staged { path: known_path(), before, after: pretty(&Value::Object(known)).into_bytes() };
    if let Err(error) = commit(&[write]) {
        crate::skills::debug_log_at("ERROR", &format!("Failed to write known_marketplaces.json: {error}"));
        return false;
    }
    debug_note(&format!("Synced {changed} marketplace(s) from seed dir(s)"));
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declared_names_claude_code_keeps_are_refused_with_the_reference_wording() {
        let source = json!({"source": "github", "repo": "someone/market"});
        let fail = |name: &str| match refusal(name, &source, false) {
            Some(Refusal::Fail(message)) => message,
            _ => panic!("{name} should be refused"),
        };
        assert_eq!(
            fail("claude.plugins.official"),
            "\"claude.plugins.official\" is another spelling of \"claude-plugins-official\", a reserved marketplace name. This marketplace was not added. Remove it from extraKnownMarketplaces in settings."
        );
        assert_eq!(
            fail("claude plugins official"),
            "This marketplace's name is another spelling of \"claude-plugins-official\", a reserved marketplace name. It is not exactly the reserved name it appears to be. This marketplace was not added. Remove it from extraKnownMarketplaces in settings."
        );
        assert_eq!(
            fail("anthropic plugin directory"),
            "\"anthropic plugin directory\" is a reserved marketplace name. This marketplace was not added. Remove it from extraKnownMarketplaces in settings."
        );
        assert_eq!(
            fail("claudeai-team"),
            "not materialized: names starting with \"claudeai-\" are reserved for marketplaces hosted on claude.ai \u{2014} rename the declaration"
        );
        assert!(refusal("team-tools", &source, false).is_none());
    }

    #[test]
    fn a_declared_path_under_another_users_home_is_refused() {
        let source = json!({"source": "directory", "path": "~alice/market"});
        match refusal("team-tools", &source, true) {
            Some(Refusal::Fail(message)) => assert_eq!(
                message,
                "not updated: its path in extraKnownMarketplaces starts with \"~\", and only \"~/\" means your home folder. Write the full path, or put \"./\" in front for a folder in the project."
            ),
            _ => panic!("a ~user path should be refused"),
        }
    }

    #[test]
    fn declarations_split_into_missing_changed_and_current() {
        let (root, market) = if cfg!(windows) { ("C:\\work\\project", "C:\\work\\project\\market") } else { ("/work/project", "/work/project/market") };
        let root = Path::new(root);
        let declared = json!({
            "fresh": {"source": {"source": "github", "repo": "a/fresh"}},
            "moved": {"source": {"source": "directory", "path": "./market"}},
            "same": {"source": {"source": "git", "url": "https://github.com/a/same.git"}},
            "claude-plugins-official": {"source": {"source": "github", "repo": "anthropics/claude-plugins-official"}, "sourceIsFallback": true},
        });
        let known = json!({
            "moved": {"source": {"source": "directory", "path": "/elsewhere/market"}},
            "same": {"source": {"source": "github", "repo": "a/same"}},
            "claude-plugins-official": {"source": {"source": "git", "url": "https://example.com/mirror.git"}},
        });
        let split = diff(declared.as_object().unwrap(), known.as_object().unwrap(), root);
        assert_eq!(split.missing, ["fresh"]);
        assert_eq!(split.source_changed, [("moved".to_string(), json!({"source": "directory", "path": market}))]);
        assert_eq!(split.up_to_date, ["same", "claude-plugins-official"]);
    }

    #[test]
    fn seed_folders_record_their_marketplaces_first_folder_first() {
        let base = std::env::temp_dir().join(format!("seed-{}", uuid::Uuid::new_v4()));
        let (first, second) = (base.join("one"), base.join("two"));
        for seed in [&first, &second] {
            std::fs::create_dir_all(seed.join("marketplaces").join("tools")).unwrap();
        }
        let source = json!({"source": "github", "repo": "team/tools"});
        std::fs::write(first.join("known_marketplaces.json"), json!({"tools": {"source": source, "lastUpdated": "2026-01-01T00:00:00.000Z"}, "gone": {"source": source}}).to_string()).unwrap();
        std::fs::write(second.join("known_marketplaces.json"), json!({"tools": {"source": {"source": "github", "repo": "other/tools"}}}).to_string()).unwrap();
        let seeded = seeded_marketplaces(&[first.clone(), second]);
        assert_eq!(seeded, [(
            "tools".to_string(),
            json!({
                "source": source,
                "installLocation": first.join("marketplaces").join("tools").display().to_string(),
                "lastUpdated": "2026-01-01T00:00:00.000Z",
                "autoUpdate": false,
            }),
        )]);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_settings_source_writes_its_catalog_and_records_the_declared_source() {
        const CHILD: &str = "CLAUDE_TEST_SETTINGS_MARKETPLACE_ROOT";
        if crate::runtime_env::var_os(CHILD).is_some() {
            let source = json!({"source": "settings", "name": "inline-m", "plugins": [{"name": "lint", "source": "./lint", "description": "Lints"}]});
            materialize(&source).unwrap();
            let catalog: Value = serde_json::from_str(&std::fs::read_to_string(plugins_dir().join("marketplaces/inline-m/.claude-plugin/marketplace.json")).unwrap()).unwrap();
            assert_eq!(catalog, json!({"name": "inline-m", "owner": {"name": "settings"}, "plugins": [{"name": "lint", "source": "./lint", "description": "Lints"}]}));
            let known: Value = serde_json::from_str(&std::fs::read_to_string(known_path()).unwrap()).unwrap();
            assert_eq!(known["inline-m"]["source"], source);
            let refused = materialize(&json!({"source": "settings", "name": "../up", "plugins": []})).unwrap_err();
            assert_eq!(refused, "Marketplace name \"../up\" is not a plain directory name; refusing to cache it");
            return;
        }
        let root = std::env::temp_dir().join(format!("settings-marketplace-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("config")).unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "plugin_market::reconcile::tests::a_settings_source_writes_its_catalog_and_records_the_declared_source"])
            .env(CHILD, &root)
            .env("CLAUDE_CONFIG_DIR", root.join("config"))
            .env("HOME", &root)
            .current_dir(&root)
            .status()
            .unwrap();
        std::fs::remove_dir_all(&root).unwrap();
        assert!(status.success());
    }
}
