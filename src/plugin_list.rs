use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
#[cfg(unix)]
use std::ffi::{CStr, CString};
use std::fs::{File, OpenOptions};
use std::io::{self, IsTerminal, Read, Write};
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

use crate::platform::{MetadataExt, OpenOptionsExt};

use anyhow::{anyhow, Context, Result};
use serde_json::{json, Map, Value};

use crate::config;
use crate::plugin_market::builtin::{self, BuiltIn, Category};

pub(crate) mod marks {
    use std::io::IsTerminal;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) struct Marks {
        pub(crate) terminal: bool,
        pub(crate) linux: bool,
    }

    impl Marks {
        pub(crate) fn now() -> Marks {
            Marks {
                terminal: std::io::stdout().is_terminal() && std::io::stderr().is_terminal(),
                linux: crate::runtime_env::var("TERM").is_ok_and(|term| term == "linux"),
            }
        }

        fn tick_glyph(self) -> &'static str {
            if self.linux { "\u{221a}" } else { "\u{2714}" }
        }

        fn cross_glyph(self) -> &'static str {
            if self.linux { "\u{d7}" } else { "\u{2718}" }
        }

        fn warning_glyph(self) -> &'static str {
            if self.linux { "\u{203c}" } else { "\u{26a0}" }
        }

        pub(crate) fn tick(self, message: &str) -> String {
            format!("{} {message}", self.tick_glyph())
        }

        pub(crate) fn cross(self, message: &str) -> String {
            format!("{} {message}", self.cross_glyph())
        }

        pub(crate) fn warning(self, message: &str) -> String {
            format!("{} {message}", self.warning_glyph())
        }

        pub(crate) fn off(self, message: &str) -> String {
            let glyph = match (self.terminal, self.linux) {
                (true, false) => "\u{25ef}",
                (true, true) => "( )",
                (false, _) => self.cross_glyph(),
            };
            format!("{glyph} {message}")
        }

        pub(crate) fn row(self, message: &str) -> String {
            let glyph = match (self.terminal, self.linux) {
                (true, _) => "\u{2022}",
                (false, false) => "\u{276f}",
                (false, true) => ">",
            };
            format!("  {glyph} {message}")
        }

        pub(crate) fn success(self, message: &str) -> String {
            let rest = message.strip_prefix("Successfully ").filter(|_| self.terminal);
            let first = rest.and_then(|rest| rest.chars().next().filter(|first| first.is_lowercase()).map(|first| (first, &rest[first.len_utf8()..])));
            match first {
                Some((first, tail)) => self.tick(&format!("{}{tail}", first.to_uppercase())),
                None => self.tick(message),
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_terminal_gets_circles_and_bullets_and_piped_output_keeps_its_old_marks() {
            let tty = Marks { terminal: true, linux: false };
            let piped = Marks { terminal: false, linux: false };
            assert_eq!(tty.off("disabled"), "\u{25ef} disabled");
            assert_eq!(piped.off("disabled"), "\u{2718} disabled");
            assert_eq!(tty.row("a@b"), "  \u{2022} a@b");
            assert_eq!(piped.row("a@b"), "  \u{276f} a@b");
            for marks in [tty, piped] {
                assert_eq!(marks.tick("enabled"), "\u{2714} enabled");
                assert_eq!(marks.cross("failed to load"), "\u{2718} failed to load");
                assert_eq!(marks.warning("partly loaded"), "\u{26a0} partly loaded");
            }
            assert_eq!(tty.success("Successfully enabled plugin: a"), "\u{2714} Enabled plugin: a");
            assert_eq!(piped.success("Successfully enabled plugin: a"), "\u{2714} Successfully enabled plugin: a");
            let console = Marks { terminal: true, linux: true };
            assert_eq!(console.off("disabled"), "( ) disabled");
            assert_eq!(console.tick("ok"), "\u{221a} ok");
            assert_eq!(Marks { terminal: false, linux: true }.row("x"), "  > x");
        }
    }
}

use marks::Marks;

const MAX_JSON_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Debug)]
struct JsonSizeLimit(Option<PathBuf>);

impl std::fmt::Display for JsonSizeLimit {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(path) = &self.0 {
            write!(formatter, "JSON file exceeds 8 MiB limit: {}", path.display())
        } else {
            write!(formatter, "JSON file exceeds 8 MiB limit")
        }
    }
}

impl std::error::Error for JsonSizeLimit {}

fn is_size_error(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.is::<JsonSizeLimit>())
}

fn is_size_io_error(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|cause| cause.is::<JsonSizeLimit>())
}

fn open_root(path: &Path) -> io::Result<File> {
    OpenOptions::new().read(true)
        .custom_flags(crate::platform::O_NOFOLLOW | crate::platform::O_NONBLOCK | crate::platform::O_DIRECTORY)
        .open(path)
}

#[cfg(unix)]
fn open_child(parent: &File, name: &OsStr) -> io::Result<File> {
    let name = CString::new(name.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains a NUL byte"))?;
    let fd = unsafe {
        libc::openat(parent.as_raw_fd(), name.as_ptr(), libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

#[cfg(windows)]
fn open_child(parent: &File, name: &OsStr) -> io::Result<File> {
    crate::platform::at::open_child(parent, name)
}

fn open_beneath(root: &Path, path: &Path) -> io::Result<File> {
    let relative = path.strip_prefix(root)
        .map_err(|_| io::Error::new(io::ErrorKind::PermissionDenied, "path is outside the plugin root"))?;
    let directory = open_root(root)?;
    open_relative(&directory, relative)
}

fn open_relative(root: &File, relative: &Path) -> io::Result<File> {
    let mut current = root.try_clone()?;
    for component in relative.components() {
        match component {
            Component::Normal(name) => current = open_child(&current, name)?,
            Component::CurDir => {}
            _ => return Err(io::Error::new(io::ErrorKind::PermissionDenied, "path is outside the plugin root")),
        }
    }
    Ok(current)
}

fn regular_text(file: File) -> io::Result<String> {
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "not a regular file"));
    }
    if metadata.len() > MAX_JSON_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, JsonSizeLimit(None)));
    }
    let mut bytes = Vec::new();
    file.take(MAX_JSON_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_JSON_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, JsonSizeLimit(None)));
    }
    String::from_utf8(bytes).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn read_regular(path: &Path) -> io::Result<String> {
    let file = OpenOptions::new().read(true)
        .custom_flags(crate::platform::O_NOFOLLOW | crate::platform::O_NONBLOCK)
        .open(path)?;
    regular_text(file)
}

fn read_regular_beneath(root: &Path, path: &Path) -> io::Result<String> {
    regular_text(open_beneath(root, path)?)
}

fn read_json(path: &Path) -> Result<Option<Value>> {
    match read_regular(path) {
        Ok(text) => Ok(Some(serde_json::from_str(&text).with_context(|| format!("Failed to parse {}", path.display()))?)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) if is_size_io_error(&error) => Err(anyhow::Error::new(JsonSizeLimit(Some(path.to_path_buf())))),
        Err(error) => Err(error).with_context(|| format!("Failed to read {}", path.display())),
    }
}

fn read_json_beneath(root: &Path, path: &Path) -> Result<Option<Value>> {
    match read_regular_beneath(root, path) {
        Ok(text) => Ok(Some(serde_json::from_str(&text).with_context(|| format!("Failed to parse {}", path.display()))?)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) if is_size_io_error(&error) => Err(anyhow::Error::new(JsonSizeLimit(Some(path.to_path_buf())))),
        Err(error) => Err(error).with_context(|| format!("Failed to read {}", path.display())),
    }
}

fn optional_json(result: Result<Option<Value>>) -> Result<Option<Value>> {
    match result {
        Ok(value) => Ok(value),
        Err(error) if is_size_error(&error) => Err(error),
        Err(_) => Ok(None),
    }
}

fn kind(value: Option<&Value>) -> &'static str {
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

fn marketplaces() -> Result<Map<String, Value>> {
    let root = config::config_dir();
    let file = crate::plugin_market::known_path();
    let Some(value) = read_json_beneath(&root, &file)? else { return Ok(Map::new()) };
    let Some(entries) = value.as_object() else {
        return Err(anyhow!("Marketplace configuration file is corrupted: : Invalid input: expected record, received {}", kind(Some(&value))));
    };
    let mut errors = Vec::new();
    for (name, entry) in entries {
        let source = entry.get("source");
        if !source.is_some_and(Value::is_object) {
            errors.push(format!("{name}.source: Invalid input: expected object, received {}", kind(source)));
        } else {
            let source = source.unwrap();
            let source_type = source.get("source").and_then(Value::as_str);
            let field = match source_type {
                Some("github") => Some("repo"),
                Some("url" | "git") => Some("url"),
                Some("file" | "directory") => Some("path"),
                Some("npm" | "skills-dir" | "hostPattern" | "pathPattern") => None,
                Some("settings") => {
                    if !source.get("plugins").is_some_and(Value::is_array) {
                        errors.push(format!("{name}.source.plugins: Invalid input: expected array, received {}", kind(source.get("plugins"))));
                    }
                    Some("name")
                }
                _ => {
                    errors.push(format!("{name}.source.source: Invalid discriminator value. Expected 'url' | 'github' | 'git' | 'npm' | 'file' | 'directory' | 'skills-dir' | 'hostPattern' | 'pathPattern' | 'settings'"));
                    None
                }
            };
            if let Some(field) = field {
                if !source.get(field).is_some_and(Value::is_string) {
                    errors.push(format!("{name}.source.{field}: Invalid input: expected string, received {}", kind(source.get(field))));
                }
            }
        }
        for field in ["installLocation", "lastUpdated"] {
            if !entry.get(field).is_some_and(Value::is_string) {
                errors.push(format!("{name}.{field}: Invalid input: expected string, received {}", kind(entry.get(field))));
            }
        }
    }
    if !errors.is_empty() {
        return Err(anyhow!("Marketplace configuration file is corrupted: {}", errors.join(", ")));
    }
    Ok(entries.clone())
}

