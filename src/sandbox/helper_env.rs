use std::ffi::OsString;

const NEVER_PASSED: &[&str] = &[
    "CLAUDE_CODE_OAUTH_TOKEN", "CLAUDE_CODE_SESSIONS_OAUTH_TOKEN", "CLAUDE_CODE_MARL_SORREL", "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
    "CLAUDE_CODE_GATEWAY_TOKEN_FILE_DESCRIPTOR", "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR", "CLAUDE_CODE_WEBSOCKET_AUTH_FILE_DESCRIPTOR", "CCR_AGENT_PROXY_TOKEN_FILE_DESCRIPTOR",
    "CLAUDE_CODE_ARTIFACTS_API_TOKEN", "CLAUDE_CODE_SLACK_TAG_TOKEN", "CLAUDE_CODE_HFI_BEARER_TOKEN", "CLAUDE_BRIDGE_OAUTH_TOKEN",
    "CLAUDE_TRUSTED_DEVICE_TOKEN", "AGENT_PROXY_AUTH_TOKEN", "CLAUDE_CODE_MCP_SERVE_AUTH_TOKEN", "CLAUDE_BG_AUTH_SNAPSHOT_PATH",
    "CLAUDE_BG_SOCKET_TOKENS_PATH", "CLAUDE_BG_RV_AUTH", "CLAUDE_BG_PTY_AUTH", "CLAUDE_BG_CLAIM_AUTH", "MIKMIK_RELAY_TOKEN",
    "ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_CUSTOM_HEADERS", "CLAUDE_CODE_RUNNER_MODEL_SOCKET",
    "CLAUDE_CODE_OAUTH_REFRESH_TOKEN", "CLAUDE_CODE_MEMORY_API_TOKEN", "ANTHROPIC_FOUNDRY_API_KEY", "ANTHROPIC_FOUNDRY_AUTH_TOKEN",
    "ANTHROPIC_AWS_API_KEY", "ANTHROPIC_IDENTITY_TOKEN", "ANTHROPIC_IDENTITY_TOKEN_FILE", "ALL_INPUTS",
    "AWS_BEARER_TOKEN_BEDROCK", "CLAUDE_CODE_HOST_CREDS_FILE",
];

const STARTED_HELPER_NEVER_GETS: &[&str] = &[
    "CLAUDE_CODE_SESSION_ACCESS_TOKEN", "CLAUDE_CODE_CLIENT_KEY_PASSPHRASE", "CLAUDE_CODE_OAUTH_REFRESH_TOKEN", "CLAUDE_SESSION_INGRESS_TOKEN_FILE",
    "CLAUDE_CODE_HOST_CREDS_FILE", "CLAUDE_CODE_MESSAGING_TOKEN", "MCP_CLIENT_SECRET", "MCP_XAA_IDP_CLIENT_SECRET",
    "ENVIRONMENT_SERVICE_KEY", "SELF_HOSTED_RUNNER_POOL_SECRET", "SELF_HOSTED_RUNNER_ENVIRONMENT_SECRET",
];

const ARTIFACT_AND_MEMORY: &[&str] = &[
    "CLAUDE_CODE_ARTIFACTS_API_BASE_URL", "CLAUDE_CODE_ARTIFACTS_API_TOKEN", "CLAUDE_CODE_ARTIFACT_ASSET_BASE_URL",
    "CLAUDE_CODE_ARTIFACT_LIVE_BASE_URL", "CLAUDE_CODE_ARTIFACT_SYNC_BASE_URL", "CLAUDE_CODE_ARTIFACT_VIEWER_BASE_URL",
    "CLAUDE_CODE_MEMORY_API_BASE_URL", "CLAUDE_CODE_MEMORY_API_TOKEN",
];

