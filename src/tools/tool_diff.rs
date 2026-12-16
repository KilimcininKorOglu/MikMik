use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

const RUN_TIMEOUT: Duration = Duration::from_millis(3000);
const PATCH_LIMIT: usize = 65_536;
const UNTRACKED_LIMIT: u64 = 1_000_000;

pub(crate) fn enabled() -> bool {
    use crate::env_registry::{env_bool, env_str};
    if env_bool("CLAUDE_CODE_REMOTE") {
        return true;
    }
    env_str("CLAUDE_CODE_ENVIRONMENT_KIND").as_deref() == Some("bridge") && crate::flags::on("tengu_bridge_child_tool_diff")
}

pub(crate) async fn read(file: &Path) -> Option<Value> {
    let file = file.to_path_buf();
    let cwd = std::env::current_dir().ok()?;
    let diff = tokio::task::spawn_blocking(move || file_diff(&file, &cwd)).await.ok()??;
    kept(&diff).then_some(diff)
}

fn kept(diff: &Value) -> bool {
    crate::env_registry::env_bool("CLAUDE_CODE_REMOTE")
        || diff.get("patch").and_then(Value::as_str).is_some_and(|patch| patch.len() <= PATCH_LIMIT)
}

struct Run {
    code: Option<i32>,
    stdout: String,
}

fn git(git_dir: &Path, work_tree: &Path, args: &[&str], user_locale: bool) -> Run {
    let failed = Run { code: None, stdout: String::new() };
    let mut command = crate::platform::command("git");
    command
        .arg(format!("--git-dir={}", git_dir.display()))
        .arg(format!("--work-tree={}", work_tree.display()))
        .args(args)
        .current_dir(work_tree)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let (removed, set) = crate::classifier_rules::git_env_pairs(user_locale);
    for name in removed {
        command.env_remove(name);
    }
    command.envs(set);
    command.envs([("GIT_GLOB_PATHSPECS", "0"), ("GIT_NOGLOB_PATHSPECS", "0"), ("GIT_ICASE_PATHSPECS", "0")]);
    let Ok(mut child) = command.spawn() else { return failed };
    let Some(mut stdout) = child.stdout.take() else { return failed };
    let reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stdout.read_to_end(&mut bytes);
        bytes
    });
    let deadline = Instant::now() + RUN_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let bytes = reader.join().unwrap_or_default();
    match status {
        Some(status) => Run { code: status.code(), stdout: String::from_utf8_lossy(&bytes).into_owned() },
        None => failed,
    }
}

fn work_root(dir: &Path) -> Option<PathBuf> {
    let mut at = Some(dir);
    while let Some(dir) = at {
        match std::fs::symlink_metadata(dir.join(".git")) {
            Ok(meta) if meta.file_type().is_symlink() => return None,
            Ok(meta) if meta.is_dir() || meta.is_file() => return Some(dir.to_path_buf()),
            _ => {}
        }
        at = dir.parent();
    }
    None
}

fn git_dir_of(work_tree: &Path) -> Option<PathBuf> {
    let dot_git = work_tree.join(".git");
    let meta = std::fs::symlink_metadata(&dot_git).ok()?;
    let dir = if meta.is_dir() {
        dot_git
    } else {
        let text = std::fs::read_to_string(&dot_git).ok()?;
        let pointed = text.lines().next()?.strip_prefix("gitdir:")?.trim();
        work_tree.join(pointed)
    };
    crate::platform::canonicalize(dir).ok()
}

fn common_dir(git_dir: &Path) -> PathBuf {
    let name = |path: &Path| path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    let (Some(parent), Some(grand)) = (git_dir.parent(), git_dir.parent().and_then(Path::parent)) else {
        return git_dir.to_path_buf();
    };
    if name(git_dir) != ".git" && name(parent) == "worktrees" && name(grand).ends_with(".git") {
        grand.to_path_buf()
    } else {
        git_dir.to_path_buf()
    }
}

fn env_map(name: &str) -> Vec<(String, String)> {
    let Some(text) = crate::env_registry::env_str(name) else { return Vec::new() };
    match serde_json::from_str::<Map<String, Value>>(&text) {
        Ok(map) => map.into_iter().filter_map(|(key, value)| Some((key, value.as_str()?.to_string()))).collect(),
        Err(_) => Vec::new(),
    }
}

fn checkouts(cwd: &Path) -> Vec<(String, PathBuf)> {
    if crate::env_registry::env_str("CLAUDE_CODE_REPO_CHECKOUTS").is_some() {
        return env_map("CLAUDE_CODE_REPO_CHECKOUTS").into_iter().map(|(key, path)| (key, PathBuf::from(path))).collect();
    }
    crate::config::repo_root(cwd).map(|root| (String::new(), root)).into_iter().collect()
}

