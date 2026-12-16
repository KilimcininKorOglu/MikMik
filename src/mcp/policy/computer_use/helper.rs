//! `--computer-use-helper`: 2.1.346's `app-cu-helper` (`stdio_server.rs`,
//! 346 @313,463,483) as newline-delimited JSON-RPC 2.0 on stdin/stdout.
//! It sends raw input to one window of one process; the session that spawns it
//! owns grants, containment and approval. Request and parameter shapes, the
//! `serde` messages and the envelopes were paired against the 2.1.346 helper.
use std::io::{self, BufRead, Write};

use serde::Deserialize;
use serde_json::{json, Map, Value};

pub(super) mod client;

#[derive(Deserialize)]
struct Request {
    #[allow(dead_code)]
    jsonrpc: String,
    id: Value,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Deserialize, Clone, Copy)]
struct Point {
    x: f64,
    y: f64,
}

#[derive(Deserialize, Clone, Copy, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Kind { Click, Rclick, Mclick, Drag, Scroll, Hover, Key, Type }

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "lowercase")]
enum Button { Left, Right, Middle }

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "lowercase")]
enum Modifier { Cmd, Shift, Option, Ctrl, Fn }

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum Route { ForegroundAssist, NoActivation }

// Field order is the 2.1.346 order: serde reports the first missing field in
// declaration order and a sequence must hold exactly these 20 elements.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
struct DispatchRawParams {
    pid: i32,
    window_id: u32,
    win_local_pt: Point,
    kind: Kind,
    button: Option<Button>,
    count: Option<u32>,
    modifiers: Option<Vec<Modifier>>,
    to_win_local_pt: Option<Point>,
    via_win_local_pts: Option<Vec<Point>>,
    dx: Option<f64>,
    dy: Option<f64>,
    ticks: Option<u32>,
    key_name: Option<String>,
    text: Option<String>,
    type_budget_ms: Option<u64>,
    focused_target: Option<bool>,
    part_of_text_write: Option<bool>,
    native_mouse_variant: Option<bool>,
    chromium_mouse_route: Option<Route>,
    debug: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BringWindowToActiveSpaceParams {
    pid: i32,
    window_id: u32,
    dry_run: Option<bool>,
    debug: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WakeChromiumCompositorParams {
    pid: i32,
    window_id: u32,
    debug: Option<bool>,
}

#[derive(Deserialize, Clone, Copy, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Phase { Begin, Check, End, Repair }

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)]
struct KeyWindowSpoofParams {
    pid: i32,
    window_id: u32,
    phase: Phase,
    pressed: Option<bool>,
}

pub(crate) fn serve() -> i32 {
    if !cfg!(target_os = "macos") {
        eprintln!("computer use input is not supported here");
        return 1;
    }
    // The WindowServer connection and SkyLight lookups `probe` needs are made
    // while the client is still reading the banner (both are once per process).
    std::thread::spawn(|| super::session::native_call("helper.warm", Value::Null));
    eprintln!("[app-cu-helper] ready pid={}", std::process::id());
    let mut output = io::stdout().lock();
    for line in io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let reply = handle(&line, &super::session::native_call);
        if writeln!(output, "{reply}").and_then(|()| output.flush()).is_err() {
            break;
        }
    }
    0
}

fn reply(id: Value, result: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":result})
}

fn failure(id: Value, code: i64, message: String, reason: Option<&str>) -> Value {
    let mut error = json!({"code":code,"message":message});
    if let Some(reason) = reason {
        error["data"] = json!({"code":reason});
    }
    json!({"jsonrpc":"2.0","id":id,"error":error})
}

/// 2.1.346 reads `params` into a `serde_json::Value` without `preserve_order`,
/// so fields are visited in sorted order and the first bad one is reported.
fn sorted(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<_> = map.into_iter().collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            Value::Object(entries.into_iter().map(|(k, v)| (k, sorted(v))).collect())
        }
        Value::Array(items) => Value::Array(items.into_iter().map(sorted).collect()),
        other => other,
    }
}

type Native<'a> = &'a dyn Fn(&str, Value) -> anyhow::Result<Value>;

