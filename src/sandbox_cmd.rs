use serde_json::{json, Map, Value};

use crate::editor_edits::{invalid_option, invalid_type, js_string, js_trim, key, parse_leaf, unrecognized, utf16_len, Ctx, Issue, Patch, Source};
use crate::platform::{platform, Platform};

const GROUP_HELP: &str = include_str!("../assets/subhelp/sandbox.txt");
const INSTALL_HELP: &str = include_str!("../assets/subhelp/sandbox_install.txt");
const STATUS_HELP: &str = include_str!("../assets/subhelp/sandbox_status.txt");
const UNINSTALL_HELP: &str = include_str!("../assets/subhelp/sandbox_uninstall.txt");

const SUBCOMMANDS: [&str; 4] = ["help", "install", "status", "uninstall"];

fn sub_help(name: &str) -> Option<&'static str> {
    match name {
        "install" => Some(INSTALL_HELP),
        "status" => Some(STATUS_HELP),
        "uninstall" => Some(UNINSTALL_HELP),
        _ => None,
    }
}

pub fn run(args: &[String], positional_only: bool, flag_settings: Option<&str>, setting_sources: Option<&str>) -> i32 {
    let mut unknown: Vec<&String> = Vec::new();
    let mut command: Option<usize> = None;
    let mut operands: Vec<&String> = Vec::new();
    let mut positional = positional_only;
    for (index, arg) in args.iter().enumerate() {
        if positional {
            if operands.is_empty() && unknown.is_empty() && sub_help(arg).is_some() {
                command = Some(index);
                break;
            }
            operands.push(arg);
            continue;
        }
        if arg == "--" {
            if !unknown.is_empty() {
                break;
            }
            positional = true;
            continue;
        }
        if arg.len() > 1 && arg.starts_with('-') {
            unknown.push(arg);
            continue;
        }
        if unknown.is_empty() && operands.is_empty() && sub_help(arg).is_some() {
            command = Some(index);
            break;
        }
        if unknown.is_empty() {
            operands.push(arg);
        } else {
            unknown.push(arg);
        }
    }
    if let Some(index) = command {
        let name = args[index].as_str();
        let rest = &args[index + 1..];
        return match name {
            "install" => leaf(rest, positional, INSTALL_HELP, &[])
                .map_or_else(|code| code, |_| install(flag_settings, setting_sources)),
            "status" => leaf(rest, positional, STATUS_HELP, &[])
                .map_or_else(|code| code, |_| status(flag_settings, setting_sources)),
            _ => leaf(rest, positional, UNINSTALL_HELP, &["--json"])
                .map_or_else(|code| code, |seen| uninstall(seen.iter().any(|flag| flag == "--json"))),
        };
    }
    if operands.first().map(|word| word.as_str()) == Some("help") {
        return match operands.get(1) {
            None => {
                print!("{GROUP_HELP}");
                0
            }
            Some(word) => match sub_help(word) {
                Some(help) => {
                    print!("{help}");
                    0
                }
                None => {
                    eprint!("{GROUP_HELP}");
                    1
                }
            },
        };
    }
    if unknown.iter().any(|arg| *arg == "--help" || *arg == "-h") {
        print!("{GROUP_HELP}");
        return 0;
    }
    if let Some(word) = operands.first() {
        let candidates: Vec<String> = SUBCOMMANDS.iter().map(|name| name.to_string()).collect();
        let close = crate::suggest_similar(word, &candidates);
        let mut message = format!("error: unknown command '{word}'");
        if close.len() > 1 {
            message.push_str(&format!("\n(Did you mean one of {}?)", close.join(", ")));
        } else if let Some(candidate) = close.first() {
            message.push_str(&format!("\n(Did you mean {candidate}?)"));
        }
        eprintln!("{message}");
        return 1;
    }
    if let Some(flag) = unknown.first() {
        let message = match flag.strip_prefix("--") {
            Some(long) => crate::unknown_option(long, &crate::OptionSurface::parse(GROUP_HELP)),
            None => format!("error: unknown option '{flag}'"),
        };
        eprintln!("{message}");
        return 1;
    }
    eprint!("{GROUP_HELP}");
    1
}