fn marketplace_json(name: &str, entry: &Value) -> Value {
    let source = &entry["source"];
    let source_type = source["source"].as_str().unwrap_or("");
    let mut result = Map::new();
    result.insert("name".into(), json!(name));
    result.insert("source".into(), json!(source_type));
    if source_type == "claudeai" {
        result.insert("marketplaceId".into(), source["marketplaceId"].clone());
        result.insert("organizationUuid".into(), source["organizationUuid"].clone());
        if let Some(scope) = crate::claudeai_plugins::registry_scope(name) {
            result.insert("scope".into(), json!(scope));
        }
        result.insert("status".into(), json!(crate::claudeai_plugins::saved_catalog(name, source).status.kind()));
        return Value::Object(result);
    }
    let fields: &[&str] = match source_type {
        "github" => &["repo", "ref"],
        "url" | "git" => &["url", "ref"],
        "file" | "directory" => &["path"],
        _ => &[],
    };
    for field in fields {
        if let Some(value) = source.get(*field) { result.insert((*field).into(), value.clone()); }
    }
    result.insert("installLocation".into(), entry["installLocation"].clone());
    Value::Object(result)
}

pub fn list_marketplaces(args: &[String]) -> Result<i32> {
    use crate::claudeai_plugins::{self as hosted, DirectoryState, DIRECTORY, DIRECTORY_TITLE};
    // `--cowork` (mK(!0)): the list reads the cowork root from here on.
    if args.iter().any(|arg| arg == "--cowork") {
        crate::plugin_market::set_cowork_plugins();
    }
    let entries = match marketplaces() {
        Ok(entries) => entries,
        Err(error) => {
            eprintln!("{}", Marks::now().cross(&format!("Failed to list marketplaces: {error}")));
            return Ok(1);
        }
    };
    let mut ignored = Vec::new();
    let mut hidden = HashSet::new();
    for (name, entry) in &entries {
        if let Some(notice) = crate::plugin_market::reserved_entry_notice(name, entry) {
            ignored.push(notice);
            hidden.insert(name.clone());
        } else if crate::plugin_market::declaration_refused(name, entry) {
            hidden.insert(name.clone());
        }
    }
    let shown = |name: &String| name != DIRECTORY && !hidden.contains(name);
    let has_directory = entries.contains_key(DIRECTORY);
    let merged = hosted::with_hosted(entries);
    if args.iter().any(|arg| arg == "--json") {
        let mut names: Vec<_> = merged.keys().filter(|name| shown(name)).collect();
        names.sort();
        let rows: Vec<_> = names.into_iter().filter_map(|name| merged.get(name).map(|entry| marketplace_json(name, entry))).collect();
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(0);
    }
    let marks = Marks::now();
    for notice in &ignored {
        eprintln!("{}", marks.warning(notice));
    }
    let state = hosted::directory_state();
    let off = state == DirectoryState::Off && !has_directory;
    let directory_shown = has_directory || merged.get(DIRECTORY).is_some_and(hosted::is_directory);
    let names: Vec<&String> = merged.keys().filter(|name| shown(name)).collect();
    let suggested = hosted::hosted_list().map(|list| hosted::not_added(list, &merged));
    let (available, hosted_rows, browse_only) = match &suggested {
        Some(list) => (list.available.as_slice(), list.hosted.as_slice(), list.browse_only.as_slice()),
        None => (&[][..], &[][..], &[][..]),
    };
    let from_claude_ai = !available.is_empty() || !hosted_rows.is_empty() || !browse_only.is_empty();
    if names.is_empty() && !directory_shown && !off && !from_claude_ai {
        println!("No marketplaces configured");
        return Ok(0);
    }
    let configured = !names.is_empty() || directory_shown || off;
    let mut lines = vec![(if configured { "Configured marketplaces:" } else { "No marketplaces configured" }).to_string(), String::new()];
    if off {
        lines.extend([
            marks.row(DIRECTORY),
            format!("    Source: Built in ({DIRECTORY_TITLE}) \u{2014} off"),
            format!("    Turn it back on: claude plugin marketplace add {DIRECTORY}"),
            String::new(),
        ]);
    }
    if directory_shown {
        lines.extend([marks.row(DIRECTORY), format!("    Source: Built in ({DIRECTORY_TITLE})"), String::new()]);
    }
    for name in names {
        let source = &merged[name.as_str()]["source"];
        lines.push(marks.row(name));
        let reference = source.get("ref").and_then(Value::as_str).map(|reference| format!("@{reference}")).unwrap_or_default();
        let descriptor = match source["source"].as_str().unwrap_or("") {
            "github" => Some(format!("GitHub ({}{reference})", source["repo"].as_str().unwrap_or(""))),
            "url" => Some(format!("URL ({})", source["url"].as_str().unwrap_or(""))),
            "git" => Some(format!("Git ({}{reference})", source["url"].as_str().unwrap_or(""))),
            "file" => Some(format!("File ({})", source["path"].as_str().unwrap_or(""))),
            "directory" => {
                let kind = if state == DirectoryState::Unavailable { "Directory" } else { "Folder" };
                Some(format!("{kind} ({})", source["path"].as_str().unwrap_or("")))
            }
            "claudeai" => {
                let note = hosted::saved_catalog(name, source).status.note().map(|note| format!(" \u{2014} {note}")).unwrap_or_default();
                Some(format!("{}{note}", hosted::source_label(name)))
            }
            _ => None,
        };
        if let Some(descriptor) = descriptor {
            lines.push(format!("    Source: {descriptor}"));
        }
        lines.push(String::new());
    }
    if from_claude_ai {
        lines.extend(["From claude.ai:".to_string(), String::new()]);
    }
    for row in available {
        let scope = row.scope.as_deref().map(|scope| format!(", {scope}")).unwrap_or_default();
        let kind = if row.source["source"] == "github" { "GitHub" } else { "Git" };
        lines.push(marks.row(&format!("{} (available from claude.ai{scope} \u{2014} not added)", row.name)));
        lines.push(format!("    Source: {kind} ({})", hosted::suggested_source(&row.source)));
        lines.push(String::new());
    }
    for row in hosted_rows {
        lines.push(marks.row(&format!("{} \u{2014} hosted on claude.ai, {} \u{b7} not added", hosted::hosted_title(&row.name, &row.display_name), hosted::scope_label(row.scope.as_deref()))));
        lines.push(format!("    Add: claude plugin marketplace add --claudeai {}", row.name));
        lines.push(String::new());
    }
    for display in browse_only {
        lines.push(marks.row(&format!("{} (browse on claude.ai)", hosted::browse_title(display))));
        lines.push(String::new());
    }
    println!("{}", lines.join("\n"));
    Ok(0)
}

pub fn panel_marketplaces_text() -> String {
    use crate::claudeai_plugins as hosted;
    let entries = match marketplaces() {
        Ok(entries) => entries,
        Err(error) => return format!("Error loading marketplaces: {error}"),
    };
    let merged = hosted::with_hosted(entries);
    let suggested = hosted::hosted_list().map(|list| hosted::not_added(list, &merged));
    let (available, hosted_rows, browse_only) = match &suggested {
        Some(list) => (list.available.as_slice(), list.hosted.as_slice(), list.browse_only.as_slice()),
        None => (&[][..], &[][..], &[][..]),
    };
    let from_claude_ai = !available.is_empty() || !hosted_rows.is_empty() || !browse_only.is_empty();
    if merged.is_empty() && !from_claude_ai {
        return "No marketplaces configured".into();
    }
    let mut lines = if merged.is_empty() {
        vec!["No marketplaces configured".to_string()]
    } else {
        std::iter::once("Configured marketplaces:".to_string()).chain(merged.keys().map(|name| format!("  \u{2022} {name}"))).collect()
    };
    if from_claude_ai {
        lines.push("From claude.ai:".into());
    }
    for row in available {
        let scope = row.scope.as_deref().map(|scope| format!(", {scope}")).unwrap_or_default();
        lines.push(format!("  \u{2022} {} (available from claude.ai{scope} \u{2014} not added) \u{b7} {}", row.name, hosted::suggested_source(&row.source)));
    }
    for row in hosted_rows {
        lines.push(format!(
            "  \u{2022} {} \u{2014} hosted on claude.ai, {} \u{b7} not added",
            hosted::hosted_title(&row.name, &row.display_name),
            hosted::scope_label(row.scope.as_deref())
        ));
    }
    for display in browse_only {
        lines.push(format!("  \u{2022} {} (browse on claude.ai)", hosted::browse_title(display)));
    }
    lines.join("\n")
}

fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => { out.pop(); }
            _ => out.push(component.as_os_str()),
        }
    }
    out
}

pub(crate) fn plugin_folder(marketplace: &Value, manifest: &Value, source: &str) -> std::result::Result<PathBuf, String> {
    let root = Path::new(marketplace.get("installLocation").and_then(Value::as_str).unwrap_or(""));
    let relative = if source == "." || source.starts_with("./") {
        PathBuf::from(source)
    } else if !source.contains('/') && !source.contains('\\') {
        let Some(plugin_root) = manifest.get("metadata").and_then(|value| value.get("pluginRoot")).and_then(Value::as_str) else {
            return Err("This plugin's marketplace entry is invalid: Bare source names resolve under metadata.pluginRoot, which this marketplace does not set (or sets to a path outside the marketplace root). Use a \"./relative/path\" source, or set metadata.pluginRoot to allow bare names.".to_string());
        };
        Path::new(plugin_root).join(source)
    } else {
        return Err("This plugin's marketplace entry is invalid: source: Invalid string: must start with \"./\"".to_string());
    };
    let root = normalize(root);
    let folder = normalize(&root.join(relative));
    let contained = folder.starts_with(&root)
        && match (crate::platform::canonicalize(&root), crate::platform::canonicalize(&folder)) {
            (Ok(root), Ok(folder)) => folder.starts_with(root),
            _ => true,
        };
    if !contained {
        return Err(format!("Plugin source path refused: {source} does not stay inside its marketplace directory. Check that the marketplace entry has a plain relative path."));
    }
    Ok(folder)
}

#[derive(Default)]
struct PluginSettings {
    enabled: HashMap<String, bool>,
    loaded: HashMap<String, bool>,
    project: HashSet<String>,
    user_disabled: HashMap<String, Option<&'static str>>,
}

