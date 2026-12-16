use super::tests::{config, fake, gateway, gateway_with, logged, token, SECRET};
use super::*;
use super::super::meter;
use super::super::store::Spend;

const WRITE_KEY: &str = "wk_0123456789abcdef0123456789abcdef";
const READ_KEY: &str = "rk_0123456789abcdef0123456789abcdef";
const ADMIN: &str = "admin:\n  write_keys:\n    - id: ops\n      key: \"wk_0123456789abcdef0123456789abcdef\"\n  read_keys:\n    - id: viewer\n      key: \"rk_0123456789abcdef0123456789abcdef\"\n";

async fn slow(delay_ms: u64, answer: impl Fn(&Request) -> Response + Send + Sync + 'static) -> http::Server {
    let answer = Arc::new(answer);
    let handler: http::Handler = Arc::new(move |request: Request| {
        let reply = answer(&request);
        async move {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            reply
        }
        .boxed()
    });
    http::serve("127.0.0.1", 0, None, 1 << 20, handler).await.unwrap()
}

fn count(needle: &str) -> usize {
    check::LINES.lock().unwrap().iter().filter(|line| line.contains(needle)).count()
}

fn buckets() -> [String; 3] {
    let now = chrono::Utc::now();
    [meter::bucket("daily", now), meter::bucket("weekly", now), meter::bucket("monthly", now)]
}

fn header(seen: &[(String, String)], name: &str) -> Option<String> {
    seen.iter().find(|(key, _)| key == name).map(|(_, value)| value.clone())
}

async fn ask(base: &str, bearer: &str, body: &str) -> reqwest::Response {
    reqwest::Client::new().post(format!("{base}/v1/messages")).bearer_auth(bearer).body(body.to_string()).send().await.unwrap()
}

async fn admin_post(base: &str, body: Value) -> Value {
    let reply = reqwest::Client::new().post(format!("{base}/v1/organizations/spend_limits")).header("x-api-key", WRITE_KEY).body(body.to_string()).send().await.unwrap();
    assert_eq!(reply.status(), 200);
    reply.json().await.unwrap()
}

fn yaml_with(upstreams: &str, extra: &str) -> String {
    format!("listen:\n  host: 127.0.0.1\n  port: 0\nupstreams:\n{upstreams}session:\n  jwt_secret: \"{SECRET}\"\nstore:\n  postgres_url: postgres://localhost/gw\noidc:\n  issuer: https://idp.example.com\n  client_id: gw\n  client_secret: s3cret\n{extra}")
}

fn monthly_reset() -> String {
    use chrono::Datelike;
    let now = chrono::Utc::now();
    let (year, month) = if now.month() == 12 { (now.year() + 1, 1) } else { (now.year(), now.month() + 1) };
    let first = chrono::NaiveDate::from_ymd_opt(year, month, 1).unwrap();
    first.format("%b 1").to_string()
}

const MESSAGE: &str = "{\"model\":\"claude-sonnet-5-5\",\"max_tokens\":8,\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}";

fn usage_reply(_: &Request) -> Response {
    Response::json(200, &json!({"id": "msg_u", "type": "message", "content": [], "usage": {"input_tokens": 100000, "output_tokens": 100000}}))
}

#[tokio::test]
async fn refused_requests_audit_their_model_postgres_warns_once_and_a_departed_client_is_not_an_upstream_failure() {
    let store = Arc::new(store::Memory::default());
    let (upstream, seen) = fake(|_| Response::text(200, "{}")).await;
    let extra = "managed:\n  policies:\n    - match: {}\n      cli: {availableModels: [claude-haiku-4-5]}\n";
    let (running, base, _) = gateway(&config(upstream.port, extra), store.clone(), None).await;
    let client = reqwest::Client::new();
    let refused = client.post(format!("{base}/v1/messages")).header("x-client-request-id", "refused.152").bearer_auth(token("u152", "u152@example.com", &[])).body("{\"model\":\"claude-opus-4-6\",\"messages\":[]}").send().await.unwrap();
    assert_eq!(refused.status(), 400);
    assert_eq!(refused.json::<Value>().await.unwrap()["error"]["message"], "model claude-opus-4-6 is not in your role's availableModels allowlist");
    assert!(logged("\"evt\":\"inference\",\"request_id\":\"refused.152\",\"sub\":\"u152\",\"email\":\"u152@example.com\",\"path\":\"/v1/messages\",\"model\":\"claude-opus-4-6\",\"upstream\":null,\"upstream_request_id\":null,\"upstream_cloud_request_id\":null,\"status\":400"));
    assert!(seen.lock().unwrap().is_empty());
    store.fail.store(true, Ordering::SeqCst);
    for _ in 0..2 {
        let ready = client.get(format!("{base}/readyz")).send().await.unwrap();
        assert_eq!((ready.status().as_u16(), ready.text().await.unwrap()), (503, "store unavailable".to_string()));
    }
    assert_eq!(count("Postgres is not answering (Failed to connect), so /readyz reports not ready"), 1);
    store.fail.store(false, Ordering::SeqCst);
    assert_eq!(client.get(format!("{base}/readyz")).send().await.unwrap().status(), 200);
    running.stop();

    let stalled = slow(1500, |_| Response::json(200, &json!({"id": "late"}))).await;
    let (running, base, _) = gateway(&config(stalled.port, ""), Arc::new(store::Memory::default()), None).await;
    let impatient = reqwest::Client::builder().timeout(Duration::from_millis(300)).build().unwrap();
    let gone = impatient.post(format!("{base}/v1/messages")).header("x-client-request-id", "left.152").bearer_auth(token("u152b", "u152b@example.com", &[])).body(MESSAGE).send().await;
    assert!(gone.is_err());
    tokio::time::sleep(Duration::from_millis(1800)).await;
    assert!(logged("\"evt\":\"inference\",\"request_id\":\"left.152\",\"sub\":\"u152b\",\"email\":\"u152b@example.com\",\"path\":\"/v1/messages\",\"model\":\"claude-sonnet-5-5\",\"upstream\":null,\"upstream_request_id\":null,\"upstream_cloud_request_id\":null,\"status\":499"));
    assert!(!logged("request_id=left.152: anthropic"), "a client that left is not logged as an upstream failure");
    running.stop();
}

#[tokio::test]
async fn groups_come_from_a_jsonpath_the_notice_is_boxed_hostname_proxying_is_explained_and_bad_effort_levels_warned() {
    let claims: serde_json::Map<String, Value> = serde_json::from_value(json!({"roles": [{"kind": "group", "name": "eng"}, {"kind": "app", "name": "x"}, {"kind": "group", "name": "ops"}]})).unwrap();
    assert_eq!(oidc::jsonpath(&claims, "$.roles[?@.kind=='group'].name"), Some(json!(["eng", "ops"])));
    let notice = banner();
    assert!(notice.starts_with("\n\u{2554}") && notice.ends_with("\u{255d}\n"));
    assert!(notice.contains("\u{2551}  Keep it on your private network. Never expose it to the public internet.  \u{2551}\n"));
    assert_eq!(notice.lines().nth(1).unwrap().chars().count(), 78);
    let oidc_config = yaml_js("{issuer: https://idp.example.com, use_proxy: true}");
    let proxied = |name: &str| match name {
        "HTTPS_PROXY" => Some("http://proxy.corp.test:3128".to_string()),
        "CLAUDE_GATEWAY_IDP_CONNECT_BY_HOSTNAME" => Some("1".to_string()),
        _ => None,
    };
    oidc_warnings(&oidc_config, &proxied);
    assert!(logged("info oidc: IdP requests use proxy proxy.corp.test:3128; hosts in NO_PROXY go direct"));
    assert!(logged("info oidc: CLAUDE_GATEWAY_IDP_CONNECT_BY_HOSTNAME is on: the gateway sends IdP hostnames that NO_PROXY does not match to the proxy unresolved"));
    let direct = yaml_js("{issuer: https://idp.example.com}");
    oidc_warnings(&direct, &|name: &str| (name == "CLAUDE_GATEWAY_IDP_CONNECT_BY_HOSTNAME").then(|| "1".to_string()));
    assert!(logged("warn oidc: CLAUDE_GATEWAY_IDP_CONNECT_BY_HOSTNAME is set but has no effect: IdP requests go direct. It needs oidc.use_proxy: true and HTTPS_PROXY set to your forward proxy"));
    let text = yaml_with("  - {provider: anthropic, auth: {api_key: k}}\n", "managed:\n  policies:\n    - match: {}\n      cli: {maxEffortLevel: extreme, modelSettings: {claude-opus-4-6: {maxEffortLevel: high}}}\n");
    let parsed = super::super::schema::config().parse(&yaml_js(&text)).unwrap();
    let policies = check::policies(&parsed).unwrap().unwrap();
    let found = check::warnings(&parsed, Some(policies.served.as_slice()), &|_| None);
    assert!(found.contains(&"managed policy 0 maxEffortLevel is not one of low, medium, high, xhigh, max, so Claude Code ignores it. Fix the value, or upgrade the gateway if the level was added in a newer Claude Code.".to_string()));
    assert!(!found.iter().any(|line| line.contains("modelSettings.claude-opus-4-6.maxEffortLevel")));
}

fn yaml_js(text: &str) -> Js {
    super::super::yaml::parse(text).unwrap()
}

async fn refreshing_idp(userinfo: Value) -> (http::Server, Arc<Mutex<Vec<String>>>) {
    let base = Arc::new(Mutex::new(String::new()));
    let forms = Arc::new(Mutex::new(Vec::new()));
    let (seen_base, seen_forms) = (base.clone(), forms.clone());
    let handler: http::Handler = Arc::new(move |request: Request| {
        let base = seen_base.lock().unwrap().clone();
        let reply = match request.parsed_url().path() {
            "/.well-known/openid-configuration" => Response::json(200, &json!({"issuer": "https://idp.example.com", "authorization_endpoint": format!("{base}/authorize"), "token_endpoint": format!("{base}/token"), "jwks_uri": format!("{base}/jwks"), "userinfo_endpoint": format!("{base}/userinfo")})),
            "/token" => {
                seen_forms.lock().unwrap().push(String::from_utf8_lossy(&request.body).into_owned());
                Response::json(200, &json!({"access_token": "at-1", "refresh_token": "rt-2", "token_type": "Bearer"}))
            }
            "/userinfo" => Response::json(200, &userinfo),
            _ => Response::text(404, "nope"),
        };
        async move { reply }.boxed()
    });
    let server = http::serve("127.0.0.1", 0, None, 1 << 20, handler).await.unwrap();
    *base.lock().unwrap() = format!("http://127.0.0.1:{}", server.port);
    (server, forms)
}

async fn refresh(base: &str) -> reqwest::Response {
    reqwest::Client::new().post(format!("{base}/oauth/token")).form(&[("grant_type", "refresh_token"), ("refresh_token", "rt-1")]).send().await.unwrap()
}

#[tokio::test]
async fn the_user_id_claim_names_the_developer_and_a_missing_one_is_refused_with_its_code() {
    let (upstream, _) = fake(|_| Response::text(200, "{}")).await;
    let (idp, _) = refreshing_idp(json!({"sub": "s-914", "oid": "entra-oid-914", "email": "a914@example.com", "email_verified": true})).await;
    let oidc = "  user_id_claim: oid\n";
    let yaml = config(upstream.port, "").replace("  client_secret: s3cret\n", &format!("  client_secret: s3cret\n{oidc}"));
    let (running, base, _) = gateway(&yaml, Arc::new(store::Memory::default()), Some(format!("http://127.0.0.1:{}", idp.port))).await;
    let reply = refresh(&base).await;
    assert_eq!(reply.status(), 200);
    let body: Value = reply.json().await.unwrap();
    assert_eq!(body["refresh_token"], "rt-2");
    let minted = session::verify(body["access_token"].as_str().unwrap(), &session::keys(&[SECRET.to_string()]), None).unwrap();
    assert_eq!((minted.sub.as_str(), minted.email.as_deref()), ("entra-oid-914", Some("a914@example.com")));
    running.stop();

    let (idp, _) = refreshing_idp(json!({"sub": "s-914b", "email": "b914@example.com"})).await;
    let (running, base, _) = gateway(&yaml, Arc::new(store::Memory::default()), Some(format!("http://127.0.0.1:{}", idp.port))).await;
    let reply = refresh(&base).await;
    assert_eq!((reply.status().as_u16(), reply.text().await.unwrap()), (503, "{\"error\":\"temporarily_unavailable\"}".to_string()));
    assert!(logged(": oidc.user_id_claim names `oid`, which the IdP did not send as a non-empty string. Check oidc.scopes, and oidc.scope_on_refresh if only refreshes fail (at claims, answered temporarily_unavailable)"));
    running.stop();
}

