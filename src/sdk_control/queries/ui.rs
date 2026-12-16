use crate::util::ValueExt;
use std::sync::Mutex;

use serde_json::{json, Map, Value};

use crate::handler;
use super::invalid_type;
use crate::sdk_control::{ControlError, Ctx, HandlerResult, Mode, Registration, Reply, Request};

const SURFACES: [&str; 3] = ["desktop", "mobile", "vscode"];
const ANSWERS: [&str; 7] =
    ["ui_copy", "ui_view", "ui_prompt_read", "ui_prompt_fill", "ui_prompt_paint", "ui_prompt_suggest", "ui_read_selection"];
const DRAWS: [&str; 9] = ["Theme", "ClientFocus", "Input", "PartCell", "Placed", "Progress", "Select", "Shader", "Audio"];
const SITES: [&str; 21] = [
    "AskUserQuestion", "UserMessage", "AssistantMessage", "ToolUse", "ToolResult", "ToolGroup", "ToolProgress",
    "CommandOutput", "Spinner", "TurnDuration", "InfoNotice", "SessionMode", "PromptHint", "AbovePrompt", "BesidePrompt",
    "AgentRow", "ContextMenu", "Pane", "Placed", "Annotation", "Theme",
];
const REBUILT: [&str; 9] =
    ["UserMessage", "AssistantMessage", "ToolUse", "ToolResult", "ToolGroup", "CommandOutput", "TurnDuration", "InfoNotice", "Placed"];
const MAX_SAFE: f64 = 9007199254740991.0;

pub fn handlers() -> Vec<Registration> {
    vec![
        ("ui_attach", handler!(ui_attach), Mode::Ordered),
        ("ui_detach", handler!(ui_detach), Mode::Ordered),
        ("ui_render", handler!(ui_render), Mode::Ordered),
        ("ui_press", handler!(ui_press), Mode::Ordered),
        ("ui_input", handler!(ui_input), Mode::Ordered),
        ("ui_select", handler!(ui_select), Mode::Ordered),
        ("ui_panes", handler!(ui_panes), Mode::Ordered),
        ("ui_pane_show", handler!(ui_pane_show), Mode::Ordered),
        ("ui_pane_focus", handler!(ui_pane_focus), Mode::Ordered),
        ("ui_close", handler!(ui_close), Mode::Ordered),
        ("ui_scroll", handler!(ui_scroll), Mode::Ordered),
        ("ui_focus", handler!(ui_focus), Mode::Ordered),
        ("ui_prompt_edit", handler!(ui_prompt_edit), Mode::Ordered),
        ("ui_prompt_autocomplete", handler!(ui_prompt_autocomplete), Mode::Ordered),
        ("ui_client_module", handler!(ui_client_module), Mode::Ordered),
        ("ui_client_press", handler!(ui_client_press), Mode::Ordered),
        ("ui_message", handler!(ui_message), Mode::Ordered),
        ("ui_client_fault", handler!(ui_client_fault), Mode::Ordered),
    ]
}

fn is_int(value: &Value) -> bool {
    match value {
        Value::Number(number) => {
            if let Some(int) = number.as_i64() {
                (int as f64).abs() <= MAX_SAFE
            } else if let Some(uint) = number.as_u64() {
                (uint as f64) <= MAX_SAFE
            } else {
                number.as_f64().is_some_and(|float| float.fract() == 0.0 && float.abs() <= MAX_SAFE)
            }
        }
        _ => false,
    }
}

fn int_value(value: &Value) -> Option<i64> {
    if !is_int(value) {
        return None;
    }
    value.as_i64().or_else(|| value.as_f64().map(|float| float as i64))
}

