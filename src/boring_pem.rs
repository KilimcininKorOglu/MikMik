use base64ct::{Base64, Encoding};
use p256::ecdsa::signature::hazmat::PrehashSigner;
use pkcs8::ObjectIdentifier;
use ring::signature::RsaKeyPair;
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

#[derive(Clone, Copy)]
enum Lib {
    Rsa = 4,
    Evp = 6,
    Pem = 9,
    Asn1 = 12,
    Ec = 15,
}

impl Lib {
    fn name(self) -> &'static str {
        match self {
            Lib::Rsa => "RSA routines",
            Lib::Evp => "public key routines",
            Lib::Pem => "PEM routines",
            Lib::Asn1 => "ASN.1 encoding routines",
            Lib::Ec => "elliptic curve routines",
        }
    }
}

fn openssl_error(lib: Lib, reason: u32, name: &str) -> String {
    format!("error:{:08x}:{}:OPENSSL_internal:{name}", ((lib as u32) << 24) | reason, lib.name())
}

const PASSPHRASE: &str = "Passphrase required for encrypted key";

const RSA_ENCRYPTION: [u8; 9] = [0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01];
const EC_PUBLIC_KEY: [u8; 7] = [0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
const P256: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.10045.3.1.7");
const P384: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.3.132.0.34");
const P521: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.3.132.0.35");
const ED25519: [u8; 3] = [0x2b, 0x65, 0x70];
const X25519: [u8; 3] = [0x2b, 0x65, 0x6e];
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

enum PrivateKey {
    Rsa(Box<RsaKeyPair>),
    P256(p256::ecdsa::SigningKey),
    P384(p384::ecdsa::SigningKey),
    P521(p521::ecdsa::SigningKey),
}

pub fn sign_sha256(text: &str, message: &[u8]) -> Result<Vec<u8>, String> {
    // SHA-256 on every curve, not the curve's default digest.
    let digest = || ring::digest::digest(&ring::digest::SHA256, message);
    let failed = |_| "ECDSA signing failed".to_string();
    match read_private_key(text)? {
        PrivateKey::Rsa(pair) => {
            let mut out = vec![0; pair.public().modulus_len()];
            pair.sign(&ring::signature::RSA_PKCS1_SHA256, &ring::rand::SystemRandom::new(), message, &mut out)
                .map_err(|_| "RSA signing failed".to_string())?;
            Ok(out)
        }
        PrivateKey::P256(key) => {
            let sig: p256::ecdsa::Signature = key.sign_prehash(digest().as_ref()).map_err(failed)?;
            Ok(sig.to_der().as_bytes().to_vec())
        }
        PrivateKey::P384(key) => {
            let sig: p384::ecdsa::Signature = key.sign_prehash(digest().as_ref()).map_err(failed)?;
            Ok(sig.to_der().as_bytes().to_vec())
        }
        PrivateKey::P521(key) => {
            // Left-pad the integer: the P-521 prehash API needs at least 33 bytes.
            let mut padded = [0; 66];
            padded[34..].copy_from_slice(digest().as_ref());
            let sig: p521::ecdsa::Signature = key.sign_prehash(&padded).map_err(failed)?;
            Ok(sig.to_der().as_bytes().to_vec())
        }
    }
}

fn read_private_key(text: &str) -> Result<PrivateKey, String> {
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
    match block.name.as_slice() {
        b"PRIVATE KEY" => private_key_info(pkcs8_template(data)?),
        b"ENCRYPTED PRIVATE KEY" => {
            x509_sig_template(data)?;
            Err(PASSPHRASE.into())
        }
        b"RSA PRIVATE KEY" | b"EC PRIVATE KEY" => {
            let rsa = block.name.starts_with(b"RSA ");
            let legacy = if rsa { rsa_private_key(data) } else { ec_private_key(data, None) };
            // Some exporters put a PKCS#8 container under a legacy label.
            let key = legacy.or_else(|_| private_key_info(data))?;
            if matches!(key, PrivateKey::Rsa(_)) != rsa {
                return Err(evp(0x67, "DIFFERENT_KEY_TYPES"));
            }
            Ok(key)
        }
        _ => Err(evp(0x80, "UNSUPPORTED_ALGORITHM")),
    }
}

struct Block {
    name: Vec<u8>,
    header: Zeroizing<Vec<u8>>,
    data: Zeroizing<Vec<u8>>,
}

struct Lines<'a>(&'a [u8]);

