use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::Value;

static RUNS_SUBCOMMAND: AtomicBool = AtomicBool::new(false);
static NOTICE_WRITTEN: AtomicBool = AtomicBool::new(false);

pub fn mark_runs_subcommand() {
    RUNS_SUBCOMMAND.store(true, Ordering::SeqCst);
}

fn runs_subcommand() -> bool {
    RUNS_SUBCOMMAND.load(Ordering::SeqCst)
}

const OWNED_SOURCES: [&str; 3] = ["userSettings", "flagSettings", "policySettings"];

#[derive(Clone, Copy, Debug)]
pub struct Facts {
    pub runs_subcommand: bool,
    pub trusted: bool,
    pub named_by_owned_source: bool,
    pub home_folder: bool,
    pub gate: bool,
}

pub fn refuses(facts: Facts) -> bool {
    facts.runs_subcommand && !facts.trusted && !facts.named_by_owned_source && !facts.home_folder && facts.gate
}

pub(crate) fn named_by_folder(sources: &[(String, Value)], setting: &str, command: &str) -> bool {
    sources
        .iter()
        .any(|(name, source)| matches!(name.as_str(), "projectSettings" | "localSettings") && source.get(setting).and_then(Value::as_str) == Some(command))
}

fn named_by_owned_source(sources: &[(String, Value)], setting: &str, command: &str) -> bool {
    sources
        .iter()
        .any(|(name, source)| OWNED_SOURCES.contains(&name.as_str()) && source.get(setting).and_then(Value::as_str) == Some(command))
}

fn is_home_folder(cwd: &Path) -> bool {
    let Some(home) = crate::platform::home_dir() else { return false };
    let canonical = |path: &Path| crate::platform::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    canonical(&home) == canonical(cwd)
}

pub fn notice(setting: &str) -> String {
    format!(
        "Claude Code did not run the {setting} command, because the folder it started in is not trusted. If you trust that folder, run `claude` there, accept the trust prompt, then try again. If you can't, name the same command in a file and start with `claude --settings <file>`.\n"
    )
}

pub fn refused(setting: &str, command: &str) -> bool {
    let sources = crate::config::settings_sources();
    if !named_by_folder(&sources, setting, command) {
        return false;
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    let facts = Facts {
        runs_subcommand: runs_subcommand(),
        trusted: crate::config::project_trusted(&cwd),
        named_by_owned_source: named_by_owned_source(&sources, setting, command),
        home_folder: is_home_folder(&cwd),
        gate: crate::flags::on("tengu_gentle_donut"),
    };
    if !refuses(facts) {
        return false;
    }
    if !NOTICE_WRITTEN.swap(true, Ordering::SeqCst) {
        eprint!("{}", notice(setting));
    }
    true
}

pub fn shown_command(setting: &str) -> Option<String> {
    let sources = crate::config::settings_sources();
    let named = |owned: bool| {
        sources
            .iter()
            .filter(|(name, _)| OWNED_SOURCES.contains(&name.as_str()) == owned)
            .find_map(|(_, source)| source.get(setting).and_then(Value::as_str).filter(|command| !command.is_empty()).map(str::to_string))
    };
    if let Some(command) = named(true) {
        return Some(command);
    }
    let command = named(false)?;
    let cwd = std::env::current_dir().unwrap_or_default();
    let facts = Facts {
        runs_subcommand: runs_subcommand(),
        trusted: crate::config::project_trusted(&cwd),
        named_by_owned_source: false,
        home_folder: is_home_folder(&cwd),
        gate: crate::flags::on("tengu_gentle_donut"),
    };
    (!refuses(facts)).then_some(command)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn base() -> Facts {
        Facts { runs_subcommand: true, trusted: false, named_by_owned_source: false, home_folder: false, gate: true }
    }

    #[test]
    fn a_subcommand_in_an_untrusted_folder_refuses() {
        assert!(refuses(base()));
    }

    #[test]
    fn each_exemption_lifts_the_refusal() {
        assert!(!refuses(Facts { runs_subcommand: false, ..base() }));
        assert!(!refuses(Facts { trusted: true, ..base() }));
        assert!(!refuses(Facts { named_by_owned_source: true, ..base() }));
        assert!(!refuses(Facts { home_folder: true, ..base() }));
        assert!(!refuses(Facts { gate: false, ..base() }));
    }

    #[test]
    fn only_the_folders_own_settings_are_held_back() {
        let sources = vec![
            ("userSettings".to_string(), json!({"apiKeyHelper": "a"})),
            ("projectSettings".to_string(), json!({"apiKeyHelper": "b"})),
            ("localSettings".to_string(), json!({"awsAuthRefresh": "c"})),
        ];
        assert!(!named_by_folder(&sources, "apiKeyHelper", "a"));
        assert!(named_by_folder(&sources, "apiKeyHelper", "b"));
        assert!(named_by_folder(&sources, "awsAuthRefresh", "c"));
        assert!(named_by_owned_source(&sources, "apiKeyHelper", "a"));
        assert!(!named_by_owned_source(&sources, "apiKeyHelper", "b"));
    }

    #[test]
    fn the_same_command_in_the_user_file_still_runs() {
        let sources = vec![
            ("userSettings".to_string(), json!({"apiKeyHelper": "same"})),
            ("projectSettings".to_string(), json!({"apiKeyHelper": "same"})),
        ];
        assert!(named_by_folder(&sources, "apiKeyHelper", "same"));
        assert!(named_by_owned_source(&sources, "apiKeyHelper", "same"));
    }

    #[test]
    fn the_notice_names_the_setting() {
        assert!(notice("gcpAuthRefresh").starts_with("Claude Code did not run the gcpAuthRefresh command, because the folder it started in is not trusted."));
    }
}
