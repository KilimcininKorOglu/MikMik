use std::path::Path;

use crate::tips::provider;

const DOCS: &str = "https://code.claude.com/docs/en";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    AnthropicApi,
    Subscription,
    NonessentialTraffic,
    FeatureFlags,
}

use Kind::{AnthropicApi, FeatureFlags, NonessentialTraffic, Subscription};

const TABLE: &[(&str, &[Kind])] = &[
    ("advisor", &[AnthropicApi, FeatureFlags]),
    ("artifact-capabilities", &[Subscription, NonessentialTraffic]),
    ("artifact-diagramming", &[AnthropicApi, NonessentialTraffic]),
    ("artifacts", &[Subscription, NonessentialTraffic]),
    ("autofix-pr", &[Subscription]),
    ("chrome", &[Subscription]),
    ("claude-in-chrome", &[Subscription]),
    ("design", &[AnthropicApi, NonessentialTraffic]),
    ("design-login", &[AnthropicApi, NonessentialTraffic]),
    ("design-sync", &[AnthropicApi, NonessentialTraffic]),
    ("desktop", &[Subscription]),
    ("import", &[FeatureFlags]),
    ("install-github-app", &[Subscription]),
    ("install-slack-app", &[Subscription]),
    ("logout", &[AnthropicApi]),
    ("privacy-settings", &[Subscription]),
    ("rate-limit-options", &[Subscription]),
    ("remote-control", &[Subscription, NonessentialTraffic, FeatureFlags]),
    ("remote-env", &[Subscription]),
    ("schedule", &[Subscription]),
    ("skill-doctor", &[FeatureFlags]),
    ("slides", &[Subscription, NonessentialTraffic]),
    ("teleport", &[Subscription]),
    ("ultrareview", &[Subscription, FeatureFlags]),
    ("upgrade", &[Subscription]),
    ("usage-credits", &[Subscription]),
    ("voice", &[Subscription]),
    ("web-setup", &[Subscription, NonessentialTraffic]),
];

fn availability(name: &str) -> &'static [&'static str] {
    match name {
        "autofix-pr" | "teleport" | "remote-env" => &["claude-ai", "console-profile"],
        "install-github-app" => &["claude-ai", "console"],
        "desktop" if crate::desktop_launch::api_account_session() => &["claude-ai", "console"],
        "install-slack-app" | "voice" | "chrome" | "upgrade" | "web-setup" | "desktop" => &["claude-ai"],
        _ => &[],
    }
}

