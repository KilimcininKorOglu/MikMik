use std::cell::Cell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use futures_util::FutureExt;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::{json, Map, Value};
use tokio::task::JoinHandle;
use bun_width::CharWidth;

use super::vim::VimMode;
use super::App;
use crate::agent::AgentEvent;
use crate::api::Usage;
use crate::permissions::Mode;

const DEBOUNCE: Duration = Duration::from_millis(300);
const DEADLINE_GRACE_MS: u128 = 1000;
const MAX_TIMER: Duration = Duration::from_millis(2_147_483_647);
const TIMEOUT: Duration = Duration::from_secs(600);
const LONG_CONTEXT: u64 = 200_000;

#[derive(Clone, PartialEq)]
struct Config {
    command: String,
    padding: usize,
    refresh: Option<Duration>,
    hide_vim_indicator: bool,
}

impl Config {
    fn valid(value: &Value) -> bool {
        let Some(fields) = value.as_object() else { return false };
        fields.get("type").and_then(Value::as_str) == Some("command")
            && fields.get("command").is_some_and(Value::is_string)
            && fields.get("padding").is_none_or(Value::is_number)
            && fields.get("hideVimModeIndicator").is_none_or(Value::is_boolean)
    }

    fn from_fields(fields: &Map<String, Value>) -> Self {
        let padding = fields
            .get("padding")
            .and_then(Value::as_f64)
            .map_or(0.0, |padding| padding.clamp(0.0, f64::from(u16::MAX)).round());
        let refresh = fields
            .get("refreshInterval")
            .and_then(Value::as_f64)
            .filter(|seconds| *seconds >= 1.0)
            .map(|seconds| Duration::from_secs_f64(seconds.min(MAX_TIMER.as_secs_f64())));
        Self {
            command: fields.get("command").and_then(Value::as_str).unwrap_or_default().to_string(),
            padding: padding as usize,
            refresh,
            hide_vim_indicator: fields.get("hideVimModeIndicator").and_then(Value::as_bool).unwrap_or(false),
        }
    }
}

#[derive(Clone, Default)]
struct Settings {
    config: Option<Config>,
    hooks_off: bool,
    managed_off: bool,
}

impl Settings {
    fn read() -> Self {
        let set_by = |key: &str, source: &str| {
            crate::config::setting_by_source(key).iter().any(|(name, value)| name == source && *value == Value::Bool(true))
        };
        let hooks = crate::config::setting_by_source("disableAllHooks");
        let hooks_off = hooks.last().is_some_and(|(_, value)| *value == Value::Bool(true));
        let managed_off = hooks.iter().any(|(name, value)| name == "policySettings" && *value == Value::Bool(true));
        let managed_only = crate::config::safe_mode()
            || set_by("allowManagedHooksOnly", "policySettings")
            || hooks_off && !managed_off;
        let mut merged: Option<Map<String, Value>> = None;
        for (source, value) in crate::config::setting_by_source("statusLine") {
            if managed_only && source != "policySettings" || !Config::valid(&value) {
                continue;
            }
            if let Value::Object(fields) = value {
                merged.get_or_insert_with(Map::new).extend(fields);
            }
        }
        Self { config: merged.as_ref().map(Config::from_fields), hooks_off, managed_off }
    }
}

#[derive(Clone, PartialEq)]
struct Inputs {
    tokens: u64,
    mode: Mode,
    vim: Option<&'static str>,
    model: String,
    effort: String,
    thinking: bool,
    last_assistant: Option<String>,
    refresh: Option<Duration>,
    command: Option<String>,
    pr: Option<super::pr_status::Pr>,
}

impl Inputs {
    fn rerun_differs(&self, other: &Self) -> bool {
        self.tokens != other.tokens
            || self.mode != other.mode
            || self.vim != other.vim
            || self.model != other.model
            || self.effort != other.effort
            || self.thinking != other.thinking
            || self.pr != other.pr
    }
}

struct Mount {
    inputs: Inputs,
    debounce_at: Option<Instant>,
    refresh_at: Option<Instant>,
    deadline: Option<(u128, Instant)>,
    seen_assistant: Option<String>,
    exceeds_200k: bool,
    log_next: bool,
    checked: bool,
    run: Option<JoinHandle<Option<String>>>,
}

impl Drop for Mount {
    fn drop(&mut self) {
        if let Some(run) = self.run.take() {
            run.abort();
        }
    }
}

#[derive(Default)]
struct Conversation {
    last_assistant: Option<String>,
    usage: Option<Usage>,
    tokens: u64,
}

fn prompt_cache_payload(cache: &crate::prompt_cache::Summary) -> Value {
    let (last_miss_cause, miss_causes) = crate::prompt_cache::cause_json(cache);
    json!({
        "warm": cache.warm,
        "caching_observed": cache.caching_observed,
        "ttl": cache.ttl,
        "expires_at": cache.expires_at.map(|at| at.div_ceil(1000) as u64),
        "requests": cache.requests,
        "misses": cache.misses,
        "expected_rebuilds": cache.expected_rebuilds,
        "hit_ratio": cache.hit_ratio.map(js_number),
        "cache_write_tokens": cache.cache_write_tokens,
        "miss_recache_tokens": cache.miss_recache_tokens,
        "last_miss_at": cache.last_miss_at.map(|at| (at / 1000) as u64),
        "last_miss_cause": last_miss_cause,
        "miss_causes": miss_causes,
        "recache_tokens_if_cold": cache.recache_tokens_if_cold,
    })
}

struct Row {
    runs: Vec<(String, Pen)>,
    width: usize,
}

