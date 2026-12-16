use std::time::Duration;

use ring::signature::{Ed25519KeyPair, KeyPair};

use super::super::{element_bytes, listed_verifier, provider};
use super::*;

/// 2027-01-15, inside every certificate's dates below except the expired one.
fn now() -> UnixTime {
    UnixTime::since_unix_epoch(Duration::from_secs(1_800_000_000))
}

fn key(seed: u8) -> Ed25519KeyPair {
    Ed25519KeyPair::from_seed_unchecked(&[seed; 32]).expect("a 32-byte seed")
}

fn name(common: &str) -> Vec<u8> {
    let attribute = element_bytes(0x30, &[element_bytes(0x06, &COMMON_NAME), element_bytes(0x0c, common.as_bytes())].concat());
    element_bytes(0x30, &element_bytes(0x31, &attribute))
}

fn extension(oid: [u8; 3], critical: bool, value: Vec<u8>) -> Vec<u8> {
    let flag = if critical { element_bytes(0x01, &[0xff]) } else { Vec::new() };
    element_bytes(0x30, &[element_bytes(0x06, &oid), flag, element_bytes(0x04, &value)].concat())
}

fn ca_true() -> Vec<u8> {
    extension([0x55, 0x1d, 0x13], true, element_bytes(0x30, &element_bytes(0x01, &[0xff])))
}

fn dns(host: &str) -> Vec<u8> {
    extension([0x55, 0x1d, 0x11], false, element_bytes(0x30, &element_bytes(0x82, host.as_bytes())))
}

fn client_auth() -> Vec<u8> {
    let client = [0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x02];
    extension([0x55, 0x1d, 0x25], false, element_bytes(0x30, &element_bytes(0x06, &client)))
}

fn key_usage(bits: u8) -> Vec<u8> {
    extension([0x55, 0x1d, 0x0f], true, element_bytes(0x03, &[0x00, bits]))
}

/// A v3 Ed25519 certificate, the way `openssl req -x509` lays one out.
fn mint(subject: &str, issuer: &str, own: &Ed25519KeyPair, signer: &Ed25519KeyPair, not_after: &str, extensions: &[Vec<u8>]) -> Vec<u8> {
    let algorithm = element_bytes(0x30, &element_bytes(0x06, &[0x2b, 0x65, 0x70]));
    let spki = element_bytes(0x30, &[algorithm.clone(), element_bytes(0x03, &[&[0u8][..], own.public_key().as_ref()].concat())].concat());
    let validity = element_bytes(0x30, &[element_bytes(0x17, b"200101000000Z"), element_bytes(0x17, not_after.as_bytes())].concat());
    let tbs = element_bytes(
        0x30,
        &[
            element_bytes(0xa0, &element_bytes(0x02, &[2])),
            element_bytes(0x02, &[7]),
            algorithm.clone(),
            name(issuer),
            validity,
            name(subject),
            spki,
            element_bytes(0xa3, &element_bytes(0x30, &extensions.concat())),
        ]
        .concat(),
    );
    let signature = signer.sign(&tbs);
    element_bytes(0x30, &[tbs, algorithm, element_bytes(0x03, &[&[0u8][..], signature.as_ref()].concat())].concat())
}

fn judge(trusted: &[&[u8]], leaf: &[u8], sent: &[&[u8]], host: &str) -> Result<(), Error> {
    let certificates: Vec<CertificateDer<'static>> = trusted.iter().map(|der| CertificateDer::from(der.to_vec())).collect();
    let verifier = listed_verifier(&certificates, false);
    let sent: Vec<CertificateDer<'static>> = sent.iter().map(|der| CertificateDer::from(der.to_vec())).collect();
    let server_name = ServerName::try_from(host.to_string()).expect("a server name");
    verify(&verifier.trust, &CertificateDer::from(leaf.to_vec()), &sent, &server_name, now(), provider().signature_verification_algorithms.all)
}

