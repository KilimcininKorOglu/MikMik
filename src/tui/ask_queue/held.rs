use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::super::markdown::Theme;
use super::super::{App, UiItem};
use super::dialogs::{indented, option_rows, truncate, wrap_spans, Mount, Outcome};
use super::Ask;
use crate::peer::inbound::{self, Announcement, Scope};

const POINTER: &str = "Deliver by default: /config \u{2192} Messaging \u{2192} Messages from your other sessions";
const GO_BACK: &str = "No, go back";
const ARROWS_TO_CHOOSE: &str = "To choose Yes, use the arrow keys and Enter.";
const TITLE: &str = "Held message from another session";
const BODY_LABEL: &str = "Message body (this is what will be delivered):";
const DENY: &str = "Deny \u{2014} drop it and tell the sender it was declined";
const APPROVE: &str = "Deliver this message to MikMik";
const NAMED_SENDERS: usize = 2;
const POLICY_RECHECK: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reach {
    Session,
    Computer,
}

impl Reach {
    fn words(self) -> &'static str {
        match self {
            Reach::Session => "in this session",
            Reach::Computer => "in every session on this computer",
        }
    }
}

#[derive(Clone, Debug)]
struct Confirm {
    reaches: Vec<Reach>,
    sel: usize,
}

#[derive(Clone, Debug)]
pub(in super::super) struct HeldPeer {
    pub shown: Announcement,
    setting_in_config: bool,
    session_class: &'static str,
    sel: usize,
    confirm: Option<Confirm>,
    drawn_at: Option<Instant>,
}

impl HeldPeer {
    pub(in super::super) fn new(shown: Announcement) -> HeldPeer {
        HeldPeer {
            shown,
            setting_in_config: inbound::always_deliver_applies()
                && crate::config::setting_source_enabled("userSettings")
                && crate::tools::session::cross_session_messaging(),
            session_class: inbound::session_class(),
            sel: 0,
            confirm: None,
            drawn_at: None,
        }
    }

    fn reaches(&self) -> Vec<Reach> {
        match (self.shown.always, self.setting_in_config) {
            (None, _) => Vec::new(),
            (Some(_), true) => vec![Reach::Session, Reach::Computer],
            (Some(_), false) => vec![Reach::Session],
        }
    }

    fn chord() -> String {
        crate::keybindings::shortcut("heldMessage:alwaysDeliver", "HeldMessage", "ctrl+x a")
    }

    pub(super) fn chord_live(&self) -> bool {
        self.shown.always.is_some() && Self::chord().contains('+')
    }

    fn sender(&self) -> String {
        let pid = self.shown.verified_pid.map(|pid| format!(" [verified pid {pid}]")).unwrap_or_default();
        let name = if self.shown.claimed_name.is_empty() { String::new() } else { format!(" (peer claims name: {})", self.shown.claimed_name) };
        format!("{}{pid}{name}", self.shown.address)
    }
}

fn deadline() -> Option<Duration> {
    crate::sdk_control::host::dialog_deadline(None)
}

pub(super) fn mount(peer: &mut HeldPeer, visible: bool, now: Instant) -> Mount {
    if !visible {
        peer.drawn_at = None;
        return Mount::Quiet;
    }
    let drawn = *peer.drawn_at.get_or_insert(now);
    match deadline() {
        Some(limit) if now.saturating_duration_since(drawn) >= limit => Mount::Expired("expired"),
        _ => Mount::Quiet,
    }
}