fn named_base(root: &Path, cwd: &Path) -> Option<Option<String>> {
    let checkout = checkouts(cwd).into_iter().find_map(|(key, path)| {
        let path = path.to_string_lossy().into_owned();
        let root = root.to_string_lossy();
        (*root == path || root.starts_with(&format!("{path}{}", std::path::MAIN_SEPARATOR))).then_some(key)
    });
    let base = checkout
        .and_then(|key| env_map("CLAUDE_CODE_BASE_REFS").into_iter().find(|(name, _)| *name == key).map(|(_, base)| base))
        .filter(|base| !base.is_empty())
        .or_else(|| crate::env_registry::env_str("CLAUDE_CODE_BASE_REF").filter(|base| !base.is_empty()))?;
    Some((!base.starts_with('-')).then_some(base))
}

fn default_branch(git_dir: &Path, work_tree: &Path) -> String {
    let has_remote = |name: &str| {
        git(git_dir, work_tree, &["--no-optional-locks", "show-ref", "--verify", "--quiet", &format!("refs/remotes/origin/{name}")], false).code
            == Some(0)
    };
    let head = git(git_dir, work_tree, &["--no-optional-locks", "symbolic-ref", "--short", "refs/remotes/origin/HEAD"], false);
    if head.code == Some(0) {
        let named = head.stdout.trim();
        let named = named.strip_prefix("origin/").unwrap_or(named);
        if !named.is_empty() && has_remote(named) {
            return named.to_string();
        }
    }
    ["main", "master"].into_iter().find(|name| has_remote(name)).unwrap_or("main").to_string()
}

fn branch_point(git_dir: &Path, work_tree: &Path, base: &str) -> Option<String> {
    let found: Vec<String> = [format!("origin/{base}"), base.to_string()]
        .iter()
        .filter_map(|name| {
            let run = git(git_dir, work_tree, &["--no-optional-locks", "merge-base", "HEAD", name], false);
            let commit = run.stdout.trim();
            (run.code == Some(0) && !commit.is_empty()).then(|| commit.to_string())
        })
        .collect();
    let first = found.first()?.clone();
    match found.get(1) {
        Some(second) if *second != first => {
            let run = git(git_dir, work_tree, &["--no-optional-locks", "merge-base", "--is-ancestor", &first, second], false);
            Some(if run.code == Some(0) { second.clone() } else { first })
        }
        _ => Some(first),
    }
}

fn diff_base(git_dir: &Path, work_tree: &Path, root: &Path, cwd: &Path) -> String {
    let Some(named) = named_base(root, cwd) else {
        let branch = default_branch(git_dir, work_tree);
        if branch.starts_with('-') {
            return "HEAD".into();
        }
        return branch_point(git_dir, work_tree, &branch).unwrap_or_else(|| "HEAD".into());
    };
    let run = git(git_dir, work_tree, &["--no-optional-locks", "merge-base", "HEAD", named.as_deref().unwrap_or("HEAD")], false);
    let commit = run.stdout.trim();
    if run.code == Some(0) && !commit.is_empty() { commit.to_string() } else { "HEAD".into() }
}

fn modified(filename: &str, output: &str) -> Map<String, Value> {
    let (mut kept, mut in_hunks, mut in_header, mut additions, mut deletions) = (Vec::new(), false, true, 0u64, 0u64);
    for line in output.split('\n') {
        if line.starts_with("@@") {
            in_hunks = true;
            in_header = false;
        } else if line.starts_with("diff --git ") {
            in_header = true;
        }
        if in_hunks {
            kept.push(line);
            if line.starts_with('+') && !in_header {
                additions += 1;
            } else if line.starts_with('-') && !in_header {
                deletions += 1;
            }
        }
    }
    entry(filename, "modified", additions, deletions, kept.join("\n"))
}

fn added(filename: &str, file: &Path) -> Option<Map<String, Value>> {
    if std::fs::metadata(file).ok()?.len() > UNTRACKED_LIMIT {
        return None;
    }
    let text = String::from_utf8_lossy(&std::fs::read(file).ok()?).into_owned();
    let mut lines: Vec<&str> = text.split('\n').collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }
    let body = lines.iter().map(|line| format!("+{line}")).collect::<Vec<_>>().join("\n");
    let count = lines.len() as u64;
    Some(entry(filename, "added", count, 0, format!("@@ -0,0 +1,{count} @@\n{body}")))
}

fn entry(filename: &str, status: &str, additions: u64, deletions: u64, patch: String) -> Map<String, Value> {
    let mut map = Map::new();
    map.insert("filename".into(), json!(filename));
    map.insert("status".into(), json!(status));
    map.insert("additions".into(), json!(additions));
    map.insert("deletions".into(), json!(deletions));
    map.insert("changes".into(), json!(additions + deletions));
    map.insert("patch".into(), json!(patch));
    map
}

