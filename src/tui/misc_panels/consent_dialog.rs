use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

use super::account::spinner_row;
use super::purchase::{self, Flow, Outcome as Bought};
use super::{head, wrap, MiscPanel};
use crate::fable_consent::{self, Choice, Live};
use crate::tui::markdown::Theme;
use crate::tui::{panel, App, UiItem};
use crate::usage_credits::{self, AdminOutcome, Check};

const HELP_ARTICLE: &str = "https://support.claude.com/en/articles/12429409-extra-usage-for-paid-claude-plans";
const AGREE: &str = "By continuing, you agree to turn on usage credits per our Help Center:";

enum Variant {
    Picker { parked: Option<panel::PanelState>, session_only: bool },
    Command { value: Option<String>, substituted_from: Option<String> },
    MidSession { reply: Option<oneshot::Sender<Choice>>, fallback: Option<String> },
}

enum State {
    Loading,
    Choose { balance: Option<Value>, enabled: bool, blocked: bool, live_definite: bool, focus: usize },
    Buy(Box<Flow>),
    Reenabling,
    BuyExternal { needs_setup: bool },
    Admin { extra: Option<Value>, focus: usize, sending: bool },
    Granted { line: String },
}

enum Event {
    Loaded { balance: Option<Value>, live: Live },
    Reenabled(bool),
    External(Check, bool),
    Filed(AdminOutcome),
    Checked { line: String, live: Live },
}

enum Done {
    Consent(Option<String>),
    Switch,
    Upgrade,
    Dismiss(Option<String>),
}

pub(in crate::tui) struct Dialog {
    variant: Variant,
    model: String,
    name: String,
    billed: bool,
    still: bool,
    state: State,
    opened: Instant,
    stepped: Option<Instant>,
    refused: Option<Instant>,
    kind: &'static str,
    sender: mpsc::UnboundedSender<Event>,
    events: mpsc::UnboundedReceiver<Event>,
}

const GUARD: Duration = Duration::from_millis(150);

fn fable(name: &str) -> bool {
    name.split(' ').next() == Some("Fable")
}

impl Dialog {
    fn new(app: &App, variant: Variant, model: String) -> Dialog {
        let (sender, events) = mpsc::unbounded_channel();
        let mut dialog = Dialog {
            variant,
            name: fable_consent::display_name(&model),
            billed: fable_consent::billed_to_credits(&model),
            model,
            still: purchase::reduced_motion(&app.cwd),
            state: State::Loading,
            opened: Instant::now(),
            stepped: None,
            refused: None,
            kind: "loading",
            sender,
            events,
        };
        dialog.load();
        dialog
    }

    fn mid_session(&self) -> bool {
        matches!(self.variant, Variant::MidSession { .. })
    }

    fn load(&mut self) {
        self.state = State::Loading;
        let sender = self.sender.clone();
        tokio::spawn(async move {
            let (balance, live) = tokio::join!(purchase::prepaid_balance(), fable_consent::live_check());
            let _ = sender.send(Event::Loaded { balance, live });
        });
    }

    fn limit_reached(&self) -> bool {
        fable(&self.name) && self.mid_session() && !self.billed
    }

    fn title(&self) -> String {
        match self.variant {
            Variant::Picker { .. } | Variant::Command { .. } => format!("Switch to {}?", self.name),
            Variant::MidSession { .. } if self.limit_reached() => "You've reached your Fable limit".to_string(),
            Variant::MidSession { .. } => format!("{} now uses usage credits", self.name),
        }
    }

    fn upsell(&self) -> bool {
        let ladder = crate::config::growthbook_feature("tengu_saffron_ladder") == Some(Value::Bool(true));
        let upgrade = crate::account_commands::upgrade_enabled();
        fable(&self.name) && (!self.mid_session() || !crate::bg_rv::background_session()) && self.billed && ladder && upgrade
    }

