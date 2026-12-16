use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use ring::signature::{self, UnparsedPublicKey, VerificationAlgorithm};
use serde_json::{json, Map, Value};

type Doc = Map<String, Value>;

const KIND: &str = "managed-settings";
const MAX_AGE_SECONDS: f64 = 86_400.0;
const SKEW_SECONDS: f64 = 300.0;
const MAX_JWS: usize = 16_384;
const MAX_CERT: usize = 8_192;
const MAX_CHAIN: usize = 3;
const NOT_BEFORE_SKEW_MS: f64 = 300_000.0;
const MAX_SIDECAR: u64 = MAX_JWS as u64 + 256;
const EMPTY_SHA: &str = "sha256:44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a";
const HEADER_TYP: &str = "cc-signed-cache+jws";
const LOCK_LABEL: &str = "Signed cache: accepted-iat lock";

fn debug(message: &str) {
    crate::skills::debug_log_line(message);
}

fn now_ms() -> f64 {
    chrono::Utc::now().timestamp_millis() as f64
}

pub(crate) fn enforced() -> bool {
    static SETTLED: LazyLock<bool> =
        LazyLock::new(|| !cfg!(test) && crate::config::growthbook_feature("tengu_fizzy_widget") == Some(Value::Bool(true)));
    *SETTLED
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    Unsigned,
    Malformed,
    NoEmbeddedRoot,
    BadChain,
    CertExpired,
    NoMarker,
    BadSignature,
    UnsupportedVersion,
    WrongType,
    AudMismatch,
    SubMismatch,
    WsMismatch,
    ShaMismatch,
    AbsMismatch,
    FutureIat,
    Stale,
    Rollback,
    NoLifetime,
    OrgPinMismatch,
    OrgPinUnknown,
    FloorUnreadable,
}

impl Refusal {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Refusal::Unsigned => "unsigned",
            Refusal::Malformed => "malformed",
            Refusal::NoEmbeddedRoot => "no_embedded_root",
            Refusal::BadChain => "bad_chain",
            Refusal::CertExpired => "cert_expired",
            Refusal::NoMarker => "no_marker",
            Refusal::BadSignature => "bad_signature",
            Refusal::UnsupportedVersion => "unsupported_version",
            Refusal::WrongType => "wrong_type",
            Refusal::AudMismatch => "aud_mismatch",
            Refusal::SubMismatch => "sub_mismatch",
            Refusal::WsMismatch => "ws_mismatch",
            Refusal::ShaMismatch => "sha_mismatch",
            Refusal::AbsMismatch => "abs_mismatch",
            Refusal::FutureIat => "future_iat",
            Refusal::Stale => "stale",
            Refusal::Rollback => "rollback",
            Refusal::NoLifetime => "no_lifetime",
            Refusal::OrgPinMismatch => "org_pin_mismatch",
            Refusal::OrgPinUnknown => "org_pin_unknown",
            Refusal::FloorUnreadable => "floor_unreadable",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Statement {
    issued_at: f64,
    organization: String,
    states_lifetime: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Principal {
    org: Option<String>,
    account: Option<String>,
    workspace: Option<String>,
}

impl Principal {
    fn stored() -> Principal {
        let record = crate::config::global_oauth_account();
        let field = |key: &str| {
            record.as_ref().and_then(|record| record.get(key)).and_then(Value::as_str).filter(|id| !id.is_empty()).map(str::to_string)
        };
        Principal { org: field("organizationUuid"), account: field("accountUuid"), workspace: field("workspaceUuid") }
    }
}

fn pin_refusal(org: &str, pins: Option<&[String]>) -> Result<(), Refusal> {
    match pins {
        Some(pins) if !pins.iter().any(|pin| pin == org) => Err(Refusal::OrgPinMismatch),
        _ => Ok(()),
    }
}

fn judge(verification: Result<Statement, Refusal>, held: &Principal, pins: Option<&[String]>) -> Result<(), Refusal> {
    if let Some(org) = &held.org {
        pin_refusal(org, pins)?;
    }
    let statement = verification?;
    if !statement.states_lifetime {
        return Err(Refusal::NoLifetime);
    }
    if held.org.is_none() {
        pin_refusal(&statement.organization, pins)?;
    }
    Ok(())
}

pub(crate) struct Root {
    der: Vec<u8>,
    marker: &'static str,
    issuing_common_name: Option<&'static str>,
}

const PRODUCTION_ROOT_PEM: &str = "-----BEGIN CERTIFICATE-----
MIIB3TCCAYKgAwIBAgIUANUYY/tuc08yPd9Nsh7rY/zDEiwwCgYIKoZIzj0EAwIw
OjESMBAGA1UEChMJQW50aHJvcGljMSQwIgYDVQQDExtBbnRocm9waWMgQXBwcyBT
aWduaW5nIFJvb3QwHhcNMjYwOTAyMjMzNDMwWhcNNDEwODI5MjMzNDI5WjA6MRIw
EAYDVQQKEwlBbnRocm9waWMxJDAiBgNVBAMTG0FudGhyb3BpYyBBcHBzIFNpZ25p
bmcgUm9vdDBZMBMGByqGSM49AgEGCCqGSM49AwEHA0IABAsUtD9z65VTC61W8M40
B+bGEhcvb+8mLm/9aTh39H4lwLH0agHzBBqkt4dvqqGzo1J2pJN7L7UoX9nEEVbO
7rmjZjBkMA4GA1UdDwEB/wQEAwIBBjASBgNVHRMBAf8ECDAGAQH/AgEBMB0GA1Ud
DgQWBBQW+2L0kdDEOi+A6fBK5jpwNdtoCzAfBgNVHSMEGDAWgBQW+2L0kdDEOi+A
6fBK5jpwNdtoCzAKBggqhkjOPQQDAgNJADBGAiEA+vhhLCvaUT2ccO0ND0YZaUy0
e+zhUoJOBhE9hXPs+SkCIQCHdbMcFo/ZQEq/rVnaS8qv/BZvRfYoEm318TY0WBU4
XA==
-----END CERTIFICATE-----";

fn production_roots() -> &'static [Root] {
    static ROOTS: LazyLock<Vec<Root>> = LazyLock::new(|| {
        let body: String = PRODUCTION_ROOT_PEM.lines().filter(|line| !line.starts_with("-----")).collect();
        vec![Root {
            der: node_base64(&body, false),
            marker: "urn:anthropic:claude-code:signed-cache:production",
            issuing_common_name: Some("Claude Code Signed Cache Issuing CA"),
        }]
    });
    &ROOTS
}

struct Request<'a> {
    org: Option<&'a str>,
    account: Option<&'a str>,
    workspace: Option<&'a str>,
    refuse_unanchored: bool,
    body_sha: &'a str,
    floor: Option<f64>,
    now_ms: f64,
    roots: &'a [Root],
}

fn node_base64(text: &str, url: bool) -> Vec<u8> {
    use base64::engine::{general_purpose::GeneralPurposeConfig, DecodePaddingMode, GeneralPurpose};
    use base64::Engine;
    let config = GeneralPurposeConfig::new().with_decode_allow_trailing_bits(true).with_decode_padding_mode(DecodePaddingMode::RequireNone);
    let alphabet = if url { &base64::alphabet::URL_SAFE } else { &base64::alphabet::STANDARD };
    let mut text = text.trim_end_matches('=');
    if text.len() % 4 == 1 {
        text = &text[..text.len() - 1];
    }
    GeneralPurpose::new(alphabet, config).decode(text).unwrap_or_default()
}

fn segment_json(segment: &str) -> Option<Value> {
    serde_json::from_str(&String::from_utf8_lossy(&node_base64(segment, true))).ok()
}

fn header_chain(header: &Value) -> Option<Vec<String>> {
    let header = header.as_object()?;
    let ours = header.get("alg")? == "ES256" && header.get("typ")? == HEADER_TYP && header.get("kid")?.is_string();
    let x5c = header.get("x5c")?.as_array()?;
    if !ours || x5c.is_empty() || x5c.len() > MAX_CHAIN {
        return None;
    }
    let base64 = |cert: &str| {
        let body = cert.trim_end_matches('=');
        !body.is_empty() && cert.len() - body.len() <= 2 && body.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
    };
    x5c.iter().map(|cert| cert.as_str().filter(|cert| base64(cert)).map(str::to_string)).collect()
}

fn safe_integer(value: &Value) -> Option<f64> {
    value.as_f64().filter(|n| n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_991.0)
}

struct Claims {
    typ: String,
    aud: String,
    iat: f64,
    sha: String,
    sub: Option<String>,
    ws: Option<String>,
    exp: Option<f64>,
    abs: bool,
    doc: bool,
}

