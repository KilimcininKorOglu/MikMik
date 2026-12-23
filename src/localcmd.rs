use serde_json::{json, Value};

use crate::tools::Runtime;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Stdout,
    Stderr,
}

impl Stream {
    pub fn tag(self) -> &'static str {
        match self {
            Stream::Stdout => "local-command-stdout",
            Stream::Stderr => "local-command-stderr",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Records {
    Unavailable,
    Command,
    None,
    UserOutput,
}

#[derive(Clone)]
pub struct LocalTurn {
    pub text: String,
    pub record_text: String,
    pub result_text: String,
    pub stream: Stream,
    pub id: Option<String>,
    pub run: Option<(String, String)>,
    pub run_form: Option<&'static str>,
    pub request_route: Option<(String, String)>,
    pub outcome: Option<Value>,
    pub prompt_failed: bool,
    pub title: Option<String>,
    pub reset: bool,
    pub reset_session_id: Option<String>,
    pub assistant: bool,
    pub user_lines: Vec<String>,
    pub records: Records,
    pub last_prompt: Option<String>,
    pub command_user_uuid: Option<String>,
    pub source_uuid: Option<String>,
    pub agent_color: Option<String>,
    pub context_usage: Option<Value>,
    pub query: Option<String>,
    pub prompt_id: Option<String>,
    pub parent: Option<String>,
    pub events: Vec<Value>,
    pub model: Option<String>,
    pub attachments: Vec<Value>,
    pub sent_line: Option<(String, Option<String>)>,
}

impl LocalTurn {
    fn new(text: impl Into<String>) -> LocalTurn {
        let text = text.into();
        LocalTurn {
            record_text: text.clone(),
            result_text: text.clone(),
            text,
            stream: Stream::Stdout,
            id: None,
            run: None,
            run_form: None,
            request_route: None,
            outcome: None,
            prompt_failed: false,
            title: None,
            reset: false,
            reset_session_id: None,
            assistant: true,
            user_lines: Vec::new(),
            records: Records::Command,
            last_prompt: Some(String::new()),
            command_user_uuid: None,
            source_uuid: None,
            agent_color: None,
            context_usage: None,
            query: None,
            prompt_id: None,
            parent: None,
            events: Vec::new(),
            model: None,
            attachments: Vec::new(),
            sent_line: None,
        }
    }

    pub fn user_restricted_skill(message: &str, prompt: &str) -> LocalTurn {
        let mut turn = LocalTurn::new(message).id("custom");
        turn.last_prompt = Some(prompt.to_string());
        turn.user_lines = vec![prompt.to_string()];
        turn
    }

    pub fn bridge_refusal(line: &str, sent_uuid: Option<String>, answer: &str) -> LocalTurn {
        let mut turn = LocalTurn::new(answer);
        turn.last_prompt = Some(line.to_string());
        turn.sent_line = Some((line.to_string(), sent_uuid));
        turn
    }

    pub fn forked_command(text: String, failed: bool, prompt: &str, local: &str) -> LocalTurn {
        let mut turn = LocalTurn::new(text).id(local);
        if failed {
            turn.stream = Stream::Stderr;
        }
        turn.last_prompt = Some(prompt.to_string());
        turn.user_lines = vec![prompt.to_string()];
        turn
    }

    fn id(mut self, id: &str) -> LocalTurn {
        self.id = Some(id.to_string());
        self
    }

    fn run(mut self, command: &str, args: &str) -> LocalTurn {
        self.run = Some((command.to_string(), args.to_string()));
        self.records = Records::Command;
        self
    }

    pub fn hook_ending(text: &str, event: Value) -> LocalTurn {
        let mut turn = LocalTurn::new(text);
        turn.assistant = false;
        turn.stream = Stream::Stderr;
        turn.events = vec![event];
        turn
    }

    pub(crate) fn compact_failure(&mut self, reason: &str) {
        let text = crate::compact::skipped_text(reason).unwrap_or_else(|| crate::compact::failure_text(reason));
        if reason.starts_with("skipped: ") {
            self.text = text.clone();
            self.record_text = text;
            return;
        }
        self.outcome = None;
        self.stream = Stream::Stdout;
        self.text = match reason {
            "aborted" => {
                self.run = None;
                text
            }
            "too_few_groups" => text,
            _ => {
                self.stream = Stream::Stderr;
                self.outcome = Some(json!({"kind": "failed"}));
                if matches!(reason, "exhausted" | "media_unstrippable") { text } else { format!("Error: {text}") }
            }
        };
        self.record_text = self.text.clone();
        self.result_text = if reason == "aborted" { String::new() } else { self.text.clone() };
    }

    pub fn not_cleared(&mut self, reason: &str) {
        let text = format!("Not cleared \u{b7} {reason}");
        self.reset = false;
        self.assistant = true;
        self.record_text = text.clone();
        self.result_text = text.clone();
        self.text = text;
    }
}

pub fn skill_local_command(name: &str, source: crate::skills::SkillSource, plugin_repository: Option<&str>) -> String {
    let official = source == crate::skills::SkillSource::Plugin
        && plugin_repository.and_then(|repository| repository.rsplit_once('@')).is_some_and(|(_, market)| {
            crate::plugin_market::RESERVED_MARKETPLACES[..14].iter().any(|reserved| reserved.eq_ignore_ascii_case(market))
        });
    let raw = if official || source == crate::skills::SkillSource::Bundled { name } else { "custom" };
    let mut name = String::new();
    for ch in raw.to_lowercase().chars() {
        if ch.is_ascii_lowercase() {
            name.push(ch);
        } else if !name.ends_with('_') {
            name.push('_');
        }
    }
    let name: String = name.trim_matches('_').chars().take(64).collect();
    let name = name.trim_end_matches('_');
    if name.is_empty() { "custom".to_string() } else { name.to_string() }
}

fn unavailable(typed: &str) -> LocalTurn {
    refusal(format!("{typed} isn't available in this environment."))
}

fn refusal(text: String) -> LocalTurn {
    let mut turn = LocalTurn::new(text);
    turn.outcome = Some(json!({ "kind": "unavailable_headless" }));
    turn.records = Records::Unavailable;
    turn.user_lines.clear();
    turn.last_prompt = Some(String::new());
    turn
}

fn ship_refusal(typed: &str, cwd: &std::path::Path) -> Option<String> {
    if !matches!(typed, "ship" | "ship-local" | "steward" | "ship:steward") {
        return None;
    }
    let flag = |name: &str| crate::env_registry::env_bool(name);
    let entrypoint = crate::tools::ask_schema::entrypoint();
    if flag("CLAUDE_CODE_REMOTE")
        || entrypoint == "local-agent"
        || crate::skills::bundled_disabled(&crate::config::skills_settings(cwd))
        || crate::config::growthbook_feature("tengu_ancient_backus") != Some(Value::Bool(true))
    {
        return None;
    }
    let desktop_host = flag("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST") && entrypoint == "claude-desktop-3p";
    let switch = if flag("CLAUDE_CODE_DISABLE_SHIP") {
        Some("CLAUDE_CODE_DISABLE_SHIP")
    } else if desktop_host && flag("CLAUDE_CODE_DISABLE_DESKTOP_SHIP") {
        Some("CLAUDE_CODE_DISABLE_DESKTOP_SHIP")
    } else {
        None
    };
    if let Some(switch) = switch {
        return Some(format!("Nothing started. MikMik's built-in /{typed} is turned off while {switch} is set."));
    }
    let terminal = crate::transcript::interactive()
        || (entrypoint == "claude-vscode" && !flag("CLAUDECODE"));
    (!terminal).then(|| format!("Nothing started. MikMik's built-in /{typed} doesn't start in this kind of session. Run mikmik in a terminal, and type it there."))
}

pub fn disabled_slash(typed: &str) -> Option<LocalTurn> {
    crate::commands::builtin_command(typed).then(|| unavailable(&format!("/{typed}")))
}

pub fn compacted(args: &str) -> LocalTurn {
    let mut turn = LocalTurn::new("Compacted ").id("compact");
    turn.result_text = String::new();
    turn.assistant = false;
    turn.records = Records::UserOutput;
    turn.last_prompt = None;
    turn.user_lines = vec![command_line("compact", args)];
    turn
}

#[test]
fn compact_errors_reach_the_print_result_but_cancellation_stays_silent() {
    let mut turn = compacted("");
    turn.compact_failure("connection reset");
    assert!(turn.result_text.contains("connection reset"));
    assert!(turn.stream == Stream::Stderr);
    assert_eq!(turn.outcome.unwrap()["kind"], "failed");
    let mut cancelled = compacted("");
    cancelled.compact_failure("aborted");
    assert!(cancelled.result_text.is_empty() && cancelled.outcome.is_none());
}

pub fn prompt_error(typed: &str, args: &str, message: &str) -> LocalTurn {
    let mut turn = LocalTurn::new(message).id("custom").run(typed, args);
    turn.stream = Stream::Stderr;
    turn.prompt_failed = true;
    turn.outcome = Some(if message.starts_with("Shell command failed for pattern ") {
        json!({ "kind": "failed", "shell_line_end": "failed" })
    } else {
        json!({ "kind": "failed" })
    });
    turn
}

const CONFIG_USAGE: &str = "Usage: /config key=value [key=value ...]\n  autoCompact=true|false\n  autoConnectIde=true|false\n  autoScroll=true|false\n  checkpoints=true|false\n  copyFullResponse=true|false\n  copyOnSelect=true|false\n  defaultToAgentsView=true|false\n  editor=normal|vim\n  externalEditorContext=true|false\n  gitignore=true|false\n  idleCompaction=true|false\n  language=<value>\n  leftArrowOpensAgents=true|false\n  model=default|sonnet|opus|haiku|fable|best|sonnet[1m]|opus[1m]|fable[1m]|opusplan|fableplan|fablesonnet\n  notifChannel=auto|iterm2|terminal_bell|iterm2_with_bell|kitty|ghostty|notifications_disabled\n  outputStyle=default|Proactive|Concise|Explanatory|Learning\n  permissionMode=default|plan|acceptEdits|auto|dontAsk\n  prStatus=true|false\n  progressBar=true|false\n  promptSuggestionEnabled=true|false\n  recap=true|false\n  reduceMotion=true|false\n  switchModelsOnFlag=Switch automatically|Ask each time\n  theme=auto|dark|light|light-daltonized|dark-daltonized|light-ansi|dark-ansi\n  thinking=true|false\n  timeFormat=auto|12-hour|24-hour|24-hour-utc\n  tips=true|false\n  turnDuration=true|false\n  useAutoModeDuringPlan=true|false\n  verbose=true|false\n  workflowKeywordTriggerEnabled=true|false\n  workflowSizeGuideline=unrestricted|small|medium|large\n  workflows=true|false\n  worktreeBaseRef=fresh|head";

pub(crate) fn agents_text() -> String {
    let root = crate::runtime_env::var("CLAUDE_CONFIG_DIR").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "~/.claude".into());
    format!("The /agents wizard has been removed.\n\nAsk MikMik to create or update subagents for you (e.g. \"create a code-reviewer subagent that ...\"),\nor edit the files directly:\n  \u{2022} .claude/agents/       (this project)\n  \u{2022} {}/agents/     (all projects)\n\nDocs: https://code.claude.com/docs/en/sub-agents", root.trim_end_matches('/'))
}

const MCP_NONE: &str = "No MCP servers are configured. Add one with `mikmik mcp add`.\nUsage: /mcp [reconnect|enable|disable [<server>|all]]. With no server name, applies to all.";

const STYLES: [(&str, &str); 5] = [
    (
        "Proactive",
        "MikMik executes immediately, minimizes interruptions, and prefers action over planning",
    ),
    (
        "Concise",
        "MikMik responds tersely, leading with results and skipping preamble and narration",
    ),
    (
        "Explanatory",
        "MikMik explains its implementation choices and codebase patterns",
    ),
    (
        "Learning",
        "MikMik pauses and asks you to write small pieces of code for hands-on practice",
    ),
    ("default", ""),
];

fn asks_for_listing(args: &str) -> bool {
    const WORDS: [&str; 16] = [
        "help", "-h", "--help", "list", "show", "display", "current", "view", "get", "check",
        "describe", "print", "version", "about", "status", "?",
    ];
    let args = args.trim().to_lowercase();
    args.is_empty() || WORDS.contains(&args.as_str())
}

fn model_label(model: &str, is_default: bool) -> String {
    let display = crate::model::display(model).unwrap_or_else(|| model.to_string());
    if is_default {
        format!("{display} (default)")
    } else {
        display
    }
}

fn duration_text(ms: u128) -> String {
    if ms < 60_000 {
        return format!("{}s", ms / 1000);
    }
    let (mut days, mut hours, mut minutes) = (ms / 86_400_000, ms % 86_400_000 / 3_600_000, ms % 3_600_000 / 60_000);
    let mut seconds = (ms % 60_000 + 500) / 1000;
    if seconds == 60 {
        seconds = 0;
        minutes += 1;
    }
    if minutes == 60 {
        minutes = 0;
        hours += 1;
    }
    if hours == 24 {
        hours = 0;
        days += 1;
    }
    if days > 0 {
        format!("{days}d {hours}h {minutes}m")
    } else if hours > 0 {
        format!("{hours}h {minutes}m {seconds}s")
    } else {
        format!("{minutes}m {seconds}s")
    }
}

fn rate_limit_lines(body: &Value, subscription: Option<&str>) -> Option<String> {
    use crate::tui::usage_tab;
    let sonnet = matches!(subscription, None | Some("max" | "team"));
    let mut windows: Vec<(String, Option<Value>, Option<&str>)> = vec![
        ("Current session".into(), body.get("five_hour").cloned(), Some("session")),
        ("Current week (all models)".into(), body.get("seven_day").cloned(), Some("week")),
    ];
    if sonnet {
        windows.push(("Current week (Sonnet only)".into(), body.get("seven_day_sonnet").cloned(), None));
    }
    for (title, _, limit) in usage_tab::model_weeks(body.get("limits"), &usage_tab::overage_included_models()) {
        windows.push((title, Some(limit), None));
    }
    let lines: Vec<String> = windows
        .into_iter()
        .filter_map(|(title, limit, window)| {
            let limit = limit.filter(|limit| limit.is_object())?;
            let utilization = limit.get("utilization").and_then(Value::as_f64)?;
            let resets_at = limit.get("resets_at").and_then(Value::as_str);
            let resets = resets_at
                .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
                .and_then(|at| crate::quota_state::reset_time((at.timestamp_millis() / 1000) as f64, true, true, true))
                .map(|at| format!(" \u{b7} resets {at}"))
                .unwrap_or_default();
            let elapsed = window
                .and_then(|window| usage_tab::elapsed_mark(window, resets_at))
                .map(|(_, label)| format!(" \u{b7} {label}"))
                .unwrap_or_default();
            let used = usage_tab::used_text(utilization, limit.get("utilization_precise").and_then(Value::as_f64));
            Some(format!("{title}: {used}{elapsed}{resets}"))
        })
        .collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

enum Contributions {
    Scanned(crate::usage_limits::contributing::Scan),
    Denied(String),
    Nothing,
}

fn subscriber_usage_text(using_overage: bool, usage: Option<&Value>, subscription: Option<&str>, contributions: &Contributions) -> String {
    let mut text = if using_overage {
        "You are currently using your overages to power your MikMik usage. We will automatically switch you back to your subscription rate limits when they reset".to_string()
    } else {
        "You are currently using your subscription to power your MikMik usage".to_string()
    };
    if let Some(lines) = usage.and_then(|body| rate_limit_lines(body, subscription)).or_else(crate::cloud_notices::plan_usage_elsewhere) {
        text.push_str("\n\n");
        text.push_str(&lines);
    }
    match contributions {
        Contributions::Scanned(scan) => {
            if let Some(found) = crate::usage_limits::contributing::headless_text(scan, true) {
                text.push_str("\n\n");
                text.push_str(&found);
            }
        }
        Contributions::Denied(reason) => {
            text.push_str("\n\nWhat's contributing to your usage?\n");
            text.push_str(reason);
        }
        Contributions::Nothing => {}
    }
    text
}

fn subscriber_usage_read() -> Option<Value> {
    let handle = tokio::runtime::Handle::try_current().ok()?;
    if handle.runtime_flavor() != tokio::runtime::RuntimeFlavor::MultiThread {
        return None;
    }
    let read = tokio::task::block_in_place(|| handle.block_on(crate::usage_limits::last_known::read()));
    crate::usage_limits::last_known::utilization(&read).cloned()
}

pub(crate) fn usage_text(rt: &Runtime) -> String {
    if crate::usage_limits::subscriber()
        && (crate::usage_limits::plan().is_some() || crate::usage_limits::profile_scope())
        && !crate::usage_limits::usage_based()
    {
        let usage = if crate::usage_limits::profile_scope() { subscriber_usage_read() } else { None };
        let plan = crate::usage_limits::plan();
        let contributions = if crate::transcript::interactive() {
            Contributions::Nothing
        } else {
            match crate::tui::usage_tab::scan_denial() {
                Some(reason) => Contributions::Denied(reason),
                None => Contributions::Scanned(crate::usage_limits::contributing::scan()),
            }
        };
        return subscriber_usage_text(crate::quota_state::current().is_using_overage, usage.as_ref(), plan.as_deref(), &contributions);
    }
    let mut out = cost_text(rt);
    if crate::gateway_signin::provider_is_gateway() {
        out.push_str(&gateway_spend_text());
    }
    out
}

fn gateway_spend_text() -> String {
    let spend = tokio::runtime::Handle::try_current()
        .ok()
        .filter(|handle| handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
        .and_then(|handle| tokio::task::block_in_place(|| handle.block_on(crate::gateway_signin::usage::read())));
    let reset = |seconds: f64| crate::quota_state::reset_time(seconds, true, true, true).unwrap_or_default();
    if let Some(spend) = spend {
        let resets_at = match &spend {
            crate::gateway_signin::usage::Spend::Limited { resets_at, .. } => resets_at.as_deref(),
            crate::gateway_signin::usage::Spend::Unlimited { .. } => None,
        };
        let reset_text = resets_at.and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok()).map(|at| reset(at.timestamp_millis() as f64 / 1000.0)).filter(|text| !text.is_empty());
        return crate::gateway_signin::usage::usage_paragraph(&spend, reset_text.as_deref());
    }
    match crate::quota_state::raw_windows().into_iter().find(|(window, ..)| *window == "overage") {
        Some((_, utilization, resets_at)) => format!("\n\nSpend limit: {}% used \u{b7} resets {}", (utilization * 100.0).round() as i64, reset(resets_at)),
        None => String::new(),
    }
}

fn cost_text(rt: &Runtime) -> String {
    let cost = *rt.total_cost.lock().unwrap();
    let mut usage = crate::transcript::ModelUsage::default();
    let per_model = rt.session_usage.lock().map(|m| m.clone()).unwrap_or_default();
    for entry in per_model.values() {
        usage.input_tokens += entry.input_tokens;
        usage.output_tokens += entry.output_tokens;
        usage.cache_read_input_tokens += entry.cache_read_input_tokens;
        usage.cache_creation_input_tokens += entry.cache_creation_input_tokens;
    }
    let (api_ms, wall_ms, model_calls) = rt
        .session
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|s| (s.record.api_ms, s.record.started_ms, s.record.model_call_cost)))
        .unwrap_or((0, 0, 0.0));
    let wall = crate::transcript::now_millis().saturating_sub(wall_ms);
    let model_calls = if model_calls > 0.0 {
        format!("Mods' model calls:     {} of the total\n", crate::tui::panel::dollars(model_calls))
    } else {
        String::new()
    };
    let mut out = format!(
        "Estimated cost:        {}\n{model_calls}Total duration (API):  {}\nTotal duration (wall): {}\nTotal code changes:    0 lines added, 0 lines removed\n",
        crate::tui::panel::estimated_cost(cost, per_model.keys().map(String::as_str)),
        duration_text(api_ms),
        duration_text(wall),
    );
    let total = usage.input_tokens
        + usage.output_tokens
        + usage.cache_read_input_tokens
        + usage.cache_creation_input_tokens;
    if total == 0 {
        out.push_str(&format!(
            "Usage:                 {} input, {} output, {} cache read, {} cache write",
            usage.input_tokens,
            usage.output_tokens,
            usage.cache_read_input_tokens,
            usage.cache_creation_input_tokens
        ));
        return with_cache_line(rt, out);
    }
    out.push_str("Usage by model:");
    for (name, entry) in per_model {
        let name = name.strip_suffix("[1m]").unwrap_or(&name);
        out.push_str(&format!(
            "\n     {name}:  {} input, {} output, {} cache read, {} cache write ({})",
            token_count(entry.input_tokens),
            entry.output_tokens,
            entry.cache_read_input_tokens,
            entry.cache_creation_input_tokens,
            crate::tui::panel::dollars(entry.cost_usd)
        ));
    }
    with_cache_line(rt, out)
}

