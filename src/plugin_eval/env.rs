use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use super::credentials::Credential;
use super::run::Sandbox;
use super::Refusal;
use crate::policy_helpers::scrub;

const PASS_THROUGH: &[&str] = &[
    "PATH", "SHELL", "TERM", "COLORTERM", "LANG", "LANGUAGE",
    "TZ", "USER", "LOGNAME", "TMPDIR", "TEMP", "TMP",
    "NO_COLOR", "FORCE_COLOR", "CI", "SYSTEMROOT", "SYSTEMDRIVE", "WINDIR",
    "COMSPEC", "PATHEXT", "USERNAME", "PROGRAMFILES", "PROGRAMFILES(X86)", "PROGRAMW6432",
    "PROGRAMDATA", "COMMONPROGRAMFILES", "COMMONPROGRAMFILES(X86)", "COMMONPROGRAMW6432", "ALLUSERSPROFILE", "PUBLIC",
    "NUMBER_OF_PROCESSORS", "PROCESSOR_ARCHITECTURE", "OS", "PSMODULEPATH", "HTTP_PROXY", "HTTPS_PROXY",
    "NO_PROXY", "ALL_PROXY", "NODE_TLS_REJECT_UNAUTHORIZED", "SSL_CERT_DIR", "GIT_SSL_CAPATH", "_CLAUDE_CODE_ASSUME_FIRST_PARTY_BASE_URL",
    "GIT_TERMINAL_PROMPT", "GIT_ASKPASS", "GCM_INTERACTIVE", "YARN_HTTP_PROXY", "YARN_HTTPS_PROXY", "NPM_CONFIG_PROXY",
    "NPM_CONFIG_HTTPS_PROXY", "NPM_CONFIG_NOPROXY", "GLOBAL_AGENT_HTTP_PROXY", "GLOBAL_AGENT_HTTPS_PROXY", "GLOBAL_AGENT_NO_PROXY", "DOCKER_HTTP_PROXY",
    "DOCKER_HTTPS_PROXY", "ELECTRON_GET_USE_PROXY", "CLOUDSDK_PROXY_TYPE", "CLOUDSDK_PROXY_ADDRESS", "CLOUDSDK_PROXY_PORT", "CLOUDSDK_PROXY_USERNAME",
    "CLOUDSDK_PROXY_PASSWORD", "FSSPEC_GCS", "JAVA_TOOL_OPTIONS", "SSL_CERT_FILE", "NODE_EXTRA_CA_CERTS", "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE", "CLOUDSDK_CORE_CUSTOM_CA_CERTS_FILE", "HTTPLIB2_CA_CERTS", "AWS_CA_BUNDLE", "DENO_CERT", "CARGO_HTTP_CAINFO",
    "PIP_CERT", "GIT_SSL_CAINFO", "GRPC_DEFAULT_SSL_ROOTS_FILE_PATH", "NIX_SSL_CERT_FILE", "HEX_CACERTS_PATH", "UV_NATIVE_TLS",
    "DENO_TLS_CA_STORE", "GOOGLE_APPLICATION_CREDENTIALS", "GOOGLE_CLOUD_PROJECT", "GOOGLE_CLOUD_QUOTA_PROJECT", "GOOGLE_EXTERNAL_ACCOUNT_ALLOW_EXECUTABLES", "GCLOUD_PROJECT",
    "CLOUD_ML_REGION", "GCE_METADATA_HOST", "GCE_METADATA_ROOT", "GCE_METADATA_IP", "METADATA_SERVER_DETECTION", "IDENTITY_ENDPOINT",
    "IDENTITY_HEADER", "IDENTITY_SERVER_THUMBPRINT", "IMDS_ENDPOINT", "MSI_ENDPOINT", "MSI_SECRET", "USER_TYPE",
    "IS_SANDBOX", "IS_DEMO", "NODE_ENV", "FORCE_HYPERLINK", "API_TIMEOUT_MS", "API_FORCE_IDLE_TIMEOUT",
    "BASH_DEFAULT_TIMEOUT_MS", "BASH_MAX_TIMEOUT_MS", "BASH_MAX_OUTPUT_LENGTH", "MAX_THINKING_TOKENS", "MAX_MCP_OUTPUT_TOKENS", "MAX_STRUCTURED_OUTPUT_RETRIES",
    "MCP_TIMEOUT", "MCP_TOOL_TIMEOUT", "MCP_CONNECT_TIMEOUT_MS", "MCP_CONNECTION_NONBLOCKING", "MCP_PROTOCOL_NEGOTIATION", "MCP_SDK_GENERATION",
    "MCP_SERVER_CONNECTION_BATCH_SIZE", "MCP_REMOTE_SERVER_CONNECTION_BATCH_SIZE", "MCP_DISCOVERY_CACHE", "MCP_DISCOVERY_CACHE_TTL_S", "MCP_DISCOVERY_CACHE_MAX_STALE_S", "MCP_DISCOVERY_CACHE_STRIKES",
    "MCP_OAUTH_CALLBACK_PORT", "MCP_OAUTH_CLIENT_METADATA_URL", "ENABLE_MCP_LARGE_OUTPUT_FILES", "SLASH_COMMAND_TOOL_CHAR_BUDGET", "USE_BUILTIN_RIPGREP", "DO_NOT_TRACK",
    "ENABLE_TOOL_SEARCH", "FALLBACK_FOR_ALL_PRIMARY_MODELS", "FORCE_PROMPT_CACHING_5M", "ENABLE_PROMPT_CACHING_1H", "ENABLE_PROMPT_CACHING_1H_BEDROCK", "CLAUDE_BASH_MAINTAIN_PROJECT_WORKING_DIR",
    "CLAUDE_AUTOCOMPACT_PCT_OVERRIDE", "CLAUDE_STREAM_IDLE_TIMEOUT_MS", "CLAUDE_ENABLE_STREAM_WATCHDOG", "CLAUDE_BYTE_STREAM_IDLE_TIMEOUT_MS", "CLAUDE_ENABLE_BYTE_WATCHDOG", "CLAUDE_ENABLE_BYTE_WATCHDOG_BEDROCK",
    "CLAUDE_EFFORT", "CLAUDE_ASYNC_AGENT_STALL_TIMEOUT_MS", "CLAUDE_AUTO_BACKGROUND_TASKS", "CLAUDE_DISABLE_ADOPT", "CLAUDE_AFK_TIMEOUT_MS", "CLAUDE_AFK_COUNTDOWN_MS",
    "CLAUDE_AX_SCREEN_READER", "CLAUDE_AX_PREPARK_MS", "CLAUDE_AX_STARTUP_QUIET_MS", "CLAUDE_AX_ANNOUNCEMENT_HOLD_MS", "CLAUDE_AX_REWRITE_HELD_ANNOUNCEMENT", "CLAUDE_AGENT_SDK_DISABLE_BUILTIN_AGENTS",
    "CLAUDE_AGENT_SDK_MCP_NO_PREFIX",
];
const SESSION_ONLY: &[&str] = &[
    "CLAUDE_CODE_SESSION_ATTENDED", "CLAUDE_CODE_HOST_ALLOW_RESETS_DENIAL_STREAK", "CLAUDE_CODE_SESSION_ACCESS_TOKEN", "CLAUDE_CODE_WORKER_EPOCH", "CLAUDE_CODE_USER_DELEGATED_SESSION_DIRECT_API", "CLAUDE_CODE_USER_DELEGATED_SESSION",
    "CLAUDE_CODE_USER_DELEGATED_SESSION_ALLOWED_CHECK_MODELS", "CLAUDE_CODE_USER_DELEGATED_SESSION_ANY_CHECK_MODEL", "CLAUDE_CODE_USER_DELEGATED_SESSION_SERVER_CHECK_PROVIDERS", "CLAUDE_CODE_USER_DELEGATED_SESSION_ROUTINE_SERVER_CHECK_PROVIDERS", "CLAUDE_CODE_MODEL_NOBODY_CHOSE", "CLAUDE_CODE_KEEP_LAUNCH_SIGN_IN",
    "CLAUDE_CODE_CCR_EARLY_HYDRATE_PREFETCH", "CLAUDE_CODE_CCR_EARLY_REMOTE_CONNECT", "CLAUDE_CODE_CCR_SKIP_HYDRATE_ON_CURRENT_TIP", "CLAUDE_CODE_CCR_WORKER_SOCKET", "CLAUDE_CODE_CCR_OWN_CONNECTION_POOL", "CLAUDE_CODE_CCR_REQUESTS_BY_FETCH",
    "CLAUDE_CODE_CCR_EARLY_PLUGINS_SYNC", "CLAUDE_CODE_CCR_EARLY_SKILLS_SYNC", "CLAUDE_CODE_CCR_EARLY_SYNC_AFTER_SETTINGS_REFUSAL", "CLAUDE_CODE_SYNC_PLUGINS_DOWNLOAD_CONCURRENCY", "CLAUDE_CODE_CCR_FOLD_FIRST_TURN_RESCAN", "CLAUDE_CODE_CCR_ONE_PLUGIN_LOAD_PER_RELOAD",
    "CLAUDE_CODE_CCR_SLOW_SKILLS_WATCH", "CLAUDE_CODE_MCP_REGISTRY_FETCH_AT_STARTUP", "CLAUDE_CODE_MCP_ALWAYS_LOAD_JOIN_BEFORE_INPUT", "CLAUDE_CODE_CHROME_LATE_MCP_SERVER", "CLAUDE_CODE_MCP_SKIP_UNCHANGED_RELIST", "CLAUDE_CODE_FEATURE_FLAGS_KICK_FROM_INIT",
    "CLAUDE_CODE_GROWTHBOOK_KICK_FROM_INIT", "CLAUDE_CODE_FEATURE_FLAGS_KICK_ON_WARM_CACHE", "CLAUDE_CODE_GROWTHBOOK_KICK_ON_WARM_CACHE", "CLAUDE_CODE_SKIP_MCP_DEBUG_LOG_FILES", "CLAUDE_CODE_MCP_NO_REDIAL_AFTER_POLICY_REFUSAL", "CLAUDE_CODE_PLUGIN_REMOTE_MCP_REACHABLE_HOSTS_HINT",
    "CLAUDE_CODE_SLEEP_COMPACT", "CLAUDE_CODE_SLEEP_COMPACT_AFTER_MS", "CLAUDE_CODE_RESUME_SESSIONSTART_HOOKS_WAIT_MS", "CLAUDE_CODE_OVERLOADED_RETRY_MAX_WAIT_MS", "CLAUDE_CODE_DISABLE_RESUME_LOAD_GOODBYE_SKIP", "CLAUDE_CODE_DISABLE_TRANSCRIPT_READ_AHEAD",
    "CLAUDE_CODE_JIT_POLICY_AFTER_STARTUP", "CLAUDE_CODE_PLAIN_DELTA_FAST_PATH", "CLAUDE_CODE_PLAIN_DELTA_DIRECT_WRITE", "CLAUDE_CODE_PLAIN_DELTA_TAKE_AT_SOURCE", "CLAUDE_CODE_STREAM_TIMER_SLACK_MS", "CLAUDE_CODE_INCREMENTAL_REQUEST_BODY",
    "CLAUDE_CODE_UNWATCHED_REPLY_HOLD_MS", "CLAUDE_CODE_MAIN_REPLY_HOLD_MS", "CLAUDE_CODE_REMOTE_STALL_CHECK_INTERVAL_MS", "CLAUDE_CODE_CCR_SKIP_FRESH_MIGRATIONS", "CLAUDE_CODE_ATTACHMENTS_IN_USER_DATA", "CLAUDE_CODE_UPLOADS_KEPT_IN",
    "CLAUDE_CODE_TRANSCRIPT_SLIM_TOOL_RESULTS", "CLAUDE_CODE_TRANSCRIPT_TAIL_LOAD", "CLAUDE_CODE_MANAGED_CONFIG_PREFETCH", "CLAUDE_CODE_BRIDGE_SESSION_ID", "CLAUDE_CODE_BRIDGE_OWNER_ACCOUNT_UUID", "CLAUDE_CODE_BRIDGE_OWNER_ORG_UUID",
    "CLAUDE_CODE_BRIDGE_SOURCE_DIR", "CLAUDE_CODE_RESUME_INTERRUPTED_TURN", "CLAUDE_CODE_RESUME_INTERRUPTED_TURN_MAX_AGE_MS", "CLAUDE_CODE_RESUME_PROMPT", "CLAUDE_CODE_RESUME_SHOWS_CUT_OFF_CALLS", "CLAUDE_CODE_RESUME_FILES_KEPT",
    "CLAUDE_CODE_RESUME_REASON", "CLAUDE_RELAUNCH_SESSION_ADD_DIRS", "CLAUDE_CODE_RELAUNCH_SANDBOX_HOLD", "CLAUDE_CODE_SESSION_ID", "CLAUDE_CODE_LAUNCHED_BY_SESSION_IDS", "CLAUDE_CODE_CHILD_NOTES_DIR",
    "CLAUDE_CODE_SESSION_ORIGIN", "CLAUDE_CODE_SESSION_CREATED_AT_MS", "CLAUDE_CODE_CHROME_SIDE_PANEL", "CLAUDE_PROJECT_UUID", "CLAUDE_CODE_SPEND_PROJECT", "CLAUDE_CODE_SPEND_TAGS",
    "CLAUDE_CODE_SESSION_BEGAN_AS_COPY", "CLAUDE_CODE_DISABLE_DEFERRED_TOOL_RESUME", "CLAUDE_CODE_AWAIT_FIRST_MESSAGE", "CLAUDE_CODE_OWNER_TYPING_WAKE_AT", "CLAUDE_CODE_WITTY_DEWDROP", "CLAUDE_CODE_FIZZY_GROVE",
    "CLAUDE_CODE_STOP_HOLD_SECONDS", "CLAUDE_CODE_FIRST_CALL_THINKING_TITLES", "CLAUDE_CODE_THINKING_RESUMPTION", "CLAUDE_CODE_PROJECTS_FEATURE_FLAGS", "CLAUDE_CHROME_TAB_GROUP_KEY", "CLAUDE_CODE_HOST_SKILL_CATALOG",
    "CLAUDE_CODE_SHOWN_PLUGINS_DIR", "SYSTEM_REMINDER_MEMORY_CONTEXT", "CLAUDE_CODE_MEMORY_CONTEXT_NO_WAIT", "CLAUDE_CODE_MEMORY_SUBAGENT_APPEND", "CLAUDE_CODE_KEEP_AGENT_MEMORY", "CLAUDE_CODE_FETCH_PERSONAL_CLOUD_CONFIGURATION",
    "CLAUDE_CODE_POST_TURN_MEMORY", "CLAUDE_CODE_POST_TURN_MEMORY_CONFIG", "CLAUDE_CODE_POST_TURN_MEMORY_SYNC", "CLAUDE_CODE_CCR_EVENT_FLUSH_POLICY", "CLAUDE_CODE_POLL_EVENT_DECLARATIONS", "CLAUDE_CODE_QUEUED_NOTIFICATIONS_BY_POLL",
    "CLAUDE_CODE_REPLY_GATE_POLICY", "CLAUDE_CODE_GIT_CHECK_ONLY_IN_REPOSITORY", "CLAUDE_CODE_LAUNCH_FOLDER_PLUGINS_TRUSTED", "CLAUDE_CODE_REQUIRED_PLUGINS_HOLD", "CLAUDE_CODE_HOST_NARROWS_SERVED_SETTINGS", "CLAUDE_CODE_APPEND_PROMPT_HEAD",
    "CLAUDE_CODE_SYNC_SESSION_REFS", "CLAUDE_CODE_REMOTE_SESSION_ID", "CLAUDE_CODE_CCR_AFFINITY_KEY", "CLAUDE_CODE_REMOTE_SDK_URL", "CLAUDE_CODE_TRIGGER_ID", "CLAUDE_CODE_BASE_REF",
    "CLAUDE_CODE_BASE_REFS", "CLAUDE_CODE_REPO_CHECKOUTS", "CLAUDE_CODE_DIAGNOSTICS_FILE", "CLAUDE_SESSION_INGRESS_TOKEN_FILE", "CLAUDE_CODE_WORKFLOW_LAUNCH_SHA256", "CLAUDECODE",
    "CLAUDE_CODE_CHILD_SESSION", "CLAUDE_CODE_COWORK_FRAME_ARTIFACTS", "CLAUDE_CODE_HOST_SCHEDULED_RUN", "CLAUDE_CODE_ARTIFACT_SHARE", "CLAUDE_CODE_ARTIFACT_VERSIONS", "CLAUDE_CODE_HOST_GUARDS_ARTIFACTS_MCP",
    "CLAUDE_CODE_AUTOUPDATER_DISABLED_BY_HOST", "CLAUDE_CODE_SDK_MCP_TOOL_IDLE_TIMEOUT", "CLAUDE_CODE_REMOTE_TOOLS_HOST_ALLOWS_UNATTENDED", "CLAUDE_CODE_REMOTE_TOOLS_HOST_IDLE_RELEASE_MINUTES", "CLAUDE_CODE_REMOTE_TOOLS_DESKTOP_APP_HOST", "CLAUDE_CODE_SENDS_VIA_SESSION_SERVICE",
    "CLAUDE_CODE_SKILL_PROPOSALS", "CLAUDE_CODE_COWORK_PLUGIN_SKILL", "CLAUDE_CODE_HOST_ARTIFACT_TYPE_COMMANDS", "CLAUDE_CODE_REPORT_REPO_PROVENANCE", "CLAUDE_CODE_EVAL_CONFINED", "CLAUDE_CODE_EVAL_ARTIFACT_STUB_DIR",
    "CLAUDE_CODE_EVAL_ALLOW_ARTIFACT_PUBLISH", "CLAUDE_CODE_EVAL_ALLOW_FLAG_OVERRIDES", "CLAUDE_CODE_QUESTION_EXTENDED", "CLAUDE_CODE_QUESTION_OPTIONAL_DESCRIPTIONS", "CLAUDE_CODE_MCP_APPS_HOST", "CLAUDE_CODE_MCP_APPS_NO_TOOL_ROUTE",
    "CLAUDE_CODE_NOTIFICATIONS_HOST", "CLAUDE_CODE_UPFRONT_TOOLS", "CLAUDE_CODE_PROGRAM_USE_CASE_ID", "CLAUDE_CODE_ATTACHMENTS_BY_PATH", "CLAUDE_CODE_AGENT_PROGRESS_SUMMARIES", "CLAUDE_CODE_HOST_PROMPT_SUPERSEDES_RECORD",
    "CLAUDE_CODE_HOST_WORKTREE", "CLAUDE_CODE_HOST_WORKTREE_FENCE", "CLAUDE_CODE_SDK_HAS_OAUTH_REFRESH", "CLAUDE_CODE_SDK_HAS_SESSIONS_OAUTH_REFRESH", "CLAUDE_CODE_HOST_AUTH_ASK_AT_START", "CLAUDE_CODE_SDK_READS_SESSION_STATE",
    "CLAUDE_CODE_SDK_READS_STARTUP_MARKS", "CLAUDE_CODE_BRIDGE_CHILD_AUTO_DEFAULT", "CLAUDE_CODE_BRIDGE_CHILD_ARTIFACT", "CLAUDE_CODE_BRIDGE_CHILD_MACHINE_SETTINGS", "CLAUDE_CODE_BRIDGE_CHILD_PROJECTS_ENTRYPOINT", "CLAUDE_CODE_BRIDGE_CHILD_CLI_ENTRYPOINT",
    "CLAUDE_CODE_BRIDGE_CHILD_START_DIR", "SESSION_INGRESS_URL", "CCR_SESSION_PROFILE", "CLAUDE_RUNNER_ALIVE_EVERY_MS", "CLAUDE_RUNNER_REPORT_READY_IDLE", "CLAUDE_RUNNER_ACTIVITY_FD",
    "CLAUDE_RUNNER_UPDATE_BIN", "CLAUDE_RUNNER_OFFERS_NEW_MACHINE", "CLAUDE_RUNNER_START_FOLDER", "CLAUDE_CODE_RUNNER_START_NOTES", "CLAUDE_CODE_REMOTE_MCP_CONFIG", "CLAUDE_CODE_WARN_DISK_FREE_GIB",
    "CLAUDE_CODE_WARN_MEMORY_FREE_GIB", "CCR_BYOC_RESOURCE_WATCHDOG_TELEMETRY", "CLAUDE_CODE_EVEN_MORE_DANGEROUSLY_SKIP_PERMISSIONS", "CLAUDE_CODE_TMPDIR", "CLAUDE_CODE_SUBSCRIPTION_TYPE", "CLAUDE_CODE_RATE_LIMIT_TIER",
    "CLAUDE_CODE_OTEL_DIAG_STDERR", "CLAUDE_CODE_SESSION_KIND", "CLAUDE_BG_SOURCE", "CLAUDE_BG_DISPATCH_ENTRYPOINT", "CLAUDE_BG_ISOLATION", "CLAUDE_BG_BACKEND",
    "CLAUDE_CODE_SESSION_NAME", "CLAUDE_CODE_RESUME_SOURCE_ALIVE", "CLAUDE_BG_POST_CLEAR_RESPAWN", "CLAUDE_BG_SESSION_PERMISSION_RULES", "CLAUDE_BG_MEMORY_TOGGLED_OFF", "CLAUDE_BG_AUTO_MEMORY_OFF",
    "CLAUDE_BG_GATEWAY_ROUTED", "CLAUDE_BG_CRASH_UPLOAD_JUDGED", "CLAUDE_BG_WORKSPACE_TRUSTED", "CLAUDE_BG_CARRIED_PROMPTS_SHA256", "CLAUDE_BG_LAUNCH_MODEL_REQUEST", "CLAUDE_BG_GATEWAY_WITHHELD",
    "CLAUDE_BG_SESSION_CREDENTIAL", "CLAUDE_CODE_RELAUNCH_HOME_TRUST", "CLAUDE_CODE_RELAUNCH_BYPASS_SWITCH", "CLAUDE_CODE_RELAUNCH_RESUME_HINT_FLAGS", "CLAUDE_CODE_RESUME_HINT_COMMAND", "CLAUDE_CODE_RELAUNCH_SEAT_LAUNCH",
    "CLAUDE_CODE_RELAUNCH_FOLDERS_LEFT_OUT", "CLAUDE_BG_DISPATCHER_SUBSCRIPTION_TYPE", "CLAUDE_BG_DISPATCHER_RATE_LIMIT_TIER",
];
const LAUNCH_ONLY: &[&str] = &[
    "CLAUDE_CODE_SAFE_MODE", "CLAUDE_CODE_SIMPLE", "CLAUDE_CODE_RESTRICTED", "CLAUDE_CODE_RESTRICT_PERSONAL_CONFIG", "CLAUDE_CODE_BRIDGE_CHILD_HELD_TO_AUTO", "CLAUDE_CODE_MCP_SERVE_CHILD",
    "ENVRUNNER_TOOL_SERVER", "ENVRUNNER_SKIP_CLAUDE_CODE", "CLAUDE_CODE_PERSONAL_CONFIG_FIX", "CLAUDE_CODE_PERSONAL_HOOKS_OFF", "CLAUDE_CODE_BRIDGE_SETTINGS_BINDING", "CLAUDE_CODE_USER_DELEGATED_SESSION_DIRECT_API",
    "CLAUDE_CODE_USER_DELEGATED_SESSION", "CLAUDE_CODE_USER_DELEGATED_SESSION_ALLOWED_CHECK_MODELS", "CLAUDE_CODE_USER_DELEGATED_SESSION_ANY_CHECK_MODEL", "CLAUDE_CODE_USER_DELEGATED_SESSION_SERVER_CHECK_PROVIDERS", "CLAUDE_CODE_USER_DELEGATED_SESSION_ROUTINE_SERVER_CHECK_PROVIDERS", "CLAUDE_CODE_MODEL_NOBODY_CHOSE",
    "CLAUDE_BG_GATEWAY_ROUTED", "CLAUDE_BG_CRASH_UPLOAD_JUDGED", "CLAUDE_BG_POST_CLEAR_RESPAWN", "CLAUDE_CODE_RESUME_INTERRUPTED_TURN", "CLAUDE_CODE_RESUME_SHOWS_CUT_OFF_CALLS", "CLAUDE_CODE_RESUME_FILES_KEPT",
    "CLAUDE_CODE_RESUME_INTERRUPTED_TURN_MAX_AGE_MS", "CLAUDE_CODE_RESUME_PROMPT", "CLAUDE_CODE_RESUME_REASON", "CLAUDE_CODE_SESSION_BEGAN_AS_COPY", "CLAUDE_CODE_DISABLE_DEFERRED_TOOL_RESUME", "CLAUDE_CODE_AWAIT_FIRST_MESSAGE",
    "CLAUDE_CODE_QUESTION_PREVIEW_FORMAT", "CLAUDE_CODE_QUESTION_EXTENDED", "CLAUDE_CODE_QUESTION_OPTIONAL_DESCRIPTIONS", "CLAUDE_CODE_AGENT_PROGRESS_SUMMARIES", "CLAUDE_CODE_REMOTE_MCP_CONFIG", "CLAUDE_CODE_WARN_DISK_FREE_GIB",
    "CLAUDE_CODE_WARN_MEMORY_FREE_GIB", "CCR_BYOC_RESOURCE_WATCHDOG_TELEMETRY", "CLAUDE_CODE_MCP_APPS_HOST", "CLAUDE_CODE_MCP_APPS_NO_TOOL_ROUTE", "CLAUDE_CODE_NOTIFICATIONS_HOST", "CLAUDE_CODE_UPFRONT_TOOLS",
    "CLAUDE_CODE_ATTACHMENTS_BY_PATH", "CLAUDE_CODE_SLEEP_COMPACT", "CLAUDE_CODE_SLEEP_COMPACT_AFTER_MS", "CLAUDE_CODE_RESUME_SESSIONSTART_HOOKS_WAIT_MS", "CLAUDE_CODE_OVERLOADED_RETRY_MAX_WAIT_MS", "CLAUDE_CODE_HOST_PROMPT_SUPERSEDES_RECORD",
    "CLAUDE_CODE_HOST_KEEPS_ROUTE", "CLAUDE_CODE_HOST_KEPT_ENV", "CLAUDE_CODE_KEEP_LAUNCH_SIGN_IN", "CLAUDE_CODE_EVEN_MORE_DANGEROUSLY_SKIP_PERMISSIONS", "CLAUDE_CODE_LAUNCH_FOLDER_PLUGINS_TRUSTED", "CLAUDE_CODE_KEEP_AGENT_MEMORY",
    "CLAUDE_CODE_PROGRAM_USE_CASE_ID", "CLAUDE_CODE_HOST_WORKTREE", "CLAUDE_CODE_HOST_WORKTREE_FENCE", "CLAUDE_CODE_HOST_CHECKED_FOLDER", "CLAUDE_CODE_SDK_HAS_OAUTH_REFRESH", "CLAUDE_CODE_SDK_HAS_SESSIONS_OAUTH_REFRESH",
    "CLAUDE_CODE_HOST_AUTH_ASK_AT_START", "CLAUDE_CODE_SDK_READS_SESSION_STATE", "CLAUDE_CODE_SDK_READS_STARTUP_MARKS", "CLAUDE_CODE_HOST_ALLOW_RESETS_DENIAL_STREAK", "GITHUB_ACTIONS", "CLAUDECODE",
    "CLAUDE_CODE_SESSION_ID", "CLAUDE_CODE_LAUNCHED_BY_SESSION_IDS", "CLAUDE_CODE_CHILD_NOTES_DIR", "CLAUDE_CODE_BRIDGE_SESSION_ID", "CLAUDE_CODE_CHILD_SESSION", "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_STARTER_READS_FOLDER_SETTINGS", "CLAUDE_CODE_STARTER_SAVES_NOTHING", "CLAUDE_CODE_CHROME_MCP_ORG_DENIED", "CLAUDE_CHROME_TAB_GROUP_KEY", "CLAUDE_CODE_HOST_SKILL_CATALOG", "CLAUDE_CODE_SHOWN_PLUGINS_DIR",
    "CLAUDE_CODE_EXECPATH", "CLAUDE_CODE_COWORK_FRAME_ARTIFACTS", "CLAUDE_CODE_HOST_SCHEDULED_RUN", "CLAUDE_CODE_ARTIFACT_SHARE", "CLAUDE_CODE_ARTIFACT_VERSIONS", "CLAUDE_CODE_HOST_GUARDS_ARTIFACTS_MCP",
    "CLAUDE_CODE_HOST_NARROWS_SERVED_SETTINGS", "CLAUDE_CODE_AUTOUPDATER_DISABLED_BY_HOST", "CLAUDE_CODE_SDK_MCP_TOOL_IDLE_TIMEOUT", "CLAUDE_CODE_REMOTE_TOOLS_HOST_ALLOWS_UNATTENDED", "CLAUDE_CODE_REMOTE_TOOLS_HOST_IDLE_RELEASE_MINUTES", "CLAUDE_CODE_REMOTE_TOOLS_DESKTOP_APP_HOST",
    "CLAUDE_CODE_SENDS_VIA_SESSION_SERVICE", "CLAUDE_CODE_SKILL_PROPOSALS", "CLAUDE_CODE_COWORK_PLUGIN_SKILL", "CLAUDE_CODE_HOST_ARTIFACT_TYPE_COMMANDS", "CLAUDE_CODE_BRIDGE_CHILD_AUTO_DEFAULT", "CLAUDE_CODE_BRIDGE_CHILD_ARTIFACT",
    "CLAUDE_CODE_BRIDGE_CHILD_MACHINE_SETTINGS", "CLAUDE_CODE_BRIDGE_CHILD_PROJECTS_ENTRYPOINT", "CLAUDE_CODE_BRIDGE_CHILD_CLI_ENTRYPOINT", "CLAUDE_CODE_BRIDGE_CHILD_START_DIR", "CLAUDE_RUNNER_UPDATE_BIN", "CLAUDE_RUNNER_OFFERS_NEW_MACHINE",
    "CLAUDE_RUNNER_START_FOLDER", "CLAUDE_CODE_RUNNER_START_NOTES", "CLAUDE_CODE_REPORT_REPO_PROVENANCE", "CLAUDE_CODE_EVAL_INTERVIEW_SESSION", "CLAUDE_CODE_EVAL_ARTIFACT_STUB_DIR", "CLAUDE_CODE_EVAL_ALLOW_ARTIFACT_PUBLISH",
    "CLAUDE_CODE_EVAL_ALLOW_FLAG_OVERRIDES", "CLAUDE_CODE_EVAL_CONFINED", "CLAUDE_BG_RV_AUTH", "CLAUDE_BG_PTY_AUTH", "CLAUDE_BG_SOCKET_TOKENS_PATH", "CLAUDE_BG_ISOLATION",
    "CLAUDE_CODE_RESUME_SOURCE_ALIVE", "CLAUDE_BG_SESSION_PERMISSION_RULES", "CLAUDE_BG_MEMORY_TOGGLED_OFF", "CLAUDE_BG_AUTO_MEMORY_OFF", "CLAUDE_BG_GATEWAY_WITHHELD", "CLAUDE_BG_SESSION_CREDENTIAL",
    "CLAUDE_BG_WORKSPACE_TRUSTED", "CLAUDE_BG_CARRIED_PROMPTS_SHA256", "CLAUDE_BG_LAUNCH_MODEL_REQUEST", "CLAUDE_CODE_COORDINATOR_MODE", "CLAUDE_CODE_MESSAGING_SOCKET", "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_AX_SCREEN_READER", "CLAUDE_AX_SCREEN_READER_FROM_EDITOR", "CLAUDE_CODE_SKIP_PROMPT_HISTORY", "ANTHROPIC_MODEL", "CLAUDE_CODE_PLUGIN_DIRS", "TERM_PROGRAM",
    "TERM_PROGRAM_VERSION", "__CFBundleIdentifier", "KITTY_WINDOW_ID", "WT_SESSION", "KONSOLE_VERSION", "VTE_VERSION",
    "ZED_TERM", "ZELLIJ", "TMUX", "TMUX_PANE", "CLAUDE_CODE_TMUX_SESSION", "CLAUDE_CODE_TMUX_PREFIX",
    "CLAUDE_CODE_TMUX_PREFIX_CONFLICTS", "STY", "CLAUDE_CODE_RELAUNCH_TERMINAL_SIZE", "CLAUDE_CODE_RELAUNCH_HOME_TRUST", "CLAUDE_CODE_RELAUNCH_SANDBOX_HOLD", "CLAUDE_CODE_RELAUNCH_BYPASS_SWITCH",
    "CLAUDE_CODE_RELAUNCH_RESUME_HINT_FLAGS", "CLAUDE_CODE_RESUME_HINT_COMMAND", "CLAUDE_CODE_RELAUNCH_SEAT_LAUNCH", "CLAUDE_CODE_RELAUNCH_FOLDERS_LEFT_OUT", "CLAUDE_RELAUNCH_SESSION_ADD_DIRS", "CLAUDE_CODE_RELAUNCH_PROACTIVITY_BASELINE",
    "CLAUDE_CODE_RELAUNCH_PROACTIVITY_LEVEL", "CLAUDE_CODE_RELAUNCH_PROACTIVITY_DECIDED", "CLAUDE_CODE_RELAUNCH_PROACTIVITY_EVER_ON", "LC_TERMINAL", "SSH_CONNECTION", "SSH_CLIENT",
    "SSH_TTY", "COLORFGBG", "CURSOR_TRACE_ID", "GIT_ASKPASS", "SSH_ASKPASS", "SSH_ASKPASS_REQUIRE",
    "VSCODE_GIT_ASKPASS_MAIN", "VSCODE_GIT_ASKPASS_NODE", "VSCODE_GIT_ASKPASS_EXTRA_ARGS", "VSCODE_GIT_IPC_HANDLE", "TERMINAL_EMULATOR", "ITERM_SESSION_ID",
    "GNOME_TERMINAL_SERVICE", "XTERM_VERSION", "ALACRITTY_LOG", "TILIX_ID", "TERMINATOR_UUID", "ConEmuANSI",
    "ConEmuPID", "ConEmuTask", "MSYSTEM", "CLAUDE_CODE_SSE_PORT", "FORCE_CODE_TERMINAL",
];
const GIT_REPO_VARS: &[&str] = &[
    "GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_INDEX_FILE", "GIT_CEILING_DIRECTORIES", "GIT_DISCOVERY_ACROSS_FILESYSTEM",
    "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_SHALLOW_FILE", "GIT_NAMESPACE", "GIT_IMPLICIT_WORK_TREE", "GIT_REFERENCE_BACKEND",
    "GIT_CONFIG_COUNT", "GIT_CONFIG_PARAMETERS", "GIT_CONFIG_GLOBAL", "GIT_CONFIG_SYSTEM", "GIT_CONFIG", "GIT_AUTHOR_NAME",
    "GIT_AUTHOR_EMAIL", "GIT_AUTHOR_DATE", "GIT_COMMITTER_NAME", "GIT_COMMITTER_EMAIL", "GIT_COMMITTER_DATE", "EMAIL",
    "GIT_TEMPLATE_DIR", "GIT_LITERAL_PATHSPECS", "GIT_GLOB_PATHSPECS", "GIT_NOGLOB_PATHSPECS", "GIT_ICASE_PATHSPECS", "GIT_CONFIG_NOSYSTEM",
];
const SESSION_PREFIXES: &[&str] = &["CLAUDE_CODE_REMOTE", "CLAUDE_CODE_HOST_", "CLAUDE_CODE_SESSION_", "CLAUDE_CODE_SDK_", "CLAUDE_CODE_RELAUNCH_"];
const PASS_PREFIXES: &[&str] = &["ANTHROPIC_", "CLAUDE_CODE_", "DISABLE_", "AWS_", "AZURE_", "CLOUDSDK_", "VERTEX_REGION_", "LC_", "EVAL_"];
const PATH_LIKE_KEPT: &[&str] = &["CLAUDE_CODE_GIT_BASH_PATH"];
const SHELL_STARTUP: &[&str] = &["HOMESHARE", "BASH_ENV", "ENV", "ZDOTDIR"];
const MCP_LIMITS: &[&str] = &["MAX_MCP_OUTPUT_TOKENS", "MCP_TOOL_TIMEOUT", "MCP_TIMEOUT", "CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT"];
const HARNESS_ONLY: &[&str] = &[
    "CLAUDE_INTERNAL_FC_OVERRIDES", "CLAUDE_CODE_EVAL_MOCKED_TOOLS", "CLAUDE_CODE_EVAL_ARTIFACT_STUB_DIR", "CLAUDE_CODE_EVAL_ALLOW_ARTIFACT_PUBLISH",
    "CLAUDE_CODE_EVAL_ALLOW_FLAG_OVERRIDES", "CLAUDE_CODE_EVAL_AWAIT_SETTINGS",
];
pub(crate) const CREDENTIAL_ENV_KEYS: &[&str] = &["ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_API_KEY"];
const LOWER_PROXY: &[&str] = &["http_proxy", "https_proxy", "no_proxy", "all_proxy"];
const HOST_MANAGED: &[&str] = &[
    "ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN", "CLAUDE_CODE_OAUTH_TOKEN", "AWS_BEARER_TOKEN_BEDROCK", "ANTHROPIC_FOUNDRY_API_KEY",
    "ANTHROPIC_FOUNDRY_AUTH_TOKEN", "ANTHROPIC_AWS_API_KEY", "ANTHROPIC_CUSTOM_HEADERS",
];
const HOST_MANAGED_AUTH: &[&str] = &["AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY", "AWS_SESSION_TOKEN"];
const HOST_MANAGED_SELECTORS: &[&str] = &["CLAUDE_CODE_USE_BEDROCK", "CLAUDE_CODE_USE_ANTHROPIC_AWS", "CLAUDE_CODE_USE_MANTLE"];
const HOST_MANAGED_CREDS: &[&str] = &["AWS_BEARER_TOKEN_BEDROCK", "ANTHROPIC_AWS_API_KEY"];
const HOST_MANAGED_BLANKABLE: &[&str] = &[
    "AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY", "AWS_SESSION_TOKEN", "AWS_PROFILE", "AWS_CONFIG_FILE", "AWS_SHARED_CREDENTIALS_FILE",
    "GOOGLE_APPLICATION_CREDENTIALS", "GOOGLE_CLOUD_PROJECT",
];
const HOST_AUTH_RESERVED: &[&str] = &["ANTHROPIC_UNIX_SOCKET", "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST", "CLAUDE_CODE_HOST_AUTH_ENV_VAR"];
const PROVIDER_SELECTORS: &[&str] = &[
    "CLAUDE_CODE_USE_BEDROCK", "CLAUDE_CODE_USE_VERTEX", "CLAUDE_CODE_USE_FOUNDRY", "CLAUDE_CODE_USE_ANTHROPIC_AWS", "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD",
    "CLAUDE_CODE_USE_MANTLE", "CLAUDE_CODE_USE_GATEWAY", "ANTHROPIC_FOUNDRY_RESOURCE", "ANTHROPIC_VERTEX_PROJECT_ID", "ANTHROPIC_AWS_WORKSPACE_ID",
    "ANTHROPIC_GOOGLE_CLOUD_PROJECT", "ANTHROPIC_GOOGLE_CLOUD_LOCATION", "ANTHROPIC_GOOGLE_CLOUD_WORKSPACE_ID", "CLOUD_ML_REGION",
];
const DESKTOP_ENTRYPOINTS: &[&str] = &["claude-vscode", "claude-desktop", "claude-desktop-3p"];
const SHORT_TEMP_ENTRYPOINTS: &[&str] = &["claude-desktop", "claude-desktop-3p", "local-agent"];
const MEMORY_API_VARS: &[&str] = &["CLAUDE_CODE_MEMORY_API_BASE_URL", "CLAUDE_CODE_MEMORY_API_TOKEN"];
const GIT_NO_PROMPT: [(&str, &str); 3] = [("GIT_TERMINAL_PROMPT", "0"), ("GIT_ASKPASS", ""), ("GCM_INTERACTIVE", "never")];
const GIT_SAFE_DEFAULTS: [(&str, &str); 3] = [("GIT_NO_REPLACE_OBJECTS", "1"), ("GIT_TERMINAL_PROMPT", "0"), ("GIT_LFS_SKIP_SMUDGE", "1")];
const NOT_SECRETS: &[&str] = &[
    "CLAUDE_CODE_CLIENT_KEY", "CLAUDE_CODE_API_KEY_HELPER_TTL_MS", "CLAUDE_CODE_PROXY_AUTH_HELPER_TTL_MS", "CLAUDE_CODE_ENABLE_PROXY_AUTH_HELPER",
    "CLAUDE_CODE_AUTH_FAIL_EXIT_MS", "CLAUDE_CODE_ENABLE_TOKEN_USAGE_ATTACHMENT", "CLAUDE_CODE_IDLE_TOKEN_THRESHOLD", "CLAUDE_CODE_RESUME_TOKEN_THRESHOLD",
    "CLAUDE_CODE_ARG_KEY_SHAPE",
];
const GIT_HOOKS: [&str; 28] = [
    "applypatch-msg", "pre-applypatch", "post-applypatch", "pre-commit", "pre-merge-commit", "prepare-commit-msg", "commit-msg", "post-commit",
    "pre-rebase", "post-checkout", "post-merge", "pre-push", "pre-receive", "update", "proc-receive", "post-receive", "post-update",
    "reference-transaction", "push-to-checkout", "pre-auto-gc", "post-rewrite", "sendemail-validate", "fsmonitor-watchman", "p4-changelist",
    "p4-prepare-changelist", "p4-post-changelist", "p4-pre-submit", "post-index-change",
];
const ALTERNATE_REFS_COMMAND: &str = "f() { git --git-dir=\"$1\" for-each-ref --format='%(objectname)'; }; f";
const SSH_PLACEHOLDER: &str = "ssh-placeholder";

