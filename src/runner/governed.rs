use serde_json::Value;
use std::path::Path;

use super::options::Gh;

pub(super) mod trust;

const GITHUB: &str = "github.com";
const DEBUG_LOG: &str = "Claude Code's debug log for the session may say more (claude-code-debug.txt; the operator guide says where it lies and how long it is kept)";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ToolConfig {
    pub git_config: bool,
    pub gh_path_shim: bool,
    pub host_split: Option<(Vec<String>, Vec<String>)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Governed {
    pub tools: ToolConfig,
    pub mount_base_url: String,
    pub push_base_url: Option<String>,
}

impl Governed {
    pub fn relay(&self) -> bool {
        self.tools.git_config || self.tools.gh_path_shim
    }
}

fn bare_host(text: &str) -> String {
    text.replace(['\t', '\n', '\r'], "").to_lowercase().trim_end_matches('.').to_string()
}

fn canonical_host(value: &Value) -> Option<String> {
    let host = bare_host(value.as_str()?);
    let valid = regex::Regex::new(r"^(?:[a-z0-9.-]+)$").expect("pattern");
    if host.is_empty() || host.len() > 255 || !valid.is_match(&host) || host == "." || host == ".." {
        return None;
    }
    let mut plain = host.as_str();
    while let Some(rest) = plain.strip_prefix("www.") {
        plain = rest;
    }
    Some(if plain == GITHUB { GITHUB.into() } else { host })
}

fn plural(n: usize, one: &str, many: &str) -> String {
    if n == 1 { one.into() } else { many.into() }
}

fn host_split(tool_config: Option<&Value>, warn: &mut dyn FnMut(String)) -> Option<(Vec<String>, Vec<String>)> {
    let list = |key: &str| tool_config.and_then(|c| c.get(key)).and_then(Value::as_array).cloned().unwrap_or_default();
    let (governed, direct) = (list("governed_hosts"), list("direct_hosts"));
    if governed.is_empty() && direct.is_empty() {
        return None;
    }
    let mut bad = 0;
    let mut take = |values: &[Value]| {
        let mut out: Vec<String> = Vec::new();
        for value in values {
            match canonical_host(value) {
                Some(host) if !out.contains(&host) => out.push(host),
                Some(_) => {}
                None => bad += 1,
            }
        }
        out
    };
    let governed = take(&governed);
    let direct: Vec<String> = take(&direct).into_iter().filter(|h| !governed.contains(h)).collect();
    if bad > 0 {
        warn(format!(
            "[runner:warn] the work item's governed-git per-host routing carried {bad} host {} that {} not a bare canonical hostname; {} ignored (a host the runner cannot validate is served directly with this machine's own git credentials). No operator action is needed for the session to work; please report this warning to Anthropic support so the server-side delivery can be fixed.",
            plural(bad, "entry", "entries"),
            plural(bad, "is", "are"),
            plural(bad, "it was", "they were")
        ));
    }
    Some((governed, direct))
}

fn loopback(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]")
}

fn mount_url(value: Option<&Value>, warn: &mut dyn FnMut(String), words: &str) -> Option<String> {
    let text = value.and_then(Value::as_str).unwrap_or_default().trim();
    if text.is_empty() {
        return None;
    }
    let parsed = reqwest::Url::parse(text).ok();
    let usable = parsed.as_ref().filter(|url| {
        let local = url.scheme() == "http" && url.host_str().is_some_and(loopback);
        (url.scheme() == "https" || local) && url.username().is_empty() && url.password().is_none() && url.query().is_none() && url.fragment().is_none() && !url.as_str().contains('=')
    });
    match usable {
        Some(url) => Some(url.as_str().trim_end_matches('/').to_string()),
        None => {
            warn(words.to_string());
            None
        }
    }
}

