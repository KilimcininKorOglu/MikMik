use std::collections::HashSet;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use serde_json::Value;

use super::misc_panels::{head, hint, MiscPanel};
use super::{memory_panel, wrap_styled, App, QueuedInput, UiItem};
use crate::auto_resume::{self, Cancel, Phase};
use crate::quota_state::{self, Limits};
use crate::usage_credits;
use crate::usage_limits::admin_request::{self, Check};

const COMMAND: &str = "rate-limit-options";
const TITLE: &str = "What do you want to do?";
const GUARD: Duration = Duration::from_millis(250);
const WAIT_CANCELLED: &str =
    "Automatic continue cancelled. Your session will wait for you instead; /rate-limit-options can arm it again.";
const GUTTER: usize = 5;

const LIMIT_PREFIXES: [&str; 21] = [
    "You've hit your",
    "You've reached your",
    "You're out of usage credits",
    "Your org is out of usage \u{b7} add funds to continue",
    "Your org is out of usage \u{b7} contact your admin",
    "Your seat type doesn't include usage credits",
    "Your seat type doesn't include usage",
    "Your usage allocation has been disabled by your admin",
    "Your group's usage limit is set to $0",
    "Fable 5 requires usage credits",
    "You're out of extra usage",
    "Your seat type doesn't include extra usage",
    "You've used",
    "You're close to",
    "You're now using usage credits",
    "You're now using your usage allocation",
    "Now using your usage allocation",
    "Now using usage credits",
    "You're now using extra usage",
    "Now using extra usage",
    "This service is disabled for your org",
];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Choice {
    Cancel,
    AutoResume,
    CancelAutoResume,
    ExtraUsage,
    Upgrade,
}

impl Choice {
    fn value(self) -> &'static str {
        match self {
            Choice::Cancel => "cancel",
            Choice::AutoResume => "auto-resume",
            Choice::CancelAutoResume => "cancel-auto-resume",
            Choice::ExtraUsage => "extra-usage",
            Choice::Upgrade => "upgrade",
        }
    }
}

struct Row {
    label: String,
    choice: Choice,
    disabled: bool,
}

pub(super) struct Dialog {
    focus: Choice,
    shown: String,
    changed_at: Option<Instant>,
    refused_at: Option<Instant>,
    offer_retried: bool,
    focus_at: Option<Instant>,
    typed: bool,
    asked: bool,
    pending: Option<&'static str>,
    credits: bool,
}

static ASKED: Mutex<Option<(Check, Instant)>> = Mutex::new(None);
static SENT: Mutex<Option<String>> = Mutex::new(None);
const SENDING: &str = "Sending request to your admin\u{2026}";
const OPENING: &str = "Opening your browser\u{2026}";

#[derive(Debug, PartialEq)]
enum AskStep {
    Send(Option<Value>),
    Page(admin_request::RequestPage, bool),
    Flow,
}

fn ask_step(asked: Option<(Check, Instant)>, typed: bool, focus_at: Option<Instant>, now: Instant) -> AskStep {
    let settled = !typed
        && focus_at
            .zip(asked.as_ref().map(|(_, at)| *at))
            .is_some_and(|(focus, fetched)| now.saturating_duration_since(focus.max(fetched)) >= GUARD);
    match asked.map(|(check, _)| check) {
        Some(Check::Confirm { extra_usage, checked: true, pool_group: None }) if settled => AskStep::Send(extra_usage),
        Some(Check::Message { page: Some(page), .. }) => AskStep::Page(page, settled),
        _ => AskStep::Flow,
    }
}

fn one_step() -> bool {
    let store = quota_state::current();
    usage_credits::organization_plan()
        && !billing_access()
        && usage_credits::enabled()
        && store.upgrade_paths.as_deref().is_none_or(|paths| offers(paths, "overage"))
        && !crate::usage_limits::background()
        && !crate::terminal_setup::screen_reader()
        && !crate::usage_limits::essential_traffic()
        && store.overage_scope.as_deref() != Some("group_pool")
}

