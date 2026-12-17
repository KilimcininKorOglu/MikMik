use std::time::Duration;

use serde_json::Value;

use super::store::Row;

const LIST_TIMEOUT: Duration = Duration::from_millis(30_000);
const LIST_LIMIT: usize = 16_777_216;
pub(super) const DOWNLOAD_TIMEOUT_MS: u64 = 300_000;
const DOWNLOAD_LIMIT: usize = 268_435_456;

#[derive(Clone, Debug)]
pub(crate) struct Credentials {
    pub token: String,
    pub org: String,
}

pub(crate) struct Client {
    pub base_url: String,
    pub interactive: bool,
    pub entrypoint: Option<String>,
}

struct Reply {
    status: u16,
    body: Vec<u8>,
}

enum Failure {
    Timeout(String),
    Network(String),
    Http(String),
}

pub(super) fn uri_component(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

impl Client {
    fn headers(&self, credentials: &Credentials) -> Vec<(&'static str, String)> {
        vec![
            ("accept", "application/json, text/plain, */*".into()),
            ("content-type", "application/json".into()),
            ("user-agent", format!("claude-cli/{} (external, {})", crate::config::VERSION, if self.interactive { "cli" } else { "sdk-cli" })),
            ("authorization", format!("Bearer {}", credentials.token)),
            ("anthropic-version", "2023-06-01".into()),
            ("anthropic-client-platform", if self.interactive { "claude_code_cli" } else { "claude_code_sdk" }.into()),
            ("x-organization-uuid", credentials.org.clone()),
            ("accept-encoding", "gzip, compress, deflate, br".into()),
        ]
    }

    fn get(&self, path: &str, credentials: &Credentials, timeout: Duration, limit: usize) -> Result<Reply, Failure> {
        let url = format!("{}{}", self.base_url, path.replace(":orgUUID", &credentials.org));
        let headers = self.headers(credentials);
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|error| Failure::Http(error.to_string()))?;
            runtime.block_on(async move {
                let client = crate::bridge::proxy::configure_for(crate::onboarding::provider::extra_roots(crate::runtime_env::http_builder()), "tengu_smooth_avalanche")
                    .timeout(timeout)
                    .build()
                    .map_err(|error| Failure::Http(error.to_string()))?;
                let mut request = client.get(&url);
                for (name, value) in &headers {
                    request = request.header(*name, value.as_str());
                }
                let classify = |error: reqwest::Error| {
                    if error.is_timeout() {
                        Failure::Timeout(format!("timeout of {}ms exceeded", timeout.as_millis()))
                    } else if error.is_connect() {
                        Failure::Network(error.to_string())
                    } else {
                        Failure::Http(error.to_string())
                    }
                };
                let mut response = request.send().await.map_err(classify)?;
                let status = response.status().as_u16();
                let mut body = Vec::new();
                while let Some(chunk) = response.chunk().await.map_err(classify)? {
                    if body.len() + chunk.len() > limit {
                        return Err(Failure::Http(format!("maxContentLength size of {limit} exceeded")));
                    }
                    body.extend_from_slice(&chunk);
                }
                Ok(Reply { status, body })
            })
        })
        .join()
        .unwrap_or_else(|_| Err(Failure::Http("request thread failed".into())))
    }

    fn list_path(&self) -> String {
        let base = "/api/oauth/organizations/:orgUUID/skills/list-skills?include_wiggle_skills=true";
        match &self.entrypoint {
            Some(entrypoint) => format!("{base}&entrypoint={}", uri_component(entrypoint)),
            None => base.to_string(),
        }
    }

    pub(super) fn download_path(&self, id: &str, version: Option<&str>) -> String {
        let mut query = Vec::new();
        if let Some(entrypoint) = &self.entrypoint {
            query.push(format!("entrypoint={}", uri_component(entrypoint)));
        }
        if let Some(version) = version.filter(|version| !version.is_empty()) {
            query.push(format!("version={}", uri_component(version)));
        }
        let query = if query.is_empty() { String::new() } else { format!("?{}", query.join("&")) };
        format!("/api/oauth/organizations/:orgUUID/skills/{}/download{query}", uri_component(id))
    }

    pub(super) fn list(&self, credentials: Option<&Credentials>, gated: Option<&'static str>) -> Result<Vec<Row>, ListError> {
        let first = self.list_once(credentials, gated);
        match first {
            Err(error) if error.not_entitled() => self.list_once(credentials, gated),
            other => other,
        }
    }

    fn list_once(&self, credentials: Option<&Credentials>, gated: Option<&'static str>) -> Result<Vec<Row>, ListError> {
        if let Some(reason) = gated {
            return Err(ListError { kind: "gated", error: reason.to_string(), status: None });
        }
        let Some(credentials) = credentials else {
            return Err(ListError { kind: "no_auth", error: "No OAuth token in keychain".into(), status: None });
        };
        let reply = match self.get(&self.list_path(), credentials, LIST_TIMEOUT, LIST_LIMIT) {
            Ok(reply) => reply,
            Err(Failure::Timeout(error)) => return Err(ListError { kind: "timeout", error, status: None }),
            Err(Failure::Network(error)) => return Err(ListError { kind: "network", error, status: None }),
            Err(Failure::Http(error)) => return Err(ListError { kind: "http", error, status: None }),
        };
        let body: Option<Value> = serde_json::from_slice(&reply.body).ok();
        let Some(rows) = body.as_ref().and_then(|body| body.get("skills")).and_then(Value::as_array) else {
            return Err(list_error(body.as_ref(), reply.status));
        };
        Ok(rows.iter().filter(|row| row.get("enabled") != Some(&Value::Bool(false))).filter_map(listed_row).collect())
    }

    pub(super) fn download(&self, credentials: Option<&Credentials>, id: &str, version: Option<&str>) -> Option<Vec<u8>> {
        let credentials = credentials?;
        let reply = self.get(&self.download_path(id, version), credentials, Duration::from_millis(DOWNLOAD_TIMEOUT_MS), DOWNLOAD_LIMIT).ok()?;
        (reply.body.len() >= 2 && reply.body.starts_with(b"PK")).then_some(reply.body)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ListError {
    pub kind: &'static str,
    pub error: String,
    pub status: Option<u16>,
}

impl ListError {
    pub(super) fn not_entitled(&self) -> bool {
        self.kind == "server_error" && self.status == Some(404) && self.error == "not_found_error"
    }
}

fn list_error(body: Option<&Value>, status: u16) -> ListError {
    match body.and_then(|body| body.get("error")).filter(|error| error.is_object()) {
        Some(error) => ListError {
            kind: "server_error",
            error: error.get("type").and_then(Value::as_str).unwrap_or("error_envelope_no_type").to_string(),
            status: Some(status),
        },
        None => ListError { kind: "malformed", error: "malformed list-skills response".into(), status: None },
    }
}

fn plugin_id(text: &str) -> bool {
    let rest = text.strip_prefix("plugin_").map(|rest| rest.strip_prefix("staging_").or_else(|| rest.strip_prefix("local_")).unwrap_or(rest));
    rest.is_some_and(|rest| (1..=64).contains(&rest.len()) && rest.bytes().all(|byte| byte.is_ascii_alphanumeric()))
}

fn ownership(row: &Value) -> Option<&'static str> {
    row.get("creator_type")?.as_str().map(|creator| {
        if creator == "anthropic" {
            return "anthropic";
        }
        if row.get("is_shared") == Some(&Value::Bool(true)) {
            return "shared";
        }
        let partition = row.get("partition_by").and_then(Value::as_str);
        if partition == Some("organization") {
            return "org";
        }
        let account = partition == Some("account");
        if row.get("backing_plugin_id").is_some_and(Value::is_string) {
            return if account { "own" } else { "other" };
        }
        if account || row.get("partition_by").is_none_or(Value::is_null) { "own" } else { "other" }
    })
}

pub(super) fn listed_row(row: &Value) -> Option<Row> {
    let text = |key: &str| row.get(key).and_then(Value::as_str).map(str::to_string);
    let flag = |key: &str| row.get(key).filter(|value| !value.is_null());
    Some(Row {
        skill_id: text("id")?,
        name: text("name")?,
        description: text("description").unwrap_or_default(),
        source: text("source").unwrap_or_else(|| "custom".into()),
        updated_at: text("updated_at"),
        requested_version: None,
        backing_plugin_id: text("backing_plugin_id").filter(|id| plugin_id(id)),
        is_own: (ownership(row) == Some("own")).then_some(true),
        user_invocable: flag("user_invocable").map(|value| *value == Value::Bool(true)),
        disable_model_invocation: flag("disable_model_invocation").map(|value| *value != Value::Bool(false)),
    })
}
