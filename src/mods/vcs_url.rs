//! The `origin` URL as `vcs.detect` shows it: without credentials, query or
//! fragment, and none at all where what is left could still show a password.
//!
//! 2.1.337 `dwr` (@324942001) over the URL redactor `g_` = `ke(e, wn, Tx)`
//! (chunk @323486954-323531269: `wn`, `j`, `q`, `Cn`, `ie`, `we`, `kt`,
//! `Ie`, `Nn`, `Un`, `NIe`, `ve`, `In`, `Dn`, `Oe`, `zn`, `Pn`, `at`). The
//! 2.1.346 pool still holds the redactor's own patterns (`[redacted URL]`
//! @80011656, `(?:ssh|git\+ssh|ssh\+git|git|file)$` @89683515, `_e`
//! @89383839, `Pn`'s first pattern @89909938, `$e`'s @89379565) and its d.ts
//! now says what it does (`vcs.detect`'s `remote`, d.ts 345→346).
//!
//! Positions are byte offsets: every needle is ASCII, so each lands on a
//! character boundary; `cut` keeps JS's clamping and negative ends safe.

use std::sync::LazyLock;

use fancy_regex::Regex;

/// `Tx`: what the redactor answers where the URL could show a password.
const REDACTED: &str = "[redacted URL]";

fn pattern(source: &str) -> Regex {
    Regex::new(source).expect("vcs url pattern")
}

fn test(regex: &Regex, text: &str) -> bool {
    regex.is_match(text).unwrap_or(false)
}

/// `String.prototype.search`: where the first match starts.
fn search(regex: &Regex, text: &str) -> Option<usize> {
    regex.find(text).ok().flatten().map(|found| found.start())
}

fn boundary(text: &str, mut at: usize) -> usize {
    at = at.min(text.len());
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// `slice(start, end)` with JS's negative and clamped ends.
fn cut(text: &str, start: isize, end: isize) -> &str {
    let len = text.len() as isize;
    let resolve = |at: isize| if at < 0 { (len + at).max(0) } else { at.min(len) } as usize;
    let (start, end) = (boundary(text, resolve(start)), boundary(text, resolve(end)));
    if start >= end { "" } else { &text[start..end] }
}

fn from(text: &str, start: usize) -> &str {
    &text[boundary(text, start)..]
}

/// `indexOf(needle, from)`.
fn index_from(text: &str, needle: &str, start: usize) -> Option<usize> {
    let start = boundary(text, start);
    text[start..].find(needle).map(|at| at + start)
}

/// `lastIndexOf(needle, from)`: the last match starting at or before `from`.
fn last_index_to(text: &str, needle: &str, start: isize) -> Option<usize> {
    let start = start.max(0) as usize;
    let end = boundary(text, start.saturating_add(needle.len()));
    text[..end].rfind(needle)
}

fn has_ci(text: &str, needle: &str) -> bool {
    text.to_ascii_lowercase().contains(needle)
}

/// `k`: leading control characters and spaces off, tabs and line breaks out.
fn k(text: &str) -> String {
    text.trim_start_matches(|ch: char| ch <= '\u{20}').chars().filter(|ch| !matches!(ch, '\t' | '\n' | '\r')).collect()
}

fn leading_trimmed(text: &str) -> &str {
    text.trim_start_matches(|ch: char| ch <= '\u{20}')
}

/// `Be`: what comes before the first `needle`.
fn before<'a>(text: &'a str, needle: &str) -> &'a str {
    text.find(needle).map_or(text, |at| &text[..at])
}

/// `ae` (`vAr`).
fn names_port_or_password(text: &str) -> bool {
    text.contains(':') || has_ci(text, "%3a")
}

/// `$e`: a scheme whose user name is no secret of its own.
fn user_is_secret(scheme: &str) -> bool {
    !matches!(scheme.to_ascii_lowercase().as_str(), "ssh" | "git+ssh" | "ssh+git")
}

