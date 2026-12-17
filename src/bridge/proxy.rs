use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use reqwest::Url;

const GATE: &str = "tengu_kind_bumblebee";

pub const REFUSED: &str = "proxy refused the connection";

pub const OPENS_WITHIN: Duration = Duration::from_millis(25_000);

pub const OPEN_TIMED_OUT: &str = "Timed out connecting through the proxy. Check that the proxy is running and can reach the destination server. You can also add that server to NO_PROXY.";

type BoxError = Box<dyn std::error::Error + Send + Sync>;

#[derive(Debug)]
struct OpenTimedOut;

impl std::fmt::Display for OpenTimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(OPEN_TIMED_OUT)
    }
}

impl std::error::Error for OpenTimedOut {}

thread_local! {
    static TUNNELLING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[derive(Default)]
struct Opened {
    at: std::sync::OnceLock<tokio::time::Instant>,
    notify: tokio::sync::Notify,
}

tokio::task_local! {
    static OPENED: Arc<Opened>;
}

#[derive(Clone)]
struct Opening {
    direct: Option<Duration>,
}

impl<S> tower_layer::Layer<S> for Opening {
    type Service = OpeningService<S>;

    fn layer(&self, inner: S) -> OpeningService<S> {
        OpeningService { inner, direct: self.direct }
    }
}

#[derive(Clone)]
struct OpeningService<S> {
    inner: S,
    direct: Option<Duration>,
}

impl<S, R> tower_service::Service<R> for OpeningService<S>
where
    S: tower_service::Service<R, Error = BoxError>,
    S::Future: Send + 'static,
    S::Response: Send + 'static,
{
    type Response = S::Response;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<S::Response, BoxError>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: R) -> Self::Future {
        // The proxy choice runs inside this call and marks a tunnel.
        TUNNELLING.with(|cell| cell.set(false));
        let connecting = self.inner.call(request);
        let tunnelled = TUNNELLING.with(|cell| cell.replace(false));
        let within = if tunnelled { Some(OPENS_WITHIN) } else { self.direct };
        Box::pin(async move {
            let connection = match within {
                None => connecting.await?,
                Some(within) => match tokio::time::timeout(within, connecting).await {
                    Ok(connection) => connection?,
                    Err(_) if tunnelled => return Err(Box::new(std::io::Error::new(std::io::ErrorKind::TimedOut, OpenTimedOut)) as BoxError),
                    Err(_) => return Err(Box::new(std::io::Error::from(std::io::ErrorKind::TimedOut)) as BoxError),
                },
            };
            let _ = OPENED.try_with(|opened| {
                if opened.at.set(tokio::time::Instant::now()).is_ok() {
                    opened.notify.notify_one();
                }
            });
            Ok(connection)
        })
    }
}

pub const NOT_HTTP: &str = "The proxy setting (HTTPS_PROXY or ALL_PROXY) is not an http or https URL, so this request was not sent.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Tunnel {
    Unset,
    Through(String),
    NotHttp,
}

fn set(get: &dyn Fn(&str) -> Option<String>, name: &str) -> Option<String> {
    get(name).filter(|value| !value.is_empty())
}

pub fn tunnel_in(get: &dyn Fn(&str) -> Option<String>) -> Tunnel {
    if ["https_proxy", "HTTPS_PROXY", "http_proxy", "HTTP_PROXY"].iter().any(|name| set(get, name).is_some()) {
        return Tunnel::Unset;
    }
    let Some(value) = set(get, "all_proxy").or_else(|| set(get, "ALL_PROXY")) else { return Tunnel::Unset };
    let url = if value.contains("://") { value } else { format!("https://{value}") };
    match Url::parse(&url) {
        Ok(parsed) if matches!(parsed.scheme(), "http" | "https") && parsed.host_str().is_some_and(|host| !host.is_empty()) => Tunnel::Through(url),
        _ => Tunnel::NotHttp,
    }
}

pub fn exempt_in(get: &dyn Fn(&str) -> Option<String>, url: &Url) -> bool {
    let list = set(get, "no_proxy").or_else(|| set(get, "NO_PROXY")).unwrap_or_default();
    let Some(host) = url.host_str() else { return false };
    let trim = |text: &str| -> String {
        let text = text.trim_start_matches('[').trim_end_matches(']');
        let trimmed = text.trim_end_matches('.');
        if trimmed.is_empty() { text.to_string() } else { trimmed.to_string() }
    };
    let host = trim(host);
    let port = url.port().map_or_else(|| "443".to_string(), |port| port.to_string());
    list.to_lowercase().split([',', ' ', '\t', '\n']).filter(|entry| !entry.is_empty()).any(|entry| {
        let (name, entry_port) = match entry.rsplit_once(':') {
            Some((name, digits)) if !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()) && (name.starts_with('[') || !name.contains(':')) => (name, Some(digits)),
            _ => (entry, None),
        };
        if entry_port.is_some_and(|wanted| wanted != port) {
            return false;
        }
        let name = trim(name);
        if name.starts_with('*') || name.starts_with('.') {
            host.ends_with(name.trim_start_matches('*'))
        } else {
            host == name
        }
    })
}

