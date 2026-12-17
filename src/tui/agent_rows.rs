use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::tools::TaskInfo;

const EVICT_AFTER: Duration = Duration::from_millis(30_000);
pub(super) const WINDOW: usize = 5;
const NAME_MIN: usize = 4;
const NAME_MAX: usize = 28;
const READINGS: usize = 16;
const READING_EVERY: Duration = Duration::from_millis(5000);
const FIRST_READING: Duration = Duration::from_millis(300);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Ended {
    Failed,
    Killed,
}

#[derive(Debug)]
pub(super) struct Agent {
    pub id: String,
    agent_type: String,
    description: String,
    summary: Option<String>,
    tokens: u64,
    active: bool,
    started: Instant,
    readings: Vec<u64>,
    due_at: Instant,
    ended: Option<(Instant, Ended)>,
    stopped_by_user: bool,
}

impl Agent {
    pub fn name(&self) -> &str {
        &self.agent_type
    }

    pub fn description(&self) -> &str {
        self.summary.as_deref().filter(|summary| !summary.is_empty()).unwrap_or(&self.description)
    }

    pub fn ended(&self) -> Option<Ended> {
        self.ended.map(|(_, ended)| ended)
    }

    pub fn running(&self) -> bool {
        self.ended.is_none()
    }

    pub fn status(&self, now: Instant) -> String {
        let label = match self.ended() {
            Some(Ended::Failed) => Some("failed".to_string()),
            Some(Ended::Killed) => Some("stopped".to_string()),
            None => None,
        };
        let until = self.ended.map_or(now, |(at, _)| at);
        let elapsed = super::bash_footer::duration_text(until.saturating_duration_since(self.started).as_millis() as u64, false);
        let tokens = (self.tokens > 0).then(|| format!("{} {} tokens", if self.active { "\u{2193}" } else { "\u{2191}" }, token_count(self.tokens)));
        [label, Some(elapsed), tokens].into_iter().flatten().collect::<Vec<_>>().join(" \u{b7} ")
    }

    fn stopped_by_person(&self) -> bool {
        self.stopped_by_user && self.ended() == Some(Ended::Killed)
    }

    fn caught_up(&self, now: Instant) -> (Vec<u64>, Instant) {
        let mut readings = self.readings.clone();
        if now < self.due_at {
            return (readings, self.due_at);
        }
        let missed = (now.duration_since(self.due_at).as_millis() / READING_EVERY.as_millis()) as u32 + 1;
        readings.extend(std::iter::repeat_n(self.tokens, (missed as usize).min(READINGS)));
        readings.drain(..readings.len().saturating_sub(READINGS));
        (readings, self.due_at + READING_EVERY * missed)
    }

    fn set_tokens(&mut self, tokens: u64, now: Instant) {
        if tokens != self.tokens {
            (self.readings, self.due_at) = self.caught_up(now);
            self.tokens = tokens;
        }
    }

    fn token_samples(&self, now: Instant) -> Vec<u64> {
        let (mut readings, due_at) = self.caught_up(now);
        if now + READING_EVERY / 2 < due_at {
            readings.pop();
        }
        readings.push(self.tokens);
        readings.drain(..readings.len().saturating_sub(READINGS));
        readings
    }
}

pub(super) fn token_count(count: u64) -> String {
    if count < 1000 {
        return count.to_string();
    }
    let mut unit_size: u128 = 1000;
    for unit in ['k', 'm', 'b', 't'] {
        let tenths = (u128::from(count) * 10 + unit_size / 2) / unit_size;
        if tenths < 10_000 {
            return format!("{}.{}{unit}", tenths / 10, tenths % 10);
        }
        unit_size *= 1000;
    }
    count.to_string()
}

#[derive(Default)]
pub(super) struct AgentRows {
    agents: Vec<Agent>,
    reported: Vec<(String, String)>,
    user_stops: Vec<String>,
    decorations: BTreeMap<String, String>,
    ticker: Ticker,
}

