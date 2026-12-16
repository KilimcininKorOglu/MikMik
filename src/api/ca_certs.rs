mod chain;
pub(crate) mod store;
mod system;

use base64::Engine;
use sha2::{Digest, Sha256};

const DENIED: [(&str, &str); 19] = [
    ("86a1ecba089c4a8d3bbe2734c612ba341d813e043cf9e8a862cd5c57a36bbe6b", "8d417db2dd8bf5e3084d1e3f196d583849d81bdd4c00c70b9d39369e96b8c782"),
    ("bc4d809b15189d78db3e1d8cf4f9726a795da1643ca5f1358e1ddb0edc0d7eb3", "eabc185c4e82d942b1a5978ba3c0181487d6b3b9974e5c49f72f6d0bd9637150"),
    ("40f6af0346a99aa1cd1d555a4e9cce62c7f9634603ee406615833dc8c8d00367", "376a1a7082a593dccc20d561d119e9ab8d30f11cc321d0a37fa41f0df284e01c"),
    ("125609aa301da0a249b97a8239cb6a34216f44dcac9f3954b14292f2e8c8608f", "b7408b4d2be0238ba37004dd34e276c6019bd2f24c9db7d4980f5f6c359a4bcc"),
    ("0d74ef67c88de3560365e225aef976f915e901347b73352d81ab5b4132bb2150", "941ea0cbce0926d9f34ec667cee669b61fd39f4338fa0b91048d5749d8880d25"),
    ("1997770a5633fb6d0440abf7d7e87e15d795f094f8c2959dadb00e785866bf48", "1cbbd4cb5eec6a287e34636c07c78378fa3eb3c6d3fb0563286870f283d87034"),
    ("1aa0c2709e831bd6e3b5129a00ba41f7eeef020872f1e6504bf0f6c3f24f3af3", "71f8adeec2b58adbdf6205c98dde928a4254b03695193d7f9a63a9a2588095d0"),
    ("46cd083b47e80402028df493960ea19c85fe851950d5165f1c7da4faa951e2f8", "3f83a68c4e80fc3f4f487e3105ad146498e56a09a3ea223b2a2982943f5995d7"),
    ("47911bc8f32a11b029e0bb10a348b459404b87731b870a2f3fa97b4705dc4c25", "33836758bd871b8d464bd669b0b81832880b81e363fb8cbb21ba8e843a138858"),
    ("75d2ce75979cf2a43b172c9f89f733dda2136031db4bbf3698b053714c077155", "11567f2aaf4325c4044880c6ed2b37f1ca2586d87059cf254934d97c4fee89a5"),
    ("7dd78d5f4f13459a83dff9abbba62edbaf6f2d102bf257fd712f4d9f2746ed8d", "c619e4780ed8e0abeda24ad732567de4383a7ea941338f6d1a7d1b49ac792fe9"),
    ("8abfc40faeaf13cbc8bb67b61c8d097a321cd2fee047c54256927e0f8bfeadfd", "b5ee1c904ac2aae39c92601ab466269c0c1cd0b96badbd251b0ed88e6c4ded68"),
    ("bbd8b3d745efb79198d93b9c482b9d934537325729ea2f02c129261f91be2e3d", "8dd3d055a7f47ffbca287285dcfd201dde92823ccc484d30f11cc40f079b3a3e"),
    ("be0c7a1e9ed59990c3060095c2d6a9fd55a6e9448728f3235c7c3c0108fa2f43", "e3212ac258d6d86f464c1150866a298c04a42783c1d17d7baa6a24ac0323f139"),
    ("c626090fd48ddbf2eee327e6a3d2ca78bd350c1faf0ceff015d834c3bd176ab0", "cf36ee3b065cb7405569f6c189b54c2f3d43042a995e3f5fcfccefe09ad73177"),
    ("cef71e70b7c29addf6c30cd19e614b38fd5f02a435a0eeddd0087e183d101a51", "ece28e35289ce8621c72407949e5050052ad4607cc332eaf9b546029aacbfb7a"),
    ("d7a7a0fb5d7e2731d771e9484ebcdef71d5f0c3e0a2948782bc83ee0ea699ef4", "bd153ed7b0434f6886b17bce8bbe84ed340c7132d702a8f4fa318f756ecbd6f3"),
    ("f2edaaff3d9b701fb4d14c9f285f8c0bad90fc3bcc1fa07d47f4718edaba34a5", "0a6c2b2ca5b364207954171987ac9d2178561569d8205457e77ca90c32ede282"),
    ("f76a0d440c418dc5b362be8e11e0a5d06023f4396093e4f455827bf55153d8a4", "5da77dc800f4c6fa93c6015aa6bd898fdb7c28d869e764571b25c00375a77755"),
];