fn on() -> bool {
    crate::flags::on(GATE)
}

fn env(name: &str) -> Option<String> {
    crate::runtime_env::var(name).ok()
}

pub fn configure(builder: reqwest::ClientBuilder, connect: Duration) -> reqwest::ClientBuilder {
    if !on() {
        return builder.connect_timeout(connect);
    }
    tunnelled_with(builder, env, Some(connect))
}

pub fn configure_for(builder: reqwest::ClientBuilder, gate: &str) -> reqwest::ClientBuilder {
    if !crate::flags::on(gate) {
        return builder;
    }
    tunnelled(builder, env)
}

pub(crate) fn tunnelled(builder: reqwest::ClientBuilder, get: fn(&str) -> Option<String>) -> reqwest::ClientBuilder {
    tunnelled_with(builder, get, None)
}

fn tunnelled_with(builder: reqwest::ClientBuilder, get: fn(&str) -> Option<String>, connect: Option<Duration>) -> reqwest::ClientBuilder {
    match tunnel_in(&get) {
        Tunnel::Unset => direct_bound(builder, connect),
        Tunnel::Through(proxy) => builder
            .no_proxy()
            .proxy(reqwest::Proxy::custom(move |url| {
                // `http:` targets keep going through it as axios's own forwarding sends them.
                let via = (!exempt_in(&get, url)).then(|| proxy.clone());
                if via.is_some() && url.scheme() == "https" {
                    TUNNELLING.with(|cell| cell.set(true));
                }
                via
            }))
            .connector_layer(Opening { direct: connect }),
        // A request this proxy would carry is refused before it reaches its
        // host: it is pointed at a proxy that no connection can reach (port
        // 0), and [`refusal`] names why. The rest go direct.
        Tunnel::NotHttp => {
            let builder = builder.no_proxy().proxy(reqwest::Proxy::custom(move |url| {
                (url.scheme() == "https" && !exempt_in(&get, url)).then(|| "http://127.0.0.1:0".to_string())
            }));
            direct_bound(builder, connect)
        }
    }
}

fn direct_bound(builder: reqwest::ClientBuilder, connect: Option<Duration>) -> reqwest::ClientBuilder {
    match connect {
        Some(connect) => builder.connect_timeout(connect),
        None => builder,
    }
}

#[derive(Debug)]
pub enum Failure {
    Request(reqwest::Error),
    TimedOut(Duration),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failure::Request(error) => match refusal(error) {
                Some(words) => f.write_str(words),
                None => write!(f, "{error}"),
            },
            Failure::TimedOut(timeout) => write!(f, "timeout of {}ms exceeded", timeout.as_millis()),
        }
    }
}

fn tunnels(url: &Url) -> bool {
    on() && url.scheme() == "https" && matches!(tunnel_in(&env), Tunnel::Through(_)) && !exempt_in(&env, url)
}

pub async fn exchange(request: reqwest::RequestBuilder, timeout: Duration) -> Result<(u16, String), Failure> {
    let (client, request) = request.build_split();
    let request = request.map_err(Failure::Request)?;
    let tunnelled = tunnels(request.url());
    exchange_with(client, request, timeout, tunnelled).await
}

async fn exchange_with(client: reqwest::Client, mut request: reqwest::Request, timeout: Duration, tunnelled: bool) -> Result<(u16, String), Failure> {
    async fn answer(client: reqwest::Client, request: reqwest::Request) -> Result<(u16, String), reqwest::Error> {
        let response = client.execute(request).await?;
        let status = response.status().as_u16();
        Ok((status, response.text().await.unwrap_or_default()))
    }
    if !tunnelled {
        *request.timeout_mut() = Some(timeout);
        return answer(client, request).await.map_err(Failure::Request);
    }
    let opened = Arc::new(Opened::default());
    let started = tokio::time::Instant::now();
    let watch = opened.clone();
    OPENED
        .scope(opened, async move {
            let reply = answer(client, request);
            tokio::pin!(reply);
            loop {
                // A pooled connection never reports opening: the latest a
                // fresh one could still be answered stands in.
                let deadline = watch.at.get().map_or(started + OPENS_WITHIN + timeout, |at| *at + timeout);
                tokio::select! {
                    answered = &mut reply => return answered.map_err(Failure::Request),
                    () = watch.notify.notified(), if watch.at.get().is_none() => {}
                    () = tokio::time::sleep_until(deadline) => return Err(Failure::TimedOut(timeout)),
                }
            }
        })
        .await
}

