use std::io::Write;
use std::time::{Duration, Instant};

use crate::config::{self, LoadedSettings};

pub(crate) fn commit() -> &'static str {
    &config::GIT_SHA[..12]
}

pub(crate) fn sandbox_issue() -> Option<(String, String)> {
    if !cfg!(target_os = "linux") || crate::sandbox::wsl1() {
        return None;
    }
    let tiers = crate::config::settings_sources();
    let platform = crate::platform::platform().as_str();
    let excluded = tiers.iter().filter(|(source, _)| source == "policySettings")
        .filter_map(|(_, settings)| settings.pointer("/sandbox/enabledPlatforms")?.as_array())
        .any(|platforms| !platforms.iter().any(|value| value.as_str() == Some(platform)));
    let configured = || {
        let managed = tiers.iter().filter(|(source, _)| source == "policySettings")
            .find_map(|(_, settings)| settings.pointer("/sandbox/bwrapPath")?.as_str());
        crate::sandbox::programs::BWRAP.find(managed)
    };
    installed_bubblewrap_issue(!excluded && crate::sandbox::Policy::session().enabled, configured, crate::sandbox::bubblewrap_refusal)
}

fn installed_bubblewrap_issue(
    enabled: bool,
    installed: impl FnOnce() -> Option<std::path::PathBuf>,
    trial: impl FnOnce(std::path::PathBuf) -> Option<String>,
) -> Option<(String, String)> {
    if !enabled {
        return None;
    }
    let reason = trial(installed()?)?;
    Some(("Sandbox: bubblewrap is installed but can't start".into(), reason))
}

#[test]
fn doctor_distinguishes_missing_bubblewrap_from_a_failed_trial() {
    let path = std::path::PathBuf::from("/example/managed/bwrap");
    assert!(installed_bubblewrap_issue(false, || panic!("disabled"), |_| panic!("disabled")).is_none());
    assert!(installed_bubblewrap_issue(true, || None, |_| panic!("nothing to try")).is_none());
    assert!(installed_bubblewrap_issue(true, || Some(path.clone()), |_| None).is_none());
    let issue = installed_bubblewrap_issue(true, || Some(path.clone()), |found| {
        assert_eq!(found, path);
        Some("failed to create namespace".to_string())
    }).unwrap();
    assert_eq!(issue.1, "failed to create namespace");
}

pub(crate) fn keychain_issue() -> Option<(String, String)> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let service = "Claude Code-doctor-probe";
    let account = keychain_account();
    let hex: String = b"probe".iter().map(|byte| format!("{byte:02x}")).collect();
    let script = format!("add-generic-password -U -a \"{account}\" -s \"{service}\" -X \"{hex}\"\n");
    let mut child = crate::platform::command("security")
        .arg("-i")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .ok()?;
    let pid = child.id();
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(script.as_bytes());
    }
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(child.wait_with_output());
    });
    let output = match receiver.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(output)) => Some(output),
        _ => {
            let _ = crate::platform::kill(pid as i32, crate::platform::SIGKILL);
            None
        }
    };
    if output.as_ref().is_some_and(|output| output.status.success()) {
        let _ = crate::platform::command("security")
            .args(["delete-generic-password", "-a", &account, "-s", service])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        return None;
    }
    let text = output
        .map(|output| {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            if stderr.is_empty() { String::from_utf8_lossy(&output.stdout).trim().to_string() } else { stderr }
        })
        .unwrap_or_default();
    let detail = text.split('\n').map(str::trim).filter(|line| !line.is_empty()).collect::<Vec<_>>().join("; ");
    let issue = format!(
        "macOS Keychain is not writable{}. Console login will fail to save your API key.",
        if detail.is_empty() { String::new() } else { format!(" ({detail})") }
    );
    if detail.contains("returned 100001") {
        return Some((
            format!("{issue} A login stored in the Keychain can't be renewed here."),
            "In a sandbox, run `mikmik` outside it, or set CLAUDE_CODE_OAUTH_TOKEN from `mikmik setup-token`. Unlocking the Keychain won't help.".into(),
        ));
    }
    Some((
        issue,
        "Run: security unlock-keychain ~/Library/Keychains/login.keychain-db \u{2014} if that doesn't fix it, your login keychain password may be out of sync with your account password: open Keychain Access, select the 'login' keychain, then Edit \u{2192} Change Password for Keychain 'login'.".into(),
    ))
}

