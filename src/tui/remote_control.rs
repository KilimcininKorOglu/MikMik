use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::{json, Value};

use super::markdown::Theme;
use super::notifications::{Notification, Priority, Tone};
use super::{App, SubmissionOrigin, UiItem};
use crate::api::{ContentBlock, Message, Usage};
use crate::bridge::endpoint::{self, Endpoint, Pairing};
use crate::bridge::repl::{self, Author, Event, Failure, Profile, ReplBridge, Start, Step};

fn app_side_tail(history: &[repl::SideExchange], question: &str) -> Vec<Message> {
    let mut tail = Vec::with_capacity(history.len() * 2 + 1);
    for exchange in history {
        let answer = super::btw_panel::prior_answer(&exchange.response);
        let shown = match &exchange.fallback_notice {
            Some(notice) => format!("\u{26a0} {notice}\n\n{answer}"),
            None => answer.to_string(),
        };
        tail.push(Message::user(exchange.question.clone()));
        tail.push(Message::assistant_blocks(vec![ContentBlock::text(shown)]));
    }
    tail.push(Message::user_blocks(vec![ContentBlock::text(super::btw_panel::PREAMBLE), ContentBlock::text(question)]));
    tail
}

fn app_side_answer(settled: Result<crate::agent::ForkAnswer, Option<String>>) -> Result<Value, String> {
    let (answer, fallback) = match settled {
        Ok(answer) => (super::btw_panel::answer_of(&answer.blocks), answer.refusal_fallback),
        Err(Some(error)) => (Some((format!("(API error: {error})"), true)), None),
        Err(None) => return Err("Side question cancelled".into()),
    };
    Ok(match answer {
        Some((_, true)) => json!({"response": repl::SIDE_QUESTION_NO_ANSWER, "synthetic": true}),
        Some((text, false)) => {
            let mut body = json!({"response": super::prompt_editor::MEMORY_TAGS.replace_all(&text, ""), "synthetic": false});
            if let Some(fallback) = fallback {
                body["refusal_fallback"] = json!({
                    "original_model": fallback.original_model,
                    "fallback_model": fallback.fallback_model,
                    "content": fallback.content,
                });
            }
            body
        }
        None => json!({"response": null, "synthetic": false}),
    })
}

async fn app_side_question(
    rt: std::sync::Arc<crate::tools::Runtime>,
    opts: crate::agent::RunOptions,
    messages: Vec<Message>,
    history: &[repl::SideExchange],
    question: &str,
    request_id: &str,
    cancel: &tokio::sync::Notify,
) -> Result<Value, String> {
    let Ok(scope) = rt.api.request_scope() else {
        crate::skills::debug_log_at("ERROR", "side_question failed: no request scope");
        return Err("side_question failed".into());
    };
    repl::side_question_progressed(request_id, repl::SideProgress::Started);
    let tail = app_side_tail(history, question);
    let mut on_retry = |attempt, max_retries, delay_ms, status| {
        repl::side_question_progressed(request_id, repl::SideProgress::Retry { attempt, max_retries, delay_ms, status });
    };
    let fork = crate::agent::side_fork_answer(&rt, &opts, &messages, &tail, false, &scope, &mut on_retry);
    tokio::select! {
        settled = tokio::time::timeout(repl::SIDE_QUESTION_DEADLINE, fork) => match settled {
            Ok(settled) => app_side_answer(settled),
            Err(_) => Err(repl::SIDE_QUESTION_TIMED_OUT.into()),
        },
        () = cancel.notified() => Err(repl::SIDE_QUESTION_CANCELLED.into()),
    }
}

#[cfg(test)]
mod side_question_tests {
    use super::*;

    #[test]
    fn an_app_side_question_keeps_only_answers_the_model_wrote() {
        let answer = |blocks: Vec<ContentBlock>, refusal_fallback| Ok(crate::agent::ForkAnswer { blocks, spent: 9, refusal_fallback });
        let wrote = app_side_answer(answer(vec![ContentBlock::text("It is <cc-memory id=\"1\">the</cc-memory> cache.")], None));
        assert_eq!(wrote, Ok(json!({"response": "It is the cache.", "synthetic": false})));
        let only_tool = app_side_answer(answer(vec![ContentBlock::ToolUse { id: "t".into(), name: "Read".into(), input: json!({}) }], None));
        assert_eq!(only_tool, Ok(json!({"response": repl::SIDE_QUESTION_NO_ANSWER, "synthetic": true})));
        assert_eq!(app_side_answer(Err(Some("overloaded".into()))), Ok(json!({"response": repl::SIDE_QUESTION_NO_ANSWER, "synthetic": true})));
        assert_eq!(app_side_answer(answer(Vec::new(), None)), Ok(json!({"response": null, "synthetic": false})));
        assert_eq!(app_side_answer(Err(None)), Err("Side question cancelled".to_string()));
        let fallback = crate::agent::ForkFallback { original_model: "claude-opus-5-5".into(), fallback_model: "claude-sonnet-5".into(), content: "Switched.".into() };
        assert_eq!(
            app_side_answer(answer(vec![ContentBlock::text("Yes.")], Some(fallback))),
            Ok(json!({
                "response": "Yes.",
                "synthetic": false,
                "refusal_fallback": {"original_model": "claude-opus-5-5", "fallback_model": "claude-sonnet-5", "content": "Switched."},
            }))
        );
    }

    #[test]
    fn an_app_side_question_sends_its_history_with_fallback_notices() {
        let history = [
            repl::SideExchange { question: "a?".into(), response: "A".into(), fallback_notice: Some("Answered by Sonnet".into()) },
            repl::SideExchange { question: "b?".into(), response: "B".into(), fallback_notice: None },
        ];
        let tail = app_side_tail(&history, "c?");
        assert_eq!(tail.len(), 5);
        assert_eq!(tail[0].text(), "a?");
        assert_eq!(tail[1].text(), "\u{26a0} Answered by Sonnet\n\nA");
        assert_eq!(tail[3].text(), "B");
        assert_eq!(tail[4].content.len(), 2);
        assert!(tail[4].text().ends_with("c?"));
    }
}

fn subagent_streams_live(stamp: &crate::agent::SubagentStamp) -> bool {
    !stamp.background
}

#[cfg(test)]
mod subagent_mirror_tests {
    use super::*;
    use crate::agent::{AgentEvent, SubagentStamp};

    fn stamp(background: bool) -> SubagentStamp {
        SubagentStamp {
            parent_tool_use_id: "toolu_agent".into(),
            agent_id: "a1".into(),
            subagent_type: "general-purpose".into(),
            task_description: "look".into(),
            depth: 1,
            background,
        }
    }

    #[test]
    fn a_foreground_subagents_calls_and_results_stream_under_their_launch() {
        assert!(subagent_streams_live(&stamp(false)));
        assert!(!subagent_streams_live(&stamp(true)));
        let call = AgentEvent::AssistantMessage {
            message: Message::assistant_blocks(vec![
                ContentBlock::text("thinking aloud"),
                ContentBlock::ToolUse { id: "toolu_read".into(), name: "Read".into(), input: json!({"file_path": "/x"}) },
            ]),
            stamp: Some(stamp(false)),
            id: "msg_1".into(),
            request_id: None,
            model: "claude-haiku".into(),
            usage: Usage::default(),
            message_raw: json!({"id": "msg_1", "type": "message", "role": "assistant", "model": "claude-haiku"}),
            wire_tool_inputs: None,
            wire_ingest_context: None,
            uuids: vec!["u1".into(), "u2".into()],
        };
        let lines = crate::output::subagent_message_lines(&call, "cse_1").expect("stamped message");
        assert!(lines.iter().all(|line| line["parent_tool_use_id"] == "toolu_agent" && line["session_id"] == "cse_1"), "{lines:?}");
        let calls: Vec<&Value> = lines.iter().filter(|line| line["message"]["content"][0]["type"] == "tool_use").collect();
        assert_eq!(calls.len(), 1, "{lines:?}");
        assert_eq!(calls[0]["uuid"], "u2");
        let result = AgentEvent::ToolResult {
            id: "toolu_read".into(),
            name: "Read".into(),
            stamp: Some(stamp(false)),
            content: "contents".into(),
            is_error: false,
            summary: None,
            blocks: None,
            result: None,
            meta: None,
            system: None,
            denial: None,
            uuid: Some("u3".into()),
        };
        let lines = crate::output::subagent_message_lines(&result, "cse_1").expect("stamped result");
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["type"], "user");
        assert_eq!(lines[0]["parent_tool_use_id"], "toolu_agent");
        assert_eq!(lines[0]["message"]["content"][0]["tool_use_id"], "toolu_read");
    }
}

fn remote_turn_closure(
    cse: &str,
    remote: Option<&str>,
    turns: u64,
    stop_reason: Option<&str>,
    text: &str,
    termination: crate::agent::TurnTermination,
    error: Option<&str>,
) -> (Value, Value) {
    let interrupted = termination == crate::agent::TurnTermination::Interrupted;
    let summary = json!({
        "status_category": if interrupted { "need_input" } else { "review_ready" },
        "status_detail": if interrupted { error.unwrap_or("Turn interrupted") } else { text.lines().next().unwrap_or_default().trim() },
        "needs_action": if interrupted && error.is_some() { "Check the session before continuing" } else if interrupted { "Provide the next instruction" } else { "" },
        "recent_action": "",
    });
    let mut result = repl::result_event(cse, remote, turns, stop_reason);
    if interrupted {
        result["is_error"] = json!(true);
        result["subtype"] = json!("error_during_execution");
        result["stop_reason"] = Value::Null;
        result["terminal_reason"] = json!("interrupted");
        result["result"] = json!(error.unwrap_or("Interrupted by user"));
    }
    (summary, result)
}

#[cfg(test)]
mod interrupted_turn_tests {
    use super::*;
    use crate::agent::TurnTermination;

    #[test]
    fn interruption_is_not_published_as_a_completed_reply() {
        let (summary, result) = remote_turn_closure("session", Some("user"), 1, Some("end_turn"), "partial", TurnTermination::Interrupted, None);
        assert_eq!(summary["status_category"], "need_input");
        assert_eq!(result["terminal_reason"], "interrupted");
        assert_eq!(result["is_error"], true);
        assert_ne!(result["subtype"], "success");
        let (summary, result) = remote_turn_closure("session", None, 1, Some("end_turn"), "complete", TurnTermination::Completed, None);
        assert_eq!(summary["status_category"], "review_ready");
        assert_eq!(result["terminal_reason"], "completed");
        assert_eq!(result["is_error"], false);
        let (summary, result) = remote_turn_closure("session", None, 1, None, "partial", TurnTermination::Interrupted, Some("Could not save interrupted turn: disk full"));
        assert_eq!(result["result"], "Could not save interrupted turn: disk full");
        assert_eq!(summary["status_detail"], "Could not save interrupted turn: disk full");
        assert_eq!(summary["needs_action"], "Check the session before continuing");
    }
}

fn curly_quoted(description: &str) -> String {
    let text = description.split_whitespace().collect::<Vec<_>>().join(" ").replace(['"', '\u{2BB}', '\u{2BC}'], "'");
    format!("\u{201C}{text}\u{201D}")
}

fn remote_stop_notice(descriptions: &[String]) -> Option<String> {
    if descriptions.is_empty() {
        return None;
    }
    let names: Vec<String> = descriptions.iter().map(|description| curly_quoted(description)).collect();
    Some(format!(
        "Background {} stopped from Remote Control: {}",
        if names.len() == 1 { "task" } else { "tasks" },
        names.join(", ")
    ))
}

#[cfg(test)]
mod remote_stop_tests {
    use super::*;

    #[test]
    fn a_remote_stop_names_the_tasks_it_ended_in_a_notice() {
        assert_eq!(remote_stop_notice(&[]), None);
        assert_eq!(remote_stop_notice(&["lint  the\ncode".into()]).as_deref(), Some("Background task stopped from Remote Control: \u{201C}lint the code\u{201D}"));
        assert_eq!(
            remote_stop_notice(&["say \"hi\"".into(), " ".into()]).as_deref(),
            Some("Background tasks stopped from Remote Control: \u{201C}say 'hi'\u{201D}, \u{201C}\u{201D}")
        );
    }
}

