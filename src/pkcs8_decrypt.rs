use base64::Engine;
use ring::pbkdf2;
use std::num::NonZeroU32;

struct Tlv<'a> {
    tag: u8,
    body: &'a [u8],
}

fn read(input: &[u8]) -> Option<(Tlv<'_>, &[u8])> {
    let (&tag, rest) = input.split_first()?;
    let (&first, rest) = rest.split_first()?;
    let (length, rest) = if first < 0x80 {
        (first as usize, rest)
    } else {
        let count = (first & 0x7f) as usize;
        if count == 0 || count > 4 || rest.len() < count {
            return None;
        }
        let length = rest[..count].iter().fold(0usize, |acc, byte| (acc << 8) | *byte as usize);
        (length, &rest[count..])
    };
    if rest.len() < length {
        return None;
    }
    Some((Tlv { tag, body: &rest[..length] }, &rest[length..]))
}

fn integer(body: &[u8]) -> Option<u64> {
    (body.len() <= 8).then(|| body.iter().fold(0u64, |acc, byte| (acc << 8) | *byte as u64))
}

/// BoringSSL's `pkcs12_iterations_acceptable`, which `PKCS5_pbe2_decrypt_init` applies before deriving:
/// a count outside 1..=100,000,000 is refused (PKCS8 BAD_ITERATION_COUNT) instead of running PBKDF2.
/// 2.1.346 compares `count - 100000001` against `-100000000` at file offset 0x1d14340.
const MAX_ITERATIONS: u64 = 100_000_000;

fn iteration_count(body: &[u8]) -> Option<NonZeroU32> {
    let count = integer(body).filter(|count| (1..=MAX_ITERATIONS).contains(count))?;
    NonZeroU32::new(u32::try_from(count).ok()?)
}

const OID_PBES2: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x05, 0x0d];
const OID_PBKDF2: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x05, 0x0c];
const OID_AES128_CBC: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x01, 0x02];
const OID_AES192_CBC: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x01, 0x16];
const OID_AES256_CBC: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x01, 0x2a];
const PRF_PREFIX: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x02];

pub fn decrypt_der(der: &[u8], passphrase: &str) -> Option<Vec<u8>> {
    let (outer, _) = read(der)?;
    let (algorithm, rest) = read(outer.body)?;
    let (ciphertext, _) = read(rest)?;
    if ciphertext.tag != 0x04 {
        return None;
    }
    let (oid, params) = read(algorithm.body)?;
    if oid.body != OID_PBES2 {
        return None;
    }
    let (params, _) = read(params)?;
    let (kdf, rest) = read(params.body)?;
    let (cipher, _) = read(rest)?;
    let (kdf_oid, kdf_params) = read(kdf.body)?;
    if kdf_oid.body != OID_PBKDF2 {
        return None;
    }
    let (kdf_params, _) = read(kdf_params)?;
    let (salt, rest) = read(kdf_params.body)?;
    let (iterations, mut rest) = read(rest)?;
    let iterations = iteration_count(iterations.body)?;
    let mut prf = pbkdf2::PBKDF2_HMAC_SHA1;
    while let Some((element, tail)) = read(rest) {
        rest = tail;
        if element.tag == 0x30 {
            let (prf_oid, _) = read(element.body)?;
            prf = match prf_oid.body.strip_prefix(PRF_PREFIX)? {
                [0x07] => pbkdf2::PBKDF2_HMAC_SHA1,
                [0x09] => pbkdf2::PBKDF2_HMAC_SHA256,
                [0x0a] => pbkdf2::PBKDF2_HMAC_SHA384,
                [0x0b] => pbkdf2::PBKDF2_HMAC_SHA512,
                _ => return None,
            };
        }
    }
    let (cipher_oid, iv) = read(cipher.body)?;
    let (iv, _) = read(iv)?;
    let key_len = match cipher_oid.body {
        OID_AES128_CBC => 16,
        OID_AES192_CBC => 24,
        OID_AES256_CBC => 32,
        _ => return None,
    };
    let mut key = vec![0u8; key_len];
    pbkdf2::derive(prf, iterations, salt.body, passphrase.as_bytes(), &mut key);
    let mut plain = cbc_decrypt(&key, iv.body.try_into().ok()?, ciphertext.body)?;
    // PKCS#7 padding, then the result must itself be a SEQUENCE: that is how a
    // wrong passphrase shows.
    let pad = *plain.last()? as usize;
    if pad == 0 || pad > 16 || pad > plain.len() || plain[plain.len() - pad..].iter().any(|byte| *byte as usize != pad) {
        return None;
    }
    plain.truncate(plain.len() - pad);
    (plain.first() == Some(&0x30)).then_some(plain)
}

