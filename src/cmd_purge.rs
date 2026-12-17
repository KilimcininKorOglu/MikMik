use std::collections::HashSet;
use std::io::{IsTerminal, Read, Write};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::config;
use crate::console;
use crate::node_path::{basename, dirname, error_code, join, node_error, normalize, resolve, resolve_from};

const RENAMED: &str = "`claude project purge` is now `claude purge`";
const PROJECT_HELP: &str = include_str!("../assets/subhelp/project.txt");
const PROJECT_PURGE_HELP: &str = include_str!("../assets/subhelp/project_purge.txt");
const CONFIG_ENTRY: &str = "project entry in ~/.claude.json (trust, history, MCP servers)";
const SHELL_SNAPSHOTS: &str = "shell-snapshots/ are not project-scoped and will not be touched";
const HISTORY: &str = "history.jsonl";
const TRANSCRIPTS: &str = "project transcripts (.jsonl) and memory/";
const ALL_TRANSCRIPTS: &str = "all project transcripts (.jsonl), memory/ and files saved from connectors";
const LONG_NAME: usize = 200;
const CWD_LINES: usize = 50;
const WINDOW: usize = 65536;
const LIVE_STAGING_MS: u128 = 60_000;
const LOCK_STALE: Duration = Duration::from_secs(10);
const BACKUP_INTERVAL_MS: u128 = 60_000;
const BACKUPS_KEPT: usize = 5;

#[derive(Default)]
struct Options {
    dry_run: bool,
    yes: bool,
    interactive: bool,
    all: bool,
}

#[derive(Clone)]
enum Kind {
    Dir,
    LinkedTranscripts,
    File,
    ConfigKey,
    HistoryLines(Vec<String>),
    HistorySiblings,
}

#[derive(Clone)]
struct Item {
    path: String,
    kind: Kind,
    reason: String,
}

struct Failure {
    message: String,
    code: String,
}

impl Failure {
    fn with_reason(mut self, reason: &str) -> Self {
        self.message = format!("{reason}\n    {}", self.message);
        self
    }

    fn unreadable_transcripts(folder: &str, error: &std::io::Error) -> Failure {
        let detail = io_detail(error, "scandir", folder);
        Failure {
            message: format!("Couldn't read the transcripts in {folder}: {detail}. They stay, with their sessions' edit history, task lists and debug logs. Fix the cause and run the command again."),
            code: "transcripts_unreadable".into(),
        }
    }

    fn linked_transcripts(folder: &str) -> Failure {
        Failure {
            message: format!("{folder} is a link that purge can't safely follow, such as one to a network share. Check where it leads for this project's transcripts."),
            code: "transcripts_linked".into(),
        }
    }

    fn linked_folder_left(path: &str, all: bool) -> Failure {
        let advice = if all {
            "Delete what Claude Code saved behind it"
        } else {
            "Another project may use the folder behind it. Delete only what this project saved there"
        };
        Failure {
            message: format!("{path} is a link, so it was left. {advice}, then remove the link if this message stays."),
            code: "linked_folder_remains".into(),
        }
    }
}

fn io_detail(error: &std::io::Error, syscall: &str, path: &str) -> String {
    let code = error_code(error);
    match code.as_str() {
        "EACCES" | "EPERM" => format!("permission denied, or another program has the file open ({code})"),
        "EROFS" => "the disk is read-only (EROFS)".into(),
        "EBUSY" => "another program is using the file (EBUSY)".into(),
        _ => node_error(error, syscall, path),
    }
}

#[derive(Debug)]
enum Folder {
    Readable(Vec<String>),
    Unreadable(std::io::Error),
    Linked,
    Refused,
}

struct Stopped(String);

type Step<T> = Result<T, Stopped>;

pub fn run(rest: &[String]) -> i32 {
    purge(rest, false)
}

pub fn run_project(rest: &[String]) -> i32 {
    match rest.first().map(String::as_str) {
        Some("purge") => purge(&rest[1..], true),
        Some("help") => match rest.get(1).map(String::as_str) {
            None => {
                print!("{PROJECT_HELP}");
                0
            }
            Some("purge") => {
                print!("{PROJECT_PURGE_HELP}");
                0
            }
            Some(_) => {
                eprint!("{PROJECT_HELP}");
                1
            }
        },
        _ => {
            eprint!("{PROJECT_HELP}");
            1
        }
    }
}

fn share_path(path: &str) -> bool {
    crate::platform::path_cmp::network_path(path) || path.starts_with(r"\??\")
}

#[cfg(windows)]
fn remote_drive(path: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    let Some(root) = path.ancestors().last() else { return true };
    let root: Vec<u16> = root.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: the drive root is NUL-terminated and lives through the call.
    matches!(unsafe { GetDriveTypeW(root.as_ptr()) }, 0 | 1 | 4)
}

// Check each link destination before looking below it. Canonicalizing the
// whole name first could already open a remote share.
fn local_config_home(home: &Path, remote_drive: impl Fn(&Path) -> bool) -> bool {
    let Ok(mut path) = std::path::absolute(home) else { return false };
    'links: for _ in 0..40 {
        if share_path(&path.to_string_lossy()) || remote_drive(&path) {
            return false;
        }
        let mut prefix = std::path::PathBuf::new();
        let mut parts = path.components();
        while let Some(part) = parts.next() {
            prefix.push(part);
            if matches!(part, std::path::Component::Prefix(_) | std::path::Component::RootDir) {
                continue;
            }
            match std::fs::symlink_metadata(&prefix) {
                Ok(meta) if link_metadata(&meta) => {
                    let Ok(target) = std::fs::read_link(&prefix) else { return false };
                    if share_path(&target.to_string_lossy()) {
                        return false;
                    }
                    prefix.pop();
                    path = prefix.join(target).join(parts.as_path());
                    continue 'links;
                }
                Ok(_) => {}
                Err(error) => return error.kind() == std::io::ErrorKind::NotFound,
            }
        }
        return true;
    }
    false
}

fn unsafe_home_failure(home: &str, target: Option<&str>, all: bool) -> Failure {
    let projects = join(home, "projects");
    let folder = match target {
        Some(target) if !all => join(&projects, &project_folder_name(&resolve(target))),
        _ => projects,
    };
    let scope = if all { "all projects" } else { "only this project" };
    Failure {
        message: format!("Purge could not verify that {home} is local. Nothing was deleted. Check {folder} for transcripts, memory/ and files saved from connectors. For {scope}, delete the corresponding entries in tasks/, debug/, file-history/ and history.jsonl by hand."),
        code: "transcripts_linked".into(),
    }
}

fn purge(rest: &[String], alias: bool) -> i32 {
    if alias {
        warn(&format!("{RENAMED}. The old name still works for now."));
    }
    let (options, path) = parse(rest);
    #[cfg(windows)]
    if !local_config_home(&config::config_dir(), remote_drive) {
        return finish(vec![unsafe_home_failure(&config_home(), path.as_deref(), options.all)], "", false);
    }
    config::init_global_config();
    match handle(path, &options) {
        Ok(code) => code,
        Err(Stopped(message)) => {
            console::cli_failure(&sanitize(&format!(
                "Purge stopped before it finished: {message}\nSome items may still be on disk. Run the command again; `--dry-run` lists what is left."
            )));
            1
        }
    }
}

fn parse(rest: &[String]) -> (Options, Option<String>) {
    let mut options = Options::default();
    let mut path = None;
    let mut ended = false;
    for arg in rest {
        if !ended && arg == "--" {
            ended = true;
        } else if !ended && arg.starts_with("--") {
            match arg.as_str() {
                "--dry-run" => options.dry_run = true,
                "--yes" => options.yes = true,
                "--interactive" => options.interactive = true,
                "--all" => options.all = true,
                _ => {}
            }
        } else if !ended && arg.len() > 1 && arg.starts_with('-') {
            for flag in arg.chars().skip(1) {
                match flag {
                    'y' => options.yes = true,
                    'i' => options.interactive = true,
                    _ => {}
                }
            }
        } else if path.is_none() {
            path = Some(arg.clone());
        }
    }
    (options, path.filter(|path| !path.is_empty()))
}

fn items_word(count: usize) -> &'static str {
    if count == 1 { "item" } else { "items" }
}

const NOTHING_DELETED: &str = "Stopped. Nothing was deleted.";

fn no_prompt_here(next: &str) -> Option<String> {
    if !std::io::stdin().is_terminal() && std::fs::OpenOptions::new().read(true).open("/dev/tty").is_err() {
        return Some(format!(
            "{}, and the terminal device (/dev/tty) couldn't be opened to read the keyboard instead.\nStart claude directly from a terminal.\n{next}",
            crate::startup_guards::NO_KEYBOARD
        ));
    }
    if !std::io::stdout().is_terminal() && !std::io::stderr().is_terminal() {
        return Some(format!(
            "Claude Code can't show a prompt here: stdout and stderr are both piped or redirected.\nRun claude with at least one of them going to the terminal.\n{next}"
        ));
    }
    None
}

fn mirrors(prompting: bool) -> bool {
    prompting && !std::io::stdout().is_terminal() && std::io::stderr().is_terminal()
}

