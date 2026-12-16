use super::*;
use crate::platform::Platform;
use std::future::Future;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

struct Fixture {
    dir: PathBuf,
}

impl Fixture {
    fn new() -> Fixture {
        let dir = std::env::temp_dir().join(format!("cr-panes-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        Fixture { dir }
    }

    fn path(&self, name: &str) -> String {
        self.dir.join(name).to_string_lossy().into_owned()
    }

    fn script(&self, name: &str, body: &str) -> String {
        let path = self.path(name);
        let log = self.path(&format!("{name}.log"));
        std::fs::write(&path, format!("#!/bin/sh\n[ \"$1\" = __ready ] && exit 0\nprintf '%s\\n' \"$*\" >> '{log}'\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        for _ in 0..200 {
            match std::process::Command::new(&path).arg("__ready").status() {
                Err(error) if error.raw_os_error() == Some(libc::ETXTBSY) => std::thread::sleep(std::time::Duration::from_millis(10)),
                _ => break,
            }
        }
        path
    }

    fn log(&self, name: &str) -> Vec<String> {
        std::fs::read_to_string(self.path(&format!("{name}.log"))).unwrap_or_default().lines().map(str::to_string).collect()
    }

    fn write(&self, name: &str, text: &str) {
        std::fs::write(self.path(name), text).unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn fake_tmux(fixture: &Fixture) -> String {
    let panes = fixture.path("panes");
    fixture.script(
        "tmux",
        &format!(
            r##"case "$*" in
  *"-V"*) echo "tmux 3.4" ;;
  *"display-message -p #{{pane_id}}"*) echo "%0" ;;
  *"#{{window_id}}"*) echo "@1" ;;
  *"list-panes"*) cat '{panes}' ;;
  *"list-windows"*) echo "swarm-view" ;;
  *"has-session"*) exit 1 ;;
  *"new-session"*) echo "%9" ;;
  *"split-window"*) echo "%7" ;;
esac
exit 0"##
        ),
    )
}

fn inside_tmux_env() -> Env {
    Env { tmux: Some("/tmp/tmux-501/default,4242,0".into()), tmux_pane: Some("%0".into()), ..Env::default() }
}

fn run<F: Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(future)
}

#[test]
fn detection_picks_tmux_inside_tmux_and_the_swarm_session_outside() {
    let fixture = Fixture::new();
    let tmux = fake_tmux(&fixture);
    let inside = Registry::new(inside_tmux_env(), &tmux, "it2", Platform::Macos);
    let found = run(inside.detect("auto", false)).unwrap();
    assert_eq!(found, Detection { backend: Kind::Tmux, is_native: true, needs_it2_setup: false });
    assert_eq!(run(inside.detect("tmux", false)).unwrap(), found);
    let outside = Registry::new(Env::default(), &tmux, "it2", Platform::Linux);
    assert_eq!(run(outside.detect("tmux", false)).unwrap(), Detection { backend: Kind::Tmux, is_native: false, needs_it2_setup: false });
    assert!(fixture.log("tmux").contains(&"-V".to_string()));
}

#[test]
fn without_any_backend_detection_says_how_to_get_tmux() {
    let fixture = Fixture::new();
    let missing = fixture.path("no-such-tmux");
    let registry = Registry::new(Env::default(), &missing, "it2", Platform::Macos);
    assert_eq!(
        run(registry.detect("auto", false)).unwrap_err(),
        "To use agent swarms, install tmux:\n  brew install tmux\nThen start a tmux session with: tmux new-session -s claude"
    );
    let windows = Registry::new(Env::default(), &missing, "it2", Platform::Windows);
    assert!(run(windows.detect("auto", false)).unwrap_err().starts_with("To use agent swarms, you need tmux which requires WSL"));
    let explicit = Registry::new(Env::default(), &missing, "it2", Platform::Macos);
    assert_eq!(
        run(explicit.detect("iterm2", false)).unwrap_err(),
        "teammateMode is set to \"iterm2\" but this session is not running inside iTerm2. Launch Claude from iTerm2, or change teammateMode in settings."
    );
}

