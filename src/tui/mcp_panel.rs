use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Color, Style};
use serde_json::Value;

use super::markdown::{ContextPalette, Theme};
use super::option_list::{self, Item, Row};
use crate::mcp::ServerToolDetail;

const DROPPED_LISTED: i64 = 3;
const ISSUE_LABEL: usize = 8;
const TABLE_MIN: usize = 12;

fn truncate_middle(text: &str, width: usize) -> String {
    use unicode_width::UnicodeWidthStr;
    if text.width() <= width || width == 0 {
        return text.to_string();
    }
    let half = width / 2;
    let take = |from_end: bool, columns: usize| -> String {
        let mut graphemes: Vec<&str> = bun_width::graphemes::graphemes(text).collect();
        if from_end {
            graphemes.reverse();
        }
        let (mut used, mut out) = (0, Vec::new());
        for grapheme in graphemes {
            let w = bun_width::width(grapheme);
            if used + w > columns {
                break;
            }
            used += w;
            out.push(grapheme);
        }
        if from_end {
            out.reverse();
        }
        out.concat()
    };
    format!("{}\u{2026}{}", take(false, half), take(true, width - half - 1))
}

pub(super) fn dropped_lines(
    dropped: &[(String, String)],
    width: usize,
    rows: i64,
    bold: Style,
    dim: Style,
) -> Vec<ratatui::text::Line<'static>> {
    use ratatui::text::{Line, Span};
    if dropped.is_empty() {
        return Vec::new();
    }
    let count = dropped.len();
    let noun = if count == 1 { "tool" } else { "tools" };
    let cause = if count == 1 { "its input schema" } else { "their input schemas" };
    let message = format!("Claude wasn't given {count} {noun} because the Anthropic API would reject {cause}. Once the server is fixed, choose Reconnect.");
    // The lines the message takes, and the one below it; none fit when the table is too narrow.
    let needed: Option<i64> = (width >= ISSUE_LABEL + TABLE_MIN)
        .then(|| misc_panels_wrap(&message, width - ISSUE_LABEL).len() as i64 + 1);
    let mut out = Vec::new();
    let compact = needed.is_none_or(|needed| rows < needed);
    if compact {
        let text = format!("Issue:  {count} {noun} not given to Claude because of {cause}");
        let shown = option_list::truncate(&text, width);
        let (label, rest) = if shown.starts_with("Issue:") { shown.split_at(6) } else { (shown.as_str(), "") };
        out.push(Line::from(vec![Span::raw("  "), Span::styled(label.to_string(), bold), Span::styled(rest.to_string(), dim)]));
        return out;
    }
    let needed = needed.unwrap_or(i64::MAX);
    for (index, row) in misc_panels_wrap(&message, width - ISSUE_LABEL).into_iter().enumerate() {
        out.push(Line::from(if index == 0 {
            vec![Span::raw("  "), Span::styled("Issue:", bold), Span::raw("  "), Span::styled(row, dim)]
        } else {
            vec![Span::raw(" ".repeat(10)), Span::styled(row, dim)]
        }));
    }
    let room = DROPPED_LISTED.min(rows - needed);
    let listed: &[(String, String)] = if (count as i64) <= room { dropped } else { &dropped[..(room - 1).max(0) as usize] };
    for (name, reason) in listed {
        let name = display(name);
        let name = if name.is_empty() { "(unnamed tool)".to_string() } else { format!("\u{201c}{name}\u{201d}") };
        let line = format!("{name}: \u{201c}{}\u{201d}", display(reason));
        out.push(Line::from(vec![Span::raw("  "), Span::styled(truncate_middle(&line, width), dim)]));
    }
    if !listed.is_empty() && count > listed.len() {
        let rest = count - listed.len();
        out.push(Line::from(vec![Span::raw("  "), Span::styled(format!("\u{2026} +{rest} {}", if rest == 1 { "tool" } else { "tools" }), dim)]));
    }
    out
}

fn misc_panels_wrap(text: &str, width: usize) -> Vec<String> {
    super::misc_panels::wrap_ansi(text, width, false)
}

pub(super) const LIST_CHROME: usize = 6;

