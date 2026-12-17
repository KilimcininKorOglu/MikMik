use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::tools::path_display::{holds_hidden, path_or_notice, text_or_notice};
use crate::tools::worktree::WorktreeSession;

const TRUST_REFUSAL: &str = "Workspace trust not yet accepted. Run `claude` once in this directory and accept the trust dialog, then retry with --worktree.";

const CONFLICTING_PREFIXES: &[&str] = &["C-b", "C-c", "C-d", "C-t", "C-o", "C-r", "C-s", "C-g", "C-e"];

const OPTIONAL_VALUE: &[&str] = &[
    "-d", "--debug", "-r", "--resume", "--from-pr", "-w", "--worktree", "--teleport", "--cloud",
    "--remote", "--project", "--remote-control", "--rc", "--prompt-suggestions",
];

const TAKES_VALUE: &[&str] = &[
    "--prefill", "--prefill-b64", "--deep-link-repo", "--deep-link-last-fetch",
    "--deep-link-cwd-b64", "--handle-uri", "--settings", "--managed-settings", "--setting-sources",
    "--client-data-url", "--watch-artifact", "--watch-artifact-no-autoreact", "--team-name",
    "--agent-id", "--agent-name", "--agent-color", "--parent-session-id", "--agent-type", "--model",
    "--agent", "--routine", "--effort", "--fast-mode", "--permission-mode",
    "--inherit-permission-mode", "--proactivity", "--debug-file", "--system-prompt",
    "--system-prompt-file", "--append-system-prompt", "--append-system-prompt-file",
    "--system-prompt-snapshot", "--append-subagent-system-prompt",
    "--append-subagent-system-prompt-file", "--plan-mode-instructions", "--permission-prompt-tool",
    "--permission-prompts", "--json-schema", "--fallback-model", "--advisor", "--agents", "--name",
    "-n", "--allowedTools", "--allowed-tools", "--disallowedTools", "--disallowed-tools", "--tools",
    "--add-dir", "--mcp-config", "--betas", "--file", "--channels",
    "--dangerously-load-development-channels", "--plugin-dir", "--plugin-dir-no-mcp",
    "--plugin-url", "--remote-control-session-name-prefix", "--exec", "-m", "--sdk-url",
    "--thinking", "--thinking-display", "--max-thinking-tokens", "--max-turns", "--max-budget-usd",
    "--task-budget", "--autocompact", "--rewind-files", "--resume-session-at", "--resume-drops-turn",
    "--workload", "--output-format", "--input-format", "--teammate-mode", "--messaging-socket-path",
    "--session-id", "--environment", "--pool", "--ref", "--on-branch", "--correlation-id",
    "--forward-home-settings", "--project-config-root", "--attach-serve", "--runner-declares",
];

const VARIADIC: &[&str] = &[
    "--allowedTools", "--allowed-tools", "--disallowedTools", "--disallowed-tools", "--tools",
    "--add-dir", "--mcp-config", "--betas", "--file", "--channels",
    "--dangerously-load-development-channels",
];

fn is_option(word: &str) -> bool {
    word.len() > 1 && word.starts_with('-')
}

fn option_end(args: &[String], index: usize) -> usize {
    let word = args[index].as_str();
    if OPTIONAL_VALUE.contains(&word) {
        return match args.get(index + 1) {
            Some(next) if !is_option(next) => index + 1,
            _ => index,
        };
    }
    if !TAKES_VALUE.contains(&word) {
        return index;
    }
    let mut end = index + 1;
    if VARIADIC.contains(&word) {
        while end + 1 < args.len() && !is_option(&args[end + 1]) {
            end += 1;
        }
    }
    end
}

pub fn wants_tmux(args: &[String]) -> bool {
    let has = |word: &str| args.iter().any(|arg| arg == word);
    (has("--tmux") || has("--tmux=classic"))
        && (has("-w") || has("--worktree") || args.iter().any(|arg| arg.starts_with("--worktree=")))
}

fn forwarded_args(args: &[String], cwd: &Path) -> Vec<String> {
    const RESOLVED: &[(&str, bool, bool)] = &[
        ("--settings", true, false),
        ("--mcp-config", true, false),
        ("--agents", true, false),
        ("--add-dir", false, true),
        ("--plugin-dir", false, false),
        ("--plugin-dir-no-mcp", false, false),
        ("--system-prompt-file", false, false),
        ("--append-system-prompt-file", false, false),
        ("--append-subagent-system-prompt-file", false, false),
        ("--debug-file", false, false),
    ];
    const VERBATIM: &[&str] = &["--setting-sources", "--managed-settings"];
    let mut out = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let word = &args[index];
        if word == "--" {
            out.extend(args[index..].iter().cloned());
            break;
        }
        if word == "--tmux" || word == "--tmux=classic" {
            index += 1;
            continue;
        }
        if word == "-w" || word == "--worktree" {
            if args.get(index + 1).is_some_and(|next| !next.starts_with('-')) {
                index += 1;
            }
            index += 1;
            continue;
        }
        if word.starts_with("--worktree=") {
            index += 1;
            continue;
        }
        let (name, inline) = match word.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (word.as_str(), None),
        };
        let resolved = RESOLVED.iter().find(|(flag, _, _)| *flag == name);
        let variadic = VARIADIC.contains(&name);
        if resolved.is_none() && !variadic && !VERBATIM.contains(&name) {
            let end = option_end(args, index).min(args.len() - 1);
            out.extend(args[index..=end].iter().cloned());
            index = end + 1;
            continue;
        }
        let assign = |value: &str| -> String {
            let absolute = match resolved {
                Some((_, json, tilde)) => {
                    !value.is_empty()
                        && !(*json && value.trim_start().starts_with('{'))
                        && !(*tilde && value.starts_with('~'))
                }
                None => false,
            };
            if absolute && name == "--add-dir" {
                format!("{name}={}", crate::sandbox::worktree_add_dir(Path::new(value), cwd, Path::new(".")).display())
            } else if absolute {
                format!("{name}={}", resolve(cwd, value).display())
            } else {
                format!("{name}={value}")
            }
        };
        if let Some(value) = inline {
            out.push(assign(value));
            index += 1;
            continue;
        }
        match args.get(index + 1) {
            Some(next) if !is_option(next) => {
                out.push(assign(next));
                index += 1;
            }
            _ => {
                out.push(word.clone());
                index += 1;
                continue;
            }
        }
        if variadic {
            while let Some(next) = args.get(index + 1) {
                if is_option(next) {
                    break;
                }
                out.push(assign(next));
                index += 1;
            }
        }
        index += 1;
    }
    out
}

fn resolve(cwd: &Path, value: &str) -> PathBuf {
    let joined = cwd.join(value);
    let mut out = PathBuf::new();
    for part in joined.components() {
        match part {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn random_u32() -> u32 {
    use std::io::Read;
    let mut bytes = [0u8; 4];
    if std::fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .is_ok()
    {
        return u32::from_be_bytes(bytes);
    }
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0)
        .wrapping_mul(2_654_435_761)
}

fn tmux_launch_name() -> String {
    const FIRST: &[&str] = &["swift", "bright", "calm", "keen", "bold"];
    const SECOND: &[&str] = &["fox", "owl", "elm", "oak", "ray"];
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let first = FIRST[random_u32() as usize % FIRST.len()];
    let second = SECOND[random_u32() as usize % SECOND.len()];
    let tail: String = (0..4)
        .map(|_| DIGITS[random_u32() as usize % DIGITS.len()] as char)
        .collect();
    format!("{first}-{second}-{tail}")
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Forge {
    GitHub,
    GitLab,
    Unknown,
}

pub fn pull_request(name: &str) -> Option<(u64, Forge)> {
    let number = |text: &str| -> Option<u64> {
        let digits = text.trim_end_matches('/');
        (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
            .then(|| digits.parse().ok())
            .flatten()
    };
    if let Some(rest) = name.strip_prefix('#') {
        return number(rest).filter(|_| !rest.ends_with('/')).map(|n| (n, Forge::Unknown));
    }
    let lower = name.to_ascii_lowercase();
    let scheme = if lower.starts_with("https://") {
        8
    } else if lower.starts_with("http://") {
        7
    } else {
        return None;
    };
    let body = &name[scheme..];
    let body = body.split(['?', '#']).next().unwrap_or(body);
    let segments: Vec<&str> = body.trim_end_matches('/').split('/').collect();
    if segments.iter().any(|segment| segment.is_empty()) {
        return None;
    }
    if segments.len() == 5 && segments[3].eq_ignore_ascii_case("pull") {
        return number(segments[4]).map(|n| (n, Forge::GitHub));
    }
    // host / group… / repo / - / merge_requests / N
    if segments.len() >= 5 {
        let len = segments.len();
        if segments[len - 3] == "-" && segments[len - 2].eq_ignore_ascii_case("merge_requests") {
            return number(segments[len - 1]).map(|n| (n, Forge::GitLab));
        }
    }
    None
}

fn git(cwd: &Path) -> Command {
    let mut command = crate::platform::command("git");
    for (key, value) in crate::runtime_env::vars_os() {
        if key == "PATH" {
            command.env("PATH", crate::plugin_market::git_env::absolute_path(&value.to_string_lossy()));
        } else if key.to_string_lossy().starts_with("GIT_") {
            command.env_remove(key);
        }
    }
    command
        .env("GIT_TERMINAL_PROMPT", "0")
        .current_dir(cwd)
        .args(["-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=false"])
        .stdin(Stdio::null());
    command
}

pub(crate) struct LazyFetch {
    pub(crate) in_force: bool,
    promisors: Vec<String>,
    submodule: Option<String>,
}

pub(crate) fn lazy_fetch(root: &Path, worktree: Option<&Path>) -> LazyFetch {
    let off = LazyFetch { in_force: false, promisors: vec![], submodule: None };
    if !crate::config::growthbook_safe_gate("tengu_eager_balloon", true) {
        return off;
    }
    let git_dir = git_ok(root, &["rev-parse", "--absolute-git-dir"]).ok();
    let common = git_ok(root, &["rev-parse", "--path-format=absolute", "--git-common-dir"]).ok();
    let top = git_ok(root, &["rev-parse", "--show-toplevel"]).ok();
    let kind = match (&git_dir, &top) {
        (Some(dir), Some(top)) => {
            if Path::new(dir) == Path::new(top).join(".git") { "own" } else { "pointer" }
        }
        (None, _) if common.is_none() => "other",
        (None, _) => "pointer",
        (Some(_), None) => "other",
    };
    let common_text = common.clone().unwrap_or_default();
    let superproject = submodule_of(&common_text, kind);
    let submodule = superproject.as_ref().map(|_| if git_dir.is_some() { common_text.clone() } else { String::new() });
    let promisors = promisor_remotes(root);
    if promisors.is_empty() {
        return LazyFetch { in_force: true, promisors, submodule };
    }
    let superproject_dir = superproject.flatten();
    if !sandbox_could_write(root, worktree, superproject_dir.as_deref().map(Path::new)) {
        return off;
    }
    let own = main_repo_root(&std::env::current_dir().unwrap_or_default()).is_some_and(|main| crate::platform::canonicalize(root).map(|r| r == main).unwrap_or(false));
    if submodule.is_some() || !own {
        return LazyFetch { in_force: true, promisors: vec![], submodule };
    }
    LazyFetch { in_force: true, promisors, submodule: None }
}

fn submodule_of(common: &str, kind: &str) -> Option<Option<String>> {
    static UNDER_GIT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^(.*?)/\.git(?:/worktrees/[^/]+)?/modules/").expect("modules pattern"));
    static UNDER_BARE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^(.*?/[^/]+\.git)(?:/worktrees/[^/]+)?/modules/").expect("bare modules pattern"));
    static MODULES: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)/modules/").expect("modules"));
    let o = format!("{}/", common.split(['/', '\\']).filter(|s| !s.is_empty()).fold(String::new(), |acc, s| format!("{acc}/{s}")));
    if let Some(c) = UNDER_GIT.captures(&o) {
        let root = c.get(1).map_or("", |m| m.as_str());
        return Some(Some(if root.is_empty() { "/".to_string() } else { root.to_string() }));
    }
    if kind == "own" {
        return None;
    }
    if let Some(c) = UNDER_BARE.captures(&o) {
        return Some(c.get(1).map(|m| m.as_str().to_string()));
    }
    (kind == "pointer" && MODULES.is_match(&o)).then_some(None)
}

fn sandbox_could_write(root: &Path, worktree: Option<&Path>, superproject: Option<&Path>) -> bool {
    let policy = crate::sandbox::Policy::session();
    if policy.enabled && !policy.filesystem_disabled {
        return true;
    }
    let turns_on = |dir: &Path| {
        ["settings.json", "settings.local.json"].iter().any(|name| match std::fs::read_to_string(dir.join(".claude").join(name)) {
            Err(error) => error.kind() != std::io::ErrorKind::NotFound,
            Ok(text) => match serde_json::from_str::<serde_json::Value>(&text) {
                Err(_) => true,
                Ok(settings) => settings.pointer("/sandbox/enabled") == Some(&serde_json::Value::Bool(true)),
            },
        })
    };
    turns_on(root) || worktree.is_some_and(turns_on) || superproject.is_some_and(turns_on)
}

fn promisor_remotes(root: &Path) -> Vec<String> {
    let Ok(output) = crate::tools::worktree::git_output(git(root)
        .args(["config", "--includes", "--null", "--get-regexp", r"^(extensions\.partialclone|remote\..*\.(promisor|partialclonefilter))$"]))
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut extension: Option<String> = None;
    let mut remotes: Vec<String> = Vec::new();
    for entry in text.split('\0').filter(|entry| !entry.is_empty()) {
        let (key, value) = entry.split_once('\n').unwrap_or((entry, "true"));
        if key == "extensions.partialclone" {
            if !value.is_empty() {
                extension = Some(value.to_string());
            }
            continue;
        }
        let Some(rest) = key.strip_prefix("remote.") else { continue };
        let (name, filter) = match (rest.strip_suffix(".promisor"), rest.strip_suffix(".partialclonefilter")) {
            (Some(name), _) => (name, false),
            (None, Some(name)) => (name, true),
            (None, None) => continue,
        };
        if !remotes.iter().any(|known| known == name) && (filter || !matches!(value.to_lowercase().as_str(), "false" | "no" | "off" | "0" | "")) {
            remotes.push(name.to_string());
        }
    }
    if let Some(extension) = extension {
        remotes.retain(|remote| *remote != extension);
        remotes.push(extension);
    }
    remotes
}

pub(crate) const PREFETCH_MINUTES: u64 = 10;
pub(crate) const RESUME_PREFETCH_MINUTES: u64 = 2;
const EXTRA_FETCHES: usize = 2;
const LISTING_LIMIT: usize = 67_108_864;

fn plain_remote(name: &str) -> bool {
    static PLAIN: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._/@+-]*$").expect("remote name"));
    PLAIN.is_match(name)
}

fn shown_remote(name: &str) -> String {
    if plain_remote(name) {
        format!("\"{name}\"")
    } else {
        "(name not shown: it does not begin with a letter or digit, or has characters other than letters, digits and . _ / @ + -)".to_string()
    }
}

fn own_upload_pack(root: &Path, remote: &str) -> Option<String> {
    git_ok(root, &["config", "--local", "--get", &format!("remote.{remote}.uploadpack")]).ok().filter(|v| !v.trim().is_empty()).map(|v| format!("--upload-pack={}", v.trim()))
}

fn upload_pack_advice<'a>(root: &Path, remotes: &[String], unpinned: &'a str, pinned: &'a str, own: &'a str) -> &'a str {
    if !crate::config::growthbook_safe_gate("tengu_glowing_wave", true) {
        return unpinned;
    }
    if remotes.iter().any(|r| own_upload_pack(root, r).is_some()) { own } else { pinned }
}

