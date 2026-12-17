use std::path::{Path, PathBuf};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;
use bun_width::CharWidth;

use super::markdown::Theme;
use crate::agent::{PermissionResponse, PermissionUpdate};
use crate::permissions::{Decision, Denial, Mode, PermissionPolicy, PromptGrant};

mod plan;
mod workflow;

pub(super) enum Edit {
    Script(String),
    Plan(PathBuf),
}

const ACCEPT_EDITS_LABEL: &str = "accept edits (auto-approve file edits and common file commands)";
const AUTO_NOTE: &str = "· auto mode handles these prompts for you";
const ACCEPT_PLACEHOLDER: &str = "and tell Claude what to do next";
const REJECT_PLACEHOLDER: &str = "and tell Claude what to do differently";
const PLAN_PLACEHOLDER: &str = "Tell Claude what to change";
const PLAN_FEEDBACK_HINT: &str = "shift+tab to approve with this feedback";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Seg {
    pub text: String,
    pub bold: bool,
    pub dim: bool,
}

fn plain(text: impl Into<String>) -> Seg {
    Seg { text: text.into(), bold: false, dim: false }
}

fn bold(text: impl Into<String>) -> Seg {
    Seg { text: text.into(), bold: true, dim: false }
}

fn dim(text: impl Into<String>) -> Seg {
    Seg { text: text.into(), bold: false, dim: true }
}

fn hook_reason(denial: &Denial, tool: &str, noun: &str, mode: Mode) -> Option<Reason> {
    if denial.reason_type != Some("hook") {
        return None;
    }
    let event = denial.code.strip_prefix("hook:").unwrap_or("PreToolUse");
    let text = denial.reason.as_deref().unwrap_or("");
    let mut segs = vec![plain("Hook "), bold(format!("{event}:{tool}")), plain(format!(" requires confirmation for this {noun}"))];
    segs.push(plain(if text.is_empty() { ".".to_string() } else { format!(":\n{text}") }));
    let source = denial.hook_source.as_deref();
    if let Some(source) = source {
        segs.push(plain(" "));
        segs.push(dim(format!("[{source}]")));
    }
    let config = match source {
        Some(source) if source.starts_with("plugin") => "plugin hooks.json to update hooks",
        Some(source) if source.starts_with("skill") => "SKILL.md to update hooks",
        _ => "settings.json to update hooks",
    };
    Some(Reason { segs, config: Some(config), tint: (mode == Mode::Auto).then_some(Tint::Warning) })
}

const RULES_HINT: &str = "/permissions to update rules";

fn rule_reason(rule: &crate::permissions::Rule, mode: Mode) -> Reason {
    let named = [bold(rule.raw.clone()), plain(format!(" from {}", crate::permissions::source_display(rule.source)))];
    let managed = rule.source == "policySettings";
    let (tail, config) = if mode == Mode::Auto && !managed {
        (" overrides auto mode.", Some("/permissions to let auto mode decide"))
    } else {
        (" says to ask.", (!managed).then_some(RULES_HINT))
    };
    let mut segs = vec![plain("Rule ")];
    segs.extend(named);
    segs.push(plain(tail));
    Reason { segs, config, tint: None }
}