fn with_cache_line(rt: &Runtime, mut out: String) -> String {
    let now = crate::transcript::now_millis();
    if let Some(line) = rt.current_conversation_id().ok().and_then(|session| crate::prompt_cache::cost_line(&session, now)) {
        out.push('\n');
        out.push_str(&line);
    }
    out
}

fn token_count(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}m", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

pub(crate) fn output_style_command(cwd: &std::path::Path, args: &str, bare: bool) -> (String, Option<String>) {
    let current = crate::config::load_settings(cwd, None, None, false)
        .merged
        .output_style
        .unwrap_or_else(|| "default".to_string());
    let custom = if bare { Vec::new() } else { crate::output_style::discover(cwd) };
    let mut ordered: Vec<(&str, &str)> = vec![("default", ""), STYLES[0], STYLES[1], STYLES[2], STYLES[3]];
    for style in &custom {
        if let Some(entry) = ordered.iter_mut().find(|entry| entry.0 == style.name) {
            entry.1 = &style.description;
        } else {
            ordered.push((&style.name, &style.description));
        }
    }
    let args = args.trim();
    let matched = ordered.iter().find(|(name, _)| name.eq_ignore_ascii_case(args));
    if matched.is_none() && !asks_for_listing(args) {
        let names: Vec<&str> = ordered.iter().map(|(name, _)| *name).collect();
        return (
            format!("Unknown output style \"{args}\". Available styles: {}", names.join(", ")),
            None,
        );
    }
    if let Some(&(name, _)) = matched {
        if name == current {
            return (format!("Output style is already {name}"), None);
        }
        crate::config::set_local_path(cwd, &["outputStyle"], Some(json!(name)));
        return (format!("Output style set to {name}"), Some(name.to_string()));
    }
    let mut out = format!("Output style: {current}\n\nAvailable styles:\n");
    for (name, description) in ordered {
        let marker = if name == current { " (current)" } else { "" };
        if description.is_empty() {
            out.push_str(&format!("- {name}{marker}\n"));
        } else {
            out.push_str(&format!("- {name}{marker}: {description}\n"));
        }
    }
    out.push_str("\nUsage: /output-style <style>");
    (out, None)
}