pub(super) fn focus_style(theme: &Theme, foreground_truecolor: bool) -> Style {
    let color = if foreground_truecolor && matches!(theme.context_palette, ContextPalette::Dark) {
        Color::Rgb(177, 185, 249)
    } else {
        theme.suggestion
    };
    Style::default().fg(color)
}

pub(super) fn annotation_style(theme: &Theme, foreground_truecolor: bool) -> Style {
    if foreground_truecolor && matches!(theme.context_palette, ContextPalette::Dark) {
        theme.dim_style().fg(Color::Rgb(153, 153, 153))
    } else {
        theme.dim_style()
    }
}

pub(super) fn foreground_truecolor(hosted: bool, color_level: u8) -> bool {
    !hosted && color_level >= 3
}

const DESCRIPTION_CAP: usize = 4096;
const DEFERRED_DESCRIPTION_CAP: usize = 16384;

fn is_js_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n'
            | '\u{b}'
            | '\u{c}'
            | '\r'
            | ' '
            | '\u{a0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200a}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202f}'
            | '\u{205f}'
            | '\u{3000}'
            | '\u{feff}'
    )
}

pub(super) fn display(text: &str) -> String {
    text.chars()
        .filter_map(|c| match c {
            '\t' => Some(' '),
            '\n' => Some('\n'),
            c if c.is_control() => None,
            c => Some(c),
        })
        .collect()
}

fn collapse(text: &str) -> String {
    text.split(is_js_space).filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" ")
}

pub(super) fn tool_title(server: &str, tool: &ServerToolDetail) -> String {
    let title = tool.annotations.get("title").and_then(Value::as_str).filter(|title| !title.is_empty()).unwrap_or(&tool.name);
    let row = format!("{server} - {} (MCP)", collapse(title));
    let trimmed = row.trim_end_matches(is_js_space);
    let row = match trimmed.strip_suffix("(MCP)") {
        Some(head) => head.trim_end_matches(is_js_space),
        None => row.as_str(),
    };
    let row = row.trim_matches(is_js_space);
    match row.find(" - ") {
        Some(at) => row[at + 3..].trim_matches(is_js_space).to_string(),
        None => row.to_string(),
    }
}

fn tool_label(server: &str, tool: &ServerToolDetail) -> String {
    let title: String = tool_title(server, tool)
        .chars()
        .filter(|c| !matches!(*c, '\u{0}'..='\u{8}' | '\u{e}'..='\u{1f}' | '\u{7f}'..='\u{9f}'))
        .collect();
    collapse(&title)
}

pub(super) fn tool_short_name(server: &str, tool: &ServerToolDetail) -> String {
    tool.full_name.replacen(&format!("mcp__{}__", crate::mcp::sanitize(server)), "", 1)
}

fn hint(tool: &ServerToolDetail, key: &str) -> bool {
    tool.annotations.get(key).and_then(Value::as_bool) == Some(true)
}

pub(super) fn tool_flags(tool: &ServerToolDetail) -> (bool, bool, bool) {
    (hint(tool, "readOnlyHint"), hint(tool, "destructiveHint"), hint(tool, "openWorldHint"))
}

pub(super) fn tool_rows(server: &str, tools: &[ServerToolDetail]) -> Vec<Row> {
    tools
        .iter()
        .map(|tool| {
            let (read_only, destructive, open_world) = tool_flags(tool);
            let meta = [(read_only, "read-only"), (destructive, "destructive"), (open_world, "open-world")]
                .into_iter()
                .filter_map(|(set, fact)| set.then(|| fact.to_string()))
                .collect();
            Row::Item(Item { label: tool_label(server, tool), meta, ..Item::default() })
        })
        .collect()
}

pub(super) fn description_note(tool: &ServerToolDetail) -> Option<String> {
    if tool.description.encode_utf16().count() <= DESCRIPTION_CAP {
        return None;
    }
    let deferred = !crate::tools::inline_deferred() && !crate::mcp::is_always_load(&tool.full_name);
    let search = if deferred {
        format!(", or {DEFERRED_DESCRIPTION_CAP} once the model loads the tool through tool search")
    } else {
        String::new()
    };
    Some(format!("The model receives only about the first {DESCRIPTION_CAP} characters{search}."))
}

