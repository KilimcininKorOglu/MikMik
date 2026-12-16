use std::cmp::Ordering;

use crate::boring_pem::{openssl_error, Lib};
use crate::limbs::*;

const DIGEST_INFO_SHA256: [u8; 19] = [
    0x30, 0x31, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01, 0x05, 0x00, 0x04, 0x20,
];

fn boring(reason: u32, name: &str) -> String {
    openssl_error(Lib::Rsa, reason, name)
}

/// BoringSSL `RSA_padding_add_PKCS1_type_1`: at least 11 bytes of `00 01 FF.. 00` framing, refused as
/// KEY_SIZE_TOO_SMALL below that and DIGEST_TOO_BIG_FOR_RSA_KEY when the 51-byte DigestInfo leaves less.
const PKCS1_PADDING_SIZE: usize = 11;

fn emsa_pkcs1_sha256(message: &[u8], size: usize) -> Result<Vec<u8>, String> {
    let digest = ring::digest::digest(&ring::digest::SHA256, message);
    let from_len = DIGEST_INFO_SHA256.len() + digest.as_ref().len();
    if size < PKCS1_PADDING_SIZE {
        return Err(boring(0x7e, "KEY_SIZE_TOO_SMALL"));
    }
    if from_len > size - PKCS1_PADDING_SIZE {
        return Err(boring(0x76, "DIGEST_TOO_BIG_FOR_RSA_KEY"));
    }
    let mut encoded = vec![0xff; size];
    let info = size - from_len;
    encoded[0] = 0x00;
    encoded[1] = 0x01;
    encoded[info - 1] = 0x00;
    encoded[info..info + DIGEST_INFO_SHA256.len()].copy_from_slice(&DIGEST_INFO_SHA256);
    encoded[info + DIGEST_INFO_SHA256.len()..].copy_from_slice(digest.as_ref());
    Ok(encoded)
}

pub struct Key {
    n: Vec<u64>,
    e: Vec<u64>,
    d: Vec<u64>,
    p: Vec<u64>,
    q: Vec<u64>,
    dp: Vec<u64>,
    dq: Vec<u64>,
    qinv: Vec<u64>,
}

impl Key {
    pub fn from_integers(integers: [&[u8]; 8]) -> Key {
        let [n, e, d, p, q, dp, dq, qinv] = integers.map(from_be);
        Key { n, e, d, p, q, dp, dq, qinv }
    }

    pub fn sign_sha256(&self, message: &[u8]) -> Result<Vec<u8>, String> {
        let size = bits(&self.n).div_ceil(8);
        let encoded = from_be(&emsa_pkcs1_sha256(message, size)?);
        let signature = self.private(&encoded);
        let width = significant(&self.n).len();
        let check = Mont::new(&self.n).pow(&padded(&signature, width), &self.e, 1);
        if compare(&check, &encoded) != Ordering::Equal {
            return Err(boring(0x7c, "INTERNAL_ERROR"));
        }
        Ok(to_be(&signature, size))
    }

    pub fn check(&self) -> Result<(), String> {
        let n_bits = bits(&self.n);
        if n_bits > 16 * 1024 {
            return Err(boring(0x80, "MODULUS_TOO_LARGE"));
        }
        if n_bits < 512 {
            return Err(boring(0x7e, "KEY_SIZE_TOO_SMALL"));
        }
        if !is_odd(&self.n) {
            return Err(boring(0x68, "BAD_RSA_PARAMETERS"));
        }
        let e_bits = bits(&self.e);
        if e_bits < 2 || !is_odd(&self.e) || e_bits > 33 {
            return Err(boring(0x65, "BAD_E_VALUE"));
        }
        if compare(&self.d, &self.n) != Ordering::Less {
            return Err(boring(0x93, "D_OUT_OF_RANGE"));
        }
        if compare(&self.p, &self.n) != Ordering::Less
            || compare(&self.q, &self.n) != Ordering::Less
            || compare(&mul(&self.p, &self.q), &self.n) != Ordering::Equal
        {
            return Err(boring(0x84, "N_NOT_EQUAL_P_Q"));
        }
        let p_1 = sub(&self.p, &[1]);
        let q_1 = sub(&self.q, &[1]);
        let de = mul(&self.d, &self.e);
        if !is_one(&rem(&de, &p_1)) || !is_one(&rem(&de, &q_1)) {
            return Err(boring(0x77, "D_E_NOT_CONGRUENT_TO_1"));
        }
        if compare(&self.dp, &rem(&self.d, &p_1)) != Ordering::Equal
            || compare(&self.dq, &rem(&self.d, &q_1)) != Ordering::Equal
            || compare(&self.qinv, &self.p) != Ordering::Less
            || !is_one(&rem(&mul(&self.qinv, &self.q), &self.p))
        {
            return Err(boring(0x6f, "CRT_VALUES_INCORRECT"));
        }
        Ok(())
    }

