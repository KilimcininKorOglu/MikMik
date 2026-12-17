use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use tokio::sync::{Mutex as AsyncMutex, Semaphore};
use tokio_util::sync::CancellationToken;

use super::{config, cost_note, diff_limits, duration_note, grouped, prelaunch, trust, typical_cost_usd};

const SCHEMA_VERSION: u64 = 3;
const MAX_TARGETS: usize = 100;
const MAX_LIST_CHARS: usize = 500_000;
const REVIEW_MD_LIMIT: u64 = 150_000;
const MAX_AT_ONCE: usize = 20;
const LAUNCHING_AT_ONCE: usize = 5;
const GIVE_UP_NEIGHBOURS: usize = 3;
const GIVE_UP_SINCE_SUCCESS: usize = 10;
const CHILD_SLACK_MINUTES: u64 = 10;
const CHILD_MAX_OUTPUT: usize = 67_108_864;
const RECORD_POLL: Duration = Duration::from_millis(2000);
const DETAIL_MAX: usize = 1000;
const ADVICE: &str = "Write owner/repo#123, a pull request URL that starts with https://, or 123 for a pull request in this repository.";
const NOT_STARTED_GIVE_UP: &str = "Not started: 3 reviews next to each other in the list, or 10 with no success in between, gave no result or could not launch, so the run started no more. Check why, then run this one again.";
const NOT_STARTED_STOPPED: &str = "Not started: the run was stopped.";
const NOT_STARTED_NO_GIT: &str = "Not started: git was not found. Install it and run this again.";
const STOPPED_WAITING: &str = "This command stopped waiting.";
const ENDED_UNSAID: &str = "The local process for this review ended without saying why. If the review had already launched, it may be billed.";
const HIDDEN: &str = "[hidden for privacy]";

fn pl(count: u64, one: &str, many: &str) -> String {
    if count == 1 { one.to_string() } else { many.to_string() }
}

fn invisible(c: char) -> bool {
    matches!(c as u32,
        173 | 847 | 1564 | 4447..=4448 | 6068..=6069 | 6155..=6159 | 8203..=8207 | 8234..=8238 | 8288..=8303 | 12644
        | 65024..=65039 | 65279 | 65440 | 65520..=65531 | 69759 | 78896..=78911 | 94180 | 113824..=113827
        | 119155..=119162 | 917504..=921599 | 0x2800)
}

static FORMAT: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"\p{Cf}").expect("format class"));

pub(super) fn clip(text: &str, max: usize) -> String {
    let plain = crate::policy_helpers::strip_ansi(text);
    let spaced: String = plain.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let collapsed = spaced.split(' ').filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" ");
    let redacted = crate::redact_secrets::redact_str(collapsed.trim()).replace("://[REDACTED]@", "://");
    let ticked: String = redacted
        .chars()
        .map(|c| if matches!(c, '`' | '\u{ff40}' | '\u{2cb}' | '\u{1fef}' | '\u{2035}') { '\'' } else { c })
        .collect();
    if ticked.chars().count() > max {
        let mut cut: String = ticked.chars().take(max).collect();
        cut.push('\u{2026}');
        cut
    } else {
        ticked
    }
}

fn sentence(text: &str) -> String {
    let mut chars = text.chars();
    let first = chars.next().map(|c| c.to_uppercase().collect::<String>()).unwrap_or_default();
    let rest: String = chars.collect();
    format!("{first}{}.", rest.strip_suffix('.').unwrap_or(&rest))
}

fn refuse(text: &str) -> Option<i32> {
    Some(super::fail(text))
}

#[derive(Clone, Debug, PartialEq)]
struct Target {
    host: String,
    owner: String,
    name: String,
    number: u64,
    note: String,
}

fn plain_name(text: &str) -> bool {
    !text.is_empty() && text != "." && text != ".." && text.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn plain_host(text: &str) -> bool {
    !text.is_empty() && text != "." && text != ".." && text.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '-'))
}

fn is_github(host: &str) -> bool {
    let mut host = host.to_ascii_lowercase();
    while let Some(rest) = host.strip_prefix("www.") {
        host = rest.to_string();
    }
    host == "github.com"
}

fn looks_like_pr_link(word: &str) -> bool {
    static SHAPE: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"^[^/]+//[^/]+/[^/]+/[^/]+/pull/\d+").expect("pull link"));
    let Some(found) = SHAPE.find(word) else { return false };
    let rest = &word[found.end()..];
    match rest.chars().next() {
        None => true,
        Some('/' | '?' | '#') => !rest[1..].contains("://") && !rest[1..].contains("/pull/"),
        Some(_) => false,
    }
}

fn parse_pr_url(word: &str) -> Option<(String, String, String, u64)> {
    static URL: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"^https://([\w.-]+)/([\w.-]+)/([\w.-]+)/pull/(\d+)\b").expect("pull url"));
    let caps = URL.captures(word)?;
    Some((caps[1].to_string(), caps[2].to_string(), caps[3].to_string(), caps[4].parse().unwrap_or(u64::MAX)))
}

struct Parsed {
    targets: Vec<Target>,
    problems: Vec<String>,
    folded: u64,
}

fn parse_targets(items: &[String], lines: bool, remote: Option<&super::Remote>) -> Parsed {
    let host = match remote {
        None => Some("github.com".to_string()),
        Some(remote) if !remote.host.starts_with('-') && plain_host(&remote.host.to_ascii_lowercase()) => Some(remote.host.to_ascii_lowercase()),
        Some(_) => None,
    };
    let repo = remote.filter(|remote| {
        host.is_some()
            && !remote.owner.starts_with('-')
            && remote.owner.len() <= 39
            && remote.name.len() <= 100
            && plain_name(&remote.owner)
            && plain_name(&remote.name)
    });
    let mut targets = Vec::new();
    let mut problems = Vec::new();
    let mut seen = HashSet::new();
    let mut folded = 0;
    let owner_repo = regex::Regex::new(r"^([^/#]+)/([^/#]+)#(\d+)$").expect("owner/repo#n");
    let number_only = regex::Regex::new(r"^#?(\d+)$").expect("#n");
    for (index, raw) in items.iter().enumerate() {
        let line = raw.trim();
        if line.is_empty() || (lines && line.starts_with('#') && !line[1..].starts_with(|c: char| c.is_ascii_digit())) {
            continue;
        }
        let at = if lines { format!("Line {}: ", index + 1) } else { String::new() };
        let word = line.split(char::is_whitespace).next().unwrap_or("");
        let note = clip(&line[word.len()..].chars().filter(|c| !invisible(*c) && !FORMAT.is_match(&c.to_string())).collect::<String>(), 160);
        let bare: String = word.chars().filter(|c| *c != ' ' && !invisible(*c)).collect();
        let shown_full = clip(&bare, 160);
        let cut = [shown_full.rfind('@'), shown_full.rfind('%'), if bare.contains(['@', '%']) { shown_full.rfind("[REDACTED]") } else { None }]
            .into_iter()
            .flatten()
            .max();
        let shown = if regex::Regex::new(r"//[^/]*[?#]").expect("query").is_match(&bare) {
            "\u{2026}".to_string()
        } else {
            match cut {
                Some(at) => clip(&format!("\u{2026}{}", &shown_full[at..]), 160),
                None => shown_full,
            }
        };
        if !lines && !note.is_empty() {
            problems.push(format!("\"{shown}\" is followed by more text in the same argument. Give each pull request as its own argument, or put notes in a file for --list."));
            continue;
        }
        let link = if looks_like_pr_link(word) { parse_pr_url(word) } else { None };
        let short = owner_repo.captures(word);
        let number = number_only.captures(word);
        if lines && number.is_some() && word.starts_with('#') {
            let n = &number.as_ref().expect("checked")[1];
            problems.push(format!("{at}\"{shown}\" could be pull request {n}, or a comment. Write {n} for the pull request, or put a space after the # for a comment."));
            continue;
        }
        let (target_host, owner, name, num) = if let Some((host, owner, name, num)) = link {
            (host, owner, name, num)
        } else if let Some(caps) = &short {
            let Some(host) = host.clone() else {
                problems.push(format!("{at}\"{shown}\" doesn't say which host, and this folder's remote can't supply one. Write the pull request URL."));
                continue;
            };
            (host, caps[1].to_string(), caps[2].to_string(), caps[3].parse().unwrap_or(u64::MAX))
        } else if let Some(caps) = &number {
            let Some(repo) = repo else {
                problems.push(format!("{at}\"{shown}\" doesn't say which repository, and this folder isn't a trusted GitHub repository. Write the pull request URL."));
                continue;
            };
            (repo.host.clone(), repo.owner.clone(), repo.name.clone(), caps[1].parse().unwrap_or(u64::MAX))
        } else {
            (String::new(), String::new(), String::new(), 0)
        };
        let host_key = if is_github(&target_host) { "github.com".to_string() } else { target_host.to_ascii_lowercase() };
        let name = name.strip_suffix(".git").or_else(|| name.strip_suffix(".GIT")).unwrap_or(&name).to_string();
        let valid = !target_host.is_empty()
            && num >= 1
            && num <= 9_007_199_254_740_991
            && host_key.len() <= 253
            && owner.len() <= 39
            && name.len() <= 100
            && !host_key.starts_with('-')
            && !owner.starts_with('-')
            && !name.starts_with('-')
            && plain_host(&host_key)
            && plain_name(&owner)
            && plain_name(&name);
        if !valid {
            let credentials = if regex::Regex::new(r"@|%(?:25)*40").expect("at").is_match(&bare) {
                " Leave any user name or token out of a URL."
            } else {
                ""
            };
            problems.push(format!("{at}\"{shown}\" can't be read as a pull request. {ADVICE}{credentials}"));
            continue;
        }
        let key = format!("{host_key}/{owner}/{name}#{num}").to_lowercase();
        if !seen.insert(key) {
            folded += 1;
            continue;
        }
        targets.push(Target { host: host_key, owner, name, number: num, note });
    }
    if targets.is_empty() && problems.is_empty() {
        problems.push(format!("No pull requests were given. List them as arguments or with --list. {ADVICE}"));
    }
    if targets.len() > MAX_TARGETS {
        problems.push(format!("The list has {} pull requests, and one run takes {MAX_TARGETS} at most. Split it into shorter lists.", targets.len()));
    }
    Parsed { targets, problems, folded }
}

