#![cfg_attr(not(windows), allow(dead_code))]

use std::io::{BufRead as _, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::{Failure, Seeded, COMMIT_CHANGED, COMMIT_FIRST, DEFAULT_MAX_BYTES, EMPTY_REPO, TIP_CAP, UNBORN_BRANCH};

const XN: [&str; 4] = ["-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor="];
const HBE: [&str; 10] = [
    "-c",
    "core.commitGraph=false",
    "-c",
    "core.multiPackIndex=false",
    "-c",
    "pack.useBitmaps=false",
    "-c",
    "pack.readReverseIndex=false",
    "-c",
    "core.useReplaceRefs=false",
];
const TAN: [&str; 2] = ["-c", "core.useReplaceRefs=false"];
const EFA: [&str; 2] = ["-c", "core.safecrlf=false"];
const IDENTITY: [(&str, &str); 4] = [("GIT_AUTHOR_NAME", "git stash"), ("GIT_AUTHOR_EMAIL", "git@stash"), ("GIT_COMMITTER_NAME", "git stash"), ("GIT_COMMITTER_EMAIL", "git@stash")];
const STASH_LABEL: &str = "refs/seed/stash";
const ROOT_LABEL: &str = "refs/seed/root";
const SEED_PREFIX: &str = "refs/seed/";
const STALE_SEED_MS: i64 = 7_200_000;
const SQUASH_FACTOR: u64 = 100;
const OBJECT_CAP: u64 = 5_000_000;
const DISK_USAGE_LIMIT: Duration = Duration::from_millis(5000);
const PARTIAL_CLONE: &str = "This partial clone does not hold every file of its working tree locally (a sparse checkout, or blobs never downloaded), so it cannot be uploaded without fetching from its remote, which the upload does not do \u{2014} a full clone, made without --filter, would upload. If no file is missing from the working tree, the index names an object that this repository has lost: `git fsck --name-objects` prints it as \u{201C}missing blob <id> (:<path>)\u{201D}, and `git rm --cached <path>` then `git add <path>` puts it back.";
const BUNDLE_FILE_FAILED: &str = "Could not create the bundle file in the temporary directory. Retry; if it keeps failing, check that the directory has room and that nothing else is writing there.";
const UNMERGED: &str = "This checkout has an unfinished merge or rebase (git status lists the conflicted files): resolve or abort it here first, or start the session from a branch with --ref.";
const INDEX_LOCKED: &str = "Another git process is running in this checkout; retry in a moment.";
const OBJECT_MISSING: &str = "Retry; if it stops here again, run `git fsck` in this checkout.";
const SILENT_STASH: &str = "Retry; if it stops here again, run `git --version` here to see whether git starts.";
const FOLDER_IS_HOME: &str = "Not uploading this working tree: this checkout\u{2019}s git root is your home directory, or a folder above it (a repository rooted there makes every folder under it part of it, so the upload would carry your tracked home files). Start from a project folder that is its own repository, or work on these files from a separate clone.";
const FOLDER_IS_ROOT: &str = "Not uploading this working tree: this checkout\u{2019}s git root is the filesystem root. Start from a project folder that is its own repository.";
const FOLDER_HOLDS_CONFIG: &str = "Not uploading this working tree: this checkout\u{2019}s git root holds (or sits inside) Claude Code\u{2019}s own configuration directory. Start from a project folder that is its own repository.";
const GIT_REFUSALS: [(&str, &str); 9] = [
    ("fatal: detected dubious ownership in repository at ", "git_refused_dubious_ownership"),
    ("fatal: unsafe repository (", "git_refused_dubious_ownership"),
    ("fatal: not a git repository", "git_refused_not_a_repository"),
    ("fatal: bad config ", "git_refused_bad_config"),
    ("fatal: bad numeric config value ", "git_refused_bad_config"),
    ("fatal: bad boolean config value ", "git_refused_bad_config"),
    ("fatal: unable to access ", "git_refused_config_unreadable"),
    ("fatal: unknown repository extension", "git_refused_unknown_extension"),
    ("fatal: Expected git repo version ", "git_refused_unknown_extension"),
];

fn debug(message: &str) {
    crate::skills::debug_log_line(message);
}

fn d2t() -> Vec<(&'static str, &'static str)> {
    let grafts = if cfg!(windows) { "\\\\.\\NUL\\no-grafts" } else { "/dev/null/no-grafts" };
    vec![("GIT_TEST_COMMIT_GRAPH", "0"), ("GIT_TEST_MULTI_PACK_INDEX", "0"), ("GIT_NO_REPLACE_OBJECTS", "1"), ("GIT_GRAFT_FILE", grafts)]
}

fn on_env() -> Vec<(&'static str, &'static str)> {
    let mut env = d2t();
    env.extend([("LC_ALL", "C"), ("LANGUAGE", "C")]);
    env
}

fn no_fetch_env() -> Vec<(&'static str, &'static str)> {
    let mut env = on_env();
    env.push(("GIT_NO_LAZY_FETCH", "1"));
    env
}

struct Out {
    stdout: String,
    stderr: String,
    code: i32,
    exit_code: Option<i32>,
}

fn git(cwd: &Path, args: &[&str], env: &[(&str, &str)], input: Option<&[u8]>, limit: Option<Duration>) -> Out {
    let mut command = crate::platform::command("git");
    command
        .args(XN)
        .args(args)
        .current_dir(cwd)
        .envs(env.iter().copied())
        .stdin(if input.is_some() { std::process::Stdio::piped() } else { std::process::Stdio::null() })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = match crate::sandbox::helper_env::launch(&mut command).spawn() {
        Ok(child) => child,
        Err(error) => return Out { stdout: String::new(), stderr: error.to_string(), code: 127, exit_code: None },
    };
    if let (Some(input), Some(mut stdin)) = (input, child.stdin.take()) {
        let input = input.to_vec();
        std::thread::spawn(move || {
            let _ = stdin.write_all(&input);
        });
    }
    let drain = |mut pipe: Box<dyn std::io::Read + Send>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = pipe.read_to_end(&mut bytes);
            bytes
        })
    };
    let stdout = child.stdout.take().map(|pipe| drain(Box::new(pipe)));
    let stderr = child.stderr.take().map(|pipe| drain(Box::new(pipe)));
    let deadline = limit.map(|limit| Instant::now() + limit);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if deadline.is_some_and(|deadline| Instant::now() >= deadline) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(5)),
            Err(_) => break None,
        }
    };
    let text = |handle: Option<std::thread::JoinHandle<Vec<u8>>>| handle.and_then(|handle| handle.join().ok()).map(|bytes| String::from_utf8_lossy(&bytes).into_owned()).unwrap_or_default();
    let exit_code = status.and_then(|status| status.code());
    Out { stdout: text(stdout), stderr: text(stderr), code: exit_code.unwrap_or(1), exit_code }
}

