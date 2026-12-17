use regex::Regex;
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

const SHOWN: usize = 10;
const WIDEST: usize = 300;

const PERMISSION_KEYS: [&str; 15] = [
    "allow",
    "deny",
    "ask",
    "webFetchAllowRulesSkipAsk",
    "defaultMode",
    "disableBypassPermissionsMode",
    "blockReadsOutsideWorkingDirectories",
    "blockFileToolReadsOutsideWorkingDirectories",
    "blockWritesOutsideWorkingDirectories",
    "blockReadsExemptPaths",
    "workingDirectoriesAsGiven",
    "workingDirectoriesExclude",
    "disableAutoMode",
    "denyInsteadOfPrompting",
    "additionalDirectories",
];

const HOOK_EVENTS: [&str; 35] = [
    "PreToolUse", "PostToolUse", "PostToolUseFailure", "PostToolBatch", "Notification", "UserPromptSubmit",
    "UserPromptExpansion", "SessionStart", "SessionEnd", "Stop", "StopFailure", "Interrupt", "SubagentStart",
    "SubagentStop", "PreCompact", "PostCompact", "PreModelSwitch", "PostModelSwitch", "PermissionRequest",
    "PermissionDenied", "Setup", "TeammateIdle", "TaskCreated", "TaskCompleted", "Elicitation",
    "ElicitationResult", "ConfigChange", "WorktreeCreate", "WorktreeRemove", "InstructionsLoaded", "CwdChanged",
    "FileChanged", "DirectoryAdded", "MessageDisplay", "PreSkillShellCommand",
];

const TOP_LEVEL_TOO: [&str; 1] = ["disableAutoMode"];

const TOOL_EVENTS: [&str; 5] = ["PreToolUse", "PostToolUse", "PostToolUseFailure", "PermissionRequest", "PermissionDenied"];

static RULE_LIKE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Z]\w*\([^|()\[? :/]+[ :/][^|()\[?]*\)$").unwrap());
static NAMES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-zA-Z0-9_|, -]+$").unwrap());
static SERVER_ONLY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^mcp__.").unwrap());

fn matcher_problems(matcher: &str) -> Vec<String> {
    if matcher.is_empty() || matcher == "*" || NAMES.is_match(matcher) {
        return matcher
            .split(['|', ','])
            .map(str::trim)
            .filter(|name| SERVER_ONLY.is_match(name) && !name[5..].contains("__"))
            .map(|name| format!("{name} matches no tool \u{b7} use {name}__.* (in a list, join names with |)"))
            .collect();
    }
    match fancy_regex::Regex::new(matcher) {
        Ok(_) if RULE_LIKE.is_match(matcher) => vec![format!("{matcher} matches no tool \u{b7} put the rule in \"if\"")],
        Ok(_) => Vec::new(),
        Err(_) => vec![format!("{matcher} isn't a valid regular expression")],
    }
}

fn settings_problems(settings: &Value) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(permissions) = settings.get("permissions").and_then(Value::as_object) {
        for key in permissions.keys() {
            if key.starts_with(|ch: char| ch.is_ascii_alphabetic()) && !PERMISSION_KEYS.contains(&key.as_str()) {
                out.push(format!("permissions.{key} isn't a permissions setting, so it's ignored"));
            }
        }
    }
    for (block, names) in [("permissions", &PERMISSION_KEYS[..]), ("hooks", &HOOK_EVENTS[..])] {
        for name in names {
            if settings.get(*name).is_some() && !TOP_LEVEL_TOO.contains(name) {
                out.push(format!("{name} is ignored outside {block}"));
            }
        }
    }
    for event in TOOL_EVENTS {
        let groups = settings.pointer(&format!("/hooks/{event}")).and_then(Value::as_array);
        for group in groups.into_iter().flatten() {
            let matcher = group.get("matcher").and_then(Value::as_str).unwrap_or("");
            out.extend(matcher_problems(matcher).into_iter().map(|problem| format!("{event} hook matcher {problem}")));
        }
    }
    out
}

fn source_label(source: &str) -> Option<&'static str> {
    Some(match source {
        "userSettings" => "User settings",
        "projectSettings" => "Shared project settings",
        "localSettings" => "Project local settings",
        _ => return None,
    })
}

