use super::App;

const STOPPED: &[u8] = b"\x1b_cc-detach-msg;Session stopped.\x1b\\\x1b_cc-daemon-detach\x1b\\";

pub(crate) fn available() -> bool {
    crate::bg_rv::background_session()
}

impl App {
    pub(super) fn stop_background_session(&mut self) {
        if crate::runtime_env::var_os("CLAUDE_JOB_DIR").is_some() {
            if let Some(id) = crate::bg_rv::job_id() {
                crate::bg::stop_from_session(id);
            }
            if crate::runtime_env::var("CLAUDE_BG_BACKEND").as_deref() == Ok("daemon") {
                use std::io::Write;
                let mut out = std::io::stdout();
                let _ = out.write_all(STOPPED);
                let _ = out.flush();
            }
        }
        let _ = super::exit_hint::settle();
        self.quit_from_prompt();
    }
}
