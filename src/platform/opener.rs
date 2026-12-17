use std::io::IsTerminal;
use std::process::{Command, Stdio};

use super::{platform, Platform};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Opened {
    Ok,
    Failed { reason: &'static str, detail: String },
}

impl Opened {
    pub(crate) fn ok(&self) -> bool {
        matches!(self, Opened::Ok)
    }

    pub(crate) fn failed_visibly(&self) -> bool {
        matches!(self, Opened::Failed { reason, .. } if *reason != "timeout")
    }
}

fn env(name: &str) -> Option<String> {
    crate::runtime_env::var(name).ok().filter(|value| !value.is_empty())
}

pub(crate) fn validate(url: &str) -> Result<(), String> {
    let Some((scheme, _)) = url.split_once(':') else { return Err(format!("Invalid URL format: {url}")) };
    if scheme.is_empty() || !scheme.chars().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.')) {
        return Err(format!("Invalid URL format: {url}"));
    }
    let protocol = format!("{}:", scheme.to_lowercase());
    if protocol != "http:" && protocol != "https:" {
        return Err(format!("Invalid URL protocol: must use http:// or https://, got {protocol}"));
    }
    Ok(())
}

pub(crate) fn no_display() -> bool {
    platform() == Platform::Linux && env("DISPLAY").is_none() && env("WAYLAND_DISPLAY").is_none()
}

pub(crate) fn should_print_url() -> bool {
    if !std::io::stdout().is_terminal() {
        return true;
    }
    if env("BROWSER").is_some_and(|browser| browser != "true") {
        return false;
    }
    if env("SSH_CONNECTION").is_some() {
        return true;
    }
    no_display()
}

pub(crate) fn could_not_open(url: &str) -> String {
    format!("Couldn't open your browser. Open {url} yourself.")
}

fn url_command(url: &str) -> Result<Command, Opened> {
    let browser = env("BROWSER");
    if browser.is_none() && no_display() {
        return Err(Opened::Failed { reason: "no_display", detail: String::new() });
    }
    let mut command = if platform() == Platform::Windows {
        let mut command = match browser {
            Some(browser) => {
                let mut command = crate::platform::command(browser);
                command.arg(url.replace('"', "%22"));
                command
            }
            None => {
                let mut command = crate::platform::command("rundll32");
                command.args(["url,OpenURL", url]);
                command
            }
        };
        command.current_dir(super::shell::system_root());
        command
    } else {
        let opener = browser.unwrap_or_else(|| if platform() == Platform::Macos { "open".to_string() } else { "xdg-open".to_string() });
        let mut command = crate::platform::command(opener);
        command.arg(url);
        command
    };
    command.stdin(Stdio::null()).stdout(Stdio::null());
    Ok(command)
}

fn spawn_failure(error: &std::io::Error) -> Opened {
    let reason = match error.kind() {
        std::io::ErrorKind::NotFound => "opener_missing",
        std::io::ErrorKind::PermissionDenied => "spawn_error",
        _ => "unknown",
    };
    Opened::Failed { reason, detail: error.to_string() }
}

fn finished(output: std::process::Output) -> Opened {
    if output.status.success() {
        return Opened::Ok;
    }
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let code = output.status.code();
    let detail = if stderr.is_empty() { format!("exit {}", code.unwrap_or(1)) } else { stderr };
    let reason = match code {
        Some(127) => "opener_missing",
        Some(code) if code > 0 => "nonzero_exit",
        _ => "unknown",
    };
    Opened::Failed { reason, detail }
}

pub(crate) fn open_url(url: &str) -> Opened {
    let mut command = match url_command(url) {
        Ok(command) => command,
        Err(failed) => return failed,
    };
    match command.stderr(Stdio::piped()).spawn() {
        Ok(child) => match child.wait_with_output() {
            Ok(output) => finished(output),
            Err(error) => Opened::Failed { reason: "unknown", detail: error.to_string() },
        },
        Err(error) => spawn_failure(&error),
    }
}

pub(crate) async fn open_url_async(url: &str) -> Opened {
    let command = match url_command(url) {
        Ok(command) => command,
        Err(failed) => return failed,
    };
    let mut command = tokio::process::Command::from(command);
    match command.stderr(Stdio::piped()).spawn() {
        Ok(child) => match child.wait_with_output().await {
            Ok(output) => finished(output),
            Err(error) => Opened::Failed { reason: "unknown", detail: error.to_string() },
        },
        Err(error) => spawn_failure(&error),
    }
}

pub(crate) fn spawn_url(url: &str) -> bool {
    match url_command(url) {
        Ok(mut command) => command.stderr(Stdio::null()).spawn().is_ok(),
        Err(_) => false,
    }
}

pub(crate) fn open_web(url: &str) -> Opened {
    match validate(url) {
        Ok(()) => open_url(url),
        Err(detail) => Opened::Failed { reason: "invalid_url", detail },
    }
}

pub(crate) fn open_path(path: &std::path::Path) -> bool {
    let program = match platform() {
        Platform::Macos => "open",
        Platform::Windows => "explorer",
        _ => "xdg-open",
    };
    let mut command = crate::platform::command(program);
    if !matches!(platform(), Platform::Macos | Platform::Windows) {
        crate::sandbox::helper_env::launch_desktop(&mut command);
    }
    let status = command.arg(path).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
    match status {
        Ok(status) => platform() == Platform::Windows || status.success(),
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_web_links_open_in_a_browser() {
        assert_eq!(validate("ftp://x"), Err("Invalid URL protocol: must use http:// or https://, got ftp:".to_string()));
        assert!(validate("https://claude.ai").is_ok());
        assert_eq!(validate("nothing"), Err("Invalid URL format: nothing".to_string()));
    }
}