fn args<'a>(groups: &[&[&'a str]]) -> Vec<&'a str> {
    groups.iter().flat_map(|group| group.iter().copied()).collect()
}

fn first_line(text: &str) -> &str {
    text.split('\n').next().unwrap_or("")
}

fn head200(text: &str) -> String {
    text.chars().take(200).collect()
}

fn clipped(text: &str, max: usize) -> String {
    let spaced: String = text.chars().map(|ch| if ch.is_control() { ' ' } else { ch }).collect();
    let count = spaced.chars().count();
    if count <= max {
        return spaced;
    }
    let kept: String = spaced.chars().take(max).collect();
    format!("{kept}\u{2026} [+{} chars]", count - max)
}

fn size_text(bytes: u64) -> String {
    crate::tools::persist::format_size(bytes as usize)
}

fn root_refusal(root: &Path) -> Option<&'static str> {
    let mut spellings = vec![root.to_path_buf()];
    if let Ok(resolved) = crate::platform::canonicalize(root) {
        let resolved = PathBuf::from(crate::platform::path_cmp::strip_verbatim(&resolved.to_string_lossy()));
        if !spellings.contains(&resolved) {
            spellings.push(resolved);
        }
    }
    if spellings.iter().any(|path| path.parent().is_none()) {
        return Some(FOLDER_IS_ROOT);
    }
    let text = |path: &Path| path.to_string_lossy().into_owned();
    let home = crate::platform::home_dir().map(|home| text(&home));
    let config = text(&crate::config::config_dir());
    for path in &spellings {
        let path = text(path);
        if home.as_deref().is_some_and(|home| crate::platform::path_cmp::is_within(home, &path)) {
            return Some(FOLDER_IS_HOME);
        }
        if crate::platform::path_cmp::is_within(&path, &config) || crate::platform::path_cmp::is_within(&config, &path) {
            return Some(FOLDER_HOLDS_CONFIG);
        }
    }
    None
}

fn seed_refs() -> (String, String) {
    let id = uuid::Uuid::new_v4();
    let random: String = id.as_bytes()[..8].iter().map(|byte| format!("{byte:02x}")).collect();
    let stamp = format!("{}-{random}", chrono::Utc::now().timestamp_millis());
    (format!("{SEED_PREFIX}{stamp}/stash"), format!("{SEED_PREFIX}{stamp}/root"))
}

fn stale_seed_refs(listed: &[String], now_ms: i64) -> Vec<String> {
    let pattern = regex::Regex::new(r"^refs/seed/(\d+)-[0-9a-f]{16}/(?:stash|root)$").expect("static regex");
    listed
        .iter()
        .filter(|name| {
            *name == STASH_LABEL
                || *name == ROOT_LABEL
                || pattern.captures(name).and_then(|found| found[1].parse::<i64>().ok()).is_some_and(|stamp| (now_ms - stamp).abs() > STALE_SEED_MS)
        })
        .cloned()
        .collect()
}

