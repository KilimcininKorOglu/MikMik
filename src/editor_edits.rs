use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::config;
use crate::console;

const IN_SESSION: &str = "This setting cannot be changed from an editor started inside a Claude Code session. Start the editor outside the session and try again.";

struct EditCommand {
    name: &'static str,
    help: &'static str,
    limit: usize,
}

const COMMANDS: [EditCommand; 6] = [
    EditCommand { name: "edit-hook", help: include_str!("../assets/subhelp/edit-hook.txt"), limit: 524288 },
    EditCommand {
        name: "edit-permission-rules",
        help: include_str!("../assets/subhelp/edit-permission-rules.txt"),
        limit: 2097152,
    },
    EditCommand {
        name: "edit-memory-settings",
        help: include_str!("../assets/subhelp/edit-memory-settings.txt"),
        limit: 4096,
    },
    EditCommand {
        name: "edit-skill-overrides",
        help: include_str!("../assets/subhelp/edit-skill-overrides.txt"),
        limit: 4096,
    },
    EditCommand {
        name: "edit-sandbox-settings",
        help: include_str!("../assets/subhelp/edit-sandbox-settings.txt"),
        limit: 4096,
    },
    EditCommand {
        name: "edit-chrome-settings",
        help: include_str!("../assets/subhelp/edit-chrome-settings.txt"),
        limit: 4096,
    },
];

pub fn is_edit_command(word: &str) -> bool {
    COMMANDS.iter().any(|command| command.name == word)
}

pub fn run(
    name: &str,
    args: &[String],
    positional_only: bool,
    flag_settings: Option<&str>,
    setting_sources: Option<&str>,
) -> i32 {
    let Some(command) = COMMANDS.iter().find(|command| command.name == name) else {
        return 1;
    };
    if let Err(code) = parse_leaf(args, positional_only, command.help, &["--json"], Some("--json"), true, name) {
        return code;
    }
    config::init_global_config();
    if std::io::stdin().is_terminal() {
        return refuse(&format!(
            "claude {name} reads one JSON edit from stdin; it is run by the VS Code extension, not by hand"
        ));
    }
    if crate::env_registry::env_bool("CLAUDE_CODE_CHILD_SESSION") {
        return refuse(IN_SESSION);
    }
    let text = if name == "edit-hook" { read_stdin_text(command.limit) } else { read_stdin_bytes(command.limit) };
    let Some(edit) = text.as_deref().and_then(parse_json) else {
        return refuse(&format!("claude {name}: stdin is not a JSON edit"));
    };
    let ctx = if name == "edit-sandbox-settings" {
        Ctx::sandbox(flag_settings, setting_sources)
    } else {
        Ctx::new(flag_settings, setting_sources)
    };
    if name == "edit-hook" {
        return match crate::editor_hooks::run(&ctx, &edit) {
            Ok(()) => {
                println!("{{\"ok\":true}}");
                0
            }
            Err(failure) => {
                println!("{}", failure.json());
                refuse(&failure.error)
            }
        };
    }
    if name == "edit-permission-rules" {
        let (answer, error) = crate::editor_permissions::run(&ctx, &edit);
        println!("{}", js_string(&answer));
        return error.as_deref().map_or(0, refuse);
    }
    let outcome = match name {
        "edit-memory-settings" => memory_edit(&ctx, &edit),
        "edit-skill-overrides" => skill_edit(&ctx, &edit),
        "edit-sandbox-settings" => crate::sandbox_cmd::settings_edit(&ctx, &edit),
        _ => chrome_edit(&edit),
    };
    match outcome {
        Ok(answer) => {
            println!("{}", js_string(&answer));
            0
        }
        Err(error) => refuse(&error),
    }
}

fn refuse(message: &str) -> i32 {
    console::cli_failure(message);
    1
}