/// `%XX` as the Latin-1 character it codes (`String.fromCharCode`).
fn latin1_decoded(text: &str, keep_nul: bool) -> String {
    static CODE: LazyLock<Regex> = LazyLock::new(|| pattern("%([0-9A-Fa-f]{2})"));
    let mut out = String::new();
    let mut at = 0;
    for found in CODE.captures_iter(text).flatten() {
        let whole = found.get(0).expect("whole match");
        let code = u8::from_str_radix(&found[1], 16).unwrap_or(0);
        out.push_str(&text[at..whole.start()]);
        if code == 0 && keep_nul {
            out.push_str(whole.as_str());
        } else {
            out.push(char::from(code));
        }
        at = whole.end();
    }
    out.push_str(&text[at..]);
    out
}

/// `dPo`: runs of `%XX` decoded as UTF-8, or one by one where they are no
/// UTF-8 (`decodeURIComponent`, else `U`).
fn percent_decoded(text: &str) -> String {
    static RUN: LazyLock<Regex> = LazyLock::new(|| pattern("(?:%(?!00)[0-9A-Fa-f]{2})+"));
    let mut out = String::new();
    let mut at = 0;
    for found in RUN.find_iter(text).flatten() {
        out.push_str(&text[at..found.start()]);
        let bytes: Vec<u8> = found.as_str().as_bytes().chunks(3).map(|code| u8::from_str_radix(&String::from_utf8_lossy(&code[1..]), 16).unwrap_or(0)).collect();
        match String::from_utf8(bytes) {
            Ok(decoded) => out.push_str(&decoded),
            Err(_) => out.push_str(&latin1_decoded(found.as_str(), true)),
        }
        at = found.end();
    }
    out.push_str(&text[at..]);
    out
}

/// `_e`: a Windows drive or UNC path.
fn is_windows_path(text: &str) -> bool {
    static WINDOWS: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)^(?:(?:file://)?[a-z]:(?:\\|/(?!/))|\\\\)"));
    test(&WINDOWS, text)
}

/// `K`: scp-like `host:path`.
fn is_scp(text: &str) -> bool {
    let colon = text.find(':');
    let slash = text.find('/');
    colon.is_some_and(|colon| colon > 0 && !text.contains("://") && slash.is_none_or(|slash| colon < slash))
}

/// `Ce`: where the text after `scheme://` starts, else 0.
fn after_scheme(text: &str) -> usize {
    static SCHEME: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)^[a-z][a-z0-9+.-]*$"));
    text.find("://").filter(|at| test(&SCHEME, &text[..*at])).map_or(0, |at| at + 3)
}

/// `Oe`: the `@` that ends the user part, if any.
fn user_end(text: &str) -> Option<usize> {
    static QUERY: LazyLock<Regex> = LazyLock::new(|| pattern("[?#]"));
    let at = text.find('@')?;
    if let Some(query) = search(&QUERY, text) {
        if query < at && last_index_to(text, "/", query as isize).is_some() {
            return None;
        }
    }
    let slash = index_from(text, "/", at);
    last_index_to(text, "@", slash.unwrap_or(text.len()) as isize)
}

/// `zn`: a `@` after `?` or `#` that only a path holds.
fn path_holds_at(text: &str, query: usize, has_scheme: bool) -> bool {
    static PORT: LazyLock<Regex> = LazyLock::new(|| pattern(r":[0-9]+$"));
    static BRACKETS: LazyLock<Regex> = LazyLock::new(|| pattern(r"^\[[^\]]*\]"));
    let Some(slash) = text.find('/').filter(|slash| *slash > 0 && *slash <= query) else { return false };
    let host = BRACKETS.replace(&text[..slash], "").into_owned();
    let host = if has_scheme { PORT.replace(&host, "").into_owned() } else { host };
    !names_port_or_password(&host)
}

