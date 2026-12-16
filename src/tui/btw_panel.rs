use std::cell::Cell;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, Once};
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use regex::Regex;

use super::markdown::Theme;
use super::{App, UiItem};
use crate::api::{ContentBlock, Message};

pub(crate) const PREAMBLE: &str = "<system-reminder>This is a side question from the user. You must answer this question directly in a single response.\n\nIMPORTANT CONTEXT:\n- You are a separate, lightweight agent spawned to answer this one question\n- The main agent is NOT interrupted - it continues working independently in the background\n- You share the conversation context but are a completely separate instance\n- Do NOT reference being interrupted or what you were \"previously doing\" - that framing is incorrect\n\nCRITICAL CONSTRAINTS:\n- You have NO tools available - you cannot read files, run commands, search, or take any actions\n- Do NOT write tool calls or tool output as text (for example invoke or function_calls XML blocks) - nothing you write here is executed; if answering would need reading files, running commands, or searching, say that can't be checked from a side question and suggest asking in the main conversation\n- This is a one-off response - there will be no follow-up turns\n- You can ONLY provide information based on what you already know from the conversation context\n- NEVER say things like \"Let me try...\", \"I'll now...\", \"Let me check...\", or promise to take any action\n- If you don't know the answer, say so - do not offer to look it up or investigate\n\nSimply answer the question with the information you have.</system-reminder>\n\n";
const USAGE: &str = "Usage: /btw <your question>";
const TOOL_TEXT_NOTE: &str = "_/btw can't run tools: any tool calls or tool output shown above were not executed and may not reflect your actual files or data. Ask in the main conversation to check._";
const TOOL_TEXT_OMITTED: &str = "(That answer wrote tool calls as text. Nothing was executed, so it is omitted here.)";
const CUT_OFF_OMITTED: &str = "(That answer was cut off before it finished, so it is omitted here.)";
const TRIED_TAIL: &str = " instead of answering directly. Try rephrasing or ask in the main conversation.)";
const HISTORY_CAP: usize = 20;
const LISTED: usize = 5;
const SCROLL_STEP: usize = 3;
const CHROME_ROWS: usize = 11;
const BODY_FLOOR: usize = 5;
const COPIED_FOR: Duration = Duration::from_secs(2);

static TOOL_TEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"<(?:antml:)?(?:function_calls>|invoke name=)|</(?:antml:)?(?:function_calls|invoke)>").expect("tool text pattern")
});

#[derive(Clone)]
pub(super) struct Exchange {
    id: u64,
    question: String,
    response: String,
    fallback_notice: Option<String>,
    agent_id: Option<String>,
    made_on: Option<String>,
}

static HISTORY: Mutex<(Vec<Exchange>, u64)> = Mutex::new((Vec::new(), 0));

fn history() -> Vec<Exchange> {
    HISTORY.lock().unwrap_or_else(|error| error.into_inner()).0.clone()
}

fn made_on() -> Option<String> {
    crate::policy_limits::currently_tainted("ldr").then(crate::policy_limits::principal_identity).filter(|identity| !identity.is_empty())
}

fn prune_made_on() {
    if !crate::flags::on("tengu_mellow_petal") {
        return;
    }
    let now = made_on();
    HISTORY.lock().unwrap_or_else(|error| error.into_inner()).0.retain(|exchange| exchange.made_on.is_none() || exchange.made_on == now);
}

fn append(question: &str, response: &str, fallback_notice: Option<&str>, agent_id: Option<&str>) {
    let made_on = made_on();
    let mut guard = HISTORY.lock().unwrap_or_else(|error| error.into_inner());
    guard.1 += 1;
    let id = guard.1;
    guard.0.push(Exchange {
        id,
        question: question.to_string(),
        response: response.to_string(),
        fallback_notice: fallback_notice.map(str::to_string),
        agent_id: agent_id.map(str::to_string),
        made_on,
    });
    let excess = guard.0.len().saturating_sub(HISTORY_CAP);
    guard.0.drain(..excess);
}

