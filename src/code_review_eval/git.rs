use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::process::{exec, latin1, Exec};
use super::signal::Signal;
use super::Fault;

const PREFIX: [&str; 24] = [
    "-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=", "-c", "safe.bareRepository=explicit", "-c", "protocol.file.allow=never",
    "-c", "core.logAllRefUpdates=false", "-c", "diff.submodule=short", "-c", "advice.graftFileDeprecated=false", "-c",
    "i18n.logOutputEncoding=UTF-8", "-c", "color.ui=never", "-c", "core.quotePath=true", "-c", "log.follow=false", "-c", "log.decorate=false",
];

const REPOSITORY_VARS: [&str; 17] = [
    "GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_INDEX_FILE", "GIT_CEILING_DIRECTORIES", "GIT_DISCOVERY_ACROSS_FILESYSTEM",
    "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_SHALLOW_FILE", "GIT_NAMESPACE", "GIT_IMPLICIT_WORK_TREE",
    "GIT_REFERENCE_BACKEND", "GIT_CONFIG_COUNT", "GIT_CONFIG_PARAMETERS", "GIT_CONFIG_GLOBAL", "GIT_CONFIG_SYSTEM", "GIT_CONFIG",
];

pub(crate) const CONFIG_PARAMETERS: &str =
    "'alias.remote-none=version' 'alias.remote-none.command=version' 'alias.remote-/.command=version' 'fetch.bundleURI=' 'help.autocorrect=0'";

const HOOKS: [&str; 28] = [
    "applypatch-msg", "pre-applypatch", "post-applypatch", "pre-commit", "pre-merge-commit", "prepare-commit-msg", "commit-msg", "post-commit",
    "pre-rebase", "post-checkout", "post-merge", "pre-push", "pre-receive", "update", "proc-receive", "post-receive", "post-update",
    "reference-transaction", "push-to-checkout", "pre-auto-gc", "post-rewrite", "sendemail-validate", "fsmonitor-watchman", "p4-changelist",
    "p4-prepare-changelist", "p4-post-changelist", "p4-pre-submit", "post-index-change",
];

const ALTERNATE_REFS: &str = "f() { git --git-dir=\"$1\" for-each-ref --format='%(objectname)'; }; f";

pub(crate) fn pinned_config() -> Vec<(String, String)> {
    let mut pins: Vec<(String, String)> = [
        ("core.fsmonitor", ""),
        ("core.hooksPath", "/dev/null"),
        ("core.askPass", ""),
        ("protocol.ext.allow", "never"),
        ("core.alternateRefsCommand", ALTERNATE_REFS),
        ("submodule.recurse", "false"),
        ("log.showSignature", "false"),
        ("format.pretty", "medium"),
        ("mailmap.blob", ""),
        ("gc.auto", "0"),
        ("maintenance.auto", "false"),
        ("diff.autoRefreshIndex", "false"),
    ]
    .iter()
    .map(|(key, value)| (key.to_string(), value.to_string()))
    .collect();
    pins.extend(HOOKS.iter().map(|hook| (format!("hook.{hook}.enabled"), "false".to_string())));
    pins
}