const SESSION_COLORS: [&str; 8] = [
    "red", "blue", "green", "yellow", "purple", "orange", "pink", "cyan",
];

fn session_color(args: &str) -> String {
    let typed = args.trim().to_ascii_lowercase();
    if !typed.is_empty() {
        return typed;
    }
    let bytes = *uuid::Uuid::new_v4().as_bytes();
    SESSION_COLORS[bytes[0] as usize % SESSION_COLORS.len()].to_string()
}

fn color_text(color: &str) -> String {
    if color == "default" {
        "Session color reset to default".to_string()
    } else if SESSION_COLORS.contains(&color) {
        format!("Session color set to: {color}")
    } else {
        format!(
            "Invalid color \"{color}\". Available colors: red, blue, green, yellow, purple, orange, pink, cyan, default"
        )
    }
}

fn ctx_plural(n: usize, singular: &str, plural: &str) -> String {
    if n == 1 {
        format!("{n} {singular}")
    } else {
        format!("{n} {plural}")
    }
}

pub(crate) fn refresh_plugins(cwd: &std::path::Path) {
    crate::plugin_market::install_join::reloaded();
    crate::listing_watch::invalidate();
    crate::tools::bash::plugin_bins_changed();
    crate::skills::mark_plugins_in_use(cwd);
    crate::plugin_market::app_state::apply_refresh(cwd);
    // `refreshActivePlugins` → `reinitializeLspServerManager`.
    crate::lsp::reinitialize();
}

pub(crate) fn reload_plugins_text(cwd: &std::path::Path, args: &str, non_interactive: bool) -> String {
    let force = args.split_whitespace().any(|word| word == "--force" || word == "force");
    let interactive = !non_interactive;
    let impact = crate::plugin_market::reload_cache_impact(cwd);
    if !force {
        if let Some(warning) = impact.warning(interactive) {
            return warning;
        }
    }
    refresh_plugins(cwd);
    let mut counts = reload_counts(cwd, non_interactive);
    let passes = crate::plugin_market::reload_passes();
    let (resolved, optional) = (passes.resolved_text(), passes.installed_text());
    let mut held = None;
    let mut note = String::new();
    if passes.installed() {
        held = (!force).then(|| crate::plugin_market::reload_cache_impact(cwd).warning(interactive)).flatten();
        if held.is_some() {
            note = format!("{resolved}{optional} installed but not applied");
            crate::plugin_market::app_state::mark_needs_refresh(crate::plugin_market::app_state::Refresh::Changed);
        } else {
            let resolved = if resolved.is_empty() { resolved } else { format!("{resolved} resolved") };
            let optional = if optional.is_empty() { optional } else { format!("{optional} installed") };
            note = format!("{resolved}{optional}");
            refresh_plugins(cwd);
            counts = reload_counts(cwd, non_interactive);
        }
    }
    let mut out = format!("Reloaded: {counts}{note}{}", passes.left_text());
    if non_interactive && (!impact.added.is_empty() || !impact.removed.is_empty()) {
        out.push_str(" Plugin MCP server changes take effect in your next session.");
    }
    if let Some(held) = held {
        out.push(' ');
        out.push_str(&held);
    }
    let errors = crate::plugin_market::app_state::counted_errors(cwd);
    if errors > 0 {
        out.push_str(&format!(
            "\n{} during load. Run /plugin for details.",
            ctx_plural(errors, "error", "errors")
        ));
    }
    out
}

fn reload_counts(cwd: &std::path::Path, non_interactive: bool) -> String {
    let installed = crate::skills::installed_plugins(cwd);
    let plugins = installed.len();
    // Only skills that live inside an installed plugin count: the catalog also
    // marks bundled skills as plugin-sourced, which the count must not pick up.
    let skills = crate::skills::discover(cwd)
        .iter()
        .filter(|skill| skill.source == crate::skills::SkillSource::Plugin)
        .filter(|skill| {
            skill.path.as_ref().is_some_and(|path| {
                installed
                    .iter()
                    .any(|(_, dir)| path.starts_with(dir))
            })
        })
        .count();
    let agents = crate::agents::discover(cwd).len();
    let (hooks, lsp) = crate::skills::plugin_hook_lsp_counts(cwd);
    let mut parts = vec![
        ctx_plural(plugins, "plugin", "plugins"),
        ctx_plural(skills, "skill", "skills"),
        ctx_plural(agents, "agent", "agents"),
        ctx_plural(hooks, "hook", "hooks"),
    ];
    // Print mode never lists plugin MCP servers: the change takes effect next
    // session, so the row is dropped there.
    if !non_interactive {
        parts.push(ctx_plural(0, "plugin MCP server", "plugin MCP servers"));
    }
    parts.push(ctx_plural(lsp, "plugin LSP server", "plugin LSP servers"));
    parts.join(" \u{b7} ")
}

fn reload_skills_text(cwd: &std::path::Path) -> String {
    crate::listing_watch::invalidate();
    let (added, removed) = crate::skill_delta::reload(cwd);
    let changes: Vec<String> = [(added, "added"), (removed, "removed")]
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, word)| format!("{count} {word}"))
        .collect();
    let changes = if changes.is_empty() { "none added or removed".to_string() } else { changes.join(", ") };
    let safe = if crate::config::safe_mode() { "; custom skills are disabled in safe mode" } else { "" };
    let total = crate::skills::discover(cwd).len();
    format!("Reloaded skills: {total} {} available ({changes}{safe}).", if total == 1 { "skill" } else { "skills" })
}

