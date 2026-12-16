use std::sync::Mutex;
use std::time::Duration;

use base64::Engine;
use serde_json::{Map, Value};

use super::js::Js;
use super::upstream::{checked, fetch_error};

fn b64url() -> base64::engine::GeneralPurpose {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
}

#[derive(Debug, Clone, Default)]
pub struct Failure {
    pub message: String,
    pub error: Option<String>,
    pub rp: bool,
    pub response: bool,
    pub code: Option<String>,
}

impl Failure {
    fn rp(message: impl Into<String>) -> Self {
        Failure { message: message.into(), rp: true, ..Default::default() }
    }

    fn network(message: String) -> Self {
        Failure { message, code: Some("ECONNREFUSED".into()), ..Default::default() }
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

#[derive(Debug, Clone, Default)]
pub struct TokenSet {
    pub access_token: Option<String>,
    pub refresh_token: Option<String>,
    pub id_token: Option<String>,
    pub claims: Option<Map<String, Value>>,
}

pub struct Idp {
    pub metadata: Map<String, Value>,
    client_id: String,
    client_secret: Option<String>,
    auth_method: String,
    id_alg: String,
    additional_parties: Vec<String>,
    tolerance: i64,
    jwks: Mutex<Option<Vec<Value>>>,
    client: reqwest::Client,
    allow_loopback: bool,
}

fn meta_str<'a>(metadata: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    metadata.get(key).and_then(Value::as_str)
}

impl Idp {
    pub fn issuer(&self) -> &str {
        meta_str(&self.metadata, "issuer").unwrap_or("")
    }

    pub fn token_endpoint(&self) -> Option<&str> {
        meta_str(&self.metadata, "token_endpoint")
    }

    async fn get_json(&self, url: &str, bearer: Option<&str>) -> Result<Value, Failure> {
        let mut request = self.client.get(url).header("accept", "application/json").timeout(Duration::from_millis(3500));
        if let Some(token) = bearer {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let response = checked(&self.client, request, url, self.allow_loopback).await.map_err(Failure::network)?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        if !status.is_success() {
            if let Ok(Value::Object(body)) = serde_json::from_str::<Value>(&text) {
                if let Some(error) = body.get("error").and_then(Value::as_str) {
                    return Err(op_error(error, body.get("error_description").and_then(Value::as_str)));
                }
            }
            return Err(Failure { message: format!("expected 200 OK, got: {} {}", status.as_u16(), status.canonical_reason().unwrap_or("")), response: true, ..Default::default() });
        }
        serde_json::from_str(&text).map_err(|_| Failure { message: "failed to parse JSON response".into(), rp: true, response: true, ..Default::default() })
    }

    pub fn authorization_url(&self, params: &[(String, String)]) -> String {
        let endpoint = meta_str(&self.metadata, "authorization_endpoint").unwrap_or("");
        let mut pairs: Vec<(String, String)> = vec![
            ("client_id".into(), self.client_id.clone()),
            ("scope".into(), "openid".into()),
            ("response_type".into(), "code".into()),
        ];
        for (key, value) in params {
            match pairs.iter_mut().find(|(existing, _)| existing == key) {
                Some(entry) => entry.1 = value.clone(),
                None => pairs.push((key.clone(), value.clone())),
            }
        }
        let mut url = reqwest::Url::parse(endpoint).unwrap_or_else(|_| reqwest::Url::parse("https://invalid.invalid/").expect("static URL"));
        {
            let existing: Vec<(String, String)> = url.query_pairs().map(|(key, value)| (key.into_owned(), value.into_owned())).filter(|(key, _)| !pairs.iter().any(|(own, _)| own == key)).collect();
            let mut query = url.query_pairs_mut();
            query.clear();
            for (key, value) in existing.iter().chain(pairs.iter()) {
                query.append_pair(key, value);
            }
        }
        url.to_string()
    }

    async fn token(&self, form: Vec<(String, String)>, nonce: Option<&str>) -> Result<TokenSet, Failure> {
        let endpoint = self.token_endpoint().ok_or_else(|| Failure::rp("token_endpoint must be configured on the issuer"))?.to_string();
        let mut body = form;
        let mut request = self.client.post(&endpoint).header("accept", "application/json").timeout(Duration::from_millis(3500));
        match self.auth_method.as_str() {
            "client_secret_basic" => {
                let encode = |text: &str| url_form_encode(text);
                let credentials = format!("{}:{}", encode(&self.client_id), encode(self.client_secret.as_deref().unwrap_or("")));
                request = request.header("authorization", format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(credentials)));
            }
            "client_secret_post" => {
                body.push(("client_id".into(), self.client_id.clone()));
                body.push(("client_secret".into(), self.client_secret.clone().unwrap_or_default()));
            }
            _ => body.push(("client_id".into(), self.client_id.clone())),
        }
        let request = request.form(&body);
        let response = checked(&self.client, request, &endpoint, self.allow_loopback).await.map_err(Failure::network)?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        let parsed: Option<Value> = serde_json::from_str(&text).ok();
        if let Some(Value::Object(object)) = &parsed {
            if let Some(error) = object.get("error").and_then(Value::as_str) {
                return Err(op_error(error, object.get("error_description").and_then(Value::as_str)));
            }
        }
        if !status.is_success() {
            return Err(Failure { message: format!("expected 200 OK, got: {} {}", status.as_u16(), status.canonical_reason().unwrap_or("")), response: true, ..Default::default() });
        }
        let Some(Value::Object(object)) = parsed else {
            return Err(Failure { message: "failed to parse JSON response".into(), rp: true, response: true, ..Default::default() });
        };
        let text_of = |key: &str| object.get(key).and_then(Value::as_str).map(str::to_string);
        let mut tokens = TokenSet { access_token: text_of("access_token"), refresh_token: text_of("refresh_token"), id_token: text_of("id_token"), claims: None };
        if let Some(id_token) = tokens.id_token.clone() {
            tokens.claims = Some(self.validate(&id_token, nonce).await?);
        }
        Ok(tokens)
    }

