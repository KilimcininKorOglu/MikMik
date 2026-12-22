//! Local computer use only. An SDK server with this reserved name is owned by
//! the host, not by the Mac running the CLI. Mode preferences are not grants.
use std::io::{self, Read};
use std::path::Path;

use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use serde_json::Value;

use crate::{config, mcp, policy_limits};

mod app_policy;
mod helper;
mod session;
mod transport;
pub(crate) use helper::serve as helper_serve;
pub(in crate::mcp) use transport::start;
pub(crate) use transport::standalone;
pub(crate) use session::{permission_states, turn_ended};

/// 337 `uje`: an "Open System Settings" row of the permission panel opens the
/// privacy pane. Screen Recording does not also call
/// `CGRequestScreenCaptureAccess` as 2.1.346 does: computer use never raises a
/// TCC prompt.
pub(crate) fn open_privacy_pane(pane: &str) {
    let url = format!("x-apple.systempreferences:com.apple.preference.security?Privacy_{pane}");
    let mut open = crate::runtime_env::command("open");
    open.arg(url).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    if let Some(home) = crate::platform::home_dir() {
        open.current_dir(home);
    }
    if let Ok(mut child) = open.spawn() {
        std::thread::spawn(move || child.wait());
    }
}

const SERVER: &str = "computer-use";
const SWITCH: &str = "--computer-use-mcp";
const UNAVAILABLE: &str = "Computer use is not available in this session.";

pub(crate) const REQUIRES_MACOS: &str = "Requires macOS 14.0";
const MAX_DESKTOP_BYTES: u64 = 10 * 1024 * 1024;

fn macos_major(version: &str) -> Option<u32> {
    let (major, _) = version.strip_prefix("Darwin ")?.split_once('.')?;
    let darwin = major.parse::<u32>().ok()?;
    Some(if darwin <= 24 { darwin.saturating_sub(9) } else { darwin.max(26) })
}

pub(crate) fn unsupported_macos() -> bool {
    cfg!(target_os = "macos") && macos_major(crate::platform::os_version()).is_none_or(|major| major < 14)
}

fn account_key(global: &Value) -> Option<String> {
    let account = global.get("oauthAccount")?;
    let org = account.get("organizationUuid")?.as_str().filter(|s| !s.is_empty())?;
    let user = account.get("accountUuid")?.as_str().filter(|s| !s.is_empty())?;
    Some(format!("{org}:{user}"))
}

fn preferred_mode(global: &Value) -> Option<&'static str> {
    let key = account_key(global)?;
    Some(match global.get("computerUseModes").and_then(|modes| modes.get(&key)).and_then(Value::as_str) {
        Some("full_control") => "Full control",
        _ => "Background",
    })
}

fn background_supported(version: &str, enabled: bool, max: Option<u64>) -> bool {
    enabled && macos_major(version).is_some_and(|major| major >= 15 && max.is_none_or(|n| u64::from(major) <= n))
}

fn background_available() -> bool {
    background_supported(crate::platform::os_version(),
        config::growthbook_feature("tengu_binary_parasol") == Some(Value::Bool(true)),
        config::growthbook_feature("tengu_shimmying_peach").and_then(|v| v.as_u64()))
}

/// 337 `bma`/`jp`: background control is offered when the gates allow it and
/// the helper answers `probe` with SkyLight available. Decided once per
/// process; the probe spawns the helper and lets it go again.
fn background_offered() -> bool {
    static OFFERED: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| background_available() && helper::client::probe_skylight());
    *OFFERED
}

#[derive(Default, Deserialize)]
struct AppLists {
    denied: Vec<String>,
    allowed: Option<Vec<String>>,
}

