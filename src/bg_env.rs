use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{LazyLock, Mutex};

pub(crate) const SESSION_ONLY: &[&str] = &[
    crate::code_mode::text::KEY,
    "CLAUDE_CODE_SAFE_MODE",
    "CLAUDE_CODE_SIMPLE",
    "CLAUDE_CODE_RESTRICTED",
    "CLAUDE_CODE_RESTRICT_PERSONAL_CONFIG",
    "CLAUDE_CODE_USER_DELEGATED_SESSION",
    "CLAUDE_CODE_USER_DELEGATED_SESSION_DIRECT_API",
    "CLAUDE_CODE_USER_DELEGATED_SESSION_ALLOWED_CHECK_MODELS",
    "CLAUDE_CODE_USER_DELEGATED_SESSION_ANY_CHECK_MODEL",
    "CLAUDE_CODE_USER_DELEGATED_SESSION_SERVER_CHECK_PROVIDERS",
    "CLAUDE_CODE_USER_DELEGATED_SESSION_ROUTINE_SERVER_CHECK_PROVIDERS",
    "CLAUDE_CODE_PERSONAL_CONFIG_FIX",
    "CLAUDE_BG_POST_CLEAR_RESPAWN",
    "CLAUDE_CODE_RESUME_INTERRUPTED_TURN",
    "CLAUDE_CODE_RESUME_SHOWS_CUT_OFF_CALLS",
    "CLAUDE_CODE_RESUME_INTERRUPTED_TURN_MAX_AGE_MS",
    "CLAUDE_CODE_RESUME_PROMPT",
    "CLAUDE_CODE_RESUME_REASON",
    "CLAUDE_CODE_QUESTION_PREVIEW_FORMAT",
    "CLAUDE_CODE_QUESTION_EXTENDED",
    "CLAUDE_CODE_QUESTION_OPTIONAL_DESCRIPTIONS",
    "CLAUDE_CODE_AGENT_PROGRESS_SUMMARIES",
    "CLAUDE_CODE_REMOTE_MCP_CONFIG",
    "CLAUDE_CODE_WARN_DISK_FREE_GIB",
    "CLAUDE_CODE_WARN_MEMORY_FREE_GIB",
    "CLAUDE_CODE_MCP_APPS_HOST",
    "CLAUDE_CODE_ATTACHMENTS_BY_PATH",
    "CLAUDE_CODE_SLEEP_COMPACT",
    "CLAUDE_CODE_SLEEP_COMPACT_AFTER_MS",
    "CLAUDE_CODE_RESUME_SESSIONSTART_HOOKS_WAIT_MS",
    "CLAUDE_CODE_HOST_PROMPT_SUPERSEDES_RECORD",
    "CLAUDE_CODE_HOST_WORKTREE",
    "CLAUDE_CODE_HOST_WORKTREE_FENCE",
    "CLAUDE_CODE_SDK_HAS_OAUTH_REFRESH",
    "CLAUDE_CODE_SDK_READS_SESSION_STATE",
    "CLAUDE_CODE_SDK_READS_STARTUP_MARKS",
    "GITHUB_ACTIONS",
    "CLAUDECODE",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_BRIDGE_SESSION_ID",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_CHROME_MCP_ORG_DENIED",
    "CLAUDE_CHROME_TAB_GROUP_KEY",
    "CLAUDE_CODE_HOST_SKILL_CATALOG",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_CODE_COWORK_FRAME_ARTIFACTS",
    "CLAUDE_CODE_HOST_SCHEDULED_RUN",
    "CLAUDE_CODE_ARTIFACT_SHARE",
    "CLAUDE_CODE_ARTIFACT_VERSIONS",
    "CLAUDE_CODE_AUTOUPDATER_DISABLED_BY_HOST",
    "CLAUDE_CODE_REMOTE_TOOLS_HOST_ALLOWS_UNATTENDED",
    "CLAUDE_CODE_SKILL_PROPOSALS",
    "CLAUDE_CODE_BRIDGE_CHILD_AUTO_DEFAULT",
    "CLAUDE_CODE_BRIDGE_CHILD_ARTIFACT",
    "CLAUDE_CODE_BRIDGE_CHILD_MACHINE_SETTINGS",
    "CLAUDE_CODE_BRIDGE_CHILD_PROJECTS_ENTRYPOINT",
    "CLAUDE_RUNNER_UPDATE_BIN",
    "CLAUDE_CODE_EVAL_INTERVIEW_SESSION",
    "CLAUDE_CODE_EVAL_ARTIFACT_STUB_DIR",
    "CLAUDE_CODE_EVAL_ALLOW_ARTIFACT_PUBLISH",
    "CLAUDE_CODE_EVAL_ALLOW_FLAG_OVERRIDES",
    "CLAUDE_CODE_EVAL_CONFINED",
    "CLAUDE_BG_RV_AUTH",
    "CLAUDE_BG_PTY_AUTH",
    "CLAUDE_BG_SOCKET_TOKENS_PATH",
    "CLAUDE_BG_ISOLATION",
    "CLAUDE_CODE_RESUME_SOURCE_ALIVE",
    "CLAUDE_BG_SESSION_PERMISSION_RULES",
    "CLAUDE_BG_MEMORY_TOGGLED_OFF",
    "CLAUDE_BG_AUTO_MEMORY_OFF",
    "CLAUDE_BG_GATEWAY_WITHHELD",
    "CLAUDE_BG_SESSION_CREDENTIAL",
    "CLAUDE_BG_WORKSPACE_TRUSTED",
    "CLAUDE_BG_CARRIED_PROMPTS_SHA256",
    "CLAUDE_CODE_COORDINATOR_MODE",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_AX_SCREEN_READER",
    "CLAUDE_CODE_SKIP_PROMPT_HISTORY",
    "ANTHROPIC_MODEL",
    "CLAUDE_CODE_PLUGIN_DIRS",
    "TERM_PROGRAM",
    "TERM_PROGRAM_VERSION",
    "__CFBundleIdentifier",
    "KITTY_WINDOW_ID",
    "WT_SESSION",
    "KONSOLE_VERSION",
    "VTE_VERSION",
    "ZED_TERM",
    "ZELLIJ",
    "TMUX",
    "TMUX_PANE",
    "CLAUDE_CODE_TMUX_SESSION",
    "CLAUDE_CODE_TMUX_PREFIX",
    "CLAUDE_CODE_TMUX_PREFIX_CONFLICTS",
    "STY",
    "CLAUDE_CODE_RELAUNCH_TERMINAL_SIZE",
    "CLAUDE_CODE_RELAUNCH_HOME_TRUST",
    "CLAUDE_RELAUNCH_SESSION_ADD_DIRS",
    "CLAUDE_CODE_RELAUNCH_PROACTIVITY_BASELINE",
    "CLAUDE_CODE_RELAUNCH_PROACTIVITY_LEVEL",
    "CLAUDE_CODE_RELAUNCH_PROACTIVITY_DECIDED",
    "CLAUDE_CODE_RELAUNCH_PROACTIVITY_EVER_ON",
    "LC_TERMINAL",
    "SSH_CONNECTION",
    "SSH_CLIENT",
    "SSH_TTY",
    "COLORFGBG",
    "CURSOR_TRACE_ID",
    "GIT_ASKPASS",
    "SSH_ASKPASS",
    "SSH_ASKPASS_REQUIRE",
    "VSCODE_GIT_ASKPASS_MAIN",
    "VSCODE_GIT_ASKPASS_NODE",
    "VSCODE_GIT_ASKPASS_EXTRA_ARGS",
    "VSCODE_GIT_IPC_HANDLE",
    "TERMINAL_EMULATOR",
    "ITERM_SESSION_ID",
    "GNOME_TERMINAL_SERVICE",
    "XTERM_VERSION",
    "ALACRITTY_LOG",
    "TILIX_ID",
    "TERMINATOR_UUID",
    "ConEmuANSI",
    "ConEmuPID",
    "ConEmuTask",
    "MSYSTEM",
    "CLAUDE_CODE_SSE_PORT",
    "FORCE_CODE_TERMINAL",
];