    pub async fn callback(&self, redirect_uri: &str, code: &str, iss: Option<&str>, code_verifier: Option<&str>, nonce: &str, extra: Vec<(String, String)>) -> Result<TokenSet, Failure> {
        if let Some(iss) = iss {
            if iss != self.issuer() {
                return Err(Failure::rp(format!("iss mismatch, expected {}, got: {iss}", self.issuer())));
            }
        } else if self.metadata.get("authorization_response_iss_parameter_supported") == Some(&Value::Bool(true)) {
            return Err(Failure::rp("iss missing from the response"));
        }
        let mut form = extra;
        form.extend([("grant_type".to_string(), "authorization_code".to_string()), ("code".into(), code.into()), ("redirect_uri".into(), redirect_uri.into())]);
        if let Some(verifier) = code_verifier {
            form.push(("code_verifier".into(), verifier.into()));
        }
        let tokens = self.token(form, Some(nonce)).await?;
        if tokens.id_token.is_none() {
            return Err(Failure::rp("id_token not present in TokenSet"));
        }
        Ok(tokens)
    }

    pub async fn refresh(&self, refresh_token: &str, extra: Vec<(String, String)>) -> Result<TokenSet, Failure> {
        let mut form = extra;
        form.extend([("grant_type".to_string(), "refresh_token".to_string()), ("refresh_token".into(), refresh_token.into())]);
        self.token(form, None).await
    }

    pub async fn userinfo(&self, access_token: &str) -> Result<Map<String, Value>, Failure> {
        let endpoint = meta_str(&self.metadata, "userinfo_endpoint").ok_or_else(|| Failure::rp("userinfo_endpoint must be configured on the issuer"))?.to_string();
        match self.get_json(&endpoint, Some(access_token)).await? {
            Value::Object(map) => Ok(map),
            _ => Err(Failure::rp("expected userinfo to be a JSON object")),
        }
    }

    async fn keys(&self, refresh: bool) -> Result<Vec<Value>, Failure> {
        if !refresh {
            if let Some(keys) = self.jwks.lock().unwrap().clone() {
                return Ok(keys);
            }
        }
        let uri = meta_str(&self.metadata, "jwks_uri").ok_or_else(|| Failure::rp("jwks_uri must be configured on the issuer"))?.to_string();
        let set = self.get_json(&uri, None).await?;
        let keys = set.get("keys").and_then(Value::as_array).cloned().ok_or_else(|| Failure::rp("jwks_uri must return a JWK Set"))?;
        *self.jwks.lock().unwrap() = Some(keys.clone());
        Ok(keys)
    }

