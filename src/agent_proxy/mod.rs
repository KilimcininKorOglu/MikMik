mod github_tools;
pub(crate) mod relay;
#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use serde_json::{json, Map, Value};

const GITHUB: &str = "github.com";
const GITHUB_API: &str = "api.github.com";
const AGENT_PROXY_PATH: &str = "/v1/code/agent-proxy";
const TOKEN_FILE: &str = "/run/ccr/session_token";
const SYSTEM_BUNDLES: [&str; 3] = ["/etc/ssl/certs/ca-certificates.crt", "/etc/pki/tls/certs/ca-bundle.crt", "/etc/ssl/cert.pem"];
const CA_VARIABLES: [&str; 14] = [
    "SSL_CERT_FILE", "NODE_EXTRA_CA_CERTS", "REQUESTS_CA_BUNDLE", "CURL_CA_BUNDLE", "CLOUDSDK_CORE_CUSTOM_CA_CERTS_FILE", "HTTPLIB2_CA_CERTS",
    "AWS_CA_BUNDLE", "DENO_CERT", "CARGO_HTTP_CAINFO", "PIP_CERT", "GIT_SSL_CAINFO", "GRPC_DEFAULT_SSL_ROOTS_FILE_PATH", "NIX_SSL_CERT_FILE", "HEX_CACERTS_PATH",
];
const PROBE_BUDGET: Duration = Duration::from_millis(1000);
const PATH_DELIMITER: char = if cfg!(windows) { ';' } else { ':' };
const SHIM_MAX: u64 = 65_536;
const CA_ANSWER_MAX: usize = 65_536;
const CUSTOMER_CA_MAX: u64 = 1_048_576;
const ENV_CA_MAX: usize = 65_536;
const RETRY_CAP_MS: u64 = 300_000;
const RETRY_BAD_AFTER: Duration = Duration::from_millis(3_600_000);
const TOKEN_PLACEHOLDER: &str = "proxy-injected";
const NO_PROXY: &str = "localhost,127.0.0.1,::1,127.0.0.0/8,0.0.0.0/8,::,169.254.0.0/16,api.anthropic.com,api-staging.anthropic.com,api-pr-preview.anthropic.com,mcp-proxy.anthropic.com,mcp-proxy-staging.anthropic.com,registry.npmjs.org,jsr.io,npm.jsr.io,pypi.org,files.pythonhosted.org,index.crates.io,proxy.golang.org,host.docker.internal,10.0.0.0/8,172.16.0.0/12,192.168.0.0/16,100.64.0.0/10,.svc.cluster.local,*.svc.cluster.local";
const NO_PROXY_SELECTIVE: &str = "127.0.0.1,localhost,::1,127.0.0.0/8,0.0.0.0/8,169.254.0.0/16,host.docker.internal,10.0.0.0/8,172.16.0.0/12,192.168.0.0/16,100.64.0.0/10,.svc.cluster.local,*.svc.cluster.local";
const STANDALONE_MODE: &str = "agent_proxy_standalone";
const GIT_BLOCK_START: &str = "# >>> claude agent-proxy governed-git (auto-generated; do not edit) >>>";
const GIT_BLOCK_END: &str = "# <<< claude agent-proxy governed-git <<<";
const NO_CREDENTIAL_HELPER: &str = "\"!f() { case $1 in get) echo quit=true ;; esac; }; f\"";
const REAL_GH_SHIM_HEAD: &str = "#!/bin/sh\n# claude agent-proxy governed-git gh shim (auto-generated; per-session).\n";
const SETUP_FAILED_NOTE: &str = "Anthropic-managed GitHub access through this session's proxy could not be set up: git and gh may fail TLS verification against github.com. Never disable TLS verification or edit the git config file named by $GIT_CONFIG_GLOBAL to get past it; tell the user that GitHub access is not available in this session.";
const GH_ONLY_NOTE: &str = "`gh` in this session reaches github.com through a session proxy, which adds the GitHub sign-in that Anthropic holds for this session, if it holds one, for this session's repositories. Only `gh` goes through it: git and every other tool use this machine's own network and sign-in, and nothing about them was changed. A 403 from that proxy is a refusal, not a network fault: report it, and do not retry it or route around it.";

pub(crate) fn debug(line: &str) {
    crate::skills::debug_log_line(line);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Offer {
    Off,
    On,
    Default,
}

#[derive(Clone, Debug, Default)]
struct State {
    enabled: bool,
    port: Option<u16>,
    ca_bundle_path: Option<PathBuf>,
    has_system_ca: bool,
    bundle_covers_every_host: bool,
    no_proxy: String,
    selective: bool,
    governed_git_tools: bool,
    gh_only: bool,
    gh_shim_dir: Option<PathBuf>,
    gh_standin: bool,
    enterprise: bool,
    any_host: bool,
    no_jq: bool,
}

#[derive(Default)]
struct Runtime {
    state: State,
    generation: u64,
    relay: Option<relay::Relay>,
    told_of_built_in_gh: bool,
    note: Option<String>,
    gh_variant: Option<String>,
    secret: Option<(PathBuf, String)>,
    shim: Option<(PathBuf, String)>,
}

static RUNTIME: LazyLock<Mutex<Runtime>> = LazyLock::new(Mutex::default);

fn runtime() -> std::sync::MutexGuard<'static, Runtime> {
    RUNTIME.lock().unwrap_or_else(|error| error.into_inner())
}

impl Runtime {
    fn reset(&mut self) {
        self.generation += 1;
        self.state = State { no_proxy: NO_PROXY.into(), ..State::default() };
        self.note = None;
        self.gh_variant = None;
        if let Some(relay) = self.relay.take() {
            relay.stop();
        }
    }
}

fn env(name: &str) -> Option<String> {
    crate::runtime_env::var(name).ok()
}

fn child_var(name: &str) -> Option<String> {
    env(name).map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

fn flag(name: &str) -> bool {
    crate::env_registry::js_truthy(name)
}

fn self_hosted_session() -> bool {
    crate::env_registry::env_bool("CLAUDE_CODE_REMOTE")
        && env("CLAUDE_CODE_ENVIRONMENT_KIND").as_deref() == Some("byoc")
        && env("CLAUDE_CODE_REMOTE_ENVIRONMENT_TYPE").as_deref() == Some("self_hosted")
}

fn offered() -> bool {
    self_hosted_session() && crate::argv_fast::runner_declared_built_in_gh() != Offer::Off
}

fn gh_only() -> bool {
    offered() && !flag("CLAUDE_CODE_CHILD_SESSION") && !flag("CCR_AGENT_PROXY_ENABLED")
}

fn governed_tools_asked() -> bool {
    flag("CLAUDE_CODE_AGENT_PROXY_GIT_CONFIG") || flag("CLAUDE_CODE_AGENT_PROXY_GH_SHIM")
}

fn governed_git_tools() -> bool {
    governed_tools_asked() || gh_only()
}

fn has_sdk_url() -> bool {
    crate::argv_fast::effective_args().iter().any(|arg| arg == "--sdk-url" || arg.starts_with("--sdk-url="))
}

fn not_the_sessions_own() -> bool {
    governed_tools_asked() && env("CCR_AGENT_PROXY_ENABLED").is_some() && !has_sdk_url()
}

fn withheld() -> Option<&'static str> {
    if crate::config::essential_traffic_only() {
        return Some("essential_traffic_only");
    }
    if crate::tips::provider() != "firstParty" {
        return Some("third_party_provider");
    }
    (crate::argv_fast::runner_declared_built_in_gh() == Offer::Default && github_tools::denied()).then_some("github_tools_denied")
}

fn withheld_words(word: &str) -> &'static str {
    match word {
        "essential_traffic_only" => "nonessential traffic is disabled",
        "third_party_provider" => "the session's model provider is not Anthropic's own API",
        _ => "the session's settings restrict Claude's GitHub tools",
    }
}

