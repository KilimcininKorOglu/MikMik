use base64::Engine;
use ring::aead;
use serde_json::{Map, Value};

#[derive(Clone)]
pub struct Key {
    pub kid: String,
    seal: [u8; 32],
    sign: Vec<u8>,
}

pub fn keys(secrets: &[String]) -> Vec<Key> {
    secrets
        .iter()
        .map(|secret| {
            let digest = ring::digest::digest(&ring::digest::SHA256, secret.as_bytes());
            let mut seal = [0u8; 32];
            seal.copy_from_slice(digest.as_ref());
            Key { kid: hex(&seal[..8]), seal, sign: secret.as_bytes().to_vec() }
        })
        .collect()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn b64url() -> base64::engine::GeneralPurpose {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
}

pub fn random_bytes(count: usize) -> Vec<u8> {
    let mut out = vec![0u8; count];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut out).expect("system randomness");
    out
}

pub fn random_token() -> String {
    b64url().encode(random_bytes(32))
}

pub fn base64url(bytes: &[u8]) -> String {
    b64url().encode(bytes)
}

pub fn sha256(bytes: &[u8]) -> Vec<u8> {
    ring::digest::digest(&ring::digest::SHA256, bytes).as_ref().to_vec()
}

pub fn sha256_hex(text: &str) -> String {
    hex(&sha256(text.as_bytes()))
}

/// Compares two byte strings in time independent of where they differ.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let diff = a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | std::hint::black_box(x ^ y));
    std::hint::black_box(diff) == 0
}

fn key_for<'a>(keys: &'a [Key], header: &Value) -> Option<&'a Key> {
    match header.get("kid") {
        None => keys.first(),
        Some(Value::String(kid)) => keys.iter().find(|key| key.kid == *kid),
        Some(_) => None,
    }
}

fn now_seconds() -> i64 {
    chrono::Utc::now().timestamp()
}

fn span_seconds(amount: f64, unit_seconds: f64) -> i64 {
    (amount * unit_seconds).round() as i64
}

fn segment(value: &Value) -> String {
    b64url().encode(value.to_string())
}

fn decode_segment(text: &str) -> Option<Value> {
    let bytes = b64url().decode(text).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub struct Identity<'a> {
    pub sub: &'a str,
    pub email: Option<&'a str>,
    pub name: Option<&'a str>,
    pub groups: Option<&'a [String]>,
    pub billing_group_tag: Option<&'a str>,
}

pub fn mint(identity: &Identity<'_>, keys: &[Key], ttl_hours: f64, issuer: Option<&str>) -> String {
    let key = &keys[0];
    let header = serde_json::json!({"alg": "HS256", "typ": "JWT", "kid": key.kid});
    let mut payload = Map::new();
    payload.insert("sub".into(), Value::String(identity.sub.into()));
    if let Some(email) = identity.email {
        payload.insert("email".into(), Value::String(email.into()));
    }
    if let Some(name) = identity.name {
        payload.insert("name".into(), Value::String(name.into()));
    }
    if let Some(groups) = identity.groups {
        payload.insert("groups".into(), Value::Array(groups.iter().cloned().map(Value::String).collect()));
    }
    if let Some(tag) = identity.billing_group_tag {
        payload.insert("billing_group_tag".into(), Value::String(tag.into()));
    }
    let now = now_seconds();
    payload.insert("aud".into(), Value::String(AUDIENCE.into()));
    payload.insert("iat".into(), Value::from(now));
    payload.insert("exp".into(), Value::from(now + span_seconds(ttl_hours, 3600.0)));
    if let Some(issuer) = issuer {
        payload.insert("iss".into(), Value::String(issuer.into()));
    }
    let signing_input = format!("{}.{}", segment(&header), segment(&Value::Object(payload)));
    let tag = ring::hmac::sign(&ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &key.sign), signing_input.as_bytes());
    format!("{signing_input}.{}", b64url().encode(tag.as_ref()))
}

pub const AUDIENCE: &str = "claude-gateway";

