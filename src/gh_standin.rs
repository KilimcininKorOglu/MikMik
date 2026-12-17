use std::future::Future;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use regex::Regex;
use reqwest::Url;
use serde_json::Value;

const GITHUB: &str = "github.com";
const GITHUB_API: &str = "https://api.github.com";
const GHE_SUFFIX: &str = ".ghe.com";
const STANDALONE: &str = "standalone-proxy";
const SHIM_REFUSAL: &str = "gh: this command is run by the gh shim Claude Code writes for a session; it is not for direct use.";
const NO_PROXY: &str = "gh: this session's proxy is not set (HTTPS_PROXY names no proxy on 127.0.0.1), so gh cannot reach GitHub; run gh from this session's own shell, with HTTPS_PROXY as the session set it.";
const NOT_GH: &str = "Claude Code's built-in GitHub client, not the GitHub CLI";
const NO_CLI: &str = "no GitHub CLI was found on this machine when this session started";
const NO_GRAPHQL: &str = "GitHub GraphQL is not available through this session's GitHub proxy; use the REST API (gh api repos/{owner}/{repo}/...). For review threads, auto-merge and draft or ready, the proxy serves repos/{owner}/{repo}/pulls/<number>/ccr/review_threads, .../ccr/comments/<comment-id>/resolve, .../ccr/auto_merge, .../ccr/ready_for_review and .../ccr/convert_to_draft.";
const FILE_NOTE: &str = "Write each title or text to a new file outside the checkout with a file tool, not the shell, and pass it with a capital -F (-f sends the literal @path). Never put it on the command line. The file is sent as it is: end a title without a newline.";
const CLONE_FORM: &str = "git clone https://github.com/<owner>/<repo>.git";
const PRIVATE_ONLY: &str = "This session's GitHub proxy creates private repositories only: keep -F private=true (--public and --internal have no form). For this call it takes plain values only, not 'key[sub]=<value>' or 'key[]=<value>'.";
const NO_GHES_CONNECTION: &str = "This session's GitHub proxy may have no GitHub Enterprise connection for that host, or it may not be a GitHub Enterprise host; nothing run in the session adds a connection. For github.com, add --hostname github.com.";
const BAD_PATH: &str = "the endpoint is not a valid URL path";
const BODY_MAX: usize = 26_214_400;
const RESPONSE_MAX: usize = 104_857_600;
const CA_MAX: usize = 8_388_608;
const ERROR_BODY_MAX: usize = 1_048_576;
const TIMEOUT: Duration = Duration::from_millis(300_000);
const REDIRECTS_MAX: usize = 5;
const STDOUT_GONE: i32 = 141;
const JQ_COMPILE_ERROR: i32 = 3;
const HOST_SHOWN_MAX: usize = 255;
const API_VERSION: &str = "2022-11-28";
const RETRY_AFTER_MAX: u64 = 120;
const TOKEN_PLACEHOLDER: &str = "proxy-injected";
const PROXY_REALM: &str = "agent-proxy relay";
const SETTABLE_HEADERS: [&str; 9] = ["accept", "accept-language", "content-type", "if-match", "if-modified-since", "if-none-match", "time-zone", "x-github-api-version", "x-github-next-global-id"];
const GITHUB_OWN: [&str; 10] = [GITHUB, "githubusercontent.com", "ghcr.io", "github.dev", "githubpreview.dev", "github.io", "github.app", "githubapp.com", "githubassets.com", "githubcopilot.com"];
const REMOTE_ORDER: [&str; 3] = ["upstream", "github", "origin"];

