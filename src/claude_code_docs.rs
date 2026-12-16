use std::path::Path;

use crate::agents::AgentSource;

const GUIDE: &str = include_str!("../assets/bundled-skills/claude-code-docs/SKILL.md");
const PLUGIN_CLI: &str = include_str!("../assets/bundled-skills/claude-code-docs/plugin_cli.json");

const BUILD_HEADER: &str = "---\n\n# Current Build\n\nGenerated from the running Claude Code binary at invocation time. This is ground truth \u{2014} it overrides your training data and any documentation when they disagree about what exists in this build.";

fn js_sorted(mut lines: Vec<String>) -> Vec<String> {
    lines.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    lines
}

pub fn body(args: &str, cwd: &Path) -> String {
    let mut parts = vec![GUIDE.to_string(), format!("{BUILD_HEADER}\n\n{}", build(cwd))];
    if !args.trim_matches(crate::session_title::js_space).is_empty() {
        parts.push(format!("---\n\n## User Request\n\n{args}"));
    }
    parts.join("\n\n")
}

fn headless_description(name: &str) -> Option<&'static str> {
    Some(match name {
        "config" => "Set a setting by key",
        "context" => "Show current context usage",
        "goal" => "Set a goal \u{2014} keep working until the condition is met",
        "model" => "Set the AI model for Claude Code",
        "usage" => "Show session cost, plan usage, and what's contributing to your limits",
        _ => return None,
    })
}

