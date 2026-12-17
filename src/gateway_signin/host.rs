use crate::util::string_enum;
use std::time::Duration;

use serde_json::Value;

use super::networks;
use super::tls::Probe;

string_enum! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum NamedBy {
        Administrator = "administrator",
        Developer = "developer",
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Basis {
    Listed,
    Network(Option<String>),
    Vouched,
    Allowlisted { entry: String, judged: Probe },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Unresolved {
    Proxy,
    Gateway,
    Host,
    Voucher,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Refusal {
    General(String),
    Unresolved(String, Unresolved),
    DeclaredNetwork(String),
    PublicAddress(String),
}

impl Refusal {
    pub(crate) fn message(&self) -> &str {
        match self {
            Refusal::General(m) | Refusal::Unresolved(m, _) | Refusal::DeclaredNetwork(m) | Refusal::PublicAddress(m) => m,
        }
    }
}

pub(crate) const VOUCHING: [&str; 2] = ["claude.fedstart.com", "claude.palantirfedstart.com"];
const VOUCH_TIMEOUT_MS: u64 = 5000;
const HOST_CHECK_PATH: &str = "/gateway-api/gateway-hosts/check";
const HOST_CHECK_LIMIT: usize = 8192;
const NOT_RECOGNIZED: &str = "when asked, it did not name a recognized Claude gateway host that serves it";

pub(crate) async fn judge(url: &str, internal_networks: &[String], named_by: NamedBy) -> Result<Basis, Refusal> {
    match check(url, internal_networks).await {
        Ok(basis) => Ok(basis),
        Err(refusal @ Refusal::PublicAddress(_)) if named_by == NamedBy::Administrator => match customer_allowlist(url).await {
            Some((entry, judged)) => Ok(Basis::Allowlisted { entry, judged }),
            None => Err(refusal),
        },
        Err(refusal) => Err(refusal),
    }
}

fn dns_name(host: &str) -> bool {
    static NAME: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?(?:\.[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?)+$").unwrap());
    host.len() <= 253 && NAME.is_match(host)
}

fn vouchable(url: &reqwest::Url, host: &str) -> bool {
    url.scheme() == "https" && url.port().is_none() && !networks::is_ipv4(host) && !networks::is_ipv6(host) && dns_name(host)
}

async fn check(url: &str, internal_networks: &[String]) -> Result<Basis, Refusal> {
    let parsed = reqwest::Url::parse(url).map_err(|error| Refusal::General(error.to_string()))?;
    let host = super::address::hostname(url);
    let literal = networks::is_ipv4(&host) || networks::is_ipv6(&host);
    if parsed.scheme() == "https" && VOUCHING.contains(&host.as_str()) {
        return Ok(Basis::Listed);
    }
    let declared = if parsed.scheme() == "https" { networks::declared(internal_networks).map_err(Refusal::General)? } else { Vec::new() };
    let refusal = match resolve(&parsed, &host, literal, &declared).await {
        Ok(network) => return Ok(Basis::Network(network)),
        Err(refusal) => refusal,
    };
    let unresolved_proxy = matches!(refusal, Refusal::Unresolved(_, Unresolved::Proxy));
    if matches!(refusal, Refusal::DeclaredNetwork(_)) || unresolved_proxy || !vouchable(&parsed, &host) {
        return Err(refusal);
    }
    let proxied = super::tls::proxy_for(url).is_some();
    if matches!(refusal, Refusal::Unresolved(..)) && !proxied {
        return Err(refusal);
    }
    let reason = match &refusal {
        Refusal::Unresolved(..) => None,
        other => Some(other.message().to_string()),
    };
    match vouch(&host, proxied, reason.as_deref()).await? {
        Some(voucher) => {
            super::log("DEBUG", &format!("[gateway] {host} accepted: vouched for by {voucher}"));
            Ok(Basis::Vouched)
        }
        None => Err(refusal),
    }
}

async fn resolve(url: &reqwest::Url, host: &str, literal: bool, declared: &[String]) -> Result<Option<String>, Refusal> {
    let shown_host = if networks::is_ipv6(host) { format!("[{host}]:{}", url.port().unwrap_or(if url.scheme() == "http" { 80 } else { 443 })) } else { host.to_string() };
    let proxy = super::tls::proxy_for(url.as_str());
    if let Some((proxy_uri, _)) = &proxy {
        let proxy_host = proxy_uri.host().unwrap_or_default().trim_start_matches('[').trim_end_matches(']').to_string();
        let addresses = if proxy_host.is_empty() {
            Err(())
        } else if networks::is_ipv4(&proxy_host) || networks::is_ipv6(&proxy_host) {
            Ok(vec![proxy_host.clone()])
        } else {
            lookup(&proxy_host).await
        };
        let Ok(addresses) = addresses else {
            return Err(Refusal::Unresolved("Could not resolve the configured HTTP proxy. Connect to your organization's network and try again.".into(), Unresolved::Proxy));
        };
        if addresses.is_empty() || addresses.iter().any(|address| !networks::private(address)) {
            return Err(Refusal::General(format!(
                "Gateway login would go through proxy {proxy_host}, which is not on a private network. Add {shown_host} to NO_PROXY for a direct connection, or use a proxy on your organization's private network."
            )));
        }
    }
    let addresses = if literal {
        vec![host.to_string()]
    } else {
        lookup(host).await.map_err(|()| Refusal::Unresolved(format!("Could not resolve gateway host {host}. Connect to your organization's network and try again."), Unresolved::Gateway))?
    };
    if addresses.is_empty() {
        return Err(Refusal::Unresolved(format!("Could not resolve gateway host {host}."), Unresolved::Gateway));
    }
    let network = declared.iter().find(|block| addresses.iter().any(|address| networks::contains(address, block))).cloned();
    let outside = addresses.iter().find(|address| match &network {
        Some(block) => !networks::contains(address, block),
        None => !networks::private(address),
    });
    if let (Some(outside), Some(block)) = (outside, &network) {
        return Err(Refusal::DeclaredNetwork(format!(
            "Every address for gateway host {host} must be inside its declared network {block}, and it also resolves to {outside}. Publish only records inside {block} for it."
        )));
    }
    if let Some(outside) = outside {
        let some_private = addresses.iter().any(|address| networks::private(address));
        let declared_note = if declared.is_empty() { String::new() } else { format!(", outside the networks declared in managed settings ({})", declared.join(", ")) };
        let advice = if some_private {
            "Every address for a gateway host must be private \u{2014} if this is a dual-stack DNS name, publish only private records for it (for example, remove the public AAAA record)."
        } else if literal {
            "Use your gateway's private (internal) address or DNS name instead."
        } else {
            "Connect to your organization's network and try again."
        };
        return Err(Refusal::PublicAddress(format!(
            "Gateway hosts must be on your organization's private network; {host} resolves to the public (or unrecognized) address {outside}{declared_note}. {advice}"
        )));
    }
    if let (Some(block), Some(_)) = (&network, &proxy) {
        return Err(Refusal::DeclaredNetwork(format!(
            "{host} is on the declared network {block}, which Claude Code checks over a direct connection, not through an HTTP proxy. Add {shown_host} to NO_PROXY and try again."
        )));
    }
    Ok(network)
}

async fn lookup(host: &str) -> Result<Vec<String>, ()> {
    let found = tokio::time::timeout(Duration::from_secs(10), tokio::net::lookup_host((host, 0))).await.map_err(|_| ())?.map_err(|_| ())?;
    let mut addresses: Vec<String> = Vec::new();
    for address in found {
        let text = address.ip().to_string();
        if !addresses.contains(&text) {
            addresses.push(text);
        }
    }
    Ok(addresses)
}

enum CheckFailure {
    NotAnswer(String),
    Unanswered { text: String, kind: &'static str },
}

impl CheckFailure {
    fn text(&self) -> &str {
        match self {
            CheckFailure::NotAnswer(text) | CheckFailure::Unanswered { text, .. } => text,
        }
    }
}

fn retry_advice(failure: &CheckFailure, otherwise: &str) -> String {
    match failure {
        CheckFailure::NotAnswer(_) | CheckFailure::Unanswered { kind: "http-status", .. } => "Try again in a few minutes.".into(),
        CheckFailure::Unanswered { kind: "proxy-auth", .. } => "Claude Code has no credentials this proxy accepts: configure them in the proxy address or a proxyAuthHelper.".into(),
        CheckFailure::Unanswered { .. } => otherwise.into(),
    }
}

fn network_text(error: &reqwest::Error) -> String {
    let full = super::tls::error_text(error);
    let text: String = full.chars().map(|c| if (' '..='~').contains(&c) { c } else { '?' }).collect();
    let text = super::cut_utf16(text.trim(), 160);
    let lower = text.to_ascii_lowercase();
    if error.is_timeout() || lower.contains("timed out") {
        return "timed out".into();
    }
    if lower.contains("connection refused") {
        return "connection refused".into();
    }
    if lower.contains("dns error") || lower.contains("failed to lookup") || lower.contains("nodename nor servname") {
        return "the name does not resolve".into();
    }
    if lower.contains("notvalidforname") || lower.contains("not valid for name") {
        return "TLS connection not accepted: the certificate is for another name".into();
    }
    if lower.contains("certificate") || lower.contains("tls") || lower.contains("ssl") {
        return format!("TLS connection not accepted: {text}");
    }
    text
}

async fn host_check(deployment: &str, host: &str, timeout_ms: u64) -> Result<Value, CheckFailure> {
    let mut url = reqwest::Url::parse(&format!("https://{deployment}{HOST_CHECK_PATH}")).map_err(|error| CheckFailure::NotAnswer(error.to_string()))?;
    url.query_pairs_mut().append_pair("host", host);
    let client = crate::onboarding::provider::extra_roots(crate::runtime_env::http_builder().redirect(reqwest::redirect::Policy::none()).timeout(Duration::from_millis(timeout_ms)))
        .build()
        .unwrap_or_default();
    let response = client
        .get(url)
        .header("accept", "application/json")
        .header("user-agent", super::user_agent())
        .send()
        .await
        .map_err(|error| CheckFailure::Unanswered { text: network_text(&error), kind: "no-answer" })?;
    let status = response.status().as_u16();
    if status == 407 {
        return Err(CheckFailure::Unanswered { text: "the proxy requires authentication, HTTP 407".into(), kind: "proxy-auth" });
    }
    if status == 429 || (500..=599).contains(&status) {
        return Err(CheckFailure::Unanswered { text: format!("HTTP {status}"), kind: "http-status" });
    }
    if status != 200 {
        return Err(CheckFailure::NotAnswer(format!("HTTP {status}")));
    }
    if response.content_length().is_some_and(|length| length as usize > HOST_CHECK_LIMIT) {
        return Err(CheckFailure::NotAnswer("answer exceeds size limit".into()));
    }
    let body = response.bytes().await.map_err(|error| CheckFailure::Unanswered { text: network_text(&error), kind: "no-answer" })?;
    if body.len() > HOST_CHECK_LIMIT {
        return Err(CheckFailure::NotAnswer("answer exceeds size limit".into()));
    }
    let parsed: Value = serde_json::from_slice(&body).map_err(|_| CheckFailure::NotAnswer("not a host-check answer (not JSON)".into()))?;
    let shaped = parsed.get("host").is_some_and(Value::is_string)
        && parsed.get("listed").is_some_and(Value::is_boolean)
        && parsed.get("served").is_some_and(|served| served.is_boolean() || served.is_null());
    if !shaped {
        return Err(CheckFailure::NotAnswer("not a host-check answer (unrecognized JSON)".into()));
    }
    if parsed["host"].as_str() != Some(host.to_lowercase().trim_end_matches('.')) {
        return Err(CheckFailure::NotAnswer("it answered about another hostname".into()));
    }
    Ok(parsed)
}

fn canonical_deployment(canonical: Option<&str>) -> Option<String> {
    let url = reqwest::Url::parse(canonical?).ok()?;
    if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() || url.port().is_some() {
        return None;
    }
    url.host_str().map(|host| host.trim_end_matches('.').to_string())
}

async fn vouch(host: &str, proxied: bool, reason: Option<&str>) -> Result<Option<String>, Refusal> {
    let answer = match host_check(host, host, VOUCH_TIMEOUT_MS).await {
        Ok(answer) => answer,
        Err(failure @ CheckFailure::NotAnswer(_)) => {
            super::log("DEBUG", &format!("[gateway] {host} not vouched: no host-check answer from it ({})", failure.text()));
            return Ok(None);
        }
        Err(failure) => {
            super::log("WARN", &format!("[gateway] {host} could not be asked which deployment serves it ({})", failure.text()));
            let asked = format!("could not be asked {}whether it is a recognized Claude gateway host ({})", if proxied { "through the configured proxy " } else { "" }, failure.text());
            let or_own = reason.map_or(String::new(), |reason| format!(" Or, if your organization runs the gateway at {host} itself: {reason}"));
            return Err(Refusal::Unresolved(format!("{host} {asked}. {}{or_own}", retry_advice(&failure, "Check your network connection and try again.")), Unresolved::Host));
        }
    };
    let deployment = if answer["listed"].as_bool() == Some(true) { canonical_deployment(answer.get("canonical").and_then(Value::as_str)) } else { None };
    let Some(deployment) = deployment else {
        super::log("DEBUG", &format!("[gateway] {host} not vouched: its own host-check answer disowns it or names no vouching deployment"));
        return Ok(None);
    };
    Ok(confirm(&deployment, host).await?.then_some(deployment))
}

async fn confirm(deployment: &str, host: &str) -> Result<bool, Refusal> {
    if !VOUCHING.contains(&deployment) {
        super::log("DEBUG", &format!("[gateway] {host} not vouched: it names no recognized vouching deployment"));
        return Ok(false);
    }
    let answer = host_check(deployment, host, VOUCH_TIMEOUT_MS).await.map_err(|failure| {
        super::log("WARN", &format!("[gateway] could not confirm {host} with {deployment}: {}", failure.text()));
        Refusal::Unresolved(
            format!(
                "{deployment} could not confirm that {host} is a recognized Claude gateway host ({}). {}",
                failure.text(),
                retry_advice(&failure, &format!("Your network must allow HTTPS connections to {deployment}, and {host} must point at it in DNS. Try again."))
            ),
            Unresolved::Voucher,
        )
    })?;
    if answer["listed"].as_bool() != Some(true) {
        super::log("DEBUG", &format!("[gateway] {host} not vouched: {deployment} does not list it"));
        return Ok(false);
    }
    match answer["served"].as_bool() {
        Some(true) => Ok(true),
        None => Err(Refusal::Unresolved(format!("{deployment} could not confirm right now that {host} is a recognized Claude gateway host (it could not check DNS). Try again in a few minutes."), Unresolved::Voucher)),
        Some(false) => Err(Refusal::Unresolved(
            format!("{deployment} reports that {host}, one of its gateway hosts, does not currently point at it in DNS (a record that host's administrator can correct)."),
            Unresolved::Voucher,
        )),
    }
}

const ALLOWLIST_KEY: &str = "fa1b59ed47a63ea89b36bbb033a12fbfc68878f4eba30bf33d02ae50c0078d10";
const ALLOWLIST: [(&str, &str); 4] = [
    ("c028ad45a4a145ff5902a1c6d213d0cc7e26ba7b9980642d5a0f6643dbcc6f40", "2027-11-22"),
    ("d59c6a89446e53f96f74e8968c737657a9d67fb5ed49a317d7ffc83ec90c2581", "2027-11-22"),
    ("577e99b203598104658ef51009a6708354a64fc62671e6f8d52c08e0b2c47d91", "2027-11-22"),
    ("9093115ccf5de088a0ba25ea6f1c6045f856fcc8a2b33a65ee308872b00a3a76", "2027-11-22"),
];
const BUILD_TIME_MS: i64 = 1_796_359_571_000;

pub(crate) fn current_entries(now: i64) -> Vec<&'static str> {
    ALLOWLIST
        .iter()
        .filter(|(_, not_after)| {
            chrono::NaiveDate::parse_from_str(not_after, "%Y-%m-%d").ok().and_then(|day| day.and_hms_opt(0, 0, 0)).map(|day| day.and_utc().timestamp_millis()).is_some_and(|end| now < end && end <= BUILD_TIME_MS + 31_622_400_000)
        })
        .map(|(fact, _)| *fact)
        .collect()
}

fn fact_hash(fact: &str) -> String {
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, ALLOWLIST_KEY.as_bytes());
    ring::hmac::sign(&key, fact.as_bytes()).as_ref().iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) fn entry_id(facts: &[&str]) -> String {
    use sha2::Digest as _;
    let mut sorted: Vec<&str> = facts.to_vec();
    sorted.sort_unstable();
    sha2::Sha256::digest(sorted.join("\n").as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect()
}

async fn customer_allowlist(url: &str) -> Option<(String, Probe)> {
    if !url.starts_with("https:") {
        return None;
    }
    let entries = current_entries(super::now_ms());
    super::log("DEBUG", &format!("[gateway] customer allowlist: {} of {} entries count on this date", entries.len(), ALLOWLIST.len()));
    if entries.is_empty() {
        return None;
    }
    let judged = match super::tls::probe(url, 10_000, None, None).await {
        Ok(judged) => judged,
        Err(error) => {
            super::log("DEBUG", &format!("[gateway] customer allowlist: no usable connection to {url}: {error}"));
            return None;
        }
    };
    let facts: Vec<String> = std::iter::once(format!("host:{}", judged.hostname)).chain(networks::cidr_facts(&judged.remote_address)).map(|fact| fact_hash(&fact)).collect();
    let matched = entries.iter().find(|fact| facts.iter().any(|held| held == *fact));
    super::log(
        "DEBUG",
        &format!(
            "[gateway] customer allowlist: {}, answered from {}: matches {} entry",
            judged.hostname,
            if judged.remote_address.is_empty() { "an unknown address" } else { &judged.remote_address },
            if matched.is_some() { "an" } else { "no" }
        ),
    );
    matched.map(|fact| (entry_id(&[fact]), judged))
}

pub(crate) fn current_entry_ids() -> Vec<String> {
    current_entries(super::now_ms()).into_iter().map(|fact| entry_id(&[fact])).collect()
}