fn skill_doctor_text(cwd: &std::path::Path, model: &str) -> String {
    use crate::tui::{listing_cost, Owner};
    use std::io::IsTerminal;
    use bun_width::StringWidth;
    let color = crate::daemon_client::claude_color_level(std::io::stdout().is_terminal()) > 0;
    let paint = |text: &str, open: &str, close: &str| {
        if color && !text.is_empty() { format!("{open}{text}{close}") } else { text.to_string() }
    };
    let bold = |text: &str| paint(text, "\x1b[1m", "\x1b[22m");
    let dim = |text: &str| paint(text, "\x1b[2m", "\x1b[22m");
    let yellow = |text: &str| paint(text, "\x1b[33m", "\x1b[39m");
    let pad = |text: &str, width: usize| format!("{text}{}", " ".repeat(width.saturating_sub(text.width())));
    let lpad = |text: &str, width: usize| format!("{}{text}", " ".repeat(width.saturating_sub(text.width())));

    let stats = crate::tui::skill_stats(cwd, model);
    let mut out = vec![bold("Skills loaded this session"), String::new()];
    if stats.is_empty() {
        out.push(dim("  (no skills loaded)"));
    } else {
        // Token attribution from session logs is not part of this build, so
        // the 7d column shows the dash of a skill with none attributed.
        const WEEK: &str = "-";
        let cells: Vec<(String, String)> = stats
            .iter()
            .map(|row| {
                let context = row.listing_tokens.map_or_else(|| "-".to_string(), listing_cost);
                let last = match row.days {
                    None => "never".to_string(),
                    Some(0) => "today".to_string(),
                    Some(days) => format!("{days} {}", if days == 1 { "day" } else { "days" }),
                };
                (context, last)
            })
            .collect();
        let name_width = stats.iter().map(|row| row.name.width()).max().unwrap_or(0).max(5);
        let source_width = stats.iter().map(|row| row.source.width()).max().unwrap_or(0).max(6);
        let context_width = cells.iter().map(|(context, _)| context.width()).max().unwrap_or(0).max(7);
        let week_width = WEEK.width().max(9);
        let uses_width = stats.iter().map(|row| row.uses.to_string().width()).max().unwrap_or(0).max(4);
        out.push(dim(&format!(
            "  {}  {}  {}  {}  {}  last used",
            pad("skill", name_width),
            pad("source", source_width),
            lpad("context", context_width),
            lpad("7d tokens", week_width),
            lpad("uses", uses_width + 1),
        )));
        for (row, (context, last)) in stats.iter().zip(&cells) {
            let line = format!(
                "  {}  {}  {}  {}  {}\u{d7}  {last}",
                pad(&row.name, name_width),
                dim(&pad(&row.source, source_width)),
                lpad(context, context_width),
                lpad(WEEK, week_width),
                lpad(&row.uses.to_string(), uses_width),
            );
            out.push(if row.uses == 0 { yellow(&line) } else { line });
        }
        out.push(String::new());
        out.push(dim("  context = this skill's one-line listing in the system prompt, included every turn"));
        out.push(dim("  (dash = not in the current listing, costs nothing; full SKILL.md loads only when it runs)"));
        out.push(dim("  7d tokens = tokens attributed to the skill over the last 7 days of sessions on this machine"));
    }
    out.push(String::new());

    let mut owned = 0;
    let mut synced = 0;
    let used_plugins: std::collections::HashSet<&str> =
        stats.iter().filter(|row| row.uses > 0 && row.owner == Owner::Plugin).map(|row| row.source.as_str()).collect();
    let mut plugins = indexmap::IndexSet::new();
    let mut from_plugins = 0;
    for row in stats.iter().filter(|row| row.uses == 0 && row.listing_tokens.is_some()) {
        match row.owner {
            Owner::Settings => owned += 1,
            Owner::Synced => synced += 1,
            Owner::Plugin if !used_plugins.contains(row.source.as_str()) => {
                plugins.insert(row.source.as_str());
                from_plugins += 1;
            }
            Owner::Plugin => {}
        }
    }
    let skills = |n: usize| if n == 1 { "skill" } else { "skills" };
    if owned > 0 {
        out.push(yellow(&format!(
            "{owned} {} loaded but never invoked. Each one adds to the system prompt every turn. Disable in /skills, or remove from .claude/skills.",
            skills(owned),
        )));
    }
    if synced > 0 {
        out.push(yellow(&format!(
            "{synced} {} synced from claude.ai loaded but never invoked. Each one adds to the system prompt every turn. Disable in /skills, or turn {} off on claude.ai \u{2014} a deleted synced copy is re-downloaded on the next sync.",
            skills(synced),
            if synced == 1 { "it" } else { "them" },
        )));
    }
    if from_plugins > 0 {
        let noun = if plugins.len() == 1 { "the plugin" } else { "those plugins" };
        out.push(yellow(&format!(
            "{} plugin {} loaded but never invoked, from {}. Each one adds to the system prompt every turn. Plugin skills can't be turned off individually \u{2014} disable {} in /plugin.",
            from_plugins,
            skills(from_plugins),
            plugins.into_iter().collect::<Vec<_>>().join(", "),
            noun,
        )));
    }
    if !stats.is_empty() && stats.iter().all(|row| row.uses > 0) {
        out.push(paint("All loaded skills have been used at least once.", "\x1b[32m", "\x1b[39m"));
    }

    let disused = crate::skills::disused_plugins(cwd);
    if !disused.is_empty() {
        out.push(String::new());
        out.push(bold("Plugins not used recently"));
        out.push(String::new());
        for (name, days) in &disused {
            out.push(format!("  {}  {}", yellow(name), dim(&format!("last used {days} days ago"))));
        }
        out.push(String::new());
        out.push(dim("  Manage these in /plugin"));
    }
    out.join("\n")
}

fn list_agents_note(display_only: bool, available: bool) -> Option<&'static str> {
    display_only.then_some(if available {
        "<system-reminder>\nThe output of /list-agents was shown to the user and not to you. To see what it lists, call ListAgents.\n</system-reminder>"
    } else {
        "<system-reminder>\nThe output of /list-agents was shown to the user and not to you.\n</system-reminder>"
    })
}

pub(crate) fn display_only_note(name: &str, tools: &[crate::api::ToolDef]) -> Option<&'static str> {
    if name != "list-agents" { return None; }
    list_agents_note(crate::flags::on("bot_protected_tengu_virtual_quilt"), tools.iter().any(|tool| tool.name == "ListAgents"))
}

#[test]
fn list_agents_note_depends_on_visibility_and_tool_pool() {
    assert_eq!(list_agents_note(false, true), None);
    assert_eq!(list_agents_note(true, false), Some("<system-reminder>\nThe output of /list-agents was shown to the user and not to you.\n</system-reminder>"));
    assert_eq!(list_agents_note(true, true), Some("<system-reminder>\nThe output of /list-agents was shown to the user and not to you. To see what it lists, call ListAgents.\n</system-reminder>"));
}

fn list_agents_text(rt: &Runtime) -> String {
    if !crate::tools::session::cross_session_messaging() {
        return "No subagents, teammates or other Claude sessions.".to_string();
    }
    let (slug, ref_id) = crate::tools::session::session_identity(rt);
    format!(
        "This session: {slug} [{ref_id}] (the name other sessions use to message it)\n\nNo subagents, teammates or other Claude sessions \u{2014} no other session is running on this machine right now; peer messaging itself is available."
    )
}

pub(crate) fn window_size(n: u64) -> String {
    let tenths = (n + 50) / 100;
    if tenths >= 10_000 {
        let whole = tenths / 10_000;
        let frac = (tenths % 10_000) / 1_000;
        if frac == 0 {
            format!("{whole}m")
        } else {
            format!("{whole}.{frac}m")
        }
    } else if tenths % 10 == 0 {
        format!("{}k", tenths / 10)
    } else {
        format!("{}.{}k", tenths / 10, tenths % 10)
    }
}

fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

pub(crate) fn compact_window(value: &str) -> Option<u64> {
    if value.is_empty() || !value.is_ascii() {
        return None;
    }
    let (digits, multiplier) = match value.chars().last() {
        Some('k') | Some('K') => (&value[..value.len() - 1], 1_000),
        Some('m') | Some('M') => (&value[..value.len() - 1], 1_000_000),
        _ => (value, 1),
    };
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u64>().ok()?.checked_mul(multiplier).filter(|n| *n > 0)
}

fn ctx_round(chars: usize, divisor: u64) -> u64 {
    (chars as f64 / divisor as f64).round() as u64
}

fn ctx_compact(n: u64) -> String {
    window_size(n)
}

fn ctx_skill_tokens(n: u64) -> String {
    if n < 20 {
        "< 20".to_string()
    } else {
        format!("~{}", (n as f64 / 10.0).round() as u64 * 10)
    }
}

fn ctx_units(text: &str) -> usize {
    text.encode_utf16().count()
}

fn ctx_tool_json(def: &crate::api::ToolDef) -> String {
    let mut def = def.clone();
    def.defer_loading = false;
    serde_json::to_string(&def).unwrap_or_default()
}

fn ctx_array_units(entries: &[String]) -> usize {
    if entries.is_empty() {
        return 2;
    }
    entries.iter().map(|entry| ctx_units(entry)).sum::<usize>() + entries.len() + 1
}

fn ctx_listed_tokens(entries: &[String]) -> u64 {
    ctx_round(ctx_array_units(entries), 2) + 500
}

fn ctx_deferred_tokens(defs: &[crate::api::ToolDef]) -> u64 {
    defs.iter()
        .map(|def| {
            let entry = ctx_tool_json(def);
            ctx_round(ctx_array_units(std::slice::from_ref(&entry)), 2)
        })
        .sum()
}

const AGENT_CONTINUATION: (&str, &str) = (
    "- Use SendMessage with the agent's ID or name to continue a previously spawned agent with its context intact; a new Agent call starts fresh (except subagent_type: \"fork\", which inherits your context).",
    "- A previously spawned agent cannot be continued from here; every Agent call starts fresh (except subagent_type: \"fork\", which inherits your context).",
);

const LIST_AGENTS_WITHOUT_SEND_MESSAGE: &str = "Lists the agents and Claude sessions this session can see \u{2014} in-process subagents you spawned, the teammates on your team, other local Claude sessions on this machine, your Claude sessions running in the cloud (when this session has cloud access), and (when Remote Control is connected here) your account's other sessions, each row labeled by kind \u{2014} plus this session's own name, the one other sessions use to message it. This session has no SendMessage tool, so it cannot message them with it; other sessions can still message this one. To reply, use your host application's own messaging tool if it provides one \u{2014} otherwise a reply from here is not possible, and if one is needed, tell your user.";

fn ctx_listed_entries(defs: &[crate::api::ToolDef]) -> Vec<String> {
    let send_message = defs.iter().any(|def| def.name == "SendMessage");
    defs.iter()
        .map(|def| {
            if send_message {
                return ctx_tool_json(def);
            }
            let mut def = def.clone();
            match def.name.as_str() {
                "Agent" => {
                    def.description = def
                        .description
                        .replace(AGENT_CONTINUATION.0, AGENT_CONTINUATION.1)
                }
                "ListAgents" => def.description = LIST_AGENTS_WITHOUT_SEND_MESSAGE.to_string(),
                _ => {}
            }
            ctx_tool_json(&def)
        })
        .collect()
}