/// `ie`: a URL nested in this one whose user part follows.
fn nests_credentials(text: &str, for_destination: bool) -> bool {
    static QUERY: LazyLock<Regex> = LazyLock::new(|| pattern("[?#]"));
    static DESTINATION_SCHEME: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)^[a-z][a-z0-9+.-]*:/*"));
    static SEPARATOR: LazyLock<Regex> = LazyLock::new(|| pattern(r":/+"));
    static NESTED: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)[a-z][a-z0-9+.-]{1,31}:/+"));
    static NESTED_DESTINATION: LazyLock<Regex> = LazyLock::new(|| {
        let edge = "(^|[^a-z0-9+.-]|%[0-9a-f]{2})";
        pattern(&format!(
            r"(?i)[a-z](?:[a-z0-9+.-]{{1,31}}:/+|://)|(?:https?|ftps?):(?!/)|{edge}(?:wss?|file):(?!/)|{edge}(?:ssh\+git|git\+ssh|ssh|git):(?!/)(?=[^@/?#\s]*?(?::|%3a))"
        ))
    });
    let whole = k(text).replace('\\', "/");
    let head = search(&QUERY, &whole).map_or(whole.as_str(), |at| &whole[..at]);
    let opened = for_destination.then(|| DESTINATION_SCHEME.find(head).ok().flatten()).flatten().or_else(|| SEPARATOR.find(head).ok().flatten());
    let Some(opened) = opened else { return false };
    let rest = opened.end();
    let nested = if for_destination { &*NESTED_DESTINATION } else { &*NESTED };
    let Some(found) = nested.find(&head[rest..]).ok().flatten() else { return false };
    let at = rest + found.end();
    index_from(&whole, "@", at).is_some() || has_ci(before(from(&whole, at), "/"), "%40")
}

/// `_t`: a backslash ahead of a `@` in the address.
fn backslash_before_at(text: &str) -> bool {
    static QUERY: LazyLock<Regex> = LazyLock::new(|| pattern("[?#]"));
    let text = k(text);
    let head = search(&QUERY, &text).map_or(text.as_str(), |at| &text[..at]);
    head.find('\\').is_some_and(|slash| index_from(&text, "@", slash).is_some())
}

/// `kt`.
fn backslash_credentials(text: &str) -> bool {
    static FILE: LazyLock<Regex> = LazyLock::new(|| pattern("(?i)^file:"));
    let normalized = k(text);
    !(is_windows_path(&normalized) || test(&FILE, &normalized)) && backslash_before_at(text)
}

/// `we`: an ssh, git or file URL whose coded user part holds a password.
fn coded_password(text: &str) -> bool {
    static SCHEME: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)^[a-z][a-z0-9+.-]*$"));
    static SSH_LIKE: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)(?:ssh|git\+ssh|ssh\+git|git|file)$"));
    static QUERY: LazyLock<Regex> = LazyLock::new(|| pattern("[?#]"));
    let text = k(text);
    let Some(colon) = text.find(':') else { return false };
    let scheme = &text[..colon];
    if !test(&SCHEME, scheme) || !test(&SSH_LIKE, scheme) || is_windows_path(&text) {
        return false;
    }
    let rest = &text[colon + 1..];
    let address = before(rest.trim_start_matches('/'), "/");
    let query = search(&QUERY, address);
    if !(has_ci(address, "%40") || query.is_some_and(|query| index_from(address, "@", query).is_some())) {
        return false;
    }
    let decoded = latin1_decoded(address, false);
    decoded.rfind('@').is_some_and(|at| decoded[..at].contains(':'))
}

/// `Nn`: an ssh or git URL whose path opens a bracketed host after `@`.
fn bracket_after_at(text: &str) -> bool {
    static SSH: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)(?:ssh|git\+ssh|ssh\+git|git)://"));
    static END: LazyLock<Regex> = LazyLock::new(|| pattern("[/?#]"));
    static AT: LazyLock<Regex> = LazyLock::new(|| pattern("(?i)%40"));
    static OPEN: LazyLock<Regex> = LazyLock::new(|| pattern("(?i)%5b"));
    let text = k(text);
    let Some(found) = SSH.find(&text).ok().flatten() else { return false };
    let rest = OPEN.replace_all(&AT.replace_all(&text[found.end()..], "@"), "[").into_owned();
    search(&END, &rest).is_some_and(|end| index_from(&rest, "@[", end).is_some())
}

/// `Ne`: `host:port` less a port that is one.
fn without_port(text: &str) -> &str {
    static NUMBER: LazyLock<Regex> = LazyLock::new(|| pattern("^[ \t\n\u{b}\u{c}\r]*[+-]?[0-9]+$"));
    let Some(colon) = text.find(':') else { return text };
    let port = &text[colon + 1..];
    if !test(&NUMBER, port) {
        return text;
    }
    match port.trim().parse::<i64>() {
        Ok(number) if (0..65536).contains(&number) => &text[..colon],
        _ => text,
    }
}

fn url_hostname(text: &str) -> Option<String> {
    reqwest::Url::parse(text).ok().and_then(|url| url.host_str().filter(|host| !host.is_empty()).map(str::to_string))
}

/// `ve` with `Ue`: the host a remote names, split at `cut`.
fn host_of(text: &str, cut_at: char) -> Option<String> {
    static PORT: LazyLock<Regex> = LazyLock::new(|| pattern(":[0-9]*$"));
    let bracket = text.find("@[");
    let start = bracket.map_or(0, |at| at + 1);
    let open = (text.as_bytes().get(start) == Some(&b'[')).then_some(start);
    let close = open.and_then(|open| index_from(text, "]", open + 1));
    let cut_needle = cut_at.to_string();
    let split = index_from(text, &cut_needle, close.map_or(0, |close| close + 1));
    let first = open.unwrap_or(0);
    let slash = text.find('/');
    if cut_at == ':' && (split.is_none() || slash.is_some_and(|slash| text.find(':').is_some_and(|colon| slash < colon))) {
        return None;
    }
    if let Some(close) = close {
        let tail = &text[close + 1..split.unwrap_or(text.len())];
        let joined = format!("{}{}", &text[..first], &text[(first + 1).min(close)..close]);
        let host = if without_port(tail) != tail { joined } else { without_port(&joined).to_string() };
        let host = &host[host.rfind('@').map_or(0, |at| at + 1)..];
        let parsed = url_hostname(&format!("ssh://[{host}]/"));
        return (!host.is_empty()).then(|| parsed.unwrap_or_else(|| host.to_string()));
    }
    let address = split.map_or(text, |split| &text[..split]);
    let last = &address[address.rfind('@').map_or(0, |at| at + 1)..];
    if last.starts_with('[') {
        return None;
    }
    let host = if cut_at == '/' { PORT.replace(last, "").into_owned() } else { last.to_string() };
    (!host.is_empty()).then_some(host)
}

/// `NIe`'s host.
fn remote_host(text: &str) -> Option<String> {
    static SCHEME: LazyLock<Regex> = LazyLock::new(|| pattern("^([A-Za-z][A-Za-z0-9+.-]*)://"));
    let trimmed = text.trim_start();
    let Some(found) = SCHEME.captures(trimmed).ok().flatten() else { return host_of(trimmed, ':') };
    let scheme = found[1].to_ascii_lowercase();
    match scheme.as_str() {
        "file" => None,
        "http" | "https" => url_hostname(trimmed),
        _ => host_of(&percent_decoded(&trimmed[found.get(0).expect("whole match").end()..]), '/'),
    }
}

/// `Un`: an ssh or git URL whose parsed host is not the one it spells.
fn host_misread(text: &str, url: &reqwest::Url) -> bool {
    if !matches!(url.scheme().to_ascii_lowercase().as_str(), "ssh" | "git" | "git+ssh" | "ssh+git") {
        return false;
    }
    let parsed = percent_decoded(url.host_str().unwrap_or_default()).to_lowercase();
    remote_host(&k(text)).is_none_or(|host| host.to_lowercase() != parsed)
}

/// `Mn`: a file URL whose backslashed part holds a password.
fn file_password(text: &str) -> bool {
    static QUERY: LazyLock<Regex> = LazyLock::new(|| pattern("[?#]"));
    let text = k(text);
    let head = search(&QUERY, &text).map_or(text.as_str(), |at| &text[..at]);
    let (Some(slash), Some(at)) = (head.find('\\'), text.rfind('@')) else { return false };
    at > slash && names_port_or_password(&text[slash..at])
}

fn url_tail(url: &reqwest::Url) -> String {
    format!("{}{}{}", url.path(), search_of(url), hash_of(url))
}

fn search_of(url: &reqwest::Url) -> String {
    url.query().filter(|query| !query.is_empty()).map_or(String::new(), |query| format!("?{query}"))
}

fn hash_of(url: &reqwest::Url) -> String {
    url.fragment().filter(|fragment| !fragment.is_empty()).map_or(String::new(), |fragment| format!("#{fragment}"))
}

fn has_host(url: &reqwest::Url) -> bool {
    url.host_str().is_some_and(|host| !host.is_empty())
}

/// `Te`: a coded colon in the host with a `@` after it.
fn coded_colon_host(url: &reqwest::Url) -> bool {
    let host = url.host_str().unwrap_or_default();
    !host.starts_with('[') && has_ci(host, "%3a") && url_tail(url).contains('@')
}

/// `Ie`: where the parsed URL is not to be trusted to say its own parts.
fn misleads(text: &str, url: &reqwest::Url) -> bool {
    nests_credentials(text, true) || nests_credentials(url.as_str(), true) || bracket_after_at(text) || host_misread(text, url) || (url.scheme() == "file" && file_password(text))
}

/// `Pn`: a backslashed path that holds no address.
fn plain_backslash_path(text: &str) -> bool {
    static PLAIN: LazyLock<Regex> = LazyLock::new(|| pattern(r"^[A-Za-z0-9_ .+~@\\/-]*$"));
    static ODD: LazyLock<Regex> = LazyLock::new(|| pattern(r"\\(?:[^A-Za-z0-9@]|$)| $|\.[_~+]*\.|(?:^|/)[_~+]*\.[_~+]*$"));
    static ADDRESS: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?:^|[^\\])@|@[^\\/ ]*(?:[/ ]|$)"));
    test(&PLAIN, text) && !test(&ODD, text) && !test(&ADDRESS, text)
}

/// `On`.
fn parses_with_host(text: &str) -> bool {
    reqwest::Url::parse(text).is_ok_and(|url| has_host(&url))
}

/// `Cn`: an ssh, git, file or scp-like address that does not read as one.
fn malformed_ssh(text: &str) -> bool {
    static OPENING: LazyLock<Regex> = LazyLock::new(|| pattern("(?i)^[a-z+\t\n\r]*:[\t\n\r]*/[\t\n\r]*/"));
    static SSH_OPENING: LazyLock<Regex> = LazyLock::new(|| pattern("(?i)^(?:ssh|git|git\\+ssh|ssh\\+git|file)://$"));
    static WITH_SCHEME: LazyLock<Regex> = LazyLock::new(|| {
        pattern(r"(?i)^(?:[A-Za-z0-9_.~+-]+(?::[^@/?#%\s\[\]]*)?@)?(?:[A-Za-z0-9_](?:[A-Za-z0-9_.-]*[A-Za-z0-9_])?|\[[0-9a-f]*:[0-9a-f.]*:[0-9a-f:.]*\])?(?::[A-Za-z0-9_~-]*)?(?:/|$)")
    });
    static SCP: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)^(?:[A-Za-z0-9_.~+-]+@)?(?:[A-Za-z0-9_](?:[A-Za-z0-9_.-]*[A-Za-z0-9_])?|\[[0-9a-f]*:[0-9a-f.]*:[0-9a-f:.]*\]):"));
    static BRACKET: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)(?:@|%40)(?:\[|%5b)"));
    let trimmed = leading_trimmed(text);
    let opening = OPENING.find(trimmed).ok().flatten().filter(|found| test(&SSH_OPENING, &found.as_str().replace(['\t', '\n', '\r'], "")));
    if opening.is_none() && !is_scp(text) {
        return false;
    }
    let (rest, path) = match opening {
        Some(found) => {
            let rest = &trimmed[found.end()..];
            (rest, &rest[rest.find('/').unwrap_or(0)..])
        }
        None => (text, ""),
    };
    let shape = if opening.is_some() { &*WITH_SCHEME } else { &*SCP };
    !test(shape, rest) || test(&BRACKET, path)
}

