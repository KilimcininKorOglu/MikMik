use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};

use base64::Engine;
use tokio_rustls::rustls;
use tokio_rustls::rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, TrustAnchor, UnixTime};

use super::chain::{self, fingerprint, name_key, name_text, parse, verifies};
use super::{block_bytes, der_prefix, denied_hash, filter, pem_blocks, say_once, sha256, CLI_DENY, DENIED, DENIED_KEYS};

#[path = "server.rs"]
mod server;

pub(crate) use server::Unanchored;

const DEFAULT_STORES: [&str; 2] = ["bundled", "system"];
const SERVED_LIMIT: usize = 8;
const SYSTEM_FILES: [&str; 3] = ["/etc/ssl/cert.pem", "/etc/ssl/certs/ca-certificates.crt", "/etc/pki/tls/certs/ca-bundle.crt"];

pub(crate) struct Cert {
    der: Vec<u8>,
    serial: Vec<u8>,
    key_info: Vec<u8>,
    spki: Vec<u8>,
    subject_text: String,
    issuer_text: String,
    subject_key: String,
    issuer_key: String,
    not_before: Option<i64>,
    not_after: Option<i64>,
    ca: bool,
    key_id: Option<Vec<u8>>,
    authority_key_id: Option<Vec<u8>>,
    authority_issuer: Option<String>,
    authority_serial: Option<Vec<u8>>,
    cert_sign: Option<bool>,
    fingerprint: String,
    bundled: bool,
    /// No extended key usage, or one that lists serverAuth.
    server_auth: bool,
    path_len: Option<u64>,
    name_constraints: bool,
    unknown_critical: bool,
}

impl Cert {
    pub(crate) fn from_der(der: &[u8]) -> Option<Arc<Cert>> {
        let parsed = parse(der)?;
        Some(Arc::new(Cert {
            der: der.to_vec(),
            serial: parsed.serial.to_vec(),
            key_info: parsed.key_info.to_vec(),
            spki: parsed.spki.to_vec(),
            subject_text: name_text(parsed.subject),
            issuer_text: name_text(parsed.issuer),
            subject_key: name_key(parsed.subject),
            issuer_key: name_key(parsed.issuer),
            not_before: parsed.not_before,
            not_after: parsed.not_after,
            ca: parsed.ca,
            key_id: parsed.key_id.map(<[u8]>::to_vec),
            authority_key_id: parsed.authority_key_id.map(<[u8]>::to_vec),
            authority_issuer: parsed.authority_issuer.map(name_key),
            authority_serial: parsed.authority_serial.map(<[u8]>::to_vec),
            cert_sign: parsed.cert_sign,
            fingerprint: fingerprint(der),
            bundled: false,
            server_auth: server::serves(&parsed),
            path_len: parsed.path_len,
            name_constraints: parsed.name_constraints,
            unknown_critical: parsed.unknown_critical,
        }))
    }

    fn bundled(anchor: &TrustAnchor<'_>) -> Arc<Cert> {
        let subject = anchor.subject.as_ref();
        let key_info = anchor.subject_public_key_info.as_ref();
        Arc::new(Cert {
            der: Vec::new(),
            serial: Vec::new(),
            key_info: key_info.to_vec(),
            spki: element_bytes(0x30, key_info),
            subject_text: name_text(subject),
            issuer_text: name_text(subject),
            subject_key: name_key(subject),
            issuer_key: name_key(subject),
            not_before: Some(i64::MIN),
            not_after: Some(i64::MAX),
            ca: true,
            key_id: None,
            authority_key_id: None,
            authority_issuer: None,
            authority_serial: None,
            cert_sign: None,
            fingerprint: String::new(),
            bundled: true,
            server_auth: true,
            path_len: None,
            name_constraints: anchor.name_constraints.is_some(),
            unknown_critical: false,
        })
    }

    fn expired(&self, now: i64) -> bool {
        self.not_after.is_some_and(|at| at <= now)
    }

    fn current(&self, now: i64) -> bool {
        !self.not_before.is_some_and(|at| at > now) && self.not_after.is_some_and(|at| at > now)
    }

    fn issued_by(&self, issuer: &Cert) -> bool {
        if issuer.subject_key != self.issuer_key {
            return false;
        }
        if let (Some(wanted), Some(key_id)) = (&self.authority_key_id, &issuer.key_id) {
            if wanted != key_id {
                return false;
            }
        }
        if !issuer.bundled {
            if self.authority_serial.as_ref().is_some_and(|serial| *serial != issuer.serial) {
                return false;
            }
            if self.authority_issuer.as_ref().is_some_and(|name| *name != issuer.issuer_key) {
                return false;
            }
        }
        issuer.cert_sign != Some(false)
    }

    fn signed_by(&self, key: &Cert) -> bool {
        !self.bundled && parse(&self.der).is_some_and(|parsed| verifies(&parsed, &key.key_info))
    }

    fn self_signed(&self) -> bool {
        self.bundled || (self.issued_by(self) && self.signed_by(self))
    }
}

fn element_bytes(tag: u8, content: &[u8]) -> Vec<u8> {
    let length = content.len();
    let mut out = vec![tag];
    match length {
        0..=0x7f => out.push(length as u8),
        0x80..=0xff => out.extend([0x81, length as u8]),
        0x100..=0xffff => out.extend([0x82, (length >> 8) as u8, length as u8]),
        _ => out.extend([0x83, (length >> 16) as u8, (length >> 8) as u8, length as u8]),
    }
    out.extend_from_slice(content);
    out
}