pub fn decrypt_pem(pem: &str, passphrase: &str) -> Option<String> {
    let body: String = pem
        .lines()
        .skip_while(|line| !line.starts_with("-----BEGIN ENCRYPTED PRIVATE KEY-----"))
        .skip(1)
        .take_while(|line| !line.starts_with("-----END"))
        .collect();
    let der = base64::engine::general_purpose::STANDARD.decode(body.trim()).ok()?;
    let plain = decrypt_der(&der, passphrase)?;
    let encoded = base64::engine::general_purpose::STANDARD.encode(plain);
    let lines: Vec<&str> = encoded.as_bytes().chunks(64).map(|chunk| std::str::from_utf8(chunk).unwrap_or_default()).collect();
    Some(format!("-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n", lines.join("\n")))
}

fn xtime(value: u8) -> u8 {
    (value << 1) ^ if value & 0x80 != 0 { 0x1b } else { 0 }
}

fn multiply(mut a: u8, mut b: u8) -> u8 {
    let mut product = 0;
    while b != 0 {
        if b & 1 != 0 {
            product ^= a;
        }
        a = xtime(a);
        b >>= 1;
    }
    product
}

fn boxes() -> ([u8; 256], [u8; 256]) {
    let mut sbox = [0u8; 256];
    let mut inverse = [0u8; 256];
    for value in 0..=255u8 {
        let field_inverse = if value == 0 { 0 } else { (1..=255u8).find(|candidate| multiply(value, *candidate) == 1).unwrap_or(0) };
        let mut mapped = field_inverse;
        let mut x = field_inverse;
        for _ in 0..4 {
            x = x.rotate_left(1);
            mapped ^= x;
        }
        let mapped = mapped ^ 0x63;
        sbox[value as usize] = mapped;
        inverse[mapped as usize] = value;
    }
    (sbox, inverse)
}

fn expand_key(key: &[u8], sbox: &[u8; 256]) -> Vec<[u8; 16]> {
    let words = key.len() / 4;
    let rounds = words + 6;
    let mut w: Vec<[u8; 4]> = key.chunks(4).map(|chunk| [chunk[0], chunk[1], chunk[2], chunk[3]]).collect();
    let mut rcon = 1u8;
    for index in words..4 * (rounds + 1) {
        let mut temp = w[index - 1];
        if index % words == 0 {
            temp = [sbox[temp[1] as usize] ^ rcon, sbox[temp[2] as usize], sbox[temp[3] as usize], sbox[temp[0] as usize]];
            rcon = xtime(rcon);
        } else if words > 6 && index % words == 4 {
            temp = temp.map(|byte| sbox[byte as usize]);
        }
        let previous = w[index - words];
        w.push([previous[0] ^ temp[0], previous[1] ^ temp[1], previous[2] ^ temp[2], previous[3] ^ temp[3]]);
    }
    w.chunks(4)
        .map(|round| {
            let mut block = [0u8; 16];
            for (column, word) in round.iter().enumerate() {
                block[column * 4..column * 4 + 4].copy_from_slice(word);
            }
            block
        })
        .collect()
}

fn decrypt_block(block: &mut [u8; 16], keys: &[[u8; 16]], inverse: &[u8; 256]) {
    let add = |block: &mut [u8; 16], key: &[u8; 16]| block.iter_mut().zip(key).for_each(|(byte, k)| *byte ^= k);
    let rounds = keys.len() - 1;
    add(block, &keys[rounds]);
    for round in (0..rounds).rev() {
        // InvShiftRows (column-major state), then InvSubBytes.
        let copy = *block;
        for column in 0..4 {
            for row in 0..4 {
                block[((column + row) % 4) * 4 + row] = copy[column * 4 + row];
            }
        }
        block.iter_mut().for_each(|byte| *byte = inverse[*byte as usize]);
        add(block, &keys[round]);
        if round != 0 {
            for column in 0..4 {
                let c = [block[column * 4], block[column * 4 + 1], block[column * 4 + 2], block[column * 4 + 3]];
                block[column * 4] = multiply(c[0], 14) ^ multiply(c[1], 11) ^ multiply(c[2], 13) ^ multiply(c[3], 9);
                block[column * 4 + 1] = multiply(c[0], 9) ^ multiply(c[1], 14) ^ multiply(c[2], 11) ^ multiply(c[3], 13);
                block[column * 4 + 2] = multiply(c[0], 13) ^ multiply(c[1], 9) ^ multiply(c[2], 14) ^ multiply(c[3], 11);
                block[column * 4 + 3] = multiply(c[0], 11) ^ multiply(c[1], 13) ^ multiply(c[2], 9) ^ multiply(c[3], 14);
            }
        }
    }
}

