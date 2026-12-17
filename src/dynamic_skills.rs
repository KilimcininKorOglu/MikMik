use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{json, Value};

#[derive(Clone)]
struct Loaded {
    dir: PathBuf,
    scope: String,
}

#[derive(Default)]
struct State {
    seen: BTreeSet<PathBuf>,
    loaded: Vec<Loaded>,
    triggers: Vec<Loaded>,
    pending: Vec<(Value, String)>,
    withheld: bool,
}

static STATE: Mutex<State> = Mutex::new(State { seen: BTreeSet::new(), loaded: Vec::new(), triggers: Vec::new(), pending: Vec::new(), withheld: false });

fn state() -> std::sync::MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|error| error.into_inner())
}

fn path_of(tool: &str, input: &Value, cwd: &Path) -> Option<PathBuf> {
    if !matches!(tool, "Read" | "Write" | "Edit" | "MultiEdit" | "NotebookEdit") {
        return None;
    }
    let path = input.get("file_path").or_else(|| input.get("notebook_path")).and_then(Value::as_str)?;
    let path = PathBuf::from(path);
    Some(if path.is_absolute() { path } else { cwd.join(path) })
}

fn withheld() -> bool {
    let mut guard = state();
    if (!guard.withheld && !crate::sandbox::Policy::session().active()) || !crate::flags::on("tengu_iridescent_feather") {
        return false;
    }
    if !guard.withheld {
        guard.withheld = true;
        crate::skills::debug_log_line("[skills] Skills in .claude/skills folders below the folder Claude Code started in or was moved to with /cd will not load until Claude Code restarts, even if the Bash sandbox is turned off, because sandboxed commands can write to those folders. To use such a skill, start Claude Code in its folder or /cd there.");
    }
    true
}

fn owned_prefixes(cwd: &Path) -> Vec<PathBuf> {
    let both = |path: PathBuf| -> Vec<PathBuf> {
        match crate::platform::canonicalize(&path) {
            Ok(real) if real != path => vec![path, real],
            _ => vec![path],
        }
    };
    let mut configs = vec![crate::config::config_dir()];
    if let Some(home) = crate::platform::home_dir() {
        configs.push(home.join(".claude"));
    }
    let plugins = configs.iter().flat_map(|config| ["plugins", "cowork_plugins"].map(|name| config.join(name))).flat_map(both);
    let synced = both(crate::config::config_dir().join("skills")).into_iter().flat_map(|skills| ["synced", ".trash", ".staging"].map(|name| skills.join(name)));
    plugins.chain(synced).chain(crate::nested_skill_owners::prefixes(cwd)).collect()
}

pub fn note_call(tool: &str, input: &Value, cwd: &Path) {
    let Some(file) = path_of(tool, input, cwd) else { return };
    crate::skills::activate_for_path(&file, cwd);
    if withheld() {
        return;
    }
    let owned = owned_prefixes(cwd);
    if owned.iter().any(|prefix| file.starts_with(prefix)) {
        crate::skills::debug_log_line("[skills] Skipped the nested skills search for a file in a sync-owned or plugin folder");
        return;
    }
    let mut dir = file.parent().map(Path::to_path_buf);
    while let Some(current) = dir {
        if !current.starts_with(cwd) || current == cwd {
            break;
        }
        let skills = current.join(".claude").join("skills");
        let mut guard = state();
        if guard.seen.insert(skills.clone()) && skills.is_dir() {
            let real = crate::platform::canonicalize(&skills).unwrap_or_else(|_| skills.clone());
            if owned.iter().any(|prefix| real.starts_with(prefix)) {
                crate::skills::debug_log_line(&format!("[skills] Skipped sync-owned skills dir (resolved): {}", skills.display()));
            } else {
                let scope = current.strip_prefix(cwd).map(|rel| rel.to_string_lossy().to_string()).unwrap_or_default();
                let found = Loaded { dir: skills, scope };
                guard.loaded.push(found.clone());
                guard.triggers.push(found);
            }
        }
        drop(guard);
        dir = current.parent().map(Path::to_path_buf);
    }
}

pub fn roots() -> Vec<PathBuf> {
    state().loaded.iter().map(|loaded| loaded.dir.clone()).collect()
}

pub fn skills() -> Vec<crate::skills::Skill> {
    let loaded = state().loaded.clone();
    loaded.iter().flat_map(|loaded| crate::skills::nested_skills(&loaded.dir, &loaded.scope)).collect()
}

