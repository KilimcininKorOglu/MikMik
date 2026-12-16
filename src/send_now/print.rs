use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock};
use std::time::Instant;

use serde_json::Value;

use super::{Agent, Delivery, Host, Mode, OpenCall, Priority, Queued, Shell, Turn, TurnEvidence, CHECK_EVERY};
use crate::sdk_control::SessionHandle;
use crate::tools::Runtime;
use crate::transcript::QueuePriority;

static LOOP: OnceLock<(Arc<Runtime>, SessionHandle)> = OnceLock::new();
static OWNER: LazyLock<Arc<Owner>> = LazyLock::new(Arc::default);

struct Owner {
    delivery: Mutex<Delivery>,
    marks: Mutex<Marks>,
    open: Mutex<Vec<OpenCall>>,
    persons: Mutex<Vec<String>>,
    driving: AtomicBool,
}

impl Default for Owner {
    fn default() -> Owner {
        Owner {
            delivery: Mutex::new(Delivery::new(None)),
            marks: Mutex::default(),
            open: Mutex::default(),
            persons: Mutex::default(),
            driving: AtomicBool::new(false),
        }
    }
}

#[derive(Default)]
struct Marks {
    taken: HashSet<String>,
    pressed: Vec<String>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

fn enabled() -> bool {
    crate::flags::on("tengu_velvet_panda") && crate::flags::on("tengu_bubbly_meteor")
}

pub fn install(rt: Arc<Runtime>, session: SessionHandle) {
    let _ = LOOP.set((rt, session));
}

pub fn persons_prompt(human: bool, synthetic: bool, text: &str, cwd: &std::path::Path) -> bool {
    if !human || synthetic {
        return false;
    }
    match crate::skills::slash_parts(text.trim_start()) {
        Some((name, _)) => !crate::commands::announced_slash(cwd).iter().any(|known| known == name),
        None => true,
    }
}

pub fn queue_position(queue: &VecDeque<crate::transcript::Queued>, priority: QueuePriority) -> usize {
    let rank = |priority: QueuePriority| match priority {
        QueuePriority::Now => 0,
        QueuePriority::Next => 1,
        QueuePriority::Later => 2,
    };
    queue.iter().position(|item| rank(item.priority) > rank(priority)).unwrap_or(queue.len())
}

pub fn note_person(uuid: &str) {
    lock(&OWNER.persons).push(uuid.to_string());
}

pub fn take_before_enqueue(queued: &mut crate::transcript::Queued, person: bool) {
    if let Some((rt, session)) = LOOP.get() {
        OWNER.take_before_enqueue(rt, session, queued, person);
    }
}

pub fn press(uuid: &str) {
    if let Some((rt, session)) = LOOP.get() {
        OWNER.press(rt, session, uuid);
    }
}

pub fn press_waiting() -> bool {
    LOOP.get().is_some_and(|(rt, session)| OWNER.press_waiting(rt, session))
}

pub fn queue_changed() {
    if let Some((rt, session)) = LOOP.get() {
        cut_for_now(rt, session);
    }
}

pub fn note_frame(frame: &Value) {
    OWNER.note_frame(frame);
}

fn cut_for_now(rt: &Arc<Runtime>, session: &SessionHandle) {
    if !session.turn_running()
        || rt.abort.load(Ordering::SeqCst)
        || crate::sdk_control::session::interrupt::ended()
        || !lock(&rt.inbound).iter().any(|item| item.priority == QueuePriority::Now)
    {
        return;
    }
    crate::sdk_control::session::interrupt::stop_running_turn(rt, session, None);
}

impl Owner {
    fn host<'a>(&'a self, rt: &'a Arc<Runtime>, session: &'a SessionHandle) -> PrintHost<'a> {
        PrintHost { rt, session, open: lock(&self.open).clone(), persons: &self.persons }
    }

    fn prune_persons(&self, rt: &Runtime) {
        let queue = lock(&rt.inbound);
        lock(&self.persons).retain(|uuid| queue.iter().any(|item| item.uuid == *uuid));
    }

    fn give_back_stop(&self, rt: &Arc<Runtime>, session: &SessionHandle, uuid: &str) {
        if !lock(&rt.inbound).iter().any(|item| item.uuid == uuid) {
            return;
        }
        let mut host = self.host(rt, session);
        super::move_holders(&mut host);
        host.promote_to_now(uuid);
    }

    fn take_before_enqueue(&self, rt: &Arc<Runtime>, session: &SessionHandle, queued: &mut crate::transcript::Queued, person: bool) {
        if queued.priority != QueuePriority::Now {
            return;
        }
        let pressed = std::mem::take(&mut lock(&self.marks).pressed);
        for uuid in pressed {
            self.give_back_stop(rt, session, &uuid);
        }
        self.prune_persons(rt);
        let mut host = self.host(rt, session);
        if !host.running() || !person || !host.can_deliver_over_turn() || !enabled() {
            return;
        }
        if !host.waiting().is_empty() {
            super::move_holders(&mut host);
            return;
        }
        queued.priority = QueuePriority::Next;
        lock(&self.marks).taken.insert(queued.uuid.clone());
    }

    fn press(self: &Arc<Self>, rt: &Arc<Runtime>, session: &SessionHandle, uuid: &str) {
        if !lock(&self.marks).taken.remove(uuid) {
            return;
        }
        let taken = lock(&self.delivery).send_queued_now(&mut self.host(rt, session), Instant::now());
        if !taken {
            crate::skills::debug_log_line("[print_send_now] declined");
            self.give_back_stop(rt, session, uuid);
            return;
        }
        lock(&self.marks).pressed = vec![uuid.to_string()];
        self.drive(rt, session);
    }

    fn press_waiting(self: &Arc<Self>, rt: &Arc<Runtime>, session: &SessionHandle) -> bool {
        self.prune_persons(rt);
        let mut host = self.host(rt, session);
        let waiting = host.waiting();
        let persons = lock(&self.persons).clone();
        if waiting.is_empty()
            || !host.running()
            || !waiting.iter().all(|(uuid, priority)| *priority != QueuePriority::Now && persons.contains(uuid))
            || !host.can_deliver_over_turn()
            || !enabled()
        {
            return false;
        }
        let taken = lock(&self.delivery).send_queued_now(&mut host, Instant::now());
        if !taken {
            crate::skills::debug_log_line("[print_send_now] declined");
            return false;
        }
        lock(&self.marks).pressed = waiting.into_iter().take(1).map(|(uuid, _)| uuid).collect();
        self.drive(rt, session);
        true
    }

    fn drive(self: &Arc<Self>, rt: &Arc<Runtime>, session: &SessionHandle) {
        if self.driving.swap(true, Ordering::SeqCst) {
            return;
        }
        let (owner, rt, session) = (self.clone(), rt.clone(), session.clone());
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(CHECK_EVERY).await;
                let mut host = owner.host(&rt, &session);
                let mut delivery = lock(&owner.delivery);
                delivery.poll(&mut host, Instant::now());
                if !delivery.is_delivering() || !host.running() {
                    break;
                }
            }
            owner.driving.store(false, Ordering::SeqCst);
        });
    }

    fn note_frame(&self, frame: &Value) {
        let main = frame.get("parent_tool_use_id").is_none_or(Value::is_null);
        match frame.get("type").and_then(Value::as_str) {
            Some("assistant") if main => {
                let Some(blocks) = frame.pointer("/message/content").and_then(Value::as_array) else { return };
                let mut open = lock(&self.open);
                for block in blocks.iter().filter(|block| block["type"] == "tool_use") {
                    let (Some(id), Some(name)) = (block["id"].as_str(), block["name"].as_str()) else { continue };
                    if !open.iter().any(|call| call.id == id) {
                        open.push(OpenCall { id: id.to_string(), name: name.to_string() });
                    }
                }
            }
            Some("user") if main => {
                let Some(blocks) = frame.pointer("/message/content").and_then(Value::as_array) else { return };
                let answered: Vec<&str> =
                    blocks.iter().filter(|block| block["type"] == "tool_result").filter_map(|block| block["tool_use_id"].as_str()).collect();
                if !answered.is_empty() {
                    lock(&self.open).retain(|call| !answered.contains(&call.id.as_str()));
                }
            }
            Some("result") => {
                lock(&self.open).clear();
                let mut marks = lock(&self.marks);
                marks.taken.clear();
                marks.pressed.clear();
            }
            _ => {}
        }
    }
}

