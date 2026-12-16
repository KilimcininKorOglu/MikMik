use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper_util::client::proxy::matcher::Matcher;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::rustls;

pub struct Response {
    pub status: u16,
    pub headers: http::HeaderMap,
    pub body: String,
}

pub enum Error {
    Timeout,
    Network(String),
}

trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

fn innermost(error: &(dyn std::error::Error + 'static)) -> String {
    let mut current = error;
    while let Some(next) = current.source() {
        current = next;
    }
    current.to_string()
}

fn network(error: impl std::error::Error + 'static) -> Error {
    Error::Network(innermost(&error))
}

pub(crate) fn tls_config() -> Result<Arc<rustls::ClientConfig>, Error> {
    use rustls::pki_types::pem::PemObject;
    let mut certificates = Vec::new();
    let extra = std::env::var("NODE_EXTRA_CA_CERTS")
        .ok()
        .filter(|path| !path.is_empty())
        .and_then(|path| std::fs::read(path).ok())
        .map(|pem| crate::api::ca_certs::extra_file(&pem));
    if let Some(pem) = extra {
        // A bundle with one unreadable certificate adds none, as reqwest's
        // `from_pem_bundle` does.
        let certs: Result<Vec<_>, _> = rustls::pki_types::CertificateDer::pem_slice_iter(&pem).collect();
        certificates = certs.unwrap_or_default();
    }
    let provider = rustls::crypto::CryptoProvider::get_default()
        .cloned()
        .unwrap_or_else(|| Arc::new(rustls::crypto::ring::default_provider()));
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS12, &rustls::version::TLS13])
        .map_err(network)?
        .dangerous()
        .with_custom_certificate_verifier(crate::api::ca_certs::store::listed_verifier(&certificates, true))
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

fn endpoint(uri: &http::Uri) -> Result<(String, u16), Error> {
    let host = uri
        .host()
        .ok_or_else(|| Error::Network("invalid URL, host is missing".into()))?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    let port = uri
        .port_u16()
        .unwrap_or(if uri.scheme_str() == Some("https") { 443 } else { 80 });
    Ok((host, port))
}

async fn tls(io: Box<dyn Io>, host: &str, config: &Arc<rustls::ClientConfig>) -> Result<Box<dyn Io>, Error> {
    let name = match host.parse::<IpAddr>() {
        Ok(ip) => rustls::pki_types::ServerName::IpAddress(ip.into()),
        Err(_) => rustls::pki_types::ServerName::try_from(host.to_string()).map_err(network)?,
    };
    let stream = tokio_rustls::TlsConnector::from(config.clone())
        .connect(name, io)
        .await
        .map_err(network)?;
    Ok(Box::new(stream))
}

async fn tunnel(io: &mut Box<dyn Io>, authority: &str, auth: Option<&http::HeaderValue>) -> Result<(), Error> {
    let mut head = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n").into_bytes();
    if let Some(auth) = auth {
        head.extend_from_slice(b"Proxy-Authorization: ");
        head.extend_from_slice(auth.as_bytes());
        head.extend_from_slice(b"\r\n");
    }
    head.extend_from_slice(b"\r\n");
    io.write_all(&head).await.map_err(network)?;
    let mut reply = Vec::new();
    let mut chunk = [0u8; 1024];
    while !reply.windows(4).any(|window| window == b"\r\n\r\n") {
        let read = io.read(&mut chunk).await.map_err(network)?;
        if read == 0 || reply.len() > 8192 {
            return Err(Error::Network("unexpected eof while tunneling".into()));
        }
        reply.extend_from_slice(&chunk[..read]);
    }
    let status = reply
        .split(|byte| *byte == b' ')
        .nth(1)
        .and_then(|code| std::str::from_utf8(code).ok())
        .and_then(|code| code.parse::<u16>().ok());
    match status {
        Some(200..=299) => Ok(()),
        Some(407) => Err(Error::Network("proxy authentication required".into())),
        _ => Err(Error::Network("unsuccessful tunnel".into())),
    }
}

async fn exchange(method: http::Method, url: &str, headers: &[(String, String)], body: Option<String>, use_proxy: bool) -> Result<Response, Error> {
    let uri: http::Uri = url.parse().map_err(network)?;
    let https = uri.scheme_str() == Some("https");
    let (host, port) = endpoint(&uri)?;
    let proxy = if use_proxy { Matcher::from_system().intercept(&uri) } else { None };
    let (io, absolute) = match &proxy {
        None => {
            let mut io: Box<dyn Io> = Box::new(TcpStream::connect((host.as_str(), port)).await.map_err(network)?);
            if https {
                io = tls(io, &host, &tls_config()?).await?;
            }
            (io, false)
        }
        Some(intercept) => {
            let config = tls_config()?;
            let (proxy_host, proxy_port) = endpoint(intercept.uri())?;
            let mut io: Box<dyn Io> = Box::new(TcpStream::connect((proxy_host.as_str(), proxy_port)).await.map_err(network)?);
            if intercept.uri().scheme_str() == Some("https") {
                io = tls(io, &proxy_host, &config).await?;
            }
            if https {
                let authority = if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") };
                tunnel(&mut io, &authority, intercept.basic_auth()).await?;
                io = tls(io, &host, &config).await?;
                (io, false)
            } else {
                (io, true)
            }
        }
    };
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(io)).await.map_err(network)?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let target = if absolute {
        uri.to_string()
    } else {
        uri.path_and_query().map_or_else(|| "/".to_string(), ToString::to_string)
    };
    let mut request = http::Request::builder().method(method).uri(target);
    for (name, value) in headers {
        request = request.header(name.as_str(), value.as_str());
    }
    if absolute {
        if let Some(auth) = proxy.as_ref().and_then(|intercept| intercept.basic_auth()) {
            request = request.header("proxy-authorization", auth.clone());
        }
    }
    let request = request
        .body(Full::new(Bytes::from(body.unwrap_or_default())))
        .map_err(network)?;
    let response = sender.send_request(request).await.map_err(network)?;
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let bytes = response.into_body().collect().await.map_err(network)?.to_bytes();
    Ok(Response { status, headers, body: String::from_utf8_lossy(&bytes).into_owned() })
}

// Metadata is link-local: never forward its requests or tokens to a proxy.
pub(crate) async fn metadata(method: http::Method, url: &reqwest::Url, mut headers: Vec<(String, String)>) -> Option<Response> {
    headers.push(("host".into(), crate::api::lane::host_of(url)));
    headers.push(("connection".into(), "close".into()));
    if method == http::Method::PUT {
        headers.push(("content-length".into(), "0".into()));
    }
    tokio::time::timeout(Duration::from_secs(1), exchange(method, url.as_str(), &headers, None, false)).await.ok()?.ok()
}

pub async fn send(
    method: http::Method,
    url: &str,
    headers: &[(String, String)],
    body: Option<String>,
    timeout: Duration,
) -> Result<Response, Error> {
    tokio::time::timeout(timeout, exchange(method, url, headers, body, true))
        .await
        .unwrap_or(Err(Error::Timeout))
}