fn handle(path: Option<String>, options: &Options) -> Step<i32> {
    let home = config_home();
    if options.all {
        if path.is_some() {
            console::cli_failure("Use either a path or --all, not both.");
            return Ok(1);
        }
        if options.interactive {
            console::cli_failure("-i/--interactive doesn't work with --all.");
            return Ok(1);
        }
        let (items, warnings, mut failures) = plan_all(&home);
        if items.is_empty() && !failures.is_empty() {
            return Ok(finish(failures, "", false));
        }
        if items.is_empty() {
            console::cli_failure(&format!("No Claude Code project data found under {home}."));
            return Ok(1);
        }
        let mirror = mirrors(!options.dry_run && !options.yes);
        show_plan("all projects", &items, &warnings, mirror);
        if options.dry_run {
            return Ok(dry_run(items.len(), &failures));
        }
        let count = items.len();
        if !options.yes && !confirm(&format!("Delete {count} {} for all projects from this computer? This can't be undone.", items_word(count))) {
            return Ok(aborted(NOTHING_DELETED));
        }
        let mut deleted = Vec::new();
        for item in &items {
            let found = delete(item, &home)?;
            if found.is_empty() {
                note_deleted(&mut deleted, item);
            }
            failures.extend(found);
        }
        if failures.is_empty() {
            say_deleted(&deleted, mirror);
        }
        return Ok(finish(failures, &format!("Purged {count} {} across all projects.", items_word(count)), mirror));
    }
    let target = match path {
        Some(path) => resolve(&path),
        None => {
            if let Some(refusal) = no_prompt_here("Or name a project path, without -i: claude purge <path>. Add --dry-run to see what it would delete.") {
                return Ok(aborted(&refusal));
            }
            match pick_project() {
                Some(target) => target,
                None => return Ok(aborted(NOTHING_DELETED)),
            }
        }
    };
    let (items, warnings, blocked) = plan_project(&target, &home)?;
    if items.is_empty() && blocked.is_empty() {
        console::cli_failure(&sanitize(&format!("No Claude Code project data found for {target} under {home}.")));
        return Ok(1);
    }
    let mirror = mirrors(!options.dry_run && !items.is_empty() && (options.interactive || !options.yes));
    if !items.is_empty() {
        show_plan(&target, &items, &warnings, mirror);
    }
    if options.dry_run {
        return Ok(dry_run(items.len(), &blocked));
    }
    if items.is_empty() {
        return Ok(finish(blocked, "", mirror));
    }
    if options.interactive {
        if let Some(refusal) = no_prompt_here("Or run without -i to confirm the whole list once; that [y/N] prompt reads stdin.") {
            return Ok(aborted(&format!("{refusal}\n{NOTHING_DELETED}")));
        }
    } else if !options.yes && !confirm(&format!("Delete {} item(s) for {target} from this computer? This can't be undone.", items.len())) {
        return Ok(aborted(NOTHING_DELETED));
    }
    purge_items(&target, &home, &items, blocked, mirror, options.interactive)
}

fn purge_items(target: &str, home: &str, items: &[Item], blocked: Vec<Failure>, mirror: bool, interactive: bool) -> Step<i32> {
    let mut choices = interactive.then(|| [
        Choice::plain("Delete"),
        Choice::plain("Skip"),
        Choice::plain("Delete this and all remaining"),
        Choice::plain("Stop"),
    ]);
    let mut deleted = 0;
    let mut deleted_labels = Vec::new();
    let mut remaining_folders = Vec::new();
    let mut record_failure = None;
    let mut failures = blocked;
    for (index, item) in items.iter().enumerate() {
        if let Some(menu) = &choices {
            let title = format!("[{}/{}] {}", index + 1, items.len(), describe(item));
            match select(&title, menu, 0) {
                Some(1) => continue,
                Some(2) => choices = None,
                Some(0) => {}
                _ => return Ok(aborted(&format!("Stopped. {deleted} {} deleted.", items_word(deleted)))),
            }
        }
        let found = delete(item, home)?;
        if found.is_empty() {
            deleted += 1;
            note_deleted(&mut deleted_labels, item);
        } else {
            if item.reason == TRANSCRIPTS && found.iter().any(|failure| {
                failure.code == "linked_folder_remains" || failure.code.starts_with("delete_failed_")
            }) {
                record_failure.get_or_insert(failures.len());
                remaining_folders.push(basename(&item.path));
            }
            failures.extend(found);
        }
    }
    if let Some(index) = record_failure {
        match save_purge_record(home, target, &remaining_folders) {
            Ok(dir) => say(&format!("Saved the session ids and folder names of what's left, with this project's path, in {dir} so that the next purge can find them."), mirror),
            Err(error) => failures[index].message.push_str(&format!(" Claude Code couldn't save a record of it: {error}")),
        }
    }
    let summary = if interactive {
        format!("Purged {deleted} of {} {} for {target}.", items.len(), items_word(items.len()))
    } else {
        format!("Purged {deleted} {} for {target}.", items_word(deleted))
    };
    if failures.is_empty() {
        say_deleted(&deleted_labels, mirror);
    }
    Ok(finish(failures, &summary, mirror))
}

/// The kind of data an item held, as the `Deleted:` summary names it: one
/// line per kind, so a session's logs, tasks and edit history are named once
/// for all the sessions they came from.
fn deleted_label(reason: &str) -> &str {
    if reason.starts_with("debug log for session ") {
        "session debug logs"
    } else if reason.starts_with("tasks for session ") {
        "session task lists"
    } else if reason.starts_with("file edit history for session ") {
        "session file edit history"
    } else {
        reason
    }
}

fn note_deleted(labels: &mut Vec<String>, item: &Item) {
    let label = deleted_label(&item.reason);
    if !labels.iter().any(|seen| seen == label) {
        labels.push(label.to_string());
    }
}

fn say_deleted(labels: &[String], mirror: bool) {
    if labels.is_empty() {
        return;
    }
    say("Deleted:", mirror);
    for label in labels {
        say(&format!("  {label}"), mirror);
    }
}

fn finish(failures: Vec<Failure>, summary: &str, mirror: bool) -> i32 {
    if failures.is_empty() {
        say(summary, mirror);
        return 0;
    }
    console::cli_failure(&sanitize(&failure_text(&failures)));
    1
}

fn failure_text(failures: &[Failure]) -> String {
    let undeleted = failures.iter().any(|failure| failure.code.starts_with("delete_failed_"));
    let messages: Vec<&str> = failures.iter().map(|failure| failure.message.as_str()).collect();
    let mut text = format!("Couldn't delete {} {}:\n  {}", failures.len(), items_word(failures.len()), messages.join("\n  "));
    if undeleted {
        text.push_str("\nWhat could not be deleted is still on disk: fix the cause and run the command again, or delete those paths by hand.");
    }
    text
}

fn say(text: &str, mirror: bool) {
    println!("{text}");
    if mirror {
        eprintln!("{}", sanitize(text));
    }
}

fn dry_run(count: usize, blocked: &[Failure]) -> i32 {
    if blocked.is_empty() {
        println!("Dry run: {count} item(s) would be deleted.");
        return 0;
    }
    println!("Dry run: nothing was deleted. A purge would report this:");
    let _ = std::io::stdout().flush();
    console::cli_failure(&sanitize(&failure_text(blocked)));
    1
}

fn aborted(text: &str) -> i32 {
    console::cli_failure(text);
    1
}

fn describe(item: &Item) -> String {
    let head = match &item.kind {
        Kind::ConfigKey => format!("config: projects[\"{}\"]", item.path),
        Kind::HistoryLines(_) => format!("filter: {}", item.path),
        Kind::HistorySiblings => format!("siblings: {}.tmp.* and {}/.<16hex>.tmp", item.path, dirname(&item.path)),
        Kind::File => format!("file:    {}", item.path),
        Kind::Dir | Kind::LinkedTranscripts => format!("dir:    {}", item.path),
    };
    format!("{head}\n           {}", item.reason)
}

fn show_plan(subject: &str, items: &[Item], warnings: &[String], mirror: bool) {
    say(&format!("\nPurge plan for {subject}:\n"), mirror);
    for item in items {
        say(&format!("  {}", describe(item)), mirror);
    }
    if !warnings.is_empty() {
        say("", mirror);
        let _ = std::io::stdout().flush();
        for warning in warnings {
            warn(warning);
        }
    }
    say("\nPurging deletes data only on this computer, not anything stored by Anthropic.", mirror);
}

