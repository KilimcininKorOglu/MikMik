use serde_json::{json, Map, Value};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::hooks::{HookEvent, HookRunner};
use crate::tools::Runtime;

const TITLE: &str = "Claude Code";

pub(crate) const DIALOG_IDLE: Duration = Duration::from_millis(6000);

const BELL_GAP: Duration = Duration::from_millis(500);

const CHANNELS: [&str; 7] = ["auto", "iterm2", "terminal_bell", "iterm2_with_bell", "kitty", "ghostty", "notifications_disabled"];

const IDLE_DEFAULT_MS: u64 = 60_000;

const PRESENT_WINDOW: Duration = Duration::from_millis(60_000);

#[derive(Clone, Debug)]
pub(crate) struct Notification {
    pub message: String,
    pub notification_type: &'static str,
    pub title: Option<String>,
}

impl Notification {
    pub(crate) fn new(message: impl Into<String>, notification_type: &'static str) -> Self {
        Notification { message: message.into(), notification_type, title: None }
    }
}

static OUTBOX: Mutex<String> = Mutex::new(String::new());

static PRESENCE: Mutex<Presence> = Mutex::new(Presence { last_interaction: None, focused: None, focus_gained_at: None });

struct Presence {
    last_interaction: Option<Instant>,
    focused: Option<bool>,
    focus_gained_at: Option<Instant>,
}

pub(crate) fn note_interaction() {
    if let Ok(mut presence) = PRESENCE.lock() {
        presence.last_interaction = Some(Instant::now());
    }
}

pub(crate) fn note_focus(focused: bool) {
    if let Ok(mut presence) = PRESENCE.lock() {
        presence.focused = Some(focused);
        if focused {
            presence.focus_gained_at = Some(Instant::now());
        }
    }
}

pub(crate) fn focus_gained_at() -> Option<Instant> {
    PRESENCE.lock().ok().and_then(|presence| presence.focus_gained_at)
}

pub(crate) fn terminal_focused() -> Option<bool> {
    PRESENCE.lock().ok().and_then(|presence| presence.focused)
}

pub(crate) fn last_interaction() -> Instant {
    PRESENCE.lock().ok().and_then(|presence| presence.last_interaction).unwrap_or_else(crate::tui::process_started)
}

const KEYBOARD_REST: Duration = Duration::from_millis(1500);

pub(crate) async fn until_keyboard_rests() {
    loop {
        let quiet = last_interaction().elapsed();
        if quiet >= KEYBOARD_REST {
            return;
        }
        tokio::time::sleep(KEYBOARD_REST - quiet).await;
    }
}

pub(crate) fn user_present() -> bool {
    let focused = PRESENCE.lock().ok().and_then(|presence| presence.focused);
    focused.unwrap_or_else(|| last_interaction().elapsed() < PRESENT_WINDOW)
}

pub(crate) fn terminal_focus() -> Option<bool> {
    PRESENCE.lock().ok().and_then(|presence| presence.focused)
}

pub(crate) fn send(rt: &Arc<Runtime>, notification: Notification) {
    send_from(rt.hooks.clone(), session_fields(rt), notification);
}

pub(crate) async fn send_reporting(rt: &Arc<Runtime>, notification: Notification) -> &'static str {
    deliver(&rt.hooks, session_fields(rt), &notification).await
}

pub(crate) fn send_from(hooks: Arc<HookRunner>, session: Map<String, Value>, notification: Notification) {
    let delivery = async move {
        deliver(&hooks, session, &notification).await;
    };
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            handle.spawn(delivery);
        }
        // A screen that runs outside the async runtime delivers on a
        // thread of its own.
        Err(_) => {
            std::thread::spawn(move || {
                if let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() {
                    runtime.block_on(delivery);
                }
            });
        }
    }
}

pub(crate) fn auth_success(rt: &Arc<Runtime>) {
    send(rt, auth_success_notice());
}

pub(crate) fn auth_success_notice() -> Notification {
    Notification::new("Claude Code login successful", "auth_success")
}

pub(crate) fn auth_storage_failure(rt: &Arc<Runtime>, transient: bool) {
    send(rt, auth_storage_failure_notice(transient));
}

pub(crate) fn auth_storage_failure_notice(transient: bool) -> Notification {
    let message = if transient {
        "Claude Code login needs attention: credentials may not have been saved"
    } else {
        "Claude Code login needs attention: credentials could not be saved"
    };
    Notification::new(message, "auth_storage_failure")
}

