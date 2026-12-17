use serde_json::Value;

pub(super) const THRESHOLD_USD: f64 = 5.0;

#[derive(Clone, Debug, Default)]
pub(super) struct Account {
    pub warnings_off: bool,
    pub subscriber: bool,
    pub usage_based: bool,
    pub credential: bool,
    pub organization_role: Option<String>,
    pub workspace_role: Option<String>,
}

impl Account {
    pub(super) fn current() -> Account {
        let set = |name: &str| crate::runtime_env::var_os(name).is_some_and(|value| !value.is_empty());
        let oauth = crate::oauth::load();
        let helper = crate::config::settings_sources()
            .iter()
            .any(|(_, source)| source.get("apiKeyHelper").and_then(Value::as_str).is_some_and(|helper| !helper.is_empty()));
        let stored_key = crate::oauth::stored_api_key().is_some();
        let account = crate::config::global_oauth_account();
        let role = |key: &str| account.as_ref().and_then(|record| record.get(key)).and_then(Value::as_str).filter(|role| !role.is_empty()).map(str::to_string);
        Account {
            warnings_off: set("DISABLE_COST_WARNINGS"),
            subscriber: crate::tools::remote_trigger::claude_ai_subscriber(),
            usage_based: crate::usage_limits::usage_based(),
            credential: set("ANTHROPIC_API_KEY")
                || set("ANTHROPIC_AUTH_TOKEN")
                || set("CLAUDE_CODE_OAUTH_TOKEN")
                || helper
                || stored_key
                || oauth.is_some_and(|stored| !stored.access_token.is_empty()),
            organization_role: role("organizationRole"),
            workspace_role: role("workspaceRole"),
        }
    }

    pub(super) fn eligible(&self) -> bool {
        if self.warnings_off {
            return false;
        }
        if self.subscriber {
            return self.usage_based;
        }
        if !self.credential {
            return false;
        }
        let (Some(organization), Some(workspace)) = (self.organization_role.as_deref(), self.workspace_role.as_deref()) else {
            return false;
        };
        matches!(organization, "admin" | "billing") || matches!(workspace, "workspace_admin" | "workspace_billing")
    }
}

pub(super) fn acknowledged() -> bool {
    crate::config::read_global_root().get("hasAcknowledgedCostThreshold").and_then(Value::as_bool) == Some(true)
}

pub(super) fn acknowledge() {
    let _ = crate::config::transact_global(|root| {
        root["hasAcknowledgedCostThreshold"] = Value::Bool(true);
        Ok(())
    });
}

#[derive(Debug)]
pub(super) struct Watch {
    eligible: Option<bool>,
}

impl Default for Watch {
    fn default() -> Self {
        Watch { eligible: acknowledged().then_some(false) }
    }
}

pub(super) struct Turn {
    pub remote: bool,
    pub loading: bool,
    pub initial_pending: bool,
    pub spent_usd: f64,
}

impl Watch {
    pub(super) fn settle(&mut self) {
        self.eligible = Some(false);
    }

    pub(super) fn due(&mut self, turn: &Turn, account: impl FnOnce() -> Account, already_open: bool) -> bool {
        if turn.remote || turn.loading || self.eligible == Some(false) || turn.initial_pending {
            return false;
        }
        if self.eligible.is_none() {
            if turn.spent_usd < THRESHOLD_USD {
                return false;
            }
            let eligible = account().eligible();
            self.eligible = Some(eligible);
            if !eligible {
                return false;
            }
        }
        !already_open && !acknowledged()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn console(org: &str, workspace: &str) -> Account {
        Account {
            credential: true,
            organization_role: Some(org.into()),
            workspace_role: Some(workspace.into()),
            ..Account::default()
        }
    }

    #[test]
    fn console_admins_and_usage_billed_subscribers_see_the_cost_dialog() {
        assert!(console("admin", "workspace_developer").eligible());
        assert!(console("user", "workspace_billing").eligible());
        assert!(!console("user", "workspace_developer").eligible());
        assert!(!Account { credential: true, ..Account::default() }.eligible());
        assert!(!Account { warnings_off: true, ..console("admin", "workspace_admin") }.eligible());
        assert!(Account { subscriber: true, usage_based: true, ..Account::default() }.eligible());
        assert!(!Account { subscriber: true, ..console("admin", "workspace_admin") }.eligible());
    }

    #[test]
    fn the_dialog_waits_for_five_dollars_and_an_idle_turn_then_latches_ineligible() {
        let mut watch = Watch { eligible: None };
        let turn = |spent: f64, loading: bool| Turn { remote: false, loading, initial_pending: false, spent_usd: spent };
        assert!(!watch.due(&turn(4.99, false), || console("admin", "x"), false));
        assert!(!watch.due(&turn(6.0, true), || console("admin", "x"), false));
        let mut ineligible = Watch { eligible: None };
        assert!(!ineligible.due(&turn(6.0, false), || console("user", "x"), false));
        assert_eq!(ineligible.eligible, Some(false));
        assert!(!ineligible.due(&turn(9.0, false), || console("admin", "x"), false));
        assert!(!watch.due(&turn(6.0, false), || console("admin", "x"), true));
        assert_eq!(watch.eligible, Some(true));
    }
}