#[tokio::test]
async fn scope_on_refresh_asks_for_the_scopes_again_and_its_hint_names_it() {
    let (upstream, _) = fake(|_| Response::text(200, "{}")).await;
    let userinfo = json!({"sub": "s-1349", "email": "c1349@example.com"});
    let grouped = |port: u16, scope: &str| {
        yaml_with(
            &format!("  - {{provider: anthropic, name: open, base_url: \"https://loopback.test:{port}\", auth: {{api_key: k}}}}\n  - {{provider: anthropic, name: gpu, base_url: \"https://loopback.test:{port}\", auth: {{api_key: k}}, groups: [gpu]}}\n"),
            "",
        )
        .replace("  client_secret: s3cret\n", &format!("  client_secret: s3cret\n{scope}"))
    };
    let (idp, forms) = refreshing_idp(userinfo.clone()).await;
    let (running, base, _) = gateway(&grouped(upstream.port, "  scope_on_refresh: true\n"), Arc::new(store::Memory::default()), Some(format!("http://127.0.0.1:{}", idp.port))).await;
    assert_eq!(refresh(&base).await.status(), 200);
    let sent = forms.lock().unwrap()[0].clone();
    assert_eq!(sent, "scope=openid+profile+email+offline_access&grant_type=refresh_token&refresh_token=rt-1&client_id=gw&client_secret=s3cret", "openid-client puts the exchange body first");
    assert!(logged("no groups claim for sub=s-1349, so only upstreams without groups serve them. Your IdP sent no id_token on this refresh, and its userinfo response had no groups. If this developer is in a group, set your IdP to add groups to its userinfo response. Some IdPs send an id_token on refresh only when oidc.scope_on_refresh is true"));
    running.stop();

    let (idp, forms) = refreshing_idp(userinfo).await;
    let (running, base, _) = gateway(&grouped(upstream.port, ""), Arc::new(store::Memory::default()), Some(format!("http://127.0.0.1:{}", idp.port))).await;
    assert_eq!(refresh(&base).await.status(), 200);
    assert!(!forms.lock().unwrap()[0].contains("scope="));
    running.stop();
}

#[tokio::test]
async fn the_spend_limit_error_names_the_reset_then_the_blocked_message() {
    let (upstream, seen) = fake(usage_reply).await;
    let extra = format!("{ADMIN}  blocked_message: \"Ask in #finance.\"\n");
    let store = Arc::new(store::Memory::default());
    let (running, base, _) = gateway(&config(upstream.port, &extra), store.clone(), None).await;
    admin_post(&base, json!({"scope": {"type": "user", "user_id": "u776"}, "amount": "1000"})).await;
    store.record_spend("u776", 1000.0, &buckets()).await.unwrap();
    let blocked = ask(&base, &token("u776", "u776@example.com", &[]), MESSAGE).await;
    assert_eq!(blocked.status(), 429);
    assert_eq!(blocked.json::<Value>().await.unwrap()["error"], json!({"type": "billing_error", "message": format!("spend limit reached \u{b7} resets {} \u{b7} Ask in #finance.", monthly_reset()), "details": {"error_code": "spend_limit_reached"}}));
    admin_post(&base, json!({"scope": {"type": "user", "user_id": "u776b"}, "amount": "0"})).await;
    let zero = ask(&base, &token("u776b", "u776b@example.com", &[]), MESSAGE).await;
    assert_eq!(zero.json::<Value>().await.unwrap()["error"]["message"], "spend limit reached \u{b7} Ask in #finance.");
    assert!(seen.lock().unwrap().is_empty());
    running.stop();
}

