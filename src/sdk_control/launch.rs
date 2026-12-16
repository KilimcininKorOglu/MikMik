use crate::util::ValueExt;
use std::io::{BufRead, Read};
use std::path::PathBuf;
use std::sync::{LazyLock, OnceLock};

use parking_lot::Mutex;
use serde_json::{Map, Value};

const FIRST_LINE_LIMIT: usize = 268_435_456;

#[derive(Debug, Default)]
pub struct Taken {
    pub managed_settings: Option<Map<String, Value>>,
    pub settings: Option<Map<String, Value>>,
    pub disallowed_tools: Option<Vec<String>>,
    pub additional_directories: Option<Vec<String>>,
    pub mcp_servers: Option<Map<String, Value>>,
    pub mcp_config_item: Option<String>,
    pub plugin_dirs: Vec<String>,
    pub plugin_dirs_no_mcp: Vec<String>,
    pub organization_plugin_dirs: Vec<String>,
}

#[derive(Debug)]
pub enum Verdict {
    Absent,
    Violation { cause: Cause, message: String },
    Applied(Box<Taken>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    FirstLine,
    Plugins,
    McpServers,
    ManagedSettings,
    Settings,
    DisallowedTools,
    AdditionalDirectories,
}

impl Cause {
    pub fn reason(self) -> Option<&'static str> {
        match self {
            Cause::FirstLine => Some("initialize_not_first"),
            Cause::ManagedSettings => Some("managed_settings_not_delivered"),
            Cause::Settings | Cause::DisallowedTools | Cause::AdditionalDirectories => Some("initialize_fields_not_delivered"),
            Cause::Plugins | Cause::McpServers => None,
        }
    }
}

static READ: OnceLock<Verdict> = OnceLock::new();

static FIRST_LINE: LazyLock<Mutex<Option<String>>> = LazyLock::new(Default::default);

fn first_line() -> Result<Option<String>, ()> {
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    loop {
        let mut line = Vec::new();
        let read = input.by_ref().take(FIRST_LINE_LIMIT as u64 + 1).read_until(b'\n', &mut line);
        match read {
            Ok(0) | Err(_) => return Ok(None),
            Ok(_) => {}
        }
        if line.len() > FIRST_LINE_LIMIT {
            return Err(());
        }
        let text = String::from_utf8_lossy(&line).into_owned();
        if !text.trim().is_empty() {
            return Ok(Some(text.trim_end_matches(['\n', '\r']).to_string()));
        }
    }
}

pub fn read(managed: bool, fields: &[String]) -> &'static Verdict {
    READ.get_or_init(|| match first_line() {
        Ok(None) => {
            crate::skills::debug_log_at("WARN", "--await-initialize: stdin ended before an initialize request arrived");
            Verdict::Absent
        }
        Err(()) => {
            crate::skills::debug_log_at("ERROR", "--await-initialize: first stdin line exceeds the line-size ceiling; not parsed");
            Verdict::Absent
        }
        Ok(Some(line)) => {
            let verdict = judge(&line, managed, fields);
            if matches!(verdict, Verdict::Applied(_)) {
                // Handed back to the input, ahead of the rest of stdin.
                *FIRST_LINE.lock() = Some(line);
            }
            verdict
        }
    })
}

pub fn take_first_line() -> Option<String> {
    FIRST_LINE.lock().take()
}

fn violation(cause: Cause, message: impl Into<String>) -> Verdict {
    Verdict::Violation { cause, message: message.into() }
}

fn judge(line: &str, managed: bool, fields: &[String]) -> Verdict {
    let first = |message: &str| violation(Cause::FirstLine, message);
    let text = line.strip_prefix('\u{feff}').unwrap_or(line);
    let Ok(Value::Object(frame)) = serde_json::from_str::<Value>(text) else {
        return first("Error: --await-initialize requires the initialize control request as the first stdin line, and the first line is not valid JSON.");
    };
    let request = frame.obj_at("request");
    let Some(request) = request.filter(|request| frame.str_at("type") == Some("control_request") && request.str_at("subtype") == Some("initialize")) else {
        return first("Error: --await-initialize requires the initialize control request as the first stdin line, and the first line is a different message.");
    };
    let mut plugin_dirs = Vec::new();
    let mut plugin_dirs_no_mcp = Vec::new();
    let mut organization_plugin_dirs = Vec::new();
    if let Some(plugins) = request.get("plugins").filter(|value| !value.is_null()) {
        let entries = plugins.as_array().and_then(|list| {
            list.iter()
                .map(|entry| {
                    let entry = entry.as_object()?;
                    if entry.str_at("type") != Some("local") {
                        return None;
                    }
                    let path = entry.str_at("path")?;
                    let skip = match entry.get("skipMcpDiscovery") {
                        None => false,
                        Some(Value::Bool(flag)) => *flag,
                        Some(_) => return None,
                    };
                    let required = entry.get("requiredByOrganization") == Some(&Value::Bool(true));
                    Some((path.to_string(), skip, required))
                })
                .collect::<Option<Vec<_>>>()
        });
        let Some(entries) = entries else {
            return violation(Cause::Plugins, "Error: initialize.plugins must be an array of { type: 'local', path: string, skipMcpDiscovery?: boolean } entries.");
        };
        for (path, skip, required) in entries {
            if required {
                organization_plugin_dirs.push(path.clone());
            }
            if skip {
                plugin_dirs_no_mcp.push(path);
            } else {
                plugin_dirs.push(path);
            }
        }
    }
    let mut mcp_servers = None;
    let mut mcp_config_item = None;
    if let Some(servers) = request.get("mcpServers") {
        let Some(map) = servers.as_object() else {
            return violation(Cause::McpServers, "Error: initialize.mcpServers must be a JSON object of MCP server configs keyed by server name.");
        };
        if !map.is_empty() {
            mcp_config_item = Some(serde_json::json!({ "mcpServers": servers }).to_string());
            mcp_servers = Some(map.clone());
        }
    }
    let mut taken = Taken { plugin_dirs, plugin_dirs_no_mcp, organization_plugin_dirs, mcp_servers, mcp_config_item, ..Taken::default() };
    if managed {
        let Some(settings) = request.obj_at("managedSettings") else {
            return violation(Cause::ManagedSettings, "Error: --managed-settings-in-initialize requires initialize.managedSettings to be a JSON object.");
        };
        taken.managed_settings = Some(settings.clone());
    }
    if fields.iter().any(|name| name == "settings") {
        let Some(settings) = request.obj_at("settings") else {
            return violation(Cause::Settings, "Error: --initialize-fields=settings requires initialize.settings to be a JSON object.");
        };
        taken.settings = Some(settings.clone());
    }
    for (name, cause) in [("disallowedTools", Cause::DisallowedTools), ("additionalDirectories", Cause::AdditionalDirectories)] {
        if !fields.iter().any(|field| field == name) {
            continue;
        }
        let list = request.get(name).and_then(Value::as_array).and_then(|list| list.iter().map(|item| item.as_str().map(str::to_string)).collect::<Option<Vec<_>>>());
        let Some(list) = list else {
            return violation(cause, format!("Error: --initialize-fields={name} requires initialize.{name} to be a list of strings."));
        };
        if name == "disallowedTools" {
            taken.disallowed_tools = Some(list);
        } else {
            taken.additional_directories = Some(list);
        }
    }
    crate::skills::debug_log_at("DEBUG", "sdk_launch_initialize");
    Verdict::Applied(Box::new(taken))
}

