use std::sync::LazyLock;

use regex::Regex;

const LOOPBACK_NAMES: &[&str] = &[
    "localhost",
    "localhost.localdomain",
    "localhost4",
    "localhost4.localdomain4",
    "localhost6",
    "localhost6.localdomain6",
    "ip6-localhost",
    "ip6-loopback",
    "ip6-localnet",
    "ip6-mcastprefix",
    "ip6-allnodes",
    "ip6-allrouters",
    "broadcasthost",
    "metadata.google.internal",
    "instance-data.ec2.internal",
    "host.docker.internal",
    "gateway.docker.internal",
    "kubernetes.docker.internal",
    "vm.docker.internal",
    "host.containers.internal",
    "gateway.containers.internal",
    "host.lima.internal",
    "host.orb.internal",
    "localtest.me",
    "lvh.me",
    "localho.st",
    "vcap.me",
    "traefik.me",
    "fuf.me",
    "lacolhost.com",
    "my.local-ip.co",
    "localdev.me",
    "local.gd",
    "localhost.direct",
    "ddev.site",
    "lndo.site",
    "lcl.host",
    "kubernetes.default",
    "kubernetes.default.svc",
];

const METADATA_LABELS: &[&str] = &["metadata", "instance-data", "kubernetes", "_gateway", "_outbound", "_localdnsstub", "_localdnsproxy"];

const CONTAINER_HOSTS: &[&str] = &[
    "docker.for.mac.host.internal",
    "docker.for.win.host.internal",
    "host.minikube.internal",
    "host.rancher-desktop.internal",
    "host.k3d.internal",
    "host.internal",
    "gateway.internal",
    "orb.local",
    "kubernetes.default.svc.cluster.local",
    "crc.testing",
    "apps-crc.testing",
    "home.arpa",
];

const WILDCARD_LOOPBACK: &[&str] = &[
    ".nip.io",
    ".sslip.io",
    ".localtest.me",
    ".lvh.me",
    ".vcap.me",
    ".localho.st",
    ".traefik.me",
    ".fuf.me",
    ".lacolhost.com",
    ".my.local-ip.co",
    ".localdev.me",
    ".local.gd",
    ".localhost.direct",
    ".ddev.site",
    ".lndo.site",
    ".lcl.host",
    ".ipv6-literal.net",
    ".orb.local",
];

const RESOLVES_LOCAL_HEAD: &[&str] = &[".localhost", ".localhost.localdomain"];
const RESOLVES_LOCAL_TAIL: &[&str] = &[".crc.testing", ".apps-crc.testing", ".mshome.net"];

const PRIVATE_SUFFIXES: &[&str] = &[".local", ".localdomain", ".home.arpa", ".internal", ".lan", ".home", ".fritz.box"];

const LOCAL_SUFFIXES_HEAD: &[&str] = &[".localhost", ".local", ".localdomain", ".home.arpa", ".internal"];
const LOCAL_SUFFIXES_TAIL: &[&str] = &[".svc", ".svc.cluster.local", ".cluster.local"];

const NON_PUBLIC_SUFFIXES: &[&str] = &[
    ".arpa", ".consul", ".corp", ".default", ".docker", ".example", ".i2p", ".intranet", ".invalid", ".onion", ".private", ".test", ".ts.net", ".xip.io",
];

fn ends_with_any(host: &str, suffixes: &[&str]) -> bool {
    suffixes.iter().any(|suffix| host.ends_with(suffix))
}

fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}

fn unbracket(host: &str) -> &str {
    if host.starts_with('[') && host.ends_with(']') {
        host.get(1..host.len() - 1).unwrap_or("")
    } else {
        host
    }
}

fn canonical(host: &str) -> String {
    unbracket(&js_trim(host).to_lowercase()).trim_end_matches('.').to_string()
}

fn first_label(host: &str) -> &str {
    host.split('.').next().unwrap_or(host)
}

fn ip_like(host: &str) -> bool {
    static DOTTED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^(?:(?:[0-9]+|0x[0-9a-f]+)\.){1,3}(?:[0-9]+|0x[0-9a-f]+)$").unwrap());
    static LOOPBACK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^(?:127\.|0[0-9]+\.|0x[0-9a-f]*\.)[0-9a-fx.]*$").unwrap());
    static HEX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^0x[0-9a-f]+$").unwrap());
    static DECIMAL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9]{8,}$").unwrap());
    static ZEROS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^0+$").unwrap());
    static IPV6: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^[0-9a-f:.]+$").unwrap());
    DOTTED.is_match(host)
        || LOOPBACK.is_match(host)
        || HEX.is_match(host)
        || DECIMAL.is_match(host)
        || ZEROS.is_match(host)
        || IPV6.is_match(host) && host.contains(':') && (host.contains("::") || host.matches(':').count() >= 2)
}

