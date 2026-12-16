use serde_json::Value;
use std::collections::HashMap;
use futures_util::stream::{FuturesUnordered, StreamExt};
use std::future::Future;
use std::pin::Pin;
use std::time::{Duration, Instant};

use crate::api::ContentBlock;
use crate::tools::{Runtime, ToolOutput};

fn safe_tool(name: &str, input: &Value) -> bool {
    // Publish detached launches and their stop receipts in call order.
    // Only the short lifecycle operations serialize, not the workers.
    match name {
        "Agent" | "Task" => return input.get("run_in_background") != Some(&Value::Bool(true)),
        "TaskStop" | "KillShell" => {
            return !input.get("task_id").or_else(|| input.get("shell_id"))
                .and_then(Value::as_str).is_some_and(crate::tools::task::is_agent_id);
        }
        _ => {}
    }
    matches!(
        name,
        "Read"
            | "Glob"
            | "Grep"
            | "WebFetch"
            | "WebSearch"
            | "AskUserQuestion"
            | "EnterPlanMode"
            | "ExitPlanMode"
            | "ListMcpResourcesTool"
            | crate::classifier_rules::GIT_STATUS_CHECK
            | "ReadMcpResourceTool"
            | "ReadMcpResourceDirTool"
            | "ReadNotifications"
            | crate::tools::read_app_message::NAME
            | "ReportFindings"
            | "LSP"
            | "TaskGet"
            | "TaskUpdate"
            | "TaskList"
            | "SendFeedback"
            | "FetchInboxMessage"
            | "ListAgents"
            | "PushNotification"
            | "CronList"
            | "SendUserMessage"
            | "Brief"
            | "SendUserFile"
            | "RemoteTrigger"
            | "ToolSearch"
    )
}

pub fn concurrency_safe(rt: &Runtime, name: &str, input: &Value) -> bool {
    let aliased = crate::sdk_control::initialize::tool_alias(name);
    let name = aliased.as_deref().unwrap_or(name);
    let repaired = crate::tools::coerce_input(name, input);
    let input = repaired.as_ref().unwrap_or(input);
    // The schema decides first: input that does not parse is never safe.
    if crate::tools::validate_input(name, input, rt.bare).is_some() {
        return false;
    }
    if name == "Bash" {
        let cwd = rt.cwd();
        return rt
            .policy
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .safe_after_rejection(&cwd, name, input);
    }
    if crate::permissions::is_mcp(name) {
        return crate::mcp::tool_read_only_hint(name);
    }
    safe_tool(name, input)
}

pub fn extra_result_turns(results: &[ContentBlock]) -> usize {
    results.iter().filter(|block| matches!(block, ContentBlock::ToolResult { .. })).count().saturating_sub(1)
}

pub struct Flight<'a, P> {
    running: FuturesUnordered<Pin<Box<dyn Future<Output = (usize, ToolOutput, Duration)> + Send + 'a>>>,
    parked: HashMap<usize, P>,
    issued: usize,
}

impl<'a, P> Flight<'a, P> {
    pub fn new() -> Self {
        Self { running: FuturesUnordered::new(), parked: HashMap::new(), issued: 0 }
    }

    pub fn is_empty(&self) -> bool {
        self.running.is_empty()
    }

    pub fn start(&mut self, parked: P, call: Pin<Box<dyn Future<Output = ToolOutput> + Send + 'a>>) {
        let slot = self.issued;
        self.issued += 1;
        self.parked.insert(slot, parked);
        self.running.push(Box::pin(async move {
            let started = Instant::now();
            let output = call.await;
            (slot, output, started.elapsed())
        }));
    }

    pub async fn next(&mut self) -> Option<(P, ToolOutput, Duration)> {
        let (slot, output, took) = self.running.next().await?;
        self.parked.remove(&slot).map(|parked| (parked, output, took))
    }

    pub fn abort_all(&mut self) {
        self.running = FuturesUnordered::new();
        self.parked.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detached_agent_receipts_stay_ordered_without_serializing_foreground_work() {
        use serde_json::json;
        assert!(!safe_tool("Agent", &json!({"run_in_background":true})));
        assert!(!safe_tool("TaskStop", &json!({"task_id":"a0123456789abcdef"})));
        assert!(safe_tool("Agent", &json!({"run_in_background":false})));
        assert!(safe_tool("TaskStop", &json!({"task_id":"b12345678"})));
    }

    #[tokio::test]
    async fn calls_come_back_in_the_order_they_finish() {
        let mut flight = Flight::new();
        for (tag, millis) in [("slow", 300u64), ("fast", 10), ("middle", 120)] {
            flight.start(tag, Box::pin(async move {
                tokio::time::sleep(Duration::from_millis(millis)).await;
                ToolOutput::ok(tag)
            }));
        }
        let started = Instant::now();
        let mut order = Vec::new();
        while let Some((tag, output, _)) = flight.next().await {
            assert_eq!(output.content, tag);
            order.push(tag);
        }
        assert_eq!(order, ["fast", "middle", "slow"]);
        assert!(started.elapsed() < Duration::from_millis(400));
    }

    #[test]
    fn a_round_with_n_results_adds_n_minus_one_turns() {
        let result = |id: &str| ContentBlock::tool_result(id, "ok", false);
        assert_eq!(extra_result_turns(&[]), 0);
        assert_eq!(extra_result_turns(&[result("a")]), 0);
        assert_eq!(extra_result_turns(&[result("a"), result("b"), ContentBlock::text("note"), result("c")]), 2);
    }
}