    fn switch_label(&self) -> String {
        match &self.variant {
            Variant::MidSession { fallback: Some(fallback), .. } => {
                format!("Switch to {} and continue", crate::model::display(fallback).unwrap_or_else(|| fallback.clone()))
            }
            Variant::MidSession { fallback: None, .. } => "Not now".to_string(),
            Variant::Picker { .. } | Variant::Command { .. } => "No, keep my current model".to_string(),
        }
    }

    fn confirm_label(&self, balance: &Option<Value>, enabled: bool, blocked: bool) -> String {
        let amount = balance.as_ref().and_then(|b| b.get("amount")).and_then(Value::as_f64).unwrap_or(0.0);
        let funded = amount > 0.0;
        if enabled && !blocked && (funded || balance.is_none()) {
            return format!("Continue with {}", self.name);
        }
        let in_terminal = purchase::enabled();
        if in_terminal && !enabled && funded {
            return "Yes, re-enable and continue".to_string();
        }
        let manages = usage_credits::manages_own_credits(usage_credits::plan().as_deref());
        match (in_terminal, manages, enabled) {
            (true, _, false) => "Yes, buy usage credits",
            (true, _, true) => "Buy usage credits",
            (false, true, false) => "Set up usage credits on claude.ai",
            (false, true, true) => "Manage usage credits on claude.ai",
            (false, false, false) => "Request usage credits from your admin",
            (false, false, true) => "Request more from your admin",
        }
        .to_string()
    }

    fn options(&self, balance: &Option<Value>, enabled: bool, blocked: bool) -> Vec<(String, &'static str)> {
        let mut options = vec![(self.switch_label(), "switch"), (self.confirm_label(balance, enabled, blocked), "confirm")];
        if self.upsell() {
            options.push(("Upgrade to Max or Ultra".to_string(), "upsell"));
        }
        options
    }
}

fn granted_text(line: &str, live: Live, name: &str) -> String {
    match live {
        Live::Disabled => format!(
            "{line} Usage credits aren't on for your organization yet. Ask your admin to turn them on, then run /model to switch to {name}."
        ),
        Live::Blocked => format!(
            "{line} Your organization's usage credits are capped or used up right now. Run /model to switch to {name} once they're available."
        ),
        Live::Enabled | Live::Unknown => format!("{line} Run /model to switch to {name}."),
    }
}

pub(super) fn service(app: &mut App) {
    if let Some(model) = fable_consent::take_switch() {
        super::super::frame_clock::changed();
        app.model = model.clone();
        app.model_display_id = model.clone();
        app.model_choice = None;
        *app.rt.model.lock().unwrap_or_else(|error| error.into_inner()) = model;
    }
    let idle = app.misc_panel.is_none();
    if let Some(ask) = next_ask(idle) {
        let variant = Variant::MidSession { reply: Some(ask.reply), fallback: ask.fallback };
        app.misc_panel = Some(MiscPanel::Consent(Dialog::new(app, variant, ask.model)));
        app.repin();
    }
    if let Some(MiscPanel::Consent(Dialog { variant: Variant::MidSession { reply: Some(reply), .. }, .. })) = &app.misc_panel {
        // The request stopped waiting (the turn was interrupted): the prompt
        // goes with it.
        if reply.is_closed() {
            app.misc_panel = None;
            app.repin();
            return;
        }
    }
    let Some(MiscPanel::Consent(dialog)) = app.misc_panel.as_mut() else { return };
    let mut done = None;
    while let Ok(event) = dialog.events.try_recv() {
        if let Some(end) = dialog.adopt(event) {
            done = Some(end);
        }
    }
    dialog.note_step();
    let bought = match &mut dialog.state {
        State::Buy(flow) => Some(flow.service()),
        _ => None,
    };
    match bought {
        None | Some(Bought::Stay | Bought::Moved) => {}
        Some(Bought::Purchased(line)) => {
            fable_consent::record(family(&dialog.model));
            done = Some(Done::Consent(Some(line)));
        }
        Some(Bought::Done(Some(text))) => done = Some(Done::Dismiss(Some(text))),
        Some(Bought::Done(None)) => dialog.load(),
    }
    if let Some(done) = done {
        close(app, done);
    }
}