impl Claims {
    fn parse(value: &Value) -> Option<Claims> {
        let claims = value.as_object()?;
        let text = |key: &str| claims.get(key)?.as_str().map(str::to_string);
        let optional_text = |key: &str| match claims.get(key) {
            None => Some(None),
            Some(Value::String(text)) => Some(Some(text.clone())),
            Some(_) => None,
        };
        if claims.get("v")?.as_f64()? != 1.0 {
            return None;
        }
        let exp = match claims.get("exp") {
            None => None,
            Some(exp) => Some(safe_integer(exp)?),
        };
        let abs = match claims.get("abs") {
            None => false,
            Some(Value::Bool(true)) => true,
            Some(_) => return None,
        };
        optional_text("plan")?;
        Some(Claims {
            typ: text("typ")?,
            aud: text("aud")?,
            iat: claims.get("iat")?.as_f64()?,
            sha: text("sha")?,
            sub: optional_text("sub")?,
            ws: optional_text("ws")?,
            exp,
            abs,
            doc: optional_text("doc")?.is_some(),
        })
    }
}

fn future_version(value: &Value) -> bool {
    value.as_object().and_then(|claims| claims.get("v")).and_then(safe_integer).is_some_and(|v| v >= 2.0)
}

fn verify(jws: Option<&str>, request: &Request) -> Result<Statement, Refusal> {
    let Some(jws) = jws.filter(|jws| !jws.is_empty()) else {
        return Err(Refusal::Unsigned);
    };
    check(jws, request).unwrap_or(Err(Refusal::Malformed))
}

fn check(jws: &str, request: &Request) -> Der<Result<Statement, Refusal>> {
    use Refusal::{
        AbsMismatch, AudMismatch, BadChain, BadSignature, CertExpired, FutureIat, NoEmbeddedRoot, NoMarker, Rollback, ShaMismatch,
        Stale, SubMismatch, UnsupportedVersion, WrongType, WsMismatch,
    };
    if jws.len() > MAX_JWS {
        return Ok(Err(Refusal::Malformed));
    }
    let segments: Vec<&str> = jws.split('.').collect();
    let [header, payload, signature] = segments[..] else {
        return Ok(Err(Refusal::Malformed));
    };
    let url_safe = |segment: &str| !segment.is_empty() && segment.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if ![header, payload, signature].into_iter().all(url_safe) {
        return Ok(Err(Refusal::Malformed));
    }
    let chain = segment_json(header).as_ref().and_then(header_chain);
    let claims_value = segment_json(payload);
    let claims = claims_value.as_ref().and_then(Claims::parse);
    let Some(chain) = chain else {
        return Ok(Err(Refusal::Malformed));
    };
    if claims.is_none() && !claims_value.as_ref().is_some_and(future_version) {
        return Ok(Err(Refusal::Malformed));
    }
    if claims.as_ref().is_some_and(|claims| claims.abs && claims.exp.is_none()) {
        return Ok(Err(Refusal::Malformed));
    }
    let ders: Vec<Vec<u8>> = chain.iter().map(|cert| node_base64(cert, false)).collect();
    if ders.iter().any(|der| der.len() > MAX_CERT) {
        return Ok(Err(Refusal::Malformed));
    }
    let leaf = Cert::parse(&ders[0])?;
    if request.roots.is_empty() {
        return Ok(Err(NoEmbeddedRoot));
    }
    let mut certs = vec![leaf];
    for der in &ders[1..] {
        certs.push(Cert::parse(der)?);
    }
    if certs.windows(2).any(|pair| !pair[0].issued_by_ca(&pair[1])) {
        return Ok(Err(BadChain));
    }
    let last = &certs[certs.len() - 1];
    let mut anchor = None;
    for root in request.roots {
        let cert = Cert::parse(&root.der)?;
        if last.issued_by_ca(&cert) {
            anchor = Some((root, cert));
            break;
        }
    }
    let Some((root, root_cert)) = anchor else {
        return Ok(Err(BadChain));
    };
    for (depth, cert) in certs.iter().enumerate().skip(1) {
        if path_len(cert.der)?.is_some_and(|limit| depth - 1 > limit as usize) {
            return Ok(Err(BadChain));
        }
    }
    if path_len(root_cert.der)?.is_some_and(|limit| certs.len() - 1 > limit as usize) {
        return Ok(Err(BadChain));
    }
    let leaf = &certs[0];
    if leaf.is_ca() {
        return Ok(Err(BadChain));
    }
    if let Some(name) = root.issuing_common_name {
        if certs.len() != 2 || certs[1].subject.common_name() != Some(name) {
            return Ok(Err(BadChain));
        }
    }
    let at = claims.as_ref().map_or(request.now_ms, |claims| claims.iat * 1000.0);
    if !certs.iter().chain([&root_cert]).all(|cert| cert.valid_at(at)) {
        return Ok(Err(CertExpired));
    }
    if !leaf.ext.uris.iter().any(|uri| *uri == root.marker.as_bytes()) {
        return Ok(Err(NoMarker));
    }
    let Key::P256(point) = leaf.key else {
        return Ok(Err(BadSignature));
    };
    let signed = format!("{header}.{payload}");
    if UnparsedPublicKey::new(&signature::ECDSA_P256_SHA256_FIXED, point).verify(signed.as_bytes(), &node_base64(signature, true)).is_err() {
        return Ok(Err(BadSignature));
    }
    let Some(claims) = claims else {
        return Ok(Err(UnsupportedVersion));
    };
    if claims.typ != KIND {
        return Ok(Err(WrongType));
    }
    let refuse = request.refuse_unanchored;
    if (request.org.is_some() || refuse) && Some(claims.aud.as_str()) != request.org {
        return Ok(Err(AudMismatch));
    }
    if (request.account.is_some() || refuse) && claims.sub.as_deref() != request.account {
        return Ok(Err(SubMismatch));
    }
    if request.workspace.is_some() && claims.ws.as_deref() != request.workspace {
        return Ok(Err(WsMismatch));
    }
    if claims.sha != request.body_sha {
        return Ok(Err(ShaMismatch));
    }
    let absence = claims.abs;
    if (absence || claims.exp.is_some()) && (absence != (claims.sha == EMPTY_SHA) || absence && claims.doc) {
        return Ok(Err(AbsMismatch));
    }
    let age = (request.now_ms / 1000.0).floor() - claims.iat;
    if age < -SKEW_SECONDS {
        return Ok(Err(FutureIat));
    }
    let lifetime = MAX_AGE_SECONDS.min(claims.exp.unwrap_or(f64::INFINITY) - claims.iat);
    if lifetime <= 0.0 || age > lifetime {
        return Ok(Err(Stale));
    }
    if request.floor.is_some_and(|floor| claims.iat < floor) {
        return Ok(Err(Rollback));
    }
    Ok(Ok(Statement { issued_at: claims.iat, organization: claims.aud, states_lifetime: claims.exp.is_some() }))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Malformed;

type Der<T> = Result<T, Malformed>;

#[derive(Clone, Copy, Debug)]
struct Tlv {
    tag: u8,
    at: usize,
    start: usize,
    end: usize,
}

fn element(der: &[u8], at: usize, limit: usize) -> Der<Tlv> {
    if at + 2 > limit {
        return Err(Malformed);
    }
    let tag = der[at];
    if tag & 31 == 31 {
        return Err(Malformed);
    }
    let first = der[at + 1];
    let mut start = at + 2;
    let length = if first < 128 {
        first as usize
    } else {
        let count = (first & 127) as usize;
        if count == 0 || count > 3 || start + count > limit {
            return Err(Malformed);
        }
        let length = der[start..start + count].iter().fold(0usize, |length, &byte| length * 256 + byte as usize);
        if length < 128 || count > 1 && der[start] == 0 {
            return Err(Malformed);
        }
        start += count;
        length
    };
    let end = start + length;
    if end > limit {
        return Err(Malformed);
    }
    Ok(Tlv { tag, at, start, end })
}

fn children(der: &[u8], parent: Tlv) -> Der<Vec<Tlv>> {
    let mut out = Vec::new();
    let mut at = parent.start;
    while at < parent.end {
        let child = element(der, at, parent.end)?;
        at = child.end;
        out.push(child);
    }
    Ok(out)
}

fn expect(tlv: Tlv, tag: u8) -> Der<Tlv> {
    if tlv.tag == tag {
        Ok(tlv)
    } else {
        Err(Malformed)
    }
}

fn content(der: &[u8], tlv: Tlv) -> &[u8] {
    &der[tlv.start..tlv.end]
}

fn whole(der: &[u8], tlv: Tlv) -> &[u8] {
    &der[tlv.at..tlv.end]
}

const OID_BASIC_CONSTRAINTS: &[u8] = &[0x55, 0x1D, 0x13];
const OID_KEY_USAGE: &[u8] = &[0x55, 0x1D, 0x0F];
const OID_SUBJECT_KEY_ID: &[u8] = &[0x55, 0x1D, 0x0E];
const OID_AUTHORITY_KEY_ID: &[u8] = &[0x55, 0x1D, 0x23];
const OID_SUBJECT_ALT_NAME: &[u8] = &[0x55, 0x1D, 0x11];
const OID_COMMON_NAME: &[u8] = &[0x55, 0x04, 0x03];
const OID_EC_KEY: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x02, 0x01];
const OID_P256: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x03, 0x01, 0x07];
const OID_P384: &[u8] = &[0x2B, 0x81, 0x04, 0x00, 0x22];
const OID_RSA_KEY: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x01, 0x01];
const OID_ED25519: &[u8] = &[0x2B, 0x65, 0x70];
const OID_ECDSA_SHA256: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x04, 0x03, 0x02];
const OID_ECDSA_SHA384: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x04, 0x03, 0x03];
const OID_RSA_SHA256: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x01, 0x0B];
const OID_RSA_SHA384: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x01, 0x0C];
const OID_RSA_SHA512: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x01, 0x0D];
const KEY_CERT_SIGN: u16 = 0x0004;

