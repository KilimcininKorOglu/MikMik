use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{Datelike, TimeZone, Utc};
use futures_util::StreamExt;
use serde_json::{json, Map, Value};

use super::check::{log, Served};
use super::http::{Body, Response};
use super::js::Js;
use super::session::Session;
use super::store::{Backend, Cap, Pool};
use super::upstream::Upstream;

pub fn bucket(period: &str, at: chrono::DateTime<Utc>) -> String {
    match period {
        "monthly" => at.format("%Y-%m").to_string(),
        "daily" => at.format("%Y-%m-%d").to_string(),
        _ => {
            let week = at.iso_week();
            format!("{}-W{:02}", week.year(), week.week())
        }
    }
}

fn resets(period: &str, at: chrono::DateTime<Utc>) -> chrono::DateTime<Utc> {
    let day = Utc.with_ymd_and_hms(at.year(), at.month(), at.day(), 0, 0, 0).unwrap();
    match period {
        "monthly" => {
            let (year, month) = if at.month() == 12 { (at.year() + 1, 1) } else { (at.year(), at.month() + 1) };
            Utc.with_ymd_and_hms(year, month, 1, 0, 0, 0).unwrap()
        }
        "daily" => day + chrono::Duration::days(1),
        _ => day + chrono::Duration::days(8 - at.weekday().number_from_monday() as i64),
    }
}

fn buckets(at: chrono::DateTime<Utc>) -> [String; 3] {
    [bucket("daily", at), bucket("weekly", at), bucket("monthly", at)]
}

#[derive(Clone)]
struct Standing {
    cap: Cap,
    exceeded: bool,
    utilization: f64,
    resets_at: chrono::DateTime<Utc>,
}

fn standing(cap: &Cap, now: chrono::DateTime<Utc>) -> Standing {
    let limit: f64 = cap.cap_cents.parse().unwrap_or(0.0);
    Standing { cap: cap.clone(), exceeded: cap.spent_cents >= limit, utilization: if limit > 0.0 { cap.spent_cents / limit } else { 1.0 }, resets_at: resets(&cap.period, now) }
}

fn binding(all: &[Standing]) -> Option<Standing> {
    let mut chosen: Option<Standing> = None;
    for next in all {
        chosen = Some(match chosen {
            None => next.clone(),
            Some(current) if current.exceeded != next.exceeded => if current.exceeded { current } else { next.clone() },
            Some(current) if current.exceeded => if current.resets_at > next.resets_at { current } else { next.clone() },
            Some(current) => if current.utilization > next.utilization { current } else { next.clone() },
        });
    }
    chosen
}

fn shown_utilization(standing: &Standing) -> f64 {
    let rounded = (standing.utilization * 100.0).round() / 100.0;
    if standing.exceeded { rounded } else { rounded.min(0.99) }
}

fn limit_headers(binding: &Standing, now: chrono::DateTime<Utc>) -> Vec<(String, String)> {
    let reset = binding.resets_at.timestamp().to_string();
    let threshold = if binding.exceeded { Some(1.0) } else { [0.95, 0.75].into_iter().find(|threshold| binding.utilization > *threshold) };
    let status = if binding.exceeded { "rejected" } else if threshold.is_some() { "allowed_warning" } else { "allowed" };
    let mut headers = vec![
        ("anthropic-ratelimit-unified-status".to_string(), status.to_string()),
        ("anthropic-ratelimit-unified-reset".to_string(), reset.clone()),
        ("anthropic-ratelimit-unified-overage-reset".to_string(), reset),
        ("anthropic-ratelimit-unified-overage-utilization".to_string(), super::js::number(shown_utilization(binding))),
    ];
    if let Some(threshold) = threshold {
        headers.push(("anthropic-ratelimit-unified-overage-surpassed-threshold".to_string(), super::js::number(threshold)));
    }
    if binding.exceeded {
        headers.push(("anthropic-ratelimit-unified-overage-period".to_string(), binding.cap.period.clone()));
        if binding.cap.scope_type == "group_pool" {
            headers.push(("anthropic-ratelimit-unified-overage-scope".to_string(), "group_pool".to_string()));
        }
        headers.push(("anthropic-ratelimit-unified-overage-disabled-reason".to_string(), "org_spend_cap_reached".to_string()));
        let seconds = ((binding.resets_at - now).num_milliseconds() as f64 / 1000.0).ceil().max(1.0);
        headers.push(("retry-after".to_string(), super::js::number(seconds)));
    } else {
        headers.push(("anthropic-ratelimit-unified-representative-claim".to_string(), "overage".to_string()));
        headers.push(("anthropic-ratelimit-unified-overage-status".to_string(), status.to_string()));
    }
    headers
}

const MONTHS: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];

const POOLED_WRITE_WARN: Duration = Duration::from_secs(30);

#[derive(Default)]
struct Pooled {
    state: Mutex<(Vec<(String, f64)>, Option<tokio::time::Instant>)>,
}

impl Pooled {
    async fn record<F: Future<Output = ()>>(&self, group: &str, cents: f64, mut write: impl FnMut(Vec<(String, f64)>) -> F, warn: impl FnOnce()) {
        {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            match state.0.iter_mut().find(|(name, _)| name == group) {
                Some(entry) => entry.1 += cents,
                None => state.0.push((group.to_string(), cents)),
            }
            if let Some(since) = state.1 {
                let due = since.elapsed() >= POOLED_WRITE_WARN;
                if due {
                    state.1 = Some(tokio::time::Instant::now());
                }
                drop(state);
                if due {
                    warn();
                }
                return;
            }
            state.1 = Some(tokio::time::Instant::now());
        }
        loop {
            let batch = {
                let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
                if state.0.is_empty() {
                    state.1 = None;
                    return;
                }
                state.1 = Some(tokio::time::Instant::now());
                std::mem::take(&mut state.0)
            };
            write(batch).await;
        }
    }
}

pub enum Precheck {
    Blocked(Response),
    Pass { headers: Vec<(String, String)>, paying_group: Option<String> },
}

pub struct Meter {
    store: Arc<dyn Backend>,
    config: Js,
    identities: Mutex<HashMap<String, Instant>>,
    unknown_rates: Mutex<std::collections::HashSet<String>>,
    reads: Mutex<HashMap<String, (Instant, Value)>>,
    check_failures: super::serve::Throttle,
    write_failures: super::serve::Throttle,
    pool_warned: Mutex<Option<Instant>>,
    pooled: Pooled,
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    load_test: Option<Arc<super::load_test::LoadTest>>,
}

impl Meter {
    pub fn new(store: Arc<dyn Backend>, config: &Js, load_test: Option<Arc<super::load_test::LoadTest>>) -> Meter {
        Meter {
            store,
            config: config.clone(),
            identities: Mutex::new(HashMap::new()),
            unknown_rates: Mutex::new(std::collections::HashSet::new()),
            reads: Mutex::new(HashMap::new()),
            check_failures: super::serve::Throttle::default(),
            write_failures: super::serve::Throttle::default(),
            pool_warned: Mutex::new(None),
            pooled: Pooled::default(),
            tasks: Mutex::new(Vec::new()),
            load_test,
        }
    }

    fn fault(&self, kind: &str) {
        if let Some(test) = &self.load_test {
            test.spend_fault(kind);
        }
    }