fn keychain_account() -> String {
    let user = crate::runtime_env::var("USER").ok().filter(|user| !user.is_empty()).or_else(|| crate::runtime_env::var("LOGNAME").ok()).unwrap_or_else(|| "claude-code-user".into());
    if !user.is_empty() && user.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')) {
        user
    } else {
        "claude-code-user".into()
    }
}

const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

const NOT_FIRST_PARTY: &str = "- Not tested: this session uses a cloud provider or a gateway, or your settings name a gateway, not the Anthropic API";

const TRANSPORT: [&str; 18] = [
    "HTTPS_PROXY", "HTTP_PROXY", "NO_PROXY", "SSL_CERT_FILE", "SSL_CERT_DIR", "ALL_PROXY", "NPM_CONFIG_HTTPS_PROXY",
    "NPM_CONFIG_HTTP_PROXY", "NPM_CONFIG_PROXY", "NODE_EXTRA_CA_CERTS", "CLAUDE_CODE_CERT_STORE",
    "CLAUDE_CODE_DISABLE_LOOPED_CROSS_CERT_DROP", "CLAUDE_CODE_DISABLE_SELF_NAMED_CERT_DROP", "CLAUDE_CODE_CLIENT_CERT",
    "CLAUDE_CODE_CLIENT_KEY", "CLAUDE_CODE_CLIENT_KEY_PASSPHRASE", "NODE_TLS_REJECT_UNAUTHORIZED",
    "BUN_TLS_REFUSE_DISTRUSTED_KEYS",
];

fn names_a_route(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "ANTHROPIC_BASE_URL" | "ANTHROPIC_UNIX_SOCKET" | "ANTHROPIC_PROFILE" | "CLAUDE_CODE_PROXY_RESOLVES_HOSTS" | "ANTHROPIC_AUTH_TOKEN" | "ANTHROPIC_API_KEY"
    ) || TRANSPORT.contains(&upper.as_str())
}

fn source_env_names(settings: &LoadedSettings, source: &str) -> Vec<String> {
    let Some((_, doc)) = settings.per_source.iter().find(|(name, _)| name == source) else {
        return Vec::new();
    };
    if source == "projectSettings" && settings.per_source.iter().any(|(name, _)| name == "userSettings") {
        let project = std::env::current_dir().ok().map(|cwd| config::project_config_root().map_or(cwd.clone(), std::path::Path::to_path_buf).join(".claude"));
        if project.is_some_and(|dir| dir == config::config_dir()) {
            return Vec::new();
        }
    }
    doc.get("env").and_then(serde_json::Value::as_object).map(|env| env.keys().cloned().collect()).unwrap_or_default()
}

fn refusal(settings: &LoadedSettings) -> Option<Vec<String>> {
    let extra = &settings.merged.extra;
    let gateway = extra.get("forceLoginMethod").and_then(serde_json::Value::as_str) == Some("gateway") || extra.contains_key("forceLoginGatewayUrl");
    if crate::tips::provider() != "firstParty" || gateway {
        return Some(vec![NOT_FIRST_PARTY.into()]);
    }
    if crate::managed_settings::policy_unreadable() {
        return Some(vec!["- Not tested: a managed settings source did not load, so MikMik sends no test request".into()]);
    }
    if let Some(line) = crate::managed_settings::doctor_connectivity_refusal() {
        return Some(vec![line]);
    }
    if crate::runtime_env::var_os("ANTHROPIC_UNIX_SOCKET").is_some_and(|socket| !socket.is_empty()) {
        return Some(vec!["- Not tested: API requests go through ANTHROPIC_UNIX_SOCKET, which this test does not use".into()]);
    }
    if crate::oauth::endpoints().is_err() && crate::runtime_env::var_os("CLAUDE_CODE_CUSTOM_OAUTH_URL").is_some_and(|url| !url.is_empty()) {
        return Some(vec!["- Not tested: CLAUDE_CODE_CUSTOM_OAUTH_URL is not an approved endpoint".into()]);
    }
    let held_by_policy: Vec<String> = ["flagSettings", "policySettings"]
        .iter()
        .flat_map(|source| source_env_names(settings, source))
        .map(|name| name.to_ascii_uppercase())
        .collect();
    let mut folder: Vec<String> = Vec::new();
    for name in ["projectSettings", "localSettings"].iter().flat_map(|source| source_env_names(settings, source)) {
        if names_a_route(&name) && !held_by_policy.contains(&name.to_ascii_uppercase()) && !folder.contains(&name) {
            folder.push(name);
        }
    }
    if !folder.is_empty() {
        return Some(vec![format!(
            "- Not tested: this folder's settings set {}, which this run of mikmik doctor may not apply, so a test might not match your sessions",
            folder.join(", ")
        )]);
    }
    if crate::env_registry::js_truthy("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC") {
        return Some(vec!["- Not tested: CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC is set".into()]);
    }
    if ["projectSettings", "localSettings"]
        .iter()
        .flat_map(|source| source_env_names(settings, source))
        .any(|name| name.eq_ignore_ascii_case("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC"))
    {
        return Some(vec!["- Not tested: CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC is set in this folder's settings".into()]);
    }
    if crate::cmd_update::env_truthy("CLAUDE_CODE_ENABLE_PROXY_AUTH_HELPER")
        && extra.get("proxyAuthHelper").is_some()
        && proxy_for(&reqwest::Url::parse("https://api.anthropic.com").ok()?).is_some()
    {
        return Some(vec!["- Not tested: mikmik doctor does not run the proxyAuthHelper, so its requests would lack the proxy's credential".into()]);
    }
    if crate::runtime_env::var_os("ANTHROPIC_BASE_URL").is_none() && crate::wif::profile_base_url().is_some() {
        return Some(vec!["- Not tested: a workload identity profile sets its own base_url, which this test does not use".into()]);
    }
    None
}

