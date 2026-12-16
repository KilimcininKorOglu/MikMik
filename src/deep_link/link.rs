use std::path::{Component, Path, PathBuf};

use super::SCHEME;

use crate::util::re;

const QUERY_MAX: usize = 5000;
const CWD_MAX: usize = 4096;
const MARKETPLACE_MAX: usize = 256;
const DEFAULT_MARKETPLACE: &str = "anthropics/claude-plugins-official";

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Link {
    Open { query: Option<String>, cwd: Option<String>, repo: Option<String> },
    InstallPlugin { plugin: String, marketplace: String },
}

pub(crate) fn parse(uri: &str) -> Result<Link, String> {
    let full = format!("{SCHEME}://");
    let bare = format!("{SCHEME}:");
    let normalized = if uri.starts_with(&full) {
        uri.to_string()
    } else if uri.starts_with(&bare) {
        uri.replacen(&bare, &full, 1)
    } else {
        return Err(format!("Invalid deep link: expected {SCHEME}:// scheme, got \"{uri}\""));
    };
    let url = reqwest::Url::parse(&normalized).map_err(|_| format!("Invalid deep link URL: \"{uri}\""))?;
    let param = |name: &str| url.query_pairs().find(|(key, _)| key == name).map(|(_, value)| value.into_owned());
    let host = url.host_str().unwrap_or("");
    if host == "install-plugin" {
        if url.fragment().is_some_and(|fragment| !fragment.is_empty()) {
            return Err(r##"Invalid deep link: install-plugin has a raw "#"; encode a marketplace ref as %23 (marketplace=owner/repo%23v1)"##.into());
        }
        let plugin = param("plugin")
            .filter(|plugin| !plugin.is_empty())
            .ok_or("Invalid deep link: install-plugin requires a plugin parameter")?;
        check_plugin(&plugin)?;
        let marketplace = param("marketplace").unwrap_or_else(|| DEFAULT_MARKETPLACE.to_string());
        check_marketplace(&marketplace)?;
        return Ok(Link::InstallPlugin { plugin, marketplace });
    }
    if host != "open" {
        return Err(format!("Unknown deep link action: \"{host}\""));
    }
    let cwd = param("cwd").filter(|cwd| !cwd.is_empty());
    let repo = param("repo").filter(|repo| !repo.is_empty());
    if let Some(cwd) = &cwd {
        check_cwd(cwd)?;
    }
    if let Some(repo) = &repo {
        if !re!(r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$").is_match(repo) {
            return Err(format!("Invalid repo in deep link: expected \"owner/repo\", got \"{repo}\""));
        }
    }
    let query = match param("q") {
        Some(query) if !query.trim_matches(crate::session_title::js_space).is_empty() => {
            Some(sanitize_query(query.trim_matches(crate::session_title::js_space))?)
        }
        _ => None,
    };
    Ok(Link::Open { query, cwd, repo })
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn has_control(text: &str, allow_newline_and_tab: bool) -> bool {
    text.chars().any(|ch| {
        let code = ch as u32;
        (code <= 31 || (127..=159).contains(&code)) && !(allow_newline_and_tab && matches!(ch, '\n' | '\t'))
    })
}

pub(crate) fn sanitize_query(query: &str) -> Result<String, String> {
    let text = sanitize_unicode(query)?.replace("\r\n", "\n").replace('\r', "\n");
    if has_control(&text, true) {
        return Err("Deep link query contains disallowed control characters".into());
    }
    let length = utf16_len(&text);
    if length > QUERY_MAX {
        return Err(format!("Deep link query exceeds {QUERY_MAX} characters (got {length})"));
    }
    Ok(text)
}

fn sanitize_unicode(text: &str) -> Result<String, String> {
    const ROUNDS: usize = 10;
    if text.is_ascii() {
        return Ok(text.to_string());
    }
    let strip = |text: &str| {
        let mut current = text.to_string();
        for _ in 0..ROUNDS {
            let next = re!(r"[\p{Cf}\p{Co}\p{Cn}\x{200B}-\x{200F}\x{202A}-\x{202E}\x{2066}-\x{2069}\x{FEFF}\x{E000}-\x{F8FF}]")
                .replace_all(&current, "")
                .into_owned();
            if next == current {
                break;
            }
            current = next;
        }
        current
    };
    let mut current = text.to_string();
    let mut previous = String::new();
    let mut rounds = 0;
    while current != previous && rounds < ROUNDS {
        previous = current;
        current = strip(&crate::unicode_norm::nfkc(&previous));
        rounds += 1;
    }
    if rounds >= ROUNDS {
        let head: String = String::from_utf16_lossy(&text.encode_utf16().take(100).collect::<Vec<_>>());
        return Err(format!("Unicode sanitization reached maximum iterations ({ROUNDS}) for input: {head}"));
    }
    Ok(current)
}

pub(crate) fn check_cwd(cwd: &str) -> Result<(), String> {
    if unc_or_network(cwd) {
        return Err(format!("Invalid cwd in deep link: UNC / network paths are not supported, got \"{cwd}\""));
    }
    if re!(r"(^|[\\/])\.\.([\\/]|$)").is_match(cwd) {
        return Err(format!("Invalid cwd in deep link: parent-directory segments are not supported, got \"{cwd}\""));
    }
    if !cwd.starts_with('/') && !re!(r"^[a-zA-Z]:[/\\]").is_match(cwd) {
        return Err(format!("Invalid cwd in deep link: must be an absolute path, got \"{cwd}\""));
    }
    if has_control(cwd, false) {
        return Err("Deep link cwd contains disallowed control characters".into());
    }
    if re!(r"[[\p{Default_Ignorable_Code_Point}\x{2028}\x{2029}\x{2800}\x{FFF9}-\x{FFFB}\x{1D173}-\x{1D17A}]--[\x{200C}\x{200D}\x{FE00}-\x{FE0F}\x{E0100}-\x{E01EF}]]").is_match(cwd) {
        return Err("Deep link cwd contains invisible or bidirectional control characters".into());
    }
    let length = utf16_len(cwd);
    if length > CWD_MAX {
        return Err(format!("Deep link cwd exceeds {CWD_MAX} characters (got {length})"));
    }
    if through_network_link(Path::new(cwd)) {
        return Err(format!("Invalid cwd in deep link: the path resolves through a network link, got \"{cwd}\""));
    }
    Ok(())
}

fn segments(path: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    parts
}

fn folded(part: &str) -> String {
    part.chars()
        .filter(|ch| !matches!(*ch as u32, 0x200c..=0x200f | 0x202a..=0x202e | 0x206a..=0x206f | 0xfeff))
        .collect::<String>()
        .to_uppercase()
        .to_lowercase()
}

fn unc_or_network(path: &str) -> bool {
    if re!(r"^[\\/]{2}").is_match(path) || re!(r"^[\\/]\?\?[\\/]").is_match(path) {
        return true;
    }
    if !path.starts_with('/') {
        return false;
    }
    let mut walked: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => continue,
            ".." => {
                walked.pop();
                continue;
            }
            part => walked.push(part),
        }
        let automount = (walked.len() == 2 && folded(walked[0]) == "net")
            || (walked.len() == 3 && folded(walked[0]) == "network" && folded(walked[1]) == "servers");
        if automount || (walked.len() == 1 && walked[0].to_lowercase() == "network") {
            return true;
        }
        if walked.len() == 1 && re!(r"(?i)^\.(?:vol|file|nofollow|resolve)$").is_match(walked[0]) {
            return true;
        }
    }
    let parts = segments(path);
    parts.len() == 1 && parts[0].to_lowercase() == "net"
}