fn plan_all(home: &str) -> (Vec<Item>, Vec<String>, Vec<Failure>) {
    let mut items = Vec::new();
    let mut blocked = Vec::new();
    for (name, reason) in [
        ("projects", ALL_TRANSCRIPTS),
        ("tasks", "all session task lists"),
        ("debug", "all session debug logs"),
        ("file-history", "all session file edit history"),
    ] {
        let path = join(home, name);
        match std::fs::symlink_metadata(&path) {
            Ok(_) => items.push(Item { path, kind: Kind::Dir, reason: reason.into() }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => blocked.push(Failure { message: node_error(&error, "lstat", &path), code: "delete_failed_other".into() }.with_reason(reason)),
        }
    }
    let history = join(home, HISTORY);
    if exists(&history) {
        items.push(Item { path: history.clone(), kind: Kind::File, reason: "prompt history across all projects".into() });
    }
    if has_staging_copies(home) {
        items.push(Item {
            path: history,
            kind: Kind::HistorySiblings,
            reason: "staging copies a crashed history rewrite left beside it".into(),
        });
    }
    for key in project_keys() {
        items.push(Item { path: key, kind: Kind::ConfigKey, reason: CONFIG_ENTRY.into() });
    }
    let mut warnings = Vec::new();
    if exists(&join(home, "shell-snapshots")) {
        warnings.push(SHELL_SNAPSHOTS.to_string());
    }
    let backups = join(home, "backups");
    if exists(&backups) {
        warnings.push(format!(
            "backups/ may still contain project entries in old .claude.json snapshots ({backups}); at most 5 are kept and they rotate out automatically"
        ));
    }
    (items, warnings, blocked)
}

fn plan_project(target: &str, home: &str) -> Step<(Vec<Item>, Vec<String>, Vec<Failure>)> {
    let real = real_path(target);
    let mut spellings = vec![target.to_string()];
    if real != target {
        spellings.push(real);
    }
    let mut roots = Vec::new();
    if std::fs::metadata(target).is_ok() {
        for spelling in &spellings {
            roots.extend(canonical_git_root(spelling));
        }
    }
    let projects = join(home, "projects");
    let (folders, sessions, blocked) = plan_transcripts(&spellings, &projects, home);
    let mut items = Vec::new();
    for session in &sessions {
        let tasks = join(&join(home, "tasks"), &task_list_name(session));
        if !is_link(&dirname(&tasks)) && exists(&tasks) {
            items.push(Item { path: tasks, kind: Kind::Dir, reason: format!("tasks for session {session}") });
        }
        let debug = join(&join(home, "debug"), &format!("{session}.txt"));
        if !is_link(&dirname(&debug)) && exists(&debug) {
            items.push(Item { path: debug, kind: Kind::File, reason: format!("debug log for session {session}") });
        }
        let history = join(&join(home, "file-history"), session);
        if !is_link(&dirname(&history)) && exists(&history) {
            items.push(Item { path: history, kind: Kind::Dir, reason: format!("file edit history for session {session}") });
        }
    }
    items.extend(folders);
    let mut saved_for: Vec<String> = spellings.clone();
    saved_for.extend(roots.iter().cloned());
    let inside = |key: &str| spellings.iter().any(|spelling| key == spelling || key.starts_with(&format!("{spelling}/")));
    saved_for.extend(project_keys().into_iter().filter(|key| key.starts_with('/')).map(|key| resolve(&key)).filter(|key| inside(key)));
    let mut seen_saved = HashSet::new();
    for path in saved_for {
        if !seen_saved.insert(path.clone()) {
            continue;
        }
        let saved = connector_files_dir(&path, &projects);
        if !is_link(&projects) && !is_link(&dirname(&saved)) && exists(&saved) {
            items.push(Item { path: saved, kind: Kind::Dir, reason: "files saved from connectors".into() });
        }
    }
    let entry_key = |key: &str| {
        let normalized = normalize(key);
        let trimmed = normalized.trim_end_matches('/');
        if trimmed.is_empty() { "/".to_string() } else { trimmed.to_string() }
    };
    let owned: HashSet<String> = spellings.iter().chain(&roots).map(|path| entry_key(path.as_str())).collect();
    for key in project_keys() {
        if owned.contains(&entry_key(key.as_str())) {
            items.push(Item { path: key, kind: Kind::ConfigKey, reason: CONFIG_ENTRY.into() });
        }
    }
    let history = join(home, HISTORY);
    let typed = count_history(&history, &spellings)?;
    if typed > 0 {
        items.push(Item {
            path: history,
            kind: Kind::HistoryLines(spellings.clone()),
            reason: format!("{typed} prompt(s) typed in this project"),
        });
    }
    let mut warnings = Vec::new();
    if exists(&join(home, "shell-snapshots")) {
        warnings.push(SHELL_SNAPSHOTS.to_string());
    }
    let backups = join(home, "backups");
    if exists(&backups) {
        warnings.push(format!(
            "backups/ may still contain this project entry in old .claude.json snapshots ({backups}); at most 5 are kept and they rotate out automatically"
        ));
    }
    Ok((items, warnings, blocked))
}

fn project_keys() -> Vec<String> {
    std::fs::read_to_string(config::global_config_path())
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|root| root.get("projects").and_then(Value::as_object).map(|projects| projects.keys().cloned().collect()))
        .unwrap_or_default()
}

fn purge_record(home: &str, target: &str, create: bool) -> std::io::Result<String> {
    use sha2::{Digest, Sha256};

    let mut dir = home.to_string();
    for name in ["state", "deleted-transcripts"] {
        dir = join(&dir, name);
        if create {
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use crate::platform::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(&dir) {
                Ok(()) => continue,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        let metadata = std::fs::symlink_metadata(&dir)?;
        if link_metadata(&metadata) || !metadata.is_dir() {
            return Err(std::io::Error::other("the folder for purge records is a link"));
        }
    }
    let key = Sha256::digest(format!("purge-record:{target}").as_bytes());
    Ok(join(&dir, &format!("{key:x}")))
}

fn save_purge_record(home: &str, target: &str, folders: &[String]) -> std::io::Result<String> {
    let path = purge_record(home, target, true)?;
    if is_link(&path) {
        return Err(crate::platform::errno_error(libc::ELOOP));
    }
    // Never infer session ids from a folder that might now be a link.
    let record = serde_json::json!({"projectPaths": [target], "sessionIds": [], "projectFolders": folders});
    write_replacing(&path, record.to_string().as_bytes(), 0o600)?;
    Ok(dirname(&path))
}

fn recorded_links(home: &str, target: &str) -> Vec<String> {
    use crate::platform::OpenOptionsExt;
    let Ok(path) = purge_record(home, target, false) else { return Vec::new() };
    let Ok(file) = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(crate::platform::O_NOFOLLOW | crate::platform::O_NONBLOCK)
        .open(path)
    else { return Vec::new() };
    if !file.metadata().is_ok_and(|meta| meta.is_file() && !link_metadata(&meta)) {
        return Vec::new();
    }
    let Ok(record) = serde_json::from_reader::<_, Value>(std::io::BufReader::new(file)) else { return Vec::new() };
    if record["projectPaths"][0].as_str() != Some(target) {
        return Vec::new();
    }
    record["projectFolders"].as_array().into_iter().flatten()
        .filter_map(Value::as_str)
        .filter(|name| !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')))
        .map(str::to_owned)
        .collect()
}

fn plan_transcripts(spellings: &[String], projects: &str, home: &str) -> (Vec<Item>, Vec<String>, Vec<Failure>) {
    let refused = |path: &str| Failure::linked_transcripts(path).with_reason("transcripts behind a link");
    let unreadable = |error: std::io::Error| {
        (Vec::new(), Vec::new(), vec![Failure::unreadable_transcripts(projects, &error).with_reason(TRANSCRIPTS)])
    };
    match std::fs::symlink_metadata(projects) {
        Ok(meta) if link_metadata(&meta) => {
            let failure = match link_state(projects) {
                Folder::Linked => Failure::linked_folder_left(projects, false).with_reason(TRANSCRIPTS),
                _ => refused(projects),
            };
            return (Vec::new(), Vec::new(), vec![failure]);
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return (Vec::new(), Vec::new(), Vec::new()),
        Err(error) => return unreadable(error),
    }
    let entries = match std::fs::read_dir(projects) {
        Ok(entries) => entries,
        Err(error) => return unreadable(error),
    };
    let mut candidates = Vec::new();
    for spelling in spellings {
        for folder in project_folders(spelling, projects) {
            if !candidates.contains(&folder) {
                candidates.push(folder);
            }
        }
    }
    let prefixes: Vec<String> = spellings.iter().map(|spelling| format!("{}-", project_folder_name(spelling))).collect();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => return unreadable(error),
        };
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !prefixes.iter().any(|prefix| name.starts_with(prefix.as_str())) {
            continue;
        }
        let folder = join(projects, name);
        if !candidates.contains(&folder)
            && entry.metadata().is_ok_and(|meta| meta.is_dir() && !link_metadata(&meta))
            && ran_inside(&folder, spellings)
        {
            candidates.push(folder);
        }
    }
    let mut folders = Vec::new();
    let mut sessions = Vec::new();
    let mut blocked = Vec::new();
    let owned = candidates.len();
    for name in recorded_links(home, &spellings[0]) {
        let folder = join(projects, &name);
        if !candidates.contains(&folder) {
            candidates.push(folder);
        }
    }
    for (index, path) in candidates.into_iter().enumerate() {
        // Retry records can identify leftover links, never authorize deleting directories.
        let state = if index < owned {
            folder_state(&path)
        } else if is_link(&path) {
            Some(link_state(&path))
        } else {
            continue;
        };
        let kind = match state {
            Some(Folder::Readable(ids)) => {
                for id in ids {
                    if !sessions.contains(&id) {
                        sessions.push(id);
                    }
                }
                Kind::Dir
            }
            Some(Folder::Linked) => Kind::LinkedTranscripts,
            Some(Folder::Refused) => {
                blocked.push(refused(&path));
                continue;
            }
            Some(Folder::Unreadable(error)) => {
                blocked.push(Failure::unreadable_transcripts(&path, &error).with_reason(TRANSCRIPTS));
                continue;
            }
            None => continue,
        };
        folders.push(Item { path, kind, reason: TRANSCRIPTS.into() });
    }
    (folders, sessions, blocked)
}

fn link_state(path: &str) -> Folder {
    // Inspect the link text only. Even a local destination may itself be a link.
    let Ok(target) = std::fs::read_link(path) else { return Folder::Refused };
    let text = target.to_string_lossy();
    if share_path(&text) {
        Folder::Refused
    } else {
        Folder::Linked
    }
}

fn folder_state(path: &str) -> Option<Folder> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if link_metadata(&metadata) => Some(link_state(path)),
        Ok(metadata) if !metadata.is_dir() => None,
        Ok(_) => Some(match session_ids(path) {
            Ok(ids) => Folder::Readable(ids),
            Err(error) => Folder::Unreadable(error),
        }),
        Err(error) if matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => None,
        Err(error) => Some(Folder::Unreadable(error)),
    }
}

