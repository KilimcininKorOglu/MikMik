use std::future::Future;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

pub(crate) fn utf16_offset(text: &str, chars: usize) -> usize {
    text.chars().take(chars).map(char::len_utf16).sum()
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ChangeOrigin {
    History,
    Clear,
    Undo,
    Plugin(String),
    Engine,
}

impl ChangeOrigin {
    pub(crate) fn of_write(after: &str) -> Self {
        if after.is_empty() { Self::Clear } else { Self::Engine }
    }

    fn value(&self) -> Value {
        match self {
            Self::History => json!({ "kind": "history" }),
            Self::Clear => json!({ "kind": "clear" }),
            Self::Undo => json!({ "kind": "undo" }),
            Self::Plugin(name) => json!({ "kind": "plugin", "name": name }),
            Self::Engine => json!({ "kind": "engine" }),
        }
    }
}

pub(crate) fn origin_of_action(action: &str, after: &str) -> Option<ChangeOrigin> {
    match action {
        "history:previous" | "history:next" | "autocomplete:previous" | "autocomplete:next" => Some(ChangeOrigin::History),
        "chat:newline" => None,
        _ => Some(ChangeOrigin::of_write(after)),
    }
}

const FILLS_MAX: usize = 8;

#[derive(Debug, PartialEq)]
pub(super) enum Noted {
    Raise(Value),
    Stalled(String),
    Nothing,
}

#[derive(Default)]
pub(super) struct Changes {
    before: Option<String>,
    origin: Option<ChangeOrigin>,
    latest: (String, usize),
    typed_after: Option<String>,
    raising: bool,
    fills: Vec<String>,
    stalled: bool,
}

impl Changes {
    pub(super) fn changed(&mut self, before: &str, text: &str, cursor: usize, origin: ChangeOrigin, hooked: bool) -> Noted {
        if !matches!(origin, ChangeOrigin::Plugin(_)) {
            self.fills.clear();
            self.stalled = false;
        }
        if !hooked {
            self.before = None;
            self.origin = None;
            return Noted::Nothing;
        }
        self.before.get_or_insert_with(|| before.to_string());
        self.origin = Some(origin);
        self.latest = (text.to_string(), cursor);
        self.next(hooked)
    }

    pub(super) fn typed(&mut self, text: &str, cursor: usize) {
        self.fills.clear();
        self.stalled = false;
        if self.before.is_none() {
            self.typed_after = None;
            return;
        }
        self.typed_after = Some(text.to_string());
        self.latest = (text.to_string(), cursor);
    }

    fn next(&mut self, hooked: bool) -> Noted {
        if self.raising {
            return Noted::Nothing;
        }
        let (Some(before), Some(origin)) = (self.before.take(), self.origin.take()) else { return Noted::Nothing };
        let (text, cursor) = self.latest.clone();
        let typed_away = self.typed_after.take().is_some_and(|typed| typed != text);
        if (text == before && !typed_away) || !hooked {
            return Noted::Nothing;
        }
        if let ChangeOrigin::Plugin(name) = &origin {
            if self.fills.len() >= FILLS_MAX {
                if self.stalled {
                    return Noted::Nothing;
                }
                self.stalled = true;
                return Noted::Stalled(stall_text(&self.fills));
            }
            self.fills.push(name.clone());
        }
        self.raising = true;
        Noted::Raise(json!({ "text": text, "cursor": cursor, "origin": origin.value() }))
    }

    pub(super) fn settled(&mut self, hooked: bool) -> Noted {
        self.raising = false;
        self.next(hooked)
    }
}

fn stall_text(fills: &[String]) -> String {
    let mut names: Vec<&str> = fills.iter().map(String::as_str).collect();
    names.sort_unstable();
    names.dedup();
    format!("prompt.change: {} dispatches in a row for fills by {}; not raised again until the box changes another way", fills.len(), names.join(", "))
}

pub(super) async fn raise_change(engine: &super::Engine, input: Value) -> Result<(), String> {
    let raised = engine.raise_with("prompt.change", input, |e| async move { (json!({ "text": e.get("text").cloned().unwrap_or(Value::Null) }), ()) }).await;
    match raised {
        Some(raised) => raised.made.map(drop),
        None => Ok(()),
    }
}

static CHANGES: std::sync::LazyLock<Mutex<Changes>> = std::sync::LazyLock::new(Default::default);

static TOLD: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(crate) fn changed(before: &str, text: &str, cursor: usize, origin: ChangeOrigin) {
    TOLD.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if before == text && lock(&CHANGES).before.is_none() {
        return;
    }
    let hooked = super::may_hear("prompt.change");
    let noted = lock(&CHANGES).changed(before, text, utf16_offset(text, cursor), origin, hooked);
    run_noted(noted);
}

pub(crate) fn told() -> u64 {
    TOLD.load(std::sync::atomic::Ordering::Relaxed)
}

pub(crate) fn typed(before: &str, text: &str, cursor: usize, told_before: u64) {
    if before == text || told() != told_before {
        return;
    }
    lock(&CHANGES).typed(text, utf16_offset(text, cursor));
}

fn run_noted(noted: Noted) {
    match noted {
        Noted::Nothing => {}
        Noted::Stalled(line) => crate::skills::debug_log_at("WARN", &line),
        Noted::Raise(input) => {
            let Some(engine) = super::current() else { return };
            let Some(io) = super::IO_RUNTIME.as_ref() else { return };
            io.spawn(async move {
                if let Err(error) = raise_change(&engine, input).await {
                    crate::skills::debug_log_line(&format!("prompt.change: {error}"));
                }
                let noted = lock(&CHANGES).settled(super::may_hear("prompt.change"));
                run_noted(noted);
            });
        }
    }
}

pub(crate) fn ask_input(text: &str, cursor: usize) -> Option<Value> {
    let units: Vec<u16> = text.encode_utf16().collect();
    let end = cursor.min(units.len());
    let mut start = end;
    while start > 0 && !js_space(units[start - 1]) {
        start -= 1;
    }
    if start == end {
        return None;
    }
    let token = String::from_utf16_lossy(&units[start..end]);
    Some(json!({ "text": text, "cursor": end, "token": token, "start": start }))
}

fn js_space(unit: u16) -> bool {
    matches!(unit, 0x09..=0x0D | 0x20 | 0xA0 | 0x1680 | 0x2000..=0x200A | 0x2028 | 0x2029 | 0x202F | 0x205F | 0x3000 | 0xFEFF)
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Suggestion {
    pub id: String,
    pub text: String,
    pub display: String,
    pub description: Option<String>,
}

pub(crate) fn rows_of(made: &Value, clean: impl Fn(&str) -> String) -> Vec<Suggestion> {
    let runs = |text: &str| {
        let mut out = String::with_capacity(text.len());
        let mut in_run = false;
        for c in text.chars() {
            if !c.is_whitespace() {
                out.push(c);
            } else if !in_run {
                out.push(' ');
            }
            in_run = c.is_whitespace();
        }
        out
    };
    let collapse = |text: &str| runs(text).trim().to_string();
    let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let listed = made.get("suggestions").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    listed
        .iter()
        .filter_map(|row| {
            let text = clean(row.get("text").and_then(Value::as_str)?);
            if text.is_empty() {
                return None;
            }
            let label = row.get("label").and_then(Value::as_str).map(collapse).filter(|label| !label.is_empty());
            let description = row.get("description").and_then(Value::as_str).map(str::to_string);
            let count = seen.entry(text.clone()).or_default();
            let id = format!("autocomplete-{count}-{text}");
            *count += 1;
            let display = runs(&label.unwrap_or_else(|| text.clone()));
            Some(Suggestion { id, text, display, description })
        })
        .collect()
}

pub(super) async fn raise_autocomplete(engine: &super::Engine, input: Value) -> Result<Value, String> {
    let raised = engine.raise_with("prompt.autocomplete", input, |_| async { (json!({ "suggestions": [] }), ()) }).await;
    raised.map_or(Ok(json!({ "suggestions": [] })), |raised| raised.made)
}

const STALE: Duration = Duration::from_millis(150);

#[derive(Default)]
struct Asked {
    current: Option<(String, usize, usize)>,
    answered: Option<(String, usize, usize)>,
    rows: Vec<Suggestion>,
    replaced: Option<Instant>,
    raising: bool,
    dropped: Option<String>,
}

static ASKED: std::sync::LazyLock<Mutex<Asked>> = std::sync::LazyLock::new(Default::default);

pub(crate) fn ask(text: &str, cursor: usize, clean: fn(&str) -> String) {
    let hooked = super::may_hear("prompt.autocomplete");
    let mut asked = lock(&ASKED);
    let input = if hooked && asked.dropped.as_deref() != Some(text) { ask_input(text, utf16_offset(text, cursor)) } else { None };
    if asked.dropped.as_deref() != Some(text) {
        asked.dropped = None;
    }
    let key = input.as_ref().map(|input| (text.to_string(), input["cursor"].as_u64().unwrap_or(0) as usize, input["start"].as_u64().unwrap_or(0) as usize));
    if key == asked.current {
        return;
    }
    let same_token = matches!((&key, &asked.current), (Some((text, _, start)), Some((was, _, was_start))) if start == was_start && prefix(text, *start) == prefix(was, *was_start));
    if !same_token && (!asked.rows.is_empty() || asked.answered.is_some()) {
        asked.rows.clear();
        asked.answered = None;
        super::ui::changed();
    }
    asked.replaced = Some(Instant::now());
    asked.current = key;
    if let Some(input) = input.filter(|_| !asked.raising) {
        asked.raising = true;
        drop(asked);
        spawn_ask(input, clean);
    }
}

fn prefix(text: &str, start: usize) -> String {
    String::from_utf16_lossy(&text.encode_utf16().take(start).collect::<Vec<_>>())
}

fn spawn_ask(input: Value, clean: fn(&str) -> String) {
    let (Some(engine), Some(io)) = (super::current(), super::IO_RUNTIME.as_ref()) else {
        lock(&ASKED).raising = false;
        return;
    };
    io.spawn(async move {
        let rows = match raise_autocomplete(&engine, input.clone()).await {
            Ok(made) => rows_of(&made, clean),
            Err(error) => {
                crate::skills::debug_log_at("ERROR", &format!("prompt.autocomplete: {error}; no row added"));
                Vec::new()
            }
        };
        let key = (input["text"].as_str().unwrap_or_default().to_string(), input["cursor"].as_u64().unwrap_or(0) as usize, input["start"].as_u64().unwrap_or(0) as usize);
        let mut asked = lock(&ASKED);
        asked.raising = false;
        if asked.current.as_ref() == Some(&key) {
            asked.answered = (!rows.is_empty()).then(|| key.clone());
            asked.rows = rows;
            asked.replaced = None;
            super::ui::changed();
            return;
        }
        let Some((text, cursor, _)) = asked.current.clone() else { return };
        asked.raising = true;
        drop(asked);
        match ask_input(&text, cursor) {
            Some(next) => spawn_ask(next, clean),
            None => lock(&ASKED).raising = false,
        }
    });
}

pub(crate) fn rows(text: &str, cursor: usize) -> Vec<Suggestion> {
    let asked = lock(&ASKED);
    let Some((answered, at, _)) = &asked.answered else { return Vec::new() };
    let exact = answered == text && *at == utf16_offset(text, cursor);
    let fresh = asked.replaced.is_some_and(|replaced| replaced.elapsed() < STALE);
    if exact || fresh { asked.rows.clone() } else { Vec::new() }
}

pub(crate) fn token_range(text: &str, cursor: usize) -> (usize, usize) {
    let chars: Vec<char> = text.chars().collect();
    let end = cursor.min(chars.len());
    let mut start = end;
    while start > 0 && !chars[start - 1].encode_utf16(&mut [0; 2]).iter().all(|unit| js_space(*unit)) {
        start -= 1;
    }
    (start, end)
}

pub(crate) fn taken(text: &str, cursor: usize, row: &Suggestion) -> (String, usize) {
    let (start, end) = token_range(text, cursor);
    let mut out: String = text.chars().take(start).collect();
    out.push_str(&row.text);
    let caret = out.chars().count();
    out.extend(text.chars().skip(end));
    (out, caret)
}

pub(crate) fn take(text: &str, cursor: usize, row: &Suggestion) -> (usize, usize) {
    let (out, _) = taken(text, cursor, row);
    let mut asked = lock(&ASKED);
    asked.dropped = Some(out);
    asked.current = None;
    asked.answered = None;
    asked.rows.clear();
    token_range(text, cursor)
}

pub(crate) fn char_offset(text: &str, units: usize) -> usize {
    let mut seen = 0;
    text.chars()
        .take_while(|c| {
            seen += c.len_utf16();
            seen <= units
        })
        .count()
}

#[derive(Debug)]
pub(crate) enum BoxAsk {
    Fill { text: String, mode: String, cursor: Option<usize>, plugin: String },
    Suggest { text: String, session: String },
    Read,
}

type Waiting = (BoxAsk, tokio::sync::oneshot::Sender<Value>);

static BOUND: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static WAITING: Mutex<Vec<Waiting>> = Mutex::new(Vec::new());
type SuggestReply = Box<dyn FnOnce(super::engine::Answer) + Send>;
static SUGGESTIONS: Mutex<Vec<(String, SuggestReply)>> = Mutex::new(Vec::new());

pub(super) fn suggest(text: &str, done: SuggestReply) {
    let mut pending = lock(&SUGGESTIONS);
    if !BOUND.load(std::sync::atomic::Ordering::SeqCst) {
        drop(pending);
        return done(Ok(Some(json!({ "isShown": false }))));
    }
    pending.push((text.to_string(), done));
    drop(pending);
    crate::tui::wake();
}

async fn raise_suggestion<F, Fut>(engine: &super::Engine, text: String, mut show: F) -> Result<Value, String>
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = bool>,
{
    let input = json!({ "origin": { "kind": "suggestion" }, "text": text });
    let Some(mut dispatch) = engine.dispatch("prompt.suggest", input).await else {
        return Ok(json!({ "isShown": show(text).await }));
    };
    loop {
        match dispatch.step().await {
            super::Step::Core { call, mut input } => {
                let shown = match input["text"].take() {
                    Value::String(text) => show(text).await,
                    _ => false,
                };
                dispatch.reply(call, Ok(json!({ "isShown": shown })));
            }
            super::Step::Done(made) => return made,
        }
    }
}

pub(crate) async fn engine_suggestion(text: String, session: String) {
    let Some(engine) = super::current() else { return };
    let result = raise_suggestion(&engine, text, |text| {
        let ask = BoxAsk::Suggest { text, session: session.clone() };
        async move { ask_box(ask).await.is_some_and(|answer| answer["isShown"] == true) }
    }).await;
    if let Err(error) = result {
        crate::skills::debug_log_at("ERROR", &format!("prompt.suggest: {error}"));
    }
}

pub(crate) fn service_suggestions(mut show: impl FnMut(&str) -> bool) {
    let pending = std::mem::take(&mut *lock(&SUGGESTIONS));
    for (text, done) in pending {
        done(Ok(Some(json!({ "isShown": show(&text) }))));
    }
}

pub(crate) fn bind(bound: bool) {
    BOUND.store(bound, std::sync::atomic::Ordering::SeqCst);
    if !bound {
        lock(&WAITING).clear();
        service_suggestions(|_| false);
    }
}

pub(crate) fn take_asks() -> Vec<Waiting> {
    std::mem::take(&mut *lock(&WAITING))
}

pub(super) async fn ask_box(ask: BoxAsk) -> Option<Value> {
    if !BOUND.load(std::sync::atomic::Ordering::SeqCst) {
        return None;
    }
    let (reply, answer) = tokio::sync::oneshot::channel();
    lock(&WAITING).push((ask, reply));
    crate::tui::wake();
    answer.await.ok()
}

fn box_of(read: Option<Value>) -> Value {
    match read {
        Some(made) if made.get("text").is_some_and(Value::is_string) && made.get("cursor").and_then(Value::as_u64).is_some() => {
            json!({ "text": made["text"], "cursor": made["cursor"] })
        }
        _ => json!({ "text": "", "cursor": 0 }),
    }
}

pub(super) async fn read<A, F>(plugin: &str, ask: A) -> Value
where
    A: Fn(BoxAsk) -> F,
    F: Future<Output = Option<Value>>,
{
    let read = ask(BoxAsk::Read).await;
    if read.is_none() {
        crate::skills::debug_log_line(&format!("$.prompt.read ({plugin}): no prompt box bound; the empty box"));
    }
    box_of(read)
}

async fn write_box<A, F>(e: &Value, ask: A) -> Value
where
    A: Fn(BoxAsk) -> F,
    F: Future<Output = Option<Value>>,
{
    let fill = BoxAsk::Fill {
        text: e.get("text").and_then(Value::as_str).unwrap_or_default().to_string(),
        mode: e.get("mode").and_then(Value::as_str).unwrap_or("replace").to_string(),
        cursor: e.get("cursor").and_then(Value::as_i64).map(|cursor| cursor.max(0) as usize),
        plugin: e.pointer("/origin/name").and_then(Value::as_str).unwrap_or_default().to_string(),
    };
    ask(fill).await.unwrap_or_else(|| json!({ "isFilled": false, "refusal": "no_composer" }))
}

pub(super) async fn fill<A, F>(engine: &super::Engine, plugin: &str, args: &Value, reads: Result<(), String>, ask: A) -> Result<Value, String>
where
    A: Fn(BoxAsk) -> F + Clone,
    F: Future<Output = Option<Value>>,
{
    let text = args.get("text").and_then(Value::as_str).unwrap_or_default();
    let mode = args.get("mode").and_then(Value::as_str).unwrap_or("replace");
    let mut input = json!({ "text": text, "mode": mode, "origin": { "kind": "plugin", "name": plugin } });
    for key in ["decorations", "cursor"] {
        if let Some(value) = args.get(key) {
            input[key] = value.clone();
        }
    }
    let core = |e: Value| {
        let ask = ask.clone();
        async move { (write_box(&e, ask).await, ()) }
    };
    let made = match engine.raise_as("prompt.fill", input.clone(), Some(plugin), core).await {
        Some(raised) => raised.made?,
        None => write_box(&input, ask.clone()).await,
    };
    let is_filled = made.get("isFilled") == Some(&Value::Bool(true));
    let refusal = made.get("refusal").and_then(Value::as_str).map(str::to_string);
    let told = if is_filled { "filled" } else { refusal.as_deref().unwrap_or("not filled") };
    crate::skills::debug_log_line(&format!("prompt.fill (plugin, {mode}): {} chars, {told}", text.encode_utf16().count()));
    let after = match reads {
        Err(reason) => {
            crate::skills::debug_log_line(&format!("prompt.fill ({plugin}): the box goes to plugins that call $.prompt.read; none ({reason})"));
            box_of(None)
        }
        Ok(()) => {
            let core = |_: Value| {
                let ask = ask.clone();
                let plugin = plugin.to_string();
                async move { (read(&plugin, ask).await, ()) }
            };
            match engine.raise_as("prompt.read", json!({}), Some(plugin), core).await {
                Some(raised) => match raised.made {
                    Ok(made) => box_of(Some(made)),
                    Err(error) => {
                        crate::skills::debug_log_line(&format!("prompt.fill ({plugin}): the box is not answered: {error}"));
                        box_of(None)
                    }
                },
                None => read(plugin, ask).await,
            }
        }
    };
    let mut answer = json!({ "isFilled": is_filled, "text": after["text"], "cursor": after["cursor"] });
    if let Some(refusal) = refusal {
        answer["refusal"] = json!(refusal);
    }
    Ok(answer)
}

#[cfg(test)]
pub(super) fn started(name: &str, source: &str) -> (std::path::PathBuf, super::Engine, tokio::runtime::Runtime) {
    let dir = std::env::temp_dir().join(format!("claude-mods-box-{name}-{}", uuid::Uuid::new_v4()));
    let root = dir.join(name);
    std::fs::create_dir_all(root.join("hooks")).unwrap();
    let entry = root.join("hooks").join("register.ts");
    std::fs::write(&entry, source).unwrap();
    let declared = super::Declared {
        name: name.into(),
        storage_id: format!("{name}@market"),
        root,
        entry: "./register.ts".into(),
        files: vec![entry],
        user_config: serde_json::Map::new(),
        stamp: Vec::new(),
    };
    let engine = super::Engine::spawn(vec![declared]).unwrap();
    let session = super::Session { cwd: dir.clone(), session_id: "s1".into(), interactive: true, model: "claude-test".into(), runtime: std::sync::Weak::new() };
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(engine.start(&session));
    (dir, engine, rt)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mod_hears_each_change_no_typed_edit_made_with_its_origin() {
        let (dir, engine, rt) = started("watch", "export const register = (on) => {\n\
              on('prompt.change', { origin: { kind: 'history' } }, ($, e, next) => { $.ui.status('recalled ' + e.text + ' @' + e.cursor); return next(e) })\n\
              on('prompt.change', async ($, e, next) => {\n\
                if (e.origin.kind === 'undo') return next({ ...e, text: 'mine' })\n\
                const made = await next(e)\n\
                $.ui.toast(e.origin.kind + ':' + made.text)\n\
                return made\n\
              })\n\
            }\n");
        rt.block_on(async {
            let mut changes = Changes::default();
            let Noted::Raise(input) = changes.changed("", "fix \u{1F41B} now", 10, ChangeOrigin::History, true) else { panic!("not raised") };
            raise_change(&engine, input).await.unwrap();
            assert_eq!(engine.statuses(), vec![("watch".to_string(), "recalled fix \u{1F41B} now @10".to_string())]);
            assert_eq!(engine.take_toasts().into_iter().map(|toast| toast.text).collect::<Vec<_>>(), ["history:fix \u{1F41B} now"]);
            assert_eq!(changes.settled(true), Noted::Nothing);
            let Noted::Raise(input) = changes.changed("fix \u{1F41B} now", "", 0, ChangeOrigin::Clear, true) else { panic!("not raised") };
            raise_change(&engine, input).await.unwrap();
            assert_eq!(engine.take_toasts().into_iter().map(|toast| toast.text).collect::<Vec<_>>(), ["clear:"]);
            assert_eq!(engine.statuses().len(), 1, "the history hook does not hear a clear");
            assert_eq!(changes.settled(true), Noted::Nothing);
            let Noted::Raise(input) = changes.changed("", "fix", 3, ChangeOrigin::Undo, true) else { panic!("not raised") };
            raise_change(&engine, input).await.unwrap();
            assert!(engine.take_toasts().is_empty(), "the hook that rewrote the text was skipped");
            assert!(engine.host.state().failures.contains_key("watch#1 prompt.change threw"), "its failure is reported");
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_mod_adds_typeahead_rows_for_the_token_at_the_caret() {
        let (dir, engine, rt) = started("issues", "export const register = (on) => {\n\
              on('prompt.autocomplete', { token: /^#/ }, async ($, e, next) => ({ suggestions: [...(await next(e)).suggestions, { text: '#123', label: ' Fix  the bug ', description: e.token + '@' + e.start }] }))\n\
              on('prompt.autocomplete', { token: '!!' }, () => ({ suggestions: [{ label: 'no text' }] }))\n\
            }\n");
        rt.block_on(async {
            let input = ask_input("see #1 now", 6).unwrap();
            let rows = rows_of(&raise_autocomplete(&engine, input).await.unwrap(), str::to_string);
            assert_eq!(rows, [Suggestion { id: "autocomplete-0-#123".into(), text: "#123".into(), display: "Fix the bug".into(), description: Some("#1@4".into()) }]);
            assert_eq!(taken("see #1 now", 6, &rows[0]), ("see #123 now".to_string(), 8));
            let plain = raise_autocomplete(&engine, ask_input("see x", 5).unwrap()).await.unwrap();
            assert_eq!(plain, json!({ "suggestions": [] }));
            let skipped = raise_autocomplete(&engine, ask_input("!!", 2).unwrap()).await.unwrap();
            assert_eq!(skipped, json!({ "suggestions": [] }));
            assert!(engine.host.state().failures.contains_key("issues#1 prompt.autocomplete shape"), "its wrong shape is reported");
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_change_is_raised_once_for_its_batch_and_the_next_after_it_settles() {
        let mut changes = Changes::default();
        let Noted::Raise(first) = changes.changed("", "fix the bug", 11, ChangeOrigin::History, true) else { panic!("not raised") };
        assert_eq!(first, json!({ "text": "fix the bug", "cursor": 11, "origin": { "kind": "history" } }));
        assert_eq!(changes.changed("fix the bug", "older", 5, ChangeOrigin::History, true), Noted::Nothing);
        assert_eq!(changes.changed("older", "", 0, ChangeOrigin::Clear, true), Noted::Nothing);
        assert_eq!(changes.settled(true), Noted::Raise(json!({ "text": "", "cursor": 0, "origin": { "kind": "clear" } })));
        assert_eq!(changes.settled(true), Noted::Nothing);
        let Noted::Raise(_) = changes.changed("", "x", 1, ChangeOrigin::Undo, true) else { panic!() };
        assert_eq!(changes.changed("x", "", 0, ChangeOrigin::Undo, true), Noted::Nothing);
        assert_eq!(changes.settled(true), Noted::Raise(json!({ "text": "", "cursor": 0, "origin": { "kind": "undo" } })));
        assert_eq!(changes.settled(true), Noted::Nothing);
        assert_eq!(changes.changed("", "y", 1, ChangeOrigin::Engine, false), Noted::Nothing);
    }

    #[test]
    fn fills_in_a_row_stall_the_event_until_the_box_changes_another_way() {
        let mut changes = Changes::default();
        for round in 0..FILLS_MAX {
            let name = if round % 2 == 0 { "zeta" } else { "alpha" };
            assert!(matches!(changes.changed("", &format!("t{round}"), 2, ChangeOrigin::Plugin(name.into()), true), Noted::Raise(_)));
            assert_eq!(changes.settled(true), Noted::Nothing);
        }
        assert_eq!(
            changes.changed("", "t9", 2, ChangeOrigin::Plugin("zeta".into()), true),
            Noted::Stalled("prompt.change: 8 dispatches in a row for fills by alpha, zeta; not raised again until the box changes another way".into())
        );
        assert_eq!(changes.changed("", "t10", 3, ChangeOrigin::Plugin("zeta".into()), true), Noted::Nothing);
        assert!(matches!(changes.changed("t10", "t11", 3, ChangeOrigin::History, true), Noted::Raise(_)));
        assert_eq!(changes.settled(true), Noted::Nothing);
        assert!(matches!(changes.changed("", "t12", 3, ChangeOrigin::Plugin("zeta".into()), true), Noted::Raise(_)));
    }

    #[test]
    fn the_token_is_the_run_of_non_whitespace_ending_at_the_caret_in_utf16_units() {
        assert_eq!(ask_input("see #12", 7), Some(json!({ "text": "see #12", "cursor": 7, "token": "#12", "start": 4 })));
        assert_eq!(ask_input("see #12", 4), None, "the caret after a space ends no token");
        assert_eq!(ask_input("a\u{1F600}b c", 4), Some(json!({ "text": "a\u{1F600}b c", "cursor": 4, "token": "a\u{1F600}b", "start": 0 })));
        assert_eq!(ask_input("x\u{feff}y", 3), Some(json!({ "text": "x\u{feff}y", "cursor": 3, "token": "y", "start": 2 })));
        assert_eq!(ask_input("abc", 99).unwrap()["cursor"], 3);
        assert_eq!(utf16_offset("a\u{1F600}b", 2), 3);
    }

    #[test]
    fn settled_rows_drop_empty_texts_collapse_labels_and_number_repeats() {
        let made = json!({ "suggestions": [
            { "text": "#123", "label": "  #123   fix\tthe   bug ", "description": "open" },
            { "text": "\u{200b}" },
            { "text": "#123" },
            { "text": "#7", "label": "   " },
        ] });
        let rows = rows_of(&made, |text| text.replace('\u{200b}', ""));
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0], Suggestion { id: "autocomplete-0-#123".into(), text: "#123".into(), display: "#123 fix the bug".into(), description: Some("open".into()) });
        assert_eq!((rows[1].id.as_str(), rows[1].display.as_str()), ("autocomplete-1-#123", "#123"));
        assert_eq!(rows[2].display, "#7", "a blank label shows the text");
    }

    #[test]
    fn keys_typed_while_a_raise_is_in_flight_join_the_next_raise() {
        let mut changes = Changes::default();
        let Noted::Raise(_) = changes.changed("", "fix", 3, ChangeOrigin::History, true) else { panic!("not raised") };
        assert_eq!(changes.changed("fix", "older", 5, ChangeOrigin::History, true), Noted::Nothing);
        changes.typed("older!", 6);
        changes.typed("older!?", 7);
        assert_eq!(changes.settled(true), Noted::Raise(json!({ "text": "older!?", "cursor": 7, "origin": { "kind": "history" } })));
        changes.typed("x", 1);
        assert_eq!(changes.settled(true), Noted::Nothing);
        let Noted::Raise(_) = changes.changed("x", "y", 1, ChangeOrigin::Undo, true) else { panic!("not raised") };
        assert_eq!(changes.changed("y", "a", 1, ChangeOrigin::History, true), Noted::Nothing);
        changes.typed("ab", 2);
        assert_eq!(changes.changed("ab", "y", 1, ChangeOrigin::Undo, true), Noted::Nothing);
        assert_eq!(changes.settled(true), Noted::Raise(json!({ "text": "y", "cursor": 1, "origin": { "kind": "undo" } })));
    }

    #[test]
    fn taking_a_row_replaces_only_the_token_before_the_caret() {
        let row = Suggestion { id: "autocomplete-0-#123".into(), text: "#123".into(), display: "#123".into(), description: None };
        let text = "[Pasted text #1 +3 lines] see #1 [Pasted text #2 +9 lines]";
        assert_eq!(token_range(text, 32), (30, 32));
        assert_eq!(taken(text, 32, &row), ("[Pasted text #1 +3 lines] see #123 [Pasted text #2 +9 lines]".to_string(), 34));
        assert_eq!(char_offset("a\u{1F600}b", 3), 2);
        assert_eq!(char_offset("a\u{1F600}b", 2), 1, "a unit inside a character counts from its start");
    }

    #[test]
    fn engine_suggestions_show_only_at_next_and_report_the_box_answer() {
        let (dir, engine, rt) = started("suggest", r#"
            export const register = (on) => {
              on('prompt.suggest', { origin: { kind: 'suggestion' } }, ($, e, next) =>
                e.text === 'drop' ? { isShown: false } : next({ ...e, text: 'edited ' + e.text }))
            }
        "#);
        let mut proposed = Vec::new();
        for (text, shown) in [("drop", false), ("busy", false), ("ready", true)] {
            let made = rt.block_on(raise_suggestion(&engine, text.into(), |value| {
                let accepted = value == "edited ready";
                proposed.push(value);
                std::future::ready(accepted)
            })).unwrap();
            assert_eq!(made, json!({ "isShown": shown }));
        }
        assert_eq!(proposed, ["edited busy", "edited ready"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_mod_fills_the_box_as_its_own_change_and_reads_it_back_only_if_it_calls_read() {
        let (dir, engine, rt) = started("filler", "export const register = (on) => {\n\
              on('prompt.fill', ($, e, next) => next({ ...e, text: e.text + '!' + e.origin.name + '/' + e.mode }))\n\
            }\n");
        let boxed = std::sync::Arc::new(Mutex::new(String::from("old")));
        let ask = {
            let boxed = boxed.clone();
            move |ask: BoxAsk| {
                let boxed = boxed.clone();
                async move {
                    let mut text = lock(&boxed);
                    match ask {
                        BoxAsk::Fill { text: filled, mode, .. } => {
                            if mode == "append" {
                                text.push_str(&filled);
                            } else {
                                *text = filled;
                            }
                            Some(json!({ "isFilled": true }))
                        }
                        BoxAsk::Read => Some(json!({ "text": text.clone(), "cursor": text.encode_utf16().count() })),
                        BoxAsk::Suggest { .. } => panic!("unexpected suggestion while filling"),
                    }
                }
            }
        };
        rt.block_on(async {
            let made = fill(&engine, "filler", &json!({ "text": "fix it" }), Ok(()), ask.clone()).await.unwrap();
            assert_eq!(made, json!({ "isFilled": true, "text": "fix it!filler/replace", "cursor": 21 }));
            let made = fill(&engine, "filler", &json!({ "text": " now", "mode": "append" }), Err("its hooks module does not call it".into()), ask.clone()).await.unwrap();
            assert_eq!(made, json!({ "isFilled": true, "text": "", "cursor": 0 }));
            assert_eq!(*lock(&boxed), "fix it!filler/replace now!filler/append");
            let unbound = fill(&engine, "filler", &json!({ "text": "x" }), Ok(()), |_: BoxAsk| async { None }).await.unwrap();
            assert_eq!(unbound, json!({ "isFilled": false, "refusal": "no_composer", "text": "", "cursor": 0 }));
        });
        let _ = std::fs::remove_dir_all(dir);
    }
}
