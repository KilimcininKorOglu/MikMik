use super::{PermissionsSettings, Value};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LocalFileState {
    TrackedInIndex,
    Tracked,
    Indeterminate,
    Untracked,
}

pub(crate) fn local_file_state(folder: &Path) -> LocalFileState {
    use LocalFileState::*;
    let same_file = |a: &Path, b: &Path| matches!((crate::platform::canonicalize(a), crate::platform::canonicalize(b)), (Ok(a), Ok(b)) if a == b);
    // The home folder's and the config folder's own `.claude` are the
    // person's, whatever a repository there says.
    if crate::platform::home_dir().is_some_and(|home| same_file(folder, &home)) {
        return Untracked;
    }
    if super::normalize_lexically(&super::config_dir()) == super::normalize_lexically(&folder.join(".claude")) {
        return Untracked;
    }
    for entry in [folder.join(".claude"), folder.join(".claude").join("settings.local.json")] {
        match std::fs::symlink_metadata(&entry) {
            Ok(meta) if meta.file_type().is_symlink() => return Tracked,
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Tracked,
        }
    }
    match std::fs::symlink_metadata(folder.join(".claude").join(".git")) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        _ => return Tracked,
    }
    let text = folder.to_string_lossy();
    if text.starts_with("//") || text.starts_with("\\\\") {
        return Tracked;
    }
    if crate::startup_guards::git_is_stand_in() {
        return UNPINNED;
    }
    let mut command = super::git_read_command(folder);
    command
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .env("GIT_LITERAL_PATHSPECS", "")
        .env("GIT_TRACE2", "0")
        .env("GIT_TRACE2_PERF", "0")
        .env("GIT_TRACE2_EVENT", "0")
        .args(["ls-files", "-z", "--error-unmatch", "--"])
        .args(LOCAL_SETTINGS_PATHSPECS);
    ls_files_answer(crate::plugin_market::git_env::run_with_timeout(&mut command, Some(LS_FILES_WITHIN)))
}

const LS_FILES_WITHIN: std::time::Duration = std::time::Duration::from_millis(2000);

const UNPINNED: LocalFileState = LocalFileState::Untracked;

/// 2.1.346's pathspecs for the local settings file (its git argv, paired with
/// `scripts/probe_startup_git.py`): the name itself, then globs that also
/// list names a case-insensitive or Windows file system takes for it (`ſ` for
/// `s`, `ı` for `i`, trailing dots and spaces, a `:stream` suffix) and 8.3
/// short names of either part.
const LOCAL_SETTINGS_PATHSPECS: [&str; 5] = [
    ":(icase).claude/settings.local.json",
    ":(icase,glob)*.*c*l*a*u*d*e*/*e*t*t*n*g*.*l*o*c*a*l*.*j*o*n*",
    ":(icase,glob)*.*c*l*a*u*d*e*/*e*~[0-9]*",
    ":(icase,glob)cl*~[0-9]*/*e*t*t*n*g*.*l*o*c*a*l*.*j*o*n*",
    ":(icase,glob)cl*~[0-9]*/*e*~[0-9]*",
];

/// Whether an entry `ls-files` listed is the local settings file, as
/// 2.1.346 judges the listing (measured with paired runs: tracked
/// `.claude/xsettings.local.json`, `.claude/settings.local.json.bak` and
/// `.claude/settİngs.local.json` do not count; `.claude/ſettings.local.json`,
/// `.claude./settings.local.json `, `.claude/settings.local.json:x`,
/// `.claude/se~1` and `cl~12/settings.local.json` do).
fn names_local_settings(entry: &str) -> bool {
    let Some((folder, file)) = entry.split_once('/') else { return false };
    let named = |part: &str, name: &str| part.split(':').next().unwrap_or(part).trim_end_matches(['.', ' ']).to_uppercase() == name;
    // `~` and a digit after the glob's letters, letters compared as git's
    // `icase` compares them (ASCII only).
    let short = |part: &str, lead: &str| {
        let lower = part.to_ascii_lowercase();
        let rest = if lead == "cl" { lower.strip_prefix("cl") } else { lower.find('e').map(|at| &lower[at + 1..]) };
        rest.is_some_and(|rest| rest.as_bytes().windows(2).any(|pair| pair[0] == b'~' && pair[1].is_ascii_digit()))
    };
    !file.contains('/') && (named(folder, ".CLAUDE") || short(folder, "cl")) && (named(file, "SETTINGS.LOCAL.JSON") || short(file, "e"))
}

