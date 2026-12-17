//! The account a terminal's Remote Control session belongs to. When this
//! computer signs in to a different account, the session stops.

use std::time::{Duration, Instant};

use serde_json::Value;

use super::repl::Owner;

pub const OWNER_CHANGED: &str = "signed-in claude.ai account or organization changed on this machine \u{2014} run /remote-control to start a session for the current account, or /login to switch back, then /remote-control";

pub(crate) const LOOK_EVERY: Duration = Duration::from_secs(1);
const AFTER_UNSETTLED: Duration = Duration::from_secs(15);
const AFTER_OWNED: Duration = Duration::from_secs(300);
const RECHECKS: u8 = 4;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Verdict {
    Unchanged { rebaseline: String, organization: Option<String> },
    Inconclusive,
    Changed,
}

pub struct Pin {
    owner: Owner,
    token: String,
    next_look: Instant,
    quiet_until: Instant,
    rechecks_left: u8,
    last_seen: Owner,
    confirming: Option<tokio::task::JoinHandle<Verdict>>,
}

impl Pin {
    /// The pin for a session starting now: the stored claude.ai sign-in, while
    /// the check is on. None when the sign-in names no account.
    pub fn now() -> Option<Pin> {
        if crate::config::growthbook_feature("tengu_bridge_owner_pinned_end") == Some(Value::Bool(false))
            || crate::runtime_env::var("CLAUDE_CODE_OAUTH_TOKEN").is_ok_and(|token| !token.trim().is_empty())
        {
            return None;
        }
        let owner = Owner::of_login();
        owner.account.as_ref()?;
        let token = crate::oauth::load()?.access_token;
        Some(Pin::new(owner, token))
    }

    fn new(owner: Owner, token: String) -> Pin {
        let now = Instant::now();
        Pin { last_seen: owner.clone(), owner, token, next_look: now, quiet_until: now, rechecks_left: RECHECKS, confirming: None }
    }

    pub fn owner(&self) -> &Owner {
        &self.owner
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    fn needs_attribution(&mut self, seen: Owner, now: Instant) -> bool {
        // Backoff belongs to the identity already checked, not the next sign-in.
        let fresh = seen != self.last_seen;
        let other = looks_changed(&self.owner, &seen);
        self.last_seen = seen;
        if fresh {
            self.rechecks_left = RECHECKS;
            self.quiet_until = now;
        }
        other && self.rechecks_left != 0 && now >= self.quiet_until
    }

    /// One pass of the check; true once a change of account is confirmed.
    pub fn changed(&mut self) -> bool {
        if let Some(task) = self.confirming.take_if(|task| task.is_finished()) {
            let verdict = futures_util::FutureExt::now_or_never(task).and_then(Result::ok).unwrap_or(Verdict::Inconclusive);
            return self.settle(verdict, Instant::now());
        }
        if self.confirming.is_some() {
            return false;
        }
        let now = Instant::now();
        if now < self.next_look {
            return false;
        }
        self.next_look = now + LOOK_EVERY;
        if !self.needs_attribution(Owner::of_login(), now) {
            return false;
        }
        let Some(token) = crate::oauth::load().map(|stored| stored.access_token) else {
            return self.settle(Verdict::Inconclusive, now);
        };
        if token == self.token {
            self.quiet_until = now + AFTER_OWNED;
            return false;
        }
        let owner = self.owner.clone();
        self.confirming = Some(tokio::spawn(async move { attribute(&owner, token).await }));
        false
    }

    fn settle(&mut self, verdict: Verdict, now: Instant) -> bool {
        match verdict {
            Verdict::Changed => true,
            Verdict::Unchanged { rebaseline, organization } => {
                crate::skills::debug_log_line("[bridge:owner-pin] the server attributes the rotated credential to the owner \u{2014} re-baselining");
                self.token = rebaseline;
                if self.owner.organization.is_none() {
                    self.owner.organization = organization;
                }
                self.rechecks_left = RECHECKS;
                self.quiet_until = now + AFTER_OWNED;
                false
            }
            Verdict::Inconclusive => {
                self.rechecks_left = self.rechecks_left.saturating_sub(1);
                self.quiet_until = now + AFTER_UNSETTLED;
                false
            }
        }
    }
}

fn same_owner(owner: &Owner, seen: &Owner) -> bool {
    seen.account.is_some()
        && seen.account == owner.account
        && (seen.organization.is_none() || owner.organization.is_none() || seen.organization == owner.organization)
}

/// The signed-in account this computer names now is not the owner's.
fn looks_changed(owner: &Owner, seen: &Owner) -> bool {
    seen.account.is_some() && !same_owner(owner, seen)
}

async fn attribute(owner: &Owner, token: String) -> Verdict {
    let Some((account, organization)) = super::api::validate_owner(&super::repl::api_base(), &token).await else {
        return Verdict::Inconclusive;
    };
    let seen = Owner { account: Some(account), organization: organization.clone() };
    if same_owner(owner, &seen) {
        Verdict::Unchanged { rebaseline: token, organization }
    } else {
        Verdict::Changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owner(account: &str, organization: Option<&str>) -> Owner {
        Owner { account: Some(account.into()), organization: organization.map(str::to_string) }
    }

    #[test]
    fn another_account_or_organization_looks_changed_and_a_missing_name_does_not() {
        let pinned = owner("a1", Some("o1"));
        assert!(!looks_changed(&pinned, &owner("a1", Some("o1"))));
        assert!(!looks_changed(&pinned, &owner("a1", None)), "an unnamed organization is not another one");
        assert!(looks_changed(&pinned, &owner("a2", Some("o1"))));
        assert!(looks_changed(&pinned, &owner("a1", Some("o2"))));
        assert!(!looks_changed(&pinned, &Owner::default()), "signed out is not another account");
    }

    #[test]
    fn a_new_account_does_not_inherit_the_previous_attribution_delay() {
        let mut pin = Pin::new(owner("a1", Some("o1")), "t1".into());
        let now = Instant::now();
        assert!(pin.needs_attribution(owner("a2", Some("o2")), now));
        assert!(!pin.settle(Verdict::Unchanged { rebaseline: "t2".into(), organization: Some("o1".into()) }, now));
        assert!(!pin.needs_attribution(owner("a2", Some("o2")), now + LOOK_EVERY));
        assert!(pin.needs_attribution(owner("a3", Some("o3")), now + LOOK_EVERY));
        assert!(pin.settle(Verdict::Changed, now + LOOK_EVERY));
    }

    #[test]
    fn an_unsettled_check_waits_and_gives_up_until_the_sign_in_changes_again() {
        let mut pin = Pin::new(owner("a1", None), "t1".into());
        let now = Instant::now();
        for left in (0..RECHECKS).rev() {
            assert!(!pin.settle(Verdict::Inconclusive, now));
            assert_eq!(pin.rechecks_left, left);
        }
        assert_eq!(pin.quiet_until, now + AFTER_UNSETTLED);
        assert!(!pin.settle(Verdict::Unchanged { rebaseline: "t2".into(), organization: Some("o1".into()) }, now));
        assert_eq!((pin.token(), pin.owner().organization.as_deref(), pin.rechecks_left), ("t2", Some("o1"), RECHECKS));
        assert!(pin.settle(Verdict::Changed, now));
    }
}