pub(crate) const SSO_CACHE_DIRS: [&str; 3] = [".aws/sso", ".aws/cli/cache", ".aws/boto/cache"];
pub(crate) const HANDOFF_FD: i32 = 3;
pub(crate) const POLICY_SNAPSHOT: &str = "remote-settings.json";

fn platform() -> &'static str {
    crate::terminal_io::platform()
}

fn upper_set(keys: &[&str]) -> HashSet<String> {
    keys.iter().map(|key| key.to_uppercase()).collect()
}

fn truthy(value: Option<&str>) -> bool {
    value.is_some_and(|value| matches!(value.trim().to_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

fn contains_ci(env: &BTreeMap<String, String>, key: &str) -> bool {
    env.keys().any(|name| name.to_uppercase() == key)
}

pub(crate) fn upper_first(env: &[(String, String)]) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (name, value) in env {
        out.entry(name.to_uppercase()).or_insert_with(|| value.clone());
    }
    out
}

fn not_secret(name: &str) -> bool {
    static SKIP_AUTH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^CLAUDE_CODE_SKIP_[A-Z0-9_]+_AUTH$").expect("static regex"));
    NOT_SECRETS.contains(&name) || SKIP_AUTH.is_match(name)
}

fn session_scoped(upper: &str) -> bool {
    static PATH_LIKE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"_(DIRS?|PATHS?|FILES?|ROOTS?|HOME|LOG|TRACE)$").expect("static regex"));
    if crate::policy_helpers::secret_name(upper) {
        return !not_secret(upper);
    }
    if PATH_LIKE.is_match(upper) {
        return !PATH_LIKE_KEPT.contains(&upper);
    }
    SESSION_ONLY.contains(&upper)
        || SESSION_PREFIXES.iter().any(|prefix| upper.starts_with(prefix))
        || (upper.starts_with("CLAUDE_CODE_ARTIFACT") && upper.ends_with("_BASE_URL"))
        || MEMORY_API_VARS.contains(&upper)
}

