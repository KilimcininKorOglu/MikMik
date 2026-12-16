pub const NAME: &str = "Code Mode";
pub const TITLE: &str = "Code Mode (experimental)";
pub const KEY: &str = "CLAUDE_CODE_EXPERIMENTAL_CODE_MODE";

pub fn start_command(value: u8, resume: Option<&str>, step: bool) -> String {
    let rest = match resume {
        Some(arg) => format!("claude {arg}"),
        None => "claude".to_string(),
    };
    format!("{}{KEY}={value} {rest}", if step { "run " } else { "" })
}

pub fn reason(why: &str, desktop: bool, marked_by_code_tab: bool) -> String {
    match why {
        "bad_value" => format!("{KEY} must be 1 to turn it on"),
        "own_settings" => format!("it has to be turned on in ~/.claude/settings.json (in its env block) or with --settings, because managed settings or ~/.claude.json also set {KEY}"),
        "admin" => "your organization's settings don't allow it".into(),
        "admin_unread" if desktop => "Claude Code couldn't check your plan, or your organization's settings or policy (starting the session again may help)".into(),
        "admin_unread" => "Claude Code couldn't read your organization's settings or policy (starting Claude Code again may help)".into(),
        "credential_changed" => "Claude Code checked your organization's policy with a different credential than the one it now uses (starting Claude Code again will check it with this one)".into(),
        "compliance" => "it isn't offered yet to organizations under HIPAA".into(),
        "runtime" => "it needs Claude Code's native build (see code.claude.com/docs/en/setup)".into(),
        "engine" => format!("this version of Claude Code didn't pass a check that only {NAME} needs (updating Claude Code may help)"),
        "no_bash" => "for now it needs Git for Windows (Bash) on Windows".into(),
        "entrypoint" if desktop || marked_by_code_tab => "Claude Desktop didn't start this session in a way that allows it".into(),
        "entrypoint" => "for now it only works in the terminal, with claude -p, and in Agent SDK apps, and not in cloud, remote, or prewarmed sessions".into(),
        "not_passed" => format!("claude -p and Agent SDK apps get it only when {KEY} is in the env block of --settings (the SDK's settings option)"),
        "turned_off" => format!("{KEY} has an off value in the environment, in ~/.claude/settings.json, or in ~/.claude.json, which overrides --settings"),
        "unprefixed_tools" => "CLAUDE_AGENT_SDK_MCP_NO_PREFIX is set, so the app's own tools could take the names of the functions that scripts use".into(),
        "provider_moved" => "requests moved from a cloud provider to the Anthropic API after the start, so your organization's policy wasn't checked".into(),
        "unattended" => "for now it doesn't work in new background jobs or in teammates' panes".into(),
        "no_setup" => "Claude Code skipped the start-up steps that check for it (it skips them while IS_DEMO is set)".into(),
        "tools" => "this launch's tool options (--restricted, --tools, --disallowedTools or a deny rule) leave it out".into(),
        "credentials" => "for now it doesn't work with an API key helper, ANTHROPIC_AUTH_TOKEN or custom auth headers on the Anthropic API".into(),
        "provider" => "it isn't offered yet through a gateway or proxy, or with Claude for Government".into(),
        "model" => "for now it only works with Opus 5.5, Sonnet 5.5 and later models".into(),
        "gate" => "Anthropic has turned it off for now (updating Claude Code, or starting it again later, may help)".into(),
        "declined" => "you chose not to turn it on".into(),
        "next_launch" => "Claude Code has to be started again to turn it on".into(),
        "unsaved" => "Claude Code couldn't save your answer in ~/.claude.json".into(),
        _ => String::new(),
    }
}

pub fn notice(why: &str, desktop: bool, marked_by_code_tab: bool) -> String {
    match why {
        "declined" => format!("{TITLE} is off for this session, as you chose. To stop being asked, remove {KEY} from your shell or settings.json."),
        "next_launch" => format!("{TITLE} will be on after you quit and start Claude Code again the same way. This session uses the ordinary tools."),
        _ => format!("{TITLE} isn't available: {}. Starting with the ordinary tools.", reason(why, desktop, marked_by_code_tab)),
    }
}