impl AgentRows {
    pub fn refresh(&mut self, running: &[TaskInfo], status_of: impl Fn(&str) -> Option<&'static str>, now: Instant) {
        for task in running {
            if !self.agents.iter().any(|agent| agent.id == task.task_id && agent.running()) {
                let (readings, due_at) = self
                    .agents
                    .iter()
                    .find(|agent| agent.id == task.task_id)
                    .map_or_else(|| (Vec::new(), now + FIRST_READING), |agent| agent.caught_up(now));
                self.agents.retain(|agent| agent.id != task.task_id);
                // A resumed agent starts a fresh row: the person's earlier stop is over.
                self.user_stops.retain(|id| id != &task.task_id);
                self.agents.push(Agent {
                    id: task.task_id.clone(),
                    agent_type: task.subagent_type.clone().unwrap_or_else(|| "general-purpose".to_string()),
                    description: task.description.clone(),
                    summary: None,
                    tokens: 0,
                    active: false,
                    started: now,
                    readings,
                    due_at,
                    ended: None,
                    stopped_by_user: false,
                });
            }
        }
        let reported = std::mem::take(&mut self.reported);
        let user_stops = &self.user_stops;
        self.agents.retain_mut(|agent| {
            if agent.running() && !running.iter().any(|task| task.task_id == agent.id) {
                let status = reported.iter().rev().find(|(id, _)| *id == agent.id).map(|(_, status)| status.as_str());
                let listed = status_of(&agent.id);
                let by_user = listed == Some("stopped") || user_stops.contains(&agent.id);
                agent.ended = match status.or(listed) {
                    Some("failed") => Some((now, Ended::Failed)),
                    Some("killed" | "stopped") => Some((now, Ended::Killed)),
                    _ if by_user => Some((now, Ended::Killed)),
                    _ => return false,
                };
                agent.stopped_by_user = by_user;
            }
            agent.ended.is_none_or(|(at, _)| now.saturating_duration_since(at) < EVICT_AFTER)
        });
        self.user_stops.retain(|id| self.agents.iter().any(|agent| &agent.id == id));
        // An end reported before its agent left the running list waits.
        self.reported = reported.into_iter().filter(|(id, _)| self.agents.iter().any(|agent| &agent.id == id && agent.running())).collect();
    }

    pub fn note_progress(&mut self, task_id: &str, summary: Option<&str>, tool: &str, usage: &Value) {
        let Some(agent) = self.agents.iter_mut().find(|agent| agent.id == task_id && agent.running()) else { return };
        if let Some(summary) = summary {
            agent.summary = Some(summary.to_string());
        }
        if let Some(tokens) = usage.get("total_tokens").and_then(Value::as_u64) {
            agent.set_tokens(tokens, Instant::now());
        }
        agent.active |= !tool.is_empty();
    }

    pub fn note_end(&mut self, task_id: &str, status: &str) {
        self.reported.push((task_id.to_string(), status.to_string()));
    }

    pub fn note_user_stop(&mut self, task_id: &str) {
        if !self.user_stops.iter().any(|id| id == task_id) {
            self.user_stops.push(task_id.to_string());
        }
    }

    pub fn clear(&mut self, task_id: &str) {
        self.agents.retain(|agent| agent.id != task_id || agent.running());
    }

    pub fn listed(&self) -> &[Agent] {
        &self.agents
    }

    pub fn resume_hint(&self) -> bool {
        self.agents.iter().any(Agent::stopped_by_person)
    }

    pub fn decoration(&self, task_id: &str) -> Option<&str> {
        self.decorations.get(task_id).map(String::as_str)
    }

    pub fn hidden(&self, task_id: &str) -> bool {
        self.decoration(task_id) == Some("")
    }

    fn decorate(&mut self, asked: &[String], answer: BTreeMap<String, String>) {
        let kept: BTreeMap<String, String> = answer.into_iter().filter(|(id, _)| asked.contains(id)).collect();
        if kept != self.decorations {
            self.decorations = kept;
            super::frame_clock::changed();
        }
    }
}

struct StatusRun {
    asked: Vec<String>,
    answer: std::sync::mpsc::Receiver<BTreeMap<String, String>>,
}

