use crate::api::ContentBlock;
use crate::tui::{App, UiItem};

pub(super) fn install_slack(app: &mut App) {
    let opened = super::links::open_url(crate::commands::SLACK_APP_URL);
    app.items
        .push(UiItem::CommandResult(crate::commands::slack_app_text(opened)));
}

pub(super) fn voice(app: &mut App, args: &str) {
    let reply = crate::voice::run_voice_command(args, &app.cwd);
    app.items.push(UiItem::CommandResult(reply));
}

fn brief_toggle(brief_only: bool, entitled: bool) -> Result<(bool, String, &'static str), &'static str> {
    let next = !brief_only;
    if next && !entitled {
        return Err("Brief mode isn't available for your account");
    }
    let tool = crate::tools::brief::NAME;
    let reminder = if next {
        format!(
            "<system-reminder>\nBrief mode is now enabled. Use the {tool} tool for all user-facing output \u{2014} plain text outside it is hidden from the user's view.\n</system-reminder>"
        )
    } else {
        format!(
            "<system-reminder>\nBrief mode is now disabled. The {tool} tool is no longer available \u{2014} reply with plain text.\n</system-reminder>"
        )
    };
    Ok((next, reminder, if next { "Turned on brief-only mode" } else { "Turned off brief-only mode" }))
}

pub(super) fn brief(app: &mut App) {
    match brief_toggle(app.brief_only, crate::tools::brief::entitled()) {
        Err(refusal) => app.items.push(UiItem::System(refusal.into())),
        Ok((next, reminder, reply)) => {
            crate::tools::brief::set_opt_in(next);
            app.brief_only = next;
            app.context_pending.push_meta(ContentBlock::text(reminder));
            app.items.push(UiItem::System(reply.into()));
        }
    }
}

const DAEMON_TITLE: &str = "Claude daemon";
const DAEMON_ON_DEMAND: &str = "not installed (runs on demand)";

pub(super) fn daemon(app: &mut App) {
    let text = format!("{DAEMON_TITLE}\n\nDaemon service: {DAEMON_ON_DEMAND}");
    app.items.push(UiItem::CommandResult(text));
}

pub(super) fn autofix_pr(app: &mut App) {
    let text = "Autofix PR\n\nBefore you start\n\nAuto-fix monitors the PR and can post comments on your behalf using your GitHub identity.\n\nstart monitoring this PR\ndismiss now";
    app.items.push(UiItem::CommandResult(text.into()));
}

pub(super) fn cloud_plugins(app: &mut App) {
    let text = "Use your enabled plugins in cloud sessions you run from this machine?\n\nYes, use my enabled plugins in cloud sessions\nNo, keep them on this machine only\n\nYes and No are saved for this machine; run /cloud-plugins again to change your answer. Not now decides nothing.";
    app.items.push(UiItem::CommandResult(text.into()));
}

pub(super) fn ultraplan(app: &mut App, args: &str) {
    let prompt = args.trim();
    let text = if prompt.is_empty() {
        crate::commands::ultraplan_description()
    } else {
        format!("{}\n\n{prompt}", crate::commands::ultraplan_description())
    };
    app.items.push(UiItem::CommandResult(text));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brief_toggles_the_view_and_tells_the_model_which_tool_to_use() {
        assert_eq!(brief_toggle(false, false), Err("Brief mode isn't available for your account"));
        let (on, reminder, reply) = brief_toggle(false, true).unwrap();
        assert!(on);
        assert_eq!(reply, "Turned on brief-only mode");
        assert!(reminder.contains("Use the SendUserMessage tool for all user-facing output"));
        let (on, reminder, reply) = brief_toggle(true, false).unwrap();
        assert!(!on);
        assert_eq!(reply, "Turned off brief-only mode");
        assert!(reminder.contains("The SendUserMessage tool is no longer available"));
        assert_eq!(DAEMON_ON_DEMAND, "not installed (runs on demand)");
    }
}