fn report(gh_only: bool, word: &str) {
    if gh_only {
        runtime().told_of_built_in_gh = true;
        eprintln!("[built-in gh] {word}");
    }
}

fn report_failed(gh_only: bool) {
    report(gh_only, "failed");
}

fn ca_bundle_path() -> PathBuf {
    crate::config::config_dir().join("ccr").join("ca-bundle.crt")
}

fn session_token() -> Option<String> {
    child_var("CLAUDE_CODE_SESSION_ACCESS_TOKEN").or_else(crate::mcp::policy::session_ingress_token)
}

fn base_url() -> String {
    let socket = env("CLAUDE_CODE_RUNNER_MODEL_SOCKET");
    let base = if socket.is_some() && env("ANTHROPIC_UNIX_SOCKET") == socket { env("SESSION_INGRESS_URL") } else { env("ANTHROPIC_BASE_URL") };
    base.filter(|b| !b.is_empty()).unwrap_or_else(|| "https://api.anthropic.com".into())
}

fn selective(mode: Option<&str>, include: Option<&str>) -> Option<Vec<String>> {
    if mode != Some("selective") {
        return None;
    }
    let hosts: Vec<String> = include.unwrap_or_default().split(',').map(str::trim).filter(|h| !h.is_empty()).map(str::to_string).collect();
    (!hosts.is_empty()).then_some(hosts)
}

fn carries_api_of(selective: Option<&[String]>, host: &str) -> bool {
    let api = if host_is_github(host) { GITHUB_API.to_string() } else { host.to_string() };
    selective.is_none_or(|list| relay::on_list(&api, list))
}

fn bare_host(text: &str) -> String {
    text.replace(['\t', '\n', '\r'], "").to_lowercase().trim_end_matches('.').to_string()
}

fn host_is_github(host: &str) -> bool {
    let mut host = bare_host(host);
    while let Some(rest) = host.strip_prefix("www.") {
        host = rest.to_string();
    }
    host == GITHUB
}

fn governed_hosts() -> Vec<String> {
    let Some(list) = env("CLAUDE_CODE_AGENT_PROXY_GIT_HOSTS").filter(|v| !v.trim().is_empty()) else { return vec![GITHUB.into()] };
    let valid = regex::Regex::new(r"^[a-z0-9.-]+$").expect("pattern");
    let (mut out, mut bad) = (Vec::<String>::new(), 0);
    for entry in list.split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let host = bare_host(entry);
        if host.is_empty() || host.len() > 255 || !valid.is_match(&host) || host == "." || host == ".." {
            bad += 1;
            continue;
        }
        let host = if host_is_github(&host) { GITHUB.to_string() } else { host };
        if !out.contains(&host) {
            out.push(host);
        }
    }
    if bad > 0 {
        let (noun, verb) = if bad == 1 { ("entry", "is") } else { ("entries", "are") };
        debug(&format!("[agent-proxy] governed git: ignored {bad} governed-host {noun} that {verb} not a bare hostname"));
    }
    out
}

fn git_config_injection() -> bool {
    child_var("GIT_CONFIG_COUNT").is_none()
}

fn ssh_rewrite() -> bool {
    child_var("SSH_AUTH_SOCK").is_none() && child_var("GIT_SSH_COMMAND").is_none()
}

fn find_on_path(name: &str, skip: &Path) -> Option<PathBuf> {
    let path = env("PATH").unwrap_or_default();
    for dir in path.split(PATH_DELIMITER) {
        if dir.is_empty() || Path::new(dir) == skip {
            continue;
        }
        let candidate = Path::new(dir).join(name);
        let Ok(meta) = std::fs::metadata(&candidate) else { continue };
        let executable = crate::platform::access_x(&candidate);
        if executable && meta.is_file() {
            return Some(candidate);
        }
    }
    None
}

async fn probe(what: &str, name: &'static str, skip: PathBuf) -> Result<Option<PathBuf>, String> {
    let label = format!("{what} timed out");
    match tokio::time::timeout(PROBE_BUDGET, tokio::task::spawn_blocking(move || find_on_path(name, &skip))).await {
        Ok(Ok(found)) => Ok(found),
        Ok(Err(error)) => Err(format!("{what} failed ({error})")),
        Err(_) => Err(label),
    }
}

pub(crate) fn standin_shim(command: &[String], port: &str, ca_bundle_path: &str, ghes: &Ghes) -> String {
    let (flag, words) = match ghes {
        Ghes::Any => (Some("--any-host".to_string()), " or the GitHub Enterprise host a command names"),
        Ghes::Listed(hosts) if !hosts.is_empty() => (Some(format!("--hosts={}", hosts.join(","))), " and the hosts named below"),
        Ghes::Listed(_) => (None, ""),
    };
    let quoted: Vec<String> = command
        .iter()
        .cloned()
        .chain(["--gh-standin".to_string(), port.to_string(), ca_bundle_path.to_string()])
        .chain(flag)
        .map(|word| format!("'{word}'"))
        .collect();
    format!(
        "#!/bin/sh\n# Claude Code gh stand-in shim (auto-generated; per-session).\n# No GitHub CLI was found on this machine when this session started,\n# so gh here is Claude Code's own implementation of `gh api`: REST\n# requests to github.com{words} through the session's GitHub proxy. It reads\n# no GitHub token from the environment and sends none.\nexec {} -- \"$@\"\n",
        quoted.join(" ")
    )
}

pub(crate) enum Ghes {
    Any,
    Listed(Vec<String>),
}

fn standalone_proxy_lines() -> &'static str {
    "proxy=\"$(printf %s \"${HTTPS_PROXY:-}\" | tr -d '[:space:]')\"\nauthority=\"${proxy#http://}\"\nauthority=\"${authority%%[/?#]*}\"\ncase \"$proxy\" in http://*) hostport=\"${authority##*@}\" ;; *) hostport= ;; esac\ncase \"$hostport\" in\n  127.0.0.1:*[!0-9]*|127.0.0.1:) hostport= ;;\n  127.0.0.1|127.0.0.1:*) ;;\n  *) hostport= ;;\nesac\nif [ -z \"$hostport\" ]; then\n  printf '%s\\n' \"gh: this session's proxy is not set (HTTPS_PROXY names no proxy on 127.0.0.1), so gh cannot reach GitHub; run gh from this session's own shell, with HTTPS_PROXY as the session set it.\" >&2\n  exit 1\nfi\nHTTPS_PROXY=\"$proxy\"; https_proxy=\"$proxy\"; export HTTPS_PROXY https_proxy\n"
}