fn file_diff(file: &Path, cwd: &Path) -> Option<Value> {
    let root = work_root(file.parent()?)?;
    let work_tree = crate::platform::canonicalize(&root).ok()?;
    let own = git_dir_of(&work_tree)?;
    let own_common = common_dir(&own);
    let mut candidates: Vec<PathBuf> = vec![cwd.to_path_buf()];
    if crate::env_registry::env_str("CLAUDE_CODE_REPO_CHECKOUTS").is_some() {
        candidates.extend(checkouts(cwd).into_iter().map(|(_, path)| path));
    }
    let mut git_dir = None;
    for candidate in candidates {
        let Some(dir) = work_root(&candidate).and_then(|root| git_dir_of(&root)) else { continue };
        if dir == own {
            git_dir = Some(dir);
            break;
        }
        let common = common_dir(&dir);
        if git_dir.is_none() && common == own_common {
            git_dir = Some(common);
        }
    }
    let git_dir = git_dir?;
    let relative = file.strip_prefix(&root).ok()?;
    let filename = relative.components().map(|part| part.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/");
    let repository = crate::cloud::current_repo(cwd).map_or(Value::Null, Value::String);
    let listed = git(&git_dir, &work_tree, &["--literal-pathspecs", "--no-optional-locks", "ls-files", "--error-unmatch", "--", &filename], false);
    let mut diff = if listed.code == Some(0) {
        let base = diff_base(&git_dir, &work_tree, &root, cwd);
        let run = git(
            &git_dir,
            &work_tree,
            &[
                "--literal-pathspecs", "--no-optional-locks", "-c", "diff.relative=false", "diff", "--no-color",
                "--src-prefix=a/", "--dst-prefix=b/", "--submodule=short", "--ignore-submodules=dirty",
                "--no-ext-diff", "--no-textconv", &base, "--", &filename,
            ],
            true,
        );
        if run.code != Some(0) || run.stdout.is_empty() {
            return None;
        }
        modified(&filename, &run.stdout)
    } else {
        added(&filename, file)?
    };
    diff.insert("repository".into(), repository);
    Some(Value::Object(diff))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(dir: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    fn scratch() -> PathBuf {
        crate::platform::canonicalize(crate::util::test_kit::scratch("tool-diff")).unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn a_name_with_brackets_or_a_star_gets_its_own_diff() {
        let repo = scratch();
        sh(&repo, &["init", "-q", "-b", "main"]);
        for name in ["page[id].tsx", "pagei.tsx", "a*.txt", "ab.txt"] {
            std::fs::write(repo.join(name), "one\n").unwrap();
        }
        sh(&repo, &["add", "-A"]);
        sh(&repo, &["commit", "-q", "-m", "first"]);
        std::fs::write(repo.join("pagei.tsx"), "other\n").unwrap();
        std::fs::write(repo.join("ab.txt"), "other\n").unwrap();
        std::fs::write(repo.join("page[id].tsx"), "one\ntwo\n").unwrap();
        let diff = file_diff(&repo.join("page[id].tsx"), &repo).unwrap();
        assert_eq!(diff["filename"], "page[id].tsx");
        assert_eq!(diff["status"], "modified");
        assert_eq!((diff["additions"].as_u64(), diff["deletions"].as_u64(), diff["changes"].as_u64()), (Some(1), Some(0), Some(1)));
        assert_eq!(diff["patch"], "@@ -1 +1,2 @@\n one\n+two\n");
        assert!(diff["repository"].is_null());
        assert_eq!(file_diff(&repo.join("a*.txt"), &repo), None);
        std::fs::write(repo.join("new[1].md"), "x\r\ny\n").unwrap();
        let diff = file_diff(&repo.join("new[1].md"), &repo).unwrap();
        assert_eq!(diff["status"], "added");
        assert_eq!(diff["patch"], "@@ -0,0 +1,2 @@\n+x\r\n+y");
        assert_eq!(diff["additions"], 2);
        let keys: Vec<&str> = diff.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, ["filename", "status", "additions", "deletions", "changes", "patch", "repository"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_file_in_another_repository_has_no_diff() {
        let root = scratch();
        let (here, there) = (root.join("here"), root.join("there"));
        for repo in [&here, &there] {
            std::fs::create_dir_all(repo).unwrap();
            sh(repo, &["init", "-q", "-b", "main"]);
        }
        std::fs::write(there.join("notes.md"), "x\n").unwrap();
        assert_eq!(file_diff(&there.join("notes.md"), &here), None);
        assert!(file_diff(&there.join("notes.md"), &there).is_some());
    }

    #[test]
    fn a_local_session_drops_a_patch_past_the_limit() {
        let small = json!({"patch": "x".repeat(PATCH_LIMIT)});
        let large = json!({"patch": "x".repeat(PATCH_LIMIT + 1)});
        if !crate::env_registry::env_bool("CLAUDE_CODE_REMOTE") {
            assert!(kept(&small));
            assert!(!kept(&large));
        }
    }
}
