pub mod team_onboarding;

pub fn statusline(args: &str) -> String {
    prompt(args, crate::config::safe_mode().then(crate::config::leave_safe_mode))
}

fn prompt(args: &str, safe_mode_exit: Option<&str>) -> String {
    if let Some(exit) = safe_mode_exit {
        return format!(
            "Tell the user: /statusline is unavailable in safe mode. The setup flow saves the status line to the user settings file, but safe mode only displays the managed (policy) status line, so the result would never render. To set up a status line, {exit}, then run /statusline again.\n\nDo not run the statusline-setup agent and do not edit any settings files. Simply inform the user."
        );
    }
    let wanted = args.trim();
    let wanted = if wanted.is_empty() { "Configure my statusLine from my shell PS1 configuration" } else { wanted };
    format!("Create an Agent with subagent_type \"statusline-setup\" and the prompt \"{wanted}\"")
}

pub fn statusline_allowed_tools() -> Vec<String> {
    vec!["Agent".into(), "Read(~/**)".into(), "Edit(~/.claude/settings.json)".into()]
}

#[cfg(test)]
mod tests {
    #[test]
    fn statusline_defaults_to_the_ps1_request() {
        assert_eq!(
            super::prompt("  ", None),
            "Create an Agent with subagent_type \"statusline-setup\" and the prompt \"Configure my statusLine from my shell PS1 configuration\""
        );
        assert!(super::prompt("show git branch", None).ends_with("the prompt \"show git branch\""));
    }

    #[test]
    fn statusline_refuses_in_safe_mode_without_running_the_agent() {
        let text = super::prompt("show git branch", Some("unset CLAUDE_CODE_SAFE_MODE"));
        assert!(text.starts_with("Tell the user: /statusline is unavailable in safe mode."));
        assert!(text.contains("To set up a status line, unset CLAUDE_CODE_SAFE_MODE, then run /statusline again.\n\nDo not run the statusline-setup agent"));
        assert!(!text.contains("subagent_type"));
    }
}