pub(super) fn navigate(key: &KeyEvent, rows: &[Row], cursor: usize, visible: usize, scroll: &option_list::Scroll) -> Option<usize> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let count = rows.len();
    let step = |forward: bool| {
        if count == 0 {
            0
        } else if forward {
            (cursor.min(count - 1) + 1) % count
        } else {
            (cursor.min(count - 1) + count - 1) % count
        }
    };
    Some(match key.code {
        KeyCode::Up => step(false),
        KeyCode::Down => step(true),
        KeyCode::Char('k') if !ctrl => step(false),
        KeyCode::Char('j') if !ctrl => step(true),
        KeyCode::Char('p') if ctrl => step(false),
        KeyCode::Char('n') if ctrl => step(true),
        KeyCode::PageUp => option_list::page(rows, cursor, visible, false, true, scroll),
        KeyCode::PageDown => option_list::page(rows, cursor, visible, true, true, scroll),
        KeyCode::Home => 0,
        KeyCode::End => count.saturating_sub(1),
        _ => return None,
    })
}

pub(super) fn capabilities_line(tool_count: usize) -> String {
    if tool_count == 0 { "none".to_string() } else { format!("{tool_count} tool{}", if tool_count == 1 { "" } else { "s" }) }
}

pub(super) fn server_row(name: &str, status: &str, fetch_failed: bool, theme: &Theme) -> (&'static str, Style, Vec<String>) {
    let count = crate::mcp::server_tools(name).len();
    let offers_tools = crate::mcp::offers_tools(name);
    let warning = |fact: &str| ("\u{26a0}", theme.warning, vec![fact.to_string(), "connected".to_string()]);
    let said = match status {
        "connected" if fetch_failed || offers_tools && count == 0 || crate::mcp::skills::listing_incomplete(name) => None,
        "connected" => Some("connected:"),
        "failed" if crate::mcp::unconfigured(name) => Some("not configured:"),
        "failed" | "needs-auth" | "cached" => None,
        "disabled" => Some("off:"),
        _ => Some("connecting:"),
    };
    let (glyph, color, mut facts) = match status {
        "connected" if fetch_failed => warning("couldn't load tools"),
        "connected" if offers_tools && count == 0 => warning("no tools"),
        "connected" if crate::mcp::skills::listing_incomplete(name) => warning("skill list incomplete"),
        // A server that declares no tools capability counts none.
        "connected" if !offers_tools => ("\u{2714}", theme.success, Vec::new()),
        "connected" => ("\u{2714}", theme.success, vec![format!("{count} tool{}", if count == 1 { "" } else { "s" })]),
        "failed" if crate::mcp::unconfigured(name) => ("\u{25ef}", theme.dim, vec!["not configured".to_string()]),
        "failed" if crate::mcp::retries_in_background(name) => ("\u{2718}", theme.error, vec!["retrying".to_string()]),
        "failed" => ("\u{2718}", theme.error, Vec::new()),
        "needs-auth" => ("\u{26a0}", theme.warning, vec!["needs sign-in".to_string()]),
        "cached" => (
            "\u{25c9}",
            theme.dim,
            crate::mcp::discovery_cache::status_text(name, count)
                .map(|text| text.split(" \u{b7} ").map(str::to_string).collect())
                .unwrap_or_default(),
        ),
        "disabled" => ("\u{25ef}", theme.dim, Vec::new()),
        // A reconnecting server names its attempt: `reconnecting (3/3)…`.
        attempt if attempt.starts_with("reconnecting") => ("\u{2026}", theme.dim, vec![attempt.to_string()]),
        _ => ("\u{2026}", theme.dim, Vec::new()),
    };
    let left_out = if fetch_failed { 0 } else { crate::mcp::schema_norm::dropped_for(name).len() };
    if left_out > 0 {
        facts.push(format!("{left_out} tool{} left out", if left_out == 1 { "" } else { "s" }));
    }
    let style = Style::default().fg(color);
    (glyph, said.map_or(style, |label| style.patch(crate::terminal_io::screen_reader::spoken(label))), facts)
}

pub(super) fn needs_auth_notice() -> Option<(String, &'static str)> {
    let servers = crate::mcp::needs_auth_notice_servers();
    if servers.is_empty() {
        return None;
    }
    crate::mcp::record_needs_auth_noticed(&servers);
    let count = servers.len();
    let noun = if count == 1 { "server needs" } else { "servers need" };
    Some((format!("{count} MCP {noun} authentication"), " \u{b7} run /mcp"))
}