pub(super) struct StatusLine {
    settings: Settings,
    text: Option<String>,
    rows: Vec<Row>,
    shown: Cell<bool>,
    mount: Option<Mount>,
    conversation: Conversation,
    session: Option<String>,
}

impl StatusLine {
    pub(super) fn new() -> Self {
        Self {
            settings: Settings::read(),
            text: None,
            rows: Vec::new(),
            shown: Cell::new(false),
            mount: None,
            conversation: Conversation::default(),
            session: None,
        }
    }

    pub(super) fn last_usage(&self) -> Option<&Usage> {
        self.conversation.usage.as_ref()
    }

    pub(super) fn observe(&mut self, event: &AgentEvent) {
        match event {
            AgentEvent::AssistantMessage { stamp: None, usage, uuids, .. } => {
                self.conversation.last_assistant = uuids.last().cloned();
                self.conversation.tokens = usage.input_tokens
                    + usage.cache_creation_input_tokens
                    + usage.cache_read_input_tokens
                    + usage.output_tokens;
                self.conversation.usage = Some(usage.clone());
            }
            AgentEvent::Compacted { .. } => self.conversation.tokens = 0,
            _ => {}
        }
    }

    pub(super) fn conversation_tokens(&self) -> u64 {
        self.conversation.tokens
    }

    fn set_text(&mut self, text: Option<String>) {
        if self.text == text {
            return;
        }
        super::frame_clock::changed();
        self.rows = text.as_deref().map(parse_rows).unwrap_or_default();
        self.text = text;
    }
}

impl App {
    pub(super) fn status_line_configured(&self) -> bool {
        self.status_line.settings.config.is_some()
    }

    pub(super) fn status_line_hides_vim(&self) -> bool {
        self.status_line.settings.config.as_ref().is_some_and(|config| config.hide_vim_indicator)
    }

    fn status_line_hidden(&self) -> bool {
        self.expand || self.help_menu || self.exit_pending()
    }

    pub(super) fn status_line_height(&self) -> u16 {
        if self.status_line_hidden() || self.status_line.settings.config.is_none() {
            return 0;
        }
        match self.status_line.text {
            Some(_) => self.status_line.rows.len() as u16,
            None => u16::from(self.fullscreen),
        }
    }

    pub(super) fn status_line_width(&self) -> usize {
        if self.status_line_height() == 0 {
            return 0;
        }
        let padding = self.status_line.settings.config.as_ref().map_or(0, |config| config.padding);
        let widest = self.status_line.rows.iter().map(|row| row.width).max().unwrap_or(1);
        2 + 2 * padding + widest
    }

    pub(super) fn status_line_rows(&self, width: usize) -> Vec<(Line<'static>, usize)> {
        if self.status_line_hidden() {
            return Vec::new();
        }
        let Some(config) = &self.status_line.settings.config else { return Vec::new() };
        self.status_line.shown.set(true);
        let lead = 2 + config.padding;
        if self.status_line.text.is_none() {
            return if self.fullscreen { vec![(Line::from(" ".repeat(lead + 1)), lead + 1)] } else { Vec::new() };
        }
        let room = width.saturating_sub(4 + 2 * config.padding);
        self.status_line.rows.iter().map(|row| {
            let mut spans = vec![Span::raw(" ".repeat(lead))];
            let shown = truncate_runs(&row.runs, row.width, room, &mut spans);
            (Line::from(spans), lead + shown)
        }).collect()
    }

    pub(super) fn service_status_line(&mut self) {
        let settings = Settings::read();
        if settings.config != self.status_line.settings.config {
            super::frame_clock::changed();
        }
        self.status_line.settings = settings;
        let session = self.rt.current_conversation_id().ok();
        if session != self.status_line.session {
            self.status_line.session = session;
            self.status_line.conversation = Conversation::default();
        }
        // A pass that drew no frame leaves the last one on screen, and the
        // status line with it.
        let shown = if self.frame_skipped { self.status_line.mount.is_some() } else { self.status_line.shown.replace(false) };
        if !shown {
            self.status_line.mount = None;
            return;
        }
        self.reap_status_line();
        let inputs = self.status_line_inputs();
        match self.status_line.mount.as_mut() {
            None => {
                let now = Instant::now();
                self.status_line.mount = Some(Mount {
                    refresh_at: inputs.refresh.map(|every| now + every),
                    inputs,
                    debounce_at: None,
                    deadline: None,
                    seen_assistant: None,
                    exceeds_200k: false,
                    log_next: true,
                    checked: false,
                    run: None,
                });
                self.check_status_line();
                self.run_status_line();
            }
            Some(mount) => {
                let previous = std::mem::replace(&mut mount.inputs, inputs);
                let current = &mount.inputs;
                let assistant = previous.last_assistant != current.last_assistant
                    && current.last_assistant != mount.seen_assistant;
                if current.rerun_differs(&previous) || assistant {
                    mount.debounce_at = Some(Instant::now() + DEBOUNCE);
                }
                if previous.refresh != current.refresh {
                    mount.refresh_at = current.refresh.map(|every| Instant::now() + every);
                }
                if previous.command != current.command {
                    mount.log_next = true;
                    self.run_status_line();
                }
                self.check_status_line();
            }
        }
        self.fire_status_line_timers();
    }

    fn fire_status_line_timers(&mut self) {
        let now = Instant::now();
        let Some(mount) = self.status_line.mount.as_mut() else { return };
        if let (Some(at), Some(every)) = (mount.refresh_at, mount.inputs.refresh) {
            if at <= now {
                mount.debounce_at = Some(now + DEBOUNCE);
                mount.refresh_at = Some(now + every);
            }
        }
        if mount.deadline.is_some_and(|(_, at)| at <= now) {
            mount.deadline = None;
            mount.debounce_at = Some(now + DEBOUNCE);
        }
        if mount.debounce_at.is_some_and(|at| at <= now) {
            mount.debounce_at = None;
            self.run_status_line();
        }
        let Some(mount) = self.status_line.mount.as_ref() else { return };
        let due = [mount.inputs.refresh.and(mount.refresh_at), mount.deadline.map(|(_, at)| at), mount.debounce_at];
        if let Some(at) = due.into_iter().flatten().min() {
            super::frame_clock::pass_at(at);
        }
    }

