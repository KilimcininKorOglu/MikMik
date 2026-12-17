use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use serde_json::Value;

use crate::config;
use crate::platform::{platform, Platform};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SegStyle {
    Plain,
    Suggestion,
    Bold,
    Link(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShownTip {
    pub id: String,
    pub label: String,
    pub segments: Vec<(String, SegStyle)>,
    pub advertised: Option<&'static str>,
}

impl ShownTip {
    pub fn plain_text(&self) -> String {
        self.segments.iter().map(|(text, _)| text.as_str()).collect()
    }
}

#[derive(Debug, Default, Clone)]
pub struct Signals {
    pub tools_used: HashSet<String>,
    pub bash_tools: HashSet<String>,
    pub bash_hosts: HashSet<String>,
    pub files_read: Vec<String>,
    pub explanation_requests: usize,
}

impl Signals {
    pub fn observe_prompt(&mut self, prompt: &str) {
        if asks_for_explanation(strip_ide_tags(prompt).trim()) {
            self.explanation_requests += 1;
        }
    }
}

/// `n.replace(/<(ide_opened_file|ide_selection)(?:\s[^>]*)?>[\s\S]*?<\/\1>\n?/g,"")`
/// (2.1.337 @329020066). An opening tag can only close with its own name, so
/// the back-reference is spelled out per name: the same matches, in a linear
/// engine with no backtrack limit to run out of on a long prompt.
fn strip_ide_tags(prompt: &str) -> std::borrow::Cow<'_, str> {
    static IDE_TAGS: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"<ide_opened_file(?:\s[^>]*)?>[\s\S]*?</ide_opened_file>\n?|<ide_selection(?:\s[^>]*)?>[\s\S]*?</ide_selection>\n?",
        )
        .expect("ide tag pattern")
    });
    IDE_TAGS.replace_all(prompt, "")
}

fn asks_for_explanation(prompt: &str) -> bool {
    static ASK: LazyLock<fancy_regex::Regex> = LazyLock::new(|| {
        fancy_regex::Regex::new(concat!(
            r"^(?:(?:ok|okay|please|pls|can you|could you|would you),? )*(?:explain|walk me through|help me understand|teach me)\b",
            r"|^(?:why (?:does|do|is|are|was|were|would|should) (?!you\b|u\b)(?![^.?!]*\b(?:still|again)\b)",
            r"|how (?:come|does|do (?:these|those)) ",
            r"|what (?:does|do) (?!you\b|u\b|we\b|i\b)",
            r"|what(?:'s| is) (?:this|that)\b",
            r"|i (?:don'?t|do not) (?:understand\b|get (?:this|it|why|how|what)\b))",
        ))
        .unwrap()
    });
    let first = match prompt.find(['.', '?', '!']) {
        Some(end) => &prompt[..=end],
        None => prompt,
    };
    let sentence = first.to_lowercase().replace('\u{2019}', "'").split_whitespace().collect::<Vec<_>>().join(" ");
    ASK.is_match(&sentence).unwrap_or(false)
}

fn command_word(command: &str) -> Option<&str> {
    static ASSIGNMENT: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^[A-Za-z_]\w*=").unwrap());
    command.split_whitespace().find(|word| !ASSIGNMENT.is_match(word) && *word != "sudo")
}

fn url_hosts(command: &str) -> Vec<String> {
    static URL: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r#"(?i)https?://([^\s/?#'"`<>\\)\];&|(,]+)"#).unwrap());
    URL.captures_iter(command)
        .filter_map(|found| {
            let host = found[1].to_lowercase();
            let host = host.rsplit_once('@').map_or(host.as_str(), |(_, host)| host);
            let host = host.split_once(':').map_or(host, |(host, _)| host);
            (!host.is_empty()).then(|| host.to_string())
        })
        .collect()
}

impl Signals {
    pub fn observe(&mut self, name: &str, input: &Value) {
        self.tools_used.insert(name.to_string());
        match name {
            "Bash" | "PowerShell" => {
                if let Some(command) = input.get("command").and_then(Value::as_str) {
                    if let Some(first) = command_word(command) {
                        self.bash_tools.insert(first.to_string());
                    }
                    self.bash_hosts.extend(url_hosts(command));
                }
            }
            "Read" | "Edit" | "Write" => {
                if let Some(path) = input.get("file_path").and_then(Value::as_str) {
                    if !self.files_read.iter().any(|seen| seen == path) {
                        self.files_read.push(path.to_string());
                    }
                }
            }
            _ => {}
        }
    }
}

pub struct PickInput<'a> {
    pub cwd: &'a Path,
    pub fullscreen: bool,
    pub signals: &'a Signals,
}

const NEVER: i64 = i64::MAX;

struct Def {
    id: &'static str,
    priority: i64,
    cooldown: i64,
    max_lifetime: Option<u64>,
    agnostic: bool,
    advertised: Option<&'static str>,
}

const fn d(
    id: &'static str,
    priority: i64,
    cooldown: i64,
    max_lifetime: Option<u64>,
    agnostic: bool,
    advertised: Option<&'static str>,
) -> Def {
    Def { id, priority, cooldown, max_lifetime, agnostic, advertised }
}

const REGISTRY: &[Def] = &[
    d("fotw-campaign", 4, 1, None, false, None),
    d("fotw-campaign-upsell", 4, 1, None, false, None),
    d("powerup-onboarding", 3, 1, None, true, None),
    d("new-user-warmup", 2, 3, None, true, None),
    d("plan-mode-for-complex-tasks", 2, 5, None, true, None),
    d("default-permission-mode-config", 0, 10, None, true, Some("config")),
    d("git-worktrees", 0, 10, None, true, None),
    d("color-when-multi-clauding", 0, 10, None, true, None),
    d("agents-view-multiclauding", 3, 1, Some(5), true, None),
    d("terminal-setup", 0, 10, None, true, None),
    d("vscode-gpu-accel-garbled-glyphs", 0, 8, Some(5), true, None),
    d("vscode-notebook-rerun-edited-cell", 0, 8, Some(5), true, None),
    d("shift-enter", 0, 10, None, true, None),
    d("shift-enter-setup", 0, 10, None, true, None),
    d("memory-command", 0, 15, None, true, Some("memory")),
    d("theme-command", 0, 20, None, true, None),
    d("colorterm-truecolor", 0, 30, None, true, None),
    d("powershell-tool-env", 0, 10, None, true, None),
    d("status-line", 0, 25, None, true, Some("statusline")),
    d("prompt-queue", 0, 5, None, true, None),
    d("enter-to-steer-in-relatime", 0, 20, None, true, None),
    d("vscode-command-install", 0, 0, None, true, None),
    d("ide-upsell-external-terminal", 0, 4, None, true, Some("ide")),
    d("install-github-app", 0, 10, None, false, Some("install-github-app")),
    d("install-slack-app", 0, 10, None, false, Some("install-slack-app")),
    d("install-slack-app-mcp", 0, 10, None, false, Some("install-slack-app")),
    d("permissions", 0, 10, None, true, Some("permissions")),
    d("drag-and-drop-images", 0, 10, None, true, None),
    d("paste-images-mac", 0, 10, None, true, None),
    d("double-esc", 0, 10, None, true, None),
    d("double-esc-code-restore", 0, 10, None, true, None),
    d("continue", 0, 10, None, true, None),
    d("rename-conversation", 0, 15, None, true, None),
    d("custom-commands", 0, 15, None, true, None),
    d("shift-tab", 0, 10, None, true, None),
    d("image-paste", 0, 20, None, true, None),
    d("effort-step-keys", 0, 10, None, true, None),
    d("agent-flag", 0, 15, None, true, None),
    d("desktop-app", 0, 15, None, false, Some("desktop")),
    d("desktop-third-party", 0, 15, None, true, None),
    d("desktop-api-account", 0, 15, None, false, None),
    d("desktop-shortcut", 0, 15, None, false, Some("desktop")),
    d("desktop-contextual", 1, 15, None, false, Some("desktop")),
    d("desktop-ios-simulator", 1, 15, Some(5), false, Some("desktop")),
    d("claude-design-contextual", 1, 15, None, false, None),
    d("claude-design-command", 1, 15, None, false, Some("design")),
    d("artifact-publish-plan", 3, 5, Some(5), false, None),
    d("artifact-duplicate", 3, 5, Some(5), false, None),
    d("web-app", 0, 15, None, false, None),
    d("web-setup-github", 1, 10, Some(4), false, Some("web-setup")),
    d("remote-control", 0, 15, None, false, None),
    d("remote-control-next-surface", 0, 15, Some(3), false, None),
    d("push-notif", 0, 15, None, false, None),
    d("voice-mode", 0, 10, None, false, Some("voice")),
    d("no-flicker", 0, 10, None, true, Some("tui")),
    d("focus-view", 0, 15, None, true, Some("focus")),
    d("explanatory-output-style", 1, 15, Some(3), true, Some("config")),
    d("c4e-desktop", 0, 15, None, false, None),
    d("c4e-remote-sessions", 0, 15, None, false, None),
    d("c4e-ultrareview", 0, 15, None, false, Some("ultrareview")),
    d("ultrareview-awareness", 1, 8, None, false, None),
    d("opusplan-mode-reminder", 0, 2, None, true, None),
    d("frontend-design-plugin", 1, 3, Some(3), true, Some("plugin")),
    d("you-should-know-plugin", 0, 10, Some(3), true, Some("plugin")),
    d("subagent-fanout-nudge", 0, 3, None, true, None),
    d("workflow-size-prompting", 1, 5, None, true, Some("config")),
    d("workflow-size-prompting-ambient", 0, 12, None, true, Some("config")),
    d("loop-command-nudge", 0, 3, None, true, None),
    d("code-review-low-fast", 0, 8, None, true, None),
    d("plugin-disuse-review", 0, 30, None, true, Some("plugin")),
    d("goal-command-nudge", 0, 3, None, false, None),
    d("guest-passes", 0, 3, None, false, None),
    d("feedback-command", 0, 15, None, false, None),
    d("team-onboarding-share", 0, 5, None, false, Some("team-onboarding")),
];

const FOCUS_TIP: &str = "Just want the answer? Run /focus now to hide the steps along the way";
const FOCUS_ON: &str = "Focus view is on and the steps are hidden. Run /focus to show them";
const OFFICIAL_MARKETPLACE: &str = "claude-plugins-official";

fn env(name: &str) -> Option<String> {
    crate::runtime_env::var(name).ok()
}

fn env_present(name: &str) -> bool {
    crate::runtime_env::var_os(name).is_some()
}

fn env_truthy(name: &str) -> bool {
    env(name).is_some_and(|value| {
        matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")
    })
}

fn env_falsy(name: &str) -> bool {
    env(name).is_some_and(|value| {
        matches!(value.trim().to_ascii_lowercase().as_str(), "0" | "false" | "no" | "off")
    })
}

fn is_ssh() -> bool {
    env_present("SSH_CONNECTION") || env_present("SSH_CLIENT") || env_present("SSH_TTY")
}

pub(crate) fn terminal() -> Option<String> {
    use std::io::IsTerminal;
    terminal_in(crate::config::launch_env, std::io::stdout().is_terminal())
}

pub(crate) fn terminal_in(lookup: impl Fn(&str) -> Option<String>, stdout_tty: bool) -> Option<String> {
    let set = |name: &str| lookup(name).filter(|value| !value.is_empty());
    if set("CURSOR_TRACE_ID").is_some() {
        return Some("cursor".into());
    }
    let askpass = lookup("VSCODE_GIT_ASKPASS_MAIN").unwrap_or_default().to_lowercase();
    if askpass.contains("cursor") {
        return Some("cursor".into());
    }
    if askpass.contains("windsurf")
        || askpass.contains("devin.app")
        || askpass.contains("devin desktop")
        || askpass.contains("devin-desktop")
        || devin_app_data(&askpass)
    {
        return Some("windsurf".into());
    }
    if askpass.contains("antigravity") {
        return Some("antigravity".into());
    }
    if let Some(bundle) = set("__CFBundleIdentifier").map(|value| value.to_lowercase()) {
        if bundle.contains("vscodium") {
            return Some("codium".into());
        }
        if bundle.contains("windsurf") || bundle.contains("devin") {
            return Some("windsurf".into());
        }
        if bundle.contains("com.google.android.studio") {
            return Some("androidstudio".into());
        }
        for name in [
            "pycharm", "intellij", "webstorm", "phpstorm", "rubymine", "clion", "goland",
            "rider", "datagrip", "appcode", "dataspell", "aqua", "gateway", "fleet",
            "jetbrains", "androidstudio",
        ] {
            if bundle.contains(name) {
                return Some(name.into());
            }
        }
    }
    if set("VisualStudioVersion").is_some() {
        return Some("visualstudio".into());
    }
    if lookup("TERMINAL_EMULATOR").as_deref() == Some("JetBrains-JediTerm") {
        return Some("pycharm".into());
    }
    let term = lookup("TERM");
    if term.as_deref() == Some("xterm-ghostty") {
        return Some("ghostty".into());
    }
    if term.as_deref().is_some_and(|term| term.contains("kitty")) {
        return Some("kitty".into());
    }
    if let Some(program) = set("TERM_PROGRAM") {
        let lower = program.to_lowercase();
        if lower == "devin" || lower == "devin desktop" || lower == "devin-desktop" {
            return Some("windsurf".into());
        }
        return Some(program);
    }
    for (name, value) in [
        ("TMUX", "tmux"),
        ("STY", "screen"),
        ("KONSOLE_VERSION", "konsole"),
        ("GNOME_TERMINAL_SERVICE", "gnome-terminal"),
        ("XTERM_VERSION", "xterm"),
        ("VTE_VERSION", "vte-based"),
        ("TERMINATOR_UUID", "terminator"),
        ("KITTY_WINDOW_ID", "kitty"),
        ("ALACRITTY_LOG", "alacritty"),
        ("TILIX_ID", "tilix"),
        ("WT_SESSION", "windows-terminal"),
    ] {
        if set(name).is_some() {
            return Some(value.into());
        }
    }
    if set("SESSIONNAME").is_some() && term.as_deref() == Some("cygwin") {
        return Some("cygwin".into());
    }
    if let Some(msystem) = set("MSYSTEM") {
        return Some(msystem.to_lowercase());
    }
    if ["ConEmuANSI", "ConEmuPID", "ConEmuTask"].iter().any(|name| set(name).is_some()) {
        return Some("conemu".into());
    }
    if let Some(distro) = set("WSL_DISTRO_NAME") {
        return Some(format!("wsl-{distro}"));
    }
    if ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"].iter().any(|name| set(name).is_some()) {
        return Some("ssh-session".into());
    }
    if let Some(term) = term.filter(|value| !value.is_empty()) {
        if term.contains("alacritty") {
            return Some("alacritty".into());
        }
        if term.contains("rxvt") {
            return Some("rxvt".into());
        }
        if term.contains("termite") {
            return Some("termite".into());
        }
        return Some(term);
    }
    if !stdout_tty {
        return Some("non-interactive".into());
    }
    None
}