fn proxy_for(url: &reqwest::Url) -> Option<(String, String)> {
    let first = |names: &[&str]| names.iter().find_map(|name| crate::runtime_env::var(name).ok().filter(|value| !value.trim().is_empty()).map(|value| (name.to_ascii_uppercase(), value)));
    let found = if url.scheme() == "https" { first(&["HTTPS_PROXY", "https_proxy"]) } else { first(&["HTTP_PROXY", "http_proxy"]) }.or_else(|| first(&["ALL_PROXY", "all_proxy"]))?;
    let exempt = first(&["NO_PROXY", "no_proxy"]).map(|(_, list)| list).unwrap_or_default();
    if crate::hook_kinds::no_proxy_matches(url.host_str()?, &exempt) {
        return None;
    }
    Some(found)
}

fn anthropic_host(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    ["anthropic.com", "claude.ai", "claude.com"].iter().any(|domain| host == *domain || host.ends_with(&format!(".{domain}")))
}

enum Answer {
    Response { status: u16, millis: u128 },
    Timeout,
    Failed { millis: u128, error: reqwest::Error },
}

struct Probe {
    url: String,
    answer: Answer,
    proxy: Option<String>,
}

async fn probe(url: String) -> Probe {
    let started = Instant::now();
    let parsed = reqwest::Url::parse(&url).ok();
    let routed = parsed.as_ref().and_then(proxy_for);
    let mut builder = crate::onboarding::provider::extra_roots(crate::runtime_env::http_builder()).no_proxy();
    if let Some((_, proxy)) = &routed {
        if let Ok(proxy) = reqwest::Proxy::all(proxy.as_str()) {
            builder = builder.proxy(proxy);
        }
    }
    let proxy = routed.map(|(name, _)| name);
    let client = match builder.build() {
        Ok(client) => client,
        Err(error) => return Probe { url, answer: Answer::Failed { millis: started.elapsed().as_millis(), error }, proxy },
    };
    let answer = match client.get(&url).header("user-agent", config::user_agent()).timeout(PROBE_TIMEOUT).send().await {
        Ok(response) => Answer::Response { status: response.status().as_u16(), millis: started.elapsed().as_millis() },
        Err(error) if error.is_timeout() => Answer::Timeout,
        Err(error) => Answer::Failed { millis: started.elapsed().as_millis(), error },
    };
    Probe { url, answer, proxy }
}

fn failure_text(error: &reqwest::Error, sign_in: bool) -> String {
    let code = crate::api::connection_code(error);
    let text = match code {
        Some(_) if !sign_in => crate::api::connection_failure_text(error),
        Some(code) => code.to_string(),
        None => "an unknown error".to_string(),
    };
    match code {
        Some(code) if !text.contains(code) => format!("{text} ({code})"),
        _ => text,
    }
}

