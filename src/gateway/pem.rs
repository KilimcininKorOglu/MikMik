use base64::Engine;

#[derive(Debug, PartialEq)]
pub struct RsaPublic {
    modulus: Vec<u8>,
    exponent: Vec<u8>,
}

impl RsaPublic {
    pub fn bits(&self) -> usize {
        match self.modulus.first() {
            None => 0,
            Some(top) => (self.modulus.len() - 1) * 8 + (8 - top.leading_zeros() as usize),
        }
    }
}

#[derive(Debug, PartialEq)]
pub struct PrivateKey {
    pub kind: &'static str,
    pub rsa: Option<RsaPublic>,
}

fn element(input: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, rest) = input.split_first()?;
    let (&first, rest) = rest.split_first()?;
    let (length, rest) = if first < 0x80 {
        (first as usize, rest)
    } else {
        let count = (first & 0x7f) as usize;
        if count == 0 || count > 4 || rest.len() < count {
            return None;
        }
        let length = rest[..count].iter().fold(0usize, |total, byte| total << 8 | *byte as usize);
        (length, &rest[count..])
    };
    if rest.len() < length {
        return None;
    }
    Some((tag, &rest[..length], &rest[length..]))
}

fn children(mut input: &[u8]) -> Option<Vec<(u8, &[u8])>> {
    let mut out = Vec::new();
    while !input.is_empty() {
        let (tag, contents, rest) = element(input)?;
        out.push((tag, contents));
        input = rest;
    }
    Some(out)
}

fn sequence(input: &[u8]) -> Option<Vec<(u8, &[u8])>> {
    let (tag, contents, rest) = element(input)?;
    (tag == 0x30 && rest.is_empty()).then_some(())?;
    children(contents)
}

fn unsigned(integer: &[u8]) -> Vec<u8> {
    let start = integer.iter().position(|byte| *byte != 0).unwrap_or(integer.len());
    integer[start..].to_vec()
}

fn rsa_private(der: &[u8]) -> Option<RsaPublic> {
    let fields = sequence(der)?;
    if fields.len() < 9 || !fields[..9].iter().all(|(tag, contents)| *tag == 0x02 && !contents.is_empty()) {
        return None;
    }
    Some(RsaPublic { modulus: unsigned(fields[1].1), exponent: unsigned(fields[2].1) })
}

fn rsa_public(der: &[u8]) -> Option<RsaPublic> {
    let fields = sequence(der)?;
    if fields.len() != 2 || !fields.iter().all(|(tag, contents)| *tag == 0x02 && !contents.is_empty()) {
        return None;
    }
    Some(RsaPublic { modulus: unsigned(fields[0].1), exponent: unsigned(fields[1].1) })
}

const RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01];

fn key_type(oid: &[u8]) -> Option<&'static str> {
    Some(match oid {
        RSA => "rsa",
        [0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0a] => "rsa-pss",
        [0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01] => "ec",
        [0x2a, 0x86, 0x48, 0xce, 0x38, 0x04, 0x01] => "dsa",
        [0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x03, 0x01] => "dh",
        [0x2b, 0x65, 0x6e] => "x25519",
        [0x2b, 0x65, 0x6f] => "x448",
        [0x2b, 0x65, 0x70] => "ed25519",
        [0x2b, 0x65, 0x71] => "ed448",
        _ => return None,
    })
}

fn algorithm(identifier: &[u8]) -> Option<&[u8]> {
    let (tag, oid, _) = element(identifier)?;
    (tag == 0x06).then_some(oid)
}

fn pkcs8(der: &[u8]) -> Option<PrivateKey> {
    let fields = sequence(der)?;
    let [(0x02, _), (0x30, identifier), (0x04, inner), ..] = fields.as_slice() else { return None };
    let oid = algorithm(identifier)?;
    let kind = key_type(oid)?;
    let rsa = if matches!(kind, "rsa" | "rsa-pss") { Some(rsa_private(inner)?) } else { None };
    Some(PrivateKey { kind, rsa })
}

