use std::future::Future;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::mpsc::UnboundedSender;

use crate::agent::AgentEvent;

const ANNOUNCE_AFTER: Duration = Duration::from_millis(4000);

fn frame(session_id: &str, tool_use_id: &str, agent_id: Option<&str>, status: &str) -> Value {
    let mut frame = json!({
        "type": "system",
        "subtype": "permission_check_status",
        "tool_use_id": tool_use_id,
        "status": status,
        "uuid": uuid::Uuid::new_v4().to_string(),
        "session_id": session_id,
    });
    if let Some(agent) = agent_id {
        frame["agent_id"] = json!(agent);
    }
    frame
}

pub async fn watch<F: Future>(
    session_id: &str,
    tx: &UnboundedSender<AgentEvent>,
    tool_use_id: &str,
    agent_id: Option<&str>,
    check: F,
) -> F::Output {
    tokio::pin!(check);
    let timer = tokio::time::sleep(ANNOUNCE_AFTER);
    tokio::pin!(timer);
    tokio::select! {
        output = &mut check => return output,
        _ = &mut timer => {}
    }
    let _ = tx.send(AgentEvent::RawSystem(frame(session_id, tool_use_id, agent_id, "checking")));
    let output = check.await;
    let _ = tx.send(AgentEvent::RawSystem(frame(session_id, tool_use_id, agent_id, "done")));
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_check_past_four_seconds_is_announced_and_settled() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
                let slow = async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            7
        };
        assert_eq!(watch("s1", &tx, "toolu_1", Some("a1"), slow).await, 7);
        let mut statuses = Vec::new();
        while let Ok(AgentEvent::RawSystem(frame)) = rx.try_recv() {
            assert_eq!(frame["agent_id"], "a1");
            statuses.push(frame["status"].as_str().unwrap().to_string());
        }
        assert_eq!(statuses, ["checking", "done"]);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        assert_eq!(watch("s1", &tx, "toolu_2", None, async { 1 }).await, 1);
        assert!(rx.try_recv().is_err());
    }
}
