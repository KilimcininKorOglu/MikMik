use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use crossterm::event::KeyModifiers;
use ratatui::buffer::Buffer;
use ratatui::style::Color;

use super::notifications::{Notification, Priority};

const DISPATCH_DELAY: Duration = Duration::from_millis(500);

const ALLOWED_SCHEMES: [&str; 13] = [
    "https:", "http:", "vscode:", "vscode-insiders:", "cursor:", "windsurf:", "zed:", "jetbrains:", "idea:", "slack:", "linear:", "notion:", "figma:",
];

#[derive(Clone, Debug, Default)]
pub(super) struct Terminal {
    pub(super) program: Option<String>,
    pub(super) xtversion: Option<String>,
    pub(super) macos: bool,
    pub(super) links: bool,
}

impl Terminal {
    pub(super) fn current() -> Terminal {
        Terminal {
            program: crate::runtime_env::var("TERM_PROGRAM").ok(),
            xtversion: super::term_query::version_name(),
            macos: cfg!(target_os = "macos"),
            links: crate::ansi::links_supported(),
        }
    }

    pub(super) fn opens_links_itself(&self) -> bool {
        self.program.as_deref() == Some("vscode") || self.xtversion.as_deref().is_some_and(|name| name.starts_with("xterm.js"))
    }

    pub(super) fn desktop_host(&self) -> bool {
        self.program.as_deref() == Some("claude-desktop") && self.links
    }

    fn drops_cmd_bit(&self) -> bool {
        (self.macos && matches!(self.program.as_deref(), Some("ghostty" | "WarpTerminal")))
            || self.xtversion.as_deref().is_some_and(|name| name.to_lowercase().starts_with("ghostty"))
    }
}

pub(super) fn may_open(modifiers: KeyModifiers) -> bool {
    modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) || Terminal::current().drops_cmd_bit()
}

pub(super) fn opens(url: &str, osc_link: bool, modifiers: KeyModifiers, terminal: &Terminal) -> bool {
    let web = url.get(..5).is_some_and(|head| head.eq_ignore_ascii_case("http:"))
        || url.get(..6).is_some_and(|head| head.eq_ignore_ascii_case("https:"));
    let for_us = !terminal.opens_links_itself() && (!terminal.desktop_host() || !(web || osc_link));
    let pressed = modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
    for_us && (pressed || terminal.drops_cmd_bit())
}

pub(super) fn link_at(buffer: &Buffer, column: u16, row: u16) -> Option<(String, bool)> {
    if let Some(url) = osc_link_at(buffer, column, row) {
        return Some((url, true));
    }
    address_at(buffer, column, row).map(|url| (url, false))
}

fn wide_tail(buffer: &Buffer, column: u16, row: u16) -> bool {
    column > 0
        && buffer.area.contains(ratatui::layout::Position { x: column - 1, y: row })
        && bun_width::width(buffer[(column - 1, row)].symbol()) == 2
}

fn cell_link(buffer: &Buffer, column: u16, row: u16) -> Option<String> {
    if !buffer.area.contains(ratatui::layout::Position { x: column, y: row }) {
        return None;
    }
    match buffer[(column, row)].underline_color {
        Color::Indexed(id) => crate::ansi::link_url(u16::from(id)),
        _ => None,
    }
}

fn osc_link_at(buffer: &Buffer, column: u16, row: u16) -> Option<String> {
    cell_link(buffer, column, row).or_else(|| wide_tail(buffer, column, row).then(|| cell_link(buffer, column - 1, row)).flatten())
}

fn url_char(symbol: &str) -> Option<char> {
    let mut chars = symbol.chars();
    let ch = chars.next()?;
    (chars.next().is_none() && ('!'..='~').contains(&ch) && !"<>\"'`".contains(ch)).then_some(ch)
}

static SCHEME: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?:https?|file)://").expect("scheme pattern"));

