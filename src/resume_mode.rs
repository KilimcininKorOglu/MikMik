use serde_json::Value;

use crate::permissions::{Mode, PermissionPolicy};

const PLAN_COMMAND: &str = "<command-name>/plan</command-name>";
const EXIT_PLAN_MODE: &str = "ExitPlanMode";
const ENTER_PLAN_MODE: &str = "EnterPlanMode";

pub struct Launch<'a> {
    pub interactive: bool,
    pub mode_flag: bool,
    pub skip_permissions_flag: bool,
    pub fork: bool,
    pub auto_from_fallback: bool,
    pub model: &'a str,
    pub permission_prompt_tool: Option<&'a str>,
    pub sdk_url: bool,
}

pub fn restore_at_launch<'a>(policy: &mut PermissionPolicy, rows: impl IntoIterator<Item = &'a Value, IntoIter: DoubleEndedIterator> + Copy, session_id: &str, launch: &Launch) {
    let stored = crate::session::stored_permission_mode(rows, session_id);
    let chain = main_chain(rows);
    if !launch.interactive {
        if print_reenters_plan(policy, &chain, launch) {
            enter_plan(policy);
        }
        return;
    }
    if let Some(mode) = stored_mode_to_restore(stored, launch.mode_flag || launch.skip_permissions_flag, launch.auto_from_fallback, launch.model) {
        policy.mode = mode;
        policy.settle_auto_strip();
    }
    if !launch.mode_flag && !launch.fork && reenters_plan(policy, stored, &chain) {
        enter_plan(policy);
    }
}

pub fn restore_mid_session(policy: &mut PermissionPolicy, rows: &[Value], session_id: &str) {
    let stored = crate::session::stored_permission_mode(rows, session_id);
    if reenters_plan(policy, stored, &main_chain(rows)) {
        enter_plan(policy);
    }
}

fn enter_plan(policy: &mut PermissionPolicy) {
    policy.plan_return = Some(policy.mode);
    policy.mode = Mode::Plan;
    policy.settle_auto_strip();
}

fn recorded_mode(stored: &Value) -> Option<&str> {
    let name = stored.as_str()?;
    let name = if name == "manual" { "default" } else { name };
    ["acceptEdits", "auto", "bypassPermissions", "default", "dontAsk", "plan"].into_iter().find(|known| *known == name)
}

fn stored_mode_to_restore(stored: Option<&Value>, pinned: bool, auto_from_fallback: bool, model: &str) -> Option<Mode> {
    if pinned {
        return None;
    }
    match recorded_mode(stored?)? {
        "plan" | "bypassPermissions" => None,
        "default" => auto_from_fallback.then_some(Mode::Manual),
        "auto" => (!crate::policy_limits::tainted("hipaa") && crate::tui::auto_gate::closed_reason(model).is_none()).then_some(Mode::Auto),
        other => Mode::parse(other),
    }
}

fn plan_resume_enabled() -> bool {
    crate::config::growthbook_pinned("tengu_tranquil_fern").and_then(|value| value.as_bool()).unwrap_or(true)
}

fn can_reenter_plan(policy: &PermissionPolicy) -> bool {
    plan_resume_enabled() && policy.mode != Mode::Plan && !policy.denies_entire_tool(EXIT_PLAN_MODE)
}

fn reenters_plan(policy: &PermissionPolicy, stored: Option<&Value>, chain: &[&Value]) -> bool {
    if !can_reenter_plan(policy) {
        return false;
    }
    match stored.filter(|value| !value.is_null()).map(recorded_mode) {
        Some(Some("plan")) => plan_segment(chain) != PlanSegment::Exited,
        None | Some(None) => plan_segment(chain) == PlanSegment::Open,
        Some(Some(_)) => false,
    }
}

fn print_reenters_plan(policy: &PermissionPolicy, chain: &[&Value], launch: &Launch) -> bool {
    let exit_plan_enabled = launch.permission_prompt_tool.is_some_and(|tool| tool != "none");
    exit_plan_enabled
        && !launch.fork
        && (launch.sdk_url || !launch.mode_flag)
        && can_reenter_plan(policy)
        && plan_segment(chain) == PlanSegment::Open
}