pub(super) fn governed(raw: &Value, warn: &mut dyn FnMut(String)) -> Option<Governed> {
    let config = raw.get("governed_git").filter(|v| v.is_object())?;
    let mount = config.get("git_mount_base_url").and_then(Value::as_str).and_then(|u| reqwest::Url::parse(u).ok());
    let usable = mount.as_ref().filter(|url| (url.scheme() == "https" || url.scheme() == "http" && url.host_str().is_some_and(loopback)) && !url.as_str().contains('='));
    if usable.is_none() {
        warn("[runner:warn] the work item's governed-git configuration carried an unusable git mount URL, so this session continues with the legacy git flow. No operator action is needed for the session to work; please report this warning to Anthropic support so the server-side delivery can be fixed.".into());
        return None;
    };
    let push_base_url = mount_url(
        config.get("git_mount_push_base_url"),
        warn,
        "[runner:warn] the work item's governed-git configuration carried an unusable git mount push URL, so this session's git pushes keep going to the upstream remote instead of the git mount (the clone through the mount is unaffected). No operator action is needed; please report this warning to Anthropic support so the server-side delivery can be fixed.",
    );
    let tool_config = config.get("tool_config");
    let asked_git = tool_config.and_then(|c| c.get("git_config")) == Some(&Value::Bool(true));
    let split = host_split(tool_config, warn);
    let git_config = asked_git && split.as_ref().is_none_or(|(governed, _)| !governed.is_empty());
    let github_governed = split.as_ref().is_none_or(|(governed, _)| governed.iter().any(|h| h == GITHUB));
    let gh_path_shim = tool_config.and_then(|c| c.get("gh_path_shim")) == Some(&Value::Bool(true)) && github_governed;
    Some(Governed { tools: ToolConfig { git_config, gh_path_shim, host_split: split }, mount_base_url: usable?.as_str().trim_end_matches('/').to_string(), push_base_url })
}

pub(super) fn source_host(url: &str) -> Option<String> {
    if !url.contains("://") {
        static SCP: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^[^@]+@([^:/]+):.+$").expect("pattern"));
        return SCP.captures(url).map(|found| found[1].to_lowercase());
    }
    reqwest::Url::parse(url).ok()?.host_str().filter(|h| !h.is_empty()).map(|h| h.trim_start_matches('[').trim_end_matches(']').to_lowercase())
}

fn is_github(host: &str) -> bool {
    let mut plain = host;
    while let Some(rest) = plain.strip_prefix("www.") {
        plain = rest;
    }
    plain == GITHUB
}