fn handle(line: &str, native: Native) -> Value {
    let request = match serde_json::from_str::<Request>(line) {
        Ok(request) => request,
        Err(error) => return failure(Value::Null, -32700, format!("parse error: {error}"), None),
    };
    let Request { id, method, params, .. } = request;
    macro_rules! params {
        ($ty:ty) => {
            match serde_json::from_value::<$ty>(sorted(params)) {
                Ok(params) => params,
                Err(error) => return failure(id, -32602, format!("invalid {method} params: {error}"), Some("invalid_params")),
            }
        };
    }
    let result = match method.as_str() {
        "probe" => probe(native),
        "dispatchRaw" => dispatch_raw(params!(DispatchRawParams), native),
        "bringWindowToActiveSpace" => {
            let p = params!(BringWindowToActiveSpaceParams);
            let answer = native("helper.bringWindowToActiveSpace", json!({"pid":p.pid,"windowId":p.window_id,"dryRun":p.dry_run == Some(true)}));
            let answer = answer.unwrap_or_else(|_| json!({"code":"internal"}));
            let mut out = ordered(&answer, &[("moved", json!(false)), ("alreadyHere", json!(false))], &["code"]);
            if p.debug == Some(true) {
                out.insert("debugFields".into(), json!({"hostPid": parent_pid()}));
            }
            Value::Object(out)
        }
        "wakeChromiumCompositor" => {
            let p = params!(WakeChromiumCompositorParams);
            let answer = native("helper.wakeChromiumCompositor", json!({"pid":p.pid,"windowId":p.window_id})).unwrap_or_default();
            let mut out = ordered(&answer, &[("woke", json!(false))], &[]);
            if p.debug == Some(true) {
                out.insert("debugFields".into(), json!({}));
            }
            Value::Object(out)
        }
        "keyWindowSpoof" => {
            let p = params!(KeyWindowSpoofParams);
            let phase = match p.phase { Phase::Begin => "begin", Phase::Check => "check", Phase::End => "end", Phase::Repair => "repair" };
            let answer = native("helper.keyWindowSpoof", json!({"pid":p.pid,"windowId":p.window_id,"phase":phase})).unwrap_or_default();
            Value::Object(ordered(&answer, &[("applied", json!(false))], &["skipReason", "activated", "endedByHelperAtEpochMs"]))
        }
        "keyFocusTransferRefusal" => {
            let answer = native("helper.keyFocusTransferRefusal", Value::Null).unwrap_or_default();
            Value::Object(ordered(&answer, &[], &["refusal"]))
        }
        _ => return failure(id, -32601, format!("method not found: {method}"), None),
    };
    reply(id, result)
}

fn parent_pid() -> i32 {
    #[cfg(unix)]
    // SAFETY: getppid has no preconditions.
    return unsafe { libc::getppid() };
    #[cfg(not(unix))]
    0
}

/// Copies the native answer in the 2.1.346 field order: `required` keys with
/// their defaults, then each `optional` key that is present.
fn ordered(answer: &Value, required: &[(&str, Value)], optional: &[&str]) -> Map<String, Value> {
    let mut out = Map::new();
    for (key, default) in required {
        out.insert((*key).into(), answer.get(*key).cloned().unwrap_or_else(|| default.clone()));
    }
    for key in optional {
        if let Some(value) = answer.get(*key) {
            out.insert((*key).into(), value.clone());
        }
    }
    out
}

fn probe(native: Native) -> Value {
    let answer = native("helper.probe", Value::Null).unwrap_or_default();
    let mut out = ordered(&answer, &[
        ("skylight", json!(false)), ("skylightVerified", json!(false)), ("authEnvelope", json!(false)),
        ("focusWithoutRaise", json!(false)), ("axGetWindow", json!(false)), ("axTrusted", json!(false)), ("os", json!("")),
    ], &[]);
    let mut symbols: Vec<_> = answer["symbols"].as_object().into_iter().flatten().map(|(k, v)| (k.clone(), v.clone())).collect();
    symbols.sort_by(|a, b| a.0.cmp(&b.0));
    out.insert("symbols".into(), Value::Object(symbols.into_iter().collect()));
    Value::Object(out)
}

fn flags(modifiers: &[Modifier]) -> u64 {
    modifiers.iter().fold(0, |flags, modifier| flags | match modifier {
        Modifier::Cmd => 1 << 20, Modifier::Shift => 1 << 17, Modifier::Option => 1 << 19,
        Modifier::Ctrl => 1 << 18, Modifier::Fn => 1 << 23,
    })
}