fn link_metadata(metadata: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

fn is_link(path: &str) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|metadata| link_metadata(&metadata))
}

fn project_folders(path: &str, projects: &str) -> Vec<String> {
    let computed = project_folder_name(path);
    let override_name = folder_name_override();
    let own = join(projects, override_name.as_deref().unwrap_or(&computed));
    let mut found = vec![own.clone()];
    if override_name.is_some_and(|name| name != computed) {
        found.push(join(projects, &computed));
        return found;
    }
    if computed.len() <= LONG_NAME {
        return found;
    }
    let prefix = format!("{}-", &computed[..LONG_NAME]);
    let sanitized = sanitize_name(path);
    if let Ok(entries) = std::fs::read_dir(projects) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) || !name.starts_with(&prefix) {
                continue;
            }
            let folder = join(projects, &name);
            if folder != own && !is_link(&folder) && transcripts_ran_at(&folder, &sanitized) {
                found.push(folder);
            }
        }
    }
    found
}

pub(crate) fn folder_name_override() -> Option<String> {
    folder_name_from(crate::runtime_env::var("CLAUDE_CONFIG_DIR").ok().as_deref(), crate::runtime_env::var("CLAUDE_CODE_PROJECT_DIR_NAME").ok())
}

fn folder_name_from(config_dir: Option<&str>, name: Option<String>) -> Option<String> {
    static RESERVED: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)^(?:con|prn|aux|nul|com[0-9]|lpt[0-9])$").expect("valid pattern"));
    config_dir.filter(|dir| !dir.is_empty())?;
    let name = name?;
    let plain = !name.is_empty() && name.len() <= 64 && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-');
    (plain && !RESERVED.is_match(&name)).then_some(name)
}

fn sanitize_name(path: &str) -> String {
    path.encode_utf16()
        .map(|unit| if unit < 128 && (unit as u8).is_ascii_alphanumeric() { unit as u8 as char } else { '-' })
        .collect()
}

pub(crate) fn project_folder_name(path: &str) -> String {
    let name = sanitize_name(path);
    if name.len() <= LONG_NAME {
        return name;
    }
    let mut hash = 0i32;
    for unit in path.encode_utf16() {
        hash = hash.wrapping_mul(31).wrapping_add(i32::from(unit));
    }
    let mut number = i64::from(hash).unsigned_abs();
    let mut digits = Vec::new();
    loop {
        let digit = (number % 36) as u8;
        digits.push(if digit < 10 { b'0' + digit } else { b'a' + digit - 10 });
        number /= 36;
        if number == 0 {
            break;
        }
    }
    digits.reverse();
    format!("{}-{}", &name[..LONG_NAME], String::from_utf8(digits).expect("ascii digits"))
}

fn transcripts_ran_at(folder: &str, sanitized: &str) -> bool {
    let Ok(entries) = std::fs::read_dir(folder) else { return false };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !entry.file_type().is_ok_and(|kind| kind.is_file()) || !name.ends_with(".jsonl") {
            continue;
        }
        let Some((head, tail)) = head_and_tail(&join(folder, &name)) else { continue };
        let cwd = last_relocation(&tail).or_else(|| first_string_field(&head, "cwd"));
        if let Some(cwd) = cwd {
            if sanitize_name(&crate::unicode_norm::nfc(&cwd)) == sanitized {
                return true;
            }
        }
    }
    false
}

fn head_and_tail(path: &str) -> Option<(String, String)> {
    use crate::platform::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(crate::platform::O_NOFOLLOW | crate::platform::O_NONBLOCK)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() {
        return None;
    }
    let mut buffer = vec![0u8; WINDOW];
    let read = read_at(&mut file, &mut buffer, 0)?;
    if read == 0 {
        return None;
    }
    let head = String::from_utf8_lossy(&buffer[..read]).into_owned();
    let start = metadata.len().saturating_sub(WINDOW as u64);
    let tail = if start > 0 {
        let read = read_at(&mut file, &mut buffer, start)?;
        String::from_utf8_lossy(&buffer[..read]).into_owned()
    } else {
        head.clone()
    };
    Some((head, tail))
}

fn read_at(file: &std::fs::File, buffer: &mut [u8], offset: u64) -> Option<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        match crate::platform::read_at(file, &mut buffer[filled..], offset + filled as u64) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(_) => return None,
        }
    }
    Some(filled)
}

fn last_relocation(tail: &str) -> Option<String> {
    for line in tail.rsplit('\n') {
        if !line.contains("\"relocatedCwd\":") || !line.contains("\"type\":\"relocated\"") {
            continue;
        }
        if let Ok(Value::Object(record)) = serde_json::from_str::<Value>(line) {
            if record.get("type").and_then(Value::as_str) == Some("relocated") {
                if let Some(cwd) = record.get("relocatedCwd").and_then(Value::as_str) {
                    return Some(cwd.to_string());
                }
            }
        }
    }
    None
}

fn first_string_field(head: &str, field: &str) -> Option<String> {
    let marker = format!("\"{field}\":");
    head.split('\n')
        .filter(|line| line.contains(&marker))
        .find_map(|line| match serde_json::from_str::<Value>(line) {
            Ok(Value::Object(record)) => record.get(field).and_then(Value::as_str).map(str::to_string),
            _ => None,
        })
}

fn ran_inside(folder: &str, spellings: &[String]) -> bool {
    let Ok(entries) = std::fs::read_dir(folder) else { return false };
    let mut names: Vec<String> = entries
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".jsonl"))
        .collect();
    names.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    for name in names {
        if let Some(cwd) = transcript_cwd(&join(folder, &name)) {
            return under_any(&cwd, spellings);
        }
    }
    false
}

fn transcript_cwd(path: &str) -> Option<String> {
    use std::io::BufRead;
    use crate::platform::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(crate::platform::O_NOFOLLOW | crate::platform::O_NONBLOCK)
        .open(path)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut reader = std::io::BufReader::new(file);
    let mut bytes = Vec::new();
    for _ in 0..CWD_LINES {
        match reader.read_until(b'\n', &mut bytes) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => return None,
        }
    }
    let text = String::from_utf8_lossy(&bytes);
    for line in record_lines(&text).into_iter().take(CWD_LINES) {
        if let Ok(Value::Object(record)) = serde_json::from_str::<Value>(&line) {
            if let Some(cwd) = record.get("cwd").and_then(Value::as_str) {
                return Some(cwd.to_string());
            }
        }
    }
    None
}

fn under_any(path: &str, roots: &[String]) -> bool {
    roots.iter().any(|root| path == root || path.starts_with(&format!("{root}/")))
}

fn session_ids(folder: &str) -> std::io::Result<Vec<String>> {
    let mut ids = Vec::new();
    for entry in std::fs::read_dir(folder)? {
        let entry = entry?;
        let name = entry.file_name();
        if let Some(id) = name.to_str().and_then(|name| name.strip_suffix(".jsonl")).filter(|id| is_uuid(id)) {
            if entry.file_type()?.is_file() {
                ids.push(id.to_string());
            }
        }
    }
    Ok(ids)
}

fn is_uuid(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => *byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

fn task_list_name(session: &str) -> String {
    session.chars().map(|ch| if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' { ch } else { '-' }).collect()
}

fn canonical_git_root(path: &str) -> Option<String> {
    let root = git_root(path)?;
    Some(main_worktree(&root))
}

fn git_root(path: &str) -> Option<String> {
    let mut dir = resolve(path);
    loop {
        if has_git_entry(&join(&dir, ".git")) {
            return Some(crate::unicode_norm::nfc(&dir));
        }
        if dir == "/" {
            return None;
        }
        dir = dirname(&dir);
    }
}

fn has_git_entry(path: &str) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            std::fs::metadata(path).is_ok_and(|target| target.is_dir() || target.is_file())
        }
        Ok(metadata) => metadata.is_dir() || metadata.is_file(),
        Err(_) => false,
    }
}