fn hybrid_stop(phase: &Phase, refusal: Option<&'static str>) -> Option<&'static str> {
    if matches!(phase, Phase::Off | Phase::Failed) {
        return None;
    }
    refusal
}

#[cfg(test)]
mod hybrid_stop_tests {
    use super::*;

    #[test]
    fn an_organization_sign_in_stops_a_running_remote_control_only() {
        let text = Some("Remote Control was turned off because this session now uses an organization sign-in (not a claude.ai login).");
        assert_eq!(hybrid_stop(&Phase::Connecting, text), text);
        assert_eq!(hybrid_stop(&Phase::Active { cse: "cse".into(), url: "u".into() }, text), text);
        assert_eq!(hybrid_stop(&Phase::Off, text), None);
        assert_eq!(hybrid_stop(&Phase::Failed, text), None);
        assert_eq!(hybrid_stop(&Phase::Connecting, None), None);
    }
}
const NOTICE_FOR: Duration = Duration::from_secs(8);

const CONFIRM_TITLE: &str = "Remote Control";
const CONFIRM_BODY: [&str; 2] = [
    "Take this session with you and pick up right where you left off on any device. Open the Code tab in the Claude mobile app, or visit claude.ai/code in a browser.",
    "The session keeps running on this machine. Use your other devices as a remote control. Disconnect anytime with /remote-control.",
];
const CONFIRM_OPTIONS: [(&str, &str); 2] = [
    ("Enable Remote Control", "Opens a secure connection to claude.ai."),
    ("Never mind", "You can always enable it later with /remote-control."),
];

/// The paragraphs and the options of the consent dialog.
fn confirm_text(relay: Option<&str>) -> (Vec<String>, [(&'static str, String); 2]) {
    let [mut enable, never_mind] = CONFIRM_OPTIONS.map(|(label, description)| (label, description.to_string()));
    let Some(url) = relay else { return (CONFIRM_BODY.map(str::to_string).to_vec(), [enable, never_mind]) };
    enable.1 = "Connects to your relay.".to_string();
    let body = vec![
        format!("Take this session with you and pick up right where you left off on any device. It goes through your own relay at {url}, which can read the conversation. Open that address in a browser."),
        CONFIRM_BODY[1].to_string(),
    ];
    (body, [enable, never_mind])
}

fn styled_words(text: &str, style: Style) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    for (index, word) in text.split(' ').filter(|word| !word.is_empty()).enumerate() {
        if index > 0 {
            spans.push(Span::raw(" "));
        }
        spans.push(Span::styled(word.to_string(), style));
    }
    spans
}

fn wrap_words(text: &str, room: usize) -> Vec<Vec<&str>> {
    let mut rows: Vec<Vec<&str>> = vec![Vec::new()];
    let mut used = 0usize;
    for word in text.split(' ').filter(|word| !word.is_empty()) {
        let width = word.chars().count();
        let empty = rows.last().is_some_and(|row| row.is_empty());
        if !empty && used + width + 1 > room {
            rows.push(Vec::new());
            used = width;
        } else if empty {
            used = width;
        } else {
            used += width + 1;
        }
        rows.last_mut().expect("a row").push(word);
    }
    rows
}

const QR_RESERVED_ROWS: usize = 3;
const QR_FRAME_ROWS: usize = 4 + 3;
const QR_OPTIONS_COLUMNS: usize = 29;

#[derive(Debug, PartialEq, Eq)]
struct QrFit {
    compact: bool,
    side: bool,
    hide_text: bool,
}

fn qr_fit(code: &[String], options: usize, rows: usize, columns: usize, screen_reader: bool) -> QrFit {
    let below = options + 1;
    let compact = !screen_reader && !code.is_empty() && code.len() + below + QR_FRAME_ROWS > rows;
    let kept: Vec<&String> = if compact { code.iter().filter(|row| !row.trim().is_empty()).collect() } else { code.iter().collect() };
    let side = compact && kept.first().map_or(0, |row| row.chars().count()) + QR_OPTIONS_COLUMNS <= columns;
    let hide_text = compact && kept.len() + if side { 0 } else { below } + QR_FRAME_ROWS > rows;
    QrFit { compact, side, hide_text }
}

fn indented(spans: impl IntoIterator<Item = Span<'static>>) -> Line<'static> {
    let mut line = vec![Span::raw("  ")];
    line.extend(spans);
    Line::from(line)
}

fn push_wrapped(text: &str, width: usize, out: &mut Vec<Line<'static>>) {
    out.extend(super::option_list::wrap(text, width.saturating_sub(4)).into_iter().map(|row| indented([Span::raw(row)])));
}

fn push_code_and_options(code: &[String], fit: &QrFit, options: &[Vec<Span<'static>>], out: &mut Vec<Line<'static>>) {
    let inked = |row: &String| !row.trim().is_empty();
    let below = |out: &mut Vec<Line<'static>>| out.extend(options.iter().map(|row| indented(row.iter().cloned())));
    let (Some(first), Some(last)) = (code.iter().position(inked), code.iter().rposition(inked)) else { return below(out) };
    if !fit.compact {
        // The code's quiet zone shows as two blank rows on each side.
        out.extend([Line::default(), Line::default()]);
        out.extend(code[first..=last].iter().map(|row| indented([Span::raw(row.clone())])));
        out.extend([Line::default(), Line::default(), Line::default()]);
        return below(out);
    }
    // A short terminal shows the code without its quiet zone,
    // beside the options when the row is wide enough.
    let rows: Vec<&String> = code.iter().filter(|row| inked(row)).collect();
    if !fit.side {
        out.extend(rows.into_iter().map(|row| indented([Span::raw(row.clone())])));
        out.push(Line::default());
        return below(out);
    }
    let start = rows.len().saturating_sub(options.len());
    for (index, row) in rows.into_iter().enumerate() {
        let option = index.checked_sub(start).and_then(|at| options.get(at));
        out.push(indented(std::iter::once(Span::raw(row.clone())).chain(option.into_iter().flatten().cloned())));
    }
}

#[cfg(test)]
mod qr_fit_tests {
    use super::{qr_fit, QrFit, QR_RESERVED_ROWS};

    fn code() -> Vec<String> {
        (0..21).map(|row| if (2..19).contains(&row) { "\u{2588}".repeat(41) } else { " ".repeat(41) }).collect()
    }

    #[test]
    fn an_80_by_24_terminal_shows_the_code_beside_the_options_without_the_blank_rows() {
        assert_eq!(qr_fit(&code(), 3, 24 - QR_RESERVED_ROWS, 80, false), QrFit { compact: true, side: true, hide_text: true });
        assert_eq!(qr_fit(&code(), 3, 40 - QR_RESERVED_ROWS, 100, false), QrFit { compact: false, side: false, hide_text: false });
        assert_eq!(qr_fit(&code(), 3, 24 - QR_RESERVED_ROWS, 60, false), QrFit { compact: true, side: false, hide_text: true });
        assert_eq!(qr_fit(&code(), 3, 32 - QR_RESERVED_ROWS, 60, false), QrFit { compact: true, side: false, hide_text: false });
        assert_eq!(qr_fit(&code(), 3, 24 - QR_RESERVED_ROWS, 80, true), QrFit { compact: false, side: false, hide_text: false });
        assert_eq!(qr_fit(&[], 3, 5, 80, false), QrFit { compact: false, side: false, hide_text: false });
    }
}

#[derive(Default)]
enum Phase {
    #[default]
    Off,
    Connecting,
    Active {
        cse: String,
        url: String,
    },
    Reconnecting {
        cse: String,
        url: String,
    },
    Failed,
}

pub(super) enum Dialog {
    /// `relay` is the address of the relay that the person is asked about.
    Confirm { sel: usize, name: String, owner: repl::Owner, relay: Option<String> },
    Connected { sel: usize, qr: bool },
}

/// The code in the QR code of a relay. It works once and for a short time, so
/// each time the QR code is shown gets a new one.
#[derive(Default)]
enum PairState {
    #[default]
    None,
    Asked(tokio::task::JoinHandle<Option<Pairing>>),
    Ready(Pairing),
    Failed,
}

struct Inbound {
    event_id: String,
    uuid: Option<String>,
    text: String,
    author: Author,
    typed: bool,
    routine: Option<String>,
    resolving: Option<tokio::task::JoinHandle<crate::bridge::attachments::Resolved>>,
}

struct RcModelSwitch {
    request_id: String,
    value: Option<String>,
    resolved: String,
    stepped_from: Option<String>,
    task: Option<tokio::task::JoinHandle<crate::model_switch::Verdict>>,
}

struct Turn {
    remote: Option<String>,
    event_id: Option<String>,
    text: String,
    uuid: String,
    user_sent: bool,
    pending: Option<(Value, String, String, Value, Usage)>,
    calls: u64,
    stop_reason: Option<String>,
    last_text: String,
    context_tokens: u64,
}

#[derive(Default)]
pub(super) struct RcState {
    bridge: Option<ReplBridge>,
    phase: Phase,
    explicit: bool,
    pub(super) dialog: Option<Dialog>,
    reader: super::option_list::Scroll,
    notice: Option<(String, String, Instant)>,
    hint_resume: bool,
    queued: VecDeque<Inbound>,
    dispatching: Option<Inbound>,
    turn: Option<Turn>,
    profile: Option<Profile>,
    totals: [u64; 4],
    call_output: Option<u64>,
    measured: Option<u64>,
    seen_items: usize,
    model_switches: VecDeque<RcModelSwitch>,
    title_read: Option<tokio::task::JoinHandle<Option<String>>>,
    title_write: Option<tokio::task::JoinHandle<()>>,
    stash: Option<Stash>,
    env_start: Option<Option<repl::Reattach>>,
    stale: Option<Stash>,
    switched_while_connecting: bool,
    idle_owed: bool,
    pin: Option<crate::bridge::owner_pin::Pin>,
    owner: repl::Owner,
    endpoint: Endpoint,
    pair: PairState,
}

fn idle_state() -> Value {
    json!({"worker_status": "idle", "requires_action_details": null, "internal_metadata": {"reply_degraded": false}})
}

fn running_state() -> Value {
    json!({"worker_status": "running", "requires_action_details": null, "internal_metadata": {"reply_degraded": false}})
}

impl RcState {
    pub(super) fn inbound_prompt(&self) -> bool {
        self.dispatching.is_some()
    }

    /// Whether the session says that this turn runs and ends. claude.ai knows
    /// it for a turn that it started itself, and a relay does not.
    fn reports_state(&self, turn: &Turn) -> bool {
        turn.remote.is_none() || self.endpoint.is_relay()
    }

    fn turn_end_state(&mut self, held: bool) -> Option<Value> {
        self.idle_owed = held;
        (!held).then(idle_state)
    }

    fn idle_at_rest(&mut self, held: bool) -> Option<Value> {
        (self.idle_owed && !held).then(|| {
            self.idle_owed = false;
            idle_state()
        })
    }
}

struct Stash {
    cse: String,
    conversation: String,
    head: Option<u64>,
    owner: repl::Owner,
    endpoint: Endpoint,
}

impl Stash {
    async fn archive(self) {
        repl::archive_stale(&self.endpoint, &self.cse, &self.owner).await;
    }

    fn reattach(self, login: &repl::Owner) -> Option<repl::Reattach> {
        // A relay has one owner, and it takes back a session it forgot.
        let owned = self.endpoint.is_relay() || self.owner.matches(login);
        if !owned && self.owner.account.is_some() && login.account.is_some() {
            return None;
        }
        Some(repl::Reattach { cse: self.cse, or_fail: !owned })
    }
}

fn conversation_head(messages: &[crate::api::Message]) -> Option<u64> {
    use std::hash::{Hash, Hasher};
    let first = serde_json::to_string(messages.first()?).ok()?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    first.hash(&mut hasher);
    Some(hasher.finish())
}

#[derive(Debug, PartialEq, Eq)]
enum StashUse {
    Reattach,
    Switched,
    Rewritten,
}

fn stash_use(stash_conversation: &str, stash_head: Option<u64>, conversation: &str, head: Option<u64>) -> StashUse {
    if stash_conversation != conversation {
        StashUse::Switched
    } else if stash_head.is_some() && stash_head != head {
        StashUse::Rewritten
    } else {
        StashUse::Reattach
    }
}

#[cfg(test)]
mod stash_tests {
    use super::*;

    #[test]
    fn reconnect_cannot_reuse_a_failed_session_after_an_external_sign_in() {
        let owner = |account: &str, org: &str| repl::Owner {
            account: Some(account.into()), organization: Some(org.into()),
        };
        let stash = || Stash {
            cse: "cse_old".into(), conversation: "s".into(), head: None, owner: owner("a", "org"), endpoint: Endpoint::ClaudeAi,
        };
        assert_eq!(stash().reattach(&owner("b", "org")), None);
        assert_eq!(stash().reattach(&owner("a", "new")), None);
        assert_eq!(stash().reattach(&owner("a", "org")), Some(repl::Reattach { cse: "cse_old".into(), or_fail: false }));
        assert_eq!(stash().reattach(&repl::Owner::default()), Some(repl::Reattach { cse: "cse_old".into(), or_fail: true }));
    }

    #[test]
    fn a_failed_session_is_reattached_only_in_the_conversation_it_served_as_it_was() {
        assert_eq!(stash_use("s1", Some(1), "s1", Some(1)), StashUse::Reattach);
        assert_eq!(stash_use("s1", None, "s1", Some(1)), StashUse::Reattach);
        assert_eq!(stash_use("s1", Some(1), "s2", Some(1)), StashUse::Switched);
        assert_eq!(stash_use("s1", Some(1), "s1", Some(2)), StashUse::Rewritten);
        assert_eq!(stash_use("s1", Some(1), "s1", None), StashUse::Rewritten);
    }
}

fn rc_refusal() -> Option<String> {
    tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(endpoint::refusal()))
}

impl App {
    pub(super) fn rc_startup(&mut self) {
        let explicit = repl::take_startup_request();
        let handoff = repl::take_env_reattach();
        if explicit.is_none() && handoff.is_none() && !super::rc_autostart::startup(&self.cwd) {
            return;
        }
        self.rc.env_start = handoff;
        match explicit {
            Some(name) => self.rc_start(name),
            None => self.rc_auto_start(),
        }
    }

    fn rc_auto_start(&mut self) {
        if let Some(refusal) = rc_refusal() {
            crate::skills::debug_log_line(&format!("[bridge:repl] Skipping auto-start: {refusal}"));
            return;
        }
        self.rc_start(String::new());
        self.rc.explicit = false;
    }

    fn rc_ask_consent(&mut self, name: String) {
        self.rc.dialog = Some(Dialog::Confirm { sel: 0, name, owner: repl::Owner::of_login(), relay: endpoint::relay_url() });
    }

    fn rc_profile(&self) -> Profile {
        let mode = self.rt.policy.lock().unwrap().mode.as_str().to_string();
        let effort = self.rt.effort.lock().unwrap().clone();
        Profile::new(&self.cwd, &self.model, &mode, &effort, self.rt.disable_slash_commands)
    }

    fn rc_start(&mut self, name: String) {
        self.rc.endpoint = match endpoint::configured() {
            Ok(endpoint) => endpoint,
            Err(error) => {
                self.rc.phase = Phase::Failed;
                return self.rc_show_failure(Failure::terminal(error));
            }
        };
        let title = if name.trim().is_empty() {
            self.session_titles.custom.clone().unwrap_or_else(crate::bridge::default_session_title)
        } else {
            name.trim().to_string()
        };
        let profile = self.rc_profile();
        self.rc.profile = Some(profile.clone());
        self.rc_note_owner();
        let reattach = self.rc_reattach_target();
        self.rc.bridge = Some(ReplBridge::start(Start {
            endpoint: self.rc.endpoint.clone(),
            title,
            cwd: self.cwd.display().to_string(),
            profile,
            context_window: crate::config::context_window(&self.model),
            reattach,
        }));
        self.rc.phase = Phase::Connecting;
        self.rc.explicit = true;
        self.rc.switched_while_connecting = false;
    }

    /// Notes the account that owns the session. A relay does not know the
    /// accounts of claude.ai.
    fn rc_note_owner(&mut self) {
        if self.rc.endpoint.is_relay() {
            self.rc.pin = None;
            self.rc.owner = repl::Owner::default();
            return;
        }
        // A connection or failure can arrive after another terminal signs in.
        self.rc.pin = crate::bridge::owner_pin::Pin::now();
        self.rc.owner = self.rc.pin.as_ref().map_or_else(repl::Owner::of_login, |pin| pin.owner().clone());
    }

    fn rc_reattach_target(&mut self) -> Option<repl::Reattach> {
        // The handoff and the transcript name sessions at claude.ai.
        let relay = self.rc.endpoint.is_relay();
        if let Some(handoff) = self.rc.env_start.take().filter(|_| !relay) {
            return handoff;
        }
        if let Some(target) = self.rc_stash_target() {
            return target;
        }
        if relay {
            return None;
        }
        let path = self.rt.session.lock().ok()?.as_ref().map(|session| session.path.clone())?;
        let pointer = repl::pointer_of(&*crate::session::shared_rows(&path))?;
        repl::restored_reattach(&pointer, &self.rc.owner)
    }

    /// What the last failed session of this terminal decides. None leaves the
    /// decision to the transcript.
    fn rc_stash_target(&mut self) -> Option<Option<repl::Reattach>> {
        let stash = self.rc.stash.take()?;
        if stash.endpoint == self.rc.endpoint {
            match stash_use(&stash.conversation, stash.head, &self.session_id, conversation_head(&self.messages)) {
                StashUse::Reattach => return Some(stash.reattach(&self.rc.owner)),
                StashUse::Rewritten => {
                    self.rc.stale = Some(stash);
                    return Some(None);
                }
                StashUse::Switched => {}
            }
        }
        tokio::spawn(stash.archive());
        None
    }

    fn rc_on(&self) -> bool {
        matches!(self.rc.phase, Phase::Connecting | Phase::Active { .. } | Phase::Reconnecting { .. })
    }

    pub(super) async fn rc_command(&mut self, args: &str) {
        if self.rc_on() {
            self.rc.dialog = Some(Dialog::Connected { sel: 2, qr: false });
            self.repin();
            return;
        }
        if let Some(refusal) = rc_refusal() {
            self.items.push(UiItem::CommandResult(refusal.replace('`', "")));
            self.repin();
            return;
        }
        if endpoint::consented(endpoint::relay_url().as_deref()) {
            self.rc_start(args.to_string());
        } else {
            crate::config::set_global_path(&["hasUsedRemoteControl"], Some(json!(true)));
            self.rc_ask_consent(args.to_string());
        }
        self.repin();
    }

    pub(super) fn rc_dialog_shown(&self) -> bool {
        self.rc.dialog.is_some() && !self.account_ask_shown() && !self.login.active()
    }

    pub(super) fn rc_key(&mut self, key: KeyEvent) -> bool {
        if !self.rc_dialog_shown() {
            return false;
        }
        let key = match super::dialog_guide::press(&key, "remote-control") {
            Some(false) => return true,
            Some(true) => KeyEvent::from(KeyCode::Esc),
            None if key.modifiers.contains(crossterm::event::KeyModifiers::CONTROL) => return false,
            None => key,
        };
        let Some(dialog) = self.rc.dialog.as_mut() else { return false };
        match dialog {
            Dialog::Confirm { sel, .. } => {
                let choice = match key.code {
                    KeyCode::Up | KeyCode::Char('k') => { *sel = 0; return true; }
                    KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => { *sel = 1; return true; }
                    KeyCode::Char('1') => 0,
                    KeyCode::Char('2') | KeyCode::Esc => 1,
                    KeyCode::Enter => *sel,
                    _ => return true,
                };
                self.rc_confirm(choice);
            }
            Dialog::Connected { sel, qr } => {
                let Some(key) = super::option_list::read_key(3, &self.rc.reader, sel, key) else { return true };
                match key.code {
                KeyCode::Up | KeyCode::Char('k') => *sel = (*sel + 2) % 3,
                KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => *sel = (*sel + 1) % 3,
                KeyCode::Enter => match *sel {
                    0 => self.rc_disconnect(),
                    1 => {
                        *qr = !*qr;
                        if *qr {
                            self.rc_ask_pairing();
                        }
                    }
                    _ => self.rc_dismiss(),
                },
                KeyCode::Esc => self.rc_dismiss(),
                _ => {}
                }
            }
        }
        true
    }

    fn rc_confirm(&mut self, choice: usize) {
        let Some(Dialog::Confirm { name, owner, relay, .. }) = self.rc.dialog.take() else { return };
        self.hint_at = Instant::now();
        if choice == 0 && relay.is_none() && !owner.matches(&repl::Owner::of_login()) {
            crate::skills::debug_log_line("[bridge:repl] Remote Control callout answered under a different account than it was asked for \u{2014} not enabling");
        } else if choice == 0 && endpoint::still_offered(relay.as_deref()) {
            endpoint::note_consent(relay.as_deref());
            self.rc_start(name);
        }
        self.repin();
    }

    /// Asks the relay for the code of a new QR code. claude.ai needs none.
    fn rc_ask_pairing(&mut self) {
        if self.rc.endpoint.is_relay() {
            self.rc.pair = PairState::Asked(tokio::spawn(endpoint::pairing(self.rc.endpoint.clone())));
        }
    }

    fn rc_service_pairing(&mut self) {
        let shown = matches!(self.rc.dialog, Some(Dialog::Connected { qr: true, .. }));
        match std::mem::take(&mut self.rc.pair) {
            PairState::Asked(task) if !task.is_finished() => {
                super::frame_clock::pass_at(Instant::now() + Duration::from_millis(100));
                self.rc.pair = PairState::Asked(task);
            }
            PairState::Asked(task) => {
                let answer = futures_util::FutureExt::now_or_never(task).and_then(Result::ok).flatten();
                self.rc.pair = answer.map_or(PairState::Failed, PairState::Ready);
                super::frame_clock::changed();
            }
            PairState::Ready(pairing) if shown && pairing.until <= Instant::now() => self.rc_ask_pairing(),
            PairState::Ready(pairing) => {
                if shown {
                    super::frame_clock::pass_at(pairing.until);
                }
                self.rc.pair = PairState::Ready(pairing);
            }
            state => self.rc.pair = state,
        }
    }

    /// The text of the QR code. A phone that is new to a relay signs in with
    /// the code in it.
    fn rc_qr_text(&self, url: &str) -> Option<String> {
        if !self.rc.endpoint.is_relay() {
            return Some(url.to_string());
        }
        match &self.rc.pair {
            PairState::Ready(pairing) => Some(url.replacen("/#session=", &format!("/#pair={}&session=", pairing.code), 1)),
            _ => None,
        }
    }

    fn rc_dismiss(&mut self) {
        self.rc.dialog = None;
        self.hint_at = Instant::now();
        if matches!(self.items.last(), Some(UiItem::User(text)) if text.starts_with('/')) {
            self.items.pop();
        }
        self.repin();
    }

    fn rc_disconnect(&mut self) {
        self.rc.dialog = None;
        self.hint_at = Instant::now();
        self.items.retain(|item| !matches!(item, UiItem::RemoteStatus { .. }));
        self.items.push(UiItem::CommandResult(repl::DISCONNECTED.to_string()));
        self.rc.phase = Phase::Off;
        self.rc.explicit = false;
        self.rc.queued.clear();
        self.rc.turn = None;
        self.rc_mirror_answer("remote-control", "", repl::DISCONNECTED, true);
        if let Some(bridge) = self.rc.bridge.take() {
            tokio::spawn(bridge.teardown("remote_control_disabled"));
        }
        // Turned off here: a later resume starts a fresh session.
        self.rc_clear_pointer();
        self.repin();
    }

    fn rc_clear_pointer(&mut self) {
        // The transcript points at a session at claude.ai, never at a relay's.
        if self.rc.endpoint.is_relay() {
            return;
        }
        if let Ok(mut guard) = self.rt.session.lock() {
            if let Some(session) = guard.as_mut() {
                if repl::pointer_of(&*crate::session::shared_rows(&session.path)).is_some() {
                    session.write_record(repl::cleared_bridge_session_record(&self.session_id));
                }
            }
        }
    }

    pub(super) fn rc_account_switched(&mut self) -> bool {
        // A session on a relay belongs to no account.
        if self.rc.endpoint.is_relay() && !matches!(self.rc.phase, Phase::Off) {
            return false;
        }
        self.rc_forget_owner();
        if matches!(self.rc.phase, Phase::Off) {
            return false;
        }
        crate::skills::debug_log_line("[bridge:repl] Account changed via /login \u{2014} disconnecting Remote Control session");
        if let Some(bridge) = self.rc.bridge.take() {
            if let Some(pin) = self.rc.pin.take() {
                tokio::spawn(bridge.teardown_owner_changed(pin.token().to_string(), pin.owner().organization.clone()));
            } else {
                // No old credential: do not archive through the new sign-in.
                bridge.keep_on_exit(true);
                tokio::spawn(bridge.teardown("account_changed"));
            }
        }
        self.rc_switch_off();
        true
    }

    fn rc_forget_owner(&mut self) {
        self.rc.dialog = None;
        self.rc.stash = None;
        self.rc.stale = None;
        self.rc.env_start = None;
        for switch in self.rc.model_switches.drain(..) {
            if let Some(task) = switch.task {
                task.abort();
            }
        }
        self.items.retain(|item| !matches!(item, UiItem::RemoteStatus { .. }));
    }

    fn rc_switch_off(&mut self) {
        self.rc_switch_off_for("remote_control_disabled");
        self.rc_clear_pointer();
    }

    fn rc_switch_off_for(&mut self, reason: &'static str) {
        if let Some(task) = self.rc.title_read.take() {
            task.abort();
        }
        if let Some(task) = self.rc.title_write.take() {
            task.abort();
        }
        self.rc.phase = Phase::Off;
        self.rc.explicit = false;
        self.rc.queued.clear();
        self.rc.turn = None;
        self.rc.notice = None;
        self.rc.switched_while_connecting = false;
        if std::mem::take(&mut self.rc.hint_resume) {
            self.hint_at = Instant::now();
        }
        if let Some(bridge) = self.rc.bridge.take() {
            tokio::spawn(bridge.teardown(reason));
        }
    }

    pub(in crate::tui) fn rc_before_switch(&mut self, resuming: Option<&str>) -> Option<&'static str> {
        if crate::config::growthbook_feature("tengu_nifty_canyon") == Some(Value::Bool(false)) {
            return None;
        }
        if resuming.is_some_and(|id| id == self.session_id) {
            return None;
        }
        if matches!(self.rc.phase, Phase::Connecting) {
            self.rc.switched_while_connecting = true;
            return None;
        }
        let cse = self.rc_session()?;
        let share = tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(repl::share_check(&self.rc.endpoint, &cse, repl::SHARE_CHECK_BUDGET))
        });
        let notice = repl::switch_notice(share)?;
        let read = if share == repl::Share::Shared { "shared" } else { "unknown" };
        crate::skills::debug_log_line(&format!(
            "[bridge:repl] Share check read {read} for the bound session; disconnected (outboundOnly=false)"
        ));
        self.items.retain(|item| !matches!(item, UiItem::RemoteStatus { .. }));
        self.rc_switch_off_for("conversation_switched");
        if resuming.is_none() {
            self.rc_clear_pointer();
        }
        Some(notice)
    }

    pub(in crate::tui) fn rc_config_changed(&mut self, option: &str) {
        let on = super::rc_autostart::live_enabled_now(option, &self.cwd);
        match self.rc.phase {
            Phase::Off if on => self.rc_auto_start(),
            Phase::Off => {}
            _ if on => {}
            _ => {
                self.rc_switch_off();
                self.repin();
            }
        }
    }

    pub(super) fn rc_check_hybrid_refusal(&mut self) -> bool {
        if self.rc.endpoint.is_relay() {
            return false;
        }
        let Some(text) = hybrid_stop(&self.rc.phase, crate::org_state::connected_bridge_hybrid_refusal()) else { return false };
        crate::skills::debug_log_line("[remote-bridge] Remote Control came under an organization sign-in \u{2014} stopping");
        self.rc.phase = Phase::Off;
        self.rc.explicit = false;
        self.rc.queued.clear();
        self.rc.turn = None;
        self.rc.notice = None;
        if let Some(bridge) = self.rc.bridge.take() {
            tokio::spawn(bridge.teardown("hybrid_organization"));
        }
        self.items.retain(|item| !matches!(item, UiItem::RemoteStatus { .. }));
        self.items.push(UiItem::Warning(text.to_string()));
        self.repin();
        true
    }

    pub(super) async fn rc_shutdown(&mut self) {
        if let Some(stash) = self.rc.stash.take().or_else(|| self.rc.stale.take()) {
            let _ = tokio::time::timeout(Duration::from_secs(10), stash.archive()).await;
        }
        let exit = self.items.iter().rev().find_map(|item| match item {
            UiItem::User(text) => Some(text.trim()),
            _ => None,
        });
        let exit = exit.filter(|text| matches!(*text, "/exit" | "/quit")).map(|_| "exit");
        let mut trailing = Vec::new();
        let mut trailing_authority = None;
        if let (Some(command), Some(cse)) = (exit, self.rc_session()) {
            const FAREWELLS: [&str; 4] = ["Goodbye!", "See ya!", "Bye!", "Catch you later!"];
            let farewell = FAREWELLS[uuid::Uuid::new_v4().as_bytes()[0] as usize % FAREWELLS.len()];
            let window = crate::config::context_window(&self.model);
            let profile = self.rc.profile.clone().unwrap_or_else(|| self.rc_profile());
            let mut events = repl::local_command_user_events(&cse, command, "", farewell);
            events.push(repl::result_event(&cse, None, 0, None));
            trailing.push(Step::Events(events));
            if let Some((used, authority)) = self.rc_context_used() {
                trailing_authority = Some(authority);
                trailing.push(Step::ContextPut(json!({"external_metadata": {"context_usage": {"used_tokens": used, "max_tokens": window}}})));
            }
            trailing.push(Step::Events(vec![profile.init_event(&cse)]));
        }
        if let Some(bridge) = self.rc.bridge.take() {
            if let Some(authority) = trailing_authority {
                let _ = tokio::time::timeout(
                    Duration::from_secs(10),
                    bridge.teardown_with_context("host_exit", trailing, authority),
                ).await;
            } else {
                let _ = tokio::time::timeout(
                    Duration::from_secs(10),
                    bridge.teardown_with("host_exit", trailing),
                ).await;
            }
        }
    }

    pub(super) fn rc_pulse(&self) {
        if let Some(bridge) = &self.rc.bridge {
            bridge.pulse();
        }
    }

    fn rc_refresh_title(&mut self) {
        let Some(cse) = self.rc_session() else { return };
        if self.rc.title_write.as_ref().is_some_and(|job| !job.is_finished()) {
            return;
        }
        if let Some(task) = self.rc.title_read.take() {
            task.abort();
        }
        let endpoint = self.rc.endpoint.clone();
        self.rc.title_read = Some(tokio::spawn(async move {
            let record = crate::bridge::api::get_session_at(&endpoint, &cse).await.ok()?;
            let title = crate::session_title::clean(record["title"].as_str()?);
            (!title.is_empty()).then_some(title)
        }));
    }

    fn rc_adopt_title(&mut self, title: String) {
        if self.session_titles.custom.as_ref() == Some(&title) {
            return;
        }
        if let Some(session) = self.rt.session.lock().unwrap().as_mut() {
            session.set_custom_title_as(&title, "remote");
        }
        self.session_titles.custom = Some(title.clone());
        self.session_titles.agent_name = Some(title.clone());
        self.title = Some(title);
        self.title_hold = true;
        self.sync_terminal_title();
    }

    pub(super) fn rc_host_rename(&mut self, title: &str) {
        let (Some(cse), Some(bridge)) = (self.rc_session(), self.rc.bridge.as_ref()) else { return };
        if let Some(task) = self.rc.title_read.take() {
            task.abort();
        }
        bridge.steps(vec![Step::Events(vec![json!({
            "type":"system","subtype":"session_title_changed","title":title,
            "session_id":cse,"uuid":uuid::Uuid::new_v4().to_string()
        })])]);
        let title = title.to_string();
        let earlier = self.rc.title_write.take();
        let endpoint = self.rc.endpoint.clone();
        self.rc.title_write = Some(tokio::spawn(async move {
            if let Some(task) = earlier {
                let _ = task.await;
            }
            let _ = crate::bridge::api::update_session_title_at(&endpoint, &cse, &title).await;
        }));
    }

    pub(super) async fn rc_service(&mut self) {
        crate::tools::read_notifications::set_turn_running(self.streaming);
        self.rc_watch_owner();
        while let Some(event) = self.rc.bridge.as_mut().and_then(ReplBridge::poll) {
            super::frame_clock::changed();
            self.rc_event(event);
        }
        self.rc_service_model_switches();
        self.rc_service_pairing();
        self.rc_service_idle();
        self.rc_service_notice();
        self.rc_service_title().await;
        self.rc_mirror_commands();
        if self.rc_at_rest() {
            self.rc_serve_inbound().await;
        }
    }

    fn rc_watch_owner(&mut self) {
        if !self.rc_on() || self.rc.bridge.is_none() {
            return;
        }
        let Some(pin) = self.rc.pin.as_mut() else { return };
        if pin.changed() {
            self.rc_owner_changed();
            super::frame_clock::changed();
        } else {
            super::frame_clock::pass_at(Instant::now() + crate::bridge::owner_pin::LOOK_EVERY);
        }
    }

    fn rc_event(&mut self, event: Event) {
        match event {
            Event::Connected { cse, url, reattached } => self.rc_connected(cse, url, reattached),
            Event::PointerDead => self.rc_clear_pointer(),
            Event::Reconnecting => self.rc_reconnecting(),
            Event::Reconnected => self.rc_reconnected(),
            Event::Failed(failure) => self.rc_failed(failure),
            Event::Prompt { event_id, uuid, text, author, typed, attachments, routine } => {
                let resolving = self.rc_resolve(attachments, author);
                self.rc.queued.push_back(Inbound { event_id, uuid, text, author, typed, resolving, routine });
            }
            Event::Interrupt { is_no_stop, spares_background_tasks, cancel_queued, cancel_loop_wakeups, source } => {
                if !is_no_stop && cancel_queued {
                    self.rc_drop_queued();
                }
                if !is_no_stop && source == "user" && cancel_loop_wakeups {
                    self.cancel_loop_wakeups();
                }
                self.rc_interrupt(is_no_stop, spares_background_tasks, source);
            }
            Event::QueuedNotification(frame) => crate::tools::read_notifications::ingest(&self.rt, &frame),
            Event::SetModel { request_id, model } => self.rc_set_model(request_id, model),
            Event::SideQuestion { request_id, question, history, cancel } => {
                let (rt, opts, messages) = (self.rt.clone(), self.run_options(), self.messages.clone());
                tokio::spawn(async move {
                    let answer = app_side_question(rt, opts, messages, &history, &question, &request_id, &cancel).await;
                    repl::answer_side_question(&request_id, answer);
                });
            }
            // A fork is a session at claude.ai.
            Event::ForkConversation { request_id, .. } if self.rc.endpoint.is_relay() => {
                repl::answer_fork(&request_id, Ok(crate::bridge::fork::refused("unsupported")));
            }
            Event::ForkConversation { request_id, request } => self.rc_fork(request_id, request),
            Event::Initialize { request_id } => {
                repl::answer_initialize(&request_id, &self.model, &self.rc_mode(), &self.cwd, self.rt.disable_slash_commands);
            }
        }
    }

    /// Fetches the files of a prompt while the prompt waits for its turn.
    fn rc_resolve(
        &self,
        attachments: Vec<crate::bridge::attachments::Attachment>,
        author: Author,
    ) -> Option<tokio::task::JoinHandle<crate::bridge::attachments::Resolved>> {
        if attachments.is_empty() {
            return None;
        }
        let dir = crate::bridge::attachments::uploads_dir(&self.session_id);
        let model = (author == Author::Human).then(|| self.model.clone());
        let endpoint = self.rc.endpoint.clone();
        Some(tokio::spawn(async move {
            let token = endpoint.token().await;
            crate::bridge::attachments::resolve(&attachments, &dir, &endpoint.base(), token.as_deref(), model.as_deref()).await
        }))
    }

    fn rc_drop_queued(&mut self) {
        for mut pending in self.rc.queued.drain(..) {
            if let Some(resolving) = pending.resolving.take() {
                resolving.abort();
            }
            if let Some(bridge) = self.rc.bridge.as_ref() {
                bridge.steps(vec![Step::Processed(pending.event_id)]);
            }
        }
    }

    fn rc_service_idle(&mut self) {
        if !self.rc.idle_owed {
            return;
        }
        let held = self.streaming || crate::session_state::holds_running(&self.rt);
        if let Some(state) = self.rc.idle_at_rest(held) {
            if let Some(bridge) = self.rc.bridge.as_ref() {
                bridge.steps(vec![Step::Put(state)]);
            }
        }
    }

    fn rc_service_notice(&mut self) {
        if self.rc.notice.as_ref().is_some_and(|(_, _, at)| at.elapsed() >= NOTICE_FOR) {
            self.rc.notice = None;
            super::frame_clock::changed();
            if std::mem::take(&mut self.rc.hint_resume) {
                self.hint_at = Instant::now();
            }
        }
        if let Some((_, _, at)) = self.rc.notice.as_ref() {
            super::frame_clock::pass_at(*at + NOTICE_FOR);
        }
    }

    async fn rc_service_title(&mut self) {
        let Some(task) = self.rc.title_read.take() else { return };
        if !task.is_finished() {
            self.rc.title_read = Some(task);
            super::frame_clock::pass_at(Instant::now() + Duration::from_millis(100));
        } else if let Ok(Some(title)) = task.await {
            self.rc_adopt_title(title);
        }
    }

    /// Whether the terminal can take a prompt from another device now.
    fn rc_at_rest(&self) -> bool {
        !self.streaming
            && self.agent.is_none()
            && self.context_jobs.is_empty()
            && self.context_queue.is_empty()
            && !self.dialog_active()
            && self.pending_submission.is_none()
            && self.terminal_setup.is_none()
    }

    async fn rc_serve_inbound(&mut self) {
        crate::tools::read_notifications::rearm(&self.rt);
        let fetching = self.rc.queued.front().is_some_and(|inbound| inbound.resolving.as_ref().is_some_and(|task| !task.is_finished()));
        let Some(mut inbound) = (!fetching).then(|| self.rc.queued.pop_front()).flatten() else { return };
        let files = inbound.resolving.take().and_then(|task| {
            tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(task)).ok()
        });
        if let Some(files) = &files {
            inbound.text = crate::bridge::attachments::with_prefix(&inbound.text, &files.prefix);
        }
        let command = if inbound.typed && inbound.author != Author::Peer && files.as_ref().is_none_or(|files| files.images.is_empty()) {
            self.rc_inbound_command(&inbound.text)
        } else {
            None
        };
        let Some(command) = command else { return self.rc_submit_inbound(inbound, files) };
        let text = inbound.text.clone();
        let uuid = inbound.uuid.clone();
        let author = inbound.author;
        // A skill opens a turn whose mirror takes the prompt from
        // here; a command that answers locally leaves it to be
        // acknowledged once it has run.
        self.rc.dispatching = Some(inbound);
        self.rc_run_inbound_command(&text, command, author, uuid.as_deref()).await;
        if let (Some(answered), Some(bridge)) = (self.rc.dispatching.take(), self.rc.bridge.as_ref()) {
            bridge.steps(vec![Step::Processed(answered.event_id)]);
        }
    }

    fn rc_submit_inbound(&mut self, mut inbound: Inbound, files: Option<crate::bridge::attachments::Resolved>) {
        let human = inbound.author == Author::Human;
        let (echo, origin) = if human {
            (inbound.text.clone(), SubmissionOrigin::User)
        } else {
            (crate::peer::prompt(&inbound.text), SubmissionOrigin::Peer { from: None, msg_id: None })
        };
        // A peer prompt's turn sends its first request only once that
        // request is on disk, as a peer message's from the socket
        // does (`RunOptions::answers_peer`): a restart after a power
        // loss must not take a turn that may have acted for one that
        // never went out, and send it again.
        self.answers_peer = !human && self.rt.session_persistence;
        if human && !inbound.typed {
            if let Some(session) = self.rt.session.lock().ok().as_mut().and_then(|guard| guard.as_mut()) {
                session.mark_next_prompt_not_typed();
            }
        }
        let mut blocks = vec![echo.clone()];
        blocks.extend(inbound.routine.take());
        self.rc.dispatching = Some(inbound);
        crate::peer::set_turn_starter(None);
        self.submit_blocks_with_input(echo.clone(), blocks, origin, None, None, files);
        self.answers_peer = false;
        self.rc.dispatching = None;
    }

    /// Whether the conversation changed while the bridge took back a session
    /// that others may see. A relay shares no session.
    fn rc_landed_elsewhere(&mut self, reattached: bool) -> bool {
        std::mem::take(&mut self.rc.switched_while_connecting)
            && reattached
            && !self.rc.endpoint.is_relay()
            && crate::config::growthbook_feature("tengu_nifty_canyon") != Some(Value::Bool(false))
    }

    /// Notes the session in the transcript, where Claude Code also looks for
    /// it. That file never names a session on a relay.
    fn rc_note_pointer(&mut self, cse: &str) {
        if self.rc.endpoint.is_relay() {
            return;
        }
        if let Ok(mut guard) = self.rt.session.lock() {
            if let Some(session) = guard.as_mut() {
                session.write_record(repl::bridge_session_record(&self.session_id, cse, &self.rc.owner));
            }
        }
    }

    /// Sends the conversation so far to a relay, which keeps none on its disk.
    fn rc_send_history(&self, cse: &str) {
        if !self.rc.endpoint.is_relay() {
            return;
        }
        let path = self.rt.session.lock().ok().and_then(|session| session.as_ref().map(|session| session.path.clone()));
        let (Some(path), Some(bridge)) = (path, self.rc.bridge.as_ref()) else { return };
        let events = crate::bridge::relay_view::history(cse, &*crate::session::shared_rows(&path));
        if !events.is_empty() {
            bridge.steps(vec![Step::Events(events)]);
        }
    }

    fn rc_connected(&mut self, cse: String, url: String, reattached: bool) {
        if self.rc_landed_elsewhere(reattached) {
            crate::skills::debug_log_line("[bridge:repl] Share check read landing for the bound session; disconnected (outboundOnly=false)");
            self.items.retain(|item| !matches!(item, UiItem::RemoteStatus { .. }));
            self.rc_switch_off_for("conversation_switched");
            self.push_notice(repl::LANDING_NOTICE);
            self.repin();
            return;
        }
        // A stash the compaction outgrew goes once the fresh session is up.
        if let Some(stale) = self.rc.stale.take() {
            tokio::spawn(stale.archive());
        }
        self.rc_note_pointer(&cse);
        self.rc_send_history(&cse);
        if self.rc.explicit && !self.items.iter().any(|item| matches!(item, UiItem::RemoteStatus { url: shown } if *shown == url)) {
            self.items.push(UiItem::RemoteStatus { url: url.clone() });
            self.repin();
        }
        self.rc.phase = Phase::Active { cse, url };
        self.rc.seen_items = self.items.len();
        if reattached {
            self.rc_refresh_title();
        }
        self.rc_check_hybrid_refusal();
    }

    fn rc_fork(&mut self, request_id: String, request: Value) {
        use crate::bridge::fork;
        let (target, title) = match fork::request_fields(&request) {
            Ok(fields) => fields,
            Err(error) => {
                repl::answer_fork(&request_id, Err(error.to_string()));
                return;
            }
        };
        let answer = |value: Value| {
            repl::answer_fork(&request_id, Ok(value));
        };
        let Some(own) = self.rc_session().filter(|_| crate::cloud::first_party_base_url()) else {
            return answer(fork::refused("unsupported"));
        };
        if super::background::background_session() || crate::bg_env::user_delegated_session() {
            return answer(fork::background_unavailable());
        }
        if !self.context_queue.is_empty() {
            return answer(fork::refused("commands queued"));
        }
        if self.streaming || self.agent.is_some() {
            return answer(fork::refused("turn running"));
        }
        if self.dialog_active() {
            return answer(fork::refused("prompt pending"));
        }
        let saved = self.rt.session.lock().ok().and_then(|guard| guard.as_ref().map(|session| (session.path.clone(), session.id.clone())));
        let (true, Some((transcript, source))) = (self.rt.session_persistence, saved) else {
            return answer(fork::refused("history suppressed"));
        };
        let rows = crate::session::read_rows(&transcript);
        let login = repl::Owner::of_login();
        if !self.rc.owner.matches(&login)
            || crate::bridge::sdk_bridge::shareable_history(&rows, &login, true).len() != rows.len()
        {
            return answer(fork::refused("history suppressed"));
        }
        let point = match &target {
            Some(target) => match fork::fork_point(&rows, target) {
                None => return answer(fork::refused("target not found")),
                Some(point) if fork::splits_tool_call(&rows, point.index) => return answer(fork::refused("target splits a tool call")),
                Some(point) => Some(point),
            },
            None => None,
        };
        let kept = fork::rows_before(&rows, point.as_ref().map(|point| point.index));
        let leaf = point.as_ref().and_then(|_| kept.last()).and_then(|row| row.get("uuid")?.as_str().map(str::to_string));
        let current_name = self.rt.session.lock().ok().and_then(|guard| guard.as_ref().and_then(|session| session.name.clone()));
        let prompts = fork::prompts(&kept);
        let session_title = fork::session_title(title.as_deref(), current_name.as_deref(), prompts.iter().map(String::as_str));
        let seed = self.fork_seed("");
        let name = seed.as_ref().and_then(|seed| seed.name.clone()).map(|name| format!("{name} \u{2442}"));
        let (cols, rows_count) = crossterm::terminal::size().unwrap_or((80, 24));
        let mut handoff = crate::bg::Handoff {
            source_session_id: source,
            transcript,
            cwd: self.cwd.clone(),
            prompt: None,
            reply_on_resume: false,
            source_reply: seed.as_ref().and_then(|seed| seed.detail.clone()),
            flag_args: self.fork_flag_args(),
            intent: seed.as_ref().map_or_else(|| "(forked)".to_string(), |seed| seed.intent.clone()),
            name,
            cols,
            rows: rows_count,
            adopt: None,
            keep_parent: true,
            fork_boundary_at: rows.iter().rev().find_map(|row| {
                matches!(row.get("type").and_then(Value::as_str), Some("user" | "assistant"))
                    .then(|| row.get("timestamp").and_then(Value::as_str).map(str::to_string))
                    .flatten()
            }),
            resume_at_leaf: leaf,
            extra_env: Vec::new(),
        };
        let worktree = self.rt.worktree_session();
        let (cwd, model) = (self.cwd.display().to_string(), self.model.clone());
        let (target, prefill) = (point.as_ref().map(|point| point.uuid.clone()), point.and_then(|point| point.prefill));
        tokio::spawn(async move {
            let made: std::sync::Arc<parking_lot::Mutex<Option<String>>> = Default::default();
            let answered = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let work = {
                let (made, answered, own) = (made.clone(), answered.clone(), own.clone());
                async move {
                    let Some(cse) = fork::create_session(&session_title, &cwd, &model, &own).await else { return Err(()) };
                    *made.lock() = Some(cse.clone());
                    let failed = |cse: String| {
                        let answered = answered.load(std::sync::atomic::Ordering::SeqCst);
                        async move { fork::abandon(&cse, answered).await }
                    };
                    if fork::upload_history(&cse, fork::history_events(&cse, &kept)).await.is_err() {
                        failed(cse).await;
                        return Err(());
                    }
                    handoff.extra_env = fork::reattach_env(&cse);
                    let started = tokio::task::spawn_blocking(move || {
                        crate::bg::fork_plan(&handoff.cwd, worktree.as_ref())
                            .map_err(crate::bg::HandoffError::Refused)
                            .and_then(|plan| crate::bg::fork_session(&handoff, plan))
                    })
                    .await;
                    if !matches!(started, Ok(Ok(_))) {
                        crate::skills::debug_log_line("[rc-fork] fork_conversation failed: the background fork did not start");
                        failed(cse).await;
                        return Err(());
                    }
                    Ok(cse)
                }
            };
            tokio::pin!(work);
            let settled = tokio::select! {
                settled = &mut work => Some(settled),
                () = tokio::time::sleep(fork::ANSWER_DEADLINE) => None,
            };
            let answer = |value: Value| repl::answer_fork(&request_id, Ok(value));
            match settled {
                Some(Ok(cse)) => {
                    answer(fork::forked(&own, &cse, target.as_deref(), prefill.as_deref()));
                }
                Some(Err(())) => {
                    answer(fork::fork_failed());
                }
                None => {
                    let made = made.lock().clone();
                    match made {
                        Some(cse) => {
                            answered.store(true, std::sync::atomic::Ordering::SeqCst);
                            answer(fork::forked(&own, &cse, target.as_deref(), prefill.as_deref()));
                            let _ = work.await;
                        }
                        None => {
                            answer(fork::fork_failed());
                            if let Ok(cse) = work.await {
                                repl::archive_fork(&cse).await;
                            }
                        }
                    }
                }
            }
        });
    }

    fn rc_reconnecting(&mut self) {
        let (cse, url) = match &self.rc.phase {
            Phase::Active { cse, url } | Phase::Reconnecting { cse, url } => (cse.clone(), url.clone()),
            _ => return,
        };
        self.rc.phase = Phase::Reconnecting { cse, url };
        self.repin();
    }

    fn rc_reconnected(&mut self) {
        if let Phase::Reconnecting { cse, url } = &self.rc.phase {
            let cse = cse.clone();
            self.rc.phase = Phase::Active { cse: cse.clone(), url: url.clone() };
            // The relay may have restarted, and it drops what it knows already.
            self.rc_send_history(&cse);
            self.rc_refresh_title();
            crate::bridge::repl::publish_goal();
            self.repin();
        }
    }

    pub(super) fn rc_mirror_answer(&mut self, command: &str, args: &str, text: &str, result: bool) {
        let Some(cse) = self.rc_session() else { return };
        let profile = self.rc.profile.clone().unwrap_or_else(|| self.rc_profile());
        let Some(bridge) = self.rc.bridge.as_ref() else { return };
        let mut events = vec![repl::local_command_event(&cse, command, args, text)];
        if result {
            events.push(repl::result_event(&cse, None, 0, None));
        }
        events.push(profile.init_event(&cse));
        bridge.steps(vec![Step::Events(events)]);
    }

    pub(super) fn rc_mirror_conversation_reset(&mut self, sent_uuid: Option<&str>) {
        let Some(cse) = self.rc_session() else { return };
        let Some(bridge) = self.rc.bridge.as_ref() else { return };
        let uuid = sent_uuid.map(str::to_string).unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        bridge.steps(vec![Step::Events(vec![
            repl::user_event(&cse, "/clear", &uuid),
            repl::conversation_reset_event(&cse),
            repl::result_event(&cse, None, 0, None),
        ])]);
    }

    fn rc_failed(&mut self, failure: Failure) {
        if let Phase::Active { cse, .. } | Phase::Reconnecting { cse, .. } = &self.rc.phase {
            self.rc.stash = Some(Stash {
                cse: cse.clone(),
                conversation: self.session_id.clone(),
                head: conversation_head(&self.messages),
                owner: self.rc.owner.clone(),
                endpoint: self.rc.endpoint.clone(),
            });
        }
        self.rc.bridge = None;
        self.rc.phase = Phase::Failed;
        self.rc.turn = None;
        self.rc.queued.clear();
        self.rc_show_failure(failure);
    }

    /// This computer signed in to a different account: the session, which
    /// belongs to the earlier one, stops and is not kept for a reconnect.
    fn rc_owner_changed(&mut self) {
        let Some(pin) = self.rc.pin.take() else { return };
        self.rc_forget_owner();
        let was_connected = matches!(self.rc.phase, Phase::Active { .. } | Phase::Reconnecting { .. });
        crate::skills::debug_log_line(&format!(
            "[remote-bridge] Signed-in account changed under {} (owner_changed) \u{2014} stopping",
            self.rc_session().unwrap_or_default()
        ));
        if let Some(bridge) = self.rc.bridge.take() {
            tokio::spawn(bridge.teardown_owner_changed(pin.token().to_string(), pin.owner().organization.clone()));
        }
        self.rc_clear_pointer();
        self.rc.phase = Phase::Failed;
        self.rc.turn = None;
        self.rc.queued.clear();
        self.rc_show_failure(Failure {
            detail: crate::bridge::owner_pin::OWNER_CHANGED.to_string(),
            kind: repl::FailureKind::Terminal,
            was_connected,
        });
    }

    fn rc_show_failure(&mut self, failure: Failure) {
        let line = failure.transcript();
        if !matches!(self.items.last(), Some(UiItem::Warning(last)) if *last == line) {
            self.items.push(UiItem::Warning(line));
        }
        let (lead, detail) = failure.notice();
        self.rc.hint_resume = self.hint_at.elapsed() < Duration::from_secs(10);
        self.rc.notice = Some((lead, detail, Instant::now()));
        self.repin();
    }

    pub(super) fn rc_notice_text(&self) -> Option<String> {
        self.rc.notice.as_ref().map(|(lead, detail, _)| format!("{lead}{detail}"))
    }

    pub(super) fn rc_slot_spans(&self, text: &str, style: Style) -> Vec<Span<'static>> {
        let Some((lead, detail, _)) = self.rc.notice.as_ref() else {
            return vec![Span::styled(text.to_string(), style)];
        };
        let full = format!("{lead}{detail}");
        let ours = text == full || text.strip_suffix('\u{2026}').is_some_and(|cut| full.starts_with(cut));
        if !ours || !text.starts_with(lead.as_str()) {
            return vec![Span::styled(text.to_string(), style)];
        }
        vec![
            Span::styled(lead.clone(), Style::default().fg(self.theme.error)),
            Span::styled(text[lead.len()..].to_string(), self.theme.dim_style()),
        ]
    }

    pub(super) fn rc_fit_slot(&self, text: String, width: usize) -> String {
        let room = width.saturating_sub(4);
        if self.rc_notice_text().as_deref() != Some(text.as_str()) || text.chars().count() <= room {
            return text;
        }
        let mut cut: String = text.chars().take(room.saturating_sub(1)).collect();
        cut.push('\u{2026}');
        cut
    }

    pub(super) fn rc_indicator_shown(&self) -> bool {
        !matches!(self.rc.phase, Phase::Off)
    }

    pub(super) fn rc_indicator(&self) -> Option<(usize, Span<'static>)> {
        let (label, color, link) = match &self.rc.phase {
            Phase::Off => return None,
            Phase::Connecting => ("/rc connecting\u{2026}", self.theme.warning, None),
            Phase::Active { url, .. } if self.rc.endpoint.is_relay() => ("/rc active", self.theme.success, Some(url.clone())),
            Phase::Active { url, .. } => ("/rc active", self.theme.success, Some(format!("{url}?from=cli"))),
            Phase::Reconnecting { .. } => ("/rc reconnecting", self.theme.warning, None),
            Phase::Failed => ("/rc failed", self.theme.error, None),
        };
        let mut style = Style::default().fg(color);
        if let Some(id) = link.as_deref().and_then(crate::ansi::register_link) {
            style = style.patch(crate::ansi::link_style(id));
        }
        Some((label.chars().count(), Span::styled(label, style)))
    }

    pub(super) fn rc_dialog_lines(&self, width: usize, height: usize) -> Option<Vec<Line<'static>>> {
        if !self.rc_dialog_shown() {
            return None;
        }
        let accent = Style::default().fg(self.theme.suggestion);
        let mut out = vec![Line::from(Span::styled("\u{2500}".repeat(width.max(1)), accent))];
        match self.rc.dialog.as_ref()? {
            Dialog::Confirm { sel, relay, .. } => self.rc_confirm_lines(*sel, relay.as_deref(), width, &mut out),
            Dialog::Connected { sel, qr } => self.rc_connected_lines(*sel, *qr, width, height, &mut out),
        }
        Some(out)
    }

    fn rc_confirm_lines(&self, sel: usize, relay: Option<&str>, width: usize, out: &mut Vec<Line<'static>>) {
        let (accent, dim) = (Style::default().fg(self.theme.suggestion), self.theme.dim_style());
        let (body, options) = confirm_text(relay);
        let mut title = vec![Span::raw("  ")];
        title.extend(styled_words(CONFIRM_TITLE, accent.add_modifier(Modifier::BOLD)));
        out.push(Line::from(title));
        for paragraph in &body {
            out.push(Line::default());
            push_wrapped(paragraph, width, out);
        }
        out.push(Line::default());
        let label_width = options.iter().map(|(label, _)| label.chars().count()).max().unwrap_or(0);
        let description_column = 9 + label_width;
        for (index, (label, description)) in options.iter().enumerate() {
            let focused = if index == sel { accent } else { Style::default() };
            let mut spans = vec![
                Span::raw("  "),
                Span::styled(if index == sel { "\u{276f}" } else { " " }, focused),
                Span::raw(" "),
                Span::styled(format!("{}.", index + 1), dim),
                Span::raw(" "),
                Span::styled(label.to_string(), focused),
                Span::raw(" ".repeat(label_width - label.chars().count() + 2)),
            ];
            let room = width.saturating_sub(description_column).max(1);
            for words in wrap_words(description, room) {
                spans.extend(styled_words(&words.join(" "), dim));
                out.push(Line::from(std::mem::replace(&mut spans, vec![Span::raw(" ".repeat(description_column))])));
            }
        }
        out.push(Line::default());
        out.push(Line::from(Span::styled("  enter to confirm · esc to cancel", dim)));
    }

    fn rc_connected_lines(&self, sel: usize, qr: bool, width: usize, height: usize, out: &mut Vec<Line<'static>>) {
        let (accent, dim) = (Style::default().fg(self.theme.suggestion), self.theme.dim_style());
        let url = match &self.rc.phase {
            Phase::Active { url, .. } | Phase::Reconnecting { url, .. } => Some(url.as_str()),
            _ => None,
        };
        out.push(Line::from(vec![
            Span::raw("  "),
            Span::styled("Remote Control", accent.add_modifier(Modifier::BOLD)),
        ]));
        out.push(Line::default());
        let target = url.filter(|_| qr).and_then(|url| self.rc_qr_text(url));
        let code = target.as_deref().map(crate::qr::render_lines).unwrap_or_default();
        let fit = qr_fit(&code, 3, height.saturating_sub(QR_RESERVED_ROWS), width, crate::terminal_setup::screen_reader());
        if !fit.hide_text {
            for text in self.rc_connected_text(url, qr) {
                push_wrapped(&text, width, out);
                out.push(Line::default());
            }
        }
        let options = self.rc_connected_options(sel, qr, width);
        push_code_and_options(&code, &fit, &options, out);
        out.push(Line::default());
        let mut hint = vec![Span::raw("  ")];
        if qr {
            hint.extend(styled_words("Enter to select \u{b7} Esc to continue", dim));
        } else {
            hint.push(Span::styled("Enter to select \u{b7} Esc to continue", dim));
        }
        out.push(Line::from(hint));
    }

    /// The paragraphs that say where the session is open.
    fn rc_connected_text(&self, url: Option<&str>, qr: bool) -> Vec<String> {
        if !self.rc.endpoint.is_relay() {
            let place = url.map(|url| format!(" and at {url}")).unwrap_or_else(|| " and claude.ai/code".to_string());
            return vec![format!("This session is available in the Claude mobile app{place}.")];
        }
        let Some(url) = url else { return vec!["This session connects to your relay.".to_string()] };
        let mut text = vec![format!("This session is available on your relay at {url}. A new device signs in with the QR code or the relay token.")];
        match &self.rc.pair {
            PairState::Asked(_) if qr => text.push("The relay makes a QR code\u{2026}".to_string()),
            PairState::Failed if qr => text.push("The relay gave no QR code. Hide it and show it again to retry.".to_string()),
            _ => {}
        }
        text
    }

    fn rc_connected_options(&self, sel: usize, qr: bool, width: usize) -> Vec<Vec<Span<'static>>> {
        let (accent, dim) = (Style::default().fg(self.theme.suggestion), self.theme.dim_style());
        let options: [(&str, Option<&str>); 3] = [
            ("Disconnect this session", None),
            (
                if qr { "Hide QR code" } else { "Show QR code" },
                (!qr).then_some("Scan with your phone to open this session"),
            ),
            ("Continue", None),
        ];
        let read = super::option_list::read_by_number(
            || {
                options
                    .iter()
                    .map(|(label, meta)| {
                        super::option_list::Row::Item(super::option_list::Item {
                            label: label.to_string(),
                            meta: meta.iter().map(|meta| meta.to_string()).collect(),
                            ..Default::default()
                        })
                    })
                    .collect()
            },
            width.saturating_sub(2),
            &self.rc.reader,
        );
        if let Some(read) = read {
            return read.into_iter().map(|line| line.spans).collect();
        }
        options
            .iter()
            .enumerate()
            .map(|(index, (label, meta))| {
                let focused = index == sel;
                let mut row = vec![if focused { Span::styled("\u{276f}", accent) } else { Span::raw(" ") }, Span::raw(" ")];
                if focused && qr {
                    row.extend(styled_words(label, accent));
                } else {
                    row.push(Span::styled(label.to_string(), if focused { accent } else { Style::default() }));
                }
                if let Some(meta) = meta {
                    row.push(Span::raw("   "));
                    row.push(Span::styled(meta.to_string(), dim));
                }
                row
            })
            .collect()
    }

    pub(super) fn rc_session(&self) -> Option<String> {
        self.rc.bridge.as_ref().and_then(ReplBridge::session)
    }

    fn rc_mode(&self) -> String {
        self.rt.policy.lock().unwrap().mode.as_str().to_string()
    }

    fn rc_mirror_commands(&mut self) {
        let len = self.items.len();
        let start = std::mem::replace(&mut self.rc.seen_items, len).min(len);
        if !matches!(self.rc.phase, Phase::Active { .. }) {
            return;
        }
        let mut answers = Vec::new();
        for index in start.max(1)..len {
            let (UiItem::User(echo), UiItem::CommandResult(text) | UiItem::DialogResult(text) | UiItem::StyledResult(text, _)) = (&self.items[index - 1], &self.items[index]) else {
                continue;
            };
            let Some(line) = echo.strip_prefix('/') else { continue };
            let (command, args) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
            if matches!(command, "remote-control" | "rc" | "exit" | "quit") {
                continue;
            }
            answers.push((command.to_string(), args.trim().to_string(), text.clone()));
        }
        if answers.is_empty() {
            return;
        }
        let Some(cse) = self.rc_session() else { return };
        let context = self.rc_context_used();
        let window = crate::config::context_window(&self.model);
        let profile = self.rc.profile.clone().unwrap_or_else(|| self.rc_profile());
        let Some(bridge) = self.rc.bridge.as_ref() else { return };
        for (command, args, text) in answers {
            let put = context.as_ref().map(|(used, _)| Step::ContextPut(json!({"external_metadata": {"context_usage": {"used_tokens": used, "max_tokens": window}}})));
            let init = Step::Events(vec![profile.init_event(&cse)]);
            let mut steps = if command == "mcp" {
                vec![Step::Events(repl::local_command_user_events(&cse, &command, &args, &text)), Step::Events(vec![repl::result_event(&cse, None, 0, None)])]
            } else {
                vec![Step::Events(vec![repl::local_command_event(&cse, &command, &args, &text)])]
            };
            if let Some(put) = put {
                steps.push(put);
            }
            steps.push(init);
            if let Some((_, authority)) = &context {
                bridge.steps_with_context(steps, authority.clone());
            } else {
                bridge.steps(steps);
            }
        }
    }

    pub(super) fn rc_mirror_user(&mut self, text: &str) {
        let inbound = self.rc.dispatching.take();
        self.rc.idle_owed = false;
        let Some(cse) = self.rc_session() else { return };
        let Some(bridge) = self.rc.bridge.as_ref() else { return };
        let mut turn = Turn {
            remote: inbound.as_ref().map(|inbound| inbound.uuid.clone().unwrap_or_else(|| uuid::Uuid::new_v4().to_string())),
            event_id: inbound.as_ref().map(|inbound| inbound.event_id.clone()),
            text: text.to_string(),
            uuid: uuid::Uuid::new_v4().to_string(),
            user_sent: false,
            pending: None,
            calls: 0,
            stop_reason: None,
            last_text: String::new(),
            context_tokens: 0,
        };
        if let Some(uuid) = &turn.remote {
            turn.uuid = uuid.clone();
            let profile = self.rc.profile.clone().unwrap_or_else(|| self.rc_profile());
            let mut steps = Vec::new();
            if self.rc.reports_state(&turn) {
                steps.push(Step::Put(running_state()));
            }
            steps.push(Step::Events(vec![
                repl::background_tasks_event(&cse),
                repl::status_event(&cse, &self.rc_mode()),
                profile.init_event(&cse),
            ]));
            if let Some(event_id) = turn.event_id.clone() {
                steps.push(Step::Processed(event_id));
            }
            bridge.steps(steps);
        } else {
            bridge.steps(vec![
                Step::Put(running_state()),
                Step::Events(vec![repl::user_event(&cse, &turn.text, &turn.uuid)]),
            ]);
            turn.user_sent = true;
        }
        self.rc.turn = Some(turn);
    }

    fn rc_context_used(&self) -> Option<(u64, crate::api::ContextAuthority)> {
        let inputs = super::context_count::Inputs::capture(self)?;
        let used = match self.rc.measured.filter(|_| self.last_context_tokens.is_some()) {
            Some(measured) if measured > 0 => measured,
            _ => super::context_count::Plan::new(self, self.context_usage(&inputs), &inputs).ok()?.summary().used,
        };
        inputs.authority.with_current(|| ()).map(|_| (used, inputs.authority))
    }

    pub(super) fn rc_note_call_output(&mut self, output_tokens: u64) {
        self.rc.call_output = Some(output_tokens);
    }

    pub(super) fn rc_mirror_subagent(&self, event: &crate::agent::AgentEvent) {
        use crate::agent::AgentEvent;
        if let AgentEvent::RawSystem(frame) = event {
            if let (Some(cse), Some(bridge)) = (self.rc_session(), self.rc.bridge.as_ref()) {
                if let Some(notice) = crate::bridge::sdk_bridge::fallback_notice(frame, &cse) {
                    bridge.steps(vec![Step::Events(vec![notice])]);
                }
            }
            return;
        }
        if let AgentEvent::ToolResult { stamp: None, id, content, is_error, uuid, .. } = event {
            self.rc_mirror_result(id, content, *is_error, uuid.as_deref());
            return;
        }
        let (AgentEvent::AssistantMessage { stamp: Some(stamp), .. } | AgentEvent::ToolResult { stamp: Some(stamp), .. }) = event else {
            return;
        };
        if !subagent_streams_live(stamp) {
            return;
        }
        let (Some(cse), Some(bridge)) = (self.rc_session(), self.rc.bridge.as_ref()) else { return };
        let Some(lines) = crate::output::subagent_message_lines(event, &cse) else { return };
        if !lines.is_empty() {
            bridge.steps(vec![Step::Events(lines)]);
        }
    }

    /// The results of the main conversation go to a relay only. The bridge to
    /// claude.ai sends the calls alone.
    fn rc_mirror_result(&self, id: &str, content: &str, is_error: bool, uuid: Option<&str>) {
        if !self.rc.endpoint.is_relay() {
            return;
        }
        if let (Some(cse), Some(bridge)) = (self.rc_session(), self.rc.bridge.as_ref()) {
            bridge.steps(vec![Step::Events(vec![crate::bridge::relay_view::tool_result(&cse, id, content, is_error, uuid)])]);
        }
    }

    pub(super) fn rc_mirror_assistant(&mut self, message: &Message, id: &str, model: &str, usage: &Usage, raw: &Value) {
        let call_output = self.rc.call_output.take();
        let Some(turn) = self.rc.turn.as_mut() else { return };
        let mut usage = usage.clone();
        if let Some(output) = call_output {
            usage.output_tokens = output;
        }
        let usage = &usage;
        let content = serde_json::to_value(&message.content).unwrap_or(Value::Array(Vec::new()));
        turn.pending = Some((raw.clone(), id.to_string(), model.to_string(), content, usage.clone()));
        let text: Vec<&str> = message
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text, .. } if !text.trim().is_empty() => Some(text.as_str()),
                _ => None,
            })
            .collect();
        if !text.is_empty() {
            turn.last_text = text.join("\n");
        }
        turn.context_tokens = usage.input_tokens + usage.cache_creation_input_tokens + usage.cache_read_input_tokens;
        self.rc.measured = Some(turn.context_tokens);
        let totals = &mut self.rc.totals;
        totals[0] += usage.input_tokens;
        totals[1] += usage.output_tokens;
        totals[2] += usage.cache_read_input_tokens;
        totals[3] += usage.cache_creation_input_tokens;
    }

    pub(super) fn rc_mirror_stop(&mut self, stop_reason: &str) {
        let Some(cse) = self.rc_session() else { return };
        let window = crate::config::context_window(&self.model);
        let Some(turn) = self.rc.turn.as_mut() else { return };
        let Some((raw, id, model, content, usage)) = turn.pending.take() else { return };
        turn.calls += 1;
        turn.stop_reason = Some(stop_reason.to_string());
        let event = repl::assistant_event(
            &cse,
            &raw,
            &id,
            &model,
            content,
            Some(stop_reason),
            &usage,
            turn.remote.as_deref(),
        );
        let Some(bridge) = self.rc.bridge.as_ref() else { return };
        if turn.remote.is_some() {
            let mut events = Vec::new();
            if !turn.user_sent {
                turn.user_sent = true;
                events.push(repl::user_event(&cse, &turn.text, &turn.uuid));
            }
            events.push(event);
            bridge.steps(vec![
                Step::Events(events),
                Step::Put(json!({"external_metadata": {"context_usage": {"used_tokens": turn.context_tokens, "max_tokens": window}}})),
            ]);
        } else {
            // The worker's last summary is cleared as the first answer
            // arrives; each answer then goes up as it lands.
            let mut steps = Vec::new();
            if turn.calls == 1 {
                steps.push(Step::Put(json!({"external_metadata": {"post_turn_summary": null, "recap": null}})));
            }
            steps.push(Step::Events(vec![event]));
            bridge.steps(steps);
        }
    }

    pub(super) fn rc_turn_finished(&mut self, termination: crate::agent::TurnTermination, error: Option<&str>) {
        let Some(turn) = self.rc.turn.take() else { return };
        let Some(cse) = self.rc_session() else { return };
        let state = if self.rc.reports_state(&turn) { self.rc.turn_end_state(crate::session_state::holds_running(&self.rt)) } else { None };
        let Some(bridge) = self.rc.bridge.as_ref() else { return };
        let window = crate::config::context_window(&self.model);
        let profile = self.rc.profile.clone().unwrap_or_else(|| self.rc_profile());
        let [input, output, cache_read, cache_write] = self.rc.totals;
        let (summary, result) = remote_turn_closure(
            &cse, turn.remote.as_deref(), turn.calls.max(1), turn.stop_reason.as_deref(),
            &turn.last_text, termination, error,
        );
        crate::terminal_io::program_status::post_turn_summary(summary.get("status_detail").and_then(Value::as_str).map(str::to_string));
        let mut put = state.unwrap_or_else(|| json!({}));
        for (key, value) in [
            ("cumulative_input_tokens", input),
            ("cumulative_output_tokens", output),
            ("cumulative_cache_read_tokens", cache_read),
            ("cumulative_cache_write_tokens", cache_write),
        ] {
            put["internal_metadata"][key] = json!(value);
        }
        if turn.remote.is_some() {
            let mut events = Vec::new();
            if !turn.user_sent {
                events.push(repl::user_event(&cse, &turn.text, &turn.uuid));
            }
            events.push(result);
            put["external_metadata"] = json!({"post_turn_summary": summary});
            bridge.steps(vec![
                Step::Events(events),
                Step::Put(put),
                Step::Events(vec![profile.init_event(&cse)]),
            ]);
        } else {
            put["external_metadata"] = json!({
                "context_usage": {"used_tokens": turn.context_tokens, "max_tokens": window},
                "post_turn_summary": summary,
            });
            bridge.steps(vec![
                Step::Put(put),
                Step::Events(vec![result]),
                Step::Events(vec![profile.init_event(&cse)]),
            ]);
        }
    }

    fn rc_interrupt(&mut self, is_no_stop: bool, spares_background_tasks: bool, source: &'static str) {
        if !is_no_stop {
            crate::tools::bash::stop_main_shells(&self.rt);
        }
        if self.streaming {
            crate::interrupt_hook::note(crate::interrupt_hook::Label::client(source));
            self.rt.abort.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        if spares_background_tasks {
            return;
        }
        if !is_no_stop {
            self.rt.hold_notification_turns(true);
        }
        let source = if is_no_stop { crate::tools::task::StopSource::Service } else { crate::tools::task::StopSource::Client };
        let stopped = self.stop_background_agents(Some(source));
        if let Some(notice) = remote_stop_notice(&stopped) {
            self.push_notice(notice);
        }
    }

    fn rc_set_model(&mut self, request_id: String, model: Option<String>) {
        use crate::model::access;
        let now = |answer: Result<(), String>| {
            repl::answer_set_model(&request_id, repl::SetModelAnswer::Now(answer));
        };
        let default = model.as_deref().is_none_or(|name| name.trim().eq_ignore_ascii_case("default"));
        if default {
            if let Some(refusal) = access::default_refusal(&crate::agent::default_model(), access::Moment::Switch) {
                return now(Err(refusal));
            }
        }
        let mut value = model.filter(|_| !default);
        if value.as_deref().is_some_and(|name| name.trim().is_empty()) {
            return now(Err("Model \"(unrecognized model name)\" is not a recognized model id. Run /model to see available models.".into()));
        }
        let mut stepped_from = None;
        if let Some(requested) = value.clone() {
            let typed = requested.trim().to_lowercase();
            let family = ["opus", "sonnet", "haiku", "fable"].contains(&typed.trim_end_matches("[1m]"));
            let exempt = !family && access::resolved_id(&requested) == access::resolved_id(&crate::agent::default_model());
            if !exempt && !access::permitted(&requested) {
                match access::step_down(&requested) {
                    Some(stepped) => {
                        stepped_from = Some(requested);
                        value = Some(stepped);
                    }
                    None => {
                        let text = access::restricted_text(&requested, &self.session_model());
                        let note = Notification::text(format!("model-restricted-bridge-{requested}"), text.clone(), None, Priority::Immediate);
                        self.notifications.add(note, Instant::now());
                        return now(Err(text));
                    }
                }
            }
        }
        let resolved = value.as_deref().map_or_else(crate::agent::default_model, crate::requested_model_id);
        let hooked = crate::model_switch::asked(&self.rt) && !self.switch_asks(value.as_deref(), &resolved, "sdk").is_empty();
        if !hooked && self.rc.model_switches.is_empty() {
            self.rc_land_model(value, resolved, stepped_from);
            return now(Ok(()));
        }
        self.rc.model_switches.push_back(RcModelSwitch { request_id, value, resolved, stepped_from, task: None });
    }

    fn rc_service_model_switches(&mut self) {
        if self.rc.model_switches.front().is_some_and(|head| head.task.as_ref().is_some_and(|task| task.is_finished())) {
            let Some(mut head) = self.rc.model_switches.pop_front() else { return };
            super::frame_clock::changed();
            let verdict = head.task.take().and_then(futures_util::FutureExt::now_or_never).and_then(Result::ok);
            self.rc_settle_model_switch(head, verdict);
        }
        let Some((value, resolved)) =
            self.rc.model_switches.front().filter(|head| head.task.is_none()).map(|head| (head.value.clone(), head.resolved.clone()))
        else {
            return;
        };
        let asks = self.switch_asks(value.as_deref(), &resolved, "sdk");
        let task = tokio::spawn(crate::model_switch::ask(self.rt.hooks.clone(), asks));
        if let Some(head) = self.rc.model_switches.front_mut() {
            head.task = Some(task);
        }
    }

    fn rc_settle_model_switch(&mut self, switch: RcModelSwitch, verdict: Option<crate::model_switch::Verdict>) {
        let answer = match verdict {
            None => Err("Model switch failed".to_string()),
            Some(verdict) if !matches!(verdict.decision, crate::model_switch::Decision::Proceed) => {
                let text = crate::sdk_control::session::hook_refusal(&verdict);
                let note = Notification::text("model-switch-blocked", text.clone(), Some(Tone::Warning), Priority::Immediate);
                self.notifications.add(note, Instant::now());
                Err(text)
            }
            Some(verdict) => {
                let notices: Vec<String> = verdict.messages.iter().map(|message| crate::model_switch::hook_text(message)).collect();
                if !notices.is_empty() {
                    let note = Notification::text("model-switch-hook-note", notices.join(" \u{b7} "), None, Priority::Immediate);
                    self.notifications.add(note, Instant::now());
                }
                self.rc_land_model(switch.value, switch.resolved, switch.stepped_from);
                Ok(notices)
            }
        };
        repl::answer_set_model(&switch.request_id, repl::SetModelAnswer::Hooked(answer));
    }

    fn rc_land_model(&mut self, value: Option<String>, resolved: String, stepped_from: Option<String>) {
        if let (Some(from), Some(to)) = (&stepped_from, &value) {
            let note = Notification::text(format!("model-restricted-bridge-{from}"), crate::model::access::restricted_text(from, to), None, Priority::Immediate);
            self.notifications.add(note, Instant::now());
        }
        self.note_switch_source(value.as_deref(), &resolved, "sdk");
        let was = crate::fast_mode::session_on();
        let suffix = self.adopt_model(value.as_deref().unwrap_or(""), &resolved, false);
        if let Some(text) = repl::fast_mode_notice(was, crate::fast_mode::session_on(), suffix) {
            let note = Notification::text("model-switch-fast-mode", text, None, Priority::Immediate).timeout(Duration::from_millis(3000));
            self.notifications.add(note, Instant::now());
        }
    }
}

