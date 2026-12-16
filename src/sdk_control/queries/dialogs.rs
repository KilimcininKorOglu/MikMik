use crate::util::ValueExt;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::handler;
use crate::sdk_control::{ControlError, Ctx, HandlerResult, Mode, Registration, Reply, Request};

pub fn handlers() -> Vec<Registration> {
    vec![
        ("get_memory_dialog", handler!(get_memory_dialog), Mode::Ordered),
        ("get_skills_dialog", handler!(get_skills_dialog), Mode::Ordered),
        ("get_sandbox_dialog", handler!(get_sandbox_dialog), Mode::Ordered),
        ("get_chrome_dialog", handler!(get_chrome_dialog), Mode::Ordered),
        ("get_chrome_browsers", handler!(chrome_browsers), Mode::Detached),
        ("select_chrome_browser", handler!(chrome_browsers), Mode::Detached),
        ("set_chrome_browser_hints", handler!(set_chrome_browser_hints), Mode::Ordered),
    ]
}

fn saved_in(path: &Path, cwd: &Path) -> String {
    if let Ok(relative) = path.strip_prefix(cwd) {
        return format!("./{}", relative.display());
    }
    if let Some(home) = crate::platform::home_dir() {
        if let Ok(rest) = path.strip_prefix(&home) {
            return format!("~/{}", rest.display());
        }
    }
    path.display().to_string()
}

fn same_file(a: &Path, b: &Path) -> bool {
    a == b || crate::platform::canonicalize(a).ok().zip(crate::platform::canonicalize(b).ok()).is_some_and(|(a, b)| a == b)
}

fn modified_ms(path: &Path) -> u64 {
    std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

async fn get_memory_dialog(ctx: Ctx, _request: Request) -> HandlerResult {
    if crate::sdk_control::connection::refuses_views() {
        return Err(super::unavailable_on_connection("get_memory_dialog"));
    }
    let cwd = ctx.rt.cwd();
    let bare = ctx.rt.bare;
    let raise_allowed = crate::memory_dream::raise_allowed(&ctx.rt);
    let dream_running = crate::memory_dream::is_running();
    let response = tokio::task::spawn_blocking(move || memory_dialog(&cwd, bare, raise_allowed, dream_running))
        .await
        .map_err(|_| ControlError::new("get_memory_dialog failed"))?;
    Ok(Reply::body(response))
}

fn memory_dialog(cwd: &Path, bare: bool, raise_allowed: bool, dream_running: bool) -> Value {
    let user = crate::config::config_dir().join("CLAUDE.md");
    let project = cwd.join("CLAUDE.md");
    let checked_in = crate::config::git_is_repo(cwd);
    let row = |path: &Path| -> Value {
        let (kind, label, description) = if same_file(path, &user) {
            ("user", "User instructions".to_string(), format!("Saved in {}", saved_in(path, cwd)))
        } else if same_file(path, &project) {
            let verb = if checked_in { "Checked in at" } else { "Saved in" };
            ("project", "Project instructions".to_string(), format!("{verb} ./CLAUDE.md"))
        } else if same_file(path, &cwd.join(".claude").join("CLAUDE.md")) {
            ("project-alt", ".claude/CLAUDE.md".to_string(), String::new())
        } else if same_file(path, &cwd.join("CLAUDE.local.md")) {
            ("local", "CLAUDE.local.md".to_string(), String::new())
        } else {
            let label = match path.strip_prefix(cwd) {
                Ok(relative) => relative.display().to_string(),
                Err(_) => saved_in(path, cwd),
            };
            ("other", label, String::new())
        };
        json!({ "kind": kind, "path": path.display().to_string(), "label": label, "description": description, "exists": path.exists() })
    };
    let loaded = crate::config::collect_memory(cwd, bare);
    let mut files: Vec<Value> = loaded.iter().map(|file| row(&file.path)).collect();
    if !loaded.iter().any(|file| same_file(&file.path, &user)) {
        files.push(row(&user));
    }
    if !loaded.iter().any(|file| same_file(&file.path, &project)) {
        files.push(row(&project));
    }

    let auto = crate::config::auto_memory_enabled();
    let folder = crate::config::auto_memory_path(cwd, bare);
    let mut out = Map::new();
    out.insert("files".into(), Value::Array(files));
    let folders = match (&folder, auto || bare) {
        (Some(folder), true) => {
            let mut rows = vec![json!({ "kind": "auto", "path": format!("{}/", folder.display()), "label": "Open auto-memory folder", "description": "" })];
            if auto && crate::memory_dream::has_team_store() {
                rows.push(json!({ "kind": "team", "path": crate::memory_dream::team_memory_dir(folder), "label": "Open team memory folder", "description": "" }));
            }
            rows
        }
        _ => Vec::new(),
    };
    let listed = !folders.is_empty();
    out.insert("folders".into(), Value::Array(folders));
    if listed {
        out.insert("memories".into(), Value::Array(memories(folder.as_deref().unwrap_or(Path::new("")))));
    }
    let env_off = crate::env_registry::env_bool("CLAUDE_CODE_DISABLE_AUTO_MEMORY");
    let setting_off = !env_off && !auto;
    let status = if auto {
        "on".to_string()
    } else if env_off {
        "off, set by CLAUDE_CODE_DISABLE_AUTO_MEMORY".to_string()
    } else {
        "off".to_string()
    };
    out.insert("auto_memory".into(), json!({ "enabled": auto, "toggleable": !env_off, "status": status }));
    let _ = setting_off;
    let shown = auto && crate::memory_dream::available();
    let enabled = crate::memory_dream::enabled();
    let last = shown.then(|| crate::memory_dream::last_dreamt(cwd, bare));
    let row = crate::memory_dream::row(auto, enabled, dream_running, last, raise_allowed, crate::memory_dream::now_ms());
    let held_by = set_by("autoDreamEnabled");
    let status = match held_by {
        Some(source) => format!("{}, set by {source}", row.status),
        None => row.status.to_string(),
    };
    out.insert(
        "auto_dream".into(),
        json!({ "shown": shown, "enabled": enabled, "toggleable": row.toggleable && held_by.is_none(), "status": status, "detail": row.detail }),
    );
    Value::Object(out)
}

fn set_by(key: &str) -> Option<&'static str> {
    let (source, _) = crate::config::setting_by_source(key).pop()?;
    (source != "userSettings").then(|| crate::permissions::source_display(&source))
}

