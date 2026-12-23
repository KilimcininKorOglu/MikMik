//! The endpoints for phones and browsers, version 1. `docs/relay.md` describes
//! them for the authors of other clients.

use std::sync::Arc;
use std::time::Instant;

use serde_json::{json, Value};

use super::devices::{Device, Kind};
use super::state::{refuse, Answer, Refusal, Say, MAX_MESSAGE_BYTES};
use super::{bearer, json_body, refused, reply, stream, Relay};
use crate::http_service::http::{Headers, Request, Response};
use crate::util::ValueExt;

const SIGN_IN_BODY: usize = 4 * 1024;
const MESSAGE_BODY: usize = 2 * 1024 * 1024;
const COOKIE: &str = "__Host-mikmik_relay";
/// The longest lifetime that browsers keep a cookie for: 400 days.
const COOKIE_SECONDS: u64 = 400 * 24 * 60 * 60;

#[derive(Debug, PartialEq)]
pub enum Call<'a> {
    Pair,
    Login,
    Devices,
    RemoveDevice(&'a str),
    Sessions,
    Events(&'a str),
    File(&'a str),
    Message(&'a str),
    Decide(&'a str, &'a str),
    Interrupt(&'a str),
}

pub fn route<'a>(method: &str, parts: &[&'a str]) -> Option<Call<'a>> {
    match parts {
        &["client", "v1", "sessions", id, ref rest @ ..] => session(method, id, rest),
        ["client", "v1", rest @ ..] => account(method, rest),
        _ => None,
    }
}

fn account<'a>(method: &str, rest: &[&'a str]) -> Option<Call<'a>> {
    match (method, rest) {
        ("POST", ["pair"]) => Some(Call::Pair),
        ("POST", ["login"]) => Some(Call::Login),
        ("GET", ["devices"]) => Some(Call::Devices),
        ("DELETE", &["devices", id]) => Some(Call::RemoveDevice(id)),
        ("GET", ["sessions"]) => Some(Call::Sessions),
        _ => None,
    }
}

