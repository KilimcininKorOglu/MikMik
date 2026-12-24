//! The groups of the agent view, and the way to it. The view itself is in the
//! crate `mikmik-screen`.

use crate::agentview::Args;
use crate::programs::screen;

pub fn group_of_state(state: &str) -> usize {
    group_of(state)
}

pub fn group_of(state: &str) -> usize {
    match state {
        "blocked" => 0,
        "working" => 1,
        _ => 2,
    }
}

pub fn run(args: &Args) -> i32 {
    (screen().agent_view)(args)
}

pub fn run_current(args: &Args, current: &str, mode: crate::permissions::Mode) -> i32 {
    (screen().agent_view_current)(args, current, mode)
}

pub fn run_selected(args: &Args, id: &str) -> i32 {
    (screen().agent_view_selected)(args, id)
}

pub fn note_handoff() {
    (screen().agent_view_handoff)()
}

pub fn origin_short() -> Option<String> {
    (screen().agent_view_origin)()
}