fn memories(folder: &Path) -> Vec<Value> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|extension| extension == "md") {
                out.push(path);
            }
        }
    }
    let mut files = Vec::new();
    walk(folder, &mut files);
    let index = folder.join("MEMORY.md");
    files.retain(|path| path != &index);
    files.sort_by_key(|path| std::cmp::Reverse(modified_ms(path)));
    files.truncate(200);
    let mut all = Vec::new();
    if index.exists() {
        all.push(index);
    }
    all.extend(files);
    all.into_iter()
        .map(|path| {
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            let (description, kind, stamp) = frontmatter(&text);
            let name = path.strip_prefix(folder).map(|relative| relative.display().to_string()).unwrap_or_default();
            json!({
                "name": name,
                "path": path.display().to_string(),
                "description": description,
                "type": kind,
                "modified_ms": stamp.unwrap_or_else(|| modified_ms(&path)),
            })
        })
        .collect()
}

fn frontmatter(text: &str) -> (Value, Value, Option<u64>) {
    let mut description = Value::Null;
    let mut kind = Value::Null;
    let mut stamp = None;
    if let Some(rest) = text.strip_prefix("---\n") {
        if let Some(end) = rest.find("\n---") {
            for line in rest[..end].lines() {
                let Some((key, value)) = line.split_once(':') else { continue };
                let value = value.trim().trim_matches(|c| c == '"' || c == '\'');
                match key.trim() {
                    "description" => description = json!(value),
                    "type" if matches!(value, "user" | "feedback" | "project" | "reference") => kind = json!(value),
                    "modified" => {
                        stamp = chrono::DateTime::parse_from_rfc3339(value).ok().map(|time| time.timestamp_millis().max(0) as u64);
                    }
                    _ => {}
                }
            }
        }
    }
    (description, kind, stamp)
}

async fn get_skills_dialog(ctx: Ctx, _request: Request) -> HandlerResult {
    if crate::sdk_control::connection::refuses_views() {
        return Err(super::unavailable_on_connection("get_skills_dialog"));
    }
    let cwd = ctx.rt.cwd();
    let rows = tokio::task::spawn_blocking(move || skills_rows(&cwd))
        .await
        .map_err(|_| ControlError::new("get_skills_dialog failed"))?;
    Ok(Reply::body(json!({ "skills": rows })))
}