pub(crate) fn add_config(env: &mut BTreeMap<String, String>, pins: &[(String, String)]) {
    let held = env.iter().find(|(key, _)| key.eq_ignore_ascii_case("GIT_CONFIG_COUNT")).and_then(|(_, value)| value.parse::<u64>().ok()).unwrap_or(0);
    env.insert("GIT_CONFIG_COUNT".into(), (held + pins.len() as u64).to_string());
    for (index, (key, value)) in pins.iter().enumerate() {
        env.insert(format!("GIT_CONFIG_KEY_{}", held + index as u64), key.clone());
        env.insert(format!("GIT_CONFIG_VALUE_{}", held + index as u64), value.clone());
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Repository {
    pub(crate) git_dir: PathBuf,
    pub(crate) work_tree: Option<PathBuf>,
    pub(crate) common_dir: PathBuf,
}

pub(crate) fn repository_of(dir: &Path) -> Option<Repository> {
    let dot_git = dir.join(".git");
    let meta = std::fs::symlink_metadata(&dot_git).ok()?;
    let top = crate::platform::canonicalize(dir).ok()?;
    if meta.is_dir() {
        let git_dir = top.join(".git");
        return Some(Repository { git_dir: git_dir.clone(), work_tree: Some(top), common_dir: git_dir });
    }
    let target = if meta.file_type().is_symlink() {
        std::fs::read_link(&dot_git).ok()?.to_string_lossy().into_owned()
    } else if meta.is_file() {
        let text = std::fs::read_to_string(&dot_git).ok()?;
        text.trim().strip_prefix("gitdir:")?.trim().to_string()
    } else {
        return None;
    };
    if target.is_empty() {
        return None;
    }
    let git_dir = crate::platform::canonicalize(super::place::resolve(dir, &target)).ok()?;
    let common_dir = match std::fs::read_to_string(git_dir.join("commondir")) {
        Ok(text) => crate::platform::canonicalize(super::place::resolve(&git_dir, text.trim())).ok()?,
        Err(_) => git_dir.clone(),
    };
    Some(Repository { git_dir, work_tree: Some(top), common_dir })
}

const NOT_A_REPOSITORY: &str = "/dev/null/not-a-git-repository";

pub(crate) fn environment(dir: &Path, user_locale: bool) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = crate::runtime_env::vars().collect();
    env.retain(|key, _| {
        let upper = key.to_ascii_uppercase();
        let numbered = ["GIT_CONFIG_KEY_", "GIT_CONFIG_VALUE_"]
            .iter()
            .any(|prefix| upper.strip_prefix(prefix).is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())));
        !REPOSITORY_VARS.contains(&upper.as_str()) && !numbered
    });
    for (key, value) in [
        ("GIT_ALLOW_PROTOCOL", "/"),
        ("GIT_CONFIG_PARAMETERS", CONFIG_PARAMETERS),
        ("GIT_NO_LAZY_FETCH", "1"),
        ("GIT_NO_REPLACE_OBJECTS", "1"),
        ("GIT_TERMINAL_PROMPT", "0"),
        ("GIT_LFS_SKIP_SMUDGE", "1"),
        ("GIT_SSH_COMMAND", "false"),
    ] {
        env.insert(key.into(), value.into());
    }
    if !user_locale {
        env.insert("LC_ALL".into(), "C".into());
        env.insert("LANGUAGE".into(), "C".into());
    }
    match repository_of(dir) {
        Some(repo) => {
            env.insert("GIT_DIR".into(), repo.git_dir.to_string_lossy().into_owned());
            env.insert("GIT_COMMON_DIR".into(), repo.common_dir.to_string_lossy().into_owned());
            match repo.work_tree {
                Some(tree) => env.insert("GIT_WORK_TREE".into(), tree.to_string_lossy().into_owned()),
                None => env.insert("GIT_IMPLICIT_WORK_TREE".into(), "0".into()),
            };
        }
        None => {
            env.insert("GIT_DIR".into(), NOT_A_REPOSITORY.into());
            env.insert("GIT_COMMON_DIR".into(), NOT_A_REPOSITORY.into());
            env.insert("GIT_WORK_TREE".into(), dir.to_string_lossy().into_owned());
        }
    }
    if let Some(path) = env.get("PATH").cloned() {
        let kept: Vec<&str> = path.split(':').filter(|entry| !entry.is_empty() && entry.starts_with('/')).collect();
        env.insert("PATH".into(), if kept.is_empty() { "/dev/null".into() } else { kept.join(":") });
    }
    env.insert("GIT_CONFIG_GLOBAL".into(), "/dev/null".into());
    env.insert("GIT_CONFIG_NOSYSTEM".into(), "1".into());
    for key in ["GIT_LITERAL_PATHSPECS", "GIT_GLOB_PATHSPECS", "GIT_NOGLOB_PATHSPECS", "GIT_ICASE_PATHSPECS"] {
        env.remove(key);
    }
    env.insert("GIT_GRAFT_FILE".into(), "/dev/null".into());
    env
}

#[derive(Clone, Debug, Default)]
pub(crate) struct GitOpts<'a> {
    pub(crate) env: Vec<(String, String)>,
    pub(crate) input: Option<&'a [u8]>,
    pub(crate) bytes: bool,
    pub(crate) signal: Option<&'a Signal>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct GitOut {
    pub(crate) code: i32,
    pub(crate) exit_code: Option<i32>,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    pub(crate) raw: Vec<u8>,
}

const TIMEOUT: Duration = Duration::from_millis(600_000);
const MAX_BUFFER: usize = 268_435_456;

pub(crate) fn git(dir: &Path, args: &[String], opts: &GitOpts<'_>) -> GitOut {
    let mut env = environment(dir, false);
    for (key, value) in &opts.env {
        env.insert(key.clone(), value.clone());
    }
    add_config(&mut env, &pinned_config());
    let mut full: Vec<String> = PREFIX.iter().map(|arg| arg.to_string()).collect();
    full.extend(args.iter().cloned());
    let never = Signal::never();
    let program = PathBuf::from("git");
    let result = exec(&Exec {
        program: &program,
        args: &full,
        cwd: dir,
        env: &env,
        input: opts.input,
        signal: opts.signal.unwrap_or(&never),
        timeout: TIMEOUT,
        max_buffer: MAX_BUFFER,
        own_group: false,
    });
    let decode = |bytes: &[u8]| if opts.bytes { latin1(bytes) } else { String::from_utf8_lossy(bytes).into_owned() };
    let stderr = decode(&result.stderr);
    GitOut {
        code: result.code,
        exit_code: result.exit_code,
        stdout: decode(&result.stdout),
        raw: result.stdout.clone(),
        stderr: if stderr.is_empty() { result.error.unwrap_or_default() } else { stderr },
    }
}

pub(crate) fn git_args(dir: &Path, args: &[&str], opts: &GitOpts<'_>) -> GitOut {
    git(dir, &args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>(), opts)
}

pub(crate) fn git_ok(dir: &Path, args: &[String], opts: &GitOpts<'_>) -> Result<String, Fault> {
    let out = git(dir, args, opts);
    if out.code != 0 {
        return Err(Fault::new(format!("git {} failed: {}", args.join(" "), out.stderr.trim()), "git failed in a code review eval"));
    }
    Ok(out.stdout)
}

pub(crate) fn literal(path: &str) -> String {
    format!(":(literal){path}")
}