const GIT_VARIABLES: &[&str] = &[
    "GIT_ADVICE", "GIT_ALLOC_LIMIT", "GIT_ALLOW_PROTOCOL", "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_ASKPASS",
    "GIT_ATTR_GLOBAL", "GIT_ATTR_NOSYSTEM", "GIT_ATTR_SOURCE", "GIT_ATTR_SYSTEM", "GIT_AUTHOR_DATE",
    "GIT_AUTHOR_EMAIL", "GIT_AUTHOR_NAME", "GIT_CEILING_DIRECTORIES", "GIT_COMMITTER_DATE", "GIT_COMMITTER_EMAIL",
    "GIT_COMMITTER_NAME", "GIT_COMMIT_GRAPH_PARANOIA", "GIT_COMMON_DIR", "GIT_CONFIG", "GIT_CONFIG_COUNT",
    "GIT_CONFIG_GLOBAL", "GIT_CONFIG_NOSYSTEM", "GIT_CONFIG_PARAMETERS", "GIT_CONFIG_SYSTEM", "GIT_DEFAULT_HASH",
    "GIT_DEFAULT_REF_FORMAT", "GIT_DIFF_OPTS", "GIT_DIR", "GIT_DISCOVERY_ACROSS_FILESYSTEM", "GIT_EDITOR",
    "GIT_EXEC_PATH", "GIT_EXTERNAL_DIFF", "GIT_EXTERNAL_DIFF_TRUST_EXIT_CODE", "GIT_FLUSH", "GIT_GLOB_PATHSPECS",
    "GIT_GRAFT_FILE", "GIT_HTTP_EXPORT_ALL", "GIT_HTTP_KEEPALIVE_COUNT", "GIT_HTTP_KEEPALIVE_IDLE", "GIT_HTTP_KEEPALIVE_INTERVAL",
    "GIT_HTTP_LOW_SPEED_LIMIT", "GIT_HTTP_LOW_SPEED_TIME", "GIT_HTTP_MAX_REQUESTS", "GIT_HTTP_MAX_REQUEST_BUFFER", "GIT_HTTP_MAX_RETRIES",
    "GIT_HTTP_MAX_RETRY_TIME", "GIT_HTTP_PROXY_AUTHMETHOD", "GIT_HTTP_RETRY_AFTER", "GIT_HTTP_USER_AGENT", "GIT_ICASE_PATHSPECS",
    "GIT_IMPLICIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_INDEX_VERSION", "GIT_LFS_SKIP_SMUDGE", "GIT_LITERAL_PATHSPECS",
    "GIT_MERGE_AUTOEDIT", "GIT_MERGE_VERBOSITY", "GIT_MMAP_LIMIT", "GIT_NAMESPACE", "GIT_NOGLOB_PATHSPECS",
    "GIT_NOTES_DISPLAY_REF", "GIT_NOTES_REF", "GIT_NOTES_REWRITE_MODE", "GIT_NOTES_REWRITE_REF", "GIT_NO_LAZY_FETCH",
    "GIT_NO_REPLACE_OBJECTS", "GIT_OBJECT_DIRECTORY", "GIT_OPTIONAL_LOCKS", "GIT_PAGER", "GIT_PAGER_IN_USE",
    "GIT_PRINT_SHA1_ELLIPSIS", "GIT_PROGRESS_DELAY", "GIT_PROTOCOL", "GIT_PROTOCOL_FROM_USER", "GIT_PROXY_COMMAND",
    "GIT_PROXY_SSL_CAINFO", "GIT_PROXY_SSL_CERT", "GIT_PROXY_SSL_CERT_PASSWORD_PROTECTED", "GIT_PROXY_SSL_KEY", "GIT_QUARANTINE_PATH",
    "GIT_REDIRECT_STDERR", "GIT_REDIRECT_STDIN", "GIT_REDIRECT_STDOUT", "GIT_REFERENCE_BACKEND", "GIT_REFLOG_ACTION",
    "GIT_REF_PARANOIA", "GIT_REPLACE_REF_BASE", "GIT_SEQUENCE_EDITOR", "GIT_SHALLOW_FILE", "GIT_SSH",
    "GIT_SSH_COMMAND", "GIT_SSH_VARIANT", "GIT_SSL_CAINFO", "GIT_SSL_CAPATH", "GIT_SSL_CERT",
    "GIT_SSL_CERT_PASSWORD_PROTECTED", "GIT_SSL_CERT_TYPE", "GIT_SSL_CIPHER_LIST", "GIT_SSL_KEY", "GIT_SSL_KEY_TYPE",
    "GIT_SSL_NO_VERIFY", "GIT_SSL_VERSION", "GIT_TEMPLATE_DIR", "GIT_TERMINAL_PROMPT", "GIT_TEST_COMMIT_GRAPH",
    "GIT_TEST_MULTI_PACK_INDEX", "GIT_TEST_SPARSE_INDEX", "GIT_TEST_SPLIT_INDEX", "GIT_TRACE2_REDACT", "GIT_TRACE_REFS",
    "GIT_USER_AGENT", "GIT_WORK_TREE",
];