enum ListRead {
    Lines(Vec<String>),
    Unreadable,
    TooLong,
}

fn read_list(path: &str) -> ListRead {
    let Ok(bytes) = std::fs::read(path) else { return ListRead::Unreadable };
    let text = String::from_utf8_lossy(&bytes);
    if text.encode_utf16().count() > MAX_LIST_CHARS {
        return ListRead::TooLong;
    }
    ListRead::Lines(text.split('\n').map(str::to_string).collect())
}

pub(crate) struct Draft {
    pub path: String,
    pub raw: Vec<u8>,
    pub sha256: String,
    pub bytes: u64,
    pub text: String,
}

pub(crate) enum DraftRead {
    Ready(Draft),
    NotText,
    Blank,
    RealPath(String),
    Refused(&'static str),
}

fn same_path(given: &Path, real: &Path) -> bool {
    let given = given.to_string_lossy();
    let real = real.to_string_lossy();
    if given == real {
        return true;
    }
    for (from, to) in [("/tmp/", "/private/tmp/"), ("/var/", "/private/var/"), ("/etc/", "/private/etc/")] {
        if let Some(rest) = given.strip_prefix(from) {
            return format!("{to}{rest}") == real;
        }
    }
    false
}

pub(crate) fn read_draft(cwd: &Path, given: &str) -> DraftRead {
    let path = cwd.join(given);
    let meta = match std::fs::metadata(&path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return DraftRead::Refused("does not exist"),
        Err(_) => return DraftRead::Refused("could not be read"),
    };
    if !meta.is_file() {
        return DraftRead::Refused("is not a regular file");
    }
    if meta.len() > REVIEW_MD_LIMIT - 1 {
        return DraftRead::Refused("is too large to send");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() > 1 {
            return DraftRead::Refused("has multiple hard links; copy it to a plain file first");
        }
    }
    let Ok(real) = crate::platform::canonicalize(&path) else { return DraftRead::Refused("could not be resolved to a real path") };
    let lexical = config::normalize_lexically(&path);
    if !same_path(&lexical, &real) {
        return DraftRead::RealPath(real.to_string_lossy().into_owned());
    }
    let Ok(raw) = std::fs::read(&real) else { return DraftRead::Refused("could not be read") };
    if raw.len() as u64 > REVIEW_MD_LIMIT - 1 {
        return DraftRead::Refused("is too large to send");
    }
    let Ok(text) = String::from_utf8(raw.clone()) else { return DraftRead::NotText };
    if text.contains('\0') {
        return DraftRead::NotText;
    }
    if text.trim().is_empty() {
        return DraftRead::Blank;
    }
    use sha2::Digest;
    let sha256 = sha2::Sha256::digest(&raw).iter().map(|byte| format!("{byte:02x}")).collect();
    DraftRead::Ready(Draft { path: real.to_string_lossy().into_owned(), bytes: raw.len() as u64, raw, sha256, text })
}

enum Lookup {
    Merged(String),
    LeftOut(String),
    GhMissing,
}

fn find_gh() -> Option<PathBuf> {
    let path = crate::runtime_env::var_os("PATH")?;
    std::env::split_paths(&path).map(|dir| dir.join("gh")).find(|candidate| candidate.is_file())
}

async fn look_up(target: &Target, cancel: &CancellationToken) -> Lookup {
    if !is_github(&target.host) {
        return Lookup::LeftOut(format!("it is on {}, and this command reviews only pull requests on github.com", target.host));
    }
    let Some(gh) = find_gh() else { return Lookup::GhMissing };
    let mut command = crate::platform::command_async(gh);
    command
        .args([
            "pr",
            "view",
            &target.number.to_string(),
            "--repo",
            &format!("{}/{}/{}", target.host, target.owner, target.name),
            "--json",
            "state,mergeCommit,additions,deletions,changedFiles",
        ])
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let output = tokio::select! {
        output = tokio::time::timeout(Duration::from_secs(10), command.output()) => output,
        _ = cancel.cancelled() => return Lookup::LeftOut("the run was stopped".into()),
    };
    let output = match output {
        Err(_) => return Lookup::LeftOut("GitHub did not answer in time, so try it again".into()),
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => return Lookup::GhMissing,
        Ok(Err(_)) => return Lookup::LeftOut("the GitHub CLI could not look it up and gave no reason".into()),
        Ok(Ok(output)) => output,
    };
    if output.status.code() == Some(127) {
        return Lookup::GhMissing;
    }
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let parsed: Option<Value> = output.status.success().then(|| serde_json::from_slice(&output.stdout).ok()).flatten();
    let pr = parsed.filter(|pr| {
        pr.get("state").is_some_and(Value::is_string)
            && pr.get("mergeCommit").is_some_and(|commit| commit.is_null() || commit.get("oid").is_some_and(Value::is_string))
            && ["additions", "deletions", "changedFiles"].iter().all(|key| pr.get(*key).is_some_and(Value::is_number))
    });
    let Some(pr) = pr else {
        let last = clip(stderr.trim().split('\n').next_back().unwrap_or(""), 160);
        return Lookup::LeftOut(if stderr.contains("gh auth login") {
            "the GitHub CLI is not signed in (run gh auth login)".into()
        } else if last.is_empty() {
            "the GitHub CLI could not look it up and gave no reason".into()
        } else {
            format!("the GitHub CLI could not look it up: {last}")
        });
    };
    let state = pr.get("state").and_then(Value::as_str).unwrap_or("");
    if state != "MERGED" {
        return Lookup::LeftOut(if state == "OPEN" { "it is still open".into() } else { "it was closed without being merged".into() });
    }
    let oid = pr.pointer("/mergeCommit/oid").and_then(Value::as_str).unwrap_or("");
    if oid.len() != 40 || !oid.chars().all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)) {
        return Lookup::LeftOut("GitHub shows no merge commit for it, so there's no commit to review".into());
    }
    let (max_files, max_lines) = diff_limits();
    let number = |key: &str| pr.get(key).and_then(Value::as_f64).unwrap_or(0.0) as u64;
    let files = number("changedFiles");
    let lines = number("additions") + number("deletions");
    if files > max_files || lines > max_lines {
        return Lookup::LeftOut(format!(
            "it is too large for ultrareview ({} {}, {} {}; the limit is {} {} and {} {})",
            grouped(files),
            pl(files, "file", "files"),
            grouped(lines),
            pl(lines, "line", "lines"),
            grouped(max_files),
            pl(max_files, "file", "files"),
            grouped(max_lines),
            pl(max_lines, "line", "lines")
        ));
    }
    Lookup::Merged(oid.to_string())
}

