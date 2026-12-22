use super::address;
use std::sync::{LazyLock, Mutex};

pub fn mode_emit() -> bool {
    crate::config::growthbook_gate("tengu_harbor_kite_mode_emit")
}

pub fn always_deliver_applies() -> bool {
    crate::config::growthbook_gate("tengu_crystalline_phoenix")
}

const MODES: [&str; 6] = ["acceptEdits", "auto", "bypassPermissions", "default", "dontAsk", "plan"];

pub type ModeGetter = Box<dyn Fn() -> Result<(String, bool), String> + Send + Sync>;

static MODE_GETTER: Mutex<Option<ModeGetter>> = Mutex::new(None);

pub fn set_mode_getter(getter: ModeGetter) {
    *MODE_GETTER.lock().unwrap_or_else(|error| error.into_inner()) = Some(getter);
    recheck("mode-changed");
}

fn current_mode() -> Option<(String, bool)> {
    let getter = MODE_GETTER.lock().unwrap_or_else(|error| error.into_inner());
    let Some(getter) = getter.as_ref() else {
        crate::skills::debug_log_line("[cross-session-inbound] permission-mode getter not wired (fail-closed \u{2192} hold)");
        return None;
    };
    match getter() {
        Ok(mode) => Some(mode),
        Err(why) => {
            crate::skills::debug_log_line(&format!("[cross-session-inbound] mode getter threw ({why}; fail-closed \u{2192} hold)"));
            None
        }
    }
}

fn mode_class(mode: &str, bypass_available: bool) -> &'static str {
    if mode == "bypassPermissions" || (mode == "plan" && bypass_available) { "bypass" } else { "prompting" }
}

pub fn sender_mode() -> Option<&'static str> {
    if !mode_emit() {
        return None;
    }
    let getter = MODE_GETTER.lock().unwrap_or_else(|error| error.into_inner());
    let (mode, bypass) = getter.as_ref()?().ok()?;
    Some(mode_class(&mode, bypass))
}

pub fn session_class() -> &'static str {
    current_mode().map_or("bypass", |(mode, bypass)| mode_class(&mode, bypass))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Setting {
    Accept,
    Hold,
    Refuse,
}