fn main_worktree(root: &str) -> String {
    let resolved = (|| -> Option<String> {
        let pointer = std::fs::read_to_string(join(root, ".git")).ok()?;
        let gitdir = pointer.trim().strip_prefix("gitdir:")?.trim().to_string();
        let worktree_git = resolve_from(root, &gitdir);
        let common = std::fs::read_to_string(join(&worktree_git, "commondir")).ok()?;
        let common = resolve_from(&worktree_git, common.trim());
        if resolve(&dirname(&worktree_git)) != join(&common, "worktrees") {
            return None;
        }
        let back = std::fs::read_to_string(join(&worktree_git, "gitdir")).ok()?;
        let back = resolve_from(&worktree_git, back.trim());
        if real_or_same(&back) != join(&real_or_same(root), ".git") {
            return None;
        }
        if basename(&common) != ".git" {
            if std::fs::symlink_metadata(join(&common, ".git")).is_ok() {
                return None;
            }
            return Some(crate::unicode_norm::nfc(&common));
        }
        Some(crate::unicode_norm::nfc(&dirname(&common)))
    })();
    resolved.unwrap_or_else(|| root.to_string())
}

fn real_or_same(path: &str) -> String {
    crate::platform::canonicalize(path).map(|real| real.to_string_lossy().into_owned()).unwrap_or_else(|_| path.to_string())
}

fn record_lines(text: &str) -> Vec<String> {
    let mut pieces: Vec<&str> = text.split('\n').collect();
    if pieces.last().is_some_and(|last| last.is_empty()) {
        pieces.pop();
    }
    let mut lines = Vec::new();
    for piece in pieces {
        let piece = piece.strip_suffix('\r').unwrap_or(piece);
        for part in piece.split('\r') {
            if !part.contains(['\u{2028}', '\u{2029}']) || serde_json::from_str::<Value>(part).is_ok() {
                lines.push(part.to_string());
            } else {
                lines.extend(part.split(['\u{2028}', '\u{2029}']).map(str::to_string));
            }
        }
    }
    lines
}

fn typed_in(line: &str, spellings: &[String]) -> bool {
    if line.is_empty() {
        return false;
    }
    serde_json::from_str::<Value>(line)
        .ok()
        .and_then(|record| record.get("project").and_then(Value::as_str).map(str::to_string))
        .is_some_and(|project| under_any(&project, spellings))
}

fn read_history(path: &str) -> Step<Option<String>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(String::from_utf8_lossy(&bytes).into_owned())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Stopped(node_error(&error, "open", path))),
    }
}

fn count_history(path: &str, spellings: &[String]) -> Step<usize> {
    let Some(text) = read_history(path)? else { return Ok(0) };
    Ok(record_lines(&text).iter().filter(|line| typed_in(line, spellings)).count())
}

fn filter_history(path: &str, spellings: &[String]) -> Step<Option<Failure>> {
    let lock = match HistoryLock::acquire(path) {
        Ok(lock) => lock,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => {
            return Ok(Some(Failure {
                message: "history.jsonl was not rewritten \u{2014} the history lock could not be acquired".into(),
                code: "history_rewrite_refused".into(),
            }))
        }
    };
    let result = (|| -> Step<()> {
        let Some(text) = read_history(path)? else { return Ok(()) };
        let mut kept = Vec::new();
        let mut dropped = 0;
        for line in record_lines(&text) {
            if typed_in(&line, spellings) {
                dropped += 1;
            } else {
                kept.push(line);
            }
        }
        if dropped == 0 {
            return Ok(());
        }
        let meta = std::fs::metadata(path).map_err(|error| Stopped(node_error(&error, "stat", path)))?;
        let content = if kept.is_empty() { String::new() } else { format!("{}\n", kept.join("\n")) };
        write_replacing(path, content.as_bytes(), crate::platform::mode(&meta) & 0o777)
            .map_err(|error| Stopped(node_error(&error, "open", path)))
    })();
    drop(lock);
    result.map(|()| None)
}

fn write_replacing(path: &str, content: &[u8], mode: u32) -> std::io::Result<()> {
    use crate::platform::OpenOptionsExt;
    let staging = join(&dirname(path), &format!(".{}.tmp", &uuid::Uuid::new_v4().simple().to_string()[..16]));
    let result = (|| {
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(mode).open(&staging)?;
        crate::platform::set_file_mode(&file, mode)?;
        file.write_all(content)?;
        file.sync_all()?;
        std::fs::rename(&staging, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&staging);
    }
    result
}

struct HistoryLock {
    dir: String,
}

impl HistoryLock {
    fn acquire(path: &str) -> std::io::Result<HistoryLock> {
        let real = crate::platform::canonicalize(path)?;
        let dir = format!("{}.lock", real.to_string_lossy());
        let mut waits = [50u64, 100, 200].into_iter();
        loop {
            match std::fs::create_dir(&dir) {
                Ok(()) => return Ok(HistoryLock { dir }),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    let stale = std::fs::metadata(&dir)
                        .and_then(|metadata| metadata.modified())
                        .is_ok_and(|modified| modified.elapsed().is_ok_and(|age| age > LOCK_STALE));
                    if stale && std::fs::remove_dir(&dir).is_ok() {
                        continue;
                    }
                    match waits.next() {
                        Some(wait) => std::thread::sleep(Duration::from_millis(wait)),
                        None => return Err(std::io::Error::new(std::io::ErrorKind::WouldBlock, "Lock file is already being held")),
                    }
                }
                Err(error) => return Err(error),
            }
        }
    }
}

impl Drop for HistoryLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.dir);
    }
}

fn has_staging_copies(home: &str) -> bool {
    std::fs::read_dir(home).is_ok_and(|entries| {
        entries.flatten().any(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            history_tmp(&name) || staging_tmp(&name)
        })
    })
}

fn history_tmp(name: &str) -> bool {
    name.strip_prefix("history.jsonl.tmp.")
        .is_some_and(|rest| rest.len() == 8 && rest.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
}

fn staging_tmp(name: &str) -> bool {
    name.strip_prefix('.')
        .and_then(|rest| rest.strip_suffix(".tmp"))
        .is_some_and(|hex| hex.len() == 16 && hex.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
}

fn remove_staging_copies(home: &str) -> Option<Failure> {
    let remain = |message: String| Some(Failure { message, code: "history_siblings_remain".into() });
    let lock = match HistoryLock::acquire(&join(home, HISTORY)) {
        Ok(lock) => Some(lock),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => {
            return remain("history.jsonl staging copies were not removed \u{2014} the history lock could not be acquired".into())
        }
    };
    let entries = match std::fs::read_dir(home) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => return remain(format!("history.jsonl staging copies could not be listed: {}", node_error(&error, "scandir", home))),
    };
    let cutoff = now_ms().saturating_sub(LIVE_STAGING_MS);
    let mut stuck = Vec::new();
    let mut live = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let crashed_rewrite = history_tmp(&name);
        if !crashed_rewrite && !staging_tmp(&name) {
            continue;
        }
        let path = join(home, &name);
        let outcome = std::fs::symlink_metadata(&path).and_then(|metadata| {
            if !metadata.is_file() {
                return Ok(());
            }
            let modified = metadata.modified()?.duration_since(UNIX_EPOCH).map(|age| age.as_millis()).unwrap_or(0);
            if !crashed_rewrite && modified > cutoff {
                live.push(name.clone());
                return Ok(());
            }
            match std::fs::remove_file(&path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                other => other,
            }
        });
        if outcome.is_err_and(|error| error.kind() != std::io::ErrorKind::NotFound) {
            stuck.push(name);
        }
    }
    drop(lock);
    if !stuck.is_empty() {
        return remain(format!(
            "history.jsonl staging copies were not removed ({}) \u{2014} a complete copy of the kept prompt history remains; delete them by hand",
            stuck.join(", ")
        ));
    }
    if !live.is_empty() {
        return remain(format!(
            "staging files written in the last minute were left in place ({}) \u{2014} a live write elsewhere may own them; if one is a crashed purge's copy of the prompt history, re-run in a minute",
            live.join(", ")
        ));
    }
    None
}

fn delete(item: &Item, home: &str) -> Step<Vec<Failure>> {
    let single = match &item.kind {
        Kind::Dir => {
            let failures = delete_dir(&item.path, &join(home, "projects"));
            return Ok(failures.into_iter().map(|failure| failure.with_reason(&item.reason)).collect());
        }
        Kind::LinkedTranscripts => Some(Failure::linked_folder_left(&item.path, false)),
        Kind::ConfigKey => remove_config_entry(&item.path).then(|| Failure {
            message: format!("Couldn't remove projects[\"{}\"] from .claude.json. Check that your config directory is writable.", item.path),
            code: "config_write_failed".into(),
        }),
        Kind::HistoryLines(spellings) => filter_history(&item.path, spellings)?,
        Kind::File if basename(&item.path) == HISTORY => remove_history(&item.path),
        Kind::File => remove(&item.path, false),
        Kind::HistorySiblings => remove_staging_copies(&dirname(&item.path)),
    };
    Ok(single.into_iter().map(|failure| failure.with_reason(&item.reason)).collect())
}

fn remove_history(path: &str) -> Option<Failure> {
    let lock = match HistoryLock::acquire(path) {
        Ok(lock) => lock,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(_) => {
            return Some(Failure {
                message: "history.jsonl was not removed \u{2014} the history lock could not be acquired".into(),
                code: "history_rewrite_refused".into(),
            })
        }
    };
    let outcome = remove(path, false);
    drop(lock);
    outcome
}