enum Scratch {
    Ready { root: PathBuf, repository: PathBuf, review_md: Option<PathBuf> },
    LeftOut(String),
    GitMissing,
}

async fn scratch_repository(url: &str, draft: Option<&[u8]>) -> Scratch {
    let failed = || Scratch::LeftOut("a temporary folder for it could not be set up".into());
    let base = crate::temp_root::base();
    let root = base.join(format!("claude-ultrareview-eval-{:08x}", super::rand_u64() as u32));
    if std::fs::create_dir(&root).is_err() {
        return failed();
    }
    let repository = root.join("repository");
    let git = |cwd: &Path, args: Vec<String>| {
        let mut command = crate::platform::command_async("git");
        command.args(args).current_dir(cwd).stdin(std::process::Stdio::null()).kill_on_drop(true);
        crate::sandbox::helper_env::launch(&mut command);
        command
    };
    let mut ready = false;
    let outcome = async {
        let init = git(&root, vec!["init".into(), "--quiet".into(), "--template=".into(), repository.to_string_lossy().into_owned()]).output();
        let init = match tokio::time::timeout(Duration::from_secs(30), init).await {
            Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => return Scratch::GitMissing,
            Ok(Ok(output)) => output,
            _ => return failed(),
        };
        if init.status.code() == Some(127) {
            return Scratch::GitMissing;
        }
        if !init.status.success() {
            crate::skills::debug_log_line(&format!(
                "ultrareview eval: git init failed (code {}): {}",
                init.status.code().unwrap_or(-1),
                clip(&String::from_utf8_lossy(&init.stderr), 160)
            ));
            return failed();
        }
        let origin = format!("{}.git", &url[..url.rfind("/pull/").unwrap_or(url.len())]);
        let remote = git(&repository, vec!["remote".into(), "add".into(), "origin".into(), origin]).output();
        match tokio::time::timeout(Duration::from_secs(30), remote).await {
            Ok(Ok(output)) if output.status.success() => {}
            _ => return failed(),
        }
        let mut review_md = None;
        if let Some(draft) = draft {
            let real = crate::platform::canonicalize(&root).unwrap_or_else(|_| root.clone()).join("REVIEW.md");
            if super::write_private_new(&real, draft).is_err() {
                return failed();
            }
            review_md = Some(real);
        }
        ready = true;
        Scratch::Ready { root: root.clone(), repository: repository.clone(), review_md }
    }
    .await;
    if !ready {
        let _ = std::fs::remove_dir_all(&root);
    }
    outcome
}

struct Outcome {
    session_id: Option<String>,
    minutes: Option<u64>,
    findings: Vec<Value>,
    outcome: &'static str,
    detail: String,
}

fn parse_findings(stdout: &str) -> Option<Vec<Value>> {
    let value: Value = serde_json::from_str(stdout.trim()).ok()?;
    let items = value.as_array()?;
    let mut findings = Vec::new();
    for item in items {
        let item = item.as_object()?;
        let mut kept = Map::new();
        for key in ["file_path", "start_line", "end_line", "severity", "pr_comment", "reasoning"] {
            match (key, item.get(key)) {
                ("start_line" | "end_line", Some(Value::Number(number))) => {
                    kept.insert(key.into(), Value::Number(number.clone()));
                }
                ("file_path" | "severity" | "pr_comment" | "reasoning", Some(Value::String(text))) => {
                    let clean: String = crate::policy_helpers::strip_ansi(text)
                        .replace("\r\n", "\n")
                        .replace(['\r', '\u{85}', '\u{2028}', '\u{2029}'], "\n")
                        .chars()
                        .filter(|c| matches!(c, '\n' | '\t' | '\u{200c}' | '\u{200d}' | '\u{fe0f}') || !(c.is_control() || invisible(*c) || FORMAT.is_match(&c.to_string())))
                        .collect();
                    kept.insert(key.into(), Value::String(clean));
                }
                _ => {}
            }
        }
        findings.push(Value::Object(kept));
    }
    Some(findings)
}

fn printed_error(stdout: &str) -> Option<String> {
    let value: Value = serde_json::from_str(stdout.trim()).ok()?;
    value.as_object()?.get("error")?.as_str().map(str::to_string)
}

#[allow(clippy::too_many_arguments)]
fn classify(session: Option<&str>, stopped: bool, timed_out: bool, exit: Option<i32>, stdout: &str, stderr: &str) -> (&'static str, String) {
    let trace = session.map(|id| format!(" Its session id, for tracing it or its bill, is {id}.")).unwrap_or_default();
    let maybe = if session.is_none() {
        " If the review had already launched, it may be billed.".to_string()
    } else {
        format!(" The review may still be running in the cloud, and may be billed.{trace}")
    };
    if stopped {
        return ("pending", format!("The run was stopped.{maybe}"));
    }
    if timed_out {
        return ("timed_out", format!("No result came in time.{maybe}"));
    }
    let lines: Vec<String> = crate::policy_helpers::strip_ansi(stderr).trim_end().split('\n').map(str::to_string).collect();
    let from = lines.iter().rposition(|line| line.starts_with("Ultrareview ")).unwrap_or(0);
    let tail = &lines[from..];
    if tail.iter().any(|line| line.starts_with(STOPPED_WAITING)) {
        let first = clip(tail.first().map(String::as_str).unwrap_or(""), DETAIL_MAX);
        return ("timed_out", format!("{}.{maybe}", first.strip_suffix('.').unwrap_or(&first)));
    }
    let error = printed_error(stdout);
    let ends_word = regex::Regex::new(r"[\p{L}\p{N})]$").expect("word end");
    let said = clip(
        &error.clone().unwrap_or_else(|| {
            tail.iter()
                .enumerate()
                .map(|(index, line)| if index + 1 < tail.len() && ends_word.is_match(line) { format!("{line}.") } else { line.clone() })
                .collect::<Vec<_>>()
                .join(" ")
        }),
        DETAIL_MAX,
    );
    let launch_line = tail.first().is_some_and(|line| line.starts_with("Ultrareview "));
    if session.is_some() || error.is_some() {
        let told = !said.is_empty() && (error.is_some() || exit.is_some_and(|code| code <= 128) && launch_line);
        let outcome = if told || exit == Some(0) || session.is_none() { "failed" } else { "timed_out" };
        let detail = if told {
            format!("{}. The review may still be billed.{trace}", said.strip_suffix('.').unwrap_or(&said))
        } else if exit == Some(0) {
            format!("The review ended, but it gave no list of findings. It may still be billed.{trace}")
        } else {
            format!("The local process for this review ended without saying why.{maybe}")
        };
        return (outcome, detail);
    }
    if exit.is_some() && tail.first().is_some_and(|line| line.starts_with(prelaunch::COULD_NOT_LAUNCH)) {
        return ("not_started", said);
    }
    let detail = if exit.is_some() && !said.is_empty() {
        format!("{}.{maybe}", said.strip_suffix('.').unwrap_or(&said))
    } else {
        ENDED_UNSAID.to_string()
    };
    ("failed", detail)
}