fn devin_app_data(lower: &str) -> bool {
    let sep = |text: &str| text.starts_with('/') || text.starts_with('\\');
    lower.match_indices("appdata").any(|(index, _)| {
        let rest = &lower[index + "appdata".len()..];
        if !sep(rest) || !rest[1..].starts_with("local") {
            return false;
        }
        let mut rest = &rest[1 + "local".len()..];
        if !sep(rest) {
            return false;
        }
        rest = &rest[1..];
        if let Some(after) = rest.strip_prefix("programs") {
            if sep(after) && after[1..].starts_with("devin") && sep(&after[1 + "devin".len()..]) {
                return true;
            }
        }
        rest.starts_with("devin") && sep(&rest["devin".len()..])
    })
}

fn color_level() -> u8 {
    let force = env("FORCE_COLOR").map(|value| match value.as_str() {
        "true" | "" => 1,
        "false" => 0,
        other => other.parse::<u8>().map(|level| level.min(3)).unwrap_or(0),
    });
    let mut level = (|| {
        if force == Some(0) {
            return 0;
        }
        let base = force.unwrap_or(0);
        let term = env("TERM").unwrap_or_default();
        if term == "dumb" {
            return base;
        }
        if env_present("CI") {
            if ["GITHUB_ACTIONS", "GITEA_ACTIONS", "CIRCLECI"].iter().any(|name| env_present(name)) {
                return 3;
            }
            return base;
        }
        if env("COLORTERM").as_deref() == Some("truecolor") {
            return 3;
        }
        if matches!(term.as_str(), "xterm-kitty" | "xterm-ghostty" | "wezterm") {
            return 3;
        }
        if let Some(program) = env("TERM_PROGRAM") {
            let major = env("TERM_PROGRAM_VERSION")
                .unwrap_or_default()
                .split('.')
                .next()
                .and_then(|part| part.parse::<u32>().ok());
            match program.as_str() {
                "iTerm.app" => return if major.is_some_and(|v| v >= 3) { 3 } else { 2 },
                "Apple_Terminal" => return 2,
                _ => {}
            }
        }
        let lower = term.to_lowercase();
        if lower.ends_with("-256") || lower.ends_with("-256color") {
            return 2;
        }
        if ["screen", "xterm", "vt100", "vt220", "rxvt"].iter().any(|p| lower.starts_with(p))
            || ["color", "ansi", "cygwin", "linux"].iter().any(|p| lower.contains(p))
        {
            return 1;
        }
        if env_present("COLORTERM") {
            return 1;
        }
        base
    })();
    if env_present("NO_COLOR") && !env_present("FORCE_COLOR") && level > 0 {
        level = 0;
    }
    if env("TERM_PROGRAM").as_deref() == Some("vscode") && level == 2 {
        level = 3;
    }
    if !env_present("NO_COLOR")
        && !env_present("FORCE_COLOR")
        && env("TERM").is_some_and(|term| {
            matches!(
                term.as_str(),
                "alacritty" | "contour" | "foot" | "ghostty" | "rio" | "wezterm" | "xterm-ghostty"
                    | "xterm-kitty"
            )
        })
        && level < 3
    {
        level = 3;
    }
    if !env_present("CLAUDE_CODE_TMUX_TRUECOLOR") && env_present("TMUX") && level > 2 {
        level = 2;
    }
    level
}

pub(crate) fn provider() -> &'static str {
    if crate::gateway_signin::provider_is_gateway() {
        return "gateway";
    }
    if env_truthy("CLAUDE_CODE_USE_GATEWAY") && gateway_token().is_some() {
        return "gateway";
    }
    if let Some(route) = crate::gateway_signin::idp::active() {
        return route.provider();
    }
    for (name, value) in [
        ("CLAUDE_CODE_USE_BEDROCK", "bedrock"),
        ("CLAUDE_CODE_USE_FOUNDRY", "foundry"),
        ("CLAUDE_CODE_USE_ANTHROPIC_AWS", "anthropicAws"),
        ("CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD", "anthropicGoogleCloud"),
        ("CLAUDE_CODE_USE_MANTLE", "mantle"),
        ("CLAUDE_CODE_USE_VERTEX", "vertex"),
    ] {
        if env_truthy(name) {
            return value;
        }
    }
    "firstParty"
}

fn gateway_token() -> Option<String> {
    env("ANTHROPIC_AUTH_TOKEN").map(|token| token.trim().to_string()).filter(|token| !token.is_empty())
}

pub(crate) fn first_party_base_url() -> bool {
    if env("_CLAUDE_CODE_ASSUME_FIRST_PARTY_BASE_URL").is_some_and(|value| !value.is_empty() && !env_falsy("_CLAUDE_CODE_ASSUME_FIRST_PARTY_BASE_URL")) {
        return true;
    }
    match env("ANTHROPIC_BASE_URL").filter(|value| !value.is_empty()) {
        None => true,
        Some(url) => reqwest::Url::parse(&url).is_ok_and(|url| {
            url.host_str() == Some("api.anthropic.com") && url.port().is_none()
        }),
    }
}

struct Env<'a> {
    input: &'a PickInput<'a>,
    global: Value,
    sources: Vec<(String, Value)>,
    startups: i64,
    claude_ai: bool,
    terminal: Option<String>,
}

impl Env<'_> {
    fn global(&self, key: &str) -> Option<&Value> {
        self.global.get(key).filter(|value| !value.is_null())
    }

    fn global_truthy(&self, key: &str) -> bool {
        self.global(key).is_some_and(truthy)
    }

    fn global_number(&self, key: &str) -> f64 {
        self.global(key).and_then(Value::as_f64).unwrap_or(0.0)
    }

    fn setting(&self, path: &[&str]) -> Option<Value> {
        let mut found = None;
        for (_, value) in &self.sources {
            let mut current = Some(value);
            for key in path {
                current = current.and_then(|value| value.get(*key));
            }
            if let Some(value) = current.filter(|value| !value.is_null()) {
                found = Some(value.clone());
            }
        }
        found
    }

    fn sessions_since(&self, id: &str) -> i64 {
        match self
            .global("tipsHistory")
            .and_then(|history| history.get(id))
            .and_then(Value::as_f64)
        {
            Some(shown) if shown != 0.0 => self.startups - shown as i64,
            _ => NEVER,
        }
    }

    fn lifetime(&self, id: &str) -> u64 {
        self.global("tipLifetimeShownCounts")
            .and_then(|counts| counts.get(id))
            .and_then(Value::as_u64)
            .unwrap_or(0)
    }

    fn first_party(&self) -> bool {
        first_party_backend()
    }

}

pub fn first_party_backend() -> bool {
    provider() == "firstParty" && first_party_base_url()
}

impl Env<'_> {
    fn api_key_first_party(&self) -> bool {
        provider() == "firstParty" && !self.claude_ai
    }

    fn c4e_audience(&self) -> bool {
        first_party_base_url() && self.api_key_first_party()
    }

    fn third_party_backend(&self) -> bool {
        match provider() {
            "firstParty" => !first_party_base_url(),
            "anthropicAws" | "anthropicGoogleCloud" => false,
            _ => true,
        }
    }

    fn plan_mode_days(&self) -> f64 {
        match self.global("lastPlanModeUse").and_then(Value::as_f64) {
            Some(at) if at != 0.0 => (now_ms() as f64 - at) / 86_400_000.0,
            _ => f64::INFINITY,
        }
    }

    fn file_checkpointing(&self) -> bool {
        self.setting(&["fileCheckpointingEnabled"]).and_then(|v| v.as_bool()) != Some(false)
            && !env_truthy("CLAUDE_CODE_DISABLE_FILE_CHECKPOINTING")
    }

    fn safe_mode(&self) -> bool {
        env_truthy("CLAUDE_CODE_SAFE_MODE")
    }

    fn output_style_resolves(&self) -> bool {
        let Some(name) = self.setting(&["outputStyle"]).and_then(|value| value.as_str().map(str::to_string)) else {
            return false;
        };
        ["Proactive", "Concise", "Explanatory", "Learning"].contains(&name.as_str())
            || crate::output_style::discover(self.input.cwd).iter().any(|style| style.name == name)
    }

    fn workflows_enabled(&self) -> bool {
        if env_truthy("CLAUDE_CODE_DISABLE_WORKFLOWS")
            || self.setting(&["disableWorkflows"]).and_then(|v| v.as_bool()) == Some(true)
            || !crate::policy_limits::allowed("allow_workflows")
            || env_falsy("CLAUDE_CODE_WORKFLOWS")
            || config::growthbook_feature("tengu_workflows_enabled") == Some(Value::Bool(false))
        {
            return false;
        }
        let pro = crate::oauth::load()
            .and_then(|stored| stored.subscription_type)
            .is_some_and(|plan| plan == "pro")
            && self.claude_ai;
        let default_on = env_truthy("CLAUDE_CODE_WORKFLOWS") || !pro;
        self.setting(&["enableWorkflows"]).and_then(|v| v.as_bool()).unwrap_or(default_on)
    }

    fn keybinding(&self, _action: &str, fallback: &'static str) -> String {
        fallback.to_string()
    }

    fn hi(&self, text: impl Into<String>) -> (String, SegStyle) {
        (text.into(), SegStyle::Suggestion)
    }
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|n| n != 0.0),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

use crate::util::now_ms_i64 as now_ms;

fn plain(text: impl Into<String>) -> (String, SegStyle) {
    (text.into(), SegStyle::Plain)
}

pub(crate) fn claude_ai_signed_in() -> bool {
    if provider() != "firstParty" {
        return false;
    }
    if ["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"]
        .iter()
        .any(|name| env(name).is_some_and(|value| !value.trim().is_empty()))
    {
        return false;
    }
    crate::oauth::load().is_some_and(|stored| stored.scopes.iter().any(|scope| scope == "user:inference"))
}

static DESKTOP_INSTALLED: LazyLock<bool> = LazyLock::new(crate::desktop_launch::present);

fn desktop_installed() -> bool {
    *DESKTOP_INSTALLED
}

static RUNNING_IDES: LazyLock<Vec<&'static str>> = LazyLock::new(detect_running_ides);

pub(crate) fn detect_running_ides() -> Vec<&'static str> {
    {
        let table: &[(&str, &[&str], &[&str])] = &[
            ("cursor", &["Cursor Helper", "Cursor.app"], &["cursor"]),
            ("windsurf", &["Windsurf Helper", "Windsurf.app", "Devin Helper", "Devin.app"], &["windsurf", "devin-desktop"]),
            ("vscode", &["Visual Studio Code", "Code Helper"], &["code"]),
            ("intellij", &["IntelliJ IDEA"], &["idea", "intellij"]),
            ("pycharm", &["PyCharm"], &["pycharm"]),
            ("webstorm", &["WebStorm"], &["webstorm"]),
            ("phpstorm", &["PhpStorm"], &["phpstorm"]),
            ("rubymine", &["RubyMine"], &["rubymine"]),
            ("clion", &["CLion"], &["clion"]),
            ("goland", &["GoLand"], &["goland"]),
            ("rider", &["Rider"], &["rider"]),
            ("datagrip", &["DataGrip"], &["datagrip"]),
            ("appcode", &["AppCode"], &["appcode"]),
            ("dataspell", &["DataSpell"], &["dataspell"]),
            ("aqua", &[], &[]),
            ("gateway", &[], &[]),
            ("fleet", &[], &[]),
            ("androidstudio", &["Android Studio"], &["android-studio"]),
        ];
        let script = match platform().as_str() {
            "macos" => r#"ps aux | grep -E "Visual Studio Code|Code Helper|Cursor Helper|Windsurf Helper|Devin Helper|Devin.app|IntelliJ IDEA|PyCharm|WebStorm|PhpStorm|RubyMine|CLion|GoLand|Rider|DataGrip|AppCode|DataSpell|Aqua|Gateway|Fleet|Android Studio" | grep -v grep"#,
            "linux" => r#"ps aux | grep -E "code|cursor|windsurf|devin-desktop|idea|pycharm|webstorm|phpstorm|rubymine|clion|goland|rider|datagrip|dataspell|aqua|gateway|fleet|android-studio" | grep -v grep"#,
            _ => return Vec::new(),
        };
        let Ok(output) = crate::platform::shell::node_shell(script)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
        else {
            return Vec::new();
        };
        let text = String::from_utf8_lossy(&output.stdout).to_string();
        let mut found = Vec::new();
        for (name, mac, linux) in table {
            let hit = if platform() == Platform::Macos {
                mac.iter().any(|keyword| text.contains(keyword))
            } else {
                let lower = text.to_lowercase();
                linux.iter().any(|keyword| lower.contains(keyword))
                    && (*name != "vscode" || (!lower.contains("cursor") && !lower.contains("appcode")))
            };
            if hit {
                found.push(*name);
            }
        }
        found
    }
}

