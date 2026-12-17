use std::path::Path;
use std::sync::{LazyLock, Mutex};

use serde_json::Value;

use super::Policy;

const GATE: &str = "bot_protected_tengu_partitioned_river";
pub(crate) const ENV: &str = "CLAUDE_CODE_RELAUNCH_SANDBOX_HOLD";

const KEPT_ON: &str = "The sandbox stays on for this session, though the settings here do not turn it on, so Bash commands may ask first.";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Hold {
    pub is_strict: bool,
    pub is_strict_by_failed_read: bool,
    pub is_required: bool,
    pub is_auto_allow_off: bool,
    pub is_on_left_to_settings: bool,
    pub is_from_hosts_moves: bool,
}

impl Hold {
    fn flags(&self) -> [(&'static str, bool); 6] {
        [
            ("isStrict", self.is_strict),
            ("isStrictByFailedRead", self.is_strict_by_failed_read),
            ("isRequired", self.is_required),
            ("isAutoAllowOff", self.is_auto_allow_off),
            ("isOnLeftToSettings", self.is_on_left_to_settings),
            ("isFromHostsMoves", self.is_from_hosts_moves),
        ]
    }
}

static HOLD: LazyLock<Mutex<Option<Hold>>> = LazyLock::new(|| Mutex::new(from_env()));

fn slot() -> std::sync::MutexGuard<'static, Option<Hold>> {
    HOLD.lock().unwrap_or_else(|error| error.into_inner())
}

fn gate() -> bool {
    crate::config::growthbook_safe_gate(GATE, true)
}

pub(crate) fn current() -> Option<Hold> {
    let hold = *slot();
    hold.filter(|_| gate())
}

fn from_env() -> Option<Hold> {
    let value = crate::env_registry::process_env(ENV).filter(|value| !value.is_empty())?;
    crate::runtime_env::remove_var(ENV);
    Some(parse(&value))
}

fn parse(value: &str) -> Hold {
    let words: Vec<&str> = value.split(',').collect();
    let has = |name: &str| words.contains(&name);
    Hold {
        is_strict: has("isStrict"),
        is_strict_by_failed_read: has("isStrictByFailedRead"),
        is_required: has("isRequired"),
        is_auto_allow_off: has("isAutoAllowOff"),
        is_on_left_to_settings: has("isOnLeftToSettings"),
        is_from_hosts_moves: has("isFromHostsMoves"),
    }
}

fn encode(hold: &Hold) -> String {
    std::iter::once("on").chain(hold.flags().into_iter().filter(|(_, on)| *on).map(|(name, _)| name)).collect::<Vec<_>>().join(",")
}

pub(crate) fn relaunch_env() -> Option<(&'static str, String)> {
    current().map(|hold| (ENV, encode(&hold)))
}

fn captured(policy: &Policy, previous: Option<Hold>, repo: Option<&[Option<&Value>]>) -> Option<Hold> {
    if !policy.enabled {
        return previous;
    }
    let set = |key: &str, value: bool| repo.is_none_or(|blocks| blocks.iter().any(|block| block.and_then(|block| block.get(key)) == Some(&Value::Bool(value))));
    let (enabled, strict, required, auto_allow_off) =
        (set("enabled", true), set("allowUnsandboxedCommands", false), set("failIfUnavailable", true), set("autoAllowBashIfSandboxed", false));
    if !enabled && !strict && !required && !auto_allow_off {
        return previous;
    }
    let was = |part: fn(&Hold) -> bool| previous.as_ref().is_some_and(part);
    Some(Hold {
        is_strict: (strict || was(|hold| hold.is_strict)) && (!policy.allow_unsandboxed || super::unsandboxed_commands_disabled()),
        is_strict_by_failed_read: was(|hold| hold.is_strict_by_failed_read),
        is_required: (required || was(|hold| hold.is_required)) && policy.fail_if_unavailable,
        is_auto_allow_off: (auto_allow_off || was(|hold| hold.is_auto_allow_off)) && !policy.auto_allow_bash,
        is_on_left_to_settings: !enabled && previous.is_none_or(|hold| hold.is_on_left_to_settings),
        is_from_hosts_moves: repo.is_some() && previous.is_none_or(|hold| hold.is_from_hosts_moves),
    })
}

fn hold_through(hosts_move: bool) {
    if !gate() {
        *slot() = None;
        return;
    }
    let policy = &*Policy::session();
    let tiers = hosts_move.then(crate::config::settings_sources);
    let repo: Option<Vec<Option<&Value>>> = tiers.as_ref().map(|tiers| {
        ["projectSettings", "localSettings"]
            .iter()
            .map(|source| tiers.iter().rev().find(|(name, _)| name == source).and_then(|(_, settings)| settings.get("sandbox")))
            .collect()
    });
    let mut hold = slot();
    *hold = captured(policy, *hold, repo.as_deref());
}

pub(crate) fn hold_through_root_move() {
    hold_through(false);
}

pub(crate) fn hold_through_hosts_move() {
    hold_through(true);
}