fn announcement(display: &str, names: &[String], script: bool) -> String {
    let invocation = if script { "loadable with `tools.Skill` from a script" } else { "available via the Skill tool" };
    let mut text = format!("New skills discovered in {display}, now {invocation}:");
    for name in names {
        text.push_str("\n- ");
        text.push_str(name);
    }
    text
}

pub fn take(cwd: &Path, model: &str, skill_tool: bool) -> Option<(String, Value)> {
    let triggers = std::mem::take(&mut state().triggers);
    if triggers.is_empty() || !skill_tool {
        return None;
    }
    let all = crate::skills::discover(cwd);
    let mut texts = Vec::new();
    let mut records = Vec::new();
    for found in triggers {
        let names: Vec<String> = crate::skills::nested_skills(&found.dir, &found.scope)
            .into_iter()
            .filter(|skill| !skill.disable_model_invocation && !skill.hidden)
            .map(|skill| skill.name)
            .collect();
        if names.is_empty() {
            continue;
        }
        let display = found.dir.strip_prefix(cwd).unwrap_or(&found.dir).to_string_lossy().to_string();
        let announced = announcement(&display, &names, crate::code_mode::enabled());
        records.push((json!({"type": "dynamic_skill", "skillDir": found.dir, "skillNames": names, "displayPath": display}), announced.clone()));
        texts.push(announced);
        let entries: Vec<crate::skills::ListingEntry> = crate::skills::entries(&all, &[]).into_iter().filter(|entry| names.contains(&entry.name)).collect();
        if entries.is_empty() {
            continue;
        }
        let content = crate::skills::listing_content(&entries, model, cwd);
        let content = content.trim_end();
        let digests: Vec<String> = entries.iter().map(crate::skills::ListingEntry::digest).collect();
        let mut attachment = crate::transcript::attach_skill_listing(content, entries.iter().map(|entry| entry.name.clone()).collect(), digests);
        let listing = crate::skill_delta::addition(&mut attachment, content);
        records.push((attachment, listing.clone()));
        texts.push(listing);
    }
    if texts.is_empty() {
        return None;
    }
    state().pending.extend(records);
    let frame = json!({
        "type": "system",
        "subtype": "commands_changed",
        "commands": crate::sdk_control::initialize::commands_listing(cwd, model),
    });
    Some((texts.join("\n\n"), frame))
}

pub fn take_pending() -> Vec<(Value, String)> {
    std::mem::take(&mut state().pending)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_skill_instructions_follow_the_calling_mode() {
        let names = ["review".into(), "check".into()];
        assert_eq!(announcement("pkg/.claude/skills", &names, true),
            "New skills discovered in pkg/.claude/skills, now loadable with `tools.Skill` from a script:\n- review\n- check");
        assert_eq!(announcement("pkg/.claude/skills", &names, false),
            "New skills discovered in pkg/.claude/skills, now available via the Skill tool:\n- review\n- check");
    }

    #[test]
    fn only_file_tools_name_a_path() {
        let cwd = Path::new("/w");
        assert!(path_of("Bash", &json!({"file_path": "/x"}), cwd).is_none());
        assert_eq!(path_of("Read", &json!({"file_path": "/x/y"}), cwd), Some(PathBuf::from("/x/y")));
        assert_eq!(path_of("Read", &json!({"file_path": "a/b"}), cwd), Some(PathBuf::from("/w/a/b")));
        assert_eq!(path_of("NotebookEdit", &json!({"notebook_path": "/n.ipynb"}), cwd), Some(PathBuf::from("/n.ipynb")));
    }

    #[test]
    fn a_folder_is_looked_at_once_and_the_working_directory_is_left_to_discovery() {
        let base = std::env::temp_dir().join(format!("dyn-skills-{}", std::process::id()));
        let nested = base.join("sub").join(".claude").join("skills");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir_all(base.join(".claude").join("skills")).unwrap();
        let file = base.join("sub").join("a.txt");
        note_call("Read", &json!({"file_path": file}), &base);
        note_call("Read", &json!({"file_path": file}), &base);
        let found: Vec<PathBuf> = state().triggers.iter().map(|loaded| loaded.dir.clone()).filter(|dir| dir.starts_with(&base)).collect();
        assert_eq!(found, vec![nested]);
        let _ = std::fs::remove_dir_all(&base);
    }
}
