use std::sync::Arc;

use parking_lot::Mutex;

use crate::tools::Runtime;

static UNSETTLED: Mutex<Option<Arc<Runtime>>> = parking_lot::const_mutex(None);

pub(super) fn register(rt: Arc<Runtime>) {
    *UNSETTLED.lock() = Some(rt);
}

pub(super) fn settle() -> bool {
    take().is_some()
}

fn take() -> Option<Arc<Runtime>> {
    UNSETTLED.lock().take()
}

pub(crate) fn failsafe() {
    super::teardown_if_screen_up();
    let Some(rt) = take() else {
        return;
    };
    let worktree = rt
        .worktree_session()
        .filter(|state| !state.entered_existing)
        .map(|state| state.worktree_name);
    super::print_resume_hint(&rt, worktree.as_deref(), false, crossterm::terminal::size().ok().map(|(w, _)| w as usize));
}