fn consent_reason(denial: &Denial, tool: &str, noun: &str, mode: Mode) -> Option<Reason> {
    if let Some(hook) = hook_reason(denial, tool, noun, mode) {
        return Some(hook);
    }
    let text = denial.reason.clone()?;
    let words = |config| Some(Reason { segs: vec![plain(text.clone())], config, tint: None });
    match denial.reason_type {
        Some("classifier") => Some(Reason {
            segs: vec![plain(format!("Auto mode needs your confirmation for this {noun}.\n{}", crate::classifier::shown_reason(&text)))],
            config: None,
            tint: Some(Tint::Error),
        }),
        Some("other") | Some("safetyCheck") if text == "This command requires approval" => None,
        Some("other") | Some("safetyCheck") | Some("mode") => words(None),
        Some("workingDir") => words(Some(RULES_HINT)),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Effect {
    Once,
    Grant(Vec<PermissionUpdate>),
    Prefix,
    Reject,
    Toggle,
    ClearContext { mode: Mode, plan: String },
    Disabled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Amend {
    Accept,
    Reject,
    Plan,
}

#[derive(Debug, Clone)]
pub(super) struct Choice {
    pub label: Vec<Seg>,
    pub note: Option<&'static str>,
    pub effect: Effect,
    pub amend: Option<Amend>,
}

#[derive(Debug, Clone)]
pub(super) enum Body {
    Text { text: String, gutter: bool },
    Command { description: String, text: String, gutter: bool, shell: Shell },
    ToolUse(Box<ToolUse>),
    Skill { description: Option<String> },
    Fields(Vec<String>),
    Create { content: String, path: String },
    Patch { hunks: Vec<Value>, indent: usize, path: String, first_line: Option<String> },
    Chrome { notice: Option<String>, url: Option<(String, bool)> },
    Card(crate::tools::artifact_consent::Card),
    Workflow(Box<workflow::Workflow>),
    Host(String),
    Lead(String),
    ToolLine { text: String, fields: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Shell {
    Bash,
    PowerShell,
}

impl Shell {
    fn tool(self) -> &'static str {
        match self {
            Shell::Bash => "Bash",
            Shell::PowerShell => "PowerShell",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Entry {
    Inline { key: String, text: String },
    Block { key: String, text: String },
}

#[derive(Debug, Clone)]
pub(super) struct ToolUse {
    pub name: String,
    pub mcp: bool,
    pub description: String,
    pub args: Option<Value>,
    pub call: String,
    pub expanded: bool,
}

const ENTRY_COLUMNS: usize = 80;
const MOST_PARAMETERS: usize = 1000;
const LONGEST_VALUE: usize = 200_000;

impl ToolUse {
    fn content(columns: usize) -> usize {
        columns.saturating_sub(6).max(20)
    }

    fn description_rows(&self, columns: usize) -> (Vec<String>, bool) {
        let content = Self::content(columns);
        let width = if self.mcp { content.saturating_sub(2).max(10) } else { content };
        let rows: Vec<String> = wrap_reason(&[(self.description.clone(), Style::default())], width)
            .into_iter()
            .map(|row| row.iter().map(|span| span.content.as_ref()).collect())
            .collect();
        const SHOWN: usize = 2;
        if rows.len() <= SHOWN {
            return (rows, false);
        }
        if self.expanded {
            return (rows, true);
        }
        let mut kept: Vec<String> = rows[..SHOWN].to_vec();
        let last = kept.pop().unwrap_or_default();
        kept.push(end_cut(&format!("{last}\u{2026}"), width));
        (kept, true)
    }

    fn entries(input: &Value, columns: usize) -> Vec<Entry> {
        let unshown = |text: String| vec![Entry::Inline { key: "input".into(), text }];
        let Some(fields) = input.as_object() else {
            return unshown("(parameters are not an object \u{2014} deny unless expected)".into());
        };
        if fields.len() > MOST_PARAMETERS {
            return unshown(format!("({} parameters \u{2014} too many to show \u{2014} deny unless expected)", fields.len()));
        }
        let room = Self::content(columns);
        let fits = |key: &str, text: &str| bun_width::width(key) + 2 + bun_width::width(text) <= ENTRY_COLUMNS.min(room.saturating_sub(2));
        let place = |key: &str, inline: String, block: String| {
            if fits(key, &inline) { Entry::Inline { key: key.to_string(), text: inline } } else { Entry::Block { key: key.to_string(), text: block } }
        };
        let mut out = Vec::new();
        let mut long_keys = 0;
        let mut hidden_keys = 0;
        for (key, value) in fields {
            if key.encode_utf16().count() > LONGEST_VALUE {
                long_keys += 1;
                continue;
            }
            if key.chars().any(char::is_control) {
                hidden_keys += 1;
                continue;
            }
            match value {
                Value::String(text) => {
                    let units = text.encode_utf16().count();
                    if units > LONGEST_VALUE {
                        let note = format!("(value of {} characters cannot be shown \u{2014} deny unless expected)", group_thousands(units));
                        out.push(place(key, note.clone(), note));
                        continue;
                    }
                    let block = text.replace('\t', " ");
                    if text.contains('\n') || bun_width::width(text) > ENTRY_COLUMNS {
                        out.push(Entry::Block { key: key.clone(), text: block });
                        continue;
                    }
                    out.push(place(key, serde_json::to_string(text).unwrap_or_default(), block));
                }
                Value::Null | Value::Bool(_) | Value::Number(_) => {
                    let text = value.to_string();
                    out.push(place(key, text.clone(), text));
                }
                _ => {
                    let text = shown_value(value, 0);
                    if text.contains('\n') || !fits(key, &text) {
                        out.push(Entry::Block { key: key.clone(), text });
                    } else {
                        out.push(Entry::Inline { key: key.clone(), text });
                    }
                }
            }
        }
        if long_keys > 0 {
            let names = if long_keys == 1 { "name is" } else { "names are" };
            out.insert(0, Entry::Inline { key: "input".into(), text: format!("({long_keys} parameter {names} too large to show \u{2014} deny unless expected)") });
        }
        if hidden_keys > 0 {
            let names = if hidden_keys == 1 { "name" } else { "names" };
            out.push(Entry::Inline { key: "input".into(), text: format!("({hidden_keys} parameter {names} cannot be shown in full \u{2014} deny unless expected)") });
        }
        out
    }
}

fn group_thousands(count: usize) -> String {
    let digits = count.to_string();
    let mut out = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

fn shown_value(value: &Value, depth: usize) -> String {
    let inner = "  ".repeat(depth + 1);
    let outer = "  ".repeat(depth);
    match value {
        Value::String(text) => serde_json::to_string(text).unwrap_or_default(),
        Value::Array(items) if items.is_empty() => "[]".into(),
        Value::Object(fields) if fields.is_empty() => "{}".into(),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(|item| shown_value(item, depth + 1)).collect();
            let line = format!("[{}]", parts.join(", "));
            if parts.iter().all(|part| !part.contains('\n')) && bun_width::width(&line) <= ENTRY_COLUMNS {
                return line;
            }
            format!("[\n{}\n{outer}]", parts.iter().map(|part| format!("{inner}{part}")).collect::<Vec<_>>().join(",\n"))
        }
        Value::Object(fields) => {
            let parts: Vec<String> = fields.iter().map(|(key, item)| format!("{key}: {}", shown_value(item, depth + 1))).collect();
            let line = format!("{{ {} }}", parts.join(", "));
            if parts.iter().all(|part| !part.contains('\n')) && bun_width::width(&line) <= ENTRY_COLUMNS {
                return line;
            }
            format!("{{\n{}\n{outer}}}", parts.iter().map(|part| format!("{inner}{part}")).collect::<Vec<_>>().join(",\n"))
        }
        other => other.to_string(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum RequestSource {
    Workflow { name: Option<String>, stoppable: bool },
    Subagent { name: Option<String>, stoppable: bool },
    RemoteAgent,
    Plugin { name: Option<String> },
}

impl RequestSource {
    pub(super) fn label(&self) -> String {
        let named = |name: &Option<String>| {
            name.as_deref()
                .map(|name| name.replace('\t', " "))
                .map(|name| name.trim().to_string())
                .filter(|name| !name.is_empty())
                .map(|name| end_cut(&name, 24))
        };
        match self {
            RequestSource::Workflow { name, .. } => named(name).map_or_else(|| "from a workflow".to_string(), |name| format!("from the \"{name}\" workflow")),
            RequestSource::Subagent { name, .. } => named(name).map_or_else(|| "from a subagent".to_string(), |name| format!("from the {name} agent")),
            RequestSource::RemoteAgent => "from a remote cloud agent".to_string(),
            RequestSource::Plugin { name } => named(name).map_or_else(|| "from a plugin".to_string(), |name| format!("from the {name} plugin")),
        }
    }

    fn stoppable(&self) -> bool {
        matches!(self, RequestSource::Workflow { stoppable: true, .. } | RequestSource::Subagent { stoppable: true, .. })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Tint {
    Error,
    Warning,
}

#[derive(Debug, Clone)]
pub(super) struct Reason {
    pub segs: Vec<Seg>,
    pub config: Option<&'static str>,
    pub tint: Option<Tint>,
}

#[derive(Debug, Clone, Default)]
pub(super) struct Reasons {
    pub consent: Option<Reason>,
    pub ask_rule: Option<Reason>,
    pub streak: Option<Reason>,
    pub budget: Option<usize>,
    pub limit: bool,
}

impl Reasons {
    fn consent(reason: Option<Reason>) -> Option<Reasons> {
        reason.map(|reason| Reasons { consent: Some(reason), ..Reasons::default() })
    }
}

#[derive(Debug, Clone)]
pub(super) struct Dialog {
    pub title: String,
    pub framed_margins: bool,
    pub subtitle: Option<String>,
    pub body: Body,
    pub reason: Option<Reasons>,
    pub warning: Option<&'static str>,
    pub question: Vec<Seg>,
    pub choices: Vec<Choice>,
    pub footer: bool,
    pub cycle_choice: Option<usize>,
}

#[derive(Debug, Clone)]
pub(super) struct DialogState {
    pub dialog: Dialog,
    review: Option<Box<plan::Review>>,
    pub focus: usize,
    pub amend: Option<String>,
    pub prefix: String,
    pub expires: Option<std::time::Instant>,
    pub origin: Option<String>,
    pub position: Option<String>,
    pub stray: Option<Stray>,
    pub asked_reason: Option<String>,
    pub unwanted: Unwanted,
    pub source: Option<RequestSource>,
    pub kill_armed: bool,
    interrupts: super::dialog_guide::Presses,
}

impl DialogState {
    pub(super) fn new(dialog: Dialog, unwanted: Unwanted) -> DialogState {
        DialogState {
            dialog,
            review: None,
            focus: 0,
            amend: None,
            prefix: String::new(),
            expires: None,
            origin: None,
            position: None,
            stray: None,
            asked_reason: None,
            unwanted,
            source: None,
            kill_armed: false,
            interrupts: Default::default(),
        }
    }

    pub(super) fn set_source(&mut self, source: Option<RequestSource>) {
        self.origin = source.as_ref().map(RequestSource::label);
        self.source = source;
    }
}

#[derive(Debug, Clone, Default)]
pub(super) enum Unwanted {
    #[default]
    Off,
    Offered { chord: String, reported: bool },
}

const REPORT_UNWANTED: &str = "permissionPrompt:reportUnwanted";

impl Unwanted {
    pub(super) fn offer() -> Unwanted {
        if !unwanted_report_gate() {
            return Unwanted::Off;
        }
        match crate::keybindings::report_unwanted_chord() {
            Some(chord) => Unwanted::Offered { chord, reported: false },
            None => Unwanted::Off,
        }
    }
}

fn unwanted_report_gate() -> bool {
    let withheld = crate::env_registry::env_bool("CLAUDE_CODE_REMOTE")
        && crate::env_registry::env_raw("CLAUDE_CODE_WITHHOLD_PRODUCT_EVENTS").is_some_and(|value| !value.is_empty() && value != "0");
    crate::config::growthbook_feature("tengu_proud_wren") == Some(Value::Bool(true))
        && crate::tips::provider() == "firstParty"
        && !crate::config::analytics_disabled()
        && !crate::org_state::hybrid_organization()
        && !withheld
        && !crate::env_registry::env_bool("CLAUDE_CODE_DISABLE_FEEDBACK_SURVEY")
        && crate::policy_limits::allowed("allow_product_feedback")
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Stray {
    typed: bool,
    warned: bool,
}

#[derive(Debug, Clone)]
pub(super) enum KeyOutcome {
    Pending,
    Decided { response: PermissionResponse, mode: Option<Mode>, stops: bool, feedback: Option<String> },
}

pub(super) struct Request<'a> {
    pub tool: &'a str,
    pub input: &'a Value,
    pub reason: Option<&'a Denial>,
    pub part: Option<&'a (String, Option<Denial>)>,
    pub streak: Option<&'a Denial>,
    pub policy: &'a PermissionPolicy,
    pub cwd: &'a Path,
    pub model: &'a str,
}

pub(super) fn build(request: &Request) -> DialogState {
    let asked = (request.tool == crate::tools::artifact::NAME)
        .then(|| crate::tools::artifact_consent::asked(request.input))
        .flatten();
    build_with(request, asked)
}

fn build_with(request: &Request, asked: Option<crate::tools::artifact_consent::Asked>) -> DialogState {
    let default_no = asked.as_ref().is_some_and(|asked| asked.default_no) || crate::mcp_oauth::confirms_callback(request.tool) || request.tool == "McpEvents";
    let mut dialog = match request.tool {
        tool if crate::chrome::permission::governs(tool) => super::chrome_permission::dialog(request),
        "ExitPlanMode" => exit_plan_dialog(request),
        "Bash" => bash_dialog(request),
        "PowerShell" => powershell_dialog(request),
        "Skill" => skill_dialog(request),
        "Write" | "Edit" | "NotebookEdit" | "MultiEdit" => file_dialog(request),
        "WebFetch" => fetch_dialog(request),
        "Read" | "Glob" | "Grep" | "LS" | "NotebookRead" => read_dialog(request),
        tool if tool == crate::tools::artifact::NAME => artifact_dialog(request, asked),
        "Workflow" => workflow::dialog(request),
        _ => generic_dialog(request),
    };
    if let Some(streak) = request.streak.and_then(|denial| consent_reason(denial, request.tool, reason_noun(request.tool), request.policy.mode)) {
        dialog.reason.get_or_insert_with(Reasons::default).streak = Some(streak);
    }
    if let Some(reason) = request.reason.filter(|denial| denial.code == "classifier:auto-mode" || crate::classifier::server::asks_in_place(denial)) {
        let reasons = dialog.reason.get_or_insert_with(Reasons::default);
        if reasons.consent.is_none() {
            reasons.consent = consent_reason(reason, request.tool, reason_noun(request.tool), request.policy.mode);
        }
    }
    if let Some(reasons) = dialog.reason.as_mut() {
        if default_no || request.reason.is_some_and(crate::classifier::server::asks_in_place) {
            reasons.budget = Some(REASON_ROWS_IN_PLACE);
        }
        reasons.limit = request.streak.is_some() || request.reason.is_some_and(|denial| denial.code == "classifier:auto-mode");
    }
    let command = match request.part {
        Some((part, _)) => part.as_str(),
        None => request.input.get("command").and_then(Value::as_str).unwrap_or(""),
    };
    let prefix = match request.tool {
        "Bash" => bash_prefix(command),
        "PowerShell" => powershell_prefix(command),
        _ => String::new(),
    };
    let check_missing = request.reason.is_some_and(crate::classifier::server::asks_in_place);
    if check_missing {
        dialog.choices = vec![no(), yes()];
        dialog.cycle_choice = None;
    }
    let focus = if default_no {
        dialog.choices.iter().position(|choice| choice.effect == Effect::Reject).unwrap_or(0)
    } else {
        0
    };
    let asked_reason = request.reason.map(|denial| denial.message.clone()).filter(|message| !message.is_empty());
    let mut state = DialogState::new(dialog, Unwanted::offer());
    state.focus = focus;
    state.prefix = prefix;
    state.asked_reason = asked_reason;
    if check_missing {
        state.stray = Some(Stray::default());
    }
    state
}

const PLAN_SHOWN_MAX: usize = 200_000;

pub(super) fn agent_plan_card(state: &mut DialogState, input: &Value) {
    let plan = input.get("plan").and_then(Value::as_str).unwrap_or("");
    let shown = plan.trim().is_empty() || plan.encode_utf16().count() <= PLAN_SHOWN_MAX;
    let dialog = &mut state.dialog;
    if !shown {
        dialog.body = Body::Text { text: "(the plan is too large to be shown in full, so it can only be declined)".into(), gutter: false };
    }
    let mut choices = Vec::new();
    if shown {
        choices.push(Choice {
            label: vec![plain("Yes, and switch to "), bold("default (ask each time)"), plain(" for this session")],
            note: None,
            effect: Effect::Grant(vec![PermissionUpdate::SetMode(Mode::Default)]),
            amend: None,
        });
    }
    choices.push(Choice { label: vec![plain("No")], note: None, effect: Effect::Reject, amend: None });
    dialog.choices = choices;
    dialog.cycle_choice = None;
    state.focus = 0;
    state.stray = Some(Stray::default());
}

const REASON_ROWS_IN_PLACE: usize = 7;

fn reason_noun(tool: &str) -> &'static str {
    match tool {
        "Bash" => "command",
        "Write" | "Edit" | "NotebookEdit" | "MultiEdit" => "edit",
        "Read" | "Glob" | "Grep" | "LS" | "NotebookRead" => "read",
        _ => "tool",
    }
}

fn cut_first_line(runs: &[(String, Style)], columns: usize) -> Vec<(String, Style)> {
    let mut lines = reason_lines(runs).into_iter();
    let first = lines.next().unwrap_or_default();
    let style = first.first().map_or(Style::default(), |(_, style)| *style);
    let text: String = first.iter().map(|(text, _)| text.as_str()).collect();
    let mut out = vec![(crate::usage_limits::truncate(&text, columns), style)];
    for line in lines {
        out.push(("\n".to_string(), style));
        out.extend(line);
    }
    out
}

fn reason_shares(reasons: &Reasons, width: usize, rows: usize, theme: &Theme) -> Option<[Vec<Vec<Span<'static>>>; 3]> {
    let kept_rows = if rows >= 28 { 15 } else { 13 };
    let budget = reasons.budget.unwrap_or_else(|| rows.saturating_sub(kept_rows)).clamp(REASON_ROWS_IN_PLACE, 12);
    let columns = width.saturating_sub(8).max(1);
    let short = reasons.budget.is_some() || budget < 12;
    let all = [&reasons.consent, &reasons.streak, &reasons.ask_rule];
    let mut index = 0;
    let wrapped = all.map(|reason| {
        let streak = index == 1;
        index += 1;
        reason.as_ref().map_or_else(Vec::new, |reason| {
            let runs = reason_runs(reason, theme);
            let runs = if streak && short { cut_first_line(&runs, columns) } else { runs };
            wrap_reason(&runs, columns)
        })
    });
    let cut = reasons.limit || reasons.budget.is_some() || wrapped[0].len() + wrapped[2].len() > budget;
    if !cut {
        return None;
    }
    let want = wrapped.each_ref().map(Vec::len);
    let first = if short { [2, 3, 2] } else { [4, 4, 4] };
    let mut shares = [0, 1, 2].map(|index| want[index].min(first[index]));
    let mut left = budget.saturating_sub(shares.iter().sum());
    for index in if short { [1, 0, 2] } else { [0, 1, 2] } {
        let more = (want[index] - shares[index]).min(left);
        shares[index] += more;
        left -= more;
    }
    let tints = all.map(|reason| reason.as_ref().map_or(Style::default(), |reason| tint_style(reason.tint, theme)));
    let mut index = 0;
    Some(wrapped.map(|rows| {
        let (share, tint) = (shares[index], tints[index]);
        index += 1;
        if rows.len() <= share {
            return rows;
        }
        let kept = share.saturating_sub(1).max(1);
        let more = crate::usage_limits::truncate(&format!("\u{2026} (+{} more lines)", rows.len() - kept), columns);
        rows.into_iter().take(kept).chain(std::iter::once(vec![Span::styled(more, tint)])).collect()
    }))
}

fn tint_style(tint: Option<Tint>, theme: &Theme) -> Style {
    match tint {
        Some(Tint::Error) => Style::default().fg(theme.error),
        Some(Tint::Warning) => Style::default().fg(theme.warning),
        None => Style::default(),
    }
}

fn reason_runs(reason: &Reason, theme: &Theme) -> Vec<(String, Style)> {
    let base = tint_style(reason.tint, theme);
    segments(&reason.segs, base, theme.dim_style())
}

fn reason_gutter(runs: &[(String, Style)]) -> bool {
    let text: String = runs.iter().map(|(text, _)| text.as_str()).collect();
    text.contains('\n') || bun_width::width(&text) > 80
}

fn reason_lines(runs: &[(String, Style)]) -> Vec<Vec<(String, Style)>> {
    let mut lines: Vec<Vec<(String, Style)>> = vec![Vec::new()];
    for (text, style) in runs {
        for (at, part) in text.split('\n').enumerate() {
            if at > 0 {
                lines.push(Vec::new());
            }
            if !part.is_empty() {
                lines.last_mut().expect("lines").push((part.to_string(), *style));
            }
        }
    }
    lines
}

fn wrap_reason(runs: &[(String, Style)], columns: usize) -> Vec<Vec<Span<'static>>> {
    reason_lines(runs)
        .iter()
        .flat_map(|line| wrap_runs(line, columns))
        .map(|mut row| {
            if let Some(first) = row.first_mut() {
                first.content = first.content.trim_start().to_string().into();
            }
            if let Some(last) = row.last_mut() {
                last.content = last.content.trim_end().to_string().into();
            }
            row.retain(|span| !span.content.is_empty());
            row
        })
        .collect()
}

fn exit_plan_dialog(request: &Request) -> Dialog {
    let plan = request.input.get("plan").and_then(Value::as_str).unwrap_or("");
    if plan.trim().is_empty() {
        return empty_plan_dialog(request);
    }
    let first = if request.policy.bypass_available {
        Choice {
            label: vec![plain("Yes, and switch to "), bold("BYPASS PERMISSIONS (no further prompts)"), plain(" for this session")],
            note: None,
            effect: Effect::Grant(vec![PermissionUpdate::SetMode(Mode::BypassPermissions)]),
            amend: Some(Amend::Accept),
        }
    } else if crate::tui::auto_gate::closed_reason(request.model).is_none() {
        Choice {
            label: vec![plain("Yes, and use auto mode")],
            note: None,
            effect: Effect::Grant(vec![PermissionUpdate::SetMode(Mode::Auto)]),
            amend: Some(Amend::Accept),
        }
    } else {
        Choice {
            label: vec![plain("Yes, auto-accept edits")],
            note: None,
            effect: Effect::Grant(vec![PermissionUpdate::SetMode(Mode::AcceptEdits)]),
            amend: Some(Amend::Accept),
        }
    };
    let choices = vec![
        first,
        Choice {
            label: vec![plain("Yes, manually approve edits")],
            note: None,
            effect: Effect::Grant(vec![PermissionUpdate::SetMode(Mode::Default)]),
            amend: Some(Amend::Accept),
        },
        Choice {
            label: vec![plain(PLAN_PLACEHOLDER)],
            note: None,
            effect: Effect::Reject,
            amend: Some(Amend::Plan),
        },
    ];
    Dialog {
        title: "Ready to code?".to_string(),
        framed_margins: false,
        subtitle: Some("Here is Claude's plan:".to_string()),
        body: Body::Text { text: plan.to_string(), gutter: true },
        reason: None,
        warning: None,
        question: vec![plain("Would you like to proceed?")],
        choices,
        footer: true,
        cycle_choice: Some(0),
    }
}

fn empty_plan_dialog(request: &Request) -> Dialog {
    let policy = request.policy;
    let resumes_auto = policy.mode == Mode::Plan
        && policy.plan_return == Some(Mode::Auto)
        && crate::tui::auto_gate::closed_reason(request.model).is_none();
    let yes = if resumes_auto {
        Choice { label: vec![plain("Yes, and use auto mode")], note: None, effect: Effect::Grant(vec![PermissionUpdate::SetMode(Mode::Auto)]), amend: None }
    } else {
        Choice {
            label: vec![plain("Yes, and switch to "), bold("default (ask each time)"), plain(" for this session")],
            note: None,
            effect: Effect::Grant(vec![PermissionUpdate::SetMode(Mode::Default)]),
            amend: None,
        }
    };
    Dialog {
        title: "Exit plan mode?".to_string(),
        framed_margins: false,
        subtitle: None,
        body: Body::Lead("Claude wants to exit plan mode".to_string()),
        reason: None,
        warning: None,
        question: Vec::new(),
        choices: vec![yes, Choice { label: vec![plain("No")], note: None, effect: Effect::Reject, amend: None }],
        footer: false,
        cycle_choice: None,
    }
}

fn yes() -> Choice {
    Choice { label: vec![plain("Yes")], note: None, effect: Effect::Once, amend: Some(Amend::Accept) }
}

fn no() -> Choice {
    Choice { label: vec![plain("No")], note: None, effect: Effect::Reject, amend: Some(Amend::Reject) }
}

fn bold_list(dirs: &[PathBuf]) -> Vec<Seg> {
    let names: Vec<String> = dirs.iter().map(|dir| dir.display().to_string()).collect();
    match names.as_slice() {
        [] => Vec::new(),
        [one] => vec![bold(one.clone())],
        [first, second] => vec![bold(first.clone()), plain(" and "), bold(second.clone())],
        [rest @ .., last] => {
            let mut segs: Vec<Seg> = rest.iter().flat_map(|name| [bold(name.clone()), plain(", ")]).collect();
            segs.push(plain("and "));
            segs.push(bold(last.clone()));
            segs
        }
    }
}

fn listed_label(lead: &str, dirs: &[PathBuf], tail: &str) -> Vec<Seg> {
    let mut label = vec![plain(lead)];
    label.extend(bold_list(dirs));
    label.push(plain(tail));
    label
}

fn fields_text(input: &Value) -> String {
    let Some(fields) = input.as_object() else { return String::new() };
    fields
        .iter()
        .filter(|(name, value)| name.as_str() != "_host" && !value.is_null())
        .map(|(name, value)| match value {
            Value::String(text) => format!("{name}: {text}"),
            other => format!("{name}: {other}"),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn read_rule(dir: &Path) -> String {
    format!("Read(/{}/**)", dir.display())
}

fn auto_offered(request: &Request) -> bool {
    matches!(request.policy.mode, Mode::Default | Mode::Manual | Mode::AcceptEdits)
        && crate::tui::auto_gate::closed_reason(request.model).is_none()
}

fn shell_description(input: &Value, default: &str) -> String {
    let description = input
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("")
        .split('\n')
        .filter(|line| !line.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string();
    if description.is_empty() { default.to_string() } else { description }
}

fn bash_dialog(request: &Request) -> Dialog {
    let input = request.input;
    let command = input.get("command").and_then(Value::as_str).unwrap_or("");
    let part_input = request.part.map(|(part, _)| serde_json::json!({ "command": part }));
    let subject = part_input.as_ref().unwrap_or(input);
    // Auto mode's own reason for asking comes first: no part of the command
    // replaces it.
    let denial = match request.part {
        _ if request.reason.is_some_and(|denial| denial.reason_type == Some("classifier")) => request.reason,
        Some((_, denial)) => denial.as_ref(),
        None => request.reason,
    };
    let ask_rule = request.policy.ask.iter().find(|rule| rule.matches("Bash", input));
    let mode = request.policy.mode;
    let consent = |denial: &Denial| consent_reason(denial, request.tool, "command", mode);
    let reason = match ask_rule {
        Some(rule) if denial.is_none_or(|denial| denial.reason_type == Some("rule")) => Reasons::consent(Some(rule_reason(rule, mode))),
        Some(rule) => Some(Reasons { consent: denial.and_then(consent), ask_rule: Some(rule_reason(rule, mode)), ..Reasons::default() }),
        None => Reasons::consent(denial.and_then(consent)),
    };
    let mut choices = vec![yes()];
    let mut standing = false;
    if ask_rule.is_none() {
        match request.policy.prompt_grant("Bash", subject) {
            Some(PromptGrant::Directories(dirs)) => {
                standing = true;
                let shown = &dirs[..dirs.len().min(1)];
                choices.push(Choice {
                    label: listed_label("Yes, and always allow access to ", shown, " from this project"),
                    note: None,
                    effect: Effect::Grant(vec![PermissionUpdate::AddDirectories(dirs)]),
                    amend: None,
                });
            }
            Some(PromptGrant::ReadDirectories(dirs)) => {
                standing = true;
                let rules = dirs.iter().map(|dir| read_rule(dir)).collect();
                choices.push(Choice {
                    label: listed_label("Yes, allow reading from ", &dirs, " from this project"),
                    note: None,
                    effect: Effect::Grant(vec![PermissionUpdate::AddRules { behavior: Decision::Allow, rules, persist: false }]),
                    amend: None,
                });
            }
            // Only a command no check placed offers a saved prefix rule.
            None if denial.is_some_and(|denial| denial.code == "bashMiss:no-rule-match"
                && denial.reason_type == Some("other")
                && denial.reason.as_deref() == Some("This command requires approval")) =>
            {
                standing = true;
                choices.push(Choice {
                    label: vec![plain("Yes, and don\u{2019}t ask again for")],
                    note: None,
                    effect: Effect::Prefix,
                    amend: None,
                });
            }
            None => {}
        }
    }
    let auto = ask_rule.is_none() && auto_offered(request) && standing;
    if auto {
        choices.push(Choice {
            label: vec![plain("Yes, and switch to auto mode")],
            note: Some(AUTO_NOTE),
            effect: Effect::Grant(vec![PermissionUpdate::SetMode(Mode::Auto)]),
            amend: None,
        });
    }
    choices.push(no());
    Dialog {
        title: bash_title(input),
        framed_margins: true,
        subtitle: None,
        body: Body::Command {
            description: shell_description(input, "Run shell command"),
            text: command.to_string(),
            gutter: command.chars().count() > 80 || command.contains('\n'),
            shell: Shell::Bash,
        },
        reason,
        warning: destructive_warning(input),
        question: vec![plain("Do you want to proceed?")],
        choices,
        footer: true,
        cycle_choice: None,
    }
}

fn bash_title(input: &Value) -> String {
    let policy = &*crate::sandbox::Policy::session();
    let unsandboxed = policy.active()
        && input.get("command").and_then(Value::as_str).is_some_and(|command| {
            let disable = input.get("dangerouslyDisableSandbox").and_then(Value::as_bool) == Some(true);
            !crate::sandbox::counted_as_sandboxed(policy, command, disable)
        });
    if unsandboxed { "Bash command \u{b7} unsandboxed".to_string() } else { "Bash command".to_string() }
}

fn powershell_dialog(request: &Request) -> Dialog {
    let input = request.input;
    let command = input.get("command").and_then(Value::as_str).unwrap_or("");
    let policy = &*crate::sandbox::Policy::session();
    let disable = input.get("dangerouslyDisableSandbox").and_then(Value::as_bool) == Some(true);
    let unsandboxed = policy.active() && !crate::sandbox::counted_as_sandboxed(policy, command, disable);
    let mode = request.policy.mode;
    let ask_rule = request.policy.ask.iter().find(|rule| rule.matches("PowerShell", input));
    let consent = |denial: &Denial| consent_reason(denial, request.tool, "command", mode);
    let reason = match ask_rule {
        Some(rule) if request.reason.is_none_or(|denial| denial.reason_type == Some("rule")) => Reasons::consent(Some(rule_reason(rule, mode))),
        Some(rule) => Some(Reasons { consent: request.reason.and_then(consent), ask_rule: Some(rule_reason(rule, mode)), ..Reasons::default() }),
        None => Reasons::consent(request.reason.and_then(consent)),
    };
    let one_time = request.reason.is_some_and(|denial| denial.reason_type == Some("safetyCheck") || crate::classifier::server::asks_in_place(denial));
    let withheld = command.encode_utf16().count() > 200_000 || command.contains(['\t', '\u{2028}', '\u{2029}']);
    let mut choices = vec![yes()];
    if ask_rule.is_none() && !one_time && !withheld {
        choices.push(Choice { label: vec![plain("Yes, and don\u{2019}t ask again for")], note: None, effect: Effect::Prefix, amend: None });
    }
    choices.push(no());
    let warning = crate::bash_guards::destructive::enabled().then(|| crate::bash_guards::destructive::powershell_warning(command)).flatten();
    Dialog {
        title: if unsandboxed { "PowerShell command \u{b7} unsandboxed".into() } else { "PowerShell command".into() },
        framed_margins: true,
        subtitle: None,
        body: Body::Command {
            description: shell_description(input, "Run PowerShell command"),
            text: command.to_string(),
            gutter: command.chars().count() > 80 || command.contains('\n'),
            shell: Shell::PowerShell,
        },
        reason,
        warning,
        question: vec![plain("Do you want to proceed?")],
        choices,
        footer: true,
        cycle_choice: None,
    }
}

fn powershell_prefix(command: &str) -> String {
    let trimmed = command.trim();
    let single = !trimmed.contains([';', '|', '\n', '\r']);
    let first = trimmed.split_whitespace().next().unwrap_or("");
    let cmdlet = first.contains('-')
        && !first.starts_with('-')
        && first.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '+' | '-'));
    if single && cmdlet {
        format!("{first} *")
    } else {
        trimmed.to_string()
    }
}

fn destructive_warning(input: &Value) -> Option<&'static str> {
    let command = input.get("command").and_then(Value::as_str)?;
    crate::bash_guards::destructive::enabled().then(|| crate::bash_guards::destructive::bash_warning(command)).flatten()
}

fn relative_display(path: &Path, cwd: &Path) -> String {
    let path: Vec<_> = path.components().collect();
    let base: Vec<_> = cwd.components().collect();
    let common = path.iter().zip(&base).take_while(|(a, b)| a == b).count();
    let mut parts: Vec<String> = std::iter::repeat_n("..".to_string(), base.len() - common).collect();
    parts.extend(path[common..].iter().map(|part| part.as_os_str().to_string_lossy().into_owned()));
    parts.join("/")
}

fn absolute(cwd: &Path, raw: &str) -> PathBuf {
    let path = Path::new(raw);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

fn file_dialog(request: &Request) -> Dialog {
    let input = request.input;
    let raw = crate::permissions::edit_target(input).unwrap_or("");
    let path = absolute(request.cwd, raw);
    let name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    let existing = std::fs::read_to_string(&path).ok();
    let first_line = |text: &str| text.split('\n').next().map(str::to_string);
    let (title, verb, body) = match request.tool {
        "Write" => {
            let content = input.get("content").and_then(Value::as_str).unwrap_or("").to_string();
            match &existing {
                Some(old) => (
                    "Overwrite file",
                    "overwrite",
                    Body::Patch { hunks: crate::tools::files::structured_patch(old, &content), indent: 1, path: path.to_string_lossy().into_owned(), first_line: first_line(&content).map(|line| crate::mods::dev_mods::readable(&line)) },
                ),
                None => ("Create file", "create", Body::Create { content, path: path.to_string_lossy().into_owned() }),
            }
        }
        "NotebookEdit" => ("Edit notebook", "make this edit to", Body::Text { text: format!("{}", path.display()), gutter: false }),
        _ => {
            let old = existing.clone().unwrap_or_default();
            let mut new = old.clone();
            let edits: Vec<(String, String, bool)> = match input.get("edits").and_then(Value::as_array) {
                Some(edits) => edits
                    .iter()
                    .map(|edit| edit_triple(edit))
                    .collect(),
                None => vec![edit_triple(input)],
            };
            for (from, to, all) in &edits {
                if from.is_empty() {
                    continue;
                }
                new = if *all { new.replace(from.as_str(), to) } else { new.replacen(from.as_str(), to, 1) };
            }
            let first_line = existing.as_deref().and_then(first_line);
            ("Edit file", "make this edit to", Body::Patch { hunks: crate::tools::files::structured_patch(&old, &new), indent: 0, path: path.to_string_lossy().into_owned(), first_line })
        }
    };
    let mut parts: Vec<(Vec<Seg>, PermissionUpdate)> = Vec::new();
    let claude_folder = claude_folder(&path, &request.policy.root);
    if claude_folder.is_none() {
        if matches!(request.policy.mode, Mode::Default | Mode::Manual) {
            parts.push((
                vec![plain("Yes, and switch to "), bold(ACCEPT_EDITS_LABEL), plain(" for this session")],
                PermissionUpdate::SetMode(Mode::AcceptEdits),
            ));
        }
        if let Some(PromptGrant::Directories(dirs)) = request.policy.prompt_grant(request.tool, input) {
            parts.push((
                vec![plain("Yes, and always allow access to "), bold(dirs.iter().map(|dir| dir.display().to_string()).collect::<Vec<_>>().join(", ")), plain(" for this session")],
                PermissionUpdate::AddDirectories(dirs),
            ));
        }
    }
    let mut choices = vec![yes()];
    if let Some(home) = claude_folder {
        let (rule, label) = if home {
            ("Edit(~/.claude/**)", "Yes, and allow Claude to edit files in its ~/.claude folder for this session")
        } else {
            ("Edit(/.claude/**)", "Yes, and allow Claude to edit files in this project's .claude folder for this session")
        };
        choices.push(Choice {
            label: vec![plain(label)],
            note: None,
            effect: Effect::Grant(vec![PermissionUpdate::AddRules { behavior: Decision::Allow, rules: vec![rule.to_string()], persist: false }]),
            amend: None,
        });
    }
    let mut cycle_choice = None;
    if !parts.is_empty() {
        let mut label = Vec::new();
        let mut updates = Vec::new();
        for (index, (segs, update)) in parts.into_iter().enumerate() {
            if index > 0 {
                label.push(plain("; "));
            }
            label.extend(segs);
            updates.push(update);
        }
        cycle_choice = Some(choices.len());
        choices.push(Choice { label, note: None, effect: Effect::Grant(updates), amend: None });
    }
    choices.push(no());
    Dialog {
        title: title.into(),
        framed_margins: request.tool != "NotebookEdit",
        subtitle: (request.tool != "NotebookEdit").then(|| relative_display(&path, request.cwd)),
        body,
        reason: Reasons::consent(request.reason.and_then(|denial| hook_reason(denial, request.tool, "edit", request.policy.mode))),
        warning: None,
        question: vec![plain(format!("Do you want to {verb} ")), bold(name), plain("?")],
        choices,
        footer: true,
        cycle_choice,
    }
}

fn claude_folder(path: &Path, project: &Path) -> Option<bool> {
    let lower = |path: &Path| crate::tools::normalize(path).display().to_string().to_lowercase();
    let target = lower(path);
    let inside = |folder: &Path| {
        let folder = lower(folder);
        target.starts_with(&format!("{folder}{}", std::path::MAIN_SEPARATOR)) || target.starts_with(&format!("{folder}/"))
    };
    let home = crate::platform::home_dir().unwrap_or_default();
    if inside(&home.join(".claude")) {
        return Some(true);
    }
    inside(&project.join(".claude")).then_some(false)
}

fn edit_triple(edit: &Value) -> (String, String, bool) {
    let text = |key: &str| edit.get(key).and_then(Value::as_str).unwrap_or("").to_string();
    (text("old_string"), text("new_string"), edit.get("replace_all").and_then(Value::as_bool).unwrap_or(false))
}

fn read_dialog(request: &Request) -> Dialog {
    let input = request.input;
    let raw = ["file_path", "path", "notebook_path"]
        .iter()
        .find_map(|key| input.get(*key).and_then(Value::as_str))
        .unwrap_or("");
    let mut choices = vec![yes()];
    if let Some(PromptGrant::ReadDirectories(dirs)) = request.policy.prompt_grant(request.tool, input) {
        let rules = dirs.iter().map(|dir| read_rule(dir)).collect();
        choices.push(Choice {
            label: listed_label("Yes, allow reading from ", &dirs, " during this session"),
            note: None,
            effect: Effect::Grant(vec![PermissionUpdate::AddRules { behavior: Decision::Allow, rules, persist: false }]),
            amend: None,
        });
    } else if request.tool == "Read" && matches!(request.policy.mode, Mode::Default | Mode::Manual | Mode::Plan) {
        choices.push(Choice {
            label: vec![plain("Yes, and switch to "), bold(ACCEPT_EDITS_LABEL), plain(" for this session")],
            note: None,
            effect: Effect::Grant(vec![PermissionUpdate::SetMode(Mode::AcceptEdits)]),
            amend: None,
        });
    }
    choices.push(no());
    let path = if request.tool == "Read" { crate::permissions::display_path(request.cwd, raw) } else { raw.to_string() };
    Dialog {
        title: "Read file".into(),
        framed_margins: true,
        subtitle: None,
        body: Body::ToolLine { text: format!("{}({path})", request.tool), fields: fields_text(input).encode_utf16().count() },
        reason: Reasons::consent(request.reason.and_then(|denial| hook_reason(denial, request.tool, "read", request.policy.mode))),
        warning: None,
        question: vec![plain("Do you want to proceed?")],
        choices,
        footer: true,
        cycle_choice: None,
    }
}

fn url_host(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let host = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    host.rsplit_once('@').map_or(host, |(_, host)| host)
}

fn fetch_dialog(request: &Request) -> Dialog {
    let url = request.input.get("url").and_then(Value::as_str).unwrap_or("");
    let prompt = request.input.get("prompt").and_then(Value::as_str).unwrap_or("");
    let host = url_host(url).to_string();
    let mut choices = vec![Choice { label: vec![plain("Yes")], note: None, effect: Effect::Once, amend: None }];
    if !host.is_empty() {
        choices.push(Choice {
            label: vec![plain("Yes, and don't ask again for "), bold(host.clone())],
            note: None,
            effect: Effect::Grant(vec![PermissionUpdate::AddRules {
                behavior: Decision::Allow,
                rules: vec![format!("WebFetch(domain:{host})")],
                persist: true,
            }]),
            amend: None,
        });
    }
    choices.push(Choice {
        label: vec![plain("No, and tell Claude what to do differently "), bold("(esc)")],
        note: None,
        effect: Effect::Reject,
        amend: None,
    });
    Dialog {
        title: "Fetch".into(),
        framed_margins: true,
        subtitle: Some(format!("Claude wants to fetch content from {host}")),
        body: Body::Fields(vec![format!("url: {url}"), format!("prompt: {prompt}")]),
        reason: Reasons::consent(request.reason.and_then(|denial| hook_reason(denial, request.tool, "tool", request.policy.mode))),
        warning: None,
        question: vec![plain("Do you want to allow Claude to fetch this content?")],
        choices,
        footer: false,
        cycle_choice: None,
    }
}

fn generic_dialog(request: &Request) -> Dialog {
    let mcp = request.tool.starts_with("mcp__");
    let listed = crate::mcp::row_name(request.tool);
    let name = match &listed {
        Some((server, title)) => end_cut(&format!("{server} \u{2014} {title}").split_whitespace().collect::<Vec<_>>().join(" "), 48),
        None if request.tool == "WebSearch" => "Web Search".to_string(),
        None => super::tool_display_name(request.tool, request.input),
    };
    // `t.description`: the tool's `description(input)`; an MCP tool's is
    // what its server lists.
    let description = match &listed {
        Some((server, _)) => crate::mcp::server_tools(server).iter().find(|tool| tool.full_name == request.tool).map(|tool| tool.description.clone()).unwrap_or_default(),
        None if request.tool == "WebSearch" => format!("Claude wants to search the web for: {}", request.input.get("query").and_then(Value::as_str).unwrap_or("")),
        None if request.tool == "McpEvents" => request.input.get("approval").and_then(Value::as_str).unwrap_or_default().to_string(),
        None => String::new(),
    };
    let description = description.split('\n').filter(|line| !line.trim().is_empty()).collect::<Vec<_>>().join("\n").trim().to_string();
    let call = super::tool_summary(request.tool, request.input).split_whitespace().collect::<Vec<_>>().join(" ");
    let person_only = crate::mcp_oauth::confirms_callback(request.tool) || request.tool == "McpEvents";
    let one_time = request.reason.is_some_and(|denial| crate::classifier::server::asks_in_place(denial));
    let mut choices = vec![yes()];
    let columns = crossterm::terminal::size().map_or(80, |(columns, _)| columns as usize);
    let offered = !person_only && !one_time && bun_width::width(&name) < 48 && !name.contains('\u{2026}');
    if let Some(label) = offered.then(|| always_label(&name, request.cwd, if mcp { usize::MAX } else { columns })).flatten() {
        choices.push(Choice {
            label: vec![plain(label)],
            note: None,
            effect: Effect::Grant(vec![PermissionUpdate::AddRules { behavior: Decision::Allow, rules: vec![request.tool.to_string()], persist: true }]),
            amend: None,
        });
    }
    choices.push(no());
    Dialog {
        title: "Tool use".to_string(),
        framed_margins: false,
        subtitle: None,
        body: Body::ToolUse(Box::new(ToolUse {
            name,
            mcp,
            description,
            args: mcp.then(|| request.input.clone()),
            call,
            expanded: request.tool == "McpEvents",
        })),
        reason: Reasons::consent(request.reason.and_then(|denial| {
            hook_reason(denial, request.tool, "tool", request.policy.mode).or_else(|| {
                let text = denial.reason.clone().filter(|_| {
                    person_only && denial.reason_type == Some("safetyCheck") || crate::classifier::server::asks_in_place(denial)
                })?;
                Some(Reason { segs: vec![plain(text)], config: None, tint: None })
            })
        })),
        warning: None,
        question: vec![plain("Do you want to proceed?")],
        choices,
        footer: true,
        cycle_choice: None,
    }
}

const SKILL_LEAD: &str = "Claude may use instructions, code, or files from this Skill.";

fn skill_dialog(request: &Request) -> Dialog {
    let skill = request.input.get("skill").and_then(Value::as_str).unwrap_or("");
    let shown = |text: &str| !text.trim().is_empty() && !text.chars().any(|c| c.is_control() || matches!(c, '\u{061c}' | '\u{2028}' | '\u{2029}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'));
    let title = if shown(skill) { format!("Use skill \"{skill}\"?") } else { "Use this skill?".to_string() };
    let name = skill.trim_start_matches('/');
    let description = crate::skills::discover(request.cwd)
        .into_iter()
        .find(|found| found.name == name || found.front_name.as_deref() == Some(name) || found.name.rsplit(':').next() == Some(name))
        .map(|found| found.description.split('\n').filter(|line| !line.trim().is_empty()).collect::<Vec<_>>().join("\n").trim().to_string())
        .filter(|text| !text.is_empty());
    let standing = !request.reason.is_some_and(|denial| denial.reason_type == Some("safetyCheck")) && !request.reason.is_some_and(crate::classifier::server::asks_in_place);
    let folder = request.cwd.display().to_string();
    let mut choices = vec![yes()];
    if standing && shown(skill) && !skill.ends_with(":*") && !skill.ends_with(" *") {
        choices.push(Choice {
            label: vec![plain("Yes, and don't ask again for "), bold(skill), plain(" in "), bold(folder.clone())],
            note: None,
            effect: Effect::Grant(vec![PermissionUpdate::AddRules { behavior: Decision::Allow, rules: vec![format!("Skill({skill})")], persist: true }]),
            amend: None,
        });
    }
    let lead = skill.split_once(' ').map(|(word, _)| word).filter(|word| !word.is_empty());
    let lead = lead.map(|word| word.strip_prefix('/').unwrap_or(word)).filter(|word| !word.is_empty() && !word.contains(['*', ':']));
    if let Some(word) = lead.filter(|word| standing && shown(word)) {
        choices.push(Choice {
            label: vec![plain("Yes, and don't ask again for "), bold(format!("{word}:*")), plain(" commands in "), bold(folder)],
            note: None,
            effect: Effect::Grant(vec![PermissionUpdate::AddRules { behavior: Decision::Allow, rules: vec![format!("Skill({word}:*)")], persist: true }]),
            amend: None,
        });
    }
    choices.push(no());
    Dialog {
        title,
        framed_margins: true,
        subtitle: None,
        body: Body::Skill { description },
        reason: Reasons::consent(request.reason.and_then(|denial| {
            hook_reason(denial, request.tool, "tool", request.policy.mode).or_else(|| {
                let text = denial.reason.clone().filter(|_| denial.reason_type == Some("other") || crate::classifier::server::asks_in_place(denial))?;
                Some(Reason { segs: vec![plain(text)], config: None, tint: None })
            })
        })),
        warning: None,
        question: vec![plain("Do you want to proceed?")],
        choices,
        footer: true,
        cycle_choice: None,
    }
}

const CARD_ROWS: usize = 12;
const CARD_BREAK_COST: usize = 60;
const CARD_BUDGET: usize = CARD_ROWS * CARD_BREAK_COST;
const CARD_INDENT: usize = 4;

fn artifact_dialog(request: &Request, asked: Option<crate::tools::artifact_consent::Asked>) -> Dialog {
    let Some(asked) = asked else {
        return generic_dialog(request);
    };
    let Some(card) = asked.card else {
        return generic_dialog(request);
    };
    let size: usize = std::iter::once(&card.question)
        .chain(&card.lines)
        .chain(&card.values)
        .map(|text| bun_width::width(text) + (text.split(['\r', '\n', '\u{2028}', '\u{2029}']).count() - 1) * CARD_BREAK_COST)
        .sum();
    if size > CARD_BUDGET {
        return generic_dialog(request);
    }
    let mut choices = vec![yes()];
    let columns = crossterm::terminal::size().map_or(80, |(columns, _)| columns as usize);
    if let Some(label) = asked.always_allow.then(|| always_label(crate::tools::artifact::NAME, request.cwd, columns)).flatten() {
        choices.push(Choice {
            label: vec![plain(label)],
            note: None,
            effect: Effect::Grant(vec![PermissionUpdate::AddRules {
                behavior: Decision::Allow,
                rules: vec![crate::tools::artifact::NAME.to_string()],
                persist: true,
            }]),
            amend: None,
        });
    }
    if let Some(label) = asked.vetoed.then(|| always_label(crate::tools::artifact::NAME, request.cwd, columns)).flatten() {
        choices.push(Choice { label: vec![dim(label)], note: None, effect: Effect::Disabled, amend: None });
    }
    choices.push(no());
    Dialog {
        title: crate::tools::artifact::NAME.to_string(),
        framed_margins: false,
        subtitle: None,
        body: Body::Card(card),
        reason: None,
        warning: None,
        question: Vec::new(),
        choices,
        footer: true,
        cycle_choice: None,
    }
}

fn card_content(columns: usize) -> usize {
    columns.saturating_sub(2).max(20).min(columns.saturating_sub(6).max(20))
}

fn card_question_titles(card: &crate::tools::artifact_consent::Card, columns: usize) -> bool {
    !card.question.contains('\n') && bun_width::width(&card.question) <= card_content(columns).min(columns.saturating_sub(2))
}

fn always_label(name: &str, cwd: &Path, columns: usize) -> Option<String> {
    let spelled = cwd.to_string_lossy().into_owned();
    if spelled.contains('\u{2026}') {
        return None;
    }
    let max = card_content(columns).saturating_sub(8).max(24);
    let label = |place: &str| format!("Yes, and don't ask again for {name} commands in {place}");
    let fits = |text: &str| bun_width::width(text) <= max;
    let printable: String = spelled.chars().map(|c| if c.is_control() || matches!(c, '\u{061c}' | '\u{2028}' | '\u{2029}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') { '\u{fffd}' } else { c }).collect();
    if fits(&label(&printable)) {
        return Some(label(&printable));
    }
    if printable != spelled {
        return None;
    }
    let home = crate::platform::home_dir().map(|home| home.to_string_lossy().into_owned());
    let short = match home {
        Some(home) if spelled == home => "~".to_string(),
        Some(home) => spelled.strip_prefix(&format!("{home}/")).map_or(spelled.clone(), |rest| format!("~/{rest}")),
        None => spelled.clone(),
    };
    if fits(&label(&short)) {
        return Some(label(&short));
    }
    let mut kept = String::new();
    for cluster in bun_width::graphemes::graphemes(&short) {
        if !fits(&label(&format!("{kept}{cluster}\u{2026}"))) {
            break;
        }
        kept.push_str(cluster);
    }
    (!kept.is_empty()).then(|| label(&format!("{kept}\u{2026}")))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CardStyle {
    Question,
    Line,
    Value,
}

fn head_within(text: &str, max: usize) -> String {
    let mut kept = String::new();
    let mut used = 0;
    for cluster in bun_width::graphemes::graphemes(text) {
        let width = bun_width::width(cluster);
        if used + width > max {
            break;
        }
        kept.push_str(cluster);
        used += width;
    }
    kept
}

fn tail_within(text: &str, max: usize) -> String {
    if bun_width::width(text) <= max {
        return text.to_string();
    }
    if max <= 1 {
        return "\u{2026}".into();
    }
    let clusters: Vec<&str> = bun_width::graphemes::graphemes(text).collect();
    let mut used = 0;
    let mut start = clusters.len();
    for (index, cluster) in clusters.iter().enumerate().rev() {
        let width = bun_width::width(cluster);
        if used + width > max - 1 {
            break;
        }
        used += width;
        start = index;
    }
    format!("\u{2026}{}", clusters[start..].concat())
}

fn end_cut(text: &str, max: usize) -> String {
    if bun_width::width(text) <= max {
        return text.to_string();
    }
    if max <= 1 {
        return "\u{2026}".into();
    }
    format!("{}\u{2026}", head_within(text, max - 1))
}

fn middle_cut(text: &str, max: usize) -> String {
    if bun_width::width(text) <= max {
        return text.to_string();
    }
    let head = head_within(text, max / 2);
    let rest = max - bun_width::width(&head);
    format!("{head}{}", tail_within(text, rest))
}

fn card_rows(card: &crate::tools::artifact_consent::Card, titled: bool, width: usize) -> (Vec<(String, CardStyle, Option<usize>)>, bool) {
    static ADDRESS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^(?:replacing|source|into|type|artifact)(?: \d+)?: https?://[^\s/]+/(?:[^\s/]+/)*(?:artifact|frame)/(?:[A-Za-z0-9_-]*-)?(?:[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}|[A-Za-z0-9_-]{22})/?$").unwrap()
    });
    let width = width.max(1);
    let items: Vec<(&str, CardStyle)> = (!titled)
        .then_some((card.question.as_str(), CardStyle::Question))
        .into_iter()
        .chain(card.lines.iter().map(|line| (line.as_str(), CardStyle::Line)))
        .chain(card.values.iter().map(|value| (value.as_str(), CardStyle::Value)))
        .collect();
    let breaks = |text: &str| text.contains(['\r', '\n', '\u{2028}', '\u{2029}']);
    let mut rows = Vec::new();
    let mut value_index = 0;
    for (text, style) in &items {
        let flat = text.replace("\r\n", " ").replace(['\r', '\n', '\u{2028}', '\u{2029}'], " ");
        let value = (*style == CardStyle::Value).then(|| {
            value_index += 1;
            value_index - 1
        });
        if value.is_some() && !ADDRESS.is_match(&flat) {
            rows.push((middle_cut(&flat, width), *style, value));
            continue;
        }
        let source = if value.is_some() { flat } else { text.replace("\r\n", "\n") };
        for line in source.split('\n') {
            for row in super::misc_panels::wrap(line, width) {
                rows.push((end_cut(&row, width), *style, value));
            }
        }
    }
    let gutter = !card.values.is_empty() || !card.lines.is_empty() || rows.len() > items.len() || items.iter().any(|(text, _)| breaks(text));
    (rows, gutter)
}

fn card_lines(card: &crate::tools::artifact_consent::Card, titled: bool, columns: usize, dashes: &Line<'static>, theme: &Theme) -> Vec<Line<'static>> {
    let width = card_content(columns).min(columns.saturating_sub(6)).saturating_sub(CARD_INDENT);
    let (rows, gutter) = card_rows(card, titled, width);
    if rows.is_empty() {
        return vec![Line::default()];
    }
    let dim = theme.dim_style();
    let values: Vec<_> = rows.iter().filter(|(_, style, _)| *style == CardStyle::Value).collect();
    let others: Vec<_> = rows.iter().filter(|(_, style, _)| *style != CardStyle::Value).collect();
    let mut shown_values = values.len();
    if rows.len() > CARD_ROWS {
        let limit = CARD_ROWS - 3;
        let mut end = 0;
        while end < values.len() {
            let group = values[end].2;
            let mut next = end;
            while next < values.len() && values[next].2 == group {
                next += 1;
            }
            if next > limit {
                break;
            }
            end = next;
        }
        shown_values = end;
    }
    let dropped_values = values.len() - shown_values;
    let room = (CARD_ROWS - 1).saturating_sub(shown_values + usize::from(dropped_values > 0)).max(1);
    let shown_others = if rows.len() <= CARD_ROWS { others.len() } else { others.len().min(room) };
    let dropped_others = others.len() - shown_others;
    let row = |text: String, style: Style| {
        let mut spans = vec![Span::raw(" ")];
        if gutter {
            spans.push(Span::styled("\u{2502}", Style::default().add_modifier(Modifier::DIM)));
            spans.push(Span::raw(" "));
        }
        spans.push(Span::styled(text, style));
        Line::from(spans)
    };
    let mut out = vec![dashes.clone()];
    for (text, style, _) in &others[..shown_others] {
        let style = if *style == CardStyle::Question { Style::default().add_modifier(Modifier::BOLD) } else { Style::default() };
        out.push(row(text.clone(), style));
    }
    if dropped_others > 0 {
        out.push(row(format!("\u{2026} (+{dropped_others} more lines)"), dim));
    }
    for (text, _, _) in &values[..shown_values] {
        out.push(row(text.clone(), dim));
    }
    if dropped_values > 0 {
        out.push(row(format!("\u{2026} (+{dropped_values} more lines)"), dim));
    }
    out.push(dashes.clone());
    out
}

pub(super) fn bash_prefix(command: &str) -> String {
    if let Some(prefix) = two_word_prefix(command) {
        return format!("{prefix} *");
    }
    if let Some(prefix) = one_word_prefix(command) {
        return format!("{prefix} *");
    }
    command.trim().to_string()
}

const SAFE_ENV: &[&str] = &[
    "GOEXPERIMENT", "GOOS", "GOARCH", "CGO_ENABLED", "GO111MODULE", "RUST_BACKTRACE", "RUST_LOG",
    "NODE_ENV", "PYTHONUNBUFFERED", "PYTHONDONTWRITEBYTECODE", "PYTEST_DISABLE_PLUGIN_AUTOLOAD",
    "PYTEST_DEBUG", "ANTHROPIC_API_KEY", "LANG", "LANGUAGE", "LC_ALL", "LC_CTYPE", "LC_TIME",
    "CHARSET", "TERM", "COLORTERM", "NO_COLOR", "FORCE_COLOR", "TZ", "LS_COLORS", "LSCOLORS",
    "GREP_COLOR", "GREP_COLORS", "GCC_COLORS", "TIME_STYLE", "BLOCK_SIZE", "BLOCKSIZE", "COLUMNS",
    "LINES", "CLICOLOR", "CLICOLOR_FORCE", "CI", "DEBIAN_FRONTEND", "GIT_TERMINAL_PROMPT",
];

const WRAPPERS: &[&str] = &[
    "sh", "bash", "zsh", "fish", "csh", "tcsh", "ksh", "dash", "cmd", "powershell", "pwsh", "env",
    "xargs", "command", "builtin", "noglob", "nice", "stdbuf", "nohup", "timeout", "time", "watch",
    "ionice", "chrt", "setsid", "taskset", "strace", "ltrace", "script", "flock", "unshare",
    "nsenter", "sudo", "doas", "pkexec", "su", "runuser",
];

fn is_assignment(word: &str) -> bool {
    let mut chars = word.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && word.contains('=')
        && word.split('=').next().is_some_and(|name| name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
}

fn command_words(command: &str) -> Option<Vec<&str>> {
    let words: Vec<&str> = command.split_whitespace().collect();
    let mut index = 0;
    while index < words.len() && is_assignment(words[index]) {
        let name = words[index].split('=').next().unwrap_or("");
        if !SAFE_ENV.contains(&name) {
            return None;
        }
        index += 1;
    }
    Some(words[index..].to_vec())
}

fn is_subcommand_word(word: &str) -> bool {
    let mut parts = word.split('-');
    let first = parts.next().unwrap_or("");
    let lead = first.chars().next();
    matches!(lead, Some(c) if c.is_ascii_lowercase())
        && first.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && parts.all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()))
}

fn two_word_prefix(command: &str) -> Option<String> {
    let words = command_words(command)?;
    if words.len() < 2 {
        return None;
    }
    let head = words[0].rsplit('/').next().unwrap_or(words[0]);
    if WRAPPERS.contains(&head) || !is_subcommand_word(words[1]) {
        return None;
    }
    Some(format!("{} {}", words[0], words[1]))
}

fn one_word_prefix(command: &str) -> Option<String> {
    let words = command_words(command)?;
    let first = *words.first()?;
    if !is_subcommand_word(first) || WRAPPERS.contains(&first) {
        return None;
    }
    Some(first.to_string())
}

impl DialogState {
    fn choice_count(&self) -> usize {
        self.dialog.choices.len()
    }

    pub(super) fn unwanted_report_offered(&self) -> bool {
        matches!(self.unwanted, Unwanted::Offered { .. })
    }

    fn decide(&mut self, index: usize, feedback: Option<String>) -> KeyOutcome {
        if self.dialog.choices[index].effect == Effect::Toggle {
            if let Body::Workflow(workflow) = &mut self.dialog.body {
                workflow.toggle();
                self.dialog.choices = workflow.choices();
            }
            self.focus = self.focus.min(self.dialog.choices.len().saturating_sub(1));
            self.amend = None;
            return KeyOutcome::Pending;
        }
        let approved = match &self.dialog.body {
            Body::Workflow(workflow) => workflow.approved_input(),
            Body::Text { text, .. } if self.review.as_ref().is_some_and(|review| review.edited) => Some(serde_json::json!({"plan": text})),
            _ => None,
        };
        let choice = &self.dialog.choices[index];
        let feedback = feedback.filter(|text| !text.trim().is_empty()).map(|text| text.trim().to_string());
        match &choice.effect {
            Effect::Toggle | Effect::Disabled => KeyOutcome::Pending,
            Effect::Once => KeyOutcome::Decided {
                response: PermissionResponse::Allow { updates: Vec::new(), feedback: feedback.clone(), input: approved },
                mode: None,
                stops: false,
                feedback,
            },
            Effect::Grant(updates) => {
                let mode = updates.iter().find_map(|update| match update {
                    PermissionUpdate::SetMode(mode) => Some(*mode),
                    _ => None,
                });
                KeyOutcome::Decided {
                    response: PermissionResponse::Allow { updates: updates.clone(), feedback: feedback.clone(), input: approved },
                    mode,
                    stops: false,
                    feedback,
                }
            }
            Effect::Prefix => {
                let prefix = self.prefix.trim();
                let shell = match &self.dialog.body {
                    Body::Command { shell, .. } => *shell,
                    _ => Shell::Bash,
                };
                let updates = if prefix.is_empty() {
                    Vec::new()
                } else {
                    vec![PermissionUpdate::AddRules { behavior: Decision::Allow, rules: vec![format!("{}({prefix})", shell.tool())], persist: true }]
                };
                KeyOutcome::Decided {
                    response: PermissionResponse::Allow { updates, feedback: None, input: None },
                    mode: None,
                    stops: false,
                    feedback: None,
                }
            }
            Effect::Reject => KeyOutcome::Decided {
                stops: feedback.is_none(),
                response: PermissionResponse::Deny { feedback: feedback.clone() },
                mode: None,
                feedback,
            },
            Effect::ClearContext { mode, plan } => {
                super::plan_clear::picked(super::plan_clear::Pending { mode: *mode, plan: plan.clone(), feedback });
                KeyOutcome::Decided { response: PermissionResponse::Deny { feedback: None }, mode: None, stops: true, feedback: None }
            }
        }
    }

    fn reject(&self) -> KeyOutcome {
        KeyOutcome::Decided {
            response: PermissionResponse::Deny { feedback: None },
            mode: None,
            stops: true,
            feedback: None,
        }
    }

    fn focused_is_prefix(&self) -> bool {
        self.dialog.choices.get(self.focus).is_some_and(|choice| choice.effect == Effect::Prefix)
    }

    pub(super) fn take_edit(&mut self) -> Option<Edit> {
        if let Some(review) = self.review.as_mut() {
            return std::mem::take(&mut review.edit_requested).then(|| review.path.clone()).flatten().map(Edit::Plan);
        }
        let Body::Workflow(workflow) = &mut self.dialog.body else { return None };
        std::mem::take(&mut workflow.edit_requested).then(|| Edit::Script(workflow.script().to_string()))
    }

    pub(super) fn finish_edit(&mut self, text: &str) {
        if self.review.is_some() {
            self.edit_plan(text);
        } else if let Body::Workflow(workflow) = &mut self.dialog.body {
            workflow.edited(text);
            self.dialog.choices = workflow.choices();
            self.focus = self.focus.min(self.dialog.choices.len().saturating_sub(1));
        }
    }

    pub(super) fn paste(&mut self, text: &str) -> bool {
        if text.is_empty() {
            return true;
        }
        if let Some(amend) = &mut self.amend {
            amend.push_str(text);
        } else if self.focused_is_prefix() {
            self.prefix.push_str(text);
        } else if let Some(index) = self.dialog.choices.iter().position(|choice| matches!(choice.amend, Some(Amend::Plan | Amend::Reject))) {
            self.focus = index;
            self.amend = Some(text.to_owned());
        } else {
            return false;
        }
        true
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> KeyOutcome {
        if let Some(cancel) = self.interrupts.press(&key, std::time::Instant::now()) {
            return if cancel { self.reject() } else { KeyOutcome::Pending };
        }
        if let Unwanted::Offered { reported, .. } = &mut self.unwanted {
            if crate::keybindings::action(&key, &["PermissionPrompt"]).as_deref() == Some(REPORT_UNWANTED) {
                *reported = true;
                if super::panel::screen_reader_mode() {
                    crate::terminal_io::screen_reader::announce("[reported as unwanted, still waiting for your answer]", false);
                }
                return KeyOutcome::Pending;
            }
        }
        if self.takes_toggle() && crate::keybindings::action(&key, &["Global"]).as_deref() == Some("app:toggleTranscript") {
            if let Body::ToolUse(tool) = &mut self.dialog.body {
                tool.expanded = !tool.expanded;
            }
            return KeyOutcome::Pending;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if let Some(review) = &mut self.review {
            if review.scroll(key) {
                return KeyOutcome::Pending;
            }
            if ctrl && key.code == KeyCode::Char('g') && matches!(self.dialog.body, Body::Text { .. }) {
                review.edit_requested = true;
                return KeyOutcome::Pending;
            }
        }
        if let Body::Workflow(workflow) = &mut self.dialog.body {
            if ctrl && key.code == KeyCode::Char('g') {
                workflow.edit_requested = true;
                return KeyOutcome::Pending;
            }
        }
        if let Some(stray) = self.stray.as_mut() {
            if matches!(key.code, KeyCode::Char(_)) && !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER) {
                stray.typed = true;
                if let Some(no) = self.dialog.choices.iter().position(|choice| choice.effect == Effect::Reject) {
                    self.focus = no;
                }
                return KeyOutcome::Pending;
            }
        }
        if let Some(text) = self.amend.as_mut() {
            let plan_feedback = self.dialog.choices.get(self.focus).and_then(|choice| choice.amend) == Some(Amend::Plan);
            if plan_feedback && key.code == KeyCode::BackTab {
                if let Some(index) = self.dialog.cycle_choice {
                    let text = text.clone();
                    return self.decide(index, Some(text));
                }
            }
            match key.code {
                KeyCode::Esc => return self.reject(),
                KeyCode::Tab => self.amend = None,
                KeyCode::Up => {
                    self.amend = None;
                    self.focus = self.focus.saturating_sub(1);
                }
                KeyCode::Down => {
                    self.amend = None;
                    self.focus = (self.focus + 1).min(self.choice_count() - 1);
                }
                KeyCode::Backspace => {
                    text.pop();
                }
                KeyCode::Enter => {
                    // The plan's feedback row answers nothing while empty
                    // (`Ps("no")` returns with no reply).
                    if text.trim().is_empty() {
                        if !plan_feedback {
                            self.amend = None;
                        }
                    } else {
                        let text = text.clone();
                        return self.decide(self.focus, Some(text));
                    }
                }
                KeyCode::Char(c) if !ctrl => text.push(c),
                _ => {}
            }
            return KeyOutcome::Pending;
        }
        if let KeyCode::Char(c) = key.code {
            let typing = !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER) && !c.is_ascii_digit() && c != ' ';
            if typing && !super::panel::halfwidth(c).is_ascii_digit() && self.paste(c.encode_utf8(&mut [0; 4])) {
                return KeyOutcome::Pending;
            }
        }
        if self.dialog.choices.get(self.focus).and_then(|choice| choice.amend) == Some(Amend::Plan) {
            match key.code {
                KeyCode::Char(c) if !ctrl => {
                    self.amend = Some(c.to_string());
                    return KeyOutcome::Pending;
                }
                KeyCode::Enter => return KeyOutcome::Pending,
                _ => {}
            }
        }
        if self.focused_is_prefix() {
            match key.code {
                KeyCode::Backspace => {
                    self.prefix.pop();
                    return KeyOutcome::Pending;
                }
                KeyCode::Char(c) if !ctrl => {
                    self.prefix.push(c);
                    return KeyOutcome::Pending;
                }
                _ => {}
            }
        }
        // The choices are a Select (`select:*`); the mode-switch choice is
        // also the Confirmation key `confirm:cycleMode`.
        let last = self.choice_count().saturating_sub(1);
        match crate::keybindings::action(&key, &["Confirmation", "Select"]).as_deref() {
            Some("select:cancel") => return self.reject(),
            Some(action @ ("select:previous" | "select:next")) => {
                let before = self.focus;
                self.focus = if action == "select:next" { (self.focus + 1).min(last) } else { self.focus.saturating_sub(1) };
                let off_end = if action == "select:next" { before == last } else { last == 0 };
                if self.focus != before || off_end {
                    if let Some(stray) = self.stray.as_mut() {
                        *stray = Stray::default();
                    }
                }
                return KeyOutcome::Pending;
            }
            Some("select:first") => {
                self.focus = 0;
                return KeyOutcome::Pending;
            }
            Some("select:last") => {
                self.focus = last;
                return KeyOutcome::Pending;
            }
            Some("select:accept") if self.stray.is_some_and(|stray| stray.typed) => {
                if let Some(stray) = self.stray.as_mut() {
                    stray.warned = true;
                }
                return KeyOutcome::Pending;
            }
            Some("select:accept") => return self.decide(self.focus, None),
            Some("confirm:cycleMode") => {
                if let Some(index) = self.dialog.cycle_choice {
                    return self.decide(index, None);
                }
                return KeyOutcome::Pending;
            }
            _ => {}
        }
        match super::panel::select_code(key.code) {
            KeyCode::Tab => {
                if self.dialog.choices[self.focus].amend.is_some() {
                    self.amend = Some(String::new());
                }
            }
            KeyCode::Char(c) if c.is_ascii_digit() && !ctrl => {
                let index = c.to_digit(10).unwrap_or(0) as usize;
                if (1..=self.choice_count()).contains(&index) {
                    self.focus = index - 1;
                    if self.dialog.choices[self.focus].amend == Some(Amend::Plan) {
                        return KeyOutcome::Pending;
                    }
                    return self.decide(index - 1, None);
                }
                if index > self.choice_count() {
                    if let Some(no) = self.dialog.choices.iter().position(|choice| choice.effect == Effect::Reject) {
                        self.focus = no;
                    }
                }
            }
            _ => {}
        }
        KeyOutcome::Pending
    }

    fn report_in_title(&self) -> bool {
        !super::panel::screen_reader_mode() && (!self.dialog.footer || self.source.as_ref().is_some_and(RequestSource::stoppable))
    }

    fn aside_texts(&self) -> Vec<String> {
        let mut texts: Vec<String> = Vec::new();
        if self.report_in_title() {
            match &self.unwanted {
                Unwanted::Offered { reported: true, .. } => texts.push("reported, thanks".into()),
                Unwanted::Offered { chord, .. } => {
                    texts.push(format!("{chord} to report unwanted prompt"));
                    texts.push(format!("{chord} to report"));
                }
                Unwanted::Off => {}
            }
        }
        if let Some(position) = &self.position {
            for text in &mut texts {
                *text = format!("{text} \u{b7} {position}");
            }
            texts.push(position.clone());
        }
        texts
    }

    pub(super) fn push_position(&self, title_row: &mut Vec<Span<'static>>, width: usize, dim: Style) {
        // The row so far is the padding column, then the title and source.
        let used: usize = title_row.iter().map(|span| bun_width::width(&span.content)).sum();
        let row_columns = width.saturating_sub(2);
        let Some(label) = self.aside_texts().into_iter().find(|text| used.saturating_sub(1) + bun_width::width(text) < row_columns) else { return };
        title_row.push(Span::raw(" ".repeat(row_columns + 1 - used - bun_width::width(&label))));
        title_row.push(Span::styled(label, dim));
    }

    pub(super) fn takes_toggle(&self) -> bool {
        let Body::ToolUse(tool) = &self.dialog.body else { return false };
        let columns = crossterm::terminal::size().map_or(80, |(columns, _)| columns as usize);
        tool.description_rows(columns).1
    }

    fn toggle_hint(tool: &ToolUse) -> String {
        let chord = crate::keybindings::shortcut("app:toggleTranscript", "Global", "ctrl+o");
        let action = if tool.expanded { "collapse description" } else { "expand description" };
        let hint = crate::keybindings::key_hint(&chord, action);
        if hint.is_empty() { hint } else { format!("({hint})") }
    }

    fn push_description(out: &mut Vec<Line<'static>>, tool: &ToolUse, width: usize, theme: &Theme) {
        let dim = theme.dim_style();
        let (rows, cut) = tool.description_rows(width);
        let text = if tool.mcp { dim.add_modifier(Modifier::ITALIC) } else { dim };
        for row in rows {
            out.push(Line::from(vec![Span::raw(" "), Span::styled("\u{2502}", Style::default().add_modifier(Modifier::DIM)), Span::raw(" "), Span::styled(row, text)]));
        }
        if cut {
            let hint = Self::toggle_hint(tool);
            if !hint.is_empty() {
                out.push(Line::from(vec![Span::raw(" "), Span::styled(hint, dim)]));
            }
        }
    }

    fn push_lead(&self, out: &mut Vec<Line<'static>>, inner: usize, theme: &Theme) {
        let dim = theme.dim_style();
        match &self.dialog.body {
            Body::Command { description, .. } => push_gutter_text(out, description, dim, inner, needs_gutter(description)),
            Body::Skill { .. } => push_wrapped(out, &[(SKILL_LEAD.to_string(), Style::default())], inner, " ", " "),
            Body::ToolUse(tool) if tool.mcp => {
                const BADGE: &str = " (MCP)";
                let head = end_cut(&format!("{} Tool:", tool.name), inner.saturating_sub(BADGE.len()).max(1));
                out.push(Line::from(vec![Span::raw(" "), Span::styled(head, Style::default().add_modifier(Modifier::BOLD)), Span::styled(BADGE, dim)]));
                let width = inner + 2;
                let empty = tool.args.as_ref().is_some_and(|args| ToolUse::entries(args, width).is_empty());
                if empty && tool.description.is_empty() {
                    out.push(Line::default());
                }
            }
            Body::ToolUse(tool) if !tool.description.is_empty() => Self::push_description(out, tool, inner + 2, theme),
            _ => {}
        }
    }

    fn push_tail(&self, out: &mut Vec<Line<'static>>, width: usize, theme: &Theme) {
        let Body::ToolUse(tool) = &self.dialog.body else { return };
        if !tool.mcp || tool.description.is_empty() {
            return;
        }
        if tool.args.as_ref().is_some_and(|args| ToolUse::entries(args, width).is_empty()) {
            out.push(Line::default());
        }
        let italic = Style::default().add_modifier(Modifier::ITALIC);
        let about = width.saturating_sub(2).max(1);
        let name = end_cut(&tool.name, about.saturating_sub("About the  Tool:".len()).max(1));
        out.push(Line::from(vec![
            Span::raw(" "),
            Span::styled("About the ", italic),
            Span::styled(name, italic.add_modifier(Modifier::BOLD)),
            Span::styled(" Tool:", italic),
        ]));
        Self::push_description(out, tool, width, theme);
        out.push(Line::default());
    }

    fn push_countdown(&self, out: &mut Vec<Line<'static>>, inner: usize, theme: &Theme) {
        let Some(at) = self.expires else { return };
        let left = at.saturating_duration_since(std::time::Instant::now()).as_millis();
        let text = format!(
            "\u{26a0} Claude Code will automatically block this request in {}:{:02}, to avoid holding up an unattended session",
            left / 60_000,
            left % 60_000 / 1000
        );
        push_wrapped(out, &[(text, Style::default().fg(theme.warning))], inner, " ", " ");
        out.push(Line::default());
    }

    pub(super) fn lines(&self, width: u16, rows: u16, theme: &Theme) -> Vec<Line<'static>> {
        self.dialog_lines(width, rows, theme, true)
    }

    pub(super) fn dialog_lines(&self, width: u16, rows: u16, theme: &Theme, active: bool) -> Vec<Line<'static>> {
        let width = width.max(1) as usize;
        if let Body::Workflow(workflow) = &self.dialog.body {
            return workflow.lines(self, width, theme, active);
        }
        if let Some(review) = self.review.as_ref().filter(|_| active) {
            return review.lines(self, width, rows as usize, theme);
        }
        let accent = Style::default().fg(theme.suggestion);
        let dim = theme.dim_style();
        let dialog = &self.dialog;
        let inner = width.saturating_sub(2).max(1);
        let mut out = vec![Line::from(Span::styled("─".repeat(width), accent))];
        let titled = matches!(&dialog.body, Body::Card(card) if card_question_titles(card, width));
        let title = match &dialog.body {
            Body::Card(card) if titled => card.question.clone(),
            _ => dialog.title.clone(),
        };
        let title = if super::panel::screen_reader_mode() { format!("Permission Required: {title}") } else { title };
        let mut title_row = vec![Span::raw(" "), Span::styled(title, accent.add_modifier(Modifier::BOLD))];
        if let Some(origin) = &self.origin {
            title_row.push(Span::raw(" "));
            title_row.push(Span::styled("\u{b7} ", dim));
            title_row.push(Span::raw(origin.clone()));
        }
        self.push_position(&mut title_row, width, dim);
        out.push(Line::from(title_row));
        if let Some(subtitle) = &dialog.subtitle {
            let flat = subtitle.replace('\n', " ");
            let shown = if matches!(dialog.body, Body::Patch { .. } | Body::Create { .. }) { middle_cut(&flat, inner) } else { tail_within(&flat, inner) };
            out.push(Line::from(vec![Span::raw(" "), Span::styled(shown, dim)]));
        }
        self.push_lead(&mut out, inner, theme);
        let dashes = Line::from(Span::styled("╌".repeat(width), Style::default().fg(theme.subtle)));
        let framed = match &dialog.body {
            Body::Chrome { .. } | Body::Card(_) | Body::Lead(_) | Body::Skill { description: None } => false,
            Body::ToolUse(tool) => tool.args.as_ref().is_none_or(|args| !ToolUse::entries(args, width).is_empty()),
            _ => true,
        };
        let fits = match &dialog.body {
            Body::ToolLine { fields, .. } => fields + 20 < width,
            _ => true,
        };
        let margin = dialog.framed_margins && rows >= 28 && fits;
        if framed {
            if margin {
                out.push(Line::default());
            }
            out.push(dashes.clone());
        }
        match &dialog.body {
            Body::Text { text, gutter } | Body::Command { text, gutter, .. } => push_gutter_text(&mut out, text, Style::default(), inner, *gutter),
            Body::Skill { description: Some(description) } => push_gutter_text(&mut out, description, dim, inner, needs_gutter(description)),
            Body::Skill { description: None } => {}
            Body::ToolUse(tool) => match &tool.args {
                Some(args) => out.extend(entry_lines(&ToolUse::entries(args, width), ToolUse::content(width), dim)),
                None => {
                    let call = if tool.call.is_empty() { tool.name.clone() } else { format!("{}({})", tool.name, tool.call) };
                    push_gutter_text(&mut out, &call, Style::default(), inner, needs_gutter(&call));
                }
            },
            Body::Fields(fields) => {
                for field in fields {
                    push_wrapped(&mut out, &[(field.clone(), Style::default())], inner, " ", " ");
                }
            }
            Body::Create { content, path } => out.extend(create_preview(content, path, width, theme)),
            Body::Patch { hunks, indent, path, first_line } => out.extend(super::patch_preview(hunks, width, *indent, Some((path, first_line.as_deref())), theme)),
            Body::Chrome { notice, url } => {
                if let Some(notice) = notice {
                    out.push(Line::default());
                    push_wrapped(&mut out, &[(notice.clone(), dim)], inner, " ", " ");
                }
                match url {
                    Some((url, gutter)) => {
                        out.push(dashes.clone());
                        let rows = wrap_runs(&[(url.clone(), dim)], inner.saturating_sub(if *gutter { 2 } else { 0 }).max(1));
                        for row in rows {
                            let mut spans = if *gutter {
                                vec![Span::raw(" "), Span::styled("│", Style::default().add_modifier(Modifier::DIM)), Span::raw(" ")]
                            } else {
                                vec![Span::raw(" ")]
                            };
                            spans.extend(row);
                            out.push(Line::from(spans));
                        }
                        out.push(dashes.clone());
                    }
                    None => out.push(Line::default()),
                }
            }
            Body::Card(card) => out.extend(card_lines(card, titled, width, &dashes, theme)),
            Body::Workflow(_) => {}
            Body::Host(host) => push_wrapped(&mut out, &[("Host:".to_string(), dim), (format!(" {host}"), Style::default())], inner, " ", " "),
            Body::Lead(text) => {
                out.push(Line::default());
                push_wrapped(&mut out, &[(text.clone(), Style::default())], inner, " ", " ");
                out.push(Line::default());
            }
            Body::ToolLine { text, .. } => {
                for line in text.split('\n') {
                    push_wrapped(&mut out, &[(line.to_string(), Style::default())], inner, " ", " ");
                }
            }
        }
        if framed {
            out.push(dashes);
            if margin {
                out.push(Line::default());
            }
        }
        self.push_tail(&mut out, width, theme);
        if let Some(reasons) = &dialog.reason {
            let mut shares = reason_shares(reasons, width, usize::from(rows), theme).map(|shares| shares.map(Some)).unwrap_or_default();
            let consent_config = reasons.consent.as_ref().and_then(|reason| reason.config);
            for (index, reason) in [(0, &reasons.consent), (2, &reasons.ask_rule), (1, &reasons.streak)] {
                let Some(reason) = reason else { continue };
                let runs = reason_runs(reason, theme);
                let (gutter, drawn) = match shares[index].take() {
                    Some(drawn) => {
                        let wide = drawn.iter().any(|row| row.iter().map(|span| bun_width::width(&span.content)).sum::<usize>() > 80);
                        (drawn.len() > 1 || wide, drawn)
                    }
                    None => {
                        let gutter = reason_gutter(&runs);
                        let columns = if gutter { inner.saturating_sub(2).max(1) } else { inner };
                        (gutter, reason_lines(&runs).iter().flat_map(|line| wrap_runs(line, columns)).collect())
                    }
                };
                for row in drawn {
                    let mut spans = if gutter {
                        vec![Span::raw(" "), Span::styled("│", Style::default().add_modifier(Modifier::DIM)), Span::raw(" ")]
                    } else {
                        vec![Span::raw(" ")]
                    };
                    spans.extend(row);
                    out.push(Line::from(spans));
                }
                let config = match index {
                    0 => reason.config,
                    2 => reason.config.filter(|config| Some(*config) != consent_config),
                    _ => None,
                };
                if let Some(config) = config {
                    push_wrapped(&mut out, &[(config.to_string(), dim)], inner, " ", " ");
                }
            }
            self.push_countdown(&mut out, inner, theme);
            out.push(Line::default());
        } else {
            self.push_countdown(&mut out, inner, theme);
        }
        if let Some(warning) = dialog.warning {
            push_wrapped(&mut out, &[(warning.to_string(), Style::default().fg(theme.warning))], inner, " ", " ");
            out.push(Line::default());
        }
        if !dialog.question.is_empty() {
            push_wrapped(&mut out, &segments(&dialog.question, Style::default(), dim), inner, " ", " ");
        }
        self.push_choices(&mut out, width, " ", theme, active);
        if !active {
            return out;
        }
        if self.stray.is_some_and(|stray| stray.warned) {
            let text = crate::keybindings::byline(&[
                "Not answered yet".to_string(),
                crate::keybindings::keys_hint(&["up", "down"], "choose"),
                crate::keybindings::key_hint("escape", "decline"),
            ]);
            push_wrapped(&mut out, &[(text, Style::default().fg(theme.warning))], inner, " ", " ");
        }
        if dialog.footer {
            self.push_footer(&mut out, width, theme);
        }
        if matches!(dialog.body, Body::Chrome { .. } | Body::Host(_)) {
            out.push(Line::default());
        }
        out
    }

    fn push_choices(&self, out: &mut Vec<Line<'static>>, width: usize, inset: &str, theme: &Theme, active: bool) {
        let accent = Style::default().fg(theme.suggestion);
        let dim = theme.dim_style();
        let numbered = self.stray.is_none();
        let digits = self.dialog.choices.len().to_string().len();
        let indent = if numbered { digits + 4 } else { 2 };
        let label_width = width.saturating_sub(if numbered { indent + 1 } else { indent } + inset.len()).max(1);
        for (index, choice) in self.dialog.choices.iter().enumerate() {
            let first = out.len();
            let focused = active && index == self.focus;
            let base = if focused { accent } else if active { Style::default() } else { dim };
            let mut runs = segments(&choice.label, base, dim);
            if self.dialog.cycle_choice == Some(index) && choice.amend.is_none() {
                runs.push((" ".into(), base));
                if active {
                    runs.push(("(shift+tab)".into(), base.add_modifier(Modifier::BOLD)));
                }
            }
            let mut cursor_run: Option<(String, Style)> = None;
            if choice.effect == Effect::Prefix {
                if self.prefix.is_empty() {
                    let placeholder = match &self.dialog.body {
                        Body::Command { shell: Shell::PowerShell, .. } => "command prefix (e.g., Get-Process *)",
                        _ => "command prefix (e.g., npm run *)",
                    };
                    if focused {
                        runs.push((": ".to_string(), base));
                        let mut chars = placeholder.chars();
                        let first = chars.next().map(String::from).unwrap_or_default();
                        runs.push((first, Style::default().add_modifier(Modifier::REVERSED)));
                        runs.push((chars.as_str().to_string(), Style::default().add_modifier(Modifier::DIM)));
                    }
                } else {
                    runs.push((format!(": {}", self.prefix), base));
                    if focused {
                        cursor_run = Some((" ".to_string(), Style::default().add_modifier(Modifier::REVERSED)));
                    }
                }
            }
            if choice.amend == Some(Amend::Plan) && !focused {
                runs = vec![(PLAN_PLACEHOLDER.into(), dim)];
            }
            if focused {
                let plan = choice.amend == Some(Amend::Plan);
                if let (Some(text), Some(amend)) = (self.amend.as_deref().or(plan.then_some("")), choice.amend) {
                    if plan {
                        runs.clear();
                    } else {
                        runs.push((", ".to_string(), base));
                    }
                    if text.is_empty() {
                        let placeholder = match amend {
                            Amend::Accept => ACCEPT_PLACEHOLDER,
                            Amend::Reject => REJECT_PLACEHOLDER,
                            Amend::Plan => PLAN_PLACEHOLDER,
                        };
                        let mut chars = placeholder.chars();
                        let first = chars.next().map(String::from).unwrap_or_default();
                        runs.push((first, Style::default().add_modifier(Modifier::REVERSED)));
                        runs.push((chars.as_str().to_string(), Style::default().add_modifier(Modifier::DIM)));
                    } else {
                        runs.push((text.to_string(), Style::default()));
                        cursor_run = Some((" ".to_string(), Style::default().add_modifier(Modifier::REVERSED)));
                    }
                }
            }
            if let Some(note) = choice.note {
                runs.push((format!(" {note}"), if focused { accent.add_modifier(Modifier::DIM) } else { dim }));
            }
            if let Some(cursor) = cursor_run {
                runs.push(cursor);
            }
            let rows = wrap_runs(&runs, label_width);
            for (row_index, row) in rows.into_iter().enumerate() {
                let mut spans = if row_index == 0 {
                    let mut lead = vec![if focused { Span::styled("❯", accent) } else { Span::raw(" ") }, Span::raw(" ")];
                    if numbered {
                        let number = format!("{}.", index + 1);
                        lead.push(Span::styled(format!("{number:<width$}", width = digits + 2), dim));
                    }
                    lead
                } else {
                    vec![Span::raw(" ".repeat(indent))]
                };
                spans.extend(row);
                out.push(Line::from(spans));
            }
            if choice.amend == Some(Amend::Plan) && self.dialog.cycle_choice.is_some() {
                out.push(Line::from(vec![Span::raw(" ".repeat(indent)), Span::styled(PLAN_FEEDBACK_HINT, dim)]));
            }
            for line in &mut out[first..] {
                line.spans.insert(0, Span::raw(inset.to_string()));
            }
            if !active {
                continue;
            }
            let (code, count) = if index >= self.focus { (KeyCode::Down, index - self.focus) } else { (KeyCode::Up, self.focus - index) };
            let mut keys = super::hit::presses(code, count);
            if choice.effect != Effect::Prefix && choice.amend != Some(Amend::Plan) {
                keys.push(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            }
            super::hit::tag_rows(&mut out[first..], &super::hit::Target::option("permission", keys), inset.len(), width.saturating_sub(inset.len()));
        }
    }

    fn push_footer(&self, out: &mut Vec<Line<'static>>, width: usize, theme: &Theme) {
        out.push(Line::default());
        if let Some(key) = self.interrupts.pending() {
            out.push(Line::styled(format!(" Press {key} again to cancel"), theme.dim_style()));
            return;
        }
        const CANCEL: &str = "esc to cancel";
        const AMEND: &str = "tab to amend";
        let amendable = self.dialog.choices.get(self.focus).is_some_and(|choice| choice.amend.is_some());
        let amend = self.amend.is_none() && amendable;
        let screen_reader = super::panel::screen_reader_mode();
        let stoppable = self.source.as_ref().is_some_and(RequestSource::stoppable);
        let (hint, thanks) = match &self.unwanted {
            _ if stoppable && !screen_reader => (String::new(), ""),
            Unwanted::Offered { reported: true, .. } if !screen_reader => (String::new(), "reported, thanks"),
            Unwanted::Offered { chord, .. } => (format!("{chord} to report unwanted prompt"), ""),
            Unwanted::Off => (String::new(), ""),
        };
        let kill = if stoppable {
            let keys = crate::keybindings::shortcut("chat:killAgents", "Chat", "ctrl+x ctrl+k");
            if keys.is_empty() { String::new() } else { format!("{keys} {} to stop background agents", if self.kill_armed { "again" } else { "twice" }) }
        } else {
            String::new()
        };
        let whole = [CANCEL, AMEND, kill.as_str(), hint.as_str()].iter().filter(|part| !part.is_empty()).copied().collect::<Vec<_>>().join(" \u{b7} ");
        let fits = bun_width::width(&whole) <= width.saturating_sub(4);
        let dim = theme.dim_style();
        let kill_style = if self.kill_armed { dim.fg(theme.text) } else { dim };
        let parts: Vec<(&str, Style)> = [
            amend.then_some((AMEND, dim)),
            Some((CANCEL, dim)),
            (!thanks.is_empty()).then_some((thanks, dim)),
            (!kill.is_empty()).then_some((kill.as_str(), kill_style)),
            (fits && !hint.is_empty()).then_some((hint.as_str(), dim)),
        ]
        .into_iter()
        .flatten()
        .collect();
        let text = parts.iter().map(|(part, _)| *part).collect::<Vec<_>>().join(" \u{b7} ");
        let room = width.saturating_sub(2).max(1);
        if hint.is_empty() && thanks.is_empty() && kill.is_empty() {
            push_wrapped(out, &[(text, dim)], room, " ", " ");
        } else if bun_width::width(&text) <= room {
            let mut spans = vec![Span::raw(" ")];
            for (index, (part, style)) in parts.into_iter().enumerate() {
                if index > 0 {
                    spans.push(Span::styled(" \u{b7} ", dim));
                }
                spans.push(Span::styled(part.to_string(), style));
            }
            out.push(Line::from(spans));
        } else {
            out.push(Line::from(vec![Span::raw(" "), Span::styled(truncate_end(&text, room), dim)]));
        }
    }
}

fn truncate_end(text: &str, width: usize) -> String {
    if bun_width::width(text) <= width {
        return text.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let cells = bun_width::width(ch.encode_utf8(&mut [0; 4]));
        if used + cells > width.saturating_sub(1) {
            break;
        }
        used += cells;
        out.push(ch);
    }
    out.push('\u{2026}');
    out
}

fn segments(segs: &[Seg], base: Style, dim: Style) -> Vec<(String, Style)> {
    segs.iter()
        .map(|seg| {
            let style = if seg.dim { dim } else { base };
            let style = if seg.bold { style.add_modifier(Modifier::BOLD) } else { style };
            (seg.text.clone(), style)
        })
        .collect()
}

fn needs_gutter(text: &str) -> bool {
    text.contains('\n') || bun_width::width(text) > 80
}

fn push_gutter_text(out: &mut Vec<Line<'static>>, text: &str, style: Style, inner: usize, gutter: bool) {
    if !gutter {
        for line in text.split('\n') {
            push_wrapped(out, &[(line.to_string(), style)], inner, " ", " ");
        }
        return;
    }
    let gutter_style = Style::default().add_modifier(Modifier::DIM);
    for line in text.split('\n') {
        for row in wrap_runs(&[(line.to_string(), style)], inner.saturating_sub(2).max(1)) {
            let mut spans = vec![Span::raw(" "), Span::styled("\u{2502}", gutter_style), Span::raw(" ")];
            spans.extend(row);
            out.push(Line::from(spans));
        }
    }
}

fn entry_lines(entries: &[Entry], content: usize, dim: Style) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    let gutter = Style::default().add_modifier(Modifier::DIM);
    for entry in entries {
        match entry {
            Entry::Inline { key, text } => {
                for row in wrap_runs(&[(format!("{key}: "), dim), (text.clone(), Style::default())], content.max(1)) {
                    let mut spans = vec![Span::raw(" ")];
                    spans.extend(row);
                    out.push(Line::from(spans));
                }
            }
            Entry::Block { key, text } => {
                for row in wrap_runs(&[(format!("{key}:"), dim)], content.saturating_sub(2).max(10)) {
                    let mut spans = vec![Span::raw(" ")];
                    spans.extend(row);
                    out.push(Line::from(spans));
                }
                for line in text.split('\n') {
                    for row in super::hard_wrap_width(line, content.saturating_sub(4).max(10)) {
                        out.push(Line::from(vec![Span::raw("   "), Span::styled("\u{2502}", gutter), Span::raw(" "), Span::raw(row)]));
                    }
                }
            }
        }
    }
    out
}

pub(super) fn rejected_plan(out: &mut Vec<Line<'static>>, text: &str, width: usize, theme: &Theme) {
    out.push(Line::styled("  ⎿ \u{a0}Rejected Claude's plan:", theme.dim_style()));
    let available = width.saturating_sub(9).max(1);
    let mut rows = Vec::new();
    for (line, _) in super::markdown::render(text, theme, true) {
        let runs: Vec<_> = line.spans.into_iter().map(|span| (span.content.into_owned(), line.style.patch(span.style))).collect();
        push_wrapped(&mut rows, &runs, available, "", "");
    }
    let inner = rows.iter().map(Line::width).max().unwrap_or(0).max(19).min(available);
    let border = Style::default().fg(theme.mode_plan);
    let rule = "─".repeat(inner + 2);
    out.push(Line::from(vec![Span::raw("     "), Span::styled(format!("╭{rule}╮"), border)]));
    for row in rows {
        let pad = inner.saturating_sub(row.width());
        let mut line = Line::from(vec![Span::raw("     "), Span::styled("│", border), Span::raw(" ")]);
        line.spans.extend(row.spans);
        line.push_span(" ".repeat(pad + 1));
        line.push_span(Span::styled("│", border));
        out.push(line);
    }
    out.push(Line::from(vec![Span::raw("     "), Span::styled(format!("╰{rule}╯"), border)]));
}

fn push_wrapped(out: &mut Vec<Line<'static>>, runs: &[(String, Style)], width: usize, first: &str, rest: &str) {
    for (index, row) in wrap_runs(runs, width).into_iter().enumerate() {
        let mut spans = vec![Span::raw(if index == 0 { first.to_string() } else { rest.to_string() })];
        spans.extend(row);
        out.push(Line::from(spans));
    }
}

fn create_preview(content: &str, path: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let body = content.strip_suffix('\n').unwrap_or(content);
    let first_line = body.split('\n').next().map(crate::mods::dev_mods::readable);
    let mut highlighter = (!super::panel::screen_reader_mode()).then(|| super::markdown::FileHighlighter::new(path, first_line.as_deref(), theme));
    let mut painted = |text: &str| -> Vec<Style> {
        let spans = match highlighter.as_mut() {
            Some(highlighter) => highlighter.line(text),
            None => vec![Span::raw(text.to_string())],
        };
        let mut styles: Vec<Style> = spans.iter().flat_map(|span| std::iter::repeat_n(span.style, span.content.chars().count())).collect();
        styles.resize(text.chars().count(), Style::default());
        styles
    };
    if body.is_empty() {
        let text = "(No content)";
        let styles = painted(text);
        let mut spans = vec![Span::raw(" ")];
        spans.extend(styled_runs(text, &styles));
        return vec![Line::from(spans)];
    }
    let rows: Vec<&str> = body.split('\n').collect();
    let m = rows.len().to_string().len() + 1;
    let number_style = Style::default().add_modifier(Modifier::DIM);
    let content_w = width.saturating_sub(m + 3).max(1);
    let mut out = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        let styles = painted(row);
        let mut at = 0;
        for (part, chunk) in super::hard_wrap_width(row, content_w).into_iter().enumerate() {
            let mut spans = vec![Span::raw(" ")];
            if part == 0 {
                spans.push(Span::styled(format!("{:>m$} ", index + 1), number_style));
            } else {
                spans.push(Span::raw(" ".repeat(m + 1)));
            }
            let count = chunk.chars().count();
            spans.extend(styled_runs(&chunk, styles.get(at..).unwrap_or_default()));
            at += count;
            out.push(Line::from(spans));
        }
    }
    out
}

fn styled_runs(text: &str, styles: &[Style]) -> Vec<Span<'static>> {
    let mut out: Vec<Span<'static>> = Vec::new();
    for (index, ch) in text.chars().enumerate() {
        let style = if ch == ' ' && index > 0 { Style::default() } else { styles.get(index).copied().unwrap_or_default() };
        match out.last_mut() {
            Some(last) if last.style == style => last.content.to_mut().push(ch),
            _ => out.push(Span::styled(ch.to_string(), style)),
        }
    }
    out
}

pub(super) fn wrap_runs(runs: &[(String, Style)], width: usize) -> Vec<Vec<Span<'static>>> {
    let width = width.max(1);
    let chars: Vec<(char, Style)> = runs
        .iter()
        .flat_map(|(text, style)| text.chars().map(move |c| (c, *style)))
        .collect();
    let cell = |c: char| c.width().unwrap_or(0);
    let mut rows: Vec<Vec<(char, Style)>> = vec![Vec::new()];
    let row_width = |row: &Vec<(char, Style)>| row.iter().map(|(c, _)| cell(*c)).sum::<usize>();
    let words: Vec<&[(char, Style)]> = chars.split(|(c, _)| *c == ' ').collect();
    let mut offset = 0;
    for (index, word) in words.iter().enumerate() {
        let space = if index > 0 { chars.get(offset - 1).copied() } else { None };
        offset += word.len() + 1;
        let mut length = row_width(rows.last().expect("rows"));
        if let Some(space) = space {
            if length >= width {
                rows.push(Vec::new());
                length = 0;
            }
            rows.last_mut().expect("rows").push(space);
            length += 1;
        }
        let word_width: usize = word.iter().map(|(c, _)| cell(*c)).sum();
        if word_width > width {
            let remaining = width.saturating_sub(length);
            let this_line = 1 + (word_width.saturating_sub(remaining).saturating_sub(1)) / width;
            let next_line = (word_width.saturating_sub(1)) / width;
            if next_line < this_line {
                rows.push(Vec::new());
            }
            let mut visible = row_width(rows.last().expect("rows"));
            for (position, item) in word.iter().enumerate() {
                rows.last_mut().expect("rows").push(*item);
                visible += cell(item.0);
                if visible >= width && position + 1 < word.len() {
                    rows.push(Vec::new());
                    visible = 0;
                }
            }
            if visible == 0 && rows.len() > 1 && !rows.last().expect("rows").is_empty() {
                let tail = rows.pop().expect("rows");
                rows.last_mut().expect("rows").extend(tail);
            }
            continue;
        }
        if length + word_width > width && length > 0 && word_width > 0 {
            rows.push(Vec::new());
        }
        rows.last_mut().expect("rows").extend_from_slice(word);
    }
    rows.into_iter()
        .enumerate()
        .map(|(index, mut row)| {
            if index > 0 {
                let lead = row.iter().take_while(|(c, _)| *c == ' ').count();
                row.drain(..lead);
            }
            let mut spans: Vec<Span<'static>> = Vec::new();
            let mut text = String::new();
            let mut current: Option<Style> = None;
            for (c, style) in row {
                if current.is_some_and(|existing| existing != style) {
                    spans.push(Span::styled(std::mem::take(&mut text), current.expect("style")));
                }
                current = Some(style);
                text.push(c);
            }
            if let Some(style) = current {
                spans.push(Span::styled(text, style));
            }
            spans
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Color;

    fn rows(runs: &[(&str, Style)], width: usize) -> Vec<String> {
        let runs: Vec<(String, Style)> = runs.iter().map(|(text, style)| (text.to_string(), *style)).collect();
        wrap_runs(&runs, width)
            .into_iter()
            .map(|row| row.iter().map(|span| span.content.as_ref()).collect::<String>().trim_end().to_string())
            .collect()
    }

    #[test]
    fn prefixes_follow_the_reference() {
        assert_eq!(bash_prefix("npm run build --workspace packages/core && echo done"), "npm run *");
        assert_eq!(bash_prefix("git push origin main"), "git push *");
        assert_eq!(bash_prefix("curl -s https://example.com"), "curl *");
        assert_eq!(bash_prefix("NODE_ENV=test npm test"), "npm test *");
        assert_eq!(bash_prefix("FOO=1 npm test"), "FOO=1 npm test");
        assert_eq!(bash_prefix("sudo rm -rf x"), "sudo rm -rf x");
    }

    #[test]
    fn option_labels_wrap_like_ink() {
        let plain = Style::default();
        assert_eq!(
            rows(&[("Yes, and switch to auto mode · auto mode handles these prompts for you", plain)], 54),
            vec!["Yes, and switch to auto mode · auto mode handles these", "prompts for you"],
        );
        assert_eq!(
            rows(&[("Yes, and switch to accept edits (auto-approve file edits and common file commands) for this session (shift+tab)", plain)], 74),
            vec!["Yes, and switch to accept edits (auto-approve file edits and common file", "commands) for this session (shift+tab)"],
        );
        assert_eq!(rows(&[("abcdefghij", plain)], 4), vec!["abcd", "efgh", "ij"]);
    }

    #[test]
    fn relative_paths_climb_out_of_the_working_directory() {
        assert_eq!(relative_display(Path::new("/a/b/cwd/new.txt"), Path::new("/a/b/cwd")), "new.txt");
        assert_eq!(relative_display(Path::new("/a/b/outside/made.txt"), Path::new("/a/b/cwd")), "../outside/made.txt");
    }

    #[test]
    fn read_approval_names_the_file_and_only_offers_a_folder_grant_outside() {
        let root = crate::platform::canonicalize(std::env::temp_dir()).unwrap();
        let cwd = root.join("work");
        let policy = PermissionPolicy::new(Mode::Manual, &[], &[], &[], cwd.clone(), vec![], false);
        let card = |path: &str| read_dialog(&Request {
            tool: "Read", input: &serde_json::json!({"file_path": path}), reason: None, part: None,
            streak: None, policy: &policy, cwd: &cwd, model: "claude-haiku-5-5",
        });
        let outside = card("../outside");
        assert!(matches!(outside.body, Body::ToolLine { text, .. } if text == format!("Read({})", root.join("outside").display())));
        assert!(matches!(&outside.choices[1].effect, Effect::Grant(updates) if matches!(updates.as_slice(), [PermissionUpdate::AddRules { persist: false, .. }])));
        assert_eq!(card("inside").choices[1].effect, Effect::Grant(vec![PermissionUpdate::SetMode(Mode::AcceptEdits)]));
    }

    #[test]
    fn exit_plan_mode_builds_dedicated_approval_card() {
        let policy = PermissionPolicy::new(
            Mode::Plan,
            &[],
            &[],
            &[],
            PathBuf::from("/tmp"),
            vec![],
            false,
        );
        let input = serde_json::json!({ "plan": "1. Fix bug\n2. Add test" });
        let req = Request {
            tool: "ExitPlanMode",
            input: &input,
            reason: None,
            part: None,
            streak: None,
            policy: &policy,
            cwd: Path::new("/tmp"),
            model: "claude-haiku-4-5",
        };
        let state = build(&req);
        assert_eq!(state.dialog.title, "Ready to code?");
        assert_eq!(state.dialog.subtitle.as_deref(), Some("Here is Claude's plan:"));
        assert_eq!(state.dialog.choices.len(), 3);
        assert_eq!(state.dialog.choices[0].effect, Effect::Grant(vec![PermissionUpdate::SetMode(Mode::AcceptEdits)]));
        assert_eq!(state.dialog.choices[1].effect, Effect::Grant(vec![PermissionUpdate::SetMode(Mode::Default)]));
        assert_eq!(state.dialog.choices[2].effect, Effect::Reject);
    }

    #[test]
    fn shift_tab_in_the_plan_feedback_approves_the_plan_with_it() {
        let policy = PermissionPolicy::new(Mode::Plan, &[], &[], &[], PathBuf::from("/tmp"), vec![], false);
        let input = serde_json::json!({ "plan": "1. Fix bug" });
        let req = Request { tool: "ExitPlanMode", input: &input, reason: None, part: None, streak: None, policy: &policy, cwd: Path::new("/tmp"), model: "claude-haiku-4-5" };
        let mut state = build(&req);
        state.review_plan(None);
        let theme = Theme::for_name_with_color_level("dark", 3);
        let text: Vec<String> = state.lines(80, 30, &theme).iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect()).collect();
        assert_eq!(text[1], " Ready to code?");
        assert!(text.len() < 24, "short plans leave the transcript visible");
        let at = text.iter().position(|row| row.contains(PLAN_PLACEHOLDER)).expect("feedback row");
        assert_eq!(text[at + 1].trim_start(), "shift+tab to approve with this feedback");
        state.focus = 2;
        state.key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        for c in "smaller steps".chars() {
            state.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        match state.key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT)) {
            KeyOutcome::Decided { response: PermissionResponse::Allow { updates, feedback, .. }, mode, .. } => {
                assert_eq!(updates, vec![PermissionUpdate::SetMode(Mode::AcceptEdits)]);
                assert_eq!(feedback.as_deref(), Some("smaller steps"));
                assert_eq!(mode, Some(Mode::AcceptEdits));
            }
            other => panic!("expected an approval, got {other:?}"),
        }
    }

    #[test]
    fn a_subagents_plan_card_is_yes_or_no_and_typed_text_moves_to_no() {
        let policy = PermissionPolicy::new(Mode::Plan, &[], &[], &[], PathBuf::from("/tmp"), vec![], false);
        let input = serde_json::json!({ "plan": "1. Fix bug" });
        let req = Request { tool: "ExitPlanMode", input: &input, reason: None, part: None, streak: None, policy: &policy, cwd: Path::new("/tmp"), model: "claude-haiku-4-5" };
        let mut state = build(&req);
        agent_plan_card(&mut state, &input);
        let theme = Theme::for_name_with_color_level("dark", 3);
        let screen = |state: &DialogState| -> Vec<String> {
            let lines = state.lines(80, 30, &theme);
            let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, lines.len() as u16)).unwrap();
            terminal.draw(|f| f.render_widget(ratatui::widgets::Paragraph::new(lines.clone()), f.area())).unwrap();
            let buffer = terminal.backend().buffer().clone();
            (0..buffer.area.height)
                .map(|y| (0..buffer.area.width).map(|x| buffer[(x, y)].symbol().to_string()).collect::<String>().trim_end().to_string())
                .collect()
        };
        let rows = screen(&state);
        let at = rows.iter().position(|row| row == " Would you like to proceed?").unwrap_or_else(|| panic!("{rows:#?}"));
        assert_eq!(rows[at + 1], " ❯ Yes, and switch to default (ask each time) for this session");
        assert_eq!(rows[at + 2], "   No");
        assert!(!rows.iter().any(|row| row.contains("tab to amend")), "{rows:#?}");
        assert!(matches!(state.key(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE)), KeyOutcome::Pending));
        assert_eq!(state.focus, 1);
        assert!(matches!(state.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)), KeyOutcome::Pending));
        let rows = screen(&state);
        assert!(rows.iter().any(|row| row == " Not answered yet · ↑/↓ to choose · esc to decline"), "{rows:#?}");
        state.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert!(!screen(&state).iter().any(|row| row.contains("Not answered yet")));
        match state.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)) {
            KeyOutcome::Decided { response: PermissionResponse::Allow { updates, .. }, mode, .. } => {
                assert_eq!(updates, vec![PermissionUpdate::SetMode(Mode::Default)]);
                assert_eq!(mode, Some(Mode::Default));
            }
            other => panic!("expected an approval, got {other:?}"),
        }
        let huge = serde_json::json!({ "plan": "x".repeat(PLAN_SHOWN_MAX + 1) });
        let mut state = build(&Request { input: &huge, ..req });
        agent_plan_card(&mut state, &huge);
        assert_eq!(state.dialog.choices.len(), 1);
        assert_eq!(state.dialog.choices[0].effect, Effect::Reject);
    }

    #[test]
    fn an_empty_plan_asks_to_exit_plan_mode_with_yes_or_no() {
        let policy = PermissionPolicy::new(Mode::Plan, &[], &[], &[], PathBuf::from("/tmp"), vec![], false);
        let input = serde_json::json!({ "plan": "  \n" });
        let req = Request { tool: "ExitPlanMode", input: &input, reason: None, part: None, streak: None, policy: &policy, cwd: Path::new("/tmp"), model: "claude-haiku-4-5" };
        let theme = Theme::for_name_with_color_level("dark", 3);
        let text = |state: &DialogState| -> Vec<String> {
            state.lines(80, 30, &theme).iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>().trim_end().to_string()).collect()
        };
        let mut state = build(&req);
        let rows = text(&state);
        assert_eq!(
            rows[1..],
            [" Exit plan mode?", "", " Claude wants to exit plan mode", "", " ❯ 1. Yes, and switch to default (ask each time) for this session", "   2. No"],
            "{rows:#?}"
        );
        match state.clone().key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)) {
            KeyOutcome::Decided { response: PermissionResponse::Allow { updates, .. }, mode, .. } => {
                assert_eq!(updates, vec![PermissionUpdate::SetMode(Mode::Default)]);
                assert_eq!(mode, Some(Mode::Default));
            }
            other => panic!("expected an approval, got {other:?}"),
        }
        assert!(matches!(state.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)), KeyOutcome::Decided { response: PermissionResponse::Deny { .. }, .. }));
        let mut state = build(&req);
        agent_plan_card(&mut state, &input);
        let rows = text(&state);
        assert_eq!(rows[1..], [" Exit plan mode?", "", " Claude wants to exit plan mode", "", " ❯ Yes, and switch to default (ask each time) for this session", "   No"], "{rows:#?}");
    }

    #[test]
    fn typing_while_a_yes_row_is_selected_becomes_feedback_for_claude() {
        let policy = PermissionPolicy::new(Mode::Plan, &[], &[], &[], PathBuf::from("/tmp"), vec![], false);
        let input = serde_json::json!({ "plan": "1. Fix bug" });
        let req = Request { tool: "ExitPlanMode", input: &input, reason: None, part: None, streak: None, policy: &policy, cwd: Path::new("/tmp"), model: "claude-haiku-4-5" };
        for yes_row in [0, 1] {
            let mut state = build(&req);
            state.focus = yes_row;
            for c in "keep it small".chars() {
                assert!(matches!(state.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)), KeyOutcome::Pending));
            }
            assert_eq!(state.focus, 2, "the words move to the keep-planning row");
            assert_eq!(state.amend.as_deref(), Some("keep it small"));
            match state.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)) {
                KeyOutcome::Decided { response: PermissionResponse::Deny { feedback }, stops, .. } => {
                    assert_eq!(feedback.as_deref(), Some("keep it small"));
                    assert!(!stops);
                }
                other => panic!("expected feedback, got {other:?}"),
            }
        }
        let mut state = build(&req);
        match state.key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE)) {
            KeyOutcome::Decided { response: PermissionResponse::Allow { .. }, mode, .. } => assert_eq!(mode, Some(Mode::Default)),
            other => panic!("a digit still picks its row, got {other:?}"),
        }
        let mut state = build(&req);
        assert!(matches!(state.key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL)), KeyOutcome::Pending));
        assert_eq!((state.focus, state.amend.as_deref()), (0, None), "a chord is not typing");
    }

    #[test]
    fn the_keep_planning_row_takes_typing_and_answers_nothing_while_empty() {
        let policy = PermissionPolicy::new(Mode::Plan, &[], &[], &[], PathBuf::from("/tmp"), vec![], false);
        let input = serde_json::json!({ "plan": "1. Fix bug" });
        let req = Request { tool: "ExitPlanMode", input: &input, reason: None, part: None, streak: None, policy: &policy, cwd: Path::new("/tmp"), model: "claude-haiku-4-5" };
        let mut state = build(&req);
        state.focus = 2;
        assert!(matches!(state.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)), KeyOutcome::Pending), "empty feedback answers nothing");
        for c in "use 2 files".chars() {
            assert!(matches!(state.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)), KeyOutcome::Pending));
        }
        assert_eq!(state.amend.as_deref(), Some("use 2 files"));
        match state.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)) {
            KeyOutcome::Decided { response: PermissionResponse::Deny { feedback }, stops, .. } => {
                assert_eq!(feedback.as_deref(), Some("use 2 files"));
                assert!(!stops, "feedback keeps the turn going");
            }
            other => panic!("expected a refusal with feedback, got {other:?}"),
        }
    }

    #[test]
    fn a_destructive_note_sits_under_the_reason_in_the_warning_colour() {
        let policy = PermissionPolicy::new(Mode::Default, &[], &[], &[], PathBuf::from("/tmp"), vec![], false);
        let input = serde_json::json!({ "command": "git reset --hard" });
        let req = Request { tool: "Bash", input: &input, reason: None, part: None, streak: None, policy: &policy, cwd: Path::new("/tmp"), model: "claude-haiku-4-5" };
        let mut state = build(&req);
        state.dialog.warning = crate::bash_guards::destructive::bash_warning("git reset --hard");
        let theme = Theme::for_name_with_color_level("dark", 3);
        let lines = state.lines(60, 20, &theme);
        let text: Vec<String> = lines.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect()).collect();
        let at = text.iter().position(|row| row == " Note: may discard uncommitted changes").expect("note row");
        assert_eq!(text[at + 1], "");
        assert_eq!(text[at + 2], " Do you want to proceed?");
        assert_eq!(lines[at].spans[1].style.fg, Some(theme.warning));
    }

    #[test]
    fn a_hook_ask_names_the_hook_its_reason_and_where_it_is_declared() {
        let policy = PermissionPolicy::new(Mode::Default, &[], &[], &[], PathBuf::from("/tmp"), vec![], false);
        let input = serde_json::json!({ "command": "rm -rf build" });
        let denial = Denial {
            message: String::new(), code: "hook:PreToolUse", kind: "user-rejected", reason_type: Some("hook"),
            reason: Some("needs review".into()), transcript_reason_type: None, stream_reason_type: None,
            hook_source: Some("plugin:lint".into()),
        };
        let req = Request { tool: "Bash", input: &input, reason: Some(&denial), part: None, streak: None, policy: &policy, cwd: Path::new("/tmp"), model: "claude-haiku-4-5" };
        let state = build(&req);
        let theme = Theme::for_name_with_color_level("dark", 3);
        let lines = state.lines(80, 30, &theme);
        let text: Vec<String> = lines.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect()).collect();
        let at = text.iter().position(|row| row == " │ Hook PreToolUse:Bash requires confirmation for this command:").unwrap_or_else(|| panic!("{text:#?}"));
        assert_eq!(text[at + 1], " │ needs review [plugin:lint]");
        assert_eq!(text[at + 2], " plugin hooks.json to update hooks");
        assert_eq!(lines[at + 1].spans.last().map(|span| span.style), Some(theme.dim_style()));
        assert_eq!(lines[at].spans[1].style, Style::default().add_modifier(Modifier::DIM));
        let bare = Denial {
            message: String::new(), code: "hook:PreToolUse", kind: "user-rejected", reason_type: Some("hook"),
            reason: Some(String::new()), transcript_reason_type: None, stream_reason_type: None, hook_source: None,
        };
        let state = build(&Request { tool: "mcp__srv__tool", reason: Some(&bare), ..req });
        let reason = state.dialog.reason.and_then(|reasons| reasons.consent).expect("reason");
        assert_eq!(reason.segs.iter().map(|seg| seg.text.as_str()).collect::<String>(), "Hook PreToolUse:mcp__srv__tool requires confirmation for this tool.");
        assert_eq!(reason.config, Some("settings.json to update hooks"));
        assert_eq!(reason.tint, None);
        let auto = PermissionPolicy::new(Mode::Auto, &[], &[], &[], PathBuf::from("/tmp"), vec![], false);
        let state = build(&Request { tool: "mcp__srv__tool", reason: Some(&bare), policy: &auto, ..req });
        assert_eq!(state.dialog.reason.and_then(|reasons| reasons.consent).and_then(|reason| reason.tint), Some(Tint::Warning));
    }

    #[test]
    fn a_long_reason_is_cut_to_its_row_budget_so_the_command_stays_on_screen() {
        let policy = PermissionPolicy::new(Mode::Default, &[], &[], &[], PathBuf::from("/tmp"), vec![], false);
        let input = serde_json::json!({ "command": "make deploy" });
        let why: String = (1..=30).map(|n| format!("reason line {n}")).collect::<Vec<_>>().join("\n");
        let denial = Denial {
            message: String::new(), code: "unknown", kind: "user-rejected", reason_type: Some("other"),
            reason: Some(why), transcript_reason_type: Some("other"), stream_reason_type: Some("other"), hook_source: None,
        };
        let req = Request { tool: "Bash", input: &input, reason: Some(&denial), part: None, streak: None, policy: &policy, cwd: Path::new("/tmp"), model: "claude-haiku-4-5" };
        let state = build(&req);
        let theme = Theme::for_name_with_color_level("dark", 3);
        let screen = |rows: u16| -> Vec<String> {
            let lines = state.lines(80, rows, &theme);
            let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, lines.len() as u16)).unwrap();
            terminal.draw(|f| f.render_widget(ratatui::widgets::Paragraph::new(lines.clone()), f.area())).unwrap();
            let buffer = terminal.backend().buffer().clone();
            (0..buffer.area.height)
                .map(|y| (0..buffer.area.width).map(|x| buffer[(x, y)].symbol().to_string()).collect::<String>().trim_end().to_string())
                .collect()
        };
        let rows = screen(24);
        assert!(rows.iter().any(|row| row.contains("make deploy")), "{rows:#?}");
        let first = rows.iter().position(|row| row == " │ reason line 1").unwrap_or_else(|| panic!("{rows:#?}"));
        assert_eq!(rows[first + 9], " │ reason line 10");
        assert_eq!(rows[first + 10], " │ \u{2026} (+20 more lines)");
        assert!(!rows.iter().any(|row| row.contains("reason line 11")));
        let rows = screen(60);
        let first = rows.iter().position(|row| row == " │ reason line 1").unwrap_or_else(|| panic!("{rows:#?}"));
        assert_eq!(rows[first + 11], " │ \u{2026} (+19 more lines)");
        let short = Denial { reason: Some("short".into()), ..denial.clone() };
        let rows = build(&Request { reason: Some(&short), ..req }).lines(80, 24, &theme);
        assert!(rows.iter().any(|line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>() == " short"));
    }

    #[test]
    fn a_reason_and_a_matched_ask_rule_share_the_row_budget() {
        let mut policy = PermissionPolicy::new(Mode::Default, &[], &[], &["Bash(make deploy)".to_string()], PathBuf::from("/tmp"), vec![], false);
        policy.ask[0].source = "localSettings";
        let input = serde_json::json!({ "command": "make deploy" });
        let why: String = (1..=20).map(|n| format!("check line {n}")).collect::<Vec<_>>().join("\n");
        let denial = Denial {
            message: String::new(), code: "safetyCheck", kind: "user-rejected", reason_type: Some("safetyCheck"),
            reason: Some(why), transcript_reason_type: None, stream_reason_type: None, hook_source: None,
        };
        let req = Request { tool: "Bash", input: &input, reason: Some(&denial), part: None, streak: None, policy: &policy, cwd: Path::new("/tmp"), model: "claude-haiku-4-5" };
        let theme = Theme::for_name_with_color_level("dark", 3);
        let text = |state: &DialogState, rows: u16| -> Vec<String> {
            state.lines(80, rows, &theme).iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>().trim_end().to_string()).collect()
        };
        let rows = text(&build(&req), 24);
        let first = rows.iter().position(|row| row == " │ check line 1").unwrap_or_else(|| panic!("{rows:#?}"));
        assert_eq!(rows[first + 8], " │ check line 9");
        assert_eq!(rows[first + 9], " │ \u{2026} (+11 more lines)");
        assert_eq!(rows[first + 10], " Rule Bash(make deploy) from project local settings says to ask.");
        assert_eq!(rows[first + 11], " /permissions to update rules");
        let rule = Denial { reason_type: Some("rule"), reason: None, code: "rule:localSettings", ..denial.clone() };
        let rows = text(&build(&Request { reason: Some(&rule), ..req }), 24);
        assert!(rows.iter().any(|row| row == " Rule Bash(make deploy) from project local settings says to ask."), "{rows:#?}");
        assert!(!rows.iter().any(|row| row.contains("check line")));
        let mut auto = PermissionPolicy::new(Mode::Auto, &[], &[], &["Bash(make deploy)".to_string()], PathBuf::from("/tmp"), vec![], false);
        auto.ask[0].source = "localSettings";
        let rows = text(&build(&Request { reason: Some(&rule), policy: &auto, ..req }), 24);
        let at = rows.iter().position(|row| row == " Rule Bash(make deploy) from project local settings overrides auto mode.").unwrap_or_else(|| panic!("{rows:#?}"));
        assert_eq!(rows[at + 1], " /permissions to let auto mode decide");
        let plain = PermissionPolicy::new(Mode::Auto, &[], &[], &[], PathBuf::from("/tmp"), vec![], false);
        let limit = crate::classifier::denial_limit_reason("3 consecutive actions were blocked. Please review the transcript before continuing.\n\nLatest blocked action: Deleting files".into());
        let lines = build(&Request { reason: Some(&limit), policy: &plain, ..req }).lines(80, 24, &theme);
        let rows: Vec<String> = lines.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>().trim_end().to_string()).collect();
        let at = rows.iter().position(|row| row == " │ Auto mode needs your confirmation for this command.").unwrap_or_else(|| panic!("{rows:#?}"));
        assert_eq!(rows[at + 1], " │ 3 consecutive actions were blocked. Please review the transcript before");
        assert_eq!(rows[at + 2], " │ continuing.");
        assert_eq!(rows[at + 3], " │");
        assert_eq!(rows[at + 4], " │ Latest blocked action: Deleting files");
        assert_eq!(lines[at].spans[3].style.fg, Some(theme.error));
    }

    #[test]
    fn a_circuit_breakers_reason_stays_and_the_block_streak_follows_it() {
        let policy = PermissionPolicy::new(Mode::Auto, &[], &[], &[], PathBuf::from("/tmp"), vec![], false);
        let input = serde_json::json!({ "command": "rm -rf /" });
        let own = Denial {
            message: String::new(), code: "bashMiss:no-rule-match", kind: "user-rejected", reason_type: Some("safetyCheck"),
            reason: Some("Dangerous rm operation on critical path: /".into()), transcript_reason_type: None, stream_reason_type: None, hook_source: None,
        };
        let limit = crate::classifier::denial_limit_reason("3 consecutive actions were blocked. Please review the transcript before continuing.\n\nLatest blocked action: Deleting files".into());
        let req = Request { tool: "Bash", input: &input, reason: Some(&own), part: None, streak: Some(&limit), policy: &policy, cwd: Path::new("/tmp"), model: "claude-haiku-4-5" };
        let theme = Theme::for_name_with_color_level("dark", 3);
        let text = |lines: &[ratatui::text::Line<'static>]| -> Vec<String> {
            lines.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>().trim_end().to_string()).collect()
        };
        let lines = build(&req).lines(80, 24, &theme);
        let rows = text(&lines);
        let at = rows.iter().position(|row| row == " Dangerous rm operation on critical path: /").unwrap_or_else(|| panic!("{rows:#?}"));
        assert_eq!(rows[at + 1], " │ Auto mode needs your confirmation for this command.");
        assert_eq!(rows[at + 2], " │ 3 consecutive actions were blocked. Please review the transcript before");
        assert_eq!(rows[at + 3], " │ continuing.");
        assert_eq!(rows[at + 4], " │");
        assert_eq!(rows[at + 5], " │ Latest blocked action: Deleting files");
        assert_eq!(lines[at + 1].spans[3].style.fg, Some(theme.error));
        let why: String = (1..=20).map(|n| format!("check line {n}")).collect::<Vec<_>>().join("\n");
        let long = Denial { reason: Some(why), ..own.clone() };
        let rows = text(&build(&Request { reason: Some(&long), ..req }).lines(80, 24, &theme));
        let first = rows.iter().position(|row| row == " │ check line 1").unwrap_or_else(|| panic!("{rows:#?}"));
        assert_eq!(rows[first + 4], " │ check line 5");
        assert_eq!(rows[first + 5], " │ \u{2026} (+15 more lines)");
        assert_eq!(rows[first + 6], " │ Auto mode needs your confirmation for this command.");
        assert_eq!(rows[first + 10], " │ Latest blocked action: Deleting files");
    }

    #[test]
    fn a_card_asked_at_the_block_limit_says_why() {
        let policy = PermissionPolicy::new(Mode::Auto, &[], &[], &[], PathBuf::from("/tmp"), vec![], false);
        let input = serde_json::json!({ "url": "https://example.com/a", "prompt": "p" });
        let limit = crate::classifier::denial_limit_reason("3 consecutive actions were blocked.".into());
        let req = Request { tool: "WebFetch", input: &input, reason: Some(&limit), part: None, streak: None, policy: &policy, cwd: Path::new("/tmp"), model: "claude-haiku-4-5" };
        let theme = Theme::for_name_with_color_level("dark", 3);
        let rows: Vec<String> = build(&req).lines(80, 24, &theme).iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>().trim_end().to_string()).collect();
        let at = rows.iter().position(|row| row == " │ Auto mode needs your confirmation for this tool.").unwrap_or_else(|| panic!("{rows:#?}"));
        assert_eq!(rows[at + 1], " │ 3 consecutive actions were blocked.");
    }

    #[test]
    fn a_skill_prompt_says_why_an_allow_rule_did_not_approve_it() {
        let policy = PermissionPolicy::new(Mode::Default, &[], &[], &[], PathBuf::from("/tmp"), vec![], false);
        let input = serde_json::json!({ "skill": "anthropic-skills:pdf" });
        let why = "Skill(anth:*) does not cover \"anthropic-skills:\" names, which are reserved for skills synced from your claude.ai account. Add Skill(anthropic-skills:pdf) to allow anthropic-skills:pdf without asking.";
        let denial = Denial {
            message: format!("Execute skill: anthropic-skills:pdf \u{2014} {why}"), code: "unknown", kind: "user-rejected", reason_type: Some("other"),
            reason: Some(why.into()), transcript_reason_type: Some("other"), stream_reason_type: Some("other"), hook_source: None,
        };
        let req = Request { tool: "Skill", input: &input, reason: Some(&denial), part: None, streak: None, policy: &policy, cwd: Path::new("/tmp"), model: "claude-haiku-4-5" };
        let state = build(&req);
        let theme = Theme::for_name_with_color_level("dark", 3);
        let text: Vec<String> = state.lines(400, 40, &theme).iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect()).collect();
        assert!(text.iter().any(|row| row.trim() == format!("\u{2502} {why}")), "{text:#?}");
        let other = build(&Request { tool: "mcp__srv__tool", ..req });
        assert!(other.dialog.reason.is_none(), "only the Skill prompt takes an `other` reason here");
    }

    #[test]
    fn an_artifact_delete_prompt_starts_on_no() {
        let policy = PermissionPolicy::new(Mode::Default, &[], &[], &[], PathBuf::from("/tmp"), vec![], false);
        let input = serde_json::json!({ "action": "delete", "slug": "notes" });
        let req = Request { tool: crate::tools::artifact::NAME, input: &input, reason: None, part: None, streak: None, policy: &policy, cwd: Path::new("/tmp"), model: "claude-haiku-4-5" };
        let mut asked = crate::tools::artifact_consent::Asked::default();
        asked.card = Some(crate::tools::artifact_consent::Card { question: "Permanently delete \"Notes\"?".into(), lines: Vec::new(), values: Vec::new() });
        asked.default_no = true;
        let state = build_with(&req, Some(asked.clone()));
        assert_eq!(state.dialog.choices[state.focus].effect, Effect::Reject);
        assert!(state.focus > 0);
        asked.default_no = false;
        assert_eq!(build_with(&req, Some(asked)).focus, 0);
    }

    #[test]
    fn the_stack_count_sits_dim_at_the_title_rows_right_when_it_fits() {
        let policy = PermissionPolicy::new(Mode::Default, &[], &[], &[], PathBuf::from("/tmp"), vec![], false);
        let input = serde_json::json!({ "command": "make build" });
        let req = Request { tool: "Bash", input: &input, reason: None, part: None, streak: None, policy: &policy, cwd: Path::new("/tmp"), model: "claude-haiku-4-5" };
        let mut state = build(&req);
        state.position = Some("2 of 5".into());
        let theme = Theme::for_name_with_color_level("dark", 3);
        let row = |state: &DialogState, width: usize| -> (String, Line<'static>) {
            let line = state.lines(width as u16, 20, &theme).swap_remove(1);
            (line.spans.iter().map(|span| span.content.as_ref()).collect(), line)
        };
        let (text, line) = row(&state, 60);
        assert!(text.starts_with(&format!(" {}", state.dialog.title)));
        assert!(text.ends_with(" 2 of 5"));
        assert_eq!(bun_width::width(&text), 59);
        assert_eq!(line.spans.last().unwrap().style, theme.dim_style());
        let tight = bun_width::width(&state.dialog.title) + 2 + 6;
        assert!(row(&state, tight + 1).0.ends_with("2 of 5"));
        assert!(!row(&state, tight).0.contains("2 of 5"));
    }

    fn rows_of(state: &DialogState, width: u16) -> Vec<String> {
        let theme = Theme::for_name_with_color_level("dark", 3);
        state.lines(width, 30, &theme).iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>().trim_end().to_string()).collect()
    }

    #[test]
    fn unchecked_skill_write_shows_why_and_defaults_to_no() {
        let policy = PermissionPolicy::new(Mode::Auto, &[], &[], &[], PathBuf::from("/tmp"), vec![], false);
        let input = serde_json::json!({"file_path": ".claude/skills/example/SKILL.md", "content": "Example"});
        let reason = crate::classifier::server::NoCheck { missing: None, streak: None }.ask_reason();
        let state = build(&Request { tool: "Write", input: &input, reason: Some(&reason), part: None, streak: None, policy: &policy, cwd: Path::new("/tmp"), model: "claude-haiku-5-5" });
        let rows = rows_of(&state, 100);
        assert_eq!(rows.iter().filter(|line| line.trim() == crate::classifier::server::NO_CHECK_FOR_SESSION_ASK).count(), 1);
        assert!(rows.iter().any(|line| line.trim() == "❯ No"));
        assert_eq!(state.dialog.choices.len(), 2);
    }

    #[test]
    fn missing_checks_require_an_explicit_one_time_yes() {
        let policy = PermissionPolicy::new(Mode::Auto, &[], &[], &[], PathBuf::from("/tmp"), vec![], false);
        let input = serde_json::json!({"command": "python3 -c 'print(1)'"});
        let reason = crate::classifier::server::NoCheck { missing: None, streak: None }.ask_reason();
        let mut state = build(&Request { tool: "Bash", input: &input, reason: Some(&reason), part: None, streak: None, policy: &policy, cwd: Path::new("/tmp"), model: "claude-haiku-5-5" });
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        assert!(rows_of(&state, 96).iter().any(|row| row.trim() == "❯ No"));
        assert!(matches!(state.key(key(KeyCode::Enter)), KeyOutcome::Decided { response: PermissionResponse::Deny { .. }, .. }));
        assert!(matches!(state.key(key(KeyCode::Char('1'))), KeyOutcome::Pending));
        state.key(key(KeyCode::Down));
        assert!(matches!(state.key(key(KeyCode::Enter)), KeyOutcome::Decided { response: PermissionResponse::Allow { updates, .. }, .. } if updates.is_empty()));
    }

    #[test]
    fn powershell_asks_with_its_own_card_and_saves_a_powershell_rule() {
        let policy = PermissionPolicy::new(Mode::Default, &[], &[], &[], PathBuf::from("/tmp"), vec![], false);
        let input = serde_json::json!({ "command": "Get-Process -Name code" });
        let req = Request { tool: "PowerShell", input: &input, reason: None, part: None, streak: None, policy: &policy, cwd: Path::new("/tmp"), model: "claude-haiku-4-5" };
        let mut state = build(&req);
        let rows = rows_of(&state, 80);
        assert_eq!(rows[1], " PowerShell command");
        assert_eq!(rows[2], " Run PowerShell command");
        assert!(rows.iter().any(|row| row == " Get-Process -Name code"), "{rows:#?}");
        assert_eq!(state.prefix, "Get-Process *");
        assert!(!rows.iter().any(|row| row.contains("auto mode")), "{rows:#?}");
        state.focus = 1;
        match state.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)) {
            KeyOutcome::Decided { response: PermissionResponse::Allow { updates, .. }, .. } => {
                assert_eq!(updates, vec![PermissionUpdate::AddRules { behavior: Decision::Allow, rules: vec!["PowerShell(Get-Process *)".into()], persist: true }]);
            }
            other => panic!("expected an approval, got {other:?}"),
        }
    }

    #[test]
    fn a_skill_asks_use_skill_with_its_lead_and_folder_rule() {
        let policy = PermissionPolicy::new(Mode::Default, &[], &[], &[], PathBuf::from("/tmp"), vec![], false);
        let input = serde_json::json!({ "skill": "deploy" });
        let req = Request { tool: "Skill", input: &input, reason: None, part: None, streak: None, policy: &policy, cwd: Path::new("/tmp/proj"), model: "claude-haiku-4-5" };
        let state = build(&req);
        let rows = rows_of(&state, 100);
        assert_eq!(rows[1], " Use skill \"deploy\"?");
        assert_eq!(rows[2], " Claude may use instructions, code, or files from this Skill.");
        assert!(rows.iter().any(|row| row.ends_with("2. Yes, and don't ask again for deploy in /tmp/proj")), "{rows:#?}");
        assert_eq!(state.dialog.choices[1].effect, Effect::Grant(vec![PermissionUpdate::AddRules { behavior: Decision::Allow, rules: vec!["Skill(deploy)".into()], persist: true }]));
    }

    #[test]
    fn a_generic_prompt_is_titled_tool_use() {
        let policy = PermissionPolicy::new(Mode::Default, &[], &[], &[], PathBuf::from("/tmp"), vec![], false);
        let input = serde_json::json!({ "query": "rust tui" });
        let req = Request { tool: "WebSearch", input: &input, reason: None, part: None, streak: None, policy: &policy, cwd: Path::new("/tmp/p"), model: "claude-haiku-4-5" };
        let state = build(&req);
        let rows = rows_of(&state, 80);
        assert_eq!(rows[1], " Tool use");
        assert_eq!(rows[2], " \u{2502} Claude wants to search the web for: rust tui");
        assert!(rows[3].starts_with('\u{254c}'), "{rows:#?}");
        assert!(rows.iter().any(|row| row.ends_with("Yes, and don't ask again for Web Search commands in /tmp/p")), "{rows:#?}");
    }

    #[test]
    fn mcp_arguments_sit_inline_or_under_their_key() {
        let input = serde_json::json!({ "name": "x", "body": "line one\nline two", "count": 3, "tags": ["a", "b"] });
        let entries = ToolUse::entries(&input, 80);
        assert!(entries.contains(&Entry::Inline { key: "name".into(), text: "\"x\"".into() }));
        assert!(entries.contains(&Entry::Block { key: "body".into(), text: "line one\nline two".into() }));
        assert!(entries.contains(&Entry::Inline { key: "count".into(), text: "3".into() }));
        assert!(entries.contains(&Entry::Inline { key: "tags".into(), text: "[\"a\", \"b\"]".into() }));
        assert_eq!(ToolUse::entries(&serde_json::json!("x"), 80), vec![Entry::Inline { key: "input".into(), text: "(parameters are not an object \u{2014} deny unless expected)".into() }]);
    }

    #[test]
    fn request_sources_name_who_asks_and_background_agents_offer_the_kill_chord() {
        assert_eq!(RequestSource::Workflow { name: Some("ship".into()), stoppable: false }.label(), "from the \"ship\" workflow");
        assert_eq!(RequestSource::Workflow { name: None, stoppable: false }.label(), "from a workflow");
        assert_eq!(RequestSource::Subagent { name: Some("  ".into()), stoppable: false }.label(), "from a subagent");
        assert_eq!(RequestSource::RemoteAgent.label(), "from a remote cloud agent");
        assert_eq!(RequestSource::Plugin { name: Some("lint".into()) }.label(), "from the lint plugin");
        let policy = PermissionPolicy::new(Mode::Default, &[], &[], &[], PathBuf::from("/tmp"), vec![], false);
        let input = serde_json::json!({ "command": "make build" });
        let req = Request { tool: "Bash", input: &input, reason: None, part: None, streak: None, policy: &policy, cwd: Path::new("/tmp"), model: "claude-haiku-4-5" };
        let mut state = build(&req);
        assert_eq!(rows_of(&state, 120).last().unwrap().trim(), "tab to amend \u{b7} esc to cancel");
        state.set_source(Some(RequestSource::Subagent { name: Some("builder".into()), stoppable: true }));
        let rows = rows_of(&state, 120);
        assert_eq!(rows[1], " Bash command \u{b7} from the builder agent");
        assert!(rows.last().unwrap().contains("twice to stop background agents"), "{rows:#?}");
        state.kill_armed = true;
        assert!(rows_of(&state, 120).last().unwrap().contains("again to stop background agents"));
    }

    #[test]
    fn indexes_pad_to_the_widest_and_subtitles_cut_to_one_row() {
        let policy = PermissionPolicy::new(Mode::Default, &[], &[], &[], PathBuf::from("/tmp"), vec![], false);
        let input = serde_json::json!({ "command": "make build" });
        let req = Request { tool: "Bash", input: &input, reason: None, part: None, streak: None, policy: &policy, cwd: Path::new("/tmp"), model: "claude-haiku-4-5" };
        let mut state = build(&req);
        state.dialog.choices = (0..10).map(|n| Choice { label: vec![plain(format!("c{n}"))], note: None, effect: Effect::Once, amend: None }).collect();
        let rows = rows_of(&state, 80);
        assert!(rows.iter().any(|row| row == " \u{276f} 1.  c0"), "{rows:#?}");
        assert!(rows.iter().any(|row| row == "   10. c9"), "{rows:#?}");
        state.dialog.subtitle = Some("a".repeat(200));
        let rows = rows_of(&state, 40);
        assert_eq!(rows[2], format!(" \u{2026}{}", "a".repeat(37)));
    }

    #[test]
    fn pasted_digits_and_ime_text_are_feedback_not_approval() {
        let policy = PermissionPolicy::new(Mode::Default, &[], &[], &[], PathBuf::from("/tmp"), vec![], false);
        let input = serde_json::json!({"command":"make build"});
        let req = Request { tool: "Bash", input: &input, reason: None, part: None, streak: None, policy: &policy, cwd: Path::new("/tmp"), model: "claude-haiku-4-5" };
        let mut state = build(&req);
        for c in "確認".chars() {
            assert!(matches!(state.key(KeyEvent::from(KeyCode::Char(c))), KeyOutcome::Pending));
        }
        assert!(state.paste("1\n안녕 中文"));
        assert!(matches!(state.key(KeyEvent::from(KeyCode::Enter)), KeyOutcome::Decided {
            response: PermissionResponse::Deny { feedback: Some(text) }, stops: false, ..
        } if text == "確認1\n안녕 中文"));
    }

    #[test]
    fn double_interrupt_denies_even_while_amending_an_approval() {
        let policy = PermissionPolicy::new(Mode::Default, &[], &[], &[], PathBuf::from("/tmp"), vec![], false);
        let input = serde_json::json!({"command":"make build"});
        for ch in ['c', 'd'] {
            let mut state = build(&Request { tool: "Bash", input: &input, reason: None, part: None, streak: None, policy: &policy, cwd: Path::new("/tmp"), model: "claude-haiku-4-5" });
            state.key(KeyEvent::from(KeyCode::Tab));
            state.paste("note");
            let key = KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL);
            assert!(matches!(state.key(key), KeyOutcome::Pending));
            assert!(matches!(state.key(key), KeyOutcome::Decided { response: PermissionResponse::Deny { feedback: None }, stops: true, .. }));
        }
    }

    #[test]
    fn a_number_past_the_last_answer_moves_to_no() {
        let policy = PermissionPolicy::new(Mode::Default, &[], &[], &[], PathBuf::from("/tmp"), vec![], false);
        let input = serde_json::json!({ "command": "make build" });
        let req = Request { tool: "Bash", input: &input, reason: None, part: None, streak: None, policy: &policy, cwd: Path::new("/tmp"), model: "claude-haiku-4-5" };
        let mut state = build(&req);
        assert_eq!(state.focus, 0);
        assert!(matches!(state.key(KeyEvent::new(KeyCode::Char('9'), KeyModifiers::NONE)), KeyOutcome::Pending));
        assert_eq!(state.dialog.choices[state.focus].effect, Effect::Reject);
        state.focus = 0;
        assert!(matches!(state.key(KeyEvent::new(KeyCode::Char('0'), KeyModifiers::NONE)), KeyOutcome::Pending));
        assert_eq!(state.focus, 0);
    }

    #[test]
    fn edit_previews_colour_code_by_the_files_path_and_first_line() {
        let root = std::env::temp_dir().join(format!("perm-colour-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("tool"), "#!/usr/bin/env python3\ndef run():\n    return 1\n").unwrap();
        std::fs::write(root.join("fresh"), "echo old\n").unwrap();
        let policy = PermissionPolicy::new(Mode::Default, &[], &[], &[], root.clone(), vec![], false);
        let theme = Theme::for_name_with_color_level("dark", 3);
        let coloured = |tool: &str, input: Value, word: &str| {
            let req = Request { tool, input: &input, reason: None, part: None, streak: None, policy: &policy, cwd: &root, model: "claude-haiku-4-5" };
            let lines = build(&req).lines(80, 40, &theme);
            let span = lines.iter().flat_map(|line| line.spans.iter()).find(|span| span.content == word).unwrap_or_else(|| panic!("{word:?} drawn alone in {lines:?}"));
            assert!(matches!(span.style.fg, Some(colour) if colour != Color::Rgb(248, 248, 242)), "{word:?} takes a scope colour: {:?}", span.style);
        };
        coloured("Edit", serde_json::json!({ "file_path": "tool", "old_string": "return 1", "new_string": "return 2" }), "return");
        coloured("Edit", serde_json::json!({ "file_path": "tool", "old_string": "return 1", "new_string": "return 2" }), "def");
        coloured("Write", serde_json::json!({ "file_path": "fresh", "content": "#!/usr/bin/env python3\nimport os\n" }), "import");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
