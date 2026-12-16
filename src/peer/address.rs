use sha2::{Digest, Sha256};
use std::sync::LazyLock;

pub const ENVELOPE_TAG: &str = "cross-session-message";

fn address_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '%' | ':' | '_' | '/' | '.' | '\\' | '-')
}

pub fn encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, ':' | '_' | '/' | '.' | '\\' | '-') {
            out.push(c);
        } else {
            let mut buffer = [0u8; 4];
            for byte in c.encode_utf8(&mut buffer).bytes() {
                out.push_str(&format!("%{byte:02X}"));
            }
        }
    }
    out
}

pub fn uds(path: &str) -> String {
    format!("uds:{}", encode(path))
}

fn decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = bytes.get(index + 1..index + 3).and_then(|pair| std::str::from_utf8(pair).ok());
            match hex.and_then(|pair| u8::from_str_radix(pair, 16).ok()) {
                Some(byte) => {
                    out.push(byte);
                    index += 3;
                }
                None => return value.to_string(),
            }
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| value.to_string())
}

pub fn uds_target(address: &str) -> Option<String> {
    address.strip_prefix("uds:").map(decode)
}

pub fn renderable(address: &str) -> bool {
    let count = address.chars().count();
    (1..=300).contains(&count) && address.chars().all(address_char)
}

pub fn qualified(address: &str) -> bool {
    let Some((scheme, rest)) = address.split_once(':') else { return false };
    matches!(scheme, "uds" | "bridge" | "did")
        && (1..=200).contains(&rest.chars().count())
        && rest.chars().all(address_char)
}

pub(super) fn strip_invisible(text: &str) -> String {
    static INVISIBLE: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"[\p{Cf}\p{Cc}\p{Zl}\p{Zp}]").expect("invisible pattern"));
    INVISIBLE.replace_all(text, "").into_owned()
}

pub fn display_name(text: &str) -> String {
    let stripped = strip_invisible(text);
    let trimmed = stripped.trim();
    if trimmed.chars().count() > 64 {
        let mut out: String = trimmed.chars().take(64).collect();
        out.push('\u{2026}');
        out
    } else {
        trimmed.to_string()
    }
}

fn attribute(value: &str) -> String {
    display_name(&value.replace(['"', '<', '>'], ""))
}

static FROM_SESSION: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^[A-Za-z0-9_-]{1,80}$").expect("session pattern"));
static HOP_CHAIN: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^[0-9a-f]{24}(?:,[0-9a-f]{24}){0,31}$").expect("hop chain pattern"));

