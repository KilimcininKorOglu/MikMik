use std::path::{Path, PathBuf};

const SKILL_MD: &str = crate::bundled_assets::DESIGN_SYNC_SKILL_MD;
const ARTIFACT_SKILL_MD: &str = include_str!("../assets/bundled-skills/design-sync/artifact/SKILL.md");
const ARTIFACT_CALLS_BUILTIN_MD: &str = include_str!("../assets/bundled-skills/design-sync/artifact/calls-builtin.md");
const ARTIFACT_CALLS_MCP_MD: &str = include_str!("../assets/bundled-skills/design-sync/artifact/calls-mcp.md");
const ARTIFACT_SWITCH_OVER_MD: &str = include_str!("../assets/bundled-skills/design-sync/switch-over.md");

const ARTIFACT_TOOL: &str = "Artifact";
const ARTIFACTS_SERVER: &str = "claude-artifacts";

pub const CLOSING_NOTICE: &str =
    "Standalone Claude Design (claude.ai/design) closes by December 14, 2026. Claude Design now lives in Claude.";
pub const STANDALONE_NOTICE: &str =
    "This session can\u{2019}t publish your design system to Claude, so this sync goes to standalone Claude Design.";

const CONNECTING: &str = "Claude Code is still connecting to the server that /design-sync uses to publish artifacts. Tell the user that, and ask them to wait about a minute, then run /design-sync again in this session. Tell them not to start a new session, because that restarts the connection and they'd have to wait again. Do nothing else.";

fn built_in_without_files() -> String {
    format!("/design-sync publishes to a Design System artifact on claude.ai with the {ARTIFACT_TOOL} tool. In this session that tool can't make a Design System artifact or publish files to one. Claude Code checks what this tool can do only once, when it starts, using settings from Anthropic that may not have reached it yet. Tell the user this in plain words, and ask them to start a new session and run /design-sync again. In a terminal, /clear doesn't restart Claude Code, so they need to exit and start it again. If they say /design-sync has stopped at this point before, add that the cause is most likely on Anthropic's side. Change nothing, and sync nowhere else.")
}

const REPO_SYNCS_TO_ARTIFACT: &str = "This repo syncs its design system to a Design System artifact on claude.ai (it has a `.design-sync/artifact.json`, or one that cannot be checked), and this session cannot publish to one.";

const CALLS_SENTENCE: &str = "is in **The four calls**, which a run is given after this text.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolSet {
    BuiltIn,
    Mcp,
}