#[test]
fn a_self_signed_ca_leaf_from_plain_openssl_req_x509_is_trusted_when_listed() {
    // `openssl req -x509 -subj /CN=localhost` writes CA:TRUE and no alternative
    // name: 2.1.346 trusts it from NODE_EXTRA_CA_CERTS and matches the common name.
    let own = key(1);
    let plain = mint("localhost", "localhost", &own, &own, "491231235959Z", &[ca_true()]);
    assert_eq!(judge(&[&plain], &plain, &[], "localhost"), Ok(()));
    let with_name = mint("localhost", "localhost", &own, &own, "491231235959Z", &[ca_true(), dns("localhost")]);
    assert_eq!(judge(&[&with_name], &with_name, &[], "LOCALHOST."), Ok(()));
}

#[test]
fn a_listed_self_signed_ca_leaf_still_needs_the_host_name_dates_and_trust() {
    let own = key(1);
    let other = mint("other.example", "other.example", &own, &own, "491231235959Z", &[ca_true(), dns("other.example")]);
    assert_eq!(judge(&[&other], &other, &[], "localhost"), Err(invalid(CertificateError::NotValidForName)));
    // An alternative DNS name, even a wrong one, leaves the common name unread.
    let named_elsewhere = mint("localhost", "localhost", &own, &own, "491231235959Z", &[ca_true(), dns("other.example")]);
    assert_eq!(judge(&[&named_elsewhere], &named_elsewhere, &[], "localhost"), Err(invalid(CertificateError::NotValidForName)));
    let expired = mint("localhost", "localhost", &own, &own, "210101000000Z", &[ca_true(), dns("localhost")]);
    assert_eq!(judge(&[&expired], &expired, &[], "localhost"), Err(invalid(CertificateError::Expired)));
    let served = mint("localhost", "localhost", &own, &own, "491231235959Z", &[ca_true(), dns("localhost")]);
    let listed = mint("localhost", "localhost", &key(2), &key(2), "491231235959Z", &[ca_true(), dns("localhost")]);
    assert_eq!(code(judge(&[&listed], &served, &[], "localhost")), Some(Unanchored::DepthZeroSelfSignedCert));
}

/// The `Unanchored` code a refusal carries.
fn code(verdict: Result<(), Error>) -> Option<Unanchored> {
    match verdict {
        Err(Error::InvalidCertificate(CertificateError::Other(other))) => other.0.downcast_ref::<Unanchored>().copied(),
        _ => None,
    }
}

#[test]
fn a_chain_that_reaches_no_listed_ca_is_refused_with_boringssl_s_last_error() {
    let (own, root_key, leaf_key) = (key(7), key(8), key(9));
    let listed = mint("Elsewhere", "Elsewhere", &key(10), &key(10), "491231235959Z", &[ca_true()]);
    // A self-signed leaf the list does not hold; a later purpose or date
    // failure overwrites the chain error.
    let lone = mint("localhost", "localhost", &own, &own, "491231235959Z", &[ca_true(), dns("localhost")]);
    assert_eq!(code(judge(&[&listed], &lone, &[], "localhost")), Some(Unanchored::DepthZeroSelfSignedCert));
    let client_only = mint("localhost", "localhost", &own, &own, "491231235959Z", &[ca_true(), dns("localhost"), client_auth()]);
    assert_eq!(judge(&[&listed], &client_only, &[], "localhost"), Err(invalid(CertificateError::InvalidPurpose)));
    let expired = mint("localhost", "localhost", &own, &own, "210101000000Z", &[ca_true(), dns("localhost"), client_auth()]);
    assert_eq!(judge(&[&listed], &expired, &[], "localhost"), Err(invalid(CertificateError::Expired)));
    // A leaf sent with the self-signed CA that issued it.
    let root = mint("Probe CA", "Probe CA", &root_key, &root_key, "491231235959Z", &[ca_true()]);
    let not_a_ca = extension([0x55, 0x1d, 0x13], false, element_bytes(0x30, &[]));
    let leaf = mint("localhost", "Probe CA", &leaf_key, &root_key, "491231235959Z", &[not_a_ca.clone(), dns("localhost")]);
    assert_eq!(code(judge(&[&listed], &leaf, &[&root], "localhost")), Some(Unanchored::SelfSignedCertInChain));
    let ca_leaf = mint("localhost", "Probe CA", &leaf_key, &root_key, "491231235959Z", &[ca_true(), dns("localhost")]);
    assert_eq!(code(judge(&[&listed], &ca_leaf, &[&root], "localhost")), Some(Unanchored::SelfSignedCertInChain));
    let leaf_for_clients = mint("localhost", "Probe CA", &leaf_key, &root_key, "491231235959Z", &[not_a_ca.clone(), dns("localhost"), client_auth()]);
    assert_eq!(judge(&[&listed], &leaf_for_clients, &[&root], "localhost"), Err(invalid(CertificateError::InvalidPurpose)));
    // A lone leaf whose issuer is nowhere: nothing after that is checked, not
    // even its dates, which webpki would report first.
    assert_eq!(code(judge(&[&listed], &leaf, &[], "localhost")), Some(Unanchored::UnableToVerifyLeafSignature));
    let expired_leaf = mint("localhost", "Probe CA", &leaf_key, &root_key, "210101000000Z", &[not_a_ca.clone(), dns("localhost")]);
    assert_eq!(code(judge(&[&listed], &expired_leaf, &[], "localhost")), Some(Unanchored::UnableToVerifyLeafSignature));
    // Under a listed CA the usual answers stay webpki's.
    assert!(matches!(judge(&[&root], &expired_leaf, &[], "localhost"), Err(Error::InvalidCertificate(CertificateError::Expired | CertificateError::ExpiredContext { .. }))));
    assert_eq!(judge(&[&root], &leaf_for_clients, &[], "localhost").map_err(|error| error.to_string().contains("extended key usage")), Err(true));
}

