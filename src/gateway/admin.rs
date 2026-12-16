use serde_json::{json, Map, Value};

use super::check::log;
use super::http::{Request, Response};
use super::js::Js;
use super::store::{Backend, Limit, Upsert};
use super::zod::{discriminated, literal, object, one_of, string, Ctx};

const LIMITS: &str = "/v1/organizations/spend_limits";
const COST: &str = "/v1/organizations/analytics/cost";

pub fn is_admin_path(path: &str) -> bool {
    path == LIMITS || path.starts_with(&format!("{LIMITS}/")) || path == COST
}

pub struct Keys {
    read: Vec<(String, String)>,
    write: Vec<(String, String)>,
}

impl Keys {
    pub fn from_config(admin: &Js) -> Keys {
        let pairs = |list: &Js| list.as_arr().map(|items| items.iter().map(|item| (item.get("id").key_string(), item.get("key").key_string())).collect()).unwrap_or_default();
        Keys { read: pairs(admin.get("read_keys")), write: pairs(admin.get("write_keys")) }
    }
}

fn key_id(presented: &str, keys: &[(String, String)]) -> Option<String> {
    let mut found = None;
    for (id, key) in keys {
        if super::session::constant_time_eq(key.as_bytes(), presented.as_bytes()) {
            found = Some(id.clone());
        }
    }
    found
}

fn error(status: u16, message: &str, request_id: &str) -> Response {
    let kind = match status {
        400 => "invalid_request_error",
        401 => "authentication_error",
        403 => "permission_error",
        404 => "not_found_error",
        429 => "rate_limit_error",
        504 => "timeout_error",
        _ => "api_error",
    };
    Response::json(status, &json!({"type": "error", "error": {"type": kind, "message": message}, "request_id": request_id}))
}

fn no_store(response: Response) -> Response {
    response.with_header("cache-control", "no-store")
}

fn scope(scope_type: &str, scope_id: &str) -> Value {
    match scope_type {
        "user" => json!({"type": "user", "user_id": scope_id}),
        "rbac_group" => json!({"type": "rbac_group", "rbac_group_id": scope_id}),
        _ => json!({"type": "organization"}),
    }
}

fn amount_value(amount: &Option<String>) -> Value {
    amount.as_ref().map_or(Value::Null, |amount| json!(amount))
}

pub fn limit_json(limit: &Limit) -> Value {
    let mut out = Map::new();
    out.insert("id".into(), json!(limit.id));
    out.insert("scope".into(), scope(&limit.scope_type, &limit.scope_id));
    out.insert("amount".into(), amount_value(&limit.amount));
    out.insert("period".into(), json!(limit.period));
    out.insert("currency".into(), json!(limit.currency));
    if limit.scope_type == "rbac_group" && limit.period == "monthly" {
        out.insert(
            "pooled_budget".into(),
            match &limit.pooled_monthly_credit_limit {
                None => Value::Null,
                Some(amount) => json!({"amount": amount, "paused": !limit.pooled_limit_enabled}),
            },
        );
    }
    out.insert("created_at".into(), json!(limit.created_at));
    out.insert("updated_at".into(), json!(limit.updated_at));
    Value::Object(out)
}

fn cents_text(cents: f64) -> String {
    let fixed = format!("{cents:.3}");
    let trimmed = fixed.trim_end_matches('0');
    trimmed.trim_end_matches('.').to_string()
}

async fn api_rows(store: &dyn Backend, limits: &[Limit]) -> Result<Vec<Value>, String> {
    let groups: Vec<String> = limits.iter().filter(|limit| limit.scope_type == "rbac_group" && limit.period == "monthly" && limit.pooled_monthly_credit_limit.is_some()).map(|limit| limit.scope_id.clone()).collect();
    let month = super::meter::bucket("monthly", chrono::Utc::now());
    let spent = store.pooled_spend(&groups, &month).await.map_err(|error| error.message)?;
    Ok(limits
        .iter()
        .map(|limit| {
            let mut out = Map::new();
            out.insert("type".into(), json!("spend_limit"));
            out.insert("id".into(), json!(limit.id));
            out.insert("created_at".into(), json!(limit.created_at));
            out.insert("updated_at".into(), json!(limit.updated_at));
            out.insert("scope".into(), scope(&limit.scope_type, &limit.scope_id));
            out.insert("amount".into(), amount_value(&limit.amount));
            out.insert("currency".into(), json!(limit.currency));
            out.insert("period".into(), json!(limit.period));
            if limit.scope_type == "rbac_group" && limit.period == "monthly" {
                out.insert(
                    "pooled_budget".into(),
                    match &limit.pooled_monthly_credit_limit {
                        None => Value::Null,
                        Some(amount) => {
                            let period_spend = spent.iter().find(|(group, _)| *group == limit.scope_id).map_or(0.0, |(_, cents)| *cents);
                            json!({"amount": amount, "paused": !limit.pooled_limit_enabled, "currency": limit.currency, "period": limit.period, "period_to_date_spend": cents_text(period_spend)})
                        }
                    },
                );
            }
            Value::Object(out)
        })
        .collect())
}

