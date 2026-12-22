use crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::{json, Value};
use tokio::task::JoinHandle;

use super::{App, UiItem};

const TOOL_USE_INTERRUPT: &str = "[Request interrupted by user for tool use]";

const CUT_BY_HANDOFF: &str = "This call was stopped before it finished: the session was being moved to the background. That was refused, so the conversation continues here; the call may have partly run, and its effects, if any, are unknown.";

pub(super) struct Pending {
    args: String,
    intent: String,
    stage: Stage,
    opens_agents: bool,
    cut_response: Option<CutResponse>,
}

impl Pending {
    pub(super) fn for_left_arrow(cut_response: Option<CutResponse>) -> Self {
        Self { args: String::new(), intent: String::new(), stage: Stage::Settling, opens_agents: true, cut_response }
    }
}

enum Stage {
    Settling,
    Confirm { summary: String, sel: usize },
    Preflight(JoinHandle<Result<(), String>>),
    Dispatch(JoinHandle<Result<crate::bg::Backgrounded, crate::bg::HandoffError>>, Cut),
}

#[derive(Default)]
struct Cut {
    mid_turn: bool,
    messaging_paused: bool,
    cron: Option<crate::tools::cron::Job>,
    carried: Vec<String>,
    handoff: Option<String>,
    peer_turn: Option<String>,
    commands_left: bool,
    cancelled: bool,
    carried_agents: Vec<Value>,
    ends_on_quit: bool,
}

enum Ready {
    Again,
    Refused(String),
    Go(bool),
}

pub(super) enum Left {
    Handle(String, Vec<String>),
    Unconfirmed { message: String, carried: usize, undelivered: Vec<String> },
    Agents { undelivered: Vec<String> },
}

impl Left {
    pub(super) fn print(&self) {
        let undelivered = match self {
            Left::Handle(short, undelivered) => {
                crate::bg::print_background_handle(short);
                undelivered
            }
            Left::Agents { undelivered } => undelivered,
            Left::Unconfirmed { message, carried, undelivered } => {
                eprintln!("{message}");
                if *carried > 0 {
                    eprintln!(
                        "{} went with the conversation: the background session delivers {} if it starts; otherwise resuming this conversation does.",
                        plural(*carried, "peer message"),
                        if *carried == 1 { "it" } else { "them" },
                    );
                }
                undelivered
            }
        };
        // Input that could follow neither session is shown, so nothing is
        // lost silently.
        if !undelivered.is_empty() {
            eprintln!(
                "{} sent while backgrounding did not reach the background session:",
                if undelivered.len() == 1 { "1 message".to_string() } else { format!("{} messages", undelivered.len()) }
            );
            for text in undelivered {
                eprintln!("  {}", crate::peer::printable(&text).replace('\n', "\n  "));
            }
        }
    }
}

pub(super) fn agent_view_disabled() -> bool {
    if crate::env_registry::env_bool("CLAUDE_CODE_DISABLE_AGENT_VIEW") {
        return true;
    }
    crate::config::settings_sources()
        .iter()
        .rev()
        .find_map(|(_, value)| value.get("disableAgentView").cloned())
        .and_then(|value| value.as_bool())
        == Some(true)
}

pub(super) fn background_session() -> bool {
    crate::runtime_env::var("CLAUDE_CODE_SESSION_KIND").as_deref() == Ok("bg")
}

pub(super) enum LeftClass {
    Detach,
    Fork(LeftTiming),
    Refused(&'static str),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum LeftTiming {
    Idle,
    Defer,
    Abort,
}

pub(super) struct LeftTurn {
    pub is_loading: bool,
    pub between_calls: bool,
    pub is_remote: bool,
    pub persistence_disabled: bool,
    pub is_external_loading: bool,
}

pub(super) fn classify_left_turn(turn: LeftTurn) -> LeftClass {
    if background_session() {
        return LeftClass::Detach;
    }
    if agent_view_disabled() {
        return LeftClass::Refused("fleet-disabled");
    }
    if turn.is_remote {
        return LeftClass::Refused("remote");
    }
    if turn.persistence_disabled {
        return LeftClass::Refused("persistence");
    }
    if turn.is_external_loading {
        return LeftClass::Refused("loading");
    }
    LeftClass::Fork(match (turn.is_loading, turn.between_calls) {
        (false, _) => LeftTiming::Idle,
        (true, true) => LeftTiming::Defer,
        (true, false) => LeftTiming::Abort,
    })
}

pub(super) fn log_left_blocked(reason: &str, in_flight: &[crate::tools::TaskInfo]) {
    let mut kinds: Vec<&str> = in_flight.iter().map(|task| task.task_type.as_str()).collect();
    kinds.sort_unstable();
    kinds.dedup();
    crate::skills::debug_log_line(&format!(
        "tengu_left_arrow_blocked reason={reason} inflight_count={} inflight_kinds={}",
        in_flight.len(),
        kinds.join(",")
    ));
}

pub(super) fn log_left_open(timing: LeftTiming, was_empty: bool) {
    let via = match timing {
        LeftTiming::Idle => "idle-fork",
        LeftTiming::Defer => "defer-then-fork",
        LeftTiming::Abort => "abort-then-fork",
    };
    crate::skills::debug_log_line(&format!("tengu_open_agents_via_left via={via} was_empty={was_empty}"));
}

pub(super) const LEFT_REPEAT_GAP: std::time::Duration = std::time::Duration::from_millis(150);

pub(super) const LEFT_ABSORB_GAP: std::time::Duration = std::time::Duration::from_millis(1000);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum LeftPress {
    Fire,
    Absorb,
    Reject,
}

#[derive(Default)]
pub(super) struct LeftCadence {
    absorb_anchor: Option<std::time::Instant>,
    last_qualified: Option<std::time::Instant>,
    absorb_logged: bool,
}

impl LeftCadence {
    pub(super) fn press(&mut self, now: std::time::Instant, solo: bool) -> LeftPress {
        if !solo {
            // `El().claim("left_arrow_not_solo_reject")`: logged once.
            static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
            if !LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                crate::skills::debug_log_line("tengu_left_arrow_blocked reason=not-solo");
            }
            return LeftPress::Reject;
        }
        let within = |at: Option<std::time::Instant>, gap| at.is_some_and(|at| now.saturating_duration_since(at) < gap);
        let repeat = within(self.last_qualified, LEFT_REPEAT_GAP);
        if !repeat && !within(self.absorb_anchor, LEFT_ABSORB_GAP) {
            self.absorb_anchor = Some(now);
            self.last_qualified = Some(now);
            self.absorb_logged = false;
            return LeftPress::Fire;
        }
        if repeat {
            self.absorb_anchor = Some(now);
        }
        self.last_qualified = Some(now);
        if let Some(anchor) = self.absorb_anchor.filter(|anchor| *anchor != now && !self.absorb_logged) {
            self.absorb_logged = true;
            let ms = now.saturating_duration_since(anchor).as_millis();
            crate::skills::debug_log_line(&format!("tengu_left_arrow_blocked reason=absorb ms_since_press={ms}"));
            crate::skills::debug_log_line(&format!(
                "leftArrowGesture: human-cadence press absorbed, too soon after the last \u{2190} that fired (ms_since_press={ms})"
            ));
        }
        LeftPress::Absorb
    }
}

pub(super) const LEFT_DEFER_CAP: std::time::Duration = std::time::Duration::from_millis(10_000);

pub(super) const LEFT_DEFER_NOTICE: &str = "Backgrounding after the current tool finishes\u{2026}";

pub(super) const LEFT_PERSISTENCE_BLOCK: &str = "Cannot open agents \u{2014} this session isn't being saved, so it can't move to the background.";

pub(super) const LEFT_PROJECT_CONFIG_ROOT_BLOCK: &str = "Can't move this session to the background. It was started with --project-config-root. A background copy would not get that flag, so it would run the hooks and settings in the working folder. Keep working in this session.";

pub(super) fn left_skip_ahead_refusal(abandoned: usize) -> String {
    format!(
        "Still backgrounding after the current tool \u{2014} {} would be abandoned by skipping ahead.",
        plural(abandoned, "background task")
    )
}

pub(super) const LEFT_CANCELLED_DRAFT: &str = "Backgrounding cancelled \u{2014} you have unsent text in the input. Send it or clear it, then press \u{2190} again.";

pub(super) const LEFT_REFUSED_ASK: &str = "Still backgrounding after the current tool \u{2014} a question is waiting for your answer.";

pub(super) const LEFT_TURN_STOPPED: &str = "Backgrounding cancelled \u{2014} the turn was stopped.";

pub(super) const LEFT_DRAFT_BLOCK: &str = "Cannot open agents \u{2014} you have unsent text in the input. Send it or clear it first (double-tap esc clears).";

pub(super) struct LeftDefer {
    pub(super) armed_at: std::time::Instant,
    pub(super) cap_fired: bool,
    pub(super) confirmed_interstitial: bool,
    absorb_anchor: std::time::Instant,
    last_press: std::time::Instant,
}

impl LeftDefer {
    pub(super) fn armed(confirmed_interstitial: bool) -> Self {
        let now = std::time::Instant::now();
        Self { armed_at: now, cap_fired: false, confirmed_interstitial, absorb_anchor: now, last_press: now }
    }

    pub(super) fn second_press(&mut self, now: std::time::Instant) -> bool {
        let since_anchor = now.saturating_duration_since(self.absorb_anchor);
        let repeat = now.saturating_duration_since(self.last_press) < LEFT_REPEAT_GAP;
        if repeat {
            self.absorb_anchor = now;
        }
        self.last_press = now;
        if since_anchor < LEFT_ABSORB_GAP || repeat {
            return false;
        }
        self.absorb_anchor = now;
        true
    }
}

fn left_cancelled(reason: &str, tail: &str) -> String {
    format!("Backgrounding cancelled \u{2014} {reason}. {tail}")
}

pub(super) fn left_after_loop_refusal(queued: usize, has_draft: bool, abandoned: usize, confirmed_interstitial: bool) -> Option<String> {
    if queued > 0 {
        return Some(left_cancelled(&format!("{} would be lost", plural_queued(queued)), "Press \u{2190} again once the queue clears."));
    }
    if has_draft {
        return Some(LEFT_CANCELLED_DRAFT.to_string());
    }
    if !confirmed_interstitial && abandoned > 0 {
        return Some(left_cancelled(&format!("{} would be abandoned", plural(abandoned, "background task")), "Press \u{2190} again to confirm."));
    }
    None
}

fn plural_queued(count: usize) -> String {
    format!("{count} queued {}", if count == 1 { "command" } else { "commands" })
}

pub(super) struct Handoff {
    path: std::path::PathBuf,
    adopt: Option<Value>,
    receiving_session_id: Option<String>,
}

pub(super) fn capture_handoff(rt: &crate::tools::Runtime) -> anyhow::Result<Option<Handoff>> {
    if !background_session() {
        return Ok(None);
    }
    let Some(dir) = crate::runtime_env::var_os("CLAUDE_JOB_DIR") else { return Ok(None) };
    capture_handoff_path(std::path::PathBuf::from(dir).join("adopt.json"), || rt.current_conversation_id()).map(Some)
}