const NOT_A_CREDENTIAL: &[&str] = &[
    "ANTHROPIC_UNIX_SOCKET", "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST", "CLAUDE_CODE_HOST_AUTH_ENV_VAR",
    "CLAUDE_CODE_USE_BEDROCK", "CLAUDE_CODE_USE_VERTEX", "CLAUDE_CODE_USE_FOUNDRY", "CLAUDE_CODE_USE_ANTHROPIC_AWS",
    "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD", "CLAUDE_CODE_USE_MANTLE", "CLAUDE_CODE_USE_GATEWAY", "ANTHROPIC_FOUNDRY_RESOURCE",
    "ANTHROPIC_VERTEX_PROJECT_ID", "ANTHROPIC_AWS_WORKSPACE_ID", "ANTHROPIC_GOOGLE_CLOUD_PROJECT", "ANTHROPIC_GOOGLE_CLOUD_LOCATION",
    "ANTHROPIC_GOOGLE_CLOUD_WORKSPACE_ID", "CLOUD_ML_REGION",
];

const HOST_HELD: &[&str] = &[
    "ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN", "CLAUDE_CODE_OAUTH_TOKEN", "AWS_BEARER_TOKEN_BEDROCK",
    "ANTHROPIC_FOUNDRY_API_KEY", "ANTHROPIC_FOUNDRY_AUTH_TOKEN", "ANTHROPIC_AWS_API_KEY", "ANTHROPIC_CUSTOM_HEADERS",
];

const AWS_KEYS: &[&str] = &["AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY", "AWS_SESSION_TOKEN"];

const CLOUD_IDENTITY: &[&str] = &[
    "AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY", "AWS_SESSION_TOKEN", "AWS_PROFILE", "AWS_CONFIG_FILE",
    "AWS_SHARED_CREDENTIALS_FILE", "GOOGLE_APPLICATION_CREDENTIALS", "GOOGLE_CLOUD_PROJECT",
];

fn canonical(name: &str) -> String {
    name.to_uppercase().replace('-', "_")
}

