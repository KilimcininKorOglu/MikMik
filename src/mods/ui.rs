use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{json, Map, Value};

use super::engine::Answer;

static GENERATION: AtomicU64 = AtomicU64::new(0);

pub(crate) fn generation() -> u64 {
    GENERATION.load(Ordering::Relaxed)
}

pub(super) fn changed() {
    GENERATION.fetch_add(1, Ordering::Relaxed);
    crate::tui::wake();
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

const TOAST_MS_MAX: u64 = 3_600_000;
const RUNS_MAX: usize = 50;
const URL_MAX: usize = 2048;
pub(crate) const TOAST_MS: u64 = 4000;
const TEXT_MAX: usize = 2000;

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct ToastRun {
    pub text: String,
    pub color: Option<String>,
    pub dim: bool,
    pub bold: bool,
    pub url: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Toast {
    pub plugin: String,
    pub text: String,
    pub timeout_ms: Option<u64>,
    pub bar: bool,
    pub key: Option<String>,
    pub priority: Option<String>,
    pub is_removal: bool,
    pub runs: Vec<ToastRun>,
    pub is_managed: bool,
}

fn id_problem(id: &Value, max: usize) -> Option<String> {
    let usable = id.as_str().is_some_and(|id| !id.is_empty() && id.chars().count() <= max && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'));
    (!usable).then(|| format!("id is 1 to {max} of letters, digits, _ or -"))
}

fn text_problem(text: Option<&Value>) -> Option<String> {
    match text {
        Some(Value::String(_)) => None,
        _ => Some("takes a string text".to_string()),
    }
}

pub(crate) const THEME_KEYS: [&str; 24] = [
    "text", "inverseText", "inactive", "subtle", "suggestion", "claude", "success", "error", "warning", "permission", "planMode",
    "autoAccept", "bashBorder", "ide", "promptBorder", "secondaryText", "secondaryBorder", "remember", "background",
    "userMessageBackground", "selectionBg", "diffAdded", "diffRemoved", "merged",
];

fn is_theme_key(name: &str) -> bool {
    THEME_KEYS.contains(&name)
}

fn whole_ms(value: &Value, max: u64) -> bool {
    value.as_f64().is_some_and(|ms| ms.fract() == 0.0 && ms >= 1.0 && ms <= max as f64)
}

fn run_problem(run: &Value) -> Option<&'static str> {
    const KEYS: [&str; 5] = ["text", "color", "isDim", "isBold", "url"];
    let Some(object) = run.as_object().filter(|object| object.get("text").is_some_and(Value::is_string) && object.keys().all(|key| KEYS.contains(&key.as_str()))) else {
        return Some("a run is { text, color?, isDim?, isBold?, url? }");
    };
    if object.get("color").is_some_and(|color| !color.as_str().is_some_and(is_theme_key)) {
        return Some("a run's color is a theme key");
    }
    if ["isDim", "isBold"].iter().any(|key| object.get(*key).is_some_and(|value| !value.is_boolean())) {
        return Some("a run's isDim and isBold are booleans");
    }
    match object.get("url") {
        None => None,
        Some(url) => {
            let fine = url.as_str().filter(|url| url.len() <= URL_MAX).and_then(|url| reqwest::Url::parse(url).ok()).is_some_and(|url| {
                matches!(url.scheme(), "http" | "https") && url.username().is_empty() && url.password().is_none()
            });
            (!fine).then_some("a run's url is http or https, with no credentials, up to 2048 characters")
        }
    }
}

pub(super) fn toast_problem(args: &Value) -> Option<String> {
    if let Some(problem) = text_problem(args.get("text")) {
        return Some(problem);
    }
    let place = args.get("place");
    let key = args.get("key");
    let priority = args.get("priority");
    let removal = args.get("isRemoval");
    let runs = args.get("runs");
    let rules: [(bool, String); 7] = [
        (args.get("timeoutMs").is_some_and(|ms| !whole_ms(ms, TOAST_MS_MAX)), format!("timeoutMs is a whole number of ms, 1 to {TOAST_MS_MAX}")),
        (place.is_some_and(|place| place != "bar"), "place is \"bar\" or left out".into()),
        (place.is_none() && (key.is_some() || priority.is_some()), "key and priority need place: \"bar\"".into()),
        (key.is_some_and(|key| id_problem(key, 64).is_some()), "key is 1 to 64 of letters, digits, _ or -".into()),
        (priority.is_some_and(|priority| priority != "low" && priority != "medium"), "priority is \"low\", \"medium\" or left out".into()),
        (removal.is_some_and(|removal| removal != &Value::Bool(true) || key.is_none()), "isRemoval is true, with a key, or left out".into()),
        (runs.is_some_and(|runs| !runs.as_array().is_some_and(|runs| runs.len() <= RUNS_MAX)), format!("runs is a list of at most {RUNS_MAX}")),
    ];
    if let Some((_, problem)) = rules.into_iter().find(|(broken, _)| *broken) {
        return Some(problem);
    }
    let runs = runs.and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    if let Some(problem) = runs.iter().find_map(run_problem) {
        return Some(problem.to_string());
    }
    let urls: usize = runs.iter().filter_map(|run| run.get("url").and_then(Value::as_str)).filter_map(|url| reqwest::Url::parse(url).ok()).map(|url| url.as_str().len()).sum();
    (urls > URL_MAX).then(|| format!("a line's urls come to at most {URL_MAX} characters"))
}

fn drawn_text(text: &str) -> String {
    if text.chars().count() <= TEXT_MAX {
        return text.to_string();
    }
    let mut cut: String = text.chars().take(TEXT_MAX).collect();
    cut.push('\u{2026}');
    cut
}

pub(super) fn toast(plugin: &str, args: &Value, is_managed: bool) -> Toast {
    let text = args.get("text").and_then(Value::as_str).unwrap_or_default();
    let runs = args.get("runs").and_then(Value::as_array).map(|runs| {
        runs.iter()
            .map(|run| ToastRun {
                text: run.get("text").and_then(Value::as_str).unwrap_or_default().to_string(),
                color: run.get("color").and_then(Value::as_str).map(str::to_string),
                dim: run.get("isDim") == Some(&Value::Bool(true)),
                bold: run.get("isBold") == Some(&Value::Bool(true)),
                url: run.get("url").and_then(Value::as_str).and_then(|url| reqwest::Url::parse(url).ok()).map(|url| url.to_string()),
            })
            .collect()
    });
    let bar = args.get("place").and_then(Value::as_str) == Some("bar");
    Toast {
        plugin: plugin.to_string(),
        text: if bar { text.to_string() } else { drawn_text(text) },
        timeout_ms: args.get("timeoutMs").and_then(Value::as_u64),
        bar,
        key: args.get("key").and_then(Value::as_str).map(str::to_string),
        priority: args.get("priority").and_then(Value::as_str).map(str::to_string),
        is_removal: args.get("isRemoval") == Some(&Value::Bool(true)),
        runs: runs.unwrap_or_default(),
        is_managed,
    }
}

const NOTIFY_AHEAD_MS: u64 = 7 * 24 * 3600 * 1000;

pub(super) fn notify_problem(args: &Value) -> Option<String> {
    if let Some(problem) = text_problem(args.get("text")) {
        return Some(problem);
    }
    if args.get("title").is_some_and(|title| !title.is_string()) {
        return Some("title is a string, when given".into());
    }
    if let Some(key) = args.get("key") {
        if let Some(problem) = id_problem(key, 64) {
            return Some(problem.replacen("id", "key", 1));
        }
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|at| at.as_millis() as u64).unwrap_or(0);
    let within = |value: Option<&Value>, max: u64| value.is_none_or(|value| value.as_f64().is_some_and(|ms| ms.fract() == 0.0 && ms >= 0.0 && ms <= max as f64));
    let timed = within(args.get("delayMs"), NOTIFY_AHEAD_MS) && within(args.get("at"), now + NOTIFY_AHEAD_MS) && (args.get("delayMs").is_none() || args.get("at").is_none());
    if !timed {
        return Some("give delayMs or at, not both. Each is a whole number of 0 or more: delayMs in milliseconds, up to 7 days, and at in epoch milliseconds, up to 7 days from now".into());
    }
    args.get("untilBack").is_some_and(|until| !until.is_boolean()).then(|| "untilBack is a boolean, when given".into())
}

pub(super) fn notify_answer(method: &str) -> Value {
    match method {
        "iterm2" | "iterm2_with_bell" | "kitty" | "ghostty" | "terminal_bell" | "client" => json!({ "isSent": true, "channel": method }),
        "disabled" => json!({ "isSent": false, "reason": "disabled" }),
        "no_surface" => json!({ "isSent": false, "reason": "no-surface" }),
        _ => json!({ "isSent": false, "reason": "no-channel" }),
    }
}

pub(super) fn notify(plugin: String, args: Value, runtime: Option<std::sync::Arc<crate::tools::Runtime>>, done: Box<dyn FnOnce(Answer) + Send>) {
    let text = args.get("text").and_then(Value::as_str).unwrap_or_default().to_string();
    let title = args.get("title").and_then(Value::as_str).filter(|title| !title.is_empty()).unwrap_or(&plugin).to_string();
    let (Some(rt), Some(io)) = (runtime.filter(|rt| rt.interactive), super::IO_RUNTIME.as_ref()) else {
        crate::skills::debug_log_line(&format!("$.ui.notify ({plugin}): {} chars: no-surface", text.chars().count()));
        return done(Ok(Some(notify_answer("no_surface"))));
    };
    io.spawn(async move {
        let notification = crate::notify::Notification { message: text.clone(), notification_type: "plugin_notification", title: Some(title) };
        let method = crate::notify::send_reporting(&rt, notification).await;
        let answer = notify_answer(method);
        let said = match answer.get("channel").and_then(Value::as_str) {
            Some(channel) => format!("sent by {channel}"),
            None => answer.get("reason").and_then(Value::as_str).unwrap_or_default().to_string(),
        };
        crate::skills::debug_log_line(&format!("$.ui.notify ({plugin}): {} chars: {said}", text.chars().count()));
        done(Ok(Some(answer)));
    });
}

const UNASKED_COLUMNS: u16 = 144;
const ASKED_BEFORE_COLUMNS: u16 = 110;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Pane {
    pub id: String,
    pub plugin: String,
    pub title: String,
    pub placement: Option<String>,
    pub close_on_escape: bool,
    pub hold_toasts: bool,
    pub rows: Option<u64>,
    pub escape_action: String,
    pub is_placed: bool,
    pub is_dialog: bool,
}

type Wait = Box<dyn FnOnce(Answer) + Send>;

#[derive(Default)]
struct Panes {
    open: Vec<Pane>,
    shown: Option<String>,
    focused: Option<String>,
    offsets: HashMap<String, u64>,
    waits: HashMap<String, Vec<Wait>>,
    asking: HashSet<(String, String)>,
    asked: HashSet<(String, String)>,
    columns: Option<u16>,
}

static PANES: std::sync::LazyLock<Mutex<Panes>> = std::sync::LazyLock::new(|| Mutex::new(Panes::default()));

pub(crate) fn set_columns(columns: u16) {
    let mut panes = lock(&PANES);
    if panes.columns == Some(columns) {
        return;
    }
    panes.columns = Some(columns);
    let mut placed = false;
    let asked = panes.asked.clone();
    for pane in panes.open.iter_mut().filter(|pane| !pane.is_placed) {
        let wanted = if asked.contains(&(pane.plugin.clone(), pane.id.clone())) { ASKED_BEFORE_COLUMNS } else { UNASKED_COLUMNS };
        if columns >= wanted {
            pane.is_placed = true;
            placed = true;
            crate::skills::debug_log_line(&format!("ui.open {} {} (waiting, {columns} columns): placed", pane.plugin, pane.id));
        }
    }
    if placed {
        let first = panes.open.iter().find(|pane| pane.is_placed).map(|pane| pane.id.clone());
        if panes.shown.is_none() {
            panes.shown = first;
        }
        changed();
    }
}

fn held_by_other(panes: &Panes, id: &str, plugin: &str, op: &str) -> Option<String> {
    let holder = panes.open.iter().find(|pane| pane.id == id).map(|pane| pane.plugin.clone())?;
    (holder != plugin).then(|| {
        let then = if op == "ui.open" { format!("pick another id, or wait until {holder} closes it") } else { format!("only {holder} closes it") };
        format!("pane \"{id}\" is held by {holder}: {then}")
    })
}

fn open_problem(args: &Value) -> Option<String> {
    if let Some(problem) = id_problem(args.get("id").unwrap_or(&Value::Null), 64) {
        return Some(problem);
    }
    if let Some(title) = args.get("title") {
        if let Some(problem) = text_problem(Some(title)) {
            return Some(problem);
        }
        if title.as_str().is_some_and(|title| title.chars().any(|c| c.is_control())) {
            return Some("title holds a control character".into());
        }
    }
    if let Some(flag) = ["focus", "closeOnEscape", "holdToasts", "wait"].iter().find(|flag| args.get(**flag).is_some_and(|value| value != &Value::Bool(true))) {
        return Some(format!("{flag} is true or left out"));
    }
    if let Some(size) = ["rows", "columns"].iter().find(|size| args.get(**size).is_some_and(|value| !value.as_u64().is_some_and(|n| n > 0))) {
        return Some(format!("{size} is a positive whole number or left out (got {})", args[*size]));
    }
    if args.get("escapeAction").is_some_and(|action| action != "close" && action != "cancel") {
        return Some("escapeAction is \"close\", \"cancel\" or left out".into());
    }
    None
}

pub(super) fn asked(plugin: &str, args: &Value) {
    if let Some(id) = args.get("id").and_then(Value::as_str) {
        lock(&PANES).asking.insert((plugin.to_string(), id.to_string()));
    }
}

fn seats_as_dialog(args: &Value, columns: Option<u16>) -> bool {
    args.get("placement").and_then(Value::as_str) == Some("dialog") && args.get("wait") == Some(&Value::Bool(true)) && columns.is_some()
}

pub(super) fn open(plugin: &str, args: Value, done: Wait) {
    let failed = |problem: String| Err(format!("ui.open: {problem} (host check)"));
    if let Some(problem) = open_problem(&args) {
        return done(failed(problem));
    }
    let id = args["id"].as_str().unwrap_or_default().to_string();
    let mut panes = lock(&PANES);
    if let Some(problem) = held_by_other(&panes, &id, plugin, "ui.open") {
        drop(panes);
        return done(failed(problem));
    }
    let slot = (plugin.to_string(), id.clone());
    let is_asked = panes.asking.remove(&slot);
    let wanted = if panes.asked.contains(&slot) { ASKED_BEFORE_COLUMNS } else { UNASKED_COLUMNS };
    if is_asked {
        panes.asked.insert(slot);
    }
    let columns = panes.columns;
    let open_before = panes.open.iter().position(|pane| pane.id == id);
    let is_dialog = seats_as_dialog(&args, columns);
    let is_placed = match (open_before, columns) {
        _ if is_dialog => true,
        (Some(at), _) if panes.open[at].is_placed => true,
        (_, None) => true,
        (_, Some(columns)) => is_asked || columns >= wanted,
    };
    let pane = Pane {
        id: id.clone(),
        plugin: plugin.to_string(),
        title: args.get("title").and_then(Value::as_str).unwrap_or(&id).to_string(),
        placement: args.get("placement").and_then(Value::as_str).map(str::to_string),
        close_on_escape: args.get("closeOnEscape") == Some(&Value::Bool(true)),
        hold_toasts: args.get("holdToasts") == Some(&Value::Bool(true)),
        rows: args.get("rows").and_then(Value::as_u64),
        escape_action: args.get("escapeAction").and_then(Value::as_str).unwrap_or("close").to_string(),
        is_placed,
        is_dialog,
    };
    match open_before {
        Some(at) => panes.open[at] = pane,
        None => panes.open.push(pane),
    }
    if is_placed && !is_dialog && panes.shown.is_none() {
        panes.shown = Some(id.clone());
    }
    if args.get("focus") == Some(&Value::Bool(true)) && is_placed && !is_dialog {
        panes.focused = Some(id.clone());
        panes.shown = Some(id.clone());
    }
    changed();
    let reason = (!is_placed).then(|| {
        let now = columns.unwrap_or_default();
        let before = if wanted == ASKED_BEFORE_COLUMNS { ", an id the person opened before" } else { "" };
        format!("unasked below {wanted} columns ({now} now{before}): placed when the person opens it, or when the terminal is widened to {wanted} columns")
    });
    crate::skills::debug_log_line(&format!("ui.open {plugin} {id}: {}", if is_placed { "placed" } else { "waiting" }));
    if args.get("wait") != Some(&Value::Bool(true)) {
        drop(panes);
        return done(Ok(Some(match reason {
            None => json!({ "isPlaced": true }),
            Some(reason) => json!({ "isPlaced": false, "reason": reason }),
        })));
    }
    match (columns, reason) {
        (Some(_), None) => panes.waits.entry(id).or_default().push(done),
        (columns, reason) => {
            let reason = match (columns, reason) {
                (None, _) => "no attached surface says it places panes".to_string(),
                (_, Some(reason)) => reason.split(": placed when ").next().unwrap_or_default().to_string(),
                (_, None) => String::new(),
            };
            let waits = remove(&mut panes, &id);
            drop(panes);
            for wait in waits {
                wait(Ok(Some(json!({ "isPlaced": true, "origin": { "kind": "unload" } }))));
            }
            done(Ok(Some(json!({ "isPlaced": false, "reason": reason }))));
        }
    }
}

fn remove(panes: &mut Panes, id: &str) -> Vec<Wait> {
    panes.open.retain(|pane| pane.id != id);
    panes.offsets.remove(id);
    if panes.focused.as_deref() == Some(id) {
        panes.focused = None;
    }
    if panes.shown.as_deref() == Some(id) {
        panes.shown = panes.open.iter().find(|pane| pane.is_placed && !pane.is_dialog).map(|pane| pane.id.clone());
    }
    forget_site("Pane", id);
    changed();
    panes.waits.remove(id).unwrap_or_default()
}

fn close_problem(args: &Value) -> Option<String> {
    if let Some(problem) = id_problem(args.get("id").unwrap_or(&Value::Null), 64) {
        return Some(problem);
    }
    let origin = args.get("origin").and_then(|origin| origin.get("kind")).and_then(Value::as_str);
    if origin.is_none_or(|kind| !matches!(kind, "plugin" | "person" | "unload")) {
        return Some("origin is the engine's to set".into());
    }
    None
}

pub(super) fn close(plugin: Option<&str>, args: &Value) -> Answer {
    if let Some(problem) = close_problem(args) {
        return Err(format!("ui.close: {problem} (host check)"));
    }
    let id = args["id"].as_str().unwrap_or_default();
    let waits = {
        let mut panes = lock(&PANES);
        if let Some(problem) = plugin.and_then(|plugin| held_by_other(&panes, id, plugin, "ui.close")) {
            return Err(format!("ui.close: {problem} (host check)"));
        }
        if !panes.open.iter().any(|pane| pane.id == id) {
            return Ok(None);
        }
        remove(&mut panes, id)
    };
    let mut answer = json!({ "isPlaced": true, "origin": args["origin"] });
    if let Some(value) = args.get("value").filter(|value| !value.is_null()) {
        answer["value"] = value.clone();
    }
    for wait in waits {
        wait(Ok(Some(answer.clone())));
    }
    Ok(None)
}

pub(super) fn panes(plugin: &str) -> Value {
    let panes = lock(&PANES);
    let mut listed: Vec<&Pane> = panes.open.iter().filter(|pane| pane.plugin == plugin).collect();
    listed.sort_by_key(|pane| !pane.is_placed);
    Value::Array(
        listed
            .into_iter()
            .map(|pane| {
                json!({
                    "id": pane.id,
                    "title": pane.title,
                    "isShown": panes.shown.as_deref() == Some(pane.id.as_str()),
                    "isFocused": panes.focused.as_deref() == Some(pane.id.as_str()),
                    "isPlaced": pane.is_placed,
                })
            })
            .collect(),
    )
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PaneView {
    pub pane: Pane,
    pub is_shown: bool,
    pub is_focused: bool,
    pub offset: u64,
}

pub(crate) fn placed_panes() -> Vec<PaneView> {
    let panes = lock(&PANES);
    panes
        .open
        .iter()
        .filter(|pane| pane.is_placed && !pane.is_dialog)
        .map(|pane| PaneView {
            pane: pane.clone(),
            is_shown: panes.shown.as_deref() == Some(pane.id.as_str()),
            is_focused: panes.focused.as_deref() == Some(pane.id.as_str()),
            offset: panes.offsets.get(&pane.id).copied().unwrap_or(0),
        })
        .collect()
}

pub(crate) fn dialog_pane() -> Option<PaneView> {
    let panes = lock(&PANES);
    panes.open.iter().find(|pane| pane.is_dialog).map(|pane| PaneView {
        pane: pane.clone(),
        is_shown: true,
        is_focused: true,
        offset: panes.offsets.get(&pane.id).copied().unwrap_or(0),
    })
}

pub(crate) fn focused_pane() -> Option<Pane> {
    let panes = lock(&PANES);
    let id = panes.focused.clone()?;
    panes.open.iter().find(|pane| pane.id == id).cloned()
}

pub(crate) fn focus_pane(id: Option<&str>) {
    let mut panes = lock(&PANES);
    let id = id.filter(|id| panes.open.iter().any(|pane| pane.id == *id && pane.is_placed && !pane.is_dialog)).map(str::to_string);
    if panes.focused != id {
        if let Some(id) = &id {
            panes.shown = Some(id.clone());
        }
        panes.focused = id;
        changed();
    }
}

pub(crate) fn show_pane(id: &str) {
    let mut panes = lock(&PANES);
    if panes.open.iter().any(|pane| pane.id == id && pane.is_placed && !pane.is_dialog) && panes.shown.as_deref() != Some(id) {
        panes.focused = panes.focused.as_ref().map(|_| id.to_string());
        panes.shown = Some(id.to_string());
        changed();
    }
}

pub(crate) fn scroll_pane(id: &str, offset: u64) {
    let mut panes = lock(&PANES);
    if panes.offsets.get(id).copied().unwrap_or(0) != offset {
        panes.offsets.insert(id.to_string(), offset);
        changed();
    }
}

pub(crate) fn close_by_person(id: &str) {
    let input = json!({ "id": id, "origin": { "kind": "person" } });
    let Some(io) = super::IO_RUNTIME.as_ref() else {
        let _ = close(None, &input);
        return;
    };
    io.spawn(async move {
        let raised = super::raise("ui.close", input.clone(), |value| async move { (json!({ "value": close(None, &value).ok().flatten() }), ()) }).await;
        match raised {
            None => {
                let _ = close(None, &input);
            }
            Some(raised) => {
                if let Err(error) = raised.made {
                    crate::skills::debug_log_at("ERROR", &format!("ui.close: failed: {error}"));
                }
            }
        }
    });
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Drawn {
    pub tree: Option<Value>,
    pub props: Option<Value>,
}

struct Site {
    asked: Value,
    drawn: Option<Drawn>,
    running: bool,
    stale: bool,
}

static SITES: std::sync::LazyLock<Mutex<HashMap<String, Site>>> = std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

fn site_key(component: &str, request_id: &str) -> String {
    format!("{component}\u{0}{request_id}")
}

fn forget_site(component: &str, request_id: &str) {
    let key = site_key(component, request_id);
    lock(&SITES).remove(&key);
    if let Some(engine) = super::current() {
        engine.clients.remove_site(&key);
    }
}

pub(crate) fn site_pending(component: &str, request_id: &str) -> bool {
    lock(&SITES).get(&site_key(component, request_id)).is_some_and(|site| site.drawn.is_none())
}

pub(super) fn invalidate_drawings() {
    for site in lock(&SITES).values_mut() {
        site.stale = true;
    }
    changed();
}

pub(crate) fn render_input(component: &str, request_id: &str, plugin: Option<&str>, props: Value, viewport: Option<(u16, u16, bool)>) -> Value {
    let mut input = Map::new();
    input.insert("surface".into(), json!("terminal"));
    input.insert("component".into(), json!(component));
    input.insert("requestId".into(), json!(request_id));
    if let Some(plugin) = plugin {
        input.insert("plugin".into(), json!(plugin));
    }
    if let Some((columns, rows, fullscreen)) = viewport {
        input.insert("viewport".into(), json!({ "columns": columns, "rows": rows, "isFullscreen": fullscreen }));
    }
    input.insert("props".into(), props);
    Value::Object(input)
}

pub(crate) fn render(input: Value) -> Option<Drawn> {
    let engine = super::current().filter(|engine| engine.started.initialized())?;
    let component = input.get("component").and_then(Value::as_str).unwrap_or_default().to_string();
    let request_id = input.get("requestId").and_then(Value::as_str).unwrap_or_default().to_string();
    let key = site_key(&component, &request_id);
    let standing = {
        let mut sites = lock(&SITES);
        let site = sites.entry(key.clone()).or_insert_with(|| Site { asked: Value::Null, drawn: None, running: false, stale: true });
        if (site.asked == input && !site.stale) || site.running {
            return site.drawn.clone();
        }
        site.asked = input.clone();
        site.stale = false;
        site.running = true;
        site.drawn.clone()
    };
    let io = super::IO_RUNTIME.as_ref()?;
    io.spawn(async move {
        let (mut drawn, _) = settle(&engine, input).await;
        let mut sites = lock(&SITES);
        if let Some(site) = sites.get_mut(&key) {
            engine.clients.reconcile(&engine, &key, drawn.tree.as_mut());
            site.running = false;
            if site.drawn.as_ref() != Some(&drawn) {
                site.drawn = Some(drawn);
                changed();
            }
        }
    });
    standing
}

pub(super) async fn settle(engine: &super::Engine, input: Value) -> (Drawn, Vec<String>) {
    let component = input.get("component").and_then(Value::as_str).unwrap_or_default().to_string();
    let original = input.get("props").cloned().unwrap_or(Value::Null);
    let raised = engine
        .raise_with("ui.render", input.clone(), |value| {
            let original = original.clone();
            async move {
                let props = value.get("props").map(|props| {
                    let trail = value.get("handedDown").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
                    own_props(&original, props, trail)
                });
                (json!({ "type": "engine", "ref": "engine" }), props)
            }
        })
        .await;
    let mut told = Vec::new();
    let Some(raised) = raised else { return (Drawn { tree: None, props: None }, told) };
    let mut props = None;
    for (_, run) in raised.runs {
        let Some(own) = run else {
            props = None;
            continue;
        };
        if let Some((written, drawn)) = own.cut {
            told.extend(tell_note(engine, &input, &component, "text cut", cut_text(&component, written, drawn)).await);
        }
        if !own.names.is_empty() {
            told.extend(tell_note(engine, &input, &component, "own props", own_props_text(&component, &own.names)).await);
        }
        props = Some(own.props);
    }
    let drawn = match raised.made {
        Ok(tree) => {
            let (tree, cut) = clip_text(&tree);
            if let Some((written, drawn)) = cut {
                told.extend(tell_note(engine, &input, &component, "text cut", cut_text(&component, written, drawn)).await);
            }
            Drawn { tree: Some(tree), props }
        }
        Err(error) => {
            crate::skills::debug_log_at("ERROR", &format!("ui.render ({component}): failed: {error}"));
            Drawn { tree: None, props: None }
        }
    };
    (drawn, told)
}

pub(crate) fn press(plugin: &str, element: &str, component: &str, request_id: &str, link: Option<&str>) {
    let Some(engine) = super::current().filter(|engine| engine.started.initialized()) else { return };
    let Some(io) = super::IO_RUNTIME.as_ref() else { return };
    let mut input = json!({ "plugin": plugin, "element": element, "component": component, "requestId": request_id, "surface": "terminal" });
    if let Some(href) = link {
        input["link"] = json!({ "href": href });
    }
    io.spawn(async move {
        if let Err(error) = engine.raise_always("ui.press", input).await {
            crate::skills::debug_log_at("ERROR", &format!("ui.press: failed: {error}"));
        }
    });
}

pub(crate) fn input(plugin: &str, element: &str, component: &str, request_id: &str, kind: &str, value: &str, done: impl FnOnce(Option<String>) + Send + 'static) {
    let input = json!({ "plugin": plugin, "element": element, "component": component, "requestId": request_id, "surface": "terminal", "kind": kind, "value": value });
    raise_field("ui.input", input, done);
}

pub(crate) fn select(plugin: &str, element: &str, component: &str, request_id: &str, value: &str, done: impl FnOnce(Option<String>) + Send + 'static) {
    let input = json!({ "plugin": plugin, "element": element, "component": component, "requestId": request_id, "surface": "terminal", "value": value });
    raise_field("ui.select", input, done);
}

fn raise_field(event: &'static str, input: Value, done: impl FnOnce(Option<String>) + Send + 'static) {
    let Some(engine) = super::current().filter(|engine| engine.started.initialized()) else { return done(None) };
    let Some(io) = super::IO_RUNTIME.as_ref() else { return done(None) };
    io.spawn(async move {
        let made = engine.raise_always(event, input).await;
        let value = match made {
            Ok(answer) => answer.get("value").and_then(Value::as_str).map(str::to_string),
            Err(error) => {
                crate::skills::debug_log_at("ERROR", &format!("{event}: failed: {error}"));
                None
            }
        };
        done(value);
        changed();
    });
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum KeyVerdict {
    Pass,
    Take,
    Swap(String),
}

const KEY_WAIT: Duration = Duration::from_millis(100);

pub(crate) fn key(component: &str, request_id: &str, plugin: Option<&str>, key: &str, ctrl: bool, shift: bool, meta: bool, action: Option<&str>) -> KeyVerdict {
    let Some(engine) = super::current().filter(|engine| engine.started.initialized()) else { return KeyVerdict::Pass };
    let Some(io) = super::IO_RUNTIME.as_ref() else { return KeyVerdict::Pass };
    let mut input = json!({ "component": component, "requestId": request_id, "key": key, "ctrl": ctrl, "shift": shift, "meta": meta });
    if let Some(plugin) = plugin {
        input["plugin"] = json!(plugin);
    }
    if let Some(action) = action {
        input["action"] = json!(action);
    }
    let original = action.map(str::to_string);
    let (tx, rx) = std::sync::mpsc::channel();
    io.spawn(async move {
        let _ = tx.send(key_verdict(&engine, input, original).await);
    });
    rx.recv_timeout(KEY_WAIT).unwrap_or(KeyVerdict::Pass)
}

pub(super) async fn key_verdict(engine: &super::Engine, input: Value, original: Option<String>) -> KeyVerdict {
    let raised = engine.raise_with("ui.key", input, |value| async move { (json!({}), value.get("action").and_then(Value::as_str).map(str::to_string)) }).await;
    match raised {
        None => KeyVerdict::Pass,
        Some(raised) => match (raised.made, raised.runs.into_iter().last()) {
            (Err(_), _) => KeyVerdict::Pass,
            (Ok(_), None) => KeyVerdict::Take,
            (Ok(_), Some((_, action))) if action != original => action.map_or(KeyVerdict::Pass, KeyVerdict::Swap),
            (Ok(_), Some(_)) => KeyVerdict::Pass,
        },
    }
}

static PERSON: std::sync::LazyLock<Mutex<HashSet<String>>> = std::sync::LazyLock::new(|| Mutex::new(HashSet::new()));

pub(super) fn person(plugin: &str) {
    lock(&PERSON).insert(plugin.to_string());
}

pub(crate) struct ViewRequest {
    pub plugin: String,
    pub agent_id: Option<String>,
    pub done: Box<dyn FnOnce(&'static str) + Send>,
}

static VIEWS: Mutex<Vec<ViewRequest>> = Mutex::new(Vec::new());

fn view_problem(args: &Value) -> Option<String> {
    let fine = args.as_object().is_some_and(|view| {
        view.keys().all(|key| key == "agentId" || key == "isScrolledBack")
            && view.get("agentId").is_none_or(|id| id.as_str().is_some_and(|id| !id.is_empty()))
    });
    (!fine).then(|| "takes { agentId } (whose transcript the main view shows, by its id in $.agent.list()) or {} for the main conversation".into())
}

pub(super) fn view(plugin: &str, args: Value, done: Wait) {
    if let Some(problem) = view_problem(&args) {
        return done(Err(format!("ui.view: {problem} (host check)")));
    }
    if lock(&PANES).columns.is_none() {
        return done(Ok(Some(json!({ "deny": "no main view here" }))));
    }
    if !lock(&PERSON).remove(plugin) {
        crate::skills::debug_log_line(&format!("ui.view {plugin}: denied, not person-initiated (root none)"));
        return done(Ok(Some(json!({ "deny": "not person-initiated" }))));
    }
    let plugin = plugin.to_string();
    let agent_id = args.get("agentId").and_then(Value::as_str).map(str::to_string);
    let said = plugin.clone();
    lock(&VIEWS).push(ViewRequest {
        plugin,
        agent_id,
        done: Box::new(move |outcome| {
            crate::skills::debug_log_line(&format!("ui.view {said}: {outcome}"));
            done(Ok(Some(match outcome {
                "shown" => json!({}),
                "unknown" => json!({ "deny": "no agent under that id" }),
                "hidden" => json!({ "deny": "that agent is not one the tasks list shows" }),
                "ended" => json!({ "deny": "that agent has ended" }),
                "moved" => json!({ "deny": "the view moved meanwhile" }),
                _ => json!({ "deny": "that agent's transcript is not in this session" }),
            })))
        }),
    });
    changed();
}

pub(crate) fn take_view_requests() -> Vec<ViewRequest> {
    std::mem::take(&mut *lock(&VIEWS))
}

const INVALIDATABLE: [&str; 12] = [
    "ui.render", "prompt.section", "prompt.context", "prompt.attachment", "tool.describe", "tool.list", "tool.offer", "command.describe",
    "config.describe", "ui.offer", "ui.title", "ui.verbs",
];

pub(super) fn invalidate_problem(args: &Value) -> Option<String> {
    let event = args.get("event").and_then(Value::as_str);
    if !event.is_some_and(|event| INVALIDATABLE.contains(&event)) {
        return Some("takes \"ui.render\", \"prompt.section\", \"prompt.context\", \"prompt.attachment\", \"tool.describe\", \"tool.list\", \"tool.offer\", \"command.describe\", \"config.describe\", \"ui.offer\", \"ui.title\" or \"ui.verbs\"".into());
    }
    match args.get("agentId") {
        None => None,
        Some(id) if event == Some("tool.offer") && id.as_str().is_some_and(|id| !id.is_empty()) => None,
        Some(_) => Some("takes { agentId } (an agent's id) with \"tool.offer\" alone".into()),
    }
}

pub(crate) fn view_props(fullscreen: bool, scroll: usize, max_scroll: usize, agent_id: Option<String>) -> Value {
    let mut view = Map::new();
    if let Some(agent) = agent_id {
        view.insert("agentId".into(), Value::String(agent));
    }
    if fullscreen {
        view.insert("isScrolledBack".into(), Value::Bool(scroll < max_scroll));
    }
    Value::Object(view)
}

pub(crate) const TEXT_BUDGET: usize = 100_000;

fn js_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn head(text: &str, units: usize) -> &str {
    let mut used = 0;
    for (at, c) in text.char_indices() {
        used += c.len_utf16();
        if used > units {
            return &text[..at];
        }
    }
    text
}

fn cut_mark(more: usize, lead: &str) -> String {
    format!("{lead}\u{2026} {more} more characters, not drawn")
}

struct Budget {
    left: usize,
    fields_left: usize,
    written: usize,
    drawn: usize,
    marked: bool,
    cut: bool,
}

impl Budget {
    fn new() -> Budget {
        Budget { left: TEXT_BUDGET, fields_left: TEXT_BUDGET, written: 0, drawn: 0, marked: false, cut: false }
    }

    fn is_held(&mut self, count: usize) -> bool {
        let held = count <= self.left;
        self.written += count;
        if held {
            self.drawn += count;
            self.left -= count;
        } else {
            self.left = 0;
        }
        self.cut |= !held;
        held
    }

    fn mark_of(&mut self, count: usize) -> String {
        let first = !self.marked;
        self.marked = true;
        if first { cut_mark(count, "") } else { String::new() }
    }

    fn field(&mut self, text: &str) -> String {
        let kept = head(text, self.fields_left).to_string();
        self.written += js_len(text);
        self.drawn += js_len(&kept);
        self.fields_left -= js_len(&kept);
        self.cut |= kept != text;
        kept
    }

    fn shown(&mut self, text: &str, lead: &str) -> String {
        let length = js_len(text);
        self.written += length;
        if length <= self.left {
            self.left -= length;
            self.drawn += length;
            return text.to_string();
        }
        let kept = head(text, self.left).to_string();
        let first = !self.marked;
        self.drawn += js_len(&kept);
        self.left = 0;
        self.marked = true;
        self.cut = true;
        if first { format!("{kept}{}", cut_mark(length - js_len(&kept), lead)) } else { kept }
    }
}

fn shown_props(props: &Value, names: &[&str], budget: &mut Budget) -> Value {
    let mut out = props.clone();
    for name in names {
        if let Some(text) = props.get(*name).and_then(Value::as_str) {
            let shown = budget.shown(text, " ");
            if shown != text {
                out[*name] = json!(shown);
            }
        }
    }
    out
}

fn whole_or_mark(node: &Value, texts: &[String], budget: &mut Budget, beside: usize) -> Value {
    let count = texts.iter().map(|text| js_len(text)).sum::<usize>() + beside;
    if budget.is_held(count) {
        return node.clone();
    }
    let mark = budget.mark_of(count);
    let children: Vec<String> = if mark.is_empty() { Vec::new() } else { vec![mark] };
    json!({ "type": "Text", "children": children })
}

fn button_texts(children: &[Value], with_alt: bool) -> Vec<String> {
    children
        .iter()
        .flat_map(|child| match child {
            Value::String(text) => vec![text.clone()],
            _ => {
                let alt = (with_alt && child.get("type").and_then(Value::as_str) == Some("Text")).then(|| child.get("props").and_then(|props| props.get("alt")).and_then(Value::as_str)).flatten();
                let inner = child.get("children").and_then(Value::as_array).map(|inner| button_texts(inner, with_alt)).unwrap_or_default();
                alt.map(str::to_string).into_iter().chain(inner).collect()
            }
        })
        .collect()
}

fn progress_text(props: &Value) -> String {
    if let Some(text) = props.get("valueText").and_then(Value::as_str) {
        return text.to_string();
    }
    let value = props.get("value").and_then(Value::as_f64);
    let max = props.get("max").and_then(Value::as_f64).unwrap_or(1.0);
    match value.filter(|value| value.is_finite() && max.is_finite() && max > 0.0).map(|value| (value / max).clamp(0.0, 1.0)) {
        None => "Running\u{2026}".into(),
        Some(share) => {
            let percent = if share > 0.0 && share < 1.0 { (share * 100.0).round().clamp(1.0, 99.0) } else { share * 100.0 };
            format!("{percent}%")
        }
    }
}

fn href_len(href: &str) -> usize {
    href.chars().map(|c| if (' '..='~').contains(&c) { 1 } else { 3 * c.len_utf8() }).sum()
}

fn within_budget(node: &Value, budget: &mut Budget) -> Value {
    let kind = node.get("type").and_then(Value::as_str).unwrap_or_default();
    let props = node.get("props").cloned().unwrap_or(Value::Null);
    let text_of = |key: &str| props.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
    let children: Vec<Value> = node.get("children").and_then(Value::as_array).cloned().unwrap_or_default();
    match kind {
        "Code" => {
            let source = text_of("source");
            let shown = budget.shown(&source, "\n");
            if shown == source {
                return node.clone();
            }
            let mut kept = props.clone();
            if let Some(kept) = kept.as_object_mut() {
                kept.remove("format");
                kept.remove("startLine");
                kept.insert("source".into(), json!(shown));
            }
            let mut out = node.clone();
            out["props"] = kept;
            out
        }
        "Markdown" => {
            let text = text_of("text");
            let shown = budget.shown(&text, "\n");
            let links: usize = props.get("pressableLinks").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(js_len).sum();
            let held = budget.is_held(links);
            if shown == text && held {
                return node.clone();
            }
            let mut out = node.clone();
            out["props"]["text"] = json!(shown);
            if !held {
                out["props"]["pressableLinks"] = json!([]);
            }
            out
        }
        "Client" => {
            let data = props.get("props").map_or(4, |data| serde_json::to_string(data).map_or(usize::MAX, |text| js_len(&text)));
            if budget.is_held(js_len(&text_of("key")) + js_len(&text_of("module")) + data) { node.clone() } else { json!({ "type": "Text", "children": [] }) }
        }
        "Button" if children.iter().any(|child| child.is_object() && child.get("type").and_then(Value::as_str) != Some("Text")) => {
            let mut inner = Budget::new();
            within_budget(&json!({ "type": "Box", "children": children }), &mut inner);
            whole_or_mark(node, &[text_of("label")], budget, inner.written)
        }
        "Button" => {
            let label = text_of("label");
            let plain = button_texts(&children, false);
            let with_alt = button_texts(&children, true);
            let texts = if label != plain.concat() { std::iter::once(label).chain(with_alt).collect() } else { with_alt };
            whole_or_mark(node, &texts, budget, 0)
        }
        "Svg" | "Image" => {
            let shown = shown_props(&props, &["alt"], budget);
            if shown == props {
                return node.clone();
            }
            let mut out = node.clone();
            out["props"] = shown;
            out
        }
        "Progress" => whole_or_mark(node, &[text_of("label"), progress_text(&props)], budget, 0),
        "Input" => {
            let mut shown = shown_props(&props, &["label", "placeholder", "submitLabel", "secret"], budget);
            let value = text_of("value");
            let kept = budget.field(&value);
            if kept != value {
                shown["value"] = json!(kept);
            }
            if shown == props {
                return node.clone();
            }
            let mut out = node.clone();
            out["props"] = shown;
            out
        }
        "Select" => {
            let mut texts = vec![props.get("label").and_then(Value::as_str).unwrap_or_default().to_string()];
            texts.extend(props.get("options").and_then(Value::as_array).into_iter().flatten().map(|option| {
                option.get("label").or_else(|| option.get("value")).and_then(Value::as_str).unwrap_or_default().to_string()
            }));
            whole_or_mark(node, &texts, budget, 0)
        }
        "Box" | "Text" | "Link" => {
            if kind == "Link" {
                let href = text_of("href");
                if !href.trim().is_empty() && !budget.is_held(href_len(&href)) {
                    return json!({ "type": "Text", "children": [] });
                }
            }
            let mut out = node.clone();
            if kind == "Box" {
                if let Some(key) = props.get("key") {
                    let shown = key.as_str().map_or_else(|| key.to_string(), str::to_string);
                    if !budget.is_held(js_len(&shown)) {
                        if let Some(kept) = out.get_mut("props").and_then(Value::as_object_mut) {
                            kept.remove("key");
                        }
                    }
                }
            }
            if kind == "Link" && props.get("label").is_some() {
                out["props"] = shown_props(&props, &["label"], budget);
            }
            let alt = (kind == "Text").then(|| props.get("alt")).flatten();
            let alt_text = alt.map(|alt| alt.as_str().map_or_else(|| alt.to_string(), str::to_string)).unwrap_or_default();
            let alt_held = budget.is_held(js_len(&alt_text));
            let drawn: Vec<Value> = children.iter().map(|child| match child {
                Value::String(text) => json!(budget.shown(text, "\n")),
                _ => within_budget(child, budget),
            }).collect();
            if alt_held && out.get("props") == node.get("props") && drawn == children {
                return node.clone();
            }
            if alt.is_some() {
                if let Some(kept) = out.get_mut("props").and_then(Value::as_object_mut) {
                    kept.remove("alt");
                }
            }
            if node.get("children").is_some() {
                out["children"] = Value::Array(drawn);
            }
            out
        }
        _ => node.clone(),
    }
}

pub(crate) fn clip_text(tree: &Value) -> (Value, Option<(usize, usize)>) {
    let mut budget = Budget::new();
    let drawn = within_budget(tree, &mut budget);
    let cut = budget.cut.then_some((budget.written, budget.drawn));
    (drawn, cut)
}

const SHORT_TEXT: usize = 256;
const PROPS_DEPTH: usize = 32;
const TREE_DEPTH: usize = 100;

fn text_length(value: Option<&Value>) -> usize {
    fn read(value: &Value, depth: usize, sum: &mut usize) -> bool {
        match value {
            Value::String(text) => *sum += js_len(text),
            Value::Array(_) | Value::Object(_) if depth > TREE_DEPTH => return true,
            Value::Array(items) => return items.iter().any(|item| read(item, depth + 1, sum)),
            Value::Object(map) => {
                return map.iter().any(|(key, inner)| {
                    *sum += js_len(key);
                    read(inner, depth + 1, sum)
                })
            }
            _ => {}
        }
        false
    }
    let mut sum = 0;
    if let Some(value) = value {
        read(value, 1, &mut sum);
    }
    sum
}

fn kept_weight(value: &Value, depth: usize) -> usize {
    match value {
        Value::String(text) => Some(js_len(text)).filter(|length| *length <= SHORT_TEXT).unwrap_or(0),
        Value::Array(_) | Value::Object(_) if depth > PROPS_DEPTH => usize::MAX,
        Value::Array(items) => items.iter().fold(0, |sum: usize, item| sum.saturating_add(kept_weight(item, depth + 1))),
        Value::Object(map) => map.iter().fold(0, |sum: usize, (key, inner)| sum.saturating_add(js_len(key)).saturating_add(kept_weight(inner, depth + 1))),
        _ => 0,
    }
}

fn shortened(value: &Value, budget: &mut Budget) -> Value {
    match value {
        Value::String(text) if js_len(text) > SHORT_TEXT => Value::String(budget.shown(text, " ")),
        Value::Array(items) => Value::Array(items.iter().map(|item| shortened(item, budget)).collect()),
        Value::Object(map) => Value::Object(map.iter().map(|(key, inner)| (key.clone(), shortened(inner, budget))).collect()),
        other => other.clone(),
    }
}

#[derive(Debug, PartialEq)]
pub(crate) struct OwnProps {
    pub props: Value,
    pub cut: Option<(usize, usize)>,
    pub names: Vec<String>,
}

pub(crate) fn own_props(original: &Value, handed: &Value, trail: &[Value]) -> OwnProps {
    let mut budget = Budget::new();
    let mut names: Vec<String> = Vec::new();
    let mut props = handed.clone();
    if let (Some(map), Some(out)) = (handed.as_object(), props.as_object_mut()) {
        for (key, written) in map {
            let first = original.get(key);
            let mut drawn = Some(written.clone());
            let mut steps = trail.iter();
            while drawn.as_ref() != first && text_length(drawn.as_ref()) > text_length(first) {
                let Some(value) = drawn.as_ref() else { break };
                if kept_weight(value, 0) <= TEXT_BUDGET {
                    drawn = Some(shortened(value, &mut budget));
                    break;
                }
                if !names.contains(key) {
                    names.push(key.clone());
                }
                drawn = steps.next().unwrap_or(original).get(key).cloned();
            }
            match drawn {
                Some(value) if &value == written => {}
                Some(value) => {
                    out.insert(key.clone(), value);
                }
                None => {
                    out.remove(key);
                }
            }
        }
    }
    let cut = budget.cut.then_some((budget.written, TEXT_BUDGET));
    OwnProps { props, cut, names }
}

fn cut_text(component: &str, written: usize, drawn: usize) -> String {
    format!("ui.render ({component}): {written} characters of text are drawn up to the first {drawn}")
}

fn own_props_text(component: &str, names: &[String]) -> String {
    format!(
        "ui.render ({component}): props.{} rewritten with more than {TEXT_BUDGET} characters of keys and short strings, or nested past {PROPS_DEPTH} deep; it is drawn as it was handed down",
        names.join(", props.")
    )
}

static TOLD_NOTES: std::sync::LazyLock<Mutex<HashSet<String>>> = std::sync::LazyLock::new(|| Mutex::new(HashSet::new()));

pub(super) async fn tell_note(engine: &super::Engine, input: &Value, component: &str, kind: &str, text: String) -> Option<String> {
    let loaded: Vec<(String, u64)> = lock(&engine.loaded).iter().map(|(module, environment)| (module.name.clone(), *environment)).collect();
    let mut hearing = Vec::new();
    for (name, environment) in &loaded {
        if engine.hooks_among("ui.render", input, Some(vec![name.clone()])).await {
            hearing.push((name.clone(), *environment));
        }
    }
    let load = hearing.iter().map(|(name, environment)| format!("{name}#{environment}")).collect::<Vec<_>>().join(",");
    let lead = match hearing.as_slice() {
        [(only, _)] => only.clone(),
        _ => "hooks".to_string(),
    };
    if !lock(&TOLD_NOTES).insert(format!("{load} {component} {kind}")) {
        return None;
    }
    let line = format!("{lead}: {text}");
    crate::skills::debug_log_at("WARN", &line);
    Some(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn beside_prompt_list_reorders_only_cells_it_received_and_cannot_draw_its_own_tree() {
        use super::super::tests::{module, rt, session};
        let (dir_a, a) = module("alpha", r#"
            export const register = (on) => {
                on('ui.render', { component: 'BesidePrompt' }, ($, e) => h('Text', {}, e.plugin))
                on('ui.render', { component: 'BesidePromptList' }, ($, e, next) => {
                    const names = e.props.plugins
                    switch (e.viewport.columns) {
                        case 70: return next({ ...e, props: { plugins: names.slice(1) } })
                        case 71: return next({ ...e, props: { plugins: [names[0], names[0]] } })
                        case 72: return next({ ...e, props: { plugins: ['stranger'] } })
                        case 73: return h('Text', {}, 'forged')
                        case 74: throw new Error('closed')
                        default: return next({ ...e, props: { plugins: [...names].reverse() } })
                    }
                }).catch(($, e, next) => e.viewport.columns === 74 ? {type: 'engine', ref: 0} : next(e))
            }
        "#);
        let (dir_b, b) = module("beta", r#"
            export const register = (on) => {
                on('ui.render', { component: 'BesidePrompt' }, ($, e, next) => e.props.isWorking ? next(e) : h('Text', {}, e.plugin))
            }
        "#);
        let engine = super::super::Engine::spawn(vec![a, b]).unwrap();
        rt().block_on(async {
            engine.start(&session()).await;
            for (columns, working, expected) in [
                (80, false, vec!["beta", "alpha"]), (80, true, vec!["alpha"]), (70, false, vec!["beta"]),
                (71, false, vec!["alpha", "beta"]), (72, false, vec!["alpha", "beta"]),
                (73, false, vec!["alpha", "beta"]), (74, false, vec![]),
            ] {
                let input = render_input("BesidePrompt", "site:beside-prompt", None, json!({ "isWorking": working }), Some((columns, 24, true)));
                let tree = settle(&engine, input).await.0.tree.unwrap();
                let labels: Vec<_> = tree["children"].as_array().into_iter().flatten().map(|cell| cell["children"][0].as_str().unwrap()).collect();
                assert_eq!(labels, expected, "{columns} columns, working={working}");
            }
        });
        std::fs::remove_dir_all(dir_a).unwrap();
        std::fs::remove_dir_all(dir_b).unwrap();
    }

    #[test]
    fn a_mod_reads_the_last_fullscreen_selection_and_a_bad_view_is_refused_by_the_host_check() {
        let (dir, engine, rt) = super::super::prompt_box::started("picker", "export const register = (on) => {\n\
              on('prompt.submit', async ($, e, next) => {\n\
                const selected = await $.ui.selection()\n\
                const bad = await $.ui.view({ agentId: '' }).then(() => 'shown', (error) => String(error.message))\n\
                return next({ ...e, text: JSON.stringify(selected) + '|' + bad })\n\
              })\n\
            }\n");
        super::super::set_selection("let x = 1;".into(), None);
        let prompt = super::super::Prompt { text: "go".into(), wait: false, origin: json!({ "kind": "user" }), command: None, attachments: Vec::new() };
        let session = super::super::Session { cwd: dir.clone(), session_id: "s1".into(), interactive: true, model: "claude-test".into(), runtime: std::sync::Weak::new() };
        let outcome = rt.block_on(engine.prompt_submit(&session, &prompt, |_, _| async { None }));
        let Some(super::super::PromptOutcome::Arrived { text, .. }) = outcome else { panic!("the prompt did not arrive: {outcome:?}") };
        assert_eq!(text, "{\"text\":\"let x = 1;\"}|ui.view: takes { agentId } (whose transcript the main view shows, by its id in $.agent.list()) or {} for the main conversation (host check)");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn only_a_waited_dialog_open_where_a_terminal_draws_seats_as_the_screens_dialog() {
        let dialog = json!({ "id": "pick", "placement": "dialog", "wait": true });
        assert!(seats_as_dialog(&dialog, Some(80)), "a narrow terminal still seats a dialog: it waits for no width");
        assert!(!seats_as_dialog(&dialog, None), "no terminal draws: it places as any pane");
        assert!(!seats_as_dialog(&json!({ "id": "pick", "placement": "dialog" }), Some(200)), "without wait it is an inline pane");
        assert!(!seats_as_dialog(&json!({ "id": "pick", "placement": "inline", "wait": true }), Some(200)));
    }

    #[test]
    fn a_toast_argument_is_checked_as_the_reference_checks_it() {
        assert_eq!(toast_problem(&json!({ "text": "x" })), None);
        assert_eq!(toast_problem(&json!({ "text": 3 })).as_deref(), Some("takes a string text"));
        assert_eq!(toast_problem(&json!({ "text": "x", "key": "k" })).as_deref(), Some("key and priority need place: \"bar\""));
        assert_eq!(toast_problem(&json!({ "text": "x", "place": "top" })).as_deref(), Some("place is \"bar\" or left out"));
        assert_eq!(toast_problem(&json!({ "text": "x", "place": "bar", "key": "a b" })).as_deref(), Some("key is 1 to 64 of letters, digits, _ or -"));
        assert_eq!(toast_problem(&json!({ "text": "x", "place": "bar", "priority": "high" })).as_deref(), Some("priority is \"low\", \"medium\" or left out"));
        assert_eq!(toast_problem(&json!({ "text": "", "place": "bar", "isRemoval": true })).as_deref(), Some("isRemoval is true, with a key, or left out"));
        assert_eq!(toast_problem(&json!({ "text": "x", "timeoutMs": 0 })).as_deref(), Some("timeoutMs is a whole number of ms, 1 to 3600000"));
        assert_eq!(toast_problem(&json!({ "text": "x", "place": "bar", "runs": [{ "text": "x", "url": "ftp://a" }] })).as_deref(), Some("a run's url is http or https, with no credentials, up to 2048 characters"));
    }

    #[test]
    fn a_notification_says_which_channel_sent_it() {
        assert_eq!(notify_answer("kitty"), json!({ "isSent": true, "channel": "kitty" }));
        assert_eq!(notify_answer("disabled"), json!({ "isSent": false, "reason": "disabled" }));
        assert_eq!(notify_answer("no_method_available"), json!({ "isSent": false, "reason": "no-channel" }));
        assert_eq!(notify_problem(&json!({ "text": "x", "delayMs": 5, "at": 5 })).map(|text| text.starts_with("give delayMs or at")), Some(true));
    }

    #[test]
    fn an_unasked_pane_waits_for_a_wide_terminal_and_a_wait_hears_the_close() {
        let answers = std::sync::Arc::new(Mutex::new(Vec::new()));
        let keep = |answers: &std::sync::Arc<Mutex<Vec<Value>>>| {
            let answers = answers.clone();
            Box::new(move |answer: Answer| answers.lock().unwrap().push(answer.unwrap().unwrap_or(Value::Null))) as Wait
        };
        set_columns(100);
        open("clock", json!({ "id": "tick-pane-test" }), keep(&answers));
        let reason = answers.lock().unwrap()[0]["reason"].as_str().unwrap_or_default().to_string();
        assert!(reason.starts_with("unasked below 144 columns (100 now): placed when the person opens it"), "{reason}");
        assert_eq!(close(Some("other"), &json!({ "id": "tick-pane-test", "origin": { "kind": "plugin" } })).unwrap_err(), "ui.close: pane \"tick-pane-test\" is held by clock: only clock closes it (host check)");
        set_columns(150);
        assert!(placed_panes().iter().any(|view| view.pane.id == "tick-pane-test"));
        open("clock", json!({ "id": "tick-pane-test", "wait": true }), keep(&answers));
        assert_eq!(answers.lock().unwrap().len(), 1);
        close(Some("clock"), &json!({ "id": "tick-pane-test", "origin": { "kind": "plugin" }, "value": 7 })).unwrap();
        assert_eq!(answers.lock().unwrap()[1], json!({ "isPlaced": true, "origin": { "kind": "plugin" }, "value": 7 }));
        lock(&PANES).columns = None;
    }
}