const ADOPT_STALE_MS: i64 = 120_000;

const ADOPT_MAX_BYTES: u64 = 16 * 1024 * 1024;

fn capture_handoff_path(path: std::path::PathBuf, identity: impl FnOnce() -> anyhow::Result<String>) -> anyhow::Result<Handoff> {
    let adopt = read_adopt(&path).filter(|adopt| adopt_fresh(adopt, crate::transcript::now_millis() as i64));
    let needs_identity = adopt.as_ref().is_some_and(|value| {
        ["shells", "agents", "endedAgents", "workflows"].iter()
            .any(|key| value.get(*key).and_then(Value::as_array).is_some_and(|entries| !entries.is_empty()))
    });
    let receiving_session_id = if needs_identity { Some(identity()?) } else { None };
    Ok(Handoff { path, adopt, receiving_session_id })
}

fn read_adopt(path: &std::path::Path) -> Option<Value> {
    use std::io::Read;
    let mut text = String::new();
    std::fs::File::open(path).ok()?.take(ADOPT_MAX_BYTES + 1).read_to_string(&mut text).ok()?;
    if text.len() as u64 > ADOPT_MAX_BYTES {
        crate::skills::debug_log_at("WARN", "[adopt] carrier not read: too_large");
        return None;
    }
    serde_json::from_str::<Value>(&text).ok()
}

fn adopt_fresh(adopt: &Value, now_ms: i64) -> bool {
    let Some(written) = adopt.get("writtenAtMs").and_then(Value::as_f64) else {
        crate::skills::debug_log_at("WARN", "[adopt] schema rejected: writtenAtMs is not a number");
        return false;
    };
    let age = now_ms - written as i64;
    if adopt.get("origin").and_then(Value::as_str) != Some("exit") && age > ADOPT_STALE_MS {
        crate::skills::debug_log_at("WARN", &format!("[adopt] stale (age {age}ms)"));
        return false;
    }
    true
}

pub(super) struct CutResponse {
    partial: String,
    boundary_uuid: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct AdoptedPrefill {
    text: String,
    boundary_uuid: Option<String>,
}

const PREFILL_BOUNDARY_MAX: usize = 256;

impl AdoptedPrefill {
    fn for_handoff(cut: &CutResponse, bridge_up: bool) -> Option<Self> {
        if bridge_up {
            return None;
        }
        crate::session::handoff_prefill_text(&cut.partial).map(|text| Self { text, boundary_uuid: cut.boundary_uuid.clone() })
    }

    fn to_json(&self) -> Value {
        let mut prefill = json!({ "text": self.text });
        if let Some(boundary) = &self.boundary_uuid {
            prefill["boundaryUuid"] = json!(boundary);
        }
        prefill
    }

    fn from_adopt(adopt: &Value) -> Option<Self> {
        let prefill = adopt.get("prefill")?;
        let text = prefill.get("text")?.as_str()?.to_string();
        let boundary_uuid = match prefill.get("boundaryUuid") {
            None => None,
            Some(Value::String(uuid)) if uuid.encode_utf16().count() <= PREFILL_BOUNDARY_MAX => Some(uuid.clone()),
            Some(_) => return None,
        };
        Some(Self { text, boundary_uuid })
    }
}

fn adopt_with_prefill(adopt: Option<Value>, prefill: Option<&AdoptedPrefill>, written_at_ms: u64) -> Option<Value> {
    let Some(prefill) = prefill else { return adopt };
    let mut adopt = adopt.unwrap_or_else(|| json!({ "writtenAtMs": written_at_ms, "shells": [], "cron": [] }));
    adopt["prefill"] = prefill.to_json();
    Some(adopt)
}

enum PrefillReplay {
    Nothing,
    Mismatch { fork: Option<String> },
    Hint(crate::session::InterruptedResponseHint),
}

fn prefill_replay(rows: &[Value], prefill: &AdoptedPrefill) -> PrefillReplay {
    if !crate::session::replay_has_prompt(&crate::session::strip_aborted_tail(rows)) || prefill.text.is_empty() {
        return PrefillReplay::Nothing;
    }
    let fork = crate::session::interrupted_response_boundary(rows);
    if prefill.boundary_uuid.as_ref().is_some_and(|press| Some(press) != fork.as_ref()) {
        return PrefillReplay::Mismatch { fork };
    }
    PrefillReplay::Hint(crate::session::interrupted_response_hint(&prefill.text))
}

pub(super) fn reply_on_resume_wanted(flag: bool, records: &[Value]) -> bool {
    if !flag || !crate::session::needs_no_response(records) {
        return false;
    }
    if crate::session::replay_held_by_cancel(records) {
        crate::skills::debug_log_line("reply_on_resume_held_cancel");
        return false;
    }
    true
}

use crate::util::counted_s as plural;

impl App {
    pub(super) fn background_command(&mut self, raw: &str, name: &str, args: &str) {
        if agent_view_disabled() {
            self.unknown_command(raw, name.trim_start_matches('/'), args);
            return;
        }
        // The echo names the command, whichever spelling was typed.
        if let Some(UiItem::User(echo)) = self.items.last_mut() {
            if echo.trim() == raw.trim() {
                **echo = if args.is_empty() { "/background".to_string() } else { format!("/background {args}") };
            }
        }
        if self.background.is_some() {
            return;
        }
        // Inside a background session the command leaves it running and
        // detaches the attached terminal.
        if background_session() {
            use std::io::Write;
            let mut out = std::io::stdout();
            let _ = out.write_all(b"\x1b_cc-daemon-detach\x1b\\");
            let _ = out.flush();
            crate::bg_rv::note_detached();
            return;
        }
        if let Some(reason) = crate::bg::environment_credential_refusal() {
            self.background_refused(args, &format!("Couldn't start a background session: {reason}."));
            return;
        }
        if !self.rt.session_persistence {
            self.background_refused(args, "Cannot background \u{2014} session persistence is disabled, so the forked job would have nothing to resume.");
            return;
        }
        let Some(intent) = self.background_intent(args) else {
            self.background_refused(args, "Nothing to background yet \u{2014} send a message first.");
            return;
        };
        let queued = self.context_queue.len();
        if queued > 0 {
            self.background_refused(args, &queued_refusal(queued));
            return;
        }
        self.background = Some(Pending { args: args.to_string(), intent, stage: Stage::Settling, opens_agents: false, cut_response: None });
        self.repin();
    }

    pub(super) fn background_intent(&self, args: &str) -> Option<String> {
        if !args.trim().is_empty() {
            return Some(args.trim().to_string());
        }
        let recorded = self.rt.session.lock().ok().and_then(|guard| {
            guard.as_ref().and_then(|session| session.last_prompt().map(str::to_string))
        });
        recorded.or_else(|| {
            self.items.iter().rev().find_map(|item| match item {
                UiItem::User(text) if !text.starts_with('/') && !text.trim().is_empty() => Some(text.to_string()),
                _ => None,
            })
        })
    }

    fn background_refused(&mut self, args: &str, message: &str) {
        let mut written = 0;
        let error = match self.rt.session.lock() {
            Ok(mut guard) => match guard.as_mut() {
                Some(session) => session.record_interactive_ui_command("background", args, Ok(message), &mut written)
                    .err().map(|error| error.to_string()),
                None if self.rt.session_persistence => Some("no session transcript".to_string()),
                None => None,
            },
            Err(error) => Some(error.to_string()),
        };
        if let Some(error) = error {
            self.push_notice(format!("Could not record /background after {written} rows: {error}"));
        }
        self.items.push(UiItem::CommandResult(message.to_string()));
        self.repin();
    }