fn delete_dir(path: &str, projects: &str) -> Vec<Failure> {
    let parent = dirname(path);
    let inside_projects = parent == projects;
    let connector = dirname(&parent) == projects && basename(path) == "connector-downloads";
    // The confirmation prompt may have been open while a folder was replaced.
    if inside_projects || connector {
        for ancestor in std::iter::once(projects).chain(connector.then_some(parent.as_str())) {
            match std::fs::symlink_metadata(ancestor) {
                Ok(meta) if link_metadata(&meta) => return vec![Failure::linked_transcripts(ancestor)],
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
                Err(error) => return vec![Failure::unreadable_transcripts(ancestor, &error)],
            }
        }
    }
    if (path == projects || inside_projects) && is_link(path) {
        return vec![Failure::linked_folder_left(path, path == projects)];
    }
    if path == projects {
        return remove_projects(projects);
    }
    if inside_projects {
        if let Err(error) = mark_transcripts(path) {
            return vec![Failure::unreadable_transcripts(path, &error)];
        }
    }
    remove(path, true).into_iter().collect()
}

fn mark_transcripts(folder: &str) -> std::io::Result<()> {
    let paths: Vec<_> = session_ids(folder)?.into_iter().map(|id| Path::new(folder).join(format!("{id}.jsonl"))).collect();
    crate::session::mark_deleted_transcripts(&paths);
    Ok(())
}

fn remove_projects(projects: &str) -> Vec<Failure> {
    let entries = match std::fs::read_dir(projects) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => return vec![Failure::unreadable_transcripts(projects, &error)],
    };
    let mut failures = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                failures.push(Failure::unreadable_transcripts(projects, &error));
                continue;
            }
        };
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            failures.push(Failure::unreadable_transcripts(projects, &std::io::Error::from(std::io::ErrorKind::InvalidData)));
            continue;
        };
        let path = join(projects, name);
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if link_metadata(&metadata) => {
                failures.push(Failure::linked_folder_left(&path, true));
                continue;
            }
            Ok(metadata) if metadata.is_dir() => {
                if let Err(error) = mark_transcripts(&path) {
                    failures.push(Failure::unreadable_transcripts(&path, &error));
                    continue;
                }
            }
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                failures.push(Failure::unreadable_transcripts(&path, &error));
                continue;
            }
            _ => {}
        }
        failures.extend(remove(&path, true));
    }
    if failures.is_empty() {
        // Never recursively sweep new, unchecked entries that arrived during deletion.
        if let Err(error) = std::fs::remove_dir(projects) {
            if error.kind() != std::io::ErrorKind::NotFound {
                failures.push(Failure {
                    message: format!("Could not delete {projects} \u{2014} {}", io_detail(&error, "rmdir", projects)),
                    code: format!("delete_failed_{}", error_code(&error).to_lowercase()),
                });
            }
        }
    }
    failures
}

fn remove(path: &str, recursive: bool) -> Option<Failure> {
    let outcome = match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
        Ok(metadata) if metadata.is_dir() && recursive => match crate::retention::remove_tree(Path::new(path)) {
            Ok(()) => Ok(()),
            Err(crate::retention::RemoveTreeError::Io(error)) => Err(error),
            Err(crate::retention::RemoveTreeError::StillThere(message)) => {
                crate::skills::debug_log_at("ERROR", &format!("purge: could not delete {path}: {message}"));
                return Some(Failure { message: format!("Could not delete {path} \u{2014} {message}"), code: "delete_failed_enotempty".into() });
            }
        },
        Ok(metadata) if metadata.is_dir() => Err(crate::platform::errno_error(libc::EISDIR)),
        Ok(_) => std::fs::remove_file(path),
    };
    match outcome {
        Ok(()) => None,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            crate::skills::debug_log_at("ERROR", &format!("purge: could not delete {path}: {}", node_error(&error, "rm", path)));
            Some(Failure {
                message: format!("Could not delete {path} \u{2014} {}", io_detail(&error, "rm", path)),
                code: format!("delete_failed_{}", error_code(&error).to_lowercase()),
            })
        }
    }
}

fn remove_config_entry(key: &str) -> bool {
    config::transact_global(|root| {
        let present = root.get("projects").and_then(Value::as_object).is_some_and(|projects| projects.contains_key(key));
        if present {
            backup_config();
            if let Some(projects) = root.get_mut("projects").and_then(Value::as_object_mut) {
                projects.remove(key);
            }
        }
        Ok(())
    })
    .is_err()
}

fn backup_config() {
    let source = config::global_config_path();
    let base = source.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_else(|| ".claude.json".into());
    let dir = config::config_dir().join("backups");
    if std::fs::create_dir(&dir).is_err_and(|error| error.kind() != std::io::ErrorKind::AlreadyExists) {
        return;
    }
    let prefix = format!("{base}.backup.");
    let listing = |dir: &Path| -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .map(|entries| entries.flatten().map(|entry| entry.file_name().to_string_lossy().into_owned()).collect())
            .unwrap_or_default();
        names.retain(|name| name.starts_with(&prefix));
        names.sort();
        names.reverse();
        names
    };
    let names = listing(&dir);
    let latest = names.first().and_then(|name| name.rsplit(".backup.").next()).map(|stamp| stamp.parse::<u128>().ok());
    let now = now_ms();
    let due = match latest {
        None => true,
        Some(None) => true,
        Some(Some(stamp)) => now.saturating_sub(stamp) >= BACKUP_INTERVAL_MS,
    };
    if due && std::fs::copy(&source, dir.join(format!("{prefix}{now}"))).is_err() {
        return;
    }
    let names = if due { listing(&dir) } else { names };
    for name in names.iter().skip(BACKUPS_KEPT) {
        let _ = std::fs::remove_file(dir.join(name));
    }
}

fn confirm(question: &str) -> bool {
    let question = format!("{} [y/N] ", sanitize(question));
    if std::io::stdout().is_terminal() {
        print!("{question}");
        let _ = std::io::stdout().flush();
    } else if std::io::stderr().is_terminal() {
        eprint!("{question}");
    }
    let mut answer = Vec::new();
    let mut byte = [0u8; 1];
    let mut stdin = std::io::stdin().lock();
    let mut any = false;
    loop {
        match stdin.read(&mut byte) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                any = true;
                if byte[0] == b'\n' || byte[0] == b'\r' {
                    break;
                }
                answer.push(byte[0]);
            }
        }
    }
    if !any {
        return false;
    }
    let answer = String::from_utf8_lossy(&answer).trim().to_lowercase();
    answer == "y" || answer == "yes"
}

fn pick_project() -> Option<String> {
    let here = resolve(".");
    let mut choices = vec![Choice { label: here.clone(), description: Some("current directory".into()) }];
    let mut seen: HashSet<String> = HashSet::from([here.clone()]);
    let mut values = vec![here];
    for key in project_keys() {
        if Path::new(&key).is_absolute() && seen.insert(key.clone()) {
            choices.push(Choice { label: key.clone(), description: None });
            values.push(key);
        }
    }
    select("Delete data for which project?", &choices, 0).map(|index| values[index].clone())
}

fn connector_files_dir(path: &str, projects: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(crate::unicode_norm::nfc(path).as_bytes());
    let hash: String = digest.iter().take(8).map(|byte| format!("{byte:02x}")).collect();
    join(&join(projects, &format!("{}.{hash}", project_folder_name(path))), "connector-downloads")
}

struct Choice {
    label: String,
    description: Option<String>,
}

impl Choice {
    fn plain(label: &str) -> Choice {
        Choice { label: label.into(), description: None }
    }
}

const VISIBLE_OPTIONS: usize = 10;