fn policy_gate(name: &str) -> Option<&'static str> {
    match name {
        "autofix-pr" | "teleport" | "remote-env" | "web-setup" => Some("allow_remote_sessions"),
        "chrome" => Some("allow_claude_browser_extension"),
        _ => None,
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
enum Gap {
    Provider(&'static str),
    Variable(&'static str),
    SignIn,
    DeniedAfterSignIn,
}

pub struct Environment {
    subscriber: bool,
    provider: &'static str,
    first_party_base_url: bool,
    bare: bool,
    credential: Option<String>,
    signed_in: bool,
    admin_env: Vec<String>,
    console_only: bool,
}

fn set(name: &str) -> bool {
    crate::runtime_env::var(name).is_ok_and(|value| !value.is_empty())
}

fn truthy(name: &str) -> bool {
    crate::runtime_env::var(name).is_ok_and(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

pub(crate) fn feature_flags_off_by() -> Option<&'static str> {
    if let Some(variable) = crate::config::telemetry_opt_out() {
        Some(variable)
    } else if truthy("CLAUDE_CODE_DISABLE_FEATURE_FLAGS") {
        Some("CLAUDE_CODE_DISABLE_FEATURE_FLAGS")
    } else if truthy("DISABLE_GROWTHBOOK") {
        Some("DISABLE_GROWTHBOOK")
    } else {
        None
    }
}

pub fn provider_label(provider: &str) -> &'static str {
    match provider {
        "bedrock" => "Amazon Bedrock",
        "vertex" => "Google Vertex AI",
        "foundry" => "Microsoft Foundry",
        "anthropicAws" => "Claude Platform on AWS",
        "anthropicGoogleCloud" => "Claude Platform on Google Cloud",
        "mantle" => "Amazon Bedrock (Mantle)",
        _ => "Cloud gateway",
    }
}

impl Environment {
    pub fn current(cwd: &Path, bare: bool, signed_in: bool, source: Option<&str>) -> Environment {
        let first_party_base_url = crate::runtime_env::var("ANTHROPIC_BASE_URL")
            .ok()
            .filter(|url| !url.is_empty())
            .is_none_or(|url| url.trim_end_matches('/') == "https://api.anthropic.com");
        let helper = crate::config::load_settings(cwd, None, None, false).merged.api_key_helper.is_some();
        let sources = crate::config::settings_sources();
        let admin_env = sources
            .iter()
            .filter(|(source, _)| source == "policySettings")
            .filter_map(|(_, value)| value.get("env").and_then(|env| env.as_object()))
            .flat_map(|env| env.keys().cloned())
            .collect();
        let console_only = sources
            .iter()
            .rev()
            .find_map(|(_, value)| value.get("forceLoginMethod").and_then(|method| method.as_str()))
            == Some("console");
        // `[dl().source, qm(...).source].find(...)`: the credential names the
        // message blames the session's lack of a subscription on.
        let credential = ["ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_API_KEY"]
            .into_iter()
            .find(|name| set(name))
            .map(str::to_string)
            .or_else(|| source.filter(|name| matches!(*name, "ANTHROPIC_AUTH_TOKEN" | "ANTHROPIC_API_KEY" | "apiKeyHelper")).map(str::to_string))
            .or_else(|| helper.then(|| "apiKeyHelper".to_string()));
        Environment {
            subscriber: crate::tools::remote_trigger::claude_ai_subscriber(),
            provider: provider(),
            first_party_base_url,
            bare,
            credential,
            signed_in,
            admin_env,
            console_only,
        }
    }

    fn provider_gap(&self) -> Option<Gap> {
        (self.provider != "firstParty").then(|| Gap::Provider(provider_label(self.provider)))
    }

    fn gap(&self, kind: Kind, name: &str) -> Option<Gap> {
        match kind {
            AnthropicApi if name == "logout" && matches!(self.provider, "bedrock" | "vertex" | "foundry")
                && !crate::org_state::live_hybrid_organizations().is_empty() => None,
            AnthropicApi => self.provider_gap(),
            Subscription => {
                let listed = availability(name);
                let available = if listed.is_empty() {
                    self.subscriber
                } else {
                    listed.iter().any(|entry| match *entry {
                        "claude-ai" => self.subscriber,
                        "console" => !self.subscriber && self.provider == "firstParty" && self.first_party_base_url,
                        _ => false,
                    })
                };
                let provider = self.provider_gap();
                if available || provider.is_some() {
                    return if available { None } else { provider };
                }
                if listed.contains(&"console") {
                    return Some(Gap::Variable("ANTHROPIC_BASE_URL"));
                }
                match policy_gate(name) {
                    Some(policy) if !crate::policy_limits::command_gate_allows(policy) => Some(Gap::DeniedAfterSignIn),
                    _ => Some(Gap::SignIn),
                }
            }
            NonessentialTraffic => set("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC").then_some(Gap::Variable("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC")),
            FeatureFlags if name == "remote-control" => {
                (!crate::cloud::remote_control_by_plan()).then(|| Gap::Variable(crate::cloud::remote_control_flags_off_by()))
            }
            FeatureFlags => feature_flags_off_by().map(Gap::Variable),
        }
    }

    fn command_gap(&self, name: &str) -> Option<Gap> {
        // A relay needs no Claude subscription.
        if self.bare || name == "remote-control" && crate::bridge::endpoint::relay_named() {
            return None;
        }
        let (_, kinds) = TABLE.iter().find(|(entry, _)| *entry == name)?;
        kinds.iter().find_map(|kind| self.gap(*kind, name))
    }

    pub fn reason(&self, name: &str) -> Option<String> {
        match self.command_gap(name)? {
            Gap::DeniedAfterSignIn => None,
            Gap::Provider(label) => Some(format!("/{name} isn't available with {label}. See {DOCS}/feature-availability")),
            Gap::Variable(variable) => {
                let admin = if self.admin_env.iter().any(|entry| entry == variable) { " Your admin set it." } else { "" };
                Some(format!("/{name} isn't available while {variable} is set.{admin}"))
            }
            Gap::SignIn => {
                let suffix = if let Some(credential) = &self.credential {
                    format!(" This session uses {credential} instead.")
                } else if !self.signed_in && !crate::env_registry::env_bool("DISABLE_LOGIN_COMMAND") && !self.console_only {
                    " Run /login to sign in with one.".to_string()
                } else {
                    " Run /status to see how this session is signed in.".to_string()
                };
                Some(format!("/{name} needs a Claude subscription.{suffix}"))
            }
        }
    }

    pub fn features_row(&self) -> Option<(&'static str, String)> {
        let general = self
            .provider_gap()
            .or_else(|| self.gap(NonessentialTraffic, ""))
            .or_else(|| self.gap(FeatureFlags, ""));
        match general? {
            Gap::Provider(label) => Some(("Features", format!("some aren't available with {label}: {DOCS}/feature-availability"))),
            Gap::Variable(variable) => {
                let wanted = Gap::Variable(variable);
                let names: Vec<String> = TABLE
                    .iter()
                    .filter(|(name, _)| self.command_gap(name).as_ref() == Some(&wanted))
                    .map(|(name, _)| format!("/{name}"))
                    .collect();
                let such = if names.is_empty() { String::new() } else { format!(", such as {}", names.join(", ")) };
                let anchor = if variable == "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC" { "" } else { "#features-that-need-feature-flag-fetching" };
                Some(("Features", format!("some aren't available while {variable} is set{such}: {DOCS}/env-vars{anchor}")))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(subscriber: bool, provider: &'static str) -> Environment {
        Environment {
            subscriber,
            provider,
            first_party_base_url: true,
            bare: false,
            credential: None,
            signed_in: false,
            admin_env: Vec::new(),
            console_only: false,
        }
    }

    #[test]
    fn a_signed_out_session_is_told_to_sign_in() {
        assert_eq!(
            env(false, "firstParty").reason("desktop").as_deref(),
            Some("/desktop needs a Claude subscription. Run /login to sign in with one.")
        );
    }

    #[test]
    fn a_credential_is_named_when_one_is_in_use() {
        let mut environment = env(false, "firstParty");
        environment.credential = Some("ANTHROPIC_API_KEY".into());
        assert_eq!(
            environment.reason("chrome").as_deref(),
            Some("/chrome needs a Claude subscription. This session uses ANTHROPIC_API_KEY instead.")
        );
    }

    #[test]
    fn a_provider_closes_every_table_command() {
        assert_eq!(
            env(true, "bedrock").reason("advisor").as_deref(),
            Some("/advisor isn't available with Amazon Bedrock. See https://code.claude.com/docs/en/feature-availability")
        );
    }

    #[test]
    fn organization_sign_in_opens_logout_only_on_supported_cloud_providers() {
        crate::org_state::set_live_hybrid_for_test(Some("org"));
        for provider in ["bedrock", "vertex", "foundry"] {
            let environment = env(false, provider);
            assert_eq!(environment.reason("logout"), None);
            assert!(environment.reason("advisor").is_some());
        }
        assert!(env(false, "mantle").reason("logout").is_some());
        crate::org_state::set_live_hybrid_for_test(None);
        let _stub = crate::keychain::stub_security(|_, _| crate::keychain::Run {
            exit: Some(44), stdout: String::new(), stderr: String::new(), timed_out: false, signalled: false,
        });
        assert!(env(false, "vertex").reason("logout").is_some());
    }

    #[test]
    fn unlisted_commands_have_no_reason() {
        assert_eq!(env(false, "firstParty").reason("zzz"), None);
    }

    #[test]
    fn the_status_row_lists_the_commands_a_variable_closes() {
        crate::runtime_env::set_var("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1");
        let row = env(false, "firstParty").features_row().map(|(_, value)| value);
        crate::runtime_env::remove_var("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC");
        assert_eq!(
            row.as_deref(),
            Some("some aren't available while CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC is set, such as /advisor, /artifact-diagramming, /design, /design-login, /design-sync, /import, /skill-doctor: https://code.claude.com/docs/en/env-vars")
        );
    }

    #[test]
    fn a_provider_row_links_the_availability_page() {
        assert_eq!(
            env(false, "bedrock").features_row().map(|(_, value)| value).as_deref(),
            Some("some aren't available with Amazon Bedrock: https://code.claude.com/docs/en/feature-availability")
        );
    }
}