fn settings(cwd: &Path, explicit: Option<&str>, sources: Option<&str>, bare: bool) -> Result<PluginSettings> {
    let mut settings = PluginSettings::default();
    let PluginSettings { enabled, loaded, project, user_disabled } = &mut settings;
    let allowed: Option<HashSet<&str>> = sources.map(|value| value.split(',').map(str::trim).collect());
    let local = config::local_settings_file(cwd);
    let here = cwd.join(".claude/settings.local.json");
    for (index, (root, path)) in [
        (config::config_dir(), config::config_dir().join("settings.json")),
        (cwd.to_path_buf(), cwd.join(".claude/settings.json")),
        (config::local_settings_root(cwd), local.clone()),
    ].iter().enumerate() {
        let Some(value) = optional_json(read_json_beneath(&root, path))? else { continue };
        let selected = allowed.as_ref().is_none_or(|allowed| allowed.contains(["user", "project", "local"][index]));
        if let Some(plugins) = value.get("enabledPlugins").and_then(Value::as_object) {
            for (id, value) in plugins {
                if !selected && id.ends_with("@builtin") { continue; }
                if let Some(value) = value.as_bool() {
                    enabled.insert(id.clone(), value);
                    if index == 0 && !value {
                        user_disabled.insert(id.clone(), None);
                    } else if index == 1 || local == here {
                        if let Some(over) = user_disabled.get_mut(id) {
                            *over = value.then_some(if index == 1 { "project" } else { "local" });
                        }
                    }
                    if !bare && selected {
                        loaded.insert(id.clone(), value);
                    }
                    if index == 1 {
                        if value { project.insert(id.clone()); } else { project.remove(id); }
                    }
                }
            }
        }
    }
    // Disable notices use the current folder even when local settings load from a worktree root.
    if local != here && !user_disabled.is_empty() {
        if let Ok(Some(value)) = optional_json(read_json_beneath(cwd, &here)) {
            if let Some(plugins) = value.get("enabledPlugins").and_then(Value::as_object) {
                for (id, over) in user_disabled.iter_mut() {
                    if let Some(active) = plugins.get(id).and_then(Value::as_bool) {
                        *over = active.then_some("local");
                    }
                }
            }
        }
    }
    if let Some(explicit) = explicit {
        let value = if explicit.trim_start().starts_with('{') {
            serde_json::from_str::<Value>(explicit).ok()
        } else {
            optional_json(read_json(Path::new(explicit)))?
        };
        if let Some(plugins) = value.as_ref().and_then(|value| value.get("enabledPlugins")).and_then(Value::as_object) {
            for (id, value) in plugins {
                if let Some(value) = value.as_bool() {
                    enabled.insert(id.clone(), value);
                    loaded.insert(id.clone(), value);
                }
            }
        }
    }
    Ok(settings)
}

fn name_refused(market: &str, manifest: Option<&Value>) -> bool {
    let catalog = manifest.and_then(|manifest| manifest.get("name")).and_then(Value::as_str).unwrap_or("");
    crate::plugin_market::impersonates(catalog) && crate::plugin_market::impersonates(market) && market.is_ascii()
}

fn marketplace_manifest(name: &str, entry: &Value) -> Result<Option<Value>> {
    use crate::claudeai_plugins as hosted;
    if hosted::is_hosted(entry) {
        return Ok(hosted::saved_catalog(name, &entry["source"]).marketplace);
    }
    if hosted::is_directory(entry) {
        return Ok(hosted::directory_marketplace());
    }
    let Some(location) = entry.get("installLocation").and_then(Value::as_str) else { return Ok(None) };
    let root = Path::new(location);
    if std::fs::metadata(root).is_ok_and(|metadata| metadata.is_file()) {
        return optional_json(read_json_beneath(root.parent().unwrap_or(root), root));
    }
    optional_json(read_json_beneath(root, &root.join(".claude-plugin/marketplace.json")))
}

struct InstalledCatalog {
    manifest: Value,
    sources: HashMap<String, Option<String>>,
}

impl InstalledCatalog {
    fn index(mut manifest: Value) -> Self {
        let mut sources = HashMap::new();
        if let Some(Value::Array(plugins)) = manifest.get_mut("plugins").map(Value::take) {
            for mut plugin in plugins {
                let Some(Value::String(name)) = plugin.get_mut("name").map(Value::take) else { continue };
                sources.entry(name).or_insert_with(|| match plugin.get_mut("source").map(Value::take) {
                    Some(Value::String(source)) => Some(source),
                    _ => None,
                });
            }
        }
        Self { manifest, sources }
    }
}

pub(crate) fn plugin_mcp_servers(root: &Path) -> Option<Value> {
    let manifest = optional_json(read_json_beneath(root, &root.join(".claude-plugin/plugin.json"))).ok().flatten();
    plugin_servers(root, root, manifest.as_ref(), None, &mut Vec::new()).ok().flatten()
}

pub(crate) fn plugin_mcp_servers_for(root: &Path, plugin_id: &str) -> (Option<Value>, Vec<Value>) {
    let manifest = optional_json(read_json_beneath(root, &root.join(".claude-plugin/plugin.json"))).ok().flatten();
    let mut reports = Vec::new();
    let servers = plugin_servers(root, root, manifest.as_ref(), Some(plugin_id), &mut reports).ok().flatten();
    (servers, reports)
}

const DISPLAY_FIELDS: [&str; 8] = ["$schema", "displayName", "description", "author", "homepage", "repository", "license", "keywords"];

fn malformed_display_fields(manifest: &Value) -> Vec<&'static str> {
    let valid = |field: &str, value: &Value| match field {
        "author" => value.as_object().is_some_and(|author| {
            author.get("name").and_then(Value::as_str).is_some_and(|name| !name.is_empty())
                && ["email", "url"].iter().all(|key| author.get(*key).is_none_or(Value::is_string))
        }),
        "homepage" => value.as_str().is_some_and(|url| reqwest::Url::parse(url.trim()).is_ok()),
        "keywords" => value.as_array().is_some_and(|words| words.iter().all(Value::is_string)),
        _ => value.is_string(),
    };
    DISPLAY_FIELDS.into_iter().filter(|field| manifest.get(*field).is_some_and(|value| !valid(field, value))).collect()
}

pub(crate) fn manifest_field_note(manifest: &Value) -> Option<String> {
    let ignored = malformed_display_fields(manifest);
    if ignored.is_empty() {
        return None;
    }
    let fields = ignored.iter().map(|field| format!("\"{field}\"")).collect::<Vec<_>>().join(" and ");
    let verb = if ignored.len() == 1 { "is" } else { "are" };
    Some(format!("{fields} in plugin.json {verb} malformed and ignored. Earlier versions of Claude Code refused this plugin"))
}

pub(crate) const MANIFEST_FIELD_GUIDANCE: &str = "If you did not expect this plugin to run, disable it from /plugin, unless your organization requires it. If you maintain it, run `claude plugin validate <path>` to see the fault";

fn row_error(row: &mut Map<String, Value>, message: String, detail: Value) {
    row.insert("errors".into(), json!([message]));
    row.insert("errorDetails".into(), json!([detail]));
}

#[cfg(unix)]
struct DirectoryStream(*mut libc::DIR);

#[cfg(unix)]
impl Drop for DirectoryStream {
    fn drop(&mut self) {
        unsafe { libc::closedir(self.0); }
    }
}

#[cfg(target_os = "macos")]
unsafe fn errno_pointer() -> *mut libc::c_int { libc::__error() }

#[cfg(all(unix, not(target_os = "macos")))]
unsafe fn errno_pointer() -> *mut libc::c_int { libc::__errno_location() }

#[cfg(unix)]
fn each_name(directory: &File, mut each: impl FnMut(&OsStr) -> io::Result<()>) -> io::Result<()> {
    let fd = unsafe { libc::fcntl(directory.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if fd < 0 { return Err(io::Error::last_os_error()); }
    let stream = unsafe { libc::fdopendir(fd) };
    if stream.is_null() {
        let error = io::Error::last_os_error();
        unsafe { libc::close(fd); }
        return Err(error);
    }
    let stream = DirectoryStream(stream);
    loop {
        unsafe { *errno_pointer() = 0; }
        let entry = unsafe { libc::readdir(stream.0) };
        if entry.is_null() {
            let error = io::Error::last_os_error();
            if crate::platform::errno(&error) != Some(0) { return Err(error); }
            return Ok(());
        }
        let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        if name.to_bytes() == b"." || name.to_bytes() == b".." { continue; }
        each(OsStr::from_bytes(name.to_bytes()))?;
    }
}

#[cfg(windows)]
fn each_name(directory: &File, mut each: impl FnMut(&OsStr) -> io::Result<()>) -> io::Result<()> {
    crate::platform::at::names(directory)?.iter().try_for_each(|name| each(name))
}

fn directory_size(directory: &File) -> io::Result<u64> {
    let mut total = 0u64;
    let mut pending = vec![PathBuf::new()];
    let mut visited = HashSet::new();
    while let Some(relative) = pending.pop() {
        let directory = open_relative(directory, &relative)?;
        let metadata = crate::platform::fstat(&directory)?;
        if !metadata.is_dir() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "not a directory"));
        }
        if !visited.insert((metadata.dev(), metadata.ino())) { continue; }
        each_name(&directory, |name| {
            let child = match open_child(&directory, name) {
                Ok(child) => child,
                Err(error) if matches!(crate::platform::errno(&error), Some(libc::ELOOP | libc::ENOENT)) => return Ok(()),
                Err(error) => return Err(error),
            };
            let Ok(metadata) = child.metadata() else { return Ok(()) };
            if metadata.is_dir() {
                pending.push(relative.join(name));
            } else if metadata.is_file() {
                total = total.checked_add(metadata.len())
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "plugin data size overflow"))?;
            }
            Ok(())
        })?;
    }
    Ok(total)
}

