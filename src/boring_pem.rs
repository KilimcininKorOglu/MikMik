use crate::{ecdsa_small, rsa_small};

#[derive(Clone, Copy)]
pub enum Lib {
    Bn = 3,
    Rsa = 4,
    Evp = 6,
    Pem = 9,
    Dsa = 10,
    Asn1 = 12,
    Ec = 15,
}

impl Lib {
    fn name(self) -> &'static str {
        match self {
            Lib::Bn => "bignum routines",
            Lib::Rsa => "RSA routines",
            Lib::Evp => "public key routines",
            Lib::Pem => "PEM routines",
            Lib::Dsa => "DSA routines",
            Lib::Asn1 => "ASN.1 encoding routines",
            Lib::Ec => "elliptic curve routines",
        }
    }
}

pub fn openssl_error(lib: Lib, reason: u32, name: &str) -> String {
    format!("error:{:08x}:{}:OPENSSL_internal:{name}", ((lib as u32) << 24) | reason, lib.name())
}

const PASSPHRASE: &str = "Passphrase required for encrypted key";

const RSA_ENCRYPTION: [u8; 9] = [0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01];
const EC_PUBLIC_KEY: [u8; 7] = [0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
const PRIME_FIELD: [u8; 7] = [0x2a, 0x86, 0x48, 0xce, 0x3d, 0x01, 0x01];
const ED25519: [u8; 3] = [0x2b, 0x65, 0x70];
const X25519: [u8; 3] = [0x2b, 0x65, 0x6e];
const DSA: [u8; 7] = [0x2a, 0x86, 0x48, 0xce, 0x38, 0x04, 0x01];
const ML_DSA: [[u8; 9]; 3] = [
    [0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x03, 0x11],
    [0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x03, 0x12],
    [0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x03, 0x13],
];
const ML_KEM: [[u8; 9]; 2] = [
    [0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x04, 0x02],
    [0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x04, 0x03],
];

fn pem(reason: u32, name: &str) -> String {
    openssl_error(Lib::Pem, reason, name)
}

fn asn1(reason: u32, name: &str) -> String {
    openssl_error(Lib::Asn1, reason, name)
}

fn asn1_decode_error() -> String {
    asn1(0x6d, "DECODE_ERROR")
}

fn evp(reason: u32, name: &str) -> String {
    openssl_error(Lib::Evp, reason, name)
}

fn evp_decode_error() -> String {
    evp(0x66, "DECODE_ERROR")
}

fn ec(reason: u32, name: &str) -> String {
    openssl_error(Lib::Ec, reason, name)
}

fn dsa(reason: u32, name: &str) -> String {
    openssl_error(Lib::Dsa, reason, name)
}

pub enum PrivateKey {
    Rsa { key: rsa_small::Key, der: Vec<u8> },
    Ec { key: ecdsa_small::Key, pkcs8: Option<Vec<u8>> },
}

enum Parsed {
    Rsa { key: rsa_small::Key, der: Vec<u8> },
    Ec { key: ecdsa_small::Key, pkcs8: Option<Vec<u8>> },
    Dsa,
    Ed25519,
    X25519,
    MlDsa,
    MlKem,
}

#[derive(PartialEq)]
enum Kind {
    Rsa,
    Ec,
    Dsa,
}

impl Parsed {
    fn kind(&self) -> Option<Kind> {
        match self {
            Parsed::Rsa { .. } => Some(Kind::Rsa),
            Parsed::Ec { .. } => Some(Kind::Ec),
            Parsed::Dsa => Some(Kind::Dsa),
            _ => None,
        }
    }

    fn signing_key(self) -> Result<PrivateKey, String> {
        match self {
            Parsed::Rsa { key, der } => Ok(PrivateKey::Rsa { key, der }),
            Parsed::Ec { key, pkcs8 } => Ok(PrivateKey::Ec { key, pkcs8 }),
            Parsed::Dsa => Err(evp(0x80, "UNSUPPORTED_ALGORITHM")),
            Parsed::X25519 | Parsed::MlKem => Err(evp(0x7d, "OPERATION_NOT_SUPPORTED_FOR_THIS_KEYTYPE")),
            // `sign_message` only, and no `ctrl` that takes a digest.
            Parsed::Ed25519 | Parsed::MlDsa => Err(evp(0x65, "COMMAND_NOT_SUPPORTED")),
        }
    }
}

pub fn read_private_key(text: &str) -> Result<PrivateKey, String> {
    let mut lines = Lines(text.as_bytes());
    let block = loop {
        let block = read_block(&mut lines)?;
        if matches!(
            block.name.as_slice(),
            b"ENCRYPTED PRIVATE KEY" | b"PRIVATE KEY" | b"RSA PRIVATE KEY" | b"EC PRIVATE KEY" | b"DSA PRIVATE KEY"
        ) {
            break block;
        }
    };
    if cipher_info(&block.header)? {
        // `PEM_do_header` asks for the passphrase there is none of.
        return Err(PASSPHRASE.into());
    }
    let data = block.data.as_slice();
    let parsed = match block.name.as_slice() {
        b"PRIVATE KEY" => private_key_info(pkcs8_template(data)?)?,
        b"ENCRYPTED PRIVATE KEY" => {
            x509_sig_template(data)?;
            return Err(PASSPHRASE.into());
        }
        b"RSA PRIVATE KEY" => legacy_key(data, Kind::Rsa)?,
        b"EC PRIVATE KEY" => legacy_key(data, Kind::Ec)?,
        _ => legacy_key(data, Kind::Dsa)?,
    };
    parsed.signing_key()
}

fn legacy_key(data: &[u8], kind: Kind) -> Result<Parsed, String> {
    let own = match kind {
        Kind::Rsa => rsa_private_key(data).map(|(key, _)| Parsed::Rsa { key, der: first_element(data) }),
        Kind::Ec => ec_private_key(data, None).map(|(key, _)| Parsed::Ec { key, pkcs8: None }),
        Kind::Dsa => dsa_private_key(data).map(|()| Parsed::Dsa),
    };
    if let Ok(parsed) = own {
        return Ok(parsed);
    }
    let parsed = private_key_info(data)?;
    if parsed.kind() != Some(kind) {
        return Err(evp(0x67, "DIFFERENT_KEY_TYPES"));
    }
    Ok(parsed)
}

struct Block {
    name: Vec<u8>,
    header: Vec<u8>,
    data: Vec<u8>,
}

struct Lines<'a>(&'a [u8]);