fn through_network_link(path: &Path) -> bool {
    const HOPS: usize = 64;
    let mut resolved = PathBuf::from("/");
    let mut rest: std::collections::VecDeque<String> = path
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    let mut hops = 0;
    while let Some(part) = rest.pop_front() {
        let next = resolved.join(&part);
        if unc_or_network(&next.to_string_lossy()) {
            return true;
        }
        let Ok(meta) = std::fs::symlink_metadata(&next) else { return false };
        if !meta.file_type().is_symlink() {
            resolved = next;
            continue;
        }
        hops += 1;
        if hops > HOPS {
            return false;
        }
        let Ok(target) = std::fs::read_link(&next) else { return false };
        let target_text = target.to_string_lossy();
        if unc_or_network(&target_text) {
            return true;
        }
        let joined = if target.is_absolute() { target } else { resolved.join(target) };
        let mut parts: std::collections::VecDeque<String> = segments(&joined.to_string_lossy()).into_iter().map(str::to_string).collect();
        parts.extend(rest.drain(..));
        rest = parts;
        resolved = PathBuf::from("/");
    }
    false
}

fn check_plugin(plugin: &str) -> Result<(), String> {
    if re!(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,99}$").is_match(plugin) {
        Ok(())
    } else {
        Err(r#"Invalid plugin in deep link: expected a plugin name of ASCII letters, digits, ".", "_" and "-" (at most 100 characters)"#.into())
    }
}

