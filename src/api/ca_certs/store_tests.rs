use super::*;
use ring::signature::{Ed25519KeyPair, KeyPair};
use tokio_rustls::rustls::pki_types::PrivatePkcs8KeyDer;

#[test]
fn node_inspector_options_do_not_change_startup_trust_stores() {
    let mut log = Vec::new();
    assert_eq!(stores_in(None, Some("--inspect"), &mut log), DEFAULT_STORES);
    assert_eq!(stores_in(None, Some("--inspect=127.0.0.1:9229 --use-system-ca"), &mut log), ["system"]);
    assert!(log.is_empty());
}

const X: u8 = 1;
const Y: u8 = 2;
const LEAF: u8 = 3;

fn key_pair(seed: u8) -> Ed25519KeyPair {
    Ed25519KeyPair::from_seed_unchecked(&[seed; 32]).expect("a 32-byte seed")
}

fn name(common: &str, utf8: bool) -> Vec<u8> {
    let attribute = element_bytes(0x30, &[element_bytes(0x06, &[0x55, 0x04, 0x03]), element_bytes(if utf8 { 0x0c } else { 0x13 }, common.as_bytes())].concat());
    element_bytes(0x30, &element_bytes(0x31, &attribute))
}

fn extension(oid: [u8; 3], critical: bool, value: Vec<u8>) -> Vec<u8> {
    let flag = if critical { element_bytes(0x01, &[0xff]) } else { Vec::new() };
    element_bytes(0x30, &[element_bytes(0x06, &oid), flag, element_bytes(0x04, &value)].concat())
}

struct Mint<'a> {
    serial: u8,
    subject: Vec<u8>,
    issuer: Vec<u8>,
    key: &'a Ed25519KeyPair,
    signer: &'a Ed25519KeyPair,
    ca: bool,
    key_id: Option<u8>,
    authority: Option<(u8, Option<u8>)>,
    loopback: bool,
    not_after: &'a str,
}

fn mint(spec: Mint<'_>) -> Vec<u8> {
    let algorithm = element_bytes(0x30, &element_bytes(0x06, &[0x2b, 0x65, 0x70]));
    let spki = element_bytes(0x30, &[algorithm.clone(), element_bytes(0x03, &[&[0u8][..], spec.key.public_key().as_ref()].concat())].concat());
    let validity = element_bytes(0x30, &[element_bytes(0x17, b"200101000000Z"), element_bytes(0x17, spec.not_after.as_bytes())].concat());
    let mut extensions = Vec::new();
    if spec.ca {
        extensions.push(extension([0x55, 0x1d, 0x13], true, element_bytes(0x30, &element_bytes(0x01, &[0xff]))));
    }
    if let Some(id) = spec.key_id {
        extensions.push(extension([0x55, 0x1d, 0x0e], false, element_bytes(0x04, &[id; 20])));
    }
    if let Some((id, serial)) = spec.authority {
        let mut fields = element_bytes(0x80, &[id; 20]);
        if let Some(serial) = serial {
            fields.extend(element_bytes(0x82, &[serial]));
        }
        extensions.push(extension([0x55, 0x1d, 0x23], false, element_bytes(0x30, &fields)));
    }
    if spec.loopback {
        extensions.push(extension([0x55, 0x1d, 0x11], false, element_bytes(0x30, &element_bytes(0x87, &[127, 0, 0, 1]))));
    }
    let tbs = element_bytes(
        0x30,
        &[
            element_bytes(0xa0, &element_bytes(0x02, &[2])),
            element_bytes(0x02, &[spec.serial]),
            algorithm.clone(),
            spec.issuer,
            validity,
            spec.subject,
            spki,
            element_bytes(0xa3, &element_bytes(0x30, &extensions.concat())),
        ]
        .concat(),
    );
    let signature = spec.signer.sign(&tbs);
    element_bytes(0x30, &[tbs, algorithm, element_bytes(0x03, &[&[0u8][..], signature.as_ref()].concat())].concat())
}

struct Loop {
    root_x: Vec<u8>,
    root_y: Vec<u8>,
    cross_x: Vec<u8>,
    cross_y: Vec<u8>,
    leaf: Vec<u8>,
}

