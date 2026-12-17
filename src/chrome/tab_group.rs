use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use futures_util::future::{BoxFuture, FutureExt, Shared};
use serde_json::{json, Value};

use super::bridge::{Bridge, CallOptions};

const CLOSE_CAP: usize = 50;
const EXIT_BUDGET_MS: u64 = 1_500;
const CALL_TIMEOUT_MS: u64 = 5_000;
const BLANK_PAGES: [&str; 2] = ["chrome://newtab/", "about:blank"];

#[derive(Clone, Debug, PartialEq)]
pub enum Closed {
    Disabled,
    NotConnected,
    NoGroup,
    Kept { tabs: usize },
    Closed { closed: usize, failed: usize },
}

type Close = Shared<BoxFuture<'static, Closed>>;

static IN_FLIGHT: LazyLock<Mutex<HashMap<String, (bool, Close)>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
static REGISTERED: AtomicBool = AtomicBool::new(false);

fn log(message: &str) {
    crate::skills::debug_log_line(&format!("[closeSessionTabGroup] {message}"));
}

fn enabled() -> bool {
    crate::runtime_env::var_os("CLAUDE_CODE_REMOTE_SESSION_ID").is_none()
        && crate::config::growthbook_feature("tengu_chrome_tab_group_close").is_none_or(|value| match value {
            Value::Bool(flag) => flag,
            Value::Null => true,
            Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0 && !n.is_nan()),
            Value::String(text) => !text.is_empty(),
            _ => true,
        })
}

pub fn register() {
    REGISTERED.store(true, Ordering::Relaxed);
}

pub fn close(session: &str, only_if_empty: bool) -> Close {
    close_with(super::permission::binding().map(|root| root.for_session(session)), session, only_if_empty)
}

fn close_with(bridge: Option<Arc<Bridge>>, session: &str, only_if_empty: bool) -> Close {
    if !enabled() {
        return async { Closed::Disabled }.boxed().shared();
    }
    let mut in_flight = IN_FLIGHT.lock().unwrap_or_else(|error| error.into_inner());
    let running = in_flight.get(session).cloned();
    if let Some((running_only_if_empty, running)) = &running {
        if only_if_empty || !running_only_if_empty {
            return running.clone();
        }
    }
    let key = session.to_string();
    let before = running.map(|(_, running)| running);
    let slot = Arc::new(Mutex::new(None::<Close>));
    let mine = slot.clone();
    let close = async move {
        if let Some(before) = before {
            before.await;
        }
        let done = run(bridge, &key, only_if_empty).await;
        let mut in_flight = IN_FLIGHT.lock().unwrap_or_else(|error| error.into_inner());
        let ours = mine.lock().unwrap_or_else(|error| error.into_inner()).clone();
        if let (Some((_, current)), Some(ours)) = (in_flight.get(&key), ours) {
            if current.ptr_eq(&ours) {
                in_flight.remove(&key);
            }
        }
        done
    }
    .boxed()
    .shared();
    *slot.lock().unwrap_or_else(|error| error.into_inner()) = Some(close.clone());
    in_flight.insert(session.to_string(), (only_if_empty, close.clone()));
    tokio::spawn(close.clone());
    close
}

async fn call(bridge: &Arc<Bridge>, tool: &str, args: Value, options: &CallOptions) -> Result<Value, String> {
    match tokio::time::timeout(Duration::from_millis(CALL_TIMEOUT_MS), bridge.call_tool(tool, &args, CALL_TIMEOUT_MS, options)).await {
        Err(_) => Err(format!("Error: {tool} timed out")),
        Ok(Err(super::bridge::CallError::RosterUnavailable | super::bridge::CallError::ConnectionLost)) => {
            Err("Claude in Chrome did not answer in time".into())
        }
        Ok(Err(super::bridge::CallError::Socket(text) | super::bridge::CallError::NoExtension(text) | super::bridge::CallError::Timeout(text, _) | super::bridge::CallError::Disconnected(text))) => {
            Err(format!("Error: {text}"))
        }
        Ok(Ok(answer)) => Ok(answer),
    }
}

fn group_of(answer: &Value) -> Option<(Value, String)> {
    let items = answer.pointer("/result/content").and_then(Value::as_array)?;
    items.iter().find_map(|item| {
        let text = item.get("text").and_then(Value::as_str).filter(|_| item.get("type").and_then(Value::as_str) == Some("text"))?;
        let parsed: Value = serde_json::from_str(text).ok()?;
        parsed.get("availableTabs").and_then(Value::as_array)?;
        Some((parsed.get("tabGroupId").filter(|group| group.is_number())?.clone(), text.to_string()))
    })
}