fn sweep_seed_refs(root: &Path) {
    let listed = git(root, &["for-each-ref", "--format=%(refname)", "refs/seed/"], &[], None, None);
    if listed.code != 0 {
        debug(&format!(
            "[gitBundle] could not list refs/seed/ ({}), so private refs a killed build left are not swept this run (the two fixed names still are): {}",
            listed.code,
            head200(&listed.stderr)
        ));
    }
    let names: Vec<String> = if listed.code == 0 { listed.stdout.split('\n').filter(|line| !line.is_empty()).map(str::to_string).collect() } else { Vec::new() };
    let mut sweep = vec![STASH_LABEL.to_string(), ROOT_LABEL.to_string()];
    for name in stale_seed_refs(&names, chrono::Utc::now().timestamp_millis()) {
        if !sweep.contains(&name) {
            sweep.push(name);
        }
    }
    for name in sweep {
        let deleted = git(root, &["update-ref", "--no-deref", "-d", &name], &[], None, None);
        if deleted.code != 0 {
            debug(&format!("[gitBundle] could not sweep a stale seed ref: {}", head200(&deleted.stderr)));
        }
    }
}

fn unborn_index(root: &Path) -> &'static str {
    let mut env = d2t();
    env.push(("GIT_NO_LAZY_FETCH", "1"));
    let run = |rest: &[&str], input: Option<&[u8]>| git(root, &args(&[&HBE, rest]), &env, input, None);
    let differs = |rest: &[&str]| {
        let out = run(rest, None);
        match out.exit_code {
            Some(1) => Some(true),
            Some(0) => Some(false),
            _ if out.code == 0 => Some(false),
            _ => None,
        }
    };
    let index_differs = |tree: &str| differs(&["diff-index", "--cached", "--quiet", "--ita-invisible-in-index", tree, "--"]);
    let empty = run(&["hash-object", "-t", "tree", "--stdin"], Some(b""));
    let count = format!("--count={}", TIP_CAP + 1);
    let tips = run(
        &[
            "for-each-ref",
            &count,
            "--sort=-creatordate",
            "--format=%(if)%(*objecttype)%(then)%(*objecttype)%(else)%(objecttype)%(end) %(objectname)",
            "refs/heads/",
            "refs/tags/",
        ],
        None,
    );
    let commits: Option<Vec<String>> = (tips.code == 0)
        .then(|| tips.stdout.split('\n').filter_map(|line| line.split_once(' ').filter(|(kind, _)| *kind == "commit").map(|(_, id)| id.to_string())).collect());
    let index_empty = if empty.code == 0 { index_differs(empty.stdout.trim()) } else { None };
    if index_empty == Some(false) {
        return "empty";
    }
    let (Some(_), Some(commits)) = (index_empty, commits) else { return "unread" };
    let mut matched = Some(false);
    for commit in commits.iter().take(TIP_CAP) {
        match index_differs(&format!("{commit}^{{tree}}")) {
            Some(true) => {}
            Some(false) => {
                matched = Some(true);
                break;
            }
            None => {
                matched = None;
                break;
            }
        }
    }
    match matched {
        None => return "unread",
        Some(false) => return if commits.len() > TIP_CAP { "over_cap" } else { "off_branch" },
        Some(true) => {}
    }
    match differs(&["--no-optional-locks", "diff-files", "--quiet", "--ignore-submodules=dirty"]) {
        None => "worktree_unread",
        Some(true) => "unstaged",
        Some(false) => "on_branch",
    }
}

enum Capture {
    None,
    Created(String),
    Failed { detail: String, said: Option<&'static str>, silent: bool },
}

fn said(stderr: &str) -> Option<&'static str> {
    let text = first_line(stderr.trim());
    let missing = regex::Regex::new(r"invalid object \d+ [0-9a-f]+ for|could not fetch [0-9a-f]+ from promisor remote|lazy fetching disabled|missing blob").expect("static regex");
    let unmerged = regex::Regex::new(r"(?i)needs merge|you need to resolve your current index first|unmerged").expect("static regex");
    if missing.is_match(text) {
        Some("object_missing")
    } else if unmerged.is_match(text) {
        Some("unmerged")
    } else if text.contains("index.lock") {
        Some("index_locked")
    } else {
        None
    }
}

fn capture(root: &Path, head_read: bool) -> Capture {
    let out = git(root, &args(&[&HBE, &EFA, &["stash", "create"]]), &d2t(), None, None);
    if out.code == 0 {
        let commit = out.stdout.trim();
        return if commit.is_empty() { Capture::None } else { Capture::Created(commit.to_string()) };
    }
    let silent = out.stderr.trim().is_empty();
    if out.exit_code == Some(1) && silent {
        debug(&format!("[gitBundle] git stash create exited {} with no output \u{2014} treating as no uncommitted changes", out.code));
        return Capture::None;
    }
    if !head_read {
        return Capture::None;
    }
    if silent {
        let detail = match out.exit_code {
            None => "it was stopped, ran out of time or could not start, and left no message".to_string(),
            Some(code) => format!("it ended with exit status {code} and left no message"),
        };
        return Capture::Failed { detail, said: None, silent: true };
    }
    Capture::Failed { detail: first_line(out.stderr.trim()).to_string(), said: said(&out.stderr), silent: false }
}

