use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Mutex;

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Ownership {
    pub declared: bool,
    pub host_owned: BTreeSet<String>,
    pub operator: BTreeSet<String>,
    pub servers: Map<String, Value>,
}

static OWNERSHIP: Mutex<Option<Ownership>> = Mutex::new(None);

fn runner_child(env: &dyn Fn(&str) -> Option<String>) -> bool {
    crate::env_registry::env_bool_in(env, "CLAUDE_CODE_REMOTE") && env("CLAUDE_CODE_ENVIRONMENT_KIND").as_deref() == Some("byoc")
}

fn spec_servers(spec: &str, cwd: &Path) -> Map<String, Value> {
    let trimmed = spec.trim();
    let value = serde_json::from_str::<Value>(trimmed).ok().filter(Value::is_object).or_else(|| {
        let path = Path::new(trimmed);
        let path = if path.is_absolute() { path.to_path_buf() } else { cwd.join(path) };
        std::fs::read_to_string(path).ok().and_then(|text| serde_json::from_str::<Value>(&text).ok())
    });
    value.and_then(|value| value.get("mcpServers").and_then(Value::as_object).cloned()).unwrap_or_default()
}

fn comparable(config: &Value) -> Value {
    let mut config = config.clone();
    if let Some(object) = config.as_object_mut() {
        object.remove("configuredCommand");
    }
    config
}

#[derive(Debug, PartialEq)]
pub(crate) struct Note {
    pub level: &'static str,
    pub text: String,
}

pub(crate) fn sort(specs: &[String], cwd: &Path, env: &dyn Fn(&str) -> Option<String>) -> (Ownership, Vec<Note>) {
    let mut notes = Vec::new();
    let copy_path = runner_child(env).then(|| env("CLAUDE_CODE_REMOTE_MCP_CONFIG")).flatten().filter(|path| !path.is_empty());
    let delivered: Option<Map<String, Value>> = copy_path.map(|path| {
        let read = std::fs::read_to_string(&path).map_err(|error| error.to_string()).and_then(|text| {
            serde_json::from_str::<Value>(&text).map_err(|error| error.to_string()).and_then(|value| match value.get("mcpServers") {
                Some(Value::Object(servers)) => Ok(servers.clone()),
                Some(_) => Err("mcpServers: Expected object".to_string()),
                None if value.is_object() => Ok(Map::new()),
                None => Err("Expected object".to_string()),
            })
        });
        read.unwrap_or_else(|why| {
            notes.push(Note {
                level: "warn",
                text: format!("--mcp-config: the runner's copy of the MCP servers it delivered cannot be used ({why}); updates and removals of the delivered MCP servers are ignored for this session"),
            });
            Map::new()
        })
    });
    let mut ownership = Ownership { declared: delivered.is_some(), ..Ownership::default() };
    let mut candidates = Vec::new();
    for spec in specs.iter().map(|spec| spec.trim()).filter(|spec| !spec.is_empty()) {
        for (name, config) in spec_servers(spec, cwd) {
            match &delivered {
                Some(copy) if copy.get(&name).is_some_and(|held| comparable(held) == comparable(&config)) => candidates.push(name.clone()),
                Some(_) => {
                    ownership.operator.insert(name.clone());
                }
                None => {}
            }
            ownership.servers.insert(name, config);
        }
    }
    let operator_prefixes: BTreeSet<String> = ownership.operator.iter().map(|name| crate::mcp::sanitize(name)).collect();
    for name in candidates {
        if !ownership.operator.contains(&name) && !operator_prefixes.contains(&crate::mcp::sanitize(&name)) {
            ownership.host_owned.insert(name);
        }
    }
    if !ownership.declared {
        ownership.host_owned = ownership.servers.keys().cloned().collect();
    }
    if delivered.is_some() {
        let names: Vec<&str> = ownership.host_owned.iter().map(String::as_str).collect();
        notes.push(Note { level: "debug", text: format!("--mcp-config provenance: declared ({} host-delivered: {})", names.len(), names.join(", ")) });
    } else if !ownership.servers.is_empty() {
        notes.push(if runner_child(env) && env("CLAUDE_CODE_REMOTE_MCP_CONFIG").is_none() {
            Note {
                level: "warn",
                text: "--mcp-config: CLAUDE_CODE_REMOTE_MCP_CONFIG did not reach this runner's session (a runner that does not send it, or a wrapper that does not pass it on), so an update of the delivered MCP servers shuts down every --mcp-config server it does not name, the operator's own included. Upgrade a self-hosted runner, or have the wrapper pass the variable on.".into(),
            }
        } else {
            Note { level: "debug", text: "--mcp-config provenance: undeclared".into() }
        });
    }
    (ownership, notes)
}