fn ls_files_answer(run: std::io::Result<crate::plugin_market::git_env::Run>) -> LocalFileState {
    use LocalFileState::*;
    let run = match run {
        Ok(run) => run,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return UNPINNED,
        Err(_) => return Tracked,
    };
    if run.timed_out {
        return Tracked;
    }
    let stderr = String::from_utf8_lossy(&run.output.stderr);
    let listed = || run.output.stdout.split(|byte| *byte == 0).any(|entry| !entry.is_empty() && names_local_settings(&String::from_utf8_lossy(entry)));
    match run.output.status.code() {
        None => Tracked,
        Some(128) if stderr.starts_with("fatal: not a git repository (or any") => Indeterminate,
        Some(128) => Tracked,
        Some(0) => TrackedInIndex,
        // `--error-unmatch` fails while any of the pathspecs lists nothing.
        Some(1) if listed() => TrackedInIndex,
        Some(1) if stderr.lines().any(|line| line.starts_with("error: pathspec ")) => Untracked,
        Some(1) => UNPINNED,
        Some(_) => Tracked,
    }
}

/// The launch's look at whether git tracks the local settings file: 2.1.346
/// runs it once in every session that starts inside a repository, trusted or
/// not, and records `localSettingsSeenGitTracked` on the project when the
/// index holds the file (2.1.337 `AAo`/`__n`/`W` @328669521 [337-flow];
/// paired with `scripts/probe_startup_git.py`). The answer is kept for the
/// settings gate while the files it read stay as they were.
pub(crate) fn note_local_settings_tracked(cwd: &Path) {
    if super::git_root(cwd).is_none() {
        return;
    }
    if session_local_settings_state(cwd) == LocalFileState::TrackedInIndex {
        let key = super::project_config_key(cwd);
        let seen = super::global_root_shared().pointer(&format!("/projects/{}/localSettingsSeenGitTracked", super::json_pointer_escape(&key))).and_then(Value::as_bool) == Some(true);
        if !seen {
            super::update_global(|object| {
                super::project_entry(object, &key).insert("localSettingsSeenGitTracked".into(), Value::Bool(true));
            });
        }
    }
}

type Marks = Vec<Option<(u64, std::time::SystemTime)>>;

/// What the session's answer was read from: each folder's local settings
/// file and its repository's index.
fn marks(cwd: &Path) -> Marks {
    let first = project_root(cwd).map_or_else(|| cwd.to_path_buf(), Path::to_path_buf);
    let mut files = vec![first.join(".claude").join("settings.local.json"), super::local_settings_root(cwd).join(".claude").join("settings.local.json")];
    files.extend(super::git_state::git_dir(&first).map(|dir| dir.join("index")));
    files.iter().map(|file| std::fs::metadata(file).ok().map(|meta| (meta.len(), meta.modified().unwrap_or(std::time::UNIX_EPOCH)))).collect()
}

static SESSION_ANSWER: std::sync::Mutex<Option<(PathBuf, Marks, LocalFileState)>> = std::sync::Mutex::new(None);

fn session_local_settings_state(cwd: &Path) -> LocalFileState {
    let marks = marks(cwd);
    let mut kept = SESSION_ANSWER.lock().unwrap_or_else(|error| error.into_inner());
    if let Some((_, _, state)) = kept.as_ref().filter(|(at, seen, _)| at == cwd && *seen == marks) {
        return *state;
    }
    let state = local_settings_state(cwd);
    *kept = Some((cwd.to_path_buf(), marks, state));
    state
}

