use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use tokio::task::JoinHandle;

use super::markdown::Theme;
use super::twins::{available, failing, out_of_band, persisted_off, quoted};
use crate::mcp::UiServer;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Action {
    Reconnect(String),
    ReconnectAll,
    Toggle { enable: bool, target: String },
}

pub(super) fn parse(args: &str) -> Option<Action> {
    let text = args.trim();
    let split = text.find(char::is_whitespace).unwrap_or(text.len());
    let (action, rest) = text.split_at(split);
    let target = rest.trim_start();
    // `.` stops at a line break, so the pattern fails on a multi-line target.
    if target.is_empty() || target.contains(['\n', '\r', '\u{2028}', '\u{2029}']) {
        return None;
    }
    match action {
        "reconnect" if target == "all" => Some(Action::ReconnectAll),
        "reconnect" => Some(Action::Reconnect(target.to_string())),
        "enable" | "disable" => Some(Action::Toggle { enable: action == "enable", target: target.to_string() }),
        _ => None,
    }
}

pub(super) struct Running {
    pub dialog: Option<Dialog>,
    pub task: JoinHandle<String>,
}

pub(super) struct Dialog {
    title: String,
    subtitle: String,
    subject: String,
}

impl Dialog {
    pub fn lines(&self, theme: &Theme) -> Vec<Line<'static>> {
        let bold = Style::default().add_modifier(Modifier::BOLD);
        vec![
            Line::from(vec![Span::raw("  "), Span::styled(self.title.clone(), bold)]),
            Line::from(vec![Span::raw("  "), Span::styled(self.subtitle.clone(), theme.dim_style())]),
            Line::default(),
            Line::from(vec![
                Span::raw("  "),
                Span::styled(super::mcp_panel::spinner_frame(), Style::default().fg(theme.text)),
                Span::raw(" "),
                Span::raw(format!("Reconnecting {}\u{2026}", self.subject)),
            ]),
        ]
    }
}

fn servers() -> Vec<UiServer> {
    crate::mcp::ui_servers().into_iter().filter(|server| server.name != crate::mcp::IDE_SERVER).collect()
}

fn servers_word(count: usize) -> &'static str {
    if count == 1 { "server" } else { "servers" }
}

fn with_note(line: String, note: Option<String>) -> String {
    match note {
        Some(note) => format!("{line}. {note}"),
        None => line,
    }
}

pub(super) fn start(action: Action) -> Running {
    match action {
        Action::Reconnect(name) => Running {
            dialog: Some(Dialog { title: super::mcp_panel::display(&name), subtitle: "MCP server".into(), subject: quoted(&name) }),
            task: tokio::spawn(async move { reconnect_one(&name).await }),
        },
        Action::ReconnectAll => {
            let all = servers();
            let chosen: Vec<&UiServer> = all.iter().collect();
            let targets: Vec<String> = targets(&chosen, persisted_off);
            let note = out_of_band(&chosen, true);
            let count = targets.len();
            Running {
                dialog: (count > 0).then(|| Dialog {
                    title: "MCP servers".into(),
                    subtitle: format!("{count} {}", servers_word(count)),
                    subject: format!("{count} MCP {}", servers_word(count)),
                }),
                task: tokio::spawn(async move { reconnect_all(targets, note).await }),
            }
        }
        Action::Toggle { enable, target } => Running { dialog: None, task: tokio::spawn(async move { toggle(enable, &target).await }) },
    }
}

fn targets(chosen: &[&UiServer], off: impl Fn(&str) -> bool) -> Vec<String> {
    chosen.iter().filter(|server| failing(server) && !off(&server.name)).map(|server| server.name.clone()).collect()
}

async fn reconnect(name: &str, enable: bool) -> Result<String, String> {
    let outcome = if enable { crate::mcp::enable_server(name).await } else { crate::mcp::reconnect_server(name).await };
    let status = crate::mcp::status_of(name).unwrap_or_default();
    match outcome {
        Ok(()) => Ok(status),
        Err(_) if matches!(status.as_str(), "failed" | "needs-auth") => Ok(status),
        Err(error) => Err(error),
    }
}