fn path_len(der: &[u8]) -> Der<Option<u32>> {
    let cert = expect(element(der, 0, der.len())?, 0x30)?;
    if cert.end != der.len() {
        return Err(Malformed);
    }
    let tbs = expect(element(der, cert.start, cert.end)?, 0x30)?;
    let Some(wrapper) = children(der, tbs)?.into_iter().find(|tlv| tlv.tag == 0xA3) else {
        return Ok(None);
    };
    let [extensions] = children(der, wrapper)?[..] else {
        return Err(Malformed);
    };
    let extensions = expect(extensions, 0x30)?;
    let mut limit = None;
    let mut seen = false;
    for extension in children(der, extensions)? {
        let parts = children(der, expect(extension, 0x30)?)?;
        if parts.len() < 2 || parts.len() > 3 {
            return Err(Malformed);
        }
        if content(der, expect(parts[0], 0x06)?) != OID_BASIC_CONSTRAINTS {
            continue;
        }
        if seen {
            return Err(Malformed);
        }
        seen = true;
        if parts.len() == 3 {
            expect(parts[1], 0x01)?;
        }
        let value = expect(parts[parts.len() - 1], 0x04)?;
        let constraints = expect(element(der, value.start, value.end)?, 0x30)?;
        if constraints.end != value.end {
            return Err(Malformed);
        }
        let members = children(der, constraints)?;
        let rest = if members.first().is_some_and(|member| member.tag == 0x01) { &members[1..] } else { &members[..] };
        if rest.len() > 1 {
            return Err(Malformed);
        }
        if let Some(&integer) = rest.first() {
            limit = Some(path_len_integer(content(der, expect(integer, 0x02)?))?);
        }
    }
    Ok(limit)
}

fn path_len_integer(bytes: &[u8]) -> Der<u32> {
    let Some(&first) = bytes.first() else {
        return Err(Malformed);
    };
    if first & 128 != 0 || bytes.len() > 1 && first == 0 && bytes[1] & 128 == 0 {
        return Err(Malformed);
    }
    if (if first == 0 { bytes.len() - 1 } else { bytes.len() }) > 2 {
        return Err(Malformed);
    }
    Ok(bytes.iter().fold(0u32, |value, &byte| value * 256 + byte as u32))
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Key<'a> {
    P256(&'a [u8]),
    P384(&'a [u8]),
    Rsa(&'a [u8]),
    Ed25519(&'a [u8]),
    Other,
}

#[derive(Debug)]
struct Name {
    canon: Option<Vec<Vec<Vec<u8>>>>,
    common_names: Vec<Option<String>>,
}

impl Name {
    fn same(&self, other: &Name) -> bool {
        matches!((&self.canon, &other.canon), (Some(a), Some(b)) if a == b)
    }

    fn common_name(&self) -> Option<&str> {
        match &self.common_names[..] {
            [Some(name)] => Some(name.as_str()),
            _ => None,
        }
    }
}

#[derive(Debug, Default)]
struct AuthorityKeyId<'a> {
    key_id: Option<&'a [u8]>,
    issuer: Option<Name>,
    serial: Option<&'a [u8]>,
}

#[derive(Debug, Default)]
struct Extensions<'a> {
    invalid: bool,
    basic_constraints: Option<bool>,
    key_usage: Option<u16>,
    subject_key_id: Option<&'a [u8]>,
    authority_key_id: Option<AuthorityKeyId<'a>>,
    uris: Vec<&'a [u8]>,
}

struct Cert<'a> {
    der: &'a [u8],
    tbs: &'a [u8],
    tbs_algorithm: &'a [u8],
    algorithm: &'a [u8],
    signature: Option<&'a [u8]>,
    serial: &'a [u8],
    issuer: Name,
    subject: Name,
    not_before_ms: f64,
    not_after_ms: f64,
    key: Key<'a>,
    ext: Extensions<'a>,
}

impl<'a> Cert<'a> {
    fn parse(der: &'a [u8]) -> Der<Cert<'a>> {
        let outer = expect(element(der, 0, der.len())?, 0x30)?;
        if outer.end != der.len() {
            return Err(Malformed);
        }
        let [tbs, algorithm, signature] = children(der, outer)?[..] else {
            return Err(Malformed);
        };
        let tbs = expect(tbs, 0x30)?;
        let algorithm = expect(algorithm, 0x30)?;
        let signature = bit_string(content(der, expect(signature, 0x03)?))?;
        let mut fields = children(der, tbs)?.into_iter().peekable();
        let version = match fields.next_if(|tlv| tlv.tag == 0xA0) {
            Some(wrapper) => {
                let [version] = children(der, wrapper)?[..] else {
                    return Err(Malformed);
                };
                match content(der, expect(version, 0x02)?) {
                    [v @ 0..=2] => *v,
                    _ => return Err(Malformed),
                }
            }
            None => 0,
        };
        let mut next = |tag: u8| fields.next().ok_or(Malformed).and_then(|tlv| expect(tlv, tag));
        let serial = next(0x02)?;
        let tbs_algorithm = next(0x30)?;
        let issuer = name(der, next(0x30)?)?;
        let validity = next(0x30)?;
        let subject = name(der, next(0x30)?)?;
        let spki = next(0x30)?;
        let [not_before, not_after] = children(der, validity)?[..] else {
            return Err(Malformed);
        };
        let mut ext = Extensions::default();
        for tlv in fields {
            match tlv.tag {
                0x81 | 0xA1 | 0x82 | 0xA2 if version >= 1 => {}
                0xA3 if version == 2 => {
                    let [list] = children(der, tlv)?[..] else {
                        return Err(Malformed);
                    };
                    ext = extensions(der, expect(list, 0x30)?)?;
                }
                _ => return Err(Malformed),
            }
        }
        Ok(Cert {
            der,
            tbs: whole(der, tbs),
            tbs_algorithm: whole(der, tbs_algorithm),
            algorithm: whole(der, algorithm),
            signature: (signature.0 == 0).then_some(signature.1),
            serial: content(der, serial),
            issuer,
            subject,
            not_before_ms: time(der, not_before)?,
            not_after_ms: time(der, not_after)?,
            key: public_key(der, spki)?,
            ext,
        })
    }

    fn is_ca(&self) -> bool {
        !self.ext.invalid && !self.key_usage_refuses(KEY_CERT_SIGN) && self.ext.basic_constraints == Some(true)
    }

    fn key_usage_refuses(&self, usage: u16) -> bool {
        self.ext.key_usage.is_some_and(|bits| bits & usage == 0)
    }

    fn checks_issued(&self, issuer: &Cert) -> bool {
        if !issuer.subject.same(&self.issuer) || issuer.ext.invalid || self.ext.invalid {
            return false;
        }
        if let Some(akid) = &self.ext.authority_key_id {
            if akid.key_id.zip(issuer.ext.subject_key_id).is_some_and(|(want, have)| want != have) {
                return false;
            }
            if akid.serial.is_some_and(|serial| serial != issuer.serial) {
                return false;
            }
            if akid.issuer.as_ref().is_some_and(|name| !name.same(&issuer.issuer)) {
                return false;
            }
        }
        !issuer.key_usage_refuses(KEY_CERT_SIGN)
    }

    fn signed_by(&self, key: &Key) -> bool {
        if self.algorithm != self.tbs_algorithm {
            return false;
        }
        let Some(signature) = self.signature else {
            return false;
        };
        let Some(id) = algorithm_id(self.algorithm) else {
            return false;
        };
        let (oid, params) = id;
        let bare = params.is_none();
        let rsa_params = matches!(params, None | Some([0x05, 0x00]));
        let algorithm: &'static dyn VerificationAlgorithm = match (oid, *key) {
            (OID_ECDSA_SHA256, Key::P256(_)) if bare => &signature::ECDSA_P256_SHA256_ASN1,
            (OID_ECDSA_SHA384, Key::P256(_)) if bare => &signature::ECDSA_P256_SHA384_ASN1,
            (OID_ECDSA_SHA256, Key::P384(_)) if bare => &signature::ECDSA_P384_SHA256_ASN1,
            (OID_ECDSA_SHA384, Key::P384(_)) if bare => &signature::ECDSA_P384_SHA384_ASN1,
            (OID_RSA_SHA256, Key::Rsa(_)) if rsa_params => &signature::RSA_PKCS1_2048_8192_SHA256,
            (OID_RSA_SHA384, Key::Rsa(_)) if rsa_params => &signature::RSA_PKCS1_2048_8192_SHA384,
            (OID_RSA_SHA512, Key::Rsa(_)) if rsa_params => &signature::RSA_PKCS1_2048_8192_SHA512,
            (OID_ED25519, Key::Ed25519(_)) if bare => &signature::ED25519,
            _ => return false,
        };
        let (Key::P256(bytes) | Key::P384(bytes) | Key::Rsa(bytes) | Key::Ed25519(bytes)) = *key else {
            return false;
        };
        UnparsedPublicKey::new(algorithm, bytes).verify(self.tbs, signature).is_ok()
    }

    fn issued_by_ca(&self, issuer: &Cert) -> bool {
        issuer.is_ca() && self.checks_issued(issuer) && self.signed_by(&issuer.key)
    }

    fn valid_at(&self, at_ms: f64) -> bool {
        at_ms >= self.not_before_ms - NOT_BEFORE_SKEW_MS && at_ms <= self.not_after_ms
    }
}

fn bit_string(bytes: &[u8]) -> Der<(u8, &[u8])> {
    match bytes {
        [unused @ 0..=7, bits @ ..] if *unused == 0 || !bits.is_empty() => Ok((*unused, bits)),
        _ => Err(Malformed),
    }
}

fn algorithm_id(der: &[u8]) -> Option<(&[u8], Option<&[u8]>)> {
    let sequence = expect(element(der, 0, der.len()).ok()?, 0x30).ok()?;
    match children(der, sequence).ok()?[..] {
        [oid] => Some((content(der, expect(oid, 0x06).ok()?), None)),
        [oid, params] => Some((content(der, expect(oid, 0x06).ok()?), Some(whole(der, params)))),
        _ => None,
    }
}

fn public_key<'a>(der: &'a [u8], spki: Tlv) -> Der<Key<'a>> {
    let [algorithm, bits] = children(der, spki)?[..] else {
        return Err(Malformed);
    };
    let algorithm = whole(der, expect(algorithm, 0x30)?);
    let (unused, bits) = bit_string(content(der, expect(bits, 0x03)?))?;
    let (oid, params) = algorithm_id(algorithm).ok_or(Malformed)?;
    if unused != 0 {
        return Ok(Key::Other);
    }
    let curve = params.and_then(|params| element(params, 0, params.len()).ok().filter(|tlv| tlv.tag == 0x06).map(|tlv| content(params, tlv)));
    Ok(match (oid, curve) {
        (OID_EC_KEY, Some(OID_P256)) => Key::P256(bits),
        (OID_EC_KEY, Some(OID_P384)) => Key::P384(bits),
        (OID_RSA_KEY, _) => Key::Rsa(bits),
        (OID_ED25519, _) => Key::Ed25519(bits),
        _ => Key::Other,
    })
}