fn build(cwd: &Path) -> String {
    let mut sections = Vec::new();
    // Prompt commands from a skill folder, plugin or server are listed under
    // "Custom skills"; everything the binary ships (built-ins and bundled
    // skills) that is not hidden is a command here.
    let commands: Vec<String> = crate::commands::announced_slash(cwd)
        .into_iter()
        .filter(|name| !name.contains(':') && !name.starts_with("mcp__"))
        .filter(|name| crate::commands::registry_row(name).is_some())
        .filter(|name| !crate::commands::is_hidden_command(name))
        .filter_map(|name| {
            let row = crate::commands::registry_row(&name)?;
            let aliases = if row.aliases.is_empty() {
                String::new()
            } else {
                format!(" (aliases: {})", row.aliases.iter().map(|alias| format!("/{alias}")).collect::<Vec<_>>().join(", "))
            };
            let description = match row.group {
                // The skill's own `description`, which the listing reads too.
                crate::commands::CommandGroup::Skill => {
                    let listed = crate::skills::bundled_description(&name).unwrap_or(row.search_text());
                    // The listing appends `whenToUse` (" - ..."); `n.description` is without it.
                    let marker = match name.as_str() {
                        "code-review" => " - Use the max",
                        "loop" => " - When the user wants to set up a recurring task",
                        _ => "",
                    };
                    match (marker.is_empty(), listed.find(marker)) {
                        (false, Some(at)) => listed[..at].to_string(),
                        _ => listed.to_string(),
                    }
                }
                crate::commands::CommandGroup::Builtin => headless_description(&name)
                    .map_or_else(|| crate::commands::command_description(row), str::to_string),
            };
            Some(format!("- /{name}{aliases}: {description}"))
        })
        .collect();
    if !commands.is_empty() {
        sections.push(format!("**Available commands ({} in this build):**\n{}", commands.len(), js_sorted(commands.clone()).join("\n")));
    }
    let table: Vec<serde_json::Value> = serde_json::from_str(PLUGIN_CLI).unwrap_or_default();
    let eval_on = crate::builtin_agents::plugin_eval_available();
    let hooks_modules = crate::plugin_validate::hooks_modules_offered();
    let cli: Vec<String> = table
        .iter()
        .filter(|entry| match entry.get("earlyAccess").and_then(serde_json::Value::as_str) {
            Some("pluginEval") => eval_on,
            Some("hooksModules") => hooks_modules,
            _ => true,
        })
        .map(|entry| {
            let text = |key: &str| entry.get(key).and_then(serde_json::Value::as_str).unwrap_or_default();
            let aliases = entry.get("aliases").and_then(serde_json::Value::as_array).map_or(String::new(), |aliases| {
                format!(" (aliases: {})", aliases.iter().filter_map(serde_json::Value::as_str).collect::<Vec<_>>().join(", "))
            });
            format!("- claude {}{aliases}: {}", text("usage"), text("description"))
        })
        .collect();
    sections.push(format!(
        "**`claude plugin` CLI subcommands ({} available in this session; run from a shell, not the prompt):**\n{}",
        cli.len(),
        cli.join("\n"),
    ));
    let eval_note = if eval_on {
        " For any question about it \u{2014} availability, authoring cases, graders, flags, the results JSON, the report, the sandbox, CI, troubleshooting \u{2014} or about `/skill-doctor`, read `references/plugin-eval-quickref.md`, then the matching section of `references/plugin-eval.md`; they are the offline floor and there is no public docs page yet."
    } else {
        ""
    };
    sections.push(format!("**Plugin eval:** {}{eval_note}", crate::builtin_agents::plugin_eval_status()));
    let mut custom: Vec<String> = crate::skills::discover(cwd)
        .into_iter()
        .filter(|skill| skill.source != crate::skills::SkillSource::Bundled)
        .map(|skill| format!("- /{}: {}", skill.name, skill.description))
        .collect();
    custom.extend(
        crate::commands::load_custom_commands(cwd)
            .into_iter()
            .map(|command| format!("- /{}: {}", command.name.trim_start_matches('/'), command.description)),
    );
    custom.dedup();
    if !custom.is_empty() {
        sections.push(format!("**Custom skills configured:**\n{}", js_sorted(custom).join("\n")));
    }
    let agents: Vec<String> = crate::agents::discover(cwd)
        .into_iter()
        .filter(|agent| agent.source != AgentSource::BuiltIn)
        .map(|agent| format!("- {}: {}", agent.agent_type, agent.when_to_use))
        .collect();
    if !agents.is_empty() {
        sections.push(format!("**Custom agents configured:**\n{}", js_sorted(agents).join("\n")));
    }
    let servers: Vec<String> = crate::mcp::init_servers()
        .iter()
        .filter_map(|server| server.get("name").and_then(serde_json::Value::as_str))
        .map(|name| format!("- {name}"))
        .collect();
    if !servers.is_empty() {
        sections.push(format!("**Configured MCP servers:**\n{}", js_sorted(servers).join("\n")));
    }
    let keys = crate::builtin_agents::settings_keys();
    if !keys.is_empty() {
        sections.push(format!(
            "**Settings keys configured (values omitted):** {}. To see values, the user can run `/config` or open their settings files.",
            keys.join(", "),
        ));
    }
    if let Some(releases) = recent_releases() {
        sections.push(releases);
    }
    if crate::tips::provider() != "firstParty" {
        sections.push("**Provider context:** This session is not using Anthropic's first-party API. WebSearch may be unavailable, `/feedback` is unavailable, and some features behave differently \u{2014} check the docs page for the user's specific provider. Direct issues to https://github.com/anthropics/claude-code/issues.".to_string());
    }
    sections.join("\n\n")
}

fn recent_releases() -> Option<String> {
    let text = std::fs::read_to_string(crate::config::config_dir().join("cache").join("changelog.md")).ok()?;
    let running = crate::config::VERSION.split('-').next().unwrap_or(crate::config::VERSION);
    let key = |version: &str| -> Vec<u64> { version.split('.').map(|part| part.parse().unwrap_or(0)).collect() };
    let sections = crate::startup_fetch::changelog_sections(&text);
    let recent: Vec<&(String, Vec<String>)> = sections.iter().filter(|(version, _)| key(version) <= key(running)).collect();
    let newest: Vec<String> = recent
        .iter()
        .rev()
        .take(10)
        .map(|(version, items)| format!("## {version}\n{}", items.iter().map(|item| format!("- {item}")).collect::<Vec<_>>().join("\n")))
        .collect();
    if newest.is_empty() {
        return None;
    }
    Some(format!("**Recent releases (you are running v{}):**\n{}", crate::config::VERSION, newest.join("\n\n")))
}
