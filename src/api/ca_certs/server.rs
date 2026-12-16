//! Whether a server's certificate passes the checks the reference's TLS stack
//! makes: BoringSSL's handshake check of the leaf's key usage, its chain
//! verification for a TLS server (`X509_verify_cert` under purpose
//! `ssl_server`), then Node's `tls.checkServerIdentity` for the name.
//!
//! webpki still judges the usual chain, a leaf that is not a CA and does not
//! name itself as its issuer. Two kinds of leaf that webpki refuses and
//! BoringSSL accepts are judged here:
//! - a self-signed leaf that the CA list holds byte for byte: BoringSSL takes
//!   it from the store as the whole chain and checks only its dates;
//! - a leaf whose basic constraints say CA:TRUE, as plain `openssl req -x509`
//!   writes: webpki refuses it as `CaUsedAsEndEntity`, BoringSSL does not.

use std::fmt;
use std::sync::Arc;

use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, SignatureVerificationAlgorithm, UnixTime};
use tokio_rustls::rustls::{self, CertificateError, Error};

use super::super::element;
use super::chain::{self, Parsed};
use super::Cert;

const SERVER_AUTH: [u8; 8] = [0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01];
const COMMON_NAME: [u8; 3] = [0x55, 0x04, 0x03];
/// BoringSSL's default verify depth.
const MAX_DEPTH: usize = 100;
const KEY_USAGE_REFUSED: &str = "the server's certificate has a key usage without digitalSignature (KEY_USAGE_BIT_INCORRECT)";

/// No extended key usage, or one that lists serverAuth (`xku_reject` for
/// `X509_PURPOSE_SSL_SERVER`).
pub(super) fn serves(parsed: &Parsed<'_>) -> bool {
    let Some(mut purposes) = parsed.extended_key_usage else { return true };
    while let Some((tag, oid, used)) = element(purposes) {
        purposes = &purposes[used..];
        if tag == 0x06 && oid == SERVER_AUTH {
            return true;
        }
    }
    false
}

/// The CA list a connection trusts: webpki's anchors and the same certificates
/// as read for the checks webpki does not make.
pub(crate) struct Trust {
    roots: Arc<rustls::RootCertStore>,
    trusted: Vec<Arc<Cert>>,
}

impl fmt::Debug for Trust {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Trust").field("roots", &self.roots.len()).field("trusted", &self.trusted.len()).finish()
    }
}

impl Trust {
    pub(super) fn new(roots: rustls::RootCertStore, trusted: Vec<Arc<Cert>>) -> Trust {
        Trust { roots: Arc::new(roots), trusted }
    }
}

fn invalid(error: CertificateError) -> Error {
    Error::InvalidCertificate(error)
}

/// BoringSSL verify results that rustls has no variant for. The refusal's text
/// carries the variant's name, which `api::tls_certificate_code` reads back as
/// the reference's code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unanchored {
    /// `X509_V_ERR_DEPTH_ZERO_SELF_SIGNED_CERT`: a leaf naming itself as its
    /// issuer that the CA list does not hold.
    DepthZeroSelfSignedCert,
    /// `X509_V_ERR_SELF_SIGNED_CERT_IN_CHAIN`: the certificates the server sent
    /// lead to a self-signed one the CA list does not hold.
    SelfSignedCertInChain,
    /// `X509_V_ERR_UNABLE_TO_VERIFY_LEAF_SIGNATURE`: a lone leaf whose issuer is
    /// nowhere to be found.
    UnableToVerifyLeafSignature,
}

impl fmt::Display for Unanchored {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, f)
    }
}

impl std::error::Error for Unanchored {}

fn unanchored(kind: Unanchored) -> Error {
    invalid(CertificateError::Other(rustls::OtherError(Arc::new(kind))))
}