fn local_name(host: &str) -> bool {
    let host = unbracket(&host.to_lowercase()).trim_end_matches('.').to_string();
    LOOPBACK_NAMES.contains(&host.as_str())
        || METADATA_LABELS.contains(&host.as_str())
        || host == "home.arpa"
        || ends_with_any(&host, LOCAL_SUFFIXES_HEAD)
        || ends_with_any(&host, WILDCARD_LOOPBACK)
        || ends_with_any(&host, LOCAL_SUFFIXES_TAIL)
}

fn local_address(host: &str) -> bool {
    let host = canonical(host);
    local_name(&host) || ip_like(&host)
}

fn resolves_local(host: &str) -> bool {
    let host = canonical(host);
    LOOPBACK_NAMES.contains(&host.as_str())
        || CONTAINER_HOSTS.contains(&host.as_str())
        || METADATA_LABELS.contains(&host.as_str())
        || ends_with_any(&host, RESOLVES_LOCAL_HEAD)
        || ends_with_any(&host, WILDCARD_LOOPBACK)
        || ends_with_any(&host, RESOLVES_LOCAL_TAIL)
        || LOOPBACK_NAMES.contains(&first_label(&host))
        || PRIVATE_SUFFIXES.iter().any(|suffix| host.strip_suffix(suffix).is_some_and(|head| LOOPBACK_NAMES.contains(&head)))
        || ip_like(&host)
}

pub(crate) fn not_public(host: &str) -> bool {
    let dotted = format!(".{}", canonical(host));
    local_address(host)
        || resolves_local(host)
        || ends_with_any(&dotted, WILDCARD_LOOPBACK)
        || ends_with_any(&dotted, PRIVATE_SUFFIXES)
        || ends_with_any(&dotted, NON_PUBLIC_SUFFIXES)
}

const METADATA_HOSTS: &[&str] = &[
    "metadata.google.internal",
    "metadata.goog",
    "metadata",
    "instance-data",
    "instance-data.ec2.internal",
    "ip6-localhost",
    "ip6-loopback",
    "localhost.localdomain",
    "localhost4",
    "localhost4.localdomain4",
    "localhost6",
    "localhost6.localdomain6",
];

const METADATA_V4: &[&str] = &["100.100.100.200", "168.63.129.16", "192.0.0.192"];

const METADATA_V6: &[&str] = &["fd00:ec2::254", "fd00:ec2::23", "fd20:ce::254", "fd00:c1::a9fe:a9fe", "fd00:a9fe:a9fe::1"];

fn loopback_v4(octets: [u8; 4]) -> bool {
    octets[0] == 127 || (octets[0] == 169 && octets[1] == 254) || octets[0] == 0
}

fn nat64(bytes: &[u8; 16]) -> bool {
    bytes[..4] == [0, 100, 255, 155]
}

fn v6_bytes(host: &str) -> Option<[u8; 16]> {
    let bare = match host.rfind('%') {
        Some(at) if at + 1 < host.len() && host[at + 1..].bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b':' | b'-')) => &host[..at],
        _ => host,
    };
    bare.parse::<std::net::Ipv6Addr>().ok().map(|address| address.octets())
}

fn embedded_v4(bytes: &[u8; 16]) -> Vec<[u8; 4]> {
    let mut found = Vec::new();
    if bytes[0] == 0x20 && bytes[1] == 0x02 {
        found.push([bytes[2], bytes[3], bytes[4], bytes[5]]);
    }
    let zero_head = bytes[..10].iter().all(|b| *b == 0);
    let mapped = zero_head && bytes[10] == 255 && bytes[11] == 255;
    let compatible = zero_head && bytes[10] == 0 && bytes[11] == 0;
    let well_known = nat64(bytes) && bytes[4..12].iter().all(|b| *b == 0);
    let isatap = (bytes[8] == 0 || bytes[8] == 2) && bytes[9] == 0 && bytes[10] == 0x5e && bytes[11] == 0xfe;
    if mapped || compatible || well_known || isatap {
        found.push([bytes[12], bytes[13], bytes[14], bytes[15]]);
    }
    found
}

