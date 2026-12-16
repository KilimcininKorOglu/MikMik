#[derive(Clone, Debug, PartialEq)]
pub enum Ip {
    V4([u32; 4]),
    V6([u32; 8], Option<String>),
}

impl Ip {
    fn loopback_or_unspecified(&self) -> bool {
        match self {
            Ip::V4(octets) => octets[0] == 127 || octets[0] == 0,
            Ip::V6(parts, _) => leading_zeros(parts) >= 7 && parts[7] <= 1,
        }
    }

    fn mapped_v4(&self) -> Option<Ip> {
        match self {
            Ip::V6(parts, _) if leading_zeros(parts) == 5 && parts[5] == 0xffff => {
                Some(Ip::V4([parts[6] >> 8, parts[6] & 255, parts[7] >> 8, parts[7] & 255]))
            }
            _ => None,
        }
    }

    fn address(&self) -> String {
        match self {
            Ip::V4(octets) => octets.iter().map(u32::to_string).collect::<Vec<_>>().join("."),
            Ip::V6(parts, zone) => {
                let end = if zone.is_none() { 8 } else { 7 };
                let hex = |parts: &[u32]| parts.iter().map(|part| format!("{part:x}")).collect::<Vec<_>>().join(":");
                match parts.iter().position(|part| *part == 0).filter(|first| *first < end) {
                    None => hex(parts),
                    Some(first) => {
                        let mut after = first + 1;
                        while after < end && parts[after] == 0 {
                            after += 1;
                        }
                        format!("{}::{}", hex(&parts[..first]), hex(&parts[after..]))
                    }
                }
            }
        }
    }
}

fn leading_zeros(parts: &[u32; 8]) -> usize {
    parts.iter().position(|part| *part != 0).unwrap_or(parts.len())
}

fn part_number(text: &str, octal: bool) -> f64 {
    let bytes = text.as_bytes();
    let prefixed = bytes.len() > 2 && bytes[0] == b'0' && matches!(bytes[1], b'x' | b'X');
    let is_hex = prefixed && bytes[2..].iter().all(u8::is_ascii_hexdigit);
    let is_decimal = !bytes.is_empty() && bytes.iter().all(u8::is_ascii_digit);
    if !is_hex && !is_decimal {
        return f64::INFINITY;
    }
    if octal && bytes[0] == b'0' && bytes.get(1) != Some(&b'x') {
        let digits: String = text.chars().take_while(|c| c.is_digit(8)).collect();
        return parse_digits(&digits, 8);
    }
    if is_hex {
        return parse_digits(&text[2..], 16);
    }
    parse_digits(text, 10)
}

fn parse_digits(digits: &str, radix: u32) -> f64 {
    if digits.is_empty() {
        return f64::NAN;
    }
    digits.chars().fold(0.0, |total, c| total * f64::from(radix) + f64::from(c.to_digit(radix).unwrap_or(0)))
}

fn dotted(text: &str, octal: bool) -> Option<[u32; 4]> {
    let parts: Vec<f64> = text.splitn(5, '.').map(|part| part_number(part, octal)).collect();
    if parts.len() != 4 || !parts.iter().all(|part| *part <= 255.0) {
        return None;
    }
    Some([parts[0] as u32, parts[1] as u32, parts[2] as u32, parts[3] as u32])
}

fn groups(text: &str) -> Option<[u32; 8]> {
    let split = |text: &str| -> Vec<Option<String>> {
        if text.is_empty() {
            Vec::new()
        } else {
            text.split(':').take(9).map(|part| Some(part.to_string())).collect()
        }
    };
    let tokens: Vec<Option<String>> = match text.find("::") {
        None => text.strip_suffix(':').unwrap_or(text).split(':').take(9).map(|part| Some(part.to_string())).collect(),
        Some(at) => {
            let mut tokens = split(&text[..at]);
            tokens.push(None);
            tokens.extend(split(&text[at + 2..]));
            tokens
        }
    };
    let mut parts = Vec::with_capacity(8);
    for token in &tokens {
        match token {
            None => {
                for _ in tokens.len()..=8 {
                    parts.push(0);
                }
            }
            Some(token) => {
                let value = if !token.is_empty() && token.bytes().all(|b| b.is_ascii_hexdigit()) {
                    u64::from_str_radix(token, 16).unwrap_or(u64::MAX)
                } else {
                    u64::MAX
                };
                if value > 65535 {
                    return None;
                }
                parts.push(value as u32);
            }
        }
    }
    parts.try_into().ok()
}

