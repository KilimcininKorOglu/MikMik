use std::path::{Path, PathBuf};

use serde_json::Value;

pub(crate) const ITERM2_KEYS: (&str, &str) = ("iterm2SetupInProgress", "iterm2BackupPath");
pub(crate) const APPLE_TERMINAL_KEYS: (&str, &str) = ("appleTerminalSetupInProgress", "appleTerminalBackupPath");

#[derive(Debug, PartialEq)]
pub(crate) struct Progress {
    pub(crate) in_progress: bool,
    pub(crate) backup: Option<PathBuf>,
}

impl Progress {
    pub(crate) fn read(root: &Value, keys: (&str, &str)) -> Progress {
        Progress {
            in_progress: root.get(keys.0).and_then(Value::as_bool).unwrap_or(false),
            backup: root
                .get(keys.1)
                .and_then(Value::as_str)
                .filter(|path| !path.is_empty())
                .map(PathBuf::from),
        }
    }
}

#[derive(Debug, PartialEq)]
pub(crate) enum Backup {
    Missing,
    Unsafe,
    Present,
}

#[derive(Debug, PartialEq)]
pub(crate) enum Outcome {
    NoBackup,
    Restored,
    Failed(PathBuf),
}

pub(crate) fn restore(
    progress: &Progress,
    backup: impl FnOnce(&Path) -> Backup,
    import: impl FnOnce(&Path) -> bool,
    clear: impl FnOnce(),
) -> Outcome {
    if !progress.in_progress {
        return Outcome::NoBackup;
    }
    let Some(path) = progress.backup.as_deref() else {
        clear();
        return Outcome::NoBackup;
    };
    match backup(path) {
        Backup::Missing => {
            clear();
            return Outcome::NoBackup;
        }
        Backup::Unsafe => return Outcome::Failed(path.to_path_buf()),
        Backup::Present => {}
    }
    if !import(path) {
        return Outcome::Failed(path.to_path_buf());
    }
    clear();
    Outcome::Restored
}

pub(crate) struct Restored {
    pub(crate) app: &'static str,
    pub(crate) domain: &'static str,
    pub(crate) outcome: Outcome,
}

#[derive(Debug, PartialEq)]
pub(crate) enum Stream {
    Stdout,
    Stderr,
}

#[derive(Debug, PartialEq)]
pub(crate) struct Notice {
    pub(crate) stream: Stream,
    pub(crate) text: String,
}

pub(crate) fn notice(app: &str, domain: &str, outcome: &Outcome, color: bool) -> Option<Notice> {
    let paint = |code: &str, text: String| if color { format!("\x1b[{code}m{text}\x1b[39m") } else { text };
    match outcome {
        Outcome::NoBackup => None,
        Outcome::Restored => Some(Notice {
            stream: Stream::Stdout,
            text: paint(
                "33",
                format!(
                    "Detected an interrupted {app} setup. Your original settings have been restored. You may need to restart {app} for the changes to take effect."
                ),
            ),
        }),
        Outcome::Failed(path) => Some(Notice {
            stream: Stream::Stderr,
            text: paint(
                "31",
                format!("Couldn't restore your {app} settings. To restore them, run: defaults import {domain} {}.", path.display()),
            ),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::Cell;

    fn marked(path: Option<&str>) -> Progress {
        Progress { in_progress: true, backup: path.map(PathBuf::from) }
    }

    #[test]
    fn no_mark_touches_nothing() {
        let outcome = restore(
            &Progress { in_progress: false, backup: Some("/b".into()) },
            |_| panic!("looked at a backup"),
            |_| panic!("imported"),
            || panic!("cleared"),
        );
        assert_eq!(outcome, Outcome::NoBackup);
    }

    #[test]
    fn a_mark_without_a_path_or_a_file_is_cleared() {
        let cleared = Cell::new(0);
        assert_eq!(restore(&marked(None), |_| panic!(), |_| panic!(), || cleared.set(cleared.get() + 1)), Outcome::NoBackup);
        assert_eq!(
            restore(&marked(Some("/gone")), |_| Backup::Missing, |_| panic!(), || cleared.set(cleared.get() + 1)),
            Outcome::NoBackup
        );
        assert_eq!(cleared.get(), 2);
    }

    #[test]
    fn a_failed_import_keeps_the_mark_and_names_the_backup() {
        let outcome = restore(&marked(Some("/b")), |_| Backup::Present, |_| false, || panic!("cleared"));
        assert_eq!(outcome, Outcome::Failed("/b".into()));
    }

    #[test]
    fn a_backup_that_is_not_safe_is_never_imported() {
        let outcome = restore(&marked(Some("/b")), |_| Backup::Unsafe, |_| panic!("imported"), || panic!("cleared"));
        assert_eq!(outcome, Outcome::Failed("/b".into()));
    }

    #[test]
    fn an_import_that_works_clears_the_mark_once() {
        let cleared = Cell::new(0);
        let imported = Cell::new(false);
        let outcome = restore(
            &marked(Some("/b")),
            |_| Backup::Present,
            |path| {
                assert_eq!(path, Path::new("/b"));
                imported.set(true);
                true
            },
            || cleared.set(cleared.get() + 1),
        );
        assert_eq!((outcome, imported.get(), cleared.get()), (Outcome::Restored, true, 1));
    }

    #[test]
    fn the_config_record_reads_the_way_the_reference_reads_it() {
        let root = json!({"appleTerminalSetupInProgress": true, "appleTerminalBackupPath": ""});
        assert_eq!(Progress::read(&root, APPLE_TERMINAL_KEYS), Progress { in_progress: true, backup: None });
        let root = json!({"iterm2SetupInProgress": "yes", "iterm2BackupPath": "/x"});
        assert_eq!(Progress::read(&root, ITERM2_KEYS), Progress { in_progress: false, backup: Some("/x".into()) });
        assert_eq!(Progress::read(&json!({}), ITERM2_KEYS), Progress { in_progress: false, backup: None });
    }

    #[test]
    fn the_notices_carry_the_reference_words_and_streams() {
        let restored = notice("Terminal.app", "com.apple.Terminal", &Outcome::Restored, false).unwrap();
        assert_eq!(restored.stream, Stream::Stdout);
        assert_eq!(
            restored.text,
            "Detected an interrupted Terminal.app setup. Your original settings have been restored. You may need to restart Terminal.app for the changes to take effect."
        );
        let failed = notice("iTerm2", "com.googlecode.iterm2", &Outcome::Failed("/p/b".into()), true).unwrap();
        assert_eq!(failed.stream, Stream::Stderr);
        assert_eq!(
            failed.text,
            "\x1b[31mCouldn't restore your iTerm2 settings. To restore them, run: defaults import com.googlecode.iterm2 /p/b.\x1b[39m"
        );
        assert_eq!(notice("iTerm2", "d", &Outcome::NoBackup, true), None);
    }
}