impl Loop {
    fn new() -> Loop {
        let (x, y, leaf) = (key_pair(X), key_pair(Y), key_pair(LEAF));
        let root = |serial, common, key: &Ed25519KeyPair, id| {
            mint(Mint { serial, subject: name(common, false), issuer: name(common, false), key, signer: key, ca: true, key_id: Some(id), authority: None, loopback: false, not_after: "491231235959Z" })
        };
        Loop {
            root_x: root(1, "Loop X", &x, 0x11),
            root_y: root(2, "Loop Y", &y, 0x22),
            cross_x: mint(Mint { serial: 3, subject: name("Loop X", true), issuer: name("Loop Y", true), key: &x, signer: &y, ca: true, key_id: Some(0x11), authority: Some((0x22, None)), loopback: false, not_after: "451231235959Z" }),
            cross_y: mint(Mint { serial: 4, subject: name("Loop Y", true), issuer: name("Loop X", true), key: &y, signer: &x, ca: true, key_id: Some(0x22), authority: Some((0x11, None)), loopback: false, not_after: "451231235959Z" }),
            leaf: mint(Mint { serial: 5, subject: name("Leaf", true), issuer: name("Loop X", true), key: &leaf, signer: &x, ca: false, key_id: None, authority: Some((0x11, Some(3))), loopback: true, not_after: "441231235959Z" }),
        }
    }
}

fn sources(system: Vec<Vec<u8>>, served: Vec<Arc<Cert>>) -> Sources {
    Sources { stores: vec!["system"], system, extra_path: None, extra: None, served, client_cert: false, keep_loops: false, keep_self_named: false, now: now_ms() }
}