fn family(model: &str) -> &'static str {
    fable_consent::credits_family(model).unwrap_or("Fable")
}

static ASKS: std::sync::Mutex<Option<mpsc::UnboundedReceiver<fable_consent::Ask>>> = std::sync::Mutex::new(None);

fn next_ask(idle: bool) -> Option<fable_consent::Ask> {
    let mut asks = ASKS.lock().unwrap_or_else(|error| error.into_inner());
    let receiver = asks.get_or_insert_with(fable_consent::serve);
    if idle { receiver.try_recv().ok() } else { None }
}

impl Dialog {
    fn adopt(&mut self, event: Event) -> Option<Done> {
        match event {
            Event::Loaded { balance, live } => {
                let enabled = matches!(live, Live::Enabled | Live::Blocked) || (live == Live::Unknown && fable_consent::overage_usable());
                self.state = State::Choose {
                    balance,
                    enabled,
                    blocked: live == Live::Blocked,
                    live_definite: live != Live::Unknown,
                    focus: 0,
                };
                None
            }
            Event::Reenabled(true) => {
                fable_consent::record(family(&self.model));
                Some(Done::Consent(None))
            }
            Event::Reenabled(false) => Some(Done::Dismiss(Some("Couldn't turn on usage credits. Run /usage-credits to try again.".into()))),
            Event::External(check, needs_setup) => {
                let (verb, after) = if needs_setup { ("turn on", "enabled") } else { ("manage", "topped up") };
                let name = &self.name;
                match check {
                    Check::ConfirmAdminRequest(_) if crate::bg_rv::background_session() => Some(Done::Dismiss(Some(if usage_credits::enabled() {
                        usage_credits::INTERACTIVE_ONLY.to_string()
                    } else {
                        "Contact your admin to manage usage credit settings.".to_string()
                    }))),
                    Check::ConfirmAdminRequest(extra) => {
                        self.state = State::Admin { extra, focus: 1, sending: false };
                        None
                    }
                    Check::Message(text) => Some(Done::Dismiss(Some(text))),
                    Check::Browser { url, opened: true } => Some(Done::Dismiss(Some(format!(
                        "Opened {url} in your browser to {verb} usage credits. Once {after}, run /model to switch to {name}."
                    )))),
                    Check::Browser { url, opened: false } => Some(Done::Dismiss(Some(format!(
                        "Visit {url} to {verb} usage credits. Once {after}, run /model to switch to {name}."
                    )))),
                }
            }
            Event::Filed(AdminOutcome::Granted(line)) => {
                self.state = State::Granted { line: line.clone() };
                let sender = self.sender.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(2000)).await;
                    let live = fable_consent::live_check().await;
                    let _ = sender.send(Event::Checked { line, live });
                });
                None
            }
            Event::Filed(AdminOutcome::Filed(text) | AdminOutcome::Failed(text)) => Some(Done::Dismiss(Some(text))),
            Event::Checked { line, live } => {
                if !matches!(self.state, State::Granted { .. }) {
                    return None;
                }
                if live == Live::Enabled {
                    fable_consent::record(family(&self.model));
                    return Some(Done::Consent(Some(line)));
                }
                Some(Done::Dismiss(Some(granted_text(&line, live, &self.name))))
            }
        }
    }
}