    fn check_status_line(&mut self) {
        let Some(mount) = self.status_line.mount.as_mut() else { return };
        if mount.checked || self.status_line.settings.config.is_none() {
            return;
        }
        mount.checked = true;
        if self.status_line.settings.hooks_off {
            crate::skills::debug_log_at("WARN", "Status line is configured but disableAllHooks is true");
        }
        if !self.rt.hooks.workspace_trusted() {
            crate::skills::debug_log_at("WARN", "Status line command skipped: workspace trust not accepted");
        }
    }

    fn status_line_inputs(&self) -> Inputs {
        let config = self.status_line.settings.config.as_ref();
        Inputs {
            tokens: self.status_line.conversation.tokens,
            mode: self.mode,
            vim: self.vim_enabled.then(|| vim_name(self.vim.mode())),
            model: crate::plan_model::for_main(&self.rt, &self.model),
            effort: crate::ultrathink::session_level(&self.rt.effort),
            thinking: self.status_line_thinking(),
            last_assistant: self.status_line.conversation.last_assistant.clone(),
            refresh: config.and_then(|config| config.refresh),
            command: config.map(|config| config.command.clone()),
            pr: self.pr_status.current.clone(),
        }
    }

    fn status_line_thinking(&self) -> bool {
        crate::thinking::enabled(&self.model)
    }

    fn reap_status_line(&mut self) {
        let Some(mount) = self.status_line.mount.as_mut() else { return };
        if !mount.run.as_ref().is_some_and(JoinHandle::is_finished) {
            return;
        }
        let Some(run) = mount.run.take() else { return };
        if let Some(Ok(text)) = run.now_or_never() {
            self.status_line.set_text(text);
        }
    }

    fn run_status_line(&mut self) {
        let last = self.status_line.conversation.last_assistant.clone();
        let tokens = self.status_line.conversation.usage.as_ref().map_or(0, |usage| {
            usage.input_tokens + usage.cache_creation_input_tokens + usage.cache_read_input_tokens + usage.output_tokens
        });
        let Some(mount) = self.status_line.mount.as_mut() else { return };
        if let Some(run) = mount.run.take() {
            run.abort();
        }
        let log = std::mem::replace(&mut mount.log_next, false);
        if last != mount.seen_assistant {
            mount.seen_assistant = last;
            mount.exceeds_200k = tokens > LONG_CONTEXT;
        }
        let exceeds = mount.exceeds_200k;
        let payload = self.status_line_payload(exceeds);
        self.set_status_line_deadline(deadline(&payload));
        if self.status_line.settings.managed_off {
            self.status_line.set_text(None);
            return;
        }
        if !self.rt.hooks.workspace_trusted() {
            crate::skills::debug_log_line("Skipping StatusLine command execution - workspace trust not accepted");
            self.status_line.set_text(None);
            return;
        }
        let Some(config) = self.status_line.settings.config.clone() else {
            self.status_line.set_text(None);
            return;
        };
        let cwd = self.rt.cwd();
        let project = self.cwd.clone();
        let remote = self.remote.is_some();
        let session_id = payload["session_id"].as_str().unwrap_or_default().to_string();
        let effort = payload.pointer("/effort/level").and_then(Value::as_str).map(str::to_string);
        let run = tokio::spawn(async move {
            let mut payload = payload;
            if !remote {
                let worktree = git_worktree(&cwd);
                let repo = repository(&cwd).await;
                if let Some(workspace) = payload.get_mut("workspace").and_then(Value::as_object_mut) {
                    if let Some(name) = worktree {
                        workspace.insert("git_worktree".into(), json!(name));
                    }
                    if let Some(repo) = repo {
                        workspace.insert("repo".into(), repo);
                    }
                }
            }
            let exit = crate::hooks::run_settings_command(
                &config.command,
                &cwd,
                &project,
                &session_id,
                effort.as_deref(),
                &payload.to_string(),
                TIMEOUT,
            )
            .await;
            command_output(&config.command, exit, log)
        });
        if let Some(mount) = self.status_line.mount.as_mut() {
            mount.run = Some(run);
        }
    }

    fn set_status_line_deadline(&mut self, target: Option<u128>) {
        let Some(mount) = self.status_line.mount.as_mut() else { return };
        if mount.deadline.map(|(at, _)| at) == target {
            return;
        }
        mount.deadline = target.map(|target| {
            let wait = (target + DEADLINE_GRACE_MS).saturating_sub(crate::transcript::now_millis());
            (target, Instant::now() + Duration::from_millis(wait.min(MAX_TIMER.as_millis()) as u64))
        });
    }

