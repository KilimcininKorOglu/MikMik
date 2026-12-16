use base64::Engine;
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

const GATE: &str = "bot_protected_tengu_tranquil_rain";
const SPKI_PREFIX: [u8; 12] = [0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00];
const SIGNED_SENDERS: [&str; 3] = ["team-lead", "user", "system"];

static KEYS: Mutex<Option<HashMap<String, Ed25519KeyPair>>> = Mutex::new(None);

fn slot(inbox: &Path) -> String {
    inbox.to_string_lossy().to_lowercase()
}

pub fn issue(inbox: &Path) -> Result<Option<String>, String> {
    if !crate::flags::on(GATE) {
        return Ok(None);
    }
    const FAILED: &str = "Claude Code couldn't create the signing key that a teammate in its own terminal pane needs, so the teammate was not started. To run teammates without panes, restart Claude Code with --teammate-mode in-process, or set teammateMode to in-process in your settings and restart.";
    let rng = ring::rand::SystemRandom::new();
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).map_err(|_| FAILED.to_string())?;
    let pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).map_err(|_| FAILED.to_string())?;
    let mut spki = SPKI_PREFIX.to_vec();
    spki.extend_from_slice(pair.public_key().as_ref());
    KEYS.lock().unwrap_or_else(|error| error.into_inner()).get_or_insert_with(HashMap::new).insert(slot(inbox), pair);
    Ok(Some(format!("{}.{}", super::now_ms(), base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(spki))))
}

pub fn forget(inbox: &Path) {
    if let Some(keys) = KEYS.lock().unwrap_or_else(|error| error.into_inner()).as_mut() {
        keys.remove(&slot(inbox));
    }
}

pub fn restamp(key: &str) -> String {
    let digits = key.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return key.to_string();
    }
    format!("{}{}", super::now_ms(), &key[digits..])
}

fn signed_bytes(envelope: &Map<String, Value>) -> Vec<u8> {
    let field = |key: &str| envelope.get(key).cloned().unwrap_or(Value::Null);
    json!(["claude-team-lead-entry-v1", field("msg_id"), field("from"), field("timestamp"), field("text"), field("summary"), field("color"), field("from_plugin")])
        .to_string()
        .into_bytes()
}

pub fn sign(inbox: &Path, envelope: &Map<String, Value>) -> Option<String> {
    let from = envelope.get("from").and_then(Value::as_str)?;
    if !SIGNED_SENDERS.contains(&from) {
        return None;
    }
    let keys = KEYS.lock().unwrap_or_else(|error| error.into_inner());
    let pair = keys.as_ref()?.get(&slot(inbox))?;
    Some(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(pair.sign(&signed_bytes(envelope))))
}

pub fn enabled() -> bool {
    crate::flags::on(GATE)
}

pub fn signed_sender(from: &str) -> bool {
    let folded = from.trim().to_lowercase();
    SIGNED_SENDERS.contains(&folded.as_str())
}

pub fn key_time(key: &str) -> Option<u64> {
    let (stamp, spki) = key.split_once('.')?;
    let well_formed = !stamp.is_empty()
        && stamp.bytes().all(|b| b.is_ascii_digit())
        && !spki.is_empty()
        && spki.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    let time: u64 = stamp.parse().ok().filter(|_| well_formed)?;
    (time <= (1 << 53) - 1).then_some(time)
}

fn public_key(key: &str) -> Option<Vec<u8>> {
    key_time(key)?;
    let (_, spki) = key.split_once('.')?;
    let der = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(spki).ok()?;
    (der.len() == SPKI_PREFIX.len() + 32 && der.starts_with(&SPKI_PREFIX)).then(|| der[SPKI_PREFIX.len()..].to_vec())
}

pub fn verify(key: &str, envelope: &Map<String, Value>) -> bool {
    let (Some(public), Some(signature)) = (public_key(key), envelope.get("lead_sig").and_then(Value::as_str)) else { return false };
    let Ok(signature) = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(signature) else { return false };
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, public).verify(&signed_bytes(envelope), &signature).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_signed_envelope_verifies_against_the_handed_key() {
        let inbox = Path::new("/tmp/Teams/T/inboxes/Researcher.json");
        let key = issue(inbox).unwrap().expect("the gate is on by default");
        let (stamp, spki) = key.split_once('.').unwrap();
        assert!(stamp.bytes().all(|b| b.is_ascii_digit()));
        let spki = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(spki).unwrap();
        assert_eq!(&spki[..12], &SPKI_PREFIX);
        let mut envelope = Map::new();
        for (field, value) in [("from", "team-lead"), ("text", "go"), ("timestamp", "2026-12-11T00:00:00.000Z"), ("msg_id", "m-1")] {
            envelope.insert(field.into(), json!(value));
        }
        let sig = sign(Path::new("/tmp/teams/t/inboxes/researcher.json"), &envelope).expect("signed");
        let public = ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, &spki[12..]);
        public.verify(&signed_bytes(&envelope), &base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(sig).unwrap()).unwrap();
        envelope.insert("from".into(), json!("researcher"));
        assert!(sign(inbox, &envelope).is_none(), "a teammate's own envelope is not the lead's to sign");
        forget(inbox);
        envelope.insert("from".into(), json!("team-lead"));
        assert!(sign(inbox, &envelope).is_none());
        assert!(restamp("12.abc").ends_with(".abc") && restamp("12.abc") != "12.abc");
    }
}