pub(crate) const PROVIDER_SCOPED: &[&str] = &[
    "ANTHROPIC_MODEL",
    "ANTHROPIC_DEFAULT_MODEL",
    "ANTHROPIC_DEFAULT_FABLE_MODEL",
    "ANTHROPIC_DEFAULT_FABLE_MODEL_DESCRIPTION",
    "ANTHROPIC_DEFAULT_FABLE_MODEL_NAME",
    "ANTHROPIC_DEFAULT_FABLE_MODEL_SUPPORTED_CAPABILITIES",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL_DESCRIPTION",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL_SUPPORTED_CAPABILITIES",
    "ANTHROPIC_DEFAULT_OPUS_MODEL",
    "ANTHROPIC_DEFAULT_OPUS_MODEL_DESCRIPTION",
    "ANTHROPIC_DEFAULT_OPUS_MODEL_NAME",
    "ANTHROPIC_DEFAULT_OPUS_MODEL_SUPPORTED_CAPABILITIES",
    "ANTHROPIC_DEFAULT_SONNET_MODEL",
    "ANTHROPIC_DEFAULT_SONNET_MODEL_DESCRIPTION",
    "ANTHROPIC_DEFAULT_SONNET_MODEL_NAME",
    "ANTHROPIC_DEFAULT_SONNET_MODEL_SUPPORTED_CAPABILITIES",
    "ANTHROPIC_SMALL_FAST_MODEL",
    "ANTHROPIC_SMALL_FAST_MODEL_AWS_REGION",
    "CLAUDE_CODE_SUBAGENT_MODEL",
    "CLAUDE_CODE_WORKFLOW_SUBAGENT_MODEL",
    "CLAUDE_CODE_3P_PROBE_WROTE_SONNET_DEFAULT",
    "CLAUDE_CODE_3P_PROBE_WROTE_OPUS_DEFAULT",
    "CLAUDE_CODE_3P_PROBE_WROTE_HAIKU_DEFAULT",
    "CLAUDE_CODE_3P_SEEDED_SONNET_DEFAULT",
    "CLAUDE_CODE_3P_SEEDED_OPUS_DEFAULT",
    "ANTHROPIC_CUSTOM_MODEL_OPTION",
    "ANTHROPIC_CUSTOM_MODEL_OPTION_DESCRIPTION",
    "ANTHROPIC_CUSTOM_MODEL_OPTION_NAME",
    "ANTHROPIC_CUSTOM_MODEL_OPTION_SUPPORTED_CAPABILITIES",
    "CLAUDE_CODE_SUBAGENT_MODEL_FORCE",
    "CLAUDE_CODE_CLIENT_DATA_URL",
    "CLAUDE_CODE_ALLOW_OTHER_MODELS",
    "CLAUDE_CODE_REMOVE_PROMPT_STRINGS",
    "CLAUDE_CODE_ATTRIBUTION_PROJECT",
    "CLAUDE_CODE_SKIP_PLUGIN_LOCAL_MCP_SERVERS",
    "CLAUDE_CODE_SKIP_PLUGIN_MCP_BUNDLES",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_ANTHROPIC_AWS",
    "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD",
    "CLAUDE_CODE_USE_MANTLE",
    "CLAUDE_CODE_USE_GATEWAY",
    "ANTHROPIC_FOUNDRY_RESOURCE",
    "ANTHROPIC_VERTEX_PROJECT_ID",
    "ANTHROPIC_AWS_WORKSPACE_ID",
    "ANTHROPIC_GOOGLE_CLOUD_PROJECT",
    "ANTHROPIC_GOOGLE_CLOUD_LOCATION",
    "ANTHROPIC_GOOGLE_CLOUD_WORKSPACE_ID",
    "CLOUD_ML_REGION",
    "CLAUDE_CODE_EXTRA_BODY",
    "CLAUDE_CODE_AUTO_MODE_MODEL",
    "ANTHROPIC_BASE_URL",
    "_CLAUDE_CODE_ASSUME_FIRST_PARTY_BASE_URL",
    "ANTHROPIC_BEDROCK_BASE_URL",
    "ANTHROPIC_VERTEX_BASE_URL",
    "ANTHROPIC_FOUNDRY_BASE_URL",
    "ANTHROPIC_AWS_BASE_URL",
    "ANTHROPIC_GOOGLE_CLOUD_BASE_URL",
    "ANTHROPIC_BEDROCK_MANTLE_BASE_URL",
    "CLAUDE_CODE_ARTIFACTS_API_BASE_URL",
    "CLAUDE_CODE_ARTIFACTS_API_TOKEN",
    "CLAUDE_CODE_ARTIFACT_ASSET_BASE_URL",
    "CLAUDE_CODE_ARTIFACT_LIVE_BASE_URL",
    "CLAUDE_CODE_ARTIFACT_SYNC_BASE_URL",
    "CLAUDE_CODE_ARTIFACT_VIEWER_BASE_URL",
    "CLAUDE_CODE_MEMORY_API_BASE_URL",
    "CLAUDE_CODE_MEMORY_API_TOKEN",
    "CLAUDE_CODE_SKIP_BEDROCK_AUTH",
    "CLAUDE_CODE_SKIP_VERTEX_AUTH",
    "CLAUDE_CODE_SKIP_FOUNDRY_AUTH",
    "CLAUDE_CODE_SKIP_ANTHROPIC_AWS_AUTH",
    "CLAUDE_CODE_SKIP_ANTHROPIC_GOOGLE_CLOUD_AUTH",
    "CLAUDE_CODE_SKIP_MANTLE_AUTH",
    "ANTHROPIC_CUSTOM_HEADERS",
    "ANTHROPIC_UNIX_SOCKET",
    "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST",
    "CLAUDE_CODE_HOST_AUTH_ENV_VAR",
    "CLAUDE_CODE_HOST_GATEWAY_LINEAGE",
    "CLAUDE_CODE_HOST_CREDS_FILE",
];

pub(crate) const PROVIDER_ALLOW: &[&str] = &[
    "CLAUDE_CONFIG_DIR",
    "CLAUDE_INTERNAL_FC_OVERRIDES",
    "ANTHROPIC_MODEL",
    "ANTHROPIC_DEFAULT_MODEL",
    "ANTHROPIC_DEFAULT_FABLE_MODEL",
    "ANTHROPIC_DEFAULT_FABLE_MODEL_DESCRIPTION",
    "ANTHROPIC_DEFAULT_FABLE_MODEL_NAME",
    "ANTHROPIC_DEFAULT_FABLE_MODEL_SUPPORTED_CAPABILITIES",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL_DESCRIPTION",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL_SUPPORTED_CAPABILITIES",
    "ANTHROPIC_DEFAULT_OPUS_MODEL",
    "ANTHROPIC_DEFAULT_OPUS_MODEL_DESCRIPTION",
    "ANTHROPIC_DEFAULT_OPUS_MODEL_NAME",
    "ANTHROPIC_DEFAULT_OPUS_MODEL_SUPPORTED_CAPABILITIES",
    "ANTHROPIC_DEFAULT_SONNET_MODEL",
    "ANTHROPIC_DEFAULT_SONNET_MODEL_DESCRIPTION",
    "ANTHROPIC_DEFAULT_SONNET_MODEL_NAME",
    "ANTHROPIC_DEFAULT_SONNET_MODEL_SUPPORTED_CAPABILITIES",
    "ANTHROPIC_SMALL_FAST_MODEL",
    "ANTHROPIC_SMALL_FAST_MODEL_AWS_REGION",
    "CLAUDE_CODE_SUBAGENT_MODEL",
    "CLAUDE_CODE_WORKFLOW_SUBAGENT_MODEL",
    "CLAUDE_CODE_3P_PROBE_WROTE_SONNET_DEFAULT",
    "CLAUDE_CODE_3P_PROBE_WROTE_OPUS_DEFAULT",
    "CLAUDE_CODE_3P_PROBE_WROTE_HAIKU_DEFAULT",
    "CLAUDE_CODE_3P_SEEDED_SONNET_DEFAULT",
    "CLAUDE_CODE_3P_SEEDED_OPUS_DEFAULT",
    "ANTHROPIC_CUSTOM_MODEL_OPTION",
    "ANTHROPIC_CUSTOM_MODEL_OPTION_DESCRIPTION",
    "ANTHROPIC_CUSTOM_MODEL_OPTION_NAME",
    "ANTHROPIC_CUSTOM_MODEL_OPTION_SUPPORTED_CAPABILITIES",
    "CLAUDE_CODE_SUBAGENT_MODEL_FORCE",
    "CLAUDE_CODE_CLIENT_DATA_URL",
    "CLAUDE_CODE_ALLOW_OTHER_MODELS",
    "CLAUDE_CODE_ATTRIBUTION_PROJECT",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_ANTHROPIC_AWS",
    "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD",
    "CLAUDE_CODE_USE_MANTLE",
    "CLAUDE_CODE_USE_GATEWAY",
    "ANTHROPIC_FOUNDRY_RESOURCE",
    "ANTHROPIC_VERTEX_PROJECT_ID",
    "ANTHROPIC_AWS_WORKSPACE_ID",
    "ANTHROPIC_GOOGLE_CLOUD_PROJECT",
    "ANTHROPIC_GOOGLE_CLOUD_LOCATION",
    "ANTHROPIC_GOOGLE_CLOUD_WORKSPACE_ID",
    "CLOUD_ML_REGION",
    "AWS_REGION",
    "AWS_DEFAULT_REGION",
    "ANTHROPIC_BEDROCK_REGION_PREFIX",
    "AWS_PROFILE",
    "AWS_CONFIG_FILE",
    "AWS_SHARED_CREDENTIALS_FILE",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GOOGLE_CLOUD_PROJECT",
    "GCLOUD_PROJECT",
    "CLAUDE_SECURESTORAGE_CONFIG_DIR",
    "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST",
    "CLAUDE_CODE_HOST_GATEWAY_LINEAGE",
];

const FLAG_ONLY: &[&str] = &["CLAUDE_CODE_SUBAGENT_MODEL_FORCE", "CLAUDE_CODE_HOST_GATEWAY_LINEAGE"];

const LAUNCHER_ONLY: &[&str] = &[
    "CLAUDE_BG_DISPATCHER_SUBSCRIPTION_TYPE",
    "CLAUDE_BG_DISPATCHER_RATE_LIMIT_TIER",
    "CLAUDE_BG_WORKSPACE_TRUSTED",
    "CLAUDE_BG_CARRIED_PROMPTS_SHA256",
    "CLAUDE_CODE_RESUME_TRANSCRIPT_PATH",
    "CLAUDE_BRIDGE_REATTACH_SESSION",
    "CLAUDE_BG_PTY_AUTH",
    "CLAUDE_PTY_HOST_NO_STABLE_PATH",
];

pub(crate) const COMMAND_MARKS: &[&str] = &["CLAUDE_CODE_SHELL_RUN"];

fn truthy(value: &str) -> bool {
    matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")
}

pub(crate) fn delegated_direct_api() -> bool {
    crate::runtime_env::var("CLAUDE_CODE_USER_DELEGATED_SESSION_DIRECT_API").is_ok_and(|value| truthy(&value))
}

pub(crate) fn user_delegated_session() -> bool {
    delegated_direct_api()
        || crate::runtime_env::var("CLAUDE_CODE_USER_DELEGATED_SESSION").is_ok_and(|value| truthy(&value))
}

fn truthy_at(env: &BTreeMap<String, String>, name: &str) -> bool {
    env.get(name).is_some_and(|value| truthy(value))
}

fn set_at<'a>(env: &'a BTreeMap<String, String>, name: &str) -> Option<&'a String> {
    env.get(name).filter(|value| !value.is_empty())
}

const CREDENTIALS: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "AWS_BEARER_TOKEN_BEDROCK",
    "ANTHROPIC_FOUNDRY_API_KEY",
    "ANTHROPIC_FOUNDRY_AUTH_TOKEN",
    "ANTHROPIC_AWS_API_KEY",
];

const STATIC_CLOUD_KEYS: &[&str] = &["AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY", "AWS_SESSION_TOKEN"];

const CLOUD_IDENTITY: &[&str] = &[
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AWS_PROFILE",
    "AWS_CONFIG_FILE",
    "AWS_SHARED_CREDENTIALS_FILE",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GOOGLE_CLOUD_PROJECT",
];