    fn status_line_payload(&self, exceeds_200k: bool) -> Value {
        let session_id = self.rt.current_conversation_id().unwrap_or_default();
        let cwd = self.rt.cwd();
        let (transcript, prompt_id, api_ms, duration_ms, lines_added, lines_removed) = self
            .rt
            .session
            .lock()
            .ok()
            .and_then(|guard| {
                guard.as_ref().map(|session| {
                    let record = &session.record;
                    (
                        session.path.to_string_lossy().into_owned(),
                        record.prompt_id.clone(),
                        record.api_ms,
                        record.prior_duration_ms + crate::transcript::now_millis().saturating_sub(record.started_ms),
                        record.lines_added,
                        record.lines_removed,
                    )
                })
            })
            .unwrap_or_else(|| {
                (
                    crate::config::project_dir(&self.cwd).join(format!("{session_id}.jsonl")).to_string_lossy().into_owned(),
                    None,
                    0,
                    self.started.elapsed().as_millis(),
                    0,
                    0,
                )
            });
        let agent = crate::main_agent::current();
        let mut payload = Map::new();
        payload.insert("session_id".into(), json!(session_id));
        payload.insert("transcript_path".into(), json!(transcript));
        payload.insert("cwd".into(), json!(cwd.to_string_lossy()));
        if let Some(dir) = crate::scratchpad::field_for(&session_id) {
            payload.insert("scratchpad_dir".into(), json!(dir));
        }
        if let Some(prompt_id) = prompt_id {
            payload.insert("prompt_id".into(), json!(prompt_id));
        }
        if let Some(agent) = &agent {
            payload.insert("agent_type".into(), json!(agent.agent_type));
        }
        if let Some(name) = self.session_titles.custom.as_ref().or(self.session_titles.ai.as_ref()) {
            payload.insert("session_name".into(), json!(name));
        }
        let model = &crate::plan_model::for_main(&self.rt, &self.model);
        payload.insert("model".into(), json!({"id": model, "display_name": crate::prompt::model_display_name(model)}));
        let added: Vec<String> = self.rt.additional_dirs.iter().map(|dir| dir.to_string_lossy().into_owned()).collect();
        payload.insert(
            "workspace".into(),
            json!({"current_dir": cwd.to_string_lossy(), "project_dir": self.cwd.to_string_lossy(), "added_dirs": added}),
        );
        payload.insert("version".into(), json!(crate::config::VERSION));
        let style = self.output_style.as_deref().filter(|style| !style.is_empty()).unwrap_or("default");
        payload.insert("output_style".into(), json!({"name": style}));
        let cost = *self.rt.total_cost.lock().unwrap_or_else(|poison| poison.into_inner());
        payload.insert(
            "cost".into(),
            json!({
                "total_cost_usd": js_number(cost),
                "total_duration_ms": duration_ms as u64,
                "total_api_duration_ms": api_ms as u64,
                "total_lines_added": lines_added,
                "total_lines_removed": lines_removed,
            }),
        );
        payload.insert("context_window".into(), context_window(self.status_line.conversation.usage.as_ref(), model));
        payload.insert("exceeds_200k_tokens".into(), json!(exceeds_200k));
        if let Some(cache) = self.status_line.session.as_deref().and_then(|session| crate::prompt_cache::summary(session, crate::transcript::now_millis())) {
            payload.insert("prompt_cache".into(), prompt_cache_payload(&cache));
        }
        payload.insert("fast_mode".into(), json!(crate::fast_mode::session_on()));
        if crate::model::supports_effort(model) {
            let effort = crate::ultrathink::session_level(&self.rt.effort);
            payload.insert("effort".into(), json!({"level": effort}));
        }
        payload.insert("thinking".into(), json!({"enabled": self.status_line_thinking()}));
        let mut limits = Map::new();
        let gateway = crate::gateway_signin::provider_is_gateway();
        for (window, utilization, resets_at) in crate::quota_state::raw_windows() {
            if matches!(window, "five_hour" | "seven_day") {
                let used = (((utilization * 1000.0) + 0.5).floor() / 10.0).min(100.0);
                limits.insert(window.into(), json!({"used_percentage": js_number(used), "resets_at": js_number(resets_at)}));
            } else if window == "overage" && gateway {
                crate::gateway_signin::usage::refresh_if_stale(crate::quota_state::last_applied_ms() as i64);
                limits.insert("spend_limit".into(), spend_limit(utilization, resets_at, crate::gateway_signin::usage::last().as_ref()));
            }
        }
        if !limits.is_empty() {
            payload.insert("rate_limits".into(), Value::Object(limits));
        }
        if self.vim_enabled {
            payload.insert("vim".into(), json!({"mode": vim_name(self.vim.mode())}));
        }
        if let Some(agent) = &agent {
            payload.insert("agent".into(), json!({"name": agent.agent_type}));
        }
        if self.remote.is_some() {
            payload.insert("remote".into(), json!({"session_id": session_id}));
        }
        if let Some(pr) = &self.pr_status.current {
            payload.insert("pr".into(), pr.payload());
        }
        if let Some(worktree) = self.rt.worktree_session() {
            let mut entry = Map::new();
            entry.insert("name".into(), json!(worktree.worktree_name));
            entry.insert("path".into(), json!(worktree.worktree_path.to_string_lossy()));
            if !worktree.hook_based {
                entry.insert("branch".into(), json!(worktree.worktree_branch));
            }
            entry.insert("original_cwd".into(), json!(worktree.original_cwd.to_string_lossy()));
            if let Some(branch) = &worktree.original_branch {
                entry.insert("original_branch".into(), json!(branch));
            }
            payload.insert("worktree".into(), Value::Object(entry));
        }
        Value::Object(payload)
    }
}

fn context_window(usage: Option<&Usage>, model: &str) -> Value {
    let size = crate::config::context_window(model);
    let Some(usage) = usage else {
        return json!({
            "total_input_tokens": 0,
            "total_output_tokens": 0,
            "context_window_size": size,
            "current_usage": Value::Null,
            "used_percentage": Value::Null,
            "remaining_percentage": Value::Null,
        });
    };
    let input = usage.input_tokens + usage.cache_creation_input_tokens + usage.cache_read_input_tokens;
    let used = ((input as f64 / size as f64 * 100.0) + 0.5).floor().clamp(0.0, 100.0) as u64;
    json!({
        "total_input_tokens": input,
        "total_output_tokens": usage.output_tokens,
        "context_window_size": size,
        "current_usage": {
            "input_tokens": usage.input_tokens,
            "output_tokens": usage.output_tokens,
            "cache_creation_input_tokens": usage.cache_creation_input_tokens,
            "cache_read_input_tokens": usage.cache_read_input_tokens,
        },
        "used_percentage": used,
        "remaining_percentage": 100 - used,
    })
}