pub(crate) fn passes_through(name: &str) -> bool {
    if LOWER_PROXY.contains(&name) {
        return true;
    }
    let upper = name.to_uppercase();
    if PASS_THROUGH.contains(&upper.as_str()) {
        return true;
    }
    if upper.starts_with("CLAUDE_CODE_") && session_scoped(&upper) {
        return false;
    }
    if upper.starts_with("EVAL_") {
        return true;
    }
    if scrub::index_var(name) {
        return true;
    }
    if crate::policy_helpers::connection_string(name) {
        return false;
    }
    PASS_PREFIXES.iter().any(|prefix| upper.starts_with(prefix))
}

pub(crate) fn strip_git_identity(env: &mut BTreeMap<String, String>) {
    static CONFIG_PAIR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^GIT_CONFIG_(KEY|VALUE)_\d+$").expect("static regex"));
    env.retain(|name, _| !GIT_REPO_VARS.contains(&name.to_uppercase().as_str()) && !CONFIG_PAIR.is_match(name));
}

pub(crate) fn git_env_config() -> Vec<(String, String)> {
    let gate = |name: &str| !matches!(crate::config::growthbook_feature(name), Some(Value::Bool(false)));
    let null = if platform() == "windows" { "\\\\.\\NUL" } else { "/dev/null" };
    let mut pairs: Vec<(String, String)> = vec![
        ("core.fsmonitor".into(), String::new()),
        ("core.hooksPath".into(), null.into()),
        ("core.askPass".into(), String::new()),
        ("protocol.ext.allow".into(), "never".into()),
    ];
    if gate("tengu_cozy_parasol") {
        pairs.push(("core.alternateRefsCommand".into(), ALTERNATE_REFS_COMMAND.into()));
    }
    pairs.push(("submodule.recurse".into(), "false".into()));
    pairs.push(("log.showSignature".into(), "false".into()));
    pairs.push(("format.pretty".into(), "medium".into()));
    if gate("bot_protected_tengu_hashed_peach") {
        pairs.push(("mailmap.blob".into(), String::new()));
    }
    pairs.push(("gc.auto".into(), "0".into()));
    pairs.push(("maintenance.auto".into(), "false".into()));
    pairs.push(("diff.autoRefreshIndex".into(), "false".into()));
    pairs.extend(GIT_HOOKS.iter().map(|hook| (format!("hook.{hook}.enabled"), "false".to_string())));
    pairs.push(("core.pager".into(), "cat".into()));
    pairs.push(("core.editor".into(), "true".into()));
    pairs.push(("credential.helper".into(), String::new()));
    pairs
}