fn forget(ids: &[u64]) {
    HISTORY.lock().unwrap_or_else(|error| error.into_inner()).0.retain(|exchange| !ids.contains(&exchange.id));
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Owner {
    Question(u64),
    Panel(u64),
    Exchange(u64),
    History,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Watch {
    Panel,
    SteppedAside,
    Unwatched,
}

pub(super) struct InFlight {
    id: u64,
    question: String,
    agent_id: Option<String>,
    retry: RetrySlot,
    settled: Mutex<Option<Option<Settled>>>,
    watch: Mutex<Watch>,
    landed: AtomicBool,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

struct Shelf {
    in_flight: Vec<Arc<InFlight>>,
    reopen: Option<HashSet<Owner>>,
    away: bool,
    due: bool,
    queued: bool,
    present: bool,
    went_away: u64,
}

static SHELF: Mutex<Shelf> = Mutex::new(Shelf { in_flight: Vec::new(), reopen: None, away: false, due: false, queued: false, present: true, went_away: 0 });
static NEXT_ID: AtomicU64 = AtomicU64::new(1);
static LISTEN: Once = Once::new();

fn shelf() -> MutexGuard<'static, Shelf> {
    SHELF.lock().unwrap_or_else(|error| error.into_inner())
}

fn next_id() -> u64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

fn away() -> bool {
    crate::bg_rv::unattended() || crate::bg_rv::background_session() && crate::bg_rv::detached_since_last_attach()
}

fn listen() {
    LISTEN.call_once(|| {
        shelf().present = !away();
        crate::bg_rv::on_attach_change(attach_changed);
    });
}

fn attach_changed() {
    let now_away = away();
    let detached = crate::bg_rv::detached_since_last_attach();
    let unattended = crate::bg_rv::unattended();
    if note_change(&mut shelf(), now_away, detached, unattended) {
        crate::tui::wake();
    }
}

fn note_change(shelf: &mut Shelf, now_away: bool, detached: bool, unattended: bool) -> bool {
    if shelf.present && now_away {
        shelf.went_away += 1;
    }
    shelf.present = !now_away;
    if shelf.reopen.is_none() {
        return false;
    }
    if detached {
        shelf.away = true;
    }
    if unattended {
        shelf.away = true;
        return false;
    }
    if !shelf.away {
        return false;
    }
    shelf.away = false;
    shelf.due = true;
    true
}

fn arm(owner: Owner, away: bool) {
    listen();
    arm_in(&mut shelf(), owner, away);
}

fn arm_in(shelf: &mut Shelf, owner: Owner, away: bool) {
    shelf.reopen.get_or_insert_with(HashSet::new).insert(owner);
    if away {
        shelf.away = true;
    }
}

fn clear_reopen(shelf: &mut Shelf, owner: Option<Owner>) {
    let Some(owners) = shelf.reopen.as_mut() else {
        shelf.away = false;
        return;
    };
    if let Some(owner) = owner {
        owners.remove(&owner);
        if !owners.is_empty() {
            return;
        }
    }
    shelf.reopen = None;
    shelf.away = false;
}

fn stand_down(owner: Owner) {
    let answered = !HISTORY.lock().unwrap_or_else(|error| error.into_inner()).0.is_empty();
    let mut shelf = shelf();
    clear_reopen(&mut shelf, Some(owner));
    if shelf.in_flight.is_empty() && !answered {
        shelf.queued = false;
    }
}

fn set_in_flight(flight: &Arc<InFlight>) {
    let mut shelf = shelf();
    if !shelf.in_flight.iter().any(|held| Arc::ptr_eq(held, flight)) {
        shelf.in_flight.push(flight.clone());
    }
}

fn clear_in_flight(id: u64) {
    shelf().in_flight.retain(|held| held.id != id);
}

fn in_flight_top() -> Option<Arc<InFlight>> {
    shelf().in_flight.last().cloned()
}

fn dequeue_reopen() {
    shelf().queued = false;
}

impl InFlight {
    fn new(question: String, agent_id: Option<String>, watch: Watch) -> Arc<InFlight> {
        Arc::new(InFlight {
            id: next_id(),
            question,
            agent_id,
            retry: RetrySlot::default(),
            settled: Mutex::new(None),
            watch: Mutex::new(watch),
            landed: AtomicBool::new(false),
            task: Mutex::new(None),
        })
    }

    fn watch(&self) -> Watch {
        *self.watch.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn set_watch(&self, watch: Watch) {
        *self.watch.lock().unwrap_or_else(|error| error.into_inner()) = watch;
    }

    fn running(&self) -> bool {
        self.settled.lock().unwrap_or_else(|error| error.into_inner()).is_none()
    }

    fn start(self: &Arc<Self>, rt: Arc<crate::tools::Runtime>, opts: crate::agent::RunOptions, messages: Vec<Message>, earlier: Vec<Exchange>) {
        let flight = self.clone();
        let task = tokio::spawn(async move {
            let settled = ask(rt, opts, messages, earlier, flight.question.clone(), flight.retry.clone()).await;
            flight.finish(Some(settled));
        });
        *self.task.lock().unwrap_or_else(|error| error.into_inner()) = Some(task);
    }

    fn cancel(&self) {
        if let Some(task) = self.task.lock().unwrap_or_else(|error| error.into_inner()).take() {
            task.abort();
        }
        self.finish(None);
    }

    fn finish(&self, settled: Option<Settled>) {
        {
            let mut slot = self.settled.lock().unwrap_or_else(|error| error.into_inner());
            if slot.is_some() {
                return;
            }
            *slot = Some(settled.clone());
        }
        if let Some(Ok((response, false, notice))) = &settled {
            append(&self.question, response, notice.as_deref(), self.agent_id.as_deref());
            self.landed.store(true, Ordering::SeqCst);
        }
        let watch = self.watch();
        if watch != Watch::Unwatched {
            let outcome = match &settled {
                None => "cancelled",
                Some(Err(_)) => "error",
                Some(Ok(_)) => "answer",
            };
            let aside = if watch == Watch::SteppedAside { " (panel had stepped aside)" } else { "" };
            crate::skills::debug_log_line(&format!("[btw] side question settled: {outcome}{aside}"));
        }
        clear_in_flight(self.id);
        if !self.landed.load(Ordering::SeqCst) {
            let came = match &settled {
                None => "was cancelled",
                Some(Err(_)) => "failed",
                Some(Ok(_)) => "came back synthetic",
            };
            match (watch, &settled) {
                (Watch::SteppedAside, Some(_)) => {
                    stand_down(Owner::Question(self.id));
                    crate::skills::debug_log_at("WARN", &format!("[btw] side question {came} after the panel stepped aside"));
                }
                (Watch::Unwatched, _) => {
                    stand_down(Owner::Question(self.id));
                    crate::skills::debug_log_at("WARN", &format!("[btw] unwatched side question {came}"));
                }
                _ => {}
            }
        }
        crate::tui::wake();
    }
}

type Settled = Result<(String, bool, Option<String>), String>;

const NO_RESULT_YET: &str = "[No result yet \u{2014} this call is still in progress in the main conversation (running, awaiting approval, or queued)]";
const NO_AGENT_PROMPT: &str = "[The start of this agent's transcript, with its prompt, is not available.]";

fn unanswered_calls(messages: &[Message]) -> Option<Message> {
    let last = messages.iter().rposition(|message| message.role == "assistant")?;
    let answered: std::collections::HashSet<&str> = messages
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.as_str()),
            _ => None,
        })
        .collect();
    let open: Vec<ContentBlock> = messages[last]
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolUse { id, .. } if !answered.contains(id.as_str()) => Some(ContentBlock::tool_result(id.clone(), NO_RESULT_YET, false)),
            _ => None,
        })
        .collect();
    (!open.is_empty()).then(|| Message::user_blocks(open))
}

fn noticed(notice: Option<&str>, response: &str) -> String {
    match notice {
        Some(notice) => format!("\u{26a0} {notice}\n\n{response}"),
        None => response.to_string(),
    }
}

fn notice_rows(notice: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let style = Style::default().fg(theme.warning).add_modifier(Modifier::BOLD);
    let mut out: Vec<Line<'static>> = super::misc_panels::wrap(notice, width.saturating_sub(2).max(1))
        .into_iter()
        .enumerate()
        .map(|(index, row)| {
            let lead = if index == 0 { Span::styled("\u{26a0} ", style) } else { Span::raw("  ") };
            Line::from(vec![lead, Span::styled(row, style)])
        })
        .collect();
    out.push(Line::default());
    out
}

#[derive(Clone, Copy, Debug)]
struct Retry {
    attempt: u32,
    max_retries: u32,
    at: Instant,
    status: Option<u16>,
}

type RetrySlot = std::sync::Arc<Mutex<Option<Retry>>>;