fn time(der: &[u8], tlv: Tlv) -> Der<f64> {
    let text = std::str::from_utf8(content(der, tlv)).ok().filter(|text| text.is_ascii()).ok_or(Malformed)?;
    let (year, rest) = match (tlv.tag, text.len()) {
        (0x17, 13) => {
            let yy: i32 = digits(&text[..2])?;
            (if yy < 50 { 2000 + yy } else { 1900 + yy }, &text[2..])
        }
        (0x18, 15) => (digits(&text[..4])?, &text[4..]),
        _ => return Err(Malformed),
    };
    let Some(rest) = rest.strip_suffix('Z') else {
        return Err(Malformed);
    };
    let field = |at: usize| digits::<u32>(&rest[at..at + 2]);
    chrono::NaiveDate::from_ymd_opt(year, field(0)?, field(2)?)
        .and_then(|date| date.and_hms_opt(field(4).ok()?, field(6).ok()?, field(8).ok()?))
        .map(|time| time.and_utc().timestamp_millis() as f64)
        .ok_or(Malformed)
}

fn digits<T: std::str::FromStr>(text: &str) -> Der<T> {
    if !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Malformed);
    }
    text.parse().map_err(|_| Malformed)
}

fn string_utf8(tag: u8, bytes: &[u8]) -> Option<String> {
    match tag {
        0x0C => String::from_utf8(bytes.to_vec()).ok(),
        0x12 | 0x13 | 0x14 | 0x16 | 0x1A => Some(bytes.iter().map(|&b| b as char).collect()),
        0x1E if bytes.len() % 2 == 0 => {
            char::decode_utf16(bytes.chunks(2).map(|pair| u16::from_be_bytes([pair[0], pair[1]]))).collect::<Result<String, _>>().ok()
        }
        0x1C if bytes.len() % 4 == 0 => {
            bytes.chunks(4).map(|quad| char::from_u32(u32::from_be_bytes([quad[0], quad[1], quad[2], quad[3]]))).collect()
        }
        _ => None,
    }
}

fn canonical(text: &str) -> Vec<u8> {
    let space = |b: u8| matches!(b, b' ' | b'\t' | b'\n' | 0x0B | 0x0C | b'\r');
    let bytes = text.as_bytes();
    let start = bytes.iter().position(|&b| !space(b)).unwrap_or(bytes.len());
    let end = bytes.iter().rposition(|&b| !space(b)).map_or(start, |last| last + 1);
    let mut out = Vec::with_capacity(end - start);
    let mut at = start;
    while at < end {
        let byte = bytes[at];
        if space(byte) {
            out.push(b' ');
            while at < end && space(bytes[at]) {
                at += 1;
            }
            continue;
        }
        out.push(byte.to_ascii_lowercase());
        at += 1;
    }
    out
}

fn name(der: &[u8], sequence: Tlv) -> Der<Name> {
    let mut canon = Some(Vec::new());
    let mut common_names = Vec::new();
    for rdn in children(der, sequence)? {
        let mut entries = Vec::new();
        for attribute in children(der, expect(rdn, 0x31)?)? {
            let [oid, value] = children(der, expect(attribute, 0x30)?)?[..] else {
                return Err(Malformed);
            };
            let oid = content(der, expect(oid, 0x06)?);
            let bytes = content(der, value);
            if oid == OID_COMMON_NAME {
                common_names.push(string_utf8(value.tag, bytes));
            }
            // `ASN1_MASK_CANON`: these string types compare canonicalized
            // as UTF8String; anything else compares as encoded.
            let (tag, text) = match value.tag {
                0x0C | 0x13 | 0x14 | 0x16 | 0x1A | 0x1C | 0x1E => match string_utf8(value.tag, bytes) {
                    Some(text) => (0x0C, canonical(&text)),
                    None => {
                        canon = None;
                        continue;
                    }
                },
                tag => (tag, bytes.to_vec()),
            };
            let mut entry = Vec::with_capacity(oid.len() + text.len() + 9);
            entry.extend((oid.len() as u32).to_be_bytes());
            entry.extend(oid);
            entry.push(tag);
            entry.extend((text.len() as u32).to_be_bytes());
            entry.extend(text);
            entries.push(entry);
        }
        entries.sort();
        if let Some(canon) = canon.as_mut() {
            canon.push(entries);
        }
    }
    Ok(Name { canon, common_names })
}

fn extensions(der: &[u8], list: Tlv) -> Der<Extensions<'_>> {
    let mut ext = Extensions::default();
    let mut seen: Vec<&[u8]> = Vec::new();
    for extension in children(der, list)? {
        let parts = children(der, expect(extension, 0x30)?)?;
        let (oid, value) = match parts[..] {
            [oid, value] => (oid, value),
            [oid, critical, value] => {
                expect(critical, 0x01)?;
                (oid, value)
            }
            _ => return Err(Malformed),
        };
        let oid = content(der, expect(oid, 0x06)?);
        if seen.contains(&oid) {
            return Err(Malformed);
        }
        seen.push(oid);
        let value = content(der, expect(value, 0x04)?);
        let decoded = match oid {
            OID_BASIC_CONSTRAINTS => basic_constraints(value).map(|ca| ext.basic_constraints = Some(ca)),
            OID_KEY_USAGE => key_usage(value).map(|bits| ext.key_usage = Some(bits)),
            OID_SUBJECT_KEY_ID => single(value, 0x04).map(|id| ext.subject_key_id = Some(id)),
            OID_AUTHORITY_KEY_ID => authority_key_id(value).map(|akid| ext.authority_key_id = Some(akid)),
            OID_SUBJECT_ALT_NAME => {
                ext.uris = uris(value).unwrap_or_default();
                Ok(())
            }
            _ => Ok(()),
        };
        ext.invalid |= decoded.is_err();
    }
    Ok(ext)
}