fn truthy(value: Option<&str>) -> bool {
    value.is_some_and(|value| matches!(value.trim().to_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

fn git_variable(name: &str) -> bool {
    let name = if cfg!(windows) { name.to_uppercase() } else { name.to_string() };
    if GIT_VARIABLES.contains(&name.as_str()) {
        return true;
    }
    name == name.to_uppercase()
        && ["GIT_CONFIG_KEY_", "GIT_CONFIG_VALUE_"]
            .iter()
            .any(|prefix| name.to_uppercase().strip_prefix(prefix).is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())))
}

fn host_auth_var(named: Option<&str>) -> Option<&str> {
    named.filter(|name| !name.is_empty() && !NOT_A_CREDENTIAL.contains(name))
}

fn host_managed(env: &[(String, String)]) -> Vec<String> {
    let get = |name: &str| env.iter().find(|(key, _)| key == name).map(|(_, value)| value.as_str());
    if !truthy(get("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST")) {
        return Vec::new();
    }
    let aws_route = ["CLAUDE_CODE_USE_BEDROCK", "CLAUDE_CODE_USE_ANTHROPIC_AWS", "CLAUDE_CODE_USE_MANTLE"].iter().any(|name| truthy(get(name)));
    let set = |name: &str| get(name).is_some_and(|value| !value.is_empty());
    let host_credential = set("CLAUDE_CODE_HOST_AUTH_ENV_VAR")
        || ["AWS_BEARER_TOKEN_BEDROCK", "ANTHROPIC_AWS_API_KEY", "AWS_PROFILE", "AWS_CONFIG_FILE", "AWS_SHARED_CREDENTIALS_FILE"].iter().any(|name| set(name));
    let mut names: Vec<String> = HOST_HELD.iter().map(|name| (*name).to_string()).collect();
    if aws_route && host_credential {
        names.extend(AWS_KEYS.iter().map(|name| (*name).to_string()));
    }
    names.extend(CLOUD_IDENTITY.iter().filter(|name| get(name) == Some("")).map(|name| (*name).to_string()));
    names.extend(host_auth_var(get("CLAUDE_CODE_HOST_AUTH_ENV_VAR")).map(str::to_string));
    names.extend(["CLAUDE_CODE_HOST_CREDS_FILE", "CLAUDE_CODE_LAUNCHER_RUNS_API_KEY_HELPER"].map(str::to_string));
    names
}

const HOOKS_STILL_LOSE: &[&str] = NEVER_PASSED.split_at(21).0;

const STARTS_NO_HELPER: &[&str] = &[
    "cat-file", "check-attr", "check-ignore", "config", "diff", "diff-files", "diff-index", "diff-tree", "for-each-ref", "grep", "hash-object",
    "log", "ls-files", "ls-tree", "merge-base", "reflog", "rev-list", "rev-parse", "show", "show-ref", "status", "symbolic-ref",
];

const TAKES_A_VALUE: &[&str] = &["-C", "--git-dir", "--work-tree", "--namespace", "--super-prefix", "--config-env", "--attr-source", "--exec-path"];

const LAZY_FETCH: &[&str] = &["GIT_NO_LAZY_FETCH", "GIT_LFS_SKIP_SMUDGE"];

fn is_git(program: &std::ffi::OsStr) -> bool {
    let name = std::path::Path::new(program).file_name().map(|name| name.to_string_lossy().to_lowercase()).unwrap_or_default();
    matches!(name.as_str(), "git" | "git.exe" | "git.cmd" | "git.bat" | "git.com")
}

fn lookup<'a>(env: &'a [(String, String)], name: &str) -> Option<&'a str> {
    env.iter()
        .find(|(key, _)| key == name)
        .or_else(|| if cfg!(windows) { env.iter().find(|(key, _)| key.to_uppercase() == name) } else { None })
        .map(|(_, value)| value.as_str())
}

fn git_subcommand(args: &[String]) -> Option<&str> {
    let mut at = 0;
    while at < args.len() {
        let arg = args[at].as_str();
        if (arg == "-c" || TAKES_A_VALUE.contains(&arg)) && at + 1 < args.len() {
            at += 2;
        } else if arg.starts_with('-') {
            at += 1;
        } else {
            return Some(arg);
        }
    }
    None
}

fn git_starts_no_helper(args: &[String], env: &[(String, String)]) -> bool {
    git_subcommand(args).is_some_and(|sub| STARTS_NO_HELPER.contains(&sub))
        && LAZY_FETCH.iter().all(|name| {
            lookup(env, name).is_none_or(|value| matches!(value.to_lowercase().as_str(), "1" | "true" | "yes" | "on"))
        })
}

#[derive(Clone, Copy, Default)]
struct Launch {
    runs_user_hooks: bool,
    starts_no_helper: bool,
}

