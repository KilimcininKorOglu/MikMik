use crate::util::ValueExt;
use serde_json::Value;

use super::ServerConfig;

const REDACTED: &str = "[redacted]";
const NO_ENDPOINT: &str = "[mcp-endpoint]";
const SHORTEST: usize = 4;
const CUT: usize = 2000 + 512;
const ROUNDS: usize = 32;
const ROUND_BUDGET: usize = 262_144;
const REREAD_BUDGET: usize = 131_072;
const LONGEST_READ: usize = 8192;
const MOST_MATCHES: usize = 65_536;
const FAILED: &str = "[mcp error detail unavailable: redaction failed]";

pub(crate) fn refusal_message(body: &str) -> Option<String> {
    let payload = body.split('\n').map(|line| line.strip_suffix('\r').unwrap_or(line)).find(|line| line.starts_with("data:"))
        .map_or(body, |line| &line[5..]);
    let value: Value = serde_json::from_str(payload.trim()).ok()?;
    if value.str_at("jsonrpc") != Some("2.0") {
        return None;
    }
    match value.get("id") {
        None | Some(Value::Null | Value::String(_)) => {}
        Some(Value::Number(number)) if number.is_i64() || number.is_u64() => {}
        Some(_) => return None,
    }
    let error = value.get("error")?;
    error.get("code").filter(|code| code.is_i64())?;
    error.get("message")?.as_str().map(str::to_string)
}

struct Needles {
    found: Vec<(String, String)>,
    spent: usize,
    read: std::collections::HashMap<String, String>,
    failed: bool,
}

impl Needles {
    fn new() -> Self {
        Needles { found: Vec::new(), spent: 0, read: std::collections::HashMap::new(), failed: false }
    }

    fn decoded(&mut self, text: &str) -> Option<String> {
        let mut current = text.to_string();
        let mut read = 0;
        for round in 0..=ROUNDS {
            let length = utf16_len(&current);
            read += length;
            if round > 0 {
                self.spent += length;
            }
            if read > ROUND_BUDGET || self.spent > REREAD_BUDGET {
                break;
            }
            let next = crate::unicode_norm::nfkc(&percent_decode(&repaired(&current)));
            if next == current {
                return Some(current);
            }
            current = next;
        }
        self.failed = true;
        None
    }

    fn matchable(&mut self, value: &str) -> String {
        if let Some(read) = self.read.get(value) {
            return read.clone();
        }
        let read: String = self.decoded(value).unwrap_or_default().chars().filter(|c| !hidden(*c)).map(unmarked).collect();
        self.read.insert(value.to_string(), read.clone());
        read
    }

    fn add(&mut self, needle: &str, replacement: &str) {
        let needle = self.matchable(needle);
        if needle.chars().count() < SHORTEST || replacement != REDACTED && replacement.contains(&needle) {
            return;
        }
        self.found.push((needle, replacement.to_string()));
    }

    fn secret(&mut self, value: &str, shown: &str) {
        let read = self.matchable(value);
        if read.is_empty() || shown.contains(&read) || read.trim().is_empty() {
            return;
        }
        self.add(value, REDACTED);
    }

    fn value(&mut self, value: &str, shown: &str) {
        if value.is_empty() {
            return;
        }
        self.secret(value, shown);
        if value.contains('+') {
            self.secret(&value.replace('+', " "), shown);
        }
        if value.contains(' ') {
            self.secret(&value.replace(' ', "+"), shown);
        }
        for spelling in [value.to_string(), value.replace('+', " ")] {
            let words: Vec<&str> = spelling.split_whitespace().collect();
            if words.len() > 1 {
                for word in words {
                    self.secret(word, shown);
                }
            }
        }
    }

