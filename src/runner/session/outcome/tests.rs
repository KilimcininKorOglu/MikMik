use super::*;
use serde_json::json;

fn git(cwd: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "init.defaultBranch=main", "-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(cwd)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn has_ref(cwd: &Path, name: &str) -> Option<String> {
    let output = std::process::Command::new("git").args(["rev-parse", "--verify", "-q", name]).current_dir(cwd).output().unwrap();
    output.status.success().then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn commit(work: &Path, file: &str, text: &str) -> String {
    if let Some(parent) = Path::new(file).parent() {
        std::fs::create_dir_all(work.join(parent)).unwrap();
    }
    std::fs::write(work.join(file), text).unwrap();
    git(work, &["add", file]);
    git(work, &["commit", "-q", "-m", file]);
    git(work, &["rev-parse", "HEAD"])
}

fn remote(name: &str) -> (PathBuf, PathBuf, String) {
    let root = std::env::temp_dir().join(format!("claude-runner-outcome-{name}-{}", uuid::Uuid::new_v4()));
    let bare = root.join("remote.git");
    std::fs::create_dir_all(&bare).unwrap();
    git(&bare, &["init", "-q", "--bare"]);
    let seed = root.join("seed");
    std::fs::create_dir_all(&seed).unwrap();
    git(&seed, &["init", "-q"]);
    let first = commit(&seed, "README", "one\n");
    git(&seed, &["push", "-q", bare.to_str().unwrap(), "HEAD:refs/heads/main"]);
    (root, bare, first)
}

fn clone(root: &Path, bare: &Path, name: &str) -> PathBuf {
    git(root, &["clone", "-q", bare.to_str().unwrap(), name]);
    root.join(name)
}

fn source(repo: &str, bare: &Path) -> Source {
    Source { repo: repo.into(), url: format!("file://{}", bare.display()), reference: None, server: "example.invalid".into(), mount: None, git_proxy: false }
}

const NO_OBJECT: &str = "0123456789abcdef0123456789abcdef01234567^{commit}";

#[tokio::test]
async fn a_start_git_refuses_falls_back_to_head_unless_the_branch_has_unpushed_commits() {
    let (root, bare, first) = remote("fallback");
    let work = clone(&root, &bare, "clone");
    let log = Log::quiet();
    let stop = CancellationToken::new();

    assert_eq!(create_branch(&work, "claude/work", false, Some(NO_OBJECT), None, &log, &stop).await, Made::Ok);
    assert_eq!(git(&work, &["symbolic-ref", "HEAD"]), "refs/heads/claude/work");
    assert_eq!(git(&work, &["rev-parse", "HEAD"]), first);
    let lines = log.lines();
    assert!(lines.iter().any(|l| l.starts_with(&format!("[runner:session] checkout -B 'claude/work' in {} exited 128: ", work.display()))), "{lines:?}");
    assert!(lines.iter().any(|l| *l == format!("[runner:session] created outcome branch 'claude/work' in {} (switch -C 'claude/work')", work.display())), "{lines:?}");

    let unpushed = commit(&work, "notes.txt", "mine\n");
    git(&work, &["checkout", "-q", "main"]);
    let log = Log::quiet();
    assert_eq!(create_branch(&work, "claude/work", false, Some(NO_OBJECT), None, &log, &stop).await, Made::Failed);
    assert_eq!(git(&work, &["symbolic-ref", "HEAD"]), "refs/heads/main");
    assert_eq!(git(&work, &["rev-parse", "claude/work"]), unpushed);
    assert!(log.lines().iter().any(|l| *l == format!("[runner:session] outcome branch 'claude/work' not created in {} \u{2014} continuing on current HEAD", work.display())), "{:?}", log.lines());

    git(&work, &["branch", "claude/old", "main"]);
    git(&work, &["checkout", "-q", "claude/work"]);
    assert_eq!(create_branch(&work, "claude/old", false, Some(NO_OBJECT), None, &log, &stop).await, Made::Ok);
    assert_eq!(git(&work, &["symbolic-ref", "HEAD"]), "refs/heads/claude/old");
    assert_eq!(git(&work, &["rev-parse", "HEAD"]), unpushed);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn a_released_session_pushes_its_new_commits_and_skips_a_branch_without_any() {
    let (root, bare, first) = remote("release");
    let web = clone(&root, &bare, "web");
    let api = clone(&root, &bare, "api");
    let branches: BTreeMap<String, Vec<String>> = [("acme/web".to_string(), vec!["claude/a".to_string()]), ("acme/api".to_string(), vec!["claude/b".to_string()])].into();
    let own = HashMap::new();
    let session = Session { id: "cse_1", push_on_release: Some(true), worktrees: false, epoch: 1, own_pushes: &own, branches: &branches, token: "tok", proxied: false };
    let log = Log::quiet();
    let stop = CancellationToken::new();
    let (web_source, api_source) = (source("acme/web", &bare), source("acme/api", &bare));
    let mut pending = Vec::new();
    for (source, path) in [(&web_source, &web), (&api_source, &api)] {
        let started = start(&session, &Checkout { source, path, canonical: path, hook: false, worktree: false, depth: None }, &log, &stop).await;
        assert!(started.notice.is_none());
        let entry = started.pending.unwrap();
        assert_eq!(entry.created_sha.as_deref(), Some(first.as_str()));
        pending.push(entry);
    }
    let pushed = commit(&web, "notes.txt", "work\n");

    let mut guarded = Vec::new();
    push_on_release("cse_1", "failed", &pending, "tok", &mut guarded, &log, &mut None).await;
    assert_eq!(has_ref(&bare, "refs/heads/claude/a").as_deref(), Some(pushed.as_str()));
    assert_eq!(has_ref(&bare, "refs/heads/claude/b"), None);
    assert!(guarded.is_empty());
    let lines = log.lines();
    for expected in [
        "[runner:session] cse_1 failed: --push-outcome-on-release pushing 2 outcome branch(es) to the source remote".to_string(),
        format!("[runner:session] push-on-release pushed 'claude/a' to source remote from {}", web.display()),
        "[runner:session] push-on-release 'claude/b' has no commits since creation; skipping (best-effort)".to_string(),
    ] {
        assert!(lines.contains(&expected), "{expected}: {lines:?}");
    }

    remove_branches(&pending, &mut guarded, false, &log).await;
    for (path, branch) in [(&web, "claude/a"), (&api, "claude/b")] {
        assert_eq!(has_ref(path, &format!("refs/heads/{branch}")), None);
        assert!(!std::process::Command::new("git").args(["symbolic-ref", "-q", "HEAD"]).current_dir(path).status().unwrap().success(), "detached");
        assert!(log.lines().contains(&format!("[runner:session] deleted outcome branch '{branch}' from {}", path.display())));
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn a_resumed_session_starts_at_the_branch_it_pushed_unless_that_branch_changes_what_claude_acts_on() {
    let (root, bare, first) = remote("resume");
    let seed = root.join("seed");
    git(&seed, &["checkout", "-q", "-b", "claude/work"]);
    let work_tip = commit(&seed, "notes.txt", "pushed\n");
    git(&seed, &["checkout", "-q", "-b", "claude/risky", "main"]);
    let risky_tip = commit(&seed, ".mcp.json", "{}\n");
    git(&seed, &["push", "-q", bare.to_str().unwrap(), "claude/work", "claude/risky"]);
    let raw = json!({"own_pushes": [
        {"repository": "Acme/Web", "branch": "claude/work", "commit": work_tip},
        {"repository": "acme/api", "branch": "claude/risky", "commit": risky_tip},
    ]});
    let own = own_pushes(&raw);
    let branches: BTreeMap<String, Vec<String>> = [("acme/web".to_string(), vec!["claude/work".to_string()]), ("acme/api".to_string(), vec!["claude/risky".to_string()])].into();
    let session = Session { id: "cse_2", push_on_release: None, worktrees: false, epoch: 2, own_pushes: &own, branches: &branches, token: "tok", proxied: false };
    let log = Log::quiet();
    let stop = CancellationToken::new();

    let web = clone(&root, &bare, "web");
    let fetch_head = web.join(".git/FETCH_HEAD");
    std::fs::write(&fetch_head, "prior fetch\n").unwrap();
    let web_source = source("acme/web", &bare);
    let started = start(&session, &Checkout { source: &web_source, path: &web, canonical: &web, hook: false, worktree: false, depth: None }, &log, &stop).await;
    assert_eq!(git(&web, &["symbolic-ref", "HEAD"]), "refs/heads/claude/work");
    assert_eq!(git(&web, &["rev-parse", "HEAD"]), work_tip);
    assert_eq!(std::fs::read_to_string(&fetch_head).unwrap(), "prior fetch\n");
    assert_eq!(has_ref(&web, "refs/remotes/origin/claude/work").as_deref(), Some(work_tip.as_str()));
    assert_eq!(has_ref(&web, "refs/claude-resume/claude/work"), None);
    assert!(started.notice.is_none());
    assert!(started.pending.unwrap().created_sha.is_none(), "no --push-outcome-on-release");
    assert!(log.lines().contains(&"[runner:session] push-on-release resume: fetched prior 'claude/work' from source remote; starting from preserved work".to_string()));

    let api = clone(&root, &bare, "api");
    let api_source = source("acme/api", &bare);
    let started = start(&session, &Checkout { source: &api_source, path: &api, canonical: &api, hook: false, worktree: false, depth: None }, &log, &stop).await;
    assert_eq!(git(&api, &["symbolic-ref", "HEAD"]), "refs/heads/claude/risky");
    assert_eq!(git(&api, &["rev-parse", "HEAD"]), first);
    let why = ", which differs from its source in a file that Claude Code or git acts on by itself (in .claude, .mcp.json or the like). If that branch is still on the remote, this checkout may lack its commits, and its next push may be refused";
    assert_eq!(started.notice.as_deref(), Some(format!("This session does not start at its pushed branch{why}.").as_str()));
    assert!(log.lines().contains(&format!("[runner:warn] cse_2 does not start at its pushed branch in acme/api{why}")), "{:?}", log.lines());
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn fresh_fetch_records_the_branch_but_a_kept_checkout_cannot_redirect_fetch_head() {
    let (root, bare, first) = remote("kept-fetch");
    let path = root.join("clone");
    let mut source = source("acme/web", &bare);
    source.reference = Some("main".into());
    let log = Log::quiet();
    let stop = CancellationToken::new();
    super::super::prepare_repository(&source, &path, true, "tok", None, &log, &stop).await.unwrap();
    let head = path.join(".git/FETCH_HEAD");
    assert_eq!(std::fs::read_to_string(&head).unwrap().split('\t').next(), Some(first.as_str()));
    std::fs::remove_file(&head).unwrap();
    let target = root.join("kept");
    std::fs::write(&target, "unchanged").unwrap();
    std::os::unix::fs::symlink(&target, head).unwrap();
    super::super::prepare_repository(&source, &path, true, "tok", None, &log, &stop).await.unwrap();
    assert_eq!(std::fs::read_to_string(target).unwrap(), "unchanged");
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn resume_checks_retained_additions_without_running_filters() {
    let (root, _, first) = remote("added");
    let path = root.join("seed");
    let tip = commit(&path, "notes", "mine");
    git(&path, &["checkout", "-q", &first]);
    std::fs::write(path.join("notes"), "other").unwrap();
    assert!(compare(&path, &tip, &tip).await.is_some());
    std::fs::write(path.join("notes"), "mine").unwrap();
    assert_eq!(compare(&path, &tip, &tip).await, None);
    for attr in ["ident", "filter=lfs"] {
        std::fs::write(path.join(".git/info/attributes"), format!("notes {attr}\n")).unwrap();
        assert!(compare(&path, &tip, &tip).await.is_some());
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn a_resumed_branch_cannot_drop_a_file_still_on_disk() {
    let (root, _, _) = remote("removed");
    let path = root.join("seed");
    let before = commit(&path, "notes", "mine");
    git(&path, &["rm", "notes"]);
    git(&path, &["commit", "-qm", "remove"]);
    let after = git(&path, &["rev-parse", "HEAD"]);
    git(&path, &["checkout", "-q", &before]);
    assert!(compare(&path, &after, &after).await.is_some());
    std::fs::remove_file(path.join("notes")).unwrap();
    assert_eq!(compare(&path, &after, &after).await, None);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test(start_paused = true)]
async fn slow_push_keeps_the_session_until_shutdown_and_outlives_its_grace() {
    let log = Log::quiet();
    let shutdown = CancellationToken::new();
    let slow = || tokio::time::sleep(Duration::from_secs(899));
    assert!(wait_for_push(slow(), &shutdown, "cse_1", &log).await);
    shutdown.cancel();
    let started = tokio::time::Instant::now();
    assert!(!wait_for_push(slow(), &shutdown, "cse_1", &log).await);
    assert_eq!(started.elapsed(), Duration::from_secs(30));
}

#[tokio::test]
async fn release_preserves_commits_when_the_push_fails() {
    let (root, bare, first) = remote("failed-push");
    let path = root.join("seed");
    let tip = commit(&path, "notes", "new work");
    let pending = [Pending { branch: "main".into(), canonical: path.clone(), source: source("acme/web", &bare.join("missing")), created_sha: Some(first), needs_detach: true }];
    let mut guarded = Vec::new();
    let log = Log::quiet();
    push_on_release("cse_1", "failed", &pending, "tok", &mut guarded, &log, &mut None).await;
    remove_branches(&pending, &mut guarded, false, &log).await;
    assert_eq!(has_ref(&path, "refs/heads/main"), Some(tip));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn own_pushes_keep_only_one_full_commit_per_branch() {
    let a = "a".repeat(40);
    let b = "b".repeat(40);
    let raw = json!({"own_pushes": [
        {"repository": "Acme/Web", "branch": "x", "commit": a},
        {"repository": "acme/web", "branch": "x", "commit": a},
        {"repository": "acme/web", "branch": "y", "commit": a},
        {"repository": "acme/web", "branch": "y", "commit": b},
        {"repository": "acme/web", "branch": "z", "commit": "abc123"},
        {"repository": "acme/web", "commit": a},
        "acme/web",
    ]});
    let own = own_pushes(&raw);
    assert_eq!(own.len(), 1);
    assert_eq!(own.get("acme/web x"), Some(&a));
}

#[tokio::test]
async fn the_other_work_branches_are_fetched_into_their_tracking_refs() {
    let (root, bare, _) = remote("extra");
    let work = clone(&root, &bare, "clone");
    let seed = root.join("seed");
    let tip = commit(&seed, "extra.txt", "extra\n");
    git(&seed, &["push", "-q", bare.to_str().unwrap(), "HEAD:refs/heads/claude/extra"]);
    assert_eq!(has_ref(&work, "refs/remotes/origin/claude/extra"), None);
    let own = HashMap::new();
    let branches = BTreeMap::from([("acme/web".to_string(), vec!["claude/work".to_string(), "claude/gone".to_string(), "claude/extra".to_string()])]);
    let session = Session { id: "cse_1", push_on_release: None, worktrees: false, epoch: 1, own_pushes: &own, branches: &branches, token: "tok", proxied: false };
    let web = source("acme/web", &bare);
    let log = Log::quiet();
    let stop = CancellationToken::new();
    let checkout = Checkout { source: &web, path: &work, canonical: &work, hook: false, worktree: false, depth: None };
    fetch_extra(&session, &checkout, &branches["acme/web"][1..], &log, &stop).await;
    assert_eq!(has_ref(&work, "refs/remotes/origin/claude/extra"), Some(tip));
    let lines = log.lines();
    assert!(lines.iter().any(|l| l.starts_with(&format!("[runner:session] fetch outcome branch in {} exited 128: ", work.display())) && l.ends_with("\u{2014} continuing")), "{lines:?}");
    assert!(lines.iter().any(|l| *l == format!("[runner:session] fetched 1/2 outcome branch(es) in {}", work.display())), "{lines:?}");
    let _ = std::fs::remove_dir_all(&root);
}