fn running_ides() -> &'static [&'static str] {
    &RUNNING_IDES
}

fn command_succeeds(program: &str, args: &[&str], needle: Option<&str>) -> bool {
    crate::platform::command(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .is_ok_and(|output| {
            output.status.success()
                && needle.is_none_or(|needle| String::from_utf8_lossy(&output.stdout).contains(needle))
        })
}

fn live_sessions() -> usize {
    let Ok(entries) = std::fs::read_dir(config::config_dir().join("sessions")) else {
        return 0;
    };
    let me = std::process::id();
    entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            name.strip_suffix(".json")
                .filter(|stem| !stem.is_empty() && stem.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|stem| stem.parse::<u32>().ok())
        })
        .filter(|pid| *pid == me || (*pid > 1 && pid_alive(*pid)))
        .count()
}

fn pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        // SAFETY: signal 0 only probes for the process.
        unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

fn remote_kind(cwd: &Path) -> Option<&'static str> {
    let url = config::git_remote_url(cwd)?.trim().to_lowercase();
    if url.is_empty() {
        return None;
    }
    if url.contains("gitlab") {
        Some("gitlab")
    } else if url.contains("bitbucket") {
        Some("bitbucket")
    } else {
        Some("other")
    }
}

fn known_marketplaces() -> Value {
    std::fs::read_to_string(config::config_dir().join("plugins").join("known_marketplaces.json"))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(Value::Null)
}

fn installed_plugins_file() -> Value {
    std::fs::read_to_string(config::config_dir().join("plugins").join("installed_plugins.json"))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(Value::Null)
}

fn glob_match(pattern: &str, path: &str) -> bool {
    globset::GlobBuilder::new(pattern)
        .case_insensitive(true)
        .literal_separator(false)
        .build()
        .is_ok_and(|glob| glob.compile_matcher().is_match(path))
}

const MARKETPLACE_TIP_PREFIX: &str = "marketplace-plugin:";

const MANIFEST_READ_LIMIT: u64 = 524_288;

#[derive(Debug)]
struct Relevance {
    cli: Vec<String>,
    hosts: Vec<String>,
    files_read: Vec<String>,
    manifest_deps: Vec<(fancy_regex::Regex, fancy_regex::Regex)>,
    cwd: Vec<String>,
}

impl Relevance {
    fn compile(name: &str, relevance: Option<&Value>) -> Option<Relevance> {
        let signals = relevance?.get("signals")?;
        let list = |key: &str| -> Vec<String> {
            signals.get(key).and_then(Value::as_array).map(|items| items.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default()
        };
        let deps = signals.get("manifestDeps").and_then(Value::as_array).cloned().unwrap_or_default();
        let (cli, hosts, files_read, cwd) = (list("cli"), list("hosts"), list("filesRead"), list("cwd"));
        if cli.is_empty() && files_read.is_empty() && deps.is_empty() && hosts.is_empty() && cwd.is_empty() {
            return None;
        }
        let mut manifest_deps = Vec::new();
        for dep in &deps {
            let text = |key: &str| dep.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
            let compiled = fancy_regex::Regex::new(&format!("(?i){}", text("file"))).and_then(|file| Ok((file, fancy_regex::Regex::new(&text("pattern"))?)));
            match compiled {
                Ok(pair) => manifest_deps.push(pair),
                Err(error) => {
                    crate::skills::debug_log_at("WARN", &format!("Skipping relevance signals for \"{name}\": invalid RegExp in relevance.signals: {error}"));
                    return None;
                }
            }
        }
        Some(Relevance { cli, hosts: hosts.iter().map(|host| host.to_lowercase()).collect(), files_read, manifest_deps, cwd })
    }

    fn matched(&self, signals: &Signals, cwd: &Path, outside: impl Fn(&str) -> bool) -> bool {
        if self.cli.iter().any(|tool| signals.bash_tools.contains(tool)) || self.hosts.iter().any(|host| signals.bash_hosts.contains(host)) {
            return true;
        }
        if !self.cwd.is_empty() {
            let absolute = cwd.to_string_lossy().replace('\\', "/");
            let mut places = vec![absolute.clone()];
            if let Some(root) = git_root(cwd) {
                let root = root.to_string_lossy().replace('\\', "/");
                if let Some(relative) = absolute.strip_prefix(&format!("{root}/")) {
                    places.push(relative.to_string());
                }
            }
            for pattern in &self.cwd {
                let trimmed = pattern.trim_end_matches('/');
                let folder = trimmed.strip_suffix("/**").unwrap_or(trimmed);
                if !folder.is_empty() && places.iter().any(|place| path_glob(folder, place) || path_glob(&format!("{folder}/**"), place)) {
                    return true;
                }
            }
        }
        if self.files_read.is_empty() && self.manifest_deps.is_empty() {
            return false;
        }
        let read: Vec<&String> = signals.files_read.iter().filter(|path| outside(path)).collect();
        if read.iter().any(|path| self.files_read.iter().any(|pattern| path_glob(pattern, &path.replace('\\', "/")))) {
            return true;
        }
        self.manifest_deps.iter().any(|(file, pattern)| {
            read.iter().any(|path| {
                file.is_match(path).unwrap_or(false)
                    && std::fs::metadata(path).is_ok_and(|meta| meta.len() <= MANIFEST_READ_LIMIT)
                    && std::fs::read_to_string(path).is_ok_and(|text| pattern.is_match(&text).unwrap_or(false))
            })
        })
    }
}

fn path_glob(pattern: &str, path: &str) -> bool {
    globset::GlobBuilder::new(pattern)
        .case_insensitive(true)
        .literal_separator(true)
        .build()
        .is_ok_and(|glob| glob.compile_matcher().is_match(path))
}

fn git_root(cwd: &Path) -> Option<PathBuf> {
    cwd.ancestors().find(|folder| folder.join(".git").exists()).map(Path::to_path_buf)
}

#[derive(Debug)]
struct MarketTip {
    id: String,
    name: String,
    market: String,
    topic: String,
    relevance: Relevance,
}

impl MarketTip {
    fn plugin_id(&self) -> String {
        format!("{}@{}", self.name, self.market)
    }
}

fn suggestion_marketplaces(sources: &[(String, Value)]) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let listed = sources.iter().find(|(name, _)| name == "policySettings").and_then(|(_, value)| value.get("pluginSuggestionMarketplaces")).and_then(Value::as_array);
    for name in listed.into_iter().flatten().filter_map(Value::as_str) {
        if !names.iter().any(|seen| seen == name) {
            names.push(name.to_string());
        }
    }
    names
}

fn market_tips(
    allowed: &[String],
    known: &Value,
    catalog: impl Fn(&Value) -> Option<Value>,
    declared: impl Fn(&str, &Value) -> bool,
) -> Vec<MarketTip> {
    let mut tips = Vec::new();
    for market in allowed {
        let Some(entry) = known.get(market) else { continue };
        let official = market == OFFICIAL_MARKETPLACE;
        if !official && !declared(market, entry.get("source").unwrap_or(&Value::Null)) {
            crate::skills::debug_log_line(&format!(
                "Skipping plugin suggestion tips for marketplace \"{market}\": its registered source is not declared in managed settings (extraKnownMarketplaces or strictKnownMarketplaces)"
            ));
            continue;
        }
        let Some(catalog) = catalog(entry) else { continue };
        for plugin in catalog.get("plugins").and_then(Value::as_array).into_iter().flatten() {
            let Some(name) = plugin.get("name").and_then(Value::as_str) else { continue };
            let relevance = plugin.get("relevance");
            let Some(compiled) = Relevance::compile(name, relevance) else { continue };
            if official && REGISTRY.iter().any(|def| def.id == format!("{name}-plugin")) {
                continue;
            }
            let topic = relevance.and_then(|relevance| relevance.get("topic")).and_then(Value::as_str).map_or_else(
                || name.split('-').map(|word| {
                    let mut chars = word.chars();
                    chars.next().map_or_else(String::new, |first| first.to_uppercase().chain(chars).collect())
                }).collect::<Vec<_>>().join("-"),
                str::to_string,
            );
            let id = if official { format!("{MARKETPLACE_TIP_PREFIX}{name}") } else { format!("{MARKETPLACE_TIP_PREFIX}{name}@{market}") };
            tips.push(MarketTip { id, name: name.to_string(), market: market.clone(), topic, relevance: compiled });
        }
    }
    tips
}

impl Env<'_> {
    fn market_tip_relevant(&self, tip: &MarketTip, known: &Value) -> bool {
        let id = tip.plugin_id();
        let blocked = self.sources.iter()
            .find(|(name, _)| name == "policySettings")
            .and_then(|(_, value)| value.get("enabledPlugins"))
            .and_then(|table| table.get(&id))
            == Some(&Value::Bool(false));
        let config_dir = config::config_dir();
        known.get(&tip.market).is_some()
            && !self.plugin_installed(&id)
            && !blocked
            && tip.relevance.matched(self.input.signals, self.input.cwd, |path| !Path::new(path).starts_with(&config_dir))
    }
}