    async fn record_pooled(&self, group: &str, cents: f64) {
        let write = |batch: Vec<(String, f64)>| async move {
            if let Err(error) = self.store.record_pooled(&bucket("monthly", Utc::now()), &batch).await {
                log("warn", &format!("pooled spend record failed, so this spend is missing from group budgets: {}", error.message));
                self.fault("write");
            }
        };
        let warn = || log("warn", "a write to pooled_spend has not returned after 30 s, so this replica is not counting spend toward group budgets. The unsaved spend is held in memory and lost if the replica stops. Look for a lock on pooled_spend or a dead database connection");
        self.pooled.record(group, cents, write, warn).await;
    }

    fn admin(&self) -> &Js {
        self.config.get("admin")
    }

    fn mode(&self) -> String {
        self.admin().get("group_limit_mode").as_str().unwrap_or("min").to_string()
    }

    fn blocked(&self, sub: &str, request_id: &str, binding: Option<&Standing>, headers: Vec<(String, String)>, groups: Option<Vec<String>>) -> Response {
        let mut fields = json!({"request_id": request_id, "sub": sub, "cause": if binding.is_some() { "over_limit" } else { "store_error" }});
        if let Some(binding) = binding {
            fields["cap_cents"] = json!(binding.cap.cap_cents);
            fields["source"] = json!(binding.cap.scope_type);
            fields["period"] = json!(binding.cap.period);
        }
        if let Some(groups) = &groups {
            fields["groups"] = json!(groups);
        }
        if self.config.get("load_test_mode").get("enabled").truthy() {
            fields["load_test"] = json!(true);
        }
        super::serve::audit("spend.blocked", fields);
        let message = match binding {
            None => "spend limit unavailable".to_string(),
            Some(binding) if binding.cap.scope_type == "group_pool" => {
                let at = binding.resets_at;
                format!("This request exceeds your group's budget. Ask your organization's admins to raise it, or try again after it resets on {} {} at {} UTC.", MONTHS[at.month0() as usize], at.day(), at.format("%H:%M"))
            }
            Some(binding) if binding.cap.cap_cents.parse::<f64>().unwrap_or(0.0) == 0.0 => "spend limit reached".to_string(),
            Some(binding) => format!("spend limit reached \u{b7} resets {} {}", &MONTHS[binding.resets_at.month0() as usize][..3], binding.resets_at.day()),
        };
        let message = match self.admin().get("blocked_message").as_str() {
            Some(extra) if !extra.is_empty() => format!("{} \u{b7} {extra}", message.strip_suffix('.').unwrap_or(&message)),
            _ => message,
        };
        let mut error = Map::new();
        error.insert("type".into(), json!("billing_error"));
        error.insert("message".into(), json!(message));
        if binding.is_some_and(|binding| binding.cap.scope_type != "group_pool") {
            error.insert("details".into(), json!({"error_code": "spend_limit_reached"}));
        }
        let mut response = Response::json(429, &json!({"type": "error", "error": error}));
        for (name, value) in headers {
            response.headers.set(&name, value);
        }
        response.headers.set("x-should-retry", "false");
        response
    }

    fn record_identity(&self, session: &Session) {
        let groups = session.groups.clone().unwrap_or_default();
        let key = format!("{}\0{}\0{}\0{}", session.sub, session.email.clone().unwrap_or_default(), session.name.clone().unwrap_or_default(), groups.join(","));
        {
            let mut seen = self.identities.lock().unwrap();
            if seen.get(&key).is_some_and(|at| at.elapsed() < Duration::from_millis(900000)) {
                return;
            }
            if seen.len() >= 10000 {
                seen.clear();
            }
            seen.insert(key, Instant::now());
        }
        let store = self.store.clone();
        let session = session.clone();
        self.track(tokio::spawn(async move {
            let groups = session.groups.clone().unwrap_or_default();
            if let Err(error) = store.record_identity(&session.sub, session.email.as_deref().filter(|email| !email.is_empty()), session.name.as_deref().filter(|name| !name.is_empty()), &groups).await {
                log("warn", &format!("identity record failed: {}", error.message));
            }
            if let Err(error) = store.record_groups(&session.sub, &groups, &bucket("daily", Utc::now())).await {
                log("warn", &format!("could not save a developer's IdP groups for today, so the cost report may show their spend today under yesterday's groups or none: {}", error.message));
            }
        }));
    }

    fn track(&self, task: tokio::task::JoinHandle<()>) {
        let mut tasks = self.tasks.lock().unwrap();
        tasks.retain(|task| !task.is_finished());
        tasks.push(task);
    }

    pub async fn precheck(&self, session: &Session, request_id: &str) -> Precheck {
        let now = Utc::now();
        let groups = session.groups.clone().unwrap_or_default();
        let mode = self.mode();
        let bucket_keys = buckets(now);
        let month = bucket("monthly", now);
        self.record_identity(session);
        let read = tokio::time::timeout(Duration::from_millis(2500), self.store.caps(&session.sub, &groups, &mode, &bucket_keys, &groups, &month)).await;
        let read = match read {
            Ok(Ok(read)) => read,
            Ok(Err(error)) => return self.check_failed(&session.sub, request_id, &error.message),
            Err(_) => return self.check_failed(&session.sub, request_id, "spend precheck timed out"),
        };
        let (caps, pools) = read;
        let standings: Vec<Standing> = caps.iter().map(|cap| standing(cap, now)).collect();
        let bound = binding(&standings);
        let headers = bound.as_ref().map(|bound| limit_headers(bound, now)).unwrap_or_default();
        if let Some(bound) = bound.as_ref().filter(|bound| bound.exceeded) {
            return Precheck::Blocked(self.blocked(&session.sub, request_id, Some(bound), headers, None));
        }
        let pools = match pools {
            Ok(pools) => pools,
            Err(error) => {
                let mut last = self.pool_warned.lock().unwrap();
                if last.is_none_or(|at| at.elapsed() >= Duration::from_secs(60)) {
                    *last = Some(Instant::now());
                    log("warn", &format!("pooled spend check failed, so group budgets are not enforced (developers' own caps are). Logged at most once a minute: {}", error.message));
                }
                drop(last);
                self.fault("check");
                return Precheck::Pass { headers, paying_group: None };
            }
        };
        let order: Option<Vec<String>> = if self.admin().get("pooled_conflict_rule").as_str() == Some("priority_list") { self.admin().get("pooled_priority_order").as_arr().map(|list| list.iter().map(Js::key_string).collect()) } else { None };
        let sorted = pool_order(&pools, order.as_deref());
        if sorted.is_empty() {
            return Precheck::Pass { headers, paying_group: None };
        }
        if let Some(pays) = sorted.iter().find(|pool| pool.spent < pool.limit) {
            return Precheck::Pass { headers, paying_group: Some(pays.group.clone()) };
        }
        let first = &sorted[0];
        let pool_cap = Cap { period: "monthly".into(), cap_cents: super::js::number(first.limit), scope_type: "group_pool".into(), spent_cents: first.spent };
        let pool_standing = standing(&pool_cap, now);
        let pool_headers = limit_headers(&pool_standing, now);
        Precheck::Blocked(self.blocked(&session.sub, request_id, Some(&pool_standing), pool_headers, Some(sorted.iter().map(|pool| pool.group.clone()).collect())))
    }
}