async fn run_review(
    repository: &Path,
    url: &str,
    record: &Path,
    cancel: &CancellationToken,
    on_launch: impl FnOnce(String),
    review_md: Option<&Path>,
) -> Outcome {
    let started = Instant::now();
    let wait = super::client_wait_minutes() as u64;
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("claude"));
    let mut command = crate::platform::command_async(exe);
    command
        .args(["ultrareview", url, "--no-post", "--trust-workspace", "--json", "--timeout", &wait.to_string()])
        .current_dir(repository)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("CLAUDE_CODE_ULTRAREVIEW_LAUNCH_RECORD", record)
        .env("CLAUDE_CODE_ULTRAREVIEW_PR_AS_MERGED", "1")
        .env_remove("CLAUDECODE")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    match review_md {
        Some(path) => command.env("CLAUDE_CODE_ULTRAREVIEW_REVIEW_MD_FILE", path),
        None => command.env_remove("CLAUDE_CODE_ULTRAREVIEW_REVIEW_MD_FILE"),
    };
    let base = Outcome { session_id: None, minutes: None, findings: Vec::new(), outcome: "failed", detail: ENDED_UNSAID.into() };
    let Ok(child) = command.spawn() else { return base };
    let done = CancellationToken::new();
    let finished = done.clone();
    let child_cancel = cancel.clone();
    let limit = Duration::from_secs((wait + CHILD_SLACK_MINUTES) * 60);
    let runner = tokio::spawn(async move {
        let mut child = child;
        let mut stdout = child.stdout.take();
        let mut stderr = child.stderr.take();
        let read = |pipe: Option<tokio::process::ChildStdout>| async move {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = tokio::io::AsyncReadExt::read_to_end(&mut pipe, &mut bytes).await;
            }
            bytes.truncate(CHILD_MAX_OUTPUT);
            bytes
        };
        let read_err = |pipe: Option<tokio::process::ChildStderr>| async move {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = tokio::io::AsyncReadExt::read_to_end(&mut pipe, &mut bytes).await;
            }
            bytes.truncate(CHILD_MAX_OUTPUT);
            bytes
        };
        let out_task = tokio::spawn(read(stdout.take()));
        let err_task = tokio::spawn(read_err(stderr.take()));
        let (status, timed_out) = tokio::select! {
            status = child.wait() => (status.ok(), false),
            _ = tokio::time::sleep(limit) => { let _ = child.kill().await; (child.wait().await.ok(), true) }
            _ = child_cancel.cancelled() => { let _ = child.kill().await; (child.wait().await.ok(), false) }
        };
        let out = out_task.await.unwrap_or_default();
        let err = err_task.await.unwrap_or_default();
        finished.cancel();
        (status, timed_out, String::from_utf8_lossy(&out).into_owned(), String::from_utf8_lossy(&err).into_owned())
    });
    let mut session: Option<String> = None;
    loop {
        let ended = done.is_cancelled();
        let read = std::fs::read_to_string(record).unwrap_or_default();
        let id = clip(&read, 160);
        if !id.is_empty() {
            session = Some(id);
            break;
        }
        if ended {
            break;
        }
        tokio::select! {
            _ = tokio::time::sleep(RECORD_POLL) => {}
            _ = done.cancelled() => {}
        }
    }
    if let Some(id) = &session {
        on_launch(id.clone());
    }
    let (status, timed_out, stdout, stderr) = runner.await.unwrap_or((None, false, String::new(), String::new()));
    if let Some(findings) = parse_findings(&stdout) {
        return Outcome {
            session_id: session,
            minutes: Some(((started.elapsed().as_millis() as f64 / 60_000.0).ceil() as u64).max(1)),
            findings,
            outcome: "reviewed",
            detail: String::new(),
        };
    }
    let exit = status.and_then(|status| status.code().or_else(|| {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            status.signal().map(|signal| 128 + signal)
        }
        #[cfg(not(unix))]
        {
            None
        }
    }));
    let (outcome, detail) = classify(session.as_deref(), cancel.is_cancelled(), timed_out, exit, &stdout, &stderr);
    Outcome { session_id: session, minutes: None, findings: Vec::new(), outcome, detail }
}

#[allow(clippy::too_many_arguments)]
fn notice(
    to_review: &[String],
    starts: usize,
    max_cost_given: bool,
    left_out: &[(String, String)],
    typical: Option<i64>,
    credits_left: Option<f64>,
    at_once: usize,
    draft: Option<(&str, u64)>,
) -> String {
    let count = to_review.len();
    let e = starts as u64;
    let mut lines: Vec<String> = Vec::new();
    if count > 0 {
        lines.push(if starts < count {
            format!("To be reviewed, in this order until {starts} {} started:", pl(e, "has", "have"))
        } else {
            "To be reviewed:".into()
        });
        lines.extend(to_review.iter().map(|url| format!("  {url}")));
    }
    if !left_out.is_empty() {
        let n = left_out.len();
        lines.push(if count == 0 {
            format!(
                "Nothing was started: {}:",
                if n == 1 { "your pull request can't be reviewed".to_string() } else { format!("none of your {n} pull requests can be reviewed") }
            )
        } else {
            format!("{n} of your {} pull requests {} left out:", count + n, pl(n as u64, "is", "are"))
        });
        lines.extend(left_out.iter().map(|(name, why)| format!("  {name}: {why}")));
    }
    if count == 0 {
        return format!("{}\n", lines.join("\n"));
    }
    let note = cost_note();
    lines.push(if starts == 1 {
        "This runs 1 review, at the cost of one ultrareview.".into()
    } else {
        format!("This runs {starts} reviews: about {starts} times the cost of one ultrareview.")
    });
    lines.push(match typical {
        None => format!("Rough estimate: {}{note}.", if starts == 1 { String::new() } else { format!("{starts} times ") }),
        Some(cost) => format!(
            "Rough estimate: {} USD. One review usually costs {note}, and a large pull request costs more.",
            prelaunch::money_whole((starts as i64 * cost * 100) as f64, "USD")
        ),
    });
    if let (true, Some(cost)) = (max_cost_given, typical) {
        let each = prelaunch::money_whole((cost * 100) as f64, "USD");
        lines.push(format!(
            "{} The bill can still go over --max-cost.",
            if starts < count {
                format!("--max-cost covers {starts} of the {count} reviews that could run, at {each} each, so no more than {starts} will start.")
            } else {
                format!("--max-cost counts each review at {each}, so it holds none back.")
            }
        ));
    }
    lines.push(format!(
        "On Pro and Max, {} uses a free ultrareview if this account has one left. With none left, or on any other plan, it bills as usage credits.",
        if starts == 1 { "the review" } else { "each review" }
    ));
    lines.push("A review that bills can't run if usage credits are off or run out, or a spend limit is reached. If that happens during a review, it can stop early, and what it has used stays billed, even past the limit.".into());
    if let (Some(cost), Some(left)) = (typical, credits_left) {
        if left < (starts as i64 * cost * 100) as f64 {
            let shown = if left < 100.0 { "Less than $1".to_string() } else { format!("About {}", prelaunch::money_whole((left / 100.0).floor() * 100.0, "USD")) };
            let fits = (left / (cost * 100) as f64).floor() as u64;
            lines.push(format!(
                "{shown} of usage credits left: {}.",
                if fits == 0 { "less than one review usually costs".to_string() } else { format!("enough for about {fits} of these {starts}") }
            ));
        }
    }
    let takes = duration_note();
    if starts > 1 {
        let rounds = starts.div_ceil(at_once);
        lines.push(format!(
            "One review takes {takes}. {}",
            if rounds == 1 {
                format!("{} run at the same time, so the run takes about that long.", if starts == 2 { "Both".to_string() } else { format!("All {starts}") })
            } else {
                format!("{at_once} {} at a time, so all {starts} take about {rounds} times that.", pl(at_once as u64, "runs", "run"))
            }
        ));
    }
    if starts > GIVE_UP_NEIGHBOURS.max(at_once.min(LAUNCHING_AT_ONCE)) {
        lines.push(format!(
            "If {GIVE_UP_NEIGHBOURS} reviews next to each other in the list{} give no result, no more start.{}",
            if starts > GIVE_UP_SINCE_SUCCESS { format!(", or {GIVE_UP_SINCE_SUCCESS} with no success in between,") } else { String::new() },
            if at_once == 1 { String::new() } else { format!(" Those already running, up to {}, are still billed.", (starts - 1).min(at_once)) }
        ));
    }
    lines.push(format!(
        "{} runs in a cloud session of the Claude account signed in on this computer. That session clones the pull request's repository from github.com, so a GitHub account that can read it must be connected to that Claude account.",
        if starts == 1 { "The review" } else { "Each review" }
    ));
    if let Some((name, bytes)) = draft {
        lines.push(format!(
            "\"{name}\" ({} {}) goes to {} as a draft REVIEW.md.",
            grouped(bytes),
            pl(bytes, "byte", "bytes"),
            if starts == 1 { "that session" } else { "each of those sessions" }
        ));
        lines.push("The service limits how many reviews with a draft one person can start in a day. It refuses a review over that limit and doesn't bill it.".into());
    }
    format!("{}\n", lines.join("\n"))
}