impl Env<'_> {
    fn command_offered(&self, name: &str) -> bool {
        match name {
            "install-slack-app" | "desktop" | "voice" => self.claude_ai,
            "web-setup" => self.claude_ai && crate::commands::web_setup_enabled(),
            "install-github-app" => {
                (self.claude_ai || first_party_base_url() && provider() == "firstParty")
                    && !env_truthy("DISABLE_INSTALL_GITHUB_APP_COMMAND")
            }
            // Ultrareview needs a review entitlement this build cannot reach.
            "ultrareview" => false,
            _ => true,
        }
    }

    fn group_recent(&self, group: &[&str], me: &str, window: i64) -> bool {
        group.iter().any(|id| *id != me && self.sessions_since(id) < window)
    }

    fn ui_signal(&self) -> bool {
        const SERVERS: [&str; 12] = [
            "vite", "next", "nuxt", "astro", "gatsby", "ng", "parcel", "webpack-dev-server", "serve",
            "http-server", "live-server", "browser-sync",
        ];
        let signals = self.input.signals;
        if signals.bash_tools.iter().any(|tool| SERVERS.contains(&tool.as_str())) {
            return true;
        }
        let config_dir = config::config_dir();
        signals.files_read.iter().any(|path| {
            let lower = path.to_lowercase();
            let web = [
                ".html", ".htm", ".css", ".scss", ".sass", ".less", ".jsx", ".tsx", ".vue", ".svelte",
                ".astro", ".png", ".jpg", ".jpeg", ".gif", ".svg", ".webp", ".avif", ".ico",
            ]
            .iter()
            .any(|ext| lower.ends_with(ext));
            web && !Path::new(path).starts_with(&config_dir)
        })
    }

    fn plugin_installed(&self, id: &str) -> bool {
        let installed = installed_plugins_file();
        let has_install = installed
            .get("plugins")
            .and_then(|plugins| plugins.get(id))
            .and_then(Value::as_array)
            .is_some_and(|installs| !installs.is_empty());
        has_install && self.setting(&["enabledPlugins", id]).is_some()
    }

    fn disused_plugins(&self) -> Vec<String> {
        let installed = installed_plugins_file();
        let Some(plugins) = installed.get("plugins").and_then(Value::as_object) else {
            return Vec::new();
        };
        let usage = self.global("pluginUsage").cloned().unwrap_or(Value::Null);
        let now = now_ms();
        let mut found: Vec<(i64, String)> = Vec::new();
        for (key, installs) in plugins {
            if self.setting(&["enabledPlugins", key]).and_then(|v| v.as_bool()) != Some(true) {
                continue;
            }
            let Some((name, marketplace)) = key.rsplit_once('@') else { continue };
            if matches!(marketplace, "inline" | "skills-dir" | "synced" | "builtin") {
                continue;
            }
            let user_install = installs.as_array().is_some_and(|entries| {
                entries.iter().any(|entry| {
                    matches!(entry.get("scope").and_then(Value::as_str), None | Some("user") | Some("project") | Some("local"))
                })
            });
            if !user_install {
                continue;
            }
            let Some(record) = usage.get(key) else { continue };
            let last_startups = record.get("lastUsedNumStartups").and_then(Value::as_i64).unwrap_or(0);
            let last_at = record.get("lastUsedAt").and_then(Value::as_i64).unwrap_or(now);
            let sessions = (self.startups - last_startups).max(0);
            let days = ((now - last_at) / 86_400_000).max(0);
            if days >= 14 && sessions >= 10 {
                found.push((days, name.to_string()));
            }
        }
        found.sort_by(|a, b| b.0.cmp(&a.0));
        found.into_iter().map(|(_, name)| name).collect()
    }

    fn relevant(&self, id: &str) -> bool {
        let n = self.startups;
        match id {
            // The feature-of-the-week campaign and its upsell depend on
            // rollouts and org entitlements this build never holds.
            "fotw-campaign" | "fotw-campaign-upsell" => false,
            "powerup-onboarding" => {
                n < 10
                    && !self
                        .global("powerupsUnlocked")
                        .and_then(Value::as_array)
                        .is_some_and(|list| !list.is_empty())
                    && config::growthbook_feature("tengu_alder_compass") == Some(Value::Bool(true))
            }
            "new-user-warmup" => n < 10,
            "plan-mode-for-complex-tasks" => self.plan_mode_days() > 7.0,
            "default-permission-mode-config" => {
                self.global_truthy("lastPlanModeUse")
                    && self.setting(&["permissions", "defaultMode"]).is_none_or(|v| !truthy(&v))
            }
            "git-worktrees" => n > 50 && config::git_worktree_count(self.input.cwd) <= 1,
            "color-when-multi-clauding" => live_sessions() >= 2,
            "agents-view-multiclauding" => {
                !env_truthy("CLAUDE_CODE_DISABLE_AGENT_VIEW")
                    && self.setting(&["disableAgentView"]).and_then(|v| v.as_bool()) != Some(true)
                    && !crate::env_registry::env_bool("CLAUDE_CODE_SKIP_PROMPT_HISTORY")
                    && self.global("leftArrowOpensAgents") != Some(&Value::Bool(false))
                    && env("CLAUDE_CODE_SESSION_KIND").as_deref() != Some("bg")
                    && !self.global_truthy("hasOpenedAgentsView")
                    && !self.global_truthy("hasUsedAgentsFleet")
                    && live_sessions() >= 2
            }
            "terminal-setup" => {
                let terminal = self.terminal.as_deref();
                let supported = (platform() == Platform::Macos && terminal == Some("Apple_Terminal"))
                    || matches!(terminal, Some("vscode" | "cursor" | "windsurf" | "alacritty" | "zed"));
                if !supported {
                    return false;
                }
                if terminal == Some("Apple_Terminal") {
                    !self.global_truthy("optionAsMetaKeyInstalled")
                } else {
                    !self.global_truthy("shiftEnterKeyBindingInstalled")
                }
            }
            "vscode-gpu-accel-garbled-glyphs" => env("TERM_PROGRAM").as_deref() == Some("vscode"),
            "vscode-notebook-rerun-edited-cell" => {
                env("TERM_PROGRAM").as_deref() == Some("vscode")
                    && self.input.signals.files_read.iter().any(|path| path.to_lowercase().ends_with(".ipynb"))
            }
            "effort-step-keys" => {
                !crate::bg_rv::background_session()
                    && crate::model::supports_effort(&crate::agent::default_model())
                    && config::growthbook_feature("tengu_velvety_kay") == Some(Value::Bool(true))
                    && !crate::keybindings::shortcut("chat:increaseEffort", "Chat", "").is_empty()
                    && !crate::keybindings::shortcut("chat:decreaseEffort", "Chat", "").is_empty()
            }
            "shift-enter" => {
                let installed = if self.terminal.as_deref() == Some("Apple_Terminal") {
                    self.global_truthy("optionAsMetaKeyInstalled")
                } else {
                    self.global_truthy("shiftEnterKeyBindingInstalled")
                };
                installed && n > 3
            }
            "shift-enter-setup" => {
                let terminal = self.terminal.as_deref();
                let supported = (platform() == Platform::Macos && terminal == Some("Apple_Terminal"))
                    || matches!(terminal, Some("vscode" | "cursor" | "windsurf" | "alacritty" | "zed"));
                let installed = if terminal == Some("Apple_Terminal") {
                    self.global_truthy("optionAsMetaKeyInstalled")
                } else {
                    self.global_truthy("shiftEnterKeyBindingInstalled")
                };
                supported && !installed
            }
            "memory-command" => self.global_number("memoryUsageCount") <= 0.0,
            "theme-command" | "enter-to-steer-in-relatime" | "continue" | "image-paste" => true,
            "colorterm-truecolor" => !env_present("COLORTERM") && color_level() < 3,
            "powershell-tool-env" => {
                platform() == Platform::Windows && crate::env_registry::env_tri("CLAUDE_CODE_USE_POWERSHELL_TOOL").is_none()
            }
            "status-line" => {
                let hooks_locked = self.safe_mode()
                    || self.setting(&["disableAllHooks"]).and_then(|v| v.as_bool()) == Some(true);
                !hooks_locked && self.setting(&["statusLine"]).is_none()
            }
            "prompt-queue" => self.global_number("promptQueueUseCount") <= 3.0,
            "vscode-command-install" => {
                let terminal = self.terminal.as_deref();
                if platform() != Platform::Macos {
                    return false;
                }
                match terminal {
                    Some("vscode") => !command_succeeds("code", &["--help"], Some("Visual Studio Code")),
                    Some("cursor") => !command_succeeds("cursor", &["--version"], None),
                    Some("windsurf") => {
                        !command_succeeds("windsurf", &["--version"], None)
                            && !command_succeeds("devin-desktop", &["--version"], None)
                    }
                    _ => false,
                }
            }
            "ide-upsell-external-terminal" => {
                let in_ide_terminal = matches!(self.terminal.as_deref(), Some("vscode" | "cursor" | "windsurf"))
                    || crate::env_registry::js_truthy("FORCE_CODE_TERMINAL")
                    || env("TERMINAL_EMULATOR").as_deref() == Some("JetBrains-JediTerm");
                if in_ide_terminal {
                    return false;
                }
                let lockfiles = std::fs::read_dir(config::config_dir().join("ide"))
                    .map(|entries| {
                        entries
                            .flatten()
                            .any(|entry| entry.file_name().to_string_lossy().ends_with(".lock"))
                    })
                    .unwrap_or(false);
                !lockfiles && !running_ides().is_empty()
            }
            "install-github-app" => {
                !self.global_truthy("githubActionSetupCount")
                    && !matches!(remote_kind(self.input.cwd), Some("gitlab" | "bitbucket"))
            }
            "install-slack-app" => !self.global_truthy("slackAppInstallCount"),
            "install-slack-app-mcp" => {
                self.claude_ai
                    && !self.global_truthy("slackAppInstallCount")
                    && crate::mcp::load_servers(self.input.cwd, &[])
                        .keys()
                        .any(|name| name.to_lowercase().contains("slack"))
            }
            "permissions" => n > 10,
            "drag-and-drop-images" => !is_ssh(),
            "paste-images-mac" => platform() == Platform::Macos,
            "double-esc" => !self.file_checkpointing(),
            "double-esc-code-restore" => self.file_checkpointing(),
            "rename-conversation" => n > 10,
            "custom-commands" => {
                n > 10 && !self.safe_mode() && crate::commands::load_custom_skills(self.input.cwd).is_empty()
            }
            "shift-tab" => true,
            "agent-flag" => {
                n > 5
                    && !self.safe_mode()
                    && crate::agents::discover(self.input.cwd)
                        .iter()
                        .any(|agent| {
                            matches!(
                                agent.source,
                                crate::agents::AgentSource::User | crate::agents::AgentSource::Project
                            )
                        })
            }
            "desktop-app" => !self.c4e_audience() && !desktop_installed(),
            "desktop-third-party" => self.third_party_backend() && !desktop_installed(),
            "desktop-api-account" => {
                self.c4e_audience() && matches!(platform(), Platform::Macos | Platform::Windows) && !desktop_installed()
            }
            "desktop-shortcut" => desktop_upsell("enable_shortcut_tip"),
            "desktop-contextual" => desktop_upsell("enable_contextual_tip") && self.ui_signal(),
            "desktop-ios-simulator" => false,
            "claude-design-contextual" => {
                self.claude_ai
                    && self.ui_signal()
                    && config::growthbook_feature("tengu_cedar_plume") == Some(Value::Bool(true))
            }
            "claude-design-command" => {
                self.ui_signal()
                    && crate::policy_limits::allowed("allow_design_sync")
                    && provider() == "firstParty"
                    && config::growthbook_feature("tengu_omelette_fouet") == Some(Value::Bool(true))
            }
            // Artifacts, Remote Control and push notifications are claude.ai
            // features this build does not carry.
            "artifact-publish-plan" | "artifact-duplicate" | "remote-control"
            | "remote-control-next-surface" | "push-notif" => false,
            "web-setup-github" => {
                self.claude_ai
                    && crate::commands::web_setup_enabled()
                    && !matches!(remote_kind(self.input.cwd), Some("gitlab" | "bitbucket"))
                    && crate::web_setup::gh_signed_in() == Some(true)
                    && crate::web_setup::connection_peek() == Some(crate::web_setup::Connection::NotConnected)
            }
            "web-app" => !self.c4e_audience(),
            "voice-mode" => {
                self.claude_ai
                    && crate::policy_limits::allowed("allow_voice_mode")
                    && self.setting(&["voice", "enabled"]).is_none()
                    && self.setting(&["voiceEnabled"]).is_none()
                    && !crate::env_registry::env_bool("CLAUDE_CODE_REMOTE")
                    && !is_ssh()
            }
            "no-flicker" => {
                !self.input.fullscreen
                    && self.setting(&["tui"]).is_none()
                    && !fullscreen_auto_disabled(&self.global)
                    && !env_falsy("CLAUDE_CODE_NO_FLICKER")
                    && !crate::env_registry::env_bool("CLAUDE_CODE_DISABLE_ALTERNATE_SCREEN")
            }
            "focus-view" => {
                if !self.input.fullscreen
                    || self.setting(&["viewMode"]).is_some()
                    || self.global_truthy("briefTranscript")
                {
                    return false;
                }
                if self.setting(&["spinnerTipsEnabled"]) == Some(Value::Bool(false))
                    || self.sessions_since("focus-view") < 15
                {
                    return false;
                }
                match config::growthbook_feature("tengu_linear_fog").as_ref().and_then(Value::as_str) {
                    Some("holdout") => false,
                    Some("after_long_turn") => false,
                    _ => true,
                }
            }
            "explanatory-output-style" => {
                let sets_style = |source: &str| {
                    self.sources.iter().any(|(name, value)| name == source && value.get("outputStyle").is_some())
                };
                self.input.signals.explanation_requests >= 2
                    && !crate::env_registry::env_bool("CLAUDE_CODE_REMOTE")
                    && config::setting_source_enabled("localSettings")
                    && !sets_style("flagSettings")
                    && !sets_style("policySettings")
                    && !self.output_style_resolves()
            }
            "c4e-desktop" => {
                self.c4e_audience() && !self.group_recent(&C4E, "c4e-desktop", 5)
            }
            "c4e-remote-sessions" => {
                self.c4e_audience() && !self.group_recent(&C4E, "c4e-remote-sessions", 5)
            }
            "c4e-ultrareview" => {
                self.c4e_audience() && !self.group_recent(&C4E, "c4e-ultrareview", 5)
            }
            "ultrareview-awareness" => false,
            "opusplan-mode-reminder" => {
                let model = env("ANTHROPIC_MODEL")
                    .filter(|value| !value.is_empty())
                    .or_else(|| self.setting(&["model"]).and_then(|v| v.as_str().map(str::to_string)));
                model.as_deref() == Some("opusplan") && self.plan_mode_days() > 3.0
            }
            "frontend-design-plugin" => {
                let id = format!("frontend-design@{OFFICIAL_MARKETPLACE}");
                known_marketplaces().get(OFFICIAL_MARKETPLACE).is_some()
                    && !self.plugin_installed(&id)
                    && {
                        let config_dir = config::config_dir();
                        self.input.signals.files_read.iter().any(|path| {
                            !Path::new(path).starts_with(&config_dir)
                                && ["**/*.html", "**/*.css", "**/*.htm"]
                                    .iter()
                                    .any(|pattern| glob_match(pattern, path))
                        })
                    }
            }
            "you-should-know-plugin" => crate::plugin_market::builtin::find("cc-plugin-you-should-know")
                .is_some_and(|built| built.is_available(true) && !built.default_enabled && self.setting(&["enabledPlugins", &built.id()]).is_none()),
            "subagent-fanout-nudge" => !self.claude_ai,
            "workflow-size-prompting" | "workflow-size-prompting-ambient" => {
                let used = self.input.signals.tools_used.contains("Workflow");
                let wants_used = id == "workflow-size-prompting";
                self.workflows_enabled()
                    && self.setting(&["workflowSizeGuideline"]).is_none()
                    && self.global("workflowSizeGuideline").is_none()
                    && used == wants_used
                    && !self.group_recent(&WORKFLOW_SIZE, id, 12)
            }
            "loop-command-nudge" => {
                !env_truthy("CLAUDE_CODE_REMOTE")
                    && !env_truthy("CLAUDE_CODE_DISABLE_CRON")
                    && config::growthbook_feature("tengu_kairos_cron") != Some(Value::Bool(false))
                    && !self.claude_ai
            }
            "code-review-low-fast" => self
                .global("skillUsage")
                .and_then(Value::as_object)
                .is_some_and(|usage| {
                    usage.keys().any(|name| {
                        name != "code-review"
                            && name
                                .to_lowercase()
                                .chars()
                                .filter(|c| c.is_ascii_alphanumeric())
                                .collect::<String>()
                                .contains("codereview")
                    })
                }),
            "plugin-disuse-review" => !self.disused_plugins().is_empty(),
            "goal-command-nudge" => self.api_key_first_party(),
            "guest-passes" => {
                self.claude_ai
                    && !self.global_truthy("hasVisitedPasses")
                    && crate::oauth::load()
                        .and_then(|stored| stored.organization_uuid)
                        .and_then(|org| {
                            self.global("passesEligibilityCache")
                                .and_then(|cache| cache.get(&org))
                                .and_then(|entry| entry.get("eligible"))
                                .and_then(Value::as_bool)
                        })
                        .unwrap_or(false)
            }
            "feedback-command" => {
                !crate::env_registry::env_bool("DISABLE_FEEDBACK_COMMAND")
                    && !crate::env_registry::env_bool("DISABLE_BUG_COMMAND")
                    && !config::essential_traffic_only()
                    && crate::policy_limits::allowed("allow_product_feedback")
                    && n > 5
            }
            "team-onboarding-share" => {
                let recent = self
                    .global("teamOnboardingLastUsedAt")
                    .and_then(Value::as_i64)
                    .is_some_and(|at| now_ms() - at < 2_592_000_000);
                n >= 15
                    && !recent
                    && crate::oauth::load().is_some()
                    && config::growthbook_feature("tengu_flint_harbor_share") == Some(Value::Bool(true))
            }
            _ => false,
        }
    }

    fn content(&self, id: &str) -> Vec<(String, SegStyle)> {
        let apple = self.terminal.as_deref() == Some("Apple_Terminal");
        let enterprise = |lead: &str| {
            vec![
                plain(format!("{lead} \u{b7} available in Claude for Enterprise \u{b7} ")),
                ("Learn more".to_string(), SegStyle::Link("https://clau.de/enterprise".into())),
            ]
        };
        match id {
            "powerup-onboarding" => vec![
                plain("New to Claude Code? Run "),
                self.hi("/powerup"),
                plain(" for a quick interactive tutorial"),
            ],
            "new-user-warmup" => vec![plain(
                "Start with small features or bug fixes, tell Claude to propose a plan, and verify its suggested edits",
            )],
            "plan-mode-for-complex-tasks" => vec![plain(format!(
                "Use Plan Mode to prepare for a complex request before making changes. Press {} twice to enable.",
                self.keybinding("chat:cycleMode", "shift+tab")
            ))],
            "default-permission-mode-config" => {
                vec![plain("Use /config to change your default permission mode (including Plan Mode)")]
            }
            "git-worktrees" => vec![plain("Use git worktrees to run multiple Claude sessions in parallel.")],
            "color-when-multi-clauding" => vec![plain("Use /color and /rename to tell your sessions apart")],
            "agents-view-multiclauding" => vec![
                plain("Press "),
                self.hi("\u{2190}"),
                plain(" on an empty prompt to see all your sessions"),
            ],
            "terminal-setup" => vec![plain(if apple {
                "Run /terminal-setup to enable convenient terminal integration like Option + Enter for new line and more"
            } else {
                "Run /terminal-setup to enable convenient terminal integration like Shift + Enter for new line and more"
            })],
            "vscode-gpu-accel-garbled-glyphs" => vec![plain(
                "Garbled characters? Turn off terminal GPU acceleration in settings or run /terminal-setup",
            )],
            "vscode-notebook-rerun-edited-cell" => vec![plain(
                "Claude edits notebook files, not your kernel. To get a cleared output back, re-run its cell and the cells that depend on it.",
            )],
            "shift-enter" => vec![plain(if apple {
                "Press Option+Enter to send a multi-line message"
            } else {
                "Press Shift+Enter to send a multi-line message"
            })],
            "shift-enter-setup" => vec![plain(if apple {
                "Run /terminal-setup to enable Option+Enter for new lines"
            } else {
                "Run /terminal-setup to enable Shift+Enter for new lines"
            })],
            "memory-command" => vec![plain("Use /memory to view and manage Claude memory")],
            "theme-command" => vec![plain("Use /theme to change the color theme")],
            "colorterm-truecolor" => {
                vec![plain("Try setting environment variable COLORTERM=truecolor for richer colors")]
            }
            "powershell-tool-env" => vec![plain(
                "Set CLAUDE_CODE_USE_POWERSHELL_TOOL=1 to enable the PowerShell tool (preview)",
            )],
            "status-line" => vec![plain(
                "Use /statusline to set up a custom status line that will display beneath the input box",
            )],
            "prompt-queue" => vec![plain("Hit Enter to queue up additional messages while Claude is working.")],
            "enter-to-steer-in-relatime" => {
                vec![plain("Send messages to Claude while it works to steer Claude in real-time")]
            }
            "vscode-command-install" => {
                let name = match self.terminal.as_deref() {
                    Some("vscode") => "code".to_string(),
                    other => other.unwrap_or_default().to_string(),
                };
                vec![plain(format!(
                    "Open the Command Palette (Cmd+Shift+P) and run \"Shell Command: Install '{name}' command in PATH\" to enable IDE integration"
                ))]
            }
            "ide-upsell-external-terminal" => vec![plain("Connect Claude to your IDE \u{b7} /ide")],
            "install-github-app" => vec![plain(
                "Run /install-github-app to tag @claude right from your Github issues and PRs",
            )],
            "install-slack-app" => vec![plain("Run /install-slack-app to use Claude in Slack")],
            "web-setup-github" => vec![
                plain("Run "),
                self.hi("/web-setup"),
                plain(" to use cloud sessions with the GitHub account gh is signed in to"),
            ],
            "install-slack-app-mcp" => vec![plain(
                "Using a Slack MCP? With Claude Tag you can @Claude directly in Slack \u{2014} run /install-slack-app or share claude.com/product/tag with your org owner",
            )],
            "permissions" => vec![plain("Use /permissions to pre-approve and pre-deny bash, edit, and MCP tools")],
            "drag-and-drop-images" => vec![plain("Did you know you can drag and drop image files into your terminal?")],
            "paste-images-mac" => vec![plain("Paste images into Claude Code using control+v (not cmd+v!)")],
            "double-esc" => vec![plain("Double-tap esc to rewind the conversation to a previous point in time")],
            "double-esc-code-restore" => vec![plain(
                "Double-tap esc to rewind the code and/or conversation to a previous point in time",
            )],
            "continue" => vec![plain("Run claude --continue or claude --resume to resume a conversation")],
            "rename-conversation" => {
                vec![plain("Name your conversations with /rename to find them easily in /resume later")]
            }
            "custom-commands" => vec![plain(
                "Create skills by adding .md files to .claude/skills/ in your project or ~/.claude/skills/ for skills that work in any project",
            )],
            "shift-tab" => vec![plain(format!(
                "Hit {} to cycle between manual mode, auto-accept edit mode, and plan mode",
                self.keybinding("chat:cycleMode", "shift+tab")
            ))],
            "image-paste" => vec![plain(format!(
                "Use {} to paste images from your clipboard",
                self.keybinding("chat:imagePaste", "ctrl+v")
            ))],
            "effort-step-keys" => vec![plain(format!(
                "Press {} or {} at the prompt to raise or lower effort for this session",
                crate::keybindings::shortcut("chat:increaseEffort", "Chat", "shift+\u{2191}"),
                crate::keybindings::shortcut("chat:decreaseEffort", "Chat", "shift+\u{2193}")
            ))],
            "agent-flag" => {
                vec![plain("Use --agent <agent_name> to directly start a conversation with a subagent")]
            }
            "desktop-app" => vec![
                plain("Run local and cloud sessions in the Claude desktop app \u{b7} run "),
                self.hi("/desktop"),
            ],
            "desktop-third-party" => vec![
                plain("Run Claude Code in the Claude desktop app with your cloud provider or LLM gateway \u{b7} "),
                ("clau.de/desktop-3p".to_string(), SegStyle::Link("https://clau.de/desktop-3p".into())),
            ],
            "desktop-api-account" => vec![
                plain("Run Claude Code in the Claude desktop app with your Claude API account \u{b7} "),
                ("claude.com/download".to_string(), SegStyle::Link("https://claude.com/download".into())),
            ],
            "desktop-shortcut" => vec![
                plain("Continue your session in Claude Code Desktop with "),
                self.hi("/desktop"),
            ],
            "desktop-contextual" => {
                if desktop_installed() {
                    vec![
                        plain("Preview your UI live in Claude Code Desktop \u{b7} run "),
                        self.hi("/desktop"),
                    ]
                } else {
                    vec![
                        plain("Claude Code Desktop has live UI preview and inline images \u{b7} "),
                        self.hi("clau.de/desktop"),
                    ]
                }
            }
            "claude-design-contextual" => vec![
                plain("Use Claude Design to mock up screens before you build \u{b7} "),
                (
                    "claude.ai/design".to_string(),
                    SegStyle::Link(
                        "https://claude.ai/design?utm_source=claude_code&utm_medium=tip&utm_campaign=tengu_cedar_plume".into(),
                    ),
                ),
            ],
            "claude-design-command" => vec![
                plain("Working on UI? Run "),
                self.hi("/design"),
                plain(" to mock up a few directions before you build"),
            ],
            "web-app" => vec![plain("Run tasks in the cloud while you keep coding locally \u{b7} clau.de/web")],
            "voice-mode" => vec![plain("Use /voice to enable push-to-talk dictation")],
            "no-flicker" => vec![plain(
                "Try the new fullscreen renderer \u{2014} flicker-free output, mouse support, auto-copy on select \u{b7} /tui fullscreen",
            )],
            "focus-view" => vec![plain(FOCUS_TIP)],
            "explanatory-output-style" => {
                vec![plain("Want Claude to teach as it works? \u{b7} /config outputStyle=explanatory")]
            }
            "c4e-desktop" => enterprise("Run cloud sessions in the Claude desktop app"),
            "c4e-remote-sessions" => enterprise("Run tasks in the cloud while you keep coding"),
            "c4e-ultrareview" => enterprise("/ultrareview runs a deep, multi-agent review of your changes"),
            "opusplan-mode-reminder" => vec![plain(format!(
                "Your default model setting is Opus Plan Mode. Press {} twice to activate Plan Mode and plan with Claude Opus.",
                self.keybinding("chat:cycleMode", "shift+tab")
            ))],
            "frontend-design-plugin" => vec![
                plain("Working with HTML/CSS? Install the frontend-design plugin:\n"),
                self.hi(format!("/plugin install frontend-design@{OFFICIAL_MARKETPLACE}")),
            ],
            "you-should-know-plugin" => vec![
                plain("Want a side agent watching your back while Claude works? Turn on You should know:\n"),
                self.hi("/plugin enable cc-plugin-you-should-know@builtin"),
            ],
            "subagent-fanout-nudge" => vec![
                plain("Say "),
                self.hi("\"fan out subagents\""),
                plain(" and Claude sends a team. Each one digs deep so nothing gets missed."),
            ],
            "workflow-size-prompting" => vec![
                plain("You can control how big a workflow is just by prompting. Try "),
                self.hi("\"use a small workflow, 5 agents max\""),
                plain(", or set a default with "),
                self.hi("Dynamic workflow size"),
                plain(" in "),
                self.hi("/config"),
                plain("."),
            ],
            "workflow-size-prompting-ambient" => vec![
                plain("You can control how big a workflow is just by prompting. Ask for a small workflow, cap it with "),
                self.hi("\"use at most 5 agents\""),
                plain(", or set a default with "),
                self.hi("Dynamic workflow size"),
                plain(" in "),
                self.hi("/config"),
                plain("."),
            ],
            "loop-command-nudge" => vec![
                self.hi("/loop"),
                plain(" runs any prompt on a recurring schedule. Great for monitoring deploys, babysitting PRs, or polling status."),
            ],
            "code-review-low-fast" => vec![
                plain("For a fast, cheap code review, try "),
                self.hi("/code-review low"),
                plain(". It runs the built-in skill at its lightest effort level."),
            ],
            "plugin-disuse-review" => {
                let disused = self.disused_plugins();
                match disused.as_slice() {
                    [] => Vec::new(),
                    [only] => vec![
                        plain("You haven't used the "),
                        (only.clone(), SegStyle::Bold),
                        plain(" plugin lately. Disable it with "),
                        self.hi("/plugin"),
                        plain(" to free up context and speed up startup."),
                    ],
                    many => vec![
                        plain(format!("You have {} plugins you haven't used lately. Disable them with ", many.len())),
                        self.hi("/plugin"),
                        plain(" to free up context and speed up startup."),
                    ],
                }
            }
            "goal-command-nudge" => vec![
                plain("Set an objective with "),
                self.hi("/goal"),
                plain(" \u{2014} Claude keeps working until it's met"),
            ],
            "guest-passes" => vec![
                plain("You have free guest passes to share \u{b7} "),
                ("/passes".to_string(), SegStyle::Suggestion),
            ],
            "feedback-command" => vec![plain("Use /feedback to help us improve!")],
            "team-onboarding-share" => vec![
                plain("Run "),
                self.hi("/team-onboarding"),
                plain(" to turn your Claude usage into an onboarding guide \u{2014} share it with your team in one link"),
            ],
            _ => Vec::new(),
        }
    }
}

