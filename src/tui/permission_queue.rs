use super::{App, PendingPermission};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Place {
    Queue,
    Under,
    OnTop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Slot {
    order: u64,
    place: Place,
    counted: bool,
}

impl Slot {
    pub(super) fn place_for(person_only: bool, countdown: bool) -> Place {
        if person_only {
            Place::Under
        } else if countdown {
            Place::OnTop
        } else {
            Place::Queue
        }
    }
}

pub(super) trait Ask {
    fn slot(&self) -> Slot;
    fn show_position(&mut self, label: Option<String>);
}

impl Ask for PendingPermission {
    fn slot(&self) -> Slot {
        self.slot
    }

    fn show_position(&mut self, label: Option<String>) {
        self.dialog.position = label;
    }
}

pub(super) struct AskStack<T> {
    waiting: Vec<T>,
    next_order: u64,
    settled: usize,
}

impl<T> Default for AskStack<T> {
    fn default() -> Self {
        AskStack { waiting: Vec::new(), next_order: 0, settled: 0 }
    }
}

impl<T: Ask> AskStack<T> {
    pub(super) fn slot(&mut self, place: Place, counted: bool) -> Slot {
        self.next_order += 1;
        Slot { order: self.next_order, place, counted }
    }

    pub(super) fn open(&mut self, shown: &mut Option<T>, ask: T) -> bool {
        let at = {
            let stack: Vec<Slot> = self.waiting.iter().chain(shown.iter()).map(Ask::slot).collect();
            seat(&stack, ask.slot())
        };
        let top = match at {
            Some(index) if index < self.waiting.len() => {
                self.waiting.insert(index, ask);
                false
            }
            Some(_) => {
                self.waiting.push(ask);
                false
            }
            None => {
                if let Some(covered) = shown.take() {
                    self.waiting.push(covered);
                }
                *shown = Some(ask);
                true
            }
        };
        self.relabel(shown);
        top
    }

    pub(super) fn close_shown(&mut self, shown: &mut Option<T>) -> Option<T> {
        let closed = shown.take()?;
        *shown = self.waiting.pop();
        self.settle(&closed, shown);
        self.relabel(shown);
        Some(closed)
    }

    pub(super) fn close_where(&mut self, shown: &mut Option<T>, mut gone: impl FnMut(&T) -> bool) -> (Vec<T>, bool) {
        let mut closed = Vec::new();
        let mut index = 0;
        while index < self.waiting.len() {
            if gone(&self.waiting[index]) {
                let ask = self.waiting.remove(index);
                self.settle(&ask, shown);
                closed.push(ask);
            } else {
                index += 1;
            }
        }
        let mut revealed = false;
        if shown.as_ref().is_some_and(&mut gone) {
            closed.extend(self.close_shown(shown));
            revealed = shown.is_some();
        }
        self.relabel(shown);
        (closed, revealed)
    }

    pub(super) fn clear(&mut self, shown: &mut Option<T>) {
        *shown = None;
        self.waiting.clear();
        self.settled = 0;
    }

    pub(super) fn waiting_mut(&mut self) -> impl Iterator<Item = &mut T> {
        self.waiting.iter_mut()
    }

    fn settle(&mut self, ask: &T, shown: &Option<T>) {
        if !ask.slot().counted {
            return;
        }
        let pending = self.pending(shown);
        self.settled = if pending == 0 { 0 } else { self.settled + 1 };
    }

    fn pending(&self, shown: &Option<T>) -> usize {
        self.waiting.iter().chain(shown.iter()).filter(|ask| ask.slot().counted).count()
    }

    fn label(&self, shown: &Option<T>) -> Option<String> {
        if !shown.as_ref().is_some_and(|ask| ask.slot().counted) {
            return None;
        }
        let total = self.settled + self.pending(shown);
        (total >= 2).then(|| format!("{} of {}", self.settled + 1, total))
    }

    fn relabel(&self, shown: &mut Option<T>) {
        let label = self.label(shown);
        if let Some(ask) = shown.as_mut() {
            ask.show_position(label);
        }
    }
}

fn seat(stack: &[Slot], ask: Slot) -> Option<usize> {
    match ask.place {
        Place::Queue => queue_seat(stack, ask.order),
        // `"under"` with anything open goes to the bottom (`h` is 0: no
        // yielding or held-top prompt is ever on this stack).
        Place::Under => (!stack.is_empty()).then_some(0),
        Place::OnTop => None,
    }
}

fn queue_seat(stack: &[Slot], order: u64) -> Option<usize> {
    let placed = |slot: &Slot| slot.place != Place::OnTop;
    let first_countdown = stack.iter().position(|slot| slot.place == Place::OnTop);
    let at = match stack.iter().position(|slot| placed(slot) && slot.order <= order) {
        Some(at) => Some(at),
        None => match (stack.iter().rposition(|slot| slot.place == Place::Queue), stack.iter().rposition(placed)) {
            (Some(_), Some(last)) => Some(last + 1),
            _ => first_countdown,
        },
    }?;
    let at = first_countdown.map_or(at, |countdown| at.min(countdown));
    (at < stack.len()).then_some(at)
}

impl App {
    pub(super) fn open_permission(&mut self, ask: PendingPermission) {
        let tool = ask.tool.clone();
        if self.permission_stack.open(&mut self.permission, ask) {
            self.permission_cue(&tool);
            self.repin();
        }
    }

    pub(super) fn take_permission(&mut self) -> Option<PendingPermission> {
        let taken = self.permission_stack.close_shown(&mut self.permission)?;
        self.reveal_permission();
        Some(taken)
    }

    pub(super) fn close_permissions(&mut self, gone: impl FnMut(&PendingPermission) -> bool) -> Vec<PendingPermission> {
        let (closed, revealed) = self.permission_stack.close_where(&mut self.permission, gone);
        if revealed {
            self.reveal_permission();
        } else if self.permission.is_none() && !closed.is_empty() {
            self.dialog_cue = None;
        }
        closed
    }

    pub(super) fn clear_permissions(&mut self) {
        self.permission_stack.clear(&mut self.permission);
    }

    pub(super) fn waiting_permissions(&mut self) -> impl Iterator<Item = &mut PendingPermission> {
        self.permission_stack.waiting_mut()
    }

    fn reveal_permission(&mut self) {
        match self.permission.as_ref().map(|prompt| prompt.tool.clone()) {
            Some(tool) => self.permission_cue(&tool),
            None => self.dialog_cue = None,
        }
    }

    fn permission_cue(&mut self, tool: &str) {
        self.dialog_cue = Some(crate::notify::DialogCue::shown(crate::notify::permission_dialog(tool), std::time::Instant::now()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::oneshot;

    struct TestAsk {
        slot: Slot,
        name: &'static str,
        reply: Option<oneshot::Sender<&'static str>>,
        label: Option<String>,
    }

    impl Ask for TestAsk {
        fn slot(&self) -> Slot {
            self.slot
        }
        fn show_position(&mut self, label: Option<String>) {
            self.label = label;
        }
    }

    fn ask(stack: &mut AskStack<TestAsk>, name: &'static str, place: Place) -> (TestAsk, oneshot::Receiver<&'static str>) {
        let (reply, answered) = oneshot::channel();
        (TestAsk { slot: stack.slot(place, true), name, reply: Some(reply), label: None }, answered)
    }

    fn shown_name(shown: &Option<TestAsk>) -> Option<&'static str> {
        shown.as_ref().map(|ask| ask.name)
    }

    fn answer(stack: &mut AskStack<TestAsk>, shown: &mut Option<TestAsk>, log: &mut Vec<&'static str>) {
        let mut answered = stack.close_shown(shown).expect("a prompt shows");
        log.push(answered.name);
        let _ = answered.reply.take().unwrap().send(answered.name);
    }

    #[test]
    fn two_concurrent_asks_both_reach_the_user_and_are_answered_in_order() {
        let mut stack = AskStack::default();
        let mut shown = None;
        let (first, mut first_rx) = ask(&mut stack, "first", Place::Queue);
        let (second, mut second_rx) = ask(&mut stack, "second", Place::Queue);
        assert!(stack.open(&mut shown, first));
        assert!(!stack.open(&mut shown, second));
        assert_eq!(shown_name(&shown), Some("first"));
        assert_eq!(shown.as_ref().unwrap().label.as_deref(), Some("1 of 2"));
        assert!(second_rx.try_recv().is_err());

        let mut log = Vec::new();
        answer(&mut stack, &mut shown, &mut log);
        assert_eq!(first_rx.try_recv(), Ok("first"));
        assert_eq!(shown_name(&shown), Some("second"));
        assert_eq!(shown.as_ref().unwrap().label.as_deref(), Some("2 of 2"));
        assert!(second_rx.try_recv().is_err());

        answer(&mut stack, &mut shown, &mut log);
        assert_eq!(second_rx.try_recv(), Ok("second"));
        assert_eq!(log, ["first", "second"]);
        assert!(shown.is_none());
    }

    #[test]
    fn waiting_asks_show_oldest_first_and_a_countdown_opens_on_top() {
        let mut stack = AskStack::default();
        let mut shown = None;
        for (name, place) in [("a", Place::Queue), ("b", Place::Queue), ("c", Place::Queue)] {
            let (entry, _) = ask(&mut stack, name, place);
            stack.open(&mut shown, entry);
        }
        assert_eq!(shown_name(&shown), Some("a"));
        let (timed, _) = ask(&mut stack, "timed", Place::OnTop);
        assert!(stack.open(&mut shown, timed));
        assert_eq!(shown.as_ref().unwrap().label.as_deref(), Some("1 of 4"));
        let (late, _) = ask(&mut stack, "late", Place::Queue);
        assert!(!stack.open(&mut shown, late));
        let mut log = Vec::new();
        while shown.is_some() {
            answer(&mut stack, &mut shown, &mut log);
        }
        assert_eq!(log, ["timed", "a", "b", "c", "late"]);
    }

    #[test]
    fn the_count_starts_over_once_every_ask_is_answered() {
        let mut stack = AskStack::default();
        let mut shown = None;
        let mut log = Vec::new();
        let (one, _) = ask(&mut stack, "one", Place::Queue);
        let (two, _) = ask(&mut stack, "two", Place::Queue);
        stack.open(&mut shown, one);
        stack.open(&mut shown, two);
        answer(&mut stack, &mut shown, &mut log);
        let (three, _) = ask(&mut stack, "three", Place::Queue);
        stack.open(&mut shown, three);
        assert_eq!(shown.as_ref().unwrap().label.as_deref(), Some("2 of 3"));
        answer(&mut stack, &mut shown, &mut log);
        answer(&mut stack, &mut shown, &mut log);
        let (alone, _) = ask(&mut stack, "alone", Place::Queue);
        stack.open(&mut shown, alone);
        assert_eq!(shown.as_ref().unwrap().label, None);
    }

    #[test]
    fn a_question_is_not_counted_and_a_closed_waiting_ask_leaves_quietly() {
        let mut stack = AskStack::default();
        let mut shown = None;
        let (question, _) = ask(&mut stack, "question", Place::Queue);
        let question = TestAsk { slot: Slot { counted: false, ..question.slot }, ..question };
        let (bash, _) = ask(&mut stack, "bash", Place::Queue);
        let (edit, _) = ask(&mut stack, "edit", Place::Queue);
        stack.open(&mut shown, question);
        stack.open(&mut shown, bash);
        stack.open(&mut shown, edit);
        assert_eq!(shown.as_ref().unwrap().label, None);
        let (closed, revealed) = stack.close_where(&mut shown, |ask| ask.name == "bash");
        assert_eq!(closed.iter().map(|ask| ask.name).collect::<Vec<_>>(), ["bash"]);
        assert!(!revealed);
        assert_eq!(shown_name(&shown), Some("question"));
        let mut log = Vec::new();
        answer(&mut stack, &mut shown, &mut log);
        assert_eq!(shown_name(&shown), Some("edit"));
        assert_eq!(shown.as_ref().unwrap().label.as_deref(), Some("2 of 2"));
    }

    #[test]
    fn another_agent_finishing_leaves_the_edit_open_for_approval() {
        let mut stack = AskStack::default();
        let mut shown = None;
        let (edit, mut edit_answer) = ask(&mut stack, "edit", Place::Queue);
        let (other, other_answer) = ask(&mut stack, "other", Place::Queue);
        stack.open(&mut shown, edit);
        stack.open(&mut shown, other);
        drop(other_answer);
        stack.close_where(&mut shown, |ask| ask.reply.as_ref().unwrap().is_closed());
        answer(&mut stack, &mut shown, &mut Vec::new());
        assert_eq!(edit_answer.try_recv().unwrap(), "edit");
    }

    #[test]
    fn a_person_only_question_goes_under_what_is_open() {
        let mut stack = AskStack::default();
        let mut shown = None;
        let (first, _) = ask(&mut stack, "first", Place::Queue);
        let (mods, _) = ask(&mut stack, "mods", Place::Under);
        let (next, _) = ask(&mut stack, "next", Place::Queue);
        stack.open(&mut shown, first);
        stack.open(&mut shown, mods);
        stack.open(&mut shown, next);
        let mut log = Vec::new();
        while shown.is_some() {
            answer(&mut stack, &mut shown, &mut log);
        }
        assert_eq!(log, ["first", "mods", "next"]);
    }
}