    fn background_stops(&self) -> Option<String> {
        let tasks = self.rt.running_tasks();
        let count = |kind: &str| tasks.iter()
            .filter(|task| task.task_type == kind && !self.rt.observers.is_observer_agent(Some(&task.task_id)))
            .count();
        let carried = crate::tools::task::adoptable_agents(&self.rt).len();
        let mut agents = count("local_agent").saturating_sub(carried);
        if agents == 0 && self.fork.is_some() {
            agents = 1;
        }
        // Monitors are listed as `local_bash` tasks but are not shells.
        let monitors = count("local_bash").saturating_sub(crate::tools::bash::background_shell_count()) + count("monitor_ws");
        let parts: Vec<String> = [
            (crate::tools::bash::uncarried_shell_count(), "shell"),
            (agents, "agent"),
            (count("local_workflow").saturating_sub(crate::workflow::carry::adoptable(&self.rt).len()), "workflow"),
            (monitors, "monitor"),
        ]
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, word)| plural(count, word))
        .collect();
        (!parts.is_empty()).then(|| parts.join(", "))
    }

    pub(super) async fn drive_background(&mut self) {
        let Some(mut pending) = self.background.take() else { return };
        let stage = std::mem::replace(&mut pending.stage, Stage::Settling);
        pending.stage = match stage {
            Stage::Settling if self.pending_prompt_hook.is_some() || self.pending_submission.is_some() => Stage::Settling,
            // A ← asked its own question (`left_arrow_confirm`) before the
            // fork started.
            Stage::Settling => match self.background_stops().filter(|_| !pending.opens_agents) {
                Some(summary) => Stage::Confirm { summary, sel: 0 },
                None => background_preflight(),
            },
            Stage::Preflight(handle) if !handle.is_finished() => Stage::Preflight(handle),
            Stage::Preflight(handle) => match handle.await {
                Ok(Ok(())) => match self.background_ready().await {
                    // A turn that finished since the last pass is reaped
                    // first, so its answer is kept rather than cut off.
                    Ready::Again => Stage::Preflight(tokio::spawn(async { Ok(()) })),
                    Ready::Refused(message) => return self.background_refused(&pending.args, &message),
                    Ready::Go(paused) => self.background_dispatch(&pending, paused).await,
                },
                Ok(Err(message)) => return self.background_refused(&pending.args, &message),
                Err(error) => return self.background_refused(&pending.args, &format!("Couldn't background \u{2014} {error}")),
            },
            Stage::Dispatch(handle, cut) if !handle.is_finished() => Stage::Dispatch(handle, cut),
            Stage::Dispatch(handle, cut) => {
                match handle.await {
                    Ok(Ok(done)) => {
                        let opens_agents = pending.opens_agents;
                        crate::bg::mark_session_parked(&done.short);
                        if opens_agents {
                            crate::fleetview::note_origin(crate::fleetview::Origin {
                                short: done.short.clone(),
                                fork_session_id: done.session_id.clone(),
                                ends_on_quit: cut.ends_on_quit && self.left_auto_open.is_none(),
                            });
                        }
                        self.background_left(&done.session_id, cut, |undelivered| {
                            if opens_agents {
                                Left::Agents { undelivered }
                            } else {
                                Left::Handle(done.short, undelivered)
                            }
                        })
                    }
                    Ok(Err(crate::bg::HandoffError::Unconfirmed { short, session_id, message })) => {
                        crate::bg::mark_session_parked(&short);
                        if pending.opens_agents {
                            crate::fleetview::note_origin(crate::fleetview::Origin {
                                short,
                                fork_session_id: session_id.clone(),
                                ends_on_quit: cut.ends_on_quit && self.left_auto_open.is_none(),
                            });
                        }
                        let carried = cut.carried.len();
                        self.background_left(&session_id, cut, |undelivered| Left::Unconfirmed { message, carried, undelivered })
                    }
                    // A refusal proves no background session will ever take
                    // the conversation: the cut turn may carry on here.
                    Ok(Err(crate::bg::HandoffError::Refused(message))) => self.background_failed(&pending.args, &message, cut, true),
                    // The dispatch task itself failed: whether a background
                    // session started is unknown, so nothing carries on.
                    Err(error) => self.background_failed(&pending.args, &format!("Couldn't background \u{2014} {error}"), cut, false),
                }
                return;
            }
            stage => stage,
        };
        if let Stage::Dispatch(..) = pending.stage {
            self.repin();
        }
        self.background = Some(pending);
    }

    async fn background_ready(&mut self) -> Ready {
        if self.agent.as_ref().is_some_and(|turn| turn.is_finished()) {
            return Ready::Again;
        }
        if let Some(job) = &self.cron_running {
            if !matches!(crate::tools::cron::durable_available(&self.rt), Ok(true)) || job.project != self.rt.cron_project {
                return Ready::Refused(
                    "Cannot background \u{2014} the scheduled task running now can't move to the background session.".to_string(),
                );
            }
        }
        let pausing = crate::peer::pause_messaging();
        let paused = pausing.is_some();
        if let Some(pausing) = pausing {
            // The open connections are answered while they drain, so the
            // messages they carry are accepted here, not left waiting.
            while !pausing.is_finished() {
                let accepted = self.accept_inbound();
                self.context_queue.extend(accepted.into_iter().map(super::QueuedInput::Peer));
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            pausing.finish().await;
        }
        let accepted = self.accept_inbound();
        self.context_queue.extend(accepted.into_iter().map(super::QueuedInput::Peer));
        let typed = self.context_queue.iter().filter(|queued| matches!(queued, super::QueuedInput::Local(..))).count();
        if typed > 0 {
            let mut message = queued_refusal(typed);
            if let Some(note) = restore_messaging(paused) {
                message.push(' ');
                message.push_str(&note);
            }
            return Ready::Refused(message);
        }
        if self.agent.as_ref().is_some_and(|turn| turn.is_finished()) {
            if let Some(note) = restore_messaging(paused) {
                self.push_notice(note);
            }
            return Ready::Again;
        }
        Ready::Go(paused)
    }

    pub(super) fn accept_inbound(&mut self) -> Vec<crate::peer::PeerMessage> {
        let rt = self.rt.clone();
        crate::peer::take_inbound(|message| crate::peer::accept(&rt, message))
    }

    async fn background_dispatch(&mut self, pending: &Pending, messaging_paused: bool) -> Stage {
        let mut cut = Cut { messaging_paused, ..Cut::default() };
        if pending.opens_agents && crate::flags::on("tengu_left_arrow_carries_queued") {
            self.cut_shell_command();
        }
        if let Some(handle) = self.agent.take() {
            self.source_turn_session = None;
            self.completed_source_reply = None;
            cut.mid_turn = true;
            // Dropping the turn ends its request and kills a running
            // command's process tree, its group and the processes it marked;
            // nothing more is recorded for it.
            let dropped = crate::tools::bash::begin_cut();
            let owner = self.agent_safety_owner;
            handle.abort();
            let cancelled = matches!(handle.await, Err(error) if error.is_cancelled());
            cut.cancelled = cancelled;
            self.clear_permissions();
            // A scheduled run's claim stays this session's until the
            // background session takes it or a refusal releases it.
            cut.cron = self.cron_running.take();
            // A safety decision the turn was waiting on (a permission
            // prompt, a hook, the classifier) was left open by the cut and
            // its marker would keep the background session from loading the
            // conversation. The turn was cancelled at that wait and nothing
            // ran for it, so it is settled here; one left by a turn that
            // panicked or returned meanwhile is not, and blocks the move.
            let settled = crate::session::settle_abandoned_safety_decisions(owner, cancelled);
            // The background session runs the cut turn again: a command of
            // it that cannot be shown stopped would run twice.
            let left = crate::tools::bash::settle_cut_commands(dropped, std::time::Duration::from_secs(2)).await;
            if left > 0 {
                cut.commands_left = true;
                return refused_dispatch(
                    cut,
                    "Cannot background \u{2014} a command from the interrupted turn is still running and couldn't be stopped.".to_string(),
                );
            }
            if let Err(error) = settled {
                return refused_dispatch(
                    cut,
                    format!("Couldn't background \u{2014} a safety decision the interrupted turn left open could not be settled ({error})."),
                );
            }
        }
        self.cancel_context();
        // Only messages this conversation owns can be offered: one still to
        // be claimed from an earlier handoff, or held only in memory, is
        // settled first; one another conversation owns is left to it.
        let rt = self.rt.clone();
        let mut notes = Vec::new();
        let offered = {
            let mut guard = match rt.session.lock() {
                Ok(guard) => guard,
                Err(_) => return refused_dispatch(cut, "Couldn't background \u{2014} the session transcript is unavailable.".to_string()),
            };
            let Some(session) = guard.as_mut() else {
                return refused_dispatch(cut, "Couldn't background \u{2014} no session transcript.".to_string());
            };
            // Any safety decision still open on the conversation (another
            // agent of this session waiting on a prompt, or one a failed
            // turn left unresolved) keeps it from being loaded elsewhere.
            if let Err(error) = crate::session::unresolved_safety(&session.path) {
                return refused_dispatch(
                    cut,
                    format!("Couldn't background \u{2014} a safety decision in this session is unresolved ({error}). Answer any pending permission prompt and try again."),
                );
            }
            let mut owned = Vec::new();
            let mut theirs = Vec::new();
            for queued in self.context_queue.iter_mut() {
                let super::QueuedInput::Peer(message) = queued else { continue };
                match take_peer(session, message) {
                    Ok(Taken::Ours) => owned.push(message.id.clone()),
                    Ok(Taken::Elsewhere(note)) => {
                        theirs.push(message.id.clone());
                        notes.extend(note);
                    }
                    Err(error) => {
                        return refused_dispatch(
                            cut,
                            format!("Couldn't background \u{2014} a queued message from another session could not be settled here ({error})."),
                        );
                    }
                }
            }
            self.context_queue.retain(|queued| !matches!(queued, super::QueuedInput::Peer(message) if theirs.contains(&message.id)));
            // Each is put on offer under this handoff: from here, whichever
            // of this conversation and the background session claims a
            // message first owns it.
            let handoff = uuid::Uuid::new_v4().to_string();
            cut.carried = owned;
            cut.handoff = Some(handoff.clone());
            for id in cut.carried.clone() {
                if let Err(error) = crate::session::offer_peer(&id, &handoff, &session.id) {
                    return refused_dispatch(
                        cut,
                        format!("Couldn't background \u{2014} a queued message from another session could not be offered ({error})."),
                    );
                }
            }
            // The peer turn the cut interrupted goes on offer the same way,
            // under its peer row's uuid, before anything is dispatched: the
            // background session answers it only if it claims it, and this
            // conversation (refused, unconfirmed, or resumed after a crash
            // before `continued-in`) only if it does, so exactly one does.
            // A turn this conversation does not own is not offered.
            if cut.mid_turn {
                if let Some(turn) = crate::session::cut_peer_turn(&session.transcript_rows()) {
                    let me = session.id.clone();
                    let fate = crate::session::settle_cut_peer_turn(&turn, &[me.as_str()], crate::session::peer_owner, |id, handoff| {
                        crate::session::claim_peer(id, handoff, &me)
                    });
                    if let (crate::session::PeerTurnFate::Ours, Some(id)) = (fate, turn.id) {
                        if let Err(error) = crate::session::offer_peer(&id, &handoff, &me) {
                            return refused_dispatch(
                                cut,
                                format!("Couldn't background \u{2014} the message from another session the turn was answering could not be handed over ({error})."),
                            );
                        }
                        cut.peer_turn = Some(id);
                    }
                }
            }
            handoff
        };
        for note in notes {
            self.push_notice(note);
        }
        let total = *self.rt.total_cost.lock().unwrap();
        let crons: Vec<Value> = self
            .rt
            .crons
            .lock()
            .unwrap()
            .iter()
            .map(|job| {
                json!({
                    "id": job.id,
                    "cron": job.cron,
                    "prompt": job.prompt,
                    "recurring": job.recurring,
                    "createdAt": job.created.format("%Y-%m-%dT%H:%M:%S").to_string(),
                    "nextRun": job.next_run.format("%Y-%m-%dT%H:%M:%S").to_string(),
                })
            })
            .collect();
        let handed: Vec<String> = cut.carried.iter().cloned().chain(cut.peer_turn.clone()).collect();
        if self.record_auto_resume_handoff(crate::auto_resume::Cancel::BackgroundHandoff, cut.mid_turn) {
            crate::auto_resume::handoff_done();
        }
        let saved = match self.rt.session.lock() {
            Ok(mut guard) => match guard.as_mut() {
                Some(session) => session
                    .record_handoff(crons, total, &handed, &offered)
                    .map(|()| (session.path.clone(), session.id.clone(), session.titles().shown().map(str::to_string)))
                    .map_err(|error| error.to_string()),
                None => Err("no session transcript".to_string()),
            },
            Err(error) => Err(error.to_string()),
        };
        let (transcript, source, name) = match saved {
            Ok(saved) => saved,
            Err(error) => return refused_dispatch(cut, format!("Couldn't background \u{2014} saving the conversation: {error}")),
        };
        let mut claims = Vec::new();
        if let Some(job) = &cut.cron {
            match crate::tools::cron::offer_handoff(&self.rt, job) {
                Ok(offer) => claims.push(offer),
                Err(error) => {
                    return refused_dispatch(
                        cut,
                        format!("Couldn't background \u{2014} the scheduled task it was running could not be handed over: {error}"),
                    );
                }
            }
        }
        let mut flag_args = Vec::new();
        if let Some(model) = self.model_choice.clone().filter(|model| !model.is_empty()) {
            flag_args.extend(["--model".to_string(), model]);
        }
        {
            let policy = self.rt.policy.lock().unwrap();
            flag_args.extend(["--permission-mode".to_string(), policy.mode.as_str().to_string()]);
            // Rules granted for this session only stay with it.
            for rule in policy.allow.iter().filter(|rule| rule.source == "session") {
                flag_args.extend(["--allowedTools".to_string(), rule.raw.clone()]);
            }
            for rule in policy.deny.iter().filter(|rule| rule.source == "session") {
                flag_args.extend(["--disallowedTools".to_string(), rule.raw.clone()]);
            }
        }
        flag_args.extend(self.background_flags.iter().cloned());
        let shells = crate::tools::bash::carried_shells();
        let agents = crate::tools::task::adoptable_agents(&self.rt);
        let workflows = crate::workflow::carry::adoptable(&self.rt);
        let ended = self.rt.session.lock().ok()
            .and_then(|guard| guard.as_ref().map(|session| session.transcript_rows()))
            .map(|rows| crate::tools::task::ended_agents(&self.rt, &source, &rows))
            .unwrap_or_default();
        let adopt = (!shells.is_empty() || !claims.is_empty() || !agents.is_empty() || !ended.is_empty() || !workflows.is_empty()).then(|| {
            json!({
                "writtenAtMs": crate::transcript::now_millis() as u64,
                "origin": "slash",
                "shells": shells,
                "cron": [],
                "workflows": workflows,
                "agents": agents,
                "endedAgents": ended,
                "sourceSessionId": source,
                // The scheduled task the cut turn was running, on offer.
                "claims": claims,
            })
        });
        // `checkpointAgents` stops each carried workflow as a pause does,
        // then the agents, each disowned with its transcript on disk,
        // before the fork is spawned.
        if !workflows.is_empty() {
            let ids: Vec<String> = workflows.iter().filter_map(|workflow| workflow.get("taskId").and_then(Value::as_str).map(str::to_string)).collect();
            crate::workflow::carry::checkpoint(&self.rt, &ids);
        }
        // Each carried agent stops here with its transcript on disk.
        if !agents.is_empty() {
            let ids: Vec<String> = agents.iter().filter_map(|agent| agent.get("agentId").and_then(Value::as_str).map(str::to_string)).collect();
            let rt = self.rt.clone();
            if let Err(error) = tokio::task::spawn_blocking(move || crate::tools::task::checkpoint_agents(&rt, &ids)).await {
                crate::skills::debug_log_at("WARN", &format!("[adopt] checkpoint flush: {error}"));
            }
            cut.carried_agents = agents;
        }
        let prefill = pending.cut_response.as_ref()
            .filter(|_| cut.mid_turn)
            .and_then(|response| AdoptedPrefill::for_handoff(response, crate::bridge::repl::connected()));
        let adopt = adopt_with_prefill(adopt, prefill.as_ref(), crate::transcript::now_millis() as u64);
        let (cols, rows) = crossterm::terminal::size().unwrap_or((80, 24));
        let source_reply = self.completed_source_reply.as_ref()
            .filter(|(session, _)| !cut.mid_turn && session == &source)
            .map(|(_, reply)| reply.clone());
        cut.ends_on_quit = pending.opens_agents
            && !self.items.iter().any(|item| matches!(item, super::UiItem::User(_) | super::UiItem::Assistant { .. }))
            && !self.rt.worktree_session().is_some_and(|worktree| !worktree.entered_existing)
            && self.rt.running_tasks().is_empty()
            && !crate::bridge::repl::connected()
            && !cut.mid_turn
            && adopt.is_none();
        let handoff = crate::bg::Handoff {
            source_session_id: source,
            transcript,
            cwd: self.cwd.clone(),
            prompt: (!pending.args.trim().is_empty()).then(|| pending.args.trim().to_string()),
            reply_on_resume: cut.mid_turn,
            source_reply,
            flag_args,
            intent: pending.intent.clone(),
            name,
            cols,
            rows,
            adopt,
            keep_parent: false,
            fork_boundary_at: None,
            resume_at_leaf: None,
            extra_env: Vec::new(),
        };
        Stage::Dispatch(tokio::task::spawn_blocking(move || crate::bg::background_session(&handoff)), cut)
    }

    fn background_left(&mut self, session_id: &str, cut: Cut, left: impl FnOnce(Vec<String>) -> Left) {
        crate::tools::artifact_watch::teardown_for_handoff();
        if let Ok(mut guard) = self.rt.session.lock() {
            if let Some(session) = guard.as_mut() {
                if let Err(error) = session.record_continued_in(session_id) {
                    crate::skills::debug_log_line(&format!("Could not record the background handoff: {error}"));
                }
            }
        }
        crate::tools::bash::stop_uncarried(&self.rt);
        // Commands other agents of this session still run end with it; only
        // now, once the conversation has gone (a refusal keeps them).
        crate::tools::bash::kill_foreground_commands();
        // The peer messages queued at the cut went with the conversation.
        // Nothing can have joined them since (messaging is paused and keys
        // wait), but whatever did is shown rather than dropped.
        let mut carried = cut.carried.len();
        let mut undelivered = Vec::new();
        for queued in self.context_queue.drain(..) {
            match queued {
                super::QueuedInput::Peer(_) if carried > 0 => carried -= 1,
                super::QueuedInput::Peer(message) => {
                    crate::peer::release_in_memory(&message.id);
                    undelivered.push(message.text);
                }
                super::QueuedInput::Local(text, ..) => undelivered.push(text),
                super::QueuedInput::CommandQuery { display, .. } => undelivered.push(display),
            }
        }
        // Messaging is paused, so nothing is waiting; were anything, its
        // sender is told it was not taken.
        drop(crate::peer::take_inbound(|_| crate::peer::Outcome::Refused("the session moved to the background".to_string())));
        self.streaming = false;
        self.backgrounded = Some(left(undelivered));
        self.quit = true;
    }

    pub(super) fn queue_pending_peers(&mut self) {
        let found = match self.rt.session.lock() {
            Ok(guard) => guard.as_ref().map(|session| (session.pending_peers(), session.id.clone())),
            Err(_) => None,
        };
        let Some((found, own)) = found else { return };
        let queued: std::collections::HashSet<String> = self
            .context_queue
            .iter()
            .filter_map(|queued| match queued {
                super::QueuedInput::Peer(message) => Some(message.id.clone()),
                super::QueuedInput::Local(..) | super::QueuedInput::CommandQuery { .. } => None,
            })
            .collect();
        let fresh: Vec<_> = found.pending.into_iter().filter(|peer| !queued.contains(&peer.id)).collect();
        if !fresh.is_empty() {
            self.context_queue.extend(
                fresh.into_iter().map(|peer| super::QueuedInput::Peer(crate::peer::PeerMessage::queued(peer, own.clone()))),
            );
            self.repin();
        }
        if !found.unsettled.is_empty() {
            self.push_notice(format!(
                "{} from other sessions could not be delivered: who holds {} could not be read. {} kept on disk and listed when you leave.",
                plural(found.unsettled.len(), "message"),
                if found.unsettled.len() == 1 { "it" } else { "them" },
                if found.unsettled.len() == 1 { "It is" } else { "They are" },
            ));
            if let Ok(mut unsettled) = UNSETTLED.lock() {
                unsettled.extend(found.unsettled.into_iter().map(|peer| (own.clone(), peer.text)));
            }
        }
        for warning in crate::session::owner_warnings() {
            self.push_notice(warning);
        }
    }

    pub(super) fn submit_peer(&mut self, mut message: crate::peer::PeerMessage) {
        let content = crate::peer::prompt(&message.text);
        if message.accepted_in.is_some() {
            let recorded = match self.rt.session.lock() {
                Ok(mut guard) => match guard.as_mut() {
                    Some(session) => match take_peer(session, &mut message) {
                        Ok(Taken::Ours) => session
                            .record_peer_delivery(&message.id, &content, message.from.as_deref(), message.msg_id.as_deref())
                            .map(|()| None)
                            .map_err(|error| {
                                session.settle_peer();
                                error.to_string()
                            }),
                        Ok(Taken::Elsewhere(note)) => Ok(Some(note)),
                        Err(error) => Err(error),
                    },
                    None => Err("this session has no transcript".to_string()),
                },
                Err(_) => Err("the session transcript is unavailable".to_string()),
            };
            match recorded {
                Ok(None) => {}
                Ok(Some(note)) => {
                    match note {
                        Some(note) => self.push_notice(note),
                        None => crate::skills::debug_log_line(&format!("Peer message {} belongs to another conversation, which delivers it", message.id)),
                    }
                    return;
                }
                Err(error) => {
                    self.push_notice(format!(
                        "A message from another session was not delivered here ({error}); it stays queued on disk and is delivered when this conversation resumes."
                    ));
                    return;
                }
            }
        } else {
            crate::peer::release_in_memory(&message.id);
        }
        for warning in crate::session::owner_warnings() {
            self.push_notice(warning);
        }
        // The turn's run records its first request durably before sending it
        // (`RunOptions::answers_peer`) whenever a transcript holds the peer
        // row a restart would read; `spawn_agent` takes the flag.
        self.answers_peer = self.rt.session_persistence;
        crate::peer::set_turn_starter(Some(message.hop.clone()));
        self.submit_blocks(
            crate::peer::printable(&message.text),
            vec![content],
            super::SubmissionOrigin::Peer { from: message.from, msg_id: message.msg_id },
            None,
        );
        self.answers_peer = false;
        if let Ok(mut guard) = self.rt.session.lock() {
            if let Some(session) = guard.as_mut() {
                session.settle_peer();
            }
        }
    }

    fn background_failed(&mut self, args: &str, message: &str, cut: Cut, refused: bool) {
        let mut message = message.to_string();
        let mut replay_peer = false;
        let mut resume = false;
        if cut.mid_turn {
            let peer_turn = self
                .rt
                .session
                .lock()
                .ok()
                .and_then(|guard| guard.as_ref().map(|session| session.transcript_rows()))
                .and_then(|rows| crate::session::cut_peer_turn(&rows))
                .map(|turn| {
                    let fate = settle_peer_turn(&self.rt, &turn);
                    (peer_turn_notice(&turn, &fate), turn)
                });
            replay_peer = matches!(peer_turn, Some((None, _)));
            let carry_ordinary = peer_turn.is_none() && refused && cut.cancelled && cut.cron.is_none() && !cut.commands_left;
            let carry_on = replay_peer || carry_ordinary;
            match self.close_cut_turn(carry_on) {
                Ok(unanswered) => resume = carry_on && unanswered,
                Err(error) => {
                    crate::skills::debug_log_line(&format!("Could not record the interrupted turn: {error}"));
                    match (&peer_turn, carry_on) {
                        (Some((_, turn)), true) => self.push_notice(format!(
                            "The message from another session the turn was answering{} could not be sent again here ({error}); nothing was sent for it. Decide what should be done about it:\n{}",
                            sender(turn),
                            crate::peer::printable(&turn.text)
                        )),
                        (None, true) => self.push_notice(format!(
                            "The interrupted turn could not be carried on here ({error}). Send your request again to continue it."
                        )),
                        _ => {}
                    }
                }
            }
            replay_peer &= resume;
            // Only the items this changes are marked, so the rest keep
            // their drawn rows.
            for index in 0..self.items.len() {
                if !matches!(&self.items[index], UiItem::Tool { done: false, .. } | UiItem::Assistant { streaming: true, .. }) {
                    continue;
                }
                match self.items.get_mut(index) {
                    Some(UiItem::Tool { done, .. }) => *done = true,
                    Some(UiItem::Assistant { streaming, .. }) => *streaming = false,
                    _ => {}
                }
            }
            super::frame_clock::changed();
            self.streaming = false;
            self.turn_started = None;
            self.active_assistant = None;
            match peer_turn {
                Some((Some(notice), _)) => self.push_notice(notice),
                Some(_) => {}
                None if carry_ordinary => {}
                None if cut.commands_left => self.push_notice(
                    "The interrupted turn was stopped, not carried on: a command it started may still be running, and carrying the turn on could run it twice. Send your request again once it has finished.".to_string(),
                ),
                None if cut.cron.is_none() && !refused => self.push_notice(
                    "The interrupted turn was stopped, not carried on: whether a background session took it is unknown (check /tasks). Send your request again if none did.".to_string(),
                ),
                None if cut.cron.is_none() => self.push_notice(
                    "The interrupted turn was stopped, not carried on. Send your request again to continue it.".to_string(),
                ),
                None => {}
            }
        }
        // `abandon`: the fork was refused, so the agents checkpointed for it
        // were not resumed anywhere.
        if refused {
            crate::tools::task::abandon_carried_agents(&self.rt, &cut.carried_agents);
        }
        if let Some(job) = &cut.cron {
            if let Err(error) = crate::tools::cron::abandon_handoff(&self.rt, job) {
                message.push_str(&format!(" The scheduled task {} could not be released: {error}", job.id));
            }
        }
        if let Some(note) = restore_messaging(cut.messaging_paused) {
            message.push(' ');
            message.push_str(&note);
        }
        // The offered messages stay on offer under this handoff: whichever
        // side claims one first owns it, so each is claimed here before it
        // is delivered (`take_peer`).
        if let Some(handoff) = &cut.handoff {
            for queued in self.context_queue.iter_mut() {
                if let super::QueuedInput::Peer(peer) = queued {
                    if cut.carried.contains(&peer.id) {
                        peer.handoff = Some(handoff.clone());
                    }
                }
            }
        }
        self.background_refused(args, &message);
        if resume {
            self.answers_peer = replay_peer && self.rt.session_persistence;
            self.begin_turn();
            self.spawn_agent(None);
        }
    }

    fn close_cut_turn(&mut self, carry_on: bool) -> anyhow::Result<bool> {
        let path = match self.rt.session.lock() {
            Ok(guard) => guard.as_ref().map(|session| session.path.clone()),
            Err(_) => None,
        };
        let Some(path) = path else {
            if carry_on {
                anyhow::bail!("this session keeps no transcript to carry the turn on from");
            }
            self.messages.push(crate::session::no_response_message());
            return Ok(false);
        };
        let loaded = crate::session::read_session(&path)?;
        let unanswered = unanswered_calls(&loaded.records);
        {
            let mut guard = self.rt.session.lock().map_err(|_| anyhow::anyhow!("session lock poisoned"))?;
            let session = guard.as_mut().ok_or_else(|| anyhow::anyhow!("no session transcript"))?;
            if !unanswered.is_empty() {
                let result = if carry_on { CUT_BY_HANDOFF } else { TOOL_USE_INTERRUPT };
                let mut content: Vec<Value> = unanswered
                    .iter()
                    .map(|id| json!({"type": "tool_result", "tool_use_id": id, "content": result, "is_error": true}))
                    .collect();
                if !carry_on {
                    content.push(json!({"type": "text", "text": TOOL_USE_INTERRUPT}));
                }
                session.record_tool_results_checked(content, None, None, None, false, None)?;
            }
        }
        let loaded = crate::session::read_session(&path)?;
        let waiting = crate::session::needs_no_response(&loaded.records);
        if !carry_on && waiting {
            let mut guard = self.rt.session.lock().map_err(|_| anyhow::anyhow!("session lock poisoned"))?;
            if let Some(session) = guard.as_mut() {
                session.record_no_response()?;
            }
        }
        self.messages = crate::session::read_session(&path)?.messages;
        Ok(waiting)
    }

    pub(super) fn background_active(&self) -> bool {
        self.background.as_ref().is_some_and(|pending| !matches!(pending.stage, Stage::Settling)) || self.backgrounded.is_some()
    }

    pub(super) fn background_lines(&self, width: usize) -> Option<Vec<Line<'static>>> {
        let accent = Style::default().fg(self.theme.suggestion);
        let dim = self.theme.dim_style();
        match self.background.as_ref().map(|pending| &pending.stage) {
            // A permission prompt the running turn raised comes first, in
            // both renderers; the question waits under it.
            Some(Stage::Confirm { .. }) if self.permission.is_some() => None,
            Some(Stage::Confirm { summary, sel }) => {
                let mut out = vec![
                    Line::from(Span::styled("\u{2500}".repeat(width.max(1)), accent)),
                    Line::from(vec![Span::raw("  "), Span::styled("Background this session?", accent.add_modifier(Modifier::BOLD))]),
                ];
                let subtitle = format!("{summary} running \u{2014} they will be stopped.");
                for row in crate::tui::panel::wrap_under(&subtitle, width.saturating_sub(4).max(1)) {
                    out.push(Line::from(vec![Span::raw("  "), Span::styled(row, dim)]));
                }
                out.push(Line::default());
                for (index, label) in ["Background anyway (tasks will be stopped)", "Stay"].iter().enumerate() {
                    let focused = index == *sel;
                    out.push(Line::from(vec![
                        Span::raw("  "),
                        Span::styled(if focused { "\u{276f}" } else { " " }, if focused { accent } else { Style::default() }),
                        Span::raw(" "),
                        Span::styled(format!("{}.", index + 1), dim),
                        Span::raw(" "),
                        Span::styled(label.to_string(), if focused { accent } else { Style::default() }),
                    ]));
                }
                out.push(Line::default());
                out.push(Line::from(vec![
                    Span::raw("  "),
                    Span::styled(crate::keybindings::confirm_guide(), dim.add_modifier(Modifier::ITALIC)),
                ]));
                Some(out)
            }
            Some(Stage::Preflight(_) | Stage::Dispatch(..)) => Some(backgrounding_lines(width, &self.theme)),
            _ if self.backgrounded.is_some() => Some(backgrounding_lines(width, &self.theme)),
            _ => None,
        }
    }

    pub(super) fn background_key(&mut self, key: KeyEvent) -> bool {
        if !self.background_active() {
            return false;
        }
        // Keys follow what is drawn: a permission prompt over the question
        // answers first.
        if self.permission.is_some() && self.background.as_ref().is_some_and(|pending| matches!(pending.stage, Stage::Confirm { .. })) {
            return false;
        }
        let Some(pending) = self.background.as_mut() else { return true };
        if let Stage::Confirm { sel, .. } = &mut pending.stage {
            match key.code {
                KeyCode::Up | KeyCode::Down | KeyCode::Tab | KeyCode::Char('k') | KeyCode::Char('j') => *sel = 1 - *sel,
                KeyCode::Char('1') => *sel = 0,
                KeyCode::Char('2') => *sel = 1,
                KeyCode::Esc => {
                    self.background = None;
                    self.repin();
                }
                KeyCode::Enter => {
                    if *sel == 0 {
                        pending.stage = background_preflight();
                    } else {
                        self.background = None;
                    }
                    self.repin();
                }
                _ => {}
            }
        }
        // While the handoff runs the prompt is gone; keys wait.
        true
    }

    pub(super) fn resume_handoff(&mut self, handoff: Option<Handoff>) -> Option<AdoptedPrefill> {
        self.queue_pending_peers();
        if !background_session() {
            return None;
        }
        let mut prefill = None;
        let mut crons: Vec<Value> = Vec::new();
        if let Some(tasks) = self.resumed_cron_carry.take() {
            crons = tasks;
        }
        if let Some(Handoff { path, adopt, receiving_session_id }) = handoff {
            if let Some(adopt) = adopt {
                prefill = AdoptedPrefill::from_adopt(&adopt);
                if let (Some(ended), Some(source), Some(target)) = (
                    adopt.get("endedAgents").and_then(Value::as_array),
                    adopt.get("sourceSessionId").and_then(Value::as_str),
                    receiving_session_id.as_deref(),
                ) {
                    for id in ended.iter().filter_map(Value::as_str) {
                        if let Err(error) = crate::tools::task::carry_ended_agent(&self.rt, source, target, id) {
                            crate::skills::debug_log_at("WARN", &format!("[adopt] ended agent {id}: {error}"));
                        }
                    }
                }
                if let (Some(agents), Some(receiving_session_id)) = (adopt.get("agents").and_then(Value::as_array), receiving_session_id.as_deref()) {
                    crate::tools::task::adopt_carried_agents(&self.rt, &self.tx, agents, receiving_session_id);
                }
                if let (Some(workflows), Some(receiving_session_id)) = (adopt.get("workflows").and_then(Value::as_array), receiving_session_id.as_deref()) {
                    crate::workflow::carry::adopt(&self.rt, workflows, receiving_session_id);
                }
                if let (Some(shells), Some(receiving_session_id)) = (adopt.get("shells").and_then(Value::as_array), receiving_session_id.as_deref()) {
                    crate::tools::bash::adopt_carried(&self.rt, &self.tx, shells, receiving_session_id);
                }
                if let Some(tasks) = adopt.get("cron").and_then(Value::as_array) {
                    crons.extend(tasks.iter().cloned());
                }
            }
            // Offers whose decision could not be recorded stay, so the next
            // start decides them again; everything else here is taken.
            let offers = kept_offers(&path);
            if offers.is_empty() {
                let _ = std::fs::remove_file(&path);
            } else if let Err(error) = write_adopt(&path, json!({"writtenAtMs": crate::transcript::now_millis() as u64, "origin": "kept", "claims": offers})) {
                crate::skills::debug_log_line(&format!("Could not confirm the adopt.json rewrite: {error}"));
            }
        }
        self.restore_crons(&crons);
        prefill
    }

    pub(super) fn left_cut_response(&self, timing: LeftTiming) -> Option<CutResponse> {
        if timing != LeftTiming::Abort {
            return None;
        }
        let streaming = self.active_assistant.and_then(|index| self.items.get(index)).and_then(|item| match item {
            UiItem::Assistant { text, streaming: true, .. } => Some(text.as_str()),
            _ => None,
        });
        let rows = self.rt.session.lock().ok()
            .and_then(|guard| guard.as_ref().map(|session| session.transcript_rows()))
            .unwrap_or_default();
        Some(CutResponse {
            partial: crate::session::interrupted_partial_text(&rows, streaming),
            boundary_uuid: crate::session::interrupted_response_boundary(&rows),
        })
    }

    pub(super) fn continue_interrupted_response(&mut self, prefill: Option<AdoptedPrefill>) {
        let Some(prefill) = prefill else { return };
        let rows = match self.rt.session.lock() {
            Ok(guard) => guard.as_ref().map(|session| session.transcript_rows()).unwrap_or_default(),
            Err(_) => return,
        };
        match prefill_replay(&rows, &prefill) {
            PrefillReplay::Nothing => {}
            PrefillReplay::Mismatch { fork } => {
                crate::skills::debug_log_line(&format!(
                    "tengu_prefill_boundary_mismatch prefill_chars={}",
                    prefill.text.encode_utf16().count()
                ));
                crate::skills::debug_log_line(&format!(
                    "[reply-on-resume] prefill boundary mismatch press={} fork={} \u{2014} dropping hint",
                    prefill.boundary_uuid.as_deref().unwrap_or("undefined"),
                    fork.as_deref().unwrap_or("undefined"),
                ));
            }
            PrefillReplay::Hint(hint) => {
                if let Ok(mut guard) = self.rt.session.lock() {
                    if let Some(session) = guard.as_mut() {
                        session.record_system(
                            vec![("subtype", json!("informational")), ("content", json!(hint.notice)), ("isMeta", json!(false))],
                            vec![("level", json!("notice"))],
                        );
                        session.record_harness_meta(&hint.reminder);
                    }
                }
                self.items.push(UiItem::SystemNotice(hint.notice));
                let mut reminder = crate::api::Message::user(hint.reminder);
                reminder.billing_origin = crate::api::BillingOrigin::Meta;
                self.messages.push(reminder);
                crate::skills::debug_log_line(&format!(
                    "[reply-on-resume] partial-hint {} chars",
                    prefill.text.encode_utf16().count()
                ));
            }
        }
    }

    fn restore_crons(&mut self, tasks: &[Value]) {
        use chrono::NaiveDateTime;
        let parse = |value: Option<&Value>| {
            value.and_then(Value::as_str).and_then(|text| NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S").ok())
        };
        let mut jobs = Vec::new();
        for task in tasks {
            let text = |key: &str| task.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
            let id = text("id");
            let (Some(created), Some(next_run)) = (parse(task.get("createdAt")), parse(task.get("nextRun"))) else { continue };
            if id.is_empty() || text("cron").is_empty() {
                continue;
            }
            jobs.push(crate::tools::cron::Job {
                id,
                cron: text("cron"),
                prompt: text("prompt"),
                recurring: task.get("recurring").and_then(Value::as_bool).unwrap_or(false),
                next_run,
                next_fire_at: 0,
                created,
                durable: false,
                project: self.rt.cron_project.clone(),
                state_fingerprint: String::new(),
                fingerprint: String::new(),
                untrusted: false,
            });
        }
        crate::tools::cron::restore_jobs(&self.rt, self.cron_source.as_deref(), jobs);
    }

    pub(super) fn keep_carried_work(&self) {
        if !background_session() || self.backgrounded.is_some() {
            return;
        }
        let Some(dir) = crate::runtime_env::var_os("CLAUDE_JOB_DIR").map(std::path::PathBuf::from) else { return };
        let path = dir.join("adopt.json");
        let crons: Vec<Value> = self
            .rt
            .crons
            .lock()
            .unwrap()
            .iter()
            .map(|job| {
                json!({
                    "id": job.id,
                    "cron": job.cron,
                    "prompt": job.prompt,
                    "recurring": job.recurring,
                    "createdAt": job.created.format("%Y-%m-%dT%H:%M:%S").to_string(),
                    "nextRun": job.next_run.format("%Y-%m-%dT%H:%M:%S").to_string(),
                })
            })
            .collect();
        let shells = crate::tools::bash::carried_shells();
        let offers = kept_offers(&path);
        if shells.is_empty() && crons.is_empty() && offers.is_empty() {
            let _ = std::fs::remove_file(&path);
            return;
        }
        let adopt = json!({
            "writtenAtMs": crate::transcript::now_millis() as u64,
            "origin": "exit",
            "shells": shells,
            "cron": crons,
            "workflows": [],
            "agents": [],
            "claims": offers,
        });
        if let Err(error) = write_adopt(&path, adopt) {
            crate::skills::debug_log_line(&format!("Could not write adopt.json: {error}"));
        }
    }

    pub(super) fn background_dispatching(&self) -> bool {
        self.backgrounded.is_some()
            || self.background.as_ref().is_some_and(|pending| matches!(pending.stage, Stage::Dispatch(..)))
    }

    pub(super) async fn close_messaging(&mut self) {
        let Some(pausing) = crate::peer::pause_messaging() else { return };
        while !pausing.is_finished() {
            let accepted = self.accept_inbound();
            self.context_queue.extend(accepted.into_iter().map(super::QueuedInput::Peer));
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        pausing.finish().await;
        let accepted = self.accept_inbound();
        self.context_queue.extend(accepted.into_iter().map(super::QueuedInput::Peer));
    }

    pub(super) fn print_queued_peers(&self) {
        let mut on_disk: Vec<(&str, usize)> = Vec::new();
        for queued in &self.context_queue {
            let super::QueuedInput::Peer(message) = queued else { continue };
            if let Some(owner) = message.accepted_in.as_deref() {
                match on_disk.iter_mut().find(|(known, _)| *known == owner) {
                    Some((_, count)) => *count += 1,
                    None => on_disk.push((owner, 1)),
                }
            }
        }
        for (owner, count) in on_disk {
            eprintln!(
                "{} from other sessions {} queued; resuming the conversation delivers {}: mikmik --resume {owner}",
                plural(count, "message"),
                if count == 1 { "is" } else { "are" },
                if count == 1 { "it" } else { "them" },
            );
        }
        for warning in crate::session::owner_warnings() {
            eprintln!("{warning}");
        }
        let unsettled = UNSETTLED.lock().map(|unsettled| unsettled.clone()).unwrap_or_default();
        if !unsettled.is_empty() {
            eprintln!(
                "{} from other sessions {} kept on disk but not delivered: who holds {} could not be read.",
                plural(unsettled.len(), "message"),
                if unsettled.len() == 1 { "is" } else { "are" },
                if unsettled.len() == 1 { "it" } else { "them" },
            );
            for (conversation, text) in unsettled {
                eprintln!("  [{conversation}] {}", crate::peer::printable(&text).replace('\n', "\n  "));
            }
        }
    }
}

static UNSETTLED: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());