impl Lines<'_> {
    fn next_line(&mut self) -> Option<Vec<u8>> {
        if self.0.is_empty() {
            return None;
        }
        let limit = self.0.len().min(253);
        let take = self.0[..limit].iter().position(|byte| *byte == b'\n').map_or(limit, |at| at + 1);
        let (raw, rest) = self.0.split_at(take);
        self.0 = rest;
        let end = raw.iter().rposition(|byte| *byte > b' ' && *byte < 0x80).map_or(0, |at| at + 1);
        let mut line = raw[..end].to_vec();
        line.push(b'\n');
        Some(line)
    }
}

fn read_block(lines: &mut Lines) -> Result<Block, String> {
    let name = loop {
        let line = lines.next_line().ok_or_else(|| pem(0x6e, "NO_START_LINE"))?;
        if let Some(rest) = line.strip_prefix(b"-----BEGIN ") {
            if let Some(name) = rest.strip_suffix(b"-----\n") {
                break name.to_vec();
            }
        }
    };
    let mut last = Vec::new();
    let mut read_until_end = |out: &mut Vec<u8>, stop_at_blank: bool| -> bool {
        while let Some(line) = lines.next_line() {
            last = line;
            if stop_at_blank && last == b"\n" {
                return true;
            }
            if last.starts_with(b"-----END ") {
                return false;
            }
            out.extend_from_slice(&last);
        }
        false
    };
    let mut header = Vec::new();
    let mut body = Vec::new();
    if read_until_end(&mut header, true) {
        read_until_end(&mut body, false);
    } else {
        std::mem::swap(&mut header, &mut body);
    }
    let mut end = b"-----END ".to_vec();
    end.extend_from_slice(&name);
    end.extend_from_slice(b"-----\n");
    if last != end {
        return Err(pem(0x66, "BAD_END_LINE"));
    }
    let data = decode_base64(&body).ok_or_else(|| pem(0x64, "BAD_BASE64_DECODE"))?;
    if data.is_empty() {
        return Err(pem(0x74, "NO_DATA"));
    }
    Ok(Block { name, header, data })
}

fn cipher_info(header: &[u8]) -> Result<bool, String> {
    if header.is_empty() || header[0] == b'\n' {
        return Ok(false);
    }
    let rest = header.strip_prefix(b"Proc-Type: ").ok_or_else(|| pem(0x6d, "NOT_PROC_TYPE"))?;
    let rest = rest.strip_prefix(b"4,").ok_or_else(|| pem(0x73, "UNSUPPORTED_PROC_TYPE_VERSION"))?;
    if !rest.starts_with(b"ENCRYPTED") {
        return Err(pem(0x6c, "NOT_ENCRYPTED"));
    }
    let newline = rest.iter().position(|byte| *byte == b'\n').ok_or_else(|| pem(0x70, "SHORT_HEADER"))?;
    let rest = rest[newline + 1..].strip_prefix(b"DEK-Info: ").ok_or_else(|| pem(0x6b, "NOT_DEK_INFO"))?;
    let name_end = rest.iter().position(|byte| !(byte.is_ascii_uppercase() || *byte == b'-' || byte.is_ascii_digit())).unwrap_or(rest.len());
    let iv_length = match &rest[..name_end] {
        b"DES-CBC" | b"DES-EDE3-CBC" => 8,
        b"AES-128-CBC" | b"AES-192-CBC" | b"AES-256-CBC" => 16,
        _ => return Err(pem(0x72, "UNSUPPORTED_ENCRYPTION")),
    };
    // The byte after the name is skipped unchecked; then the IV's hex digits.
    let iv = rest.get(name_end + 1..).unwrap_or(&[]);
    if iv.len() < 2 * iv_length || !iv[..2 * iv_length].iter().all(u8::is_ascii_hexdigit) {
        return Err(pem(0x67, "BAD_IV_CHARS"));
    }
    Ok(true)
}

fn decode_base64(text: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let mut quad = [0u8; 4];
    let mut used = 0;
    let mut finished = false;
    for &byte in text {
        if matches!(byte, b' ' | b'\t' | b'\r' | b'\n') {
            continue;
        }
        if finished {
            return None;
        }
        quad[used] = byte;
        used += 1;
        if used == 4 {
            used = 0;
            let mut value = 0u32;
            for &symbol in &quad {
                let digit = match symbol {
                    b'A'..=b'Z' => symbol - b'A',
                    b'a'..=b'z' => symbol - b'a' + 26,
                    b'0'..=b'9' => symbol - b'0' + 52,
                    b'+' => 62,
                    b'/' => 63,
                    b'=' => 0,
                    _ => return None,
                };
                value = (value << 6) | u32::from(digit);
            }
            let padding = quad.map(|symbol| symbol == b'=');
            let bytes = match padding {
                [false, false, false, false] => 3,
                [false, false, false, true] => 2,
                [false, false, true, true] => 1,
                _ => return None,
            };
            out.extend_from_slice(&value.to_be_bytes()[1..1 + bytes]);
            finished = bytes < 3;
        }
    }
    (used == 0).then_some(out)
}

#[derive(Clone, Copy, PartialEq)]
struct Tag {
    class: u8,
    constructed: bool,
    number: u32,
}

impl Tag {
    const fn universal(number: u32) -> Tag {
        Tag { class: 0, constructed: false, number }
    }
}

