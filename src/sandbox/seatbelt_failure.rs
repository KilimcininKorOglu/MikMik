use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::LazyLock;
use std::time::Duration;

use serde_json::Value;

static REFUSAL: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(
        r"(?m)^(?:sandbox-exec: (?P<refused>data object length \d+ exceeds maximum \(\d+\)|profile too large|Error reading string|(?P<nested>sandbox_apply: Operation not permitted)|(?P<vague>profile compilation failed|sandbox_apply: Invalid argument))|(?P<aborted>Assertion failed: \(diff <= INSTR_JUMP_\w+\)))",
    )
    .expect("static regex")
});

const VAGUE_PROFILE_BYTES: usize = 65536;
const RETRY_TIMEOUT: Duration = Duration::from_millis(60000);
const MEMO_SIZE: usize = 16;
const LONG_LIST_BYTES: usize = 4096;
const LONG_PATH_BYTES: usize = 200;

#[derive(Clone, Debug, PartialEq)]
enum Cause {
    AlreadyInASandbox,
    OnePathTooLong,
    ListsTooLong,
    ListsProbablyTooLong,
}

#[derive(Clone, Debug, PartialEq)]
struct Diagnosis {
    cause: Cause,
    macos_said: String,
}

struct PathList {
    setting: String,
    source: String,
    is_deny_list: bool,
    paths: Vec<String>,
}

static MEMO: LazyLock<parking_lot::Mutex<HashMap<String, Option<Diagnosis>>>> = LazyLock::new(Default::default);

async fn diagnose(profile: &str) -> Option<Diagnosis> {
    if let Some(known) = MEMO.lock().get(profile) {
        return known.clone();
    }
    let mut probe = crate::platform::command_async(super::SANDBOX_EXEC);
    probe
        .args(["-p", profile, "/usr/bin/true"])
        .current_dir("/")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    super::helper_env::scrub_tokio(&mut probe);
    let run = probe.output();
    let output = match tokio::time::timeout(RETRY_TIMEOUT, run).await {
        Ok(Ok(output)) => output,
        Ok(Err(_)) => return None,
        Err(_) => {
            remember(profile, None);
            return None;
        }
    };
    let stderr = String::from_utf8_lossy(&output.stderr);
    let answer = REFUSAL.captures(&stderr).filter(|found| found.get(0).is_some_and(|whole| whole.start() == 0)).and_then(|found| {
        let said = found.name("refused").or_else(|| found.name("aborted"))?.as_str().to_string();
        let cause = if found.name("nested").is_some() {
            Cause::AlreadyInASandbox
        } else if said == "Error reading string" {
            Cause::OnePathTooLong
        } else if found.name("vague").is_none() {
            Cause::ListsTooLong
        } else if profile.len() > VAGUE_PROFILE_BYTES {
            Cause::ListsProbablyTooLong
        } else {
            return None;
        };
        Some(Diagnosis { cause, macos_said: said })
    });
    remember(profile, answer.clone());
    answer
}

fn remember(profile: &str, answer: Option<Diagnosis>) {
    let mut memo = MEMO.lock();
    if memo.len() >= MEMO_SIZE {
        memo.clear();
    }
    memo.insert(profile.to_string(), answer);
}

pub(crate) async fn replacement(profile: &str, output: &str, deny_paths: &[PathBuf], tiers: &[(String, Value)]) -> Option<String> {
    if !REFUSAL.is_match(output) {
        return None;
    }
    let diagnosis = diagnose(profile).await?;
    crate::skills::debug_log_line(&format!("sandbox_exec mac_profile_{}", cause_name(&diagnosis.cause)));
    Some(message(&diagnosis, deny_paths, &path_lists(tiers)))
}

fn cause_name(cause: &Cause) -> &'static str {
    match cause {
        Cause::AlreadyInASandbox => "already_in_a_sandbox",
        Cause::OnePathTooLong => "one_path_too_long",
        Cause::ListsTooLong => "lists_too_long",
        Cause::ListsProbablyTooLong => "lists_probably_too_long",
    }
}