fn host_withheld(env: &BTreeMap<String, String>) -> Vec<String> {
    let get = |key: &str| env.get(key).map(String::as_str);
    if !truthy(get("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST")) {
        return Vec::new();
    }
    let selected = HOST_MANAGED_SELECTORS.iter().any(|key| truthy(get(key)));
    let credentialed = get("CLAUDE_CODE_HOST_AUTH_ENV_VAR").is_some_and(|value| !value.is_empty())
        || HOST_MANAGED_CREDS.iter().any(|key| get(key).is_some_and(|value| !value.is_empty()))
        || ["AWS_PROFILE", "AWS_CONFIG_FILE", "AWS_SHARED_CREDENTIALS_FILE"].iter().any(|key| get(key).is_some_and(|value| !value.is_empty()));
    let mut out: Vec<String> = HOST_MANAGED.iter().map(|key| key.to_string()).collect();
    if selected && credentialed {
        out.extend(HOST_MANAGED_AUTH.iter().map(|key| key.to_string()));
    }
    out.extend(HOST_MANAGED_BLANKABLE.iter().filter(|key| get(key) == Some("")).map(|key| key.to_string()));
    if let Some(named) = get("CLAUDE_CODE_HOST_AUTH_ENV_VAR").filter(|named| !named.is_empty() && !HOST_AUTH_RESERVED.contains(named) && !PROVIDER_SELECTORS.contains(named)) {
        out.push(named.to_string());
    }
    out.push("CLAUDE_CODE_HOST_CREDS_FILE".into());
    out.push("CLAUDE_CODE_LAUNCHER_RUNS_API_KEY_HELPER".into());
    out
}

