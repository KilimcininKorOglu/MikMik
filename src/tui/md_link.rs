use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::LazyLock;

use ratatui::style::{Color, Style};
use ratatui::text::Span;

use super::markdown::{ansi_color, Theme};
use crate::bash_guards::worktree::paths;

static WINDOWED: AtomicBool = AtomicBool::new(false);

pub(super) fn set_windowed(on: bool) {
    WINDOWED.store(on, Ordering::Relaxed);
}

fn link_cap() -> bool {
    !WINDOWED.load(Ordering::Relaxed) && crate::ansi::links_supported()
}

fn has_control(text: &str) -> bool {
    text.chars().any(|c| matches!(c as u32, 0x00..=0x1f | 0x7f..=0x9f))
}

static LEADING_INVISIBLE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"^[\s\x{2800}\x{FFF9}-\x{FFFB}\p{Cc}\p{M}\p{Default_Ignorable_Code_Point}]+").expect("invisible lead pattern")
});

fn strip_leading_invisible(text: &str) -> &str {
    LEADING_INVISIBLE.find(text).map_or(text, |found| &text[found.end()..])
}

fn net_root(path: &str) -> bool {
    path.starts_with('/') && matches!(paths::normalize(path).trim_end_matches('/').to_lowercase().as_str(), "/net")
}

fn browse_surface(path: &str) -> bool {
    path.starts_with('/') && paths::normalize(path).split('/').nth(1).is_some_and(|folder| folder.to_lowercase() == "network")
}

fn mounts_remote(path: &str) -> bool {
    paths::automount(path) || net_root(path) || browse_surface(path) || paths::volfs(path)
}

fn remote_spelling(path: &str) -> bool {
    let normalized = paths::normalize(path);
    let parent = normalized == ".." || normalized.starts_with("../");
    mounts_remote(path)
        || mounts_remote(&normalized.strip_prefix("../").map_or(normalized.clone(), |rest| format!("/{rest}")))
        || parent && mounts_remote(&format!("/{path}"))
}

pub(super) fn decoded(text: &str) -> [String; 2] {
    if !text.contains('%') {
        return [text.to_string(), text.to_string()];
    }
    let hex = |byte: u8| (byte as char).to_digit(16);
    let (mut utf8, mut latin1) = (Vec::new(), String::new());
    let bytes = text.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%' && at + 2 < bytes.len() {
            if let (Some(high), Some(low)) = (hex(bytes[at + 1]), hex(bytes[at + 2])) {
                let byte = (high * 16 + low) as u8;
                utf8.push(byte);
                latin1.push(char::from(byte));
                at += 3;
                continue;
            }
        }
        let ch = text[at..].chars().next().expect("char at a boundary");
        utf8.extend_from_slice(ch.encode_utf8(&mut [0; 4]).as_bytes());
        latin1.push(ch);
        at += ch.len_utf8();
    }
    [String::from_utf8_lossy(&utf8).into_owned(), latin1]
}

fn reaches_network(text: &str, variants: &[String; 2]) -> bool {
    paths::unc_shape(text)
        || remote_spelling(text)
        || has_control(&variants[0])
        || variants.iter().map(|variant| strip_leading_invisible(variant)).any(|variant| paths::unc_shape(variant) || remote_spelling(variant))
}

fn file_url_reaches_network(url: &str) -> bool {
    let path = url.get(7..).unwrap_or("");
    let check = |text: &str| reaches_network(text, &decoded(text));
    check(path) || path.get(1..).is_some_and(check)
}

pub(super) fn reveal_refused(path: &str) -> bool {
    paths::unc_shape(path) || paths::automount(path) || browse_surface(path) || paths::volfs(path) || remote_spelling(path)
}

pub(super) fn file_url(path: &str) -> String {
    #[cfg(windows)]
    let path = &{
        let slashed = crate::node_path::resolve(path).replace('\\', "/");
        match slashed.strip_prefix("//") {
            Some(unc) => unc.to_string(),
            None => format!("/{slashed}"),
        }
    };
    let mut url = String::from("file://");
    for byte in path.bytes() {
        let keep = byte.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@/[]|^".contains(&byte);
        if keep {
            url.push(char::from(byte));
        } else {
            url.push_str(&format!("%{byte:02X}"));
        }
    }
    url
}