fn blocks(text: &str) -> impl Iterator<Item = (&str, Option<Vec<u8>>)> {
    let mut rest = text;
    std::iter::from_fn(move || {
        let start = rest.find("-----BEGIN ")?;
        let after = &rest[start + "-----BEGIN ".len()..];
        let label_end = after.find("-----")?;
        let label = &after[..label_end];
        let body = &after[label_end + 5..];
        let end_marker = format!("-----END {label}-----");
        let Some(end) = body.find(&end_marker) else {
            rest = "";
            return Some((label, None));
        };
        rest = &body[end + end_marker.len()..];
        let compact: String = body[..end].chars().filter(|c| !c.is_ascii_whitespace()).collect();
        Some((label, base64::engine::general_purpose::STANDARD.decode(compact).ok()))
    })
}

pub fn private_key(text: &str) -> Option<PrivateKey> {
    let (label, der) =
        blocks(text).find(|(label, _)| matches!(*label, "PRIVATE KEY" | "RSA PRIVATE KEY" | "EC PRIVATE KEY" | "DSA PRIVATE KEY" | "ENCRYPTED PRIVATE KEY"))?;
    let der = der?;
    match label {
        "PRIVATE KEY" => pkcs8(&der),
        "RSA PRIVATE KEY" => rsa_private(&der).map(|rsa| PrivateKey { kind: "rsa", rsa: Some(rsa) }),
        "EC PRIVATE KEY" => {
            let fields = sequence(&der)?;
            matches!(fields.as_slice(), [(0x02, _), (0x04, _), ..]).then_some(PrivateKey { kind: "ec", rsa: None })
        }
        "DSA PRIVATE KEY" => {
            let fields = sequence(&der)?;
            (fields.len() == 6 && fields.iter().all(|(tag, _)| *tag == 0x02)).then_some(PrivateKey { kind: "dsa", rsa: None })
        }
        _ => None,
    }
}

fn certificate_der(der: &[u8]) -> Option<Option<RsaPublic>> {
    let certificate = sequence(der)?;
    let [(0x30, tbs), (0x30, _), (0x03, _)] = certificate.as_slice() else { return None };
    let tbs = children(tbs)?;
    let fields: Vec<_> = tbs.iter().skip_while(|(tag, _)| *tag == 0xa0).collect();
    // serial, signature, issuer, validity, subject, subjectPublicKeyInfo
    let [(0x02, _), (0x30, _), (0x30, _), (0x30, _), (0x30, _), (0x30, spki), ..] = fields.as_slice() else { return None };
    let spki = children(spki)?;
    let [(0x30, identifier), (0x03, bits)] = spki.as_slice() else { return None };
    let oid = algorithm(identifier)?;
    if oid != RSA {
        return Some(None);
    }
    let (&unused, key) = bits.split_first()?;
    (unused == 0).then_some(())?;
    Some(Some(rsa_public(key)?))
}

pub fn certificate(text: &str) -> Option<Option<RsaPublic>> {
    let block = blocks(text).find(|(label, _)| matches!(*label, "CERTIFICATE" | "X509 CERTIFICATE" | "TRUSTED CERTIFICATE"));
    match block {
        Some((_, der)) => certificate_der(&der?),
        None => certificate_der(text.as_bytes()),
    }
}

#[derive(Debug, PartialEq)]
pub struct Spki<'a> {
    pub kind: &'static str,
    pub rsa: Option<RsaPublic>,
    pub public_key: &'a [u8],
}

pub fn spki(der: &[u8]) -> Option<Spki<'_>> {
    let fields = sequence(der)?;
    let [(0x30, identifier), (0x03, bits)] = fields.as_slice() else { return None };
    let kind = key_type(algorithm(identifier)?)?;
    let (&unused, public_key) = bits.split_first()?;
    (unused == 0).then_some(())?;
    let rsa = if matches!(kind, "rsa" | "rsa-pss") { Some(rsa_public(public_key)?) } else { None };
    Some(Spki { kind, rsa, public_key })
}

pub struct X509 {
    pub raw: Vec<u8>,
    pub subject: String,
    pub valid_from: chrono::DateTime<chrono::Utc>,
    pub valid_to: chrono::DateTime<chrono::Utc>,
}