    fn private(&self, m: &[u64]) -> Vec<u64> {
        let (p_width, q_width) = (significant(&self.p).len(), significant(&self.q).len());
        let mont_p = Mont::new(&self.p);
        let mont_q = Mont::new(&self.q);
        let s1 = mont_p.pow(&padded(&rem(m, &self.p), p_width), &self.dp, p_width);
        let s2 = mont_q.pow(&padded(&rem(m, &self.q), q_width), &self.dq, q_width);
        let s2_mod_p = padded(&rem(&s2, &self.p), p_width);
        let (difference, borrow) = sub_borrow(&s1, &s2_mod_p);
        let wrapped = add_wrapping(&difference, &mont_p.n);
        let difference = select(borrow, &wrapped, &difference);
        let h = mont_p.mul(&mont_p.mul(&padded(&self.qinv, p_width), &mont_p.rr), &difference);
        add(&mul(&h, &self.q), &s2)
    }
}

#[cfg(test)]
pub(crate) mod fixtures {
    pub(crate) const MESSAGE: &[u8] = b"header.claims";

    pub(crate) fn der(text: &str) -> Vec<u8> {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.decode(text).unwrap()
    }

    pub(crate) fn hex(text: &str) -> Vec<u8> {
        (0..text.len()).step_by(2).map(|at| u8::from_str_radix(&text[at..at + 2], 16).unwrap()).collect()
    }

