use std::collections::VecDeque;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::Duration;

use crossterm::event::Event;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Cap {
    ExtendedKeys,
    SynchronizedOutput,
    KittyKeyboard,
    KittyGraphics,
    ItermImages,
    MousePixels,
    ProgramStatus,
}

impl Cap {
    const ALL: [Cap; 7] = [
        Cap::ExtendedKeys,
        Cap::SynchronizedOutput,
        Cap::KittyKeyboard,
        Cap::KittyGraphics,
        Cap::ItermImages,
        Cap::MousePixels,
        Cap::ProgramStatus,
    ];

    fn name(self) -> &'static str {
        match self {
            Cap::ExtendedKeys => "extendedKeys",
            Cap::SynchronizedOutput => "synchronizedOutput",
            Cap::KittyKeyboard => "kittyKeyboard",
            Cap::KittyGraphics => "kittyGraphics",
            Cap::ItermImages => "itermImages",
            Cap::MousePixels => "mousePixels",
            Cap::ProgramStatus => "programStatus",
        }
    }

    fn fallback(self) -> bool {
        self == Cap::KittyKeyboard
    }
}

#[derive(Clone)]
enum Reading {
    Pending { likely: bool, source: String },
    Settled { value: bool, source: String },
}

fn pending(likely: bool, source: impl Into<String>) -> Reading {
    Reading::Pending { likely, source: source.into() }
}

fn settled(value: bool, source: impl Into<String>) -> Reading {
    Reading::Settled { value, source: source.into() }
}

fn env(name: &str) -> Option<String> {
    crate::runtime_env::var(name).ok().filter(|value| !value.is_empty())
}

fn forced(name: &str) -> bool {
    crate::config::env_flag(name) == Some(true)
}

const EXTENDED_KEYS_TERMINALS: [&str; 7] = ["iTerm.app", "kitty", "WezTerm", "ghostty", "tmux", "windows-terminal", "WarpTerminal"];

const GRAPHICS_ID: u32 = 31;

static PRINTS_UNKNOWN: LazyLock<bool> = LazyLock::new(crate::daemon_client::prints_unknown_sequences);

struct Setting {
    terminal: Option<String>,
    bg_worker: bool,
    multiplexed: bool,
    tmux: bool,
}

const TMUX_WAITING: &str = "env: inside tmux, waiting for tmux to say whether it passes images through";

impl Setting {
    fn read() -> Setting {
        Setting {
            terminal: crate::daemon_client::terminal_name(),
            bg_worker: crate::runtime_env::var("CLAUDE_CODE_SESSION_KIND").as_deref() == Ok("bg"),
            multiplexed: env("TMUX").is_some() || env("STY").is_some(),
            tmux: env("TMUX").is_some() && env("STY").is_none(),
        }
    }

    fn st(&self) -> bool {
        self.terminal.as_deref().is_some_and(|terminal| {
            let rest = terminal.strip_prefix("st").map(|rest| rest.strip_prefix("term").unwrap_or(rest));
            rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
        })
    }

    fn vte_source(&self) -> String {
        format!("env: terminal={}, VTE before 0.53 (shows the query as text)", self.terminal.as_deref().unwrap_or("null"))
    }

    fn terminal_or_unknown(&self) -> &str {
        self.terminal.as_deref().unwrap_or("unknown")
    }

    fn readings(&self) -> [Reading; 7] {
        Cap::ALL.map(|cap| self.reading(cap))
    }

