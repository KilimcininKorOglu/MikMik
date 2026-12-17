use super::paths::tests::fixture;
use super::paths::Facts;
use super::*;

const ALL: [&str; 10] = [
    "tengu_level_meadow",
    "tengu_gentle_harbor",
    "tengu_dapper_deer",
    "tengu_mellow_platypus",
    "tengu_buzzing_emerson",
    "tengu_golden_panda",
    "tengu_zesty_muffin",
    "tengu_enchanted_pebble",
    "tengu_snazzy_prism",
    "tengu_recursive_glade",
];

fn with_gates<T>(on: &[&str], f: impl FnOnce() -> T) -> T {
    FORCED.with(|c| *c.borrow_mut() = Some(on.iter().map(|s| s.to_string()).collect()));
    let out = f();
    FORCED.with(|c| *c.borrow_mut() = None);
    out
}

#[test]
fn regex_failure_blocks_worktree_commands() {
    let rig = rig();
    let refusal = crate::bash_ast::jsre::fail_next(|| rig.run("git status", false));
    assert_eq!(refusal.unwrap().reason, "unfinished_check");
}

fn shell_word(path: &str) -> String {
    if cfg!(windows) { path.replace('\\', "/") } else { path.to_string() }
}

struct Rig {
    _dir: super::paths::tests::Tmp,
    main: String,
    wt: String,
    facts: Facts,
}

fn rig() -> Rig {
    let (dir, main, wt) = fixture();
    let facts = Facts { process_cwd: main.clone(), home: "/home/nobody".into(), ..Facts::default() };
    Rig { _dir: dir, main, wt, facts }
}

impl Rig {
    fn run(&self, command: &str, agent: bool) -> Option<Refusal> {
        with_gates(&ALL, || judge(&self.facts, command, &self.wt, &self.wt, agent))
    }

    fn says(&self, command: &str) -> String {
        self.run(command, true).map(|r| r.message).unwrap_or_else(|| "(allowed)".into())
    }
}

#[test]
fn plain_commands_in_the_worktree_are_left_alone() {
    let rig = rig();
    for command in ["git status", "git log --oneline -5", "ls -la && git diff", "git commit -m 'x'", "echo hello", "git worktree add scratch-x"] {
        assert_eq!(rig.says(command), "(allowed)", "{command}");
    }
}

#[test]
fn a_command_that_points_git_at_the_shared_checkout_is_refused() {
    let rig = rig();
    let main = &shell_word(&rig.main);
    for (command, why) in [
        (format!("git -C {main} status"), "redirects git to the shared checkout via -C"),
        (format!("git --git-dir={main}/.git log"), "redirects git to the shared checkout via --git-dir"),
        (format!("cd {main} && git status"), "changes directory to the shared checkout"),
        (format!("GIT_DIR={main}/.git git log"), "sets GIT_DIR to the shared checkout"),
        (format!("env -C {main} git status"), "changes directory via env to the shared checkout"),
    ] {
        let r = rig.run(&command, false).unwrap_or_else(|| panic!("{command} was allowed"));
        assert_eq!(r.reason, "command_redirect", "{command}");
        assert!(r.message.contains(why), "{command}: {}", r.message);
        assert!(r.message.starts_with(&format!("This agent is isolated in the worktree {}, but this command", rig.wt)), "{}", r.message);
        assert!(r.message.contains("Refusing to run it \u{2014} a worktree-isolated agent's git operations must target its own worktree. Run the equivalent from"), "{}", r.message);
    }
}

#[test]
fn words_the_shell_fills_in_late_cannot_be_verified() {
    let rig = rig();
    let r = rig.run("git -C \"$(pwd)/..\" status", false).unwrap();
    assert!(r.message.contains("points git at a directory computed at runtime (-C __CMDSUB_OUTPUT__/..), which can't be verified before it runs"), "{}", r.message);
    let r = rig.run("git -C . status", false).unwrap();
    assert!(r.message.contains("points git at a directory computed at runtime (-C .), which can't be verified before it runs"), "{}", r.message);
    let r = rig.run("D=/tmp/x; git -C $D status", false);
    assert!(r.is_none() || r.unwrap().message.contains("can't be verified"));
    let r = rig.run("eval git status", false).unwrap();
    assert!(r.message.contains("runs a string through eval, which can't be verified to stay inside the worktree"), "{}", r.message);
    let r = rig.run("bash -c 'git status'", false).unwrap();
    assert!(r.message.contains("hands text naming git to a shell"), "{}", r.message);
    let r = rig.run("xargs git rm < list", false).unwrap();
    assert!(r.message.contains("feeds git its arguments from stdin at runtime (xargs/parallel)"), "{}", r.message);
}

#[test]
fn rsync_connect_prog_is_refused_however_it_is_spelled() {
    let rig = rig();
    for command in ["RSYNC_CONNECT_PROG='git x' rsync a b", "rsync_connect_prog=x rsync a b", "echo RSYNC_$X_CONNECT_PROG", "export R'S'YNC_CONNECT_PROG=y"] {
        let r = rig.run(command, false).unwrap_or_else(|| panic!("{command} was allowed"));
        assert!(r.message.contains("names RSYNC_CONNECT_PROG"), "{command}: {}", r.message);
    }
    assert_eq!(rig.says("rsync -a a b"), "(allowed)");
}