fn seed_ref_failure(stderr: &str) -> String {
    debug(&format!("[gitBundle] could not update a temporary seed ref: {}", head200(stderr)));
    let said = clipped(first_line(stderr.trim()), 300);
    format!(
        "Could not write the temporary ref this upload uses under .git/refs/seed ({said}). If another git process is running here, let it finish, then retry; if it keeps failing, check that this checkout\u{2019}s git directory is writable and its disk has room. If it fails even so, something that git did not put there may be in the way at .git/refs/seed. Do not run git in this folder: git may act on what was put there. Use a fresh clone from the remote (with no remote: a new folder and git init), copy your files over by hand, but not the .git folder, then retry there. Keep this folder: commits that you have not pushed, other branches and stashes exist only here."
    )
}

struct Stop {
    error: String,
    reason: &'static str,
}

impl Stop {
    fn git(error: String) -> Stop {
        Stop { error, reason: "git_error" }
    }
}

fn failed_git(what: &str, out: &Out) -> Stop {
    if let Some((_, code)) = GIT_REFUSALS.iter().find(|(prefix, _)| out.stderr.starts_with(prefix)) {
        return Stop::git(refusal_text(code).to_string());
    }
    let said = head200(&out.stderr);
    Stop::git(format!("{what} failed ({}){}", out.code, if said.is_empty() { String::new() } else { format!(": {said}") }))
}

fn refusal_text(code: &str) -> &'static str {
    match code {
        "git_refused_dubious_ownership" => "Git will not work in this checkout because its folder, or the .git in it, belongs to another user (\u{201C}detected dubious ownership\u{201D}), so nothing was uploaded. That is common in containers and on mounted folders. Whether to go on is a question of whether you trust that user: git\u{2019}s safe.directory setting grants a folder. Run `git rev-parse --git-dir` here (it changes nothing): git\u{2019}s answer shows how. If that command works for you, your grant is given only through git\u{2019}s environment variables (GIT_CONFIG_PARAMETERS, or GIT_CONFIG_COUNT and its keys), which do not reach this upload\u{2019}s git: the grant has to stand in a file that git reads.",
        "git_refused_not_a_repository" => "Git does not recognise the .git here as a repository (\u{201C}not a git repository\u{201D}), so nothing was uploaded. Its HEAD, objects or refs may be missing, empty or unreadable, as after an interrupted copy. Start from a fresh clone, or from the folder that holds the real repository.",
        "git_refused_bad_config" => "Git cannot parse one of its configuration files (\u{201C}bad config\u{201D}), so nothing was uploaded. Run `git rev-parse --git-dir` here (it changes nothing): its error names the file and the line, or the setting at fault. Fix that, then retry.",
        "git_refused_config_unreadable" => "Git cannot open one of its configuration files (\u{201C}unable to access\u{201D}), so nothing was uploaded. Run `git rev-parse --git-dir` here (it changes nothing): its error names the file. Make that file readable for your user, or remove the include that points to it, then retry.",
        _ => "This repository uses a git feature that the git on your PATH does not know (\u{201C}unknown repository extension\u{201D}), so nothing was uploaded. Update git, or put a newer git first on the PATH that Claude Code is started with, then retry.",
    }
}

fn prepare_failed(error: &str) -> Stop {
    Stop::git(format!("Could not prepare the upload of this working tree ({error}). Retry; if it keeps failing, check that the temporary directory has room for a second copy of the bundle and that nothing else is writing to this checkout."))
}