const C4E: [&str; 3] = ["c4e-desktop", "c4e-remote-sessions", "c4e-ultrareview"];
const WORKFLOW_SIZE: [&str; 2] = ["workflow-size-prompting", "workflow-size-prompting-ambient"];

fn desktop_upsell(key: &str) -> bool {
    config::growthbook_feature("tengu_desktop_upsell")
        .and_then(|value| value.get(key).and_then(Value::as_bool))
        .unwrap_or(false)
}

fn fullscreen_auto_disabled(global: &Value) -> bool {
    ["fullscreenAutoDisabled", "fullscreenBootStrikes"].iter().any(|key| {
        global
            .get(*key)
            .and_then(|value| value.get("version"))
            .and_then(Value::as_str)
            == Some(config::VERSION)
    })
}

struct CustomTip {
    id: String,
    label: String,
    text: String,
    cooldown: i64,
    priority: i64,
}

const CUSTOM_PREFIX: &str = "custom-tip-";
const ORG_PREFIX: &str = "org-tip:";
const ORG_FILE_PREFIX: &str = "org-tip:file:";

fn sanitize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last_space = false;
    for ch in text.chars() {
        let ch = if matches!(ch, '\t' | '\n' | '\r' | '\u{2028}' | '\u{2029}') { ' ' } else { ch };
        if ch.is_control()
            || matches!(ch, '\u{180e}' | '\u{fe00}'..='\u{fe0f}' | '\u{e0100}'..='\u{e01ef}')
            || is_format_char(ch)
        {
            continue;
        }
        if ch == ' ' {
            if last_space {
                continue;
            }
            last_space = true;
        } else {
            last_space = false;
        }
        out.push(ch);
    }
    out.trim().to_string()
}