fn federation_cache_dir() -> Option<PathBuf> {
    if let Some(dir) = crate::runtime_env::var("CLAUDE_CODE_FEDERATION_CACHE_DIR").ok().filter(|dir| !dir.is_empty()) {
        return Some(std::path::absolute(&dir).unwrap_or_else(|_| PathBuf::from(dir)));
    }
    Some(crate::oauth::anthropic_config_dir()?.join("credentials").join("federation"))
}

pub(crate) fn stub_publish_dir(sandbox: &Sandbox) -> PathBuf {
    sandbox.out_dir.join("stub-publishes")
}

pub(crate) fn child_env(
    case_name: &str,
    case_env: &[(String, String)],
    sandbox: &Sandbox,
    artifact_publish: bool,
    flag_overrides: Option<&Map<String, Value>>,
    mocked: bool,
) -> Result<BTreeMap<String, String>, String> {
    let process: Vec<(String, String)> = crate::runtime_env::vars().filter(|(name, value)| super::credentials::inherited_key(name, value)).collect();
    child_env_from(&process, case_name, case_env, sandbox, artifact_publish, flag_overrides, mocked)
}

fn child_env_from(
    process: &[(String, String)],
    case_name: &str,
    case_env: &[(String, String)],
    sandbox: &Sandbox,
    artifact_publish: bool,
    flag_overrides: Option<&Map<String, Value>>,
    mocked: bool,
) -> Result<BTreeMap<String, String>, String> {
    static EVAL_KEY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^EVAL_[A-Z0-9_]*$").expect("static regex"));
    for (key, _) in case_env {
        if !EVAL_KEY.is_match(key) {
            return Err(format!(
                "case \"{case_name}\" execution.env key \"{key}\" is not allowed \u{2014} only EVAL_* keys can be set from case.yaml. Anything else must come from the operator's shell."
            ));
        }
    }
    let home = &sandbox.home;
    let join = |path: &Path| path.to_string_lossy().into_owned();
    let mut layout: Vec<(String, String)> = vec![
        ("CLAUDE_CONFIG_DIR".into(), join(&sandbox.config_dir)),
        ("HOME".into(), join(home)),
        ("USERPROFILE".into(), join(home)),
        ("XDG_CONFIG_HOME".into(), join(&home.join(".config"))),
        ("XDG_DATA_HOME".into(), join(&home.join(".local").join("share"))),
        ("XDG_CACHE_HOME".into(), join(&home.join(".cache"))),
        ("XDG_STATE_HOME".into(), join(&home.join(".local").join("state"))),
        ("TMPDIR".into(), join(&sandbox.tmp_dir)),
        ("TMP".into(), join(&sandbox.tmp_dir)),
        ("TEMP".into(), join(&sandbox.tmp_dir)),
        ("CLAUDE_CODE_TMPDIR".into(), join(&sandbox.tmp_dir)),
        ("CLAUDE_CODE_MANAGED_SETTINGS_PATH".into(), join(&sandbox.config_dir)),
        ("CLAUDE_CODE_DISABLE_CLAUDE_MDS".into(), "1".into()),
        ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC".into(), "1".into()),
        ("ENABLE_CLAUDEAI_MCP_SERVERS".into(), "false".into()),
        ("DISABLE_AUTOUPDATER".into(), "1".into()),
    ];
    if platform() == "windows" {
        let text = join(home);
        let drive = if text.len() >= 2 && text.as_bytes()[1] == b':' && text.as_bytes()[0].is_ascii_alphabetic() { text[..2].to_string() } else { String::new() };
        layout.push(("HOMEDRIVE".into(), drive.clone()));
        layout.push(("HOMEPATH".into(), text[drive.len()..].to_string()));
        layout.push(("APPDATA".into(), join(&home.join("AppData").join("Roaming"))));
        layout.push(("LOCALAPPDATA".into(), join(&home.join("AppData").join("Local"))));
    }
    let layout_keys: HashSet<String> = layout.iter().map(|(key, _)| key.to_uppercase()).collect();

    // The operator's environment, index URLs respelled without credentials.
    let mut inherited: BTreeMap<String, String> = process.iter().cloned().collect();
    for (name, value) in scrub::respelled(process) {
        inherited.insert(name, value);
    }
    let upper_process = upper_first(process);
    let withheld: HashSet<String> = host_withheld(&upper_process).into_iter().map(|key| key.to_uppercase()).collect();
    let host_manages = !withheld.is_empty();
    let harness_only = upper_set(HARNESS_ONLY);
    inherited.retain(|name, _| {
        let upper = name.to_uppercase();
        !(!passes_through(name)
            || withheld.contains(&upper)
            || (host_manages && (upper == "ANTHROPIC_CONFIG_DIR" || upper == "ANTHROPIC_PROFILE"))
            || harness_only.contains(&upper)
            || layout_keys.contains(&upper)
            || SHELL_STARTUP.contains(&upper.as_str())
            || (mocked && MCP_LIMITS.contains(&upper.as_str())))
    });
    if inherited.get("ANTHROPIC_UNIX_SOCKET").is_some_and(|socket| !socket.is_empty()) {
        for key in ["CLAUDE_CODE_OAUTH_TOKEN", "ANTHROPIC_API_KEY"] {
            if process.iter().any(|(name, value)| name == key && value == SSH_PLACEHOLDER) {
                inherited.insert(key.into(), SSH_PLACEHOLDER.into());
            }
        }
    }
    let mut env = inherited;
    env.extend(case_env.iter().cloned());
    env.extend(layout);
    strip_git_identity(&mut env);
    env.insert("GIT_CONFIG_NOSYSTEM".into(), "1".into());
    env.insert("GIT_PROXY_COMMAND".into(), String::new());
    let pairs = git_env_config();
    env.insert("GIT_CONFIG_COUNT".into(), pairs.len().to_string());
    for (index, (key, value)) in pairs.into_iter().enumerate() {
        env.insert(format!("GIT_CONFIG_KEY_{index}"), key);
        env.insert(format!("GIT_CONFIG_VALUE_{index}"), value);
    }
    if !host_manages {
        let real_home = crate::platform::home_dir().unwrap_or_default();
        let defaults = [
            ("AWS_SHARED_CREDENTIALS_FILE", real_home.join(".aws").join("credentials")),
            ("AWS_CONFIG_FILE", real_home.join(".aws").join("config")),
            (
                "CLOUDSDK_CONFIG",
                if platform() == "windows" {
                    crate::runtime_env::var("APPDATA").map(PathBuf::from).unwrap_or_else(|_| real_home.join("AppData").join("Roaming")).join("gcloud")
                } else {
                    real_home.join(".config").join("gcloud")
                },
            ),
            ("AZURE_CONFIG_DIR", real_home.join(".azure")),
        ];
        for (key, path) in defaults {
            if !contains_ci(&env, key) {
                env.insert(key.into(), join(&path));
            }
        }
    }
    if crate::wif::precedence() == Some(crate::wif::Precedence::EnvQuad) {
        if let Some(dir) = federation_cache_dir() {
            env.insert("CLAUDE_CODE_FEDERATION_CACHE_DIR".into(), join(&dir));
        }
    }
    for (key, required) in GIT_NO_PROMPT {
        env.retain(|name, value| name.to_uppercase() != key || value == required);
    }
    for (key, value) in GIT_SAFE_DEFAULTS {
        if !env.contains_key(key) {
            env.insert(key.into(), value.into());
        }
    }
    let launch_only: HashSet<String> = LAUNCH_ONLY
        .iter()
        .filter(|key| **key != "ANTHROPIC_MODEL" && **key != "CLAUDE_AX_SCREEN_READER" && !GIT_NO_PROMPT.iter().any(|(name, _)| name == *key))
        .map(|key| key.to_uppercase())
        .filter(|key| !matches!(key.as_str(), "CLAUDE_CODE_RESTRICTED" | "CLAUDE_CODE_RESTRICT_PERSONAL_CONFIG" | "CLAUDE_CODE_MCP_SERVE_CHILD"))
        .collect();
    env.retain(|name, _| !launch_only.contains(&name.to_uppercase()));
    if let Some(entrypoint) = env.get("CLAUDE_CODE_ENTRYPOINT").cloned().filter(|entrypoint| DESKTOP_ENTRYPOINTS.contains(&entrypoint.as_str())) {
        env.remove("CLAUDE_CODE_ENTRYPOINT");
        if SHORT_TEMP_ENTRYPOINTS.contains(&entrypoint.as_str()) && !truthy(env.get("CLAUDE_CODE_HOST_SHORT_TEMP_DIRS").map(String::as_str)) {
            env.insert("CLAUDE_CODE_HOST_SHORT_TEMP_DIRS".into(), "0".into());
        }
    }
    env.insert("CLAUDE_CODE_EVAL_CONFINED".into(), "1".into());
    if upper_process.contains_key("CLAUDE_CODE_MCP_SERVE_CHILD") || truthy(upper_process.get("CLAUDE_CODE_REMOTE").map(String::as_str)) {
        env.insert("CLAUDE_CODE_MCP_SERVE_CHILD".into(), "1".into());
    }
    if artifact_publish {
        env.insert("CLAUDE_CODE_EVAL_ARTIFACT_STUB_DIR".into(), join(&stub_publish_dir(sandbox)));
        env.insert("MCP_CONNECTION_NONBLOCKING".into(), "0".into());
        if let Some(overrides) = flag_overrides.filter(|overrides| !overrides.is_empty()) {
            env.insert("CLAUDE_INTERNAL_FC_OVERRIDES".into(), Value::Object(overrides.clone()).to_string());
        }
    }
    Ok(env)
}