const DENIED_KEYS: [&str; 8] = [
    "ebed6475c2c2d80fcb199f3fe8dd6e6b3ce60b77eb15d4e42c3dec0c6f5b5105",
    "49dd353dc2b919a3770645117d0e60c16115e7d1bc259eefe734b00ea434fe5f",
    "e0254c7fcdc265e2f0f8a428dabb75ab4ae039b4872d62f5ee57f0877d5a8a41",
    "5c0660a2b164910d8ff589c18e14552e9e0ec237dcefe2cb736d41a4811f81a0",
    "ec4ffa1ad0ac88081314b7aaffef6a91f97cd57291bb5ba686c5415f5eb4f6b6",
    "92c063d67e8f14db71d288e11266ffdaf69cbf115f7bab14f3bc2f68d25e0e30",
    "43bffa19d6ef651451f6841e019931e96f6f2eaeff28ab4b6f1ce4576de2717b",
    "63ecefee431d49523bc1136c4e72d0206a477086caf606cd5cf025686c109cf8",
];

pub(crate) struct Deny<'a> {
    pub certificates: &'a [(&'a str, &'a str)],
}

pub(crate) const CLI_DENY: Deny<'static> = Deny { certificates: &DENIED };

pub(crate) fn pem_blocks(text: &str) -> Vec<(usize, usize)> {
    let find = |needle: &str, from: usize| text[from.min(text.len())..].find(needle).map(|at| at + from);
    let mut blocks = Vec::new();
    let mut begin = find("-----BEGIN ", 0);
    let mut end = find("-----END ", 0);
    let mut open: Option<usize> = None;
    while let Some(at_end) = end {
        if let Some(at_begin) = begin.filter(|begin| *begin < at_end) {
            open = Some(at_begin);
            begin = find("-----BEGIN ", at_begin + 1);
            continue;
        }
        let mut stop = (at_end + 80).min(text.len());
        while !text.is_char_boundary(stop) {
            stop -= 1;
        }
        let window = &text[at_end..stop];
        let close = window.get(9..).and_then(|rest| rest.find("-----")).map(|at| at + 9);
        let Some(close) = close.filter(|close| !window[..*close].contains('\n')) else {
            end = find("-----END ", at_end + 1);
            continue;
        };
        let last = at_end + close + 5;
        if let Some(start) = open.take() {
            blocks.push((start, last));
        }
        end = find("-----END ", last);
    }
    blocks
}

fn element(data: &[u8]) -> Option<(u8, &[u8], usize)> {
    let tag = *data.first()?;
    let first = *data.get(1)?;
    let (length, header) = if first & 0x80 == 0 {
        (first as usize, 2)
    } else {
        let count = (first & 0x7f) as usize;
        if count == 0 || count > 4 || data.len() < 2 + count {
            return None;
        }
        (data[2..2 + count].iter().fold(0usize, |acc, byte| (acc << 8) | *byte as usize), 2 + count)
    };
    let end = header.checked_add(length)?;
    Some((tag, data.get(header..end)?, end))
}

fn public_key_info(der: &[u8]) -> Option<&[u8]> {
    let (tag, body, _) = element(der)?;
    if tag != 0x30 {
        return None;
    }
    let (tbs_tag, tbs, used) = element(body)?;
    let (algorithm_tag, _, algorithm_used) = element(&body[used..])?;
    let (signature_tag, _, _) = element(&body[used + algorithm_used..])?;
    if tbs_tag != 0x30 || algorithm_tag != 0x30 || signature_tag != 0x03 {
        return None;
    }
    let mut rest = tbs;
    let (first, _, used) = element(rest)?;
    if first == 0xa0 {
        rest = &rest[used..];
    }
    // serial, signature algorithm, issuer, validity, subject
    for expected in [0x02, 0x30, 0x30, 0x30, 0x30] {
        let (tag, _, used) = element(rest)?;
        if tag != expected {
            return None;
        }
        rest = &rest[used..];
    }
    let (tag, _, used) = element(rest)?;
    (tag == 0x30).then(|| &rest[..used])
}

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}