fn lines(log: &[(&'static str, String)]) -> Vec<String> {
    log.iter().map(|(_, line)| line.clone()).collect()
}

#[test]
fn cross_certificates_that_certify_each_other_beside_their_roots_are_dropped() {
    let fixture = Loop::new();
    let system = vec![fixture.root_x.clone(), fixture.root_y.clone(), fixture.cross_x.clone(), fixture.cross_y.clone()];
    let mut log = Vec::new();
    let built = build(sources(system.clone(), Vec::new()), &mut log);
    assert_eq!(built.listed, [fixture.root_x.clone(), fixture.root_y.clone()]);
    let judged = built.judged.as_ref().expect("judged");
    assert_eq!((judged.looping.len(), judged.dropped.len(), judged.unsigned.len()), (2, 2, 0));
    assert!(
        lines(&log).contains(&"CA certs: Dropped 2 cross-certificate(s) from system store that certify each other in a loop beside their root: CN=Loop X; CN=Loop Y".to_string()),
        "{log:?}"
    );
    assert!(lines(&log).contains(&"CA certs: stores=system, extraCertsPath=undefined".to_string()));
    assert!(lines(&log).contains(&"CA certs: Loaded 4 system CA certificates".to_string()));

    for (keep_loops, client_cert) in [(true, false), (false, true)] {
        let mut log = Vec::new();
        let built = build(Sources { keep_loops, client_cert, ..sources(system.clone(), Vec::new()) }, &mut log);
        assert_eq!(built.listed, system);
        assert!(built.judged.is_none());
        assert!(!lines(&log).iter().any(|line| line.contains("cross-certificate")), "{log:?}");
    }
}

#[test]
fn a_cross_certificate_a_server_needs_stays_and_its_partner_goes() {
    let fixture = Loop::new();
    let system = vec![fixture.root_x.clone(), fixture.root_y.clone(), fixture.cross_x.clone(), fixture.cross_y.clone()];
    let served = vec![Cert::from_der(&fixture.leaf).expect("leaf parses")];
    let mut log = Vec::new();
    let built = build(sources(system, served), &mut log);
    assert_eq!(built.listed, [fixture.root_x.clone(), fixture.root_y.clone(), fixture.cross_x.clone()]);
    assert!(lines(&log).contains(&"CA certs: Kept 1 cross-certificate(s) that loop in the system store: a server's certificate chain needs them (the root with the same name and key is not the issuer it names)".to_string()), "{log:?}");
    assert!(lines(&log).iter().any(|line| line.starts_with("CA certs: Dropped 1 cross-certificate(s) from system store") && line.ends_with(": CN=Loop Y")));
    let mut slot = Slot::default();
    settle(&mut slot, &built, &mut log);
    assert_eq!(slot.served.len(), 1);
    assert_eq!(slot.dropped.len(), 1);
    assert!(!slot.signer_missing);
}

#[test]
fn a_cross_certificate_the_extra_file_lists_stays() {
    let fixture = Loop::new();
    let system = vec![fixture.root_x.clone(), fixture.root_y.clone(), fixture.cross_x.clone(), fixture.cross_y.clone()];
    let mut log = Vec::new();
    let built = build(Sources { extra_path: Some("/x.pem".to_string()), extra: Some(pem(&fixture.cross_x)), ..sources(system, Vec::new()) }, &mut log);
    assert_eq!(built.listed, [fixture.root_x.clone(), fixture.root_y.clone(), fixture.cross_x.clone()]);
    let log = lines(&log);
    assert!(log.contains(&"CA certs: Appended extra certificates from NODE_EXTRA_CA_CERTS (/x.pem): all of them were already trusted from the CA store, so each is listed once".to_string()), "{log:?}");
    assert!(log.contains(&"CA certs: Kept 1 cross-certificate(s) that certify each other in a loop in the system store: NODE_EXTRA_CA_CERTS lists them too".to_string()), "{log:?}");
}

#[test]
fn a_server_needing_a_cut_cross_certificate_whose_issuer_is_missing_gets_the_loop_advice() {
    let fixture = Loop::new();
    let system = vec![fixture.root_x.clone(), fixture.cross_x.clone(), fixture.cross_y.clone()];
    let served = vec![Cert::from_der(&fixture.leaf).expect("leaf parses")];
    let mut log = Vec::new();
    let built = build(sources(system, served), &mut log);
    assert!(lines(&log).iter().any(|line| line.starts_with("CA certs: Did not keep 1 cross-certificate(s) that a server's certificate chain names")), "{log:?}");
    assert_eq!(built.listed, [fixture.root_x.clone(), fixture.cross_y.clone()]);
    let mut slot = Slot::default();
    settle(&mut slot, &built, &mut log);
    assert!(slot.signer_missing);
    assert_eq!(log.last().map(|(_, line)| line.as_str()), Some("CA certs: A certificate that a server sent names a cross-certificate this list cut, and no certificate in the store issued that cross-certificate: a certificate error will say that its root is missing"));
    let text = signer_missing_text("UNABLE_TO_GET_ISSUER_CERT_LOCALLY", false);
    assert!(text.starts_with("Unable to connect to API: SSL certificate verification failed (UNABLE_TO_GET_ISSUER_CERT_LOCALLY). A server's chain runs through a cross-certificate"));
    assert!(text.ends_with("add it to the system certificate store \u{b7} see https://code.claude.com/docs/en/network-config"));
}

#[test]
fn the_cert_store_names_its_sources_in_order() {
    let mut log = Vec::new();
    assert_eq!(stores_in(Some("system, Bundled,system,bogus"), None, &mut log), ["system", "bundled"]);
    assert_eq!(lines(&log), ["CA certs: unrecognized CLAUDE_CODE_CERT_STORE source 'bogus', ignoring"]);
    assert_eq!(stores_in(Some("bogus"), None, &mut Vec::new()), ["bundled", "system"]);
    assert_eq!(stores_in(None, None, &mut Vec::new()), ["bundled", "system"]);
    assert_eq!(stores_in(None, Some("--max-old-space-size=8192 --use-system-ca"), &mut Vec::new()), ["system"]);
    assert_eq!(stores_in(Some("bundled"), Some("--use-openssl-ca"), &mut Vec::new()), ["bundled"]);
}

fn pkcs8(seed: u8) -> Vec<u8> {
    let mut der = vec![0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20];
    der.extend([seed; 32]);
    der
}

pub(crate) fn loopback_tls() -> (CertificateDer<'static>, Vec<u8>, tokio_rustls::TlsAcceptor) {
    let root = key_pair(X);
    let ca = mint(Mint {
        serial: 1, subject: name("Local CA", true), issuer: name("Local CA", true), key: &root, signer: &root,
        ca: true, key_id: Some(X), authority: None, loopback: false, not_after: "491231235959Z",
    });
    let leaf = mint(Mint {
        serial: 2, subject: name("Gateway", true), issuer: name("Local CA", true), key: &key_pair(LEAF), signer: &root,
        ca: false, key_id: None, authority: Some((X, None)), loopback: true, not_after: "441231235959Z",
    });
    let server = rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![CertificateDer::from(leaf.clone())], PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pkcs8(LEAF))))
        .unwrap();
    (ca.into(), leaf, tokio_rustls::TlsAcceptor::from(Arc::new(server)))
}

