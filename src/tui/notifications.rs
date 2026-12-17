use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::managed_settings::SettingsFileError;

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Priority {
    Immediate,
    High,
    Medium,
    Low,
}

impl Priority {
    fn parse(name: &str) -> Option<Priority> {
        Some(match name {
            "immediate" => Priority::Immediate,
            "high" => Priority::High,
            "medium" => Priority::Medium,
            "low" => Priority::Low,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Warning,
    Error,
    Success,
    Suggestion,
}

impl Tone {
    fn parse(name: &str) -> Option<Tone> {
        Some(match name {
            "warning" => Tone::Warning,
            "error" => Tone::Error,
            "success" => Tone::Success,
            "suggestion" => Tone::Suggestion,
            _ => return None,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Segment {
    pub text: String,
    pub tone: Option<Tone>,
    pub dim: bool,
    pub bold: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notification {
    pub key: String,
    pub segments: Vec<Segment>,
    pub priority: Priority,
    pub timeout: Duration,
    pub requeue_on_preempt: bool,
    pub invalidates: Vec<String>,
    pub fold: bool,
    pub event: bool,
    pub waits_its_turn: bool,
    pub waits_for_warnings: bool,
    pub displaces_nothing: bool,
    pub leads_lines: bool,
    pub wrap: bool,
    pub was_shown: bool,
    waited: bool,
}

impl Notification {
    pub fn text(key: impl Into<String>, text: impl Into<String>, tone: Option<Tone>, priority: Priority) -> Notification {
        Notification::segments(key, vec![Segment { text: text.into(), tone, dim: tone.is_none(), bold: false }], priority)
    }

    pub fn segments(key: impl Into<String>, segments: Vec<Segment>, priority: Priority) -> Notification {
        Notification {
            key: key.into(),
            segments,
            priority,
            timeout: DEFAULT_TIMEOUT,
            requeue_on_preempt: false,
            invalidates: Vec::new(),
            fold: false,
            event: false,
            waits_its_turn: false,
            waits_for_warnings: false,
            displaces_nothing: false,
            leads_lines: false,
            was_shown: false,
            wrap: false,
            waited: false,
        }
    }

    pub fn timeout(mut self, timeout: Duration) -> Notification {
        self.timeout = timeout;
        self
    }

    pub fn requeue_on_preempt(mut self) -> Notification {
        self.requeue_on_preempt = true;
        self
    }

    pub fn wrapping(mut self) -> Notification {
        self.wrap = true;
        self
    }

    pub fn plain(&self) -> String {
        self.segments.iter().map(|segment| segment.text.as_str()).collect()
    }

    fn coloured_warning(&self) -> bool {
        self.segments.iter().any(|segment| matches!(segment.tone, Some(Tone::Warning | Tone::Error)))
    }

    pub fn is_warning(&self) -> bool {
        !self.displaces_nothing && !self.event && self.coloured_warning()
    }

    fn long_lived(&self) -> bool {
        self.priority != Priority::Immediate && self.timeout >= LONG_LIVED
    }

    fn outranks(&self, other: &Notification) -> bool {
        !self.displaces_nothing && (self.is_warning() || self.coloured_warning() || self.long_lived() || self.priority <= other.priority)
    }

    pub fn from_system(value: &Value) -> Option<Notification> {
        const TEXT_MAX: usize = 1000;
        const COLOR_MAX: usize = 64;
        const TIMEOUT_MAX_MS: f64 = 60_000.0;
        let key = value.get("key").and_then(Value::as_str)?;
        let priority = Priority::parse(value.get("priority").and_then(Value::as_str)?)?;
        let raw = crate::policy_helpers::strip_ansi(value.get("text").and_then(Value::as_str)?);
        let cut = if raw.chars().count() > TEXT_MAX {
            format!("{}\u{2026}", raw.chars().take(TEXT_MAX - 1).collect::<String>())
        } else {
            raw
        };
        let text = one_line(&cut);
        let color = value.get("color").and_then(Value::as_str).filter(|name| name.len() <= COLOR_MAX);
        let tone = color.and_then(Tone::parse);
        let mut note = Notification::segments(key, vec![Segment { text, tone, dim: color.is_none(), bold: false }], priority);
        if let Some(ms) = value.get("timeout_ms").and_then(Value::as_f64).filter(|ms| ms.is_finite()) {
            note.timeout = Duration::from_millis(ms.clamp(0.0, TIMEOUT_MAX_MS) as u64);
        }
        Some(note)
    }
}

fn one_line(text: &str) -> String {
    let breaks = |c: char| matches!(c, '\r' | '\n' | '\u{b}' | '\u{c}');
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(breaks) {
        let (head, tail) = rest.split_at(at);
        let head = head.trim_end();
        let tail = tail.trim_start();
        out.push_str(head);
        out.push(' ');
        rest = tail;
    }
    out.push_str(rest);
    out
}

#[derive(Debug)]
struct Shown {
    note: Notification,
    until: Instant,
    preempted: bool,
}

#[derive(Debug, Default)]
pub struct NotificationQueue {
    current: Option<Shown>,
    queue: Vec<Notification>,
}

fn survives(queued: &Notification, incoming: &Notification) -> bool {
    (queued.priority != Priority::Immediate || queued.requeue_on_preempt || queued.waited || incoming.displaces_nothing)
        && !incoming.invalidates.iter().any(|key| *key == queued.key)
}

const LONG_LIVED: Duration = Duration::from_secs(3600);

fn pick(queue: &[Notification], candidates: &[usize]) -> Option<usize> {
    let brief: Vec<usize> = candidates.iter().copied().filter(|index| !queue[*index].long_lived()).collect();
    let pool = if brief.is_empty() { candidates } else { &brief };
    pool.iter().copied().min_by_key(|index| (queue[*index].priority, *index))
}

impl NotificationQueue {
    pub fn current(&self) -> Option<&Notification> {
        self.current.as_ref().map(|shown| &shown.note)
    }

    pub fn text_of(&self, key: &str) -> Option<String> {
        self.current()
            .filter(|current| current.key == key)
            .or_else(|| self.queue.iter().find(|queued| queued.key == key))
            .map(Notification::plain)
    }

    pub fn add(&mut self, mut note: Notification, now: Instant) {
        super::frame_clock::changed();
        if note.priority == Priority::Immediate && !note.waits_its_turn {
            let displaced = self.current.take().map(|shown| shown.note);
            let queue = std::mem::take(&mut self.queue);
            self.queue = displaced.into_iter().chain(queue).filter(|queued| survives(queued, &note)).collect();
            self.current = Some(Shown { until: now + note.timeout, note, preempted: true });
            return;
        }
        if note.priority == Priority::Immediate {
            note.waited = true;
        }
        if note.fold && self.current().is_some_and(|current| current.key == note.key) {
            self.current = Some(Shown { until: now + note.timeout, note, preempted: false });
            self.process(now);
            return;
        }
        if let Some(index) = self.queue.iter().position(|queued| note.fold && queued.key == note.key) {
            self.queue[index] = note;
            self.process(now);
            return;
        }
        let known = self.current().is_some_and(|current| current.key == note.key)
            || self.queue.iter().any(|queued| queued.key == note.key);
        if !known {
            if self.current().is_some_and(|current| note.invalidates.contains(&current.key)) {
                self.current = None;
            }
            self.queue.retain(|queued| survives(queued, &note));
            self.queue.push(note);
        }
        self.process(now);
    }

    pub fn remove(&mut self, key: &str, now: Instant) {
        if self.find(key).is_some() {
            super::frame_clock::changed();
        }
        if self.current().is_some_and(|current| current.key == key) {
            self.current = None;
        }
        self.queue.retain(|queued| queued.key != key);
        self.process(now);
    }

    pub fn tick(&mut self, now: Instant) {
        if let Some(shown) = self.current.take_if(|shown| now >= shown.until) {
            super::frame_clock::changed();
            if shown.preempted {
                self.queue.retain(|queued| !shown.note.invalidates.contains(&queued.key));
            }
            self.process(now);
        }
        // Nothing but the clock ends the line on show: a loop at rest
        // passes when it is up.
        if let Some(shown) = &self.current {
            super::frame_clock::pass_at(shown.until);
        }
    }

    fn process(&mut self, now: Instant) {
        let current = self.current.as_ref().map(|shown| &shown.note);
        let queue = &self.queue;
        let outranked = |line: &Notification| current.into_iter().chain(queue.iter()).any(|other| other.outranks(line));
        let leads = queue.iter().any(|queued| queued.leads_lines) && !current.is_some_and(|shown| shown.leads_lines);
        let long: Vec<usize> = (0..queue.len()).filter(|index| queue[*index].long_lived()).collect();
        let long_pick = if current.is_some_and(Notification::long_lived) { None } else { pick(queue, &long) };
        let warned = current.is_some_and(Notification::is_warning)
            || queue.iter().enumerate().any(|(index, queued)| queued.is_warning() && (Some(index) == long_pick || !queued.long_lived()));
        let eligible: Vec<usize> = (0..queue.len())
            .filter(|index| {
                let queued = &queue[*index];
                if queued.displaces_nothing {
                    !outranked(queued) && if leads { queued.leads_lines } else { !current.is_some_and(|shown| shown.displaces_nothing) }
                } else {
                    !(warned && queued.waits_for_warnings)
                }
            })
            .collect();
        let Some(index) = pick(queue, &eligible) else { return };
        let next = &queue[index];
        let gives_way = current.map(|shown| {
            shown.priority != Priority::Immediate
                && ((next.priority == Priority::Immediate && next.waited)
                    || (shown.long_lived() && !next.long_lived())
                    || (shown.displaces_nothing && (leads || outranked(shown))))
        });
        if gives_way == Some(false) {
            return;
        }
        let mut note = self.queue.remove(index);
        note.waited = false;
        if note.displaces_nothing {
            note.was_shown = true;
        }
        if let Some(displaced) = self.current.take().map(|shown| shown.note).filter(|displaced| survives(displaced, &note)) {
            self.queue.insert(0, displaced);
        }
        super::frame_clock::changed();
        self.current = Some(Shown { until: now + note.timeout, note, preempted: false });
    }

    pub fn find(&self, key: &str) -> Option<&Notification> {
        self.current().filter(|current| current.key == key).or_else(|| self.queue.iter().find(|queued| queued.key == key))
    }

    pub fn waiting(&self) -> &[Notification] {
        &self.queue
    }

    pub fn replace(&mut self, key: &str, mut note: Notification) {
        super::frame_clock::changed();
        if let Some(shown) = self.current.as_mut().filter(|shown| shown.note.key == key) {
            note.was_shown = shown.note.was_shown;
            shown.note = note;
            return;
        }
        if let Some(queued) = self.queue.iter_mut().find(|queued| queued.key == key) {
            note.was_shown = queued.was_shown;
            *queued = note;
        }
    }
}

pub fn notice_word(count: usize) -> &'static str {
    if count == 1 {
        "notice"
    } else {
        "notices"
    }
}

pub fn slot_overflow_row(count: usize) -> Option<String> {
    (count > 0).then(|| format!("{count} more {} hidden", notice_word(count)))
}

pub(crate) fn system_frame(key: &str, text: &str, priority: &str, color: Option<&str>, timeout_ms: Option<u64>, session_id: &str) -> Value {
    let mut frame = Map::new();
    frame.insert("type".into(), json!("system"));
    frame.insert("subtype".into(), json!("notification"));
    frame.insert("key".into(), json!(key));
    frame.insert("text".into(), json!(text));
    frame.insert("priority".into(), json!(priority));
    if let Some(color) = color {
        frame.insert("color".into(), json!(color));
    }
    if let Some(ms) = timeout_ms {
        frame.insert("timeout_ms".into(), json!(ms));
    }
    frame.insert("session_id".into(), json!(session_id));
    frame.insert("uuid".into(), json!(uuid::Uuid::new_v4().to_string()));
    Value::Object(frame)
}

pub(super) fn settings_in_downloads(errors: &[SettingsFileError]) -> Option<Notification> {
    const TEXT: &str = "This folder is in a connector-downloads folder, where Claude Code saves files from claude.ai connectors, so its settings files aren't used. Run /status to see which.";
    crate::settings_errors::any_in_downloads_folder(errors).then(|| {
        Notification::text("settings-in-downloads", TEXT, Some(Tone::Warning), Priority::Medium).timeout(Duration::from_secs(15))
    })
}

#[derive(Default)]
struct RateLimitWatch {
    inputs: Option<(u64, String, Option<String>, Option<u64>)>,
    shown: Option<String>,
    overage_key: Option<String>,
}

static RATE_LIMIT_WATCH: std::sync::Mutex<Option<RateLimitWatch>> = std::sync::Mutex::new(None);

pub(super) fn rate_limit_warning(model: &str, effort: Option<&str>) -> Option<Notification> {
    let surpassed = crate::quota_state::window_surpassed("overage");
    let inputs = (crate::quota_state::generation(), model.to_string(), effort.map(str::to_string), surpassed.map(f64::to_bits));
    let mut guard = RATE_LIMIT_WATCH.lock().unwrap_or_else(|error| error.into_inner());
    let watch = guard.get_or_insert_with(Default::default);
    if watch.inputs.as_ref() == Some(&inputs) {
        return None;
    }
    watch.inputs = Some(inputs);
    let limits = crate::quota_state::current();
    if limits.status == "allowed" {
        watch.overage_key = None;
    }
    if limits.grace_active && !(limits.grace_paid_by == Some("credits") && crate::quota_state::credits_warn_in_grace()) {
        return None;
    }
    let text = crate::quota_state::warning_text(&limits, surpassed)?;
    if watch.shown.as_deref() == Some(text.as_str()) {
        return None;
    }
    let warning = Segment { text, tone: Some(Tone::Warning), dim: false, bold: false };
    if limits.rate_limit_type.as_deref() == Some("overage") && !limits.is_using_overage && crate::quota_state::member_with_credits() {
        let key = format!(
            "{}:{:?}:{:?}",
            crate::quota_state::account_epoch(),
            limits.surpassed_threshold,
            limits.resets_at
        );
        if watch.overage_key.as_deref() == Some(key.as_str()) {
            return None;
        }
        watch.overage_key = Some(key);
        return Some(Notification::segments("rate-limit-warning", vec![warning], Priority::High));
    }
    if limits.status == "allowed_warning" && limits.rate_limit_type.as_deref() == Some("five_hour") && crate::quota_state::five_hour_warning_quiet() {
        return None;
    }
    watch.shown = Some(warning.text.clone());
    let mut segments = vec![warning];
    if let Some((_, hint)) = crate::quota_state::runway_hint(&limits, model, effort) {
        segments.push(Segment { text: format!(" \u{b7} {hint}"), tone: None, dim: true, bold: false });
    }
    Some(Notification::segments("rate-limit-warning", segments, Priority::High))
}

pub(super) fn ultrareview_active() -> Notification {
    Notification::text(
        "ultrareview-active",
        "Run /code-review ultra after Claude finishes to review these changes in the cloud",
        None,
        Priority::Immediate,
    )
    .timeout(Duration::from_secs(5))
}

pub(super) fn opus48_fast_mode_deprecation(text: String) -> Notification {
    Notification::text("opus48-fast-mode-deprecation", text, Some(Tone::Warning), Priority::Immediate).requeue_on_preempt()
}

pub(super) fn plugin_load_pending(to_load: bool) -> Notification {
    let key = if to_load { "plugin-load-pending" } else { "plugin-reload-pending" };
    Notification::text(key, "Plugins changed. Run /reload-plugins to activate.", Some(Tone::Suggestion), Priority::Low)
}

pub(super) fn advisor(notice: &crate::advisor::StatusNotice) -> Notification {
    match notice {
        crate::advisor::StatusNotice::Consent(text) => Notification::text("fable-advisor-consent", text.as_str(), None, Priority::High),
        _ => {
            let mut note = Notification::text("advisor-experimental", notice.text(), None, Priority::Medium);
            note.fold = true;
            note
        }
    }
}

pub(super) fn direct_message(sent: bool, recipient: &str) -> Notification {
    if sent {
        Notification::text("direct-message-sent", format!("Sent to @{recipient}"), None, Priority::Immediate).timeout(Duration::from_secs(3))
    } else {
        Notification::text(
            "direct-message-failed",
            format!("Couldn't write to @{recipient}'s inbox \u{2014} message not sent. Try again."),
            None,
            Priority::Immediate,
        )
        .timeout(Duration::from_secs(5))
    }
}

pub(super) fn jediterm_scroll_bug() -> Notification {
    Notification::text(
        "jediterm-scroll-bug",
        "scrolling in JetBrains IDE 2025.2 terminals is experimental \u{b7} upgrade to 2025.3+",
        Some(Tone::Suggestion),
        Priority::Immediate,
    )
    .timeout(Duration::from_secs(15))
}

pub(super) fn ide_disconnected(ide: &str) -> Notification {
    Notification::text("ide-status-disconnected", format!("{ide} disconnected"), Some(Tone::Error), Priority::Medium)
}

pub(super) fn ide_other_session(ide: &str) -> String {
    format!("{ide} switched to another Claude Code session \u{b7} /ide to switch back")
}

pub(super) fn mcp_approval_skipped(files: &[String]) -> Notification {
    let place = if files.is_empty() { String::new() } else { format!(" in {}", files.join(", ")) };
    mcp_approval(
        "mcp-approval-skipped",
        format!("skipping .mcp.json server approval (settings errors{place}) \u{b7} run `claude doctor` to list them, fix them, then restart"),
    )
}

pub(super) fn mcp_approval_persist_failed() -> Notification {
    mcp_approval(
        "mcp-approval-persist-failed",
        "one or more of your MCP server choices could not be saved (check permissions on .claude/settings.local.json) \u{b7} you will be asked again next startup".to_string(),
    )
}

fn mcp_approval(key: &str, text: String) -> Notification {
    Notification::text(key, text, Some(Tone::Warning), Priority::High)
}

pub(super) fn reserved_skill_names(refused: &[crate::skills::RefusedName], cwd: &Path) -> Option<Notification> {
    let first = refused.first()?;
    let named = first.path.as_deref().map_or_else(|| format!("\"{}\"", first.name), |path| footer_path(path, cwd));
    let what = match first.change {
        "frontmatter-name" => format!("edit the name: line in {named}"),
        "workflow-name" => format!("rename workflow \"{}\"", first.name),
        _ => format!("rename {named}"),
    };
    let mut segments = vec![Segment {
        text: format!("Not loaded: {what}, then restart \u{2014} its name {}", crate::skills::reserved_reason(&first.name)),
        tone: Some(Tone::Warning),
        dim: false,
        bold: false,
    }];
    if refused.len() > 1 {
        segments.push(Segment { text: format!(" \u{b7} {} more", refused.len() - 1), tone: None, dim: true, bold: false });
    }
    Some(Notification::segments("reserved-skill-names", segments, Priority::High).timeout(Duration::from_secs(15)))
}

pub(super) const PERFORCE_MODE_OFF: &str = "perforce-mode-off";

pub(super) fn perforce_mode_off(cwd: &Path, p4port: Option<&str>, mode_on: bool, seen: u64) -> Option<Notification> {
    if seen >= 1 || mode_on {
        return None;
    }
    let workspace = p4port.is_some_and(|port| !port.is_empty()) || cwd.join(".p4config").symlink_metadata().is_ok();
    if !workspace {
        return None;
    }
    let dim = |text: &str| Segment { text: text.to_string(), tone: None, dim: true, bold: false };
    let segments = vec![dim("Perforce workspace?"), dim(" \u{b7} set CLAUDE_CODE_PERFORCE_MODE=1 to protect read-only files")];
    Some(Notification::segments(PERFORCE_MODE_OFF, segments, Priority::High).timeout(Duration::from_secs(15)))
}

pub(super) fn seen_count(id: &str) -> u64 {
    crate::config::read_global_root().get("seenNotifications").and_then(|seen| seen.get(id)).and_then(Value::as_u64).unwrap_or(0)
}

pub(super) fn count_seen(id: &str) {
    let _ = crate::config::transact_global(|root| {
        let Some(object) = root.as_object_mut() else { return Ok(()) };
        let seen = object.entry("seenNotifications").or_insert_with(|| json!({}));
        if let Some(seen) = seen.as_object_mut() {
            let count = seen.get(id).and_then(Value::as_u64).unwrap_or(0);
            seen.insert(id.into(), json!(count + 1));
        }
        Ok(())
    });
}

fn footer_path(path: &Path, cwd: &Path) -> String {
    if let Ok(relative) = path.strip_prefix(cwd) {
        if !relative.as_os_str().is_empty() {
            return relative.display().to_string();
        }
    }
    let shown = path.display().to_string();
    match crate::platform::home_dir().map(|home| home.display().to_string()) {
        Some(home) if shown.starts_with(&format!("{home}/")) => format!("~{}", &shown[home.len()..]),
        _ => shown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(key: &str, priority: Priority) -> Notification {
        Notification::text(key, key, None, priority)
    }

    fn shown(queue: &NotificationQueue) -> Option<&str> {
        queue.current().map(|note| note.key.as_str())
    }

    #[test]
    fn an_immediate_notification_preempts_and_the_displaced_one_returns_for_its_full_time() {
        let start = Instant::now();
        let mut queue = NotificationQueue::default();
        queue.add(note("effort", Priority::High).timeout(Duration::from_secs(10)), start);
        queue.add(note("stop-hook-error", Priority::Immediate), start + Duration::from_secs(3));
        assert_eq!(shown(&queue), Some("stop-hook-error"));
        queue.tick(start + Duration::from_secs(11));
        assert_eq!(shown(&queue), Some("effort"));
        queue.tick(start + Duration::from_secs(18));
        assert_eq!(shown(&queue), Some("effort"));
        queue.tick(start + Duration::from_secs(21));
        assert_eq!(shown(&queue), None);
    }

    #[test]
    fn a_preempted_immediate_notification_is_dropped_unless_it_asks_to_requeue() {
        let start = Instant::now();
        let mut queue = NotificationQueue::default();
        queue.add(note("first", Priority::Immediate), start);
        queue.add(note("second", Priority::Immediate), start);
        queue.tick(start + DEFAULT_TIMEOUT);
        assert_eq!(shown(&queue), None);
        queue.add(note("kept", Priority::Immediate).requeue_on_preempt(), start);
        queue.add(note("third", Priority::Immediate), start);
        queue.tick(start + DEFAULT_TIMEOUT);
        assert_eq!(shown(&queue), Some("kept"));
    }

    #[test]
    fn waiting_notifications_show_by_priority_then_age_and_are_not_queued_twice() {
        let start = Instant::now();
        let mut queue = NotificationQueue::default();
        queue.add(note("shown", Priority::Low), start);
        queue.add(note("low", Priority::Low), start);
        queue.add(note("medium", Priority::Medium), start);
        queue.add(note("high-a", Priority::High), start);
        queue.add(note("high-b", Priority::High), start);
        queue.add(note("high-a", Priority::High), start);
        let mut order = Vec::new();
        let mut at = start;
        while let Some(key) = shown(&queue).map(str::to_string) {
            order.push(key);
            at += DEFAULT_TIMEOUT;
            queue.tick(at);
        }
        assert_eq!(order, ["shown", "high-a", "high-b", "medium", "low"]);
    }

    #[test]
    fn a_folding_notification_replaces_its_key_in_place() {
        let start = Instant::now();
        let mut queue = NotificationQueue::default();
        let folding = |text: &str| Notification { fold: true, ..Notification::text("notice", text, None, Priority::High) };
        queue.add(folding("old"), start);
        queue.add(folding("new"), start + Duration::from_secs(5));
        assert_eq!(queue.current().map(Notification::plain).as_deref(), Some("new"));
        queue.tick(start + Duration::from_secs(12));
        assert_eq!(shown(&queue), Some("notice"));
    }

    #[test]
    fn invalidated_notifications_leave_the_queue() {
        let start = Instant::now();
        let mut queue = NotificationQueue::default();
        queue.add(note("old", Priority::Medium), start);
        let mut next = note("new", Priority::Medium);
        next.invalidates = vec!["old".into()];
        queue.add(next, start);
        assert_eq!(shown(&queue), Some("new"));
    }

    #[test]
    fn removing_the_shown_notification_shows_the_next() {
        let start = Instant::now();
        let mut queue = NotificationQueue::default();
        queue.add(note("a", Priority::Medium), start);
        queue.add(note("b", Priority::Low), start);
        queue.remove("a", start);
        assert_eq!(shown(&queue), Some("b"));
    }

    #[test]
    fn a_toast_that_waits_its_turn_waits_behind_a_warning_then_takes_the_slot() {
        let start = Instant::now();
        let mut queue = NotificationQueue::default();
        queue.add(Notification::text("info", "info", None, Priority::Medium), start);
        queue.add(Notification::text("warn", "careful", Some(Tone::Warning), Priority::Medium), start);
        let toast = Notification { event: true, waits_its_turn: true, waits_for_warnings: true, ..Notification::text("plugin-toast-1:band", "band: hi", None, Priority::Immediate) };
        queue.add(toast, start);
        assert_eq!(shown(&queue), Some("info"));
        queue.tick(start + DEFAULT_TIMEOUT);
        assert_eq!(shown(&queue), Some("warn"));
        queue.tick(start + DEFAULT_TIMEOUT * 2);
        assert_eq!(shown(&queue), Some("plugin-toast-1:band"));
    }

    #[test]
    fn a_bar_line_gives_way_to_what_outranks_it_and_the_leading_lines_go_first() {
        let start = Instant::now();
        let line = |key: &str, leads: bool| Notification { event: true, displaces_nothing: true, leads_lines: leads, ..Notification::text(key, key, None, Priority::Medium) };
        let mut queue = NotificationQueue::default();
        queue.add(line("plugin-line-a:person", false), start);
        assert_eq!(shown(&queue), Some("plugin-line-a:person"));
        assert!(queue.current().is_some_and(|note| note.was_shown));
        queue.add(line("plugin-line-b:org", true), start);
        assert_eq!(shown(&queue), Some("plugin-line-b:org"));
        queue.add(note("effort", Priority::High), start);
        assert_eq!(shown(&queue), Some("effort"));
    }

    #[test]
    fn engine_notifications_are_read_as_the_reference_reads_them() {
        let value = serde_json::json!({"key": "k", "text": "one\n  two\u{1b}[31m", "priority": "immediate", "color": "warning", "timeout_ms": 90000});
        let note = Notification::from_system(&value).expect("notification");
        assert_eq!(note.plain(), "one two");
        assert_eq!(note.segments[0].tone, Some(Tone::Warning));
        assert_eq!(note.timeout, Duration::from_secs(60));
        assert!(Notification::from_system(&serde_json::json!({"key": "k", "text": "t", "priority": "urgent"})).is_none());
    }

    #[test]
    fn the_overflow_row_counts_hidden_notices_and_pluralises() {
        assert_eq!(slot_overflow_row(0), None);
        assert_eq!(slot_overflow_row(1).as_deref(), Some("1 more notice hidden"));
        assert_eq!(slot_overflow_row(2).as_deref(), Some("2 more notices hidden"));
        assert_eq!(notice_word(1), "notice");
        assert_eq!(notice_word(0), "notices");
        assert_eq!(notice_word(3), "notices");
    }

    #[test]
    fn engine_frames_carry_the_notification_then_the_session() {
        let frame = system_frame("k", "text", "immediate", Some("warning"), Some(10_000), "s1");
        let keys: Vec<&str> = frame.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, ["type", "subtype", "key", "text", "priority", "color", "timeout_ms", "session_id", "uuid"]);
        let note = Notification::from_system(&frame).expect("notification");
        assert_eq!((note.priority, note.timeout, note.segments[0].tone), (Priority::Immediate, Duration::from_secs(10), Some(Tone::Warning)));
        let bare = system_frame("k", "text", "medium", None, None, "s1");
        assert!(bare.get("color").is_none() && bare.get("timeout_ms").is_none());
    }

    #[test]
    fn a_settings_file_in_a_downloads_folder_warns_for_fifteen_seconds() {
        assert!(settings_in_downloads(&[]).is_none());
        let refused = crate::config::downloads_refusal(std::path::Path::new("/d/connector-downloads/p/.claude/settings.json"));
        let note = settings_in_downloads(&[refused]).expect("notice");
        assert_eq!((note.key.as_str(), note.priority, note.timeout), ("settings-in-downloads", Priority::Medium, Duration::from_secs(15)));
        assert_eq!(note.segments[0].tone, Some(Tone::Warning));
        assert!(note.plain().ends_with("so its settings files aren't used. Run /status to see which."));
        let unrelated = crate::managed_settings::read_settings_file("/u/settings.json", "[]").errors;
        assert!(settings_in_downloads(&unrelated).is_none());
    }

    #[test]
    fn the_planned_notices_carry_the_reference_text_priority_colour_and_timeout() {
        let shape = |note: &Notification| (note.key.clone(), note.priority, note.timeout, note.segments[0].tone, note.requeue_on_preempt);
        let review = ultrareview_active();
        assert_eq!(shape(&review), ("ultrareview-active".into(), Priority::Immediate, Duration::from_secs(5), None, false));
        assert_eq!(review.plain(), "Run /code-review ultra after Claude finishes to review these changes in the cloud");
        assert!(review.segments[0].dim);
        let deprecated = opus48_fast_mode_deprecation("Opus 4.8 fast mode is deprecated and will be removed on Nov 30".into());
        assert_eq!(shape(&deprecated), ("opus48-fast-mode-deprecation".into(), Priority::Immediate, DEFAULT_TIMEOUT, Some(Tone::Warning), true));
        let sent = direct_message(true, "researcher");
        assert_eq!(shape(&sent), ("direct-message-sent".into(), Priority::Immediate, Duration::from_secs(3), None, false));
        assert_eq!(sent.plain(), "Sent to @researcher");
        let failed = direct_message(false, "researcher");
        assert_eq!(shape(&failed), ("direct-message-failed".into(), Priority::Immediate, Duration::from_secs(5), None, false));
        assert_eq!(failed.plain(), "Couldn't write to @researcher's inbox \u{2014} message not sent. Try again.");
        let jediterm = jediterm_scroll_bug();
        assert_eq!(shape(&jediterm), ("jediterm-scroll-bug".into(), Priority::Immediate, Duration::from_secs(15), Some(Tone::Suggestion), false));
        assert_eq!(jediterm.plain(), "scrolling in JetBrains IDE 2025.2 terminals is experimental \u{b7} upgrade to 2025.3+");
    }

    #[test]
    fn the_advisor_consent_notice_is_high_and_the_pairing_notice_folds() {
        let text = "Fable 5.2 as the advisor bills to usage credits, which need to be set up for your account. Run /model fable to review and enable.";
        let consent = advisor(&crate::advisor::StatusNotice::Consent(text.into()));
        assert_eq!((consent.key.as_str(), consent.priority, consent.fold), ("fable-advisor-consent", Priority::High, false));
        assert_eq!(consent.plain(), text);
        let on = advisor(&crate::advisor::StatusNotice::On);
        assert_eq!((on.key.as_str(), on.priority, on.fold), ("advisor-experimental", Priority::Medium, true));
        let start = Instant::now();
        let mut queue = NotificationQueue::default();
        queue.add(on, start);
        queue.add(advisor(&crate::advisor::StatusNotice::Pairing), start);
        assert!(queue.text_of("advisor-experimental").unwrap().starts_with("Advisor will not activate on the main model"));
    }

    #[test]
    fn reserved_skill_names_names_the_first_change_and_counts_the_rest() {
        use crate::skills::RefusedName;
        let reason = "uses \"anthropic-skills\", a name reserved for the skills synced from your claude.ai account";
        let cwd = Path::new("/work/repo");
        let deploy = RefusedName { name: "anthropic-skills:deploy".into(), path: Some(cwd.join(".claude/skills/deploy/SKILL.md")), change: "frontmatter-name" };
        let named = RefusedName { name: "anthropic-skills".into(), path: None, change: "path" };
        let one = reserved_skill_names(&[deploy, named.clone(), named.clone()], cwd).unwrap();
        assert_eq!((one.key.as_str(), one.priority, one.timeout), ("reserved-skill-names", Priority::High, Duration::from_secs(15)));
        assert_eq!(one.plain(), format!("Not loaded: edit the name: line in .claude/skills/deploy/SKILL.md, then restart \u{2014} its name {reason} \u{b7} 2 more"));
        assert!(one.segments[1].dim && one.segments[0].tone == Some(Tone::Warning));
        let workflow = RefusedName { change: "workflow-name", ..named.clone() };
        assert_eq!(reserved_skill_names(&[workflow], cwd).unwrap().plain(), format!("Not loaded: rename workflow \"anthropic-skills\", then restart \u{2014} its name {reason}"));
        assert_eq!(reserved_skill_names(&[named], cwd).unwrap().plain(), format!("Not loaded: rename \"anthropic-skills\", then restart \u{2014} its name {reason}"));
        assert!(reserved_skill_names(&[], cwd).is_none());
    }

    #[test]
    fn a_perforce_workspace_with_the_mode_off_is_told_the_variable_once() {
        let plain = std::env::temp_dir().join(format!("p4-plain-{}", uuid::Uuid::new_v4()));
        let workspace = std::env::temp_dir().join(format!("p4-workspace-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&plain).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(workspace.join(".p4config"), "P4CLIENT=me\n").unwrap();

        let note = perforce_mode_off(&workspace, None, false, 0).expect("a .p4config is a workspace");
        assert_eq!(note.key, "perforce-mode-off");
        assert_eq!(note.plain(), "Perforce workspace? \u{b7} set CLAUDE_CODE_PERFORCE_MODE=1 to protect read-only files");
        assert!(note.segments.iter().all(|segment| segment.dim && segment.tone.is_none()));
        assert_eq!((note.priority, note.timeout), (Priority::High, Duration::from_secs(15)));
        assert!(perforce_mode_off(&plain, Some("ssl:p4:1666"), false, 0).is_some(), "P4PORT alone is a workspace");
        assert!(perforce_mode_off(&plain, Some(""), false, 0).is_none());
        assert!(perforce_mode_off(&plain, None, false, 0).is_none());
        assert!(perforce_mode_off(&workspace, None, true, 0).is_none(), "the mode on says nothing");
        assert!(perforce_mode_off(&workspace, None, false, 1).is_none(), "shown once");
        std::fs::remove_dir_all(plain).unwrap();
        std::fs::remove_dir_all(workspace).unwrap();
    }
}