fn refused_dispatch(cut: Cut, message: String) -> Stage {
    Stage::Dispatch(tokio::spawn(async move { Err(crate::bg::HandoffError::Refused(message)) }), cut)
}

enum Taken {
    Ours,
    Elsewhere(Option<String>),
}

fn take_peer(session: &mut crate::session::Session, message: &mut crate::peer::PeerMessage) -> Result<Taken, String> {
    let own = session.id.clone();
    let Some(owner) = message.accepted_in.clone() else {
        let peer = crate::session::QueuedPeer {
            id: message.id.clone(),
            text: message.text.clone(),
            from: message.from.clone(),
            msg_id: message.msg_id.clone(),
        };
        return match session.record_peer_accepted(&peer, None) {
            Ok(true) => {
                crate::peer::release_in_memory(&message.id);
                message.accepted_in = Some(own);
                Ok(Taken::Ours)
            }
            Ok(false) => Err("its record could not be made durable".to_string()),
            Err(error) => Err(error.to_string()),
        };
    };
    if let Some(handoff) = message.handoff.clone() {
        match crate::session::claim_peer(&message.id, &handoff, &owner) {
            Ok(Some(winner)) if winner != owner => return Ok(Taken::Elsewhere(None)),
            Ok(_) => message.handoff = None,
            Err(error) => return Err(error.to_string()),
        }
    }
    if owner == own {
        return Ok(Taken::Ours);
    }
    Ok(Taken::Elsewhere(Some(format!(
        "A queued message from another session stays with the conversation that accepted it; resuming it delivers the message: mikmik --resume {owner}"
    ))))
}