fn pem(der: &[u8]) -> String {
    let body = base64::engine::general_purpose::STANDARD.encode(der);
    let lines: Vec<&str> = body.as_bytes().chunks(64).map(|chunk| std::str::from_utf8(chunk).unwrap_or_default()).collect();
    format!("-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n", lines.join("\n"))
}

fn ders(text: &str) -> Vec<Vec<u8>> {
    pem_blocks(text)
        .into_iter()
        .filter_map(|(start, end)| {
            let bytes = block_bytes(&text[start..end]);
            der_prefix(&bytes).map(<[u8]>::to_vec)
        })
        .collect()
}

#[derive(Clone)]
struct Pair {
    cross: Arc<Cert>,
    root: Arc<Cert>,
}

fn needs(served: &Cert, pair: &Pair) -> bool {
    served.issuer_key == pair.cross.subject_key && served.issued_by(&pair.cross) && !served.issued_by(&pair.root) && served.signed_by(&pair.cross)
}

fn reach(from: usize, edges: &[Vec<usize>]) -> HashSet<usize> {
    let mut seen = HashSet::new();
    let mut todo = edges[from].clone();
    while let Some(next) = todo.pop() {
        if seen.insert(next) {
            todo.extend(&edges[next]);
        }
    }
    seen
}

#[derive(Clone, Default)]
struct Judged {
    looping: Vec<Pair>,
    dropped: Vec<Pair>,
    unsigned: Vec<Pair>,
}

struct Entry {
    der: Vec<u8>,
    cert: Option<Arc<Cert>>,
    cross: bool,
}

struct Loops {
    keep: Vec<bool>,
    judged: Option<Judged>,
}