fn ask_label() -> String {
    if crate::rate_limits::current().overage_group.is_some() {
        format!("Ask your admin to {}", admin_request::raise_pool())
    } else {
        "Ask your admin for more usage".to_string()
    }
}

struct Shown {
    index: usize,
    text: String,
    opened: bool,
    resets_at: Option<f64>,
}

static SHOWN: Mutex<Vec<Shown>> = Mutex::new(Vec::new());
static AUTO_OPENED: LazyLock<Mutex<HashSet<Option<u64>>>> = LazyLock::new(|| Mutex::new(HashSet::new()));
static MODEL_CREDITS: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"^(?:Fable|Haiku|Mythos|Opus|Sonnet)(?: [^\x{B7}\n]{1,40})? requires usage credits\.").unwrap()
});

pub(super) fn is_limit_line(text: &str) -> bool {
    LIMIT_PREFIXES.iter().any(|prefix| text.starts_with(prefix)) || MODEL_CREDITS.is_match(text)
}

pub(super) fn available() -> bool {
    crate::tools::remote_trigger::claude_ai_subscriber()
}

fn account_value(key: &str) -> Option<Value> {
    crate::config::global_oauth_account()?.get(key).cloned()
}

fn usage_based() -> bool {
    account_value("billingType").as_ref().and_then(Value::as_str) == Some("usage_based")
}

fn max_20x() -> bool {
    crate::oauth::load().is_some_and(|stored| {
        stored.subscription_type.as_deref() == Some("max") && stored.rate_limit_tier.as_deref() == Some("default_claude_max_20x")
    })
}

fn billing_access() -> bool {
    available() && usage_credits::manages_own_credits(usage_credits::plan().as_deref())
}

fn offers(paths: &[String], path: &str) -> bool {
    paths.iter().any(|offered| offered == path)
}

fn refused(store: &Limits) -> bool {
    store.status == "rejected" && store.resets_at.is_some() && !store.is_using_overage
}

fn credits_only(store: &Limits) -> bool {
    store.status == "rejected"
        && store.error_code.as_deref() == Some("credits_required")
        && store.rate_limit_type.as_deref().is_none_or(|kind| kind == "overage")
}

fn upsell_shown() -> bool {
    available() && !crate::rate_limits::current().daily_cap_paused
}

fn credits_offered(paths: Option<&[String]>) -> bool {
    usage_credits::enabled() && paths.is_none_or(|paths| offers(paths, "overage"))
}

fn opens_menu(store: &Limits) -> bool {
    let paths = store.upgrade_paths.as_deref();
    let offered = if credits_only(store) {
        upsell_shown() && credits_offered(paths)
    } else {
        let upsell = upsell_shown()
            && match paths {
                Some(paths) => {
                    (offers(paths, "upgrade_plan") && crate::account_commands::upgrade_enabled())
                        || (offers(paths, "overage") && usage_credits::enabled())
                }
                None => !max_20x(),
            };
        upsell || auto_resume::eligible(store)
    };
    offered
        && !matches!(auto_resume::phase(), Phase::Armed { .. })
        && !store.resets_at.is_some_and(auto_resume::armed_for)
        && refused(store)
}

fn hint_text(store: &Limits, text: &str) -> Option<String> {
    let paths = store.upgrade_paths.as_deref();
    if credits_only(store) {
        let shown = upsell_shown()
            && crate::bridge::repl::connected()
            && !text.contains("/usage-credits")
            && billing_access()
            && credits_offered(paths);
        return shown.then(|| "/usage-credits to finish what you\u{2019}re working on.".to_string());
    }
    if !upsell_shown() {
        return None;
    }
    let credits = usage_credits::enabled() && !paths.is_some_and(|paths| !offers(paths, "overage"));
    let text = if max_20x() {
        if credits { "/usage-credits to finish what you\u{2019}re working on." } else { "/login to switch to an API usage-billed account." }
    } else if usage_credits::organization_plan() {
        if !credits {
            return Some(format!("Your admin can enable extra usage at {}.", usage_credits::ADMIN_URL));
        }
        if billing_access() { "/usage-credits to finish what you\u{2019}re working on." } else { "/usage-credits to request more usage from your admin." }
    } else if paths.is_some_and(|paths| !offers(paths, "upgrade_plan")) || !crate::account_commands::upgrade_enabled() {
        if !credits {
            return None;
        }
        "/usage-credits to finish what you\u{2019}re working on."
    } else if credits {
        "/upgrade or /usage-credits to finish what you\u{2019}re working on."
    } else {
        "/upgrade to increase your usage limit."
    };
    Some(text.to_string())
}