fn data_size(id: &str) -> std::io::Result<Option<Value>> {
    let root = crate::runtime_env::var_os("CLAUDE_CODE_PLUGIN_CACHE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(crate::plugin_market::plugins_dir);
    let bytes = match open_beneath(&root, &crate::plugin_hooks::data_dir(id)).and_then(|directory| directory_size(&directory)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if bytes == 0 { return Ok(None); }
    let human = if bytes < 1024 {
        format!("{bytes} bytes")
    } else {
        let mut size = bytes as f64;
        let mut unit = "bytes";
        for next in ["KB", "MB", "GB", "TB"] {
            if size < 1024.0 { break; }
            size /= 1024.0;
            unit = next;
        }
        let rounded = (size * 10.0).round() / 10.0;
        format!("{rounded}{unit}")
    };
    Ok(Some(json!({"bytes":bytes,"human":human})))
}

fn plugin_servers(root: &Path, folder: &Path, manifest: Option<&Value>, plugin: Option<&str>, reports: &mut Vec<Value>) -> Result<Option<Value>> {
    let mut servers = Map::new();
    let mut bundles: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut add = |value: Value, bundle: Option<&str>| {
        let entries = match value.get("mcpServers") {
            Some(value) => value.as_object(),
            None => value.as_object(),
        };
        if let Some(entries) = entries {
            for (name, server) in entries {
                let mut server = server.clone();
                if let Some(object) = server.as_object_mut() {
                    if object.contains_key("command") && !object.contains_key("args") {
                        object.insert("args".into(), json!([]));
                    }
                }
                match bundle {
                    Some(spec) => bundles.insert(name.clone(), spec.to_string()),
                    None => bundles.remove(name),
                };
                servers.insert(name.clone(), server);
            }
        }
    };
    if let Some(value) = optional_json(read_json_beneath(root, &folder.join(".mcp.json")))? { add(value, None); }
    let plugin_name = manifest.and_then(|value| value.get("name")).and_then(Value::as_str)
        .or_else(|| plugin.map(|id| id.split('@').next().unwrap_or(id)))
        .unwrap_or_default();
    let mut spec = |value: &Value, add: &mut dyn FnMut(Value, Option<&str>)| -> Result<()> {
        let Some(path) = value.as_str() else {
            if value.is_object() { add(value.clone(), None); }
            return Ok(());
        };
        if crate::mcpb::is_bundle(path) {
            if let Some(id) = plugin {
                let mut warnings = Vec::new();
                if let Some(bundled) = crate::mcpb::plugin_bundle(plugin_name, folder, id, path, reports, &mut warnings) {
                    add(Value::Object(bundled), Some(path));
                }
                reports.extend(warnings);
            }
            return Ok(());
        }
        let candidate = normalize(&folder.join(path));
        let inside = candidate.starts_with(folder)
            && match (crate::platform::canonicalize(folder), crate::platform::canonicalize(&candidate)) {
                (Ok(root), Ok(candidate)) => candidate.starts_with(root),
                _ => true,
            };
        if inside {
            if let Some(value) = optional_json(read_json_beneath(root, &candidate))? { add(value, None); }
        }
        Ok(())
    };
    match manifest.and_then(|value| value.get("mcpServers")) {
        Some(Value::Array(items)) => {
            for item in items { spec(item, &mut add)?; }
        }
        Some(value) => spec(value, &mut add)?,
        None => {}
    }
    if let Some(id) = plugin {
        for (name, server) in &servers {
            let entry = bundles.get(name).map_or_else(|| crate::mods::register_judging::server_entry(name, server), |spec| crate::mcpb::listed_entry(spec));
            crate::mods::register_judging::list_server(id, name, entry);
        }
    }
    Ok((!servers.is_empty()).then_some(Value::Object(servers)))
}

fn load_plugin_manifest(root: &Path, folder: &Path, name: &str) -> std::result::Result<Option<Value>, (String, Value)> {
    let path = folder.join(".claude-plugin/plugin.json");
    let text = match read_regular_beneath(root, &path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err((
            format!("Manifest read error: {error} (in {})", path.display()),
            json!({"type":"manifest-parse-error", "plugin":name, "path":path.to_string_lossy()}),
        )),
    };
    let value: Value = serde_json::from_str(&text).map_err(|error| (
        format!("Manifest parse error: {error} (in {})", path.display()),
        json!({"type":"manifest-parse-error", "plugin":name, "path":path.to_string_lossy()}),
    ))?;
    let mut errors = Vec::new();
    if !value.is_object() {
        errors.push("manifest must be an object".to_string());
    } else {
        if !value.get("name").is_some_and(Value::is_string) {
            errors.push(format!("name: Invalid input: expected string, received {}", kind(value.get("name"))));
        }
        if let Some(options) = value.get("userConfig").and_then(Value::as_object) {
            for (key, option) in options {
                for field in ["title", "description"] {
                    if !option.get(field).is_some_and(Value::is_string) {
                        errors.push(format!("userConfig.{key}.{field}: Invalid input: expected string, received {}", kind(option.get(field))));
                    }
                }
            }
        }
    }
    if errors.is_empty() {
        Ok(Some(value))
    } else {
        Err((
            format!("Manifest validation failed: {} (in {})", errors.join(", "), path.display()),
            json!({"type":"manifest-validation-error", "plugin":name, "path":path.to_string_lossy()}),
        ))
    }
}

pub(crate) struct Listing {
    pub(crate) rows: Vec<Value>,
    cwd: PathBuf,
    markets: Map<String, Value>,
    enabled: HashMap<String, bool>,
    excluded_available: HashSet<String>,
    loads: Vec<(String, PathBuf)>,
}

pub(crate) fn listing(explicit: Option<&str>, sources: Option<&str>, bare: bool) -> Result<Listing> {
    let cwd = std::env::current_dir()?;
    let config_root = config::config_dir();
    let registry_path = crate::plugin_market::installed_path();
    let registry = read_json_beneath(&config_root, &registry_path)?.unwrap_or_else(|| json!({"plugins": {}}));
    let entries = registry.get("plugins").and_then(Value::as_object);
    let markets = match marketplaces() {
        Ok(markets) => crate::claudeai_plugins::with_hosted(markets),
        Err(error) if is_size_error(&error) => return Err(error),
        Err(_) => crate::claudeai_plugins::with_hosted(Map::new()),
    };
    let PluginSettings { enabled, loaded, project, user_disabled } = settings(&cwd, explicit, sources, bare)?;
    let mut rows = Vec::new();
    let mut excluded_available = HashSet::new();
    // What loads, in list order, for the loader's dependency pass.
    let mut loads: Vec<(String, PathBuf)> = Vec::new();
    if let Some(entries) = entries {
        let mut catalogs = HashMap::new();
        let mut ids: Vec<_> = entries.keys().collect();
        ids.sort();
        for id in ids {
            let Some(installs) = entries.get(id).and_then(Value::as_array) else { continue };
            let active = enabled.get(id).copied().unwrap_or(true);
            let is_loaded = loaded.get(id).copied().unwrap_or(false);
            // An npm package id keeps its scope's `@`; the lane loads it from its cache.
            let npm = crate::plugin_npm::is_plugin_id(id);
            let split = if npm { id.rsplit_once('@') } else { id.split_once('@') };
            let Some((name, market)) = split else { continue };
            let mut added_load = false;
            for install in installs {
                let Some(scope) = install.get("scope").and_then(Value::as_str) else { continue };
                if !matches!(scope, "user" | "project" | "local" | "managed") { continue; }
                let Some(install_path) = install.get("installPath").and_then(Value::as_str) else { continue };
                if scope == "user" && enabled.contains_key(id) { excluded_available.insert(id.clone()); }
                let mut row = Map::new();
                row.insert("id".into(), json!(id));
                row.insert("version".into(), json!(install.get("version").and_then(Value::as_str).unwrap_or("unknown")));
                row.insert("scope".into(), json!(scope));
                row.insert("enabled".into(), json!(active));
                row.insert("installPath".into(), json!(install_path));
                let marketplace = markets.get(market);
                let catalog = match catalogs.entry(market) {
                    std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        let manifest = marketplace.map(|entry| marketplace_manifest(market, entry)).transpose()?.flatten();
                        entry.insert(manifest.map(InstalledCatalog::index))
                    }
                }.as_ref();
                let manifest = catalog.map(|catalog| &catalog.manifest);
                let plugin = catalog.and_then(|catalog| catalog.sources.get(name));
                let folder_result = plugin.and_then(Option::as_deref)
                    .and_then(|source| marketplace.zip(manifest)
                        .map(|(marketplace, manifest)| match crate::plugin_market::local_location_failure(marketplace) {
                            Some((message, _)) => Err(message),
                            None => plugin_folder(marketplace, manifest, source),
                        }));
                let reads_in_place = marketplace
                    .and_then(|entry| entry.get("source")).and_then(|source| source.get("source")).and_then(Value::as_str)
                    .is_some_and(|kind| matches!(kind, "directory" | "file"));
                let folder = folder_result.as_ref().and_then(|result| result.as_ref().ok()).filter(|_| reads_in_place);
                let plugin_root = folder.map(PathBuf::as_path).unwrap_or_else(|| Path::new(install_path));
                let access_root = folder.and_then(|_| marketplace.and_then(|entry| entry.get("installLocation")).and_then(Value::as_str))
                    .map(PathBuf::from)
                    .unwrap_or_else(|| plugin_root.to_path_buf());
                let access_root = normalize(&access_root);
                let manifest_result = if loaded.contains_key(id) && (plugin.is_some() || npm) && !folder_result.as_ref().is_some_and(|result| result.is_err()) {
                    load_plugin_manifest(&access_root, plugin_root, name)
                } else {
                    Ok(None)
                };
                if let Err((message, _)) = &manifest_result {
                    if message.contains("JSON file exceeds 8 MiB limit") {
                        return Err(anyhow!("{message}"));
                    }
                }
                let plugin_manifest = manifest_result.as_ref().ok().and_then(Option::as_ref);
                if let Some(folder) = folder {
                    row.insert("readFromFolder".into(), json!(folder.to_string_lossy()));
                    if let Some(version) = plugin_manifest.and_then(|value| value.get("version")).and_then(Value::as_str) {
                        row.insert("folderVersion".into(), json!(version));
                    }
                }
                for key in ["installedAt", "lastUpdated", "projectPath"] {
                    if let Some(value) = install.get(key) { row.insert(key.into(), value.clone()); }
                }
                if loaded.contains_key(id) && (plugin.is_some() || npm) && manifest_result.is_ok() && !folder_result.as_ref().is_some_and(|result| result.is_err()) {
                    if let Some(servers) = plugin_servers(&access_root, plugin_root, plugin_manifest, Some(id.as_str()), &mut Vec::new())? {
                        row.insert("mcpServers".into(), servers);
                        let loaded_name = plugin_manifest.and_then(|value| value.get("name")).and_then(Value::as_str).unwrap_or(name);
                        row.insert("mcpServerNamespace".into(), json!(loaded_name));
                    }
                }
                if is_loaded {
                    if npm {
                        if !open_root(Path::new(install_path)).is_ok() {
                            row_error(&mut row, format!("Plugin cache not found at path: {install_path}"), json!({"type":"generic-error"}));
                        }
                    } else if marketplace.is_none() {
                        row_error(&mut row, format!("Marketplace {market} not found"), json!({"type":"marketplace-not-found", "marketplace":market}));
                    } else if manifest.is_none() {
                        row_error(&mut row, format!("Marketplace {market} failed to load: cache-miss"), json!({"type":"marketplace-load-failed", "marketplace":market}));
                    } else if name_refused(market, manifest) {
                        row_error(&mut row, format!("Claude Code refuses the marketplace name \"{market}\": it looks like one of Anthropic's own"), json!({"type":"marketplace-load-failed", "marketplace":market, "nameRefused": true}));
                    } else if plugin.is_none() {
                        row_error(&mut row, format!("Plugin {name} not found in marketplace {market}"), json!({"type":"plugin-not-found", "plugin":name, "marketplace":market}));
                    } else if let Some(Err(error)) = &folder_result {
                        let message = if error.starts_with("This plugin's marketplace entry is invalid:") {
                            format!("Failed to download/cache plugin {name}: {error}")
                        } else {
                            error.clone()
                        };
                        row_error(&mut row, message, json!({"type":"generic-error"}));
                    } else if let Some(folder) = folder {
                        if !open_beneath(&access_root, folder).and_then(|file| file.metadata()).is_ok_and(|metadata| metadata.is_dir()) {
                            row_error(&mut row, format!("Plugin directory not found at path: {}. Check that the marketplace entry has the correct path.", folder.display()), json!({"type":"generic-error"}));
                        }
                    } else if !open_root(Path::new(install_path)).is_ok() {
                        row_error(&mut row, format!("Plugin cache not found at path: {install_path}"), json!({"type":"generic-error"}));
                    }
                    if !row.contains_key("errors") {
                        if let Err((message, detail)) = &manifest_result {
                            row_error(&mut row, message.clone(), detail.clone());
                        }
                    }
                }
                // Notes in the loader's order: what the manifest load left
                // out, then the user setting that does not take.
                let mut notes: Vec<(String, Value)> = Vec::new();
                if is_loaded {
                    let plugin = plugin_manifest.and_then(|manifest| manifest.get("name")).and_then(Value::as_str).unwrap_or(name);
                    if let Some(note) = plugin_manifest.and_then(manifest_field_note) {
                        notes.push((note, json!({"type": "manifest-field-ignored", "plugin": plugin})));
                    }
                    if active && !row.contains_key("errors") {
                        for (kind, note) in crate::skills::plugin_setting_deprecations(plugin, plugin_root) {
                            notes.push((note, json!({"type": kind, "plugin": plugin})));
                        }
                    }
                }
                if scope == "user" {
                    if let Some(Some(over)) = user_disabled.get(id) {
                        notes.push((
                            format!("Disabled in ~/.claude/settings.json but still loads \u{2014} {over} settings enable it, which overrides your user setting"),
                            json!({"type": "ineffective-disable"}),
                        ));
                    }
                }
                if !notes.is_empty() {
                    let error_details = row.shift_remove("errorDetails");
                    row.insert("notes".into(), notes.iter().map(|(note, _)| json!(note)).collect());
                    if let Some(details) = error_details {
                        row.insert("errorDetails".into(), details);
                    }
                    row.insert("noteDetails".into(), notes.into_iter().map(|(_, detail)| detail).collect());
                }
                row.insert("projectEnabled".into(), json!(project.contains(id)));
                if plugin_manifest.and_then(|value| value.get("userConfig")).and_then(Value::as_object).is_some_and(|options| !options.is_empty()) {
                    row.insert("hasUserConfig".into(), json!(true));
                }
                if is_loaded && active && !row.contains_key("errors") && !added_load {
                    loads.push((id.clone(), plugin_root.to_path_buf()));
                    added_load = true;
                }
                rows.push(Value::Object(row));
            }
        }
    }
    loads.extend(crate::skills::inline_entries().filter_map(Result::ok).map(|(_, root, id)| (id, root)));
    let installed: HashSet<String> = entries.map(|entries| entries.keys().cloned().collect()).unwrap_or_default();
    let missing = crate::skills::unmet_dependencies(&loads, &installed);
    if !missing.is_empty() {
        let mut first = HashMap::new();
        for miss in &missing {
            first.entry(miss.plugin.as_str()).or_insert(miss);
        }
        for row in rows.iter_mut().filter_map(Value::as_object_mut) {
            if row.contains_key("errors") { continue; }
            let Some(miss) = row.get("id").and_then(Value::as_str).and_then(|id| first.get(id)) else { continue };
            let name = miss.plugin.rsplit_once('@').map_or(miss.plugin.as_str(), |(name, _)| name);
            let detail = match &miss.version {
                Some((required, installed)) => json!({"type": "dependency-version-unsatisfied", "plugin": name, "dependency": miss.dependency, "required": required, "installed": installed}),
                None => json!({"type": "dependency-unsatisfied", "plugin": name, "dependency": miss.dependency}),
            };
            // Dependency checks finish after the whole catalog loads. Interleave
            // errors with notes in the same order as manifest diagnostics.
            let at = row.keys().position(|key| matches!(key.as_str(), "notes" | "projectEnabled")).unwrap_or(row.len());
            let details = at + 1 + usize::from(row.contains_key("notes"));
            row.shift_insert(at, "errors".into(), json!([miss.message()]));
            row.shift_insert(details, "errorDetails".into(), json!([detail]));
        }
    }
    Ok(Listing { rows, cwd, markets, enabled, excluded_available, loads })
}

pub fn list_plugins(args: &[String], explicit: Option<&str>, sources: Option<&str>, bare: bool) -> Result<i32> {
    // `--cowork` (mK(!0)): the list reads the cowork root from here on.
    if args.iter().any(|arg| arg == "--cowork") {
        crate::plugin_market::set_cowork_plugins();
    }
    let Listing { mut rows, cwd, markets, enabled, excluded_available, loads } = listing(explicit, sources, bare)?;
    let json_output = args.iter().any(|arg| arg == "--json");
    let data_request = args.iter().enumerate().find_map(|(index, arg)| {
        if arg == "--data-size" {
            Some(args.get(index + 1).filter(|value| !value.starts_with('-')).map(String::as_str))
        } else {
            arg.strip_prefix("--data-size=").map(Some)
        }
    });
    if let (true, Some(Some(target))) = (json_output, data_request) {
        if !rows.iter().any(|row| row["id"].as_str() == Some(target)) {
            crate::console::cli_failure(&Marks::now().cross("--data-size names a plugin that is not installed"));
            return Ok(1);
        }
    }
    crate::skills::mark_plugins_in_use(&cwd);
    let session = session_section(&enabled);
    let skills_dir = skills_dir_section(crate::skills::skills_dir_lane(&cwd), &cwd);
    // A synced copy gives way to a local plugin of its name that loads:
    // a session folder, an installed plugin or a skills-folder plugin.
    let local = loads.iter().map(|(id, _)| id.as_str())
        .chain(session.plugins.iter().chain(&skills_dir.plugins).filter(|plugin| plugin.enabled).map(|plugin| plugin.id.as_str()));
    let synced = synced_section(&enabled, local);
    let sections = [session, synced, skills_dir];
    let terminal = io::stdout().is_terminal();
    let builtins = if args.iter().any(|arg| arg == "--cowork") {
        Vec::new()
    } else {
        listed_builtins(&enabled, terminal)
    };
    if json_output {
        // The plugin panel uses these pins for repair advice. CLI error details
        // expose only the plugin and dependency, with versions in the message.
        for detail in rows.iter_mut().filter_map(|row| row.get_mut("errorDetails").and_then(Value::as_array_mut)).flatten() {
            if detail.get("type").and_then(Value::as_str) == Some("dependency-version-unsatisfied") {
                if let Some(detail) = detail.as_object_mut() {
                    detail.shift_remove("required");
                    detail.shift_remove("installed");
                }
            }
        }
        if let Some(target) = data_request {
            for row in &mut rows {
                let Some(id) = row["id"].as_str().map(str::to_owned) else { continue };
                if target.is_some_and(|target| target != id) { continue; }
                let user_config = row.as_object_mut().and_then(|object| object.shift_remove("hasUserConfig"));
                match data_size(&id) {
                    Ok(Some(size)) => { row["dataDirSize"] = size; }
                    Ok(None) => {}
                    Err(_) => { row["dataDirUnreadable"] = json!(true); }
                }
                if let Some(value) = user_config {
                    row["hasUserConfig"] = value;
                }
            }
        }
        for section in &sections {
            rows.extend(section.json_rows());
        }
        let describe = !crate::env_registry::js_truthy("CLAUDE_CODE_REMOTE");
        rows.extend(builtins.into_iter().map(|(built, id, on)| builtin_json_row(built, id, on, describe)));
        if args.iter().any(|arg| arg == "--available") {
            let mut available = Vec::new();
            for (market, entry) in &markets {
                if market == "anthropic-plugin-directory" { continue; }
                let Some(manifest) = marketplace_manifest(market, entry)? else { continue };
                let Some(plugins) = manifest.get("plugins").and_then(Value::as_array) else { continue };
                for plugin in plugins {
                    let Some(name) = plugin.get("name").and_then(Value::as_str) else { continue };
                    let id = format!("{name}@{market}");
                    if excluded_available.contains(&id) { continue; }
                    let mut row = Map::new();
                    row.insert("pluginId".into(), json!(id));
                    row.insert("name".into(), json!(name));
                    if let Some(value) = plugin.get("description") { row.insert("description".into(), value.clone()); }
                    row.insert("marketplaceName".into(), json!(market));
                    if let Some(value) = plugin.get("version") { row.insert("version".into(), value.clone()); }
                    if let Some(value) = plugin.get("source") { row.insert("source".into(), value.clone()); }
                    available.push(Value::Object(row));
                }
            }
            println!("{}", serde_json::to_string_pretty(&json!({"installed": rows, "available": available}))?);
        } else {
            println!("{}", serde_json::to_string_pretty(&rows)?);
        }
    } else {
        let mut lines: Vec<String> = Vec::new();
        if rows.is_empty() && builtins.is_empty() && sections.iter().all(Section::is_empty) {
            lines.push("No plugins installed. Use `claude plugin install` to install a plugin.".into());
        }
        if !rows.is_empty() {
            lines.extend(["Installed plugins:".into(), String::new()]);
        }
        let marks = Marks::now();
        for row in rows {
            lines.push(marks.row(row["id"].as_str().unwrap_or("")));
            lines.push(format!("    Version: {}", row["version"].as_str().unwrap_or("unknown")));
            if let Some(folder) = row.get("readFromFolder").and_then(Value::as_str) { lines.push(format!("    Read from: {folder}")); }
            lines.push(format!("    Scope: {}", row["scope"].as_str().unwrap_or("")));
            let status = if row.get("errors").is_some() {
                marks.cross("failed to load")
            } else if row["enabled"].as_bool() == Some(true) {
                marks.tick("enabled")
            } else {
                marks.off("disabled")
            };
            lines.push(format!("    Status: {status}"));
            if let Some(errors) = row.get("errors").and_then(Value::as_array) {
                lines.extend(errors.iter().filter_map(Value::as_str).map(|error| format!("    Error: {error}")));
            }
            if let Some(notes) = row.get("notes").and_then(Value::as_array) {
                lines.extend(notes.iter().filter_map(Value::as_str).map(|note| format!("    Note: {note}")));
            }
            lines.push(String::new());
        }
        for section in &sections {
            lines.extend(section.text_lines(marks));
        }
        if !builtins.is_empty() {
            if lines.last().is_some_and(|line| !line.is_empty()) {
                lines.push(String::new());
            }
            lines.extend(["Built-in plugins:".into(), String::new()]);
            for (_, id, on) in builtins {
                let status = if on { marks.tick("enabled") } else { marks.off("disabled") };
                lines.extend([marks.row(&id), format!("    Status: {status}"), String::new()]);
            }
        }
        let mut out = io::stdout().lock();
        if terminal {
            let width = crossterm::terminal::size().map_or(80, |(cols, _)| usize::from(cols).max(1));
            write_listing(&mut out, &lines, width)?;
        } else {
            for line in lines {
                writeln!(out, "{line}")?;
            }
        }
    }
    Ok(0)
}

fn write_listing(out: &mut impl std::io::Write, lines: &[String], width: usize) -> io::Result<()> {
    fn row(out: &mut impl std::io::Write, text: &str) -> io::Result<()> {
        let mut column = 1;
        let mut rest = text;
        while !rest.is_empty() {
            let word = rest.trim_start_matches(' ');
            if word.is_empty() {
                break;
            }
            if word.len() != rest.len() {
                column += rest.len() - word.len();
                write!(out, "\x1b[{column}G")?;
            }
            let end = word.find(' ').unwrap_or(word.len());
            out.write_all(word[..end].as_bytes())?;
            column += bun_width::width(&word[..end]);
            rest = &word[end..];
        }
        out.write_all(b"\r\n")
    }

    const RESET_SCROLL: &str = "\x1b7\x1b[r\x1b8";
    write!(out, "{RESET_SCROLL}\x1b[?25h")?;
    for line in lines {
        if bun_width::width(line) > width {
            for segment in crate::tui::wrap_terminal_rows(line, width, false) {
                row(out, &segment)?;
            }
        } else {
            row(out, line)?;
        }
    }
    let mouse = crate::tui::EXIT_MOUSE_OFF;
    write!(out, "\x1b[?25h\x1b(B\x0f\x1b[0m\x1b[?1016l{mouse}\x1b[>4m\x1b[?1004l\x1b[?2031l\x1b[?2004l\x1b[?7h\x1b[<u\x1b[?25h{RESET_SCROLL}")
}

struct SectionPlugin {
    id: String,
    root: PathBuf,
    manifest: Option<Value>,
    enabled: bool,
    required: bool,
    scope: Option<&'static str>,
    shown_path: Option<String>,
    errors: Vec<Standalone>,
    notes: Vec<Standalone>,
}

impl SectionPlugin {
    fn new(id: String, root: PathBuf, manifest: Option<Value>, enabled: bool, required: bool) -> Self {
        SectionPlugin { id, root, manifest, enabled, required, scope: None, shown_path: None, errors: Vec::new(), notes: Vec::new() }
    }
}

#[derive(Clone)]
struct Standalone {
    source: String,
    message: String,
    path: Option<String>,
    detail: Value,
}

fn needs_other_version(detail: &Value) -> bool {
    match detail.get("type").and_then(Value::as_str) {
        Some("engine-range-unsatisfied") => true,
        Some("dependency-unsatisfied") => detail.get("needsOtherClaudeCodeVersion") == Some(&Value::Bool(true)),
        _ => false,
    }
}

fn issue_detail(entry: &Value) -> Value {
    let text = |key: &str| entry.get(key).and_then(Value::as_str);
    let mut detail = Map::new();
    detail.insert("type".into(), entry.get("type").cloned().unwrap_or(Value::Null));
    if let Some(plugin) = text("plugin").or_else(|| text("pluginId")) {
        detail.insert("plugin".into(), json!(plugin));
    }
    for key in ["marketplace", "dependency", "serverName", "component"] {
        if let Some(value) = text(key) {
            detail.insert(key.into(), json!(value));
        }
    }
    let path = ["manifestPath", "path", "folderPath", "hookPath", "mcpbPath", "installPath", "filePath", "heldAt"].into_iter().find_map(text);
    if let Some(path) = path {
        detail.insert("path".into(), json!(path));
    }
    if let Some(url) = text("url").or_else(|| text("gitUrl")) {
        detail.insert("url".into(), json!(url));
    }
    let kind = entry.get("type").and_then(Value::as_str);
    if kind == Some("marketplace-not-found") {
        if let Some(hidden) = entry.get("registrationHidden") {
            detail.insert("registrationHidden".into(), hidden.clone());
        }
    }
    if kind == Some("dependency-unsatisfied") && entry.get("needsOtherClaudeCodeVersion") == Some(&Value::Bool(true)) {
        detail.insert("needsOtherClaudeCodeVersion".into(), json!(true));
    }
    let server_plugin = text("duplicateOf").or_else(|| text("activeServer")).filter(|held| held.starts_with("plugin:")).and_then(|held| held.split(':').nth(1));
    let blocked = entry.get("blockedBy").and_then(Value::as_array).filter(|list| list.iter().all(Value::is_string)).map(|list| {
        list.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ")
    });
    if let Some(related) = text("shadowedBy").or_else(|| text("renamedTo")).or(server_plugin).map(str::to_string).or(blocked) {
        detail.insert("related".into(), json!(related));
    }
    Value::Object(detail)
}

struct Section {
    header: String,
    scope: &'static str,
    show_scope: bool,
    error_scope: &'static str,
    warning_scope: &'static str,
    plugins: Vec<SectionPlugin>,
    errors: Vec<Standalone>,
    warnings: Vec<Standalone>,
}

impl Section {
    fn new(header: String, scope: &'static str) -> Self {
        Section { header, scope, show_scope: false, error_scope: scope, warning_scope: scope, plugins: Vec::new(), errors: Vec::new(), warnings: Vec::new() }
    }

    fn is_empty(&self) -> bool {
        self.plugins.is_empty() && self.errors.is_empty() && self.warnings.is_empty()
    }

    fn version(plugin: &SectionPlugin) -> &str {
        plugin.manifest.as_ref().and_then(|manifest| manifest.get("version")).and_then(Value::as_str).unwrap_or("unknown")
    }

    fn text_lines(&self, marks: Marks) -> Vec<String> {
        if self.is_empty() {
            return Vec::new();
        }
        let mut lines = vec![self.header.clone(), String::new()];
        for warning in &self.warnings {
            lines.extend([format!("  {}", marks.warning(&warning.message)), String::new()]);
        }
        for plugin in &self.plugins {
            let required = if plugin.enabled && plugin.required { " \u{b7} required by your org" } else { "" };
            let status = if !plugin.enabled {
                if plugin.errors.iter().any(|error| needs_other_version(&error.detail)) { marks.warning("not loaded") } else { marks.off("disabled") }
            } else if plugin.errors.iter().any(|error| !needs_other_version(&error.detail)) {
                marks.warning("partly loaded")
            } else {
                marks.tick("loaded")
            };
            lines.push(marks.row(&plugin.id));
            lines.push(format!("    Version: {}", Self::version(plugin)));
            if self.show_scope {
                lines.push(format!("    Scope: {}", plugin.scope.unwrap_or(self.scope)));
            }
            match &plugin.shown_path {
                Some(shown) => lines.push(format!("    Path: {shown}")),
                None => lines.push(format!("    Path: {}", plugin.root.display())),
            }
            lines.push(format!("    Status: {status}{required}"));
            lines.extend(plugin.errors.iter().map(|error| format!("    Error: {}", error.message)));
            lines.extend(plugin.notes.iter().map(|note| format!("    Note: {}", note.message)));
            lines.push(String::new());
        }
        for error in &self.errors {
            lines.extend([marks.row(&format!("{}: {}", error.source, marks.cross(&error.message))), String::new()]);
        }
        lines
    }

    fn json_rows(&self) -> Vec<Value> {
        let mut rows = Vec::new();
        for plugin in &self.plugins {
            let mut row = Map::new();
            row.insert("id".into(), json!(plugin.id));
            row.insert("version".into(), json!(Self::version(plugin)));
            row.insert("scope".into(), json!(plugin.scope.unwrap_or(self.scope)));
            row.insert("enabled".into(), json!(plugin.enabled));
            row.insert("installPath".into(), json!(plugin.root.to_string_lossy()));
            if let Some(servers) = plugin_mcp_servers_for(&plugin.root, &plugin.id).0 {
                row.insert("mcpServers".into(), servers);
                row.insert("mcpServerNamespace".into(), json!(plugin.id.rsplit_once('@').map_or(plugin.id.as_str(), |(name, _)| name)));
            }
            if !plugin.errors.is_empty() {
                row.insert("errors".into(), plugin.errors.iter().map(|error| json!(error.message)).collect());
            }
            if !plugin.notes.is_empty() {
                row.insert("notes".into(), plugin.notes.iter().map(|note| json!(note.message)).collect());
            }
            if !plugin.errors.is_empty() {
                row.insert("errorDetails".into(), plugin.errors.iter().map(|error| error.detail.clone()).collect());
            }
            if !plugin.notes.is_empty() {
                row.insert("noteDetails".into(), plugin.notes.iter().map(|note| note.detail.clone()).collect());
            }
            if plugin.manifest.as_ref().and_then(|manifest| manifest.get("userConfig")).and_then(Value::as_object).is_some_and(|options| !options.is_empty()) {
                row.insert("hasUserConfig".into(), json!(true));
            }
            if plugin.required {
                row.insert("requiredByOrganization".into(), json!(true));
            }
            rows.push(Value::Object(row));
        }
        for error in &self.errors {
            rows.push(json!({
                "id": error.source, "version": "unknown", "scope": self.error_scope, "enabled": false,
                "installPath": error.path.as_deref().unwrap_or(""), "errors": [error.message], "errorDetails": [error.detail],
            }));
        }
        for warning in &self.warnings {
            let shadowed = warning.detail.get("type").and_then(Value::as_str) == Some("synced-plugin-shadowed");
            rows.push(json!({
                "id": warning.source, "version": "unknown", "scope": self.warning_scope, "enabled": shadowed,
                "installPath": "", "notes": [warning.message], "noteDetails": [warning.detail],
            }));
        }
        rows
    }
}

fn section_enabled(enabled: &HashMap<String, bool>, id: &str, manifest: Option<&Value>) -> bool {
    enabled.get(id).copied().unwrap_or_else(|| manifest.and_then(|manifest| manifest.get("defaultEnabled")) != Some(&Value::Bool(false)))
}

fn session_section(enabled: &HashMap<String, bool>) -> Section {
    let mut section = Section::new("Session-only plugins (--plugin-dir / --plugin-url):".into(), "session");
    for entry in crate::skills::inline_entries() {
        match entry {
            Ok((name, root, id)) => {
                let manifest = optional_json(read_json_beneath(&root, &root.join(".claude-plugin/plugin.json"))).ok().flatten();
                let on = section_enabled(enabled, &id, manifest.as_ref());
                let from_folder = !crate::plugin_market::inline::downloaded(&root);
                let mut plugin = SectionPlugin::new(id, root, manifest, on, false);
                plugin.notes.extend(engine_note(&plugin, &name, from_folder));
                section.plugins.push(plugin);
            }
            Err(error) if error.get("type").and_then(Value::as_str) == Some("engine-range-unsatisfied") => {
                let id = error.get("plugin").and_then(Value::as_str).unwrap_or_default().to_string();
                let Some(root) = crate::plugin_market::inline::held_out(&id) else { continue };
                let manifest = optional_json(read_json_beneath(&root, &root.join(".claude-plugin/plugin.json"))).ok().flatten();
                let name = id.rsplit_once('@').map_or(id.as_str(), |(name, _)| name).to_string();
                let mut plugin = SectionPlugin::new(id.clone(), root, manifest, false, false);
                plugin.errors.push(Standalone {
                    source: id,
                    message: error.get("message").and_then(Value::as_str).unwrap_or_default().to_string(),
                    path: None,
                    detail: json!({"type": "engine-range-unsatisfied", "plugin": name}),
                });
                section.plugins.push(plugin);
            }
            Err(error) => {
                let path = error.get("path").and_then(Value::as_str).map(str::to_string);
                let mut detail = json!({"type": error.get("type").cloned().unwrap_or(Value::Null)});
                if let Some(path) = &path {
                    detail["path"] = json!(path);
                }
                section.errors.push(Standalone {
                    source: error.get("plugin").and_then(Value::as_str).unwrap_or_default().to_string(),
                    message: error.get("message").and_then(Value::as_str).unwrap_or_default().to_string(),
                    path,
                    detail,
                });
            }
        }
    }
    section
}

fn engine_note(plugin: &SectionPlugin, name: &str, from_folder: bool) -> Option<Standalone> {
    let stated = plugin.manifest.as_ref().filter(|_| plugin.enabled).and_then(crate::plugin_market::compatible::manifest_range)?;
    let (kind, message) = crate::plugin_market::compatible::load_note(stated, from_folder)?;
    Some(Standalone { source: plugin.id.clone(), message, path: None, detail: json!({"type": kind, "plugin": name}) })
}

fn synced_section<'a>(enabled: &HashMap<String, bool>, local: impl Iterator<Item = &'a str>) -> Section {
    let fold = |name: &str| name.to_uppercase().to_lowercase();
    let off = if crate::claudeai_plugins::sync_enabled() { "" } else { " \u{2014} sync is off in this shell; these load only in a synced session" };
    let mut section = Section::new(format!("Synced from claude.ai{off}:"), "synced");
    let synced = crate::claudeai_plugins::synced_plugins();
    if synced.is_empty() {
        return section;
    }
    let mut holders = HashMap::new();
    for id in local {
        let name = id.rsplit_once('@').map_or(id, |(name, _)| name);
        holders.entry(fold(name)).or_insert(id);
    }
    let mut seen = HashSet::new();
    for plugin in synced {
        if !plugin.dir.is_dir() {
            continue;
        }
        let manifest = plugin.manifest();
        let name = plugin.name(manifest.as_ref());
        let key = fold(&name);
        let holder = holders.get(&key);
        if !seen.insert(key) {
            continue;
        }
        let id = format!("{name}@synced");
        let on = plugin.required || section_enabled(enabled, &id, manifest.as_ref());
        if let (true, false, Some(holder)) = (on, plugin.required, holder) {
            section.warnings.push(Standalone {
                message: format!("\"{id}\" from claude.ai not loaded \u{2014} \"{holder}\" on this machine has the same name and takes precedence"),
                detail: json!({"type": "synced-plugin-shadowed", "related": holder}),
                source: id,
                path: None,
            });
            continue;
        }
        section.plugins.push(SectionPlugin::new(id, plugin.dir, manifest, on, plugin.required));
    }
    section
}

