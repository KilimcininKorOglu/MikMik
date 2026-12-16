use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::save::{self, Scope};
use crate::commands::{CommandScope, CustomCommand};

pub(crate) const MAX_SCRIPT_BYTES: u64 = 524_288;

pub(crate) const DEEP_RESEARCH: &str = include_str!("../../assets/deep-research.js");

#[derive(Clone, Debug)]
pub(crate) struct Workflow {
    pub name: String,
    pub path: Option<PathBuf>,
    pub script: String,
    metadata: Option<(Scope, Value)>,
}

pub(crate) fn read_script(path: &Path) -> Option<String> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_SCRIPT_BYTES {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    if bytes.len() as u64 > MAX_SCRIPT_BYTES {
        return None;
    }
    Some(String::from_utf8(bytes).ok()?.replace("\r\n", "\n"))
}

fn load_dir(dir: &Path, scope: Scope, guarded: bool) -> Vec<Workflow> {
    let anchor = if guarded {
        let Ok(anchor) = save::open_catalog_dir(dir) else { return Vec::new() };
        Some(anchor)
    } else {
        None
    };
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else { continue };
        if !(kind.is_file() || kind.is_symlink()) {
            continue;
        }
        let file_name = entry.file_name();
        let Some(file_name) = file_name.to_str() else { continue };
        if !file_name.ends_with(".js") {
            continue;
        }
        let path = dir.join(file_name);
        let script = match &anchor {
            Some(anchor) => save::read_catalog_script(anchor, std::ffi::OsStr::new(file_name)),
            None => read_script(&path),
        };
        let Some(script) = script else { continue };
        let Ok(meta) = crate::workflow_metadata::parse(&script) else { continue };
        let Some(name) = meta.get("name").and_then(serde_json::Value::as_str) else { continue };
        found.push(Workflow { name: name.to_string(), path: Some(path), script, metadata: Some((scope, meta)) });
    }
    found
}

fn project_dirs(cwd: &Path, top: Option<&Path>) -> Vec<PathBuf> {
    let home = crate::platform::home_dir();
    let mut dirs = Vec::new();
    let mut current = Some(cwd.to_path_buf());
    while let Some(dir) = current {
        if home.as_deref() == Some(dir.as_path()) {
            break;
        }
        let candidate = dir.join(".claude").join("workflows");
        if !crate::sandbox::automount::is_automount_root(&dir) && candidate.is_dir() {
            dirs.push(candidate);
        }
        if top == Some(dir.as_path()) {
            break;
        }
        current = dir.parent().map(Path::to_path_buf);
    }
    dirs
}

pub(super) fn project_save_dir(cwd: &Path) -> PathBuf {
    if let Some(root) = crate::tools::worktree::root_of(cwd).filter(|root| cwd.starts_with(root)) {
        if let Some(dir) = project_dirs(cwd, Some(&root)).into_iter().next() {
            return dir;
        }
        return root.join(".claude/workflows");
    }
    cwd.join(".claude/workflows")
}

fn may_override(candidate: &Workflow, existing: Option<&Workflow>) -> bool {
    existing.is_none() || crate::workflow_parse::check(&candidate.script).is_ok()
}

fn custom(cwd: &Path, guarded: bool) -> Vec<Workflow> {
    if crate::config::safe_mode() {
        return Vec::new();
    }
    let mut by_name: HashMap<String, Workflow> = HashMap::new();
    let user = if !guarded || (crate::config::setting_source_enabled("user")
        && crate::config::env_flag("CLAUDE_CODE_RESTRICT_PERSONAL_CONFIG") != Some(true)) {
        load_dir(&crate::config::config_dir().join("workflows"), Scope::User, guarded)
    } else { Vec::new() };
    let mut projects = Vec::new();
    if !guarded || crate::config::setting_source_enabled("project") {
        let mut dirs = project_dirs(cwd, None);
        if !dirs.is_empty() {
            if let Some(root) = crate::tools::worktree::root_of(cwd) {
                dirs.retain(|dir| dir.starts_with(&root));
            }
            projects.extend(dirs.iter().filter(|dir| !guarded || !save::beneath_connector_downloads(dir))
                .map(|dir| load_dir(dir, Scope::Project, guarded)));
        }
    }
    for workflow in user.into_iter().chain(projects.into_iter().rev().flatten()) {
        if may_override(&workflow, by_name.get(&workflow.name)) {
            by_name.insert(workflow.name.clone(), workflow);
        }
    }
    let mut list: Vec<Workflow> = by_name.into_values().collect();
    list.sort_by(|a, b| a.name.cmp(&b.name));
    list
}

pub(crate) fn built_in() -> Vec<Workflow> {
    vec![Workflow { name: "deep-research".into(), path: None, script: DEEP_RESEARCH.to_string(), metadata: None }]
}