fn ctx_skill_source(source: crate::skills::SkillSource) -> &'static str {
    use crate::skills::SkillSource::*;
    match source {
        Bundled => "Built-in",
        User => "User",
        Project => "Project",
        Plugin => "Plugin",
        Synced => "Synced",
    }
}

fn context_report(model: &str, rt: &Runtime) -> (String, Value) {
    let cwd = rt.cwd.lock().unwrap().clone();
    let info = crate::model::info(model);
    let model_max = info.map(|row| row.context_window).unwrap_or(1_000_000);
    let divisor = if model_max >= 1_000_000 { 3 } else { 4 };

    let raw_window = crate::runtime_env::var("CLAUDE_CODE_AUTO_COMPACT_WINDOW").unwrap_or_default();
    let raw_window = raw_window.trim();
    let asked = compact_window(raw_window);
    let window = asked
        .map(|n| n.clamp(100_000, 1_000_000).min(model_max))
        .unwrap_or(model_max);
    // A configured window, and every million-token model, reserves the fixed
    // 33k compaction buffer; a 200k model on `auto` shows no buffer row.
    let buffer = if asked.is_some() || model_max >= 1_000_000 {
        33_000u64
    } else {
        0
    };

    let claude_md = crate::config::collect_memory(&cwd, rt.bare);
    let output_style = crate::config::load_settings(&cwd, None, None, false)
        .merged
        .output_style;
    let prompt_ctx = crate::prompt::PromptContext {
        cwd: &cwd,
        memory_cwd: &cwd,
        model,
        additional_dirs: &rt.additional_dirs,
        claude_md: &claude_md,
        append: None,
        custom: None,
        is_non_interactive: true,
        exclude_dynamic: false,
        output_style: output_style.as_deref(),
        tools: &rt.enabled_tools,
    };
    let blocks = crate::prompt::build_harness(&prompt_ctx, true);
    let body_start = if blocks.len() > 2 { 2 } else { blocks.len().saturating_sub(1) };
    let system_prompt: u64 = blocks
        .iter()
        .skip(body_start)
        .flat_map(|block| crate::prompt::system_segments(&block.text))
        .map(|segment| ctx_round(segment.chars().count(), divisor))
        .sum();

    let skills = crate::skills::discover(&cwd);
    let entries = crate::skills::entries(&skills, &[]);
    let mut skill_rows: Vec<(String, &'static str, u64)> = Vec::new();
    for entry in entries {
        let mut description = entry.description.clone();
        if description.chars().count() > 1536 {
            let mut cut: String = description.chars().take(1535).collect();
            cut.push('\u{2026}');
            description = cut;
        }
        let line = format!("- {}: {}", entry.display, description);
        let tokens = ctx_round(line.chars().count(), divisor);
        let source = skills
            .iter()
            .find(|skill| skill.name == entry.name)
            .map(|skill| ctx_skill_source(skill.source))
            .unwrap_or("Built-in");
        skill_rows.push((entry.name, source, tokens));
    }
    let skill_tokens: u64 = skill_rows.iter().map(|(_, _, tokens)| tokens).sum();

    let deferred = crate::tools::DeferredSchemas::now();
    let defs: Vec<crate::api::ToolDef> = crate::tools::real_defs(model, "default", true)
        .into_iter()
        .filter(|def| !deferred.contains(&def.name))
        .collect();
    let deferred_defs = crate::tools::deferred_defs_for(model);
    let system_tools = ctx_listed_tokens(&ctx_listed_entries(&defs)).saturating_sub(skill_tokens);
    let deferred_tools = ctx_deferred_tokens(&deferred_defs);

    let used = system_prompt + system_tools + skill_tokens;
    let free = window.saturating_sub(used + buffer);
    let total = used;
    let percentage = (total as f64 / window as f64 * 100.0).round() as u64;

    let mut categories: Vec<Value> = Vec::new();
    let mut push = |name: &str, tokens: u64, kind: &str| {
        if tokens > 0 {
            categories.push(json!({ "name": name, "tokens": tokens, "kind": kind }));
        }
    };
    push("System prompt", system_prompt, "used");
    push("System tools", system_tools, "used");
    push("System tools (deferred)", deferred_tools, "deferred");
    push("Skills", skill_tokens, "used");
    let buffer_row = buffer;
    let free_row = free;

    let mut out = String::from("## Context Usage\n\n");
    out.push_str(&format!("**Model:** {model}  \n"));
    out.push_str(&format!(
        "**Tokens:** {} / {} ({percentage}%)\n\n",
        ctx_compact(total),
        ctx_compact(window)
    ));
    let shown: Vec<&Value> = categories.iter().collect();
    if !shown.is_empty() {
        out.push_str("### Estimated usage by category\n\n");
        out.push_str("| Category | Tokens | Percentage |\n");
        out.push_str("|----------|--------|------------|\n");
        for row in &shown {
            let name = row["name"].as_str().unwrap_or("");
            let tokens = row["tokens"].as_u64().unwrap_or(0);
            let pct = tokens as f64 / window as f64 * 100.0;
            out.push_str(&format!(
                "| {name} | {} | {pct:.1}% |\n",
                ctx_compact(tokens)
            ));
        }
        if free_row > 0 {
            let pct = free_row as f64 / window as f64 * 100.0;
            out.push_str(&format!(
                "| Free space | {} | {pct:.1}% |\n",
                ctx_compact(free_row)
            ));
        }
        if buffer_row > 0 {
            let pct = buffer_row as f64 / window as f64 * 100.0;
            out.push_str(&format!(
                "| Autocompact buffer | {} | {pct:.1}% |\n",
                ctx_compact(buffer_row)
            ));
        }
        out.push('\n');
    }
    if skill_tokens > 0 && !skill_rows.is_empty() {
        out.push_str("### Skills\n\n");
        out.push_str("| Skill | Source | Tokens |\n");
        out.push_str("|-------|--------|--------|\n");
        for (name, source, tokens) in &skill_rows {
            out.push_str(&format!(
                "| {name} | {source} | {} |\n",
                ctx_skill_tokens(*tokens)
            ));
        }
    }
    let report = out.trim_end_matches('\n').to_string();

    if buffer_row > 0 {
        categories.push(json!({ "name": "Autocompact buffer", "tokens": buffer, "kind": "buffer" }));
    }
    categories.push(json!({ "name": "Free space", "tokens": free, "kind": "free" }));
    let usage = json!({
        "model": model,
        "total_tokens": total,
        "raw_max_tokens": window,
        "percentage": percentage,
        "categories": categories,
        "mcp_tools": [],
        "memory_files": [],
        "agents": [],
        "skills": skill_rows
            .iter()
            .map(|(name, source, tokens)| json!({
                "name": name,
                "source": source.to_ascii_lowercase(),
                "tokens": tokens,
            }))
            .collect::<Vec<Value>>(),
    });
    let mut usage = usage;
    if let Some(rows) = usage.get_mut("skills").and_then(|v| v.as_array_mut()) {
        for row in rows {
            let source = row["source"].as_str().unwrap_or("").to_string();
            let source = match source.as_str() {
                "built-in" => "built-in",
                "user" => "userSettings",
                "project" => "projectSettings",
                "plugin" => "plugin",
                _ => "syncedSkills",
            };
            if let Some(map) = row.as_object_mut() {
                map.insert("source".into(), json!(source));
            }
        }
    }
    (report, usage)
}

fn rename(typed: &str, args: &str) -> LocalTurn {
    let title = args.trim_matches(crate::session_title::js_space);
    if title.is_empty() {
        let mut turn = LocalTurn::new(
            "Couldn't generate a name: no conversation yet. Usage: /rename <name>",
        )
        .id(typed)
        .run("rename", "");
        turn.user_lines = vec![command_line("rename", "")];
        return turn;
    }
    let cleaned = crate::session_title::clean(title);
    let message = if cleaned.is_empty() {
        "That name is empty once invisible characters are removed. Usage: /rename <name>".to_string()
    } else {
        format!("Session renamed to: {cleaned}")
    };
    let mut turn = LocalTurn::new(message).id(typed).run("rename", title);
    if !cleaned.is_empty() {
        turn.run_form = Some("note");
        turn.title = Some(cleaned);
    }
    turn.user_lines = vec![format!(
        "<command-name>/rename</command-name>\n            <command-message>rename</command-message>\n            <command-args>{title}</command-args>"
    )];
    turn
}

fn clear(id: &str, args: &str) -> LocalTurn {
    let mut turn = LocalTurn::new("").id(id).run("clear", "");
    turn.reset = true;
    turn.assistant = false;
    turn.user_lines = vec![command_line("clear", args)];
    turn
}

#[cfg(test)]
mod subscriber_usage_tests {
    use super::{subscriber_usage_text, Contributions};
    use serde_json::json;

    #[test]
    fn plan_windows_follow_the_statement_and_sonnet_only_for_max_and_team() {
        let body = json!({
            "five_hour": {"utilization": 12.9, "resets_at": null},
            "seven_day": {"utilization": 40.0},
            "seven_day_sonnet": {"utilization": 3.0},
            "seven_day_opus": null,
        });
        assert_eq!(
            subscriber_usage_text(false, Some(&body), Some("max"), &Contributions::Nothing),
            "You are currently using your subscription to power your MikMik usage\n\nCurrent session: 12% used\nCurrent week (all models): 40% used\nCurrent week (Sonnet only): 3% used"
        );
        assert!(!subscriber_usage_text(false, Some(&body), Some("pro"), &Contributions::Nothing).contains("Sonnet only"));
        assert_eq!(
            subscriber_usage_text(true, None, Some("pro"), &Contributions::Nothing),
            "You are currently using your overages to power your MikMik usage. We will automatically switch you back to your subscription rate limits when they reset"
        );
    }

    #[test]
    fn a_denied_scan_says_why_after_the_windows() {
        let text = subscriber_usage_text(false, None, Some("pro"), &Contributions::Denied("Usage patterns are off.".into()));
        assert!(text.ends_with("\n\nWhat's contributing to your usage?\nUsage patterns are off."));
        let empty = crate::usage_limits::contributing::Scan::default();
        assert!(!subscriber_usage_text(false, None, Some("pro"), &Contributions::Scanned(empty)).contains("contributing"));
    }
}

#[cfg(test)]
mod rename_tests {
    use super::rename;

    #[test]
    fn reports_cleaned_names_and_records_trimmed_arguments() {
        let args = format!("\u{85}{}x", " ".repeat(200));
        let invalid = rename("name", &args);
        assert_eq!(invalid.title, None);
        assert_eq!(invalid.text, "That name is empty once invisible characters are removed. Usage: /rename <name>");
        assert_eq!(invalid.run.as_ref().map(|(_, args)| args.as_str()), Some(args.as_str()));
        assert!(invalid.user_lines[0].ends_with(&format!("<command-args>{args}</command-args>")));

        let valid = rename("rename", &format!("\u{feff}{}x\u{feff}", " ".repeat(200)));
        assert_eq!(valid.title.as_deref(), Some("x"));
        assert_eq!(valid.result_text, "Session renamed to: x");
        assert_eq!(valid.run.as_ref().map(|(_, args)| args.as_str()), Some("x"));

        let empty = rename("rename", "\u{feff} ");
        assert!(empty.text.starts_with("Couldn't generate a name:"));
        assert_eq!(empty.run.as_ref().map(|(_, args)| args.as_str()), Some(""));

        let invisible = rename("name", "\u{85}");
        assert!(invisible.text.starts_with("That name is empty"));
    }
}

#[cfg(test)]
mod clear_tests {
    use super::clear;

    #[test]
    fn session_tags_are_unavailable_in_print_mode() {
        let rt = crate::tools::Runtime::for_test(std::path::Path::new("."));
        let turn = super::resolve("tags", "", "haiku", true, &rt).unwrap();
        assert_eq!(turn.text, "/tags isn't available in this environment.");
    }

    #[test]
    fn a_vetoed_clear_answers_why_and_starts_no_conversation() {
        let mut turn = clear("clear", "fresh");
        assert!(turn.reset);
        turn.not_cleared("this one stays");
        assert!(!turn.reset, "a vetoed clear opens no new conversation");
        assert!(turn.assistant);
        assert_eq!(turn.text, "Not cleared \u{b7} this one stays");
        assert_eq!(turn.result_text, turn.text);
        assert_eq!(turn.record_text, turn.text);
        assert_eq!(turn.run, Some(("clear".to_string(), String::new())));
        assert_eq!(turn.user_lines.len(), 1, "the typed command is still recorded");
    }
}

pub async fn resolve_hooked(typed: &str, args: &str, model: &str, is_default: bool, rt: &Runtime) -> Option<LocalTurn> {
    let cwd = rt.cwd.lock().unwrap().clone();
    let registered = crate::mods::registered_command(typed);
    let raised = crate::mods::declared()
        && (registered.as_ref().is_some_and(|registered| rt.interactive || !registered.is_terminal_only())
            || (crate::commands::builtin_command(typed)
                && !crate::commands::headless_refused(typed)
                && ship_refusal(typed, &cwd).is_none()
                && crate::cloud_notices::slash_notice(typed).is_none()));
    if !raised {
        return resolve(typed, args, model, is_default, rt);
    }
    let command = match &registered {
        Some(registered) => registered.name().to_string(),
        None => crate::commands::canonical(typed).to_string(),
    };
    let columns = {
        use std::io::IsTerminal;
        std::io::stdout().is_terminal().then(crossterm::terminal::size).and_then(Result::ok).map_or(80, |(columns, _)| columns)
    };
    let e = json!({
        "command": command,
        "args": args,
        "origin": { "kind": "composer" },
        "presentation": { "isFullscreen": false, "columns": columns },
    });
    let mut next_ref = 0u64;
    let raised = crate::mods::raise("command.run", e, |input| {
        let ran_with = input.get("args").and_then(Value::as_str).unwrap_or_default().to_string();
        next_ref += 1;
        let made = resolve(typed, &ran_with, model, is_default, rt);
        let mut answer = json!({ "ref": next_ref });
        if let Some(turn) = &made {
            answer["text"] = json!(turn.text);
        }
        std::future::ready((answer, made))
    })
    .await;
    let Some(crate::mods::Raised { made, runs }) = raised else {
        return resolve(typed, args, model, is_default, rt);
    };
    let made = match made {
        Ok(made) => made,
        Err(error) => {
            crate::skills::debug_log_at("ERROR", &format!("command.run /{command}: the hooks chain failed ({error})"));
            return match runs.into_iter().last() {
                Some((_, ran)) => ran,
                None => resolve(typed, args, model, is_default, rt),
            };
        }
    };
    let text = made.get("text").and_then(Value::as_str).map(str::to_string);
    let signers = match made.get("by").and_then(Value::as_array).and_then(|by| by.last()).and_then(Value::as_str) {
        Some(plugin) => vec![plugin.to_string()],
        None => crate::mods::hooked("command.run").await,
    };
    let signed = text.as_ref().map(|text| format!("{}: {text}", signers.join("+")));
    let by_ref = made.get("ref").and_then(Value::as_u64)
        .and_then(|wanted| runs.iter().position(|(answer, _)| answer.get("ref").and_then(Value::as_u64) == Some(wanted)));
    let picked = by_ref.or_else(|| runs.len().checked_sub(1));
    let Some(index) = picked else {
        let id = typed.replace('-', "_");
        let mut turn = LocalTurn::new(signed.unwrap_or_default()).id(&id).run(&command, args);
        turn.user_lines = vec![command_line(&command, args)];
        return Some(turn);
    };
    let ran_text = runs[index].0.get("text").and_then(Value::as_str).map(str::to_string);
    let mut turn = runs.into_iter().nth(index).and_then(|(_, ran)| ran)?;
    let unchanged = signed.is_none() || (by_ref.is_some() && ran_text == text);
    if !unchanged {
        if let Some(signed) = signed {
            turn.text = signed.clone();
            turn.record_text = signed.clone();
            if turn.stream == Stream::Stdout {
                turn.result_text = signed;
            }
        }
    }
    Some(turn)
}

pub fn resolve(typed: &str, args: &str, model: &str, is_default: bool, rt: &Runtime) -> Option<LocalTurn> {
    let id = typed.replace('-', "_");
    let with_id = |mut turn: LocalTurn| {
        // A headless refusal is not a command the session ran: its result
        // carries no `local_command` key.
        if turn.id.is_none() && turn.records != Records::Unavailable {
            turn.id = Some(id.clone());
        }
        turn
    };
    let cwd = rt.cwd.lock().unwrap().clone();
    if let Some(message) = ship_refusal(typed, &cwd) {
        return Some(refusal(message));
    }
    if let Some(message) = crate::cloud_notices::slash_notice(typed) {
        return Some(refusal(message));
    }
    Some(match crate::commands::canonical(typed) {
        "rename" => rename(typed, args),
        "clear" => clear(&id, args),
        "compact" => {
            let mut turn = LocalTurn::new("Error: No messages to compact")
                .id(&id)
                .run("compact", args);
            turn.stream = Stream::Stderr;
            turn.outcome = Some(json!({ "kind": "failed" }));
            turn.user_lines = vec![command_line("compact", args)];
            turn
        }
        "keybindings-help" => {
            let mut turn = LocalTurn::new("This skill can only be invoked by MikMik, not directly by users. Ask MikMik to use the \"keybindings-help\" skill for you.").id("keybindings_help");
            turn.last_prompt = Some("/keybindings-help".to_string());
            turn.user_lines = vec!["/keybindings-help".to_string()];
            turn
        }
        "usage" => {
            let mut turn = LocalTurn::new(usage_text(rt)).id(&id).run("usage", args);
            turn.user_lines = vec![command_line("usage", args)];
            turn
        }
        "model" => {
            const USAGE: &str = "Usage: /model <name>. Available: sonnet, opus, haiku, fable, best, sonnet[1m], opus[1m], fable[1m], opusplan, fableplan, fablesonnet, default, or a full model ID.";
            let name = args.trim();
            let mut switched = None;
            const SHOW: [&str; 13] = ["list", "show", "display", "current", "view", "get", "check", "describe", "print", "version", "about", "status", "?"];
            let text = if name.is_empty() || SHOW.contains(&name) {
                let fallback_note = crate::refusal_fallback::switched_from(model).map(|previous| {
                    let resolved = previous.as_deref().map_or_else(crate::agent::default_model, crate::requested_model_id);
                    format!(" ({})", crate::refusal_fallback::switched_note(&format!("`{}`", crate::model_switch::display_name(previous.as_deref(), &resolved))))
                });
                format!("Current model: `{}`{}\n{USAGE}", model_label(model, is_default), fallback_note.unwrap_or_default())
            } else if ["help", "-h", "--help"].contains(&name) {
                USAGE.to_string()
            } else {
                let checked = tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(tokio::time::timeout(
                        std::time::Duration::from_secs(15),
                        crate::model::access::switch(name, &rt.api),
                    ))
                });
                match checked {
                    Err(_) => format!(
                        "Couldn't confirm model '{}' is available (the check timed out) \u{b7} try again",
                        crate::model::access::shown(name)
                    ),
                    Ok(Err(refusal)) => refusal,
                    Ok(Ok(pick)) if pick.model.as_deref().is_some_and(|picked| crate::fable_consent::needs_prompt(&crate::requested_model_id(picked))) => {
                        let name = crate::fable_consent::display_name(&crate::requested_model_id(pick.model.as_deref().unwrap_or_default()));
                        let first = name.split(' ').next().unwrap_or_default().to_string();
                        format!("{name} uses usage credits and needs a one-time consent \u{b7} pick {first} from /model in an interactive session to set it up")
                    }
                    Ok(Ok(pick)) => 'pick: {
                        use std::io::IsTerminal;
                        let resolved = pick.model.as_deref().map_or_else(crate::agent::default_model, crate::requested_model_id);
                        let shown = crate::model::display(&resolved).unwrap_or_else(|| pick.model.clone().unwrap_or_else(|| resolved.clone()));
                        let shown = if pick.model.is_none() { format!("{shown} (default)") } else { shown };
                        let substituted = pick
                            .substituted_from
                            .map(|from| format!("{}\n", crate::model::access::restricted_text(&from, pick.model.as_deref().unwrap_or(&resolved))))
                            .unwrap_or_default();
                        let mut hook_lines = String::new();
                        if crate::model_switch::asked(rt) {
                            let mode = rt.policy.lock().unwrap_or_else(|error| error.into_inner()).mode;
                            let setting = (!is_default).then_some(model);
                            let asks = crate::model_switch::asks(rt, mode, (setting, model), (pick.model.as_deref(), &resolved), "command", 0);
                            let verdict = tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(crate::model_switch::ask(rt.hooks.clone(), asks)));
                            match verdict.decision {
                                crate::model_switch::Decision::Block(reason) => {
                                    break 'pick crate::model_switch::blocked_text(pick.model.as_deref(), &resolved, &reason, &verdict.messages);
                                }
                                crate::model_switch::Decision::Ask(reason) => {
                                    let reason = format!("{} (run /model interactively to confirm)", reason.as_deref().unwrap_or("confirmation required"));
                                    break 'pick crate::model_switch::blocked_text(pick.model.as_deref(), &resolved, &reason, &verdict.messages);
                                }
                                crate::model_switch::Decision::Proceed => {}
                            }
                            for message in &verdict.messages {
                                hook_lines.push('\n');
                                hook_lines.push_str(&crate::model_switch::hook_text(message));
                            }
                        }
                        crate::refusal_fallback::unlatch_model();
                        let fast = crate::fast_mode::model_switched(&resolved);
                        let color = crate::daemon_client::claude_color_level(std::io::stdout().is_terminal()) > 0;
                        let pin = crate::model::access::pin_note(pick.model.as_deref(), false, color);
                        crate::plan_model::set_setting(pick.model.as_deref());
                        switched = Some(resolved);
                        format!("{substituted}Set model to `{shown}` for this session only{fast}{pin}{hook_lines}")
                    }
                }
            };
            let mut turn = LocalTurn::new(text).id(&id).run("model", args);
            turn.model = switched;
            turn.user_lines = vec![command_line("model", args)];
            turn
        }
        "config" => {
            let mut switched = None;
            let text = if asks_for_listing(args) {
                if matches!(
                    crate::config::growthbook_feature("tengu_chomp_inflection"),
                    Some(serde_json::Value::Bool(true))
                ) {
                    CONFIG_USAGE.to_string()
                } else {
                    CONFIG_USAGE.replace("\n  promptSuggestionEnabled=true|false", "")
                }
            } else {
                config_set(rt, args, model, is_default, &mut switched)?
            };
            let mut turn = LocalTurn::new(text).id(&id).run("config", args);
            turn.model = switched;
            turn.user_lines = vec![command_line("config", args)];
            turn
        }
        "output-style" => {
            let cwd = rt.cwd.lock().unwrap().clone();
            // A named style is written to this project's local settings, which
            // is also why `system:init` already reports it.
            let (text, _) = output_style_command(&cwd, args, rt.bare);
            let mut turn = LocalTurn::new(text).id(&id).run("output-style", args);
            turn.user_lines = vec![command_line("output-style", args)];
            turn
        }
        "agents" => {
            let mut turn = LocalTurn::new(agents_text()).id(&id).run("agents", args);
            turn.user_lines = vec![command_line("agents", args)];
            turn
        }
        "color" => {
            let color = session_color(args);
            let mut turn = LocalTurn::new(color_text(&color)).id(&id).run("color", args);
            if color == "default" || SESSION_COLORS.contains(&color.as_str()) {
                turn.agent_color = Some(color);
            }
            turn.user_lines = vec![command_line("color", args)];
            turn
        }
        "reload-plugins" => {
            let cwd = rt.cwd.lock().unwrap().clone();
            let mut turn = LocalTurn::new(reload_plugins_text(&cwd, args, true))
                .id(&id)
                .run("reload-plugins", args);
            turn.user_lines = vec![command_line("reload-plugins", args)];
            turn
        }
        "reload-skills" => {
            let cwd = rt.cwd.lock().unwrap().clone();
            let mut turn = LocalTurn::new(reload_skills_text(&cwd))
                .id(&id)
                .run("reload-skills", args);
            turn.user_lines = vec![command_line("reload-skills", args)];
            turn
        }
        "skill-doctor" if crate::commands::listed_skill("skill-doctor") => {
            let cwd = rt.cwd.lock().unwrap().clone();
            let result = skill_doctor_text(&cwd, model);
            let text = result.strip_suffix('\n').unwrap_or(&result).to_string();
            let mut turn = LocalTurn::new(text).id(&id).run("skill-doctor", args);
            turn.record_text = result.clone();
            turn.result_text = result;
            turn.user_lines = vec![command_line("skill-doctor", args)];
            turn
        }
        "list-agents" => {
            let mut turn = LocalTurn::new(list_agents_text(rt))
                .id(&id)
                .run("list-agents", args);
            turn.user_lines = vec![command_line("list-agents", args)];
            turn
        }
        "autocompact" => {
            let text = if args.trim().is_empty() {
                crate::autocompact_command::text(model)
            } else {
                crate::autocompact_command::apply(args, model)
            };
            let mut turn = LocalTurn::new(text)
                .id(&id)
                .run("autocompact", args);
            turn.user_lines = vec![command_line("autocompact", args)];
            turn
        }
        "context" => {
            let (report, usage) = context_report(model, rt);
            let mut turn = LocalTurn::new(report.clone())
                .id(&id)
                .run("context", args);
            // The recorded stdout and the result line keep the report's two
            // closing newlines; the echoed assistant text drops them.
            turn.record_text = format!("{report}\n\n");
            turn.result_text = format!("{report}\n\n");
            turn.context_usage = Some(usage);
            turn.user_lines = vec![command_line("context", args)];
            turn
        }
        "import" => {
            // The command exists only while its rollout answers true; with no
            // fetched payload or usable disk cache it is unavailable headless.
            if crate::config::growthbook_feature("tengu_import") != Some(Value::Bool(true)) {
                let mut turn = unavailable("/import");
                turn.last_prompt = Some(String::new());
                return Some(with_id(turn));
            }
            let cwd = rt.cwd.lock().unwrap().clone();
            let (text, query) = match crate::agent_import::run(args, &cwd) {
                crate::agent_import::Outcome::Text(text) => (text, None),
                crate::agent_import::Outcome::Query { value, prompt } => (value, Some(prompt)),
            };
            let mut turn = LocalTurn::new(text).id(&id).run("import", args);
            turn.user_lines = vec![command_line("import", args)];
            turn.query = query;
            turn
        }
        "design-consent" if crate::commands::listed_skill("design-consent") && crate::tools::remote_trigger::claude_ai_subscriber() => {
            let mut turn = LocalTurn::new(
                "Couldn't record Design agent access for your Claude Design projects \u{2014} Request failed with status code 401. Try again, or run /design-login to authorize Claude Design for this account.",
            )
            .id(&id)
            .run("design-consent", args);
            turn.user_lines = vec![command_line("design-consent", args)];
            turn
        }
        "mcp" => {
            if !crate::mcp::init_servers().is_empty() {
                return None;
            }
            let text = if args.trim().is_empty() {
                MCP_NONE.to_string()
            } else {
                "No MCP servers are configured. Add one with `mikmik mcp add`.".to_string()
            };
            let mut turn = LocalTurn::new(text).id(&id).run("mcp", args);
            turn.user_lines = vec![command_line("mcp", args)];
            turn
        }
        "effort" => {
            let text = crate::effort_command::print_command(args, model, &rt.effort);
            let mut turn = LocalTurn::new(text).id(&id).run("effort", args);
            turn.user_lines = vec![command_line("effort", args)];
            turn
        }
        "fast" => {
            let session = crate::startup_fetch::Session { print: true, claude_ai: rt.api.claude_ai_login(), api_key: rt.api.api_key() };
            let answer = tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(crate::fast_mode::headless_command(args, model, &session))
            });
            let mut turn = LocalTurn::new(answer.text)
                .id(&id)
                .run("fast", args);
            turn.model = answer.moved;
            if let Some(text) = answer.deprecation {
                let session_id = rt.current_conversation_id().unwrap_or_default();
                turn.events.push(crate::tui::notifications::system_frame(
                    "opus48-fast-mode-deprecation",
                    &text,
                    "immediate",
                    Some("warning"),
                    None,
                    &session_id,
                ));
            }
            turn.user_lines = vec![command_line("fast", args)];
            turn
        }
        "focus" => {
            let mut turn = LocalTurn::new("/focus isn't available here yet")
                .id(&id)
                .run("focus", args);
            turn.user_lines = vec![command_line("focus", args)];
            turn
        }
        // `away_summary::print_recap` replaces the answer when there is
        // something to recap.
        "recap" => {
            let mut turn = LocalTurn::new(crate::away_summary::NOTHING)
                .id(&id)
                .run("recap", args);
            turn.user_lines = vec![command_line("recap", args)];
            turn
        }
        "usage-credits" | "extra-usage" if crate::usage_credits::enabled() => {
            let text = tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(async {
                    if typed == "extra-usage" {
                        crate::usage_credits::renamed_text().await
                    } else {
                        crate::usage_credits::headless_text().await
                    }
                })
            });
            let mut turn = LocalTurn::new(text).id(&id).run(typed, args);
            turn.user_lines = vec![command_line(typed, args)];
            turn
        }
        // `goalNonInteractive` (`u`): the goal's state, a clear, or a new
        // goal whose turn then asks the model with the goal's meta prompt.
        "goal" => {
            let reply = crate::goal::command(rt, args);
            let mut turn = LocalTurn::new(reply.text).id(&id).run("goal", args);
            turn.user_lines = vec![command_line("goal", args)];
            turn.query = reply.query;
            turn.attachments = reply.marker.into_iter().collect();
            turn
        }
        "__remote-workflow" => {
            let mut turn = LocalTurn::new(
                "remote-workflow: error[not-remote-session]: this command only runs inside a remote (CCR) session (CLAUDE_CODE_REMOTE is not set). Use the Workflow tool locally.",
            )
            .id("remote_workflow")
            .run("__remote-workflow", args);
            turn.user_lines = vec![command_line("__remote-workflow", args)];
            turn
        }
        "workflow-launch-exec" => {
            let mut turn = LocalTurn::new(
                "workflow-launch-exec: no pending launch handoff for this invocation (expected when a restored session replays the dispatch turn); nothing executed.",
            )
            .id("workflow_launch_exec")
            .run("workflow-launch-exec", args);
            turn.user_lines = vec![command_line("workflow-launch-exec", args)];
            turn
        }
        // `heapdump` is hidden but headless-capable; its answer is the file
        // pair and diagnostics summary.
        "heapdump" if crate::tui::heapdump_enabled() => {
            let session_id = rt
                .session
                .lock()
                .ok()
                .and_then(|guard| guard.as_ref().map(|session| session.id.clone()))
                .unwrap_or_else(|| "unknown".to_string());
            let text = crate::tui::run_heapdump(&session_id, false);
            let mut turn = LocalTurn::new(text).id("heapdump").run("heapdump", args);
            turn.user_lines = vec![command_line("heapdump", args)];
            turn
        }
        // The schedule skill is enabled for a claude.ai subscriber, whose
        // line expands as the skill's prompt; for anyone else only the
        // registry's terminal-only stub answers it, and that is refused.
        "schedule" if crate::tools::remote_trigger::claude_ai_subscriber() => return None,
        "auto-mode-setup" if !crate::env_registry::env_bool("CLAUDE_CODE_REMOTE") => {
            let text = crate::auto_mode_setup::headless(rt, args);
            let mut turn = LocalTurn::new(text).id(&id).run("auto-mode-setup", args);
            turn.user_lines = vec![command_line("auto-mode-setup", args)];
            turn
        }
        _ if crate::mods::registered_command(typed).is_some() => match crate::mods::registered_command(typed) {
            Some(registered) if registered.is_terminal_only() && !rt.interactive => {
                let mut turn = unavailable(&format!("/{typed}"));
                turn.last_prompt = Some(String::new());
                turn
            }
            Some(registered) => {
                let name = registered.name().to_string();
                let mut turn = LocalTurn::new(registered.unanswered()).id(&id).run(&name, args);
                turn.user_lines = vec![command_line(&name, args)];
                turn
            }
            None => return None,
        },
        _ if crate::commands::headless_refused(typed) => {
            let mut turn = unavailable(&format!("/{typed}"));
            turn.last_prompt = Some(String::new());
            turn
        }
        _ => return None,
    })
    .map(with_id)
}

