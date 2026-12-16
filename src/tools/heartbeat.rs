use std::sync::atomic::Ordering;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use serde_json::Value;
use tokio::sync::mpsc::UnboundedSender;

use crate::agent::AgentEvent;

use super::Runtime;

const INTERVAL: Duration = Duration::from_millis(30_000);
const DESCRIPTION_WIDTH: usize = 200;
const DESCRIBED: [&str; 5] = ["Bash", "PowerShell", "Agent", "Task", "Monitor"];

pub(crate) struct Heartbeat(tokio::task::AbortHandle);

impl Drop for Heartbeat {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn safe_line(text: &str) -> String {
    static UNSAFE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"[\p{Cc}\p{Cf}\p{Mn}\p{Me}\p{Default_Ignorable_Code_Point}\x{2028}\x{2029}]").expect("unsafe pattern")
    });
    let line = text.split('\n').next().unwrap_or("");
    let line = line.strip_suffix('\r').unwrap_or(line);
    if UNSAFE.is_match(line) || line.trim().is_empty() {
        return String::new();
    }
    crate::redact_secrets::redact_head(line, DESCRIPTION_WIDTH).trim().to_string()
}

pub(crate) fn description(tool: &str, input: &Value) -> String {
    if !DESCRIBED.contains(&tool) {
        return String::new();
    }
    let Some(text) = input.get("description").and_then(Value::as_str) else { return String::new() };
    crate::scheduled_firing::truncate_width(&safe_line(text.trim()), DESCRIPTION_WIDTH)
}

pub(crate) fn start(rt: &Arc<Runtime>, tool: &str, input: &Value, tool_use_id: &str, tx: &UnboundedSender<AgentEvent>) -> Option<Heartbeat> {
    start_with(rt, tool, input, tool_use_id, tx, crate::skills_sync::activity::parked_on_user)
}

fn start_with(
    rt: &Arc<Runtime>, tool: &str, input: &Value, tool_use_id: &str, tx: &UnboundedSender<AgentEvent>,
    parked_on_user: impl Fn() -> bool + Send + 'static,
) -> Option<Heartbeat> {
    if rt.agent_task_id().is_some() {
        return None;
    }
    let rt = rt.clone();
    let tool = tool.to_string();
    let input = input.clone();
    let parent = tool_use_id.to_string();
    let tx = tx.clone();
    let task = tokio::spawn(async move {
        let started = tokio::time::Instant::now();
        let mut ticker = tokio::time::interval_at(started + INTERVAL, INTERVAL);
        let mut beats = 0u64;
        loop {
            ticker.tick().await;
            if rt.abort.load(Ordering::SeqCst) {
                return;
            }
            if parked_on_user() {
                continue;
            }
            let description = description(&tool, &input);
            let _ = tx.send(AgentEvent::ToolProgress {
                tool_use_id: format!("{parent}-heartbeat-{beats}"),
                tool_name: tool.clone(),
                parent_tool_use_id: parent.clone(),
                elapsed_time_seconds: started.elapsed().as_secs(),
                description: (!description.is_empty()).then_some(description),
            });
            beats += 1;
        }
    });
    Some(Heartbeat(task.abort_handle()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_described_tools_carry_their_first_safe_line() {
        assert_eq!(description("Bash", &json!({"description": "  Run the suite\nsecond line  "})), "Run the suite");
        assert_eq!(description("Read", &json!({"description": "Run the suite"})), "");
        assert_eq!(description("Monitor", &json!({"description": "Watch\u{200b}it"})), "");
        assert_eq!(description("Agent", &json!({"description": "   "})), "");
        let long = "x".repeat(300);
        assert_eq!(bun_width::width(&description("Task", &json!({"description": long}))), DESCRIPTION_WIDTH);
    }

    #[tokio::test(start_paused = true)]
    async fn a_main_thread_call_beats_every_thirty_seconds_until_it_ends() {
        let rt = Arc::new(Runtime::for_test(&std::env::temp_dir()));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let beat = start(&rt, "Bash", &json!({"command": "sleep 100", "description": "Wait a while"}), "toolu_1", &tx);
        assert!(beat.is_some());
        tokio::time::sleep(Duration::from_millis(61_000)).await;
        let mut seen = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if let AgentEvent::ToolProgress { tool_use_id, tool_name, parent_tool_use_id, elapsed_time_seconds, description } = event {
                seen.push((tool_use_id, tool_name, parent_tool_use_id, elapsed_time_seconds, description));
            }
        }
        assert_eq!(seen, vec![
            ("toolu_1-heartbeat-0".to_string(), "Bash".to_string(), "toolu_1".to_string(), 30, Some("Wait a while".to_string())),
            ("toolu_1-heartbeat-1".to_string(), "Bash".to_string(), "toolu_1".to_string(), 60, Some("Wait a while".to_string())),
        ]);
        drop(beat);
        tokio::time::sleep(Duration::from_millis(60_000)).await;
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn no_beat_goes_out_while_the_session_only_waits_on_a_person() {
        let rt = Arc::new(Runtime::for_test(&std::env::temp_dir()));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let parked = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let parked_now = parked.clone();
        let _beat = start_with(&rt, "Read", &json!({"file_path": "/tmp/x"}), "toolu_2", &tx, move || parked_now.load(Ordering::SeqCst));
        tokio::time::sleep(Duration::from_millis(61_000)).await;
        assert!(rx.try_recv().is_err());
        parked.store(false, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(30_000)).await;
        let Ok(AgentEvent::ToolProgress { tool_use_id, elapsed_time_seconds, description, .. }) = rx.try_recv() else {
            panic!("a beat once the person answered");
        };
        assert_eq!((tool_use_id.as_str(), elapsed_time_seconds, description), ("toolu_2-heartbeat-0", 90, None));
    }
}
