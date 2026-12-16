use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::rustls;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, UnixTime};

pub(crate) const HTTP_LOOPBACK: &str = "http-loopback";
pub(crate) const PIN_MISMATCH: &str = "gateway TLS certificate does not match the pinned fingerprint";

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Probe {
    pub hostname: String,
    pub fingerprint: String,
    pub local_address: String,
    pub remote_address: String,
}

/// The `NODE_EXTRA_CA_CERTS` certificates, trusted beside the bundled roots.
fn extra_certificates() -> Vec<CertificateDer<'static>> {
    use rustls::pki_types::pem::PemObject;
    let Some(pem) = std::env::var("NODE_EXTRA_CA_CERTS").ok().filter(|path| !path.is_empty()).and_then(|path| std::fs::read(path).ok()) else { return Vec::new() };
    let pem = crate::api::ca_certs::extra_file(&pem);
    let certs: Result<Vec<_>, _> = CertificateDer::pem_slice_iter(&pem).collect();
    certs.unwrap_or_default()
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    rustls::crypto::CryptoProvider::get_default().cloned().unwrap_or_else(|| Arc::new(rustls::crypto::ring::default_provider()))
}

pub(crate) fn fingerprint(der: &[u8]) -> String {
    Sha256::digest(der).iter().map(|byte| format!("{byte:02x}")).collect()
}

#[derive(Debug)]
struct Pinned {
    inner: Arc<crate::api::ca_certs::store::Listed>,
    pin: String,
}

impl rustls::client::danger::ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        let verified = rustls::client::danger::ServerCertVerifier::verify_server_cert(&*self.inner, end_entity, intermediates, server_name, ocsp_response, now)?;
        let presented = fingerprint(end_entity.as_ref());
        if presented != self.pin {
            return Err(rustls::Error::General(format!("{PIN_MISMATCH} (pinned {}, presented {presented})", self.pin)));
        }
        Ok(verified)
    }

    fn verify_tls12_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &rustls::DigitallySignedStruct) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::client::danger::ServerCertVerifier::verify_tls12_signature(&*self.inner, message, cert, dss)
    }

    fn verify_tls13_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &rustls::DigitallySignedStruct) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::client::danger::ServerCertVerifier::verify_tls13_signature(&*self.inner, message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        rustls::client::danger::ServerCertVerifier::supported_verify_schemes(&*self.inner)
    }
}

fn config(certificates: &[CertificateDer<'_>], bundled: bool, pin: Option<&str>) -> Option<rustls::ClientConfig> {
    let builder = rustls::ClientConfig::builder_with_provider(provider()).with_protocol_versions(&[&rustls::version::TLS12, &rustls::version::TLS13]).ok()?;
    let inner = crate::api::ca_certs::store::listed_verifier(certificates, bundled);
    let mut config = match pin {
        None => builder.dangerous().with_custom_certificate_verifier(inner).with_no_client_auth(),
        Some(pin) => builder.dangerous().with_custom_certificate_verifier(Arc::new(Pinned { inner, pin: pin.to_string() })).with_no_client_auth(),
    };
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Some(config)
}

pub(crate) fn proxy_for(url: &str) -> Option<(http::Uri, Option<http::HeaderValue>)> {
    let uri: http::Uri = url.parse().ok()?;
    hyper_util::client::proxy::matcher::Matcher::from_system().intercept(&uri).map(|intercept| (intercept.uri().clone(), intercept.basic_auth().cloned()))
}

pub(crate) fn outside_network(network: &str, host: &str, local: &str, remote: &str) -> Option<String> {
    if !super::networks::contains(remote, network) {
        return Some(format!(
            "{host} answered from {}, outside its declared network {network}: the name resolved differently between lookup and connect. Try again.",
            if remote.is_empty() { "an unknown address" } else { remote }
        ));
    }
    if !super::networks::contains(local, network) {
        return Some(format!(
            "Claude Code only signs in to {host} from inside its declared network {network} (managed settings), and this machine is connecting from {}, outside it. Sign in from the host OS on that network \u{2014} not from a container, WSL2, or a VPN whose addresses sit outside {network}.",
            if local.is_empty() { "an unknown address" } else { local }
        ));
    }
    None
}

async fn tunnel(proxy: &(http::Uri, Option<http::HeaderValue>), host: &str, port: u16, timeout: Duration) -> Result<TcpStream, String> {
    let (uri, auth) = proxy;
    let proxy_host = uri.host().unwrap_or_default().trim_start_matches('[').trim_end_matches(']').to_string();
    let proxy_port = uri.port_u16().unwrap_or(if uri.scheme_str() == Some("https") { 443 } else { 80 });
    let target = if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") };
    let work = async {
        let mut stream = TcpStream::connect((proxy_host.as_str(), proxy_port)).await.map_err(|error| error.to_string())?;
        let mut request = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\nConnection: keep-alive\r\n");
        if let Some(auth) = auth.as_ref().and_then(|auth| auth.to_str().ok()) {
            request.push_str(&format!("Proxy-Authorization: {auth}\r\n"));
        }
        request.push_str("\r\n");
        stream.write_all(request.as_bytes()).await.map_err(|error| error.to_string())?;
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") && head.len() < 8192 {
            if stream.read(&mut byte).await.map_err(|error| error.to_string())? == 0 {
                return Err("proxy closed the connection".to_string());
            }
            head.push(byte[0]);
        }
        let status = String::from_utf8_lossy(&head).split_whitespace().nth(1).and_then(|code| code.parse::<u16>().ok()).unwrap_or(0);
        if status != 200 {
            return Err(format!("proxy CONNECT failed: {status}"));
        }
        Ok(stream)
    };
    tokio::time::timeout(timeout, work).await.map_err(|_| "proxy CONNECT timed out".to_string())?
}