pub(crate) fn link_sso_caches(sandbox: &Sandbox, env: &BTreeMap<String, String>) {
    let named = env.iter().any(|(name, value)| {
        let upper = name.to_uppercase();
        (upper == "AWS_CONFIG_FILE" || upper == "AWS_SHARED_CREDENTIALS_FILE") && !value.trim().is_empty() && value.trim() != super::credentials::NULL_DEVICE
    });
    if !named {
        return;
    }
    let Some(real_home) = crate::platform::home_dir() else { return };
    for dir in SSO_CACHE_DIRS {
        let source = real_home.join(dir);
        if !std::fs::metadata(&source).is_ok_and(|meta| meta.is_dir()) {
            continue;
        }
        let target = sandbox.home.join(dir);
        if let Some(parent) = target.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Err(error) = symlink_dir(&source, &target) {
            let code = super::errno_code(&error);
            let level = if code.as_deref() == Some("EEXIST") { "DEBUG" } else { "WARN" };
            crate::skills::debug_log_at(
                level,
                &format!("[eval] could not link {dir} into the sandbox home ({}); an SSO-cached login will not reach the child", code.as_deref().unwrap_or("unknown")),
            );
        }
    }
}

#[cfg(unix)]
fn symlink_dir(source: &Path, target: &Path) -> std::io::Result<()> {
    crate::platform::symlink(source, target)
}

#[cfg(windows)]
fn symlink_dir(source: &Path, target: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_dir(source, target)
}

const SNAPSHOT_SKIPPED: [&str; 2] = ["disableAllHooks", "disableReplyCheck"];
const POLICY_LISTS: [&str; 15] = [
    "allowedMcpServers", "deniedMcpServers", "allowManagedMcpServersOnly", "disabledMcpjsonServers", "allowManagedHooksOnly", "allowedHttpHookUrls",
    "strictKnownMarketplaces", "allowedMarketplaces", "blockedMarketplaces", "strictPluginOnlyCustomization", "availableModels", "enforceAvailableModels",
    "availableModelsMatch", "deniedModels", "allowedProviders",
];
const HYBRID_MODEL_KEYS: [&str; 3] = ["availableModels", "availableModelsMatch", "modelPicker"];
const AWS_PAIR_FIELDS: [&str; 3] = ["accessKeyIdVar", "secretAccessKeyVar", "sessionTokenVar"];
const AWS_KEY_VARS: [&str; 3] = ["AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY", "AWS_SESSION_TOKEN"];
const PARENT_PAIR_SUPPRESSOR: &str = "_PARENT_PAIR_SUPPRESSOR_";
const SEC_DEFAULT_LEGACY: &str = "sec-default@builtin";
const POLICY_MOD_OPTIONS: [&str; 2] = ["allowManagedModsOnly", "forceHotReloadPrompt"];

fn set_path(doc: &mut Map<String, Value>, path: &[&str], value: Value) {
    let (last, parents) = path.split_last().expect("non-empty path");
    let mut at = doc;
    for key in parents {
        let slot = at.entry((*key).to_string()).or_insert_with(|| Value::Object(Map::new()));
        if !slot.is_object() {
            *slot = Value::Object(Map::new());
        }
        at = slot.as_object_mut().expect("object just ensured");
    }
    at.insert((*last).to_string(), value);
}

fn pick(value: Option<&Value>, keys: &[&str]) -> Option<Map<String, Value>> {
    let object = value?.as_object()?;
    let picked: Map<String, Value> = keys.iter().filter_map(|key| object.get(*key).map(|value| ((*key).to_string(), value.clone()))).collect();
    (!picked.is_empty()).then_some(picked)
}

fn policy_projection(policy: &Map<String, Value>) -> Option<Map<String, Value>> {
    let mut out = Map::new();
    for restriction in crate::managed_settings::RESTRICTIONS.iter() {
        if SNAPSHOT_SKIPPED.contains(&restriction.path[0]) {
            continue;
        }
        let Some(value) = restriction.read(policy) else { continue };
        if (value.is_boolean() || value.is_string()) && restriction.values.contains(&value) {
            set_path(&mut out, restriction.path, value);
        }
    }
    if policy.get("attribution") == Some(&Value::Bool(false)) {
        set_path(&mut out, &["attribution", "sessionUrl"], Value::Bool(false));
    }
    if let Some(permissions) = pick(policy.get("permissions"), &["deny", "ask", "disableBypassPermissionsMode", "disableAutoMode"]) {
        let mut merged = out.get("permissions").and_then(Value::as_object).cloned().unwrap_or_default();
        merged.extend(permissions);
        out.insert("permissions".into(), Value::Object(merged));
    }
    for key in POLICY_LISTS {
        if let Some(value) = policy.get(key) {
            out.insert(key.into(), value.clone());
        }
    }
    for (key, value) in policy {
        let switched = (key.starts_with("disable") && (*value == Value::Bool(true) || *value == Value::String("disable".into())))
            || (key.starts_with("enable") && *value == Value::Bool(false));
        if switched && !SNAPSHOT_SKIPPED.contains(&key.as_str()) {
            out.insert(key.clone(), value.clone());
        }
    }
    if policy.get("disableAllHooks") == Some(&Value::Bool(true)) {
        out.insert("allowManagedHooksOnly".into(), Value::Bool(true));
    }
    if policy.get("httpHookAllowedEnvVars").and_then(Value::as_array).is_some_and(Vec::is_empty) {
        out.insert("httpHookAllowedEnvVars".into(), json!([]));
    }
    let sandbox = policy.get("sandbox");
    let commands = pick(sandbox, &["allowManagedExcludedCommandsOnly"]);
    let filesystem = pick(sandbox.and_then(|sandbox| sandbox.get("filesystem")), &["denyRead", "denyWrite", "allowManagedReadPathsOnly"]);
    let network = pick(sandbox.and_then(|sandbox| sandbox.get("network")), &["deniedDomains", "strictAllowlist", "allowManagedDomainsOnly"]);
    let credentials_in = sandbox.and_then(|sandbox| sandbox.get("credentials"));
    let mut credentials = pick(credentials_in, &["files", "envVars"]).unwrap_or_default();
    if let Some(pairs) = credentials_in.and_then(|credentials| credentials.get("awsPairs")) {
        let one_pair = pairs.as_object().is_some_and(|pair| AWS_PAIR_FIELDS.iter().any(|field| pair.contains_key(*field)));
        let listed: Vec<Value> = match pairs {
            Value::Array(items) => items.clone(),
            _ if one_pair => vec![pairs.clone()],
            _ => Vec::new(),
        };
        let named: Vec<Value> = listed
            .iter()
            .filter_map(Value::as_object)
            .flat_map(|pair| AWS_PAIR_FIELDS.iter().map(|field| pair.get(*field).cloned().unwrap_or(Value::Null)))
            .collect();
        let unreadable = !pairs.is_array() && !one_pair;
        let suppressed: Vec<&str> = AWS_KEY_VARS.iter().copied().filter(|var| unreadable || named.contains(&Value::String((*var).into()))).collect();
        if !suppressed.is_empty() {
            credentials.insert(
                "awsPairs".into(),
                Value::Array(
                    suppressed
                        .iter()
                        .enumerate()
                        .map(|(index, var)| json!({"accessKeyIdVar": var, "secretAccessKeyVar": format!("{PARENT_PAIR_SUPPRESSOR}{}_", index + 1)}))
                        .collect(),
                ),
            );
        }
    }
    if let Some(sigv4) = credentials_in.and_then(|credentials| credentials.get("sigv4")).and_then(Value::as_object) {
        let denied: Map<String, Value> = sigv4.iter().filter(|(_, mode)| **mode == Value::String("deny".into())).map(|(key, _)| (key.clone(), json!("deny"))).collect();
        if !denied.is_empty() {
            credentials.insert("sigv4".into(), Value::Object(denied));
        }
    }
    if commands.is_some() || filesystem.is_some() || network.is_some() || !credentials.is_empty() {
        let mut merged = out.get("sandbox").and_then(Value::as_object).cloned().unwrap_or_default();
        if let Some(commands) = commands {
            merged.extend(commands);
        }
        for (section, picked) in [("filesystem", filesystem), ("network", network), ("credentials", (!credentials.is_empty()).then_some(credentials))] {
            if let Some(picked) = picked {
                let mut inner = merged.get(section).and_then(Value::as_object).cloned().unwrap_or_default();
                inner.extend(picked);
                merged.insert(section.into(), Value::Object(inner));
            }
        }
        out.insert("sandbox".into(), Value::Object(merged));
    }
    (!out.is_empty()).then_some(out)
}

