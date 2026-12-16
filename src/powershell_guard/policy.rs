use std::path::Path;

use serde_json::Value;

use super::classify::{self, Behavior, Ctx, Decision, RuleRef, Why};
use crate::bash_ast::perm;
use crate::permissions::{rule_code, Denial, Mode, PermissionPolicy, Verdict};

fn bypass_immune(why: &Option<Why>) -> bool {
    match why {
        Some(Why::Safety { breaker, also, .. }) => breaker.iter().chain(also.iter()).any(|b| perm::bypass_immune(b)),
        Some(Why::Sub(reasons)) => reasons.iter().any(|(_, d)| bypass_immune(&d.why)),
        _ => false,
    }
}

fn safety(why: &Option<Why>) -> Option<&Why> {
    match why {
        Some(w @ Why::Safety { .. }) => Some(w),
        Some(Why::Sub(reasons)) => reasons.iter().find_map(|(_, d)| safety(&d.why)),
        _ => None,
    }
}

fn person_only(why: &Option<Why>) -> bool {
    matches!(safety(why), Some(Why::Safety { approvable: false, .. }))
}

fn mode_name(mode: Mode) -> &'static str {
    match mode {
        Mode::Default | Mode::Manual => "default",
        Mode::AcceptEdits => "acceptEdits",
        Mode::Plan => "plan",
        Mode::BypassPermissions => "bypassPermissions",
        Mode::DontAsk => "dontAsk",
        Mode::Auto => "auto",
    }
}

fn refs(rules: &[crate::permissions::Rule], behavior: &'static str) -> Vec<RuleRef> {
    rules.iter().filter(|r| r.tool == classify::TOOL).filter_map(|r| r.spec.as_ref().map(|content| RuleRef { content: content.clone(), behavior, source: r.source })).collect()
}

impl PermissionPolicy {
    pub(crate) fn powershell_verdict(&self, cwd: &Path, input: &Value, can_prompt: bool) -> Verdict {
        let command = input.get("command").and_then(Value::as_str).unwrap_or_default();
        let deny: Vec<&str> = self.deny.iter().filter(|rule| rule.tool == classify::TOOL).filter_map(|rule| rule.spec.as_deref()).collect();
        let home = crate::platform::home_dir().map(|home| home.display().to_string()).unwrap_or_default();
        match super::refusal(command, &deny, &home) {
            Some(super::Refusal::Rule(spec)) => {
                if let Some(rule) = self.deny.iter().find(|rule| rule.tool == classify::TOOL && rule.spec.as_deref() == Some(spec)) {
                    return Verdict::Deny(self.deny_rule_denial(rule, classify::TOOL, input));
                }
            }
            Some(super::Refusal::ProtectedRemoval(path)) => {
                return Verdict::Deny(Denial {
                    message: super::Refusal::removal_message(&path),
                    code: "safetyCheck",
                    kind: "user-rejected",
                    reason_type: Some("safetyCheck"),
                    reason: Some(super::REMOVAL_REASON.into()),
                    transcript_reason_type: None,
                    stream_reason_type: None,
                    hook_source: None,
                });
            }
            None => {}
        }
        let decision = self.powershell_check(cwd, command);
        self.powershell_outcome(&decision, command, input, can_prompt)
    }

    fn powershell_check(&self, cwd: &Path, command: &str) -> Decision {
        self.with_flow_env(|base| {
            let env = base.with_cwd(&cwd.display().to_string());
            let ctx = Ctx {
                env: &env,
                deny: refs(&self.deny, "deny"),
                ask: refs(&self.ask, "ask"),
                allow: refs(&self.allow, "allow"),
                content_deny_rules: self.deny.iter().any(|r| r.spec.is_some() && matches!(r.tool.as_str(), "PowerShell" | "Read" | "Edit" | "Write")),
                mode: mode_name(self.mode),
                block_reads: crate::permissions::fence::Fence::current().reads,
                clamped: !self.bash_command_clamps.is_empty(),
                offer_accept_edits: matches!(self.mode, Mode::Default | Mode::Manual | Mode::Plan),
                untrusted_checkout: crate::bash_ast::untrusted_checkout::reason(cwd, &crate::platform::canonicalize(&self.root).unwrap_or_else(|_| self.root.clone())),
                bare_repo: crate::bash_ast::bare_git::hazard(cwd).map(|h| if h == crate::bash_ast::bare_git::Hazard::BareIndicators { "bare-indicators" } else { "gitdir-redirect" }),
                root: self.root.display().to_string(),
                dirs: std::iter::once(&self.root).chain(self.additional_dirs.iter()).map(|d| d.display().to_string()).collect(),
            };
            classify::check(command, &ctx, &mut Vec::new())
        })
    }