fn any_element(input: &[u8]) -> Option<(Tag, usize, &[u8], &[u8])> {
    let (&first, mut rest) = input.split_first()?;
    let mut number = u32::from(first & 0x1f);
    if number == 0x1f {
        let mut value = 0u64;
        loop {
            let (&byte, after) = rest.split_first()?;
            rest = after;
            if value >> 57 != 0 || (value == 0 && byte == 0x80) {
                return None;
            }
            value = (value << 7) | u64::from(byte & 0x7f);
            if byte & 0x80 == 0 {
                break;
            }
        }
        if value > 0x1fff_ffff || value < 0x1f {
            return None;
        }
        number = value as u32;
    }
    let tag = Tag { class: first >> 6, constructed: first & 0x20 != 0, number };
    if tag.class == 0 && number == 0 {
        return None;
    }
    let (&length_byte, mut rest) = rest.split_first()?;
    let length = if length_byte < 0x80 {
        length_byte as usize
    } else {
        let count = (length_byte & 0x7f) as usize;
        if count == 0 || count > 4 || rest.len() < count || rest[0] == 0 {
            return None;
        }
        let length = rest[..count].iter().fold(0usize, |length, byte| (length << 8) | *byte as usize);
        if length < 0x80 {
            return None;
        }
        rest = &rest[count..];
        length
    };
    let header = input.len() - rest.len();
    if rest.len() < length {
        return None;
    }
    Some((tag, header, &input[..header + length], &rest[length..]))
}

fn take<'a>(input: &mut &'a [u8], tag: u8) -> Option<&'a [u8]> {
    let (_, header, element, rest) = any_element(*input)?;
    if element[0] != tag || tag & 0x1f == 0x1f {
        return None;
    }
    *input = rest;
    Some(&element[header..])
}

fn peek(input: &[u8], tag: u8) -> bool {
    input.first() == Some(&tag)
}

fn first_element(input: &[u8]) -> Vec<u8> {
    any_element(input).map_or_else(Vec::new, |(_, _, element, _)| element.to_vec())
}

fn valid_integer(contents: &[u8]) -> bool {
    match contents {
        [] => false,
        [0x00, next, ..] => next & 0x80 != 0,
        [0xff, next, ..] => next & 0x80 == 0,
        _ => true,
    }
}

fn unsigned_integer(contents: &[u8]) -> bool {
    valid_integer(contents) && contents[0] & 0x80 == 0
}

fn take_u64(input: &mut &[u8]) -> Option<u64> {
    let contents = take(input, 0x02)?;
    if !unsigned_integer(contents) || contents.len() > 9 || (contents.len() == 9 && contents[0] != 0) {
        return None;
    }
    Some(contents.iter().fold(0u64, |value, byte| (value << 8) | u64::from(*byte)))
}

fn valid_oid(contents: &[u8]) -> bool {
    !contents.is_empty()
        && contents.last().is_some_and(|byte| byte & 0x80 == 0)
        && contents.iter().enumerate().all(|(at, byte)| *byte != 0x80 || (at > 0 && contents[at - 1] & 0x80 != 0))
}

fn parse_object<'a>(input: &mut &'a [u8]) -> Result<&'a [u8], String> {
    let contents = take(input, 0x06).ok_or_else(asn1_decode_error)?;
    if !valid_oid(contents) {
        return Err(asn1(0x92, "INVALID_OBJECT_ENCODING"));
    }
    Ok(contents)
}

fn parse_any(input: &mut &[u8]) -> Result<(), String> {
    let (tag, header, element, rest) = any_element(*input).ok_or_else(asn1_decode_error)?;
    *input = rest;
    let body = &element[header..];
    if tag == Tag::universal(6) {
        return if valid_oid(body) { Ok(()) } else { Err(asn1(0x92, "INVALID_OBJECT_ENCODING")) };
    }
    if tag == Tag::universal(5) {
        return if body.is_empty() { Ok(()) } else { Err(asn1_decode_error()) };
    }
    if tag == Tag::universal(1) {
        return if matches!(body, [0x00] | [0xff]) { Ok(()) } else { Err(asn1_decode_error()) };
    }
    if tag.class == 0 && tag.number <= 36 && tag.number != 15 {
        if matches!(tag.number, 8 | 11 | 16 | 17 | 29) {
            if !tag.constructed {
                return Err(asn1(0xb2, "TYPE_NOT_CONSTRUCTED"));
            }
        } else if tag.constructed {
            return Err(asn1(0xb3, "TYPE_NOT_PRIMITIVE"));
        }
    }
    if tag.class == 0 && tag.number > 0xff {
        return Err(asn1_decode_error());
    }
    if tag.class != 0 || tag.constructed {
        return Ok(());
    }
    match tag.number {
        2 | 10 if !valid_integer(body) => Err(asn1(0xc4, "INVALID_INTEGER")),
        3 => bit_string(body),
        28 if !characters(body, utf32_char) => Err(asn1(0x95, "INVALID_UNIVERSALSTRING")),
        30 if !characters(body, ucs2_char) => Err(asn1(0x8e, "INVALID_BMPSTRING")),
        12 if !characters(body, utf8_char) => Err(asn1(0x96, "INVALID_UTF8STRING")),
        23 if !rfc5280_time(body, false, true) => Err(asn1_decode_error()),
        24 if !rfc5280_time(body, true, false) => Err(asn1_decode_error()),
        _ => Ok(()),
    }
}

fn bit_string(body: &[u8]) -> Result<(), String> {
    let Some((&padding, bits)) = body.split_first() else { return Err(asn1(0xae, "STRING_TOO_SHORT")) };
    if padding > 7 {
        return Err(asn1(0x8d, "INVALID_BIT_STRING_BITS_LEFT"));
    }
    if padding != 0 && !bits.last().is_some_and(|last| last & ((1u8 << padding) - 1) == 0) {
        return Err(asn1(0xc2, "INVALID_BIT_STRING_PADDING"));
    }
    Ok(())
}