#[tokio::test]
async fn a_refused_server_gets_the_cross_certificate_its_chain_names_back() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let fixture = Loop::new();
    let dir = std::env::temp_dir().join(format!("ca-store-loop-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("system.pem");
    std::fs::write(&file, [&fixture.root_x, &fixture.root_y, &fixture.cross_x, &fixture.cross_y].iter().map(|der| pem(der)).collect::<String>()).unwrap();
    let key = Key {
        store: Some("system".to_string()),
        node_options: None,
        extra: None,
        extra_stamp: None,
        cert_file: Some(file.display().to_string()),
        cert_dir: None,
        platform: false,
        client_cert: false,
        keep_loops: false,
        keep_self_named: false,
    };
    let server = rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![CertificateDer::from(fixture.leaf.clone())], PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pkcs8(LEAF))))
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                if let Ok(mut tls) = acceptor.accept(socket).await {
                    let mut request = [0u8; 4096];
                    let _ = tls.read(&mut request).await;
                    let _ = tls.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok").await;
                    let _ = tls.shutdown().await;
                }
            });
        }
    });
    let client = trusting_with(reqwest::Client::builder().no_proxy(), key.clone()).build().unwrap();
    let url = format!("https://127.0.0.1:{port}/");
    let refused = client.get(&url).send().await.unwrap_err();
    // A lone leaf whose issuer is in no list: BoringSSL's verify result.
    assert_eq!(crate::api::tls_certificate_code(&refused), Some("UNABLE_TO_VERIFY_LEAF_SIGNATURE"), "{refused:?}");
    assert!(read_served_chain_with(&key, &url));
    let answer = client.get(&url).send().await.unwrap();
    assert_eq!(answer.text().await.unwrap(), "ok");
    assert!(!read_served_chain_with(&key, &url));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_served_chain_is_read_only_through_an_https_proxy_family_variable() {
    let env = |pairs: &'static [(&'static str, &'static str)]| move |name: &str| pairs.iter().find(|(key, _)| *key == name).map(|(_, value)| value.to_string());
    let url = "https://api.anthropic.com";
    let (outcome, why) = served_chain_proxy(&env(&[("ALL_PROXY", "http://proxy:3128")]), url).unwrap();
    assert_eq!(outcome, ProxyRead::Unread);
    assert!(why.starts_with("CA certs: Not reading the server's certificates: a proxy variable is set, but none that the read can use. Set https_proxy"));
    assert_eq!(served_chain_proxy(&env(&[("all_proxy", "http://proxy:3128")]), url).map(|(outcome, _)| outcome), Some(ProxyRead::Unread));
    assert_eq!(served_chain_proxy(&env(&[("HTTPS_PROXY", "proxy:3128")]), url).map(|(outcome, _)| outcome), Some(ProxyRead::Unread));
    assert_eq!(served_chain_proxy(&env(&[("HTTPS_PROXY", "http://proxy:3128"), ("ALL_PROXY", "socks5://proxy:1080")]), url), None);
    assert_eq!(served_chain_proxy(&env(&[]), url), None);
    assert_eq!(served_chain_proxy(&env(&[("HTTPS_PROXY", "socks5://proxy:1080")]), url).map(|(outcome, _)| outcome), Some(ProxyRead::Nothing));
    assert_eq!(served_chain_proxy(&env(&[("HTTPS_PROXY", "socks5://proxy:1080"), ("NO_PROXY", ".anthropic.com")]), url), None);
    assert_eq!(served_chain_proxy(&env(&[("HTTPS_PROXY", "socks5://proxy:1080"), ("no_proxy", "anthropic.com")]), url).map(|(outcome, _)| outcome), Some(ProxyRead::Nothing));
    assert_eq!(served_chain_proxy(&env(&[("HTTPS_PROXY", "socks5://proxy:1080"), ("NO_PROXY", "api.anthropic.com:443")]), url), None);
}
