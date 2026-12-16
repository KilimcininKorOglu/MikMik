pub(crate) const PRIVATE: [&str; 6] = ["10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16", "127.0.0.0/8", "169.254.0.0/16", "100.64.0.0/10"];
const DOCUMENTATION: [&str; 3] = ["192.0.2.0/24", "198.51.100.0/24", "203.0.113.0/24"];
const LOCAL_USE: [&str; 2] = ["198.18.0.0/15", "192.0.0.0/24"];
const RESERVED: [&str; 3] = ["0.0.0.0/8", "192.88.99.0/24", "224.0.0.0/4"];
const SHORTEST_PREFIX: u32 = 8;
const MOST_BLOCKS: usize = 4;
pub(crate) const UNREADABLE: &str = "(unreadable)";

pub(crate) fn bytes(text: &str) -> Option<Vec<u8>> {
    fn octet(part: &str) -> Option<u8> {
        let ok = !part.is_empty() && part.len() <= 3 && part.bytes().all(|b| b.is_ascii_digit()) && (part == "0" || !part.starts_with('0'));
        ok.then(|| part.parse::<u16>().ok()).flatten().filter(|value| *value <= 255).map(|value| value as u8)
    }
    if !text.contains(':') {
        let parts: Vec<&str> = text.split('.').collect();
        if parts.len() != 4 {
            return None;
        }
        return parts.into_iter().map(octet).collect();
    }
    let without_zone = match text.find('%') {
        Some(at) if text[at + 1..].chars().all(|c| c.is_ascii_alphanumeric() || ".:-".contains(c)) && at + 1 < text.len() => &text[..at],
        _ => text,
    };
    let tail_at = without_zone.rfind(':').map_or(0, |at| at + 1);
    let v4 = bytes(&without_zone[tail_at..]).filter(|v4| v4.len() == 4);
    let body = if v4.is_some() { format!("{}0:0", &without_zone[..tail_at]) } else { without_zone.to_string() };
    let halves: Vec<Vec<String>> = body.split("::").map(|half| if half.is_empty() { Vec::new() } else { half.split(':').map(str::to_string).collect() }).collect();
    if halves.len() > 2 {
        return None;
    }
    let count: usize = halves.iter().map(Vec::len).sum();
    if count > 8 {
        return None;
    }
    let missing = 8 - count;
    if (halves.len() == 2 && missing < 1) || (halves.len() == 1 && missing != 0) {
        return None;
    }
    let hextet = |group: &String| (1..=4).contains(&group.len()) && group.chars().all(|c| c.is_ascii_hexdigit());
    if !halves.iter().flatten().all(hextet) {
        return None;
    }
    let mut groups: Vec<u16> = halves[0].iter().map(|g| u16::from_str_radix(g, 16).unwrap_or(0)).collect();
    if halves.len() == 2 {
        groups.extend(std::iter::repeat(0).take(missing));
        groups.extend(halves[1].iter().map(|g| u16::from_str_radix(g, 16).unwrap_or(0)));
    }
    let mut out: Vec<u8> = groups.iter().flat_map(|g| [(g >> 8) as u8, (g & 255) as u8]).collect();
    if let Some(v4) = v4 {
        out.truncate(12);
        out.extend(v4);
    }
    Some(out)
}

fn mapped(address: &[u8]) -> bool {
    address.len() == 16 && address[..12].iter().enumerate().all(|(at, byte)| *byte == if at < 10 { 0 } else { 255 })
}

pub(crate) fn contains(address: &str, cidr: &str) -> bool {
    let unzoned = match address.find('%') {
        Some(at) if address[..at].contains(':') || at + 1 == address.len() => &address[..at],
        _ => address,
    };
    let Some(mut ip) = bytes(unzoned) else { return false };
    if mapped(&ip) {
        ip = ip[12..].to_vec();
    }
    let Some((base, prefix)) = cidr.rsplit_once('/') else { return false };
    let base = base.split('%').next().unwrap_or(base);
    if prefix.is_empty() || !prefix.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let Some(block) = bytes(base) else { return false };
    let Ok(prefix) = prefix.parse::<usize>() else { return false };
    if block.len() != ip.len() || prefix > block.len() * 8 {
        return false;
    }
    block.iter().enumerate().all(|(at, byte)| {
        let shift = ((at + 1) * 8).saturating_sub(prefix).min(8) as u32;
        let keep = |value: u8| if shift >= 8 { 0 } else { value >> shift };
        keep(*byte) == keep(ip[at])
    })
}

pub(crate) fn is_ipv4(text: &str) -> bool {
    !text.contains(':') && bytes(text).is_some()
}