fn eligibility(global: &Value, subscription: Option<&str>) -> Option<AppLists> {
    let feature = config::growthbook_feature("tengu_malort_pedway")?;
    if feature["enabled"] != true || policy_limits::tainted("hipaa") || !policy_limits::allowed("allow_computer_use") {
        return None;
    }
    let mut lists = AppLists::default();
    account_mode(global, subscription, feature["organizationDecides"] == true, || {
        let Some(raw) = policy_limits::computer_use_apps() else { return false };
        if raw.get("allowed").is_some_and(Value::is_null) {
            return false;
        }
        let Ok(parsed) = serde_json::from_value(raw) else { return false };
        lists = parsed;
        true
    })?;
    Some(lists)
}

pub(crate) fn config_mode(global: &Value, subscription: Option<&str>) -> Option<&'static str> {
    if !background_available() { return None; }
    eligibility(global, subscription)?;
    preferred_mode(global)
}

fn local_account() -> Option<(String, AppLists)> {
    if !cfg!(target_os = "macos") || unsupported_macos() || !crate::transcript::interactive()
        || config::bare_session() || config::safe_mode() || mcp::strict_config()
        || crate::env_registry::env_bool("CLAUDE_CODE_REMOTE") || crate::code_mode::active()
    {
        return None;
    }
    let global = config::read_global_root();
    let key = account_key(&global)?;
    let subscription = crate::oauth::load()?.subscription_type;
    Some((key, eligibility(&global, subscription.as_deref())?))
}

pub(in crate::mcp) fn local_config() -> Option<mcp::ServerConfig> {
    local_account()?;
    let policy = super::Policy::current();
    let cfg = mcp::ServerConfig {
        command: Some(std::env::current_exe().ok()?.to_str()?.into()),
        args: vec![SWITCH.into()],
        kind: Some("stdio".into()),
        ..Default::default()
    };
    (!policy.exclusive() && !policy.blocks(SERVER, &cfg, super::Scope::Dynamic, false)).then_some(cfg)
}

pub(in crate::mcp) fn local(cfg: &mcp::ServerConfig) -> bool {
    cfg.kind.as_deref() == Some("stdio") && cfg.args == [SWITCH]
        && std::env::current_exe().is_ok_and(|exe| exe.to_str() == cfg.command.as_deref())
}

pub(crate) async fn refresh_after_login() {
    if !cfg!(target_os = "macos") { return; }
    if let Some(existing) = mcp::server_config(SERVER) {
        if !local(&existing) { return; }
        mcp::unmount_dynamic(SERVER).await;
    }
    if let Some(config) = local_config() {
        if mcp::disabled_for_project(SERVER) {
            mcp::mount_dynamic_disabled(SERVER, config);
        } else {
            let _ = mcp::mount_dynamic(SERVER, config).await;
        }
    }
}

pub(in crate::mcp) fn opted_out(global: &Value) -> bool {
    account_key(global).is_some_and(|key| global["computerUseChoices"][key] == "off")
}

fn save_choice(root: &mut Value, key: &str, choice: Option<&str>) -> Result<()> {
    ensure!(account_key(root).as_deref() == Some(key), "{UNAVAILABLE}");
    let object = root.as_object_mut().context(UNAVAILABLE)?;
    config::set_path_in(object, &["computerUseChoices", key], choice.map(Value::from));
    Ok(())
}

pub(in crate::mcp) fn disable() {
    if let Some(key) = account_key(&config::read_global_root()) {
        let _ = config::transact_global(|root| save_choice(root, &key, Some("off")));
    }
}

pub(in crate::mcp) async fn confirm_enable() -> Result<()> {
    let (key, _) = local_account().context(UNAVAILABLE)?;
    let session = crate::elicitation::terminal_session().context(UNAVAILABLE)?;
    let message = "Turn on computer use?\nIt can make mistakes or be tricked by websites and docs.\nMikMik takes screenshots as it works, even if your device is locked, and saves them with your conversation. Close anything sensitive.";
    crate::elicitation::confirm_computer_use(&session, message.into(), [false; 3]).await.context(UNAVAILABLE)?;
    let remember = match crate::oauth::load().and_then(|o| o.subscription_type).as_deref() {
        Some("team" | "enterprise") => crate::flags::on("tengu_cheerful_puzzle"),
        _ => config::growthbook_feature("tengu_playful_sifakis") == Some(Value::Bool(true)),
    };
    config::transact_global(|root| save_choice(root, &key, remember.then_some("on")))
}