fn missing_objects(root: &Path, commit: &str) -> Result<Vec<String>, String> {
    let output = crate::tools::worktree::git_output(git(root)
        .env("GIT_NO_LAZY_FETCH", "1")
        .args(["rev-list", "--objects", "--quiet", "--missing=print", "--no-walk", commit, "--"]))
        .map_err(|e| e.to_string())?;
    if output.stdout.len() > LISTING_LIMIT {
        return Err("more objects are missing than can be listed".into());
    }
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        crate::skills::debug_log_at("WARN", &format!("[worktree] could not list the missing objects of {commit}: {stderr}"));
        return Err(text_or_notice(stderr.trim(), "git's error"));
    }
    Ok(String::from_utf8_lossy(&output.stdout).lines().filter_map(|l| l.strip_prefix('?')).map(|l| l.split(' ').next().unwrap_or(l).to_string()).collect())
}

fn run_until(mut command: Command, input: String, deadline: std::time::Instant) -> (bool, String, bool) {
    use std::io::{Read, Write};
    let command = crate::sandbox::helper_env::launch(&mut command).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped());
    let Ok(mut child) = crate::platform::process_group(command).spawn() else { return (false, String::new(), false) };
    // The object list can fill a pipe before git starts reading it. Neither
    // direction may hold the thread that enforces the fetch deadline.
    let mut stdin = child.stdin.take().expect("piped stdin");
    let mut stderr = child.stderr.take().expect("piped stderr");
    let writer = std::thread::spawn(move || stdin.write_all(input.as_bytes()));
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stderr.read_to_string(&mut text);
        text
    });
    loop {
        match child.try_wait() {
            Ok(Some(status)) if reader.is_finished() && writer.is_finished() => {
                let written = matches!(writer.join(), Ok(Ok(())));
                return (written && status.success(), reader.join().unwrap_or_default(), false);
            }
            Ok(status) if std::time::Instant::now() >= deadline => {
                if status.is_none() {
                    let _ = crate::platform::kill_group(child.id(), crate::platform::SIGKILL);
                    let _ = child.kill();
                    let _ = child.wait();
                }
                return (false, String::new(), true);
            }
            Ok(_) => std::thread::sleep(std::time::Duration::from_millis(50)),
            Err(_) => return (false, String::new(), false),
        }
    }
}

impl LazyFetch {
    pub(crate) fn apply(&self, command: &mut Command) {
        if self.in_force {
            command.env("GIT_NO_LAZY_FETCH", "1").env("GIT_ALLOW_PROTOCOL", "/");
        }
    }

    pub(crate) fn prefetch(&self, root: &Path, commit: &str, minutes: u64) -> Option<String> {
        let first = self.promisors.first()?;
        let f: String = commit.chars().take(12).collect();
        let glowing = crate::config::growthbook_safe_gate("tengu_glowing_wave", true);
        let mut g: Vec<String> = self.promisors.iter().filter(|b| !b.starts_with('-') && git_ok(root, &["config", "--get", &format!("remote.{b}.url")]).is_ok_and(|u| !u.trim().is_empty())).cloned().collect();
        let h = !g.is_empty();
        let limit = g.len() + EXTRA_FETCHES;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(minutes * 60);
        let mut failure: Option<String> = None;
        let (mut b, mut r) = (0usize, 0usize);
        loop {
            let missing = match missing_objects(root, commit) {
                Ok(m) => m,
                Err(p) if p == "more objects are missing than can be listed" => {
                    let advice = upload_pack_advice(
                        root,
                        &self.promisors,
                        "Limit the worktree with the worktree.sparsePaths setting, or check that commit out once in the main checkout so git fetches them, then try again.",
                        "Limit the worktree with the worktree.sparsePaths setting, then try again.",
                        "Limit the worktree with the worktree.sparsePaths setting, then try again. Do not check the commit out in the main checkout first: git would start the upload-pack program that the repository's config file names.",
                    );
                    return Some(format!("This repository is a partial clone, and commit {f} needs more than about 1.5 million objects it does not have, too many to fetch before checking it out. {advice}"));
                }
                Err(p) => {
                    let check = if glowing { "Check that the repository is not damaged" } else { "Check the repository with \"git fsck\"" };
                    return Some(format!("This repository is a partial clone, and git could not list the objects needed for commit {f} ({p}), so none were fetched before the checkout. {check} and try again."));
                }
            };
            if missing.is_empty() {
                return None;
            }
            let objects = if missing.len() == 1 { "object".to_string() } else { format!("{} objects", missing.len()) };
            if !h {
                return Some(if plain_remote(first) {
                    let set = if glowing { "Set it in that config".to_string() } else { format!("Set it with \"git config remote.{first}.url <url>\"") };
                    format!("This repository is a partial clone, but its promisor remote \"{first}\" has no URL in the repository's git config (remote.{first}.url is not set), so the {objects} needed for commit {f} could not be fetched. {set} and try again.")
                } else {
                    format!("This repository is a partial clone, but its promisor remote {} cannot be fetched from safely (its name begins with \"-\", which git would read as an option, or it has no URL in the repository's git config), so the {objects} needed for commit {f} could not be fetched. Look through the [remote \"\u{2026}\"] sections and the extensions.partialclone line in that config, and in any file it includes, for a remote you did not set up; correct or remove it, then try again.", shown_remote(first))
                });
            }
            let now = std::time::Instant::now();
            if g.is_empty() || b == limit || now >= deadline {
                return Some(failure.unwrap_or_else(|| {
                    let fetches = if b == 1 { "1 fetch".to_string() } else { format!("{b} fetches") };
                    let out_of_time = if now >= deadline { format!(" and {minutes} minutes") } else { String::new() };
                    let advice = if glowing { "Check that each promisor remote is reachable and holds these objects, then try again." } else { "Run \"git fetch <remote>\" for each promisor remote to see which one is failing, then try again." };
                    format!("This repository is a partial clone, and its promisor remotes had still not delivered every object needed for commit {f} after {fetches}{out_of_time}. {advice}")
                }));
            }
            let d = g[r % g.len()].clone();
            crate::skills::debug_log_line(&format!("[worktree] partial clone: fetching {} missing object(s) for {f} from {} before materializing", missing.len(), shown_remote(&d)));
            let mut fetch = git(root);
            fetch.args(["-c", "core.alternateRefsCommand=f() { git --git-dir=\"$1\" for-each-ref --format='%(objectname)'; }; f", "-c", "fetch.negotiationAlgorithm=noop"]);
            if glowing {
                fetch.args(["-c", "fetch.writeCommitGraph=false"]).env("GIT_NO_LAZY_FETCH", "1");
            }
            let upload_pack = if glowing { None } else { own_upload_pack(root, &d) }.unwrap_or_else(|| "--upload-pack=git-upload-pack".to_string());
            fetch.args(["fetch", &upload_pack, "--no-tags", "--no-write-fetch-head", "--recurse-submodules=no", "--filter=blob:none", "--stdin", &d]);
            let (ok, stderr, timed_out) = run_until(fetch, format!("{}\n", missing.join("\n")), deadline);
            b += 1;
            if ok {
                r += 1;
                continue;
            }
            let said = stderr.split_whitespace().collect::<Vec<_>>().join(" ");
            crate::skills::debug_log_at("WARN", &format!("[worktree] explicit fetch from {} failed: {said}", shown_remote(&d)));
            let y = if timed_out { format!("The fetches ran out of their shared {minutes}-minute budget.") } else { format!("git said: {}", text_or_notice(&said, "git's error")) };
            let reachable = if plain_remote(&d) { format!("Check that the remote is reachable (for example \"git fetch {d}\") and try again.") } else { "Check that the remote is reachable (run \"git remote -v\" to see which remotes are configured) and try again.".to_string() };
            let advice = upload_pack_advice(
                root,
                std::slice::from_ref(&d),
                &reachable,
                "Check that the remote is reachable and try again.",
                "The repository's config file names its own upload-pack program (a remote.<name>.uploadpack line), and Claude Code ran git's own instead. If you did not set that program, remove the line and try again. If you did, fetch the objects yourself and try again.",
            );
            let objects = if missing.len() == 1 { "an object".to_string() } else { format!("{} objects", missing.len()) };
            failure = Some(format!("This repository is a partial clone, and {objects} needed for commit {f} could not be fetched from its promisor remote {} before checking it out (Claude Code checks worktrees out with git's on-demand fetching switched off). {advice} {y}", shown_remote(&d)));
            g.retain(|x| *x != d);
            b -= 1;
        }
    }

    pub(crate) fn hint(&self, stderr: &str, base: &str) -> String {
        static NEEDED: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(r"lazy fetching disabled|could not fetch [0-9a-f]+ from promisor remote|transport '[^']*' not allowed").expect("lazy fetch pattern")
        });
        if !NEEDED.is_match(stderr) {
            return String::new();
        }
        let commit = if base.is_empty() { "<the base commit>".to_string() } else { base.chars().take(12).collect() };
        if let Some(folder) = &self.submodule {
            let named = if folder.is_empty() { " (the folder its \".git\" file points to)".to_string() } else { format!(", \"{}\",", path_or_notice(folder)) };
            return format!("\nThis checkout ran with git's on-demand fetching switched off, and git needed an object this repository does not have. This repository is a git submodule, and its git folder{named} is kept inside the superproject's git folder, where commands running in the Bash sandbox can write. Because any git command run in the submodule follows what that folder holds, Claude Code fetched nothing ahead of time and cannot safely suggest a command to run there; while a sandboxed session that can write there is still running, the folder cannot be trusted at all. Once no such session is running, look through that folder for settings that should not be there \u{2014} for example, in \"config\" (and \"config.worktree\", if present) a changed remote address, an upload-pack or ssh command, or an include line; a file named \"commondir\"; scripts in \"hooks\" that you did not install; or any other setting you did not make \u{2014} and remove those. Then fetch the missing objects for commit {commit} in the submodule yourself and try again.");
        }
        if crate::config::growthbook_safe_gate("tengu_glowing_wave", true) {
            format!("\nThis checkout ran with git's on-demand fetching switched off, and git needed an object this repository does not have. If the repository is a partial clone, fetch the missing objects for commit {commit} in its main checkout yourself and try again. If it is not a partial clone, it may be damaged: check it, then try again.")
        } else {
            format!("\nThis checkout ran with git's on-demand fetching switched off, and git needed an object this repository does not have. If the repository is a partial clone, run \"git archive -o objects.tar {commit}\" (git fetches the commit's missing files \u{2014} in a sparse checkout, the whole tree's; delete objects.tar afterwards) in its main checkout and try again; otherwise check it with \"git fsck\".")
        }
    }
}

fn git_ok(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let output = crate::tools::worktree::git_output(git(cwd).args(args)).map_err(|e| e.to_string())?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim_end().to_string())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

pub fn main_repo_root(cwd: &Path) -> Option<PathBuf> {
    let common = git_ok(cwd, &["rev-parse", "--path-format=absolute", "--git-common-dir"]).ok()?;
    let common = PathBuf::from(common);
    let root = if common.file_name().is_some_and(|name| name == ".git") {
        common.parent()?.to_path_buf()
    } else {
        PathBuf::from(git_ok(cwd, &["rev-parse", "--show-toplevel"]).ok()?)
    };
    Some(crate::platform::canonicalize(&root).unwrap_or(root))
}

/// The repository that a worktree at or for `target` comes from, when it is
/// another repository than the session's own (such as a submodule) and
/// nothing trusts it: no saved Yes covers it and no folder in `named` (the
/// ones named with --add-dir) holds it.
pub(crate) fn untrusted_repository(session_root: &Path, target: &Path, named: &[PathBuf]) -> Option<PathBuf> {
    if crate::env_registry::env_bool("CLAUDE_CODE_SANDBOXED") {
        return None;
    }
    let real = |dir: &Path| crate::platform::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let target = real(target);
    if crate::config::trust_key(&target) == crate::config::trust_key(&real(session_root))
        || crate::config::persisted_project_trust(&target)
    {
        return None;
    }
    let repository = main_repo_root(&target)?;
    (!named.iter().any(|dir| repository.starts_with(real(dir)))).then_some(repository)
}

fn worktrees_dir(root: &Path) -> PathBuf {
    root.join(".claude").join("worktrees")
}

pub(crate) fn worktree_path(root: &Path, slug: &str) -> PathBuf {
    worktrees_dir(root).join(slug.replace('/', "+"))
}

pub fn worktree_branch(slug: &str) -> String {
    format!("worktree-{}", slug.replace('/', "+"))
}

fn refuse_links(root: &Path, path: &Path) -> Result<(), String> {
    for candidate in [root.join(".claude"), worktrees_dir(root), path.to_path_buf()] {
        let relative = candidate.strip_prefix(root).unwrap_or(&candidate).display().to_string();
        match std::fs::symlink_metadata(&candidate) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(format!(
                    "Cannot create worktree: {relative} in the repository is a symlink. A repository-committed symlink at .claude, .claude/worktrees, or .claude/worktrees/<name> could redirect worktree creation outside the repository. Remove the symlink and retry."
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                let code = crate::platform::errno(&error).map(|code| format!(" ({})", errno_name(code))).unwrap_or_default();
                return Err(format!(
                    "Cannot create worktree: failed to lstat {relative} in the repository: it could not be read{code}"
                ));
            }
        }
    }
    Ok(())
}

fn errno_name(code: i32) -> &'static str {
    match code {
        libc::EACCES => "EACCES",
        libc::EPERM => "EPERM",
        libc::ENOTDIR => "ENOTDIR",
        libc::ELOOP => "ELOOP",
        _ => "EIO",
    }
}

fn registered(root: &Path, path: &Path) -> bool {
    let Ok(list) = git_ok(root, &["worktree", "list", "--porcelain"]) else {
        return false;
    };
    let wanted = crate::platform::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    list.lines()
        .filter_map(|line| line.strip_prefix("worktree "))
        .any(|entry| {
            let entry = PathBuf::from(entry);
            crate::platform::canonicalize(&entry).unwrap_or(entry) == wanted
        })
}

