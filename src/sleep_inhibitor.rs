use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

const HOLD_SECONDS: u64 = 300;
const RESTART_EVERY: Duration = Duration::from_millis(240_000);
const RELEASE_GRACE: Duration = Duration::from_millis(30_000);
const TICK: Duration = Duration::from_millis(500);
/// A watcher tick this late on the wall clock means the computer slept anyway.
const SLEEP_GAP: Duration = Duration::from_secs(30);
/// The shortest unbroken hold the kept-awake notice reports.
const NOTICE_AFTER: Duration = Duration::from_secs(600);
/// The Windows child's exit status when the computer is on battery.
const ON_BATTERY_EXIT: u8 = 3;

/// The user setting that turns the inhibitor off when `false`.
pub const SETTING: &str = "keepAwakeWhileWorking";

// The Windows child holds `ES_CONTINUOUS | ES_SYSTEM_REQUIRED` while the
// computer is plugged in, and ends with Claude Code's own process.
const WINDOWS_HEAD: &str = "$ErrorActionPreference='Stop';Add-Type -Name P -Namespace W -MemberDefinition '[System.Runtime.InteropServices.DllImport(\"kernel32.dll\")] public static extern int SetThreadExecutionState(int esFlags);[System.Runtime.InteropServices.DllImport(\"kernel32.dll\")] public static extern bool GetSystemPowerStatus([System.Runtime.InteropServices.Out] byte[] status);';$parent=[System.Diagnostics.Process]::GetProcessById(";
const WINDOWS_LOOP: &str = ");$status=New-Object byte[] 12;$held=$false;do{if(-not [W.P]::GetSystemPowerStatus($status) -or $status[0] -ne 1){exit ";
const WINDOWS_TAIL: &str = "};if(-not $held){if([W.P]::SetThreadExecutionState(0x80000001) -eq 0){exit 4};$held=$true};}while(-not $parent.WaitForExit(5000))";

type Launch = (&'static str, Vec<String>);

fn windows_script(parent: u32) -> String {
    format!("{WINDOWS_HEAD}{parent}{WINDOWS_LOOP}{ON_BATTERY_EXIT}{WINDOWS_TAIL}")
}

fn has_inhibitor(os: &str) -> bool {
    static SYSTEMD: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| crate::platform::which("systemd-inhibit").is_some());
    matches!(os, "macos" | "windows") || (os == "linux" && *SYSTEMD)
}

fn spawn_args(os: &str, parent: u32) -> Option<Launch> {
    match os {
        "macos" => Some(("caffeinate", vec!["-i".into(), "-t".into(), HOLD_SECONDS.to_string()])),
        "linux" => Some(("systemd-inhibit", vec!["--what=idle:sleep".into(), "sleep".into(), HOLD_SECONDS.to_string()])),
        "windows" => {
            let flags = ["-NoProfile", "-NonInteractive", "-Command"].map(str::to_string);
            Some(("powershell.exe", flags.into_iter().chain([windows_script(parent)]).collect()))
        }
        _ => None,
    }
}

// With no feature payload the macOS terminal runs caffeinate directly:
// it neither offers the preference nor reads it on settings changes.
pub(crate) fn offers_setting() -> bool {
    !cfg!(target_os = "macos") && has_inhibitor(std::env::consts::OS)
}

fn launch() -> Option<Launch> {
    if !has_inhibitor(std::env::consts::OS) {
        return None;
    }
    spawn_args(std::env::consts::OS, std::process::id())
}

/// `keepAwakeWhileWorking` as the settings sources resolve it; `None` when no
/// source sets it.
fn setting() -> Option<bool> {
    if !offers_setting() {
        return None;
    }
    crate::config::with_settings_sources(setting_from)
}

fn setting_from(sources: &[(String, serde_json::Value)]) -> Option<bool> {
    sources.iter().rev().find_map(|(source, settings)| match source.as_str() {
        "userSettings" | "flagSettings" | "policySettings" => settings.get(SETTING)?.as_bool(),
        _ => None,
    })
}

fn enabled(setting: Option<bool>) -> bool {
    setting != Some(false)
}

/// The held time the kept-awake notice reports for a hold that just ended:
/// only while the setting is unset, once a session, and only for an unbroken
/// hold (the child ran throughout and the computer never slept) long enough
/// to matter.
fn kept_awake_ms(setting: Option<bool>, held: Duration, broken: bool, noticed: bool) -> Option<u64> {
    (setting.is_none() && !broken && !noticed && held >= NOTICE_AFTER).then(|| held.as_millis() as u64)
}

