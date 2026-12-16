use super::*;

pub(super) fn names<'a>(manifest: &'a Value, market: &'a str) -> impl Iterator<Item=(String,Option<&'a str>)> + 'a {
    manifest["optionalDependencies"].as_array().into_iter().flatten().filter_map(move |dep| {
        let name = dependency_name(dep)?;
        let version = dep.get("version").and_then(Value::as_str).or_else(|| dep.as_str()?.rsplit_once('@').map(|(_,v)| v).filter(|v| v.starts_with('^')));
        Some((if name.contains('@') { name.into_owned() } else { format!("{name}@{market}") }, version))
    })
}

pub(super) fn decline(id: &str, add: bool) -> std::io::Result<Option<Staged>> {
    let path = config::global_config_path();
    let (before, mut doc) = load_object(&path)?;
    if !add && !doc.contains_key("declinedPlugins") { return Ok(None); }
    let ids = doc.entry("declinedPlugins").or_insert_with(|| json!([])).as_array_mut().ok_or_else(|| std::io::Error::other("declinedPlugins is not an array"))?;
    if add == ids.iter().any(|v| v.as_str()==Some(id)) { return Ok(None); }
    if add { ids.push(json!(id)); } else { ids.retain(|v| v.as_str()!=Some(id)); }
    Ok(Some(Staged { path,before,after:pretty(&Value::Object(doc)).into_bytes() }))
}

pub(super) struct Limits { pub markets: HashSet<String>, pub declined: HashSet<String>, pub off: HashSet<String>, pub root: String, pub version: Option<String> }

