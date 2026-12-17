use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::LazyLock;

use base64::Engine;
use regex::Regex;
use serde_json::{json, Value};

pub(super) const PR_TITLE: &str = "Add Claude Code GitHub Workflow";
pub(super) const SETUP_DOCS: &str = "https://github.com/anthropics/claude-code-action/blob/main/docs/setup.md";
pub(super) const GITLAB_DOCS: &str = "https://code.claude.com/docs/en/gitlab-ci-cd";
pub(super) use crate::commands::GITHUB_APP_URL as APP_URL;
pub(super) const EXAMPLES_URL: &str = "https://github.com/anthropics/claude-code-action/blob/main/examples/";
pub(super) const CLAUDE_EXAMPLE_URL: &str = "https://github.com/anthropics/claude-code-action/blob/main/examples/claude.yml";
pub(super) const API_KEY_HINT: &str = "Create a key at https://platform.claude.com/settings/keys";

pub(super) const CLAUDE_WORKFLOW_PATH: &str = ".github/workflows/claude.yml";
pub(super) const REVIEW_WORKFLOW_PATH: &str = ".github/workflows/claude-code-review.yml";
pub(super) const DEFAULT_SECRET: &str = "ANTHROPIC_API_KEY";
pub(super) const OAUTH_SECRET: &str = "CLAUDE_CODE_OAUTH_TOKEN";

pub(super) const CLAUDE_WORKFLOW: &str = r#"name: Claude Code

on:
  issue_comment:
    types: [created]
  pull_request_review_comment:
    types: [created]
  issues:
    types: [opened, assigned]
  pull_request_review:
    types: [submitted]

jobs:
  claude:
    if: |
      (github.event_name == 'issue_comment' && contains(github.event.comment.body, '@claude')) ||
      (github.event_name == 'pull_request_review_comment' && contains(github.event.comment.body, '@claude')) ||
      (github.event_name == 'pull_request_review' && contains(github.event.review.body, '@claude')) ||
      (github.event_name == 'issues' && (contains(github.event.issue.body, '@claude') || contains(github.event.issue.title, '@claude')))
    runs-on: ubuntu-latest
    permissions:
      contents: read
      pull-requests: read
      issues: read
      id-token: write
      actions: read # Required for Claude to read CI results on PRs
    steps:
      - name: Checkout repository
        uses: actions/checkout@v4
        with:
          fetch-depth: 1

      - name: Run Claude Code
        id: claude
        uses: anthropics/claude-code-action@v1
        with:
          anthropic_api_key: ${{ secrets.ANTHROPIC_API_KEY }}

          # This is an optional setting that allows Claude to read CI results on PRs
          additional_permissions: |
            actions: read

          # Optional: Give a custom prompt to Claude. If this is not specified, Claude will perform the instructions specified in the comment that tagged it.
          # prompt: 'Update the pull request description to include a summary of changes.'

          # Optional: Add claude_args to customize behavior and configuration
          # See https://github.com/anthropics/claude-code-action/blob/main/docs/usage.md
          # or https://code.claude.com/docs/en/cli-reference for available options
          # claude_args: '--allowed-tools Bash(gh pr *)'

"#;

pub(super) const REVIEW_WORKFLOW: &str = r#"name: Claude Code Review

on:
  pull_request:
    types: [opened, synchronize, ready_for_review, reopened]
    # Optional: Only run on specific file changes
    # paths:
    #   - "src/**/*.ts"
    #   - "src/**/*.tsx"
    #   - "src/**/*.js"
    #   - "src/**/*.jsx"

jobs:
  claude-review:
    # Optional: Filter by PR author
    # if: |
    #   github.event.pull_request.user.login == 'external-contributor' ||
    #   github.event.pull_request.user.login == 'new-developer' ||
    #   github.event.pull_request.author_association == 'FIRST_TIME_CONTRIBUTOR'

    runs-on: ubuntu-latest
    permissions:
      contents: read
      pull-requests: read
      issues: read
      id-token: write

    steps:
      - name: Checkout repository
        uses: actions/checkout@v4
        with:
          fetch-depth: 1

      - name: Run Claude Code Review
        id: claude-review
        uses: anthropics/claude-code-action@v1
        with:
          anthropic_api_key: ${{ secrets.ANTHROPIC_API_KEY }}
          plugin_marketplaces: 'https://github.com/anthropics/claude-code.git'
          plugins: 'code-review@claude-code-plugins'
          prompt: '/code-review:code-review --comment ${{ github.repository }}/pull/${{ github.event.pull_request.number }}'
          claude_args: '--allowedTools "mcp__github_inline_comment__create_inline_comment"'
          # See https://github.com/anthropics/claude-code-action/blob/main/docs/usage.md
          # or https://code.claude.com/docs/en/cli-reference for available options

"#;