fn default_branch(root: &Path) -> String {
    if let Ok(target) = git_ok(root, &["symbolic-ref", "-q", "refs/remotes/origin/HEAD"]) {
        if let Some(branch) = target.strip_prefix("refs/remotes/origin/") {
            if ref_sha(root, &format!("refs/remotes/origin/{branch}")).is_some() {
                return branch.to_string();
            }
        }
    }
    for branch in ["main", "master"] {
        if ref_sha(root, &format!("refs/remotes/origin/{branch}")).is_some() {
            return branch.to_string();
        }
    }
    "main".to_string()
}

fn ref_sha(root: &Path, reference: &str) -> Option<String> {
    git_ok(root, &["rev-parse", "--verify", "--quiet", &format!("{reference}^{{commit}}")])
        .ok()
        .filter(|sha| !sha.is_empty())
}

struct Fetched {
    ok: bool,
    stderr: String,
    code: Option<i32>,
    timed_out: bool,
}

fn fetch_full(root: &Path, refspec: &str, timeout: Option<std::time::Duration>) -> Fetched {
    let failed = |stderr: String| Fetched { ok: false, stderr, code: None, timed_out: false };
    let mut command = git(root);
    command
        .env("LC_ALL", "C")
        .args(["fetch", "--upload-pack=git-upload-pack", "origin", refspec])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let limit = timeout.unwrap_or(std::time::Duration::from_secs(120));
    match crate::plugin_market::git_env::run_with_timeout(crate::sandbox::helper_env::launch(&mut command), Some(limit)) {
        Ok(run) => Fetched {
            ok: !run.timed_out && run.output.status.success(),
            stderr: String::from_utf8_lossy(&run.output.stderr).to_string(),
            code: run.output.status.code(),
            timed_out: run.timed_out,
        },
        Err(error) => failed(error.to_string()),
    }
}

fn fetch(root: &Path, refspec: &str, timeout: Option<std::time::Duration>) -> Result<String, String> {
    let fetched = fetch_full(root, refspec, timeout);
    if fetched.ok {
        Ok(fetched.stderr)
    } else if fetched.timed_out {
        Err(format!("the fetch of {refspec} timed out"))
    } else {
        Err(fetched.stderr)
    }
}

fn without_progress(text: &str) -> String {
    text.lines()
        .filter_map(|line| {
            if !line.contains('\r') {
                return Some(line.to_string());
            }
            line.split('\r').filter(|part| !part.is_empty()).last().map(str::to_string)
        })
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

enum Recorded {
    Sha(String),
    Absent,
    Unknown,
}

fn fetch_head_record(git_dir: &Path, refspec: &str, url: &str) -> Recorded {
    let Ok(text) = std::fs::read_to_string(git_dir.join("FETCH_HEAD")) else {
        return Recorded::Unknown;
    };
    let exact = format!("'{refspec}' of {url}");
    let lookalikes = [
        format!("'refs/{refspec}' of {url}"),
        format!("tag '{refspec}' of {url}"),
        format!("branch '{refspec}' of {url}"),
        format!("remote-tracking branch '{refspec}' of {url}"),
        format!("remote-tracking branch '{refspec}/HEAD' of {url}"),
    ];
    let mut found: Option<String> = None;
    let mut lookalike = false;
    for line in text.split('\n').map(|line| line.trim_end_matches('\r')) {
        let mut fields = line.split('\t');
        let sha = fields.next().unwrap_or("");
        let what = fields.nth(1).unwrap_or("");
        let valid = (sha.len() == 40 || sha.len() == 64) && sha.bytes().all(|b| b.is_ascii_hexdigit());
        if !valid {
            continue;
        }
        if what == exact {
            if found.as_deref().is_some_and(|seen| seen != sha) {
                return Recorded::Unknown;
            }
            found = Some(sha.to_string());
        } else if lookalikes.iter().any(|candidate| candidate == what) {
            lookalike = true;
        }
    }
    match found {
        Some(sha) => Recorded::Sha(sha),
        None if lookalike => Recorded::Absent,
        None => Recorded::Unknown,
    }
}

struct Base {
    sha: String,
    label: String,
}

fn local_head(root: &Path) -> Result<Base, String> {
    let sha = ref_sha(root, "HEAD").ok_or_else(|| "Failed to resolve base branch \"HEAD\"".to_string())?;
    Ok(Base { label: sha.clone(), sha })
}

fn branch_base(root: &Path) -> Result<Base, String> {
    if base_ref_is_head(root) {
        return local_head(root);
    }
    fresh_base(root)
}

fn fresh_base(root: &Path) -> Result<Base, String> {
    let branch = default_branch(root);
    let branch = if branch.starts_with('-') { "HEAD".to_string() } else { branch };
    let tracking = format!("refs/remotes/origin/{branch}");
    let label = format!("origin/{branch}");
    if let Some(sha) = ref_sha(root, &tracking) {
        let git_dir = git_ok(root, &["rev-parse", "--path-format=absolute", "--git-dir"]).map(PathBuf::from);
        let stale = git_dir
            .ok()
            .and_then(|dir| std::fs::metadata(dir.join("FETCH_HEAD")).ok())
            .and_then(|meta| meta.modified().ok())
            .and_then(|at| at.elapsed().ok())
            .map(|age| age.as_millis() > 86_400_000)
            .unwrap_or(true);
        if stale {
            let _ = fetch(root, &branch, Some(std::time::Duration::from_millis(5000)));
            if let Some(fresh) = ref_sha(root, &tracking) {
                return Ok(Base { sha: fresh, label });
            }
        }
        return Ok(Base { sha, label });
    }
    if fetch(root, &branch, None).is_ok() {
        let sha = ref_sha(root, &tracking)
            .ok_or_else(|| format!("Failed to resolve base branch \"{label}\""))?;
        return Ok(Base { sha, label });
    }
    local_head(root)
}

fn origin_forge(root: &Path) -> Option<Forge> {
    let url = git_ok(root, &["remote", "get-url", "origin"]).ok()?.to_ascii_lowercase();
    if url.contains("github.com") {
        Some(Forge::GitHub)
    } else if url.contains("gitlab.com") {
        Some(Forge::GitLab)
    } else {
        None
    }
}

fn pull_request_base(root: &Path, number: u64, forge: Forge) -> Result<Base, String> {
    let pull = format!("refs/pull/{number}/head");
    let merge = format!("refs/merge-requests/{number}/head");
    let preferred: Option<&String> = match forge {
        Forge::GitHub => Some(&pull),
        Forge::GitLab => Some(&merge),
        Forge::Unknown => None,
    };
    let candidates: Vec<&String> = match origin_forge(root) {
        Some(Forge::GitHub) => vec![&pull],
        Some(Forge::GitLab) => vec![&merge],
        _ if preferred == Some(&merge) => vec![&merge, &pull],
        _ => vec![&pull, &merge],
    };
    let preferred = match origin_forge(root) {
        Some(Forge::GitHub) | Some(Forge::GitLab) => None,
        _ => preferred,
    };
    let git_dir = git_ok(root, &["rev-parse", "--path-format=absolute", "--git-dir"])
        .map(PathBuf::from)
        .unwrap_or_else(|_| root.join(".git"));
    let mut found: Vec<(&String, String)> = Vec::new();
    let mut unchecked: Option<(&String, String)> = None;
    let mut fetch_failed = true;
    let mut reason = String::new();
    for refspec in &candidates {
        let fetched = fetch_full(root, refspec, Some(std::time::Duration::from_millis(120_000)));
        if fetched.ok {
            let url = fetched
                .stderr
                .split('\n')
                .find_map(|line| line.strip_prefix("From "))
                .map(|url| url.trim_end_matches('\r').to_string());
            let record = url.as_deref().map(|url| fetch_head_record(&git_dir, refspec, url));
            if let Some(Recorded::Sha(sha)) = record {
                found.push((refspec, sha));
                continue;
            }
            if preferred.is_none() || preferred == Some(*refspec) || reason.is_empty() {
                fetch_failed = false;
                reason = match (&record, &url) {
                    (Some(Recorded::Absent), _) => format!(
                        "origin has no ref {refspec}; a branch, tag or other ref named like it was fetched instead, which is not pull or merge request #{number}. Check the number, and that origin is the repository #{number} belongs to; if both are right, that ref has to be deleted from origin first."
                    ),
                    (_, None) => format!(
                        "the fetch of {refspec} succeeded, but git did not print the \"From <url>\" line that says where it fetched from, so the result could not be checked. Run the command again."
                    ),
                    (_, Some(url)) => format!(
                        "the fetch succeeded, but FETCH_HEAD does not record {refspec} from {url}, most likely because another git fetch in this repository overwrote it at the same moment. Run the command again."
                    ),
                };
            }
            if !matches!(record, Some(Recorded::Absent)) && unchecked.is_none() {
                let why = if url.is_none() { "git did not print where it fetched from" } else { "FETCH_HEAD did not record that fetch" };
                unchecked = Some((refspec, why.to_string()));
            }
            continue;
        }
        if reason.is_empty() {
            reason = if fetched.timed_out { format!("the fetch of {refspec} timed out") } else { fetched.stderr.clone() };
        }
        let missing = fetched.stderr.lines().any(|line| line.to_ascii_lowercase().starts_with("fatal: couldn't find remote ref "));
        if unchecked.is_none() && !missing {
            let cleaned = without_progress(&fetched.stderr);
            let lines: Vec<&str> = cleaned.split('\n').filter(|line| !line.is_empty()).collect();
            let line = lines
                .iter()
                .find(|line| {
                    let lower = line.to_ascii_lowercase();
                    lower.starts_with("fatal:") || lower.starts_with("error:")
                })
                .or(lines.last())
                .copied()
                .unwrap_or("");
            let line = ["fatal:", "error:", "warning:"]
                .iter()
                .find_map(|prefix| {
                    (line.len() >= prefix.len() && line[..prefix.len()].eq_ignore_ascii_case(prefix))
                        .then(|| line[prefix.len()..].trim_start())
                })
                .unwrap_or(line);
            let why = if fetched.timed_out {
                "that fetch timed out".to_string()
            } else if !line.is_empty() {
                format!("that fetch failed: {line}")
            } else {
                format!("that fetch failed with exit status {}", fetched.code.unwrap_or(1))
            };
            unchecked = Some((refspec, why));
        }
    }
    let mut chosen = found.first().cloned();
    if let Some((refspec, _)) = &chosen {
        if preferred.is_some_and(|preferred| preferred != *refspec) {
            chosen = None;
        } else if found.get(1).is_some_and(|(_, sha)| *sha != found[0].1) {
            fetch_failed = false;
            reason = format!(
                "origin has both {} and {}, at different commits. GitHub and GitHub-compatible servers create only refs/pull/{number}/head and GitLab only refs/merge-requests/{number}/head, so the other one was pushed to origin, or copied there from another server, and could be mistaken for #{number}. Delete from origin the ref your server does not create, then retry.",
                found[0].0, found[1].0
            );
            chosen = None;
        } else if let Some((other, why)) = &unchecked {
            fetch_failed = false;
            reason = format!(
                "fetched {refspec}, but could not check whether origin also has {other} ({why}). Because origin was not recognised as github.com or gitlab.com, both refs are checked before either is used, so that a pushed look-alike cannot be mistaken for #{number}. Retry."
            );
            chosen = None;
        }
    }
    if let Some((_, sha)) = chosen {
        return Ok(Base { label: sha.clone(), sha });
    }
    let reason = without_progress(reason.trim());
    let reason = if reason.is_empty() {
        "it may not exist, the fetch may have timed out, or the repository may not have a remote named \"origin\"".to_string()
    } else {
        reason
    };
    Err(if fetch_failed {
        format!("Failed to fetch PR/MR #{number}: {reason}")
    } else {
        format!("Cannot use PR/MR #{number}: {reason}")
    })
}

pub struct Created {
    pub path: PathBuf,
    pub branch: String,
    pub head: String,
    pub label: String,
    pub existed: bool,
}

#[derive(Clone, Copy)]
pub(crate) enum BaseFrom<'a> {
    Settings,
    Head(&'a Path),
    Fresh,
}

pub fn create(root: &Path, slug: &str, pr: Option<(u64, Forge)>) -> Result<Created, String> {
    create_based(root, slug, pr, BaseFrom::Settings)
}

pub(crate) fn create_based(root: &Path, slug: &str, pr: Option<(u64, Forge)>, from: BaseFrom<'_>) -> Result<Created, String> {
    let path = worktree_path(root, slug);
    let branch = worktree_branch(slug);
    refuse_links(root, &path)?;
    if registered(root, &path) {
        let head = git_ok(&path, &["rev-parse", "HEAD"]).unwrap_or_default();
        let recorded = recorded_base(&path);
        touch(&path);
        let head_requested = pr.is_none() && match from {
            BaseFrom::Settings => base_ref_is_head(root),
            BaseFrom::Head(_) => true,
            BaseFrom::Fresh => false,
        };
        if pr.is_none() && !head_requested {
            if let Some(fresh) = refresh(root, &path, &branch, &head, recorded.as_deref()) {
                return Ok(Created { label: fresh.clone(), head: fresh, path, branch, existed: true });
            }
        }
        let head = recorded.unwrap_or(head);
        return Ok(Created { label: head.clone(), head, path, branch, existed: true });
    }
    heal_orphan(root, &path, &branch)?;
    let base = match (pr, from) {
        (Some((number, forge)), _) => pull_request_base(root, number, forge)?,
        (None, BaseFrom::Settings) => branch_base(root)?,
        (None, BaseFrom::Head(folder)) => local_head(folder)?,
        (None, BaseFrom::Fresh) => fresh_base(root)?,
    };
    std::fs::create_dir_all(worktrees_dir(root)).map_err(|e| e.to_string())?;
    refuse_links(root, &path)?;
    let sparse = sparse_paths(root);
    let lazy = lazy_fetch(root, None);
    let mut add = git(root);
    lazy.apply(&mut add);
    let prefetch_failure = lazy.prefetch(root, &base.sha, PREFETCH_MINUTES);
    // Filter drivers named in the repository's config would run during the
    // checkout; neutralize every one git would load.
    if let Ok(filters) = git_ok(root, &["config", "--name-only", "--get-regexp", r"^filter\..*\.(smudge|process|required)$"]) {
        for key in filters.lines().filter(|key| !key.is_empty()) {
            let value = if key.ends_with(".required") { "false" } else { "" };
            add.arg("-c").arg(format!("{key}={value}"));
        }
    }
    if git_ok(root, &["config", "--get-all", "checkout.workers"]).is_err() {
        let workers = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).clamp(1, 16);
        add.arg("-c").arg(format!("checkout.workers={workers}"));
    }
    let mut worktree_add = vec!["worktree", "add"];
    if !sparse.is_empty() {
        worktree_add.push("--no-checkout");
    }
    worktree_add.extend(["--no-track", "-B", &branch]);
    let output = crate::tools::worktree::git_output(add
        .env("LC_ALL", "C")
        .args(&worktree_add)
        .arg(&path)
        .arg(format!("{}^{{commit}}", base.sha)))
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if stderr.contains("is already checked out") || stderr.contains("is already used by worktree") {
            return Err(format!(
                "branch \"{branch}\" for worktree \"{slug}\" is already checked out elsewhere in this repository. Pass a different --worktree name."
            ));
        }
        let first = stderr.lines().find(|line| line.starts_with("fatal:")).unwrap_or("");
        if first.contains("already exists") {
            return Err(format!(
                "worktree \"{slug}\" already exists at {} but cannot be reused ({}). Remove that directory (with `git worktree remove` if it's a registered worktree, or by deleting it if it's a stray directory) or pass a different --worktree name.",
                path_or_notice(&path.to_string_lossy()),
                text_or_notice(&stderr, "git's error")
            ));
        }
        let hint = match &prefetch_failure {
            Some(failure) => format!("\n{failure}"),
            None if lazy.in_force => lazy.hint(&stderr, &base.sha),
            None => String::new(),
        };
        return Err(format!("Failed to create worktree: {}{hint}", text_or_notice(&stderr, "git's error")));
    }
    // The checkout must sit where it was asked for: a link swapped in while
    // git ran would have sent it elsewhere.
    let expected = crate::platform::canonicalize(root)
        .map(|real| worktrees_dir(&real).join(path.file_name().unwrap_or_default()))
        .unwrap_or_else(|_| path.clone());
    match crate::platform::canonicalize(&path) {
        Ok(real) if real == expected => {}
        Ok(real) => {
            return Err(format!(
                "Cannot create worktree: {} resolved to {}, which is not the expected worktree location {}.",
                path_or_notice(&path.to_string_lossy()),
                resolved_location(&real, &crate::platform::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())),
                path_or_notice(&expected.to_string_lossy())
            ));
        }
        Err(error) => {
            return Err(format!(
                "Cannot create worktree: failed to verify containment of {}: {}.",
                path_or_notice(&path.to_string_lossy()),
                if holds_hidden(&error.to_string()) { "it could not be resolved".to_string() } else { error.to_string() }
            ));
        }
    }
    if !sparse.is_empty() {
        sparse_checkout(root, &path, &sparse, lazy.in_force.then_some((&lazy, base.sha.as_str())))?;
    }
    record_base(&path, &base.sha);
    post_create(root, &path);
    Ok(Created { path, branch, head: base.sha, label: base.label, existed: false })
}