fn valid_code_point(value: u32) -> bool {
    !(value > 0x10ffff || value & 0xfffe == 0xfffe || (0xfdd0..=0xfdef).contains(&value) || (0xd800..=0xdfff).contains(&value))
}

fn characters(mut body: &[u8], next: fn(&mut &[u8]) -> bool) -> bool {
    while !body.is_empty() {
        if !next(&mut body) {
            return false;
        }
    }
    true
}

fn utf32_char(body: &mut &[u8]) -> bool {
    let Some((unit, rest)) = body.split_first_chunk::<4>() else { return false };
    *body = rest;
    valid_code_point(u32::from_be_bytes(*unit))
}

fn ucs2_char(body: &mut &[u8]) -> bool {
    let Some((unit, rest)) = body.split_first_chunk::<2>() else { return false };
    *body = rest;
    valid_code_point(u32::from(u16::from_be_bytes(*unit)))
}

fn utf8_char(body: &mut &[u8]) -> bool {
    let Some((&lead, mut rest)) = body.split_first() else { return false };
    let (mut value, count, lower) = match lead {
        0x00..=0x7f => {
            *body = rest;
            return true;
        }
        _ if lead & 0xe0 == 0xc0 => (u32::from(lead & 0x1f), 1, 0x80),
        _ if lead & 0xf0 == 0xe0 => (u32::from(lead & 0x0f), 2, 0x800),
        _ if lead & 0xf8 == 0xf0 => (u32::from(lead & 0x07), 3, 0x10000),
        _ => return false,
    };
    for _ in 0..count {
        let Some((&next, after)) = rest.split_first() else { return false };
        if next & 0xc0 != 0x80 {
            return false;
        }
        value = (value << 6) | u32::from(next & 0x3f);
        rest = after;
    }
    *body = rest;
    valid_code_point(value) && value >= lower
}

fn two_digits(rest: &mut &[u8]) -> Option<u32> {
    let (digits, after) = rest.split_first_chunk::<2>()?;
    if !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    *rest = after;
    Some(u32::from(digits[0] - b'0') * 10 + u32::from(digits[1] - b'0'))
}

fn rfc5280_time(body: &[u8], generalized: bool, allow_offset: bool) -> bool {
    let mut rest = body;
    let parsed = (|| -> Option<()> {
        let rest = &mut rest;
        let year = if generalized {
            two_digits(rest)? * 100 + two_digits(rest)?
        } else {
            let year = 1900 + two_digits(rest)?;
            let year = if year < 1950 { year + 100 } else { year };
            if year >= 2050 {
                return None;
            }
            year
        };
        let month = two_digits(rest)?;
        if !(1..=12).contains(&month) {
            return None;
        }
        let day = two_digits(rest)?;
        let days = match month {
            4 | 6 | 9 | 11 => 30,
            2 if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
            2 => 28,
            _ => 31,
        };
        if day < 1 || day > days || two_digits(rest)? > 23 || two_digits(rest)? > 59 || two_digits(rest)? > 59 {
            return None;
        }
        let (&zone, after) = rest.split_first()?;
        *rest = after;
        match zone {
            b'Z' => {}
            b'+' | b'-' if allow_offset => {
                if two_digits(rest)? > 23 || two_digits(rest)? > 59 {
                    return None;
                }
            }
            _ => return None,
        }
        Some(())
    })();
    parsed.is_some() && rest.is_empty()
}

fn algorithm_template(seq: &mut &[u8]) -> Result<(), String> {
    let mut algorithm = take(seq, 0x30).ok_or_else(asn1_decode_error)?;
    parse_object(&mut algorithm)?;
    if !algorithm.is_empty() {
        parse_any(&mut algorithm)?;
    }
    if !algorithm.is_empty() {
        return Err(asn1_decode_error());
    }
    Ok(())
}

fn attributes_template(seq: &mut &[u8]) -> Result<(), String> {
    if !peek(seq, 0xa0) {
        return Ok(());
    }
    let mut set = take(seq, 0xa0).ok_or_else(asn1_decode_error)?;
    while !set.is_empty() {
        let mut attribute = take(&mut set, 0x30).ok_or_else(asn1_decode_error)?;
        parse_object(&mut attribute)?;
        let mut values = take(&mut attribute, 0x31).ok_or_else(asn1_decode_error)?;
        while !values.is_empty() {
            parse_any(&mut values)?;
        }
        if !attribute.is_empty() {
            return Err(asn1(0xa8, "SEQUENCE_LENGTH_MISMATCH"));
        }
    }
    Ok(())
}

fn pkcs8_template(data: &[u8]) -> Result<&[u8], String> {
    let mut input = data;
    let mut seq = take(&mut input, 0x30).ok_or_else(asn1_decode_error)?;
    let version = take(&mut seq, 0x02).ok_or_else(asn1_decode_error)?;
    if !valid_integer(version) {
        return Err(asn1(0xc4, "INVALID_INTEGER"));
    }
    algorithm_template(&mut seq)?;
    take(&mut seq, 0x04).ok_or_else(asn1_decode_error)?;
    attributes_template(&mut seq)?;
    if !seq.is_empty() {
        return Err(asn1(0xa8, "SEQUENCE_LENGTH_MISMATCH"));
    }
    Ok(&data[..data.len() - input.len()])
}

fn x509_sig_template(data: &[u8]) -> Result<(), String> {
    let mut input = data;
    let mut seq = take(&mut input, 0x30).ok_or_else(asn1_decode_error)?;
    algorithm_template(&mut seq)?;
    take(&mut seq, 0x04).ok_or_else(asn1_decode_error)?;
    if !seq.is_empty() {
        return Err(asn1(0xa8, "SEQUENCE_LENGTH_MISMATCH"));
    }
    Ok(())
}

