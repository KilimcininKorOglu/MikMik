use super::*;
use std::cell::Cell;

fn element(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    let length = content.len();
    if length < 0x80 {
        out.push(length as u8);
    } else {
        let bytes: Vec<u8> = length.to_be_bytes().into_iter().skip_while(|byte| *byte == 0).collect();
        out.push(0x80 | bytes.len() as u8);
        out.extend(bytes);
    }
    out.extend_from_slice(content);
    out
}

fn name(common: &str) -> Vec<u8> {
    let attribute = element(0x30, &[element(0x06, &[0x55, 0x04, 0x03]), element(0x0c, common.as_bytes())].concat());
    element(0x30, &element(0x31, &attribute))
}

fn certificate(serial: u8, subject: &str, issuer: &str) -> Vec<u8> {
    let algorithm = element(0x30, &element(0x06, &[0x2b, 0x65, 0x70]));
    let spki = element(0x30, &[algorithm.clone(), element(0x03, &[0u8; 33])].concat());
    let validity = element(0x30, &[element(0x17, b"200101000000Z"), element(0x17, b"491231235959Z")].concat());
    let tbs = element(
        0x30,
        &[element(0xa0, &element(0x02, &[2])), element(0x02, &[serial]), algorithm.clone(), name(issuer), validity, name(subject), spki].concat(),
    );
    element(0x30, &[tbs, algorithm, element(0x03, &[0u8; 65])].concat())
}

struct Fake {
    der: Vec<u8>,
    user: Settings,
    admin: Settings,
    verifies: bool,
}

fn fake(der: Vec<u8>, user: Settings, admin: Settings, verifies: bool) -> Fake {
    Fake { der, user, admin, verifies }
}

fn result(value: i32) -> TrustEntry {
    TrustEntry { result: Some(Some(value)), ..TrustEntry::default() }
}

#[test]
fn the_keychain_gives_the_certificates_its_trust_settings_trust_for_tls() {
    let corporate = certificate(1, "Corp Root", "Corp Root");
    let denied_by_user = certificate(2, "Denied Root", "Denied Root");
    let intermediate = certificate(3, "Corp Issuing", "Corp Root");
    let chained = certificate(4, "Chained", "Public Root");
    let unchained = certificate(5, "Unchained", "Nobody");
    let one_app = certificate(6, "App Root", "App Root");
    let other_policy = certificate(7, "Mail Root", "Mail Root");
    let root_result_on_issued = certificate(8, "Odd", "Corp Root");
    let failed_user = certificate(9, "Failed User", "Failed User");
    let keychain = [
        fake(corporate.clone(), Settings::Missing, Settings::Listed(Vec::new()), false),
        fake(denied_by_user, Settings::Listed(vec![result(RESULT_DENY)]), Settings::Listed(Vec::new()), true),
        fake(intermediate.clone(), Settings::Missing, Settings::Listed(vec![TrustEntry { policy_ssl: Some(true), result: Some(Some(RESULT_TRUST_AS_ROOT)), ..TrustEntry::default() }]), false),
        fake(chained.clone(), Settings::Missing, Settings::Missing, true),
        fake(unchained, Settings::Missing, Settings::Missing, false),
        fake(one_app, Settings::Listed(vec![TrustEntry { application: true, result: Some(Some(RESULT_TRUST_ROOT)), ..TrustEntry::default() }]), Settings::Failed, false),
        fake(other_policy, Settings::Listed(vec![TrustEntry { policy_ssl: Some(false), result: Some(Some(RESULT_TRUST_ROOT)), ..TrustEntry::default() }]), Settings::Failed, false),
        fake(root_result_on_issued, Settings::Listed(vec![result(RESULT_TRUST_ROOT)]), Settings::Failed, false),
        fake(failed_user.clone(), Settings::Failed, Settings::Listed(vec![TrustEntry { policy_string: true, ..result(RESULT_DENY) }, result(RESULT_TRUST_ROOT)]), false),
    ];
    let evaluated = Cell::new(0);
    let roots = keychain_roots(
        &keychain,
        |cert| Some(cert.der.clone()),
        |cert, domain| match domain {
            Domain::User => cert.user.clone(),
            Domain::Admin => cert.admin.clone(),
        },
        |cert| {
            evaluated.set(evaluated.get() + 1);
            cert.verifies
        },
    );
    assert_eq!(roots, vec![corporate, intermediate, chained, failed_user]);
    assert_eq!(evaluated.get(), 4);
}

#[test]
fn a_keychain_certificate_that_does_not_read_is_left_out() {
    let readable = certificate(1, "Root", "Root");
    let keychain = [fake(b"not a certificate".to_vec(), Settings::Listed(Vec::new()), Settings::Missing, true), fake(readable.clone(), Settings::Listed(Vec::new()), Settings::Missing, true)];
    assert_eq!(keychain_roots(&keychain, |cert| Some(cert.der.clone()), |_, _| Settings::Listed(Vec::new()), |_| true), vec![readable]);
    assert!(keychain_roots(&keychain, |_| None, |_, _| Settings::Listed(Vec::new()), |_| true).is_empty());
}

#[test]
fn the_windows_stores_keep_server_authentication_certificates_in_store_order() {
    let opened = std::cell::RefCell::new(Vec::new());
    let roots = windows_roots(|location, name| {
        opened.borrow_mut().push((location, name.to_string()));
        match (location, name) {
            (Location::LocalMachine, "ROOT") => Some(vec![
                (b"machine root".to_vec(), Usage::Any),
                (b"code signing".to_vec(), Usage::Listed(vec!["1.3.6.1.5.5.7.3.3".to_string()])),
                (b"no usage".to_vec(), Usage::Listed(Vec::new())),
                (b"unreadable".to_vec(), Usage::Unreadable),
            ]),
            (Location::CurrentUser, "ROOT") => Some(vec![(b"user root".to_vec(), Usage::Listed(vec!["1.3.6.1.5.5.7.3.1".to_string()]))]),
            (Location::LocalMachineEnterprise, "CA") => Some(vec![(b"enterprise ca".to_vec(), Usage::Listed(vec!["2.5.29.37.0".to_string()]))]),
            (Location::LocalMachine, "TrustedPeople") => Some(vec![(b"pinned server".to_vec(), Usage::Any)]),
            _ => None,
        }
    });
    assert_eq!(roots, vec![b"machine root".to_vec(), b"user root".to_vec(), b"enterprise ca".to_vec(), b"pinned server".to_vec()]);
    let opened = opened.into_inner();
    assert_eq!(opened.len(), 13);
    assert_eq!(opened[4], (Location::CurrentUserGroupPolicy, "ROOT".to_string()));
    assert_eq!(opened[5], (Location::LocalMachine, "CA".to_string()));
    assert!(!opened.iter().any(|(location, name)| *location == Location::CurrentUser && name == "TrustedPeople"));
}