fn skills_dir_section(load: crate::skills::SkillsDirLoad, cwd: &Path) -> Section {
    let mut section = Section::new("Skills-directory plugins (.claude/skills/*):".into(), "user");
    section.show_scope = true;
    section.warning_scope = "project";
    let mut by_name = HashMap::new();
    let has_issues = !load.errors.is_empty() || !load.warnings.is_empty();
    for (index, plugin) in load.plugins.into_iter().enumerate() {
        let path = plugin.shown_path(cwd);
        let mut shown = SectionPlugin::new(plugin.id(), plugin.root, Some(plugin.manifest), plugin.enabled, false);
        shown.scope = Some(plugin.scope);
        shown.shown_path = Some(path);
        if has_issues {
            by_name.insert(plugin.name, index);
        }
        section.plugins.push(shown);
    }
    for (issues, standalone, error) in [(load.errors, &mut section.errors, true), (load.warnings, &mut section.warnings, false)] {
        for issue in issues {
            let source = issue.source.strip_suffix("@skills-dir").and_then(|name| by_name.get(name));
            let named = issue.detail.get("plugin").and_then(Value::as_str).and_then(|name| by_name.get(name));
            let row = Standalone {
                source: issue.source,
                message: issue.message,
                path: issue.detail.get("path").and_then(Value::as_str).map(str::to_string),
                detail: issue_detail(&issue.detail),
            };
            let Some(&index) = source.or(named).filter(|_| issue.detail.get("orphan") != Some(&Value::Bool(true))) else {
                standalone.push(row);
                continue;
            };
            let mut attach = |index: usize, row| {
                let plugin = &mut section.plugins[index];
                if error { plugin.errors.push(row); } else { plugin.notes.push(row); }
            };
            if let Some(&other) = named.filter(|&&other| other != index) {
                attach(other, row.clone());
            }
            attach(index, row);
        }
    }
    for shown in &mut section.plugins {
        let name = shown.id.rsplit_once('@').unwrap().0;
        shown.notes.extend(engine_note(shown, name, true));
    }
    section
}