/// `Ln`: an scp-like address whose host the shown one no longer opens with.
fn scp_host_moved(text: &str, shown: &str) -> bool {
    static PATHY: LazyLock<Regex> = LazyLock::new(|| pattern("[/?#]"));
    static BAD_BRACKET: LazyLock<Regex> = LazyLock::new(|| pattern(r"[/?#@\\]"));
    let normalized = k(text);
    let Some(colon) = normalized.find(':').filter(|colon| *colon > 0) else { return false };
    let user_host = &normalized[..colon];
    if test(&PATHY, user_host) || text.contains("://") {
        return false;
    }
    let user_end = user_host.rfind('@').map_or(0, |at| at + 1);
    let mut host = user_host[user_end..].to_string();
    let open = normalized.find("@[").map(|at| at + 1).or_else(|| normalized.starts_with('[').then_some(0));
    if let Some(open) = open {
        let close = index_from(&normalized, "]", open);
        let after_close = close.map_or(normalized.as_bytes().first(), |close| normalized.as_bytes().get(close + 1));
        let inside = cut(&normalized, open as isize + 1, close.map_or(-1, |close| close as isize));
        if open != user_end || after_close != Some(&b':') || test(&BAD_BRACKET, inside) {
            return true;
        }
        host = cut(&normalized, open as isize, close.map_or(0, |close| close as isize + 1)).to_string();
    }
    shown != text && shown != REDACTED && !shown.starts_with(&format!("{host}:"))
}