fn relabel(from: &Path, to: &Path, labels: &[(&str, &str)]) -> Result<u64, String> {
    let is_object_id = |text: &str| (text.len() == 40 || text.len() == 64) && text.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f'));
    let written = (|| -> Result<u64, String> {
        let mut source = std::io::BufReader::new(std::fs::File::open(from).map_err(|err| err.to_string())?);
        let mut dest = std::fs::File::create(to).map_err(|err| err.to_string())?;
        let mut out: u64 = 0;
        let mut put = |dest: &mut std::fs::File, bytes: &[u8]| -> Result<(), String> {
            out += bytes.len() as u64;
            dest.write_all(bytes).map_err(|err| err.to_string())
        };
        let mut version = 0;
        let mut saw_ref = false;
        let mut applied: Vec<&str> = Vec::new();
        loop {
            let mut line = Vec::new();
            let read = source.read_until(b'\n', &mut line).map_err(|err| err.to_string())?;
            if read == 0 || line.last() != Some(&b'\n') {
                return Err(if line.len() > 65536 { "bundle header line too long" } else { "bundle ended before the end of its header" }.into());
            }
            line.pop();
            if line.len() > 65536 {
                return Err("bundle header line too long".into());
            }
            let text: String = line.iter().map(|byte| *byte as char).collect();
            if version == 0 {
                version = match text.as_str() {
                    "# v2 git bundle" => 2,
                    "# v3 git bundle" => 3,
                    _ => return Err("not a v2 or v3 git bundle".into()),
                };
                put(&mut dest, format!("{text}\n").as_bytes())?;
                continue;
            }
            if text.is_empty() {
                if applied.len() != labels.len() {
                    return Err("bundle header does not name every ref to relabel".into());
                }
                put(&mut dest, b"\n")?;
                let mut rest = Vec::new();
                source.read_to_end(&mut rest).map_err(|err| err.to_string())?;
                put(&mut dest, &rest)?;
                return Ok(out);
            }
            let rewritten = if text.starts_with('@') {
                if version != 3 || saw_ref {
                    return Err("bundle capability line out of place".into());
                }
                text
            } else {
                saw_ref = true;
                let head = text.split(' ').next().unwrap_or("");
                if let Some(id) = head.strip_prefix('-') {
                    if !is_object_id(id) {
                        return Err("malformed bundle prerequisite line".into());
                    }
                    text
                } else {
                    let Some((id, name)) = text.split_once(' ').filter(|(id, name)| !name.is_empty() && is_object_id(id)) else {
                        return Err("malformed bundle ref line".into());
                    };
                    match labels.iter().find(|(from, _)| *from == name) {
                        Some((from, to)) => {
                            if applied.contains(from) {
                                return Err("bundle header names a ref to relabel twice".into());
                            }
                            applied.push(from);
                            format!("{id} {to}")
                        }
                        None if name.starts_with(SEED_PREFIX) => return Err("bundle header carries a seed ref that is not this build's".into()),
                        None => text,
                    }
                }
            };
            let bytes: Vec<u8> = rewritten.chars().map(|c| c as u32 as u8).collect();
            put(&mut dest, &bytes)?;
            put(&mut dest, b"\n")?;
        }
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(to);
    }
    written
}

fn partial_clone_config(listed: &str) -> bool {
    listed.split('\0').any(|entry| {
        let (key, value) = entry.split_once('\n').unwrap_or((entry, "true"));
        key == "extensions.partialclone"
            || key.starts_with("remote.") && key.ends_with(".partialclonefilter")
            || key.starts_with("remote.") && key.ends_with(".promisor") && !["false", "no", "off", "0", ""].contains(&value.to_lowercase().as_str())
    })
}

fn shallow(root: &Path) -> &'static str {
    let probe = git(root, &args(&[&HBE, &["rev-parse", "--is-shallow-repository", "--git-path", "shallow"]]), &[], None, None);
    let mut lines = probe.stdout.split('\n').map(|line| line.trim_end_matches('\r'));
    if probe.code != 0 || lines.next() != Some("true") {
        return "not_shallow";
    }
    let file = root.join(lines.next().filter(|path| !path.is_empty()).unwrap_or(".git/shallow"));
    let env = on_env();
    let run = |rest: &[&str]| git(root, &args(&[&HBE, rest]), &env, None, None);
    let unborn = run(&["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]).exit_code == Some(1);
    let cut = if unborn { "unborn_cut" } else { "cut" };
    let Some(boundary) = shallow_list(&file) else { return cut };
    for commit in boundary {
        if unborn {
            let contains = format!("--contains={commit}");
            let holds = run(&["for-each-ref", "--count=1", "--format=%(refname)", &contains, "refs/heads/", "refs/tags/"]);
            if holds.exit_code == Some(0) && holds.stdout.trim().is_empty() {
                continue;
            }
        } else {
            let ancestor = run(&["merge-base", "--is-ancestor", &commit, "HEAD"]);
            if ancestor.exit_code == Some(1) {
                continue;
            }
            if ancestor.exit_code != Some(0) {
                return cut;
            }
        }
        let body = run(&["cat-file", "commit", &commit]);
        let header = body.stdout.split("\n\n").next().unwrap_or("");
        if body.exit_code != Some(0) || header.split('\n').any(|line| line.starts_with("parent ")) {
            return cut;
        }
    }
    if unborn { "unborn" } else { "complete" }
}

fn shallow_list(file: &Path) -> Option<Vec<String>> {
    if !std::fs::symlink_metadata(file).ok()?.is_file() {
        return None;
    }
    let bytes = std::fs::read(file).ok()?;
    if bytes.len() > 65 * 65 {
        return None;
    }
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<String> = text.split('\n').map(|line| line.trim_end_matches('\r').to_string()).filter(|line| !line.is_empty()).collect();
    let hex = regex::Regex::new(r"^[0-9a-f]{40,64}$").expect("static regex");
    (lines.len() <= 64 && lines.iter().all(|line| hex.is_match(line))).then_some(lines)
}

fn shallow_note(state: &str) -> &'static str {
    match state {
        "complete" => "HEAD's history is complete \u{2014} bundling it as usual, without the widest tier",
        "cut" => "HEAD's history crosses the boundary \u{2014} bundling a snapshot of the working tree, without history",
        "unborn" => "HEAD is unborn and no local branch or tag is cut \u{2014} trying the widest tier (branches and tags), the only one that can carry it",
        _ => "HEAD is unborn and a local branch or tag is cut \u{2014} nothing can be bundled",
    }
}

struct Bundling<'a> {
    root: &'a Path,
    path: &'a Path,
    relabelled: PathBuf,
    max_bytes: u64,
    seed_stash: &'a str,
    seed_root: &'a str,
    stash_commit: Option<&'a str>,
    head_resolves: bool,
    force_squashed: bool,
    skip_all_refs: bool,
    partial_clone: bool,
}

struct Built {
    path: PathBuf,
    size: u64,
    scope: &'static str,
}

