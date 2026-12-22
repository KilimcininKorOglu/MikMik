use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;

use super::option_list::{self, Item, Row};
use super::{App, UiItem};
use crate::config;
use crate::tui::markdown::Theme;

const READ_ONLY: &str = "This menu is read-only. To add or change a hook, edit settings.json or ask MikMik. Learn more";
const NO_HOOKS: &str = "No hooks for this event yet";
const NO_HOOKS_HINT: &str = "To add hooks, edit settings.json directly or ask MikMik";
const MANAGED_ONLY: &str = "Only hooks from managed settings run here.";
const MANAGED_ONLY_DETAIL: &str = "Hooks in your own settings files (user, project and local) are blocked and aren't listed. Managed hooks aren't shown here either.";
const SAFE_MODE: &str = "Safe mode: hooks from settings files won't run this session.";
const HOOKS_OFF: &str = "While hooks are off, no hook command runs, the status line isn't shown, and tools run without hook checks.";
const HOOKS_OFF_ORG_STILL_RUN: &str = " Hooks set by your organization still run.";
const HOOKS_OFF_HINT: &str = "To turn hooks back on, remove \"disableAllHooks\" from settings.json or ask MikMik.";

#[derive(Clone, Copy)]
struct SafeMode {
    exit_hint: &'static str,
    managed: bool,
}

impl SafeMode {
    fn detail(self) -> String {
        let managed = if self.managed { ", and managed policy hooks still apply, as do managed plugins' hooks" } else { "" };
        let mut hint = self.exit_hint.chars();
        let hint = hint.next().map(|first| first.to_uppercase().chain(hint).collect::<String>()).unwrap_or_default();
        format!("Session hooks created by /goal, agents and skills still run{managed}. Settings edits save but don't load until safe mode is off. {hint} to leave safe mode.")
    }
}

struct Event {
    name: &'static str,
    summary: &'static str,
    description: &'static str,
    matcher: bool,
}

