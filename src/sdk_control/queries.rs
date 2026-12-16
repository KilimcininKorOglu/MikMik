mod auth;
mod cloud;
mod context;
mod dialogs;
mod files;
mod flags;
mod reload;
mod review;
mod ui;

use serde_json::{json, Map, Value};

use super::{ControlError, Registration, Request};
pub(crate) use auth::force_login_method_refusal;

pub use flags::prompt_suggestions_paused;

pub fn handlers() -> Vec<Registration> {
    let mut all = Vec::new();
    all.extend(context::handlers());
    all.extend(dialogs::handlers());
    all.extend(cloud::handlers());
    all.extend(files::handlers());
    all.extend(reload::handlers());
    all.extend(review::handlers());
    all.extend(flags::handlers());
    all.extend(auth::handlers());
    all.extend(ui::handlers());
    all
}

pub(super) fn received(value: Option<&Value>) -> &'static str {
    match value {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    }
}

pub(super) fn invalid_type(expected: &str, value: Option<&Value>) -> String {
    format!("Invalid input: expected {expected}, received {}", received(value))
}

pub(super) fn zod_bool(request: &Request, key: &str) -> Result<bool, String> {
    match request.get(key) {
        Some(Value::Bool(value)) => Ok(*value),
        other => Err(invalid_type("boolean", other)),
    }
}

pub(super) fn zod_string<'a>(request: &'a Request, key: &str) -> Result<&'a str, String> {
    match request.get(key) {
        Some(Value::String(value)) => Ok(value),
        other => Err(invalid_type("string", other)),
    }
}

pub(super) fn zod_opt_string<'a>(request: &'a Request, key: &str) -> Result<Option<&'a str>, String> {
    match request.get(key) {
        None => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        other => Err(invalid_type("string", other)),
    }
}

pub(super) fn zod_opt_bool(request: &Request, key: &str) -> Result<Option<bool>, String> {
    match request.get(key) {
        None => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        other => Err(invalid_type("boolean", other)),
    }
}

pub(super) fn invalid(subtype: &str, message: String) -> ControlError {
    ControlError::new(format!("Invalid {subtype}: {message}"))
}

pub(super) fn object(entries: Vec<(&str, Value)>) -> Value {
    let mut map = Map::new();
    for (key, value) in entries {
        map.insert(key.to_string(), value);
    }
    Value::Object(map)
}

pub(super) fn unavailable_on_connection(subtype: &str) -> ControlError {
    ControlError::coded(format!("{subtype} is not available on this connection"), "unavailable_on_connection")
}

pub(super) fn empty() -> Value {
    json!({})
}