fn cut(text: &str, max: usize) -> String {
    if text.encode_utf16().count() <= max {
        return text.to_string();
    }
    let mut head = String::new();
    let mut units = 0;
    for ch in text.chars() {
        units += ch.len_utf16();
        if units > max - 1 {
            break;
        }
        head.push(ch);
    }
    let at_word = head.rfind(|ch: char| ch.is_whitespace()).map(|at| head[..at].trim_end().to_string()).unwrap_or_default();
    if at_word.encode_utf16().count() > max / 2 {
        format!("{at_word}\u{2026}")
    } else {
        format!("{}\u{2026}", head.trim_end())
    }
}

const NAME_CAP: usize = 256;

struct Frontmatter {
    table: Map<String, Value>,
    problem: Option<String>,
}

static BLOCK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^---\s*\n([\s\S]*?)---").unwrap());

fn read_frontmatter(text: &str) -> Frontmatter {
    use crate::agent_import::{frontmatter::requote, yaml};
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let none = || Frontmatter { table: Map::new(), problem: None };
    if !text.get(3..).is_some_and(|tail| tail.contains("---")) {
        return none();
    }
    let Some(block) = BLOCK.captures(text).and_then(|caps| caps.get(1)) else { return none() };
    let block = block.as_str();
    let parsed = yaml::parse(block).or_else(|error| {
        if yaml::resource_error(&error) { Err(error) } else { requote(block).and_then(|quoted| yaml::parse(&quoted)) }
    });
    match parsed {
        Ok(Value::Object(table)) => Frontmatter { table, problem: None },
        Ok(Value::Null) => none(),
        Ok(_) => Frontmatter { table: Map::new(), problem: Some("is a list or a single value, not a table".into()) },
        Err(error) => Frontmatter { table: Map::new(), problem: Some(format!("did not parse as YAML (YAML Parse error: {error})")) },
    }
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Number(number)) => number.as_f64().is_some_and(|number| number != 0.0 && !number.is_nan()),
        Some(_) => true,
    }
}

fn agent_problem(table: &Map<String, Value>) -> Option<String> {
    let name = match table.get("name") {
        Some(Value::String(name)) if !name.is_empty() => name,
        _ => return Some("Missing required \"name\" field in frontmatter".into()),
    };
    if name.starts_with('-') {
        return Some("Invalid \"name\": names must not start with \"-\"".into());
    }
    if name.encode_utf16().count() > NAME_CAP {
        return Some(format!("Invalid \"name\": names must be at most {NAME_CAP} characters"));
    }
    if name.contains([':', '\u{2a74}', '\u{fe13}', '\u{fe55}', '\u{ff1a}']) {
        return Some("Invalid \"name\": names must not contain \":\" (reserved for plugin namespacing)".into());
    }
    if !matches!(table.get("description"), Some(Value::String(description)) if !description.is_empty()) {
        return Some("Missing required \"description\" field in frontmatter".into());
    }
    None
}