pub(crate) fn release() {
    *slot() = None;
}

fn after_edit(hold: Option<Hold>, enabled: Option<bool>, auto_allow: Option<bool>, allow_unsandboxed: Option<bool>) -> Option<Hold> {
    if enabled == Some(false) {
        return None;
    }
    hold.map(|hold| Hold {
        is_strict: hold.is_strict && allow_unsandboxed != Some(true),
        is_auto_allow_off: hold.is_auto_allow_off && auto_allow != Some(true),
        ..hold
    })
}

pub(crate) fn launch_resumes(args: &[String]) -> bool {
    args.iter().any(|arg| match arg.strip_prefix("--") {
        Some(rest) => ["resume", "continue", "from-pr", "teleport"]
            .iter()
            .any(|flag| rest.strip_prefix(flag).is_some_and(|tail| tail.is_empty() || tail.starts_with('='))),
        None => arg.strip_prefix('-').is_some_and(|rest| rest.chars().take_while(char::is_ascii_lowercase).any(|c| c == 'c' || c == 'r')),
    })
}

pub(crate) fn after_sandbox_edit(enabled: Option<bool>, auto_allow: Option<bool>, allow_unsandboxed: Option<bool>) {
    let mut hold = slot();
    *hold = after_edit(*hold, enabled, auto_allow, allow_unsandboxed);
}

fn administered(tiers: &[(String, Value)], key: &str) -> bool {
    tiers.iter().any(|(source, settings)| {
        matches!(source.as_str(), "policySettings" | "flagSettings") && settings.get("sandbox").and_then(|sandbox| sandbox.get(key)).is_some()
    })
}

fn fold(policy: &mut Policy, hold: Hold, tiers: &[(String, Value)]) {
    let in_settings = policy.enabled;
    if !hold.is_on_left_to_settings && !administered(tiers, "enabled") {
        policy.enabled = true;
    }
    if hold.is_strict {
        policy.allow_unsandboxed = false;
    }
    if hold.is_required {
        policy.fail_if_unavailable = true;
    }
    if hold.is_auto_allow_off || !in_settings {
        policy.auto_allow_bash = false;
    }
}

pub(super) fn apply(policy: &mut Policy, tiers: &[(String, Value)]) {
    if let Some(hold) = current() {
        fold(policy, hold, tiers);
    }
}

fn folder_turns_it_on(dir: &Path) -> bool {
    ["settings.json", "settings.local.json"].iter().any(|name| {
        let path = dir.join(".claude").join(name);
        match std::fs::read_to_string(&path) {
            Ok(text) => match serde_json::from_str::<Value>(&text) {
                Ok(settings) => settings.pointer("/sandbox/enabled") == Some(&Value::Bool(true)),
                Err(_) => true,
            },
            Err(error) => error.kind() != std::io::ErrorKind::NotFound,
        }
    })
}

fn kept_on(policy: &Policy, tiers: &[(String, Value)]) -> bool {
    current().is_some()
        && policy.active()
        && !administered(tiers, "enabled")
        && !tiers.iter().any(|(source, settings)| {
            matches!(source.as_str(), "userSettings" | "localSettings") && settings.pointer("/sandbox/enabled") == Some(&Value::Bool(true))
        })
}

fn note_text(for_model_alone: bool, locked_or_print: bool) -> String {
    if for_model_alone {
        return KEPT_ON.to_string();
    }
    let text = format!("{KEPT_ON} A new session started here will not have it.");
    if locked_or_print {
        text
    } else {
        format!("{text} To turn it off, the person using this session can run /sandbox, which saves that choice for this repository.")
    }
}

