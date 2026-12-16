use std::time::{Duration, Instant};

use super::{notifications, App};

pub(super) const EFFORT_KEY: &str = "effort-level";

#[derive(Default)]
pub(super) struct EffortWait {
    sent: Option<String>,
    raised: bool,
    waiting: bool,
}

impl App {
    fn effort_may_wait(&mut self) -> bool {
        if self.agent.is_none() {
            self.effort_wait.sent = None;
            self.effort_wait.raised = false;
            return false;
        }
        let model = self.rt.model.lock().unwrap().clone();
        let session = crate::ultrathink::session_level(&self.rt.effort);
        // A turn raised by `ultrathink` holds the raised level in the slot.
        if *self.rt.effort.lock().unwrap() != session {
            self.effort_wait.raised = true;
        }
        let current = crate::model::per_turn_effort(&model, &session);
        if self.effort_wait.sent.is_none() {
            self.effort_wait.sent = current.clone();
        }
        !self.effort_wait.raised
            && crate::api::per_turn_control(&model)
            && self.effort_wait.sent.is_some()
            && self.effort_wait.sent != current
    }

    pub(super) fn service_effort_notice(&mut self, now: Instant) {
        let waiting = self.effort_may_wait();
        let stamp = self.effort_hint();
        let worded = |label: &str| if waiting { label.replace(" \u{b7} /effort", " \u{b7} may wait for your next message") } else { label.to_string() };
        if self.effort_wait.waiting != waiting {
            self.effort_wait.waiting = waiting;
            if !waiting {
                self.notifications.remove(EFFORT_KEY, now);
            } else if let Some(text) = stamp.as_deref().filter(|_| self.notifications.find(EFFORT_KEY).is_some()) {
                self.notifications.remove(EFFORT_KEY, now);
                self.notifications.add(notice(worded(text)), now);
            }
        }
        if self.effort_announced.as_ref() != Some(&stamp) {
            self.notifications.remove(EFFORT_KEY, now);
            if let Some(text) = stamp.as_deref() {
                self.notifications.add(notice(worded(text)), now);
            }
            self.effort_announced = Some(stamp);
        }
    }

    pub(super) fn effort_prompt_remounted(&mut self, now: Instant) {
        if !self.effort_may_wait() {
            self.notifications.remove(EFFORT_KEY, now);
        }
    }
}

fn notice(text: String) -> notifications::Notification {
    notifications::Notification::text(EFFORT_KEY, text, None, notifications::Priority::High).timeout(Duration::from_secs(10))
}