fn plugin_file(path: &Path, plugin: &str, seen: &mut HashSet<PathBuf>) -> Option<Workflow> {
    if !seen.insert(crate::platform::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())) {
        return None;
    }
    let script = read_script(path)?;
    let meta = crate::workflow_metadata::parse(&script).ok()?;
    let name = meta.get("name").and_then(Value::as_str)?;
    // Like a bundled one, it runs as loaded: the plugin is installed code.
    Some(Workflow { name: format!("{plugin}:{name}"), path: None, script, metadata: None })
}

fn plugin_dir(dir: &Path, plugin: &str, seen: &mut HashSet<PathBuf>) -> Vec<Workflow> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut names: Vec<_> = entries.flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file() || kind.is_symlink()))
        .filter_map(|entry| entry.file_name().to_str().filter(|name| name.ends_with(".js")).map(str::to_string))
        .collect();
    names.sort();
    names.iter().filter_map(|name| plugin_file(&dir.join(name), plugin, seen)).collect()
}

fn plugin_workflows(cwd: &Path) -> Vec<Workflow> {
    let mut found = Vec::new();
    for (plugin, root, _) in crate::skills::installed_plugins_with_ids(cwd) {
        let mut seen = HashSet::new();
        found.extend(plugin_dir(&root.join("workflows"), &plugin, &mut seen));
        let manifest = std::fs::read_to_string(root.join(".claude-plugin").join("plugin.json")).ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok());
        let paths: Vec<String> = match manifest.as_ref().and_then(|manifest| manifest.get("workflows")) {
            Some(Value::String(path)) => vec![path.clone()],
            Some(Value::Array(paths)) => paths.iter().filter_map(Value::as_str).map(str::to_string).collect(),
            _ => Vec::new(),
        };
        for path in paths {
            let path = root.join(path);
            match std::fs::metadata(&path) {
                Ok(metadata) if metadata.is_dir() => found.extend(plugin_dir(&path, &plugin, &mut seen)),
                Ok(metadata) if metadata.is_file() && path.extension().is_some_and(|ext| ext == "js") => {
                    found.extend(plugin_file(&path, &plugin, &mut seen));
                }
                _ => {}
            }
        }
    }
    found
}

pub(crate) fn all(cwd: &Path) -> Vec<Workflow> {
    if crate::config::safe_mode() {
        return built_in();
    }
    merge(built_in(), plugin_workflows(cwd), custom(cwd, false))
}

fn merge(bundled: Vec<Workflow>, plugins: Vec<Workflow>, custom: Vec<Workflow>) -> Vec<Workflow> {
    let mut by_name: Vec<Workflow> = Vec::new();
    for workflow in plugins {
        match by_name.iter().position(|known| known.name == workflow.name) {
            Some(index) if may_override(&workflow, Some(&by_name[index])) => by_name[index] = workflow,
            Some(_) => {}
            None => by_name.push(workflow),
        }
    }
    let plugins: Vec<Workflow> = by_name.into_iter()
        .filter(|workflow| may_override(workflow, bundled.iter().find(|known| known.name == workflow.name)))
        .collect();
    let custom: Vec<Workflow> = custom.into_iter()
        .filter(|workflow| may_override(workflow, plugins.iter().chain(&bundled).find(|known| known.name == workflow.name)))
        .collect();
    let plugins: Vec<Workflow> = plugins.into_iter().filter(|workflow| !custom.iter().any(|known| known.name == workflow.name)).collect();
    let mut list: Vec<Workflow> = bundled.into_iter()
        .filter(|workflow| !custom.iter().chain(&plugins).any(|known| known.name == workflow.name))
        .collect();
    list.extend(plugins);
    list.extend(custom);
    list
}

pub(super) fn saved_slash(cwd: &Path) -> Vec<CustomCommand> {
    custom(cwd, true).into_iter().filter_map(slash_command).collect()
}

fn slash_command(workflow: Workflow) -> Option<CustomCommand> {
    if !invocable_name(&workflow.name) { return None }
    let (scope, meta) = workflow.metadata?;
    let description = meta["description"].as_str()?;
    let mut prompt = format!("Run the {} workflow.\n\n{description}", Value::String(workflow.name.clone()));
    if let Some(when) = meta["whenToUse"].as_str().filter(|text| !text.is_empty()) {
        prompt.push_str("\n\n");
        prompt.push_str(when);
    }
    if let Some(phases) = meta["phases"].as_array().filter(|phases| !phases.is_empty()) {
        prompt.push_str("\n\nPhases:");
        for phase in phases {
            prompt.push_str("\n- ");
            prompt.push_str(phase["title"].as_str()?);
            if let Some(detail) = phase["detail"].as_str().filter(|text| !text.is_empty()) {
                prompt.push_str(": ");
                prompt.push_str(detail);
            }
        }
    }
    Some(CustomCommand {
        name: format!("/{}", workflow.name), description: description.into(), prompt,
        source: workflow.path?, scope: match scope { Scope::Project => CommandScope::Project, Scope::User => CommandScope::User },
        model: None, allowed_tools: None, disallowed_tools: None, plugin_repository: None,
        disable_model_invocation: false, workflow: true,
    })
}