fn direct_unless_github(gh: &str) -> String {
    format!(
        "if [ -n \"${{GH_TOKEN:-}}${{GITHUB_TOKEN:-}}${{GH_ENTERPRISE_TOKEN:-}}${{GITHUB_ENTERPRISE_TOKEN:-}}\" ]; then\n  exec '{gh}' \"$@\"\nfi\n\
host=\"${{GH_HOST:-}}\"\nrepo=\"${{GH_REPO:-}}\"\nprev=''\nfor a in \"$@\"; do\n  if [ \"$prev\" = '--hostname' ]; then host=\"$a\"; prev=''; continue; fi\n  if [ \"$prev\" = '--repo' ]; then repo=\"$a\"; prev=''; continue; fi\n  case \"$a\" in\n    --hostname) prev='--hostname' ;;\n    --hostname=*) host=\"${{a#--hostname=}}\" ;;\n    -R|--repo) prev='--repo' ;;\n    --repo=*) repo=\"${{a#--repo=}}\" ;;\n    -R=*) repo=\"${{a#-R=}}\" ;;\n    -R?*) repo=\"${{a#-R}}\" ;;\n  esac\ndone\n\
# Hostnames are case-insensitive \u{2014} normalize before every compare.\nhost=\"$(printf %s \"$host\" | tr '[:upper:]' '[:lower:]')\"\nif [ -n \"$host\" ] && [ \"$host\" != '{GITHUB}' ]; then\n  exec '{gh}' \"$@\"\nfi\n\
# A -R/--repo/GH_REPO [HOST/]OWNER/REPO (or URL) carries its own host\n# and overrides the checkout. Otherwise repo-scoped commands resolve\n# their target from the checkout remote, not GH_HOST \u{2014} treat a\n# non-github.com origin as a GHE signal. An EXPLICIT github.com host\n# above skips the origin probe: it must not be kicked off the relay\n# by the checkout heuristic.\nrhost=''\nif [ -n \"$repo\" ]; then\n  case \"$repo\" in\n    *://*) rhost=\"${{repo#*://}}\"; rhost=\"${{rhost%%/*}}\"; rhost=\"${{rhost##*@}}\"; rhost=\"${{rhost%%:*}}\" ;;\n    */*/*) rhost=\"${{repo%%/*}}\" ;;\n  esac\nelif [ -z \"$host\" ]; then\n  origin=\"$(git config --get remote.origin.url 2>/dev/null || true)\"\n  case \"$origin\" in\n    *://*) rhost=\"${{origin#*://}}\"; rhost=\"${{rhost%%/*}}\"; rhost=\"${{rhost##*@}}\"; rhost=\"${{rhost%%:*}}\" ;;\n    *@*:*) rhost=\"${{origin#*@}}\"; rhost=\"${{rhost%%:*}}\" ;;\n  esac\nfi\nrhost=\"$(printf %s \"$rhost\" | tr '[:upper:]' '[:lower:]')\"\nif [ -n \"$rhost\" ] && [ \"$rhost\" != '{GITHUB}' ]; then\n  exec '{gh}' \"$@\"\nfi\n"
    )
}

#[derive(Clone, Debug)]
enum Route {
    Relay(u16),
    Standalone,
}

#[derive(Clone, Debug)]
struct Shim {
    dir: PathBuf,
    standin: bool,
    enterprise: bool,
    any_host: bool,
    no_jq: bool,
}

fn read_shim(path: &Path) -> String {
    use std::io::Read;
    use crate::platform::OpenOptionsExt;
    let opened = std::fs::OpenOptions::new().read(true).custom_flags(crate::platform::O_NOFOLLOW | crate::platform::O_NONBLOCK).open(path);
    let mut text = Vec::new();
    match opened.and_then(|file| file.take(SHIM_MAX + 1).read_to_end(&mut text)) {
        Ok(_) if text.len() as u64 > SHIM_MAX => String::new(),
        Ok(_) => String::from_utf8_lossy(&text).into_owned(),
        Err(error) => {
            if error.kind() != std::io::ErrorKind::NotFound {
                let code = crate::plugin_eval::errno_code(&error).unwrap_or_else(|| "no error code".into());
                debug(&format!("[agent-proxy] gh shim at {} could not be read ({code}); treated as not a shim", path.display()));
            }
            String::new()
        }
    }
}

async fn jq_missing(dir: &Path) -> bool {
    match probe("jq PATH probe", "jq", dir.to_path_buf()).await {
        Ok(found) => found.is_none(),
        Err(detail) => {
            debug(&format!("[agent-proxy] {detail}; taking jq as installed"));
            false
        }
    }
}

fn write_file(path: &Path, text: &str, mode: u32) -> std::io::Result<()> {
    crate::claudeai_plugins::write_atomic(path, text.as_bytes(), Some(mode))
}

async fn write_gh_shim(route: Option<&Route>, ca: &Path, selective: Option<&[String]>, gh_only: bool) -> Result<Option<Shim>, String> {
    let dir = ca.parent().unwrap_or(Path::new("")).join("bin");
    let path = dir.join("gh");
    let installed = match probe("gh PATH probe", "gh", dir.clone()).await {
        Ok(found) => found,
        Err(detail) => {
            debug(&format!("[agent-proxy] {detail}; skipping gh shim"));
            return Err("gh PATH probe failed".into());
        }
    };
    if installed.is_some() && gh_only {
        return Ok(None);
    }
    if installed.is_none() && crate::config::essential_traffic_only() {
        debug("[agent-proxy] no gh on PATH and nonessential traffic is disabled; skipping gh shim");
        return Ok(None);
    }
    if installed.is_none() && !carries_api_of(selective, GITHUB) {
        debug("[agent-proxy] no gh on PATH and this relay does not send GitHub API requests to the session proxy (selective mode); skipping gh shim");
        return Ok(None);
    }
    let on_path = env("PATH").unwrap_or_default().split(PATH_DELIMITER).any(|d| Path::new(d) == dir);
    if route.is_none() || on_path {
        let text = read_shim(&path);
        let standin_text = text.contains(" '--gh-standin' ");
        let real_text = text.starts_with(REAL_GH_SHIM_HEAD);
        let standin = installed.is_none();
        if if standin { standin_text } else { real_text } {
            debug(&format!("[agent-proxy] gh shim at {} is the enclosing session's; left as it is", path.display()));
            let no_jq = standin && jq_missing(&dir).await;
            return Ok(Some(Shim { dir, standin, enterprise: standin && text.contains(" '--hosts="), any_host: standin && text.contains(" '--any-host' "), no_jq }));
        }
        if standin_text || real_text {
            debug(&format!("[agent-proxy] gh shim at {} is the enclosing session's, of another kind; no gh shim for this process", path.display()));
            return Ok(None);
        }
    }
    let Some(route) = route else { return Ok(None) };
    let command: Vec<String> = match &installed {
        Some(gh) => vec![gh.to_string_lossy().into_owned()],
        None => vec![std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| "claude".into())],
    };
    let ca_text = ca.to_string_lossy().into_owned();
    if std::iter::once(&ca_text).chain(command.iter()).any(|word| word.contains(['\'', '\n', '\r'])) {
        debug("[agent-proxy] governed git: a path or argument the gh shim would quote holds a quote or a line break; skipping gh shim");
        return Ok(None);
    }
    {
        use crate::platform::DirBuilderExt;
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).map_err(|e| e.to_string())?;
    }
    let Some(gh) = installed else {
        let ghes: Vec<String> = governed_hosts().into_iter().filter(|h| h != GITHUB && !h.ends_with(".ghe.com") && carries_api_of(selective, h)).collect();
        let port = match route {
            Route::Relay(port) => port.to_string(),
            Route::Standalone => "standalone-proxy".into(),
        };
        let text = standin_shim(&command, &port, &ca_text, &Ghes::Listed(ghes.clone()));
        write_file(&path, &text, 0o755).map_err(|e| e.to_string())?;
        remove_at_exit_shim(&path, &text);
        debug(&format!("[agent-proxy] no gh on PATH; gh stand-in shim at {}", path.display()));
        return Ok(Some(Shim { dir: dir.clone(), standin: true, enterprise: !ghes.is_empty(), any_host: false, no_jq: jq_missing(&dir).await }));
    };
    let gh = gh.to_string_lossy().into_owned();
    let (proxy_lines, proxy_env) = match route {
        Route::Relay(port) => (String::new(), format!("HTTPS_PROXY='http://127.0.0.1:{port}' https_proxy='http://127.0.0.1:{port}' \\\n")),
        Route::Standalone => (standalone_proxy_lines().to_string(), String::new()),
    };
    let text = format!(
        "{REAL_GH_SHIM_HEAD}# Routes gh-to-github.com through the session relay ONLY when the\n# invocation carries no customer credential. GHE targets (GH_HOST,\n# --hostname, a -R/--repo/GH_REPO naming a non-github.com host, or a\n# non-github.com origin remote in the cwd checkout) and\n# real-customer-token invocations exec directly on the\n# customer's own egress, so customer credentials never transit the\n# relay tunnel and gh-to-GHE keeps working.\n# Real customer tokens decide alone, checked first (costs nothing):\n# gh sends GH_TOKEN/GITHUB_TOKEN proactively, and the GHE-scoped\n# enterprise pair means gh may target a GHE host in ways the checks\n# below cannot see (e.g. a URL positional arg) \u{2014} never route any of\n# them through the tunnel.\n{}{proxy_lines}# NO_PROXY cleared: an ambient runner-host NO_PROXY covering\n# github.com would make gh skip the relay and send the literal dummy\n# token to the real GitHub API (hard 401).\n{proxy_env}NO_PROXY='' no_proxy='' \\\nSSL_CERT_FILE='{ca_text}' \\\nGH_TOKEN='{TOKEN_PLACEHOLDER}' GITHUB_TOKEN='{TOKEN_PLACEHOLDER}' \\\nexec '{gh}' \"$@\"\n",
        direct_unless_github(&gh)
    );
    write_file(&path, &text, 0o755).map_err(|e| e.to_string())?;
    remove_at_exit_shim(&path, &text);
    debug(&format!("[agent-proxy] governed git: gh shim at {} -> {gh}", path.display()));
    Ok(Some(Shim { dir, standin: false, enterprise: false, any_host: false, no_jq: false }))
}