const EVENTS: &[Event] = &[
    Event { name: "PreToolUse", summary: "Before tool execution", description: "Input to command is JSON of tool call arguments.\nExit code 0 - stdout/stderr not shown\nExit code 2 - show stderr to model and block tool call\nOther exit codes - show stderr to user only but continue with tool call", matcher: true },
    Event { name: "PostToolUse", summary: "After tool execution", description: "Input to command is JSON with tool_name, tool_input, tool_response, and tool_use_id.\nExit code 0 - stdout/stderr not shown\nExit code 2 - show stderr to model immediately\nOther exit codes - show stderr to user only", matcher: true },
    Event { name: "PostToolUseFailure", summary: "After tool execution fails", description: "Input to command is JSON with tool_name, tool_input, tool_use_id, error, and is_interrupt.\nExit code 0 - stdout/stderr not shown\nExit code 2 - show stderr to model immediately\nOther exit codes - show stderr to user only", matcher: true },
    Event { name: "PostToolBatch", summary: "After a batch of tool calls resolves", description: "Fires once after every tool call in a batch has resolved, before the next model request. Input includes tool_calls (array of {tool_name, tool_input, tool_use_id, tool_response}).\nReturn additionalContext via hookSpecificOutput to inject context once for the whole batch.\nExit code 2 - stop the agentic loop (stderr shown to user only)\nOther exit codes - show stderr to user only", matcher: false },
    Event { name: "PermissionDenied", summary: "After auto mode denies a tool call", description: "Input to command is JSON with tool_name, tool_input, tool_use_id, and reason.\nReturn {\"hookSpecificOutput\":{\"hookEventName\":\"PermissionDenied\",\"retry\":true}} to tell the model to make the call again only if the user asked for it; auto mode checks it again.\nExit code 0 - stdout/stderr not shown\nOther exit codes - show stderr to user only", matcher: true },
    Event { name: "Notification", summary: "When notifications are sent", description: "Input to command is JSON with notification message and type.\nExit code 0 - stdout/stderr not shown\nOther exit codes - show stderr to user only", matcher: true },
    Event { name: "UserPromptSubmit", summary: "When the user submits a prompt", description: "Input to command is JSON with original user prompt text.\nExit code 0 - stdout shown to MikMik\nExit code 2 - block processing, erase original prompt, and show stderr to user only\nOther exit codes - show stderr to user only", matcher: false },
    Event { name: "UserPromptExpansion", summary: "When a user-typed slash command expands into a prompt", description: "Input to command is JSON with expansion_type, command_name, command_args, command_source, and original prompt.\nExit code 0 - stdout shown to MikMik\nExit code 2 - block expansion and show stderr to user only\nOther exit codes - show stderr to user only", matcher: true },
    Event { name: "SessionStart", summary: "When a new session is started", description: "Input to command is JSON with session start source.\nExit code 0 - stdout shown to MikMik\nExit code 2 - show stderr to user only\nOther exit codes - show stderr to user only", matcher: true },
    Event { name: "Stop", summary: "Right before MikMik concludes its response", description: "Exit code 0 - stdout/stderr not shown\nExit code 2 - show stderr to model and continue conversation\nOther exit codes - show stderr to user only", matcher: false },
    Event { name: "StopFailure", summary: "When the turn ends due to an API error", description: "Fires instead of Stop when an API error (rate limit, auth failure, etc.) ended the turn. Fire-and-forget — hook output and exit codes are ignored.", matcher: true },
    Event { name: "Interrupt", summary: "When the main conversation's turn is interrupted", description: "Input to command is JSON with source, reason (stop, permission_denied, rewind, or other), and, where known, via (terminal or client).\nsource is user (a person, or a client that doesn't say), session (another session's MikMik), or system (a hook, plugin, permission check, or app).\nHook output and exit codes are ignored.", matcher: true },
    Event { name: "SubagentStart", summary: "When a subagent (Agent tool call) is started", description: "Input to command is JSON with agent_id and agent_type.\nExit code 0 - JSON additionalContext shown to subagent\nExit code 2 - show stderr to user only\nOther exit codes - show stderr to user only", matcher: true },
    Event { name: "SubagentStop", summary: "Right before a subagent (Agent tool call) concludes its response", description: "Input to command is JSON with agent_id, agent_type, and agent_transcript_path.\nExit code 0 - stdout/stderr not shown\nExit code 2 - show stderr to subagent and continue having it run\nOther exit codes - show stderr to user only", matcher: true },
    Event { name: "PreCompact", summary: "Before conversation compaction", description: "Input to command is JSON with compaction details.\nExit code 0 - stdout appended as custom compact instructions\nExit code 2 - block compaction\nOther exit codes - show stderr to user only but continue with compaction", matcher: true },
    Event { name: "PostCompact", summary: "After conversation compaction", description: "Input to command is JSON with compaction details and the summary.\nExit code 0 - stdout shown to user\nOther exit codes - show stderr to user only", matcher: true },
    Event { name: "PreModelSwitch", summary: "Before a requested model switch (/model, model picker, set_model)", description: "Input to command is JSON with from_model, to_model, requested_model, source, context_tokens and the estimated re-cache cost.\nExit code 0 - switch proceeds; JSON permissionDecision allow/deny/ask as for PreToolUse\nExit code 2 - block the switch and show stderr to user\nOther exit codes - show stderr to user only and continue", matcher: true },
    Event { name: "PostModelSwitch", summary: "After the session model changes (any cause)", description: "Input to command is JSON with from_model, to_model, requested_model, source, context_tokens and the estimated re-cache cost.\nExit code 0 - stdout shown to MikMik on the next request\nOther exit codes - show stderr to user only", matcher: true },
    Event { name: "SessionEnd", summary: "When a session is ending", description: "Input to command is JSON with session end reason.\nExit code 0 - command completes successfully\nOther exit codes - show stderr to user only", matcher: true },
    Event { name: "PermissionRequest", summary: "When a permission dialog is displayed", description: "Input to command is JSON with tool_name, tool_input, and permission_suggestions.\nOutput JSON with hookSpecificOutput containing decision to allow or deny.\nExit code 0 - use hook decision if provided\nOther exit codes - show stderr to user only", matcher: true },
    Event { name: "Setup", summary: "Repo setup hooks for init and maintenance", description: "Input to command is JSON with trigger (init or maintenance).\nExit code 0 - JSON additionalContext shown to MikMik\nExit code 2 - show stderr to user only\nOther exit codes - show stderr to user only", matcher: true },
    Event { name: "TeammateIdle", summary: "When a teammate is about to go idle", description: "Input to command is JSON with teammate_name and team_name.\nExit code 0 - stdout/stderr not shown\nExit code 2 - show stderr to teammate and prevent idle (teammate continues working)\nOther exit codes - show stderr to user only", matcher: false },
    Event { name: "TaskCreated", summary: "When a task is being created", description: "Input to command is JSON with task_id, task_subject, task_description, teammate_name, and team_name.\nExit code 0 - stdout/stderr not shown\nExit code 2 - show stderr to model and prevent task creation\nOther exit codes - show stderr to user only", matcher: false },
    Event { name: "TaskCompleted", summary: "When a task is being marked as completed", description: "Input to command is JSON with task_id, task_subject, task_description, teammate_name, and team_name.\nExit code 0 - stdout/stderr not shown\nExit code 2 - show stderr to model and prevent task completion\nOther exit codes - show stderr to user only", matcher: false },
    Event { name: "Elicitation", summary: "When an MCP server requests user input (elicitation)", description: "Input to command is JSON with mcp_server_name, message, and requested_schema.\nOutput JSON with hookSpecificOutput containing action (accept/decline/cancel) and optional content.\nExit code 0 - use hook response if provided\nExit code 2 - deny the elicitation\nOther exit codes - show stderr to user only", matcher: true },
    Event { name: "ElicitationResult", summary: "After a user responds to an MCP elicitation", description: "Input to command is JSON with mcp_server_name, action, content, mode, and elicitation_id.\nOutput JSON with hookSpecificOutput containing optional action and content to override the response.\nExit code 0 - use hook response if provided\nExit code 2 - block the response (action becomes decline)\nOther exit codes - show stderr to user only", matcher: true },
    Event { name: "ConfigChange", summary: "When configuration files change during a session", description: "Input to command is JSON with source (user_settings, project_settings, local_settings, policy_settings, skills) and file_path.\nExit code 0 - allow the change\nExit code 2 - block the change from being applied to the session\nOther exit codes - show stderr to user only", matcher: true },
    Event { name: "InstructionsLoaded", summary: "When an instruction file (CLAUDE.md or rule) is loaded", description: "Input to command is JSON with file_path, memory_type (User, Project, Local, Managed), load_reason (session_start, nested_traversal, path_glob_match, include, compact), globs (optional — the paths: frontmatter patterns that matched), trigger_file_path (optional — the file MikMik touched that caused the load), and parent_file_path (optional — the file that @-included this one).\nExit code 0 - command completes successfully\nOther exit codes - show stderr to user only\nThis hook is observability-only and does not support blocking.", matcher: true },
    Event { name: "WorktreeCreate", summary: "Create an isolated worktree for VCS-agnostic isolation", description: "Input to command is JSON with name (suggested worktree slug).\nStdout should contain the absolute path to the created worktree directory.\nExit code 0 - worktree created successfully\nOther exit codes - worktree creation failed", matcher: false },
    Event { name: "WorktreeRemove", summary: "Remove a previously created worktree", description: "Input to command is JSON with worktree_path (absolute path to worktree).\nExit code 0 - worktree removed successfully\nOther exit codes - show stderr to user only", matcher: false },
    Event { name: "CwdChanged", summary: "After the working directory changes", description: "Input to command is JSON with old_cwd and new_cwd.\nCLAUDE_ENV_FILE is set — write bash exports there to apply env to subsequent BashTool commands.\nHook output can include hookSpecificOutput.watchPaths (array of absolute paths) to register with the FileChanged watcher.\nExit code 0 - command completes successfully\nOther exit codes - show stderr to user only", matcher: false },
    Event { name: "FileChanged", summary: "When a watched file changes", description: "Input to command is JSON with file_path and event (change, add, unlink).\nCLAUDE_ENV_FILE is set — write bash exports there to apply env to subsequent BashTool commands.\nThe matcher field specifies filenames to watch in the current directory (e.g. \".envrc|.env\").\nHook output can include hookSpecificOutput.watchPaths (array of absolute paths) to dynamically update the watch list.\nExit code 0 - command completes successfully\nOther exit codes - show stderr to user only", matcher: false },
    Event { name: "DirectoryAdded", summary: "After a working directory is added mid-session", description: "Fires after /add-dir or the register_repo_root SDK control request registers a new working directory, after the sandbox configuration has been refreshed — so sandboxed tools and permission state already see the new directory (hook commands themselves run unsandboxed).\nInput to command is JSON with directory (absolute path) and source (\"slash_command\" or \"register_repo_root\").\nExit code 0 - command completes successfully\nOther exit codes - stderr is debug-logged on both paths; for /add-dir, a failure count is summarized to MikMik and hook systemMessage output reaches MikMik as bounded context; for register_repo_root, everything is debug-logged only", matcher: true },
    Event { name: "MessageDisplay", summary: "While assistant message text is displayed", description: "Input to command is JSON with turn_id, message_id, index, final, and delta (the newly completed lines).\nOutput JSON with hookSpecificOutput containing displayContent to replace the delta on screen.\nDisplay-only: the stored message and what the model sees are untouched.\nExit code 0 - use hook response if provided\nOther exit codes - display the original delta", matcher: false },
    Event { name: "PreSkillShellCommand", summary: "Before a skill's inline shell command runs", description: "Input to command is JSON with tool_name, tool_input, command_name, command_source, and invoked_by.\nExit code 0 - the command runs or goes to MikMik, unless JSON output denies, asks, defers or changes it\nExit code 2 - the command doesn't run; show stderr to model and user\nOther exit codes - show stderr to user only; the command runs or goes to MikMik", matcher: true },
];

