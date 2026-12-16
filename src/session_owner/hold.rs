use super::{login_to_console, same, same_lower, World};
use super::Owner;

pub(crate) const SESSION_OWNER_HELD: &str = "This session belongs to another account, so nothing was sent. Send a message to choose which account to use.";

pub(crate) const LOGIN_ENDED: &str = "OAuth refresh token is no longer valid; run /login to re-authenticate";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Hold {
    Other,
    LoginEnded,
}

impl Hold {
    pub(crate) fn message(self) -> &'static str {
        match self {
            Hold::Other => SESSION_OWNER_HELD,
            Hold::LoginEnded => LOGIN_ENDED,
        }
    }
}

impl World {
    pub(super) fn mismatched(&self, owner: &Owner, now: Option<&Owner>) -> bool {
        if owner.account().is_empty() {
            return false;
        }
        if let Some(now) = now {
            let kept = if self.under_mark(owner) { same_lower(owner, Some(now)) } else { same(Some(owner), Some(now)) };
            if !kept {
                return true;
            }
        }
        let unsettled = match now {
            None => true,
            Some(now) => owner.org_set().is_none() && owner.restricted_text() != now.restricted_text(),
        };
        unsettled && self.holds(Some(owner))
    }

    pub(super) fn other_sign_in(&self, owner: &Owner, now: Option<&Owner>) -> bool {
        let mismatched = self.mismatched(owner, now);
        let kinds = [Some(owner), now].into_iter().flatten().any(|who| who.api_credential() || who.stands_in());
        if self.holds(Some(owner)) || kinds {
            return mismatched;
        }
        match (owner.via(), now.and_then(Owner::via)) {
            (Some(was), Some(is)) => was != is || (was == "login" && mismatched),
            // Older transcripts name the account without recording the login method.
            (None, Some("login")) => mismatched,
            _ => false,
        }
    }

    pub(super) fn owner_login_ended(&self, owner: &Owner) -> bool {
        owner.restricted().is_some() && self.holds(Some(owner)) && (self.expired() || login_to_console(owner, self.login.as_ref()))
    }
}

pub(crate) fn send_hold(session_id: &str) -> Option<&'static str> {
    let owner = super::held_owner(session_id)?;
    let world = World::now();
    let hold = if crate::builtin_agents::print_mode() {
        world.owner_login_ended(&owner).then_some(Hold::LoginEnded)
    } else {
        super::ask::holds(&world, Some(&owner), crate::tips::provider() != "firstParty")
    };
    hold.map(Hold::message)
}

#[cfg(test)]
mod tests {
    use super::super::ask::Asker;
    use super::*;
    use serde_json::{json, Value};

    fn owner(value: Value) -> Owner {
        Owner(value.as_object().cloned().unwrap())
    }

    fn world(login: Option<Owner>) -> World {
        World { login, marks: vec!["ldr".into()], gate: true, ..World::default() }
    }

    #[test]
    fn a_marked_session_never_sends_on_another_account_or_organization() {
        let mut asker = Asker::default();
        let mine = owner(json!({"accountUuid": "acct-a", "organizationUuid": "ORG-1", "restricted": ["ldr"], "via": "login"}));
        let same_org = owner(json!({"accountUuid": "acct-a", "organizationUuid": "org-1", "via": "login"}));
        assert_eq!(asker.holds(&world(Some(same_org.clone())), Some(&mine), true), None);
        let other_org = owner(json!({"accountUuid": "acct-a", "organizationUuid": "org-2", "via": "login"}));
        assert_eq!(asker.holds(&world(Some(other_org)), Some(&mine), true), Some(Hold::Other));
        let other_account = owner(json!({"accountUuid": "acct-b", "organizationUuid": "org-1", "via": "login"}));
        assert_eq!(asker.holds(&world(Some(other_account)), Some(&mine), true), Some(Hold::Other));
        let mut keyed = world(None);
        keyed.api_owner = Some(owner(json!({"accountUuid": "ANTHROPIC_API_KEY"})));
        assert_eq!(asker.holds(&keyed, Some(&mine), true), Some(Hold::Other));
        assert_eq!(asker.holds(&world(None), Some(&mine), true), Some(Hold::Other));
        let mut ended = world(Some(same_org.clone()));
        ended.login_ended = true;
        assert_eq!(asker.holds(&ended, Some(&mine), true), Some(Hold::LoginEnded));
        assert!(ended.owner_login_ended(&mine), "print mode holds an ended login too");
        assert!(!world(Some(same_org.clone())).owner_login_ended(&mine));
        let mut off = world(None);
        off.gate = false;
        assert_eq!(asker.holds(&off, Some(&mine), true), None);
        let unmarked = owner(json!({"accountUuid": "acct-a", "organizationUuid": "org-1"}));
        assert_eq!(asker.holds(&World { login: Some(same_org), gate: true, ..World::default() }, Some(&unmarked), false), None);
        assert_eq!(asker.holds(&world(None), None, true), None);
        assert_eq!(Hold::Other.message(), SESSION_OWNER_HELD);
    }

    #[test]
    fn another_provider_holds_only_marked_sessions() {
        let started = owner(json!({"accountUuid": "acct-a", "organizationUuid": "org-1", "via": "login"}));
        let now = owner(json!({"accountUuid": "acct-b", "organizationUuid": "org-2", "via": "login"}));
        let asking = World { login: Some(now), dialog: true, claude_ai: true, ..World::default() };
        assert_eq!(Asker::default().holds(&asking, Some(&started), true), None);
        assert_eq!(Asker::default().holds(&asking, Some(&started), false), Some(Hold::Other));
    }
}