fn stop_label(usage_based: bool, credits: bool) -> &'static str {
    if usage_based || credits { "Stop" } else { "Stop and wait for limit to reset" }
}

fn wait_copy(resets_at: Option<f64>, passed: bool) -> (String, String) {
    if passed {
        return ("Wait here, then continue automatically shortly".into(), "shortly".into());
    }
    match resets_at.and_then(|at| quota_state::reset_time(at, false, true, false)) {
        Some(at) => (format!("Wait here, then continue automatically at {at}"), format!("at {at}")),
        None => (
            "Wait here, then continue automatically when the limit resets".into(),
            "when your usage limit resets".into(),
        ),
    }
}

fn reset_passed(resets_at: Option<f64>) -> bool {
    resets_at.is_some_and(|at| at * 1000.0 <= quota_state::now_ms())
}

fn waitable() -> Option<Limits> {
    Some(quota_state::current()).filter(auto_resume::eligible)
}

fn rows(credits: bool) -> Vec<Row> {
    let store = quota_state::current();
    let paths = store.upgrade_paths.as_deref();
    let usage = usage_based();
    let organization = usage_credits::organization_plan();
    let mut offered = Vec::new();
    if usage_credits::enabled() && paths.is_none_or(|paths| offers(paths, "overage")) {
        let noun = if usage { "usage" } else { "usage credits" };
        let mut disabled = false;
        let label = if organization && !billing_access() {
            match ASKED.lock().unwrap_or_else(|error| error.into_inner()).as_ref().filter(|_| one_step()).map(|(check, _)| check) {
                Some(Check::Message { page: Some(page), .. }) => admin_request::page_label(page),
                Some(Check::Message { value, .. }) => {
                    disabled = true;
                    value.clone()
                }
                _ => ask_label(),
            }
        } else {
            let funded = account_value("hasExtraUsageEnabled") == Some(Value::Bool(true));
            let label = if funded { format!("Add funds to continue with {noun}") } else { format!("Switch to {noun}") };
            match crate::offer_store::menu_suffix().filter(|_| !usage) {
                Some(suffix) => format!("{label} \u{b7} {suffix}"),
                None => label,
            }
        };
        offered.push(Row { label, choice: Choice::ExtraUsage, disabled });
    }
    let upgrade = match paths {
        Some(paths) => offers(paths, "upgrade_plan") && crate::account_commands::upgrade_enabled(),
        None => !max_20x() && !organization && crate::account_commands::upgrade_enabled(),
    };
    if upgrade {
        offered.push(Row { label: "Upgrade your plan".into(), choice: Choice::Upgrade, disabled: false });
    }
    let cancel = Row { label: stop_label(usage, credits).into(), choice: Choice::Cancel, disabled: false };
    let wait = if auto_resume::waiting() {
        Some(Row { label: "Don\u{2019}t continue automatically".into(), choice: Choice::CancelAutoResume, disabled: false })
    } else {
        waitable().map(|limits| Row {
            label: wait_copy(limits.resets_at, reset_passed(limits.resets_at)).0,
            choice: Choice::AutoResume,
            disabled: false,
        })
    };
    let offers_first = usage_credits::truthy(crate::config::growthbook_feature("tengu_jade_anvil_4").as_ref()) && !one_step();
    let mut rows = Vec::new();
    if offers_first {
        rows.append(&mut offered);
    }
    rows.push(cancel);
    rows.extend(wait);
    rows.append(&mut offered);
    rows
}

fn values(rows: &[Row]) -> String {
    rows.iter().map(|row| row.choice.value()).collect::<Vec<_>>().join(" ")
}