fn close(app: &mut App, done: Done) {
    let Some(MiscPanel::Consent(dialog)) = app.misc_panel.take() else { return };
    let message = match &done {
        Done::Consent(text) | Done::Dismiss(text) => text.clone(),
        Done::Switch | Done::Upgrade => None,
    };
    match dialog.variant {
        Variant::MidSession { reply, .. } => {
            let choice = match done {
                Done::Consent(_) => Choice::Consent,
                Done::Switch => Choice::SwitchDefault,
                Done::Upgrade | Done::Dismiss(_) => Choice::Cancelled,
            };
            if let Some(reply) = reply {
                let _ = reply.send(choice);
            }
            if let Some(text) = message {
                app.push_notice(text);
            }
            if matches!(done, Done::Upgrade) {
                app.items.push(UiItem::User("/upgrade".into()));
                super::account::open(app, "/upgrade");
            }
        }
        Variant::Picker { parked, session_only } => {
            app.panel = parked;
            match done {
                Done::Consent(_) => {
                    fable_consent::record(family(&dialog.model));
                    PICK_CONSENTED.store(true, std::sync::atomic::Ordering::SeqCst);
                    app.commit_dialog(session_only);
                }
                Done::Upgrade => {
                    app.panel = None;
                    app.items.push(UiItem::User("/upgrade".into()));
                    super::account::open(app, "/upgrade");
                }
                Done::Switch | Done::Dismiss(None) => app.cancel_dialog(),
                Done::Dismiss(Some(text)) => {
                    app.panel = None;
                    app.push_system(text);
                }
            }
        }
        Variant::Command { value, substituted_from } => match done {
            Done::Consent(_) => {
                fable_consent::record(family(&dialog.model));
                crate::tui::model_switch_ui::command(app, value, substituted_from);
            }
            Done::Upgrade => {
                app.items.push(UiItem::User("/upgrade".into()));
                super::account::open(app, "/upgrade");
            }
            Done::Switch | Done::Dismiss(None) => kept_model(app),
            Done::Dismiss(Some(text)) => app.push_system(text),
        },
    }
    app.repin();
}

static PICK_CONSENTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(in crate::tui) fn intercept_pick(app: &mut App, model: &str, session_only: bool) -> bool {
    if PICK_CONSENTED.swap(false, std::sync::atomic::Ordering::SeqCst) || !fable_consent::needs_prompt(model) {
        return false;
    }
    let parked = app.panel.take();
    let variant = Variant::Picker { parked, session_only };
    app.misc_panel = Some(MiscPanel::Consent(Dialog::new(app, variant, model.to_string())));
    app.repin();
    true
}

pub(in crate::tui) fn intercept_command(app: &mut App, model: &str, value: Option<String>, substituted_from: Option<String>) -> bool {
    if !fable_consent::switch_needs_prompt(model) {
        return false;
    }
    let variant = Variant::Command { value, substituted_from };
    app.misc_panel = Some(MiscPanel::Consent(Dialog::new(app, variant, model.to_string())));
    app.repin();
    true
}

fn kept_model(app: &mut App) {
    let stored = app.panel_user.get("model").and_then(Value::as_str).is_some();
    let mut display = crate::prompt::model_display_name(&app.model);
    if !stored && app.model == crate::agent::default_model() {
        display.push_str(" (default)");
    }
    let parts = vec![("Kept model as ".to_string(), false), (display, true)];
    app.record_model_result(&parts);
    app.items.push(UiItem::ModelResult(parts));
}