pub(crate) async fn probe(url: &str, timeout_ms: u64, network: Option<&str>, only_root: Option<&CertificateDer<'static>>) -> Result<Probe, String> {
    let parsed = reqwest::Url::parse(url).map_err(|error| error.to_string())?;
    let hostname = super::address::hostname(url);
    if parsed.scheme() != "https" {
        return Ok(Probe { hostname, fingerprint: HTTP_LOOPBACK.into(), local_address: String::new(), remote_address: String::new() });
    }
    let port = parsed.port().unwrap_or(443);
    let timeout = Duration::from_millis(timeout_ms);
    let proxy = proxy_for(url);
    let (certificates, bundled) = match only_root {
        Some(root) => {
            rustls::RootCertStore::empty().add(root.clone()).map_err(|error| error.to_string())?;
            (vec![root.clone()], false)
        }
        None => (extra_certificates(), true),
    };
    let config = config(&certificates, bundled, None).ok_or("could not set up TLS")?;
    let work = async {
        let stream = match &proxy {
            Some(proxy) => tunnel(proxy, &hostname, port, timeout).await?,
            None => TcpStream::connect((hostname.as_str(), port)).await.map_err(|error| error.to_string())?,
        };
        let local = stream.local_addr().map(|a| a.ip().to_string()).unwrap_or_default();
        let remote = if proxy.is_some() { String::new() } else { stream.peer_addr().map(|a| a.ip().to_string()).unwrap_or_default() };
        let name = match hostname.parse::<std::net::IpAddr>() {
            Ok(ip) => ServerName::IpAddress(ip.into()),
            Err(_) => ServerName::try_from(hostname.clone()).map_err(|error| error.to_string())?,
        };
        let tls = tokio_rustls::TlsConnector::from(Arc::new(config)).connect(name, stream).await.map_err(|error| error.to_string())?;
        let leaf = tls.get_ref().1.peer_certificates().and_then(|certs| certs.first()).map(|cert| fingerprint(cert.as_ref())).unwrap_or_default();
        Ok::<_, String>((leaf, local, remote))
    };
    let (leaf, local, remote) = tokio::time::timeout(timeout, work).await.map_err(|_| "TLS connection timed out".to_string())??;
    if let Some(network) = network {
        if let Some(problem) = outside_network(network, &hostname, &local, &remote) {
            return Err(problem);
        }
    }
    if leaf.is_empty() {
        return Err("could not read TLS certificate fingerprint".into());
    }
    Ok(Probe { hostname, fingerprint: leaf, local_address: local, remote_address: remote })
}

pub(crate) fn client(pin: Option<&str>, url: &str, timeout_ms: u64) -> Result<reqwest::Client, reqwest::Error> {
    let base = || reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).timeout(Duration::from_millis(timeout_ms));
    let https = reqwest::Url::parse(url).is_ok_and(|url| url.scheme() == "https");
    let pinned = pin.filter(|_| https).filter(|_| {
        if proxy_for(url).is_some() {
            let host = reqwest::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_default();
            super::log("WARN", &format!("[gateway] {host} is reached through the HTTPS proxy \u{2014} per-request cert pin not applied (known gap; list the gateway in NO_PROXY to pin)"));
            return false;
        }
        true
    });
    if let Some(config) = pinned.and_then(|pin| config(&extra_certificates(), true, Some(pin))) {
        return base().use_preconfigured_tls(config).build();
    }
    crate::onboarding::provider::extra_roots(base()).build()
}

pub(crate) fn is_pin_mismatch(error: &str) -> bool {
    error.contains(PIN_MISMATCH)
}

pub(crate) fn error_text(error: &(dyn std::error::Error + 'static)) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(next) = source {
        let line = next.to_string();
        if !text.contains(&line) {
            text.push_str(": ");
            text.push_str(&line);
        }
        source = next.source();
    }
    text
}