pub(super) fn answer_of(blocks: &[ContentBlock]) -> Option<(String, bool)> {
    let text = blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n\n")
        .trim()
        .to_string();
    let tried = blocks.iter().find_map(|block| match block {
        ContentBlock::ToolUse { name, .. } => Some(format!("(The model tried to call {name}{TRIED_TAIL}")),
        _ => None,
    });
    if !text.is_empty() {
        let mut parts = vec![text];
        if TOOL_TEXT.is_match(&parts[0]) {
            parts.push(TOOL_TEXT_NOTE.to_string());
        }
        parts.extend(tried);
        return Some((parts.join("\n\n"), false));
    }
    tried.map(|note| (note, true))
}

pub(super) fn prior_answer(response: &str) -> &str {
    if TOOL_TEXT.is_match(response) {
        TOOL_TEXT_OMITTED
    } else if response.ends_with(TRIED_TAIL) {
        CUT_OFF_OMITTED
    } else {
        response
    }
}

fn one_line(text: &str, width: usize) -> String {
    super::option_list::truncate(&text.split_whitespace().collect::<Vec<_>>().join(" "), width)
}

fn error_parts(error: &str) -> (&str, &str) {
    let bytes = error.as_bytes();
    for (index, byte) in bytes.iter().enumerate() {
        if *byte == b'\n' {
            return (&error[..index], &error[index + 1..]);
        }
        if matches!(byte, b'.' | b'!' | b'?') && bytes.get(index + 1) == Some(&b' ') {
            return (&error[..=index], error[index + 1..].trim_start());
        }
    }
    (error, "")
}

pub(super) enum KeyOutcome {
    Stay,
    Close,
    Fork { question: String, answer: String },
}

pub(super) struct Panel {
    question: String,
    answer: Option<(String, bool)>,
    notice: Option<String>,
    error: Option<String>,
    earlier: Vec<Exchange>,
    browsing: Option<usize>,
    scroll: usize,
    copied_at: Option<Instant>,
    pending: Option<Arc<InFlight>>,
    flight_id: Option<u64>,
    token: u64,
    dismissed: bool,
    stepped: bool,
    went_away_seen: u64,
    cadence: super::background::LeftCadence,
    retry: RetrySlot,
    body_rows: Cell<(usize, usize)>,
}

impl Drop for Panel {
    fn drop(&mut self) {
        if self.stepped {
            return;
        }
        let Some(id) = self.flight_id else { return };
        if self.dismissed {
            if let Some(flight) = self.pending.take() {
                flight.cancel();
            }
            clear_in_flight(id);
            stand_down(Owner::Question(id));
            return;
        }
        if let Some(flight) = self.pending.take().filter(|flight| flight.running()) {
            crate::skills::debug_log_line("[btw] panel torn down undismissed; question handed on");
            set_in_flight(&flight);
        }
    }
}

impl Panel {
    fn new(question: String, earlier: Vec<Exchange>) -> Panel {
        Panel {
            question,
            answer: None,
            notice: None,
            error: None,
            earlier,
            browsing: None,
            scroll: 0,
            copied_at: None,
            pending: None,
            flight_id: None,
            token: next_id(),
            dismissed: false,
            stepped: false,
            went_away_seen: 0,
            cadence: super::background::LeftCadence::default(),
            retry: RetrySlot::default(),
            body_rows: Cell::new((0, 0)),
        }
    }

    fn watch(&mut self, flight: Arc<InFlight>) {
        self.retry = flight.retry.clone();
        self.flight_id = Some(flight.id);
        self.pending = Some(flight);
    }

    pub(super) fn service(&mut self) {
        let Some(flight) = self.pending.as_ref() else { return };
        let died = flight.task.lock().unwrap_or_else(|error| error.into_inner()).as_ref().is_some_and(|task| task.is_finished());
        if died && flight.running() {
            flight.finish(Some(Err("Couldn't get a response".to_string())));
        }
        let Some(settled) = flight.settled.lock().unwrap_or_else(|error| error.into_inner()).clone() else { return };
        self.pending = None;
        self.scroll = 0;
        self.browsing = None;
        match settled {
            Some(Ok((response, synthetic, notice))) => {
                self.answer = Some((response, synthetic));
                self.notice = notice;
            }
            Some(Err(error)) => self.error = Some(error),
            None => {}
        }
    }

    fn browse(&mut self, older: bool, wrap: bool) {
        let count = self.earlier.len();
        let listed = count.min(LISTED) as isize;
        let at = self.browsing.map_or(0, |index| count - index) as isize;
        let step = if older { 1 } else { -1 };
        let next = if wrap { (at + step + listed + 1) % (listed + 1) } else { (at + step).clamp(0, listed) };
        if next == at {
            return;
        }
        self.browsing = (next != 0).then(|| count - next as usize);
        self.scroll = 0;
    }

    fn can_fork(&self) -> bool {
        matches!(self.answer, Some((_, false))) && self.browsing.is_none()
    }

    fn shown_response(&self) -> Option<&str> {
        match self.browsing {
            Some(index) => self.earlier.get(index).map(|exchange| exchange.response.as_str()),
            None => self.answer.as_ref().map(|(response, _)| response.as_str()),
        }
    }

    fn scroll_by(&mut self, delta: isize) {
        let (height, window) = self.body_rows.get();
        let most = height.saturating_sub(window) as isize;
        self.scroll = (self.scroll as isize + delta).clamp(0, most.max(0)) as usize;
    }