pub(super) fn server_actions(name: &str, status: &str, tool_count: usize) -> &'static [&'static str] {
    let config = crate::mcp::server_config(name);
    let remote = config.as_ref().is_some_and(|config| matches!(config.transport_name().as_str(), "http" | "streamable-http" | "sse"));
    let connected_with_tools = status == "connected" && tool_count > 0;
    let Some(config) = config.filter(|_| remote) else {
        return match status {
            "connected" if tool_count > 0 => &["View tools", "Reconnect", "Disable", "Back"],
            "disabled" => &["Enable", "Back"],
            _ => &["Reconnect", "Disable", "Back"],
        };
    };
    if status == "disabled" {
        return &["Enable", "Back"];
    }
    let can = crate::mcp_oauth::can_authenticate(&config);
    if connected_with_tools {
        return if can {
            &["View tools", "Re-authenticate", "Clear authentication", "Reconnect", "Disable", "Back"]
        } else {
            &["View tools", "Clear authentication", "Reconnect", "Disable", "Back"]
        };
    }
    if status == "needs-auth" {
        return match (can, crate::mcp_oauth::reconnects_while_waiting(&config)) {
            (true, true) => &["Authenticate", "Reconnect", "Disable", "Back"],
            (true, false) => &["Authenticate", "Disable", "Back"],
            (false, true) => &["Reconnect", "Disable", "Back"],
            (false, false) => &["Disable", "Back"],
        };
    }
    if can { &["Authenticate", "Reconnect", "Disable", "Back"] } else { &["Reconnect", "Disable", "Back"] }
}

pub(super) enum AuthEvent {
    Url(String),
    Waiting,
    Finished(Result<String, Option<String>>),
}

fn shown_error(text: &str) -> String {
    let collapsed = collapse(text);
    if collapsed.chars().count() > 500 {
        format!("{}\u{2026}", collapsed.chars().take(500).collect::<String>())
    } else {
        collapsed
    }
}

pub(super) fn start_authentication(name: &str, status: &str, tool_count: usize) -> Option<tokio::sync::mpsc::UnboundedReceiver<AuthEvent>> {
    let config = crate::mcp::server_config(name)?;
    let reconnected = status == "connected" && tool_count > 0;
    let (events, receiver) = tokio::sync::mpsc::unbounded_channel();
    let flow = crate::mcp_oauth::start_flow(name, &config, false);
    let name = name.to_string();
    tokio::spawn(async move {
        let quoted = crate::mcp_oauth::quoted_name(&name);
        let mut url = flow.auth_url.clone();
        let forward = async {
            loop {
                let current = url.borrow().clone();
                if let Some(found) = current {
                    let _ = events.send(AuthEvent::Url(found));
                    if crate::mcp_oauth::callback_submitter(&name).is_some() {
                        let _ = events.send(AuthEvent::Waiting);
                    }
                    return;
                }
                if url.changed().await.is_err() {
                    return;
                }
            }
        };
        let (_, outcome) = tokio::join!(forward, flow.finished());
        let finished = match outcome {
            Ok(()) => {
                let _ = crate::mcp::reconnect_server(&name).await;
                Ok(match crate::mcp::status_of(&name).as_deref() {
                    Some("connected") if reconnected => format!("Authentication successful. Reconnected to {quoted}."),
                    Some("connected") => format!("Authentication successful. Connected to {quoted}."),
                    Some("needs-auth") => format!("Got new credentials, but {quoted} rejected them on reconnect. Try re-authenticating, or restart Claude Code if it persists."),
                    _ => match crate::mcp::server_detail(std::path::Path::new("/"), &name).issue {
                        Some(detail) => format!("Got new credentials, but reconnecting to {quoted} failed: {}", shown_error(&detail)),
                        None => format!("Got new credentials, but reconnecting to {quoted} failed. Restart Claude Code to retry."),
                    },
                })
            }
            Err((_, true)) => Err(None),
            Err((message, false)) => Err(Some(shown_error(&message))),
        };
        let _ = events.send(AuthEvent::Finished(finished));
    });
    Some(receiver)
}