fn main_chain<'a>(rows: impl IntoIterator<Item = &'a Value>) -> Vec<&'a Value> {
    rows.into_iter().filter(|row| row.get("isSidechain").and_then(Value::as_bool) != Some(true)).collect()
}

#[derive(Debug, PartialEq, Eq)]
enum PlanSegment {
    Open,
    Exited,
    None,
}

fn plan_segment(chain: &[&Value]) -> PlanSegment {
    let mut failed = std::collections::HashSet::new();
    let mut succeeded = std::collections::HashSet::new();
    let repeated = repeated_tool_use_ids(chain);
    let mut typed_after = false;
    let open = |typed_after: bool| if typed_after { PlanSegment::None } else { PlanSegment::Open };
    for row in chain.iter().rev() {
        match row.get("type").and_then(Value::as_str) {
            Some("attachment") => match row.pointer("/attachment/type").and_then(Value::as_str) {
                Some("plan_mode" | "plan_mode_reentry") => return open(typed_after),
                Some("plan_mode_exit") => return PlanSegment::Exited,
                _ => {}
            },
            Some("assistant") => {
                let Some(blocks) = row.pointer("/message/content").and_then(Value::as_array) else { continue };
                for block in blocks.iter().rev() {
                    if block.get("type").and_then(Value::as_str) != Some("tool_use") {
                        continue;
                    }
                    let id = block.get("id").and_then(Value::as_str).unwrap_or_default();
                    match block.get("name").and_then(Value::as_str) {
                        Some(EXIT_PLAN_MODE) if succeeded.contains(id) && !failed.contains(id) && !repeated.contains(id) => {
                            return PlanSegment::Exited;
                        }
                        Some(ENTER_PLAN_MODE) if succeeded.contains(id) && (!failed.contains(id) || repeated.contains(id)) => {
                            return open(typed_after);
                        }
                        _ => {}
                    }
                }
            }
            Some("user") if is_tool_result(row) => {
                let Some(blocks) = row.pointer("/message/content").and_then(Value::as_array) else { continue };
                for block in blocks.iter().filter(|block| block.get("type").and_then(Value::as_str) == Some("tool_result")) {
                    let id = block.get("tool_use_id").and_then(Value::as_str).unwrap_or_default();
                    let error = block.get("is_error").and_then(Value::as_bool) == Some(true) || awaiting_leader(row, block.get("content"));
                    if error { failed.insert(id) } else { succeeded.insert(id) };
                }
            }
            Some("user") => {
                if user_text(row).trim_start().starts_with(PLAN_COMMAND) {
                    return open(typed_after);
                }
                let mode = row.get("permissionMode");
                if mode.and_then(Value::as_str) == Some("plan") {
                    return open(typed_after);
                }
                if mode.is_some()
                    && row.get("isMeta").and_then(Value::as_bool) != Some(true)
                    && human_origin(row.get("origin"))
                {
                    typed_after = true;
                }
            }
            _ => {}
        }
    }
    PlanSegment::None
}

fn repeated_tool_use_ids<'a>(chain: &[&'a Value]) -> std::collections::HashSet<&'a str> {
    let mut seen = std::collections::HashSet::new();
    let mut repeated = std::collections::HashSet::new();
    for row in chain.iter().copied().filter(|row| row.get("type").and_then(Value::as_str) == Some("assistant")) {
        let Some(blocks) = row.pointer("/message/content").and_then(Value::as_array) else { continue };
        for block in blocks.iter().filter(|block| block.get("type").and_then(Value::as_str) == Some("tool_use")) {
            let id = block.get("id").and_then(Value::as_str).unwrap_or_default();
            if !seen.insert(id) {
                repeated.insert(id);
            }
        }
    }
    repeated
}

