use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Mutex;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::text::Line;
use serde_json::Value;

use super::markdown::Theme;
use super::permission_dialog::{Body, Choice, Dialog, DialogState, Effect, KeyOutcome, Seg};
use crate::agent::{PermissionResponse, PermissionUpdate};
use crate::editor_edits::Source;
use crate::permissions::{Decision, PermissionPolicy};
use crate::sandbox::network::{self, Answer, Asks};
use crate::sandbox::Policy;

const TITLE: &str = "Network request outside of sandbox";
const QUESTION: &str = "Do you want to allow this connection?";

fn destination(policy: &Policy, user_enabled: bool) -> Option<Source> {
    if policy.managed_domains_only {
        return None;
    }
    if !policy.allow_unsandboxed || policy.strict_allowlist {
        return user_enabled.then_some(Source::User);
    }
    Some(Source::Local)
}

fn displayable(host: &str) -> bool {
    !host.trim().is_empty() && !host.chars().any(char::is_control) && bun_width::width(host) <= 80
}

pub(super) struct Open {
    host: String,
    port: u16,
    rule: Option<(String, Source)>,
    state: DialogState,
}

fn seg(text: impl Into<String>, bold: bool) -> Seg {
    Seg { text: text.into(), bold, dim: false }
}

impl Open {
    fn new(host: String, port: u16, policy: &Policy, user_enabled: bool) -> Open {
        let rule = destination(policy, user_enabled)
            .filter(|_| !network::unpromptable(&host) && displayable(&host))
            .map(|source| (format!("WebFetch(domain:{})", network::rule_host(&host)), source));
        let mut choices = vec![Choice { label: vec![seg("Yes", false)], note: None, effect: Effect::Once, amend: None }];
        if let Some((rule, source)) = &rule {
            let mut label = vec![seg("Yes, and don't ask again for ", false), seg(host.clone(), true)];
            if *source == Source::User {
                label.push(seg(" in any project (user settings)", false));
            }
            choices.push(Choice {
                label,
                note: None,
                effect: Effect::Grant(vec![PermissionUpdate::AddRules { behavior: Decision::Allow, rules: vec![rule.clone()], persist: true }]),
                amend: None,
            });
        }
        choices.push(Choice {
            label: vec![seg("No, and tell MikMik what to do differently ", false), seg("(esc)", true)],
            note: None,
            effect: Effect::Reject,
            amend: None,
        });
        let dialog = Dialog {
            title: TITLE.to_string(),
            framed_margins: true,
            subtitle: None,
            body: Body::Host(host.clone()),
            reason: None,
            warning: None,
            question: vec![seg(QUESTION, false)],
            choices,
            footer: false,
            cycle_choice: None,
        };
        let state = DialogState::new(dialog, super::permission_dialog::Unwanted::offer());
        Open { host, port, rule, state }
    }
}

fn sync(asks: &Asks, open: &mut Option<Open>, policy: &Policy, user_enabled: bool) {
    match asks.front() {
        None => *open = None,
        Some((host, port)) => {
            if open.as_ref().is_some_and(|current| current.host == host && current.port == port) {
                return;
            }
            *open = Some(Open::new(host, port, policy, user_enabled));
        }
    }
}

fn answer_key(open: &mut Open, key: KeyEvent) -> Option<(Answer, Option<(String, Source)>)> {
    let KeyOutcome::Decided { response, .. } = open.state.key(key) else { return None };
    Some(match response {
        PermissionResponse::Allow { updates, .. } if !updates.is_empty() => (Answer::Allow { persist: true }, open.rule.clone()),
        PermissionResponse::Allow { .. } => (Answer::Allow { persist: false }, None),
        _ => (Answer::Deny, None),
    })
}

fn save(rule: &str, source: Source, cwd: &Path, policy: &Mutex<PermissionPolicy>) {
    let wrote = crate::config::edit_permission_setting(cwd, source, "allow", |old| {
        let mut list = old.and_then(Value::as_array).cloned().unwrap_or_default();
        if list.iter().any(|entry| entry.as_str() == Some(rule)) {
            return Ok(None);
        }
        list.push(Value::String(rule.to_string()));
        Ok(Some(Value::Array(list)))
    });
    if let Err(error) = wrote {
        crate::skills::debug_log_line(&format!("[sandbox] could not save {rule}: {error}"));
    }
    let name = if source == Source::User { "userSettings" } else { "localSettings" };
    policy.lock().unwrap_or_else(|error| error.into_inner()).add_rule(&Decision::Allow, rule.to_string(), name);
}

static OPEN: Mutex<Option<Open>> = Mutex::new(None);

fn with_open<T>(run: impl FnOnce(&mut Option<Open>) -> T) -> T {
    let mut open = OPEN.lock().unwrap_or_else(|error| error.into_inner());
    if Asks::global().answered.load(Ordering::SeqCst) {
        sync(Asks::global(), &mut open, &Policy::session(), crate::config::setting_source_enabled("userSettings"));
    } else {
        *open = None;
    }
    run(&mut open)
}