    pub(super) fn wheel(&mut self, wheel: &mut super::scroll_speed::Wheel, down: bool) {
        let (height, window) = self.body_rows.get();
        if height <= window {
            return;
        }
        let rows = wheel.rows(down) as isize;
        self.scroll_by(if down { rows } else { -rows });
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> KeyOutcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let meta = key.modifiers.intersects(KeyModifiers::ALT | KeyModifiers::META | KeyModifiers::SUPER);
        match key.code {
            KeyCode::Esc | KeyCode::Enter | KeyCode::Char(' ') => return KeyOutcome::Close,
            KeyCode::Char('c' | 'd') if ctrl => return KeyOutcome::Close,
            KeyCode::Char(bracket @ ('[' | ']')) if !ctrl => {
                self.browse(bracket == '[', false);
                return KeyOutcome::Stay;
            }
            KeyCode::Tab if !ctrl && !meta => {
                self.browse(!shift, true);
                return KeyOutcome::Stay;
            }
            KeyCode::BackTab if !ctrl && !meta => {
                self.browse(false, true);
                return KeyOutcome::Stay;
            }
            KeyCode::Left | KeyCode::Right => {
                if shift && !ctrl && !meta {
                    self.browse(key.code == KeyCode::Left, false);
                }
                return KeyOutcome::Stay;
            }
            KeyCode::Char('f') if !ctrl && self.can_fork() => {
                let (answer, _) = self.answer.clone().unwrap_or_default();
                let answer = noticed(self.notice.as_deref(), &answer);
                return KeyOutcome::Fork {
                    question: self.question.clone(),
                    answer,
                };
            }
            KeyCode::Char('x') if !ctrl && !self.earlier.is_empty() => {
                let ids: Vec<u64> = self.earlier.iter().map(|exchange| exchange.id).collect();
                forget(&ids);
                self.earlier.clear();
                self.browsing = None;
                self.scroll = 0;
                return KeyOutcome::Stay;
            }
            KeyCode::Char('c') if !ctrl => {
                if let Some(response) = self.shown_response() {
                    let text = super::prompt_editor::MEMORY_TAGS.replace_all(response, "").into_owned();
                    let _ = crate::terminal_io::clipboard::copy(&text);
                    self.copied_at = Some(Instant::now());
                }
                return KeyOutcome::Stay;
            }
            KeyCode::Up => self.scroll_by(-(SCROLL_STEP as isize)),
            KeyCode::Char('p') if ctrl => self.scroll_by(-(SCROLL_STEP as isize)),
            KeyCode::Down => self.scroll_by(SCROLL_STEP as isize),
            KeyCode::Char('n') if ctrl => self.scroll_by(SCROLL_STEP as isize),
            _ => {}
        }
        if ctrl || meta || shift {
            return KeyOutcome::Stay;
        }
        let (_, window) = self.body_rows.get();
        match key.code {
            KeyCode::PageUp => self.scroll_by(-(window as isize)),
            KeyCode::PageDown => self.scroll_by(window as isize),
            KeyCode::Home => self.scroll = 0,
            KeyCode::End => self.scroll_by(isize::MAX / 2),
            _ => {}
        }
        KeyOutcome::Stay
    }

    fn body(&self, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let markdown = |text: &str| -> Vec<Line<'static>> {
            super::markdown::render(text, theme, true)
                .into_iter()
                .flat_map(|(line, _)| super::permissions_panel::wrap_spans(&line.spans, width, Style::default()))
                .collect()
        };
        let noticed_rows = |notice: Option<&String>, text: &str| -> Vec<Line<'static>> {
            let mut rows = notice.map(|notice| notice_rows(notice, width, theme)).unwrap_or_default();
            rows.extend(markdown(text));
            rows
        };
        if let Some(exchange) = self.browsing.and_then(|index| self.earlier.get(index)) {
            return noticed_rows(exchange.fallback_notice.as_ref(), &exchange.response);
        }
        if let Some(error) = &self.error {
            let (head, detail) = error_parts(error.trim());
            let style = Style::default().fg(theme.error);
            let mut out = Vec::new();
            let cap = width.saturating_sub(2).max(1);
            for (index, row) in super::misc_panels::wrap(head, cap).into_iter().enumerate() {
                let lead = if index == 0 { Span::styled("\u{2718} ", style) } else { Span::raw("  ") };
                out.push(Line::from(vec![lead, Span::styled(row, style)]));
            }
            if !detail.is_empty() {
                for row in super::misc_panels::wrap(detail, cap) {
                    out.push(Line::from(vec![Span::raw("  "), Span::styled(row, theme.dim_style())]));
                }
            }
            return out;
        }
        if let Some((answer, _)) = &self.answer {
            return noticed_rows(self.notice.as_ref(), answer);
        }
        let retry = *self.retry.lock().unwrap_or_else(|error| error.into_inner());
        let Some(retry) = retry else {
            return vec![Line::from(vec![
                Span::styled(super::mcp_panel::spinner_frame(), Style::default().fg(theme.text)),
                Span::raw(" "),
                Span::raw("Answering\u{2026}"),
            ])];
        };
        let warning = Style::default().fg(theme.warning);
        let seconds = retry.at.saturating_duration_since(Instant::now()).as_millis().div_ceil(1000);
        let wait = if seconds == 0 { " \u{b7} retrying\u{2026}".to_string() } else { format!(" \u{b7} retrying in {seconds}s") };
        vec![Line::from(vec![
            Span::styled(super::mcp_panel::spinner_frame(), warning),
            Span::raw(" "),
            Span::styled(super::agents_panel::api_status_label(retry.status), warning),
            Span::styled(format!("{wait} \u{b7} attempt {}/{}", retry.attempt, retry.max_retries), theme.dim_style()),
        ])]
    }

    pub(super) fn lines(&self, width: usize, rows: usize, fullscreen: bool, theme: &Theme) -> Vec<Line<'static>> {
        let dim = theme.dim_style();
        let pad = if fullscreen { "" } else { "  " };
        let inner = width.saturating_sub(pad.len()).max(1);
        let cut = width.saturating_sub(7).max(20);
        let mut out = Vec::new();
        if !fullscreen {
            out.push(Line::default());
        }
        let push = |out: &mut Vec<Line<'static>>, mut spans: Vec<Span<'static>>| {
            if !pad.is_empty() {
                spans.insert(0, Span::raw(pad));
            }
            out.push(Line::from(spans));
        };
        let listed = &self.earlier[self.earlier.len() - self.earlier.len().min(LISTED)..];
        let hidden = self.earlier.len() - listed.len();
        if hidden > 0 {
            push(&mut out, vec![Span::styled(format!("(+{hidden} earlier /btw)"), dim)]);
        }
        for (offset, exchange) in listed.iter().enumerate() {
            let style = if self.browsing == Some(hidden + offset) { Style::default().add_modifier(Modifier::BOLD) } else { dim };
            push(&mut out, vec![Span::styled(format!("/btw {}", one_line(&exchange.question, cut)), style)]);
        }
        let lead = if self.browsing.is_some() { dim } else { Style::default().add_modifier(Modifier::BOLD) };
        push(&mut out, vec![Span::styled("/btw ", lead), Span::styled(one_line(&self.question, cut), dim)]);
        out.push(Line::default());
        let shown_rows = listed.len() + usize::from(hidden > 0);
        let window = BODY_FLOOR.max(rows.saturating_sub(CHROME_ROWS + shown_rows));
        let body = self.body(inner.saturating_sub(2).max(1), theme);
        let top = self.scroll.min(body.len().saturating_sub(window));
        self.body_rows.set((body.len(), window));
        for line in body.into_iter().skip(top).take(window) {
            let mut spans = vec![Span::raw("  ")];
            spans.extend(line.spans);
            push(&mut out, spans);
        }
        out.push(Line::default());
        push(&mut out, self.hints(window, theme));
        out
    }

    fn hints(&self, window: usize, theme: &Theme) -> Vec<Span<'static>> {
        let dim = theme.dim_style();
        let mut hints: Vec<Span<'static>> = Vec::new();
        if self.body_rows.get().0 > window {
            hints.push(Span::styled("\u{2191}/\u{2193} to scroll", dim));
        }
        if !self.earlier.is_empty() {
            hints.push(Span::styled("\u{21e7}\u{2190}/\u{2192} to browse", dim));
        }
        if self.shown_response().is_some() {
            if self.copied_at.is_some_and(|at| at.elapsed() < COPIED_FOR) {
                hints.push(Span::styled("Copied to clipboard", dim.fg(theme.success)));
            } else {
                hints.push(Span::styled("c to copy", dim));
            }
        }
        if self.can_fork() {
            hints.push(Span::styled("f to fork", dim));
        }
        if !self.earlier.is_empty() {
            hints.push(Span::styled("x to clear history", dim));
        }
        hints.push(Span::styled("Esc to close", dim));
        let mut out = Vec::new();
        for (index, hint) in hints.into_iter().enumerate() {
            if index > 0 {
                out.push(Span::styled(" \u{b7} ", dim));
            }
            out.push(hint);
        }
        out
    }
}