fn account_mode(global: &Value, subscription: Option<&str>, org_decides: bool, policy_served: impl FnOnce() -> bool) -> Option<&'static str> {
    if org_decides || matches!(subscription, Some("team" | "enterprise")) {
        if !policy_served() {
            return None;
        }
    } else if !matches!(subscription, Some("pro" | "max")) {
        return None;
    }
    preferred_mode(global)
}

fn store_mode(root: &mut Value, key: &str, mode: &str) -> Result<()> {
    ensure!(account_key(root).as_deref() == Some(key), "The signed-in account changed");
    let object = root.as_object_mut().context("Global config must be an object")?;
    config::set_path_in(object, &["computerUseModes", key], Some(Value::String(mode.into())));
    Ok(())
}

pub(crate) fn save_mode(global: &Value, mode: &str) -> Result<()> {
    let key = account_key(global).context("No signed-in account")?;
    config::transact_global(|root| store_mode(root, &key, mode))
}

#[derive(Deserialize, Default)]
struct Preferences {
    #[serde(default, rename = "chicagoUserDeniedBundleIds")]
    denied: Vec<String>,
}

#[derive(Deserialize)]
struct Desktop {
    #[serde(default)]
    preferences: Preferences,
}

fn desktop_denials(path: &Path) -> Result<Vec<String>> {
    let mut options = std::fs::File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let metadata = file.metadata()?;
    ensure!(metadata.is_file() && metadata.len() <= MAX_DESKTOP_BYTES, "not a file of at most 10 MB");
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_DESKTOP_BYTES + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= MAX_DESKTOP_BYTES, "not a file of at most 10 MB");
    Ok(serde_json::from_slice::<Desktop>(&bytes)?.preferences.denied)
}

fn check_targets(arguments: &Value, denied: &[String]) -> Result<()> {
    let requested = arguments.get("apps").and_then(Value::as_array).into_iter().flatten()
        .chain(arguments.get("app"))
        .chain(arguments.get("bundle_id"));
    for id in requested.filter_map(Value::as_str) {
        ensure!(!denied.iter().any(|entry| entry.eq_ignore_ascii_case(id)),
            "{id} is in the user's auto-deny list (the Claude desktop app's Settings → Capabilities or System → Computer use → Denied apps). Requests for {id} are automatically denied.");
    }
    Ok(())
}

fn read_denials() -> Result<Vec<String>> {
    let home = crate::platform::home_dir().context("Computer use call refused for the desktop app’s settings file")?;
    let path = crate::mcp::desktop_import::mac_config_path(&home);
    desktop_denials(&path).with_context(|| format!(
        "Computer use is off because Claude Code couldn’t read the Claude desktop app’s settings file, which can hold apps that the user denied. Ask the user to fix or remove {}, then try again.",
        path.display()
    ))
}