impl X509 {
    pub fn thumbprint(&self) -> String {
        ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, &self.raw).as_ref().iter().map(|byte| format!("{byte:02X}")).collect()
    }
}

pub fn node_time(at: &chrono::DateTime<chrono::Utc>) -> String {
    at.format("%b %e %H:%M:%S %Y GMT").to_string()
}

fn attribute_name(oid: &[u8]) -> String {
    let known = match oid {
        [0x55, 0x04, 0x03] => "CN",
        [0x55, 0x04, 0x04] => "SN",
        [0x55, 0x04, 0x05] => "serialNumber",
        [0x55, 0x04, 0x06] => "C",
        [0x55, 0x04, 0x07] => "L",
        [0x55, 0x04, 0x08] => "ST",
        [0x55, 0x04, 0x09] => "street",
        [0x55, 0x04, 0x0a] => "O",
        [0x55, 0x04, 0x0b] => "OU",
        [0x55, 0x04, 0x0c] => "title",
        [0x55, 0x04, 0x2a] => "GN",
        [0x55, 0x04, 0x2b] => "initials",
        [0x55, 0x04, 0x2c] => "generationQualifier",
        [0x55, 0x04, 0x2e] => "dnQualifier",
        [0x55, 0x04, 0x41] => "pseudonym",
        [0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x09, 0x01] => "emailAddress",
        [0x09, 0x92, 0x26, 0x89, 0x93, 0xf2, 0x2c, 0x64, 0x01, 0x19] => "DC",
        [0x09, 0x92, 0x26, 0x89, 0x93, 0xf2, 0x2c, 0x64, 0x01, 0x01] => "UID",
        _ => "",
    };
    if !known.is_empty() {
        return known.to_string();
    }
    let mut parts: Vec<u64> = Vec::new();
    let mut value = 0u64;
    for byte in oid {
        value = value << 7 | (byte & 0x7f) as u64;
        if byte & 0x80 == 0 {
            if parts.is_empty() {
                let first = (value / 40).min(2);
                parts.push(first);
                parts.push(value - first * 40);
            } else {
                parts.push(value);
            }
            value = 0;
        }
    }
    parts.iter().map(u64::to_string).collect::<Vec<_>>().join(".")
}

fn directory_text(tag: u8, contents: &[u8]) -> String {
    match tag {
        0x1e => String::from_utf16_lossy(&contents.chunks(2).map(|pair| u16::from_be_bytes([pair[0], *pair.get(1).unwrap_or(&0)])).collect::<Vec<_>>()),
        0x1c => contents.chunks(4).filter_map(|quad| char::from_u32(u32::from_be_bytes([quad[0], *quad.get(1).unwrap_or(&0), *quad.get(2).unwrap_or(&0), *quad.get(3).unwrap_or(&0)]))).collect(),
        0x14 => contents.iter().map(|byte| *byte as char).collect(),
        _ => String::from_utf8_lossy(contents).into_owned(),
    }
}

fn escape_2253(text: &str) -> String {
    let count = text.chars().count();
    let mut out = String::new();
    for (index, c) in text.chars().enumerate() {
        let edge = (index == 0 && (c == '#' || c == ' ')) || (index + 1 == count && c == ' ');
        if edge || ",+\"\\<>;".contains(c) {
            out.push('\\');
            out.push(c);
        } else if (c as u32) < 0x20 || c == '\u{7f}' {
            out.push_str(&format!("\\{:02X}", c as u32));
        } else {
            out.push(c);
        }
    }
    out
}

fn name_text(name: &[u8]) -> Option<String> {
    let mut lines = Vec::new();
    for (tag, set) in children(name)? {
        (tag == 0x31).then_some(())?;
        let mut values = Vec::new();
        for (tag, pair) in children(set)? {
            (tag == 0x30).then_some(())?;
            let pair = children(pair)?;
            let [(0x06, oid), (kind, value)] = pair.as_slice() else { return None };
            values.push(format!("{}={}", attribute_name(oid), escape_2253(&directory_text(*kind, value))));
        }
        lines.push(values.join(" + "));
    }
    Some(lines.join("\n"))
}

