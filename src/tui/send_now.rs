use std::collections::HashMap;
use std::time::Instant;

use super::{App, Prompt, QueuedInput, UiItem};
use crate::send_now::{self as machine, Delivery, Host, Mode, OpenCall, Priority, Queued, Shell, Turn, TurnEvidence};

pub(super) const INTERRUPTED: &str = "Interrupted";

struct Handed {
    uuid: String,
    echo: String,
}

struct Screening {
    run: tokio::task::JoinHandle<crate::PromptHook>,
    under: String,
}

struct Screened {
    hook: crate::PromptHook,
    under: String,
}

#[derive(Default)]
pub(super) struct SendNow {
    delivery: Delivery,
    agents: HashMap<String, Delivery>,
    raised: Vec<String>,
    handed: Vec<Handed>,
    folded: Vec<String>,
    clicked: bool,
    screening: HashMap<String, Screening>,
    screened: HashMap<String, Screened>,
    drain_only: Vec<String>,
}

pub(super) enum QueueRow<'a> {
    Enqueue(&'a str),
    Dequeue,
    PopAll(&'a str),
}

pub(super) fn queued_content(raw: &str, shell: bool) -> &str {
    if shell {
        raw.strip_prefix('!').unwrap_or(raw)
    } else {
        raw
    }
}

impl App {
    pub(super) async fn send_now_key(&mut self) {
        let typed = !self.input.text.trim().is_empty() || !self.input.pastes.is_empty();
        let prompt_mode = !self.shell.is_bash() && !self.input.text.starts_with('!');
        let leader = !super::teams_view::viewing_any(self);
        let named = super::teams_view::viewed_agent(self);
        if !typed {
            if prompt_mode && leader {
                self.send_queued_now();
            } else if let Some(task_id) = named.filter(|_| prompt_mode) {
                self.send_agent_queued_now(&task_id);
            }
            return;
        }
        let turn = self.live_turn();
        self.submit_typed().await;
        if prompt_mode && leader && turn.is_some() && self.live_turn() == turn {
            self.send_queued_now();
        } else if let Some(task_id) = named.filter(|_| prompt_mode) {
            self.send_agent_queued_now(&task_id);
        }
    }

    fn live_turn(&self) -> Option<Instant> {
        (self.agent.is_some() && !self.rt.abort.load(std::sync::atomic::Ordering::SeqCst)).then_some(self.turn_started).flatten()
    }

    pub(super) fn send_queued_now(&mut self) -> bool {
        if crate::flags::on("tengu_velvet_panda") && self.has_line_to_send_now() {
            let mut delivery = std::mem::take(&mut self.send_now.delivery);
            let taken = delivery.send_queued_now(self, Instant::now());
            self.send_now.delivery = delivery;
            if taken {
                self.hand_to_turn();
                return true;
            }
        }
        self.has_line_to_send_now() && self.cut_turn()
    }

    fn send_agent_queued_now(&mut self, task_id: &str) -> bool {
        if !crate::flags::on("tengu_velvet_panda") {
            return false;
        }
        let mut delivery = self.send_now.agents.remove(task_id).unwrap_or_else(|| Delivery::new(Some(task_id.to_string())));
        let mut view = AgentView::of(self, task_id);
        let taken = delivery.send_queued_now(&mut view, Instant::now());
        self.send_now.agents.insert(task_id.to_string(), delivery);
        taken
    }

    fn cut_turn(&mut self) -> bool {
        if self.agent.is_none() || self.rt.abort.load(std::sync::atomic::Ordering::SeqCst) {
            return false;
        }
        machine::mark_cut();
        self.left_defer_turn_stopped();
        self.rt.abort.store(true, std::sync::atomic::Ordering::SeqCst);
        true
    }

    pub(super) fn click_send_now(&mut self) -> bool {
        self.send_now.clicked = true;
        true
    }

    pub(super) async fn drive_send_now(&mut self) {
        if std::mem::take(&mut self.send_now.clicked) {
            self.send_now_key().await;
        }
        self.settle_handed();
        self.settle_screening().await;
        if self.send_now.delivery.is_delivering() {
            let mut delivery = std::mem::take(&mut self.send_now.delivery);
            delivery.poll(self, Instant::now());
            self.send_now.delivery = delivery;
        } else {
            self.send_now.folded.clear();
        }
        self.drive_agent_presses();
        self.hand_to_turn();
    }

    fn drive_agent_presses(&mut self) {
        if self.send_now.agents.is_empty() {
            return;
        }
        let now = Instant::now();
        for (task_id, mut delivery) in std::mem::take(&mut self.send_now.agents) {
            if crate::tools::task::team::phase(&self.rt, &task_id) == crate::tools::task::team::Phase::Gone {
                continue;
            }
            delivery.poll(&mut AgentView::of(self, &task_id), now);
            self.send_now.agents.insert(task_id, delivery);
        }
    }

    fn prompts_screened(&self) -> bool {
        self.rt.hooks.eligible_commands(crate::hooks::HookEvent::UserPromptSubmit, None).next().is_some() || crate::mods::declared()
    }

    fn screens_under(&self) -> String {
        let hooks: Vec<crate::config::HookCommand> = self.rt.hooks.eligible_commands(crate::hooks::HookEvent::UserPromptSubmit, None).collect();
        let mode = if hooks.is_empty() {
            String::new()
        } else {
            self.rt.policy.lock().unwrap_or_else(|error| error.into_inner()).mode.as_str().to_string()
        };
        serde_json::json!([hooks, crate::mods::declared(), mode]).to_string()
    }

    pub(super) fn screen_at_enter(&mut self, raw: &str, uuid: &str, skip_slash: bool, input: &super::InputState) -> bool {
        if self.agent.is_none()
            || self.rt.abort.load(std::sync::atomic::Ordering::SeqCst)
            || !self.prompts_screened()
            || self.shell.is_bash()
            || raw.starts_with('!')
            || (!skip_slash && raw.trim_start().starts_with('/'))
        {
            return false;
        }
        let Ok(session_id) = self.rt.current_conversation_id() else { return false };
        let (echo, _) = super::paste_tag::prompt(raw.to_string(), input, false, &self.rt);
        let rt = self.rt.clone();
        let run = tokio::spawn(async move { crate::run_prompt_hook(&rt, echo.trim(), &session_id).await });
        let under = self.screens_under();
        self.send_now.screening.insert(uuid.to_string(), Screening { run, under });
        true
    }

    async fn settle_screening(&mut self) {
        let done: Vec<String> = self
            .send_now
            .screening
            .iter()
            .filter(|(_, screening)| screening.run.is_finished())
            .map(|(uuid, _)| uuid.clone())
            .collect();
        for uuid in done {
            let Some(Screening { run, under }) = self.send_now.screening.remove(&uuid) else { continue };
            let verdict = run.await;
            let Some(at) = self.context_queue.iter().position(|queued| matches!(queued, QueuedInput::Local(_, id, _) if *id == uuid)) else {
                continue;
            };
            let hook = match verdict {
                Ok(hook) => hook,
                // "prompt.submit at Enter failed, leaving it to the drain".
                Err(_) => {
                    self.record_screened_enqueue(at);
                    self.send_now.drain_only.push(uuid);
                    continue;
                }
            };
            if let Some((event, false)) = &hook.ending {
                let text = event.get("content").and_then(serde_json::Value::as_str).unwrap_or("Prompt dropped by a hook").to_string();
                self.drop_screened(at, text);
                continue;
            }
            self.record_screened_enqueue(at);
            if hook.ending.is_some() {
                self.send_now.drain_only.push(uuid.clone());
            }
            self.send_now.screened.insert(uuid, Screened { hook, under });
        }
    }

    fn record_screened_enqueue(&self, at: usize) {
        if let Some(QueuedInput::Local(raw, ..)) = self.context_queue.get(at) {
            self.record_queue_row(QueueRow::Enqueue(raw));
        }
    }

    fn drop_screened(&mut self, at: usize, text: String) {
        let Some(QueuedInput::Local(_, uuid, input)) = self.context_queue.remove(at) else { return };
        self.rt.journal_retract_user(&uuid);
        if self.piped_text_id.as_deref() == Some(uuid.as_str()) {
            self.piped_text_id = None;
        }
        if !self.context_queue.iter().any(|queued| matches!(queued, QueuedInput::Local(..))) {
            self.queue_counted = false;
        }
        if let Some(input) = input {
            if self.input.text.trim().is_empty() {
                self.input = super::InputState::new();
            }
            self.restore_prompt_input(input);
        }
        let note = super::notifications::Notification::text("prompt-submit-dropped", text, None, super::notifications::Priority::Immediate);
        self.notifications.add(note.requeue_on_preempt(), Instant::now());
        self.repin();
    }

    pub(super) fn queue_head_screening(&self) -> bool {
        matches!(self.context_queue.front(), Some(QueuedInput::Local(_, id, _)) if self.send_now.screening.contains_key(id))
    }

    pub(super) fn forget_screening(&mut self, uuid: &str) -> bool {
        self.send_now.screened.remove(uuid);
        self.send_now.drain_only.retain(|held| held != uuid);
        self.send_now.screening.remove(uuid).is_some()
    }

    pub(super) fn screened_turn(&mut self, uuid: &str, echo: String, content: String) -> (String, String) {
        self.send_now.drain_only.retain(|held| held != uuid);
        let Some(Screened { mut hook, under }) = self.send_now.screened.remove(uuid) else { return (echo, content) };
        if under != self.screens_under() {
            return (echo, content);
        }
        let rewritten = hook.rewritten.take();
        self.prompt_hook = Some(hook);
        self.begin_turn();
        crate::listing_watch::note_interaction();
        let Some(text) = rewritten else { return (echo, content) };
        if let Ok(mut guard) = self.rt.session.lock() {
            if let Some(session) = guard.as_mut() {
                session.record.next_rewritten = true;
            }
        }
        let text = crate::rewritten_text(&text);
        (text.clone(), text)
    }

    fn hand_to_turn(&mut self) {
        if self.agent.is_none() || self.rt.abort.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let screens = self.prompts_screened();
        let under = (screens || !self.send_now.screened.is_empty()).then(|| self.screens_under());
        let waiting: Vec<(String, String, super::InputState)> = self
            .context_queue
            .iter()
            .filter_map(|queued| match queued {
                QueuedInput::Local(raw, id, Some(state))
                    if !self.send_now.handed.iter().any(|handed| handed.uuid == *id)
                        && !self.send_now.raised.contains(id)
                        && !self.send_now.drain_only.contains(id)
                        && !self.send_now.screening.contains_key(id) =>
                {
                    Some((id.clone(), raw.clone(), state.clone()))
                }
                _ => None,
            })
            .collect();
        for (uuid, raw, state) in waiting {
            if self.shell.holds_queued(&uuid)
                || raw.starts_with('!')
                || self.is_slash_command_line(&raw)
                || state.pastes.iter().any(|paste| paste.image.is_some())
            {
                continue;
            }
            let screened = self.send_now.screened.get(&uuid);
            match screened {
                Some(screened) if Some(&screened.under) != under.as_ref() => continue,
                None if screens => continue,
                _ => {}
            }
            let (mut echo, mut model) = super::paste_tag::prompt(raw, &state, false, &self.rt);
            if let Some(screened) = screened {
                if let Some(text) = &screened.hook.rewritten {
                    model = crate::rewritten_text(text);
                    echo = model.clone();
                }
                machine::hand_screened(&uuid, screened.hook.run.attachments.clone());
            }
            let queued = crate::transcript::Queued {
                content: crate::transcript::InputContent::Text(model),
                uuid: uuid.clone(),
                delivery: uuid::Uuid::new_v4().to_string(),
                arrived: crate::transcript::now_iso(),
                origin: crate::transcript::QueuedOrigin::User,
                priority: crate::transcript::QueuePriority::Next,
            };
            self.rt.inbound.lock().unwrap_or_else(|error| error.into_inner()).push_back(queued);
            self.rt.inbound_notify.notify_waiters();
            self.send_now.handed.push(Handed { uuid, echo });
        }
    }

    fn settle_handed(&mut self) {
        if self.send_now.handed.is_empty() {
            return;
        }
        let turn_over = self.agent.is_none();
        let mut taken = Vec::new();
        {
            let mut inbound = self.rt.inbound.lock().unwrap_or_else(|error| error.into_inner());
            let mut kept = Vec::new();
            for handed in std::mem::take(&mut self.send_now.handed) {
                match inbound.iter().position(|queued| queued.uuid == handed.uuid) {
                    None => taken.push(handed),
                    Some(at) if turn_over => {
                        inbound.remove(at);
                        machine::withdraw_screened(&handed.uuid);
                    }
                    Some(_) => kept.push(handed),
                }
            }
            self.send_now.handed = kept;
        }
        for handed in taken {
            self.show_folded(handed);
        }
        if !self.context_queue.iter().any(|queued| matches!(queued, QueuedInput::Local(..))) {
            self.queue_counted = false;
        }
    }

    pub(super) fn place_folded(&mut self, uuids: &[String]) {
        for uuid in uuids {
            let Some(at) = self.send_now.handed.iter().position(|handed| handed.uuid == *uuid) else { continue };
            let handed = self.send_now.handed.remove(at);
            self.show_folded(handed);
        }
        if !self.context_queue.iter().any(|queued| matches!(queued, QueuedInput::Local(..))) {
            self.queue_counted = false;
        }
    }

    fn show_folded(&mut self, handed: Handed) {
        let Some(at) = self.context_queue.iter().position(|queued| matches!(queued, QueuedInput::Local(_, id, _) if *id == handed.uuid)) else {
            return;
        };
        self.send_now.folded.push(handed.uuid.clone());
        if let Some(title) = self.send_now.screened.remove(&handed.uuid).and_then(|screened| screened.hook.run.session_title) {
            crate::hook_fields::apply_title(&self.rt, &title);
        }
        if let Some(QueuedInput::Local(raw, _, input)) = self.context_queue.remove(at) {
            match &input {
                Some(state) => self.remember_input_state(state),
                None => self.remember_input(&raw),
            }
        }
        self.items.push(UiItem::User(Prompt::sent_now(handed.echo)));
        self.repin();
    }

    pub(super) fn take_back(&mut self, uuid: &str) -> bool {
        let Some(at) = self.send_now.handed.iter().position(|handed| handed.uuid == uuid) else { return true };
        let mut inbound = self.rt.inbound.lock().unwrap_or_else(|error| error.into_inner());
        let Some(queued) = inbound.iter().position(|queued| queued.uuid == uuid) else { return false };
        inbound.remove(queued);
        machine::withdraw_screened(uuid);
        drop(inbound);
        self.send_now.handed.remove(at);
        true
    }

    pub(super) fn record_queue_row(&self, row: QueueRow<'_>) {
        let Ok(mut guard) = self.rt.session.lock() else { return };
        let Some(session) = guard.as_mut() else { return };
        match row {
            QueueRow::Enqueue(content) => session.record_enqueue(content),
            QueueRow::Dequeue => session.record_dequeue(),
            QueueRow::PopAll(content) => session.record_pop_all(content),
        }
    }

    fn open_tool_rows(&self) -> impl Iterator<Item = &UiItem> {
        self.items
            .iter()
            .rev()
            .take_while(|item| !matches!(item, UiItem::User(_)))
            .filter(|item| matches!(item, UiItem::Tool { done: false, subagent, .. } if subagent.is_empty()))
    }

    fn request_in_flight(&self) -> bool {
        if self.agent.is_none() {
            return false;
        }
        if self.turn_requesting {
            return true;
        }
        let last = self.items.iter().rev().find(|item| matches!(item, UiItem::Assistant { .. } | UiItem::Tool { .. } | UiItem::User(_)));
        match last {
            Some(UiItem::Assistant { streaming, .. }) => *streaming,
            Some(UiItem::Tool { .. }) => self.open_tool_rows().next().is_none(),
            Some(_) => true,
            None => false,
        }
    }
}

impl Host for App {
    fn queue(&self) -> Vec<Queued> {
        self.context_queue
            .iter()
            .map(|queued| {
                let (uuid, mode, typed) = match queued {
                    QueuedInput::Local(raw, id, input) => {
                        (id.clone(), if raw.starts_with('!') { Mode::Bash } else { Mode::Prompt }, input.is_some())
                    }
                    QueuedInput::Peer(message) => (message.id.clone(), Mode::Prompt, false),
                    QueuedInput::CommandQuery { display, .. } => (display.clone(), Mode::Prompt, false),
                };
                let priority = if self.send_now.raised.contains(&uuid) { Priority::Now } else { Priority::Next };
                // `drainOnly` with `promptSubmitted`: a hook stopped it at
                // Enter; `screeningPending`: its hooks still run.
                let ended_by_hook = self.send_now.drain_only.contains(&uuid) && self.send_now.screened.contains_key(&uuid);
                let screening = self.send_now.screening.contains_key(&uuid);
                Queued { uuid, mine: true, priority, mode, typed, ended_by_hook, screening, waits_out: false }
            })
            .collect()
    }

    fn turn(&self) -> Turn {
        Turn {
            active: self.streaming || self.agent.is_some(),
            running: self.agent.is_some(),
            dispatching: false,
            aborted: self.rt.abort.load(std::sync::atomic::Ordering::SeqCst),
        }
    }

    fn fold_in_flight(&self, uuid: &str) -> bool {
        self.send_now.folded.iter().any(|folded| folded == uuid)
    }

    fn fold_suspended(&self) -> bool {
        false
    }

    fn promote_to_now(&mut self, uuid: &str) -> bool {
        if self.send_now.raised.iter().any(|raised| raised == uuid) {
            return false;
        }
        let Some(at) = self.context_queue.iter().position(|queued| matches!(queued, QueuedInput::Local(_, id, _) if id == uuid)) else {
            return false;
        };
        if !self.take_back(uuid) {
            return false;
        }
        self.send_now.raised.push(uuid.to_string());
        if let Some(raised) = self.context_queue.remove(at) {
            self.context_queue.push_front(raised);
        }
        self.cut_turn();
        true
    }

    fn demote_from_now(&mut self, uuid: &str, _to: Priority) {
        self.send_now.raised.retain(|raised| raised != uuid);
    }

    fn evidence(&self) -> TurnEvidence {
        TurnEvidence {
            held_by_dialog: self.dialog_active(),
            tool_call_starting: self.open_tool_rows().any(|item| matches!(item, UiItem::Tool { input, .. } if input.is_null())),
            compacting: self.compacting(),
            ask_up: self.permission.is_some(),
            main_request_in_flight: self.request_in_flight(),
        }
    }

    fn open_calls(&self) -> Vec<OpenCall> {
        self.open_tool_rows()
            .filter_map(|item| match item {
                UiItem::Tool { id, name, .. } => Some(OpenCall { id: id.clone(), name: name.clone() }),
                _ => None,
            })
            .collect()
    }

    fn shells(&self) -> Vec<Shell> {
        machine::shells_of(None)
    }

    fn agents(&self) -> Vec<machine::Agent> {
        crate::tools::task::foreground_agents_of("")
            .into_iter()
            .map(|(task_id, tool_use_id)| machine::Agent { task_id, tool_use_id })
            .collect()
    }

    fn backgrounding_disabled(&self) -> bool {
        crate::tools::background_tasks_disabled()
    }

    fn move_shells(&mut self, shells: &[Shell]) -> Vec<String> {
        machine::move_shells(shells)
    }

    fn move_agent(&mut self, agent: &machine::Agent) -> bool {
        crate::tools::task::move_foreground_agent_task(&agent.task_id)
    }

    fn interrupt_for_submit(&mut self) -> Option<bool> {
        Some(self.cut_turn())
    }
}

struct AgentView {
    task_id: String,
    running: bool,
    inbox: Vec<String>,
    typed: Vec<String>,
}

impl AgentView {
    fn of(app: &App, task_id: &str) -> AgentView {
        let running = crate::tools::task::team::phase(&app.rt, task_id) == crate::tools::task::team::Phase::Running;
        let inbox = crate::tools::task::agent_channels(&app.rt, task_id)
            .map(|(inbox, _)| inbox.lock().unwrap_or_else(|error| error.into_inner()).clone())
            .unwrap_or_default();
        AgentView { task_id: task_id.to_string(), running, inbox, typed: super::teams_view::echoes(app) }
    }
}

fn agent_queue(task_id: &str, inbox: &[String], typed: &[String]) -> Vec<Queued> {
    inbox
        .iter()
        .enumerate()
        .map(|(at, text)| Queued {
            uuid: format!("{task_id}:{at}"),
            mine: true,
            priority: Priority::Next,
            mode: Mode::Prompt,
            typed: typed.iter().any(|echo| echo == text),
            ended_by_hook: false,
            screening: false,
            waits_out: false,
        })
        .collect()
}

impl Host for AgentView {
    fn queue(&self) -> Vec<Queued> {
        agent_queue(&self.task_id, &self.inbox, &self.typed)
    }

    fn turn(&self) -> Turn {
        Turn { active: self.running, running: self.running, dispatching: false, aborted: false }
    }

    fn fold_in_flight(&self, _uuid: &str) -> bool {
        false
    }

    fn fold_suspended(&self) -> bool {
        false
    }

    fn promote_to_now(&mut self, _uuid: &str) -> bool {
        false
    }

    fn demote_from_now(&mut self, _uuid: &str, _to: Priority) {}

    fn evidence(&self) -> TurnEvidence {
        TurnEvidence::default()
    }

    fn open_calls(&self) -> Vec<OpenCall> {
        let shells = machine::shells_of(Some(&self.task_id)).into_iter().map(|shell| machine::owning_call(&shell.tool_use_id).to_string());
        let agents = crate::tools::task::foreground_agents_of(&self.task_id).into_iter().map(|(_, tool_use_id)| tool_use_id);
        shells
            .map(|id| OpenCall { id, name: "Bash".into() })
            .chain(agents.map(|id| OpenCall { id, name: "Agent".into() }))
            .collect()
    }

    fn shells(&self) -> Vec<Shell> {
        machine::shells_of(Some(&self.task_id))
    }

    fn agents(&self) -> Vec<machine::Agent> {
        crate::tools::task::foreground_agents_of(&self.task_id)
            .into_iter()
            .map(|(task_id, tool_use_id)| machine::Agent { task_id, tool_use_id })
            .collect()
    }

    fn backgrounding_disabled(&self) -> bool {
        crate::tools::background_tasks_disabled()
    }

    fn move_shells(&mut self, shells: &[Shell]) -> Vec<String> {
        machine::move_shells(shells)
    }

    fn move_agent(&mut self, agent: &machine::Agent) -> bool {
        crate::tools::task::move_foreground_agent_task(&agent.task_id)
    }

    fn interrupt_for_submit(&mut self) -> Option<bool> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_named_agent_s_queue_is_its_inbox() {
        let queue = agent_queue("a1", &["from a peer".into(), "typed".into()], &["typed".into()]);
        assert_eq!(queue.iter().map(|item| item.uuid.as_str()).collect::<Vec<_>>(), ["a1:0", "a1:1"]);
        assert_eq!(queue.iter().map(|item| item.typed).collect::<Vec<_>>(), [false, true]);
        assert!(queue.iter().all(|item| item.mine && item.mode == Mode::Prompt && item.priority == Priority::Next));
    }

    #[tokio::test]
    async fn the_queue_writes_its_rows_and_the_turn_folds_what_it_takes() {
        let cwd = crate::platform::canonicalize(&std::env::temp_dir()).unwrap().join(format!("send-now-queue-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        let (mut app, _events) = App::for_test(&cwd);
        let session = crate::session::Session::create(&cwd, &app.model, None, None).unwrap();
        let path = session.path.clone();
        *app.rt.session.lock().unwrap() = Some(session);
        app.submitted = true;
        app.agent = Some(tokio::spawn(std::future::pending()));
        for line in ["check the logs", "then the tests"] {
            app.input.set(line.to_string());
            app.submit().await;
        }
        let ids: Vec<String> = app
            .context_queue
            .iter()
            .filter_map(|queued| match queued {
                QueuedInput::Local(_, id, Some(_)) => Some(id.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(ids.len(), 2);

        app.hand_to_turn();
        let handed: Vec<String> = app.rt.inbound.lock().unwrap().iter().map(|queued| queued.uuid.clone()).collect();
        assert_eq!(handed, ids);
        let taken = app.rt.inbound.lock().unwrap().pop_front().unwrap();
        assert_eq!(taken.content.text_projection(), "check the logs");
        app.rt.session.lock().unwrap().as_mut().unwrap().record_queued_commands(std::slice::from_ref(&taken));
        app.settle_handed();
        assert!(app.fold_in_flight(&ids[0]));
        assert!(matches!(app.items.last(), Some(UiItem::User(prompt)) if prompt.text == "check the logs"));
        assert!(matches!(app.context_queue.iter().collect::<Vec<_>>()[..], [QueuedInput::Local(_, id, _)] if *id == ids[1]));

        assert_eq!(app.recall_queued(), super::super::queue_recall::Recall::Taken);
        assert_eq!(app.input.text, "then the tests");
        assert!(app.rt.inbound.lock().unwrap().is_empty());
        assert!(app.context_queue.is_empty());

        app.shell.set_bash(true);
        app.input.set("true".to_string());
        app.submit().await;
        app.agent.take().unwrap().abort();
        app.service_context_queue().await;

        let rows: Vec<serde_json::Value> =
            std::fs::read_to_string(&path).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        let queue: Vec<(String, Option<String>)> = rows
            .iter()
            .filter(|row| row["type"] == "queue-operation")
            .map(|row| (row["operation"].as_str().unwrap().to_string(), row["content"].as_str().map(str::to_string)))
            .collect();
        let row = |operation: &str, content: Option<&str>| (operation.to_string(), content.map(str::to_string));
        assert_eq!(
            queue,
            [
                row("enqueue", Some("check the logs")),
                row("enqueue", Some("then the tests")),
                row("remove", Some("check the logs")),
                row("popAll", Some("then the tests")),
                row("enqueue", Some("true")),
                row("dequeue", None),
            ]
        );
        let removed = rows.iter().position(|row| row["operation"] == "remove").unwrap();
        assert_eq!(rows[removed]["reason"], "absorbed_mid_turn");
        assert_eq!(rows[removed]["commandUuid"], ids[0].as_str());
        assert_eq!(rows[removed]["deliveryId"], taken.delivery.as_str());
        assert_eq!(rows[removed + 1]["attachment"]["type"], "queued_command");

        std::mem::forget(app);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir_all(&cwd);
    }

    #[tokio::test]
    async fn a_folded_prompt_lands_between_the_calls_and_the_reply() {
        let cwd = crate::platform::canonicalize(&std::env::temp_dir()).unwrap().join(format!("send-now-order-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        let (mut app, _events) = App::for_test(&cwd);
        app.submitted = true;
        app.agent = Some(tokio::spawn(std::future::pending()));
        app.input.set("first queued".to_string());
        app.submit().await;
        app.hand_to_turn();
        let taken = app.rt.inbound.lock().unwrap().pop_front().expect("handed to the turn");
        app.items.push(UiItem::Tool {
            id: "t1".into(), name: "Bash".into(), input: serde_json::json!({"command": "sleep 2"}), result: Some("(Bash completed with no output)".into()),
            result_json: None, is_error: false, rejected: false, summary: None, subagent: String::new(), done: true, expanded: false,
            blink_at: Instant::now(), running_at: None, post_hooks: 0, ran: None, denial: None,
        });
        app.apply_event(crate::agent::AgentEvent::QueuedFolded { uuids: vec![taken.uuid.clone()] }).await;
        app.items.push(UiItem::Assistant { text: "Q done.".into(), thinking: String::new(), streaming: false, header: String::new(), restored: false });
        app.settle_handed();
        let order: Vec<&str> = app.items.iter().filter_map(|item| match item {
            UiItem::Tool { .. } => Some("tool"),
            UiItem::User(prompt) if prompt.text == "first queued" => Some("queued"),
            UiItem::Assistant { .. } => Some("reply"),
            _ => None,
        }).collect();
        assert_eq!(order, ["tool", "queued", "reply"]);
        assert!(app.context_queue.is_empty());
        app.agent.take().unwrap().abort();
        std::mem::forget(app);
        let _ = std::fs::remove_dir_all(&cwd);
    }

    fn queue_rows(path: &std::path::Path) -> Vec<(String, Option<String>)> {
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|row| row["type"] == "queue-operation")
            .map(|row| (row["operation"].as_str().unwrap().to_string(), row["content"].as_str().map(str::to_string)))
            .collect()
    }

    async fn screened(app: &mut App, uuid: &str) {
        let deadline = Instant::now() + std::time::Duration::from_secs(20);
        while app.send_now.screening.contains_key(uuid) {
            assert!(Instant::now() < deadline, "the prompt's hooks never finished");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            app.drive_send_now().await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_prompt_typed_mid_turn_is_screened_by_its_hooks_and_still_joins_the_turn() {
        let cwd = crate::platform::canonicalize(&std::env::temp_dir()).unwrap().join(format!("send-now-screen-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        let said = r#"{"hookSpecificOutput":{"hookEventName":"UserPromptSubmit","additionalContext":"mind the tests"}}"#;
        let command = format!("if grep -q secret; then echo 'no secrets here' >&2; exit 2; fi; echo '{said}'");
        let hooks: crate::config::Hooks =
            serde_json::from_value(serde_json::json!({"UserPromptSubmit": [{"hooks": [{"type": "command", "command": command}]}]})).unwrap();
        let (mut app, _events) = App::for_test(&cwd);
        let mut rt = crate::tools::Runtime::for_test(&cwd);
        rt.hooks = std::sync::Arc::new(crate::hooks::HookRunner::new(hooks, cwd.clone(), true));
        app.rt = std::sync::Arc::new(rt);
        app.rt.api.replace_session_id(&uuid::Uuid::new_v4().to_string()).unwrap();
        let mut session = crate::session::Session::create(&cwd, &app.model, None, None).unwrap();
        session
            .append_message(&crate::api::Message::user("start"), crate::session::InteractiveMessageOrigin::Typed { permission_mode: "default" })
            .unwrap();
        let path = session.path.clone();
        *app.rt.session.lock().unwrap() = Some(session);
        app.submitted = true;
        app.agent = Some(tokio::spawn(std::future::pending()));
        let queued_ids = |app: &App| -> Vec<String> {
            app.context_queue
                .iter()
                .filter_map(|queued| match queued {
                    QueuedInput::Local(_, id, Some(_)) => Some(id.clone()),
                    _ => None,
                })
                .collect()
        };

        app.input.set("check the logs".to_string());
        app.submit().await;
        let passed = queued_ids(&app).pop().expect("the prompt queues behind the turn");
        app.hand_to_turn();
        assert!(app.rt.inbound.lock().unwrap().is_empty());
        assert!(queue_rows(&path).is_empty());
        screened(&mut app, &passed).await;
        let handed: Vec<String> = app.rt.inbound.lock().unwrap().iter().map(|queued| queued.uuid.clone()).collect();
        assert_eq!(handed, [passed.clone()], "the passed prompt joins the running turn");
        let rows = crate::send_now::take_screened(&passed);
        let context = rows.iter().find(|row| row.attachment["type"] == "hook_additional_context").expect("the hook's context rides the fold");
        assert_eq!(context.attachment["content"], serde_json::json!(["mind the tests"]));
        assert_eq!(queue_rows(&path), [("enqueue".to_string(), Some("check the logs".to_string()))]);

        app.input.set("the secret token".to_string());
        app.submit().await;
        let blocked = queued_ids(&app).pop().filter(|id| *id != passed).expect("the second prompt queues too");
        screened(&mut app, &blocked).await;
        assert_eq!(queued_ids(&app), [passed.clone()], "the blocked prompt leaves the queue");
        assert!(app.rt.inbound.lock().unwrap().iter().all(|queued| queued.uuid != blocked));
        assert_eq!(app.input.text, "the secret token", "the blocked prompt comes back to the composer");
        let note = app.notifications.text_of("prompt-submit-dropped").expect("the hook's words show");
        assert!(note.contains("no secrets here") && note.contains("Original prompt: the secret token"), "{note}");
        assert_eq!(queue_rows(&path).len(), 1, "a blocked prompt writes no queue row");

        std::mem::forget(app);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir_all(&cwd);
    }
}