pub(in crate::mcp) fn check_local_call(params: &Value) -> Result<()> {
    ensure!(!unsupported_macos(), "{REQUIRES_MACOS}");
    check_targets(&params["arguments"], &read_denials()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn computer_use_versions_distinguish_local_and_background_support() {
        assert_eq!(macos_major("Darwin 22.6.0"), Some(13));
        assert_eq!(macos_major("Darwin 23.0.0"), Some(14));
        assert_eq!(macos_major("Darwin 24.0.0"), Some(15));
        assert_eq!(macos_major("Darwin 25.1.0"), Some(26));
        assert_eq!(macos_major("Linux 6.1"), None);
        assert!(!background_supported("Darwin 23.6.0", true, None));
        assert!(!background_supported("Darwin 24.0.0", false, None));
        assert!(background_supported("Darwin 24.0.0", true, Some(15)));
        assert!(!background_supported("Darwin 25.0.0", true, Some(15)));
    }

    #[test]
    fn computer_use_follows_sign_in_without_reusing_a_managed_verdict() {
        let mut root = json!({"computerUseModes":{"org:a":"full_control"}});
        assert_eq!(account_mode(&root, None, false, || false), None);
        root["oauthAccount"] = json!({"organizationUuid":"org","accountUuid":"a"});
        assert_eq!(account_mode(&root, Some("pro"), false, || false), Some("Full control"));
        assert_eq!(account_mode(&root, Some("enterprise"), false, || false), None);
        assert_eq!(account_mode(&root, Some("enterprise"), false, || true), Some("Full control"));
        root["oauthAccount"] = Value::Null;
        assert_eq!(account_mode(&root, Some("enterprise"), false, || true), None);
    }

    #[test]
    fn computer_use_mode_is_scoped_to_the_signed_in_organization_and_account() {
        let mut root = json!({"oauthAccount":{"organizationUuid":"org","accountUuid":"a"},
            "computerUseChoices":{"org:a":"off"},"computerUseModes":{"other:a":"full_control"}});
        assert_eq!(preferred_mode(&root), Some("Background"));
        store_mode(&mut root, "org:a", "full_control").unwrap();
        assert_eq!(preferred_mode(&root), Some("Full control"));
        assert_eq!(root["computerUseChoices"]["org:a"], "off");
        root["oauthAccount"]["accountUuid"] = json!("b");
        assert_eq!(preferred_mode(&root), Some("Background"));
        assert!(store_mode(&mut root, "org:a", "background").is_err());
        assert_eq!(root["computerUseModes"]["org:a"], "full_control");
        assert_eq!(root["computerUseModes"]["other:a"], "full_control");
        assert_eq!(preferred_mode(&Value::Null), None);
    }

    #[test]
    fn computer_use_switch_does_not_follow_a_login_into_another_account() {
        let mut root = json!({"oauthAccount":{"organizationUuid":"org","accountUuid":"a"}});
        save_choice(&mut root, "org:a", Some("off")).unwrap();
        assert!(opted_out(&root));
        root["oauthAccount"]["accountUuid"] = json!("b");
        assert!(!opted_out(&root));
        assert!(save_choice(&mut root, "org:a", Some("on")).is_err());
        assert_eq!(root["computerUseChoices"]["org:a"], "off");
    }

    #[test]
    fn computer_use_reloads_desktop_denials_and_fails_closed() {
        let dir = std::env::temp_dir().join(format!("computer-use-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let file = dir.join("desktop.json");
        assert!(desktop_denials(&file).unwrap().is_empty());
        std::fs::write(&file, r#"{"preferences":{"chicagoUserDeniedBundleIds":["com.example.Secret"]}}"#).unwrap();
        let denied = desktop_denials(&file).unwrap();
        assert!(check_targets(&json!({"apps":["com.example.Editor","com.example.secret"]}), &denied).is_err());
        assert!(check_targets(&json!({"app":"com.example.Secret"}), &denied).is_err());
        assert!(check_targets(&json!({"app":"com.example.Editor"}), &denied).is_ok());
        std::fs::write(&file, "{}").unwrap();
        assert!(desktop_denials(&file).unwrap().is_empty());
        std::fs::write(&file, r#"{"preferences":{"chicagoUserDeniedBundleIds":[false]}}"#).unwrap();
        assert!(desktop_denials(&file).is_err());
        std::fs::File::create(&file).unwrap().set_len(MAX_DESKTOP_BYTES + 1).unwrap();
        assert!(desktop_denials(&file).is_err());
        assert!(desktop_denials(&dir).is_err());
        std::fs::remove_file(file).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }
}
