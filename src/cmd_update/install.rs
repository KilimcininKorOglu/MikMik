//! `mikmik install`: puts a signed release where `install.sh` and `install.ps1`
//! put it. The `claude` command beside it belongs to Claude Code and stays as
//! it is.

use std::future::Future;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::{
    download_asset, err, github_releases_base, launcher, node_error, not_installed, off_path_issue, out, policy_from, record_native,
    release_platform, replace_binary_verified, saved_settings, update_asset, warn, Policy, Style,
};
use crate::config;
use crate::release_verify::{self as verify, Manifest, Refusal, VerifiedRelease};
use crate::updater;

struct Failure {
    message: String,
    force_may_help: bool,
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self { message, force_may_help: false }
    }
}

impl From<Refusal> for Failure {
    fn from(refusal: Refusal) -> Self {
        Self { message: refusal.message, force_may_help: refusal.force_may_help }
    }
}

struct Installed {
    version: String,
    command: PathBuf,
    replaced: bool,
}

fn is_channel(target: &str) -> bool {
    matches!(target, "stable" | "latest")
}

fn save_channel(channel: &str) -> anyhow::Result<()> {
    config::update_settings_file(&config::config_dir().join("settings.json"), |settings| {
        settings.insert("autoUpdatesChannel".to_string(), Value::String(channel.to_string()));
        Ok(true)
    })?;
    Ok(())
}

fn skipped(target: &str, version: &str) -> Failure {
    verify::skipped_message(target, version, save_channel(target).is_ok()).into()
}

async fn verified_release(target: &str, version: &str) -> Result<VerifiedRelease, Failure> {
    let channel = is_channel(target);
    if channel && verify::channel_release_too_old(version) {
        return Err(skipped(target, version));
    }
    let require = if channel { verify::EnforcingRelease::Flag } else { verify::EnforcingRelease::Not };
    match verify::verify_release(version, verify::signature_policy(version, !channel, require)).await {
        Err(refusal) if channel && refusal.skipped_unverified => Err(skipped(target, version)),
        other => other.map_err(Failure::from),
    }
}

/// The limits an install obeys. A version the user names is a deliberate
/// choice, so `minimumVersion` limits only what a channel resolves to.
fn limits(channel: bool, saved: Policy) -> Policy {
    Policy { minimum: saved.minimum.filter(|_| channel), ..saved }
}

/// Only MikMik's own GitHub releases carry a signature that covers the binary.
fn signed_release(base: Option<String>, release: VerifiedRelease, version: &str) -> Result<(String, Manifest), String> {
    match base {
        Some(base) if release.signature_verified => Ok((base, release.manifest)),
        _ => Err(not_installed(version)),
    }
}

/// Puts the binary of `manifest` at `command`. Returns `false`, without a
/// download, when that file is already there and `force` is not set.
async fn place(
    manifest: &Manifest,
    platform: &str,
    command: &Path,
    force: bool,
    download: impl Future<Output = Result<reqwest::Response, String>>,
) -> Result<bool, String> {
    let (size, checksum) = update_asset(manifest, platform)?;
    let present = updater::executable(command) && verify::file_sha256(command).is_ok_and(|found| found == checksum);
    if present && !force {
        return Ok(false);
    }
    let response = download.await?;
    let dir = command.parent().ok_or_else(|| format!("{} has no directory", command.display()))?;
    std::fs::create_dir_all(dir).map_err(|error| node_error(&error, "mkdir", dir))?;
    replace_binary_verified(command, response, size, checksum).await.map_err(|error| error.to_string())?;
    Ok(true)
}

async fn install_target(target: &str, force: bool) -> Result<Installed, Failure> {
    let version = updater::resolve_target(target).await.map_err(|message| Failure { message, force_may_help: true })?;
    if let Some(reason) = limits(is_channel(target), policy_from(&saved_settings())).refusal(&version) {
        return Err(format!("{version} is {reason}.").into());
    }
    let release = verified_release(target, &version).await?;
    let (base, manifest) = signed_release(github_releases_base(), release, &version)?;
    let platform = release_platform()?;
    let command = launcher();
    let replaced = place(&manifest, platform, &command, force, download_asset(&base, &version, platform)).await?;
    Ok(Installed { version, command, replaced })
}

fn save_choices(channel: Option<&str>) -> bool {
    let method = record_native();
    let Some(Err(error)) = channel.map(save_channel) else {
        return method;
    };
    err(&format!("Couldn't save the update channel: {error}\n"));
    false
}

fn report(installed: &Installed, style: &Style) {
    let Installed { version, command, replaced } = installed;
    let done = if *replaced { "MikMik successfully installed!" } else { "This version of MikMik is already installed" };
    out(&format!("{}\n", style.green(&crate::cli_mark(crate::CliGlyph::Tick, done))));
    out(&format!("\n  Version: {version}\n  Location: {}\n\n  Next: Run mikmik --help to get started\n", command.display()));
    if let Some(issue) = off_path_issue(command) {
        out(&format!("\n{}\n{}\n", style.yellow(&warn(&issue.issue)), style.bold(&issue.fix)));
    }
}

