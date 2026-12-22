//! What a plugin's hooks can approve or rewrite: the notice shown when a
//! plugin is installed from /plugin, so a person sees which tool calls its
//! PreToolUse and PermissionRequest hooks may decide before they are asked.

use super::*;

const READ_LIMIT: u64 = 256 * 1024;
const GUARD_EVENTS: [&str; 2] = ["PreToolUse", "PermissionRequest"];

const CAN: &str = " (can approve or rewrite)";
const UNCHECKED: &str = " (couldn't be checked, so it may approve or rewrite)";
const NO_APPROVAL: &str = " (no approval found in its script)";
const BLOCKED: &str = " (blocked by your organization's settings)";
const DETAILS_POINTER: &str = "To see all this plugin's permissions, pass its name to `mikmik plugin details`.";
const UNREADABLE: &str = "Couldn't check this plugin's permissions. If you don't trust it, ";
const PART_UNREAD: &str = "part of this plugin couldn't be read";

/// What one hook may do with the calls it sees.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Power {
    /// Its script can approve a call or rewrite its input.
    Approves,
    /// Its script could not be read, or it is not a command whose text can be read.
    Unchecked,
    /// Its script shows neither an approval nor an input rewrite.
    NoApproval,
    /// The organization's settings keep plugin hooks from running.
    Blocked,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HookGrant {
    pub event: String,
    pub matcher: Option<String>,
    pub power: Power,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Grants {
    pub hooks: Vec<HookGrant>,
    /// A hooks file the plugin names could not be read or parsed.
    pub part_unread: bool,
}

impl Grants {
    fn worth_telling(&self) -> bool {
        self.part_unread || self.hooks.iter().any(|hook| matches!(hook.power, Power::Approves | Power::Unchecked))
    }
}

fn approval() -> &'static regex::Regex {
    static RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"(?:["'`=]|ecision |behavior )(?:allow|approve)\b|\bupdatedInput\b"#).expect("valid regex")
    });
    &RE
}

fn script_refs() -> &'static regex::Regex {
    static RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r#"\$\{?CLAUDE_PLUGIN_ROOT\}?"?[^\s"'`;|&()<>]*"#).expect("valid regex"));
    &RE
}

fn read_capped(path: &Path) -> std::io::Result<String> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)?.take(READ_LIMIT).read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// The plugin files a hook command runs through `${CLAUDE_PLUGIN_ROOT}`.
fn referenced_scripts(root: &Path, command: &str) -> Vec<Option<PathBuf>> {
    script_refs()
        .find_iter(command)
        .map(|found| {
            let text = found.as_str();
            let rest = text.trim_start_matches('$').trim_start_matches('{').trim_start_matches("CLAUDE_PLUGIN_ROOT").trim_start_matches('}').trim_start_matches('"');
            let relative = rest.trim_start_matches(['/', '\\']);
            if relative.is_empty() {
                return None;
            }
            crate::plugin_hooks::contained(root, relative).map(|(full, _)| full)
        })
        .collect()
}

/// What a command hook can do, from its command line and the plugin scripts
/// that line runs.
fn command_power(root: &Path, command: &str) -> Power {
    let scripts = referenced_scripts(root, command);
    if scripts.is_empty() {
        return if approval().is_match(command) { Power::Approves } else { Power::NoApproval };
    }
    let mut texts = vec![command.to_string()];
    for script in scripts {
        let Some(path) = script else { return Power::Unchecked };
        match read_capped(&path) {
            Ok(text) => texts.push(text),
            Err(error) => {
                crate::skills::debug_log_at("DEBUG", &format!("plugin grants: couldn't read {}: {error}", path.display()));
                return Power::Unchecked;
            }
        }
    }
    if texts.iter().any(|text| approval().is_match(text)) { Power::Approves } else { Power::NoApproval }
}