fn cbc_decrypt(key: &[u8], iv: [u8; 16], data: &[u8]) -> Option<Vec<u8>> {
    if data.is_empty() || data.len() % 16 != 0 {
        return None;
    }
    let (sbox, inverse) = boxes();
    let keys = expand_key(key, &sbox);
    let mut previous = iv;
    let mut out = Vec::with_capacity(data.len());
    for chunk in data.chunks(16) {
        let mut block: [u8; 16] = chunk.try_into().ok()?;
        let cipher = block;
        decrypt_block(&mut block, &keys, &inverse);
        block.iter_mut().zip(previous).for_each(|(byte, prior)| *byte ^= prior);
        out.extend_from_slice(&block);
        previous = cipher;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(text: &str) -> Vec<u8> {
        (0..text.len() / 2).map(|i| u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).unwrap()).collect()
    }

    #[test]
    fn aes_matches_the_fips_197_vectors() {
        let cipher = hex("69c4e0d86a7b0430d8cdb78070b4c55a");
        let plain = cbc_decrypt(&hex("000102030405060708090a0b0c0d0e0f"), [0; 16], &cipher).unwrap();
        assert_eq!(plain, hex("00112233445566778899aabbccddeeff"));
        let cipher = hex("8ea2b7ca516745bfeafc49904b496089");
        let key: Vec<u8> = (0u8..32).collect();
        assert_eq!(cbc_decrypt(&key, [0; 16], &cipher).unwrap(), hex("00112233445566778899aabbccddeeff"));
        let cipher = hex("dda97ca4864cdfe06eaf70a0ec0d7191");
        let key: Vec<u8> = (0u8..24).collect();
        assert_eq!(cbc_decrypt(&key, [0; 16], &cipher).unwrap(), hex("00112233445566778899aabbccddeeff"));
    }

    #[test]
    fn a_wrong_passphrase_or_a_plain_key_is_refused() {
        assert!(decrypt_der(&[0x30, 0x00], "x").is_none());
        assert!(decrypt_pem("-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----", "x").is_none());
    }

    fn tlv(tag: u8, body: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        match body.len() {
            0..=0x7f => out.push(body.len() as u8),
            0x80..=0xff => out.extend([0x81, body.len() as u8]),
            _ => out.extend([0x82, (body.len() >> 8) as u8, body.len() as u8]),
        }
        out.extend_from_slice(body);
        out
    }

    /// `openssl pkcs8 -topk8 -v2 aes-256-cbc -v2prf hmacWithSHA256 -iter 2048 -passout pass:hunter2` of
    /// `PLAIN`, re-assembled with the iteration count given.
    fn encrypted(iterations: &[u8]) -> Vec<u8> {
        let salt = hex("8292917868861f3dde194506b0666473");
        let iv = hex("914910b7a35a4d53db244971cf615850");
        let ciphertext = hex(concat!(
            "dc136e7134a26018d0bee1666fcab59d91f3d562103cbe6bfda91d741b442d57505490ade4c98e7e117507bd4887ab6b",
            "086819ababa648e19eaa1f516cdf76f624880f1f3b010929a3a8df75aceecf2a5898778c8dcf17b8fbc3ff1c42b47e0f",
            "9e48e5da2f3cd9a5ae0c4a1fd91ac2e6d1a105b84087748ba8710fa704f9ea3ce8d3afdf37ac559b1fd02cb9db5258b0",
        ));
        let prf = tlv(0x30, &[tlv(0x06, &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x02, 0x09]), tlv(0x05, &[])].concat());
        let kdf_params = tlv(0x30, &[tlv(0x04, &salt), tlv(0x02, iterations), prf].concat());
        let kdf = tlv(0x30, &[tlv(0x06, OID_PBKDF2), kdf_params].concat());
        let cipher = tlv(0x30, &[tlv(0x06, OID_AES256_CBC), tlv(0x04, &iv)].concat());
        let algorithm = tlv(0x30, &[tlv(0x06, OID_PBES2), tlv(0x30, &[kdf, cipher].concat())].concat());
        tlv(0x30, &[algorithm, tlv(0x04, &ciphertext)].concat())
    }

    const PLAIN: &str = concat!(
        "MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQg8ytArpXRF8kuaWDuQQjL1KZ3Lfra8F66YEc6aWF54XGhRANC",
        "AARatFowpoczqss1QU7WMvoWYagP+9C6Fsp3Vq7USrroA9qiLykySxzZeHSrzfEGqCgVVPUFsUaarBYd33K7eocI",
    );

    #[test]
    fn iteration_counts_past_boringssls_limit_are_refused_before_deriving() {
        let plain = base64::engine::general_purpose::STANDARD.decode(PLAIN).unwrap();
        assert_eq!(decrypt_der(&encrypted(&[0x08, 0x00]), "hunter2"), Some(plain));
        assert_eq!(decrypt_der(&encrypted(&[0x08, 0x00]), "hunter3"), None);
        // Each of these would run PBKDF2 for 10^8–4·10^9 rounds without the bound.
        let started = std::time::Instant::now();
        for count in [&[0x05, 0xf5, 0xe1, 0x01][..], &[0x00, 0xff, 0xff, 0xff, 0xff], &[0x01, 0x00, 0x00, 0x00, 0x00]] {
            assert_eq!(decrypt_der(&encrypted(count), "hunter2"), None, "{count:x?}");
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        assert_eq!(iteration_count(&[0x01]), NonZeroU32::new(1));
        assert_eq!(iteration_count(&[0x05, 0xf5, 0xe1, 0x00]), NonZeroU32::new(100_000_000));
        assert_eq!(iteration_count(&[0x05, 0xf5, 0xe1, 0x01]), None);
        assert_eq!(iteration_count(&[0x00]), None);
        assert_eq!(iteration_count(&[]), None);
    }
}