pub(crate) async fn connectivity(settings: &LoadedSettings) -> Vec<String> {
    if let Some(lines) = refusal(settings) {
        return lines;
    }
    let Ok(endpoints) = crate::oauth::endpoints() else {
        return vec!["- Not tested: an internal error stopped this test".into()];
    };
    let base = crate::runtime_env::var("ANTHROPIC_BASE_URL").ok().filter(|base| !base.is_empty()).unwrap_or_else(|| endpoints.base_api_url.clone());
    let api = format!("{}/api/hello", base.trim_end_matches('/'));
    let sign_in = reqwest::Url::parse(&endpoints.token_url).map(|url| format!("{}/v1/oauth/hello", url.origin().ascii_serialization())).unwrap_or_default();
    let probes = if cloud_sign_in_possible() { vec![api.clone(), sign_in.clone()] } else { vec![api.clone()] };
    let answers = futures_util::future::join_all(probes.into_iter().map(probe)).await;
    let mut lines = Vec::new();
    let mut all_passed = true;
    for probe in &answers {
        let is_sign_in = probe.url == sign_in;
        let host = reqwest::Url::parse(&probe.url).ok().and_then(|url| url.host_str().map(str::to_string));
        let known = host.as_deref().filter(|host| anthropic_host(host));
        let wrong_status = matches!(probe.answer, Answer::Response { status, .. } if status != 200) && known.is_some();
        let passed = matches!(probe.answer, Answer::Response { .. }) && !wrong_status;
        all_passed &= passed;
        let result = match &probe.answer {
            Answer::Response { status, millis } => format!("answered HTTP {status} in {millis} ms"),
            Answer::Timeout => format!("no answer in {} s", PROBE_TIMEOUT.as_secs()),
            Answer::Failed { millis, error } => format!("failed after {millis} ms: {}", failure_text(error, is_sign_in)),
        };
        lines.push(format!(
            "- {} ({}){}: {result}{}",
            if is_sign_in { "Sign-in" } else { "API" },
            known.unwrap_or("custom host"),
            probe.proxy.as_ref().map(|source| format!(" via {source}")).unwrap_or_default(),
            if wrong_status { " (expected 200)" } else { "" }
        ));
    }
    let base_state = match crate::runtime_env::var("ANTHROPIC_BASE_URL").ok().filter(|base| !base.is_empty()) {
        None => "not set",
        Some(base) if reqwest::Url::parse(&base).ok().and_then(|url| url.host_str().map(anthropic_host)) == Some(true) => "set to an Anthropic host",
        Some(_) => "set to a custom host",
    };
    let set = |name: &str| if crate::runtime_env::var_os(name).is_some_and(|value| !value.is_empty()) { "set" } else { "not set" };
    lines.push(format!(
        "- ANTHROPIC_BASE_URL: {base_state} \u{b7} NODE_EXTRA_CA_CERTS: {} \u{b7} CLAUDE_CODE_CLIENT_CERT: {}",
        set("NODE_EXTRA_CA_CERTS"),
        set("CLAUDE_CODE_CLIENT_CERT")
    ));
    if !all_passed {
        lines.push("  A proxy, firewall, VPN or security software between this machine and the host can cause these results. See https://code.claude.com/docs/en/network-config".into());
    }
    lines
}

fn cloud_sign_in_possible() -> bool {
    let set = |name: &str| crate::runtime_env::var(name).is_ok_and(|value| !value.trim().is_empty());
    !(set("ANTHROPIC_API_KEY") || set("ANTHROPIC_AUTH_TOKEN") || set("CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR"))
}

struct Check {
    label: String,
    ok: bool,
    detail: Option<String>,
}

fn route_reason() -> Option<String> {
    const PREFIX: &str = "Remote Control is only available when using Claude via api.anthropic.com.";
    let provider = crate::tips::provider();
    if provider == "gateway" {
        return Some(format!("{PREFIX} This session uses a Cloud gateway, which does not support Remote Control."));
    }
    if provider != "firstParty" {
        let name = crate::command_availability::provider_label(provider);
        let variable = match provider {
            "bedrock" => "CLAUDE_CODE_USE_BEDROCK",
            "foundry" => "CLAUDE_CODE_USE_FOUNDRY",
            "anthropicAws" => "CLAUDE_CODE_USE_ANTHROPIC_AWS",
            "anthropicGoogleCloud" => "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD",
            "mantle" => "CLAUDE_CODE_USE_MANTLE",
            _ => "CLAUDE_CODE_USE_VERTEX",
        };
        return Some(format!("{PREFIX} {variable} is set, so this session is using {name} \u{2014} unset it (or run in a shell without it) to use Remote Control."));
    }
    if !crate::tips::first_party_base_url() {
        return Some(format!("{PREFIX} ANTHROPIC_BASE_URL is set and does not point at api.anthropic.com, so this session is using a custom endpoint \u{2014} unset it (or run in a shell without it) to use Remote Control."));
    }
    if crate::runtime_env::var_os("ANTHROPIC_UNIX_SOCKET").is_some_and(|socket| !socket.is_empty()) {
        return Some(format!("{PREFIX} ANTHROPIC_UNIX_SOCKET is set, so this session sends requests through a local socket rather than to api.anthropic.com \u{2014} unset it (or run in a shell without it) to use Remote Control."));
    }
    None
}