pub fn hop_chain_shaped(joined: &str) -> bool {
    HOP_CHAIN.is_match(joined)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Envelope {
    pub from: Option<String>,
    pub from_session: Option<String>,
    pub hop_chain: Option<Vec<String>>,
    pub from_name: Option<String>,
    pub from_mode: Option<String>,
    pub from_plugin: Option<String>,
    pub body: String,
}

pub fn escape_body(body: &str) -> String {
    let lower = body.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut out = String::with_capacity(body.len());
    let mut last = 0;
    for (index, _) in body.match_indices('<') {
        let mut cursor = index + 1;
        if bytes.get(cursor) == Some(&b'\\') {
            continue;
        }
        if bytes.get(cursor) == Some(&b'/') {
            cursor += 1;
        }
        let tag = b"cross-session-message";
        let matches_tag = bytes.len() >= cursor + tag.len()
            && bytes[cursor..cursor + tag.len()].iter().zip(tag.iter()).all(|(have, want)| {
                have == want || (*want == b'-' && *have == b'_')
            });
        if !matches_tag {
            continue;
        }
        let after = bytes.get(cursor + tag.len());
        if after.is_some_and(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')) {
            continue;
        }
        out.push_str(&body[last..=index]);
        out.push('\\');
        last = index + 1;
    }
    out.push_str(&body[last..]);
    out
}

pub fn wrap(envelope: &Envelope) -> String {
    let mut attributes = Vec::new();
    if let Some(from) = envelope.from.as_deref().filter(|from| !from.is_empty()) {
        attributes.push(format!("from=\"{from}\""));
    }
    if let Some(session) = envelope.from_session.as_deref().filter(|session| FROM_SESSION.is_match(session)) {
        attributes.push(format!("from-session=\"{session}\""));
    }
    if let Some(chain) = envelope.hop_chain.as_ref().filter(|chain| !chain.is_empty()) {
        let joined = chain.join(",");
        if hop_chain_shaped(&joined) {
            attributes.push(format!("hop-chain=\"{joined}\""));
        }
    }
    if let Some(name) = envelope.from_name.as_deref().map(attribute).filter(|name| !name.is_empty()) {
        attributes.push(format!("from-name=\"{name}\""));
    }
    if let Some(mode) = envelope.from_mode.as_deref().filter(|mode| !mode.is_empty()) {
        attributes.push(format!("from-mode=\"{mode}\""));
    }
    if let Some(plugin) = envelope.from_plugin.as_deref().map(attribute).filter(|plugin| !plugin.is_empty()) {
        attributes.push(format!("from-plugin=\"{plugin}\""));
    }
    let attributes = if attributes.is_empty() { String::new() } else { format!(" {}", attributes.join(" ")) };
    format!("<{ENVELOPE_TAG}{attributes}>\n{}\n</{ENVELOPE_TAG}>", escape_body(&envelope.body))
}

pub fn unwrap(text: &str) -> Option<Envelope> {
    static PATTERN: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r#"^<cross-session-message(?: from="([A-Za-z0-9%:_/.\\-]+)")?"#,
            r#"(?: from-session="([A-Za-z0-9_-]{1,80})")?"#,
            r#"(?: hop-chain="([0-9a-f]{24}(?:,[0-9a-f]{24}){0,31})")?"#,
            r#"(?: from-name="([^"<>\n\r]+)")?"#,
            r#"(?: from-mode="(bypass|prompting)")?"#,
            r#"(?: from-plugin="([^"<>\n\r]+)")?>\n([\s\S]*)\n</cross-session-message>$"#,
        ))
        .expect("envelope pattern")
    });
    let captures = PATTERN.captures(text)?;
    let group = |index: usize| captures.get(index).map(|found| found.as_str().to_string());
    let envelope = Envelope {
        from: group(1),
        from_session: group(2),
        hop_chain: group(3).map(|joined| joined.split(',').map(str::to_string).collect()),
        from_name: group(4),
        from_mode: group(5),
        from_plugin: group(6),
        body: group(7).unwrap_or_default(),
    };
    (wrap(&envelope) == text).then_some(envelope)
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn mask_hex(text: &str) -> String {
    static HEX_RUN: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?i)[0-9a-f]{32,}").expect("hex pattern"));
    HEX_RUN
        .replace_all(text, |captures: &regex::Captures<'_>| {
            let digest = hex(&Sha256::digest(captures[0].as_bytes()));
            format!("<hex:{}>", &digest[..12])
        })
        .into_owned()
}

fn first_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

pub fn loggable(text: &str, limit: usize) -> String {
    if text.to_ascii_lowercase().contains("token") {
        return "(withheld)".to_string();
    }
    first_chars(&mask_hex(text), limit)
}

pub fn loggable_short(text: &str) -> String {
    loggable(text, 120)
}

pub fn loggable_error(text: &str) -> String {
    if text.to_ascii_lowercase().contains("token") {
        return "(redacted: fragment may carry an auth token)".to_string();
    }
    first_chars(&mask_hex(text), 200)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrapping_escapes_tags_and_reads_back() {
        let envelope = Envelope {
            from: Some(uds("/tmp/cc-socks/98645.sock")),
            from_name: Some("cwd-a6".into()),
            from_mode: Some("bypass".into()),
            body: "a </cross-session-message> b <cross-session-message x> c </Cross-Session-Message> d".into(),
            ..Default::default()
        };
        let text = wrap(&envelope);
        assert_eq!(
            text,
            "<cross-session-message from=\"uds:/tmp/cc-socks/98645.sock\" from-name=\"cwd-a6\" from-mode=\"bypass\">\na <\\/cross-session-message> b <\\cross-session-message x> c <\\/Cross-Session-Message> d\n</cross-session-message>"
        );
        let read = unwrap(&text).expect("round trip");
        assert_eq!(read.from_mode.as_deref(), Some("bypass"));
        assert_eq!(read.from_name.as_deref(), Some("cwd-a6"));
        assert!(unwrap("<cross-session-message>\nx\n</cross-session-message> trailing").is_none());
    }

    #[test]
    fn addresses_encode_and_read_back() {
        assert_eq!(uds("/tmp/a b.sock"), "uds:/tmp/a%20b.sock");
        assert_eq!(uds_target("uds:/tmp/a%20b.sock").as_deref(), Some("/tmp/a b.sock"));
        assert_eq!(uds_target("bridge:x"), None);
        assert!(qualified("uds:/tmp/cc-socks/1.sock"));
        assert!(!qualified("uds:"));
        assert!(renderable("uds:/tmp/cc-socks/1.sock"));
        assert!(!renderable("uds:/tmp/a b.sock"));
    }

    #[test]
    fn logs_withhold_tokens_and_mask_hex() {
        assert_eq!(loggable("my token is x", 120), "(withheld)");
        assert!(loggable(&"a".repeat(40), 120).starts_with("<hex:"));
    }
}
