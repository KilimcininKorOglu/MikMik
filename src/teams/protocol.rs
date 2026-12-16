use serde_json::{json, Map, Value};

pub fn is_protocol_frame(text: &str) -> bool {
    let Ok(Value::Object(frame)) = serde_json::from_str::<Value>(text) else { return false };
    matches!(
        frame.get("type").and_then(Value::as_str),
        Some(
            "permission_request" | "permission_response" | "sandbox_permission_request" | "sandbox_permission_response"
                | "shutdown_request" | "shutdown_response" | "shutdown_approved" | "team_permission_update"
                | "mode_set_request" | "plan_approval_request" | "plan_approval_response"
        )
    )
}

pub fn is_lifecycle_frame(text: &str) -> bool {
    let Ok(Value::Object(frame)) = serde_json::from_str::<Value>(text) else { return false };
    matches!(
        frame.get("type").and_then(Value::as_str),
        Some("idle_notification" | "teammate_terminated" | "task_assignment" | "task_completed" | "shutdown_rejected")
    )
}

fn frame(text: &str, kind: &str) -> Option<Map<String, Value>> {
    let Ok(Value::Object(frame)) = serde_json::from_str::<Value>(text) else { return None };
    (frame.get("type").and_then(Value::as_str) == Some(kind)).then_some(frame)
}

fn string_of(frame: &Map<String, Value>, key: &str) -> Option<String> {
    frame.get(key).and_then(Value::as_str).map(str::to_string)
}

pub fn shutdown_request(request_id: &str, from: &str, reason: Option<&str>) -> Value {
    let mut frame = json!({ "type": "shutdown_request", "requestId": request_id, "from": from });
    if let (Some(reason), Some(map)) = (reason, frame.as_object_mut()) {
        map.insert("reason".into(), json!(reason));
    }
    frame["timestamp"] = json!(super::now_iso());
    frame
}

pub fn shutdown_approved(request_id: &str, from: &str, pane_id: Option<&str>, backend: Option<&str>) -> Value {
    let mut frame = json!({ "type": "shutdown_approved", "requestId": request_id, "from": from, "timestamp": super::now_iso() });
    if let Some(map) = frame.as_object_mut() {
        if let Some(pane) = pane_id {
            map.insert("paneId".into(), json!(pane));
        }
        if let Some(backend) = backend {
            map.insert("backendType".into(), json!(backend));
        }
    }
    frame
}

pub fn shutdown_rejected(request_id: &str, from: &str, reason: &str) -> Value {
    json!({ "type": "shutdown_rejected", "requestId": request_id, "from": from, "reason": reason, "timestamp": super::now_iso() })
}

pub struct ShutdownRequest {
    pub request_id: String,
    pub from: String,
}

pub fn parse_shutdown_request(text: &str) -> Option<ShutdownRequest> {
    let frame = frame(text, "shutdown_request")?;
    string_of(&frame, "timestamp")?;
    Some(ShutdownRequest { request_id: string_of(&frame, "requestId")?, from: string_of(&frame, "from")? })
}

pub struct ShutdownApproval {
    pub request_id: String,
    pub from: String,
    pub display: Option<String>,
    pub pane_id: Option<String>,
    pub backend: Option<String>,
}

pub fn parse_shutdown_approved(text: &str) -> Option<ShutdownApproval> {
    let mut frame = frame(text, "shutdown_approved")?;
    string_of(&frame, "timestamp")?;
    let request_id = string_of(&frame, "requestId")?;
    let from = string_of(&frame, "from")?;
    let pane_id = string_of(&frame, "paneId");
    let backend = string_of(&frame, "backendType");
    let mut changed = false;
    for key in ["paneId", "backendType"] {
        let Some(field) = frame.get_mut(key) else { continue };
        let id = field.as_str()?;
        let valid = if key == "paneId" {
            id.strip_prefix('%').is_some_and(|n| (1..=20).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit()))
                || (id.len() == 36 && uuid::Uuid::try_parse(id).is_ok())
        } else {
            matches!(id, "tmux" | "iterm2" | "in-process")
        };
        if !valid {
            *field = json!("[invalid id]");
            changed = true;
        }
    }
    Some(ShutdownApproval { request_id, from, display: changed.then(|| Value::Object(frame).to_string()), pane_id, backend })
}