pub(crate) fn permission_dialog(tool: &str) -> Notification {
    let text = match tool {
        "EnterPlanMode" => "Claude Code wants to enter plan mode",
        "ExitPlanMode" => "Claude Code needs your approval for the plan",
        _ => "Claude needs your permission",
    };
    Notification::new(text, "permission_prompt")
}

pub(crate) fn auto_mode_notice() -> Notification {
    Notification::new("Auto mode has a classifier billing notice to acknowledge", "agent_needs_input")
}

pub(crate) fn idle_prompt() -> Notification {
    Notification::new("Claude is waiting for your input", "idle_prompt")
}

async fn deliver(hooks: &HookRunner, session: Map<String, Value>, notification: &Notification) -> &'static str {
    let configured = configured_channel();
    run_hook(hooks, session, notification).await;
    let method = match configured.as_str() {
        "auto" => auto_method().await,
        "iterm2" => "iterm2",
        "iterm2_with_bell" => "iterm2_with_bell",
        "kitty" => "kitty",
        "ghostty" => "ghostty",
        "terminal_bell" => "terminal_bell",
        "notifications_disabled" => "disabled",
        _ => "none",
    };
    write_method(method, notification);
    method
}

fn configured_channel() -> String {
    let valid = |value: &Value| value.as_str().filter(|channel| CHANNELS.contains(channel)).map(str::to_string);
    if let Some(channel) = crate::config::setting_by_source("preferredNotifChannel").iter().rev().find_map(|(_, value)| valid(value)) {
        return channel;
    }
    crate::config::read_global_root()
        .get("preferredNotifChannel")
        .and_then(valid)
        .filter(|channel| channel != "auto")
        .unwrap_or_else(|| "auto".to_string())
}

async fn run_hook(hooks: &HookRunner, mut payload: Map<String, Value>, notification: &Notification) {
    if !hooks.has(HookEvent::Notification) {
        return;
    }
    payload.insert("hook_event_name".into(), json!("Notification"));
    payload.insert("message".into(), json!(notification.message));
    if let Some(title) = &notification.title {
        payload.insert("title".into(), json!(title));
    }
    payload.insert("notification_type".into(), json!(notification.notification_type));
    let payload = Value::Object(payload);
    let session_id = payload["session_id"].as_str().unwrap_or_default().to_string();
    let run = hooks.run_event(HookEvent::Notification, Some(notification.notification_type), "", &payload).await;
    hooks.stream_progress(&run.records, &session_id);
}

pub(crate) fn session_fields(rt: &Runtime) -> Map<String, Value> {
    let (session_id, transcript, prompt_id) = rt
        .session
        .lock()
        .ok()
        .and_then(|guard| {
            guard.as_ref().map(|session| (session.id.clone(), session.path.to_string_lossy().into_owned(), session.record.prompt_id.clone()))
        })
        .unwrap_or_else(|| (crate::runtime_env::var("CLAUDE_SESSION_ID").unwrap_or_default(), String::new(), None));
    let mut map = Map::new();
    map.insert("session_id".into(), json!(session_id));
    map.insert("transcript_path".into(), json!(transcript));
    map.insert("cwd".into(), json!(rt.cwd()));
    if let Some(prompt_id) = prompt_id {
        map.insert("prompt_id".into(), json!(prompt_id));
    }
    if let Some(agent) = crate::main_agent::current() {
        map.insert("agent_type".into(), json!(agent.agent_type));
    }
    map
}

pub(crate) fn hooks_only(rt: &Runtime, notification: Notification) {
    let (hooks, session) = (rt.hooks.clone(), session_fields(rt));
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move { run_hook(&hooks, session, &notification).await });
    }
}

pub(crate) fn permission_hook_timer(rt: &Arc<Runtime>, tool: &str) -> Option<tokio::sync::oneshot::Sender<()>> {
    if crate::env_registry::env_bool("CLAUDE_CODE_DISABLE_PERMISSION_PROMPT_NOTIFY_HOOKS") {
        return None;
    }
    let (guard, cancelled) = tokio::sync::oneshot::channel::<()>();
    let hooks = rt.hooks.clone();
    let session = session_fields(rt);
    let notification = Notification::new(format!("Claude needs your permission to use {}", display_tool_name(tool)), "permission_prompt");
    tokio::spawn(async move {
        tokio::select! {
            _ = tokio::time::sleep(DIALOG_IDLE) => run_hook(&hooks, session, &notification).await,
            _ = cancelled => {}
        }
    });
    Some(guard)
}

