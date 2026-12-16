pub const NOTICE: &str = "Auto mode ignored an approval from a skill's, command's, agent's, or plugin's hook. A hook in settings can still answer most prompts.";

/// The approval a hook gave.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Approval {
    /// A PreToolUse `permissionDecision` of `allow`.
    Decision,
    /// A PermissionRequest `decision.behavior` of `allow`.
    Request,
}

impl Approval {
    fn spelled(self) -> &'static str {
        match self {
            Approval::Decision => "permissionDecision=allow",
            Approval::Request => "PermissionRequest allow",
        }
    }
}

fn reason(tool: &str) -> String {
    format!("in auto mode, a hook from a skill, command, agent or plugin can't approve {tool} (to keep the approval, move the hook to your settings)")
}

/// The debug line for an approval set aside; `hook` names the hook as the
/// other refusals of a hook's answer do (`Hook <event> (<command>)`).
pub fn ignored_line(hook: &str, approval: Approval, tool: &str) -> String {
    format!("{hook} {} ignored: {}", approval.spelled(), reason(tool))
}

pub fn approval_stands(auto_mode: bool, external: bool, hook: &str, approval: Approval, tool: &str) -> bool {
    if !(auto_mode && external) {
        return true;
    }
    crate::skills::debug_log_line(&ignored_line(hook, approval, tool));
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_external_hook_in_auto_mode_loses_its_approval() {
        let hook = "Hook PreToolUse (./guard.sh)";
        for approval in [Approval::Decision, Approval::Request] {
            assert!(!approval_stands(true, true, hook, approval, "Bash"));
            assert!(approval_stands(true, false, hook, approval, "Bash"), "a settings hook is not excluded by origin");
            assert!(approval_stands(false, true, hook, approval, "Bash"), "outside auto mode a skill's hook still approves");
            assert!(approval_stands(false, false, hook, approval, "Bash"));
        }
    }

    #[test]
    fn the_refusal_names_the_answer_and_where_the_hook_can_go() {
        assert_eq!(
            ignored_line("Hook PermissionRequest (./ok.sh)", Approval::Request, "Write"),
            "Hook PermissionRequest (./ok.sh) PermissionRequest allow ignored: in auto mode, a hook from a skill, command, agent or plugin can't approve Write (to keep the approval, move the hook to your settings)"
        );
        assert!(ignored_line("Hook PreToolUse (./ok.sh)", Approval::Decision, "Bash").starts_with("Hook PreToolUse (./ok.sh) permissionDecision=allow ignored: "));
    }
}
