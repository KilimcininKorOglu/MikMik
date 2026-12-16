mod cwd;
pub mod interrupt;
pub mod lifecycle;
mod mode;
mod rewind;
mod settings;
mod tasks;
mod title;

use serde_json::{json, Value};

use super::{ControlError, Ctx, HandlerResult, Mode, Registration, Reply, Request};
use crate::handler;

pub use interrupt::{last_turn_stopped, take_interrupt};
pub(crate) use mode::{bypass_refusal, hook_refusal};
pub use mode::switching;
pub(crate) use rewind::rewind_hosted;
pub(crate) use settings::{flag_layer, refusal as flag_settings_refusal};

pub fn handlers() -> Vec<Registration> {
    vec![
        // The turn-racing requests answer while a turn runs.
        ("interrupt", handler!(interrupt::interrupt), Mode::Detached),
        ("end_session", handler!(interrupt::end_session), Mode::Ordered),
        ("cancel_async_message", handler!(interrupt::cancel_async_message), Mode::Ordered),
        ("update_queued_message", handler!(interrupt::update_queued_message), Mode::Ordered),
        ("poll_event", handler!(interrupt::poll_event), Mode::Ordered),
        ("set_permission_mode", handler!(mode::set_permission_mode), Mode::Ordered),
        ("set_proactivity_level", handler!(mode::set_proactivity_level), Mode::Ordered),
        ("set_model", handler!(mode::set_model), Mode::Detached),
        ("set_max_thinking_tokens", handler!(mode::set_max_thinking_tokens), Mode::Ordered),
        ("set_cwd", handler!(cwd::set_cwd), Mode::Ordered),
        ("claim_session", handler!(cwd::claim_session), Mode::Ordered),
        ("rename_session", handler!(title::rename_session), Mode::Ordered),
        ("generate_session_title", handler!(title::generate_session_title), Mode::Detached),
        ("get_binary_version", handler!(get_binary_version), Mode::Ordered),
        ("apply_flag_settings", handler!(settings::apply_flag_settings), Mode::Ordered),
        ("get_settings", handler!(settings::get_settings), Mode::Ordered),
        ("update_settings", handler!(settings::update_settings), Mode::Ordered),
        ("get_hooks_listing", handler!(settings::get_hooks_listing), Mode::Ordered),
        ("list_permission_rules", handler!(settings::list_permission_rules), Mode::Ordered),
        ("rewind_files", handler!(rewind::rewind_files), Mode::Ordered),
        ("rewind_conversation", handler!(rewind::rewind_conversation), Mode::DetachedIf(|request| request.get("interrupt_if_running") == Some(&Value::Bool(true)))),
        ("fork_conversation", handler!(rewind::fork_conversation), Mode::Ordered),
        ("seed_read_state", handler!(rewind::seed_read_state), Mode::Ordered),
        ("stop_task", handler!(tasks::stop_task), Mode::Ordered),
        ("background_tasks", handler!(tasks::background_tasks), Mode::Ordered),
        ("get_task_output", handler!(tasks::get_task_output), Mode::Detached),
        ("send_task_message", handler!(tasks::send_task_message), Mode::Ordered),
        ("start_shell_task", handler!(tasks::start_shell_task), Mode::Ordered),
        ("prefetch_attachments", handler!(tasks::prefetch_attachments), Mode::Ordered),
        ("mcp_tasks_changed", handler!(tasks::mcp_tasks_changed), Mode::Ordered),
        ("set_attached_project", handler!(tasks::set_attached_project), Mode::Ordered),
        ("set_spend_tags", handler!(tasks::set_spend_tags), Mode::Ordered),
        ("get_spend_tags", handler!(tasks::get_spend_tags), Mode::Ordered),
    ]
}

const OLDEST_DESKTOP_SDK: &str = "0.3.280";
const LAUNCHER_SIGN_IN_GUARDS: [&str; 3] = ["unread_settings_end_the_start", "refusals_as_first_listed", "redirect_check_kept"];

async fn get_binary_version(_ctx: Ctx, _request: Request) -> HandlerResult {
    Ok(Reply::body(json!({
        "version": crate::config::VERSION,
        "buildTime": crate::config::BUILD_TIME,
        "oldestDesktopSdk": OLDEST_DESKTOP_SDK,
        "launcherSignInGuards": LAUNCHER_SIGN_IN_GUARDS,
    })))
}

fn js_typeof(value: Option<&Value>) -> &'static str {
    match value {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Array(_)) => "an array",
        Some(Value::Object(_)) => "object",
        Some(Value::String(_)) => "string",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
    }
}

fn is_integer(value: &Value) -> bool {
    match value {
        Value::Number(number) => number.is_i64() || number.is_u64() || number.as_f64().is_some_and(|float| float.is_finite() && float.fract() == 0.0),
        _ => false,
    }
}

fn error(message: impl Into<String>) -> ControlError {
    ControlError::new(message)
}

fn fail<T>(message: impl Into<String>) -> Result<T, ControlError> {
    Err(error(message))
}