impl Dialog {
    fn new() -> Dialog {
        let credits = credits_only(&quota_state::current());
        let rows = rows(credits);
        let focus = rows.first().map_or(Choice::Cancel, |row| row.choice);
        Dialog {
            focus,
            shown: values(&rows),
            changed_at: None,
            refused_at: None,
            offer_retried: false,
            focus_at: (focus == Choice::ExtraUsage).then(Instant::now),
            typed: false,
            asked: false,
            pending: None,
            credits,
        }
    }

    fn cursor(&self, rows: &[Row]) -> usize {
        rows.iter().position(|row| row.choice == self.focus).unwrap_or(0)
    }

    fn observe(&mut self, rows: &[Row]) -> bool {
        let shown = values(rows);
        if shown == self.shown {
            return false;
        }
        self.shown = shown;
        self.changed_at = Some(Instant::now());
        if !rows.iter().any(|row| row.choice == self.focus) {
            self.focus = rows.first().map_or(Choice::Cancel, |row| row.choice);
        }
        true
    }

    fn refuse(&mut self) -> bool {
        let now = Instant::now();
        let recent = |at: Option<Instant>| at.is_some_and(|at| now.duration_since(at) < GUARD);
        if recent(self.changed_at) || recent(self.refused_at) {
            self.refused_at = Some(now);
            return true;
        }
        false
    }

    pub(super) fn lines(&self, width: usize, theme: &super::markdown::Theme) -> Vec<Line<'static>> {
        if let Some(message) = self.pending {
            let mut out = head(width, "Request more usage", theme.suggestion);
            out.push(Line::default());
            out.push(Line::from(vec![Span::raw("  "), Span::raw(message)]));
            return out;
        }
        let rows = rows(self.credits);
        let cursor = self.cursor(&rows);
        let accent = Style::default().fg(theme.suggestion);
        let mut out = head(width, TITLE, theme.suggestion);
        out.push(Line::default());
        for (index, row) in rows.iter().enumerate() {
            let focused = index == cursor;
            out.push(Line::from(vec![
                Span::raw("  "),
                if focused { Span::styled("\u{276f}", accent) } else { Span::raw(" ") },
                Span::raw(" "),
                Span::styled(format!("{}. ", index + 1), theme.dim_style()),
                Span::styled(row.label.clone(), if row.disabled { theme.dim_style() } else if focused { accent } else { Style::default() }),
            ]));
        }
        out.push(Line::default());
        out.push(hint(&crate::keybindings::confirm_guide(), theme));
        out
    }
}

pub(super) fn open(app: &mut App) {
    let mut dialog = Dialog::new();
    retry_offer(&mut dialog);
    *ASKED.lock().unwrap_or_else(|error| error.into_inner()) = None;
    *SENT.lock().unwrap_or_else(|error| error.into_inner()) = None;
    if one_step() {
        tokio::spawn(async {
            let check = admin_request::member_check(true, false).await;
            *ASKED.lock().unwrap_or_else(|error| error.into_inner()) = Some((check, Instant::now()));
        });
    }
    app.misc_panel = Some(MiscPanel::RateLimitOptions(dialog));
}

fn retry_offer(dialog: &mut Dialog) {
    if !dialog.offer_retried && crate::offer_store::failed() {
        dialog.offer_retried = crate::offer_store::retry_at_wall(&quota_state::current());
    }
}

pub(super) fn service(app: &mut App) {
    let Some(MiscPanel::RateLimitOptions(dialog)) = app.misc_panel.as_mut() else { return };
    if dialog.pending.is_some() {
        if let Some(text) = SENT.lock().unwrap_or_else(|error| error.into_inner()).take() {
            finish(app, Some(text));
        }
        return;
    }
    retry_offer(dialog);
    if dialog.observe(&rows(dialog.credits)) {
        app.repin();
    }
}

fn finish(app: &mut App, result: Option<String>) {
    app.misc_panel = None;
    match result {
        Some(text) => {
            memory_panel::record_local(app, COMMAND, &text);
            app.items.push(UiItem::DialogResult(text));
        }
        None => {
            if matches!(app.items.last(), Some(UiItem::User(text)) if text.starts_with('/')) {
                app.items.pop();
            }
        }
    }
    app.repin();
}