impl ToolSet {
    fn key(self) -> &'static str {
        match self {
            ToolSet::BuiltIn => "builtin",
            ToolSet::Mcp => "mcp",
        }
    }

    fn calls_md(self) -> &'static str {
        match self {
            ToolSet::BuiltIn => ARTIFACT_CALLS_BUILTIN_MD,
            ToolSet::Mcp => ARTIFACT_CALLS_MCP_MD,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Facts {
    pub in_cloud: bool,
    pub driven_from_elsewhere: bool,
    pub has_tools: bool,
    pub is_connecting: bool,
    pub has_built_in: bool,
    pub may_have_types_if_started_now: bool,
    pub mcp_stands_in: bool,
    pub built_in_types: bool,
    pub organization_denied: bool,
    pub built_in_hidden_for_mcp: bool,
}

impl Facts {
    pub fn tool_set(&self) -> Option<ToolSet> {
        if self.has_tools && self.mcp_stands_in {
            Some(ToolSet::Mcp)
        } else if !self.is_connecting && self.has_built_in && self.built_in_types {
            Some(ToolSet::BuiltIn)
        } else {
            None
        }
    }
}

pub fn why_no_artifact(facts: &Facts) -> (String, &'static str) {
    if facts.in_cloud && !facts.driven_from_elsewhere {
        return ("This is a cloud session, and /design-sync publishes to an artifact only from a Claude Code session on the user's own machine, where it acts as them and they answer its questions. They can run /design-sync there.".into(), "cloud_session");
    }
    if facts.organization_denied {
        return ("The user's organization does not allow artifacts in Claude Code. Neither a new session nor any setting they can change in Claude Code will change that.".into(), "organization_denied");
    }
    if facts.driven_from_elsewhere {
        return ("This session is driven from elsewhere, over Remote Control or by a remote runner, and /design-sync publishes to an artifact only from a session that the user works in directly, on their own machine. They can run /design-sync there.".into(), "driven_from_elsewhere");
    }
    if facts.has_built_in {
        return (format!("The {ARTIFACT_TOOL} tool is in this session, but it can't publish to a Design System artifact, and starting a new session won't change that. There are two likely causes: Design System artifacts aren't switched on for their account yet, or their environment sets CLAUDE_CODE_ARTIFACT_MULTI_FILE, CLAUDE_CODE_ARTIFACT_TYPES or CLAUDE_CODE_ARTIFACT_TYPE_CATALOG to 0. If you can tell which applies, say so."), "built_in_files_off");
    }
    if !facts.built_in_hidden_for_mcp {
        return (format!("The {ARTIFACT_TOOL} tool, which /design-sync publishes with, is not available in this session. As a rule it is available in a session on the user's own machine (not `claude -p` or the SDK, unless CLAUDE_CODE_ARTIFACT=1 is set) that is signed in with claude.ai on a paid plan, has Artifacts on in /config, has no /permissions rule that denies the tool, and whose organization allows artifacts. Once that holds, they can start a new session and run /design-sync again; if it all holds already, the cause is a rarer one that this list leaves out."), "no_artifact_tool");
    }
    if facts.has_tools {
        return (format!("The {ARTIFACTS_SERVER} server is connected and its tools are here, but this session cannot publish files from this machine through them yet. /mcp and /permissions show nothing wrong. They can start a new session and run /design-sync again; if that session can't publish either, the cause is most likely on Anthropic's side."), "tools_not_usable_yet");
    }
    (format!("The tools /design-sync publishes with are missing. Point them to /mcp, which shows whether the {ARTIFACTS_SERVER} server is connected, and to /permissions, where a rule may deny one of its tools."), "tools_absent")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Road {
    Artifact(ToolSet),
    Nowhere(String),
    Standalone(String),
}

pub fn road(facts: &Facts, cwd: &Path) -> Road {
    if let Some(tool_set) = facts.tool_set() {
        return Road::Artifact(tool_set);
    }
    if facts.is_connecting {
        return Road::Nowhere(CONNECTING.into());
    }
    if facts.has_built_in && facts.may_have_types_if_started_now {
        return Road::Nowhere(built_in_without_files());
    }
    let synced_at_cwd = project_synced_before(cwd).is_some_and(|synced| !synced.at_git_root);
    let root = if synced_at_cwd { cwd.to_path_buf() } else { git_root(cwd).unwrap_or_else(|| cwd.to_path_buf()) };
    let mut seen: Vec<PathBuf> = Vec::new();
    for dir in [cwd.to_path_buf(), root] {
        if seen.contains(&dir) {
            continue;
        }
        seen.push(dir.clone());
        let folder = dir.join(".design-sync");
        match std::fs::symlink_metadata(&folder) {
            Ok(meta) if meta.file_type().is_symlink() => debug(&format!(
                "[design-sync] {} is a link, or cannot be told from one, so nothing is looked for in it",
                folder.display()
            )),
            Ok(_) => match std::fs::symlink_metadata(folder.join("artifact.json")) {
                Ok(_) => {}
                Err(error) if missing(&error) => continue,
                Err(error) => debug(&format!(
                    "[design-sync] could not look for .design-sync/artifact.json in {}: {error}",
                    dir.display()
                )),
            },
            Err(error) if missing(&error) => continue,
            Err(error) => debug(&format!(
                "[design-sync] could not look for .design-sync/artifact.json in {}: {error}",
                dir.display()
            )),
        }
        let (why, _) = why_no_artifact(facts);
        return Road::Nowhere(format!(
            "{REPO_SYNCS_TO_ARTIFACT} {why} Tell the user all of this in plain words. Change nothing, and sync nowhere else."
        ));
    }
    Road::Standalone(why_no_artifact(facts).0)
}

fn missing(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::NotFound || crate::platform::errno(&error) == Some(libc::ENOTDIR)
}

fn debug(message: &str) {
    crate::skills::debug_log_line(message);
}

fn git_root(cwd: &Path) -> Option<PathBuf> {
    crate::bash_guards::worktree::paths::git_root(&cwd.to_string_lossy()).map(PathBuf::from)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Synced {
    pub project_id: String,
    pub at_git_root: bool,
}

#[derive(PartialEq)]
enum Kind {
    Folder,
    Other,
    Absent,
}

fn kind(path: &Path) -> Kind {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_dir() => Kind::Folder,
        Ok(_) => Kind::Other,
        Err(error) if missing(&error) => Kind::Absent,
        Err(_) => Kind::Other,
    }
}

const CONFIG_CAP: u64 = 262_144;

fn read_regular(path: &Path) -> Option<String> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() || meta.len() > CONFIG_CAP {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn project_id(text: Option<String>) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(&text?).ok()?;
    let id = value.get("projectId")?.as_str()?;
    let uuid = regex::Regex::new(r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$").ok()?;
    uuid.is_match(id).then(|| id.to_lowercase())
}

pub fn project_synced_before(cwd: &Path) -> Option<Synced> {
    let root = git_root(cwd).unwrap_or_else(|| cwd.to_path_buf());
    let dirs: Vec<PathBuf> = if root == cwd { vec![cwd.to_path_buf()] } else { vec![cwd.to_path_buf(), root.clone()] };
    for dir in dirs {
        let folder = dir.join(".design-sync");
        let found = kind(&folder);
        if found == Kind::Other || (found == Kind::Folder && kind(&folder.join("artifact.json")) != Kind::Absent) {
            return None;
        }
        if found == Kind::Absent && dir != root {
            continue;
        }
        let config = folder.join("config.json");
        let inside = if found == Kind::Folder { read_regular(&config) } else { None };
        if inside.is_none() && found == Kind::Folder && kind(&config) != Kind::Absent {
            return None;
        }
        let text = inside.or_else(|| read_regular(&dir.join("design-sync.config.json")));
        return project_id(text).map(|project_id| Synced { project_id, at_git_root: dir != cwd });
    }
    None
}

fn claude_ai_origin() -> String {
    match crate::oauth::endpoints() {
        Ok(endpoints) if endpoints.base_api_url != "https://api.anthropic.com" => endpoints.base_api_url,
        _ => "https://claude.ai".to_string(),
    }
}

fn content(markdown: &str) -> String {
    crate::skills::split_frontmatter(markdown).1
}

pub fn switch_over_prompt(tool_set: ToolSet, cwd: &Path) -> Option<String> {
    let synced = project_synced_before(cwd)?;
    let sync_root = if synced.at_git_root {
        "the repo's root (what `git rev-parse --show-toplevel` prints)"
    } else {
        "the folder this session is in"
    };
    Some(
        content(ARTIFACT_SWITCH_OVER_MD)
            .trim_start()
            .replace("<project-id>", &synced.project_id)
            .replace("<project-link>", &format!("{}/design/p/{}", claude_ai_origin(), synced.project_id))
            .replace("<closing-notice>", CLOSING_NOTICE)
            .replace("<calls-file>", &format!("calls-{}.md", tool_set.key()))
            .replace("<sync-root>", sync_root),
    )
}

pub fn artifact_text(tool_set: ToolSet) -> String {
    let skill = content(ARTIFACT_SKILL_MD);
    let skill = skill.trim().replacen(
        CALLS_SENTENCE,
        &format!("{CALLS_SENTENCE} On disk it is `<skill-base-dir>/artifact/calls-{}.md`.", tool_set.key()),
        1,
    );
    format!("{skill}\n\n{}", tool_set.calls_md().trim())
}

pub fn facts(interactive: bool) -> Facts {
    let env_bool = crate::env_registry::env_bool;
    let env_set = |name: &str| crate::runtime_env::var(name).is_ok_and(|value| !value.is_empty());
    let byoc = env_bool("CLAUDE_CODE_REMOTE") && crate::runtime_env::var("CLAUDE_CODE_ENVIRONMENT_KIND").as_deref() == Ok("byoc");
    let bridge = crate::runtime_env::var("CLAUDE_CODE_ENVIRONMENT_KIND").as_deref() == Ok("bridge");
    let in_cloud = !byoc
        && (env_bool("CLAUDE_CODE_REMOTE")
            || env_set("CLAUDE_CODE_REMOTE_SESSION_ID")
            || (env_set("CLAUDE_CODE_SESSION_ACCESS_TOKEN") && !bridge));
    let driven_from_elsewhere = bridge || byoc;
    let has_built_in = !in_cloud
        && !driven_from_elsewhere
        && interactive
        && crate::tools::artifact::enabled()
        && crate::policy_limits::allowed("allow_cobalt_plinth");
    let tri = crate::env_registry::env_tri;
    let larch = crate::config::growthbook_gate("tengu_cobalt_plinth_larch");
    let multi_file = tri("CLAUDE_CODE_ARTIFACT_MULTI_FILE").unwrap_or(true);
    let types = tri("CLAUDE_CODE_ARTIFACT_TYPES").unwrap_or(larch);
    let catalog = tri("CLAUDE_CODE_ARTIFACT_TYPE_CATALOG").unwrap_or(larch);
    let may_have_types_if_started_now = multi_file && types && catalog;
    let claude_ai_login = crate::oauth::load().is_some_and(|stored| stored.scopes.iter().any(|scope| scope == "user:inference"));
    let organization_denied = matches!(
        crate::policy_limits::deny_kind("allow_cobalt_plinth"),
        Some(crate::policy_limits::DenyKind::OrgDenied)
    ) && crate::policy_limits::eligible()
        && claude_ai_login;
    Facts {
        in_cloud,
        driven_from_elsewhere,
        has_tools: false,
        is_connecting: false,
        has_built_in,
        may_have_types_if_started_now,
        mcp_stands_in: false,
        built_in_types: false,
        organization_denied,
        built_in_hidden_for_mcp: crate::tools::artifact::hidden_for_mcp(),
    }
}

pub fn body(args: &str, cwd: &Path, interactive: bool) -> String {
    body_for(&facts(interactive), args, cwd)
}

pub fn body_for(facts: &Facts, args: &str, cwd: &Path) -> String {
    let mut parts = Vec::new();
    match road(facts, cwd) {
        Road::Artifact(tool_set) => {
            parts.push(switch_over_prompt(tool_set, cwd).unwrap_or_else(|| artifact_text(tool_set)));
        }
        Road::Nowhere(prompt) => parts.push(prompt),
        Road::Standalone(why) => {
            parts.push(format!(
                "Before anything else, tell the user this, as written: \"{CLOSING_NOTICE} {STANDALONE_NOTICE}\" Then tell them briefly why this session can't publish, from what follows. Any step it names is for a later run, and this run goes on. {why} Now carry on with the text below."
            ));
            parts.push(content(SKILL_MD).trim_start().to_string());
        }
    }
    let hint = args.trim_matches(crate::session_title::js_space);
    if !hint.is_empty() {
        parts.push(format!("## Hint\n\n```\n{hint}\n```"));
    }
    parts.join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("design-sync-road-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_repo_with_an_artifact_record_goes_nowhere() {
        let dir = temp();
        std::fs::create_dir_all(dir.join(".design-sync")).unwrap();
        std::fs::write(dir.join(".design-sync/artifact.json"), "{}").unwrap();
        let Road::Nowhere(prompt) = road(&Facts::default(), &dir) else { panic!("expected nowhere") };
        assert!(prompt.starts_with(REPO_SYNCS_TO_ARTIFACT));
        assert!(prompt.ends_with("Tell the user all of this in plain words. Change nothing, and sync nowhere else."));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_design_sync_folder_without_a_record_goes_standalone() {
        let dir = temp();
        std::fs::create_dir_all(dir.join(".design-sync")).unwrap();
        assert!(matches!(road(&Facts::default(), &dir), Road::Standalone(_)));
        let body = body_for(&Facts::default(), " Acme DS ", &dir);
        assert!(body.starts_with("Before anything else, tell the user this, as written: \"Standalone Claude Design"));
        assert!(body.ends_with("## Hint\n\n```\nAcme DS\n```"));
        assert!(!body.contains("\n---\nname: design-sync"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_built_in_tool_without_types_asks_for_a_new_session() {
        let facts = Facts { has_built_in: true, may_have_types_if_started_now: true, ..Facts::default() };
        assert_eq!(road(&facts, Path::new("/nonexistent")), Road::Nowhere(built_in_without_files()));
        let facts = Facts { has_built_in: true, ..Facts::default() };
        assert_eq!(why_no_artifact(&facts).1, "built_in_files_off");
    }

    #[test]
    fn a_synced_project_id_is_read_from_the_config() {
        let dir = temp();
        std::fs::create_dir_all(dir.join(".design-sync")).unwrap();
        std::fs::write(
            dir.join(".design-sync/config.json"),
            r#"{"projectId":"0123ABCD-0123-4567-89ab-0123456789AB"}"#,
        )
        .unwrap();
        let synced = project_synced_before(&dir).unwrap();
        assert_eq!(synced.project_id, "0123abcd-0123-4567-89ab-0123456789ab");
        let text = switch_over_prompt(ToolSet::BuiltIn, &dir).unwrap();
        assert!(!text.contains("<project-id>") && !text.contains("<calls-file>"));
        assert!(text.contains("calls-builtin.md"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_artifact_text_names_its_calls_file() {
        let text = artifact_text(ToolSet::Mcp);
        assert!(text.contains("On disk it is `<skill-base-dir>/artifact/calls-mcp.md`."));
    }
}