fn dispatch_raw(p: DispatchRawParams, native: Native) -> Value {
    let point = |pt: Point| json!({"x":pt.x,"y":pt.y});
    let kind = match p.kind {
        Kind::Click => "click", Kind::Rclick => "rclick", Kind::Mclick => "mclick", Kind::Drag => "drag",
        Kind::Scroll => "scroll", Kind::Hover => "hover", Kind::Key => "key", Kind::Type => "type",
    };
    let mut event = json!({"pid":p.pid,"windowId":p.window_id,"kind":kind,"winLocalPt":point(p.win_local_pt),
        "flags":flags(p.modifiers.as_deref().unwrap_or_default())});
    if let Some(button) = p.button {
        event["button"] = json!(match button { Button::Left => "left", Button::Right => "right", Button::Middle => "middle" });
    }
    if let Some(count) = p.count { event["count"] = json!(count); }
    if let Some(to) = p.to_win_local_pt { event["toWinLocalPt"] = point(to); }
    if let Some(via) = &p.via_win_local_pts { event["viaWinLocalPts"] = via.iter().map(|pt| point(*pt)).collect(); }
    if let Some(dx) = p.dx { event["dx"] = json!(dx); }
    if let Some(dy) = p.dy { event["dy"] = json!(dy); }
    if let Some(ticks) = p.ticks { event["ticks"] = json!(ticks); }
    if let Some(text) = &p.text { event["text"] = json!(text); }
    if let Some(budget) = p.type_budget_ms { event["typeBudgetMs"] = json!(budget); }
    let unmapped = p.kind == Kind::Key && match p.key_name.as_deref() {
        Some(name) => match super::session::raw_key_code(name) {
            Some(code) => { event["keyCode"] = json!(code); false }
            None => true,
        },
        None => false,
    };
    let answer = if unmapped { json!({"code":"invalid_params"}) } else { native("helper.dispatchRaw", event).unwrap_or_else(|_| json!({"code":"internal"})) };
    let mut out = ordered(&answer, &[("delivered", json!(false)), ("path", json!("unavailable"))], &["code", "charsDelivered"]);
    if p.debug == Some(true) {
        let fields = match answer.get("code") {
            Some(code) if answer["delivered"] != true => json!({"blockedReason":code}),
            _ => json!({}),
        };
        out.insert("debugFields".into(), fields);
    }
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn run(lines: &[&str]) -> (Vec<Value>, Vec<(String, Value)>) {
        let calls = RefCell::new(Vec::new());
        let native = |method: &str, args: Value| -> anyhow::Result<Value> {
            calls.borrow_mut().push((method.to_owned(), args));
            Ok(match method {
                "helper.dispatchRaw" => json!({"code":"window_gone"}),
                "helper.keyWindowSpoof" => json!({"applied":false,"skipReason":"not_held"}),
                "helper.bringWindowToActiveSpace" => json!({"alreadyHere":false,"code":"owner_mismatch","moved":false}),
                "helper.probe" => json!({"os":"v","skylight":true,"symbols":{"b":true,"A":true,"_c":false}}),
                _ => json!({}),
            })
        };
        let replies = lines.iter().map(|line| handle(line, &native)).collect();
        (replies, calls.into_inner())
    }

    #[test]
    fn computer_use_helper_envelopes_match_the_reference_helper() {
        let (replies, calls) = run(&[
            r#"{"jsonrpc":"2.0","id":1,"method":"bench/nope","params":{}}"#,
            "not json",
            r#"{"id": 7, "method": "bench/nope", "params": {}}"#,
            r#"{"jsonrpc":"2.0","method":"probe"}"#,
            r#"{"jsonrpc":"2.0","id":"s5","method":"dispatchRaw","params":{}}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"dispatchRaw","params":{"pid":1}}"#,
            r#"{"jsonrpc":"2.0","id":3,"method":"dispatchRaw","params":{"pid":1,"windowId":0}}"#,
            r#"{"jsonrpc":"2.0","id":4,"method":"dispatchRaw","params":{"pid":1,"windowId":0,"winLocalPt":{"x":1,"y":1}}}"#,
            r#"{"jsonrpc":"2.0","id":5,"method":"dispatchRaw","params":[1]}"#,
            r#"{"jsonrpc":"2.0","id":6,"method":"dispatchRaw","params":{"pid":1,"windowId":0,"winLocalPt":{"x":1,"y":1},"kind":"hover","dx":"x","debug":"x"}}"#,
            r#"{"jsonrpc":"2.0","id":7,"method":"keyWindowSpoof"}"#,
            r#"{"jsonrpc":"2.0","id":8,"method":"keyWindowSpoof","params":{"pid":1,"windowId":0,"phase":"bogus"}}"#,
            r#"{"jsonrpc":"2.0","id":9,"method":"dispatchRaw","params":{"pid":1,"windowId":0,"winLocalPt":{"x":1,"y":1},"kind":"hover","chromiumMouseRoute":"x"}}"#,
        ]);
        assert!(calls.is_empty());
        let messages: Vec<_> = replies.iter().map(|r| r["error"]["message"].as_str().unwrap().to_owned()).collect();
        assert_eq!(messages, [
            "method not found: bench/nope",
            "parse error: expected ident at line 1 column 2",
            "parse error: missing field `jsonrpc` at line 1 column 47",
            "parse error: missing field `id` at line 1 column 34",
            "invalid dispatchRaw params: missing field `pid`",
            "invalid dispatchRaw params: missing field `windowId`",
            "invalid dispatchRaw params: missing field `winLocalPt`",
            "invalid dispatchRaw params: missing field `kind`",
            "invalid dispatchRaw params: invalid length 1, expected struct DispatchRawParams with 20 elements",
            "invalid dispatchRaw params: invalid type: string \"x\", expected a boolean",
            "invalid keyWindowSpoof params: invalid type: null, expected struct KeyWindowSpoofParams",
            "invalid keyWindowSpoof params: unknown variant `bogus`, expected one of `begin`, `check`, `end`, `repair`",
            "invalid dispatchRaw params: unknown variant `x`, expected `foreground_assist` or `no_activation`",
        ]);
        assert_eq!(replies[0].to_string(), r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"method not found: bench/nope"}}"#);
        assert_eq!(replies[1]["id"], Value::Null);
        assert_eq!(replies[1]["error"]["code"], -32700);
        assert_eq!(replies[4].to_string(), r#"{"jsonrpc":"2.0","id":"s5","error":{"code":-32602,"message":"invalid dispatchRaw params: missing field `pid`","data":{"code":"invalid_params"}}}"#);
    }

    #[test]
    fn computer_use_helper_results_keep_the_reference_field_order() {
        let (replies, calls) = run(&[
            r#"{"jsonrpc":"2.0","id":1,"method":"dispatchRaw","params":{"pid":99991,"windowId":0,"winLocalPt":{"x":1,"y":1},"kind":"hover","debug":true}}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"dispatchRaw","params":{"pid":99991,"windowId":0,"winLocalPt":{"x":1,"y":1},"kind":"key","keyName":"no-such-key"}}"#,
            r#"{"jsonrpc":"2.0","id":3,"method":"bringWindowToActiveSpace","params":{"pid":99991,"windowId":0}}"#,
            r#"{"jsonrpc":"2.0","id":4,"method":"keyWindowSpoof","params":{"pid":99991,"windowId":0,"phase":"check"}}"#,
            r#"{"jsonrpc":"2.0","id":5,"method":"probe","params":{"x":1}}"#,
        ]);
        assert_eq!(replies[0]["result"].to_string(), r#"{"delivered":false,"path":"unavailable","code":"window_gone","debugFields":{"blockedReason":"window_gone"}}"#);
        assert_eq!(replies[1]["result"].to_string(), r#"{"delivered":false,"path":"unavailable","code":"invalid_params"}"#);
        assert_eq!(replies[2]["result"].to_string(), r#"{"moved":false,"alreadyHere":false,"code":"owner_mismatch"}"#);
        assert_eq!(replies[3]["result"].to_string(), r#"{"applied":false,"skipReason":"not_held"}"#);
        assert_eq!(replies[4]["result"].to_string(), r#"{"skylight":true,"skylightVerified":false,"authEnvelope":false,"focusWithoutRaise":false,"axGetWindow":false,"axTrusted":false,"os":"v","symbols":{"A":true,"_c":false,"b":true}}"#);
        assert_eq!(calls.iter().map(|c| c.0.as_str()).collect::<Vec<_>>(), ["helper.dispatchRaw", "helper.bringWindowToActiveSpace", "helper.keyWindowSpoof", "helper.probe"]);
        assert_eq!(calls[0].1["flags"], 0);
    }
}
