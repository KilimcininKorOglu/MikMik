use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

pub const GATEWAY_ROUTED: &str = "CLAUDE_BG_GATEWAY_ROUTED";
pub const GATEWAY_LOST: &str = "gateway_lost";
pub const GATEWAY_UNCONFIRMED: &str = "gateway_unconfirmed";
pub const GATEWAY_SET_ASIDE: &str = "gateway_set_aside";

const STOPPED: &str = "No LLM gateway: session stopped.";
const NOTHING_SENT: &str = "No model request was sent.";
const VARIABLES: &str = "your gateway's variables";
const VARIABLES_EXAMPLE: &str = "your gateway's variables (e.g. ANTHROPIC_BASE_URL)";
const MOVES_OTHERS: &str = "moves your other sessions to the gateway too, open ones and past turns included";
pub const STOP_MESSAGE: &str = "No LLM gateway: session stopped. No model request was sent.";

pub fn mark_enabled() -> bool {
    crate::config::growthbook_feature("tengu_bg_gateway_mark").and_then(|value| value.as_bool()).unwrap_or(true)
}

pub fn mark_dir() -> PathBuf {
    crate::config::config_dir().join("daemon").join("gateway-routed")
}

fn mark_path(short: &str) -> PathBuf {
    mark_dir().join(short)
}

fn host_managed_mark(short: &str) -> PathBuf {
    crate::config::config_dir().join("daemon").join("host-managed").join(short)
}

pub fn write_mark(short: &str) {
    if let Err(error) = write_mark_in(&mark_dir(), short) {
        crate::skills::debug_log_at("ERROR", &format!(
            "background session: could not write its LLM gateway mark ({}); the next update may restart it without its gateway",
            crate::node_path::error_code(&error)
        ));
    }
}

fn write_mark_in(dir: &Path, short: &str) -> std::io::Result<()> {
    use crate::platform::DirBuilderExt;
    use crate::platform::OpenOptionsExt;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(dir.join(short)) {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
    }
}

pub fn remove_mark(short: &str) {
    let _ = std::fs::remove_file(mark_path(short));
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mark {
    Set,
    Absent,
    Unreadable(String),
}

pub fn read_mark(short: &str) -> Mark {
    read_mark_at(&mark_path(short), true)
}

fn read_mark_at(path: &Path, retry: bool) -> Mark {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Mark::Set,
        Err(error) if matches!(crate::platform::errno(&error), Some(libc::ENOENT | libc::ENOTDIR)) => Mark::Absent,
        Err(error) => {
            let code = crate::node_path::error_code(&error);
            if retry && matches!(code.as_str(), "EMFILE" | "ENFILE" | "EBUSY" | "EPERM" | "EAGAIN") {
                std::thread::sleep(std::time::Duration::from_millis(50));
                return read_mark_at(path, false);
            }
            Mark::Unreadable(code)
        }
    }
}

fn host_managed(dispatch: &Map<String, Value>) -> bool {
    dispatch_env(dispatch).get("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST").is_some_and(|value| truthy(value))
}

fn truthy(value: &str) -> bool {
    matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")
}

fn dispatch_env(dispatch: &Map<String, Value>) -> BTreeMap<String, String> {
    dispatch
        .get("env")
        .and_then(Value::as_object)
        .map(|env| env.iter().filter_map(|(name, value)| Some((name.clone(), value.as_str()?.to_string()))).collect())
        .unwrap_or_default()
}

fn exec_launch(dispatch: &Map<String, Value>) -> bool {
    dispatch.get("launch").and_then(|launch| launch.get("mode")).and_then(Value::as_str) == Some("exec")
}

fn settings_env() -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    let mut add = |block: Option<&Value>| {
        for (name, value) in block.and_then(Value::as_object).into_iter().flatten() {
            if let Some(text) = value.as_str() {
                env.insert(name.clone(), text.to_string());
            }
        }
    };
    add(crate::config::read_global_root().get("env"));
    let sources = crate::config::settings_sources();
    for wanted in ["userSettings", "policySettings"] {
        add(sources.iter().find(|(source, _)| source == wanted).and_then(|(_, settings)| settings.get("env")));
    }
    env
}