/// Pools in the order they are asked to pay (2.1.337 `nu` @355894431 [337-flow]):
/// `(t ? tu(t,c.group)-tu(t,l.group) : l.limit-c.limit) || (c.group<l.group?-1:1)`.
/// A group has one monthly `rbac_group` row (`spend_limits_scope` is unique), so
/// the reference's tie-break never sees two equal groups; comparing the names as
/// JS does (UTF-16 code units) gives the same order with a total ordering.
fn pool_order(pools: &[Pool], order: Option<&[String]>) -> Vec<Pool> {
    let position = |group: &str| order.map(|order| order.iter().position(|name| name == group).unwrap_or(order.len()));
    let mut sorted = pools.to_vec();
    sorted.sort_by(|a, b| {
        let first = match (position(&a.group), position(&b.group)) {
            (Some(x), Some(y)) => x.cmp(&y),
            _ => b.limit.total_cmp(&a.limit),
        };
        first.then_with(|| a.group.encode_utf16().cmp(b.group.encode_utf16()))
    });
    sorted
}

impl Meter {
    fn check_failed(&self, sub: &str, request_id: &str, message: &str) -> Precheck {
        self.check_failures.warn(&format!("spend check failed: {message}"));
        self.fault("check");
        if !self.config.get("enforcement").get("fail_closed_on_error").truthy() {
            return Precheck::Pass { headers: Vec::new(), paying_group: None };
        }
        Precheck::Blocked(self.blocked(sub, request_id, None, vec![("anthropic-ratelimit-unified-overage-disabled-reason".into(), "fetch_error".into())], None))
    }

    pub async fn usage(&self, session: &Session, request_id: &str) -> Response {
        let now = Utc::now();
        let cached = self.reads.lock().unwrap().get(&session.sub).filter(|(at, _)| at.elapsed() < Duration::from_millis(2000)).map(|(_, value)| value.clone());
        let body = match cached {
            Some(body) => Ok(body),
            None => self.read_usage(session, now).await,
        };
        match body {
            Ok(body) => {
                let mut reads = self.reads.lock().unwrap();
                if reads.len() >= 10000 {
                    reads.clear();
                }
                reads.insert(session.sub.clone(), (Instant::now(), body.clone()));
                Response::json(200, &body).with_header("cache-control", "no-store")
            }
            Err(message) => {
                log("warn", &format!("GET /api/oauth/usage: spend store read failed: {message} request_id={request_id}"));
                self.fault("check");
                Response::text(503, "spend limit unavailable").with_header("cache-control", "no-store")
            }
        }
    }

    async fn read_usage(&self, session: &Session, now: chrono::DateTime<Utc>) -> Result<Value, String> {
        let groups = session.groups.clone().unwrap_or_default();
        let bucket_keys = buckets(now);
        let read = async {
            let (caps, _) = self.store.caps(&session.sub, &groups, &self.mode(), &bucket_keys, &[], &bucket("monthly", now)).await.map_err(|error| error.message)?;
            if !caps.is_empty() {
                let standings: Vec<Standing> = caps.iter().map(|cap| standing(cap, now)).collect();
                let bound = binding(&standings);
                let mut body = Map::new();
                if let Some(bound) = &bound {
                    body.insert(
                        "extra_usage".into(),
                        json!({"is_enabled": true, "monthly_limit": bound.cap.cap_cents.parse::<f64>().unwrap_or(0.0), "used_credits": bound.cap.spent_cents.floor(), "utilization": (shown_utilization(bound) * 100.0).round(), "currency": "USD"}),
                    );
                }
                let limits: Vec<Value> = standings
                    .iter()
                    .map(|entry| {
                        let severity = if entry.exceeded || entry.utilization > 0.95 { "critical" } else if entry.utilization > 0.75 { "warning" } else { "normal" };
                        let active = bound.as_ref().is_some_and(|bound| bound.cap == entry.cap);
                        json!({"kind": "spend", "group": entry.cap.period, "percent": (shown_utilization(entry) * 100.0).round(), "resets_at": entry.resets_at.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(), "severity": severity, "is_active": active})
                    })
                    .collect();
                body.insert("limits".into(), Value::Array(limits));
                return Ok(Value::Object(body));
            }
            let [daily, weekly, monthly] = self.store.totals(&session.sub, &bucket_keys).await.map_err(|error| error.message)?;
            Ok(json!({"extra_usage": {"is_enabled": true, "monthly_limit": null, "used_credits": monthly, "utilization": null, "currency": "USD", "daily": {"limit": null, "used_credits": daily, "utilization": null}, "weekly": {"limit": null, "used_credits": weekly, "utilization": null}}, "limits": []}))
        };
        match tokio::time::timeout(Duration::from_millis(2500), read).await {
            Ok(result) => result,
            Err(_) => Err("spend usage read timed out".into()),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn meter(
        self: &Arc<Self>,
        response: Response,
        session: &Session,
        paying_group: Option<String>,
        request_id: &str,
        billing: Option<Value>,
        upstream: Option<String>,
        wire: Option<String>,
        model: Option<String>,
        body: Option<Value>,
        upstreams: Vec<Arc<Upstream>>,
        models: Vec<Js>,
        fast: bool,
    ) -> Response {
        let pricing = self.config.get("pricing").clone();
        if response.status < 400 {
            if let Some(wire) = &wire {
                let known = model.as_deref().and_then(crate::model_catalog::by_provider_id).is_some();
                if !known && override_for(&pricing, upstream.as_deref(), Some(wire), model.as_deref()).is_none() {
                    let mut seen = self.unknown_rates.lock().unwrap();
                    if crate::model_catalog::by_provider_id(wire).is_none() && !seen.contains(wire) && seen.len() < 1000 {
                        seen.insert(wire.clone());
                        log("warn", &format!("spend meter has no exact rates for model '{wire}' \u{2014} metering at the unknown-model default tier"));
                    }
                }
            }
        }
        if response.status >= 400 || matches!(response.body, Body::Empty) {
            return response;
        }
        let streaming = response.headers.get("content-type").unwrap_or_default().contains("text/event-stream");
        let Response { status, status_text, headers, body: inner } = response;
        let mut stream = match inner {
            Body::Full(bytes) => super::http::once(bytes),
            Body::Stream(stream) => stream,
            Body::Empty => unreachable!("handled above"),
        };
        let meter = self.clone();
        let session = session.clone();
        let request_id = request_id.to_string();
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel::<Result<Vec<u8>, String>>();
        let task = tokio::spawn(async move {
            let mut usage = Usage::new(streaming);
            while let Some(chunk) = stream.next().await {
                match chunk {
                    Ok(bytes) => {
                        usage.push(&bytes);
                        if sender.send(Ok(bytes)).is_err() {
                            break;
                        }
                    }
                    Err(error) => {
                        let _ = sender.send(Err(error));
                        break;
                    }
                }
            }
            drop(sender);
            let Some(counted) = usage.finish(body.as_ref(), &upstreams, &models, &meter.config, fast) else { return };
            let load_test = meter.config.get("load_test_mode").get("enabled").truthy();
            let cents = if load_test { 0.0 } else { cents_for(&counted, wire.as_deref(), model.as_deref(), &pricing, upstream.as_deref()) };
            let now = Utc::now();
            let bucket_keys = buckets(now);
            let personal = async {
                if let Err(error) = meter.store.record_spend(&session.sub, cents, &bucket_keys).await {
                    meter.write_failures.warn(&format!("spend record failed: {}", error.message));
                    meter.fault("write");
                }
            };
            let pooled = async {
                if let Some(group) = &paying_group {
                    meter.record_pooled(group, cents).await;
                }
            };
            tokio::join!(personal, pooled);
            if meter.admin().get("billing_group_tag").truthy() {
                let mut fields = json!({"request_id": request_id, "sub": session.sub});
                if let Some(Value::Object(billing)) = &billing {
                    for (key, value) in billing {
                        fields[key] = value.clone();
                    }
                }
                fields["model"] = json!(model);
                fields["input_tokens"] = counted.get("input_tokens").cloned().unwrap_or(Value::Null);
                fields["output_tokens"] = counted.get("output_tokens").cloned().unwrap_or(Value::Null);
                fields["cache_read_input_tokens"] = counted.get("cache_read_input_tokens").cloned().unwrap_or(Value::Null);
                fields["cache_creation_input_tokens"] = counted.get("cache_creation_input_tokens").cloned().unwrap_or(Value::Null);
                fields["cents"] = json!((cents * 1e6).round() / 1e6);
                if load_test {
                    fields["load_test"] = json!(true);
                }
                super::serve::audit("spend.metered", fields);
            }
        });
        self.track(task);
        let relay = futures_util::stream::unfold(receiver, |mut receiver| async move { receiver.recv().await.map(|chunk| (chunk, receiver)) });
        Response { status, status_text, headers, body: Body::Stream(relay.boxed()) }
    }

    pub async fn flush(&self) {
        loop {
            let pending: Vec<tokio::task::JoinHandle<()>> = std::mem::take(&mut *self.tasks.lock().unwrap());
            if pending.is_empty() {
                return;
            }
            for task in pending {
                let _ = task.await;
            }
        }
    }
}

fn override_for<'a>(pricing: &'a Js, upstream: Option<&str>, wire: Option<&str>, model: Option<&str>) -> Option<&'a Js> {
    let upstream = upstream?;
    let rows: Vec<&Js> = pricing.get("overrides").as_arr()?.iter().filter(|row| row.get("upstream").as_str() == Some(upstream)).collect();
    if rows.is_empty() {
        return None;
    }
    let same = |row: &&Js, model: Option<&str>| model.is_some_and(|model| row.get("model").key_string().to_lowercase() == model.to_lowercase());
    let key = wire.and_then(crate::model_catalog::by_provider_id).or_else(|| model.and_then(crate::model_catalog::by_provider_id)).map(|entry| entry.key);
    rows.iter().find(|row| same(row, wire)).or_else(|| rows.iter().find(|row| same(row, model))).or_else(|| key.and_then(|key| rows.iter().find(|row| crate::model_catalog::by_provider_id(&row.get("model").key_string()).map(|entry| entry.key) == Some(key)))).copied()
}