    async fn validate(&self, token: &str, nonce: Option<&str>) -> Result<Map<String, Value>, Failure> {
        let parts: Vec<&str> = token.split('.').collect();
        let [header_text, payload_text, signature_text] = parts.as_slice() else { return Err(Failure::rp("failed to decode JWT (JWTMalformed: JWTs must have three components)")) };
        let decode = |text: &str| b64url().decode(text).ok().and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
        let header = decode(header_text).ok_or_else(|| Failure::rp("failed to decode JWT (Error: JWT header is not valid JSON)"))?;
        let Some(Value::Object(payload)) = decode(payload_text) else { return Err(Failure::rp("failed to decode JWT (Error: JWT payload is not valid JSON)")) };
        let alg = header.get("alg").and_then(Value::as_str).unwrap_or("");
        if alg != self.id_alg {
            return Err(Failure::rp(format!("unexpected JWT alg received, expected {}, got: {alg}", self.id_alg)));
        }
        let now = chrono::Utc::now().timestamp();
        let number = |key: &str| payload.get(key).and_then(Value::as_f64);
        for key in ["iss", "iat", "aud", "exp", "sub"] {
            if !payload.contains_key(key) {
                return Err(Failure::rp(format!("missing required JWT property {key}")));
            }
        }
        if payload.get("iss").and_then(Value::as_str) != Some(self.issuer()) {
            return Err(Failure::rp(format!("unexpected iss value, expected {}, got: {}", self.issuer(), payload.get("iss").and_then(Value::as_str).unwrap_or(""))));
        }
        let iat = number("iat").ok_or_else(|| Failure::rp("JWT iat claim must be a JSON numeric value"))?;
        let exp = number("exp").ok_or_else(|| Failure::rp("JWT exp claim must be a JSON numeric value"))?;
        if exp as i64 <= now - self.tolerance {
            return Err(Failure::rp(format!("JWT expired, now {now}, exp {}", exp as i64)));
        }
        if iat as i64 > now + self.tolerance {
            return Err(Failure::rp(format!("JWT issued in the future, now {now}, iat {}", iat as i64)));
        }
        if let Some(nbf) = number("nbf") {
            if nbf as i64 > now + self.tolerance {
                return Err(Failure::rp(format!("JWT not active yet, now {now}, nbf {}", nbf as i64)));
            }
        }
        let audiences: Vec<String> = match payload.get("aud") {
            Some(Value::String(aud)) => vec![aud.clone()],
            Some(Value::Array(list)) => list.iter().filter_map(|aud| aud.as_str().map(str::to_string)).collect(),
            _ => Vec::new(),
        };
        if !audiences.contains(&self.client_id) {
            return Err(Failure::rp(format!("aud mismatch, expected {}, got: {}", self.client_id, audiences.join(","))));
        }
        if audiences.len() > 1 {
            let azp = payload.get("azp").and_then(Value::as_str);
            match azp {
                None => return Err(Failure::rp("missing required JWT property azp")),
                Some(azp) if azp != self.client_id && !self.additional_parties.iter().any(|party| party == azp) => {
                    return Err(Failure::rp(format!("azp mismatch, got: {azp}")));
                }
                _ => {}
            }
        }
        if let Some(nonce) = nonce {
            let got = payload.get("nonce").and_then(Value::as_str);
            if got != Some(nonce) {
                return Err(Failure::rp(format!("nonce mismatch, expected {nonce}, got: {}", got.unwrap_or("undefined"))));
            }
        }
        let signature = b64url().decode(signature_text).map_err(|_| Failure::rp("failed to validate JWT signature"))?;
        let message = format!("{header_text}.{payload_text}");
        let kid = header.get("kid").and_then(Value::as_str);
        for refresh in [false, true] {
            let keys = self.keys(refresh).await?;
            let candidates: Vec<&Value> = keys.iter().filter(|key| kid.is_none_or(|kid| key.get("kid").and_then(Value::as_str) == Some(kid))).filter(|key| key_fits(key, alg)).collect();
            if candidates.iter().any(|key| verify(key, alg, message.as_bytes(), &signature)) {
                return Ok(payload);
            }
            if !candidates.is_empty() {
                return Err(Failure::rp("failed to validate JWT signature"));
            }
        }
        Err(Failure::rp(format!("no valid key found in issuer's jwks_uri for key parameters {}", serde_json::json!({"kid": kid, "alg": alg}))))
    }
}

fn url_form_encode(text: &str) -> String {
    text.bytes()
        .map(|byte| if byte.is_ascii_alphanumeric() || b"-_.*".contains(&byte) { (byte as char).to_string() } else if byte == b' ' { "+".into() } else { format!("%{byte:02X}") })
        .collect()
}

fn op_error(error: &str, description: Option<&str>) -> Failure {
    Failure {
        message: match description {
            Some(description) => format!("{error} ({description})"),
            None => error.to_string(),
        },
        error: Some(error.to_string()),
        response: true,
        ..Default::default()
    }
}

fn key_fits(key: &Value, alg: &str) -> bool {
    let kty = key.get("kty").and_then(Value::as_str).unwrap_or("");
    let usable = key.get("use").and_then(Value::as_str).is_none_or(|usage| usage == "sig");
    let named = key.get("alg").and_then(Value::as_str).is_none_or(|named| named == alg);
    usable && named && if alg.starts_with("ES") { kty == "EC" } else { kty == "RSA" }
}

fn verify(key: &Value, alg: &str, message: &[u8], signature: &[u8]) -> bool {
    let field = |name: &str| key.get(name).and_then(Value::as_str).and_then(|text| b64url().decode(text).ok());
    match alg {
        "RS256" | "RS384" | "RS512" | "PS256" | "PS384" | "PS512" => {
            let (Some(n), Some(e)) = (field("n"), field("e")) else { return false };
            let params: &ring::signature::RsaParameters = match alg {
                "RS256" => &ring::signature::RSA_PKCS1_2048_8192_SHA256,
                "RS384" => &ring::signature::RSA_PKCS1_2048_8192_SHA384,
                "RS512" => &ring::signature::RSA_PKCS1_2048_8192_SHA512,
                "PS256" => &ring::signature::RSA_PSS_2048_8192_SHA256,
                "PS384" => &ring::signature::RSA_PSS_2048_8192_SHA384,
                _ => &ring::signature::RSA_PSS_2048_8192_SHA512,
            };
            ring::signature::RsaPublicKeyComponents { n: &n, e: &e }.verify(params, message, signature).is_ok()
        }
        "ES256" | "ES384" => {
            let (Some(x), Some(y)) = (field("x"), field("y")) else { return false };
            let mut point = vec![4u8];
            point.extend(x);
            point.extend(y);
            let algorithm: &dyn ring::signature::VerificationAlgorithm = if alg == "ES256" { &ring::signature::ECDSA_P256_SHA256_FIXED } else { &ring::signature::ECDSA_P384_SHA384_FIXED };
            ring::signature::UnparsedPublicKey::new(algorithm, &point).verify(message, signature).is_ok()
        }
        _ => false,
    }
}

pub async fn discover(oidc: &Js, client: reqwest::Client, allow_loopback: bool, source_override: Option<&str>) -> Result<Idp, String> {
    let source = source_override.or_else(|| oidc.get("discovery_url").as_str()).or_else(|| oidc.get("issuer").as_str()).unwrap_or("").to_string();
    let url = if source.contains("/.well-known/") { source.clone() } else { format!("{}/.well-known/openid-configuration", source.trim_end_matches('/')) };
    let response = checked(&client, client.get(&url).header("accept", "application/json").timeout(Duration::from_millis(3500)), &url, allow_loopback).await?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("expected 200 OK, got: {} {}", status.as_u16(), status.canonical_reason().unwrap_or("")));
    }
    let metadata: Map<String, Value> = response.json().await.map_err(|error| fetch_error(&error))?;
    for key in ["jwks_uri", "token_endpoint", "userinfo_endpoint"] {
        if let Some(endpoint) = meta_str(&metadata, key) {
            if !super::net::safe_url(endpoint) && !(allow_loopback && super::net::loopback_url(endpoint)) {
                return Err(format!("OIDC discovery returned a blocked endpoint: {endpoint}"));
            }
        }
    }
    let supported: Option<Vec<String>> = metadata.get("token_endpoint_auth_methods_supported").and_then(Value::as_array).map(|list| list.iter().filter_map(|item| item.as_str().map(str::to_string)).collect());
    let auth_method = match oidc.get("token_endpoint_auth_method").as_str() {
        Some("private_key_jwt") => "none".to_string(),
        Some(method) => method.to_string(),
        None if supported.as_ref().is_some_and(|list| !list.iter().any(|method| method == "client_secret_post")) => "client_secret_basic".into(),
        None => "client_secret_post".into(),
    };
    Ok(Idp {
        metadata,
        client_id: oidc.get("client_id").key_string(),
        client_secret: oidc.get("client_secret").as_str().map(str::to_string),
        auth_method,
        id_alg: oidc.get("id_token_signed_response_alg").as_str().unwrap_or("RS256").to_string(),
        additional_parties: oidc.get("additional_authorized_parties").as_arr().map(|list| list.iter().map(Js::key_string).collect()).unwrap_or_default(),
        tolerance: oidc.get("clock_skew_seconds").as_num().unwrap_or(0.0) as i64,
        jwks: Mutex::new(None),
        client,
        allow_loopback,
    })
}

