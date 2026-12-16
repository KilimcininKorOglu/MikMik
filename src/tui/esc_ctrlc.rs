use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Press {
    Escape,
    CtrlC,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum LimitWait {
    #[default]
    None,
    Automatic,
    Chosen,
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Inputs {
    pub escape_taken: bool,
    pub plugin_field_focused: bool,
    pub viewing_agent: bool,
    pub turn_running: bool,
    pub turn_ending: bool,
    pub has_draft: bool,
    pub is_repeat: bool,
    pub last_press_cleared_draft: bool,
    pub held_message: bool,
    pub queued_prompt: bool,
    pub detached_tool_call: bool,
    pub background_work: bool,
    pub artifact_notice: bool,
    pub loop_wakeup: bool,
    pub ctrl_c_keeps_loop_wakeup: bool,
    pub limit_wait: LimitWait,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Decision {
    Pass,
    StopViewedAgent,
    StopTurn,
    TakeBackMessage,
    EditQueuedPrompts,
    CancelLoopWakeup,
    CancelLimitWait,
    ClearDraft,
    StopToolCall,
    Ignore,
    StopBackgroundWork,
    Repeat,
    DropArtifactNotice,
    Nothing,
}

fn ctrl_c_cancels_wakeup(inputs: &Inputs, press: Press) -> bool {
    press == Press::CtrlC && inputs.loop_wakeup && !inputs.ctrl_c_keeps_loop_wakeup
}

fn limit_wait_cancellable(inputs: &Inputs) -> bool {
    inputs.limit_wait == LimitWait::Automatic
        || (inputs.limit_wait == LimitWait::Chosen && !inputs.loop_wakeup && !inputs.turn_ending)
}

pub(super) fn decide(press: Press, inputs: &Inputs) -> Decision {
    let ctrl_c = press == Press::CtrlC;
    let i = inputs;
    let pass = if ctrl_c {
        i.plugin_field_focused && !i.turn_running
    } else {
        i.escape_taken || i.plugin_field_focused || i.viewing_agent
    };
    let rows: [(Decision, bool); 15] = [
        (Decision::Pass, pass),
        (Decision::StopViewedAgent, i.viewing_agent),
        (Decision::StopTurn, i.turn_running),
        (Decision::TakeBackMessage, i.held_message && !i.has_draft),
        (Decision::EditQueuedPrompts, i.queued_prompt),
        (Decision::CancelLoopWakeup, i.has_draft && ctrl_c_cancels_wakeup(i, press)),
        (
            Decision::CancelLimitWait,
            ctrl_c && i.has_draft && limit_wait_cancellable(i) && !(i.is_repeat && i.limit_wait == LimitWait::Chosen),
        ),
        (Decision::ClearDraft, i.has_draft),
        (Decision::StopToolCall, i.detached_tool_call),
        (Decision::Ignore, ctrl_c && i.is_repeat && i.last_press_cleared_draft && i.limit_wait != LimitWait::None),
        (Decision::StopBackgroundWork, ctrl_c && i.background_work),
        (
            Decision::Repeat,
            i.is_repeat && !ctrl_c_cancels_wakeup(i, press) && !(ctrl_c && i.limit_wait == LimitWait::Automatic),
        ),
        (Decision::DropArtifactNotice, ctrl_c && i.artifact_notice),
        (Decision::CancelLoopWakeup, i.loop_wakeup && (!ctrl_c || !i.ctrl_c_keeps_loop_wakeup)),
        (Decision::CancelLimitWait, limit_wait_cancellable(i)),
    ];
    rows.into_iter().find(|(_, holds)| *holds).map_or(Decision::Nothing, |(decision, _)| decision)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Effects {
    pub loop_wakeup: bool,
    pub limit_wait: bool,
}

pub(super) fn effects(press: Press, inputs: &Inputs) -> Effects {
    let decision = decide(press, inputs);
    let stops_turn = decision == Decision::StopTurn || (decision == Decision::StopViewedAgent && inputs.turn_running);
    let acts = stops_turn
        || (!matches!(decision, Decision::Pass | Decision::Nothing)
            && if press == Press::CtrlC {
                !matches!(decision, Decision::ClearDraft | Decision::Ignore | Decision::Repeat)
            } else {
                !inputs.has_draft && !inputs.is_repeat
            });
    Effects {
        loop_wakeup: acts && (press == Press::Escape || stops_turn || !inputs.ctrl_c_keeps_loop_wakeup),
        limit_wait: decision == Decision::CancelLimitWait
            || (acts
                && inputs.limit_wait == LimitWait::Automatic
                && (!inputs.has_draft || (press == Press::CtrlC && !inputs.viewing_agent))),
    }
}

pub(super) fn kept_label(press: Press, inputs: &Inputs) -> Option<&'static str> {
    match decide(press, &Inputs { is_repeat: false, ..*inputs }) {
        Decision::StopBackgroundWork | Decision::DropArtifactNotice => Some("Background work"),
        Decision::CancelLoopWakeup => Some("/loop"),
        Decision::CancelLimitWait => Some("Automatic continue"),
        _ => None,
    }
}

pub(super) fn kept_text(label: &str, key: &str) -> String {
    format!("{label} kept \u{b7} pause, then {key} to stop it")
}

pub(super) fn stopped_by_user_text(descriptions: &[String]) -> Option<String> {
    match descriptions {
        [] => None,
        [one] => Some(format!("Background agent \"{one}\" was stopped by the user.")),
        many => Some(format!(
            "{} background agents were stopped by the user: {}.",
            many.len(),
            many.iter().map(|description| format!("\"{description}\"")).collect::<Vec<_>>().join(", ")
        )),
    }
}

const ACTED_REPEAT: Duration = Duration::from_millis(1000);
const REPEATED_REPEAT: Duration = Duration::from_millis(850);

#[derive(Debug, Default)]
pub(super) struct Presses {
    acted: Option<Instant>,
    repeated: Option<Instant>,
    cleared_draft: bool,
}

impl Presses {
    pub(super) fn is_repeat(&self, now: Instant) -> bool {
        let within = |at: Option<Instant>, window: Duration| at.is_some_and(|at| now.saturating_duration_since(at) < window);
        within(self.acted, ACTED_REPEAT) || within(self.repeated, REPEATED_REPEAT)
    }

    pub(super) fn last_press_cleared_draft(&self) -> bool {
        self.cleared_draft
    }

    pub(super) fn note(&mut self, press: Press, decision: Decision, now: Instant) {
        if decision == Decision::Pass {
            return;
        }
        self.cleared_draft = press == Press::CtrlC && decision == Decision::ClearDraft;
        match decision {
            Decision::Repeat | Decision::Ignore => self.repeated = Some(now),
            Decision::Nothing => {}
            _ => self.acted = Some(now),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ctrl_c_stops_background_work_and_a_fast_repeat_keeps_it_with_a_notice() {
        let idle = Inputs { background_work: true, ..Inputs::default() };
        assert_eq!(decide(Press::CtrlC, &idle), Decision::StopBackgroundWork);
        assert_eq!(decide(Press::Escape, &idle), Decision::Nothing);
        let repeat = Inputs { is_repeat: true, ..idle };
        assert_eq!(decide(Press::CtrlC, &repeat), Decision::StopBackgroundWork);
        let repeat_after_stop = Inputs { is_repeat: true, background_work: false, loop_wakeup: true, ctrl_c_keeps_loop_wakeup: true, ..Inputs::default() };
        assert_eq!(decide(Press::CtrlC, &repeat_after_stop), Decision::Repeat);
        assert_eq!(kept_label(Press::CtrlC, &repeat_after_stop), None);
        let esc_repeat = Inputs { is_repeat: true, loop_wakeup: true, ..Inputs::default() };
        assert_eq!(decide(Press::Escape, &esc_repeat), Decision::Repeat);
        assert_eq!(kept_label(Press::Escape, &esc_repeat), Some("/loop"));
        assert_eq!(kept_text("/loop", "esc"), "/loop kept \u{b7} pause, then esc to stop it");
    }

    #[test]
    fn a_repeat_after_clearing_the_draft_is_ignored_while_a_limit_wait_runs() {
        let inputs = Inputs { is_repeat: true, last_press_cleared_draft: true, limit_wait: LimitWait::Chosen, ..Inputs::default() };
        assert_eq!(decide(Press::CtrlC, &inputs), Decision::Ignore);
        assert_eq!(kept_label(Press::CtrlC, &inputs), Some("Automatic continue"));
        assert_eq!(decide(Press::CtrlC, &Inputs { is_repeat: false, ..inputs }), Decision::CancelLimitWait);
    }

    #[test]
    fn the_running_turn_wins_and_its_stop_also_cancels_the_waits() {
        let inputs = Inputs { turn_running: true, has_draft: true, loop_wakeup: true, limit_wait: LimitWait::Automatic, ..Inputs::default() };
        assert_eq!(decide(Press::Escape, &inputs), Decision::StopTurn);
        assert_eq!(effects(Press::Escape, &inputs), Effects { loop_wakeup: true, limit_wait: false });
        assert_eq!(effects(Press::CtrlC, &inputs), Effects { loop_wakeup: true, limit_wait: true });
    }

    #[test]
    fn a_draft_is_cleared_first_unless_ctrl_c_has_a_wakeup_or_wait_to_cancel() {
        let draft = Inputs { has_draft: true, loop_wakeup: true, ..Inputs::default() };
        assert_eq!(decide(Press::Escape, &draft), Decision::ClearDraft);
        assert_eq!(decide(Press::CtrlC, &draft), Decision::CancelLoopWakeup);
        let kept = Inputs { ctrl_c_keeps_loop_wakeup: true, ..draft };
        assert_eq!(decide(Press::CtrlC, &kept), Decision::ClearDraft);
        let waiting = Inputs { has_draft: true, limit_wait: LimitWait::Automatic, ..Inputs::default() };
        assert_eq!(decide(Press::CtrlC, &waiting), Decision::CancelLimitWait);
        assert_eq!(decide(Press::Escape, &waiting), Decision::ClearDraft);
    }

    #[test]
    fn escape_on_an_empty_prompt_cancels_the_wakeup_then_the_wait() {
        assert_eq!(decide(Press::Escape, &Inputs { loop_wakeup: true, ..Inputs::default() }), Decision::CancelLoopWakeup);
        let chosen = Inputs { limit_wait: LimitWait::Chosen, ..Inputs::default() };
        assert_eq!(decide(Press::Escape, &chosen), Decision::CancelLimitWait);
        assert_eq!(decide(Press::Escape, &Inputs { turn_ending: true, ..chosen }), Decision::Nothing);
        assert_eq!(decide(Press::Escape, &Inputs { escape_taken: true, loop_wakeup: true, ..Inputs::default() }), Decision::Pass);
    }

    #[test]
    fn presses_count_as_repeats_inside_their_windows() {
        let start = Instant::now();
        let mut presses = Presses::default();
        presses.note(Press::CtrlC, Decision::ClearDraft, start);
        assert!(presses.last_press_cleared_draft());
        assert!(presses.is_repeat(start + Duration::from_millis(999)));
        assert!(!presses.is_repeat(start + Duration::from_millis(1000)));
        presses.note(Press::CtrlC, Decision::Repeat, start + Duration::from_millis(1500));
        assert!(!presses.last_press_cleared_draft());
        assert!(presses.is_repeat(start + Duration::from_millis(2349)));
        assert!(!presses.is_repeat(start + Duration::from_millis(2350)));
    }

    #[test]
    fn the_model_is_told_which_background_agents_the_user_stopped() {
        assert_eq!(stopped_by_user_text(&[]), None);
        assert_eq!(stopped_by_user_text(&["lint".into()]).as_deref(), Some("Background agent \"lint\" was stopped by the user."));
        assert_eq!(
            stopped_by_user_text(&["lint".into(), "build docs".into()]).as_deref(),
            Some("2 background agents were stopped by the user: \"lint\", \"build docs\".")
        );
    }
}