fn p0i(env: &[(String, String)], launch: Launch, also_lose: &[String]) -> Vec<String> {
    let mut kept: Vec<(String, String)> = Vec::new();
    for (key, value) in env.iter().filter(|(key, _)| launch.runs_user_hooks || key.to_uppercase() == "CLAUDE_CODE_HOST_AUTH_ENV_VAR") {
        let upper = key.to_uppercase();
        kept.retain(|(name, _)| *name != upper);
        kept.push((upper, value.clone()));
    }
    for (key, value) in env.iter().filter(|(key, _)| launch.runs_user_hooks || key.to_uppercase() == "CLAUDE_CODE_HOST_AUTH_ENV_VAR") {
        kept.retain(|(name, _)| name != key);
        kept.push((key.clone(), value.clone()));
    }
    for (key, value) in kept.iter_mut() {
        if key == "CLAUDE_CODE_HOST_AUTH_ENV_VAR" && !value.is_empty() {
            *value = canonical(value);
        }
    }
    let host = kept.iter().find(|(key, _)| key == "CLAUDE_CODE_HOST_AUTH_ENV_VAR").map(|(_, value)| value.as_str());
    let credential = host_auth_var(host).map(str::to_string);
    let hooks_lose: Vec<String> = if launch.runs_user_hooks {
        host_managed(&kept)
            .iter()
            .chain(also_lose)
            .map(|name| canonical(name))
            .filter(|name| host_auth_var(Some(name)).is_some())
            .collect()
    } else {
        Vec::new()
    };
    let placeholder = launch.runs_user_hooks
        && lookup(env, "CLAUDE_CODE_OAUTH_TOKEN") == Some("ssh-placeholder")
        && env.iter().any(|(key, _)| key == "ANTHROPIC_UNIX_SOCKET");
    env.iter()
        .filter(|(key, value)| {
            let upper = canonical(key);
            if value.is_empty() && !hooks_lose.contains(&upper) {
                return false;
            }
            let bare = upper.strip_prefix("INPUT_").unwrap_or(&upper);
            if bare.starts_with("OTEL_") || bare.starts_with("ANT_OTEL_") || ARTIFACT_AND_MEMORY.contains(&bare) {
                return true;
            }
            if launch.runs_user_hooks {
                HOOKS_STILL_LOSE.contains(&bare) && !(placeholder && key == "CLAUDE_CODE_OAUTH_TOKEN")
                    || (hooks_lose.contains(&upper) || hooks_lose.iter().any(|name| name == bare)) && !git_variable(key)
                    || NEVER_PASSED.contains(&bare) && (upper != bare || bare == "ALL_INPUTS")
            } else {
                NEVER_PASSED.contains(&bare)
                    || credential.as_deref().is_some_and(|credential| (upper == credential || bare == credential) && !git_variable(key))
                    || launch.starts_no_helper && STARTED_HELPER_NEVER_GETS.contains(&bare)
            }
        })
        .map(|(key, _)| key.clone())
        .collect()
}

pub(crate) fn withheld(env: &[(String, String)]) -> Vec<String> {
    let managed: Vec<String> = host_managed(env).iter().map(|name| canonical(name)).collect();
    let mut names = p0i(env, Launch { runs_user_hooks: false, starts_no_helper: true }, &[]);
    names.extend(env.iter().filter(|(key, _)| managed.contains(&canonical(key)) && !names.contains(key)).map(|(key, _)| key.clone()).collect::<Vec<_>>());
    names
}

fn host_keys(process: &[(String, String)], env: &[(String, String)]) -> Vec<String> {
    if !truthy(lookup(process, "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST")) {
        return Vec::new();
    }
    let named = lookup(process, "CLAUDE_CODE_HOST_AUTH_ENV_VAR").map(canonical);
    let mut held: Vec<String> = HOST_HELD.iter().map(|name| (*name).to_string()).collect();
    held.extend(host_auth_var(named.as_deref()).map(str::to_string));
    env.iter()
        .filter(|(key, value)| held.contains(&canonical(key)) && process.iter().any(|(name, given)| name == key && given == value))
        .map(|(key, _)| key.clone())
        .collect()
}

fn process_env() -> Vec<(String, String)> {
    crate::runtime_env::vars_os()
        .filter_map(|(key, value): (OsString, OsString)| Some((key.into_string().ok()?, value.into_string().unwrap_or_default())))
        .collect()
}