fn file_target(href: &str) -> Option<String> {
    let file = href.get(..5).is_some_and(|head| head.eq_ignore_ascii_case("file:"));
    if !file && !(href.starts_with('/') && !paths::unc_shape(href)) {
        return Some(href.to_string());
    }
    let mut rest = if file { &href[5..] } else { href };
    if let Some(host) = rest.strip_prefix("//") {
        rest = if host == "localhost" { "/" } else { host.strip_prefix("localhost").filter(|path| path.starts_with('/')).unwrap_or(host) };
    }
    let split = rest.find(['#', '?']).unwrap_or(rest.len());
    let (path, suffix) = rest.split_at(split);
    if path.is_empty() {
        return None;
    }
    let path = decoded_component(path);
    if path.encode_utf16().count() > 4096 {
        return None;
    }
    let absolute = if path.starts_with('/') {
        path
    } else {
        let cwd = std::env::current_dir().ok()?;
        paths::resolve(&cwd.to_string_lossy(), &path)
    };
    let resolved = paths::resolve("/", &absolute);
    if paths::unc_shape(&absolute) || mounts_remote(&absolute) || paths::unc_shape(&resolved) || remote_spelling(&absolute) || remote_spelling(&resolved) {
        return None;
    }
    let url = file_url(&resolved);
    if file_url_reaches_network(&url) {
        return None;
    }
    let url = format!("{url}{suffix}");
    (!file_url_reaches_network(&url)).then_some(url)
}

pub(super) fn path_link(path: &str) -> Option<Style> {
    if !crate::ansi::links_supported() {
        return None;
    }
    crate::ansi::register_link(&path_url(path)?).map(crate::ansi::link_style)
}

pub(super) fn path_url(path: &str) -> Option<String> {
    if !std::path::Path::new(path).is_absolute() {
        return None;
    }
    file_target(path).filter(|url| url.starts_with("file://"))
}

fn decoded_component(text: &str) -> String {
    let mut bytes = Vec::new();
    let raw = text.as_bytes();
    let mut at = 0;
    while at < raw.len() {
        if raw[at] == b'%' {
            match text.get(at + 1..at + 3).and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
                Some(byte) => {
                    bytes.push(byte);
                    at += 3;
                    continue;
                }
                None => return text.to_string(),
            }
        }
        bytes.push(raw[at]);
        at += 1;
    }
    String::from_utf8(bytes).unwrap_or_else(|_| text.to_string())
}

fn has_scheme(text: &str) -> bool {
    let mut chars = text.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && text.find(':').is_some_and(|colon| text[1..colon].chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-')))
}

pub(super) fn safe_target(href: &str) -> Option<String> {
    let target = file_target(href)?;
    if has_control(&target) || LEADING_INVISIBLE.is_match(&target) || target != target.trim_end_matches(crate::session_title::js_space) {
        return None;
    }
    if has_scheme(&target) {
        return Some(target);
    }
    let variants = decoded(&target);
    let file = variants.iter().any(|variant| strip_leading_invisible(variant).get(..5).is_some_and(|head| head.eq_ignore_ascii_case("file:")));
    (!reaches_network(&target, &variants) && !file).then_some(target)
}

fn desktop_allows(target: &str) -> bool {
    static WEB: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?i)^https?://[^/?#@%\\\x{3002}\x{ff0e}\x{ff61}]+(?:[/?#][^\\]*)?$").expect("web address pattern")
    });
    static FILE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"^file:///[^?#]*(?:#L\d+(?:-L?\d+)?)?$").expect("file address pattern")
    });
    static ENCODED_SLASH: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"%(?:2[fF]|5[cC])").expect("encoded slash pattern"));
    static LINE: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r":\d+(?:-\d+)?(?:#|$)").expect("line suffix pattern"));
    let desktop = crate::runtime_env::var("TERM_PROGRAM").is_ok_and(|program| program == "claude-desktop");
    !desktop || WEB.is_match(target) || FILE.is_match(target) && !ENCODED_SLASH.is_match(target) && !LINE.is_match(target)
}

fn shown_address(href: &str) -> String {
    href.chars()
        .filter(|c| {
            let code = *c as u32;
            code != 0x29c9 && !draws_nothing(code)
        })
        .collect()
}