pub fn refusal(error: &reqwest::Error) -> Option<&'static str> {
    if on() && tunnel_in(&env) == Tunnel::NotHttp && error.url().is_some_and(|url| url.scheme() == "https" && !exempt_in(&env, url)) {
        return Some(NOT_HTTP);
    }
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(cause) = source {
        if tunnel_refused(&cause.to_string()) {
            return Some(REFUSED);
        }
        if cause.downcast_ref::<std::io::Error>().and_then(std::io::Error::get_ref).is_some_and(|inner| inner.is::<OpenTimedOut>()) {
            return Some(OPEN_TIMED_OUT);
        }
        source = cause.source();
    }
    None
}

fn tunnel_refused(text: &str) -> bool {
    text == "tunnel error: unsuccessful" || text == "tunnel error: proxy authorization required"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reader(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |name| pairs.iter().find(|(key, _)| *key == name).map(|(_, value)| value.to_string())
    }

    #[test]
    fn only_an_all_proxy_setting_is_tunnelled_here_and_a_bare_host_means_https() {
        assert_eq!(tunnel_in(&reader(&[("ALL_PROXY", "proxy.corp:3128")])), Tunnel::Through("https://proxy.corp:3128".into()));
        assert_eq!(tunnel_in(&reader(&[("all_proxy", "http://p:1"), ("ALL_PROXY", "http://q:2")])), Tunnel::Through("http://p:1".into()));
        assert_eq!(tunnel_in(&reader(&[("HTTPS_PROXY", "http://p:1"), ("ALL_PROXY", "http://q:2")])), Tunnel::Unset);
        assert_eq!(tunnel_in(&reader(&[("http_proxy", "http://p:1"), ("ALL_PROXY", "socks5://q:2")])), Tunnel::Unset);
        assert_eq!(tunnel_in(&reader(&[])), Tunnel::Unset);
    }

    #[test]
    fn a_proxy_that_is_not_http_is_refused() {
        assert_eq!(tunnel_in(&reader(&[("ALL_PROXY", "socks5://q:1080")])), Tunnel::NotHttp);
    }

    #[test]
    fn no_proxy_exempts_by_host_suffix_and_port() {
        let url = Url::parse("https://api.anthropic.com/v1/environments/bridge").unwrap();
        assert!(exempt_in(&reader(&[("NO_PROXY", "localhost,.anthropic.com")]), &url));
        assert!(exempt_in(&reader(&[("no_proxy", "*.anthropic.com")]), &url));
        assert!(exempt_in(&reader(&[("no_proxy", "api.anthropic.com:443")]), &url));
        assert!(!exempt_in(&reader(&[("no_proxy", "api.anthropic.com:8443")]), &url));
        assert!(!exempt_in(&reader(&[("no_proxy", "anthropic.com")]), &url));
    }

    #[test]
    fn a_refused_tunnel_reads_as_the_proxy_refusing() {
        assert!(tunnel_refused("tunnel error: unsuccessful"));
        assert!(tunnel_refused("tunnel error: proxy authorization required"));
        assert!(!tunnel_refused("tunnel error: unexpected end of file"));
    }

    static REFUSING_PROXY: std::sync::OnceLock<u16> = std::sync::OnceLock::new();

    fn all_proxy_only(name: &str) -> Option<String> {
        (name == "ALL_PROXY").then(|| format!("http://127.0.0.1:{}", REFUSING_PROXY.get().expect("the proxy listens")))
    }

    #[test]
    fn an_all_proxy_only_request_tunnels_and_a_refused_connect_fails_it() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        REFUSING_PROXY.set(listener.local_addr().unwrap().port()).ok();
        let seen = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                head.push(byte[0]);
            }
            stream.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n").ok();
            String::from_utf8_lossy(&head).lines().next().unwrap_or_default().to_string()
        });
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let error = runtime.block_on(async {
            let client = tunnelled(reqwest::Client::builder(), all_proxy_only).build().unwrap();
            client.get("https://plugins.example.invalid/api/oauth/organizations").send().await.unwrap_err()
        });
        assert_eq!(seen.join().unwrap(), "CONNECT plugins.example.invalid:443 HTTP/1.1");
        let mut source: Option<&dyn std::error::Error> = Some(&error);
        let mut refused = false;
        while let Some(cause) = source {
            refused |= tunnel_refused(&cause.to_string());
            source = cause.source();
        }
        assert!(refused, "{error:?}");
    }

    static SILENT_PROXY: std::sync::OnceLock<u16> = std::sync::OnceLock::new();
    static LATE_PROXY: std::sync::OnceLock<u16> = std::sync::OnceLock::new();

    fn silent_proxy_only(name: &str) -> Option<String> {
        (name == "ALL_PROXY").then(|| format!("http://127.0.0.1:{}", SILENT_PROXY.get().expect("the proxy listens")))
    }

    fn late_proxy_only(name: &str) -> Option<String> {
        (name == "ALL_PROXY").then(|| format!("http://127.0.0.1:{}", LATE_PROXY.get().expect("the proxy listens")))
    }

    async fn proxy(listener: tokio::net::TcpListener, after: Duration, answer: &'static [u8]) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).await.unwrap_or(0) == 1 {
            head.push(byte[0]);
        }
        if !after.is_zero() {
            tokio::time::pause();
            tokio::time::sleep(after).await;
            tokio::time::resume();
        }
        if !answer.is_empty() {
            stream.write_all(answer).await.ok();
        }
        let mut rest = [0u8; 1024];
        while stream.read(&mut rest).await.unwrap_or(0) > 0 {}
    }

    #[tokio::test(start_paused = true)]
    async fn a_tunnel_that_never_opens_times_out_at_25_seconds_not_the_request_timeout() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        SILENT_PROXY.set(listener.local_addr().unwrap().port()).ok();
        tokio::spawn(proxy(listener, Duration::ZERO, b""));
        let client = tunnelled_with(reqwest::Client::builder(), silent_proxy_only, Some(Duration::from_secs(15))).build().unwrap();
        let request = client.post("https://bridge.example.invalid/v1/environments/bridge").build().unwrap();
        let started = tokio::time::Instant::now();
        let failure = exchange_with(client, request, Duration::from_secs(15), true).await.unwrap_err();
        let elapsed = started.elapsed();
        let Failure::Request(error) = &failure else { panic!("{failure:?}") };
        assert_eq!(refusal(error), Some(OPEN_TIMED_OUT), "{error:?}");
        assert!(error.is_timeout(), "{error:?}");
        assert!(elapsed >= OPENS_WITHIN && elapsed < OPENS_WITHIN + Duration::from_secs(1), "{elapsed:?}");
        assert_eq!(failure.to_string(), OPEN_TIMED_OUT);
    }

    #[tokio::test]
    async fn a_tunnel_still_opening_after_the_request_timeout_is_waited_for() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        LATE_PROXY.set(listener.local_addr().unwrap().port()).ok();
        tokio::spawn(proxy(listener, Duration::from_secs(20), b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n"));
        let client = tunnelled_with(reqwest::Client::builder(), late_proxy_only, Some(Duration::from_secs(15))).build().unwrap();
        let request = client.get("https://bridge.example.invalid/v1/environments/env_1/work/poll").build().unwrap();
        let started = tokio::time::Instant::now();
        let failure = exchange_with(client, request, Duration::from_secs(15), true).await.unwrap_err();
        assert!(started.elapsed() >= Duration::from_secs(20), "{:?}", started.elapsed());
        assert_eq!(failure.to_string(), REFUSED, "{failure:?}");
    }

    #[derive(Clone)]
    struct Late;

    impl<S> tower_layer::Layer<S> for Late {
        type Service = LateService<S>;

        fn layer(&self, inner: S) -> LateService<S> {
            LateService(inner)
        }
    }

    #[derive(Clone)]
    struct LateService<S>(S);

    impl<S, R> tower_service::Service<R> for LateService<S>
    where
        S: tower_service::Service<R, Error = BoxError>,
        S::Future: Send + 'static,
        S::Response: Send + 'static,
    {
        type Response = S::Response;
        type Error = BoxError;
        type Future = Pin<Box<dyn Future<Output = Result<S::Response, BoxError>> + Send>>;

        fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
            self.0.poll_ready(cx)
        }

        fn call(&mut self, request: R) -> Self::Future {
            let connecting = self.0.call(request);
            Box::pin(async move {
                tokio::time::sleep(Duration::from_secs(20)).await;
                tokio::time::resume();
                let connected = connecting.await;
                tokio::time::pause();
                connected
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_request_timeout_counts_from_the_opened_connection() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(proxy(listener, Duration::ZERO, b""));
        let client = reqwest::Client::builder().connector_layer(Late).connector_layer(Opening { direct: None }).build().unwrap();
        let request = client.get(format!("http://127.0.0.1:{port}/v1/environments/env_1/work/poll")).build().unwrap();
        let started = tokio::time::Instant::now();
        let failure = exchange_with(client, request, Duration::from_secs(15), true).await.unwrap_err();
        let elapsed = started.elapsed();
        assert!(matches!(failure, Failure::TimedOut(_)), "{failure:?}");
        assert!(elapsed >= Duration::from_secs(35) && elapsed < Duration::from_secs(36), "{elapsed:?}");
        assert_eq!(failure.to_string(), "timeout of 15000ms exceeded");
    }
}
