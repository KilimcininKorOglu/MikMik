use super::shell_mode::without_bang;
use super::{App, InputState, QueuedInput};

#[derive(Debug, PartialEq, Eq)]
enum Pick {
    Nothing,
    NeedsEmptyDraft,
    Take { positions: Vec<usize>, bash: bool },
}

fn pick(entries: &[Option<bool>], draft_empty: bool) -> Pick {
    let editable: Vec<(usize, bool)> = entries.iter().enumerate().filter_map(|(at, entry)| entry.map(|shell| (at, shell))).collect();
    if editable.is_empty() {
        return Pick::Nothing;
    }
    let candidates: Vec<(usize, bool)> = editable.into_iter().filter(|&(_, shell)| draft_empty || !shell).collect();
    if candidates.is_empty() {
        return Pick::NeedsEmptyDraft;
    }
    let bash = candidates.iter().all(|&(_, shell)| shell);
    Pick::Take { positions: candidates.into_iter().filter(|&(_, shell)| bash || !shell).map(|(at, _)| at).collect(), bash }
}

fn merge(queued: Vec<InputState>, draft: InputState, next_id: &mut usize) -> InputState {
    let mut merged = InputState::new();
    for input in queued.into_iter().filter(|input| !input.text.is_empty()) {
        merged.restore(input, next_id);
    }
    if merged.text.is_empty() {
        return draft;
    }
    if draft.text.is_empty() {
        merged.cursor = merged.text.chars().count() + draft.cursor;
        return merged;
    }
    merged.restore(draft, next_id);
    merged
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Recall {
    Nothing,
    Refused,
    Taken,
}

impl App {
    fn queue_entries(&self) -> Vec<Option<bool>> {
        self.context_queue
            .iter()
            .map(|queued| match queued {
                QueuedInput::Local(_, id, Some(_)) => Some(self.shell.holds_queued(id)),
                _ => None,
            })
            .collect()
    }

    pub(super) fn esc_recalls_queued(&self) -> bool {
        !crate::env_registry::env_bool("CLAUDE_CODE_KB_COHESION_FIXES")
            && matches!(pick(&self.queue_entries(), self.input.text.is_empty()), Pick::Take { .. })
    }

    pub(super) fn recall_queued(&mut self) -> Recall {
        let (positions, bash) = match pick(&self.queue_entries(), self.input.text.is_empty()) {
            Pick::Nothing => return Recall::Nothing,
            Pick::NeedsEmptyDraft => return Recall::Refused,
            Pick::Take { positions, bash } => (positions, bash),
        };
        let mut taken = Vec::with_capacity(positions.len());
        for (at, queued) in std::mem::take(&mut self.context_queue).into_iter().enumerate() {
            match queued {
                // A prompt the running turn already took stays: it leaves
                // the queue as sent.
                QueuedInput::Local(raw, id, Some(mut input)) if positions.contains(&at) && self.take_back(&id) => {
                    // The prompt goes back to the composer unread: its
                    // enqueue-time classifier entry goes too.
                    self.rt.journal_retract_user(&id);
                    let shell = self.shell.holds_queued(&id);
                    // One its hooks still screen never wrote its `enqueue`.
                    if !self.forget_screening(&id) {
                        self.record_queue_row(super::send_now::QueueRow::PopAll(super::send_now::queued_content(&raw, shell)));
                    }
                    if shell {
                        self.shell.forget_queued(&id);
                        without_bang(&mut input);
                    }
                    if self.piped_text_id.as_deref() == Some(id.as_str()) {
                        self.piped_text_id = None;
                    }
                    taken.push(input);
                }
                other => self.context_queue.push_back(other),
            }
        }
        if !self.context_queue.iter().any(|queued| matches!(queued, QueuedInput::Local(..))) {
            self.queue_counted = false;
        }
        let draft = std::mem::replace(&mut self.input, InputState::new());
        self.input = merge(taken, draft, &mut self.paste_id);
        self.shell.set_bash(bash);
        self.hist_idx = None;
        self.settle_vim_cursor();
        self.repin();
        Recall::Taken
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(text: &str) -> InputState {
        let mut input = InputState::new();
        input.set(text.to_string());
        input
    }

    #[test]
    fn typed_prompts_come_back_and_shell_lines_only_into_an_empty_composer() {
        let prompt = Some(false);
        let shell = Some(true);
        assert_eq!(pick(&[None, None], true), Pick::Nothing);
        assert_eq!(pick(&[prompt, None, prompt], false), Pick::Take { positions: vec![0, 2], bash: false });
        assert_eq!(pick(&[shell, prompt], true), Pick::Take { positions: vec![1], bash: false });
        assert_eq!(pick(&[shell, prompt], false), Pick::Take { positions: vec![1], bash: false });
        assert_eq!(pick(&[shell, None, shell], true), Pick::Take { positions: vec![0, 2], bash: true });
        assert_eq!(pick(&[shell], false), Pick::NeedsEmptyDraft);
    }

    #[test]
    fn queued_prompts_come_back_ahead_of_the_draft_with_their_pastes() {
        let mut next_id = 0;
        let mut first = typed("fix ");
        first.paste("a\nb\nc\nd", &mut next_id);
        let mut draft = typed("draft");
        draft.cursor = 2;
        let merged = merge(vec![first, typed(""), typed("then test")], draft, &mut next_id);
        assert_eq!(merged.text, "fix [Pasted text #1 +3 lines]\nthen test\ndraft");
        assert_eq!(merged.resolved_text(), "fix a\nb\nc\nd\nthen test\ndraft");
        assert_eq!(merged.cursor, "fix [Pasted text #1 +3 lines]\nthen test\n".chars().count() + 2);
    }

    #[test]
    fn an_empty_draft_leaves_the_cursor_after_the_queued_text() {
        let mut next_id = 0;
        let merged = merge(vec![typed("one"), typed("two")], InputState::new(), &mut next_id);
        assert_eq!(merged.text, "one\ntwo");
        assert_eq!(merged.cursor, 7);
        let untouched = merge(vec![typed("")], typed("draft"), &mut next_id);
        assert_eq!((untouched.text.as_str(), untouched.cursor), ("draft", 5));
    }

    #[test]
    fn a_shared_paste_number_is_renumbered() {
        let (mut first_id, mut second_id) = (0, 0);
        let mut first = InputState::new();
        first.paste("x\ny\nz\nw", &mut first_id);
        let mut second = InputState::new();
        second.paste("p\nq\nr\ns", &mut second_id);
        let mut next_id = 1;
        let merged = merge(vec![first, second], InputState::new(), &mut next_id);
        assert_eq!(merged.text, "[Pasted text #1 +3 lines]\n[Pasted text #2 +3 lines]");
        assert_eq!(merged.resolved_text(), "x\ny\nz\nw\np\nq\nr\ns");
        assert_eq!(next_id, 2);
    }
}