pub(crate) fn parse_leaf(
    args: &[String],
    positional_only: bool,
    help: &str,
    known: &[&str],
    mandatory: Option<&str>,
    strict: bool,
    name: &str,
) -> Result<Vec<String>, i32> {
    let mut seen: Vec<String> = Vec::new();
    let mut unknown: Vec<String> = Vec::new();
    let mut operands: Vec<String> = Vec::new();
    if positional_only {
        operands.extend(args.iter().cloned());
    } else {
        let mut to_unknown = false;
        for (index, arg) in args.iter().enumerate() {
            if arg == "--" {
                let dest = if to_unknown { &mut unknown } else { &mut operands };
                if to_unknown {
                    dest.push(arg.clone());
                }
                dest.extend(args[index + 1..].iter().cloned());
                break;
            }
            if known.contains(&arg.as_str()) {
                seen.push(arg.clone());
                continue;
            }
            if arg.len() > 1 && arg.starts_with('-') {
                to_unknown = true;
                unknown.push(arg.clone());
                continue;
            }
            if to_unknown {
                unknown.push(arg.clone());
            } else {
                operands.push(arg.clone());
            }
        }
    }
    if unknown.iter().any(|arg| arg == "--help" || arg == "-h") {
        print!("{help}");
        return Err(0);
    }
    if let Some(option) = mandatory {
        if !seen.iter().any(|flag| flag == option) {
            eprintln!("error: required option '{option}' not specified");
            return Err(1);
        }
    }
    if let Some(flag) = unknown.first() {
        let message = match flag.strip_prefix("--") {
            Some(long) => crate::unknown_option(long, &crate::OptionSurface::parse(help)),
            None => format!("error: unknown option '{flag}'"),
        };
        eprintln!("{message}");
        return Err(1);
    }
    if strict && !operands.is_empty() {
        eprintln!(
            "error: too many arguments for '{name}'. Expected 0 arguments but got {}.",
            operands.len()
        );
        return Err(1);
    }
    Ok(seen)
}

fn read_stdin_text(limit: usize) -> Option<String> {
    let mut bytes = Vec::new();
    std::io::stdin().lock().read_to_end(&mut bytes).ok()?;
    let text = decode(&bytes);
    (text.encode_utf16().count() <= limit).then_some(text)
}

fn read_stdin_bytes(limit: usize) -> Option<String> {
    let mut bytes = Vec::new();
    std::io::stdin().lock().take(limit as u64 + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() <= limit).then(|| decode(&bytes))
}

fn decode(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    text.strip_prefix('\u{FEFF}').unwrap_or(&text).to_string()
}

fn parse_json(text: &str) -> Option<Value> {
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    if text.is_empty() {
        return None;
    }
    serde_json::from_str::<Value>(text).ok().filter(|value| !value.is_null())
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Source {
    User,
    Project,
    Local,
}

impl Source {
    pub(crate) const ALL: [Source; 3] = [Source::User, Source::Project, Source::Local];

    pub(crate) fn parse(name: &str) -> Option<Source> {
        match name {
            "userSettings" => Some(Source::User),
            "projectSettings" => Some(Source::Project),
            "localSettings" => Some(Source::Local),
            _ => None,
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Source::User => "userSettings",
            Source::Project => "projectSettings",
            Source::Local => "localSettings",
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Source::User => "user settings",
            Source::Project => "shared project settings",
            Source::Local => "project local settings",
        }
    }

    fn cli_name(self) -> &'static str {
        match self {
            Source::User => "user",
            Source::Project => "project",
            Source::Local => "local",
        }
    }
}

enum Stored {
    Absent,
    Object(Map<String, Value>),
    Array(Value),
    Scalar,
    InvalidJson,
    Unreadable(String),
}

pub(crate) struct Ctx {
    pub(crate) cwd: PathBuf,
    allowed: Option<Vec<String>>,
    pub(crate) flag: Option<Map<String, Value>>,
    pub(crate) policy: Option<Map<String, Value>>,
    pub(crate) policy_unreadable: bool,
}

impl Ctx {
    pub(crate) fn sandbox(flag_settings: Option<&str>, setting_sources: Option<&str>) -> Ctx {
        let policy = crate::managed_settings::resolve();
        Self::with_policy(flag_settings, setting_sources, policy, crate::managed_settings::policy_unreadable())
    }