pub(super) fn key(app: &mut App, key: KeyEvent) -> Option<bool> {
    let Some(MiscPanel::RateLimitOptions(dialog)) = app.misc_panel.as_mut() else { return None };
    let rows = rows(dialog.credits);
    dialog.observe(&rows);
    // While the request goes out nothing answers; the page's frame closes
    // on Esc.
    if let Some(message) = dialog.pending {
        if key.code == KeyCode::Esc && message == OPENING {
            finish(app, None);
        }
        return None;
    }
    if matches!(key.code, KeyCode::Char(_)) && !key.modifiers.contains(KeyModifiers::CONTROL) {
        dialog.typed = true;
    }
    let plain = !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER);
    let cursor = dialog.cursor(&rows);
    let count = rows.len();
    let picked = match super::panel::select_code(key.code) {
        KeyCode::Esc => {
            finish(app, None);
            return None;
        }
        KeyCode::Up if count > 0 => {
            dialog.focus = rows[(cursor + count - 1) % count].choice;
            dialog.focus_at = (dialog.focus == Choice::ExtraUsage).then(Instant::now);
            None
        }
        KeyCode::Down if count > 0 => {
            dialog.focus = rows[(cursor + 1) % count].choice;
            dialog.focus_at = (dialog.focus == Choice::ExtraUsage).then(Instant::now);
            None
        }
        KeyCode::Enter => rows.get(cursor).filter(|row| !row.disabled).map(|row| row.choice),
        KeyCode::Char(digit @ '1'..='9') if plain => rows.get(digit as usize - '1' as usize).filter(|row| !row.disabled).map(|row| row.choice),
        _ => None,
    };
    let Some(choice) = picked else {
        app.repin();
        return None;
    };
    if dialog.refuse() {
        return None;
    }
    match choice {
        Choice::ExtraUsage if one_step() => {
            if dialog.asked {
                return None;
            }
            dialog.asked = true;
            let asked = ASKED.lock().unwrap_or_else(|error| error.into_inner()).clone();
            match ask_step(asked, dialog.typed, dialog.focus_at, Instant::now()) {
                AskStep::Send(extra_usage) => {
                    dialog.pending = Some(SENDING);
                    tokio::spawn(async move {
                        let filed = admin_request::file(extra_usage.as_ref(), None).await;
                        *SENT.lock().unwrap_or_else(|error| error.into_inner()) = Some(filed.value);
                    });
                }
                AskStep::Page(page, open) => {
                    dialog.pending = Some(OPENING);
                    tokio::spawn(async move {
                        let text = admin_request::open_page(&page, open).await;
                        *SENT.lock().unwrap_or_else(|error| error.into_inner()) = Some(text);
                    });
                }
                AskStep::Flow => return Some(false),
            }
            app.repin();
        }
        Choice::ExtraUsage => return Some(false),
        Choice::Upgrade => return Some(true),
        Choice::AutoResume => {
            let armed = waitable().filter(auto_resume::arm_from_dialog);
            let result = armed.map(|limits| {
                let (_, phrase) = wait_copy(limits.resets_at, reset_passed(limits.resets_at));
                format!(
                    "Claude Code will continue automatically {phrase}. Keep this session open; it may still pause for permission prompts. Press esc to cancel the wait."
                )
            });
            finish(app, result);
        }
        Choice::CancelAutoResume => {
            app.cancel_auto_resume(Cancel::Dialog);
            finish(app, Some(WAIT_CANCELLED.into()));
        }
        Choice::Cancel => {
            if auto_resume::continuation_queued() || auto_resume::phase() == Phase::Stale {
                app.cancel_auto_resume(Cancel::Dialog);
                finish(app, Some(WAIT_CANCELLED.into()));
            } else {
                finish(app, None);
            }
        }
    }
    None
}

