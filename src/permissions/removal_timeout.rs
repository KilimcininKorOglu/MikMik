use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use serde_json::{json, Value};

use super::{Denial, Mode, PermissionPolicy};
use crate::bash_ast::perm::{self, Perm, Reason, B};

const FEATURE: &str = "tengu_splendid_horizon";

const REFUSED_BY_CHECK: &str = "Permission for this command was denied by a built-in Claude Code safety check";

const UNFOLLOWED_DIRECTORY: &str =
    "Claude Code can't follow the directory changes in this command, so it can't tell what that would remove";

static UNANSWERED: AtomicU32 = AtomicU32::new(0);

pub(crate) fn note_unanswered() {
    UNANSWERED.fetch_add(1, Ordering::SeqCst);
}

pub(crate) fn note_answered() {
    UNANSWERED.store(0, Ordering::SeqCst);
}

struct Config {
    enabled: bool,
    show_dialog: bool,
    deny_on_host_card: bool,
    timeout: Duration,
    max_dialog_timeouts: u32,
}

fn config() -> Config {
    let value = crate::config::growthbook_feature(FEATURE).unwrap_or(Value::Null);
    let served = crate::config::growthbook_payload(FEATURE).unwrap_or(Value::Null);
    let timeout_ms = value
        .get("timeoutMs")
        .and_then(Value::as_f64)
        .filter(|ms| (5_000.0..=3_600_000.0).contains(ms))
        .unwrap_or(120_000.0);
    let max_dialog_timeouts = value
        .get("maxDialogTimeouts")
        .and_then(Value::as_f64)
        .filter(|count| count.fract() == 0.0 && (0.0..=100.0).contains(count))
        .map_or(3, |count| count as u32);
    Config {
        // Only a fetched payload may switch the timeout off; the disk copy may not.
        enabled: !crate::env_registry::env_bool("CLAUDE_CODE_DISABLE_DANGEROUS_RM_TIMEOUT")
            && served.get("enabled").and_then(Value::as_bool).unwrap_or(true),
        show_dialog: value.get("showDialog").and_then(Value::as_bool).unwrap_or(true),
        deny_on_host_card: value.get("denyOnHostCard").and_then(Value::as_bool).unwrap_or(true),
        timeout: Duration::from_secs_f64(timeout_ms / 1000.0),
        max_dialog_timeouts,
    }
}

fn removal_risk(reason: &str, rule: &str) -> Option<&'static str> {
    if reason.ends_with(UNFOLLOWED_DIRECTORY) {
        return Some("unknown_target");
    }
    Some(match rule {
        "root" | "home" | "tmp" | "other_critical_path" | "mounted_drive_path" | "backslash_only" => "top_folder",
        "working_directory" => "working_folder",
        "variable_path" | "variable_path_set_in_command" | "var_root_child" | "placeholder_root_child" | "derived_var" => {
            "variable_target"
        }
        "wholeSubstitution" => "command_output",
        "relative_glob_after_cd" | "multi_level_glob" | "unresolvable_target" | "windows_unplaceable_path" => "unknown_target",
        "tooManySubstitutions" | "nestedSpansOverrun" | "unparsed_line" => "unread_command",
        _ => return None,
    })
}

fn refusal_message(flagged: &str, unanswered: Option<u32>) -> String {
    let skipped = unanswered.map_or(String::new(), |count| {
        format!("The prompt for such removals has already gone unanswered {count} times in this session, so it was not shown again. ")
    });
    format!(
        "{REFUSED_BY_CHECK}, not by the user. The check stops removals that can delete far more than intended: a system, home or \
         workspace directory, or a target it cannot resolve, such as a shell variable that, if unset or empty, turns this into \
         `rm -rf /` or `rm -rf /*`. Only a person may approve such a removal, and no person did (the permission prompt timed out, \
         or none was shown). {skipped}The command was NOT run; do not claim it succeeded. Do not work around the check by \
         splitting, scripting, or re-issuing the removal through another tool or shell: the check exists because a removal like \
         this can destroy the user's data, and getting past it would not make it safe. If the text below suggests a safe rewrite, \
         run that instead; it goes through the same check. Otherwise finish the rest of the task without this removal, tell the \
         user what you wanted to delete and why, and leave the removal to them. What was flagged: {flagged}"
    )
}

#[derive(Clone, Debug)]
pub(crate) struct Refusal {
    pub denial: Denial,
    pub remedy: Option<Value>,
}

#[derive(Clone, Debug)]
pub(crate) enum Timed {
    Now(Refusal),
    After(Duration, Refusal),
}

impl Timed {
    pub(crate) fn unprompted(self) -> Refusal {
        match self {
            Timed::Now(refusal) | Timed::After(_, refusal) => refusal,
        }
    }
}

fn flagged_message<'a>(checked: &'a Perm, flagged: &Reason) -> &'a str {
    if let Some(Reason::Sub { reasons, .. }) = &checked.reason {
        let part = reasons.iter().find(|(_, part)| part.b == B::Ask && part.reason.as_ref().is_some_and(|reason| std::ptr::eq(reason, flagged)));
        if let Some((_, part)) = part {
            return &part.message;
        }
    }
    &checked.message
}

impl PermissionPolicy {
    pub(crate) fn removal_timeout(&self, tool: &str, input: &Value) -> Option<Timed> {
        self.timed_removal(tool, input, false)
    }

    pub(crate) fn removal_on_host_card(&self, tool: &str, input: &Value) -> Option<Refusal> {
        self.timed_removal(tool, input, true).map(Timed::unprompted)
    }