fn address_at(buffer: &Buffer, column: u16, row: u16) -> Option<String> {
    let area = buffer.area;
    if row < area.y || row >= area.bottom() {
        return None;
    }
    let mut at = column;
    if wide_tail(buffer, at, row) {
        at -= 1;
    }
    if at < area.x || at >= area.right() {
        return None;
    }
    let char_at = |x: u16| url_char(buffer[(x, row)].symbol());
    char_at(at)?;
    let mut lo = at;
    while lo > area.x && char_at(lo - 1).is_some() {
        lo -= 1;
    }
    let mut hi = at;
    while hi + 1 < area.right() && char_at(hi + 1).is_some() {
        hi += 1;
    }
    let text: String = (lo..=hi).filter_map(char_at).collect();
    let clicked = usize::from(at - lo);
    let mut start = None;
    let mut end = text.len();
    for found in SCHEME.find_iter(&text) {
        if found.start() > clicked {
            end = found.start();
            break;
        }
        start = Some(found.start());
    }
    let start = start?;
    if end == text.len() && hi + 1 < area.right() && buffer[(hi + 1, row)].symbol() == "\u{2026}" {
        return None;
    }
    let mut url = &text[start..end];
    while let Some(last) = url.chars().last() {
        if ".,;:!?".contains(last) {
            url = &url[..url.len() - 1];
            continue;
        }
        let open = match last {
            ')' => '(',
            ']' => '[',
            '}' => '{',
            _ => break,
        };
        let opens = url.chars().filter(|&ch| ch == open).count();
        let closes = url.chars().filter(|&ch| ch == last).count();
        if closes > opens {
            url = &url[..url.len() - 1];
        } else {
            break;
        }
    }
    (clicked < start + url.len()).then(|| url.to_string())
}

static GENERATION: AtomicU64 = AtomicU64::new(0);

static UNOPENED: parking_lot::Mutex<Vec<String>> = parking_lot::Mutex::new(Vec::new());

pub(super) fn cancel() {
    GENERATION.fetch_add(1, Ordering::SeqCst);
}

pub(super) fn click(url: String, osc_link: bool, modifiers: KeyModifiers) {
    if !opens(&url, osc_link, modifiers, &Terminal::current()) {
        return;
    }
    let generation = GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    tokio::spawn(async move {
        tokio::time::sleep(DISPATCH_DELAY).await;
        if GENERATION.load(Ordering::SeqCst) != generation {
            return;
        }
        let web = crate::platform::opener::validate(&url).is_ok();
        let Ok(opened) = tokio::task::spawn_blocking({
            let url = url.clone();
            move || dispatch(&url)
        })
        .await
        else {
            return;
        };
        if !opened && web {
            UNOPENED.lock().push(url);
        }
    });
}

pub(super) fn dispatch(url: &str) -> bool {
    let Some((scheme, rest)) = url.split_once(':') else {
        return false;
    };
    if scheme.is_empty() || !scheme.starts_with(|ch: char| ch.is_ascii_alphabetic()) || !scheme.chars().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.')) {
        return false;
    }
    let protocol = format!("{}:", scheme.to_ascii_lowercase());
    if protocol == "file:" {
        let Some(path) = file_path(rest) else {
            return false;
        };
        if super::md_link::reveal_refused(&path) {
            return false;
        }
        return reveal(&path);
    }
    if !ALLOWED_SCHEMES.contains(&protocol.as_str()) {
        crate::skills::debug_log_at("WARN", &format!("[hyperlink] refusing to dispatch clicked link with non-allowlisted scheme {protocol}"));
        return false;
    }
    !crate::platform::opener::open_url(url).failed_visibly()
}

fn file_path(rest: &str) -> Option<String> {
    let (host, path) = match rest.strip_prefix("//") {
        Some(after) => after.find('/').map_or((after, ""), |slash| after.split_at(slash)),
        None => ("", rest),
    };
    if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
        return None;
    }
    let path = path.split(['?', '#']).next().unwrap_or("");
    let path = if path.is_empty() { "/" } else { path };
    if path.to_ascii_lowercase().contains("%2f") {
        return None;
    }
    let [decoded, _] = super::md_link::decoded(path);
    Some(decoded)
}

fn reveal(path: &str) -> bool {
    use std::process::Stdio;
    let mut command = if cfg!(target_os = "macos") {
        let mut command = crate::platform::command("open");
        command.args(["-R", "--", path]);
        command
    } else if cfg!(windows) {
        let mut command = crate::platform::command("explorer");
        command.arg(format!("/select,{path}"));
        command
    } else {
        let mut command = crate::platform::command("dbus-send");
        command.args([
            "--session",
            "--print-reply",
            "--dest=org.freedesktop.FileManager1",
            "--type=method_call",
            "/org/freedesktop/FileManager1",
            "org.freedesktop.FileManager1.ShowItems",
        ]);
        command.arg(format!("array:string:{}", super::md_link::file_url(path).replace(',', "%2C")));
        command.arg("string:");
        command
    };
    let status = command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
    if cfg!(windows) {
        return status.is_ok();
    }
    status.is_ok_and(|status| status.success())
}