pub(super) fn key(app: &mut App, key: KeyEvent) {
    let Some(MiscPanel::Consent(dialog)) = app.misc_panel.as_mut() else { return };
    let mut done = None;
    let mut reload = false;
    dialog.note_step();
    let guarded_key = matches!(key.code, KeyCode::Esc)
        || matches!(dialog.state, State::Choose { .. }) && matches!(key.code, KeyCode::Enter | KeyCode::Up | KeyCode::Down);
    let guarded_state = !matches!(dialog.state, State::Buy(_) | State::Admin { .. });
    if guarded_key && guarded_state && dialog.refuses() {
        app.repin();
        return;
    }
    if matches!(dialog.state, State::Choose { .. }) {
        done = dialog.choose_key(key);
    } else {
        let name = dialog.name.clone();
        let sender = dialog.sender.clone();
        match &mut dialog.state {
            State::Buy(flow) => match flow.key(key) {
                Bought::Done(Some(text)) => done = Some(Done::Dismiss(Some(text))),
                Bought::Done(None) => reload = true,
                Bought::Purchased(line) => done = Some(Done::Consent(Some(line))),
                Bought::Stay | Bought::Moved => {}
            },
            State::Loading | State::Reenabling | State::BuyExternal { .. } | State::Choose { .. } => {
                if key.code == KeyCode::Esc {
                    done = Some(Done::Dismiss(None));
                }
            }
            State::Granted { line } => {
                if key.code == KeyCode::Esc {
                    done = Some(Done::Dismiss(Some(granted_text(line, Live::Unknown, &name))));
                }
            }
            State::Admin { extra, focus, sending } => match key.code {
                _ if *sending => {}
                KeyCode::Esc => done = Some(Done::Dismiss(Some("No request sent to your admin.".into()))),
                KeyCode::Up | KeyCode::Down | KeyCode::Tab => *focus = 1 - *focus,
                KeyCode::Enter if *focus == 1 => done = Some(Done::Dismiss(Some("No request sent to your admin.".into()))),
                KeyCode::Enter => {
                    *sending = true;
                    let extra = extra.clone();
                    tokio::spawn(async move {
                        let outcome = usage_credits::file_admin_request(extra.as_ref()).await;
                        let _ = sender.send(Event::Filed(outcome));
                    });
                }
                _ => {}
            },
        }
    }
    if reload {
        dialog.load();
    }
    if let Some(Done::Consent(_)) = &done {
        if matches!(dialog.state, State::Buy(_)) {
            fable_consent::record(family(&dialog.model));
        }
    }
    match done {
        Some(done) => close(app, done),
        None => app.repin(),
    }
}

impl Dialog {
    fn state_kind(&self) -> &'static str {
        match self.state {
            State::Loading => "loading",
            State::Choose { .. } => "choose",
            State::Buy(_) => "buy",
            State::Reenabling => "reenabling",
            State::BuyExternal { .. } => "buy-external",
            State::Admin { .. } => "confirm-admin-request",
            State::Granted { .. } => "granted",
        }
    }

    fn note_step(&mut self) {
        let kind = self.state_kind();
        if kind != self.kind {
            self.kind = kind;
            self.stepped = Some(Instant::now());
        }
    }

    fn refuses(&mut self) -> bool {
        let recent = |at: Option<Instant>| at.is_some_and(|at| at.elapsed() < GUARD);
        if self.opened.elapsed() < GUARD || recent(self.stepped) || recent(self.refused) {
            self.refused = Some(Instant::now());
            return true;
        }
        false
    }
}

impl Dialog {
    fn choose_key(&mut self, key: KeyEvent) -> Option<Done> {
        let State::Choose { balance, enabled, blocked, live_definite, focus } = &self.state else { return None };
        let (balance, enabled, blocked, live_definite, at) = (balance.clone(), *enabled, *blocked, *live_definite, *focus);
        let options = self.options(&balance, enabled, blocked);
        let count = options.len();
        let moved = match key.code {
            KeyCode::Esc => return Some(Done::Dismiss(None)),
            KeyCode::Up => Some((at + count - 1) % count),
            KeyCode::Down => Some((at + 1) % count),
            KeyCode::Enter => None,
            KeyCode::Char(_) if !key.modifiers.contains(KeyModifiers::CONTROL) => Some(0),
            _ => return None,
        };
        if let Some(next) = moved {
            if let State::Choose { focus, .. } = &mut self.state {
                *focus = next;
            }
            return None;
        }
        let action = options[at.min(count - 1)].1;
        let amount = balance.as_ref().and_then(|b| b.get("amount")).and_then(Value::as_f64).unwrap_or(0.0);
        let rearm = !enabled && amount > 0.0;
        let continues = !blocked && enabled && (amount > 0.0 || balance.is_none());
        match action {
            "switch" => Some(Done::Switch),
            "upsell" => Some(Done::Upgrade),
            _ if continues => {
                fable_consent::record(family(&self.model));
                Some(Done::Consent(None))
            }
            _ if rearm && purchase::enabled() => {
                self.state = State::Reenabling;
                let sender = self.sender.clone();
                tokio::spawn(async move {
                    let _ = sender.send(Event::Reenabled(fable_consent::set_up_credits(false).await));
                });
                None
            }
            _ => {
                let needs_setup = !enabled && !rearm;
                if purchase::enabled() {
                    let skip = needs_setup.then_some(needs_setup && live_definite);
                    self.state = State::Buy(Box::new(Flow::start_buying(self.still, skip)));
                } else {
                    self.state = State::BuyExternal { needs_setup };
                    let sender = self.sender.clone();
                    tokio::spawn(async move {
                        let check = usage_credits::check(true, false).await;
                        let _ = sender.send(Event::External(check, needs_setup));
                    });
                }
                None
            }
        }
    }

