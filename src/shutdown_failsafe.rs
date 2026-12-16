use std::io::Write;
use std::time::Duration;

pub(crate) fn budget(session_end: Duration) -> Duration {
    (session_end + Duration::from_secs(5)).max(Duration::from_secs(5))
}

pub(crate) fn arm(after: Duration, code: i32) {
    std::thread::spawn(move || {
        std::thread::sleep(after);
        crate::tui::exit_hint::failsafe();
        let _ = std::io::stdout().flush();
        crate::tools::bash::exit_sweep();
        std::process::exit(code);
    });
}