pub fn vetoed(why: &str, desktop: bool, marked_by_code_tab: bool) -> String {
    format!("Nothing ran. {TITLE} is no longer allowed in this session: {}. Start a new session to continue.", reason(why, desktop, marked_by_code_tab))
}

pub fn signed_in_restarting() -> String {
    format!("Signed in. Restarting Claude Code to check {TITLE} for this account\u{2026}")
}

pub fn signed_in_ending(why: &str) -> String {
    format!(
        "Signed in. Claude Code has to restart to check {TITLE} for this account, and {why}, so this session is ending instead. Your sign-in is saved. To go on with this conversation, {} and choose it.",
        start_command(1, Some("--resume"), true)
    )
}

fn source_label(source: &str) -> &'static str {
    match source {
        "shell" => "the shell environment",
        "userSettings" => "user settings",
        "flagSettings" => "--settings",
        _ => "",
    }
}

pub fn status_value(state: &super::state::Settled, active: bool, desktop: bool, marked_by_code_tab: bool) -> Option<String> {
    use super::state::Settled;
    match state {
        Settled::On { source } => Some(format!(
            "{} \u{b7} {KEY} in {}",
            if active { "on (experimental)" } else { "on (experimental), but this session uses the ordinary tools" },
            source_label(source)
        )),
        Settled::Refused(why) => Some(format!("off \u{b7} {}", reason(why, desktop, marked_by_code_tab))),
        Settled::NotAsked { .. } => None,
    }
}

pub const DIALOG_TITLE: &str = TITLE;
pub fn dialog_paragraphs() -> [String; 4] {
    [
        format!("In {NAME}, Claude works by writing and running JavaScript that calls its tools, instead of calling them one at a time."),
        format!("This is an early experiment. It can behave differently from normal Claude Code, and it may change or be removed in any release. Claude in Chrome and computer use are off in {NAME}."),
        format!("A session that is resumed where {NAME} is off or unavailable moves to the ordinary tools and stays on them. Older versions of Claude Code may not be able to resume these sessions."),
        format!("Sessions start in the same permission mode as without {NAME}, which can be auto mode where it's available. In auto mode, the safety check reads each piece of JavaScript once, before it runs. It doesn't check each tool call that the code then makes, so it can't see values that the code works out as it runs."),
    ]
}
pub fn dialog_options() -> [String; 2] {
    ["No, start without it".to_string(), format!("Yes, turn on {NAME}")]
}
pub const DIALOG_FOOTER: &str = "Tell us how it goes with /feedback";
pub fn restarting(step: &str) -> String {
    match step {
        "restart_into_mode" => format!("Restarting Claude Code in {NAME}\u{2026}"),
        _ => format!("Restarting Claude Code without {NAME}\u{2026}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notices_quote_the_variable() {
        assert_eq!(
            notice("declined", false, false),
            "Code Mode (experimental) is off for this session, as you chose. To stop being asked, remove CLAUDE_CODE_EXPERIMENTAL_CODE_MODE from your shell or settings.json."
        );
        assert_eq!(
            notice("model", false, false),
            "Code Mode (experimental) isn't available: for now it only works with Opus 5.5, Sonnet 5.5 and later models. Starting with the ordinary tools."
        );
        assert_eq!(start_command(1, Some("--resume"), true), "run CLAUDE_CODE_EXPERIMENTAL_CODE_MODE=1 claude --resume");
    }

    #[test]
    fn desktop_words_two_reasons_for_itself() {
        assert!(reason("admin_unread", true, false).starts_with("Claude Code couldn't check your plan"));
        assert!(reason("admin_unread", false, false).starts_with("Claude Code couldn't read"));
        assert_eq!(reason("entrypoint", false, true), "Claude Desktop didn't start this session in a way that allows it");
    }
}
