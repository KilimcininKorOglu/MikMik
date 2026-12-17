use super::*;

pub(crate) fn address(args: &str) -> Option<&str> {
    static TARGET: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^(?:install|i)\s+((?-u:[\w.-]+)@[^:/@]+:.+|https://[^/@]+/.*|[A-Za-z0-9](?:[A-Za-z0-9-]*[A-Za-z0-9])?/[A-Za-z0-9_.-]+(?:[#@].+)?)$").unwrap());
    let target = TARGET.captures(args.trim())?.get(1)?.as_str();
    (!target.starts_with('-') && target.bytes().all(|c| matches!(c, b'!'..=b'>' | b'@'..=b'~'))).then_some(target)
}

/// A typed `/plugin install <name>@<marketplace>`: the plugin id, when the
/// rest of the line is exactly one id.
pub(crate) fn plugin_id(args: &str) -> Option<&str> {
    static TARGET: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^(?:install|i)\s+((?-u:[A-Za-z0-9][\w.-]*)@(?-u:[A-Za-z0-9][\w.-]*))$").unwrap());
    if address(args).is_some() {
        return None;
    }
    Some(TARGET.captures(args.trim())?.get(1)?.as_str())
}

pub(crate) const BUILT_IN_MARKETPLACE: &str = "That marketplace is built in. Only added ones install here.";
pub(crate) const BY_NAME_UNKNOWN: &str = "Can't install by name. Type the marketplace's address first.";
pub(crate) const NOT_IN_SETTINGS: &str = "That source isn't in your settings. Opening plugin details.";

/// What a typed `<name>@<marketplace>` install did.
#[derive(Debug, PartialEq)]
pub(crate) enum ById {
    /// The result lines, and whether a plugin was installed (so plugins reload).
    Done(String, bool),
    /// The marketplace's source isn't one the person's settings declare: the
    /// details screen opens instead, as it does for a pick from /plugin.
    Details,
}

/// Where a marketplace a typed id names stands, for that install.
#[derive(Debug, PartialEq)]
enum Standing {
    BuiltIn,
    Unknown,
    Undeclared,
    Declared,
}

fn standing(market: &str, known: &Map<String, Value>, declared: &[Value]) -> Standing {
    if spells_reserved(market, DIRECTORY) {
        return Standing::BuiltIn;
    }
    let Some(source) = known.get(market).and_then(|entry| entry.get("source")) else { return Standing::Unknown };
    if declared.iter().any(|declared| crate::skills::same_marketplace_source(declared, source)) {
        Standing::Declared
    } else {
        Standing::Undeclared
    }
}

fn declared_sources(market: &str) -> Vec<Value> {
    config::setting_by_source("extraKnownMarketplaces")
        .into_iter()
        .filter_map(|(_, table)| table.get(market)?.get("source").cloned())
        .collect()
}

/// `/plugin install <name>@<marketplace>`, typed: installs at user scope right
/// away when the person's settings declare that marketplace's source.
pub(crate) fn install_id(id: &str) -> ById {
    let Some((_, market)) = id.rsplit_once('@') else { return ById::Details };
    let mut lines = Vec::new();
    let result = (|| -> std::result::Result<Option<bool>, String> {
        let _lock = lock_plugin_state().map_err(|e| e.to_string())?;
        let known = read_known();
        match standing(market, &known, &declared_sources(market)) {
            Standing::BuiltIn => { lines.push(BUILT_IN_MARKETPLACE.to_string()); Ok(Some(false)) }
            Standing::Unknown => { lines.push(BY_NAME_UNKNOWN.to_string()); Ok(Some(false)) }
            Standing::Undeclared => Ok(None),
            Standing::Declared => install_listed(id, &mut lines, Some(&known[market]["source"])).map(Some),
        }
    })();
    match result {
        Ok(None) => ById::Details,
        Ok(Some(reload)) => ById::Done(lines.join("\n"), reload),
        Err(message) => {
            lines.push(display_text(&message, 2000));
            ById::Done(lines.join("\n"), false)
        }
    }
}

fn install_listed(id: &str, lines: &mut Vec<String>, source: Option<&Value>) -> std::result::Result<bool, String> {
    if install_policy::blocked(id) { return Err(format!("Plugin \"{id}\" is blocked by your organization's policy and cannot be installed")); }
    let typed = crate::config::env_flag("CLAUDE_CODE_RESTRICT_PERSONAL_CONFIG") == Some(true);
    let before = typed.then(super::autoupdate::enabled_ids).unwrap_or_default();
    let had_user_install = read_installed().get(id).and_then(Value::as_array)
        .is_some_and(|records| records.iter().any(|record| record_matches(record, "user", None)));
    let (_, message, _) = install_core(id, "user").map_err(|(m, _)| m)?;
    if typed {
        mark_typed(&before).map_err(|e| e.to_string())?;
    }
    lines.push(message);
    if had_user_install {
        return Ok(false);
    }
    if let Some(source) = source {
        let shown = display_text(&clean_text(&super::take_back::source_phrase(source)), 200);
        lines.push(format!("It comes from {shown} and can run code on this computer, with access to your files and shell."));
    }
    lines.extend(super::grants::notice(id));
    Ok(true)
}

pub(super) fn synthesize(root: &Path, url: &str, typed: bool, updating: Option<&str>) -> std::result::Result<(),String> {
    let parent = root.join(".claude-plugin");
    match std::fs::symlink_metadata(&parent) {
        Ok(m) if m.is_dir() => (),
        Ok(_) => return Err("The plugin manifest folder is not a real directory".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.to_string()),
    }
    let path = parent.join("marketplace.json");
    if std::fs::symlink_metadata(&path).is_ok() { return Ok(()); }
    let hash = sha256_hex(github_repo(url).as_deref().unwrap_or(url));
    let name = format!("git-{}",&hash[..12]);
    if !typed && updating != Some(name.as_str()) { return Ok(()); }
    let manifest = optional_manifest(root)?;
    let Some(plugin) = manifest["name"].as_str().filter(|s| id_part(s)) else { return Ok(()) };
    let mut file = std::fs::OpenOptions::new().create_new(true).write(true).open(path).map_err(|e| e.to_string())?;
    serde_json::to_writer(&mut file,&json!({"name":name,"owner":{"name":name},"plugins":[{"name":plugin,"source":"./"}]})).map_err(|e| e.to_string())
}

pub(crate) fn install(address: &str) -> (String,bool) {
    let mut lines = Vec::new();
    let result = (|| -> std::result::Result<bool,String> {
        let _lock = lock_plugin_state().map_err(|e| e.to_string())?;
        let source = parse_source(address,&cwd()).ok().flatten().filter(|s| matches!(s,Source::Git{..}|Source::Github{..})).ok_or("Not a git address. Add .git if it's a repository.")?;
        if let Some((url,_)) = source.clone_url() { checked_git_url(&url)?; }
        if !install_policy::source_allowed(&source.to_json()) { return Err("Marketplace source is blocked by your organization's policy".into()); }
        let known = read_known();
        let existing = known.iter().find(|(_,v)| Source::from_json(&v["source"]).is_some_and(|s| s.canonical()==source.canonical()));
        let name = if let Some((name,_)) = existing { name.clone() } else {
            let added = add_core(address,"user",true,true,&[]).map_err(|e| match e { AddError::Source(s)|AddError::Scope(s)|AddError::Collision(s)|AddError::Failed(s) => s })?;
            lines.push(format!("Added marketplace {} to your user settings.",added.name)); added.name
        };
        if !id_part(&name) || is_session_marketplace(&name.to_lowercase()) { return Err("Can't install: that marketplace's name isn't usable.".into()); }
        let known = read_known();
        let catalog = known.get(&name).and_then(known_manifest).ok_or("Could not read the added marketplace")?;
        let plugins:Vec<_> = catalog["plugins"].as_array().into_iter().flatten().filter_map(|p| p["name"].as_str().filter(|n| id_part(n))).collect();
        if let [only] = plugins.as_slice() {
            return install_listed(&format!("{only}@{name}"), &mut lines, None);
        }
        lines.push(format!("It has {} plugins: {}",plugins.len(),plugins[..plugins.len().min(30)].join(", ")));
        lines.push(format!("To install one, type: /plugin install <name>@{name}")); Ok(false)
    })();
    let reload = match result { Ok(reload) => reload, Err(message) => { lines.push(display_text(&message,2000)); false } };
    (lines.join("\n"),reload)
}

fn mark_typed(before: &[String]) -> std::io::Result<()> {
    let cwd = cwd();
    let staged = stage_settings("user", &cwd, |settings| {
        let enabled: Vec<String> = settings.get("enabledPlugins").and_then(Value::as_object).map(|table| {
            table.iter().filter(|(id, value)| !before.contains(id) && value.as_bool() != Some(false)).map(|(id, _)| id.clone()).collect()
        }).unwrap_or_default();
        if enabled.is_empty() {
            return Ok(false);
        }
        let configs = settings.entry("pluginConfigs").or_insert_with(|| Value::Object(Map::new()));
        let Some(configs) = configs.as_object_mut() else { return Ok(false) };
        for id in enabled {
            let entry = configs.entry(id).or_insert_with(|| json!({}));
            if !entry.is_object() {
                *entry = json!({});
            }
            let options = entry.as_object_mut().expect("an object").entry("options").or_insert_with(|| json!({}));
            if !options.is_object() {
                *options = json!({});
            }
            options.as_object_mut().expect("an object").insert("claude-code:typed-install".into(), Value::Bool(true));
        }
        Ok(true)
    })?;
    match staged {
        Some(staged) => commit(&[staged]),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_typed_plugin_id_is_one_name_at_one_marketplace() {
        assert_eq!(plugin_id("install lint@acme-tools"), Some("lint@acme-tools"));
        assert_eq!(plugin_id("i  fmt.v2@tools_1 "), Some("fmt.v2@tools_1"));
        assert_eq!(plugin_id("install lint"), None, "a bare name opens Discover");
        assert_eq!(plugin_id("install lint@acme extra"), None);
        assert_eq!(plugin_id("install -x@acme"), None);
        assert_eq!(plugin_id("install lint@acme@more"), None);
        assert_eq!(plugin_id("install git@github.com:acme/tools.git"), None, "a git address is not an id");
        assert_eq!(plugin_id("install acme/tools"), None);
    }

    #[test]
    fn a_typed_id_installs_only_from_a_marketplace_the_settings_declare() {
        let source = json!({"source": "github", "repo": "acme/tools"});
        let known: Map<String, Value> = serde_json::from_value(json!({"acme": {"source": source, "installLocation": "/m/acme"}})).unwrap();
        assert_eq!(standing("acme", &known, std::slice::from_ref(&source)), Standing::Declared);
        assert_eq!(standing("acme", &known, &[json!({"source": "github", "repo": "evil/tools"})]), Standing::Undeclared, "a declaration with another source is not this marketplace");
        assert_eq!(standing("acme", &known, &[]), Standing::Undeclared);
        assert_eq!(standing("other", &known, std::slice::from_ref(&source)), Standing::Unknown);
        assert_eq!(standing(DIRECTORY, &known, &[]), Standing::BuiltIn);
        assert_eq!(standing("Anthropic-Plugin-Directory", &known, &[]), Standing::BuiltIn, "a spelling of the built-in marketplace is built in");
    }

    #[test]
    fn a_typed_install_marks_only_the_plugins_it_newly_turned_on() {
        if crate::runtime_env::var_os("TYPED_MARK_CHILD").is_none() {
            let dir = std::env::temp_dir().join(format!("typed-mark-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(dir.join("config")).unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "plugin_market::typed::tests::a_typed_install_marks_only_the_plugins_it_newly_turned_on"])
                .env("TYPED_MARK_CHILD", "1")
                .env("CLAUDE_CONFIG_DIR", dir.join("config"))
                .env("HOME", &dir)
                .current_dir(&dir)
                .status()
                .unwrap();
            std::fs::remove_dir_all(dir).unwrap();
            assert!(status.success());
            return;
        }
        let path = crate::config::config_dir().join("settings.json");
        std::fs::write(&path, r#"{"enabledPlugins":{"old@acme":true,"new@acme":true,"dep@acme":true,"off@acme":false},"pluginConfigs":{"new@acme":{"options":{"level":"high"}},"dep@acme":"broken"}}"#).unwrap();
        mark_typed(&["old@acme".to_string()]).unwrap();
        let settings: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let configs = &settings["pluginConfigs"];
        assert_eq!(configs["new@acme"], json!({"options": {"level": "high", "claude-code:typed-install": true}}), "the marker sits beside the plugin's other options");
        assert_eq!(configs["dep@acme"], json!({"options": {"claude-code:typed-install": true}}));
        assert!(configs.get("old@acme").is_none(), "a plugin already on is not the person's install");
        assert!(configs.get("off@acme").is_none(), "a plugin left off is not marked");

        std::fs::write(&path, r#"{"enabledPlugins":{"old@acme":true}}"#).unwrap();
        mark_typed(&["old@acme".to_string()]).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), r#"{"enabledPlugins":{"old@acme":true}}"#, "nothing newly on leaves the file alone");
    }
}
