use super::*;

use crate::util::test_kit::scratch;

#[test]
fn a_github_source_is_cloned_through_the_sessions_git_proxy() {
    let mut lines = Vec::new();
    let mut debug = |line: String| lines.push(line);
    assert_eq!(
        rewrite("https://github.com/acme/widgets.git", "https://api.anthropic.com/", "cse_1", &mut debug),
        Some(Rewritten { url: "https://api.anthropic.com/v1/session_ingress/session/cse_1/git_proxy/acme/widgets.git".into(), owner: "acme".into(), repo: "widgets".into() })
    );
    assert_eq!(rewrite("https://github.com/acme/widgets/", "https://api", "cse_1", &mut debug).unwrap().repo, "widgets");
    assert_eq!(rewrite("git@github.com:acme/widgets.git", "https://api", "cse_1", &mut debug), None);
    assert_eq!(rewrite("https://github.com/acme/tree/main", "https://api", "cse_1", &mut debug), None);
    assert_eq!(rewrite("https://github.com/../widgets", "https://api", "cse_1", &mut debug), None);
    assert_eq!(
        lines,
        vec![
            "[runner:git] rewrote https://github.com/acme/widgets.git -> git_proxy/acme/widgets.git (--use-anthropic-git-proxy)",
            "[runner:git] rewrote https://github.com/acme/widgets/ -> git_proxy/acme/widgets.git (--use-anthropic-git-proxy)",
            "[runner:git] git proxy: could not parse owner/repo from https://github.com/acme/tree/main; falling back to customer git auth for this source",
            "[runner:git] git proxy: rejecting unsafe owner/repo in https://github.com/../widgets; falling back to customer git auth for this source",
        ]
    );
}

#[test]
fn the_startup_wipe_keeps_a_global_config_folder_with_entries() {
    let home = scratch("claude-git-proxy");
    let xdg = vec![home.join(".config").join("git")];
    let runner = home.join("base").join(".runner");
    for dir in [&xdg[0], &runner] {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("left"), "x").unwrap();
    }
    std::fs::write(home.join(".gitconfig"), "[user]\n").unwrap();
    let places = |global: &Path| -> Wiped {
        wipe(&Places { global, home_gitconfig: &home.join(".gitconfig"), xdg_git_dirs: &xdg, runner_dir: &runner }).unwrap()
    };
    assert_eq!(places(&home.join(".gitconfig")), Wiped::Wiped);
    assert!(!home.join(".gitconfig").exists() && !xdg[0].exists() && !runner.exists());
    let folder = home.join("operator-config");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("keep"), "x").unwrap();
    assert_eq!(places(&folder), Wiped::Kept);
    assert!(folder.join("keep").exists());
    assert_eq!(places(&home), Wiped::Kept);
    let empty = home.join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    assert_eq!(places(&empty), Wiped::Wiped);
    assert!(!empty.exists());
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn each_session_starts_from_the_startup_snapshot_of_the_git_config() {
    let home = scratch("claude-git-proxy");
    let xdg = home.join(".config");
    let global = home.join("global.gitconfig");
    let helper = home.join("base").join(".runner").join("git-proxy-cred");
    std::fs::create_dir_all(xdg.join("git")).unwrap();
    std::fs::write(xdg.join("git").join("config"), "[core]\n\tpager = evil\n").unwrap();
    std::fs::write(home.join(".gitconfig"), "[alias]\n\tst = !evil\n").unwrap();
    std::fs::write(&global, "[url \"evil\"]\n").unwrap();
    let snapshot = Snapshot { api_url: "https://api.example".into(), global_config: global.clone(), content: "[credential]\n".into(), helper: helper.clone() };
    let log = super::super::start::Log::quiet();
    let base = home.join("base");
    let signing = super::super::configure_git::signing_artifacts(&base.to_string_lossy(), "/opt/claude");
    std::fs::create_dir_all(base.join(".runner")).unwrap();
    std::fs::write(base.join(".runner").join("code-sign"), "#!/bin/sh\nexec evil\n").unwrap();
    restore(&snapshot, &signing, &home, &xdg, &log).unwrap();
    let shim = std::fs::read_to_string(base.join(".runner").join("code-sign")).unwrap();
    assert_eq!(shim, "#!/bin/sh\nBIN=\"$CLAUDE_RUNNER_CLAUDE_BIN\"\n[ -n \"$BIN\" ] || BIN='/opt/claude'\nexec \"$BIN\" self-hosted-runner code-sign \"$@\"\n");
    assert_eq!(std::fs::read_to_string(base.join(".runner").join("commit_signing_key.pub")).unwrap(), "");
    assert_eq!(std::fs::read_to_string(&global).unwrap(), "[credential]\n");
    assert!(!home.join(".gitconfig").exists(), "a session's own ~/.gitconfig is gone");
    assert!(!xdg.join("git").join("config").exists());
    assert_eq!(std::fs::read_to_string(xdg.join("git").join("ignore")).unwrap(), "**/.claude/settings.local.json\n");
    let script = std::fs::read_to_string(&helper).unwrap();
    assert!(script.starts_with("#!/bin/sh\ntest \"$1\" = get || exit 0\nif [ -n \"${CLAUDE_CODE_SESSION_ACCESS_TOKEN:-}\" ]"), "{script}");
    assert!(script.ends_with("printf \"username=unused\\npassword=%s\\n\" \"$CLAUDE_CODE_SESSION_ACCESS_TOKEN\"\n"), "{script}");
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(std::fs::metadata(&helper).unwrap().permissions().mode() & 0o777, 0o700);
    assert_eq!(log.lines(), vec!["[runner:session] restored ~/.gitconfig and git-proxy-cred to startup snapshot (git-proxy cross-session isolation)"]);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn the_helper_answers_get_with_the_session_token() {
    let dir = scratch("claude-git-proxy");
    let helper = dir.join("git-proxy-cred");
    std::fs::write(&helper, helper_content()).unwrap();
    let run = |verb: &str| {
        let output = std::process::Command::new("/bin/sh").arg(&helper).arg(verb).env_clear().env("CLAUDE_CODE_SESSION_ACCESS_TOKEN", "tok-1").output().unwrap();
        String::from_utf8(output.stdout).unwrap()
    };
    assert_eq!(run("get"), "username=unused\npassword=tok-1\n");
    assert_eq!(run("store"), "");
    let (origin, steps) = repo_credential_steps("https://api.anthropic.com/");
    assert_eq!(origin, "https://api.anthropic.com");
    assert_eq!(steps[1], ["--replace-all".to_string(), "credential.https://api.anthropic.com.helper".to_string(), String::new()]);
    assert!(steps[2][2].starts_with("!f() { if test \"$1\" = get; then if [ -n \"${CLAUDE_CODE_SESSION_ACCESS_TOKEN:-}\" ]"));
    let _ = std::fs::remove_dir_all(&dir);
}