/// `q`: the shown text, unless it or the original reads as another address.
fn checked(original: &str, shown: String) -> String {
    static SSH_SCHEME: LazyLock<Regex> = LazyLock::new(|| pattern("(?i)^(?:ssh|git|git\\+ssh|ssh\\+git|file)://"));
    let suspicious = |text: &str, against: &str| {
        let normalized = k(text);
        malformed_ssh(text)
            || (test(&SSH_SCHEME, &normalized)
                && against != text
                && !against.to_lowercase().starts_with(&normalized[..normalized.find("://").map_or(0, |at| at + 3)].to_lowercase()))
            || (is_scp(text) && (parses_with_host(text) || text.contains(['\t', '\n', '\r']) || scp_host_moved(text, against)))
    };
    if (shown != original && is_scp(&shown) && !is_scp(original)) || suspicious(original, &shown) || suspicious(&shown, &shown) {
        REDACTED.to_string()
    } else {
        shown
    }
}

/// `In`.
fn has_query_or_user_secret(text: &str) -> bool {
    static FTP_OR_WS: LazyLock<Regex> = LazyLock::new(|| pattern("(?i)^(?:ftps?|wss?)$"));
    static HTTP: LazyLock<Regex> = LazyLock::new(|| pattern("(?i)https?$"));
    let normalized = k(text);
    let start = after_scheme(&normalized);
    let has_scheme = start != 0;
    let hash = normalized.find('#');
    if normalized.contains('?') || hash.is_some_and(|hash| has_scheme || index_from(&normalized, "@", hash).is_some()) {
        return true;
    }
    let rest = &normalized[start..];
    let Some(end) = user_end(rest) else { return false };
    let scheme = cut(&normalized, 0, start as isize - 3);
    let user = if test(&FTP_OR_WS, scheme) { rest[..end].trim_start_matches(['/', '\\']) } else { &rest[..end] };
    names_port_or_password(user) || (has_scheme && (test(&HTTP, scheme) || (!user.contains('/') && user_is_secret(scheme))))
}