fn page_size(url: &reqwest::Url, default: usize) -> Option<usize> {
    let raw = url.query_pairs().find(|(key, _)| key == "limit").map(|(_, value)| value.into_owned());
    let number = match raw {
        None => default as f64,
        Some(text) => super::zod::string_to_number(&text),
    };
    (number.fract() == 0.0 && (1.0..=1000.0).contains(&number)).then_some(number as usize)
}

fn param(url: &reqwest::Url, name: &str) -> Option<String> {
    url.query_pairs().find(|(key, _)| key == name).map(|(_, value)| value.into_owned())
}

#[allow(clippy::too_many_arguments)]
pub async fn handle(store: &std::sync::Arc<dyn Backend>, keys: &Keys, request: &Request, url: &reqwest::Url, oidc_admin: Option<&str>, client_ip: Option<&str>, mode: &str) -> Response {
    let request_id = format!("req_{}", uuid::Uuid::new_v4().simple());
    let mut response = route(store.as_ref(), keys, request, url, oidc_admin, client_ip, &request_id, mode).await;
    response.headers.set("request-id", request_id.clone());
    log("info", &format!("admin {} {} -> {} ({request_id})", request.method, url.path(), response.status));
    response
}

#[allow(clippy::too_many_arguments)]
async fn route(store: &dyn Backend, keys: &Keys, request: &Request, url: &reqwest::Url, oidc_admin: Option<&str>, client_ip: Option<&str>, request_id: &str, mode: &str) -> Response {
    let path = url.path();
    let method = request.method.as_str();
    let presented = request.headers.get("x-api-key");
    let auth = match &presented {
        None => oidc_admin.map(|sub| (true, format!("oidc:{sub}"))),
        Some(key) => key_id(key, &keys.write).map(|id| (true, format!("admin-key:{id}"))).or_else(|| key_id(key, &keys.read).map(|id| (false, format!("admin-key:{id}")))),
    };
    let Some((can_write, actor)) = auth else {
        let reason = if presented.is_some() { "invalid_key" } else if request.headers.get("authorization").is_some() { "bearer_rejected" } else { "no_credentials" };
        super::serve::audit("admin.denied", json!({"reason": reason, "method": method, "path": path, "client_ip": client_ip}));
        return error(401, "missing or invalid admin credentials", request_id);
    };
    let failed = |message: String| {
        log("error", &format!("unhandled request_id={request_id}: {message}"));
        super::upstream::error(500, "api_error", "internal server error", Some(request_id), &[])
    };
    if path == format!("{LIMITS}/effective") && method == "GET" {
        return effective(store, url, request_id, mode).await;
    }
    if path == COST && method == "GET" {
        return cost(store, url, request_id).await;
    }
    if path == format!("{LIMITS}/audit") && method == "GET" {
        let Some(limit) = page_size(url, 100) else { return error(400, "limit: must be between 1 and 1000", request_id) };
        let after = param(url, "after_id");
        if after.as_ref().is_some_and(|id| !(1..=18).contains(&id.len()) || !id.bytes().all(|byte| byte.is_ascii_digit())) {
            return error(400, "after_id: must be an audit event id", request_id);
        }
        return match store.audit_events(after.and_then(|id| id.parse().ok()), limit).await {
            Ok((rows, more)) => {
                let data: Vec<Value> = rows
                    .iter()
                    .map(|row| json!({"type": "audit_event", "id": row.id, "created_at": row.at, "actor": row.actor, "action": row.action, "target_id": row.target, "before": row.before, "after": row.after, "reason": row.reason}))
                    .collect();
                no_store(Response::json(200, &json!({"data": data, "has_more": more})))
            }
            Err(failure) => failed(failure.message),
        };
    }
    if path == LIMITS && method == "GET" {
        let Some(limit) = page_size(url, 20) else { return error(400, "limit: must be between 1 and 1000", request_id) };
        let scope_type = param(url, "scope_type");
        if scope_type.as_deref().is_some_and(|kind| !matches!(kind, "organization" | "rbac_group" | "user")) {
            return error(400, "scope_type: must be one of organization, rbac_group, user", request_id);
        }
        let (after, before) = (param(url, "after_id"), param(url, "before_id"));
        if after.is_some() && before.is_some() {
            return error(400, "after_id and before_id are mutually exclusive", request_id);
        }
        let cursor = after.as_deref().map(|id| (id, false)).or_else(|| before.as_deref().map(|id| (id, true)));
        return match store.limits(scope_type.as_deref(), cursor, limit).await {
            Ok(None) => error(400, &format!("{}: no spend limit with this id", if after.is_some() { "after_id" } else { "before_id" }), request_id),
            Ok(Some((rows, more))) => match api_rows(store, &rows).await {
                Ok(data) => {
                    let first = data.first().map(|row| row["id"].clone()).unwrap_or(Value::Null);
                    let last = data.last().map(|row| row["id"].clone()).unwrap_or(Value::Null);
                    no_store(Response::json(200, &json!({"data": data, "has_more": more, "first_id": first, "last_id": last})))
                }
                Err(message) => failed(message),
            },
            Err(failure) => failed(failure.message),
        };
    }
    if path == LIMITS && method == "POST" {
        if !can_write {
            return error(403, "requires write:spend_limits", request_id);
        }
        return upsert(store, request, &actor, request_id).await;
    }
    if let Some(rest) = path.strip_prefix(&format!("{LIMITS}/")) {
        let Some(id) = decode_component(rest) else { return error(400, "malformed spend limit id", request_id) };
        if method == "GET" {
            return match store.limit(&id).await {
                Ok(Some(row)) => match api_rows(store, &[row]).await {
                    Ok(mut data) => no_store(Response::json(200, &data.remove(0))),
                    Err(message) => failed(message),
                },
                Ok(None) => error(404, "spend limit not found", request_id),
                Err(failure) => failed(failure.message),
            };
        }
        if method == "DELETE" {
            if !can_write {
                return error(403, "requires write:spend_limits", request_id);
            }
            return match store.delete_limit(&id, &actor).await {
                Ok(Some(gone)) => {
                    super::serve::audit("admin.limit.delete", json!({"actor": actor, "target": id, "scope_type": gone.scope_type, "scope_id": gone.scope_id, "period": gone.period}));
                    Response::json(200, &json!({"type": "spend_limit_deleted", "id": id}))
                }
                Ok(None) => error(404, "spend limit not found", request_id),
                Err(failure) => failed(failure.message),
            };
        }
        return error(404, "not found", request_id);
    }
    error(404, "not found", request_id)
}