impl Setting {
    fn parse(value: &serde_json::Value) -> Option<Self> {
        match value.as_str() {
            Some("accept") => Some(Setting::Accept),
            Some("hold") => Some(Setting::Hold),
            Some("refuse") => Some(Setting::Refuse),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DecidedBy {
    Policy,
    Flag,
    User,
    Repo,
    Invalid,
}

pub fn configured_setting() -> Option<Setting> {
    setting().0
}

fn setting() -> (Option<Setting>, Option<DecidedBy>) {
    let sources = crate::config::settings_sources();
    let read = |name: &str| {
        sources.iter().find(|(source, _)| source == name).and_then(|(_, value)| value.get("crossSessionInbound")).map(Setting::parse)
    };
    let mut invalid = false;
    let mut value = None;
    let mut decided = None;
    for (name, by) in [("policySettings", DecidedBy::Policy), ("flagSettings", DecidedBy::Flag), ("userSettings", DecidedBy::User)] {
        match read(name) {
            Some(Some(found)) => {
                value = Some(found);
                decided = Some(by);
                break;
            }
            Some(None) => invalid = true,
            None => {}
        }
    }
    for name in ["localSettings", "projectSettings"] {
        match read(name) {
            Some(Some(found)) => {
                if found > value.unwrap_or(Setting::Accept) {
                    value = Some(found);
                    decided = Some(DecidedBy::Repo);
                } else if found != Setting::Accept && value == Some(found) && decided != Some(DecidedBy::Policy) {
                    decided = Some(DecidedBy::Repo);
                }
            }
            Some(None) => invalid = true,
            None => {}
        }
    }
    if value.unwrap_or(Setting::Accept) < Setting::Hold && invalid {
        return (Some(Setting::Hold), Some(DecidedBy::Invalid));
    }
    (value, decided)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HoldCause {
    ModeMismatch,
    NoModeAsserted,
    ExplicitSetting,
    ManagedSetting,
    RepoSetting,
    InvalidSetting,
    ModeUnknown,
}

impl HoldCause {
    pub fn as_str(self) -> &'static str {
        match self {
            HoldCause::ModeMismatch => "mode-mismatch",
            HoldCause::NoModeAsserted => "no-mode-asserted",
            HoldCause::ExplicitSetting => "explicit-setting",
            HoldCause::ManagedSetting => "managed-setting",
            HoldCause::RepoSetting => "repo-setting",
            HoldCause::InvalidSetting => "invalid-setting",
            HoldCause::ModeUnknown => "mode-unknown",
        }
    }

    pub fn parity(self) -> bool {
        matches!(self, HoldCause::ModeMismatch | HoldCause::NoModeAsserted)
    }

    pub fn dialog_reason(self) -> &'static str {
        match self {
            HoldCause::ModeMismatch => "The sending session's permission mode class doesn't match this session's, so it wasn't delivered automatically.",
            HoldCause::NoModeAsserted => "The sender did not attest its permission mode, and this session bypasses permission prompts.",
            HoldCause::ExplicitSetting => "Your \"crossSessionInbound\" setting is \"hold\".",
            HoldCause::ManagedSetting => "Your organization's managed settings set \"crossSessionInbound\" to \"hold\".",
            HoldCause::RepoSetting => "This repository's settings set \"crossSessionInbound\" to \"hold\" (your own \"accept\" cannot override a repo tightening).",
            HoldCause::InvalidSetting => "A settings file has an unrecognized \"crossSessionInbound\" value (see the settings warning), so messages are held while it is present.",
            HoldCause::ModeUnknown => "This session's permission mode could not be determined.",
        }
    }

    pub fn transcript_note(self) -> &'static str {
        match self {
            HoldCause::ExplicitSetting => "Your \"crossSessionInbound\" setting is \"hold\"; set it to \"accept\" to deliver held messages.",
            HoldCause::ManagedSetting => "Your organization's managed settings set \"crossSessionInbound\" to \"hold\" (your own \"accept\" cannot override managed policy); ask your admin to change it.",
            HoldCause::RepoSetting => "This repository's settings set \"crossSessionInbound\" to \"hold\" (a repo may only tighten, so your own \"accept\" cannot override it); remove the repo setting or exclude it with --setting-sources.",
            HoldCause::InvalidSetting => "A settings file has an unrecognized \"crossSessionInbound\" value (the settings warning names the file); messages are held while it is present \u{2014} set it to \"accept\", \"hold\", or \"refuse\".",
            HoldCause::ModeUnknown => "It will be delivered once the session finishes starting up.",
            HoldCause::ModeMismatch => "The sending session's permission mode class doesn't match this session's. Review it below, or set \"crossSessionInbound\" to \"accept\".",
            HoldCause::NoModeAsserted => "The sender did not attest its permission mode and this session bypasses prompts. Review it below, or set \"crossSessionInbound\" to \"accept\".",
        }
    }
}

fn setting_cause(decided: Option<DecidedBy>) -> HoldCause {
    match decided {
        Some(DecidedBy::Policy) => HoldCause::ManagedSetting,
        Some(DecidedBy::Repo) => HoldCause::RepoSetting,
        Some(DecidedBy::Invalid) => HoldCause::InvalidSetting,
        Some(DecidedBy::Flag | DecidedBy::User) | None => HoldCause::ExplicitSetting,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefuseCause {
    KillSwitch,
    OptOut,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Policy {
    Accept,
    Hold(HoldCause),
    Refuse(RefuseCause),
}

fn from_setting(setting: Setting, decided: Option<DecidedBy>) -> Policy {
    match setting {
        Setting::Accept => Policy::Accept,
        Setting::Hold => Policy::Hold(setting_cause(decided)),
        Setting::Refuse => Policy::Refuse(RefuseCause::OptOut),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sender {
    Mine,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    Mine,
    Anyone,
}

impl Scope {
    pub fn of(sender: Option<Sender>) -> Option<Scope> {
        if !always_deliver_applies() {
            return None;
        }
        sender.map(|sender| if sender == Sender::Mine { Scope::Mine } else { Scope::Anyone })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AlwaysDeliver {
    pub scope: Scope,
    pub made_in: &'static str,
}

static ALWAYS_DELIVER: Mutex<Option<AlwaysDeliver>> = Mutex::new(None);

pub fn set_always_deliver(choice: AlwaysDeliver) -> usize {
    *ALWAYS_DELIVER.lock().unwrap_or_else(|error| error.into_inner()) = Some(choice);
    recheck("always-deliver")
}

pub fn end_always_deliver() {
    *ALWAYS_DELIVER.lock().unwrap_or_else(|error| error.into_inner()) = None;
    recheck("always-deliver");
}

pub fn always_deliver() -> Option<AlwaysDeliver> {
    *ALWAYS_DELIVER.lock().unwrap_or_else(|error| error.into_inner())
}

fn always_scope() -> Option<Scope> {
    let choice = (*ALWAYS_DELIVER.lock().unwrap_or_else(|error| error.into_inner()))?;
    if choice.made_in == "prompting" && session_class() == "bypass" {
        return None;
    }
    Some(choice.scope)
}

pub fn always_paused() -> bool {
    ALWAYS_DELIVER.lock().unwrap_or_else(|error| error.into_inner()).is_some_and(|choice| choice.made_in == "prompting")
        && session_class() == "bypass"
}

static ACCOUNT_ALWAYS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_account_always_deliver(on: bool) {
    ACCOUNT_ALWAYS.store(on, std::sync::atomic::Ordering::Relaxed);
    recheck("always-deliver");
}

pub fn account_always_delivers() -> bool {
    ACCOUNT_ALWAYS.load(std::sync::atomic::Ordering::Relaxed)
}

fn parity_hold(cause: HoldCause, sender: Option<Sender>) -> Policy {
    if !always_deliver_applies() {
        return Policy::Hold(cause);
    }
    match (always_scope(), sender) {
        (Some(Scope::Anyone), Some(_)) | (Some(Scope::Mine), Some(Sender::Mine)) => Policy::Accept,
        (_, Some(Sender::Mine)) if account_always_delivers() => Policy::Accept,
        _ => Policy::Hold(cause),
    }
}

fn receiving_on() -> bool {
    crate::tools::session::cross_session_messaging()
}

pub fn decide(from_mode: Option<&str>, self_sent: bool, sender: Option<Sender>) -> Policy {
    if !receiving_on() {
        return Policy::Refuse(RefuseCause::KillSwitch);
    }
    if let (Some(setting), decided) = setting() {
        return from_setting(setting, decided);
    }
    if self_sent {
        return Policy::Accept;
    }
    let Some((mode, bypass)) = current_mode() else {
        return Policy::Hold(HoldCause::ModeUnknown);
    };
    if !MODES.contains(&mode.as_str()) {
        crate::skills::debug_log_line(&format!("[cross-session-inbound] unrecognized permission mode '{mode}' (fail-closed \u{2192} hold)"));
        return Policy::Hold(HoldCause::ModeUnknown);
    }
    let own = mode_class(&mode, bypass);
    let stated = if mode_emit() { from_mode } else { None };
    match stated {
        Some(stated) if stated == own => Policy::Accept,
        Some(_) => parity_hold(HoldCause::ModeMismatch, sender),
        None if own == "bypass" => parity_hold(HoldCause::NoModeAsserted, sender),
        None => Policy::Accept,
    }
}

pub fn receipt_reason(status: &str) -> &'static str {
    match status {
        "held" => "Your message is held for the recipient user's approval before it reaches their Claude session (permission-mode parity).",
        "denied" => "The recipient user declined your message; it was not delivered to their Claude session.",
        "expired" => "Your held message expired without approval and was not delivered to the recipient's Claude session.",
        "delivered" => "Your previously-held message was approved and released to the recipient's Claude session.",
        "refused" => "The recipient session is not accepting cross-session messages (the feature is off there, or a setting or policy there refuses them); your message was not delivered to its Claude.",
        _ => "The recipient's session dropped your message at its inbox (rate limit, duplicate, relay loop, or full queue) or ended before its Claude read it; it was not delivered and will not be.",
    }
}

pub fn log_refusal(detail: &str, cause: RefuseCause) {
    match cause {
        RefuseCause::KillSwitch => crate::skills::debug_log_line(&format!(
            "[cross-session-inbound] refused inbound peer message \u{2014} cross-session messaging disabled (kill switch) ({detail})"
        )),
        RefuseCause::OptOut => crate::skills::debug_log_line(&format!("[cross-session-inbound] refused inbound peer message ({detail})")),
    }
}

pub fn describe(from: Option<&str>, text: &str) -> String {
    format!("from={} \"{}\"", address::loggable_short(from.unwrap_or("unknown")), address::loggable(text, 60))
}

pub struct Held {
    pub message: super::PeerMessage,
    pub cause: HoldCause,
    pub from_mode: Option<String>,
    pub sender: Option<Sender>,
}

const MAX_HELD: usize = 100;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    Held(Announcement),
    Released { ids: Vec<String>, reason: &'static str },
    Dropped { id: String, outcome: &'static str },
}

#[derive(Default)]
struct Buffer {
    held: Vec<Held>,
    shutting_down: bool,
    events: Vec<Event>,
    released: Vec<super::PeerMessage>,
}

const MAX_EVENTS: usize = 2 * MAX_HELD;

impl Buffer {
    fn push(&mut self, event: Event) {
        if self.events.len() >= MAX_EVENTS {
            self.events.remove(0);
        }
        self.events.push(event);
        super::headless::wake();
    }
}

static BUFFER: LazyLock<Mutex<Buffer>> = LazyLock::new(Default::default);

fn buffer() -> std::sync::MutexGuard<'static, Buffer> {
    BUFFER.lock().unwrap_or_else(|error| error.into_inner())
}

pub fn hold(held: Held) {
    let detail = describe(held.message.from.as_deref(), &held.message.text);
    let mut buffer = buffer();
    if buffer.shutting_down {
        crate::skills::debug_log_line(&format!("[cross-session-inbound] shutdown: not parking a late peer message \u{2014} settled as expired: {detail}"));
        super::receipt::status(&held.message, "expired");
        return;
    }
    if buffer.held.len() >= MAX_HELD {
        let oldest = buffer.held.remove(0);
        crate::skills::debug_log_line(&format!(
            "[cross-session-inbound] hold buffer full \u{2014} evicted oldest as expired: {}",
            describe(oldest.message.from.as_deref(), &oldest.message.text)
        ));
        super::receipt::status(&oldest.message, "expired");
        buffer.push(Event::Dropped { id: oldest.message.id.clone(), outcome: "expired" });
    }
    let cause = held.cause;
    buffer.held.push(held);
    let count = buffer.held.len();
    crate::skills::debug_log_line(&format!(
        "[cross-session-inbound] held inbound peer message ({count} held, cause={}): {detail}",
        cause.as_str()
    ));
    let last = buffer.held.last().expect("just held");
    super::receipt::status(&last.message, "held");
    let announcement = Announcement::of(last, count);
    buffer.push(Event::Held(announcement));
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Announcement {
    pub id: String,
    pub address: String,
    pub verified_pid: Option<u32>,
    pub claimed_name: String,
    pub from: String,
    pub name: String,
    pub text: String,
    pub preview: String,
    pub preview_summary: String,
    pub dialog_body: String,
    pub cause: HoldCause,
    pub held: usize,
    pub always: Option<Scope>,
}

pub const UNIDENTIFIED: &str = "an unidentified session";

static UNSHOWN: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new("[\\p{Ps}\\p{Pe}\\p{Pi}\\p{Pf}\"'\u{2212}\u{02F9}-\u{02FC}\u{230C}-\u{230F}\u{231C}-\u{231F}\u{239B}-\u{23CC}\u{23DC}-\u{23E1}\u{2E00}-\u{2E0D}\u{2E1C}\u{2E1D}\u{2500}-\u{257F}]")
        .expect("unshown pattern")
});
static DASH: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"\p{Pd}").expect("dash pattern"));

fn shown(text: &str) -> String {
    let visible = address::strip_invisible(text);
    let plain = UNSHOWN.replace_all(&visible, "");
    DASH.replace_all(&plain, |found: &regex::Captures<'_>| if &found[0] == "-" { "-" } else { "" }).into_owned()
}

fn cut(text: &str, units: usize, columns: usize) -> String {
    use unicode_width::UnicodeWidthChar;
    let mut out = String::new();
    let (mut used, mut width) = (0usize, 0usize);
    for c in text.chars() {
        used += c.len_utf16();
        width += c.width().unwrap_or(0);
        if used > units || width > columns {
            break;
        }
        out.push(c);
    }
    out
}

use crate::util::counted_s as plural;

impl Announcement {
    fn of(held: &Held, count: usize) -> Announcement {
        let message = &held.message;
        let address = message.from.as_deref().filter(|from| address::qualified(from)).map(shown).unwrap_or_else(|| UNIDENTIFIED.to_string());
        let envelope = address::unwrap(&message.text);
        let claimed_name = envelope.as_ref().and_then(|envelope| envelope.from_name.as_deref()).map(|name| shown(&address::display_name(name))).unwrap_or_default();
        let name = envelope.as_ref().and_then(|envelope| envelope.from_name.as_deref()).map(address::display_name).unwrap_or_default();
        let from = message.from.as_deref().filter(|from| address::qualified(from)).map(address::strip_invisible).unwrap_or_default();
        let text = envelope.as_ref().map_or_else(|| message.text.clone(), |envelope| envelope.body.clone());
        let body = match &envelope {
            Some(envelope) => match envelope.from_session.as_deref() {
                Some(session) => format!("{}\nFrom session: {session}", envelope.body),
                None => envelope.body.clone(),
            },
            None => message.text.clone(),
        };
        let lines: Vec<&str> = if body.is_empty() { Vec::new() } else { body.split('\n').collect() };
        let cleaned: Vec<String> = lines.iter().map(|line| shown(line)).collect();
        let count_lines = cleaned.len();
        let total = body.encode_utf16().count();
        let changed = lines.iter().zip(&cleaned).any(|(line, clean)| line != clean);
        let first = cleaned
            .iter()
            .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
            .find(|line| !line.is_empty())
            .unwrap_or_default();
        let preview = cut(&first, 512, 120);
        let summary = if count_lines > 1 || changed || preview != first {
            format!(" \u{2026}[{}, {total} chars total \u{2014} expand to review before approving]", plural(count_lines, "line"))
        } else {
            String::new()
        };
        let shown_lines: Vec<String> = cleaned.iter().take(8).map(|line| cut(line, 240, 72)).collect();
        let truncated = count_lines > 8 || changed || shown_lines.iter().zip(&cleaned).any(|(cut, line)| cut != line);
        let totals = format!("\u{2026}[{}, {total} chars total \u{2014} full body will be delivered on approve]", plural(count_lines, "line"));
        let mut dialog_body = shown_lines.join("\n");
        if truncated {
            dialog_body.push('\n');
            dialog_body.push_str(&totals);
        }
        Announcement {
            id: message.id.clone(),
            address,
            verified_pid: message.verified_pid,
            claimed_name,
            from,
            name,
            text,
            preview,
            preview_summary: summary,
            dialog_body,
            cause: held.cause,
            held: count,
            always: Scope::of(held.sender),
        }
    }

    pub fn transcript(&self) -> String {
        let pid = self.verified_pid.map(|pid| format!(" [verified pid {pid}]")).unwrap_or_default();
        let name = if self.claimed_name.is_empty() { String::new() } else { format!(" (peer claims name: {})", self.claimed_name) };
        let preview = if self.preview.is_empty() && self.preview_summary.is_empty() {
            String::new()
        } else {
            format!("; preview: \u{ab}{}\u{bb}{}", self.preview, self.preview_summary)
        };
        format!(
            "Held peer message \u{2014} from {}{pid}{name}{preview} \u{2014} not delivered to MikMik ({} held). {}",
            self.address,
            self.held,
            self.cause.transcript_note()
        )
    }

    #[cfg(test)]
    pub(crate) fn of_for_test(message: super::PeerMessage, cause: HoldCause, sender: Option<Sender>) -> Announcement {
        Announcement::of(&Held { message, cause, from_mode: None, sender }, 1)
    }
}

pub fn take_events() -> Vec<Event> {
    std::mem::take(&mut buffer().events)
}

pub fn any_held() -> bool {
    !buffer().held.is_empty()
}

pub fn held_cause(id: &str) -> Option<HoldCause> {
    buffer().held.iter().find(|held| held.message.id == id).map(|held| held.cause)
}

pub fn decided_by_flag() -> bool {
    setting().1 == Some(DecidedBy::Flag)
}

pub fn setting_value() -> Option<Setting> {
    setting().0
}

pub fn deliverable_senders(scope: Option<Scope>) -> Vec<String> {
    buffer()
        .held
        .iter()
        .filter(|held| {
            !matches!(held.cause, HoldCause::RepoSetting | HoldCause::ManagedSetting)
                && match scope {
                    None => true,
                    Some(scope) => {
                        !matches!(held.cause, HoldCause::ExplicitSetting | HoldCause::InvalidSetting)
                            && match (scope, held.sender) {
                                (Scope::Mine, Some(Sender::Mine)) => true,
                                (Scope::Mine, _) => false,
                                (Scope::Anyone, sender) => sender.is_some(),
                            }
                    }
                }
        })
        .map(|held| match held.message.from.as_deref().filter(|from| address::qualified(from)) {
            Some(from) => address::strip_invisible(from),
            None => UNIDENTIFIED.to_string(),
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Settled {
    Delivered,
    Dropped,
    NotDecidable,
    Gone,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    Approve,
    Deny,
    Expired,
}

pub fn settle(id: &str, answer: Answer) -> Settled {
    let mut buffer = buffer();
    let Some(index) = buffer.held.iter().position(|held| held.message.id == id) else { return Settled::Gone };
    let policy = (answer == Answer::Approve).then(|| {
        let held = &buffer.held[index];
        decide(held.from_mode.as_deref(), false, held.sender)
    });
    if let Some(Policy::Hold(cause)) = policy {
        if !cause.parity() {
            return Settled::NotDecidable;
        }
    }
    let held = buffer.held.remove(index);
    match policy {
        Some(Policy::Refuse(cause)) => {
            let reason = if cause == RefuseCause::KillSwitch { "kill switch" } else { "opt-out" };
            crate::skills::debug_log_line(&format!("[cross-session-inbound] held peer message approved but policy is now refuse ({reason}) \u{2014} dropped"));
            super::receipt::status(&held.message, "refused");
            buffer.push(Event::Dropped { id: held.message.id.clone(), outcome: "refused" });
            Settled::Dropped
        }
        Some(_) => {
            crate::skills::debug_log_line("[cross-session-inbound] held peer message APPROVED \u{2014} released to queue");
            super::receipt::status(&held.message, "delivered");
            buffer.push(Event::Released { ids: vec![held.message.id.clone()], reason: "approved" });
            buffer.released.push(held.message);
            Settled::Delivered
        }
        None => {
            let denied = answer == Answer::Deny;
            crate::skills::debug_log_line(&format!(
                "[cross-session-inbound] held peer message {} \u{2014} dropped with denial receipt",
                if denied { "DENIED" } else { "EXPIRED/CANCELLED" }
            ));
            super::receipt::status(&held.message, if denied { "denied" } else { "expired" });
            Settled::Dropped
        }
    }
}

pub fn recheck(reason: &'static str) -> usize {
    if setting().0.unwrap_or(Setting::Accept) != Setting::Accept {
        *ALWAYS_DELIVER.lock().unwrap_or_else(|error| error.into_inner()) = None;
    }
    let mut buffer = buffer();
    if buffer.held.is_empty() {
        return 0;
    }
    let mut kept = Vec::new();
    let mut released = Vec::new();
    let mut refused = 0usize;
    let mut kill_switch = 0usize;
    for mut held in std::mem::take(&mut buffer.held) {
        match decide(held.from_mode.as_deref(), false, held.sender) {
            Policy::Accept => released.push(held.message),
            Policy::Refuse(cause) => {
                refused += 1;
                if cause == RefuseCause::KillSwitch {
                    kill_switch += 1;
                }
                super::receipt::status(&held.message, "refused");
                buffer.push(Event::Dropped { id: held.message.id.clone(), outcome: "refused" });
            }
            Policy::Hold(cause) => {
                let changed = held.cause != cause;
                held.cause = cause;
                kept.push(held);
                if changed {
                    let announcement = Announcement::of(kept.last().expect("just kept"), 0);
                    buffer.push(Event::Held(announcement));
                }
            }
        }
    }
    let still = kept.len();
    for event in buffer.events.iter_mut() {
        if let Event::Held(announcement) = event {
            if announcement.held == 0 {
                announcement.held = still;
            }
        }
    }
    buffer.held = kept;
    if refused > 0 {
        crate::skills::debug_log_line(&if kill_switch == refused {
            format!("[cross-session-inbound] gate off \u{2014} dropped {refused} parked peer message(s) (cross-session messaging disabled)")
        } else {
            format!("[cross-session-inbound] dropped {refused} held peer message(s) \u{2014} policy is now refuse")
        });
    }
    if released.is_empty() {
        return 0;
    }
    crate::skills::debug_log_line(&format!(
        "[cross-session-inbound] released {} held peer message(s) ({reason}) \u{2014} {} admitted by the ingress guard; {still} still held",
        released.len(),
        released.len()
    ));
    let count = released.len();
    buffer.push(Event::Released { ids: released.iter().map(|message| message.id.clone()).collect(), reason });
    for message in &released {
        super::receipt::status(message, "delivered");
    }
    buffer.released.extend(released);
    count
}

pub fn take_released() -> Vec<super::PeerMessage> {
    std::mem::take(&mut buffer().released)
}

pub fn release_reason(reason: &str) -> &'static str {
    match reason {
        "mode-changed" => "permissions are prompting again",
        "policy-accepts" => "crossSessionInbound now accepts",
        "approved" => "you approved it",
        "always-deliver" => "always deliver is on for this session",
        _ => "it has room now",
    }
}

pub fn settle_at_shutdown() -> Vec<std::thread::JoinHandle<()>> {
    let (held, unread) = {
        let mut buffer = buffer();
        buffer.shutting_down = true;
        (std::mem::take(&mut buffer.held), std::mem::take(&mut buffer.released))
    };
    if held.is_empty() && unread.is_empty() {
        return Vec::new();
    }
    crate::skills::debug_log_line(&format!(
        "[cross-session-inbound] shutdown: settling {} still-held peer message(s) as expired",
        held.len()
    ));
    let own = super::socket_path();
    held.iter().map(|held| (&held.message, "expired")).chain(unread.iter().map(|message| (message, "dropped")))
        .filter_map(|(message, status)| super::receipt::send_status(&super::receipt::Route::of(message)?, status, &own)).collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropReason {
    RateLimited,
    Duplicate,
    HopLoop,
    HopRunaway,
    QueueFull,
}

impl DropReason {
    pub fn key(self) -> &'static str {
        match self {
            Self::RateLimited => "rate-limited",
            Self::Duplicate => "duplicate",
            Self::HopLoop => "hop-loop",
            Self::HopRunaway => "hop-runaway",
            Self::QueueFull => "queue-full",
        }
    }

    fn words(self) -> &'static str {
        match self {
            Self::RateLimited => "sender exceeded the peer message rate limit",
            Self::Duplicate => "identical to the previous message from this sender",
            Self::HopLoop => "message has already passed through this session (a peer messaging loop)",
            Self::HopRunaway => "peer relay chain is too long (runaway forwarding)",
            Self::QueueFull => "this session has too many undelivered peer messages queued",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct GuardLimits {
    bucket_capacity: f64,
    refill_per_second: f64,
    dedup_window_ms: u64,
    max_self_hops: usize,
    max_chain_length: usize,
    max_tracked_senders: usize,
    max_queued_peer_messages: usize,
    count_local_hops: bool,
}

const GUARD_DEFAULTS: GuardLimits = GuardLimits {
    bucket_capacity: 30.0,
    refill_per_second: 0.5,
    dedup_window_ms: 30_000,
    max_self_hops: 10,
    max_chain_length: 28,
    max_tracked_senders: 256,
    max_queued_peer_messages: 50,
    count_local_hops: false,
};

const GUARD_FALLBACK: GuardLimits = GuardLimits { count_local_hops: true, ..GUARD_DEFAULTS };

const MAX_HOP_CHAIN: f64 = 32.0;

fn guard_limits_from(value: Option<&serde_json::Value>) -> GuardLimits {
    let Some(value) = value else { return GUARD_DEFAULTS };
    let Some(object) = value.as_object() else {
        crate::skills::debug_log_line("[peer-guard] tengu_harbor_kite_limits is not an object; using fallbacks");
        return GUARD_FALLBACK;
    };
    let number = |key: &str, min: f64, max: f64, integer: bool| {
        object
            .get(key)
            .and_then(serde_json::Value::as_f64)
            .filter(|value| *value >= min && *value <= max && (!integer || value.fract() == 0.0))
    };
    GuardLimits {
        bucket_capacity: number("bucketCapacity", 5.0, 500.0, false).unwrap_or(GUARD_DEFAULTS.bucket_capacity),
        refill_per_second: number("refillPerSecond", 0.05, 50.0, false).unwrap_or(GUARD_DEFAULTS.refill_per_second),
        dedup_window_ms: number("dedupWindowMs", 0.0, 600_000.0, true).map_or(GUARD_DEFAULTS.dedup_window_ms, |value| value as u64),
        max_self_hops: number("maxSelfHops", 3.0, MAX_HOP_CHAIN, true).map_or(GUARD_DEFAULTS.max_self_hops, |value| value as usize),
        max_chain_length: number("maxChainLength", 8.0, MAX_HOP_CHAIN - 1.0, true).map_or(GUARD_DEFAULTS.max_chain_length, |value| value as usize),
        max_tracked_senders: number("maxTrackedSenders", 16.0, 100_000.0, true).map_or(GUARD_DEFAULTS.max_tracked_senders, |value| value as usize),
        max_queued_peer_messages: number("maxQueuedPeerMessages", 10.0, 5000.0, true)
            .map_or(GUARD_DEFAULTS.max_queued_peer_messages, |value| value as usize),
        count_local_hops: match object.get("countLocalHops") {
            None => GUARD_DEFAULTS.count_local_hops,
            Some(value) => value.as_bool().unwrap_or(GUARD_FALLBACK.count_local_hops),
        },
    }
}

fn guard_limits() -> GuardLimits {
    guard_limits_from(crate::config::growthbook_feature("tengu_harbor_kite_limits").as_ref())
}

pub fn count_local_hops() -> bool {
    guard_limits().count_local_hops
}

pub(super) fn chain_runs_away(chain: &[String]) -> bool {
    Guard::check_hop_chain(&guard_limits(), Some(chain), &own_hop_tokens()).is_some()
}

static HOP_KEY: LazyLock<ring::hmac::Key> = LazyLock::new(|| {
    let mut bytes = [0u8; 32];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes).expect("system randomness");
    ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &bytes)
});

pub fn hop_token(text: &str) -> String {
    let mut out = address::hex(ring::hmac::sign(&HOP_KEY, text.as_bytes()).as_ref());
    out.truncate(24);
    out
}

pub fn own_hop_tokens() -> Vec<String> {
    super::active_socket_path().map(|path| hop_token(&address::uds(&path))).into_iter().collect()
}

struct SenderState {
    tokens: f64,
    last_refill: std::time::Instant,
    last_body: Option<String>,
    last_body_at: Option<std::time::Instant>,
}

#[derive(Default)]
struct Guard {
    senders: Vec<(String, SenderState)>,
}

impl Guard {
    fn check_hop_chain(limits: &GuardLimits, chain: Option<&[String]>, own: &[String]) -> Option<DropReason> {
        let chain = chain?;
        if chain.len() > limits.max_chain_length {
            return Some(DropReason::HopRunaway);
        }
        let own_hops = if own.is_empty() { 0 } else { chain.iter().filter(|token| own.contains(token)).count() };
        (own_hops >= limits.max_self_hops).then_some(DropReason::HopLoop)
    }

    fn admit(&mut self, limits: &GuardLimits, sender_key: &str, body: &str, chain: Option<&[String]>, own: &[String], now: std::time::Instant) -> Result<(), DropReason> {
        if let Some(reason) = Self::check_hop_chain(limits, chain, own) {
            return Err(reason);
        }
        let state = match self.senders.iter().position(|(key, _)| key == sender_key) {
            Some(at) => {
                let entry = self.senders.remove(at);
                self.senders.push(entry);
                &mut self.senders.last_mut().expect("just pushed").1
            }
            None => {
                while self.senders.len() >= limits.max_tracked_senders.max(1) {
                    self.senders.remove(0);
                }
                self.senders.push((
                    sender_key.to_string(),
                    SenderState { tokens: limits.bucket_capacity, last_refill: now, last_body: None, last_body_at: None },
                ));
                &mut self.senders.last_mut().expect("just pushed").1
            }
        };
        let within_window = state
            .last_body_at
            .is_some_and(|at| now.saturating_duration_since(at).as_millis() < u128::from(limits.dedup_window_ms));
        if state.last_body.as_deref() == Some(body) && within_window {
            return Err(DropReason::Duplicate);
        }
        let elapsed = now.saturating_duration_since(state.last_refill).as_secs_f64();
        state.tokens = (state.tokens + elapsed * limits.refill_per_second).min(limits.bucket_capacity);
        state.last_refill = now;
        if state.tokens < 1.0 {
            return Err(DropReason::RateLimited);
        }
        state.tokens -= 1.0;
        state.last_body = Some(body.to_string());
        state.last_body_at = Some(now);
        Ok(())
    }
}

static GUARD: LazyLock<Mutex<Guard>> = LazyLock::new(|| Mutex::new(Guard::default()));

pub fn guard_admit(from: Option<&str>, verified_pid: Option<u32>, body: &str, chain: Option<&[String]>, queued: usize) -> Result<(), DropReason> {
    let limits = guard_limits();
    let own = own_hop_tokens();
    let full = queued >= limits.max_queued_peer_messages;
    let known = from.is_some_and(|from| from != "unknown");
    if !known && verified_pid.is_none() {
        if let Some(reason) = Guard::check_hop_chain(&limits, chain, &own) {
            return Err(reason);
        }
    } else {
        let key = match from.filter(|from| *from != "unknown") {
            Some(from) => format!("from:{from}"),
            None => format!("pid:{}", verified_pid.unwrap_or_default()),
        };
        GUARD.lock().unwrap_or_else(|error| error.into_inner()).admit(&limits, &key, body, chain, &own, std::time::Instant::now())?;
    }
    if full {
        return Err(DropReason::QueueFull);
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dropped {
    pub reason: DropReason,
    pub from: String,
    pub name: Option<String>,
    pub suppressed: u32,
}

impl Dropped {
    pub fn text(&self) -> String {
        let from = if address::renderable(&self.from) { self.from.clone() } else { "(unrenderable sender address)".to_string() };
        let who = match self.name.as_deref().filter(|name| !name.is_empty()) {
            Some(name) => format!("@{name} ({from})"),
            None => from,
        };
        let suppressed = match self.suppressed {
            0 => String::new(),
            1 => " (+1 similar drop suppressed)".to_string(),
            n => format!(" (+{n} similar drops suppressed)"),
        };
        format!("Dropped a peer message from {who}: {}.{suppressed}", self.reason.words())
    }
}

const REPORT_WINDOW: std::time::Duration = std::time::Duration::from_secs(60);
const REPORTS_PER_WINDOW: u32 = 20;
const REPORT_KEYS: usize = 256;

#[derive(Default)]
struct Reports {
    recent: Vec<(String, std::time::Instant, u32)>,
    window_start: Option<std::time::Instant>,
    in_window: u32,
    capped: u32,
    shown: Vec<Dropped>,
}

static REPORTS: LazyLock<Mutex<Reports>> = LazyLock::new(|| Mutex::new(Reports::default()));

pub fn report_drop(reason: DropReason, from: &str, name: Option<&str>) {
    report_drop_at(&mut REPORTS.lock().unwrap_or_else(|error| error.into_inner()), reason, from, name, std::time::Instant::now());
}

fn report_drop_at(reports: &mut Reports, reason: DropReason, from: &str, name: Option<&str>, now: std::time::Instant) {
    let shown_from = if address::renderable(from) { from } else { "(unrenderable sender address)" };
    let named = name.filter(|name| !name.is_empty()).map(|name| format!(" (@{name})")).unwrap_or_default();
    crate::skills::debug_log_line(&format!("[peer-guard] drop {} from {shown_from}{named}", reason.key()));
    let key = format!("{from}\u{0}{}", reason.key());
    if let Some(entry) = reports.recent.iter_mut().find(|(known, _, _)| *known == key) {
        if now.saturating_duration_since(entry.1) < REPORT_WINDOW {
            entry.2 += 1;
            return;
        }
    }
    if reports.window_start.is_none_or(|start| now.saturating_duration_since(start) >= REPORT_WINDOW) {
        reports.window_start = Some(now);
        reports.in_window = 0;
    }
    if reports.in_window >= REPORTS_PER_WINDOW {
        reports.capped += 1;
        return;
    }
    reports.in_window += 1;
    let earlier = reports.recent.iter().position(|(known, _, _)| *known == key).map(|at| reports.recent.remove(at).2).unwrap_or(0);
    let suppressed = earlier + std::mem::take(&mut reports.capped);
    reports.recent.push((key, now, 0));
    if reports.recent.len() > REPORT_KEYS {
        reports.recent.remove(0);
    }
    crate::skills::debug_log_line(&format!(
        "[peer-guard] Dropped peer message from {shown_from}{named}: {}{}",
        reason.key(),
        if suppressed > 0 { format!(" (+{suppressed} suppressed)") } else { String::new() }
    ));
    reports.shown.push(Dropped { reason, from: from.to_string(), name: name.map(str::to_string), suppressed });
}

pub fn take_drop_warnings() -> Vec<Dropped> {
    std::mem::take(&mut REPORTS.lock().unwrap_or_else(|error| error.into_inner()).shown)
}

#[cfg(test)]
pub(crate) fn reset_for_test() {
    *buffer() = Buffer::default();
    *ALWAYS_DELIVER.lock().unwrap_or_else(|error| error.into_inner()) = None;
}

#[cfg(test)]
mod guard_tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn a_repeat_inside_the_window_is_dropped_and_a_flood_runs_out_of_tokens() {
        let limits = GUARD_DEFAULTS;
        let mut guard = Guard::default();
        let now = Instant::now();
        assert_eq!(guard.admit(&limits, "from:uds:/tmp/a.sock", "hello", None, &[], now), Ok(()));
        assert_eq!(guard.admit(&limits, "from:uds:/tmp/a.sock", "hello", None, &[], now), Err(DropReason::Duplicate));
        let later = now + Duration::from_millis(30_001);
        assert_eq!(guard.admit(&limits, "from:uds:/tmp/a.sock", "hello", None, &[], later), Ok(()));
        for n in 0..30 {
            assert_eq!(guard.admit(&limits, "pid:7", &format!("m{n}"), None, &[], now), Ok(()));
        }
        assert_eq!(guard.admit(&limits, "pid:7", "m30", None, &[], now), Err(DropReason::RateLimited));
        assert_eq!(guard.admit(&limits, "pid:7", "m31", None, &[], now + Duration::from_secs(2)), Ok(()));
    }

    #[test]
    fn long_or_looping_relay_chains_are_dropped() {
        let limits = GUARD_DEFAULTS;
        let chain: Vec<String> = (0..29).map(|n| format!("{n:024x}")).collect();
        assert_eq!(Guard::check_hop_chain(&limits, Some(&chain), &[]), Some(DropReason::HopRunaway));
        assert_eq!(Guard::check_hop_chain(&limits, Some(&chain[..28]), &[]), None);
        let own = vec![format!("{:024x}", 1)];
        let looping: Vec<String> = std::iter::repeat_n(own[0].clone(), 10).collect();
        assert_eq!(Guard::check_hop_chain(&limits, Some(&looping), &own), Some(DropReason::HopLoop));
    }

    #[test]
    fn limits_out_of_range_fall_back_to_the_defaults() {
        let limits = guard_limits_from(Some(&serde_json::json!({"bucketCapacity": 1000, "dedupWindowMs": 5000, "maxSelfHops": 2.5})));
        assert_eq!(limits.bucket_capacity, 30.0);
        assert_eq!(limits.dedup_window_ms, 5000);
        assert_eq!(limits.max_self_hops, 10);
        assert_eq!(guard_limits_from(Some(&serde_json::json!("off"))), GUARD_FALLBACK);
        assert!(guard_limits_from(Some(&serde_json::json!("off"))).count_local_hops);
        assert!(!guard_limits_from(Some(&serde_json::json!({}))).count_local_hops);
        assert!(guard_limits_from(Some(&serde_json::json!({"countLocalHops": "yes"}))).count_local_hops);
        assert_eq!(guard_limits_from(Some(&serde_json::json!({"maxQueuedPeerMessages": 9}))).max_queued_peer_messages, 50);
        assert_eq!(guard_limits_from(Some(&serde_json::json!({"maxQueuedPeerMessages": 10}))).max_queued_peer_messages, 10);
    }

    #[test]
    fn hop_tokens_are_24_hex_digits_keyed_per_process() {
        let token = hop_token("uds:/tmp/a.sock");
        assert_eq!(token.len(), 24);
        assert!(address::hop_chain_shaped(&token));
        assert_eq!(token, hop_token("uds:/tmp/a.sock"));
        assert_ne!(token, hop_token("uds:/tmp/b.sock"));
    }

    #[test]
    fn a_full_queue_drops_what_the_guard_let_through() {
        assert_eq!(guard_admit(None, None, "queued body", None, 50), Err(DropReason::QueueFull));
        assert_eq!(guard_admit(None, None, "queued body", None, 49), Ok(()));
        let chain: Vec<String> = (0..29).map(|n| format!("{n:024x}")).collect();
        assert_eq!(guard_admit(None, None, "queued body", Some(&chain), 50), Err(DropReason::HopRunaway));
    }

    #[test]
    fn repeat_drops_fold_into_the_next_warning() {
        let mut reports = Reports::default();
        let now = Instant::now();
        report_drop_at(&mut reports, DropReason::Duplicate, "uds:/tmp/a.sock", Some("worker"), now);
        report_drop_at(&mut reports, DropReason::Duplicate, "uds:/tmp/a.sock", Some("worker"), now + Duration::from_secs(1));
        report_drop_at(&mut reports, DropReason::Duplicate, "uds:/tmp/a.sock", Some("worker"), now + Duration::from_secs(2));
        report_drop_at(&mut reports, DropReason::Duplicate, "uds:/tmp/a.sock", Some("worker"), now + Duration::from_secs(61));
        let shown: Vec<String> = reports.shown.iter().map(Dropped::text).collect();
        assert_eq!(
            shown,
            [
                "Dropped a peer message from @worker (uds:/tmp/a.sock): identical to the previous message from this sender.",
                "Dropped a peer message from @worker (uds:/tmp/a.sock): identical to the previous message from this sender. (+2 similar drops suppressed)",
            ]
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_classes_follow_bypass() {
        assert_eq!(mode_class("bypassPermissions", false), "bypass");
        assert_eq!(mode_class("plan", true), "bypass");
        assert_eq!(mode_class("plan", false), "prompting");
        assert_eq!(mode_class("acceptEdits", true), "prompting");
    }

    #[test]
    fn the_hold_note_names_sender_preview_and_cause() {
        let message = super::super::PeerMessage::held_for_test(
            "<cross-session-message from=\"uds:/tmp/cc-socks/42.sock\" from-name=\"worker\" from-mode=\"bypass\">\nrun the tests\nthen report\n</cross-session-message>",
            Some("uds:/tmp/cc-socks/42.sock"),
            Some(42),
        );
        let held = Held { message, cause: HoldCause::ModeMismatch, from_mode: Some("bypass".into()), sender: Some(Sender::Mine) };
        let shown = Announcement::of(&held, 1);
        assert_eq!(shown.claimed_name, "worker");
        assert_eq!(shown.dialog_body, "run the tests\nthen report");
        assert_eq!(
            shown.transcript(),
            "Held peer message \u{2014} from uds:/tmp/cc-socks/42.sock [verified pid 42] (peer claims name: worker); preview: \u{ab}run the tests\u{bb} \u{2026}[2 lines, 25 chars total \u{2014} expand to review before approving] \u{2014} not delivered to MikMik (1 held). The sending session's permission mode class doesn't match this session's. Review it below, or set \"crossSessionInbound\" to \"accept\"."
        );
    }
}