fn display_tool_name(name: &str) -> String {
    let last = name.rsplit("__").next().filter(|part| !part.is_empty()).unwrap_or(name);
    let mut shown = String::with_capacity(last.len());
    let mut in_word = false;
    for ch in last.chars().map(|ch| if ch == '_' { ' ' } else { ch }) {
        let word = ch.is_ascii_alphanumeric();
        shown.push(if word && !in_word { ch.to_ascii_uppercase() } else { ch });
        in_word = word;
    }
    shown
}

pub(crate) fn idle_threshold() -> Duration {
    let ms = crate::config::read_global_root().get("messageIdleNotifThresholdMs").and_then(Value::as_u64).unwrap_or(IDLE_DEFAULT_MS);
    Duration::from_millis(ms.min(2_147_483_647))
}

fn terminal() -> Option<String> {
    crate::bg_rv::attacher().and_then(|attacher| attacher.terminal).or_else(crate::tips::terminal)
}

async fn auto_method() -> &'static str {
    match terminal().as_deref() {
        Some("Apple_Terminal") => {
            if apple_bell_off().await { "terminal_bell" } else { "no_method_available" }
        }
        Some("iTerm.app") => "iterm2",
        Some("kitty") => "kitty",
        Some("ghostty") => "ghostty",
        _ => "no_method_available",
    }
}

async fn apple_bell_off() -> bool {
    let log = |detail: &str| crate::skills::debug_log_line(&format!("Failed to read Apple Terminal bell setting: {detail}"));
    let output = |program: &'static str, args: &'static [&'static str]| async move {
        crate::platform::command_async(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .await
    };
    let profile = match output("osascript", &["-e", "tell application \"Terminal\" to name of current settings of front window"]).await {
        Ok(out) => String::from_utf8_lossy(&out.stdout).trim().to_string(),
        Err(error) => {
            crate::skills::debug_log_at("ERROR", &format!("Failed to read Apple Terminal bell setting: {error}"));
            return false;
        }
    };
    if profile.is_empty() {
        return false;
    }
    let exported = match output("defaults", &["export", "com.apple.Terminal", "-"]).await {
        Ok(out) if out.status.success() => out.stdout,
        Ok(_) => return false,
        Err(error) => {
            crate::skills::debug_log_at("ERROR", &format!("Failed to read Apple Terminal bell setting: {error}"));
            return false;
        }
    };
    let Some(Value::Object(root)) = parse_plist(&String::from_utf8_lossy(&exported)) else {
        log("defaults export is not a plist dict");
        return false;
    };
    let Some(Value::Object(settings)) = root.get("Window Settings").and_then(|windows| windows.get(&profile)) else {
        log("no settings dict for the current profile");
        return false;
    };
    settings.get("Bell") == Some(&Value::Bool(false))
}

fn write_method(method: &str, notification: &Notification) {
    let title = || notification.title.as_deref().filter(|title| !title.is_empty()).unwrap_or(TITLE);
    match method {
        "iterm2" => queue(&iterm2(notification)),
        "iterm2_with_bell" => {
            queue(&iterm2(notification));
            queue(BELL);
        }
        "kitty" => queue(&kitty(&notification.message, title(), kitty_id())),
        "ghostty" => queue(&wrap(&osc(&["777", "notify", &sanitize(title()), &sanitize(&notification.message)]))),
        "terminal_bell" => queue(BELL),
        _ => {}
    }
}

const BELL: &str = "\x07";

fn iterm2(notification: &Notification) -> String {
    let text = match notification.title.as_deref().filter(|title| !title.is_empty()) {
        Some(title) => format!("{title}: {}", notification.message),
        None => notification.message.clone(),
    };
    wrap(&osc(&["9", &sanitize(&text)]))
}

fn kitty(message: &str, title: &str, id: u32) -> String {
    [
        wrap(&osc(&["99", &format!("i={id}:d=0:p=title"), &sanitize(title)])),
        wrap(&osc(&["99", &format!("i={id}:p=body"), &sanitize(message)])),
        wrap(&osc(&["99", &format!("i={id}:d=1:a=focus"), ""])),
    ]
    .concat()
}

fn kitty_id() -> u32 {
    let bytes = uuid::Uuid::new_v4().into_bytes();
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) % 10_000
}

