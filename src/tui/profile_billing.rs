use serde_json::{json, Value};

use crate::oauth::ProfileBilling;

const KEY: &str = "profile-billing";
const LINE_LIMIT: u64 = 3;

#[derive(Debug, Default)]
pub(super) struct State {
    pinned: Option<String>,
    transcript_line: bool,
    counted: [bool; 2],
    streaming: bool,
    looked: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Shown {
    Nothing,
    Line(String),
}

impl State {
    pub(super) fn apply(&mut self, billing: Option<ProfileBilling>, initial: bool, seen: u64) -> Shown {
        if billing.as_ref().is_none_or(|billing| !billing.login_ended || self.pinned.as_deref() != Some(billing.organization.as_str())) {
            self.pinned = None;
        }
        if billing.as_ref().is_none_or(|billing| billing.login_ended) {
            self.transcript_line = false;
        }
        let Some(billing) = billing else { return Shown::Nothing };
        if !billing.login_ended && (!initial || self.transcript_line || seen >= LINE_LIMIT) {
            return Shown::Nothing;
        }
        let first = !std::mem::replace(&mut self.counted[usize::from(billing.login_ended)], true);
        if billing.login_ended {
            self.pinned = Some(billing.organization);
            Shown::Nothing
        } else if first {
            self.transcript_line = true;
            Shown::Line(format!(
                "Signed in with ant auth login \u{b7} usage billed to {} \u{b7} /login to use a Claude subscription",
                billing.organization
            ))
        } else {
            Shown::Nothing
        }
    }

    pub(super) fn pinned(&self) -> Option<(String, String)> {
        self.pinned.as_ref().map(|organization| {
            ("claude.ai login ended".to_string(), format!(" \u{b7} usage now billed to {organization} \u{b7} /login to sign in"))
        })
    }

    fn clear(&mut self) {
        self.pinned = None;
    }
}

fn seen() -> u64 {
    crate::config::read_global_root().pointer("/seenNotifications/profile-billing").and_then(Value::as_u64).unwrap_or(0)
}

fn count_seen() {
    let _ = crate::config::transact_global(|root| {
        let Some(object) = root.as_object_mut() else { return Ok(()) };
        let seen = object.entry("seenNotifications").or_insert_with(|| json!({}));
        if let Some(seen) = seen.as_object_mut() {
            let count = seen.get(KEY).and_then(Value::as_u64).unwrap_or(0);
            seen.insert(KEY.into(), json!(count + 1));
        }
        Ok(())
    });
}

fn api_key_helper() -> bool {
    crate::config::settings_sources().iter().any(|(_, source)| source.get("apiKeyHelper").and_then(Value::as_str).is_some_and(|helper| !helper.is_empty()))
}

impl super::App {
    pub(super) fn service_profile_billing(&mut self) {
        let finished = self.profile_billing.streaming && !self.streaming;
        self.profile_billing.streaming = self.streaming;
        let initial = !self.profile_billing.looked;
        if !initial && !finished {
            return;
        }
        self.profile_billing.looked = true;
        if self.remote_attached() || crate::bg_rv::background_session() || crate::teams::teammate_of(&self.rt).is_some() {
            self.profile_billing.clear();
            return;
        }
        let billing = crate::oauth::ant_profile_billing(api_key_helper());
        let seen = if billing.as_ref().is_some_and(|billing| !billing.login_ended) { seen() } else { 0 };
        if let Shown::Line(line) = self.profile_billing.apply(billing, initial, seen) {
            self.push_notice(line);
            count_seen();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn billing(login_ended: bool) -> Option<ProfileBilling> {
        Some(ProfileBilling { login_ended, organization: "\u{201c}Acme\u{201d} (Claude Console)".into() })
    }

    #[test]
    fn an_ended_login_pins_the_billed_organization_until_it_changes() {
        let mut state = State::default();
        assert_eq!(state.apply(billing(true), true, 0), Shown::Nothing);
        assert_eq!(
            state.pinned(),
            Some(("claude.ai login ended".into(), " \u{b7} usage now billed to \u{201c}Acme\u{201d} (Claude Console) \u{b7} /login to sign in".into()))
        );
        state.apply(None, false, 0);
        assert_eq!(state.pinned(), None);
    }

    #[test]
    fn no_login_adds_one_transcript_line_at_start_and_at_most_three_times() {
        let mut state = State::default();
        assert_eq!(
            state.apply(billing(false), true, 2),
            Shown::Line("Signed in with ant auth login \u{b7} usage billed to \u{201c}Acme\u{201d} (Claude Console) \u{b7} /login to use a Claude subscription".into())
        );
        assert_eq!(state.apply(billing(false), false, 3), Shown::Nothing);
        assert_eq!(state.pinned(), None);
        assert_eq!(State::default().apply(billing(false), true, 3), Shown::Nothing);
        assert_eq!(State::default().apply(billing(false), false, 0), Shown::Nothing);
    }
}