fn unopened_notice() -> Notification {
    Notification::text("link-not-opened", "that link's address is in the main conversation", None, Priority::Medium)
}

impl super::App {
    pub(super) fn service_link_clicks(&mut self) {
        super::file_view::service(self);
        let unopened = std::mem::take(&mut *UNOPENED.lock());
        for url in unopened {
            self.push_notice(crate::platform::opener::could_not_open(&url));
            self.notifications.add(unopened_notice(), Instant::now());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::layout::Rect;
    use ratatui::style::Style;

    fn row(text: &str) -> Buffer {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 40, 1));
        buffer.set_string(0, 0, text, Style::default());
        buffer
    }

    #[test]
    fn a_bare_address_is_found_under_the_click_without_its_trailing_punctuation() {
        let buffer = row("see https://example.com/a_(b)). ok");
        assert_eq!(address_at(&buffer, 10, 0).as_deref(), Some("https://example.com/a_(b)"));
        assert_eq!(address_at(&buffer, 4, 0).as_deref(), Some("https://example.com/a_(b)"));
        assert_eq!(address_at(&buffer, 30, 0), None, "past the address");
        assert_eq!(address_at(&buffer, 1, 0), None, "a word with no address");
        let cut = row("go https://example.com/lo\u{2026}");
        assert_eq!(address_at(&cut, 6, 0), None, "an address cut off with an ellipsis");
        let quoted = row("\"file:///tmp/x\"");
        assert_eq!(link_at(&quoted, 3, 0), Some(("file:///tmp/x".to_string(), false)));
    }

    #[test]
    fn an_osc_link_on_the_cell_wins_over_the_text() {
        let id = crate::ansi::register_link("https://example.com/osc-target").expect("a link id");
        let mut buffer = row("label");
        for x in 0..5 {
            buffer[(x, 0)].set_style(crate::ansi::link_style(id));
        }
        assert_eq!(link_at(&buffer, 2, 0), Some(("https://example.com/osc-target".to_string(), true)));
        assert_eq!(link_at(&buffer, 6, 0), None);
    }

    #[test]
    fn cmd_or_ctrl_opens_and_a_plain_click_only_where_the_terminal_drops_the_bit() {
        let plain = Terminal { program: Some("iTerm.app".into()), macos: true, links: true, ..Terminal::default() };
        let url = "https://example.com";
        assert!(!opens(url, false, KeyModifiers::NONE, &plain));
        assert!(opens(url, false, KeyModifiers::ALT, &plain), "Cmd arrives as meta");
        assert!(opens(url, true, KeyModifiers::CONTROL, &plain));
        let ghostty = Terminal { program: Some("ghostty".into()), macos: true, ..Terminal::default() };
        assert!(opens(url, false, KeyModifiers::NONE, &ghostty));
        let xtv = Terminal { xtversion: Some("Ghostty 1.2".into()), ..Terminal::default() };
        assert!(opens(url, false, KeyModifiers::NONE, &xtv));
        let vscode = Terminal { program: Some("vscode".into()), ..Terminal::default() };
        assert!(!opens(url, false, KeyModifiers::CONTROL, &vscode), "VS Code opens links itself");
        let desktop = Terminal { program: Some("claude-desktop".into()), links: true, ..Terminal::default() };
        assert!(!opens(url, false, KeyModifiers::CONTROL, &desktop), "the desktop host opens web links");
        assert!(!opens("slack://x", true, KeyModifiers::CONTROL, &desktop), "and OSC 8 links");
        assert!(opens("slack://x", false, KeyModifiers::CONTROL, &desktop));
    }

    #[test]
    fn only_allowlisted_schemes_and_local_files_are_dispatched() {
        assert!(!dispatch("javascript:alert(1)"));
        assert!(!dispatch("ssh://host"));
        assert!(!dispatch("not a url"));
        assert!(!dispatch("file://server/share/x"), "a file link naming a host");
        assert!(!dispatch("file:////server/share/x"), "a UNC path");
        assert_eq!(file_path("//localhost/tmp/a%20b").as_deref(), Some("/tmp/a b"));
        assert_eq!(file_path("///tmp/x"), Some("/tmp/x".to_string()));
        assert_eq!(file_path("//host/tmp/x"), None);
        let note = unopened_notice();
        assert_eq!((note.key.as_str(), note.plain().as_str(), note.priority), ("link-not-opened", "that link's address is in the main conversation", Priority::Medium));
    }
}