fn path_lists(tiers: &[(String, Value)]) -> Vec<PathList> {
    let mut out = Vec::new();
    for (source, settings) in tiers {
        for name in ["denyRead", "denyWrite", "allowRead", "allowWrite"] {
            out.push(PathList {
                setting: format!("sandbox.filesystem.{name}"),
                source: source.clone(),
                is_deny_list: name.starts_with("deny"),
                paths: super::list_of(settings.pointer(&format!("/sandbox/filesystem/{name}"))),
            });
        }
        let files = settings.pointer("/sandbox/credentials/files").and_then(Value::as_array).into_iter().flatten();
        out.push(PathList {
            setting: "sandbox.credentials.files".into(),
            source: source.clone(),
            is_deny_list: true,
            paths: files.filter_map(|file| file.get("path").and_then(Value::as_str)).map(str::to_string).collect(),
        });
        for tool in ["Read", "Edit"] {
            out.push(PathList {
                setting: format!("{tool} rules in permissions.deny"),
                source: source.clone(),
                is_deny_list: true,
                paths: super::rule_contents(settings, "deny", tool),
            });
        }
    }
    out
}

fn source_name(source: &str) -> &str {
    match source {
        "userSettings" => "user settings",
        "projectSettings" => "shared project settings",
        "localSettings" => "project local settings",
        "flagSettings" => "command line arguments",
        "policySettings" => "enterprise managed settings",
        other => other,
    }
}

fn size(bytes: usize) -> String {
    let fixed = |value: f64| format!("{value:.1}").trim_end_matches(".0").to_string();
    let kb = bytes as f64 / 1024.0;
    if kb < 1.0 {
        return format!("{bytes} bytes");
    }
    if fixed(kb).parse::<f64>().unwrap_or(kb) < 1024.0 {
        return format!("{}KB", fixed(kb));
    }
    let mb = kb / 1024.0;
    if fixed(mb).parse::<f64>().unwrap_or(mb) < 1024.0 {
        return format!("{}MB", fixed(mb));
    }
    format!("{}GB", fixed(mb / 1024.0))
}

fn worktree_admin_file(path: &str) -> bool {
    path.contains("/worktrees/") && ["/config.worktree", "/config.worktree.lock", "/commondir", "/glab-cli", "/NOTES_MERGE_WORKTREE"].iter().any(|end| path.ends_with(end))
}

fn worktree_advice(count: usize) -> String {
    format!(", {count} of them for registered git worktrees, which grow this list without bound. From another terminal, remove worktrees you no longer need (git worktree remove <path>; git worktree prune for already-deleted checkouts), then restart Claude Code so the profile is rebuilt without them")
}

fn managed_note(lists: &[&PathList]) -> &'static str {
    if lists.iter().any(|list| list.source == "policySettings") { " Only your administrator can change managed settings." } else { "" }
}

fn long_lists(lists: &[PathList]) -> String {
    let mut long: Vec<(&PathList, usize)> =
        lists.iter().map(|list| (list, list.paths.iter().map(String::len).sum::<usize>())).filter(|(_, bytes)| *bytes >= LONG_LIST_BYTES).collect();
    if long.is_empty() {
        return String::new();
    }
    long.sort_by(|a, b| b.1.cmp(&a.1));
    let named: Vec<String> = long
        .iter()
        .map(|(list, bytes)| {
            let noun = if list.paths.len() == 1 { "path" } else { "paths" };
            format!("{} in {} ({} {noun}, {})", list.setting, source_name(&list.source), list.paths.len(), size(*bytes))
        })
        .collect();
    let advice = if long.iter().any(|(list, _)| list.is_deny_list) {
        "To shorten a deny list, deny a parent folder in place of the paths under it; that also denies everything else in the folder."
    } else {
        "Remove the paths that are not needed."
    };
    let lists: Vec<&PathList> = long.iter().map(|(list, _)| *list).collect();
    format!(" Long lists: {}. {advice}{}", named.join("; "), managed_note(&lists))
}