fn session<'a>(method: &str, id: &'a str, rest: &[&'a str]) -> Option<Call<'a>> {
    match (method, rest) {
        ("GET", ["events"]) => Some(Call::Events(id)),
        ("POST", ["files"]) => Some(Call::File(id)),
        ("POST", ["messages"]) => Some(Call::Message(id)),
        ("POST", &["permissions", request]) => Some(Call::Decide(id, request)),
        ("POST", ["interrupt"]) => Some(Call::Interrupt(id)),
        _ => None,
    }
}

fn cookie(headers: &Headers) -> Option<String> {
    let cookies = headers.get("cookie")?;
    let value = cookies.split(';').filter_map(|pair| pair.trim().split_once('=')).find(|(name, _)| *name == COOKIE).map(|(_, value)| value.to_string());
    value
}

/// Whether the page that sent the request is the relay's own page.
fn own_origin(relay: &Relay, origin: &str, headers: &Headers) -> bool {
    let host = origin.split_once("://").map(|(_, host)| host);
    relay.public_url.as_deref() == Some(origin) || (host.is_some() && host == headers.get("host").as_deref())
}

fn check_origin(relay: &Relay, headers: &Headers, needed: bool) -> Result<(), Refusal> {
    let allowed = match headers.get("origin") {
        Some(origin) => own_origin(relay, &origin, headers),
        None => !needed,
    };
    if allowed {
        return Ok(());
    }
    refuse(403, "wrong_origin", "The request comes from another site. Set --public-url when a proxy changes the host name.")
}

fn unknown_device<T>() -> Result<T, Refusal> {
    refuse(401, "unauthorized", "This device is not signed in to the relay.")
}

/// The device that sends a request. A browser sends its cookie on its own, so a
/// change that a cookie signs must also come from the relay's page.
fn device(relay: &Relay, method: &str, headers: &Headers) -> Result<Device, Refusal> {
    if let Some(token) = bearer(headers) {
        return relay.devices.find(&token).map_or_else(unknown_device, Ok);
    }
    let Some(found) = cookie(headers).and_then(|cookie| relay.devices.find(&cookie)) else { return unknown_device() };
    if method != "GET" {
        check_origin(relay, headers, true)?;
    }
    Ok(found)
}

/// Checks the credential of a call and gives the largest body it may have.
pub fn admit(relay: &Relay, call: &Call, method: &str, headers: &Headers) -> Result<usize, Refusal> {
    if matches!(call, Call::Pair | Call::Login) {
        return check_origin(relay, headers, false).map(|()| SIGN_IN_BODY);
    }
    device(relay, method, headers)?;
    Ok(match call {
        Call::File(_) => MAX_MESSAGE_BYTES,
        _ => MESSAGE_BODY,
    })
}

pub fn answer(relay: &Arc<Relay>, call: Call, request: &Request) -> Response {
    if matches!(call, Call::Pair | Call::Login) {
        return sign_in(relay, call == Call::Pair, request).unwrap_or_else(refused);
    }
    let device = match device(relay, &request.method, &request.headers) {
        Ok(device) => device,
        Err(refusal) => return refused(refusal),
    };
    match call {
        Call::Events(id) => events(relay, id, device.id, request).unwrap_or_else(refused),
        Call::RemoveDevice(id) => remove_device(relay, id, &device),
        call => reply(perform(relay, call, &device, request)),
    }
}

fn sign_in(relay: &Relay, pairing: bool, request: &Request) -> Result<Response, Refusal> {
    let body = json_body(request)?;
    let Some(kind) = body.str_at("kind").and_then(Kind::read) else {
        return refuse(400, "invalid_kind", "The kind of a device is web, ios or android.");
    };
    let valid = if pairing {
        relay.devices.take_code(body.str_at("code").unwrap_or_default(), Instant::now())
    } else {
        relay.is_shared_token(body.str_at("token").unwrap_or_default())
    };
    if !valid {
        let message = if pairing { "This code is not valid any more. Show a new QR code on the computer." } else { "The relay token is not valid." };
        return refuse(401, "unauthorized", message);
    }
    let (device, credential) = relay.devices.add(body.str_at("name").unwrap_or_default(), kind)?;
    let mut view = json!({"device": device.view(true)});
    if kind == Kind::Web {
        // The page never sees its credential.
        return Ok(reply(Ok(view)).with_header("set-cookie", set_cookie(&credential, COOKIE_SECONDS)));
    }
    view["token"] = json!(credential);
    Ok(reply(Ok(view)))
}

fn set_cookie(value: &str, seconds: u64) -> String {
    format!("{COOKIE}={value}; Path=/; Max-Age={seconds}; HttpOnly; Secure; SameSite=Strict")
}

fn remove_device(relay: &Relay, id: &str, caller: &Device) -> Response {
    if let Err(refusal) = relay.devices.remove(id) {
        return refused(refusal);
    }
    relay.store.wake_all();
    let response = reply(Ok(json!({})));
    if id == caller.id { response.with_header("set-cookie", set_cookie("", 0)) } else { response }
}

fn perform(relay: &Relay, call: Call, device: &Device, request: &Request) -> Result<Value, Refusal> {
    let done = |()| json!({});
    match call {
        Call::Devices => Ok(json!({"devices": relay.devices.views(&device.id)})),
        Call::Sessions => Ok(json!({"sessions": relay.store.list()})),
        Call::File(id) => upload(relay, id, request),
        Call::Message(id) => {
            let say = message(&json_body(request)?, device.kind)?;
            let sent = json!({"id": say.id});
            relay.store.say(id, say).map(|()| sent)
        }
        Call::Decide(id, request_id) => relay.store.decide(id, request_id, decision(&json_body(request)?)?).map(done),
        Call::Interrupt(id) => relay.store.interrupt(id).map(done),
        Call::Pair | Call::Login | Call::Events(_) | Call::RemoveDevice(_) => Ok(json!({})),
    }
}

fn upload(relay: &Relay, id: &str, request: &Request) -> Result<Value, Refusal> {
    let url = request.parsed_url();
    let name = url.query_pairs().find(|(name, _)| name == "name").map(|(_, value)| value.into_owned()).unwrap_or_default();
    relay.store.add_file(id, &name, request.body.clone()).map(|file| json!({"file": file}))
}

fn message(body: &Value, kind: Kind) -> Result<Say, Refusal> {
    let id = match body.get("id") {
        None | Some(Value::Null) => uuid::Uuid::new_v4(),
        Some(id) => match id.as_str().and_then(|id| uuid::Uuid::parse_str(id).ok()) {
            Some(id) => id,
            None => return refuse(400, "invalid_id", "The id of a message is a UUID."),
        },
    };
    let files = match body.get("files") {
        None | Some(Value::Null) => Some(Vec::new()),
        Some(files) => files.as_array().and_then(|files| files.iter().map(|file| file.as_str().map(str::to_string)).collect()),
    };
    let Some(files) = files else {
        return refuse(400, "invalid_files", "The files of a message are a list of file ids.");
    };
    Ok(Say { id: id.to_string(), text: body.str_at("text").unwrap_or_default().to_string(), files, platform: kind.platform() })
}

fn decision(body: &Value) -> Result<Answer, Refusal> {
    let (allow, for_session) = match body.str_at("decision") {
        Some("allow") => (true, false),
        Some("allow_session") => (true, true),
        Some("deny") => (false, false),
        _ => return refuse(400, "invalid_decision", "The decision is allow, allow_session or deny."),
    };
    let answers = match body.get("answers") {
        None | Some(Value::Null) => None,
        Some(Value::Object(answers)) => Some(answers.clone()),
        Some(_) => return refuse(400, "invalid_answers", "The answers are an object with one entry for each question."),
    };
    Ok(Answer { allow, for_session, answers, message: body.str_at("message").map(str::to_string) })
}

fn events(relay: &Arc<Relay>, id: &str, device: String, request: &Request) -> Result<Response, Refusal> {
    let url = request.parsed_url();
    let asked = url.query_pairs().find(|(name, _)| name == "after").map(|(_, value)| value.into_owned());
    // A browser that reconnects names the last event itself.
    let after = request.headers.get("last-event-id").or(asked).and_then(|value| value.parse().ok()).unwrap_or(0);
    let changed = relay.store.watch(id)?;
    let (relay, id) = (relay.clone(), id.to_string());
    Ok(stream(changed, after, move |after, first| {
        if !relay.devices.has(&device) {
            return None;
        }
        relay.store.client_page(&id, after, first)
    }))
}