fn is_format_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{ad}' | '\u{600}'..='\u{605}' | '\u{61c}' | '\u{6dd}' | '\u{70f}' | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{206f}' | '\u{feff}'
            | '\u{fff9}'..='\u{fffb}'
    )
}

fn warn(message: &str) {
    crate::skills::debug_log_at("WARN", message);
}

fn custom_tips(sources: &[(String, Value)]) -> (Vec<CustomTip>, usize) {
    let trusted: Vec<(&str, &Value)> = sources
        .iter()
        .filter(|(name, _)| matches!(name.as_str(), "policySettings" | "flagSettings" | "userSettings"))
        .filter_map(|(name, value)| value.get("spinnerTipsOverride").map(|o| (name.as_str(), o)))
        .collect();
    let project: Vec<(&str, &Value)> = sources
        .iter()
        .filter(|(name, _)| matches!(name.as_str(), "projectSettings" | "localSettings"))
        .filter_map(|(name, value)| value.get("spinnerTipsOverride").map(|o| (name.as_str(), o)))
        .collect();
    if trusted.is_empty() && project.is_empty() {
        return (Vec::new(), 0);
    }
    let label = trusted
        .iter()
        .find_map(|(_, o)| o.get("label").and_then(Value::as_str))
        .map(|label| {
            let clean: String = sanitize(label).chars().take(40).collect();
            if clean.is_empty() { "Tip".to_string() } else { clean }
        })
        .unwrap_or_else(|| "Tip".to_string());
    let has_file = |o: &Value| o.get("tipsFile").is_some_and(|file| !matches!(file, Value::Null | Value::Bool(false)) && file.as_str() != Some(""));
    let file_owner = trusted.iter().position(|(_, o)| has_file(o));
    let file = file_owner.and_then(|index| {
        let (source, owner) = trusted[index];
        if source == "policySettings" && remote_tips_file() {
            warn("spinnerTipsOverride.tipsFile from remote managed settings is ignored; ship inline tips or install the file path via managed-settings.json");
            return None;
        }
        owner.get("tipsFile").and_then(Value::as_str).and_then(tips_file_path)
    });
    for (source, override_) in &project {
        if has_file(override_) || override_.get("label").is_some() {
            warn(&format!("spinnerTipsOverride.tipsFile/label in {source} are ignored; set them in user or managed settings"));
        }
    }
    let file_entries: Vec<Value> = file.map(|path| read_tips_file(&path)).unwrap_or_default();
    let mut builder = CustomTipBuilder::default();
    let mut counter = 0usize;
    for (index, (_, override_)) in trusted.iter().enumerate() {
        for value in override_.get("tips").and_then(Value::as_array).into_iter().flatten() {
            builder.entry(value, format!("{CUSTOM_PREFIX}{counter}"), &label);
            counter += 1;
        }
        if Some(index) == file_owner {
            for (position, value) in file_entries.iter().enumerate() {
                builder.entry(value, format!("{ORG_FILE_PREFIX}{position}"), &label);
            }
        }
    }
    let trusted_count = builder.tips.len();
    for (source, override_) in project {
        for value in override_.get("tips").and_then(Value::as_array).into_iter().flatten() {
            let id = format!("{CUSTOM_PREFIX}{counter}");
            counter += 1;
            match value.as_str() {
                Some(text) => builder.add(id, text, 0, 0, "Tip"),
                None => warn(&format!(
                    "spinnerTipsOverride: object tip entries in {source} are ignored; only plain strings are read from project settings"
                )),
            }
        }
    }
    (builder.tips, trusted_count)
}

fn remote_tips_file() -> bool {
    crate::managed_settings::remote_doc().is_some_and(|doc| {
        doc.get("spinnerTipsOverride")
            .and_then(|o| o.get("tipsFile"))
            .is_some_and(|file| !matches!(file, Value::Null | Value::Bool(false)) && file.as_str() != Some(""))
    })
}

#[derive(Default)]
struct CustomTipBuilder {
    tips: Vec<CustomTip>,
    seen: HashSet<String>,
}

impl CustomTipBuilder {
    fn add(&mut self, id: String, text: &str, cooldown: i64, priority: i64, label: &str) {
        if self.tips.len() >= 200 {
            return;
        }
        let clean = sanitize(text);
        if clean.is_empty() {
            warn(&format!("spinnerTipsOverride: tip \"{id}\" is empty after sanitizing; dropped"));
            return;
        }
        if clean.encode_utf16().count() > 500 {
            warn(&format!("spinnerTipsOverride: tip \"{id}\" is longer than 500 characters; dropped"));
            return;
        }
        if !self.seen.insert(id.clone()) {
            warn(&format!("spinnerTipsOverride: duplicate tip id \"{id}\"; keeping the first"));
            return;
        }
        self.tips.push(CustomTip { id, label: label.to_string(), text: clean, cooldown, priority });
    }

    fn entry(&mut self, value: &Value, id: String, label: &str) {
        if let Some(text) = value.as_str() {
            self.add(id, text, 0, 0, label);
            return;
        }
        let Some(text) = value.get("text").and_then(Value::as_str) else {
            warn("spinnerTipsOverride: tip object without a \"text\" string; dropped");
            return;
        };
        let Some(given) = value.get("id").and_then(Value::as_str).filter(|id| {
            (1..=64).contains(&id.len())
                && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        }) else {
            warn("spinnerTipsOverride: tip object needs an \"id\" of 1-64 letters, digits, \".\", \"_\" or \"-\"; dropped");
            return;
        };
        let cooldown = value
            .get("cooldownSessions")
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite() && n.fract() == 0.0 && *n >= 0.0)
            .map(|n| n.min(1000.0) as i64)
            .unwrap_or(0);
        let priority = value
            .get("priority")
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite())
            .map(|n| (n.trunc() as i64).clamp(-10, 10))
            .unwrap_or(0);
        self.add(format!("{ORG_PREFIX}{given}"), text, cooldown, priority, label);
    }
}

fn tips_file_path(path: &str) -> Option<PathBuf> {
    if path.is_empty() {
        return None;
    }
    if !crate::platform::is_absolute(path) && path != "~" && !path.starts_with("~/") {
        warn(&format!("spinnerTipsOverride.tipsFile must be an absolute or ~/ path (got \"{path}\"); ignoring it"));
        return None;
    }
    let unc = |path: &str| {
        let bytes = path.as_bytes();
        let slash = |b: u8| b == b'/' || b == b'\\';
        (bytes.len() >= 2 && slash(bytes[0]) && slash(bytes[1]))
            || (bytes.len() >= 4 && slash(bytes[0]) && &bytes[1..3] == b"??" && slash(bytes[3]))
    };
    if unc(path) {
        warn("spinnerTipsOverride.tipsFile must be a local path, not a network (UNC) path; ignoring it");
        return None;
    }
    let trimmed = path.trim();
    let expanded = if trimmed == "~" {
        crate::platform::home_dir()
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        crate::platform::home_dir().map(|home| home.join(rest))
    } else {
        Some(PathBuf::from(trimmed))
    };
    let Some(expanded) = expanded else {
        warn(&format!("spinnerTipsOverride.tipsFile \"{path}\" is not a usable path: no home directory"));
        return None;
    };
    (!unc(&expanded.to_string_lossy())).then_some(expanded)
}

static TIPS_FILES: LazyLock<std::sync::Mutex<std::collections::HashMap<PathBuf, Vec<Value>>>> =
    LazyLock::new(Default::default);

fn read_tips_file(path: &Path) -> Vec<Value> {
    if let Some(entries) = TIPS_FILES.lock().unwrap_or_else(|error| error.into_inner()).get(path) {
        return entries.clone();
    }
    let (entries, transient) = load_tips_file(path);
    if !transient {
        TIPS_FILES.lock().unwrap_or_else(|error| error.into_inner()).insert(path.to_path_buf(), entries.clone());
    }
    entries
}

const TIPS_FILE_LIMIT: u64 = 262_144;

fn load_tips_file(path: &Path) -> (Vec<Value>, bool) {
    use std::io::Read;

    let shown = path.display();
    let failed = |error: std::io::Error, syscall: &str, at: &Path| -> (Vec<Value>, bool) {
        if error.kind() == std::io::ErrorKind::NotFound {
            warn(&format!("spinnerTipsOverride.tipsFile {shown} does not exist; no file tips loaded"));
            return (Vec::new(), false);
        }
        let code = crate::platform::errno(&error);
        if code == Some(libc::ELOOP) || code == Some(libc::EISDIR) {
            warn(&format!("spinnerTipsOverride.tipsFile {shown} is not a regular file; ignoring it"));
            return (Vec::new(), false);
        }
        let message = crate::node_path::node_error(&error, syscall, &at.to_string_lossy());
        warn(&format!("spinnerTipsOverride.tipsFile {shown} could not be read: {message}"));
        let transient = matches!(code, Some(libc::EAGAIN | libc::EBUSY | libc::EINTR | libc::EIO | libc::EMFILE | libc::ENFILE));
        (Vec::new(), transient)
    };
    let real = match crate::platform::canonicalize(path) {
        Ok(real) => real,
        Err(error) => return failed(error, "realpath", path),
    };
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use crate::platform::OpenOptionsExt;
        options.custom_flags(crate::platform::O_NOFOLLOW | crate::platform::O_NONBLOCK);
    }
    let mut file = match options.open(&real) {
        Ok(file) => file,
        Err(error) => return failed(error, "open", &real),
    };
    let meta = match file.metadata() {
        Ok(meta) => meta,
        Err(error) => return failed(error, "fstat", &real),
    };
    if !meta.is_file() {
        warn(&format!("spinnerTipsOverride.tipsFile {shown} is not a regular file; ignoring it"));
        return (Vec::new(), false);
    }
    if meta.len() > TIPS_FILE_LIMIT {
        warn(&format!("spinnerTipsOverride.tipsFile {shown} is larger than {TIPS_FILE_LIMIT} bytes; ignoring it"));
        return (Vec::new(), false);
    }
    let mut bytes = Vec::new();
    if let Err(error) = (&mut file).take(TIPS_FILE_LIMIT + 1).read_to_end(&mut bytes) {
        return failed(error, "read", &real);
    }
    if bytes.len() as u64 > TIPS_FILE_LIMIT {
        return (Vec::new(), false);
    }
    let text = String::from_utf8_lossy(&bytes);
    let body = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let parsed = match serde_json::from_str::<Value>(body) {
        Ok(parsed) => parsed,
        Err(_) => {
            let message = crate::chrome::jsc_json::parse_error(body).unwrap_or_else(|| "JSON Parse error: Unable to parse JSON string".to_string());
            warn(&format!("spinnerTipsOverride.tipsFile {shown} could not be read: {message}"));
            return (Vec::new(), false);
        }
    };
    let entries = match parsed {
        Value::Array(entries) => Some(entries),
        Value::Object(mut map) => match map.remove("tips") {
            Some(Value::Array(entries)) => Some(entries),
            _ => None,
        },
        _ => None,
    };
    let Some(entries) = entries else {
        warn(&format!("spinnerTipsOverride.tipsFile {shown} must be a JSON array of tips (or {{\"tips\": [...]}}); ignoring it"));
        return (Vec::new(), false);
    };
    (entries.into_iter().filter(|entry| entry.is_string() || entry.is_object()).collect(), false)
}