pub fn parse(text: &str) -> Option<Ip> {
    if !text.contains(':') {
        if text.contains('.') {
            return dotted(text, true).map(Ip::V4);
        }
        let whole = part_number(text, true);
        if whole > 4294967295.0 || whole.is_nan() {
            return None;
        }
        let whole = whole as u32;
        return Some(Ip::V4([whole >> 24 & 255, whole >> 16 & 255, whole >> 8 & 255, whole & 255]));
    }
    let (address, zone) = match text.find('%') {
        Some(at) => (&text[..at], Some(&text[at + 1..])),
        None => (text, None),
    };
    if let Some(zone) = zone {
        if zone.is_empty() || !zone.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-')) {
            return None;
        }
    }
    let zone = zone.map(str::to_string);
    if !address.contains('.') {
        return groups(address).map(|parts| Ip::V6(parts, zone));
    }
    let tail = address.rfind(':').map_or(0, |at| at + 1);
    let mut parts = groups(&format!("{}0:0", &address[..tail]))?;
    let octets = dotted(&address[tail..], false)?;
    parts[6] = octets[0] << 8 | octets[1];
    parts[7] = octets[2] << 8 | octets[3];
    Some(Ip::V6(parts, zone))
}

pub fn cidr_ok(text: &str) -> bool {
    match text.find('/') {
        None => parse(text).is_some(),
        Some(at) => {
            let bits = &text[at + 1..];
            let Some(address) = parse(&text[..at]) else { return false };
            let limit = if matches!(address, Ip::V4(_)) { 32 } else { 128 };
            !bits.is_empty() && bits.bytes().all(|b| b.is_ascii_digit()) && bits.parse::<u64>().is_ok_and(|bits| bits <= limit)
        }
    }
}

pub type Range = (Ip, u32);

impl Ip {
    pub fn text(&self) -> String {
        match self {
            Ip::V6(_, Some(zone)) => format!("{}%{zone}", self.address()),
            _ => self.address(),
        }
    }

    fn matches(&self, range: &Ip, bits: u32) -> bool {
        let (mine, theirs, width): (&[u32], &[u32], u32) = match (self, range) {
            (Ip::V4(left), Ip::V4(right)) => (left, right, 8),
            (Ip::V6(left, _), Ip::V6(right, _)) => (left, right, 16),
            _ => return false,
        };
        let mut left = bits as i64;
        let mut index = 0;
        while left > 0 {
            let shift = (width as i64 - left).max(0) as u32;
            if (mine[index] ^ theirs[index]) >> shift != 0 {
                return false;
            }
            index += 1;
            left -= width as i64;
        }
        true
    }
}

pub fn range(text: &str) -> Option<Range> {
    if let Some(at) = text.find('/') {
        let address = parse(&text[..at])?;
        let bits_text = &text[at + 1..];
        if bits_text.is_empty() || !bits_text.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let bits: u32 = bits_text.parse().ok()?;
        if bits > if matches!(address, Ip::V4(_)) { 32 } else { 128 } {
            return None;
        }
        return match address.mapped_v4().filter(|_| bits >= 96) {
            Some(v4) => Some((v4, bits - 96)),
            None => Some((address, bits)),
        };
    }
    let address = parse(text)?;
    let address = address.mapped_v4().unwrap_or(address);
    let bits = if matches!(address, Ip::V4(_)) { 32 } else { 128 };
    Some((address, bits))
}

pub fn ranges(entries: &[String]) -> Vec<Range> {
    entries.iter().filter_map(|entry| range(entry)).collect()
}

pub fn client_address(text: &str) -> Option<Ip> {
    let ip = parse(text)?;
    Some(ip.mapped_v4().unwrap_or(ip))
}

pub fn in_ranges(ip: &Ip, ranges: &[Range]) -> bool {
    ranges.iter().any(|(range, bits)| ip.matches(range, *bits))
}

pub fn listed(address: Option<&str>, ranges: &[Range]) -> bool {
    let Some(address) = address.filter(|_| !ranges.is_empty()) else { return false };
    client_address(address).is_some_and(|ip| in_ranges(&ip, ranges))
}

fn strip_port(hop: &str) -> &str {
    if let Some(colon) = hop.rfind(':') {
        let (host, port) = (&hop[..colon], &hop[colon + 1..]);
        let dotted = host.split('.').count() == 4 && host.split('.').all(|part| (1..=3).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_digit()));
        if dotted && (1..=5).contains(&port.len()) && port.bytes().all(|b| b.is_ascii_digit()) {
            return host;
        }
    }
    if let Some(inner) = hop.strip_prefix('[') {
        if let Some(close) = inner.find(']') {
            let rest = &inner[close + 1..];
            let port_ok = rest.is_empty() || rest.strip_prefix(':').is_some_and(|port| (1..=5).contains(&port.len()) && port.bytes().all(|b| b.is_ascii_digit()));
            if close > 0 && port_ok {
                return &inner[..close];
            }
        }
    }
    hop
}