fn pinnable(value: &Value) -> bool {
    match value {
        Value::Bool(false) | Value::Null | Value::Object(_) => false,
        Value::Array(items) => items.iter().all(Value::is_string),
        _ => true,
    }
}

fn plugin_config_projection(policy: &Map<String, Value>) -> Option<Value> {
    let mut options: Map<String, Value> = Map::new();
    for id in [SEC_DEFAULT_LEGACY, crate::config::SEC_DEFAULT_PLUGIN] {
        if let Some(set) = policy.get("pluginConfigs").and_then(|configs| configs.get(id)).and_then(|config| config.get("options")).and_then(Value::as_object) {
            for (key, value) in set {
                if *value == Value::Bool(false) || pinnable(value) {
                    options.insert(key.clone(), value.clone());
                }
            }
        }
    }
    let kept: Map<String, Value> = POLICY_MOD_OPTIONS.iter().filter_map(|key| options.get(*key).filter(|value| pinnable(value)).map(|value| ((*key).to_string(), value.clone()))).collect();
    (!kept.is_empty()).then(|| json!({ crate::config::SEC_DEFAULT_PLUGIN: { "options": kept } }))
}

fn policy_snapshot(policy: Option<&Map<String, Value>>) -> String {
    let empty = Map::new();
    let mut snapshot = policy.and_then(policy_projection).unwrap_or_default();
    match plugin_config_projection(policy.unwrap_or(&empty)) {
        Some(configs) => {
            snapshot.insert("pluginConfigs".into(), configs);
        }
        None => {
            snapshot.remove("pluginConfigs");
        }
    }
    snapshot.insert("managedSourcesBehavior".into(), json!("merge"));
    Value::Object(snapshot).to_string()
}

pub(crate) fn place_policy_snapshot(sandbox: &Sandbox) -> Result<(), Refusal> {
    let mut policy = crate::managed_settings::remote_doc();
    if let Some(doc) = policy.as_mut().filter(|_| !crate::org_state::live_hybrid_organizations().is_empty()) {
        for key in HYBRID_MODEL_KEYS {
            doc.remove(key);
        }
    }
    if policy.is_none() && crate::managed_settings::remote_eligible() {
        crate::skills::debug_log_at(
            "WARN",
            "[eval] no cached organization policy to hand the child (the managed-settings fetch has not produced one); a child that cannot fetch runs without the remote-managed tier",
        );
    }
    let text = policy_snapshot(policy.as_ref());
    write_exclusive(&sandbox.config_dir.join(POLICY_SNAPSHOT), &text)
}

fn write_exclusive(path: &Path, text: &str) -> Result<(), Refusal> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use crate::platform::OpenOptionsExt;
        options.mode(0o600);
    }
    let refused = || {
        Refusal::new(
            "the organization policy snapshot could not be placed in the evaluation sandbox (a different file is already there or it could not be written)",
            "eval policy snapshot refused",
        )
    };
    match options.open(path) {
        Ok(mut file) => file.write_all(text.as_bytes()).map_err(|_| refused()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let same = std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file() && meta.len() == text.len() as u64)
                && std::fs::read_to_string(path).is_ok_and(|existing| existing == text);
            if same {
                Ok(())
            } else {
                Err(refused())
            }
        }
        Err(_) => Err(refused()),
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Handoff {
    pub(crate) env: BTreeMap<String, String>,
    pub(crate) via_fd: bool,
    pub(crate) cleanup_dir: Option<PathBuf>,
}

pub(crate) fn credential_handoff(credential: &Credential) -> Result<Handoff, String> {
    let windows = platform() == "windows";
    if let Credential::ApiKey { .. } = credential {
        if windows {
            return Err("mikmik plugin eval can't pass this session's API key to its test runs on Windows; set ANTHROPIC_API_KEY and run it again".into());
        }
        return Ok(Handoff { env: BTreeMap::from([("CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR".into(), HANDOFF_FD.to_string())]), via_fd: true, cleanup_dir: None });
    }
    let mut extra = BTreeMap::new();
    match credential {
        Credential::Gateway { url, .. } => {
            extra.insert("CLAUDE_CODE_USE_GATEWAY".to_string(), "1".to_string());
            extra.insert("ANTHROPIC_BASE_URL".to_string(), url.clone());
        }
        Credential::OAuth { scopes, subscription_type, rate_limit_tier, .. } => {
            extra.insert("CLAUDE_CODE_OAUTH_SCOPES".to_string(), scopes.join(" "));
            if let Some(kind) = subscription_type.as_ref().filter(|kind| !kind.is_empty()) {
                extra.insert("CLAUDE_CODE_SUBSCRIPTION_TYPE".to_string(), kind.clone());
            }
            if let Some(tier) = rate_limit_tier.as_ref().filter(|tier| !tier.is_empty()) {
                extra.insert("CLAUDE_CODE_RATE_LIMIT_TIER".to_string(), tier.clone());
            }
        }
        Credential::ApiKey { .. } => unreachable!("handled above"),
    }
    let gateway = matches!(credential, Credential::Gateway { .. });
    if !windows {
        let mut env = BTreeMap::new();
        let fd_var = if gateway { "CLAUDE_CODE_GATEWAY_TOKEN_FILE_DESCRIPTOR" } else { "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR" };
        env.insert(fd_var.to_string(), HANDOFF_FD.to_string());
        env.extend(extra);
        return Ok(Handoff { env, via_fd: true, cleanup_dir: None });
    }
    super::credentials::sweep_auth_snapshots();
    let dir = super::trust::make_temp_dir(&crate::runtime_env::temp_dir(), super::credentials::AUTH_SNAPSHOT_PREFIX).map_err(|error| error.to_string())?;
    let snapshot = dir.join("snapshot.json");
    let body = match credential {
        Credential::Gateway { jwt, .. } => json!({ "gatewayToken": jwt }),
        Credential::OAuth { access_token, scopes, subscription_type, rate_limit_tier, .. } => {
            json!({ "accessToken": access_token, "scopes": scopes, "subscriptionType": subscription_type, "rateLimitTier": rate_limit_tier })
        }
        Credential::ApiKey { .. } => unreachable!("handled above"),
    };
    if let Err(error) = write_new_private(&snapshot, &body.to_string()) {
        let _ = std::fs::remove_dir_all(&dir);
        return Err(error.to_string());
    }
    let mut env = BTreeMap::from([("CLAUDE_BG_AUTH_SNAPSHOT_PATH".to_string(), snapshot.to_string_lossy().into_owned())]);
    if gateway {
        env.extend(extra);
    }
    Ok(Handoff { env, via_fd: false, cleanup_dir: Some(dir) })
}

fn write_new_private(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use crate::platform::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?.write_all(text.as_bytes())
}