fn append_git_config(route: &Route, ca: &Path) -> Result<bool, String> {
    let proxy = match route {
        Route::Relay(port) => format!("http://127.0.0.1:{port}"),
        Route::Standalone => return Ok(false),
    };
    let Some(file) = env("GIT_CONFIG_GLOBAL").filter(|v| !v.is_empty()) else {
        debug("[agent-proxy] governed git config arm set but GIT_CONFIG_GLOBAL is unset; skipping (refusing to write a shared global config)");
        return Ok(false);
    };
    write_git_config(Path::new(&file), &proxy, ca, &governed_hosts(), ssh_rewrite())
}

fn write_git_config(file: &Path, proxy: &str, ca: &Path, hosts: &[String], ssh_rewrite: bool) -> Result<bool, String> {
    let file = file.display().to_string();
    let ca = ca.to_string_lossy();
    if [ca.as_ref(), proxy].iter().any(|text| text.contains(['\n', '\r', '"'])) {
        debug("[agent-proxy] governed git: the CA bundle path or the proxy URL contains a newline or quote; skipping git config arm");
        return Ok(false);
    }
    let hosts = hosts.to_vec();
    if hosts.is_empty() {
        debug("[agent-proxy] governed git: the governed-host list carried no usable host; skipping git config arm");
        return Ok(false);
    }
    let mut lines = vec![GIT_BLOCK_START.to_string()];
    for host in &hosts {
        lines.push(format!("[http \"https://{host}/\"]"));
        lines.push(format!("\tproxy = {proxy}"));
        lines.push(format!("\tsslCAInfo = {ca}"));
        lines.push("\tproactiveAuth = none".into());
        if host != GITHUB {
            lines.extend(["\textraHeader =".to_string(), "\tcookieFile =".to_string()]);
        }
        lines.push(format!("[credential \"https://{host}/\"]"));
        if host != GITHUB {
            lines.extend(["\thelper =".to_string(), format!("\thelper = {NO_CREDENTIAL_HELPER}")]);
        }
        lines.push("\tinteractive = false".into());
        if host == GITHUB && ssh_rewrite {
            lines.push(format!("[url \"https://{GITHUB}/\"]"));
            lines.extend([format!("\tinsteadOf = git@{GITHUB}:"), format!("\tinsteadOf = ssh://git@{GITHUB}/")]);
        }
    }
    lines.push(GIT_BLOCK_END.into());
    let mut text = match std::fs::read_to_string(&file) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error.to_string()),
    };
    if let Some(start) = text.find(GIT_BLOCK_START) {
        text = match text[start..].find(GIT_BLOCK_END) {
            Some(end) => {
                let after = &text[start + end + GIT_BLOCK_END.len()..];
                format!("{}{}", &text[..start], after.strip_prefix('\n').unwrap_or(after))
            }
            None => text[..start].to_string(),
        };
    }
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    write_file(Path::new(&file), &format!("{text}{}\n", lines.join("\n")), 0o600).map_err(|e| e.to_string())?;
    let noun = if hosts.len() == 1 { "host" } else { "hosts" };
    debug(&format!("[agent-proxy] governed git: relay routing for {} governed {noun} appended to {file}", hosts.len()));
    Ok(true)
}

fn pem_blocks(text: &str) -> Vec<&str> {
    let re = regex::Regex::new(r"-----BEGIN CERTIFICATE-----[\s\S]*?-----END CERTIFICATE-----").expect("pattern");
    re.find_iter(text).map(|m| m.as_str()).collect()
}

fn parses(block: &str) -> bool {
    use base64::Engine;
    let body: String = block.trim_start_matches("-----BEGIN CERTIFICATE-----").trim_end_matches("-----END CERTIFICATE-----").chars().filter(|c| !c.is_whitespace()).collect();
    base64::engine::general_purpose::STANDARD.decode(body).is_ok_and(|der| der.len() > 4 && der[0] == 0x30)
}

pub(crate) fn served_ca(text: &str) -> Result<String, &'static str> {
    if text.len() > CA_ANSWER_MAX {
        return Err("ca-cert response is larger than any certificate bundle");
    }
    let blocks = pem_blocks(text);
    if blocks.is_empty() {
        return Err("ca-cert response contains no certificate");
    }
    if !blocks.iter().all(|b| parses(b)) {
        return Err("ca-cert response contains a certificate that does not parse");
    }
    let re = regex::Regex::new(r"-----BEGIN CERTIFICATE-----[\s\S]*?-----END CERTIFICATE-----").expect("pattern");
    if re.replace_all(text, "").contains("-----BEGIN") {
        return Err("ca-cert response has PEM framing outside its certificates (truncated, or not a certificate bundle)");
    }
    Ok(text.to_string())
}

fn env_ca(value: &str) -> Result<String, String> {
    use base64::Engine;
    let text = value.trim();
    if text.is_empty() {
        return Err("empty".into());
    }
    if !text.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=')) {
        return Err("not base64".into());
    }
    let bytes = base64::engine::general_purpose::STANDARD.decode(text).or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(text.trim_end_matches('='))).unwrap_or_default();
    if bytes.is_empty() || bytes.len() > ENV_CA_MAX {
        return Err(format!("decoded to {} bytes", bytes.len()));
    }
    let pem = String::from_utf8_lossy(&bytes).into_owned();
    let blocks = pem_blocks(&pem);
    if blocks.is_empty() {
        return Err("no certificate block".into());
    }
    if !blocks.iter().all(|b| parses(b)) {
        return Err("a certificate block does not parse".into());
    }
    Ok(blocks.join("\n") + "\n")
}

fn deny_filtered(text: &str) -> String {
    crate::api::ca_certs::filter(text, "agent proxy trust", &crate::api::ca_certs::CLI_DENY).text
}

fn customer_cas(system: &str, bundle: &Path) -> String {
    let mut seen: std::collections::HashSet<String> = pem_blocks(system).into_iter().map(str::to_string).collect();
    let mut read_paths: Vec<String> = Vec::new();
    let mut folded = Vec::new();
    for name in CA_VARIABLES {
        let Some(path) = child_var(name) else { continue };
        if Path::new(&path) == bundle || read_paths.contains(&path) || SYSTEM_BUNDLES.contains(&path.as_str()) {
            continue;
        }
        read_paths.push(path.clone());
        let text = match std::fs::metadata(&path) {
            Ok(meta) if meta.is_file() && meta.len() <= CUSTOMER_CA_MAX => match std::fs::read_to_string(&path) {
                Ok(text) => text,
                Err(error) => {
                    debug(&format!("[agent-proxy] could not read customer CA bundle from {name}: {error}"));
                    continue;
                }
            },
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                debug(&format!("[agent-proxy] could not read customer CA bundle from {name}: {error}"));
                continue;
            }
        };
        let mut count = 0;
        for block in pem_blocks(&text) {
            if seen.insert(block.to_string()) {
                folded.push(block.to_string());
                count += 1;
            }
        }
        if count > 0 {
            debug(&format!("[agent-proxy] folded {count} customer CA cert(s) from {name} into the relay bundle"));
        }
    }
    if folded.is_empty() {
        return String::new();
    }
    deny_filtered(&folded.join("\n"))
}