impl Bundling<'_> {
    fn path_text(&self) -> String {
        self.path.to_string_lossy().into_owned()
    }

    fn relabelled(&self, labels: &[(&str, &str)]) -> Result<u64, Stop> {
        let size = relabel(self.path, &self.relabelled, labels).map_err(|error| prepare_failed(&error))?;
        let listed = git(self.root, &["bundle", "list-heads", &self.relabelled.to_string_lossy()], &[], None, None);
        if listed.code != 0 {
            return Err(prepare_failed(&format!("git bundle list-heads exited {}: {}", listed.code, head200(&listed.stderr))));
        }
        Ok(size)
    }

    fn packed_size(&self) -> (Option<u64>, Option<u64>) {
        let counted = git(self.root, &["count-objects", "-v"], &[], None, None);
        if counted.code != 0 {
            return (None, None);
        }
        let field = |name: &str| counted.stdout.lines().find_map(|line| line.strip_prefix(name).and_then(|rest| rest.trim().parse::<u64>().ok()));
        let (size, in_pack) = (field("size-pack:").map(|kib| kib * 1024), field("in-pack:"));
        let Some(packed) = size else { return (size, in_pack) };
        if self.force_squashed || packed <= self.max_bytes || packed > SQUASH_FACTOR * self.max_bytes || in_pack.is_some_and(|count| count > OBJECT_CAP) {
            return (size, in_pack);
        }
        let config = git(self.root, &["config", "-z", "--list"], &[], None, None);
        if config.code != 0 || partial_clone_config(&config.stdout) {
            return (size, in_pack);
        }
        let usage = git(self.root, &["rev-list", "--disk-usage", "--objects", "--missing=allow-any", "--all"], &[("GIT_NO_LAZY_FETCH", "1")], None, Some(DISK_USAGE_LIMIT));
        let digits = usage.stdout.trim_end();
        let reachable = (usage.code == 0 && !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit())).then(|| digits.parse::<u64>().ok()).flatten();
        match reachable {
            Some(reachable) if reachable < packed => {
                debug(&format!("[gitBundle] packs hold {packed} bytes but only {reachable} are reachable: sizing the tiers by the reachable figure"));
                (Some(reachable), in_pack)
            }
            _ => (size, in_pack),
        }
    }

    fn tier(&self, scope: &'static str, refs: &[&str]) -> Result<Option<Built>, Stop> {
        let path = self.path_text();
        let mut asked = vec!["bundle", "create", path.as_str()];
        asked.extend_from_slice(refs);
        if self.stash_commit.is_some() {
            asked.push(self.seed_stash);
        }
        asked.push("--");
        let created = git(self.root, &args(&[&HBE, &asked]), &on_env(), None, None);
        if created.code != 0 {
            let config = git(self.root, &["config", "-z", "--list"], &[], None, None);
            if config.code == 0 && partial_clone_config(&config.stdout) {
                debug(&format!(
                    "[gitBundle] partial clone: git bundle create {} failed ({}), bundling a snapshot of the working tree instead: {}",
                    refs.join(" "),
                    created.code,
                    head200(&created.stderr)
                ));
                let squashed = Bundling { relabelled: self.relabelled.clone(), force_squashed: true, partial_clone: true, ..*self };
                return squashed.build().map(Some);
            }
            return Err(failed_git(&format!("git bundle create {}", refs.join(" ")), &created));
        }
        let size = std::fs::metadata(self.path).map(|meta| meta.len()).unwrap_or(0);
        if size > self.max_bytes {
            debug(&format!("[gitBundle] {scope} bundle is {:.1}MB (> {:.0}MB cap), trying the next tier", size as f64 / 1024.0 / 1024.0, self.max_bytes as f64 / 1024.0 / 1024.0));
            return Ok(None);
        }
        Ok(Some(match self.stash_commit {
            Some(_) => {
                let size = self.relabelled(&[(self.seed_stash, STASH_LABEL)])?;
                Built { path: self.relabelled.clone(), size, scope }
            }
            None => Built { path: self.path.to_path_buf(), size, scope },
        }))
    }

    fn build(&self) -> Result<Built, Stop> {
        let (packed, in_pack) = self.packed_size();
        let over = packed.is_some_and(|size| size > self.max_bytes);
        let skip_all = self.force_squashed || self.skip_all_refs || over;
        let way_over = packed.is_some_and(|size| size > 3 * self.max_bytes);
        let skip_head = self.force_squashed || way_over;
        let hopeless = way_over && (packed.is_some_and(|size| size > SQUASH_FACTOR * self.max_bytes) || in_pack.is_some_and(|count| count > OBJECT_CAP));
        if self.force_squashed {
            debug("[gitBundle] forceScope=squashed \u{2014} skipping the all-branches and HEAD tiers");
        } else if over {
            debug(&format!(
                "[gitBundle] size-pack {:.0}MB > {:.0}MB cap; skipping all-branches{}{}",
                packed.unwrap_or(0) as f64 / 1024.0 / 1024.0,
                self.max_bytes as f64 / 1024.0 / 1024.0,
                if skip_head { " and HEAD" } else { "" },
                if hopeless { " and squashed" } else { "" }
            ));
        }
        if !skip_all {
            let mut refs = vec!["--glob=refs/heads/*", "--glob=refs/tags/*"];
            if self.head_resolves {
                refs.push("HEAD");
            }
            if let Some(built) = self.tier("all", &refs)? {
                return Ok(built);
            }
        }
        if !skip_head {
            if let Some(built) = self.tier("head", &["HEAD"])? {
                return Ok(built);
            }
        }
        if hopeless {
            return Err(Stop {
                error: format!("This repository is too large to upload: its git history is {}, and an upload can be at most {}", packed.map_or_else(|| "?".into(), size_text), size_text(self.max_bytes)),
                reason: "too_large",
            });
        }
        let tree = match self.stash_commit {
            Some(stash) => format!("{stash}^{{tree}}"),
            None => "HEAD^{tree}".to_string(),
        };
        let mut identity = no_fetch_env();
        identity.extend(IDENTITY);
        let commit = git(self.root, &args(&[&TAN, &["commit-tree", &tree, "-m", "seed"]]), &identity, None, None);
        if commit.code != 0 {
            return Err(failed_git("git commit-tree", &commit));
        }
        let commit = commit.stdout.trim().to_string();
        let held = git(self.root, &["update-ref", "--no-deref", self.seed_root, &commit], &[], None, None);
        if held.code != 0 {
            return Err(Stop::git(seed_ref_failure(&held.stderr)));
        }
        let path = self.path_text();
        let created = git(self.root, &args(&[&HBE, &["bundle", "create", &path, self.seed_root, "--"]]), &no_fetch_env(), None, None);
        if created.code != 0 {
            return Err(if self.partial_clone { Stop::git(PARTIAL_CLONE.into()) } else { failed_git("git bundle create for the squashed root", &created) });
        }
        let size = std::fs::metadata(self.path).map(|meta| meta.len()).unwrap_or(0);
        if size > self.max_bytes {
            return Err(Stop {
                error: format!("This repository is too large to upload: even without its history it is {}, and an upload can be at most {}", size_text(size), size_text(self.max_bytes)),
                reason: "too_large",
            });
        }
        let size = self.relabelled(&[(self.seed_root, ROOT_LABEL)])?;
        Ok(Built { path: self.relabelled.clone(), size, scope: "squashed" })
    }
}