fn der_prefix(bytes: &[u8]) -> Option<&[u8]> {
    if bytes.first() != Some(&0x30) || bytes.len() < 2 {
        return None;
    }
    let long = bytes[1] & 0x80 != 0;
    let size = if long { (bytes[1] & 0x7f) as usize } else { 0 };
    if long && (size == 0 || size > 4) || bytes.len() < 2 + size {
        return None;
    }
    let length = if long { bytes[2..2 + size].iter().fold(0usize, |acc, byte| (acc << 8) | *byte as usize) } else { bytes[1] as usize };
    bytes.get(..2 + size + length)
}

fn block_bytes(block: &str) -> Vec<u8> {
    let body = block.get(5..).and_then(|rest| rest.find("-----").map(|at| &rest[at + 5..])).unwrap_or_default();
    let body = &body[..body.rfind("-----END").unwrap_or(body.len())];
    let clean: String = body.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '+' || *c == '/').collect();
    let trimmed = clean.trim_end_matches('=');
    base64::engine::general_purpose::STANDARD_NO_PAD
        .decode(trimmed.as_bytes())
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(&trimmed.as_bytes()[..trimmed.len() - trimmed.len() % 4]))
        .unwrap_or_default()
}

fn denied_hash(der: &[u8], deny: &Deny<'_>) -> Option<String> {
    let certificate = sha256(der);
    if deny.certificates.iter().any(|(hash, _)| *hash == certificate) {
        return Some(certificate);
    }
    let key = sha256(public_key_info(der)?);
    (deny.certificates.iter().any(|(_, denied)| *denied == key) || DENIED_KEYS.contains(&key.as_str())).then_some(certificate)
}

pub(crate) fn unreadable_block_notice() -> &'static str {
    "Claude Code ignored a block in the NODE_EXTRA_CA_CERTS file: the block holds a root certificate on the CLI's deny list, in a form Claude Code could not read. The other certificates in the file are still used."
}

const NESTING: usize = 8;

fn cut_once(pem: &str, source: &str, deny: &Deny<'_>) -> (String, Vec<String>, bool, bool) {
    let mut kept = String::with_capacity(pem.len());
    let mut log = Vec::new();
    let mut unreadable = false;
    let mut cut = false;
    let mut at = 0;
    for (start, end) in pem_blocks(pem) {
        if start < at {
            continue;
        }
        let block = &pem[start..end];
        let bytes = block_bytes(block);
        let readable = der_prefix(&bytes).is_some_and(|der| public_key_info(der).is_some()) && der_prefix(&bytes).map(<[u8]>::len) == Some(bytes.len());
        let drop = if readable {
            denied_hash(&bytes, deny).map(|hash| format!("Dropped blocked certificate {hash} from {source}"))
        } else {
            der_prefix(&bytes).and_then(|der| denied_hash(der, deny)).map(|hash| {
                unreadable = true;
                format!("Dropped an unreadable block from {source}: the block contains blocked certificate {hash}")
            })
        };
        if let Some(line) = drop {
            log.push(format!("CA certs: {line}"));
            kept.push_str(&pem[at..start]);
            at = end;
            cut = true;
        }
    }
    kept.push_str(&pem[at..]);
    (kept, log, unreadable, cut)
}

pub(crate) fn unjudged_blocks(pem: &str) -> Vec<&str> {
    pem_blocks(pem)
        .into_iter()
        .map(|(start, end)| &pem[start..end])
        .filter(|block| {
            let bytes = block_bytes(block);
            !(der_prefix(&bytes).is_some_and(|der| public_key_info(der).is_some()) && der_prefix(&bytes).map(<[u8]>::len) == Some(bytes.len()))
        })
        .collect()
}

pub(crate) struct Filtered {
    pub text: String,
    pub log: Vec<String>,
    pub unreadable: bool,
    pub nested: bool,
}