pub(crate) async fn install(rest: &[String]) -> i32 {
    let force = rest.iter().any(|arg| arg == "--force");
    let requested = rest.iter().map(String::as_str).find(|arg| !arg.starts_with('-'));
    let target = requested.unwrap_or("latest");
    out("\nChecking installation\u{2026}\n");
    if updater::installable_target(target) {
        out(&format!("Installing MikMik native build {target}\u{2026}\n"));
    }
    match install_target(target, force).await {
        Ok(installed) => {
            report(&installed, &Style(crate::daemon_client::claude_color_level(std::io::stdout().is_terminal()) > 0));
            i32::from(!save_choices(requested.filter(|target| is_channel(target))))
        }
        Err(Failure { message, force_may_help }) => {
            let hint = if force_may_help { "\n\nTry running with --force to override checks\n" } else { "" };
            out(&format!("\u{2718} Couldn't install MikMik\n\n{message}\n{hint}"));
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::test_kit::scratch;
    use sha2::Digest;

    const PLATFORM: &str = "linux-x64";
    const PAYLOAD: &[u8] = b"signed-mikmik-binary";

    fn manifest_of(payload: &[u8], size: usize) -> Manifest {
        let checksum: String = sha2::Sha256::digest(payload).iter().map(|b| format!("{b:02x}")).collect();
        let text = serde_json::json!({
            "version": "2.1.400+mikmik.1",
            "platforms": { PLATFORM: { "checksum": checksum, "size": size, "binary": "mikmik" } }
        });
        verify::parse_manifest(text.to_string().as_bytes()).unwrap()
    }

    fn signed() -> Manifest {
        manifest_of(PAYLOAD, PAYLOAD.len())
    }

    async fn served() -> Result<reqwest::Response, String> {
        Ok(reqwest::Response::from(http::Response::new(PAYLOAD.to_vec())))
    }

    async fn no_download() -> Result<reqwest::Response, String> {
        panic!("nothing may be downloaded")
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> =
            std::fs::read_dir(dir).unwrap().map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        names
    }

    #[tokio::test]
    async fn a_first_install_creates_the_directory_and_a_runnable_file() {
        let root = scratch("install-first");
        let command = root.join("bin").join("mikmik");
        assert_eq!(place(&signed(), PLATFORM, &command, false, served()).await, Ok(true));
        assert_eq!(std::fs::read(&command).unwrap(), PAYLOAD);
        assert!(updater::executable(&command));
        assert_eq!(names(command.parent().unwrap()), ["mikmik"], "no temporary file stays");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_install_replaces_a_link_without_writing_to_its_target() {
        let root = scratch("install-link");
        let build = root.join("build");
        std::fs::write(&build, b"local build").unwrap();
        let command = root.join("mikmik");
        crate::platform::symlink(&build, &command).unwrap();
        assert_eq!(place(&signed(), PLATFORM, &command, false, served()).await, Ok(true));
        assert!(std::fs::symlink_metadata(&command).unwrap().is_file());
        assert_eq!(std::fs::read(&command).unwrap(), PAYLOAD);
        assert_eq!(std::fs::read(&build).unwrap(), b"local build");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_download_that_differs_from_the_manifest_changes_nothing() {
        let root = scratch("install-tampered");
        let command = root.join("mikmik");
        std::fs::write(&command, b"working").unwrap();
        let bad = [
            (manifest_of(b"another-mikmik-build", PAYLOAD.len()), "SHA-256"),
            (manifest_of(PAYLOAD, PAYLOAD.len() - 1), "size"),
            (manifest_of(PAYLOAD, PAYLOAD.len() + 1), "size"),
        ];
        for (manifest, reason) in bad {
            let error = place(&manifest, PLATFORM, &command, true, served()).await.unwrap_err();
            assert!(error.contains(reason), "{error}");
            assert_eq!(std::fs::read(&command).unwrap(), b"working");
            assert_eq!(names(&root), ["mikmik"]);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_release_without_this_platform_creates_nothing() {
        let root = scratch("install-platform");
        let command = root.join("bin").join("mikmik");
        let error = place(&signed(), "darwin-arm64", &command, false, no_download()).await.unwrap_err();
        assert!(error.contains("darwin-arm64"), "{error}");
        assert!(names(&root).is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn an_installed_version_is_downloaded_again_only_with_force() {
        let root = scratch("install-again");
        let command = root.join("mikmik");
        assert_eq!(place(&signed(), PLATFORM, &command, false, served()).await, Ok(true));
        assert_eq!(place(&signed(), PLATFORM, &command, false, no_download()).await, Ok(false));
        assert_eq!(place(&signed(), PLATFORM, &command, true, served()).await, Ok(true));
        std::fs::write(&command, b"damaged").unwrap();
        assert_eq!(place(&signed(), PLATFORM, &command, false, served()).await, Ok(true), "a damaged file is repaired");
        assert_eq!(std::fs::read(&command).unwrap(), PAYLOAD);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn only_a_signed_release_from_github_is_installed() {
        let release = |signature_verified| VerifiedRelease { manifest: signed(), signature_verified };
        let github = || Some("https://github.com/example/mikmik/releases".to_string());
        assert!(signed_release(github(), release(true), "2.1.400").is_ok());
        assert!(signed_release(github(), release(false), "2.1.400").is_err());
        assert!(signed_release(None, release(true), "2.1.400").is_err());
    }

    #[test]
    fn a_named_version_passes_the_users_minimum_but_not_the_organizations_maximum() {
        let saved = || Policy { minimum: Some("2.1.340".into()), required_maximum: Some("2.1.350".into()) };
        assert!(limits(true, saved()).refusal("2.1.330").is_some(), "a channel must not go below minimumVersion");
        assert!(limits(false, saved()).refusal("2.1.330").is_none(), "a named older version is a deliberate choice");
        for channel in [true, false] {
            assert!(limits(channel, saved()).refusal("2.1.345+mikmik.2").is_none());
            assert!(limits(channel, saved()).refusal("2.1.351").is_some());
        }
    }
}