impl Limits {
    pub fn permit(&self, id: &str) -> std::result::Result<(),(String,&'static str)> {
        let fail = |code: &'static str| Err((id.to_owned(),code));
        if install_policy::blocked(id) { return fail("optional_policy_blocked"); }
        if !SCOPES.iter().all(|s| scope_value(id,s,&cwd())!=Some(false)) || self.off.contains(id) { return fail("optional_turned_off"); }
        if self.declined.contains(id) { return fail("optional_declined"); }
        let Some((name,market))=id.rsplit_once('@') else { return fail("optional_not_found") };
        if !self.markets.contains(market) { return fail("optional_cross_marketplace"); }
        if read_installed().keys().any(|key| key!=id && plugin_name(key).eq_ignore_ascii_case(name)) { return fail("optional_other_copy_installed"); }
        let Some(entry) = catalog_entry(id) else { return fail("optional_not_found") };
        if !install_policy::source_allowed(&entry.known_entry["source"]) { return fail("optional_policy_blocked"); }
        if command_source(entry.entry.get("source")).is_some() || market==DIRECTORY { return fail("optional_needs_review"); }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct LeftOut { pub id: String, pub reason: &'static str, pub needs: Option<String> }

impl LeftOut {
    fn shown(&self) -> String {
        let needs = self.needs.as_ref().map(|needs| format!("needs {needs}, ")).unwrap_or_default();
        format!("{} ({needs}{})", self.id, left_out_text(self.reason))
    }
}

fn left_out_text(reason: &str) -> &'static str {
    match reason {
        "turned_off" => "turned off in a settings file",
        "declined" => "uninstalled or turned off earlier, install it by name to get it back",
        "not_enabled" => "installed but not enabled, enable it by name",
        "policy_blocked" => "blocked by your organization's policy",
        "cross_marketplace" => "from a marketplace that this plugin's marketplace does not allow, install it by name",
        "not_found" => "not found in your marketplaces",
        "other_copy_installed" => "already installed from another marketplace",
        "needs_review" => "needs your review, install it by name",
        "requirement_unavailable" => "which is off, blocked, or not available",
        "version_conflict" => "no version matches the required range",
        "engine_range" => "does not support this Claude Code version",
        _ => "could not be installed, install it by name to see why",
    }
}

fn refusal(dep: &str, why: String, code: &'static str) -> LeftOut {
    let (reason, needs) = match code.strip_prefix("optional_") {
        Some(reason) if why == dep => (reason, None),
        Some(_) => ("requirement_unavailable", Some(why)),
        None => (match code {
            "engine_range" => "engine_range",
            "not_found" => "not_found",
            "dependency_version_conflict" | "dependency_pinned_version_unsatisfied" => "version_conflict",
            "plugin_policy_blocked" | "marketplace_policy_blocked" | "source_blocked_by_policy" => "policy_blocked",
            _ => "install_failed",
        }, None),
    };
    LeftOut { id: dep.to_owned(), reason, needs }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NotChecked { PolicyUnknown, RecordsUnreadable, SettingsUnreadable, DeclinedUnreadable, LocalSettingsShared, FolderNotTrusted, EssentialTrafficOnly }

impl NotChecked {
    fn code(self) -> &'static str {
        match self {
            NotChecked::PolicyUnknown => "policy_unknown",
            NotChecked::RecordsUnreadable => "records_unreadable",
            NotChecked::SettingsUnreadable => "settings_unreadable",
            NotChecked::DeclinedUnreadable => "declined_unreadable",
            NotChecked::LocalSettingsShared => "local_settings_shared",
            NotChecked::FolderNotTrusted => "folder_not_trusted",
            NotChecked::EssentialTrafficOnly => "essential_traffic_only",
        }
    }

    fn text(self) -> &'static str {
        match self {
            NotChecked::PolicyUnknown => "your organization's settings are not available",
            NotChecked::RecordsUnreadable => "the list of installed plugins could not be read",
            NotChecked::SettingsUnreadable => "a user, project, local, or added directory settings file could not be read",
            NotChecked::DeclinedUnreadable => "the global config (.claude.json) could not be read, or its declinedPlugins is not a list of names",
            NotChecked::LocalSettingsShared => "this project's .claude/settings.local.json is tracked by git or could not be checked, so install them by name",
            NotChecked::FolderNotTrusted => "this folder is not trusted yet, so start an interactive session here, trust it if asked and run /reload-plugins, or install them by name",
            NotChecked::EssentialTrafficOnly => "non-essential network traffic is turned off, so install them by name",
        }
    }
}

fn loads(path: &Path) -> bool {
    std::fs::read_to_string(path).map_or(true, |text| crate::managed_settings::read_settings_file(&path.display().to_string(), &text).doc.is_some())
}

pub(super) struct Read { declined: HashSet<String>, off: HashSet<String> }

fn readable(policy_failed: bool, cwd: &Path) -> std::result::Result<Read, NotChecked> {
    if policy_failed { return Err(NotChecked::PolicyUnknown); }
    if load_installed().is_err() { return Err(NotChecked::RecordsUnreadable); }
    let files = [settings_path("user", cwd), settings_path("project", cwd)].into_iter().chain(config::legacy_local_settings_file(cwd)).chain([settings_path("local", cwd)]);
    if !files.into_iter().all(|path| loads(&path)) { return Err(NotChecked::SettingsUnreadable); }
    let added = config::add_dir_plugins::turned_off().ok_or(NotChecked::SettingsUnreadable)?;
    let declined = load_object(&config::global_config_path()).ok().and_then(|(_,global)| match global.get("declinedPlugins") {
        None => Some(HashSet::new()),
        Some(Value::Array(ids)) => ids.iter().map(|id| id.as_str().map(str::to_owned)).collect(),
        Some(_) => None,
    });
    let declined = declined.ok_or(NotChecked::DeclinedUnreadable)?;
    let off = managed_enabled().into_iter().chain(flag_enabled_plugins()).filter(|(_, on)| *on == Value::Bool(false)).map(|(id, _)| id).chain(added).collect();
    Ok(Read { declined, off })
}

fn managed_enabled() -> Map<String, Value> {
    crate::managed_settings::resolve().and_then(|policy| policy.get("enabledPlugins").and_then(Value::as_object).cloned()).unwrap_or_default()
}

fn local_refusal(cwd: &Path) -> Option<NotChecked> {
    let trusted = config::project_trusted(cwd);
    if trusted && !config::local_settings_tracked(cwd) { return None; }
    Some(if trusted { NotChecked::LocalSettingsShared } else { NotChecked::FolderNotTrusted })
}

#[derive(Clone, Copy)]
enum Pass<'a> { Named { id: &'a str, scope: &'a str }, Foreground, Background(&'a [String]) }

static LEFT_OUT: std::sync::Mutex<Option<HashMap<String, (LeftOut, bool)>>> = std::sync::Mutex::new(None);

fn remembered(id: &str, pass: Pass) -> Option<LeftOut> {
    if matches!(pass, Pass::Named { .. }) { return None; }
    let memory = LEFT_OUT.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let (left, _) = memory.as_ref()?.get(id)?;
    let again = matches!(left.reason, "version_conflict" | "engine_range") || matches!(pass, Pass::Background(_)) && failed(left.reason);
    again.then(|| left.clone())
}