fn cents_for(usage: &Map<String, Value>, wire: Option<&str>, model: Option<&str>, pricing: &Js, upstream: Option<&str>) -> f64 {
    let count = |key: &str| usage.get(key).and_then(Value::as_f64).unwrap_or(0.0);
    let input = count("input_tokens");
    let output = count("output_tokens");
    let read = count("cache_read_input_tokens");
    let creation = count("cache_creation_input_tokens");
    let one_hour = usage.get("cache_creation").and_then(|split| split.get("ephemeral_1h_input_tokens")).and_then(Value::as_f64).unwrap_or(0.0).clamp(0.0, creation.max(0.0));
    let five_minute = (creation - one_hour).max(0.0);
    let searches = usage.get("server_tool_use").and_then(|tools| tools.get("web_search_requests")).and_then(Value::as_f64).unwrap_or(0.0);
    let prompt = input + read + creation;
    let (input_rate, output_rate, read_rate, write5, write1) = match override_for(pricing, upstream, wire, model) {
        Some(row) => {
            let tier = row.get("long_prompt");
            let row = match tier.get("above_prompt_tokens").as_num() {
                Some(above) if prompt > above => tier,
                _ => row,
            };
            let rate = |key: &str| row.get(key).as_num().unwrap_or(0.0);
            (rate("input"), rate("output"), rate("cache_read"), rate("cache_write_5m"), rate("cache_write_1h"))
        }
        None => {
            let named = [model, wire].into_iter().flatten().find(|name| crate::model_catalog::by_provider_id(name).is_some()).or(model).unwrap_or("");
            let (input_rate, output_rate, read_rate, write_rate) = crate::model::long_context_rates(named, prompt as u64).unwrap_or_else(|| crate::model::rates(named));
            let (write5, write1) = crate::model::cache_write_rates(named, prompt as u64).unwrap_or((write_rate, write_rate));
            (input_rate, output_rate, read_rate, write5, write1)
        }
    };
    let per_million = |tokens: f64| tokens / 1_000_000.0;
    let usd = per_million(input) * input_rate + per_million(output) * output_rate + per_million(read) * read_rate + per_million(five_minute) * write5 + per_million(one_hour) * write1 + searches * 0.01;
    usd * 100.0 * pricing.get("multiplier").as_num().unwrap_or(1.0)
}

struct Usage {
    streaming: bool,
    pending: String,
    text: String,
    total_chars: usize,
    overflow: bool,
    usage: Map<String, Value>,
    seen: bool,
    estimated_chars: usize,
    saw_output: bool,
}

impl Usage {
    fn new(streaming: bool) -> Usage {
        let mut usage = Map::new();
        usage.insert("input_tokens".into(), json!(0));
        usage.insert("output_tokens".into(), json!(0));
        Usage { streaming, pending: String::new(), text: String::new(), total_chars: 0, overflow: false, usage, seen: false, estimated_chars: 0, saw_output: false }
    }

    fn push(&mut self, bytes: &[u8]) {
        let text = String::from_utf8_lossy(bytes);
        if self.streaming {
            self.pending.push_str(&text);
            let normalized = self.pending.replace("\r\n", "\n");
            let mut frames: Vec<&str> = normalized.split("\n\n").collect();
            let rest = frames.pop().unwrap_or("").to_string();
            for frame in frames {
                self.frame(frame);
            }
            self.pending = if rest.len() > 8388608 { String::new() } else { rest };
            return;
        }
        self.total_chars += text.chars().count();
        if self.overflow {
            return;
        }
        self.text.push_str(&text);
        if self.text.len() > 8388608 {
            self.overflow = true;
            self.text.clear();
        }
    }