#[derive(Debug)]
enum Attempt {
    Ok,
    Retry { detail: String, retry_after: Option<String> },
    Fatal { built_in_gh: Option<&'static str> },
    Stale,
}

async fn fetch_ca(base: &str, budget: Duration, tries: u32) -> Result<String, Attempt> {
    let url = format!("{base}{AGENT_PROXY_PATH}/ca-cert");
    let client = crate::runtime_env::http_builder().build().map_err(|e| Attempt::Retry { detail: format!("ca-cert fetch exhausted ({e})"), retry_after: None })?;
    let deadline = tokio::time::Instant::now() + budget;
    let (mut last, mut retry_after) = (String::new(), None);
    for _ in 0..tries {
        retry_after = None;
        let sent = tokio::time::timeout_at(deadline, client.get(&url).send()).await;
        let response = match sent {
            Err(_) => {
                last = "The operation timed out.".into();
                break;
            }
            Ok(Err(error)) => {
                last = error.to_string();
                continue;
            }
            Ok(Ok(response)) => response,
        };
        let status = response.status().as_u16();
        if status >= 500 || status == 408 || status == 429 {
            last = format!("status {status}");
            retry_after = response.headers().get("retry-after").and_then(|v| v.to_str().ok()).map(str::to_string);
            continue;
        }
        if !response.status().is_success() {
            debug(&format!("[agent-proxy] ca-cert fetch {status}; proxy disabled"));
            return Err(Attempt::Fatal { built_in_gh: None });
        }
        let body = match tokio::time::timeout_at(deadline, response.bytes()).await {
            Ok(Ok(body)) => body,
            Ok(Err(error)) => {
                last = error.to_string();
                continue;
            }
            Err(_) => {
                last = "The operation timed out.".into();
                break;
            }
        };
        let text = String::from_utf8_lossy(&body[..body.len().min(CA_ANSWER_MAX + 1)]).into_owned();
        match served_ca(&text) {
            Ok(ca) => return Ok(ca),
            Err(problem) => last = problem.into(),
        }
    }
    Err(Attempt::Retry { detail: format!("ca-cert fetch exhausted ({last})"), retry_after })
}

fn write_bundle(local: &str, served: &str, path: &Path) -> Result<(), Attempt> {
    let written = path.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|()| write_file(path, &format!("{local}\n{served}"), 0o644));
    written.map_err(|error| {
        let detail = format!("ca-bundle write failed ({error})");
        if matches!(error.kind(), std::io::ErrorKind::StorageFull | std::io::ErrorKind::WouldBlock | std::io::ErrorKind::ResourceBusy) {
            Attempt::Retry { detail, retry_after: None }
        } else {
            debug(&format!("[agent-proxy] {detail}; proxy disabled"));
            Attempt::Fatal { built_in_gh: None }
        }
    })
}

fn write_secret(ca: &Path, port: u16, secret: &str) -> bool {
    use std::io::Write;
    use crate::platform::OpenOptionsExt;
    let path = ca.parent().unwrap_or(Path::new("")).join("relay-caller-secret");
    let _ = std::fs::remove_file(&path);
    let written = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path).and_then(|mut file| {
        file.write_all(format!("{port}:{secret}").as_bytes())?;
        if crate::platform::mode(&file.metadata()?) & 0o77 != 0 {
            return Err(std::io::Error::other("other accounts can read the file"));
        }
        Ok(())
    });
    match written {
        Ok(()) => {
            runtime().secret = Some((path, secret.to_string()));
            true
        }
        Err(error) => {
            let code = crate::plugin_eval::errno_code(&error).unwrap_or_else(|| error.to_string());
            debug(&format!("[agent-proxy] could not write the relay's caller secret for this account alone ({code})"));
            let _ = std::fs::remove_file(&path);
            false
        }
    }
}

pub(crate) fn secret_proves(head: &str, secret: &str) -> bool {
    use base64::Engine;
    use sha2::Digest;
    let re = regex::Regex::new(r"(?imR)^proxy-authorization:[ \t]*basic[ \t]+(\S+)[ \t]*$").expect("pattern");
    let given = re.captures(head).map(|c| c[1].to_string()).unwrap_or_default();
    let decoded = String::from_utf8_lossy(&base64::engine::general_purpose::STANDARD.decode(given).unwrap_or_default()).into_owned();
    let presented = decoded.split_once(':').map(|(_, rest)| rest.to_string()).unwrap_or_default();
    let (a, b) = (sha2::Sha256::digest(presented.as_bytes()), sha2::Sha256::digest(secret.as_bytes()));
    let differ = a.iter().zip(b.iter()).fold(0u8, |acc, (x, y)| acc | (x ^ y));
    differ == 0 && !secret.is_empty()
}

