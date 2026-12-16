use serde_json::{json, Map, Value};
use std::future::Future;

use tokio::io::{AsyncBufRead, AsyncBufReadExt};

use super::device::{self, Request, SignIn, Status};
use super::selection::Target;

const VERSION: u64 = 1;

fn shown_url(url: &str) -> String {
    super::address::shown(url)
}

fn prompt(status: &Status, url: &str) -> Option<Map<String, Value>> {
    let fields = |shown: &str, label: &str, title: String, detail: Option<String>, confirm: &str| {
        let mut map = Map::new();
        map.insert("shown".into(), json!(shown));
        map.insert("shownLabel".into(), json!(label));
        map.insert("title".into(), json!(title));
        if let Some(detail) = detail {
            map.insert("detail".into(), json!(detail));
        }
        map.insert("confirmLabel".into(), json!(confirm));
        map.insert("cancelLabel".into(), json!("Cancel sign-in"));
        map
    };
    match status {
        Status::UrlInput => Some(fields(&shown_url(url), "Gateway URL:", "Sign in to Cloud gateway?".into(), None, "Sign in")),
        Status::TrustPrompt { hostname, fingerprint, previously_pinned, route, .. } => {
            let mut detail = vec![if previously_pinned.is_some() { device::CERTIFICATE_CHANGED.to_string() } else { device::FIRST_TRUST.to_string() }];
            if let Some(route) = route {
                detail.push(format!("Connecting {route}"));
            }
            Some(fields(fingerprint, device::FINGERPRINT_LABEL, format!("Trust gateway {hostname}?"), Some(detail.join("\n\n")), device::TRUST_LABEL))
        }
        Status::ConfirmAccount { email, .. } => Some(fields(email, "Account:", "Signed in to Cloud gateway".into(), Some(device::ACCOUNT_WARNING.into()), device::CONTINUE_LABEL)),
        _ => None,
    }
}

fn openable(url: &str) -> Option<String> {
    reqwest::Url::parse(url).ok().filter(|url| matches!(url.scheme(), "http" | "https")).map(|url| url.to_string())
}

pub(crate) fn line(status: &Status, url: &str) -> String {
    let mut out = Map::new();
    out.insert("version".into(), json!(VERSION));
    out.insert("state".into(), json!(status.name()));
    if let Some(fields) = prompt(status, url) {
        out.extend(fields);
    }
    match status {
        Status::Polling { user_code, verification_uri, browser_url, .. } => {
            out.insert("detail".into(), json!(device::CONFIRM_CODE));
            out.insert("userCode".into(), json!(super::clean(user_code)));
            out.insert("verificationUriLabel".into(), json!(device::BROWSER_FALLBACK));
            if let Some(uri) = openable(verification_uri) {
                out.insert("verificationUri".into(), json!(uri));
            }
            if let Some(uri) = openable(browser_url) {
                out.insert("browserUrl".into(), json!(uri));
            }
        }
        Status::Error { message, detail } => {
            out.insert("message".into(), json!(super::clean(message)));
            if let Some(detail) = detail.as_deref().filter(|detail| !detail.is_empty()) {
                out.insert("detail".into(), json!(super::clean(detail)));
            }
        }
        _ => {}
    }
    Value::Object(out).to_string()
}

fn error_line(message: &str) -> String {
    line(&Status::Error { message: message.to_string(), detail: None }, "")
}

pub(crate) async fn run(target: Target, input: impl AsyncBufRead + Unpin + Send + 'static, mut write: impl FnMut(String), abort: impl Future<Output = ()>) -> bool {
    let Some(url) = target.url.clone() else {
        write(error_line(device::NO_GATEWAY_URL));
        return false;
    };
    let url = match super::address::normalize(&url) {
        Ok(url) => url,
        Err(error) => {
            write(error_line(&error));
            return false;
        }
    };
    let sign_in = SignIn::new(|_| {});
    let request = Request { url: url.clone(), named_by: target.named_by, internal_networks: target.internal_networks.clone() };
    let mut statuses = sign_in.subscribe();
    let reader = tokio::spawn(read_answers(sign_in.clone(), input, request, url.clone()));
    let mut abort = std::pin::pin!(abort);
    let mut aborted = false;
    let mut status = sign_in.status();
    let ok = loop {
        if !matches!(status, Status::Cancelled) {
            write(line(&status, &url));
        }
        match status {
            Status::Done { .. } => break true,
            Status::Error { .. } | Status::Cancelled => break false,
            _ => {}
        }
        tokio::select! {
            changed = statuses.changed() => {
                if changed.is_err() {
                    break false;
                }
            }
            () = &mut abort, if !aborted => {
                aborted = true;
                cancel(&sign_in);
            }
        }
        status = statuses.borrow_and_update().clone();
    };
    reader.abort();
    if let Some(revoking) = sign_in.take_revoking() {
        let _ = revoking.await;
    }
    ok
}

fn cancel(sign_in: &SignIn) {
    if !matches!(sign_in.status(), Status::Saving { .. } | Status::Done { .. }) {
        sign_in.cancel();
    }
}

async fn read_answers(sign_in: SignIn, input: impl AsyncBufRead + Unpin, request: Request, url: String) {
    let mut lines = input.lines();
    loop {
        let next = match lines.next_line().await {
            Ok(Some(next)) => next,
            Ok(None) => break,
            Err(error) => {
                super::log("ERROR", &format!("[gateway-login] reading answers failed: {error}"));
                break;
            }
        };
        let status = sign_in.status();
        let answer = serde_json::from_str::<Value>(&next).ok();
        let fits = answer.as_ref().is_some_and(|answer| {
            answer.get("state").and_then(Value::as_str) == Some(status.name())
                && answer.get("accept") == Some(&Value::Bool(true))
                && answer.get("shown").and_then(Value::as_str).is_some_and(|shown| prompt(&status, &url).and_then(|fields| fields.get("shown").cloned()) == Some(json!(shown)))
        });
        if !fits {
            break;
        }
        match status {
            Status::UrlInput => {
                sign_in.connect(request.clone());
            }
            Status::TrustPrompt { .. } => {
                sign_in.trust();
            }
            Status::ConfirmAccount { .. } => {
                sign_in.confirm_account();
            }
            _ => {}
        }
    }
    cancel(&sign_in);
}