fn spend_limit(utilization: f64, resets_at: f64, report: Option<&crate::gateway_signin::usage::Spend>) -> Value {
    let mut out = Map::new();
    out.insert("used_percentage".into(), js_number(((utilization * 1000.0) + 0.5).floor() / 10.0));
    out.insert("resets_at".into(), js_number(resets_at));
    let same_window = |report: &&crate::gateway_signin::usage::Spend| match report {
        crate::gateway_signin::usage::Spend::Limited { resets_at: None, .. } => true,
        crate::gateway_signin::usage::Spend::Limited { resets_at: Some(at), .. } => {
            chrono::DateTime::parse_from_rfc3339(at).is_ok_and(|at| (at.timestamp_millis() as f64 / 1000.0).floor() == resets_at)
        }
        crate::gateway_signin::usage::Spend::Unlimited { .. } => false,
    };
    if let Some(report) = report.filter(same_window) {
        for (key, value) in crate::gateway_signin::usage::status_line_fields(report) {
            let value = match value.as_f64() {
                Some(number) if !value.is_string() => js_number(number),
                _ => value,
            };
            out.insert(key, value);
        }
    }
    Value::Object(out)
}

fn deadline(payload: &Value) -> Option<u128> {
    let resets = ["five_hour", "seven_day", "spend_limit"]
        .iter()
        .filter_map(|window| payload.pointer(&format!("/rate_limits/{window}/resets_at"))?.as_f64())
        .filter(|seconds| seconds.is_finite())
        .map(|seconds| seconds * 1000.0);
    let cache = payload
        .get("prompt_cache")
        .filter(|cache| cache["warm"] == Value::Bool(true))
        .and_then(|cache| cache["expires_at"].as_f64())
        .map(|seconds| seconds * 1000.0);
    resets.chain(cache).min_by(f64::total_cmp).map(|at| at.max(0.0) as u128)
}

fn vim_name(mode: VimMode) -> &'static str {
    match mode {
        VimMode::Insert => "INSERT",
        VimMode::Normal => "NORMAL",
        VimMode::Visual => "VISUAL",
        VimMode::VisualLine => "VISUAL LINE",
    }
}

fn js_number(value: f64) -> Value {
    if value.is_finite() && value.fract() == 0.0 && value.abs() < 9_007_199_254_740_992.0 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

fn js_trim(text: &str) -> &str {
    text.trim_matches(|ch: char| ch.is_whitespace() || ch == '\u{feff}')
}

fn command_output(command: &str, exit: crate::hooks::SettingsCommandExit, log: bool) -> Option<String> {
    if let Some(reason) = exit.not_run {
        crate::skills::debug_log_at("ERROR", &format!("Status hook failed: {reason}"));
        return None;
    }
    let stderr = js_trim(&exit.stderr);
    if !stderr.is_empty() {
        crate::skills::debug_log_line(&format!("StatusLine [{command}] stderr: {stderr}"));
    }
    match exit.status {
        Some(0) => {
            let text = js_trim(&exit.stdout).split('\n').map(js_trim).filter(|line| !line.is_empty()).collect::<Vec<_>>().join("\n");
            if text.is_empty() {
                return None;
            }
            if log {
                crate::skills::debug_log_line(&format!("StatusLine [{command}] completed with status 0"));
            }
            Some(text)
        }
        status => {
            if log {
                crate::skills::debug_log_at("WARN", &format!("StatusLine [{command}] completed with status {}", status.unwrap_or(1)));
            }
            None
        }
    }
}

fn git_worktree(cwd: &Path) -> Option<String> {
    let root = cwd.ancestors().find(|dir| dir.join(".git").exists())?;
    let dot_git = root.join(".git");
    if dot_git.is_dir() {
        return None;
    }
    let text = std::fs::read_to_string(&dot_git).ok()?;
    let git_dir = root.join(text.trim().strip_prefix("gitdir:")?.trim());
    let name = git_dir.file_name()?.to_str()?;
    if name == ".git" || git_dir.parent()?.file_name()? != "worktrees" {
        return None;
    }
    Some(name.to_string())
}

static REPOSITORIES: LazyLock<Mutex<HashMap<PathBuf, Option<Value>>>> = LazyLock::new(Default::default);

pub(super) fn known_host(cwd: &Path) -> Option<String> {
    let known = REPOSITORIES.lock().unwrap_or_else(|poison| poison.into_inner());
    known.get(cwd)?.as_ref()?.get("host")?.as_str().map(str::to_string)
}

async fn repository(cwd: &Path) -> Option<Value> {
    if let Some(known) = REPOSITORIES.lock().unwrap_or_else(|poison| poison.into_inner()).get(cwd) {
        return known.clone();
    }
    let output = crate::sandbox::helper_env::launch(crate::platform::command_async("git")
        .args(["config", "--get", "remote.origin.url"])
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null()))
        .output()
        .await
        .ok();
    let repo = output
        .filter(|output| output.status.success())
        .and_then(|output| parse_repository(String::from_utf8_lossy(&output.stdout).trim()))
        .map(|(host, owner, name)| json!({"host": host, "owner": owner, "name": name}));
    REPOSITORIES.lock().unwrap_or_else(|poison| poison.into_inner()).insert(cwd.to_path_buf(), repo.clone());
    repo
}