const PROVIDER_SELECTORS: &[&str] = &[
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_ANTHROPIC_AWS",
    "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD",
    "CLAUDE_CODE_USE_MANTLE",
    "CLAUDE_CODE_USE_GATEWAY",
    "ANTHROPIC_FOUNDRY_RESOURCE",
    "ANTHROPIC_VERTEX_PROJECT_ID",
    "ANTHROPIC_AWS_WORKSPACE_ID",
    "ANTHROPIC_GOOGLE_CLOUD_PROJECT",
    "ANTHROPIC_GOOGLE_CLOUD_LOCATION",
    "ANTHROPIC_GOOGLE_CLOUD_WORKSPACE_ID",
    "CLOUD_ML_REGION",
];

const HOST_ROUTING: &[&str] =
    &["ANTHROPIC_UNIX_SOCKET", "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST", "CLAUDE_CODE_HOST_AUTH_ENV_VAR"];

const SKIP_AUTH: &[&str] = &[
    "CLAUDE_CODE_SKIP_BEDROCK_AUTH",
    "CLAUDE_CODE_SKIP_VERTEX_AUTH",
    "CLAUDE_CODE_SKIP_FOUNDRY_AUTH",
    "CLAUDE_CODE_SKIP_ANTHROPIC_AWS_AUTH",
    "CLAUDE_CODE_SKIP_ANTHROPIC_GOOGLE_CLOUD_AUTH",
    "CLAUDE_CODE_SKIP_MANTLE_AUTH",
];

struct Route {
    endpoint: &'static str,
    selection: Option<&'static str>,
    companions: [&'static str; 2],
}

const ROUTES: &[Route] = &[
    Route {
        endpoint: "ANTHROPIC_BASE_URL",
        selection: None,
        companions: ["_CLAUDE_CODE_ASSUME_FIRST_PARTY_BASE_URL", "ANTHROPIC_CUSTOM_HEADERS"],
    },
    Route {
        endpoint: "ANTHROPIC_BEDROCK_BASE_URL",
        selection: Some("CLAUDE_CODE_USE_BEDROCK"),
        companions: ["CLAUDE_CODE_SKIP_BEDROCK_AUTH", "ANTHROPIC_CUSTOM_HEADERS"],
    },
    Route {
        endpoint: "ANTHROPIC_VERTEX_BASE_URL",
        selection: Some("CLAUDE_CODE_USE_VERTEX"),
        companions: ["CLAUDE_CODE_SKIP_VERTEX_AUTH", "ANTHROPIC_CUSTOM_HEADERS"],
    },
    Route {
        endpoint: "ANTHROPIC_FOUNDRY_BASE_URL",
        selection: Some("CLAUDE_CODE_USE_FOUNDRY"),
        companions: ["CLAUDE_CODE_SKIP_FOUNDRY_AUTH", "ANTHROPIC_CUSTOM_HEADERS"],
    },
    Route {
        endpoint: "ANTHROPIC_AWS_BASE_URL",
        selection: Some("CLAUDE_CODE_USE_ANTHROPIC_AWS"),
        companions: ["CLAUDE_CODE_SKIP_ANTHROPIC_AWS_AUTH", "ANTHROPIC_CUSTOM_HEADERS"],
    },
    Route {
        endpoint: "ANTHROPIC_GOOGLE_CLOUD_BASE_URL",
        selection: Some("CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD"),
        companions: ["CLAUDE_CODE_SKIP_ANTHROPIC_GOOGLE_CLOUD_AUTH", "ANTHROPIC_CUSTOM_HEADERS"],
    },
    Route {
        endpoint: "ANTHROPIC_BEDROCK_MANTLE_BASE_URL",
        selection: Some("CLAUDE_CODE_USE_MANTLE"),
        companions: ["CLAUDE_CODE_SKIP_MANTLE_AUTH", "ANTHROPIC_CUSTOM_HEADERS"],
    },
];

fn spends_token(env: &BTreeMap<String, String>, route: &Route) -> bool {
    set_at(env, route.endpoint).is_some()
        && (route.endpoint == "ANTHROPIC_BASE_URL"
            || route.companions.iter().any(|name| SKIP_AUTH.contains(name) && truthy_at(env, name)))
}

fn anthropic_api(url: &str) -> bool {
    url == "https://api.anthropic.com"
        || reqwest::Url::parse(url).is_ok_and(|parsed| parsed.host_str() == Some("api.anthropic.com") && parsed.port().is_none())
}

pub(crate) fn on_gateway(env: &BTreeMap<String, String>) -> bool {
    let selected: Vec<&Route> = ROUTES.iter().filter(|route| route.selection.is_some_and(|selector| truthy_at(env, selector))).collect();
    if !selected.is_empty() {
        return selected.iter().all(|route| set_at(env, route.endpoint).is_some());
    }
    set_at(env, "ANTHROPIC_BASE_URL").is_some_and(|url| !anthropic_api(url))
}

pub(crate) fn settings_moved_route(env: &BTreeMap<String, String>, launch: &dyn Fn(&str) -> Option<String>) -> bool {
    if truthy_at(env, "CLAUDE_CODE_USE_GATEWAY") {
        return false;
    }
    let (mut switched, mut any_selected, mut lost_endpoint) = (false, false, false);
    for route in ROUTES {
        let Some(selector) = route.selection else { continue };
        let is = truthy_at(env, selector);
        let was = launch(selector).is_some_and(|value| truthy(&value));
        switched |= is != was;
        any_selected |= is;
        lost_endpoint |= is && set_at(env, route.endpoint).is_none() && launch(route.endpoint).is_some_and(|value| !value.is_empty());
    }
    switched || if any_selected { lost_endpoint } else { launch("ANTHROPIC_BASE_URL") != env.get("ANTHROPIC_BASE_URL").cloned() }
}

pub(crate) fn shell_oauth_unrouted(env: &BTreeMap<String, String>) -> bool {
    let credential = env.get("CLAUDE_BG_SESSION_CREDENTIAL").map_or("", String::as_str);
    crate::bg::pin_kind(credential) == "env-oauth" && !ROUTES.iter().any(|route| route.selection.is_some_and(|selector| truthy_at(env, selector)))
}

fn host_routed(env: &BTreeMap<String, String>) -> bool {
    set_at(env, "ANTHROPIC_UNIX_SOCKET").is_some()
        || truthy_at(env, "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST")
        || set_at(env, "CLAUDE_CODE_HOST_AUTH_ENV_VAR").is_some()
}

fn host_auth_var(env: &BTreeMap<String, String>) -> Option<&str> {
    let name = set_at(env, "CLAUDE_CODE_HOST_AUTH_ENV_VAR")?;
    (!HOST_ROUTING.contains(&name.as_str()) && !PROVIDER_SELECTORS.contains(&name.as_str())).then_some(name.as_str())
}

fn drop_cloud_identity(env: &mut BTreeMap<String, String>, kept: Option<&BTreeMap<String, String>>) {
    for &name in STATIC_CLOUD_KEYS {
        env.remove(name);
    }
    for &name in CLOUD_IDENTITY {
        if kept.and_then(|kept| set_at(kept, name)).is_none() {
            env.remove(name);
        }
    }
}

fn drop_shell_entrypoint(env: &mut BTreeMap<String, String>) {
    if env
        .get("CLAUDE_CODE_ENTRYPOINT")
        .is_some_and(|value| matches!(value.as_str(), "claude-vscode" | "claude-desktop" | "claude-desktop-3p"))
    {
        env.remove("CLAUDE_CODE_ENTRYPOINT");
    }
}

pub(crate) fn provider_env() -> Map<String, Value> {
    let mut carried = Map::new();
    for &name in PROVIDER_ALLOW {
        let Ok(value) = crate::runtime_env::var(name) else { continue };
        if FLAG_ONLY.contains(&name) {
            if truthy(&value) {
                carried.insert(name.into(), Value::from("1"));
            }
            continue;
        }
        if value.is_empty() && name != "CLAUDE_SECURESTORAGE_CONFIG_DIR" {
            continue;
        }
        carried.insert(name.into(), Value::from(value));
    }
    carried
}

fn route_env(shell: &BTreeMap<String, String>, carried: &Map<String, Value>) -> Map<String, Value> {
    let mut routes = Map::new();
    if host_routed(shell) {
        return routes;
    }
    for route in ROUTES {
        let selected = route
            .selection
            .is_none_or(|selector| carried.get(selector).and_then(Value::as_str).is_some_and(truthy));
        if set_at(shell, route.endpoint).is_none() || !selected {
            continue;
        }
        for name in std::iter::once(route.endpoint).chain(route.companions) {
            if let Some(value) = set_at(shell, name) {
                routes.insert(name.into(), Value::from(value.as_str()));
            }
        }
    }
    routes
}

pub(crate) const PROFILE_VARIABLES: [&str; 2] = ["ANTHROPIC_PROFILE", "ANTHROPIC_CONFIG_DIR"];

fn carry_code_mode(env: &mut Map<String, Value>, repl: bool) {
    // A worker reads its own user and flag settings. Only a shell opt-in
    // would otherwise be lost when handing off to an existing daemon.
    if repl && matches!(crate::code_mode::state::settled(), crate::code_mode::Settled::On { source: "shell" }) {
        env.insert(crate::code_mode::text::KEY.into(), Value::from("1"));
    }
}

pub fn dispatch_env(same_folder: bool, repl: bool) -> Map<String, Value> {
    let shell: BTreeMap<String, String> = crate::runtime_env::vars().collect();
    let mut env = provider_env();
    carry_code_mode(&mut env, repl);
    if env.get("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST").and_then(Value::as_str).is_some_and(truthy) {
        if let Some(file) = set_at(&shell, "CLAUDE_CODE_HOST_CREDS_FILE") {
            env.insert("CLAUDE_CODE_HOST_CREDS_FILE".into(), Value::from(file.as_str()));
        }
    }
    let elsewhere = !repl && !same_folder && PROFILE_VARIABLES.iter().any(|name| crate::config::launch_env(name) != crate::runtime_env::var(name).ok());
    let chosen = if elsewhere { crate::bg::DispatchPin { pin: "none".to_string(), profile: None } } else { crate::bg::dispatch_pin() };
    let profile = if chosen.profile.is_some() {
        chosen.profile
    } else if chosen.pin != "none" {
        None
    } else if elsewhere {
        crate::config::launch_env("ANTHROPIC_PROFILE")
    } else {
        crate::runtime_env::var("ANTHROPIC_PROFILE").ok()
    };
    env.insert("CLAUDE_BG_SESSION_CREDENTIAL".into(), Value::from(chosen.pin));
    if let Some(profile) = profile.map(|profile| profile.trim().to_string()).filter(|profile| !profile.is_empty()) {
        env.insert("ANTHROPIC_PROFILE".into(), Value::from(profile));
    }
    let routes = route_env(&shell, &env);
    if same_folder {
        env.extend(routes);
    } else if routes.contains_key("ANTHROPIC_BASE_URL") {
        crate::skills::debug_log_line("bg: this session's ANTHROPIC_BASE_URL is not passed to a session in another folder");
    }
    env
}

fn profile_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
}