fn single(bytes: &[u8], tag: u8) -> Der<&[u8]> {
    let tlv = expect(element(bytes, 0, bytes.len())?, tag)?;
    if tlv.end != bytes.len() {
        return Err(Malformed);
    }
    Ok(content(bytes, tlv))
}

fn basic_constraints(bytes: &[u8]) -> Der<bool> {
    let sequence = expect(element(bytes, 0, bytes.len())?, 0x30)?;
    if sequence.end != bytes.len() {
        return Err(Malformed);
    }
    let members = children(bytes, sequence)?;
    let (ca, rest) = match members.first() {
        Some(flag) if flag.tag == 0x01 => match content(bytes, *flag) {
            [0xFF] => (true, &members[1..]),
            [0x00] => (false, &members[1..]),
            _ => return Err(Malformed),
        },
        _ => (false, &members[..]),
    };
    match rest {
        [] => Ok(ca),
        [integer] => {
            let value = content(bytes, expect(*integer, 0x02)?);
            if !ca || value.first().is_none_or(|first| first & 0x80 != 0) {
                return Err(Malformed);
            }
            Ok(ca)
        }
        _ => Err(Malformed),
    }
}

fn key_usage(bytes: &[u8]) -> Der<u16> {
    let (_, bits) = bit_string(single(bytes, 0x03)?)?;
    Ok(bits.first().map_or(0, |&b| b as u16) | bits.get(1).map_or(0, |&b| (b as u16) << 8))
}

fn authority_key_id(bytes: &[u8]) -> Der<AuthorityKeyId<'_>> {
    let sequence = expect(element(bytes, 0, bytes.len())?, 0x30)?;
    if sequence.end != bytes.len() {
        return Err(Malformed);
    }
    let mut akid = AuthorityKeyId::default();
    for member in children(bytes, sequence)? {
        match member.tag {
            0x80 => akid.key_id = Some(content(bytes, member)),
            0xA1 => {
                let names = children(bytes, member)?;
                if let Some(directory) = names.into_iter().find(|general| general.tag == 0xA4) {
                    let [inner] = children(bytes, directory)?[..] else {
                        return Err(Malformed);
                    };
                    akid.issuer = Some(name(bytes, expect(inner, 0x30)?)?);
                }
            }
            0x82 => akid.serial = Some(content(bytes, member)),
            _ => return Err(Malformed),
        }
    }
    Ok(akid)
}

fn uris(bytes: &[u8]) -> Der<Vec<&[u8]>> {
    let sequence = expect(element(bytes, 0, bytes.len())?, 0x30)?;
    Ok(children(bytes, sequence)?.into_iter().filter(|general| general.tag == 0x86).map(|uri| content(bytes, uri)).collect())
}

fn sidecar_path(cache: &Path) -> PathBuf {
    PathBuf::from(format!("{}.signature.json", cache.display()))
}

fn floor_path(cache: &Path) -> PathBuf {
    PathBuf::from(format!("{}.signature-iat.json", cache.display()))
}

enum Read {
    Absent,
    Unparsable,
    Ok(Value),
}

fn open_nofollow(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, crate::platform::O_NOFOLLOW);
    options.open(path)
}