pub(crate) fn kept_on_note(dir: &Path, for_model_alone: bool) -> Option<String> {
    let tiers = crate::config::settings_sources();
    if !kept_on(&Policy::session(), &tiers) || folder_turns_it_on(dir) {
        return None;
    }
    let locked = ["enabled", "autoAllowBashIfSandboxed", "allowUnsandboxedCommands"].iter().any(|key| administered(&tiers, key));
    Some(note_text(for_model_alone, locked || crate::builtin_agents::print_mode()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn on() -> Policy {
        Policy { enabled: true, ..Policy::default() }
    }

    #[test]
    fn a_move_holds_the_sandbox_as_it_stood() {
        let strict = Policy { allow_unsandboxed: false, fail_if_unavailable: true, auto_allow_bash: false, ..on() };
        let hold = captured(&strict, None, None).expect("held");
        assert!(hold.is_strict && hold.is_required && hold.is_auto_allow_off);
        assert!(!hold.is_on_left_to_settings && !hold.is_from_hosts_moves);
        let loose = captured(&on(), None, None).expect("held");
        assert!(!loose.is_strict && !loose.is_required && !loose.is_auto_allow_off);
        assert_eq!(captured(&Policy::default(), None, None), None, "a sandbox that is off holds nothing");
    }

    #[test]
    fn a_hosts_move_holds_only_what_the_repositorys_settings_set() {
        let strict = Policy { allow_unsandboxed: false, fail_if_unavailable: true, auto_allow_bash: false, ..on() };
        assert_eq!(captured(&strict, None, Some(&[None, None])), None, "nothing set in the repository holds nothing");
        let project = json!({ "allowUnsandboxedCommands": false });
        let hold = captured(&strict, None, Some(&[Some(&project), None])).expect("held");
        assert!(hold.is_strict && !hold.is_required && !hold.is_auto_allow_off);
        assert!(hold.is_on_left_to_settings, "the repository did not turn the sandbox on, so the settings decide it");
        assert!(hold.is_from_hosts_moves);
        let local = json!({ "enabled": true });
        let enabled = captured(&strict, None, Some(&[None, Some(&local)])).expect("held");
        assert!(!enabled.is_on_left_to_settings && !enabled.is_strict);
        let after_own = captured(&strict, Some(Hold { is_required: true, ..Hold::default() }), Some(&[Some(&project), None])).expect("held");
        assert!(after_own.is_required && !after_own.is_from_hosts_moves && !after_own.is_on_left_to_settings, "an earlier hold's parts stay");
    }

    #[test]
    fn the_hold_keeps_the_new_folders_settings_from_loosening_the_sandbox() {
        let hold = Hold { is_strict: true, is_required: true, ..Hold::default() };
        let mut policy = Policy::default();
        fold(&mut policy, hold, &[]);
        assert!(policy.enabled, "the hold keeps the sandbox on");
        assert!(!policy.allow_unsandboxed && policy.fail_if_unavailable);
        assert!(!policy.auto_allow_bash, "while only the hold keeps it on, commands are not auto-allowed");

        let mut in_settings = on();
        fold(&mut in_settings, Hold::default(), &[]);
        assert!(in_settings.auto_allow_bash && in_settings.allow_unsandboxed, "settings that turn it on keep their own answers");
        fold(&mut in_settings, Hold { is_auto_allow_off: true, ..Hold::default() }, &[]);
        assert!(!in_settings.auto_allow_bash);

        let managed = [("policySettings".to_string(), json!({ "sandbox": { "enabled": false } }))];
        let mut decided = Policy::default();
        fold(&mut decided, Hold::default(), &managed);
        assert!(!decided.enabled, "managed settings that decide the sandbox win over the hold");
    }

    #[test]
    fn sandbox_edits_take_their_part_out_of_the_hold() {
        let hold = Some(Hold { is_strict: true, is_auto_allow_off: true, is_required: true, ..Hold::default() });
        assert_eq!(after_edit(hold, Some(false), None, None), None);
        let relaxed = after_edit(hold, Some(true), Some(true), Some(true)).unwrap();
        assert!(!relaxed.is_strict && !relaxed.is_auto_allow_off && relaxed.is_required);
        assert_eq!(after_edit(hold, None, Some(false), Some(false)), hold);
        assert_eq!(after_edit(None, Some(true), None, None), None);
    }

    #[test]
    fn a_relaunch_carries_the_hold_in_its_environment() {
        let hold = Hold { is_strict: true, is_auto_allow_off: true, ..Hold::default() };
        assert_eq!(encode(&hold), "on,isStrict,isAutoAllowOff");
        assert_eq!(parse(&encode(&hold)), hold);
        assert_eq!(encode(&Hold::default()), "on");
        assert_eq!(parse("on"), Hold::default());
    }

    #[test]
    fn the_note_names_sandbox_only_where_the_person_can_change_it() {
        assert_eq!(note_text(true, false), KEPT_ON);
        assert_eq!(note_text(false, true), format!("{KEPT_ON} A new session started here will not have it."));
        assert!(note_text(false, false).ends_with(" To turn it off, the person using this session can run /sandbox, which saves that choice for this repository."));
    }

    #[test]
    fn a_folder_whose_settings_turn_the_sandbox_on_gets_no_note() {
        let dir = std::env::temp_dir().join(format!("root-move-hold-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(dir.join(".claude")).unwrap();
        assert!(!folder_turns_it_on(&dir));
        std::fs::write(dir.join(".claude/settings.local.json"), r#"{"sandbox":{"enabled":true}}"#).unwrap();
        assert!(folder_turns_it_on(&dir));
        std::fs::write(dir.join(".claude/settings.local.json"), "{not json").unwrap();
        assert!(folder_turns_it_on(&dir), "unreadable settings count as turning it on");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_worktree_launch_that_resumes_a_session_is_told_by_its_flags() {
        let args = |words: &[&str]| words.iter().map(|word| word.to_string()).collect::<Vec<_>>();
        for resuming in [&["--resume"][..], &["--continue"], &["--from-pr=12"], &["--teleport"], &["-c"], &["-r"], &["-dc"], &["--model", "haiku", "-r", "abc"]] {
            assert!(launch_resumes(&args(resuming)), "{resuming:?}");
        }
        for fresh in [&["--resumed"][..], &["--model", "haiku"], &["-p"], &["--print"], &["-C"], &["-1c"]] {
            assert!(!launch_resumes(&args(fresh)), "{fresh:?}");
        }
    }
}