/// `Dn`.
fn user_part_secret(text: &str) -> bool {
    static QUERY: LazyLock<Regex> = LazyLock::new(|| pattern("[?#]"));
    let trimmed = leading_trimmed(text);
    let scheme_end = trimmed.find("://");
    if scheme_end.is_some() && test(&QUERY, trimmed) {
        return true;
    }
    let address = before(scheme_end.map_or(trimmed, |at| &trimmed[at + 3..]), "/");
    address.rfind('@').is_some_and(|at| names_port_or_password(&address[..at]) || scheme_end.is_some_and(|end| user_is_secret(&trimmed[..end])))
}

/// `lt`.
fn needs_stripping(text: &str) -> bool {
    has_query_or_user_secret(text) || user_part_secret(text)
}

/// `j`: credentials, query and fragment taken off, or `Tx`.
fn stripped(text: &str) -> String {
    static QUERY: LazyLock<Regex> = LazyLock::new(|| pattern("[?#]"));
    static PORT_ONLY: LazyLock<Regex> = LazyLock::new(|| pattern(r"^:[0-9]+/?$"));
    if text.is_empty() {
        return String::new();
    }
    if nests_credentials(text, false) || backslash_credentials(text) || coded_password(text) {
        return REDACTED.into();
    }
    if let Some(mut url) = reqwest::Url::parse(text).ok().filter(has_host) {
        if ((!url.username().is_empty() || url.password().is_some_and(|password| !password.is_empty())) && url_tail(&url).contains('@'))
            || coded_colon_host(&url)
            || misleads(text, &url)
        {
            return REDACTED.into();
        }
        let _ = url.set_username("");
        let _ = url.set_password(None);
        url.set_query(None);
        url.set_fragment(None);
        let shown = url.as_str();
        return shown.strip_suffix('/').unwrap_or(shown).to_string();
    }
    let normalized = k(text);
    let start = after_scheme(&normalized);
    let rest = &normalized[start..];
    let end = user_end(rest);
    let query = search(&QUERY, rest);
    if let (Some(end), Some(query)) = (end, query) {
        if query < end {
            return REDACTED.into();
        }
    }
    let address = end.map_or(rest, |end| &rest[end + 1..]);
    if let Some(query) = search(&QUERY, address) {
        if index_from(address, "@", query).is_some() && (end.is_some() || !path_holds_at(address, query, start != 0)) {
            return REDACTED.into();
        }
    }
    let kept = before(before(end.map_or(normalized.as_str(), |end| &normalized[start + end + 1..]), "?"), "#");
    let host = kept.rfind('@').map_or(kept, |at| &kept[at + 1..]);
    let port_part = if host.starts_with('[') {
        cut(host, host.find(']').map_or(0, |close| close as isize + 1), isize::MAX)
    } else {
        cut(host, host.find(':').map_or(-1, |colon| colon as isize), isize::MAX)
    };
    if is_scp(host) && !is_scp(&normalized) && !test(&PORT_ONLY, port_part) {
        REDACTED.into()
    } else {
        host.to_string()
    }
}

