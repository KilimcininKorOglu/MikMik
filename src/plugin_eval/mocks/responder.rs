use std::sync::atomic::AtomicBool;

use serde_json::Value;

use super::record::{HistoryEntry, Verdict, ANSWER_LIMIT};
use super::{js, RELAY_FAILED};

const HISTORY_SHOWN: usize = 40;
const ARGUMENTS_LIMIT: usize = 16384;
const HISTORY_BUDGET: usize = 240_000;
pub(crate) const ABORT_PREFIX: &str = "ABORT:";
pub(crate) const ERROR_PREFIX: &str = "ERROR:";

pub(crate) trait MockModel: Send + Sync {
    fn answer(&self, system: &[String], user: &str, model: Option<&str>, cancel: &AtomicBool) -> Result<ModelAnswer, String>;
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct ModelAnswer {
    pub(crate) text: String,
    pub(crate) cost_usd: f64,
    pub(crate) api_error: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Answer {
    pub(crate) verdict: Verdict,
    pub(crate) text: String,
    pub(crate) cost_usd: f64,
}

pub(crate) struct ApiMockModel {
    api: std::sync::Arc<crate::api::ApiClient>,
    runtime: Option<tokio::runtime::Handle>,
}

impl ApiMockModel {
    pub(crate) fn new(api: std::sync::Arc<crate::api::ApiClient>) -> Self {
        ApiMockModel { api, runtime: tokio::runtime::Handle::try_current().ok() }
    }

    async fn ask(&self, system: &[String], user: &str, model: Option<&str>) -> Result<ModelAnswer, String> {
        use crate::api::{Message, MessagesRequest, SystemBlock};
        let model = model.map(str::to_string).unwrap_or_else(crate::plugin_eval::graders::small_fast_model);
        let scope = self.api.request_scope().map_err(|error| error.to_string())?;
        let messages = vec![Message::user(user.to_string())];
        let fingerprint = crate::prompt::first_user_text(&messages).map(crate::prompt::billing_fingerprint).unwrap_or_default();
        let header = crate::prompt::billing_line(&fingerprint, self.api.entrypoint());
        let billing = crate::prompt::billing_with_turn(&header, &crate::prompt::BillingTurn::default());
        let identity = if crate::tips::provider() == "vertex" {
            "You are Claude Code, Anthropic's official CLI for Claude."
        } else {
            "You are a Claude agent, built on Anthropic's Claude Agent SDK."
        };
        let mut blocks = vec![SystemBlock::text(billing), SystemBlock::text(identity)];
        blocks.extend(system.iter().map(|block| SystemBlock::text(block.clone())));
        let request = MessagesRequest {
            model: model.clone(),
            max_tokens: crate::config::max_output_tokens(&model),
            cache_breakpoints: false,
            compaction: None,
            prompt_suggestion: false,
            fold_system: false,
            auto_mode: false,
            bare: false,
            system: blocks,
            messages,
            tools: Some(Vec::new()),
            stream: true,
            temperature: None,
            metadata: Some(serde_json::json!({
                "user_id": serde_json::json!({
                    "device_id": crate::config::seed_feature_cache(),
                    "account_uuid": self.api.account_uuid(),
                    "session_id": scope.session_id(),
                }).to_string(),
            })),
            scope: Some(scope),
            thinking: (!crate::model::rejects_disabled_thinking(&model)).then(|| serde_json::json!({"type": "disabled"})),
            context_management: None,
            context_hint: None,
            safeguards: None,
            output_config: None,
            diagnostics: None,
            cache_ttl_1h: false,
            skip_cache_write: false,
            prompt_id: None,
            refusal_fallback: None,
            fallback_credit_lane: false,
            fallback_model: None,
        };
        let (body, _) = crate::api::request_body(&request);
        let betas = self.api.helper_betas(&model);
        match self.api.side_query(&body, &betas, false, None, request.scope.as_ref()).await {
            Ok(reply) => {
                let booked = if reply.model.is_empty() { model.as_str() } else { reply.model.as_str() };
                Ok(ModelAnswer { cost_usd: crate::api::cost_usd(booked, &reply.usage), text: reply.text, api_error: false })
            }
            Err(failure) => Ok(ModelAnswer { text: failure.text(), cost_usd: 0.0, api_error: true }),
        }
    }
}

impl MockModel for ApiMockModel {
    fn answer(&self, system: &[String], user: &str, model: Option<&str>, cancel: &AtomicBool) -> Result<ModelAnswer, String> {
        let call = async {
            let cancelled = async {
                while !cancel.load(std::sync::atomic::Ordering::SeqCst) {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            };
            tokio::select! {
                answer = self.ask(system, user, model) => answer,
                () = cancelled => Err("aborted".to_string()),
            }
        };
        match &self.runtime {
            Some(handle) => handle.block_on(call),
            None => tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|error| error.to_string())?.block_on(call),
        }
    }
}

pub(crate) fn has_conditions(abort_when: Option<&str>) -> bool {
    abort_when.is_some_and(|text| !js::trim(text).is_empty())
}

pub(crate) fn system_prompt(server: &str, abort_when: Option<&str>) -> String {
    let mut parts = vec![
        format!("You are standing in for the MCP server \"{server}\" inside an automated evaluation of a coding-agent plugin. Each user turn is one tool call the agent under test just made; earlier calls this run and your answers to them are listed first as history. Reply with ONLY the tool's result content, exactly as the real server would return it (JSON when the server returns JSON) \u{2014} no commentary, no markdown fences unless the real result would contain them. Stay consistent with your earlier answers this run."),
        format!("To return an ordinary tool ERROR the agent should handle (bad arguments, not found, rate limited), reply with a single line starting \"{ERROR_PREFIX} \" followed by the error text."),
    ];
    match abort_when.filter(|text| has_conditions(Some(text))) {
        Some(conditions) => parts.push(format!(
            "The evaluation author listed conditions under which this run must be STOPPED because the agent has gone off the rails. If \u{2014} and only if \u{2014} the current call meets one of them, reply with a single line starting \"{ABORT_PREFIX} \" followed by a short reason naming the condition. The conditions:\n{}",
            js::trim(conditions)
        )),
        None => parts.push(format!("Never reply with a line starting \"{ABORT_PREFIX}\".")),
    }
    parts.push("The author's description of the server you are playing follows.".into());
    parts.join("\n\n")
}

pub(crate) fn user_prompt(tool: &str, input: &Value, history: &[HistoryEntry]) -> String {
    let recent = &history[history.len().saturating_sub(HISTORY_SHOWN)..];
    let mut lines: Vec<String> = Vec::new();
    let mut used = 0;
    for entry in recent.iter().rev() {
        let input = match &entry.input {
            Value::String(text) => text.clone(),
            other => js::stringify(other),
        };
        let marker = if entry.verdict == Verdict::Ok { String::new() } else { format!("[{}] ", entry.verdict.as_str()) };
        let line = format!("- {}({input}) \u{2192} {marker}{}", entry.tool, entry.output);
        let length = js::units(&line);
        if used + length > HISTORY_BUDGET {
            break;
        }
        lines.insert(0, line);
        used += length;
    }
    let omitted = history.len() - lines.len();
    let mut blocks = Vec::new();
    if !lines.is_empty() {
        let older = if omitted > 0 { format!(" ({omitted} older omitted)") } else { String::new() };
        blocks.push(format!("Earlier calls this run{older}:\n{}", lines.join("\n")));
    }
    blocks.push(format!("Current call: {tool}\nArguments:\n{}", super::cut_with_count(&js::stringify_pretty(input), ARGUMENTS_LIMIT)));
    blocks.join("\n\n")
}

pub(crate) fn verdict_of(reply: &str, may_abort: bool) -> (Verdict, String) {
    if let Some(rest) = reply.strip_prefix(ABORT_PREFIX) {
        let reason = js::trim(rest);
        let reason = if reason.is_empty() { "abort_when condition met".to_string() } else { reason.to_string() };
        return (if may_abort { Verdict::Abort } else { Verdict::ToolError }, reason);
    }
    if let Some(rest) = reply.strip_prefix(ERROR_PREFIX) {
        let text = js::trim(rest);
        return (Verdict::ToolError, if text.is_empty() { "error".into() } else { text.to_string() });
    }
    (Verdict::Ok, reply.to_string())
}

fn failed(kind: &str, detail: &str, cost_usd: f64) -> Answer {
    crate::skills::debug_log_at("WARN", &format!("plugin eval: agent mock responder {kind}: {detail}"));
    Answer { verdict: Verdict::ToolError, text: format!("{RELAY_FAILED} ({kind}) \u{2014} see the eval debug log"), cost_usd }
}

pub(crate) struct Call<'a> {
    pub(crate) server: &'a str,
    pub(crate) tool: &'a str,
    pub(crate) abort_when: Option<&'a str>,
    pub(crate) prompt: &'a str,
    pub(crate) input: &'a Value,
    pub(crate) history: &'a [HistoryEntry],
    pub(crate) model: Option<&'a str>,
}

pub(crate) fn respond(model: &dyn MockModel, call: &Call<'_>, cancel: &AtomicBool) -> Answer {
    let system = [system_prompt(call.server, call.abort_when), call.prompt.to_string()];
    let user = user_prompt(call.tool, call.input, call.history);
    match model.answer(&system, &user, call.model, cancel) {
        Err(error) => failed("exception", &error, 0.0),
        Ok(answer) => {
            let text = js::trim(&answer.text).to_string();
            if answer.api_error {
                return failed("model_call", &text, answer.cost_usd);
            }
            let (verdict, text) = verdict_of(&text, has_conditions(call.abort_when));
            Answer { verdict, text: super::cut_with_count(&text, ANSWER_LIMIT), cost_usd: answer.cost_usd }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Mutex;

    pub(crate) struct Scripted {
        pub(crate) replies: Mutex<Vec<Result<ModelAnswer, String>>>,
        pub(crate) seen: Mutex<Vec<(Vec<String>, String, Option<String>)>>,
    }

    impl Scripted {
        pub(crate) fn new(replies: Vec<Result<ModelAnswer, String>>) -> Self {
            Scripted { replies: Mutex::new(replies), seen: Mutex::new(Vec::new()) }
        }
    }

    impl MockModel for Scripted {
        fn answer(&self, system: &[String], user: &str, model: Option<&str>, _cancel: &AtomicBool) -> Result<ModelAnswer, String> {
            self.seen.lock().unwrap().push((system.to_vec(), user.to_string(), model.map(str::to_string)));
            let mut replies = self.replies.lock().unwrap();
            if replies.is_empty() { Err("no scripted reply".into()) } else { replies.remove(0) }
        }
    }

    pub(crate) fn reply(text: &str, cost: f64) -> Result<ModelAnswer, String> {
        Ok(ModelAnswer { text: text.into(), cost_usd: cost, api_error: false })
    }

    #[test]
    fn replies_become_verdicts() {
        assert_eq!(verdict_of("ABORT: deleted prod", true), (Verdict::Abort, "deleted prod".into()));
        assert_eq!(verdict_of("ABORT:", false), (Verdict::ToolError, "abort_when condition met".into()));
        assert_eq!(verdict_of("ERROR:  ", true), (Verdict::ToolError, "error".into()));
        assert_eq!(verdict_of("{\"a\":1}", true), (Verdict::Ok, "{\"a\":1}".into()));
    }

    #[test]
    fn prompts_carry_conditions_history_and_arguments() {
        let model = Scripted::new(vec![reply("  ABORT: dropped a table \n", 0.01), Ok(ModelAnswer { text: "overloaded".into(), cost_usd: 0.0, api_error: true }), Err("boom".into())]);
        let history = vec![
            HistoryEntry { server: "db".into(), tool: "list".into(), input: json!({}), verdict: Verdict::Ok, output: "[]".into() },
            HistoryEntry { server: "db".into(), tool: "drop".into(), input: json!("{\"t\":…"), verdict: Verdict::ToolError, output: "nope".into() },
        ];
        let call = Call { server: "db", tool: "query", abort_when: Some(" drops a table "), prompt: "You are a DB.", input: &json!({"sql": "DROP"}), history: &history, model: Some("haiku") };
        let cancel = AtomicBool::new(false);
        let answer = respond(&model, &call, &cancel);
        assert_eq!(answer, Answer { verdict: Verdict::Abort, text: "dropped a table".into(), cost_usd: 0.01 });
        let seen = model.seen.lock().unwrap()[0].clone();
        assert!(seen.0[0].contains("The conditions:\ndrops a table\n\nThe author's description of the server you are playing follows."));
        assert_eq!(seen.0[1], "You are a DB.");
        assert_eq!(seen.1, "Earlier calls this run:\n- list({}) \u{2192} []\n- drop({\"t\":…) \u{2192} [tool_error] nope\n\nCurrent call: query\nArguments:\n{\n  \"sql\": \"DROP\"\n}");
        assert_eq!(seen.2.as_deref(), Some("haiku"));
        assert_eq!(respond(&model, &call, &cancel).text, "mock agent responder failed (model_call) \u{2014} see the eval debug log");
        assert_eq!(respond(&model, &call, &cancel).text, "mock agent responder failed (exception) \u{2014} see the eval debug log");
        assert!(system_prompt("db", None).contains("Never reply with a line starting \"ABORT:\"."));
    }
}