    fn address(&mut self, url: &str, shown: &str) {
        self.add(url, shown);
        let Ok(parsed) = reqwest::Url::parse(url) else { return };
        self.add(parsed.as_str(), shown);
        let origin = parsed.origin().ascii_serialization();
        if origin != "null" {
            self.add(&origin, shown);
        }
        if let Some(host) = parsed.host_str() {
            let host_port = parsed.port().map_or_else(|| host.to_string(), |port| format!("{host}:{port}"));
            self.add(&host_port, shown);
            self.add(host, shown);
            let bare = host.trim_start_matches('[').trim_end_matches(']');
            if bare != host {
                self.add(bare, shown);
            }
        }
        let decode = |text: &str| percent_decode(text);
        self.value(&decode(parsed.username()), shown);
        self.value(&decode(parsed.password().unwrap_or_default()), shown);
        let path = parsed.path();
        if path != "/" {
            self.secret(path, shown);
        }
        for segment in path.split('/') {
            self.value(segment, shown);
        }
        if let Some(query) = parsed.query() {
            self.secret(&format!("?{query}"), shown);
            for (key, value) in parsed.query_pairs() {
                self.value(&key, shown);
                self.value(&value, shown);
            }
            for part in query.split('&') {
                match part.split_once('=') {
                    Some((key, value)) => {
                        self.value(key, shown);
                        self.value(value, shown);
                    }
                    None => self.value(part, shown),
                }
            }
        }
    }
}

pub(crate) fn config_text(config: &ServerConfig, text: &str) -> String {
    redacted(config, text).unwrap_or_else(|| FAILED.to_string())
}

fn redacted(config: &ServerConfig, text: &str) -> Option<String> {
    let endpoint = config.url.as_deref().and_then(|url| reqwest::Url::parse(url).ok())
        .map(|url| url.origin().ascii_serialization())
        .filter(|origin| origin != "null")
        .unwrap_or_else(|| NO_ENDPOINT.to_string());
    let mut needles = Needles::new();
    let long = utf16_len(text) > CUT;
    let read = if long {
        let read = needles.decoded(&without_escape_tail(&cut_utf16(text, CUT)))?;
        without_escape_tail(&read).trim_end_matches('\u{FFFD}').to_string()
    } else {
        needles.decoded(text)?
    };
    if utf16_len(&read) > LONGEST_READ {
        return None;
    }
    if let Some(url) = config.url.as_deref() {
        needles.address(url, &endpoint);
    }
    if let Some(metadata) = config.extra.get("oauth").and_then(|oauth| oauth.get("authServerMetadataUrl")).and_then(Value::as_str) {
        let shown = reqwest::Url::parse(metadata).ok().map(|url| url.origin().ascii_serialization())
            .filter(|origin| origin != "null").unwrap_or_else(|| REDACTED.to_string());
        needles.address(metadata, &shown);
    }
    for arg in &config.args {
        needles.value(arg, &endpoint);
    }
    for value in config.headers.values().chain(config.env.values()) {
        needles.value(value, &endpoint);
    }
    if let Some(token) = config.extra.str_at("authToken") {
        needles.value(token, &endpoint);
    }
    if needles.failed {
        return None;
    }
    replace(text, &read, long, needles.found)
}

fn utf16_len(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

fn cut_utf16(text: &str, units: usize) -> String {
    let mut used = 0;
    text.chars().take_while(|c| {
        used += c.len_utf16();
        used <= units
    }).collect()
}

fn without_escape_tail(text: &str) -> String {
    static TAIL: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"%[%0-9A-Fa-f]{0,11}$").expect("static regex"));
    TAIL.replace(text, "").into_owned()
}

fn repaired(text: &str) -> String {
    if !text.contains('%') {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < chars.len() {
        if chars[at] != '%' {
            out.push(chars[at]);
            at += 1;
            continue;
        }
        let mut digits = String::new();
        let mut next = at + 1;
        let mut skipped = false;
        while next < chars.len() && digits.len() < 2 {
            let c = chars[next];
            if c.is_ascii_hexdigit() {
                digits.push(c);
            } else if hidden(c) || is_mark(c) {
                skipped = true;
            } else {
                break;
            }
            next += 1;
        }
        out.push('%');
        if digits.len() == 2 && skipped {
            out.push_str(&digits);
            at = next;
        } else {
            at += 1;
        }
    }
    out
}

fn hidden(c: char) -> bool {
    static HIDDEN: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^(?:[\p{Cc}\p{Cf}\p{Zl}\p{Zp}\p{Default_Ignorable_Code_Point}\x{2800}]|[\p{Zs}&&[^ ]])$").expect("static regex")
    });
    c != '\n' && c != '\t' && HIDDEN.is_match(c.encode_utf8(&mut [0; 4]))
}