impl App {
    fn btw_steps_aside(&self) -> bool {
        crate::bg_rv::background_session() && !self.remote_attached()
    }

    fn btw_unseen(&self) -> bool {
        !self.remote_attached() && away()
    }

    fn drop_btw_echo(&mut self) {
        if matches!(self.items.last(), Some(UiItem::User(text)) if text.starts_with("/btw")) {
            self.items.pop();
        }
    }

    fn close_btw(&mut self) {
        if let Some(super::misc_panels::MiscPanel::Btw(panel)) = self.misc_panel.as_mut() {
            panel.dismissed = true;
        }
        self.misc_panel = None;
        self.hint_at = Instant::now();
        self.drop_btw_echo();
        self.repin();
    }

    fn open_btw(&mut self, mut panel: Panel) {
        panel.went_away_seen = shelf().went_away;
        self.misc_panel = Some(super::misc_panels::MiscPanel::Btw(panel));
        self.repin();
        if self.btw_steps_aside() && away() {
            self.btw_step_aside();
        }
    }

    fn btw_step_aside(&mut self) {
        let Some(super::misc_panels::MiscPanel::Btw(panel)) = self.misc_panel.as_mut() else { return };
        if panel.dismissed {
            return;
        }
        panel.service();
        match panel.pending.clone() {
            Some(flight) => {
                panel.stepped = true;
                flight.set_watch(Watch::SteppedAside);
                set_in_flight(&flight);
                arm(Owner::Question(flight.id), true);
            }
            None if matches!(panel.answer, Some((_, false))) => arm(Owner::Panel(panel.token), true),
            None => {}
        }
        self.close_btw();
    }

    fn fork_answered_btw(&mut self, question: String, answer: String) {
        let source = self.rt.session.lock().ok().and_then(|guard| guard.as_ref().map(|session| (session.path.clone(), session.id.clone())));
        let Some((transcript, source_session_id)) = source.filter(|_| self.rt.session_persistence) else {
            self.push_notice("Couldn't fork \u{2014} this session has no saved conversation.");
            return;
        };
        let (cols, rows) = crossterm::terminal::size().unwrap_or((80, 24));
        let name = crate::tools::task::fork_directive_name(&question);
        let handoff = crate::bg::Handoff {
            source_session_id, transcript, cwd: self.cwd.clone(), prompt: None, reply_on_resume: false,
            source_reply: Some(answer.chars().take(120).collect()), flag_args: self.fork_flag_args(),
            intent: question.chars().take(200).collect(), name: Some(name.clone()), cols, rows,
            adopt: None, keep_parent: true, fork_boundary_at: Some(crate::transcript::now_iso()),
            resume_at_leaf: None, extra_env: Vec::new(),
        };
        let worktree = self.rt.worktree_session();
        let tx = self.tx.clone();
        tokio::task::spawn_blocking(move || {
            let result = crate::bg::fork_plan(&handoff.cwd, worktree.as_ref())
                .map_err(crate::bg::HandoffError::Refused)
                .and_then(|plan| crate::bg::fork_answered(&handoff, plan, &question, &answer));
            let text = match result {
                Ok(fork) => format!("\u{2442} forked {name} ({})", fork.short),
                Err(error) => format!("Couldn't fork: {}", error.message()),
            };
            let _ = tx.send(crate::agent::AgentEvent::Notice(text));
        });
    }

    pub(super) fn btw_key(&mut self, key: KeyEvent) {
        let steps_aside = self.btw_steps_aside();
        let solo = self.key_solo;
        let Some(super::misc_panels::MiscPanel::Btw(panel)) = self.misc_panel.as_mut() else { return };
        let modified = key.modifiers.intersects(KeyModifiers::SHIFT | KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::META | KeyModifiers::SUPER);
        if steps_aside && key.code == KeyCode::Left && !modified {
            if panel.cadence.press(Instant::now(), solo) == super::background::LeftPress::Fire {
                self.btw_step_aside();
                let tasks = self.rt.tasks.lock().map(|queue| queue.running.len()).unwrap_or(0)
                    + self.rt.crons.lock().map(|crons| crons.len()).unwrap_or(0);
                crate::bg_rv::request_detach(super::agents_panel::detach_message(tasks).as_deref());
            }
            return;
        }
        match panel.key(key) {
            KeyOutcome::Stay => self.repin(),
            KeyOutcome::Close => self.close_btw(),
            KeyOutcome::Fork { question, answer } => {
                if let Some(super::misc_panels::MiscPanel::Btw(panel)) = self.misc_panel.as_mut() {
                    panel.dismissed = true;
                }
                self.misc_panel = None;
                self.fork_answered_btw(question, answer);
                self.repin();
            }
        }
    }