fn parse_repository(url: &str) -> Option<(String, String, String)> {
    static SCP: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^git@([^:/@]+):([^/]+)/([^/]+?)(?:\.git)?/?$").expect("valid regex"));
    static URL: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"^(https?|ssh|git)://(?:[^@/?#]*@)?([^/:?#@]+(?::\d+)?)/([^/]+)/([^/]+?)(?:\.git)?/?$").expect("valid regex")
    });
    static NESTED_SCP: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^git@([^:/@]+):(.+?)(?:\.git)?/?$").expect("valid regex"));
    static NESTED_URL: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"^(https?|ssh|git)://(?:[^@/?#]*@)?([^/:?#@]+(?::\d+)?)/(.+?)(?:\.git)?/?$").expect("valid regex")
    });
    let url = url.trim();
    if url.contains("%00") || url.contains('\0') {
        return None;
    }
    let segment = |text: &str| {
        !text.is_empty()
            && text.chars().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
            && !text.starts_with('-')
            && text != "."
            && text != ".."
    };
    let host_ok = |host: &str| {
        host.chars().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-'))
            && !host.starts_with('-')
            && host.contains('.')
            && host.rsplit('.').next().is_some_and(|tld| !tld.is_empty() && tld.chars().all(|ch| ch.is_ascii_alphabetic()))
    };
    let bare_host = |host: &str| host.split(':').next().unwrap_or(host).to_string();
    if let Some(caps) = SCP.captures(url) {
        if !host_ok(&caps[1]) || !segment(&caps[2]) || !segment(&caps[3]) {
            return None;
        }
        return Some((caps[1].to_string(), caps[2].to_string(), caps[3].to_string()));
    }
    if let Some(caps) = URL.captures(url) {
        let host = bare_host(&caps[2]);
        if !host_ok(&host) || !segment(&caps[3]) || !segment(&caps[4]) {
            return None;
        }
        let shown = if caps[1].starts_with("http") { caps[2].to_string() } else { host };
        return Some((shown, caps[3].to_string(), caps[4].to_string()));
    }
    let (scheme, host, path) = if let Some(caps) = NESTED_SCP.captures(url) {
        (None, caps[1].to_string(), caps[2].to_string())
    } else {
        let caps = NESTED_URL.captures(url)?;
        (Some(caps[1].to_string()), caps[2].to_string(), caps[3].to_string())
    };
    let plain = bare_host(&host);
    if !host_ok(&plain) || !plain.eq_ignore_ascii_case("gitlab.com") {
        return None;
    }
    let parts: Vec<&str> = path.split('/').collect();
    if parts.len() < 3 || parts.len() > 22 || !parts.iter().all(|part| segment(part)) {
        return None;
    }
    let shown = if scheme.is_some_and(|scheme| scheme.starts_with("http")) { host } else { plain };
    let (name, owner) = parts.split_last()?;
    Some((shown, owner.join("/"), name.to_string()))
}

#[derive(Clone, Copy, Default, PartialEq)]
struct Pen {
    fg: Option<Color>,
    bg: Option<Color>,
    bold: bool,
    dim: bool,
    italic: bool,
    underline: bool,
    strikethrough: bool,
    inverse: bool,
}

fn dim_fg() -> Color {
    let name = crate::config::settings_sources().iter().rev()
        .find_map(|(_, source)| source.get("theme").and_then(|value| value.as_str()).map(str::to_owned))
        .or_else(crate::config::global_theme)
        .unwrap_or_else(|| "dark".to_owned());
    super::markdown::Theme::for_name(&name).dim
}

impl Pen {
    fn style(self) -> Style {
        let mut style = Style::default().fg(dim_fg());
        if let Some(fg) = self.fg {
            style = style.fg(fg);
        }
        if let Some(bg) = self.bg {
            style = style.bg(bg);
        }
        for (on, modifier) in [
            (self.bold && !self.dim, Modifier::BOLD),
            (self.dim, Modifier::DIM),
            (self.italic, Modifier::ITALIC),
            (self.underline, Modifier::UNDERLINED),
            (self.strikethrough, Modifier::CROSSED_OUT),
            (self.inverse, Modifier::REVERSED),
        ] {
            if on {
                style = style.add_modifier(modifier);
            }
        }
        style
    }

    fn apply(&mut self, params: &str) {
        let groups: Vec<Vec<Option<u32>>> =
            params.split(';').map(|group| group.split(':').map(|part| part.parse().ok()).collect()).collect();
        let mut index = 0;
        while index < groups.len() {
            let group = &groups[index];
            let code = group[0].unwrap_or(0);
            match code {
                0 => *self = Pen::default(),
                1 => self.bold = true,
                2 => self.dim = true,
                3 => self.italic = true,
                4 => self.underline = group.get(1).is_none_or(|style| style.unwrap_or(0) != 0),
                7 => self.inverse = true,
                9 => self.strikethrough = true,
                21 => self.underline = true,
                22 => {
                    self.bold = false;
                    self.dim = false;
                }
                23 => self.italic = false,
                24 => self.underline = false,
                27 => self.inverse = false,
                29 => self.strikethrough = false,
                30..=37 => self.fg = Some(named(code - 30, false)),
                39 => self.fg = None,
                40..=47 => self.bg = Some(named(code - 40, false)),
                49 => self.bg = None,
                90..=97 => self.fg = Some(named(code - 90, true)),
                100..=107 => self.bg = Some(named(code - 100, true)),
                38 | 48 => {
                    let (color, used) = if group.len() > 1 {
                        (extended(&group[1..], true), 0)
                    } else {
                        let rest: Vec<Option<u32>> = groups[index + 1..].iter().map(|group| group[0]).collect();
                        let color = extended(&rest, false);
                        let used = match rest.first().copied().flatten() {
                            Some(5) => 2,
                            Some(2) => 4,
                            _ => 0,
                        };
                        (color, used)
                    };
                    if let Some(color) = color {
                        if code == 38 { self.fg = Some(color) } else { self.bg = Some(color) }
                    }
                    index += used;
                }
                _ => {}
            }
            index += 1;
        }
    }
}

