use super::{debug, digest, Principal};
use crate::wif::Precedence;

#[derive(Default)]
pub(super) struct Memo {
    diverged: bool,
    source_location: Option<String>,
    record_profile: Option<String>,
    recorded_org: Option<Option<String>>,
}

fn is_uuid(text: &str) -> bool {
    let groups: Vec<&str> = text.split('-').collect();
    groups.len() == 5
        && groups.iter().zip([8, 4, 4, 4, 12]).all(|(group, length)| group.len() == length && group.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn env_org() -> Option<String> {
    crate::runtime_env::var("ANTHROPIC_ORGANIZATION_ID").ok().map(|org| org.trim().to_string())
}

impl Memo {
    pub(super) fn principal(&mut self) -> Option<Principal> {
        if self.diverged {
            return None;
        }
        let precedence = crate::wif::precedence();
        let env_quad = precedence == Some(Precedence::EnvQuad);
        let explicit = crate::runtime_env::var("ANTHROPIC_PROFILE").ok();
        let org = if env_quad { env_org() } else { crate::wif::profile_organization().map(|org| org.trim().to_string()) }.unwrap_or_default();
        if !org.is_empty() && self.source_location.is_none() {
            match precedence {
                Some(Precedence::ProfileImplicit) => {
                    self.record_profile = crate::oauth::anthropic_config_dir().map(|dir| crate::oauth::active_profile(&dir));
                }
                Some(Precedence::ProfileExplicit) => self.record_profile = explicit.clone(),
                _ => {}
            }
            self.source_location = Some(crate::wif::source_location(precedence));
        }
        let lower = Some(org.to_lowercase()).filter(|org| !org.is_empty());
        match &self.recorded_org {
            None => self.recorded_org = Some(lower.clone()),
            Some(recorded) if *recorded != lower => {
                debug("Policy limits: the WIF source now records a different organization than the one this process derived its principal from; its policy verdicts are session-only until restart");
                self.diverged = true;
                return None;
            }
            Some(_) => {}
        }
        if org.is_empty() {
            return None;
        }
        let dir = if env_quad { None } else { crate::oauth::anthropic_config_dir() };
        let selected = if env_quad {
            Some(crate::wif::source_location(precedence))
        } else {
            explicit.as_deref().map(|name| dir.as_deref().map_or_else(String::new, |dir| crate::wif::profile_source(dir, name)))
        };
        let moved = precedence == Some(Precedence::ProfileImplicit) && explicit.is_some() && explicit != self.record_profile
            || precedence == Some(Precedence::ProfileExplicit) && (explicit.is_none() || explicit != self.record_profile)
            || selected.as_ref().is_some_and(|selected| Some(selected) != self.source_location.as_ref())
            || selected.is_none()
                && !env_quad
                && self.source_location.as_ref().is_some_and(|location| match dir.as_deref() {
                    None => !location.is_empty(),
                    Some(dir) => !location.starts_with(&crate::wif::profile_source(dir, "")),
                });
        if moved {
            debug("Policy limits: the environment now selects a different WIF source than the one this process derived its principal from; its policy verdicts are session-only until restart");
            self.diverged = true;
            return None;
        }
        if is_uuid(&org) {
            return Some(Principal::org(&org));
        }
        let location = self.source_location.clone().unwrap_or_default();
        Some(Principal {
            kind: "wif",
            descriptor: format!("wif:{}", digest(&format!("{location}\0{}", org.to_lowercase()))),
            unclassified: false,
            orgless: false,
        })
    }

    pub(super) fn recheck(&mut self) {
        if self.diverged {
            return;
        }
        let precedence = crate::wif::precedence();
        if self.source_location.as_ref().is_some_and(|location| *location != crate::wif::source_location(precedence)) {
            self.diverged = true;
            debug("Policy limits: the active WIF source moved since this process derived its principal; its policy verdicts are session-only until restart");
            return;
        }
        let org = if precedence == Some(Precedence::EnvQuad) {
            env_org().map(|org| org.to_lowercase()).filter(|org| !org.is_empty())
        } else {
            crate::wif::profile_organization().map(|org| org.trim().to_lowercase())
        };
        match &self.recorded_org {
            None => self.recorded_org = Some(org),
            Some(recorded) if *recorded != org => {
                self.diverged = true;
                debug("Policy limits: the WIF profile now records a different organization than the one this process derived its principal from; its policy verdicts are session-only until restart");
            }
            Some(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::is_uuid;

    #[test]
    fn uuids_any_case() {
        assert!(is_uuid("7F8E9D0C-1b2a-4c3d-8e9f-0a1b2c3d4e5f"));
        assert!(!is_uuid("org-probe"));
        assert!(!is_uuid("7f8e9d0c1b2a4c3d8e9f0a1b2c3d4e5f"));
    }
}