struct PrintHost<'a> {
    rt: &'a Arc<Runtime>,
    session: &'a SessionHandle,
    open: Vec<OpenCall>,
    persons: &'a Mutex<Vec<String>>,
}

impl PrintHost<'_> {
    fn running(&self) -> bool {
        self.session.turn_running() && !crate::sdk_control::session::interrupt::ended()
    }

    fn can_deliver_over_turn(&self) -> bool {
        crate::compact::progress().is_some() || !self.open.is_empty()
    }

    fn waiting(&self) -> Vec<(String, QueuePriority)> {
        lock(&self.rt.inbound)
            .iter()
            .filter(|item| item.priority != QueuePriority::Later)
            .map(|item| (item.uuid.clone(), item.priority))
            .collect()
    }

    fn set_priority(&self, uuid: &str, priority: QueuePriority) -> bool {
        let mut queue = lock(&self.rt.inbound);
        let Some(at) = queue.iter().position(|item| item.uuid == uuid) else { return false };
        let Some(mut item) = queue.remove(at) else { return false };
        item.priority = priority;
        let at = queue_position(&queue, priority);
        queue.insert(at, item);
        true
    }
}

impl Host for PrintHost<'_> {
    fn queue(&self) -> Vec<Queued> {
        let persons = lock(self.persons);
        lock(&self.rt.inbound)
            .iter()
            .map(|item| Queued {
                uuid: item.uuid.clone(),
                mine: true,
                priority: match item.priority {
                    QueuePriority::Now => Priority::Now,
                    QueuePriority::Next => Priority::Next,
                    QueuePriority::Later => Priority::Later,
                },
                mode: Mode::Prompt,
                typed: persons.contains(&item.uuid),
                ended_by_hook: false,
                screening: false,
                waits_out: item.priority == QueuePriority::Later,
            })
            .collect()
    }

    fn turn(&self) -> Turn {
        let running = self.running();
        Turn { active: running, running, dispatching: false, aborted: self.rt.abort.load(Ordering::SeqCst) }
    }

    fn fold_in_flight(&self, uuid: &str) -> bool {
        !lock(&self.rt.inbound).iter().any(|item| item.uuid == uuid)
    }

    fn fold_suspended(&self) -> bool {
        false
    }

    fn promote_to_now(&mut self, uuid: &str) -> bool {
        if !self.set_priority(uuid, QueuePriority::Now) {
            return false;
        }
        cut_for_now(self.rt, self.session);
        true
    }

    fn demote_from_now(&mut self, uuid: &str, to: Priority) {
        let to = match to {
            Priority::Now => QueuePriority::Now,
            Priority::Next => QueuePriority::Next,
            Priority::Later => QueuePriority::Later,
        };
        self.set_priority(uuid, to);
    }

    fn evidence(&self) -> TurnEvidence {
        TurnEvidence {
            held_by_dialog: false,
            tool_call_starting: false,
            compacting: crate::compact::progress().is_some(),
            ask_up: !crate::sdk_control::transport::pending_redelivery().permissions.is_empty(),
            main_request_in_flight: true,
        }
    }

    fn open_calls(&self) -> Vec<OpenCall> {
        self.open.clone()
    }

    fn shells(&self) -> Vec<Shell> {
        super::shells_of(None)
    }

    fn agents(&self) -> Vec<Agent> {
        crate::tools::task::foreground_agents_of("")
            .into_iter()
            .map(|(task_id, tool_use_id)| Agent { task_id, tool_use_id })
            .collect()
    }

    fn backgrounding_disabled(&self) -> bool {
        crate::tools::background_tasks_disabled()
    }

    fn move_shells(&mut self, shells: &[Shell]) -> Vec<String> {
        super::move_shells(shells)
    }

    fn move_agent(&mut self, agent: &Agent) -> bool {
        crate::tools::task::move_foreground_agent_task(&agent.task_id)
    }

    fn interrupt_for_submit(&mut self) -> Option<bool> {
        Some(crate::sdk_control::session::interrupt::stop_running_turn(self.rt, self.session, None))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcript::{InputContent, Queued as Waiting, QueuedOrigin};

    fn waiting(uuid: &str, priority: QueuePriority) -> Waiting {
        Waiting {
            content: InputContent::Text(uuid.into()),
            uuid: uuid.into(),
            delivery: String::new(),
            arrived: String::new(),
            origin: QueuedOrigin::User,
            priority,
        }
    }

    #[test]
    fn a_prompt_joins_the_queue_behind_its_class() {
        let mut queue: VecDeque<Waiting> = [waiting("n1", QueuePriority::Next), waiting("l1", QueuePriority::Later)].into_iter().collect();
        for (uuid, priority) in [("w1", QueuePriority::Now), ("n2", QueuePriority::Next), ("w2", QueuePriority::Now), ("l2", QueuePriority::Later)] {
            let at = queue_position(&queue, priority);
            queue.insert(at, waiting(uuid, priority));
        }
        assert_eq!(queue.iter().map(|item| item.uuid.as_str()).collect::<Vec<_>>(), ["w1", "w2", "n1", "n2", "l1", "l2"]);
    }

    #[test]
    fn only_a_person_s_prompt_rides_the_turn() {
        let cwd = std::env::temp_dir();
        assert!(persons_prompt(true, false, "look at the logs", &cwd));
        assert!(!persons_prompt(false, false, "look at the logs", &cwd));
        assert!(!persons_prompt(true, true, "look at the logs", &cwd));
        assert!(!persons_prompt(true, false, "/compact", &cwd));
        assert!(persons_prompt(true, false, "/not-a-command-here and more", &cwd));
    }

    #[tokio::test]
    async fn a_now_prompt_rides_the_turn_until_its_call_cannot_move() {
        let dir = std::env::temp_dir().join(format!("print-send-now-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let rt = Arc::new(Runtime::for_test_session(&dir));
        let session = SessionHandle::default();
        session.set_turn_running(true);
        let owner = Arc::new(Owner::default());
        owner.note_frame(&serde_json::json!({
            "type": "assistant",
            "parent_tool_use_id": null,
            "message": {"content": [{"type": "tool_use", "id": "toolu_read", "name": "Read", "input": {}}]},
        }));

        let mut relayed = waiting("relayed", QueuePriority::Now);
        owner.take_before_enqueue(&rt, &session, &mut relayed, false);
        assert_eq!(relayed.priority, QueuePriority::Now, "a relayed prompt keeps its stop");

        let mut queued = waiting("now-1", QueuePriority::Now);
        owner.take_before_enqueue(&rt, &session, &mut queued, true);
        assert_eq!(queued.priority, QueuePriority::Next, "the turn can be delivered over");
        lock(&owner.persons).push(queued.uuid.clone());
        lock(&rt.inbound).push_back(queued);
        owner.press(&rt, &session, "now-1");
        assert!(!rt.abort.load(Ordering::SeqCst), "the press does not cut the turn");
        assert_eq!(lock(&owner.marks).pressed, ["now-1"]);

        let raised = async {
            while lock(&rt.inbound).front().is_some_and(|item| item.priority != QueuePriority::Now) {
                tokio::time::sleep(CHECK_EVERY / 4).await;
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), raised).await.expect("the prompt is raised once the grace is over");
        assert!(rt.abort.load(Ordering::SeqCst), "the raised prompt cut the turn");

        owner.note_frame(&serde_json::json!({"type": "result"}));
        assert!(lock(&owner.open).is_empty());
        session.set_turn_running(false);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
