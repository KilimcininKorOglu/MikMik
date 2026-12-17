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
    let Some(pem) = crate::runtime_env::var("NODE_EXTRA_CA_CERTS").ok().filter(|path| !path.is_empty()).and_then(|path| std::fs::read(path).ok()) else { return Vec::new() };
    let pem = crate::api::ca_certs::extra_file(&pem);
    let certs: Result<Vec<_>, _> = CertificateDer::pem_slice_iter(&pem).collect();
    certs.unwrap_or_default()
}

pub(crate) fn fingerprint(der: &[u8]) -> String {
    Sha256::digest(der).iter().map(|byte| format!("{byte:02x}")).collect()
}

#[derive(Debug)]
struct Pinned {
    inner: Arc<crate::api::ca_certs::store::Listed>,
    pin: String,
    proxy_name: Option<ServerName<'static>>,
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
        // reqwest shares the verifier between an HTTPS proxy and the inner CONNECT session.
        if self.proxy_name.as_ref() == Some(server_name) {
            return Ok(verified);
        }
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

fn config(certificates: &[CertificateDer<'_>], bundled: bool, pin: Option<(&str, &str)>) -> rustls::ClientConfig {
    let builder = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions().expect("ring supports TLS 1.2 and 1.3");
    let inner = crate::api::ca_certs::store::listed_verifier(certificates, bundled);
    let mut config = match pin {
        None => builder.dangerous().with_custom_certificate_verifier(inner).with_no_client_auth(),
        Some((pin, url)) => {
            let proxy_name = proxy_for(url).and_then(|(uri, _)| {
                if uri.scheme_str() != Some("https") {
                    return None;
                }
                let host = uri.host()?.trim_matches(['[', ']']);
                let proxy = ServerName::try_from(host.to_owned()).ok()?;
                let gateway = ServerName::try_from(super::address::hostname(url)).ok()?;
                (!proxy.to_str().eq_ignore_ascii_case(&gateway.to_str())).then_some(proxy)
            });
            let verifier = Pinned { inner, pin: pin.to_string(), proxy_name };
            builder.dangerous().with_custom_certificate_verifier(Arc::new(verifier)).with_no_client_auth()
        }
    };
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    config
}

pub(crate) fn proxy_for(url: &str) -> Option<(http::Uri, Option<http::HeaderValue>)> {
    let uri: http::Uri = url.parse().ok()?;
    crate::runtime_env::proxy_matcher().intercept(&uri).map(|intercept| (intercept.uri().clone(), intercept.basic_auth().cloned()))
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

trait Transport: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send> Transport for T {}

async fn tunnel(proxy: &(http::Uri, Option<http::HeaderValue>), host: &str, port: u16) -> Result<(Box<dyn Transport>, String), String> {
    let (uri, auth) = proxy;
    let proxy_host = uri.host().unwrap_or_default().trim_start_matches('[').trim_end_matches(']').to_string();
    let proxy_port = uri.port_u16().unwrap_or(if uri.scheme_str() == Some("https") { 443 } else { 80 });
    let target = if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") };
    let tcp = TcpStream::connect((proxy_host.as_str(), proxy_port)).await.map_err(|error| error.to_string())?;
    let local = tcp.local_addr().map(|a| a.ip().to_string()).unwrap_or_default();
    let mut stream: Box<dyn Transport> = match uri.scheme_str() {
        Some("https") => {
            let name = ServerName::try_from(proxy_host).map_err(|e| e.to_string())?;
            let connector = tokio_rustls::TlsConnector::from(Arc::new(config(&extra_certificates(), true, None)));
            Box::new(connector.connect(name, tcp).await.map_err(|e| e.to_string())?)
        }
        Some("http") => Box::new(tcp),
        _ => return Err("unsupported gateway proxy protocol".into()),
    };
    let mut request = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\nConnection: keep-alive\r\n");
    if let Some(auth) = auth.as_ref().and_then(|auth| auth.to_str().ok()) {
        request.push_str(&format!("Proxy-Authorization: {auth}\r\n"));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).await.map_err(|error| error.to_string())?;
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() == 8192 {
            return Err("proxy CONNECT response too large".into());
        }
        head.push(stream.read_u8().await.map_err(|error| error.to_string())?);
    }
    let status = head.split(|&b| b == b'\n').next().unwrap_or_default();
    if !status.starts_with(b"HTTP/1.1 200 ") && !status.starts_with(b"HTTP/1.0 200 ") {
        return Err("proxy CONNECT failed".into());
    }
    Ok((stream, local))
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
    let config = config(&certificates, bundled, None);
    let work = async {
        let (stream, local, remote): (Box<dyn Transport>, _, _) = match &proxy {
            Some(proxy) => {
                let (stream, local) = tunnel(proxy, &hostname, port).await?;
                (stream, local, String::new())
            }
            None => {
                let tcp = TcpStream::connect((hostname.as_str(), port)).await.map_err(|error| error.to_string())?;
                let local = tcp.local_addr().map(|a| a.ip().to_string()).unwrap_or_default();
                let remote = tcp.peer_addr().map(|a| a.ip().to_string()).unwrap_or_default();
                (Box::new(tcp), local, remote)
            }
        };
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
    let base = crate::runtime_env::http_builder().redirect(reqwest::redirect::Policy::none()).timeout(Duration::from_millis(timeout_ms));
    if let Some(pin) = pin {
        if pin == HTTP_LOOPBACK && url.starts_with("http://") && super::address::loopback_name(&super::address::hostname(url)) {
            return base.no_proxy().build();
        }
        return pinned_client(base, &extra_certificates(), pin, url);
    }
    crate::onboarding::provider::extra_roots(base).build()
}

fn pinned_client(base: reqwest::ClientBuilder, roots: &[CertificateDer<'_>], pin: &str, url: &str) -> reqwest::Result<reqwest::Client> {
    base.https_only(true).use_preconfigured_tls(config(roots, true, Some((pin, url)))).build()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn connect_tunnel_checks_the_leaf_before_sending_authorization() {
        let (root, leaf, acceptor) = crate::api::ca_certs::store::tests::loopback_tls();
        let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", proxy.local_addr().unwrap());
        let server = tokio::spawn(async move {
            for valid in [false, true] {
                let (mut socket, _) = proxy.accept().await.unwrap();
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    head.push(socket.read_u8().await.unwrap());
                }
                assert!(head.starts_with(b"CONNECT 127.0.0.1:443 "));
                assert!(!String::from_utf8_lossy(&head).contains("example-token"));
                socket.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").await.unwrap();
                let result = acceptor.accept(socket).await;
                if !valid {
                    assert!(result.is_err());
                    continue;
                }
                let mut tls = result.unwrap();
                head.clear();
                while !head.ends_with(b"\r\n\r\n") {
                    head.push(tls.read_u8().await.unwrap());
                }
                assert!(String::from_utf8_lossy(&head).contains("Bearer example-token"));
                tls.write_all(b"HTTP/1.1 204 No Content\r\n\r\n").await.unwrap();
                tls.shutdown().await.unwrap();
            }
        });
        let url = "https://127.0.0.1/";
        let send = |pin: &str| {
            let builder = reqwest::Client::builder().proxy(reqwest::Proxy::all(&address).unwrap()).timeout(Duration::from_secs(5));
            pinned_client(builder, std::slice::from_ref(&root), pin, url).unwrap().get(url).bearer_auth("example-token").send()
        };
        let error = send(&"0".repeat(64)).await.unwrap_err();
        assert!(is_pin_mismatch(&error_text(&error)), "{error:?}");
        assert_eq!(send(&fingerprint(&leaf)).await.unwrap().status(), 204);
        server.await.unwrap();
    }

    #[test]
    fn a_missing_saved_pin_never_becomes_an_unpinned_https_request() {
        use crate::gateway_signin::storage;
        storage::reset();
        assert!(storage::request_pin("https://gateway.example", true).is_err());
        assert_eq!(storage::request_pin("https://gateway.example", false).unwrap(), None);
    }
}