const EQUIVALENTS: &[(&str, &[&str])] = &[
    (r#"pr create"#, &[r#"gh api repos/{owner}/{repo}/pulls -F title=@<title-file> -f head='<branch>' -f base='<base branch>' -F body=@<text-file>  # a draft: add -F draft=true"#]),
    (r#"pr view"#, &[r#"gh api repos/{owner}/{repo}/pulls/<number>"#, r#"gh api repos/{owner}/{repo}/pulls/<number>/ccr/review_threads  # its review threads"#, r#"gh api repos/{owner}/{repo}/issues/<number>/comments  # its conversation comments"#, r#"gh api 'repos/{owner}/{repo}/pulls?head={owner}:{branch}&state=all'  # <number> of the current branch's pull request (a fork's: its owner in place of {owner} before the colon)"#]),
    (r#"pr list"#, &[r#"gh api 'repos/{owner}/{repo}/pulls?state=open&per_page=100'"#]),
    (r#"pr merge"#, &[r#"gh api -X PUT repos/{owner}/{repo}/pulls/<number>/merge -f merge_method=squash"#, r#"gh api -X PUT repos/{owner}/{repo}/pulls/<number>/ccr/auto_merge -f merge_method=squash  # --auto; -X DELETE cancels it"#, r#"gh api 'repos/{owner}/{repo}/pulls?head={owner}:{branch}&state=all'  # <number> of the current branch's pull request (a fork's: its owner in place of {owner} before the colon)"#]),
    (r#"pr comment"#, &[r#"gh api repos/{owner}/{repo}/issues/<number>/comments -F body=@<text-file>"#, r#"gh api 'repos/{owner}/{repo}/pulls?head={owner}:{branch}&state=all'  # <number> of the current branch's pull request (a fork's: its owner in place of {owner} before the colon)"#]),
    (r#"pr checks"#, &[r#"gh api repos/{owner}/{repo}/commits/<sha>/check-runs"#, r#"gh api repos/{owner}/{repo}/pulls/<number>  # <sha> of a pull request: its head.sha"#, r#"gh api 'repos/{owner}/{repo}/pulls?head={owner}:{branch}&state=all'  # <number> of the current branch's pull request (a fork's: its owner in place of {owner} before the colon)"#]),
    (r#"pr ready"#, &[r#"gh api -X POST repos/{owner}/{repo}/pulls/<number>/ccr/ready_for_review"#, r#"gh api -X POST repos/{owner}/{repo}/pulls/<number>/ccr/convert_to_draft  # --undo"#, r#"gh api 'repos/{owner}/{repo}/pulls?head={owner}:{branch}&state=all'  # <number> of the current branch's pull request (a fork's: its owner in place of {owner} before the colon)"#]),
    (r#"pr review"#, &[r#"gh api repos/{owner}/{repo}/pulls/<number>/reviews -f event=COMMENT -F body=@<text-file>  # or event=REQUEST_CHANGES"#, r#"gh api 'repos/{owner}/{repo}/pulls?head={owner}:{branch}&state=all'  # <number> of the current branch's pull request (a fork's: its owner in place of {owner} before the colon)"#]),
    (r#"pr diff"#, &[r#"gh api repos/{owner}/{repo}/pulls/<number> -H 'Accept: application/vnd.github.diff'"#, r#"gh api repos/{owner}/{repo}/pulls/<number>/files  # one patch per file"#, r#"gh api 'repos/{owner}/{repo}/pulls?head={owner}:{branch}&state=all'  # <number> of the current branch's pull request (a fork's: its owner in place of {owner} before the colon)"#]),
    (r#"pr close"#, &[r#"gh api -X PATCH repos/{owner}/{repo}/pulls/<number> -f state=closed"#]),
    (r#"pr edit"#, &[r#"gh api -X PATCH repos/{owner}/{repo}/pulls/<number> -F title=@<title-file> -F body=@<text-file>"#, r#"gh api repos/{owner}/{repo}/issues/<number>/labels -f 'labels[]=<label>'  # add a label"#, r#"gh api 'repos/{owner}/{repo}/pulls?head={owner}:{branch}&state=all'  # <number> of the current branch's pull request (a fork's: its owner in place of {owner} before the colon)"#]),
    (r#"pr checkout"#, &[r#"No `gh api` form: use git."#, r#"git fetch origin refs/pull/<number>/head && git checkout FETCH_HEAD"#]),
    (r#"issue create"#, &[r#"gh api repos/{owner}/{repo}/issues -F title=@<title-file> -F body=@<text-file>"#]),
    (r#"issue view"#, &[r#"gh api repos/{owner}/{repo}/issues/<number>"#, r#"gh api repos/{owner}/{repo}/issues/<number>/comments  # its comments"#]),
    (r#"issue list"#, &[r#"gh api 'repos/{owner}/{repo}/issues?state=open&per_page=100'  # pull requests are in the list too: each has a pull_request key"#]),
    (r#"issue comment"#, &[r#"gh api repos/{owner}/{repo}/issues/<number>/comments -F body=@<text-file>"#]),
    (r#"issue close"#, &[r#"gh api -X PATCH repos/{owner}/{repo}/issues/<number> -f state=closed"#]),
    (r#"issue edit"#, &[r#"gh api -X PATCH repos/{owner}/{repo}/issues/<number> -F title=@<title-file> -F body=@<text-file>"#, r#"gh api repos/{owner}/{repo}/issues/<number>/labels -f 'labels[]=<label>'  # add a label"#]),
    (r#"run list"#, &[r#"gh api 'repos/{owner}/{repo}/actions/runs?per_page=20'  # filters: branch=, event=, status=, head_sha="#]),
    (r#"run view"#, &[r#"gh api repos/{owner}/{repo}/actions/runs/<run-id>"#, r#"gh api repos/{owner}/{repo}/actions/runs/<run-id>/jobs  # its jobs and their steps"#, r#"gh api repos/{owner}/{repo}/actions/jobs/<job-id>/logs  # --log: one job's log, where this session's GitHub proxy follows GitHub's redirect for it"#]),
    (r#"run rerun"#, &[r#"gh api -X POST repos/{owner}/{repo}/actions/runs/<run-id>/rerun-failed-jobs  # --failed"#, r#"gh api -X POST repos/{owner}/{repo}/actions/runs/<run-id>/rerun  # every job"#]),
    (r#"run watch"#, &[r#"No `gh api` form: it polls. Poll the run yourself and read its status and conclusion:"#, r#"gh api repos/{owner}/{repo}/actions/runs/<run-id>"#]),
    (r#"run cancel"#, &[r#"gh api -X POST repos/{owner}/{repo}/actions/runs/<run-id>/cancel"#]),
    (r#"run download"#, &[r#"No `gh api` form for downloading artifacts, which are served from another host that this gh does not follow a redirect to. Listing them:"#, r#"gh api repos/{owner}/{repo}/actions/runs/<run-id>/artifacts"#]),
    (r#"workflow list"#, &[r#"gh api repos/{owner}/{repo}/actions/workflows"#]),
    (r#"workflow view"#, &[r#"gh api repos/{owner}/{repo}/actions/workflows/<workflow>  # <workflow>: its file name (ci.yml) or its id"#, r#"gh api repos/{owner}/{repo}/actions/workflows/<workflow>/runs  # its runs"#]),
    (r#"workflow run"#, &[r#"gh api -X POST repos/{owner}/{repo}/actions/workflows/<workflow>/dispatches -f ref=<branch>  # <workflow>: its file name (ci.yml) or its id; inputs: -f 'inputs[<name>]=<value>'"#]),
    (r#"release list"#, &[r#"gh api repos/{owner}/{repo}/releases"#]),
    (r#"release view"#, &[r#"gh api repos/{owner}/{repo}/releases/tags/<tag>"#, r#"gh api repos/{owner}/{repo}/releases/latest  # the latest release"#]),
    (r#"release create"#, &[r#"gh api repos/{owner}/{repo}/releases -f tag_name=<tag> -F name=@<title-file> -F body=@<text-file>  # this session's GitHub proxy may refuse release writes"#, r#"No `gh api` form for uploading its files, which go to another host."#]),
    (r#"release download"#, &[r#"No `gh api` form for downloading a release's files, which are served from another host that this gh does not follow a redirect to. Listing them (assets):"#, r#"gh api repos/{owner}/{repo}/releases/tags/<tag>"#]),
    (r#"release upload"#, &[r#"No `gh api` form: a release's files are uploaded to another host, which this gh does not reach."#]),
    (r#"repo view"#, &[r#"gh api repos/{owner}/{repo}"#]),
    (r#"repo clone"#, &[r#"No `gh api` form: use git."#, CLONE_FORM]),
    (r#"repo create"#, &[r#"gh api user/repos -f name=<name> -F private=true  # in the account behind the credential (gh api user names it); this session's GitHub proxy may refuse creating a repository"#, r#"gh api orgs/<org>/repos -f name=<name> -F private=true  # in an organization: an OWNER the command named is <org>, unless it is the login gh api user names"#, PRIVATE_ONLY]),
    (r#"label list"#, &[r#"gh api repos/{owner}/{repo}/labels"#]),
    (r#"search issues"#, &[r#"gh api -X GET search/issues -f q='<terms> is:issue'"#, r#"gh api 'repos/{owner}/{repo}/issues?state=all&labels=<label>'  # where this session's GitHub proxy refuses search/: filter a list"#]),
    (r#"search prs"#, &[r#"gh api -X GET search/issues -f q='<terms> is:pr'"#, r#"gh api 'repos/{owner}/{repo}/pulls?state=all&per_page=100'  # where this session's GitHub proxy refuses search/: filter a list"#]),
    (r#"search code"#, &[r#"gh api -X GET search/code -f q='<terms> repo:<owner>/<repo>'"#, r#"Search a clone of the repository instead where this session's GitHub proxy refuses search/."#]),
    (r#"search repos"#, &[r#"gh api -X GET search/repositories -f q='<terms>'"#]),
    (r#"auth status"#, &[r#"Nothing to sign in to and no token to read: requests go through this session's GitHub proxy, which adds the credential."#, r#"gh api user  # the account behind it, where the credential has one"#]),
    (r#"auth login"#, &[r#"Nothing to sign in to and no token to read: requests go through this session's GitHub proxy, which adds the credential."#, r#"gh api user  # the account behind it, where the credential has one"#]),
    (r#"auth token"#, &[r#"Nothing to sign in to and no token to read: requests go through this session's GitHub proxy, which adds the credential."#, r#"gh api user  # the account behind it, where the credential has one"#]),
];

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("a fixed pattern")
}

static DNS_NAME: LazyLock<Regex> = LazyLock::new(|| re(r"^(?:[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.)+(?:[a-z]{1,63}|xn--[a-z0-9-]{1,59})$"));
static HOST_SHOWN: LazyLock<Regex> = LazyLock::new(|| re(r"^[a-z0-9.-]+$"));
static PLACEHOLDER: LazyLock<Regex> = LazyLock::new(|| re(r"\{(owner|repo|branch)\}|:(owner|repo|branch)\b"));
static REPO_FLAG: LazyLock<Regex> = LazyLock::new(|| re(r"^(-R|--repo)(=|$)|^-R[^-]"));
static REPO_URL: LazyLock<Regex> = LazyLock::new(|| re(r"^https?://[^/]+/[^/]+/[^/]+"));
static REPO_SLUG: LazyLock<Regex> = LazyLock::new(|| re(r"^[^-/][^/]*(/[^/]+){1,2}$"));
static ACTIONS_PATH: LazyLock<Regex> = LazyLock::new(|| re(r"/(?:repos/[^/]+/[^/]+|repositories/\d+)/actions/"));
static NEXT_LINK: LazyLock<Regex> = LazyLock::new(|| re(r#"<([^>]+)>;\s*rel="next""#));
static JSON_TYPE: LazyLock<Regex> = LazyLock::new(|| re(r"[/+]json(;|$)"));

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Hosts {
    Any,
    Listed(Vec<String>),
}

impl Hosts {
    fn listed(&self) -> &[String] {
        match self {
            Hosts::Any => &[],
            Hosts::Listed(hosts) => hosts,
        }
    }
}

#[derive(Debug)]
pub(crate) enum Fail {
    Say(String),
    StdoutGone,
    Tunnel { status: u16, headers: Vec<(String, String)> },
    TooLarge,
    BodyTooLarge,
    Network(Option<String>),
}

fn say(text: impl Into<String>) -> Fail {
    Fail::Say(text.into())
}

fn shown(text: &str) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    if units.len() <= 200 {
        return crate::tui::hooks_panel::single_line(text);
    }
    let mut cut = 200;
    if (0xD800..=0xDBFF).contains(&units[cut - 1]) {
        cut -= 1;
    }
    format!("{}\u{2026}", crate::tui::hooks_panel::single_line(&String::from_utf16_lossy(&units[..cut])))
}

fn trim_dots(text: &str) -> &str {
    text.trim_end_matches('.')
}

fn host_key(text: &str) -> String {
    let lowered: String = text.chars().filter(|c| !matches!(c, '\t' | '\n' | '\r')).collect::<String>().to_lowercase();
    let name = trim_dots(&lowered).to_string();
    if name.is_empty() || name.contains([':', '/', '\\', '?', '#', '@']) || name.chars().any(char::is_whitespace) {
        return name;
    }
    match Url::parse(&format!("https://{name}")) {
        Ok(url) if url.username().is_empty() && url.password().is_none() && url.port().is_none() && url.path() == "/" && url.query().is_none() && url.fragment().is_none() => {
            trim_dots(url.host_str().unwrap_or_default()).to_string()
        }
        _ => name,
    }
}

fn is_github(text: &str) -> bool {
    let mut host = host_key(text);
    while let Some(rest) = host.strip_prefix("www.") {
        host = rest.to_string();
    }
    host == GITHUB
}

fn api_base(host: &str) -> String {
    if is_github(host) {
        GITHUB_API.into()
    } else {
        format!("https://{host}/api/v3")
    }
}

fn host_shown(text: &str) -> String {
    let lowered = text.to_lowercase();
    if lowered.len() <= HOST_SHOWN_MAX && HOST_SHOWN.is_match(&lowered) && lowered != "." && lowered != ".." {
        lowered
    } else {
        "that host".into()
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Target {
    host: String,
    api_base: String,
}

fn enterprise_host(text: &str) -> Result<Target, String> {
    let host = host_key(text);
    let shown = host_shown(&host);
    let not_sent = format!("{shown} is not a host this gh sends a request to: name a GitHub Enterprise host by its DNS name alone (no scheme, port, path or IP address).");
    if host.len() > HOST_SHOWN_MAX || !DNS_NAME.is_match(&host) || host.ends_with(".localhost") {
        return Err(not_sent);
    }
    let not_enterprise = format!("{shown} is not a GitHub Enterprise host; {GITHUB} itself is named as {GITHUB}.");
    if host == GHE_SUFFIX[1..] || GITHUB_OWN.iter().any(|own| host == *own || host.ends_with(&format!(".{own}"))) || host.parse::<std::net::IpAddr>().is_ok() {
        return Err(not_enterprise);
    }
    let (target, api_host) = if let Some(stem) = host.strip_suffix(GHE_SUFFIX) {
        let parts: Vec<&str> = stem.split('.').collect();
        if parts.len() > 2 || parts.len() == 2 && parts[0] != "api" {
            return Err(not_enterprise);
        }
        let name = format!("{}{GHE_SUFFIX}", parts.last().copied().unwrap_or_default());
        let api_host = format!("api.{name}");
        (Target { host: name, api_base: format!("https://{api_host}") }, api_host)
    } else {
        (Target { host: host.clone(), api_base: api_base(&host) }, host.clone())
    };
    match Url::parse(&target.api_base) {
        Ok(url) if url.host_str() == Some(api_host.as_str()) => Ok(target),
        _ => Err(not_sent),
    }
}

fn env_names_host(name: &str) -> String {
    format!("{name} names a host other than {GITHUB}, and an environment variable is not used to pick a host in this session: ")
        + if name == "GH_HOST" {
            "pass --hostname <host> on the command instead. For github.com, pass --hostname github.com or unset GH_HOST."
        } else {
            "set GH_REPO=OWNER/REPO and pass --hostname <host> on the command instead."
        }
}

fn not_served(host: &str, hosts: &[String], from_env: bool) -> String {
    let reached = std::iter::once(GITHUB.to_string()).chain(hosts.iter().cloned()).collect::<Vec<_>>().join(" and ");
    format!(
        "{} is not served here: this gh reaches {reached} only, through this session's GitHub proxy. Which GitHub Enterprise Server hosts it reaches is fixed when the session starts, and nothing run in the session adds one{}",
        host_shown(host),
        if from_env { ". The host came from GH_HOST: `--hostname github.com` names github.com for one command." } else { "." }
    )
}

fn usage(hosts: &Hosts) -> String {
    let any = *hosts == Hosts::Any;
    let named = any || !hosts.listed().is_empty();
    let reach = if any {
        "It makes GitHub REST API requests to github.com, or to the GitHub Enterprise\nhost of this checkout's remote (or --hostname <host>), through this session's\nGitHub proxy, which supplies the credential for the hosts and repositories this\nsession is connected to, and has no other gh command.".to_string()
    } else {
        let all = std::iter::once(GITHUB.to_string()).chain(hosts.listed().iter().cloned()).collect::<Vec<_>>().join(", ");
        format!("It makes GitHub REST API requests to {all} through this session's GitHub\nproxy, already authenticated, and has no other gh command.")
    };
    let hostname = if named {
        format!(
            "\n      --hostname <host>     GitHub host of the request{} (default github.com, or the\n                            host of the repository that fills {{owner}}, {{repo}} in the endpoint)",
            if any { "" } else { ", as GH_HOST" }
        )
    } else {
        String::new()
    };
    let remotes = if named && !any { "remotes on those hosts" } else { "github.com remotes" };
    let any_note = if any {
        "\nA repository with no github.com remote is read for its other remotes the same\nway, and the remote chosen names the host the request goes to.\nGH_HOST and a host in GH_REPO pick no host other than github.com here: name one\nwith --hostname. A request to another host says so in one line on standard error."
    } else {
        ""
    };
    format!(
        "Usage: gh api <endpoint> [flags]\n\nThis gh is {NOT_GH}:\n{NO_CLI}.\n{reach}\nA GitHub CLI installed during the session takes this one's place once it is on\nPATH. On a self-hosted runner that one has only the GitHub credentials the\nrunner's operator provides and does not go through this session's GitHub proxy.\n\nFlags:{hostname}\n  -X, --method <method>     HTTP method (default GET, or POST with parameters or --input)\n  -f, --raw-field key=value String parameter\n  -F, --field key=value     Typed parameter: true, false, null and integers become JSON\n                            values, {{owner}} {{repo}} {{branch}} are filled in, @file reads a\n                            file, @- reads standard input\n  -H, --header 'Name: v'    Request header\n      --input <file>        File to send as the request body (- for standard input)\n  -i, --include             Print the response status line and headers\n      --paginate            Follow the response's rel=\"next\" links (GET only)\n  -q, --jq <expression>     Filter the response with jq (needs jq on PATH; without it, pipe the\n                            output to a JSON tool that is installed)\n      --silent              Do not print the response body\n\n{{owner}}, {{repo}} and {{branch}} (or :owner, :repo, :branch) in the endpoint and in\n-F values are filled in from GH_REPO, else from the {remotes} of the\ncurrent repository: upstream, github, origin, then the others by name.{any_note}\n\nExample: gh api repos/{{owner}}/{{repo}}/pulls -F title=@<title-file> -f head='my-branch' -f base='main'\n{FILE_NOTE}\n"
    )
}

fn equivalent(args: &[String], hosts: &Hosts) -> Option<String> {
    let (group, verb) = (args.first()?, args.get(1)?);
    let verb = match verb.as_str() {
        "new" => "create",
        "ls" => "list",
        other => other,
    };
    let command = format!("{group} {verb}");
    let forms = EQUIVALENTS.iter().find(|(name, _)| *name == command)?.1;
    let enterprise = match hosts {
        Hosts::Any => "the repository's GitHub Enterprise host".to_string(),
        Hosts::Listed(hosts) => hosts.join(" or "),
    };
    let forms: Vec<String> = forms
        .iter()
        .map(|form| match *form {
            CLONE_FORM if !enterprise.is_empty() => format!("git clone https://<host>/<owner>/<repo>.git  # <host>: github.com or {enterprise}"),
            PRIVATE_ONLY if !enterprise.is_empty() => format!("{form} On github.com only: there is no form for a GitHub Enterprise host, with --hostname or without."),
            form => form.to_string(),
        })
        .collect();
    let rest = &args[2..];
    let named = forms.iter().any(|form| form.contains("{owner}"))
        && (args.iter().any(|arg| REPO_FLAG.is_match(arg))
            || rest.iter().enumerate().any(|(at, arg)| {
                let after_flag = at > 0 && rest[at - 1].starts_with('-');
                !after_flag && (REPO_URL.is_match(arg) || group == "repo" && REPO_SLUG.is_match(arg))
            }));
    let mut text = format!("Instead of `gh {command}`:\n{}", forms.iter().map(|form| format!("  {form}")).collect::<Vec<_>>().join("\n"));
    if forms.iter().any(|form| form.contains("=@<")) {
        text.push_str(&format!("\n  {FILE_NOTE}"));
    }
    if named {
        text.push_str("\n  The command named a repository: write that repository in place of {owner}/{repo}.");
        if !enterprise.is_empty() {
            text.push_str(" If it is on another host, add --hostname <host>.");
        }
    }
    Some(text)
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Options {
    endpoint: String,
    host: Option<String>,
    method: Option<String>,
    raw_fields: Vec<String>,
    typed_fields: Vec<String>,
    headers: Vec<String>,
    input_file: Option<String>,
    jq: Option<String>,
    include: bool,
    paginate: bool,
    silent: bool,
}

#[derive(Debug, PartialEq)]
enum Parsed {
    Help,
    Refuse(String),
    Api(Options),
}

fn switch_flag(flag: &str) -> Option<&'static str> {
    Some(match flag {
        "-i" | "--include" => "--include",
        "-h" | "--help" => "--help",
        "--paginate" => "--paginate",
        "--silent" => "--silent",
        "--slurp" => "--slurp",
        "--verbose" => "--verbose",
        _ => return None,
    })
}

fn value_flag(flag: &str) -> Option<&'static str> {
    Some(match flag {
        "-X" | "--method" => "--method",
        "-f" | "--raw-field" => "--raw-field",
        "-F" | "--field" => "--field",
        "-H" | "--header" => "--header",
        "-q" | "--jq" => "--jq",
        "-t" | "--template" => "--template",
        "-p" | "--preview" => "--preview",
        "--input" => "--input",
        "--hostname" => "--hostname",
        "--cache" => "--cache",
        _ => return None,
    })
}

fn parse(args: &[String], gh_host: Option<&str>, hosts: &Hosts, version: &str) -> Parsed {
    if args.first().map(String::as_str) != Some("api") {
        return Parsed::Refuse(format!(
            "this gh is {NOT_GH} (Claude Code {version}): `gh api <REST endpoint>` works here, already authenticated through this session's GitHub proxy, and there is no other gh command ({NO_CLI}).\n{}",
            equivalent(args, hosts).unwrap_or_else(|| "Example: gh api repos/{owner}/{repo}/pulls/123".into())
        ));
    }
    let mut options = Options::default();
    let mut positional: Vec<String> = Vec::new();
    let mut host = gh_host.map(str::to_string);
    let mut host_from_env = true;
    let mut given: Vec<(&'static str, String)> = Vec::new();
    let mut at = 1;
    while at < args.len() {
        let word = &args[at];
        if word == "--" {
            positional.extend(args[at + 1..].iter().cloned());
            break;
        }
        if !word.starts_with('-') || word == "-" {
            positional.push(word.clone());
            at += 1;
            continue;
        }
        let long = word.starts_with("--");
        let flags: Vec<String> = if long { vec![word.split('=').next().unwrap_or_default().to_string()] } else { word.chars().skip(1).map(|c| format!("-{c}")).collect() };
        for (index, flag) in flags.iter().enumerate() {
            if let Some(switch) = switch_flag(flag) {
                let off = long && {
                    let lowered = word.to_lowercase();
                    lowered.ends_with("=false") || lowered.ends_with("=0")
                };
                if !long || !off {
                    given.push((switch, String::new()));
                }
                continue;
            }
            let Some(name) = value_flag(flag) else {
                return Parsed::Refuse(format!("unknown {}: {}\n\n{}", if long { "flag" } else { "shorthand flag" }, shown(flag), usage(hosts)));
            };
            let inline = if long {
                word.contains('=').then(|| word[flag.len() + 1..].to_string())
            } else {
                // The characters after this one, `=` dropped from their front.
                let after: String = word.chars().skip(index + 2).collect();
                let after = after.strip_prefix('=').map(str::to_string).unwrap_or(after);
                (!after.is_empty()).then_some(after)
            };
            let value = match inline {
                Some(value) => value,
                None => {
                    at += 1;
                    match args.get(at) {
                        Some(value) => value.clone(),
                        None => return Parsed::Refuse(format!("flag needs an argument: {flag}")),
                    }
                }
            };
            given.push((name, value));
            break;
        }
        at += 1;
    }
    for (flag, value) in given {
        if matches!(flag, "--template" | "--preview" | "--slurp" | "--verbose") {
            return Parsed::Refuse(format!("{flag} is not supported by this built-in gh.\n\n{}", usage(hosts)));
        }
        match flag {
            "--help" => return Parsed::Help,
            "--method" => options.method = Some(value),
            "--raw-field" => options.raw_fields.push(value),
            "--field" => options.typed_fields.push(value),
            "--header" => options.headers.push(value),
            "--jq" => options.jq = Some(value),
            "--input" => options.input_file = Some(value),
            "--hostname" => {
                host = Some(value);
                host_from_env = false;
            }
            "--include" => options.include = true,
            "--paginate" => options.paginate = true,
            "--silent" => options.silent = true,
            _ => {}
        }
    }
    if let Some(host) = host {
        let key = host_key(&host);
        if is_github(&host) {
            options.host = Some(GITHUB.into());
        } else if *hosts == Hosts::Any && host_from_env {
            if !host.is_empty() && !positional.first().is_some_and(|endpoint| endpoint.contains("://")) {
                return Parsed::Refuse(env_names_host("GH_HOST"));
            }
        } else if *hosts == Hosts::Any {
            match enterprise_host(&host) {
                Ok(target) => options.host = Some(target.host),
                Err(refusal) => return Parsed::Refuse(refusal),
            }
        } else if hosts.listed().contains(&key) {
            options.host = Some(key);
        } else {
            return Parsed::Refuse(not_served(&host, hosts.listed(), host_from_env));
        }
    }
    if positional.len() != 1 {
        return Parsed::Refuse(format!("accepts 1 arg(s), received {}\n\n{}", positional.len(), usage(hosts)));
    }
    let endpoint = positional.remove(0);
    if endpoint.is_empty() {
        return Parsed::Refuse("the endpoint is empty; give a REST path such as repos/{owner}/{repo}/pulls".into());
    }
    if options.paginate && options.input_file.is_some() {
        return Parsed::Refuse("the `--paginate` option is not supported with `--input`".into());
    }
    if options.paginate && options.method.as_ref().is_some_and(|method| method.to_uppercase() != "GET") {
        return Parsed::Refuse("the `--paginate` option is not supported for non-GET requests".into());
    }
    if options.silent && options.jq.is_some() {
        return Parsed::Refuse("only one of `--silent` or `--jq` may be used, since `--silent` prints no response body".into());
    }
    options.endpoint = endpoint;
    Parsed::Api(options)
}

#[derive(Clone, Debug, PartialEq)]
enum Field {
    Text(String),
    Number(i64),
    Bool(bool),
    Null,
    Map(Fields),
    List(Vec<Field>),
}

type Fields = Vec<(String, Field)>;

fn position(map: &Fields, key: &str) -> Option<usize> {
    map.iter().position(|(name, _)| name == key)
}

fn field_key(text: &str) -> Result<(Vec<String>, String, Option<String>), Fail> {
    let mut keys = Vec::new();
    let (mut open, mut value_at) = (0usize, 0usize);
    for (at, c) in text.char_indices() {
        if value_at != 0 {
            break;
        }
        match c {
            '[' => {
                if open == 0 {
                    keys.push(text[..at].to_string());
                }
                open = at + 1;
            }
            ']' => keys.push(text.get(open..at).unwrap_or_default().to_string()),
            '=' => {
                if open == 0 {
                    keys.push(text[..at].to_string());
                }
                value_at = at + 1;
            }
            _ => {}
        }
    }
    if keys.first().is_none_or(String::is_empty) {
        return Err(say(format!("invalid key: \"{}\"", shown(text))));
    }
    if value_at == 0 {
        if keys.last().is_some_and(|last| !last.is_empty()) {
            return Err(say(format!("field \"{}\" requires a value separated by an '=' sign", shown(text))));
        }
        return Ok((keys, text.to_string(), None));
    }
    Ok((keys, text[..value_at - 1].to_string(), Some(text[value_at..].to_string())))
}

fn descend<'a>(map: &'a mut Fields, key: &str, next: Option<&str>) -> Result<&'a mut Fields, Fail> {
    let at = position(map, key);
    match next {
        None => {
            let at = match at {
                Some(at) => {
                    if !matches!(map[at].1, Field::Map(_)) {
                        return Err(say(format!("expected map type under \"{}\"", shown(key))));
                    }
                    at
                }
                None => {
                    map.push((key.to_string(), Field::Map(Vec::new())));
                    map.len() - 1
                }
            };
            match &mut map[at].1 {
                Field::Map(inner) => Ok(inner),
                _ => unreachable!("checked above"),
            }
        }
        Some(next) => {
            let at = match at {
                Some(at) => {
                    if !matches!(map[at].1, Field::List(_)) {
                        return Err(say(format!("expected array type under \"{}\"", shown(key))));
                    }
                    at
                }
                None => {
                    map.push((key.to_string(), Field::List(Vec::new())));
                    map.len() - 1
                }
            };
            let Field::List(list) = &mut map[at].1 else { unreachable!("checked above") };
            let reuse = matches!(list.last(), Some(Field::Map(inner)) if position(inner, next).is_none());
            if !reuse {
                list.push(Field::Map(Vec::new()));
            }
            match list.last_mut() {
                Some(Field::Map(inner)) => Ok(inner),
                _ => unreachable!("a map was just pushed"),
            }
        }
    }
}

fn put(map: &mut Fields, keys: &[String], key: &str, value: Option<Field>) -> Result<(), Fail> {
    let mut current = map;
    let mut array = false;
    let mut last = String::new();
    for name in keys {
        if name.is_empty() {
            array = true;
            continue;
        }
        if !last.is_empty() {
            current = descend(current, &last, array.then_some(name.as_str()))?;
            array = false;
        }
        last = name.clone();
    }
    let at = position(current, &last);
    if !array {
        if at.is_some() || value.is_none() {
            return Err(say(if at.is_some() {
                format!("unexpected override existing field under \"{}\"", shown(&last))
            } else {
                format!("field \"{}\" requires a value separated by an '=' sign", shown(key))
            }));
        }
        current.push((last, value.unwrap_or(Field::Null)));
        return Ok(());
    }
    match at {
        Some(at) => match &mut current[at].1 {
            Field::List(list) => list.extend(value),
            _ => return Err(say(format!("expected array type under \"{}\"", shown(&last)))),
        },
        None => current.push((last, Field::List(value.into_iter().collect()))),
    }
    Ok(())
}

fn flatten(map: &Fields) -> Vec<(String, String)> {
    fn walk(out: &mut Vec<(String, String)>, key: &str, value: &Field) {
        match value {
            Field::Map(inner) => {
                for (name, field) in inner {
                    walk(out, &format!("{key}[{name}]"), field);
                }
            }
            Field::List(items) => {
                for item in items {
                    walk(out, &format!("{key}[]"), item);
                }
            }
            Field::Null => out.push((key.to_string(), String::new())),
            Field::Text(text) => out.push((key.to_string(), text.clone())),
            Field::Number(number) => out.push((key.to_string(), number.to_string())),
            Field::Bool(flag) => out.push((key.to_string(), flag.to_string())),
        }
    }
    let mut out = Vec::new();
    for (name, field) in map {
        walk(&mut out, name, field);
    }
    out
}

fn to_json(map: &Fields) -> Value {
    fn value(field: &Field) -> Value {
        match field {
            Field::Text(text) => Value::String(text.clone()),
            Field::Number(number) => Value::from(*number),
            Field::Bool(flag) => Value::Bool(*flag),
            Field::Null => Value::Null,
            Field::Map(inner) => to_json(inner),
            Field::List(items) => Value::Array(items.iter().map(value).collect()),
        }
    }
    Value::Object(map.iter().map(|(name, field)| (name.clone(), value(field))).collect())
}

#[derive(Clone, Debug, PartialEq)]
struct Repository {
    host: String,
    owner: String,
    name: String,
}

#[derive(Clone, Debug, PartialEq)]
struct Found {
    remote: Option<String>,
    repository: Repository,
}

fn path_part(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')) && !text.starts_with('-') && text != "." && text != ".."
}

fn dns_host(text: &str) -> bool {
    if text.is_empty() || !text.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-')) || text.starts_with('-') || !text.contains('.') {
        return false;
    }
    text.rsplit('.').next().is_some_and(|tld| !tld.is_empty() && tld.chars().all(|c| c.is_ascii_alphabetic()))
}

static SCP_REMOTE: LazyLock<Regex> = LazyLock::new(|| re(r"^git@([^:/@]+):([^/]+)/([^/]+?)(?:\.git)?/?$"));
static URL_REMOTE: LazyLock<Regex> = LazyLock::new(|| re(r"^(https?|ssh|git)://(?:[^@/?#]*@)?([^/:?#@]+(?::\d+)?)/([^/]+)/([^/]+?)(?:\.git)?/?$"));

fn remote_repository(url: &str) -> Option<Repository> {
    let url = url.trim();
    if url.contains("%00") || url.contains('\0') {
        return None;
    }
    if let Some(found) = SCP_REMOTE.captures(url) {
        let (host, owner, name) = (&found[1], &found[2], &found[3]);
        return (dns_host(host) && path_part(owner) && path_part(name)).then(|| Repository { host: host.into(), owner: owner.into(), name: name.into() });
    }
    let found = URL_REMOTE.captures(url)?;
    let (scheme, authority) = (&found[1], &found[2]);
    let bare = authority.split(':').next().unwrap_or_default();
    if !dns_host(bare) || !path_part(&found[3]) || !path_part(&found[4]) {
        return None;
    }
    let host = if matches!(scheme, "https" | "http") { authority } else { bare };
    Some(Repository { host: host.into(), owner: found[3].into(), name: found[4].into() })
}

struct Remote {
    name: String,
    marked: bool,
    repository: Repository,
}

fn remotes(listing: &str) -> Vec<Remote> {
    let mut seen: Vec<(String, Option<String>, bool)> = Vec::new();
    for entry in listing.split('\0') {
        let Some((key, value)) = entry.split_once('\n') else { continue };
        let Some(rest) = key.strip_prefix("remote.") else { continue };
        let (name, field) = if let Some(name) = rest.strip_suffix(".url") {
            (name, "url")
        } else if let Some(name) = rest.strip_suffix(".gh-resolved") {
            (name, "gh-resolved")
        } else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        let at = match seen.iter().position(|(seen_name, _, _)| seen_name == name) {
            Some(at) => at,
            None => {
                seen.push((name.to_string(), None, false));
                seen.len() - 1
            }
        };
        if field == "url" {
            seen[at].1.get_or_insert_with(|| value.to_string());
        } else if value == "base" {
            seen[at].2 = true;
        }
    }
    seen.into_iter().filter_map(|(name, url, marked)| Some(Remote { name, marked, repository: remote_repository(&url?)? })).collect()
}

fn on_hosts(repository: &Repository, hosts: &[String]) -> Option<Repository> {
    let host = if is_github(&repository.host) { GITHUB.to_string() } else { host_key(&repository.host) };
    hosts.contains(&host).then(|| Repository { host, ..repository.clone() })
}

fn best_remote(listing: &str, pick: impl Fn(&Repository) -> Option<Repository>) -> Option<Found> {
    let mut ranked: Vec<(i64, String, Repository)> = remotes(listing)
        .into_iter()
        .filter_map(|remote| {
            let repository = pick(&remote.repository)?;
            let rank = if remote.marked { -1 } else { REMOTE_ORDER.iter().position(|name| *name == remote.name).map_or(REMOTE_ORDER.len() as i64, |at| at as i64) };
            Some((rank, remote.name, repository))
        })
        .collect();
    ranked.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    ranked.into_iter().next().map(|(_, name, repository)| Found { remote: Some(name), repository })
}

fn remote_named(remote: Option<&str>) -> String {
    match remote {
        Some(name) if !name.is_empty() && name.len() <= 64 && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')) => format!("this checkout's remote {name}"),
        _ => "one of this checkout's remotes".into(),
    }
}

fn owner_slash_repo(text: &str) -> bool {
    text.split_once('/').is_some_and(|(owner, repo)| !owner.is_empty() && !repo.is_empty() && !repo.contains('/'))
}

struct Filler {
    cwd: PathBuf,
    gh_repo: String,
    gh_repo_host: String,
    hosts: Hosts,
    host: Option<String>,
    repository: Option<Result<Found, String>>,
    branch: Option<Result<String, String>>,
    path_from: Option<Found>,
}

impl Filler {
    fn new(cwd: &Path, gh_repo: Option<&str>, host: Option<String>, hosts: &Hosts) -> Filler {
        Filler {
            cwd: cwd.to_path_buf(),
            gh_repo: gh_repo.unwrap_or_default().to_string(),
            gh_repo_host: host.clone().unwrap_or_else(|| GITHUB.into()),
            hosts: hosts.clone(),
            host,
            repository: None,
            branch: None,
            path_from: None,
        }
    }

    fn path_filled_from_host(&self) -> Option<String> {
        self.path_from.as_ref().map(|found| found.repository.host.clone())
    }

    fn path_filled_from_remote(&self) -> Option<String> {
        self.path_from.as_ref().and_then(|found| found.remote.clone())
    }

    fn fill(&mut self, text: &str, encode: bool) -> Result<String, Fail> {
        let mut values: Vec<(String, String)> = Vec::new();
        let names: Vec<String> = PLACEHOLDER.captures_iter(text).map(|found| found.get(1).or(found.get(2)).map_or(String::new(), |name| name.as_str().to_string())).collect();
        for name in names {
            if values.iter().any(|(seen, _)| *seen == name) {
                continue;
            }
            if name == "branch" {
                let branch = self.branch.get_or_insert_with(|| find_branch(&self.cwd)).clone().map_err(Fail::Say)?;
                let branch = if encode { branch.split('/').map(encode_component).collect::<Vec<_>>().join("/") } else { branch };
                values.push((name, branch));
            } else {
                if self.repository.is_none() {
                    self.repository = Some(self.find_repository());
                }
                let found = self.repository.clone().unwrap_or_else(|| Err(String::new())).map_err(Fail::Say)?;
                let value = if name == "owner" { found.repository.owner.clone() } else { found.repository.name.clone() };
                if encode && value.contains('/') {
                    return Err(say(format!("{{{name}}} would be more than one path segment here (this checkout's repository is a nested project path, not OWNER/REPO): spell the endpoint out")));
                }
                values.push((name, value));
                if encode {
                    self.path_from = Some(found);
                }
            }
        }
        Ok(PLACEHOLDER
            .replace_all(text, |found: &regex::Captures| {
                let name = found.get(1).or(found.get(2)).map_or("", |name| name.as_str());
                values.iter().find(|(seen, _)| seen == name).map_or_else(|| found[0].to_string(), |(_, value)| value.clone())
            })
            .into_owned())
    }

    fn find_repository(&self) -> Result<Found, String> {
        match &self.hosts {
            Hosts::Any => self.find_on_any_host(),
            Hosts::Listed(hosts) => self.find_on_served_host(hosts),
        }
    }

    fn remote_listing(&self) -> String {
        git(&self.cwd, &["config", "-z", "--get-regexp", r"^remote\..+\.(url|gh-resolved)$"]).unwrap_or_default()
    }

    fn gh_repo_repository(&self) -> Option<Repository> {
        let prefix = if owner_slash_repo(&self.gh_repo) { format!("{}/", self.gh_repo_host) } else { String::new() };
        remote_repository(&format!("https://{prefix}{}", self.gh_repo))
    }

    fn find_on_served_host(&self, enterprise: &[String]) -> Result<Found, String> {
        let served: Vec<String> = std::iter::once(GITHUB.to_string()).chain(enterprise.iter().cloned()).collect();
        let wanted: Vec<String> = match &self.host {
            None => served.clone(),
            Some(host) => vec![host.clone()],
        };
        let found = if self.gh_repo.is_empty() {
            let listing = self.remote_listing();
            let found = best_remote(&listing, |repository| on_hosts(repository, &wanted));
            let elsewhere = remotes(&listing).into_iter().find(|remote| on_hosts(&remote.repository, &served).is_none());
            if found.is_none() {
                if let Some(elsewhere) = elsewhere {
                    if best_remote(&listing, |repository| on_hosts(repository, &served)).is_none() {
                        return Err(format!("{{owner}}/{{repo}} would be this checkout's repository, whose remote is on another host: {}", not_served(&elsewhere.repository.host, enterprise, false)));
                    }
                }
            }
            found
        } else {
            let repository = self.gh_repo_repository();
            if let Some(repository) = &repository {
                if on_hosts(repository, &served).is_none() {
                    return Err(not_served(&repository.host, enterprise, false));
                }
            }
            repository.and_then(|repository| on_hosts(&repository, &wanted)).map(|repository| Found { remote: None, repository })
        };
        found.ok_or_else(|| {
            let other = wanted.iter().any(|host| host != GITHUB);
            format!(
                "could not tell which {} repository {{owner}}/{{repo}} is: set GH_REPO={}OWNER/REPO or spell the repository out in the endpoint{}",
                wanted.join(" or "),
                if other { "[HOST/]" } else { "" },
                if wanted.len() > 1 { " and name its host with --hostname" } else { "" }
            )
        })
    }

    fn find_on_any_host(&self) -> Result<Found, String> {
        let wanted = vec![self.host.clone().unwrap_or_else(|| GITHUB.into())];
        let found = if self.gh_repo.is_empty() {
            let listing = self.remote_listing();
            let mut found = best_remote(&listing, |repository| on_hosts(repository, &wanted));
            if found.is_none() && self.host.is_none() {
                if let Some(other) = best_remote(&listing, |repository| Some(repository.clone())) {
                    let target = enterprise_host(&other.repository.host).map_err(|refusal| format!("{{owner}}/{{repo}} would be the repository of {}: {refusal}", remote_named(other.remote.as_deref())))?;
                    found = Some(Found { remote: other.remote, repository: Repository { host: target.host, ..other.repository } });
                }
            }
            found
        } else {
            let repository = self.gh_repo_repository();
            if let Some(repository) = &repository {
                if !owner_slash_repo(&self.gh_repo) && !is_github(&repository.host) {
                    return Err(env_names_host("GH_REPO"));
                }
            }
            repository.and_then(|repository| on_hosts(&repository, &wanted)).map(|repository| Found { remote: None, repository })
        };
        found.ok_or_else(|| {
            format!(
                "could not tell which {}repository {{owner}}/{{repo}} is: set GH_REPO=OWNER/REPO or spell the repository out in the endpoint{}",
                self.host.as_ref().map_or(String::new(), |host| format!("{host} ")),
                if self.host.is_none() { " and name its host with --hostname" } else { "" }
            )
        })
    }
}

fn find_branch(cwd: &Path) -> Result<String, String> {
    git(cwd, &["symbolic-ref", "--quiet", "--short", "HEAD"]).ok_or_else(|| "could not tell the current branch for {branch}: spell the branch out".to_string())
}

fn git(cwd: &Path, args: &[&str]) -> Option<String> {
    let mut command = crate::config::git_read_command(cwd);
    command.args(["-c", "safe.bareRepository=explicit", "-c", "protocol.file.allow=never"]).args(args);
    command.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null());
    let mut child = command.spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut out = Vec::new();
        let _ = stdout.read_to_end(&mut out);
        out
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if std::time::Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let out = String::from_utf8_lossy(&reader.join().ok()?).trim().to_string();
    (status.success() && !out.is_empty()).then_some(out)
}

fn encode_component(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn plain_endpoint(text: &str) -> Result<(), Fail> {
    if text.chars().any(|c| c.is_control() || c == '\\' || c.is_whitespace() && c != ' ') {
        return Err(say("the endpoint contains a tab, a line break, a control character or a backslash"));
    }
    Ok(())
}

fn only_to(api_base: &str) -> String {
    format!("this gh sends requests to {} only; give a REST path such as repos/{{owner}}/{{repo}}/pulls", api_base.replacen("https://", "", 1))
}

fn same_origin(url: &Url, base: &Url) -> bool {
    url.scheme() == base.scheme() && url.host_str() == base.host_str() && url.port_or_known_default() == base.port_or_known_default() && url.port() == base.port() && url.username().is_empty() && url.password().is_none()
}

fn path_problem(path: &str, strict: bool) -> Option<String> {
    let mut decoded = path.to_string();
    let mut rounds = 0;
    loop {
        let next = percent_decode_latin1(&decoded);
        if next == decoded {
            break;
        }
        if rounds == 4 {
            return Some("the path is percent-encoded more than 4 times over; spell it plainly".into());
        }
        decoded = next;
        rounds += 1;
    }
    let mut depth = 0;
    for segment in decoded.to_lowercase().replace('\\', "/").split('/') {
        let segment = segment.split(';').next().unwrap_or_default();
        if segment == ".." {
            if strict {
                return Some("the path holds a `..` segment (percent-encoded, or with `;` parameters); spell it plainly".into());
            }
            depth = 0;
        } else if depth == 0 && segment.strip_prefix("graphql").is_some_and(|rest| !rest.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')) {
            return Some(NO_GRAPHQL.into());
        } else if !segment.is_empty() && segment != "." && !matches!(segment, "api" | "v3" | "uploads") {
            depth += 1;
        }
    }
    decoded.chars().any(|c| c <= '\u{1f}' || c == '\u{7f}').then(|| "the path contains an encoded control character".into())
}

fn percent_decode_latin1(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        if c == '%' {
            if let Some(hex) = text.get(at + 1..at + 3).filter(|hex| hex.chars().all(|c| c.is_ascii_hexdigit())) {
                out.push(char::from(u8::from_str_radix(hex, 16).unwrap_or_default()));
                chars.next();
                chars.next();
                continue;
            }
        }
        out.push(c);
    }
    out
}

fn under_base(mut url: Url, api_base: &str, refusal: &str) -> Result<Url, Fail> {
    let base = Url::parse(api_base).map_err(|_| say(BAD_PATH))?;
    if !same_origin(&url, &base) {
        return Err(say(refusal));
    }
    if let Some(problem) = path_problem(url.path(), base.path() != "/") {
        return Err(say(problem));
    }
    if base.path() != "/" && !url.path().starts_with(&format!("{}/", base.path())) {
        return Err(say(refusal));
    }
    url.set_fragment(None);
    Ok(url)
}

fn target_for(host: &str, default_base: &str, hosts: &Hosts) -> Result<Target, Fail> {
    if host == GITHUB {
        return Ok(Target { host: host.into(), api_base: default_base.into() });
    }
    match hosts {
        Hosts::Listed(_) => Ok(Target { host: host.into(), api_base: api_base(host) }),
        Hosts::Any => enterprise_host(host).map_err(Fail::Say),
    }
}

fn endpoint_target(endpoint: &str, default_base: &str, hosts: &Hosts) -> Result<Option<Target>, Fail> {
    let Some(scheme_end) = endpoint.find("://") else { return Ok(None) };
    plain_endpoint(endpoint)?;
    let after = &endpoint[scheme_end + 3..];
    let origin = match after.find(['/', '?', '#']) {
        Some(at) => &endpoint[..scheme_end + 3 + at],
        None => endpoint,
    };
    if !endpoint[..scheme_end].contains(['/', '?', '#']) && PLACEHOLDER.is_match(origin) {
        return Err(say("{owner}, {repo} and {branch} are filled in only in the path and query of an endpoint: this one is a URL with a placeholder before its path"));
    }
    let url = Url::parse(endpoint).map_err(|_| say(BAD_PATH))?;
    let hostname = url.host_str().unwrap_or_default().to_string();
    let default_host = Url::parse(default_base).ok().and_then(|base| base.host_str().map(str::to_string)).unwrap_or_default();
    let listed = hosts.listed().contains(&hostname);
    let other = url.scheme() == "https" && hostname != default_host && !is_github(&hostname);
    if other && !listed && *hosts != Hosts::Any {
        return Err(say(not_served(&hostname, hosts.listed(), false)));
    }
    let target = target_for(if listed || other { &hostname } else { GITHUB }, default_base, hosts)?;
    let base = Url::parse(&target.api_base).map_err(|_| say(BAD_PATH))?;
    if !same_origin(&url, &base) {
        return Err(say(only_to(&target.api_base)));
    }
    Ok(Some(target))
}

fn endpoint_url(endpoint: &str, api_base: &str) -> Result<Url, Fail> {
    plain_endpoint(endpoint)?;
    let url = if endpoint.contains("://") {
        Url::parse(endpoint)
    } else {
        let base_path = Url::parse(api_base).map(|base| base.path().trim_matches('/').to_string()).unwrap_or_default();
        let relative = endpoint.strip_prefix('/').unwrap_or(endpoint);
        let under = !base_path.is_empty() && format!("{}/", relative.to_lowercase()).starts_with(&format!("{}/", base_path.to_lowercase()));
        let relative = if under { relative[base_path.len()..].trim_start_matches('/') } else { relative };
        Url::parse(&format!("{api_base}/")).and_then(|base| base.join(relative))
    }
    .map_err(|_| say(BAD_PATH))?;
    under_base(url, api_base, &only_to(api_base))
}

fn redirect_target(location: &str, from: &Url, api_base: &str) -> Result<Url, Fail> {
    let url = from.join(location).map_err(|_| say("refusing a redirect whose Location is not a URL"))?;
    let authority = match (url.host_str(), url.port()) {
        (Some(host), Some(port)) => format!("{host}:{port}"),
        (Some(host), None) => host.to_string(),
        _ => String::new(),
    };
    let named = if authority.is_empty() || authority.len() > HOST_SHOWN_MAX { "another host".to_string() } else { format!("{}://{authority}", url.scheme()) };
    let credentials = if url.username().is_empty() && url.password().is_none() { "" } else { " with a username or password in its URL" };
    let base_host = Url::parse(api_base).ok().and_then(|base| base.host_str().map(str::to_string)).unwrap_or_default();
    let mut refusal = format!("refusing a redirect to {named}{credentials}: this gh sends requests to {api_base} only, and running the command again or with other flags will not change that.");
    if url.host_str().is_some_and(|host| !host.is_empty() && host != base_host) {
        refusal.push_str(" GitHub serves logs, archives, artifacts and release files from other hosts, which this built-in gh does not contact.");
    }
    if ACTIONS_PATH.is_match(from.path()) {
        refusal.push_str(" For a failed CI job read repos/{owner}/{repo}/actions/runs/<run-id>/jobs (its steps) and repos/{owner}/{repo}/check-runs/<check-run-id>/annotations.");
    }
    under_base(url, api_base, &refusal)
}

fn keep_repos_path(next: Url, current: &Url, api_base: &str) -> Url {
    let base_path = Url::parse(api_base).map(|base| base.path().trim_end_matches('/').to_string()).unwrap_or_default();
    let tail = |path: &str| path.get(base_path.len()..).unwrap_or_default().to_string();
    static BY_ID: LazyLock<Regex> = LazyLock::new(|| re(r"^/repositories/\d+(/.*?)?/?$"));
    static BY_NAME: LazyLock<Regex> = LazyLock::new(|| re(r"^/repos/[^/]+/[^/]+(/.*?)?/?$"));
    let (next_tail, current_tail) = (tail(next.path()), tail(current.path()));
    let (Some(by_id), Some(by_name)) = (BY_ID.captures(&next_tail), BY_NAME.captures(&current_tail)) else { return next };
    if by_id.get(1).map(|m| m.as_str()) != by_name.get(1).map(|m| m.as_str()) {
        return next;
    }
    let mut kept = current.clone();
    kept.set_query(next.query());
    kept
}

fn set_query(url: &mut Url, add: &[(String, String)], per_page: bool) {
    let mut pairs: Vec<(String, String)> = url.query_pairs().map(|(k, v)| (k.into_owned(), v.into_owned())).collect();
    pairs.extend(add.iter().cloned());
    if per_page && !pairs.iter().any(|(key, _)| key == "per_page") {
        pairs.push(("per_page".into(), "100".into()));
    }
    if add.is_empty() && !(per_page && !url.query_pairs().any(|(key, _)| key == "per_page")) {
        return;
    }
    url.set_query(None);
    url.query_pairs_mut().extend_pairs(&pairs);
}

fn request_headers(given: &[String], body: bool) -> Result<Vec<(String, String)>, Fail> {
    let mut headers: Vec<(String, String)> = vec![("accept".into(), "*/*".into()), ("x-github-api-version".into(), API_VERSION.into())];
    if body {
        headers.push(("content-type".into(), "application/json; charset=utf-8".into()));
    }
    for header in given {
        let Some((name, value)) = header.split_once(':') else {
            return Err(say(format!("header \"{}\" requires a value separated by ':'", shown(header))));
        };
        let (name, value) = (name.trim().to_lowercase(), value.trim().to_string());
        if !SETTABLE_HEADERS.contains(&name.as_str()) {
            let named = if !name.is_empty() && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-') { format!("{name} ") } else { String::new() };
            return Err(say(format!("the {named}header cannot be set through this session's GitHub proxy; headers that can: {}", SETTABLE_HEADERS.join(", "))));
        }
        if value.chars().any(|c| c.is_control() && c != '\t') {
            return Err(say(format!("the {name} header value contains a control character")));
        }
        match headers.iter_mut().find(|(seen, _)| *seen == name) {
            Some(slot) => slot.1 = value,
            None => headers.push((name, value)),
        }
    }
    headers.push(("authorization".into(), format!("token {TOKEN_PLACEHOLDER}")));
    headers.push(("user-agent".into(), format!("claude-code-gh-standin/{}", crate::config::VERSION)));
    Ok(headers)
}

fn read_input(path: &str, stdin: &mut dyn Read) -> Result<Vec<u8>, Fail> {
    let too_large = || say(format!("{} is larger than {} MB, the most this gh sends", if path == "-" { "standard input".to_string() } else { shown(path) }, BODY_MAX / 1_048_576));
    let mut bytes = Vec::new();
    let read = if path == "-" {
        stdin.take(BODY_MAX as u64 + 1).read_to_end(&mut bytes).map(|_| ())
    } else {
        std::fs::File::open(path).and_then(|file| file.take(BODY_MAX as u64 + 1).read_to_end(&mut bytes)).map(|_| ())
    };
    if let Err(error) = read {
        if path == "-" {
            return Err(too_large());
        }
        return Err(say(format!("could not read {} ({})", shown(path), errno_name(&error))));
    }
    if bytes.len() > BODY_MAX {
        return Err(too_large());
    }
    Ok(bytes)
}

fn errno_name(error: &std::io::Error) -> &'static str {
    match error.kind() {
        std::io::ErrorKind::NotFound => "ENOENT",
        std::io::ErrorKind::PermissionDenied => "EACCES",
        _ => match crate::platform::errno(&error) {
            Some(libc::EISDIR) => "EISDIR",
            Some(libc::ENOTDIR) => "ENOTDIR",
            Some(libc::ELOOP) => "ELOOP",
            _ => "unreadable",
        },
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Request {
    pub method: String,
    pub url: Url,
    pub body: Option<Vec<u8>>,
    pub headers: Vec<(String, String)>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Response {
    pub status: u16,
    pub status_text: String,
    pub headers: Vec<(String, Vec<String>)>,
    pub body: Vec<u8>,
}

impl Response {
    fn header(&self, name: &str) -> Option<String> {
        self.headers.iter().find(|(seen, _)| seen == name).map(|(_, values)| values.join(", "))
    }
}

type Sender = dyn FnMut(Request) -> Pin<Box<dyn Future<Output = Result<Response, Fail>> + Send>> + Send;

async fn send_following(first: Request, send: &mut Sender, api_base: &str, answered: &mut bool) -> Result<Response, Fail> {
    let mut request = first;
    let mut hops = 0;
    loop {
        let response = send(request.clone()).await?;
        *answered = true;
        let location = response.header("location").unwrap_or_default();
        if ![301, 302, 303, 307, 308].contains(&response.status) || location.is_empty() {
            return Ok(response);
        }
        if hops == REDIRECTS_MAX {
            return Err(say(format!("stopped after {REDIRECTS_MAX} redirects")));
        }
        let url = redirect_target(&location, &request.url, api_base)?;
        request = if matches!(response.status, 307 | 308) {
            Request { url, ..request }
        } else {
            Request {
                method: if request.method == "HEAD" { "HEAD".into() } else { "GET".into() },
                url,
                body: None,
                headers: request.headers.into_iter().filter(|(name, _)| name != "content-type").collect(),
            }
        };
        hops += 1;
    }
}

fn head_text(response: &Response) -> String {
    let mut lines = vec![format!("HTTP/1.1 {} {}", response.status, response.status_text).trim_end().to_string()];
    let mut headers = response.headers.clone();
    headers.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, values) in headers {
        let shown: String = name
            .split('-')
            .map(|part| {
                let mut chars = part.chars();
                chars.next().map_or(String::new(), |first| first.to_ascii_uppercase().to_string() + chars.as_str())
            })
            .collect::<Vec<_>>()
            .join("-");
        for value in values {
            lines.push(format!("{shown}: {value}"));
        }
    }
    format!("{}\r\n\r\n", lines.join("\r\n"))
}

fn error_text(status: u16, body: &[u8]) -> String {
    let fallback = format!("HTTP {status}");
    let parsed: Option<Value> = (body.len() <= ERROR_BODY_MAX).then(|| serde_json::from_slice(body).ok()).flatten();
    let Some(Value::Object(object)) = parsed else { return fallback };
    let message = object.get("message").and_then(Value::as_str).filter(|text| !text.is_empty());
    match object.get("errors") {
        Some(Value::String(errors)) if !errors.is_empty() => {
            return match message {
                Some(message) => format!("{errors} ({message})"),
                None => errors.clone(),
            };
        }
        _ => {}
    }
    if let Some(message) = message {
        return format!("{message} (HTTP {status})");
    }
    let found: Vec<String> = object
        .get("errors")
        .and_then(Value::as_array)
        .map(|errors| {
            errors
                .iter()
                .filter_map(|error| match error {
                    Value::String(text) => Some(text.clone()),
                    Value::Object(entry) => entry.get("message").and_then(Value::as_str).map(str::to_string),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();
    if found.is_empty() {
        fallback
    } else {
        found.join("\n")
    }
}

fn refused_status(status: u16) -> bool {
    (400..500).contains(&status) && status != 408 && status != 429
}

fn fail_text(fail: &Fail) -> String {
    match fail {
        Fail::Say(text) => text.clone(),
        Fail::StdoutGone => String::new(),
        Fail::Tunnel { status, headers } => {
            let shown = if *status == 0 { "no readable reply".to_string() } else { format!("HTTP {status}") };
            let header = |name: &str| headers.iter().find(|(seen, _)| seen == name).map(|(_, value)| value.clone()).unwrap_or_default();
            if *status == 407 && header("proxy-authenticate").contains(&format!("realm=\"{PROXY_REALM}\"")) {
                return "this session's GitHub proxy did not accept this gh: the file with the session's secret, beside the CA bundle, is missing, unreadable or out of date. Run the command once more; if it fails again, stop: the built-in gh cannot be used until this session's GitHub proxy starts again".into();
            }
            if refused_status(*status) {
                return format!("this session's GitHub proxy refused the connection ({shown}); do not retry unchanged");
            }
            let retry = header("retry-after");
            let seconds = (retry.len() <= 3 && !retry.is_empty() && retry.chars().all(|c| c.is_ascii_digit())).then(|| retry.parse::<u64>().unwrap_or(0)).unwrap_or(0);
            let wait = if seconds > 1 && seconds <= RETRY_AFTER_MAX { format!("{seconds} seconds") } else { "a few seconds".into() };
            format!("this session's GitHub proxy could not open the connection ({shown}); nothing was sent. This can be temporary: wait {wait} and run the command once more. If it fails again, stop.")
        }
        Fail::TooLarge => format!("the response is larger than {} MB, the most this gh reads; ask for less (per_page, a narrower endpoint)", RESPONSE_MAX / 1_048_576),
        Fail::BodyTooLarge => "the request body is too large".into(),
        Fail::Network(code) => format!("could not reach GitHub through this session's GitHub proxy{}", code.as_ref().map_or(String::new(), |code| format!(" ({code})"))),
    }
}

fn host_note(note: Option<&str>, answered: bool, no_connection: bool) -> String {
    match note {
        None if no_connection => format!("{NO_GHES_CONNECTION}\n"),
        None => String::new(),
        Some(note) => format!("this request {} {note}{}\n", if answered { "went to" } else { "was for" }, if no_connection { format!(" {NO_GHES_CONNECTION}") } else { String::new() }),
    }
}

fn tool_stderr(text: &[u8]) -> String {
    let text = crate::tui::hooks_panel::visible(&String::from_utf8_lossy(text));
    if text.is_empty() || text.ends_with('\n') {
        text
    } else {
        format!("{text}\n")
    }
}

pub(crate) trait Out {
    fn stdout(&mut self, bytes: &[u8]) -> Result<(), Fail>;
    fn stderr(&mut self, text: &str);
}

struct Terminal;

impl Out for Terminal {
    fn stdout(&mut self, bytes: &[u8]) -> Result<(), Fail> {
        let mut out = std::io::stdout().lock();
        out.write_all(bytes).and_then(|()| out.flush()).map_err(|_| Fail::StdoutGone)
    }

    fn stderr(&mut self, text: &str) {
        let _ = std::io::stderr().write_all(text.as_bytes());
    }
}

pub(crate) struct Context<'a> {
    pub cwd: PathBuf,
    pub path: String,
    pub gh_host: Option<String>,
    pub gh_repo: Option<String>,
    pub ca: String,
    pub hosts: Hosts,
    pub api_origin: Option<String>,
    pub stdin: &'a mut dyn Read,
    pub send: &'a mut Sender,
}

fn which(name: &str, path: &str) -> Option<PathBuf> {
    let absolute = std::env::join_paths(std::env::split_paths(path).filter(|dir| dir.is_absolute())).ok()?;
    crate::platform::which_in(name, Some(&absolute), crate::runtime_env::var_os("PATHEXT").as_deref())
}

fn run_jq(jq: &Path, filter: &str, cwd: &Path, input: Option<&[u8]>) -> (i32, Vec<u8>, Vec<u8>) {
    let mut command = crate::platform::command(jq);
    if cfg!(windows) {
        command.arg("--binary");
    }
    command.args(["-r", "-c", &format!(" {filter}")]).current_dir(cwd);
    command.stdin(if input.is_some() { std::process::Stdio::piped() } else { std::process::Stdio::null() });
    command.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    let Ok(mut child) = command.spawn() else { return (1, Vec::new(), Vec::new()) };
    if let (Some(input), Some(mut stdin)) = (input, child.stdin.take()) {
        let input = input.to_vec();
        std::thread::spawn(move || {
            let _ = stdin.write_all(&input);
        });
    }
    let (mut out, mut err) = (child.stdout.take(), child.stderr.take());
    let reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(out) = out.as_mut() {
            let _ = out.read_to_end(&mut bytes);
        }
        bytes
    });
    let mut errors = Vec::new();
    if let Some(err) = err.as_mut() {
        let _ = err.read_to_end(&mut errors);
    }
    let deadline = std::time::Instant::now() + TIMEOUT;
    let code = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code().unwrap_or(1),
            Ok(None) if std::time::Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break 1;
            }
        }
    };
    (code, reader.join().unwrap_or_default(), errors)
}

async fn api(options: Options, ctx: &mut Context<'_>, out: &mut dyn Out) -> Result<i32, Fail> {
    if crate::env_registry::js_truthy("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC") {
        return Err(say("the built-in gh api is off in this session: nonessential network traffic is disabled (CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC)"));
    }
    let hosts = ctx.hosts.clone();
    let default_base = ctx.api_origin.clone().unwrap_or_else(|| api_base(GITHUB));
    let named = endpoint_target(&options.endpoint, &default_base, &hosts)?;
    let mut filler = Filler::new(&ctx.cwd, ctx.gh_repo.as_deref(), named.as_ref().map(|target| target.host.clone()).or(options.host.clone()), &hosts);
    let mut fields: Fields = Vec::new();
    for raw in &options.raw_fields {
        let (keys, key, value) = field_key(raw)?;
        put(&mut fields, &keys, &key, value.map(Field::Text))?;
    }
    for typed in &options.typed_fields {
        let (keys, key, value) = field_key(typed)?;
        let value = match value {
            None => None,
            Some(value) if value.starts_with('@') => Some(Field::Text(String::from_utf8_lossy(&read_input(&value[1..], ctx.stdin)?).into_owned())),
            Some(value) => Some(match value.as_str() {
                text if is_safe_integer(text) => Field::Number(text.parse().unwrap_or_default()),
                "true" => Field::Bool(true),
                "false" => Field::Bool(false),
                "null" => Field::Null,
                text => Field::Text(filler.fill(text, false)?),
            }),
        };
        put(&mut fields, &keys, &key, value)?;
    }
    let has_input = options.input_file.is_some();
    let method = options.method.clone().unwrap_or_else(|| if !fields.is_empty() || has_input { "POST".into() } else { "GET".into() }).to_uppercase();
    if options.paginate && method != "GET" {
        return Err(say("the `--paginate` option is not supported for non-GET requests; with fields the method is POST unless `-X GET` sends them as query parameters"));
    }
    let endpoint = filler.fill(&options.endpoint, true)?;
    let filled = endpoint_target(&endpoint, &default_base, &hosts)?;
    if filled.as_ref().map(|t| &t.host) != named.as_ref().map(|t| &t.host) || filled.as_ref().map(|t| &t.api_base) != named.as_ref().map(|t| &t.api_base) {
        return Err(say("filling in {owner}, {repo} or {branch} would change the host of the endpoint: spell the endpoint out"));
    }
    let chosen = filled.as_ref().map(|t| t.host.clone()).or(options.host.clone()).or_else(|| filler.path_filled_from_host());
    let target = match filled {
        Some(target) => target,
        None => target_for(chosen.as_deref().unwrap_or(GITHUB), &default_base, &hosts)?,
    };
    let mut note = None;
    if target.host != GITHUB && hosts == Hosts::Any {
        let why = if named.is_some() {
            "the host in the endpoint URL".to_string()
        } else if options.host.is_some() {
            "the host --hostname names".to_string()
        } else {
            format!("the host of {}", remote_named(filler.path_filled_from_remote().as_deref()))
        };
        note = Some(format!("{}, not {GITHUB}: {why}.", target.host));
    }
    let mut url = endpoint_url(&endpoint, &target.api_base)?;
    let mut body: Option<Vec<u8>> = None;
    if method == "GET" || has_input {
        set_query(&mut url, &flatten(&fields), false);
        if let Some(file) = &options.input_file {
            body = Some(read_input(file, ctx.stdin)?);
        }
    } else if !fields.is_empty() {
        body = Some(serde_json::to_string(&to_json(&fields)).unwrap_or_default().into_bytes());
    }
    if options.paginate {
        set_query(&mut url, &[], true);
    }
    let headers = request_headers(&options.headers, body.is_some())?;
    let jq = match &options.jq {
        None => None,
        Some(_) => Some(which("jq", &ctx.path).ok_or_else(|| say("--jq needs jq, which is not installed on this machine (not found on PATH): run the command without --jq and pipe the output to a JSON tool that is installed."))?),
    };
    if let (Some(jq), Some(filter)) = (&jq, &options.jq) {
        let (code, _, errors) = run_jq(jq, filter, &ctx.cwd, None);
        if code == JQ_COMPILE_ERROR {
            out.stderr(&format!("{}gh: no request was sent: the jq on this machine could not compile the --jq filter. Change the filter, or run the command without --jq and pipe the output to a JSON tool that is installed.\n", tool_stderr(&errors)));
            return Ok(1);
        }
    }
    {
        use tokio_rustls::rustls::pki_types::{pem::PemObject, CertificateDer};
        if CertificateDer::pem_slice_iter(ctx.ca.as_bytes()).next().is_none_or(|first| first.is_err()) {
            return Err(say("could not read this session's GitHub proxy CA bundle (no certificate in it)."));
        }
    }
    if body.as_ref().is_some_and(|body| body.len() > BODY_MAX) {
        return Err(Fail::BodyTooLarge);
    }
    let (mut opened, mut separated) = (false, false);
    let noted = note.is_some();
    loop {
        let mut answered = false;
        let request = Request { method: method.clone(), url: url.clone(), body: body.clone(), headers: headers.clone() };
        let response = match send_following(request, ctx.send, &target.api_base, &mut answered).await {
            Ok(response) => response,
            Err(error) => {
                let status = match &error {
                    Fail::Tunnel { status, .. } => Some(*status),
                    _ => None,
                };
                let told = if noted { host_note(note.as_deref(), answered, status.is_some_and(refused_status)) } else { String::new() };
                if told.is_empty() || matches!(error, Fail::StdoutGone) {
                    return Err(error);
                }
                out.stderr(&format!("gh: {}\n{told}", fail_text(&error)));
                return Ok(1);
            }
        };
        let failed = response.status > 299;
        let shown_note = note.take();
        if let Some(text) = shown_note.as_deref().filter(|_| !failed) {
            out.stderr(&host_note(Some(text), true, false));
        }
        let next = if options.paginate { response.header("link").and_then(|link| NEXT_LINK.captures(&link).map(|found| found[1].to_string())) } else { None };
        if options.include {
            out.stdout(head_text(&response).as_bytes())?;
        }
        let data = &response.body;
        if !data.is_empty() && !options.silent {
            if let (Some(jq), Some(filter), false) = (&jq, &options.jq, failed) {
                let (code, stdout, errors) = run_jq(jq, filter, &ctx.cwd, Some(data));
                out.stdout(&stdout)?;
                if code != 0 {
                    out.stderr(&tool_stderr(&errors));
                    if method != "GET" {
                        out.stderr(&format!("gh: the {method} was sent (last response: HTTP {}), but --jq could not filter the response. Running the command again would send the {method} again.\n", response.status));
                    }
                    return Ok(1);
                }
            } else if options.paginate && !options.include && !failed && JSON_TYPE.is_match(&response.header("content-type").unwrap_or_default()) && data.first() == Some(&b'[') && data.last() == Some(&b']') {
                // `--paginate`: each page's array joins one array.
                let inner = &data[1..data.len() - 1];
                if !opened {
                    out.stdout(b"[")?;
                    opened = true;
                }
                if inner.iter().any(|byte| !matches!(byte, b' ' | b'\t' | b'\n' | b'\r')) {
                    if separated {
                        out.stdout(b",")?;
                    }
                    out.stdout(inner)?;
                    separated = true;
                }
            } else {
                out.stdout(data)?;
            }
        }
        if failed {
            out.stderr(&format!("gh: {}\n", crate::tui::hooks_panel::visible(&error_text(response.status, data))));
            let denied = [401, 403, 404].contains(&response.status);
            let told = if noted { host_note(shown_note.as_deref(), true, denied || response.header("x-proxy-error").is_some()) } else { String::new() };
            if !told.is_empty() {
                out.stderr(&told);
            } else if hosts != Hosts::Any && chosen.is_none() && !hosts.listed().is_empty() && denied {
                out.stderr(&format!("this request went to {GITHUB}; for a repository on {}, add --hostname <host> or write the endpoint as repos/{{owner}}/{{repo}}/...\n", hosts.listed().join(" or ")));
            }
            return Ok(1);
        }
        let Some(next) = next else {
            if opened {
                out.stdout(b"]")?;
            }
            return Ok(0);
        };
        url = keep_repos_path(endpoint_url(&next, &target.api_base)?, &url, &target.api_base);
    }
}

fn is_safe_integer(text: &str) -> bool {
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) && text.parse::<i64>().is_ok_and(|n| n.unsigned_abs() <= 9_007_199_254_740_991)
}

async fn command(args: &[String], ctx: &mut Context<'_>, out: &mut dyn Out) -> i32 {
    let hosts = match &ctx.hosts {
        Hosts::Any => Hosts::Any,
        Hosts::Listed(hosts) => Hosts::Listed(hosts.iter().filter(|host| !host.ends_with(GHE_SUFFIX) && Url::parse(&api_base(host)).ok().and_then(|url| url.host_str().map(str::to_string)).as_deref() == Some(host.as_str())).cloned().collect()),
    };
    ctx.hosts = hosts.clone();
    let result = match parse(args, ctx.gh_host.as_deref(), &hosts, crate::config::VERSION) {
        Parsed::Help => out.stdout(usage(&hosts).as_bytes()).map(|()| 0),
        Parsed::Refuse(message) => {
            out.stderr(&format!("gh: {message}\n"));
            Ok(1)
        }
        Parsed::Api(options) => api(options, ctx, out).await,
    };
    match result {
        Ok(code) => code,
        Err(Fail::StdoutGone) => STDOUT_GONE,
        Err(error) => {
            out.stderr(&format!("gh: {}\n", fail_text(&error)));
            1
        }
    }
}

fn network_code(error: &(dyn std::error::Error + 'static)) -> Option<String> {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(error) = current {
        if let Some(io) = error.downcast_ref::<std::io::Error>() {
            if let Some(inner) = io.get_ref().and_then(|inner| inner.downcast_ref::<tokio_rustls::rustls::Error>()) {
                return tls_code(inner);
            }
            return Some(
                match io.kind() {
                    std::io::ErrorKind::ConnectionRefused => "ECONNREFUSED",
                    std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::UnexpectedEof => "ECONNRESET",
                    std::io::ErrorKind::BrokenPipe => "EPIPE",
                    std::io::ErrorKind::TimedOut => "ETIMEDOUT",
                    _ => return None,
                }
                .into(),
            );
        }
        if let Some(tls) = error.downcast_ref::<tokio_rustls::rustls::Error>() {
            return tls_code(tls);
        }
        current = error.source();
    }
    None
}

fn tls_code(error: &tokio_rustls::rustls::Error) -> Option<String> {
    use tokio_rustls::rustls::{CertificateError, Error};
    match error {
        Error::InvalidCertificate(CertificateError::UnknownIssuer) => Some("UNABLE_TO_VERIFY_LEAF_SIGNATURE".into()),
        Error::InvalidCertificate(CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. }) => Some("ERR_TLS_CERT_ALTNAME_INVALID".into()),
        Error::InvalidCertificate(CertificateError::Expired | CertificateError::ExpiredContext { .. }) => Some("CERT_HAS_EXPIRED".into()),
        _ => None,
    }
}

fn io_fail(error: std::io::Error) -> Fail {
    Fail::Network(network_code(&error))
}

trait Io: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send> Io for T {}

#[derive(Clone)]
struct Proxy {
    address: String,
    authorization: Result<Option<String>, ()>,
    tls: Arc<tokio_rustls::rustls::ClientConfig>,
}

fn proxy_authorization(url: &Url, given: Option<String>) -> Result<Option<String>, ()> {
    if url.username().is_empty() && url.password().is_none_or(str::is_empty) {
        return Ok(given);
    }
    use base64::Engine;
    let user = crate::mcp::policy::decode_uri_component(url.username())?;
    let password = crate::mcp::policy::decode_uri_component(url.password().unwrap_or_default())?;
    Ok(Some(format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}")))))
}

fn connect_head(authority: &str, authorization: Option<&str>) -> String {
    let mut head = format!("CONNECT {authority} HTTP/1.1\r\n");
    if let Some(auth) = authorization {
        head.push_str(&format!("Proxy-Authorization: {auth}\r\n"));
    }
    head.push_str(&format!("Host: {authority}\r\nProxy-Connection: close\r\n\r\n"));
    head
}

fn tls_config(ca: &str) -> Arc<tokio_rustls::rustls::ClientConfig> {
    use tokio_rustls::rustls;
    use tokio_rustls::rustls::pki_types::{pem::PemObject, CertificateDer};
    let mut roots = rustls::RootCertStore::empty();
    for cert in CertificateDer::pem_slice_iter(ca.as_bytes()).flatten() {
        let _ = roots.add(cert);
    }
    let provider = rustls::crypto::CryptoProvider::get_default().cloned().unwrap_or_else(|| Arc::new(rustls::crypto::ring::default_provider()));
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS12, &rustls::version::TLS13])
        .map(|builder| builder.with_root_certificates(roots).with_no_client_auth());
    let mut config = config.unwrap_or_else(|_| rustls::ClientConfig::builder().with_root_certificates(rustls::RootCertStore::empty()).with_no_client_auth());
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Arc::new(config)
}

async fn exchange(proxy: &Proxy, request: Request) -> Result<Response, Fail> {
    use http_body_util::{BodyExt, Full};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let host = request.url.host_str().unwrap_or_default().to_string();
    let port = request.url.port_or_known_default().unwrap_or(443);
    let authority = format!("{host}:{port}");
    let Ok(authorization) = &proxy.authorization else { return Err(Fail::Network(None)) };
    let mut tcp = tokio::net::TcpStream::connect(&proxy.address).await.map_err(io_fail)?;
    let head = connect_head(&authority, authorization.as_deref());
    tcp.write_all(head.as_bytes()).await.map_err(io_fail)?;
    let mut reply = Vec::new();
    let mut chunk = [0u8; 1];
    while !reply.ends_with(b"\r\n\r\n") {
        match tcp.read(&mut chunk).await {
            Ok(0) | Err(_) => return Err(Fail::Tunnel { status: 0, headers: Vec::new() }),
            Ok(_) => reply.push(chunk[0]),
        }
        if reply.len() > 16 * 1024 {
            return Err(Fail::Tunnel { status: 0, headers: Vec::new() });
        }
    }
    let text = String::from_utf8_lossy(&reply).into_owned();
    let mut lines = text.split("\r\n");
    let status = lines.next().and_then(|line| line.split(' ').nth(1)).and_then(|code| code.parse::<u16>().ok()).unwrap_or(0);
    if status != 200 {
        let headers = lines.filter_map(|line| line.split_once(':')).map(|(name, value)| (name.trim().to_lowercase(), value.trim().to_string())).collect();
        return Err(Fail::Tunnel { status, headers });
    }
    let name = tokio_rustls::rustls::pki_types::ServerName::try_from(host.clone()).map_err(|_| Fail::Network(None))?;
    let tls: Box<dyn Io> = Box::new(tokio_rustls::TlsConnector::from(proxy.tls.clone()).connect(name, tcp).await.map_err(io_fail)?);
    let (mut sender, connection) = hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(tls)).await.map_err(|error| Fail::Network(network_code(&error)))?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let target = match request.url.query() {
        Some(query) => format!("{}?{query}", request.url.path()),
        None => request.url.path().to_string(),
    };
    let host_header = match request.url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.clone(),
    };
    let mut builder = http::Request::builder().method(request.method.as_str()).uri(target).header("host", host_header);
    for (name, value) in &request.headers {
        builder = builder.header(name.as_str(), value.as_str());
    }
    let wants_body = matches!(request.method.as_str(), "POST" | "PUT" | "PATCH");
    let body = request.body.clone().or_else(|| wants_body.then(Vec::new));
    if let Some(body) = &body {
        builder = builder.header("content-length", body.len().to_string());
    }
    let outgoing = builder.body(Full::new(hyper::body::Bytes::from(body.unwrap_or_default()))).map_err(|_| Fail::Network(None))?;
    let response = sender.send_request(outgoing).await.map_err(|error| Fail::Network(network_code(&error)))?;
    let status = response.status().as_u16();
    let status_text = response
        .extensions()
        .get::<hyper::ext::ReasonPhrase>()
        .map(|reason| String::from_utf8_lossy(reason.as_bytes()).into_owned())
        .unwrap_or_else(|| response.status().canonical_reason().unwrap_or_default().to_string());
    let mut headers: Vec<(String, Vec<String>)> = Vec::new();
    for (name, value) in response.headers() {
        let value = String::from_utf8_lossy(value.as_bytes()).into_owned();
        match headers.iter_mut().find(|(seen, _)| seen == name.as_str()) {
            Some((_, values)) if name.as_str() == "set-cookie" => values.push(value),
            Some((_, values)) => {
                if let Some(first) = values.first_mut() {
                    first.push_str(", ");
                    first.push_str(&value);
                }
            }
            None => headers.push((name.as_str().to_string(), vec![value])),
        }
    }
    let mut incoming = response.into_body();
    let mut data = Vec::new();
    while let Some(frame) = incoming.frame().await {
        let frame = frame.map_err(|error| Fail::Network(network_code(&error)))?;
        if let Some(bytes) = frame.data_ref() {
            if data.len() + bytes.len() > RESPONSE_MAX {
                return Err(Fail::TooLarge);
            }
            data.extend_from_slice(bytes);
        }
    }
    Ok(Response { status, status_text, headers, body: data })
}

fn relay_secret(ca_path: &Path, port: &str) -> Option<String> {
    use crate::platform::OpenOptionsExt;
    let path = ca_path.parent().unwrap_or(Path::new("")).join("relay-caller-secret");
    let file = std::fs::OpenOptions::new().read(true).custom_flags(crate::platform::O_NOFOLLOW | crate::platform::O_NONBLOCK).open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    file.take(128).read_to_string(&mut text).ok()?;
    let mut parts = text.split(':');
    (parts.next() == Some(port)).then(|| parts.next().map(str::to_string)).flatten()
}

pub(crate) fn run(rest: &[String]) -> i32 {
    let port = rest.first().cloned().unwrap_or_default();
    let ca_path = rest.get(1).cloned().unwrap_or_default();
    let mut tail: Vec<String> = rest.get(2..).map(<[String]>::to_vec).unwrap_or_default();
    let any = tail.first().is_some_and(|word| word == "--any-host");
    let listed = (any || tail.first().is_some_and(|word| word.starts_with("--hosts="))).then(|| tail.remove(0));
    let valid_port = port == STANDALONE || port.len() <= 5 && !port.starts_with('0') && !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) && port.parse::<u32>().is_ok_and(|n| n <= 65535);
    if !(valid_port && !ca_path.is_empty() && tail.first().map(String::as_str) == Some("--")) {
        eprintln!("{SHIM_REFUSAL}");
        return 1;
    }
    let hosts = if any {
        Hosts::Any
    } else {
        Hosts::Listed(listed.map(|word| word["--hosts=".len()..].split(',').map(str::to_string).collect()).unwrap_or_default())
    };
    let gh_args = tail[1..].to_vec();
    let (proxy_address, proxy_url) = if port == STANDALONE {
        let url = crate::runtime_env::var("HTTPS_PROXY").ok().and_then(|text| Url::parse(text.trim()).ok()).filter(|url| url.scheme() == "http" && url.host_str() == Some("127.0.0.1"));
        match url {
            Some(url) => (format!("127.0.0.1:{}", url.port_or_known_default().unwrap_or(80)), Some(url)),
            None => {
                eprintln!("{NO_PROXY}");
                return 1;
            }
        }
    } else {
        // A relay's `http://127.0.0.1:<port>` carries no user or password.
        (format!("127.0.0.1:{port}"), None)
    };
    let secret = (port != STANDALONE).then(|| relay_secret(Path::new(&ca_path), &port)).flatten().map(|secret| {
        use base64::Engine;
        format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("gh:{secret}")))
    });
    let authorization = match &proxy_url {
        Some(url) => proxy_authorization(url, secret),
        None => Ok(secret),
    };
    let ca = match std::fs::File::open(&ca_path).and_then(|file| {
        let mut bytes = Vec::new();
        file.take(CA_MAX as u64).read_to_end(&mut bytes).map(|_| bytes)
    }) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(error) => {
            eprintln!("gh: could not read this session's GitHub proxy CA bundle ({}).", errno_name(&error));
            return 1;
        }
    };
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() else { return 1 };
    let proxy = Proxy { address: proxy_address, authorization, tls: tls_config(&ca) };
    let mut send = move |request: Request| -> Pin<Box<dyn Future<Output = Result<Response, Fail>> + Send>> {
        let proxy = proxy.clone();
        Box::pin(async move { tokio::time::timeout(TIMEOUT, exchange(&proxy, request)).await.unwrap_or(Err(Fail::Network(Some("ECONNABORTED".into())))) })
    };
    let mut stdin = std::io::stdin();
    let mut ctx = Context {
        cwd: std::env::current_dir().unwrap_or_default(),
        path: crate::runtime_env::var("PATH").unwrap_or_default(),
        gh_host: crate::runtime_env::var("GH_HOST").ok(),
        gh_repo: crate::runtime_env::var("GH_REPO").ok(),
        ca,
        hosts,
        api_origin: None,
        stdin: &mut stdin,
        send: &mut send,
    };
    runtime.block_on(command(&gh_args, &mut ctx, &mut Terminal))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CA: &str = "-----BEGIN CERTIFICATE-----\nMIIBWDCB/qADAgECAhQrHT0XfD4tiKC2TYWEscOKCUNMYTAKBggqhkjOPQQDAjAS\nMRAwDgYDVQQDDAd0ZXN0LWNhMB4XDTI2MTIwOTA4NDgyOVoXDTM2MTIwNjA4NDgy\nOVowEjEQMA4GA1UEAwwHdGVzdC1jYTBZMBMGByqGSM49AgEGCCqGSM49AwEHA0IA\nBDAwKBXarIVBk+KeNwACrEIFIuhCiW0o/Sf8cB6cB/9A5+6cMsiCw2Hl81JaSaoE\n3i1wZy+gpHQrp1P3tQIgg7OjMjAwMB0GA1UdDgQWBBRQRqZ/ng5hJZFOGJt98YA7\np1TPxDAPBgNVHRMBAf8EBTADAQH/MAoGCCqGSM49BAMCA0kAMEYCIQCHCJ7/GyN/\noCaaaV2MDGcNGqrsBMrhz2R/VMmxFhfEjwIhAJxEI1FUgu9ST/J9Y3FmYOtR/v4N\nVB2rRJczZi0FYY/D\n-----END CERTIFICATE-----\n";

    #[derive(Default)]
    struct Captured {
        stdout: Vec<u8>,
        stderr: String,
    }

    impl Out for Captured {
        fn stdout(&mut self, bytes: &[u8]) -> Result<(), Fail> {
            self.stdout.extend_from_slice(bytes);
            Ok(())
        }
        fn stderr(&mut self, text: &str) {
            self.stderr.push_str(text);
        }
    }

    fn args(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| word.to_string()).collect()
    }

    fn page(body: &str, next: Option<&str>) -> Response {
        let mut headers = vec![("content-type".to_string(), vec!["application/json; charset=utf-8".to_string()])];
        if let Some(next) = next {
            headers.push(("link".into(), vec![format!("<{next}>; rel=\"next\", <https://api.github.com/repositories/1/pulls?page=9>; rel=\"last\"")]));
        }
        Response { status: 200, status_text: "OK".into(), headers, body: body.as_bytes().to_vec() }
    }

    async fn run_with(words: &[&str], pages: Vec<Response>) -> (i32, Captured, Vec<Request>) {
        run_as(words, pages, Hosts::Listed(Vec::new()), None, Some("acme/web")).await
    }

    async fn run_as(words: &[&str], pages: Vec<Response>, hosts: Hosts, gh_host: Option<&str>, gh_repo: Option<&str>) -> (i32, Captured, Vec<Request>) {
        let sent: Arc<std::sync::Mutex<Vec<Request>>> = Arc::default();
        let queue = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::from(pages)));
        let log = sent.clone();
        let mut send = move |request: Request| -> Pin<Box<dyn Future<Output = Result<Response, Fail>> + Send>> {
            log.lock().unwrap().push(request);
            let next = queue.lock().unwrap().pop_front();
            Box::pin(async move { next.ok_or(Fail::Network(None)) })
        };
        let mut stdin = std::io::empty();
        let mut ctx = Context {
            cwd: std::env::temp_dir(),
            path: String::new(),
            gh_host: gh_host.map(str::to_string),
            gh_repo: gh_repo.map(str::to_string),
            ca: CA.into(),
            hosts,
            api_origin: None,
            stdin: &mut stdin,
            send: &mut send,
        };
        let mut out = Captured::default();
        let code = command(&args(words), &mut ctx, &mut out).await;
        let requests = sent.lock().unwrap().clone();
        (code, out, requests)
    }

    #[tokio::test]
    async fn paginate_follows_every_page_into_one_array() {
        let pages = vec![
            page(r#"[{"number":1},{"number":2}]"#, Some("https://api.github.com/repositories/42/pulls?per_page=100&page=2")),
            page("[]", Some("https://api.github.com/repositories/42/pulls?per_page=100&page=3")),
            page(r#"[{"number":3}]"#, None),
        ];
        let (code, out, sent) = run_with(&["api", "--paginate", "repos/{owner}/{repo}/pulls"], pages).await;
        assert_eq!(code, 0, "{}", out.stderr);
        assert_eq!(String::from_utf8(out.stdout).unwrap(), r#"[{"number":1},{"number":2},{"number":3}]"#);
        let urls: Vec<String> = sent.iter().map(|request| request.url.to_string()).collect();
        assert_eq!(
            urls,
            [
                "https://api.github.com/repos/acme/web/pulls?per_page=100",
                "https://api.github.com/repos/acme/web/pulls?per_page=100&page=2",
                "https://api.github.com/repos/acme/web/pulls?per_page=100&page=3",
            ]
        );
        let first = &sent[0];
        assert_eq!(first.method, "GET");
        assert!(first.headers.contains(&("authorization".into(), "token proxy-injected".into())));
        assert!(first.headers.contains(&("x-github-api-version".into(), "2022-11-28".into())));
    }

    #[tokio::test]
    async fn paginate_refuses_a_write_and_an_input_file() {
        let (code, out, sent) = run_with(&["api", "--paginate", "-X", "POST", "repos/a/b/issues"], Vec::new()).await;
        assert_eq!((code, out.stderr.as_str()), (1, "gh: the `--paginate` option is not supported for non-GET requests\n"));
        assert!(sent.is_empty());
        let (code, out, _) = run_with(&["api", "--paginate", "-f", "title=x", "repos/a/b/issues"], Vec::new()).await;
        assert_eq!(code, 1);
        assert_eq!(out.stderr, "gh: the `--paginate` option is not supported for non-GET requests; with fields the method is POST unless `-X GET` sends them as query parameters\n");
        let (_, out, _) = run_with(&["api", "--paginate", "--input", "body.json", "repos/a/b/issues"], Vec::new()).await;
        assert_eq!(out.stderr, "gh: the `--paginate` option is not supported with `--input`\n");
    }

    #[test]
    fn a_refused_command_prints_its_gh_api_equivalent() {
        let Parsed::Refuse(message) = parse(&args(&["pr", "list", "-R", "acme/web"]), None, &Hosts::Listed(Vec::new()), "2.1.337") else { panic!() };
        assert_eq!(
            message,
            "this gh is Claude Code's built-in GitHub client, not the GitHub CLI (Claude Code 2.1.337): `gh api <REST endpoint>` works here, already authenticated through this session's GitHub proxy, and there is no other gh command (no GitHub CLI was found on this machine when this session started).\nInstead of `gh pr list`:\n  gh api 'repos/{owner}/{repo}/pulls?state=open&per_page=100'\n  The command named a repository: write that repository in place of {owner}/{repo}."
        );
        let Parsed::Refuse(message) = parse(&args(&["issue", "new"]), None, &Hosts::Listed(vec!["ghe.acme.com".into()]), "2.1.337") else { panic!() };
        assert!(message.ends_with(&format!("Instead of `gh issue create`:\n  gh api repos/{{owner}}/{{repo}}/issues -F title=@<title-file> -F body=@<text-file>\n  {FILE_NOTE}")), "{message}");
        let Parsed::Refuse(message) = parse(&args(&["browse"]), None, &Hosts::Listed(Vec::new()), "2.1.337") else { panic!() };
        assert!(message.ends_with("(no GitHub CLI was found on this machine when this session started).\nExample: gh api repos/{owner}/{repo}/pulls/123"));
    }

    #[test]
    fn typed_fields_nest_and_flatten_as_gh_does() {
        let mut fields: Fields = Vec::new();
        for text in ["labels[]=bug", "labels[]=ui", "head=main", "inputs[env]=prod"] {
            let (keys, key, value) = field_key(text).unwrap();
            put(&mut fields, &keys, &key, value.map(Field::Text)).unwrap();
        }
        assert_eq!(to_json(&fields).to_string(), r#"{"labels":["bug","ui"],"head":"main","inputs":{"env":"prod"}}"#);
        assert_eq!(flatten(&fields), [("labels[]", "bug"), ("labels[]", "ui"), ("head", "main"), ("inputs[env]", "prod")].map(|(k, v)| (k.to_string(), v.to_string())));
        let (keys, key, value) = field_key("head=other").unwrap();
        assert_eq!(fail_text(&put(&mut fields, &keys, &key, value.map(Field::Text)).unwrap_err()), "unexpected override existing field under \"head\"");
        assert_eq!(fail_text(&field_key("title").unwrap_err()), "invalid key: \"title\"");
        assert_eq!(fail_text(&field_key("inputs[env]").unwrap_err()), "field \"inputs[env]\" requires a value separated by an '=' sign");
    }

    #[tokio::test]
    async fn an_env_host_is_refused_and_a_request_to_another_host_says_so() {
        let (code, out, sent) = run_as(&["api", "repos/acme/web"], Vec::new(), Hosts::Any, Some("ghe.acme.com"), None).await;
        assert_eq!(code, 1);
        assert_eq!(out.stderr, "gh: GH_HOST names a host other than github.com, and an environment variable is not used to pick a host in this session: pass --hostname <host> on the command instead. For github.com, pass --hostname github.com or unset GH_HOST.\n");
        assert!(sent.is_empty());
        let (code, out, sent) = run_as(&["api", "repos/{owner}/{repo}"], Vec::new(), Hosts::Any, None, Some("ghe.acme.com/acme/web")).await;
        assert_eq!(code, 1);
        assert_eq!(out.stderr, "gh: GH_REPO names a host other than github.com, and an environment variable is not used to pick a host in this session: set GH_REPO=OWNER/REPO and pass --hostname <host> on the command instead.\n");
        assert!(sent.is_empty());
        let (code, out, sent) = run_as(&["api", "repos/acme/web"], vec![page("{}", None)], Hosts::Any, Some("github.com"), None).await;
        assert_eq!((code, out.stderr.as_str()), (0, ""));
        assert_eq!(sent[0].url.as_str(), "https://api.github.com/repos/acme/web");
        let (code, out, sent) = run_as(&["api", "--hostname", "ghe.acme.com", "repos/acme/web"], vec![page("{}", None)], Hosts::Any, Some("ghe.other.com"), None).await;
        assert_eq!(code, 0);
        assert_eq!(out.stderr, "this request went to ghe.acme.com, not github.com: the host --hostname names.\n");
        assert_eq!(sent[0].url.as_str(), "https://ghe.acme.com/api/v3/repos/acme/web");
    }

    #[tokio::test]
    async fn control_characters_from_github_or_a_file_name_never_reach_the_terminal() {
        let refused = Response {
            status: 404,
            status_text: "Not Found".into(),
            headers: vec![("content-type".into(), vec!["application/json".into()])],
            body: br#"{"message":"Not \u001b]0;owned\u0007Found\u001b[2J"}"#.to_vec(),
        };
        let (code, out, _) = run_with(&["api", "repos/acme/web"], vec![refused]).await;
        assert_eq!(code, 1);
        assert!(out.stderr.starts_with("gh: "), "{}", out.stderr);
        assert!(!out.stderr.chars().any(|c| c.is_control() && c != '\n'), "{:?}", out.stderr);
        let (code, out, sent) = run_with(&["api", "-F", "body=@/nonexistent/\u{1b}[2Jtitle", "repos/acme/web/issues"], Vec::new()).await;
        assert_eq!(code, 1);
        assert!(sent.is_empty());
        assert!(out.stderr.starts_with("gh: could not read "), "{}", out.stderr);
        assert!(!out.stderr.chars().any(|c| c.is_control() && c != '\n'), "{:?}", out.stderr);
    }

    #[tokio::test]
    async fn the_tunnel_signs_in_with_the_proxy_urls_user_or_the_relays_secret() {
        use base64::Engine;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let url = Url::parse("http://gh%40ci:p%3Ass@127.0.0.1:8080").unwrap();
        let expected = format!("Basic {}", base64::engine::general_purpose::STANDARD.encode("gh@ci:p:ss"));
        assert_eq!(proxy_authorization(&url, Some("Basic relay".into())), Ok(Some(expected.clone())));
        let bare = Url::parse("http://127.0.0.1:8080").unwrap();
        assert_eq!(proxy_authorization(&bare, Some("Basic relay".into())), Ok(Some("Basic relay".into())));
        assert_eq!(proxy_authorization(&Url::parse("http://%E0%A4%A@127.0.0.1:8080").unwrap(), None), Err(()));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let heard = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") && socket.read(&mut byte).await.unwrap() == 1 {
                head.push(byte[0]);
            }
            socket.write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"agent-proxy relay\"\r\n\r\n").await.unwrap();
            String::from_utf8(head).unwrap()
        });
        let request = || Request { method: "GET".into(), url: Url::parse("https://api.github.com/user").unwrap(), body: None, headers: Vec::new() };
        let proxy = Proxy { address: address.clone(), authorization: Ok(Some(expected.clone())), tls: tls_config(CA) };
        match exchange(&proxy, request()).await {
            Err(Fail::Tunnel { status: 407, headers }) => assert!(headers.iter().any(|(name, value)| name == "proxy-authenticate" && value.contains(PROXY_REALM))),
            other => panic!("{:?}", other.err()),
        }
        assert_eq!(heard.await.unwrap(), format!("CONNECT api.github.com:443 HTTP/1.1\r\nProxy-Authorization: {expected}\r\nHost: api.github.com:443\r\nProxy-Connection: close\r\n\r\n"));
        let refused = Proxy { address, authorization: Err(()), tls: tls_config(CA) };
        assert!(matches!(exchange(&refused, request()).await, Err(Fail::Network(None))));
    }
}