#[test]
fn a_ca_leaf_signed_by_a_listed_ca_is_judged_on_its_chain() {
    let (root_key, leaf_key) = (key(3), key(4));
    let root = mint("Probe CA", "Probe CA", &root_key, &root_key, "491231235959Z", &[ca_true()]);
    let leaf = mint("localhost", "Probe CA", &leaf_key, &root_key, "491231235959Z", &[ca_true()]);
    assert_eq!(judge(&[&root], &leaf, &[], "localhost"), Ok(()));
    // A listed CA under the issuer's name with another key: the signature fails.
    let stranger = mint("Probe CA", "Probe CA", &key(5), &key(5), "491231235959Z", &[ca_true()]);
    assert_eq!(judge(&[&stranger], &leaf, &[], "localhost"), Err(invalid(CertificateError::BadSignature)));
    // A leaf that is not a CA still goes through webpki, and a missing DNS
    // alternative name falls back to the common name there too.
    let not_a_ca = extension([0x55, 0x1d, 0x13], false, element_bytes(0x30, &[]));
    let plain_leaf = mint("localhost", "Probe CA", &leaf_key, &root_key, "491231235959Z", &[not_a_ca]);
    assert_eq!(judge(&[&root], &plain_leaf, &[], "localhost"), Ok(()));
    assert_eq!(judge(&[&root], &plain_leaf, &[], "other.example"), Err(invalid(CertificateError::NotValidForName)));
}

#[test]
fn a_leaf_key_usage_without_digital_signature_is_refused_even_when_listed() {
    let own = key(6);
    let sign_only = mint("localhost", "localhost", &own, &own, "491231235959Z", &[key_usage(0x04), dns("localhost")]);
    assert_eq!(judge(&[&sign_only], &sign_only, &[], "localhost"), Err(Error::General(KEY_USAGE_REFUSED.to_string())));
    let signing = mint("localhost", "localhost", &own, &own, "491231235959Z", &[key_usage(0x84), dns("localhost")]);
    assert_eq!(judge(&[&signing], &signing, &[], "localhost"), Ok(()));
}

#[test]
fn host_names_match_as_node_check_server_identity_matches_them() {
    let host = split_host("a.b.example.com.");
    assert!(matches(&host, "*.b.example.com"));
    assert!(matches(&host, "a*.b.example.com"));
    assert!(!matches(&host, "*.example.com"));
    assert!(!matches(&split_host("example.com"), "*.com"));
    assert!(!matches(&host, "xn--*.b.example.com"));
    assert!(!matches(&host, "a.b..com"));
}
