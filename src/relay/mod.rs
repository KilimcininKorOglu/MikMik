//! `mikmik relay`: a server of the user's own for Remote Control. A computer
//! connects to it in place of claude.ai, and a phone or browser follows and
//! answers the session there.

mod client;
mod devices;
mod events;
mod state;
mod web;
mod worker;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::{FutureExt, StreamExt};
use serde_json::{json, Value};
use tokio::sync::watch;

use crate::gateway::http::{self, Body, Headers, Request, Response};
use crate::gateway::session::{constant_time_eq, sha256};
use devices::Devices;
pub use events::shorten;
use state::{refuse, Page, Refusal, Store};

pub const TOKEN_ENV: &str = "MIKMIK_RELAY_TOKEN";
const MIN_TOKEN: usize = 32;
const DEFAULT_PORT: u16 = 8350;
const KEEP_ALIVE: Duration = Duration::from_secs(15);
const SWEEP: Duration = Duration::from_secs(5);

pub struct Relay {
    token: Vec<u8>,
    public_url: Option<String>,
    store: Store,
    devices: Devices,
}

enum Route<'a> {
    Asset(usize),
    Worker(worker::Call<'a>),
    Client(client::Call<'a>),
}

fn route<'a>(method: &str, path: &'a str) -> Option<Route<'a>> {
    let parts: Vec<&str> = path.strip_prefix('/')?.split('/').collect();
    match parts[0] {
        "v1" | "api" => worker::route(method, &parts).map(Route::Worker),
        "client" => client::route(method, &parts).map(Route::Client),
        _ => web::find(method, path).map(Route::Asset),
    }
}

fn not_found<T>() -> Result<T, Refusal> {
    refuse(404, "not_found", "The relay has nothing at this address.")
}

impl Relay {
    fn is_shared_token(&self, token: &str) -> bool {
        constant_time_eq(&self.token, &sha256(token.as_bytes()))
    }

    fn admit(&self, method: &str, target: &str, headers: &Headers) -> Result<usize, Refusal> {
        let path = target.split('?').next().unwrap_or_default();
        match route(method, path) {
            Some(Route::Asset(_)) => Ok(0),
            Some(Route::Worker(call)) => worker::admit(self, &call, headers),
            Some(Route::Client(call)) => client::admit(self, &call, method, headers),
            None => not_found(),
        }
    }

    fn answer(self: &Arc<Self>, request: &Request) -> Response {
        let url = request.parsed_url();
        // The path of the parsed address is not the text that was admitted.
        if let Err(refusal) = self.admit(&request.method, url.path(), &request.headers) {
            return refused(refusal);
        }
        if request.body_skipped {
            return refuse(413, "too_large", "The request is too large.").unwrap_or_else(refused);
        }
        match route(&request.method, url.path()) {
            Some(Route::Asset(index)) => web::answer(index, request),
            Some(Route::Worker(call)) => worker::answer(self, call, request),
            Some(Route::Client(call)) => client::answer(self, call, request),
            None => not_found().unwrap_or_else(refused),
        }
    }
}

fn refused(refusal: Refusal) -> Response {
    let body = json!({"error": {"type": refusal.kind, "message": refusal.message}});
    Response::json(refusal.status, &body).with_header("cache-control", "no-store")
}

fn reply(answer: Result<Value, Refusal>) -> Response {
    answer.map_or_else(refused, |body| Response::json(200, &body).with_header("cache-control", "no-store"))
}

fn bearer(headers: &Headers) -> Option<String> {
    let value = headers.get("authorization")?;
    let (scheme, token) = value.split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then(|| token.trim().to_string())
}

fn json_body(request: &Request) -> Result<Value, Refusal> {
    match serde_json::from_slice(&request.body) {
        Ok(body @ Value::Object(_)) => Ok(body),
        _ => refuse(400, "invalid_json", "The body is not a JSON object."),
    }
}

/// An event stream that reads the store page by page. A client that reads
/// slowly costs no memory, because the stream holds only its place.
fn stream(changed: watch::Receiver<()>, after: u64, page: impl FnMut(u64, bool) -> Option<Page> + Send + 'static) -> Response {
    let parts = futures_util::stream::unfold((changed, after, true, page), |(mut changed, after, mut first, mut page)| async move {
        loop {
            changed.mark_unchanged();
            let next = page(after, first)?;
            first = false;
            if !next.text.is_empty() {
                return Some((Ok(next.text.into_bytes()), (changed, next.cursor, first, page)));
            }
            match tokio::time::timeout(KEEP_ALIVE, changed.changed()).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) => return None,
                Err(_) => return Some((Ok(b": keep-alive\n\n".to_vec()), (changed, after, first, page))),
            }
        }
    });
    let mut response = Response::empty(200)
        .with_header("content-type", "text/event-stream")
        .with_header("cache-control", "no-store")
        .with_header("x-accel-buffering", "no");
    response.body = Body::Stream(parts.boxed());
    response
}