pub(super) fn verify(
    trust: &Trust,
    end_entity: &CertificateDer<'_>,
    intermediates: &[CertificateDer<'_>],
    server_name: &ServerName<'_>,
    now: UnixTime,
    algorithms: &[&dyn SignatureVerificationAlgorithm],
) -> Result<(), Error> {
    let parsed = chain::parse(end_entity.as_ref()).ok_or(invalid(CertificateError::BadEncoding))?;
    // The handshake signs with the leaf's key, so BoringSSL refuses a key usage
    // that leaves out digitalSignature before it looks at the chain.
    if parsed.key_usage.is_some_and(|bits| !bits.get(1).is_some_and(|byte| byte & 0x80 != 0)) {
        return Err(Error::General(KEY_USAGE_REFUSED.to_string()));
    }
    let leaf = Cert::from_der(end_entity.as_ref()).ok_or(invalid(CertificateError::BadEncoding))?;
    let now_ms = i64::try_from(now.as_secs()).unwrap_or(i64::MAX).saturating_mul(1000);
    let sent: Vec<Arc<Cert>> = intermediates.iter().filter_map(|der| Cert::from_der(der.as_ref())).collect();
    if leaf.issued_by(&leaf) {
        if !trust.trusted.iter().any(|cert| !cert.bundled && cert.der == leaf.der) {
            return Err(without_anchor(trust, leaf, &sent, now_ms));
        }
        dates(&leaf, now_ms)?;
    } else if leaf.ca {
        ca_leaf(trust, leaf, &sent, now_ms)?;
    } else {
        let cert = rustls::server::ParsedCertificate::try_from(end_entity)?;
        if let Err(error) = rustls::client::verify_server_cert_signed_by_trust_anchor(&cert, &trust.roots, intermediates, now, algorithms) {
            // webpki answers first for a chain that reaches the CA list; one
            // that does not is refused as BoringSSL refuses it.
            let mut chain = vec![leaf.clone()];
            return Err(if climb(trust, &sent, &mut chain).is_some() { error } else { without_anchor(trust, leaf, &sent, now_ms) });
        }
    }
    identity(&parsed, server_name)
}

/// BoringSSL's verdict on a chain that reaches no certificate in the CA list
/// that signed it. The reference accepts every verify callback and reads the
/// result after the handshake, so each later check overwrites the error of an
/// earlier one: chain building (`X509_verify_cert`), `check_chain_extensions`
/// over the certificates the server sent, then `internal_verify`'s signatures
/// and dates from the top down.
fn without_anchor(trust: &Trust, leaf: Arc<Cert>, sent: &[Arc<Cert>], now: i64) -> Error {
    // Chain building takes an issuer from the CA list first, matched by name
    // and key identifier only, then the first certificate sent that issued the
    // last, until one names itself.
    let mut chain = vec![leaf];
    loop {
        let last = chain.last().cloned().expect("the chain starts with the leaf");
        if last.issued_by(&last) || chain.len() > MAX_DEPTH {
            break;
        }
        let mut listed = trust.trusted.iter().filter(|cert| last.issued_by(cert)).peekable();
        if listed.peek().is_some() {
            if listed.any(|cert| last.signed_by(cert)) {
                return invalid(CertificateError::UnknownIssuer);
            }
            // A listed CA bears the issuer's name but did not sign it: the
            // signature check fails, and only a later date check overwrites it.
            let mut error = invalid(CertificateError::BadSignature);
            for cert in chain.iter().rev() {
                if let Err(found) = dates(cert, now) {
                    error = found;
                }
            }
            return error;
        }
        match sent.iter().find(|candidate| !chain.iter().any(|held| same(held, candidate)) && last.issued_by(candidate)) {
            Some(next) => chain.push(next.clone()),
            None => break,
        }
    }
    let top_signs_itself = chain.last().is_some_and(|top| top.issued_by(top));
    if !top_signs_itself && chain.len() == 1 {
        // `internal_verify` finds no issuer for the leaf and stops there.
        return unanchored(Unanchored::UnableToVerifyLeafSignature);
    }
    let mut error = match (top_signs_itself, chain.len()) {
        (true, 1) => unanchored(Unanchored::DepthZeroSelfSignedCert),
        (true, _) => unanchored(Unanchored::SelfSignedCertInChain),
        (false, _) => invalid(CertificateError::UnknownIssuer),
    };
    if let Some(found) = extension_failure(&chain) {
        error = found;
    }
    // A top that names itself is checked with the rest; otherwise the
    // verification starts below it.
    let dated = if top_signs_itself { &chain[..] } else { &chain[..chain.len() - 1] };
    for cert in dated.iter().rev() {
        if let Err(found) = dates(cert, now) {
            error = found;
        }
    }
    error
}

/// BoringSSL's `check_chain_extensions` for purpose `ssl_server` over the
/// untrusted part of a chain; the last failure is the one reported.
fn extension_failure(chain: &[Arc<Cert>]) -> Option<Error> {
    let mut failure = None;
    let mut below: u64 = 0;
    for (depth, cert) in chain.iter().enumerate() {
        if cert.unknown_critical || (depth > 0 && !cert.ca) {
            failure = Some(invalid(CertificateError::ApplicationVerificationFailure));
        }
        if !cert.server_auth {
            failure = Some(invalid(CertificateError::InvalidPurpose));
        }
        let self_issued = cert.subject_key == cert.issuer_key;
        if depth > 1 && !self_issued && cert.path_len.is_some_and(|limit| below > limit.saturating_add(1)) {
            failure = Some(invalid(CertificateError::ApplicationVerificationFailure));
        }
        if !self_issued {
            below += 1;
        }
    }
    failure
}

fn dates(cert: &Cert, now: i64) -> Result<(), Error> {
    let (Some(from), Some(until)) = (cert.not_before, cert.not_after) else { return Err(invalid(CertificateError::BadEncoding)) };
    if now < from {
        return Err(invalid(CertificateError::NotValidYet));
    }
    if now > until {
        return Err(invalid(CertificateError::Expired));
    }
    Ok(())
}

fn same(a: &Arc<Cert>, b: &Arc<Cert>) -> bool {
    Arc::ptr_eq(a, b) || (!a.bundled && !b.bundled && a.der == b.der)
}

fn issuer<'a>(cert: &Cert, among: impl IntoIterator<Item = &'a Arc<Cert>>, chain: &[Arc<Cert>]) -> Option<Arc<Cert>> {
    among.into_iter().find(|candidate| !chain.iter().any(|held| same(held, candidate)) && cert.issued_by(candidate) && cert.signed_by(candidate)).cloned()
}