pub fn client_ip(peer: Option<&str>, forwarded: Option<&str>, trusted: &[Range]) -> (Option<String>, Option<String>) {
    let Some(peer_text) = peer.filter(|_| !trusted.is_empty()) else { return (peer.map(str::to_string), None) };
    if !client_address(peer_text).is_some_and(|ip| in_ranges(&ip, trusted)) {
        return (Some(peer_text.to_string()), None);
    }
    let Some(forwarded) = forwarded.filter(|value| !value.is_empty()) else { return (Some(peer_text.to_string()), None) };
    let hops: Vec<&str> = forwarded.split(',').map(str::trim).filter(|hop| !hop.is_empty()).collect();
    for hop in hops.iter().rev() {
        let Some(ip) = client_address(strip_port(hop)) else {
            return (Some(peer_text.to_string()), Some(hop.chars().take(100).collect()));
        };
        if !in_ranges(&ip, trusted) {
            return (Some(ip.text()), None);
        }
    }
    (Some(peer_text.to_string()), None)
}

fn bare_host(url: &reqwest::Url) -> String {
    let host = url.host_str().unwrap_or("").to_lowercase();
    let host = host.strip_prefix('[').unwrap_or(&host);
    let host = host.strip_suffix(']').unwrap_or(host);
    host.strip_suffix('.').unwrap_or(host).to_string()
}

pub fn loopback_allowed() -> bool {
    crate::env_registry::env_bool("CLAUDE_GATEWAY_ALLOW_LOOPBACK")
}

pub fn loopback_url(text: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(text) else { return false };
    let host = bare_host(&url);
    host == "localhost" || parse(&host).is_some_and(|ip| ip.loopback_or_unspecified())
}

fn allowed_loopback_url(text: &str) -> bool {
    loopback_allowed() && loopback_url(text)
}

pub fn loopback_reachable(text: Option<&str>) -> bool {
    text.is_none_or(|text| !loopback_url(text) || allowed_loopback_url(text))
}

fn loopback_name(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]")
}

pub fn https_or_local(text: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(text) else { return false };
    url.scheme() == "https" || (url.scheme() == "http" && loopback_name(url.host_str().unwrap_or("")))
}

fn refused_address(host: &str) -> bool {
    let bare = host.strip_prefix('[').unwrap_or(host);
    let bare = bare.strip_suffix(']').unwrap_or(bare);
    let Some(ip) = parse(bare) else { return false };
    if ip.mapped_v4().unwrap_or_else(|| ip.clone()).loopback_or_unspecified() {
        return !loopback_allowed();
    }
    crate::permissions::local_hosts::loopback_or_metadata(&ip.address())
}

const METADATA_NAMES: &[&str] = &["metadata.google.internal", "metadata.goog", "metadata", "instance-data", "instance-data.ec2.internal"];

pub fn safe_url(text: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(text) else { return false };
    if url.scheme() != "https" && url.scheme() != "http" {
        return false;
    }
    let host = bare_host(&url);
    if host.split('.').any(str::is_empty) || METADATA_NAMES.contains(&host.as_str()) {
        return false;
    }
    !refused_address(&host)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_parse_like_the_gateways_ipaddr() {
        assert_eq!(parse("127.1"), None);
        assert_eq!(parse("2130706433"), Some(Ip::V4([127, 0, 0, 1])));
        assert_eq!(parse("010.0.0.1"), Some(Ip::V4([8, 0, 0, 1])));
        assert_eq!(parse("::ffff:10.0.0.1").and_then(|ip| ip.mapped_v4()), Some(Ip::V4([10, 0, 0, 1])));
        assert!(cidr_ok("10.0.0.0/8") && cidr_ok("::/0") && !cidr_ok("10.0.0.0/33") && !cidr_ok("10.0.0.0/") && !cidr_ok("bad"));
        assert_eq!(parse("1:0:0:2::3").unwrap().address(), "1::2:0:0:0:3");
    }

    #[test]
    fn metadata_and_loopback_urls_are_refused() {
        assert!(safe_url("https://idp.example.com"));
        assert!(!safe_url("http://169.254.169.254/latest"));
        assert!(!safe_url("http://metadata.google.internal/"));
        assert!(!safe_url("ftp://idp.example.com"));
        assert!(!safe_url("http://a..b/"));
        assert!(https_or_local("http://localhost:4318") && !https_or_local("http://collector:4318"));
        assert!(loopback_url("http://[::1]:9/") && !loopback_url("https://example.com"));
    }

    #[test]
    fn forwarded_hops_are_read_right_to_left_past_trusted_proxies() {
        let trusted = ranges(&["10.0.0.0/8".to_string()]);
        assert_eq!(client_ip(Some("10.1.2.3"), Some("203.0.113.9, 10.9.9.9:443"), &trusted), (Some("203.0.113.9".into()), None));
        assert_eq!(client_ip(Some("10.1.2.3"), Some("unknown"), &trusted), (Some("10.1.2.3".into()), Some("unknown".into())));
        assert_eq!(client_ip(Some("192.0.2.1"), Some("203.0.113.9"), &trusted), (Some("192.0.2.1".into()), None));
        assert!(listed(Some("::ffff:10.0.0.7"), &trusted));
        assert!(listed(Some("fd00::1"), &ranges(&["fc00::/7".to_string()])));
        assert!(!listed(Some("8.8.8.8"), &ranges(&["10.0.0.0/8".to_string(), "fc00::/7".to_string()])));
    }
}
