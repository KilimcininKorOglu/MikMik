use base64::Engine;
use serde_json::{Map, Value};
use std::io::{IsTerminal, Read, Write};

const HELP: &str = include_str!("../../../../assets/subhelp/self_hosted_runner_decode_token.txt");
const STDIN_LIMIT: usize = 16384;
const LEEWAY: i64 = 60;

struct Args {
    header: bool,
    verify: bool,
    check_expiry: bool,
    help: bool,
    api_url: Option<String>,
    identity: Option<String>,
    jwks_file: Option<String>,
    token: Option<String>,
}

fn parse(args: &[String]) -> Result<Args, String> {
    let mut parsed = Args { header: false, verify: true, check_expiry: true, help: false, api_url: None, identity: None, jwks_file: None, token: None };
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        match arg {
            "--help" | "-h" => parsed.help = true,
            "--header" => parsed.header = true,
            "--verify" => parsed.verify = true,
            "--no-verify" => parsed.verify = false,
            "--no-check-expiry" => parsed.check_expiry = false,
            "--api-url" => {
                index += 1;
                parsed.api_url = Some(args.get(index).cloned().ok_or("decode-token: --api-url requires a value")?);
            }
            "--identity" => {
                index += 1;
                let value = args.get(index).cloned();
                let valid = value.as_deref().is_some_and(|v| v.strip_prefix("ccpool_").is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')));
                if !valid {
                    return Err("decode-token: --identity requires the ID of the environment that the token must be for (ccpool_...)".into());
                }
                parsed.identity = value;
            }
            "--jwks-file" => {
                index += 1;
                match args.get(index) {
                    Some(path) if !path.is_empty() && !path.starts_with('-') => parsed.jwks_file = Some(path.clone()),
                    _ => return Err("decode-token: --jwks-file requires a path".into()),
                }
            }
            other => {
                if other.starts_with('-') {
                    return Err(format!("decode-token: unknown flag {other}"));
                }
                if parsed.token.is_some() {
                    return Err("decode-token: at most one positional token argument".into());
                }
                parsed.token = Some(other.to_string());
            }
        }
        index += 1;
    }
    if !parsed.verify && (parsed.identity.is_some() || parsed.jwks_file.is_some()) {
        return Err("decode-token: --no-verify cannot be used with --identity or --jwks-file".into());
    }
    Ok(parsed)
}

struct Parts<'a> {
    header: &'a str,
    payload: &'a str,
    signature: &'a str,
}

fn split(token: &str) -> Result<(String, Vec<String>), String> {
    let trimmed = token.trim();
    let stripped = {
        let lowered = trimmed.to_ascii_lowercase();
        let _ = lowered;
        match regex::Regex::new(r"(?i)^sk-ant-[a-z0-9]+-").map(|pattern| pattern.replace(trimmed, "").into_owned()) {
            Ok(text) => text,
            Err(_) => trimmed.to_string(),
        }
    };
    let parts: Vec<String> = stripped.split('.').map(str::to_string).collect();
    if parts.len() != 3 || parts.iter().any(|p| p.is_empty()) {
        return Err(format!(
            "decode-token: not a JWT \u{2014} expected 3 dot-separated base64url segments (after stripping any sk-ant- prefix), got {}",
            parts.len()
        ));
    }
    Ok((stripped, parts))
}

fn decode_segment(segment: &str, what: &str) -> Result<Map<String, Value>, String> {
    if !segment.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
        return Err(format!("decode-token: {what} is not valid base64url (unexpected characters)"));
    }
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(segment).unwrap_or_default();
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let value: Value = serde_json::from_str(&text).map_err(|error| {
        let detail = if error.is_eof() { "JSON Parse error: Unexpected EOF".to_string() } else { format!("JSON Parse error: {error}") };
        format!("decode-token: {what} is not valid JSON: SyntaxError: {detail}")
    })?;
    match value {
        Value::Object(map) => Ok(map),
        _ => Err(format!("decode-token: {what} is not a JSON object")),
    }
}