pub(crate) fn filter(pem: &str, source: &str, deny: &Deny<'_>) -> Filtered {
    let mut text = pem.to_string();
    let mut log = Vec::new();
    let mut unreadable = false;
    for round in 0..=NESTING {
        let (next, lines, bad, cut) = cut_once(&text, source, deny);
        log.extend(lines);
        unreadable |= bad;
        if !cut {
            return Filtered { text, log, unreadable, nested: false };
        }
        text = next;
        if round == NESTING {
            let whole = if source == "NODE_EXTRA_CA_CERTS" { " (the whole file)" } else { "" };
            log.push(format!("CA certs: Ignored an entry from {source}{whole}: blocked certificates are nested in it more than {NESTING} deep"));
        }
    }
    Filtered { text: String::new(), log, unreadable, nested: true }
}

fn say_once(kind: &str, key: &str, message: &str) {
    static SAID: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> = std::sync::LazyLock::new(Default::default);
    let fresh = SAID.lock().map(|mut said| said.insert(format!("{kind}:{key}"))).unwrap_or(true);
    if fresh {
        eprintln!("{message}");
    }
}

const NESTED_NOTICE: &str = "Claude Code ignored all of the NODE_EXTRA_CA_CERTS file: it holds root certificates on the CLI's deny list nested too deeply to cut out. Remove them so the rest of the file is used.";