/// `wn`.
fn redacted(text: &str) -> String {
    static USER_SCHEME: LazyLock<Regex> = LazyLock::new(|| pattern("^[^:]*:/"));
    if nests_credentials(text, false) || coded_password(text) {
        return REDACTED.into();
    }
    if is_windows_path(text) {
        let start = if text.starts_with("\\\\?\\") { 4 } else { 0 };
        return index_from(text, "?", start).map_or(text, |at| &text[..at]).to_string();
    }
    if backslash_credentials(text) && !plain_backslash_path(text) {
        return REDACTED.into();
    }
    let Ok(url) = reqwest::Url::parse(text) else {
        return checked(text, if needs_stripping(text) { stripped(text) } else { text.to_string() });
    };
    if !has_host(&url) {
        let strip = !search_of(&url).is_empty() || !hash_of(&url).is_empty() || needs_stripping(text);
        return checked(text, if strip { stripped(text) } else { text.to_string() });
    }
    if misleads(text, &url) {
        return REDACTED.into();
    }
    let user = url.username();
    let secret_user = !user.is_empty() && user_is_secret(url.scheme());
    let no_scheme_user = !user.is_empty() && !test(&USER_SCHEME, &k(text));
    let strip = secret_user
        || no_scheme_user
        || url.password().is_some_and(|password| !password.is_empty())
        || names_port_or_password(user)
        || coded_colon_host(&url)
        || !search_of(&url).is_empty()
        || !hash_of(&url).is_empty();
    checked(text, if strip { stripped(text) } else { text.to_string() })
}