fn check_expiry(payload: &Map<String, Value>, now: i64) -> Result<(), String> {
    let Some(exp) = payload.get("exp").and_then(Value::as_f64) else {
        return Err("decode-token: token has no numeric `exp` claim".into());
    };
    if now as f64 > exp + LEEWAY as f64 {
        let when = chrono::DateTime::from_timestamp(exp as i64, 0).map(|t| t.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()).unwrap_or_default();
        return Err(format!("decode-token: token EXPIRED at {when} ({}s ago)", (now as f64 - exp).round() as i64));
    }
    if let Some(nbf) = payload.get("nbf").and_then(Value::as_f64) {
        if ((now + LEEWAY) as f64) < nbf {
            let when = chrono::DateTime::from_timestamp(nbf as i64, 0).map(|t| t.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()).unwrap_or_default();
            return Err(format!("decode-token: token not valid until {when}"));
        }
    }
    Ok(())
}

fn der_len(len: usize) -> Vec<u8> {
    if len < 128 {
        vec![len as u8]
    } else if len < 256 {
        vec![0x81, len as u8]
    } else {
        vec![0x82, (len >> 8) as u8, len as u8]
    }
}

fn der_uint(bytes: &[u8]) -> Vec<u8> {
    let mut trimmed: Vec<u8> = bytes.iter().skip_while(|b| **b == 0).copied().collect();
    if trimmed.first().is_none_or(|b| b & 0x80 != 0) {
        trimmed.insert(0, 0);
    }
    let mut out = vec![0x02];
    out.extend(der_len(trimmed.len()));
    out.extend(trimmed);
    out
}

fn b64(value: &Value, field: &str) -> Option<Vec<u8>> {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(value.get(field)?.as_str()?.trim_end_matches('=')).ok()
}

fn verify_signature(alg: &str, key: &Value, signed: &[u8], signature: &[u8]) -> Result<bool, String> {
    use ring::signature::{UnparsedPublicKey, ECDSA_P256_SHA256_FIXED, ECDSA_P384_SHA384_FIXED, RSA_PKCS1_2048_8192_SHA256};
    let bad_key = || "decode-token: the JWKS key is not usable".to_string();
    match alg {
        "ES256" | "ES384" => {
            let (x, y) = (b64(key, "x").ok_or_else(bad_key)?, b64(key, "y").ok_or_else(bad_key)?);
            let mut point = vec![0x04];
            point.extend(x);
            point.extend(y);
            let algorithm: &'static dyn ring::signature::VerificationAlgorithm = if alg == "ES256" { &ECDSA_P256_SHA256_FIXED } else { &ECDSA_P384_SHA384_FIXED };
            Ok(UnparsedPublicKey::new(algorithm, point).verify(signed, signature).is_ok())
        }
        "RS256" => {
            let (n, e) = (b64(key, "n").ok_or_else(bad_key)?, b64(key, "e").ok_or_else(bad_key)?);
            let mut body = der_uint(&n);
            body.extend(der_uint(&e));
            let mut der = vec![0x30];
            der.extend(der_len(body.len()));
            der.extend(body);
            Ok(UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, der).verify(signed, signature).is_ok())
        }
        _ => Err("decode-token: ES512 signatures are not verifiable in this build".into()),
    }
}