#[derive(Clone, Debug, Default)]
pub struct Session {
    pub sub: String,
    pub email: Option<String>,
    pub name: Option<String>,
    pub groups: Option<Vec<String>>,
    pub billing_group_tag: Option<String>,
}

fn time_claims_ok(payload: &Map<String, Value>) -> bool {
    let now = now_seconds() as f64;
    for (name, check) in [("exp", true), ("nbf", false), ("iat", false)] {
        match payload.get(name) {
            None => {}
            Some(Value::Number(number)) => {
                let at = number.as_f64().unwrap_or(f64::NAN);
                if check && at <= now {
                    return false;
                }
                if name == "nbf" && at > now {
                    return false;
                }
            }
            Some(_) => return false,
        }
    }
    true
}

pub fn verify(token: &str, keys: &[Key], issuer: Option<&str>) -> Option<Session> {
    let mut parts = token.split('.');
    let (header_text, payload_text, signature_text) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let header = decode_segment(header_text)?;
    if header.get("alg").and_then(Value::as_str) != Some("HS256") || header.get("crit").is_some() {
        return None;
    }
    let key = key_for(keys, &header)?;
    let signature = b64url().decode(signature_text).ok()?;
    let signing_input = format!("{header_text}.{payload_text}");
    ring::hmac::verify(&ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &key.sign), signing_input.as_bytes(), &signature).ok()?;
    let Value::Object(payload) = decode_segment(payload_text)? else { return None };
    if !time_claims_ok(&payload) {
        return None;
    }
    let audience_ok = match payload.get("aud") {
        Some(Value::String(aud)) => aud == AUDIENCE,
        Some(Value::Array(list)) => list.iter().any(|aud| aud.as_str() == Some(AUDIENCE)),
        _ => false,
    };
    if !audience_ok {
        return None;
    }
    if let Some(issuer) = issuer {
        if payload.get("iss").and_then(Value::as_str) != Some(issuer) {
            return None;
        }
    }
    let text = |name: &str| payload.get(name).and_then(Value::as_str).map(str::to_string);
    Some(Session {
        sub: text("sub").unwrap_or_default(),
        email: text("email"),
        name: text("name"),
        groups: payload.get("groups").and_then(Value::as_array).map(|list| list.iter().filter_map(|group| group.as_str().map(str::to_string)).collect()),
        billing_group_tag: text("billing_group_tag"),
    })
}

pub fn seal(kind: &str, payload: Map<String, Value>, keys: &[Key], seconds: i64) -> String {
    let key = &keys[0];
    let header = serde_json::json!({"alg": "dir", "enc": "A256GCM", "kid": key.kid});
    let protected = segment(&header);
    let mut claims = payload;
    claims.insert("kind".into(), Value::String(kind.into()));
    let now = now_seconds();
    claims.insert("iat".into(), Value::from(now));
    claims.insert("exp".into(), Value::from(now + seconds));
    let mut nonce = [0u8; 12];
    nonce.copy_from_slice(&random_bytes(12));
    let sealing = aead::LessSafeKey::new(aead::UnboundKey::new(&aead::AES_256_GCM, &key.seal).expect("32-byte key"));
    let mut buffer = Value::Object(claims).to_string().into_bytes();
    let tag = sealing.seal_in_place_separate_tag(aead::Nonce::assume_unique_for_key(nonce), aead::Aad::from(protected.as_bytes()), &mut buffer).expect("AES-GCM seal");
    format!("{protected}..{}.{}.{}", b64url().encode(nonce), b64url().encode(&buffer), b64url().encode(tag.as_ref()))
}