    pub(super) fn service_btw(&mut self) {
        let steps_aside = self.btw_steps_aside();
        let went_away = shelf().went_away;
        if let Some(super::misc_panels::MiscPanel::Btw(panel)) = self.misc_panel.as_mut() {
            panel.service();
            let left = panel.went_away_seen != went_away;
            panel.went_away_seen = went_away;
            if left && steps_aside {
                self.btw_step_aside();
            }
        }
        let due = std::mem::take(&mut shelf().due);
        if due {
            self.reopen_btw();
        }
        let queued = shelf().queued;
        if queued
            && self.agent.is_none()
            && !self.dialog_active()
            && !self.context_queue.iter().any(|queued| matches!(queued, super::QueuedInput::Local(..)))
        {
            dequeue_reopen();
            self.btw_command("");
        }
    }

    fn reopen_btw(&mut self) {
        let rest: Vec<Arc<InFlight>> = {
            let mut shelf = shelf();
            clear_reopen(&mut shelf, None);
            let besides_top = shelf.in_flight.len().saturating_sub(1);
            shelf.in_flight[..besides_top].to_vec()
        };
        for flight in rest {
            arm(Owner::Question(flight.id), away());
        }
        if self.reopen_btw_now() {
            dequeue_reopen();
            return;
        }
        shelf().queued = true;
    }

    fn reopen_btw_now(&mut self) -> bool {
        if crate::compact::ended::is_ended() {
            return true;
        }
        if self.dialog_active() {
            return false;
        }
        self.btw_command("");
        true
    }

    pub(super) fn btw_command(&mut self, args: &str) {
        let question = args.trim();
        listen();
        prune_made_on();
        let mut earlier = history();
        let top = in_flight_top();
        if question.is_empty() {
            if (top.is_some() || !earlier.is_empty()) && self.btw_unseen() {
                let owner = earlier.last().map(|exchange| Owner::Exchange(exchange.id)).or(top.as_ref().map(|flight| Owner::Question(flight.id))).unwrap_or(Owner::History);
                arm(owner, true);
                self.drop_btw_echo();
                self.repin();
                return;
            }
            dequeue_reopen();
            if let Some(flight) = top {
                let mut panel = Panel::new(flight.question.clone(), earlier);
                panel.watch(flight);
                self.open_btw(panel);
                return;
            }
            let Some(last) = earlier.pop() else {
                super::memory_panel::record_local(self, "btw", USAGE);
                self.items.push(UiItem::CommandResult(USAGE.into()));
                self.repin();
                return;
            };
            let mut panel = Panel::new(last.question, earlier);
            panel.answer = Some((last.response, false));
            panel.notice = last.fallback_notice;
            self.open_btw(panel);
            return;
        }
        let _ = crate::config::transact_global(|root| {
            if let Some(object) = root.as_object_mut() {
                let next = object.get("btwUseCount").and_then(serde_json::Value::as_u64).unwrap_or(0) + 1;
                object.insert("btwUseCount".into(), serde_json::json!(next));
            }
            Ok(())
        });
        if self.btw_unseen() {
            self.drop_btw_echo();
            self.repin();
            self.ask_btw_unseen(question, earlier);
            return;
        }
        if top.as_ref().is_none_or(|flight| flight.question == question) {
            dequeue_reopen();
        }
        // The same question still out is adopted, not asked again.
        if let Some(flight) = top.filter(|flight| flight.question == question) {
            let mut panel = Panel::new(question.to_string(), earlier);
            panel.watch(flight);
            self.open_btw(panel);
            return;
        }
        let agent_id = super::teams_view::viewed_agent(self);
        let messages = match &agent_id {
            Some(task_id) => {
                let mut messages = crate::tools::task::agent_conversation(&self.rt, task_id).unwrap_or_default();
                if messages.first().is_none_or(|message| message.role != "user") {
                    messages.insert(0, Message::user(NO_AGENT_PROMPT));
                }
                messages
            }
            None => crate::stream_events::live_turn().filter(|_| self.agent.is_some()).unwrap_or_else(|| self.messages.clone()),
        };
        let threaded: Vec<Exchange> = earlier.iter().filter(|exchange| exchange.agent_id == agent_id).cloned().collect();
        let flight = InFlight::new(question.to_string(), agent_id, Watch::Panel);
        flight.start(self.rt.clone(), self.run_options(), messages, threaded);
        let mut panel = Panel::new(question.to_string(), earlier);
        panel.watch(flight);
        self.open_btw(panel);
    }

    fn ask_btw_unseen(&mut self, question: &str, earlier: Vec<Exchange>) {
        let messages = crate::stream_events::live_turn().filter(|_| self.agent.is_some()).unwrap_or_else(|| self.messages.clone());
        let threaded: Vec<Exchange> = earlier.into_iter().filter(|exchange| exchange.agent_id.is_none()).collect();
        let flight = InFlight::new(question.to_string(), None, Watch::Unwatched);
        set_in_flight(&flight);
        arm(Owner::Question(flight.id), away());
        flight.start(self.rt.clone(), self.run_options(), messages, threaded);
    }
}

fn side_tail(messages: &[Message], earlier: &[Exchange], question: String) -> Vec<Message> {
    let mut tail = Vec::with_capacity(earlier.len() * 2 + 2);
    tail.extend(unanswered_calls(messages));
    for exchange in earlier {
        tail.push(Message::user(exchange.question.clone()));
        let answer = noticed(exchange.fallback_notice.as_deref(), prior_answer(&exchange.response));
        tail.push(Message::assistant_blocks(vec![ContentBlock::text(answer)]));
    }
    tail.push(Message::user_blocks(vec![ContentBlock::text(PREAMBLE), ContentBlock::text(question)]));
    tail
}

