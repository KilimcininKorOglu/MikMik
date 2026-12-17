use aes::cipher::{block_padding::NoPadding, BlockDecryptMut, KeyIvInit};
use pkcs8::pkcs5::pbes2::{EncryptionScheme, Pbkdf2Prf};
use pkcs8::{EncryptedPrivateKeyInfo, PrivateKeyInfo, SecretDocument};
use ring::pbkdf2;
use std::num::NonZeroU32;
use subtle::{ConstantTimeEq, ConstantTimeGreater};
use zeroize::Zeroizing;

// Match BoringSSL's PKCS#8 work limit before invoking PBKDF2.
fn iteration_count(count: u32) -> Option<NonZeroU32> {
    NonZeroU32::new(count).filter(|n| n.get() <= 100_000_000)
}

// CBC's ordinary PKCS#7 unpad can exit at the first mismatch. Check the
// entire final block before branching or indexing by the padding length.
fn unpadded_len(plain: &[u8]) -> Option<usize> {
    let pad = *plain.last()?;
    let mut valid = pad.ct_gt(&0) & !pad.ct_gt(&16);
    for (i, byte) in plain.iter().rev().take(16).enumerate() {
        valid &= !pad.ct_gt(&(i as u8)) | byte.ct_eq(&pad);
    }
    if bool::from(valid) { plain.len().checked_sub(pad.into()) } else { None }
}

fn decrypt_der(der: &[u8], passphrase: &str) -> Option<Zeroizing<Vec<u8>>> {
    let info = EncryptedPrivateKeyInfo::try_from(der).ok()?;
    let params = info.encryption_algorithm.pbes2()?;
    let kdf = params.kdf.pbkdf2()?;
    let iterations = iteration_count(kdf.iteration_count)?;
    let prf = match kdf.prf {
        Pbkdf2Prf::HmacWithSha1 => pbkdf2::PBKDF2_HMAC_SHA1,
        Pbkdf2Prf::HmacWithSha256 => pbkdf2::PBKDF2_HMAC_SHA256,
        Pbkdf2Prf::HmacWithSha384 => pbkdf2::PBKDF2_HMAC_SHA384,
        Pbkdf2Prf::HmacWithSha512 => pbkdf2::PBKDF2_HMAC_SHA512,
        _ => return None,
    };
    let size = params.encryption.key_size();
    if kdf.key_length.is_some_and(|len| usize::from(len) != size)
        || info.encrypted_data.is_empty()
        || info.encrypted_data.len() % 16 != 0
    {
        return None;
    }
    let mut key = Zeroizing::new([0u8; 32]);
    let key = &mut key[..size];
    pbkdf2::derive(prf, iterations, kdf.salt, passphrase.as_bytes(), key);
    let mut plain = Zeroizing::new(info.encrypted_data.to_vec());
    match params.encryption {
        EncryptionScheme::Aes128Cbc { iv } => cbc::Decryptor::<aes::Aes128>::new_from_slices(key, iv).ok()?.decrypt_padded_mut::<NoPadding>(&mut plain),
        EncryptionScheme::Aes192Cbc { iv } => cbc::Decryptor::<aes::Aes192>::new_from_slices(key, iv).ok()?.decrypt_padded_mut::<NoPadding>(&mut plain),
        EncryptionScheme::Aes256Cbc { iv } => cbc::Decryptor::<aes::Aes256>::new_from_slices(key, iv).ok()?.decrypt_padded_mut::<NoPadding>(&mut plain),
        _ => return None,
    }.ok()?;
    let len = unpadded_len(&plain)?;
    plain.truncate(len);
    PrivateKeyInfo::try_from(plain.as_slice()).ok()?;
    Some(plain)
}

pub fn decrypt_pem(pem: &str, passphrase: &str) -> Option<Zeroizing<String>> {
    let (label, encrypted) = SecretDocument::from_pem(pem).ok()?;
    if label != "ENCRYPTED PRIVATE KEY" {
        return None;
    }
    let plain = decrypt_der(encrypted.as_bytes(), passphrase)?;
    pkcs8::der::pem::encode_string("PRIVATE KEY", pkcs8::LineEnding::LF, &plain).ok().map(Zeroizing::new)
}

#[cfg(test)]
mod tests {
    use super::*;

    use base64::Engine;
    use pkcs8::pkcs5::pbes2::{AES_128_CBC_OID, AES_192_CBC_OID, AES_256_CBC_OID, PBES2_OID, PBKDF2_OID};