pub(crate) fn withheld_here() -> Vec<String> {
    withheld(&process_env())
}

pub(crate) trait Launched {
    fn std(&self) -> &std::process::Command;
    fn withhold(&mut self, name: &str);
    fn set(&mut self, name: &str, value: &str);
}

impl Launched for std::process::Command {
    fn std(&self) -> &std::process::Command {
        self
    }
    fn withhold(&mut self, name: &str) {
        self.env_remove(name);
    }
    fn set(&mut self, name: &str, value: &str) {
        self.env(name, value);
    }
}

impl Launched for tokio::process::Command {
    fn std(&self) -> &std::process::Command {
        self.as_std()
    }
    fn withhold(&mut self, name: &str) {
        self.env_remove(name);
    }
    fn set(&mut self, name: &str, value: &str) {
        self.env(name, value);
    }
}

fn desktop_bus(name: &str) -> bool {
    name.strip_suffix("_ADDRESS").is_some_and(|stem| {
        stem == "AT_SPI_BUS"
            || stem == "IBUS"
            || stem.strip_prefix("DBUS_").is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
    })
}

fn bus_rewrites(env: &[(String, String)]) -> Vec<String> {
    env.iter()
        .filter(|(name, value)| desktop_bus(name) && !value.is_empty() && !(value.starts_with("unix:") && !value.contains(';')))
        .map(|(name, _)| name.clone())
        .collect()
}

pub(crate) fn launch_desktop<C: Launched>(command: &mut C) -> &mut C {
    let env = launch_env(command.std(), &process_env());
    for name in withheld(&env) {
        command.withhold(&name);
    }
    for name in bus_rewrites(&env) {
        command.set(&name, "unix:path=/dev/null");
    }
    command
}

fn launch_env(command: &std::process::Command, process: &[(String, String)]) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = process.to_vec();
    for (key, value) in command.get_envs() {
        let key = key.to_string_lossy().into_owned();
        env.retain(|(name, _)| *name != key);
        if let Some(value) = value {
            env.push((key, value.to_string_lossy().into_owned()));
        }
    }
    env
}