pub(super) struct Mount;

impl Mount {
    pub(super) fn new() -> Mount {
        Asks::global().answered.store(true, Ordering::SeqCst);
        Mount
    }
}

impl Drop for Mount {
    fn drop(&mut self) {
        let asks = Asks::global();
        asks.answered.store(false, Ordering::SeqCst);
        while asks.answer(Answer::Deny).is_some() {}
        *OPEN.lock().unwrap_or_else(|error| error.into_inner()) = None;
    }
}

pub(super) fn open() -> bool {
    with_open(|open| open.is_some())
}

pub(super) fn host() -> Option<String> {
    with_open(|open| open.as_ref().map(|open| open.host.clone()))
}

pub(super) fn lines(width: u16, rows: u16, theme: &Theme) -> Option<Vec<Line<'static>>> {
    with_open(|open| open.as_ref().map(|open| open.state.lines(width, rows, theme)))
}

pub(super) fn key(key: KeyEvent, cwd: &Path, policy: &Mutex<PermissionPolicy>) -> bool {
    if key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c' | 'd')) {
        return false;
    }
    let decided = with_open(|open| {
        let current = open.as_mut()?;
        let decided = answer_key(current, key);
        if decided.is_some() {
            *open = None;
        }
        Some(decided)
    });
    let Some(decided) = decided else { return false };
    if let Some((answer, rule)) = decided {
        if let Some((rule, source)) = rule {
            save(&rule, source, cwd, policy);
        }
        Asks::global().answer(answer);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn text(open: &Open) -> Vec<String> {
        let theme = Theme::for_name_with_color_level("dark", 3);
        open.state.lines(100, 40, &theme).iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>().trim_end().to_string()).collect()
    }

    #[test]
    fn the_ask_reads_as_the_reference_and_offers_a_local_rule() {
        let policy = Policy::default();
        let open = Open::new("api.example.com".into(), 443, &policy, true);
        let rows = text(&open);
        assert_eq!(rows[1], " Network request outside of sandbox");
        assert!(rows.contains(&" Host: api.example.com".to_string()), "{rows:?}");
        let question = rows.iter().position(|row| row == " Do you want to allow this connection?").expect("question");
        assert_eq!(
            &rows[question + 1..],
            [
                " ❯ 1. Yes",
                "   2. Yes, and don't ask again for api.example.com",
                "   3. No, and tell MikMik what to do differently (esc)",
                "",
            ]
        );
        assert_eq!(open.rule, Some(("WebFetch(domain:api.example.com)".into(), Source::Local)));
    }

    #[test]
    fn the_rule_row_follows_where_the_reference_may_save_it() {
        let strict = Policy { strict_allowlist: true, ..Policy::default() };
        let open = Open::new("Example.COM".into(), 443, &strict, true);
        assert_eq!(open.rule, Some(("WebFetch(domain:example.com)".into(), Source::User)));
        assert!(text(&open).iter().any(|row| row.ends_with("don't ask again for Example.COM in any project (user settings)")));
        assert_eq!(Open::new("example.com".into(), 443, &strict, false).rule, None, "user settings off: no row");
        let managed = Policy { managed_domains_only: true, ..Policy::default() };
        let open = Open::new("example.com".into(), 443, &managed, true);
        assert_eq!(open.rule, None);
        assert_eq!(open.state.dialog.choices.len(), 2);
    }

    #[test]
    fn answers_go_back_to_the_oldest_ask_and_esc_refuses() {
        let asks = Asks::default();
        let policy = Policy::default();
        let mut open = None;
        let first = asks.ask("one.example", 443);
        let second = asks.ask("two.example", 80);
        sync(&asks, &mut open, &policy, true);
        assert_eq!(open.as_ref().map(|open| open.host.as_str()), Some("one.example"));
        let decided = answer_key(open.as_mut().unwrap(), press(KeyCode::Char('2')));
        let (answer, rule) = decided.expect("2 picks the rule row");
        assert_eq!(answer, Answer::Allow { persist: true });
        assert_eq!(rule, Some(("WebFetch(domain:one.example)".into(), Source::Local)));
        asks.answer(answer);
        assert_eq!(first.recv(), Ok(Answer::Allow { persist: true }));
        assert!(asks.session_allowed().contains("one.example"));
        sync(&asks, &mut open, &policy, true);
        assert_eq!(open.as_ref().map(|open| (open.host.as_str(), open.port)), Some(("two.example", 80)));
        assert!(answer_key(open.as_mut().unwrap(), press(KeyCode::Down)).is_none());
        let (answer, rule) = answer_key(open.as_mut().unwrap(), press(KeyCode::Esc)).expect("esc decides");
        assert_eq!((answer, rule), (Answer::Deny, None));
        asks.answer(answer);
        assert_eq!(second.recv(), Ok(Answer::Deny));
        sync(&asks, &mut open, &policy, true);
        assert!(open.is_none());
    }
}