async fn verify(parts: &Parts<'_>, header: &Map<String, Value>, payload: &Map<String, Value>, jwks_url: &str, args: &Args) -> Result<String, String> {
    let alg = header.get("alg").and_then(Value::as_str);
    let kid = header.get("kid").and_then(Value::as_str);
    let (Some(alg), Some(kid)) = (alg, kid) else {
        return Err("decode-token: JWT header is missing `alg` or `kid` \u{2014} cannot select a JWKS key".into());
    };
    if args.identity.is_some() && alg != "ML-DSA-65" {
        return Err("decode-token: not a session identity token: --identity accepts only alg ML-DSA-65".into());
    }
    let (kty, crv): (&str, Option<&str>) = match alg {
        "ES256" => ("EC", Some("P-256")),
        "ES384" => ("EC", Some("P-384")),
        "ES512" => ("EC", Some("P-521")),
        "RS256" => ("RSA", None),
        "ML-DSA-65" if args.identity.is_some() => ("AKP", None),
        other => return Err(format!("decode-token: unsupported alg={other} \u{2014} only ES256, ES384, ES512 and RS256 are supported")),
    };
    let jwks: Value = if let Some(path) = args.jwks_file.as_deref() {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .ok_or("decode-token: the --jwks-file path is missing, unreadable or not JSON")?
    } else {
        let response = crate::bridge::api::client()
            .get(jwks_url)
            .timeout(std::time::Duration::from_secs(30))
            .send()
            .await
            .map_err(|error| format!("decode-token: failed to fetch JWKS from {jwks_url}: {error}"))?;
        if !response.status().is_success() {
            let status = response.status();
            return Err(format!(
                "decode-token: JWKS fetch returned {} {} for {jwks_url}",
                status.as_u16(),
                status.canonical_reason().unwrap_or("")
            ));
        }
        response.json().await.unwrap_or(Value::Null)
    };
    let key = jwks.get("keys").and_then(Value::as_array).and_then(|keys| keys.iter().find(|k| k.get("kid").and_then(Value::as_str) == Some(kid)));
    let Some(key) = key else {
        if args.jwks_file.is_some() {
            return Err("decode-token: --jwks-file has no key with the token's kid; the copy may be out of date".into());
        }
        return Err(format!("decode-token: no JWKS key with kid={kid} at {jwks_url} \u{2014} token may be signed by a different environment (try --api-url)."));
    };
    let key_kty = key.get("kty").and_then(Value::as_str).unwrap_or("undefined");
    if key_kty != kty {
        return Err(format!("decode-token: JWKS key kid={kid} has kty={key_kty} but alg={alg} needs kty={kty}"));
    }
    if let Some(crv) = crv {
        if key.get("crv").and_then(Value::as_str) != Some(crv) {
            return Err("decode-token: the token's alg does not match the curve of its JWKS key".into());
        }
    }
    if kty == "AKP" {
        return Err("decode-token: ML-DSA-65 signatures are not verifiable in this build".into());
    }
    let signed = format!("{}.{}", parts.header, parts.payload);
    let signature = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(parts.signature.trim_end_matches('=')).unwrap_or_default();
    if !verify_signature(alg, key, signed.as_bytes(), &signature)? {
        return Err("decode-token: signature verification FAILED".into());
    }
    if args.check_expiry {
        check_expiry(payload, chrono::Utc::now().timestamp())?;
    }
    Ok(kid.to_string())
}

fn read_stdin() -> Result<String, String> {
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        return Ok(String::new());
    }
    let mut buffer = Vec::new();
    let mut handle = stdin.lock().take(STDIN_LIMIT as u64 + 1);
    let _ = handle.read_to_end(&mut buffer);
    if buffer.len() > STDIN_LIMIT {
        return Err(format!(
            "decode-token: stdin exceeds {} KiB; session-ingress JWTs are ~1 KB. Pass the token as an argument or set $CLAUDE_CODE_SESSION_ACCESS_TOKEN.",
            STDIN_LIMIT / 1024
        ));
    }
    Ok(String::from_utf8_lossy(&buffer).into_owned())
}

fn token_from(args: &Args) -> Result<String, String> {
    if let Some(token) = args.token.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
        return Ok(token.to_string());
    }
    if let Some(token) = crate::runtime_env::var("CLAUDE_CODE_SESSION_ACCESS_TOKEN").ok().map(|t| t.trim().to_string()).filter(|t| !t.is_empty()) {
        return Ok(token);
    }
    let piped = read_stdin()?.trim().to_string();
    if piped.is_empty() {
        return Err("decode-token: no token supplied. Pass it as an argument, pipe it on stdin, or set $CLAUDE_CODE_SESSION_ACCESS_TOKEN.".into());
    }
    Ok(piped)
}