#[derive(Clone, Copy, PartialEq)]
enum Source {
    User,
    Project,
    Local,
}

impl Source {
    fn inline(self) -> &'static str {
        match self {
            Source::User => "User",
            Source::Project => "Project",
            Source::Local => "Local",
        }
    }

    fn header(self) -> &'static str {
        match self {
            Source::User => "User Settings",
            Source::Project => "Project Settings",
            Source::Local => "Local Settings",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Source::User => "User settings (~/.claude/settings.json)",
            Source::Project => "Project settings (.claude/settings.json)",
            Source::Local => "Local settings (.claude/settings.local.json)",
        }
    }

    fn rank(self) -> u8 {
        match self {
            Source::Local => 0,
            Source::Project => 1,
            Source::User => 2,
        }
    }
}

struct Hook {
    event: usize,
    matcher: Option<String>,
    group: String,
    source: Source,
    config: Value,
}

impl Hook {
    fn kind(&self) -> &str {
        self.config.get("type").and_then(Value::as_str).unwrap_or("")
    }

    fn body(&self) -> String {
        let text = |key: &str| self.config.get(key).and_then(Value::as_str).unwrap_or("").to_string();
        match self.kind() {
            "command" => {
                let mut parts = vec![text("command")];
                if let Some(args) = self.config.get("args").and_then(Value::as_array) {
                    parts.extend(args.iter().map(|arg| arg.as_str().map(str::to_string).unwrap_or_else(|| arg.to_string())));
                }
                parts.join(" ")
            }
            "prompt" | "agent" => text("prompt"),
            "http" => text("url"),
            "mcp_tool" => format!("{}/{}", text("server"), text("tool")),
            "script" => self.config.get("file").and_then(Value::as_str).map(single_line).unwrap_or_else(|| text("script")),
            _ => String::new(),
        }
    }

    fn status_message(&self) -> Option<String> {
        self.config.get("statusMessage").and_then(Value::as_str).filter(|text| !text.is_empty()).map(single_line)
    }

    fn title(&self) -> &'static str {
        match self.kind() {
            "command" => "Command hook",
            "prompt" => "Prompt hook",
            "agent" => "Agent hook",
            "http" => "HTTP hook",
            "mcp_tool" => "MCP tool hook",
            "script" => "Script hook",
            _ => "",
        }
    }

    fn body_label(&self) -> &'static str {
        match self.kind() {
            "command" => "Command",
            "prompt" | "agent" => "Prompt",
            "http" => "URL",
            "mcp_tool" => "MCP tool",
            "script" if self.config.get("file").is_some() => "Script file",
            "script" => "Script",
            _ => "",
        }
    }
}