pub struct PlanResponse {
    pub request_id: String,
    pub approved: bool,
    pub feedback: Option<String>,
    pub plan_digest: Option<String>,
}

pub fn parse_plan_response(text: &str) -> Option<PlanResponse> {
    let frame = frame(text, "plan_approval_response")?;
    Some(PlanResponse {
        request_id: string_of(&frame, "requestId")?,
        approved: frame.get("approved")?.as_bool()?,
        feedback: string_of(&frame, "feedback"),
        plan_digest: string_of(&frame, "planDigest"),
    })
}

pub fn plan_approval_request(from: &str, plan_file_path: &str, plan_content: &str, request_id: &str) -> Value {
    json!({
        "type": "plan_approval_request", "from": from, "timestamp": super::now_iso(),
        "planFilePath": plan_file_path, "planContent": plan_content, "requestId": request_id,
    })
}

pub fn parse_plan_request(text: &str) -> Option<(String, String)> {
    let frame = frame(text, "plan_approval_request")?;
    for key in ["from", "timestamp", "planFilePath"] {
        string_of(&frame, key)?;
    }
    Some((string_of(&frame, "requestId")?, string_of(&frame, "planContent")?))
}

pub fn plan_verdict_text(response: &PlanResponse) -> String {
    let feedback: String = response.feedback.as_deref().unwrap_or("").chars().take(super::text::RESULT_MAX).collect();
    if response.approved {
        if feedback.is_empty() { "[Plan Approved] You can now proceed with implementation".to_string() } else { format!("[Plan Approved] {feedback}") }
    } else if feedback.is_empty() {
        "[Plan Rejected] Please revise your plan".to_string()
    } else {
        format!("[Plan Rejected] {feedback}")
    }
}

pub fn task_assignment(task_id: &str, subject: &str, description: &str, assigned_by: &str) -> Value {
    json!({
        "type": "task_assignment", "taskId": task_id, "subject": subject, "description": description,
        "assignedBy": assigned_by, "timestamp": super::now_iso(),
    })
}

#[derive(Default)]
pub struct Idle<'a> {
    pub reason: Option<&'a str>,
    pub summary: Option<&'a str>,
    pub completed_task_id: Option<&'a str>,
    pub completed_status: Option<&'a str>,
    pub failure_reason: Option<&'a str>,
    pub result: Option<String>,
}

pub fn idle_notification(from: &str, idle: &Idle<'_>) -> Value {
    let mut frame = Map::new();
    frame.insert("type".into(), json!("idle_notification"));
    frame.insert("from".into(), json!(from));
    frame.insert("timestamp".into(), json!(super::now_iso()));
    for (key, value) in [
        ("idleReason", idle.reason.map(str::to_string)),
        ("summary", idle.summary.map(|text| super::text::clip(text, super::text::SUMMARY_MAX))),
        ("completedTaskId", idle.completed_task_id.map(str::to_string)),
        ("completedStatus", idle.completed_status.map(str::to_string)),
        ("failureReason", idle.failure_reason.map(|text| super::text::clip(text, 200)).filter(|text| !text.is_empty())),
        ("result", idle.result.clone()),
    ] {
        if let Some(value) = value {
            frame.insert(key.into(), json!(value));
        }
    }
    Value::Object(frame)
}

pub struct IdleView {
    pub from: String,
    pub idle_reason: Option<String>,
    pub failure_reason: Option<String>,
    pub summary: Option<String>,
    pub completed_task_id: Option<String>,
    pub result: Option<String>,
}

pub fn parse_idle(text: &str) -> Option<IdleView> {
    let frame = frame(text, "idle_notification")?;
    Some(IdleView {
        from: string_of(&frame, "from")?,
        idle_reason: string_of(&frame, "idleReason"),
        failure_reason: string_of(&frame, "failureReason"),
        summary: string_of(&frame, "summary"),
        completed_task_id: string_of(&frame, "completedTaskId"),
        result: string_of(&frame, "result"),
    })
}