fn from_gateway_shell(dispatch: &Map<String, Value>) -> bool {
    let env = dispatch_env(dispatch);
    let first = dispatch.get("firstStart").is_some_and(|value| value.as_bool() == Some(true))
        || dispatch.get("source").and_then(Value::as_str) == Some("spare");
    crate::bg_env::on_gateway(&env) || (first && env.get("CLAUDE_BG_GATEWAY_WITHHELD").is_some_and(|value| !value.is_empty()))
}

fn session_keeps_gateway(dispatch: &Map<String, Value>, session_env: &BTreeMap<String, String>) -> bool {
    crate::bg_env::on_gateway(&dispatch_env(dispatch)) && crate::bg_env::on_gateway(session_env)
}

pub fn held_on_gateway(dispatch: &Map<String, Value>, session_env: &BTreeMap<String, String>) -> bool {
    if dispatch.get("gatewayRouted") != Some(&Value::Bool(true)) || dispatch.get("gatewayOnWord") == Some(&Value::Bool(true)) || !mark_enabled() {
        return false;
    }
    let mut merged = session_env.clone();
    merged.extend(settings_env());
    !crate::bg_env::on_gateway(&merged)
}

pub fn mark_dispatch(dispatch: &mut Map<String, Value>, session_env: &BTreeMap<String, String>, installed_service: bool) {
    for key in ["gatewayRouted", "gatewayOnWord", "gatewayMarkUnreadable", "gatewayUnderInstalledService"] {
        dispatch.remove(key);
    }
    let short = dispatch.get("short").and_then(Value::as_str).unwrap_or_default().to_string();
    if !mark_enabled() {
        remove_mark(&short);
    }
    if !mark_enabled() || exec_launch(dispatch) || host_managed(dispatch) {
        return;
    }
    let mut merged = session_env.clone();
    merged.extend(settings_env());
    if crate::bg_env::on_gateway(&dispatch_env(dispatch)) && crate::bg_env::on_gateway(&merged) {
        write_mark(&short);
        dispatch.insert("gatewayRouted".into(), Value::Bool(true));
    } else {
        let shell = from_gateway_shell(dispatch);
        if shell && dispatch.get("firstStart") == Some(&Value::Bool(true)) {
            write_mark(&short);
        }
        let mark = if shell { Mark::Set } else { read_mark(&short) };
        if mark != Mark::Absent {
            dispatch.insert("gatewayRouted".into(), Value::Bool(true));
            if !session_keeps_gateway(dispatch, session_env) {
                dispatch.insert("gatewayOnWord".into(), Value::Bool(true));
            }
            if let Mark::Unreadable(code) = mark {
                crate::skills::debug_log_line(&format!(
                    "bg: cannot read the gateway mark of {short} ({code}); treating the session as on an LLM gateway, so its worker stops if it has none"
                ));
                dispatch.insert("gatewayMarkUnreadable".into(), Value::String(code));
            }
        }
    }
    if installed_service {
        dispatch.insert("gatewayUnderInstalledService".into(), Value::Bool(true));
    }
}

pub fn apply_routed_env(env: &mut BTreeMap<String, String>, dispatch: &Map<String, Value>) {
    env.remove(GATEWAY_ROUTED);
    if dispatch.get("gatewayRouted") == Some(&Value::Bool(true)) && mark_enabled() {
        env.insert(GATEWAY_ROUTED.into(), "1".into());
    }
}

pub fn worker_lacks_gateway() -> bool {
    let env: BTreeMap<String, String> = crate::runtime_env::vars().collect();
    env.get(GATEWAY_ROUTED).is_some_and(|value| truthy(value)) && !crate::bg_env::on_gateway(&env) && crate::tips::provider() != "gateway"
}

fn stop_cause() -> &'static str {
    let env: BTreeMap<String, String> = crate::runtime_env::vars().collect();
    if crate::bg_env::settings_moved_route(&env, &crate::config::launch_env) { GATEWAY_SET_ASIDE } else { GATEWAY_LOST }
}