enum RunEnd {
    NotStarted { reason: &'static str, message: String },
    Ran { report: Value, left_out: usize, held_back: usize, written: bool },
}

fn accept_cost(notice: &str, draft_begins: Option<&[String]>, starts: usize) -> Result<(), (&'static str, String)> {
    if trust::inside_session() {
        return Err(("in_session", format!("{notice}Nothing was started: this shell looks like part of a Claude Code session, and only a person can accept the cost. To accept it, a person should run this in a new terminal window, outside Claude Code and any tmux or screen that it started.")));
    }
    if !trust::can_prompt() {
        return Err(("no_prompt", format!("{notice}Nothing was started: this run can't ask you to accept the cost, because it is in CI or in demo mode (IS_DEMO), or its input or output isn't a terminal. Run it yourself in a terminal, with no pipes and with CI and IS_DEMO unset, and answer the question.")));
    }
    let preamble = match draft_begins {
        None => notice.to_string(),
        Some(lines) if lines.is_empty() => format!("{notice}Check that the draft is the file you mean: all of its text is sent. No line of it begins with visible text, so none is shown here. Open the file before you answer.\n"),
        Some(lines) => format!(
            "{notice}Check that the draft is the file you mean: all of its text is sent. It begins (what looks like a secret is hidden here, but is sent):\n{}",
            lines.iter().map(|line| format!("  {line}\n")).collect::<String>()
        ),
    };
    {
        use std::io::Write;
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(preamble.as_bytes());
        let _ = out.flush();
    }
    let question = format!("Start {starts} {}?", pl(starts as u64, "review", "reviews"));
    match trust::ask_yes_no(&question, trust::ANSWER_GRACE_MS, &preamble, None) {
        trust::Answer::Yes => Ok(()),
        _ => Err(("declined", "Nothing was started, so nothing is billed.".into())),
    }
}

fn write_report(path: &Path, report: &Value) -> bool {
    let text = format!("{}\n", serde_json::to_string_pretty(report).unwrap_or_default());
    std::fs::write(path, text).is_ok()
}

struct RunInput<'a> {
    targets: Vec<Target>,
    report_path: PathBuf,
    max_cost: Option<f64>,
    credits_left: Option<f64>,
    draft: Option<(&'a Draft, String, Vec<String>)>,
    cancel: CancellationToken,
}

async fn run_all(input: RunInput<'_>) -> RunEnd {
    let typical = typical_cost_usd();
    let allowed = match input.max_cost {
        None => usize::MAX,
        Some(cost) => match typical {
            None => 0,
            Some(each) => (cost / each as f64).floor().max(0.0) as usize,
        },
    };
    if allowed == 0 {
        return RunEnd::NotStarted {
            reason: "max_cost_unusable",
            message: match typical {
                None => "Nothing was started: --max-cost can't be applied, because no typical review cost is known for this account. Run this again without --max-cost.".into(),
                Some(each) => format!("Nothing was started: --max-cost is below what one review usually costs, about ${each}. Raise it, or run this again without it."),
            },
        };
    }
    let affordable = match (typical, input.credits_left) {
        (Some(each), Some(left)) => ((left / (each * 100) as f64).floor() as usize).max(1),
        _ => usize::MAX,
    };
    let at_once = MAX_AT_ONCE.min(allowed).min(affordable);
    let gate = Arc::new(Semaphore::new(LAUNCHING_AT_ONCE));
    let mut lookups = Vec::new();
    for target in &input.targets {
        let target = target.clone();
        let gate = gate.clone();
        let cancel = input.cancel.clone();
        lookups.push(tokio::spawn(async move {
            let _slot = gate.acquire_owned().await;
            look_up(&target, &cancel).await
        }));
    }
    let mut found = Vec::new();
    for lookup in lookups {
        found.push(lookup.await.unwrap_or(Lookup::LeftOut("the GitHub CLI could not look it up and gave no reason".into())));
    }
    if input.cancel.is_cancelled() {
        return RunEnd::NotStarted { reason: "stopped", message: "Stopped. Nothing was started, so nothing is billed.".into() };
    }
    if found.iter().any(|lookup| matches!(lookup, Lookup::GhMissing)) {
        return RunEnd::NotStarted {
            reason: "gh_missing",
            message: "Nothing was started: gh, the GitHub CLI, was not found. Install it, run gh auth login, then run this again.".into(),
        };
    }
    let mut to_review: Vec<String> = Vec::new();
    let mut left_out: Vec<(String, String)> = Vec::new();
    let mut entries: Vec<Map<String, Value>> = Vec::new();
    let mut by_merge: HashMap<String, String> = HashMap::new();
    for (target, lookup) in input.targets.iter().zip(&found) {
        let name = format!("{}/{}#{}", target.owner, target.name, target.number);
        let merge = match lookup {
            Lookup::Merged(oid) => Some(oid.clone()),
            _ => None,
        };
        let key = merge.as_ref().map(|oid| format!("{oid}#{}", target.number)).unwrap_or_default();
        let why = match lookup {
            Lookup::LeftOut(why) => why.clone(),
            _ => by_merge.get(&key).map(|first| format!("it is the same pull request as {first}")).unwrap_or_default(),
        };
        let url = format!("https://{}/{}/{}/pull/{}", target.host, target.owner, target.name, target.number);
        if why.is_empty() {
            by_merge.insert(key, name.clone());
            to_review.push(url.clone());
        } else {
            left_out.push((name, why.clone()));
        }
        let mut entry = Map::new();
        entry.insert("url".into(), json!(url));
        entry.insert("repository".into(), json!(format!("{}/{}", target.owner, target.name)));
        entry.insert("number".into(), json!(target.number));
        entry.insert("merge_commit".into(), merge.map_or(Value::Null, Value::String));
        entry.insert("session_id".into(), Value::Null);
        entry.insert("outcome".into(), json!(if why.is_empty() { "pending" } else { "not_started" }));
        entry.insert("outcome_detail".into(), json!(if why.is_empty() { String::new() } else { sentence(&why) }));
        entry.insert("minutes".into(), Value::Null);
        entry.insert("note".into(), json!(target.note));
        entry.insert("findings".into(), json!([]));
        entries.push(entry);
    }
    let starts = to_review.len().min(allowed);
    let draft_shown = input.draft.as_ref().map(|(draft, shown, _)| (shown.as_str(), draft.bytes));
    let text = notice(&to_review, starts, input.max_cost.is_some(), &left_out, typical, input.credits_left, at_once, draft_shown);
    if to_review.is_empty() {
        return RunEnd::NotStarted { reason: "none_can_run", message: text };
    }
    let begins = input.draft.as_ref().map(|(_, _, lines)| lines.as_slice());
    let accepted = tokio::task::block_in_place(|| accept_cost(&text, begins, starts));
    if let Err((reason, message)) = accepted {
        return if input.cancel.is_cancelled() {
            RunEnd::NotStarted { reason: "stopped", message: "Stopped. Nothing was started, so nothing is billed.".into() }
        } else {
            RunEnd::NotStarted { reason, message }
        };
    }
    let mut report = Map::new();
    report.insert("schema_version".into(), json!(SCHEMA_VERSION));
    report.insert("claude_code_version".into(), json!(config::VERSION));
    report.insert("started_at".into(), json!(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)));
    if let Some((draft, _, _)) = &input.draft {
        report.insert("review_md_sent".into(), json!({"source": "draft", "sha256": draft.sha256, "bytes": draft.bytes}));
    }
    report.insert("pull_requests".into(), Value::Array(entries.iter().cloned().map(Value::Object).collect()));
    let path = input.report_path.clone();
    let created = super::write_private_new(&path, b"");
    let first_write = created.as_ref().is_ok() && {
        let ok = write_report(&path, &Value::Object(report.clone()));
        if !ok {
            let _ = std::fs::remove_file(&path);
        }
        ok
    };
    if !first_write {
        let exists = matches!(&created, Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists);
        return RunEnd::NotStarted {
            reason: "report_unwritable",
            message: if exists {
                format!("Nothing was started: {} already exists. Give another name with --output.", path.display())
            } else {
                format!("Nothing was started: {} can't be written. Check that its folder exists and that you can write to it.", path.display())
            },
        };
    }
    super::print_out(&format!("Started. A review usually takes {}. Results will appear here and in {}.\n", duration_note(), path.display()));