fn read_regular(file: &mut std::fs::File) -> Option<String> {
    use std::io::Read as _;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_SIDECAR {
        return None;
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn read_sync(path: &Path) -> Read {
    let mut file = match open_nofollow(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Read::Absent,
        Err(_) => return Read::Unparsable,
    };
    match read_regular(&mut file).map(|text| serde_json::from_str::<Value>(&text)) {
        Some(Ok(value)) => Read::Ok(value),
        _ => Read::Unparsable,
    }
}

fn read_gated(path: &Path) -> Read {
    let Some(text) = open_nofollow(path).ok().and_then(|mut file| read_regular(&mut file)) else {
        return Read::Absent;
    };
    match serde_json::from_str(&text) {
        Ok(value) => Read::Ok(value),
        Err(_) => Read::Unparsable,
    }
}

fn sidecar_jws(read: Read) -> Option<String> {
    let Read::Ok(Value::Object(record)) = read else {
        return None;
    };
    record.get("receivedAt")?.as_f64()?;
    record.get("jws")?.as_str().filter(|jws| !jws.is_empty()).map(str::to_string)
}

enum Mark {
    Absent,
    Unparsable,
    Record(Doc),
}

fn mark(read: Read) -> Mark {
    let record = match read {
        Read::Absent => return Mark::Absent,
        Read::Unparsable => return Mark::Unparsable,
        Read::Ok(Value::Object(record)) => record,
        Read::Ok(_) => return Mark::Unparsable,
    };
    let optional_text = |key: &str| record.get(key).is_none_or(Value::is_string);
    let valid = record.get("typ").is_some_and(Value::is_string)
        && ["aud", "sub", "ws"].into_iter().all(optional_text)
        && record.get("iat").is_some_and(Value::is_number);
    if valid {
        Mark::Record(record)
    } else {
        Mark::Unparsable
    }
}

fn mark_iat(record: &Doc, held: &Principal) -> Option<f64> {
    let same = |key: &str, want: &Option<String>| record.get(key).and_then(Value::as_str) == want.as_deref();
    let ours = record.get("typ").and_then(Value::as_str) == Some(KIND)
        && same("aud", &held.org)
        && same("sub", &held.account)
        && same("ws", &held.workspace);
    ours.then(|| record.get("iat").and_then(Value::as_f64)).flatten()
}

fn floor_mark(floor: &Path, held: &Principal, locked: bool) -> Option<f64> {
    let mut found = mark(read_gated(floor));
    for _ in 0..2 {
        if !matches!(found, Mark::Unparsable) {
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
        found = mark(read_gated(floor));
    }
    if matches!(found, Mark::Unparsable) && !locked {
        let lock = FloorLock::acquire(floor);
        found = mark(read_gated(floor));
        FloorLock::release(lock);
    }
    match found {
        Mark::Record(record) => mark_iat(&record, held),
        _ => None,
    }
}

fn js_number(value: f64) -> Value {
    if value.fract() == 0.0 && value.abs() <= 9_007_199_254_740_991.0 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

fn write_private(path: &Path, text: &str) -> bool {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use crate::platform::OpenOptionsExt;
        options.custom_flags(crate::platform::O_NOFOLLOW).mode(0o600);
    }
    let shown = path.display().to_string();
    let written = match options.open(path) {
        Ok(mut file) => file.write_all(text.as_bytes()).map_err(|error| crate::node_path::node_error(&error, "write", &shown)),
        Err(error) => Err(crate::node_path::node_error(&error, "open", &shown)),
    };
    match written {
        Ok(()) => true,
        Err(message) => {
            debug(&format!("Signed cache: failed to write {shown} - {message}"));
            false
        }
    }
}

fn remove(path: &Path) {
    if let Err(error) = std::fs::remove_file(path) {
        if error.kind() != std::io::ErrorKind::NotFound {
            let shown = path.display().to_string();
            debug(&format!("Signed cache: failed to remove {shown} - {}", crate::node_path::node_error(&error, "unlink", &shown)));
        }
    }
}

struct FloorLock(PathBuf);

impl FloorLock {
    fn acquire(path: &Path) -> Option<FloorLock> {
        const DELAYS_MS: [u64; 6] = [20, 40, 80, 160, 320, 320];
        let folder = PathBuf::from(format!("{}.lock", path.display()));
        let mut attempt = 0;
        loop {
            let message = match std::fs::create_dir(&folder) {
                Ok(()) => return Some(FloorLock(folder)),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    let stale = std::fs::metadata(&folder)
                        .and_then(|metadata| metadata.modified())
                        .ok()
                        .and_then(|modified| modified.elapsed().ok())
                        .is_some_and(|age| age > Duration::from_secs(10));
                    if stale && std::fs::remove_dir(&folder).is_ok() {
                        continue;
                    }
                    "Lock file is already being held".to_string()
                }
                Err(error) => crate::node_path::node_error(&error, "mkdir", &folder.display().to_string()),
            };
            let Some(delay) = DELAYS_MS.get(attempt) else {
                debug(&format!("Signed cache: accepted-iat lock unavailable, proceeding unlocked - {message}"));
                return None;
            };
            std::thread::sleep(Duration::from_millis(*delay));
            attempt += 1;
        }
    }

    fn release(lock: Option<FloorLock>) {
        let Some(FloorLock(folder)) = lock else {
            return;
        };
        if let Err(error) = std::fs::remove_dir(&folder) {
            let message = crate::node_path::node_error(&error, "rmdir", &folder.display().to_string());
            crate::skills::debug_log_at("WARN", &format!("{LOCK_LABEL}: lock directory could not be removed and is left to go stale: {message}"));
        }
    }
}

fn raise_floor(cache: &Path, held: &Principal, iat: f64) {
    let floor = floor_path(cache);
    let lock = FloorLock::acquire(&floor);
    for _ in 0..3 {
        if floor_mark(&floor, held, lock.is_some()).is_some_and(|mark| mark >= iat) {
            break;
        }
        let mut record = Doc::new();
        record.insert("typ".into(), json!(KIND));
        for (key, id) in [("aud", &held.org), ("sub", &held.account), ("ws", &held.workspace)] {
            if let Some(id) = id {
                record.insert(key.into(), json!(id));
            }
        }
        record.insert("iat".into(), js_number(iat));
        if !write_private(&floor, &Value::Object(record).to_string()) {
            break;
        }
    }
    FloorLock::release(lock);
}

fn floor_corrupt(floor: &Path) -> bool {
    match read_gated(floor) {
        Read::Absent => std::fs::symlink_metadata(floor).is_ok(),
        Read::Unparsable => true,
        Read::Ok(value) => matches!(mark(Read::Ok(value)), Mark::Unparsable),
    }
}

pub(crate) fn signature_header(headers: &reqwest::header::HeaderMap) -> Option<String> {
    let value = headers.get("x-claude-code-signature")?.to_str().ok()?;
    (!value.is_empty() && value.len() <= MAX_JWS).then(|| value.to_string())
}

pub(crate) fn signed_outside_orgs(cache: &Path, live: Option<&str>, orgs: &[&str]) -> bool {
    let disk;
    let jws = if let Some(live) = live { live } else {
        disk = sidecar_jws(read_sync(&sidecar_path(cache)));
        let Some(jws) = disk.as_deref() else { return false };
        jws
    };
    let request = Request { org: None, account: None, workspace: None, refuse_unanchored: false, body_sha: "", floor: None, now_ms: now_ms(), roots: production_roots() };
    !orgs.is_empty() && orgs.iter().all(|org| {
        let check = |name: &str| matches!(verify(Some(jws), &Request { org: Some(name), ..request }), Err(Refusal::AudMismatch));
        check(org) && { let lower = org.trim().to_ascii_lowercase(); lower == *org || check(&lower) }
    })
}

pub(crate) fn store_signature(cache: &Path, jws: Option<&str>) {
    let sidecar = sidecar_path(cache);
    let Some(jws) = jws else {
        remove(&sidecar);
        return;
    };
    let record = json!({"jws": jws, "receivedAt": chrono::Utc::now().timestamp_millis()});
    write_private(&sidecar, &record.to_string());
    if enforced() {
        let floor = floor_path(cache);
        if floor_corrupt(&floor) {
            let lock = FloorLock::acquire(&floor);
            if floor_corrupt(&floor) {
                remove(&floor);
            }
            FloorLock::release(lock);
        }
    }
}

pub(crate) fn not_modified(cache: &Path, jws: Option<&str>) {
    if jws.is_some() || !enforced() {
        store_signature(cache, jws);
    }
    if std::fs::symlink_metadata(cache).is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound) {
        remove(&sidecar_path(cache));
        remove(&floor_path(cache));
    }
}

fn unhashable(value: &Value) -> bool {
    match value {
        Value::Number(number) => number.as_f64().is_some_and(|n| !n.is_finite() || n == 0.0 && n.is_sign_negative()),
        Value::Array(items) => items.iter().any(unhashable),
        Value::Object(object) => object.contains_key("__proto__") || object.values().any(unhashable),
        _ => false,
    }
}

fn judge_stored(cache: &Path, body: &Doc, held: &Principal, pins: Option<&[String]>, now_ms: f64, roots: &[Root]) -> Result<(), Refusal> {
    if let Some(org) = &held.org {
        pin_refusal(org, pins)?;
    }
    if body.values().any(unhashable) || body.contains_key("__proto__") {
        return Err(Refusal::ShaMismatch);
    }
    let floor = match mark(read_sync(&floor_path(cache))) {
        Mark::Absent => None,
        Mark::Unparsable => return Err(Refusal::FloorUnreadable),
        Mark::Record(record) => mark_iat(&record, held),
    };
    let jws = sidecar_jws(read_sync(&sidecar_path(cache)));
    let request = Request {
        org: held.org.as_deref(),
        account: held.account.as_deref(),
        workspace: held.workspace.as_deref(),
        refuse_unanchored: false,
        body_sha: &crate::managed_settings::checksum(body),
        floor,
        now_ms,
        roots,
    };
    judge(verify(jws.as_deref(), &request), held, pins)
}

pub(crate) fn stored_copy_trusted(cache: &Path, body: &Doc) -> bool {
    if !enforced() {
        return true;
    }
    let verdict = match crate::managed_settings::pinned_orgs() {
        Err(_) => Err(Refusal::OrgPinUnknown),
        Ok(pins) => judge_stored(cache, body, &Principal::stored(), pins.as_deref(), now_ms(), production_roots()),
    };
    let Err(reason) = verdict else {
        return true;
    };
    debug(&format!("Remote settings: the stored copy is not trusted at rest ({}); treating it as absent", reason.as_str()));
    false
}

pub(crate) fn shadow_check(cache: &Path, body: &Doc) {
    let held = Principal::stored();
    let jws = sidecar_jws(read_gated(&sidecar_path(cache)));
    let floor = floor_mark(&floor_path(cache), &held, false);
    let now = now_ms();
    let body_sha = crate::managed_settings::checksum(body);
    let request = |refuse_unanchored| Request {
        org: held.org.as_deref(),
        account: held.account.as_deref(),
        workspace: held.workspace.as_deref(),
        refuse_unanchored,
        body_sha: &body_sha,
        floor,
        now_ms: now,
        roots: production_roots(),
    };
    let refused = verify(jws.as_deref(), &request(true));
    let unanchored = matches!(refused, Err(Refusal::AudMismatch)) && held.org.is_none()
        || matches!(refused, Err(Refusal::SubMismatch)) && held.account.is_none();
    let verification = if unanchored { verify(jws.as_deref(), &request(false)) } else { refused.clone() };
    let trusted = match crate::managed_settings::pinned_orgs() {
        Ok(pins) => judge(verification.clone(), &held, pins.as_deref()).is_ok(),
        Err(message) => {
            crate::skills::debug_log_at("ERROR", &format!("signed-cache: the organization pin could not be read: {message}"));
            false
        }
    };
    let raised = match (&refused, &verification) {
        (Ok(statement), _) => Some(statement.issued_at),
        (_, Ok(statement)) if enforced() && trusted => Some(statement.issued_at),
        _ => None,
    };
    if let Some(iat) = raised {
        raise_floor(cache, &held, iat.min((now / 1000.0).floor()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::rand::SystemRandom;
    use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_ASN1_SIGNING};

    const MARKER: &str = "urn:test:signed-cache";
    const ISSUING: &str = "Test Issuing CA";

    fn tlv(tag: u8, body: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        match body.len() {
            n if n < 128 => out.push(n as u8),
            n if n < 256 => out.extend([0x81, n as u8]),
            n => out.extend([0x82, (n >> 8) as u8, n as u8]),
        }
        out.extend(body);
        out
    }

    fn seq(parts: &[&[u8]]) -> Vec<u8> {
        tlv(0x30, &parts.concat())
    }

    fn oid(bytes: &[u8]) -> Vec<u8> {
        tlv(0x06, bytes)
    }

    fn key() -> EcdsaKeyPair {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref(), &rng).unwrap()
    }

    fn dn(cn: &str) -> Vec<u8> {
        seq(&[&tlv(0x31, &seq(&[&oid(OID_COMMON_NAME), &tlv(0x0C, cn.as_bytes())]))])
    }

    fn generalized(seconds: i64) -> Vec<u8> {
        let at = chrono::DateTime::from_timestamp(seconds, 0).unwrap();
        tlv(0x18, at.format("%Y%m%d%H%M%SZ").to_string().as_bytes())
    }

    fn extension(id: &[u8], value: &[u8]) -> Vec<u8> {
        seq(&[&oid(id), &tlv(0x04, value)])
    }

    struct Spec<'a> {
        issuer: &'a str,
        subject: &'a str,
        from: i64,
        to: i64,
        ca: Option<Option<u8>>,
        uri: Option<&'a str>,
    }

    fn cert(spec: &Spec, subject: &EcdsaKeyPair, issuer: &EcdsaKeyPair) -> Vec<u8> {
        let algorithm = seq(&[&oid(OID_ECDSA_SHA256)]);
        let spki = seq(&[&seq(&[&oid(OID_EC_KEY), &oid(OID_P256)]), &tlv(0x03, &[&[0u8][..], subject.public_key().as_ref()].concat())]);
        let mut extensions = Vec::new();
        if let Some(path_len) = spec.ca {
            let mut members = tlv(0x01, &[0xFF]);
            if let Some(limit) = path_len {
                members.extend(tlv(0x02, &[limit]));
            }
            extensions.push(extension(OID_BASIC_CONSTRAINTS, &tlv(0x30, &members)));
            extensions.push(extension(OID_KEY_USAGE, &tlv(0x03, &[0x01, 0x06])));
        } else {
            extensions.push(extension(OID_KEY_USAGE, &tlv(0x03, &[0x07, 0x80])));
        }
        if let Some(uri) = spec.uri {
            extensions.push(extension(OID_SUBJECT_ALT_NAME, &seq(&[&tlv(0x86, uri.as_bytes())])));
        }
        let extension_refs: Vec<&[u8]> = extensions.iter().map(Vec::as_slice).collect();
        let tbs = seq(&[
            &tlv(0xA0, &tlv(0x02, &[2])),
            &tlv(0x02, &[7]),
            &algorithm,
            &dn(spec.issuer),
            &seq(&[&generalized(spec.from), &generalized(spec.to)]),
            &dn(spec.subject),
            &spki,
            &tlv(0xA3, &seq(&extension_refs)),
        ]);
        let signature = issuer.sign(&SystemRandom::new(), &tbs).unwrap();
        seq(&[&tbs, &algorithm, &tlv(0x03, &[&[0u8][..], signature.as_ref()].concat())])
    }

    fn b64(bytes: &[u8], url: bool) -> String {
        use base64::Engine;
        if url {
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
        } else {
            base64::engine::general_purpose::STANDARD.encode(bytes)
        }
    }

    struct Pki {
        leaf_key: EcdsaKeyPair,
        leaf: Vec<u8>,
        issuing: Vec<u8>,
        issuing_key: EcdsaKeyPair,
        root_key: EcdsaKeyPair,
        roots: Vec<Root>,
    }

    const NOW: i64 = 1_800_000_000;

    fn pki() -> Pki {
        let (root_key, issuing_key, leaf_key) = (key(), key(), key());
        let year = 365 * 86_400;
        let root_spec = Spec { issuer: "Test Root", subject: "Test Root", from: NOW - year, to: NOW + year, ca: Some(Some(1)), uri: None };
        let issuing_spec = Spec { issuer: "Test Root", subject: ISSUING, from: NOW - year, to: NOW + year, ca: Some(Some(0)), uri: None };
        let leaf_spec = Spec { issuer: ISSUING, subject: "Test Leaf", from: NOW - 86_400, to: NOW + 86_400, ca: None, uri: Some(MARKER) };
        let root = cert(&root_spec, &root_key, &root_key);
        Pki {
            leaf: cert(&leaf_spec, &leaf_key, &issuing_key),
            issuing: cert(&issuing_spec, &issuing_key, &root_key),
            leaf_key,
            issuing_key,
            root_key,
            roots: vec![Root { der: root, marker: MARKER, issuing_common_name: Some(ISSUING) }],
        }
    }

    fn jws(chain: &[&[u8]], signer: &EcdsaKeyPair, claims: &Value) -> String {
        let x5c: Vec<String> = chain.iter().map(|der| b64(der, false)).collect();
        let header = json!({"alg": "ES256", "typ": HEADER_TYP, "kid": "test", "x5c": x5c});
        let signed = format!("{}.{}", b64(header.to_string().as_bytes(), true), b64(claims.to_string().as_bytes(), true));
        let signature = sign_fixed(signer, signed.as_bytes());
        format!("{signed}.{}", b64(&signature, true))
    }

    fn sign_fixed(signer: &EcdsaKeyPair, message: &[u8]) -> Vec<u8> {
        let der = signer.sign(&SystemRandom::new(), message).unwrap();
        let der = der.as_ref();
        let sequence = element(der, 0, der.len()).unwrap();
        let mut out = Vec::new();
        for integer in children(der, sequence).unwrap() {
            let bytes = content(der, integer);
            let bytes = &bytes[bytes.len().saturating_sub(32)..];
            out.extend(std::iter::repeat_n(0, 32 - bytes.len()));
            out.extend(bytes);
        }
        out
    }

    fn body() -> Doc {
        json!({"permissions": {"deny": ["Bash"]}}).as_object().unwrap().clone()
    }

    fn claims() -> Value {
        json!({"v": 1, "typ": KIND, "aud": "org-1", "sub": "acc-1", "iat": NOW - 60, "exp": NOW + 3600,
               "sha": crate::managed_settings::checksum(&body())})
    }

    fn signed(pki: &Pki, claims: &Value) -> String {
        jws(&[&pki.leaf, &pki.issuing], &pki.leaf_key, claims)
    }

    fn request<'a>(roots: &'a [Root], sha: &'a str) -> Request<'a> {
        Request {
            org: Some("org-1"),
            account: Some("acc-1"),
            workspace: None,
            refuse_unanchored: false,
            body_sha: sha,
            floor: None,
            now_ms: NOW as f64 * 1000.0,
            roots,
        }
    }

    fn with(mut value: Value, key: &str, field: Value) -> Value {
        if field.is_null() {
            value.as_object_mut().unwrap().remove(key);
        } else {
            value[key] = field;
        }
        value
    }

    #[test]
    fn production_root_is_a_self_issued_ca() {
        let root = &production_roots()[0];
        let cert = Cert::parse(&root.der).unwrap();
        assert!(cert.is_ca());
        assert!(cert.issued_by_ca(&cert));
        assert_eq!(cert.subject.common_name(), Some("Anthropic Apps Signing Root"));
        assert_eq!(path_len(&root.der), Ok(Some(1)));
    }

    #[test]
    fn a_statement_from_the_chain_verifies() {
        let pki = pki();
        let sha = crate::managed_settings::checksum(&body());
        let verdict = verify(Some(&signed(&pki, &claims())), &request(&pki.roots, &sha));
        assert_eq!(verdict, Ok(Statement { issued_at: (NOW - 60) as f64, organization: "org-1".into(), states_lifetime: true }));
        assert_eq!(judge(verdict, &Principal { org: Some("org-1".into()), ..Default::default() }, Some(&["org-1".to_string()])), Ok(()));
    }

    #[test]
    fn each_rejection_reason() {
        use Refusal::*;
        let pki = pki();
        let sha = crate::managed_settings::checksum(&body());
        let base = request(&pki.roots, &sha);
        let check = |jws: &str, request: &Request| verify(Some(jws), request).err();
        let good = signed(&pki, &claims());

        assert_eq!(verify(None, &base).err(), Some(Unsigned));
        assert_eq!(check("a.b", &base), Some(Refusal::Malformed));
        assert_eq!(check("a.b.c!", &base), Some(Refusal::Malformed));
        assert_eq!(check(&signed(&pki, &with(claims(), "iat", Value::Null)), &base), Some(Refusal::Malformed));
        assert_eq!(check(&signed(&pki, &with(with(claims(), "abs", json!(true)), "exp", Value::Null)), &base), Some(Refusal::Malformed));
        assert_eq!(check(&good, &Request { roots: &[], ..request(&pki.roots, &sha) }), Some(NoEmbeddedRoot));

        let leaf_only = jws(&[&pki.leaf], &pki.leaf_key, &claims());
        assert_eq!(check(&leaf_only, &base), Some(BadChain));
        let year = 365 * 86_400;
        let ca_leaf = cert(&Spec { issuer: ISSUING, subject: "Leaf", from: NOW - year, to: NOW + year, ca: Some(None), uri: Some(MARKER) }, &pki.leaf_key, &pki.issuing_key);
        assert_eq!(check(&jws(&[&ca_leaf, &pki.issuing], &pki.leaf_key, &claims()), &base), Some(BadChain));
        let other_issuing = cert(&Spec { issuer: "Test Root", subject: "Other CA", from: NOW - year, to: NOW + year, ca: Some(Some(0)), uri: None }, &pki.issuing_key, &pki.root_key);
        let under_other = cert(&Spec { issuer: "Other CA", subject: "Leaf", from: NOW - year, to: NOW + year, ca: None, uri: Some(MARKER) }, &pki.leaf_key, &pki.issuing_key);
        assert_eq!(check(&jws(&[&under_other, &other_issuing], &pki.leaf_key, &claims()), &base), Some(BadChain));
        let narrow_root = cert(&Spec { issuer: "Test Root", subject: "Test Root", from: NOW - year, to: NOW + year, ca: Some(Some(0)), uri: None }, &pki.root_key, &pki.root_key);
        let narrow = [Root { der: narrow_root, marker: MARKER, issuing_common_name: Some(ISSUING) }];
        assert_eq!(check(&good, &Request { roots: &narrow, ..request(&pki.roots, &sha) }), Some(BadChain));

        let expired = cert(&Spec { issuer: ISSUING, subject: "Leaf", from: NOW - 2 * 86_400, to: NOW - 86_400, ca: None, uri: Some(MARKER) }, &pki.leaf_key, &pki.issuing_key);
        assert_eq!(check(&jws(&[&expired, &pki.issuing], &pki.leaf_key, &claims()), &base), Some(CertExpired));
        let unmarked = cert(&Spec { issuer: ISSUING, subject: "Leaf", from: NOW - 86_400, to: NOW + 86_400, ca: None, uri: Some("urn:other") }, &pki.leaf_key, &pki.issuing_key);
        assert_eq!(check(&jws(&[&unmarked, &pki.issuing], &pki.leaf_key, &claims()), &base), Some(NoMarker));
        assert_eq!(check(&jws(&[&pki.leaf, &pki.issuing], &pki.issuing_key, &claims()), &base), Some(BadSignature));

        assert_eq!(check(&signed(&pki, &json!({"v": 2})), &base), Some(UnsupportedVersion));
        assert_eq!(check(&signed(&pki, &with(claims(), "typ", json!("policy-limits"))), &base), Some(WrongType));
        assert_eq!(check(&good, &Request { org: Some("org-2"), ..request(&pki.roots, &sha) }), Some(AudMismatch));
        assert_eq!(check(&good, &Request { org: None, refuse_unanchored: true, ..request(&pki.roots, &sha) }), Some(AudMismatch));
        assert_eq!(check(&good, &Request { org: None, ..request(&pki.roots, &sha) }), None);
        assert_eq!(check(&good, &Request { account: Some("acc-2"), ..request(&pki.roots, &sha) }), Some(SubMismatch));
        assert_eq!(check(&good, &Request { workspace: Some("ws-1"), ..request(&pki.roots, &sha) }), Some(WsMismatch));
        assert_eq!(check(&good, &Request { body_sha: "sha256:00", ..request(&pki.roots, &sha) }), Some(ShaMismatch));
        assert_eq!(check(&signed(&pki, &with(claims(), "abs", json!(true))), &base), Some(AbsMismatch));
        assert_eq!(check(&signed(&pki, &with(claims(), "iat", json!(NOW + 301))), &base), Some(FutureIat));
        assert_eq!(check(&signed(&pki, &with(claims(), "iat", json!(NOW + 300))), &base), None);
        let old = with(with(claims(), "iat", json!(NOW - 86_401)), "exp", json!(NOW + 86_400));
        assert_eq!(check(&signed(&pki, &old), &base), Some(Stale));
        assert_eq!(check(&signed(&pki, &with(claims(), "exp", json!(NOW - 60))), &base), Some(Stale));
        assert_eq!(check(&good, &Request { floor: Some((NOW - 59) as f64), ..request(&pki.roots, &sha) }), Some(Rollback));
        assert_eq!(check(&good, &Request { floor: Some((NOW - 60) as f64), ..request(&pki.roots, &sha) }), None);

        let lifeless = verify(Some(&signed(&pki, &with(claims(), "exp", Value::Null))), &base);
        assert_eq!(judge(lifeless, &Principal::default(), None), Err(NoLifetime));
        let pins = ["org-2".to_string()];
        assert_eq!(judge(verify(Some(&good), &base), &Principal::default(), Some(&pins)), Err(OrgPinMismatch));
        assert_eq!(judge(Err(Unsigned), &Principal { org: Some("org-1".into()), ..Default::default() }, Some(&pins)), Err(OrgPinMismatch));
    }

    #[test]
    fn an_absence_statement_signs_the_empty_body() {
        let pki = pki();
        let absence = with(with(claims(), "abs", json!(true)), "sha", json!(EMPTY_SHA));
        assert_eq!(crate::managed_settings::checksum(&Doc::new()), EMPTY_SHA);
        let verdict = verify(Some(&signed(&pki, &absence)), &request(&pki.roots, EMPTY_SHA));
        assert!(verdict.is_ok());
        let with_doc = with(absence, "doc", json!("x"));
        assert_eq!(verify(Some(&signed(&pki, &with_doc)), &request(&pki.roots, EMPTY_SHA)).err(), Some(Refusal::AbsMismatch));
    }

    fn scratch() -> PathBuf {
        crate::util::test_kit::scratch("signed-cache").join("remote-settings.json")
    }

    #[test]
    fn stored_copies_are_judged_with_their_sidecar_and_floor() {
        let pki = pki();
        let cache = scratch();
        let held = Principal { org: Some("org-1".into()), account: Some("acc-1".into()), workspace: None };
        let now = NOW as f64 * 1000.0;
        let judged = |body: &Doc| judge_stored(&cache, body, &held, None, now, &pki.roots);

        assert_eq!(judged(&body()), Err(Refusal::Unsigned));
        std::fs::write(sidecar_path(&cache), json!({"jws": signed(&pki, &claims()), "receivedAt": 1}).to_string()).unwrap();
        assert_eq!(judged(&body()), Ok(()));
        assert_eq!(judge_stored(&cache, &body(), &held, Some(&["org-9".into()]), now, &pki.roots), Err(Refusal::OrgPinMismatch));

        let negative_zero: Doc = serde_json::from_str(r#"{"cleanupPeriodDays": -0}"#).unwrap();
        assert_eq!(judged(&negative_zero), Err(Refusal::ShaMismatch));
        let proto: Doc = serde_json::from_str(r#"{"env": {"__proto__": {}}}"#).unwrap();
        assert_eq!(judged(&proto), Err(Refusal::ShaMismatch));

        raise_floor(&cache, &held, (NOW - 59) as f64);
        let record: Value = serde_json::from_str(&std::fs::read_to_string(floor_path(&cache)).unwrap()).unwrap();
        assert_eq!(record, json!({"typ": KIND, "aud": "org-1", "sub": "acc-1", "iat": NOW - 59}));
        assert_eq!(judged(&body()), Err(Refusal::Rollback));
        raise_floor(&cache, &held, (NOW - 3600) as f64);
        assert_eq!(floor_mark(&floor_path(&cache), &held, false), Some((NOW - 59) as f64));
        let other = Principal { org: Some("org-2".into()), ..held.clone() };
        assert_eq!(judge_stored(&cache, &body(), &other, None, now, &pki.roots), Err(Refusal::AudMismatch));

        std::fs::write(floor_path(&cache), "{").unwrap();
        assert_eq!(judged(&body()), Err(Refusal::FloorUnreadable));
        std::fs::write(floor_path(&cache), r#"{"typ": "managed-settings", "aud": null, "iat": 1}"#).unwrap();
        assert_eq!(judged(&body()), Err(Refusal::FloorUnreadable));
        std::fs::remove_dir_all(cache.parent().unwrap()).unwrap();
    }

    #[test]
    fn the_sidecar_is_written_privately_and_removed_without_a_statement() {
        let cache = scratch();
        store_signature(&cache, Some("a.b.c"));
        let sidecar = sidecar_path(&cache);
        let record: Value = serde_json::from_str(&std::fs::read_to_string(&sidecar).unwrap()).unwrap();
        assert_eq!(record["jws"], "a.b.c");
        assert!(record["receivedAt"].is_i64());
        #[cfg(unix)]
        assert_eq!(std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&sidecar).unwrap().permissions()) & 0o777, 0o600);
        assert_eq!(sidecar_jws(read_sync(&sidecar)).as_deref(), Some("a.b.c"));
        store_signature(&cache, None);
        assert!(!sidecar.exists());
        std::fs::write(&sidecar, "{}").unwrap();
        std::fs::write(floor_path(&cache), "{}").unwrap();
        not_modified(&cache, Some("x.y.z"));
        assert!(!sidecar.exists() && !floor_path(&cache).exists(), "a cache that is gone takes its sidecars");
        std::fs::remove_dir_all(cache.parent().unwrap()).unwrap();
    }

    #[test]
    fn segments_decode_as_node_does() {
        assert_eq!(node_base64("QQ", true), b"A");
        assert_eq!(node_base64("QQ==", false), b"A");
        assert_eq!(node_base64("QR", true), b"A");
        assert_eq!(node_base64("QUJDR", true), b"ABC");
        assert!(header_chain(&json!({"alg": "ES256", "typ": HEADER_TYP, "kid": "k", "x5c": ["QQ=="]})).is_some());
        assert!(header_chain(&json!({"alg": "ES256", "typ": HEADER_TYP, "kid": "k", "x5c": ["QQ==="]})).is_none());
        assert!(header_chain(&json!({"alg": "ES256", "typ": HEADER_TYP, "kid": "k", "x5c": []})).is_none());
        assert!(header_chain(&json!({"alg": "ES256", "typ": HEADER_TYP, "x5c": ["QQ"]})).is_none());
    }

    #[test]
    fn names_compare_canonically() {
        let parsed = |cn: &[u8], tag: u8| {
            let der = seq(&[&tlv(0x31, &seq(&[&oid(OID_COMMON_NAME), &tlv(tag, cn)]))]);
            let tlv = element(&der, 0, der.len()).unwrap();
            name(&der, tlv).unwrap()
        };
        assert!(parsed(b"  Test   Root ", 0x13).same(&parsed(b"test root", 0x0C)));
        assert!(!parsed(b"Test Root", 0x0C).same(&parsed(b"Test Roots", 0x0C)));
        assert!(!parsed(b"\xff", 0x0C).same(&parsed(b"\xff", 0x0C)));
    }
}