fn failed(reason: &str) -> bool {
    matches!(reason, "requirement_unavailable" | "install_failed")
}

struct Enabled { id: String, needs: Vec<String>, optional: bool }

fn enabled_plugins() -> Vec<Enabled> {
    let cwd = cwd();
    let others = autoupdate::enabled_ids();
    read_installed().into_iter().map(|(id, _)| id).filter(|id| effective(id, &cwd) == Some(true) || others.contains(id)).filter_map(|id| {
        let plugin = find_installed(&id)?;
        let market = id.rsplit_once('@')?.1.to_owned();
        let manifest = optional_manifest(&plugin.root).unwrap_or_default();
        let mut needs = dependencies(&Value::Null, &manifest, &market).unwrap_or_default();
        let catalog = catalog_entry(&id).map(|catalog| catalog.entry).unwrap_or_default();
        let listed: Vec<String> = names(&manifest, &market).map(|(dep, _)| dep).chain(names(&catalog, &market).map(|(dep, _)| dep)).filter(|dep| !needs.contains(dep)).collect();
        let optional = !listed.is_empty();
        needs.extend(listed);
        Some(Enabled { id, needs, optional })
    }).collect()
}

fn closure<'a>(root: &'a Enabled, enabled: &'a [Enabled]) -> Vec<&'a Enabled> {
    let mut out = vec![root];
    let mut at = 0;
    while at < out.len() {
        let plugin = out[at];
        for next in enabled.iter().filter(|other| plugin.needs.contains(&other.id)) {
            if !out.iter().any(|seen| seen.id == next.id) { out.push(next); }
        }
        at += 1;
    }
    out
}

fn lists_any(root: &Enabled, enabled: &[Enabled]) -> bool {
    closure(root, enabled).iter().any(|plugin| plugin.optional)
}

fn records_here(id: &str, here: &str) -> Vec<Value> {
    read_installed().get(id).and_then(Value::as_array).into_iter().flatten().filter(|record| match record.get("scope").and_then(Value::as_str) {
        Some("project" | "local") => record.get("projectPath").and_then(Value::as_str) == Some(here),
        _ => true,
    }).cloned().collect()
}

fn root_scope(id: &str, named: Option<&str>, read: &Read, enabled: &[Enabled], cwd: &Path) -> Option<&'static str> {
    let (_, market) = id.rsplit_once('@')?;
    if !hosted::with_hosted(read_known()).contains_key(market) { return None; }
    let on = |table: &Map<String, Value>| table.get(id) == Some(&Value::Bool(true));
    if on(&managed_enabled()) { return Some("user"); }
    let records = records_here(id, &cwd.to_string_lossy());
    let auto = records.iter().filter(|record| record.get("auto").and_then(Value::as_bool) == Some(true)).count();
    if auto > 0 && (named.is_none() || auto == records.len()) { return None; }
    let set = |scope: &str| scope_value(id, scope, cwd);
    if named.is_none() {
        let turned_off = SCOPES.iter().any(|scope| set(scope) == Some(false)) || read.off.contains(id);
        let declined = !turned_off && read.declined.contains(id);
        let turned_on = SCOPES.iter().any(|scope| set(scope) == Some(true)) || on(&flag_enabled_plugins());
        let needed_across = enabled.iter()
            .filter(|plugin| plugin.id.rsplit_once('@').map(|(_, own)| own) != Some(market))
            .any(|plugin| closure(plugin, enabled).iter().any(|needed| needed.id == id));
        if (records.is_empty() || declined) && !turned_on || needed_across || turned_off { return None; }
    }
    let here = set("project") == Some(true) || set("local") == Some(true);
    if set("user") == Some(true) && !(matches!(named, Some("project" | "local")) && here) { return Some("user"); }
    here.then_some("local")
}

#[derive(Default)]
pub(super) struct Walk {
    pub added: Vec<(String, bool)>,
    pub requirements: Vec<(String, bool)>,
    pub left: Vec<LeftOut>,
    pub not_checked: Option<NotChecked>,
}