fn exclude_default(sources: &[(String, Value)]) -> bool {
    let trusted: Vec<&Value> = sources
        .iter()
        .filter(|(name, _)| matches!(name.as_str(), "policySettings" | "flagSettings" | "userSettings"))
        .filter_map(|(_, value)| value.get("spinnerTipsOverride"))
        .collect();
    let exclude = trusted.iter().find_map(|o| o.get("excludeDefault")).and_then(Value::as_bool) == Some(true);
    exclude
        && (trusted.iter().any(|o| o.get("tipsFile").and_then(Value::as_str).is_some_and(|s| !s.is_empty()))
            || trusted
                .iter()
                .any(|o| o.get("tips").and_then(Value::as_array).is_some_and(|tips| !tips.is_empty())))
}

struct Candidate {
    id: String,
    priority: i64,
    since: i64,
    label: String,
    segments: Vec<(String, SegStyle)>,
    advertised: Option<&'static str>,
}

pub fn pick(input: &PickInput<'_>) -> Option<ShownTip> {
    let sources = config::settings_sources();
    let disabled = sources
        .iter()
        .rev()
        .find_map(|(_, value)| value.get("spinnerTipsEnabled"))
        .and_then(Value::as_bool)
        == Some(false);
    if disabled {
        return None;
    }
    let global = config::read_global_root();
    let startups = global.get("numStartups").and_then(Value::as_i64).unwrap_or(0);
    let env = Env {
        input,
        global,
        sources,
        startups,
        claude_ai: claude_ai_signed_in(),
        terminal: terminal(),
    };
    let (custom, trusted) = custom_tips(&env.sources);
    let mut candidates: Vec<Candidate> = Vec::new();
    let only_custom = trusted > 0 && exclude_default(&env.sources);
    if !only_custom && crate::commands::builtin_running("cc-plugin-tips") {
        let agnostic_only = !env.first_party();
        for def in REGISTRY {
            if agnostic_only && !def.agnostic {
                continue;
            }
            if def.advertised.is_some_and(|name| !env.command_offered(name)) {
                continue;
            }
            if !env.relevant(def.id) {
                continue;
            }
            let since = env.sessions_since(def.id);
            if since < def.cooldown {
                continue;
            }
            if def.max_lifetime.is_some_and(|max| env.lifetime(def.id) >= max) {
                continue;
            }
            candidates.push(Candidate {
                id: def.id.to_string(),
                priority: def.priority,
                since,
                label: "Tip".into(),
                segments: Vec::new(),
                advertised: def.advertised,
            });
        }
    }
    let allowed = suggestion_marketplaces(&env.sources);
    if !only_custom && !allowed.is_empty() && env.command_offered("plugin") {
        let known = known_marketplaces();
        for tip in market_tips(&allowed, &known, crate::plugin_market::known_catalog, crate::plugin_market::declared_by_policy) {
            let since = env.sessions_since(&tip.id);
            if since < 3 || !env.market_tip_relevant(&tip, &known) {
                continue;
            }
            candidates.push(Candidate {
                id: tip.id.clone(),
                priority: 1,
                since,
                label: "Tip".into(),
                segments: vec![
                    plain(format!("Working with {}? Install the {} plugin: ", tip.topic, tip.name)),
                    env.hi(format!("/plugin install {}", tip.plugin_id())),
                ],
                advertised: Some("plugin"),
            });
        }
    }
    for tip in custom.into_iter().take(if only_custom { trusted } else { usize::MAX }) {
        let since = env.sessions_since(&tip.id);
        if since < tip.cooldown {
            continue;
        }
        candidates.push(Candidate {
            id: tip.id,
            priority: tip.priority,
            since,
            label: tip.label,
            segments: vec![plain(tip.text)],
            advertised: None,
        });
    }
    if candidates.len() > 1 {
        candidates.sort_by(|a, b| b.since.cmp(&a.since).then(b.priority.cmp(&a.priority)));
    }
    let chosen = candidates.into_iter().next()?;
    let segments = if chosen.segments.is_empty() {
        env.content(&chosen.id)
    } else {
        chosen.segments
    };
    if segments.iter().all(|(text, _)| text.is_empty()) {
        return None;
    }
    Some(ShownTip { id: chosen.id, label: chosen.label, segments, advertised: chosen.advertised })
}

const STARTUP_SUGGESTION_MAX: u64 = 2;

pub fn startup_plugin_suggestion(cwd: &Path) -> Option<(ShownTip, String)> {
    let sources = config::settings_sources();
    let disabled = sources.iter().rev().find_map(|(_, value)| value.get("spinnerTipsEnabled")).and_then(Value::as_bool) == Some(false);
    if disabled || exclude_default(&sources) {
        return None;
    }
    let allowed = suggestion_marketplaces(&sources);
    if allowed.is_empty() {
        return None;
    }
    let signals = Signals::default();
    let input = PickInput { cwd, fullscreen: false, signals: &signals };
    let global = config::read_global_root();
    let startups = global.get("numStartups").and_then(Value::as_i64).unwrap_or(0);
    let env = Env { input: &input, global, sources, startups, claude_ai: claude_ai_signed_in(), terminal: terminal() };
    let known = known_marketplaces();
    let mut best: Option<(i64, MarketTip)> = None;
    for tip in market_tips(&allowed, &known, crate::plugin_market::known_catalog, crate::plugin_market::declared_by_policy) {
        let suggested = env
            .global("pluginSuggestionShownCounts")
            .and_then(|counts| counts.get(tip.plugin_id()))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if env.lifetime(&tip.id).max(suggested) >= STARTUP_SUGGESTION_MAX {
            continue;
        }
        let since = env.sessions_since(&tip.id);
        if since < 3 || !env.market_tip_relevant(&tip, &known) {
            continue;
        }
        if best.as_ref().is_none_or(|(longest, _)| since > *longest) {
            best = Some((since, tip));
        }
    }
    let (_, tip) = best?;
    let plugin = tip.plugin_id();
    let segments = vec![
        plain(format!("Working with {}? Install the {} plugin: ", tip.topic, tip.name)),
        env.hi(format!("/plugin install {plugin}")),
    ];
    Some((ShownTip { id: tip.id, label: "Tip".into(), segments, advertised: Some("plugin") }, plugin))
}

pub fn record_shown(tip: &ShownTip) {
    let _ = config::transact_global(|root| {
        let Some(object) = root.as_object_mut() else { return Ok(()) };
        let startups = object.get("numStartups").and_then(Value::as_i64).unwrap_or(0);
        let shown = object
            .get("tipsHistory")
            .and_then(|history| history.get(&tip.id))
            .and_then(Value::as_i64);
        if shown == Some(startups) {
            return Ok(());
        }
        let history = object
            .entry("tipsHistory")
            .or_insert_with(|| Value::Object(serde_json::Map::new()));
        if !history.is_object() {
            *history = Value::Object(serde_json::Map::new());
        }
        if let Some(history) = history.as_object_mut() {
            history.insert(tip.id.clone(), serde_json::json!(startups));
        }
        let counts = object
            .entry("tipLifetimeShownCounts")
            .or_insert_with(|| Value::Object(serde_json::Map::new()));
        if !counts.is_object() {
            *counts = Value::Object(serde_json::Map::new());
        }
        if let Some(counts) = counts.as_object_mut() {
            let next = counts.get(&tip.id).and_then(Value::as_u64).unwrap_or(0) + 1;
            counts.insert(tip.id.clone(), serde_json::json!(next));
        }
        if let Some(command) = tip.advertised {
            let by_command = object
                .entry("tipsHistoryByCommand")
                .or_insert_with(|| Value::Object(serde_json::Map::new()));
            if !by_command.is_object() {
                *by_command = Value::Object(serde_json::Map::new());
            }
            if let Some(by_command) = by_command.as_object_mut() {
                by_command.insert(
                    command.to_string(),
                    serde_json::json!({ "tipId": tip.id, "numStartups": startups }),
                );
            }
        }
        Ok(())
    });
}

const AUTO_COPY_HINT: &str = "auto-copy-config-hint";

pub fn auto_copy_hint_due() -> bool {
    let root = config::read_global_root();
    let startups = root.get("numStartups").and_then(Value::as_i64).unwrap_or(0);
    match root.get("tipsHistory").and_then(|history| history.get(AUTO_COPY_HINT)).and_then(Value::as_f64) {
        Some(shown) if shown != 0.0 => startups - shown as i64 >= 10,
        _ => true,
    }
}

pub fn note_auto_copy_hint() {
    record_shown(&ShownTip { id: AUTO_COPY_HINT.into(), label: String::new(), segments: Vec::new(), advertised: None });
}

#[derive(Debug, Clone, Copy, Default)]
pub struct LineContext {
    enabled: bool,
    btw_unused: bool,
    custom_only: bool,
}

pub fn line_context() -> LineContext {
    let sources = config::settings_sources();
    LineContext {
        enabled: sources
            .iter()
            .rev()
            .find_map(|(_, value)| value.get("spinnerTipsEnabled"))
            .and_then(Value::as_bool)
            != Some(false),
        btw_unused: config::read_global_root()
            .get("btwUseCount")
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
            == 0.0,
        custom_only: exclude_default(&sources),
    }
}

pub fn spinner_line(
    tip: Option<&ShownTip>,
    elapsed_ms: u128,
    context: &LineContext,
    brief: bool,
) -> Option<(String, Vec<(String, SegStyle)>)> {
    if brief && tip.is_some_and(|tip| tip.plain_text() == FOCUS_TIP) {
        return Some((String::new(), vec![plain(FOCUS_ON)]));
    }
    if context.enabled && !context.custom_only {
        if elapsed_ms > 1_800_000 {
            return Some((
                "Tip".into(),
                vec![plain("Use /clear to start fresh when switching topics and free up context")],
            ));
        }
        if elapsed_ms > 30_000 && context.btw_unused {
            return Some((
                "Tip".into(),
                vec![plain("Use /btw to ask a quick side question without interrupting Claude's current work")],
            ));
        }
    }
    let tip = tip?;
    Some((tip.label.clone(), tip.segments.clone()))
}

pub fn link_id(url: &str) -> Option<u16> {
    match url {
        "https://clau.de/enterprise" => Some(4),
        "https://clau.de/desktop-3p" => Some(5),
        u if u.starts_with("https://claude.ai/design?") => Some(6),
        _ => None,
    }
}

pub fn wrap_segments(segments: &[(String, SegStyle)], width: usize) -> Vec<Vec<(String, SegStyle)>> {
    use bun_width::CharWidth;
    fn push_char(line: &mut Vec<(String, SegStyle)>, ch: char, style: &SegStyle) {
        match line.last_mut() {
            Some((text, last)) if last == style => text.push(ch),
            _ => line.push((ch.to_string(), style.clone())),
        }
    }
    let width = width.max(1);
    let mut lines: Vec<Vec<(String, SegStyle)>> = vec![Vec::new()];
    let mut used = 0usize;
    // Words carry their per-character styles so a highlight inside a word
    // survives a break.
    let mut word: Vec<(char, SegStyle)> = Vec::new();
    let flush = |word: &mut Vec<(char, SegStyle)>, lines: &mut Vec<Vec<(String, SegStyle)>>, used: &mut usize| {
        if word.is_empty() {
            return;
        }
        let word_width: usize = word.iter().map(|(ch, _)| ch.width().unwrap_or(0)).sum();
        if *used > 0 && *used + 1 + word_width > width {
            lines.push(Vec::new());
            *used = 0;
        } else if *used > 0 {
            let line = lines.last_mut().expect("a line");
            let before = line.last().map(|(_, style)| style.clone()).unwrap_or(SegStyle::Plain);
            let style = if before == word[0].1 { before } else { SegStyle::Plain };
            push_char(line, ' ', &style);
            *used += 1;
        }
        for (ch, style) in word.drain(..) {
            let cell = ch.width().unwrap_or(0);
            if *used + cell > width && *used > 0 {
                lines.push(Vec::new());
                *used = 0;
            }
            push_char(lines.last_mut().expect("a line"), ch, &style);
            *used += cell;
        }
    };
    for (text, style) in segments {
        for ch in text.chars() {
            match ch {
                ' ' => flush(&mut word, &mut lines, &mut used),
                '\n' => {
                    flush(&mut word, &mut lines, &mut used);
                    lines.push(Vec::new());
                    used = 0;
                }
                _ => word.push((ch, style.clone())),
            }
        }
    }
    flush(&mut word, &mut lines, &mut used);
    lines
}

pub fn record_plan_mode_use() {
    let now = now_ms();
    let _ = config::transact_global(|root| {
        if let Some(object) = root.as_object_mut() {
            let recent = object
                .get("lastPlanModeUse")
                .and_then(Value::as_i64)
                .is_some_and(|at| now - at < 86_400_000);
            if !recent {
                object.insert("lastPlanModeUse".into(), serde_json::json!(now));
            }
        }
        Ok(())
    });
}

pub fn record_prompt_queue_use() {
    let _ = config::transact_global(|root| {
        if let Some(object) = root.as_object_mut() {
            let next = object.get("promptQueueUseCount").and_then(Value::as_u64).unwrap_or(0) + 1;
            object.insert("promptQueueUseCount".into(), serde_json::json!(next));
        }
        Ok(())
    });
}

