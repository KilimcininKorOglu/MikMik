use std::time::{Duration, Instant};

use serde_json::Value;

use super::notifications::{Notification, Priority};
use super::{shortcuts, App};
use crate::effort_command as effort;

const MAX_AFTER: Duration = Duration::from_secs(3);
const BURST_GAP: Duration = Duration::from_millis(150);

#[derive(Default)]
pub(super) struct StepState {
    last_step: Option<Instant>,
    burst_start: Option<Instant>,
}

fn rank(level: &str) -> usize {
    crate::model::EFFORT_LEVELS.iter().position(|known| *known == level).unwrap_or(0)
}

/// The next level a step reaches: one the model takes, within the cap.
fn target(model: &str, from: &str, delta: i32, may_reach_max: bool) -> Option<&'static str> {
    let capped = effort::levels(model);
    let levels = crate::model::effort_choices(model)
        .into_iter()
        .filter(|level| capped.contains(level) && (may_reach_max || *level != "max"));
    if delta > 0 {
        levels.into_iter().find(|level| rank(level) > rank(from))
    } else {
        levels.into_iter().rev().find(|level| rank(level) < rank(from))
    }
}

impl App {
    pub(super) fn step_effort(&mut self, delta: i32) -> bool {
        if !shortcuts::effort_step_enabled(&self.model) || self.shell.is_bash() {
            return false;
        }
        let now = Instant::now();
        let model = self.model.clone();
        let current = {
            let level = self.rt.effort.lock().map(|level| level.clone()).unwrap_or_default();
            if level.is_empty() { crate::model::default_effort(&model) } else { level }
        };
        let below_max = current != "max"
            && target(&model, &current, 1, false).is_none()
            && crate::model::effort_choices(&model).contains(&"max")
            && effort::levels(&model).contains(&"max");
        if self.effort_steps.last_step.is_none_or(|at| now.duration_since(at) > BURST_GAP) || !below_max {
            self.effort_steps.burst_start = Some(now);
        }
        self.effort_steps.last_step = Some(now);
        let burst = self.effort_steps.burst_start.map_or(Duration::ZERO, |at| now.duration_since(at));
        let may_reach_max = burst >= MAX_AFTER
            && matches!(crate::config::growthbook_feature("tengu_polished_mountain"), Some(Value::Bool(true)));
        let Some(next) = target(&model, &current, delta, may_reach_max) else {
            if delta == 1 && below_max {
                let chord = crate::keybindings::shortcut("chat:increaseEffort", "Chat", "shift+\u{2191}");
                self.notifications.remove("effort-max-burst", now);
                self.notifications.add(
                    Notification::text(
                        "effort-step-max-via-effort",
                        format!("{chord} stops below max \u{b7} /effort max to set it"),
                        None,
                        Priority::Immediate,
                    ),
                    now,
                );
            }
            return true;
        };
        self.apply_effort_update(&effort::Update::Level(next.to_string()));
        self.notifications.remove("effort-step-max-via-effort", now);
        if next == "max" {
            self.notifications.add(
                Notification::text("effort-max-burst", "max", None, Priority::Immediate).timeout(Duration::from_secs(2)),
                now,
            );
        }
        true
    }
}