#[cfg(windows)]
fn hide_window(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    command.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn hide_window(_: &mut Command) {}

struct Inhibitor {
    launch: fn() -> Option<Launch>,
    ref_count: u32,
    child: Option<Child>,
    pending_kill: Option<Instant>,
    restart_at: Option<Instant>,
    watcher: bool,
    cleanup: bool,
    held_since: Option<SystemTime>,
    ticked_at: Option<SystemTime>,
    broken: bool,
    noticed: bool,
    notice: Option<u64>,
}

static STATE: Mutex<Inhibitor> = Mutex::new(Inhibitor::new(launch));

fn lock() -> std::sync::MutexGuard<'static, Inhibitor> {
    STATE.lock().unwrap_or_else(|poison| poison.into_inner())
}

impl Inhibitor {
    const fn new(launch: fn() -> Option<Launch>) -> Inhibitor {
        Inhibitor {
            launch,
            ref_count: 0,
            child: None,
            pending_kill: None,
            restart_at: None,
            watcher: false,
            cleanup: false,
            held_since: None,
            ticked_at: None,
            broken: false,
            noticed: false,
            notice: None,
        }
    }

    /// Starts the child unless one runs; `false` when this computer has no
    /// inhibitor.
    fn spawn(&mut self) -> bool {
        if self.child.is_some() {
            return true;
        }
        let Some((program, args)) = (self.launch)() else { return false };
        let mut command = crate::platform::command(program);
        crate::sandbox::helper_env::launch_desktop(&mut command);
        hide_window(&mut command);
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        match command.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() {
            Ok(child) => {
                self.child = Some(child);
                crate::skills::debug_log_line(&format!("Started {program} to prevent sleep"));
            }
            Err(error) => {
                self.broken = true;
                crate::skills::debug_log_line(&format!("sleep inhibitor spawn error: {error}"));
            }
        }
        true
    }

    fn kill(&mut self) {
        if let Some(mut child) = self.child.take() {
            #[cfg(target_os = "linux")]
            // SAFETY: the unreaped group leader owns this process group.
            // Stop systemd-inhibit and the sleep command it is waiting for.
            let stopped = unsafe { libc::killpg(child.id() as libc::pid_t, libc::SIGKILL) == 0 };
            #[cfg(not(target_os = "linux"))]
            let stopped = child.kill().is_ok();
            if stopped {
                crate::skills::debug_log_line("Stopped sleep inhibitor, allowing sleep");
            }
            let _ = child.wait();
        }
    }

    fn stop_timers(&mut self) {
        self.pending_kill = None;
        self.restart_at = None;
    }

    fn stop(&mut self) {
        self.stop_timers();
        self.held_since = None;
        self.kill();
    }

    fn start(&mut self, now: Instant, wall: SystemTime) {
        if self.spawn() && self.restart_at.is_none() {
            self.restart_at = Some(now + RESTART_EVERY);
        }
        if self.child.is_some() && self.held_since.is_none() {
            self.held_since = Some(wall);
            self.ticked_at = Some(wall);
            self.broken = false;
        }
    }

    fn acquire(&mut self, on: bool, now: Instant, wall: SystemTime) {
        self.ref_count += 1;
        if self.ref_count != 1 {
            return;
        }
        self.pending_kill = None;
        if on {
            self.start(now, wall);
        } else {
            self.stop();
        }
    }

    fn release(&mut self, setting: Option<bool>, now: Instant, wall: SystemTime) {
        self.ref_count = self.ref_count.saturating_sub(1);
        if self.ref_count != 0 || self.pending_kill.is_some() {
            return;
        }
        self.pending_kill = Some(now + RELEASE_GRACE);
        let Some(since) = self.held_since.take() else { return };
        let held = wall.duration_since(since).unwrap_or_default();
        if let Some(ms) = kept_awake_ms(setting, held, self.broken || self.child.is_none(), self.noticed) {
            self.noticed = true;
            self.notice = Some(ms);
        }
    }

    /// Applies a changed setting to the hold in progress: turning it off stops
    /// the child at once, turning it on mid-turn starts one.
    fn refresh(&mut self, on: bool, now: Instant, wall: SystemTime) {
        if !on {
            self.stop();
        } else if self.ref_count > 0 && self.child.is_none() {
            self.start(now, wall);
        }
    }