fn draws_nothing(code: u32) -> bool {
    code <= 31
        || (127..=159).contains(&code)
        || matches!(code, 173 | 1564 | 8232 | 8233 | 65279 | 94180)
        || (8203..=8207).contains(&code)
        || (8234..=8238).contains(&code)
        || (8288..=8297).contains(&code)
        || (65024..=65039).contains(&code)
        || (65529..=65531).contains(&code)
        || (917504..=917999).contains(&code)
}

fn same_address(address: &str, text: &str) -> bool {
    text == address || address == format!("http://{text}") || address == format!("https://{text}")
}

pub(super) fn code_link(code: &str) -> Option<Style> {
    static WEB: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?i)^https?://[A-Za-z0-9_\-.~:/?#\[\]@!$&'()*+,;=%]+$").expect("code address pattern")
    });
    let host = code.split_once("://").map_or("", |(_, rest)| rest.split(['/', '?', '#']).next().unwrap_or(""));
    if !link_cap() || !WEB.is_match(code) || host.rsplit('@').next().is_none_or(|host| host.trim_end_matches(|c: char| c.is_ascii_digit() || c == ':').is_empty()) {
        return None;
    }
    crate::ansi::register_link(code).map(crate::ansi::link_style)
}

pub(super) fn spans(label: &str, href: &str, title: Option<&str>, base: Style, theme: &Theme) -> Vec<Span<'static>> {
    let titled = title.map(|title| format!(" (\"{title}\")"));
    // A `mailto:` link shows the address alone, after its text when that
    // differs.
    if href.get(..7).is_some_and(|scheme| scheme.eq_ignore_ascii_case("mailto:")) {
        let address = shown_address(&href[7..]);
        let text = if !label.is_empty() && label != address { format!("{label} ({address})") } else { address };
        return [Some(Span::styled(text, base)), titled.map(|titled| Span::styled(titled, base))].into_iter().flatten().collect();
    }
    let target = link_cap().then(|| safe_target(href)).flatten().filter(|target| desktop_allows(target));
    let labelled = !label.is_empty() && label != href;
    let mut out = Vec::new();
    match target {
        Some(target) => {
            let text = if labelled { label.to_string() } else { shown_address(href) };
            let color = if theme.light { ansi_color("blue") } else { ansi_color("blueBright") };
            let link = crate::ansi::register_link(&target).map_or(Style::default(), crate::ansi::link_style);
            out.push(Span::styled(text, base.patch(link).fg(color)));
            if labelled && titled.is_some() {
                out.push(Span::styled(format!(" ({})", shown_address(&target)), base.fg(Color::Reset)));
            }
        }
        None => {
            let address = shown_address(href);
            let text = if labelled && !same_address(&address, label) { format!("{label} ({address})") } else { address };
            out.push(Span::styled(text, base));
        }
    }
    if let Some(titled) = titled {
        out.push(Span::styled(titled, base));
    }
    out
}

static ISSUE_REF: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(^|[^A-Za-z0-9_./-])([A-Za-z0-9][A-Za-z0-9_-]*/[A-Za-z0-9][A-Za-z0-9_.-]*)#([0-9]+)(?-u:\b)").expect("issue reference pattern")
});

const OTHER_FORGES: [&str; 6] = ["gitlab.com", "bitbucket.org", "codeberg.org", "gitea.com", "git.sr.ht", "dev.azure.com"];

pub(super) fn issue_refs(text: &str, base: Style, theme: &Theme) -> Vec<Span<'static>> {
    if !link_cap() || !text.contains('#') {
        return vec![Span::styled(text.to_string(), base)];
    }
    let host = std::env::current_dir().ok().and_then(|cwd| super::status_line::known_host(&cwd));
    let color = if theme.light { ansi_color("blue") } else { ansi_color("blueBright") };
    linked_issue_refs(text, host.as_deref(), base, color)
}

