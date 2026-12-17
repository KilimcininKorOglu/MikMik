use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::config;
use crate::hooks::{HookEvent, HookRunner};

const HELP: &str = include_str!("../assets/subhelp/worktree_hook.txt");
const NONCE: &str = "CLAUDE_CODE_RESULT_NONCE";

pub(crate) fn take_nonce(args: &[String]) -> Option<String> {
    let nonce = crate::runtime_env::var(NONCE).ok().filter(|value| !value.is_empty())?;
    let index = crate::root_subcommand_index(args).0?;
    if args[index] != "worktree-hook" {
        return None;
    }
    crate::runtime_env::remove_var(NONCE);
    Some(nonce)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Event {
    Create,
    Remove,
}

impl Event {
    fn name(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Remove => "remove",
        }
    }

    fn hook(self) -> HookEvent {
        match self {
            Self::Create => HookEvent::WorktreeCreate,
            Self::Remove => HookEvent::WorktreeRemove,
        }
    }
}

struct Options<'a> {
    event: Event,
    name: Option<&'a str>,
    path: Option<&'a str>,
    trusted_folder: Option<&'a str>,
}

fn parse(args: &[String], mut positional: bool) -> Result<Options<'_>, i32> {
    let mut args = args.iter().map(String::as_str);
    let (mut event, mut name, mut path, mut trusted_folder) = (None, None, None, None);
    let mut json = false;
    let mut extra = 0;
    let mut unknown = None;
    let fail = |error: &str| { eprintln!("error: {error}"); 1 };
    while let Some(raw) = args.next() {
        if positional {
            extra += 1;
            continue;
        }
        let (flag, inline) = raw.split_once('=').map_or((raw, None), |(flag, value)| (flag, Some(value)));
        let target = match flag {
            "-h" | "--help" if inline.is_none() => { print!("{HELP}"); return Err(0); }
            "--" if inline.is_none() => { positional = true; continue; }
            "--json" if inline.is_none() => { json = true; continue; }
            "--event" => &mut event,
            "--name" => &mut name,
            "--path" => &mut path,
            "--trusted-folder" => &mut trusted_folder,
            _ if raw.starts_with('-') => { unknown.get_or_insert(raw); continue; }
            _ => { extra += 1; continue; }
        };
        let value = inline.or_else(|| args.next()).ok_or_else(|| fail(&format!("option '{}', argument missing", match flag {
            "--event" => "--event <event>", "--name" => "--name <slug>", "--path" => "--path <absolute>",
            _ => "--trusted-folder <absolute>",
        })))?;
        if flag == "--event" && !matches!(value, "create" | "remove") {
            return Err(fail(&format!("option '--event <event>' argument '{value}' is invalid. Allowed choices are create, remove.")));
        }
        *target = Some(value);
    }
    if !json { return Err(fail("required option '--json' not specified")); }
    let event = if let Some(event) = event {
        if event == "create" { Event::Create } else { Event::Remove }
    } else {
        return Err(fail("required option '--event <event>' not specified"));
    };
    if let Some(flag) = unknown {
        let error = flag.strip_prefix("--").map_or_else(|| format!("error: unknown option '{flag}'"), |name| {
            crate::unknown_option(name, &crate::OptionSurface::parse(HELP))
        });
        eprintln!("{error}");
        return Err(1);
    }
    if extra > 0 {
        return Err(fail(&format!("too many arguments for 'worktree-hook'. Expected 0 arguments but got {extra}.")));
    }
    Ok(Options { event, name, path, trusted_folder })
}

fn emit(mut frame: Value, nonce: Option<&str>) -> bool {
    if let Some(nonce) = nonce {
        frame["nonce"] = json!(nonce);
    }
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{frame}").and_then(|()| stdout.flush()).is_ok()
}

fn refused(event: Event, reason: &str, nonce: Option<&str>) -> i32 {
    emit(json!({"event": event.name(), "outcome": "refused", "reason": reason}), nonce);
    1
}

fn failed(event: Event, message: &str, nonce: Option<&str>) -> i32 {
    let redacted = crate::agentview::redact(message);
    let end = redacted.char_indices().nth(2000).map_or(redacted.len(), |(index, _)| index);
    emit(json!({"event": event.name(), "outcome": "failed", "message": &redacted[..end]}), nonce);
    1
}

fn unsafe_path(path: &Path) -> bool {
    path.to_str().is_none_or(crate::tools::path_display::holds_hidden)
}

fn removal_target(cwd: &Path, target: &Path, repo: Option<&Path>) -> Result<PathBuf, &'static str> {
    let real = crate::platform::canonicalize(&target).map_err(|_| "Worktree not removed: the real path could not be verified")?;
    let home = crate::platform::home_dir().map(|home| crate::platform::canonicalize(&home).unwrap_or(home));
    if std::iter::once(cwd).chain(repo).chain(home.as_deref()).any(|protected| protected.starts_with(&real)) {
        return Err("Worktree not removed: the path is or holds the project, its repository or the home directory");
    }
    if repo.is_some_and(|root| real.starts_with(root.join(".git"))) || real.join(".git").is_file() {
        return Err("Worktree not removed: Git-managed worktrees must be removed by Git");
    }
    if real != target || unsafe_path(&real) || !real.is_dir() {
        return Err("Worktree not removed: the path must name a real directory without links");
    }
    Ok(real)
}