    fn new(flag_settings: Option<&str>, setting_sources: Option<&str>) -> Ctx {
        let (policy, policy_unreadable) = match std::fs::read_to_string(config::managed_settings_path()) {
            Ok(text) => match serde_json::from_str::<Value>(&text) {
                Ok(Value::Object(object)) => (Some(object), false),
                _ => (None, true),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (None, false),
            Err(_) => (None, true),
        };
        Self::with_policy(flag_settings, setting_sources, policy, policy_unreadable)
    }

    fn with_policy(flag_settings: Option<&str>, setting_sources: Option<&str>, policy: Option<Map<String, Value>>, policy_unreadable: bool) -> Ctx {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let flag = flag_settings.and_then(|value| {
            let trimmed = value.trim();
            let text = if trimmed.starts_with('{') && trimmed.ends_with('}') {
                Some(value.to_string())
            } else {
                std::fs::read_to_string(cwd.join(value)).ok()
            };
            text.and_then(|text| serde_json::from_str::<Value>(&text).ok()).and_then(into_object)
        });
        let allowed = setting_sources.map(|list| {
            list.split(',').map(|name| name.trim().to_string()).filter(|name| !name.is_empty()).collect()
        });
        Ctx { cwd, allowed, flag, policy, policy_unreadable }
    }

    pub(crate) fn enabled(&self, source: Source) -> bool {
        self.allowed.as_ref().map_or(true, |names| names.iter().any(|name| name == source.cli_name()))
    }

    pub(crate) fn path(&self, source: Source) -> PathBuf {
        match source {
            Source::User => {
                let cowork = crate::env_registry::env_bool("CLAUDE_CODE_USE_COWORK_PLUGINS");
                config::config_dir().join(if cowork { "cowork_settings.json" } else { "settings.json" })
            }
            Source::Project => self.cwd.join(".claude").join("settings.json"),
            Source::Local => config::local_settings_file(&self.cwd),
        }
    }

    fn stored(&self, source: Source) -> Stored {
        read_stored(&self.path(source))
    }

    pub(crate) fn settings(&self, source: Source) -> Option<Map<String, Value>> {
        match self.stored(source) {
            Stored::Object(object) => Some(object),
            _ => None,
        }
    }

    pub(crate) fn has_errors(&self, source: Source) -> bool {
        matches!(self.stored(source), Stored::InvalidJson | Stored::Unreadable(_) | Stored::Array(_) | Stored::Scalar)
    }

    pub(crate) fn merged(&self) -> Map<String, Value> {
        let mut merged = Map::new();
        for source in Source::ALL {
            if self.enabled(source) {
                if let Some(settings) = self.settings(source) {
                    merge_settings(&mut merged, &settings);
                }
            }
        }
        for tier in [&self.flag, &self.policy].into_iter().flatten() {
            merge_settings(&mut merged, tier);
        }
        merged
    }

    pub(crate) fn update(
        &self,
        source: Source,
        updater: impl FnOnce(Option<&Map<String, Value>>) -> Option<Patch>,
    ) -> Result<(), String> {
        let path = self.path(source);
        let stored = read_stored(&path);
        let (existing, array) = match stored {
            Stored::Absent | Stored::Scalar => (None, None),
            Stored::Object(object) => (Some(config::settings_for_write(object)), None),
            Stored::Array(array) => (None, Some(array)),
            Stored::InvalidJson => {
                return Err(format!("Invalid JSON syntax in settings file at {}", path.display()));
            }
            Stored::Unreadable(error) => {
                return Err(format!("Failed to read raw settings from {}: {error}", path.display()));
            }
        };
        let Some(patch) = updater(existing.as_ref()) else {
            return Ok(());
        };
        let root = match array {
            Some(array) => array,
            None => {
                let mut base = existing.unwrap_or_default();
                apply_patch(&mut base, patch);
                Value::Object(base)
            }
        };
        let mut text = serde_json::to_string_pretty(&js_numbers(&root)).map_err(|error| error.to_string())?;
        text.push('\n');
        config::write_private_atomic(&path, text.as_bytes()).map_err(|error| error.to_string())?;
        if source == Source::Local {
            config::queue_local_settings_gitignore_rule(&self.cwd);
            config::await_local_settings_gitignore_rules(std::time::Duration::from_millis(5000));
        }
        Ok(())
    }
}

fn read_stored(path: &Path) -> Stored {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let text = text.strip_prefix('\u{FEFF}').unwrap_or(&text);
            if text.trim().is_empty() {
                return Stored::Object(Map::new());
            }
            match serde_json::from_str::<Value>(text) {
                Ok(Value::Object(object)) => Stored::Object(object),
                Ok(array @ Value::Array(_)) => Stored::Array(array),
                Ok(_) => Stored::Scalar,
                Err(_) => Stored::InvalidJson,
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Stored::Absent,
        Err(error) => Stored::Unreadable(error.to_string()),
    }
}

fn into_object(value: Value) -> Option<Map<String, Value>> {
    match value {
        Value::Object(object) => Some(object),
        _ => None,
    }
}

fn merge_settings(target: &mut Map<String, Value>, source: &Map<String, Value>) {
    for (key, value) in source {
        let merged_in_place = match (target.get_mut(key), value) {
            (Some(Value::Object(existing)), Value::Object(incoming)) => {
                merge_settings(existing, incoming);
                true
            }
            (Some(Value::Array(existing)), Value::Array(incoming)) if key != "fallbackModel" => {
                for item in incoming {
                    let repeated_scalar = !item.is_object() && !item.is_array() && existing.contains(item);
                    if !repeated_scalar {
                        existing.push(item.clone());
                    }
                }
                true
            }
            _ => false,
        };
        if !merged_in_place {
            target.insert(key.clone(), value.clone());
        }
    }
}

pub(crate) enum Patch {
    Put(Value),
    Remove,
    Merge(Vec<(String, Patch)>),
}

impl Patch {
    pub(crate) fn object(entries: Vec<(&str, Patch)>) -> Patch {
        Patch::Merge(entries.into_iter().map(|(key, patch)| (key.to_string(), patch)).collect())
    }
}

fn apply_patch(target: &mut Map<String, Value>, patch: Patch) {
    let Patch::Merge(entries) = patch else { return };
    for (key, entry) in entries {
        match entry {
            Patch::Remove => {
                target.shift_remove(&key);
            }
            Patch::Put(Value::Object(object)) => {
                apply_patch_value(target, key, Patch::Merge(object.into_iter().map(|(k, v)| (k, Patch::Put(v))).collect()));
            }
            Patch::Put(value) => {
                target.insert(key, value);
            }
            merge @ Patch::Merge(_) => apply_patch_value(target, key, merge),
        }
    }
}

fn apply_patch_value(target: &mut Map<String, Value>, key: String, merge: Patch) {
    let handled = match target.get_mut(&key) {
        Some(Value::Object(existing)) => {
            apply_patch(existing, merge);
            return;
        }
        Some(Value::Array(_)) => true,
        _ => false,
    };
    if !handled {
        let mut fresh = Map::new();
        apply_patch(&mut fresh, merge);
        target.insert(key, Value::Object(fresh));
    }
}

pub(crate) fn js_numbers(value: &Value) -> Value {
    match value {
        Value::Number(number) if number.is_f64() => {
            let float = number.as_f64().unwrap_or_default();
            if float.fract() == 0.0 && float.abs() < 9_007_199_254_740_992.0 {
                json!(float as i64)
            } else {
                value.clone()
            }
        }
        Value::Array(items) => Value::Array(items.iter().map(js_numbers).collect()),
        Value::Object(object) => Value::Object(object.iter().map(|(key, item)| (key.clone(), js_numbers(item))).collect()),
        _ => value.clone(),
    }
}

pub(crate) fn js_string(value: &Value) -> String {
    serde_json::to_string(&js_numbers(value)).unwrap_or_default()
}

#[derive(Clone, Debug)]
pub(crate) enum Seg {
    Key(String),
    Index(usize),
}

impl std::fmt::Display for Seg {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Seg::Key(key) => f.write_str(key),
            Seg::Index(index) => write!(f, "{index}"),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Issue {
    pub(crate) path: Vec<Seg>,
    pub(crate) code: &'static str,
    pub(crate) message: String,
}

impl Issue {
    pub(crate) fn new(path: Vec<Seg>, code: &'static str, message: String) -> Issue {
        Issue { path, code, message }
    }