pub struct Assertion {
    client_id: String,
    key: String,
    certificate: super::pem::X509,
    audience: String,
    now: Box<dyn Fn() -> i64 + Send + Sync>,
    warned_at: Mutex<Option<i64>>,
}

const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 24 * HOUR_MS;

impl Assertion {
    pub fn new(client_id: &str, config: &Js, token_endpoint: Option<&str>, now: Box<dyn Fn() -> i64 + Send + Sync>) -> Result<Assertion, String> {
        let Some(audience) = token_endpoint else {
            return Err("oidc: the IdP discovery document has no token_endpoint, which private_key_jwt needs as the assertion audience".into());
        };
        let certificate = super::pem::x509(&config.get("certificate_pem").key_string()).ok_or("oidc.client_assertion.certificate_pem is not a certificate the gateway can read")?;
        let subject = if certificate.subject.is_empty() { "(no subject)".to_string() } else { certificate.subject.replace('\n', ", ") };
        super::check::log(
            "info",
            &format!("oidc: client authentication private_key_jwt; certificate {subject}, SHA-1 thumbprint {}, expires {}", certificate.thumbprint(), super::pem::node_time(&certificate.valid_to)),
        );
        let assertion = Assertion { client_id: client_id.to_string(), key: config.get("private_key_pem").key_string(), certificate, audience: audience.to_string(), now, warned_at: Mutex::new(None) };
        assertion.check_validity();
        Ok(assertion)
    }