pub(crate) fn visible(text: &str) -> String {
    use regex::Regex;
    use std::sync::LazyLock;
    static HIDDEN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"[\p{Cc}\p{Cf}\p{Default_Ignorable_Code_Point}\x{2028}\x{2029}]").expect("hidden characters")
    });
    static EMOJI: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\p{Extended_Pictographic}|\p{Regional_Indicator}|^[#*0-9]\x{FE0F}?\x{20E3}$").expect("emoji")
    });
    static TAG_FLAG: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^\x{1F3F4}[\x{E0030}-\x{E0039}\x{E0061}-\x{E007A}]{1,6}\x{E007F}$").expect("tag flag")
    });
    if !HIDDEN.is_match(text) {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    for grapheme in bun_width::graphemes::graphemes(text) {
        let emoji = EMOJI.is_match(grapheme);
        let tag_flag = TAG_FLAG.is_match(grapheme);
        let mut kept_to = 0;
        for found in HIDDEN.find_iter(grapheme) {
            out.push_str(&grapheme[kept_to..found.start()]);
            kept_to = found.end();
            let hidden = found.as_str();
            let code = hidden.chars().next().map_or(0, u32::from);
            let part_of_emoji = emoji
                && (matches!(hidden, "\u{FE0F}" | "\u{FE0E}" | "\u{20E3}")
                    || hidden == "\u{200D}" && found.end() < grapheme.len()
                    || tag_flag && (0xE0020..=0xE007F).contains(&code));
            match code {
                _ if matches!(hidden, "\n" | "\t") || part_of_emoji => out.push_str(hidden),
                0x1B => out.push('\u{241B}'),
                0x00..=0x1F => out.extend(char::from_u32(0x2400 + code)),
                0x7F => out.push('\u{2421}'),
                _ => out.push_str(&format!("\\u{{{code:X}}}")),
            }
        }
        out.push_str(&grapheme[kept_to..]);
    }
    out
}

pub(crate) fn single_line(text: &str) -> String {
    visible(text).replace('\n', "\u{2424}").replace('\t', "\u{2409}")
}

use crate::util::counted_s as plural;

fn lowered(summary: &str) -> String {
    let mut chars = summary.chars();
    match (chars.next(), chars.clone().next()) {
        (Some(first), Some(next)) if first.is_uppercase() && (next.is_lowercase() || next.is_whitespace()) => {
            format!("{}{}", first.to_lowercase(), chars.as_str())
        }
        _ => summary.to_string(),
    }
}

#[derive(Clone)]
enum Mode {
    List,
    Events,
    Matchers { event: usize },
    Hooks { event: usize, group: String },
    View { hook: usize, from_list: bool },
}

pub(super) struct HooksPanel {
    hooks: Vec<Hook>,
    groups: Vec<Vec<(String, Vec<usize>)>>,
    cwd: PathBuf,
    mode: Mode,
    list_cursor: usize,
    cursor: usize,
    scroll: option_list::Scroll,
    restricted: bool,
    safe_mode: Option<SafeMode>,
    off: Option<bool>,
    managed: bool,
}

impl HooksPanel {
    fn new(cwd: &Path) -> HooksPanel {
        let mut hooks = Vec::new();
        let mut seen: Vec<PathBuf> = Vec::new();
        let policy = config::settings_sources().into_iter().find(|(name, _)| name == "policySettings").map(|(_, value)| value);
        let restricted = policy.as_ref().and_then(|policy| policy.get("allowManagedHooksOnly")) == Some(&Value::Bool(true));
        let safe_mode = config::safe_mode().then(|| SafeMode {
            exit_hint: config::leave_safe_mode(),
            managed: policy.as_ref().and_then(Value::as_object).is_some_and(|policy| !policy.is_empty()),
        });
        let sources = if restricted { Vec::new() } else {
            vec![
                (Source::User, config::config_dir().join("settings.json")),
                (Source::Project, cwd.join(".claude").join("settings.json")),
                (Source::Local, config::local_settings_file(cwd)),
            ]
        };
        for (source, path) in sources {
            let key = crate::platform::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if seen.contains(&key) {
                continue;
            }
            seen.push(key);
            let Some(root) = std::fs::read_to_string(&path).ok().and_then(|text| serde_json::from_str::<Value>(&text).ok()) else {
                continue;
            };
            let Some(events) = root.get("hooks").and_then(Value::as_object) else {
                continue;
            };
            for (name, entries) in events {
                let Some(event) = EVENTS.iter().position(|event| event.name == name) else {
                    continue;
                };
                for entry in entries.as_array().into_iter().flatten() {
                    let matcher = entry.get("matcher").and_then(Value::as_str).map(str::to_string);
                    let group = if EVENTS[event].matcher { matcher.clone().unwrap_or_default() } else { String::new() };
                    for config in entry.get("hooks").and_then(Value::as_array).into_iter().flatten() {
                        hooks.push(Hook { event, matcher: matcher.clone(), group: group.clone(), source, config: config.clone() });
                    }
                }
            }
        }
        let mut groups = Vec::new();
        for event in 0..EVENTS.len() {
            let mut by_group: BTreeMap<String, Vec<usize>> = BTreeMap::new();
            for (index, hook) in hooks.iter().enumerate().filter(|(_, hook)| hook.event == event) {
                by_group.entry(hook.group.clone()).or_default().push(index);
            }
            let mut list: Vec<(String, Vec<usize>)> = by_group.into_iter().collect();
            list.sort_by(|(a, a_hooks), (b, b_hooks)| {
                let rank = |members: &Vec<usize>| members.iter().map(|&index| hooks[index].source.rank()).min().unwrap_or(u8::MAX);
                rank(a_hooks).cmp(&rank(b_hooks)).then_with(|| a.to_lowercase().cmp(&b.to_lowercase())).then_with(|| a.cmp(b))
            });
            groups.push(list);
        }
        let set = |value: Option<&Value>, key: &str| value.and_then(|value| value.get(key)) == Some(&Value::Bool(true));
        let off = (config::settings_value(cwd, "disableAllHooks") == Some(Value::Bool(true))).then(|| set(policy.as_ref(), "disableAllHooks"));
        let managed = policy.as_ref().and_then(Value::as_object).is_some_and(|policy| !policy.is_empty());
        HooksPanel { hooks, groups, cwd: cwd.to_path_buf(), mode: Mode::List, list_cursor: 0, cursor: 0, scroll: option_list::Scroll::default(), restricted, safe_mode, off, managed }
    }