fn private_key_info(data: &[u8]) -> Result<Parsed, String> {
    let mut input = data;
    let mut info = take(&mut input, 0x30).ok_or_else(evp_decode_error)?;
    let pkcs8 = &data[..data.len() - input.len()];
    if take_u64(&mut info) != Some(0) {
        return Err(evp_decode_error());
    }
    let mut params = take(&mut info, 0x30).ok_or_else(evp_decode_error)?;
    let oid = take(&mut params, 0x06).ok_or_else(evp_decode_error)?;
    let mut key = take(&mut info, 0x04).ok_or_else(evp_decode_error)?;
    if oid == EC_PUBLIC_KEY {
        for curve in 0..ecdsa_small::CURVE_COUNT {
            let mut copy = params;
            match ec_parameters(&mut copy, &[curve]) {
                Err(ParamError::UnknownGroup) => continue,
                Err(ParamError::Other(error)) => return Err(error),
                Ok(_) => {}
            }
            if !copy.is_empty() {
                return Err(evp_decode_error());
            }
            let (ec_key, rest) = ec_private_key(key, Some(curve))?;
            if !rest.is_empty() {
                return Err(evp_decode_error());
            }
            return Ok(Parsed::Ec { key: ec_key, pkcs8: Some(pkcs8.to_vec()) });
        }
    } else if oid == ED25519 || oid == X25519 {
        let inner = take(&mut key, 0x04);
        if !params.is_empty() || !key.is_empty() || inner.map(<[u8]>::len) != Some(32) {
            return Err(evp_decode_error());
        }
        return Ok(if oid == ED25519 { Parsed::Ed25519 } else { Parsed::X25519 });
    } else if oid == RSA_ENCRYPTION {
        if params != [0x05, 0x00] {
            return Err(evp_decode_error());
        }
        let (rsa, rest) = rsa_private_key(key)?;
        if !rest.is_empty() {
            return Err(openssl_error(Lib::Rsa, 0x64, "BAD_ENCODING"));
        }
        return Ok(Parsed::Rsa { key: rsa, der: key.to_vec() });
    } else if let Some(seed) = ML_DSA.iter().any(|known| oid == known).then_some(32).or(ML_KEM.iter().any(|known| oid == known).then_some(64)) {
        if !params.is_empty() {
            return Err(evp_decode_error());
        }
        let found = take(&mut key, 0x80).ok_or_else(|| evp(0x8b, "PRIVATE_KEY_WAS_NOT_SEED"))?;
        if !key.is_empty() || found.len() != seed {
            return Err(evp_decode_error());
        }
        return Ok(if seed == 32 { Parsed::MlDsa } else { Parsed::MlKem });
    } else if oid == DSA {
        let mut copy = params;
        let (p, q, g) = dsa_parameters(&mut copy)?;
        if !copy.is_empty() {
            return Err(evp_decode_error());
        }
        let private = bn_unsigned(&mut key)?;
        if !key.is_empty() {
            return Err(evp_decode_error());
        }
        dsa_check(&p, &q, &g, None, Some(private))?;
        return Ok(Parsed::Dsa);
    }
    Err(evp(0x80, "UNSUPPORTED_ALGORITHM"))
}

pub fn rsa_private_key(der: &[u8]) -> Result<(rsa_small::Key, &[u8]), String> {
    let rsa_bad_encoding = || openssl_error(Lib::Rsa, 0x64, "BAD_ENCODING");
    let mut input = der;
    let mut seq = take(&mut input, 0x30).ok_or_else(rsa_bad_encoding)?;
    match take_u64(&mut seq) {
        None => return Err(rsa_bad_encoding()),
        Some(0) => {}
        Some(_) => return Err(openssl_error(Lib::Rsa, 0x6a, "BAD_VERSION")),
    }
    let mut integers: [&[u8]; 8] = [&[]; 8];
    for slot in integers.iter_mut() {
        *slot = bn_unsigned(&mut seq)?;
    }
    if !seq.is_empty() {
        return Err(rsa_bad_encoding());
    }
    let key = rsa_small::Key::from_integers(integers);
    key.check()?;
    Ok((key, input))
}

fn bn_unsigned<'a>(input: &mut &'a [u8]) -> Result<&'a [u8], String> {
    let contents = take(input, 0x02)
        .filter(|contents| valid_integer(contents))
        .ok_or_else(|| openssl_error(Lib::Bn, 0x75, "BAD_ENCODING"))?;
    if contents[0] & 0x80 != 0 {
        return Err(openssl_error(Lib::Bn, 0x6d, "NEGATIVE_NUMBER"));
    }
    Ok(contents)
}

enum ParamError {
    UnknownGroup,
    Other(String),
}

fn ec_parameters(input: &mut &[u8], allowed: &[usize]) -> Result<usize, ParamError> {
    let decode = || ParamError::Other(ec(0x80, "DECODE_ERROR"));
    if !peek(input, 0x30) {
        let oid = take(input, 0x06).ok_or_else(decode)?;
        return ecdsa_small::curve_by_oid(oid).filter(|curve| allowed.contains(curve)).ok_or(ParamError::UnknownGroup);
    }
    let mut params = take(input, 0x30).ok_or_else(decode)?;
    if take_u64(&mut params) != Some(1) {
        return Err(decode());
    }
    let mut field = take(&mut params, 0x30).ok_or_else(decode)?;
    if take(&mut field, 0x06) != Some(&PRIME_FIELD[..]) {
        return Err(decode());
    }
    let prime = take(&mut field, 0x02).filter(|prime| unsigned_integer(prime)).ok_or_else(decode)?;
    if !field.is_empty() {
        return Err(decode());
    }
    let mut curve = take(&mut params, 0x30).ok_or_else(decode)?;
    let a = take(&mut curve, 0x04).ok_or_else(decode)?;
    let b = take(&mut curve, 0x04).ok_or_else(decode)?;
    if peek(curve, 0x03) {
        take(&mut curve, 0x03).ok_or_else(decode)?;
    }
    if !curve.is_empty() {
        return Err(decode());
    }
    let base = take(&mut params, 0x04).ok_or_else(decode)?;
    let order = take(&mut params, 0x02).filter(|order| unsigned_integer(order)).ok_or_else(decode)?;
    let cofactor = if peek(params, 0x02) { Some(take(&mut params, 0x02).ok_or_else(decode)?) } else { None };
    if !params.is_empty() {
        return Err(decode());
    }
    if cofactor.is_some_and(|cofactor| cofactor != [1]) {
        return Err(ParamError::UnknownGroup);
    }
    let Some((&0x04, point)) = base.split_first() else { return Err(ParamError::Other(ec(0x6f, "INVALID_FORM"))) };
    if point.len() % 2 != 0 {
        return Err(decode());
    }
    let (x, y) = point.split_at(point.len() / 2);
    let explicit = ecdsa_small::Explicit { prime, a, b, x, y, order };
    ecdsa_small::curve_by_explicit(&explicit, allowed).ok_or(ParamError::UnknownGroup)
}