fn is_tool_result(row: &Value) -> bool {
    row.pointer("/message/content/0/type").and_then(Value::as_str) == Some("tool_result")
        || row.get("toolUseResult").is_some_and(|result| !matches!(result, Value::Null | Value::Bool(false)) && result.as_str() != Some(""))
}

fn awaiting_leader(row: &Value, content: Option<&Value>) -> bool {
    row.pointer("/toolUseResult/awaitingLeaderApproval").and_then(Value::as_bool) == Some(true)
        || content.and_then(Value::as_str).is_some_and(|text| text.starts_with("Your plan has been submitted to the team lead"))
}

fn user_text(row: &Value) -> String {
    match row.pointer("/message/content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn human_origin(origin: Option<&Value>) -> bool {
    match origin {
        None => true,
        Some(origin) => matches!(origin.get("kind").and_then(Value::as_str), Some("human" | "auto-continuation")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn segment(rows: &[Value]) -> PlanSegment {
        plan_segment(&main_chain(rows))
    }

    fn tool_round(name: &str, id: &str, error: bool) -> [Value; 2] {
        [
            json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": id, "name": name, "input": {}}]}}),
            json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": id, "content": "ok", "is_error": error}]}}),
        ]
    }

    #[test]
    fn an_approved_enter_plan_mode_opens_a_segment_and_an_approved_exit_closes_it() {
        let mut rows = tool_round(ENTER_PLAN_MODE, "a", false).to_vec();
        assert_eq!(segment(&rows), PlanSegment::Open);
        rows.extend(tool_round(EXIT_PLAN_MODE, "b", false));
        assert_eq!(segment(&rows), PlanSegment::Exited);
        rows.pop();
        rows.extend(tool_round(EXIT_PLAN_MODE, "b", true).into_iter().skip(1));
        assert_eq!(segment(&rows), PlanSegment::Open);
    }

    #[test]
    fn a_prompt_typed_outside_plan_mode_after_the_segment_opened_leaves_none() {
        let rows = [
            json!({"type": "user", "permissionMode": "plan", "message": {"content": "plan this"}}),
            json!({"type": "user", "permissionMode": "default", "message": {"content": "now do it"}}),
        ];
        assert_eq!(segment(&rows), PlanSegment::None);
        assert_eq!(segment(&rows[..1]), PlanSegment::Open);
    }

    #[test]
    fn plan_attachments_and_the_plan_command_decide_first() {
        assert_eq!(segment(&[json!({"type": "attachment", "attachment": {"type": "plan_mode_exit"}})]), PlanSegment::Exited);
        assert_eq!(segment(&[json!({"type": "attachment", "attachment": {"type": "plan_mode_reentry"}})]), PlanSegment::Open);
        assert_eq!(
            segment(&[json!({"type": "user", "message": {"content": "<command-name>/plan</command-name>\n<command-args></command-args>"}})]),
            PlanSegment::Open
        );
    }

    #[test]
    fn plan_and_bypass_are_never_restored_and_default_only_over_a_fallback_auto() {
        assert_eq!(stored_mode_to_restore(Some(&json!("plan")), false, true, "claude-opus-4-1"), None);
        assert_eq!(stored_mode_to_restore(Some(&json!("bypassPermissions")), false, true, "claude-opus-4-1"), None);
        assert_eq!(stored_mode_to_restore(Some(&json!("default")), false, false, "claude-opus-4-1"), None);
        assert_eq!(stored_mode_to_restore(Some(&json!("manual")), false, true, "claude-opus-4-1"), Some(Mode::Manual));
        assert_eq!(stored_mode_to_restore(Some(&json!("acceptEdits")), false, false, "claude-opus-4-1"), Some(Mode::AcceptEdits));
        assert_eq!(stored_mode_to_restore(Some(&json!("acceptEdits")), true, false, "claude-opus-4-1"), None);
        assert_eq!(stored_mode_to_restore(Some(&json!("yolo")), false, false, "claude-opus-4-1"), None);
    }
}