    pub(in crate::tui) fn lines(&self, width: usize, theme_name: &str, theme: &Theme) -> Vec<Line<'static>> {
        let inner = width.saturating_sub(4).max(1);
        let dim = theme.dim_style();
        let text = |out: &mut Vec<Line<'static>>, text: &str, style: Style| {
            for row in wrap(text, inner) {
                out.push(Line::from(vec![Span::raw("  "), Span::styled(row, style)]));
            }
        };
        let framed = |body: Vec<Line<'static>>| {
            let mut out = head(width, &self.title(), theme.warning);
            out.push(Line::default());
            out.extend(body);
            out.push(Line::default());
            out.push(super::guide(&crate::keybindings::confirm_guide(), crate::tui::dialog_guide::Escape::Cancel, theme));
            out
        };
        match &self.state {
            State::Buy(flow) => flow.lines(width, theme_name, theme),
            State::Loading => framed(vec![spinner_row("Checking usage credits\u{2026}", theme)]),
            State::Reenabling => framed(vec![Line::default(), spinner_row("Turning on usage credits\u{2026}", theme)]),
            State::BuyExternal { needs_setup } => framed(vec![spinner_row(
                if *needs_setup { "Setting up usage credits\u{2026}" } else { "Opening usage credits\u{2026}" },
                theme,
            )]),
            State::Granted { line } => framed(vec![Line::default(), spinner_row(&format!("{line} Checking usage credits\u{2026}"), theme)]),
            State::Admin { extra, focus, sending } => {
                if *sending {
                    return vec![Line::default(), spinner_row("Sending request to your admin\u{2026}", theme)];
                }
                let mut out = head(width, "Request usage credits from your admin", theme.suggestion);
                out.push(Line::default());
                text(&mut out, &format!("This will send a request to your organization's admins to {}.", usage_credits::ask(extra.as_ref())), Style::default());
                out.push(Line::default());
                text(&mut out, "Only send this if you're running into usage limits \u{2014} your admins are notified and review each request.", dim);
                out.push(Line::default());
                out.extend(option_rows(&["Send request".to_string(), "Cancel".to_string()], *focus, theme));
                out.push(Line::default());
                out.push(super::guide(&crate::keybindings::confirm_guide(), crate::tui::dialog_guide::Escape::Cancel, theme));
                out
            }
            State::Choose { balance, enabled, blocked, focus, .. } => {
                let amount = balance.as_ref().and_then(|b| b.get("amount")).and_then(Value::as_f64).unwrap_or(0.0);
                let currency = balance.as_ref().and_then(|b| b.get("currency")).and_then(Value::as_str).unwrap_or("USD").to_string();
                let off = !*enabled;
                let rearm = off && amount > 0.0;
                let unknown_balance = *enabled && balance.is_none();
                let lead = if self.limit_reached() {
                    format!("You've used your included Fable usage for this week. Continuing on {} uses usage credits", self.name)
                } else {
                    format!("{} runs on usage credits", self.name)
                };
                let summary = if (off && !rearm) || unknown_balance {
                    format!("{lead}, purchased separately from your plan.")
                } else {
                    let shown = if (*enabled && amount > 0.0) || rearm { amount } else { 0.0 };
                    format!("{lead} \u{2014} you have {} in credits.", crate::account_commands::money_as(shown, &currency, crate::account_commands::MoneyStyle::Precise))
                };
                let mut body = Vec::new();
                text(&mut body, &summary, Style::default());
                body.push(Line::default());
                if rearm {
                    text(&mut body, &format!("Usage credits are turned off. Re-enable to use {}.", self.name), dim);
                } else if off {
                    text(&mut body, "You don't have usage credits yet.", dim);
                    if purchase::enabled() {
                        body.push(Line::default());
                        text(&mut body, "Starts with a $20 monthly limit \u{b7} run /usage-credits to adjust", dim);
                        body.push(Line::default());
                        text(&mut body, &format!("{AGREE} {HELP_ARTICLE}"), dim);
                    }
                } else {
                    text(&mut body, &format!("Learn more: {HELP_ARTICLE}"), dim);
                }
                body.push(Line::default());
                let options: Vec<String> = self.options(balance, *enabled, *blocked).into_iter().map(|(label, _)| label).collect();
                body.extend(option_rows(&options, *focus, theme));
                body.push(Line::default());
                framed(body)
            }
        }
    }
}