fn iterm_env(fixture: &Fixture, it2: &str) -> Env {
    let shell = fixture.script("shell", &format!("echo '{it2}'"));
    Env { term_program: Some("iTerm.app".into()), iterm_session_id: Some("w0t0p0:LEADER-UUID".into()), shell: Some(shell), ..Env::default() }
}

#[test]
fn in_iterm2_the_it2_cli_wins_and_tmux_is_the_fallback_that_wants_setup() {
    let fixture = Fixture::new();
    let tmux = fake_tmux(&fixture);
    let it2 = fixture.script("it2", "exit 0");
    let native = Registry::new(iterm_env(&fixture, &it2), &tmux, "it2", Platform::Macos);
    assert_eq!(run(native.detect("auto", false)).unwrap(), Detection { backend: Kind::Iterm2, is_native: true, needs_it2_setup: false });
    assert_eq!(fixture.log("shell"), ["-lc command -v it2"]);
    assert_eq!(fixture.log("it2"), ["session list"]);

    let broken = fixture.script("broken-it2", "echo 'Python API not enabled' >&2; exit 1");
    let fallback = Registry::new(iterm_env(&fixture, &broken), &tmux, "it2", Platform::Macos);
    assert_eq!(run(fallback.detect("auto", false)).unwrap(), Detection { backend: Kind::Tmux, is_native: false, needs_it2_setup: true });
    let prefers = Registry::new(iterm_env(&fixture, &broken), &tmux, "it2", Platform::Macos);
    assert_eq!(run(prefers.detect("auto", true)).unwrap(), Detection { backend: Kind::Tmux, is_native: false, needs_it2_setup: false });
    let no_tmux = Registry::new(iterm_env(&fixture, &broken), &fixture.path("none"), "it2", Platform::Macos);
    assert_eq!(run(no_tmux.detect("auto", false)).unwrap_err(), "iTerm2 detected but it2 CLI not installed. Install it2 with: pip install it2");
    let explicit = Registry::new(iterm_env(&fixture, &broken), &tmux, "it2", Platform::Macos);
    assert!(run(explicit.detect("iterm2", false)).unwrap_err().starts_with("teammateMode is set to \"iterm2\" but the it2 CLI is not reachable."));
}

#[test]
fn the_mode_and_terminal_decide_when_teammates_stay_in_process() {
    let outside = Registry::new(Env::default(), "tmux", "it2", Platform::Linux);
    assert!(outside.in_process_enabled(true, false, "auto"), "auto outside tmux and iTerm2");
    assert!(!outside.in_process_enabled(true, false, "tmux"));
    assert!(!outside.in_process_enabled(true, false, "iterm2"));
    assert!(outside.in_process_enabled(true, false, "in-process"));
    assert!(outside.in_process_enabled(false, false, "tmux"), "a session that is not interactive");
    assert!(outside.in_process_enabled(true, true, "tmux"), "file-tool reads fenced to the working folders");
    let inside = Registry::new(inside_tmux_env(), "tmux", "it2", Platform::Linux);
    assert!(!inside.in_process_enabled(true, false, "auto"));
    inside.mark_fallback();
    assert!(inside.in_process_enabled(true, false, "auto"), "after a pane backend failed");
    assert!(!inside.in_process_enabled(true, false, "tmux"), "an explicit mode ignores the fallback");
    inside.reset();
    assert!(!inside.in_process_enabled(true, false, "auto"));
    let iterm = Registry::new(Env { terminal: Some("iTerm.app".into()), ..Env::default() }, "tmux", "it2", Platform::Macos);
    assert!(!iterm.in_process_enabled(true, false, "auto"));
}