impl App {
    pub(super) fn limit_message_arrived(&mut self) {
        if let Some(limits) = auto_resume::take_refusal() {
            auto_resume::auto_arm(&limits, &self.cwd, &self.model);
            crate::offer_store::ask_at_wall(&limits);
        }
        let Some(UiItem::ApiError(text, _)) = self.items.last() else { return };
        if !is_limit_line(text) {
            return;
        }
        let shown = Shown { index: self.items.len() - 1, text: text.clone(), opened: false, resets_at: None };
        let store = quota_state::current();
        let opened = opens_menu(&store) && self.open_rate_limit_options(&store);
        SHOWN.lock().unwrap_or_else(|error| error.into_inner()).push(Shown { opened, resets_at: store.resets_at, ..shown });
    }

    fn open_rate_limit_options(&mut self, store: &Limits) -> bool {
        let key = store.resets_at.map(f64::to_bits);
        let mut opened = AUTO_OPENED.lock().unwrap_or_else(|error| error.into_inner());
        if opened.contains(&key) {
            return false;
        }
        if auto_resume::active() {
            opened.insert(key);
            return false;
        }
        if auto_resume::host_blocks() {
            return false;
        }
        opened.insert(key);
        let id = uuid::Uuid::new_v4().to_string();
        self.context_queue.push_back(QueuedInput::Local(format!("/{COMMAND}"), id, None));
        self.repin();
        true
    }

