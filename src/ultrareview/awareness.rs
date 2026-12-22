use std::sync::Mutex;
use std::time::Duration;

use serde_json::Value;

use super::{config, org_request, API};

const MAX_SHOWINGS: u64 = 5;
const PROSE_POINTER: &str = "ultrareview-prose-pointer";
const POST_COMMIT: &str = "ultrareview-post-commit";
const DOCS: &str = "https://code.claude.com/docs/en/ultrareview";

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Quota {
    pub reviews_used: f64,
    pub reviews_limit: f64,
    pub reviews_remaining: f64,
    pub is_overage: bool,
}

enum Slot {
    Unread,
    Reading,
    Read(Option<Quota>),
}

static QUOTA: Mutex<Slot> = Mutex::new(Slot::Unread);

fn parse_quota(body: &Value) -> Option<Quota> {
    let number = |key: &str| body.get(key).filter(|value| value.is_number()).and_then(Value::as_f64);
    Some(Quota {
        reviews_used: number("reviews_used")?,
        reviews_limit: number("reviews_limit")?,
        reviews_remaining: number("reviews_remaining")?,
        is_overage: body.get("is_overage")?.as_bool()?,
    })
}

async fn fetch_quota() -> Option<Quota> {
    let token = crate::cloud::claude_ai_token()?;
    let org = crate::cloud::organization_uuid().unwrap_or_default();
    let response = review_get("quota", &token, &org, Duration::from_millis(3000)).await;
    let Some(response) = response.filter(|response| response.status().is_success()) else {
        return None;
    };
    let body = response.json::<Value>().await.ok()?;
    let quota = parse_quota(&body);
    if quota.is_none() {
        crate::skills::debug_log_line("fetchUltrareviewQuota schema mismatch: the quota did not have the expected fields");
    }
    quota
}

async fn review_get(path: &str, token: &str, org: &str, timeout: Duration) -> Option<reqwest::Response> {
    if config::growthbook_feature("tengu_ancient_pudding").and_then(|value| value.as_bool()) == Some(true) {
        let response = org_request(crate::cloud::http_client().get(format!("{API}/v1/code/ultrareview/{path}")), token, org)
            .timeout(timeout)
            .send()
            .await
            .ok()?;
        if response.status().as_u16() != 404 {
            return Some(response);
        }
    }
    org_request(crate::cloud::http_client().get(format!("{API}/v1/ultrareview/{path}")), token, org).timeout(timeout).send().await.ok()
}

pub async fn load_quota() -> Option<Quota> {
    if let Ok(slot) = QUOTA.lock() {
        if let Slot::Read(quota) = *slot {
            return quota;
        }
    }
    if let Ok(mut slot) = QUOTA.lock() {
        *slot = Slot::Reading;
    }
    let quota = fetch_quota().await;
    if let Ok(mut slot) = QUOTA.lock() {
        *slot = Slot::Read(quota);
    }
    quota
}

pub fn quota() -> Option<Quota> {
    let start = {
        let Ok(mut slot) = QUOTA.lock() else { return None };
        match *slot {
            Slot::Read(quota) => return quota,
            Slot::Reading => false,
            Slot::Unread => {
                *slot = Slot::Reading;
                true
            }
        }
    };
    if start {
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn(async {
                    let quota = fetch_quota().await;
                    if let Ok(mut slot) = QUOTA.lock() {
                        *slot = Slot::Read(quota);
                    }
                });
            }
            Err(_) => {
                if let Ok(mut slot) = QUOTA.lock() {
                    *slot = Slot::Unread;
                }
            }
        }
    }
    None
}

pub fn surface_on(surface: &str) -> bool {
    if !super::available() || !crate::policy_limits::allowed("allow_remote_sessions") {
        return false;
    }
    config::growthbook_feature("tengu_ultrareview_awareness")
        .and_then(|value| value.get(surface).cloned())
        == Some(Value::Bool(true))
}

pub fn has_run_review() -> bool {
    config::read_global_root().get("hasRunUltrareview") == Some(&Value::Bool(true))
}

pub fn mark_has_run() {
    let _ = config::transact_global(|root| {
        if let Some(object) = root.as_object_mut() {
            if object.get("hasRunUltrareview") != Some(&Value::Bool(true)) {
                object.insert("hasRunUltrareview".into(), Value::Bool(true));
            }
        }
        Ok(())
    });
}

fn free_left(count: f64) -> String {
    format!("{count} free {} left", if count == 1.0 { "review" } else { "reviews" })
}

pub fn menu_prefix(command: &str) -> String {
    if command != "ultrareview" && command != "code-review" {
        return String::new();
    }
    if !surface_on("slash_menu") {
        return String::new();
    }
    let Some(quota) = quota().filter(|quota| quota.reviews_remaining > 0.0) else {
        return String::new();
    };
    let count = quota.reviews_remaining;
    if command == "ultrareview" {
        format!("{count} free left \u{b7} ")
    } else {
        format!("{count} free /ultrareview \u{b7} ")
    }
}