    pub(crate) fn auto_mode_in_force(&self) -> bool {
        self.mode == Mode::Auto || (self.mode == Mode::Plan && !self.bypass_available && self.classifier_judges())
    }

    fn timed_removal(&self, tool: &str, input: &Value, host_card: bool) -> Option<Timed> {
        let bypass = self.mode == Mode::BypassPermissions;
        let auto = self.auto_mode_in_force();
        if tool != "Bash" || !(bypass || auto) {
            return None;
        }
        if self.ask.iter().any(|rule| rule.matches("Bash", input)) {
            return None;
        }
        let checked = self.flow_perm(input.get("command")?.as_str()?);
        if checked.b != B::Ask {
            return None;
        }
        let flagged = perm::wi(&checked.reason, &|reason| {
            matches!(reason, Reason::Safety { breaker: Some(breaker), .. } if breaker == "dangerousRemoval")
        })?;
        let Reason::Safety { reason, removal_rule, .. } = flagged else { return None };
        let config = config();
        if !config.enabled || (host_card && bypass && !config.deny_on_host_card) {
            return None;
        }
        let message = flagged_message(&checked, flagged);
        let remedy = removal_rule
            .and_then(|rule| removal_risk(reason, rule))
            .map(|risk| json!({"kind": "removal_refused", "removal_risk": risk}));
        let refusal = |unanswered: Option<u32>| Refusal {
            denial: Denial {
                message: refusal_message(message, unanswered),
                code: "bashMiss:no-rule-match",
                kind: "user-rejected",
                reason_type: Some("safetyCheck"),
                reason: Some(reason.clone()),
                transcript_reason_type: None,
                stream_reason_type: None,
                hook_source: None,
            },
            remedy: remedy.clone(),
        };
        if host_card || !config.show_dialog {
            return Some(Timed::Now(refusal(None)));
        }
        let unanswered = UNANSWERED.load(Ordering::SeqCst);
        if config.max_dialog_timeouts > 0 && unanswered >= config.max_dialog_timeouts {
            return Some(Timed::Now(refusal(Some(unanswered))));
        }
        Some(Timed::After(config.timeout, refusal(None)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn policy(mode: Mode, ask: &[String]) -> PermissionPolicy {
        PermissionPolicy::new(mode, &[], &[], ask, PathBuf::from("/fixture/project"), vec![], true)
    }

    #[test]
    fn bypass_mode_times_a_dangerous_removal_and_stops_asking_once_prompts_go_unanswered() {
        let removal = json!({"command": "rm -rf /"});
        assert!(policy(Mode::Default, &[]).removal_timeout("Bash", &removal).is_none());
        assert!(policy(Mode::BypassPermissions, &["Bash".into()]).removal_timeout("Bash", &removal).is_none());
        let bypass = policy(Mode::BypassPermissions, &[]);
        assert!(bypass.removal_timeout("Bash", &json!({"command": "rm -rf build"})).is_none());

        note_answered();
        let Some(Timed::After(after, refusal)) = bypass.removal_timeout("Bash", &removal) else {
            panic!("the removal is asked about with a deadline")
        };
        assert_eq!(after, Duration::from_secs(120));
        assert!(refusal.denial.message.starts_with(&format!("{REFUSED_BY_CHECK}, not by the user. ")));
        assert!(!refusal.denial.message.contains("gone unanswered"));
        assert!(refusal.denial.message.contains(" What was flagged: Dangerous rm operation detected"));
        assert_eq!(refusal.remedy, Some(json!({"kind": "removal_refused", "removal_risk": "top_folder"})));
        let Some(Timed::After(after, refusal)) = policy(Mode::Auto, &[]).removal_timeout("Bash", &removal) else {
            panic!("auto mode asks about the removal with a deadline")
        };
        assert_eq!(after, Duration::from_secs(120));
        assert!(refusal.denial.message.contains("If the text below suggests a safe rewrite, run that instead"));
        assert!(policy(Mode::Auto, &["Bash".into()]).removal_timeout("Bash", &removal).is_none());
        assert!(policy(Mode::AcceptEdits, &[]).removal_timeout("Bash", &removal).is_none());

        for _ in 0..3 {
            note_unanswered();
        }
        let Some(Timed::Now(refusal)) = bypass.removal_timeout("Bash", &removal) else {
            panic!("the fourth prompt is not shown")
        };
        assert!(refusal.denial.message.contains("has already gone unanswered 3 times in this session, so it was not shown again. The command was NOT run"));
        let carded = bypass.removal_on_host_card("Bash", &removal).expect("a host card refuses the removal");
        assert!(!carded.denial.message.contains("gone unanswered"));
        assert!(bypass.removal_on_host_card("Bash", &json!({"command": "rm -rf build"})).is_none());
        note_answered();
    }

    #[test]
    fn auto_mode_asks_about_a_dangerous_removal_instead_of_classifying_it() {
        use crate::permissions::Verdict;
        let removal = json!({"command": "rm -rf /"});
        assert!(matches!(policy(Mode::Auto, &[]).judge("Bash", &removal), Verdict::Ask));
        let unattended = PermissionPolicy::new(Mode::Auto, &[], &[], &[], PathBuf::from("/fixture/project"), vec![], false);
        let Verdict::Deny(denial) = unattended.judge("Bash", &removal) else {
            panic!("an unattended auto session refuses the removal")
        };
        assert!(denial.message.starts_with(&format!("{REFUSED_BY_CHECK}, not by the user. ")));
        assert!(denial.message.contains("If the text below suggests a safe rewrite, run that instead"));
        assert!(!denial.message.contains("gone unanswered"));
        assert!(policy(Mode::Auto, &["Bash".into()]).removal_on_host_card("Bash", &removal).is_none());
    }
}
