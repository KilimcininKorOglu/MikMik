//! What a sign-in needs to know about the terminal.

use crate::programs::screen;

pub fn no_browser() -> bool {
    use std::io::IsTerminal;
    if !std::io::stdout().is_terminal() {
        return true;
    }
    if crate::runtime_env::var("BROWSER").is_ok_and(|browser| !browser.is_empty() && browser != "true") {
        return false;
    }
    if crate::runtime_env::var_os("SSH_CONNECTION").is_some() {
        return true;
    }
    cfg!(target_os = "linux") && crate::runtime_env::var_os("DISPLAY").is_none() && crate::runtime_env::var_os("WAYLAND_DISPLAY").is_none()
}

pub fn logout_failed() -> bool {
    (screen().logout_failed)()
}