pub fn open(kind: &str, token: &str, keys: &[Key]) -> Option<Map<String, Value>> {
    let parts: Vec<&str> = token.split('.').collect();
    let [protected, encrypted_key, iv, ciphertext, tag] = parts.as_slice() else { return None };
    if !encrypted_key.is_empty() {
        return None;
    }
    let header = decode_segment(protected)?;
    if header.get("alg").and_then(Value::as_str) != Some("dir") || header.get("enc").and_then(Value::as_str) != Some("A256GCM") {
        return None;
    }
    let key = key_for(keys, &header)?;
    let iv = b64url().decode(iv).ok()?;
    let nonce = aead::Nonce::try_assume_unique_for_key(&iv).ok()?;
    let mut buffer = b64url().decode(ciphertext).ok()?;
    buffer.extend(b64url().decode(tag).ok()?);
    let opening = aead::LessSafeKey::new(aead::UnboundKey::new(&aead::AES_256_GCM, &key.seal).ok()?);
    let plain = opening.open_in_place(nonce, aead::Aad::from(protected.as_bytes()), &mut buffer).ok()?;
    let Value::Object(claims) = serde_json::from_slice(plain).ok()? else { return None };
    if !time_claims_ok(&claims) || claims.get("kind").and_then(Value::as_str) != Some(kind) {
        return None;
    }
    Some(claims)
}

pub const POLL_INTERVAL: i64 = 5;
pub const GRANT_SECONDS: i64 = 600;
pub const STATE_SECONDS: i64 = 300;

pub fn user_code() -> String {
    const ALPHABET: &[u8] = b"BCDFGHJKMNPQRSTVWXYZ";
    let bytes = random_bytes(8);
    let mut out = String::with_capacity(9);
    for (index, byte) in bytes.iter().enumerate() {
        if index == 4 {
            out.push('-');
        }
        out.push(ALPHABET[*byte as usize % ALPHABET.len()] as char);
    }
    out
}

pub fn device_code_key(code: &str) -> String {
    format!("device:dc:{}", sha256_hex(code))
}

pub fn user_code_key(code: &str) -> String {
    let normal: String = code.to_uppercase().chars().filter(|c| c.is_ascii_uppercase() || c.is_ascii_digit()).collect();
    format!("device:uc:{normal}")
}

pub fn rate_key(kind: &str, id: &str) -> String {
    format!("rl:{kind}:{id}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secrets() -> Vec<Key> {
        keys(&["a".repeat(32), "b".repeat(32)])
    }

    #[test]
    fn sessions_verify_under_any_key_and_only_for_their_audience_and_issuer() {
        let groups = vec!["eng".to_string()];
        let identity = Identity { sub: "u1", email: Some("u1@example.com"), name: None, groups: Some(&groups), billing_group_tag: None };
        let token = mint(&identity, &secrets(), 1.0, Some("https://gw.example.com"));
        let session = verify(&token, &secrets(), Some("https://gw.example.com")).unwrap();
        assert_eq!((session.sub.as_str(), session.email.as_deref(), session.groups), ("u1", Some("u1@example.com"), Some(groups)));
        assert!(verify(&token, &secrets(), Some("https://other.example.com")).is_none());
        assert!(verify(&token, &keys(&["c".repeat(32)]), Some("https://gw.example.com")).is_none());
        let rotated = keys(&["z".repeat(32), "a".repeat(32)]);
        assert!(verify(&token, &rotated, Some("https://gw.example.com")).is_some(), "an older secret still verifies by kid");
        let header = decode_segment(token.split('.').next().unwrap()).unwrap();
        assert_eq!(header.to_string(), format!("{{\"alg\":\"HS256\",\"typ\":\"JWT\",\"kid\":\"{}\"}}", secrets()[0].kid));
    }

    #[test]
    fn sealed_state_opens_only_as_its_kind() {
        let mut payload = Map::new();
        payload.insert("r".into(), serde_json::json!({"status": "pending"}));
        let token = seal("device_grant", payload, &secrets(), 600);
        assert_eq!(open("device_grant", &token, &secrets()).unwrap()["r"]["status"], "pending");
        assert!(open("oauth_state", &token, &secrets()).is_none());
        let code = user_code();
        assert_eq!(code.len(), 9);
        assert_eq!(user_code_key(&code.to_lowercase()), format!("device:uc:{}", code.replace('-', "")));
    }
}