fn bundle_path() -> PathBuf {
    let dir = crate::platform::temp_base().join("claude");
    let _ = std::fs::DirBuilder::new().recursive(true).create(&dir);
    dir.join(format!("ccr-seed-{}.bundle", uuid::Uuid::new_v4()))
}

pub(super) fn build(cwd: &Path) -> Result<Seeded, Failure> {
    let Some(root) = super::git_root(cwd) else { return Err(Failure::Refused("Not in a git repository".into())) };
    if let Some(refusal) = root_refusal(&root) {
        return Err(Failure::Refused(refusal.into()));
    }
    let (seed_stash, seed_root) = seed_refs();
    sweep_seed_refs(&root);
    let head = git(&root, &["rev-parse", "--verify", "--quiet", "HEAD"], &[], None, None);
    let head_resolves = head.code == 0;
    let head_unread = head.exit_code.is_none() && head.stderr.is_empty();
    let refs = git(&root, &["for-each-ref", "--count=1", "refs/heads/", "refs/tags/"], &[], None, None);
    if refs.code == 0 && refs.stdout.trim().is_empty() && !head_resolves {
        return Err(Failure::Refused(format!("{EMPTY_REPO}. {COMMIT_FIRST}")));
    }
    if head.exit_code == Some(1) && !matches!(unborn_index(&root), "empty" | "on_branch") {
        return Err(Failure::Refused(format!("{UNBORN_BRANCH}. {COMMIT_CHANGED}")));
    }
    let stash_commit = match capture(&root, head_resolves || head_unread) {
        Capture::None => None,
        Capture::Created(commit) => Some(commit),
        Capture::Failed { detail, said, silent } => {
            debug(&format!("[gitBundle] could not capture uncommitted changes (git stash create): {}", head200(&detail)));
            let advice = if silent {
                SILENT_STASH
            } else {
                match said {
                    Some("unmerged") => UNMERGED,
                    Some("index_locked") => INDEX_LOCKED,
                    Some("object_missing") => OBJECT_MISSING,
                    _ => COMMIT_CHANGED,
                }
            };
            return Err(Failure::Refused(format!("Could not capture uncommitted changes (git stash create: {detail}). {advice}")));
        }
    };
    if let Some(commit) = &stash_commit {
        debug(&format!("[gitBundle] Captured WIP as stash {commit}"));
        let held = git(&root, &["update-ref", "--no-deref", &seed_stash, commit], &[], None, None);
        if held.code != 0 {
            return Err(Failure::Git(seed_ref_failure(&held.stderr)));
        }
    }
    let path = bundle_path();
    let relabelled = PathBuf::from(format!("{}.relabelled", path.display()));
    let seeded = (|| {
        let max_bytes = crate::config::growthbook_feature("tengu_ccr_bundle_max_bytes").and_then(|value| value.as_u64()).unwrap_or(DEFAULT_MAX_BYTES);
        let shallow = shallow(&root);
        if shallow != "not_shallow" {
            debug(&format!("[gitBundle] shallow repository: {}", shallow_note(shallow)));
        }
        if shallow == "unborn_cut" {
            return Err(Failure::Refused("The current branch has no commits yet, and the other branches of this shallow clone are cut short, so nothing here can be bundled; commit first, or deepen the clone (git fetch --unshallow)".into()));
        }
        let bundling = Bundling {
            root: &root,
            path: &path,
            relabelled: relabelled.clone(),
            max_bytes,
            seed_stash: &seed_stash,
            seed_root: &seed_root,
            stash_commit: stash_commit.as_deref(),
            head_resolves,
            force_squashed: shallow == "cut",
            skip_all_refs: shallow == "complete" || shallow == "cut",
            partial_clone: false,
        };
        let built = bundling.build().map_err(|stop| {
            debug(&format!("[gitBundle] {}", stop.error));
            match stop.reason {
                "too_large" => Failure::TooLarge(stop.error),
                _ => Failure::Git(stop.error),
            }
        })?;
        let bundle = std::fs::read(&built.path).map_err(|_| Failure::Git(BUNDLE_FILE_FAILED.into()))?;
        debug(&format!("[gitBundle] bundle built: {} scope, {} bytes", built.scope, built.size));
        Ok(Seeded { bundle, left_out: Vec::new(), deleted_here: Vec::new() })
    })();
    if std::fs::remove_file(&path).is_err() && path.exists() {
        debug(&format!("[gitBundle] Could not delete {} (non-fatal)", path.display()));
    }
    let _ = std::fs::remove_file(format!("{}.lock", path.display()));
    let _ = std::fs::remove_file(&relabelled);
    for name in [&seed_stash, &seed_root] {
        git(&root, &["update-ref", "--no-deref", "-d", name], &[], None, None);
    }
    seeded
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Scratch {
            let dir = std::env::temp_dir().join(format!("legacy-seed-{}", uuid::Uuid::new_v4().simple()));
            std::fs::create_dir_all(&dir).unwrap();
            Scratch(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn stale_seed_refs_keep_the_fixed_names_and_old_stamps() {
        let now = 10_000_000_000;
        let listed = vec![
            STASH_LABEL.to_string(),
            ROOT_LABEL.to_string(),
            format!("refs/seed/{}-0123456789abcdef/stash", now - STALE_SEED_MS - 1),
            format!("refs/seed/{}-0123456789abcdef/root", now - 1000),
            "refs/seed/other".to_string(),
        ];
        assert_eq!(stale_seed_refs(&listed, now), listed[..3].to_vec());
    }

    #[test]
    fn relabel_renames_only_the_named_seed_ref() {
        let dir = Scratch::new();
        let (from, to) = (dir.path().join("in.bundle"), dir.path().join("out.bundle"));
        let id = "a".repeat(40);
        std::fs::write(&from, format!("# v2 git bundle\n{id} refs/heads/main\n{id} refs/seed/1-x/stash\n\nPACK")).unwrap();
        let size = relabel(&from, &to, &[("refs/seed/1-x/stash", STASH_LABEL)]).unwrap();
        let out = std::fs::read_to_string(&to).unwrap();
        assert_eq!(out, format!("# v2 git bundle\n{id} refs/heads/main\n{id} refs/seed/stash\n\nPACK"));
        assert_eq!(size, out.len() as u64);
        std::fs::write(&from, format!("# v2 git bundle\n{id} refs/seed/foreign\n\nPACK")).unwrap();
        assert!(relabel(&from, &to, &[]).unwrap_err().contains("not this build's"));
        assert!(!to.exists());
    }

    #[test]
    fn legacy_build_bundles_head_and_uncommitted_work() {
        let dir = Scratch::new();
        let root = dir.path();
        let run = |args: &[&str]| {
            let status = std::process::Command::new("git").args(args).current_dir(root).env("GIT_CONFIG_NOSYSTEM", "1").env("HOME", root).output().unwrap();
            assert!(status.status.success(), "{args:?}: {}", String::from_utf8_lossy(&status.stderr));
        };
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.email", "t@example.com"]);
        run(&["config", "user.name", "t"]);
        std::fs::write(root.join("a.txt"), "one\n").unwrap();
        run(&["add", "a.txt"]);
        run(&["commit", "-q", "-m", "first"]);
        std::fs::write(root.join("a.txt"), "two\n").unwrap();
        let seeded = match build(root) {
            Ok(seeded) => seeded,
            Err(Failure::Refused(error) | Failure::Git(error) | Failure::TooLarge(error)) => panic!("{error}"),
        };
        let header = String::from_utf8_lossy(&seeded.bundle[..seeded.bundle.windows(2).position(|pair| pair == b"\n\n").unwrap()]).into_owned();
        assert!(header.contains(" refs/heads/main"), "{header}");
        assert!(header.contains(" refs/seed/stash"), "{header}");
        let left = std::process::Command::new("git").args(["for-each-ref", "refs/seed/"]).current_dir(root).output().unwrap();
        assert!(left.stdout.is_empty(), "{}", String::from_utf8_lossy(&left.stdout));
    }
}