    struct Shared {
        report: Map<String, Value>,
        entries: Vec<Map<String, Value>>,
        failed: HashSet<usize>,
        since_success: usize,
        written: bool,
    }
    let shared = Arc::new(AsyncMutex::new(Shared { report, entries, failed: HashSet::new(), since_success: 0, written: true }));
    let started_count = Arc::new(AtomicUsize::new(0));
    let held_back = Arc::new(AtomicUsize::new(0));
    let give_up = Arc::new(AtomicBool::new(false));
    let no_git = Arc::new(AtomicBool::new(false));
    let launching = Arc::new(Semaphore::new(LAUNCHING_AT_ONCE));
    let running = Arc::new(Semaphore::new(at_once));
    let wanted: HashSet<String> = to_review.iter().cloned().collect();
    let raw_draft: Option<Arc<Vec<u8>>> = input.draft.as_ref().map(|(draft, _, _)| Arc::new(draft.raw.clone()));

    async fn save(shared: &Arc<AsyncMutex<Shared>>, path: &Path) {
        let mut state = shared.lock().await;
        let mut report = state.report.clone();
        report.insert("pull_requests".into(), Value::Array(state.entries.iter().cloned().map(Value::Object).collect()));
        let ok = write_report(path, &Value::Object(report));
        state.written = state.written && ok;
        if ok {
            state.written = true;
        }
    }

    let mut tasks = Vec::new();
    for (index, lookup) in found.into_iter().enumerate() {
        let Lookup::Merged(_) = lookup else { continue };
        let url = { shared.lock().await.entries[index].get("url").and_then(Value::as_str).unwrap_or("").to_string() };
        if !wanted.contains(&url) {
            continue;
        }
        let (shared, started_count, held_back, give_up, no_git, launching, running, cancel, raw_draft, path) = (
            shared.clone(),
            started_count.clone(),
            held_back.clone(),
            give_up.clone(),
            no_git.clone(),
            launching.clone(),
            running.clone(),
            input.cancel.clone(),
            raw_draft.clone(),
            path.clone(),
        );
        tasks.push(tokio::spawn(async move {
            let _run = running.acquire_owned().await;
            let launch = Arc::new(std::sync::Mutex::new(Some(launching.acquire_owned().await)));
            let mut launched_here = false;
            let outcome: Outcome = if cancel.is_cancelled() {
                Outcome { session_id: None, minutes: None, findings: Vec::new(), outcome: "not_started", detail: NOT_STARTED_STOPPED.into() }
            } else if no_git.load(Ordering::SeqCst) {
                Outcome { session_id: None, minutes: None, findings: Vec::new(), outcome: "not_started", detail: NOT_STARTED_NO_GIT.into() }
            } else if give_up.load(Ordering::SeqCst) {
                Outcome { session_id: None, minutes: None, findings: Vec::new(), outcome: "not_started", detail: NOT_STARTED_GIVE_UP.into() }
            } else if started_count.load(Ordering::SeqCst) >= allowed {
                held_back.fetch_add(1, Ordering::SeqCst);
                Outcome { session_id: None, minutes: None, findings: Vec::new(), outcome: "not_started", detail: "Not started: --max-cost allows no more reviews.".into() }
            } else {
                started_count.fetch_add(1, Ordering::SeqCst);
                match scratch_repository(&url, raw_draft.as_deref().map(Vec::as_slice)).await {
                    Scratch::Ready { root, repository, review_md } => {
                        launched_here = !give_up.load(Ordering::SeqCst);
                        let outcome = if launched_here {
                            let release = launch.clone();
                            let shared_launch = shared.clone();
                            let path_launch = path.clone();
                            let record = root.join("launched");
                            let (tx, rx) = tokio::sync::oneshot::channel::<String>();
                            let saver = tokio::spawn(async move {
                                if let Ok(id) = rx.await {
                                    {
                                        let mut state = shared_launch.lock().await;
                                        state.entries[index].insert("session_id".into(), Value::String(id));
                                    }
                                    save(&shared_launch, &path_launch).await;
                                }
                            });
                            let outcome = run_review(&repository, &url, &record, &cancel, move |id| {
                                if let Ok(mut slot) = release.lock() {
                                    slot.take();
                                }
                                let _ = tx.send(id);
                            }, review_md.as_deref())
                            .await;
                            let _ = saver.await;
                            outcome
                        } else {
                            Outcome { session_id: None, minutes: None, findings: Vec::new(), outcome: "not_started", detail: NOT_STARTED_GIVE_UP.into() }
                        };
                        if outcome.outcome == "not_started" {
                            started_count.fetch_sub(1, Ordering::SeqCst);
                        }
                        if let Err(error) = std::fs::remove_dir_all(&root) {
                            crate::skills::debug_log_line(&format!("ultrareview eval: could not remove {}: {error}", root.display()));
                        }
                        outcome
                    }
                    other => {
                        started_count.fetch_sub(1, Ordering::SeqCst);
                        let missing = matches!(other, Scratch::GitMissing);
                        if missing {
                            no_git.store(true, Ordering::SeqCst);
                        }
                        let why = match other {
                            Scratch::LeftOut(why) => why,
                            _ => String::new(),
                        };
                        let detail = if cancel.is_cancelled() {
                            NOT_STARTED_STOPPED.to_string()
                        } else if missing {
                            NOT_STARTED_NO_GIT.to_string()
                        } else {
                            sentence(&format!("Not started: {why}"))
                        };
                        Outcome { session_id: None, minutes: None, findings: Vec::new(), outcome: "not_started", detail }
                    }
                }
            };
            if let Ok(mut slot) = launch.lock() {
                slot.take();
            }
            let line = {
                let mut state = shared.lock().await;
                let entry = &mut state.entries[index];
                if outcome.session_id.is_some() || entry.get("session_id").is_some_and(Value::is_null) {
                    entry.insert("session_id".into(), outcome.session_id.clone().map_or(Value::Null, Value::String));
                }
                entry.insert("minutes".into(), outcome.minutes.map_or(Value::Null, |minutes| json!(minutes)));
                entry.insert("findings".into(), Value::Array(outcome.findings.clone()));
                entry.insert("outcome".into(), json!(outcome.outcome));
                entry.insert("outcome_detail".into(), json!(outcome.detail));
                let repository = entry.get("repository").and_then(Value::as_str).unwrap_or("").to_string();
                let number = entry.get("number").cloned().unwrap_or(Value::Null);
                if outcome.outcome == "reviewed" {
                    state.since_success = 0;
                } else if matches!(outcome.outcome, "failed" | "timed_out") || (launched_here && outcome.outcome == "not_started") {
                    state.failed.insert(index);
                    state.since_success += 1;
                }
                if state.since_success >= GIVE_UP_SINCE_SUCCESS {
                    give_up.store(true, Ordering::SeqCst);
                }
                let mut neighbours = 0;
                for (at, entry) in state.entries.iter().enumerate() {
                    if state.failed.contains(&at) {
                        neighbours += 1;
                        if neighbours >= GIVE_UP_NEIGHBOURS {
                            give_up.store(true, Ordering::SeqCst);
                        }
                    } else if entry.get("outcome").and_then(Value::as_str) != Some("not_started") {
                        neighbours = 0;
                    }
                }
                let found = outcome.findings.len() as u64;
                format!(
                    "{repository}#{number}: {}\n",
                    if outcome.outcome == "reviewed" {
                        format!("reviewed in {} min, {found} {}", outcome.minutes.unwrap_or(1), pl(found, "finding", "findings"))
                    } else {
                        outcome.detail.clone()
                    }
                )
            };
            super::print_out(&line);
            save(&shared, &path).await;
        }));
    }
    for task in tasks {
        let _ = task.await;
    }
    let state = shared.lock().await;
    let mut report = state.report.clone();
    report.insert("pull_requests".into(), Value::Array(state.entries.iter().cloned().map(Value::Object).collect()));
    RunEnd::Ran { report: Value::Object(report), left_out: left_out.len(), held_back: held_back.load(Ordering::SeqCst), written: state.written }
}

