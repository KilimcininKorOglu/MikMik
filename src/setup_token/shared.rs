//! The browser callback of a sign-in. The dialog of `mikmik setup-token` is in
//! the crate `mikmik-screen`.

use std::time::Duration;

use base64::Engine;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub fn random_b64() -> String {
    let mut bytes = Vec::with_capacity(32);
    bytes.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    bytes.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

pub fn open_browser(url: &str) {
    crate::platform::opener::spawn_url(url);
}

pub enum Incoming {
    Code(String, Option<tokio::net::TcpStream>),
    Failed(String),
    Denied { error: String, description: Option<String>, uri: Option<String> },
}

pub const ACCOUNT_ON_HOLD: &str = "account_on_hold";

pub fn denial_message(error: &str, description: Option<&str>) -> String {
    match description {
        Some(description) => format!("{error}: {description}"),
        None => error.to_string(),
    }
}

pub fn query_value(target: &str, key: &str) -> Option<String> {
    let url = reqwest::Url::parse(&format!("http://localhost{target}")).ok()?;
    url.query_pairs().find(|(name, _)| name == key).map(|(_, value)| value.into_owned())
}

pub async fn respond(socket: &mut tokio::net::TcpStream, status: &str, headers: &str, body: &str) {
    let response = format!("HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
    let _ = socket.write_all(response.as_bytes()).await;
    let _ = socket.shutdown().await;
}

pub async fn serve_callback(listener: tokio::net::TcpListener, state: String, deliver: tokio::sync::mpsc::UnboundedSender<Incoming>) {
    loop {
        let Ok((mut socket, _)) = listener.accept().await else { return };
        let mut head = vec![0u8; 16 * 1024];
        let Ok(Ok(read)) = tokio::time::timeout(Duration::from_secs(10), socket.read(&mut head)).await else { continue };
        let text = String::from_utf8_lossy(&head[..read]).into_owned();
        let target = text.lines().next().and_then(|line| line.split_whitespace().nth(1)).unwrap_or("/").to_string();
        if target.split('?').next() != Some("/callback") {
            respond(&mut socket, "404 Not Found", "", "").await;
            continue;
        }
        let code = query_value(&target, "code").filter(|code| !code.is_empty());
        let error = query_value(&target, "error").filter(|error| !error.is_empty());
        let answer_errors = || crate::config::growthbook_feature("tengu_lively_beaver") == Some(Value::Bool(true));
        if let (None, Some(error)) = (&code, error) {
            if answer_errors() {
                if query_value(&target, "state").as_deref() != Some(state.as_str()) {
                    respond(&mut socket, "400 Bad Request", "", "Invalid state parameter").await;
                    let _ = deliver.send(Incoming::Failed("Invalid state parameter".into()));
                    continue;
                }
                let description = query_value(&target, "error_description");
                let on_hold = description.as_deref() == Some(ACCOUNT_ON_HOLD);
                let body = if on_hold {
                    "Your account is on hold. You can close this window."
                } else {
                    "Sign-in was canceled or failed. You can close this window."
                };
                respond(&mut socket, "200 OK", "Content-Type: text/plain; charset=utf-8\r\n", body).await;
                let uri = on_hold.then(|| crate::oauth::on_hold_url(query_value(&target, "error_uri").as_deref()));
                let _ = deliver.send(Incoming::Denied { error, description, uri });
                return;
            }
        }
        let Some(code) = code else {
            respond(&mut socket, "400 Bad Request", "", "Authorization code not found").await;
            let _ = deliver.send(Incoming::Failed("No authorization code received".into()));
            continue;
        };
        if query_value(&target, "state").as_deref() != Some(state.as_str()) {
            respond(&mut socket, "400 Bad Request", "", "Invalid state parameter").await;
            let _ = deliver.send(Incoming::Failed("Invalid state parameter".into()));
            continue;
        }
        let _ = deliver.send(Incoming::Code(code, Some(socket)));
        return;
    }
}

pub async fn run() -> i32 {
    (crate::programs::screen().setup_token)().await
}