fn command_line(command: &str, args: &str) -> String {
    format!(
        "<command-name>/{command}</command-name>\n            <command-message>{command}</command-message>\n            <command-args>{args}</command-args>"
    )
}

fn config_set(rt: &Runtime, args: &str, current: &str, is_default: bool, switched: &mut Option<String>) -> Option<String> {
    let args = args.trim();
    if !config_pairs_parse(args) {
        return Some(format!(
            "Expected key=value, got \"{args}\". Run /config to see what's available."
        ));
    }
    let (key, value) = args.split_once('=')?;
    if key == "dialogExpiry" {
        return Some(
            "Dialog expiry can't be enabled with key=value — open /config to change it from the panel."
                .to_string(),
        );
    }
    let (label, choices): (&str, &[&str]) = match key {
        "theme" => (
            "Theme",
            &[
                "auto",
                "dark",
                "light",
                "light-daltonized",
                "dark-daltonized",
                "light-ansi",
                "dark-ansi",
            ],
        ),
        "model" => (
            "Model",
            &[
                "default",
                "sonnet",
                "opus",
                "haiku",
                "fable",
                "best",
                "sonnet[1m]",
                "opus[1m]",
                "fable[1m]",
                "opusplan",
                "fableplan",
                "fablesonnet",
            ],
        ),
        "outputStyle" => (
            "Output style",
            &["default", "Proactive", "Concise", "Explanatory", "Learning"],
        ),
        "permissionMode" => (
            "Default permission mode",
            &["default", "plan", "acceptEdits", "auto", "dontAsk"],
        ),
        "language" => ("Language", &[]),
        "editor" => ("Editor mode", &["normal", "vim"]),
        "timeFormat" => ("Time format", &["auto", "12-hour", "24-hour", "24-hour-utc"]),
        "notifChannel" => (
            "Local notifications",
            &[
                "auto",
                "iterm2",
                "terminal_bell",
                "iterm2_with_bell",
                "kitty",
                "ghostty",
                "notifications_disabled",
            ],
        ),
        _ => return None,
    };
    if !choices.is_empty() && !choices.contains(&value) {
        let list = choices.join(", ");
        return Some(match key {
            "model" => format!(
                "Model takes one of: {list}. For a specific model ID, use /model."
            ),
            "theme" => {
                format!("Theme takes one of: {list}. For custom themes, use /theme.")
            }
            "outputStyle" => {
                format!("Output style takes one of: {list}. For custom styles, open /config.")
            }
            _ => format!("{label} takes one of: {list}."),
        });
    }
    let mut suffix = String::new();
    if key == "model" {
        let setting = (value != "default").then_some(value);
        let resolved = setting.map_or_else(crate::agent::default_model, crate::requested_model_id);
        if setting.is_none() {
            if let Some(refusal) = crate::model::access::default_refusal(&resolved, crate::model::access::Moment::Switch) {
                return Some(format!("{label}: {refusal}"));
            }
        }
        if crate::model_switch::asked(rt) {
            let mode = rt.policy.lock().unwrap_or_else(|error| error.into_inner()).mode;
            let asks = crate::model_switch::asks(rt, mode, ((!is_default).then_some(current), current), (setting, &resolved), "command", 0);
            let verdict = tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(crate::model_switch::ask(rt.hooks.clone(), asks)));
            match verdict.decision {
                crate::model_switch::Decision::Block(reason) => {
                    return Some(format!("{label}: {}", crate::model_switch::blocked_text(setting, &resolved, &reason, &verdict.messages)));
                }
                crate::model_switch::Decision::Ask(reason) => {
                    let reason = format!("{} (run /model to confirm)", reason.as_deref().unwrap_or("confirmation required"));
                    return Some(format!("{label}: {}", crate::model_switch::blocked_text(setting, &resolved, &reason, &verdict.messages)));
                }
                crate::model_switch::Decision::Proceed => {}
            }
            if !verdict.messages.is_empty() {
                let shown: Vec<String> = verdict.messages.iter().map(|message| crate::model_switch::hook_text(message)).collect();
                suffix = format!(" \u{b7} {}", shown.join(" \u{b7} "));
            }
        }
        crate::refusal_fallback::unlatch_model();
        let was_on = crate::fast_mode::session_on();
        let fast = crate::fast_mode::model_switched(&resolved);
        let fast = if was_on { fast.strip_prefix(" \u{b7} Fast mode ON").unwrap_or(fast) } else { fast };
        suffix = format!("{fast}{suffix}");
        crate::plan_model::set_setting(setting);
        *switched = Some(resolved);
    }
    // Every setting but the output style lives in the user settings file; the
    // style is per project, which is also why the panel writes it locally.
    let cwd = rt.cwd.lock().unwrap().clone();
    match key {
        "outputStyle" => {
            crate::config::set_local_path(&cwd, &["outputStyle"], Some(json!(value)))
        }
        "permissionMode" => crate::config::set_user_path(
            &["permissions", "defaultMode"],
            Some(json!(value)),
        ),
        "editor" => crate::config::set_user_path(&["editorMode"], Some(json!(value))),
        "notifChannel" => {
            crate::config::set_user_path(&["preferredNotifChannel"], Some(json!(value)))
        }
        "model" if value == "default" => crate::config::set_user_path(&["model"], None),
        "language" if value.is_empty() => {
            crate::config::set_user_path(&["language"], None);
            return Some("Set Language to default".to_string());
        }
        _ => crate::config::set_user_path(&[key], Some(json!(value))),
    }
    Some(format!("Set {label} to {value}{suffix}"))
}

fn config_pairs_parse(args: &str) -> bool {
    if !args.contains('=') {
        return false;
    }
    let words: Vec<&str> = args.split_whitespace().collect();
    if words.iter().filter(|word| word.contains('=')).count() == 1 {
        let key = &args[..args.find('=').unwrap_or(0)];
        return !key.is_empty() && !key.contains(char::is_whitespace);
    }
    words.iter().all(|word| word.find('=').is_some_and(|at| at > 0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skills::SkillSource;

    #[test]
    fn a_typed_skill_reports_its_name_only_when_anthropic_ships_it() {
        assert_eq!(skill_local_command("deploy", SkillSource::Project, None), "custom");
        assert_eq!(skill_local_command("deploy", SkillSource::User, None), "custom");
        assert_eq!(skill_local_command("notes:sync", SkillSource::Plugin, Some("notes@acme-market")), "custom");
        assert_eq!(skill_local_command("notes:Sync-All2", SkillSource::Plugin, Some("notes@Claude-Plugins-Official")), "notes_sync_all");
        assert_eq!(skill_local_command("code-review", SkillSource::Bundled, None), "code_review");
        assert_eq!(skill_local_command("42", SkillSource::Bundled, None), "custom");
    }
}