pub(crate) async fn remote_control() -> Vec<String> {
    use crate::bridge::endpoint;
    if !endpoint::relay_named() || crate::cmd_update::env_truthy("CLAUDE_CODE_REMOTE") {
        return claude_ai_remote_control().await;
    }
    let line = match endpoint::refusal().await {
        Some(refusal) => refusal.replace('`', ""),
        None => format!("Run /remote-control in a session to control it through your relay at {}", endpoint::relay_url().unwrap_or_default()),
    };
    vec![line]
}

async fn claude_ai_remote_control() -> Vec<String> {
    if crate::cmd_update::env_truthy("CLAUDE_CODE_REMOTE") {
        return vec!["Inside a cloud session \u{2014} Remote Control is unavailable here. Use it from the local session instead.".into()];
    }
    crate::policy_limits::hydrate().await;
    let stored = crate::oauth::load();
    let scope = |name: &str| stored.as_ref().is_some_and(|stored| stored.scopes.iter().any(|scope| scope == name));
    let connected = crate::tips::provider() == "firstParty"
        && crate::runtime_env::var_os("ANTHROPIC_UNIX_SOCKET").is_none_or(|socket| socket.is_empty())
        && crate::tips::first_party_base_url();
    let policy_off = crate::config::remote_control_off_in_settings();
    let signed_in = scope("user:inference");
    let subscribed = crate::usage_limits::claude_ai_login();
    let profile = scope("user:profile");
    let organization = crate::cloud::organization_uuid().is_some();
    let policy_allows = crate::policy_limits::allowed("allow_remote_control");
    let flags_off_by = crate::cloud::remote_control_flags_off_by();
    let by_plan = crate::cloud::remote_control_by_plan();
    let reason = route_reason()
        .or_else(|| (!signed_in || stored.is_none()).then(|| "Remote Control requires a claude.ai subscription. Run `mikmik auth login` to sign in with your claude.ai account.".to_string()))
        .or_else(|| crate::cloud::api_key_in_use().map(|reason| format!("Remote Control requires claude.ai subscription auth. {reason} to use Remote Control.")))
        .or_else(|| (!by_plan).then(crate::cloud::bridge_flags_disabled));
    let checks = [
        Check { label: if connected { "Connected to the Anthropic API (api.anthropic.com)" } else { "Not connected to the Anthropic API (api.anthropic.com)" }.into(), ok: connected, detail: None },
        Check { label: if policy_off { "Disabled by org policy (disableRemoteControl)" } else { "Not disabled by org policy (disableRemoteControl)" }.into(), ok: !policy_off, detail: None },
        Check { label: if signed_in { "Signed in to claude.ai" } else { "Not signed in to claude.ai" }.into(), ok: signed_in, detail: None },
        Check { label: if subscribed { "claude.ai subscription active" } else { "claude.ai subscription auth not active" }.into(), ok: subscribed, detail: None },
        Check { label: if profile { "Sign-in includes the user:profile scope" } else { "Sign-in is missing the user:profile scope" }.into(), ok: profile, detail: None },
        Check { label: if organization { "Organization found" } else { "Organization not found" }.into(), ok: organization, detail: None },
        Check {
            label: if policy_allows {
                "Org policy allows Remote Control (allow_remote_control)"
            } else if crate::policy_limits::loaded() {
                "Org policy does not allow Remote Control (allow_remote_control)"
            } else {
                "Org policy not loaded, see the Organization policy line above (allow_remote_control)"
            }
            .into(),
            ok: policy_allows,
            detail: None,
        },
        Check {
            label: "Feature-flag evaluation disabled".into(),
            ok: by_plan,
            detail: Some(format!("disabled by {flags_off_by}")),
        },
        Check {
            label: "Remote Control availability could not be verified".into(),
            ok: by_plan,
            detail: Some("no server response this session".to_string()),
        },
    ];
    let strip = |text: &str| text.replace('`', "");
    let mut lines = vec![strip(reason.as_deref().unwrap_or("Control this session from claude.ai/code or the Claude mobile app"))];
    for check in checks.iter().filter(|check| !check.ok) {
        lines.push(strip(&format!("- {}{}", check.label, check.detail.as_ref().map(|detail| format!(" ({detail})")).unwrap_or_default())));
    }
    lines
}