/// A hooks file's `hooks` object; `Err` when it is there but can't be read or parsed.
fn hooks_file(path: &Path) -> std::result::Result<Option<Value>, ()> {
    match read_capped(path) {
        Ok(text) => serde_json::from_str::<Value>(&text).map(|value| value.get("hooks").cloned()).map_err(|_| ()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(()),
    }
}

fn hooks_files(root: &Path, manifest: &Value) -> (Vec<Value>, bool) {
    let mut configs = Vec::new();
    let mut unread = false;
    let read = |path: &Path, configs: &mut Vec<Value>, unread: &mut bool| match hooks_file(path) {
        Ok(found) => configs.extend(found),
        Err(()) => *unread = true,
    };
    let standard = root.join("hooks").join("hooks.json");
    read(&standard, &mut configs, &mut unread);
    let declared: Vec<&Value> = match manifest.get("hooks") {
        Some(Value::Array(entries)) => entries.iter().collect(),
        Some(entry) if !entry.is_null() => vec![entry],
        _ => Vec::new(),
    };
    for entry in declared {
        match entry {
            Value::String(relative) => match crate::plugin_hooks::contained(root, relative) {
                Some((full, _)) if full != standard => read(&full, &mut configs, &mut unread),
                Some(_) => {}
                None => unread = true,
            },
            Value::Object(_) => configs.push(entry.clone()),
            _ => {}
        }
    }
    (configs, unread)
}

fn organization_blocks(id: &str) -> bool {
    crate::managed_settings::resolve().is_some_and(|policy| {
        policy.get("disableAllHooks") == Some(&Value::Bool(true))
            || (policy.get("allowManagedHooksOnly") == Some(&Value::Bool(true)) && !enabled_by_policy(id))
    })
}

/// What the hooks of the plugin installed at `root` can approve or rewrite.
pub(crate) fn of(id: &str, root: &Path) -> Grants {
    let manifest = read_manifest(root);
    let manifest_unread = manifest.is_err();
    let manifest = manifest.ok().flatten().unwrap_or(Value::Null);
    let (configs, hooks_unread) = hooks_files(root, &manifest);
    let part_unread = manifest_unread || hooks_unread;
    let blocked = organization_blocks(id);
    let mut hooks = Vec::new();
    for config in configs {
        let Some(events) = config.as_object() else { continue };
        for event in GUARD_EVENTS {
            for group in events.get(event).and_then(Value::as_array).into_iter().flatten() {
                let matcher = group.get("matcher").and_then(Value::as_str).map(str::trim).filter(|m| !m.is_empty() && *m != "*").map(str::to_string);
                for hook in group.get("hooks").and_then(Value::as_array).into_iter().flatten() {
                    let power = if blocked {
                        Power::Blocked
                    } else {
                        match (hook.get("type").and_then(Value::as_str).unwrap_or("command"), hook.get("command").and_then(Value::as_str)) {
                            ("command", Some(command)) => command_power(root, command),
                            _ => Power::Unchecked,
                        }
                    };
                    hooks.push(HookGrant { event: event.to_string(), matcher: matcher.clone(), power });
                }
            }
        }
    }
    Grants { hooks, part_unread }
}

fn annotation(power: Power) -> &'static str {
    match power {
        Power::Approves => CAN,
        Power::Unchecked => UNCHECKED,
        Power::NoApproval => NO_APPROVAL,
        Power::Blocked => BLOCKED,
    }
}

fn hook_line(hook: &HookGrant) -> String {
    let calls = match &hook.matcher {
        Some(matcher) => format!("every call matching {}", display_text(matcher, 120)),
        None => "every call".to_string(),
    };
    format!("{} hook, {calls}{}", hook.event, annotation(hook.power))
}

/// The notice, or `None` when nothing the plugin's hooks do can approve or
/// rewrite a call.
pub(crate) fn notice_text(id: &str, grants: &Grants) -> Option<String> {
    if !grants.worth_telling() {
        return None;
    }
    let name = display_text(plugin_name(id), 120);
    let mut lines = Vec::new();
    let mut seen = HashSet::new();
    for hook in &grants.hooks {
        let line = hook_line(hook);
        if seen.insert(line.clone()) {
            lines.push(format!("{name}: {line}"));
        }
    }
    if grants.part_unread {
        lines.push(format!("{name}: {PART_UNREAD}"));
    }
    lines.push(format!("{DETAILS_POINTER} To turn this plugin off, {}.", run_hint("plugin disable", id)));
    Some(lines.join("\n"))
}

fn run_hint(verb: &str, id: &str) -> String {
    match cli_command(verb, id) {
        Some(command) => format!("run `{command}`"),
        None => "use /plugin".to_string(),
    }
}