#[test]
fn the_first_teammate_splits_beside_the_leader_with_its_colour_and_title() {
    let fixture = Fixture::new();
    let tmux = fake_tmux(&fixture);
    fixture.write("panes", "%0\n");
    let registry = Registry::new(inside_tmux_env(), &tmux, "it2", Platform::Macos);
    let created = run(registry.create_pane(Kind::Tmux, "researcher", "purple")).unwrap();
    assert_eq!(created, Created { pane_id: "%7".into(), is_first: true });
    let s = "-S /tmp/tmux-501/default";
    assert_eq!(fixture.log("tmux"), [
        format!("{s} display-message -t %0 -p #{{window_id}}"),
        format!("{s} list-panes -t @1 -F #{{pane_id}}"),
        format!("{s} split-window -d -t %0 -h -l 70% -P -F #{{pane_id}} -- cat"),
        format!("{s} set-option -p -t %7 window-style bg=default,fg=magenta"),
        format!("{s} set-option -p -t %7 pane-border-style fg=magenta"),
        format!("{s} set-option -p -t %7 pane-active-border-style fg=magenta"),
        format!("{s} select-pane -t %7 -T researcher"),
        format!("{s} set-option -p -t %7 pane-border-format #[fg=magenta,bold] #{{pane_title}} #[default]"),
        format!("{s} list-panes -t @1 -F #{{pane_id}}"),
    ]);
}

#[test]
fn later_teammates_split_the_middle_teammate_and_the_leader_keeps_thirty_percent() {
    let fixture = Fixture::new();
    let tmux = fake_tmux(&fixture);
    fixture.write("panes", "%0\n%5\n%6\n");
    let registry = Registry::new(inside_tmux_env(), &tmux, "it2", Platform::Macos);
    let created = run(registry.create_pane(Kind::Tmux, "tester", "orange")).unwrap();
    assert_eq!(created, Created { pane_id: "%7".into(), is_first: false });
    let log = fixture.log("tmux");
    let s = "-S /tmp/tmux-501/default";
    assert!(log.contains(&format!("{s} split-window -d -t %5 -h -P -F #{{pane_id}} -- cat")), "{log:#?}");
    assert!(log.contains(&format!("{s} set-option -p -t %7 pane-border-style fg=colour208")));
    assert_eq!(log[log.len() - 2..], [format!("{s} select-layout -t @1 main-vertical"), format!("{s} resize-pane -t %0 -x 30%")]);
}

#[test]
fn outside_tmux_teammates_fill_the_swarm_window_on_the_team_socket() {
    let fixture = Fixture::new();
    let tmux = fake_tmux(&fixture);
    fixture.write("panes", "%9\n");
    let registry = Registry::new(Env::default(), &tmux, "it2", Platform::Linux);
    let created = run(registry.create_pane(Kind::Tmux, "researcher", "blue")).unwrap();
    assert_eq!(created, Created { pane_id: "%9".into(), is_first: true });
    let l = format!("-L claude-swarm-{}", std::process::id());
    let log = fixture.log("tmux");
    assert_eq!(log[..4], [
        format!("{l} has-session -t claude-swarm"),
        format!("{l} new-session -d -s claude-swarm -n swarm-view -P -F #{{pane_id}} -- cat"),
        format!("{l} list-panes -t claude-swarm:swarm-view -F #{{pane_id}}"),
        format!("{l} set-option -w -t claude-swarm:swarm-view pane-border-status top"),
    ]);
    assert!(log.contains(&format!("{l} select-pane -t %9 -T researcher")));
    fixture.write("panes", "%9\n%7\n");
    let second = run(registry.create_pane(Kind::Tmux, "tester", "green")).unwrap();
    assert_eq!(second, Created { pane_id: "%7".into(), is_first: false });
    let log = fixture.log("tmux");
    assert!(log.contains(&format!("{l} split-window -d -t %9 -h -P -F #{{pane_id}} -- cat")), "{log:#?}");
    assert_eq!(log.last().unwrap(), &format!("{l} select-layout -t claude-swarm:swarm-view tiled"));
}

#[test]
fn a_command_replaces_the_placeholder_and_the_pane_is_killed_on_teardown() {
    let fixture = Fixture::new();
    let tmux = fake_tmux(&fixture);
    let registry = Registry::new(inside_tmux_env(), &tmux, "it2", Platform::Macos);
    let line = "cd /w && env CLAUDECODE=1 /opt/claude --agent-id r@t";
    run(registry.send_command(Kind::Tmux, "%7", line, false)).unwrap();
    let s = "-S /tmp/tmux-501/default";
    assert_eq!(fixture.log("tmux"), [
        format!("{s} set-option -p -t %7 remain-on-exit failed"),
        format!("{s} respawn-pane -k -t %7 -- {line}"),
    ]);
    assert_eq!(
        run(registry.send_command(Kind::Tmux, "%7", "echo \u{7}", false)).unwrap_err(),
        PaneError("Refusing to send command containing control character U+0007 to terminal pane".into())
    );
    assert!(run(registry.kill_pane(Kind::Tmux, "%7", true)));
    assert_eq!(fixture.log("tmux").last().unwrap(), &format!("-L claude-swarm-{} kill-pane -t %7", std::process::id()));
}