    pub(crate) fn dotted(&self) -> String {
        self.path.iter().map(Seg::to_string).collect::<Vec<_>>().join(".")
    }
}

pub(crate) fn received(value: Option<&Value>) -> &'static str {
    match value {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    }
}

pub(crate) fn invalid_type(path: Vec<Seg>, expected: &str, value: Option<&Value>) -> Issue {
    Issue::new(path, "invalid_type", format!("Invalid input: expected {expected}, received {}", received(value)))
}

pub(crate) fn invalid_option(path: Vec<Seg>, options: &[&str]) -> Issue {
    let list = options.iter().map(|option| format!("\"{option}\"")).collect::<Vec<_>>().join("|");
    Issue::new(path, "invalid_value", format!("Invalid option: expected one of {list}"))
}

pub(crate) fn unrecognized(path: Vec<Seg>, object: &Map<String, Value>, shape: &[&str]) -> Option<Issue> {
    let keys: Vec<String> =
        object.keys().filter(|key| !shape.contains(&key.as_str())).map(|key| format!("\"{key}\"")).collect();
    if keys.is_empty() {
        return None;
    }
    let plural = if keys.len() > 1 { "s" } else { "" };
    Some(Issue::new(path, "unrecognized_keys", format!("Unrecognized key{plural}: {}", keys.join(", "))))
}

pub(crate) fn key(name: &str) -> Vec<Seg> {
    vec![Seg::Key(name.to_string())]
}

pub(crate) fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

pub(crate) fn js_trim(text: &str) -> &str {
    let space = |c: char| {
        matches!(
            c,
            '\t' | '\n' | '\u{0B}' | '\u{0C}' | '\r' | ' ' | '\u{A0}' | '\u{1680}' | '\u{2000}'..='\u{200A}'
                | '\u{2028}' | '\u{2029}' | '\u{202F}' | '\u{205F}' | '\u{3000}' | '\u{FEFF}'
        )
    };
    text.trim_matches(space)
}

fn optional_bool(object: &Map<String, Value>, name: &str) -> Result<Option<bool>, Issue> {
    match object.get(name) {
        None => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        other => Err(invalid_type(key(name), "boolean", other)),
    }
}

const MEMORY_KEYS: [&str; 2] = ["autoMemoryEnabled", "autoDreamEnabled"];

fn memory_edit(ctx: &Ctx, edit: &Value) -> Result<Value, String> {
    let written = parse_memory(edit).map_err(|issue| {
        if issue.path.is_empty() {
            format!("Not a memory settings edit: {}.", issue.message)
        } else {
            format!("Not a memory settings edit ({}: {}).", issue.dotted(), issue.message)
        }
    })?;
    let patch = written.clone();
    ctx.update(Source::User, move |_| {
        Some(Patch::Merge(patch.into_iter().map(|(key, value)| (key, Patch::Put(value))).collect()))
    })?;
    Ok(json!({"ok": true, "written": written}))
}

fn parse_memory(edit: &Value) -> Result<Map<String, Value>, Issue> {
    let Value::Object(object) = edit else {
        return Err(invalid_type(Vec::new(), "object", Some(edit)));
    };
    let mut written = Map::new();
    for name in MEMORY_KEYS {
        if let Some(value) = optional_bool(object, name)? {
            written.insert(name.to_string(), Value::Bool(value));
        }
    }
    if let Some(issue) = unrecognized(Vec::new(), object, &MEMORY_KEYS) {
        return Err(issue);
    }
    if written.is_empty() {
        return Err(Issue::new(
            Vec::new(),
            "custom",
            "it sets none of autoMemoryEnabled or autoDreamEnabled".to_string(),
        ));
    }
    Ok(written)
}

fn chrome_edit(edit: &Value) -> Result<Value, String> {
    let enabled = parse_chrome(edit).map_err(|issue| {
        let path = issue.dotted();
        let path = if path.is_empty() { "edit".to_string() } else { path };
        format!("Not a Claude in Chrome settings edit ({path}: {}).", issue.message)
    })?;
    let saved = config::transact_global(|root| {
        if let Some(object) = root.as_object_mut() {
            if object.get("claudeInChromeDefaultEnabled") != Some(&Value::Bool(enabled)) {
                object.insert("claudeInChromeDefaultEnabled".into(), Value::Bool(enabled));
            }
        }
        Ok(())
    });
    if saved.is_err() {
        return Err("The Claude in Chrome setting may not have been saved.".to_string());
    }
    Ok(json!({"ok": true, "written": {"enabledByDefault": enabled}}))
}

fn parse_chrome(edit: &Value) -> Result<bool, Issue> {
    let Value::Object(object) = edit else {
        return Err(invalid_type(Vec::new(), "object", Some(edit)));
    };
    let enabled = match object.get("enabledByDefault") {
        Some(Value::Bool(value)) => *value,
        other => return Err(invalid_type(key("enabledByDefault"), "boolean", other)),
    };
    if let Some(issue) = unrecognized(Vec::new(), object, &["enabledByDefault"]) {
        return Err(issue);
    }
    Ok(enabled)
}

const SKILL_STATES: [&str; 4] = ["on", "name-only", "user-invocable-only", "off"];

struct SkillEdit {
    name: String,
    state: String,
    handles: Option<Map<String, Value>>,
}

struct SkillEntry {
    name: String,
    plugin: bool,
    disable_model_invocation: bool,
    unqualified_name: Option<String>,
    aliases: Vec<String>,
}

fn skill_edit(ctx: &Ctx, edit: &Value) -> Result<Value, String> {
    let parsed = parse_skill_edit(edit).map_err(|issue| {
        let path = issue.dotted();
        let path = if path.is_empty() { "edit".to_string() } else { path };
        format!("Not a skill state edit ({path}: {}).", issue.message)
    })?;
    const RESERVED: &str =
        "Settings can't store an entry with this skill's name; rename its folder or file to configure it.";
    if parsed.name == "__proto__" {
        return Err(RESERVED.to_string());
    }
    let handles = parsed.handles.as_ref();
    let mut targets: Vec<SkillEntry> =
        configurable_skills(ctx).into_iter().filter(|skill| skill.name == parsed.name).collect();
    if targets.is_empty() {
        let bare_reserved = handles.and_then(|h| h.get("bare_name_reserved")).and_then(Value::as_bool) == Some(true);
        targets.push(SkillEntry {
            name: parsed.name.clone(),
            plugin: false,
            disable_model_invocation: false,
            unqualified_name: if bare_reserved {
                None
            } else {
                handles.and_then(|h| h.get("unqualified_name")).and_then(Value::as_str).map(str::to_string)
            },
            aliases: handles
                .and_then(|h| h.get("aliases"))
                .and_then(Value::as_array)
                .map(|list| list.iter().filter_map(Value::as_str).map(str::to_string).collect())
                .unwrap_or_default(),
        });
    }
    let overrides = |tier: Option<&Map<String, Value>>| -> Option<Map<String, Value>> {
        tier.and_then(|settings| settings.get("skillOverrides")).and_then(Value::as_object).cloned()
    };
    let lookup = |tier: &Option<Map<String, Value>>, name: &str| -> Option<Value> {
        tier.as_ref().and_then(|map| map.get(name)).filter(|value| !value.is_null()).cloned()
    };
    let administered = [overrides(ctx.policy.as_ref()), overrides(ctx.flag.as_ref())];
    for skill in &targets {
        let labels: Vec<&str> =
            skill.aliases.iter().map(String::as_str).chain(skill.unqualified_name.as_deref()).collect();
        let locked_by_tier = !skill.plugin && administered.iter().any(|tier| {
            lookup(tier, &skill.name).is_some() || labels.iter().any(|label| lookup(tier, label).is_some())
        });
        let message = if locked_by_tier {
            Some("A higher-priority configuration sets this skill's state; it cannot be changed here.")
        } else if skill.disable_model_invocation {
            Some("This skill's own file turns model invocation off; its state cannot be changed here.")
        } else if skill.plugin {
            Some("A plugin skill is managed with the plugin, not here.")
        } else {
            None
        };
        if let Some(message) = message {
            return Err(message.to_string());
        }
    }
    let project = if ctx.enabled(Source::Project) { overrides(ctx.settings(Source::Project).as_ref()) } else { None };
    let user = if ctx.enabled(Source::User) { overrides(ctx.settings(Source::User).as_ref()) } else { None };
    let local = overrides(ctx.settings(Source::Local).as_ref());
    let upper = |name: &str| lookup(&project, name).or_else(|| lookup(&user, name));
    let skill = &targets[0];
    let lower_tier = upper(&skill.name)
        .or_else(|| {
            skill.unqualified_name.as_deref().and_then(|bare| lookup(&local, bare).or_else(|| upper(bare)))
        })
        .filter(truthy)
        .unwrap_or_else(|| json!("on"));
    let state = Value::String(parsed.state.clone());
    let current_local = lookup(&local, &skill.name);
    let effective = current_local.clone().unwrap_or_else(|| lower_tier.clone());
    let wanted = (state != lower_tier).then(|| state.clone());
    let changed = state != effective;
    if wanted != local.as_ref().and_then(|map| map.get(&skill.name)).cloned() {
        let entry = match wanted {
            Some(value) => Patch::Put(value),
            None => Patch::Remove,
        };
        let name = skill.name.clone();
        ctx.update(Source::Local, move |_| {
            Some(Patch::object(vec![("skillOverrides", Patch::Merge(vec![(name, entry)]))]))
        })?;
    }
    let mut written = Map::new();
    written.insert("name".into(), json!(parsed.name));
    written.insert("state".into(), json!(parsed.state));
    if let Some(handles) = parsed.handles {
        written.insert("handles".into(), Value::Object(handles));
    }
    Ok(json!({"ok": true, "written": written, "changed": changed}))
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0),
        Value::String(text) => !text.is_empty(),
        _ => true,
    }
}