async fn reconnect_one(name: &str) -> String {
    let shown = quoted(name);
    let Some(server) = servers().into_iter().find(|server| server.name == name) else {
        return format!("MCP server \"{shown}\" not found");
    };
    if server.status == "disabled" {
        return format!("\"{shown}\" is disabled \u{2014} enable it in /mcp first");
    }
    match reconnect(name, false).await {
        Ok(status) => reconnect_line(&shown, &status),
        Err(error) => format!("Error: {}", crate::mcp_oauth::sanitize_text(&error, 200)),
    }
}

fn reconnect_line(shown: &str, status: &str) -> String {
    match status {
        "connected" => format!("Reconnected to {shown}"),
        "needs-auth" => format!("{shown} needs sign-in. Use /mcp to sign in."),
        _ => format!("Couldn't reconnect to {shown}"),
    }
}

async fn reconnect_all(targets: Vec<String>, note: Option<String>) -> String {
    if targets.is_empty() {
        return with_note("No MCP servers need reconnecting".into(), note);
    }
    let outcomes = futures_util::future::join_all(targets.iter().map(|name| reconnect(name, false))).await;
    let connected = outcomes.iter().filter(|outcome| outcome.as_deref() == Ok("connected")).count();
    with_note(reconnect_all_line(connected, targets.len()), note)
}

fn reconnect_all_line(connected: usize, total: usize) -> String {
    let line = format!("Reconnected {connected} of {total} MCP {}", servers_word(total));
    let left = total - connected;
    if left == 0 { line } else { format!("{line} ({left} still not connected \u{b7} run /mcp to check)") }
}

async fn toggle(enable: bool, target: &str) -> String {
    let all = target == "all";
    let listed = servers();
    let chosen: Vec<&UiServer> = listed.iter().filter(|server| all || server.name == target).collect();
    let state = if enable { "on" } else { "off" };
    let changing: Vec<&UiServer> = chosen.iter().copied().filter(|server| enable == (server.status == "disabled")).collect();
    let note = if all { out_of_band(&chosen, enable) } else { None };
    let shown = quoted(target);
    if changing.is_empty() {
        if all {
            return note.unwrap_or_else(|| format!("All MCP servers are already {state}"));
        }
        if chosen.is_empty() {
            return format!("MCP server \"{shown}\" not found");
        }
        let off = persisted_off(target);
        if enable && off {
            return if chosen.iter().any(|server| available(server)) {
                format!("\"{shown}\" is still available in this session, but another session disabled it \u{2014} it keeps working here and won't reconnect after the next launch. Disable and re-enable it in /mcp to persist the re-enable.")
            } else {
                format!("\"{shown}\" was disabled in another session \u{2014} disable and re-enable it in /mcp, or restart, to reconnect")
            };
        }
        if !enable && !off {
            let long = format!("\"{target}\" was re-enabled in another session, so this disable didn't persist \u{2014} /mcp enable {target} then /mcp disable {target} makes it stick. Left alone, it connects on the next launch.");
            return if super::twins::typable(target) && long.chars().count() <= 1024 {
                long
            } else {
                format!("\"{shown}\" was re-enabled in another session, so this disable didn't persist. Left alone, it connects on the next launch.")
            };
        }
        return format!("MCP server \"{shown}\" is already {state}");
    }
    let action = if enable { "enable" } else { "disable" };
    let mut done = 0;
    let mut failure = None;
    for server in &changing {
        let outcome = if enable {
            reconnect(&server.name, true).await.map(drop)
        } else {
            crate::mcp::disable_server(&server.name).await;
            Ok(())
        };
        match outcome {
            Ok(()) => done += 1,
            Err(error) => failure = Some(error),
        }
    }
    if !all {
        return match failure {
            None => format!("Turned {state} MCP server \"{shown}\""),
            Some(error) => format!("Couldn't {action} MCP server \"{shown}\": {}", crate::mcp_oauth::sanitize_text(&error, 200)),
        };
    }
    toggle_all_line(enable, done, changing.len(), note)
}

