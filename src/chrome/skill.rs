use super::permission::PREFIX;
use super::SERVER_NAME;

pub const NAME: &str = "claude-in-chrome";

pub const DESCRIPTION: &str = "Automates your Chrome browser to interact with web pages - clicking elements, filling forms, capturing screenshots, reading console logs, and navigating sites. Opens pages in new tabs within your existing Chrome session. Requires site-level permissions before executing (configured in the extension). - When the user wants to interact with web pages, automate browser tasks, capture screenshots, read console logs, or perform any browser-based actions. Always invoke BEFORE attempting to use any mcp__claude-in-chrome__* tools.";

const OUTSIDE_CONTEXT: &str = "Claude in Chrome browser tools are enabled for this session, but they are not part of this agent context (its tool set was fixed before the browser connection completed, or its agent type does not include them). Do not attempt mcp__claude-in-chrome__* tool calls here \u{2014} complete the task with the tools this context does have, or report back so the main conversation can drive the browser.";
const CONNECTION_DEAD: &str = "Claude in Chrome is enabled for this session, but the browser connection is not working (it failed or was disabled), so mcp__claude-in-chrome__* tools are not available. Do not attempt them. Continue the task without browser tools (WebFetch and WebSearch cover read-only web content), or ask the user to perform browser steps manually. The user can restart the connection with /chrome (Reconnect extension), or turn Claude in Chrome back on in /mcp if it was turned off there.";
const TOOLS_UNAVAILABLE: &str = "The mcp__claude-in-chrome__* tools, which this skill's guidance is written for, are not available right now, so do not call or load them, even if you still see their definitions. That applies to those tools only. Continue the task with the tools you do have.";
const DEVICE_PREFIX: &str = "mcp__claude-device__chrome_";

pub fn enabled() -> bool {
    !super::blocked_by_enterprise_config() && !super::env_truthy("CLAUDE_CODE_DISABLE_CFC_PROMPT") && super::wired()
}

pub fn prompt(args: &str, subagent: bool) -> String {
    let mut text = body(subagent);
    if !args.is_empty() {
        text.push_str(&format!("\n\n## Task\n\n{args}"));
    }
    text
}

fn body(subagent: bool) -> String {
    let tools: Vec<String> = crate::mcp::search_entries().into_iter().map(|(name, _, _)| name).collect();
    if tools.iter().any(|name| name.starts_with(PREFIX)) {
        return super::system_prompt();
    }
    if subagent {
        return OUTSIDE_CONTEXT.into();
    }
    let status = crate::mcp::status_of(SERVER_NAME);
    if tools.iter().any(|name| name.starts_with(DEVICE_PREFIX)) && status.as_deref() != Some("pending") {
        super::debug(&format!("[Claude in Chrome] Skill invoked with {DEVICE_PREFIX}* tools in the tool pool but no {PREFIX}* tools; telling the model only that the latter are unavailable"));
        return TOOLS_UNAVAILABLE.into();
    }
    if matches!(status.as_deref(), Some("failed" | "disabled" | "needs-auth")) {
        super::debug("[Claude in Chrome] Skill invoked while the chrome MCP client is in a dead state; steering away from browser tools");
        return CONNECTION_DEAD.into();
    }
    super::system_prompt()
}