pub fn absent_message(option: &str) -> String {
    format!("Error: {option}: no usable initialize request was read. Stdin ended or failed, or its first line went over the limit of 268,435,456 characters.")
}

pub fn taken() -> Option<&'static Taken> {
    match READ.get() {
        Some(Verdict::Applied(taken)) => Some(taken),
        _ => None,
    }
}

pub fn organization_plugin_dirs() -> &'static [String] {
    taken().map_or(&[], |taken| taken.organization_plugin_dirs.as_slice())
}

pub fn field_applied(name: &str, request: &Map<String, Value>) -> Option<bool> {
    let carried = request.get(name)?;
    let Some(taken) = taken() else { return Some(false) };
    let same = match name {
        "managedSettings" => taken.managed_settings.as_ref().map(|settings| Value::Object(settings.clone())).as_ref() == Some(carried),
        "settings" => taken.settings.as_ref().map(|settings| Value::Object(settings.clone())).as_ref() == Some(carried),
        "disallowedTools" => taken.disallowed_tools.as_ref().map(|list| list.iter().cloned().map(Value::String).collect::<Vec<_>>()).map(Value::Array).as_ref() == Some(carried),
        "additionalDirectories" => taken.additional_directories.as_ref().map(|list| list.iter().cloned().map(Value::String).collect::<Vec<_>>()).map(Value::Array).as_ref() == Some(carried),
        "mcpServers" => taken.mcp_servers.as_ref().map(|servers| Value::Object(servers.clone())).as_ref() == Some(carried),
        _ => false,
    };
    Some(same)
}

pub fn mcp_servers_applied(request: &Map<String, Value>) -> Option<bool> {
    let carried = request.get("mcpServers").filter(|value| !value.is_null())?;
    if carried.as_object().is_some_and(Map::is_empty) {
        return None;
    }
    field_applied("mcpServers", request)
}

static CLI_NO_MCP: LazyLock<Mutex<Vec<PathBuf>>> = LazyLock::new(Default::default);

pub fn note_cli_no_mcp(dirs: &[PathBuf]) {
    *CLI_NO_MCP.lock() = dirs.to_vec();
}

pub fn no_mcp_dirs() -> Vec<PathBuf> {
    let mut dirs = CLI_NO_MCP.lock().clone();
    dirs.extend(taken().map(|taken| taken.plugin_dirs_no_mcp.iter().map(PathBuf::from).collect::<Vec<_>>()).unwrap_or_default());
    dirs
}

pub fn skips_mcp_discovery(root: &std::path::Path) -> bool {
    let root = crate::platform::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let cwd = std::env::current_dir().unwrap_or_default();
    no_mcp_dirs().into_iter().any(|dir| {
        let dir = cwd.join(dir);
        crate::platform::canonicalize(&dir).unwrap_or(dir) == root
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_literal_true_marks_an_initialize_plugin_as_required_by_the_organization() {
        let line = r#"{"type":"control_request","request":{"subtype":"initialize","plugins":[
            {"type":"local","path":"/org/a","requiredByOrganization":true},
            {"type":"local","path":"/own/b","requiredByOrganization":"yes"},
            {"type":"local","path":"/org/c","skipMcpDiscovery":true,"requiredByOrganization":true}]}}"#;
        let Verdict::Applied(taken) = judge(&line.replace('\n', ""), false, &[]) else { panic!("initialize was refused") };
        assert_eq!(taken.organization_plugin_dirs, ["/org/a", "/org/c"]);
        assert_eq!(taken.plugin_dirs, ["/org/a", "/own/b"]);
        assert_eq!(taken.plugin_dirs_no_mcp, ["/org/c"]);
    }
}
