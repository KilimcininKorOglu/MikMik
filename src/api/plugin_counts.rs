use super::{ApiClient, RequestScope, bedrock_profiles, lane::Lane};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::time::Duration;

impl ApiClient {
    // A partial count is not comparable to an estimate. If either request
    // fails, the report estimates both columns from the component lengths.
    pub(crate) async fn plugin_token_counts(&self, model: &str, listing: String, bodies: String) -> Option<(u64, u64)> {
        if !self.has_auth() || self.lane.refusal().is_some() {
            return None;
        }
        self.replace_session_id(&uuid::Uuid::new_v4().to_string()).ok()?;
        let scope = self.request_scope().ok()?;
        let model_id = match &self.lane {
            Lane::Bedrock(bedrock, _) => {
                if crate::runtime_env::var_os("ANTHROPIC_MODEL").is_none() {
                    self.settle_bedrock_profiles().await;
                }
                let wire = self.lane.wire_model(model);
                if wire.starts_with("anthropic.") {
                    wire
                } else {
                    let base = bedrock_profiles::endpoint(bedrock);
                    let url = segment_url(&base, "inference-profiles", &wire)?;
                    let profile = self.bedrock_json(self.http.get(url), Vec::new()).await?;
                    profile["models"][0]["modelArn"].as_str()?.rsplit_once('/')?.1.to_owned()
                }
            }
            Lane::AnthropicAws(..) | Lane::AnthropicGoogleCloud(..) | Lane::Mantle(..) => self.lane.wire_model(model),
            Lane::FirstParty | Lane::Gateway | Lane::Vertex(..) | Lane::Foundry(..) => model.to_owned(),
        };
        let (always, invoke) = tokio::join!(biased;
            self.plugin_count(&model_id, listing, &scope),
            self.plugin_count(&model_id, bodies, &scope),
        );
        Some((always?, invoke?))
    }

    async fn plugin_count(&self, model: &str, text: String, scope: &RequestScope) -> Option<u64> {
        if text.is_empty() {
            return Some(0);
        }
        let mut messages = json!([{"role":"user"}]);
        messages[0]["content"] = Value::String(text);
        if matches!(self.lane, Lane::Bedrock(..)) {
            let mut url = segment_url(&self.base_url, "model", model)?;
            url.path_segments_mut().ok()?.push("count-tokens");
            let mut payload = json!({"anthropic_version":"bedrock-2023-05-31","messages":null,"max_tokens":1,"anthropic_beta":["claude-code-20250219"]});
            payload["messages"] = messages;
            let encoded = STANDARD.encode(serde_json::to_vec(&payload).ok()?);
            let body = serde_json::to_vec(&json!({"input":{"invokeModel":{"body":encoded}}})).ok()?;
            return self.bedrock_json(self.http.post(url), body).await?["inputTokens"].as_u64();
        }
        let mut body = json!({"model":model,"messages":null,"tools":[]});
        body["messages"] = messages;
        let (url, betas) = if matches!(self.lane, Lane::Vertex(..)) {
            body["anthropic_version"] = json!("vertex-2023-10-16");
            (format!("{}{}", self.base_url, self.lane.path("count-tokens", false)),
             "claude-code-20250219,interleaved-thinking-2025-05-14,token-counting-2024-11-01")
        } else {
            let betas = if self.refreshable() {
                "claude-code-20250219,oauth-2025-04-20,interleaved-thinking-2025-05-14,context-management-2025-06-27,token-counting-2024-11-01"
            } else {
                "claude-code-20250219,interleaved-thinking-2025-05-14,context-management-2025-06-27,token-counting-2024-11-01"
            };
            (format!("{}/v1/messages/count_tokens?beta=true", self.base_url), betas)
        };
        tokio::time::timeout(Duration::from_secs(20), self.count_tokens_at(&url, &body, Some(scope), betas, "20")).await.ok()?.ok()
    }

    async fn bedrock_json(&self, mut request: reqwest::RequestBuilder, body: Vec<u8>) -> Option<Value> {
        if let Some(auth) = self.lane.authorization() {
            request = request.header(reqwest::header::AUTHORIZATION, auth);
        }
        let mut request = request.timeout(Duration::from_secs(20)).header("content-type", "application/json").build().ok()?;
        self.sign_lane_in(&mut request, &body, None);
        if !body.is_empty() {
            *request.body_mut() = Some(body.into());
        }
        let response = self.http.execute(request).await.ok()?.error_for_status().ok()?;
        serde_json::from_slice(&response.bytes().await.ok()?).ok()
    }
}

fn segment_url(base: &str, resource: &str, id: &str) -> Option<reqwest::Url> {
    let mut url = reqwest::Url::parse(base).ok()?;
    url.path_segments_mut().ok()?.pop_if_empty().push(resource).push(id);
    Some(url)
}