#[test]
fn an_agent_may_not_rewrite_what_the_worktree_shares() {
    let rig = rig();
    for command in ["git update-ref -d refs/heads/main", "git filter-branch --all", "git symbolic-ref HEAD refs/heads/x", "git reflog expire --all", "git replace a b"] {
        let r = rig.run(command, true).unwrap_or_else(|| panic!("{command} was allowed"));
        assert_eq!(r.reason, "shared_git_state", "{command}");
        assert!(r.message.contains("so this one is refused in every repository"), "{}", r.message);
        assert!(r.message.ends_with("If the task needs it, say so when you report back."), "{}", r.message);
        assert!(rig.run(command, false).is_none(), "{command} is for agents only");
    }
    for fine in ["git update-ref refs/worktree/note HEAD", "git symbolic-ref --short HEAD", "git reflog show", "git replace --list", "git worktree add y", "git worktree list", "git worktree remove ../x --force"] {
        assert_eq!(rig.says(fine), "(allowed)", "{fine}");
    }
    let refused = rig.run("git worktree add ../y", true).unwrap();
    assert!(refused.message.contains("path that can't be verified before it runs"));
}

#[test]
fn the_shared_state_check_waits_for_its_rollout_gate() {
    let rig = rig();
    let off: Vec<&str> = ALL.iter().copied().filter(|g| *g != "tengu_level_meadow").collect();
    let out = with_gates(&off, || judge(&rig.facts, "git update-ref -d refs/heads/main", &rig.wt, &rig.wt, true));
    assert!(out.is_none());
}

#[test]
fn the_guard_gates_are_on_until_a_payload_turns_them_off() {
    for name in ALL {
        assert!(gate(name), "{name} defaults on");
    }
    let rig = rig();
    let r = judge(&rig.facts, "git update-ref -d refs/heads/main", &rig.wt, &rig.wt, true).expect("refused without forced gates");
    assert_eq!(r.reason, "shared_git_state");
    assert!(r.message.contains("so this one is refused in every repository"), "{}", r.message);
}

#[test]
fn options_that_run_programs_or_rewrite_shared_config_are_refused() {
    let rig = rig();
    for (command, why) in [
        ("git config core.hooksPath /tmp/h", "sets core.hooksPath in the configuration the shared checkout reads"),
        ("git config --edit", "rewrites the configuration the shared checkout reads"),
        ("git -c core.sshCommand=x fetch", "passes -c core.sshcommand to git, injecting configuration"),
        ("git fetch --upload-pack=evil origin", "passes --upload-pack=evil to git, which runs a program"),
        ("git checkout --ignore-other-worktrees main", "passes --ignore-other-worktrees"),
        ("git worktree add --force ../w main", "passes --force to git worktree add"),
        ("git bisect run ./t", "asks git bisect run to start another program"),
        ("git maintenance start", "is git maintenance start, which adds the repository to your global git configuration"),
        ("scalar register", "is scalar register, which registers the repository in your global git configuration"),
        ("git apply --unsafe-paths p.diff", "passes --unsafe-paths to git apply"),
    ] {
        let r = rig.run(command, false).unwrap_or_else(|| panic!("{command} was allowed"));
        assert!(r.message.contains(why), "{command}: {}", r.message);
    }
    assert_eq!(rig.says("git config user.name 'a b'"), "(allowed)");
    assert_eq!(rig.says("git config --get core.editor"), "(allowed)");
}

#[test]
fn a_write_option_must_name_a_path_the_guard_can_vouch_for() {
    let rig = rig();
    let main = &shell_word(&rig.main);
    let r = rig.run(&format!("git format-patch -o {main}/patches HEAD~1"), false).unwrap();
    assert!(r.message.contains("gives -o a path in the shared checkout"), "{}", r.message);
    let r = rig.run("git format-patch -o \"$(mktemp -d)\" HEAD~1", false).unwrap();
    assert!(r.message.contains("names git in a form too complex to verify that it stays inside the worktree"), "{}", r.message);
    assert_eq!(rig.says(&format!("git format-patch -o {}/patches HEAD~1", shell_word(&rig.wt))), "(allowed)");
    assert_eq!(rig.says("git format-patch -o /tmp/scratch-nowhere HEAD~1"), "(allowed)");
}

#[test]
fn ordinary_loops_and_source_are_not_git_redirects() {
    let rig = rig();
    for agent in [false, true] {
        for command in ["for d in a b; do echo \"$d\"; done", "source ./env.sh", ". ./env.sh"] {
            assert_eq!(rig.run(command, agent), None, "{command}");
        }
        assert!(rig.run("for d in a b; do git -C \"$d\" status; done", agent).is_some());
        assert!(rig.run("source ./env.sh && git status", agent).is_some());
    }
}

#[test]
fn a_command_too_complex_to_read_that_names_git_is_refused() {
    let rig = rig();
    let r = rig.run("for d in a b; do git -C $d status; done", false);
    assert!(r.is_some());
    let r = rig.run("echo $(echo hi)", false);
    assert!(r.is_none(), "complex but names no git");
}

#[test]
fn the_working_directory_itself_may_not_be_the_shared_checkout() {
    let rig = rig();
    let msg = cwd_refusal(&rig.facts, &rig.main, &rig.wt).unwrap();
    assert!(msg.starts_with(&format!("This agent is isolated in the worktree {}, but this command's working directory resolved to the shared checkout ({})", rig.wt, rig.main)), "{msg}");
    assert!(msg.ends_with(&format!("Re-run the command from {}.", rig.wt)), "{msg}");
    assert_eq!(cwd_refusal(&rig.facts, &format!("{}/sub", rig.wt), &rig.wt), None);
    assert_eq!(cwd_refusal(&rig.facts, "/tmp/scratch-nowhere", &rig.wt), None);
}