/// Builds the chain up from its last certificate, a trusted issuer first at
/// each step, then the certificates the server sent. Returns where the trusted
/// part starts.
fn climb(trust: &Trust, sent: &[Arc<Cert>], chain: &mut Vec<Arc<Cert>>) -> Option<usize> {
    if chain.len() > MAX_DEPTH {
        return None;
    }
    let last = chain.last()?.clone();
    if let Some(anchor) = issuer(&last, &trust.trusted, chain) {
        let at = chain.len();
        chain.push(anchor);
        // Trusted certificates lead on through the store to a self-signed one.
        loop {
            let top = chain.last()?.clone();
            if top.issued_by(&top) {
                return Some(at);
            }
            if chain.len() > MAX_DEPTH {
                return None;
            }
            chain.push(issuer(&top, &trust.trusted, chain)?);
        }
    }
    for candidate in sent {
        if chain.iter().any(|held| same(held, candidate)) || !last.issued_by(candidate) || !last.signed_by(candidate) {
            continue;
        }
        chain.push(candidate.clone());
        if let Some(at) = climb(trust, sent, chain) {
            return Some(at);
        }
        chain.pop();
    }
    None
}

/// A leaf that is a CA, which webpki cannot judge: BoringSSL's
/// `check_chain_extensions` over the certificates the server sent, then the
/// dates of the whole chain, the last failure being the one reported.
fn ca_leaf(trust: &Trust, leaf: Arc<Cert>, sent: &[Arc<Cert>], now: i64) -> Result<(), Error> {
    let mut chain = vec![leaf.clone()];
    let Some(trusted_at) = climb(trust, sent, &mut chain) else { return Err(without_anchor(trust, leaf, sent, now)) };
    let mut failure = extension_failure(&chain[..trusted_at]);
    // BoringSSL checks name constraints; this path does not, so it refuses
    // a chain that carries any.
    if chain.iter().any(|cert| cert.name_constraints) {
        failure = Some(invalid(CertificateError::ApplicationVerificationFailure));
    }
    for cert in chain.iter().rev() {
        if let Err(error) = dates(cert, now) {
            failure = Some(error);
        }
    }
    failure.map_or(Ok(()), Err)
}