fn markdown_files(dir: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, seen: &mut std::collections::HashSet<PathBuf>, out: &mut Vec<PathBuf>) {
        let Ok(real) = crate::platform::canonicalize(dir) else { return };
        if !seen.insert(real) {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::metadata(&path) else { continue };
            if meta.is_dir() {
                walk(&path, seen, out);
            } else if meta.is_file() && path.extension().is_some_and(|ext| ext == "md") {
                out.push(path);
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, &mut std::collections::HashSet::new(), &mut out);
    out.sort_by(|a, b| a.to_string_lossy().encode_utf16().cmp(b.to_string_lossy().encode_utf16()));
    out
}

fn markdown_in(kind: &str, cwd: &Path) -> Vec<(PathBuf, Frontmatter)> {
    let mut dirs = vec![crate::managed_settings::root().join(".claude").join(kind)];
    let personal = crate::config::config_dir().join(kind);
    if crate::config::setting_source_enabled("userSettings") {
        dirs.push(personal.clone());
    }
    if crate::config::setting_source_enabled("projectSettings") {
        if kind == "agents" {
            dirs.extend(crate::config::added_folder_config_dirs().into_iter().map(|dir| dir.join(".claude").join(kind)));
        }
        dirs.extend(crate::config::project_kind_dirs(cwd, kind));
    }
    let mut seen = std::collections::HashSet::new();
    dirs.iter()
        .flat_map(|dir| markdown_files(dir))
        .filter(|path| {
            use crate::platform::MetadataExt;
            crate::platform::stat(path).map_or(true, |meta| seen.insert((meta.dev(), meta.ino())))
        })
        .filter_map(|path| {
            let text = std::fs::read_to_string(&path).ok()?;
            let personal_agent = kind == "agents" && path.starts_with(&personal);
            let read = if !personal_agent && crate::agent_import::frontmatter::over_limits(&text) {
                Frontmatter { table: Map::new(), problem: Some(LIMIT_PROBLEM.into()) }
            } else {
                read_frontmatter(&text)
            };
            Some((path, read))
        })
        .collect()
}

fn shown_path(path: &Path, cwd: &Path) -> String {
    if let Ok(relative) = path.strip_prefix(cwd) {
        if !relative.as_os_str().is_empty() {
            return relative.display().to_string();
        }
    }
    if let Some(home) = crate::platform::home_dir() {
        if let Ok(rest) = path.strip_prefix(&home) {
            if !rest.as_os_str().is_empty() {
                return format!("~/{}", rest.display());
            }
        }
    }
    path.display().to_string()
}

const OVER_LIMITS: &str = "its frontmatter is over 64 KB or has too many YAML aliases";
const LIMIT_PROBLEM: &str = "did not parse as YAML (it is over 64 KB, or its YAML aliases could expand past that; shorten it or use fewer aliases)";

pub(super) fn frontmatter_rows(cwd: &Path) -> Vec<String> {
    let skills = crate::skills::discover(cwd);
    let commands = crate::commands::load_custom_commands(cwd);
    crate::commands::plugin_commands(cwd);
    crate::agents::discover(cwd);
    let over = crate::agent_import::frontmatter::files_over_limits();
    let agents = markdown_in("agents", cwd);
    let styles = markdown_in("output-styles", cwd);
    let mut rows: Vec<String> = agents
        .iter()
        .filter(|(_, read)| truthy(read.table.get("name")))
        .filter_map(|(path, read)| Some(format!("{} not loaded: {}", shown_path(path, cwd), agent_problem(&read.table)?)))
        .collect();
    rows.extend(agents.iter().chain(&styles).filter_map(|(path, read)| {
        Some(format!("{} frontmatter: {}", shown_path(path, cwd), read.problem.as_ref()?))
    }));
    for skill in skills {
        if !matches!(skill.source, crate::skills::SkillSource::User | crate::skills::SkillSource::Project) {
            continue;
        }
        let Some(text) = skill.path.as_ref().and_then(|path| std::fs::read_to_string(path).ok()) else { continue };
        if let Some(problem) = read_frontmatter(&text).problem {
            rows.push(format!("/{} frontmatter: {problem}", skill.name));
        }
    }
    for command in commands {
        if !matches!(command.scope, crate::commands::CommandScope::User | crate::commands::CommandScope::Project) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&command.source) else { continue };
        if let Some(problem) = read_frontmatter(&text).problem {
            rows.push(format!("/{} frontmatter: {problem}", command.name));
        }
    }
    rows.extend(over_limit_rows(over, cwd));
    rows
}

fn over_limit_rows(mut over: Vec<PathBuf>, cwd: &Path) -> Vec<String> {
    // The loaders report skills before legacy commands, not in path order.
    over.sort_by_key(|path| path.file_name().is_none_or(|name| name != "SKILL.md"));
    over.iter().map(|path| format!("{} not loaded: {OVER_LIMITS}", shown_path(path, cwd))).collect()
}

pub(super) fn problems(sandbox: Option<String>, sources: &[(String, Value)], files: Vec<String>, keybindings: &[String]) -> Vec<String> {
    let mut all: Vec<String> = sandbox.map(|reason| format!("Sandbox not running: {reason}")).into_iter().collect();
    for source in ["userSettings", "projectSettings", "localSettings"] {
        let Some((_, settings)) = sources.iter().find(|(name, _)| name == source) else { continue };
        let label = source_label(source).unwrap_or_default();
        all.extend(settings_problems(settings).into_iter().map(|problem| format!("{label}: {problem}")));
    }
    all.extend(files);
    all.extend(keybindings.iter().filter(|warning| !warning.is_empty()).map(|warning| format!("Keybindings: {warning}")));
    let mut all: Vec<String> = all
        .into_iter()
        .map(|row| cut(&row.split_whitespace().collect::<Vec<_>>().join(" "), WIDEST))
        .collect();
    let more = all.len().saturating_sub(SHOWN);
    all.truncate(SHOWN);
    if more > 0 {
        all.push(format!("\u{2026} +{more} {}", if more == 1 { "problem" } else { "problems" }));
    }
    all
}

