use crate::util::ValueExt;
use std::path::Path;

use serde_json::{json, Map, Value};

use crate::handler;
use crate::sdk_control::initialize::{agents_listing, available_output_styles, commands_listing};
use crate::sdk_control::{ControlError, Ctx, HandlerResult, Mode, Registration, Reply, Request};

pub fn handlers() -> Vec<Registration> {
    vec![
        ("reload_plugins", handler!(reload_plugins), Mode::Ordered),
        ("reload_skills", handler!(reload_skills), Mode::Ordered),
        ("reload_output_styles", handler!(reload_output_styles), Mode::Ordered),
    ]
}

async fn reload_output_styles(ctx: Ctx, _request: Request) -> HandlerResult {
    let cwd = ctx.rt.cwd();
    let names = tokio::task::spawn_blocking(move || available_output_styles(&cwd))
        .await
        .map_err(|_| ControlError::new("reload_output_styles failed"))?;
    Ok(Reply::body(json!({ "available_output_styles": names })))
}

async fn reload_skills(ctx: Ctx, _request: Request) -> HandlerResult {
    crate::skills_sync::reload().await;
    let cwd = ctx.rt.cwd();
    let model = ctx.rt.model.lock().map(|model| model.clone()).unwrap_or_default();
    let skills = tokio::task::spawn_blocking(move || skills_listing(&cwd, &model))
        .await
        .map_err(|_| ControlError::new("reload_skills failed"))?;
    Ok(Reply::body(json!({ "skills": skills })))
}

fn skills_listing(cwd: &Path, model: &str) -> Vec<Value> {
    let discovered = crate::skills::discover(cwd);
    let commands = crate::commands::load_custom_commands(cwd);
    let registry = commands_listing(cwd, model);
    crate::skills::entries(&discovered, &commands)
        .into_iter()
        .map(|entry| {
            let skill = discovered.iter().find(|skill| skill.name == entry.name);
            let mut row = match registry.iter().find(|row| row.str_at("name") == Some(entry.name.as_str())) {
                Some(Value::Object(row)) => {
                    let mut row = row.clone();
                    row.remove("menuDescription");
                    row.remove("descriptionEnding");
                    row
                }
                _ => {
                    let mut row = Map::new();
                    row.insert("name".into(), json!(entry.name));
                    row.insert("description".into(), json!(entry.description));
                    row.insert("argumentHint".into(), json!(""));
                    row
                }
            };
            if let Some(tag) = skill.and_then(|skill| match skill.source {
                crate::skills::SkillSource::User => Some("user"),
                crate::skills::SkillSource::Project => Some("project"),
                _ => None,
            }) {
                row.insert("description".into(), json!(format!("{} ({tag})", entry.description)));
            }
            if skill.is_some_and(|skill| matches!(skill.source, crate::skills::SkillSource::Bundled)) {
                row.insert("builtin".into(), json!(true));
            }
            Value::Object(row)
        })
        .collect()
}

async fn reload_plugins(ctx: Ctx, request: Request) -> HandlerResult {
    if request.get("refuse_if_busy").is_some_and(|value| value.as_bool() != Some(false) && !value.is_null()) && ctx.session.turn_running() {
        return Err(ControlError::coded(
            "The session is busy, so plugins were not reloaded. Ask again once it is idle.",
            "reload_plugins_busy",
        ));
    }
    crate::spare::SPARE.release_held_plugins();
    let cwd = ctx.rt.cwd();
    let model = ctx.rt.model.lock().map(|model| model.clone()).unwrap_or_default();
    let (commands, agents, plugins) = tokio::task::spawn_blocking(move || {
        (commands_listing(&cwd, &model), agents_listing(&cwd), plugins_listing(&cwd))
    })
    .await
    .map_err(|_| ControlError::new("reload_plugins failed"))?;
    Ok(Reply::body(json!({
        "commands": commands,
        "agents": agents,
        "plugins": plugins,
        "mcpServers": crate::mcp::status_rows(),
        "error_count": 0,
    })))
}

fn plugins_listing(cwd: &Path) -> Vec<Value> {
    let mut plugins: Vec<Value> = crate::config::enabled_builtin_plugins()
        .into_iter()
        .map(|name| json!({ "name": name, "path": "builtin", "source": format!("{name}@builtin") }))
        .collect();
    for (name, path, id) in crate::skills::installed_plugin_records(cwd) {
        plugins.push(json!({ "name": name, "path": path.display().to_string(), "source": id }));
    }
    plugins
}