fn git_said(stderr: &str) -> String {
    let flat: String = stderr.split_whitespace().collect::<Vec<_>>().join(" ").replace(['"', '\u{2bb}', '\u{2bc}'], "'");
    if flat.is_empty() {
        return "nothing".into();
    }
    let chars: Vec<char> = flat.chars().collect();
    let shown = if chars.len() > 180 {
        format!("{}\u{2026}{}", chars[..60].iter().collect::<String>(), chars[chars.len() - 120..].iter().collect::<String>())
    } else {
        flat
    };
    format!("\u{201c}{shown}\u{201d}")
}

fn heal_orphan(root: &Path, path: &Path, branch: &str) -> Result<(), String> {
    let dot_git = path.join(".git");
    if std::fs::symlink_metadata(&dot_git).map_or(true, |metadata| !metadata.is_file()) {
        return Ok(());
    }
    let Some(gitdir) = std::fs::read_to_string(&dot_git).ok().and_then(|text| text.trim().strip_prefix("gitdir:").map(|dir| path.join(dir.trim()))) else {
        return Ok(());
    };
    match std::fs::metadata(&gitdir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        _ => return Ok(()),
    }
    let shown = path_or_notice(&path.to_string_lossy());
    if let Ok(common) = git_ok(root, &["rev-parse", "--path-format=absolute", "--git-common-dir"]) {
        let common = PathBuf::from(common);
        let parent = lexical(gitdir.parent().unwrap_or(&gitdir));
        let real = crate::platform::canonicalize(&common).ok().map(|real| real.join("worktrees"));
        if parent != lexical(&common.join("worktrees")) && Some(&parent) != real.as_ref() {
            return Err(format!("The folder {shown} is a leftover worktree whose .git file points to another location, so it was left as is. Remove it if it has no work to keep, or choose a different worktree name."));
        }
    }
    let run = |args: &[&str]| crate::tools::worktree::git_output(git(root).args(args));
    let remotes = match run(&["remote"]) {
        Ok(output) if output.status.success() => String::from_utf8_lossy(&output.stdout).trim().to_string(),
        Ok(output) => return Err(format!("Orphaned worktree dir at {shown} but `git remote` failed (git said {}) \u{2014} refusing to self-heal. Remove {shown} manually if it has no work to keep.", git_said(&String::from_utf8_lossy(&output.stderr)))),
        Err(error) => return Err(format!("Orphaned worktree dir at {shown} but `git remote` failed (git said {}) \u{2014} refusing to self-heal. Remove {shown} manually if it has no work to keep.", git_said(&error.to_string()))),
    };
    let verify = run(&["rev-parse", "--verify", "--quiet", branch]).map_err(|error| error.to_string());
    let branch_exists = match &verify {
        Ok(output) if output.status.success() => true,
        Ok(output) if output.stderr.iter().all(u8::is_ascii_whitespace) => false,
        Ok(output) => return Err(format!("Orphaned worktree dir at {shown} but rev-parse on {branch} failed (git said {}) \u{2014} refusing to self-heal. Remove {shown} manually if it has no work to keep.", git_said(&String::from_utf8_lossy(&output.stderr)))),
        Err(error) => return Err(format!("Orphaned worktree dir at {shown} but rev-parse on {branch} failed (git said {}) \u{2014} refusing to self-heal. Remove {shown} manually if it has no work to keep.", git_said(error))),
    };
    if !remotes.is_empty() && branch_exists {
        match run(&["rev-list", "--max-count=1", branch, "--not", "--remotes", "--"]) {
            Ok(output) if output.status.success() => {
                if !String::from_utf8_lossy(&output.stdout).trim().is_empty() {
                    return Err(format!("Orphaned worktree dir at {shown} but branch {branch} has unpushed commits \u{2014} refusing to self-heal. Push or delete the branch, then retry."));
                }
            }
            Ok(output) => return Err(format!("Orphaned worktree dir at {shown} but rev-list on {branch} failed (git said {}) \u{2014} refusing to self-heal. Remove {shown} manually if it has no work to keep.", git_said(&String::from_utf8_lossy(&output.stderr)))),
            Err(error) => return Err(format!("Orphaned worktree dir at {shown} but rev-list on {branch} failed (git said {}) \u{2014} refusing to self-heal. Remove {shown} manually if it has no work to keep.", git_said(&error.to_string()))),
        }
    }
    refuse_links(root, path)?;
    std::fs::remove_dir_all(path).map_err(|error| {
        let code = crate::platform::errno(&error).map(|_| format!(" ({})", crate::node_path::error_code(&error))).unwrap_or_default();
        format!("Cannot self-heal orphaned worktree at {shown}: it could not be removed{code}. Remove manually to proceed.")
    })?;
    crate::skills::debug_log_line(&format!("[worktree] removed orphaned worktree directory at {}", path.display()));
    Ok(())
}

fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn resolved_location(real: &Path, anchor: &Path) -> String {
    let relative = pathdiff_relative(anchor, real);
    let plain = |part: &str| !part.is_empty() && part.chars().all(|c| c.is_ascii_alphanumeric() || "._+-".contains(c));
    if relative == ".." || relative.starts_with("../") || Path::new(&relative).is_absolute() {
        "a location outside the repository (not shown)".to_string()
    } else if relative.is_empty() || relative.split('/').all(plain) {
        path_or_notice(&real.to_string_lossy())
    } else {
        "a location inside the repository (not shown)".to_string()
    }
}

fn pathdiff_relative(from: &Path, to: &Path) -> String {
    let from: Vec<_> = from.components().collect();
    let to_parts: Vec<_> = to.components().collect();
    let common = from.iter().zip(&to_parts).take_while(|(a, b)| a == b).count();
    let mut parts: Vec<String> = vec!["..".to_string(); from.len() - common];
    parts.extend(to_parts[common..].iter().map(|c| c.as_os_str().to_string_lossy().into_owned()));
    parts.join("/")
}

fn base_ref_is_head(root: &Path) -> bool {
    crate::config::load_settings(root, None, None, false)
        .merged
        .extra
        .get("worktree")
        .and_then(|value| value.get("baseRef"))
        .and_then(serde_json::Value::as_str)
        == Some("head")
}

fn sparse_paths(root: &Path) -> Vec<String> {
    crate::config::load_settings(root, None, None, false)
        .merged
        .extra
        .get("worktree")
        .and_then(|value| value.get("sparsePaths"))
        .and_then(serde_json::Value::as_array)
        .map(|items| items.iter().filter_map(|item| item.as_str().map(str::to_string)).collect())
        .unwrap_or_default()
}

const WORKTREE_CONFIG_MARKER: &str = "claude.enabledWorktreeConfigExtension";

fn sparse_checkout(root: &Path, path: &Path, paths: &[String], no_lazy_fetch: Option<(&LazyFetch, &str)>) -> Result<(), String> {
    let undo = |message: String| -> Result<(), String> {
        let _ = git_ok(root, &["worktree", "remove", "--force", &path.to_string_lossy()]);
        restore_worktree_config(root);
        Err(message)
    };
    let configured = crate::tools::worktree::git_output(git(root)
        .args(["config", "--local", "--get", "extensions.worktreeConfig"]))
        .ok()
        .and_then(|output| output.status.code());
    if configured == Some(1) {
        let _ = git_ok(root, &["config", "--local", WORKTREE_CONFIG_MARKER, "true"]);
    }
    let output = crate::tools::worktree::git_output(git(path)
        .args(["sparse-checkout", "set", "--cone", "--"])
        .args(paths))
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        let stderr = without_progress(&String::from_utf8_lossy(&output.stderr));
        return undo(format!("Failed to configure sparse-checkout: {}", text_or_notice(&stderr, "the error")));
    }
    let mut checkout = git(path);
    if let Some((lazy, _)) = no_lazy_fetch {
        lazy.apply(&mut checkout);
        checkout.env("LC_ALL", "C");
    }
    if git_ok(path, &["config", "--get-all", "checkout.workers"]).is_err() {
        let workers = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).clamp(1, 16);
        checkout.arg("-c").arg(format!("checkout.workers={workers}"));
    }
    let output = crate::tools::worktree::git_output(checkout
        .args(["checkout", "--no-recurse-submodules", "HEAD"]))
        .map_err(|e| e.to_string())?;
    let raw = String::from_utf8_lossy(&output.stderr);
    // A checkout that could not fetch an object can still exit 0, having
    // left that file out.
    let hint = no_lazy_fetch.map(|(lazy, base)| lazy.hint(&raw, base)).unwrap_or_default();
    if !output.status.success() {
        let stderr = without_progress(&raw);
        return undo(format!("Failed to checkout sparse worktree: {}{hint}", text_or_notice(&stderr, "the error")));
    }
    if !hint.is_empty() {
        return undo(format!("Failed to checkout sparse worktree: git left out files whose contents it could not read, so the new worktree was removed.{hint}"));
    }
    Ok(())
}

fn restore_worktree_config(root: &Path) {
    if git_ok(root, &["config", "--local", "--get", WORKTREE_CONFIG_MARKER]).is_err() {
        return;
    }
    let common = git_ok(root, &["rev-parse", "--path-format=absolute", "--git-common-dir"]).map(PathBuf::from);
    if let Ok(common) = &common {
        if std::fs::metadata(common.join("config.worktree")).is_ok_and(|meta| meta.len() > 0) {
            return;
        }
    }
    let Ok(list) = git_ok(root, &["worktree", "list", "--porcelain"]) else {
        return;
    };
    let mut live = 0;
    let mut entry: Option<(PathBuf, Option<String>)> = None;
    let mut count = |entry: Option<(PathBuf, Option<String>)>| {
        if let Some((path, lock)) = entry {
            let gone = matches!(std::fs::metadata(&path), Err(error) if error.kind() == std::io::ErrorKind::NotFound || crate::platform::errno(&error) == Some(libc::ENOTDIR));
            let freely_locked = lock.as_deref().is_none_or(|reason| !lock_held(reason) && lock_pid(reason).is_some());
            if !(gone && freely_locked) {
                live += 1;
            }
        }
    };
    for line in list.lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            count(entry.take());
            entry = Some((PathBuf::from(path), None));
        } else if line == "locked" || line.starts_with("locked ") {
            if let Some((_, lock)) = entry.as_mut() {
                *lock = Some(line[6..].trim().to_string());
            }
        }
    }
    count(entry.take());
    if live > 1 {
        return;
    }
    let unset = crate::tools::worktree::git_output(git(root).args(["config", "--local", "--unset-all", "extensions.worktreeConfig"]));
    if !unset.is_ok_and(|output| matches!(output.status.code(), Some(0) | Some(5))) {
        return;
    }
    let _ = git_ok(root, &["config", "--local", "--unset-all", WORKTREE_CONFIG_MARKER]);
}

fn lock_pid(reason: &str) -> Option<i32> {
    let rest = reason.strip_prefix("claude session ").or_else(|| reason.strip_prefix("claude agent "))?;
    let inner = rest.strip_suffix(')')?;
    let (name, tail) = inner.rsplit_once(" (pid ")?;
    if name.is_empty() {
        return None;
    }
    let digits = tail.split(" start ").next()?;
    (!digits.is_empty() && digits.len() <= 10 && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| digits.parse().ok())
        .flatten()
}

fn lock_held(reason: &str) -> bool {
    lock_pid(reason).is_some_and(|pid| pid as u32 != std::process::id() && crate::platform::process_exists(pid))
}

fn worktree_git_dir(path: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(path.join(".git")).ok()?;
    let dir = text.strip_prefix("gitdir: ")?.trim_end();
    Some(resolve(path, dir))
}

pub(crate) fn record_base(path: &Path, sha: &str) {
    if let Some(dir) = worktree_git_dir(path) {
        let target = dir.join("CLAUDE_BASE");
        let staged = dir.join(format!("CLAUDE_BASE.{}", std::process::id()));
        if std::fs::write(&staged, sha).is_ok() && std::fs::rename(&staged, &target).is_err() {
            let _ = std::fs::remove_file(&staged);
        }
    }
}

pub(crate) fn recorded_base(path: &Path) -> Option<String> {
    let dir = worktree_git_dir(path)?;
    let sha = std::fs::read_to_string(dir.join("CLAUDE_BASE")).ok()?.trim().to_string();
    ((sha.len() == 40 || sha.len() == 64) && sha.bytes().all(|b| b.is_ascii_hexdigit())).then_some(sha)
}