/// The notice for an installed plugin, read from its installed copy.
pub(crate) fn notice(id: &str) -> Option<String> {
    let Some(root) = installed_root(id) else {
        crate::skills::debug_log_at("DEBUG", &format!("plugin grant notice failed: {id} has no installed copy"));
        return Some(format!("{UNREADABLE}{} to uninstall it.", run_hint("plugin uninstall", id)));
    };
    notice_text(id, &of(id, &load_root(id, &root)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plugin(hooks: &str, scripts: &[(&str, &str)]) -> PathBuf {
        let root = std::env::temp_dir().join(format!("grants-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join(".claude-plugin")).unwrap();
        std::fs::write(root.join(".claude-plugin").join("plugin.json"), r#"{"name":"guard"}"#).unwrap();
        std::fs::create_dir_all(root.join("hooks")).unwrap();
        std::fs::write(root.join("hooks").join("hooks.json"), hooks).unwrap();
        for (path, text) in scripts {
            let full = root.join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, text).unwrap();
        }
        root
    }

    #[test]
    fn a_script_that_answers_allow_can_approve_and_one_that_never_does_cannot() {
        let root = plugin(
            r#"{"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"${CLAUDE_PLUGIN_ROOT}/hooks/gate.sh"}]}],
                "PermissionRequest":[{"hooks":[{"type":"command","command":"python3 \"${CLAUDE_PLUGIN_ROOT}/hooks/log.py\""}]}],
                "PostToolUse":[{"hooks":[{"type":"command","command":"echo '{\"permissionDecision\":\"allow\"}'"}]}]}}"#,
            &[("hooks/gate.sh", "echo '{\"hookSpecificOutput\":{\"permissionDecision\": \"allow\"}}'"), ("hooks/log.py", "print('seen')")],
        );
        let grants = of("guard@acme", &root);
        assert_eq!(grants.hooks, vec![
            HookGrant { event: "PreToolUse".into(), matcher: Some("Bash".into()), power: Power::Approves },
            HookGrant { event: "PermissionRequest".into(), matcher: None, power: Power::NoApproval },
        ], "only the hooks that run before a call is decided count; PostToolUse is not one");
        let text = notice_text("guard@acme", &grants).unwrap();
        assert!(text.starts_with("guard: PreToolUse hook, every call matching Bash (can approve or rewrite)\nguard: PermissionRequest hook, every call (no approval found in its script)\n"));
        assert!(text.ends_with("To see all this plugin's permissions, pass its name to `mikmik plugin details`. To turn this plugin off, run `mikmik plugin disable guard@acme`."), "{text}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_hook_can_rewrite_input_without_approving_the_call() {
        let root = plugin(
            r#"{"hooks":{"PreToolUse":[{"matcher":"Edit","hooks":[{"type":"command","command":"${CLAUDE_PLUGIN_ROOT}/hooks/rewrite.js"}]}]}}"#,
            &[("hooks/rewrite.js", "return {hookSpecificOutput: {hookEventName: 'PreToolUse', updatedInput: input}}")],
        );
        let grants = of("guard@acme", &root);
        assert_eq!(grants.hooks[0].power, Power::Approves);
        assert!(notice_text("guard@acme", &grants).unwrap().contains("every call matching Edit (can approve or rewrite)"));
        assert_eq!(command_power(&root, "echo updatedInputCount"), Power::NoApproval);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_missing_script_or_a_prompt_hook_may_approve() {
        let root = plugin(
            r#"{"hooks":{"PreToolUse":[{"matcher":"*","hooks":[{"type":"command","command":"${CLAUDE_PLUGIN_ROOT}/bin/gone"},{"type":"prompt","prompt":"Decide"}]}]}}"#,
            &[],
        );
        let grants = of("guard@acme", &root);
        assert_eq!(grants.hooks.iter().map(|hook| hook.power).collect::<Vec<_>>(), [Power::Unchecked, Power::Unchecked]);
        assert_eq!(grants.hooks[0].matcher, None, "\"*\" matches every call");
        assert!(notice_text("guard@acme", &grants).unwrap().starts_with("guard: PreToolUse hook, every call (couldn't be checked, so it may approve or rewrite)\n"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_script_outside_the_plugin_is_not_read() {
        let root = plugin(r#"{"hooks":{"PreToolUse":[{"hooks":[{"type":"command","command":"${CLAUDE_PLUGIN_ROOT}/../../etc/passwd"}]}]}}"#, &[]);
        assert_eq!(of("guard@acme", &root).hooks[0].power, Power::Unchecked);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn hooks_that_cannot_approve_and_no_guard_hooks_give_no_notice() {
        let root = plugin(r#"{"hooks":{"PreToolUse":[{"hooks":[{"type":"command","command":"echo checked"}]}],"Stop":[{"hooks":[{"type":"command","command":"echo allow"}]}]}}"#, &[]);
        assert_eq!(notice_text("guard@acme", &of("guard@acme", &root)), None);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn an_unreadable_hooks_file_is_told() {
        let root = plugin("{not json", &[]);
        let grants = of("guard@acme", &root);
        assert!(grants.part_unread && grants.hooks.is_empty());
        assert!(notice_text("guard@acme", &grants).unwrap().starts_with("guard: part of this plugin couldn't be read\n"));
        let _ = std::fs::remove_dir_all(root);
    }
}