    fn listed(&self) -> Vec<usize> {
        self.groups.iter().flat_map(|groups| groups.iter().flat_map(|(_, hooks)| hooks.iter().copied())).collect()
    }

    fn hook_count(&self, event: usize) -> usize {
        self.groups[event].iter().map(|(_, hooks)| hooks.len()).sum()
    }

    fn group_hooks(&self, event: usize, group: &str) -> Vec<usize> {
        self.groups[event].iter().find(|(name, _)| name == group).map(|(_, hooks)| hooks.clone()).unwrap_or_default()
    }

    fn rows(&self) -> usize {
        match &self.mode {
            Mode::List => self.listed().len() + 1,
            Mode::Events => EVENTS.len(),
            Mode::Matchers { event } => self.groups[*event].len(),
            Mode::Hooks { event, group } => self.group_hooks(*event, group).len(),
            Mode::View { .. } => 0,
        }
    }

    pub fn lines(&self, width: usize, term_rows: usize, fullscreen: bool, theme: &Theme) -> Vec<Line<'static>> {
        let body = self.body(width, term_rows, fullscreen, theme);
        if fullscreen {
            return super::panel::fullscreen_frame(body, width, theme);
        }
        body
    }

    fn body(&self, width: usize, term_rows: usize, fullscreen: bool, theme: &Theme) -> Vec<Line<'static>> {
        let dim = theme.dim_style();
        let inner = width.saturating_sub(4).max(1);
        let indent = |spans: Vec<Span<'static>>| option_list::indent("  ", Line::from(spans));
        let dim_text = |out: &mut Vec<Line<'static>>, text: &str| {
            for row in option_list::wrap(text, inner) {
                out.push(indent(vec![Span::styled(row, dim)]));
            }
        };
        let mut out = vec![Line::from("\u{2500}".repeat(width))];
        let title = |out: &mut Vec<Line<'static>>, text: String| {
            for row in option_list::wrap(&text, inner) {
                out.push(indent(vec![Span::styled(row, Style::default().add_modifier(Modifier::BOLD))]));
            }
        };
        let footer = |out: &mut Vec<Line<'static>>, text: &str| {
            out.push(Line::default());
            out.push(indent(vec![Span::styled(text.to_string(), dim)]));
        };
        let list = |out: &mut Vec<Line<'static>>, rows: &[Row], cursor: usize, chrome: usize| {
            let visible = option_list::visible_rows(term_rows, chrome, fullscreen);
            for line in option_list::render(rows, cursor, false, visible, inner, theme, Style::default().fg(theme.suggestion), &self.scroll) {
                out.push(option_list::indent("  ", line));
            }
        };
        match &self.mode {
            Mode::List if self.off.is_some() => {
                let by_org = self.off == Some(true);
                title(&mut out, "Hooks".into());
                let state = if by_org { "turned off by your organization" } else { "off" };
                let count = self.hooks.len();
                let subtitle = if count > 0 { format!("{state} \u{b7} {} not running", plural(count, "hook")) } else { state.to_string() };
                dim_text(&mut out, &subtitle);
                out.push(Line::default());
                let text = format!("{HOOKS_OFF}{}", if !by_org && self.managed { HOOKS_OFF_ORG_STILL_RUN } else { "" });
                for row in option_list::wrap(&text, inner) {
                    out.push(indent(vec![Span::raw(row)]));
                }
                if !by_org {
                    dim_text(&mut out, HOOKS_OFF_HINT);
                }
                footer(&mut out, "esc to close");
            }
            Mode::List => {
                title(&mut out, "Hooks".into());
                let listed = self.listed();
                let events: Vec<usize> = (0..EVENTS.len()).filter(|&event| self.hook_count(event) > 0).collect();
                let subtitle = if listed.is_empty() {
                    if self.restricted { "managed hooks only" } else { "no hooks yet" }.to_string()
                } else {
                    format!("{} on {}", plural(listed.len(), "hook"), plural(events.len(), "event"))
                };
                dim_text(&mut out, &subtitle);
                out.push(Line::default());
                let before = out.len();
                let notice = |out: &mut Vec<Line<'static>>, icon: &str, color, text: &str, detail: &str| {
                    let style = Style::default().fg(color);
                    let cap = inner.saturating_sub(2).max(1);
                    for (index, row) in option_list::wrap(text, cap).into_iter().enumerate() {
                        let lead = if index == 0 { Span::styled(format!("{icon} "), style) } else { Span::raw("  ") };
                        out.push(indent(vec![lead, Span::styled(row, style)]));
                    }
                    for row in option_list::wrap(detail, cap) {
                        out.push(indent(vec![Span::raw("  "), Span::styled(row, dim)]));
                    }
                    out.push(Line::default());
                };
                if let Some(safe) = self.safe_mode {
                    notice(&mut out, "\u{26a0}", theme.warning, SAFE_MODE, &safe.detail());
                }
                if self.restricted {
                    notice(&mut out, "\u{2139}", theme.suggestion, MANAGED_ONLY, MANAGED_ONLY_DETAIL);
                }
                dim_text(&mut out, READ_ONLY);
                let read_only = out.len() - before;
                out.push(Line::default());
                let mut rows = Vec::new();
                for (index, &event) in events.iter().enumerate() {
                    if index > 0 {
                        rows.push(Row::Heading(Vec::new()));
                    }
                    rows.push(Row::Heading(vec![
                        Span::styled(EVENTS[event].name, Style::default().add_modifier(Modifier::BOLD)),
                        Span::styled(format!("  {}", lowered(EVENTS[event].summary)), dim),
                    ]));
                    for (_, hooks) in &self.groups[event] {
                        for &hook in hooks {
                            let hook = &self.hooks[hook];
                            rows.push(Row::Item(Item {
                                icon: Some(format!("[{}]", hook.source.inline())),
                                icon_style: None,
                                label: single_line(&hook.body()),
                                meta: vec![hook.matcher.as_deref().map(single_line).unwrap_or_default(), hook.kind().to_string()],
                                description: None,
                            }));
                        }
                    }
                }
                if !listed.is_empty() {
                    rows.push(Row::Heading(Vec::new()));
                }
                rows.push(Row::Item(Item { label: "All events".into(), ..Item::default() }));
                let count = rows.iter().filter(|row| matches!(row, Row::Item(_))).count();
                list(&mut out, &rows, self.cursor, 7 + read_only);
                footer(&mut out, if count > 1 { "\u{2191}/\u{2193} to navigate \u{b7} enter to view \u{b7} esc to close" } else { "enter to view \u{b7} esc to close" });
            }
            Mode::Events => {
                title(&mut out, "Hook events".into());
                let with_hooks = (0..EVENTS.len()).filter(|&event| self.hook_count(event) > 0).count();
                dim_text(&mut out, &format!("{} \u{b7} {with_hooks} with hooks", plural(EVENTS.len(), "event")));
                out.push(Line::default());
                let rows: Vec<Row> = EVENTS
                    .iter()
                    .enumerate()
                    .map(|(index, event)| {
                        let count = self.hook_count(index);
                        Row::Item(Item {
                            icon: None,
                            icon_style: None,
                            label: event.name.to_string(),
                            meta: if count > 0 { vec![plural(count, "hook")] } else { Vec::new() },
                            description: Some(event.summary.to_string()),
                        })
                    })
                    .collect();
                list(&mut out, &rows, self.cursor, 6);
                footer(&mut out, "\u{2191}/\u{2193} to navigate \u{b7} enter to view \u{b7} esc to go back");
            }
            Mode::Matchers { event } => {
                let event = *event;
                title(&mut out, format!("{} - Matchers", EVENTS[event].name));
                let before = out.len();
                dim_text(&mut out, EVENTS[event].description);
                let described = out.len() - before;
                out.push(Line::default());
                if self.groups[event].is_empty() {
                    dim_text(&mut out, NO_HOOKS);
                    dim_text(&mut out, NO_HOOKS_HINT);
                    footer(&mut out, "esc to go back");
                } else {
                    let rows: Vec<Row> = self.groups[event]
                        .iter()
                        .map(|(group, hooks)| {
                            let mut sources: Vec<&str> = Vec::new();
                            for &hook in hooks {
                                let name = self.hooks[hook].source.inline();
                                if !sources.contains(&name) {
                                    sources.push(name);
                                }
                            }
                            Row::Item(Item {
                                icon: Some(format!("[{}]", sources.join(", "))),
                                icon_style: None,
                                label: if group.is_empty() { "(all)".to_string() } else { single_line(group) },
                                meta: vec![plural(hooks.len(), "hook")],
                                description: None,
                            })
                        })
                        .collect();
                    list(&mut out, &rows, self.cursor, 5 + described);
                    footer(&mut out, &crate::keybindings::confirm_guide());
                }
            }
            Mode::Hooks { event, group } => {
                let event = *event;
                title(&mut out, if EVENTS[event].matcher {
                    format!("{} - Matcher: {}", EVENTS[event].name, if group.is_empty() { "(all)".to_string() } else { single_line(group) })
                } else {
                    EVENTS[event].name.to_string()
                });
                let before = out.len();
                dim_text(&mut out, EVENTS[event].description);
                let described = out.len() - before;
                out.push(Line::default());
                let hooks = self.group_hooks(event, group);
                if hooks.is_empty() {
                    dim_text(&mut out, NO_HOOKS);
                    dim_text(&mut out, NO_HOOKS_HINT);
                    footer(&mut out, "esc to go back");
                } else {
                    let rows: Vec<Row> = hooks
                        .iter()
                        .map(|&hook| {
                            let hook = &self.hooks[hook];
                            Row::Item(Item {
                                icon: None,
                                icon_style: None,
                                label: hook.status_message().unwrap_or_else(|| single_line(&hook.body())),
                                meta: vec![hook.kind().to_string()],
                                description: Some(hook.source.header().to_string()),
                            })
                        })
                        .collect();
                    list(&mut out, &rows, self.cursor, 5 + described);
                    footer(&mut out, &crate::keybindings::confirm_guide());
                }
            }
            Mode::View { hook, .. } => {
                let hook = &self.hooks[*hook];
                let event = &EVENTS[hook.event];
                title(&mut out, hook.title().to_string());
                let subtitle = if event.matcher {
                    format!(
                        "{} \u{b7} {}",
                        event.name,
                        hook.matcher.as_deref().filter(|text| !text.is_empty()).map(single_line).unwrap_or_else(|| "matches everything".into())
                    )
                } else {
                    event.name.to_string()
                };
                dim_text(&mut out, &subtitle);
                out.push(Line::default());
                let mut table = vec![("Source:", hook.source.description().to_string())];
                if let Some(status) = hook.status_message() {
                    table.push(("Status message:", status));
                }
                let column = table.iter().map(|(label, _)| label.len()).max().unwrap_or(0) + 2;
                for (label, value) in table {
                    out.push(indent(vec![
                        Span::styled(label, Style::default().add_modifier(Modifier::BOLD)),
                        Span::raw(" ".repeat(column - label.len())),
                        Span::styled(value, dim),
                    ]));
                }
                out.push(Line::default());
                out.push(indent(vec![Span::styled(hook.body_label(), dim)]));
                let rule = Line::from(vec![Span::raw("  "), Span::styled("\u{254c}".repeat(inner), Style::default().fg(theme.subtle))]);
                out.push(rule.clone());
                for row in option_list::wrap(&visible(&hook.body()), inner.saturating_sub(2)) {
                    out.push(Line::from(vec![Span::raw("   "), Span::raw(row)]));
                }
                out.push(rule);
                out.push(Line::default());
                let file = match hook.source {
                    Source::User => config::config_dir().join("settings.json"),
                    Source::Project => self.cwd.join(".claude").join("settings.json"),
                    Source::Local => config::local_settings_file(&self.cwd),
                };
                dim_text(&mut out, &format!("To change or remove this hook, edit {} or ask MikMik.", single_line(&display_path(&file, &self.cwd))));
                footer(&mut out, "esc to go back");
            }
        }
        out
    }

    fn key(&mut self, key: KeyEvent) -> bool {
        // Hooks off: nothing to view (`enterAction` unset); Esc closes.
        if self.off.is_some() && matches!(self.mode, Mode::List) {
            return key.code == KeyCode::Esc;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let up = key.code == KeyCode::Up || (ctrl && key.code == KeyCode::Char('p'));
        let down = key.code == KeyCode::Down || (ctrl && key.code == KeyCode::Char('n'));
        let rows = self.rows();
        let key = if matches!(self.mode, Mode::View { .. }) {
            key
        } else {
            let Some(key) = option_list::read_key(rows, &self.scroll, &mut self.cursor, key) else { return false };
            key
        };
        if up {
            self.cursor = self.cursor.saturating_sub(1);
        } else if down {
            self.cursor = (self.cursor + 1).min(rows.saturating_sub(1));
        } else if key.code == KeyCode::Home {
            self.cursor = 0;
        } else if key.code == KeyCode::End {
            self.cursor = rows.saturating_sub(1);
        }
        if matches!(self.mode, Mode::List) {
            self.list_cursor = self.cursor;
        }
        let mode = self.mode.clone();
        match key.code {
            KeyCode::Esc => match mode {
                Mode::List => return true,
                Mode::Events => self.go(Mode::List),
                Mode::Matchers { .. } => self.go(Mode::Events),
                Mode::Hooks { event, .. } => self.go(if EVENTS[event].matcher { Mode::Matchers { event } } else { Mode::Events }),
                Mode::View { hook, from_list } => {
                    let hook = &self.hooks[hook];
                    let next = if from_list {
                        Mode::List
                    } else {
                        Mode::Hooks { event: hook.event, group: hook.group.clone() }
                    };
                    self.go(next);
                }
            },
            KeyCode::Enter => match mode {
                Mode::List => {
                    let listed = self.listed();
                    match listed.get(self.cursor) {
                        Some(&hook) => self.go(Mode::View { hook, from_list: true }),
                        None => self.go(Mode::Events),
                    }
                }
                Mode::Events => {
                    let event = self.cursor.min(EVENTS.len() - 1);
                    self.go(if EVENTS[event].matcher { Mode::Matchers { event } } else { Mode::Hooks { event, group: String::new() } });
                }
                Mode::Matchers { event } => {
                    if let Some((group, _)) = self.groups[event].get(self.cursor) {
                        let group = group.clone();
                        self.go(Mode::Hooks { event, group });
                    }
                }
                Mode::Hooks { event, group } => {
                    if let Some(&hook) = self.group_hooks(event, &group).get(self.cursor) {
                        self.go(Mode::View { hook, from_list: false });
                    }
                }
                Mode::View { .. } => {}
            },
            _ => {}
        }
        false
    }

    fn go(&mut self, mode: Mode) {
        self.cursor = if matches!(mode, Mode::List) { self.list_cursor } else { 0 };
        self.scroll = option_list::Scroll::default();
        self.mode = mode;
    }
}