fn skills_rows(cwd: &Path) -> Vec<Value> {
    use crate::skills::SkillSource::*;
    let skills = crate::skills::discover_for_menu(cwd);
    let tiers = crate::config::settings_sources();
    // The tier a `skillOverrides` entry comes from decides whether a local
    // setting can still change it.
    let override_for = |name: &str| -> Option<(String, &'static str)> {
        let mut found = None;
        for (tier, settings) in &tiers {
            if let Some(value) = settings.get("skillOverrides").and_then(|map| map.get(name)).and_then(Value::as_str) {
                found = Some((value.to_string(), tier.as_str()));
            }
        }
        found.map(|(value, tier)| {
            let lock = match tier {
                "policySettings" => "policy",
                "flagSettings" => "flag",
                _ => "",
            };
            (value, lock)
        })
    };
    let order = |source: &crate::skills::SkillSource| match source {
        User => 0,
        Project => 1,
        Plugin => 2,
        Synced => 3,
        Bundled => 4,
    };
    let mut rows: Vec<(u8, String, Value)> = Vec::new();
    for skill in skills.iter().filter(|skill| !matches!(skill.source, Bundled)) {
        let overridden = override_for(&skill.name);
        let (state, locked_by) = if skill.disable_model_invocation {
            ("user-invocable-only", Some("author"))
        } else if matches!(skill.source, Plugin) {
            let state = match overridden.as_ref().map(|(value, _)| value.as_str()) {
                Some("name-only") => "name-only",
                Some("user-invocable-only") => "user-invocable-only",
                Some("off") => "off",
                _ => "on",
            };
            (state, Some("plugin"))
        } else {
            match overridden.as_ref() {
                Some((value, lock)) => {
                    let state = match value.as_str() {
                        "name-only" => "name-only",
                        "user-invocable-only" => "user-invocable-only",
                        "off" => "off",
                        _ => "on",
                    };
                    (state, (!lock.is_empty()).then_some(*lock))
                }
                None => ("on", None),
            }
        };
        // The listing line the model sees: a skill it may invoke carries its
        // source after the description.
        let line = if skill.disable_model_invocation {
            format!("- {}: {}", skill.name, skill.description)
        } else {
            let tag = match skill.source {
                User => "user",
                Project => "project",
                Plugin => "plugin",
                Synced => "synced",
                Bundled => "bundled",
            };
            format!("- {}: {} ({tag})", skill.name, skill.description)
        };
        let mut row = Map::new();
        row.insert("name".into(), json!(skill.name));
        row.insert("display_name".into(), json!(skill.name));
        row.insert("description".into(), json!(skill.description));
        row.insert(
            "source".into(),
            json!(match skill.source {
                User => "user",
                Project => "project",
                Plugin => "plugin",
                Synced => "synced",
                Bundled => "built-in",
            }),
        );
        row.insert("tokens".into(), json!(line.encode_utf16().count() / 4));
        row.insert("state".into(), json!(state));
        if let Some(lock) = locked_by {
            row.insert("locked_by".into(), json!(lock));
        }
        row.insert("advertised".into(), json!(state != "off" && skill.user_invocable));
        let mut handles = Map::new();
        if let Some((_, bare)) = skill.name.split_once(':') {
            handles.insert("unqualified_name".into(), json!(bare));
        }
        row.insert("handles".into(), Value::Object(handles));
        rows.push((order(&skill.source), skill.name.clone(), Value::Object(row)));
    }
    rows.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    rows.into_iter().map(|(_, _, row)| row).collect()
}

async fn get_sandbox_dialog(ctx: Ctx, request: Request) -> HandlerResult {
    if crate::sdk_control::connection::refuses_views() {
        return Err(super::unavailable_on_connection("get_sandbox_dialog"));
    }
    // `lists` is honoured on a local stdio session (`!vhe(e) && !t$()`).
    let lists = request.get("lists") == Some(&Value::Bool(true)) && !crate::sdk_control::connection::transport_persists() && !crate::code_mode::dialog_open();
    let cwd = ctx.rt.cwd();
    let response = tokio::task::spawn_blocking(move || sandbox_dialog(&cwd, lists))
        .await
        .map_err(|_| ControlError::new("get_sandbox_dialog failed"))?;
    Ok(Reply::body(response))
}