async fn ask(rt: std::sync::Arc<crate::tools::Runtime>, opts: crate::agent::RunOptions, messages: Vec<Message>, earlier: Vec<Exchange>, question: String, retry: RetrySlot) -> Settled {
    let scope = rt.api.request_scope().map_err(|error| error.to_string())?;
    let tail = side_tail(&messages, &earlier, question);
    let mut on_retry = |attempt: u32, max_retries: u32, delay_ms: u64, status: Option<u16>| {
        let at = Instant::now() + Duration::from_millis(delay_ms);
        *retry.lock().unwrap_or_else(|error| error.into_inner()) = Some(Retry { attempt, max_retries, at, status });
    };
    match crate::agent::side_fork_answer(&rt, &opts, &messages, &tail, false, &scope, &mut on_retry).await {
        Ok(answer) => {
            let (response, synthetic) = answer_of(&answer.blocks).ok_or_else(|| "No response received".to_string())?;
            Ok((response, synthetic, answer.refusal_fallback.map(|fallback| fallback.content).filter(|_| !synthetic)))
        }
        Err(Some(error)) => Ok((format!("(API error: {error})"), true, None)),
        Err(None) => Err("No response received".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn panel_with(earlier: usize) -> Panel {
        let earlier = (1..=earlier as u64).map(|id| exchange(id, None)).collect();
        let mut panel = Panel::new("now".into(), earlier);
        panel.answer = Some(("live".into(), false));
        panel
    }

    fn exchange(id: u64, fallback_notice: Option<&str>) -> Exchange {
        Exchange { id, question: format!("q{id}"), response: format!("a{id}"), fallback_notice: fallback_notice.map(str::to_string), agent_id: None, made_on: None }
    }

    #[test]
    fn a_side_question_reads_the_running_turn_and_earlier_fallback_notices() {
        let call = ContentBlock::ToolUse { id: "t1".into(), name: "Bash".into(), input: serde_json::json!({}) };
        let done = ContentBlock::ToolUse { id: "t0".into(), name: "Read".into(), input: serde_json::json!({}) };
        let messages = vec![
            Message::user("go"),
            Message::assistant_blocks(vec![done]),
            Message::user_blocks(vec![ContentBlock::tool_result("t0", "ok", false)]),
            Message::assistant_blocks(vec![call]),
        ];
        let tail = side_tail(&messages, &[exchange(1, Some("Switched."))], "why?".into());
        assert_eq!(tail.len(), 4);
        assert!(matches!(&tail[0].content[..], [ContentBlock::ToolResult { tool_use_id, content, .. }] if tool_use_id == "t1" && *content == NO_RESULT_YET));
        assert!(matches!(&tail[2].content[..], [ContentBlock::Text { text, .. }] if text == "\u{26a0} Switched.\n\na1"));
        assert!(unanswered_calls(&messages[..3]).is_none(), "a call with its result needs no placeholder");
    }

    #[test]
    fn the_fallback_notice_leads_the_answer() {
        let theme = Theme::for_name("dark");
        let mut panel = panel_with(0);
        panel.notice = Some("Opus's safeguards flagged this message.".into());
        let body = panel.body(80, &theme);
        let text = |line: &Line| -> String { line.spans.iter().map(|span| span.content.as_ref()).collect() };
        assert_eq!(text(&body[0]), "\u{26a0} Opus's safeguards flagged this message.");
        assert_eq!(body[0].spans[1].style.fg, Some(theme.warning));
        assert!(body[0].spans[1].style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(text(&body[1]), "");
        assert_eq!(text(&body[2]).trim(), "live");
        let mut browsed = Panel::new("now".into(), vec![exchange(1, Some("Earlier notice."))]);
        browsed.key(key(KeyCode::Char('['), KeyModifiers::NONE));
        assert_eq!(text(&browsed.body(80, &theme)[0]), "\u{26a0} Earlier notice.");
    }

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn browsing_steps_back_through_the_five_latest_and_returns_to_the_live_answer() {
        let mut panel = panel_with(7);
        panel.key(key(KeyCode::Left, KeyModifiers::SHIFT));
        assert_eq!(panel.shown_response(), Some("a7"));
        for _ in 0..10 {
            panel.key(key(KeyCode::Char('['), KeyModifiers::NONE));
        }
        assert_eq!(panel.shown_response(), Some("a3"));
        panel.key(key(KeyCode::Char(']'), KeyModifiers::NONE));
        assert_eq!(panel.shown_response(), Some("a4"));
        for _ in 0..10 {
            panel.key(key(KeyCode::Right, KeyModifiers::SHIFT));
        }
        assert_eq!(panel.shown_response(), Some("live"));
        panel.key(key(KeyCode::Left, KeyModifiers::NONE));
        assert_eq!(panel.shown_response(), Some("live"));
        panel.key(key(KeyCode::BackTab, KeyModifiers::SHIFT));
        assert_eq!(panel.shown_response(), Some("a3"));
        panel.key(key(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(panel.shown_response(), Some("live"));
    }

    #[test]
    fn closing_keys_close_and_others_stay() {
        let mut panel = panel_with(0);
        for (code, modifiers) in [
            (KeyCode::Esc, KeyModifiers::NONE),
            (KeyCode::Enter, KeyModifiers::NONE),
            (KeyCode::Char(' '), KeyModifiers::NONE),
            (KeyCode::Char('c'), KeyModifiers::CONTROL),
            (KeyCode::Char('d'), KeyModifiers::CONTROL),
        ] {
            assert!(matches!(panel.key(key(code, modifiers)), KeyOutcome::Close));
        }
        assert!(matches!(panel.key(key(KeyCode::Char('q'), KeyModifiers::NONE)), KeyOutcome::Stay));
    }

    #[test]
    fn answers_carry_the_reference_notes() {
        assert_eq!(answer_of(&[ContentBlock::text("  hi  ")]), Some(("hi".into(), false)));
        let tool = ContentBlock::ToolUse { id: "t".into(), name: "Read".into(), input: serde_json::json!({}) };
        assert_eq!(
            answer_of(std::slice::from_ref(&tool)),
            Some(("(The model tried to call Read instead of answering directly. Try rephrasing or ask in the main conversation.)".into(), true))
        );
        let (text, synthetic) = answer_of(&[ContentBlock::text("<invoke name=\"x\">"), tool]).unwrap();
        assert!(!synthetic);
        assert!(text.starts_with(&format!("<invoke name=\"x\">\n\n{TOOL_TEXT_NOTE}\n\n(The model tried to call Read")));
        assert_eq!(answer_of(&[]), None);
        assert_eq!(prior_answer("<function_calls>"), TOOL_TEXT_OMITTED);
        assert_eq!(prior_answer(&format!("(The model tried to call Read{TRIED_TAIL}")), CUT_OFF_OMITTED);
        assert_eq!(prior_answer("fine"), "fine");
    }

    #[test]
    fn the_panel_lists_earlier_questions_and_its_hints() {
        let theme = Theme::for_name("dark");
        let mut panel = panel_with(6);
        panel.key(key(KeyCode::Char('['), KeyModifiers::NONE));
        let text: Vec<String> = panel
            .lines(80, 40, false, &theme)
            .iter()
            .map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect())
            .collect();
        assert_eq!(text[1], "  (+1 earlier /btw)");
        assert_eq!(text[2], "  /btw q2");
        assert_eq!(text[7], "  /btw now");
        assert_eq!(text[9], "    a6");
        assert_eq!(
            text.last().unwrap(),
            "  \u{21e7}\u{2190}/\u{2192} to browse \u{b7} c to copy \u{b7} x to clear history \u{b7} Esc to close"
        );
    }

    #[test]
    fn errors_split_at_their_first_sentence() {
        assert_eq!(error_parts("Bad thing. More detail"), ("Bad thing.", "More detail"));
        assert_eq!(error_parts("Line one\nLine two"), ("Line one", "Line two"));
        assert_eq!(error_parts("v1.2 failed"), ("v1.2 failed", ""));
    }

    #[test]
    fn a_retried_question_counts_down_to_its_next_try() {
        let theme = Theme::for_name("dark");
        let panel = Panel::new("now".into(), Vec::new());
        let text = |panel: &Panel| -> String { panel.body(80, &theme)[0].spans.iter().skip(2).map(|span| span.content.as_ref()).collect() };
        assert_eq!(text(&panel), "Answering\u{2026}");
        *panel.retry.lock().unwrap() = Some(Retry { attempt: 2, max_retries: 10, at: Instant::now() + Duration::from_millis(4_500), status: Some(529) });
        assert_eq!(text(&panel), "API overloaded \u{b7} retrying in 5s \u{b7} attempt 2/10");
        assert_eq!(panel.body(80, &theme)[0].spans[2].style.fg, Some(theme.warning));
        *panel.retry.lock().unwrap() = Some(Retry { attempt: 3, max_retries: 10, at: Instant::now(), status: None });
        assert_eq!(text(&panel), "API error \u{b7} retrying\u{2026} \u{b7} attempt 3/10");
    }

    fn empty_shelf() -> Shelf {
        Shelf { in_flight: Vec::new(), reopen: None, away: false, due: false, queued: false, present: true, went_away: 0 }
    }

    #[test]
    fn a_stepped_aside_reopen_comes_due_when_a_terminal_attaches() {
        let mut shelf = empty_shelf();
        assert!(!note_change(&mut shelf, true, true, true), "nothing armed, nothing due");
        assert_eq!(shelf.went_away, 1);
        arm_in(&mut shelf, Owner::Question(1), true);
        assert!(!note_change(&mut shelf, true, true, true));
        assert!(shelf.away && !shelf.due);
        assert!(note_change(&mut shelf, false, false, false));
        assert!(shelf.due && !shelf.away);
        assert_eq!(shelf.went_away, 1, "attaching is not leaving");
        let mut attached = empty_shelf();
        arm_in(&mut attached, Owner::Panel(2), false);
        assert!(!note_change(&mut attached, false, false, false));
        assert!(note_change(&mut attached, false, true, false));
    }

    #[test]
    fn a_reopen_stands_down_with_its_last_owner() {
        let mut shelf = empty_shelf();
        arm_in(&mut shelf, Owner::Question(1), true);
        arm_in(&mut shelf, Owner::Exchange(2), false);
        clear_reopen(&mut shelf, Some(Owner::Question(1)));
        assert!(shelf.reopen.is_some() && shelf.away);
        clear_reopen(&mut shelf, Some(Owner::Question(9)));
        assert!(shelf.reopen.is_some());
        clear_reopen(&mut shelf, Some(Owner::Exchange(2)));
        assert!(shelf.reopen.is_none() && !shelf.away);
        arm_in(&mut shelf, Owner::History, true);
        arm_in(&mut shelf, Owner::Panel(3), false);
        clear_reopen(&mut shelf, None);
        assert!(shelf.reopen.is_none() && !shelf.away);
    }

    #[test]
    fn a_stepped_aside_question_settles_without_its_panel() {
        let failed = InFlight::new("stepped-aside q".into(), None, Watch::SteppedAside);
        set_in_flight(&failed);
        arm_in(&mut shelf(), Owner::Question(failed.id), true);
        failed.finish(Some(Err("overloaded".into())));
        assert!(!failed.running());
        assert!(!shelf().in_flight.iter().any(|held| held.id == failed.id));
        assert!(!shelf().reopen.as_ref().is_some_and(|owners| owners.contains(&Owner::Question(failed.id))));
        let landed = InFlight::new("unseen q".into(), None, Watch::Unwatched);
        set_in_flight(&landed);
        arm_in(&mut shelf(), Owner::Question(landed.id), true);
        landed.finish(Some(Ok(("unseen a".into(), false, Some("Switched.".into())))));
        assert!(landed.landed.load(Ordering::SeqCst));
        assert!(shelf().reopen.as_ref().is_some_and(|owners| owners.contains(&Owner::Question(landed.id))));
        assert!(history().iter().any(|exchange| exchange.question == "unseen q" && exchange.fallback_notice.as_deref() == Some("Switched.")));
        clear_reopen(&mut shelf(), Some(Owner::Question(landed.id)));
    }

    #[test]
    fn a_closed_panel_gives_its_question_up_and_a_stepped_aside_one_does_not() {
        let closed = InFlight::new("closed q".into(), None, Watch::Panel);
        let mut panel = Panel::new("closed q".into(), Vec::new());
        panel.watch(closed.clone());
        panel.dismissed = true;
        drop(panel);
        assert_eq!(*closed.settled.lock().unwrap(), Some(None));
        let aside = InFlight::new("aside q".into(), None, Watch::Panel);
        let mut panel = Panel::new("aside q".into(), Vec::new());
        panel.watch(aside.clone());
        panel.stepped = true;
        drop(panel);
        assert!(aside.running());
        let handed = InFlight::new("handed q".into(), None, Watch::Panel);
        let mut panel = Panel::new("handed q".into(), Vec::new());
        panel.watch(handed.clone());
        drop(panel);
        assert!(handed.running());
        assert!(shelf().in_flight.iter().any(|held| held.id == handed.id), "an undismissed panel hands its question on");
        clear_in_flight(handed.id);
    }
}