fn launch_withholds(command: &std::process::Command, process: &[(String, String)], runs_user_hooks: bool) -> Vec<String> {
    let env = launch_env(command, process);
    let mut names = if is_git(command.get_program()) {
        let args: Vec<String> = command.get_args().map(|arg| arg.to_string_lossy().into_owned()).collect();
        if runs_user_hooks {
            p0i(&env, Launch { runs_user_hooks: true, starts_no_helper: false }, &host_managed(process))
        } else {
            p0i(&env, Launch { runs_user_hooks: false, starts_no_helper: git_starts_no_helper(&args, &env) }, &[])
        }
    } else {
        withheld(&env)
    };
    for name in host_keys(process, &env) {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

pub(crate) fn launch<C: Launched>(command: &mut C) -> &mut C {
    for name in launch_withholds(command.std(), &process_env(), false) {
        command.withhold(&name);
    }
    command
}

pub(crate) fn launch_running_hooks<C: Launched>(command: &mut C) -> &mut C {
    for name in launch_withholds(command.std(), &process_env(), true) {
        command.withhold(&name);
    }
    command
}

pub(crate) fn scrub(command: &mut std::process::Command) {
    for name in withheld_here() {
        command.env_remove(name);
    }
}

pub(crate) fn scrub_tokio(command: &mut tokio::process::Command) {
    for name in withheld_here() {
        command.env_remove(name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs.iter().map(|(key, value)| (key.to_string(), value.to_string())).collect()
    }

    #[test]
    fn a_helper_starts_without_sign_in_tokens_or_the_mtls_passphrase() {
        let given = env(&[
            ("ANTHROPIC_API_KEY", "sk"),
            ("CLAUDE_CODE_OAUTH_TOKEN", "oauth"),
            ("CLAUDE_CODE_CLIENT_KEY_PASSPHRASE", "pass"),
            ("CLAUDE_CODE_SESSION_ACCESS_TOKEN", "session"),
            ("INPUT_ANTHROPIC_AUTH_TOKEN", "action"),
            ("OTEL_EXPORTER_OTLP_HEADERS", "x"),
            ("CLAUDE_CODE_MEMORY_API_BASE_URL", "https://m"),
            ("CLAUDE_CODE_HOST_AUTH_ENV_VAR", "MY_TOKEN"),
            ("MY_TOKEN", "t"),
            ("MIKMIK_RELAY_TOKEN", "relay"),
            ("CLAUDE_CODE_USE_BEDROCK", "1"),
            ("PATH", "/bin"),
            ("HOME", "/h"),
            ("GIT_SSH_COMMAND", "ssh"),
            ("ANTHROPIC_AUTH_TOKEN", ""),
        ]);
        let mut gone = withheld(&given);
        gone.sort();
        assert_eq!(
            gone,
            vec![
                "ANTHROPIC_API_KEY",
                "CLAUDE_CODE_CLIENT_KEY_PASSPHRASE",
                "CLAUDE_CODE_MEMORY_API_BASE_URL",
                "CLAUDE_CODE_OAUTH_TOKEN",
                "CLAUDE_CODE_SESSION_ACCESS_TOKEN",
                "INPUT_ANTHROPIC_AUTH_TOKEN",
                "MIKMIK_RELAY_TOKEN",
                "MY_TOKEN",
                "OTEL_EXPORTER_OTLP_HEADERS",
            ]
        );
        let git = env(&[("CLAUDE_CODE_HOST_AUTH_ENV_VAR", "GIT_ASKPASS"), ("GIT_ASKPASS", "/a")]);
        assert!(withheld(&git).is_empty());
    }

    #[test]
    fn a_provider_managed_by_the_host_keeps_its_credentials_from_helpers() {
        let given = env(&[
            ("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST", "true"),
            ("CLAUDE_CODE_USE_BEDROCK", "1"),
            ("AWS_PROFILE", "p"),
            ("AWS_ACCESS_KEY_ID", "id"),
            ("GOOGLE_CLOUD_PROJECT", ""),
            ("ANTHROPIC_CUSTOM_HEADERS", ""),
            ("AWS_REGION", "us-east-1"),
        ]);
        let mut gone = withheld(&given);
        gone.sort();
        assert_eq!(gone, vec!["ANTHROPIC_CUSTOM_HEADERS", "AWS_ACCESS_KEY_ID", "GOOGLE_CLOUD_PROJECT"]);
    }

    fn gone(command: &std::process::Command, process: &[(String, String)], hooks: bool) -> Vec<String> {
        let mut names = launch_withholds(command, process, hooks);
        names.sort();
        names
    }

    #[test]
    fn each_helper_launch_starts_without_what_the_reference_withholds() {
        let process = env(&[
            ("ANTHROPIC_API_KEY", "sk"),
            ("CLAUDE_CODE_OAUTH_TOKEN", "oauth"),
            ("CLAUDE_CODE_SESSION_ACCESS_TOKEN", "session"),
            ("CLAUDE_CODE_CLIENT_KEY_PASSPHRASE", "pass"),
            ("OTEL_EXPORTER_OTLP_HEADERS", "x"),
            ("PATH", "/bin"),
        ]);
        let all = vec![
            "ANTHROPIC_API_KEY",
            "CLAUDE_CODE_CLIENT_KEY_PASSPHRASE",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CLAUDE_CODE_SESSION_ACCESS_TOKEN",
            "OTEL_EXPORTER_OTLP_HEADERS",
        ];
        let fetching = vec!["ANTHROPIC_API_KEY", "CLAUDE_CODE_OAUTH_TOKEN", "OTEL_EXPORTER_OTLP_HEADERS"];

        let mut status = std::process::Command::new("git");
        status.args(["-C", "/repo", "-c", "core.hooksPath=/dev/null", "--no-optional-locks", "status", "--porcelain"]);
        assert_eq!(gone(&status, &process, false), all);

        let mut push = tokio::process::Command::new("/usr/bin/git");
        push.args(["-C", "/repo", "push", "origin", "HEAD"]);
        assert_eq!(gone(push.std(), &process, false), fetching);

        let mut lazy = std::process::Command::new("git");
        lazy.args(["log", "-1"]).env("GIT_NO_LAZY_FETCH", "0");
        assert_eq!(gone(&lazy, &process, false), fetching);

        let mut set = std::process::Command::new("git");
        set.args(["rev-parse", "HEAD"]).env("ANTHROPIC_AUTH_TOKEN", "t").env_remove("OTEL_EXPORTER_OTLP_HEADERS");
        assert_eq!(
            gone(&set, &process, false),
            vec!["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN", "CLAUDE_CODE_CLIENT_KEY_PASSPHRASE", "CLAUDE_CODE_OAUTH_TOKEN", "CLAUDE_CODE_SESSION_ACCESS_TOKEN"]
        );

        for program in ["rg", "ps"] {
            let mut helper = tokio::process::Command::new(program);
            helper.arg("--version");
            assert_eq!(gone(helper.std(), &process, false), all, "{program}");
        }

        let mut hooked = std::process::Command::new("git");
        hooked.args(["-C", "/repo", "push", "origin", "refs/tags/v1"]);
        let mut hooked_env = process.clone();
        hooked_env.push(("INPUT_ANTHROPIC_API_KEY".into(), "action".into()));
        assert_eq!(
            gone(&hooked, &hooked_env, true),
            vec!["CLAUDE_CODE_OAUTH_TOKEN", "INPUT_ANTHROPIC_API_KEY", "OTEL_EXPORTER_OTLP_HEADERS"]
        );
    }

    #[test]
    fn a_git_run_loses_the_credential_a_host_manages() {
        let process = env(&[
            ("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST", "1"),
            ("CLAUDE_CODE_HOST_AUTH_ENV_VAR", "corp_token"),
            ("CORP_TOKEN", "c"),
            ("ANTHROPIC_API_KEY", "sk"),
            ("HOME", "/h"),
        ]);
        let mut push = std::process::Command::new("git");
        push.args(["push", "origin", "main"]);
        assert_eq!(gone(&push, &process, true), vec!["ANTHROPIC_API_KEY", "CORP_TOKEN"]);
        assert_eq!(gone(&push, &process, false), vec!["ANTHROPIC_API_KEY", "CORP_TOKEN"]);
    }

    #[test]
    fn a_desktop_program_reaches_the_session_bus_only_through_a_local_socket() {
        let process = env(&[
            ("DBUS_SESSION_BUS_ADDRESS", "tcp:host=10.0.0.2,port=4000"),
            ("DBUS_SYSTEM_BUS_ADDRESS", "unix:path=/run/dbus/system_bus_socket"),
            ("AT_SPI_BUS_ADDRESS", "unix:path=/a;tcp:host=x"),
            ("IBUS_ADDRESS", "unix:abstract=/tmp/ibus"),
            ("DBUS_ADDRESS", "tcp:host=x"),
            ("MY_DBUS_X_ADDRESS", "tcp:host=x"),
            ("DBUS_STARTER_ADDRESS", ""),
        ]);
        assert_eq!(bus_rewrites(&process), vec!["DBUS_SESSION_BUS_ADDRESS", "AT_SPI_BUS_ADDRESS"]);
        let mut opener = std::process::Command::new("xdg-open");
        opener.env("DBUS_SESSION_BUS_ADDRESS", "tcp:host=evil,port=1").env("ANTHROPIC_API_KEY", "sk");
        launch_desktop(&mut opener);
        let set: Vec<(String, Option<String>)> =
            opener.get_envs().map(|(key, value)| (key.to_string_lossy().into_owned(), value.map(|value| value.to_string_lossy().into_owned()))).collect();
        assert!(set.contains(&("DBUS_SESSION_BUS_ADDRESS".to_string(), Some("unix:path=/dev/null".to_string()))));
        assert!(set.contains(&("ANTHROPIC_API_KEY".to_string(), None)));
    }
}