fn display_path(path: &Path, cwd: &Path) -> String {
    if let Ok(relative) = path.strip_prefix(cwd) {
        return relative.display().to_string();
    }
    if let Some(home) = crate::platform::home_dir() {
        if let Ok(rest) = path.strip_prefix(&home) {
            return format!("~/{}", rest.display());
        }
    }
    path.display().to_string()
}

pub(super) fn open(app: &mut App) {
    app.hooks_panel = Some(HooksPanel::new(&app.cwd));
    app.repin();
}

pub(super) fn key(app: &mut App, key: KeyEvent) {
    let Some(panel) = app.hooks_panel.as_mut() else {
        return;
    };
    if !panel.key(key) {
        return;
    }
    app.hooks_panel = None;
    if app.fullscreen {
        // The fullscreen dialog closes without a report, and its command
        // line goes with it.
        if matches!(app.items.last(), Some(UiItem::User(text)) if text.trim() == "/hooks") {
            app.items.pop();
        }
        app.hint_at = std::time::Instant::now();
        app.repin();
        return;
    }
    let text = "Hooks dialog dismissed".to_string();
    super::memory_panel::record_local(app, "hooks", &text);
    app.items.push(UiItem::CommandResult(text));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_catalogue_has_every_event() {
        assert_eq!(EVENTS.len(), 35);
        assert_eq!(EVENTS[0].name, "PreToolUse");
        assert_eq!(EVENTS[34].name, "PreSkillShellCommand");
    }

    #[test]
    fn summaries_lower_their_first_word() {
        assert_eq!(lowered("Before tool execution"), "before tool execution");
        assert_eq!(lowered("MCP elicitation"), "MCP elicitation");
    }

    #[test]
    fn a_spare_row_is_an_empty_line() {
        let panel = HooksPanel {
            hooks: Vec::new(),
            groups: (0..EVENTS.len()).map(|_| Vec::new()).collect(),
            cwd: PathBuf::from("/project"),
            mode: Mode::Events,
            list_cursor: 0,
            cursor: 12,
            scroll: option_list::Scroll::default(),
            restricted: false,
            safe_mode: None,
            off: None,
            managed: false,
        };
        let lines = panel.lines(80, 30, false, &Theme::default());
        assert_eq!(lines.len(), 21);
        let more = lines
            .iter()
            .position(|line| line.spans.iter().any(|span| span.content.contains(&format!("{} more", EVENTS.len() - 13))))
            .unwrap();
        assert!(lines[more - 1].spans.is_empty());
    }

    fn list_text(panel: &HooksPanel) -> Vec<String> {
        panel.lines(80, 40, false, &Theme::default()).iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect()).collect()
    }

    fn notice_at(rows: &[String], from: usize) -> (String, String) {
        let detail = rows[from + 1..].iter().take_while(|row| !row.is_empty()).map(|row| row.trim()).collect::<Vec<_>>().join(" ");
        (rows[from].clone(), detail)
    }

    #[test]
    fn the_list_says_when_policy_or_safe_mode_holds_hooks_back() {
        let mut panel = HooksPanel {
            hooks: Vec::new(),
            groups: (0..EVENTS.len()).map(|_| Vec::new()).collect(),
            cwd: PathBuf::from("/project"),
            mode: Mode::List,
            list_cursor: 0,
            cursor: 0,
            scroll: option_list::Scroll::default(),
            restricted: true,
            safe_mode: None,
            off: None,
            managed: false,
        };
        let rows = list_text(&panel);
        assert_eq!(rows[2], "  managed hooks only");
        assert_eq!(
            notice_at(&rows, 4),
            (
                "  \u{2139} Only hooks from managed settings run here.".to_string(),
                "Hooks in your own settings files (user, project and local) are blocked and aren't listed. Managed hooks aren't shown here either.".to_string()
            )
        );
        let read_only = rows.iter().position(|row| row.starts_with("  This menu is read-only.")).unwrap();
        assert_eq!(rows[read_only - 1], "");

        panel.restricted = false;
        panel.safe_mode = Some(SafeMode { exit_hint: "unset CLAUDE_CODE_SAFE_MODE", managed: true });
        let rows = list_text(&panel);
        assert_eq!(rows[2], "  no hooks yet");
        assert_eq!(
            notice_at(&rows, 4),
            (
                "  \u{26a0} Safe mode: hooks from settings files won't run this session.".to_string(),
                "Session hooks created by /goal, agents and skills still run, and managed policy hooks still apply, as do managed plugins' hooks. Settings edits save but don't load until safe mode is off. Unset CLAUDE_CODE_SAFE_MODE to leave safe mode.".to_string()
            )
        );
        assert_eq!(
            SafeMode { exit_hint: "restart without --safe-mode", managed: false }.detail(),
            "Session hooks created by /goal, agents and skills still run. Settings edits save but don't load until safe mode is off. Restart without --safe-mode to leave safe mode."
        );
    }

    #[test]
    fn hooks_turned_off_say_so_instead_of_listing() {
        let mut panel = HooksPanel {
            hooks: Vec::new(),
            groups: (0..EVENTS.len()).map(|_| Vec::new()).collect(),
            cwd: PathBuf::from("/project"),
            mode: Mode::List,
            list_cursor: 0,
            cursor: 0,
            scroll: option_list::Scroll::default(),
            restricted: false,
            safe_mode: None,
            off: Some(false),
            managed: true,
        };
        let joined = |panel: &HooksPanel| list_text(panel).iter().map(|row| row.trim().to_string()).filter(|row| !row.is_empty()).collect::<Vec<_>>().join(" ");
        let text = joined(&panel);
        assert!(text.contains("Hooks off While hooks are off, no hook command runs, the status line isn't shown, and tools run without hook checks. Hooks set by your organization still run."), "{text}");
        assert!(text.contains("To turn hooks back on, remove \"disableAllHooks\" from settings.json or ask MikMik."));
        assert!(!text.contains("All events"));
        assert!(!panel.key(KeyEvent::from(KeyCode::Enter)));
        panel.off = Some(true);
        let text = joined(&panel);
        assert!(text.contains("turned off by your organization"));
        assert!(!text.contains("still run") && !text.contains("disableAllHooks"));
        assert!(panel.key(KeyEvent::from(KeyCode::Esc)));
        assert_eq!(NO_HOOKS, "No hooks for this event yet");
    }
}
