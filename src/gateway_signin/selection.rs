use serde_json::{Map, Value};

use super::host::NamedBy;

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Pins {
    pub method: Option<String>,
    pub url: Option<String>,
    pub internal_networks: Option<Vec<String>>,
}

impl Pins {
    pub(crate) fn from_policy(policy: Option<&Map<String, Value>>) -> Pins {
        let Some(policy) = policy else { return Pins::default() };
        Pins {
            method: policy.get("forceLoginMethod").and_then(Value::as_str).map(str::to_string),
            url: policy.get("forceLoginGatewayUrl").and_then(Value::as_str).map(str::to_string),
            internal_networks: policy.get("gatewayInternalNetworks").and_then(Value::as_array).map(|list| {
                list.iter().map(|entry| entry.as_str().map_or_else(|| super::networks::UNREADABLE.to_string(), str::to_string)).collect()
            }),
        }
    }

    pub(crate) fn require_gateway(&self) -> bool {
        self.method.as_deref() == Some("gateway") || self.url.is_some()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Target {
    pub url: Option<String>,
    pub named_by: NamedBy,
    pub internal_networks: Vec<String>,
}

impl Target {
    pub(crate) fn caption(&self, user_settings_path: &str) -> String {
        match self.named_by {
            NamedBy::Developer => format!("Gateway URL from your settings file ({user_settings_path}), not from your organization's managed settings."),
            NamedBy::Administrator => "Your organization's gateway URL, set by managed settings.".into(),
        }
    }
}

fn policy() -> Option<Map<String, Value>> {
    crate::managed_settings::resolve()
}

pub(crate) fn pins() -> Pins {
    Pins::from_policy(policy().as_ref())
}

pub(crate) fn policy_requires_gateway() -> bool {
    pins().require_gateway()
}

fn user_settings() -> Option<Value> {
    crate::config::settings_sources().into_iter().find(|(name, _)| name == "userSettings").map(|(_, value)| value).or_else(|| {
        let text = std::fs::read_to_string(crate::config::config_dir().join("settings.json")).ok()?;
        serde_json::from_str(&text).ok()
    })
}

pub(crate) fn named_in(settings: Option<&Value>) -> Option<String> {
    let settings = settings?;
    (settings.get("forceLoginMethod").and_then(Value::as_str) == Some("gateway")).then(|| settings.get("forceLoginGatewayUrl").and_then(Value::as_str).map(str::to_string)).flatten()
}

pub(crate) fn gateway_not_allowed(policy: Option<&Map<String, Value>>, unreadable: bool) -> bool {
    if unreadable {
        return true;
    }
    policy.and_then(|policy| policy.get("allowedProviders")).and_then(Value::as_array).is_some_and(|list| !list.iter().any(|entry| entry.as_str() == Some("gateway")))
}

pub(crate) fn developer_gateway_from(user: Option<&Value>, policy: Option<&Map<String, Value>>, unreadable: bool) -> Option<String> {
    let url = named_in(user)?;
    if policy.is_some() || gateway_not_allowed(policy, unreadable) {
        return None;
    }
    Some(url)
}

pub(crate) fn developer_gateway() -> Option<String> {
    developer_gateway_from(user_settings().as_ref(), policy().as_ref(), crate::managed_settings::load_failed())
}

pub(crate) fn target_from(pins: &Pins, merged_method: Option<&str>, developer: Option<String>) -> Option<Target> {
    if pins.require_gateway() {
        return Some(Target { url: pins.url.clone(), named_by: NamedBy::Administrator, internal_networks: pins.internal_networks.clone().unwrap_or_default() });
    }
    if matches!(merged_method, Some("console" | "claudeai")) {
        return None;
    }
    developer.map(|url| Target { url: Some(url), named_by: NamedBy::Developer, internal_networks: Vec::new() })
}

pub(crate) fn target() -> Option<Target> {
    let merged = crate::config::merged_setting("forceLoginMethod");
    target_from(&pins(), merged.as_ref().and_then(Value::as_str), developer_gateway())
}

pub(crate) fn required_method() -> Option<String> {
    if policy_requires_gateway() {
        return Some("gateway".into());
    }
    crate::config::merged_setting("forceLoginMethod").and_then(|value| value.as_str().map(str::to_string)).filter(|method| method != "gateway")
}

pub(crate) fn refused_from(url: &str, policy: Option<&Map<String, Value>>, user: Option<&Value>) -> bool {
    let pins = Pins::from_policy(policy);
    let names_this = super::address::same_gateway(pins.url.as_deref(), url);
    let without_url = pins.url.is_none() && pins.method.as_deref() == Some("gateway");
    let refused = if without_url { super::address::same_gateway(named_in(user).as_deref(), url) } else { policy.is_some() };
    refused && !names_this
}

pub(crate) fn refused(url: &str) -> bool {
    refused_from(url, policy().as_ref(), user_settings().as_ref())
}