    fn reading(&self, cap: Cap) -> Reading {
        let bug = *PRINTS_UNKNOWN;
        match cap {
            Cap::ExtendedKeys => {
                let source = format!("env: terminal={}", self.terminal_or_unknown());
                if self.bg_worker {
                    settled(false, format!("{source}, bg worker"))
                } else if self.terminal.as_deref().is_some_and(|terminal| EXTENDED_KEYS_TERMINALS.contains(&terminal)) {
                    settled(true, source)
                } else if self.st() {
                    settled(false, source)
                } else if bug {
                    settled(false, self.vte_source())
                } else {
                    pending(false, source)
                }
            }
            Cap::SynchronizedOutput => {
                if env("TMUX").is_some() {
                    pending(false, "env: TMUX (tmux answers for itself)")
                } else if forced("CLAUDE_CODE_FORCE_SYNC_OUTPUT") {
                    settled(true, "env: CLAUDE_CODE_FORCE_SYNC_OUTPUT")
                } else if jetbrains() {
                    settled(true, "env: TERMINAL_EMULATOR=JetBrains-JediTerm")
                } else if let Some(known) = known_sync_terminal() {
                    pending(true, format!("env: {known}"))
                } else {
                    pending(false, "env: no known terminal")
                }
            }
            Cap::KittyKeyboard => {
                if self.bg_worker {
                    settled(true, "bg worker")
                } else if self.st() {
                    settled(false, format!("env: terminal={}", self.terminal.as_deref().unwrap_or("null")))
                } else if bug {
                    settled(false, self.vte_source())
                } else {
                    pending(true, "not asked yet")
                }
            }
            Cap::KittyGraphics => {
                if forced("CLAUDE_CODE_FORCE_TERMINAL_IMAGES") {
                    settled(true, "env: CLAUDE_CODE_FORCE_TERMINAL_IMAGES")
                } else if self.bg_worker {
                    settled(false, "bg worker")
                } else if self.tmux {
                    pending(false, TMUX_WAITING)
                } else if self.multiplexed {
                    settled(false, "env: inside screen")
                } else {
                    pending(false, format!("env: terminal={}, not asked yet", self.terminal_or_unknown()))
                }
            }
            Cap::ItermImages => {
                if self.bg_worker {
                    settled(false, "bg worker")
                } else if self.tmux {
                    pending(false, TMUX_WAITING)
                } else if self.multiplexed {
                    settled(false, "env: inside screen, not supported")
                } else {
                    pending(false, "yes only on an XTVERSION reply naming iTerm2 3.5 or later")
                }
            }
            Cap::MousePixels => {
                if self.bg_worker {
                    settled(false, "bg worker")
                } else if self.multiplexed {
                    settled(false, "env: inside tmux or screen")
                } else {
                    pending(false, format!("env: terminal={}, not asked yet", self.terminal_or_unknown()))
                }
            }
            Cap::ProgramStatus => {
                if forced("CLAUDE_CODE_DISABLE_TERMINAL_TITLE") {
                    settled(false, "env: CLAUDE_CODE_DISABLE_TERMINAL_TITLE")
                } else if self.bg_worker {
                    settled(false, "bg worker")
                } else if bug {
                    settled(false, self.vte_source())
                } else {
                    pending(false, "not asked yet")
                }
            }
        }
    }
}

fn jetbrains() -> bool {
    crate::runtime_env::var("TERMINAL_EMULATOR").as_deref() == Ok("JetBrains-JediTerm")
}

fn known_sync_terminal() -> Option<String> {
    let program = env("TERM_PROGRAM");
    let term = env("TERM");
    if let Some(program) = program.filter(|program| {
        ["iTerm.app", "WezTerm", "WarpTerminal", "ghostty", "contour", "vscode", "alacritty", "mintty", "rio", "Tabby"]
            .contains(&program.as_str())
    }) {
        return Some(format!("TERM_PROGRAM={program}"));
    }
    if let Some(term) = term.as_deref().filter(|term| term.contains("kitty")) {
        return Some(format!("TERM={term}"));
    }
    if env("KITTY_WINDOW_ID").is_some() {
        return Some("KITTY_WINDOW_ID".into());
    }
    if let Some(term) = term.as_deref().filter(|term| *term == "xterm-ghostty" || term.starts_with("foot") || term.contains("alacritty")) {
        return Some(format!("TERM={term}"));
    }
    if env("ZED_TERM").is_some() {
        return Some("ZED_TERM".into());
    }
    if env("WT_SESSION").is_some() {
        return Some("WT_SESSION".into());
    }
    let vte = crate::runtime_env::var("VTE_VERSION").unwrap_or_default();
    if parse_int(&vte).is_some_and(|version| version >= 6800) {
        return Some(format!("VTE_VERSION={vte}"));
    }
    None
}

fn parse_int(text: &str) -> Option<i64> {
    let text = text.trim_start();
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    let end = digits.find(|c: char| !c.is_ascii_digit()).unwrap_or(digits.len());
    let value: i64 = digits[..end].parse().ok()?;
    Some(if negative { -value } else { value })
}

static READINGS: LazyLock<Mutex<[Reading; 7]>> = LazyLock::new(|| Mutex::new(Setting::read().readings()));

fn readings() -> MutexGuard<'static, [Reading; 7]> {
    READINGS.lock().unwrap_or_else(|error| error.into_inner())
}

fn index(cap: Cap) -> usize {
    Cap::ALL.iter().position(|&each| each == cap).unwrap_or(0)
}

fn now(cap: Cap) -> bool {
    match &readings()[index(cap)] {
        Reading::Settled { value, .. } => *value,
        Reading::Pending { .. } => cap.fallback(),
    }
}

fn is_pending(cap: Cap) -> bool {
    matches!(readings()[index(cap)], Reading::Pending { .. })
}