fn option_rows(labels: &[String], focus: usize, theme: &Theme) -> Vec<Line<'static>> {
    let accent = Style::default().fg(theme.suggestion);
    labels
        .iter()
        .enumerate()
        .map(|(index, label)| {
            let focused = index == focus;
            Line::from(vec![
                Span::raw("  "),
                if focused { Span::styled("\u{276f}", accent) } else { Span::raw(" ") },
                Span::raw(" "),
                Span::styled(label.clone(), if focused { accent } else { Style::default() }),
            ])
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A question about Fable for an account with credits, on its choose step.
    fn choosing(variant: Variant) -> Dialog {
        let (sender, events) = mpsc::unbounded_channel();
        let mut dialog = Dialog {
            variant,
            model: "claude-fable-5".into(),
            name: "Fable 5".into(),
            billed: false,
            still: true,
            state: State::Loading,
            opened: Instant::now(),
            stepped: None,
            refused: None,
            kind: "loading",
            sender,
            events,
        };
        dialog.adopt(Event::Loaded { balance: Some(serde_json::json!({"amount": 5.0, "currency": "USD"})), live: Live::Enabled });
        dialog
    }

    fn rows(dialog: &Dialog) -> Vec<String> {
        dialog
            .lines(80, "dark", &Theme::for_name("dark"))
            .iter()
            .map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>().trim_end().to_string())
            .collect()
    }

    #[test]
    fn a_question_in_a_session_offers_the_model_that_goes_on_instead() {
        let shown = rows(&choosing(Variant::MidSession { reply: None, fallback: Some("claude-sonnet-5-5".into()) }));
        assert!(shown.iter().any(|row| row == "  \u{276f} Switch to Sonnet 5.5 and continue"), "{shown:#?}");
        let shown = rows(&choosing(Variant::MidSession { reply: None, fallback: None }));
        assert!(shown.iter().any(|row| row == "  \u{276f} Not now"), "{shown:#?}");
    }

    #[test]
    fn the_choose_step_opens_on_the_decline_row_and_typing_returns_to_it() {
        let mut dialog = choosing(Variant::Command { value: None, substituted_from: None });
        let shown = rows(&dialog);
        assert!(shown.iter().any(|row| row == "  \u{276f} No, keep my current model"), "{shown:#?}");
        assert!(shown.iter().any(|row| row == "    Continue with Fable 5"), "{shown:#?}");
        let press = |code| KeyEvent::new(code, KeyModifiers::NONE);
        assert!(dialog.choose_key(press(KeyCode::Down)).is_none());
        assert!(matches!(dialog.state, State::Choose { focus: 1, .. }));
        assert!(dialog.choose_key(press(KeyCode::Char('y'))).is_none());
        assert!(matches!(dialog.state, State::Choose { focus: 0, .. }));
        assert!(matches!(dialog.choose_key(press(KeyCode::Enter)), Some(Done::Switch)));
    }
}