fn toggle_all_line(enable: bool, done: usize, total: usize, note: Option<String>) -> String {
    let mut line = format!("{} {done} MCP {}", if enable { "Turned on" } else { "Turned off" }, servers_word(done));
    if total > done {
        line.push_str(&format!(" ({} couldn't be changed \u{b7} run /mcp to check)", total - done));
    }
    with_note(line, note)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(name: &str, status: &str) -> UiServer {
        UiServer { name: name.into(), source: "local".into(), status: status.into(), fetch_failed: false }
    }

    #[test]
    fn the_arguments_pick_the_action_or_leave_the_panel() {
        assert_eq!(parse("reconnect github"), Some(Action::Reconnect("github".into())));
        assert_eq!(parse("  reconnect   my box "), Some(Action::Reconnect("my box".into())));
        assert_eq!(parse("reconnect all"), Some(Action::ReconnectAll));
        assert_eq!(parse("enable all"), Some(Action::Toggle { enable: true, target: "all".into() }));
        assert_eq!(parse("disable x"), Some(Action::Toggle { enable: false, target: "x".into() }));
        for panel in ["", "reconnect", "enable ", "Reconnect github", "no-redirect x", "status", "reconnect a\nb"] {
            assert_eq!(parse(panel), None, "{panel:?}");
        }
    }

    #[test]
    fn reconnect_all_retries_failing_servers_this_project_keeps_on() {
        let listed = [server("up", "connected"), server("down", "failed"), server("auth", "needs-auth"), server("off", "disabled"), server("gone", "failed")];
        let chosen: Vec<&UiServer> = listed.iter().collect();
        assert_eq!(targets(&chosen, |name| name == "gone"), ["down", "auth"]);
        assert_eq!(reconnect_all_line(2, 2), "Reconnected 2 of 2 MCP servers");
        assert_eq!(reconnect_all_line(0, 1), "Reconnected 0 of 1 MCP server (1 still not connected \u{b7} run /mcp to check)");
        assert_eq!(with_note("No MCP servers need reconnecting".into(), None), "No MCP servers need reconnecting");
    }

    #[test]
    fn reconnect_lines_name_the_state_left() {
        assert_eq!(reconnect_line("gh", "connected"), "Reconnected to gh");
        assert_eq!(reconnect_line("gh", "needs-auth"), "gh needs sign-in. Use /mcp to sign in.");
        assert_eq!(reconnect_line("gh", "failed"), "Couldn't reconnect to gh");
    }

    #[test]
    fn switching_every_server_counts_the_changes_and_adds_the_note() {
        assert_eq!(toggle_all_line(true, 2, 2, None), "Turned on 2 MCP servers");
        assert_eq!(
            toggle_all_line(false, 1, 3, Some("note.".into())),
            "Turned off 1 MCP server (2 couldn't be changed \u{b7} run /mcp to check). note."
        );
    }

    #[test]
    fn the_out_of_band_note_counts_each_kind_once() {
        let listed = [server("a", "connected"), server("b", "failed"), server("c", "disabled"), server("d", "disabled")];
        let chosen: Vec<&UiServer> = listed.iter().collect();
        assert_eq!(
            super::super::twins::out_of_band_by(&chosen, true, |name| matches!(name, "a" | "b")).as_deref(),
            Some("1 MCP server was disabled in another session \u{2014} disable and re-enable it in /mcp, or restart, to reconnect. 1 MCP server is still available in this session but was disabled in another \u{2014} it keeps working here and won't reconnect after the next launch. Disable and re-enable it in /mcp to keep it on.")
        );
        assert_eq!(
            super::super::twins::out_of_band_by(&chosen, false, |name| name == "d").as_deref(),
            Some("1 MCP server was re-enabled in another session, so this disable didn't last \u{2014} enable then disable it in /mcp to make it stick. Left alone, it connects on the next launch. The other 1 remains disabled.")
        );
        assert_eq!(super::super::twins::out_of_band_by(&chosen, true, |_| false), None);
    }
}