pub(super) fn program_status() -> bool {
    now(Cap::ProgramStatus)
}

pub(super) fn image_readings() -> (bool, bool) {
    (now(Cap::KittyGraphics), now(Cap::ItermImages))
}

pub(super) fn synchronized_output() -> bool {
    if env("TMUX").is_none() && forced("CLAUDE_CODE_FORCE_SYNC_OUTPUT") {
        return true;
    }
    match &readings()[index(Cap::SynchronizedOutput)] {
        Reading::Settled { value, .. } => *value,
        Reading::Pending { likely, .. } => *likely,
    }
}

fn answer(cap: Cap, value: bool, source: &str) -> bool {
    let mut readings = readings();
    let slot = &mut readings[index(cap)];
    if matches!(slot, Reading::Settled { .. }) {
        return false;
    }
    *slot = settled(value, source);
    true
}

fn deadline() {
    for reading in readings().iter_mut() {
        if let Reading::Pending { likely, source } = reading {
            *reading = settled(*likely, format!("{source}, no answer"));
        }
    }
}

fn extended_keys() -> bool {
    now(Cap::ExtendedKeys)
}

pub(super) fn keys_on() -> &'static str {
    if extended_keys() {
        "\x1b[<u\x1b[>5u\x1b[>4;2m"
    } else {
        ""
    }
}

pub(super) fn pop_keys() -> &'static str {
    if !*PRINTS_UNKNOWN && (extended_keys() || now(Cap::KittyKeyboard)) {
        "\x1b[<u"
    } else {
        ""
    }
}

pub(super) fn keys_off() -> String {
    let modify = if *PRINTS_UNKNOWN { "" } else { "\x1b[>4m" };
    format!("{modify}{}", pop_keys())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Query {
    Version,
    KeyboardFlags,
    ProgramStatus,
    Mode(u16),
    Graphics,
    CellSize,
    Background,
}

enum Reply {
    Version(String),
    KeyboardFlags(u16),
    ProgramStatus,
    Mode(u8),
    Graphics(String),
    CellSize(u16, u16),
    Background(String),
}

#[derive(Clone, Copy)]
struct Asked {
    version: bool,
    keys: bool,
    program: bool,
}

struct Found {
    asked: Asked,
    named: bool,
    said: String,
    keys_settled: bool,
    skipped: bool,
    graphics: bool,
    pixels: bool,
    pane: Option<(Option<crate::terminal_io::images::TmuxPane>, std::time::Instant)>,
}

enum Owner {
    First(Asked),
    Second(Found),
    Theme,
}

struct Batch {
    owner: Owner,
    slots: Vec<(Query, Option<Reply>)>,
}

impl Batch {
    fn take(&mut self, query: Query) -> Option<Reply> {
        self.slots.iter_mut().find(|(each, _)| *each == query).and_then(|(_, reply)| reply.take())
    }

    fn answered(&self, query: Query) -> bool {
        self.slots.iter().any(|(each, reply)| *each == query && reply.is_some())
    }
}

static QUEUE: Mutex<VecDeque<Batch>> = Mutex::new(VecDeque::new());

fn queue() -> MutexGuard<'static, VecDeque<Batch>> {
    QUEUE.lock().unwrap_or_else(|error| error.into_inner())
}

fn enqueue(owner: Owner, queries: Vec<Query>) {
    queue().push_back(Batch { owner, slots: queries.into_iter().map(|query| (query, None)).collect() });
}

fn write(text: &str) {
    let mut out = std::io::stdout();
    let _ = out.write_all(text.as_bytes());
    let _ = out.flush();
}

fn log(message: &str) {
    crate::skills::debug_log_line(message);
}

fn osc(parts: &[&str]) -> String {
    let end = if crate::daemon_client::terminal_name().as_deref() == Some("kitty") { "\x1b\\" } else { "\x07" };
    format!("\x1b]{}{end}", parts.join(";"))
}

fn reply(event: &Event) -> Option<(Query, Reply)> {
    Some(match event {
        Event::TerminalVersion(name) => (Query::Version, Reply::Version(name.clone())),
        #[cfg(unix)]
        Event::KeyboardFlags(flags) => (Query::KeyboardFlags, Reply::KeyboardFlags(*flags)),
        Event::ProgramStatusReply(data) if data.starts_with('?') => (Query::ProgramStatus, Reply::ProgramStatus),
        #[cfg(unix)]
        Event::ModeReport(mode, status) => (Query::Mode(*mode), Reply::Mode(*status)),
        Event::GraphicsReply(id, message) if *id == GRAPHICS_ID => (Query::Graphics, Reply::Graphics(message.clone())),
        #[cfg(unix)]
        Event::CellSize(height, width) => (Query::CellSize, Reply::CellSize(*height, *width)),
        Event::BackgroundColor(color) => (Query::Background, Reply::Background(color.clone())),
        _ => return None,
    })
}