static MARK: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"\p{M}").expect("static regex"));

fn is_mark(c: char) -> bool {
    MARK.is_match(c.encode_utf8(&mut [0; 4]))
}

fn unmarked(c: char) -> String {
    let split = crate::unicode_norm::nfd(c.encode_utf8(&mut [0; 4]));
    if MARK.is_match(&split) { MARK.replace_all(&split, "").into_owned() } else { c.to_string() }
}

fn starts_a_needle(tail: &[char], needles: &[&Vec<char>]) -> bool {
    for needle in needles {
        if needle.len() <= tail.len() {
            return false;
        }
        if needle.starts_with(tail) {
            return true;
        }
    }
    false
}

fn replace(text: &str, read: &str, long: bool, mut found: Vec<(String, String)>) -> Option<String> {
    let read: Vec<char> = read.chars().collect();
    let shown: Vec<char> = read.iter().map(|c| if hidden(*c) { ' ' } else { *c }).collect();
    if found.is_empty() {
        return Some(if long { shown.iter().collect::<String>() + "\u{2026}" } else { text.to_string() });
    }
    found.sort_by(|a, b| b.0.chars().count().cmp(&a.0.chars().count()));
    let longest = found[0].0.chars().count();
    // One replacement per needle, a shown address winning over `[redacted]`.
    let mut needles: Vec<(Vec<char>, String)> = Vec::new();
    for (needle, replacement) in found {
        let folded: Vec<char> = fold(&needle);
        match needles.iter_mut().find(|(held, _)| *held == folded) {
            Some(held) if held.1 == REDACTED && replacement != REDACTED => held.1 = replacement,
            Some(_) => {}
            None => needles.push((folded, replacement)),
        }
    }
    // The matched text, each of its characters with the shown one it came from.
    let mut folded = Vec::new();
    let mut origin = Vec::new();
    for (at, c) in read.iter().enumerate() {
        if hidden(*c) {
            continue;
        }
        for kept in unmarked(*c).chars() {
            folded.push(fold_char(kept));
            origin.push(at);
        }
    }
    let mut ends = vec![0usize; shown.len()];
    let mut replacements: Vec<Option<&str>> = vec![None; shown.len()];
    let mut matches = 0;
    for (needle, replacement) in &needles {
        if needle.is_empty() || needle.len() > folded.len() {
            continue;
        }
        for start in 0..=folded.len() - needle.len() {
            if folded[start..start + needle.len()] != needle[..] {
                continue;
            }
            matches += 1;
            if matches > MOST_MATCHES {
                return None;
            }
            let (first, last) = (origin[start], origin[start + needle.len() - 1] + 1);
            if last > ends[first] {
                ends[first] = last;
                replacements[first] = Some(replacement);
            }
        }
    }
    // A long text stops before a trailing escape or replacement character
    // among its last twelve, then before a tail that starts a needle.
    let mut cut = folded.len();
    if long {
        let mut back = cut;
        while back > 0 && cut - back < 12 && matches!(folded[back - 1], '%' | '\u{FFFD}' | '0'..='9' | 'A'..='F' | 'a'..='f') {
            back -= 1;
        }
        if let Some(at) = (back..cut).find(|&at| matches!(folded[at], '%' | '\u{FFFD}')) {
            cut = at;
        }
        let mut by_length: Vec<&Vec<char>> = Vec::new();
        for (needle, _) in &needles {
            if !by_length.contains(&needle) {
                by_length.push(needle);
            }
        }
        by_length.sort_by(|a, b| b.len().cmp(&a.len()));
        let from = cut.saturating_sub(longest.saturating_sub(1));
        if let Some(at) = (from..cut).find(|&at| starts_a_needle(&folded[at..cut], &by_length)) {
            cut = at;
        }
    }
    let shown_cut = origin.get(cut).copied().unwrap_or(shown.len());
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < shown_cut {
        if ends[at] == 0 {
            out.push(shown[at]);
            at += 1;
            continue;
        }
        let mut end = ends[at];
        let mut next = at + 1;
        while next < end {
            end = end.max(ends[next]);
            next += 1;
        }
        out.push_str(replacements[at].unwrap_or_default());
        at = end;
    }
    if long {
        out.push('\u{2026}');
    }
    Some(out)
}