fn restore_messaging(paused: bool) -> Option<String> {
    if !paused {
        return None;
    }
    crate::peer::resume_messaging().err().map(|error| {
        format!("Session messaging could not be restarted ({error}); other sessions can't reach this one.")
    })
}

pub(super) struct ClaimAdoption {
    pub(super) job: Option<crate::tools::cron::Job>,
    pub(super) replay: bool,
    pub(super) notices: Vec<String>,
}

pub(super) fn adopt_cron_claims(rt: &crate::tools::Runtime, records: &[Value], replay_wanted: bool) -> ClaimAdoption {
    let mut adoption = ClaimAdoption { job: None, replay: true, notices: Vec::new() };
    if !background_session() {
        return adoption;
    }
    let dir = crate::runtime_env::var_os("CLAUDE_JOB_DIR").map(std::path::PathBuf::from);
    let claims = dir
        .as_ref()
        .and_then(|dir| std::fs::read_to_string(dir.join("adopt.json")).ok())
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|adopt| adopt.get("claims").and_then(Value::as_array).cloned())
        .unwrap_or_default();
    let offered = !claims.is_empty();
    let pending = crate::session::pending_scheduled_prompt(records);
    let prompt = pending.as_ref().map(|(prompt, _)| prompt.clone());
    let run = pending.as_ref().map(|(_, run)| run.clone());
    let task = match &run {
        Some(crate::session::ScheduledRun::Durable(task)) => Some(task.clone()),
        _ => None,
    };
    // A row that does not name its task (written before runs were told
    // apart) may be a durable task's run or a session cron job's: it is
    // never replayed, and no claim is taken for it.
    let unknown = matches!(run, Some(crate::session::ScheduledRun::Unknown));
    let durable_turn = matches!(run, Some(crate::session::ScheduledRun::Durable(_))) || unknown;
    // A turn already decided by an earlier start of this job: the decision
    // stands.
    let decided = if offered {
        None
    } else {
        dir.as_ref().and_then(|dir| scheduled_decision(dir)).filter(|decision| Some(&decision.prompt) == prompt.as_ref())
    };
    // A session cron job's turn has no claim and replays freely; a durable
    // task's needs its claim.
    let mut scheduled = offered || decided.is_some() || durable_turn;
    let mut owned: Option<crate::tools::cron::Job> = None;
    for claim in claims {
        let offer = match serde_json::from_value::<crate::tools::cron::Offer>(claim) {
            Ok(offer) => offer,
            Err(error) => {
                scheduled = true;
                adoption.notices.push(format!("A scheduled task handed to this session could not be read ({error}); it is not run again here."));
                continue;
            }
        };
        // Only the offer of the task the cut turn's row names is taken. Any
        // other is left untouched: its hand-over lapses and the task
        // surfaces as missed, for the user to run again.
        if owned.is_some() || !offer_fits(run.as_ref(), &offer.id) {
            adoption.notices.push(format!(
                "Scheduled task {} handed to this session is not the cut turn's own; it is not run here and will show as missed.",
                offer.id
            ));
            continue;
        }
        match crate::tools::cron::accept_handoff(rt, &offer) {
            Ok(job) => owned = Some(job),
            Err(reason) => adoption.notices.push(format!("{reason}; it is not run again here.")),
        }
    }
    if unknown && replay_wanted {
        adoption.notices.push(
            "A scheduled run recorded by an earlier version does not name its task, so it is not run again here; if it was a scheduled task's, the task shows as missed for you to run again.".to_string(),
        );
    }
    // The claim an earlier run of this job took (the decision names its
    // session; the job's earlier sessions and this one are its own) is
    // taken back before anything replays, for the task the turn's row
    // names only. A turn declined before stays declined.
    let declined_before = decided.as_ref().is_some_and(|decision| decision.claimed_by.is_none());
    if let (true, false, false, Some(task)) = (replay_wanted, offered, declined_before, task.as_deref()) {
        let mut earlier = crate::session::job_prior_sessions();
        earlier.extend(decided.as_ref().and_then(|decision| decision.claimed_by.clone()));
        match crate::tools::cron::reclaim_resumed(rt, &earlier, task) {
            Ok(Some(job)) => owned = Some(job),
            Ok(None) => adoption.notices.push(
                "The scheduled task this session was running was resolved elsewhere or released; it is not run again here.".to_string(),
            ),
            Err(error) => adoption.notices.push(format!(
                "The scheduled task this session was running could not be taken back ({error}); it is not run again here."
            )),
        }
    }
    if scheduled && owned.is_none() {
        adoption.replay = false;
    }
    if scheduled && replay_wanted {
        // Recorded before anything replays: a later start of the job must
        // find this decision, or it could replay the turn without a claim.
        let claimed_by = owned.as_ref().map(|_| rt.owner_session_id.as_str());
        let recorded = match (&dir, &prompt) {
            (Some(dir), Some(prompt)) => record_scheduled_decision(dir, prompt, claimed_by).map_err(|error| error.to_string()),
            _ => Err("this session has no job folder or scheduled prompt to tie it to".to_string()),
        };
        if let Err(error) = recorded {
            // Fail closed: nothing replays, and the offers stay where the
            // next start finds them and decides again.
            KEEP_OFFERS.store(true, std::sync::atomic::Ordering::SeqCst);
            adoption.replay = false;
            match owned.take() {
                Some(job) => {
                    let released = crate::tools::cron::abandon_handoff(rt, &job)
                        .err()
                        .map(|abandon| format!("; it could not be released either: {abandon}"))
                        .unwrap_or_default();
                    adoption.notices.push(format!(
                        "Scheduled task {} is not run again here: its claim could not be recorded ({error}){released}.",
                        job.id
                    ));
                }
                None => adoption.notices.push(format!(
                    "The decision not to run the scheduled task again could not be recorded ({error}); its hand-over is kept so a restart declines it too."
                )),
            }
        }
    }
    match owned {
        Some(job) if replay_wanted => adoption.job = Some(job),
        // The transcript already holds the whole turn: the run is over.
        Some(job) => {
            if let Err(error) = crate::tools::cron::finish_handoff(rt, &job) {
                let detail = match crate::tools::cron::abandon_handoff(rt, &job) {
                    Ok(()) => error,
                    Err(abandon) => format!("{error}; could not release task: {abandon}"),
                };
                adoption.notices.push(format!("Scheduled task {} could not be completed: {detail}", job.id));
            }
        }
        None => {}
    }
    adoption
}