    fn check_validity(&self) {
        let now = (self.now)();
        let left = self.certificate.valid_to.timestamp_millis() - now;
        let invalid = left < 0 || now < self.certificate.valid_from.timestamp_millis();
        if !invalid && left > 30 * DAY_MS {
            return;
        }
        let mut warned = self.warned_at.lock().unwrap();
        if warned.is_some_and(|at| now - at >= 0 && now - at < if invalid { HOUR_MS } else { DAY_MS }) {
            return;
        }
        *warned = Some(now);
        let (from, to) = (super::pem::node_time(&self.certificate.valid_from), super::pem::node_time(&self.certificate.valid_to));
        super::check::log(
            "warn",
            &if invalid {
                format!("oidc: the client_assertion certificate is not valid now (valid {from} to {to}); the IdP will refuse sign-ins and refreshes until it is replaced")
            } else {
                format!("oidc: the client_assertion certificate (SHA-1 thumbprint {}) expires {to}; after that the IdP will refuse sign-ins and refreshes. To rotate: add a new certificate at the IdP and keep this one, restart every replica with the new key and certificate in oidc.client_assertion, then remove this one at the IdP", self.certificate.thumbprint())
            },
        );
    }

    pub fn fields(&self) -> Result<Vec<(String, String)>, Failure> {
        self.check_validity();
        let seconds = (self.now)() / 1000;
        let sha1 = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, &self.certificate.raw);
        let sha256 = ring::digest::digest(&ring::digest::SHA256, &self.certificate.raw);
        let header = serde_json::json!({"alg": "RS256", "typ": "JWT", "x5t": b64url().encode(sha1.as_ref()), "x5t#S256": b64url().encode(sha256.as_ref())});
        let claims = serde_json::json!({"iss": self.client_id, "sub": self.client_id, "aud": self.audience, "jti": uuid::Uuid::new_v4().to_string(), "iat": seconds, "nbf": seconds, "exp": seconds + 300});
        let token = sign_rs256(&header, &claims, &self.key).map_err(|message| Failure { message, ..Default::default() })?;
        Ok(vec![("client_assertion_type".into(), "urn:ietf:params:oauth:client-assertion-type:jwt-bearer".into()), ("client_assertion".into(), token)])
    }
}