fn sanitize(text: &str) -> String {
    text.chars().map(|ch| if (ch as u32) < 32 || (127..=159).contains(&(ch as u32)) { ' ' } else { ch }).collect()
}

fn osc(parts: &[&str]) -> String {
    let end = if terminal().as_deref() == Some("kitty") { "\x1b\\" } else { "\x07" };
    format!("\x1b]{}{end}", parts.join(";"))
}

fn wrap(sequence: &str) -> String {
    let doubled = || sequence.replace('\x1b', "\x1b\x1b");
    match multiplexer().as_deref() {
        Some("tmux") => format!("\x1bPtmux;{}\x1b\\", doubled()),
        Some("screen") => format!("\x1bP{}\x1b\\", doubled()),
        _ => sequence.to_string(),
    }
}

fn multiplexer() -> Option<String> {
    if let Some(attacher) = crate::bg_rv::attacher() {
        return attacher.mux;
    }
    let set = |name: &str| crate::config::launch_env(name).is_some_and(|value| !value.is_empty());
    if set("TMUX") {
        Some("tmux".into())
    } else if set("STY") {
        Some("screen".into())
    } else if set("ZELLIJ") {
        Some("zellij".into())
    } else {
        None
    }
}

fn queue(text: &str) {
    if let Ok(mut outbox) = OUTBOX.lock() {
        outbox.push_str(text);
    }
}

pub(crate) fn flush() {
    let pending = match OUTBOX.lock() {
        Ok(mut outbox) if !outbox.is_empty() => std::mem::take(&mut *outbox),
        _ => return,
    };
    use std::io::Write;
    let mut out = std::io::stdout();
    let _ = out.write_all(pending.as_bytes());
    let _ = out.flush();
}

static LAST_BELL: Mutex<Option<Instant>> = Mutex::new(None);

pub(crate) fn reveal_bell() {
    if !crate::terminal_setup::screen_reader() {
        return;
    }
    let Ok(mut last) = LAST_BELL.lock() else { return };
    if last.is_some_and(|at| at.elapsed() < BELL_GAP) {
        return;
    }
    *last = Some(Instant::now());
    queue(BELL);
}

#[derive(Default)]
pub(crate) struct IdleCue {
    completed: Option<Instant>,
    due: Option<Instant>,
    waiting_for_agents: bool,
    notified: Option<Instant>,
}

pub(crate) struct IdleScene {
    pub loading: bool,
    pub last_interaction: Instant,
    pub background_agents: bool,
    pub dialog_on_screen: bool,
    pub loop_wakeup: bool,
}

impl IdleCue {
    pub(crate) fn completed(&mut self, now: Instant) {
        self.completed = Some(now);
        self.waiting_for_agents = false;
        self.due = Some(now + idle_threshold());
    }

    pub(crate) fn due(&self) -> Option<Instant> {
        self.due
    }

    pub(crate) fn poll(&mut self, now: Instant, scene: &IdleScene) -> bool {
        if scene.loading {
            self.due = None;
            self.waiting_for_agents = false;
            return false;
        }
        let Some(completed) = self.completed else {
            return false;
        };
        if self.waiting_for_agents {
            if !scene.background_agents {
                self.waiting_for_agents = false;
                self.due = Some(now + idle_threshold());
            }
            return false;
        }
        if !self.due.is_some_and(|due| now >= due) {
            return false;
        }
        self.due = None;
        if scene.last_interaction > completed {
            return false;
        }
        if scene.background_agents {
            self.waiting_for_agents = true;
            return false;
        }
        if scene.dialog_on_screen || scene.loop_wakeup || now.duration_since(completed) < idle_threshold() || self.notified == Some(completed) {
            return false;
        }
        self.notified = Some(completed);
        true
    }
}

pub(crate) struct DialogCue {
    notification: Notification,
    shown: Instant,
    next_check: Instant,
    sent: bool,
}

impl DialogCue {
    pub(crate) fn shown(notification: Notification, now: Instant) -> Self {
        reveal_bell();
        DialogCue { notification, shown: now, next_check: now + DIALOG_IDLE, sent: false }
    }

