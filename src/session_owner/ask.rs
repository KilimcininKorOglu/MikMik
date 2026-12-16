use std::sync::{LazyLock, Mutex};

use serde_json::{json, Value};

use super::hold::Hold;
use super::{marked, resume_how, same, Owner, World, CURRENT_ACCOUNT, NOT_OPENED};

pub(crate) const DISABLE_ENV: &str = "CLAUDE_CODE_DISABLE_ACCOUNT_DIALOG";

const PRINT_ROLLOUT: &str = "tengu_joyful_melody";

const MOVES_KEY: &str = "approvedAccountMoves";

fn asks_here() -> bool {
    !crate::env_registry::env_bool(DISABLE_ENV) && !crate::builtin_agents::print_mode() && !crate::bg_rv::background_session()
}

pub(crate) fn dialog_on() -> bool {
    asks_here() && crate::config::growthbook_feature("tengu_serene_hammock").as_ref().is_some_and(crate::flags::truthy)
}

pub(crate) fn profile_dialog_on() -> bool {
    asks_here() && crate::flags::on("tengu_snuggly_meadow")
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Question {
    pub(crate) started: Option<String>,
    pub(crate) now: String,
    pub(crate) differs_by: &'static str,
    pub(crate) can_change_login: bool,
    pub(crate) can_copy: bool,
    pub(crate) can_remember: bool,
    pub(crate) note: Option<String>,
    pub(crate) kept: bool,
    pub(crate) signed_in: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Check {
    Clear,
    Open(Question),
    StillOpen,
}

fn move_key(owner: Option<&Owner>, now: Option<&Owner>) -> Option<String> {
    let (owner, now) = (owner?, now?);
    if owner.via() != Some("login") || now.via() != Some("login") {
        return None;
    }
    Some([owner, now].map(|who| format!("login:{}:{}", who.account(), who.org().unwrap_or(""))).join(">"))
}

impl World {
    fn move_approved(&self, owner: Option<&Owner>, now: Option<&Owner>) -> bool {
        move_key(owner, now).is_some_and(|key| self.approved.as_ref().and_then(|moves| moves.get(&key)) == Some(&Value::Bool(true)))
    }

    fn movable(&self, owner: Option<&Owner>, now: Option<&Owner>) -> bool {
        move_key(owner, now).is_some() && !self.holds(owner) && !self.kept
    }

    fn profile_outside(&self, owner: Option<&Owner>) -> Option<bool> {
        let owner = owner?;
        if !self.profile_dialog || !self.profile_usable {
            return None;
        }
        let profile = self.profile.as_ref()?;
        Some(
            owner.via() == Some("login")
                || match profile.org_set() {
                    Some(org) => Some(org.to_string()) != owner.org_lower(),
                    None => !owner.stands_in(),
                },
        )
    }

    fn profile_holds(&self, owner: &Owner) -> bool {
        self.profile_dialog && !owner.api_credential() && owner.via() != Some("console") && self.profile_outside(Some(owner)) == Some(true)
    }

    fn copy_kept_apart(&self, owner: &Owner, now: Option<&Owner>) -> bool {
        now.is_some_and(|now| {
            !(self.holds(Some(owner)) && self.outside(Some(owner), Some(now))) && !self.mismatched(&marked(now, Some(owner), &self.marks), Some(now))
        })
    }

    fn note(&self, owner: &Owner, copy: bool, change_login: bool) -> Option<String> {
        let kept = self.under_mark(owner).then(|| {
            if owner.restricted().is_some() {
                format!(
                    "This session has been in an organization that keeps conversations for a limited time, and on another sign-in its history may be kept longer{}.",
                    if copy { "" } else { ", so it continues only on a sign-in to that organization" }
                )
            } else {
                format!(
                    "Your current organization keeps conversations for a limited time, so this session {}.",
                    if copy { "can continue here only in a copy, and the original won't get the new work" } else { "can't continue on this sign-in" }
                )
            }
        });
        (owner.stands_in() || kept.is_some() || !change_login)
            .then(|| format!("{}To stay on the sign-in that this session started on, resume it {}.", kept.map(|text| format!("{text} ")).unwrap_or_default(), resume_how(owner)))
    }

    fn now_name(&self, now: Option<&Owner>, marks: bool, started: Option<&str>) -> String {
        if let Some(name) = now.filter(|now| now.api_credential() || self.console_key(now)).and_then(|now| self.name_of(now)) {
            return name;
        }
        if marks { self.sign_in_name(started) } else { self.login_name(started) }
    }

    fn with_via(&self, owner: Option<&Owner>) -> Option<Owner> {
        let owner = owner.filter(|owner| owner.via().is_none())?;
        let login = self.login.as_ref()?;
        let via = login.via()?;
        if via == "console" && self.claude_org || self.mismatched(owner, Some(login)) {
            return None;
        }
        let mut fields = owner.0.clone();
        fields.insert("via".into(), json!(via));
        Some(Owner(fields))
    }

    fn api_now(&self, owner: Option<&Owner>) -> Option<Owner> {
        self.api_owner.clone().filter(|api| !(self.holds(owner) && !same(owner, Some(api))))
    }

    pub(super) fn switch_refusal(&self, owner: &Owner, fork: bool, opted_in: bool, rollout: bool) -> Option<String> {
        if let Some(refused) = self.refusal(Some(owner), NOT_OPENED) {
            return Some(refused);
        }
        let marked_owner = self.holds(Some(owner));
        if !marked_owner && (!rollout || opted_in) {
            return None;
        }
        let now = self.api_now(Some(owner)).or_else(|| self.principal());
        if !self.mismatched(owner, now.as_ref()) {
            return None;
        }
        let copy = self.copy_kept_apart(owner, now.as_ref());
        if fork && copy {
            return None;
        }
        let name = self.name_of(owner);
        let using = self.now_name(now.as_ref(), true, name.as_deref());
        let who = name.unwrap_or_else(|| "another account".into());
        let note = self.note(owner, copy, false).unwrap_or_default();
        if marked_owner {
            let advice = if copy {
                "To continue in a copy on the current sign-in, add --fork-session."
            } else {
                "--fork-session can't help here, because a copy needs a sign-in with a known organization."
            };
            return Some(format!("This session belongs to {who}, and this run would send its history using {using}. {note} {advice}"));
        }
        let copy_hint = if copy { " or --fork-session (a copy)" } else { "" };
        Some(format!(
            "This session belongs to {who}, and this run would send its history using {using}. To continue on the current sign-in, add --allow-account-switch (same session){copy_hint}. {note}"
        ))
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Asker {
    flag: bool,
    seen_own: bool,
    asked: Option<Owner>,
    marks_held: bool,
    open: Option<(Option<Owner>, Question)>,
}

pub(crate) enum CopyPlan {
    Nothing,
    Recheck,
    Into { owner: Option<Owner>, now: String },
}

pub(crate) enum Remember {
    Nothing,
    Saved { now: String },
    Unsaved,
    Skipped,
}

impl Asker {
    fn enabled(&mut self, world: &World, owner: Option<&Owner>) -> bool {
        self.flag |= world.dialog;
        self.flag || (owner.is_some() && owner == self.asked.as_ref()) || world.holds(owner) || owner.is_some_and(|owner| world.profile_holds(owner))
    }

    fn marks(&self, world: &World, owner: Option<&Owner>) -> bool {
        self.marks_held || world.named_marks(owner)
    }

    fn now(&self, world: &World, owner: Option<&Owner>, marks: bool) -> Option<Owner> {
        world.api_now(owner).or_else(|| if marks { world.principal() } else { world.login.clone() })
    }

    fn asks(&mut self, world: &World, owner: Option<&Owner>, now: Option<&Owner>) -> bool {
        self.seen_own |= now.is_some_and(|now| !now.stands_in());
        if world.move_approved(owner, now) && world.movable(owner, now) {
            return false;
        }
        let Some(owner) = owner else { return false };
        let asked = self.asked.as_ref() == Some(owner);
        world.other_sign_in(owner, now)
            || (asked && world.mismatched(owner, now))
            || (now.is_none() && world.profile_outside(Some(owner)).unwrap_or((self.seen_own || asked) && world.profile_usable))
    }

    pub(super) fn holds(&mut self, world: &World, owner: Option<&Owner>, require_marks: bool) -> Option<Hold> {
        let marks = self.marks(world, owner);
        if require_marks && !marks || !self.enabled(world, owner) {
            return None;
        }
        if self.open.is_some() {
            return Some(Hold::Other);
        }
        let now = self.now(world, owner, marks);
        if self.asks(world, owner, now.as_ref()) {
            return Some(Hold::Other);
        }
        let ended = owner.is_some_and(|owner| world.owner_login_ended(owner)) || (now.is_none() && owner.is_some() && owner == self.asked.as_ref());
        ended.then_some(Hold::LoginEnded)
    }

    fn close(&mut self) {
        self.open = None;
        self.asked = None;
        self.marks_held = false;
    }

    fn check(&mut self, world: &World, owner: Option<&Owner>) -> Check {
        if !self.enabled(world, owner) {
            self.close();
            return Check::Clear;
        }
        let marks = self.marks(world, owner);
        let now = self.now(world, owner, marks);
        let asks = self.asks(world, owner, now.as_ref());
        let Some(owner) = owner else {
            self.close();
            return Check::Clear;
        };
        if !asks && (now.is_some() || world.profile_outside(Some(owner)).is_some() || !world.claude_ai && !world.profile_usable) {
            self.close();
            return Check::Clear;
        }
        if !asks {
            return if self.open.is_some() { Check::StillOpen } else { Check::Clear };
        }
        let question = Self::question(world, owner, now.as_ref(), marks);
        if self.same_question(owner, now.as_ref().or(world.profile.as_ref()), &question) {
            return Check::StillOpen;
        }
        self.open = Some((now.or_else(|| world.profile.clone()), question.clone()));
        self.asked = Some(owner.clone());
        self.marks_held = marks;
        Check::Open(question)
    }

    fn same_question(&self, owner: &Owner, destination: Option<&Owner>, question: &Question) -> bool {
        self.asked.as_ref() == Some(owner)
            && self.open.as_ref().is_some_and(|(opened, shown)| opened.as_ref() == destination && shown == question)
    }

    // Credentials and policy can change between the UI recheck and committing the choice.
    fn confirmed(&self, world: &World, owner: Option<&Owner>, now: Option<&Owner>, marks: bool) -> Option<Question> {
        let owner = owner?;
        let question = Self::question(world, owner, now, marks);
        self.same_question(owner, now.or(world.profile.as_ref()), &question).then_some(question)
    }

    fn question(world: &World, owner: &Owner, now: Option<&Owner>, marks: bool) -> Question {
        let signed_out = now.is_none() && !world.holds(Some(owner));
        let profile = signed_out && world.profile_outside(Some(owner)).is_some();
        let can_copy = if signed_out { profile } else { !marks || world.copy_kept_apart(owner, now) };
        let can_change_login = !owner.api_credential()
            && !now.is_some_and(Owner::api_credential)
            && if marks {
                signed_out
                    || now.is_some_and(|now| {
                        !owner.stands_in() && (!now.stands_in() || now.account() == "ANTHROPIC_PROFILE" && world.implicit_user_oauth)
                    })
            } else {
                !profile || world.implicit_user_oauth
            };
        let started = world.name_of(owner);
        let shown_now = if signed_out { world.profile_name() } else { world.now_name(now, marks, started.as_deref()) };
        let other_organization = started.is_some()
            && owner.via() == Some("login")
            && now.and_then(Owner::via) == Some("login")
            && now.is_some_and(|now| now.account() == owner.account())
            && owner.org_set().is_some_and(|org| Some(org.to_lowercase()) != now.and_then(Owner::org_lower))
            && !world.holds(Some(owner));
        Question {
            can_remember: started.is_some() && shown_now != CURRENT_ACCOUNT && world.movable(Some(owner), now),
            note: (marks || profile).then(|| world.note(owner, can_copy && (!world.kept || owner.restricted().is_some()), can_change_login)).flatten(),
            started,
            now: shown_now,
            differs_by: if other_organization { "organization" } else { "account" },
            can_change_login,
            can_copy,
            kept: world.kept,
            signed_in: now.is_some(),
        }
    }

    fn remember(&mut self, world: &World, owner: Option<&Owner>, started: Option<&str>) -> Remember {
        let marks = self.marks(world, owner);
        let Some(now) = self.now(world, owner, marks) else { return Remember::Nothing };
        let shown = world.now_name(Some(&now), marks, started);
        let key = self.confirmed(world, owner, Some(&now), marks)
            .filter(|question| question.can_remember)
            .and_then(|_| move_key(owner, Some(&now)));
        let outcome = match key {
            Some(key) => {
                let saved = crate::config::transact_global(|root| {
                    let Some(fields) = root.as_object_mut() else { anyhow::bail!("global config is not an object") };
                    let moves = fields.entry(MOVES_KEY).or_insert_with(|| json!({}));
                    if !moves.is_object() {
                        *moves = json!({});
                    }
                    moves[&key] = Value::Bool(true);
                    Ok(())
                });
                if saved.is_ok() { Remember::Saved { now: shown } } else { Remember::Unsaved }
            }
            None => Remember::Skipped,
        };
        self.open = None;
        outcome
    }

    fn plan_copy(&mut self, world: &World, owner: Option<&Owner>) -> CopyPlan {
        let marks = self.marks(world, owner);
        let now = self.now(world, owner, marks);
        let profile = owner.filter(|_| world.profile_dialog && world.profile_usable).and_then(|_| world.profile.clone());
        if now.is_none() && profile.is_none() && !world.profile_usable {
            return CopyPlan::Nothing;
        }
        let Some(question) = self.confirmed(world, owner, now.as_ref(), marks)
            .filter(|question| question.can_copy && !question.kept && (now.is_some() || profile.is_some()))
        else {
            self.open = None;
            return CopyPlan::Recheck;
        };
        let into = if marks && !now.as_ref().is_some_and(Owner::api_credential) {
            world.naming_owner(owner)
        } else {
            now.or_else(|| profile.filter(|profile| self.flag && profile.org_set().is_some()))
        };
        CopyPlan::Into { owner: into, now: question.now }
    }
}

static ASKER: LazyLock<Mutex<Asker>> = LazyLock::new(|| Mutex::new(Asker::default()));

fn asker() -> std::sync::MutexGuard<'static, Asker> {
    ASKER.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(super) fn holds(world: &World, owner: Option<&Owner>, require_marks: bool) -> Option<Hold> {
    asker().holds(world, owner, require_marks)
}

pub(crate) struct Asked {
    pub(crate) check: Check,
    pub(crate) owner_row: Option<Value>,
}

pub(crate) fn check(session_id: &str, path: &std::path::Path) -> Asked {
    let world = World::now();
    let mut asker = asker();
    let owner = super::current(session_id, path);
    let enabled = asker.enabled(&world, owner.as_ref());
    if world.profile_dialog || enabled {
        super::remember_account();
    }
    let mut owner_row = None;
    let owner = match world.with_via(owner.as_ref()).filter(|_| asker.flag) {
        Some(updated) => {
            owner_row = super::adopt(session_id, path, Some(updated.clone()));
            Some(updated)
        }
        None => owner,
    };
    Asked { check: asker.check(&world, owner.as_ref()), owner_row }
}

pub(crate) fn remember(session_id: &str, path: &std::path::Path, started: Option<&str>) -> Remember {
    let world = World::now();
    let owner = super::current(session_id, path);
    asker().remember(&world, owner.as_ref(), started)
}

pub(crate) fn plan_copy(session_id: &str, path: &std::path::Path) -> CopyPlan {
    let world = World::now();
    let owner = super::current(session_id, path);
    asker().plan_copy(&world, owner.as_ref())
}

pub(crate) fn copied() {
    asker().close();
}

pub(crate) fn release() {
    asker().open = None;
}

pub(crate) fn has_sign_in(session_id: &str, path: &std::path::Path) -> bool {
    let world = World::now();
    let owner = super::current(session_id, path);
    let asker = asker();
    let marks = asker.marks(&world, owner.as_ref());
    asker.now(&world, owner.as_ref(), marks).is_some() || world.profile_usable
}

pub(crate) fn print_refusal(session_id: &str, path: &std::path::Path, fork: bool, allow_switch: bool) -> Option<String> {
    let owner = super::current(session_id, path)?;
    let opted_in = allow_switch || crate::env_registry::env_bool(DISABLE_ENV);
    let rollout = crate::config::growthbook_feature(PRINT_ROLLOUT) == Some(Value::Bool(true));
    World::now().switch_refusal(&owner, fork, opted_in, rollout)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owner(value: Value) -> Owner {
        Owner(value.as_object().cloned().unwrap())
    }

    const ORG_A: &str = "1b4f3c2a-0000-4000-8000-00000000000a";
    const ORG_B: &str = "2c5a4d3b-0000-4000-8000-00000000000b";

    fn login(account: &str, org: &str) -> Owner {
        owner(json!({"accountUuid": account, "organizationUuid": org, "via": "login"}))
    }

    fn known() -> Value {
        json!({
            "acc-a": {"emailAddress": "a@example.com", "organizations": {ORG_A: "Acme"}},
            "acc-b": {"emailAddress": "b@example.com", "organizations": {ORG_B: "Beta"}}
        })
    }

    fn asking(now: Option<Owner>) -> World {
        World {
            account: now.as_ref().map(|now| {
                let email = if now.account() == "acc-b" { "b@example.com" } else { "a@example.com" };
                let name = if now.org() == Some(ORG_B) { "Beta" } else { "Acme" };
                json!({"accountUuid": now.account(), "organizationUuid": now.org(), "emailAddress": email, "organizationName": name})
            }),
            login: now,
            known: Some(known()),
            dialog: true,
            claude_ai: true,
            ..World::default()
        }
    }

    #[test]
    fn another_account_opens_the_question_once_and_the_same_one_does_not() {
        let started = login("acc-a", ORG_A);
        let mut asker = Asker::default();
        assert_eq!(asker.check(&asking(Some(started.clone())), Some(&started)), Check::Clear);
        let other = asking(Some(login("acc-b", ORG_B)));
        let Check::Open(question) = asker.check(&other, Some(&started)) else { panic!("another account asks") };
        assert_eq!(
            question,
            Question {
                started: Some("a@example.com (Acme)".into()),
                now: "b@example.com (Beta)".into(),
                differs_by: "account",
                can_change_login: true,
                can_copy: true,
                can_remember: true,
                note: None,
                kept: false,
                signed_in: true,
            }
        );
        assert_eq!(asker.check(&other, Some(&started)), Check::StillOpen, "an open question is not opened again");
        assert_eq!(asker.holds(&other, Some(&started), false), Some(Hold::Other), "nothing is sent while it is open");
    }

    #[test]
    fn a_changed_login_or_source_requires_a_new_confirmation() {
        let started = login("acc-a", ORG_A);
        let other = asking(Some(login("acc-b", ORG_B)));
        let mut asker = Asker::default();
        assert!(matches!(asker.check(&other, Some(&started)), Check::Open(_)));
        let changed = asking(Some(login("acc-a", ORG_B)));
        let Check::Open(question) = asker.check(&changed, Some(&started)) else { panic!("login changed") };
        assert_eq!(question.differs_by, "organization");
        assert!(matches!(asker.plan_copy(&changed, Some(&login("acc-b", ORG_A))), CopyPlan::Recheck));
        assert!(matches!(asker.check(&other, Some(&started)), Check::Open(_)));
        assert!(matches!(asker.plan_copy(&changed, Some(&started)), CopyPlan::Recheck));
    }

    #[test]
    fn copy_uses_the_confirmed_destination_and_rechecks_a_new_restriction() {
        let started = login("acc-a", ORG_A);
        let destination = login("acc-b", ORG_B);
        let mut world = asking(Some(destination.clone()));
        let mut asker = Asker::default();
        assert!(matches!(asker.check(&world, Some(&started)), Check::Open(_)));
        let CopyPlan::Into { owner, .. } = asker.plan_copy(&world, Some(&started)) else { panic!("copy allowed") };
        assert_eq!(owner, Some(destination));
        world.gate = true;
        let restricted = marked(&started, None, &["ldr".into()]);
        assert!(matches!(asker.plan_copy(&world, Some(&restricted)), CopyPlan::Recheck));
        let Check::Open(question) = asker.check(&world, Some(&restricted)) else { panic!("policy changed") };
        assert!(!question.can_copy);
        assert!(!question.can_remember);
        assert!(matches!(asker.plan_copy(&world, Some(&restricted)), CopyPlan::Recheck));
    }

    #[test]
    fn approval_is_directional_and_does_not_authorize_unattended_resume() {
        let started = login("acc-a", ORG_A);
        let now = login("acc-b", ORG_B);
        let approved = json!({format!("login:acc-a:{ORG_A}>login:acc-b:{ORG_B}"): true});
        let forward = World { approved: Some(approved.clone()), ..asking(Some(now.clone())) };
        assert_eq!(Asker::default().check(&forward, Some(&started)), Check::Clear);
        assert!(forward.switch_refusal(&started, false, false, true).is_some());
        assert_eq!(forward.switch_refusal(&started, true, false, true), None);
        let reverse = World { approved: Some(approved), ..asking(Some(started)) };
        assert!(matches!(Asker::default().check(&reverse, Some(&now)), Check::Open(_)));
    }

    #[test]
    fn a_recorded_account_without_a_login_method_still_protects_its_history() {
        let started = owner(json!({"accountUuid":"acc-a","organizationUuid":ORG_A}));
        let other = asking(Some(login("acc-b", ORG_B)));
        let mut asker = Asker::default();
        assert_eq!(asker.holds(&other, Some(&started), false), Some(Hold::Other));
        let Check::Open(question) = asker.check(&other, Some(&started)) else { panic!("expected account question") };
        assert!(question.can_copy && !question.can_remember);
        assert_eq!(asker.check(&asking(Some(login("acc-a", ORG_A))), Some(&started)), Check::Clear);
    }

    #[test]
    fn the_same_account_in_another_organization_is_named_as_such() {
        let started = login("acc-a", ORG_A);
        let mut asker = Asker::default();
        let Check::Open(question) = asker.check(&asking(Some(login("acc-a", ORG_B))), Some(&started)) else { panic!("another organization asks") };
        assert_eq!(question.differs_by, "organization");
    }

    #[test]
    fn the_dialog_off_or_a_remembered_move_lets_the_session_go_on() {
        let started = login("acc-a", ORG_A);
        let now = login("acc-b", ORG_B);
        let mut off = asking(Some(now.clone()));
        off.dialog = false;
        assert_eq!(Asker::default().check(&off, Some(&started)), Check::Clear);
        assert_eq!(Asker::default().holds(&off, Some(&started), false), None);
        let remembered = World {
            approved: Some(json!({format!("login:acc-a:{ORG_A}>login:acc-b:{ORG_B}"): true})),
            ..asking(Some(now))
        };
        assert_eq!(Asker::default().check(&remembered, Some(&started)), Check::Clear);
        assert_eq!(Asker::default().holds(&remembered, Some(&started), false), None);
    }

    #[test]
    fn an_api_key_owner_cannot_change_login_or_be_remembered() {
        let started = owner(json!({"accountUuid": "ANTHROPIC_API_KEY"}));
        let world = asking(Some(login("acc-b", ORG_B)));
        let Check::Open(question) = Asker::default().check(&world, Some(&started)) else { panic!("an API key session asks") };
        assert_eq!(question.started.as_deref(), Some("API key (ANTHROPIC_API_KEY)"));
        assert!(!question.can_change_login);
        assert!(!question.can_remember);
    }

    #[test]
    fn print_mode_stops_on_another_sign_in_unless_opted_in() {
        let started = login("acc-a", ORG_A);
        let world = asking(Some(login("acc-b", ORG_B)));
        assert_eq!(world.switch_refusal(&started, false, false, false), None, "the rollout is off");
        assert_eq!(
            world.switch_refusal(&started, false, false, true).unwrap(),
            "This session belongs to a@example.com (Acme), and this run would send its history using b@example.com (Beta). To continue on the current sign-in, add --allow-account-switch (same session) or --fork-session (a copy). To stay on the sign-in that this session started on, resume it logged in to that account, from a shell that sets no profile, API key, token, or other provider."
        );
        assert_eq!(world.switch_refusal(&started, false, true, true), None, "--allow-account-switch continues");
        assert_eq!(world.switch_refusal(&started, true, false, true), None, "a copy continues");
        let same = asking(Some(started.clone()));
        assert_eq!(same.switch_refusal(&started, false, false, true), None);
    }

    #[test]
    fn print_mode_distinguishes_an_api_key_session_from_a_login() {
        let key = owner(json!({"accountUuid":"ANTHROPIC_API_KEY"}));
        let login = asking(Some(login("acc-b", ORG_B)));
        let refused = login.switch_refusal(&key, false, false, true).unwrap();
        assert!(refused.contains("This session belongs to API key (ANTHROPIC_API_KEY)"));
        assert!(refused.contains("--allow-account-switch (same session)"));
        assert_eq!(login.switch_refusal(&key, false, true, true), None);
        let same_key = World { api_owner: Some(key.clone()), ..World::default() };
        assert_eq!(same_key.switch_refusal(&key, false, false, true), None);
    }

    #[test]
    fn print_resume_names_the_credential_that_would_send_the_history() {
        let started = login("acc-a", ORG_A);
        let key = owner(json!({"accountUuid":"ANTHROPIC_API_KEY"}));
        let world = World { api_owner: Some(key), ..asking(Some(started.clone())) };
        let refused = world.switch_refusal(&started, false, false, true).unwrap();
        assert!(refused.contains("using API key (ANTHROPIC_API_KEY)"), "{refused}");
        assert_eq!(world.switch_refusal(&started, false, true, true), None);
    }

    #[test]
    fn a_fork_cannot_send_a_restricted_transcript_from_another_organization() {
        let id = uuid::Uuid::new_v4().to_string();
        let held = json!({"type":"session-owner","accountUuid":"acc-a","organizationUuid":ORG_A,"restricted":["ldr"],"via":"login","sessionId":id});
        let later = login("acc-b", ORG_B).row(&id);
        crate::session_owner::restore_rows(&id, std::slice::from_ref(&later));
        crate::session_owner::restore_text(&id, &format!("{held}\n{later}\n"));
        let started = crate::session_owner::held_owner(&id).unwrap();
        let world = World { gate: true, verdict_fetched: true, ..asking(Some(login("acc-b", ORG_B))) };
        let refused = world.switch_refusal(&started, true, true, false).unwrap();
        assert!(refused.starts_with(NOT_OPENED));
        assert!(refused.contains("It belongs to a@example.com (Acme)."));
    }

    #[test]
    fn a_marked_session_in_print_mode_is_not_opened_by_the_switch_flag() {
        let started = owner(json!({"accountUuid": "acc-a", "organizationUuid": ORG_A, "via": "login", "restricted": ["ldr"]}));
        let world = World { marks: vec!["ldr".into()], gate: true, verdict_fetched: true, ..asking(Some(login("acc-b", ORG_A))) };
        let refused = world.switch_refusal(&started, false, true, false).unwrap();
        assert!(refused.starts_with("This session belongs to a@example.com (Acme), and this run would send its history using "), "{refused}");
        assert!(refused.ends_with("To continue in a copy on the current sign-in, add --fork-session."), "{refused}");
    }
}
