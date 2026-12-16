use std::sync::Mutex;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TurnedOff {
    Managed,
    Shell,
    Settings,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Settled {
    NotAsked { turned_off_in: Option<TurnedOff> },
    Refused(String),
    On { source: &'static str },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Veto {
    Provider,
    Headless { first_party_at_start: bool },
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Principal {
    pub read: bool,
    pub id: String,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Account {
    pub account_uuid: Option<String>,
    pub organization_uuid: Option<String>,
    pub subscription_type: Option<String>,
    pub rate_limit_tier: Option<String>,
}

#[derive(Clone, Debug)]
pub struct HeadlessLaunch {
    pub inputs: super::startup::Inputs,
}

#[derive(Default)]
pub struct Kept {
    pub reviewed: bool,
    pub policy_principal: Option<Principal>,
    pub asked_in: Option<&'static str>,
    pub restarted: bool,
    pub restarted_from: Option<String>,
    pub headless_launch: Option<HeadlessLaunch>,
    pub signed_in_as: Option<Account>,
}

#[derive(Default)]
pub struct Core {
    pub settled: Option<Settled>,
    pub open: bool,
    pub marked_by_code_tab: bool,
    pub veto: Option<Veto>,
    pub accepted: bool,
    pub kept: Kept,
    pub model: Option<String>,
    pub engine_checked: bool,
    pub foresee: Option<Foresee>,
    pub pinned_off: Option<bool>,
    pub recorded: Option<super::resume::Recorded>,
    pub pending_row: Option<serde_json::Value>,
    pub leaving: Option<Leaving>,
    pub held_notices: Vec<String>,
}

/// A resumed conversation that used the mode, waiting for its next reply to
/// move to the ordinary tools: the model's reminder, and the `repl-mode` row
/// that marks the move.
pub struct Leaving {
    pub reminder: String,
    pub row: Option<serde_json::Value>,
}

#[derive(Clone)]
pub struct Foresee {
    pub headless: bool,
    pub restricted: bool,
    pub disallowed_tools: Vec<String>,
    pub base_tools: Vec<String>,
    pub sources: Vec<(String, serde_json::Value)>,
    pub session_model: String,
    pub default_model: String,
    pub thin_client: bool,
    pub teammate: bool,
    pub resuming: bool,
    pub worker_or_spare: bool,
}

static CORE: Mutex<Option<Core>> = Mutex::new(None);

pub fn with<R>(f: impl FnOnce(&mut Core) -> R) -> R {
    f(core().get_or_insert_with(Core::default))
}

fn core() -> std::sync::MutexGuard<'static, Option<Core>> {
    CORE.lock().unwrap_or_else(|error| error.into_inner())
}

pub fn settled() -> Settled {
    with(|core| core.settled.clone().unwrap_or(Settled::NotAsked { turned_off_in: None }))
}

pub fn settle(state: Settled) {
    with(|core| {
        if core.settled.is_some() {
            return;
        }
        core.accepted = matches!(state, Settled::On { .. });
        core.settled = Some(state);
        core.open = false;
    });
}

pub fn withdraw(why: &str) -> bool {
    with(|core| {
        if !matches!(core.settled, Some(Settled::On { .. })) {
            return false;
        }
        core.settled = Some(Settled::Refused(why.to_string()));
        core.accepted = false;
        true
    })
}

pub fn open_dialog() {
    with(|core| core.open = core.settled.is_none());
}

pub fn dialog_open() -> bool {
    with(|core| core.open)
}

pub fn not_refused() -> bool {
    with(|core| matches!(core.settled, None | Some(Settled::On { .. })))
}

pub fn accepted() -> bool {
    with(|core| core.accepted)
}

pub fn mark_by_code_tab() {
    with(|core| core.marked_by_code_tab = true);
}

pub fn marked_by_code_tab() -> bool {
    with(|core| core.marked_by_code_tab)
}

#[cfg(test)]
pub static TEST_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
pub fn reset() {
    *CORE.lock().unwrap_or_else(|error| error.into_inner()) = None;
}