pub(super) fn cancel_authentication(name: &str) {
    if let Some(flow) = crate::mcp_oauth::active_flow(name) {
        flow.cancel();
    }
}

pub(super) fn submit_callback(name: &str, pasted: &str) -> Option<&'static str> {
    let pasted = pasted.trim();
    let accepted = pasted.is_empty() || crate::mcp_oauth::callback_submitter(name).is_some_and(|submit| submit(pasted));
    (!accepted).then_some("That isn't this sign-in's redirect URL \u{2014} paste the address from the browser page this sign-in opened.")
}

pub(super) async fn clear_authentication(name: String) -> String {
    if let Some(config) = crate::mcp::server_config(&name) {
        crate::mcp_oauth::revoke_server_tokens(&name, &config).await;
        crate::mcp::drop_server(&name).await;
    }
    format!("Authentication cleared for {}.", crate::mcp_oauth::quoted_name(&name))
}

pub(super) fn authenticating_lines(
    theme: &Theme,
    name: &str,
    spinner: &str,
    url: Option<&str>,
    paste: Option<(&str, Option<&str>)>,
    pending_escape: Option<&str>,
) -> Vec<ratatui::text::Line<'static>> {
    use ratatui::text::{Line, Span};
    let dim = theme.dim_style();
    let xaa = crate::mcp::server_config(name).is_some_and(|config| crate::mcp_oauth::uses_xaa(&config));
    let note = if xaa { " Authenticating via your identity provider" } else { " A browser window will open for authentication" };
    let mut lines = vec![
        Line::default(),
        Line::from(vec![Span::raw(" "), Span::styled(format!("Authenticating with {}\u{2026}", display(name)), Style::default().fg(theme.accent))]),
        Line::default(),
        Line::from(vec![Span::raw(" "), Span::raw(spinner.to_string()), Span::raw(note)]),
    ];
    if let Some(url) = url {
        lines.push(Line::default());
        lines.push(Line::from(vec![Span::raw(" "), Span::styled("If your browser doesn't open automatically, copy this URL manually ", dim)]));
        lines.push(Line::from(vec![Span::raw(" "), Span::raw(url.to_string())]));
        if let Some((input, error)) = paste {
            lines.push(Line::default());
            lines.push(Line::from(vec![Span::raw(" "), Span::styled("If the redirect page shows a connection error, paste the URL from your browser's address bar:", dim)]));
            lines.push(Line::from(vec![Span::raw(" "), Span::styled("URL > ", dim), Span::raw(input.to_string())]));
            if let Some(error) = error {
                lines.push(Line::from(vec![Span::raw(" "), Span::styled(error.to_string(), Style::default().fg(theme.error))]));
            }
        }
    }
    lines.push(Line::default());
    let footer = match pending_escape {
        Some(key) => format!("Press {key} again to go back"),
        None => "Return here after authenticating in your browser. Press Esc to go back.".to_string(),
    };
    lines.push(Line::from(vec![Span::raw("    "), Span::styled(footer, dim)]));
    lines
}

pub(super) fn server_title(name: &str) -> String {
    let shown = display(name);
    let mut chars = shown.chars();
    let head = chars.next().map(|first| first.to_uppercase().collect::<String>() + chars.as_str()).unwrap_or_default();
    format!("{head} MCP Server")
}

pub(super) fn spinner_frame() -> &'static str {
    const FRAMES: [&str; 6] = ["\u{b7}", "\u{2722}", "\u{2733}", "\u{2736}", "\u{273b}", "\u{273d}"];
    const GHOSTTY: [&str; 6] = ["\u{b7}", "\u{2722}", "\u{2733}", "\u{2736}", "\u{273b}", "\u{273b}"];
    let frames = if crate::runtime_env::var("TERM").as_deref() == Ok("xterm-ghostty") { GHOSTTY } else { FRAMES };
    let clock = super::process_elapsed().as_millis() / 128 * 128;
    let step = (clock / 120) as usize % 12;
    frames[if step < 6 { step } else { 11 - step }]
}

fn remote(name: &str) -> bool {
    crate::mcp::server_config(name).is_some_and(|config| config.transport_name() != "stdio")
}