pub(super) fn key(peer: &mut HeldPeer, key: KeyEvent) -> Outcome {
    if let Some(confirm) = peer.confirm.as_mut() {
        let rows = confirm.reaches.len() + 1;
        match key.code {
            KeyCode::Esc => peer.confirm = None,
            KeyCode::Up | KeyCode::BackTab => confirm.sel = confirm.sel.saturating_sub(1),
            KeyCode::Down | KeyCode::Tab => confirm.sel = (confirm.sel + 1).min(rows - 1),
            KeyCode::Enter => match confirm.sel.checked_sub(1).map(|index| confirm.reaches[index]) {
                None => peer.confirm = None,
                Some(Reach::Session) => return Outcome::Answer("approve_session"),
                Some(Reach::Computer) if confirm.reaches.len() > 1 => {
                    peer.confirm = Some(Confirm { reaches: vec![Reach::Computer], sel: 0 });
                }
                Some(Reach::Computer) => return Outcome::Answer("approve_computer"),
            },
            _ => {}
        }
        return Outcome::Stay;
    }
    if peer.chord_live() && crate::keybindings::action(&key, &["HeldMessage"]).as_deref() == Some("heldMessage:alwaysDeliver") {
        peer.confirm = Some(Confirm { reaches: peer.reaches(), sel: 0 });
        return Outcome::Stay;
    }
    match key.code {
        KeyCode::Esc => Outcome::Answer("cancelled"),
        KeyCode::Up | KeyCode::BackTab => {
            peer.sel = 0;
            Outcome::Stay
        }
        KeyCode::Down | KeyCode::Tab => {
            peer.sel = 1;
            Outcome::Stay
        }
        KeyCode::Enter => Outcome::Answer(if peer.sel == 0 { "deny" } else { "approve" }),
        _ => Outcome::Stay,
    }
}

fn panel(title: &str, children: Vec<Vec<Line<'static>>>, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let warning = Style::default().fg(theme.warning);
    let room = width.saturating_sub(4).max(1);
    let mut out = vec![Line::from(Span::styled("\u{2500}".repeat(width.max(1)), warning))];
    out.extend(indented("  ", wrap_spans(&[(title.to_string(), warning.add_modifier(Modifier::BOLD))], room)));
    for child in children.into_iter().filter(|child| !child.is_empty()) {
        out.push(Line::default());
        out.extend(child);
    }
    out
}

pub(super) fn lines(peer: &HeldPeer, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    if let Some(confirm) = &peer.confirm {
        return confirm_lines(peer, confirm, width, theme);
    }
    let room = width.saturating_sub(4).max(1);
    let inactive = theme.dim_style();
    let plain = Style::default();
    let mut about = indented("  ", wrap_spans(&[(format!("Another MikMik session sent a message: from {}", peer.sender()), plain)], room));
    about.extend(indented("  ", wrap_spans(&[(peer.shown.cause.dialog_reason().to_string(), inactive)], room)));
    if !peer.shown.dialog_body.is_empty() {
        about.extend(indented("  ", wrap_spans(&[(BODY_LABEL.to_string(), inactive)], room)));
    }
    let body: Vec<Line<'static>> = if peer.shown.dialog_body.is_empty() {
        Vec::new()
    } else {
        peer.shown.dialog_body.split('\n').map(|row| Line::from(vec![Span::raw("    "), Span::styled(truncate(row, room.saturating_sub(2).max(1)), plain)])).collect()
    };
    let mut choose = Vec::new();
    if peer.setting_in_config {
        choose.extend(indented("  ", wrap_spans(&[(POINTER.to_string(), inactive)], room)));
    }
    choose.extend(option_rows(&[DENY, APPROVE], peer.sel, false, "  ", true, theme));
    let hint = match peer.shown.always {
        None => None,
        Some(_) if peer.chord_live() => Some(format!("{} to always deliver \u{203a}", HeldPeer::chord())),
        Some(_) => Some("To always deliver in this session, see /config.".to_string()),
    };
    if let Some(hint) = hint {
        choose.push(Line::from(vec![Span::raw("  "), Span::styled(hint, plain.add_modifier(Modifier::BOLD))]));
    }
    panel(TITLE, vec![about, body, choose], width, theme)
}

fn without_review(session_class: &str) -> &'static str {
    if session_class == "bypass" {
        "reach MikMik without your review, and this session runs commands without asking."
    } else {
        "reach MikMik without your review, and some modes edit files or run commands without asking."
    }
}