fn is_loopback(host: &str) -> bool {
    let ip = host.trim_start_matches('[').trim_end_matches(']').parse::<std::net::IpAddr>();
    host.eq_ignore_ascii_case("localhost") || ip.is_ok_and(|ip| ip.is_loopback())
}

/// The address of a relay without its trailing slash. Everything that a session
/// shows passes through it, so an open network needs HTTPS.
pub fn base_url(text: &str) -> Result<String, String> {
    let url = reqwest::Url::parse(text.trim()).map_err(|_| "it is not a valid address".to_string())?;
    let host = url.host_str().unwrap_or_default();
    if host.is_empty() || !matches!(url.scheme(), "https" | "http") {
        return Err("it must start with https://".into());
    }
    if url.scheme() == "http" && !is_loopback(host) {
        return Err("it must start with https://, because http:// is only allowed on this computer".into());
    }
    if !is_bare(&url) {
        return Err("it must hold only the scheme, the host and the port".into());
    }
    Ok(url.origin().ascii_serialization())
}

fn is_bare(url: &reqwest::Url) -> bool {
    url.path() == "/" && url.query().is_none() && url.fragment().is_none() && url.username().is_empty() && url.password().is_none()
}

pub fn check_token(token: &str) -> Result<(), String> {
    if token.len() < MIN_TOKEN {
        return Err(format!("it must have at least {MIN_TOKEN} characters"));
    }
    if !token.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err("it must hold only visible ASCII characters and no space".into());
    }
    Ok(())
}

const OPTIONS: [(&str, &str); 6] = [
    ("--host", "MIKMIK_RELAY_HOST"),
    ("--port", "MIKMIK_RELAY_PORT"),
    ("--public-url", "MIKMIK_RELAY_PUBLIC_URL"),
    ("--tls-cert", "MIKMIK_RELAY_TLS_CERT"),
    ("--tls-key", "MIKMIK_RELAY_TLS_KEY"),
    ("--state-dir", "MIKMIK_RELAY_STATE_DIR"),
];

#[derive(Debug, PartialEq)]
struct Settings {
    host: String,
    port: u16,
    public_url: Option<String>,
    tls: Option<(PathBuf, PathBuf)>,
    state_dir: PathBuf,
}

fn read_options(rest: &[String]) -> Result<HashMap<&'static str, String>, String> {
    let mut given = HashMap::new();
    let mut words = rest.iter();
    while let Some(word) = words.next() {
        let (name, value) = word.split_once('=').map_or((word.as_str(), None), |(name, value)| (name, Some(value.to_string())));
        let Some((option, _)) = OPTIONS.iter().find(|(option, _)| *option == name) else {
            return Err(format!("unknown option '{name}'"));
        };
        let Some(value) = value.or_else(|| words.next().cloned()) else {
            return Err(format!("option '{name}' needs a value"));
        };
        given.insert(*option, value);
    }
    Ok(given)
}

fn tls_files(cert: Option<String>, key: Option<String>) -> Result<Option<(PathBuf, PathBuf)>, String> {
    match (cert, key) {
        (Some(cert), Some(key)) => Ok(Some((cert.into(), key.into()))),
        (None, None) => Ok(None),
        _ => Err("--tls-cert and --tls-key go together".into()),
    }
}

/// The options with the environment for the ones that the command line leaves
/// out.
fn options(rest: &[String], env: &dyn Fn(&str) -> Option<String>) -> Result<HashMap<&'static str, String>, String> {
    let mut given = read_options(rest)?;
    for (option, variable) in OPTIONS {
        if let Some(value) = env(variable).filter(|value| !value.is_empty() && !given.contains_key(option)) {
            given.insert(option, value);
        }
    }
    Ok(given)
}

fn settings(rest: &[String], env: &dyn Fn(&str) -> Option<String>) -> Result<Settings, String> {
    let mut given = options(rest, env)?;
    let port = match given.remove("--port") {
        Some(port) => port.parse().map_err(|_| format!("--port: '{port}' is not a port"))?,
        None => DEFAULT_PORT,
    };
    let public_url = given.remove("--public-url").map(|url| base_url(&url).map_err(|error| format!("--public-url: {error}"))).transpose()?;
    let tls = tls_files(given.remove("--tls-cert"), given.remove("--tls-key"))?;
    Ok(Settings {
        host: given.remove("--host").unwrap_or_else(|| "127.0.0.1".into()),
        port,
        public_url,
        tls,
        state_dir: given.remove("--state-dir").map_or_else(|| crate::config::config_dir().join("mikmik-relay"), PathBuf::from),
    })
}