    pub(crate) const KEY_1024_PKCS8: &str = concat!(
        "MIICdgIBADANBgkqhkiG9w0BAQEFAASCAmAwggJcAgEAAoGBAMgixs8brxBlpUf44GejXzwYg+zupXWCXt2d9x2gHR5IHZdl",
        "g21wL9CfGD+xM39E8JTN687kZwYcsnIoOXCNZ7NM1NY2rmeO6Kr/Ttax//0dcyCI21+znkWOn+GkI61mCjRPmSm7khh9tuKI",
        "7VSGp3bpAey53C7FC/3enQPzgk4xAgMBAAECgYEAksPN/3tRujiQKGN+TQIliLCBrnKjq7TbVLHO0k7ki5xe9vNemha3Ocox",
        "wiN0nFQ2CSmpT6N3WagZxFVzKfLIpAo64bfi+ONXd8GujAQNMtUOqv2mg5TQKnLjw8E9XAz22Qit0/Oa5EqnCYzGVWwUqTg6",
        "KtHHHnCt7ZA69PGimTECQQD8MkNCY/JWG88dR0l469lftNzGSvucugulYbG0YyHfG+Ci4iF6HExqllO7U2ZdH0znPAM1TIqR",
        "Ey3CPup6OPKjAkEAyyeBvrjddpZ3vD2OGp/7PxaUqOyOpHnTEZYFS+XNtvDaCYhz01pwnj4AqslpR+IB7J5qJYtQo6Nsz2I6",
        "DG7dGwJATT9wDqPilLGL7SHqxVkoigIyJaLOEyGBc7TK48ABnf9B/WJacra8SWGmYBiZoCh4O9PL/8VkJC/FslvnImzTFQJA",
        "GO3OJAM3Wdf49WZwS6AaCpHQyDHPByvT1LKeD8QxTCOd/dF6tRLCAwkEt/BjNOjs54ZA7D5+NLZXIdOh3+iyxQJAGfyKluwd",
        "9qCJaYigehYRMZKy4xcDIfGoUv4QcZSOTCKno40r+58atEXRr+EaeWcLlTHoEbgqh3fqhR4LFJ2NSg==",
    );
    pub(crate) const KEY_1024_PKCS1: &str = concat!(
        "MIICXAIBAAKBgQDIIsbPG68QZaVH+OBno188GIPs7qV1gl7dnfcdoB0eSB2XZYNtcC/Qnxg/sTN/RPCUzevO5GcGHLJyKDlw",
        "jWezTNTWNq5njuiq/07Wsf/9HXMgiNtfs55Fjp/hpCOtZgo0T5kpu5IYfbbiiO1Uhqd26QHsudwuxQv93p0D84JOMQIDAQAB",
        "AoGBAJLDzf97Ubo4kChjfk0CJYiwga5yo6u021SxztJO5IucXvbzXpoWtznKMcIjdJxUNgkpqU+jd1moGcRVcynyyKQKOuG3",
        "4vjjV3fBrowEDTLVDqr9poOU0Cpy48PBPVwM9tkIrdPzmuRKpwmMxlVsFKk4OirRxx5wre2QOvTxopkxAkEA/DJDQmPyVhvP",
        "HUdJeOvZX7Tcxkr7nLoLpWGxtGMh3xvgouIhehxMapZTu1NmXR9M5zwDNUyKkRMtwj7qejjyowJBAMsngb643XaWd7w9jhqf",
        "+z8WlKjsjqR50xGWBUvlzbbw2gmIc9NacJ4+AKrJaUfiAeyeaiWLUKOjbM9iOgxu3RsCQE0/cA6j4pSxi+0h6sVZKIoCMiWi",
        "zhMhgXO0yuPAAZ3/Qf1iWnK2vElhpmAYmaAoeDvTy//FZCQvxbJb5yJs0xUCQBjtziQDN1nX+PVmcEugGgqR0Mgxzwcr09Sy",
        "ng/EMUwjnf3RerUSwgMJBLfwYzTo7OeGQOw+fjS2VyHTod/ossUCQBn8ipbsHfagiWmIoHoWETGSsuMXAyHxqFL+EHGUjkwi",
        "p6ONK/ufGrRF0a/hGnlnC5Ux6BG4Kod36oUeCxSdjUo=",
    );
    pub(crate) const SIGNATURE_1024: &str = concat!(
        "79ae3692e11159d28f8be7e2faedd3b545a0d79243b2c9278ce36b0967665cd0dd45a1555ffd178c30b368abdb185a83",
        "34318cb523221737f38d84a4ed60899fceb00018dff2211fc2206df9857e2c2fe4aa82e7441b93184d7d314222f45950",
        "18cb1295bb3d3e6a1d12a91009dc983bdc9923e16d79f62e571e09d8d1995ccc",
    );
    pub(crate) const KEY_512_E3_PKCS1: &str = concat!(
        "MIIBOwIBAAJBANVYLwX4BBS+JuNy1OFM9Ejmj7WBDi8Kwns+ZXDn2YqBYVg2KmMZ4zLh54Uy64Ni/0197AHT0/oC0pSBw9V0",
        "/yECAQMCQQCOOsoD+q1jKW9CTI3riKLbRF/OVgl0sdb81EOgmpEG/7MkIO24soHbCv5wEfMCgXC88+HW5/y+5o28V+qLQvDL",
        "AiEA+0mPnii/jSh7XZAngXAKVKmwzVrQH3FlLLlHREaBA10CIQDZWHUnpU6TQdYMTPB9j5aBiF9L5Ke5akPRQLafvg+SlQIh",
        "AKeGX77F1QjFp5O1b6ugBuMbyzOR4BT2Q3MmL4LZq1eTAiEAkOWjb8OJt4E5XYigU7UPAQWU3UMae5wtNiskan61DGMCIQC9",
        "B5OKIVlaQfjoTz4eie8DOMUDpLoVYcgiv+FF9u6vqA==",
    );
    pub(crate) const SIGNATURE_512_E3: &str = concat!(
        "c13f9738f6536ca1fc829fa97d9ccebfb8081a390d8595107c193e08165f48f1f659d42b5fd6f266a062710a2dc9456d",
        "2005f4380c35826f01a7ae697d43c890",
    );
    pub(crate) const KEY_P256_PKCS8: &str = concat!(
        "MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQg6HLMsYEImvC2r8yP4ZcG6ssO3riJbhTzPitI1kzC0pGhRANC",
        "AARhVPKJPVI5Tjowm4xglf/1GUKz/33F9mBI0cp9ZHV622tB/Dz0wOiyHKLsB+shDcX2IjRCgjMc2Z88S5tJfVGr",
    );
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;

    fn key(text: &str) -> Key {
        let der = der(text);
        let (key, rest) = crate::boring_pem::rsa_private_key(&der).unwrap();
        assert!(rest.is_empty());
        key
    }