fn walk(pass: Pass) -> Walk {
    let mut out = Walk::default();
    if gate_off() { return out; }
    let cwd = cwd();
    let enabled = enabled_plugins();
    let roots: Vec<&Enabled> = match pass {
        Pass::Named { id, .. } => enabled.iter().filter(|plugin| plugin.id == id).collect(),
        _ => enabled.iter().collect(),
    };
    if !roots.iter().any(|root| lists_any(root, &enabled)) { return out; }
    let mut read = if !matches!(pass, Pass::Named { .. }) && config::essential_traffic_only() {
        Err(NotChecked::EssentialTrafficOnly)
    } else {
        readable(crate::managed_settings::load_failed(), &cwd)
    };
    let mut left: Vec<LeftOut> = Vec::new();
    let mut walked = HashSet::new();
    let mut attempted = HashSet::new();
    'roots: for root in roots {
        let current = match &read { Ok(current) => current, Err(why) => { out.not_checked = Some(*why); break } };
        let named = match pass { Pass::Named { scope, .. } => Some(scope), _ => None };
        let scope = root_scope(&root.id, named, current, &enabled, &cwd)
            .filter(|scope| config::setting_source_enabled(if *scope == "user" { "userSettings" } else { "localSettings" }));
        let Some(scope) = scope else {
            crate::skills::debug_log_line(&format!("{} does not start a pass over optional dependencies here", root.id));
            continue;
        };
        if scope == "local" {
            if let Some(why) = local_refusal(&cwd) {
                if lists_any(root, &enabled) { out.not_checked = Some(why); }
                continue;
            }
        }
        let mut queue = std::collections::VecDeque::from([root.id.clone()]);
        while let Some(id) = queue.pop_front() {
            if !walked.insert(id.clone()) { continue; }
            let Some(plugin) = find_installed(&id) else { continue };
            let Some((_,market)) = id.rsplit_once('@') else { continue };
            let Ok(manifest) = optional_manifest(&plugin.root) else { continue };
            let Some(catalog) = catalog_entry(&id) else { continue };
            let required = dependencies(&catalog.entry,&manifest,market).unwrap_or_default();
            queue.extend(required.iter().cloned());
            if let Pass::Background(picked) = pass { if !picked.contains(&market.to_lowercase()) { continue; } }
            let entries = names(&manifest,market).chain(names(&catalog.entry,market).map(|(id,_)| (id,None)));
            for (dep,version) in entries {
                if required.contains(&dep) || !attempted.insert(dep.clone()) { continue; }
                let current = match &read { Ok(current) => current, Err(why) => { out.not_checked = Some(*why); break 'roots; } };
                if let Some(was) = remembered(&dep, pass) { left.push(was); continue; }
                let markets = std::iter::once(market.to_owned()).chain(catalog.manifest["allowCrossMarketplaceDependenciesOn"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned)).collect();
                let limits = Limits { markets, declined: current.declined.clone(), off: current.off.clone(), root: dep.clone(), version: version.map(str::to_owned) };
                if let Err((why,code)) = limits.permit(&dep) { left.push(refusal(&dep,why,code)); continue; }
                if find_installed(&dep).is_some() {
                    if effective(&dep,&cwd)==Some(true) { queue.push_back(dep); }
                    else if !SCOPES.iter().any(|s| read_settings(s,&cwd).is_some_and(|settings| settings.get("enabledPlugins").and_then(|on| on.get(&dep)).is_some())) {
                        left.push(LeftOut { id: dep, reason: "not_enabled", needs: None });
                    }
                    continue;
                }
                let before: HashSet<String> = read_installed().keys().cloned().collect();
                match required_install(&dep,scope,Some(&limits)) {
                    Ok(_) => {
                        let off = effective(&dep,&cwd)!=Some(true);
                        out.requirements.extend(read_installed().keys().filter(|id| **id!=dep && !before.contains(*id)).map(|id| (id.clone(), effective(id,&cwd)!=Some(true))));
                        out.added.push((dep.clone(), off));
                        if !off { queue.push_back(dep); }
                        read = readable(crate::managed_settings::load_failed(), &cwd);
                    }
                    Err((why,code)) => left.push(refusal(&dep,why,code)),
                }
            }
        }
    }
    let mut memory = LEFT_OUT.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let memory = memory.get_or_insert_with(HashMap::new);
    let installed: HashSet<&String> = out.added.iter().chain(&out.requirements).map(|(id, _)| id).collect();
    for id in &installed { memory.remove(*id); }
    let named = matches!(pass, Pass::Named { .. });
    for item in left.into_iter().filter(|item| !installed.contains(&item.id)) {
        crate::skills::debug_log_line(&format!("Optional dependency {} was left out: {}", item.id, item.reason));
        let unchangeable = matches!(item.reason, "turned_off" | "declined" | "not_enabled");
        let said = memory.get(&item.id).is_some_and(|(was, reported)| was.reason == item.reason && *reported && !failed(item.reason));
        if named || !(unchangeable || said) { out.left.push(item.clone()); }
        memory.insert(item.id.clone(), (item, said || !matches!(pass, Pass::Background(_))));
    }
    if let Some(why) = out.not_checked {
        crate::skills::debug_log_line(&format!("Optional dependencies were not checked: {}", why.code()));
    }
    out
}

fn gate_off() -> bool {
    config::growthbook_feature("tengu_melodic_honey") == Some(Value::Bool(false))
}

pub(super) fn installed_text(walk: &Walk) -> String {
    if walk.added.is_empty() { return String::new(); }
    let named = |(id, off): &(String, bool)| format!("{}{}", plugin_name(id), if *off { " (off by default)" } else { "" });
    let shown: Vec<String> = walk.added.iter().take(5).map(named).collect();
    let more = if walk.added.len() > 5 { ", \u{2026}" } else { "" };
    let needs = match walk.requirements.len() {
        0 => String::new(),
        count => format!(", plus {} {}", plural(count, "plugin", "plugins"), if walk.added.len() == 1 { "it needs" } else { "they need" }),
    };
    format!(" (+ {}: {}{more}{needs})", plural(walk.added.len(), "optional dependency", "optional dependencies"), shown.join(", "))
}

pub(super) fn left_text(walk: &Walk) -> String {
    let mut text = String::new();
    if !walk.left.is_empty() {
        let shown: Vec<String> = walk.left.iter().take(5).map(LeftOut::shown).collect();
        let more = if walk.left.len() > 5 { format!(", and {} more (listed in the debug log)", walk.left.len() - 5) } else { String::new() };
        text.push_str(&format!(" \u{2014} optional {} left out: {}{more}", if walk.left.len() == 1 { "dependency" } else { "dependencies" }, shown.join(", ")));
    }
    if let Some(why) = walk.not_checked {
        text.push_str(&format!(" \u{2014} optional dependencies were not checked: {}", why.text()));
    }
    text
}

pub(super) fn summary(walk: &Walk) -> String {
    format!("{}{}", installed_text(walk), left_text(walk))
}

pub(super) fn run(root: &str, scope: &str, message: &mut String) {
    message.push_str(&summary(&walk(Pass::Named { id: root, scope })));
}

pub(super) fn run_in_foreground() -> Walk {
    walk(Pass::Foreground)
}

pub(crate) fn run_in_background(picked: &[String]) -> Vec<(String, bool)> {
    let walked = walk(Pass::Background(picked));
    walked.added.into_iter().chain(walked.requirements).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_managed_settings_source_that_failed_to_load_comes_before_every_other_reason() {
        assert!(matches!(readable(true, Path::new("/nonexistent-optional-walk")), Err(NotChecked::PolicyUnknown)));
        assert_eq!(NotChecked::PolicyUnknown.text(), "your organization's settings are not available");
    }

    #[test]
    fn the_summary_counts_what_it_brought_names_what_it_needs_and_caps_the_left_out_list() {
        let left = |id: &str, reason, needs: Option<&str>| LeftOut { id: id.into(), reason, needs: needs.map(str::to_owned) };
        let walk = Walk {
            added: vec![("extra@m".into(), true)],
            requirements: vec![("base@m".into(), false), ("core@m".into(), false)],
            left: vec![
                left("a@m", "requirement_unavailable", Some("gone@m")),
                left("b@m", "not_enabled", None),
                left("c@m", "policy_blocked", None),
                left("d@m", "version_conflict", None),
                left("e@m", "engine_range", None),
                left("f@m", "install_failed", None),
            ],
            not_checked: None,
        };
        assert_eq!(summary(&walk), concat!(
            " (+ 1 optional dependency: extra (off by default), plus 2 plugins it needs)",
            " \u{2014} optional dependencies left out: a@m (needs gone@m, which is off, blocked, or not available),",
            " b@m (installed but not enabled, enable it by name), c@m (blocked by your organization's policy),",
            " d@m (no version matches the required range), e@m (does not support this Claude Code version),",
            " and 1 more (listed in the debug log)",
        ));
        assert_eq!(refusal("x@m", "y@m".into(), "optional_declined"), left("x@m", "requirement_unavailable", Some("y@m")));
        assert_eq!(refusal("x@m", "x@m".into(), "optional_declined"), left("x@m", "declined", None));
        assert_eq!(refusal("x@m", "text".into(), "dependency_pinned_version_unsatisfied"), left("x@m", "version_conflict", None));
    }
}