fn parse_skill_edit(edit: &Value) -> Result<SkillEdit, Issue> {
    let Value::Object(object) = edit else {
        return Err(invalid_type(Vec::new(), "object", Some(edit)));
    };
    let name = match object.get("name") {
        Some(Value::String(name)) => {
            let length = utf16_len(name);
            if length < 1 {
                return Err(Issue::new(key("name"), "too_small", "Too small: expected string to have >=1 characters".into()));
            }
            if length > 500 {
                return Err(Issue::new(key("name"), "too_big", "Too big: expected string to have <=500 characters".into()));
            }
            name.clone()
        }
        other => return Err(invalid_type(key("name"), "string", other)),
    };
    let state = match object.get("state") {
        Some(Value::String(state)) if SKILL_STATES.contains(&state.as_str()) => state.clone(),
        _ => return Err(invalid_option(key("state"), &SKILL_STATES)),
    };
    let handles = match object.get("handles") {
        None => None,
        Some(Value::Object(handles)) => Some(parse_handles(handles)?),
        other => return Err(invalid_type(key("handles"), "object", other)),
    };
    if let Some(issue) = unrecognized(Vec::new(), object, &["name", "state", "handles"]) {
        return Err(issue);
    }
    Ok(SkillEdit { name, state, handles })
}