const PINNED_OUT: [(&str, &[&str]); 3] = [
    ("env-key", &["ANTHROPIC_AUTH_TOKEN"]),
    ("env-federation", &["ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_API_KEY", "CLAUDE_CODE_OAUTH_TOKEN"]),
    ("env-login", &["ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_API_KEY", "ANTHROPIC_FEDERATION_RULE_ID", "CLAUDE_CODE_OAUTH_TOKEN"]),
];

pub(crate) struct PinService {
    pub steady_anchor: bool,
    pub key_approved: bool,
}

pub(crate) fn apply_credential_pin_with(env: &mut BTreeMap<String, String>, dispatch: &Map<String, Value>, service: &PinService) {
    let carried = accepted_dispatch_env(dispatch.get("env"));
    let Some(pin) = carried.get("CLAUDE_BG_SESSION_CREDENTIAL") else { return };
    let launch = dispatch.get("launch");
    let mode = launch.and_then(|launch| launch.get("mode")).and_then(Value::as_str);
    if mode == Some("exec") {
        return;
    }
    let pinned_out: &[&str] = if service.steady_anchor && ((pin.starts_with("env-") && pin.contains(':')) || pin == crate::bg::SAVED_LOGIN_PIN) {
        PINNED_OUT.iter().find(|(kind, _)| *kind == crate::bg::pin_kind(pin)).map_or(&[], |(_, vars)| *vars)
    } else {
        &[]
    };
    let saved_login = pin == crate::bg::SAVED_LOGIN_PIN && !pinned_out.is_empty();
    if carried.get("ANTHROPIC_PROFILE").is_none_or(String::is_empty) {
        env.remove("ANTHROPIC_PROFILE");
    }
    let profile = pin.starts_with("profile:");
    let woken = dispatch.get("wakes") == Some(&Value::Bool(true))
        || (dispatch.get("source").and_then(Value::as_str) == Some("fleet") && mode == Some("resume"))
        || dispatch.get("fromRoster") == Some(&Value::Bool(true));
    if carried.get("ANTHROPIC_CONFIG_DIR").is_none_or(String::is_empty) && (profile || saved_login || !woken) {
        env.remove("ANTHROPIC_CONFIG_DIR");
    }
    if profile {
        for name in ["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN", "CLAUDE_CODE_OAUTH_TOKEN"] {
            env.remove(name);
        }
    }
    if on_gateway(env) {
        return;
    }
    let bare = launch
        .and_then(|launch| launch.get(if mode == Some("resume") { "flagArgs" } else { "args" }))
        .and_then(Value::as_array)
        .is_some_and(|args| args.iter().filter_map(Value::as_str).take_while(|arg| *arg != "--").any(|arg| arg == "--bare"));
    for name in pinned_out {
        if *name != "ANTHROPIC_API_KEY" || service.key_approved || bare {
            env.remove(*name);
        }
    }
}

pub(crate) fn apply_credential_pin(env: &mut BTreeMap<String, String>, dispatch: &Map<String, Value>) {
    let service = PinService {
        steady_anchor: crate::config::growthbook_feature("tengu_steady_anchor") != Some(Value::Bool(false)),
        key_approved: crate::config::env_key_approved(),
    };
    apply_credential_pin_with(env, dispatch, &service);
}

const RESTRICTIONS: &[&str] = &[
    "CLAUDE_CODE_SAFE_MODE",
    "CLAUDE_CODE_SIMPLE",
    "CLAUDE_CODE_RESTRICTED",
    "CLAUDE_CODE_RESTRICT_PERSONAL_CONFIG",
];

pub fn restriction_env() -> Map<String, Value> {
    RESTRICTIONS
        .iter()
        .filter(|name| crate::runtime_env::var(name).is_ok_and(|value| truthy(&value)))
        .map(|name| ((*name).to_string(), Value::from("1")))
        .collect()
}

fn dispatchable(name: &str) -> bool {
    PROVIDER_ALLOW.contains(&name)
        || name == "CLAUDE_CODE_HOST_CREDS_FILE"
        || ROUTES.iter().any(|route| route.endpoint == name || route.companions.contains(&name))
}

fn dispatch_path_usable(path: &str) -> bool {
    let path = Path::new(path);
    if path.as_os_str().is_empty() || !path.is_absolute() {
        return false;
    }
    let resolved = crate::config::normalize_lexically(path);
    let temp_leaf = format!("claude-{}", crate::platform::getuid().unwrap_or(0));
    if !cfg!(windows) && resolved.components().any(|part| part.as_os_str() == temp_leaf.as_str()) {
        return false;
    }
    let config = crate::config::config_dir();
    let temp = crate::runtime_env::var("CLAUDE_CODE_TMPDIR").ok().filter(|dir| !dir.is_empty()).unwrap_or_else(|| "/tmp".into());
    let mut written = vec![config.join("jobs"), Path::new(&temp).join(&temp_leaf), config.join("projects"), config.join("plans"), config.join("agent-memory")];
    if let Some(remote) = crate::runtime_env::var_os("CLAUDE_CODE_REMOTE_MEMORY_DIR").filter(|dir| !dir.is_empty()).map(std::path::PathBuf::from) {
        written.extend([remote.join("projects"), remote.join("agent-memory")]);
    }
    !written.iter().any(|folder| resolved.starts_with(crate::config::normalize_lexically(&std::path::absolute(folder).unwrap_or_else(|_| folder.clone()))))
}