fn select(title: &str, choices: &[Choice], initial: usize) -> Option<usize> {
    use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
    use ratatui::backend::CrosstermBackend;
    use ratatui::widgets::Paragraph;
    use ratatui::{Terminal, TerminalOptions, Viewport};

    if choices.is_empty() || !std::io::stdin().is_terminal() || crossterm::terminal::enable_raw_mode().is_err() {
        return None;
    }
    let theme_name = config::global_theme().unwrap_or_else(|| "dark".into());
    let theme = crate::tui::markdown::Theme::for_name(&theme_name);
    let mut focus = initial.min(choices.len() - 1);
    let mut terminal: Option<Terminal<CrosstermBackend<crate::ansi::AnsiStdout>>> = None;
    let mut height = 0u16;
    let mut draw = |focus: usize, terminal: &mut Option<Terminal<CrosstermBackend<crate::ansi::AnsiStdout>>>| {
        let lines = select_lines(title, choices, focus, &theme);
        let rows = crossterm::terminal::size().map(|(_, rows)| rows).unwrap_or(24);
        let wanted = (lines.len() as u16).clamp(1, rows.max(1));
        if terminal.is_none() || wanted > height {
            if let Some(old) = terminal.as_mut() {
                let top = old.get_frame().area().y;
                let _ = old.clear();
                let _ = old.set_cursor_position((0, top));
            }
            let options = TerminalOptions { viewport: Viewport::Inline(wanted) };
            *terminal = Terminal::with_options(CrosstermBackend::new(crate::ansi::AnsiStdout::new()), options).ok();
            height = wanted;
        }
        if let Some(terminal) = terminal.as_mut() {
            let _ = terminal.hide_cursor();
            let _ = terminal.draw(|frame| frame.render_widget(Paragraph::new(lines), frame.area()));
        }
    };
    draw(focus, &mut terminal);
    let chosen = loop {
        let Ok(Event::Key(key)) = event::read() else { continue };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Up => focus = focus.checked_sub(1).unwrap_or(choices.len() - 1),
            KeyCode::Char('p') if ctrl => focus = focus.checked_sub(1).unwrap_or(choices.len() - 1),
            KeyCode::Down => focus = (focus + 1) % choices.len(),
            KeyCode::Char('n') if ctrl => focus = (focus + 1) % choices.len(),
            KeyCode::Enter => break Some(focus),
            KeyCode::Esc => break None,
            KeyCode::Char('c' | 'd') if ctrl => break None,
            KeyCode::Char(digit @ '1'..='9') if !ctrl => {
                let index = digit as usize - '1' as usize;
                if index < choices.len() {
                    focus = index;
                    draw(focus, &mut terminal);
                    break Some(index);
                }
            }
            _ => {}
        }
        draw(focus, &mut terminal);
    };
    if let Some(mut terminal) = terminal {
        let area = terminal.get_frame().area();
        let _ = terminal.set_cursor_position((0, area.y + area.height.saturating_sub(1)));
        let _ = terminal.show_cursor();
    }
    let _ = crossterm::terminal::disable_raw_mode();
    println!();
    chosen
}

fn select_lines(title: &str, choices: &[Choice], focus: usize, theme: &crate::tui::markdown::Theme) -> Vec<ratatui::text::Line<'static>> {
    use ratatui::style::{Modifier, Style};
    use ratatui::text::{Line, Span};
    use bun_width::StringWidth;

    let bold = Style::default().add_modifier(Modifier::BOLD);
    let dim = Style::default().add_modifier(Modifier::DIM);
    let accent = Style::default().fg(theme.suggestion);
    let mut lines = vec![Line::default()];
    for row in title.split('\n') {
        lines.push(Line::from(Span::styled(row.to_string(), bold)));
    }
    lines.push(Line::default());
    let visible = VISIBLE_OPTIONS.min(choices.len());
    let start = focus.saturating_sub(visible - 1).min(choices.len() - visible);
    let digits = choices.len().to_string().len();
    let label_width = choices.iter().map(|choice| choice.label.width()).max().unwrap_or(0);
    let columns = choices.iter().any(|choice| choice.description.is_some());
    for index in start..start + visible {
        let choice = &choices[index];
        let focused = index == focus;
        let pointer = if focused {
            Span::styled("\u{276f}", accent)
        } else if index == start && start > 0 {
            Span::styled("\u{2191}", dim)
        } else if index + 1 == start + visible && start + visible < choices.len() {
            Span::styled("\u{2193}", dim)
        } else {
            Span::raw(" ")
        };
        let text = if focused { accent } else { Style::default() };
        let mut spans = vec![
            pointer,
            Span::raw(" "),
            Span::styled(format!("{:<width$}", format!("{}.", index + 1), width = digits + 2), dim),
            Span::styled(choice.label.clone(), text),
        ];
        if columns {
            if let Some(description) = &choice.description {
                spans.push(Span::raw(" ".repeat(label_width - choice.label.width() + 2)));
                spans.push(Span::styled(description.clone(), if focused { accent } else { dim }));
            }
        }
        lines.push(Line::from(spans));
    }
    lines.push(Line::default());
    lines
}

pub(crate) fn sanitize(text: &str) -> String {
    static ESCAPES: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"[\x1B\x{9B}][\[\]()#;?]*(?:(?:(?:(?:;[-a-zA-Z0-9/#&.:=?%@~_]+)*|[a-zA-Z0-9]+(?:;[-a-zA-Z0-9/#&.:=?%@~_]*)*)?(?:\x07|\x1B\x5C|\x{9C}))|(?:(?:[0-9]{1,4}(?:;[0-9]{0,4})*)?[0-9A-PR-TZcf-nq-uy=><~]))")
            .expect("escape pattern")
    });
    static INVISIBLE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"[\p{Cc}\p{Cf}\x{2028}\x{2029}]").expect("invisible pattern"));
    let stripped = ESCAPES.replace_all(text, "");
    INVISIBLE
        .replace_all(&stripped, |caps: &regex::Captures| {
            let found = &caps[0];
            if found == "\t" || found == "\n" { found.to_string() } else { String::new() }
        })
        .into_owned()
}

fn warn(text: &str) {
    let text = sanitize(text);
    let colour = crate::daemon_client::claude_color_level(std::io::stdout().is_terminal()) > 0;
    if colour && !text.is_empty() {
        eprintln!("\x1b[33m{}\x1b[39m", text.replace('\n', "\x1b[39m\n\x1b[33m"));
    } else {
        eprintln!("{text}");
    }
}

fn config_home() -> String {
    crate::unicode_norm::nfc(&config::config_dir().to_string_lossy())
}

fn exists(path: &str) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

fn now_ms() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|now| now.as_millis()).unwrap_or(0)
}