fn ec_private_key(data: &[u8], group: Option<usize>) -> Result<(ecdsa_small::Key, &[u8]), String> {
    let decode = || ec(0x80, "DECODE_ERROR");
    let mut input = data;
    let mut seq = take(&mut input, 0x30).ok_or_else(decode)?;
    if take_u64(&mut seq) != Some(1) {
        return Err(decode());
    }
    let scalar = take(&mut seq, 0x04).ok_or_else(decode)?;
    let all: Vec<usize> = (0..ecdsa_small::CURVE_COUNT).collect();
    let allowed = group.map_or(all, |curve| vec![curve]);
    let mut curve = group;
    if peek(seq, 0xa0) {
        let mut child = take(&mut seq, 0xa0).ok_or_else(decode)?;
        match ec_parameters(&mut child, &allowed) {
            Ok(found) => curve = Some(found),
            Err(ParamError::UnknownGroup) if group.is_some() => return Err(ec(0x82, "GROUP_MISMATCH")),
            Err(ParamError::UnknownGroup) => return Err(ec(0x7b, "UNKNOWN_GROUP")),
            Err(ParamError::Other(error)) => return Err(error),
        }
        if !child.is_empty() {
            return Err(decode());
        }
    }
    let curve = curve.ok_or_else(|| ec(0x72, "MISSING_PARAMETERS"))?;
    let key = ecdsa_small::Key::from_scalar(curve, scalar)?;
    let mut public = None;
    if peek(seq, 0xa1) {
        let mut child = take(&mut seq, 0xa1).ok_or_else(decode)?;
        let bits = take(&mut child, 0x03).ok_or_else(decode)?;
        let Some((&0, point)) = bits.split_first() else { return Err(decode()) };
        if point.is_empty() {
            return Err(decode());
        }
        public = Some(key.decode_public(point)?);
        if !child.is_empty() {
            return Err(decode());
        }
    }
    if !seq.is_empty() {
        return Err(decode());
    }
    if public.is_some_and(|point| !key.public_matches(&point)) {
        return Err(ec(0x71, "INVALID_PRIVATE_KEY"));
    }
    Ok((key, input))
}

fn dsa_parameters<'a>(input: &mut &'a [u8]) -> Result<(&'a [u8], &'a [u8], &'a [u8]), String> {
    let decode = || dsa(0x69, "DECODE_ERROR");
    let mut seq = take(input, 0x30).ok_or_else(decode)?;
    let p = bn_unsigned(&mut seq)?;
    let q = bn_unsigned(&mut seq)?;
    let g = bn_unsigned(&mut seq)?;
    if !seq.is_empty() {
        return Err(decode());
    }
    dsa_check(p, q, g, None, None)?;
    Ok((p, q, g))
}

fn dsa_private_key(data: &[u8]) -> Result<(), String> {
    let decode = || dsa(0x69, "DECODE_ERROR");
    let mut input = data;
    let mut seq = take(&mut input, 0x30).ok_or_else(decode)?;
    match take_u64(&mut seq) {
        None => return Err(decode()),
        Some(0) => {}
        Some(_) => return Err(dsa(0x68, "BAD_VERSION")),
    }
    let mut values: [&[u8]; 5] = [&[]; 5];
    for slot in values.iter_mut() {
        *slot = bn_unsigned(&mut seq)?;
    }
    if !seq.is_empty() {
        return Err(decode());
    }
    let [p, q, g, public, private] = values;
    dsa_check(p, q, g, Some(public), Some(private))
}

