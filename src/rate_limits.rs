use std::sync::Mutex;

use reqwest::header::HeaderMap;

use crate::usage_limits::low_priority::{self, Offer};

const OVERAGE_GROUP: &str = "anthropic-ratelimit-unified-overage-group";
const DAILY_CAP_PAUSED: &str = "anthropic-ratelimit-unified-overage-daily-cap-paused";
const OVERAGE_SCOPE: &str = "anthropic-ratelimit-unified-overage-scope";
const OVERAGE_PERIOD: &str = "anthropic-ratelimit-unified-overage-period";
const OVERAGE_DISABLED_REASON: &str = "anthropic-ratelimit-unified-overage-disabled-reason";
const REPRESENTATIVE_CLAIM: &str = "anthropic-ratelimit-unified-representative-claim";
const OVERAGE_STATUS: &str = "anthropic-ratelimit-unified-overage-status";

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Extra {
    pub overage_group: Option<String>,
    pub daily_cap_paused: bool,
    pub member_spend_period: Option<Option<String>>,
    pub low_priority: Offer,
}

static EXTRA: Mutex<Option<Extra>> = Mutex::new(None);

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

fn scope(headers: &HeaderMap) -> Option<&str> {
    header(headers, OVERAGE_SCOPE).filter(|scope| matches!(*scope, "service" | "channel" | "group_pool" | "organization"))
}

fn member_spend(headers: &HeaderMap) -> Option<Option<String>> {
    if header(headers, OVERAGE_DISABLED_REASON) != Some("org_spend_cap_reached") || headers.contains_key(OVERAGE_SCOPE) {
        return None;
    }
    match header(headers, OVERAGE_PERIOD) {
        None => Some(None),
        Some(period @ ("daily" | "weekly" | "monthly")) => Some(Some(period.to_string())),
        Some(_) => None,
    }
}

pub fn parse(headers: &HeaderMap) -> Extra {
    let group = (scope(headers) == Some("group_pool")
        && crate::tips::provider() == "firstParty"
        && crate::runtime_env::var_os("ANTHROPIC_UNIX_SOCKET").is_none())
    .then(|| header(headers, OVERAGE_GROUP))
    .flatten()
    .map(str::trim)
    .filter(|group| !group.is_empty())
    .map(str::to_string);
    Extra {
        overage_group: group,
        daily_cap_paused: header(headers, DAILY_CAP_PAUSED) == Some("true"),
        member_spend_period: member_spend(headers),
        low_priority: low_priority::offer_of(headers),
    }
}

pub fn current() -> Extra {
    EXTRA.lock().unwrap_or_else(|error| error.into_inner()).clone().unwrap_or_default()
}

pub fn names_limit(headers: &HeaderMap) -> bool {
    header(headers, REPRESENTATIVE_CLAIM).is_some_and(|v| !v.is_empty()) || header(headers, OVERAGE_STATUS).is_some_and(|v| !v.is_empty())
}

pub fn observe_response(headers: &HeaderMap) {
    let extra = parse(headers);
    *EXTRA.lock().unwrap_or_else(|error| error.into_inner()) = Some(extra);
    low_priority::observe_response(headers, crate::quota_state::now_ms());
}

pub fn request_headers() -> Vec<(&'static str, &'static str)> {
    if crate::tips::provider() != "firstParty" {
        return Vec::new();
    }
    low_priority::request_header(crate::quota_state::now_ms()).into_iter().collect()
}

pub fn retry_after_failure(
    status: Option<u16>,
    headers: Option<&HeaderMap>,
    capacity_error: bool,
    main_query: bool,
    marked_at_dispatch: bool,
    wait: &mut Option<low_priority::Wait>,
) -> Option<(f64, u32)> {
    let failure = low_priority::Failure {
        headers,
        rate_limited: status == Some(429),
        names_limit: headers.is_some_and(names_limit),
        capacity_error,
        main_query,
        retryable_source: main_query,
        marked_at_dispatch,
    };
    low_priority::on_failure(&failure, wait, crate::quota_state::now_ms())
}

pub fn served(wait: &mut Option<low_priority::Wait>) {
    low_priority::served(wait, crate::quota_state::now_ms());
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::HeaderValue;

    #[test]
    fn member_spend_needs_cap_without_scope() {
        let mut headers = HeaderMap::new();
        headers.insert(OVERAGE_DISABLED_REASON, HeaderValue::from_static("org_spend_cap_reached"));
        assert_eq!(member_spend(&headers), Some(None));
        headers.insert(OVERAGE_PERIOD, HeaderValue::from_static("weekly"));
        assert_eq!(member_spend(&headers), Some(Some("weekly".into())));
        headers.insert(OVERAGE_SCOPE, HeaderValue::from_static("organization"));
        assert_eq!(member_spend(&headers), None);
    }
}