    pub(crate) fn poll(&mut self, now: Instant, last_interaction: Instant) -> Option<Notification> {
        if self.sent || now < self.next_check {
            return None;
        }
        self.next_check = now + DIALOG_IDLE;
        if now.duration_since(last_interaction.max(self.shown)) < DIALOG_IDLE {
            return None;
        }
        self.sent = true;
        Some(self.notification.clone())
    }
}

const IDLE_NEEDS: &str = "send a prompt to start";

const NEEDS_SHOWN: usize = 120;

pub(crate) struct AgentRow<'a> {
    pub id: &'a str,
    pub band: &'static str,
    pub label: &'a str,
    pub needs: Option<&'a str>,
    pub outcome: Option<&'static str>,
    pub self_driving: bool,
}

pub(crate) struct AgentWatch {
    bands: std::collections::HashMap<String, &'static str>,
    hooks: Arc<HookRunner>,
    session: Map<String, Value>,
}

impl AgentWatch {
    pub(crate) fn new(cwd: &std::path::Path) -> Self {
        let loaded = crate::config::load_settings(cwd, None, None, false);
        let hooks = crate::config::session_hooks(cwd, &loaded);
        let hooks = Arc::new(HookRunner::new(hooks, cwd.to_path_buf(), true).gated_by_trust(true, cwd));
        let id = uuid::Uuid::new_v4().to_string();
        let mut session = Map::new();
        session.insert("session_id".into(), json!(id));
        session.insert("transcript_path".into(), json!(crate::config::project_dir(cwd).join(format!("{id}.jsonl"))));
        session.insert("cwd".into(), json!(cwd));
        AgentWatch { bands: Default::default(), hooks, session }
    }

    pub(crate) fn observe<'a>(&mut self, rows: impl IntoIterator<Item = AgentRow<'a>>) {
        for notification in transitions(&mut self.bands, rows) {
            send_from(self.hooks.clone(), self.session.clone(), notification);
        }
    }

    pub(crate) fn send(&self, notification: Notification) {
        send_from(self.hooks.clone(), self.session.clone(), notification);
    }

    pub(crate) fn session_id(&self) -> &str {
        self.session.get("session_id").and_then(Value::as_str).unwrap_or_default()
    }
}

fn transitions<'a>(bands: &mut std::collections::HashMap<String, &'static str>, rows: impl IntoIterator<Item = AgentRow<'a>>) -> Vec<Notification> {
    const IDLE_SEED: &str = "idle-seed";
    let mut next = std::collections::HashMap::new();
    let mut out = Vec::new();
    for row in rows {
        let before = bands.get(row.id).copied();
        let seeding = row.band == "blocked" && row.needs == Some(IDLE_NEEDS);
        next.insert(row.id.to_string(), if seeding { before.unwrap_or(IDLE_SEED) } else { row.band });
        let Some(before) = before else { continue };
        if before == row.band || seeding {
            continue;
        }
        match row.band {
            "blocked" => out.push(Notification::new(
                match row.needs.filter(|needs| !needs.is_empty()) {
                    Some(needs) => format!("{} needs your input: {}", row.label, clip(needs, NEEDS_SHOWN)),
                    None => format!("{} needs your input", row.label),
                },
                "agent_needs_input",
            )),
            "completed" => {
                let outcome = row.outcome.unwrap_or_default();
                if outcome != "stopped" && !row.self_driving && !(before == IDLE_SEED && outcome == "success") {
                    let verb = if outcome == "failure" { "failed" } else { "finished" };
                    out.push(Notification::new(format!("{} {verb}", row.label), "agent_completed"));
                }
            }
            _ => {}
        }
    }
    *bands = next;
    out
}

fn clip(text: &str, width: usize) -> String {
    if text.encode_utf16().count() <= width {
        return text.to_string();
    }
    let keep = width.saturating_sub(1);
    let mut out = String::new();
    let mut units = 0;
    for ch in text.chars() {
        if units + ch.len_utf16() > keep {
            break;
        }
        units += ch.len_utf16();
        out.push(ch);
    }
    out.push('\u{2026}');
    out
}

fn parse_plist(xml: &str) -> Option<Value> {
    let start = xml.find("<plist")?;
    let mut parser = PlistParser { text: xml, at: start + xml[start..].find('>')? + 1 };
    let value = parser.value()?;
    parser.skip_space();
    parser.text[parser.at..].starts_with("</plist>").then_some(value)
}