#[derive(Default)]
pub(super) struct Ticker {
    armed: Option<(usize, u16)>,
    first: Option<Instant>,
    every: Option<Instant>,
    run: Option<StatusRun>,
}

fn status_command(cwd: &std::path::Path) -> Option<(String, Option<(std::path::PathBuf, std::path::PathBuf)>)> {
    let sources = crate::config::settings_sources();
    if sources.iter().any(|(_, value)| value.get("disableAllHooks") == Some(&Value::Bool(true))) {
        return None;
    }
    let command = |setting: &Value| {
        (setting.get("type").and_then(Value::as_str) == Some("command")).then(|| setting.get("command").and_then(Value::as_str).map(str::to_string)).flatten()
    };
    let managed_only = sources.iter().any(|(name, value)| name == "policySettings" && value.get("allowManagedHooksOnly") == Some(&Value::Bool(true)));
    let own = if managed_only {
        sources.iter().filter(|(name, _)| name == "policySettings").find_map(|(_, value)| value.get("subagentStatusLine"))
    } else {
        sources.iter().rev().find_map(|(_, value)| value.get("subagentStatusLine"))
    };
    let plugin_vars = |command: &str| command.contains("${CLAUDE_PLUGIN_ROOT}") || command.contains("${CLAUDE_PLUGIN_DATA}");
    if own.is_some() || managed_only {
        let command = command(own?)?;
        if plugin_vars(&command) {
            crate::skills::debug_log_at("ERROR", super::agents_panel::SUBAGENT_STATUS_NO_PLUGIN_VARS);
            return None;
        }
        return Some((command, None));
    }
    let plugins = crate::skills::plugin_base_settings(cwd);
    let command = command(plugins.settings.get("subagentStatusLine")?)?;
    let provider = plugins.status_line_provider?;
    let plugin = crate::skills::installed_plugins_with_ids(cwd).into_iter().rev().find(|(name, _, _)| *name == provider);
    match plugin.map(|(_, root, id)| (root, crate::plugin_hooks::data_dir(&id))).filter(|(_, data)| data.is_dir()) {
        Some(own) => Some((command, Some(own))),
        None => {
            crate::skills::debug_log_at("ERROR", super::agents_panel::SUBAGENT_STATUS_NO_PLUGIN_VARS);
            None
        }
    }
}

struct AskedRow {
    id: String,
    name: Option<String>,
    agent_type: String,
    status: &'static str,
    description: String,
    label: String,
    start_time: i64,
    model: Option<String>,
    tokens: u64,
    samples: Vec<u64>,
}

impl AgentRows {
    fn asked_rows(&self, models: &[(String, String)], wall: std::time::SystemTime, now: Instant) -> Vec<AskedRow> {
        self.agents
            .iter()
            .map(|agent| AskedRow {
                id: agent.id.clone(),
                name: crate::teams::name_of_agent(&agent.id),
                agent_type: agent.agent_type.clone(),
                status: match agent.ended() {
                    None => "running",
                    Some(Ended::Failed) => "failed",
                    Some(Ended::Killed) => "killed",
                },
                description: agent.description.clone(),
                label: agent.description().to_string(),
                start_time: wall
                    .checked_sub(now.saturating_duration_since(agent.started))
                    .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |at| at.as_millis() as i64),
                model: models.iter().find(|(id, _)| *id == agent.id).map(|(_, model)| model.clone()),
                tokens: agent.tokens,
                samples: agent.token_samples(now),
            })
            .collect()
    }
}