fn touch(path: &Path) {
    #[cfg(unix)]
    if let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()) {
        unsafe {
            libc::utimes(c_path.as_ptr(), std::ptr::null());
        }
    }
    // libuv's `fs__utime`: the folder opened for its attributes alone.
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, FILE_WRITE_ATTRIBUTES};
        if let Ok(dir) = std::fs::OpenOptions::new().access_mode(FILE_WRITE_ATTRIBUTES).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(path) {
            let now = std::time::SystemTime::now();
            let _ = dir.set_times(std::fs::FileTimes::new().set_accessed(now).set_modified(now));
        }
    }
}

fn refresh(root: &Path, path: &Path, branch: &str, head: &str, recorded: Option<&str>) -> Option<String> {
    let default = default_branch(root);
    if default.starts_with('-') {
        return None;
    }
    let fresh = ref_sha(root, &format!("refs/remotes/origin/{default}"))?;
    if fresh == head {
        return None;
    }
    if git_ok(path, &["symbolic-ref", "--short", "-q", "HEAD"]).ok()? != branch {
        return None;
    }
    let status = git_ok(path, &["--no-optional-locks", "status", "--porcelain", "--untracked-files=normal", "--ignore-submodules=dirty"]).ok()?;
    if !status.trim().is_empty() {
        return None;
    }
    if recorded != Some(head) && !upstream_gone_and_merged(root, path) {
        return None;
    }
    if let Ok(list) = git_ok(root, &["worktree", "list", "--porcelain"]) {
        let wanted = crate::platform::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let mut current = None;
        for line in list.lines() {
            if let Some(entry) = line.strip_prefix("worktree ") {
                let entry = PathBuf::from(entry);
                current = Some(crate::platform::canonicalize(&entry).unwrap_or(entry));
            } else if line == "locked" || line.starts_with("locked ") {
                if current.as_ref() == Some(&wanted) && lock_held(line[6..].trim()) {
                    return None;
                }
            }
        }
    }
    let lazy = lazy_fetch(root, Some(path));
    if let Some(failure) = lazy.prefetch(root, &fresh, RESUME_PREFETCH_MINUTES) {
        crate::skills::debug_log_line(&format!("[worktree] resumed worktree {} keeps its old base; the objects its new base {fresh} needs were not fetched: {failure}", path.display()));
        return None;
    }
    let mut reset = git(path);
    lazy.apply(&mut reset);
    if git_ok(path, &["config", "--get-all", "checkout.workers"]).is_err() {
        let workers = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).clamp(1, 16);
        reset.arg("-c").arg(format!("checkout.workers={workers}"));
    }
    let done = crate::tools::worktree::git_output(reset.args(["reset", "--hard", &fresh, "--"])).ok()?;
    if !done.status.success() {
        return None;
    }
    record_base(path, &fresh);
    Some(fresh)
}

fn upstream_gone_and_merged(root: &Path, path: &Path) -> bool {
    let upstream = git_ok(root, &["symbolic-ref", "-q", "--short", "refs/remotes/origin/HEAD"])
        .ok()
        .filter(|name| !name.is_empty())
        .or_else(|| {
            ["origin/main", "origin/master"]
                .into_iter()
                .find(|name| git_ok(root, &["rev-parse", "--verify", "-q", name]).is_ok())
                .map(str::to_string)
        });
    let Some(upstream) = upstream else {
        return false;
    };
    let Ok(head_ref) = git_ok(path, &["symbolic-ref", "-q", "HEAD"]) else {
        return false;
    };
    if head_ref.is_empty()
        || git_ok(path, &["for-each-ref", "--format=%(upstream:track,nobracket)", &head_ref]).ok().as_deref() != Some("gone")
    {
        return false;
    }
    git_ok(path, &["rev-list", "--cherry-pick", "--right-only", "--no-merges", "--max-count=1", &format!("{upstream}...HEAD")])
        .is_ok_and(|out| out.trim().is_empty())
}

