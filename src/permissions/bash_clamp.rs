use serde_json::Value;

use super::{Denial, PermissionPolicy, Rule, Verdict};
use crate::bash_ast::{analyze, readonly, rules};

pub(crate) const NO_MATCH_REASON: &str = "bashCommandClamp: no clamp rule matches this command";

#[derive(Debug, PartialEq)]
enum Miss<'g> {
    Unverifiable,
    Unmatched { span: String, group: &'g [String] },
}

fn miss<'g>(command: &str, groups: &'g [Vec<String>]) -> Option<Miss<'g>> {
    if groups.is_empty() {
        return None;
    }
    let commands = match analyze::analyze(command) {
        analyze::Outcome::Simple(simple) => simple.commands,
        analyze::Outcome::Complex(_) => return Some(Miss::Unverifiable),
    };
    let parts = readonly::le(command);
    if parts.is_empty() {
        return Some(Miss::Unverifiable);
    }
    let mut spans: Vec<String> = Vec::new();
    for span in parts.into_iter().chain(commands.into_iter().map(|cmd| cmd.text)) {
        if !spans.contains(&span) {
            spans.push(span);
        }
    }
    for group in groups {
        let allowed: Vec<String> = group
            .iter()
            .filter_map(|entry| {
                let rule = Rule::parse(entry);
                (rule.tool == "Bash").then_some(rule.spec).flatten().filter(|content| !content.is_empty())
            })
            .collect();
        for span in &spans {
            let admitted = rules::first_allow(&allowed, span, rules::Mode::Exact).is_some()
                || rules::first_allow(&allowed, span, rules::Mode::Prefix { skip_compound: false }).is_some();
            if !admitted {
                return Some(Miss::Unmatched { span: span.clone(), group });
            }
        }
    }
    None
}

fn clamp_denial(message: String) -> Denial {
    Denial {
        message,
        code: "other",
        kind: "permission-rule",
        reason_type: Some("other"),
        reason: Some(NO_MATCH_REASON.into()),
        transcript_reason_type: Some("other"),
        stream_reason_type: Some("other"),
        hook_source: None,
    }
}

fn bash_denial(command: &str, groups: &[Vec<String>]) -> Option<Denial> {
    let miss = miss(command, groups)?;
    let tail = match miss {
        Miss::Unverifiable => "the command has structure the clamp cannot verify (substitution, control flow, or an undecomposable compound) \u{2014} no clamp rule can admit it. Issue plain commands matching the clamped forms.".to_string(),
        Miss::Unmatched { span, group } => format!(
            "the span {} matches none of them. Allowed forms: {}",
            serde_json::to_string(&span).unwrap_or_default(),
            group.join(", "),
        ),
    };
    Some(clamp_denial(format!(
        "Permission to use Bash with command {} has been denied: this agent's Bash use is clamped to a fixed set of command forms (per-spawn bashCommandClamp), and {tail}",
        rules::js_trim(command),
    )))
}

fn surface_denial(surface: &str) -> Denial {
    clamp_denial(format!(
        "Permission to use {surface} has been denied: this agent carries a per-spawn bashCommandClamp, which scopes shell execution to a fixed set of Bash command forms \u{2014} this surface cannot match them. Use the clamped Bash forms instead."
    ))
}

impl PermissionPolicy {
    pub(crate) fn add_bash_command_clamp(&mut self, rules: Vec<String>) {
        self.bash_command_clamps.push(rules);
    }

    pub(super) fn clamp_verdict(&self, tool: &str, input: &Value) -> Option<Verdict> {
        let groups = &self.bash_command_clamps;
        if groups.is_empty() {
            return None;
        }
        let denial = match tool {
            "Bash" => bash_denial(input.get("command").and_then(Value::as_str).unwrap_or_default(), groups),
            "Monitor" if input.get("ws").is_some_and(|ws| !ws.is_null()) => Some(surface_denial("Monitor websocket")),
            "Monitor" => bash_denial(input.get("command").and_then(Value::as_str).unwrap_or_default(), groups),
            "PowerShell" => Some(clamp_denial(
                "Permission to use PowerShell has been denied: this agent carries a per-spawn bashCommandClamp, which scopes shell execution to a fixed set of Bash command forms \u{2014} PowerShell commands cannot match them. Use the clamped Bash forms instead.".into(),
            )),
            _ => None,
        };
        denial.map(Verdict::Deny)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permissions::Mode;
    use serde_json::json;

    #[test]
    fn a_clamped_agent_runs_only_the_clamped_bash_forms() {
        let mut policy = PermissionPolicy::new(Mode::BypassPermissions, &[], &[], &[], std::env::temp_dir(), vec![], false);
        policy.add_bash_command_clamp(vec!["Bash(git status)".into(), "Bash(npm test:*)".into()]);
        let judge = |command: &str| policy.judge("Bash", &json!({ "command": command }));
        assert!(matches!(judge("git status"), Verdict::Allow(_)));
        assert!(matches!(judge("npm test -- --watch && git status"), Verdict::Allow(_)));
        match judge("git status && rm -rf build") {
            Verdict::Deny(denial) => {
                assert_eq!(
                    denial.message,
                    "Permission to use Bash with command git status && rm -rf build has been denied: this agent's Bash use is clamped to a fixed set of command forms (per-spawn bashCommandClamp), and the span \"rm -rf build\" matches none of them. Allowed forms: Bash(git status), Bash(npm test:*)",
                );
                assert_eq!(denial.reason.as_deref(), Some(NO_MATCH_REASON));
            }
            _ => panic!("an unclamped part must be refused"),
        }
        assert!(matches!(judge("git status $(whoami)"), Verdict::Deny(_)));
        assert!(matches!(policy.judge("PowerShell", &json!({ "command": "Get-ChildItem" })), Verdict::Deny(_)));
        match policy.judge("Monitor", &json!({ "ws": { "url": "wss://example.com" } })) {
            Verdict::Deny(denial) => assert!(denial.message.starts_with("Permission to use Monitor websocket has been denied")),
            _ => panic!("a clamped agent's WebSocket monitor must be refused"),
        }
    }
}