fn leaf(args: &[String], positional: bool, help: &str, known: &[&str]) -> Result<Vec<String>, i32> {
    let seen = parse_leaf(args, positional, help, known, None, false, "")?;
    crate::config::init_global_config();
    Ok(seen)
}

fn windows_install_refusal(ctx: &Ctx) -> &'static str {
    if platform() != Platform::Windows {
        return "Windows sandbox install is only available on native Windows.";
    }
    if !Posture::new(ctx).in_enabled_list() {
        return "Sandboxing is disabled for this platform by the enabledPlatforms policy setting.";
    }
    "The Windows sandbox is not enabled on this build."
}

fn install(flag_settings: Option<&str>, setting_sources: Option<&str>) -> i32 {
    let ctx = Ctx::sandbox(flag_settings, setting_sources);
    let answer = json!({"status": "unavailable", "message": windows_install_refusal(&ctx)});
    println!("{}", js_string(&answer));
    1
}

pub(crate) fn command_description() -> String {
    let ctx = Ctx::sandbox(None, None);
    let posture = Posture::new(&ctx);
    let cheap = posture.enabled_in_settings() && posture.in_enabled_list() && posture.supported();
    let dependencies_ok = !cheap || posture.dependency_errors().is_empty();
    let enabled = cheap && dependencies_ok;
    let linux_console = crate::runtime_env::var("TERM").as_deref() == Ok("linux");
    let glyph = match (dependencies_ok, enabled, linux_console) {
        (false, _, false) => "\u{26a0}",
        (false, _, true) => "\u{203c}",
        (true, true, false) => "\u{2714}",
        (true, true, true) => "\u{221a}",
        (true, false, false) => "\u{25ef}",
        (true, false, true) => "( )",
    };
    let mut state = String::from("sandbox disabled");
    if enabled {
        state = if posture.auto_allow_enabled() { "sandbox enabled (auto-allow)" } else { "sandbox enabled" }.to_string();
        if posture.unsandboxed_allowed() {
            state.push_str(", fallback allowed");
        }
    }
    if posture.locked() {
        state.push_str(" (managed)");
    }
    format!("{glyph} {state} (\u{23ce} to configure)")
}

fn status(flag_settings: Option<&str>, setting_sources: Option<&str>) -> i32 {
    let ctx = Ctx::sandbox(flag_settings, setting_sources);
    let posture = Posture::new(&ctx);
    let mut answer = Map::new();
    answer.insert("statusVersion".into(), json!(3));
    answer.insert("available".into(), json!(false));
    answer.insert("installed".into(), json!(false));
    answer.insert("policyLocked".into(), json!(false));
    answer.insert("reasons".into(), json!([windows_install_refusal(&ctx)]));
    answer.insert("supported".into(), json!(posture.supported() && posture.in_enabled_list()));
    answer.insert("enabled".into(), json!(posture.running()));
    let enabled_source = source_of(posture.forced_on(), posture.administered("enabled"), posture.enabled_in_settings());
    answer.insert("enabledSource".into(), json!(enabled_source));
    answer.insert("unavailableReason".into(), posture.unavailable_reason().map_or(Value::Null, Value::String));
    let strict = posture.strict_mode();
    answer.insert("strictMode".into(), json!(strict));
    answer.insert("strictModeSource".into(), json!(source_of(false, posture.administered("allowUnsandboxedCommands"), strict)));
    answer.insert("filesystemPolicy".into(), json!(posture.filesystem_policy()));
    answer.insert("autoAllowBashIfSandboxed".into(), posture.auto_allow());
    let auto_source = if !posture.auto_allow_supported() {
        "unsupported"
    } else if posture.administered("autoAllowBashIfSandboxed") {
        "policy"
    } else if posture.merged_sandbox("autoAllowBashIfSandboxed").is_none() {
        "default"
    } else {
        "settings"
    };
    answer.insert("autoAllowBashIfSandboxedSource".into(), json!(auto_source));
    println!("{}", js_string(&Value::Object(answer)));
    0
}