fn periods(url: &reqwest::Url) -> Option<Vec<String>> {
    let given: Vec<String> = url.query_pairs().filter(|(key, _)| key == "period[]").map(|(_, value)| value.into_owned()).collect();
    if given.is_empty() {
        return Some(vec!["daily".into(), "weekly".into(), "monthly".into()]);
    }
    let mut out: Vec<String> = Vec::new();
    for period in given {
        if !matches!(period.as_str(), "daily" | "weekly" | "monthly") {
            return None;
        }
        if !out.contains(&period) {
            out.push(period);
        }
    }
    Some(out)
}

fn all(url: &reqwest::Url, name: &str) -> Vec<String> {
    url.query_pairs().filter(|(key, _)| key == name).map(|(_, value)| value.into_owned()).collect()
}

fn page_token(value: &Value) -> String {
    base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, value.to_string())
}

fn read_token(text: &str) -> Option<Map<String, Value>> {
    let bytes = base64::Engine::decode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, text.trim_end_matches('=')).ok()?;
    match serde_json::from_slice::<Value>(&bytes).ok()? {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

fn effective_row(row: &super::store::Effective) -> Value {
    let source = match (&row.scope_type, &row.scope_id) {
        (Some(kind), id) => scope(kind, id.as_deref().unwrap_or("")),
        (None, _) => Value::Null,
    };
    json!({
        "scope": {"type": "user", "user_id": row.principal},
        "groups": row.groups.clone().unwrap_or_else(|| json!([])),
        "actor": {"type": "user_actor", "user_id": row.principal, "name": row.name, "email_address": row.email, "deleted": false},
        "amount": row.amount,
        "currency": "USD",
        "period": row.period,
        "source": source,
        "spend_limit_id": row.spend_limit_id,
        "period_to_date_spend": cents_text(row.cents),
    })
}

async fn effective(store: &dyn Backend, url: &reqwest::Url, request_id: &str, mode: &str) -> Response {
    let Some(limit) = page_size(url, 20) else { return error(400, "limit: must be between 1 and 1000", request_id) };
    let Some(periods) = periods(url) else { return error(400, "period[]: must be one of daily, weekly, monthly", request_id) };
    let users = all(url, "user_ids[]");
    if users.len() > 100 {
        return error(400, "user_ids[]: at most 100 entries per request", request_id);
    }
    let search = param(url, "q");
    if search.as_ref().is_some_and(|q| q.encode_utf16().count() > 256) {
        return error(400, "q: too long", request_id);
    }
    let sort = param(url, "sort");
    if sort.as_ref().is_some_and(|sort| sort != "spend_desc") {
        return error(400, "sort: must be spend_desc", request_id);
    }
    let by_spend = sort.is_some();
    if by_spend && periods.len() != 1 {
        return error(400, "sort=spend_desc requires exactly one period[]", request_id);
    }
    let now = chrono::Utc::now();
    let buckets: Vec<String> = periods.iter().map(|period| super::meter::bucket(period, now)).collect();
    let failed = |message: String| {
        log("error", &format!("unhandled request_id={request_id}: {message}"));
        super::upstream::error(500, "api_error", "internal server error", Some(request_id), &[])
    };
    let first_bucket = buckets[0].clone();
    let (periods, buckets) = (&periods, &buckets);
    let rows = |subs: Vec<String>| async move { store.effective(&subs, periods, buckets, mode).await };
    if !users.is_empty() {
        return match rows(users).await {
            Ok(found) => no_store(Response::json(200, &json!({"data": found.iter().map(effective_row).collect::<Vec<_>>(), "next_page": null}))),
            Err(failure) => failed(failure.message),
        };
    }
    let cursor = match param(url, "page") {
        None => None,
        Some(token) => {
            let parsed = read_token(&token).filter(|map| {
                let principal = map.get("p").is_some_and(Value::is_string);
                if by_spend {
                    principal && map.get("c").is_some_and(Value::is_number) && map.get("s") == Some(&Value::Bool(true))
                } else {
                    principal && map.get("s").is_none_or(|flag| flag == &Value::Bool(false))
                }
            });
            match parsed {
                Some(map) => Some(map),
                None => return error(400, "page: invalid page token", request_id),
            }
        }
    };
    let like = search.map(|q| format!("%{}%", q.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")));
    let after = cursor.as_ref().and_then(|map| map.get("p")).and_then(Value::as_str);
    let last_cents = cursor.as_ref().and_then(|map| map.get("c")).and_then(Value::as_f64);
    let page = store.spenders(by_spend.then_some((first_bucket.as_str(), last_cents)), after, like.as_deref(), limit + 1).await;
    let page = match page {
        Ok(page) => page,
        Err(failure) => return failed(failure.message),
    };
    let more = page.len() > limit;
    let shown: Vec<(String, f64)> = page.into_iter().take(limit).collect();
    let next = match (more, shown.last()) {
        (true, Some((principal, cents))) if by_spend => json!(page_token(&json!({"p": principal, "c": serde_json::from_str::<Value>(&super::js::number(*cents)).unwrap_or(Value::Null), "s": true}))),
        (true, Some((principal, _))) => json!(page_token(&json!({"p": principal}))),
        _ => Value::Null,
    };
    match rows(shown.into_iter().map(|(principal, _)| principal).collect()).await {
        Ok(found) => no_store(Response::json(200, &json!({"data": found.iter().map(effective_row).collect::<Vec<_>>(), "next_page": next}))),
        Err(failure) => failed(failure.message),
    }
}

const COST_PARAMETERS: [&str; 12] = ["starting_at", "ending_at", "time_bucket_width", "group_by[]", "actor_ids[]", "actor_types[]", "rbac_group_ids[]", "exclude_deleted_users", "order_by", "order", "limit", "page"];
const PER_DAY: &str = "the gateway records spend per user per day only";
const RFC3339: &str = "must be an RFC 3339 timestamp with a time zone offset (Z or \u{b1}HH:MM), such as 2026-08-01T00:00:00Z";
const MAX_DAYS: i64 = 31;
const DAY_MS: i64 = 86_400_000;
const SETTLE_MS: i64 = 300_000;

fn timestamp(text: &str) -> Option<i64> {
    static SHAPE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^[0-9]{4}-[0-9]{2}-[0-9]{2}[Tt ][0-9]{2}:[0-9]{2}:[0-9]{2}(\.[0-9]+)?([Zz]|[+-][0-9]{2}:[0-9]{2})$").expect("static regex"));
    if !SHAPE.is_match(text) {
        return None;
    }
    let normalized = format!("{}T{}", &text[..10], &text[11..]).replace('z', "Z");
    chrono::DateTime::parse_from_rfc3339(&normalized).ok().map(|at| at.timestamp_millis())
}

fn day_of(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms).map(|at| at.format("%Y-%m-%d").to_string()).unwrap_or_default()
}

async fn cost(store: &dyn Backend, url: &reqwest::Url, request_id: &str) -> Response {
    if let Some((name, _)) = url.query_pairs().find(|(name, _)| !COST_PARAMETERS.contains(&name.as_ref()) && name != "beta") {
        return error(400, &format!("{name}: not a parameter of the gateway's cost report, which takes {}", COST_PARAMETERS.join(", ")), request_id);
    }
    let Some(start_text) = param(url, "starting_at") else { return error(400, "starting_at: required", request_id) };
    let Some(start) = timestamp(&start_text) else { return error(400, &format!("starting_at: {RFC3339}"), request_id) };
    let end_text = param(url, "ending_at");
    let end = end_text.as_deref().map(timestamp);
    if matches!(end, Some(None)) {
        return error(400, &format!("ending_at: {RFC3339}"), request_id);
    }
    let end = end.flatten();
    let width = param(url, "time_bucket_width");
    if width.as_ref().is_some_and(|width| width != "1d") {
        return error(400, &format!("time_bucket_width: must be 1d; {PER_DAY}"), request_id);
    }
    if width.is_some() && end.is_none() {
        return error(400, "ending_at: required when time_bucket_width is set", request_id);
    }
    let now = chrono::Utc::now().timestamp_millis();
    let until = end.unwrap_or_else(|| now.min(start + MAX_DAYS * DAY_MS));
    if start >= until {
        return error(400, "starting_at: must be before ending_at, which defaults to now", request_id);
    }
    if until - start > MAX_DAYS * DAY_MS {
        return error(400, &format!("ending_at: the range may span at most {MAX_DAYS} days"), request_id);
    }
    let group_by = all(url, "group_by[]");
    if group_by.iter().any(|by| by != "actor" && by != "rbac_group_id") {
        return error(400, &format!("group_by[]: must be actor or rbac_group_id; {PER_DAY}"), request_id);
    }
    let by_actor = group_by.iter().any(|by| by == "actor");
    let by_group = group_by.iter().any(|by| by == "rbac_group_id");
    let actors = all(url, "actor_ids[]");
    if actors.len() > 100 {
        return error(400, "actor_ids[]: at most 100 entries per request", request_id);
    }
    let groups = all(url, "rbac_group_ids[]");
    if groups.len() > 100 {
        return error(400, "rbac_group_ids[]: at most 100 entries per request", request_id);
    }
    if all(url, "actor_types[]").iter().any(|kind| kind != "user_actor") {
        return error(400, "actor_types[]: must be user_actor, the only kind of actor a gateway has", request_id);
    }
    let Some(limit) = page_size(url, 20) else { return error(400, "limit: must be between 1 and 1000", request_id) };
    let order = param(url, "order").unwrap_or_else(|| "desc".into());
    if order != "asc" && order != "desc" {
        return error(400, "order: must be asc or desc", request_id);
    }
    let order_by = param(url, "order_by").unwrap_or_else(|| "amount".into());
    if !matches!(order_by.as_str(), "amount" | "list_amount" | "time") {
        return error(400, "order_by: must be amount, list_amount or time", request_id);
    }
    let exclude = param(url, "exclude_deleted_users").map(|value| value.to_lowercase()).unwrap_or_else(|| "false".into());
    if exclude != "true" && exclude != "false" {
        return error(400, "exclude_deleted_users: must be true or false", request_id);
    }
    if exclude == "true" && !by_actor {
        return error(400, "exclude_deleted_users: requires group_by[]=actor", request_id);
    }
    let daily = width.is_some();
    let start_day = day_of(start + 1000);
    let end_day = day_of(if end.is_none() && until == now { now + DAY_MS } else { until + 1000 });
    let settled = day_of(now - SETTLE_MS);
    let moving = end_day > settled;
    let mut pairs: Vec<(String, String)> = url.query_pairs().filter(|(name, _)| !["page", "limit", "beta"].contains(&name.as_ref())).map(|(name, value)| (name.into_owned(), value.into_owned())).collect();
    pairs.sort_by(|a, b| format!("{},{}", a.0, a.1).encode_utf16().cmp(format!("{},{}", b.0, b.1).encode_utf16()));
    let mut fingerprint: Vec<Value> = pairs.into_iter().map(|(name, value)| json!([name, value])).collect();
    fingerprint.push(json!(moving));
    let query_hash = base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, super::session::sha256(Value::Array(fingerprint).to_string().as_bytes()));
    let mut cursor = None;
    if let Some(token) = param(url, "page") {
        static AMOUNT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^-?[0-9]{1,24}(\.[0-9]{1,6})?$").expect("static regex"));
        static DAY: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^[0-9]{4}-[0-9]{2}-[0-9]{2}$").expect("static regex"));
        let parsed = read_token(&token).and_then(|map| {
            let text = |key: &str| map.get(key).and_then(Value::as_str).map(str::to_string);
            let (amount, principal, group, day, hash) = (text("c")?, text("p")?, text("g")?, text("d")?, text("q")?);
            (AMOUNT.is_match(&amount) && DAY.is_match(&day)).then_some((super::store::CostCursor { amount, principal, group, day }, hash))
        });
        match parsed {
            Some((found, hash)) if hash == query_hash => cursor = Some(found),
            _ => return error(400, "page: invalid page token, one from a request with other parameters, or one made before the range's last day was over; start again without page", request_id),
        }
    }
    if cursor.is_some() && moving {
        let lead = if start_day < settled { format!("Start again with ending_at at {settled}T00:00:00Z or earlier, or read") } else { "Read".to_string() };
        return error(400, &format!("page: a range that includes today (UTC), or a day that ended less than 5 minutes ago, can't be read in pages, because its amounts are still changing and rows could be skipped or repeated. {lead} the range in one page (limit up to 1000; if it has more rows, split the developers across calls with actor_ids[], up to 100 a call)"), request_id);
    }
    let descending = order == "desc";
    let sign = if descending { -1 } else { 1 };
    let by_time = daily && order_by == "time";
    let query = super::store::CostQuery {
        by_actor,
        by_group,
        daily,
        start_day: start_day.clone(),
        end_day: end_day.clone(),
        actors: (!actors.is_empty()).then_some(actors),
        groups: (!groups.is_empty()).then_some(groups),
        time_sign: if by_time { sign } else { 0 },
        amount_sign: if by_time { -1 } else { sign },
        cursor,
        limit,
    };
    let rows = match store.cost(&query).await {
        Ok(rows) => rows,
        Err(super::store::CostRefusal::Timeout) => {
            return error(504, "the report took more than 10 seconds; ask for a shorter range, fewer group_by[] dimensions, no time_bucket_width, or only some actor_ids[] (up to 100 a call)", request_id).with_header("x-should-retry", "false");
        }
        Err(super::store::CostRefusal::Busy) => {
            return error(429, "another cost report is running, and they run one at a time; try again in a few seconds", request_id).with_header("x-should-retry", "true").with_header("retry-after", "1");
        }
        Err(super::store::CostRefusal::Failed(failure)) => {
            log("error", &format!("unhandled request_id={request_id}: {}", failure.message));
            return super::upstream::error(500, "api_error", "internal server error", Some(request_id), &[]);
        }
    };
    let more = rows.len() > limit;
    let shown = &rows[..rows.len().min(limit)];
    let data: Vec<Value> = shown
        .iter()
        .map(|row| {
            let ending = if daily { chrono::NaiveDate::parse_from_str(&row.day, "%Y-%m-%d").ok().and_then(|day| day.succ_opt()).map(|day| day.format("%Y-%m-%d").to_string()).unwrap_or_default() } else { end_day.clone() };
            let actor = if by_actor { json!({"type": "user_actor", "user_id": row.principal, "email_address": row.email, "name": row.name, "deleted": false}) } else { Value::Null };
            json!({
                "starting_at": format!("{}T00:00:00Z", row.day),
                "ending_at": format!("{ending}T00:00:00Z"),
                "group": {
                    "product": null, "model": null, "context_window": null, "inference_geo": null, "speed": null, "slack_channel_id": null,
                    "claude_tag_category": null, "claude_tag_user_id": null, "rbac_group_id": if row.group.is_empty() { Value::Null } else { json!(row.group) },
                    "workspace_id": null, "service_tier": null, "user_profile_id": null, "agent_id": null, "environment_id": null, "deployment_id": null,
                    "session_id": null, "actor": actor, "actor_type": null, "api_key_id": null, "cost_type": null, "token_type": null
                },
                "cost": {"currency": "USD", "amount": row.amount, "list_amount": row.amount, "requests": null},
            })
        })
        .collect();
    let next = match (more, shown.last()) {
        (true, Some(last)) => json!(page_token(&json!({"c": last.amount, "p": last.principal, "g": last.group, "d": last.day, "q": query_hash}))),
        _ => Value::Null,
    };
    let refreshed = chrono::DateTime::from_timestamp_millis(now).map(|at| at.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()).unwrap_or_default();
    no_store(Response::json(200, &json!({"data": data, "has_more": more, "next_page": next, "data_refreshed_at": refreshed})))
}

fn decode_component(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let byte = u8::from_str_radix(text.get(index + 1..index + 3)?, 16).ok()?;
            out.push(byte);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn cents_field() -> super::zod::Schema {
    string()
        .regex(|text| (1..=18).contains(&text.len()) && text.bytes().all(|byte| byte.is_ascii_digit()), "must be a whole-number decimal string of cents")
        .nullable()
}

fn body_schema() -> super::zod::Schema {
    object(vec![
        (
            "scope",
            discriminated(
                "type",
                vec![
                    object(vec![("type", literal(Js::Str("user".into()))), ("user_id", string().min(1))]),
                    object(vec![("type", literal(Js::Str("rbac_group".into()))), ("rbac_group_id", string().min(1))]),
                    object(vec![("type", literal(Js::Str("organization".into())))]),
                ],
            ),
        ),
        ("amount", cents_field().optional()),
        ("period", one_of(&["daily", "weekly", "monthly"]).default(Js::Str("monthly".into()))),
        ("currency", literal(Js::Str("USD".into())).optional()),
        (
            "pooled_budget",
            object(vec![("amount", cents_field().optional()), ("paused", super::zod::boolean().nullish()), ("currency", literal(Js::Str("USD".into())).optional())]).nullish(),
        ),
    ])
}

pub fn plan_upsert(change: &Upsert, before: Option<&Limit>) -> Result<(Option<String>, bool, Option<String>), String> {
    let amount = match &change.amount {
        Some(amount) => amount.clone(),
        None => match before {
            Some(row) => row.amount.clone(),
            None => return Err("This spend limit doesn't exist yet, so it needs amount (each member's own limit). Set amount; it may equal pooled_budget.amount.".into()),
        },
    };
    let before_pooled = before.filter(|row| row.scope_type == "rbac_group" && row.period == "monthly");
    let pooled = match &change.pooled_amount {
        Some(amount) => amount.clone(),
        None => before_pooled.and_then(|row| row.pooled_monthly_credit_limit.clone()),
    };
    let paused = change.pooled_paused.or_else(|| before_pooled.filter(|row| row.pooled_monthly_credit_limit.is_some()).map(|row| !row.pooled_limit_enabled)).unwrap_or(pooled.is_none());
    if !paused {
        if pooled.is_none() {
            return Err("A pooled budget that isn't paused needs an amount. Set pooled_budget.amount, or set pooled_budget.paused to true.".into());
        }
        if amount.is_none() {
            return Err("A pooled budget that isn't paused needs amount (each member's own limit) on the same spend limit. Set amount; it may equal pooled_budget.amount.".into());
        }
    }
    Ok((amount, !paused, pooled))
}

async fn upsert(store: &dyn Backend, request: &Request, actor: &str, request_id: &str) -> Response {
    let Ok(raw) = serde_json::from_slice::<Value>(&request.body) else { return error(400, "invalid JSON body", request_id) };
    let mut ctx = Ctx { issues: Vec::new(), path: Vec::new() };
    let parsed = body_schema().read(&Js::from_value(&raw), &mut ctx);
    if let Some(issue) = ctx.issues.first() {
        let path: Vec<String> = issue.get("path").as_arr().map(|parts| parts.iter().map(Js::key_string).collect()).unwrap_or_default();
        let message = issue.get("message").key_string();
        return error(400, &if path.is_empty() { message } else { format!("{}: {message}", path.join(".")) }, request_id);
    }
    let body = parsed.unwrap_or(Js::Undefined);
    let scope_value = body.get("scope");
    let scope_type = scope_value.get("type").key_string();
    let scope_id = match scope_type.as_str() {
        "user" => scope_value.get("user_id").key_string(),
        "rbac_group" => scope_value.get("rbac_group_id").key_string(),
        _ => String::new(),
    };
    let period = body.get("period").key_string();
    let cents = |value: &Js| match value {
        Js::Undefined => None,
        Js::Null => Some(None),
        other => Some(Some(other.key_string())),
    };
    let amount = cents(body.get("amount"));
    let pooled = body.get("pooled_budget");
    if amount.is_none() && !pooled.truthy() {
        return error(400, "amount: Required", request_id);
    }
    let pooled_amount = cents(pooled.get("amount"));
    let pooled_paused = pooled.get("paused").as_bool();
    if pooled_paused == Some(false) || matches!(pooled_amount, Some(Some(_))) {
        if scope_type != "rbac_group" {
            return error(400, "Pooled budget fields can only be set on a group-level limit", request_id);
        }
        if period != "monthly" {
            return error(400, "Pooled budgets are monthly only. Set pooled fields on the group's monthly limit.", request_id);
        }
    }
    let change = Upsert { id: format!("spl_{}", uuid::Uuid::new_v4().simple()), scope_type: scope_type.clone(), scope_id: scope_id.clone(), period: period.clone(), actor: actor.to_string(), amount, pooled_amount, pooled_paused };
    match store.upsert_limit(&change).await {
        Ok(Err(message)) => error(400, &message, request_id),
        Ok(Ok((before, after))) => {
            let mut fields = json!({"actor": actor, "target": after.id, "scope_type": scope_type, "scope_id": scope_id, "period": period});
            if let Some(before) = &before {
                fields["before_amount"] = amount_value(&before.amount);
            }
            fields["amount"] = amount_value(&after.amount);
            let pooled_of = |row: &Limit| limit_json(row).get("pooled_budget").cloned();
            if let Some(previous) = before.as_ref().and_then(pooled_of) {
                fields["before_pooled_budget"] = previous;
            }
            if let Some(current) = pooled_of(&after) {
                fields["pooled_budget"] = current;
            }
            super::serve::audit("admin.limit.upsert", fields);
            match api_rows(store, &[after]).await {
                Ok(mut data) => Response::json(200, &data.remove(0)),
                Err(message) => {
                    log("error", &format!("unhandled request_id={request_id}: {message}"));
                    super::upstream::error(500, "api_error", "internal server error", Some(request_id), &[])
                }
            }
        }
        Err(failure) => {
            log("error", &format!("unhandled request_id={request_id}: {}", failure.message));
            super::upstream::error(500, "api_error", "internal server error", Some(request_id), &[])
        }
    }
}
