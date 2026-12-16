use crate::onboarding::trust::{join_list, plural, Facts};
use std::io::{BufRead, IsTerminal, Write};
use std::path::Path;

const FEATURE_NAME: &str = "Remote Control";
const COMMAND: &str = "claude rc";
const OPENING: &str = "Remote Control starts Claude Code sessions in this folder, driven from your other devices:";
const GRANT: &str = "Sessions started here can read, edit, and execute files, and this folder's project settings (hooks, MCP servers, permission rules, helper commands) apply to them.";
const APPLY_NOTE: &str = "These will apply without asking. Only proceed if you trust this configuration.";
const SECURITY_GUIDE: &str = "Security guide: https://code.claude.com/docs/en/security";

fn can_prompt() -> bool {
    std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal()
        && !crate::env_registry::parse_bool(crate::env_registry::process_env("CI").as_deref())
}

fn is_home(dir: &Path) -> bool {
    let home = crate::platform::home_dir().and_then(|home| crate::platform::canonicalize(home).ok());
    home.is_some_and(|home| crate::platform::canonicalize(dir).is_ok_and(|resolved| resolved == home))
}

fn warnings(facts: &Facts) -> Vec<String> {
    let mut lines = Vec::new();
    let mark = "\u{26a0}";
    let mut warn = |text: String| lines.push(format!("  {mark} {text}"));
    if !facts.helpers.is_empty() {
        warn(format!("This folder runs credential helper commands (apiKeyHelper, awsAuthRefresh and the like), declared in {}", join_list(&facts.helpers, None)));
    }
    if !facts.header_helpers.is_empty() {
        warn(format!("This folder runs commands to mint HTTP headers (headersHelper), declared in {}", join_list(&facts.header_helpers, None)));
    }
    if !facts.env_files.is_empty() {
        warn(format!("This folder sets environment variables for every session here (they can redirect requests and credentials, or change which programs run), declared in {}", join_list(&facts.env_files, None)));
    }
    if !facts.hook_declarations.is_empty() {
        warn(format!("This folder configures hooks that run commands, declared in {}", join_list(&facts.hook_declarations, None)));
    }
    if facts.mcp_unread {
        warn("Couldn't check a .mcp.json path in this folder or above it, so any MCP servers it declares aren't listed. Sessions started here may launch them without asking".to_string());
    }
    if !facts.allow.sources.is_empty() {
        let count = facts.allow.raw_count;
        let rules = if facts.allow.rules.is_empty() { "(rule names contain unprintable characters)".to_string() } else { join_list(&facts.allow.rules, Some(8)) };
        warn(format!("This folder pre-approves {count} {} in {}: {rules}", plural(count, "tool permission", "tool permissions"), join_list(&facts.allow.sources, None)));
    }
    if !facts.dirs.sources.is_empty() {
        let count = facts.dirs.raw_count;
        let dirs = if facts.dirs.dirs.is_empty() { "(directory names contain unprintable characters)".to_string() } else { join_list(&facts.dirs.dirs, Some(6)) };
        warn(format!("This folder adds {count} {} to the workspace in {}: {dirs}", plural(count, "directory", "directories"), join_list(&facts.dirs.sources, None)));
    }
    if lines.is_empty() {
        return lines;
    }
    lines.push(APPLY_NOTE.to_string());
    lines
}

pub fn ensure_trusted(cwd: &Path) -> Result<(), String> {
    if crate::config::project_trusted(cwd) {
        return Ok(());
    }
    let dir = crate::platform::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let shown = dir.to_string_lossy().into_owned();
    let home = is_home(cwd);
    let refusal = if home {
        format!("Error: Workspace not trusted. {shown} is your home directory, and for security home-directory trust is never saved, so running `claude` here first won't help. Run `{COMMAND}` from a project directory instead (run `claude` there once to accept the trust dialog).")
    } else {
        format!("Error: Workspace not trusted. Please run `claude` in {shown} first to review and accept the workspace trust dialog.")
    };
    if !can_prompt() {
        return Err(refusal);
    }
    let name = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| shown.clone());
    let facts = Facts::gather(cwd);
    let mut out = String::new();
    out.push_str(&format!("\n{OPENING}\n  {shown}\n\nQuick safety check: is this a project you created or one you trust? {GRANT}\n"));
    for line in warnings(&facts) {
        out.push_str(&format!("{line}\n"));
    }
    if !home {
        if let Some(repository) = facts.repository.as_deref() {
            out.push_str(&format!("This folder is part of the repository at {repository}; trusting it trusts that whole repository, including when you run `claude` there.\n"));
        }
    } else {
        out.push_str("This is your home directory, so trust lasts for this run only and is not saved.\n");
    }
    out.push_str(&format!("{SECURITY_GUIDE}\n"));
    print!("{out}");
    print!("Trust {name}? [y/N] ");
    let _ = std::io::stdout().flush();
    let mut answer = String::new();
    let _ = std::io::stdin().lock().read_line(&mut answer);
    if !matches!(answer.trim().to_lowercase().as_str(), "y" | "yes") {
        return Err(format!("{FEATURE_NAME} did not start: {shown} is not trusted. Run `{COMMAND}` again to trust it."));
    }
    if home {
        crate::config::trust_session();
    } else {
        crate::config::trust_project(cwd);
    }
    Ok(())
}