fn non_negative_int(value: &Value) -> bool {
    int_value(value).is_some_and(|int| int >= 0)
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn string_max(value: &Value, max: usize) -> bool {
    value.as_str().is_some_and(|text| utf16_len(text) <= max)
}

fn safe_id(value: &Value) -> bool {
    value.as_str().is_some_and(|text| {
        (1..=64).contains(&text.len()) && text.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    })
}

fn pane_id(value: &Value) -> bool {
    value.as_str().is_some_and(|text| {
        (1..=64).contains(&text.len()) && text.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    })
}

fn one_of(value: &Value, options: &[&str]) -> bool {
    value.as_str().is_some_and(|text| options.contains(&text))
}

fn optional(request: &Request, key: &str, check: impl Fn(&Value) -> bool) -> bool {
    request.get(key).map_or(true, check)
}

fn viewport_ok(value: &Value) -> bool {
    let Some(map) = value.as_object() else { return false };
    let positive = |key: &str| map.get(key).and_then(int_value).is_some_and(|int| int > 0);
    positive("columns") && positive("rows") && map.get("isFullscreen").map_or(true, Value::is_boolean)
}

fn keyed_ok(value: &Value) -> bool {
    let Some(map) = value.as_object() else { return false };
    map.get("plugin").is_some_and(|value| string_max(value, 256))
        && map.get("key").is_some_and(|value| string_max(value, 256))
        && map.get("top").is_some_and(non_negative_int)
        && map.get("bottom").is_some_and(non_negative_int)
}

fn keyed_list_ok(value: &Value) -> bool {
    value.as_array().is_some_and(|list| list.len() <= 512 && list.iter().all(keyed_ok))
}

fn on_screen_ok(value: &Value) -> bool {
    if value.is_null() {
        return true;
    }
    let Some(map) = value.as_object() else { return false };
    let (Some(first), Some(last), Some(of)) = (
        map.get("first").and_then(int_value).filter(|int| *int >= 0),
        map.get("last").and_then(int_value).filter(|int| *int >= 0),
        map.get("of").and_then(int_value).filter(|int| *int > 0),
    ) else {
        return false;
    };
    first <= last && last < of
}

fn surface_ok(value: &Value) -> bool {
    one_of(value, &SURFACES)
}

struct Client {
    id: String,
    surface: String,
    is_fullscreen: Option<bool>,
    answers: Option<Vec<String>>,
    draws: Option<Vec<String>>,
}

static ROSTER: Mutex<Vec<Client>> = Mutex::new(Vec::new());

fn surfaces(roster: &[Client]) -> Vec<Value> {
    let mut seen: Vec<&str> = Vec::new();
    for client in roster {
        if !seen.contains(&client.surface.as_str()) {
            seen.push(&client.surface);
        }
    }
    seen.into_iter().map(|surface| json!(surface)).collect()
}

fn default_client(surface: &str) -> String {
    format!("{surface}:default")
}

fn system_frame(ctx: &Ctx, subtype: &str, fields: Value) -> Value {
    let mut frame = json!({ "type": "system", "subtype": subtype });
    if let (Some(map), Some(extra)) = (frame.as_object_mut(), fields.as_object()) {
        for (key, value) in extra {
            map.insert(key.clone(), value.clone());
        }
    }
    frame["uuid"] = json!(uuid::Uuid::new_v4().to_string());
    frame["session_id"] = json!(ctx.rt.current_conversation_id().unwrap_or_default());
    frame
}

fn panes_frame(ctx: &Ctx) -> Value {
    system_frame(ctx, "ui_panes", json!({ "panes": [], "shown_id": null, "focused_id": null, "focus_requested_id": null }))
}

fn refusal(message: &str) -> ControlError {
    ControlError::new(message)
}

fn attach_refusal() -> String {
    let answers = ANSWERS.iter().map(|name| format!("\"{name}\"")).collect::<Vec<_>>().join(", ");
    format!(
        "ui_attach: surface must be \"desktop\", \"mobile\" or \"vscode\", client_id 1-64 of letters, digits, . _ - (the colon is the engine's), viewport (when given) positive integer columns and rows with isFullscreen (when given) a boolean, answers (when given) a list of {answers}, and draws (when given) a list of at most 16 names of at most 64 characters (\"Theme\", \"ClientFocus\", \"Input\", \"Progress\", \"Select\" and \"Shader\" are the ones known; another is ignored), with later_answers (when given) a boolean"
    )
}

async fn ui_attach(ctx: Ctx, request: Request) -> HandlerResult {
    let valid = request.get("surface").is_some_and(surface_ok)
        && request.get("client_id").is_some_and(safe_id)
        && optional(&request, "viewport", viewport_ok)
        && optional(&request, "answers", |value| {
            value.as_array().is_some_and(|list| list.len() <= ANSWERS.len() && list.iter().all(|item| one_of(item, &ANSWERS)))
        })
        && optional(&request, "draws", |value| {
            value.as_array().is_some_and(|list| list.len() <= 16 && list.iter().all(|item| string_max(item, 64)))
        })
        && optional(&request, "later_answers", Value::is_boolean);
    if !valid {
        return Err(refusal(&attach_refusal()));
    }
    let surface = request["surface"].as_str().unwrap_or_default().to_string();
    let client_id = request["client_id"].as_str().unwrap_or_default().to_string();
    let fullscreen = request.get("viewport").map(|viewport| viewport.bool_at("isFullscreen"));
    let answers: Option<Vec<String>> = request.array_at("answers")
        .map(|list| list.iter().filter_map(|item| item.as_str().map(str::to_string)).collect());
    let draws: Option<Vec<String>> = request.array_at("draws").map(|list| {
        let mut kept: Vec<String> = Vec::new();
        for name in list.iter().filter_map(Value::as_str).filter(|name| DRAWS.contains(name)) {
            if !kept.iter().any(|seen| seen == name) {
                kept.push(name.to_string());
            }
        }
        kept
    });

    let mut roster = ROSTER.lock().unwrap_or_else(|error| error.into_inner());
    let existing = roster.iter().position(|client| client.id == client_id);
    let mut has_new_field = false;
    let at = match existing {
        Some(at) => {
            let before = roster[at].draws.clone().unwrap_or_default();
            has_new_field = draws.iter().flatten().any(|name| {
                let wanted = name == "Shader"
                    || (name == "ClientFocus" && surface == "desktop")
                    || (surface == "mobile" && matches!(name.as_str(), "Input" | "Select" | "Progress"));
                wanted && !before.contains(name)
            });
            at
        }
        None => {
            roster.push(Client { id: client_id.clone(), surface: surface.clone(), is_fullscreen: None, answers: None, draws: None });
            roster.len() - 1
        }
    };
    let client = &mut roster[at];
    if let Some(fullscreen) = fullscreen {
        client.is_fullscreen = fullscreen;
    }
    if answers.is_some() {
        client.answers = answers;
    }
    if draws.is_some() {
        client.draws = draws;
    }
    let fullscreen_known = client.is_fullscreen.is_some();
    let mut reply = Reply::body(json!({ "surfaces": surfaces(&roster) }));
    drop(roster);
    if has_new_field {
        reply = reply.with_after(system_frame(&ctx, "ui_invalidate", json!({ "event": "ui.render" })));
    }
    if fullscreen_known {
        reply = reply.with_after(panes_frame(&ctx));
    }
    Ok(reply)
}

async fn ui_detach(_ctx: Ctx, request: Request) -> HandlerResult {
    if !request.get("client_id").is_some_and(safe_id) {
        return Err(refusal("ui_detach: client_id must be 1-64 of letters, digits, . _ - (the colon is the engine's)"));
    }
    let client_id = request["client_id"].as_str().unwrap_or_default();
    let mut roster = ROSTER.lock().unwrap_or_else(|error| error.into_inner());
    let before = roster.len();
    roster.retain(|client| client.id != client_id);
    let detached = roster.len() != before;
    Ok(Reply::body(json!({ "detached": detached, "surfaces": surfaces(&roster) })))
}

const RENDER_REFUSAL: &str = "ui_render: surface must be \"desktop\", \"mobile\" or \"vscode\", component a render site name (a scene is Theme under instance_id backdrop, not Backdrop), instance_id a string, props an object, client_id (when given) 1-64 safe characters, viewport (when given) positive integer columns and rows with isFullscreen (when given) a boolean, and on_screen (when given) null or integers first <= last < of";

fn render_refused(component: &str, surface: &str) -> bool {
    component == "Annotation" || (matches!(component, "BesidePrompt" | "CommandRow") && surface != "desktop")
}

async fn ui_render(_ctx: Ctx, request: Request) -> HandlerResult {
    let valid = request.get("surface").is_some_and(surface_ok)
        && optional(&request, "client_id", safe_id)
        && request.get("component").is_some_and(|value| one_of(value, &SITES) || value.as_str() == Some("CommandRow"))
        && optional(&request, "liveReply", Value::is_boolean)
        && request.get("instance_id").is_some_and(Value::is_string)
        && request.get("props").is_some_and(Value::is_object)
        && optional(&request, "viewport", viewport_ok)
        && optional(&request, "on_screen", on_screen_ok)
        && optional(&request, "content_rows", non_negative_int)
        && optional(&request, "keyed", keyed_list_ok);
    let component = request.str_at("component").unwrap_or_default();
    let surface = request.str_at("surface").unwrap_or_default();
    if !valid || render_refused(component, surface) {
        return Err(refusal(RENDER_REFUSAL));
    }
    let client_id = request.str_at("client_id").map(str::to_string).unwrap_or_else(|| default_client(surface));
    {
        let mut roster = ROSTER.lock().unwrap_or_else(|error| error.into_inner());
        if !roster.iter().any(|client| client.id == client_id) {
            let is_fullscreen = request.get("viewport").and_then(|viewport| viewport.get("isFullscreen")).and_then(Value::as_bool);
            roster.push(Client { id: client_id, surface: surface.to_string(), is_fullscreen, answers: None, draws: None });
        }
    }
    let props = drawn_props(
        component,
        request.str_at("instance_id").unwrap_or_default(),
        request["props"].as_object().cloned().unwrap_or_default(),
        request.get("on_screen"),
    );
    Ok(Reply::body(json!({
        "tree": { "type": "engine", "ref": 0 },
        "props": props,
        "rewritten": false,
        "hooked": component == "Theme",
        "drawn_by": [],
    })))
}

fn drawn_props(component: &str, instance_id: &str, props: Map<String, Value>, on_screen: Option<&Value>) -> Value {
    if matches!(component, "Theme" | "AgentRow" | "CommandRow" | "ContextMenu") {
        return json!({});
    }
    let mut props = props;
    if matches!(component, "ToolUse" | "ToolResult") && !props.get("tool_use_id").is_some_and(Value::is_string) {
        props.insert("tool_use_id".into(), json!(instance_id));
    }
    let original = props.clone();
    if REBUILT.contains(&component) {
        props.remove("onScreen");
        props.remove("annotations");
        props.remove("isStreaming");
        if let Some(on_screen) = on_screen {
            props.insert("onScreen".into(), on_screen.clone());
        }
        if component == "AssistantMessage" && original.get("annotations").is_some_and(Value::is_array) {
            props.insert("annotations".into(), json!([]));
            if let Some(streaming) = original.get("isStreaming").filter(|value| value.is_boolean()) {
                props.insert("isStreaming".into(), streaming.clone());
            }
        }
    }
    Value::Object(props)
}

async fn ui_press(_ctx: Ctx, request: Request) -> HandlerResult {
    let valid = request.get("plugin").is_some_and(Value::is_string)
        && request.get("handle").is_some_and(is_int)
        && optional(&request, "key", Value::is_string)
        && optional(&request, "surface", surface_ok)
        && optional(&request, "href", |value| string_max(value, 2048))
        && optional(&request, "client_id", safe_id);
    if !valid {
        return Err(refusal("ui_press: plugin must be a string, handle an integer, key (when given) a string, surface (when given) \"desktop\", \"mobile\" or \"vscode\" and href (when given) a string of at most 2048 characters"));
    }
    Ok(Reply::body(json!({ "handled": false })))
}

async fn ui_input(_ctx: Ctx, request: Request) -> HandlerResult {
    let valid = request.get("plugin").is_some_and(|value| string_max(value, 256))
        && request.get("handle").is_some_and(is_int)
        && request.get("kind").is_some_and(|value| one_of(value, &["change", "submit"]))
        && request.get("value").is_some_and(|value| string_max(value, 16384))
        && optional(&request, "key", Value::is_string)
        && optional(&request, "component", |value| one_of(value, &SITES))
        && optional(&request, "instance_id", |value| string_max(value, 256))
        && optional(&request, "surface", surface_ok)
        && optional(&request, "client_id", safe_id);
    if !valid {
        return Err(refusal("ui_input: plugin must be a string, handle an integer, kind \"change\" or \"submit\", value a string of at most 16384 characters, key (when given) a string, component (when given) a render site name, instance_id (when given) a string and surface (when given) \"desktop\", \"mobile\" or \"vscode\""));
    }
    Ok(Reply::body(json!({ "handled": false })))
}

async fn ui_select(_ctx: Ctx, request: Request) -> HandlerResult {
    let valid = request.get("plugin").is_some_and(|value| string_max(value, 256))
        && request.get("handle").is_some_and(is_int)
        && request.get("value").is_some_and(|value| string_max(value, 16384))
        && optional(&request, "key", Value::is_string)
        && optional(&request, "component", |value| one_of(value, &SITES))
        && optional(&request, "instance_id", |value| string_max(value, 256))
        && optional(&request, "surface", surface_ok)
        && optional(&request, "client_id", safe_id);
    if !valid {
        return Err(refusal("ui_select: plugin must be a string, handle an integer, value a string of at most 16384 characters, key (when given) a string, component (when given) a render site name, instance_id (when given) a string and surface (when given) \"desktop\", \"mobile\" or \"vscode\""));
    }
    Ok(Reply::body(json!({ "handled": false })))
}

async fn ui_panes(_ctx: Ctx, request: Request) -> HandlerResult {
    if !optional(&request, "client_id", safe_id) {
        return Err(refusal("ui_panes: client_id (when given) 1-64 safe characters"));
    }
    Ok(Reply::body(json!({ "panes": [], "shown_id": null, "focused_id": null, "focus_requested_id": null })))
}

async fn ui_pane_show(_ctx: Ctx, request: Request) -> HandlerResult {
    let valid = request.get("id").is_some_and(pane_id) && optional(&request, "surface", surface_ok) && optional(&request, "client_id", safe_id);
    if !valid {
        return Err(refusal("ui_pane_show: id must be 1-64 of letters, digits, _ or -"));
    }
    Ok(Reply::body(json!({ "shown_id": null })))
}

async fn ui_pane_focus(_ctx: Ctx, request: Request) -> HandlerResult {
    let valid = request.get("id").is_some_and(|value| value.is_null() || pane_id(value))
        && optional(&request, "surface", surface_ok)
        && optional(&request, "client_id", safe_id);
    if !valid {
        return Err(refusal("ui_pane_focus: id must be null or 1-64 of letters, digits, _ or -, surface (when given) \"desktop\", \"mobile\" or \"vscode\""));
    }
    Ok(Reply::body(json!({ "focused_id": null })))
}

async fn ui_close(_ctx: Ctx, request: Request) -> HandlerResult {
    if !(request.get("id").is_some_and(pane_id) && optional(&request, "client_id", safe_id)) {
        return Err(refusal("ui_close: id must be 1-64 of letters, digits, _ or -"));
    }
    Ok(Reply::body(json!({ "closed": true })))
}

async fn ui_scroll(_ctx: Ctx, request: Request) -> HandlerResult {
    let valid = request.get("component").is_some_and(|value| one_of(value, &["Pane", "AbovePrompt"]))
        && request.get("instance_id").is_some_and(|value| string_max(value, 256))
        && request.get("offset").is_some_and(non_negative_int)
        && request.get("by").is_some_and(is_int)
        && request.get("body_rows").is_some_and(non_negative_int)
        && request.get("content_rows").is_some_and(non_negative_int)
        && optional(&request, "pointer", |value| {
            value.as_object().is_some_and(|map| map.get("column").is_some_and(is_int) && map.get("row").is_some_and(is_int))
        })
        && optional(&request, "keyed", keyed_list_ok)
        && optional(&request, "surface", surface_ok)
        && optional(&request, "client_id", safe_id);
    if !valid {
        return Err(refusal("ui_scroll: component must be \"Pane\" or \"AbovePrompt\", instance_id a string of at most 256 characters, offset, body_rows and content_rows non-negative integers, by an integer, pointer (when given) integer column and row, keyed (when given) at most 512 of {plugin, key, top, bottom}, surface (when given) \"desktop\", \"mobile\" or \"vscode\""));
    }
    Ok(Reply::body(json!({ "moved": false, "offset": request["offset"].clone(), "deny": "no such site" })))
}

async fn ui_focus(_ctx: Ctx, request: Request) -> HandlerResult {
    let valid = request.get("component").is_some_and(|value| one_of(value, &["Pane", "AbovePrompt"]))
        && request.get("instance_id").is_some_and(|value| string_max(value, 256))
        && request.get("is_held").is_some_and(Value::is_boolean)
        && optional(&request, "element", |value| {
            value.is_null()
                || value.as_object().is_some_and(|map| {
                    map.get("plugin").is_some_and(|value| string_max(value, 256)) && map.get("key").is_some_and(|value| string_max(value, 256))
                })
        })
        && optional(&request, "by", |value| one_of(value, &["person", "auto"]))
        && optional(&request, "surface", surface_ok)
        && optional(&request, "client_id", safe_id);
    if !valid {
        return Err(refusal("ui_focus: component must be \"Pane\" or \"AbovePrompt\", instance_id a string of at most 256 characters, is_held a boolean, element (when given) null or {plugin, key} of at most 256 characters each, by (when given) \"person\" or \"auto\", surface (when given) \"desktop\", \"mobile\" or \"vscode\""));
    }
    Ok(Reply::body(json!({ "moved": false, "element": null, "deny": "no such site" })))
}

async fn ui_prompt_edit(_ctx: Ctx, request: Request) -> HandlerResult {
    let valid = request.get("text").is_some_and(|value| string_max(value, 1_000_000))
        && request.get("cursor").is_some_and(non_negative_int)
        && optional(&request, "key", |value| {
            value.as_object().is_some_and(|map| {
                map.str_at("key").is_some_and(|key| (1..=32).contains(&utf16_len(key)))
                    && ["ctrl", "shift", "meta"].iter().all(|flag| map.get(*flag).map_or(true, |value| value == &Value::Bool(true)))
            })
        })
        && optional(&request, "by", |value| one_of(value, &["person", "app"]))
        && optional(&request, "surface", surface_ok)
        && optional(&request, "client_id", safe_id);
    if !valid {
        return Err(refusal("ui_prompt_edit: text must be a string of at most 1000000 characters, cursor an integer >= 0, key (when given) an object with key a string of 1-32 characters and ctrl, shift, meta each true when present, by (when given) \"person\" or \"app\", surface (when given) \"desktop\", \"mobile\" or \"vscode\" and client_id (when given) 1-64 of letters, digits, . _ -"));
    }
    let text = request["text"].as_str().unwrap_or_default();
    let cursor = int_value(&request["cursor"]).unwrap_or(0).max(0) as usize;
    let mut body = json!({ "text": text, "cursor": cursor.min(utf16_len(text)) });
    // A client that answers `ui_prompt_read` holds the real composer: this
    // edit was not heard by it.
    let heard_elsewhere = ROSTER
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .iter()
        .any(|client| client.answers.as_ref().is_some_and(|answers| answers.iter().any(|name| name == "ui_prompt_read")));
    if heard_elsewhere {
        body["unheard"] = json!(true);
    }
    Ok(Reply::body(body))
}

async fn ui_prompt_autocomplete(_ctx: Ctx, request: Request) -> HandlerResult {
    let valid = request.get("text").is_some_and(|value| string_max(value, 1_000_000))
        && request.get("cursor").is_some_and(non_negative_int)
        && optional(&request, "surface", surface_ok)
        && optional(&request, "client_id", safe_id);
    if !valid {
        return Err(refusal("ui_prompt_autocomplete: text must be a string of at most 1000000 characters, cursor an integer >= 0, surface (when given) \"desktop\", \"mobile\" or \"vscode\" and client_id (when given) 1-64 of letters, digits, . _ -"));
    }
    let cursor = int_value(&request["cursor"]).unwrap_or(0).max(0) as usize;
    // The word being typed is what the suggestions replace; no word, no start.
    let mut body = json!({ "suggestions": [] });
    if let Some(start) = word_start(request["text"].as_str().unwrap_or_default(), cursor) {
        body["start"] = json!(start);
    }
    Ok(Reply::body(body))
}

fn word_start(text: &str, cursor: usize) -> Option<usize> {
    let units: Vec<u16> = text.encode_utf16().collect();
    let cursor = cursor.min(units.len());
    let mut start = cursor;
    while start > 0 && !char::from_u32(u32::from(units[start - 1])).is_some_and(char::is_whitespace) {
        start -= 1;
    }
    (start < cursor).then_some(start)
}

fn shown(name: &str) -> String {
    name.chars().filter(|ch| !ch.is_control()).collect()
}

async fn ui_client_module(_ctx: Ctx, request: Request) -> HandlerResult {
    let Some(plugin) = request.str_at("plugin") else {
        return Err(refusal("ui_client_module: plugin must be a string"));
    };
    Err(refusal(&format!("ui_client_module: plugin {} is not loaded or its hooks module names no surface module", shown(plugin))))
}

fn client_address_ok(request: &Request) -> bool {
    request.get("plugin").is_some_and(|value| string_max(value, 256))
        && request.get("component").is_some_and(|value| one_of(value, &SITES))
        && ["instance_id", "client", "module"].iter().all(|key| request.get(*key).is_some_and(|value| string_max(value, 256)))
}

async fn ui_client_press(_ctx: Ctx, request: Request) -> HandlerResult {
    let event_ok = request.obj_at("event").is_some_and(|event| match event.str_at("type") {
        Some("press") => true,
        Some("input") => {
            event.get("kind").is_some_and(|value| one_of(value, &["change", "submit"]))
                && event.get("value").is_some_and(|value| string_max(value, 16384))
        }
        Some("select") => event.get("value").is_some_and(|value| string_max(value, 16384)),
        _ => false,
    });
    if !(client_address_ok(&request) && request.get("element").is_some_and(|value| string_max(value, 256)) && event_ok) {
        return Err(refusal("ui_client_press: plugin, instance_id, client, module and element must be strings, component a render site name, and event {type: \"press\"} | {type: \"input\", kind, value} | {type: \"select\", value}"));
    }
    Ok(Reply::body(json!({ "handled": false })))
}

async fn ui_message(_ctx: Ctx, request: Request) -> HandlerResult {
    let valid = client_address_ok(&request)
        && optional(&request, "surface", surface_ok)
        && optional(&request, "client_id", safe_id)
        && request.contains_key("data");
    if !valid {
        return Err(refusal("ui_message: plugin, instance_id, client and module must be strings, component a render site name, data present (plain JSON), and surface and client_id valid when given"));
    }
    Ok(Reply::body(json!({ "handled": false })))
}

async fn ui_client_fault(_ctx: Ctx, request: Request) -> HandlerResult {
    let text = |key: &str, max: usize| -> Option<String> {
        match request.get(key) {
            Some(Value::String(value)) if utf16_len(value) <= max => None,
            Some(Value::String(_)) => Some(format!("{key}: Too big: expected string to have <={max} characters")),
            other => Some(format!("{key}: {}", invalid_type("string", other))),
        }
    };
    let option = |key: &str, options: &[&str]| -> Option<String> {
        if request.get(key).is_some_and(|value| one_of(value, options)) {
            return None;
        }
        let list = options.iter().map(|name| format!("\"{name}\"")).collect::<Vec<_>>().join("|");
        Some(format!("{key}: Invalid option: expected one of {list}"))
    };
    let issue = text("plugin", 256)
        .or_else(|| option("component", &SITES))
        .or_else(|| text("instance_id", 256))
        .or_else(|| text("client", 256))
        .or_else(|| text("module", 256))
        .or_else(|| option("phase", &["load", "render", "run"]))
        .or_else(|| text("reason", 200));
    match issue {
        Some(issue) => Err(refusal(&format!("ui_client_fault: {issue}"))),
        None => Ok(Reply::body(json!({ "handled": false }))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn props(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap()
    }

    #[test]
    fn assistant_message_props_are_rebuilt() {
        let drawn = drawn_props(
            "AssistantMessage",
            "i",
            props(json!({ "text": "x", "annotations": [{ "plugin": "p" }], "isStreaming": true, "onScreen": null })),
            None,
        );
        assert_eq!(drawn, json!({ "text": "x", "annotations": [], "isStreaming": true }));
    }

    #[test]
    fn tool_sites_name_their_tool_use() {
        let drawn = drawn_props("ToolUse", "toolu_1", props(json!({ "tool": "T" })), Some(&json!({ "first": 0, "last": 1, "of": 2 })));
        assert_eq!(drawn, json!({ "tool": "T", "tool_use_id": "toolu_1", "onScreen": { "first": 0, "last": 1, "of": 2 } }));
    }

    #[test]
    fn kept_sites_pass_props_through() {
        let drawn = drawn_props("Spinner", "i", props(json!({ "annotations": [1], "isStreaming": true })), None);
        assert_eq!(drawn, json!({ "annotations": [1], "isStreaming": true }));
    }

    #[test]
    fn autocomplete_start_is_the_word_before_the_cursor() {
        assert_eq!(word_start("foo /he", 7), Some(4));
        assert_eq!(word_start("hello ", 6), None);
        assert_eq!(word_start("\u{1f600} x\u{1f600}", 6), Some(3));
        assert_eq!(word_start("foo", 100), Some(0));
    }

    #[test]
    fn viewport_needs_positive_integers() {
        assert!(viewport_ok(&json!({ "columns": 80, "rows": 24, "isFullscreen": false })));
        assert!(!viewport_ok(&json!({ "columns": 0, "rows": 24 })));
        assert!(!viewport_ok(&json!({ "columns": 80.5, "rows": 24 })));
    }
}