pub(crate) fn record(specs: &[String], cwd: &Path) {
    let (ownership, notes) = sort(specs, cwd, &|name| crate::runtime_env::var(name).ok());
    for note in notes {
        crate::skills::debug_log_at(&note.level.to_uppercase(), &note.text);
    }
    *OWNERSHIP.lock().unwrap_or_else(|error| error.into_inner()) = Some(ownership);
}

pub(crate) fn set_servers_authority() -> Option<(Map<String, Value>, String)> {
    if !crate::env_registry::env_bool("CLAUDE_CODE_REMOTE") {
        return None;
    }
    let ownership = OWNERSHIP.lock().unwrap_or_else(|error| error.into_inner()).clone().unwrap_or_default();
    let host: Map<String, Value> = ownership.servers.iter().filter(|(name, _)| ownership.host_owned.contains(*name)).map(|(name, config)| (name.clone(), config.clone())).collect();
    let operator: Vec<&str> = ownership.servers.keys().filter(|name| !ownership.host_owned.contains(*name)).map(String::as_str).collect();
    let line = format!(
        "[MCP] mcp_set_servers authority: provenance {}; host-owned=[{}] operator-owned=[{}]",
        if ownership.declared { "declared" } else { "undeclared (all --mcp-config servers host-owned)" },
        host.keys().map(String::as_str).collect::<Vec<_>>().join(", "),
        operator.join(", ")
    );
    Some((host, line))
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::util::test_kit::scratch;

    #[test]
    fn a_wrappers_own_servers_stay_the_operators_when_the_runner_declares_its_copy() {
        let dir = scratch("claude-mcp-ownership");
        let delivered = r#"{"mcpServers":{"linear":{"type":"http","url":"https://mcp.linear.app"},"docs":{"type":"http","url":"https://docs.example"}}}"#;
        std::fs::write(dir.join("mcp-config.json"), delivered).unwrap();
        std::fs::write(dir.join("mcp-config.delivered.json"), delivered).unwrap();
        let copy = dir.join("mcp-config.delivered.json").to_string_lossy().into_owned();
        let env = move |name: &str| match name {
            "CLAUDE_CODE_REMOTE" => Some("true".to_string()),
            "CLAUDE_CODE_ENVIRONMENT_KIND" => Some("byoc".into()),
            "CLAUDE_CODE_REMOTE_MCP_CONFIG" => Some(copy.clone()),
            _ => None,
        };
        let specs = vec![
            "mcp-config.json".to_string(),
            r#"{"mcpServers":{"internal-tools":{"command":"/opt/tools/mcp"},"docs":{"command":"/opt/docs"}}}"#.to_string(),
        ];
        let (ownership, notes) = sort(&specs, &dir, &env);
        assert!(ownership.declared);
        assert_eq!(ownership.host_owned, BTreeSet::from(["linear".to_string()]));
        assert_eq!(ownership.operator, BTreeSet::from(["docs".to_string(), "internal-tools".to_string()]));
        assert_eq!(notes, vec![Note { level: "debug", text: "--mcp-config provenance: declared (1 host-delivered: linear)".into() }]);

        let bare = |name: &str| match name {
            "CLAUDE_CODE_REMOTE" => Some("1".to_string()),
            "CLAUDE_CODE_ENVIRONMENT_KIND" => Some("byoc".into()),
            _ => None,
        };
        let (ownership, notes) = sort(&specs, &dir, &bare);
        assert!(!ownership.declared);
        assert_eq!(ownership.host_owned.len(), 3);
        assert_eq!(notes[0].level, "warn");
        assert!(notes[0].text.starts_with("--mcp-config: CLAUDE_CODE_REMOTE_MCP_CONFIG did not reach this runner's session"));

        std::fs::write(dir.join("mcp-config.delivered.json"), "{").unwrap();
        let (ownership, notes) = sort(&specs, &dir, &env);
        assert!(ownership.declared && ownership.host_owned.is_empty());
        assert_eq!(notes[0].level, "warn");
        assert!(notes[0].text.starts_with("--mcp-config: the runner's copy of the MCP servers it delivered cannot be used ("), "{notes:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