struct PlistParser<'a> {
    text: &'a str,
    at: usize,
}

impl<'a> PlistParser<'a> {
    fn rest(&self) -> &'a str {
        &self.text[self.at..]
    }

    fn skip_space(&mut self) {
        loop {
            let rest = self.rest();
            let trimmed = rest.trim_start();
            self.at += rest.len() - trimmed.len();
            if trimmed.starts_with("<!--") {
                match trimmed.find("-->") {
                    Some(end) => self.at += end + 3,
                    None => {
                        self.at = self.text.len();
                        return;
                    }
                }
            } else {
                return;
            }
        }
    }

    fn open_tag(&mut self) -> Option<(String, bool)> {
        self.skip_space();
        let rest = self.rest();
        if !rest.starts_with('<') || rest.starts_with("</") {
            return None;
        }
        let end = rest.find('>')?;
        let inner = &rest[1..end];
        let closed = inner.ends_with('/');
        let name = inner.trim_end_matches('/').split_whitespace().next()?.to_string();
        self.at += end + 1;
        Some((name, closed))
    }

    fn close_tag(&mut self, name: &str) -> Option<()> {
        self.skip_space();
        let tag = format!("</{name}>");
        self.rest().starts_with(&tag).then(|| self.at += tag.len())
    }

    fn text_until_close(&mut self, name: &str) -> Option<String> {
        let tag = format!("</{name}>");
        let end = self.rest().find(&tag)?;
        let raw = &self.rest()[..end];
        let text = unescape(raw);
        self.at += end + tag.len();
        Some(text)
    }

    fn value(&mut self) -> Option<Value> {
        let (name, closed) = self.open_tag()?;
        match (name.as_str(), closed) {
            ("true", true) => Some(Value::Bool(true)),
            ("false", true) => Some(Value::Bool(false)),
            ("dict", true) => Some(Value::Object(Map::new())),
            ("array", true) => Some(Value::Array(Vec::new())),
            ("string" | "data" | "date", true) => Some(Value::String(String::new())),
            ("dict", false) => {
                let mut map = Map::new();
                loop {
                    self.skip_space();
                    if self.close_tag("dict").is_some() {
                        return Some(Value::Object(map));
                    }
                    let (key_tag, key_closed) = self.open_tag()?;
                    if key_tag != "key" {
                        return None;
                    }
                    let key = if key_closed { String::new() } else { self.text_until_close("key")? };
                    let value = self.value()?;
                    map.insert(key, value);
                }
            }
            ("array", false) => {
                let mut list = Vec::new();
                loop {
                    self.skip_space();
                    if self.close_tag("array").is_some() {
                        return Some(Value::Array(list));
                    }
                    list.push(self.value()?);
                }
            }
            ("string" | "data" | "date", false) => self.text_until_close(&name).map(Value::String),
            ("integer", false) => {
                let text = self.text_until_close("integer")?;
                Some(text.trim().parse::<i64>().map(Value::from).unwrap_or(Value::String(text)))
            }
            ("real", false) => {
                let text = self.text_until_close("real")?;
                Some(text.trim().parse::<f64>().ok().and_then(|number| serde_json::Number::from_f64(number)).map(Value::Number).unwrap_or(Value::String(text)))
            }
            _ => None,
        }
    }
}

