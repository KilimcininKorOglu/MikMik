use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::{HANDLER_BUNDLE_ID, SCHEME};

const HANDLER_NAME: &str = "Claude Code URL Handler";
const RETRY_AFTER: Duration = Duration::from_secs(86_400);
const LSREGISTER: &str =
    "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister";

static CLAIMED: AtomicBool = AtomicBool::new(false);

pub(crate) fn register_once() {
    if !cfg!(target_os = "macos") || CLAIMED.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(register);
}

fn bundle() -> PathBuf {
    crate::platform::home_dir().unwrap_or_default().join("Applications").join(format!("{HANDLER_NAME}.app"))
}

fn bundle_executable() -> PathBuf {
    bundle().join("Contents").join("MacOS").join("claude")
}

fn launcher() -> PathBuf {
    let native = crate::platform::home_dir().unwrap_or_default().join(".local").join("bin").join(crate::updater::LAUNCHER);
    if crate::platform::canonicalize(&native).is_ok() {
        return native;
    }
    let exe = std::env::current_exe().unwrap_or_default();
    crate::platform::canonicalize(&exe).unwrap_or(exe)
}

fn disabled() -> bool {
    crate::config::settings_sources()
        .iter()
        .rev()
        .find_map(|(_, value)| value.get("disableDeepLinkRegistration"))
        .and_then(serde_json::Value::as_str)
        == Some("disable")
}

fn register() {
    if disabled() {
        return;
    }
    let launcher = launcher();
    if std::fs::read_link(bundle_executable()).is_ok_and(|target| target == launcher) {
        return;
    }
    let marker = crate::config::config_dir().join(".deep-link-register-failed");
    let recent_failure = std::fs::metadata(&marker)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|at| at.elapsed().ok())
        .is_some_and(|age| age < RETRY_AFTER);
    if recent_failure {
        return;
    }
    match install(&launcher) {
        Ok(()) => {
            crate::skills::debug_log_line(&format!("Auto-registered {SCHEME}:// deep link protocol handler"));
            let _ = std::fs::remove_file(&marker);
        }
        Err(error) => {
            crate::skills::debug_log_at("WARN", &format!("Failed to auto-register deep link protocol handler: {error}"));
            if matches!(crate::platform::errno(&error), Some(libc::EACCES | libc::ENOSPC)) {
                let _ = std::fs::write(&marker, "");
            }
        }
    }
}

fn install(launcher: &Path) -> std::io::Result<()> {
    let bundle = bundle();
    let removed = match std::fs::symlink_metadata(&bundle) {
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(&bundle),
        Ok(_) => std::fs::remove_file(&bundle),
        Err(error) => Err(error),
    };
    match removed {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let executable = bundle_executable();
    std::fs::create_dir_all(executable.parent().unwrap_or(&bundle))?;
    std::fs::write(bundle.join("Contents").join("Info.plist"), info_plist())?;
    crate::platform::symlink(launcher, &executable)?;
    let _ = crate::platform::command(LSREGISTER)
        .arg("-R")
        .arg(&bundle)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    crate::skills::debug_log_line(&format!("Registered {SCHEME}:// protocol handler at {}", bundle.display()));
    Ok(())
}

fn info_plist() -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key>
  <string>{HANDLER_BUNDLE_ID}</string>
  <key>CFBundleName</key>
  <string>{HANDLER_NAME}</string>
  <key>CFBundleExecutable</key>
  <string>claude</string>
  <key>CFBundleVersion</key>
  <string>1.0</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>LSBackgroundOnly</key>
  <true/>
  <key>CFBundleURLTypes</key>
  <array>
    <dict>
      <key>CFBundleURLName</key>
      <string>Claude Code Deep Link</string>
      <key>CFBundleURLSchemes</key>
      <array>
        <string>{SCHEME}</string>
      </array>
    </dict>
  </array>
</dict>
</plist>"#
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_plist_names_the_scheme_and_bundle() {
        let plist = super::info_plist();
        assert!(plist.contains("<string>com.anthropic.claude-code-url-handler</string>"));
        assert!(plist.contains("<string>claude-cli</string>"));
        assert!(plist.ends_with("</dict>\n</plist>"));
    }
}