static LAUNCHED_IN: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

pub(crate) fn record_launch_folder(cwd: &Path, settings: Option<&str>) {
    if crate::spare::settings_flag_blocks_file_reads(settings) {
        let _ = LAUNCHED_IN.set(cwd.to_path_buf());
    }
}

pub(crate) fn launch_folder() -> Option<&'static Path> {
    if super::project_config_root().is_some() {
        return None;
    }
    LAUNCHED_IN.get().map(PathBuf::as_path)
}

pub(crate) fn project_root(cwd: &Path) -> Option<&'static Path> {
    super::project_config_root().or_else(|| moved_from(launch_folder(), cwd))
}

fn moved_from(launched: Option<&'static Path>, cwd: &Path) -> Option<&'static Path> {
    launched.filter(|launched| super::normalize_lexically(launched) != super::normalize_lexically(cwd))
}

pub(crate) fn local_settings_state(cwd: &Path) -> LocalFileState {
    let first = project_root(cwd).map_or_else(|| cwd.to_path_buf(), Path::to_path_buf);
    let store = super::local_settings_root(cwd);
    let mut folders = vec![first.clone()];
    if super::normalize_lexically(&store) != super::normalize_lexically(&first) {
        folders.push(store);
    }
    let (mut tracked, mut indeterminate) = (false, false);
    for folder in folders {
        match local_file_state(&folder) {
            LocalFileState::TrackedInIndex => return LocalFileState::TrackedInIndex,
            LocalFileState::Tracked => tracked = true,
            LocalFileState::Indeterminate => indeterminate = true,
            LocalFileState::Untracked => {}
        }
    }
    if tracked {
        LocalFileState::Tracked
    } else if indeterminate {
        LocalFileState::Indeterminate
    } else {
        LocalFileState::Untracked
    }
}

fn home_case(cwd: &Path) -> bool {
    let canonical = |path: &Path| crate::platform::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let home_or_config = crate::platform::home_dir().is_some_and(|home| canonical(cwd) == canonical(&home))
        || super::normalize_lexically(&super::config_dir()) == super::normalize_lexically(&cwd.join(".claude"));
    home_or_config
        && project_root(cwd).is_none()
        && canonical(Path::new(&super::project_config_key(cwd))) == canonical(cwd)
}

pub(crate) struct Gate {
    trusted: bool,
    strict: bool,
    project: bool,
    local: Option<bool>,
    cwd: PathBuf,
    dropped: Vec<(&'static str, usize, Vec<&'static str>)>,
}

impl Gate {
    pub(crate) fn new(cwd: &Path, trusted: bool, strict: bool, project_is_user_file: bool) -> Self {
        Gate { trusted, strict, project: !strict && !project_is_user_file, local: None, cwd: cwd.to_path_buf(), dropped: Vec::new() }
    }

    fn local(&mut self) -> bool {
        if self.strict {
            return false;
        }
        if let Some(gated) = self.local {
            return gated;
        }
        let gated = if self.trusted {
            matches!(session_local_settings_state(&self.cwd), LocalFileState::Tracked | LocalFileState::TrackedInIndex)
        } else {
            !home_case(&self.cwd)
        };
        self.local = Some(gated);
        gated
    }

    fn note(&mut self, key: &'static str, count: usize, file: &'static str) {
        match self.dropped.iter_mut().find(|(name, _, _)| *name == key) {
            Some((_, total, files)) => {
                *total += count;
                if !files.contains(&file) {
                    files.push(file);
                }
            }
            None => self.dropped.push((key, count, vec![file])),
        }
    }

    pub(crate) fn apply(&mut self, local: bool, permissions: &mut PermissionsSettings, value: &mut Value) {
        if permissions.allow.is_empty() && permissions.additional_directories.is_empty() {
            return;
        }
        let gated = if local { self.local() } else { self.project };
        if !gated {
            return;
        }
        let file = if local { ".claude/settings.local.json" } else { ".claude/settings.json" };
        let object = value.get_mut("permissions").and_then(Value::as_object_mut);
        let (allow, dirs) = (permissions.allow.len(), permissions.additional_directories.len());
        permissions.allow.clear();
        permissions.additional_directories.clear();
        if let Some(object) = object {
            object.remove("allow");
            object.remove("additionalDirectories");
        }
        if allow > 0 {
            self.note("permissions.allow", allow, file);
        }
        if dirs > 0 {
            self.note("permissions.additionalDirectories", dirs, file);
        }
    }

    pub(crate) fn report(self, interactive: bool, dialog_due: bool) {
        static SHOWN: std::sync::Mutex<Vec<&'static str>> = std::sync::Mutex::new(Vec::new());
        for (key, count, files) in self.dropped {
            {
                let mut shown = SHOWN.lock().unwrap_or_else(|error| error.into_inner());
                if shown.contains(&key) {
                    continue;
                }
                shown.push(key);
            }
            let plural = count != 1;
            crate::skills::debug_log_line(&format!("Dropped {count} project-scoped {key} entr{} \u{2014} workspace not yet trusted", if plural { "ies" } else { "y" }));
            if interactive && (!self.trusted || dialog_due) {
                continue;
            }
            eprintln!("{}", notice(key, count, &files, &self.cwd));
        }
    }
}

pub(crate) fn notice(key: &str, count: usize, files: &[&str], cwd: &Path) -> String {
    let plural = count != 1;
    let from = if files.is_empty() { ".claude/ settings".to_string() } else { files.join(" and ") };
    let head = format!("Ignoring {count} {key} {} from {from}: ", if plural { "entries" } else { "entry" });
    if crate::argv_fast::ignoring_persisted_trust() {
        return format!("{head}{}. Put {} in user or managed settings instead.", crate::skills::IGNORED_TRUST, if plural { "them" } else { "it" });
    }
    let launched = moved_from(launch_folder(), cwd);
    let moved = launched.map_or_else(Vec::new, |launched| untrusted_keys(&[cwd, launched]));
    worded(&head, &moved, cwd)
}

fn untrusted_keys(folders: &[&Path]) -> Vec<String> {
    let mut keys: Vec<(String, &Path)> = Vec::new();
    for folder in folders {
        let key = super::trust_key(&crate::platform::canonicalize(folder).unwrap_or_else(|_| folder.to_path_buf()));
        if !keys.iter().any(|(seen, _)| *seen == key) {
            keys.push((key, folder));
        }
    }
    keys.into_iter()
        .filter(|(_, folder)| !super::explicitly_trusted(folder))
        .map(|(key, _)| escape_invisible(&serde_json::to_string(&key).unwrap_or_default()))
        .collect()
}

fn worded(head: &str, moved: &[String], cwd: &Path) -> String {
    let config = super::global_config_path();
    if !moved.is_empty() {
        let settings: Vec<String> = moved.iter().map(|key| format!("projects[{key}].hasTrustDialogAccepted")).collect();
        return format!(
            "{head}this session has moved and still reads its project settings from the folder that it was launched in, so both folders must be trusted. Run Claude Code interactively in {} once and accept the trust dialog, or set {} to true in {}.",
            moved.join(" and "),
            settings.join(" and "),
            config.display()
        );
    }
    let key = escape_invisible(&serde_json::to_string(&super::trust_key(cwd)).unwrap_or_default());
    format!(
        "{head}this workspace has not been trusted. Run Claude Code interactively here once and accept the trust dialog, or set projects[{key}].hasTrustDialogAccepted: true in {}.",
        config.display()
    )
}

fn escape_invisible(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        let code = ch as u32;
        let format = matches!(code, 0xAD | 0x600..=0x605 | 0x61C | 0x6DD | 0x70F | 0x890 | 0x891 | 0x8E2 | 0x180E | 0x200B..=0x200F | 0x202A..=0x202E | 0x2060..=0x2064 | 0x2066..=0x206F | 0xFEFF | 0xFFF9..=0xFFFB | 0x110BD | 0x110CD | 0x13430..=0x1343F | 0x1BCA0..=0x1BCA3 | 0x1D173..=0x1D17A | 0xE0001 | 0xE0020..=0xE007F);
        if (0x7F..=0x9F).contains(&code) || code == 0x2028 || code == 0x2029 || format {
            let mut units = [0u16; 2];
            for unit in ch.encode_utf16(&mut units) {
                out.push_str(&format!("\\u{:04x}", unit));
            }
        } else {
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn permissions(value: &Value) -> PermissionsSettings {
        serde_json::from_value(value["permissions"].clone()).unwrap()
    }

    struct Scratch(PathBuf);

    impl Scratch {
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn scratch() -> Scratch {
        let dir = std::env::temp_dir().join(format!("local-grants-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    #[test]
    fn a_folder_without_its_own_yes_holds_project_grants_back_but_keeps_denials() {
        let dir = scratch();
        let mut value = json!({"permissions": {"allow": ["Bash(npm test)", "Read"], "deny": ["Bash(rm *)"], "ask": ["WebFetch"], "additionalDirectories": ["../shared"]}});
        let mut typed = permissions(&value);
        let mut gate = Gate::new(dir.path(), true, false, false);
        gate.apply(false, &mut typed, &mut value);
        assert!(typed.allow.is_empty() && typed.additional_directories.is_empty());
        assert_eq!(typed.deny, ["Bash(rm *)"]);
        assert_eq!(typed.ask, ["WebFetch"]);
        assert_eq!(value, json!({"permissions": {"deny": ["Bash(rm *)"], "ask": ["WebFetch"]}}));
        assert_eq!(gate.dropped, vec![("permissions.allow", 2, vec![".claude/settings.json"]), ("permissions.additionalDirectories", 1, vec![".claude/settings.json"])]);

        let mut value = json!({"permissions": {"allow": ["Read"], "additionalDirectories": ["../shared"]}});
        let mut typed = permissions(&value);
        let mut strict = Gate::new(dir.path(), true, true, false);
        strict.apply(false, &mut typed, &mut value);
        strict.apply(true, &mut typed, &mut value);
        assert_eq!(typed.allow, ["Read"]);
        assert_eq!(typed.additional_directories, ["../shared"]);
        assert!(strict.dropped.is_empty());

        let mut own = Gate::new(dir.path(), true, false, true);
        own.apply(false, &mut typed, &mut value);
        assert_eq!(typed.allow, ["Read"]);
    }

    #[test]
    fn local_grants_wait_for_trust_and_are_held_back_when_git_tracks_the_file() {
        let dir = scratch();
        let cwd = crate::platform::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(cwd.join(".claude")).unwrap();
        std::fs::write(cwd.join(".claude").join("settings.local.json"), "{}").unwrap();
        let local = || json!({"permissions": {"allow": ["Bash(make)"], "deny": ["Read(.env)"], "additionalDirectories": ["/opt/data"]}});

        let mut value = local();
        let mut typed = permissions(&value);
        let mut untrusted = Gate::new(&cwd, false, false, false);
        untrusted.apply(true, &mut typed, &mut value);
        assert!(typed.allow.is_empty() && typed.additional_directories.is_empty());
        assert_eq!(typed.deny, ["Read(.env)"]);
        assert_eq!(untrusted.dropped[0], ("permissions.allow", 1, vec![".claude/settings.local.json"]));

        let mut value = local();
        let mut typed = permissions(&value);
        let mut trusted = Gate::new(&cwd, true, false, false);
        trusted.apply(true, &mut typed, &mut value);
        assert_eq!(typed.allow, ["Bash(make)"]);

        let git = |args: &[&str]| std::process::Command::new("git").args(args).current_dir(&cwd).env("GIT_CONFIG_NOSYSTEM", "1").env("HOME", &cwd).output();
        if !git(&["init", "-q"]).is_ok_and(|output| output.status.success()) {
            return;
        }
        assert_eq!(local_file_state(&cwd), LocalFileState::Untracked);
        git(&["add", "-f", ".claude/settings.local.json"]).unwrap();
        assert_eq!(local_file_state(&cwd), LocalFileState::TrackedInIndex);
        let mut value = local();
        let mut typed = permissions(&value);
        let mut tracked = Gate::new(&cwd, true, false, false);
        tracked.apply(true, &mut typed, &mut value);
        assert!(typed.allow.is_empty() && typed.additional_directories.is_empty());
        assert_eq!(typed.deny, ["Read(.env)"]);
    }

    #[test]
    fn a_listed_entry_counts_when_a_windows_or_folding_file_system_takes_it_for_the_file() {
        for entry in [
            ".claude/settings.local.json",
            ".cLAUDE/SETTINGS.LOCAL.JSON",
            ".claude/\u{17f}ettings.local.json",
            ".claude/sett\u{131}ngs.local.json",
            ".claude/settings.local.j\u{17f}on",
            ".claude./settings.local.json",
            ".claude /settings.local.json",
            ".claude/settings.local.json. .",
            ".claude/settings.local.json:x",
            ".claude/settings.local.json::$DATA",
            ".claude/se~1",
            ".claude/ze~1",
            ".claude/SETTIN~1.JSO",
            ".claude/se~1.jso.x",
            "cl~12/settings.local.json",
            "CLAUDE~1/settings.local.json",
            "clau~1/se~2.json",
        ] {
            assert!(names_local_settings(entry), "{entry}");
        }
        for entry in [".claude/xsettings.local.json", ".claude/settings.local.json.bak", ".claude/sett\u{130}ngs.local.json", ".claude/settings.local.\u{fb06}", ".claude/xx/settings.local.json", "a/.claude/settings.local.json", ".claude/s~x1", "cl~x/settings.local.json"] {
            assert!(!names_local_settings(entry), "{entry}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_local_settings_file_counts_as_tracked() {
        let dir = scratch();
        let cwd = crate::platform::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(cwd.join("real")).unwrap();
        std::fs::write(cwd.join("real").join("settings.local.json"), "{}").unwrap();
        std::os::unix::fs::symlink(cwd.join("real"), cwd.join(".claude")).unwrap();
        assert_eq!(local_file_state(&cwd), LocalFileState::Tracked);
    }

    #[test]
    fn the_notice_names_every_file_and_the_trust_key() {
        let dir = scratch();
        let line = notice("permissions.allow", 3, &[".claude/settings.json", ".claude/settings.local.json"], dir.path());
        assert!(line.starts_with("Ignoring 3 permissions.allow entries from .claude/settings.json and .claude/settings.local.json: this workspace has not been trusted. Run Claude Code interactively here once and accept the trust dialog, or set projects[\""), "{line}");
        assert!(line.ends_with(&format!("\"].hasTrustDialogAccepted: true in {}.", super::super::global_config_path().display())), "{line}");
        assert_eq!(escape_invisible("a\u{2028}b\u{200B}c\u{85}"), "a\\u2028b\\u200bc\\u0085");
    }

    #[test]
    fn a_print_session_in_a_folder_trusted_from_above_holds_project_allow_rules_back() {
        const CHILD: &str = "CLAUDE_TEST_LOCAL_GRANTS_CHILD";
        const NAME: &str = "config::local_grants::tests::a_print_session_in_a_folder_trusted_from_above_holds_project_allow_rules_back";
        if crate::runtime_env::var_os(CHILD).is_none() {
            let dir = scratch();
            let config = dir.path().join("config");
            std::fs::create_dir_all(&config).unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture"])
                .env(CHILD, dir.path())
                .env("CLAUDE_CONFIG_DIR", &config)
                .env_remove("CLAUDE_CODE_IGNORE_PERSISTED_TRUST")
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{}\n{stderr}", String::from_utf8_lossy(&output.stdout));
            assert!(stderr.contains("Ignoring 1 permissions.allow entry from .claude/settings.json: this workspace has not been trusted."), "{stderr}");
            assert!(stderr.contains("Ignoring 1 permissions.additionalDirectories entry from .claude/settings.json: "), "{stderr}");
            return;
        }
        let root = crate::platform::canonicalize(PathBuf::from(crate::runtime_env::var_os(CHILD).unwrap())).unwrap();
        let project = root.join("parent").join("project");
        std::fs::create_dir_all(project.join(".claude")).unwrap();
        std::fs::write(
            project.join(".claude").join("settings.json"),
            r#"{"permissions": {"allow": ["Bash(npm test)"], "deny": ["Bash(rm *)"], "additionalDirectories": ["../shared"]}}"#,
        )
        .unwrap();
        let trust = |keys: &[&Path]| {
            let projects: serde_json::Map<String, Value> =
                keys.iter().map(|key| (crate::config::config_key_text(key), json!({"hasTrustDialogAccepted": true}))).collect();
            std::fs::write(super::super::global_config_path(), serde_json::to_string(&json!({"projects": projects})).unwrap()).unwrap();
        };
        trust(&[root.join("parent").as_path()]);
        let loaded = super::super::load_settings(&project, None, None, false);
        assert!(loaded.merged.permissions.allow.is_empty());
        assert!(loaded.merged.permissions.additional_directories.is_empty());
        assert_eq!(loaded.merged.permissions.deny, ["Bash(rm *)"]);

        trust(&[root.join("parent").as_path(), project.as_path()]);
        let loaded = super::super::load_settings(&project, None, None, false);
        assert_eq!(loaded.merged.permissions.allow, ["Bash(npm test)"]);
        assert_eq!(loaded.merged.permissions.additional_directories, ["../shared"]);
    }

    #[cfg(unix)]
    #[test]
    fn ls_files_answers_read_as_the_reference_reads_them() {
        use std::os::unix::process::ExitStatusExt;
        let run = |code: i32, stderr: &str, timed_out: bool| {
            Ok(crate::plugin_market::git_env::Run {
                output: std::process::Output { status: std::process::ExitStatus::from_raw(code << 8), stdout: Vec::new(), stderr: stderr.as_bytes().to_vec() },
                timed_out,
            })
        };
        assert_eq!(ls_files_answer(run(0, "", false)), LocalFileState::TrackedInIndex);
        assert_eq!(ls_files_answer(run(0, "", true)), LocalFileState::Tracked);
        assert_eq!(ls_files_answer(run(1, "error: pathspec ':(icase).claude/settings.local.json' did not match any file(s) known to git\n", false)), LocalFileState::Untracked);
        assert_eq!(ls_files_answer(run(1, "", false)), LocalFileState::Untracked);
        assert_eq!(ls_files_answer(run(128, "fatal: not a git repository (or any of the parent directories): .git\n", false)), LocalFileState::Indeterminate);
        assert_eq!(ls_files_answer(run(128, "fatal: detected dubious ownership\n", false)), LocalFileState::Tracked);
        assert_eq!(ls_files_answer(run(2, "", false)), LocalFileState::Tracked);
        assert_eq!(ls_files_answer(Err(std::io::ErrorKind::NotFound.into())), LocalFileState::Untracked);
        assert_eq!(ls_files_answer(Err(std::io::ErrorKind::PermissionDenied.into())), LocalFileState::Tracked);
    }

    #[test]
    fn a_session_has_moved_only_once_it_leaves_its_launch_folder() {
        let launched = Path::new("/work/launch");
        assert_eq!(moved_from(Some(launched), Path::new("/work/launch/")), None);
        assert_eq!(moved_from(Some(launched), Path::new("/work/launch/sub/..")), None);
        assert_eq!(moved_from(Some(launched), Path::new("/work/worktree")), Some(launched));
        assert_eq!(moved_from(None, Path::new("/work/worktree")), None);
    }

    #[test]
    fn a_moved_print_session_reads_the_launch_folders_project_settings_until_both_are_trusted() {
        const CHILD: &str = "CLAUDE_TEST_LOCAL_GRANTS_MOVED_CHILD";
        const NAME: &str = "config::local_grants::tests::a_moved_print_session_reads_the_launch_folders_project_settings_until_both_are_trusted";
        if crate::runtime_env::var_os(CHILD).is_none() {
            let dir = scratch();
            let config = dir.path().join("config");
            std::fs::create_dir_all(&config).unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture"])
                .env(CHILD, dir.path())
                .env("CLAUDE_CONFIG_DIR", &config)
                .env_remove("CLAUDE_CODE_IGNORE_PERSISTED_TRUST")
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{}\n{stderr}", String::from_utf8_lossy(&output.stdout));
            let root = crate::platform::canonicalize(dir.path()).unwrap();
            let quoted = |folder: &str| serde_json::to_string(&crate::config::config_key_text(&root.join(folder))).unwrap();
            let (moved, launch) = (quoted("moved"), quoted("launch"));
            let expected = format!(
                "Ignoring 1 permissions.allow entry from .claude/settings.json: this session has moved and still reads its project settings from the folder that it was launched in, so both folders must be trusted. Run Claude Code interactively in {moved} and {launch} once and accept the trust dialog, or set projects[{moved}].hasTrustDialogAccepted and projects[{launch}].hasTrustDialogAccepted to true in {}.",
                config.join(".claude.json").display()
            );
            assert!(stderr.lines().any(|line| line == expected), "{expected}\n---\n{stderr}");
            return;
        }
        let root = crate::platform::canonicalize(PathBuf::from(crate::runtime_env::var_os(CHILD).unwrap())).unwrap();
        let (launch, moved) = (root.join("launch"), root.join("moved"));
        for (folder, settings) in [(&launch, r#"{"permissions": {"allow": ["Bash(npm test)"], "deny": ["Bash(rm *)"]}}"#), (&moved, r#"{"permissions": {"deny": ["Bash(make)"]}}"#)] {
            std::fs::create_dir_all(folder.join(".claude")).unwrap();
            std::fs::write(folder.join(".claude").join("settings.json"), settings).unwrap();
        }
        record_launch_folder(&launch, Some(r#"{"permissions": {"blockFileToolReadsOutsideWorkingDirectories": true}}"#));
        assert_eq!(project_root(&launch), None);
        assert_eq!(project_root(&moved), Some(launch.as_path()));

        let loaded = super::super::load_settings(&moved, None, None, false);
        assert!(loaded.merged.permissions.allow.is_empty());
        assert_eq!(loaded.merged.permissions.deny, ["Bash(rm *)"]);

        let trust = |keys: &[&Path]| {
            let projects: serde_json::Map<String, Value> =
                keys.iter().map(|key| (crate::config::config_key_text(key), json!({"hasTrustDialogAccepted": true}))).collect();
            std::fs::write(super::super::global_config_path(), serde_json::to_string(&json!({"projects": projects})).unwrap()).unwrap();
        };
        trust(&[moved.as_path()]);
        let loaded = super::super::load_settings(&moved, None, None, false);
        assert!(loaded.merged.permissions.allow.is_empty(), "the launch folder has no \"Yes\" of its own");

        trust(&[moved.as_path(), launch.as_path()]);
        let loaded = super::super::load_settings(&moved, None, None, false);
        assert_eq!(loaded.merged.permissions.allow, ["Bash(npm test)"]);
        assert_eq!(loaded.merged.permissions.deny, ["Bash(rm *)"]);
    }
}
