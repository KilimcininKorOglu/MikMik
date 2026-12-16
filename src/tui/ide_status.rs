use crate::ide::Status;

use super::notices;
use super::notifications::{self, Notification};

#[derive(Debug, PartialEq)]
pub(super) enum Change {
    Remove(&'static str),
    Add(Notification),
}

#[derive(Clone, Debug, PartialEq)]
struct Deps {
    status: Status,
    name: Option<String>,
    held: bool,
    submits: Option<u64>,
    install_error: bool,
}

#[derive(Default)]
pub(super) struct IdeStatus {
    deps: Option<Deps>,
    submits: u64,
    held_at: Option<u64>,
    pinned: Option<String>,
    install_error: Option<bool>,
}

const DISCONNECTED: &str = "ide-status-disconnected";

impl IdeStatus {
    pub(super) fn note_submit(&mut self) {
        self.submits += 1;
    }

    pub(super) fn pinned(&self) -> Option<&str> {
        self.pinned.as_deref()
    }

    pub(super) fn step(&mut self, remote: bool, status: Status, name: Option<String>, held: bool, install_failed: bool) -> Vec<Change> {
        let install_error = install_failed && status != Status::Connected;
        let mut changes = self.connection(remote, status, name, held, install_error);
        if self.install_error != Some(install_error) {
            self.install_error = Some(install_error);
            if !remote {
                changes.push(if install_error {
                    Change::Add(notices::ide_install_error())
                } else {
                    Change::Remove(notices::IDE_INSTALL_ERROR)
                });
            }
        }
        changes
    }

    fn connection(&mut self, remote: bool, status: Status, name: Option<String>, held: bool, install_error: bool) -> Vec<Change> {
        let deps = Deps { status, name, held, submits: held.then_some(self.submits), install_error };
        if self.deps.as_ref() == Some(&deps) {
            return Vec::new();
        }
        let Deps { status, name, .. } = self.deps.insert(deps).clone();
        if remote {
            return Vec::new();
        }
        if !held {
            self.held_at = None;
        } else if self.held_at.is_none() {
            self.held_at = Some(self.submits);
        }
        let name = match name {
            Some(name) if status == Status::Failed && !install_error => name,
            _ => {
                self.pinned = None;
                return vec![Change::Remove(DISCONNECTED)];
            }
        };
        if held {
            self.pinned = (self.held_at == Some(self.submits)).then(|| notifications::ide_other_session(&name));
            return vec![Change::Remove(DISCONNECTED)];
        }
        self.pinned = None;
        vec![Change::Add(notifications::ide_disconnected(&name))]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name() -> Option<String> {
        Some("VS Code".to_string())
    }

    #[test]
    fn a_dropped_link_is_announced_once_per_change() {
        let mut ide = IdeStatus::default();
        assert_eq!(
            ide.step(false, Status::Connected, name(), false, false),
            vec![Change::Remove(DISCONNECTED), Change::Remove(notices::IDE_INSTALL_ERROR)]
        );
        let changes = ide.step(false, Status::Failed, name(), false, false);
        let [Change::Add(note)] = changes.as_slice() else { panic!("{changes:?}") };
        assert_eq!(note.key, DISCONNECTED);
        assert_eq!(note.plain(), "VS Code disconnected");
        assert_eq!(note.segments[0].tone, Some(notifications::Tone::Error));
        assert!(ide.step(false, Status::Failed, name(), false, false).is_empty());
        assert_eq!(ide.pinned(), None);
    }

    #[test]
    fn a_taken_link_pins_its_row_until_the_next_prompt() {
        let mut ide = IdeStatus::default();
        ide.step(false, Status::Connected, name(), false, false);
        assert_eq!(ide.step(false, Status::Failed, name(), true, false), vec![Change::Remove(DISCONNECTED)]);
        assert_eq!(ide.pinned(), Some("VS Code switched to another Claude Code session \u{b7} /ide to switch back"));
        ide.note_submit();
        ide.step(false, Status::Failed, name(), true, false);
        assert_eq!(ide.pinned(), None);
        ide.step(false, Status::Connected, name(), false, false);
        ide.step(false, Status::Failed, name(), true, false);
        assert!(ide.pinned().is_some());
    }

    #[test]
    fn a_remote_session_shows_nothing() {
        let mut ide = IdeStatus::default();
        assert!(ide.step(true, Status::Failed, name(), true, true).is_empty());
        assert_eq!(ide.pinned(), None);
    }

    #[test]
    fn a_failed_install_replaces_the_link_notices_until_the_ide_connects() {
        let mut ide = IdeStatus::default();
        ide.step(false, Status::Failed, name(), false, false);
        let changes = ide.step(false, Status::Failed, name(), false, true);
        let [Change::Remove(DISCONNECTED), Change::Add(note)] = changes.as_slice() else { panic!("{changes:?}") };
        assert_eq!(note.key, "ide-status-install-error");
        assert_eq!(note.plain(), "couldn't install IDE extension \u{b7} /status for details");
        assert_eq!(note.segments[0].tone, Some(notifications::Tone::Error));
        ide.step(false, Status::Failed, name(), true, true);
        assert_eq!(ide.pinned(), None);
        let changes = ide.step(false, Status::Connected, name(), false, true);
        assert_eq!(changes, vec![Change::Remove(DISCONNECTED), Change::Remove(notices::IDE_INSTALL_ERROR)]);
    }
}