pub(crate) struct EvalArgs<'a> {
    pub target: &'a str,
    pub extra: &'a [String],
    pub list: Option<&'a str>,
    pub output: Option<&'a str>,
    pub max_cost: Option<&'a str>,
    pub review_md: Option<&'a str>,
    pub review_flags: bool,
}

fn eval_enabled() -> bool {
    super::available() && super::review_config().get("eval_enabled") == Some(&Value::Bool(true))
}

pub(crate) async fn handle(cwd: &Path, args: &EvalArgs<'_>) -> Option<i32> {
    if args.target != "eval" || !eval_enabled() {
        for (flag, given) in [("--list", args.list), ("--output", args.output), ("--max-cost", args.max_cost), ("--review-md", args.review_md)] {
            if given.is_some() {
                return refuse(&format!("error: unknown option '{flag}'"));
            }
        }
        if args.target == "eval" && !args.extra.is_empty() {
            return refuse(&format!(
                "error: too many arguments for 'ultrareview'. Expected 1 argument but got {}.",
                args.extra.len() + 1
            ));
        }
        return None;
    }
    if let Some(refusal) = crate::plugin_eval::org_pin_refusal().await {
        return refuse(&refusal);
    }
    crate::policy_limits::wait_for_load().await;
    if let Some(refusal) = crate::policy_limits::denied("allow_remote_sessions") {
        return refuse(&refusal);
    }
    let max_cost = args.max_cost.map(crate::daemon_client::js_number);
    let output = args.output.map(str::to_string).unwrap_or_else(|| {
        format!("ultrareview-eval-{}.json", chrono::Utc::now().format("%Y-%m-%dT%H%M%S"))
    });
    let config_home = config::config_dir();
    let inside_home = {
        let home = config::normalize_lexically(&cwd.join(&config_home)).to_string_lossy().to_lowercase();
        let report = config::normalize_lexically(&cwd.join(&output)).to_string_lossy().to_lowercase();
        report == home || report.starts_with(&format!("{}/", home.trim_end_matches('/')))
    };
    let usage = if max_cost.is_some_and(|cost| !(cost > 0.0 && cost.is_finite())) {
        "--max-cost takes a number of US dollars above 0."
    } else if args.list.is_some() && !args.extra.is_empty() {
        "Give the pull requests as arguments or with --list, not both."
    } else if args.review_flags {
        "--json, --timeout, --post, --no-post and --trust-workspace don't work with eval. Leave them out."
    } else if args.list == Some("-") {
        "--list takes a file, not \"-\": you answer a question about cost on stdin, so the list can't come in there. Put the list in a file, or give the pull requests as arguments."
    } else if inside_home {
        return refuse(&format!(
            "The report can't go in {}, Claude Code's own folder, where old files may be removed. Give another place with --output. Nothing was started.",
            config_home.display()
        ));
    } else {
        ""
    };
    if !usage.is_empty() {
        return refuse(&format!("{usage} Nothing was started."));
    }
    let items = match args.list {
        None => None,
        Some(path) => match read_list(&cwd.join(path).to_string_lossy()) {
            ListRead::Lines(lines) => Some(lines),
            ListRead::TooLong => {
                return refuse("The list is too long to be a list of pull requests. Check that --list names the right file. Nothing was started.");
            }
            ListRead::Unreadable => return refuse(&format!("{path} can't be read. Check the path. Nothing was started.")),
        },
    };
    let remote = if config::project_trusted(cwd) { super::origin_remote(cwd) } else { None };
    let remote = remote.filter(|remote| !remote.owner.contains('/'));
    let parsed = match &items {
        None => parse_targets(args.extra, false, remote.as_ref()),
        Some(lines) => parse_targets(lines, true, remote.as_ref()),
    };
    if !parsed.problems.is_empty() {
        return refuse(&format!("{}\nNothing was started.", parsed.problems.join("\n")));
    }
    let given = clip(args.review_md.unwrap_or(""), DETAIL_MAX);
    let draft = match args.review_md.map(|path| read_draft(cwd, path)) {
        None => None,
        Some(DraftRead::NotText) => {
            return refuse(&format!("\"{given}\" isn't UTF-8 text. Check that --review-md names the right file. Nothing was started."));
        }
        Some(DraftRead::Blank) => {
            return refuse(&format!("\"{given}\" is blank. Leave --review-md out to review without a REVIEW.md. Nothing was started."));
        }
        Some(DraftRead::RealPath(real)) => {
            return refuse(&format!(
                "\"{given}\" leads to \"{}\", by a symbolic link or another spelling, and --review-md takes only a file's real path. Its text would go to every review session, so give that path only if that is the file you mean. Nothing was started.",
                clip(&real, DETAIL_MAX)
            ));
        }
        Some(DraftRead::Refused(why)) => {
            return refuse(&format!(
                "\"{given}\" {why}. --review-md takes a plain file on this computer, of under {} bytes, and sends all of its text. Nothing was started.",
                grouped(REVIEW_MD_LIMIT)
            ));
        }
        Some(DraftRead::Ready(draft)) => Some(draft),
    };
    let mut first_lines = Vec::new();
    let mut unshowable = false;
    if let Some(draft) = &draft {
        let shown = clip(&draft.path, DETAIL_MAX);
        let redacted = crate::redact_secrets::redact_str(&draft.text);
        unshowable = shown == HIDDEN || (redacted == HIDDEN && redacted != draft.text);
        for line in redacted.split('\n') {
            let trimmed = line.trim();
            let cut = clip(trimmed, 100);
            if cut.chars().any(|c| !c.is_whitespace() && c != '\u{2026}' && !c.is_control() && !invisible(c) && !FORMAT.is_match(&c.to_string())) {
                unshowable |= cut == HIDDEN && cut != trimmed;
                first_lines.push(cut);
                if first_lines.len() == 2 {
                    break;
                }
            }
        }
    }
    if unshowable {
        return refuse("Claude Code couldn't hide what looks like a secret in the draft's path or first lines, so it can't show you what you would send. Try again, or leave --review-md out to review without a REVIEW.md. Nothing was started.");
    }
    if let Some(refusal) = prelaunch::hooks_refusal() {
        return refuse(&refusal);
    }
    let token = crate::cloud::claude_ai_token();
    let org = crate::cloud::organization_uuid().unwrap_or_default();
    if let super::Preflight::Blocked { message, action_url } = super::preflight(token.as_deref().unwrap_or(""), &org).await {
        let link = action_url.map(|url| format!("\n  \u{2192} {url}")).unwrap_or_default();
        return refuse(&format!("{message}{link}\nNothing was started."));
    }
    if parsed.folded > 0 {
        super::print_out(&format!("Skipped {} duplicate {}.\n", parsed.folded, pl(parsed.folded, "entry", "entries")));
    }
    let cancel = CancellationToken::new();
    let exit_code = Arc::new(AtomicI32::new(0));
    {
        let cancel = cancel.clone();
        let exit_code = exit_code.clone();
        tokio::spawn(async move {
            #[cfg(unix)]
            let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
            loop {
                #[cfg(unix)]
                let code = tokio::select! {
                    _ = tokio::signal::ctrl_c() => 130,
                    _ = async { match term.as_mut() { Some(term) => { term.recv().await; } None => std::future::pending::<()>().await } } => 143,
                };
                #[cfg(not(unix))]
                let code = { let _ = tokio::signal::ctrl_c().await; 130 };
                if !cancel.is_cancelled() {
                    super::print_err("\nStopping. Any review that has launched goes on in the cloud and may be billed.\n");
                    exit_code.store(code, Ordering::SeqCst);
                    cancel.cancel();
                }
            }
        });
    }
    let credits = match &token {
        Some(token) => prelaunch::credits_left_cents(token, &org).await,
        None => None,
    };
    let shown_name = draft.as_ref().map(|draft| clip(&draft.path, DETAIL_MAX)).unwrap_or_default();
    let ended = run_all(RunInput {
        targets: parsed.targets,
        report_path: cwd.join(&output),
        max_cost,
        credits_left: credits,
        draft: draft.as_ref().map(|draft| (draft, shown_name.clone(), first_lines.clone())),
        cancel: cancel.clone(),
    })
    .await;
    let signal_code = exit_code.load(Ordering::SeqCst);
    let (report, left_out, held_back, written) = match ended {
        RunEnd::NotStarted { reason, message } => {
            if reason == "declined" || reason == "stopped" {
                super::print_out(&format!("{message}\n"));
            } else {
                super::fail(message.trim_end());
            }
            return Some(if signal_code != 0 { signal_code } else { 1 });
        }
        RunEnd::Ran { report, left_out, held_back, written } => (report, left_out, held_back, written),
    };
    let pulls = report.get("pull_requests").and_then(Value::as_array).cloned().unwrap_or_default();
    let outcome_of = |pull: &Value| pull.get("outcome").and_then(Value::as_str).unwrap_or("").to_string();
    let launched = |pull: &Value| pull.get("session_id").is_some_and(|id| !id.is_null());
    let ran = pulls.len().saturating_sub(left_out + held_back) as u64;
    let reviewed = pulls.iter().filter(|pull| outcome_of(pull) == "reviewed").count() as u64;
    let findings: u64 = pulls.iter().map(|pull| pull.get("findings").and_then(Value::as_array).map_or(0, Vec::len) as u64).sum();
    let silent = pulls.iter().filter(|pull| matches!(outcome_of(pull).as_str(), "pending" | "timed_out") && launched(pull)).count() as u64;
    let failed = pulls.iter().filter(|pull| outcome_of(pull) == "failed" && launched(pull)).count() as u64;
    let mut lines = vec![format!(
        "{reviewed} of {ran} {} gave a result, {findings} {}.",
        pl(ran, "review", "reviews"),
        pl(findings, "finding", "findings")
    )];
    let set_aside: Vec<String> = [(left_out as u64, "left out"), (held_back as u64, "held back by --max-cost")]
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, how)| format!("{count} pull {} {how}", pl(count, "request was", "requests were")))
        .collect();
    if !set_aside.is_empty() {
        lines.push(format!("{}. The report says which and why.", set_aside.join(" and ")));
    }
    if failed > 0 {
        lines.push(format!("{failed} {} ran into a problem and gave no result. {} may still be billed.", pl(failed, "review", "reviews"), pl(failed, "It", "They")));
    }
    if silent > 0 {
        lines.push(format!(
            "{silent} {} launched but gave no result. {} may still be running in the cloud and may be billed, but the findings won't appear here.",
            pl(silent, "review", "reviews"),
            pl(silent, "It", "They")
        ));
    }
    if failed + silent > 0 {
        lines.push(format!("Use the session {} in the report to trace a review or its bill.", pl(failed + silent, "id", "ids")));
    }
    if report.get("review_md_sent").is_some() && pulls.iter().any(launched) {
        lines.push("Every review that launched was sent the draft REVIEW.md. The service doesn't say whether a review used all of it.".into());
    }
    lines.push(if written { format!("The report is in {output}.") } else { format!("{output} couldn't be updated at the end, so the whole report follows as JSON.") });
    lines.push(String::new());
    super::print_out(&lines.join("\n"));
    if !written {
        super::print_out(&format!("{}\n", serde_json::to_string_pretty(&report).unwrap_or_default()));
    }
    if signal_code != 0 {
        return Some(signal_code);
    }
    Some(if reviewed == ran && written { 0 } else { 1 })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    #[test]
    fn targets() {
        let parsed = parse_targets(&strings(&["acme/widget#12", "https://github.com/acme/widget/pull/12", "x/y#3"]), false, None);
        assert!(parsed.problems.is_empty());
        assert_eq!(parsed.targets.len(), 2);
        assert_eq!(parsed.folded, 1);
        let parsed = parse_targets(&strings(&["#2", "5 extra"]), false, None);
        assert_eq!(
            parsed.problems,
            vec![
                "\"#2\" doesn't say which repository, and this folder isn't a trusted GitHub repository. Write the pull request URL.".to_string(),
                "\"5\" is followed by more text in the same argument. Give each pull request as its own argument, or put notes in a file for --list.".to_string(),
            ]
        );
        let parsed = parse_targets(&strings(&["# a comment", "#12", "acme/w#1 why"]), true, None);
        assert_eq!(parsed.problems.len(), 1);
        assert!(parsed.problems[0].starts_with("Line 2: \"#12\" could be pull request 12"));
        let parsed = parse_targets(&[], false, None);
        assert_eq!(parsed.problems, vec![format!("No pull requests were given. List them as arguments or with --list. {ADVICE}")]);
    }

    #[test]
    fn outcomes() {
        let (outcome, detail) = classify(None, false, false, Some(1), "", "Ultrareview could not launch: no remote\n");
        assert_eq!((outcome, detail.as_str()), ("not_started", "Ultrareview could not launch: no remote"));
        let (outcome, detail) = classify(Some("s1"), false, false, Some(0), "", "");
        assert_eq!(outcome, "failed");
        assert_eq!(detail, "The review ended, but it gave no list of findings. It may still be billed. Its session id, for tracing it or its bill, is s1.");
        let (outcome, _) = classify(None, true, false, None, "", "");
        assert_eq!(outcome, "pending");
        assert_eq!(classify(None, false, false, None, "", "").1, ENDED_UNSAID);
    }

    #[test]
    fn findings_shape() {
        let findings = parse_findings(r#"[{"file_path":"a.rs","start_line":3,"severity":"nit","extra":1,"end_line":"x"}]"#).unwrap();
        assert_eq!(findings[0], json!({"file_path": "a.rs", "start_line": 3, "severity": "nit"}));
        assert!(parse_findings(r#"{"error":"x"}"#).is_none());
    }

    #[test]
    fn notice_text() {
        let text = notice(&strings(&["https://github.com/a/b/pull/1"]), 1, false, &[], None, None, 1, None);
        assert!(text.starts_with("To be reviewed:\n  https://github.com/a/b/pull/1\nThis runs 1 review, at the cost of one ultrareview.\n"));
    }
}