    fn field<'a>(frame: &'a str, name: &str) -> Option<&'a str> {
        frame.lines().find_map(|line| line.strip_prefix(name).map(|value| value.strip_prefix(' ').unwrap_or(value)))
    }

    fn frame(&mut self, frame: &str) {
        let event = Self::field(frame, "event:").map(str::trim);
        if event == Some("content_block_delta") || (event.is_none() && !frame.contains("\"usage\"") && frame.contains("\"content_block_delta\"")) {
            if let Some(data) = Self::field(frame, "data:") {
                self.estimated_chars += data.len().saturating_sub(80);
            }
            return;
        }
        if event.is_some_and(|event| event != "message_start" && event != "message_delta") || (event.is_none() && !frame.contains("\"usage\"")) {
            return;
        }
        let Some(data) = Self::field(frame, "data:") else { return };
        let Ok(value) = serde_json::from_str::<Value>(data.trim()) else { return };
        match value.get("type").and_then(Value::as_str) {
            Some("message_start") => {
                if let Some(Value::Object(start)) = value.get("message").and_then(|message| message.get("usage")) {
                    self.take(start);
                    self.seen = true;
                }
            }
            Some("message_delta") => {
                let Some(Value::Object(delta)) = value.get("usage") else { return };
                for key in ["input_tokens", "cache_read_input_tokens", "cache_creation_input_tokens"] {
                    let given = if key == "cache_creation_input_tokens" { creation_tokens(delta) } else { delta.get(key).and_then(Value::as_f64) };
                    if let Some(given) = given {
                        if given > self.usage.get(key).and_then(Value::as_f64).unwrap_or(0.0) {
                            self.usage.insert(key.into(), json!(given));
                        }
                    }
                }
                if let Some(output) = delta.get("output_tokens").filter(|value| !value.is_null()) {
                    self.usage.insert("output_tokens".into(), output.clone());
                    self.saw_output = true;
                }
                if let Some(tools) = delta.get("server_tool_use").filter(|value| !value.is_null()) {
                    self.usage.insert("server_tool_use".into(), tools.clone());
                }
                self.seen = true;
            }
            _ => {}
        }
    }

    fn take(&mut self, given: &Map<String, Value>) {
        if let Some(input) = given.get("input_tokens").filter(|value| !value.is_null()) {
            self.usage.insert("input_tokens".into(), input.clone());
        }
        for key in ["cache_read_input_tokens"] {
            match given.get(key).filter(|value| !value.is_null()) {
                Some(value) => self.usage.insert(key.into(), value.clone()),
                None => self.usage.remove(key),
            };
        }
        match creation_tokens(given) {
            Some(value) => self.usage.insert("cache_creation_input_tokens".into(), json!(value)),
            None => self.usage.remove("cache_creation_input_tokens"),
        };
        match given.get("cache_creation").filter(|value| !value.is_null()) {
            Some(value) => self.usage.insert("cache_creation".into(), value.clone()),
            None => self.usage.remove("cache_creation"),
        };
        if let Some(tools) = given.get("server_tool_use").filter(|value| !value.is_null()) {
            self.usage.insert("server_tool_use".into(), tools.clone());
        }
        if let Some(speed) = given.get("speed") {
            self.usage.insert("speed".into(), speed.clone());
        }
    }

    fn finish(mut self, body: Option<&Value>, _upstreams: &[Arc<Upstream>], _models: &[Js], _config: &Js, fast: bool) -> Option<Map<String, Value>> {
        if self.streaming {
            if !self.pending.is_empty() {
                let rest = std::mem::take(&mut self.pending);
                self.frame(&rest);
            }
            if !self.saw_output && self.estimated_chars > 0 {
                self.usage.insert("output_tokens".into(), json!((self.estimated_chars as f64 / 4.0).ceil()));
                self.seen = true;
            }
            return self.seen.then_some(self.usage);
        }
        if !self.overflow {
            if let Ok(Value::Object(reply)) = serde_json::from_str::<Value>(&self.text) {
                if let Some(Value::Object(given)) = reply.get("usage") {
                    self.take(given);
                    self.usage.insert("output_tokens".into(), given.get("output_tokens").cloned().filter(|value| !value.is_null()).unwrap_or(json!(0)));
                    return Some(self.usage);
                }
                return None;
            }
        }
        if self.total_chars == 0 {
            return None;
        }
        let estimate = body.map(|body| (body.get("messages").map(Value::to_string).unwrap_or_default().len() + body.get("system").map(Value::to_string).unwrap_or_default().len()) as f64 / 4.0).unwrap_or(0.0);
        let mut usage = Map::new();
        usage.insert("input_tokens".into(), json!(estimate.ceil()));
        usage.insert("output_tokens".into(), json!((self.total_chars as f64 / 4.0).ceil()));
        if fast {
            usage.insert("speed".into(), json!("fast"));
        }
        Some(usage)
    }
}

fn creation_tokens(usage: &Map<String, Value>) -> Option<f64> {
    let given = usage.get("cache_creation_input_tokens").and_then(Value::as_f64);
    let split = usage.get("cache_creation").map(|split| ["ephemeral_5m_input_tokens", "ephemeral_1h_input_tokens"].iter().map(|key| split.get(key).and_then(Value::as_f64).unwrap_or(0.0)).sum::<f64>()).unwrap_or(0.0);
    if given.is_none_or(|given| given == 0.0) && split > 0.0 {
        Some(split)
    } else {
        given
    }
}

#[derive(Default)]
struct Breaker {
    fails: u32,
    open_until: Option<Instant>,
    probing: bool,
}

#[derive(Default)]
struct Destination {
    in_flight: usize,
    dropped: u64,
    refused: u64,
    breakers: HashMap<String, Breaker>,
}

#[derive(Default)]
pub struct Fanout {
    states: Arc<Mutex<HashMap<String, Destination>>>,
    google: Arc<Mutex<HashMap<String, Arc<super::google::Google>>>>,
}

fn clip_words(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let cut: String = text.chars().take(limit - 1).collect();
    let at_word = match cut.trim_end_matches(|c: char| !c.is_whitespace()).len() {
        0 => String::new(),
        end => cut[..end].trim_end().to_string(),
    };
    let kept = if at_word.chars().count() > limit / 2 { at_word } else { cut.trim_end().to_string() };
    format!("{kept}\u{2026}")
}

fn hide_credentials(text: &str) -> String {
    static USERINFO: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"(\b\w+://)[^@/]+@").expect("static regex"));
    USERINFO.replace_all(text, "$1").into_owned()
}