pub(crate) fn model_setting(choice: Option<&str>) -> Option<String> {
    choice
        .map(str::to_string)
        .or_else(|| crate::runtime_env::var("ANTHROPIC_MODEL").ok())
        .filter(|value| !value.is_empty())
        .or_else(|| config::setting_by_source("model").last().and_then(|(_, value)| value.as_str().map(str::to_string)))
        .filter(|value| !value.is_empty())
}

fn one_m_upgrade(setting: Option<&str>) -> Option<(&'static str, &'static str)> {
    let (family, alias, name) = match setting? {
        "opus" => ("opus", "opus[1m]", "Opus 1M"),
        "sonnet" => ("sonnet", "sonnet[1m]", "Sonnet 1M"),
        _ => return None,
    };
    (crate::model::access::one_m_billable() && !crate::model::access::native_1m(&crate::model::family_default(family))).then_some((alias, name))
}

pub(crate) fn one_m_warning(setting: Option<&str>) -> Option<String> {
    one_m_upgrade(setting).map(|(alias, _)| format!("/model {alias}"))
}

pub(crate) fn one_m_tip(setting: Option<&str>) -> Option<String> {
    one_m_upgrade(setting).map(|(_, name)| format!("Tip: You have access to {name} with 5x more context"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_collapses_and_strips() {
        assert_eq!(sanitize("  a\tb\n\nc  \u{200b}d "), "a b c d");
    }

    #[test]
    fn tips_file_reads_arrays_and_tips_objects_only() {
        let dir = std::env::temp_dir().join(format!("tips-file-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let array = dir.join("array.json");
        std::fs::write(&array, "\u{feff}[\"one\", 2, {\"id\": \"a\", \"text\": \"t\"}, [3]]").unwrap();
        assert_eq!(load_tips_file(&array), (vec![serde_json::json!("one"), serde_json::json!({"id": "a", "text": "t"})], false));
        let wrapped = dir.join("wrapped.json");
        std::fs::write(&wrapped, "{\"tips\": [\"x\"]}").unwrap();
        assert_eq!(load_tips_file(&wrapped).0, vec![serde_json::json!("x")]);
        let shape = dir.join("shape.json");
        std::fs::write(&shape, "{\"tip\": [\"x\"]}").unwrap();
        assert_eq!(load_tips_file(&shape), (Vec::new(), false));
        assert_eq!(load_tips_file(&dir.join("missing.json")), (Vec::new(), false));
        assert_eq!(load_tips_file(&dir), (Vec::new(), false), "a folder is not a regular file");
        assert!(tips_file_path("rel/tips.json").is_none());
        assert!(tips_file_path("//server/share/tips.json").is_none());
        assert_eq!(tips_file_path("/etc/tips.json"), Some(PathBuf::from("/etc/tips.json")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn signals_record_command_words_hosts_and_reads() {
        let mut signals = Signals::default();
        signals.observe("Bash", &serde_json::json!({"command": "FOO=1 /usr/bin/vite --port 3"}));
        signals.observe("Bash", &serde_json::json!({"command": "sudo stripe listen --forward-to https://User@API.Stripe.com:443/hooks"}));
        signals.observe("PowerShell", &serde_json::json!({"command": "terraform plan; curl http://example.org/x?y"}));
        signals.observe("Read", &serde_json::json!({"file_path": "/p/index.html"}));
        let tools: std::collections::BTreeSet<&str> = signals.bash_tools.iter().map(String::as_str).collect();
        assert_eq!(tools, ["/usr/bin/vite", "stripe", "terraform"].into());
        let hosts: std::collections::BTreeSet<&str> = signals.bash_hosts.iter().map(String::as_str).collect();
        assert_eq!(hosts, ["api.stripe.com", "example.org"].into());
        assert_eq!(signals.files_read, vec!["/p/index.html".to_string()]);
        assert!(signals.tools_used.contains("Read"));
    }

    #[test]
    fn marketplace_tips_come_from_allowed_declared_marketplaces() {
        let sources = vec![("policySettings".to_string(), serde_json::json!({"pluginSuggestionMarketplaces": ["acme", "acme", "stray", OFFICIAL_MARKETPLACE, "unregistered"]}))];
        let allowed = suggestion_marketplaces(&sources);
        assert_eq!(allowed, ["acme", "stray", OFFICIAL_MARKETPLACE, "unregistered"]);
        assert!(suggestion_marketplaces(&[("userSettings".to_string(), serde_json::json!({"pluginSuggestionMarketplaces": ["acme"]}))]).is_empty());
        let known = serde_json::json!({
            "acme": {"source": {"source": "github", "repo": "acme/plugins"}},
            "stray": {"source": {"source": "github", "repo": "stray/plugins"}},
            OFFICIAL_MARKETPLACE: {"source": {"source": "github", "repo": "anthropics/claude-plugins-official"}},
        });
        let signals = serde_json::json!({"signals": {"cli": ["stripe"]}});
        let catalog = |entry: &Value| -> Option<Value> {
            Some(match entry["source"]["repo"].as_str()? {
                "acme/plugins" => serde_json::json!({"plugins": [
                    {"name": "stripe-tools", "relevance": signals},
                    {"name": "plain"},
                    {"name": "billing", "relevance": {"topic": "payments", "signals": {"hosts": ["API.Stripe.com"]}}},
                    {"name": "broken", "relevance": {"signals": {"manifestDeps": [{"file": "(", "pattern": "x"}]}}},
                ]}),
                "stray/plugins" => serde_json::json!({"plugins": [{"name": "stray", "relevance": signals}]}),
                _ => serde_json::json!({"plugins": [{"name": "frontend-design", "relevance": signals}, {"name": "terraform", "relevance": signals}]}),
            })
        };
        let tips = market_tips(&allowed, &known, catalog, |market, _| market == "acme");
        let shown: Vec<(&str, &str, &str)> = tips.iter().map(|tip| (tip.id.as_str(), tip.topic.as_str(), tip.market.as_str())).collect();
        assert_eq!(shown, [
            ("marketplace-plugin:stripe-tools@acme", "Stripe-Tools", "acme"),
            ("marketplace-plugin:billing@acme", "payments", "acme"),
            ("marketplace-plugin:terraform", "Terraform", OFFICIAL_MARKETPLACE),
        ]);
        assert_eq!(tips[1].relevance.hosts, ["api.stripe.com"]);
        assert_eq!(tips[2].plugin_id(), format!("terraform@{OFFICIAL_MARKETPLACE}"));
    }

    #[test]
    fn relevance_signals_match_what_the_session_did() {
        let compile = |signals: Value| Relevance::compile("p", Some(&serde_json::json!({"signals": signals}))).expect("signals");
        assert!(Relevance::compile("p", Some(&serde_json::json!({"signals": {}}))).is_none());
        let mut signals = Signals::default();
        let anywhere = |_: &str| true;
        let cli = compile(serde_json::json!({"cli": ["stripe"]}));
        assert!(!cli.matched(&signals, Path::new("/"), anywhere));
        signals.observe("Bash", &serde_json::json!({"command": "stripe listen"}));
        assert!(cli.matched(&signals, Path::new("/"), anywhere));
        assert!(!compile(serde_json::json!({"cli": ["listen"]})).matched(&signals, Path::new("/"), anywhere));
        signals.observe("Bash", &serde_json::json!({"command": "curl https://api.stripe.com/v1"}));
        assert!(compile(serde_json::json!({"hosts": ["API.stripe.com"]})).matched(&signals, Path::new("/"), anywhere));

        let root = std::env::temp_dir().join(format!("tips-relevance-{}", uuid::Uuid::new_v4()));
        let engine = root.join("Engine/Source/Runtime/Renderer");
        std::fs::create_dir_all(&engine).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let cwd_signal = compile(serde_json::json!({"cwd": ["engine/source/**"]}));
        assert!(cwd_signal.matched(&Signals::default(), &engine, anywhere));
        assert!(!cwd_signal.matched(&Signals::default(), &root, anywhere));

        let manifest = root.join("package.json");
        std::fs::write(&manifest, r#"{"dependencies": {"stripe": "^14"}}"#).unwrap();
        let mut reads = Signals::default();
        reads.observe("Read", &serde_json::json!({"file_path": manifest.to_string_lossy()}));
        reads.observe("Read", &serde_json::json!({"file_path": root.join("main.tf").to_string_lossy()}));
        assert!(compile(serde_json::json!({"filesRead": ["**/*.TF"]})).matched(&reads, Path::new("/"), anywhere));
        assert!(!compile(serde_json::json!({"filesRead": ["*.tf"]})).matched(&reads, Path::new("/"), anywhere));
        let deps = compile(serde_json::json!({"manifestDeps": [{"file": "PACKAGE\\.json$", "pattern": "\"stripe\""}]}));
        assert!(deps.matched(&reads, Path::new("/"), anywhere));
        assert!(!deps.matched(&reads, Path::new("/"), |path: &str| !path.ends_with("package.json")));
        assert!(!compile(serde_json::json!({"manifestDeps": [{"file": "package\\.json$", "pattern": "\"react\""}]})).matched(&reads, Path::new("/"), anywhere));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn explanation_requests_follow_the_first_sentence() {
        let mut signals = Signals::default();
        for prompt in [
            "Please, explain this function.",
            "Why does the build fail? Fix it.",
            "<ide_selection>x</ide_selection>What\u{2019}s this",
            "I don't get why it loops",
        ] {
            signals.observe_prompt(prompt);
        }
        assert_eq!(signals.explanation_requests, 4);
        for prompt in ["fix the bug. explain later", "why do you ask", "why does it still fail", "what do we do"] {
            signals.observe_prompt(prompt);
        }
        assert_eq!(signals.explanation_requests, 4);
    }

    #[test]
    fn ide_tags_are_stripped_as_the_reference_strips_them() {
        // `.replace(/<(ide_opened_file|ide_selection)(?:\s[^>]*)?>[\s\S]*?<\/\1>\n?/g, "")` under Bun.
        for (prompt, stripped) in [
            ("<ide_opened_file>a</ide_opened_file>\nrest", "rest"),
            ("<ide_selection path=\"x\">sel\nmore</ide_selection>rest", "rest"),
            ("<ide_selection>a</ide_opened_file>rest", "<ide_selection>a</ide_opened_file>rest"),
            ("<ide_opened_file>a", "<ide_opened_file>a"),
            ("<ide_selection>a</ide_selection>b</ide_selection>", "b</ide_selection>"),
            ("<ide_opened_file x>1</ide_opened_file>\n\n<ide_selection>2</ide_selection>\nq", "\nq"),
            ("<ide_selectionx>a</ide_selection>", "<ide_selectionx>a</ide_selection>"),
            ("<ide_opened_file><ide_selection>a</ide_selection></ide_opened_file>z", "z"),
            ("<ide_opened_file>x<ide_selection>a</ide_selection>y", "<ide_opened_file>xy"),
            ("<ide_selection\n a=b>c</ide_selection>", ""),
            ("<ide_selection >c</ide_selection>\n\n", "\n"),
            ("<ide_opened_file a>b>c</ide_opened_file>d", "d"),
        ] {
            assert_eq!(strip_ide_tags(prompt), stripped, "{prompt:?}");
        }
    }

    #[test]
    fn ide_tags_strip_like_the_back_reference_pattern() {
        let old = fancy_regex::Regex::new(r"<(ide_opened_file|ide_selection)(?:\s[^>]*)?>[\s\S]*?</\1>\n?").unwrap();
        const PIECES: [&str; 12] = [
            "<ide_opened_file", "<ide_selection", "</ide_opened_file>", "</ide_selection>", ">", " a=b", "\n", "x", "<", "/", "\u{e9}", " ",
        ];
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        for _ in 0..20_000 {
            let mut prompt = String::new();
            for _ in 0..(seed % 14) {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                prompt.push_str(PIECES[(seed % PIECES.len() as u64) as usize]);
            }
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            assert_eq!(strip_ide_tags(&prompt), old.replace_all(&prompt, ""), "{prompt:?}");
        }
    }

    #[test]
    fn a_megabyte_prompt_is_observed_without_a_panic() {
        let mut signals = Signals::default();
        signals.observe_prompt(&"a".repeat(1_000_000));
        signals.observe_prompt(&format!("<ide_selection>{}</ide_selection>\nexplain this.", "b".repeat(1_000_000)));
        signals.observe_prompt(&format!("<ide_opened_file>{}", "c ".repeat(500_000)));
        assert_eq!(signals.explanation_requests, 1);
    }

    #[test]
    fn multi_session_tips_use_the_current_copy() {
        let signals = Signals::default();
        let input = PickInput { cwd: Path::new("/"), fullscreen: false, signals: &signals };
        let env = Env { input: &input, global: Value::Null, sources: Vec::new(), startups: 0, claude_ai: false, terminal: None };
        let text = |id: &str| env.content(id).into_iter().map(|(text, _)| text).collect::<String>();
        assert_eq!(text("color-when-multi-clauding"), "Use /color and /rename to tell your sessions apart");
        assert_eq!(text("agents-view-multiclauding"), "Press \u{2190} on an empty prompt to see all your sessions");
        assert_eq!(env.content("agents-view-multiclauding")[1], ("\u{2190}".to_string(), SegStyle::Suggestion));
    }
}