pub(crate) fn loopback_or_metadata(host: &str) -> bool {
    let lower = host.to_lowercase();
    let unbracketed = lower.strip_prefix('[').unwrap_or(&lower);
    let unbracketed = unbracketed.strip_suffix(']').unwrap_or(unbracketed);
    let name = unbracketed.strip_suffix('.').unwrap_or(unbracketed);
    if name.is_empty() || name == "localhost" || name.ends_with(".localhost") || METADATA_HOSTS.contains(&name) {
        return true;
    }
    if name.starts_with("instance-data.") && name.ends_with(".compute.internal") {
        return true;
    }
    if let Ok(address) = name.parse::<std::net::Ipv4Addr>() {
        return METADATA_V4.contains(&name) || loopback_v4(address.octets());
    }
    // `isIPv6` first: a colon name that is no IPv6 literal is no address.
    let Some(bytes) = v6_bytes(name) else { return false };
    let local_use_nat64 = nat64(&bytes) && bytes[4] == 0 && bytes[5] == 1;
    if local_use_nat64 || bytes.iter().all(|b| *b == 0) || (bytes[..15].iter().all(|b| *b == 0) && bytes[15] == 1) {
        return true;
    }
    if METADATA_V6.iter().any(|known| known.parse::<std::net::Ipv6Addr>().is_ok_and(|known| known.octets() == bytes)) {
        return true;
    }
    if bytes[0] == 254 && (128..=191).contains(&bytes[1]) {
        return true;
    }
    embedded_v4(&bytes).into_iter().any(|octets| {
        loopback_v4(octets) || METADATA_V4.contains(&std::net::Ipv4Addr::from(octets).to_string().as_str())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_wildcard_loopback_domain_is_not_public() {
        assert_eq!(WILDCARD_LOOPBACK.len(), 18);
        for suffix in WILDCARD_LOOPBACK {
            assert!(not_public(&format!("app{suffix}")), "{suffix}");
            assert!(not_public(&suffix[1..]), "{suffix}");
        }
        assert!(not_public("10.0.0.1.nip.io"));
        assert!(not_public("Example.SSLIP.IO."));
    }

    #[test]
    fn container_metadata_and_private_names_are_not_public() {
        assert_eq!(CONTAINER_HOSTS.len(), 12);
        for host in CONTAINER_HOSTS.iter().chain(LOOPBACK_NAMES).chain(METADATA_LABELS) {
            assert!(not_public(host), "{host}");
        }
        for host in ["build.corp", "wiki.intranet", "box.tailnet.ts.net", "db.consul", "printer.lan", "router.fritz.box", "x.home",
                     "api.svc.cluster.local", "localhost.example.com", "localhost.lan", "app.mshome.net", "foo.xip.io", "a.onion"] {
            assert!(not_public(host), "{host}");
        }
    }

    #[test]
    fn address_spellings_are_not_public() {
        for host in ["127.0.0.1", "10.1", "0x7f000001", "2130706433", "0", "017700000001", "0177.0.0.1", "[::1]", "fe80::1", "1:2:3"] {
            assert!(not_public(host), "{host}");
        }
    }

    #[test]
    fn public_names_stay_public() {
        for host in ["example.com", "docs.github.com", "1password.com", "nip.io.example.com", "local.dev", "corp.example.org", "intranet.com"] {
            assert!(!not_public(host), "{host}");
        }
    }

    #[test]
    fn loopback_and_metadata_hosts_are_refused() {
        for host in ["metadata.goog", "instance-data.us-east-1.compute.internal", "ip6-loopback", "localhost6.localdomain6", "LOCALHOST.", "a.localhost",
                     "100.100.100.200", "168.63.129.16", "192.0.0.192", "169.254.169.254", "0.0.0.0", "127.9.9.9", "[::1]", "::", "fe80::1%en0",
                     "fd00:ec2::254", "64:ff9b:1::1", "64:ff9b::a9fe:a9fe", "::ffff:127.0.0.1", "2002:7f00:1::", "2001:db8::5efe:a9fe:a9fe"] {
            assert!(loopback_or_metadata(host), "{host}");
        }
        for host in ["example.com", "10.0.0.1", "192.168.1.1", "2606:4700::1111", "instance-data.example.com", "metadata.example", "1:2:3",
                     "2001:db8::5efe:a01:203"] {
            assert!(!loopback_or_metadata(host), "{host}");
        }
    }
}