fn primary_attributes(event: &Event) -> bool {
    #[cfg(unix)]
    {
        matches!(event, Event::PrimaryDeviceAttributes)
    }
    #[cfg(not(unix))]
    {
        let _ = event;
        false
    }
}

pub fn handle(event: &Event) {
    if primary_attributes(event) {
        let batch = queue().pop_front();
        if let Some(batch) = batch {
            complete(batch);
        }
        return;
    }
    let Some((query, reply)) = reply(event) else { return };
    let matched = {
        let mut queue = queue();
        let slot = queue
            .iter_mut()
            .flat_map(|batch| batch.slots.iter_mut())
            .find(|(each, waiting)| *each == query && waiting.is_none());
        match slot {
            Some(slot) => {
                slot.1 = Some(reply);
                true
            }
            None => false,
        }
    };
    if matched && query == Query::ProgramStatus {
        answer(Cap::ProgramStatus, true, "probe: OSC 7501 reply");
    }
}

fn complete(mut batch: Batch) {
    match std::mem::replace(&mut batch.owner, Owner::Theme) {
        Owner::Theme => {
            let color = match batch.take(Query::Background) {
                Some(Reply::Background(color)) => Some(color),
                _ => None,
            };
            crate::system_theme::answered(color);
        }
        Owner::First(asked) => first_round_done(asked, batch),
        Owner::Second(found) => finish(found, Some(batch)),
    }
}

pub fn expect_background() {
    enqueue(Owner::Theme, vec![Query::Background]);
}

static ROUND: AtomicU64 = AtomicU64::new(0);

fn arm_deadline() {
    let round = ROUND.fetch_add(1, Ordering::SeqCst) + 1;
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(2000));
        if ROUND.load(Ordering::SeqCst) == round {
            deadline();
            super::frame_clock::wake();
        }
    });
}

fn disarm_deadline() {
    ROUND.fetch_add(1, Ordering::SeqCst);
}

static VERSION_NAME: Mutex<Option<String>> = Mutex::new(None);

pub(super) fn version_name() -> Option<String> {
    VERSION_NAME.lock().unwrap_or_else(|error| error.into_inner()).clone()
}

static VERSION_REPLY: Mutex<Option<String>> = Mutex::new(None);

pub(super) fn version_reply() -> Option<String> {
    VERSION_REPLY.lock().unwrap_or_else(|error| error.into_inner()).clone()
}

static POINTER_SHAPES: AtomicBool = AtomicBool::new(false);
static POINTER_STATE: AtomicU8 = AtomicU8::new(UNTOUCHED);
const UNTOUCHED: u8 = 0;
const POINTING: u8 = 1;
const DEFAULT: u8 = 2;

fn supports_pointer(gate: Option<&serde_json::Value>, terminal: &str) -> bool {
    gate.and_then(serde_json::Value::as_bool) == Some(true) && matches!(terminal, "kitty" | "ghostty")
}

fn pointer_transition(state: &AtomicU8, clickable: bool) -> &'static str {
    match (state.load(Ordering::Relaxed), clickable) {
        (POINTING, false) => {
            state.store(DEFAULT, Ordering::Relaxed);
            "\x1b]22;default\x1b\\"
        }
        (UNTOUCHED | DEFAULT, true) => {
            state.store(POINTING, Ordering::Relaxed);
            "\x1b]22;pointer\x1b\\"
        }
        _ => "",
    }
}

pub(super) fn update_pointer(app: &super::App, buffer: &ratatui::buffer::Buffer, selecting: bool) {
    if !POINTER_SHAPES.load(Ordering::Relaxed) {
        return;
    }
    let clickable = app.fullscreen && !app.terminal_blurred && !selecting
        && super::hit::pointer_target().is_some_and(|(pos, target)| {
            buffer.area.contains(pos)
                && (target
                    || app.scroll_hint.is_some_and(|rect| rect.contains(pos))
                    || app.sticky_prompt.is_some_and(|(rect, _)| rect.contains(pos))
                    || app.footer_pill.get().is_some_and(|rect| rect.contains(pos))
                    || super::mod_toast_stack::stack().card_at(pos.x, pos.y).is_some()
                    || (!app.dialog_active() && (app.at_menu_clickable(pos.x, pos.y) || app.slash_row_at(pos.x, pos.y).flatten().is_some()))
                    || super::file_view::link_under(buffer, pos.x, pos.y).is_some())
        });
    let sequence = pointer_transition(&POINTER_STATE, clickable);
    if !sequence.is_empty() {
        write(sequence);
    }
}

