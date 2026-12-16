use std::sync::LazyLock;

use regex::Regex;

fn no_trailing_dots(text: &str) -> &str {
    text.trim_end_matches('.')
}

fn host_name(host: &str) -> String {
    static NOT_PLAIN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[:/\\?#@\s]").expect("static pattern"));
    let text: String = host.chars().filter(|ch| !matches!(ch, '\t' | '\n' | '\r')).collect::<String>().to_lowercase();
    let text = no_trailing_dots(&text).to_string();
    if text.is_empty() || NOT_PLAIN.is_match(&text) {
        return text;
    }
    match reqwest::Url::parse(&format!("https://{text}")) {
        Ok(url) if url.username().is_empty() && url.password().is_none() && url.port().is_none() && url.path() == "/" && url.query().is_none() && url.fragment().is_none() => {
            url.host_str().map_or(text.clone(), |parsed| no_trailing_dots(parsed).to_string())
        }
        _ => text,
    }
}

fn without_www(host: &str) -> String {
    let mut host = host;
    while let Some(rest) = host.strip_prefix("www.") {
        host = rest;
    }
    host.to_string()
}

fn compared_host(host: &str) -> String {
    let name = host_name(host);
    if without_www(&name) == "github.com" { "github.com".to_string() } else { name }
}

fn hex_pair(bytes: &[u8], at: usize) -> Option<u8> {
    let pair = bytes.get(at + 1..at + 3)?;
    u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()
}

fn unescape_bytes(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%' {
            if let Some(byte) = hex_pair(bytes, at).filter(|byte| *byte != 0) {
                out.push(char::from(byte));
                at += 3;
                continue;
            }
        }
        let ch = text[at..].chars().next().unwrap_or_default();
        out.push(ch);
        at += ch.len_utf8();
    }
    out
}

fn decode_escapes(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < bytes.len() {
        let mut run = Vec::new();
        let mut end = at;
        while bytes.get(end) == Some(&b'%') {
            match hex_pair(bytes, end).filter(|byte| *byte != 0) {
                Some(byte) => {
                    run.push(byte);
                    end += 3;
                }
                None => break,
            }
        }
        if !run.is_empty() {
            match String::from_utf8(run) {
                Ok(decoded) => out.push_str(&decoded),
                Err(error) => out.extend(error.into_bytes().into_iter().map(char::from)),
            }
            at = end;
            continue;
        }
        let ch = text[at..].chars().next().unwrap_or_default();
        out.push(ch);
        at += ch.len_utf8();
    }
    out
}

fn unsafe_path(path: &str) -> bool {
    static ESCAPE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"%[0-9A-Fa-f]{2}").expect("static pattern"));
    let decoded = decode_escapes(path);
    decoded.contains('\\') || ESCAPE.is_match(&decoded) || decoded.split(['/', '?', '#']).any(|segment| segment == "." || segment == "..")
}

fn backslash_authority(text: &str) -> bool {
    let text: String = text.trim_start_matches(|ch: char| ch <= '\u{20}').chars().filter(|ch| !matches!(ch, '\t' | '\n' | '\r')).collect();
    let Some(at) = text.find("://") else { return false };
    let scheme = text[..at].to_lowercase();
    let mut rest = &text[at + 3..];
    if matches!(scheme.as_str(), "http" | "https" | "ws" | "wss" | "ftp") {
        let slashes = rest.len() - rest.trim_start_matches(['/', '\\']).len();
        if rest[..slashes].contains('\\') {
            return true;
        }
        rest = &rest[slashes..];
    }
    rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())].contains('\\')
}

static SCHEME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^([A-Za-z][A-Za-z0-9+.-]*)://").expect("static pattern"));

fn parsed_host(text: &str) -> Option<String> {
    reqwest::Url::parse(text).ok()?.host_str().filter(|host| !host.is_empty()).map(str::to_string)
}

fn bracketed_host(text: &str) -> bool {
    static LOOSE_SCHEME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^([A-Za-z0-9][A-Za-z0-9+.-]*)://").expect("static pattern"));
    static WITH_SCHEME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:[^@/?#\\\[\]]+@)?(\[[0-9A-Fa-f:.]+\])(?::\d*)?").expect("static pattern"));
    static SCP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[^@:/\[\]]+@(\[[0-9A-Fa-f:.]+\])").expect("static pattern"));
    static DRIVE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z]:").expect("static pattern"));
    let trimmed = text.trim_start_matches(|ch: char| ch <= '\u{20}');
    let scheme = LOOSE_SCHEME.captures(trimmed);
    let rest = scheme.as_ref().map_or(trimmed, |found| &trimmed[found.get(0).map_or(0, |m| m.end())..]);
    let colon = rest.find(':');
    let slash = rest.find('/');
    let remote = match &scheme {
        Some(found) => !found[1].eq_ignore_ascii_case("file"),
        None => colon.is_some_and(|colon| slash.is_none_or(|slash| colon < slash)) && !DRIVE.is_match(rest),
    };
    if !remote {
        let shown = if scheme.is_some() { unescape_bytes(rest) } else { rest.to_string() };
        return shown.contains("@[") || shown.starts_with('[');
    }
    let decoded = unescape_bytes(rest);
    let host = if scheme.is_some() {
        WITH_SCHEME.captures(&decoded).filter(|found| matches!(decoded[found.get(0).map_or(0, |m| m.end())..].chars().next(), None | Some('/')))
    } else {
        SCP.captures(&decoded).filter(|found| decoded[found.get(0).map_or(0, |m| m.end())..].starts_with(':'))
    };
    let skip = host.filter(|found| parsed_host(&format!("ssh://{}/", &found[1])).is_some()).and_then(|found| found.get(0)).map_or(0, |m| m.end());
    decoded[skip..].contains(['[', ']'])
}