    fn powershell_outcome(&self, d: &Decision, command: &str, input: &Value, can_prompt: bool) -> Verdict {
        if d.behavior == Behavior::Deny {
            return Verdict::Deny(self.powershell_denial(d, command, input));
        }
        // A whole-tool ask rule is read before the tool's own check.
        if let Some(rule) = self.ask.iter().find(|r| r.tool == classify::TOOL && r.spec.is_none()) {
            if can_prompt {
                return Verdict::Ask;
            }
            return Verdict::Deny(Denial {
                message: format!("Claude requested permissions to use {}, but you haven't granted it yet.", classify::TOOL),
                code: rule_code(rule.source),
                kind: "user-rejected",
                reason_type: Some("rule"),
                reason: None,
                transcript_reason_type: None,
                stream_reason_type: None,
                hook_source: None,
            });
        }
        if d.behavior == Behavior::Allow {
            return Verdict::Allow(match &d.why {
                Some(Why::Rule(_)) => "rule",
                Some(Why::Mode(_)) => "mode",
                _ => "other",
            });
        }
        let immune = d.behavior == Behavior::Ask && bypass_immune(&d.why);
        let safety_ask = d.behavior == Behavior::Ask && safety(&d.why).is_some();
        if self.mode == Mode::BypassPermissions && !immune {
            return Verdict::Allow("mode");
        }
        if !safety_ask && self.allow.iter().any(|r| r.tool == classify::TOOL && r.spec.is_none()) {
            return Verdict::Allow("rule");
        }
        match self.mode {
            Mode::Auto | Mode::Plan if self.classifier_judges() && !person_only(&d.why) => Verdict::Classify,
            Mode::DontAsk => Verdict::Deny(self.dont_ask_denial(classify::TOOL)),
            _ if can_prompt => Verdict::Ask,
            _ => Verdict::Deny(self.powershell_denial(d, command, input)),
        }
    }

    fn powershell_denial(&self, d: &Decision, command: &str, input: &Value) -> Denial {
        let rule = match &d.why {
            Some(Why::Rule(r)) => Some(r),
            _ => d.matched_ask_rule.as_ref(),
        };
        if d.behavior == Behavior::Deny {
            if let Some(r) = rule.filter(|r| r.behavior == "deny" && !r.content.is_empty()) {
                if let Some(rule) = self.deny.iter().find(|x| x.tool == classify::TOOL && x.spec.as_deref() == Some(r.content.as_str())) {
                    return self.deny_rule_denial(rule, classify::TOOL, input);
                }
            }
            if let Some(r) = rule {
                return Denial { message: d.message.clone(), code: rule_code(r.source), kind: "permission-rule", reason_type: Some("rule"), reason: None, transcript_reason_type: Some("rule"), stream_reason_type: Some("rule"), hook_source: None };
            }
            let (reason_type, reason) = match &d.why {
                Some(Why::Safety { reason, .. }) => ("safetyCheck", reason.clone()),
                Some(Why::Other { reason, .. }) => ("other", reason.clone()),
                _ => ("other", d.message.clone()),
            };
            return Denial { message: d.message.clone(), code: if reason_type == "safetyCheck" { "safetyCheck" } else { "other" }, kind: "permission-rule", reason_type: Some(reason_type), reason: Some(reason), transcript_reason_type: Some(reason_type), stream_reason_type: Some(reason_type), hook_source: None };
        }
        let _ = command;
        let message = if d.message.is_empty() { "This command requires approval".to_string() } else { d.message.clone() };
        let (code, reason_type) = match (&d.why, rule) {
            (_, Some(r)) if r.behavior == "ask" => (rule_code(r.source), Some("rule")),
            (Some(Why::Other { miss: Some("git-untrusted-checkout"), .. }), _) => ("bashMiss:git-untrusted-checkout", Some("other")),
            _ if safety(&d.why).is_some() => ("safetyCheck", Some("safetyCheck")),
            _ => ("unknown", Some("other")),
        };
        Denial { message: message.clone(), code, kind: "user-rejected", reason_type, reason: Some(message), transcript_reason_type: None, stream_reason_type: None, hook_source: None }
    }
}

#[cfg(test)]
mod tests {
    use crate::permissions::{Mode, PermissionPolicy, Verdict};
    use serde_json::json;

    fn policy(mode: Mode, allow: &[&str], deny: &[&str], interactive: bool) -> PermissionPolicy {
        let strings = |rules: &[&str]| rules.iter().map(|rule| rule.to_string()).collect::<Vec<_>>();
        PermissionPolicy::new(mode, &strings(allow), &strings(deny), &[], std::env::temp_dir(), vec![], interactive)
    }

    #[test]
    fn deny_rule_segments_and_critical_removals_still_refuse() {
        let root = if cfg!(windows) { "C:\\" } else { "/" };
        for mode in [Mode::Default, Mode::BypassPermissions, Mode::AcceptEdits] {
            let p = policy(mode, &["PowerShell"], &["PowerShell(Remove-Item:*)"], true);
            match p.judge("PowerShell", &json!({"command": "Get-Date; rm -Recurse build"})) {
                Verdict::Deny(d) => assert_eq!(d.message, "Permission to use PowerShell with command Get-Date; rm -Recurse build has been denied."),
                other => panic!("{mode:?}: {other:?}"),
            }
            let p = policy(mode, &["PowerShell"], &[], true);
            match p.judge("PowerShell", &json!({"command": format!("Remove-Item -Recurse -Force {root}")})) {
                Verdict::Deny(d) => assert_eq!(d.message, format!("Remove-Item on system path '{root}' is blocked. This path is protected from removal.")),
                other => panic!("{mode:?}: {other:?}"),
            }
        }
    }

    #[test]
    fn an_unchecked_command_asks_and_is_refused_unattended() {
        let input = json!({"command": "Set-Content out.txt hi"});
        assert!(matches!(policy(Mode::Default, &[], &[], true).judge("PowerShell", &input), Verdict::Ask));
        assert!(matches!(policy(Mode::Default, &[], &[], false).judge("PowerShell", &input), Verdict::Deny(_)));
        assert!(matches!(policy(Mode::Default, &["PowerShell"], &[], false).judge("PowerShell", &input), Verdict::Allow(_)));
        assert!(matches!(policy(Mode::BypassPermissions, &[], &[], false).judge("PowerShell", &input), Verdict::Allow(_)));
        assert!(matches!(policy(Mode::DontAsk, &[], &[], false).judge("PowerShell", &input), Verdict::Deny(_)));
    }
}