fn real_path(path: &str) -> String {
    crate::unicode_norm::nfc(&crate::platform::canonicalize(path).map(|real| real.to_string_lossy().into_owned()).unwrap_or_else(|_| path.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_deleted_summary_names_each_kind_once() {
        let item = |reason: &str| Item { path: String::new(), kind: Kind::File, reason: reason.to_string() };
        let mut labels = Vec::new();
        for reason in ["debug log for session a", "tasks for session a", "debug log for session b", TRANSCRIPTS, "file edit history for session b", CONFIG_ENTRY, TRANSCRIPTS] {
            note_deleted(&mut labels, &item(reason));
        }
        assert_eq!(labels, ["session debug logs", "session task lists", TRANSCRIPTS, "session file edit history", CONFIG_ENTRY]);
        assert_eq!(deleted_label("all session debug logs"), "all session debug logs");
    }

    #[test]
    fn a_project_folder_name_from_the_host_must_be_plain_and_portable() {
        let name = |dir: Option<&str>, name: &str| folder_name_from(dir, Some(name.to_string()));
        assert_eq!(name(Some("/tmp/cfg"), "host-session_1").as_deref(), Some("host-session_1"));
        assert_eq!(name(None, "host-session_1"), None);
        assert_eq!(name(Some(""), "host-session_1"), None);
        assert_eq!(name(Some("/tmp/cfg"), "a/b"), None);
        assert_eq!(name(Some("/tmp/cfg"), &"x".repeat(65)), None);
        assert_eq!(name(Some("/tmp/cfg"), "COM1"), None);
        assert_eq!(name(Some("/tmp/cfg"), ""), None);
    }

    fn scratch() -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("purge-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).expect("scratch dir");
        root
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_folder_in_projects_is_left_with_what_it_points_to_and_reported() {
        let root = scratch();
        let projects = root.join("projects");
        let behind = root.join("elsewhere");
        std::fs::create_dir_all(projects.join("-work-app")).unwrap();
        std::fs::write(projects.join("-work-app").join("a.jsonl"), "{}\n").unwrap();
        std::fs::create_dir_all(&behind).unwrap();
        std::fs::write(behind.join("b.jsonl"), "{}\n").unwrap();
        std::os::unix::fs::symlink(&behind, projects.join("-work-linked")).unwrap();
        let projects_text = projects.to_string_lossy().into_owned();
        let link = join(&projects_text, "-work-linked");
        let item = Item { path: projects_text, kind: Kind::Dir, reason: ALL_TRANSCRIPTS.into() };
        let failures = delete(&item, root.to_str().unwrap()).ok().unwrap();
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].code, "linked_folder_remains");
        assert_eq!(
            failure_text(&failures),
            format!("Couldn't delete 1 item:\n  all project transcripts (.jsonl), memory/ and files saved from connectors\n    {link} is a link, so it was left. Delete what Claude Code saved behind it, then remove the link if this message stays.")
        );
        assert!(!projects.join("-work-app").exists());
        assert!(is_link(&link));
        assert!(behind.join("b.jsonl").exists());
        assert_eq!(finish(failures, "unused", false), 1);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_projects_folder_without_links_is_removed_whole() {
        let root = scratch();
        let projects = root.join("projects");
        std::fs::create_dir_all(projects.join("-work-app").join("memory")).unwrap();
        std::fs::write(projects.join("stray.txt"), "x").unwrap();
        let failures = remove_projects(&projects.to_string_lossy());
        assert!(failures.is_empty());
        assert!(!projects.exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn transcript_folders_are_told_apart_as_readable_unreadable_linked_or_absent() {
        use std::os::unix::fs::PermissionsExt;
        let root = scratch();
        let readable = root.join("readable");
        let locked = root.join("locked");
        std::fs::create_dir_all(&readable).unwrap();
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(root.join("file"), "x").unwrap();
        std::os::unix::fs::symlink(&readable, root.join("linked")).unwrap();
        std::os::unix::fs::symlink(root.join("gone"), root.join("dangling")).unwrap();
        let at = |name: &str| folder_state(&root.join(name).to_string_lossy());
        assert!(matches!(at("readable"), Some(Folder::Readable(ids)) if ids.is_empty()));
        assert!(matches!(at("linked"), Some(Folder::Linked)));
        assert!(matches!(at("dangling"), Some(Folder::Linked)));
        assert!(at("missing").is_none());
        assert!(at("file").is_none());
        assert!(at("file/below").is_none());
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read_dir(&locked).is_err() {
            assert!(matches!(at("locked"), Some(Folder::Unreadable(error)) if error.kind() == std::io::ErrorKind::PermissionDenied));
        }
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn denied_transcripts_block_both_dry_run_and_deletion_but_missing_folders_do_not() {
        use std::os::unix::fs::PermissionsExt;
        let root = scratch();
        let home = root.to_str().unwrap();
        let projects = join(home, "projects");
        let target = ["/work/app".to_string()];
        let folder = join(&projects, "-work-app");
        let plan = || plan_transcripts(&target, &projects, home);
        let (items, sessions, blocked) = plan();
        assert!(items.is_empty() && sessions.is_empty() && blocked.is_empty());
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o000)).unwrap();
        let denied = std::fs::read_dir(&folder).is_err();
        let (items, sessions, blocked) = plan();
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700)).unwrap();
        let blocked = if denied {
            assert!(items.is_empty() && sessions.is_empty());
            blocked
        } else {
            // Privileged test runners can still open a mode-000 directory.
            assert_eq!(items.len(), 1);
            assert!(blocked.is_empty());
            vec![Failure::unreadable_transcripts(&folder, &crate::platform::errno_error(libc::EACCES)).with_reason(TRANSCRIPTS)]
        };
        assert_eq!(failure_text(&blocked), format!(
            "Couldn't delete 1 item:\n  project transcripts (.jsonl) and memory/\n    Couldn't read the transcripts in {folder}: permission denied, or another program has the file open (EACCES). They stay, with their sessions' edit history, task lists and debug logs. Fix the cause and run the command again."
        ));
        assert_eq!(dry_run(0, &blocked), 1);
        assert_eq!(finish(blocked, "unused", false), 1);
        assert!(Path::new(&folder).is_dir());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn undeletable_project_folder_is_recorded_for_the_next_purge() {
        use std::os::unix::fs::PermissionsExt;
        let root = scratch();
        let home = root.to_str().unwrap();
        let folder = root.join("projects/-work-app");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("kept"), "data").unwrap();
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o500)).unwrap();
        if std::fs::remove_file(folder.join("kept")).is_err() {
            let items = [Item { path: folder.display().to_string(), kind: Kind::Dir, reason: TRANSCRIPTS.into() }];
            assert_eq!(purge_items("/work/app", home, &items, Vec::new(), false, false).ok(), Some(1));
            assert_eq!(recorded_links(home, "/work/app"), ["-work-app"]);
            assert_eq!(std::fs::read(folder.join("kept")).unwrap(), b"data");
        }
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }
    #[cfg(unix)]
    #[test]
    fn local_link_is_planned_without_sessions_and_recorded_only_after_confirmation() {
        let root = scratch();
        let home = root.to_str().unwrap();
        let projects = join(home, "projects");
        let target = ["/work/app".to_string()];
        let folder = join(&projects, "-work-app");
        let behind = root.join("behind");
        std::fs::create_dir(&projects).unwrap();
        std::fs::create_dir(&behind).unwrap();
        let transcript = behind.join("11111111-1111-4111-8111-111111111111.jsonl");
        std::fs::write(&transcript, "{}\n").unwrap();
        std::os::unix::fs::symlink(&behind, &folder).unwrap();
        let (items, sessions, blocked) = plan_transcripts(&target, &projects, home);
        assert!(sessions.is_empty() && blocked.is_empty());
        assert_eq!(items.len(), 1);
        assert_eq!(describe(&items[0]), format!("dir:    {folder}\n           project transcripts (.jsonl) and memory/"));
        assert_eq!(dry_run(items.len(), &blocked), 0);
        assert!(!root.join("state").exists());
        let failures = delete(&items[0], home).ok().unwrap();
        assert_eq!(failure_text(&failures), format!(
            "Couldn't delete 1 item:\n  project transcripts (.jsonl) and memory/\n    {folder} is a link, so it was left. Another project may use the folder behind it. Delete only what this project saved there, then remove the link if this message stays."
        ));
        assert_eq!(purge_items(&target[0], home, &items, blocked, false, false).ok(), Some(1));
        assert_eq!(recorded_links(home, &target[0]), ["-work-app"]);
        assert!(is_link(&folder));
        assert_eq!(std::fs::read_to_string(transcript).unwrap(), "{}\n");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn linked_projects_and_record_directories_are_not_traversed() {
        let root = scratch();
        let home = root.to_str().unwrap();
        let projects = join(home, "projects");
        let behind = root.join("behind");
        std::fs::create_dir_all(behind.join("-work-app")).unwrap();
        std::os::unix::fs::symlink(&behind, &projects).unwrap();
        std::os::unix::fs::symlink(&behind, root.join("state")).unwrap();
        let target = ["/work/app".to_string()];
        let (items, sessions, blocked) = plan_transcripts(&target, &projects, home);
        assert!(items.is_empty() && sessions.is_empty());
        assert_eq!(blocked[0].code, "linked_folder_remains");
        assert!(failure_text(&blocked).contains(&projects));
        assert_eq!(finish(blocked, "", false), 1);
        assert!(save_purge_record(home, &target[0], &["-work-app".into()]).is_err());
        assert!(!behind.join("deleted-transcripts").exists());
        assert!(behind.join("-work-app").is_dir());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn windows_purge_distinguishes_drive_paths_from_shares() {
        for path in [r"\\server\share", "//server/share", r"\/server/share", r"\\?\UNC\host\share", r"\??\UNC\host\share"] {
            assert!(share_path(path), "{path}");
        }
        for path in [r"C:\Users\me", r"\\?\C:\config", "../here"] {
            assert!(!share_path(path), "{path}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn windows_purge_stops_at_a_config_link_to_a_share_before_planning() {
        let root = scratch();
        let home = root.join(".claude");
        let alias = root.join("alias");
        std::os::unix::fs::symlink("alias", &home).unwrap();
        std::os::unix::fs::symlink(r"\\server\share", &alias).unwrap();
        assert!(!local_config_home(&home, |_| false));
        let failure = unsafe_home_failure(home.to_str().unwrap(), Some("/work/app"), false);
        assert!(failure.message.contains("projects/-work-app"));
        assert_eq!(finish(vec![failure], "", false), 1);
        assert!(alias.is_symlink() && home.is_symlink());
        std::fs::remove_file(&alias).unwrap();
        std::fs::create_dir(&alias).unwrap();
        assert!(local_config_home(&home, |_| false));
        assert!(!local_config_home(&home, |path| path.file_name() == alias.file_name()));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn replaced_connector_parent_is_not_followed_during_purge() {
        let root = scratch();
        let home = root.to_str().unwrap();
        let projects = join(home, "projects");
        let saved = connector_files_dir("/work/app", &projects);
        std::fs::create_dir_all(&saved).unwrap();
        let parent = dirname(&saved);
        let behind = root.join("behind");
        std::fs::rename(&parent, &behind).unwrap();
        std::os::unix::fs::symlink(&behind, &parent).unwrap();
        let failures = delete_dir(&saved, &projects);
        assert!(failure_text(&failures).contains(&parent));
        assert_eq!(finish(failures, "", false), 1);
        assert!(behind.join("connector-downloads").is_dir());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_unlistable_projects_root_cannot_report_a_successful_purge() {
        let root = scratch();
        let home = root.to_str().unwrap();
        let projects = join(home, "projects");
        std::fs::write(&projects, "not a directory").unwrap();
        let (items, sessions, blocked) = plan_transcripts(&["/work/app".into()], &projects, home);
        assert!(items.is_empty() && sessions.is_empty());
        assert!(failure_text(&blocked).contains(&projects));
        assert_eq!(finish(blocked, "", false), 1);
        assert!(Path::new(&projects).is_file());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn network_links_are_refused_and_retry_records_cannot_authorize_directory_deletion() {
        let root = scratch();
        let home = root.to_str().unwrap();
        let projects = join(home, "projects");
        let target = ["/work/share".to_string()];
        std::fs::create_dir_all(join(&projects, "other")).unwrap();
        let folder = join(&projects, "-work-share");
        std::os::unix::fs::symlink(r"\\server\share", &folder).unwrap();
        save_purge_record(home, &target[0], &["other".into(), "../outside".into()]).unwrap();
        let (items, sessions, blocked) = plan_transcripts(&target, &projects, home);
        assert!(items.is_empty() && sessions.is_empty());
        assert_eq!(failure_text(&blocked), format!(
            "Couldn't delete 1 item:\n  transcripts behind a link\n    {folder} is a link that purge can't safely follow, such as one to a network share. Check where it leads for this project's transcripts."
        ));
        assert_eq!(dry_run(0, &blocked), 1);
        assert!(is_link(&folder));
        std::fs::remove_dir_all(root).unwrap();
    }
}