fn tip_history(id: &str) -> (u64, Option<i64>) {
    let root = config::read_global_root();
    let count = root.pointer(&format!("/tipLifetimeShownCounts/{id}")).and_then(Value::as_u64).unwrap_or(0);
    let startups = root.get("numStartups").and_then(Value::as_i64).unwrap_or(0);
    let last = root.pointer(&format!("/tipsHistory/{id}")).and_then(Value::as_i64).map(|shown| startups - shown);
    (count, last)
}

fn record_tip(id: &str) {
    let _ = config::transact_global(|root| {
        let Some(object) = root.as_object_mut() else { return Ok(()) };
        let startups = object.get("numStartups").and_then(Value::as_i64).unwrap_or(0);
        if object.get("tipsHistory").and_then(|history| history.get(id)).and_then(Value::as_i64) == Some(startups) {
            return Ok(());
        }
        let history = object.entry("tipsHistory").or_insert_with(|| Value::Object(serde_json::Map::new()));
        if !history.is_object() {
            *history = Value::Object(serde_json::Map::new());
        }
        if let Some(history) = history.as_object_mut() {
            history.insert(id.to_string(), serde_json::json!(startups));
        }
        let counts = object.entry("tipLifetimeShownCounts").or_insert_with(|| Value::Object(serde_json::Map::new()));
        if !counts.is_object() {
            *counts = Value::Object(serde_json::Map::new());
        }
        if let Some(counts) = counts.as_object_mut() {
            let next = counts.get(id).and_then(Value::as_u64).unwrap_or(0) + 1;
            counts.insert(id.to_string(), serde_json::json!(next));
        }
        Ok(())
    });
}

fn tip(surface: &str, id: &str, text: impl FnOnce(&str) -> String) -> Option<String> {
    if !surface_on(surface) || has_run_review() {
        return None;
    }
    let (count, last) = tip_history(id);
    if count >= MAX_SHOWINGS || last == Some(0) {
        return None;
    }
    record_tip(id);
    let suffix = quota()
        .filter(|quota| quota.reviews_remaining > 0.0)
        .map(|quota| format!(" \u{2014} {}", free_left(quota.reviews_remaining)))
        .unwrap_or_default();
    Some(text(&suffix))
}

pub fn prose_pointer_tip() -> Option<String> {
    tip("prose_pointer", PROSE_POINTER, |suffix| format!("Tip: For a deeper cloud-based review, try /ultrareview next time{suffix}."))
}

pub fn post_commit_tip() -> Option<String> {
    tip("post_commit", POST_COMMIT, |suffix| {
        format!("Tip: Run /ultrareview before you push to catch bugs with a cloud-based multi-agent review{suffix}.")
    })
}

pub fn ultra_unavailable_reason() -> Option<String> {
    if super::available() {
        return None;
    }
    let (gate, entitlement) = super::gate_blocker()?;
    if gate != "entitlement" {
        return None;
    }
    Some(match entitlement {
        Some("api_key_auth") => format!(
            "{} See {DOCS}.",
            crate::oauth::api_auth_reason("ultra (cloud review) requires claude.ai account auth.", "to use ultra.")
        ),
        Some("no_profile_scope") if crate::runtime_env::var("CLAUDE_CODE_OAUTH_TOKEN").is_ok_and(|token| !token.is_empty()) => format!(
            "ultra (cloud review) requires a full-scope login token. Unset the CLAUDE_CODE_OAUTH_TOKEN environment variable. Then run `mikmik auth login` to use it; see {DOCS}."
        ),
        Some("no_profile_scope") => format!("ultra (cloud review) requires a full-scope login token \u{2014} run `mikmik auth login` to use it; see {DOCS}."),
        Some("not_in_rollout") => format!(
            "ultra (cloud review) isn't enabled for your account yet \u{2014} run `mikmik auth login` to refresh your entitlements; see {DOCS}."
        ),
        _ => format!("ultra (cloud review) requires a claude.ai account \u{2014} sign in to claude.ai to use it; see {DOCS}."),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn quota_schema() {
        let quota = parse_quota(&json!({"reviews_used": 1, "reviews_limit": 3, "reviews_remaining": 2, "is_overage": false})).unwrap();
        assert_eq!(quota.reviews_remaining, 2.0);
        assert!(parse_quota(&json!({"reviews_used": 1, "reviews_limit": 3, "reviews_remaining": "2", "is_overage": false})).is_none());
        assert_eq!(free_left(1.0), "1 free review left");
        assert_eq!(free_left(3.0), "3 free reviews left");
    }
}