fn unescape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let Some(end) = rest.find(';') else { break };
        let entity = &rest[1..end];
        let decoded = match entity {
            "lt" => Some('<'),
            "gt" => Some('>'),
            "amp" => Some('&'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => entity
                .strip_prefix("#x")
                .or_else(|| entity.strip_prefix("#X"))
                .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                .or_else(|| entity.strip_prefix('#').and_then(|dec| dec.parse::<u32>().ok()))
                .and_then(char::from_u32),
        };
        match decoded {
            Some(ch) => {
                out.push(ch);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_names_read_as_the_reference_shows_them() {
        assert_eq!(display_tool_name("Bash"), "Bash");
        assert_eq!(display_tool_name("mcp__github__create_issue"), "Create Issue");
        assert_eq!(display_tool_name("mcp__srv__"), "Mcp  Srv  ");
        assert_eq!(display_tool_name("web_fetch2go"), "Web Fetch2go");
    }

    #[test]
    fn control_characters_become_spaces() {
        assert_eq!(sanitize("a\nb\x1bc\u{9b}d\u{a0}e"), "a b c d\u{a0}e");
    }

    #[test]
    fn kitty_notification_is_title_body_then_focus() {
        let text = kitty("done", "Claude Code", 42);
        let end = if terminal().as_deref() == Some("kitty") { "\x1b\\" } else { "\x07" };
        if multiplexer().is_none() {
            assert_eq!(
                text,
                format!("\x1b]99;i=42:d=0:p=title;Claude Code{end}\x1b]99;i=42:p=body;done{end}\x1b]99;i=42:d=1:a=focus;{end}")
            );
        }
    }

    #[test]
    fn terminal_bell_profile_is_read_from_the_export() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Default Window Settings</key>
	<string>Basic</string>
	<key>Window Settings</key>
	<dict>
		<key>Basic &amp; Co</key>
		<dict>
			<key>Bell</key>
			<false/>
			<key>BackgroundColor</key>
			<data>
			YnBsaXN0MDDUAQIDBAUGBwpYJHZlcnNpb24=
			</data>
			<key>columnCount</key>
			<integer>80</integer>
			<key>Empty</key>
			<string/>
		</dict>
	</dict>
</dict>
</plist>"#;
        let root = parse_plist(xml).unwrap();
        assert_eq!(root["Window Settings"]["Basic & Co"]["Bell"], Value::Bool(false));
        assert_eq!(root["Window Settings"]["Basic & Co"]["columnCount"], json!(80));
        assert_eq!(root["Default Window Settings"], json!("Basic"));
        assert!(parse_plist("<plist><dict><key>a</key></dict></plist>").is_none());
    }

    #[test]
    fn dialog_waits_for_quiet_checked_on_its_interval() {
        let start = Instant::now();
        let mut cue = DialogCue::shown(Notification::new("Claude needs your permission", "permission_prompt"), start);
        assert!(cue.poll(start + Duration::from_millis(5999), start).is_none());
        let typed = start + Duration::from_secs(3);
        assert!(cue.poll(start + DIALOG_IDLE, typed).is_none());
        assert!(cue.poll(start + Duration::from_secs(11), typed).is_none());
        let sent = cue.poll(start + Duration::from_secs(12), typed).expect("due after 9 s of quiet");
        assert_eq!((sent.message.as_str(), sent.notification_type), ("Claude needs your permission", "permission_prompt"));
        assert!(cue.poll(start + Duration::from_secs(24), typed).is_none());
    }

    #[test]
    fn agent_view_notifies_band_changes_after_the_first_look() {
        let row = |id, band, needs, outcome| AgentRow { id, band, label: id, needs, outcome, self_driving: false };
        let mut bands = std::collections::HashMap::new();
        assert!(transitions(&mut bands, [row("a", "active", None, None), row("b", "blocked", Some(IDLE_NEEDS), None)]).is_empty());
        let sent = transitions(&mut bands, [row("a", "blocked", Some("pick one"), None), row("b", "completed", None, Some("success"))]);
        assert_eq!(sent.iter().map(|n| (n.message.as_str(), n.notification_type)).collect::<Vec<_>>(), [("a needs your input: pick one", "agent_needs_input")]);
        let sent = transitions(&mut bands, [row("a", "completed", None, Some("failure"))]);
        assert_eq!(sent[0].message, "a failed");
        assert_eq!(clip(&"x".repeat(121), NEEDS_SHOWN).chars().count(), NEEDS_SHOWN);
    }

    #[test]
    fn idle_notifies_once_per_completion() {
        let start = Instant::now();
        let scene = |last_interaction| IdleScene {
            loading: false,
            last_interaction,
            background_agents: false,
            dialog_on_screen: false,
            loop_wakeup: false,
        };
        let mut cue = IdleCue::default();
        cue.completed(start);
        let threshold = idle_threshold();
        assert!(!cue.poll(start + threshold - Duration::from_millis(1), &scene(start)));
        assert!(cue.poll(start + threshold, &scene(start)));
        assert!(!cue.poll(start + threshold * 2, &scene(start)));
        let next = start + threshold * 3;
        cue.completed(next);
        assert!(!cue.poll(next + threshold, &scene(next + Duration::from_millis(1))));
    }
}