fn asn1_time(tag: u8, contents: &[u8]) -> Option<chrono::DateTime<chrono::Utc>> {
    let text = std::str::from_utf8(contents).ok()?;
    let full = match tag {
        0x17 => {
            let year: i32 = text.get(..2)?.parse().ok()?;
            format!("{}{text}", if year >= 50 { "19" } else { "20" })
        }
        0x18 => text.to_string(),
        _ => return None,
    };
    let naive = chrono::NaiveDateTime::parse_from_str(full.strip_suffix('Z')?, "%Y%m%d%H%M%S").ok()?;
    Some(naive.and_utc())
}

pub fn x509(text: &str) -> Option<X509> {
    let (_, der) = blocks(text).find(|(label, _)| matches!(*label, "CERTIFICATE" | "X509 CERTIFICATE" | "TRUSTED CERTIFICATE"))?;
    let raw = der?;
    let certificate = sequence(&raw)?;
    let [(0x30, tbs), (0x30, _), (0x03, _)] = certificate.as_slice() else { return None };
    let tbs = children(tbs)?;
    let fields: Vec<_> = tbs.iter().skip_while(|(tag, _)| *tag == 0xa0).collect();
    let [(0x02, _), (0x30, _), (0x30, _), (0x30, validity), (0x30, subject), ..] = fields.as_slice() else { return None };
    let validity = children(validity)?;
    let [(from_tag, from), (to_tag, to)] = validity.as_slice() else { return None };
    Some(X509 { subject: name_text(subject)?, valid_from: asn1_time(*from_tag, from)?, valid_to: asn1_time(*to_tag, to)?, raw })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pem(label: &str, der: &[u8]) -> String {
        format!("-----BEGIN {label}-----\n{}\n-----END {label}-----\n", base64::engine::general_purpose::STANDARD.encode(der))
    }

    fn der(tag: u8, contents: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        if contents.len() < 0x80 {
            out.push(contents.len() as u8);
        } else {
            out.push(0x82);
            out.extend_from_slice(&(contents.len() as u16).to_be_bytes());
        }
        out.extend_from_slice(contents);
        out
    }

    fn rsa_key(modulus: &[u8]) -> Vec<u8> {
        let mut fields = der(0x02, &[0]);
        fields.extend(der(0x02, modulus));
        for _ in 0..7 {
            fields.extend(der(0x02, &[3]));
        }
        der(0x30, &fields)
    }

    #[test]
    fn keys_report_their_type_and_size() {
        let mut modulus = vec![0u8];
        modulus.extend([0xffu8; 128]);
        let key = private_key(&pem("RSA PRIVATE KEY", &rsa_key(&modulus))).unwrap();
        assert_eq!((key.kind, key.rsa.as_ref().map(RsaPublic::bits)), ("rsa", Some(1024)));
        let mut info = der(0x02, &[0]);
        info.extend(der(0x30, &der(0x06, &[0x2b, 0x65, 0x70])));
        info.extend(der(0x04, &der(0x04, &[1; 32])));
        assert_eq!(private_key(&pem("PRIVATE KEY", &der(0x30, &info))).map(|key| key.kind), Some("ed25519"));
        assert_eq!(private_key("-----BEGIN PRIVATE KEY-----\n!!\n-----END PRIVATE KEY-----"), None);
        assert_eq!(certificate("not a certificate"), None);
    }

    #[test]
    fn a_certificate_reads_as_node_shows_it() {
        let cert = x509(include_str!("fixtures/assertion_cert.pem")).unwrap();
        assert_eq!(cert.subject, "C=US\nO=Acme Corp\nCN=gateway.example.com");
        assert_eq!(node_time(&cert.valid_from), "Dec  9 09:30:15 2026 GMT");
        assert_eq!(node_time(&cert.valid_to), "Dec  6 09:30:15 2036 GMT");
        assert_eq!(cert.thumbprint(), "F02409715291EC202E22736C617A5ABD37E86724");
        assert_eq!(escape_2253("#a,b "), "\\#a\\,b\\ ");
        assert_eq!(attribute_name(&[0x2b, 0x06, 0x01, 0x04, 0x01, 0x82, 0x37, 0x3c, 0x02, 0x01, 0x03]), "1.3.6.1.4.1.311.60.2.1.3");
    }
}