    fn tick(&mut self, now: Instant, wall: SystemTime) {
        if self.ticked_at.is_some_and(|at| wall.duration_since(at).unwrap_or_default() > SLEEP_GAP) {
            self.broken = true;
        }
        self.ticked_at = Some(wall);
        if self.child.as_mut().is_some_and(|child| !matches!(child.try_wait(), Ok(None))) {
            self.child = None;
            self.broken = true;
        }
        if self.pending_kill.is_some_and(|at| now >= at) {
            self.stop_timers();
            self.kill();
        }
        if self.restart_at.is_some_and(|at| now >= at) && (self.ref_count > 0 || self.pending_kill.is_some()) {
            crate::skills::debug_log_line("Restarting sleep inhibitor to maintain prevention");
            self.kill();
            self.spawn();
            self.restart_at = Some(now + RESTART_EVERY);
        }
    }
}

extern "C" fn stop_at_exit() {
    let mut state = lock();
    state.ref_count = 0;
    state.stop();
}

fn watch() {
    loop {
        std::thread::sleep(TICK);
        lock().tick(Instant::now(), SystemTime::now());
    }
}

fn arm(state: &mut Inhibitor) {
    if state.child.is_some() && !state.cleanup {
        state.cleanup = true;
        // SAFETY: `stop_at_exit` is an `extern "C"` function without arguments.
        unsafe { libc::atexit(stop_at_exit) };
    }
    if state.restart_at.is_some() && !state.watcher {
        state.watcher = true;
        std::thread::spawn(watch);
    }
}

pub fn acquire() {
    let on = enabled(setting());
    let mut state = lock();
    state.acquire(on, Instant::now(), SystemTime::now());
    arm(&mut state);
}

pub fn release() {
    let setting = setting();
    lock().release(setting, Instant::now(), SystemTime::now());
}

/// Re-reads `keepAwakeWhileWorking` after the settings sources change.
pub fn refresh() {
    let on = enabled(setting());
    let mut state = lock();
    state.refresh(on, Instant::now(), SystemTime::now());
    arm(&mut state);
}