impl<'a> Lines<'a> {
    fn next_line(&mut self) -> Option<&'a [u8]> {
        if self.0.is_empty() {
            return None;
        }
        let limit = self.0.len().min(253);
        let take = self.0[..limit].iter().position(|byte| *byte == b'\n').map_or(limit, |at| at + 1);
        let (raw, rest) = self.0.split_at(take);
        self.0 = rest;
        let end = raw.iter().rposition(|byte| *byte > b' ' && *byte < 0x80).map_or(0, |at| at + 1);
        Some(&raw[..end])
    }
}

fn read_block(lines: &mut Lines) -> Result<Block, String> {
    let name = loop {
        let line = lines.next_line().ok_or_else(|| pem(0x6e, "NO_START_LINE"))?;
        if let Some(rest) = line.strip_prefix(b"-----BEGIN ") {
            if let Some(name) = rest.strip_suffix(b"-----") {
                break name.to_vec();
            }
        }
    };
    let mut last: &[u8] = &[];
    let capacity = memchr::memmem::find(lines.0, b"-----END ").unwrap_or(lines.0.len());
    let mut read_until_end = |out: &mut Vec<u8>, stop_at_blank: bool| -> bool {
        while let Some(line) = lines.next_line() {
            last = line;
            if stop_at_blank && last.is_empty() {
                return true;
            }
            if last.starts_with(b"-----END ") {
                return false;
            }
            out.extend_from_slice(last);
            out.push(b'\n');
        }
        false
    };
    let mut header = Zeroizing::new(Vec::with_capacity(capacity + capacity / 253 + 1));
    let mut body = Zeroizing::new(Vec::new());
    if read_until_end(&mut header, true) {
        body.reserve(header.capacity());
        read_until_end(&mut body, false);
    } else {
        std::mem::swap(&mut header, &mut body);
    }
    let mut end = b"-----END ".to_vec();
    end.extend_from_slice(&name);
    end.extend_from_slice(b"-----");
    if last != end {
        return Err(pem(0x66, "BAD_END_LINE"));
    }
    body.retain(|byte| !byte.is_ascii_whitespace());
    if body.is_empty() {
        return Err(pem(0x74, "NO_DATA"));
    }
    let len = Base64::decode_in_place(&mut body).map_err(|_| pem(0x64, "BAD_BASE64_DECODE"))?.len();
    body.truncate(len);
    Ok(Block { name, header, data: body })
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
    if !input.is_empty() {
        return Err(asn1_decode_error());
    }
    Ok(data)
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

fn private_key_info(data: &[u8]) -> Result<PrivateKey, String> {
    let mut input = data;
    let mut info = take(&mut input, 0x30).ok_or_else(evp_decode_error)?;
    if !input.is_empty() || take_u64(&mut info) != Some(0) {
        return Err(evp_decode_error());
    }
    let mut params = take(&mut info, 0x30).ok_or_else(evp_decode_error)?;
    let oid = take(&mut params, 0x06).ok_or_else(evp_decode_error)?;
    let mut key = take(&mut info, 0x04).ok_or_else(evp_decode_error)?;
    if oid == EC_PUBLIC_KEY {
        let curve = take(&mut params, 0x06).ok_or_else(evp_decode_error)?;
        if !params.is_empty() {
            return Err(evp_decode_error());
        }
        return ec_private_key(key, Some(ObjectIdentifier::from_bytes(curve).map_err(|_| evp_decode_error())?));
    } else if oid == ED25519 || oid == X25519 {
        let inner = take(&mut key, 0x04);
        if !params.is_empty() || !key.is_empty() || inner.map(<[u8]>::len) != Some(32) {
            return Err(evp_decode_error());
        }
        return Err(if oid == ED25519 { evp(0x65, "COMMAND_NOT_SUPPORTED") } else { evp(0x7d, "OPERATION_NOT_SUPPORTED_FOR_THIS_KEYTYPE") });
    } else if oid == RSA_ENCRYPTION {
        if params != [0x05, 0x00] {
            return Err(evp_decode_error());
        }
        return rsa_private_key(key);
    } else if let Some(seed) = ML_DSA.iter().any(|known| oid == known).then_some(32).or(ML_KEM.iter().any(|known| oid == known).then_some(64)) {
        if !params.is_empty() {
            return Err(evp_decode_error());
        }
        let found = take(&mut key, 0x80).ok_or_else(|| evp(0x8b, "PRIVATE_KEY_WAS_NOT_SEED"))?;
        if !key.is_empty() || found.len() != seed {
            return Err(evp_decode_error());
        }
        return Err(if seed == 32 { evp(0x65, "COMMAND_NOT_SUPPORTED") } else { evp(0x7d, "OPERATION_NOT_SUPPORTED_FOR_THIS_KEYTYPE") });
    }
    Err(evp(0x80, "UNSUPPORTED_ALGORITHM"))
}

fn rsa_private_key(der: &[u8]) -> Result<PrivateKey, String> {
    let bad = || openssl_error(Lib::Rsa, 0x64, "BAD_ENCODING");
    let mut input = der;
    let mut seq = take(&mut input, 0x30).ok_or_else(bad)?;
    if !input.is_empty() || take_u64(&mut seq) != Some(0) {
        return Err(bad());
    }
    let n = take(&mut seq, 0x02).filter(|n| unsigned_integer(n)).ok_or_else(bad)?;
    // DER needs a leading sign octet for a full 2048-bit modulus.
    if n.len() < 257 {
        return Err(openssl_error(Lib::Rsa, 0x7e, "KEY_SIZE_TOO_SMALL"));
    }
    RsaKeyPair::from_der(der).map(Box::new).map(PrivateKey::Rsa).map_err(|_| bad())
}

fn ec_private_key(der: &[u8], outer: Option<ObjectIdentifier>) -> Result<PrivateKey, String> {
    let sec1 = sec1::EcPrivateKey::try_from(der).map_err(|_| ec(0x80, "DECODE_ERROR"))?;
    let inner = sec1.parameters.and_then(|p| p.named_curve());
    if inner.is_some() && outer.is_some() && inner != outer {
        return Err(ec(0x82, "GROUP_MISMATCH"));
    }
    let curve = outer.or(inner).ok_or_else(|| ec(0x72, "MISSING_PARAMETERS"))?;
    let invalid = || ec(0x71, "INVALID_PRIVATE_KEY");
    macro_rules! import {
        ($curve:ident, $variant:ident) => {{
            use $curve::ecdsa::{SigningKey, VerifyingKey};
            let key = SigningKey::from_slice(sec1.private_key).map_err(|_| invalid())?;
            if let Some(point) = sec1.public_key {
                let compressed = matches!(point.first(), Some(2 | 3));
                let expected = VerifyingKey::from(&key).to_encoded_point(compressed);
                if !bool::from(point.ct_eq(expected.as_bytes())) {
                    return Err(invalid());
                }
            }
            Ok(PrivateKey::$variant(key))
        }};
    }
    match curve {
        P256 => import!(p256, P256),
        P384 => import!(p384, P384),
        P521 => import!(p521, P521),
        _ => Err(evp(0x80, "UNSUPPORTED_ALGORITHM")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;

    const MESSAGE: &[u8] = b"header.claims";
    const RSA_PKCS8: &str = include_str!("model_catalog/fixtures/test-key.pk8.b64");
    const KEY_P256_PKCS8: &str = concat!(
        "MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQg6HLMsYEImvC2r8yP4ZcG6ssO3riJbhTzPitI1kzC0pGhRANC",
        "AARhVPKJPVI5Tjowm4xglf/1GUKz/33F9mBI0cp9ZHV622tB/Dz0wOiyHKLsB+shDcX2IjRCgjMc2Z88S5tJfVGr",
    );

    fn der(text: &str) -> Vec<u8> {
        base64::engine::general_purpose::STANDARD.decode(text.trim()).unwrap()
    }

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
    fn rsa_signatures_verify_for_pkcs1_and_pkcs8() {
        use ring::signature::{KeyPair, UnparsedPublicKey, RSA_PKCS1_2048_8192_SHA256};
        let pkcs8 = der(RSA_PKCS8);
        let pkcs1 = pkcs8::PrivateKeyInfo::try_from(pkcs8.as_slice()).unwrap().private_key;
        let pair = RsaKeyPair::from_pkcs8(&pkcs8).unwrap();
        let verifier = UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, pair.public_key().as_ref());
        for text in [wrap("PRIVATE KEY", &pkcs8), wrap("RSA PRIVATE KEY", pkcs1), wrap("RSA PRIVATE KEY", &pkcs8)] {
            let signature = sign_sha256(&text, MESSAGE).unwrap();
            verifier.verify(MESSAGE, &signature).unwrap();
            assert!(verifier.verify(b"changed", &signature).is_err());
        }
        let mut corrupt = pkcs1.to_vec();
        *corrupt.last_mut().unwrap() ^= 1;
        assert!(sign_sha256(&wrap("RSA PRIVATE KEY", &corrupt), MESSAGE).is_err());
    }

    #[test]
    fn weak_rsa_has_no_fallback_under_either_label() {
        let small: String = include_str!("../crates/gateway/src/gateway/fixtures/key_small.yaml").lines()
            .map(str::trim).skip_while(|line| !line.starts_with("-----BEGIN RSA"))
            .skip(1).take_while(|line| !line.starts_with("-----END")).collect();
        let pkcs1 = der(&small);
        assert!(failure(&wrap("PRIVATE KEY", &pkcs8(&rsa_algorithm(), &pkcs1, &[]))).ends_with("KEY_SIZE_TOO_SMALL"));
        let pkcs8 = pkcs8(&rsa_algorithm(), &pkcs1, &[]);
        for text in [wrap("PRIVATE KEY", &pkcs8), wrap("RSA PRIVATE KEY", &pkcs1), wrap("RSA PRIVATE KEY", &pkcs8)] {
            assert!(sign_sha256(&text, MESSAGE).is_err());
        }
    }

    #[test]
    fn p256_pkcs8_and_sec1_verify_and_reject_mismatched_points() {
        let pkcs8 = der(KEY_P256_PKCS8);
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
        let point = sec1::EcPrivateKey::try_from(sec1).unwrap().public_key.unwrap();
        let verifier = ring::signature::UnparsedPublicKey::new(&ring::signature::ECDSA_P256_SHA256_ASN1, point);
        for text in [wrap("PRIVATE KEY", &pkcs8), wrap("EC PRIVATE KEY", &with_curve)] {
            verifier.verify(MESSAGE, &sign_sha256(&text, MESSAGE).unwrap()).unwrap();
        }
        let mut wrong = with_curve;
        *wrong.last_mut().unwrap() ^= 1;
        assert!(sign_sha256(&wrap("EC PRIVATE KEY", &wrong), MESSAGE).is_err());
        let without_curve = tlv(0x30, &[version, scalar, body.to_vec()].concat());
        assert_eq!(failure(&wrap("EC PRIVATE KEY", &without_curve)), "error:06000066:public key routines:OPENSSL_internal:DECODE_ERROR");
    }

    #[test]
    fn larger_curves_sign_sha256_not_the_default_digest() {
        use p256::ecdsa::signature::hazmat::PrehashVerifier;
        let digest = ring::digest::digest(&ring::digest::SHA256, MESSAGE);
        let mut padded = [0; 64];
        padded[32..].copy_from_slice(digest.as_ref());
        let sign = |curve: ObjectIdentifier, scalar: &[u8]| {
            let algorithm = [tlv(0x06, &EC_PUBLIC_KEY), tlv(0x06, curve.as_bytes())].concat();
            let sec1 = tlv(0x30, &[tlv(0x02, &[1]), tlv(0x04, scalar)].concat());
            sign_sha256(&wrap("PRIVATE KEY", &pkcs8(&algorithm, &sec1, &[])), MESSAGE)
        };
        let key = p384::ecdsa::SigningKey::from_slice(&[1; 48]).unwrap();
        let sig = p384::ecdsa::Signature::from_der(&sign(P384, &[1; 48]).unwrap()).unwrap();
        key.verifying_key().verify_prehash(digest.as_ref(), &sig).unwrap();
        let key = p521::ecdsa::SigningKey::from_slice(&[1; 66]).unwrap();
        let sig = p521::ecdsa::Signature::from_der(&sign(P521, &[1; 66]).unwrap()).unwrap();
        p521::ecdsa::VerifyingKey::from(&key).verify_prehash(&padded, &sig).unwrap();
        assert!(sign(P256, &[0; 32]).is_err());
        assert!(sign(P256, &[0xff; 32]).is_err());
        assert!(sign(ObjectIdentifier::new_unwrap("1.3.132.0.33"), &[1; 28]).is_err());
    }

    #[test]
    fn unreadable_keys_report_boringssl_first_error() {
        let pkcs8 = der(RSA_PKCS8);
        assert_eq!(
            failure("-----BEGIN PRIVATE KEY-----\nthis is not base64!\n-----END PRIVATE KEY-----\n"),
            "error:09000064:PEM routines:OPENSSL_internal:BAD_BASE64_DECODE"
        );
        assert_eq!(failure(&wrap("PUBLIC KEY", &pkcs8)), "error:0900006e:PEM routines:OPENSSL_internal:NO_START_LINE");
        assert_eq!(failure(RSA_PKCS8), "error:0900006e:PEM routines:OPENSSL_internal:NO_START_LINE");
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
        let key = der(RSA_PKCS8);
        let with_header = |header: &str| wrap("PRIVATE KEY", &key).replacen("-----\n", &format!("-----\n{header}\n\n"), 1);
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
        let key = der(RSA_PKCS8);
        let rsa = pkcs8::PrivateKeyInfo::try_from(key.as_slice()).unwrap().private_key;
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