fn listed_builtins(enabled: &HashMap<String, bool>, terminal: bool) -> Vec<(&'static BuiltIn, String, bool)> {
    let policy = config::setting_by_source("enabledPlugins").into_iter().rev()
        .find(|(source, _)| source == "policySettings").map(|(_, table)| table);
    let mut plugins = Vec::new();
    for built in builtin::CATALOG.iter().filter(|built| built.listed(terminal)) {
        let id = built.id();
        let on = if built.policy_only {
            config::plugin_order().sec_default_enabled()
        } else {
            policy.as_ref().and_then(|table| table.get(&id)?.as_bool())
                .or_else(|| enabled.get(&id).copied()).unwrap_or(built.default_enabled)
        };
        plugins.push((built, id, on));
    }
    plugins.sort_unstable_by_key(|(built, ..)| built.name);
    plugins
}

fn builtin_json_row(built: &BuiltIn, id: String, enabled: bool, describe: bool) -> Value {
    let mut row = Map::new();
    row.insert("id".into(), Value::String(id));
    row.insert("version".into(), json!("unknown"));
    row.insert("scope".into(), json!("user"));
    row.insert("enabled".into(), Value::Bool(enabled));
    if matches!(built.name, "cc-plugin-agents-md" | "cc-plugin-privacy") {
        row.insert("hasUserConfig".into(), json!(true));
    }
    if describe {
        row.insert("displayName".into(), json!(built.display_name));
        row.insert("summary".into(), json!(built.summary));
        let group = match built.category {
            Category::Interface => "interface",
            Category::Commands => "commands",
            Category::ModelInput => "model-input",
            Category::SkillsAndAgents => "skills-and-agents",
            Category::Notices => "notices",
            Category::Background => "background",
            Category::Security => "security",
            Category::Other => "other",
        };
        row.insert("category".into(), json!(group));
        row.insert("defaultEnabled".into(), json!(built.default_enabled));
    }
    Value::Object(row)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_keeps_first_source_and_distinguishes_remote_from_missing() {
        let catalog = InstalledCatalog::index(json!({
            "metadata": {"pluginRoot":"plugins"},
            "plugins": [
                {"name":"remote","source":{"source":"github"}},
                {"name":"remote","source":"./other"},
                {"name":"local","source":"first"},
                {"name":"local","source":"second"}
            ]
        }));
        assert_eq!(catalog.sources.get("remote"), Some(&None));
        assert!(!catalog.sources.contains_key("missing"));
        let root = json!({"installLocation":"/team"});
        let source = catalog.sources["local"].as_deref().unwrap();
        assert_eq!(plugin_folder(&root, &catalog.manifest, source).unwrap(), Path::new("/team/plugins/first"));
    }

    #[test]
    fn a_look_alike_catalog_name_is_refused_only_under_an_ascii_look_alike_registration() {
        assert!(name_refused("claude-official-tools", Some(&json!({"name": "claude-official-tools"}))));
        assert!(!name_refused("team-tools", Some(&json!({"name": "team-tools"}))));
        assert!(!name_refused("claude-official-tools", Some(&json!({"name": "team-tools"}))));
        assert!(!name_refused("claude-official-tools", None));
    }

    #[test]
    fn malformed_display_fields_are_named_in_schema_order() {
        let manifest = json!({
            "name": "p", "keywords": "one", "author": "Ada", "homepage": "not a url",
            "description": "fine", "license": null, "repository": "https://example.com/r",
        });
        assert_eq!(malformed_display_fields(&manifest), ["author", "homepage", "license", "keywords"]);
        assert!(malformed_display_fields(&json!({"name": "p", "author": {"name": "Ada", "url": "x"}, "homepage": " https://a.example "})).is_empty());
        assert_eq!(malformed_display_fields(&json!({"author": {"name": ""}})), ["author"]);
    }

    #[test]
    fn the_ignored_field_note_names_each_field_and_agrees_in_number() {
        assert_eq!(
            manifest_field_note(&json!({"name": "p", "homepage": 7})).as_deref(),
            Some("\"homepage\" in plugin.json is malformed and ignored. Earlier versions of Claude Code refused this plugin")
        );
        assert_eq!(
            manifest_field_note(&json!({"name": "p", "author": "Ada", "homepage": "nope", "keywords": [1]})).as_deref(),
            Some("\"author\" and \"homepage\" and \"keywords\" in plugin.json are malformed and ignored. Earlier versions of Claude Code refused this plugin")
        );
        assert_eq!(manifest_field_note(&json!({"name": "p", "description": "fine"})), None);
    }

    #[test]
    fn a_plugin_with_malformed_display_fields_still_loads_its_hooks_and_mcp_servers() {
        let dir = std::env::temp_dir().join(format!("plugin-display-fields-{}", uuid::Uuid::new_v4().simple()));
        let root = dir.join("p");
        std::fs::create_dir_all(root.join(".claude-plugin")).unwrap();
        std::fs::create_dir_all(root.join("hooks")).unwrap();
        let manifest = json!({"name": "p", "version": "1.0.0", "author": "Ada", "homepage": 7, "keywords": "one"});
        std::fs::write(root.join(".claude-plugin/plugin.json"), manifest.to_string()).unwrap();
        std::fs::write(root.join("hooks/hooks.json"), json!({"hooks": {"Stop": [{"hooks": [{"type": "command", "command": "echo stop"}]}]}}).to_string()).unwrap();
        std::fs::write(root.join(".mcp.json"), json!({"mcpServers": {"tools": {"command": "run-tools"}}}).to_string()).unwrap();
        let hooks = crate::plugin_hooks::load(&root).expect("the plugin loads");
        assert_eq!(hooks.keys().collect::<Vec<_>>(), ["Stop"]);
        assert_eq!(plugin_mcp_servers(&root), Some(json!({"tools": {"command": "run-tools", "args": []}})));
        assert_eq!(
            manifest_field_note(&manifest).as_deref(),
            Some("\"author\" and \"homepage\" and \"keywords\" in plugin.json are malformed and ignored. Earlier versions of Claude Code refused this plugin")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn skills_directory_issues_follow_both_names_once_and_keep_orphans_separate() {
        use crate::skills::{SkillsDirIssue, SkillsDirLoad, SkillsDirPlugin};
        let plugins = ["one", "two"].into_iter().map(|name| SkillsDirPlugin {
            name: name.into(), root: PathBuf::from(name), scope: "user", manifest: json!({}), enabled: true,
        }).collect();
        let issue = |message: &str, detail| SkillsDirIssue { source: "one@skills-dir".into(), message: message.into(), detail };
        let load = SkillsDirLoad {
            plugins,
            warnings: vec![
                issue("shared", json!({"plugin": "two"})),
                issue("once", json!({"plugin": "one"})),
                issue("separate", json!({"plugin": "two", "orphan": true})),
            ],
            errors: Vec::new(),
        };
        let section = skills_dir_section(load, Path::new("."));
        let messages = |issues: &[Standalone]| issues.iter().map(|row| row.message.clone()).collect::<Vec<_>>();
        assert_eq!(messages(&section.plugins[0].notes), ["shared", "once"]);
        assert_eq!(messages(&section.plugins[1].notes), ["shared"]);
        assert_eq!(messages(&section.warnings), ["separate"]);
    }

    #[test]
    fn skills_dir_plugins_list_with_scope_short_path_and_their_own_notes() {
        use crate::skills::{SkillsDirIssue, SkillsDirLoad, SkillsDirPlugin};
        let cwd = Path::new("/work/repo");
        let root = cwd.join(".claude").join("skills").join("lint");
        let shown = format!("    Path: .{0}.claude{0}skills{0}lint", std::path::MAIN_SEPARATOR);
        let issue = |source: &str, message: &str, detail: Value| SkillsDirIssue { source: source.into(), message: message.into(), detail };
        let load = SkillsDirLoad {
            plugins: vec![SkillsDirPlugin { name: "lint".into(), root: root.clone(), scope: "project", manifest: json!({"name": "lint", "version": "1.2.0"}), enabled: true }],
            errors: vec![issue("dup@skills-dir", "Not loaded \u{2014} same name", json!({"type": "generic-error", "orphan": true, "source": "dup@skills-dir", "error": "x"}))],
            warnings: vec![
                issue("lint@skills-dir", "monitor (m) was not armed", json!({"type": "project-scope-server-stripped", "source": "lint@skills-dir", "plugin": "lint", "monitors": ["m"]})),
                issue("(suppressed)@skills-dir", "1 project-scope directory skipped", json!({"type": "project-scope-suppressed-untrusted", "source": "(suppressed)@skills-dir", "count": 1})),
            ],
        };
        let section = skills_dir_section(load, cwd);
        assert_eq!(
            section.text_lines(Marks { terminal: false, linux: false }),
            [
                "Skills-directory plugins (.claude/skills/*):",
                "",
                "  ⚠ 1 project-scope directory skipped",
                "",
                "  ❯ lint@skills-dir",
                "    Version: 1.2.0",
                "    Scope: project",
                shown.as_str(),
                "    Status: ✔ loaded",
                "    Note: monitor (m) was not armed",
                "",
                "  ❯ dup@skills-dir: ✘ Not loaded \u{2014} same name",
                "",
            ]
        );
        let tty = section.text_lines(Marks { terminal: true, linux: false });
        assert_eq!((tty[4].as_str(), tty[11].as_str()), ("  \u{2022} lint@skills-dir", "  \u{2022} dup@skills-dir: \u{2718} Not loaded \u{2014} same name"));
        let rows = section.json_rows();
        assert_eq!(
            rows[0],
            json!({
                "id": "lint@skills-dir", "version": "1.2.0", "scope": "project", "enabled": true, "installPath": root.to_string_lossy(),
                "notes": ["monitor (m) was not armed"], "noteDetails": [{"type": "project-scope-server-stripped", "plugin": "lint"}],
            })
        );
        assert_eq!((rows[1]["scope"].as_str(), rows[1]["enabled"].as_bool()), (Some("user"), Some(false)));
        assert_eq!(rows[1]["errorDetails"], json!([{"type": "generic-error"}]));
        assert_eq!((rows[2]["scope"].as_str(), rows[2]["enabled"].as_bool()), (Some("project"), Some(false)));
    }

    #[test]
    fn a_skills_folder_plugin_outside_its_range_loads_with_a_note_after_its_own() {
        use crate::skills::{SkillsDirIssue, SkillsDirLoad, SkillsDirPlugin};
        let cwd = Path::new("/work/repo");
        let plugin = |name: &str, range: Value, enabled: bool| SkillsDirPlugin {
            name: name.into(),
            root: cwd.join(".claude/skills").join(name),
            scope: "project",
            manifest: json!({"name": name, "engines": {"claude-code": range}}),
            enabled,
        };
        let load = SkillsDirLoad {
            plugins: vec![plugin("future", json!(">=999.0.0"), true), plugin("garbled", json!(7), true), plugin("off", json!(">=999.0.0"), false)],
            errors: Vec::new(),
            warnings: vec![SkillsDirIssue {
                source: "future@skills-dir".into(),
                message: "monitor (m) was not armed".into(),
                detail: json!({"type": "project-scope-server-stripped", "plugin": "future"}),
            }],
        };
        let rows = skills_dir_section(load, cwd).json_rows();
        let exempt = format!("It needs Claude Code >=999.0.0, this is {}. It loads anyway, because it's read from a local folder", config::VERSION);
        assert_eq!(rows[0]["enabled"], json!(true));
        assert_eq!(rows[0]["notes"], json!(["monitor (m) was not armed", exempt]));
        assert_eq!(rows[0]["noteDetails"][1], json!({"type": "engine-range-exempt", "plugin": "future"}));
        assert_eq!(rows[1]["notes"], json!(["Its Claude Code range isn't text, so it's ignored"]));
        assert_eq!(rows[1]["noteDetails"], json!([{"type": "engine-range-invalid", "plugin": "garbled"}]));
        assert_eq!(rows[2].get("notes"), None);
    }
}