fn named(index: u32, bright: bool) -> Color {
    const BASIC: [Color; 8] = [Color::Black, Color::Red, Color::Green, Color::Yellow, Color::Blue, Color::Magenta, Color::Cyan, Color::Gray];
    const BRIGHT: [Color; 8] = [
        Color::DarkGray,
        Color::LightRed,
        Color::LightGreen,
        Color::LightYellow,
        Color::LightBlue,
        Color::LightMagenta,
        Color::LightCyan,
        Color::White,
    ];
    let table = if bright { BRIGHT } else { BASIC };
    table[index as usize % 8]
}

fn extended(params: &[Option<u32>], colon: bool) -> Option<Color> {
    let byte = |value: Option<&Option<u32>>| value.copied().flatten().and_then(|value| u8::try_from(value).ok());
    match params.first().copied().flatten() {
        Some(5) => byte(params.get(1)).map(Color::Indexed),
        Some(2) => {
            let channels = if colon && params.len() >= 5 { &params[2..5] } else { params.get(1..4)? };
            Some(Color::Rgb(byte(channels.first())?, byte(channels.get(1))?, byte(channels.get(2))?))
        }
        _ => None,
    }
}

fn parse_rows(text: &str) -> Vec<Row> {
    let mut carried = String::new();
    let mut rows = Vec::new();
    for line in text.split('\n') {
        let runs = runs(&carried, line);
        carried.push_str(&sgr_codes(line));
        let width = runs.iter().map(|(text, _)| text.chars().map(|ch| ch.width().unwrap_or(0)).sum::<usize>()).sum();
        if !runs.is_empty() {
            rows.push(Row { runs, width });
        }
    }
    rows
}

fn sgr_codes(line: &str) -> String {
    let mut codes = String::new();
    let mut rest = line;
    while let Some(start) = rest.find("\u{1b}[") {
        let after = &rest[start + 2..];
        let end = after.find(|ch: char| !(ch.is_ascii_digit() || ch == ';')).unwrap_or(after.len());
        if after[end..].starts_with('m') {
            codes.push_str(&rest[start..start + 2 + end + 1]);
            rest = &after[end + 1..];
        } else {
            rest = after;
        }
    }
    codes
}

fn runs(carried: &str, line: &str) -> Vec<(String, Pen)> {
    let mut pen = Pen::default();
    let mut out: Vec<(String, Pen)> = Vec::new();
    for source in [carried, line] {
        let mut chars = source.chars().peekable();
        while let Some(ch) = chars.next() {
            match ch {
                '\u{1b}' => match chars.next() {
                    Some('[') => csi(&mut chars, &mut pen),
                    Some(']' | 'P' | 'X' | '^' | '_') => {
                        while let Some(next) = chars.next() {
                            if next == '\u{7}' {
                                break;
                            }
                            if next == '\u{1b}' {
                                chars.next_if_eq(&'\\');
                                break;
                            }
                        }
                    }
                    _ => {}
                },
                '\u{9b}' => csi(&mut chars, &mut pen),
                ch if ch.is_control() => {}
                ch => match out.last_mut() {
                    Some((text, style)) if *style == pen => text.push(ch),
                    _ => out.push((ch.to_string(), pen)),
                },
            }
        }
    }
    out
}

fn csi(chars: &mut std::iter::Peekable<std::str::Chars<'_>>, pen: &mut Pen) {
    let mut params = String::new();
    let mut plain = true;
    for ch in chars.by_ref() {
        match ch {
            '\u{40}'..='\u{7e}' => {
                if ch == 'm' && plain {
                    pen.apply(&params);
                }
                return;
            }
            '0'..='9' | ';' | ':' => params.push(ch),
            _ => plain = false,
        }
    }
}

pub(super) fn output_spans(text: &str, room: usize) -> Vec<Span<'static>> {
    let runs = runs("", text);
    let width = runs.iter().map(|(text, _)| bun_width::width(text)).sum();
    let mut spans = Vec::new();
    truncate_runs(&runs, width, room, &mut spans);
    spans
}

fn truncate_runs(runs: &[(String, Pen)], width: usize, room: usize, spans: &mut Vec<Span<'static>>) -> usize {
    if width <= room {
        spans.extend(runs.iter().map(|(text, pen)| Span::styled(text.clone(), pen.style())));
        return width;
    }
    if room == 0 {
        return 0;
    }
    let mut used = 0;
    'runs: for (text, pen) in runs {
        let mut kept = String::new();
        for grapheme in bun_width::graphemes::graphemes(text) {
            let cells = bun_width::width(grapheme);
            if used + cells > room - 1 {
                if !kept.is_empty() {
                    spans.push(Span::styled(kept, pen.style()));
                }
                break 'runs;
            }
            kept.push_str(grapheme);
            used += cells;
        }
        if !kept.is_empty() {
            spans.push(Span::styled(kept, pen.style()));
        }
    }
    spans.push(Span::styled("\u{2026}", Style::default().fg(dim_fg())));
    used + 1
}