impl Fanout {
    async fn google_headers(google: &Mutex<HashMap<String, Arc<super::google::Google>>>, key: &str, file: Option<String>, client: &reqwest::Client) -> Result<Vec<(String, String)>, String> {
        let auth = google
            .lock()
            .unwrap()
            .entry(key.to_string())
            .or_insert_with(|| {
                let source = file.map_or(super::google::Source::Default, super::google::Source::KeyFile);
                Arc::new(super::google::Google::new(source, "", client.clone()))
            })
            .clone();
        let fetched = match tokio::time::timeout(Duration::from_secs(10), auth.headers()).await {
            Ok(fetched) => fetched,
            Err(_) => Err("no Google credentials or token within 10 s".to_string()),
        };
        fetched.map_err(|message| {
            let mut google = google.lock().unwrap();
            if google.get(key).is_some_and(|held| Arc::ptr_eq(held, &auth)) {
                google.remove(key);
            }
            format!("no Google access token: {}", clip_words(&message, 500))
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn fanout(&self, client: &reqwest::Client, path: &str, body: Vec<u8>, content_type: String, encoding: Option<String>, destinations: Vec<Js>, allow_loopback: bool) {
        for destination in destinations {
            let base = destination.get("url").key_string();
            let target = format!("{}{path}", base.trim_end_matches('/'));
            let states = self.states.clone();
            let probing = {
                let mut states = states.lock().unwrap();
                let state = states.entry(base.clone()).or_default();
                let breaker = state.breakers.entry(path.to_string()).or_default();
                if breaker.probing || breaker.open_until.is_some_and(|until| until > Instant::now()) {
                    continue;
                }
                if state.in_flight >= 128 {
                    if state.dropped % 100 == 0 {
                        log("warn", &format!("otel fanout saturated ({} in flight to {}); dropping", state.in_flight, hide_credentials(&base)));
                    }
                    state.dropped += 1;
                    continue;
                }
                let breaker = state.breakers.get_mut(path).expect("inserted above");
                let probing = breaker.fails >= 5;
                breaker.probing = probing;
                state.in_flight += 1;
                probing
            };
            let mut headers = vec![("content-type".to_string(), content_type.clone())];
            if let Some(encoding) = &encoding {
                headers.push(("content-encoding".to_string(), encoding.clone()));
            }
            let own: Vec<(String, String)> = destination.get("headers").as_obj().map(|headers| headers.iter().map(|(name, value)| (name.clone(), value.key_string())).collect()).unwrap_or_default();
            headers.extend(own.iter().cloned());
            let google = destination.get("auth").truthy().then(|| {
                let file = destination.get("auth").get("google").get("service_account_json").as_str().map(str::to_string);
                (format!("{base}\0{}", file.clone().unwrap_or_default()), file)
            });
            let auths = self.google.clone();
            let client = client.clone();
            let path = path.to_string();
            let body = body.clone();
            tokio::spawn(async move {
                let outcome: Result<Result<(), String>, String> = async {
                    let mut headers = headers;
                    if let Some((key, file)) = google {
                        // A Google credential replaces every Authorization
                        // header and adds what the destination did not set.
                        let fetched = Self::google_headers(&auths, &key, file, &client).await?;
                        headers.retain(|(name, _)| !name.eq_ignore_ascii_case("authorization"));
                        for (name, value) in fetched {
                            if name == "authorization" || !own.iter().any(|(own, _)| own.eq_ignore_ascii_case(&name)) {
                                headers.push((name, value));
                            }
                        }
                    }
                    let mut request = client.post(&target).timeout(Duration::from_secs(10)).body(body);
                    for (name, value) in headers {
                        request = request.header(name, value);
                    }
                    let response = super::upstream::checked(&client, request, &target, allow_loopback).await?;
                    let status = response.status();
                    let line = format!("{} {}", status.as_u16(), status.canonical_reason().unwrap_or(""));
                    if matches!(status.as_u16(), 400 | 413 | 415 | 422 | 431) {
                        Ok(Err(line))
                    } else if status.is_success() {
                        Ok(Ok(()))
                    } else {
                        Err(line)
                    }
                }
                .await;
                let mut states = states.lock().unwrap();
                let state = states.entry(base.clone()).or_default();
                state.in_flight = state.in_flight.saturating_sub(1);
                let refused_count = state.refused;
                let breaker = state.breakers.entry(path.clone()).or_default();
                if probing {
                    breaker.probing = false;
                }
                match outcome {
                    Ok(Ok(())) => {
                        breaker.fails = 0;
                        breaker.open_until = None;
                    }
                    Ok(Err(line)) => {
                        if refused_count % 100 == 0 {
                            log("warn", &format!("otel dest {} refused an export's payload: {} (not counted as a dest failure)", hide_credentials(&target), hide_credentials(&line)));
                        }
                        state.refused += 1;
                    }
                    Err(message) => {
                        breaker.fails += 1;
                        if breaker.fails < 5 {
                            log("warn", &format!("otel forward to {} failed: {}", hide_credentials(&target), hide_credentials(&message)));
                        } else if breaker.open_until.is_none_or(|until| until <= Instant::now()) {
                            breaker.open_until = Some(Instant::now() + Duration::from_secs(30));
                            log("warn", &format!("otel dest {} tripped; skipping 30s (last failure: {})", hide_credentials(&target), hide_credentials(&message)));
                        }
                    }
                }
            });
        }
    }
}

pub struct GoogleGroups {
    email: String,
    key: String,
    admin: String,
    client: reqwest::Client,
    token: Mutex<Option<(String, i64)>>,
}

impl GoogleGroups {
    pub fn load(config: &Js, client: reqwest::Client) -> Result<GoogleGroups, String> {
        let path = config.get("service_account_json_path").key_string();
        let text = super::read_text(&path)?;
        let key: Value = serde_json::from_str(&text).map_err(|_| format!("JSON Parse error: Unexpected identifier in {path}"))?;
        match (key.get("client_email").and_then(Value::as_str), key.get("private_key").and_then(Value::as_str)) {
            (Some(email), Some(pem)) => Ok(GoogleGroups { email: email.into(), key: pem.into(), admin: config.get("admin_email").key_string(), client, token: Mutex::new(None) }),
            _ => Err(format!("oidc.google_groups: {path} is not a Google service-account key (missing client_email or private_key)")),
        }
    }

    async fn token(&self) -> Result<String, String> {
        let now = Utc::now().timestamp();
        if let Some((token, expires)) = self.token.lock().unwrap().clone() {
            if expires - 60 > now {
                return Ok(token);
            }
        }
        let claims = json!({"scope": "https://www.googleapis.com/auth/admin.directory.group.readonly", "iss": self.email, "sub": self.admin, "aud": "https://oauth2.googleapis.com/token", "iat": now, "exp": now + 3600});
        let assertion = super::oidc::sign_rs256(&json!({"alg": "RS256", "typ": "JWT"}), &claims, &self.key)?;
        let response = self
            .client
            .post("https://oauth2.googleapis.com/token")
            .form(&[("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"), ("assertion", assertion.as_str())])
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(|error| super::upstream::fetch_error(&error))?;
        let status = response.status().as_u16();
        let text = response.text().await.unwrap_or_default();
        if !(200..300).contains(&status) {
            return Err(format!("google token endpoint {status}: {}", super::upstream::cut(&text, 500)));
        }
        let body: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let token = body.get("access_token").and_then(Value::as_str).ok_or("google token endpoint returned no access_token")?.to_string();
        *self.token.lock().unwrap() = Some((token.clone(), now + body.get("expires_in").and_then(Value::as_i64).unwrap_or(3600)));
        Ok(token)
    }

    pub async fn lookup(&self, user: &str) -> Result<Vec<String>, super::oidc::Failure> {
        let result = async {
            let token = self.token().await?;
            let mut groups = Vec::new();
            let mut page: Option<String> = None;
            for _ in 0..50 {
                let mut url = reqwest::Url::parse("https://admin.googleapis.com/admin/directory/v1/groups").expect("static URL");
                url.query_pairs_mut().append_pair("userKey", user).append_pair("maxResults", "200");
                if let Some(page) = &page {
                    url.query_pairs_mut().append_pair("pageToken", page);
                }
                let response = self.client.get(url).bearer_auth(&token).timeout(Duration::from_secs(10)).send().await.map_err(|error| super::upstream::fetch_error(&error))?;
                let status = response.status().as_u16();
                let text = response.text().await.unwrap_or_default();
                if !(200..300).contains(&status) {
                    if status == 401 {
                        *self.token.lock().unwrap() = None;
                    }
                    return Err(format!("directory API {status}: {}", super::upstream::cut(&text, 500)));
                }
                let body: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                for group in body.get("groups").and_then(Value::as_array).into_iter().flatten() {
                    if let Some(email) = group.get("email").and_then(Value::as_str) {
                        groups.push(email.to_lowercase());
                    }
                }
                page = body.get("nextPageToken").and_then(Value::as_str).map(str::to_string);
                if page.is_none() {
                    break;
                }
            }
            Ok::<_, String>(groups)
        }
        .await;
        result.map_err(|message| {
            log("warn", &format!("google_groups lookup failed: {message}"));
            super::oidc::Failure { message: format!("google_groups lookup failed: {message}"), code: Some("GOOGLE_GROUPS_UNAVAILABLE".into()), ..Default::default() }
        })
    }
}

fn string_list(value: Option<&Value>) -> Option<Vec<String>> {
    value?.as_array()?.iter().map(|item| item.as_str().map(str::to_string)).collect()
}

fn joined(left: Option<Vec<String>>, right: Option<Vec<String>>) -> Option<Vec<String>> {
    let (left, right) = (left?, right?);
    let mut out: Vec<String> = Vec::new();
    for item in left.into_iter().chain(right) {
        if !out.contains(&item) {
            out.push(item);
        }
    }
    Some(out)
}

pub fn desktop_bootstrap(config: &Js, upstreams: &[Arc<Upstream>], models: &[Js], policy: &Served, session: &Session, origin: &str) -> Value {
    let settings = policy.settings.to_value();
    let desktop = (!policy.desktop.is_undefined()).then(|| policy.desktop.to_value());
    let mut own = Map::new();
    if let Some(deny) = string_list(settings.pointer("/permissions/deny")) {
        let tools: Vec<String> = deny.into_iter().filter(|rule| !rule.contains('(') && !rule.starts_with("mcp__")).collect();
        if !tools.is_empty() {
            own.insert("disabledBuiltinTools".into(), json!(tools));
        }
    }
    let configured = config.get("upstreams").as_arr().cloned().unwrap_or_default();
    let all_bedrock = !configured.is_empty() && configured.iter().all(|upstream| matches!(upstream.get("provider").as_str(), Some("bedrock" | "mantle")));
    let has_search = super::check::web_search_builtin(policy.desktop.get("managedMcpServers")).is_some();
    if all_bedrock && !has_search {
        let current = string_list(own.get("disabledBuiltinTools")).unwrap_or_default();
        if let Some(merged) = joined(Some(current), Some(vec!["WebSearch".into()])) {
            own.insert("disabledBuiltinTools".into(), json!(merged));
        }
    }
    let combined = joined(string_list(own.get("disabledBuiltinTools")), string_list(desktop.as_ref().and_then(|desktop| desktop.get("disabledBuiltinTools"))));
    let overlay = desktop.map(|desktop| {
        let mut out = desktop.as_object().cloned().unwrap_or_default();
        if let Some(combined) = &combined {
            out.insert("disabledBuiltinTools".into(), json!(combined));
        }
        out
    });
    let mut body = Map::new();
    body.insert("inferenceProvider".into(), json!("gateway"));
    body.insert("inferenceGatewayBaseUrl".into(), json!(origin));
    body.insert("inferenceCredentialKind".into(), json!("interactive"));
    if policy.under_code && policy.desktop_session {
        body.insert("inferenceGatewayManagedClaudeCode".into(), json!(true));
    }
    let telemetry = config.get("telemetry");
    if telemetry.get("forward_to").as_arr().is_some_and(|list| !list.is_empty()) && config.get("listen").get("public_url").truthy() {
        let env = settings.get("env").and_then(Value::as_object);
        let json_protocol = ["OTEL_EXPORTER_OTLP_PROTOCOL", "OTEL_EXPORTER_OTLP_METRICS_PROTOCOL", "OTEL_EXPORTER_OTLP_LOGS_PROTOCOL", "OTEL_EXPORTER_OTLP_TRACES_PROTOCOL"].iter().any(|name| env.and_then(|env| env.get(*name)).and_then(Value::as_str) == Some("http/json"));
        let mut attributes = telemetry.get("resource_attributes").to_value().as_object().cloned().unwrap_or_default();
        attributes.insert("enduser.id".into(), json!(session.email.clone().unwrap_or_else(|| session.sub.clone())));
        if let Some(email) = &session.email {
            attributes.insert("user.email".into(), json!(email));
        }
        let groups = session.groups.clone().unwrap_or_default();
        let list = groups.join(",");
        let header_safe = |text: &str| !text.chars().any(|c| !('\u{21}'..='\u{7e}').contains(&c) || ",;=\\\"%".contains(c));
        if !list.is_empty() && !groups.iter().any(|group| group.contains(',') || group.contains('=')) && list.len() <= 255 {
            attributes.insert("user.groups".into(), json!(list));
        }
        if header_safe(&session.sub) && session.sub.len() <= 255 {
            attributes.insert("enduser.sub".into(), json!(session.sub));
        }
        body.insert("otlpEndpoint".into(), json!(origin));
        body.insert("otlpProtocol".into(), json!(if json_protocol { "http/json" } else { "http/protobuf" }));
        body.insert("otlpResourceAttributes".into(), Value::Object(attributes));
    }
    let windows = !super::serve::disables_1m(&policy.settings);
    let auto_include = config.get("auto_include_builtin_models").truthy();
    let listed: Vec<Value> = super::upstream::listed_models(models, upstreams, auto_include, Some(policy))
        .into_iter()
        .map(|(id, label, _)| {
            let mut row = Map::new();
            row.insert("name".into(), json!(id));
            if label != id {
                row.insert("labelOverride".into(), json!(label));
            }
            if windows && supports_1m(&id, upstreams, models, auto_include) {
                row.insert("supports1m".into(), json!(true));
            }
            Value::Object(row)
        })
        .collect();
    if !listed.is_empty() {
        body.insert("inferenceModels".into(), Value::Array(listed));
    }
    body.extend(own);
    if let Some(hosts) = string_list(settings.pointer("/sandbox/network/allowedDomains")).filter(|hosts| !hosts.is_empty()) {
        body.insert("coworkEgressAllowedHosts".into(), json!(hosts));
    }
    if let Some(overlay) = overlay {
        body.extend(overlay);
    }
    body.insert("expiresAt".into(), json!(Utc::now().timestamp() + (config.get("session").get("ttl_hours").as_num().unwrap_or(1.0) * 3600.0) as i64));
    Value::Object(body)
}

fn beta_1m(model: &str) -> Option<bool> {
    let row = crate::model_catalog::by_provider_id(model)?;
    if matches!(row.key, "sonnet40" | "sonnet45") {
        return Some(false);
    }
    Some(row.native_1m || matches!(row.key, "sonnet35" | "sonnet37" | "sonnet46" | "opus46"))
}

fn supports_1m(model: &str, upstreams: &[Arc<Upstream>], models: &[Js], auto_include: bool) -> bool {
    let own = if matches!(crate::model_catalog::by_provider_id(model).map(|row| row.key), Some("sonnet40" | "sonnet45")) { None } else { beta_1m(model) };
    if own == Some(false) {
        return false;
    }
    let routed: Vec<Option<bool>> = upstreams
        .iter()
        .filter_map(|upstream| {
            let route = super::check::resolve(model, &upstream.config, models, auto_include, false);
            route.ok.then(|| beta_1m(&route.model))
        })
        .collect();
    !routed.contains(&Some(false)) && (own == Some(true) || routed.contains(&Some(true)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buckets_and_resets_follow_utc_periods() {
        let at = Utc.with_ymd_and_hms(2026, 12, 31, 23, 0, 0).unwrap();
        assert_eq!(buckets(at), ["2026-12-31".to_string(), "2026-W53".to_string(), "2026-12".to_string()]);
        assert_eq!(resets("monthly", at), Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).unwrap());
        assert_eq!(resets("weekly", at), Utc.with_ymd_and_hms(2027, 1, 4, 0, 0, 0).unwrap());
    }

    #[test]
    fn streamed_usage_is_read_from_start_and_delta_frames() {
        let mut usage = Usage::new(true);
        usage.push(b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":1}}}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":7}}\n\n");
        let counted = usage.finish(None, &[], &[], &Js::Undefined, false).unwrap();
        assert_eq!((counted["input_tokens"].as_f64(), counted["output_tokens"].as_f64()), (Some(10.0), Some(7.0)));
    }

    #[test]
    fn an_override_prices_long_prompts_and_split_cache_writes() {
        let pricing = Js::from_value(&json!({"overrides": [{
            "upstream": "main", "model": "claude-haiku-5-5", "input": 1, "output": 2, "cache_read": 0.1, "cache_write_5m": 1.25, "cache_write_1h": 2,
            "long_prompt": {"above_prompt_tokens": 100, "input": 10, "output": 20, "cache_read": 1, "cache_write_5m": 12.5, "cache_write_1h": 20}
        }]}));
        let usage = |value: Value| value.as_object().unwrap().clone();
        let cents = |usage: &Map<String, Value>| cents_for(usage, None, Some("claude-haiku-5-5"), &pricing, Some("main"));
        let short = usage(json!({"input_tokens": 50, "output_tokens": 10}));
        assert!((cents(&short) - (50.0 * 1.0 + 10.0 * 2.0) / 1e6 * 100.0).abs() < 1e-9);
        let long = usage(json!({"input_tokens": 120, "output_tokens": 10, "cache_creation_input_tokens": 30, "cache_creation": {"ephemeral_1h_input_tokens": 10}}));
        assert!((cents(&long) - (120.0 * 10.0 + 10.0 * 20.0 + 20.0 * 12.5 + 10.0 * 20.0) / 1e6 * 100.0).abs() < 1e-9);
        let over = usage(json!({"input_tokens": 50, "output_tokens": 0, "cache_creation_input_tokens": 5, "cache_creation": {"ephemeral_1h_input_tokens": 9}}));
        assert!((cents(&over) - (50.0 * 1.0 + 5.0 * 2.0) / 1e6 * 100.0).abs() < 1e-9);
    }

    #[test]
    fn pools_pay_in_the_reference_order_with_names_compared_as_utf16() {
        let pool = |group: &str, limit: f64| Pool { group: group.into(), limit, spent: 0.0 };
        let groups = |pools: Vec<Pool>| pools.into_iter().map(|pool| pool.group).collect::<Vec<_>>();
        let pools = [pool("\u{FF5E}", 500.0), pool("\u{1F600}", 500.0), pool("b", 900.0), pool("a", 500.0)];
        assert_eq!(groups(pool_order(&pools, None)), ["b", "a", "\u{1F600}", "\u{FF5E}"]);
        let order = ["a".to_string()];
        assert_eq!(groups(pool_order(&pools, Some(&order))), ["a", "b", "\u{1F600}", "\u{FF5E}"]);
        assert_eq!(groups(pool_order(&pools, Some(&[]))), ["a", "b", "\u{1F600}", "\u{FF5E}"]);
    }

    #[tokio::test(start_paused = true)]
    async fn pooled_spend_waits_for_the_write_in_flight_and_a_stuck_write_is_warned_about() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let pooled = Arc::new(Pooled::default());
        let written = Arc::new(Mutex::new(Vec::<Vec<(String, f64)>>::new()));
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let warnings = Arc::new(AtomicUsize::new(0));
        let record = |group: &'static str, cents: f64| {
            let (pooled, written, gate, warnings) = (pooled.clone(), written.clone(), gate.clone(), warnings.clone());
            async move {
                let write = |batch| {
                    let (written, gate) = (written.clone(), gate.clone());
                    async move {
                        written.lock().unwrap().push(batch);
                        gate.acquire().await.unwrap().forget();
                    }
                };
                let warn = || {
                    warnings.fetch_add(1, Ordering::SeqCst);
                };
                pooled.record(group, cents, write, warn).await;
            }
        };
        let first = tokio::spawn(record("design", 1.0));
        while written.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
        record("design", 2.0).await;
        record("research", 3.0).await;
        record("design", 4.0).await;
        tokio::time::advance(Duration::from_secs(29)).await;
        record("research", 1.0).await;
        assert_eq!((written.lock().unwrap().len(), warnings.load(Ordering::SeqCst)), (1, 0));
        tokio::time::advance(Duration::from_secs(1)).await;
        record("design", 0.5).await;
        assert_eq!(warnings.load(Ordering::SeqCst), 1);
        tokio::time::advance(Duration::from_secs(29)).await;
        record("research", 0.5).await;
        assert_eq!(warnings.load(Ordering::SeqCst), 1);
        tokio::time::advance(Duration::from_secs(1)).await;
        record("research", 0.5).await;
        assert_eq!(warnings.load(Ordering::SeqCst), 2);
        gate.add_permits(2);
        first.await.unwrap();
        assert_eq!(*written.lock().unwrap(), vec![vec![("design".to_string(), 1.0)], vec![("design".to_string(), 6.5), ("research".to_string(), 5.0)]]);
        gate.add_permits(1);
        record("design", 1.0).await;
        assert_eq!(written.lock().unwrap().len(), 3);
        assert_eq!(warnings.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_google_authed_destination_sends_the_google_token_in_place_of_its_own() {
        use super::super::google::tests::fake;
        use super::super::http::Response as Reply;
        let (sts, _) = fake(|_| Reply::json(200, &json!({"access_token": "ya29.otel", "expires_in": 3600, "token_type": "Bearer"}))).await;
        let (collector, seen) = fake(|_| Reply::text(200, "")).await;
        let dir = std::env::temp_dir().join(format!("gateway-otel-google-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let subject = dir.join("subject");
        std::fs::write(&subject, "subject-jwt").unwrap();
        let key = dir.join("credentials.json");
        let credentials = json!({"type": "external_account", "audience": "//iam.googleapis.com/projects/1/locations/global/workloadIdentityPools/p/providers/q", "subject_token_type": "urn:ietf:params:oauth:token-type:jwt", "token_url": format!("{sts}/v1/token"), "credential_source": {"file": subject.to_string_lossy()}});
        std::fs::write(&key, credentials.to_string()).unwrap();
        let destination = Js::from_value(&json!({"url": collector, "headers": {"Authorization": "Bearer mine", "X-Goog-User-Project": "own", "x-team": "a"}, "auth": {"google": {"service_account_json": key.to_string_lossy()}}}));
        let fanout = Fanout::default();
        fanout.fanout(&reqwest::Client::new(), "/v1/metrics", b"{}".to_vec(), "application/json".into(), None, vec![destination], true);
        for _ in 0..500 {
            if !seen.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let calls = seen.lock().unwrap().clone();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].1, "/v1/metrics");
        let values = |name: &str| calls[0].2.iter().filter(|(header, _)| header.eq_ignore_ascii_case(name)).map(|(_, value)| value.clone()).collect::<Vec<_>>();
        assert_eq!(values("authorization"), ["Bearer ya29.otel"]);
        assert_eq!(values("x-goog-user-project"), ["own"]);
        assert_eq!(values("x-team"), ["a"]);
        assert_eq!(fanout.google.lock().unwrap().len(), 1, "the credential is kept for the next export");

        let missing = Js::from_value(&json!({"url": collector, "auth": {"google": {"service_account_json": "/nonexistent/otel/key.json"}}}));
        let fanout = Fanout::default();
        fanout.fanout(&reqwest::Client::new(), "/v1/logs", b"{}".to_vec(), "application/json".into(), None, vec![missing], true);
        let key_path = std::path::absolute("/nonexistent/otel/key.json").unwrap();
        let expected = format!("warn otel forward to {collector}/v1/logs failed: no Google access token: ENOENT: no such file or directory, open '{}'", key_path.display());
        for _ in 0..500 {
            if super::super::check::LINES.lock().unwrap().contains(&expected) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(super::super::check::LINES.lock().unwrap().contains(&expected));
        assert!(fanout.google.lock().unwrap().is_empty(), "a failed credential is built afresh next time");
        assert_eq!(seen.lock().unwrap().len(), 1, "nothing is sent without the token");
    }
}