fn also_delivers(scope: Option<Scope>, width: usize) -> Option<(String, String)> {
    let senders = inbound::deliverable_senders(scope);
    if senders.len() < 2 {
        return None;
    }
    let mut unique: Vec<String> = Vec::new();
    for sender in &senders {
        if !unique.contains(sender) {
            unique.push(sender.clone());
        }
    }
    let named: Vec<String> = unique.iter().take(NAMED_SENDERS).map(|sender| truncate(sender, (width / 2).max(1))).collect();
    let more = unique.len().saturating_sub(NAMED_SENDERS);
    let from = if more > 0 { format!("{}, and {more} more", named.join(", ")) } else { named.join(" and ") };
    Some((format!("Yes delivers all {} held messages now", senders.len()), from))
}

fn confirm_lines(peer: &HeldPeer, confirm: &Confirm, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let room = width.saturating_sub(4).max(1);
    let plain = Style::default();
    let computer = confirm.reaches.first() == Some(&Reach::Computer);
    let scope = peer.shown.always.unwrap_or(Scope::Anyone);
    let title = if computer { "Always deliver in every session on this computer?" } else { "Always deliver held messages?" };
    let effect = if computer {
        "Messages from any sender, on any computer or in the cloud, will reach MikMik without your review, now and in new sessions. That includes sessions that run commands without asking.".to_string()
    } else {
        format!("Messages will {}", without_review(peer.session_class))
    };
    let others = also_delivers(if computer { None } else { Some(scope) }, width)
        .map(|(count, from)| format!(" {count}, from {from}."))
        .unwrap_or_default();
    let paragraphs = [
        format!(
            "This message is from {}.{others}{}",
            peer.sender(),
            if computer { " Yes also delivers messages held in your other open sessions." } else { "" }
        ),
        format!("{effect} A session that has read something malicious could pass instructions on."),
        "You can turn it off in /config.".to_string(),
    ];
    let mut children: Vec<Vec<Line<'static>>> =
        paragraphs.iter().map(|paragraph| indented("  ", wrap_spans(&[(paragraph.clone(), plain)], room))).collect();
    let labels: Vec<String> = std::iter::once(GO_BACK.to_string())
        .chain(confirm.reaches.iter().map(|reach| {
            let who = if *reach == Reach::Session && scope == Scope::Mine { "any program running as you on this computer" } else { "any sender" };
            let more = if *reach == Reach::Computer && !computer { " \u{203a}" } else { "" };
            format!("Yes, {}, from {who}{more}", reach.words())
        }))
        .collect();
    let labels: Vec<&str> = labels.iter().map(String::as_str).collect();
    let mut choose = option_rows(&labels, confirm.sel, false, "  ", true, theme);
    if computer {
        choose.push(Line::from(vec![Span::raw("  "), Span::styled(ARROWS_TO_CHOOSE, theme.dim_style())]));
    }
    children.push(choose);
    panel(title, children, width, theme)
}

fn released_note(count: usize, reason: &str) -> String {
    let noun = if count == 1 { "message" } else { "messages" };
    format!("Released {count} held cross-session {noun} to MikMik's queue ({}).", inbound::release_reason(reason))
}

fn expired_note() -> String {
    let user_setting = crate::config::setting_source_enabled("userSettings")
        && crate::env_registry::env_int("CLAUDE_CODE_USER_DIALOG_TIMEOUT_MS").is_none();
    format!(
        "A held message was dropped because nobody answered in time.{}",
        if user_setting { " To wait longer, change \"Dialog expiry\" in /config." } else { "" }
    )
}

#[derive(Default)]
pub(super) struct Watch {
    wired: bool,
    mode: Option<(crate::permissions::Mode, bool)>,
    paused: bool,
    last_policy_check: Option<Instant>,
}