fn sandbox_dialog(cwd: &Path, lists: bool) -> Value {
    let tiers = crate::config::settings_sources();
    let policy = crate::sandbox::Policy::from_tiers(&tiers);
    let setting = |key: &str| -> Option<&Value> { tiers.iter().rev().find_map(|(_, settings)| settings.get("sandbox").and_then(|sandbox| sandbox.get(key))) };
    let truthy = |value: &Value| match value {
        Value::Bool(value) => *value,
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Null => false,
        _ => true,
    };
    let auto_explicit = setting("autoAllowBashIfSandboxed").is_some_and(truthy);
    let policy_tier = tiers.iter().find(|(name, settings)| name == "policySettings" && settings.obj_at("sandbox").is_some_and(|sandbox| !sandbox.is_empty()));
    let locked = policy_tier.is_some_and(|(_, settings)| settings["sandbox"].get("enabled").is_some());
    let supported = std::path::Path::new("/usr/bin/sandbox-exec").exists() || cfg!(target_os = "linux");
    let enabled = policy.enabled && supported;
    let mode = if !policy.enabled {
        "disabled"
    } else if auto_explicit {
        "auto-allow"
    } else {
        "regular"
    };
    let mut out = Map::new();
    out.insert("supported".into(), json!(supported));
    out.insert("locked".into(), json!(locked));
    out.insert("overrides_locked".into(), json!(!policy.allow_unsandboxed));
    out.insert("policy_origins".into(), json!(if locked { vec!["policySettings"] } else { Vec::<&str>::new() }));
    out.insert("enabled".into(), json!(enabled));
    out.insert("enabled_in_settings".into(), json!(policy.enabled));
    out.insert("mode".into(), json!(mode));
    out.insert("auto_allow_available".into(), json!(true));
    out.insert("no_sandbox_allowed".into(), json!(true));
    out.insert("unsandboxed_fallback".into(), json!(policy.allow_unsandboxed));
    out.insert("dependencies".into(), json!({ "errors": [], "warnings": [] }));
    out.insert("excluded_commands".into(), json!(policy.excluded));
    out.insert(
        "restrictions".into(),
        json!({
            "fs_deny_read": policy.deny_read,
            "fs_allow_read": policy.allow_read,
            "fs_allow_write": policy.allow_write,
            "fs_deny_write": policy.deny_write,
            "network_allowed_domains": policy.allowed_domains,
            "network_denied_domains": policy.denied_domains,
            "network_managed": false,
            "unix_sockets": policy.allow_unix_sockets,
            "allow_all_unix_sockets": policy.allow_all_unix_sockets,
            "ignored_glob_patterns": [],
            "ignored_unix_sockets": [],
        }),
    );
    if lists {
        let display = |paths: Vec<PathBuf>| paths.into_iter().map(|path| path.display().to_string()).collect::<Vec<_>>();
        let roots: Vec<PathBuf> = Vec::new();
        let mut rows = Vec::new();
        let mut push = |id: &str, entries: Vec<String>| {
            if !entries.is_empty() {
                rows.push(json!({ "id": id, "total": entries.len(), "entries": entries }));
            }
        };
        push("reads_denied", display(crate::sandbox::read_denies(&policy, cwd)));
        push("reads_allowed", policy.allow_read.clone());
        push("writes_allowed", display(crate::sandbox::write_roots(&policy, cwd, &roots)));
        push("writes_denied", display(crate::sandbox::write_denies(&policy, cwd)));
        push("hosts_allowed", policy.allowed_domains.clone());
        push("hosts_denied", policy.denied_domains.clone());
        out.insert(
            "lists".into(),
            json!({
                "rows": rows,
                "files_confined": !policy.filesystem_disabled,
                "all_unix_sockets": policy.allow_all_unix_sockets,
                "other_hosts": "by_permission_mode",
            }),
        );
    }
    Value::Object(out)
}

async fn get_chrome_dialog(_ctx: Ctx, _request: Request) -> HandlerResult {
    if crate::sdk_control::connection::refuses_views() {
        return Err(super::unavailable_on_connection("get_chrome_dialog"));
    }
    let connected = chrome_connected();
    let mut out = Map::new();
    out.insert("allowed".into(), json!(crate::chrome::org_allows()));
    out.insert("subscriber".into(), json!(crate::chrome::subscriber()));
    out.insert("wsl".into(), json!(false));
    out.insert("installed".into(), json!(crate::chrome::known_locally()));
    out.insert("connected".into(), json!(connected));
    if connected {
        if let Some(name) = crate::chrome::paired_device_name() {
            out.insert("paired_browser".into(), json!(name));
        }
    }
    out.insert("enabled_by_default".into(), json!(crate::chrome::default_enabled().unwrap_or(false)));
    out.insert("at_startup".into(), json!(crate::chrome::should_enable(None)));
    out.insert(
        "urls".into(),
        json!({
            "install": "https://claude.ai/chrome",
            "reconnect": "https://clau.de/chrome/reconnect",
            "permissions": "https://clau.de/chrome/permissions",
        }),
    );
    Ok(Reply::body(Value::Object(out)))
}