#[cfg(test)]
#[test]
fn status_respects_invalid_managed_settings_over_local_grants() {
    const CHILD: &str = "CLAUDE_TEST_SANDBOX_POSTURE";
    if crate::runtime_env::var_os(CHILD).is_none() {
        let home = std::env::temp_dir().join(format!("sandbox-posture-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&home).unwrap();
        std::fs::write(home.join("remote-settings.json"), r#"{"sandbox":{"enabled":"bad","allowUnsandboxedCommands":"bad","autoAllowBashIfSandboxed":"bad"}}"#).unwrap();
        std::fs::write(home.join("settings.json"), r#"{"sandbox":{"enabled":false,"allowUnsandboxedCommands":true,"autoAllowBashIfSandboxed":true}}"#).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "sandbox_cmd::status_respects_invalid_managed_settings_over_local_grants"])
            .env_clear()
            .current_dir(&home)
            .env(CHILD, "1")
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("CLAUDE_CONFIG_DIR", &home)
            .env("ANTHROPIC_API_KEY", "test")
            .env("ANTHROPIC_BASE_URL", "http://127.0.0.1:1")
            .env("_CLAUDE_CODE_ASSUME_FIRST_PARTY_BASE_URL", "1")
            .output().unwrap();
        std::fs::remove_dir_all(home).unwrap();
        assert!(output.status.success(), "{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        return;
    }
    let ctx = Ctx::sandbox(None, Some("user"));
    let posture = Posture::new(&ctx);
    assert!(posture.enabled_in_settings());
    assert!(posture.strict_mode());
    assert!(!posture.auto_allow_enabled());
    assert!(posture.administered("autoAllowBashIfSandboxed"));
}

fn source_of(forced: bool, policy: bool, settings: bool) -> &'static str {
    if forced {
        "forced"
    } else if policy {
        "policy"
    } else if settings {
        "settings"
    } else {
        "off"
    }
}

fn uninstall(json_output: bool) -> i32 {
    const MESSAGE: &str = "This command applies to native Windows only. On macOS, Linux and WSL the sandbox adds no account or network filters, so there is nothing to remove.";
    if json_output {
        let answer = json!({"status": "unavailable", "message": MESSAGE, "leftBehind": [], "filtersChecked": false});
        println!("{}", js_string(&answer));
    } else {
        println!("{MESSAGE}");
    }
    1
}

pub fn accept_program(rest: &[String]) -> i32 {
    let path = match rest {
        [dash, rest @ ..] if dash == "--" => rest.first(),
        rest => rest.first(),
    };
    match path {
        None => {
            println!("Nothing to accept.");
            0
        }
        Some(path) => {
            crate::console::cli_error!("Nothing was saved: on this system Claude Code doesn't use a saved path for {}.", node_basename(path));
            1
        }
    }
}

fn node_basename(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    trimmed.rsplit('/').next().unwrap_or_default()
}

fn env_truthy(name: &str) -> bool {
    crate::runtime_env::var(name).is_ok_and(|value| matches!(value.trim().to_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

fn sandbox_of(settings: Option<&Map<String, Value>>) -> Option<&Map<String, Value>> {
    settings.and_then(|settings| settings.get("sandbox")).and_then(Value::as_object)
}

pub(crate) struct Posture<'a> {
    ctx: &'a Ctx,
    merged: Map<String, Value>,
    user: Option<Map<String, Value>>,
}

impl<'a> Posture<'a> {
    pub(crate) fn new(ctx: &'a Ctx) -> Posture<'a> {
        let user = if ctx.enabled(Source::User) { ctx.settings(Source::User) } else { None };
        Posture { ctx, merged: ctx.merged(), user }
    }

    fn policy_sandbox(&self, name: &str) -> Option<&Value> {
        sandbox_of(self.ctx.policy.as_ref()).and_then(|sandbox| sandbox.get(name))
    }

    fn flag_sandbox(&self, name: &str) -> Option<&Value> {
        sandbox_of(self.ctx.flag.as_ref()).and_then(|sandbox| sandbox.get(name))
    }

    fn merged_sandbox(&self, name: &str) -> Option<&Value> {
        sandbox_of(Some(&self.merged)).and_then(|sandbox| sandbox.get(name)).filter(|value| !value.is_null())
    }

    fn administered(&self, name: &str) -> bool {
        self.flag_sandbox(name).is_some() || self.policy_sandbox(name).is_some()
    }

    pub(crate) fn locked(&self) -> bool {
        ["enabled", "autoAllowBashIfSandboxed", "allowUnsandboxedCommands"].iter().any(|name| self.administered(name))
    }

    pub(crate) fn supported(&self) -> bool {
        platform() != Platform::Windows && !crate::sandbox::wsl1()
    }

    pub(crate) fn in_enabled_list(&self) -> bool {
        match self.policy_sandbox("enabledPlatforms") {
            Some(Value::Array(platforms)) => platforms.iter().any(|name| name.as_str() == Some(platform().as_str())),
            _ => true,
        }
    }

    fn scrubbed(&self) -> bool {
        env_truthy("CLAUDE_CODE_SUBPROCESS_ENV_SCRUB")
    }

    pub(crate) fn trusted_tiers_only(&self) -> bool {
        let managed_domains = sandbox_of(self.ctx.policy.as_ref())
            .and_then(|sandbox| sandbox.get("network"))
            .and_then(|network| network.get("allowManagedDomainsOnly"))
            == Some(&Value::Bool(true));
        let fallback = self.policy_sandbox("allowUnsandboxedCommands").or_else(|| self.flag_sandbox("allowUnsandboxedCommands"));
        managed_domains || fallback == Some(&Value::Bool(false))
    }

    fn forced_on(&self) -> bool {
        let administered = self.policy_sandbox("enabled").is_some() || self.flag_sandbox("enabled").is_some();
        !administered
            && sandbox_of(self.user.as_ref()).and_then(|s| s.get("enabled")) == Some(&Value::Bool(true))
            && self.trusted_tiers_only()
    }

    pub(crate) fn enabled_in_settings(&self) -> bool {
        self.forced_on() || self.merged_sandbox("enabled").is_some_and(truthy)
    }

    pub(crate) fn auto_allow_supported(&self) -> bool {
        !self.scrubbed() && platform() != Platform::Windows
    }

    fn auto_allow(&self) -> Value {
        if !self.auto_allow_supported() {
            return json!(false);
        }
        self.merged_sandbox("autoAllowBashIfSandboxed").cloned().unwrap_or_else(|| Value::Bool(crate::sandbox::auto_allow_default()))
    }

    pub(crate) fn auto_allow_enabled(&self) -> bool {
        truthy(&self.auto_allow())
    }

    pub(crate) fn fallback_closed_by_trusted_tier(&self) -> bool {
        let user = sandbox_of(self.user.as_ref()).and_then(|s| s.get("allowUnsandboxedCommands"));
        let value = self.policy_sandbox("allowUnsandboxedCommands").or_else(|| self.flag_sandbox("allowUnsandboxedCommands")).or(user);
        value == Some(&Value::Bool(false))
    }

    fn strict_mode(&self) -> bool {
        self.fallback_closed_by_trusted_tier() || self.merged_sandbox("allowUnsandboxedCommands") == Some(&Value::Bool(false))
    }

    pub(crate) fn dependency_errors(&self) -> Vec<String> {
        self.dependencies().0
    }

    /// Keep an installed helper that cannot start distinct from a missing
    /// package: suggesting installation won't fix a user namespace refusal.
    fn dependencies(&self) -> (Vec<String>, bool) {
        let mut failed_trial = false;
        let errors = match platform().as_str() {
            "windows" => vec!["Windows sandbox is not enabled".to_string()],
            "macos" => {
                // The sandbox manager learns this when its `initialize()`
                // fails; here the backend proves it once with a probe.
                if crate::sandbox::Policy::session().available() {
                    Vec::new()
                } else {
                    vec!["sandbox-exec cannot apply a profile in this process (it is already confined)".to_string()]
                }
            }
            _ => {
                use crate::sandbox::programs::{BWRAP, SOCAT};
                let mut errors = Vec::new();
                let mut dependency = |program: crate::sandbox::programs::Program, label: &str| {
                    let setting = self.policy_sandbox(program.key).and_then(Value::as_str);
                    let found = program.find(setting);
                    if found.is_none() {
                        errors.push(match setting {
                            Some(path) => format!("{label} not executable at {path}"),
                            None => format!("{label} not installed"),
                        });
                    }
                    found
                };
                let bwrap = dependency(BWRAP, "bubblewrap (bwrap)");
                dependency(SOCAT, "socat");
                if errors.is_empty() {
                    if let Some(reason) = bwrap.and_then(crate::sandbox::bubblewrap_refusal) {
                        errors.push(reason);
                        failed_trial = true;
                    }
                }
                errors
            }
        };
        (errors, failed_trial)
    }

    fn running(&self) -> bool {
        self.enabled_in_settings() && self.in_enabled_list() && self.supported() && self.dependency_errors().is_empty()
    }

    pub(crate) fn unavailable_reason(&self) -> Option<String> {
        if !self.enabled_in_settings() || !self.in_enabled_list() {
            return None;
        }
        if !self.supported() {
            return Some(match platform().as_str() {
                "windows" => "sandbox is enabled but the Windows sandbox is not active on this session (feature gate off)".to_string(),
                "wsl" => "sandbox is enabled but WSL1 is not supported (requires WSL2)".to_string(),
                other => format!("sandbox is enabled but {other} is not supported (requires macOS, Linux, or WSL2)"),
            });
        }
        let (errors, failed_trial) = self.dependencies();
        if errors.is_empty() {
            return None;
        }
        if failed_trial {
            return Some(format!("sandbox is enabled but cannot start here: {}", errors.join(", ")));
        }
        let remedy = if platform() == Platform::Macos {
            "run /sandbox for details".to_string()
        } else {
            "install missing tools (e.g. apt install bubblewrap socat) or run /sandbox for details".to_string()
        };
        Some(format!("sandbox is enabled but dependencies are missing: {} \u{b7} {remedy}", errors.join(", ")))
    }

    fn filesystem_policy(&self) -> &'static str {
        if self.scrubbed() || platform() == Platform::Windows {
            return "strict";
        }
        let disabled = |settings: Option<&Map<String, Value>>| {
            sandbox_of(settings).and_then(|s| s.get("filesystem")).and_then(|f| f.get("disabled")).cloned()
        };
        let policy = self.ctx.policy.as_ref();
        let managed_filesystem = sandbox_of(policy).is_some_and(|s| s.contains_key("filesystem"));
        let value = match disabled(policy) {
            Some(value) => Some(value),
            None if managed_filesystem => None,
            None => disabled(self.ctx.flag.as_ref()).or_else(|| disabled(self.user.as_ref())),
        };
        match value {
            Some(value) if truthy(&value) => "relaxed",
            _ => "strict",
        }
    }

    pub(crate) fn unsandboxed_allowed(&self) -> bool {
        !self.strict_mode()
    }

    fn excluded_commands(&self) -> Vec<String> {
        self.merged_sandbox("excludedCommands")
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default()
    }
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0),
        Value::String(text) => !text.is_empty(),
        _ => true,
    }
}

const MODES: [&str; 3] = ["auto-allow", "regular", "disabled"];

struct SandboxEdit {
    mode: Option<String>,
    allow_unsandboxed: Option<bool>,
    exclude: Option<String>,
}

fn parse_sandbox_edit(edit: &Value) -> Result<(SandboxEdit, Map<String, Value>), Issue> {
    let Value::Object(object) = edit else {
        return Err(invalid_type(Vec::new(), "object", Some(edit)));
    };
    let mut written = Map::new();
    let mode = match object.get("mode") {
        None => None,
        Some(Value::String(mode)) if MODES.contains(&mode.as_str()) => Some(mode.clone()),
        Some(_) => return Err(invalid_option(key("mode"), &MODES)),
    };
    if let Some(mode) = &mode {
        written.insert("mode".into(), json!(mode));
    }
    let allow_unsandboxed = match object.get("allowUnsandboxedCommands") {
        None => None,
        Some(Value::Bool(value)) => Some(*value),
        other => return Err(invalid_type(key("allowUnsandboxedCommands"), "boolean", other)),
    };
    if let Some(value) = allow_unsandboxed {
        written.insert("allowUnsandboxedCommands".into(), json!(value));
    }
    let exclude = match object.get("excludeCommand") {
        None => None,
        Some(Value::String(command)) => {
            let trimmed = js_trim(command);
            let length = utf16_len(trimmed);
            if length < 1 {
                return Err(Issue::new(key("excludeCommand"), "too_small", "Too small: expected string to have >=1 characters".into()));
            }
            if length > 1000 {
                return Err(Issue::new(key("excludeCommand"), "too_big", "Too big: expected string to have <=1000 characters".into()));
            }
            Some(trimmed.to_string())
        }
        other => return Err(invalid_type(key("excludeCommand"), "string", other)),
    };
    if let Some(command) = &exclude {
        written.insert("excludeCommand".into(), json!(command));
    }
    if let Some(issue) = unrecognized(Vec::new(), object, &["mode", "allowUnsandboxedCommands", "excludeCommand"]) {
        return Err(issue);
    }
    if written.is_empty() {
        return Err(Issue::new(
            Vec::new(),
            "custom",
            "Nothing to change: none of mode, allowUnsandboxedCommands or excludeCommand was given.".into(),
        ));
    }
    Ok((SandboxEdit { mode, allow_unsandboxed, exclude }, written))
}

fn set_local_sandbox(ctx: &Ctx, values: &[(&str, bool)]) {
    let _ = ctx.update(Source::Local, |settings| {
        let current = sandbox_of(settings);
        let changes: Vec<(String, Patch)> = values
            .iter()
            .filter(|(name, value)| current.and_then(|s| s.get(*name)) != Some(&Value::Bool(*value)))
            .map(|(name, value)| (name.to_string(), Patch::Put(json!(value))))
            .collect();
        (!changes.is_empty()).then(|| Patch::object(vec![("sandbox", Patch::Merge(changes))]))
    });
}

fn exclusion_pattern(command: &str) -> String {
    let command = command.strip_prefix(['"', '\'']).unwrap_or(command);
    let command = command.strip_suffix(['"', '\'']).unwrap_or(command);
    js_trim(command).to_string()
}

pub(crate) fn settings_edit(ctx: &Ctx, edit: &Value) -> Result<Value, String> {
    let (edit, written) = parse_sandbox_edit(edit).map_err(|issue| {
        let path = issue.dotted();
        let path = if path.is_empty() { "edit".to_string() } else { path };
        format!("Not a sandbox settings edit ({path}: {}).", issue.message)
    })?;
    let posture = Posture::new(ctx);
    if !posture.supported() || !posture.in_enabled_list() {
        return Err("Sandboxing is not available on this platform.".into());
    }
    if posture.locked() {
        return Err("Sandbox settings are set by a higher-priority configuration and cannot be changed here.".into());
    }
    if !ctx.enabled(Source::Local) {
        return Err("This session doesn't read this folder's settings, so the change wouldn't apply. You can set it in your own settings (~/.claude/settings.json). If you trust this folder later, start a new session.".into());
    }
    if edit.mode.as_deref().is_some_and(|mode| mode != "disabled") {
        let errors = posture.dependency_errors();
        if !errors.is_empty() {
            return Err(format!("The sandbox cannot run on this machine yet: {}", errors.join("; ")));
        }
    }
    let auto_allow_supported = posture.auto_allow_supported();
    if edit.mode.as_deref() == Some("auto-allow") && !auto_allow_supported {
        return Err("Auto-allow is not available on this platform.".into());
    }
    if edit.mode.as_deref() == Some("disabled") && posture.forced_on() {
        return Err("Sandboxing is required here and cannot be turned off.".into());
    }
    if edit.allow_unsandboxed.is_some() && posture.fallback_closed_by_trusted_tier() {
        return Err("The unsandboxed fallback is set by a higher-priority configuration and cannot be changed here.".into());
    }
    let mut target = Source::Local;
    match edit.mode.as_deref() {
        Some("auto-allow") => set_local_sandbox(ctx, &[("enabled", true), ("autoAllowBashIfSandboxed", true)]),
        Some("regular") if auto_allow_supported => {
            set_local_sandbox(ctx, &[("enabled", true), ("autoAllowBashIfSandboxed", false)])
        }
        Some("regular") => set_local_sandbox(ctx, &[("enabled", true)]),
        Some(_) if auto_allow_supported => set_local_sandbox(ctx, &[("enabled", false), ("autoAllowBashIfSandboxed", false)]),
        Some(_) => set_local_sandbox(ctx, &[("enabled", false)]),
        None => {}
    }
    if let Some(value) = edit.allow_unsandboxed {
        set_local_sandbox(ctx, &[("allowUnsandboxedCommands", value)]);
    }
    if edit.mode.is_some() || edit.allow_unsandboxed.is_some() {
        let (enabled, auto_allow) = match edit.mode.as_deref() {
            Some("auto-allow") => (Some(true), Some(true)),
            Some("regular") => (Some(true), auto_allow_supported.then_some(false)),
            Some(_) => (Some(false), auto_allow_supported.then_some(false)),
            None => (None, None),
        };
        crate::sandbox::root_move_hold::after_sandbox_edit(enabled, auto_allow, edit.allow_unsandboxed);
        crate::sandbox::refresh_session();
    }
    let pattern = edit.exclude.as_deref().map(exclusion_pattern);
    if let Some(pattern) = &pattern {
        if pattern.is_empty() {
            return Err("The command pattern is empty.".into());
        }
        let trusted_only = posture.trusted_tiers_only();
        if trusted_only && !ctx.enabled(Source::User) {
            return Err("This session's sandbox policy limits exclusions to trusted settings (managed policy, a --settings file, user settings), and user settings are turned off here (--setting-sources), so there is no settings file where the exclusion would take effect. Re-enable user settings, or add it to the managed or --settings configuration.".into());
        }
        target = if trusted_only { Source::User } else { Source::Local };
        let pattern = pattern.clone();
        let _ = ctx.update(target, move |settings| {
            let mut list: Vec<Value> =
                sandbox_of(settings).and_then(|s| s.get("excludedCommands")).and_then(Value::as_array).cloned().unwrap_or_default();
            if list.iter().any(|entry| entry.as_str() == Some(pattern.as_str())) {
                return None;
            }
            list.push(json!(pattern));
            Some(Patch::object(vec![("sandbox", Patch::Merge(vec![("excludedCommands".into(), Patch::Put(Value::Array(list)))]))]))
        });
    }
    let after = Posture::new(ctx);
    let mode_landed = match edit.mode.as_deref() {
        None => true,
        Some("disabled") => !after.enabled_in_settings(),
        Some(mode) => after.enabled_in_settings() && (mode == "auto-allow") == after.auto_allow_enabled(),
    };
    let fallback_landed = edit.allow_unsandboxed.map_or(true, |wanted| wanted == after.unsandboxed_allowed());
    let excluded = after.excluded_commands();
    let exclusion_landed = pattern.as_ref().map_or(true, |wanted| excluded.contains(wanted));
    if !(mode_landed && fallback_landed && exclusion_landed) {
        let file = if target == Source::User { "~/.claude/settings.json" } else { "the project's .claude/settings.local.json" };
        return Err(format!("The settings file could not be updated. Check that {file} can be written."));
    }
    Ok(json!({"ok": true, "written": written}))
}