fn release(state: &AtomicU8) -> &'static str {
    if state.swap(UNTOUCHED, Ordering::Relaxed) == UNTOUCHED {
        ""
    } else {
        "\x1b]22;default\x1b\\\x1b]22;\x1b\\"
    }
}

pub(super) fn release_pointer() -> &'static str {
    release(&POINTER_STATE)
}

static CELL_PIXELS: Mutex<Option<(u16, u16)>> = Mutex::new(None);

pub(super) fn cell_pixels() -> Option<(u16, u16)> {
    if let Some(size) = *CELL_PIXELS.lock().unwrap_or_else(|error| error.into_inner()) {
        return Some(size);
    }
    let size = crossterm::terminal::window_size().ok()?;
    let width = size.width.checked_div(size.columns)?;
    let height = size.height.checked_div(size.rows)?;
    (width != 0 && height != 0).then_some((width, height))
}

type PaneAsk = std::thread::JoinHandle<(Option<crate::terminal_io::images::TmuxPane>, std::time::Instant)>;
static PANE_ASK: Mutex<Option<PaneAsk>> = Mutex::new(None);

pub(super) fn probe() {
    if crate::runtime_env::var("CLAUDE_BG_BACKEND").as_deref() == Ok("daemon") {
        return;
    }
    if env("TMUX").is_some() {
        let ask = std::thread::spawn(|| (crate::terminal_io::images::probe_pane(), std::time::Instant::now()));
        *PANE_ASK.lock().unwrap_or_else(|error| error.into_inner()) = Some(ask);
    }
    let asked = Asked {
        version: !*PRINTS_UNKNOWN,
        keys: is_pending(Cap::ExtendedKeys) || is_pending(Cap::KittyKeyboard),
        program: is_pending(Cap::ProgramStatus),
    };
    arm_deadline();
    let mut out = String::new();
    let mut queries = Vec::new();
    if asked.version {
        out.push_str(crate::tmux_probe::XTVERSION_QUERY);
        queries.push(Query::Version);
    }
    if asked.keys {
        out.push_str("\x1b[?u");
        queries.push(Query::KeyboardFlags);
    }
    if asked.program {
        out.push_str(&osc(&["7501", "?"]));
        queries.push(Query::ProgramStatus);
    }
    out.push_str("\x1b[c");
    enqueue(Owner::First(asked), queries);
    write(&out);
}

fn reassert_keys() {
    if super::TERMINAL_ACTIVE.load(Ordering::SeqCst) && super::TERMINAL_KEYBOARD.load(Ordering::SeqCst) {
        write(keys_on());
    }
}