fn chrome_connected() -> bool {
    crate::mcp::status_rows().iter().any(|row| {
        row.str_at("name").is_some_and(|name| crate::mcp::sanitize(name) == crate::chrome::SERVER_NAME)
            && row.str_at("status") == Some("connected")
    })
}

async fn chrome_browsers(ctx: Ctx, request: Request) -> HandlerResult {
    let subtype = request.str_at("subtype").unwrap_or_default().to_string();
    if crate::sdk_control::connection::refuses_views() || crate::env_registry::env_bool("CLAUDE_CODE_REMOTE") {
        return Err(super::unavailable_on_connection(&subtype));
    }
    if !chrome_connected() {
        return Err(ControlError::new("Claude in Chrome is not connected in this session"));
    }
    let prefix = format!("mcp__{}__", crate::chrome::SERVER_NAME);
    let wait = std::time::Duration::from_secs(30);
    let _ = &ctx;
    if subtype == "get_chrome_browsers" {
        let listed = list_browsers(&prefix, wait).await?;
        let paired = crate::chrome::paired_device_id();
        let browsers: Vec<Value> = listed
            .iter()
            .map(|browser| {
                let id = browser.str_at("deviceId").unwrap_or_default();
                let mut row = Map::new();
                row.insert("device_id".into(), json!(id));
                row.insert("name".into(), browser.get("name").cloned().unwrap_or(Value::Null));
                if let Some(platform) = browser.get("osPlatform") {
                    row.insert("os_platform".into(), platform.clone());
                }
                row.insert("current".into(), json!(paired.as_deref() == Some(id)));
                Value::Object(row)
            })
            .collect();
        return Ok(Reply::body(json!({ "browsers": browsers })));
    }
    let device = request.str_at("device_id").unwrap_or_default().to_string();
    let name = if device.is_empty() {
        None
    } else {
        list_browsers(&prefix, wait).await.ok().and_then(|listed| {
            listed
                .iter()
                .find(|browser| browser.str_at("deviceId") == Some(device.as_str()))
                .and_then(|browser| browser.str_at("name").map(str::to_string))
        })
    };
    let result = tokio::time::timeout(
        wait,
        crate::mcp::call_tool(&format!("{prefix}select_browser"), json!({ "deviceId": device }), None),
    )
    .await
    .map_err(|_| ControlError::new("Claude in Chrome did not answer in time"))?;
    if let Err(error) = result {
        return Err(call_failure(error));
    }
    let mut out = Map::new();
    if let Some(name) = name {
        out.insert("name".into(), json!(name));
    }
    Ok(Reply::body(Value::Object(out)))
}

async fn list_browsers(prefix: &str, wait: std::time::Duration) -> Result<Vec<Value>, ControlError> {
    let result = tokio::time::timeout(wait, crate::mcp::call_tool(&format!("{prefix}list_connected_browsers"), json!({}), None))
        .await
        .map_err(|_| ControlError::new("Claude in Chrome did not answer in time"))?
        .map_err(call_failure)?;
    let text = result
        .content
        .as_array()
        .and_then(|blocks| blocks.iter().find_map(|block| block.str_at("text")))
        .unwrap_or("[]")
        .to_string();
    Ok(serde_json::from_str::<Vec<Value>>(&text).unwrap_or_default())
}

fn call_failure(error: crate::mcp::CallError) -> ControlError {
    match error {
        crate::mcp::CallError::UnknownTool => ControlError::new("Claude in Chrome is not connected in this session"),
        crate::mcp::CallError::Failed(message) => ControlError::new(message),
    }
}

async fn set_chrome_browser_hints(_ctx: Ctx, _request: Request) -> HandlerResult {
    Err(ControlError::new("set_chrome_browser_hints is only accepted in a remote-hosted session"))
}