pub(super) fn governs(split: Option<&(Vec<String>, Vec<String>)>, host: Option<&str>) -> bool {
    let Some((governed, _)) = split else { return true };
    let Some(host) = host else { return false };
    let host = bare_host(host);
    if is_github(&host) {
        governed.iter().any(|h| h == GITHUB)
    } else {
        governed.contains(&host)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Mounted {
    pub url: String,
    pub host: String,
    pub owner: String,
    pub repo: String,
    pub upstream_url: String,
}

pub(super) fn mount_source(url: &str, mount_base: &str, debug: &mut dyn FnMut(String)) -> Option<Mounted> {
    static SHAPE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^https://([^/@:]+)/([^/]+)/([^/]+?)(?:\.git)?/?$").expect("pattern"));
    static HOST: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^[a-z0-9.-]+$").expect("pattern"));
    static PART: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^[a-zA-Z0-9._-]+$").expect("pattern"));
    let Some(found) = SHAPE.captures(url) else {
        if url.starts_with("https://") {
            debug(format!("[runner:git] governed git: could not parse host/owner/repo from {url}"));
        }
        return None;
    };
    let host = found[1].to_lowercase();
    let (owner, repo) = (found[2].to_string(), found[3].to_string());
    let dots = |text: &str| text == "." || text == "..";
    if !HOST.is_match(&host) || dots(&host) || host.len() > 255 {
        debug(format!("[runner:git] governed git: rejecting unsafe host in {url}; falling back to legacy handling for this source"));
        return None;
    }
    if !PART.is_match(&owner) || dots(&owner) || !PART.is_match(&repo) || dots(&repo) {
        debug(format!("[runner:git] governed git: rejecting unsafe owner/repo in {url}; falling back to legacy handling for this source"));
        return None;
    }
    debug(format!("[runner:git] rewrote {url} -> git mount /{host}/{owner}/{repo} (governed git)"));
    Some(Mounted { url: format!("{mount_base}/{host}/{owner}/{repo}"), upstream_url: format!("https://{host}/{owner}/{repo}"), host, owner, repo })
}

pub(super) fn push_url(mounted: &Mounted, push_base: Option<&str>, debug: &mut dyn FnMut(String)) -> Option<String> {
    let push_base = push_base?;
    if !is_github(&mounted.host) {
        debug(format!("[runner:git] governed git: no push URL for {} \u{2014} the git mount accepts pushes for github.com repositories only; this source keeps its current push path", mounted.upstream_url));
        return None;
    }
    Some(format!("{push_base}/{}/{}/{}", mounted.host, mounted.owner, mounted.repo))
}

pub(super) fn active_line(id: &str, governed: &Governed, shared: bool) -> String {
    let routing = governed
        .tools
        .host_split
        .as_ref()
        .map(|(governed, direct)| {
            let none = |list: &[String]| if list.is_empty() { "(none)".to_string() } else { list.join(", ") };
            format!("; per-host routing \u{2014} governed hosts: {} (git mount + session relay); direct hosts: {} (this machine's own git rewrite and credentials)", none(governed), none(direct))
        })
        .unwrap_or_default();
    format!(
        "[runner:session] governed git ACTIVE for {id}: pre-CLI clone via git mount, in-session git/gh via the session relay (git_config={}, gh_path_shim={}){routing}{}",
        governed.tools.git_config,
        governed.tools.gh_path_shim,
        if shared { " \u{2014} capacity>1: shared-canonical prep relies on per-invocation git hardening (no cross-session sanitize)" } else { "" }
    )
}

pub(super) fn unrouted_sources_warning(split: Option<&(Vec<String>, Vec<String>)>, git_proxy_flag: bool, hosts: &[Option<String>]) -> Option<String> {
    let split = split?;
    if !git_proxy_flag {
        return None;
    }
    static HOST: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^(?:[a-z0-9.-]+)$").expect("pattern"));
    let mut seen: Vec<String> = Vec::new();
    for host in hosts.iter().flatten() {
        if governs(Some(split), Some(host)) {
            continue;
        }
        let bare = bare_host(host);
        if bare.is_empty() || bare.len() > 255 || bare == "." || bare == ".." || !HOST.is_match(&bare) || seen.contains(&bare) {
            continue;
        }
        seen.push(bare);
    }
    let n = seen.len();
    (n > 0).then(|| {
        format!(
            "[runner:warn] governed git: this session has {} on {}, which the server does not route through Anthropic-managed git; {} cloned with this machine's own git credentials. This runner was started with --use-anthropic-git-proxy, which deletes and replaces the runner account's HOME-level git config at startup and before every session, so a credential for {} must live where that flag does not reach (for example /etc/gitconfig, GIT_ASKPASS, or an SSH key with --git-ssh-rewrite). Without one, the clone of a private repository there fails.",
            plural(n, "a source", "sources"),
            seen.join(", "),
            plural(n, "it is", "they are"),
            plural(n, "that host", "those hosts")
        )
    })
}

pub(super) fn askpass_warning(split: Option<&(Vec<String>, Vec<String>)>, askpass_set: bool) -> Option<String> {
    let (governed, _) = split?;
    if !askpass_set {
        return None;
    }
    let others: Vec<&str> = governed.iter().map(String::as_str).filter(|h| *h != GITHUB).collect();
    let n = others.len();
    (n > 0).then(|| {
        format!(
            "[runner:warn] governed git: GIT_ASKPASS is set on this runner and the server governs {} {}. An askpass program answers for every host. The session's own git config tells git to give up rather than ask for a credential for {}, because the session relay supplies it. Do not leave it to that alone: git config read after the session's own (a repository's, the command line, GIT_CONFIG_* variables) can switch that off, and if the program were then asked, this machine's credential would pass through Anthropic's relay. Make the program answer only for the hosts you mean (git passes it the URL in its prompt) or unset it; the same goes for core.askPass in git config and for SSH_ASKPASS.",
            plural(n, "host", "hosts"),
            others.join(", "),
            plural(n, "that host", "those hosts")
        )
    })
}

pub(super) fn token_from_file(name: &str) -> String {
    format!(
        "if [ -n \"${{{name}:-}}\" ] && [ -f \"${{CLAUDE_SESSION_INGRESS_TOKEN_FILE:-}}\" ] && [ ! -h \"${{CLAUDE_SESSION_INGRESS_TOKEN_FILE:-}}\" ]; then __ccr_session_token=; {{ IFS= read -r __ccr_session_token < \"${{CLAUDE_SESSION_INGRESS_TOKEN_FILE:-}}\" || :; }} 2>/dev/null; case \"$__ccr_session_token\" in \"\"|*[!A-Za-z0-9._-]*) ;; *) {name}=\"$__ccr_session_token\" ;; esac; unset __ccr_session_token; fi"
    )
}

pub(super) fn credential_helper(user: &str, variable: &str) -> String {
    let refresh = if variable == "CLAUDE_CODE_SESSION_ACCESS_TOKEN" { format!("{}; ", token_from_file(variable)) } else { String::new() };
    format!("!f() {{ if test \"$1\" = get; then {refresh}printf 'username={user}\\npassword=%s\\n' \"${variable}\"; fi; }}; f")
}

const NOTHING_TO_UNSET: i32 = 5;

fn push_rewrite_key(push_url: &str) -> String {
    format!("url.{push_url}.pushInsteadOf")
}

async fn local_config(repo: &Path, args: &[&str]) -> Result<(), (i32, String)> {
    let output = crate::platform::command_async("git")
        .arg("-C")
        .arg(repo)
        .args(["config", "--local"])
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|error| (-1, error.to_string()))?;
    if output.status.success() {
        Ok(())
    } else {
        Err((output.status.code().unwrap_or(-1), String::from_utf8_lossy(&output.stderr).into_owned()))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PushWiring {
    pub repo: std::path::PathBuf,
    pub push_url: String,
    pub upstream_url: String,
}

pub(super) async fn wire_push(wiring: &PushWiring, debug: &(dyn Fn(String) + Sync)) -> Result<(), String> {
    let repo = wiring.repo.as_path();
    let origin = reqwest::Url::parse(&wiring.push_url).map(|u| u.origin().ascii_serialization()).map_err(|e| e.to_string())?;
    match local_config(repo, &["--unset-all", "remote.origin.pushurl"]).await {
        Ok(()) | Err((NOTHING_TO_UNSET, _)) => {}
        Err((code, stderr)) => return Err(format!("governed git push URL: 'git config --unset-all remote.origin.pushurl' in {} exited {code}: {stderr}", repo.display())),
    }
    let upstream = &wiring.upstream_url;
    let other = match upstream.strip_suffix(".git") {
        Some(bare) => bare.to_string(),
        None => format!("{upstream}.git"),
    };
    let rewrite = push_rewrite_key(&wiring.push_url);
    let helper_key = format!("credential.{origin}.helper");
    let helper = credential_helper("x-access-token", "CLAUDE_CODE_SESSION_ACCESS_TOKEN");
    for (mode, key, value) in [("--replace-all", &rewrite, upstream.as_str()), ("--add", &rewrite, other.as_str()), ("--replace-all", &helper_key, ""), ("--add", &helper_key, helper.as_str())] {
        if let Err((code, stderr)) = local_config(repo, &[mode, key.as_str(), value]).await {
            return Err(format!("governed git push URL: 'git config {key}' in {} exited {code}: {stderr}", repo.display()));
        }
    }
    debug(format!(
        "[runner:session] governed git: pushes to {upstream} rewritten to {} (url.<pushUrl>.pushInsteadOf) with a session-token credential helper scoped to {origin} in {}",
        wiring.push_url,
        repo.display()
    ));
    Ok(())
}

pub(super) async fn unwire_push(wiring: &PushWiring, debug: &(dyn Fn(String) + Sync)) -> bool {
    let repo = wiring.repo.as_path();
    let Ok(origin) = reqwest::Url::parse(&wiring.push_url).map(|u| u.origin().ascii_serialization()) else { return false };
    let mut clean = true;
    for key in [push_rewrite_key(&wiring.push_url), format!("credential.{origin}.helper")] {
        match local_config(repo, &["--unset-all", key.as_str()]).await {
            Ok(()) | Err((NOTHING_TO_UNSET, _)) => {}
            Err((code, stderr)) => {
                clean = false;
                debug(format!("[runner:session] governed git: governed git push URL: 'git config --unset-all {key}' in {} exited {code}: {stderr} (best-effort; retried at the next reconcile / cleanup)", repo.display()));
            }
        }
    }
    clean
}

pub(super) fn withheld_line(id: &str) -> String {
    format!(
        "[runner:warn] {id}: --use-anthropic-git-proxy is set but the server withheld Anthropic-managed git for this session (the reason is logged server-side \u{2014} for example a source host the server does not route through Anthropic-managed git, or a server that predates the opt-in); falling back to the legacy clone-URL git proxy for this session (deprecated; this fallback will be removed in a future runner release)."
    )
}

pub(super) fn child_env(governed: Option<&Governed>, gitconfig: &std::path::Path) -> Vec<(&'static str, Option<String>)> {
    let one = |on: bool| on.then(|| "1".to_string());
    let tools = governed.map(|g| &g.tools);
    let git_config = tools.is_some_and(|t| t.git_config);
    vec![
        ("CLAUDE_CODE_AGENT_PROXY_GIT_CONFIG", one(git_config)),
        ("CLAUDE_CODE_AGENT_PROXY_GH_SHIM", one(tools.is_some_and(|t| t.gh_path_shim))),
        ("CLAUDE_CODE_AGENT_PROXY_GIT_HOSTS", tools.filter(|t| t.git_config).and_then(|t| t.host_split.as_ref()).map(|(governed, _)| governed.join(","))),
        ("GIT_CONFIG_GLOBAL", git_config.then(|| gitconfig.to_string_lossy().into_owned())),
        ("CCR_AGENT_PROXY_ENABLED", one(governed.is_some_and(Governed::relay))),
    ]
}

pub(super) struct Offering {
    pub flag: Gh,
    pub capacity: i64,
    pub standalone_proxy: bool,
    pub runner_proxy_url: bool,
    pub own_binary: bool,
    pub essential_traffic_only: bool,
    pub third_party_provider: bool,
    pub started_by_claude_code: bool,
    pub managed_git: bool,
    pub older_git_proxy: bool,
    pub review: bool,
}

pub(super) fn decide(o: &Offering) -> &'static str {
    if o.flag == Gh::Off {
        return "flag_off";
    }
    for (holds, why) in [
        (cfg!(windows), "windows"),
        (o.capacity > 1, "capacity"),
        (o.standalone_proxy, "standalone_proxy"),
        (!o.own_binary, "not_own_binary"),
        (o.essential_traffic_only, "essential_traffic_only"),
        (o.third_party_provider, "third_party_provider"),
        (o.started_by_claude_code, "started_by_claude_code"),
        (o.managed_git, "managed_git"),
        (o.older_git_proxy, "older_git_proxy"),
        (o.review, "review"),
    ] {
        if holds {
            return why;
        }
    }
    "on"
}

pub(super) fn reason_text(reason: &str) -> &'static str {
    match reason {
        "windows" => "the built-in gh is a shell script, which a Windows runner cannot offer",
        "managed_git" => "Anthropic-managed git serves this session, and decides whether it gets a gh",
        "older_git_proxy" => "--use-anthropic-git-proxy is on too, and this session's git goes through Anthropic's older git proxy",
        "not_agent_loop" => "this session runs tools only",
        "review" => "a code review gets no GitHub sign-in",
        other => super::start::gh_reason_text(other),
    }
}

pub(super) fn offer_line(id: &str, decision: &str, o: &Offering) -> Option<(bool, String)> {
    let by_default = o.flag == Gh::Default;
    match decision {
        "flag_off" => None,
        "on" => Some((
            !by_default,
            format!(
                "[runner:session] built-in gh: {id}: offered ({}). Where the session's PATH holds no gh, Claude Code writes its built-in `gh api` and sends its requests for github.com through Anthropic; git is untouched. Look for this session's next \"built-in gh:\" line: it says whether Claude Code set it up.",
                if by_default { "by default" } else { "--use-anthropic-gh" }
            ),
        )),
        why => {
            let quiet = matches!(why, "windows" | "capacity" | "not_own_binary" | "essential_traffic_only" | "third_party_provider" | "started_by_claude_code") || why == "standalone_proxy" && o.runner_proxy_url || by_default;
            Some((!quiet, format!("[runner:session] built-in gh: {id}: not offered: {}", reason_text(why))))
        }
    }
}

const WORDS: [&str; 10] = ["set_up", "gh_installed", "path_search_failed", "essential_traffic_only", "third_party_provider", "relay_leaves_github_out", "github_tools_denied", "offer_set_aside", "still_trying", "failed"];

fn words_for(word: &str) -> String {
    match word {
        "set_up" => "set up: the session's gh is Claude Code's built-in `gh api`".into(),
        "gh_installed" => "not set up: a gh is installed on the session's PATH, and is left alone".into(),
        "path_search_failed" => format!("not set up: the search of the session's PATH for an installed gh failed or took too long. {DEBUG_LOG}"),
        "essential_traffic_only" => "not set up: the session's settings disable nonessential traffic (CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC in a settings file, or in your organization's server-managed settings)".into(),
        "third_party_provider" => "not set up: the session's model provider is not Anthropic's own API (CLAUDE_CODE_USE_BEDROCK, another provider's switch or a gateway), and the built-in gh sends its requests to Anthropic".into(),
        "relay_leaves_github_out" => "not set up: this environment's selective relay does not carry GitHub's API host, which the built-in gh needs".into(),
        "github_tools_denied" => "not set up: the session's settings restrict Claude's GitHub tools, and it is offered by default only (--use-anthropic-gh true sets it up all the same)".into(),
        "offer_set_aside" => "not set up: the session's own environment or settings made Claude Code turn the offer down (CLAUDE_CODE_CHILD_SESSION, or a variable of its GitHub proxy, from the server or a settings file)".into(),
        "still_trying" => "not set up yet: the first try failed, usually because Anthropic's certificate for the built-in gh's connection could not be fetched from api.anthropic.com. Claude Code keeps trying while the session runs, and what it then says comes here as a later report".into(),
        "failed" => format!("not set up: Claude Code began to set it up and stopped. {DEBUG_LOG}"),
        _ => format!("Claude Code reported a result that this runner does not recognize, most likely because Claude Code is newer than the runner (update the runner to read it). {DEBUG_LOG}"),
    }
}

#[derive(Default)]
pub(super) struct Reports {
    first: Option<String>,
    later: std::collections::HashSet<String>,
}

impl Reports {
    fn word(line: &str) -> Option<String> {
        let rest = line.strip_prefix("[built-in gh] ")?;
        let ok = (1..=40).contains(&rest.len()) && rest.bytes().all(|b| b.is_ascii_lowercase() || b == b'_');
        ok.then(|| WORDS.iter().find(|w| **w == rest).map_or("unknown", |w| *w).to_string())
    }

    pub fn words_for(&mut self, line: &str) -> Option<String> {
        let word = Self::word(line)?;
        let Some(first) = &self.first else {
            let words = words_for(&word);
            self.first = Some(word);
            return Some(words);
        };
        if first != "still_trying" || word == "still_trying" || self.later.contains(&word) {
            return None;
        }
        let words = words_for(&word);
        self.later.insert(word);
        Some(format!("later report, on an output that the session's own commands can also write to: {words}"))
    }

    pub fn words_at_end(&self) -> Option<String> {
        match &self.first {
            None => Some(format!("Claude Code ended without saying whether it set up the built-in gh. {DEBUG_LOG}")),
            Some(first) if first == "still_trying" && self.later.is_empty() => Some(format!("not set up: Claude Code ended while it was still trying to set it up. {DEBUG_LOG}")),
            Some(_) => None,
        }
    }
}

pub(super) fn report_line(id: &str, words: &str, flag: Gh) -> (bool, String) {
    let line = format!("[runner:session] built-in gh: {id}: {words}");
    if flag != Gh::Default {
        (true, line)
    } else if words == words_for("set_up") {
        (true, format!("{line} (--use-anthropic-gh false turns it off)"))
    } else {
        (false, line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn governed_git_comes_from_the_work_items_git_mount_and_tool_config() {
        let mut warned = Vec::new();
        let raw = json!({"governed_git": {"git_mount_base_url": "https://mount.example/git/", "tool_config": {"git_config": true, "gh_path_shim": true}}});
        let got = governed(&raw, &mut |w| warned.push(w)).unwrap();
        assert_eq!(got.tools, ToolConfig { git_config: true, gh_path_shim: true, host_split: None });
        let raw = json!({"governed_git": {"git_mount_base_url": "https://m.example", "tool_config": {"git_config": true, "gh_path_shim": true, "governed_hosts": ["GHE.Acme.com.", "bad host"], "direct_hosts": ["www.github.com"]}}});
        let got = governed(&raw, &mut |w| warned.push(w)).unwrap();
        assert_eq!(got.tools, ToolConfig { git_config: true, gh_path_shim: false, host_split: Some((vec!["ghe.acme.com".into()], vec!["github.com".into()])) });
        assert!(warned.last().unwrap().starts_with("[runner:warn] the work item's governed-git per-host routing carried 1 host entry that is not a bare canonical hostname; it was ignored"));
        let env = child_env(Some(&got), std::path::Path::new("/b/_sessions/cse_1.gitconfig"));
        assert_eq!(
            env,
            vec![
                ("CLAUDE_CODE_AGENT_PROXY_GIT_CONFIG", Some("1".into())),
                ("CLAUDE_CODE_AGENT_PROXY_GH_SHIM", None),
                ("CLAUDE_CODE_AGENT_PROXY_GIT_HOSTS", Some("ghe.acme.com".into())),
                ("GIT_CONFIG_GLOBAL", Some("/b/_sessions/cse_1.gitconfig".into())),
                ("CCR_AGENT_PROXY_ENABLED", Some("1".into())),
            ]
        );
        assert!(governed(&json!({"governed_git": {"git_mount_base_url": "ftp://x"}}), &mut |w| warned.push(w)).is_none());
        assert!(warned.last().unwrap().contains("unusable git mount URL"));
        assert!(child_env(None, std::path::Path::new("/x")).iter().all(|(_, v)| v.is_none()));
    }

    #[test]
    fn governed_sources_map_onto_the_git_mount() {
        let mut debug = Vec::new();
        let mounted = mount_source("https://github.com/Acme/web.git", "https://m.example/git", &mut |l| debug.push(l)).unwrap();
        assert_eq!(mounted.url, "https://m.example/git/github.com/Acme/web");
        assert_eq!(mounted.upstream_url, "https://github.com/Acme/web");
        assert_eq!(debug, vec!["[runner:git] rewrote https://github.com/Acme/web.git -> git mount /github.com/Acme/web (governed git)".to_string()]);
        assert!(mount_source("https://github.com:8443/a/b", "https://m", &mut |l| debug.push(l)).is_none());
        assert_eq!(debug.last().unwrap(), "[runner:git] governed git: could not parse host/owner/repo from https://github.com:8443/a/b");
        assert!(mount_source("https://github.com/a/..", "https://m", &mut |l| debug.push(l)).is_none());
        assert!(debug.last().unwrap().contains("rejecting unsafe owner/repo"));
        assert_eq!(push_url(&mounted, Some("https://m.example/push"), &mut |_| {}).as_deref(), Some("https://m.example/push/github.com/Acme/web"));
        let ghe = mount_source("https://ghe.acme.com/a/b", "https://m", &mut |_| {}).unwrap();
        assert_eq!(push_url(&ghe, Some("https://m.example/push"), &mut |l| debug.push(l)), None);
        assert!(debug.last().unwrap().starts_with("[runner:git] governed git: no push URL for https://ghe.acme.com/a/b"));

        let split = (vec!["github.com".to_string()], vec!["ghe.acme.com".to_string()]);
        assert!(governs(None, None));
        assert!(governs(Some(&split), Some("www.github.com")));
        assert!(!governs(Some(&split), Some("ghe.acme.com")));
        assert_eq!(source_host("git@GHE.acme.com:a/b.git").as_deref(), Some("ghe.acme.com"));
        assert_eq!(
            unrouted_sources_warning(Some(&split), true, &[Some("ghe.acme.com".into()), Some("github.com".into()), None]).unwrap(),
            "[runner:warn] governed git: this session has a source on ghe.acme.com, which the server does not route through Anthropic-managed git; it is cloned with this machine's own git credentials. This runner was started with --use-anthropic-git-proxy, which deletes and replaces the runner account's HOME-level git config at startup and before every session, so a credential for that host must live where that flag does not reach (for example /etc/gitconfig, GIT_ASKPASS, or an SSH key with --git-ssh-rewrite). Without one, the clone of a private repository there fails."
        );
        assert_eq!(unrouted_sources_warning(Some(&split), false, &[Some("ghe.acme.com".into())]), None);
        assert_eq!(askpass_warning(Some(&split), true), None);
        let both = (vec!["github.com".to_string(), "ghe.acme.com".to_string()], Vec::new());
        assert!(askpass_warning(Some(&both), true).unwrap().starts_with("[runner:warn] governed git: GIT_ASKPASS is set on this runner and the server governs host ghe.acme.com. An askpass program answers for every host."));
        let raw = serde_json::json!({"governed_git": {"git_mount_base_url": "https://m.example/git/"}});
        let managed = governed(&raw, &mut |_| {}).unwrap();
        assert_eq!(managed.mount_base_url, "https://m.example/git");
        assert!(active_line("cse_1", &managed, true).ends_with("(git_config=false, gh_path_shim=false) \u{2014} capacity>1: shared-canonical prep relies on per-invocation git hardening (no cross-session sanitize)"));
        assert_eq!(
            credential_helper("unused", "SHR_GIT_PROXY_TOKEN"),
            "!f() { if test \"$1\" = get; then printf 'username=unused\\npassword=%s\\n' \"$SHR_GIT_PROXY_TOKEN\"; fi; }; f"
        );
    }

    fn offering(flag: Gh) -> Offering {
        Offering { flag, capacity: 1, standalone_proxy: false, runner_proxy_url: false, own_binary: true, essential_traffic_only: false, third_party_provider: false, started_by_claude_code: false, managed_git: false, older_git_proxy: false, review: false }
    }

    #[test]
    fn a_session_is_offered_the_built_in_gh_unless_something_rules_it_out() {
        assert_eq!(decide(&offering(Gh::Off)), "flag_off");
        assert_eq!(decide(&offering(Gh::Default)), "on");
        assert_eq!(decide(&Offering { managed_git: true, ..offering(Gh::On) }), "managed_git");
        assert_eq!(decide(&Offering { review: true, ..offering(Gh::On) }), "review");
        let (shown, line) = offer_line("cse_1", "managed_git", &offering(Gh::On)).unwrap();
        assert!(shown);
        assert_eq!(line, "[runner:session] built-in gh: cse_1: not offered: Anthropic-managed git serves this session, and decides whether it gets a gh");
        assert!(!offer_line("cse_1", "on", &offering(Gh::Default)).unwrap().0);
    }

    #[test]
    fn the_sessions_reports_become_the_runners_words() {
        let mut reports = Reports::default();
        assert_eq!(reports.words_for("ordinary stderr"), None);
        assert!(reports.words_for("[built-in gh] still_trying").unwrap().starts_with("not set up yet: the first try failed"));
        assert_eq!(reports.words_for("[built-in gh] set_up").unwrap(), "later report, on an output that the session's own commands can also write to: set up: the session's gh is Claude Code's built-in `gh api`");
        assert_eq!(reports.words_for("[built-in gh] set_up"), None);
        assert_eq!(reports.words_at_end(), None);
        let mut fresh = Reports::default();
        assert!(fresh.words_at_end().unwrap().starts_with("Claude Code ended without saying"));
        assert!(fresh.words_for("[built-in gh] brand_new").unwrap().starts_with("Claude Code reported a result that this runner does not recognize"));
        let (shown, line) = report_line("cse_1", &words_for("github_tools_denied"), Gh::Default);
        assert!(!shown);
        assert_eq!(line, "[runner:session] built-in gh: cse_1: not set up: the session's settings restrict Claude's GitHub tools, and it is offered by default only (--use-anthropic-gh true sets it up all the same)");
        assert_eq!(report_line("cse_1", &words_for("set_up"), Gh::Default).1, "[runner:session] built-in gh: cse_1: set up: the session's gh is Claude Code's built-in `gh api` (--use-anthropic-gh false turns it off)");
    }
}