    pub(super) fn limit_message_lines(&self, index: Option<usize>, text: &str, width: usize) -> Vec<Line<'static>> {
        let theme = &self.theme;
        let store = quota_state::current();
        let (opened, first_resets_at) = match index {
            Some(index) => {
                let mut shown = SHOWN.lock().unwrap_or_else(|error| error.into_inner());
                let found = shown.iter().find(|shown| shown.index == index && shown.text == text).map(|shown| (shown.opened, shown.resets_at));
                found.unwrap_or_else(|| {
                    shown.push(Shown { index, text: text.to_string(), opened: false, resets_at: store.resets_at });
                    (false, store.resets_at)
                })
            }
            None => (false, store.resets_at),
        };
        let cap = width.saturating_sub(GUTTER).max(1);
        let mut rows = wrap_styled(vec![Span::styled(text.to_string(), Style::default().fg(theme.error))], cap, cap, "", "", theme);
        let mut dim = |text: String| {
            rows.extend(wrap_styled(vec![Span::styled(text, theme.dim_style())], cap, cap, "", "", theme));
        };
        if !auto_resume::waiting() && !opened {
            if let Some(text) = hint_text(&store, text) {
                dim(text);
            }
        }
        let offer_line = if credits_only(&store) {
            !opened
        } else {
            refused(&store)
                && store.resets_at.map(f64::to_bits) == first_resets_at.map(f64::to_bits)
                && auto_resume::phase() != Phase::Stale
                && usage_credits::enabled()
                && !store.upgrade_paths.as_deref().is_some_and(|paths| !offers(paths, "overage"))
                && !opened
        };
        if let Some(text) = crate::offer_store::limit_hint().filter(|_| offer_line) {
            dim(text);
        }
        rows.into_iter()
            .enumerate()
            .map(|(row, line)| {
                let gutter = if row == 0 { Span::styled("  \u{23bf} \u{a0}", theme.dim_style()) } else { Span::raw(" ".repeat(GUTTER)) };
                let mut spans = vec![gutter];
                spans.extend(line.spans);
                Line::from(spans)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limit_lines_are_recognised() {
        assert!(is_limit_line("You've hit your session limit \u{b7} resets 3pm"));
        assert!(is_limit_line("Opus 5 requires usage credits. Run /usage-credits"));
        assert!(is_limit_line("Sonnet requires usage credits."));
        assert!(!is_limit_line("API Error: 429 rate limited"));
        assert!(!is_limit_line("Opus \u{b7} 5 requires usage credits."));
    }

    #[test]
    fn wait_copy_follows_the_reset() {
        assert_eq!(wait_copy(None, false).1, "when your usage limit resets");
        assert_eq!(wait_copy(Some(1.0e9), true).0, "Wait here, then continue automatically shortly");
    }

    #[test]
    fn a_model_that_needs_usage_credits_is_a_credits_only_refusal() {
        let refusal = |kind: Option<&str>, code: Option<&str>| Limits {
            status: "rejected".into(),
            rate_limit_type: kind.map(str::to_string),
            error_code: code.map(str::to_string),
            resets_at: Some(2.0e9),
            ..Limits::default()
        };
        assert!(credits_only(&refusal(None, Some("credits_required"))));
        assert!(credits_only(&refusal(Some("overage"), Some("credits_required"))));
        assert!(!credits_only(&refusal(Some("seven_day_overage_included"), Some("credits_required"))));
        assert!(!credits_only(&refusal(Some("five_hour"), Some("credits_required"))));
        assert!(!credits_only(&refusal(None, None)));
        assert!(!credits_only(&Limits { status: "allowed".into(), ..refusal(None, Some("credits_required")) }));
        assert_eq!(stop_label(false, true), "Stop");
        assert_eq!(stop_label(true, false), "Stop");
        assert_eq!(stop_label(false, false), "Stop and wait for limit to reset");
    }

    #[test]
    fn the_admin_ask_goes_out_in_one_step_once_the_row_has_settled() {
        let start = Instant::now();
        let later = start + Duration::from_millis(300);
        let confirm = |pool: Option<&str>, checked: bool| Check::Confirm {
            extra_usage: Some(serde_json::json!({"is_enabled": false})),
            checked,
            pool_group: pool.map(str::to_string),
        };
        assert_eq!(
            ask_step(Some((confirm(None, true), start)), false, Some(start), later),
            AskStep::Send(Some(serde_json::json!({"is_enabled": false})))
        );
        assert_eq!(ask_step(Some((confirm(None, true), start)), false, Some(start), start + Duration::from_millis(100)), AskStep::Flow);
        assert_eq!(ask_step(Some((confirm(None, true), start)), true, Some(start), later), AskStep::Flow);
        assert_eq!(ask_step(Some((confirm(None, false), start)), false, Some(start), later), AskStep::Flow);
        assert_eq!(ask_step(Some((confirm(Some("group"), true), start)), false, Some(start), later), AskStep::Flow);
        assert_eq!(ask_step(None, false, Some(start), later), AskStep::Flow);
        let page = admin_request::RequestPage { href: "https://requests.example.com/usage".into(), host: "requests.example.com".into() };
        let message = Check::Message { value: "Usage credit requests are turned off for your organization.".into(), reason: Some("requests_off"), page: Some(page.clone()) };
        assert_eq!(ask_step(Some((message.clone(), start)), false, Some(start), later), AskStep::Page(page.clone(), true));
        assert_eq!(ask_step(Some((message, start)), true, Some(start), later), AskStep::Page(page, false));
    }

    #[test]
    fn the_request_under_way_draws_its_own_frame() {
        use ratatui::widgets::{Paragraph, Widget};
        let mut dialog = Dialog {
            focus: Choice::ExtraUsage,
            shown: String::new(),
            changed_at: None,
            refused_at: None,
            offer_retried: false,
            focus_at: None,
            typed: false,
            asked: true,
            pending: Some(SENDING),
            credits: false,
        };
        let theme = super::super::markdown::Theme::for_name("dark");
        let screen = |dialog: &Dialog| {
            let lines = dialog.lines(60, &theme);
            let area = ratatui::layout::Rect::new(0, 0, 60, lines.len() as u16);
            let mut buffer = ratatui::buffer::Buffer::empty(area);
            Paragraph::new(lines).render(area, &mut buffer);
            (0..area.height).map(|y| (0..area.width).map(|x| buffer[(x, y)].symbol()).collect::<String>().trim_end().to_string()).collect::<Vec<_>>()
        };
        let shown = screen(&dialog);
        assert!(shown.iter().any(|row| row.contains("Request more usage")), "{shown:?}");
        assert!(shown.contains(&"  Sending request to your admin\u{2026}".to_string()), "{shown:?}");
        dialog.pending = Some(OPENING);
        assert!(screen(&dialog).contains(&"  Opening your browser\u{2026}".to_string()));
    }
}