fn offer_fits(run: Option<&crate::session::ScheduledRun>, offer: &str) -> bool {
    matches!(run, Some(crate::session::ScheduledRun::Durable(task)) if task == offer)
}

static KEEP_OFFERS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn kept_offers(path: &std::path::Path) -> Vec<Value> {
    if !KEEP_OFFERS.load(std::sync::atomic::Ordering::SeqCst) {
        return Vec::new();
    }
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|adopt| adopt.get("claims").and_then(Value::as_array).cloned())
        .unwrap_or_default()
}

fn write_adopt(path: &std::path::Path, adopt: Value) -> std::io::Result<()> {
    use std::io::Write;
    let temp = path.with_extension("json.tmp");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use crate::platform::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temp)?;
    file.write_all(adopt.to_string().as_bytes())?;
    file.sync_all()?;
    std::fs::rename(&temp, path)?;
    if let Some(dir) = path.parent() {
        std::fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}

const CLAIM_MARK: &str = "scheduled-claim.json";

struct ScheduledDecision {
    prompt: String,
    claimed_by: Option<String>,
}

fn scheduled_decision(dir: &std::path::Path) -> Option<ScheduledDecision> {
    let text = std::fs::read_to_string(dir.join(CLAIM_MARK)).ok()?;
    let mark: Value = serde_json::from_str(&text).ok()?;
    Some(ScheduledDecision {
        prompt: mark.get("promptUuid").and_then(Value::as_str)?.to_string(),
        claimed_by: mark.get("claimedBy").and_then(Value::as_str).map(str::to_string),
    })
}