/// Node's `tls.checkServerIdentity`: an address matches only an IP address
/// alternative name; a host name matches the DNS alternative names, or the
/// subject's common names when there are none.
fn identity(parsed: &Parsed<'_>, server_name: &ServerName<'_>) -> Result<(), Error> {
    let mut dns = Vec::new();
    let mut addresses = Vec::new();
    let mut names = parsed.alt_names.unwrap_or_default();
    while let Some((tag, value, used)) = element(names) {
        names = &names[used..];
        match (tag, value.len()) {
            (0x82, _) => dns.push(String::from_utf8_lossy(value).into_owned()),
            (0x87, 4) => addresses.push(std::net::IpAddr::from(<[u8; 4]>::try_from(value).unwrap_or_default())),
            (0x87, 16) => addresses.push(std::net::IpAddr::from(<[u8; 16]>::try_from(value).unwrap_or_default())),
            _ => {}
        }
    }
    let valid = match server_name {
        ServerName::IpAddress(address) => addresses.contains(&std::net::IpAddr::from(address.clone())),
        ServerName::DnsName(name) => {
            let host = split_host(name.as_ref());
            if dns.is_empty() {
                common_names(parsed.subject).iter().any(|pattern| matches(&host, pattern))
            } else {
                dns.iter().any(|pattern| matches(&host, pattern))
            }
        }
        _ => false,
    };
    if valid {
        Ok(())
    } else {
        Err(invalid(CertificateError::NotValidForName))
    }
}

fn common_names(rdns: &[u8]) -> Vec<String> {
    let mut found = Vec::new();
    let mut rest = rdns;
    while let Some((0x31, set, used)) = element(rest) {
        rest = &rest[used..];
        let mut members = set;
        while let Some((0x30, attribute, member_used)) = element(members) {
            members = &members[member_used..];
            let Some((0x06, oid, oid_used)) = element(attribute) else { continue };
            let Some((tag, value, _)) = element(&attribute[oid_used..]) else { continue };
            if oid != COMMON_NAME {
                continue;
            }
            found.push(match tag {
                0x1e => char::decode_utf16(value.chunks_exact(2).map(|pair| u16::from_be_bytes([pair[0], pair[1]]))).map(|c| c.unwrap_or('\u{fffd}')).collect(),
                0x1c => value.chunks_exact(4).map(|quad| char::from_u32(u32::from_be_bytes([quad[0], quad[1], quad[2], quad[3]])).unwrap_or('\u{fffd}')).collect(),
                0x14 => value.iter().map(|byte| char::from(*byte)).collect(),
                _ => String::from_utf8_lossy(value).into_owned(),
            });
        }
    }
    found
}

fn split_host(host: &str) -> Vec<String> {
    host.strip_suffix('.').unwrap_or(host).to_lowercase().split('.').map(str::to_string).collect()
}

/// Node's `check(hostParts, pattern, wildcards = true)`.
fn matches(host: &[String], pattern: &str) -> bool {
    if pattern.is_empty() {
        return false;
    }
    let parts = split_host(pattern);
    if host.len() != parts.len() || parts.iter().any(String::is_empty) {
        return false;
    }
    if parts.iter().any(|part| part.chars().any(|c| !('\u{21}'..='\u{7f}').contains(&c))) {
        return false;
    }
    if (1..host.len()).rev().any(|at| host[at] != parts[at]) {
        return false;
    }
    let (subdomain, wild) = (&host[0], &parts[0]);
    let pieces: Vec<&str> = wild.split('*').collect();
    if pieces.len() == 1 || wild.contains("xn--") {
        return subdomain == wild;
    }
    if pieces.len() > 2 || parts.len() <= 2 {
        return false;
    }
    let (prefix, suffix) = (pieces[0], pieces[1]);
    prefix.len() + suffix.len() <= subdomain.len() && subdomain.starts_with(prefix) && subdomain.ends_with(suffix)
}

#[cfg(test)]
#[path = "server_tests.rs"]
mod tests;