fn parse_handles(handles: &Map<String, Value>) -> Result<Map<String, Value>, Issue> {
    let at = |name: &str| vec![Seg::Key("handles".into()), Seg::Key(name.into())];
    let too_long = |path: Vec<Seg>| Issue::new(path, "too_big", "Too big: expected string to have <=500 characters".into());
    let mut out = Map::new();
    match handles.get("unqualified_name") {
        None => {}
        Some(Value::String(name)) if utf16_len(name) <= 500 => {
            out.insert("unqualified_name".into(), json!(name));
        }
        Some(Value::String(_)) => return Err(too_long(at("unqualified_name"))),
        other => return Err(invalid_type(at("unqualified_name"), "string", other)),
    }
    match handles.get("aliases") {
        None => {}
        Some(Value::Array(aliases)) => {
            for (index, alias) in aliases.iter().enumerate() {
                let mut path = at("aliases");
                path.push(Seg::Index(index));
                match alias {
                    Value::String(text) if utf16_len(text) <= 500 => {}
                    Value::String(_) => return Err(too_long(path)),
                    other => return Err(invalid_type(path, "string", Some(other))),
                }
            }
            if aliases.len() > 20 {
                return Err(Issue::new(at("aliases"), "too_big", "Too big: expected array to have <=20 items".into()));
            }
            out.insert("aliases".into(), Value::Array(aliases.clone()));
        }
        other => return Err(invalid_type(at("aliases"), "array", other)),
    }
    match handles.get("bare_name_reserved") {
        None => {}
        Some(Value::Bool(value)) => {
            out.insert("bare_name_reserved".into(), Value::Bool(*value));
        }
        other => return Err(invalid_type(at("bare_name_reserved"), "boolean", other)),
    }
    if let Some(issue) =
        unrecognized(key("handles"), handles, &["unqualified_name", "aliases", "bare_name_reserved"])
    {
        return Err(issue);
    }
    Ok(out)
}