pub(super) fn footer_columns(
    left: Vec<(Line<'static>, usize)>,
    right: Vec<(Vec<Span<'static>>, usize)>,
    stacked: bool,
    width: usize,
) -> Vec<Line<'static>> {
    let mut lines = Vec::with_capacity(left.len() + right.len());
    let mut right = right.into_iter();
    for (mut line, used) in left {
        if !stacked {
            if let Some((spans, cells)) = right.next() {
                line.spans.push(Span::raw(" ".repeat(width.saturating_sub(used + cells + 2))));
                line.spans.extend(spans);
            }
        }
        lines.push(line);
    }
    for (spans, cells) in right {
        let mut row = vec![Span::raw(" ".repeat(width.saturating_sub(cells + 2)))];
        row.extend(spans);
        lines.push(Line::from(row));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(rows: &[Row]) -> Vec<String> {
        rows.iter().map(|row| row.runs.iter().map(|(text, _)| text.as_str()).collect()).collect()
    }

    #[test]
    fn colours_carry_to_later_lines() {
        let rows = parse_rows("\u{1b}[31mred\nstill\u{1b}[0m\nplain");
        assert_eq!(text(&rows), ["red", "still", "plain"]);
        assert_eq!(rows[0].runs[0].1.fg, Some(Color::Red));
        assert_eq!(rows[1].runs[0].1.fg, Some(Color::Red));
        assert_eq!(rows[2].runs[0].1.fg, None);
    }

    #[test]
    fn extended_colours_and_dim_bold() {
        let rows = parse_rows("\u{1b}[38;5;208ma\u{1b}[48;2;1;2;3mb\u{1b}[1;2mc\u{1b}[0md");
        let pens: Vec<Pen> = rows[0].runs.iter().map(|(_, pen)| *pen).collect();
        assert_eq!(pens[0].fg, Some(Color::Indexed(208)));
        assert_eq!(pens[1].bg, Some(Color::Rgb(1, 2, 3)));
        assert!(!pens[2].style().add_modifier.contains(Modifier::BOLD));
        assert!(pens[2].style().add_modifier.contains(Modifier::DIM));
        assert_eq!(pens[3].style().fg, Some(dim_fg()));
        assert!(!pens[3].style().add_modifier.contains(Modifier::DIM));
    }

    #[test]
    fn escapes_leave_text_only() {
        let rows = parse_rows("\u{1b}]8;;https://x.test\u{7}link\u{1b}]8;;\u{7} \u{1b}[2Kend\n\u{1b}[0m");
        assert_eq!(text(&rows), ["link end"]);
    }

    #[test]
    fn long_rows_end_in_an_ellipsis() {
        let rows = parse_rows("abcdef");
        let mut spans = Vec::new();
        assert_eq!(truncate_runs(&rows[0].runs, rows[0].width, 4, &mut spans), 4);
        assert_eq!(spans.iter().map(|span| span.content.as_ref()).collect::<String>(), "abc\u{2026}");
    }

    #[test]
    fn output_lines_are_trimmed() {
        let exit = crate::hooks::SettingsCommandExit { stdout: "  a  \n\n \tb\n".into(), stderr: String::new(), status: Some(0), not_run: None };
        assert_eq!(command_output("x", exit, false).as_deref(), Some("a\nb"));
        let failed = crate::hooks::SettingsCommandExit { stdout: "a".into(), stderr: String::new(), status: Some(1), not_run: None };
        assert_eq!(command_output("x", failed, false), None);
    }

    #[test]
    fn repositories_parse_like_the_reference() {
        assert_eq!(parse_repository("git@github.com:acme/tool.git"), Some(("github.com".into(), "acme".into(), "tool".into())));
        assert_eq!(parse_repository("https://github.com:8443/acme/tool"), Some(("github.com:8443".into(), "acme".into(), "tool".into())));
        assert_eq!(parse_repository("ssh://git@host.example:22/acme/tool.git"), Some(("host.example".into(), "acme".into(), "tool".into())));
        assert_eq!(parse_repository("git@gitlab.com:group/sub/tool.git"), Some(("gitlab.com".into(), "group/sub".into(), "tool".into())));
        assert_eq!(parse_repository("/local/path"), None);
    }

    #[test]
    fn a_gateway_spend_limit_names_its_dollars_for_its_own_window() {
        use crate::gateway_signin::usage::Spend;
        let report = |resets_at: Option<&str>, currency: &str| Spend::Limited {
            used: 27140.0,
            limit: 50000.0,
            currency: currency.into(),
            utilization: 54.28,
            resets_at: resets_at.map(str::to_string),
            period: Some("monthly"),
        };
        assert_eq!(
            spend_limit(1.5, 1_790_000_000.0, Some(&report(Some("2026-09-21T14:13:20Z"), "USD"))),
            json!({"used_percentage": 150, "resets_at": 1_790_000_000, "used_usd": 271.4, "limit_usd": 500, "period": "monthly"})
        );
        assert_eq!(spend_limit(0.5, 1_790_000_000.0, Some(&report(None, "USD")))["limit_usd"], json!(500));
        assert_eq!(spend_limit(0.5, 1_790_000_000.0, Some(&report(Some("2026-09-22T00:00:00Z"), "USD"))), json!({"used_percentage": 50, "resets_at": 1_790_000_000}));
        assert_eq!(spend_limit(0.5, 1_790_000_000.0, Some(&report(None, "EUR"))), json!({"used_percentage": 50, "resets_at": 1_790_000_000}));
        let unlimited = Spend::Unlimited { currency: "USD".into(), daily: 1.0, weekly: 2.0, monthly: 3.0 };
        assert_eq!(spend_limit(0.5, 1_790_000_000.0, Some(&unlimited)), json!({"used_percentage": 50, "resets_at": 1_790_000_000}));
    }
}