fn judge_loops(list: &[Entry], extra: &[Option<Arc<Cert>>], served: &[Arc<Cert>], now: i64, log: &mut Vec<(&'static str, String)>) -> Loops {
    let all = || Loops { keep: vec![true; list.len()], judged: None };
    let crosses: Vec<usize> = (0..list.len()).filter(|&index| list[index].cross && list[index].cert.is_some()).collect();
    let cert = |index: usize| list[index].cert.clone().expect("crosses parse");
    let position: HashMap<usize, usize> = crosses.iter().enumerate().map(|(at, &index)| (index, at)).collect();
    let mut by_subject: HashMap<&str, Vec<usize>> = HashMap::new();
    for &index in &crosses {
        by_subject.entry(list[index].cert.as_ref().expect("crosses parse").subject_key.as_str()).or_default().push(index);
    }
    let edges: Vec<Vec<usize>> = crosses
        .iter()
        .map(|&index| {
            let child = cert(index);
            by_subject
                .get(child.issuer_key.as_str())
                .map(|issuers| issuers.iter().copied().filter(|&issuer| issuer != index && !cert(issuer).expired(now) && child.issued_by(&cert(issuer))).map(|issuer| position[&issuer]).collect())
                .unwrap_or_default()
        })
        .collect();
    let looping_crosses: Vec<usize> = crosses.iter().copied().filter(|&index| !cert(index).subject_text.is_empty() && reach(position[&index], &edges).contains(&position[&index])).collect();
    if looping_crosses.is_empty() {
        return Loops { keep: vec![true; list.len()], judged: Some(Judged::default()) };
    }
    let others: Vec<Arc<Cert>> = match (0..list.len()).filter(|index| !position.contains_key(index)).map(|index| list[index].cert.clone()).collect::<Option<Vec<_>>>() {
        Some(others) => others,
        None => {
            log.push(("DEBUG", "CA certs: Left cross-certificates that loop in the system store: a certificate in the CA list does not parse".to_string()));
            return all();
        }
    };
    let Some(extra) = extra.iter().cloned().collect::<Option<Vec<_>>>() else {
        log.push(("DEBUG", "CA certs: Left cross-certificates that loop in the system store: a certificate in the CA list does not parse".to_string()));
        return all();
    };
    let everything: Vec<Arc<Cert>> = others.iter().chain(&extra).cloned().chain(crosses.iter().map(|&index| cert(index))).collect();
    let mut looping = Vec::new();
    let mut dropped: Vec<usize> = Vec::new();
    let mut needed: Vec<usize> = Vec::new();
    for &index in &looping_crosses {
        let cross = cert(index);
        let root = others.iter().find(|root| {
            root.subject_text == cross.subject_text
                && root.ca
                && root.not_before.is_some_and(|at| at <= now)
                && root.not_after.is_some_and(|at| at > now)
                && matches!((root.not_after, cross.not_after), (Some(root_ends), Some(cross_ends)) if root_ends >= cross_ends)
                && root.spki == cross.spki
                && (root.key_id.is_none() || (cross.key_id.is_some() && root.key_id == cross.key_id))
                && root.self_signed()
        });
        let Some(root) = root else { continue };
        let pair = Pair { cross: cross.clone(), root: root.clone() };
        looping.push(pair.clone());
        let depends = everything.iter().any(|other| !Arc::ptr_eq(other, &cross) && other.issuer_key == cross.subject_key && other.issued_by(&cross) && !other.issued_by(root));
        if !depends {
            if served.iter().any(|served| needs(served, &pair)) {
                needed.push(index);
            } else {
                dropped.push(index);
            }
        }
    }
    let listed: HashSet<&str> = extra.iter().map(|cert| cert.fingerprint.as_str()).collect();
    let (mut kept_for_servers, mut held_back) = (0, 0);
    if !needed.is_empty() {
        let mut members: Vec<Arc<Cert>> = crosses
            .iter()
            .copied()
            .filter(|index| !needed.contains(index) && (!dropped.contains(index) || listed.contains(cert(*index).fingerprint.as_str())))
            .map(cert)
            .collect();
        members.extend(extra.iter().filter(|cert| !cert.issued_by(cert)).cloned());
        let first_needed = members.len();
        members.extend(needed.iter().map(|&index| cert(index)));
        let member_edges: Vec<Vec<usize>> = members
            .iter()
            .enumerate()
            .map(|(at, child)| {
                (0..members.len())
                    .filter(|&other| other != at && !members[other].expired(now) && members[other].subject_key == child.issuer_key && child.issued_by(&members[other]))
                    .collect()
            })
            .collect();
        for (offset, &index) in needed.iter().enumerate() {
            let at = first_needed + offset;
            let ancestors = reach(at, &member_edges);
            if (0..members.len()).any(|other| other != at && ancestors.contains(&other) && reach(other, &member_edges).contains(&at)) {
                held_back += 1;
                dropped.push(index);
            } else {
                kept_for_servers += 1;
            }
        }
    }
    if held_back > 0 {
        log.push(("DEBUG", format!("CA certs: Did not keep {held_back} cross-certificate(s) that a server's certificate chain names: another member of the same loop stays in the list or is also named by a server's certificate, and keeping both would bring the loop back. A server that sends the named cross-certificate itself, after its issuing CA, needs no copy of it in this list.")));
    }
    if kept_for_servers > 0 {
        log.push(("DEBUG", format!("CA certs: Kept {kept_for_servers} cross-certificate(s) that loop in the system store: a server's certificate chain needs them (the root with the same name and key is not the issuer it names)")));
    }
    let gone: Vec<usize> = dropped.iter().copied().filter(|&index| !listed.contains(cert(index).fingerprint.as_str())).collect();
    let unsigned: Vec<Pair> = looping
        .iter()
        .filter(|pair| {
            !others.iter().chain(crosses.iter().filter(|index| !looping_crosses.contains(index)).map(|&index| list[index].cert.as_ref().expect("crosses parse"))).any(|issuer| {
                issuer.subject_key == pair.cross.issuer_key && pair.cross.issued_by(issuer) && pair.cross.signed_by(issuer)
            })
        })
        .cloned()
        .collect();
    let is_gone = |pair: &&Pair| gone.iter().any(|&index| Arc::ptr_eq(&cert(index), &pair.cross));
    let judged = Judged { dropped: looping.iter().filter(is_gone).cloned().collect(), looping, unsigned };
    if dropped.is_empty() {
        return Loops { keep: vec![true; list.len()], judged: Some(judged) };
    }
    if gone.len() < dropped.len() {
        log.push(("DEBUG", format!("CA certs: Kept {} cross-certificate(s) that certify each other in a loop in the system store: NODE_EXTRA_CA_CERTS lists them too", dropped.len() - gone.len())));
    }
    if !gone.is_empty() {
        let subjects: Vec<String> = gone.iter().map(|&index| cert(index).subject_text.replace('\n', ", ")).collect();
        log.push(("DEBUG", format!("CA certs: Dropped {} cross-certificate(s) from system store that certify each other in a loop beside their root: {}", gone.len(), subjects.join("; "))));
    }
    Loops { keep: (0..list.len()).map(|index| !gone.contains(&index)).collect(), judged: Some(judged) }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Key {
    store: Option<String>,
    node_options: Option<String>,
    extra: Option<String>,
    extra_stamp: Option<(u64, std::time::SystemTime)>,
    cert_file: Option<String>,
    cert_dir: Option<String>,
    platform: bool,
    client_cert: bool,
    keep_loops: bool,
    keep_self_named: bool,
}

impl Key {
    pub(crate) fn now() -> Key {
        let var = |name: &str| crate::runtime_env::var(name).ok();
        Key {
            store: crate::env_registry::env_str("CLAUDE_CODE_CERT_STORE"),
            node_options: var("NODE_OPTIONS"),
            extra: crate::env_registry::env_str("NODE_EXTRA_CA_CERTS"),
            extra_stamp: crate::env_registry::env_str("NODE_EXTRA_CA_CERTS")
                .and_then(|path| std::fs::metadata(path).ok())
                .and_then(|meta| Some((meta.len(), meta.modified().ok()?))),
            cert_file: (!PLATFORM_STORE).then(|| var("SSL_CERT_FILE")).flatten().filter(|path| !path.is_empty()),
            cert_dir: (!PLATFORM_STORE).then(|| var("SSL_CERT_DIR")).flatten().filter(|path| !path.is_empty()),
            platform: PLATFORM_STORE,
            client_cert: crate::env_registry::env_str("CLAUDE_CODE_CLIENT_CERT").is_some(),
            keep_loops: crate::env_registry::env_bool("CLAUDE_CODE_DISABLE_LOOPED_CROSS_CERT_DROP"),
            keep_self_named: crate::env_registry::env_bool("CLAUDE_CODE_DISABLE_SELF_NAMED_CERT_DROP"),
        }
    }
}

const PLATFORM_STORE: bool = cfg!(any(target_os = "macos", windows)) && !cfg!(test);

fn stores_in(store: Option<&str>, node_options: Option<&str>, log: &mut Vec<(&'static str, String)>) -> Vec<&'static str> {
    if let Some(raw) = store.filter(|raw| !raw.is_empty()) {
        let mut stores = Vec::new();
        for entry in raw.split(',') {
            let name = entry.trim().to_lowercase();
            match name.as_str() {
                "bundled" | "system" => {
                    let name = if name == "bundled" { "bundled" } else { "system" };
                    if !stores.contains(&name) {
                        stores.push(name);
                    }
                }
                "" => {}
                _ => log.push(("WARN", format!("CA certs: unrecognized CLAUDE_CODE_CERT_STORE source '{name}', ignoring"))),
            }
        }
        return if stores.is_empty() { DEFAULT_STORES.to_vec() } else { stores };
    }
    if node_options.is_some_and(|options| options.split_whitespace().any(|flag| flag == "--use-system-ca" || flag == "--use-openssl-ca")) {
        return vec!["system"];
    }
    DEFAULT_STORES.to_vec()
}

fn system_store(key: &Key) -> Vec<Vec<u8>> {
    if key.platform {
        #[cfg(any(target_os = "macos", windows))]
        return super::system::platform_roots();
    }
    let mut found: Vec<Vec<u8>> = Vec::new();
    let files: Vec<String> = match &key.cert_file {
        Some(file) => vec![file.clone()],
        None => SYSTEM_FILES.iter().map(|file| (*file).to_string()).collect(),
    };
    for file in files {
        if let Ok(text) = std::fs::read(&file) {
            found.extend(ders(&String::from_utf8_lossy(&text)));
            break;
        }
    }
    for dir in key.cert_dir.iter().flat_map(|dirs| dirs.split(':')).filter(|dir| !dir.is_empty()) {
        let Ok(entries) = std::fs::read_dir(dir) else { continue };
        let mut paths: Vec<std::path::PathBuf> = entries.filter_map(|entry| entry.ok().map(|entry| entry.path())).collect();
        paths.sort();
        for path in paths {
            if let Ok(text) = std::fs::read(&path) {
                found.extend(ders(&String::from_utf8_lossy(&text)));
            }
        }
    }
    let mut seen = HashSet::new();
    found.retain(|der| seen.insert(sha256(der)));
    found
}

struct Sources {
    stores: Vec<&'static str>,
    system: Vec<Vec<u8>>,
    extra_path: Option<String>,
    extra: Option<String>,
    served: Vec<Arc<Cert>>,
    client_cert: bool,
    keep_loops: bool,
    keep_self_named: bool,
    now: i64,
}

pub(crate) struct Built {
    trust: server::Trust,
    #[cfg_attr(not(test), allow(dead_code))]
    listed: Vec<Vec<u8>>,
    judged: Option<Judged>,
    served: Vec<Arc<Cert>>,
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    rustls::crypto::CryptoProvider::get_default().cloned().unwrap_or_else(|| Arc::new(rustls::crypto::ring::default_provider()))
}

fn build(sources: Sources, log: &mut Vec<(&'static str, String)>) -> Built {
    let Sources { stores, system, extra_path, extra, served, client_cert, keep_loops, keep_self_named, now } = sources;
    let wants_bundled = stores.contains(&"bundled");
    let wants_system = stores.contains(&"system");
    log.push(("DEBUG", format!("CA certs: stores={}, extraCertsPath={}", stores.join(","), extra_path.as_deref().unwrap_or("undefined"))));
    let mut bundled: Vec<&'static TrustAnchor<'static>> = Vec::new();
    let mut entries: Vec<Entry> = Vec::new();
    let add_bundled = |bundled: &mut Vec<&'static TrustAnchor<'static>>, log: &mut Vec<(&'static str, String)>| {
        for anchor in webpki_roots::TLS_SERVER_ROOTS {
            let key = sha256(&element_bytes(0x30, anchor.subject_public_key_info.as_ref()));
            if let Some((certificate, _)) = DENIED.iter().find(|(_, denied)| *denied == key) {
                log.push(("DEBUG", format!("CA certs: Dropped blocked certificate {certificate} from bundled")));
            } else if DENIED_KEYS.contains(&key.as_str()) {
                log.push(("DEBUG", format!("CA certs: Dropped blocked certificate {key} from bundled")));
            } else {
                bundled.push(anchor);
            }
        }
    };
    if wants_bundled {
        add_bundled(&mut bundled, log);
        log.push(("DEBUG", format!("CA certs: Loaded {} bundled root certificates", webpki_roots::TLS_SERVER_ROOTS.len())));
    }
    let mut why_empty = "every certificate in the system CA store is expired or on the deny list";
    if wants_system {
        if system.is_empty() {
            log.push(("DEBUG", "CA certs: system store returned empty".to_string()));
            why_empty = "the system CA store is empty: check that this process can read its CA files (SSL_CERT_FILE, SSL_CERT_DIR, or the system's default paths)";
            if !wants_bundled {
                add_bundled(&mut bundled, log);
            }
        } else {
            let mut expired = 0;
            for der in system {
                let cert = Cert::from_der(&der);
                if cert.as_ref().is_some_and(|cert| cert.expired(now)) {
                    expired += 1;
                    continue;
                }
                let cross = cert.as_ref().is_some_and(|cert| !cert.issued_by(cert) && !(cert.subject_text == cert.issuer_text && cert.signed_by(cert)));
                entries.push(Entry { der, cert, cross });
            }
            if expired > 0 {
                log.push(("DEBUG", format!("CA certs: Dropped {expired} expired certificate(s) from system store")));
            }
            log.push(("DEBUG", format!("CA certs: Loaded {} system CA certificates", entries.len())));
            entries.retain(|entry| match denied_hash(&entry.der, &CLI_DENY) {
                Some(hash) => {
                    log.push(("DEBUG", format!("CA certs: Dropped blocked certificate {hash} from system")));
                    false
                }
                None => true,
            });
        }
    }
    let bundled_anchors: Vec<Arc<Cert>> = bundled.iter().map(|anchor| Cert::bundled(anchor)).collect();
    if bundled.is_empty() && entries.is_empty() {
        log.push(("ERROR", format!("CA certs: No certificate authority to trust: CLAUDE_CODE_CERT_STORE=system (or NODE_OPTIONS --use-system-ca or --use-openssl-ca) leaves out the runtime's bundled roots, and {why_empty}. NODE_EXTRA_CA_CERTS only adds to the store; it does not count on its own.")));
    }
    // `NODE_EXTRA_CA_CERTS`: appended unless the store already holds every
    // certificate in it.
    let mut appended: Vec<Vec<u8>> = Vec::new();
    let mut extra_texts: Vec<String> = Vec::new();
    if let (Some(path), Some(text)) = (&extra_path, &extra) {
        let held: HashSet<String> = entries.iter().map(|entry| sha256(&entry.der)).collect();
        let blocks = ders(text);
        let all_held = !blocks.is_empty() && blocks.iter().all(|der| held.contains(&sha256(der)));
        if all_held {
            extra_texts.push(text.clone());
            log.push(("DEBUG", format!("CA certs: Appended extra certificates from NODE_EXTRA_CA_CERTS ({path}): all of them were already trusted from the CA store, so each is listed once")));
        } else {
            let filtered = filter(text, "NODE_EXTRA_CA_CERTS", &CLI_DENY);
            log.extend(filtered.log.iter().map(|line| ("DEBUG", line.clone())));
            let key = sha256(text.as_bytes());
            if filtered.unreadable {
                say_once("block", &key, super::unreadable_block_notice());
            }
            if filtered.nested {
                say_once("nested", &key, super::NESTED_NOTICE);
            }
            appended = ders(&filtered.text);
            if !appended.is_empty() {
                extra_texts.push(filtered.text);
                log.push(("DEBUG", format!("CA certs: Appended extra certificates from NODE_EXTRA_CA_CERTS ({path})")));
            } else {
                log.push(("DEBUG", format!("CA certs: Nothing from NODE_EXTRA_CA_CERTS ({path}) is left to append")));
            }
        }
    }
    let served: Vec<Arc<Cert>> = served.into_iter().filter(|cert| cert.current(now)).collect();
    let mut list: Vec<Entry> = bundled_anchors.iter().map(|anchor| Entry { der: Vec::new(), cert: Some(anchor.clone()), cross: false }).collect();
    list.extend(entries);
    let loops = if client_cert || keep_loops {
        Loops { keep: vec![true; list.len()], judged: None }
    } else {
        let extra_certs: Vec<Option<Arc<Cert>>> = extra_texts.iter().flat_map(|text| ders(text)).map(|der| Cert::from_der(&der)).collect();
        judge_loops(&list, &extra_certs, &served, now, log)
    };
    let mut text = String::new();
    for (entry, keep) in list.iter().zip(&loops.keep) {
        if !keep {
            continue;
        }
        if !entry.cert.as_ref().is_some_and(|cert| cert.bundled) {
            text.push_str(&pem(&entry.der));
        }
    }
    let system_end = text.len();
    for der in &appended {
        text.push_str(&pem(der));
    }
    let listed_text = if client_cert {
        text
    } else {
        let dropped = chain::drop_unchained(&text, keep_self_named);
        log.extend(dropped.log.iter().map(|line| (if line.starts_with("CA certs: Dropped the certificate") { "ERROR" } else if line.contains("_DROP is set") { "WARN" } else { "DEBUG" }, line.clone())));
        let from_file: HashSet<String> = ders(&text[system_end..]).iter().map(|der| fingerprint(der)).collect();
        for print in dropped.self_named.iter().filter(|print| from_file.contains(*print)) {
            say_once("selfNamed", print, &chain::self_named_notice(print));
        }
        dropped.text
    };
    let mut seen = HashSet::new();
    let listed: Vec<Vec<u8>> = ders(&listed_text).into_iter().filter(|der| seen.insert(sha256(der))).collect();
    let mut roots = rustls::RootCertStore::empty();
    let mut trusted: Vec<Arc<Cert>> = Vec::new();
    for ((anchor, cert), _) in bundled.iter().zip(&bundled_anchors).zip(&loops.keep).filter(|(_, keep)| **keep) {
        roots.extend([(*anchor).clone()]);
        trusted.push(cert.clone());
    }
    for der in &listed {
        let _ = roots.add(CertificateDer::from(der.clone()));
        trusted.extend(Cert::from_der(der));
    }
    Built { trust: server::Trust::new(roots, trusted), listed, judged: loops.judged, served }
}

/// A verifier over a fixed CA list (certificates, plus the bundled roots when
/// `bundled`) that judges server certificates the way `Trusting` does.
#[derive(Debug)]
pub(crate) struct Listed {
    trust: server::Trust,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

pub(crate) fn listed_verifier(certificates: &[CertificateDer<'_>], bundled: bool) -> Arc<Listed> {
    let mut roots = rustls::RootCertStore::empty();
    let mut trusted: Vec<Arc<Cert>> = Vec::new();
    if bundled {
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        trusted.extend(webpki_roots::TLS_SERVER_ROOTS.iter().map(Cert::bundled));
    }
    for certificate in certificates {
        let _ = roots.add(certificate.clone().into_owned());
        trusted.extend(Cert::from_der(certificate.as_ref()));
    }
    Arc::new(Listed { trust: server::Trust::new(roots, trusted), provider: provider() })
}

impl ServerCertVerifier for Listed {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        server::verify(&self.trust, end_entity, intermediates, server_name, now, self.provider.signature_verification_algorithms.all)?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &rustls::DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &rustls::DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

#[derive(Default)]
struct Slot {
    built: Option<Arc<Built>>,
    generation: u64,
    served: Vec<Arc<Cert>>,
    dropped: Vec<Pair>,
    signer_missing: bool,
    warming: bool,
    reads: HashMap<(u64, String), bool>,
}

#[derive(Default)]
struct State {
    slots: HashMap<Key, Slot>,
    presented: HashMap<String, Vec<Arc<Cert>>>,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(Default::default);

fn lock() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn flush(log: Vec<(&'static str, String)>) {
    for (level, line) in log {
        crate::skills::debug_log_at(level, &line);
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |since| since.as_millis() as i64)
}

fn list_for(key: &Key) -> Arc<Built> {
    let mut log = Vec::new();
    let built = {
        let mut state = lock();
        let slot = state.slots.entry(key.clone()).or_default();
        if let Some(built) = &slot.built {
            return built.clone();
        }
        let extra = key.extra.as_ref().and_then(|path| match std::fs::read(path) {
            Ok(bytes) => Some(String::from_utf8_lossy(&bytes).into_owned()),
            Err(error) => {
                log.push(("ERROR", format!("CA certs: Failed to read NODE_EXTRA_CA_CERTS file ({path}): {error}")));
                None
            }
        });
        let stores = stores_in(key.store.as_deref(), key.node_options.as_deref(), &mut log);
        let system = if stores.contains(&"system") { system_store(key) } else { Vec::new() };
        let sources = Sources {
            stores,
            system,
            extra_path: key.extra.clone(),
            extra,
            served: slot.served.clone(),
            client_cert: key.client_cert,
            keep_loops: key.keep_loops,
            keep_self_named: key.keep_self_named,
            now: now_ms(),
        };
        let built = Arc::new(build(sources, &mut log));
        settle(slot, &built, &mut log);
        slot.built = Some(built.clone());
        built
    };
    flush(log);
    built
}

fn settle(slot: &mut Slot, built: &Built, log: &mut Vec<(&'static str, String)>) {
    match &built.judged {
        Some(judged) => {
            slot.dropped = judged.dropped.clone();
            slot.served = built.served.iter().filter(|served| judged.looping.iter().any(|pair| needs(served, pair))).cloned().collect();
            slot.signer_missing = slot.served.iter().any(|served| {
                judged.dropped.iter().any(|pair| judged.unsigned.iter().any(|unsigned| Arc::ptr_eq(&unsigned.cross, &pair.cross)) && needs(served, pair))
            });
            if slot.signer_missing {
                log.push(("DEBUG", "CA certs: A certificate that a server sent names a cross-certificate this list cut, and no certificate in the store issued that cross-certificate: a certificate error will say that its root is missing".to_string()));
            }
        }
        None => {
            slot.dropped.clear();
            slot.signer_missing = false;
        }
    }
}

fn clear(slot: &mut Slot, log: &mut Vec<(&'static str, String)>) {
    slot.built = None;
    slot.generation += 1;
    log.push(("DEBUG", "Cleared CA certificates cache".to_string()));
}

fn worth_reading(slot: &Slot) -> bool {
    slot.dropped.iter().any(|pair| !slot.served.iter().any(|served| needs(served, pair)))
}

fn note_served(slot: &mut Slot, presented: &[Arc<Cert>], now: i64, log: &mut Vec<(&'static str, String)>) -> bool {
    let mut held: HashSet<String> = slot.served.iter().map(|cert| cert.fingerprint.clone()).collect();
    let mut open: Vec<Pair> = slot.dropped.iter().filter(|pair| !slot.served.iter().any(|served| needs(served, pair))).cloned().collect();
    let mut noted: Vec<Arc<Cert>> = Vec::new();
    let mut ignored = 0;
    for cert in presented {
        let Some(at) = open.iter().position(|pair| !held.contains(&cert.fingerprint) && cert.current(now) && needs(cert, pair)) else { continue };
        if slot.served.len() + noted.len() >= SERVED_LIMIT {
            ignored += 1;
            continue;
        }
        open.remove(at);
        held.insert(cert.fingerprint.clone());
        noted.push(cert.clone());
    }
    if ignored > 0 {
        log.push(("DEBUG", format!("CA certs: Ignored {ignored} more certificate(s) that a server sent: {SERVED_LIMIT} are already held to choose among the system store's cross-certificates")));
    }
    if noted.is_empty() {
        return false;
    }
    let count = noted.len();
    slot.served.extend(noted);
    log.push(("DEBUG", format!("CA certs: Noted {count} certificate(s) that a server sent; they only choose which system cross-certificates stay and are not added to the CA list")));
    clear(slot, log);
    true
}

fn record(server_name: &ServerName<'_>, end_entity: &CertificateDer<'_>, intermediates: &[CertificateDer<'_>]) {
    let host = match server_name {
        ServerName::DnsName(name) => name.as_ref().to_ascii_lowercase(),
        ServerName::IpAddress(address) => std::net::IpAddr::from(address.clone()).to_string(),
        _ => return,
    };
    let mut seen = HashSet::new();
    let mut chain = Vec::new();
    for der in std::iter::once(end_entity).chain(intermediates) {
        if chain.len() >= SERVED_LIMIT || !seen.insert(sha256(der.as_ref())) {
            break;
        }
        if let Some(cert) = Cert::from_der(der.as_ref()) {
            chain.push(cert);
        }
    }
    lock().presented.insert(host, chain);
}

#[derive(Debug)]
struct Trusting {
    key: Key,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl ServerCertVerifier for Trusting {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let built = list_for(&self.key);
        let verdict = server::verify(&built.trust, end_entity, intermediates, server_name, now, self.provider.signature_verification_algorithms.all);
        if verdict.is_err() {
            record(server_name, end_entity, intermediates);
        }
        verdict.map(|()| ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &rustls::DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &rustls::DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

fn client_identity() -> Option<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
    use rustls::pki_types::pem::PemObject;
    let pem = crate::api::transport::client_identity_pem()?;
    let chain: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(&pem).filter_map(Result::ok).collect();
    let key = PrivateKeyDer::from_pem_slice(&pem).ok()?;
    (!chain.is_empty()).then_some((chain, key))
}

pub(crate) fn trusting(builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    trusting_with(builder, Key::now())
}

fn trusting_with(builder: reqwest::ClientBuilder, key: Key) -> reqwest::ClientBuilder {
    match config_for(key) {
        Some(config) => builder.use_preconfigured_tls(config),
        None => builder,
    }
}

pub(crate) fn client_config() -> Option<Arc<rustls::ClientConfig>> {
    config_for(Key::now()).map(Arc::new)
}

fn config_for(key: Key) -> Option<rustls::ClientConfig> {
    warm(&key);
    let provider = provider();
    let verifier: Arc<dyn ServerCertVerifier> = Arc::new(Trusting { key, provider: provider.clone() });
    let start = || {
        rustls::ClientConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS12, &rustls::version::TLS13])
            .map(|config| config.dangerous().with_custom_certificate_verifier(verifier.clone()))
    };
    let config = start().ok()?;
    let mut config = match client_identity() {
        Some((chain, key)) => match config.with_client_auth_cert(chain, key) {
            Ok(config) => config,
            Err(_) => start().ok()?.with_no_client_auth(),
        },
        None => config.with_no_client_auth(),
    };
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Some(config)
}

fn warm(key: &Key) {
    if key.extra.is_some() {
        let _ = list_for(key);
        return;
    }
    {
        let mut state = lock();
        let slot = state.slots.entry(key.clone()).or_default();
        if slot.built.is_some() || slot.warming {
            return;
        }
        slot.warming = true;
    }
    let owned = key.clone();
    if std::thread::Builder::new().name("ca-certs".into()).spawn(move || drop(list_for(&owned))).is_err() {
        let _ = list_for(key);
    }
}

pub(crate) fn names_a_missing_issuer(code: &str) -> bool {
    matches!(code, "UNABLE_TO_GET_ISSUER_CERT_LOCALLY" | "UNABLE_TO_VERIFY_LEAF_SIGNATURE" | "UNABLE_TO_GET_ISSUER_CERT")
}

pub(crate) fn read_served_chain(base_url: &str) -> bool {
    read_served_chain_with(&Key::now(), base_url)
}

fn read_served_chain_with(key: &Key, base_url: &str) -> bool {
    if crate::runtime_env::var_os("ANTHROPIC_UNIX_SOCKET").is_some_and(|socket| !socket.is_empty()) {
        return false;
    }
    let Ok(url) = reqwest::Url::parse(base_url) else { return false };
    if url.scheme() != "https" {
        return false;
    }
    let host = url.host_str().unwrap_or_default().trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase();
    let at = format!("{host}:{}", url.port().unwrap_or(443));
    let _ = list_for(key);
    let mut log = Vec::new();
    let read = {
        let mut state = lock();
        let presented = state.presented.remove(&host);
        let slot = state.slots.entry(key.clone()).or_default();
        let generation = slot.generation;
        if !worth_reading(slot) {
            return false;
        }
        if let Some(restored) = slot.reads.get(&(generation, at.clone())) {
            return *restored;
        }
        if let Some((outcome, why)) = served_chain_proxy(&|name| crate::runtime_env::var(name).ok(), base_url) {
            if outcome == ProxyRead::Nothing {
                slot.reads.insert((generation, at.clone()), false);
            }
            drop(state);
            flush(vec![("DEBUG", why.to_string())]);
            return false;
        }
        log.push(("DEBUG", "CA certs: Reading the certificates that the server, or an https:// proxy on the way to it, presents, to see whether the chain needs a system cross-certificate the CA list left out".to_string()));
        match presented {
            None => None,
            Some(presented) => {
                let before = slot.dropped.len();
                let noted = note_served(slot, &presented, now_ms(), &mut log);
                if !noted {
                    slot.reads.insert((generation, at.clone()), false);
                }
                Some((noted, before, generation))
            }
        }
    };
    flush(log);
    let Some((true, before, generation)) = read else { return false };
    let _ = list_for(key);
    let mut state = lock();
    let slot = state.slots.entry(key.clone()).or_default();
    let restored = slot.dropped.len() < before;
    slot.reads.insert((generation, at), restored);
    restored
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProxyRead {
    Unread,
    Nothing,
}

fn served_chain_proxy(get: &dyn Fn(&str) -> Option<String>, base_url: &str) -> Option<(ProxyRead, &'static str)> {
    let set = |name: &str| get(name).filter(|value| !value.is_empty());
    let named = ["https_proxy", "HTTPS_PROXY", "http_proxy", "HTTP_PROXY"].iter().find_map(|name| set(name));
    let usable = named.as_deref().and_then(|value| reqwest::Url::parse(value).ok()).filter(|url| url.host_str().is_some_and(|host| !host.is_empty()));
    let Some(proxy) = usable else {
        let any = named.is_some() || set("ALL_PROXY").is_some() || set("all_proxy").is_some();
        return any.then_some((ProxyRead::Unread, "CA certs: Not reading the server's certificates: a proxy variable is set, but none that the read can use. Set https_proxy, which is read first, to a complete http:// or https:// URL, or try adding the cross-certificate to the NODE_EXTRA_CA_CERTS file"));
    };
    if no_proxy_exempts(get, base_url) || matches!(proxy.scheme(), "http" | "https") {
        return None;
    }
    Some((ProxyRead::Nothing, "CA certs: Not reading the server's certificates through a proxy that is neither http:// nor https://. Try adding the cross-certificate to the NODE_EXTRA_CA_CERTS file"))
}

fn no_proxy_exempts(get: &dyn Fn(&str) -> Option<String>, url: &str) -> bool {
    let lower = get("no_proxy").filter(|value| !value.is_empty());
    let upper = get("NO_PROXY").filter(|value| !value.is_empty());
    let list = if lower.as_deref() == Some("*") || upper.as_deref() == Some("*") {
        "*".to_string()
    } else {
        match (lower, upper) {
            (Some(lower), Some(upper)) if lower != upper => format!("{lower},{upper}"),
            (Some(value), _) | (None, Some(value)) => value,
            (None, None) => return false,
        }
    };
    if list == "*" {
        return true;
    }
    let Ok(url) = reqwest::Url::parse(url) else { return false };
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    let secure = matches!(url.scheme(), "https" | "wss");
    let with_port = format!("{host}:{}", url.port().map_or_else(|| if secure { "443".to_string() } else { "80".to_string() }, |port| port.to_string()));
    list.to_lowercase().split(|ch: char| ch == ',' || ch.is_whitespace()).filter(|entry| !entry.is_empty()).any(|entry| {
        if entry.contains(':') {
            with_port == entry
        } else if let Some(suffix) = entry.strip_prefix('.') {
            host == suffix || host.ends_with(entry)
        } else {
            host == entry
        }
    })
}

pub(crate) fn signer_missing() -> bool {
    lock().slots.get(&Key::now()).is_some_and(|slot| slot.signer_missing)
}

pub(crate) fn signer_missing_text(code: &str, desktop: bool) -> String {
    let (fix, unrelated) = if desktop {
        (
            "Ask your IT team to add that root to this computer's certificate store, if it is valid and they trust it as a root, and add the cross-certificate to the CA file your organization configured. Or ask them to have the proxy or gateway send the cross-certificate right after its own issuing CA, and keep both out of that file and that CA out of the store.",
            "If this server's CA is unrelated to that pair, either the server leaves out an intermediate certificate and must be set to send its full chain, or a private CA signed it, so ask them to add that CA to this computer's certificate store or to that file.",
        )
    } else {
        (
            "Either add that root to the system certificate store, if it is valid and you trust it as a root, and add the cross-certificate to the NODE_EXTRA_CA_CERTS file. Or have the proxy or gateway send the cross-certificate right after its own issuing CA, and keep both out of NODE_EXTRA_CA_CERTS and that CA out of the system store.",
            "If this server's CA is unrelated to that pair, either the server leaves out an intermediate certificate and must be set to send its full chain, or a private CA signed it, so set NODE_EXTRA_CA_CERTS to that CA bundle or add it to the system certificate store \u{b7} see https://code.claude.com/docs/en/network-config",
        )
    };
    format!("Unable to connect to API: SSL certificate verification failed ({code}). A server's chain runs through a cross-certificate in this computer's certificate store, one of a pair by which two CA keys certify each other. The root that issued it is missing from the store or expired. Do one of these, not both. {fix} {unrelated}")
}

#[cfg(test)]
#[path = "store_tests.rs"]
pub(crate) mod tests;