fn acceptor(tls: &Option<(PathBuf, PathBuf)>) -> Result<Option<tokio_rustls::TlsAcceptor>, String> {
    let Some((cert, key)) = tls else { return Ok(None) };
    let read = |path: &PathBuf| std::fs::read_to_string(path).map_err(|error| format!("cannot read {}: {error}", path.display()));
    http::tls_acceptor(&read(cert)?, &read(key)?).map(Some)
}

async fn start(settings: &Settings, token: &str) -> Result<(Arc<Relay>, http::Server), String> {
    let relay = Arc::new(Relay {
        token: sha256(token.as_bytes()),
        public_url: settings.public_url.clone(),
        store: Store::default(),
        devices: Devices::open(&settings.state_dir, token)?,
    });
    let (admitting, answering) = (relay.clone(), relay.clone());
    let guard = http::Guard {
        admit: Arc::new(move |method: &str, target: &str, headers: &Headers| admitting.admit(method, target, headers).map_err(refused)),
        head_timeout: Duration::from_secs(30),
        idle_timeout: Duration::from_secs(120),
        body_timeout: Duration::from_secs(5 * 60),
    };
    let handler: http::Handler = Arc::new(move |request: Request| {
        let relay = answering.clone();
        async move { relay.answer(&request) }.boxed()
    });
    let server = http::serve_guarded(&settings.host, settings.port, acceptor(&settings.tls)?, guard, handler).await?;
    Ok((relay, server))
}

fn token(env: &dyn Fn(&str) -> Option<String>) -> Result<String, String> {
    let token = env(TOKEN_ENV).unwrap_or_default();
    check_token(&token).map_err(|error| format!("set {TOKEN_ENV} to the shared token of your computers: {error}. For example: openssl rand -hex 32"))?;
    Ok(token)
}

async fn serve(rest: &[String]) -> Result<(), String> {
    let env = &crate::env_registry::process_env;
    let settings = settings(rest, env)?;
    let token = token(env)?;
    let mut signals = crate::platform::Signals::new(&[crate::platform::SIGTERM, crate::platform::SIGINT]).map_err(|error| error.to_string())?;
    let (relay, server) = start(&settings, &token).await?;
    let scheme = if settings.tls.is_some() { "https" } else { "http" };
    eprintln!("MikMik relay listens on {scheme}://{}:{}", server.hostname, server.port);
    if settings.tls.is_none() && !is_loopback(&settings.host) {
        eprintln!("This address has no encryption. Put a reverse proxy with HTTPS in front of it, or set --tls-cert and --tls-key.");
    }
    let mut sweep = tokio::time::interval(SWEEP);
    loop {
        tokio::select! {
            _ = signals.recv() => break,
            _ = sweep.tick() => relay.store.sweep(Instant::now()),
        }
    }
    server.stop_now();
    Ok(())
}

pub async fn run(rest: &[String]) -> i32 {
    match serve(rest).await {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("mikmik relay: {error}");
            1
        }
    }
}

/// A relay on a free port of this computer, for the tests of the bridge.
#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    pub(crate) const TOKEN: &str = "an-example-shared-token-0123456789";

    pub(crate) struct Running {
        pub relay: Arc<Relay>,
        pub server: http::Server,
        pub directory: tempfile::TempDir,
    }

    impl Running {
        pub fn url(&self) -> String {
            format!("http://127.0.0.1:{}", self.server.port)
        }
    }

    impl Relay {
        pub(crate) fn sessions(&self) -> Vec<Value> {
            self.store.list()
        }

        /// What a client that connects now gets from this session.
        pub(crate) fn shown(&self, id: &str) -> String {
            self.store.client_page(id, 0, true).map(|page| page.text).unwrap_or_default()
        }
    }

    impl Drop for Running {
        fn drop(&mut self) {
            self.server.stop_now();
        }
    }

    pub(crate) async fn start_in(directory: tempfile::TempDir, port: u16) -> Running {
        let settings = Settings { host: "127.0.0.1".into(), port, public_url: None, tls: None, state_dir: directory.path().to_path_buf() };
        let (relay, server) = start(&settings, TOKEN).await.expect("the relay starts");
        Running { relay, server, directory }
    }

    pub(crate) async fn start_relay() -> Running {
        start_in(tempfile::tempdir().expect("a directory for the relay"), 0).await
    }
}

#[cfg(test)]
#[path = "relay_tests.rs"]
mod tests;

#[cfg(test)]
mod session_tests;