/// The held time of a hold that earned the kept-awake notice, once.
pub fn take_kept_awake() -> Option<u64> {
    if offers_setting() { lock().notice.take() } else { None }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macos_holds_with_a_five_minute_caffeinate_and_windows_with_a_powershell_child() {
        let (program, args) = spawn_args("macos", 1).unwrap();
        assert_eq!(program, "caffeinate");
        assert_eq!(args, ["-i", "-t", "300"]);
        let (program, args) = spawn_args("windows", 4242).unwrap();
        assert_eq!(program, "powershell.exe");
        assert_eq!(args[..3], ["-NoProfile", "-NonInteractive", "-Command"]);
        assert_eq!(args[3], windows_script(4242));
        assert_eq!(args.len(), 4);
    }

    #[test]
    fn linux_holds_idle_and_sleep_but_not_shutdown_for_five_minutes() {
        let (program, args) = spawn_args("linux", 1).unwrap();
        assert_eq!(program, "systemd-inhibit");
        assert_eq!(args, ["--what=idle:sleep", "sleep", "300"]);
        assert!(spawn_args("freebsd", 1).is_none());
    }

    #[test]
    fn the_windows_child_holds_only_on_mains_power_until_its_parent_exits() {
        assert_eq!(
            windows_script(4242),
            "$ErrorActionPreference='Stop';Add-Type -Name P -Namespace W -MemberDefinition '[System.Runtime.InteropServices.DllImport(\"kernel32.dll\")] public static extern int SetThreadExecutionState(int esFlags);[System.Runtime.InteropServices.DllImport(\"kernel32.dll\")] public static extern bool GetSystemPowerStatus([System.Runtime.InteropServices.Out] byte[] status);';$parent=[System.Diagnostics.Process]::GetProcessById(4242);$status=New-Object byte[] 12;$held=$false;do{if(-not [W.P]::GetSystemPowerStatus($status) -or $status[0] -ne 1){exit 3};if(-not $held){if([W.P]::SetThreadExecutionState(0x80000001) -eq 0){exit 4};$held=$true};}while(-not $parent.WaitForExit(5000))"
        );
    }

    #[test]
    fn the_timers_are_the_references() {
        assert_eq!(RESTART_EVERY, Duration::from_secs(240));
        assert_eq!(RELEASE_GRACE, Duration::from_secs(30));
        assert!(RESTART_EVERY < Duration::from_secs(HOLD_SECONDS), "a held inhibitor is replaced before its own timeout ends");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn without_the_preference_macos_still_holds_sleep_during_work() {
        assert!(!offers_setting());
        assert!(enabled(setting()));
        assert_eq!(launch().unwrap().0, "caffeinate");
    }

    #[test]
    fn a_checkout_cannot_reenable_an_inhibitor_the_user_disabled() {
        let settings = |source: &str, on| (source.to_string(), serde_json::json!({(SETTING): on}));
        let sources = [
            settings("userSettings", false),
            settings("projectSettings", true),
            settings("localSettings", true),
            settings("flagSettings", true),
            settings("policySettings", false),
        ];
        assert!(!enabled(setting_from(&sources[..3])));
        assert!(enabled(setting_from(&sources[..4])));
        assert!(!enabled(setting_from(&sources)));
        assert_eq!(setting_from(&sources[1..3]), None);
    }

    #[test]
    fn only_an_explicit_false_turns_keeping_awake_off() {
        assert!(enabled(None));
        assert!(enabled(Some(true)));
        assert!(!enabled(Some(false)));
    }

    #[test]
    fn the_notice_reports_one_long_unbroken_hold_while_the_setting_is_unset() {
        let long = Duration::from_secs(725);
        assert_eq!(kept_awake_ms(None, long, false, false), Some(725_000));
        assert_eq!(kept_awake_ms(Some(true), long, false, false), None, "a chosen setting needs no notice");
        assert_eq!(kept_awake_ms(None, long, true, false), None, "a slept or interrupted hold kept nothing awake");
        assert_eq!(kept_awake_ms(None, long, false, true), None, "once a session");
        assert_eq!(kept_awake_ms(None, Duration::from_secs(599), false, false), None);
    }

    #[cfg(unix)]
    fn sleeper() -> Option<Launch> {
        Some(("sleep", vec!["30".to_string()]))
    }

    #[cfg(unix)]
    #[test]
    fn the_setting_gates_the_hold_and_turning_it_off_stops_one_in_progress() {
        let now = Instant::now();
        let wall = SystemTime::now();
        let mut off = Inhibitor::new(sleeper);
        off.acquire(false, now, wall);
        assert!(off.child.is_none() && off.restart_at.is_none(), "keepAwakeWhileWorking: false spawns nothing");
        off.release(None, now, wall);
        assert!(off.notice.is_none());

        let mut on = Inhibitor::new(sleeper);
        on.acquire(true, now, wall);
        assert!(on.child.is_some() && on.restart_at.is_some());
        on.acquire(true, now, wall);
        on.release(None, now, wall);
        assert!(on.pending_kill.is_none(), "a second holder keeps it");
        on.refresh(false, now, wall);
        assert!(on.child.is_none() && on.restart_at.is_none(), "turning the setting off ends the hold at once");
        on.refresh(true, now, wall);
        assert!(on.child.is_some(), "turning it back on mid-turn holds again");
        on.release(None, now, wall);
        assert!(on.pending_kill.is_some() && on.child.is_some(), "the child outlives the turn by the grace period");
        on.tick(now + RELEASE_GRACE, wall);
        assert!(on.child.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_long_turn_leaves_the_notice_once_and_a_sleep_during_the_hold_suppresses_it() {
        let start = Instant::now();
        let wall = SystemTime::now();
        let mut state = Inhibitor::new(sleeper);
        state.acquire(true, start, wall);
        state.release(None, start, wall + Duration::from_secs(900));
        assert_eq!(state.notice.take(), Some(900_000));
        state.acquire(true, start, wall + Duration::from_secs(1000));
        state.release(None, start, wall + Duration::from_secs(2000));
        assert_eq!(state.notice, None, "shown once a session");
        state.stop();

        let mut slept = Inhibitor::new(sleeper);
        slept.acquire(true, start, wall);
        slept.tick(start, wall + Duration::from_secs(1));
        slept.tick(start, wall + Duration::from_secs(400));
        slept.release(None, start, wall + Duration::from_secs(900));
        assert_eq!(slept.notice, None);
        slept.stop();
    }
}