fn message(diagnosis: &Diagnosis, deny_paths: &[PathBuf], lists: &[PathList]) -> String {
    let head = format!("sandbox-exec: {}. The command did not run:", diagnosis.macos_said);
    match diagnosis.cause {
        Cause::AlreadyInASandbox => format!(
            "{head} macOS refused to start Claude Code's sandbox, most likely because Claude Code already runs inside another macOS sandbox, such as one from an organization's launcher. Sandboxed commands will keep failing until this is fixed, so tell the user. If either sandbox comes from the user's organization, their administrator may have to decide which one stays. If neither does, the user can start Claude Code outside the other sandbox, or review Claude Code's own with /sandbox. Changing the sandbox's settings is their step, not Claude's."
        ),
        Cause::ListsTooLong | Cause::ListsProbablyTooLong => {
            let worktrees = deny_paths.iter().filter(|path| worktree_admin_file(&path.to_string_lossy())).count();
            let advice = if worktrees > 0 && worktrees * 4 >= deny_paths.len() { worktree_advice(worktrees) } else { String::new() };
            let mut named = long_lists(lists);
            if named.is_empty() && advice.is_empty() {
                named = " No one list of paths in settings stands out. Check the sandbox settings, the Read and Edit permission rules and any added folders for paths to shorten or combine. A very deep working folder also adds to the size.".into();
            }
            let probably = if diagnosis.cause == Cause::ListsProbablyTooLong { "probably " } else { "" };
            format!(
                "{head} the sandbox's lists of paths are {probably}too long for macOS, which limits their total size. Sandboxed commands will keep failing until this is fixed, so tell the user. The sandbox denies {} paths{advice}.{named}",
                deny_paths.len()
            )
        }
        Cause::OnePathTooLong => {
            let longest = lists.iter().flat_map(|list| list.paths.iter().map(move |path| (list, path.len()))).fold(None::<(&PathList, usize)>, |best, next| match best {
                Some(best) if best.1 >= next.1 => Some(best),
                _ => Some(next),
            });
            let why = match longest {
                Some((list, bytes)) if bytes >= LONG_PATH_BYTES => format!(
                    "It may be the longest path in settings, which has {bytes} bytes and is in {} in {}. {}{}",
                    list.setting,
                    source_name(&list.source),
                    if list.is_deny_list { "A parent folder can be denied in its place." } else { "It can be removed if it is not needed." },
                    managed_note(&[list])
                ),
                _ => "No path in the sandbox settings or the deny rules is long, so the cause may be a very deep working folder.".into(),
            };
            format!(
                "{head} one path in the sandbox's rules is longer than macOS accepts (about 1,000 characters, fewer for a pattern with many wildcards). Sandboxed commands will keep failing until this is fixed, so tell the user. {why}"
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn long_deny_lists_are_named_with_their_source_and_size() {
        let paths: Vec<String> = (0..300).map(|n| format!("/very/long/folder/name/number/{n:04}")).collect();
        let lists = path_lists(&[("policySettings".to_string(), json!({ "sandbox": { "filesystem": { "denyRead": paths } } }))]);
        let text = message(&Diagnosis { cause: Cause::ListsTooLong, macos_said: "profile too large".into() }, &[PathBuf::from("/a")], &lists);
        assert!(text.starts_with("sandbox-exec: profile too large. The command did not run: the sandbox's lists of paths are too long for macOS"), "{text}");
        assert!(text.contains("The sandbox denies 1 paths. Long lists: sandbox.filesystem.denyRead in enterprise managed settings (300 paths, 10KB). To shorten a deny list, deny a parent folder in place of the paths under it; that also denies everything else in the folder. Only your administrator can change managed settings."), "{text}");
    }

    #[test]
    fn only_a_refusal_at_the_start_of_a_line_is_read() {
        assert!(REFUSAL.is_match("ok\nsandbox-exec: sandbox_apply: Operation not permitted\n"));
        assert!(!REFUSAL.is_match("echo sandbox-exec: sandbox_apply: Operation not permitted"));
    }
}