impl App {
    pub(super) fn service_held(&mut self) {
        if !self.asks.held.wired {
            self.asks.held.wired = true;
            let policy = self.rt.policy.clone();
            inbound::set_mode_getter(Box::new(move || {
                let policy = policy.lock().map_err(|_| "the permission policy is unavailable".to_string())?;
                Ok((policy.mode.as_str().to_string(), policy.bypass_available))
            }));
        }
        let now_mode = self.rt.policy.lock().ok().map(|policy| (policy.mode, policy.bypass_available));
        if now_mode != self.asks.held.mode {
            let first = self.asks.held.mode.is_none();
            self.asks.held.mode = now_mode;
            if !first {
                inbound::recheck("mode-changed");
                let paused = inbound::always_paused();
                if paused && !self.asks.held.paused {
                    self.items.push(UiItem::Warning("Always deliver is paused because this session now runs commands without asking. The next held message will ask you again. It comes back on when this session asks before acting.".into()));
                }
                self.asks.held.paused = paused;
            }
        }
        let now = Instant::now();
        if inbound::any_held() && self.asks.held.last_policy_check.is_none_or(|at| now.saturating_duration_since(at) >= POLICY_RECHECK) {
            self.asks.held.last_policy_check = Some(now);
            inbound::recheck("policy-accepts");
        }
        for event in inbound::take_events() {
            match event {
                inbound::Event::Held(shown) => {
                    // `it(zt, "superseded")`: a new cause replaces the open dialog.
                    self.close_held(&shown.id);
                    self.items.push(UiItem::Warning(shown.transcript()));
                    if shown.cause.parity() {
                        self.raise_ask(Ask::HeldMessage(HeldPeer::new(shown)).request().under());
                    }
                }
                inbound::Event::Released { ids, reason } => {
                    for id in &ids {
                        self.close_held(id);
                    }
                    self.items.push(UiItem::Warning(released_note(ids.len(), reason)));
                }
                inbound::Event::Dropped { id, .. } => self.close_held(&id),
            }
            self.repin();
        }
        if !self.background_dispatching() {
            for mut message in inbound::take_released() {
                if !matches!(crate::peer::accept(&self.rt, &mut message), crate::peer::Outcome::Refused(_)) {
                    self.receive_peer_message(message);
                }
            }
        }
    }

    fn close_held(&mut self, id: &str) {
        let open: Vec<u64> = self
            .asks
            .store
            .open
            .iter()
            .filter(|entry| matches!(&entry.request.payload, Ask::HeldMessage(peer) if peer.shown.id == id))
            .map(|entry| entry.id)
            .collect();
        for entry in open {
            self.asks.store.close(entry, Instant::now());
        }
    }