pub(crate) fn is_ipv6(text: &str) -> bool {
    text.contains(':') && bytes(text).is_some_and(|b| b.len() == 16)
}

pub(crate) fn private(address: &str) -> bool {
    let lower = address.split('%').next().unwrap_or(address).to_ascii_lowercase();
    if is_ipv4(&lower) {
        return PRIVATE.iter().any(|block| contains(&lower, block));
    }
    if !is_ipv6(&lower) {
        return false;
    }
    if let Some(v4) = lower.strip_prefix("::ffff:").filter(|rest| is_ipv4(rest)) {
        return private(v4);
    }
    if lower == "::1" {
        return true;
    }
    let first = lower.split(':').next().filter(|g| !g.is_empty()).and_then(|g| u32::from_str_radix(g, 16).ok()).unwrap_or(0);
    (65152..=65215).contains(&first) || (64512..=65023).contains(&first)
}

fn base(cidr: &str) -> &str {
    cidr.split('/').next().unwrap_or(cidr)
}

pub(crate) fn declared(list: &[String]) -> Result<Vec<String>, String> {
    let refuse = |what: String| format!("gatewayInternalNetworks in managed settings {what}.");
    if list.iter().any(|entry| entry == UNREADABLE) {
        return Err(refuse("is not a list of CIDR strings; sign-in is refused until it is fixed".into()));
    }
    let mut blocks: Vec<String> = Vec::new();
    for entry in list {
        let written = entry.trim();
        let mut parts = written.split('/');
        let address = parts.next().unwrap_or("");
        let prefix_text = parts.next().unwrap_or("");
        let prefix: Option<u32> = if prefix_text.is_empty() { Some(0) } else { prefix_text.parse::<u32>().ok().filter(|_| prefix_text.bytes().all(|b| b.is_ascii_digit())) };
        let number = bytes(address).filter(|b| b.len() == 4).map(|b| b.iter().fold(0u64, |acc, byte| acc * 256 + u64::from(*byte)));
        let ok = match (is_ipv4(address), prefix, number) {
            (true, Some(prefix), Some(number)) => contains(address, written) && prefix >= SHORTEST_PREFIX && prefix <= 32 && number % (1u64 << (32 - prefix)) == 0,
            _ => false,
        };
        if !ok {
            return Err(refuse(format!("entry \"{written}\" is not an IPv4 block written as first-address/prefix, /{SHORTEST_PREFIX} to /32 (like 203.0.113.0/24, but your own)")));
        }
        let block = format!("{address}/{}", prefix.unwrap_or(0));
        let ranges = PRIVATE.iter().chain(LOCAL_USE.iter()).chain(DOCUMENTATION.iter()).chain(RESERVED.iter());
        if let Some(range) = ranges.copied().find(|range| contains(address, range) || contains(base(range), &block)) {
            let why = if PRIVATE.contains(&range) {
                format!("entry \"{written}\" overlaps private address space ({range}), where /login accepts a gateway without this key; declare only the public block your network is numbered from")
            } else if DOCUMENTATION.contains(&range) {
                format!("entry \"{written}\" overlaps {range}, a documentation example range that is no one's network")
            } else if RESERVED.contains(&range) {
                format!("entry \"{written}\" overlaps {range}, reserved address space no network is numbered from")
            } else {
                format!("entry \"{written}\" overlaps {range}, which VPN and NAT64 clients use locally")
            };
            return Err(refuse(why));
        }
        if !blocks.contains(&block) {
            blocks.push(block);
        }
    }
    if blocks.len() > MOST_BLOCKS {
        return Err(refuse(format!("lists {} blocks; at most {MOST_BLOCKS} are accepted", blocks.len())));
    }
    for (at, block) in blocks.iter().enumerate() {
        if let Some(other) = blocks.iter().skip(at + 1).find(|other| contains(base(block), other) || contains(base(other), block)) {
            return Err(refuse(format!("entries \"{block}\" and \"{other}\" overlap; list disjoint blocks")));
        }
    }
    Ok(blocks)
}

pub(crate) fn cidr_facts(address: &str) -> Vec<String> {
    let address = address.strip_prefix("::ffff:").unwrap_or(address);
    let Some(ip) = bytes(address).filter(|b| b.len() == 4 && is_ipv4(address)) else { return Vec::new() };
    let value = ip.iter().fold(0u64, |acc, byte| acc * 256 + u64::from(*byte));
    (0..=(32 - SHORTEST_PREFIX))
        .map(|host_bits| {
            let network = value - value % (1u64 << host_bits);
            format!("cidr:{}.{}.{}.{}/{}", network >> 24 & 255, network >> 16 & 255, network >> 8 & 255, network & 255, 32 - host_bits)
        })
        .collect()
}