fn conjunction(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [only] => only.clone(),
        [first, second] => format!("{first} and {second}"),
        [rest @ .., last] => format!("{}, and {last}", rest.join(", ")),
    }
}

pub(super) fn marketplace_lines(off: &[(String, crate::plugin_market::autoupdate::OffBy)]) -> Vec<String> {
    use crate::plugin_market::autoupdate::OffBy;
    const REASONS: [(OffBy, &str); 4] = [
        (OffBy::UpdaterOff, "the auto-updater is off, so plugins update only with FORCE_AUTOUPDATE_PLUGINS=1 and \"autoUpdate\": true"),
        (OffBy::ManagedSettings, "\"autoUpdate\": false in managed settings"),
        (OffBy::ThisComputer, "turned off on this computer"),
        (OffBy::Default, "no \"autoUpdate\": true in managed settings"),
    ];
    REASONS
        .iter()
        .filter_map(|(kind, reason)| {
            let names: Vec<String> = off.iter().filter(|(_, why)| why == kind).map(|(name, _)| cut(name, 200)).collect();
            let shown = match names.len() {
                0 => return None,
                1..=5 => conjunction(&names),
                count => format!("{} +{} more", names[..5].join(", "), count - 5),
            };
            Some(format!("off for {shown} ({reason})"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn settings_problems_name_ignored_keys_and_dead_matchers() {
        let settings = json!({
            "permissions": {"allow": [], "allowed": [], "_note": 1},
            "deny": [],
            "PreToolUse": [],
            "disableAutoMode": "disable",
            "hooks": {
                "PreToolUse": [
                    {"matcher": "mcp__github|Bash"},
                    {"matcher": "Bash(git commit:*)"},
                    {"matcher": "(["},
                    {"matcher": "mcp__github__.*"}
                ],
                "Stop": [{"matcher": "mcp__x"}]
            }
        });
        assert_eq!(problems(None, &[("userSettings".into(), settings)], Vec::new(), &[]), vec![
            "User settings: permissions.allowed isn't a permissions setting, so it's ignored",
            "User settings: deny is ignored outside permissions",
            "User settings: PreToolUse is ignored outside hooks",
            "User settings: PreToolUse hook matcher mcp__github matches no tool \u{b7} use mcp__github__.* (in a list, join names with |)",
            "User settings: PreToolUse hook matcher Bash(git commit:*) matches no tool \u{b7} put the rule in \"if\"",
            "User settings: PreToolUse hook matcher ([ isn't a valid regular expression",
        ]);
        let many: Vec<(String, Value)> = vec![("localSettings".into(), json!({"permissions": (0..12).map(|i| (format!("k{i}"), json!(1))).collect::<serde_json::Map<_, _>>()}))];
        let rows = problems(Some("no bwrap".into()), &many, Vec::new(), &[]);
        assert_eq!(rows.len(), 11);
        assert_eq!(rows[0], "Sandbox not running: no bwrap");
        assert_eq!(rows[10], "\u{2026} +3 problems");
        let keys = problems(None, &[], Vec::new(), &["\"bindings\" must be an array \u{b7} Set \"bindings\" to an array of keybinding blocks".into()]);
        assert_eq!(keys, ["Keybindings: \"bindings\" must be an array \u{b7} Set \"bindings\" to an array of keybinding blocks"]);
        let files = problems(None, &[], vec!["a.md frontmatter: x".into()], &["k".into()]);
        assert_eq!(files, ["a.md frontmatter: x", "Keybindings: k"]);
    }

    #[test]
    fn frontmatter_problems_use_the_reference_wording() {
        let problem = |text: &str| read_frontmatter(text).problem;
        assert_eq!(problem("---\nname: a\ndescription: b\n---\nBody"), None);
        assert_eq!(problem("No frontmatter"), None);
        assert_eq!(problem("---\n# only a comment\n---\n"), None);
        assert_eq!(problem("---\n- a\n- b\n---\n").as_deref(), Some("is a list or a single value, not a table"));
        assert_eq!(problem("---\njust words\n---\n").as_deref(), Some("is a list or a single value, not a table"));
        assert_eq!(problem("---\nname: [unclosed\n---\n"), None);
        assert_eq!(
            problem("---\nname: helper\n- stray\n---\n").as_deref(),
            Some("did not parse as YAML (YAML Parse error: Unexpected token)"),
        );

        let table = |value: Value| value.as_object().cloned().unwrap();
        assert_eq!(agent_problem(&table(json!({"name": "ok", "description": "d"}))), None);
        assert_eq!(agent_problem(&table(json!({"name": 7, "description": "d"}))).as_deref(), Some("Missing required \"name\" field in frontmatter"));
        assert_eq!(agent_problem(&table(json!({"name": "-x", "description": "d"}))).as_deref(), Some("Invalid \"name\": names must not start with \"-\""));
        assert_eq!(agent_problem(&table(json!({"name": "x".repeat(257), "description": "d"}))).as_deref(), Some("Invalid \"name\": names must be at most 256 characters"));
        assert_eq!(agent_problem(&table(json!({"name": "a\u{ff1a}b", "description": "d"}))).as_deref(), Some("Invalid \"name\": names must not contain \":\" (reserved for plugin namespacing)"));
        assert_eq!(agent_problem(&table(json!({"name": "ok"}))).as_deref(), Some("Missing required \"description\" field in frontmatter"));

        let cwd = Path::new("/work/repo");
        assert_eq!(shown_path(Path::new("/work/repo/.claude/agents/a.md"), cwd), ".claude/agents/a.md");
        assert_eq!(shown_path(Path::new("/elsewhere/a.md"), cwd), "/elsewhere/a.md");
    }

    #[test]
    fn status_names_files_over_the_frontmatter_limits() {
        let cwd = Path::new("/work/repo");
        let over = vec![PathBuf::from("/work/repo/.claude/commands/big.md"), PathBuf::from("/work/repo/.claude/skills/big/SKILL.md"), PathBuf::from("/elsewhere/plugin/agents/a.md")];
        assert_eq!(over_limit_rows(over, cwd), [
            ".claude/skills/big/SKILL.md not loaded: its frontmatter is over 64 KB or has too many YAML aliases",
            ".claude/commands/big.md not loaded: its frontmatter is over 64 KB or has too many YAML aliases",
            "/elsewhere/plugin/agents/a.md not loaded: its frontmatter is over 64 KB or has too many YAML aliases",
        ]);
        // Personal agents use the ordinary YAML reader.
        let problem = |block: &str| read_frontmatter(&format!("---\n{block}---\nBody\n")).problem;
        assert_eq!(
            problem(&crate::agent_import::frontmatter::fixtures::alias_bomb()).as_deref(),
            Some("did not parse as YAML (YAML Parse error: aliases expand the document too far)"),
        );
        let nested = format!("description: x\nnested: {}leaf{}\n", "[".repeat(96), "]".repeat(96));
        assert_eq!(problem(&nested).as_deref(), Some("did not parse as YAML (YAML Parse error: the document nests too deep)"));
    }

    #[test]
    fn marketplace_lines_group_names_by_reason() {
        use crate::plugin_market::autoupdate::OffBy;
        let off: Vec<(String, OffBy)> = vec![
            ("a".into(), OffBy::Default),
            ("team".into(), OffBy::ManagedSettings),
            ("b".into(), OffBy::Default),
            ("c".into(), OffBy::Default),
        ];
        assert_eq!(marketplace_lines(&off), [
            "off for team (\"autoUpdate\": false in managed settings)",
            "off for a, b, and c (no \"autoUpdate\": true in managed settings)",
        ]);
        let many: Vec<(String, OffBy)> = (1..=7).map(|n| (format!("m{n}"), OffBy::ThisComputer)).collect();
        assert_eq!(marketplace_lines(&many), ["off for m1, m2, m3, m4, m5 +2 more (turned off on this computer)"]);
    }
}