pub fn accepted_dispatch_env(dispatch: Option<&Value>) -> BTreeMap<String, String> {
    dispatch
        .and_then(Value::as_object)
        .map(|env| {
            env.iter()
                .filter_map(|(name, value)| value.as_str().map(|value| (name, value)))
                .filter(|(name, value)| match name.as_str() {
                    "CLAUDE_BG_SESSION_CREDENTIAL" => crate::bg::valid_pin(value),
                    "ANTHROPIC_PROFILE" => profile_name(value),
                    "ANTHROPIC_CONFIG_DIR" => dispatch_path_usable(value),
                    _ => dispatchable(name) || (RESTRICTIONS.contains(&name.as_str()) && truthy(value)),
                })
                .map(|(name, value)| (name.clone(), value.to_string()))
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn worker_dispatch_env(dispatch: &Map<String, Value>) -> BTreeMap<String, String> {
    let raw = dispatch.get("env");
    let mut env = accepted_dispatch_env(raw);
    let key = crate::code_mode::text::KEY;
    if dispatch.get("launch").and_then(|launch| launch.get("mode")).and_then(Value::as_str) == Some("resume")
        && raw.and_then(|vars| vars.get(key)).and_then(Value::as_str) == Some("1")
    {
        env.insert(key.into(), "1".into());
    }
    env
}

pub fn session_env(
    service: &BTreeMap<String, String>,
    dispatch: &BTreeMap<String, String>,
    session: &[(&str, String)],
) -> BTreeMap<String, String> {
    let mut env = service.clone();
    if cfg!(target_os = "macos") {
        env.remove("CLAUDE_CODE_OAUTH_TOKEN");
    }
    env.extend(dispatch.iter().map(|(name, value)| (name.clone(), value.clone())));
    for (name, value) in session {
        env.insert((*name).to_string(), value.clone());
    }
    let carried = |name: &str| set_at(dispatch, name).is_some();
    for &name in SESSION_ONLY {
        if !carried(name) {
            env.remove(name);
        }
    }
    for &name in LAUNCHER_ONLY.iter().chain(COMMAND_MARKS) {
        env.remove(name);
    }
    if !carried("CLAUDE_CODE_ENTRYPOINT") {
        drop_shell_entrypoint(&mut env);
    }
    for &name in PROVIDER_SCOPED {
        if !carried(name) {
            env.remove(name);
        }
    }
    env.retain(|name, _| !name.starts_with("VERTEX_REGION_CLAUDE_") || carried(name));
    let dispatch_host_managed = truthy_at(dispatch, "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST");
    if host_routed(service) || dispatch_host_managed {
        for &name in CREDENTIALS {
            env.remove(name);
        }
        if dispatch_host_managed || truthy_at(service, "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST") {
            drop_cloud_identity(&mut env, Some(dispatch));
        }
        if let Some(name) = host_auth_var(service) {
            env.remove(name);
        }
        let creds_file = match dispatch.get("CLAUDE_CODE_HOST_CREDS_FILE") {
            Some(file) => Some(file),
            None if dispatch_host_managed => service.get("CLAUDE_CODE_HOST_CREDS_FILE"),
            None => None,
        };
        if let Some(file) = creds_file.filter(|file| !file.is_empty()) {
            env.insert("CLAUDE_CODE_HOST_CREDS_FILE".into(), file.clone());
        }
        for route in ROUTES {
            env.remove(route.endpoint);
            for name in route.companions {
                env.remove(name);
            }
        }
    } else {
        keep_tokens_with_their_endpoint(&mut env, service);
    }
    env
}

fn keep_tokens_with_their_endpoint(env: &mut BTreeMap<String, String>, service: &BTreeMap<String, String>) {
    let mut kept = BTreeSet::new();
    let mut touched = BTreeSet::new();
    let mut differs = BTreeSet::new();
    let mut kept_token_route = false;
    let mut dropped_token_route = false;
    for route in ROUTES {
        let endpoint = env.get(route.endpoint);
        let selected = route.selection.is_none_or(|selector| truthy_at(env, selector));
        let unchanged = endpoint == service.get(route.endpoint)
            && (set_at(env, route.endpoint).is_none() || selected)
            && route
                .companions
                .iter()
                .all(|name| !SKIP_AUTH.contains(name) || truthy_at(env, name) == truthy_at(service, name));
        if unchanged {
            if set_at(env, route.endpoint).is_some() {
                kept.extend(route.companions);
                kept_token_route |= spends_token(service, route);
            }
            continue;
        }
        let routed = set_at(env, route.endpoint).is_some();
        for name in std::iter::once(route.endpoint).chain(route.companions) {
            touched.insert(name);
            if routed && env.get(name) != service.get(name) {
                differs.insert(name);
            }
        }
        if route.endpoint == "ANTHROPIC_BASE_URL" && set_at(service, "ANTHROPIC_BASE_URL").is_some() {
            env.remove("ANTHROPIC_AUTH_TOKEN");
        } else {
            dropped_token_route |= spends_token(service, route);
        }
    }
    for name in touched {
        if !kept.contains(name) || differs.contains(name) {
            env.remove(name);
        }
    }
    if dropped_token_route && !kept_token_route {
        env.remove("ANTHROPIC_AUTH_TOKEN");
    }
}

pub(crate) fn spare_env(service_env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut env = service_env.clone();
    for &name in SESSION_ONLY.iter().chain(LAUNCHER_ONLY).chain(COMMAND_MARKS) {
        env.remove(name);
    }
    drop_shell_entrypoint(&mut env);
    if host_routed(&env) {
        if let Some(name) = host_auth_var(&env).map(str::to_string) {
            env.remove(&name);
        }
        for &name in CREDENTIALS {
            env.remove(name);
        }
        if truthy_at(&env, "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST") {
            drop_cloud_identity(&mut env, None);
        }
    } else if ROUTES.iter().any(|route| spends_token(&env, route)) {
        env.remove("ANTHROPIC_AUTH_TOKEN");
    }
    for &name in PROVIDER_SCOPED {
        env.remove(name);
    }
    env.retain(|name, _| !name.starts_with("VERTEX_REGION_CLAUDE_"));
    if cfg!(target_os = "macos") {
        env.remove("CLAUDE_CODE_OAUTH_TOKEN");
    }
    for (name, value) in [
        ("CLAUDE_CODE_SESSION_KIND", "bg"),
        ("CLAUDE_BG_BACKEND", "daemon"),
        ("FORCE_COLOR", "3"),
        ("COLORTERM", "truecolor"),
        ("BROWSER", "true"),
    ] {
        env.insert(name.into(), value.into());
    }
    env
}

const HOST_CLAIM_STRIPPED: &[&str] = &[
    "ALL_PROXY",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_AWS_API_KEY",
    "ANTHROPIC_AWS_BASE_URL",
    "ANTHROPIC_AWS_WORKSPACE_ID",
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_BEDROCK_BASE_URL",
    "ANTHROPIC_BEDROCK_MANTLE_BASE_URL",
    "ANTHROPIC_BEDROCK_REGION_PREFIX",
    "ANTHROPIC_BEDROCK_SERVICE_TIER",
    "ANTHROPIC_CUSTOM_HEADERS",
    "ANTHROPIC_CUSTOM_MODEL_OPTION",
    "ANTHROPIC_CUSTOM_MODEL_OPTION_DESCRIPTION",
    "ANTHROPIC_CUSTOM_MODEL_OPTION_NAME",
    "ANTHROPIC_CUSTOM_MODEL_OPTION_SUPPORTED_CAPABILITIES",
    "ANTHROPIC_DEFAULT_FABLE_MODEL",
    "ANTHROPIC_DEFAULT_FABLE_MODEL_DESCRIPTION",
    "ANTHROPIC_DEFAULT_FABLE_MODEL_NAME",
    "ANTHROPIC_DEFAULT_FABLE_MODEL_SUPPORTED_CAPABILITIES",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL_DESCRIPTION",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL_SUPPORTED_CAPABILITIES",
    "ANTHROPIC_DEFAULT_MODEL",
    "ANTHROPIC_DEFAULT_OPUS_MODEL",
    "ANTHROPIC_DEFAULT_OPUS_MODEL_DESCRIPTION",
    "ANTHROPIC_DEFAULT_OPUS_MODEL_NAME",
    "ANTHROPIC_DEFAULT_OPUS_MODEL_SUPPORTED_CAPABILITIES",
    "ANTHROPIC_DEFAULT_SONNET_MODEL",
    "ANTHROPIC_DEFAULT_SONNET_MODEL_DESCRIPTION",
    "ANTHROPIC_DEFAULT_SONNET_MODEL_NAME",
    "ANTHROPIC_DEFAULT_SONNET_MODEL_SUPPORTED_CAPABILITIES",
    "ANTHROPIC_FOUNDRY_API_KEY",
    "ANTHROPIC_FOUNDRY_AUTH_TOKEN",
    "ANTHROPIC_FOUNDRY_BASE_URL",
    "ANTHROPIC_FOUNDRY_RESOURCE",
    "ANTHROPIC_GOOGLE_CLOUD_BASE_URL",
    "ANTHROPIC_GOOGLE_CLOUD_LOCATION",
    "ANTHROPIC_GOOGLE_CLOUD_PROJECT",
    "ANTHROPIC_GOOGLE_CLOUD_WORKSPACE_ID",
    "ANTHROPIC_MODEL",
    "ANTHROPIC_SMALL_FAST_MODEL",
    "ANTHROPIC_SMALL_FAST_MODEL_AWS_REGION",
    "ANTHROPIC_VERTEX_BASE_URL",
    "ANTHROPIC_VERTEX_PROJECT_ID",
    "AWS_ACCESS_KEY_ID",
    "AWS_BEARER_TOKEN_BEDROCK",
    "AWS_CONFIG_FILE",
    "AWS_CONTAINER_AUTHORIZATION_TOKEN",
    "AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE",
    "AWS_CONTAINER_CREDENTIALS_FULL_URI",
    "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
    "AWS_DEFAULT_REGION",
    "AWS_EC2_METADATA_SERVICE_ENDPOINT",
    "AWS_EC2_METADATA_SERVICE_ENDPOINT_MODE",
    "AWS_PROFILE",
    "AWS_REGION",
    "AWS_ROLE_ARN",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AWS_SHARED_CREDENTIALS_FILE",
    "AWS_WEB_IDENTITY_TOKEN_FILE",
    "BUN_TLS_REFUSE_DISTRUSTED_KEYS",
    "CLAUDE_CODE_3P_PROBE_WROTE_HAIKU_DEFAULT",
    "CLAUDE_CODE_3P_PROBE_WROTE_OPUS_DEFAULT",
    "CLAUDE_CODE_3P_PROBE_WROTE_SONNET_DEFAULT",
    "CLAUDE_CODE_3P_SEEDED_OPUS_DEFAULT",
    "CLAUDE_CODE_3P_SEEDED_SONNET_DEFAULT",
    "CLAUDE_CODE_ARTIFACTS_API_BASE_URL",
    "CLAUDE_CODE_ARTIFACTS_API_TOKEN",
    "CLAUDE_CODE_ARTIFACT_ASSET_BASE_URL",
    "CLAUDE_CODE_ARTIFACT_LIVE_BASE_URL",
    "CLAUDE_CODE_ARTIFACT_SYNC_BASE_URL",
    "CLAUDE_CODE_ARTIFACT_VIEWER_BASE_URL",
    "CLAUDE_CODE_AUTO_MODE_MODEL",
    "CLAUDE_CODE_BG_CLASSIFIER_MODEL",
    "CLAUDE_CODE_CERT_STORE",
    "CLAUDE_CODE_CLIENT_CERT",
    "CLAUDE_CODE_CLIENT_KEY",
    "CLAUDE_CODE_CLIENT_KEY_PASSPHRASE",
    "CLAUDE_CODE_HOST_AUTH_ENV_VAR",
    "CLAUDE_CODE_HOST_AUTH_REFRESH_TIMEOUT_MS",
    "CLAUDE_CODE_HOST_CREDS_FILE",
    "CLAUDE_CODE_HTTPS_PROXY",
    "CLAUDE_CODE_HTTP_PROXY",
    "CLAUDE_CODE_MEMORY_API_BASE_URL",
    "CLAUDE_CODE_MEMORY_API_TOKEN",
    "CLAUDE_CODE_OAUTH_SCOPES",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST",
    "CLAUDE_CODE_SDK_HAS_HOST_AUTH_REFRESH",
    "CLAUDE_CODE_SKIP_ANTHROPIC_AWS_AUTH",
    "CLAUDE_CODE_SKIP_ANTHROPIC_GOOGLE_CLOUD_AUTH",
    "CLAUDE_CODE_SKIP_BEDROCK_AUTH",
    "CLAUDE_CODE_SKIP_FOUNDRY_AUTH",
    "CLAUDE_CODE_SKIP_MANTLE_AUTH",
    "CLAUDE_CODE_SKIP_VERTEX_AUTH",
    "CLAUDE_CODE_SUBAGENT_MODEL",
    "CLAUDE_CODE_SUBAGENT_MODEL_FORCE",
    "CLAUDE_CODE_USE_ANTHROPIC_AWS",
    "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_GATEWAY",
    "CLAUDE_CODE_USE_MANTLE",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_WORKFLOW_SUBAGENT_MODEL",
    "CLOUD_ML_REGION",
    "DISABLE_GROWTHBOOK",
    "GCE_METADATA_HOST",
    "GCE_METADATA_IP",
    "GCE_METADATA_ROOT",
    "GCLOUD_PROJECT",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GOOGLE_CLOUD_PROJECT",
    "GOOGLE_CLOUD_QUOTA_PROJECT",
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "METADATA_SERVER_DETECTION",
    "NODE_EXTRA_CA_CERTS",
    "NODE_TLS_REJECT_UNAUTHORIZED",
    "NO_PROXY",
    "NPM_CONFIG_HTTPS_PROXY",
    "NPM_CONFIG_HTTP_PROXY",
    "NPM_CONFIG_PROXY",
    "_CLAUDE_CODE_ASSUME_FIRST_PARTY_BASE_URL",
];

const CLAIM_DROPPED: &[&str] =
    &["ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_API_KEY", "CLAUDE_CODE_OAUTH_TOKEN", "CLAUDE_CODE_CONFIG_WATCH_EVENTS"];

fn claimable(name: &str, value: &str) -> bool {
    !name.is_empty()
        && !name.chars().any(|c| c == '=' || ('\u{0}'..='\u{1f}').contains(&c) || ('\u{7f}'..='\u{9f}').contains(&c))
        && !value.contains('\0')
}

pub(crate) fn claim_env(
    current: &BTreeMap<String, String>,
    claimed: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut env = current.clone();
    if truthy_at(claimed, "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST") {
        env.retain(|name, _| {
            let upper = name.to_ascii_uppercase();
            !(HOST_CLAIM_STRIPPED.contains(&upper.as_str())
                || upper.starts_with("VERTEX_REGION_CLAUDE_")
                || upper.starts_with("AWS_ENDPOINT_URL"))
        });
    }
    for &name in CLAIM_DROPPED {
        env.remove(name);
    }
    env.extend(
        claimed
            .iter()
            .filter(|(name, value)| claimable(name, value))
            .map(|(name, value)| (name.clone(), value.clone())),
    );
    // Whatever either side holds, the session is no command's.
    for &name in COMMAND_MARKS {
        env.remove(name);
    }
    env
}

pub(crate) fn session_label(raw: &str) -> String {
    static INVISIBLE: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"[\p{Cc}\p{Cf}\x{2028}\x{2029}]+").expect("valid pattern"));
    let trimmed = raw.trim_matches(crate::agent_import::is_js_space);
    let spaced = INVISIBLE.replace_all(trimmed, " ");
    let capped: String = spaced.chars().take(200).collect();
    capped.trim_matches(crate::agent_import::is_js_space).to_string()
}

pub(crate) const PROCESS_WRAPPER: &str = "CLAUDE_CODE_PROCESS_WRAPPER";

#[derive(Clone, Default)]
struct Wrapper {
    argv: Vec<String>,
    error: Option<String>,
    platform_ignored: bool,
    record: String,
}

static WRAPPER: Mutex<Option<(String, Wrapper)>> = Mutex::new(None);

fn wrapper() -> Wrapper {
    let raw = crate::runtime_env::var_os(PROCESS_WRAPPER).map(|raw| raw.to_string_lossy().into_owned()).unwrap_or_default();
    if raw.is_empty() {
        return Wrapper::default();
    }
    let mut memo = WRAPPER.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let previous_error = match memo.as_ref() {
        Some((memo_raw, state)) if *memo_raw == raw => match &state.error {
            None => return state.clone(),
            Some(error) => Some(error.clone()),
        },
        _ => None,
    };
    let state = parse_wrapper(&raw);
    if let Some(error) = state.error.as_ref().filter(|error| Some(*error) != previous_error.as_ref()) {
        crate::skills::debug_log_line(&format!(
            "{PROCESS_WRAPPER} is set but can't be used \u{2014} self-spawns that require it will refuse to start rather than run unwrapped: {error}"
        ));
    } else if state.platform_ignored {
        crate::skills::debug_log_at("WARN", &format!(
            "{PROCESS_WRAPPER} is set but ignored on Windows \u{2014} the launcher must exec into Claude Code, which Windows can't do; sessions run unwrapped"
        ));
    }
    *memo = Some((raw, state.clone()));
    state
}

fn parse_wrapper(raw: &str) -> Wrapper {
    if crate::platform::platform() == crate::platform::Platform::Windows {
        return Wrapper { platform_ignored: true, ..Wrapper::default() };
    }
    let refuse = |reason: String| Wrapper { error: Some(format!("{PROCESS_WRAPPER}: {reason}")), ..Wrapper::default() };
    let argv = match wrapper_argv(raw) {
        Ok(argv) => argv,
        Err(reason) => return refuse(reason.to_string()),
    };
    let Some(launcher) = argv.first() else {
        return refuse(
            "the value is set but contains no launcher \u{2014} unset the variable to run without one, or set it to the absolute path of your launcher".into(),
        );
    };
    let own_exe = std::env::current_exe().ok().map(|exe| exe.to_string_lossy().into_owned());
    let installed = crate::platform::home_dir().unwrap_or_default().join(".local").join("bin").join(crate::updater::LAUNCHER);
    if own_exe.as_deref() == Some(launcher.as_str()) || Path::new(launcher) == installed {
        return refuse(format!(
            "launcher `{launcher}` is Claude Code's own launch path \u{2014} point {PROCESS_WRAPPER} at your launcher, not at claude"
        ));
    }
    if !Path::new(launcher).is_absolute() {
        return refuse("the launcher must be an absolute path, not a bare name resolved via PATH".into());
    }
    match std::fs::metadata(launcher) {
        Ok(meta) => {
            if !meta.is_file() || crate::platform::mode(&meta) & 0o111 == 0 {
                return refuse(format!("launcher `{launcher}` is not an executable regular file"));
            }
        }
        Err(_) => return refuse(format!("launcher `{launcher}` does not exist or is not readable")),
    }
    let record = argv
        .iter()
        .map(|arg| {
            if arg.chars().any(|c| c == '"' || crate::agent_import::is_js_space(c)) {
                Value::from(arg.as_str()).to_string()
            } else {
                arg.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    Wrapper { argv, error: None, platform_ignored: false, record }
}

fn wrapper_argv(raw: &str) -> Result<Vec<String>, &'static str> {
    let value = raw.trim_matches(crate::agent_import::is_js_space);
    if value.is_empty() {
        return Ok(Vec::new());
    }
    if value.starts_with('[') {
        let parsed: Value = serde_json::from_str(value).map_err(|_| "value starts with `[` but is not valid JSON")?;
        let argv = parsed
            .as_array()
            .and_then(|items| items.iter().map(|item| item.as_str().map(str::to_string)).collect::<Option<Vec<_>>>())
            .ok_or("JSON form must be an array of strings")?;
        if argv.iter().any(String::is_empty) {
            if argv.iter().all(String::is_empty) {
                return Ok(Vec::new());
            }
            return Err(
                "the JSON array contains an empty element \u{2014} remove it, or fill in the value it was a placeholder for",
            );
        }
        return Ok(argv);
    }
    let mut argv = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut quoted = false;
    let mut chars = value.chars().peekable();
    while let Some(c) = chars.next() {
        if quoted {
            match c {
                '\\' if matches!(chars.peek(), Some('"' | '\\')) => word.extend(chars.next()),
                '"' => quoted = false,
                _ => word.push(c),
            }
            continue;
        }
        if c == '"' {
            quoted = true;
            in_word = true;
        } else if crate::agent_import::is_js_space(c) {
            if in_word {
                argv.push(std::mem::take(&mut word));
                in_word = false;
            }
        } else if ";|&$()`<>".contains(c) {
            return Err(
                "the value contains an unquoted shell metacharacter (one of ; | & $ ( ) ` < >) \u{2014} it is an argv list, not a shell command",
            );
        } else {
            word.push(c);
            in_word = true;
        }
    }
    if quoted {
        return Err("unterminated double quote");
    }
    if in_word {
        argv.push(word);
    }
    if argv.iter().any(String::is_empty) {
        if argv.iter().all(String::is_empty) {
            return Ok(Vec::new());
        }
        return Err("the value contains an empty `\"\"` token \u{2014} remove it, or fill in the value it was a placeholder for");
    }
    Ok(argv)
}

pub(crate) fn process_wrapper() -> Result<Vec<String>, String> {
    let state = wrapper();
    match state.error {
        Some(error) => Err(error),
        None => Ok(state.argv),
    }
}

pub(crate) fn process_wrapper_record() -> String {
    wrapper().record
}

pub(crate) fn launch_command(exe: &Path) -> Vec<String> {
    let exe = exe.to_string_lossy().into_owned();
    let mut argv = wrapper().argv;
    if argv.is_empty() || argv[0] == exe {
        return vec![exe];
    }
    argv.push(exe);
    argv
}

pub(crate) fn launcher_runnable() -> bool {
    let state = wrapper();
    if state.error.is_some() {
        return false;
    }
    match state.argv.first() {
        Some(launcher) if launcher.starts_with('/') => {
            std::fs::metadata(launcher).is_ok_and(|meta| meta.is_file())
                && crate::platform::access_x(Path::new(launcher))
        }
        _ => true,
    }
}

pub(crate) fn launcher_gone() -> String {
    let launcher = wrapper().argv.into_iter().next().unwrap_or_default();
    format!(
        "{PROCESS_WRAPPER}: launcher `{launcher}` was deleted or is not executable \u{2014} restore it (or fix the setting); background sessions are not started unwrapped"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_background_process_carries_a_command_mark() {
        let marked: BTreeMap<String, String> = [("CLAUDE_CODE_SHELL_RUN".to_string(), "run-1".to_string())].into();
        assert!(!session_env(&marked, &BTreeMap::new(), &[]).contains_key("CLAUDE_CODE_SHELL_RUN"));
        assert!(!spare_env(&marked).contains_key("CLAUDE_CODE_SHELL_RUN"));
        assert!(!claim_env(&marked, &marked).contains_key("CLAUDE_CODE_SHELL_RUN"));
    }

    #[test]
    fn shell_scoped_settings_stay_behind() {
        let service: BTreeMap<String, String> = [
            ("ANTHROPIC_BASE_URL", "http://127.0.0.1:9"),
            ("ANTHROPIC_AUTH_TOKEN", "t"),
            ("ANTHROPIC_API_KEY", "k"),
            ("ANTHROPIC_MODEL", "m"),
            ("CLAUDE_CODE_SAFE_MODE", "1"),
            ("PATH", "/bin"),
        ]
        .into_iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect();
        let dispatch: BTreeMap<String, String> =
            [("ANTHROPIC_MODEL".to_string(), "carried".to_string())].into_iter().collect();
        let env = session_env(&service, &dispatch, &[("CLAUDE_CODE_SESSION_KIND", "bg".into())]);
        assert_eq!(env.get("ANTHROPIC_MODEL").map(String::as_str), Some("carried"));
        assert!(!env.contains_key("ANTHROPIC_BASE_URL"));
        assert!(!env.contains_key("ANTHROPIC_AUTH_TOKEN"));
        assert!(!env.contains_key("CLAUDE_CODE_SAFE_MODE"));
        assert_eq!(env.get("ANTHROPIC_API_KEY").map(String::as_str), Some("k"));
        assert_eq!(env.get("CLAUDE_CODE_SESSION_KIND").map(String::as_str), Some("bg"));
    }

    #[test]
    fn delegated_session_settings_do_not_leak_from_service_or_spare() {
        let service = map(&[
            ("CLAUDE_CODE_USER_DELEGATED_SESSION", "1"),
            ("CLAUDE_CODE_USER_DELEGATED_SESSION_DIRECT_API", "1"),
            ("CLAUDE_CODE_USER_DELEGATED_SESSION_ALLOWED_CHECK_MODELS", "sonnet"),
            ("CLAUDE_CODE_USER_DELEGATED_SESSION_ANY_CHECK_MODEL", "1"),
            ("CLAUDE_CODE_USER_DELEGATED_SESSION_SERVER_CHECK_PROVIDERS", "bedrock"),
            ("CLAUDE_CODE_USER_DELEGATED_SESSION_ROUTINE_SERVER_CHECK_PROVIDERS", "vertex"),
        ]);
        let session = session_env(&service, &BTreeMap::new(), &[]);
        let spare = spare_env(&service);
        for name in service.keys() {
            assert!(!session.contains_key(name), "{name} leaked into session");
            assert!(!spare.contains_key(name), "{name} leaked into spare");
        }
    }

    #[test]
    fn resume_transcript_hint_does_not_leak_into_another_worker() {
        let key = "CLAUDE_CODE_RESUME_TRANSCRIPT_PATH";
        let service = map(&[(key, "/previous/session.jsonl")]);
        assert!(!spare_env(&service).contains_key(key));
        assert!(!session_env(&service, &service, &[]).contains_key(key));
        let worker = map(&[(key, "/current/session.jsonl")]);
        assert_eq!(claim_env(&spare_env(&service), &worker).get(key), worker.get(key));
    }

    #[test]
    fn code_mode_shell_opt_in_follows_a_handoff_but_not_a_new_job() {
        use crate::code_mode::{state, text::KEY, Settled};
        let _only = state::TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        state::reset();
        state::settle(Settled::On { source: "shell" });
        let mut vars = Map::new();
        carry_code_mode(&mut vars, false);
        assert!(!vars.contains_key(KEY));
        carry_code_mode(&mut vars, true);
        state::reset();
        let service = map(&[(KEY, "1")]);
        assert!(!spare_env(&service).contains_key(KEY));
        for mode in ["resume", "prompt"] {
            let request = serde_json::json!({"launch": {"mode": mode}, "env": vars});
            let dispatch = worker_dispatch_env(request.as_object().unwrap());
            let worker = session_env(&service, &dispatch, &[]);
            assert_eq!(worker.get(KEY).map(String::as_str), (mode == "resume").then_some("1"));
        }
    }

    #[test]
    fn dispatch_cannot_smuggle_arbitrary_names() {
        let env = serde_json::json!({"ANTHROPIC_MODEL": "m", "LD_PRELOAD": "x", "PATH": "/evil"});
        let accepted = accepted_dispatch_env(Some(&env));
        assert_eq!(accepted.len(), 1);
    }

    #[test]
    fn a_dispatch_carries_only_a_well_formed_sign_in_pin_and_profile() {
        let digest = format!("env-key:{}:{}", "0".repeat(16), "a".repeat(32));
        for (pin, kept) in [
            ("none", true),
            ("env-login", true),
            ("env-oauth", true),
            (digest.as_str(), true),
            ("profile:work:0123456789abcdef", true),
            ("env-key:short:abc", false),
            ("env-", false),
            ("ENV-KEY", false),
            ("profile:work", false),
        ] {
            let env = serde_json::json!({"CLAUDE_BG_SESSION_CREDENTIAL": pin});
            assert_eq!(accepted_dispatch_env(Some(&env)).contains_key("CLAUDE_BG_SESSION_CREDENTIAL"), kept, "{pin}");
        }
        for (profile, kept) in [("work", true), ("a.b-c_d", true), ("..", false), ("a/b", false), ("", false)] {
            let env = serde_json::json!({"ANTHROPIC_PROFILE": profile});
            assert_eq!(accepted_dispatch_env(Some(&env)).contains_key("ANTHROPIC_PROFILE"), kept, "{profile:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_dispatch_hands_on_a_profiles_folder_only_outside_what_background_sessions_write() {
        let accepted = |dir: &str| accepted_dispatch_env(Some(&serde_json::json!({"ANTHROPIC_CONFIG_DIR": dir}))).contains_key("ANTHROPIC_CONFIG_DIR");
        assert!(accepted("/home/u/.config/anthropic"));
        assert!(!accepted("relative/anthropic"));
        assert!(!accepted(""));
        assert!(!accepted(&crate::config::config_dir().join("jobs").join("abc").display().to_string()));
        assert!(!accepted(&format!("/var/folders/claude-{}/profiles", crate::platform::getuid().unwrap_or(0))));
    }

    #[test]
    fn a_pinned_session_drops_the_service_credentials_its_pin_rules_out() {
        let service = map(&[
            ("ANTHROPIC_AUTH_TOKEN", "service-token"),
            ("ANTHROPIC_API_KEY", "service-key"),
            ("CLAUDE_CODE_OAUTH_TOKEN", "service-oauth"),
            ("ANTHROPIC_FEDERATION_RULE_ID", "rule"),
            ("ANTHROPIC_PROFILE", "service-profile"),
            ("ANTHROPIC_CONFIG_DIR", "/profiles"),
        ]);
        let on = PinService { steady_anchor: true, key_approved: false };
        let apply = |dispatch: Value, service_pin: &PinService| {
            let mut env = service.clone();
            apply_credential_pin_with(&mut env, dispatch.as_object().unwrap(), service_pin);
            env
        };
        let names = |env: &BTreeMap<String, String>| env.keys().cloned().collect::<Vec<_>>();
        let login = apply(serde_json::json!({"env": {"CLAUDE_BG_SESSION_CREDENTIAL": "env-login"}, "launch": {"mode": "prompt", "args": []}}), &on);
        assert_eq!(names(&login), ["ANTHROPIC_API_KEY"]);
        let bare = apply(serde_json::json!({"env": {"CLAUDE_BG_SESSION_CREDENTIAL": "env-login"}, "launch": {"mode": "prompt", "args": ["--bare", "--", "hi"]}}), &on);
        assert!(names(&bare).is_empty());
        let resumed = apply(serde_json::json!({"env": {"CLAUDE_BG_SESSION_CREDENTIAL": "env-login"}, "launch": {"mode": "resume", "args": ["--bare"], "flagArgs": []}}), &PinService { steady_anchor: true, key_approved: true });
        assert!(names(&resumed).is_empty());
        let digest = format!("env-key:{}:{}", "0".repeat(16), "a".repeat(32));
        let key = apply(serde_json::json!({"env": {"CLAUDE_BG_SESSION_CREDENTIAL": digest}, "launch": {"mode": "prompt", "args": []}}), &on);
        assert_eq!(names(&key), ["ANTHROPIC_API_KEY", "ANTHROPIC_FEDERATION_RULE_ID", "CLAUDE_CODE_OAUTH_TOKEN"]);
        let kind = apply(serde_json::json!({"env": {"CLAUDE_BG_SESSION_CREDENTIAL": "env-key", "ANTHROPIC_PROFILE": "mine"}, "launch": {"mode": "prompt", "args": []}}), &on);
        assert_eq!(names(&kind), ["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_FEDERATION_RULE_ID", "ANTHROPIC_PROFILE", "CLAUDE_CODE_OAUTH_TOKEN"]);
        let woken = apply(serde_json::json!({"env": {"CLAUDE_BG_SESSION_CREDENTIAL": "none"}, "wakes": true, "launch": {"mode": "prompt", "args": []}}), &on);
        assert!(woken.contains_key("ANTHROPIC_CONFIG_DIR") && !woken.contains_key("ANTHROPIC_PROFILE"));
        let off = apply(serde_json::json!({"env": {"CLAUDE_BG_SESSION_CREDENTIAL": "env-login"}, "launch": {"mode": "prompt", "args": ["--bare"]}}), &PinService { steady_anchor: false, key_approved: true });
        assert!(off.contains_key("ANTHROPIC_AUTH_TOKEN") && off.contains_key("ANTHROPIC_API_KEY"));
        let mut gateway = service.clone();
        gateway.insert("ANTHROPIC_BASE_URL".into(), "https://gateway.example".into());
        apply_credential_pin_with(&mut gateway, serde_json::json!({"env": {"CLAUDE_BG_SESSION_CREDENTIAL": "env-login"}, "launch": {"mode": "prompt", "args": []}}).as_object().unwrap(), &on);
        assert!(gateway.contains_key("ANTHROPIC_AUTH_TOKEN"));
        let exec = apply(serde_json::json!({"env": {"CLAUDE_BG_SESSION_CREDENTIAL": "env-login"}, "launch": {"mode": "exec", "cmd": "/bin/true", "args": []}}), &on);
        assert_eq!(exec, service);
        assert_eq!(apply(serde_json::json!({"env": {}, "launch": {"mode": "prompt", "args": []}}), &on), service);
    }

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
    }

    #[test]
    fn shell_base_url_reaches_the_session() {
        let shell = map(&[("ANTHROPIC_BASE_URL", "http://127.0.0.1:4242"), ("ANTHROPIC_API_KEY", "probe-key")]);
        let routes = route_env(&shell, &Map::new());
        assert_eq!(routes.get("ANTHROPIC_BASE_URL").and_then(Value::as_str), Some("http://127.0.0.1:4242"));
        let dispatch = accepted_dispatch_env(Some(&Value::Object(routes)));
        let env = session_env(&shell, &dispatch, &[]);
        assert_eq!(env.get("ANTHROPIC_BASE_URL").map(String::as_str), Some("http://127.0.0.1:4242"));
        assert_eq!(env.get("ANTHROPIC_API_KEY").map(String::as_str), Some("probe-key"));
        let bedrock = map(&[("ANTHROPIC_BEDROCK_BASE_URL", "http://gw")]);
        assert!(route_env(&bedrock, &Map::new()).is_empty());
        let selected: Map<String, Value> = [("CLAUDE_CODE_USE_BEDROCK".to_string(), Value::from("1"))].into_iter().collect();
        assert!(route_env(&bedrock, &selected).contains_key("ANTHROPIC_BEDROCK_BASE_URL"));
        let hosted = map(&[("ANTHROPIC_BASE_URL", "http://a"), ("ANTHROPIC_UNIX_SOCKET", "/s")]);
        assert!(route_env(&hosted, &Map::new()).is_empty());
    }

    #[test]
    fn host_managed_service_keeps_its_credentials_behind() {
        let service = map(&[
            ("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST", "1"),
            ("CLAUDE_CODE_HOST_AUTH_ENV_VAR", "HOST_SECRET"),
            ("HOST_SECRET", "s"),
            ("ANTHROPIC_API_KEY", "k"),
            ("AWS_ACCESS_KEY_ID", "a"),
            ("AWS_PROFILE", "p"),
            ("CLAUDE_CODE_HOST_CREDS_FILE", "/creds"),
            ("PATH", "/bin"),
        ]);
        let env = session_env(&service, &BTreeMap::new(), &[]);
        for gone in ["ANTHROPIC_API_KEY", "HOST_SECRET", "AWS_ACCESS_KEY_ID", "AWS_PROFILE", "CLAUDE_CODE_HOST_CREDS_FILE"] {
            assert!(!env.contains_key(gone), "{gone} leaked");
        }
        assert_eq!(env.get("PATH").map(String::as_str), Some("/bin"));
    }

    #[test]
    fn host_managed_dispatch_keeps_its_own_identity() {
        let service = map(&[
            ("ANTHROPIC_API_KEY", "k"),
            ("AWS_PROFILE", "service"),
            ("AWS_SECRET_ACCESS_KEY", "x"),
            ("CLAUDE_CODE_HOST_CREDS_FILE", "/service-creds"),
        ]);
        let dispatch = map(&[
            ("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST", "true"),
            ("AWS_PROFILE", "dispatch"),
            ("ANTHROPIC_BASE_URL", "http://127.0.0.1:1"),
        ]);
        let env = session_env(&service, &dispatch, &[]);
        assert!(!env.contains_key("ANTHROPIC_API_KEY"));
        assert!(!env.contains_key("AWS_SECRET_ACCESS_KEY"));
        assert!(!env.contains_key("ANTHROPIC_BASE_URL"), "host-managed endpoints come from the host");
        assert_eq!(env.get("AWS_PROFILE").map(String::as_str), Some("dispatch"));
        assert_eq!(env.get("CLAUDE_CODE_HOST_CREDS_FILE").map(String::as_str), Some("/service-creds"));
    }

    #[test]
    fn without_host_management_a_token_follows_its_endpoint() {
        let service = map(&[("ANTHROPIC_BASE_URL", "http://a"), ("ANTHROPIC_AUTH_TOKEN", "t"), ("AWS_PROFILE", "p")]);
        let same = session_env(&service, &map(&[("ANTHROPIC_BASE_URL", "http://a")]), &[]);
        assert_eq!(same.get("ANTHROPIC_AUTH_TOKEN").map(String::as_str), Some("t"));
        assert_eq!(same.get("ANTHROPIC_BASE_URL").map(String::as_str), Some("http://a"));
        assert_eq!(same.get("AWS_PROFILE").map(String::as_str), Some("p"));
        let other = session_env(&service, &map(&[("ANTHROPIC_BASE_URL", "http://b")]), &[]);
        assert!(!other.contains_key("ANTHROPIC_AUTH_TOKEN"));
        assert_eq!(other.get("ANTHROPIC_BASE_URL").map(String::as_str), None);
        let bedrock = map(&[
            ("ANTHROPIC_BEDROCK_BASE_URL", "http://gw"),
            ("CLAUDE_CODE_SKIP_BEDROCK_AUTH", "1"),
            ("ANTHROPIC_AUTH_TOKEN", "t"),
        ]);
        assert!(!session_env(&bedrock, &BTreeMap::new(), &[]).contains_key("ANTHROPIC_AUTH_TOKEN"));
    }

    #[test]
    fn spare_env_strips_what_the_claim_decides() {
        let plain = spare_env(&map(&[
            ("ANTHROPIC_BASE_URL", "http://a"),
            ("ANTHROPIC_AUTH_TOKEN", "t"),
            ("ANTHROPIC_API_KEY", "k"),
            ("CLAUDE_CODE_SAFE_MODE", "1"),
            ("CLAUDE_CODE_ENTRYPOINT", "claude-vscode"),
            ("VERTEX_REGION_CLAUDE_X", "r"),
        ]));
        for gone in ["ANTHROPIC_BASE_URL", "ANTHROPIC_AUTH_TOKEN", "CLAUDE_CODE_SAFE_MODE", "CLAUDE_CODE_ENTRYPOINT", "VERTEX_REGION_CLAUDE_X"] {
            assert!(!plain.contains_key(gone), "{gone} leaked");
        }
        assert_eq!(plain.get("ANTHROPIC_API_KEY").map(String::as_str), Some("k"));
        assert_eq!(plain.get("CLAUDE_BG_BACKEND").map(String::as_str), Some("daemon"));
        let managed = spare_env(&map(&[
            ("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST", "1"),
            ("ANTHROPIC_API_KEY", "k"),
            ("GOOGLE_APPLICATION_CREDENTIALS", "/g"),
        ]));
        assert!(!managed.contains_key("ANTHROPIC_API_KEY"));
        assert!(!managed.contains_key("GOOGLE_APPLICATION_CREDENTIALS"));
    }

    #[test]
    fn claim_env_lays_the_claim_over_a_stripped_spare() {
        let current = map(&[
            ("HTTPS_PROXY", "http://proxy"),
            ("SSL_CERT_FILE", "/ca"),
            ("aws_endpoint_url_s3", "http://s3"),
            ("ANTHROPIC_API_KEY", "k"),
            ("PATH", "/bin"),
        ]);
        let claimed = map(&[("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST", "1"), ("BAD=NAME", "x"), ("NUL", "a\0b")]);
        let env = claim_env(&current, &claimed);
        assert!(!env.contains_key("HTTPS_PROXY"));
        assert!(!env.contains_key("aws_endpoint_url_s3"));
        assert!(!env.contains_key("ANTHROPIC_API_KEY"));
        assert_eq!(env.get("SSL_CERT_FILE").map(String::as_str), Some("/ca"));
        assert!(!env.contains_key("BAD=NAME") && !env.contains_key("NUL"));
        assert_eq!(env.get("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST").map(String::as_str), Some("1"));
        let unmanaged = claim_env(&current, &BTreeMap::new());
        assert_eq!(unmanaged.get("HTTPS_PROXY").map(String::as_str), Some("http://proxy"));
        assert!(!unmanaged.contains_key("ANTHROPIC_API_KEY"));
    }

    #[test]
    fn wrapper_values_parse_like_the_reference() {
        assert_eq!(wrapper_argv("  /a/b  --flag \"x y\" ").unwrap(), ["/a/b", "--flag", "x y"]);
        assert_eq!(wrapper_argv(r#"/a "q\"t" "b\\s""#).unwrap(), ["/a", "q\"t", "b\\s"]);
        assert_eq!(wrapper_argv(r#"["/a","b c"]"#).unwrap(), ["/a", "b c"]);
        assert!(wrapper_argv("   ").unwrap().is_empty());
        assert!(wrapper_argv("\"\" \"\"").unwrap().is_empty());
        assert!(wrapper_argv("[]").unwrap().is_empty());
        assert_eq!(wrapper_argv("[1").unwrap_err(), "value starts with `[` but is not valid JSON");
        assert_eq!(wrapper_argv("[1,2]").unwrap_err(), "JSON form must be an array of strings");
        assert!(wrapper_argv(r#"["a",""]"#).unwrap_err().starts_with("the JSON array contains an empty element"));
        assert!(wrapper_argv("a;b").unwrap_err().starts_with("the value contains an unquoted shell metacharacter"));
        assert_eq!(wrapper_argv("\"abc").unwrap_err(), "unterminated double quote");
        assert!(wrapper_argv("/a \"\"").unwrap_err().starts_with("the value contains an empty `\"\"` token"));
    }

    #[cfg(unix)]
    #[test]
    fn wrapper_launcher_must_be_an_absolute_executable() {
        let error = |raw: &str| parse_wrapper(raw).error.unwrap_or_default();
        assert_eq!(
            error("relative/path"),
            "CLAUDE_CODE_PROCESS_WRAPPER: the launcher must be an absolute path, not a bare name resolved via PATH"
        );
        assert!(error("   ").starts_with("CLAUDE_CODE_PROCESS_WRAPPER: the value is set but contains no launcher"));
        assert_eq!(
            error("/nonexistent/launcher"),
            "CLAUDE_CODE_PROCESS_WRAPPER: launcher `/nonexistent/launcher` does not exist or is not readable"
        );
        let dir = std::env::temp_dir();
        assert!(error(&dir.to_string_lossy()).ends_with("is not an executable regular file"));
        let exe = std::env::current_exe().unwrap();
        assert!(error(&exe.to_string_lossy()).contains("is Claude Code's own launch path"));
        let ok = parse_wrapper("/bin/sh -c \"exec x\"");
        assert!(ok.error.is_none());
        assert_eq!(ok.argv, ["/bin/sh", "-c", "exec x"]);
        assert_eq!(ok.record, "/bin/sh -c \"exec x\"");
    }

    #[cfg(windows)]
    #[test]
    fn wrapper_is_ignored_on_windows() {
        for raw in ["relative/path", "C:\\nonexistent\\launcher.exe", "a;b"] {
            let state = parse_wrapper(raw);
            assert!(state.platform_ignored && state.error.is_none() && state.argv.is_empty() && state.record.is_empty(), "{raw}");
        }
    }

    #[test]
    fn session_label_strips_invisibles_and_caps_length() {
        assert_eq!(session_label("  tab\there\u{1}ctl\u{2028}ls\u{200b}z  "), "tab here ctl ls z");
        let long = format!("x{}", "y".repeat(300));
        assert_eq!(session_label(&long).chars().count(), 200);
        let secret = "deploy with sk-ant-api03-ABCDEFGHIJKLMNOPQRSTUVWX and Bearer abcdefghijklmnopqrstuvwxyz0123";
        assert_eq!(session_label(secret), secret);
    }
}