impl super::App {
    pub(super) fn service_subagent_status(&mut self, now: Instant) {
        let rows = &mut self.teams.agents;
        if let Some(run) = &rows.ticker.run {
            match run.answer.try_recv() {
                Ok(answer) => {
                    let asked = run.asked.clone();
                    rows.ticker.run = None;
                    rows.decorate(&asked, answer);
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => rows.ticker.run = None,
            }
        }
        let count = rows.agents.len();
        if count == 0 {
            rows.ticker.armed = None;
            rows.ticker.first = None;
            rows.ticker.every = None;
            rows.decorate(&[], BTreeMap::new());
            return;
        }
        let columns = crossterm::terminal::size().map_or(80, |(columns, _)| columns);
        let ticker = &mut rows.ticker;
        if ticker.armed != Some((count, columns)) {
            ticker.armed = Some((count, columns));
            ticker.first = Some(now + super::agents_panel::SUBAGENT_STATUS_FIRST);
            ticker.every = Some(now + super::agents_panel::SUBAGENT_STATUS_INTERVAL);
        }
        let first = ticker.first.is_some_and(|at| at <= now);
        if first {
            ticker.first = None;
        }
        let every = ticker.every.is_some_and(|at| at <= now);
        if every {
            ticker.every = Some(now + super::agents_panel::SUBAGENT_STATUS_INTERVAL);
        }
        if (first || every) && ticker.run.is_none() {
            self.start_subagent_status(columns);
        }
    }

    fn start_subagent_status(&mut self, columns: u16) {
        let asked: Vec<String> = self.teams.agents.agents.iter().map(|agent| agent.id.clone()).collect();
        let (sender, answer) = std::sync::mpsc::channel();
        self.teams.agents.ticker.run = Some(StatusRun { asked, answer });
        let Some((command, plugin)) = status_command(&self.cwd) else {
            let _ = sender.send(BTreeMap::new());
            return;
        };
        if !self.rt.hooks.workspace_trusted() {
            crate::skills::debug_log_line(super::agents_panel::SUBAGENT_STATUS_UNTRUSTED);
            let _ = sender.send(BTreeMap::new());
            return;
        }
        let session_id = self.rt.current_conversation_id().unwrap_or_default();
        let cwd = self.rt.cwd();
        let (transcript, prompt_id) = self
            .rt
            .session
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().map(|session| (session.path.to_string_lossy().into_owned(), session.record.prompt_id.clone())))
            .unwrap_or_else(|| (crate::config::project_dir(&self.cwd).join(format!("{session_id}.jsonl")).to_string_lossy().into_owned(), None));
        let mut base = serde_json::Map::new();
        base.insert("session_id".into(), Value::from(session_id.clone()));
        base.insert("transcript_path".into(), Value::from(transcript));
        base.insert("cwd".into(), Value::from(cwd.to_string_lossy().into_owned()));
        if let Some(dir) = crate::scratchpad::field_for(&session_id) {
            base.insert("scratchpad_dir".into(), Value::from(dir));
        }
        if let Some(prompt_id) = prompt_id {
            base.insert("prompt_id".into(), Value::from(prompt_id));
        }
        if let Some(agent) = crate::main_agent::current() {
            base.insert("agent_type".into(), Value::from(agent.agent_type.clone()));
        }
        let models: Vec<(String, String)> = crate::tools::task::listed_subagents(&self.rt).into_iter().map(|agent| (agent.id, agent.model)).collect();
        let rows = self.teams.agents.asked_rows(&models, std::time::SystemTime::now(), Instant::now());
        let mut env: std::collections::HashMap<String, String> =
            crate::runtime_env::vars_os().filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?))).collect();
        env.insert("CLAUDECODE".into(), "1".into());
        env.insert("CLAUDE_CODE_SESSION_ID".into(), session_id);
        env.insert("CLAUDE_CODE_CHILD_SESSION".into(), "1".into());
        env.insert("CLAUDE_CODE_SESSION_ATTENDED".into(), "1".into());
        env.insert("CLAUDE_PID".into(), std::process::id().to_string());
        env.insert("CLAUDE_PROJECT_DIR".into(), self.cwd.to_string_lossy().into_owned());
        if let Some((root, data)) = &plugin {
            env.insert("CLAUDE_PLUGIN_ROOT".into(), root.to_string_lossy().into_owned());
            env.insert("CLAUDE_PLUGIN_DATA".into(), data.to_string_lossy().into_owned());
        }
        let project = self.cwd.clone();
        let width = usize::from(columns).saturating_sub(6);
        std::thread::spawn(move || {
            let definitions = crate::agents::discover(&project);
            let efforts: Vec<Option<String>> =
                rows.iter().map(|row| definitions.iter().find(|def| def.agent_type == row.agent_type).and_then(|def| def.effort.clone())).collect();
            let cwd_text = cwd.to_string_lossy().into_owned();
            let asked: Vec<super::agents_panel::SubagentRow<'_>> = rows
                .iter()
                .zip(&efforts)
                .map(|(row, effort)| super::agents_panel::SubagentRow {
                    id: &row.id,
                    name: row.name.as_deref(),
                    kind: "local_agent",
                    agent_type: Some(&row.agent_type),
                    status: row.status,
                    description: &row.description,
                    label: Some(&row.label),
                    start_time: row.start_time,
                    model: row.model.as_deref(),
                    effort: effort.as_deref(),
                    context_window_size: row.model.as_deref().map(crate::config::context_window),
                    token_count: row.tokens,
                    token_samples: &row.samples,
                    cwd: &cwd_text,
                })
                .collect();
            let input = super::agents_panel::subagent_status_input(base, width, &asked);
            let answer = super::agents_panel::run_subagent_status(&command, &cwd, &env, &input, |line| crate::skills::debug_log_at("ERROR", &line));
            let _ = sender.send(answer.unwrap_or_default());
        });
    }
}