pub(super) fn item_lines(item: &UiItem, width: u16, theme: &Theme, lines: &mut Vec<Line<'static>>) {
    match item {
        UiItem::RemoteStatus { url } => {
            if !lines.is_empty() {
                lines.push(Line::from(""));
            }
            let lead = repl::ACTIVE_LEAD.chars().count();
            let tail = lead + repl::ACTIVE_TAIL.chars().count();
            let text = format!("{}{}{url}", repl::ACTIVE_LEAD, repl::ACTIVE_TAIL);
            let link = crate::ansi::register_link(url).map(crate::ansi::link_style);
            let mut offset = 0;
            for row in super::wrap_words(&text, (width as usize).saturating_sub(2)) {
                let mut spans = vec![Span::raw("  ")];
                let chars: Vec<char> = row.chars().collect();
                let mut start = 0;
                while start < chars.len() {
                    let at = offset + start;
                    let (end, style) = if at < lead {
                        ((lead - offset).min(chars.len()), Style::default())
                    } else if at < tail {
                        ((tail - offset).min(chars.len()), theme.dim_style())
                    } else {
                        (chars.len(), link.map_or(theme.dim_style(), |link| theme.dim_style().patch(link)))
                    };
                    spans.push(Span::styled(chars[start..end].iter().collect::<String>(), style));
                    start = end;
                }
                offset += chars.len();
                if text.chars().nth(offset) == Some(' ') {
                    offset += 1;
                }
                lines.push(Line::from(spans));
            }
        }
        UiItem::Warning(text) | UiItem::SystemInfo(text) | UiItem::SystemNote(text) => {
            let reader = super::panel::screen_reader_mode();
            if !lines.is_empty() && !reader {
                lines.push(Line::from(""));
            }
            let glyph = if matches!(item, UiItem::SystemNote(_)) { theme.dim_style() } else { Style::default().fg(theme.warning) };
            let body = theme.dim_style().add_modifier(ratatui::style::Modifier::ITALIC);
            let mut first = true;
            for line in text.trim().split('\n') {
                let line = line.strip_suffix('\r').unwrap_or(line);
                if line.is_empty() && !first {
                    lines.push(Line::default());
                    continue;
                }
                for row in super::misc_panels::wrap_ansi(line, (width as usize).saturating_sub(10), false) {
                    let mut spans = if reader {
                        if first && matches!(item, UiItem::Warning(_) | UiItem::SystemInfo(_)) { vec![Span::raw("warning: ")] } else { Vec::new() }
                    } else if first {
                        vec![Span::styled("\u{2237}", glyph), Span::raw(" ")]
                    } else {
                        vec![Span::raw("  ")]
                    };
                    first = false;
                    spans.push(Span::styled(row, body));
                    lines.push(Line::from(spans));
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod system_mark_tests {
    use super::*;
    use ratatui::style::Modifier;

    #[test]
    fn warnings_and_notices_start_with_the_mark() {
        let theme = Theme::for_name_with_color_level("dark", 3);
        let body = theme.dim_style().add_modifier(Modifier::ITALIC);
        let mut lines = Vec::new();
        item_lines(&UiItem::Warning("Unknown command: /nope".into()), 80, &theme, &mut lines);
        let row = &lines[0];
        assert_eq!(row.spans.iter().map(|span| span.content.as_ref()).collect::<String>(), "\u{2237} Unknown command: /nope");
        assert_eq!(row.spans[0].style.fg, Some(theme.warning));
        assert!(row.spans[2..].iter().filter(|span| !span.content.trim().is_empty()).all(|span| span.style == body));
        let mut lines = Vec::new();
        super::super::misc_panels::notice_lines("Auto-mode setup is running", 80, &theme, &mut lines);
        assert_eq!(lines[0].spans[0].content.as_ref(), "\u{2237}");
        assert_eq!(lines[0].spans[0].style, theme.dim_style());
        assert!(lines[0].spans[2..].iter().filter(|span| !span.content.trim().is_empty()).all(|span| span.style == body));
    }
}

#[cfg(test)]
mod read_by_number_tests {
    use super::*;

    #[tokio::test]
    async fn remote_reconnect_adopts_the_saved_title_instead_of_the_placeholder() {
        let cwd = std::env::temp_dir().join(format!("rc-title-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        let (mut app, _events) = App::for_test(&cwd);
        app.session_titles.custom = Some("old".into());
        app.rc_adopt_title("mobile".into());
        assert_eq!(app.session_titles.shown(), Some("mobile"));
        assert_eq!(app.title.as_deref(), Some("mobile"));
        assert!(app.title_hold);
        std::fs::remove_dir_all(cwd).unwrap();
    }

    #[tokio::test]
    async fn remote_stop_all_blocks_a_late_idle_turn() {
        let cwd = std::env::temp_dir().join(format!("rc-late-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        let (mut app, _events) = App::for_test(&cwd);
        app.rc_interrupt(false, false, "user");
        app.rt.push_notification("late".into(), json!({"kind":"task-notification"}));
        app.service_idle_notifications();
        assert!(app.pending_submission.is_none());
        assert_eq!(app.rt.waiting_notification_texts(), ["late"]);
        std::fs::remove_dir_all(cwd).unwrap();
    }

    #[tokio::test]
    async fn double_interrupt_dismisses_remote_consent_without_enabling() {
        let cwd = std::env::temp_dir().join(format!("rc-interrupt-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        let (mut app, _events) = App::for_test(&cwd);
        for ch in ['c', 'd'] {
            app.rc_ask_consent(String::new());
            let key = KeyEvent::new(KeyCode::Char(ch), crossterm::event::KeyModifiers::CONTROL);
            app.handle_key(key).await.unwrap();
            assert!(app.rc.dialog.is_some());
            app.handle_key(key).await.unwrap();
            assert!(app.rc.dialog.is_none() && !app.rc_on());
        }
        let _ = std::fs::remove_dir_all(cwd);
    }

    #[tokio::test]
    async fn declining_or_escaping_remote_consent_keeps_the_bridge_off() {
        let cwd = std::env::temp_dir().join(format!("rc-consent-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        let (mut app, _events) = App::for_test(&cwd);
        let key = |code| KeyEvent::new(code, crossterm::event::KeyModifiers::NONE);
        app.rc_ask_consent(String::new());
        app.rc_key(key(KeyCode::Down));
        app.rc_key(key(KeyCode::Enter));
        assert!(app.rc.dialog.is_none() && !app.rc_on());
        app.rc_ask_consent(String::new());
        assert!(matches!(app.rc.dialog, Some(Dialog::Confirm { sel: 0, .. })));
        app.rc_key(key(KeyCode::Esc));
        assert!(app.rc.dialog.is_none() && app.rc.bridge.is_none());
        let _ = std::fs::remove_dir_all(cwd);
    }

    #[tokio::test]
    async fn account_switch_dismisses_pending_consent_and_drops_old_session_actions() {
        let cwd = std::env::temp_dir().join(format!("rc-account-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        let (mut app, _events) = App::for_test(&cwd);
        app.rc.dialog = Some(Dialog::Confirm {
            sel: 1, name: String::new(), owner: repl::Owner { account: Some("a".into()), organization: None }, relay: None,
        });
        app.rc_key(KeyEvent::new(KeyCode::Up, crossterm::event::KeyModifiers::NONE));
        assert!(matches!(app.rc.dialog, Some(Dialog::Confirm { sel: 0, .. })));
        assert!(!app.rc_on());
        assert!(!app.rc_account_switched());
        assert!(app.rc.dialog.is_none());
        app.rc.phase = Phase::Active { cse: "cse_old".into(), url: "old".into() };
        app.rc.dialog = Some(Dialog::Connected { sel: 1, qr: true });
        app.rc.model_switches.push_back(RcModelSwitch {
            request_id: "old".into(), value: None, resolved: "old".into(), stepped_from: None, task: None,
        });
        app.items.push(UiItem::RemoteStatus { url: "old".into() });
        assert!(app.rc_account_switched());
        assert!(!app.rc_on());
        assert!(app.rc.dialog.is_none() && app.rc.model_switches.is_empty());
        assert!(!app.items.iter().any(|item| matches!(item, UiItem::RemoteStatus { .. })));
        let _ = std::fs::remove_dir_all(cwd);
    }

    #[tokio::test]
    async fn a_screen_reader_reads_the_connected_options_by_number() {
        let cwd = crate::platform::canonicalize(&std::env::temp_dir()).unwrap().join(format!("rc-read-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        let (mut app, _events) = App::for_test(&cwd);
        app.rc.phase = Phase::Active { cse: "cse_1".into(), url: "https://claude.ai/code/session_1".into() };
        app.rc.dialog = Some(Dialog::Connected { sel: 2, qr: false });
        super::super::panel::set_screen_reader(Some(true));
        let shown: Vec<String> = app
            .rc_dialog_lines(80, 40)
            .expect("the dialog is open")
            .iter()
            .map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect())
            .collect();
        for want in ["  1. Disconnect this session", "  2. Show QR code, Scan with your phone to open this session", "  3. Continue", "  Select with numbers [1-3]. Then Enter to submit:"] {
            assert!(shown.iter().any(|line| line == want), "{want:?} in {shown:?}");
        }
        let key = |code| KeyEvent::new(code, crossterm::event::KeyModifiers::NONE);
        assert!(app.rc_key(key(KeyCode::Up)));
        assert!(matches!(app.rc.dialog, Some(Dialog::Connected { sel: 2, .. })), "arrows move nothing");
        app.rc_key(key(KeyCode::Char('2')));
        app.rc_key(key(KeyCode::Enter));
        super::super::panel::set_screen_reader(None);
        assert!(matches!(app.rc.dialog, Some(Dialog::Connected { sel: 1, qr: true })));
    }
}

#[cfg(test)]
mod relay_tests {
    use super::*;
    use crate::relay::testing::{start_relay, TOKEN};

    fn press(app: &mut App, code: KeyCode) {
        assert!(app.rc_key(KeyEvent::new(code, crossterm::event::KeyModifiers::NONE)));
    }

    /// Runs the session's service until `done`.
    async fn serve_until(app: &mut App, what: &str, done: impl Fn(&App) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !done(app) {
            assert!(Instant::now() < deadline && !matches!(app.rc.phase, Phase::Failed), "no {what}: {:?}", app.rc.notice);
            app.rc_service().await;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Gives the app a stored conversation of one prompt, and its file.
    fn with_conversation(app: &mut App, cwd: &std::path::Path) -> std::path::PathBuf {
        let session = crate::session::Session::create(cwd, "claude-opus-5-5", None, None).unwrap();
        let path = session.path.clone();
        let row = json!({"type": "user", "uuid": "00000000-0000-4000-8000-000000000001", "message": {"role": "user", "content": "asked before"}});
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, format!("{row}\n")).unwrap();
        *app.rt.session.lock().unwrap() = Some(session);
        path
    }

    // The reason for the relay: a person with an API key and another address
    // for the API has no Remote Control at claude.ai.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_person_without_a_claude_ai_login_connects_to_the_relay() {
        const TEST: &str = "tui::remote_control::relay_tests::a_person_without_a_claude_ai_login_connects_to_the_relay";
        if !crate::runtime_env::alone(TEST) {
            return;
        }
        let relay = start_relay().await;
        let dir = crate::util::test_kit::scratch("rc-relay");
        crate::runtime_env::set_var("CLAUDE_CONFIG_DIR", &dir);
        crate::runtime_env::set_var("ANTHROPIC_API_KEY", "an-example-api-key");
        crate::runtime_env::set_var("ANTHROPIC_BASE_URL", "http://127.0.0.1:1");
        std::fs::write(dir.join("settings.json"), json!({"mikmikRelayUrl": relay.url(), "mikmikRelayToken": TOKEN}).to_string()).unwrap();
        crate::config::load_settings(&dir, None, Some("user"), false);
        assert!(crate::cloud::remote_control_refusal().await.is_some(), "claude.ai itself stays closed");

        let (mut app, _events) = App::for_test(&dir);
        let transcript = with_conversation(&mut app, &dir);
        app.rc_command("").await;
        assert!(matches!(&app.rc.dialog, Some(Dialog::Confirm { relay: Some(url), .. }) if *url == relay.url()));
        assert!(relay.relay.sessions().is_empty(), "nothing connects before the person agrees");
        press(&mut app, KeyCode::Enter);
        serve_until(&mut app, "connection", |app| matches!(app.rc.phase, Phase::Active { .. })).await;
        let id = app.rc_session().unwrap();
        serve_until(&mut app, "history", |_| relay.relay.shown(&id).contains("asked before")).await;

        app.rc_command("").await;
        press(&mut app, KeyCode::Up);
        press(&mut app, KeyCode::Enter);
        serve_until(&mut app, "pairing code", |app| matches!(app.rc.pair, PairState::Ready(_))).await;
        let Phase::Active { url, .. } = &app.rc.phase else { panic!("not connected") };
        let qr = app.rc_qr_text(url).unwrap();
        assert!(qr.starts_with(&format!("{}/#pair=", relay.url())) && qr.ends_with(&format!("&session={id}")), "{qr}");

        // Claude Code reads these files too, and the session means nothing there.
        let shared: Value = serde_json::from_slice(&std::fs::read(dir.join(".claude.json")).unwrap()).unwrap();
        assert_eq!(shared["mikmikRelaySeen"], relay.url());
        assert_eq!((shared.get("remoteDialogSeen"), shared.get("replBridgePlaceholders")), (None, None));
        assert!(!std::fs::read_to_string(transcript).unwrap().contains("bridge-session"));

        app.rc_disconnect();
        serve_until(&mut app, "end of the session", |_| relay.relay.sessions().is_empty()).await;
        app.rc_command("").await;
        assert!(app.rc_on() && app.rc.dialog.is_none(), "the person agreed to this relay before");
    }

    fn from_the_phone(text: &str) -> Inbound {
        Inbound { event_id: "event-1".into(), uuid: Some(uuid::Uuid::new_v4().to_string()), text: text.into(), author: Author::Human, typed: true, routine: None, resolving: None }
    }

    // Plan: the phone shows whether the session works, and its Stop button
    // depends on that. Only the session can tell it to a relay.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_turn_from_the_phone_tells_the_relay_that_it_runs_and_ends() {
        const TEST: &str = "tui::remote_control::relay_tests::a_turn_from_the_phone_tells_the_relay_that_it_runs_and_ends";
        if !crate::runtime_env::alone(TEST) {
            return;
        }
        let relay = start_relay().await;
        let dir = crate::util::test_kit::scratch("rc-relay-state");
        crate::runtime_env::set_var("CLAUDE_CONFIG_DIR", &dir);
        crate::runtime_env::set_var("ANTHROPIC_API_KEY", "an-example-api-key");
        crate::runtime_env::set_var("ANTHROPIC_BASE_URL", "http://127.0.0.1:1");
        std::fs::write(dir.join("settings.json"), json!({"mikmikRelayUrl": relay.url(), "mikmikRelayToken": TOKEN}).to_string()).unwrap();
        crate::config::load_settings(&dir, None, Some("user"), false);
        let (mut app, _events) = App::for_test(&dir);
        app.rc_command("").await;
        press(&mut app, KeyCode::Enter);
        serve_until(&mut app, "connection", |app| matches!(app.rc.phase, Phase::Active { .. })).await;

        let shows = |status: &str| relay.relay.sessions()[0]["status"] == status;
        app.rc.dispatching = Some(from_the_phone("hello"));
        app.rc_mirror_user("hello");
        serve_until(&mut app, "running state", |_| shows("running")).await;
        let turn = app.rc.turn.as_ref().unwrap();
        assert!(!RcState::default().reports_state(turn), "claude.ai knows the turns that it starts");
        app.rc_turn_finished(crate::agent::TurnTermination::Completed, None);
        serve_until(&mut app, "idle state", |_| shows("idle")).await;
    }

    // After `--resume` the model must read the same message that it read when
    // the phone sent it: the photo, the text and the note about the photo.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_photo_from_the_phone_and_its_text_are_in_the_session_file() {
        const TEST: &str = "tui::remote_control::relay_tests::a_photo_from_the_phone_and_its_text_are_in_the_session_file";
        if !crate::runtime_env::alone(TEST) {
            return;
        }
        let dir = crate::util::test_kit::scratch("rc-photo");
        crate::runtime_env::set_var("CLAUDE_CONFIG_DIR", &dir);
        crate::runtime_env::set_var("ANTHROPIC_API_KEY", "an-example-api-key");
        crate::runtime_env::set_var("ANTHROPIC_BASE_URL", "http://127.0.0.1:1");
        let (mut app, _events) = App::for_test(&dir);
        let mut session = crate::session::Session::create(&dir, "claude-opus-5-5", None, None).unwrap();
        session.record_user_prompt_recorded("asked before", "default", true);
        let path = session.path.clone();
        *app.rt.session.lock().unwrap() = Some(session);

        let photo = json!({"type": "image", "source": {"type": "base64", "media_type": "image/png",
            "data": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+/aXkAAAAASUVORK5CYII="}});
        let note = "<system-reminder>\nThe attached image is also saved at \"/a.png\".\n</system-reminder>";
        let files = crate::bridge::attachments::Resolved {
            prefix: String::new(),
            images: vec![serde_json::from_value(photo.clone()).unwrap()],
            reminders: vec![note.to_string()],
        };
        app.rc_submit_inbound(from_the_phone("What is in this photo?"), Some(files));

        let loaded = crate::session::read_session(&path).unwrap();
        let blocks: Vec<Value> = loaded.messages.iter().flat_map(|message| &message.content).map(|block| json!(block)).collect();
        let at = blocks.iter().position(|block| *block == photo).unwrap_or_else(|| panic!("no photo in {blocks:?}"));
        assert_eq!(blocks[at + 1..at + 3], [json!({"type": "text", "text": "What is in this photo?"}), json!({"type": "text", "text": note})]);
        let rows = crate::session::shared_rows(&path);
        let row = rows.iter().find(|row| row.to_string().contains("What is in this photo?")).unwrap();
        assert!(row["isMeta"] != true && !row.to_string().contains("system-reminder"), "the note is not part of what the person wrote: {row}");
    }
}

#[cfg(test)]
mod idle_hold_tests {
    use super::*;

    #[test]
    fn a_turn_ending_under_background_work_stays_running_until_the_work_is_done() {
        let idle = json!({"worker_status": "idle", "requires_action_details": null, "internal_metadata": {"reply_degraded": false}});
        let mut rc = RcState::default();
        assert_eq!(rc.turn_end_state(false), Some(idle.clone()));
        assert_eq!(rc.idle_at_rest(false), None, "nothing is owed");

        assert_eq!(rc.turn_end_state(true), None, "the session stays running");
        assert_eq!(rc.idle_at_rest(true), None, "still held");
        assert_eq!(rc.idle_at_rest(false), Some(idle));
        assert_eq!(rc.idle_at_rest(false), None, "owed once");
    }
}
