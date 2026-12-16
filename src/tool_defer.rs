use std::sync::Mutex;

use serde_json::{json, Value};

#[derive(Debug, Clone)]
pub struct Deferred {
    pub id: String,
    pub name: String,
    pub input: Value,
}

static PENDING: Mutex<Option<Deferred>> = Mutex::new(None);
static REPORTED: Mutex<Option<Deferred>> = Mutex::new(None);

pub fn set(deferred: Deferred) {
    *PENDING.lock().unwrap_or_else(|poison| poison.into_inner()) = Some(deferred);
}

pub fn pending() -> bool {
    PENDING.lock().unwrap_or_else(|poison| poison.into_inner()).is_some()
}

pub fn settle() -> Option<Deferred> {
    let deferred = PENDING.lock().unwrap_or_else(|poison| poison.into_inner()).take()?;
    *REPORTED.lock().unwrap_or_else(|poison| poison.into_inner()) = Some(deferred.clone());
    Some(deferred)
}

pub fn take_reported() -> Option<Deferred> {
    REPORTED.lock().unwrap_or_else(|poison| poison.into_inner()).take()
}

pub fn record(deferred: &Deferred, permission_mode: &str) -> Value {
    json!({
        "type": "hook_deferred_tool",
        "toolUseID": deferred.id,
        "toolName": deferred.name,
        "toolInput": deferred.input,
        "hookName": "settings",
        "hookEvent": "PreToolUse",
        "permissionMode": permission_mode,
    })
}

pub fn result_field(deferred: &Deferred) -> Value {
    json!({"id": deferred.id, "name": deferred.name, "input": deferred.input})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_settled_call_is_reported_once() {
        set(Deferred { id: "t1".into(), name: "Bash".into(), input: json!({"command": "x"}) });
        assert!(pending());
        let deferred = settle().unwrap();
        assert!(!pending());
        assert_eq!(result_field(&deferred), json!({"id": "t1", "name": "Bash", "input": {"command": "x"}}));
        assert_eq!(take_reported().map(|d| d.id), Some("t1".to_string()));
        assert!(take_reported().is_none());
        assert_eq!(record(&deferred, "default")["hookName"], "settings");
    }
}
