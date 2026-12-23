//! The endpoints for the computers. They are the part of the bridge protocol
//! that `/remote-control` speaks, so a session needs no second transport.

use std::sync::Arc;
use std::time::Instant;

use serde_json::{json, Value};

use super::state::{refuse, About, Refusal};
use super::{bearer, json_body, reply, stream, Relay};
use crate::bridge::api::code_session_form;
use crate::http_service::http::{Body, Headers, Request, Response};
use crate::http_service::session::sha256;
use crate::util::ValueExt;

const SMALL_BODY: usize = 64 * 1024;
const EVENTS_BODY: usize = 32 * 1024 * 1024;
/// A worker token works until the next one replaces it, so a session never
/// needs a new one because of its age.
const TOKEN_SECONDS: u64 = 10 * 365 * 24 * 60 * 60;

#[derive(Debug, PartialEq)]
pub enum Call<'a> {
    Create,
    Attach(&'a str),
    Worker(&'a str, Op),
    Archive(&'a str),
    Unarchive,
    Title(&'a str),
    Rename(&'a str),
    Presence(&'a str),
    Share,
    File(&'a str),
    Pairing,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Op {
    Read,
    Put,
    Events,
    Delivered,
    Heartbeat,
    Stream,
}

fn operation(method: &str, rest: &[&str]) -> Option<Op> {
    match (method, rest) {
        ("GET", []) => Some(Op::Read),
        ("PUT", []) => Some(Op::Put),
        ("POST", ["events"]) => Some(Op::Events),
        ("POST", ["events", "delivery"]) => Some(Op::Delivered),
        ("GET", ["events", "stream"]) => Some(Op::Stream),
        ("POST", ["heartbeat"]) => Some(Op::Heartbeat),
        _ => None,
    }
}

fn code_session<'a>(method: &str, rest: &[&'a str]) -> Option<Call<'a>> {
    match (method, rest) {
        ("POST", []) => Some(Call::Create),
        ("POST", &[id, "bridge"]) => Some(Call::Attach(id)),
        ("POST", &[id, "client", "presence"]) => Some(Call::Presence(id)),
        ("GET", [_, "share"]) => Some(Call::Share),
        (_, &[id, "worker", ref rest @ ..]) => operation(method, rest).map(|op| Call::Worker(id, op)),
        _ => None,
    }
}

fn session<'a>(method: &str, rest: &[&'a str]) -> Option<Call<'a>> {
    match (method, rest) {
        ("GET", &[id]) => Some(Call::Title(id)),
        ("PATCH", &[id]) => Some(Call::Rename(id)),
        ("POST", &[id, "archive"]) => Some(Call::Archive(id)),
        ("POST", [_, "unarchive"]) => Some(Call::Unarchive),
        _ => None,
    }
}

pub fn route<'a>(method: &str, parts: &[&'a str]) -> Option<Call<'a>> {
    match parts {
        ["v1", "code", "sessions", rest @ ..] => code_session(method, rest),
        ["v1", "sessions", rest @ ..] => session(method, rest),
        ["v1", "relay", "pairing"] if method == "POST" => Some(Call::Pairing),
        &["api", "oauth", "files", id, "content"] if method == "GET" => Some(Call::File(id)),
        _ => None,
    }
}

/// Checks the credential of a call and gives the largest body it may have.
pub fn admit(relay: &Relay, call: &Call, headers: &Headers) -> Result<usize, Refusal> {
    let token = bearer(headers).unwrap_or_default();
    if let Call::Worker(id, _) = call {
        return relay.store.check_worker(id, &token).map(|()| EVENTS_BODY);
    }
    if !relay.is_shared_token(&token) {
        return refuse(401, "unauthorized", "The relay token is not valid.");
    }
    Ok(SMALL_BODY)
}

pub fn answer(relay: &Arc<Relay>, call: Call, request: &Request) -> Response {
    match call {
        Call::Worker(id, Op::Stream) => events(relay, id, request).unwrap_or_else(super::refused),
        Call::File(id) => file(relay, id).unwrap_or_else(super::refused),
        call => reply(perform(relay, call, request)),
    }
}

fn perform(relay: &Arc<Relay>, call: Call, request: &Request) -> Result<Value, Refusal> {
    let store = &relay.store;
    match call {
        Call::Create => store.create(About::read(&json_body(request)?)).map(|id| json!({"session": {"id": id}})),
        Call::Attach(id) => attach(relay, id, &json_body(request)?),
        Call::Worker(id, op) => serve_worker(relay, id, op, request),
        Call::Archive(id) => {
            store.remove(&code_session_form(id));
            Ok(json!({}))
        }
        Call::Title(id) => store.title(&code_session_form(id)).map(|title| json!({"title": title})),
        Call::Rename(id) => store.rename(&code_session_form(id), json_body(request)?.str_at("title").unwrap_or_default()).map(|()| json!({})),
        Call::Presence(id) => store.heard(id).map(|()| json!({})),
        Call::Share => Ok(json!({"effective_visibility": "private"})),
        Call::Pairing => Ok(pairing(relay)),
        Call::Unarchive | Call::File(_) => Ok(json!({})),
    }
}

fn attach(relay: &Relay, id: &str, body: &Value) -> Result<Value, Refusal> {
    let attached = relay.store.attach(id, About::read(body))?;
    Ok(json!({
        "worker_jwt": attached.token,
        "api_base_url": "",
        "expires_in": TOKEN_SECONDS,
        "worker_epoch": attached.epoch,
        "url": relay.public_url,
    }))
}

fn pairing(relay: &Relay) -> Value {
    json!({
        "code": relay.devices.new_code(Instant::now()),
        "expires_in": super::devices::CODE_LIFETIME.as_secs(),
        "url": relay.public_url,
    })
}

fn serve_worker(relay: &Relay, id: &str, op: Op, request: &Request) -> Result<Value, Refusal> {
    let store = &relay.store;
    match op {
        Op::Read | Op::Heartbeat | Op::Stream => store.heard(id)?,
        Op::Put => store.put_worker(id, &json_body(request)?)?,
        Op::Events => store.take_events(id, &json_body(request)?)?,
        Op::Delivered => store.delivered(id, &json_body(request)?)?,
    }
    Ok(json!({}))
}

fn events(relay: &Arc<Relay>, id: &str, request: &Request) -> Result<Response, Refusal> {
    let worker = sha256(bearer(&request.headers).unwrap_or_default().as_bytes());
    let url = request.parsed_url();
    let after = url.query_pairs().find(|(name, _)| name == "from_sequence_num").and_then(|(_, value)| value.parse().ok()).unwrap_or(0);
    let changed = relay.store.watch(id)?;
    let (relay, id) = (relay.clone(), id.to_string());
    Ok(stream(changed, after, move |after, _| relay.store.worker_page(&id, &worker, after)))
}

fn file(relay: &Relay, id: &str) -> Result<Response, Refusal> {
    let Some(bytes) = relay.store.take_file(id) else {
        return refuse(404, "file_not_found", "The relay does not have this file.");
    };
    let mut response = Response::empty(200).with_header("content-type", "application/octet-stream").with_header("cache-control", "no-store");
    response.body = Body::Full(bytes.to_vec());
    Ok(response)
}