fn without_port_number(text: &str) -> &str {
    static PORT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[ \t\n\x0B\x0C\r]*[+-]?\d+$").expect("static pattern"));
    let Some(at) = text.find(':') else { return text };
    let tail = &text[at + 1..];
    if !PORT.is_match(tail) {
        return text;
    }
    match tail.trim().parse::<i64>() {
        Ok(port) if (0..65536).contains(&port) => &text[..at],
        _ => text,
    }
}

fn authority_host(text: &str, cut: char) -> Option<String> {
    let open = text.find("@[").map_or(0, |at| at + 1);
    let open = (text[open..].starts_with('[')).then_some(open);
    let close = open.and_then(|open| text[open + 1..].find(']').map(|at| open + 1 + at));
    let cut_at = text[close.map_or(0, |close| close + 1)..].find(cut).map(|at| at + close.map_or(0, |close| close + 1));
    let slash = text.find('/');
    if cut == ':' && (cut_at.is_none() || slash.is_some_and(|slash| text.find(':').is_some_and(|colon| slash < colon))) {
        return None;
    }
    if let (Some(open), Some(close)) = (open, close) {
        let after = &text[close + 1..cut_at.unwrap_or(text.len())];
        let inner = format!("{}{}", &text[..open], &text[open + 1..close]);
        let host = if without_port_number(after) != after { inner } else { without_port_number(&inner).to_string() };
        let host = host[host.rfind('@').map_or(0, |at| at + 1)..].to_string();
        if host.is_empty() {
            return None;
        }
        return Some(parsed_host(&format!("ssh://[{host}]/")).unwrap_or(host));
    }
    let head = &text[..cut_at.unwrap_or(text.len())];
    let host = &head[head.rfind('@').map_or(0, |at| at + 1)..];
    if host.starts_with('[') {
        return None;
    }
    let host = if cut == '/' {
        static PORT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r":\d*$").expect("static pattern"));
        PORT.replace(host, "").into_owned()
    } else {
        host.to_string()
    };
    (!host.is_empty()).then_some(host)
}

fn git_host(text: &str, rewritten: bool) -> Option<String> {
    let text = text.trim_start();
    if let Some(found) = SCHEME.captures(text) {
        let scheme = found[1].to_lowercase();
        if scheme == "file" {
            return None;
        }
        if scheme == "http" || scheme == "https" {
            return parsed_host(text);
        }
        return authority_host(&decode_escapes(&text[found[0].len()..]), '/');
    }
    if rewritten { authority_host(&decode_escapes(text), ':') } else { authority_host(text, ':') }
}

fn url_host(text: &str) -> Option<String> {
    let text = text.trim_start();
    match SCHEME.captures(text) {
        Some(found) if !found[1].eq_ignore_ascii_case("http") && !found[1].eq_ignore_ascii_case("https") => {
            parsed_host(&format!("{}{}", &found[0], decode_escapes(&text[found[0].len()..])))
        }
        _ => parsed_host(text),
    }
}

fn ambiguous(text: &str) -> bool {
    if text.contains("%00") || text.contains('\0') || backslash_authority(text) {
        return true;
    }
    let mut hosts = vec![git_host(text, false), git_host(text, true)];
    if text.contains("://") {
        hosts.push(parsed_host(text.trim_start()));
        hosts.push(url_host(text));
    }
    let hosts: Vec<Option<String>> = hosts.into_iter().map(|host| host.map(|host| compared_host(&host))).collect();
    hosts.iter().any(|host| *host != hosts[0])
}

pub(crate) fn normalized_remote(url: &str) -> Option<String> {
    static SCP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^git@([^:/@]+):(.+?)(?:\.git)?$").expect("static pattern"));
    static URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:https?|ssh)://(?:[^@/?#]*@)?([^/?#@]+)/(.+?)(?:\.git)?$").expect("static pattern"));
    let url = url.trim();
    if url.is_empty() || bracketed_host(url) || ambiguous(url) {
        return None;
    }
    let found = SCP.captures(url).or_else(|| URL.captures(url))?;
    if unsafe_path(&found[2]) {
        return None;
    }
    Some(format!("{}/{}", &found[1], &found[2]).to_lowercase())
}

#[cfg(test)]
mod tests {
    use super::normalized_remote;

    #[test]
    fn remotes_read_as_their_host_and_path() {
        assert_eq!(normalized_remote("git@github.com:Anthropics/Claude-Code.git").as_deref(), Some("github.com/anthropics/claude-code"));
        assert_eq!(normalized_remote("https://git.example.com/team/app").as_deref(), Some("git.example.com/team/app"));
    }

    #[test]
    fn unsafe_or_local_remotes_read_as_none() {
        for url in [
            "https://github.com/o/../r",
            "https://github.com/o/r%00",
            "https://github.com\\@evil.com/o/r",
            "/srv/git/repo.git",
            "file:///srv/git/repo.git",
            "",
        ] {
            assert_eq!(normalized_remote(url), None, "{url}");
        }
    }
}