fn record_scheduled_decision(dir: &std::path::Path, prompt: &str, claimed_by: Option<&str>) -> std::io::Result<()> {
    use std::io::Write;
    let path = dir.join(CLAIM_MARK);
    let temp = dir.join(format!("{CLAIM_MARK}.{}.tmp", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use crate::platform::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temp)?;
    file.write_all(json!({"promptUuid": prompt, "claimedBy": claimed_by}).to_string().as_bytes())?;
    file.sync_all()?;
    std::fs::rename(&temp, &path)?;
    std::fs::File::open(dir)?.sync_all()
}

fn queued_refusal(queued: usize) -> String {
    format!(
        "Cannot background \u{2014} {queued} queued {} can't move to the background. Run /background again once MikMik has read {}.",
        if queued == 1 { "message" } else { "messages" },
        if queued == 1 { "it" } else { "them" },
    )
}

fn unanswered_calls(records: &[Value]) -> Vec<String> {
    let Some(round) = records.iter().rposition(|record| {
        record.get("type").and_then(Value::as_str) == Some("assistant")
            && record.get("isSidechain").and_then(Value::as_bool) != Some(true)
    }) else {
        return Vec::new();
    };
    let blocks = |record: &Value| record.pointer("/message/content").and_then(Value::as_array).cloned().unwrap_or_default();
    let answered: Vec<String> = records[round + 1..]
        .iter()
        .filter(|record| record.get("type").and_then(Value::as_str) == Some("user"))
        .flat_map(blocks)
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("tool_result"))
        .filter_map(|block| block.get("tool_use_id").and_then(Value::as_str).map(str::to_string))
        .collect();
    blocks(&records[round])
        .iter()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("tool_use"))
        .filter_map(|block| block.get("id").and_then(Value::as_str).map(str::to_string))
        .filter(|id| !answered.contains(id))
        .collect()
}

fn background_preflight() -> Stage {
    Stage::Preflight(tokio::task::spawn_blocking(|| {
        crate::daemon_client::ensure_up_quiet(true).map_err(|reason| {
            format!(
                "Couldn't reach the {} ({reason}){}",
                crate::daemon_client::service_name(),
                crate::daemon_cli::hint("status")
            )
        })
    }))
}

fn backgrounding_lines(width: usize, theme: &super::markdown::Theme) -> Vec<Line<'static>> {
    super::frame_clock::live();
    vec![
        Line::from("\u{2594}".repeat(width.max(1))),
        Line::from(vec![
            Span::raw("  "),
            Span::styled(super::spinner_glyph(), Style::default().fg(theme.text)),
            Span::raw(" Moving to the background\u{2026}"),
        ]),
    ]
}

pub(super) fn cron_carry(records: &[Value]) -> Option<Vec<Value>> {
    records
        .iter()
        .rev()
        .find(|record| record.pointer("/attachment/type").and_then(Value::as_str) == Some("session_cron_carry"))
        .and_then(|record| record.pointer("/attachment/tasks").and_then(Value::as_array).cloned())
}

pub(super) struct ResumedPeerTurn {
    pub(super) peer: bool,
    pub(super) replay: bool,
    pub(super) notice: Option<String>,
}

impl ResumedPeerTurn {
    pub(super) fn reply_pending(&self, flag_replay: bool) -> bool {
        if self.peer { self.replay } else { flag_replay }
    }
}

pub(super) fn resumed_peer_turn(rt: &crate::tools::Runtime, records: &[Value]) -> ResumedPeerTurn {
    let Some(cut) = crate::session::cut_peer_turn(records) else {
        return ResumedPeerTurn { peer: false, replay: false, notice: None };
    };
    let fate = settle_peer_turn(rt, &cut);
    match peer_turn_notice(&cut, &fate) {
        Some(notice) => ResumedPeerTurn { peer: true, replay: false, notice: Some(notice) },
        None => ResumedPeerTurn { peer: true, replay: true, notice: None },
    }
}

fn peer_turn_notice(cut: &crate::session::CutPeerTurn, fate: &crate::session::PeerTurnFate) -> Option<String> {
    use crate::session::PeerTurnFate;
    let text = crate::peer::printable(&cut.text);
    let sender = sender(cut);
    Some(match fate {
        PeerTurnFate::Ours if !cut.may_have_sent => return None,
        PeerTurnFate::Ours => format!(
            "The session stopped while answering a message from another session{sender}. Its request was prepared and may have gone out or been acted on in part; it is not sent again automatically. Decide whether anything more should be done about it:\n{text}"
        ),
        PeerTurnFate::Elsewhere(conversation) => format!(
            "The session stopped while answering a message from another session{sender}. That turn is conversation {}'s to answer (the side of a /background hand-over that took it, or the conversation this one copied it from), so it is not sent here. If that conversation never answers it, decide what should be done about it:\n{text}",
            crate::peer::printable(conversation)
        ),
        PeerTurnFate::Unsettled(why) => format!(
            "The session stopped while answering a message from another session{sender}. Who answers that turn could not be settled ({}), so it is not sent here. Decide what should be done about it:\n{text}",
            crate::peer::printable(why)
        ),
    })
}

pub(super) fn requestless_peer_notice(_rt: &crate::tools::Runtime, records: &[Value]) -> Option<String> {
    let cut = crate::session::cut_peer_turn(records)?;
    let state = if cut.handoff.is_some() {
        "was handed to a background session, which answers it if it takes it first".to_string()
    } else if cut.may_have_sent {
        "had a request prepared that may have gone out or been acted on in part".to_string()
    } else {
        "was delivered but never answered".to_string()
    };
    Some(format!(
        "A message from another session{} {state}; this run closes it without an answer here:\n{}",
        sender(&cut),
        crate::peer::printable(&cut.text)
    ))
}

fn settle_peer_turn(rt: &crate::tools::Runtime, cut: &crate::session::CutPeerTurn) -> crate::session::PeerTurnFate {
    let me = match rt.current_conversation_id() {
        Ok(id) => id,
        Err(error) => return crate::session::PeerTurnFate::Unsettled(error.to_string()),
    };
    let mut mine = vec![me.clone()];
    mine.extend(crate::session::job_prior_sessions());
    let mine: Vec<&str> = mine.iter().map(String::as_str).collect();
    crate::session::settle_cut_peer_turn(cut, &mine, crate::session::peer_owner, |id, handoff| crate::session::claim_peer(id, handoff, &me))
}