fn dsa_check(p: &[u8], q: &[u8], g: &[u8], public: Option<&[u8]>, private: Option<&[u8]>) -> Result<(), String> {
    use crate::limbs::{bits, compare, from_be, is_odd, is_zero};
    use std::cmp::Ordering::Less;
    let invalid = || dsa(0x6b, "INVALID_PARAMETERS");
    let (p, q, g) = (from_be(p), from_be(q), from_be(g));
    if is_zero(&p) || is_zero(&q) || !is_odd(&p) || !is_odd(&q) || compare(&q, &p) != Less || is_zero(&g) || compare(&g, &p) != Less {
        return Err(invalid());
    }
    if !matches!(bits(&q), 160 | 224 | 256) {
        return Err(dsa(0x64, "BAD_Q_VALUE"));
    }
    if bits(&p) > 10_000 {
        return Err(dsa(0x66, "MODULUS_TOO_LARGE"));
    }
    if let Some(public) = public.map(from_be) {
        if is_zero(&public) || compare(&public, &p) != Less {
            return Err(invalid());
        }
    }
    if let Some(private) = private.map(from_be) {
        if is_zero(&private) || compare(&private, &q) != Less {
            return Err(invalid());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rsa_small::fixtures::*;
    use base64::Engine;

    fn wrap(label: &str, der: &[u8]) -> String {
        let body = base64::engine::general_purpose::STANDARD.encode(der);
        let lines: Vec<&str> = body.as_bytes().chunks(64).map(|line| std::str::from_utf8(line).unwrap()).collect();
        format!("-----BEGIN {label}-----\n{}\n-----END {label}-----\n", lines.join("\n"))
    }

    fn tlv(tag: u8, body: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        match body.len() {
            length @ 0..=0x7f => out.push(length as u8),
            length @ 0x80..=0xff => out.extend([0x81, length as u8]),
            length => out.extend([0x82, (length >> 8) as u8, length as u8]),
        }
        out.extend_from_slice(body);
        out
    }

    fn failure(text: &str) -> String {
        read_private_key(text).err().expect("the key must be refused")
    }

    fn pkcs8(algorithm: &[u8], key: &[u8], fields: &[u8]) -> Vec<u8> {
        tlv(0x30, &[tlv(0x02, &[0]), tlv(0x30, algorithm), tlv(0x04, key), fields.to_vec()].concat())
    }

    fn rsa_algorithm() -> Vec<u8> {
        [tlv(0x06, &RSA_ENCRYPTION), vec![0x05, 0x00]].concat()
    }

    #[test]
    fn keys_the_reference_signs_with_are_read() {
        let pkcs8 = der(KEY_1024_PKCS8);
        let pkcs1 = der(KEY_1024_PKCS1);
        for text in [wrap("PRIVATE KEY", &pkcs8), wrap("RSA PRIVATE KEY", &pkcs1), wrap("RSA PRIVATE KEY", &pkcs8)] {
            let Ok(PrivateKey::Rsa { key, der }) = read_private_key(&text) else { panic!("not read as RSA") };
            assert_eq!(der, pkcs1);
            assert_eq!(key.sign_sha256(MESSAGE).unwrap(), hex(SIGNATURE_1024));
        }
        let ec = der(KEY_P256_PKCS8);
        let Ok(PrivateKey::Ec { key, pkcs8: Some(pkcs8) }) = read_private_key(&wrap("PRIVATE KEY", &ec)) else { panic!("not read as EC") };
        assert_eq!((key.curve(), pkcs8.as_slice()), (ecdsa_small::P256, ec.as_slice()));
        let mut inner = &pkcs8[..];
        let mut info = take(&mut inner, 0x30).unwrap();
        take(&mut info, 0x02).unwrap();
        take(&mut info, 0x30).unwrap();
        let sec1 = take(&mut info, 0x04).unwrap();
        let mut body = take(&mut &sec1[..], 0x30).unwrap();
        let version = tlv(0x02, take(&mut body, 0x02).unwrap());
        let scalar = tlv(0x04, take(&mut body, 0x04).unwrap());
        let named = tlv(0xa0, &tlv(0x06, &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07]));
        let with_curve = tlv(0x30, &[version.clone(), scalar.clone(), named, body.to_vec()].concat());
        assert!(matches!(read_private_key(&wrap("EC PRIVATE KEY", &with_curve)), Ok(PrivateKey::Ec { pkcs8: None, .. })));
        let without_curve = tlv(0x30, &[version, scalar, body.to_vec()].concat());
        assert_eq!(failure(&wrap("EC PRIVATE KEY", &without_curve)), "error:06000066:public key routines:OPENSSL_internal:DECODE_ERROR");
    }

    #[test]
    fn unreadable_keys_report_boringssl_first_error() {
        let pkcs8 = der(KEY_1024_PKCS8);
        assert_eq!(
            failure("-----BEGIN PRIVATE KEY-----\nthis is not base64!\n-----END PRIVATE KEY-----\n"),
            "error:09000064:PEM routines:OPENSSL_internal:BAD_BASE64_DECODE"
        );
        assert_eq!(failure(&wrap("PUBLIC KEY", &pkcs8)), "error:0900006e:PEM routines:OPENSSL_internal:NO_START_LINE");
        assert_eq!(failure(KEY_1024_PKCS8), "error:0900006e:PEM routines:OPENSSL_internal:NO_START_LINE");
        assert_eq!(
            failure(&wrap("PRIVATE KEY", &pkcs8[..pkcs8.len() / 2])),
            "error:0c00006d:ASN.1 encoding routines:OPENSSL_internal:DECODE_ERROR"
        );
        let unterminated = wrap("PRIVATE KEY", &pkcs8).replace("-----END PRIVATE KEY-----\n", "");
        assert_eq!(failure(&unterminated), "error:09000066:PEM routines:OPENSSL_internal:BAD_END_LINE");
        assert_eq!(
            failure("-----BEGIN PRIVATE KEY-----\n-----END PRIVATE KEY-----\n"),
            "error:09000074:PEM routines:OPENSSL_internal:NO_DATA"
        );
        assert_eq!(
            failure(&wrap("RSA PRIVATE KEY", &der(KEY_P256_PKCS8))),
            "error:06000067:public key routines:OPENSSL_internal:DIFFERENT_KEY_TYPES"
        );
        let pbes2 = [0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x05, 0x0d];
        let sealed = tlv(0x30, &[tlv(0x30, &tlv(0x06, &pbes2)), tlv(0x04, b"x")].concat());
        assert_eq!(failure(&wrap("ENCRYPTED PRIVATE KEY", &sealed)), "Passphrase required for encrypted key");
    }

    #[test]
    fn proc_type_headers_follow_pem_get_evp_cipher_info() {
        let pkcs1 = der(KEY_1024_PKCS1);
        let with_header = |header: &str| wrap("RSA PRIVATE KEY", &pkcs1).replacen("-----\n", &format!("-----\n{header}\n\n"), 1);
        let cases = [
            ("Proc-Type: 4,ENCRYPTED\nDEK-Info: AES-256-CBC,00112233445566778899AABBCCDDEEFF", "Passphrase required for encrypted key"),
            ("Comment: hello", "error:0900006d:PEM routines:OPENSSL_internal:NOT_PROC_TYPE"),
            ("Proc-Type: 3,ENCRYPTED", "error:09000073:PEM routines:OPENSSL_internal:UNSUPPORTED_PROC_TYPE_VERSION"),
            ("Proc-Type: 4,MIC-ONLY", "error:0900006c:PEM routines:OPENSSL_internal:NOT_ENCRYPTED"),
            ("Proc-Type: 4,ENCRYPTED\nKey-Info: x", "error:0900006b:PEM routines:OPENSSL_internal:NOT_DEK_INFO"),
            ("Proc-Type: 4,ENCRYPTED\nDEK-Info: AES-999-CBC,00", "error:09000072:PEM routines:OPENSSL_internal:UNSUPPORTED_ENCRYPTION"),
            ("Proc-Type: 4,ENCRYPTED\nDEK-Info: DES-CBC,00112233", "error:09000067:PEM routines:OPENSSL_internal:BAD_IV_CHARS"),
        ];
        for (header, expected) in cases {
            assert_eq!(failure(&with_header(header)), expected, "{header}");
        }
    }

    #[test]
    fn template_failures_name_their_reason() {
        let rsa = &der(KEY_1024_PKCS1);
        let cases: [(Vec<u8>, &str); 6] = [
            (
                tlv(0x30, &[tlv(0x02, &[0, 0]), tlv(0x30, &rsa_algorithm()), tlv(0x04, rsa)].concat()),
                "error:0c0000c4:ASN.1 encoding routines:OPENSSL_internal:INVALID_INTEGER",
            ),
            (pkcs8(&rsa_algorithm(), rsa, &tlv(0x02, &[1])), "error:0c0000a8:ASN.1 encoding routines:OPENSSL_internal:SEQUENCE_LENGTH_MISMATCH"),
            (
                pkcs8(&[tlv(0x06, &RSA_ENCRYPTION), tlv(0x03, &[8, 0])].concat(), rsa, &[]),
                "error:0c00008d:ASN.1 encoding routines:OPENSSL_internal:INVALID_BIT_STRING_BITS_LEFT",
            ),
            (
                pkcs8(&[tlv(0x06, &RSA_ENCRYPTION), tlv(0x22, &tlv(0x02, &[1]))].concat(), rsa, &[]),
                "error:0c0000b3:ASN.1 encoding routines:OPENSSL_internal:TYPE_NOT_PRIMITIVE",
            ),
            (pkcs8(&tlv(0x06, &[0x80, 0x01]), rsa, &[]), "error:0c000092:ASN.1 encoding routines:OPENSSL_internal:INVALID_OBJECT_ENCODING"),
            (
                pkcs8(&rsa_algorithm(), rsa, &tlv(0xa0, &tlv(0x30, &[tlv(0x06, &[0x55, 0x04, 0x03]), tlv(0x31, &tlv(0x0c, &[0xc0, 0x80]))].concat()))),
                "error:0c000096:ASN.1 encoding routines:OPENSSL_internal:INVALID_UTF8STRING",
            ),
        ];
        for (data, expected) in cases {
            assert_eq!(failure(&wrap("PRIVATE KEY", &data)), expected);
        }
    }

    #[test]
    fn other_key_types_fail_where_bun_sign_refuses_them() {
        let seed = |length: usize| tlv(0x80, &vec![7u8; length]);
        let cases: [(Vec<u8>, &str); 6] = [
            (pkcs8(&tlv(0x06, &ED25519), &tlv(0x04, &[1; 32]), &[]), "error:06000065:public key routines:OPENSSL_internal:COMMAND_NOT_SUPPORTED"),
            (
                pkcs8(&tlv(0x06, &X25519), &tlv(0x04, &[1; 32]), &[]),
                "error:0600007d:public key routines:OPENSSL_internal:OPERATION_NOT_SUPPORTED_FOR_THIS_KEYTYPE",
            ),
            (pkcs8(&tlv(0x06, &ML_DSA[0]), &seed(32), &[]), "error:06000065:public key routines:OPENSSL_internal:COMMAND_NOT_SUPPORTED"),
            (pkcs8(&tlv(0x06, &ML_DSA[0]), &tlv(0x04, &[0; 32]), &[]), "error:0600008b:public key routines:OPENSSL_internal:PRIVATE_KEY_WAS_NOT_SEED"),
            (
                pkcs8(&tlv(0x06, &ML_KEM[0]), &seed(64), &[]),
                "error:0600007d:public key routines:OPENSSL_internal:OPERATION_NOT_SUPPORTED_FOR_THIS_KEYTYPE",
            ),
            (
                pkcs8(&tlv(0x06, &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0a]), &[], &[]),
                "error:06000080:public key routines:OPENSSL_internal:UNSUPPORTED_ALGORITHM",
            ),
        ];
        for (data, expected) in cases {
            assert_eq!(failure(&wrap("PRIVATE KEY", &data)), expected);
        }
        let secp256k1 = [tlv(0x06, &EC_PUBLIC_KEY), tlv(0x06, &[0x2b, 0x81, 0x04, 0x00, 0x0a])].concat();
        let sec1 = tlv(0x30, &[tlv(0x02, &[1]), tlv(0x04, &[1; 32])].concat());
        assert_eq!(failure(&wrap("PRIVATE KEY", &pkcs8(&secp256k1, &sec1, &[]))), "error:06000080:public key routines:OPENSSL_internal:UNSUPPORTED_ALGORITHM");
    }

    #[test]
    fn small_rsa_keys_fail_by_label() {
        let mut modulus = vec![0u8];
        modulus.extend([0xff; 48]);
        let mut fields = vec![tlv(0x02, &[0]), tlv(0x02, &modulus)];
        fields.extend(std::iter::repeat(tlv(0x02, &[1])).take(7));
        let rsa = tlv(0x30, &fields.concat());
        assert_eq!(
            failure(&wrap("PRIVATE KEY", &pkcs8(&rsa_algorithm(), &rsa, &[]))),
            "error:0400007e:RSA routines:OPENSSL_internal:KEY_SIZE_TOO_SMALL"
        );
        assert_eq!(failure(&wrap("RSA PRIVATE KEY", &rsa)), "error:06000066:public key routines:OPENSSL_internal:DECODE_ERROR");
    }
}