pub(crate) fn invocable_name(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('/') && !name.chars().any(|ch| {
        crate::session_title::js_space(ch) || ch.is_control() || matches!(ch, '@' | '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}')
    })
}

pub(crate) fn not_found(name: &str, list: &[Workflow]) -> String {
    let names: Vec<&str> = list.iter().map(|workflow| workflow.name.as_str()).collect();
    let available = if names.is_empty() { "(none)".to_string() } else { names.join(", ") };
    format!("Workflow \"{name}\" not found. Available: {available}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn built_in_deep_research_matches_the_bundled_workflow() {
        let workflow = built_in().into_iter().find(|w| w.name == "deep-research").unwrap();
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/deep-research.js");
        assert_eq!(workflow.script.as_bytes(), fs::read(path).unwrap());
    }

    #[test]
    fn saved_prompt_uses_metadata_and_literal_arguments_without_script_contents() {
        let cwd = crate::platform::canonicalize(&std::env::temp_dir()).unwrap().join(format!("workflow-slash-{}", uuid::Uuid::new_v4()));
        use crate::platform::DirBuilderExt;
        let dir = cwd.join(".claude/workflows");
        fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).unwrap();
        let name = format!("review-{}", uuid::Uuid::new_v4().simple());
        let script = format!("export const meta = {{name:'{name}', description:'Review draft', whenToUse:'After editing', phases:[{{title:'Read', detail:'Use the draft'}}] }};\nreturn 'script-body-marker';");
        fs::write(dir.join("review.js"), script).unwrap();
        fs::write(dir.join("untypeable.js"), "export const meta = {name:'invalid@name', description:'Never listed'};\nreturn 0;").unwrap();
        fs::write(cwd.join("unrelated.js"), "export const meta = {name:'linked', description:'Never listed'};\nreturn 0;").unwrap();
        for path in [dir.join("review.js"), dir.join("untypeable.js"), cwd.join("unrelated.js")] {
            crate::platform::set_mode(&path, 0o600).unwrap();
        }
        let _ = crate::platform::symlink(cwd.join("unrelated.js"), dir.join("linked.js"));
        let commands: Vec<_> = load_dir(&dir, Scope::Project, true).into_iter().filter_map(slash_command).collect();
        assert!(commands.iter().all(|command| !matches!(command.name.as_str(), "/invalid@name" | "/linked")));
        let command = commands.iter().find(|command| command.name == format!("/{name}")).unwrap();
        let body = crate::commands::workflow_prompt(command, "  draft \"A\" $HOME  ");
        assert!(body.starts_with(&format!("Run the \"{name}\" workflow.\n\nReview draft\n\nAfter editing\n\nPhases:\n- Read: Use the draft")));
        assert!(body.contains(&format!(r#"Invoke: Workflow({{ name: "{name}", args: "draft \"A\" $HOME" }})"#)));
        assert!(!body.contains("script-body-marker"));
        fs::remove_dir_all(&cwd).unwrap();
    }

    #[test]
    fn plugin_workflows_are_named_for_their_plugin_and_yield_to_custom_ones() {
        let dir = crate::platform::canonicalize(&std::env::temp_dir()).unwrap().join(format!("workflow-plugin-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("audit.js"), "export const meta = {name:'audit', description:'Audit'};\nreturn 1;").unwrap();
        fs::write(dir.join("broken.js"), "not metadata").unwrap();
        fs::write(dir.join("notes.txt"), "export const meta = {name:'txt', description:'x'};").unwrap();
        let mut seen = HashSet::new();
        let plugins = plugin_dir(&dir, "kit", &mut seen);
        assert_eq!(plugins.iter().map(|workflow| workflow.name.as_str()).collect::<Vec<_>>(), ["kit:audit"]);
        assert!(plugins[0].path.is_none());
        assert!(plugin_file(&dir.join("audit.js"), "kit", &mut seen).is_none());
        let custom = |name: &str| Workflow { name: name.into(), path: Some(dir.join("c.js")), script: "return 1;".into(), metadata: None };
        let names = |list: Vec<Workflow>| list.into_iter().map(|workflow| workflow.name).collect::<Vec<_>>();
        assert_eq!(names(merge(built_in(), plugins.clone(), vec![custom("mine")])), ["deep-research", "kit:audit", "mine"]);
        assert_eq!(names(merge(built_in(), plugins, vec![custom("kit:audit")])), ["deep-research", "kit:audit"]);
        fs::remove_dir_all(&dir).unwrap();
    }
}