pub(super) fn reconnecting_lines(theme: &Theme, name: &str, title: Style) -> Vec<ratatui::text::Line<'static>> {
    use ratatui::style::Modifier;
    use ratatui::text::{Line, Span};
    let text = Style::default().fg(theme.text);
    let shown = display(name);
    let spinner = |indent: &'static str, note: &'static str| Line::from(vec![
        Span::raw(indent), Span::styled(spinner_frame(), text), Span::raw(" "), Span::raw(note),
    ]);
    let moments = |indent: &'static str| Line::from(vec![Span::raw(indent), Span::styled("This may take a few moments.", theme.dim_style())]);
    if remote(name) {
        return vec![
            Line::default(),
            Line::from(vec![
                Span::raw(" "), Span::styled("Connecting to ", text),
                Span::styled(shown, text.add_modifier(Modifier::BOLD)), Span::styled("\u{2026}", text),
            ]),
            Line::default(),
            spinner(" ", " Establishing connection to MCP server"),
            Line::default(),
            moments(" "),
            Line::default(),
        ];
    }
    vec![
        Line::from(vec![Span::raw("  "), Span::styled(server_title(name), title)]),
        Line::default(),
        Line::from(vec![
            Span::raw("  "), Span::styled("Reconnecting to ", text),
            Span::styled(shown, text.add_modifier(Modifier::BOLD)),
        ]),
        Line::default(),
        spinner("  ", " Restarting MCP server process"),
        Line::default(),
        moments("  "),
    ]
}

pub(super) fn reconnect_message(name: &str) -> String {
    let quoted = crate::mcp_oauth::quoted_name(name);
    let issue = || crate::mcp::server_detail(std::path::Path::new("/"), name).issue
        .map(|detail| crate::mcp_oauth::sanitize_text(&detail, 200))
        .filter(|detail| !detail.is_empty());
    match crate::mcp::status_of(name).as_deref() {
        Some("connected") => {
            let fetch_failed = crate::mcp::ui_servers().iter().any(|server| server.name == name && server.fetch_failed);
            if fetch_failed {
                format!("Reconnected to {quoted}, but fetching tools failed: {}", issue().unwrap_or_default())
            } else {
                format!("Reconnected to {quoted}.")
            }
        }
        Some("needs-auth") => {
            // Only the remote menu passes `hasHeadersHelper`.
            let helper = remote(name) && crate::mcp::server_config(name)
                .is_some_and(|config| config.extra.get("headersHelper").is_some_and(|helper| !helper.is_null()));
            if helper {
                format!("{quoted} requires authentication. Use 'Authenticate' if the upstream server uses OAuth, or check the headersHelper script and use 'Reconnect'.")
            } else {
                format!("{quoted} requires authentication. Use the 'Authenticate' option.")
            }
        }
        Some("failed") => match issue() {
            Some(detail) => format!("Failed to reconnect to {quoted}: {detail}"),
            None => format!("Failed to reconnect to {quoted}."),
        },
        _ => format!("Unknown result when reconnecting to {quoted}."),
    }
}

pub(super) fn reconnect_error(name: &str, error: &str) -> String {
    format!("Error reconnecting to {}: {}", crate::mcp_oauth::quoted_name(name), crate::mcp_oauth::sanitize_text(error, 200))
}

