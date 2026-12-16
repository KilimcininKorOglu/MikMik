use base64::Engine;
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;

#[derive(Debug)]
pub(super) enum Report {
    Waiting(String),
    CodeReceived,
    Minted(String),
    Failed { message: String, verbatim: bool, retry: bool },
}

pub(super) struct Flow {
    pub reports: mpsc::UnboundedReceiver<Report>,
    pasted: mpsc::UnboundedSender<String>,
    task: tokio::task::JoinHandle<()>,
}

impl Flow {
    pub(super) fn paste_code(&self, code: String) {
        let _ = self.pasted.send(code);
    }
}

impl Drop for Flow {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn on_hold(uri: Option<&str>) -> String {
    format!("This account is on hold and can't sign in. View details or appeal: {}", uri.unwrap_or_default())
}

pub(super) fn start() -> Flow {
    let (report, reports) = mpsc::unbounded_channel();
    let (pasted, mut codes) = mpsc::unbounded_channel::<String>();
    let task = tokio::spawn(async move {
        let failed = |message: String| Report::Failed { message, verbatim: false, retry: true };
        let endpoints = match crate::oauth::endpoints() {
            Ok(endpoints) => endpoints,
            Err(error) => {
                let _ = report.send(failed(error.to_string()));
                return;
            }
        };
        let verifier = crate::setup_token::random_b64();
        let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let state = crate::setup_token::random_b64();
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.ok();
        let port = listener.as_ref().and_then(|listener| listener.local_addr().ok()).map_or(0, |address| address.port());
        let manual = crate::setup_token::authorize_url(&endpoints, &endpoints.manual_redirect_url, &challenge, &state);
        let (deliver, mut incoming) = mpsc::unbounded_channel();
        let automatic = listener.map(|listener| {
            tokio::spawn(crate::setup_token::serve_callback(listener, state.clone(), deliver.clone()));
            crate::setup_token::authorize_url(&endpoints, &format!("http://localhost:{port}/callback"), &challenge, &state)
        });
        let _held = deliver;
        let _ = report.send(Report::Waiting(manual));
        if let Some(automatic) = &automatic {
            crate::setup_token::open_browser(automatic);
        }
        let (code, socket) = loop {
            tokio::select! {
                arrived = incoming.recv() => match arrived {
                    Some(crate::setup_token::Incoming::Code(code, socket)) => break (code, socket),
                    Some(crate::setup_token::Incoming::Failed(message)) => {
                        let _ = report.send(failed(message));
                        return;
                    }
                    Some(crate::setup_token::Incoming::Denied { error, description, uri }) => {
                        let message = if description.as_deref() == Some(crate::setup_token::ACCOUNT_ON_HOLD) {
                            Report::Failed { message: on_hold(uri.as_deref()), verbatim: true, retry: false }
                        } else {
                            failed(crate::setup_token::denial_message(&error, description.as_deref()))
                        };
                        let _ = report.send(message);
                        return;
                    }
                    None => {}
                },
                code = codes.recv() => if let Some(code) = code { break (code, None) },
            }
        };
        let _ = report.send(Report::CodeReceived);
        let redirect = if socket.is_some() { format!("http://localhost:{port}/callback") } else { endpoints.manual_redirect_url.clone() };
        let exchanged = crate::setup_token::exchange(&endpoints, &code, &verifier, &state, &redirect, socket.is_none()).await;
        if let Some(mut socket) = socket {
            let location = format!("Location: {}\r\n", endpoints.claude_ai_success_url);
            crate::setup_token::respond(&mut socket, "302 Found", &location, "").await;
        }
        match exchanged {
            Ok((token, _)) => {
                let _ = crate::oauth::fetch_profile(&endpoints, &token).await;
                let _ = report.send(Report::Minted(token));
            }
            Err(message) => {
                let _ = report.send(failed(message));
            }
        }
    });
    Flow { reports, pasted, task }
}