pub(super) fn pr_body(kind: &str) -> String {
    format!(
        "## Installing the Claude GitHub App

This PR adds a GitHub Actions workflow that enables Claude Code integration in our repository.

### What is Claude Code?

[Claude Code](https://claude.com/claude-code) is an AI coding agent that can help with:
- Bug fixes and improvements  
- Documentation updates
- Implementing new features
- Code reviews and suggestions
- Writing tests
- And more!

### How it works

Once this PR is merged, we'll be able to interact with Claude by mentioning @claude in a pull request or issue comment.
Once the workflow is triggered, Claude will analyze the comment and surrounding context, and execute on the request in a GitHub action.

### Important Notes

- **This workflow won't take effect until this PR is merged**
- **@claude mentions won't work until after the merge is complete**
- The workflow runs automatically whenever Claude is mentioned in PR or issue comments
- Claude gets access to the entire PR or issue context including files, diffs, and previous comments

### Security

- Our Anthropic {kind} is securely stored as a GitHub Actions secret
- Only users with write access to the repository can trigger the workflow
- All Claude runs are stored in the GitHub Actions run history
- Claude's default tools are limited to reading/writing files and interacting with our repo by creating comments, branches, and commits.
- We can add more allowed tools by adding them to the workflow file like:

```
allowed_tools: Bash(npm install),Bash(npm run build),Bash(npm run lint),Bash(npm run test)
```

There's more information in the [Claude Code action repo](https://github.com/anthropics/claude-code-action).

After merging this PR, let's try mentioning @claude in a comment on any PR to get started!"
    )
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Output {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

pub(crate) trait Runner: Send + Sync {
    fn run(&self, program: &str, args: &[&str]) -> Output;
    fn shell(&self, command: &str) -> Output;
    fn open(&self, url: &str) -> bool;
}

pub(crate) struct System {
    pub cwd: PathBuf,
}

fn finished(output: std::io::Result<std::process::Output>) -> Output {
    match output {
        Ok(output) => Output {
            code: output.status.code().unwrap_or(1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        },
        Err(error) => Output { code: 127, stdout: String::new(), stderr: error.to_string() },
    }
}

impl Runner for System {
    fn run(&self, program: &str, args: &[&str]) -> Output {
        finished(
            crate::platform::command(program)
                .args(args)
                .current_dir(&self.cwd)
                .stdin(std::process::Stdio::null())
                .output(),
        )
    }

    fn shell(&self, command: &str) -> Output {
        finished(
            crate::platform::shell::node_shell(command)
                .current_dir(&self.cwd)
                .stdin(std::process::Stdio::null())
                .output(),
        )
    }

    fn open(&self, url: &str) -> bool {
        crate::platform::opener::spawn_url(url)
    }
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() && bytes[index + 1].is_ascii_hexdigit() && bytes[index + 2].is_ascii_hexdigit() {
            let value = u8::from_str_radix(&text[index + 1..index + 3], 16).unwrap_or(0);
            if value != 0 {
                out.push(value);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn backslash_authority(text: &str) -> bool {
    let text: String = text.trim_start_matches(|c: char| c <= '\u{20}').chars().filter(|c| !matches!(c, '\t' | '\n' | '\r')).collect();
    let Some(at) = text.find("://") else { return false };
    let scheme = text[..at].to_lowercase();
    let mut rest = &text[at + 3..];
    if matches!(scheme.as_str(), "http" | "https" | "ws" | "wss" | "ftp") {
        let slashes = rest.len() - rest.trim_start_matches(['/', '\\']).len();
        if rest[..slashes].contains('\\') {
            return true;
        }
        rest = &rest[slashes..];
    }
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    rest[..end].contains('\\')
}

fn bracketed_host(text: &str) -> bool {
    static SCHEME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^([A-Za-z0-9][A-Za-z0-9+.-]*)://").unwrap());
    static WITH_SCHEME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:[^@/?#\\\[\]]+@)?(\[[0-9A-Fa-f:.]+\])(?::\d*)?").unwrap());
    static SCP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[^@:/\[\]]+@(\[[0-9A-Fa-f:.]+\])").unwrap());
    static DRIVE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z]:").unwrap());
    let trimmed = text.trim_start_matches(|c: char| c <= '\u{20}');
    let scheme = SCHEME.captures(trimmed);
    let rest = match &scheme {
        Some(found) => &trimmed[found.get(0).map_or(0, |m| m.end())..],
        None => trimmed,
    };
    let colon = rest.find(':');
    let slash = rest.find('/');
    let remote = match &scheme {
        Some(found) => !found[1].eq_ignore_ascii_case("file"),
        None => colon.is_some_and(|colon| slash.is_none_or(|slash| colon < slash)) && !DRIVE.is_match(rest),
    };
    if !remote {
        let decoded = if scheme.is_some() { percent_decode(rest) } else { rest.to_string() };
        return decoded.contains("@[") || decoded.starts_with('[');
    }
    let decoded = percent_decode(rest);
    let host = if scheme.is_some() {
        WITH_SCHEME.find(&decoded).filter(|found| matches!(decoded[found.end()..].chars().next(), None | Some('/')))
    } else {
        SCP.find(&decoded).filter(|found| decoded[found.end()..].starts_with(':'))
    };
    let skip = host.filter(|found| {
        let inner = &decoded[found.start()..found.end()];
        let open = inner.find('[').unwrap_or(0);
        let close = inner.find(']').map_or(inner.len(), |close| close + 1);
        reqwest::Url::parse(&format!("ssh://{}/", &inner[open..close])).is_ok_and(|url| url.host_str().is_some_and(|host| !host.is_empty()))
    });
    let tail = &decoded[skip.map_or(0, |found| found.end())..];
    tail.contains(['[', ']'])
}

fn ambiguous(text: &str) -> bool {
    text.contains("%00") || text.contains('\0') || backslash_authority(text)
}

pub(super) fn remote_host(url: &str) -> Option<String> {
    static SCP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:[^@:/]+@)?([^:/]+):").unwrap());
    let url = url.trim();
    if backslash_authority(url) || bracketed_host(url) || ambiguous(url) {
        return None;
    }
    if url.contains("://") {
        return reqwest::Url::parse(url).ok()?.host_str().filter(|host| !host.is_empty()).map(str::to_string);
    }
    SCP.captures(url).map(|found| found[1].to_string())
}

fn normal_host(host: &str) -> String {
    static PLAIN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[:/\\?#@\s]").unwrap());
    let text: String = host.chars().filter(|c| !matches!(c, '\t' | '\n' | '\r')).collect::<String>().to_lowercase();
    let mut host = text.trim_end_matches('.').to_string();
    if !host.is_empty() && !PLAIN.is_match(&host) {
        if let Ok(url) = reqwest::Url::parse(&format!("https://{host}")) {
            if url.username().is_empty() && url.password().is_none() && url.port().is_none() && url.path() == "/" && url.query().is_none() && url.fragment().is_none() {
                if let Some(parsed) = url.host_str() {
                    host = parsed.trim_end_matches('.').to_string();
                }
            }
        }
    }
    while let Some(rest) = host.strip_prefix("www.") {
        host = rest.to_string();
    }
    host
}

pub(super) fn github_host(host: &str) -> bool {
    normal_host(host) == "github.com"
}

pub(super) fn host_kind(host: &str) -> &'static str {
    static PORT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r":\d+$").unwrap());
    let host = PORT.replace(host, "");
    if github_host(&host) {
        return "github";
    }
    match normal_host(&host).as_str() {
        "ssh.github.com" => "github",
        "altssh.gitlab.com" | "gitlab.com" => "gitlab",
        "altssh.bitbucket.org" | "ssh.bitbucket.org" | "bitbucket.org" => "bitbucket",
        _ => "other",
    }
}

fn plausible_host(host: &str) -> bool {
    host.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'.' || byte == b'-')
        && !host.is_empty()
        && !host.starts_with('-')
        && host.contains('.')
        && host.rsplit('.').next().is_some_and(|last| !last.is_empty() && last.bytes().all(|byte| byte.is_ascii_alphabetic()))
}

fn plausible_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        && !name.starts_with('-')
        && name != "."
        && name != ".."
}

fn parse_remote(url: &str) -> Option<(String, String, String)> {
    static SCP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^git@([^:/@]+):([^/]+)/([^/]+?)(?:\.git)?/?$").unwrap());
    static URL: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(https?|ssh|git)://(?:[^@/?#]*@)?([^/:?#@]+(?::\d+)?)/([^/]+)/([^/]+?)(?:\.git)?/?$").unwrap());
    let url = url.trim();
    if bracketed_host(url) || ambiguous(url) {
        return None;
    }
    if let Some(found) = SCP.captures(url) {
        if !plausible_host(&found[1]) || !plausible_name(&found[2]) || !plausible_name(&found[3]) {
            return None;
        }
        return Some((found[1].to_string(), found[2].to_string(), found[3].to_string()));
    }
    let found = URL.captures(url)?;
    let with_port = &found[2];
    let host = with_port.split(':').next().unwrap_or(with_port);
    if !plausible_host(host) || !plausible_name(&found[3]) || !plausible_name(&found[4]) {
        return None;
    }
    let host = if matches!(&found[1], "https" | "http") { with_port } else { host };
    Some((host.to_string(), found[3].to_string(), found[4].to_string()))
}

pub(super) fn local_repo(remote: Option<&str>) -> Option<String> {
    let (host, owner, name) = parse_remote(remote?)?;
    github_host(&host).then(|| format!("{owner}/{name}"))
}

fn remote_url(runner: &dyn Runner) -> Option<String> {
    let origin = runner.run("git", &["remote", "get-url", "origin"]);
    if origin.code == 0 && !origin.stdout.trim().is_empty() {
        return Some(origin.stdout.trim().to_string());
    }
    let remotes = runner.run("git", &["remote"]);
    if remotes.code != 0 {
        return None;
    }
    let first = remotes.stdout.trim().split('\n').next().unwrap_or("").trim().to_string();
    if first.is_empty() {
        return None;
    }
    let url = runner.run("git", &["remote", "get-url", &first]);
    (url.code == 0 && !url.stdout.trim().is_empty()).then(|| url.stdout.trim().to_string())
}

pub(super) fn host_refusal(runner: &dyn Runner) -> Option<String> {
    let host = remote_host(&remote_url(runner)?)?;
    match host_kind(&host) {
        "gitlab" => Some(format!(
            "The Claude GitHub App only works with GitHub repositories, and this repository's git remote is on GitLab. To run Claude Code from GitLab CI/CD instead, see {GITLAB_DOCS}. To install the app for a GitHub repository, run /install-github-app from a checkout of that repository."
        )),
        "bitbucket" => Some("The Claude GitHub App only works with GitHub repositories, and this repository's git remote is on Bitbucket. To install the app for a GitHub repository, run /install-github-app from a checkout of that repository.".into()),
        _ => None,
    }
}

pub(super) fn unattended_refusal(parked: bool) -> &'static str {
    if parked {
        "Can't run /install-github-app while no terminal is attached to this background session. This session now shows \"needs input\" in agent view \u{2014} open it and run the command again."
    } else {
        "Can't run /install-github-app while no terminal is attached to this background session. Attach to it and run the command again."
    }
}

pub(super) const PARK_NEEDS: &str = "open this session to finish /install-github-app";
pub(super) const PARK_DETAIL: &str = "/install-github-app requested";

pub(super) const UNATTENDED_ERROR: &str = "Can't finish /install-github-app while no terminal is attached to this background session. Attach to it and run the command again.";
pub(super) const UNATTENDED_REASON: &str = "No terminal attached";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Warning {
    pub title: String,
    pub message: String,
    pub instructions: Vec<String>,
}

fn warning(title: &str, message: &str, instructions: &[&str]) -> Warning {
    Warning { title: title.into(), message: message.into(), instructions: instructions.iter().map(|line| line.to_string()).collect() }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum GhCheck {
    MissingScopes(Vec<&'static str>),
    Ready(Vec<Warning>),
}

pub(super) fn check_gh(runner: &dyn Runner) -> GhCheck {
    static SCOPES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)Token scopes:.*$").unwrap());
    let mut warnings = Vec::new();
    if runner.shell("gh --version").code != 0 {
        warnings.push(warning(
            "GitHub CLI not found",
            "GitHub CLI (gh) isn't installed or can't be run.",
            &[
                "Install GitHub CLI from https://cli.github.com/",
                "macOS: brew install gh",
                "Windows: winget install --id GitHub.cli",
                "Linux: See installation instructions at https://github.com/cli/cli#installation",
            ],
        ));
    }
    let status = runner.shell("gh auth status -a");
    if status.code != 0 {
        warnings.push(warning(
            "GitHub CLI not signed in",
            "GitHub CLI isn't signed in to GitHub.",
            &["Run: gh auth login", "Follow the prompts to authenticate with GitHub", "Or set up authentication using environment variables or other methods"],
        ));
    } else if let Some(line) = SCOPES.find(&status.stdout) {
        let mut missing = Vec::new();
        if !line.as_str().contains("repo") {
            missing.push("repo");
        }
        if !line.as_str().contains("workflow") {
            missing.push("workflow");
        }
        if !missing.is_empty() {
            return GhCheck::MissingScopes(missing);
        }
    }
    GhCheck::Ready(warnings)
}

pub(super) fn missing_scopes_error(missing: &[&str]) -> (String, &'static str, Vec<String>) {
    (
        format!("GitHub CLI is missing required permissions: {}.", missing.join(", ")),
        "Missing required scopes",
        vec!["To add them, run:".into(), "  gh auth refresh -h github.com -s repo,workflow".into()],
    )
}

#[derive(Debug, PartialEq, Eq)]
enum Access {
    Admin,
    NotAdmin,
    NotFound,
    Saml,
}

fn repo_access(runner: &dyn Runner, repo: &str) -> Access {
    let path = format!("repos/{repo}");
    let ran = runner.run("gh", &["api", &path, "--jq", ".permissions.admin"]);
    if ran.code == 0 {
        return if ran.stdout.trim() == "true" { Access::Admin } else { Access::NotAdmin };
    }
    if ran.stderr.contains("404") || ran.stderr.contains("Not Found") {
        return Access::NotFound;
    }
    if ran.stderr.to_lowercase().contains("saml enforcement") {
        return Access::Saml;
    }
    Access::NotAdmin
}

fn workflow_exists(runner: &dyn Runner, repo: &str) -> bool {
    let path = format!("repos/{repo}/contents/{CLAUDE_WORKFLOW_PATH}");
    runner.run("gh", &["api", &path, "--jq", ".sha"]).code == 0
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct RepoCheck {
    pub repo: String,
    pub workflow_exists: bool,
    pub warnings: Vec<Warning>,
}

pub(super) fn check_repo(runner: &dyn Runner, typed: &str) -> RepoCheck {
    static OWNER_REPO: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^([^/]+/[^/]+?)(?:\.git)?/?$").unwrap());
    static SCP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[^@]+@([^:]+):(.+)$").unwrap());
    let mut repo = typed.to_string();
    let mut warnings = Vec::new();
    let (host, path) = if repo.contains("://") {
        match reqwest::Url::parse(&repo) {
            Ok(url) => (url.host_str().map(str::to_string), Some(url.path().trim_start_matches('/').to_string())),
            Err(_) => (None, None),
        }
    } else if let Some(found) = SCP.captures(&repo) {
        (Some(found[1].to_string()), Some(found[2].to_string()))
    } else {
        match repo.find([':', '/']) {
            Some(at) if at > 0 => (Some(repo[..at].to_string()), Some(repo[at + 1..].to_string())),
            _ => (None, None),
        }
    };
    if host.is_some_and(|host| !host.is_empty() && github_host(&host)) {
        match path.as_deref().and_then(|path| OWNER_REPO.captures(path)) {
            Some(found) => repo = found[1].to_string(),
            None => warnings.push(Warning {
                title: "GitHub URL not recognized".into(),
                message: "That doesn't look like a repository URL.".into(),
                instructions: vec!["Use format: owner/repo or https://github.com/owner/repo".into(), "Example: anthropics/claude-cli".into()],
            }),
        }
    }
    if !repo.contains('/') {
        warnings.push(warning(
            "Repository format warning",
            "Repository should be in format \"owner/repo\"",
            &["Use format: owner/repo", "Example: anthropics/claude-cli"],
        ));
    }
    match repo_access(runner, &repo) {
        Access::NotFound => warnings.push(Warning {
            title: "Repository not found".into(),
            message: format!("Repository {repo} wasn't found or you don't have access."),
            instructions: vec![
                format!("Check that the repository name is correct: {repo}"),
                "Ensure you have access to this repository".into(),
                "For private repositories, make sure your GitHub token has the \"repo\" scope".into(),
                "You can add the repo scope with: gh auth refresh -h github.com -s repo,workflow".into(),
            ],
        }),
        Access::Saml => warnings.push(Warning {
            title: "Single sign-on authorization needed".into(),
            message: format!("{repo} belongs to an organization that enforces SAML single sign-on, and your GitHub CLI token isn't authorized for it yet."),
            instructions: vec![
                "Re-authorize your GitHub CLI login with the repo and workflow scopes".into(),
                "Authorize the organization when GitHub prompts for single sign-on, then run /install-github-app again".into(),
                "If you use a personal access token (GH_TOKEN): open https://github.com/settings/tokens, choose Configure SSO, and authorize the organization".into(),
            ],
        }),
        Access::NotAdmin => warnings.push(Warning {
            title: "Admin permissions needed".into(),
            message: format!("You might need admin permissions on {repo} to set up GitHub Actions."),
            instructions: vec![
                "Repository admins can install GitHub Apps and set secrets".into(),
                "Ask a repository admin to run this command if setup fails".into(),
                "Alternatively, you can use the manual setup instructions".into(),
            ],
        }),
        Access::Admin => {}
    }
    let workflow_exists = workflow_exists(runner, &repo);
    RepoCheck { repo, workflow_exists, warnings }
}

pub(super) fn default_secret_exists(runner: &dyn Runner, repo: &str) -> bool {
    static LISTED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^ANTHROPIC_API_KEY\s").unwrap());
    let ran = runner.run("gh", &["secret", "list", "--app", "actions", "--repo", repo]);
    ran.code == 0 && LISTED.is_match(&ran.stdout)
}

pub(super) fn secret_name_ok(name: &str) -> bool {
    name.is_empty() || name.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum SetupError {
    Cancelled(Vec<String>),
    Failed(String),
}

pub(super) struct Setup<'a> {
    pub repo: &'a str,
    pub secret_value: Option<&'a str>,
    pub secret_name: &'a str,
    pub skip_workflow: bool,
    pub workflows: &'a [String],
    pub oauth_token: bool,
}

pub(super) fn encode_component(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn workflow_for_secret(template: &str, secret: &str) -> String {
    const LINE: &str = "anthropic_api_key: ${{ secrets.ANTHROPIC_API_KEY }}";
    if secret == OAUTH_SECRET {
        template.replace(LINE, "claude_code_oauth_token: ${{ secrets.CLAUDE_CODE_OAUTH_TOKEN }}")
    } else if secret != DEFAULT_SECRET {
        template.replace(LINE, &format!("anthropic_api_key: ${{{{ secrets.{secret} }}}}"))
    } else {
        template.to_string()
    }
}

fn check_cancel(cancelled: &AtomicBool, done: &[String]) -> Result<(), SetupError> {
    if cancelled.load(Ordering::SeqCst) {
        return Err(SetupError::Cancelled(done.to_vec()));
    }
    Ok(())
}

fn write_workflow(
    runner: &dyn Runner,
    setup: &Setup,
    branch: &str,
    path: &str,
    template: &str,
    message: &str,
    cancelled: &AtomicBool,
    done: &[String],
) -> Result<(), SetupError> {
    let contents = format!("repos/{}/contents/{path}", setup.repo);
    let existing = runner.run("gh", &["api", &contents, "--jq", ".sha"]);
    let sha = (existing.code == 0).then(|| existing.stdout.trim().to_string());
    let content = base64::engine::general_purpose::STANDARD.encode(workflow_for_secret(template, setup.secret_name));
    let message = match &sha {
        Some(_) => format!("message=Update {message}"),
        None => format!("message={message}"),
    };
    let content = format!("content={content}");
    let branch = format!("branch={branch}");
    let mut args = vec!["api", "--method", "PUT", contents.as_str(), "-f", message.as_str(), "-f", content.as_str(), "-f", branch.as_str()];
    let sha = sha.map(|sha| format!("sha={sha}"));
    if let Some(sha) = &sha {
        args.extend(["-f", sha.as_str()]);
    }
    check_cancel(cancelled, done)?;
    let ran = runner.run("gh", &args);
    if ran.code != 0 {
        if ran.stderr.contains("422") && ran.stderr.contains("sha") {
            return Err(SetupError::Failed(format!(
                "Couldn't create workflow file {path}: A Claude workflow file already exists in this repository. Remove or update it yourself."
            )));
        }
        return Err(SetupError::Failed(format!(
            "Couldn't create workflow file {path}: {}\n\nCommon issues:\n\u{b7} Permission denied \u{2192} run: gh auth refresh -h github.com -s repo,workflow\n\u{b7} Not authorized \u{2192} you need admin access to the repository\n\u{b7} Manual setup \u{2192} https://github.com/anthropics/claude-code-action",
            ran.stderr
        )));
    }
    Ok(())
}

pub(super) fn run_setup(runner: &dyn Runner, setup: &Setup, now_ms: i64, cancelled: &AtomicBool, step: &mut dyn FnMut()) -> Result<(), SetupError> {
    let repo = setup.repo;
    let kind = if setup.oauth_token { "token" } else { "API key" };
    let mut done: Vec<String> = Vec::new();
    let path = format!("repos/{repo}");
    let ran = runner.run("gh", &["api", &path, "--jq", ".id"]);
    if ran.code != 0 {
        return Err(SetupError::Failed(format!("Couldn't access repository {repo}: {}", ran.stderr)));
    }
    let ran = runner.run("gh", &["api", &path, "--jq", ".default_branch"]);
    if ran.code != 0 {
        return Err(SetupError::Failed(format!("Couldn't get default branch: {}", ran.stderr)));
    }
    let default_branch = ran.stdout.trim().to_string();
    let reference = format!("repos/{repo}/git/ref/heads/{default_branch}");
    let ran = runner.run("gh", &["api", &reference, "--jq", ".object.sha"]);
    if ran.code != 0 {
        return Err(SetupError::Failed(format!("Couldn't get branch SHA: {}", ran.stderr)));
    }
    let base = ran.stdout.trim().to_string();
    let mut branch = None;
    if !setup.skip_workflow {
        step();
        let name = format!("add-claude-github-actions-{now_ms}");
        check_cancel(cancelled, &done)?;
        let refs = format!("repos/{repo}/git/refs");
        let reference = format!("ref=refs/heads/{name}");
        let sha = format!("sha={base}");
        let ran = runner.run("gh", &["api", "--method", "POST", &refs, "-f", &reference, "-f", &sha]);
        if ran.code != 0 {
            return Err(SetupError::Failed(format!("Couldn't create branch: {}", ran.stderr)));
        }
        done.push(format!("created branch {name}"));
        step();
        let mut files = Vec::new();
        if setup.workflows.iter().any(|workflow| workflow == "claude") {
            files.push((CLAUDE_WORKFLOW_PATH, CLAUDE_WORKFLOW, "Claude PR Assistant workflow"));
        }
        if setup.workflows.iter().any(|workflow| workflow == "claude-review") {
            files.push((REVIEW_WORKFLOW_PATH, REVIEW_WORKFLOW, "Claude Code Review workflow"));
        }
        for (path, template, message) in files {
            write_workflow(runner, setup, &name, path, template, message, cancelled, &done)?;
            done.push(format!("wrote {path} to it"));
        }
        branch = Some(name);
    }
    step();
    if let Some(value) = setup.secret_value {
        check_cancel(cancelled, &done)?;
        let ran = runner.run("gh", &["secret", "set", setup.secret_name, "--body", value, "--repo", repo]);
        if ran.code != 0 {
            let stderr = if ran.stderr.is_empty() { "Unknown error" } else { ran.stderr.as_str() };
            return Err(SetupError::Failed(format!(
                "Couldn't set {kind} secret: {stderr}\n\nCommon issues:\n\u{b7} Permission denied \u{2192} run: gh auth refresh -h github.com -s repo\n\u{b7} Not authorized \u{2192} you need admin access to the repository\n\u{b7} Manual setup \u{2192} https://github.com/anthropics/claude-code-action"
            )));
        }
        done.push(format!("saved the {} secret", setup.secret_name));
    }
    if let (false, Some(branch)) = (setup.skip_workflow, branch) {
        step();
        let url = compare_url(repo, &default_branch, &branch, kind);
        check_cancel(cancelled, &done)?;
        runner.open(&url);
    }
    bump_setup_count();
    Ok(())
}

pub(super) fn compare_url(repo: &str, base: &str, branch: &str, kind: &str) -> String {
    format!(
        "https://github.com/{repo}/compare/{base}...{branch}?quick_pull=1&title={}&body={}",
        encode_component(PR_TITLE),
        encode_component(&pr_body(kind))
    )
}

fn bump_setup_count() {
    let _ = crate::config::transact_global(|root| {
        if let Some(object) = root.as_object_mut() {
            let count = object.get("githubActionSetupCount").and_then(Value::as_u64).unwrap_or(0);
            object.insert("githubActionSetupCount".into(), json!(count + 1));
        }
        Ok(())
    });
}

pub(super) fn setup_failure(message: &str) -> (String, &'static str, Vec<String>) {
    if message.contains("workflow file already exists") {
        return (
            format!("{CLAUDE_WORKFLOW_PATH} already exists in this repository."),
            "Workflow file conflict",
            vec![
                "You can either:".into(),
                "  1. Delete the existing file and run this command again".into(),
                "  2. Update the existing file manually using the template from:".into(),
                format!("     {SETUP_DOCS}"),
            ],
        );
    }
    (message.to_string(), "GitHub Actions setup didn't finish", Vec::new())
}

pub(super) fn cancelled_text(repo: &str, done: &[String]) -> String {
    if done.is_empty() {
        "Installation cancelled".into()
    } else {
        format!("Installation cancelled. Already done in {repo}: {}.", done.join(", "))
    }
}

pub(super) fn subscription_token_available() -> bool {
    let set = |name: &str| crate::runtime_env::var(name).is_ok_and(|value| !value.trim().is_empty());
    if crate::tips::provider() != "firstParty" {
        return false;
    }
    if set("ANTHROPIC_UNIX_SOCKET") {
        return set("CLAUDE_CODE_OAUTH_TOKEN");
    }
    let helper = crate::config::merged_setting("apiKeyHelper").is_some_and(|value| value.as_str().is_some_and(|text| !text.is_empty()));
    !(set("ANTHROPIC_API_KEY") || set("ANTHROPIC_AUTH_TOKEN") || set("CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR") || helper)
        && crate::oauth::profile_token(false).is_none()
}

pub(super) fn login_policy_refusal() -> Option<String> {
    let (source, method) = crate::config::settings_sources()
        .into_iter()
        .rev()
        .find_map(|(source, value)| value.get("forceLoginMethod").and_then(Value::as_str).map(|method| (source, method.to_string())))?;
    if method == "gateway" {
        return Some("Managed settings on this machine configure a Cloud gateway sign-in; run /login from an interactive terminal to authenticate.".into());
    }
    if method == "claudeai" {
        return None;
    }
    let place = if source == "policySettings" { "managed settings" } else { "settings" };
    Some(format!("forceLoginMethod is 'console' in {place}; log in with an Anthropic Console account instead."))
}

pub(super) fn browser_unlikely() -> bool {
    use std::io::IsTerminal;
    if !std::io::stdout().is_terminal() {
        return true;
    }
    if crate::runtime_env::var("BROWSER").is_ok_and(|browser| !browser.is_empty() && browser != "true") {
        return false;
    }
    if crate::runtime_env::var_os("SSH_CONNECTION").is_some_and(|value| !value.is_empty()) {
        return true;
    }
    cfg!(target_os = "linux") && crate::runtime_env::var_os("DISPLAY").is_none() && crate::runtime_env::var_os("WAYLAND_DISPLAY").is_none()
}

pub(super) fn current_repo(cwd: &Path) -> Option<String> {
    local_repo(crate::config::git_remote_url(cwd).as_deref())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    pub(crate) struct Fake {
        pub answers: Vec<(String, Output)>,
        pub calls: Mutex<Vec<String>>,
    }

    impl Fake {
        pub(crate) fn answer(mut self, line: &str, code: i32, stdout: &str, stderr: &str) -> Fake {
            self.answers.push((line.into(), Output { code, stdout: stdout.into(), stderr: stderr.into() }));
            self
        }

        fn reply(&self, line: String) -> Output {
            let answer = self.answers.iter().find(|(prefix, _)| line.starts_with(prefix.as_str())).map(|(_, output)| output.clone());
            self.calls.lock().unwrap().push(line);
            answer.unwrap_or(Output { code: 0, stdout: String::new(), stderr: String::new() })
        }

        pub(crate) fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl Runner for Fake {
        fn run(&self, program: &str, args: &[&str]) -> Output {
            self.reply(format!("{program} {}", args.join(" ")))
        }
        fn shell(&self, command: &str) -> Output {
            self.reply(format!("sh {command}"))
        }
        fn open(&self, url: &str) -> bool {
            self.reply(format!("open {url}"));
            true
        }
    }

    #[test]
    fn gitlab_and_bitbucket_remotes_refuse_with_the_reference_text() {
        let gitlab = Fake::default().answer("git remote get-url origin", 0, "git@gitlab.com:team/app.git\n", "");
        assert_eq!(
            host_refusal(&gitlab).unwrap(),
            "The Claude GitHub App only works with GitHub repositories, and this repository's git remote is on GitLab. To run Claude Code from GitLab CI/CD instead, see https://code.claude.com/docs/en/gitlab-ci-cd. To install the app for a GitHub repository, run /install-github-app from a checkout of that repository."
        );
        let bitbucket = Fake::default()
            .answer("git remote get-url origin", 2, "", "error: No such remote 'origin'")
            .answer("git remote get-url upstream", 0, "https://www.bitbucket.org/team/app.git", "")
            .answer("git remote", 0, "upstream\nother\n", "");
        assert!(host_refusal(&bitbucket).unwrap().contains("git remote is on Bitbucket. To install the app"));
        let github = Fake::default().answer("git remote get-url origin", 0, "https://github.com/a/b.git", "");
        assert_eq!(host_refusal(&github), None);
        assert_eq!(host_kind("altssh.gitlab.com:443"), "gitlab");
        assert_eq!(remote_host("https://gitlab.com\\@evil.com/x"), None);
    }

    #[test]
    fn local_repo_reads_github_remotes_only() {
        assert_eq!(local_repo(Some("git@github.com:anthropics/claude-code.git")).as_deref(), Some("anthropics/claude-code"));
        assert_eq!(local_repo(Some("https://www.github.com/a/b/")).as_deref(), Some("a/b"));
        assert_eq!(local_repo(Some("https://gitlab.com/a/b")), None);
        assert_eq!(local_repo(Some("git@github.com:-a/b.git")), None);
    }

    #[test]
    fn missing_token_scopes_stop_the_wizard() {
        let runner = Fake::default().answer("sh gh auth status -a", 0, "  - Token scopes: 'gist', 'read:org', 'repo'\n", "");
        assert_eq!(check_gh(&runner), GhCheck::MissingScopes(vec!["workflow"]));
        let (error, reason, steps) = missing_scopes_error(&["workflow"]);
        assert_eq!(error, "GitHub CLI is missing required permissions: workflow.");
        assert_eq!(reason, "Missing required scopes");
        assert_eq!(steps, ["To add them, run:", "  gh auth refresh -h github.com -s repo,workflow"]);
        let absent = Fake::default().answer("sh gh --version", 127, "", "").answer("sh gh auth status", 1, "", "");
        let GhCheck::Ready(warnings) = check_gh(&absent) else { panic!() };
        assert_eq!(warnings.iter().map(|w| w.title.as_str()).collect::<Vec<_>>(), ["GitHub CLI not found", "GitHub CLI not signed in"]);
    }

    #[test]
    fn a_github_url_becomes_owner_repo_and_access_is_checked() {
        let runner = Fake::default()
            .answer("gh api repos/acme/site --jq .permissions.admin", 1, "", "gh: Resource protected by organization SAML enforcement.")
            .answer("gh api repos/acme/site/contents/.github/workflows/claude.yml", 0, "abc\n", "");
        let checked = check_repo(&runner, "https://github.com/acme/site.git");
        assert_eq!(checked.repo, "acme/site");
        assert!(checked.workflow_exists);
        assert_eq!(checked.warnings.len(), 1);
        assert_eq!(checked.warnings[0].title, "Single sign-on authorization needed");
        let plain = Fake::default().answer("gh api repos/x --jq", 1, "", "HTTP 404: Not Found");
        let checked = check_repo(&plain, "x");
        assert_eq!(
            checked.warnings.iter().map(|w| w.title.as_str()).collect::<Vec<_>>(),
            ["Repository format warning", "Repository not found"]
        );
        let bad = check_repo(&Fake::default().answer("gh api", 0, "true", ""), "github.com/only");
        assert_eq!(bad.warnings[0].title, "GitHub URL not recognized");
    }

    #[test]
    fn setup_runs_the_reference_gh_calls_in_order() {
        let runner = Fake::default()
            .answer("gh api repos/o/r --jq .default_branch", 0, "main\n", "")
            .answer("gh api repos/o/r/git/ref/heads/main", 0, "deadbeef\n", "")
            .answer("gh api repos/o/r/contents/.github/workflows/claude.yml --jq .sha", 1, "", "Not Found")
            .answer("gh api repos/o/r/contents/.github/workflows/claude-code-review.yml --jq .sha", 1, "", "Not Found");
        let workflows = vec!["claude".to_string(), "claude-review".to_string()];
        let setup = Setup { repo: "o/r", secret_value: Some("tok"), secret_name: OAUTH_SECRET, skip_workflow: false, workflows: &workflows, oauth_token: true };
        let mut steps = 0;
        let cancelled = AtomicBool::new(false);
        assert_eq!(run_setup(&runner, &setup, 42, &cancelled, &mut || steps += 1), Ok(()));
        assert_eq!(steps, 4);
        let calls = runner.calls();
        let claude = base64::engine::general_purpose::STANDARD
            .encode(CLAUDE_WORKFLOW.replace("anthropic_api_key: ${{ secrets.ANTHROPIC_API_KEY }}", "claude_code_oauth_token: ${{ secrets.CLAUDE_CODE_OAUTH_TOKEN }}"));
        assert_eq!(calls[3], "gh api --method POST repos/o/r/git/refs -f ref=refs/heads/add-claude-github-actions-42 -f sha=deadbeef");
        assert_eq!(
            calls[5],
            format!("gh api --method PUT repos/o/r/contents/.github/workflows/claude.yml -f message=Claude PR Assistant workflow -f content={claude} -f branch=add-claude-github-actions-42")
        );
        assert_eq!(calls[8], "gh secret set CLAUDE_CODE_OAUTH_TOKEN --body tok --repo o/r");
        assert!(calls[9].starts_with(
            "open https://github.com/o/r/compare/main...add-claude-github-actions-42?quick_pull=1&title=Add%20Claude%20Code%20GitHub%20Workflow&body=%23%23%20Installing"
        ));
        assert!(calls[9].contains("Our%20Anthropic%20token%20is%20securely"));
    }

    #[test]
    fn setup_failures_and_cancellation_match_the_reference() {
        let conflict = Fake::default()
            .answer("gh api repos/o/r --jq .default_branch", 0, "main", "")
            .answer("gh api repos/o/r/contents/.github/workflows/claude.yml --jq", 0, "abc", "")
            .answer("gh api --method PUT", 1, "", "HTTP 422: \"sha\" wasn't supplied");
        let workflows = vec!["claude".to_string()];
        let setup = Setup { repo: "o/r", secret_value: None, secret_name: "MY_KEY", skip_workflow: false, workflows: &workflows, oauth_token: false };
        let cancelled = AtomicBool::new(false);
        let Err(SetupError::Failed(message)) = run_setup(&conflict, &setup, 1, &cancelled, &mut || {}) else { panic!() };
        let (error, reason, steps) = setup_failure(&message);
        assert_eq!(error, ".github/workflows/claude.yml already exists in this repository.");
        assert_eq!(reason, "Workflow file conflict");
        assert_eq!(steps.last().unwrap(), "     https://github.com/anthropics/claude-code-action/blob/main/docs/setup.md");
        assert!(conflict.calls().iter().any(|call| call.contains("-f message=Update Claude PR Assistant workflow") && call.ends_with("-f sha=abc")));
        let cancelled = AtomicBool::new(false);
        let mut count = 0;
        let flag = &cancelled;
        let result = run_setup(&Fake::default(), &setup, 7, flag, &mut || {
            count += 1;
            if count == 2 {
                flag.store(true, Ordering::SeqCst);
            }
        });
        assert_eq!(result, Err(SetupError::Cancelled(vec!["created branch add-claude-github-actions-7".into()])));
        assert_eq!(
            cancelled_text("o/r", &["created branch b".into(), "wrote .github/workflows/claude.yml to it".into()]),
            "Installation cancelled. Already done in o/r: created branch b, wrote .github/workflows/claude.yml to it."
        );
        let secret = Fake::default().answer("gh secret set", 1, "", "");
        let setup = Setup { repo: "o/r", secret_value: Some("k"), secret_name: DEFAULT_SECRET, skip_workflow: true, workflows: &workflows, oauth_token: false };
        let Err(SetupError::Failed(message)) = run_setup(&secret, &setup, 1, &AtomicBool::new(false), &mut || {}) else { panic!() };
        assert!(message.starts_with("Couldn't set API key secret: Unknown error\n\nCommon issues:\n\u{b7} Permission denied \u{2192} run: gh auth refresh -h github.com -s repo\n"));
    }

    #[test]
    fn github_names_are_checked_like_the_reference() {
        assert!(secret_name_ok("MY_KEY_2") && !secret_name_ok("MY-KEY"));
        assert_eq!(encode_component("a b/(c)'~"), "a%20b%2F(c)'~");
    }
}
