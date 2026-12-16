use std::sync::{Mutex, Weak};

use serde_json::{json, Value};

use super::engine::Answer;
use crate::transcript::{InputContent, PluginOrigin, QueuePriority, Queued, QueuedOrigin};

const CONSENT_MAX: usize = 4096;

struct Pending {
    uuid: String,
    turn_text: String,
    origin: Value,
    plugin: String,
    by_person: bool,
    settle: Box<dyn FnOnce(Answer) + Send>,
}

static PENDING: Mutex<Vec<Pending>> = Mutex::new(Vec::new());
static FOR_TERMINAL: Mutex<Vec<Queued>> = Mutex::new(Vec::new());

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

fn is_command(text: &str) -> bool {
    text.trim_start().starts_with('/')
}

fn problem(args: &Value) -> Option<String> {
    let text = args.get("text").and_then(Value::as_str).filter(|text| !text.trim().is_empty());
    let Some(text) = text else { return Some("takes { text } (a non-empty prompt)".into()) };
    if is_command(text) {
        return Some("submits a prompt to the model; a text beginning with / would run a command as the user; run one with $.command.run({ command })".into());
    }
    if args.get("attachments").and_then(Value::as_array).is_some_and(|attachments| !attachments.is_empty()) {
        return Some("takes text alone; attachments cannot be submitted".into());
    }
    if args.get("asUser").is_some_and(|value| !value.is_boolean()) {
        return Some("takes { asUser } as a boolean".into());
    }
    if args.get("wait").is_some_and(|value| !value.is_boolean()) {
        return Some("takes { wait } as a boolean".into());
    }
    if let Some(consent) = args.get("consent") {
        let valid = consent.as_str().is_some_and(|consent| !consent.trim().is_empty() && consent.encode_utf16().count() <= CONSENT_MAX);
        if !valid || args.get("wait") == Some(&Value::Bool(false)) {
            return Some(format!("takes {{ consent }} as a non-blank string of at most {CONSENT_MAX} characters, and not with {{ wait: false }}"));
        }
    }
    None
}

pub(super) fn submit(plugin: &str, args: &Value, runtime: &Weak<crate::tools::Runtime>, by_person: bool, done: Box<dyn FnOnce(Answer) + Send>) {
    if let Some(problem) = problem(args) {
        return done(Err(format!("{plugin}: $.prompt.submit {problem}")));
    }
    let Some(rt) = runtime.upgrade() else {
        return done(Err(format!("{plugin}: $.prompt.submit: no session is bound to submit to")));
    };
    let text = args.get("text").and_then(Value::as_str).unwrap_or_default().to_string();
    let as_user = args.get("asUser") == Some(&Value::Bool(true));
    let enters_turn = args.get("wait") == Some(&Value::Bool(false));
    let consented = args.get("consent").is_some() && by_person;
    crate::skills::debug_log_line(&format!("$.prompt.submit ({plugin}): {} chars", text.encode_utf16().count()));
    let origin = PluginOrigin::new(plugin, as_user);
    let queued = Queued {
        content: InputContent::Text(text),
        uuid: uuid::Uuid::new_v4().to_string(),
        delivery: uuid::Uuid::new_v4().to_string(),
        arrived: crate::transcript::now_iso(),
        origin: QueuedOrigin::Plugin(origin),
        priority: if enters_turn { QueuePriority::Next } else { QueuePriority::Later },
    };
    let event_origin = origin.as_value();
    lock(&PENDING).push(Pending {
        uuid: queued.uuid.clone(),
        turn_text: queued.turn_text(),
        origin: event_origin,
        plugin: plugin.to_string(),
        by_person: consented,
        settle: done,
    });
    rt.journal_push_queued(&queued);
    if rt.interactive {
        lock(&FOR_TERMINAL).push(queued);
        crate::tui::wake();
        return;
    }
    let prompt = queued.turn_text();
    let session = rt.session.clone();
    // The enqueue row goes down off the worker: the session may be held by
    // a raise waiting on it.
    let _ = std::thread::Builder::new().name("hooks-submit".into()).spawn(move || {
        if let Ok(mut guard) = session.lock() {
            if let Some(session) = guard.as_mut() {
                session.record_enqueue(&prompt);
            }
        }
    });
    if let Ok(mut queue) = rt.inbound.lock() {
        queue.push_back(queued);
    }
    rt.inbound_notify.notify_waiters();
}