pub(crate) async fn run(
    args: &[String], positional: bool, settings: Option<&str>, sources: Option<&str>,
    alternate_config_root: bool, bare: bool, nonce: Option<&str>,
) -> i32 {
    let options = match parse(args, positional) {
        Ok(options) => options,
        Err(code) => return code,
    };
    let event = options.event;
    let refuse = |reason| refused(event, reason, nonce);
    if std::io::stdout().is_terminal() { return refuse("stdout_is_tty"); }
    if crate::runtime_env::var_os("CLAUDE_CODE_CHILD_SESSION").is_some_and(|value| !value.is_empty()) { return refuse("spawned_by_session"); }
    let ignore_trust = crate::argv_fast::ignoring_persisted_trust();
    if options.trusted_folder.is_some() == ignore_trust { return refuse("trust_not_stated"); }
    if event == Event::Create && options.trusted_folder.is_none() { return refuse("create_wants_a_trusted_folder"); }
    if alternate_config_root || config::project_config_root().is_some() { return refuse("project_config_root"); }
    if crate::runtime_env::var_os("CLAUDE_CODE_SYNC_PLUGIN_INSTALL").is_some_and(|value| !value.is_empty()) { return refuse("sync_plugin_install"); }
    let Ok(cwd) = std::env::current_dir().and_then(|dir| crate::platform::canonicalize(&dir)) else { return refuse("unsafe_path"); };
    if options.trusted_folder.is_some_and(|folder| Some(folder) != cwd.to_str()) { return refuse("trusted_folder_is_not_cwd"); }
    let repo = cwd.ancestors().find(|dir| dir.join(".git").exists());
    if unsafe_path(&cwd) || repo.is_some_and(unsafe_path) { return refuse("unsafe_path"); }
    let value = match (event, options.name, options.path) {
        (Event::Create, Some(name), None) => name,
        (Event::Remove, None, Some(path)) if crate::platform::is_absolute(path) => path,
        _ => return refuse("bad_usage"),
    };
    if event == Event::Create {
        if value.is_empty() { return refuse("bad_usage"); }
        if let Some(error) = crate::tools::worktree::name_error(value) { return failed(event, &error, nonce); }
    }
    config::init_global_config();
    if options.trusted_folder.is_some() {
        config::trust_session();
    }
    // Without a trusted folder, removal may use only the person's hooks and managed hooks.
    let (settings, sources) = if ignore_trust {
        let user = sources.is_none_or(|list| list.split(',').any(|source| source.trim() == "user"));
        (None, Some(if user { "user" } else { "" }))
    } else {
        (settings, sources)
    };
    config::set_setting_sources(sources, bare);
    let loaded = config::load_settings(&cwd, settings, sources, bare);
    if crate::managed_settings::policy_unreadable() { return refuse("policy_wait_stopped"); }
    // Do not invoke a workspace hook while an organization pin cannot be checked here.
    if loaded.merged.extra.get("forceLoginOrgUUID").is_some_and(|value| !value.is_null()) { return refuse("org_pin_mismatch"); }
    let hooks = config::session_hooks(&cwd, &loaded);
    let runner = HookRunner::new(hooks, cwd.clone(), !bare).gated_by_trust(!ignore_trust, &cwd);
    let runner = if event == Event::Create && crate::env_registry::env_bool("CLAUDE_CODE_RESTRICT_PERSONAL_CONFIG") {
        match runner.managed_only() {
            Ok(managed) => managed,
            Err(_) => return refuse("policy_wait_stopped"),
        }
    } else {
        runner
    };
    if !runner.has(event.hook()) {
        return i32::from(!emit(json!({"event": event.name(), "outcome": "not_configured"}), nonce));
    }
    let remove = if event == Event::Remove {
        match removal_target(&cwd, Path::new(value), repo) {
            Ok(real) => Some(real),
            Err(error) => return failed(event, error, nonce),
        }
    } else {
        None
    };
    if !emit(json!({"event": event.name(), "outcome": "started"}), nonce) {
        return 1;
    }
    let possible_checkouts = runner.eligible_commands(event.hook(), None).any(|hook| hook.plugin_id.is_some());
    let session_id = uuid::Uuid::new_v4().to_string();
    let transcript = config::project_dir(&cwd).join(format!("{session_id}.jsonl"));
    let argument = remove.as_deref().and_then(Path::to_str).unwrap_or(value);
    let output = runner.run_worktree(event.hook(), argument, &session_id, &transcript.to_string_lossy()).await;
    let reply = match (output, remove) {
        (Ok(path), None) => {
            let Ok(path) = crate::platform::canonicalize(&cwd.join(path)) else { return failed(event, "WorktreeCreate hook did not return an existing directory", nonce); };
            if !path.is_dir() || cwd.starts_with(&path) || unsafe_path(&path) { return failed(event, "WorktreeCreate hook did not return a different directory", nonce); }
            json!({"event": "create", "outcome": "ok", "worktreePath": path, "mayBeCheckouts": possible_checkouts})
        }
        (Ok(_), Some(path)) if std::fs::symlink_metadata(&path).is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound) => {
            json!({"event": "remove", "outcome": "removed"})
        }
        (Ok(_), Some(_)) => return failed(event, "Worktree not removed: it is still there", nonce),
        (Err(error), _) if !error.is_empty() => return failed(event, &error, nonce),
        (Err(_), _) => return failed(event, "Worktree hook did not complete", nonce),
    };
    i32::from(!emit(reply, nonce))
}