    fn hex(text: &str) -> Vec<u8> {
        (0..text.len() / 2).map(|i| u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).unwrap()).collect()
    }

    #[test]
    fn every_padding_byte_is_checked() {
        for count in 1..=16 {
            let mut block = [0; 16];
            block[16 - count..].fill(count as u8);
            assert_eq!(unpadded_len(&block), Some(16 - count));
            for i in 16 - count..16 {
                block[i] ^= 0x80;
                assert_eq!(unpadded_len(&block), None);
                block[i] ^= 0x80;
            }
        }
        assert_eq!(unpadded_len(&[0; 16]), None);
        assert_eq!(unpadded_len(&[17; 32]), None);
    }

    #[test]
    fn encrypted_pem_round_trips_a_real_private_key() {
        let encrypted = encrypted(&[8, 0]);
        let pem = pkcs8::der::pem::encode_string("ENCRYPTED PRIVATE KEY", pkcs8::LineEnding::LF, &encrypted).unwrap();
        let opened = decrypt_pem(&pem, "hunter2").unwrap();
        let (label, doc) = SecretDocument::from_pem(&opened).unwrap();
        assert_eq!(label, "PRIVATE KEY");
        assert_eq!(doc.as_bytes(), base64::engine::general_purpose::STANDARD.decode(PLAIN).unwrap());
        assert!(decrypt_pem(&pem, "hunter3").is_none());
        assert!(decrypt_der(&[encrypted, vec![0]].concat(), "hunter2").is_none());
    }

    #[test]
    fn legacy_pbes2_defaults_and_decrypted_structure() {
        use aes::cipher::{block_padding::Pkcs7, BlockEncryptMut};
        let encrypt = |plain: &[u8], size: usize| {
            let mut key = vec![0; size];
            pbkdf2::derive(pbkdf2::PBKDF2_HMAC_SHA1, NonZeroU32::new(2).unwrap(), b"testsalt", b"pin", &mut key);
            let mut buf = vec![0; plain.len() + 16];
            buf[..plain.len()].copy_from_slice(plain);
            let iv = [1; 16];
            let (oid, ciphertext) = if size == 16 {
                let aes = cbc::Encryptor::<aes::Aes128>::new_from_slices(&key, &iv).unwrap();
                (AES_128_CBC_OID, aes.encrypt_padded_mut::<Pkcs7>(&mut buf, plain.len()).unwrap())
            } else {
                let aes = cbc::Encryptor::<aes::Aes192>::new_from_slices(&key, &iv).unwrap();
                (AES_192_CBC_OID, aes.encrypt_padded_mut::<Pkcs7>(&mut buf, plain.len()).unwrap())
            };
            let params = tlv(0x30, &[tlv(0x04, b"testsalt"), tlv(0x02, &[2])].concat());
            let kdf = tlv(0x30, &[tlv(0x06, PBKDF2_OID.as_bytes()), params].concat());
            let cipher = tlv(0x30, &[tlv(0x06, oid.as_bytes()), tlv(0x04, &iv)].concat());
            let algorithm = tlv(0x30, &[tlv(0x06, PBES2_OID.as_bytes()), tlv(0x30, &[kdf, cipher].concat())].concat());
            tlv(0x30, &[algorithm, tlv(0x04, ciphertext)].concat())
        };
        let plain = base64::engine::general_purpose::STANDARD.decode(PLAIN).unwrap();
        for size in [16, 24] {
            assert_eq!(decrypt_der(&encrypt(&plain, size), "pin").as_deref(), Some(&plain));
            assert!(decrypt_der(&encrypt(&[0x30, 0x00], size), "pin").is_none());
        }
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
        let kdf = tlv(0x30, &[tlv(0x06, PBKDF2_OID.as_bytes()), kdf_params].concat());
        let cipher = tlv(0x30, &[tlv(0x06, AES_256_CBC_OID.as_bytes()), tlv(0x04, &iv)].concat());
        let algorithm = tlv(0x30, &[tlv(0x06, PBES2_OID.as_bytes()), tlv(0x30, &[kdf, cipher].concat())].concat());
        tlv(0x30, &[algorithm, tlv(0x04, &ciphertext)].concat())
    }

    const PLAIN: &str = concat!(
        "MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQg8ytArpXRF8kuaWDuQQjL1KZ3Lfra8F66YEc6aWF54XGhRANC",
        "AARatFowpoczqss1QU7WMvoWYagP+9C6Fsp3Vq7USrroA9qiLykySxzZeHSrzfEGqCgVVPUFsUaarBYd33K7eocI",
    );

    #[test]
    fn iteration_counts_past_boringssls_limit_are_refused_before_deriving() {
        let plain = base64::engine::general_purpose::STANDARD.decode(PLAIN).unwrap();
        assert_eq!(decrypt_der(&encrypted(&[0x08, 0x00]), "hunter2").as_deref(), Some(&plain));
        assert_eq!(decrypt_der(&encrypted(&[0x08, 0x00]), "hunter3"), None);
        // Each of these would run PBKDF2 for 10^8–4·10^9 rounds without the bound.
        let started = std::time::Instant::now();
        for count in [&[0x05, 0xf5, 0xe1, 0x01][..], &[0x00, 0xff, 0xff, 0xff, 0xff], &[0x01, 0x00, 0x00, 0x00, 0x00]] {
            assert_eq!(decrypt_der(&encrypted(count), "hunter2"), None, "{count:x?}");
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        assert_eq!(iteration_count(1), NonZeroU32::new(1));
        assert_eq!(iteration_count(100_000_000), NonZeroU32::new(100_000_000));
        assert_eq!(iteration_count(100_000_001), None);
        assert_eq!(iteration_count(0), None);
        for count in [&[0x80][..], &[0x00, 0x01], &[]] {
            assert!(decrypt_der(&encrypted(count), "hunter2").is_none());
        }
    }
}