fn tabs_of(text: &str) -> Option<Vec<(Value, String)>> {
    let parsed: Value = serde_json::from_str(text).ok()?;
    parsed.get("availableTabs")?.as_array()?.iter().map(|tab| {
        Some((tab.get("tabId").filter(|id| id.is_number())?.clone(), tab.get("url")?.as_str()?.to_string()))
    }).collect()
}

fn closed_cleanly(answer: &Value) -> bool {
    let error_ok = match answer.get("error") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => true,
        Some(Value::String(text)) => text.is_empty(),
        _ => false,
    };
    error_ok && answer.get("result").is_some_and(Value::is_object) && answer.pointer("/result/isError") != Some(&Value::Bool(true))
}

async fn run(bridge: Option<Arc<Bridge>>, session: &str, only_if_empty: bool) -> Closed {
    let Some(bridge) = bridge.filter(|bridge| bridge.is_connected()) else {
        log("bridge not connected, skipping");
        return Closed::NotConnected;
    };
    let options = CallOptions { permission_mode: Some("ask".into()), session_scope: Some(session.to_string()), ..CallOptions::default() };
    let (group, tabs) = match call(&bridge, "tabs_context_mcp", json!({"createIfEmpty": false}), &options).await {
        Err(error) => {
            log(&format!("tabs_context_mcp failed: {error}"));
            return Closed::NoGroup;
        }
        Ok(answer) => {
            let Some((group, text)) = group_of(&answer) else {
                log("no group for session");
                return Closed::NoGroup;
            };
            let Some(tabs) = tabs_of(&text) else {
                log(&format!("group {group}: unreadable tab list, keeping it"));
                return Closed::Kept { tabs: 0 };
            };
            (group, tabs)
        }
    };
    if only_if_empty && tabs.iter().any(|(_, url)| !BLANK_PAGES.contains(&url.as_str())) {
        log(&format!("group {group} has content, keeping {} tabs", tabs.len()));
        return Closed::Kept { tabs: tabs.len() };
    }
    if tabs.len() > CLOSE_CAP {
        log(&format!("group {group} holds {} tabs, over the close cap; keeping it", tabs.len()));
        return Closed::Kept { tabs: tabs.len() };
    }
    let options = CallOptions { tab_group: Some(group.clone()), ..options };
    let (mut closed, mut failed) = (0, 0);
    for (tab, _) in tabs.iter().rev() {
        match call(&bridge, "tabs_close_mcp", json!({"tabId": tab}), &options).await {
            Ok(answer) if closed_cleanly(&answer) => closed += 1,
            _ => {
                failed += 1;
                break;
            }
        }
    }
    log(&format!("group {group}: closed {closed}/{} tabs{}", tabs.len(), if failed > 0 { ", stopped at a failed close" } else { "" }));
    Closed::Closed { closed, failed }
}

pub fn session_switched(previous: &str) {
    if REGISTERED.load(Ordering::Relaxed) {
        drop(close(previous, true));
    }
}

pub async fn close_at_exit(session: &str) {
    if !REGISTERED.load(Ordering::Relaxed) {
        return;
    }
    let mut closes: Vec<Close> = IN_FLIGHT.lock().unwrap_or_else(|error| error.into_inner()).values().map(|(_, close)| close.clone()).collect();
    closes.push(close(session, true));
    if tokio::time::timeout(Duration::from_millis(EXIT_BUDGET_MS), futures_util::future::join_all(closes)).await.is_err() {
        log("chrome tab group close timed out at exit");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_and_tabs_read_from_the_context_answer() {
        let text = r#"{"availableTabs":[{"tabId":4,"url":"about:blank"},{"tabId":9,"url":"https://a.test/"}],"tabGroupId":12}"#;
        let answer = json!({"result": {"content": [{"type": "image"}, {"type": "text", "text": text}]}});
        let (group, listed) = group_of(&answer).unwrap();
        assert_eq!(group, json!(12));
        assert_eq!(tabs_of(&listed).unwrap(), vec![(json!(4), "about:blank".to_string()), (json!(9), "https://a.test/".to_string())]);
        assert!(group_of(&json!({"result": {"content": [{"type": "text", "text": r#"{"availableTabs":[]}"#}]}})).is_none());
        assert!(tabs_of(r#"{"availableTabs":[{"tabId":"4","url":"x"}]}"#).is_none());
    }

    #[test]
    fn a_close_counts_only_a_clean_answer() {
        assert!(closed_cleanly(&json!({"result": {"content": []}})));
        assert!(closed_cleanly(&json!({"error": false, "result": {}})));
        assert!(!closed_cleanly(&json!({"result": {"isError": true}})));
        assert!(!closed_cleanly(&json!({"error": {"content": []}, "result": {}})));
        assert!(!closed_cleanly(&json!({})));
    }

    #[tokio::test]
    async fn no_bridge_skips_the_close() {
        assert_eq!(close_with(None, "tab-group-test", true).await, Closed::NotConnected);
    }
}