fn pretty(value: &Map<String, Value>) -> String {
    serde_json::to_string_pretty(value).unwrap_or_default()
}

pub async fn run(args: &[String]) -> i32 {
    let parsed = match parse(args) {
        Ok(parsed) => parsed,
        Err(message) => {
            eprintln!("{message}");
            return 1;
        }
    };
    if parsed.help {
        print!("{HELP}");
        return 0;
    }
    let outcome: Result<String, String> = async {
        let identity = parsed.identity.is_some();
        let token = if identity {
            parsed.token.as_deref().map(str::trim).filter(|t| !t.is_empty()).map(str::to_string).or_else(|| crate::runtime_env::var("CLAUDE_CODE_SESSION_IDENTITY_TOKEN").ok().filter(|t| !t.is_empty()))
        } else {
            Some(token_from(&parsed)?)
        };
        let token = token.ok_or("decode-token: no session identity token supplied. Pass it as an argument or set $CLAUDE_CODE_SESSION_IDENTITY_TOKEN.")?;
        let (_, segments) = split(&token)?;
        let parts = Parts { header: &segments[0], payload: &segments[1], signature: &segments[2] };
        let header = decode_segment(parts.header, "header")?;
        let payload = decode_segment(parts.payload, "payload")?;
        if parsed.verify {
            let base = parsed
                .api_url
                .clone()
                .or_else(|| crate::runtime_env::var("ANTHROPIC_BASE_URL").ok().filter(|v| !v.is_empty()))
                .unwrap_or_else(|| "https://api.anthropic.com".to_string());
            let file = if identity { "session-identity-jwks.json" } else { "jwks.json" };
            let url = format!("{}/v1/code/.well-known/{file}", base.trim_end_matches('/'));
            let kid = verify(&parts, &header, &payload, &url, &parsed).await?;
            let marker = if identity { "sig+typ+iss+role+aud" } else { "sig" };
            let detail = if parsed.check_expiry { format!("{marker}+exp") } else { format!("{marker} only, exp SKIPPED") };
            eprintln!("verified (kid={kid}, {detail})");
        }
        Ok(pretty(if parsed.header { &header } else { &payload }))
    }
    .await;
    match outcome {
        Ok(text) => {
            println!("{text}");
            let _ = std::io::stdout().flush();
            0
        }
        Err(message) => {
            eprintln!("{message}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token(payload: &str) -> String {
        let enc = |text: &str| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(text);
        format!("{}.{}.{}", enc(r#"{"alg":"ES256","kid":"k"}"#), enc(payload), "c2ln")
    }

    #[test]
    fn a_prefixed_token_is_split_in_three() {
        let (_, parts) = split(&format!("sk-ant-cc-{}", token("{}"))).unwrap();
        assert_eq!(parts.len(), 3);
        assert_eq!(split("abc").unwrap_err(), "decode-token: not a JWT \u{2014} expected 3 dot-separated base64url segments (after stripping any sk-ant- prefix), got 1");
    }

    #[test]
    fn expiry_has_a_minute_of_leeway() {
        let payload: Map<String, Value> = serde_json::from_str(r#"{"exp":1000}"#).unwrap();
        assert!(check_expiry(&payload, 1060).is_ok());
        assert!(check_expiry(&payload, 1061).unwrap_err().contains("EXPIRED at 1970-01-01T00:16:40.000Z (61s ago)"));
    }

    #[test]
    fn flags_are_checked() {
        let words = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(parse(&words(&["--bogus"])).is_err());
        assert!(parse(&words(&["--no-verify", "--jwks-file", "x"])).is_err());
        assert!(parse(&words(&["a", "b"])).is_err());
    }
}