fn rsa_key(pem: &str) -> Result<ring::rsa::KeyPair, String> {
    let body: String = pem.lines().filter(|line| !line.starts_with("-----")).collect::<Vec<_>>().join("");
    let der = base64::engine::general_purpose::STANDARD.decode(body.trim()).map_err(|error| error.to_string())?;
    ring::rsa::KeyPair::from_pkcs8(&der).or_else(|_| ring::rsa::KeyPair::from_der(&der)).map_err(|error| error.to_string())
}

pub fn sign_rs256(header: &Value, claims: &Value, pem: &str) -> Result<String, String> {
    let key = rsa_key(pem)?;
    let input = format!("{}.{}", b64url().encode(header.to_string()), b64url().encode(claims.to_string()));
    let mut signature = vec![0u8; key.public().modulus_len()];
    key.sign(&ring::signature::RSA_PKCS1_SHA256, &ring::rand::SystemRandom::new(), input.as_bytes(), &mut signature).map_err(|error| error.to_string())?;
    Ok(format!("{input}.{}", b64url().encode(signature)))
}

pub fn code_challenge(verifier: &str) -> String {
    b64url().encode(super::session::sha256(verifier.as_bytes()))
}

pub fn claim<'a>(claims: &'a Map<String, Value>, name: &str) -> Option<&'a Value> {
    let Some(pointer) = name.strip_prefix('/') else { return claims.get(name) };
    let mut current: Option<&Value> = None;
    for (index, part) in pointer.split('/').enumerate() {
        let key = part.replace("~1", "/").replace("~0", "~");
        current = if index == 0 { claims.get(&key) } else { current.and_then(Value::as_object).and_then(|object| object.get(&key)) };
        current?;
    }
    current
}

pub fn jsonpath(claims: &Map<String, Value>, path: &str) -> Option<Value> {
    if !super::schema::groups_jsonpath(path) {
        return None;
    }
    static STEP: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"\.(?P<name>[A-Za-z_]\w*)|\['(?P<quoted>[^'\\\x00-\x1f]+)'\]|(?P<all>\[\*\])|\[\?@\.(?P<field>[A-Za-z_]\w*) ?== ?'(?P<value>[^'\\\x00-\x1f]*)'\]"#).expect("static regex")
    });
    let steps: Vec<regex::Captures> = STEP.captures_iter(path).collect();
    fn walk(value: Option<Value>, steps: &[regex::Captures]) -> Option<Value> {
        let (Some(value), Some(step)) = (value.clone(), steps.first()) else { return value };
        let child = |value: &Value, key: &str| value.as_object().and_then(|object| object.get(key)).cloned();
        if let Some(name) = step.name("name").or_else(|| step.name("quoted")) {
            return walk(child(&value, name.as_str()), &steps[1..]);
        }
        let field = step.name("field").map(|field| field.as_str().to_string());
        let wanted = step.name("value").map(|value| value.as_str().to_string());
        let items: Vec<Value> = match &value {
            Value::Array(items) => items.clone(),
            Value::Object(map) => map.values().cloned().collect(),
            _ => Vec::new(),
        };
        let mut out = Vec::new();
        for item in items {
            if let Some(field) = &field {
                if child(&item, field).and_then(|v| v.as_str().map(str::to_string)) != wanted {
                    continue;
                }
            }
            match walk(Some(item), &steps[1..]) {
                Some(Value::Array(list)) => out.extend(list),
                Some(other) => out.push(other),
                None => {}
            }
        }
        Some(Value::Array(out))
    }
    walk(Some(Value::Object(claims.clone())), &steps)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claims_read_by_pointer_and_jsonpath() {
        let claims: Map<String, Value> = serde_json::from_value(serde_json::json!({"a/b": {"c": 1}, "roles": [{"kind": "group", "name": "eng"}, {"kind": "app", "name": "x"}]})).unwrap();
        assert_eq!(claim(&claims, "/a~1b/c"), Some(&serde_json::json!(1)));
        assert_eq!(jsonpath(&claims, "$.roles[?@.kind == 'group'].name"), Some(serde_json::json!(["eng"])));
        assert_eq!(code_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"), "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
    }
}