pub(crate) fn extra_file(pem: &[u8]) -> Vec<u8> {
    let Ok(text) = std::str::from_utf8(pem) else {
        return pem.to_vec();
    };
    let filtered = filter(text, "NODE_EXTRA_CA_CERTS", &CLI_DENY);
    for line in &filtered.log {
        crate::skills::debug_log_line(line);
    }
    let key = sha256(pem);
    if filtered.unreadable {
        say_once("block", &key, unreadable_block_notice());
    }
    if filtered.nested {
        say_once("nested", &key, NESTED_NOTICE);
        return Vec::new();
    }
    let keep_all = crate::config::env_flag("CLAUDE_CODE_DISABLE_SELF_NAMED_CERT_DROP") == Some(true);
    let dropped = chain::drop_unchained(&filtered.text, keep_all);
    for line in &dropped.log {
        crate::skills::debug_log_line(line);
    }
    for fingerprint in &dropped.self_named {
        say_once("selfNamed", fingerprint, &chain::self_named_notice(fingerprint));
    }
    dropped.text.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tlv(tag: u8, content: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        if content.len() < 128 {
            out.push(content.len() as u8);
        } else {
            out.extend([0x82, (content.len() >> 8) as u8, content.len() as u8]);
        }
        out.extend(content);
        out
    }

    fn certificate(key: &[u8]) -> (Vec<u8>, Vec<u8>) {
        let spki = tlv(0x30, &[tlv(0x30, &[0x06, 0x01, 0x2a]), tlv(0x03, key)].concat());
        let name = tlv(0x30, b"");
        let tbs = tlv(
            0x30,
            &[tlv(0xa0, &tlv(0x02, &[2])), tlv(0x02, &[1]), tlv(0x30, b""), name.clone(), tlv(0x30, b""), name, spki.clone()].concat(),
        );
        let der = tlv(0x30, &[tbs, tlv(0x30, b""), tlv(0x03, &[0, 1, 2])].concat());
        (der, spki)
    }

    fn pem(der: &[u8]) -> String {
        let body = base64::engine::general_purpose::STANDARD.encode(der);
        let lines: Vec<&str> = body.as_bytes().chunks(64).map(|chunk| std::str::from_utf8(chunk).unwrap()).collect();
        format!("-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n", lines.join("\n"))
    }

    #[test]
    fn blocks_are_the_begin_end_pairs_that_close_on_their_own_line() {
        let text = "junk\n-----BEGIN A-----\nQUJD\n-----END A-----\nmore\n-----BEGIN B-----\n-----BEGIN C-----\nx\n-----END C-----\n";
        let found: Vec<&str> = pem_blocks(text).into_iter().map(|(start, end)| &text[start..end]).collect();
        assert_eq!(found, ["-----BEGIN A-----\nQUJD\n-----END A-----", "-----BEGIN C-----\nx\n-----END C-----"]);
        assert!(pem_blocks("-----BEGIN A-----\nx\n-----END A\nmore -----").is_empty());
    }

    #[test]
    fn a_block_is_denied_by_its_certificate_or_its_public_key() {
        let (der, spki) = certificate(&[7; 40]);
        let (other, _) = certificate(&[9; 40]);
        let by_certificate = [(sha256(&der).leak() as &str, "none")];
        let by_key = [("none", sha256(&spki).leak() as &str)];
        let text = format!("{}{}", pem(&der), pem(&other));
        let cut = filter(&text, "NODE_EXTRA_CA_CERTS", &Deny { certificates: &by_certificate });
        assert_eq!(cut.text, format!("\n{}", pem(&other)));
        assert_eq!(cut.log, [format!("CA certs: Dropped blocked certificate {} from NODE_EXTRA_CA_CERTS", sha256(&der))]);
        assert!(!cut.unreadable);
        let cut = filter(&text, "NODE_EXTRA_CA_CERTS", &Deny { certificates: &by_key });
        assert_eq!(cut.text, format!("\n{}", pem(&other)));
        assert_eq!(cut.log.len(), 1);
        assert_eq!(filter(&text, "x", &Deny { certificates: &[] }).text, text);
    }

    #[test]
    fn a_denied_certificate_in_a_block_that_does_not_read_is_cut_by_its_header() {
        let (der, _) = certificate(&[7; 40]);
        let denied = [(sha256(&der).leak() as &str, "none")];
        let mut damaged = der.clone();
        damaged.extend([0xff, 0xff, 0xff]);
        let text = format!("{}tail\n", pem(&damaged));
        let cut = filter(&text, "NODE_EXTRA_CA_CERTS", &Deny { certificates: &denied });
        assert_eq!(cut.text, "\ntail\n");
        assert!(cut.unreadable);
        assert_eq!(
            cut.log,
            [format!("CA certs: Dropped an unreadable block from NODE_EXTRA_CA_CERTS: the block contains blocked certificate {}", sha256(&der))]
        );
    }

    #[test]
    fn the_cli_deny_list_holds_nineteen_roots_and_leaves_ordinary_certificates() {
        assert_eq!(DENIED.len(), 19);
        assert!(DENIED.iter().all(|(certificate, key)| certificate.len() == 64 && key.len() == 64));
        let (der, _) = certificate(&[1; 40]);
        assert_eq!(filter(&pem(&der), "NODE_EXTRA_CA_CERTS", &CLI_DENY).text, pem(&der));
    }

    fn nested(depth: usize) -> (String, Vec<(String, usize)>) {
        let (der, _) = certificate(&[7; 40]);
        let body = base64::engine::general_purpose::STANDARD.encode(&der);
        let (head, tail) = body.split_at(8);
        let mut text = pem(&der);
        for _ in 1..depth {
            text = format!("-----BEGIN CERTIFICATE-----\n{head}\n{text}{tail}\n-----END CERTIFICATE-----\n");
        }
        (text, vec![(sha256(&der), 0)])
    }

    #[test]
    fn denied_blocks_nested_in_each_other_are_cut_a_level_at_a_time() {
        let (text, denied) = nested(3);
        let deny = [(denied[0].0.as_str(), "none")];
        let cut = filter(&format!("before\n{text}after\n"), "NODE_EXTRA_CA_CERTS", &Deny { certificates: &deny });
        assert!(!cut.nested);
        assert_eq!(cut.log.len(), 3);
        assert!(!cut.text.contains("BEGIN"), "{}", cut.text);
        assert!(cut.text.starts_with("before\n") && cut.text.ends_with("after\n"));
    }

    #[test]
    fn nesting_deeper_than_eight_levels_ignores_the_whole_file() {
        let (eight, _) = nested(8);
        let hash = sha256(&certificate(&[7; 40]).0);
        let deny = [(hash.as_str(), "none")];
        let ok = filter(&eight, "NODE_EXTRA_CA_CERTS", &Deny { certificates: &deny });
        assert!(!ok.nested && ok.log.len() == 8);
        let (nine, _) = nested(9);
        let ignored = filter(&nine, "NODE_EXTRA_CA_CERTS", &Deny { certificates: &deny });
        assert!(ignored.nested && ignored.text.is_empty());
        assert_eq!(ignored.log.last().unwrap(), "CA certs: Ignored an entry from NODE_EXTRA_CA_CERTS (the whole file): blocked certificates are nested in it more than 8 deep");
    }
}