fn sender(cut: &crate::session::CutPeerTurn) -> String {
    cut.from.as_deref().map(|from| format!(" ({})", crate::peer::printable(from))).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn left_after_loop_refusal_orders_queue_then_draft_then_unconfirmed_tasks() {
        assert_eq!(
            left_after_loop_refusal(2, true, 1, false).as_deref(),
            Some("Backgrounding cancelled \u{2014} 2 queued commands would be lost. Press \u{2190} again once the queue clears.")
        );
        assert_eq!(left_after_loop_refusal(0, true, 1, false).as_deref(), Some(LEFT_CANCELLED_DRAFT));
        assert_eq!(
            left_after_loop_refusal(0, false, 1, false).as_deref(),
            Some("Backgrounding cancelled \u{2014} 1 background task would be abandoned. Press \u{2190} again to confirm.")
        );
        assert_eq!(left_after_loop_refusal(0, false, 3, true), None);
        assert_eq!(left_after_loop_refusal(0, false, 0, false), None);
    }

    #[test]
    fn left_cadence_fires_at_once_and_absorbs_held_key_and_quick_second_press() {
        use std::time::{Duration, Instant};
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let mut cadence = LeftCadence::default();
        assert_eq!(cadence.press(t0, true), LeftPress::Fire);
        for n in (30..=2000).step_by(30) {
            assert_eq!(cadence.press(ms(n), true), LeftPress::Absorb, "repeat at {n} ms");
        }
        assert_eq!(cadence.press(ms(1980 + 1000), true), LeftPress::Fire);
        assert_eq!(cadence.press(ms(2980 + 400), true), LeftPress::Absorb);
        assert_eq!(cadence.press(ms(2980 + 1001), true), LeftPress::Fire);
        assert_eq!(cadence.press(ms(9000), false), LeftPress::Reject);
    }

    #[test]
    fn left_defer_second_press_skips_ahead_only_past_the_absorb_window() {
        use std::time::Duration;
        let mut defer = LeftDefer::armed(false);
        let armed = defer.armed_at;
        assert!(!defer.second_press(armed + Duration::from_millis(500)));
        assert!(!defer.second_press(armed + Duration::from_millis(600)));
        assert!(!defer.second_press(armed + Duration::from_millis(1100)));
        assert!(defer.second_press(armed + Duration::from_millis(1700)));
        assert_eq!(
            left_skip_ahead_refusal(2),
            "Still backgrounding after the current tool \u{2014} 2 background tasks would be abandoned by skipping ahead."
        );
    }
    use crate::session::ScheduledRun;

    #[test]
    fn carried_shell_identity_is_required_before_handoff_changes() {
        let dir = std::env::temp_dir().join(format!("claude-handoff-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("adopt.json");
        let original = format!(
            r#"{{"writtenAtMs":{},"shells":[{{"taskId":"legacy"}}],"cron":[{{"id":"job"}}],"claims":[{{"id":"offer"}}]}}"#,
            crate::transcript::now_millis()
        );
        std::fs::write(&path, &original).unwrap();
        let mut calls = 0;
        let failed = capture_handoff_path(path.clone(), || {
            calls += 1;
            Err(anyhow::anyhow!("identity unavailable"))
        });
        assert!(failed.is_err());
        assert_eq!(calls, 1);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);

        let captured = capture_handoff_path(path.clone(), || {
            calls += 1;
            Ok("receiving-session".into())
        }).unwrap();
        assert_eq!(calls, 2);
        assert_eq!(captured.receiving_session_id.as_deref(), Some("receiving-session"));
        std::fs::write(&path, r#"{"shells":[]}"#).unwrap();
        assert_eq!(captured.adopt.as_ref().unwrap()["claims"][0]["id"], "offer");
        let empty = capture_handoff_path(path, || panic!("empty handoff needs no identity")).unwrap();
        assert!(empty.receiving_session_id.is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn adopt_manifest_is_taken_only_while_fresh() {
        let now = 1_000_000_000i64;
        assert!(adopt_fresh(&json!({"writtenAtMs": now - ADOPT_STALE_MS, "shells": []}), now));
        assert!(!adopt_fresh(&json!({"writtenAtMs": now - ADOPT_STALE_MS - 1, "shells": []}), now));
        assert!(adopt_fresh(&json!({"writtenAtMs": now - 10 * ADOPT_STALE_MS, "origin": "exit", "shells": []}), now));
        assert!(!adopt_fresh(&json!({"shells": []}), now));
    }

    #[test]
    fn prepared_peer_turn_is_shown_for_manual_decision_without_auto_replay() {
        let peer = serde_json::json!({
            "type":"user", "uuid":uuid::Uuid::new_v4().to_string(), "sessionId":"S",
            "turnOrigin":"peer", "origin":{"kind":"peer", "from":"peer-a"},
            "message":{"role":"user", "content":"please check the build"}
        });
        let prepared = serde_json::json!({"type":"api-request","id":"prepared","sessionId":"S"});
        let unprepared = crate::session::cut_peer_turn(&[peer.clone()]).unwrap();
        assert!(peer_turn_notice(&unprepared, &crate::session::PeerTurnFate::Ours).is_none());
        let cut = crate::session::cut_peer_turn(&[peer, prepared]).unwrap();
        let notice = peer_turn_notice(&cut, &crate::session::PeerTurnFate::Ours).unwrap();
        assert!(notice.contains("please check the build"));
        let resumed = ResumedPeerTurn { peer: true, replay: false, notice: Some(notice) };
        assert!(!resumed.reply_pending(true));
        assert!(!resumed.reply_pending(false));
    }

    #[test]
    fn only_a_turn_that_names_its_task_takes_that_tasks_claim() {
        assert!(offer_fits(Some(&ScheduledRun::Durable("0000000a".into())), "0000000a"));
        assert!(!offer_fits(Some(&ScheduledRun::Durable("0000000a".into())), "0000000b"));
        assert!(!offer_fits(Some(&ScheduledRun::Unknown), "0000000a"));
        assert!(!offer_fits(Some(&ScheduledRun::Session), "0000000a"));
        assert!(!offer_fits(None, "0000000a"));
    }

    #[test]
    fn reply_on_resume_never_resends_a_peer_turn_that_may_have_been_acted_on() {
        let sent = ResumedPeerTurn { peer: true, replay: false, notice: Some("shown".into()) };
        assert!(!sent.reply_pending(true));
        assert!(!sent.reply_pending(false));
        let unsent = ResumedPeerTurn { peer: true, replay: true, notice: None };
        assert!(unsent.reply_pending(false));
        assert!(unsent.reply_pending(true));
        let other = ResumedPeerTurn { peer: false, replay: false, notice: None };
        assert!(other.reply_pending(true));
        assert!(!other.reply_pending(false));
    }
}

#[cfg(test)]
mod prefill_tests {
    use super::*;

    fn prompt(uuid: &str) -> Value {
        json!({"type":"user","uuid":uuid,"message":{"role":"user","content":"write a poem"}})
    }

    fn assistant(uuid: &str, stop_reason: Value, text: &str) -> Value {
        json!({"type":"assistant","uuid":uuid,"message":{"role":"assistant","stop_reason":stop_reason,"content":[{"type":"text","text":text}]}})
    }

    fn prefill(text: &str, boundary: Option<&str>) -> AdoptedPrefill {
        AdoptedPrefill { text: text.to_string(), boundary_uuid: boundary.map(str::to_string) }
    }

    #[test]
    fn abort_then_fork_prefill_is_trimmed_capped_and_rides_last_in_the_manifest() {
        let cut = CutResponse { partial: "Roses <red>  \n".into(), boundary_uuid: Some("p1".into()) };
        let carried = AdoptedPrefill::for_handoff(&cut, false).unwrap();
        assert_eq!(carried, prefill("Roses <red>", Some("p1")));
        assert!(AdoptedPrefill::for_handoff(&cut, true).is_none());
        assert!(AdoptedPrefill::for_handoff(&CutResponse { partial: " \n".into(), boundary_uuid: None }, false).is_none());
        let long = CutResponse { partial: format!("start{}", "\u{1F600}".repeat(9000)), boundary_uuid: None };
        let capped = AdoptedPrefill::for_handoff(&long, false).unwrap();
        assert_eq!(capped.text, "\u{1F600}".repeat(8192));

        let alone = adopt_with_prefill(None, Some(&carried), 7).unwrap();
        assert_eq!(alone, json!({"writtenAtMs":7,"shells":[],"cron":[],"prefill":{"text":"Roses <red>","boundaryUuid":"p1"}}));
        let beside = adopt_with_prefill(Some(json!({"origin":"slash","shells":[{"taskId":"b1"}]})), Some(&carried), 7).unwrap();
        assert_eq!(beside.as_object().unwrap().keys().collect::<Vec<_>>(), ["origin", "shells", "prefill"]);
        assert_eq!(adopt_with_prefill(Some(json!({"shells":[]})), None, 7), Some(json!({"shells":[]})));
        assert_eq!(adopt_with_prefill(None, None, 7), None);
        assert_eq!(prefill("x", None).to_json(), json!({"text":"x"}));

        assert_eq!(AdoptedPrefill::from_adopt(&alone), Some(carried));
        assert_eq!(AdoptedPrefill::from_adopt(&json!({"prefill":{"text":"x"}})), Some(prefill("x", None)));
        assert_eq!(AdoptedPrefill::from_adopt(&json!({"prefill":{"text":"x","boundaryUuid":"u".repeat(256)}})).map(|p| p.boundary_uuid.unwrap().len()), Some(256));
        assert!(AdoptedPrefill::from_adopt(&json!({"prefill":{"text":"x","boundaryUuid":"u".repeat(257)}})).is_none());
        assert!(AdoptedPrefill::from_adopt(&json!({"prefill":{"text":"x","boundaryUuid":null}})).is_none());
        assert!(AdoptedPrefill::from_adopt(&json!({"prefill":{"boundaryUuid":"p1"}})).is_none());
        assert!(AdoptedPrefill::from_adopt(&json!({"shells":[]})).is_none());
    }

    #[test]
    fn replay_hint_needs_an_unanswered_prompt_on_the_press_boundary() {
        let hint = |rows: &[Value], carried: &AdoptedPrefill| match prefill_replay(rows, carried) {
            PrefillReplay::Hint(hint) => Some(hint),
            _ => None,
        };
        let rows = [prompt("p1")];
        let shown = hint(&rows, &prefill("Roses <red>", Some("p1"))).unwrap();
        assert_eq!(shown.notice, "Continuing an interrupted response. Text before the interruption:\n\nRoses <red>");
        assert!(shown.reminder.starts_with("<system-reminder>\nYour previous response was interrupted mid-generation."));
        assert!(shown.reminder.ends_with("</system-reminder>\n<interrupted-output>\nRoses &lt;red&gt;\n</interrupted-output>"));
        assert!(hint(&rows, &prefill("Roses", None)).is_some());
        let tail = [prompt("p1"), assistant("a1", Value::Null, "Roses")];
        assert!(hint(&tail, &prefill("Roses", Some("p1"))).is_some());
        assert!(matches!(
            prefill_replay(&rows, &prefill("Roses", Some("p0"))),
            PrefillReplay::Mismatch { fork: Some(fork) } if fork == "p1"
        ));
        let answered = [prompt("p1"), assistant("a1", json!("end_turn"), "Roses are red.")];
        assert!(matches!(prefill_replay(&answered, &prefill("Roses", Some("a1"))), PrefillReplay::Nothing));
        assert!(matches!(prefill_replay(&rows, &prefill("", Some("p1"))), PrefillReplay::Nothing));
        let interrupted = [prompt("p1"), json!({"type":"user","uuid":"i1","message":{"role":"user","content":"[Request interrupted by user]"}})];
        assert!(hint(&interrupted, &prefill("Roses", Some("p1"))).is_some());
    }

    #[test]
    fn reply_on_resume_is_held_for_a_turn_the_user_cancelled() {
        let rows = [prompt("p1")];
        assert!(reply_on_resume_wanted(true, &rows));
        assert!(!reply_on_resume_wanted(false, &rows));
        let cancel = |extra: Value| {
            let mut row = json!({"type":"user","uuid":"c1","interruptedByCancel":true,"message":{"role":"user","content":"[Request interrupted by user for tool use]"}});
            row.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            [prompt("p1"), assistant("a1", json!("tool_use"), "Running"), row]
        };
        assert!(!reply_on_resume_wanted(true, &cancel(json!({}))));
        assert!(reply_on_resume_wanted(true, &cancel(json!({"interruptedBySendNow":true}))));
    }
}