    pub(super) fn settle_held(&mut self, peer: HeldPeer, result: &str) {
        let answer = match result {
            "approve" | "approve_session" | "approve_computer" => inbound::Answer::Approve,
            "expired" => inbound::Answer::Expired,
            _ => inbound::Answer::Deny,
        };
        let settled = inbound::settle(&peer.shown.id, answer);
        let approving = answer == inbound::Answer::Approve;
        if result == "expired" && settled == inbound::Settled::Dropped {
            self.items.push(UiItem::Warning(expired_note()));
        }
        if settled == inbound::Settled::Dropped && approving {
            self.items.push(UiItem::Warning("That held message wasn't delivered: cross-session messaging was turned off (or set to refuse) while the prompt was open, so your approval couldn't apply and the message was dropped.".into()));
        }
        if settled == inbound::Settled::NotDecidable {
            inbound::recheck("policy-accepts");
        }
        if settled == inbound::Settled::Gone && result != "cancelled" {
            self.items.push(UiItem::Warning(format!(
                "That held message was already released or dropped by a mode or setting change before your {}, so nothing changed.",
                if approving { "approval" } else { "denial" }
            )));
        }
        // Released messages are announced through the buffer's events.
        self.service_held();
        let Some(scope) = peer.shown.always.filter(|_| approving && settled == inbound::Settled::Delivered) else { return };
        let note = match result {
            "approve_session" => {
                inbound::set_always_deliver(inbound::AlwaysDeliver { scope, made_in: peer.session_class });
                format!(
                    "Always deliver is on for this session, for messages from {}. To turn it off, change \"Always deliver in this session\" in /config.",
                    if scope == Scope::Mine { "any program running as you on this computer" } else { "anyone" }
                )
            }
            "approve_computer" if peer.setting_in_config => {
                let saved = crate::config::transact_user_settings(|object| {
                    crate::config::set_path_in(object, &["crossSessionInbound"], Some(serde_json::json!("accept")));
                    Ok(())
                })
                .is_ok();
                if saved {
                    inbound::recheck("policy-accepts");
                    "Always deliver is on for every session on this computer. To turn it off, change \"Messages from your other sessions\" in /config.".to_string()
                } else {
                    "Couldn't save that setting, so later messages will still be held. Try again from /config.".to_string()
                }
            }
            _ => return,
        };
        self.service_held();
        self.items.push(UiItem::Warning(note));
        self.repin();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn text(lines: &[Line<'_>]) -> Vec<String> {
        lines.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>()).collect()
    }

    #[test]
    fn a_mode_mismatch_hold_is_approved_with_always_deliver() {
        crate::peer::inbound::reset_for_test();
        inbound::set_mode_getter(Box::new(|| Ok(("default".to_string(), false))));
        let from = "uds:/tmp/cc-socks/4242.sock";
        let envelope = |body: &str| format!("<cross-session-message from=\"{from}\" from-name=\"worker\" from-mode=\"bypass\">\n{body}\n</cross-session-message>");
        let sender = Some(inbound::Sender::Mine);
        let policy = inbound::decide(Some("bypass"), false, sender);
        assert_eq!(policy, inbound::Policy::Hold(inbound::HoldCause::ModeMismatch));
        let message = crate::peer::PeerMessage::held_for_test(&envelope("run the tests"), Some(from), Some(4242));
        let id = message.id.clone();
        inbound::hold(inbound::Held { message, cause: inbound::HoldCause::ModeMismatch, from_mode: Some("bypass".into()), sender });
        let shown = inbound::take_events()
            .into_iter()
            .find_map(|event| match event {
                inbound::Event::Held(shown) if shown.id == id => Some(shown),
                _ => None,
            })
            .expect("the hold is announced");
        let mut peer = HeldPeer::new(shown);
        let theme = Theme::for_name("dark");
        let rows = text(&lines(&peer, 200, &theme));
        assert_eq!(rows[1], format!("  {TITLE}"));
        assert!(rows.contains(&"  Another MikMik session sent a message: from uds:/tmp/cc-socks/4242.sock [verified pid 4242] (peer claims name: worker)".to_string()));
        assert!(rows.contains(&format!("  \u{276f} {DENY}")));
        assert!(rows.contains(&"  ctrl+x a to always deliver \u{203a}".to_string()));

        let ctrl_x = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL);
        assert!(matches!(crate::keybindings::press(&ctrl_x, &["HeldMessage", "Confirmation", "Select"]), crate::keybindings::Press::Swallowed));
        let crate::keybindings::Press::Chord(finished) = crate::keybindings::press(&press(KeyCode::Char('a')), &["HeldMessage", "Confirmation", "Select"]) else {
            panic!("ctrl+x a is a chord in the HeldMessage scope");
        };
        let _held = crate::keybindings::FinishedChord::hold(finished);
        assert!(matches!(key(&mut peer, press(KeyCode::Null)), Outcome::Stay));
        drop(_held);
        let confirm = text(&lines(&peer, 120, &theme));
        assert_eq!(confirm[1], "  Always deliver held messages?");
        assert!(confirm.iter().any(|row| row.ends_with("Yes, in this session, from any program running as you on this computer")));
        assert!(matches!(key(&mut peer, press(KeyCode::Down)), Outcome::Stay));
        assert!(matches!(key(&mut peer, press(KeyCode::Enter)), Outcome::Answer("approve_session")));

        assert_eq!(inbound::settle(&id, inbound::Answer::Approve), inbound::Settled::Delivered);
        let released: Vec<String> = inbound::take_released().into_iter().map(|message| message.id.clone()).collect();
        assert_eq!(released, vec![id.clone()]);
        inbound::set_always_deliver(inbound::AlwaysDeliver { scope: Scope::Mine, made_in: "prompting" });
        assert_eq!(inbound::decide(Some("bypass"), false, sender), inbound::Policy::Accept);
        assert_eq!(inbound::decide(Some("bypass"), false, Some(inbound::Sender::Other)), inbound::Policy::Hold(inbound::HoldCause::ModeMismatch));
        crate::peer::inbound::reset_for_test();
    }
}