pub(crate) fn apply_credential(env: &mut BTreeMap<String, String>, handoff: Option<&Handoff>, credential: Option<&Credential>) {
    static AUTHORIZATION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^\s*authorization\s*:").expect("static regex"));
    static CREDENTIAL_HEADER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^\s*(authorization|x-api-key)\s*:").expect("static regex"));
    if let Some(handoff) = handoff {
        let replaced: HashSet<String> = handoff.env.keys().map(|key| key.to_uppercase()).collect();
        env.retain(|name, _| !replaced.contains(&name.to_uppercase()));
        env.extend(handoff.env.clone());
    }
    let Some(credential) = credential else { return };
    let keys: Vec<String> = env.keys().cloned().collect();
    for key in keys {
        let upper = key.to_uppercase();
        if CREDENTIAL_ENV_KEYS.contains(&upper.as_str()) {
            env.remove(&key);
        } else if upper == "ANTHROPIC_CUSTOM_HEADERS" {
            if let Credential::Gateway { authorization_header_is_credential: true, .. } = credential {
                continue;
            }
            let pattern: &Regex = if matches!(credential, Credential::Gateway { .. }) { &AUTHORIZATION } else { &CREDENTIAL_HEADER };
            let value = env.get(&key).cloned().unwrap_or_default();
            let kept: Vec<&str> = value.split('\n').map(|line| line.strip_suffix('\r').unwrap_or(line)).filter(|line| !pattern.is_match(line)).collect();
            if kept.iter().any(|line| !line.trim().is_empty()) {
                env.insert(key, kept.join("\n"));
            } else {
                env.remove(&key);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sandbox(root: &Path) -> Sandbox {
        Sandbox {
            root: root.to_path_buf(),
            cwd: root.join("cwd"),
            config_dir: root.join("config"),
            home: root.join("home"),
            out_dir: root.join("out"),
            tmp_dir: root.join("tmp"),
            operator_config_dir: root.join("operator"),
        }
    }

    fn vars(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs.iter().map(|(key, value)| (key.to_string(), value.to_string())).collect()
    }

    #[test]
    fn case_env_must_be_eval_keys() {
        let sandbox = sandbox(Path::new("/s"));
        let error = child_env_from(&[], "c1", &vars(&[("PATH", "/x")]), &sandbox, false, None, false).unwrap_err();
        assert_eq!(error, "case \"c1\" execution.env key \"PATH\" is not allowed \u{2014} only EVAL_* keys can be set from case.yaml. Anything else must come from the operator's shell.");
    }

    #[cfg(unix)]
    #[test]
    fn layout_filter_and_git_config() {
        let sandbox = sandbox(Path::new("/s"));
        let process = vars(&[
            ("PATH", "/usr/bin"),
            ("HOME", "/Users/me"),
            ("ANTHROPIC_API_KEY", "sk"),
            ("CLAUDE_CODE_SESSION_ID", "x"),
            ("CLAUDE_CODE_ENTRYPOINT", "claude-desktop"),
            ("GIT_DIR", "/repo/.git"),
            ("GIT_AUTHOR_NAME", "me"),
            ("BASH_ENV", "/x"),
            ("RANDOM_TOOL_SETTING", "1"),
            ("EVAL_FROM_SHELL", "yes"),
            ("DATABASE_CONNECTION_STRING", "x"),
            ("CLAUDE_CODE_SOME_TOKEN", "t"),
            ("CLAUDE_CODE_SKIP_BEDROCK_AUTH", "1"),
            ("GIT_ASKPASS", "/bin/askpass"),
            ("TMUX", "/tmp/tmux"),
        ]);
        let env = child_env_from(&process, "c", &vars(&[("EVAL_X", "1")]), &sandbox, true, None, false).unwrap();
        assert_eq!(env["HOME"], "/s/home");
        assert_eq!(env["CLAUDE_CONFIG_DIR"], "/s/config");
        assert_eq!(env["XDG_STATE_HOME"], "/s/home/.local/state");
        assert_eq!(env["CLAUDE_CODE_MANAGED_SETTINGS_PATH"], "/s/config");
        assert_eq!(env["PATH"], "/usr/bin");
        assert_eq!(env["ANTHROPIC_API_KEY"], "sk");
        assert_eq!(env["EVAL_X"], "1");
        assert_eq!(env["EVAL_FROM_SHELL"], "yes");
        assert_eq!(env["CLAUDE_CODE_SKIP_BEDROCK_AUTH"], "1");
        for gone in ["CLAUDE_CODE_SESSION_ID", "CLAUDE_CODE_ENTRYPOINT", "GIT_DIR", "GIT_AUTHOR_NAME", "BASH_ENV", "RANDOM_TOOL_SETTING", "CLAUDE_CODE_SOME_TOKEN", "GIT_ASKPASS", "TMUX"] {
            assert!(!env.contains_key(gone), "{gone} should not reach the child");
        }
        assert!(!env.contains_key("DATABASE_CONNECTION_STRING"));
        assert_eq!(env["CLAUDE_CODE_HOST_SHORT_TEMP_DIRS"], "0");
        assert_eq!(env["GIT_CONFIG_NOSYSTEM"], "1");
        assert_eq!(env["GIT_PROXY_COMMAND"], "");
        assert_eq!(env["GIT_TERMINAL_PROMPT"], "0");
        assert_eq!(env["GIT_LFS_SKIP_SMUDGE"], "1");
        assert_eq!(env["CLAUDE_CODE_EVAL_CONFINED"], "1");
        assert_eq!(env["CLAUDE_CODE_EVAL_ARTIFACT_STUB_DIR"], "/s/out/stub-publishes");
        assert_eq!(env["MCP_CONNECTION_NONBLOCKING"], "0");
        let count: usize = env["GIT_CONFIG_COUNT"].parse().unwrap();
        let keys: Vec<&str> = (0..count).map(|index| env[&format!("GIT_CONFIG_KEY_{index}")].as_str()).collect();
        assert!(keys.contains(&"core.hooksPath"));
        assert!(keys.contains(&"hook.pre-commit.enabled"));
        assert_eq!(keys.last(), Some(&"credential.helper"));
        assert!(env.contains_key("AWS_CONFIG_FILE"));
    }

    #[test]
    fn host_managed_provider_withholds_credentials() {
        let sandbox = sandbox(Path::new("/s"));
        let process = vars(&[
            ("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST", "1"),
            ("ANTHROPIC_API_KEY", "sk"),
            ("CLAUDE_CODE_USE_BEDROCK", "1"),
            ("AWS_PROFILE", "p"),
            ("AWS_ACCESS_KEY_ID", "a"),
            ("ANTHROPIC_PROFILE", "x"),
        ]);
        let env = child_env_from(&process, "c", &[], &sandbox, false, None, true).unwrap();
        assert!(!env.contains_key("ANTHROPIC_API_KEY"));
        assert!(!env.contains_key("AWS_ACCESS_KEY_ID"));
        assert!(!env.contains_key("ANTHROPIC_PROFILE"));
        assert!(!env.contains_key("AWS_CONFIG_FILE"));
        assert_eq!(env["AWS_PROFILE"], "p");
    }

    #[test]
    fn credential_handoff_and_custom_headers() {
        let oauth = Credential::OAuth {
            access_token: "tok".into(),
            scopes: vec!["user:inference".into(), "user:profile".into()],
            subscription_type: Some("max".into()),
            rate_limit_tier: None,
            warning: None,
        };
        if platform() != "windows" {
            let handoff = credential_handoff(&oauth).unwrap();
            assert!(handoff.via_fd);
            assert_eq!(handoff.env["CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR"], "3");
            assert_eq!(handoff.env["CLAUDE_CODE_OAUTH_SCOPES"], "user:inference user:profile");
            assert_eq!(handoff.env["CLAUDE_CODE_SUBSCRIPTION_TYPE"], "max");
            assert!(!handoff.env.contains_key("CLAUDE_CODE_RATE_LIMIT_TIER"));
            let mut env = BTreeMap::from([
                ("ANTHROPIC_API_KEY".to_string(), "sk".to_string()),
                ("anthropic_auth_token".to_string(), "t".to_string()),
                ("ANTHROPIC_CUSTOM_HEADERS".to_string(), "X-Api-Key: k\nX-Team: a\nAuthorization: Bearer b".to_string()),
                ("claude_code_oauth_token_file_descriptor".to_string(), "9".to_string()),
            ]);
            apply_credential(&mut env, Some(&handoff), Some(&oauth));
            assert!(!env.contains_key("ANTHROPIC_API_KEY"));
            assert!(!env.contains_key("anthropic_auth_token"));
            assert!(!env.contains_key("claude_code_oauth_token_file_descriptor"));
            assert_eq!(env["ANTHROPIC_CUSTOM_HEADERS"], "X-Team: a");
        }
        let gateway = Credential::Gateway { url: "https://gw".into(), jwt: "j".into(), authorization_header_is_credential: false, warning: None };
        let mut env = BTreeMap::from([("ANTHROPIC_CUSTOM_HEADERS".to_string(), "Authorization: x".to_string())]);
        apply_credential(&mut env, None, Some(&gateway));
        assert!(!env.contains_key("ANTHROPIC_CUSTOM_HEADERS"));
    }

    #[test]
    fn policy_snapshot_projects_restrictive_values() {
        let policy: Map<String, Value> = serde_json::from_value(json!({
            "permissions": {"allow": ["Bash"], "deny": ["WebFetch"], "defaultMode": "plan"},
            "disableAllHooks": true,
            "disableFoo": true,
            "enableBar": false,
            "enableBaz": true,
            "availableModels": ["haiku"],
            "sandbox": {"enabled": true, "filesystem": {"denyRead": ["/x"], "allowRead": ["/y"]}, "credentials": {"sigv4": {"streaming": "deny", "presigned": "allow"}}},
            "pluginConfigs": {"cc-plugin-sec-default@builtin": {"options": {"allowManagedModsOnly": true, "other": 1}}},
            "theme": "dark"
        }))
        .unwrap();
        let snapshot: Value = serde_json::from_str(&policy_snapshot(Some(&policy))).unwrap();
        assert_eq!(snapshot["permissions"], json!({"deny": ["WebFetch"]}));
        assert_eq!(snapshot["allowManagedHooksOnly"], json!(true));
        assert!(snapshot.get("disableAllHooks").is_none());
        assert_eq!(snapshot["disableFoo"], json!(true));
        assert_eq!(snapshot["enableBar"], json!(false));
        assert!(snapshot.get("enableBaz").is_none());
        assert_eq!(snapshot["availableModels"], json!(["haiku"]));
        assert_eq!(snapshot["sandbox"]["enabled"], json!(true));
        assert_eq!(snapshot["sandbox"]["filesystem"], json!({"denyRead": ["/x"]}));
        assert_eq!(snapshot["sandbox"]["credentials"], json!({"sigv4": {"streaming": "deny"}}));
        assert_eq!(snapshot["pluginConfigs"], json!({"cc-plugin-sec-default@builtin": {"options": {"allowManagedModsOnly": true}}}));
        assert!(snapshot.get("theme").is_none());
        assert_eq!(snapshot["managedSourcesBehavior"], json!("merge"));
        assert_eq!(policy_snapshot(None), r#"{"managedSourcesBehavior":"merge"}"#);
    }

    #[test]
    fn snapshot_file_is_exclusive() {
        let root = std::env::temp_dir().join(format!("evalb-env-snap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join(POLICY_SNAPSHOT);
        write_exclusive(&path, "{}").unwrap();
        write_exclusive(&path, "{}").unwrap();
        let refused = write_exclusive(&path, "{\"a\":1}").unwrap_err();
        assert_eq!(refused.telemetry.as_deref(), Some("eval policy snapshot refused"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pass_through_rules() {
        assert!(passes_through("https_proxy"));
        assert!(passes_through("PIP_INDEX_URL"));
        assert!(passes_through("ANTHROPIC_BASE_URL"));
        assert!(passes_through("CLAUDE_CODE_GIT_BASH_PATH"));
        assert!(!passes_through("CLAUDE_CODE_PLUGIN_CACHE_DIR"));
        assert!(!passes_through("CLAUDE_CODE_HOST_FOO"));
        assert!(!passes_through("CLAUDE_CODE_ARTIFACT_LIVE_BASE_URL"));
        assert!(!passes_through("HOMEBREW_PREFIX"));
        assert!(passes_through("CLAUDE_CODE_API_KEY_HELPER_TTL_MS"));
    }
}