#[test]
fn a_split_that_fails_for_room_says_how_to_make_room() {
    let fixture = Fixture::new();
    fixture.write("panes", "%0\n");
    let panes = fixture.path("panes");
    let tmux = fixture.script(
        "tmux",
        &format!("case \"$*\" in *list-panes*) cat '{panes}' ;; *split-window*) echo 'no space for new pane' >&2; exit 1 ;; esac\nexit 0"),
    );
    let registry = Registry::new(inside_tmux_env(), &tmux, "it2", Platform::Macos);
    assert_eq!(
        run(registry.create_pane(Kind::Tmux, "researcher", "blue")).unwrap_err().0,
        "Failed to create teammate pane: no space for new pane\n \u{2014} no room for another tmux split. Spawn fewer concurrent teammates, enlarge your terminal if running inside tmux, or switch to in-process teammates via /config."
    );
}

#[test]
fn iterm_panes_split_from_the_leader_then_from_the_last_teammate() {
    let fixture = Fixture::new();
    let counter = fixture.path("count");
    let it2 = fixture.script(
        "it2",
        &format!(
            "case \"$*\" in *'session split'*) n=$(cat '{counter}' 2>/dev/null || echo 0); n=$((n+1)); echo $n > '{counter}'; echo \"Created new pane: SESSION-$n\" ;; esac\nexit 0"
        ),
    );
    let registry = Registry::new(iterm_env(&fixture, &it2), "tmux", &it2, Platform::Macos);
    let first = run(registry.create_pane(Kind::Iterm2, "researcher", "blue")).unwrap();
    assert_eq!(first, Created { pane_id: "SESSION-1".into(), is_first: true });
    let second = run(registry.create_pane(Kind::Iterm2, "tester", "green")).unwrap();
    assert_eq!(second, Created { pane_id: "SESSION-2".into(), is_first: false });
    run(registry.send_command(Kind::Iterm2, "SESSION-2", "cd /w && env A=1 claude", false)).unwrap();
    assert!(run(registry.kill_pane(Kind::Iterm2, "SESSION-2", false)));
    assert_eq!(fixture.log("it2"), [
        "session split -v -s LEADER-UUID",
        "session split -s SESSION-1",
        "session send -s SESSION-2 \u{15}",
        "session run -s SESSION-2 cd /w && env A=1 claude",
        "session close -f -s SESSION-2",
    ]);
    run(registry.create_pane(Kind::Iterm2, "third", "red")).unwrap();
    assert_eq!(fixture.log("it2").last().unwrap(), "session split -s SESSION-1");
}

#[test]
fn an_iterm_split_aimed_at_a_closed_session_is_retried_from_the_leader() {
    let fixture = Fixture::new();
    let it2 = fixture.script(
        "it2",
        "case \"$*\" in *'split -s GONE'*) echo 'no such session' >&2; exit 1 ;; *'session split'*) echo 'Created new pane: FRESH' ;; *'session list'*) echo 'LEADER-UUID' ;; esac\nexit 0",
    );
    let registry = Registry::new(iterm_env(&fixture, &it2), "tmux", &it2, Platform::Macos);
    registry.iterm.seed_for_test(&["GONE"], true);
    let created = run(registry.create_pane(Kind::Iterm2, "researcher", "blue")).unwrap();
    assert_eq!(created, Created { pane_id: "FRESH".into(), is_first: true });
    assert_eq!(fixture.log("it2"), ["session split -s GONE", "session list", "session split -v -s LEADER-UUID"]);
}

#[test]
fn the_fallback_notice_is_queued_once_per_session() {
    queue_fallback_notice(true);
    let _ = take_fallback_notice();
    queue_fallback_notice(false);
    assert_eq!(take_fallback_notice(), None, "shown once per session");
}