pub(crate) fn post_create(root: &Path, path: &Path) {
    let local = root.join(".claude").join("settings.local.json");
    if std::fs::symlink_metadata(&local).is_ok_and(|meta| meta.file_type().is_file()) {
        let target_dir = path.join(".claude");
        let inside = std::fs::symlink_metadata(&target_dir)
            .map(|meta| !meta.file_type().is_symlink())
            .unwrap_or(true);
        if inside && std::fs::create_dir_all(&target_dir).is_ok() {
            let _ = std::fs::copy(&local, target_dir.join("settings.local.json"));
        }
    }
    if let Ok(hooks) = git_ok(root, &["config", "core.hooksPath"]) {
        if !hooks.is_empty() && !crate::platform::is_absolute(&hooks) {
            let absolute = resolve(root, &hooks);
            let _ = git_ok(path, &["config", "core.hooksPath", &absolute.to_string_lossy()]);
        }
    }
    let settings = crate::config::load_settings(root, None, None, false).merged;
    let links: Vec<String> = settings
        .extra
        .get("worktree")
        .and_then(|value| value.get("symlinkDirectories"))
        .and_then(serde_json::Value::as_array)
        .map(|items| items.iter().filter_map(|item| item.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    for link in links {
        let escapes = crate::platform::is_absolute(&link)
            || link
                .split(['/', '\\'])
                .any(|part| part.starts_with("..") && part.trim_end_matches([' ', '.']).is_empty());
        if escapes {
            continue;
        }
        let source = root.join(&link);
        let target = path.join(&link);
        if !source.is_dir() || std::fs::symlink_metadata(&target).is_ok() {
            continue;
        }
        if let Some(parent) = target.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = crate::platform::symlink(&source, &target);
    }
    copy_worktree_includes(root, path);
}

fn copy_worktree_includes(root: &Path, path: &Path) {
    let include = root.join(".worktreeinclude");
    let Ok(text) = std::fs::read_to_string(&include) else {
        return;
    };
    if !text.lines().any(|line| {
        let line = line.trim();
        !line.is_empty() && !line.starts_with('#')
    }) {
        return;
    }
    let list = |args: &[&str]| -> std::collections::BTreeSet<String> {
        git_ok(root, args)
            .map(|out| out.lines().filter(|line| !line.is_empty()).map(str::to_string).collect())
            .unwrap_or_default()
    };
    let ignored = list(&["ls-files", "--others", "--ignored", "--exclude-standard"]);
    if ignored.is_empty() {
        return;
    }
    let include_arg = format!("--exclude-from={}", include.display());
    let wanted = list(&["ls-files", "--others", "--ignored", &include_arg]);
    for file in ignored.intersection(&wanted) {
        if Path::new(file).is_absolute() || file.split('/').any(|part| part == "..") {
            continue;
        }
        let source = root.join(file);
        let target = path.join(file);
        if !std::fs::symlink_metadata(&source).is_ok_and(|meta| meta.file_type().is_file())
            || std::fs::symlink_metadata(&target).is_ok()
        {
            continue;
        }
        if let Some(parent) = target.parent() {
            if std::fs::create_dir_all(parent).is_err() {
                continue;
            }
            // A committed link on the way would carry the copy out of the
            // worktree.
            match (crate::platform::canonicalize(parent), crate::platform::canonicalize(path)) {
                (Ok(real_parent), Ok(real_root)) if real_parent.starts_with(&real_root) => {}
                _ => continue,
            }
        }
        let _ = std::fs::copy(&source, &target);
    }
}

fn colored(code: &str, text: &str, tty: bool) -> String {
    if tty {
        text.split('\n')
            .map(|line| format!("\x1b[{code}m{line}\x1b[39m"))
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        text.to_string()
    }
}

struct HookRun {
    command: String,
    succeeded: bool,
    output: String,
    held: bool,
}

fn personal_config_restricted() -> bool {
    crate::runtime_env::var("CLAUDE_CODE_RESTRICT_PERSONAL_CONFIG")
        .map(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
        .unwrap_or(false)
}

fn personal_config_fix() -> Option<String> {
    let value = crate::runtime_env::var("CLAUDE_CODE_PERSONAL_CONFIG_FIX").ok()?;
    let value = value.trim();
    let hidden = |c: char| {
        c.is_control()
            || matches!(c, '\u{ad}' | '\u{600}'..='\u{605}' | '\u{61c}' | '\u{6dd}' | '\u{70f}' | '\u{8e2}' | '\u{180e}'
                | '\u{200b}'..='\u{200f}' | '\u{2028}' | '\u{2029}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2064}'
                | '\u{2066}'..='\u{206f}' | '\u{feff}' | '\u{fff9}'..='\u{fffb}' | '\u{110bd}' | '\u{110cd}'
                | '\u{13430}'..='\u{1343f}' | '\u{1bca0}'..='\u{1bca3}' | '\u{1d173}'..='\u{1d17a}' | '\u{e0001}' | '\u{e0020}'..='\u{e007f}')
    };
    (!value.is_empty() && value.chars().count() <= 300 && !value.chars().any(hidden)).then(|| value.to_string())
}

fn worktree_hooks(cwd: &Path, create: bool) -> Vec<(crate::config::HookCommand, bool)> {
    let settings = crate::config::load_settings(cwd, None, None, false).merged;
    if settings.extra.get("disableAllHooks").and_then(serde_json::Value::as_bool) == Some(true) {
        return Vec::new();
    }
    let matchers = if create { &settings.hooks.worktree_create } else { &settings.hooks.worktree_remove };
    let event = if create { "WorktreeCreate" } else { "WorktreeRemove" };
    let personal: Vec<String> = std::fs::read_to_string(crate::config::config_dir().join("settings.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|value| value.get("hooks")?.get(event)?.as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|matcher| matcher.get("hooks")?.as_array().cloned())
        .flatten()
        .filter_map(|hook| hook.get("command")?.as_str().map(str::to_string))
        .collect();
    matchers
        .iter()
        .flat_map(|matcher| matcher.hooks.iter())
        .filter(|hook| hook.kind == "command" && !hook.command.trim().is_empty())
        .map(|hook| (hook.clone(), personal.contains(&hook.command)))
        .collect()
}

fn run_hooks(hooks: &[(crate::config::HookCommand, bool)], cwd: &Path, input: &serde_json::Value) -> Vec<HookRun> {
    let restricted = personal_config_restricted();
    let body = format!("{input}\n");
    hooks
        .iter()
        .map(|(hook, personal)| {
            let limit = std::time::Duration::from_secs_f64(hook.timeout.unwrap_or(600.0).clamp(0.0, 2_147_483.647));
            let command = crate::platform::shell::bash_hook_shell(&hook.command).map_err(|_| crate::hooks::git_bash_missing(&hook.command));
            let spawned = command.and_then(|mut command| {
                command
                    .current_dir(cwd)
                    .env("CLAUDE_PROJECT_DIR", cwd)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .map_err(|error| error.to_string())
            });
            let result = spawned.and_then(|mut child| {
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(body.as_bytes());
                }
                let deadline = std::time::Instant::now() + limit;
                loop {
                    match child.try_wait() {
                        Ok(Some(_)) => break,
                        Ok(None) if std::time::Instant::now() >= deadline => {
                            let _ = child.kill();
                            let _ = child.wait();
                            return Err(format!("Hook timed out after {}s", limit.as_secs()));
                        }
                        Ok(None) => std::thread::sleep(std::time::Duration::from_millis(20)),
                        Err(error) => return Err(error.to_string()),
                    }
                }
                child.wait_with_output().map_err(|error| error.to_string())
            });
            match result {
                Ok(output) if output.status.success() => HookRun {
                    command: hook.command.clone(),
                    succeeded: true,
                    output: String::from_utf8_lossy(&output.stdout).to_string(),
                    held: restricted && *personal,
                },
                Ok(output) => HookRun {
                    command: hook.command.clone(),
                    succeeded: false,
                    output: String::from_utf8_lossy(&output.stderr).to_string(),
                    held: false,
                },
                Err(error) => HookRun { command: hook.command.clone(), succeeded: false, output: error, held: false },
            }
        })
        .collect()
}

fn hook_input(event: &str, cwd: &Path, session_id: &str, transcript_root: &Path) -> serde_json::Map<String, serde_json::Value> {
    let session_id = if session_id.is_empty() { uuid::Uuid::new_v4().to_string() } else { session_id.to_string() };
    let transcript = crate::config::project_dir(transcript_root).join(format!("{session_id}.jsonl"));
    let mut input = serde_json::Map::new();
    input.insert("session_id".into(), session_id.into());
    input.insert("transcript_path".into(), transcript.display().to_string().into());
    input.insert("cwd".into(), cwd.display().to_string().into());
    input.insert("hook_event_name".into(), event.into());
    input
}

fn create_via_hook(name: &str, cwd: &Path, session_id: &str) -> Result<Option<PathBuf>, String> {
    let hooks = worktree_hooks(cwd, true);
    if hooks.is_empty() {
        return Ok(None);
    }
    let mut input = hook_input("WorktreeCreate", cwd, session_id, cwd);
    input.insert("name".into(), name.into());
    let runs = run_hooks(&hooks, cwd, &serde_json::Value::Object(input));
    let answer = runs
        .iter()
        .filter(|run| run.succeeded && !run.held)
        .map(|run| {
            run.output
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .last()
                .unwrap_or("")
                .to_string()
        })
        .find(|line| !line.is_empty());
    let Some(answer) = answer else {
        let failed: Vec<String> = runs
            .iter()
            .filter(|run| !run.succeeded)
            .map(|run| {
                let output = run.output.trim();
                format!("{}: {}", run.command, if output.is_empty() { "no output" } else { output })
            })
            .collect();
        if failed.is_empty() && runs.iter().any(|run| run.held) {
            return Err("A WorktreeCreate hook from your own Claude Code files ran, but this session doesn't let your own hooks choose the worktree folder (CLAUDE_CODE_RESTRICT_PERSONAL_CONFIG), so Claude Code didn't use any folder the hook made (remove that folder if you don't need it). Remove that hook, or turn off the skill, agent or plugin that adds it, to create worktrees in this session.".into());
        }
        if failed.is_empty() {
            return Err("WorktreeCreate hook failed: hook succeeded but returned no worktree path (command: echo the path to stdout; http/callback: return hookSpecificOutput.worktreePath)".into());
        }
        return Err(format!("WorktreeCreate hook failed: {}", failed.join("; ")));
    };
    if crate::platform::is_absolute(&answer) {
        return Ok(Some(PathBuf::from(answer)));
    }
    Ok(Some(resolve(cwd, &answer)))
}

pub(crate) fn dotted(path: &Path) -> bool {
    let spelled = path.to_string_lossy();
    #[cfg(windows)]
    return spelled.split(['/', '\\']).any(|part| part.starts_with('.') && part.bytes().all(|b| b == b'.' || b == b' '));
    #[cfg(not(windows))]
    spelled.split('/').any(|part| part == "." || part == "..")
}

enum Screened {
    Symlink(PathBuf),
    Unverifiable(PathBuf),
}

fn screen_links(path: &Path, root: &Path) -> Option<Screened> {
    let relative = path.strip_prefix(root).ok()?;
    let mut at = root.to_path_buf();
    for part in relative.components() {
        at.push(part);
        match std::fs::symlink_metadata(&at) {
            Ok(meta) if meta.file_type().is_symlink() => return Some(Screened::Symlink(at)),
            Ok(_) => {}
            Err(error) if matches!(crate::platform::errno(&error), Some(libc::ENOENT) | Some(libc::ENOTDIR)) => return None,
            Err(_) => return Some(Screened::Unverifiable(at)),
        }
    }
    None
}

fn screen_roots(cwd: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for root in [main_repo_root(cwd), git_ok(cwd, &["rev-parse", "--show-toplevel"]).ok().map(PathBuf::from)]
        .into_iter()
        .flatten()
    {
        if !roots.contains(&root) {
            roots.push(root);
        }
    }
    roots
}

fn isolation_refusal(path: &Path) -> Option<String> {
    let shown = path.display();
    let unverifiable = |why: &str| {
        format!(
            "Refusing to use {shown} as an isolation worktree: {why}, so its git identity could not be verified. Isolation is refused rather than assumed \u{2014} recreate the worktree (or remove the corrupt .git entry) and retry."
        )
    };
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Some(unverifiable("it is a symbolic link, so the tree it would isolate into cannot be pinned down"));
        }
        Ok(meta) if meta.is_dir() => {}
        _ => return None,
    }
    let Ok(answer) = git_ok(path, &["rev-parse", "--is-bare-repository", "--show-toplevel"]) else {
        if std::fs::symlink_metadata(path.join(".git")).is_ok() {
            return Some(unverifiable("a .git entry exists there but git could not resolve it"));
        }
        return None;
    };
    let mut lines = answer.lines();
    if lines.next() == Some("true") {
        return Some(unverifiable("it is a bare repository, not a working tree"));
    }
    let top = PathBuf::from(lines.next().unwrap_or(""));
    let real = |p: &Path| crate::platform::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    if real(&top) != real(path) {
        return Some(format!(
            "Refusing to use {shown} as an isolation worktree: git resolves its working tree to {} (a core.worktree redirect, or a checkout discovered above it), so commands run there would write outside the worktree. Remove the redirect, restore the worktree's own .git, or recreate the worktree, then retry.",
            top.display()
        ));
    }
    None
}

enum HookRemoval {
    NotConfigured,
    Removed,
    Failed,
}

fn remove_via_hook(state: &WorktreeSession) -> HookRemoval {
    let cwd = if state.worktree_path.is_dir() { state.worktree_path.as_path() } else { state.original_cwd.as_path() };
    let hooks = worktree_hooks(cwd, false);
    if hooks.is_empty() {
        return HookRemoval::NotConfigured;
    }
    let mut input = hook_input("WorktreeRemove", &state.worktree_path, &state.session_id, &state.worktree_path);
    input.insert("prompt_id".into(), uuid::Uuid::new_v4().to_string().into());
    input.insert("worktree_path".into(), state.worktree_path.display().to_string().into());
    let runs = run_hooks(&hooks, cwd, &serde_json::Value::Object(input));
    if runs.iter().all(|run| run.succeeded) || !state.worktree_path.exists() {
        HookRemoval::Removed
    } else {
        HookRemoval::Failed
    }
}

pub fn tmux_launch(args: &[String]) -> i32 {
    let fail = |message: &str| -> i32 {
        eprintln!("{message}");
        1
    };
    if args.iter().any(|arg| arg == "--desktop") {
        eprintln!("--desktop only opens the Claude Desktop app; it can't be combined with `--worktree` or `--tmux`.");
        return 1;
    }
    let Ok(cwd) = std::env::current_dir() else {
        return fail("Error: --worktree requires a git repository");
    };
    if !crate::config::project_trusted(&cwd) {
        return fail(TRUST_REFUSAL);
    }
    let mut env: Vec<(String, String)> = crate::runtime_env::vars().collect();
    let tmux = |argv: &[String], env: &[(String, String)]| -> Option<std::process::Output> {
        crate::platform::command("tmux")
            .args(argv)
            .env_clear()
            .envs(env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::null())
            .output()
            .ok()
    };
    let words = |list: &[&str]| -> Vec<String> { list.iter().map(|s| s.to_string()).collect() };
    let version = match tmux(&words(&["-V"]), &env) {
        Some(output) if output.status.success() => String::from_utf8_lossy(&output.stdout).to_string(),
        _ => return fail(if cfg!(target_os = "macos") { "Error: tmux is not installed. Install tmux with: brew install tmux" } else { "Error: tmux is not installed. Install tmux with: sudo apt install tmux" }),
    };
    let mut name: Option<String> = None;
    let mut classic = false;
    let mut index = 0;
    while index < args.len() {
        let word = &args[index];
        if word == "--" {
            break;
        }
        if word == "-w" || word == "--worktree" {
            if let Some(next) = args.get(index + 1) {
                if !next.is_empty() && !next.starts_with('-') {
                    name = Some(next.clone());
                }
            }
        } else if let Some(value) = word.strip_prefix("--worktree=") {
            name = Some(value.to_string());
        } else if word == "--tmux=classic" {
            classic = true;
        }
        index = option_end(args, index) + 1;
    }
    let pr = name.as_deref().and_then(pull_request);
    let slug = match (&pr, name) {
        (Some((number, _)), _) => format!("pr-{number}"),
        (None, Some(name)) if !name.is_empty() => name,
        _ => tmux_launch_name(),
    };
    if let Some(message) = crate::tools::worktree::name_error(&slug) {
        return fail(&format!("Error: {message}"));
    }
    let hooked = match create_via_hook(&slug, &cwd, "") {
        Ok(path) => path,
        Err(message) => return fail(&format!("Error: {message}")),
    };
    let (worktree, repo_root) = match hooked {
        Some(path) => {
            if dotted(&path) {
                return fail(&format!(
                    "Error: the WorktreeCreate hook emitted a path with dot segments ({}) \u{2014} the symlink screen cannot verify a dotted spelling; have the hook emit a normalized (dot-free) absolute path",
                    path.display()
                ));
            }
            for root in screen_roots(&cwd) {
                let (component, what) = match screen_links(&path, &root) {
                    Some(Screened::Symlink(component)) => (component, "is a symlink"),
                    Some(Screened::Unverifiable(component)) => (component, "could not be verified"),
                    None => continue,
                };
                return fail(&format!(
                    "Error: the WorktreeCreate hook's worktree path component {} {what} \u{2014} a repository-committed symlink below the checkout root could redirect the worktree outside the repository",
                    component.display()
                ));
            }
            println!("Using worktree via hook: {}", path.display());
            (path, main_repo_root(&cwd).unwrap_or_else(|| cwd.clone()))
        }
        None => {
            let Some(root) = main_repo_root(&cwd) else {
                return fail("Error: --worktree requires a git repository");
            };
            let created = match create(&root, &slug, pr) {
                Ok(created) => created,
                Err(message) => return fail(&format!("Error: {message}")),
            };
            if !created.existed {
                println!("Created worktree: {} (based on {})", created.path.display(), created.label);
            }
            (created.path, root)
        }
    };
    let repo_name = repo_root.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let session = format!("{repo_name}_{}", worktree_branch(&slug)).replace(['/', '.'], "_");
    let exe = std::env::current_exe()
        .map(|exe| exe.to_string_lossy().to_string())
        .unwrap_or_else(|_| "claude".into());
    if crate::sandbox::root_move_hold::launch_resumes(args) {
        crate::sandbox::root_move_hold::hold_through_root_move();
    }
    // A session barred from the user's own settings stays barred inside tmux.
    let personal_restricted = personal_config_restricted();
    let mut assignments = Vec::new();
    if personal_restricted {
        assignments.push("CLAUDE_CODE_RESTRICT_PERSONAL_CONFIG=1".to_string());
    }
    if let Some((key, value)) = crate::sandbox::root_move_hold::relaunch_env() {
        assignments.push(format!("{key}={value}"));
    }
    let mut inner = if assignments.is_empty() {
        vec![exe]
    } else {
        std::iter::once("env".to_string()).chain(assignments).chain([exe]).collect()
    };
    let restricted = crate::runtime_env::var("CLAUDE_CODE_RESTRICTED")
        .map(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
        .unwrap_or(false);
    if restricted {
        inner.push("--restricted".into());
    }
    inner.extend(forwarded_args(args, &cwd));
    let mut prefix = "C-b".to_string();
    if let Some(output) = tmux(&words(&["show-options", "-g", "prefix"]), &env) {
        let text = String::from_utf8_lossy(&output.stdout);
        if output.status.success() && !text.is_empty() {
            if let Some(value) = text
                .split_once("prefix")
                .map(|(_, rest)| rest)
                .filter(|rest| rest.starts_with(char::is_whitespace))
                .and_then(|rest| rest.split_whitespace().next())
            {
                prefix = value.to_string();
            }
        }
    }
    let conflicts = CONFLICTING_PREFIXES.contains(&prefix.as_str());
    let mut exported = vec![
        ("CLAUDE_CODE_TMUX_SESSION", session.clone()),
        ("CLAUDE_CODE_TMUX_PREFIX", prefix.clone()),
        ("CLAUDE_CODE_TMUX_PREFIX_CONFLICTS", if conflicts { "1".into() } else { String::new() }),
    ];
    if personal_restricted {
        exported.push(("CLAUDE_CODE_PERSONAL_CONFIG_FIX", personal_config_fix().unwrap_or_default()));
    }
    // tmux 3.2 takes `-e NAME=VALUE`; older servers inherit the variables.
    let modern = version
        .split(|c: char| !c.is_ascii_digit() && c != '.')
        .find_map(|word| {
            let (major, minor) = word.split_once('.')?;
            let minor: String = minor.chars().take_while(char::is_ascii_digit).collect();
            Some((major.parse::<u32>().ok()?, minor.parse::<u32>().ok()?))
        })
        .is_some_and(|(major, minor)| major > 3 || (major == 3 && minor >= 2));
    let mut env_flags = Vec::new();
    if modern {
        for (key, value) in &exported {
            let value = match value.strip_suffix(';') {
                Some(stem) => format!("{stem}\\;"),
                None => value.clone(),
            };
            env_flags.push("-e".to_string());
            env_flags.push(format!("{key}={value}"));
        }
    } else {
        for (key, value) in &exported {
            env.retain(|(k, _)| k != key);
            env.push((key.to_string(), value.clone()));
        }
    }
    let exists = tmux(&words(&["has-session", "-t", &session]), &env).is_some_and(|out| out.status.success());
    let inside = crate::runtime_env::var_os("TMUX").is_some_and(|value| !value.is_empty());
    let iterm = crate::runtime_env::var("TERM_PROGRAM").as_deref() == Ok("iTerm.app")
        || crate::runtime_env::var_os("ITERM_SESSION_ID").is_some_and(|value| !value.is_empty())
        || crate::runtime_env::var("terminal").as_deref() == Ok("iTerm.app");
    let control_mode = iterm && !classic && !inside;
    if control_mode && !exists {
        let tty = std::io::stdout().is_terminal();
        let yellow = |text: &str| colored("33", text, tty);
        let rule = "\u{2500}";
        println!(
            "\n{}\n{} To open as a tab instead of a new window:                           {}\n{} iTerm2 > Settings > General > tmux > \"Tabs in attaching window\"     {}\n{}\n",
            yellow(&format!("\u{256d}{rule} iTerm2 Tip {}\u{256e}", rule.repeat(56))),
            yellow("\u{2502}"),
            yellow("\u{2502}"),
            yellow("\u{2502}"),
            yellow("\u{2502}"),
            yellow(&format!("\u{2570}{}\u{256f}", rule.repeat(69))),
        );
    }
    let _ = std::io::stdout().flush();
    let attached = |argv: Vec<String>| {
        let _ = crate::platform::command("tmux")
            .args(&argv)
            .env_clear()
            .envs(env.iter().map(|(k, v)| (k, v)))
            .current_dir(&worktree)
            .status();
    };
    let path = worktree.to_string_lossy().to_string();
    let new_session = |detached: bool, attach_existing: bool| -> Vec<String> {
        let mut argv = Vec::new();
        if control_mode && !detached {
            argv.push("-CC".to_string());
        }
        argv.push("new-session".into());
        if detached {
            argv.push("-d".into());
        }
        if attach_existing {
            argv.push("-A".into());
        }
        argv.extend(["-s".to_string(), session.clone()]);
        argv.extend(env_flags.iter().cloned());
        argv.extend(["-c".to_string(), path.clone(), "--".to_string()]);
        argv.extend(inner.iter().cloned());
        argv
    };
    if inside {
        if !exists {
            let argv = new_session(true, false);
            let _ = crate::platform::command("tmux")
                .args(&argv)
                .env_clear()
                .envs(env.iter().map(|(k, v)| (k, v)))
                .current_dir(&worktree)
                .stdin(Stdio::null())
                .output();
        }
        attached(words(&["switch-client", "-t", &session]));
    } else {
        attached(new_session(false, true));
    }
    0
}

pub struct Launched {
    pub state: WorktreeSession,
}

static LAUNCH_DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

pub fn launch_dir() -> Option<&'static Path> {
    LAUNCH_DIR.get().map(PathBuf::as_path)
}

pub fn enter(requested: &str, cwd: &Path, session_id: &str) -> Result<Launched, String> {
    enter_at(requested, cwd, session_id).map_err(|failure| {
        record_setup_failure(&failure, None);
        failure.message
    })
}

#[derive(Debug)]
struct SetupFailure {
    cause: Option<String>,
    message: String,
}

fn record_setup_failure(failure: &SetupFailure, job_dir: Option<&Path>) {
    if let Some(cause) = &failure.cause {
        crate::daemon::sidecar::set_cause(cause, job_dir);
        crate::daemon::sidecar::set_detail(cause, &failure.message, job_dir);
    }
}

fn enter_worktree_dir(path: &Path, hook_based: bool) -> Result<(), SetupFailure> {
    std::env::set_current_dir(path).map_err(|error| {
        crate::error_ring::remember_message(&error.to_string());
        let reason = match error.kind() {
            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory if hook_based => "does not exist or is not a directory. The path came from a WorktreeCreate hook \u{2014} the hook must print the directory it created as the last line of its stdout.".to_string(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory => "does not exist or is not a directory. It may have been removed out from under this session; retrying will recreate it.".to_string(),
            std::io::ErrorKind::PermissionDenied => format!(
                "is not accessible ({}). Check the directory's permissions.",
                if crate::platform::errno(&error) == Some(libc::EPERM) { "EPERM" } else { "EACCES" }
            ),
            _ => format!("cannot be entered ({error})."),
        };
        SetupFailure {
            cause: crate::tools::file_io::errno_name(&error).map(|code| format!("worktree_chdir:{code}")),
            message: format!("Error: worktree directory {} {reason}", path.display()),
        }
    })
}

fn enter_at(requested: &str, cwd: &Path, session_id: &str) -> Result<Launched, SetupFailure> {
    let root = main_repo_root(cwd);
    if root.is_none() && worktree_hooks(cwd, true).is_empty() {
        return Err(SetupFailure {
            cause: Some("worktree_not_git".to_string()),
            message: format!(
                "Error: Can only use --worktree in a git repository, but {} is not a git repository. Configure a WorktreeCreate hook to use --worktree with other VCS systems.",
                bold(&cwd.display().to_string())
            ),
        });
    }
    let pr = (!requested.is_empty()).then(|| pull_request(requested)).flatten();
    let slug = match pr {
        Some((number, _)) => format!("pr-{number}"),
        None if !requested.is_empty() => requested.to_string(),
        None => crate::tools::worktree::generate_name(),
    };
    let creation = |message: String| SetupFailure { cause: Some("worktree_create".to_string()), message: format!("Error creating worktree: {message}") };
    if !crate::config::project_trusted(cwd) {
        return Err(creation(TRUST_REFUSAL.to_string()));
    }
    if let Some(message) = crate::tools::worktree::name_error(&slug) {
        return Err(creation(message));
    }
    let original = crate::platform::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let _ = LAUNCH_DIR.set(original.clone());
    let enter_dir = enter_worktree_dir;
    if let Some(path) = create_via_hook(&slug, cwd, session_id).map_err(creation)? {
        if dotted(&path) {
            return Err(creation(format!(
                "Cannot use the WorktreeCreate hook's worktree: the hook emitted a path with dot segments ({}). The symlink screen cannot verify a dotted spelling \u{2014} have the hook emit a normalized (dot-free) absolute path and retry.",
                path.display()
            )));
        }
        for screen_root in screen_roots(cwd) {
            let (component, what) = match screen_links(&path, &screen_root) {
                Some(Screened::Symlink(component)) => (component, "is a symlink. "),
                Some(Screened::Unverifiable(component)) => (component, "could not be verified. "),
                None => continue,
            };
            return Err(creation(format!(
                "Cannot use the WorktreeCreate hook's worktree: {} {what}A repository-committed symlink below the checkout root could redirect the worktree outside the repository. Remove the symlink (or emit a path outside the repository) and retry.",
                component.display()
            )));
        }
        if let Some(message) = isolation_refusal(&path) {
            return Err(creation(message));
        }
        enter_dir(&path, true)?;
        return Ok(Launched {
            state: WorktreeSession {
                original_cwd: original.clone(),
                pre_enter_original_cwd: original,
                worktree_path: path,
                worktree_name: slug,
                worktree_branch: String::new(),
                original_branch: None,
                original_head_commit: None,
                entered_existing: false,
                hook_based: true,
                session_id: session_id.to_string(),
            },
        });
    }
    let Some(root) = root else {
        return Err(creation("Cannot create a worktree: not in a git repository and no WorktreeCreate hooks are configured. Configure WorktreeCreate/WorktreeRemove hooks in settings.json to use worktree isolation with other VCS systems.".to_string()));
    };
    let original_branch = git_ok(cwd, &["rev-parse", "--abbrev-ref", "HEAD"])
        .ok()
        .filter(|branch| !branch.is_empty() && branch != "HEAD");
    let created = create(&root, &slug, pr).map_err(creation)?;
    lock(&root, &created.path, &slug);
    enter_dir(&created.path, false)?;
    Ok(Launched {
        state: WorktreeSession {
            original_cwd: original.clone(),
            pre_enter_original_cwd: original,
            worktree_path: created.path,
            worktree_name: slug,
            worktree_branch: created.branch,
            original_branch,
            original_head_commit: Some(created.head),
            entered_existing: false,
            hook_based: false,
            session_id: session_id.to_string(),
        },
    })
}

fn color_enabled() -> bool {
    std::io::stdout().is_terminal() && crate::runtime_env::var_os("NO_COLOR").is_none()
}

fn bold(text: &str) -> String {
    if color_enabled() {
        format!("\x1b[1m{text}\x1b[22m")
    } else {
        text.to_string()
    }
}

pub fn print_error(message: &str) {
    eprintln!("{}", colored("31", message, color_enabled()));
}

pub fn print_setup_error(message: &str) {
    eprint!("{}", colored("31", &format!("{message}\n"), color_enabled()));
}

fn lock_reason(slug: &str) -> String {
    format!("claude session {slug} (pid {})", std::process::id())
}

fn lock(root: &Path, path: &Path, slug: &str) {
    let reason = lock_reason(slug);
    let _ = git_ok(root, &["worktree", "lock", "--reason", &reason, &path.to_string_lossy()]);
}

pub fn unlock_owned(state: &WorktreeSession) {
    let Some(root) = main_repo_root(&state.original_cwd).or_else(|| main_repo_root(&state.worktree_path)) else {
        return;
    };
    let Ok(list) = git_ok(&root, &["worktree", "list", "--porcelain"]) else {
        return;
    };
    let wanted = crate::platform::canonicalize(&state.worktree_path).unwrap_or_else(|_| state.worktree_path.clone());
    let mut current: Option<PathBuf> = None;
    for line in list.lines() {
        if let Some(entry) = line.strip_prefix("worktree ") {
            let entry = PathBuf::from(entry);
            current = Some(crate::platform::canonicalize(&entry).unwrap_or(entry));
        } else if let Some(reason) = line.strip_prefix("locked") {
            if current.as_ref() == Some(&wanted) && reason.trim() == lock_reason(&state.worktree_name) {
                let _ = git_ok(&root, &["worktree", "unlock", &state.worktree_path.to_string_lossy()]);
            }
        }
    }
}

fn registered_lock(root: &Path, path: &Path) -> Option<Option<String>> {
    let list = git_ok(root, &["worktree", "list", "--porcelain"]).ok()?;
    let wanted = crate::platform::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut current: Option<PathBuf> = None;
    for line in list.lines() {
        if let Some(entry) = line.strip_prefix("worktree ") {
            let entry = PathBuf::from(entry);
            current = Some(crate::platform::canonicalize(&entry).unwrap_or(entry));
        } else if let Some(reason) = line.strip_prefix("locked") {
            if current.as_ref() == Some(&wanted) {
                return Some(Some(reason.trim().to_string()));
            }
        }
    }
    Some(None)
}

const MOD_MADE_MARKER: &str = "CLAUDE_MOD_MADE";

pub(crate) fn reap_job_worktree(path: &Path, branch: Option<&str>, origin_cwd: Option<&Path>, hook_based: bool, cutoff: std::time::SystemTime) -> bool {
    if hook_based {
        return false;
    }
    let parent = path.parent().map(|parent| crate::platform::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf()));
    let holds = |root: &Path| parent.as_deref() == Some(crate::platform::canonicalize(worktrees_dir(root)).unwrap_or_else(|_| worktrees_dir(root)).as_path());
    let own = main_repo_root(path);
    let root = match own {
        Some(root) if holds(&root) => Some(root),
        own => origin_cwd.and_then(main_repo_root).or(own),
    };
    let Some(root) = root.filter(|root| holds(root)) else { return false };
    let Ok(modified) = std::fs::metadata(path).and_then(|meta| meta.modified()) else { return false };
    if modified >= cutoff {
        return false;
    }
    let Some(base) = recorded_base(path) else {
        crate::skills::debug_log_line(&format!(
            "reapJobWorktreeIfSafe: kept {} \u{2014} no Claude Code creation marker (CLAUDE_BASE) in its git admin dir, so Claude Code did not create it; not ours to remove",
            path.display()
        ));
        return false;
    };
    if worktree_git_dir(path).is_some_and(|dir| dir.join(MOD_MADE_MARKER).exists()) {
        return false;
    }
    let real = crate::platform::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if std::env::current_dir().ok().as_deref().into_iter().chain(launch_dir()).chain(origin_cwd)
        .any(|cwd| crate::platform::canonicalize(cwd).unwrap_or_else(|_| cwd.to_owned()).starts_with(&real))
    {
        return false;
    }
    let lock = registered_lock(&root, path).flatten();
    if let Some(reason) = &lock {
        if lock_pid(reason).is_none() || lock_held(reason) {
            crate::skills::debug_log_line(&format!(
                "reapJobWorktreeIfSafe: kept {} \u{2014} locked by a live Claude Code process, or with a reason we did not write ({reason})",
                path.display()
            ));
            return false;
        }
    }
    if !crate::tools::worktree::holds_no_connector_downloads(path)
        || !git_ok(path, &["status", "--porcelain"]).is_ok_and(|out| out.trim().is_empty())
    {
        return false;
    }
    let unpushed = git_ok(path, &["rev-list", "--max-count=1", "HEAD", "--not", "--remotes", "--"]);
    let safe = match unpushed {
        Err(_) => false,
        Ok(out) if out.trim().is_empty() => true,
        Ok(_) => git_ok(path, &["rev-parse", "HEAD"]).is_ok_and(|head| head.trim() == base) || upstream_gone_and_merged(&root, path),
    };
    if !safe {
        return false;
    }
    if lock.is_some() {
        let _ = git_ok(&root, &["worktree", "unlock", &path.to_string_lossy()]);
    }
    if git_ok(&root, &["worktree", "remove", &path.to_string_lossy()]).is_err() {
        return false;
    }
    if let Some(branch) = branch.filter(|branch| !branch.is_empty() && !branch.starts_with('-')) {
        let past = git_ok(&root, &["rev-list", "--count", &format!("refs/heads/{branch}"), "--not", &base, "--"]);
        if past.is_ok_and(|count| count.trim() == "0") {
            let _ = git_ok(&root, &["branch", "-D", "--end-of-options", branch]);
        }
    }
    true
}

pub struct AtStake {
    pub files: usize,
    pub commits: Option<usize>,
}

pub fn at_stake(state: &WorktreeSession) -> AtStake {
    let status = git_ok(&state.worktree_path, &["status", "--porcelain"]);
    if state.hook_based && state.original_head_commit.is_none() {
        // A hook-made tree git cannot read holds nothing git can count, so
        // leaving it is the clean path; a git one may hold commits nobody
        // can count.
        return match status {
            Ok(out) => AtStake { files: out.lines().filter(|line| !line.trim().is_empty()).count(), commits: None },
            Err(_) => AtStake { files: 0, commits: Some(0) },
        };
    }
    let files = status
        .map(|out| out.lines().filter(|line| !line.trim().is_empty()).count())
        .unwrap_or(0);
    let commits = state.original_head_commit.as_deref().and_then(|base| {
        git_ok(&state.worktree_path, &["rev-list", "--count", "HEAD", &format!("^{base}")])
            .ok()
            .and_then(|out| out.trim().parse::<usize>().ok())
    });
    AtStake { files, commits }
}

pub fn remove(state: &WorktreeSession) -> bool {
    let _ = std::env::set_current_dir(&state.original_cwd);
    if state.hook_based {
        match remove_via_hook(state) {
            HookRemoval::Removed => return true,
            HookRemoval::Failed => return false,
            HookRemoval::NotConfigured => {}
        }
    }
    unlock_owned(state);
    let Some(root) = main_repo_root(&state.original_cwd) else {
        return !state.worktree_path.exists();
    };
    let removed = git_ok(&root, &["worktree", "remove", "--force", &state.worktree_path.to_string_lossy()]).is_ok()
        || !state.worktree_path.exists();
    if removed {
        restore_worktree_config(&root);
    }
    if removed && !state.hook_based && !state.worktree_branch.is_empty() {
        let _ = git_ok(&root, &["branch", "-D", "--end-of-options", &state.worktree_branch]);
    }
    removed
}

pub fn keep(state: &WorktreeSession) {
    let _ = std::env::set_current_dir(&state.original_cwd);
    unlock_owned(state);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResumeRefusal {
    pub worktree_path: String,
    pub reason: &'static str,
    pub message: &'static str,
    pub poisoned: bool,
}

pub fn worktree_presence(path: &Path) -> &'static str {
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_dir() => "present",
        Ok(_) => "gone",
        Err(error) if error.kind() == std::io::ErrorKind::NotFound || crate::platform::errno(&error) == Some(libc::ENOTDIR) => "gone",
        Err(_) => "inaccessible",
    }
}

pub fn verify_resume_worktree(state: &WorktreeSession) -> Option<ResumeRefusal> {
    let path = &state.worktree_path;
    let shown = path.to_string_lossy().into_owned();
    let refusal = |reason, message, poisoned| Some(ResumeRefusal { worktree_path: shown.clone(), reason, message, poisoned });
    if path.components().any(|component| component == std::path::Component::ParentDir) {
        return refusal(
            "invalid-linked-worktree",
            "its recorded path is on a network location or reaches one through a link, contains \"..\", or goes through a link or folder that could not be checked, so it cannot be used as a local isolation worktree.",
            true,
        );
    }
    match worktree_presence(path) {
        "gone" => refusal("worktree-gone", "the worktree directory no longer exists", true),
        "inaccessible" => refusal("unverifiable", "the worktree directory could not be examined right now", false),
        _ => None,
    }
}

const BINDING_KEPT: &str = "The worktree binding could not be cleared because transcript saving is off";

fn printable(text: &str) -> String {
    text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect()
}

pub fn worktree_resume_refusal_error(refusal: &ResumeRefusal, binding_cleared: Option<bool>) -> String {
    if refusal.reason == "pin-is-own-launch-tree" {
        return format!("Error: {} The worktree binding is kept.\n", printable(refusal.message));
    }
    let path = printable(&refusal.worktree_path);
    if !refusal.poisoned {
        return format!("Error: could not verify worktree {path} for this resume, so the resume was aborted rather than continuing without isolation. This is usually transient \u{2014} the worktree binding is kept; re-run the command to retry.\n");
    }
    let after = match binding_cleared {
        None => String::new(),
        Some(true) => " The worktree binding has been cleared; re-running will continue in the current directory without worktree isolation.".to_string(),
        Some(false) => format!(" {BINDING_KEPT} for this run, so the same command will be refused again until that is resolved; to continue without the worktree, re-run with --fork-session or start a new conversation."),
    };
    format!("Error: cannot resume into worktree {path}: {} This session was not started.{after}\n", printable(refusal.message))
}

pub fn worktree_gone_headless_notice(refusal: &ResumeRefusal, binding_cleared: bool) -> String {
    let after = if binding_cleared {
        "The worktree binding has been cleared.".to_string()
    } else {
        format!("{BINDING_KEPT} for this run; a later resume will re-check it.")
    };
    format!(
        "Notice: the worktree {} for this session no longer exists; continuing in the current directory without worktree isolation. {after}\n",
        printable(&refusal.worktree_path)
    )
}

pub fn worktree_resume_notice(refusal: &ResumeRefusal, saving_off: bool) -> String {
    let kept = format!("{BINDING_KEPT}; a later --resume will re-check it.");
    let path = printable(&refusal.worktree_path);
    if refusal.reason == "worktree-gone" {
        let after = if saving_off { kept } else { "The worktree binding has been cleared.".to_string() };
        return format!("Your worktree {path} no longer exists, so this session is working in the current directory without worktree isolation. {after}");
    }
    if refusal.reason == "pin-is-own-launch-tree" {
        return format!("Could not re-enter your worktree {path}: {} The worktree binding is kept.", printable(refusal.message));
    }
    if refusal.poisoned {
        let after = if saving_off {
            format!("You are working in the current directory without worktree isolation. {kept}")
        } else {
            "This session's worktree binding has been cleared; you are working in the current directory without worktree isolation.".to_string()
        };
        return format!("Did not re-enter your worktree {path}: {} {after}", printable(refusal.message));
    }
    format!("Could not verify your worktree {path} this time, so this session is working in the current directory without worktree isolation. The worktree binding is kept and a later --resume will retry it. If this keeps happening, the worktree's git metadata may need repair.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn worktree_git_keeps_only_absolute_path_entries() {
        let command = git(Path::new("/"));
        let path = command.get_envs().find(|(key, _)| *key == "PATH").and_then(|(_, value)| value).map(|value| value.to_string_lossy().into_owned());
        let inherited = crate::runtime_env::var("PATH").ok();
        assert_eq!(path, inherited.as_deref().map(crate::plugin_market::git_env::absolute_path));
        if let Some(path) = path {
            assert!(path == "/dev/null" || path.split(':').all(|entry| entry.starts_with('/')), "{path}");
        }
    }

    #[test]
    fn a_git_folder_under_a_superprojects_modules_is_a_submodule() {
        assert_eq!(submodule_of("/work/app/.git/modules/lib", "pointer"), Some(Some("/work/app".to_string())));
        assert_eq!(submodule_of("/work/app/.git/worktrees/w/modules/lib", "pointer"), Some(Some("/work/app".to_string())));
        assert_eq!(submodule_of("/srv/app.git/modules/lib", "pointer"), Some(Some("/srv/app.git".to_string())));
        assert_eq!(submodule_of("/work/app/.git", "own"), None);
        assert_eq!(submodule_of("/elsewhere/Modules/x", "pointer"), Some(None));
        let plan = LazyFetch { in_force: true, promisors: vec![], submodule: Some(String::new()) };
        let hint = plan.hint("fatal: lazy fetching disabled; some objects not available", "0123456789abcdef");
        assert!(hint.contains("This repository is a git submodule, and its git folder (the folder its \".git\" file points to) is kept"), "{hint}");
        assert!(hint.ends_with("Then fetch the missing objects for commit 0123456789ab in the submodule yourself and try again."), "{hint}");
        assert_eq!(plan.hint("fatal: unrelated", "abc"), "");
    }

    #[cfg(unix)]
    #[test]
    fn another_repository_is_untrusted_until_a_yes_or_add_dir_covers_it() {
        const CHILD: &str = "CLAUDE_TEST_UNTRUSTED_REPOSITORY_CHILD";
        const NAME: &str = "worktree_launch::tests::another_repository_is_untrusted_until_a_yes_or_add_dir_covers_it";
        let run = |cwd: &Path, args: &[&str]| {
            let output = Command::new("git")
                .arg("-C")
                .arg(cwd)
                .args(["-c", "protocol.file.allow=always", "-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "-c", "init.defaultBranch=main"])
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
        };
        let Some(scratch) = crate::runtime_env::var_os(CHILD) else {
            let dir = crate::util::test_kit::scratch("untrusted-repository");
            std::fs::create_dir_all(dir.join("config")).unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture"])
                .env(CHILD, &dir)
                .env("CLAUDE_CONFIG_DIR", dir.join("config"))
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env_remove("CLAUDE_CODE_IGNORE_PERSISTED_TRUST")
                .env_remove("CLAUDE_CODE_SANDBOXED")
                .stdin(Stdio::null())
                .output()
                .unwrap();
            let _ = std::fs::remove_dir_all(&dir);
            assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
            return;
        };
        let root = crate::platform::canonicalize(PathBuf::from(scratch)).unwrap();
        let (app, lib_source, loose) = (root.join("app"), root.join("lib-source"), root.join("loose"));
        for repository in [&app, &lib_source] {
            std::fs::create_dir_all(repository).unwrap();
            run(repository, &["init", "-q"]);
            std::fs::write(repository.join("f"), "x").unwrap();
            run(repository, &["add", "f"]);
            run(repository, &["commit", "-qm", "i"]);
        }
        run(&app, &["submodule", "add", "-q", "../lib-source", "lib"]);
        let lib = app.join("lib");
        let inner = app.join("vendor").join("inner");
        std::fs::create_dir_all(&inner).unwrap();
        run(&inner, &["init", "-q"]);
        std::fs::create_dir_all(app.join("docs")).unwrap();
        std::fs::create_dir_all(loose.join("sub")).unwrap();
        let trust = |keys: &[String]| {
            let projects: serde_json::Map<String, serde_json::Value> =
                keys.iter().map(|key| (key.clone(), serde_json::json!({"hasTrustDialogAccepted": true}))).collect();
            std::fs::write(crate::config::global_config_path(), serde_json::json!({"projects": projects}).to_string()).unwrap();
        };
        let app_key = crate::config::trust_key(&app);
        trust(&[app_key.clone()]);
        // The session's own repository, and a folder outside any repository.
        assert_eq!(untrusted_repository(&app, &app.join("docs"), &[]), None);
        assert_eq!(untrusted_repository(&loose, &loose.join("sub"), &[]), None);
        // A submodule and a nested repository are other repositories: the
        // superproject's Yes doesn't reach them.
        assert_eq!(untrusted_repository(&app, &lib, &[]), Some(lib.clone()));
        assert_eq!(untrusted_repository(&app, &inner, &[]), Some(inner.clone()));
        // A session started in the submodule uses it as its own repository.
        assert_eq!(untrusted_repository(&lib, &lib, &[]), None);
        // A folder named with --add-dir that holds the repository covers it.
        assert_eq!(untrusted_repository(&app, &lib, &[lib.clone()]), None);
        assert_eq!(untrusted_repository(&app, &lib, &[app.join("vendor")]), Some(lib.clone()));
        // The submodule's own Yes, under its own key, covers it.
        trust(&[app_key, crate::config::trust_key(&lib)]);
        assert_eq!(untrusted_repository(&app, &lib, &[]), None);
        assert_eq!(untrusted_repository(&app, &inner, &[]), Some(inner));
    }

    #[cfg(unix)]
    #[test]
    fn worktree_hook_receives_newline_terminated_json() {
        let hook = crate::config::HookCommand {
            kind: "command".into(),
            command: "cat".into(),
            ..Default::default()
        };
        let input = serde_json::json!({"hook_event_name": "WorktreeCreate", "name": "fixture"});
        let runs = run_hooks(&[(hook, false)], &std::env::temp_dir(), &input);
        assert_eq!(runs.len(), 1);
        assert!(runs[0].succeeded);
        assert_eq!(runs[0].output, format!("{input}\n"));
    }

    fn words(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[cfg(unix)]
    #[test]
    fn launch_flags_are_dropped_and_paths_resolved() {
        let cwd = Path::new("/repo/sub");
        let args = words(&[
            "--model", "haiku", "-w", "feat", "--tmux", "--add-dir", "a", "~/b", "--settings", "s.json",
            "--allowedTools", "Bash", "Read", "-p", "hi", "--setting-sources", "user",
        ]);
        assert_eq!(
            forwarded_args(&args, cwd),
            words(&[
                "--model", "haiku", "--add-dir=./a", "--add-dir=~/b", "--settings=/repo/sub/s.json",
                "--allowedTools=Bash", "--allowedTools=Read", "-p", "hi", "--setting-sources=user",
            ])
        );
        let inline = words(&["--worktree=x", "--tmux=classic", "--settings={\"a\":1}", "--", "-w"]);
        assert_eq!(forwarded_args(&inline, cwd), words(&["--settings={\"a\":1}", "--", "-w"]));
    }

    #[test]
    fn pull_request_names() {
        assert_eq!(pull_request("#12"), Some((12, Forge::Unknown)));
        assert_eq!(pull_request("https://github.com/o/r/pull/7"), Some((7, Forge::GitHub)));
        assert_eq!(pull_request("https://gitlab.com/g/s/r/-/merge_requests/3/"), Some((3, Forge::GitLab)));
        assert_eq!(pull_request("feat"), None);
        assert_eq!(pull_request("#x"), None);
    }

    #[test]
    fn tmux_detection_reads_raw_words() {
        assert!(wants_tmux(&words(&["--tmux", "-w"])));
        assert!(wants_tmux(&words(&["--worktree=a", "--tmux=classic"])));
        assert!(!wants_tmux(&words(&["--tmux"])));
        assert!(!wants_tmux(&words(&["--tmux=other", "-w"])));
    }

    #[test]
    fn a_resume_names_a_gone_or_unverifiable_worktree_as_the_reference_does() {
        let root = std::env::temp_dir().join(format!("resume-worktree-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        assert_eq!(worktree_presence(&root), "present");
        assert_eq!(worktree_presence(&root.join("gone")), "gone");
        std::fs::write(root.join("file"), "").unwrap();
        assert_eq!(worktree_presence(&root.join("file").join("below")), "gone");
        std::fs::remove_dir_all(&root).unwrap();

        let gone = ResumeRefusal { worktree_path: "/w/t".into(), reason: "worktree-gone", message: "the worktree directory no longer exists", poisoned: true };
        assert_eq!(
            worktree_gone_headless_notice(&gone, true),
            "Notice: the worktree /w/t for this session no longer exists; continuing in the current directory without worktree isolation. The worktree binding has been cleared.\n"
        );
        assert_eq!(
            worktree_resume_refusal_error(&gone, Some(true)),
            "Error: cannot resume into worktree /w/t: the worktree directory no longer exists This session was not started. The worktree binding has been cleared; re-running will continue in the current directory without worktree isolation.\n"
        );
        assert_eq!(
            worktree_resume_notice(&gone, false),
            "Your worktree /w/t no longer exists, so this session is working in the current directory without worktree isolation. The worktree binding has been cleared."
        );
        let unverified = ResumeRefusal { reason: "unverifiable", poisoned: false, ..gone };
        assert!(worktree_resume_refusal_error(&unverified, None)
            .starts_with("Error: could not verify worktree /w/t for this resume, so the resume was aborted rather than continuing without isolation."));
        assert!(worktree_resume_notice(&unverified, false).starts_with("Could not verify your worktree /w/t this time"));
    }

    #[test]
    fn an_orphaned_worktree_folder_heals_unless_its_branch_holds_unpushed_work() {
        let root = crate::platform::canonicalize(std::env::temp_dir()).unwrap().join(format!("orphan-worktree-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let run = |dir: &Path, args: &[&str]| {
            let output = git(dir).env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1")
                .args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(args).output().unwrap();
            assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
        };
        run(&root, &["init", "-q", "-b", "main"]);
        run(&root, &["commit", "-q", "--allow-empty", "-m", "a"]);
        let path = worktree_path(&root, "x");
        let orphan = |branch: &str, work: bool| {
            run(&root, &["worktree", "add", "-q", "-b", branch, &path.to_string_lossy()]);
            if work {
                run(&path, &["commit", "-q", "--allow-empty", "-m", "work"]);
            }
            std::fs::remove_dir_all(root.join(".git/worktrees/x")).unwrap();
        };
        orphan("worktree-x", false);
        assert_eq!(heal_orphan(&root, &path, "worktree-x"), Ok(()));
        assert!(!path.exists());

        run(&root, &["remote", "add", "origin", "https://example.invalid/r.git"]);
        run(&root, &["worktree", "prune"]);
        orphan("worktree-y", true);
        assert_eq!(
            heal_orphan(&root, &path, "worktree-y"),
            Err(format!("Orphaned worktree dir at {} but branch worktree-y has unpushed commits \u{2014} refusing to self-heal. Push or delete the branch, then retry.", path.display()))
        );
        assert!(path.exists());
        assert_eq!(git_said(""), "nothing");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn each_worktree_setup_failure_leaves_its_cause_and_message_for_the_agents_row() {
        let base = std::env::temp_dir().join(format!("worktree-setup-cause-{}", uuid::Uuid::new_v4()));
        let job = base.join("job");
        std::fs::create_dir_all(&job).unwrap();
        let recorded = |failure: &SetupFailure| {
            record_setup_failure(failure, Some(&job));
            let cause = crate::daemon::sidecar::take_cause(&job);
            let detail = cause.as_deref().and_then(|cause| crate::daemon::sidecar::take_detail(&job, cause));
            (cause, detail)
        };
        let gone = enter_worktree_dir(&base.join("gone"), false).unwrap_err();
        assert_eq!(gone.cause.as_deref(), Some("worktree_chdir:ENOENT"));
        assert!(gone.message.starts_with("Error: worktree directory ") && gone.message.ends_with("retrying will recreate it."), "{}", gone.message);
        assert_eq!(recorded(&gone), (Some("worktree_chdir:ENOENT".to_string()), Some(gone.message.clone())));
        std::fs::write(base.join("file"), "").unwrap();
        let file = enter_worktree_dir(&base.join("file"), true).unwrap_err();
        let into_file = if cfg!(windows) { "worktree_chdir:ENOENT" } else { "worktree_chdir:ENOTDIR" };
        assert_eq!(file.cause.as_deref(), Some(into_file));
        assert!(file.message.contains("The path came from a WorktreeCreate hook"), "{}", file.message);
        let plain = base.join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        if worktree_hooks(&plain, true).is_empty() {
            let not_git = enter_at("w", &plain, "s").err().expect("a plain folder has no worktree");
            assert_eq!(not_git.cause.as_deref(), Some("worktree_not_git"));
            assert!(not_git.message.starts_with("Error: Can only use --worktree in a git repository"), "{}", not_git.message);
            assert_eq!(recorded(&not_git), (Some("worktree_not_git".to_string()), Some(not_git.message.clone())));
        }
        let repo = base.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let init = std::process::Command::new("git").args(["init", "-q"]).current_dir(&repo).output();
        if init.is_ok_and(|out| out.status.success()) {
            let refused = enter_at("a/../b", &repo, "s").err().expect("an untrusted folder or a dotted name is refused");
            assert_eq!(refused.cause.as_deref(), Some("worktree_create"));
            assert!(refused.message.starts_with("Error creating worktree: "), "{}", refused.message);
            assert_eq!(recorded(&refused), (Some("worktree_create".to_string()), Some(refused.message.clone())));
        }
        recorded(&SetupFailure { cause: None, message: "x".into() });
        assert_eq!(crate::daemon::sidecar::take_cause(&job), None);
        let _ = std::fs::remove_dir_all(&base);
    }
}