fn linked_issue_refs(text: &str, host: Option<&str>, base: Style, color: Color) -> Vec<Span<'static>> {
    let plain = || vec![Span::styled(text.to_string(), base)];
    let host = host.map(str::to_lowercase);
    let gitlab = host.as_deref() == Some("gitlab.com");
    if !gitlab && host.as_deref().is_some_and(|host| OTHER_FORGES.contains(&host)) {
        return plain();
    }
    let (host, path) = (host.as_deref().unwrap_or("github.com"), if gitlab { "/-/issues/" } else { "/issues/" });
    let mut out = Vec::new();
    let mut last = 0;
    for caps in ISSUE_REF.captures_iter(text) {
        let (Some(name), Some(number)) = (caps.get(2), caps.get(3)) else { continue };
        if name.start() > last {
            out.push(Span::styled(text[last..name.start()].to_string(), base));
        }
        let url = format!("https://{host}/{}{path}{}", name.as_str(), number.as_str());
        let link = crate::ansi::register_link(&url).map_or(Style::default(), crate::ansi::link_style);
        out.push(Span::styled(format!("{}#{}", name.as_str(), number.as_str()), base.patch(link).fg(color)));
        last = number.end();
    }
    if last == 0 {
        return plain();
    }
    if last < text.len() {
        out.push(Span::styled(text[last..].to_string(), base));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsafe_targets_are_not_handed_to_the_terminal() {
        assert_eq!(safe_target("https://example.com/a").as_deref(), Some("https://example.com/a"));
        #[cfg(unix)]
        let drive = "";
        #[cfg(windows)]
        let drive = crate::node_path::resolve("/").replace('\\', "/");
        assert_eq!(safe_target("/tmp/a b#L3"), Some(format!("file:///{drive}tmp/a%20b#L3")));
        assert_eq!(safe_target("file://localhost/tmp/x"), Some(format!("file:///{drive}tmp/x")));
        for href in ["//server/share", "/net/host/x", "file:///net/host/x", "/Network/Servers/h", "/.vol/1/2", "%2F%2Fhost/x", "file:////host/x"] {
            assert_eq!(safe_target(href), None, "{href}");
        }
        for href in ["https://a.example/\u{7}", "\u{200b}https://a.example", "https://a.example ", "a%00b"] {
            assert_eq!(safe_target(href), None, "{href:?}");
        }
    }

    #[test]
    fn an_unlinked_label_naming_its_address_shows_the_address_once() {
        set_windowed(true);
        let theme = Theme::default();
        let text = |label: &str, href: &str| spans(label, href, None, Style::default(), &theme).iter().map(|span| span.content.to_string()).collect::<String>();
        assert_eq!(text("guide", "https://example.com/g"), "guide (https://example.com/g)");
        assert_eq!(text("example.com", "https://example.com"), "https://example.com");
        assert_eq!(text("", "https://example.com/\u{200b}x"), "https://example.com/x");
        assert_eq!(spans("t", "https://e.x", Some("Title"), Style::default(), &theme).last().unwrap().content, " (\"Title\")");
    }

    #[test]
    fn only_owner_repo_issue_references_are_linked() {
        let color = Color::Blue;
        let text = "See anthropics/claude-code#123, not #45 or a/b/c#6 or x/y#7z.";
        let linked = |host: Option<&str>| -> Vec<(String, Option<Color>)> {
            linked_issue_refs(text, host, Style::default(), color).into_iter().map(|span| (span.content.to_string(), span.style.fg)).collect()
        };
        let github = linked(None);
        assert_eq!(github.iter().filter(|(_, fg)| fg.is_some()).map(|(text, _)| text.as_str()).collect::<Vec<_>>(), vec!["anthropics/claude-code#123"]);
        assert_eq!(github.iter().map(|(text, _)| text.as_str()).collect::<String>(), text);
        let url = crate::ansi::register_link("https://github.com/anthropics/claude-code/issues/123");
        let span = &linked_issue_refs(text, None, Style::default(), color)[1];
        assert_eq!(span.style.underline_color, url.map(|id| Color::Indexed(id as u8)));
        let gitlab = &linked_issue_refs(text, Some("GitLab.com"), Style::default(), color)[1];
        assert_eq!(gitlab.style.underline_color, crate::ansi::register_link("https://gitlab.com/anthropics/claude-code/-/issues/123").map(|id| Color::Indexed(id as u8)));
        assert!(linked(Some("codeberg.org")).iter().all(|(_, fg)| fg.is_none()));
    }

    #[cfg(unix)]
    #[test]
    fn only_a_local_absolute_path_gets_a_file_address() {
        assert_eq!(path_url("/tmp/notes/a b.txt").as_deref(), Some("file:///tmp/notes/a%20b.txt"));
        assert_eq!(path_url("src/main.rs"), None);
        assert_eq!(path_url("//fileserver/share/x.txt"), None);
        assert_eq!(path_url("/Network/Servers/host/x.txt"), None);
    }
}