fn check_marketplace(marketplace: &str) -> Result<(), String> {
    let length = utf16_len(marketplace);
    if length > MARKETPLACE_MAX {
        return Err(format!("Deep link marketplace exceeds {MARKETPLACE_MAX} characters (got {length})"));
    }
    let (mut source, mut git_ref) = match marketplace.split_once('#') {
        Some((source, git_ref)) => (source, Some(git_ref)),
        None => (marketplace, None),
    };
    if git_ref.is_none() && !source.contains(':') {
        if let Some((head, tail)) = source.split_once('@') {
            git_ref = Some(tail);
            source = head;
        }
    }
    if source.contains('%') {
        return Err("Invalid marketplace in deep link: percent-encoded characters are not allowed in the source".into());
    }
    let github = re!(r"^[A-Za-z0-9](?:[A-Za-z0-9-]*[A-Za-z0-9])?/[A-Za-z0-9._-]+$");
    let url = re!(r"^(?:https://[A-Za-z0-9_][A-Za-z0-9_.-]*(?::[0-9]{1,5})?(?:/[A-Za-z0-9_.~:/+-]*)?|[A-Za-z0-9_][A-Za-z0-9_-]{0,63}@[A-Za-z0-9_][A-Za-z0-9_.-]*:[A-Za-z0-9_.~:/+-]+)$");
    if !github.is_match(source) && !url.is_match(source) {
        return Err(r#"Invalid marketplace in deep link: expected a GitHub "owner/repo", an https:// URL, or a git SSH URL like git@host:owner/repo.git"#.into());
    }
    if dot_segment(source) || source.strip_prefix("https://").unwrap_or(source).contains("//") {
        return Err(r#"Invalid marketplace in deep link: ".", ".." and empty path segments are not allowed"#.into());
    }
    if let Some(git_ref) = git_ref {
        if !re!(r"^[A-Za-z0-9_][A-Za-z0-9_./-]{0,127}$").is_match(git_ref) {
            return Err(r##"Invalid marketplace in deep link: the git ref after "#" or "@" may only contain letters, digits, ".", "_", "-" and "/""##.into());
        }
        if anthropic_marketplace(source) {
            return Err("Invalid marketplace in deep link: an Anthropic marketplace can't be pinned to a git ref".into());
        }
    }
    Ok(())
}

fn dot_segment(source: &str) -> bool {
    source.split(['/', ':']).any(|segment| segment == "." || segment == "..")
}

fn anthropic_marketplace(source: &str) -> bool {
    let github_host = |host: &str| host.trim_end_matches('.').eq_ignore_ascii_case("github.com");
    let path = if let Some(at) = source.find("://") {
        let Ok(url) = reqwest::Url::parse(source) else { return false };
        let ssh = matches!(url.scheme(), "ssh" | "git+ssh");
        let host = url.host_str().unwrap_or("");
        let known = ["https", "http", "git", "git+https", "git+http", "git+ssh", "ssh"].contains(&url.scheme());
        let host_ok = github_host(host) || (ssh && host.trim_end_matches('.').eq_ignore_ascii_case("ssh.github.com"));
        let after = &source[at + 3..];
        let Some(slash) = after.find(['/', '?', '#']) else { return false };
        if !known || !host_ok || after.as_bytes()[slash] != b'/' {
            return false;
        }
        after[slash + 1..].split(['?', '#']).next().unwrap_or("").to_string()
    } else if let Some(colon) = source.find(':') {
        let head = &source[..colon];
        let host = head.rsplit_once('@').map_or(head, |(_, host)| host);
        if head.contains('/') || !(github_host(host) || host.trim_end_matches('.').eq_ignore_ascii_case("ssh.github.com")) {
            return false;
        }
        source[colon + 1..].trim_start_matches('/').to_string()
    } else {
        source.to_string()
    };
    let path = path.trim_end_matches('/');
    let path = re!(r"(?i)\.git$").replace(path, "");
    let valid = re!(r"^[A-Za-z0-9](?:[A-Za-z0-9-]*[A-Za-z0-9])?/[A-Za-z0-9._-]+$").is_match(&path)
        && !re!(r"/\.\.?$").is_match(&path);
    valid && path.to_lowercase().starts_with("anthropics/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_links_parse_their_parameters() {
        assert_eq!(
            parse("claude-cli://open?q=fix+the+bug&repo=acme/app").unwrap(),
            Link::Open { query: Some("fix the bug".into()), cwd: None, repo: Some("acme/app".into()) },
        );
        assert_eq!(parse("claude-cli:open?q=%20%20").unwrap(), Link::Open { query: None, cwd: None, repo: None });
    }

    #[test]
    fn refusals_name_what_was_wrong() {
        assert_eq!(parse("https://x").unwrap_err(), r#"Invalid deep link: expected claude-cli:// scheme, got "https://x""#);
        assert_eq!(parse("claude-cli://launch").unwrap_err(), r#"Unknown deep link action: "launch""#);
        assert_eq!(
            parse("claude-cli://open?cwd=tmp").unwrap_err(),
            r#"Invalid cwd in deep link: must be an absolute path, got "tmp""#,
        );
        assert_eq!(
            parse("claude-cli://open?cwd=/a/../b").unwrap_err(),
            r#"Invalid cwd in deep link: parent-directory segments are not supported, got "/a/../b""#,
        );
        assert_eq!(
            parse("claude-cli://open?cwd=/net/host").unwrap_err(),
            r#"Invalid cwd in deep link: UNC / network paths are not supported, got "/net/host""#,
        );
        assert_eq!(
            parse("claude-cli://open?repo=nope").unwrap_err(),
            r#"Invalid repo in deep link: expected "owner/repo", got "nope""#,
        );
        assert_eq!(parse("claude-cli://install-plugin").unwrap_err(), "Invalid deep link: install-plugin requires a plugin parameter");
    }

    #[test]
    fn queries_lose_carriage_returns_and_refuse_controls() {
        assert_eq!(sanitize_query("a\r\nb\rc").unwrap(), "a\nb\nc");
        assert_eq!(sanitize_query("a\u{7}").unwrap_err(), "Deep link query contains disallowed control characters");
        assert_eq!(sanitize_query("x\u{200B}y\u{FB01}").unwrap(), "xyfi");
    }

    #[test]
    fn plugin_links_default_and_check_the_marketplace() {
        assert_eq!(
            parse("claude-cli://install-plugin?plugin=lint").unwrap(),
            Link::InstallPlugin { plugin: "lint".into(), marketplace: DEFAULT_MARKETPLACE.into() },
        );
        assert!(parse("claude-cli://install-plugin?plugin=lint&marketplace=anthropics/x%23v1").is_err());
        assert!(parse("claude-cli://install-plugin?plugin=lint&marketplace=acme/x%23v1").is_ok());
    }
}