pub(super) fn reconnect_kept_line(name: &str, status: Option<&str>, needs: impl FnOnce() -> String) -> Option<String> {
    match status? {
        "needs-auth" => Some(needs()),
        "failed" => Some(format!("Couldn't reconnect to {}", display(name))),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_reconnect_that_still_fails_keeps_the_page_with_its_cause() {
        assert_eq!(reconnect_kept_line("db", Some("failed"), || unreachable!()).as_deref(), Some("Couldn't reconnect to db"));
        assert_eq!(reconnect_kept_line("db", Some("needs-auth"), || "sign in".into()).as_deref(), Some("sign in"));
        assert_eq!(reconnect_kept_line("db", Some("connected"), || unreachable!()), None);
        assert_eq!(reconnect_kept_line("db", Some("disabled"), || unreachable!()), None);
        assert_eq!(reconnect_kept_line("db", None, || unreachable!()), None);
    }

    #[test]
    fn focus_color_is_limited_to_foreground_truecolor_dark() {
        let mut theme = Theme::default();
        theme.context_palette = ContextPalette::Dark;
        theme.suggestion = Color::Indexed(153);
        for (hosted, level, expected) in [
            (false, 3, Color::Rgb(177, 185, 249)),
            (false, 2, Color::Indexed(153)),
            (false, 0, Color::Indexed(153)),
            (true, 3, Color::Indexed(153)),
        ] {
            assert_eq!(focus_style(&theme, foreground_truecolor(hosted, level)), Style::default().fg(expected));
        }
        for palette in [
            ContextPalette::Light,
            ContextPalette::DarkAnsi,
            ContextPalette::LightAnsi,
            ContextPalette::DarkDaltonized,
            ContextPalette::LightDaltonized,
        ] {
            theme.context_palette = palette;
            theme.suggestion = Color::Blue;
            assert_eq!(focus_style(&theme, true), Style::default().fg(Color::Blue));
        }
    }

    fn tool(name: &str, annotations: Value) -> ServerToolDetail {
        ServerToolDetail {
            name: name.into(),
            full_name: format!("mcp__srv__{name}"),
            description: String::new(),
            input_schema: json!({ "type": "object", "properties": {} }),
            annotations,
        }
    }

    #[test]
    fn annotation_color_is_limited_to_foreground_truecolor_dark() {
        let mut theme = Theme::default();
        theme.context_palette = ContextPalette::Dark;
        theme.dim = Color::Indexed(246);
        let rows = tool_rows("srv", &[
            tool("Alpha", json!({ "readOnlyHint": true })),
            tool("Beta", json!({ "readOnlyHint": true })),
        ]);
        let annotation_colors = |theme: &Theme, hosted, level, cursor| {
            let truecolor = foreground_truecolor(hosted, level);
            option_list::render_with_meta_style(
                &rows, cursor, false, 15, 76, theme, focus_style(theme, truecolor), annotation_style(theme, truecolor), &option_list::Scroll::default(),
            )
            .into_iter()
            .flat_map(|line| line.spans)
            .filter(|span| span.content == "read-only")
            .map(|span| span.style)
            .collect::<Vec<_>>()
        };
        for cursor in [0, 1] {
            for (hosted, level, color) in [
                (false, 3, Color::Rgb(153, 153, 153)),
                (false, 2, Color::Indexed(246)),
                (false, 0, Color::Indexed(246)),
                (true, 3, Color::Indexed(246)),
            ] {
                assert_eq!(annotation_colors(&theme, hosted, level, cursor), vec![theme.dim_style().fg(color); 2]);
            }
        }
        for palette in [
            ContextPalette::Light,
            ContextPalette::DarkAnsi,
            ContextPalette::LightAnsi,
            ContextPalette::DarkDaltonized,
            ContextPalette::LightDaltonized,
        ] {
            theme.context_palette = palette;
            assert_eq!(annotation_colors(&theme, false, 3, 0), vec![theme.dim_style(); 2]);
        }
    }

    #[test]
    fn middle_truncation_keeps_both_ends() {
        assert_eq!(truncate_middle("abcdefghij", 6), "abc\u{2026}ij");
        assert_eq!(truncate_middle("short", 9), "short");
    }

    #[test]
    fn dropped_note_is_listed_counted_or_collapsed_by_the_room_left() {
        let (bold, dim) = (Style::default(), Style::default());
        let many: Vec<(String, String)> = (0..7).map(|n| (format!("t{n}"), "bad".to_string())).collect();
        let text = |lines: Vec<ratatui::text::Line<'static>>| lines.iter().map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect::<String>()).collect::<Vec<_>>();
        let full = text(dropped_lines(&many, 96, 6, bold, dim));
        assert_eq!(full.len(), 5);
        assert_eq!(full[2], "  \u{201c}t0\u{201d}: \u{201c}bad\u{201d}");
        assert_eq!(full[4], "  \u{2026} +5 tools");
        assert_eq!(text(dropped_lines(&many, 96, 2, bold, dim)), vec!["  Issue:  7 tools not given to Claude because of their input schemas"]);
        assert_eq!(dropped_lines(&many, 96, 4, bold, dim).len(), 2);
    }

    #[test]
    fn titles_follow_the_row_name() {
        assert_eq!(tool_title("srv", &tool("plain", Value::Null)), "plain");
        assert_eq!(tool_title("srv", &tool("t", json!({ "title": "  Two\t words  " }))), "Two words");
        assert_eq!(tool_title("srv", &tool("t", json!({ "title": "" }))), "t");
        assert_eq!(tool_title("srv", &tool("t", json!({ "title": "Lookup (MCP)" }))), "Lookup (MCP)");
        assert_eq!(tool_title("a - b", &tool("t", json!({ "title": "X" }))), "b - X");
    }

    #[test]
    fn display_text_drops_terminal_controls() {
        assert_eq!(display("a\u{1b}[31mb\u{7}\tc\r\nd\u{9b}2Je\u{7f}"), "a[31mb c\nd2Je");
        assert!(!tool_rows("srv", &[tool("t", json!({ "title": "x\u{1b}]0;pwn\u{7}y" }))])
            .iter()
            .any(|row| matches!(row, Row::Item(item) if item.label.chars().any(char::is_control))));
    }

    #[test]
    fn facts_keep_the_reference_order() {
        let rows = tool_rows("srv", &[tool("t", json!({ "openWorldHint": true, "destructiveHint": true, "readOnlyHint": true }))]);
        let Row::Item(item) = &rows[0] else { unreachable!() };
        assert_eq!(item.meta, vec!["read-only", "destructive", "open-world"]);
    }

    #[test]
    fn arrows_wrap_around_the_ends() {
        let rows = tool_rows("srv", &[tool("a", Value::Null), tool("b", Value::Null), tool("c", Value::Null)]);
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let scroll = option_list::Scroll::default();
        assert_eq!(navigate(&key(KeyCode::Down), &rows, 2, 15, &scroll), Some(0));
        assert_eq!(navigate(&key(KeyCode::Up), &rows, 0, 15, &scroll), Some(2));
        assert_eq!(navigate(&key(KeyCode::End), &rows, 0, 15, &scroll), Some(2));
        assert_eq!(navigate(&key(KeyCode::Char('x')), &rows, 0, 15, &scroll), None);
    }

    #[test]
    fn a_server_row_says_its_state_once_and_narrow_rows_drop_trailing_facts_first() {
        use ratatui::buffer::Buffer;
        use ratatui::layout::Rect;
        use ratatui::widgets::{Paragraph, Widget};
        let theme = Theme::default();
        let (glyph, style, facts) = server_row("tp-row-test", "needs-auth", false, &theme);
        assert_eq!((glyph, style, facts.clone()), ("\u{26a0}", Style::default().fg(theme.warning), vec!["needs sign-in".to_string()]));
        assert_eq!(server_row("tp-row-test", "connected", true, &theme).2, ["couldn't load tools", "connected"]);
        let bare = "tp-no-tools-capability";
        assert_eq!(server_row(bare, "connected", false, &theme), ("\u{2714}", Style::default().fg(theme.success), Vec::new()));
        crate::mcp::record_instructions(bare, &serde_json::json!({ "capabilities": { "tools": {} } }));
        assert_eq!(server_row(bare, "connected", false, &theme), ("\u{26a0}", Style::default().fg(theme.warning), vec!["no tools".to_string(), "connected".to_string()]));
        let mut meta = facts;
        meta.push("managed".into());
        let rows = vec![Row::Item(Item { icon: Some(glyph.into()), icon_style: Some(style), label: "linear".into(), meta, description: None })];
        let screen = |width: u16| {
            let lines: Vec<_> = option_list::render(&rows, 0, false, 5, width as usize, &theme, Style::default(), &option_list::Scroll::default())
                .into_iter()
                .map(|line| option_list::indent("  ", line))
                .collect();
            let area = Rect::new(0, 0, width + 2, 1);
            let mut buffer = Buffer::empty(area);
            Paragraph::new(lines).render(area, &mut buffer);
            (0..area.width).map(|x| buffer[(x, 0)].symbol().to_string()).collect::<String>().trim_end().to_string()
        };
        assert_eq!(screen(60), "  \u{276f} \u{26a0} linear   needs sign-in \u{b7} managed");
        assert_eq!(screen(30), "  \u{276f} \u{26a0} linear   needs sign-in");
    }
}