fn new_secret() -> String {
    use ring::rand::SecureRandom;
    let mut bytes = [0u8; 32];
    let _ = ring::rand::SystemRandom::new().fill(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn remove_at_exit_shim(path: &Path, text: &str) {
    runtime().shim = Some((path.to_path_buf(), text.to_string()));
    register_exit();
}

#[cfg(unix)]
extern "C" fn at_exit() {
    let Ok(held) = RUNTIME.try_lock() else { return };
    if let Some((path, text)) = &held.shim {
        if read_shim(path) == *text {
            let _ = std::fs::remove_file(path);
        }
    }
    if let Some((path, secret)) = &held.secret {
        let current = std::fs::read_to_string(path).unwrap_or_default();
        if current.split(':').nth(1) == Some(secret.as_str()) {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn register_exit() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    // SAFETY: `at_exit` is a plain `extern "C"` function with no arguments.
    #[cfg(unix)]
    ONCE.call_once(|| unsafe {
        libc::atexit(at_exit);
    });
    #[cfg(not(unix))]
    ONCE.call_once(|| {});
}

fn governed_note(ca: &Path, readme: Option<&Path>, state: &State) -> String {
    let readme_words = readme.map(|r| format!("use the Read tool on {} and ", r.display())).unwrap_or_default();
    let standin = state.gh_standin;
    let and_gh = if standin { " and gh" } else { "" };
    let mut text = format!(
        "GitHub access for git{and_gh} goes through a pre-configured session proxy (CA bundle: {}) via per-session git config{}; other network traffic uses this machine's own egress. If {} against github.com (TLS or HTTP errors, or a transfer cut off with connection reset / unexpected disconnect), {readme_words}check the git config file named by $GIT_CONFIG_GLOBAL; never disable TLS verification or remove the proxy/sslCAInfo entries there.",
        ca.display(),
        if standin { " and a gh PATH shim" } else { "" },
        if standin { "git or gh fail" } else { "git fails" },
    );
    if state.gh_shim_dir.is_some() && !standin {
        text.push_str(" `gh` in a Bash command is this machine's own GitHub CLI, with its own sign-in and network path.");
    }
    text
}

fn gh_variant(state: &State) -> Option<String> {
    state.gh_standin.then(|| {
        let parts = [Some("builtin-api"), state.enterprise.then_some("enterprise"), state.any_host.then_some("any-host"), state.no_jq.then_some("no-jq"), state.governed_git_tools.then_some("runner"), state.gh_only.then_some("gh-only")];
        parts.into_iter().flatten().collect::<Vec<_>>().join("+")
    })
}

pub(crate) fn gh_line(variant: &str) -> Option<String> {
    let mut parts = variant.split('+');
    if parts.next() != Some("builtin-api") {
        return None;
    }
    let rest: Vec<&str> = parts.collect();
    let has = |word: &str| rest.contains(&word);
    let enterprise = has("enterprise");
    let mut text = String::from("`gh` here is Claude Code's built-in GitHub client, not the GitHub CLI (none was found on this machine when the session started). `gh api <REST endpoint>` works against github.com");
    if enterprise {
        text.push_str(" and, with `--hostname <host>`, the GitHub Enterprise Server hosts this session's GitHub proxy serves");
    }
    if has("runner") {
        text.push_str(if has("gh-only") {
            ", through this session's GitHub proxy, which adds the session's GitHub sign-in if it has one (run `gh api --help` for its flags)."
        } else {
            ", already authenticated through this session's GitHub proxy (run `gh api --help` for its flags)."
        });
    } else {
        if has("any-host") {
            text.push_str(", or against the GitHub Enterprise host of this checkout's remote (or `--hostname <host>`), through this session's GitHub proxy, which supplies the credential for the hosts and repositories this session is connected to");
        } else {
            text.push_str(if enterprise { ", through that proxy," } else { " through this session's GitHub proxy," });
            text.push_str(" which supplies the credential for the repositories this session can reach");
        }
        text.push_str(" (run `gh api --help` for its flags). This holds even if an earlier instruction in this prompt says you have no `gh` CLI or GitHub API access; where the prompt tells you to prefer GitHub MCP tools, keep preferring them. A 403 from the proxy says what this session lacks; retrying does not fix it.");
    }
    text.push_str(" Other gh commands are not available: use `gh api` (the error from a common one, such as `gh pr view` or `gh run list`, names its `gh api` form).");
    if has("no-jq") {
        text.push_str(" `--jq` is unavailable because jq is not installed: run without it and pipe the output to a JSON tool that is installed.");
    }
    if has("runner") {
        text.push_str(" Do not install a GitHub CLI to get other gh commands: one installed during the session is not routed through this proxy and has no GitHub credentials unless the runner's operator provides them.");
    }
    Some(text)
}

pub(crate) fn prompt_lines() -> Vec<String> {
    let held = runtime();
    held.note.iter().cloned().chain(held.gh_variant.as_deref().and_then(gh_line)).collect()
}

pub(crate) fn child_env() -> Vec<(String, String)> {
    let held = runtime();
    let state = &held.state;
    if !state.enabled || !state.governed_git_tools {
        return Vec::new();
    }
    let Some(dir) = &state.gh_shim_dir else { return Vec::new() };
    let dir = dir.to_string_lossy().into_owned();
    let path = env("PATH").unwrap_or_default();
    let value = if path.is_empty() {
        dir
    } else if state.gh_standin {
        format!("{path}{PATH_DELIMITER}{dir}")
    } else {
        format!("{dir}{PATH_DELIMITER}{path}")
    };
    vec![("PATH".into(), value)]
}

pub(crate) fn gh_standin_dir() -> Option<PathBuf> {
    let held = runtime();
    (held.state.enabled && held.state.gh_standin).then(|| held.state.gh_shim_dir.clone()).flatten()
}

#[derive(Clone)]
struct Plan {
    generation: u64,
    session_id: String,
    base_url: String,
    ca_bundle_path: PathBuf,
    local_ca: String,
    has_system_ca: bool,
    governed_git_tools: bool,
    gh_only: bool,
    selective: Option<Vec<String>>,
    no_proxy: String,
    env_ca: Option<String>,
    ca_source: &'static str,
    limits: relay::Limits,
    token_file: Option<PathBuf>,
}

pub(crate) async fn init() {
    runtime().told_of_built_in_gh = false;
    bring_up().await;
    if offered() && !runtime().told_of_built_in_gh {
        report(true, "offer_set_aside");
    }
}

async fn bring_up() {
    for name in ["AGENT_PROXY_URL", "AGENT_PROXY_AUTH_TOKEN"] {
        crate::runtime_env::remove_var(name);
    }
    let mode = env("CCR_AGENT_PROXY_RELAY_MODE");
    let include = env("CCR_AGENT_PROXY_INCLUDE_HOSTS");
    let max_busy = env("CCR_AGENT_PROXY_MAX_BUSY_TUNNELS");
    let limits_off = flag("CCR_AGENT_PROXY_CONNECTION_LIMITS_DISABLED");
    let short_pool = flag("CCR_AGENT_PROXY_LONG_POOL_IDLE_DISABLED");
    let local_only = flag("CCR_AGENT_PROXY_NO_PROXY_LOCAL_ONLY");
    let env_ca_text = env("CCR_AGENT_PROXY_CA_CERT_B64");
    for name in ["CCR_AGENT_PROXY_RELAY_MODE", "CCR_AGENT_PROXY_INCLUDE_HOSTS", "CCR_AGENT_PROXY_RECEIVE_GATE_DISABLED", "CCR_AGENT_PROXY_UPLOAD_GATE_DISABLED", "CCR_AGENT_PROXY_CA_CERT_B64"] {
        crate::runtime_env::remove_var(name);
    }
    if !crate::env_registry::env_bool("CLAUDE_CODE_REMOTE") {
        return;
    }
    if not_the_sessions_own() {
        debug("[agent-proxy] not the session's own claude: the session's relay carries its git, and none is started here");
        if flag("CLAUDE_CODE_AGENT_PROXY_GH_SHIM") {
            inherit_shim(&ca_bundle_path()).await;
        }
        return;
    }
    if mode.as_deref() == Some(STANDALONE_MODE) {
        debug("[agent-proxy] the agent proxy standalone relay mode is set; hosted relay not started");
        return;
    }
    let gh_only_now = gh_only();
    if !flag("CCR_AGENT_PROXY_ENABLED") && !gh_only_now {
        return;
    }
    let selective_hosts = selective(mode.as_deref(), include.as_deref());
    let ca_path = ca_bundle_path();
    if gh_only_now && !gh_may_be_set_up(&ca_path, selective_hosts.as_deref()).await {
        return;
    }
    let Some(session_id) = env("CLAUDE_CODE_REMOTE_SESSION_ID").filter(|v| !v.is_empty()) else {
        debug("[agent-proxy] CLAUDE_CODE_REMOTE_SESSION_ID unset; proxy disabled");
        report_failed(gh_only_now);
        return;
    };
    let file_token = match std::fs::read_to_string(TOKEN_FILE) {
        Ok(text) => Some(text.trim().to_string()).filter(|t| !t.is_empty()).map(|t| (true, t)).or(Some((true, String::new()))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            debug(&format!("[agent-proxy] token read failed: {error}"));
            None
        }
    };
    let existed = file_token.is_some();
    let token = file_token.map(|(_, t)| t).filter(|t| !t.is_empty()).or_else(session_token);
    if token.is_none() {
        debug("[agent-proxy] no session token; proxy disabled");
        report_failed(gh_only_now);
        return;
    }
    debug(&format!("[agent-proxy] token via {}", if existed { TOKEN_FILE } else { "sessionIngressAuth" }));
    let governed = governed_git_tools();
    if !governed {
        // A relay for all of the session's traffic is Anthropic's cloud's.
        return;
    }
    let base = base_url();
    let system = SYSTEM_BUNDLES.iter().find_map(|path| std::fs::read_to_string(path).ok()).unwrap_or_default();
    let filtered = deny_filtered(&system);
    let customer = customer_cas(&filtered, &ca_path);
    let local = if customer.is_empty() { filtered.clone() } else { format!("{filtered}\n{customer}") };
    let mut env_ca_pem = None;
    if let Some(value) = env_ca_text {
        if crate::config::essential_traffic_only() {
            debug("[agent-proxy] CCR_AGENT_PROXY_CA_CERT_B64 ignored: essential traffic only; fetching the CA as before");
        } else {
            match env_ca(&value) {
                Ok(pem) => env_ca_pem = Some(pem),
                Err(reason) => debug(&format!("[agent-proxy] CCR_AGENT_PROXY_CA_CERT_B64 ignored: {reason}; fetching the CA instead")),
            }
        }
    }
    if mode.as_deref() == Some("selective") {
        match &selective_hosts {
            Some(hosts) => debug(&format!("[agent-proxy] selective relay: {} include hosts; unlisted use normal networking", hosts.len())),
            None => debug("[agent-proxy] CCR_AGENT_PROXY_RELAY_MODE=selective but include-host list is empty/unparsable \u{2014} FAIL-CLOSED to tunnel-all"),
        }
    }
    let mut limits = relay::Limits::default();
    if let Ok(text) = std::fs::read_to_string("/proc/self/limits") {
        if let Some(open) = regex::Regex::new(r"(?m)^Max open files\s+(\d+)").expect("pattern").captures(&text).and_then(|c| c[1].parse::<usize>().ok()) {
            limits.max_client_connections = Some(8192usize.min(open * 3 / 8));
        }
    }
    if limits_off {
        limits.max_client_connections = None;
        limits.request_head_timeout = None;
    }
    if short_pool {
        limits.pool_idle_ttl = Duration::from_millis(10_000);
        limits.pool_max = 4;
    }
    if max_busy.is_some() {
        debug("[agent-proxy] CCR_AGENT_PROXY_MAX_BUSY_TUNNELS is set; this build carries every tunnel at once");
    }
    let plan = Plan {
        generation: runtime().generation,
        session_id,
        base_url: base,
        ca_bundle_path: ca_path,
        has_system_ca: !filtered.is_empty(),
        local_ca: local,
        governed_git_tools: governed,
        gh_only: gh_only_now,
        no_proxy: if local_only { "localhost,127.0.0.1,::1".into() } else if selective_hosts.is_some() { NO_PROXY_SELECTIVE.into() } else { NO_PROXY.into() },
        selective: selective_hosts,
        ca_source: if env_ca_pem.is_some() { "env" } else { "fetch" },
        env_ca: env_ca_pem,
        limits,
        token_file: existed.then(|| PathBuf::from(TOKEN_FILE)),
    };
    let first = attempt(&plan, 1, None).await;
    settle(&plan, &first, true);
    if let Attempt::Retry { .. } = first {
        tokio::spawn(retry_loop(plan, first));
    }
}

async fn gh_may_be_set_up(ca: &Path, selective: Option<&[String]>) -> bool {
    let no = |why: &str, word: &str| {
        debug(&format!("[agent-proxy] the built-in gh is not offered: {why}"));
        report(true, word);
        false
    };
    if let Some(word) = withheld() {
        return no(withheld_words(word), word);
    }
    if !carries_api_of(selective, GITHUB) {
        return no("this pool's selective relay does not carry GitHub's API host", "relay_leaves_github_out");
    }
    match probe("gh PATH probe", "gh", ca.parent().unwrap_or(Path::new("")).join("bin")).await {
        Err(detail) => no(&detail, "path_search_failed"),
        Ok(Some(_)) => no("a gh is installed, and is left alone", "gh_installed"),
        Ok(None) => true,
    }
}

async fn inherit_shim(ca: &Path) {
    let generation = runtime().generation;
    let shim = match write_gh_shim(None, ca, None, false).await {
        Ok(shim) => shim,
        Err(error) => {
            debug(&format!("[agent-proxy] the session's gh shim is not used: {error}"));
            None
        }
    };
    let Some(shim) = shim else { return };
    let mut held = runtime();
    if held.generation != generation {
        return;
    }
    held.state = State {
        enabled: true,
        ca_bundle_path: Some(ca.to_path_buf()),
        no_proxy: NO_PROXY.into(),
        governed_git_tools: true,
        gh_shim_dir: Some(shim.dir),
        gh_standin: shim.standin,
        enterprise: shim.enterprise,
        any_host: shim.any_host,
        no_jq: shim.no_jq,
        ..State::default()
    };
    held.gh_variant = gh_variant(&held.state);
}

fn superseded(generation: u64) -> bool {
    let held = runtime();
    held.generation != generation || held.state.enabled
}

async fn attempt(plan: &Plan, attempt: u32, held: Option<std::net::TcpListener>) -> Attempt {
    if plan.gh_only {
        if let Some(word) = withheld() {
            return Attempt::Fatal { built_in_gh: Some(word) };
        }
    }
    let served = match &plan.env_ca {
        Some(ca) => ca.clone(),
        None => {
            let (budget, tries) = if attempt == 1 { (5000, 3) } else { (15000, 1) };
            match fetch_ca(&plan.base_url, Duration::from_millis(budget), tries).await {
                Ok(ca) => ca,
                Err(outcome) => return outcome,
            }
        }
    };
    if let Err(outcome) = write_bundle(&plan.local_ca, &served, &plan.ca_bundle_path) {
        return outcome;
    }
    let ws_url = format!("{}{AGENT_PROXY_PATH}/ws", plan.base_url.replacen("http", "ws", 1));
    let secret = plan.gh_only.then(new_secret);
    let fallback_token = session_token().unwrap_or_default();
    let token: Arc<dyn Fn() -> String + Send + Sync> = Arc::new(move || session_token().unwrap_or_else(|| fallback_token.clone()));
    let status_plan = plan.clone();
    let status: relay::Status = Arc::new(move || status_fields(&status_plan));
    let config = relay::Config {
        ws_url,
        session_id: plan.session_id.clone(),
        token,
        selective: plan.selective.clone(),
        carries_only: plan.gh_only.then(|| relay::CarriesOnly { hosts: vec![GITHUB_API.into()], ports: vec![443] }),
        caller_secret: secret.clone(),
        may_send: plan.gh_only.then(|| Arc::new(|| withheld().is_none()) as Arc<dyn Fn() -> bool + Send + Sync>),
        status,
        limits: plan.limits.clone(),
    };
    let relay = match relay::start(config, held).await {
        Ok(relay) => relay,
        Err(error) => {
            debug(&format!("[agent-proxy] relay start failed: {error}; proxy disabled"));
            return Attempt::Fatal { built_in_gh: None };
        }
    };
    if let Some(secret) = &secret {
        if !write_secret(&plan.ca_bundle_path, relay.port, secret) {
            relay.stop();
            return Attempt::Fatal { built_in_gh: Some("secret_not_written") };
        }
        register_exit();
    }
    if superseded(plan.generation) {
        relay.stop();
        return if runtime().generation != plan.generation { Attempt::Stale } else { Attempt::Retry { detail: "shutdown claimed during bring-up".into(), retry_after: None } };
    }
    let port = relay.port;
    let mut state = State {
        enabled: true,
        port: Some(port),
        ca_bundle_path: Some(plan.ca_bundle_path.clone()),
        has_system_ca: plan.has_system_ca,
        bundle_covers_every_host: plan.has_system_ca,
        no_proxy: plan.no_proxy.clone(),
        selective: plan.selective.is_some(),
        governed_git_tools: plan.governed_git_tools,
        gh_only: plan.gh_only,
        ..State::default()
    };
    let route = Route::Relay(port);
    let git_config = flag("CLAUDE_CODE_AGENT_PROXY_GIT_CONFIG") && !plan.gh_only;
    if git_config {
        if let Err(error) = append_git_config(&route, &plan.ca_bundle_path) {
            debug(&format!("[agent-proxy] governed git config append failed: {error}"));
        }
    }
    if flag("CLAUDE_CODE_AGENT_PROXY_GH_SHIM") || plan.gh_only {
        match write_gh_shim(Some(&route), &plan.ca_bundle_path, plan.selective.as_deref(), plan.gh_only).await {
            Ok(Some(shim)) => {
                state.gh_shim_dir = Some(shim.dir);
                state.gh_standin = shim.standin;
                state.enterprise = shim.enterprise;
                state.any_host = shim.any_host;
                state.no_jq = shim.no_jq;
            }
            Ok(None) => {}
            Err(error) => debug(&format!("[agent-proxy] gh shim write failed: {error}")),
        }
    }
    {
        let mut held = runtime();
        if held.generation != plan.generation {
            relay.stop();
            return Attempt::Stale;
        }
        held.state = state.clone();
        held.relay = Some(relay);
    }
    if plan.gh_only && !state.gh_standin {
        runtime().reset();
        let installed = probe("gh PATH probe", "gh", plan.ca_bundle_path.parent().unwrap_or(Path::new("")).join("bin")).await;
        return Attempt::Fatal { built_in_gh: Some(if matches!(installed, Ok(Some(_))) { "gh_installed" } else { "not_written" }) };
    }
    if let Some(relay) = &runtime().relay {
        relay.run_startup_checks();
    }
    {
        let mut held = runtime();
        held.gh_variant = gh_variant(&state);
        held.note = Some(if plan.gh_only { GH_ONLY_NOTE.to_string() } else { governed_note(&plan.ca_bundle_path, None, &state) });
    }
    debug(&format!("[agent-proxy] enabled on 127.0.0.1:{port} (CA from {})", plan.ca_source));
    if !plan.gh_only {
        let readme = plan.ca_bundle_path.parent().unwrap_or(Path::new("")).join("README.md");
        match std::fs::write(&readme, readme_text(port, &plan.ca_bundle_path)) {
            Ok(()) => {
                let mut held = runtime();
                if held.generation == plan.generation {
                    held.note = Some(governed_note(&plan.ca_bundle_path, Some(&readme), &state));
                }
            }
            Err(error) => debug(&format!("[agent-proxy] README write failed: {error}")),
        }
    }
    if plan.ca_source == "env" {
        tokio::spawn(reconcile(plan.clone(), served));
    }
    if let Some(path) = &plan.token_file {
        if std::fs::remove_file(path).is_err() {
            debug("[agent-proxy] token file unlink failed");
        }
    }
    Attempt::Ok
}

fn status_fields(plan: &Plan) -> Map<String, Value> {
    let held = runtime();
    let state = &held.state;
    let mut out = Map::new();
    out.insert("enabled".into(), json!(state.enabled));
    if let Some(port) = state.port {
        out.insert("port".into(), json!(port));
    }
    if plan.gh_only {
        out.insert("noProxy".into(), json!(state.no_proxy));
        out.insert("hasSystemCa".into(), json!(state.has_system_ca));
        out.insert("ghOnly".into(), json!(true));
        out.insert("ghStandin".into(), json!(state.gh_standin));
        out.insert("ghStandinNoJq".into(), json!(state.no_jq));
        out.insert("carriesOnlyHosts".into(), json!([GITHUB_API]));
        out.insert("carriesOnlyPorts".into(), json!([443]));
        return out;
    }
    if let Some(ca) = &state.ca_bundle_path {
        out.insert("caBundlePath".into(), json!(ca.to_string_lossy()));
    }
    out.insert("hasSystemCa".into(), json!(state.has_system_ca));
    out.insert("bundleCoversEveryHost".into(), json!(state.bundle_covers_every_host));
    out.insert("noProxy".into(), json!(state.no_proxy));
    out.insert("selective".into(), json!(state.selective));
    out.insert("governedGitTools".into(), json!(state.governed_git_tools));
    if let Some(dir) = &state.gh_shim_dir {
        out.insert("ghShimDir".into(), json!(dir.to_string_lossy()));
        out.insert("ghStandin".into(), json!(state.gh_standin));
        out.insert("ghStandinEnterprise".into(), json!(state.enterprise));
        out.insert("ghStandinAnyHost".into(), json!(state.any_host));
        out.insert("ghStandinNoJq".into(), json!(state.no_jq));
    }
    if let Some(ca) = &state.ca_bundle_path {
        out.insert("readmePath".into(), json!(ca.parent().unwrap_or(Path::new("")).join("README.md").to_string_lossy()));
    }
    out.insert("gitConfigInjection".into(), json!(git_config_injection()));
    out.insert("gitSshRewrite".into(), json!(git_config_injection() && ssh_rewrite()));
    out
}

fn settle(plan: &Plan, outcome: &Attempt, first: bool) {
    match outcome {
        Attempt::Ok => report(plan.gh_only, "set_up"),
        Attempt::Fatal { built_in_gh: Some(word @ ("gh_installed" | "essential_traffic_only" | "third_party_provider" | "github_tools_denied")) } => report(plan.gh_only, word),
        Attempt::Fatal { .. } => report_failed(plan.gh_only),
        Attempt::Stale if first => report_failed(plan.gh_only),
        Attempt::Retry { .. } if first => report(plan.gh_only, "still_trying"),
        _ => {}
    }
}

fn retry_delay(attempt: u32, retry_after: Option<&str>) -> Duration {
    use ring::rand::SecureRandom;
    let mut byte = [0u8; 1];
    let _ = ring::rand::SystemRandom::new().fill(&mut byte);
    let jitter = 1.0 + f64::from(byte[0]) / 255.0 * 0.25;
    let base = (500u64 << (attempt.saturating_sub(2)).min(20)).min(RETRY_CAP_MS) as f64 * jitter;
    let asked = retry_after.and_then(|v| v.trim().parse::<u64>().ok()).map(|s| (s * 1000).min(RETRY_CAP_MS) as f64);
    Duration::from_millis(asked.map_or(base, |asked| asked.max(base)).min(RETRY_CAP_MS as f64 * 1.25) as u64)
}

async fn retry_loop(plan: Plan, mut last: Attempt) {
    let held_port = std::net::TcpListener::bind(("127.0.0.1", 0)).map_err(|error| debug(&format!("[agent-proxy] no port held: {error}"))).ok();
    let held_port = held_port.and_then(|l| l.local_addr().ok().map(|a| a.port()));
    let started = std::time::Instant::now();
    let mut counted = false;
    for attempt_no in 2u32.. {
        let (detail, retry_after) = match &last {
            Attempt::Retry { detail, retry_after } => (detail.clone(), retry_after.clone()),
            _ => return,
        };
        let wait = retry_delay(attempt_no, retry_after.as_deref());
        debug(&format!("[agent-proxy] {detail}; attempt {attempt_no} in {:.1}s", wait.as_secs_f64()));
        tokio::time::sleep(wait).await;
        if superseded(plan.generation) {
            return;
        }
        let held = held_port.and_then(|port| std::net::TcpListener::bind(("127.0.0.1", port)).ok());
        last = attempt(&plan, attempt_no, held).await;
        settle(&plan, &last, false);
        if !matches!(last, Attempt::Retry { .. }) {
            return;
        }
        if !counted && started.elapsed() >= RETRY_BAD_AFTER {
            counted = true;
            let minutes = (started.elapsed().as_secs_f64() / 60.0).round();
            if let Attempt::Retry { detail, .. } = &last {
                debug(&format!("[agent-proxy] {detail}; still failing after {attempt_no} attempts over {minutes} min \u{2014} counting as exhausted, retrying anyway"));
            }
        }
    }
}

async fn reconcile(plan: Plan, from_env: String) {
    let mut attempt_no = 1u32;
    let fetched = loop {
        if attempt_no > 1 {
            tokio::time::sleep(retry_delay(attempt_no, None)).await;
        }
        if runtime().generation != plan.generation || crate::config::essential_traffic_only() || plan.gh_only && withheld().is_some() {
            return;
        }
        match fetch_ca(&plan.base_url, Duration::from_millis(15_000), 1).await {
            Err(Attempt::Retry { .. }) => attempt_no += 1,
            other => break other,
        }
    };
    let served = match fetched {
        Ok(served) => served,
        Err(_) => {
            debug("[agent-proxy] CA reconcile: the server refused the CA fetch; the bundle keeps the environment's CA");
            return;
        }
    };
    if pem_blocks(&served) == pem_blocks(&from_env) {
        return;
    }
    if write_bundle(&plan.local_ca, &served, &plan.ca_bundle_path).is_err() {
        debug("[agent-proxy] CA reconcile: ca-bundle write failed; the bundle keeps the environment's CA");
        return;
    }
    debug("[agent-proxy] CA reconcile: the served CA differs from the environment; bundle rewritten");
}

fn readme_text(port: u16, ca: &Path) -> String {
    let n = ca.display();
    let o = ca.parent().unwrap_or(Path::new("")).display();
    include_str!("readme.txt").replace("{PORT}", &port.to_string()).replace("{CA}", &n.to_string()).replace("{DIR}", &o.to_string())
}