fn fold_char(c: char) -> char {
    let mut upper = c.to_uppercase();
    match (upper.next(), upper.next()) {
        (Some(single), None) => single,
        _ => c,
    }
}

fn fold(text: &str) -> Vec<char> {
    text.chars().map(fold_char).collect()
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let hex = |b: u8| (b as char).to_digit(16);
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%' && at + 2 < bytes.len() {
            if let (Some(high), Some(low)) = (hex(bytes[at + 1]), hex(bytes[at + 2])) {
                out.push((high * 16 + low) as u8);
                at += 3;
                continue;
            }
        }
        out.push(bytes[at]);
        at += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_refusal_body_gives_its_json_rpc_error_message() {
        assert_eq!(refusal_message(r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32001,"message":"Account suspended"}}"#).as_deref(), Some("Account suspended"));
        assert_eq!(refusal_message("event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{\"code\":-1,\"message\":\"no\"}}\n\n").as_deref(), Some("no"));
        assert_eq!(refusal_message(r#"{"error":{"code":1,"message":"x"}}"#), None);
        assert_eq!(refusal_message(r#"{"jsonrpc":"2.0","error":{"code":1.5,"message":"x"}}"#), None);
        assert_eq!(refusal_message("Forbidden"), None);
    }

    #[test]
    fn the_servers_own_secrets_are_taken_out_of_what_it_says() {
        let config = ServerConfig {
            kind: Some("http".into()),
            url: Some("https://user:hunter22@mcp.example.com/tenant-4242/mcp?key=s3cr3tKEY".into()),
            headers: [("X-Api-Key".to_string(), "abcd-efgh".to_string())].into(),
            ..ServerConfig::default()
        };
        let text = "Denied for https://user:hunter22@mcp.example.com/tenant-4242/mcp?key=s3cr3tKEY: key S3CR3TKEY or ABCD-EFGH (tenant-4242)";
        assert_eq!(
            config_text(&config, text),
            "Denied for https://mcp.example.com: key [redacted] or [redacted] ([redacted])"
        );
        assert_eq!(config_text(&config, "Account suspended"), "Account suspended");
        let bare = ServerConfig { extra: [("authToken".to_string(), json!("tok-123456"))].into(), ..ServerConfig::default() };
        assert_eq!(config_text(&bare, "bad token tok-123456"), "bad token [redacted]");
        let header = ServerConfig { headers: [("Authorization".to_string(), "s3cret-token".to_string())].into(), ..ServerConfig::default() };
        assert_eq!(
            config_text(&header, "got s3cr%65t-tok\u{200b}en and s\u{0301}3cret-token"),
            "got [redacted] and [redacted]"
        );
        assert_eq!(config_text(&header, "a\u{200b}b"), "a b");
    }

    #[test]
    fn an_escape_split_by_invisible_characters_is_repaired_and_long_text_is_cut() {
        let header = ServerConfig { headers: [("Authorization".to_string(), "s3cret-token".to_string())].into(), ..ServerConfig::default() };
        assert_eq!(config_text(&header, "got s3cr%6\u{200b}5t-token"), "got [redacted]");
        assert_eq!(config_text(&header, "got s3cr%6\u{0301}5t-token"), "got [redacted]");
        assert_eq!(config_text(&header, "line\ns3cret-token"), "line\n[redacted]");
        let a = "a".repeat(2505);
        assert_eq!(config_text(&header, &format!("{a}s3cret-token and more")), format!("{a}\u{2026}"));
        let b = "b".repeat(2510);
        assert_eq!(config_text(&header, &format!("{b}%41rest")), format!("{b}\u{2026}"));
        assert_eq!(config_text(&ServerConfig::default(), &format!("{b}%41rest")), format!("{b}\u{2026}"));
        assert_eq!(config_text(&header, &"\u{FDFA}".repeat(500)), FAILED);
    }
}