    fn public_op(signature: &[u8], key: &Key) -> Vec<u8> {
        let base = from_be(signature);
        let mut acc = vec![1u64];
        for bit in (0..bits(&key.e)).rev() {
            acc = rem(&mul(&acc, &acc), &key.n);
            if (key.e[bit / 64] >> (bit % 64)) & 1 == 1 {
                acc = rem(&mul(&acc, &base), &key.n);
            }
        }
        to_be(&acc, bits(&key.n).div_ceil(8))
    }

    fn expected_encoding(size: usize) -> Vec<u8> {
        let mut encoded = vec![0x00, 0x01];
        encoded.resize(size - 51 - 1, 0xff);
        encoded.push(0x00);
        encoded.extend_from_slice(&DIGEST_INFO_SHA256);
        encoded.extend_from_slice(ring::digest::digest(&ring::digest::SHA256, MESSAGE).as_ref());
        encoded
    }

    #[test]
    fn keys_ring_refuses_sign_like_openssl() {
        for (text, signature) in [(KEY_1024_PKCS1, SIGNATURE_1024), (KEY_512_E3_PKCS1, SIGNATURE_512_E3)] {
            assert!(ring::signature::RsaKeyPair::from_der(&der(text)).is_err(), "ring must refuse the fixture");
            let key = key(text);
            let signed = key.sign_sha256(MESSAGE).unwrap();
            assert_eq!(signed, hex(signature));
            assert_eq!(public_op(&signed, &key), expected_encoding(signed.len()));
        }
    }

    #[test]
    fn refusals_follow_boringssl_checks_in_order() {
        let base = || key(KEY_1024_PKCS1);
        let refusal = |key: Key| key.check().unwrap_err();
        let mut key = base();
        key.n = from_be(&[0xff; 48]);
        assert_eq!(refusal(key), "error:0400007e:RSA routines:OPENSSL_internal:KEY_SIZE_TOO_SMALL");
        let mut key = base();
        key.n = padded(&[1], 257);
        key.n[256] = 1;
        assert_eq!(refusal(key), "error:04000080:RSA routines:OPENSSL_internal:MODULUS_TOO_LARGE");
        let mut key = base();
        key.n = add(&key.n, &[1]);
        assert_eq!(refusal(key), "error:04000068:RSA routines:OPENSSL_internal:BAD_RSA_PARAMETERS");
        for e in [vec![1u64], vec![65538], vec![(1u64 << 33) + 1]] {
            let mut key = base();
            key.e = e;
            assert_eq!(refusal(key), "error:04000065:RSA routines:OPENSSL_internal:BAD_E_VALUE");
        }
        let mut key = base();
        key.e = vec![3];
        assert_eq!(refusal(key), "error:04000077:RSA routines:OPENSSL_internal:D_E_NOT_CONGRUENT_TO_1");
        let mut key = base();
        key.qinv = add(&key.qinv, &[1]);
        assert_eq!(refusal(key), "error:0400006f:RSA routines:OPENSSL_internal:CRT_VALUES_INCORRECT");
        let mut key = base();
        key.p = add(&key.p, &[2]);
        assert_eq!(refusal(key), "error:04000084:RSA routines:OPENSSL_internal:N_NOT_EQUAL_P_Q");
    }

    #[test]
    fn signing_with_an_unchecked_small_modulus_is_refused_not_a_panic() {
        // `from_integers` does not run `check()`; the padding refuses a modulus too small for PKCS#1 v1.5
        // framing (size < 11) or for the 51-byte SHA-256 DigestInfo (size < 62) before any arithmetic.
        for (bytes, error) in [
            (1, "error:0400007e:RSA routines:OPENSSL_internal:KEY_SIZE_TOO_SMALL"),
            (10, "error:0400007e:RSA routines:OPENSSL_internal:KEY_SIZE_TOO_SMALL"),
            (11, "error:04000076:RSA routines:OPENSSL_internal:DIGEST_TOO_BIG_FOR_RSA_KEY"),
            (61, "error:04000076:RSA routines:OPENSSL_internal:DIGEST_TOO_BIG_FOR_RSA_KEY"),
        ] {
            let mut key = key(KEY_1024_PKCS1);
            key.n = from_be(&vec![0xc5; bytes]);
            assert_eq!(key.sign_sha256(MESSAGE).unwrap_err(), error, "{bytes}-byte modulus");
        }
        let mut encoded = emsa_pkcs1_sha256(MESSAGE, 62).unwrap();
        assert_eq!(encoded.drain(..11).collect::<Vec<u8>>(), [0x00, 0x01, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00]);
        assert_eq!(emsa_pkcs1_sha256(MESSAGE, 128).unwrap(), expected_encoding(128));
    }
}