/// `at`: coded `@`, `:` (and `\` off the web schemes) decoded.
fn separators_decoded(text: &str) -> String {
    static CODED: LazyLock<Regex> = LazyLock::new(|| pattern("(?i)%(?:40|3a|5c)"));
    static WEB: LazyLock<Regex> = LazyLock::new(|| pattern("(?i)^(?:https?|wss?|ftp|file):"));
    static WEB_CODE: LazyLock<Regex> = LazyLock::new(|| pattern("(?i)%(40|3a)"));
    static ANY_CODE: LazyLock<Regex> = LazyLock::new(|| pattern("(?i)%(40|3a|5c)"));
    let normalized = k(text);
    if !test(&CODED, &normalized) {
        return text.to_string();
    }
    let codes = if test(&WEB, &normalized) { &*WEB_CODE } else { &*ANY_CODE };
    codes.replace_all(&normalized, |found: &fancy_regex::Captures| char::from(u8::from_str_radix(&found[1], 16).unwrap_or(0)).to_string()).into_owned()
}

/// `g_` = `ke(e, wn, Tx)`: shown only where decoding its coded separators
/// shows the same.
fn display(text: &str) -> String {
    let shown = redacted(text);
    let decoded = separators_decoded(text);
    if shown == REDACTED || decoded == text {
        return shown;
    }
    if separators_decoded(&shown) == redacted(&decoded) { shown } else { REDACTED.into() }
}

/// `dwr` as the engine's own detection answers it (`KPn`: `dwr(R ?? "") ||
/// null`): `None` where it could show a password, or nothing is left.
pub(super) fn remote(url: &str) -> Option<String> {
    settled_remote(url).filter(|shown| !shown.is_empty())
}

/// `dwr` on what a `vcs.detect` hook answers as `remote` (`MI.settle`):
/// `None` (null) where it could show a password; an empty text stays for
/// the answer's check to refuse.
pub(super) fn settled_remote(url: &str) -> Option<String> {
    static SCHEME: LazyLock<Regex> = LazyLock::new(|| pattern("(?i)^[a-z][a-z0-9+.-]*://"));
    let shown = if test(&SCHEME, url) {
        display(url)
    } else {
        match url.rfind('@') {
            Some(at) if last_index_to(url, ":", at as isize).is_some() => url[at + 1..].to_string(),
            _ => url.to_string(),
        }
    };
    (shown != REDACTED).then_some(shown)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_web_remote_loses_its_credentials_query_and_fragment() {
        assert_eq!(remote("https://user:token@github.com/a/b.git").as_deref(), Some("https://github.com/a/b.git"));
        assert_eq!(remote("https://github.com/a/b.git?token=x#top").as_deref(), Some("https://github.com/a/b.git"));
        assert_eq!(remote("https://x-access-token@github.com/a/b").as_deref(), Some("https://github.com/a/b"));
        assert_eq!(remote("https://github.com/a/b.git").as_deref(), Some("https://github.com/a/b.git"));
    }

    #[test]
    fn a_remote_that_could_still_show_a_password_is_none() {
        assert_eq!(remote("https://user:pass@host/p@x"), None);
        assert_eq!(remote("https://user@host/a?next=https://u:p@evil/"), None);
        assert_eq!(remote("ssh://git:secret%40x@github.com/a/b.git"), None);
        assert_eq!(remote(""), None);
    }

    #[test]
    fn an_ssh_user_name_is_kept_as_git_has_it() {
        assert_eq!(remote("ssh://git@github.com/a/b.git").as_deref(), Some("ssh://git@github.com/a/b.git"));
        assert_eq!(remote("git@github.com:a/b.git").as_deref(), Some("git@github.com:a/b.git"));
        assert_eq!(remote("user:pw@host:a/b").as_deref(), Some("host:a/b"));
        assert_eq!(remote("ssl:perforce:1666").as_deref(), Some("ssl:perforce:1666"));
        assert_eq!(remote("/srv/git/repo.git").as_deref(), Some("/srv/git/repo.git"));
    }

    #[test]
    fn a_hook_answer_that_leaves_nothing_settles_empty_for_the_check() {
        assert_eq!(settled_remote("https://user:pass@host/p@x"), None);
        assert_eq!(settled_remote("").as_deref(), Some(""));
        assert_eq!(settled_remote("not a url at all").as_deref(), Some("not a url at all"));
    }
}