pub fn stop_without_gateway() -> Option<i32> {
    if crate::runtime_env::var("CLAUDE_CODE_SESSION_KIND").as_deref() != Ok("bg") || !worker_lacks_gateway() {
        return None;
    }
    let cause = stop_cause();
    eprintln!("\x1b[31m{STOP_MESSAGE}\x1b[39m");
    super::sidecar::set_cause(cause, None);
    super::sidecar::set_detail(cause, STOP_MESSAGE, None);
    Some(1)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lost {
    MarkUnreadable { code: String, dir: String },
    SettingsSetItAside { daemon_lacks_it: bool, prompt_kept: bool, conversation: bool },
    DaemonLacksIt,
    NoneCarried { cwd: String },
    SettingsUnconfirmed,
}

pub struct KeepOut {
    pub cwd: String,
    pub conversation: bool,
}

fn home_display(path: &Path) -> String {
    let text = path.display().to_string();
    let Some(home) = crate::platform::home_dir().map(|home| home.display().to_string()) else { return text };
    if text == home {
        return "~".into();
    }
    match text.strip_prefix(&format!("{home}/")) {
        Some(rest) => format!("~/{rest}"),
        None => text,
    }
}

pub fn settings_file() -> String {
    home_display(&crate::config::config_dir().join("settings.json"))
}

pub fn crash_detail(lost: &Lost, settings_file: &str, installed_service: bool, keep_out: Option<&KeepOut>) -> String {
    let env_block = format!("in {settings_file}'s env block");
    if let (Some(keep_out), false) = (keep_out, matches!(lost, Lost::MarkUnreadable { .. })) {
        let command = if keep_out.conversation { "--resume" } else { "\"<your task>\"" };
        let set_aside = if matches!(lost, Lost::SettingsSetItAside { .. }) {
            " A setting (ANTHROPIC_BASE_URL, *_BASE_URL or CLAUDE_CODE_USE_*) took this session off the gateway; it may be in that folder's settings, your own, your organization's, a plugin or --settings. A terminal there reads the same settings files: remove the setting before you run that command to stay on the gateway, or keep it to go on without the gateway."
        } else {
            ""
        };
        return format!(
            "{STOPPED} Keep it out of the background: run `claude {command}` in a shell with {VARIABLES} and CLAUDE_CODE_OAUTH_TOKEN, from {}. In the background it may send a saved claude.ai login to the gateway in place of that token.{set_aside} {NOTHING_SENT}",
            keep_out.cwd
        );
    }
    match lost {
        Lost::MarkUnreadable { code, dir } => {
            format!("{STOPPED} It may need one: {dir} can't be read ({code}). Fix access to that folder and reopen. {NOTHING_SENT}")
        }
        Lost::SettingsSetItAside { daemon_lacks_it, prompt_kept, conversation } => {
            let fix = if installed_service {
                format!("remove that setting, put {VARIABLES} {env_block} and reopen")
            } else if *daemon_lacks_it {
                "remove that setting, run `claude daemon stop --any --keep-workers` and reopen from a gateway shell".to_string()
            } else {
                "remove that setting and reopen from a gateway shell".to_string()
            };
            let moves = if installed_service { format!(" That {MOVES_OTHERS}.") } else { String::new() };
            let kept = if *prompt_kept { " Its prompt is kept on this row for that." } else { "" };
            let without = if *conversation {
                "`claude --resume` in its folder picks up this conversation"
            } else {
                "start the task anew with `claude --bg \"<task>\"`"
            };
            format!(
                "{STOPPED} A setting took it off the gateway. To stay on the gateway, {fix}.{moves}{kept} The setting (ANTHROPIC_BASE_URL, *_BASE_URL or CLAUDE_CODE_USE_*) may be in this folder's settings, your own, your organization's, a plugin or --settings (which stays with this session: start a new one). To go without the gateway, use a shell without {VARIABLES}: there {without}. Sessions from a gateway shell stop rather than quietly run without one. {NOTHING_SENT}"
            )
        }
        _ if installed_service => format!(
            "{STOPPED} Set {VARIABLES_EXAMPLE} {env_block}, then reopen. That {MOVES_OTHERS}. The installed background service doesn't see your shell's variables. {NOTHING_SENT}"
        ),
        Lost::NoneCarried { cwd } => format!(
            "{STOPPED} Reopen from {cwd} in a shell that sets {VARIABLES_EXAMPLE}. The other way {MOVES_OTHERS}: set {VARIABLES} {env_block}. {NOTHING_SENT}"
        ),
        Lost::DaemonLacksIt => format!(
            "{STOPPED} Run `claude daemon stop --any --keep-workers` and reopen from a shell that sets {VARIABLES}: the background service lacks the gateway. The other way {MOVES_OTHERS}: set {VARIABLES} {env_block}. {NOTHING_SENT}"
        ),
        Lost::SettingsUnconfirmed => format!(
            "{STOPPED} Set {VARIABLES} {env_block}, then reopen. That {MOVES_OTHERS}. The background service lacks the gateway, and your organization's managed settings couldn't be loaded. {NOTHING_SENT}"
        ),
    }
}

pub fn lost_on_exit(cause: &str, dispatch: &Map<String, Value>, session_env: &BTreeMap<String, String>, cwd: &str, installed_service: bool) -> Option<String> {
    if !matches!(cause, GATEWAY_LOST | GATEWAY_UNCONFIRMED | GATEWAY_SET_ASIDE) || dispatch.get("gatewayRouted") != Some(&Value::Bool(true)) {
        return None;
    }
    let carried = crate::bg_env::on_gateway(&dispatch_env(dispatch));
    let conversation = dispatch.get("launch").and_then(|launch| launch.get("mode")).and_then(Value::as_str) == Some("resume");
    let unreadable = dispatch.get("gatewayMarkUnreadable").and_then(Value::as_str);
    let lost = if from_gateway_shell(dispatch) && cause == GATEWAY_UNCONFIRMED {
        Lost::SettingsUnconfirmed
    } else if let Some(code) = unreadable {
        Lost::MarkUnreadable { code: code.to_string(), dir: mark_dir().display().to_string() }
    } else if cause == GATEWAY_SET_ASIDE {
        Lost::SettingsSetItAside { daemon_lacks_it: carried && !session_keeps_gateway(dispatch, session_env), prompt_kept: false, conversation }
    } else if carried {
        Lost::DaemonLacksIt
    } else {
        Lost::NoneCarried { cwd: cwd.to_string() }
    };
    let installed = installed_service || dispatch.get("gatewayUnderInstalledService") == Some(&Value::Bool(true));
    let keep_out = crate::bg_env::shell_oauth_unrouted(&dispatch_env(dispatch)).then(|| KeepOut { cwd: home_display(Path::new(cwd)), conversation });
    Some(crash_detail(&lost, &settings_file(), installed, keep_out.as_ref()))
}

pub fn respawn_refusal(id: &str, cwd: &str, unreadable: Option<&str>, settings_file: &str, installed_service: bool) -> String {
    let rerun = format!("run `claude respawn {id}`");
    if let Some(code) = unreadable {
        return format!(
            "Not restarted: this session may need an LLM gateway: {} can't be read ({code}). It is still running. Fix access to that folder, then {rerun}.",
            mark_dir().display()
        );
    }
    let still = format!("It is still running. Set {VARIABLES_EXAMPLE} in {settings_file}'s env block, then {rerun}. Setting them there {MOVES_OTHERS}.");
    if installed_service {
        format!("Not restarted: this session runs through an LLM gateway, and the installed background service doesn't see your shell's variables. {still}")
    } else {
        format!("Not restarted: this session runs through an LLM gateway, and a restart from here wouldn't bring one. {still} Without that, a restart from {cwd} in a shell that sets them keeps the gateway only if the background service was started from such a shell too; otherwise it ends the session.")
    }
}

pub fn installed_service() -> bool {
    std::fs::read_to_string(crate::config::config_dir().join("daemon.lock"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .is_some_and(|lock| lock.get("origin").and_then(Value::as_str) == Some("service"))
}

pub fn refuse_respawn(id: &str, cwd: &str) -> Option<String> {
    if !mark_enabled() {
        return None;
    }
    let installed_service = installed_service();
    let mut env = BTreeMap::new();
    let here = std::env::current_dir().is_ok_and(|here| super::sidecar::same_folder(&here, Path::new(cwd)));
    if !installed_service && here {
        env.extend(crate::runtime_env::vars());
    }
    env.extend(settings_env());
    let mark = if crate::bg_env::on_gateway(&env) { Mark::Absent } else { read_mark(id) };
    if mark == Mark::Absent || host_managed_mark(id).exists() {
        return None;
    }
    let unreadable = match &mark {
        Mark::Unreadable(code) => Some(code.as_str()),
        _ => None,
    };
    Some(respawn_refusal(id, &home_display(Path::new(cwd)), unreadable, &settings_file(), installed_service))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mark_is_written_once_owner_only_and_read_back() {
        let root = std::env::temp_dir().join(format!("gateway-mark-{}", uuid::Uuid::new_v4().simple()));
        let dir = root.join("gateway-routed");
        write_mark_in(&dir, "abcd1234").unwrap();
        write_mark_in(&dir, "abcd1234").unwrap();
        #[cfg(unix)]
        assert_eq!(crate::platform::mode(&std::fs::metadata(&dir).unwrap()) & 0o777, 0o700);
        assert_eq!(read_mark_at(&dir.join("abcd1234"), true), Mark::Set);
        assert_eq!(read_mark_at(&dir.join("00000000"), true), Mark::Absent);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_crash_detail_names_the_way_back_to_the_gateway() {
        let file = "~/.claude/settings.json";
        assert_eq!(
            crash_detail(&Lost::NoneCarried { cwd: "~/w".into() }, file, false, None),
            "No LLM gateway: session stopped. Reopen from ~/w in a shell that sets your gateway's variables (e.g. ANTHROPIC_BASE_URL). The other way moves your other sessions to the gateway too, open ones and past turns included: set your gateway's variables in ~/.claude/settings.json's env block. No model request was sent."
        );
        assert_eq!(
            crash_detail(&Lost::DaemonLacksIt, file, true, None),
            "No LLM gateway: session stopped. Set your gateway's variables (e.g. ANTHROPIC_BASE_URL) in ~/.claude/settings.json's env block, then reopen. That moves your other sessions to the gateway too, open ones and past turns included. The installed background service doesn't see your shell's variables. No model request was sent."
        );
        let aside = Lost::SettingsSetItAside { daemon_lacks_it: true, prompt_kept: false, conversation: true };
        assert!(crash_detail(&aside, file, false, None).starts_with(
            "No LLM gateway: session stopped. A setting took it off the gateway. To stay on the gateway, remove that setting, run `claude daemon stop --any --keep-workers` and reopen from a gateway shell. The setting"
        ));
        let unreadable = Lost::MarkUnreadable { code: "EACCES".into(), dir: "/c/daemon/gateway-routed".into() };
        let keep_out = KeepOut { cwd: "~/w".into(), conversation: false };
        assert_eq!(
            crash_detail(&unreadable, file, false, Some(&keep_out)),
            "No LLM gateway: session stopped. It may need one: /c/daemon/gateway-routed can't be read (EACCES). Fix access to that folder and reopen. No model request was sent."
        );
    }

    #[test]
    fn respawn_is_refused_with_the_settings_route() {
        assert_eq!(
            respawn_refusal("abcd1234", "~/w", None, "~/.claude/settings.json", true),
            "Not restarted: this session runs through an LLM gateway, and the installed background service doesn't see your shell's variables. It is still running. Set your gateway's variables (e.g. ANTHROPIC_BASE_URL) in ~/.claude/settings.json's env block, then run `claude respawn abcd1234`. Setting them there moves your other sessions to the gateway too, open ones and past turns included."
        );
    }

    #[test]
    fn only_a_gateway_routed_dispatch_gets_the_routed_variable() {
        let mut env = BTreeMap::from([(GATEWAY_ROUTED.to_string(), "1".to_string())]);
        apply_routed_env(&mut env, &Map::new());
        assert!(!env.contains_key(GATEWAY_ROUTED));
        let mut dispatch = Map::new();
        dispatch.insert("gatewayRouted".into(), Value::Bool(true));
        apply_routed_env(&mut env, &dispatch);
        assert_eq!(env.get(GATEWAY_ROUTED).map(String::as_str), Some("1"));
    }
}