pub(crate) fn take_for_terminal() -> Vec<Queued> {
    std::mem::take(&mut *lock(&FOR_TERMINAL))
}

pub(crate) fn origin_for(text: &str) -> Value {
    lock(&PENDING).iter().find(|pending| pending.turn_text == text).map_or_else(|| json!({ "kind": "user" }), |pending| pending.origin.clone())
}

pub(crate) fn raised_by(text: &str) -> Option<(String, bool)> {
    lock(&PENDING).iter().find(|pending| pending.turn_text == text).map(|pending| (pending.plugin.clone(), pending.by_person))
}

pub(crate) fn queued_under(text: &str) -> Option<String> {
    raised_by(text).map(|(plugin, _)| plugin)
}

pub(crate) fn settle(rt: &crate::tools::Runtime, answer: &str) {
    let queued: Vec<String> = rt.inbound.lock().map(|queue| queue.iter().map(|item| item.uuid.clone()).collect()).unwrap_or_default();
    let waiting: Vec<String> = lock(&FOR_TERMINAL).iter().map(|item| item.uuid.clone()).collect();
    let taken: Vec<Pending> = {
        let mut pending = lock(&PENDING);
        let (taken, kept): (Vec<Pending>, Vec<Pending>) =
            std::mem::take(&mut *pending).into_iter().partition(|item| !queued.contains(&item.uuid) && !waiting.contains(&item.uuid));
        *pending = kept;
        taken
    };
    for item in taken {
        (item.settle)(Ok(Some(json!({ "text": answer }))));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_prompt_is_checked_as_the_host_checks_it() {
        assert_eq!(problem(&json!({ "text": "  " })).as_deref(), Some("takes { text } (a non-empty prompt)"));
        assert!(problem(&json!({ "text": " /compact" })).unwrap().starts_with("submits a prompt to the model"));
        assert_eq!(problem(&json!({ "text": "go", "wait": "no" })).as_deref(), Some("takes { wait } as a boolean"));
        assert_eq!(
            problem(&json!({ "text": "go", "consent": "yes", "wait": false })).as_deref(),
            Some("takes { consent } as a non-blank string of at most 4096 characters, and not with { wait: false }")
        );
        assert_eq!(problem(&json!({ "text": "go", "consent": "yes", "asUser": true })), None);
    }

    #[test]
    fn a_plugin_prompt_names_its_plugin_between_turns_and_mid_turn() {
        let item = Queued {
            content: InputContent::Text("check CI".into()),
            uuid: String::new(),
            delivery: String::new(),
            arrived: String::new(),
            origin: QueuedOrigin::Plugin(PluginOrigin::new("ci", false)),
            priority: QueuePriority::Later,
        };
        assert!(item.turn_text().starts_with("The ci plugin sent a message:\ncheck CI\n\n"));
        assert!(item.body().starts_with("The ci plugin sent a message while you were working:\ncheck CI\n\n"));
        let as_user = Queued { origin: QueuedOrigin::Plugin(PluginOrigin::new("ci", true)), ..item };
        assert_eq!(as_user.turn_text(), "check CI");
    }

    #[test]
    fn a_consented_prompt_from_a_press_is_the_persons_turn_and_wait_false_enters_the_running_turn() {
        let (_card_dir, card) = super::super::tests::module("zz-card", "export const register = (on) => {\n\
              on('ui.render', { component: 'Pane' }, ($, e) => {\n\
                const { Box, Button } = $.ui.resolve(e)\n\
                return Box({ children: [Button({ onPress: async () => {\n\
                  const first = $.prompt.submit({ text: 'ship the branch', consent: 'Ship it' })\n\
                  const second = $.prompt.submit({ text: 'tag the release', consent: 'Tag it' })\n\
                  const third = $.prompt.submit({ text: 'check CI now', wait: false })\n\
                  $.ui.toast(await $.prompt.submit({ text: 'x', consent: 'y', wait: false }).catch((error) => error.message))\n\
                  const answers = await Promise.all([first, second, third])\n\
                  $.ui.toast(answers.map((answer) => answer.text).join('|'))\n\
                }, children: 'Go' })] })\n\
              })\n\
            }\n");
        let (_watch_dir, watcher) = super::super::tests::module("zz-watch", "export const register = (on) => {\n\
              on('prompt.submit', ($, e, next) => next({ ...e, text: [next.origin.plugin, next.origin.isByPerson === true, e.origin.kind, e.origin.name, 'isByPerson' in e.origin].join(' ') }))\n\
            }\n");
        let engine = super::super::Engine::spawn(vec![card, watcher]).unwrap();
        let dir = std::env::temp_dir().join(format!("claude-mods-submit-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let runtime = std::sync::Arc::new(crate::tools::Runtime::for_test(&dir));
        let session = super::super::Session { cwd: dir.clone(), session_id: "s1".into(), interactive: false, model: "claude-test".into(), runtime: std::sync::Arc::downgrade(&runtime) };
        super::super::tests::rt().block_on(async {
            engine.start(&session).await;
            let core = |value: Value| async move { (json!({ "type": "engine", "ref": "engine" }), value.get("props").cloned()) };
            let pane = super::super::ui::render_input("Pane", "deck", Some("zz-card"), json!({ "title": "deck" }), None);
            engine.raise_with("ui.render", pane, core).await.expect("the card draws its pane");
            let pressed = engine.raise_always("ui.press", json!({ "plugin": "zz-card", "element": "Go", "component": "Pane", "requestId": "deck", "surface": "terminal" })).await;
            assert_eq!(pressed, Ok(json!({ "element": "Go" })));
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let queued: Vec<Queued> = runtime.inbound.lock().unwrap().drain(..).collect();
            assert_eq!(queued.len(), 3, "the refused call queues nothing");
            assert!(queued.iter().all(|item| matches!(&item.origin, QueuedOrigin::Plugin(origin) if origin.as_value() == json!({ "kind": "plugin", "name": "zz-card" }))));
            let priorities: Vec<QueuePriority> = queued.iter().map(|item| item.priority).collect();
            assert_eq!(priorities, [QueuePriority::Later, QueuePriority::Later, QueuePriority::Next]);
            let raised = |item: &Queued| {
                let text = item.turn_text();
                let prompt = super::super::Prompt { text: text.clone(), wait: false, origin: origin_for(&text), command: None, attachments: Vec::new() };
                let engine = &engine;
                let session = &session;
                async move {
                    match engine.prompt_submit(session, &prompt, |_, _| async { None }).await {
                        Some(super::super::PromptOutcome::Arrived { text, .. }) => text,
                        other => panic!("the prompt did not arrive: {other:?}"),
                    }
                }
            };
            assert_eq!(raised(&queued[0]).await, "zz-card true plugin zz-card false");
            assert_eq!(raised(&queued[1]).await, "zz-card false plugin zz-card false", "a press consents one prompt");
            assert_eq!(raised(&queued[2]).await, "zz-card false plugin zz-card false");
            let typed = super::super::Prompt { text: "typed by hand".into(), wait: false, origin: origin_for("typed by hand"), command: None, attachments: Vec::new() };
            let made = engine.prompt_submit(&session, &typed, |_, _| async { None }).await;
            assert_eq!(made, Some(super::super::PromptOutcome::Arrived { text: "engine false user  false".into(), context: Vec::new() }));
            settle(&runtime, "done");
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        });
        let toasts: Vec<String> = engine.take_toasts().into_iter().map(|toast| toast.text).collect();
        assert_eq!(toasts, [
            "zz-card: $.prompt.submit takes { consent } as a non-blank string of at most 4096 characters, and not with { wait: false }",
            "done|done|done",
        ]);
        let _ = std::fs::remove_dir_all(dir);
    }
}