fn configurable_skills(ctx: &Ctx) -> Vec<SkillEntry> {
    let mut out = Vec::new();
    let mut skill_dirs = vec![config::config_dir().join("skills")];
    let mut command_dirs = vec![config::config_dir().join("commands")];
    for dir in config::project_dirs(&ctx.cwd) {
        skill_dirs.push(dir.join(".claude").join("skills"));
        command_dirs.push(dir.join(".claude").join("commands"));
    }
    for root in &skill_dirs {
        push_skill_dirs(root, None, &mut out);
    }
    for root in &command_dirs {
        push_command_files(root, root, None, &mut out);
    }
    for (plugin, install) in crate::skills::installed_plugins(&ctx.cwd) {
        push_skill_dirs(&install.join("skills"), Some(&plugin), &mut out);
        let commands = install.join("commands");
        push_command_files(&commands, &commands, Some(&plugin), &mut out);
    }
    out
}

fn model_invocation_disabled(path: &Path) -> bool {
    std::fs::read_to_string(path).is_ok_and(|text| {
        let (meta, _) = crate::skills::split_frontmatter(&text);
        meta.get("disable-model-invocation").is_some_and(|value| value.trim() == "true")
    })
}

fn push_skill_dirs(root: &Path, plugin: Option<&str>, out: &mut Vec<SkillEntry>) {
    for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let file = entry.path().join("SKILL.md");
        if !file.is_file() {
            continue;
        }
        let dir = entry.file_name().to_string_lossy().into_owned();
        out.push(SkillEntry {
            name: plugin.map_or_else(|| dir.clone(), |plugin| format!("{plugin}:{dir}")),
            plugin: plugin.is_some(),
            disable_model_invocation: model_invocation_disabled(&file),
            unqualified_name: plugin.map(|_| dir),
            aliases: Vec::new(),
        });
    }
}

fn push_command_files(root: &Path, dir: &Path, plugin: Option<&str>, out: &mut Vec<SkillEntry>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            push_command_files(root, &path, plugin, out);
            continue;
        }
        if path.extension().and_then(|ext| ext.to_str()) != Some("md") {
            continue;
        }
        let relative = path.strip_prefix(root).unwrap_or(&path).with_extension("");
        let local = relative.components().map(|part| part.as_os_str().to_string_lossy().into_owned()).collect::<Vec<_>>().join(":");
        out.push(SkillEntry {
            name: plugin.map_or_else(|| local.clone(), |plugin| format!("{plugin}:{local}")),
            plugin: plugin.is_some(),
            disable_model_invocation: model_invocation_disabled(&path),
            unqualified_name: plugin.map(|_| local),
            aliases: Vec::new(),
        });
    }
}