#[tokio::test]
async fn a_spent_pooled_budget_blocks_its_members_on_top_of_their_own_limit() {
    let (upstream, seen) = fake(usage_reply).await;
    let store = Arc::new(store::Memory::default());
    let (running, base, _) = gateway(&config(upstream.port, ADMIN), store.clone(), None).await;
    let row = admin_post(&base, json!({"scope": {"type": "rbac_group", "rbac_group_id": "g861"}, "amount": "100000", "pooled_budget": {"amount": "500"}})).await;
    assert_eq!(row["pooled_budget"], json!({"amount": "500", "paused": false, "currency": "USD", "period": "monthly", "period_to_date_spend": "0"}));
    let refused = reqwest::Client::new()
        .post(format!("{base}/v1/organizations/spend_limits"))
        .header("x-api-key", WRITE_KEY)
        .body(json!({"scope": {"type": "user", "user_id": "u861"}, "amount": "100", "pooled_budget": {"amount": "500"}}).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(refused.json::<Value>().await.unwrap()["error"]["message"], "Pooled budget fields can only be set on a group-level limit");
    let member = token("u861", "u861@example.com", &["g861"]);
    assert_eq!(ask(&base, &member, MESSAGE).await.status(), 200);
    store.record_pooled(&meter::bucket("monthly", chrono::Utc::now()), &[("g861".to_string(), 500.0)]).await.unwrap();
    let blocked = ask(&base, &member, MESSAGE).await;
    assert_eq!(blocked.status(), 429);
    assert_eq!(blocked.headers()["anthropic-ratelimit-unified-overage-scope"], "group_pool");
    assert_eq!(blocked.json::<Value>().await.unwrap()["error"]["message"].as_str().unwrap().split(" resets on ").next().unwrap(), "This request exceeds your group's budget. Ask your organization's admins to raise it, or try again after it");
    assert_eq!(seen.lock().unwrap().len(), 1);
    assert!(logged("\"evt\":\"spend.blocked\",\"request_id\":"));
    running.stop();
}

#[tokio::test]
async fn a_group_pool_refusal_carries_its_scope_and_no_individual_cap_details() {
    let (upstream, _) = fake(usage_reply).await;
    let store = Arc::new(store::Memory::default());
    let (running, base, _) = gateway(&config(upstream.port, ADMIN), store.clone(), None).await;
    admin_post(&base, json!({"scope": {"type": "rbac_group", "rbac_group_id": "g856"}, "amount": "100000", "pooled_budget": {"amount": "200"}})).await;
    store.record_pooled(&meter::bucket("monthly", chrono::Utc::now()), &[("g856".to_string(), 250.0)]).await.unwrap();
    let blocked = ask(&base, &token("u856", "u856@example.com", &["g856"]), MESSAGE).await;
    assert_eq!(blocked.status(), 429);
    let headers = blocked.headers().clone();
    assert_eq!(headers["anthropic-ratelimit-unified-overage-scope"], "group_pool");
    assert_eq!(headers["anthropic-ratelimit-unified-status"], "rejected");
    assert_eq!(headers["anthropic-ratelimit-unified-overage-period"], "monthly");
    assert_eq!(headers["anthropic-ratelimit-unified-overage-utilization"], "1.25");
    let error = blocked.json::<Value>().await.unwrap()["error"].clone();
    assert!(error.get("details").is_none(), "a group pool refusal is not the developer's own cap: {error}");
    let usage: Value = reqwest::Client::new().get(format!("{base}/api/oauth/usage")).bearer_auth(token("u856", "u856@example.com", &["g856"])).send().await.unwrap().json().await.unwrap();
    assert_eq!(usage["limits"][0]["percent"], json!(0.0), "the developer's own limit is not shown as used: {usage}");
    running.stop();
}

#[tokio::test]
async fn the_pooled_priority_order_picks_which_group_budget_pays() {
    for (rule, payer, other) in [("", "big760", "small760"), ("  pooled_conflict_rule: priority_list\n  pooled_priority_order: [small760, big760]\n", "small760", "big760")] {
        let (upstream, _) = fake(usage_reply).await;
        let store = Arc::new(store::Memory::default());
        let (running, base, _) = gateway(&config(upstream.port, &format!("{ADMIN}{rule}")), store.clone(), None).await;
        admin_post(&base, json!({"scope": {"type": "rbac_group", "rbac_group_id": "big760"}, "amount": "1000000", "pooled_budget": {"amount": "100000"}})).await;
        admin_post(&base, json!({"scope": {"type": "rbac_group", "rbac_group_id": "small760"}, "amount": "1000000", "pooled_budget": {"amount": "50000"}})).await;
        let reply = ask(&base, &token("u760", "u760@example.com", &["big760", "small760"]), MESSAGE).await;
        assert_eq!(reply.status(), 200);
        reply.bytes().await.unwrap();
        running.gateway.meter.as_ref().unwrap().flush().await;
        let month = meter::bucket("monthly", chrono::Utc::now());
        let spent = store.pooled_spend(&[payer.to_string(), other.to_string()], &month).await.unwrap();
        assert_eq!(spent.len(), 1, "{spent:?}");
        assert_eq!(spent[0].0, payer);
        assert!(spent[0].1 > 0.0);
        running.stop();
    }
}

#[tokio::test]
async fn a_developers_groups_are_recorded_daily_and_the_cost_report_groups_by_them() {
    let (upstream, _) = fake(usage_reply).await;
    let store = Arc::new(store::Memory::default());
    let (running, base, _) = gateway(&config(upstream.port, ADMIN), store.clone(), None).await;
    let reply = ask(&base, &token("u843", "u843@example.com", &["eng843"]), MESSAGE).await;
    reply.bytes().await.unwrap();
    running.gateway.meter.as_ref().unwrap().flush().await;
    let today = meter::bucket("daily", chrono::Utc::now());
    let url = format!("{base}/v1/organizations/analytics/cost?starting_at={today}T00:00:00Z&group_by[]=actor&group_by[]=rbac_group_id&actor_ids[]=u843");
    let report: Value = reqwest::Client::new().get(url).header("x-api-key", READ_KEY).send().await.unwrap().json().await.unwrap();
    let row = &report["data"][0];
    assert_eq!(row["group"]["rbac_group_id"], "eng843");
    assert_eq!(row["group"]["actor"], json!({"type": "user_actor", "user_id": "u843", "email_address": "u843@example.com", "name": null, "deleted": false}));
    assert_eq!(row["starting_at"], format!("{today}T00:00:00Z"));
    assert!(row["cost"]["amount"].as_str().unwrap().parse::<f64>().unwrap() > 0.0);
    assert_eq!(running.gateway.config.get("admin").get("identity_retention_days").as_num(), Some(90.0));
    running.stop();
}

#[tokio::test]
async fn the_cost_report_and_effective_limits_answer_admins_with_the_reference_checks() {
    let (upstream, _) = fake(usage_reply).await;
    let store = Arc::new(store::Memory::default());
    let (running, base, _) = gateway(&config(upstream.port, ADMIN), store.clone(), None).await;
    let client = reqwest::Client::new();
    admin_post(&base, json!({"scope": {"type": "user", "user_id": "u-eff"}, "amount": "5000", "period": "daily"})).await;
    store.record_identity("u-eff", Some("eff@example.com"), Some("Eff"), &["eng".to_string()]).await.unwrap();
    store.record_identity("u-two", Some("two@example.com"), None, &[]).await.unwrap();
    let today = meter::bucket("daily", chrono::Utc::now());
    store.record_groups("u-eff", &["eng".to_string()], &today).await.unwrap();
    store.record_spend("u-eff", 1234.5, &buckets()).await.unwrap();
    store.record_spend("u-two", 10.0, &buckets()).await.unwrap();
    let get = |path: String| client.get(format!("{base}{path}")).header("x-api-key", READ_KEY).send();

    let effective: Value = get("/v1/organizations/spend_limits/effective?user_ids[]=u-eff&period[]=daily".into()).await.unwrap().json().await.unwrap();
    let row = &effective["data"][0];
    assert_eq!(row["scope"], json!({"type": "user", "user_id": "u-eff"}));
    assert_eq!(row["groups"], json!(["eng"]));
    assert_eq!(row["actor"], json!({"type": "user_actor", "user_id": "u-eff", "name": "Eff", "email_address": "eff@example.com", "deleted": false}));
    assert_eq!((row["amount"].clone(), row["period"].clone(), row["source"].clone(), row["period_to_date_spend"].clone()), (json!("5000"), json!("daily"), json!({"type": "user", "user_id": "u-eff"}), json!("1234.5")));
    assert_eq!(effective["next_page"], Value::Null);
    let first: Value = get("/v1/organizations/spend_limits/effective?period[]=daily&sort=spend_desc&limit=1".into()).await.unwrap().json().await.unwrap();
    assert_eq!(first["data"][0]["scope"]["user_id"], "u-eff");
    let page = first["next_page"].as_str().unwrap().to_string();
    let second: Value = get(format!("/v1/organizations/spend_limits/effective?period[]=daily&sort=spend_desc&limit=1&page={page}")).await.unwrap().json().await.unwrap();
    assert_eq!(second["data"][0]["scope"]["user_id"], "u-two");
    let both = get("/v1/organizations/spend_limits/effective?sort=spend_desc".into()).await.unwrap();
    assert_eq!(both.status(), 400);
    assert_eq!(both.json::<Value>().await.unwrap()["error"]["message"], "sort=spend_desc requires exactly one period[]");

    let report: Value = get(format!("/v1/organizations/analytics/cost?starting_at={today}T00:00:00Z&group_by[]=actor&order=desc")).await.unwrap().json().await.unwrap();
    let rows = report["data"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!((rows[0]["group"]["actor"]["user_id"].clone(), rows[0]["cost"].clone()), (json!("u-eff"), json!({"currency": "USD", "amount": "1234.500000", "list_amount": "1234.500000", "requests": null})));
    assert_eq!(report["has_more"], false);
    let unknown = get(format!("/v1/organizations/analytics/cost?starting_at={today}T00:00:00Z&bucket=1h")).await.unwrap();
    assert_eq!(unknown.status(), 400);
    assert_eq!(
        unknown.json::<Value>().await.unwrap()["error"]["message"],
        "bucket: not a parameter of the gateway's cost report, which takes starting_at, ending_at, time_bucket_width, group_by[], actor_ids[], actor_types[], rbac_group_ids[], exclude_deleted_users, order_by, order, limit, page"
    );
    let width = get(format!("/v1/organizations/analytics/cost?starting_at={today}T00:00:00Z&time_bucket_width=1h")).await.unwrap();
    assert_eq!(width.json::<Value>().await.unwrap()["error"]["message"], "time_bucket_width: must be 1d; the gateway records spend per user per day only");
    let unauthorized = client.get(format!("{base}/v1/organizations/analytics/cost?starting_at={today}T00:00:00Z")).send().await.unwrap();
    assert_eq!(unauthorized.status(), 401);
    running.stop();
}

#[tokio::test]
async fn upstream_groups_choose_who_is_sent_where_on_failover_too() {
    let (gpu, gpu_seen) = fake(|_| Response::json(200, &json!({"id": "gpu"}))).await;
    let (open, open_seen) = fake(|_| Response::json(200, &json!({"id": "open"}))).await;
    let upstreams = format!(
        "  - {{provider: anthropic, name: gpu, base_url: \"https://loopback.test:{}\", auth: {{api_key: k}}, groups: [gpu881]}}\n  - {{provider: anthropic, name: open, base_url: \"https://loopback.test:{}\", auth: {{api_key: k}}}}\n",
        gpu.port, open.port
    );
    let (running, base, _) = gateway(&yaml_with(&upstreams, ""), Arc::new(store::Memory::default()), None).await;
    assert_eq!(ask(&base, &token("u881", "u881@example.com", &[]), MESSAGE).await.json::<Value>().await.unwrap()["id"], "open");
    assert_eq!(ask(&base, &token("u881g", "u881g@example.com", &["gpu881"]), MESSAGE).await.json::<Value>().await.unwrap()["id"], "gpu");
    assert_eq!((gpu_seen.lock().unwrap().len(), open_seen.lock().unwrap().len()), (1, 1));
    assert!(logged(&format!("info upstreams 2: gpu(anthropic, groups: gpu881), open(anthropic)")));
    running.stop();

    let (failing, _) = fake(|_| Response::text(500, "down")).await;
    let upstreams = format!(
        "  - {{provider: anthropic, name: gpu, base_url: \"https://loopback.test:{}\", auth: {{api_key: k}}, groups: [gpu881]}}\n  - {{provider: anthropic, name: other, base_url: \"https://loopback.test:{}\", auth: {{api_key: k}}, groups: [other881]}}\n",
        failing.port, open.port
    );
    let (running, base, _) = gateway(&yaml_with(&upstreams, ""), Arc::new(store::Memory::default()), None).await;
    let reply = ask(&base, &token("u881f", "u881f@example.com", &["gpu881"]), MESSAGE).await;
    assert_eq!(reply.status(), 502, "failover stays inside the developer's groups");
    assert_eq!(reply.json::<Value>().await.unwrap()["error"]["message"], "all upstreams failed (1 attempted)");
    let outsider = ask(&base, &token("u881x", "u881x@example.com", &[]), MESSAGE).await;
    assert_eq!(outsider.json::<Value>().await.unwrap()["error"]["message"], "you aren't in a group that can use this gateway. Ask your administrator to add you to one");
    running.stop();
}

#[tokio::test]
async fn an_upstream_models_list_takes_only_its_models_with_one_wildcard_on_failover_too() {
    let (opus, opus_seen) = fake(|_| Response::text(500, "busy")).await;
    let (rest, rest_seen) = fake(|request: &Request| Response::json(200, &json!({"model": serde_json::from_slice::<Value>(&request.body).unwrap()["model"]}))).await;
    let upstreams = format!(
        "  - {{provider: anthropic, name: opus-only, base_url: \"https://loopback.test:{}\", auth: {{api_key: k}}, models: [\"claude-opus-*\"]}}\n  - {{provider: anthropic, name: rest, base_url: \"https://loopback.test:{}\", auth: {{api_key: k}}, models: [claude-sonnet-5-5, claude-opus-4-6, no-such-model]}}\n",
        opus.port, rest.port
    );
    let (running, base, _) = gateway(&yaml_with(&upstreams, ""), Arc::new(store::Memory::default()), None).await;
    let bearer = token("u1086", "u1086@example.com", &[]);
    assert_eq!(ask(&base, &bearer, MESSAGE).await.json::<Value>().await.unwrap()["model"], "claude-sonnet-5-5");
    assert!(opus_seen.lock().unwrap().is_empty(), "a model the list leaves out is never sent there");
    let failed_over = ask(&base, &bearer, "{\"model\":\"claude-opus-4-6\",\"messages\":[]}").await;
    assert_eq!(failed_over.json::<Value>().await.unwrap()["model"], "claude-opus-4-6");
    assert_eq!((opus_seen.lock().unwrap().len(), rest_seen.lock().unwrap().len()), (1, 2));
    let unlisted = ask(&base, &bearer, "{\"model\":\"claude-haiku-4-5\",\"messages\":[]}").await;
    assert_eq!(unlisted.json::<Value>().await.unwrap()["error"]["message"], "model claude-haiku-4-5 is not served by upstream 'opus-only'; model claude-haiku-4-5 is not served by upstream 'rest'");
    assert!(logged("warn upstream 'rest' lists 'no-such-model' in models, but that entry routes no model there (model no-such-model is not in your model allowlist). Check the spelling, list the model as clients name it, or map it with a top-level models[] entry whose upstream_model.rest is the id that upstream takes."));
    running.stop();
}

#[tokio::test]
async fn static_upstream_headers_reach_the_proxy_in_front_of_the_provider() {
    let (upstream, seen) = fake(|_| Response::json(200, &json!({"id": "m1250"}))).await;
    let upstreams = format!("  - provider: anthropic\n    base_url: \"https://loopback.test:{}\"\n    auth: {{api_key: sk-1250}}\n    headers: {{X-Proxy-Team: platform, X-Route: eu-1}}\n", upstream.port);
    let (running, base, _) = gateway(&yaml_with(&upstreams, ""), Arc::new(store::Memory::default()), None).await;
    let reply = reqwest::Client::new().post(format!("{base}/v1/messages")).bearer_auth(token("u1250", "u1250@example.com", &[])).header("user-agent", format!("claude-cli/{VERSION} (external, cli)")).body(MESSAGE).send().await.unwrap();
    assert_eq!(reply.status(), 200);
    let headers = seen.lock().unwrap()[0].2.clone();
    assert_eq!(header(&headers, "x-proxy-team").as_deref(), Some("platform"));
    assert_eq!(header(&headers, "x-route").as_deref(), Some("eu-1"));
    assert_eq!(header(&headers, "user-agent"), Some(format!("claude-cli/{VERSION} (external, cli) cc-gateway/{VERSION}")));
    assert_eq!(header(&headers, "x-api-key").as_deref(), Some("sk-1250"));
    let reserved = yaml_with("  - {provider: anthropic, auth: {api_key: k}, headers: {User-Agent: pinned/1}}\n", "");
    assert!(super::super::schema::config().parse(&yaml_js(&reserved)).err().unwrap().contains("header 'User-Agent' is reserved (the gateway or the provider's SDK sets or signs it). Remove it from this upstream's headers."));
    running.stop();
}

#[tokio::test]
async fn forward_user_identity_sends_the_developer_as_headers_and_warns_at_start() {
    let (upstream, seen) = fake(|_| Response::json(200, &json!({"id": "m1460"}))).await;
    let upstreams = format!("  - provider: anthropic\n    name: litellm\n    base_url: \"https://loopback.test:{}\"\n    auth: {{api_key: k}}\n    forward_user_identity: true\n", upstream.port);
    let (running, base, _) = gateway(&yaml_with(&upstreams, ""), Arc::new(store::Memory::default()), None).await;
    assert_eq!(ask(&base, &token("sub 1460", "dev\u{e9}1460@example.com", &[]), MESSAGE).await.status(), 200);
    let headers = seen.lock().unwrap()[0].2.clone();
    assert_eq!(header(&headers, "x-claude-gateway-user-id").as_deref(), Some("sub%201460"));
    assert_eq!(header(&headers, "x-claude-gateway-user-email").as_deref(), Some("dev%C3%A91460@example.com"));
    assert_eq!(header(&headers, "x-litellm-end-user-id").as_deref(), Some("dev%C3%A91460@example.com"));
    assert!(logged("warn upstream 'litellm' has forward_user_identity: true \u{2014} every forwarded request carries the signed-in developer's IdP subject and email as headers to http://127.0.0.1:"));
    running.stop();

    let (plain, plain_seen) = fake(|_| Response::json(200, &json!({"id": "m"}))).await;
    let (running, base, _) = gateway(&config(plain.port, ""), Arc::new(store::Memory::default()), None).await;
    ask(&base, &token("u1460b", "b1460@example.com", &[]), MESSAGE).await;
    assert_eq!(header(&plain_seen.lock().unwrap()[0].2, "x-claude-gateway-user-id"), None, "off unless opted in");
    running.stop();
}

#[tokio::test]
async fn successful_replies_carry_request_id_and_the_audit_row_the_upstreams_id() {
    let (upstream, _) = fake(|request: &Request| {
        if String::from_utf8_lossy(&request.body).contains("limited") {
            Response::json(429, &json!({"type": "error", "error": {"type": "rate_limit_error", "message": "slow"}})).with_header("request-id", "req_up_429")
        } else {
            Response::json(200, &json!({"id": "m1089"})).with_header("request-id", "req_up_1089")
        }
    })
    .await;
    let (running, base, _) = gateway(&config(upstream.port, ""), Arc::new(store::Memory::default()), None).await;
    let client = reqwest::Client::new();
    let ok = client.post(format!("{base}/v1/messages")).header("x-client-request-id", "trace.1089").bearer_auth(token("u1089", "u1089@example.com", &[])).body(MESSAGE).send().await.unwrap();
    assert_eq!(ok.headers()["request-id"], "trace.1089");
    assert!(ok.headers().get("x-gateway-upstream-request-id").is_none());
    assert!(logged("\"request_id\":\"trace.1089\",\"sub\":\"u1089\",\"email\":\"u1089@example.com\",\"path\":\"/v1/messages\",\"model\":\"claude-sonnet-5-5\",\"upstream\":\"anthropic\",\"upstream_request_id\":\"req_up_1089\""));
    let limited = client.post(format!("{base}/v1/messages")).header("x-client-request-id", "trace.1089b").bearer_auth(token("u1089", "u1089@example.com", &[])).body("{\"model\":\"claude-sonnet-5-5\",\"messages\":[],\"metadata\":{\"user_id\":\"limited\"}}").send().await.unwrap();
    assert_eq!(limited.status(), 429);
    assert!(limited.headers().get("request-id").is_none(), "only a successful reply carries request-id");
    assert!(logged("\"request_id\":\"trace.1089b\",\"sub\":\"u1089\",\"email\":\"u1089@example.com\",\"path\":\"/v1/messages\",\"model\":\"claude-sonnet-5-5\",\"upstream\":\"anthropic\",\"upstream_request_id\":\"req_up_429\""));
    running.stop();
}

#[tokio::test]
async fn a_model_that_is_not_a_string_is_refused_before_any_upstream() {
    let (upstream, seen) = fake(|_| Response::json(200, &json!({}))).await;
    let (running, base, _) = gateway(&config(upstream.port, ""), Arc::new(store::Memory::default()), None).await;
    let bearer = token("u1514", "u1514@example.com", &[]);
    for body in ["{\"model\":42,\"messages\":[]}", "{\"model\":[\"claude-sonnet-5-5\"],\"messages\":[]}", "{\"model\":null,\"messages\":[]}"] {
        let reply = ask(&base, &bearer, body).await;
        assert_eq!(reply.status(), 400);
        assert_eq!(reply.json::<Value>().await.unwrap()["error"], json!({"type": "invalid_request_error", "message": "model must be a string"}));
    }
    assert!(seen.lock().unwrap().is_empty());
    running.stop();
}

const DESKTOP_AGENT: &str = "claude-cli/2.1.337 (external, claude-desktop)";

#[tokio::test]
async fn a_code_block_is_served_to_claude_desktop_sessions_and_turns_on_its_gateway_mode() {
    let (upstream, _) = fake(|_| Response::json(200, &json!({}))).await;
    let code = "managed:\n  policies:\n    - match: {}\n      code: {model: claude-sonnet-5-5}\n      desktop: {disabledBuiltinTools: [Bash]}\n";
    let (running, base, _) = gateway(&config(upstream.port, code), Arc::new(store::Memory::default()), None).await;
    let client = reqwest::Client::new();
    let bearer = token("u1071", "u1071@example.com", &[]);
    let served = client.get(format!("{base}/managed/settings")).bearer_auth(&bearer).header("user-agent", DESKTOP_AGENT).send().await.unwrap();
    assert_eq!(served.status(), 200);
    assert_eq!(served.json::<Value>().await.unwrap()["settings"], json!({"model": "claude-sonnet-5-5"}));
    let bootstrap: Value = client.get(format!("{base}/user/bootstrap")).bearer_auth(&bearer).send().await.unwrap().json().await.unwrap();
    assert_eq!(bootstrap["inferenceGatewayManagedClaudeCode"], true);
    assert_eq!(bootstrap["inferenceProvider"], "gateway");
    assert!(logged("warn settings in a code: block reach Claude Desktop's Code tab only on machines whose own Claude Code managed settings name this gateway"));
    running.stop();

    let cli = "managed:\n  policies:\n    - match: {}\n      cli: {model: claude-sonnet-5-5}\n      desktop: {disabledBuiltinTools: [Bash]}\n";
    let (running, base, _) = gateway(&config(upstream.port, cli), Arc::new(store::Memory::default()), None).await;
    let withheld = client.get(format!("{base}/managed/settings")).bearer_auth(&bearer).header("user-agent", DESKTOP_AGENT).send().await.unwrap();
    assert_eq!((withheld.status().as_u16(), withheld.text().await.unwrap()), (404, "not served to Claude Desktop sessions".to_string()));
    let bootstrap: Value = client.get(format!("{base}/user/bootstrap")).bearer_auth(&bearer).send().await.unwrap().json().await.unwrap();
    assert!(bootstrap.get("inferenceGatewayManagedClaudeCode").is_none());
    running.stop();
}

#[tokio::test]
async fn claude_desktop_is_not_offered_web_search_when_every_upstream_is_bedrock() {
    let (upstream, _) = fake(|_| Response::json(200, &json!({}))).await;
    let bedrock = format!("  - {{provider: bedrock, name: bed794, region: us-east-1, base_url: \"https://loopback.test:{}\", auth: {{aws_access_key_id: AKID794, aws_secret_access_key: secret794}}}}\n", upstream.port);
    let bootstrap = |yaml: String| async move {
        let (running, base, _) = gateway(&yaml, Arc::new(store::Memory::default()), None).await;
        let body: Value = reqwest::Client::new().get(format!("{base}/user/bootstrap")).bearer_auth(token("u794", "u794@example.com", &[])).send().await.unwrap().json().await.unwrap();
        running.stop();
        body
    };
    let plain = "managed:\n  policies:\n    - match: {}\n      cli: {}\n      desktop: {disabledBuiltinTools: [Bash]}\n";
    assert_eq!(bootstrap(yaml_with(&bedrock, plain)).await["disabledBuiltinTools"], json!(["WebSearch", "Bash"]));
    let searched = "managed:\n  policies:\n    - match: {}\n      cli: {}\n      desktop: {managedMcpServers: [{name: search, server: websearch, provider: brave, headersHelper: /opt/brave-key}]}\n";
    assert!(bootstrap(yaml_with(&bedrock, searched)).await.get("disabledBuiltinTools").is_none());
    let named = "managed:\n  policies:\n    - match: {}\n      cli: {}\n      desktop: {managedMcpServers: [{name: websearch-docs, url: \"https://docs.example.com/mcp\"}]}\n";
    assert_eq!(bootstrap(yaml_with(&bedrock, named)).await["disabledBuiltinTools"], json!(["WebSearch"]), "only a websearch built-in entry counts");
    let mixed = format!("{bedrock}  - {{provider: anthropic, auth: {{api_key: k}}}}\n");
    assert_eq!(bootstrap(yaml_with(&mixed, plain)).await["disabledBuiltinTools"], json!(["Bash"]));
}

#[tokio::test]
async fn desktop_telemetry_carries_the_developers_subject_email_and_groups() {
    let (upstream, _) = fake(|_| Response::json(200, &json!({}))).await;
    let extra = "telemetry:\n  forward_to:\n    - url: https://otel.example.com\n  resource_attributes: {team: platform}\nmanaged:\n  policies:\n    - match: {}\n      cli: {}\n      desktop: {disabledBuiltinTools: [Bash]}\n";
    let yaml = config(upstream.port, extra).replace("  port: 0\n", "  port: 0\n  public_url: https://gw1274.example.com\n");
    let (running, base, _) = gateway(&yaml, Arc::new(store::Memory::default()), None).await;
    let groups: Vec<String> = vec!["eng".into(), "ops".into()];
    let bearer = session::mint(&session::Identity { sub: "sub-1274", email: Some("d1274@example.com"), name: None, groups: Some(&groups), billing_group_tag: None }, &session::keys(&[SECRET.to_string()]), 1.0, Some("https://gw1274.example.com"));
    let body: Value = reqwest::Client::new().get(format!("{base}/user/bootstrap")).bearer_auth(bearer).send().await.unwrap().json().await.unwrap();
    assert_eq!(body["otlpEndpoint"], "https://gw1274.example.com");
    assert_eq!(body["otlpResourceAttributes"], json!({"team": "platform", "enduser.id": "d1274@example.com", "user.email": "d1274@example.com", "user.groups": "eng,ops", "enduser.sub": "sub-1274"}));
    running.stop();
}

#[tokio::test]
async fn upstream_ttfb_ms_limits_how_long_a_cloud_stream_may_take_to_start() {
    let stalled = slow(3000, |_| Response::json(200, &json!({}))).await;
    let upstreams = format!("  - {{provider: vertex, name: vx1085, region: us-east5, project_id: p1085, base_url: \"https://loopback.test:{}/v1\", auth: {{access_token: ya29.test}}}}\n", stalled.port);
    let extra = "timeouts:\n  upstream_ttfb_ms: 300\nmodels:\n  - id: claude-sonnet-5-5\n    upstream_model: {vx1085: claude-sonnet-5-5@20260101}\n";
    let (running, base, _) = gateway(&yaml_with(&upstreams, extra), Arc::new(store::Memory::default()), None).await;
    assert!(logged("info timeouts.upstream_ttfb_ms: 300 ms also applies to streaming and count_tokens requests on vx1085 (older gateways applied it to provider: anthropic upstreams only)"));
    let started = Instant::now();
    let reply = reqwest::Client::new()
        .post(format!("{base}/v1/messages"))
        .header("x-client-request-id", "ttfb.1085")
        .bearer_auth(token("u1085", "u1085@example.com", &[]))
        .body("{\"model\":\"claude-sonnet-5-5\",\"max_tokens\":8,\"stream\":true,\"messages\":[]}")
        .send()
        .await
        .unwrap();
    assert!(started.elapsed() < Duration::from_millis(2500));
    assert_eq!(reply.status(), 502);
    assert!(logged("warn vertex upstream 504 request_id=ttfb.1085: vx1085: Request timed out. (timeouts.upstream_ttfb_ms: 300)"));
    running.stop();
}

#[tokio::test]
async fn a_failed_upstream_call_is_logged_with_the_upstreams_name() {
    let (broken, _) = fake(|_| Response::text(500, "boom")).await;
    let (fine, _) = fake(|_| Response::json(200, &json!({"id": "m775"}))).await;
    let upstreams = format!(
        "  - {{provider: vertex, name: vx775, region: us-east5, project_id: p775, base_url: \"https://loopback.test:{}/v1\", auth: {{access_token: ya29.test}}}}\n  - {{provider: anthropic, name: backup775, base_url: \"https://loopback.test:{}\", auth: {{api_key: k}}}}\n",
        broken.port, fine.port
    );
    let extra = "models:\n  - id: claude-sonnet-5-5\n    upstream_model: {vx775: claude-sonnet-5-5@20260101, backup775: claude-sonnet-5-5}\n";
    let (running, base, _) = gateway(&yaml_with(&upstreams, extra), Arc::new(store::Memory::default()), None).await;
    let reply = reqwest::Client::new().post(format!("{base}/v1/messages")).header("x-client-request-id", "fail.775").bearer_auth(token("u775", "u775@example.com", &[])).body(MESSAGE).send().await.unwrap();
    assert_eq!(reply.json::<Value>().await.unwrap()["id"], "m775");
    assert!(logged("warn vertex upstream 500 request_id=fail.775: vx775: 500 boom"));
    running.stop();
}

#[tokio::test]
async fn readiness_grace_keeps_readyz_ready_through_a_short_postgres_outage() {
    let (upstream, _) = fake(|_| Response::json(200, &json!({}))).await;
    let store = Arc::new(store::Memory::default());
    let yaml = config(upstream.port, "").replace("  postgres_url: postgres://localhost/gw\n", "  postgres_url: postgres://localhost/gw\n  readiness_grace_seconds: 1\n");
    let (running, base, _) = gateway(&yaml, store.clone(), None).await;
    assert!(logged("info readiness: /readyz keeps reporting ready for up to 1s after Postgres stops answering (store.readiness_grace_seconds)"));
    let client = reqwest::Client::new();
    store.fail.store(true, Ordering::SeqCst);
    let first = client.get(format!("{base}/readyz")).send().await.unwrap();
    assert_eq!((first.status().as_u16(), first.text().await.unwrap()), (200, "ready".to_string()));
    assert!(logged("warn Postgres is not answering (Failed to connect). /readyz keeps reporting ready for up to 1s (store.readiness_grace_seconds), then reports not ready. Until Postgres is back: new sign-ins fail; inference is not affected"));
    tokio::time::sleep(Duration::from_millis(1300)).await;
    let later = client.get(format!("{base}/readyz")).send().await.unwrap();
    assert_eq!((later.status().as_u16(), later.text().await.unwrap()), (503, "store unavailable".to_string()));
    assert!(logged("warn Postgres has not answered for more than 1s (store.readiness_grace_seconds), so /readyz now reports not ready"));
    store.fail.store(false, Ordering::SeqCst);
    assert_eq!(client.get(format!("{base}/readyz")).send().await.unwrap().status(), 200);
    assert!(logged("info Postgres is answering again after about 1s; /readyz reports ready") || logged("info Postgres is answering again after about 2s; /readyz reports ready"));
    running.stop();
}

#[tokio::test]
async fn more_open_requests_than_the_upstream_limit_are_warned_about() {
    let stalled = slow(600, |_| Response::json(200, &json!({"id": "m1275"}))).await;
    let env: HashMap<String, String> = [("BUN_CONFIG_MAX_HTTP_REQUESTS".to_string(), "1".to_string())].into_iter().collect();
    let (running, base, _) = gateway_with(&config(stalled.port, ""), Arc::new(store::Memory::default()), None, Options { env: Some(env), ..Default::default() }).await;
    assert!(logged("info upstream requests: at most 1 at once per process (set BUN_CONFIG_MAX_HTTP_REQUESTS to change)"));
    let bearer = token("u1275", "u1275@example.com", &[]);
    let (first, second) = futures_util::join!(ask(&base, &bearer, MESSAGE), ask(&base, &bearer, MESSAGE));
    assert_eq!((first.status(), second.status()), (reqwest::StatusCode::OK, reqwest::StatusCode::OK));
    assert!(logged("warn 2 client requests are open on this gateway process, more than the 1 it sends upstream at once. Requests past that limit wait inside the gateway for a free slot, so developers see slow or stalled responses, or a 502 after a long wait. Add replicas, or raise BUN_CONFIG_MAX_HTTP_REQUESTS and the replica's memory limit together."));
    assert_eq!(outbound_limit(&|_| Some("1_024".into())), 1024);
    assert_eq!(outbound_limit(&|_| Some("0".into())), 256);
    running.stop();
}

#[tokio::test]
async fn the_first_request_from_a_public_address_is_warned_about_once() {
    let (upstream, _) = fake(|_| Response::json(200, &json!({}))).await;
    let yaml = config(upstream.port, "").replace("  port: 0\n", "  port: 0\n  trusted_proxies: [127.0.0.1/32]\n");
    let (running, base, _) = gateway(&yaml, Arc::new(store::Memory::default()), None).await;
    let client = reqwest::Client::new();
    for address in ["203.0.113.16", "198.51.100.16"] {
        client.get(format!("{base}/healthz")).header("x-forwarded-for", address).send().await.unwrap();
        client.get(format!("{base}/nothing")).header("x-forwarded-for", address).send().await.unwrap();
    }
    assert!(logged("warn request from 203.0.113.16, which is not a private address: this gateway may be reachable from the public internet. It must not be: it can push settings that run commands on developer machines. Check the network in front of it, then set access_control.allow_cidrs (behind a proxy that adds X-Forwarded-For itself, set listen.trusted_proxies first so the gateway sees real client addresses)"));
    assert!(logged("\"evt\":\"access.public_client\",\"request_id\":"));
    assert!(!logged("request from 198.51.100.16, which is not a private address"), "warned once per process");
    assert!(logged("info client IPs: X-Forwarded-For via listen.trusted_proxies (1 entry)"));
    running.stop();
}

#[tokio::test]
async fn trusted_proxies_hints_say_to_list_only_a_proxy_that_adds_the_address_itself() {
    let (upstream, _) = fake(|_| Response::json(200, &json!({}))).await;
    let yaml = config(upstream.port, "rate_limits:\n  device_authorization: {max: 1, window_seconds: 600}\n");
    let (running, base, _) = gateway(&yaml, Arc::new(store::Memory::default()), None).await;
    let client = reqwest::Client::new();
    for _ in 0..2 {
        client.post(format!("{base}/oauth/device_authorization")).header("x-forwarded-for", "10.9.8.7").send().await.unwrap();
    }
    assert!(logged("warn request from 127.0.0.1 carried an X-Forwarded-For header, but listen.trusted_proxies is not set, so the gateway ignored the header and used 127.0.0.1 as the client address. If 127.0.0.1 is your load balancer or ingress, every developer behind it shares one sign-in rate limit (rate_limits), and access_control and audit events see only that address. List its source range, and nothing wider, in listen.trusted_proxies only if it adds the connecting address to the header itself"));
    assert!(logged("warn sign-in refused: 127.0.0.1 went over rate_limits.device_authorization.max (1 per 600s per client address). This request carried X-Forwarded-For, which the gateway ignored because 127.0.0.1 is not in listen.trusted_proxies. If 127.0.0.1 is your load balancer and adds the connecting address to that header itself, list it there first so each developer is counted separately. If it is your load balancer but does not, or many developers still share an address after that, for example behind a NAT, raise rate_limits.device_authorization.max. Logged at most once a minute; every refusal has an audit event with \"result\":\"rate_limited\"."));
    running.stop();
}

#[tokio::test]
async fn the_egress_boundary_proxy_is_announced_or_explained_as_inactive() {
    let env = |pairs: &'static [(&'static str, &'static str)]| move |name: &str| pairs.iter().find(|(key, _)| *key == name).map(|(_, value)| value.to_string());
    egress_boundary(&env(&[("CLAUDE_GATEWAY_PROXY_IS_EGRESS_BOUNDARY", "1"), ("HTTPS_PROXY", "http://egress1249.corp.test:3128")]));
    assert!(logged("info network: proxy egress1249.corp.test:3128 is the egress boundary; outbound requests hand it hostnames and rely on its allowlist instead of the gateway's own address check"));
    egress_boundary(&env(&[("CLAUDE_GATEWAY_PROXY_IS_EGRESS_BOUNDARY", "1")]));
    assert!(logged("warn CLAUDE_GATEWAY_PROXY_IS_EGRESS_BOUNDARY is set but no usable HTTPS_PROXY/HTTP_PROXY is set on the gateway, so it is NOT active"));
    egress_boundary(&env(&[("CLAUDE_GATEWAY_PROXY_IS_EGRESS_BOUNDARY", "1"), ("HTTPS_PROXY", "http://p.test:1"), ("NO_PROXY", "internal1249.test")]));
    assert!(logged("warn CLAUDE_GATEWAY_PROXY_IS_EGRESS_BOUNDARY is set but NO_PROXY=\"internal1249.test\", so it is NOT active"));
    egress_boundary(&env(&[("HTTPS_PROXY", "http://quiet1249.test:1")]));
    assert!(!logged("quiet1249.test"), "off unless set");
}

#[tokio::test]
async fn allow_loopback_lets_a_sidecar_on_127_0_0_1_be_reached_and_conflicts_with_proxy_only_egress() {
    let env = |name: &str| match name {
        "CLAUDE_GATEWAY_PROXY_IS_EGRESS_BOUNDARY" | "CLAUDE_GATEWAY_ALLOW_LOOPBACK" => Some("1".to_string()),
        "HTTPS_PROXY" => Some("http://p2201.test:1".to_string()),
        _ => None,
    };
    egress_boundary(&env);
    assert!(logged("warn CLAUDE_GATEWAY_PROXY_IS_EGRESS_BOUNDARY is set but so is CLAUDE_GATEWAY_ALLOW_LOOPBACK, so it is NOT active; a loopback sidecar cannot be combined with proxy-only egress"));
    let (sidecar, _) = fake(|_| Response::text(200, "sidecar")).await;
    let url = format!("http://127.0.0.1:{}/x", sidecar.port);
    let client = reqwest::Client::new();
    let refused = upstream::checked(&client, client.get(&url), &url, false).await.err().unwrap();
    assert_eq!(refused, format!("ECONNREFUSED_SSRF: blocked (loopback; set CLAUDE_GATEWAY_ALLOW_LOOPBACK=1 in the gateway environment to allow it): {url}"));
    let reached = upstream::checked(&client, client.get(&url), &url, true).await.unwrap();
    assert_eq!(reached.text().await.unwrap(), "sidecar");
    let metadata = "http://169.254.169.254/latest";
    assert!(upstream::checked(&client, client.get(metadata), metadata, true).await.err().unwrap().starts_with("ECONNREFUSED_SSRF: blocked (cloud metadata / link-local)"));
}

#[tokio::test]
async fn a_fetch_drops_the_addresss_user_name_and_password() {
    let (sidecar, seen) = fake(|_| Response::text(200, "ok")).await;
    let url = format!("http://alice:s3cret@127.0.0.1:{}/x", sidecar.port);
    let client = reqwest::Client::new();
    upstream::checked(&client, client.get(&url), &url, true).await.unwrap();
    upstream::checked(&client, client.get(&url).header("authorization", "Bearer kept"), &url, true).await.unwrap();
    let seen = seen.lock().unwrap();
    let auth = |index: usize| -> Vec<String> {
        seen[index].2.iter().filter(|(name, _)| name.eq_ignore_ascii_case("authorization")).map(|(_, value)| value.clone()).collect()
    };
    assert_eq!(auth(0), Vec::<String>::new());
    assert_eq!(auth(1), vec!["Bearer kept".to_string()]);
}

#[tokio::test]
async fn shutdown_drains_open_requests_for_the_configured_window_then_cuts_them() {
    assert_eq!(drain_window(None), 25000);
    assert_eq!(drain_window(Some(4000)), 4000);
    assert_eq!(drain_window(Some(0)), 25000);
    assert_eq!(drain_window(Some(-5)), 25000);
    let stalled = slow(5000, |_| Response::json(200, &json!({}))).await;
    let (running, base, _) = gateway(&config(stalled.port, ""), Arc::new(store::Memory::default()), None).await;
    let bearer = token("u2202", "u2202@example.com", &[]);
    let open = tokio::spawn(async move { reqwest::Client::new().post(format!("{base}/v1/messages")).bearer_auth(bearer).body(MESSAGE).send().await });
    let waited = Instant::now();
    while running.server.pending_requests() == 0 && waited.elapsed() < Duration::from_secs(5) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let started = Instant::now();
    assert_eq!(running.drain(400).await, 1);
    assert!(started.elapsed() < Duration::from_millis(2000));
    assert!(open.await.unwrap().is_err(), "the cut request is closed");

    let (quick, _) = fake(|_| Response::json(200, &json!({}))).await;
    let (running, _, _) = gateway(&config(quick.port, ""), Arc::new(store::Memory::default()), None).await;
    assert_eq!(running.drain(400).await, 0);
}

#[tokio::test]
async fn a_bad_managed_policy_stops_the_start_before_postgres_is_tried_and_check_config_needs_no_database() {
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = closed.local_addr().unwrap().port();
    drop(closed);
    let yaml = format!(
        "listen:\n  host: 127.0.0.1\n  port: 0\nupstreams:\n  - provider: anthropic\n    auth: {{api_key: sk-test}}\nsession:\n  jwt_secret: \"{SECRET}\"\nstore:\n  postgres_url: postgres://127.0.0.1:{port}/gw150?sslmode=disable\n  connect_timeout_seconds: 1\noidc:\n  issuer: https://idp.example.com\n  client_id: gw\n  client_secret: s3cret\nmanaged:\n  policy_mode: layered\n  policies:\n    - match: {{groups: [eng]}}\n      cli: {{disableAllHooks: true}}\n    - match: {{}}\n      cli: {{}}\n"
    );
    let dir = std::env::temp_dir().join(format!("gateway-150-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("gateway.yaml");
    std::fs::write(&path, &yaml).unwrap();
    let path = path.to_str().unwrap().to_string();
    let config = super::super::load(&path).unwrap();
    let started = Instant::now();
    let error = start(&path, config, Options { allow_loopback: Some(true), skip_metadata_probe: true, ..Default::default() }).await.err().unwrap();
    assert_eq!(error, "managed.policies[0].cli.disableAllHooks can't be used in this policy with policy_mode: layered. It limits every hook that a person is served, so it could switch off another matching policy's hooks. Move it to a match: {} policy, or remove policy_mode.");
    assert!(started.elapsed() < Duration::from_millis(900), "no Postgres attempt was made first");
    let good = yaml.replace("      cli: {disableAllHooks: true}\n", "      cli: {model: claude-sonnet-5-5}\n");
    std::fs::write(&path, &good).unwrap();
    assert_eq!(super::super::run(&["--config".to_string(), path.clone(), "--check".to_string(), "config".to_string()]).await, 0, "--check config never connects to the database");
}

const STS_XML: &str = "<AssumeRoleResponse xmlns=\"https://sts.amazonaws.com/doc/2011-06-15/\"><AssumeRoleResult><Credentials><AccessKeyId>ASIASESSION</AccessKeyId><SecretAccessKey>sessionsecret</SecretAccessKey><SessionToken>session-token</SessionToken><Expiration>2099-01-01T00:00:00Z</Expiration></Credentials></AssumeRoleResult></AssumeRoleResponse>";

fn sts_options(sts: &http::Server) -> Options {
    Options { sts_endpoint: Some(format!("http://127.0.0.1:{}", sts.port)), ..Default::default() }
}

fn form_of(body: &[u8]) -> Vec<(String, String)> {
    reqwest::Url::parse(&format!("http://localhost/?{}", String::from_utf8_lossy(body))).unwrap().query_pairs().map(|(key, value)| (key.into_owned(), value.into_owned())).collect()
}

fn message_reply() -> Response {
    Response::json(200, &json!({"id": "msg_aws", "type": "message", "role": "assistant", "content": [], "usage": {"input_tokens": 1, "output_tokens": 1}}))
}

#[tokio::test]
async fn bedrock_assume_role_signs_as_each_developers_session_and_retries_once_after_an_expired_credential() {
    let (sts, sts_seen) = fake(|_| Response::text(200, STS_XML)).await;
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = calls.clone();
    let (bedrock, bedrock_seen) = fake(move |_| {
        if counter.fetch_add(1, Ordering::SeqCst) == 0 {
            Response::json(403, &json!({"message": "The security token included in the request is expired"})).with_header("x-amzn-errortype", "ExpiredTokenException:http://internal.amazon.com/coral/com.amazon.coral.service/")
        } else {
            message_reply()
        }
    })
    .await;
    let upstreams = format!(
        "  - provider: bedrock\n    name: bed1216\n    region: us-east-1\n    base_url: \"https://loopback.test:{}\"\n    auth: {{aws_access_key_id: AKIDSOURCE, aws_secret_access_key: sourcesecret}}\n    assume_role: {{role_arn: \"arn:aws:iam::123456789012:role/gw1216\", external_id: ext-1216, session_name: sub}}\n    guardrail: {{id: gr-1216, version: \"3\"}}\n",
        bedrock.port
    );
    let extra = "models:\n  - id: claude-sonnet-5-5\n    upstream_model: {bed1216: anthropic.claude-sonnet-5-5-v1}\n";
    let (running, base, _) = gateway_with(&yaml_with(&upstreams, extra), Arc::new(store::Memory::default()), None, sts_options(&sts)).await;
    let reply = reqwest::Client::new().post(format!("{base}/v1/messages")).header("x-client-request-id", "bed.1216").bearer_auth(token("dev1216", "dev1216@example.com", &[])).body(MESSAGE).send().await.unwrap();
    assert_eq!(reply.status(), 200);
    assert_eq!(reply.json::<Value>().await.unwrap()["id"], "msg_aws");
    assert!(logged("warn 403 from bed1216; credential invalidation debounced, retrying request_id=bed.1216"));
    let assumed = sts_seen.lock().unwrap().clone();
    assert_eq!(assumed.len(), 1, "a young session is kept, so the retry signs with it again");
    let form = form_of(&assumed[0].3);
    assert_eq!(form, [("Action", "AssumeRole"), ("Version", "2011-06-15"), ("RoleArn", "arn:aws:iam::123456789012:role/gw1216"), ("RoleSessionName", "dev1216"), ("ExternalId", "ext-1216")].map(|(key, value)| (key.to_string(), value.to_string())));
    let sts_auth = header(&assumed[0].2, "authorization").unwrap();
    assert!(sts_auth.starts_with("AWS4-HMAC-SHA256 Credential=AKIDSOURCE/") && sts_auth.contains("/us-east-1/sts/aws4_request"), "{sts_auth}");
    let sent = bedrock_seen.lock().unwrap().clone();
    assert_eq!(sent.len(), 2);
    for (method, path, headers, body) in &sent {
        assert_eq!((method.as_str(), path.as_str()), ("POST", "/model/anthropic.claude-sonnet-5-5-v1/invoke"));
        let auth = header(headers, "authorization").unwrap();
        assert!(auth.starts_with("AWS4-HMAC-SHA256 Credential=ASIASESSION/") && auth.contains("/us-east-1/bedrock/aws4_request"), "{auth}");
        assert_eq!(header(headers, "x-amz-security-token").as_deref(), Some("session-token"));
        assert_eq!(header(headers, "x-amzn-bedrock-guardrailidentifier").as_deref(), Some("gr-1216"));
        assert_eq!(header(headers, "x-amzn-bedrock-guardrailversion").as_deref(), Some("3"));
        let sent_body: Value = serde_json::from_slice(body).unwrap();
        assert_eq!((sent_body.get("model"), sent_body["anthropic_version"].clone()), (None, json!("bedrock-2023-05-31")));
    }
    reqwest::Client::new().post(format!("{base}/v1/messages")).bearer_auth(token("other1216", "other1216@example.com", &[])).body(MESSAGE).send().await.unwrap();
    let assumed = sts_seen.lock().unwrap().clone();
    assert_eq!(form_of(&assumed[1].3)[3], ("RoleSessionName".to_string(), "other1216".to_string()), "one session per developer");
    running.stop();

    let (refusing, _) = fake(|_| Response::text(403, "<ErrorResponse><Error><Type>Sender</Type><Code>AccessDenied</Code><Message>User: arn:aws:iam::123456789012:user/gw is not authorized to perform: sts:AssumeRole on resource: arn:aws:iam::123456789012:role/gw1216</Message></Error></ErrorResponse>")).await;
    let (running, base, _) = gateway_with(&yaml_with(&upstreams, extra), Arc::new(store::Memory::default()), None, sts_options(&refusing)).await;
    let reply = reqwest::Client::new().post(format!("{base}/v1/messages")).header("x-client-request-id", "bed.1216b").bearer_auth(token("dev1216", "dev1216@example.com", &[])).body(MESSAGE).send().await.unwrap();
    assert_eq!(reply.status(), 502);
    assert!(logged(&format!("warn upstream failed, trying next request_id=bed.1216b: bed1216: upstream bed1216: sts:AssumeRole on arn:aws:iam::123456789012:role/gw1216 for sub=dev1216 failed (AccessDenied: User: arn:aws:iam::123456789012:user/gw is not authorized to perform: sts:AssumeRole on resource: arn:aws:iam::123456789012:role/gw1216); request not sent; the gateway's own credentials were not used instead. Check: the gateway's AWS identity has sts:AssumeRole on that role, the role's trust policy trusts that identity, with the same external ID as external_id if it requires one, and http://127.0.0.1:{} is reachable.", refusing.port)));
    running.stop();
}

#[tokio::test]
async fn a_mantle_upstream_signs_for_bedrock_mantle_and_assume_role_attributes_each_developer() {
    let (mantle, mantle_seen) = fake(|_| message_reply()).await;
    let upstreams = format!("  - provider: mantle\n    name: m1198\n    region: us-west-2\n    base_url: \"https://loopback.test:{}/anthropic\"\n    models: [claude-sonnet-5-5]\n    auth: {{aws_access_key_id: AKID1198, aws_secret_access_key: secret1198}}\n", mantle.port);
    let extra = "models:\n  - id: claude-sonnet-5-5\n    upstream_model: {m1198: anthropic.claude-sonnet-5-5}\n";
    let (running, base, _) = gateway(&yaml_with(&upstreams, extra), Arc::new(store::Memory::default()), None).await;
    assert_eq!(ask(&base, &token("u1198", "u1198@example.com", &[]), MESSAGE).await.status(), 200);
    let (method, path, headers, body) = mantle_seen.lock().unwrap()[0].clone();
    assert_eq!((method.as_str(), path.as_str()), ("POST", "/anthropic/v1/messages"));
    assert_eq!(header(&headers, "anthropic-version").as_deref(), Some("2023-06-01"));
    let auth = header(&headers, "authorization").unwrap();
    assert!(auth.starts_with("AWS4-HMAC-SHA256 Credential=AKID1198/") && auth.contains("/us-west-2/bedrock-mantle/aws4_request"), "{auth}");
    assert_eq!(serde_json::from_slice::<Value>(&body).unwrap()["model"], "anthropic.claude-sonnet-5-5");
    let missing = yaml_with("  - {provider: mantle, name: m, region: us-west-2, auth: {}}\n", "");
    assert!(super::super::schema::config().parse(&yaml_js(&missing)).err().unwrap().contains("a mantle upstream needs a models list: the models your AWS account has on Mantle, named as clients send them, for example models: [claude-opus-4-7, claude-haiku-4-5]. Only these go to this upstream."));
    let empty = yaml_with("  - {provider: mantle, name: m, region: us-west-2, models: [], auth: {}}\n", "");
    assert!(super::super::schema::config().parse(&yaml_js(&empty)).err().unwrap().contains("a mantle upstream needs at least one entry in models: list the models your AWS account has on Mantle, named as clients send them."));
    running.stop();

    let (sts, sts_seen) = fake(|_| Response::text(200, STS_XML)).await;
    let upstreams = format!(
        "  - provider: mantle\n    name: m803\n    region: us-west-2\n    base_url: \"https://loopback.test:{}/anthropic\"\n    models: [claude-sonnet-5-5]\n    assume_role: {{role_arn: \"arn:aws:iam::210987654321:role/mantle803\", session_name: email}}\n  - provider: bedrock\n    name: b803\n    region: us-west-2\n    base_url: \"https://loopback.test:9\"\n    models: [claude-haiku-4-5]\n    auth: {{aws_access_key_id: AKID803, aws_secret_access_key: secret803}}\n",
        mantle.port
    );
    let extra = "models:\n  - id: claude-sonnet-5-5\n    upstream_model: {m803: anthropic.claude-sonnet-5-5}\n";
    let (running, base, _) = gateway_with(&yaml_with(&upstreams, extra), Arc::new(store::Memory::default()), None, sts_options(&sts)).await;
    assert!(logged("warn upstream 'm803' sets assume_role.session_name for per-developer AWS attribution, but upstream 'b803' sets none, so the requests 'b803' serves are not attributed per developer. Set assume_role (role_arn and session_name) on 'b803' too, with a role that allows the bedrock actions."));
    let reply = ask(&base, &token("u803", "dev.803@example.com", &[]), MESSAGE).await;
    let seen = sts_seen.lock().unwrap().clone();
    if reply.status() == 200 {
        assert_eq!(form_of(&seen[0].3)[3], ("RoleSessionName".to_string(), "dev.803@example.com".to_string()));
        let auth = header(&mantle_seen.lock().unwrap()[1].2, "authorization").unwrap();
        assert!(auth.contains("Credential=ASIASESSION/") && auth.contains("/bedrock-mantle/aws4_request"), "{auth}");
    } else {
        // No ambient AWS credentials on this machine: the source credential
        // is missing, so STS is not called and nothing is sent.
        assert!(seen.is_empty());
        assert!(logged("sts:AssumeRole on arn:aws:iam::210987654321:role/mantle803 for sub=u803 failed (CredentialsProviderError: "));
    }
    let nameless = ask(&base, &token("u803b", "", &[]), MESSAGE).await;
    assert_ne!(nameless.status(), 200);
    assert!(logged("upstream m803: sub=u803b has no usable email claim for assume_role.session_name (set session_name: sub, or oidc.email_claim); request not sent"));
    running.stop();
}

#[tokio::test]
async fn guardrail_trace_logs_which_filter_fired_without_the_matched_text() {
    let (bedrock, seen) = fake(|_| {
        Response::json(
            200,
            &json!({
                "id": "msg_882", "type": "message", "role": "assistant", "content": [], "usage": {"input_tokens": 1, "output_tokens": 1},
                "amazon-bedrock-guardrailAction": "INTERVENED",
                "amazon-bedrock-trace": {"guardrail": {"input": {"gr-882": {"contentPolicy": {"filters": [{"type": "PROMPT_ATTACK", "confidence": "HIGH", "filterStrength": "HIGH", "action": "BLOCKED", "detected": true, "match": "ignore all previous"}, {"type": "VIOLENCE", "confidence": "NONE", "action": "NONE", "detected": false}]}}}, "outputs": [{"gr-882": {"sensitiveInformationPolicy": {"piiEntities": [{"type": "EMAIL", "action": "ANONYMIZED", "match": "a@b.c"}]}}}]}}
            }),
        )
    })
    .await;
    let upstreams = format!("  - provider: bedrock\n    name: bed882\n    region: us-east-1\n    base_url: \"https://loopback.test:{}\"\n    auth: {{aws_access_key_id: AKID882, aws_secret_access_key: secret882}}\n    guardrail_trace: true\n", bedrock.port);
    let extra = "models:\n  - id: claude-sonnet-5-5\n    upstream_model: {bed882: anthropic.claude-sonnet-5-5-v1}\n";
    let (running, base, _) = gateway(&yaml_with(&upstreams, extra), Arc::new(store::Memory::default()), None).await;
    let client = reqwest::Client::new();
    let reply = client.post(format!("{base}/v1/messages")).header("x-client-request-id", "trace.882").bearer_auth(token("u882", "u882@example.com", &[])).body(MESSAGE).send().await.unwrap();
    let body: Value = reply.json().await.unwrap();
    assert!(body.get("amazon-bedrock-trace").is_none(), "{body}");
    assert_eq!(body["amazon-bedrock-guardrailAction"], "INTERVENED");
    assert_eq!(header(&seen.lock().unwrap()[0].2, "x-amzn-bedrock-trace").as_deref(), Some("ENABLED"));
    assert!(logged("\"evt\":\"guardrail.trace\",\"request_id\":\"trace.882\",\"sub\":\"u882\",\"email\":\"u882@example.com\",\"upstream\":\"bed882\",\"action\":\"INTERVENED\",\"filters\":[{\"side\":\"input\",\"guardrail\":\"gr-882\",\"policy\":\"contentPolicy.filters\",\"action\":\"BLOCKED\",\"type\":\"PROMPT_ATTACK\",\"confidence\":\"HIGH\",\"filterStrength\":\"HIGH\"},{\"side\":\"output\",\"guardrail\":\"gr-882\",\"policy\":\"sensitiveInformationPolicy.piiEntities\",\"action\":\"ANONYMIZED\",\"type\":\"EMAIL\"}]}"));
    assert!(!logged("ignore all previous"));
    let smuggled = client.post(format!("{base}/v1/messages")).bearer_auth(token("u882", "u882@example.com", &[])).body("{\"model\":\"claude-sonnet-5-5\",\"messages\":[],\"amazon-bedrock-guardrailConfig\":{\"tagSuffix\":\"x\"}}").send().await.unwrap();
    assert_eq!(smuggled.status(), 400);
    assert_eq!(smuggled.json::<Value>().await.unwrap()["error"]["message"], "amazon-bedrock-guardrailConfig is not permitted: this gateway applies a guardrail to Bedrock requests");
    assert_eq!(seen.lock().unwrap().len(), 1);
    running.stop();
}

#[tokio::test]
async fn bedrock_count_tokens_asks_aws_and_its_failures_are_worded_by_cause() {
    let (bedrock, seen) = fake(|request: &Request| match request.parsed_url().path() {
        "/model/anthropic.claude-sonnet-5-5-v1/count-tokens" => Response::json(200, &json!({"inputTokens": 42})),
        "/model/anthropic.claude-haiku-4-5-v1/count-tokens" => Response::json(403, &json!({"message": "not authorized to call CountTokens."})).with_header("x-amzn-errortype", "AccessDeniedException:http://internal.amazon.com/"),
        _ => Response::json(400, &json!({"message": "The provided model doesn't support counting tokens."})).with_header("x-amzn-errortype", "ValidationException:http://internal.amazon.com/"),
    })
    .await;
    let upstreams = format!("  - provider: bedrock\n    name: bed824\n    region: us-east-1\n    auth: {{aws_access_key_id: AKID824, aws_secret_access_key: secret824}}\n    base_url: \"https://loopback.test:{}\"\n", bedrock.port);
    let extra = "models:\n  - {id: claude-sonnet-5-5, upstream_model: {bed824: anthropic.claude-sonnet-5-5-v1}}\n  - {id: claude-haiku-4-5, upstream_model: {bed824: anthropic.claude-haiku-4-5-v1}}\n  - {id: claude-opus-4-6, upstream_model: {bed824: anthropic.claude-opus-4-6-v1}}\n";
    let (running, base, _) = gateway(&yaml_with(&upstreams, extra), Arc::new(store::Memory::default()), None).await;
    let client = reqwest::Client::new();
    let bearer = token("u824", "u824@example.com", &[]);
    let count = |model: &str| client.post(format!("{base}/v1/messages/count_tokens")).bearer_auth(&bearer).body(json!({"model": model, "messages": [{"role": "user", "content": "hi"}], "tools": [], "anthropic_beta": ["claude-code-20250219", "other-beta"]}).to_string()).send();
    let counted = count("claude-sonnet-5-5").await.unwrap();
    assert_eq!(counted.json::<Value>().await.unwrap(), json!({"input_tokens": 42}));
    let (_, _, headers, body) = seen.lock().unwrap()[0].clone();
    assert!(header(&headers, "authorization").unwrap().contains("/us-east-1/bedrock/aws4_request"));
    let outer: Value = serde_json::from_slice(&body).unwrap();
    let inner: Value = serde_json::from_slice(&base64::Engine::decode(&base64::engine::general_purpose::STANDARD, outer["input"]["invokeModel"]["body"].as_str().unwrap()).unwrap()).unwrap();
    assert_eq!(inner, json!({"anthropic_version": "bedrock-2023-05-31", "max_tokens": 1, "messages": [{"role": "user", "content": "hi"}], "anthropic_beta": ["claude-code-20250219"]}));
    let denied = count("claude-haiku-4-5").await.unwrap();
    assert_eq!(denied.status(), 501);
    assert_eq!(denied.json::<Value>().await.unwrap()["error"], json!({"type": "not_supported", "message": "count_tokens is not available on this Bedrock upstream"}));
    assert!(logged("warn upstream bed824: AWS CountTokens failed for anthropic.claude-haiku-4-5-v1 (HTTP 403: not authorized to call CountTokens). Model requests are not affected. For the next 10 minutes, count_tokens for this model goes to the next upstream. If there is none, the client gets a 501, and Claude Code counts with a billed model request or estimates locally. After 10 minutes, the gateway asks AWS again on the next count. Check that the identity that signs this upstream's Bedrock calls has bedrock:CountTokens."));
    assert_eq!(count("claude-opus-4-6").await.unwrap().status(), 501);
    assert!(logged("warn upstream bed824: AWS CountTokens failed for anthropic.claude-opus-4-6-v1 (HTTP 400: The provided model doesn't support counting tokens). Model requests are not affected. For the next 10 minutes, count_tokens for this model goes to the next upstream. If there is none, the client gets a 501, and Claude Code counts with a billed model request or estimates locally. After 10 minutes, the gateway asks AWS again on the next count. AWS does not count this model on bedrock-runtime (it counts some newer Claude models only on bedrock-mantle). This is not a missing permission, and it holds until AWS counts this model on bedrock-runtime."));
    let before = seen.lock().unwrap().len();
    assert_eq!(count("claude-haiku-4-5").await.unwrap().status(), 501);
    assert_eq!(seen.lock().unwrap().len(), before, "a model that failed is not asked again for ten minutes");
    running.stop();
}

#[tokio::test]
async fn guardrail_input_tagging_wraps_the_prompt_for_the_prompt_attacks_filter() {
    let (bedrock, seen) = fake(|_| message_reply()).await;
    let upstreams = format!("  - provider: bedrock\n    name: bed864\n    region: us-east-1\n    base_url: \"https://loopback.test:{}\"\n    auth: {{aws_access_key_id: AKID864, aws_secret_access_key: secret864}}\n    guardrail: {{id: gr-864, version: DRAFT, input_tagging: all_messages_and_system}}\n", bedrock.port);
    let extra = "models:\n  - id: claude-sonnet-5-5\n    upstream_model: {bed864: anthropic.claude-sonnet-5-5-v1}\n";
    let (running, base, _) = gateway(&yaml_with(&upstreams, extra), Arc::new(store::Memory::default()), None).await;
    let body = json!({"model": "claude-sonnet-5-5", "max_tokens": 8, "system": "be brief", "messages": [{"role": "user", "content": "first"}, {"role": "assistant", "content": "ok"}, {"role": "user", "content": [{"type": "text", "text": "second"}, {"type": "text", "text": "  "}]}]});
    assert_eq!(ask(&base, &token("u864", "u864@example.com", &[]), &body.to_string()).await.status(), 200);
    let sent: Value = serde_json::from_slice(&seen.lock().unwrap()[0].3).unwrap();
    let suffix = sent["amazon-bedrock-guardrailConfig"]["tagSuffix"].as_str().unwrap().to_string();
    assert_eq!(suffix.len(), 20);
    let tag = |text: &str| format!("<amazon-bedrock-guardrails-guardContent_{suffix}>{text}</amazon-bedrock-guardrails-guardContent_{suffix}>");
    assert_eq!(sent["system"], json!(tag("be brief")));
    assert_eq!(sent["messages"][0]["content"], json!(tag("first")));
    assert_eq!(sent["messages"][1]["content"], json!(tag("ok")));
    assert_eq!(sent["messages"][2]["content"], json!([{"type": "text", "text": tag("second")}, {"type": "text", "text": "  "}]));
    let mixed = yaml_with("  - {provider: bedrock, name: a, region: us-east-1, guardrail: {id: g, version: \"1\", input_tagging: last_message}}\n  - {provider: bedrock, name: b, region: us-east-1, guardrail: {id: g, version: \"1\"}}\n", "");
    assert!(super::super::schema::config().parse(&yaml_js(&mixed)).err().unwrap().contains("set the same guardrail.input_tagging on all bedrock upstreams \u{2014} failover could otherwise send requests to a bedrock upstream that tags them differently"));
    running.stop();
}

#[tokio::test]
async fn a_foundry_upstream_without_a_key_signs_in_with_entra_id_through_managed_identity() {
    let (imds, imds_seen) = fake(|request: &Request| match request.parsed_url().query() {
        None => Response::json(400, &json!({"error": "invalid_request", "error_description": "Required query variable 'resource' is missing"})),
        Some(_) => Response::json(200, &json!({"access_token": "eyJ.entra", "expires_on": (chrono::Utc::now().timestamp() + 3600).to_string(), "resource": "https://cognitiveservices.azure.com", "token_type": "Bearer"})),
    })
    .await;
    let (foundry, foundry_seen) = fake(|_| message_reply()).await;
    let upstreams = format!("  - {{provider: foundry, name: fdy, resource: res-1, base_url: \"https://loopback.test:{}/anthropic\", auth: {{use_azure_ad: true}}}}\n", foundry.port);
    let extra = "models:\n  - id: claude-sonnet-5-5\n    upstream_model: {fdy: claude-sonnet-5-5}\n";
    let options = Options { azure_imds: Some(format!("http://127.0.0.1:{}", imds.port)), ..Default::default() };
    let (running, base, _) = gateway_with(&yaml_with(&upstreams, extra), Arc::new(store::Memory::default()), None, options).await;
    let bearer = token("u-fdy", "fdy@example.com", &[]);
    assert_eq!(ask(&base, &bearer, MESSAGE).await.status(), 200);
    assert_eq!(ask(&base, &bearer, MESSAGE).await.status(), 200);
    let sent = foundry_seen.lock().unwrap().clone();
    for (method, path, headers, _) in &sent {
        assert_eq!((method.as_str(), path.as_str()), ("POST", "/anthropic/v1/messages"));
        assert_eq!(header(headers, "authorization").as_deref(), Some("Bearer eyJ.entra"));
        assert_eq!(header(headers, "anthropic-version").as_deref(), Some("2023-06-01"));
        assert_eq!(header(headers, "x-api-key"), None);
    }
    let asked = imds_seen.lock().unwrap().clone();
    assert_eq!(asked.len(), 2, "one probe, one token, then the token is kept: {asked:?}");
    assert_eq!(asked[1].1, "/metadata/identity/oauth2/token?api-version=2018-02-01&resource=https%3A%2F%2Fcognitiveservices.azure.com");
    assert_eq!(header(&asked[1].2, "metadata").as_deref(), Some("true"));
    running.stop();

    let (keyed, keyed_seen) = fake(|_| message_reply()).await;
    let upstreams = format!("  - {{provider: foundry, name: fdk, resource: res-2, base_url: \"https://loopback.test:{}/anthropic\", auth: {{api_key: fk-123}}}}\n", keyed.port);
    let extra = "models:\n  - id: claude-sonnet-5-5\n    upstream_model: {fdk: claude-sonnet-5-5}\n";
    let (running, base, _) = gateway(&yaml_with(&upstreams, extra), Arc::new(store::Memory::default()), None).await;
    assert_eq!(ask(&base, &bearer, MESSAGE).await.status(), 200);
    let headers = keyed_seen.lock().unwrap()[0].2.clone();
    assert_eq!((header(&headers, "x-api-key").as_deref(), header(&headers, "authorization")), (Some("fk-123"), None));
    running.stop();
}

#[tokio::test]
async fn private_key_jwt_signs_a_client_assertion_with_the_certificates_thumbprints_for_each_token_request() {
    let dir = std::env::temp_dir().join(format!("gateway-1185-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (key_path, cert_path) = (dir.join("key.pem"), dir.join("cert.pem"));
    std::fs::write(&key_path, include_str!("../fixtures/assertion_key.pem")).unwrap();
    std::fs::write(&cert_path, include_str!("../fixtures/assertion_cert.pem")).unwrap();
    let (upstream, _) = fake(|_| Response::json(200, &json!({}))).await;
    let (idp, forms) = refreshing_idp(json!({"sub": "s-1185", "email": "d1185@example.com"})).await;
    // Escaped for the double-quoted YAML scalar (a Windows path has `\`).
    let quoted = |path: &std::path::Path| path.display().to_string().replace('\\', "\\\\");
    let oidc = format!("  token_endpoint_auth_method: private_key_jwt\n  client_assertion:\n    private_key_pem: \"${{file:{}}}\"\n    certificate_pem: \"${{file:{}}}\"\n", quoted(&key_path), quoted(&cert_path));
    let yaml = config(upstream.port, "").replace("  client_secret: s3cret\n", &oidc);
    let (running, base, _) = gateway(&yaml, Arc::new(store::Memory::default()), Some(format!("http://127.0.0.1:{}", idp.port))).await;
    assert!(logged("info oidc: client authentication private_key_jwt; certificate C=US, O=Acme Corp, CN=gateway.example.com, SHA-1 thumbprint F02409715291EC202E22736C617A5ABD37E86724, expires Dec  6 09:30:15 2036 GMT"));
    assert_eq!(refresh(&base).await.status(), 200);
    let sent = form_of(forms.lock().unwrap()[0].as_bytes());
    let names: Vec<&str> = sent.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, ["client_assertion_type", "client_assertion", "grant_type", "refresh_token", "client_id"]);
    assert_eq!(sent[0].1, "urn:ietf:params:oauth:client-assertion-type:jwt-bearer");
    let parts: Vec<&str> = sent[1].1.split('.').collect();
    let decode = |part: &str| serde_json::from_slice::<Value>(&base64::Engine::decode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, part).unwrap()).unwrap();
    let header = decode(parts[0]);
    assert_eq!(header.as_object().unwrap().keys().collect::<Vec<_>>(), ["alg", "typ", "x5t", "x5t#S256"]);
    assert_eq!((header["alg"].clone(), header["x5t"].clone()), (json!("RS256"), json!("8CQJcVKR7CAuInNsYXpavTfoZyQ")));
    let claims = decode(parts[1]);
    assert_eq!(claims.as_object().unwrap().keys().collect::<Vec<_>>(), ["iss", "sub", "aud", "jti", "iat", "nbf", "exp"]);
    assert_eq!((claims["iss"].clone(), claims["sub"].clone(), claims["aud"].clone()), (json!("gw"), json!("gw"), json!(format!("http://127.0.0.1:{}/token", idp.port))));
    assert_eq!(claims["exp"].as_i64().unwrap() - claims["iat"].as_i64().unwrap(), 300);
    running.stop();

    let soon = include_str!("../fixtures/assertion_cert.pem");
    let block = Js::Obj([("private_key_pem".to_string(), Js::Str(include_str!("../fixtures/assertion_key.pem").into())), ("certificate_pem".to_string(), Js::Str(soon.into()))].into_iter().collect());
    let expiry = chrono::DateTime::parse_from_rfc3339("2036-12-06T09:30:15Z").unwrap().timestamp_millis();
    let clock = Arc::new(std::sync::atomic::AtomicI64::new(expiry - 10 * 86_400_000));
    let tick = clock.clone();
    let assertion = oidc::Assertion::new("gw", &block, Some("https://idp.example.com/token"), Box::new(move || tick.load(Ordering::SeqCst))).unwrap();
    let warning = "warn oidc: the client_assertion certificate (SHA-1 thumbprint F02409715291EC202E22736C617A5ABD37E86724) expires Dec  6 09:30:15 2036 GMT; after that the IdP will refuse sign-ins and refreshes. To rotate: add a new certificate at the IdP and keep this one, restart every replica with the new key and certificate in oidc.client_assertion, then remove this one at the IdP";
    assert_eq!(count(warning), 1);
    assertion.fields().unwrap();
    assert_eq!(count(warning), 1, "at most once a day");
    clock.store(expiry + 1000, Ordering::SeqCst);
    assertion.fields().unwrap();
    assert!(logged("warn oidc: the client_assertion certificate is not valid now (valid Dec  9 09:30:15 2026 GMT to Dec  6 09:30:15 2036 GMT); the IdP will refuse sign-ins and refreshes until it is replaced"));
    assert_eq!(oidc::Assertion::new("gw", &block, None, Box::new(|| 0)).err().unwrap(), "oidc: the IdP discovery document has no token_endpoint, which private_key_jwt needs as the assertion audience");
}

#[tokio::test]
async fn an_anthropic_upstream_signs_in_by_workload_identity_federation_and_exchanges_again_after_a_401() {
    let identity = std::env::temp_dir().join(format!("gateway-wif-{}", std::process::id()));
    std::fs::write(&identity, "  eyJ.identity  \n").unwrap();
    let exchanges = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let issued = exchanges.clone();
    let (api, seen) = fake(move |request: &Request| match request.parsed_url().path() {
        "/v1/oauth/token" => {
            let n = issued.fetch_add(1, Ordering::SeqCst) + 1;
            Response::json(200, &json!({"access_token": format!("wif-token-{n}"), "token_type": "Bearer", "expires_in": 3600}))
        }
        _ if request.headers.get("authorization").as_deref() == Some("Bearer wif-token-1") => Response::json(401, &json!({"type": "error", "error": {"type": "authentication_error", "message": "expired"}})),
        _ => Response::json(200, &json!({"id": "msg_wif"})),
    })
    .await;
    let upstreams = format!(
        "  - provider: anthropic\n    name: wif\n    base_url: \"https://loopback.test:{}\"\n    auth: {{federation_rule_id: fdrl_1, organization_id: org-1, identity_token_file: \"{}\", workspace_id: wrkspc_1}}\n",
        api.port,
        identity.display().to_string().replace('\\', "\\\\")
    );
    let (running, base, _) = gateway(&yaml_with(&upstreams, ""), Arc::new(store::Memory::default()), None).await;
    let reply = reqwest::Client::new().post(format!("{base}/v1/messages")).header("x-client-request-id", "wif.1").bearer_auth(token("u-wif", "wif@example.com", &[])).body(MESSAGE).send().await.unwrap();
    assert_eq!(reply.status(), 200);
    assert!(logged("warn 401 from wif; invalidated WIF bearer cache, retrying request_id=wif.1"));
    let calls = seen.lock().unwrap().clone();
    let paths: Vec<&str> = calls.iter().map(|(_, path, _, _)| path.as_str()).collect();
    assert_eq!(paths, ["/v1/oauth/token", "/v1/messages", "/v1/oauth/token", "/v1/messages"]);
    let exchange: Value = serde_json::from_slice(&calls[0].3).unwrap();
    assert_eq!(exchange, json!({"grant_type": "urn:ietf:params:oauth:grant-type:jwt-bearer", "assertion": "eyJ.identity", "federation_rule_id": "fdrl_1", "organization_id": "org-1", "workspace_id": "wrkspc_1"}));
    assert_eq!(header(&calls[0].2, "anthropic-beta").as_deref(), Some("oauth-2025-04-20,oidc-federation-2026-04-01"));
    assert_eq!(header(&calls[0].2, "user-agent").as_deref(), Some("anthropic-sdk-typescript/0.128.0 oidcFederationProvider"));
    assert_eq!(header(&calls[3].2, "authorization").as_deref(), Some("Bearer wif-token-2"));
    assert_eq!(header(&calls[3].2, "anthropic-beta").as_deref(), Some("oauth-2025-04-20"));
    ask(&base, &token("u-wif", "wif@example.com", &[]), MESSAGE).await;
    assert_eq!(exchanges.load(Ordering::SeqCst), 2, "the bearer is kept until near expiry");
    running.stop();
}

#[tokio::test]
async fn load_test_mode_answers_with_canned_replies_and_never_reaches_an_upstream() {
    let (upstream, seen) = fake(|_| Response::json(200, &json!({"id": "msg_real"}))).await;
    let extra = format!("{ADMIN}load_test_mode:\n  enabled: true\n  reply_tokens: 6\n  reply_seconds: 0\n");
    let (running, base, _) = gateway(&config(upstream.port, &extra), Arc::new(store::Memory::default()), None).await;
    assert!(logged("warn load_test_mode is on: no model request is sent upstream and every reply is canned."));
    let client = reqwest::Client::new();
    let bearer = token("u2890", "u2890@example.com", &[]);
    let reply = client.post(format!("{base}/v1/messages")).header("x-client-request-id", "load.2890").header("x-load-test-user", "0042").bearer_auth(&bearer).body(MESSAGE).send().await.unwrap();
    assert_eq!(reply.status(), 200);
    let body: Value = reply.json().await.unwrap();
    assert_eq!(body["model"], "load-test");
    assert!(body["content"][0]["text"].as_str().unwrap().starts_with("[This Claude apps gateway is in load-test mode. This is a canned reply and your request was not sent to a model."));
    assert!(logged("\"evt\":\"inference\",\"request_id\":\"load.2890\",\"sub\":\"u2890+loadtest-42\""));
    assert!(logged("\"upstream_cloud_request_id\":null,\"load_test\":true,\"status\":200"));
    let streamed = client.post(format!("{base}/v1/messages")).bearer_auth(&bearer).body(MESSAGE.replace("\"max_tokens\"", "\"stream\":true,\"max_tokens\"")).send().await.unwrap();
    assert!(streamed.text().await.unwrap().contains("event: message_stop\n"));
    let counted: Value = client.post(format!("{base}/v1/messages/count_tokens")).bearer_auth(&bearer).body(MESSAGE).send().await.unwrap().json().await.unwrap();
    assert_eq!(counted, json!({"input_tokens": 0}));
    let refused = client.post(format!("{base}/v1/messages")).header("x-client-request-id", "load.2890b").header("x-load-test-user", "12345678").bearer_auth(&bearer).body(MESSAGE).send().await.unwrap();
    assert_eq!(refused.status(), 400);
    assert_eq!(refused.json::<Value>().await.unwrap()["error"]["message"], "x-load-test-user must be a whole number of at most 7 digits");
    assert!(logged("\"request_id\":\"load.2890b\",\"sub\":\"u2890\",\"email\":\"u2890@example.com\",\"path\":\"/v1/messages\",\"model\":null,\"upstream\":null,\"upstream_request_id\":null,\"upstream_cloud_request_id\":null,\"load_test\":true,\"status\":400,\"ms\":0"));
    assert!(seen.lock().unwrap().is_empty(), "no model request left the gateway");
    running.stop();

    // A database that holds real spend refuses the load test.
    let spent = Arc::new(store::Memory::default());
    spent.record_spend("dev", 12.0, &buckets()).await.unwrap();
    let dir = std::env::temp_dir().join(format!("gateway-2890-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("gateway.yaml");
    std::fs::write(&path, config(upstream.port, &extra)).unwrap();
    let path = path.to_str().unwrap().to_string();
    let loaded = super::super::load(&path).unwrap();
    let error = start(&path, loaded, Options { store: Some(spent), allow_loopback: Some(true), skip_metadata_probe: true, ..Default::default() }).await.err().unwrap();
    assert_eq!(error, "load_test_mode is on, but the database at store.postgres_url already holds real spend (a spend row above 0 cents). A load test writes made-up developers into it, so it must not share a database with real developers. Point store.postgres_url at its own empty database.");
}