pub(super) fn name_width<'a>(names: impl Iterator<Item = &'a str>) -> usize {
    names.map(bun_width::width).max().unwrap_or(0).clamp(NAME_MIN, NAME_MAX)
}

pub(super) fn window(selected: usize, len: usize) -> (usize, usize, usize, usize) {
    let start = (selected + 1).saturating_sub(WINDOW).min(len.saturating_sub(WINDOW));
    let end = (start + WINDOW).min(len);
    (start, end, start, len - end)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(id: &str) -> TaskInfo {
        TaskInfo {
            task_id: id.into(),
            run_id: format!("run-{id}"),
            description: format!("{id} work"),
            task_type: "local_agent".into(),
            subagent_type: Some("Explore".into()),
        }
    }

    #[test]
    fn a_completed_agent_leaves_and_a_stopped_one_stays_thirty_seconds() {
        let mut rows = AgentRows::default();
        let start = Instant::now();
        rows.refresh(&[task("a"), task("b"), task("c")], |_| None, start);
        assert_eq!(rows.listed().len(), 3);
        rows.note_end("b", "failed");
        rows.note_user_stop("c");
        let later = start + Duration::from_secs(5);
        rows.refresh(&[], |id| (id == "c").then_some("stopped"), later);
        let ids: Vec<&str> = rows.listed().iter().map(|agent| agent.id.as_str()).collect();
        assert_eq!(ids, ["b", "c"]);
        assert_eq!(rows.listed()[0].status(later + Duration::from_secs(9)), "failed \u{b7} 5s");
        assert!(rows.resume_hint());
        rows.refresh(&[], |_| None, later + Duration::from_secs(29));
        assert_eq!(rows.listed().len(), 2);
        rows.refresh(&[], |_| None, later + Duration::from_secs(30));
        assert!(rows.listed().is_empty());
        assert!(!rows.resume_hint());
    }

    #[test]
    fn a_failure_does_not_offer_a_resume_and_clear_drops_an_ended_row() {
        let mut rows = AgentRows::default();
        let start = Instant::now();
        rows.refresh(&[task("a"), task("b")], |_| None, start);
        rows.note_end("a", "failed");
        rows.refresh(&[task("b")], |_| None, start);
        assert!(!rows.resume_hint());
        rows.clear("a");
        rows.clear("b");
        let ids: Vec<&str> = rows.listed().iter().map(|agent| agent.id.as_str()).collect();
        assert_eq!(ids, ["b"]);
    }

    #[test]
    fn the_status_names_tokens_and_their_direction() {
        let mut rows = AgentRows::default();
        let start = Instant::now();
        rows.refresh(&[task("a")], |_| None, start);
        rows.note_progress("a", Some("Reading the parser"), "", &serde_json::json!({"total_tokens": 1234}));
        let agent = &rows.listed()[0];
        assert_eq!(agent.description(), "Reading the parser");
        assert_eq!(agent.status(start + Duration::from_secs(75)), "1m 15s \u{b7} \u{2191} 1.2k tokens");
        rows.note_progress("a", None, "Read", &serde_json::json!({"total_tokens": 999}));
        assert_eq!(rows.listed()[0].status(start), "0s \u{b7} \u{2193} 999 tokens");
    }

    #[test]
    fn token_samples_keep_the_readings_and_the_launch_name_rides_along() {
        let mut rows = AgentRows::default();
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        rows.refresh(&[task("samples-a")], |_| None, t0);
        let agent = &mut rows.agents[0];
        agent.set_tokens(100, t0 + ms(1000));
        agent.set_tokens(250, t0 + ms(12_000));
        assert_eq!(agent.token_samples(t0 + ms(14_000)), [0, 100, 100, 250]);
        assert_eq!(agent.token_samples(t0 + ms(15_400)), [0, 100, 100, 250]);
        assert_eq!(agent.token_samples(t0 + ms(18_000)), [0, 100, 100, 250, 250]);
        assert_eq!(agent.token_samples(t0 + ms(200_000)), [250; 16]);
        crate::teams::register_agent_name("samples-reviewer", "samples-a");
        let asked = rows.asked_rows(&[], std::time::SystemTime::now(), t0 + ms(14_000));
        assert_eq!(asked[0].name.as_deref(), Some("samples-reviewer"));
        assert_eq!(asked[0].samples, [0, 100, 100, 250]);
    }

    #[test]
    fn token_counts_carry_one_decimal() {
        assert_eq!(token_count(999), "999");
        assert_eq!(token_count(1000), "1.0k");
        assert_eq!(token_count(999_999), "1.0m");
        assert_eq!(token_count(12_345_678), "12.3m");
    }

    #[test]
    fn the_window_follows_the_selection() {
        assert_eq!(window(0, 3), (0, 3, 0, 0));
        assert_eq!(window(0, 8), (0, 5, 0, 3));
        assert_eq!(window(6, 8), (2, 7, 2, 1));
        assert_eq!(window(7, 8), (3, 8, 3, 0));
    }

    #[tokio::test]
    async fn a_status_line_answer_replaces_its_row_and_an_empty_one_hides_it() {
        let cwd = crate::platform::canonicalize(&std::env::temp_dir()).unwrap().join(format!("agent-rows-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        let (mut app, _events) = crate::tui::App::for_test(&cwd);
        app.teams.agents.refresh(&[task("a1"), task("a2")], |_| None, Instant::now());
        let answer = BTreeMap::from([
            ("a1".to_string(), "\u{1b}[31mbuilding\u{1b}[0m 3/5".to_string()),
            ("a2".to_string(), String::new()),
            ("zz".to_string(), "stray".to_string()),
        ]);
        app.teams.agents.decorate(&["a1".to_string(), "a2".to_string()], answer);
        assert_eq!(app.teams.agents.decoration("zz"), None);
        assert!(app.teams.agents.hidden("a2"));
        let lines = crate::tui::teams_view::tree_lines(&app, 80);
        let texts: Vec<String> = lines.iter().map(|line| line.to_string()).collect();
        let row = texts.iter().position(|text| text.contains("building")).expect("the answered row");
        assert_eq!(texts[row].trim_end(), "  \u{25ef} building 3/5");
        assert!(!texts.iter().any(|text| text.contains("a2 work") || text.contains("a1 work")), "{texts:?}");
        let coloured = lines[row].spans.iter().find(|span| span.content == "building").expect("the coloured run");
        assert!(coloured.style.fg.is_some() && coloured.style.add_modifier.contains(ratatui::style::Modifier::DIM));
        let plain = lines[row].spans.iter().find(|span| span.content == " 3/5").expect("the plain run");
        assert_eq!(plain.style.fg, app.theme.dim_style().fg);
        let _ = std::fs::remove_dir_all(&cwd);
        std::mem::forget(app);
    }
}