fn first_round_done(asked: Asked, mut batch: Batch) {
    disarm_deadline();
    let version = match batch.take(Query::Version) {
        Some(Reply::Version(name)) => Some(name),
        _ => None,
    };
    let flags = match batch.take(Query::KeyboardFlags) {
        Some(Reply::KeyboardFlags(flags)) => Some(flags),
        _ => None,
    };
    let program = batch.answered(Query::ProgramStatus);
    // The pane's answer counts only when the terminal answered as tmux; its
    // client's terminal type then names the terminal.
    let in_tmux = env("TMUX").is_some();
    let ask = PANE_ASK.lock().unwrap_or_else(|error| error.into_inner()).take();
    let pane = version
        .as_deref()
        .filter(|name| in_tmux && name.starts_with("tmux "))
        .and_then(|_| ask)
        .and_then(|ask| ask.join().ok());
    match &version {
        Some(reply) => {
            *VERSION_REPLY.lock().unwrap_or_else(|error| error.into_inner()) = Some(reply.clone());
            crate::ansi::note_version_reply();
            let termtype = pane.as_ref().and_then(|(facts, _)| facts.as_ref()).map(|facts| facts.termtype.clone()).filter(|termtype| !termtype.is_empty());
            let name = termtype.unwrap_or_else(|| reply.clone());
            log(&format!("XTVERSION: terminal identified as \"{name}\""));
            if !in_tmux {
                answer(Cap::ItermImages, iterm_images(&name), &format!("probe: XTVERSION {name}"));
            }
            *VERSION_NAME.lock().unwrap_or_else(|error| error.into_inner()) = Some(name);
        }
        None if asked.version => log("XTVERSION: no reply (terminal ignored query)"),
        None => log("XTVERSION: not asked (VTE before 0.53 would show the query as text)"),
    }
    // Use the same renderer profile as hover marks, not the graphics
    // capability: older kitty supports OSC 22 even without image support.
    let pointer_shapes = super::TERMINAL_FULLSCREEN.load(Ordering::SeqCst)
        && !in_tmux && env("STY").is_none() && env("ZELLIJ").is_none()
        && !*PRINTS_UNKNOWN && !crate::bg_rv::background_session()
        && super::mouse_mode::mode() == super::mouse_mode::Mode::Full
        && supports_pointer(
            crate::config::growthbook_feature("tengu_wobbly_stream").as_ref(),
            &super::file_view::renderer_terminal(),
        );
    POINTER_SHAPES.store(pointer_shapes, Ordering::Relaxed);
    let said = match flags {
        Some(flags) => format!("CSI ? u flags={flags}"),
        None if asked.keys => "no reply to CSI ? u".to_string(),
        None => "CSI ? u not asked".to_string(),
    };
    let keys_settled = flags.is_some() && answer(Cap::ExtendedKeys, true, &format!("probe: {said}"));
    if keys_settled {
        reassert_keys();
    }
    if asked.keys {
        answer(Cap::KittyKeyboard, flags.is_some(), &format!("probe: {said}"));
    }
    if asked.program && !program {
        answer(Cap::ProgramStatus, false, "probe: no reply to OSC 7501 ; ?");
    }
    let skipped = version.is_none() || crate::runtime_env::var("TERM_PROGRAM").as_deref() == Ok("Apple_Terminal");
    let found = Found {
        asked,
        named: version.is_some(),
        said,
        keys_settled,
        skipped,
        graphics: !skipped && !in_tmux && is_pending(Cap::KittyGraphics),
        pixels: !skipped && is_pending(Cap::MousePixels),
        pane,
    };
    if skipped {
        finish(found, None);
        return;
    }
    arm_deadline();
    let mut out = String::from("\x1b[?2026$p");
    let mut queries = vec![Query::Mode(2026)];
    if found.graphics {
        out.push_str(&format!("\x1b_Gi={GRAPHICS_ID},s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\"));
        queries.push(Query::Graphics);
    }
    if found.pixels {
        out.push_str("\x1b[16t\x1b[?1016$p");
        queries.extend([Query::CellSize, Query::Mode(1016)]);
    }
    out.push_str("\x1b[c");
    enqueue(Owner::Second(found), queries);
    write(&out);
}

fn cell_text() -> String {
    match *CELL_PIXELS.lock().unwrap_or_else(|error| error.into_inner()) {
        Some((width, height)) => format!("{width}x{height}px"),
        None => "size unknown".to_string(),
    }
}

fn tmux_images(pane: Option<(Option<crate::terminal_io::images::TmuxPane>, std::time::Instant)>) {
    let has_pane = env("TMUX_PANE").is_some();
    let (facts, at) = match pane {
        Some((facts, at)) => (facts, at),
        None => (None, std::time::Instant::now()),
    };
    super::term_images::note_pane(facts.clone(), at, has_pane);
    let (kitty, iterm) = crate::terminal_io::images::tmux_verdict(facts.as_ref(), version_reply().as_deref(), has_pane);
    answer(Cap::KittyGraphics, kitty.value, &format!("probe: {}", kitty.source));
    answer(Cap::ItermImages, iterm.value, &format!("probe: {}", iterm.source));
    let yes = |value: bool| if value { "yes" } else { "no" };
    log(&match facts.filter(|_| has_pane) {
        None => format!("tmux images: kitty no, iTerm2 no ({})", iterm.source),
        Some(pane) => format!(
            "tmux images: passthrough {}, focus events {}, kitty {}, iTerm2 {}, pane's top-left at row {}, column {} (from 0)",
            match pane.passthrough {
                crate::terminal_io::images::Passthrough::Off => "off",
                crate::terminal_io::images::Passthrough::On => "on",
                crate::terminal_io::images::Passthrough::All => "all",
            },
            if pane.has_focus_events { "on" } else { "off" },
            yes(kitty.value),
            yes(iterm.value),
            pane.top,
            pane.left,
        ),
    });
    super::frame_clock::changed();
}

fn finish(found: Found, batch: Option<Batch>) {
    let flushed = batch.is_some();
    let mut batch = batch.unwrap_or(Batch { owner: Owner::Theme, slots: Vec::new() });
    let sync = match batch.take(Query::Mode(2026)) {
        Some(Reply::Mode(status)) => Some(status),
        _ => None,
    };
    let graphics = match batch.take(Query::Graphics) {
        Some(Reply::Graphics(message)) => Some(message),
        _ => None,
    };
    if let Some(status) = sync {
        answer(Cap::SynchronizedOutput, (1..=3).contains(&status), &format!("probe: DECRPM 2026 status={status}"));
    }
    if found.graphics && flushed {
        let name = VERSION_NAME
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
            .or_else(crate::daemon_client::terminal_name);
        let shown = name.as_deref().unwrap_or("null");
        let source = match &graphics {
            None => "probe: no reply to the graphics query".to_string(),
            Some(message) => format!("probe: graphics reply {message}, terminal {shown}"),
        };
        answer(Cap::KittyGraphics, graphics.is_some() && kitty_graphics(name.as_deref()), &source);
    }
    if let Some(Reply::CellSize(height, width)) = batch.take(Query::CellSize) {
        if width > 0 && height > 0 {
            *CELL_PIXELS.lock().unwrap_or_else(|error| error.into_inner()) = Some((width, height));
        }
    }
    if let Some(Reply::Mode(status)) = batch.take(Query::Mode(1016)) {
        answer(Cap::MousePixels, (1..=3).contains(&status), &format!("probe: DECRPM 1016 status={status}, cell {}", cell_text()));
    }
    if env("TMUX").is_some() {
        tmux_images(found.pane);
    }
    disarm_deadline();
    deadline();
    let listed: Vec<String> = {
        let readings = readings();
        Cap::ALL
            .iter()
            .zip(readings.iter())
            .map(|(cap, reading)| {
                let (value, source) = match reading {
                    Reading::Settled { value, source } => (*value, source),
                    Reading::Pending { likely, source } => (*likely, source),
                };
                format!("{}={} ({source})", cap.name(), if value { "yes" } else { "no" })
            })
            .collect()
    };
    let mut line = format!("Terminal capabilities: {}", listed.join("; "));
    if !found.keys_settled {
        line.push_str(&format!("; terminal said: {}", found.said));
    }
    if sync.is_none() {
        if found.skipped {
            let why = if found.named {
                "Apple_Terminal"
            } else if found.asked.version {
                "no XTVERSION reply"
            } else {
                "XTVERSION not asked"
            };
            line.push_str(&format!("; DECRQM 2026 not asked ({why})"));
        } else {
            line.push_str("; no reply to DECRQM 2026");
        }
    }
    log(&line);
    let set = |name: &str| if env(name).is_some() { "set" } else { "unset" };
    log(&format!(
        "DECSTBM: {} (TMUX={} ZELLIJ={} TERM_PROGRAM={} TERM={})",
        if *DECSTBM { "enabled" } else { "gated" },
        set("TMUX"),
        if crate::runtime_env::var_os("ZELLIJ").is_some() { "set" } else { "unset" },
        crate::runtime_env::var("TERM_PROGRAM").unwrap_or_else(|_| "unset".into()),
        crate::runtime_env::var("TERM").unwrap_or_else(|_| "unset".into()),
    ));
}

static DECSTBM: LazyLock<bool> = LazyLock::new(|| {
    if crate::runtime_env::var("CLAUDE_BG_BACKEND").as_deref() == Ok("daemon") {
        return false;
    }
    let tmux = env("TMUX").is_some();
    let sync = if !tmux && forced("CLAUDE_CODE_FORCE_SYNC_OUTPUT") {
        true
    } else {
        match Setting::read().reading(Cap::SynchronizedOutput) {
            Reading::Settled { value, .. } => value,
            Reading::Pending { likely, .. } => likely,
        }
    };
    sync && !tmux
        && crate::runtime_env::var_os("ZELLIJ").is_none()
        && !jetbrains()
        && crate::runtime_env::var("TERM_PROGRAM").as_deref() != Ok("vscode")
        && env("WT_SESSION").is_none()
});

fn coerce(text: &str) -> Option<(u64, u64, u64)> {
    let start = text.find(|c: char| c.is_ascii_digit())?;
    let mut parts = text[start..].split('.').map(|part| {
        let end = part.find(|c: char| !c.is_ascii_digit()).unwrap_or(part.len());
        (&part[..end], end == part.len())
    });
    let (major, whole) = parts.next()?;
    let major = major.parse().ok()?;
    let mut version = (major, 0, 0);
    if whole {
        if let Some((minor, whole)) = parts.next().filter(|(digits, _)| !digits.is_empty()) {
            version.1 = minor.parse().ok()?;
            if whole {
                if let Some((patch, _)) = parts.next().filter(|(digits, _)| !digits.is_empty()) {
                    version.2 = patch.parse().ok()?;
                }
            }
        }
    }
    Some(version)
}

fn iterm_images(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("iTerm2") else { return false };
    if !rest.starts_with(char::is_whitespace) {
        return false;
    }
    coerce(rest.trim()).is_some_and(|version| version >= (3, 5, 0))
}

fn kitty_graphics(name: Option<&str>) -> bool {
    let Some(name) = name else { return false };
    if let Some(rest) = name.strip_prefix("kitty(") {
        return coerce(rest).is_some_and(|version| version >= (0, 28, 0));
    }
    ["kitty", "ghostty"].iter().any(|terminal| name == *terminal || name.starts_with(&format!("{terminal} ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn an_osc11_answer_counts_only_once_its_da1_arrives() {
        use crate::system_theme::testing::{question_sent, set_state, state};
        let saved = state();
        set_state((None, saved.1));
        question_sent();
        expect_background();
        handle(&Event::BackgroundColor("rgb:ffff/ffff/ffff".into()));
        assert_eq!(state().0, None);
        handle(&Event::PrimaryDeviceAttributes);
        assert_eq!(state(), (Some("light"), 1));
        question_sent();
        expect_background();
        handle(&Event::PrimaryDeviceAttributes);
        assert_eq!(state(), (Some("light"), 2));
        handle(&Event::BackgroundColor("rgb:0000/0000/0000".into()));
        handle(&Event::PrimaryDeviceAttributes);
        assert_eq!(state().0, Some("light"));
        set_state(saved);
    }

    #[test]
    fn versions_coerce_like_semver() {
        assert_eq!(coerce("3.6.6"), Some((3, 6, 6)));
        assert_eq!(coerce("0.35.2)"), Some((0, 35, 2)));
        assert_eq!(coerce("v3"), Some((3, 0, 0)));
        assert_eq!(coerce("build"), None);
    }

    #[test]
    fn pointer_shape_restores_only_after_a_hover_and_deduplicates_moves() {
        let state = AtomicU8::new(UNTOUCHED);
        assert_eq!(pointer_transition(&state, false), "");
        assert_eq!(release(&state), "");
        assert_eq!(pointer_transition(&state, true), "\x1b]22;pointer\x1b\\");
        assert_eq!(pointer_transition(&state, true), "");
        assert_eq!(pointer_transition(&state, false), "\x1b]22;default\x1b\\");
        assert_eq!(pointer_transition(&state, false), "");
        assert_eq!(release(&state), "\x1b]22;default\x1b\\\x1b]22;\x1b\\");
        assert_eq!(release(&state), "");
    }

    #[test]
    fn pointer_shapes_require_both_the_rollout_and_a_supported_profile() {
        let enabled = serde_json::Value::Bool(true);
        for terminal in ["kitty", "ghostty"] {
            assert!(supports_pointer(Some(&enabled), terminal));
            assert!(!supports_pointer(None, terminal));
            assert!(!supports_pointer(Some(&serde_json::Value::Bool(false)), terminal));
        }
        for terminal in ["wezterm", "xterm", "tmux", "unknown"] {
            assert!(!supports_pointer(Some(&enabled), terminal));
        }
    }

    #[test]
    fn image_terminals_by_name() {
        assert!(iterm_images("iTerm2 3.5.0"));
        assert!(!iterm_images("iTerm2 3.4.19"));
        assert!(!iterm_images("iTerm23.5"));
        assert!(kitty_graphics(Some("kitty(0.35.2)")));
        assert!(!kitty_graphics(Some("kitty(0.27.0)")));
        assert!(kitty_graphics(Some("ghostty 1.2.0")));
        assert!(!kitty_graphics(Some("WezTerm 2024")));
        assert!(!kitty_graphics(None));
    }

    #[test]
    fn st_terminals() {
        let st = |terminal: &str| Setting { terminal: Some(terminal.into()), bg_worker: false, multiplexed: false, tmux: false }.st();
        assert!(st("st"));
        assert!(st("st-256color"));
        assert!(st("stterm-256color"));
        assert!(!st("stx"));
    }

    #[test]
    fn inside_tmux_the_picture_readings_wait_for_the_pane() {
        let tmux = Setting { terminal: Some("tmux".into()), bg_worker: false, multiplexed: true, tmux: true };
        for cap in [Cap::KittyGraphics, Cap::ItermImages] {
            assert!(matches!(tmux.reading(cap), Reading::Pending { likely: false, source } if source == TMUX_WAITING));
        }
        let screen = Setting { terminal: Some("screen".into()), bg_worker: false, multiplexed: true, tmux: false };
        assert!(matches!(screen.reading(Cap::KittyGraphics), Reading::Settled { value: false, source } if source == "env: inside screen"));
        assert!(matches!(screen.reading(Cap::ItermImages), Reading::Settled { value: false, source } if source == "env: inside screen, not supported"));
    }
}
