use super::*;
use super::super::{CancelOnDrop, Completions, HttpSseDecoder, PostReply, PostTo, RpcError};
use futures_util::StreamExt;
use std::collections::{BTreeMap, HashSet};
use tokio::sync::watch;

const STREAM: &str = "claudecode/eventStream";
const LIMIT: usize = 64 * 1024;
const ENDED: &str = "Ended by the server";
const NO_POSITION: &str = "[The server's first answer gave this subscription no position in its events, so it may miss some or all of them. Check the current state with the server's tools where it matters, and do not take silence to mean that nothing happened.]";

fn log(text: &str) { crate::skills::debug_log_line(text); }

// A route belongs to one actual transport, not to a server name. A slow
// consumer loses its stream rather than blocking all tools on that server.
pub(in crate::mcp) struct Routes {
    senders: parking_lot::Mutex<BTreeMap<String, mpsc::Sender<Value>>>,
    changes: watch::Sender<()>,
}

impl Default for Routes {
    fn default() -> Self { Self { senders: Default::default(), changes: watch::channel(()).0 } }
}

impl Routes {
    pub(super) fn subscribe(&self) -> watch::Receiver<()> { self.changes.subscribe() }
    pub(super) fn changed(&self) { self.changes.send_replace(()); }
    pub(in crate::mcp) fn closed(&self) {
        log("events: closing the connection, for the server has closed its stdout");
        self.senders.lock().clear();
    }
    pub(in crate::mcp) fn route(&self, value: &Value) -> bool {
        if value.str_at("jsonrpc") != Some("2.0") { return false; }
        let id = match value.str_at("method") {
            Some("notifications/events/list_changed") if value.get("id").is_none() => { self.changed(); return true; }
            Some(method) if method.starts_with("notifications/events/") && value.get("id").is_none() => {
                value.pointer("/params/_meta").and_then(|meta| meta.str_at(STREAM).or_else(|| meta.str_at(modern::META_SUBSCRIPTION)))
            }
            None => value.str_at("id"),
            _ => return false,
        };
        let Some(id) = id else { return false };
        let mut senders = self.senders.lock();
        let Some(sender) = senders.get(id) else { return false };
        if value.to_string().len() > LIMIT {
            log("events: a stream was cut, for one event held more than is read");
            senders.remove(id);
        } else if sender.try_send(value.clone()).is_err() {
            log("events/stream: hanging up, for more has come than could be read");
            senders.remove(id);
        }
        true
    }
}

struct Stream {
    id: String,
    connection: Completions,
    shared: SharedClient,
    reader: Option<tokio_util::task::AbortOnDropHandle<()>>,
    ended: bool,
}

impl Drop for Stream {
    fn drop(&mut self) {
        if let Some(routes) = self.connection.0.events.get() { routes.senders.lock().remove(&self.id); }
        if !self.ended {
            let cancel = json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":self.id}});
            let shared = self.shared.clone();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move { let _ = inflight::send_detached(&shared, &cancel).await; });
            }
        }
    }
}

async fn read_http(response: reqwest::Response, id: String, tx: mpsc::Sender<Value>) {
    let mut decoder = HttpSseDecoder::with_limit(LIMIT);
    let mut bytes = response.bytes_stream();
    let (mut last, mut retry) = (String::new(), None);
    while let Some(Ok(chunk)) = bytes.next().await {
        for byte in chunk {
            let value = match decoder.push(byte, &mut last, &mut retry) {
                Ok(Some(value)) => value,
                Ok(None) => continue,
                Err(_) => { log("events/stream: cut by a line too long to read"); return; }
            };
            if value.str_at("jsonrpc") != Some("2.0") { continue; }
            if let Some(actual) = value.get("id") {
                if actual.as_str() != Some(id.as_str()) || value.get("method").is_some() { continue; }
            } else if !value.str_at("method").is_some_and(|m| m.starts_with("notifications/events/")) { continue; }
            if tx.send(value).await.is_err() { return; }
        }
    }
}

pub(super) fn headers(row: &Value, arguments: &Value, http: bool) -> Result<Vec<(String, String)>, ()> {
    let declarations = modern::scan_header_declarations(&row["inputSchema"]).map_err(|_| ())?;
    if !http { return Ok(Vec::new()); }
    let headers = modern::param_headers(&declarations, arguments);
    let present = declarations.iter().filter(|decl| decl.path.iter().try_fold(arguments, |v, key| v.get(key)).is_some()).count();
    if headers.len() != present { return Err(()); }
    Ok(headers)
}

fn keep(rows: &mut Vec<Value>, seen: &mut HashSet<String>, row: &Value) {
    let Some(name) = row.non_empty_str("name") else { return };
    if seen.contains(name) || !row["inputSchema"].is_object() || !row["payloadSchema"].is_object() || row.to_string().len() > LIMIT { return; }
    if modern::scan_header_declarations(&row["inputSchema"]).is_err() {
        log("events/list: left out 1 event types whose x-mcp-header annotations are invalid");
        return;
    }
    seen.insert(name.to_string());
    rows.push(row.clone());
}

impl Source {
    async fn request(&self, method: &str, params: Value, headers: Vec<(String, String)>) -> anyhow::Result<Value> {
        let mut changes = lifecycle_state(&self.server).subscribe();
        let mut client = self.shared.lock().await;
        anyhow::ensure!(self.current().await && client.generation == self.generation, BLOCKED);
        let request = inflight::Request::start(&mut client, method, params, false, 0)?;
        drop(client);
        let mut cancel = CancelOnDrop { shared: self.shared.clone(), id: request.id(), armed: true };
        tokio::select! {
            _ = changes.changed() => anyhow::bail!(BLOCKED),
            result = request.event(&self.shared, headers) => {
                cancel.armed = false;
                anyhow::ensure!(self.current().await, BLOCKED);
                result
            }
        }
    }

    pub(super) async fn list(&self) -> anyhow::Result<Vec<Value>> {
        let (mut rows, mut names, mut cursors) = (Vec::new(), HashSet::new(), HashSet::new());
        let mut params = json!({});
        let mut room = 1024 * 1024;
        loop {
            let page = self.request("events/list", params, Vec::new()).await?;
            for row in page.array_at("events").ok_or_else(|| anyhow::anyhow!(UNREADABLE))? {
                let before = rows.len();
                keep(&mut rows, &mut names, row);
                if rows.len() != before {
                    let size = row.to_string().len();
                    if size > room { rows.pop(); return Ok(rows); }
                    room -= size;
                }
            }
            let Some(next) = page.non_empty_str("nextCursor") else { break };
            if next.len() > LIMIT || cursors.len() >= 100 || !cursors.insert(next.to_owned()) { break; }
            params = json!({"cursor":next});
        }
        Ok(rows)
    }
}

#[derive(Debug)]
enum Failure { Retry, End(&'static str) }

fn transport_failure(error: anyhow::Error) -> Failure {
    if super::super::is_needs_auth(&error) || error.is::<super::super::ConfiguredAuthorizationRejected>() {
        return Failure::End("access was refused or revoked.");
    }
    refusal(error.downcast_ref::<RpcError>().and_then(|e| e.code))
}

fn refusal(code: Option<i64>) -> Failure {
    match code {
        Some(-32602) => Failure::End(BAD_ARGS),
        Some(-32601) => Failure::End("the server does not offer this subscription."),
        Some(-32600) => Failure::End("the server refused the request."),
        _ => Failure::Retry,
    }
}

impl Subscription {
    fn params(&self, cursor: Option<&str>) -> Value {
        let mut params = json!({"name":self.row["name"],"arguments":self.input.get("arguments").cloned().unwrap_or_else(|| json!({}))});
        if let Some(cursor) = cursor { params["cursor"] = json!(cursor); }
        params
    }

    async fn stream(&self, position: &mut Option<String>, failures: &mut u32) -> Result<(), Failure> {
        let id = uuid::Uuid::new_v4().to_string();
        let (tx, mut rx) = mpsc::channel(32);
        let mut params = self.params(position.as_deref());
        params["_meta"] = json!({(STREAM):id});
        let (mut stream, post) = {
            let client = self.source.shared.lock().await;
            if !self.source.current().await { return Err(Failure::End(BLOCKED)); }
            let message = json!({"jsonrpc":"2.0","id":id,"method":"events/stream","params":client.modern_params("events/stream", params, false)});
            if !self.source.http {
                client.completions.0.events.get_or_init(Routes::default).senders.lock().insert(id.clone(), tx.clone());
            }
            let stream = Stream { id:id.clone(), connection:client.completions.clone(), shared:self.source.shared.clone(), reader:None, ended:false };
            let post = client.dispatch(&message, PostReply::Subscription).map_err(|_| Failure::Retry)?;
            (stream, post)
        };
        if let Some(mut post) = post {
            if let PostTo::Http { param_headers, .. } = &mut post.to { param_headers.clone_from(&self.headers); }
            let reply = tokio::time::timeout(Duration::from_secs(60), post.run()).await.map_err(|_| Failure::Retry)?
                .map_err(transport_failure)?;
            let Some(response) = reply.stream else { log("events/stream: the headers were refused"); return Err(Failure::Retry) };
            stream.reader = Some(tokio_util::task::AbortOnDropHandle::new(tokio::spawn(read_http(response, id, tx))));
        } else { drop(tx); }
        let mut wait = Duration::from_secs(60);
        let mut active = false;
        loop {
            let Some(frame) = tokio::time::timeout(wait, rx.recv()).await.map_err(|_| Failure::Retry)? else { return Err(Failure::Retry) };
            let params = &frame["params"];
            match frame.str_at("method") {
                Some("notifications/events/active") => {
                    active = true;
                    if let Some(ms) = params.u64_at("heartbeatMs") {
                        wait = Duration::from_millis(ms.clamp(1_000, 300_000) * 3);
                    }
                    if let Some(cursor) = cursor(params) { *position = Some(cursor.to_owned()); }
                    else if position.is_none() { self.enqueue(NO_POSITION, None); }
                }
                Some("notifications/events/heartbeat") if active => *failures = 0,
                Some("notifications/events/event") if active => {
                    let event = params.get("event").unwrap_or(params);
                    let next = cursor(params).or_else(|| cursor(event));
                    self.accept(event, next)?;
                    if let Some(next) = next { *position = Some(next.to_owned()); }
                    *failures = 0;
                }
                Some("notifications/events/terminated") => { stream.ended = true; return Err(Failure::End(ENDED)); }
                Some("notifications/events/error") => return Err(refusal(params.i64_at("code"))),
                None => {
                    stream.ended = true;
                    return Err(if let Some(error) = frame.get("error") { refusal(error.i64_at("code")) } else { Failure::End(ENDED) });
                }
                _ => return Err(Failure::Retry),
            }
        }
    }

    fn accept(&self, event: &Value, next: Option<&str>) -> Result<(), Failure> {
        let mut data = event.clone();
        if let Some(object) = data.as_object_mut() { object.remove("_meta"); }
        let line = data.to_string();
        if !data.is_object() || line.len() > LIMIT {
            log(if self.push { "events/stream: skipped an unreadable or oversized event" } else { "events/poll: skipped unreadable or oversized events" });
            self.enqueue(GAP, None);
        } else if !self.enqueue(&line, next) { return Err(Failure::End(FULL)); }
        Ok(())
    }

    async fn poll(&self, position: &mut Option<String>) -> Result<(), Failure> {
        let result = self.source.request("events/poll", self.params(position.as_deref()), self.headers.clone()).await
            .map_err(transport_failure)?;
        let Some(events) = result.array_at("events") else { log("events/poll: the answer is not a poll result"); return Err(Failure::Retry) };
        let next = result.non_empty_str("nextCursor").or_else(|| cursor(&result)).filter(|s| s.len() <= LIMIT);
        if result.bool_at("gap") == Some(true) { self.enqueue(GAP, None); }
        if next.is_none() && position.is_none() && events.is_empty() { self.enqueue(NO_POSITION, None); }
        for (index, event) in events.iter().enumerate() {
            self.accept(event, if index + 1 == events.len() { next.or_else(|| cursor(event)) } else { cursor(event) })?;
        }
        if let Some(next) = next.or_else(|| events.last().and_then(cursor)) { *position = Some(next.to_owned()); }
        if result.bool_at("terminated") == Some(true) { return Err(Failure::End(ENDED)); }
        let ms = result.u64_at("nextPollMs").unwrap_or(30_000).clamp(1_000, 3_600_000);
        tokio::time::sleep(Duration::from_millis(ms)).await;
        Ok(())
    }

    pub(super) async fn drive(&self) -> &'static str {
        let mut failures = 0;
        let mut position = self.cursor.clone();
        loop {
            let result = if self.push { self.stream(&mut position, &mut failures).await } else { self.poll(&mut position).await };
            match result {
                Ok(()) => failures = 0,
                Err(Failure::End(reason)) => return reason,
                Err(Failure::Retry) => {
                    failures += 1;
                    if failures == 5 { return if self.push { "the server's push stream kept failing" } else { "it kept failing" }; }
                    tokio::time::sleep(Duration::from_secs(1 << (failures - 1))).await;
                }
            }
        }
    }
}

fn cursor(value: &Value) -> Option<&str> { value.non_empty_str("cursor").filter(|s| s.len() <= LIMIT) }

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn modern_stdio_lists_then_streams_to_a_scoped_notification_until_termination() {
        let server = format!("evt-{}", uuid::Uuid::new_v4());
        let (shared, mut requests, answers) = inflight::tests::stdio_peer(&server).await;
        let (generation, conn) = {
            let mut client = shared.lock().await;
            client.begin_modern(&json!({"capabilities":{"events":{}}}), json!({})).await;
            (client.generation, client.completions.clone())
        };
        clients().lock().await.insert(server.clone(), shared.clone());
        let source = Source { server:server.clone(), identity:"fixture".into(), http:false, generation, shared };
        let rt = Arc::new(Runtime::for_test_session(std::path::Path::new(".")));
        let session = rt.current_conversation_id().unwrap();
        let (stop, _cancel) = oneshot::channel();
        super::super::inbox::init_test(&rt, &session);
        assert!(super::super::inbox::register(&rt, &session, "a", &server, "builds", "key".into(), stop));
        let server_side = async {
            let list = requests.recv().await.unwrap();
            assert_eq!(list["method"], "events/list");
            answers.send(json!({"jsonrpc":"2.0","id":list["id"],"result":{"events":[{"name":"build.finished","inputSchema":{},"payloadSchema":{},"delivery":["push"]}]}})).unwrap();
            let stream = requests.recv().await.unwrap();
            assert_eq!(stream["method"], "events/stream");
            assert_eq!(stream["params"]["arguments"]["branch"], "main");
            let id = &stream["id"];
            let routes = conn.0.events.get().unwrap();
            for (kind, mut params) in [
                ("active", json!({"cursor":"start","heartbeatMs":5000})),
                ("heartbeat", json!({})),
                ("event", json!({"cursor":"next","event":{"payload":{"build":7}}})),
                ("terminated", json!({})),
            ] {
                params["_meta"] = json!({(STREAM):id});
                assert!(routes.route(&json!({"jsonrpc":"2.0","method":format!("notifications/events/{kind}"),"params":params})));
            }
        };
        let receiving = async {
            let row = source.list().await.unwrap().remove(0);
            let sub = Subscription { source, id:"a".into(), session, account:Default::default(),
                input:json!({"arguments":{"branch":"main"}}), row, push:true, headers:Vec::new(), cursor:None, rt:Arc::downgrade(&rt) };
            assert_eq!(sub.drive().await, ENDED);
        };
        tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(server_side, receiving); }).await.unwrap();
        clients().lock().await.remove(&server);
        assert!(rt.has_pending_notification());
        let mut tasks = rt.tasks.lock().unwrap();
        assert!(!tasks.notifications[0].text.contains("build"));
        let inbox = tasks.mcp_events.as_mut().unwrap();
        assert!(inbox.drain(&[]).contains("{\"payload\":{\"build\":7}}"));
        assert!(inbox.drain(&[]).is_empty());
    }

    #[tokio::test]
    async fn a_poll_resumes_from_the_read_cursor_and_termination_prevents_another_request() {
        let server = format!("poll-{}", uuid::Uuid::new_v4());
        let (shared, mut requests, answers) = inflight::tests::stdio_peer(&server).await;
        let generation = {
            let mut client = shared.lock().await;
            client.begin_modern(&json!({"capabilities":{"events":{}}}), json!({})).await;
            client.generation
        };
        clients().lock().await.insert(server.clone(), shared.clone());
        let rt = Arc::new(Runtime::for_test_session(std::path::Path::new(".")));
        let session = rt.current_conversation_id().unwrap();
        super::super::inbox::init_test(&rt, &session);
        let (stop, _cancel) = oneshot::channel();
        assert!(super::super::inbox::register(&rt, &session, "b", &server, "builds", "key".into(), stop));
        let sub = Subscription {
            source: Source { server:server.clone(), identity:"fixture".into(), http:false, generation, shared },
            id:"b".into(), session, account:Default::default(), input:json!({}), row:json!({"name":"build.finished"}),
            push:false, headers:Vec::new(), cursor:Some("read".into()), rt:Arc::downgrade(&rt),
        };
        let server_side = async {
            let request = requests.recv().await.unwrap();
            assert_eq!(request["method"], "events/poll");
            assert_eq!(request["params"]["cursor"], "read");
            answers.send(json!({"jsonrpc":"2.0","id":request["id"],"result":{
                "events":[{"payload":{"build":8}}],"nextCursor":"next","terminated":true
            }})).unwrap();
        };
        let (_, reason) = tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(server_side, sub.drive()) }).await.unwrap();
        clients().lock().await.remove(&server);
        assert_eq!(reason, ENDED);
        assert!(requests.try_recv().is_err());
        let mut tasks = rt.tasks.lock().unwrap();
        assert!(tasks.mcp_events.as_mut().unwrap().drain(&[]).contains("{\"payload\":{\"build\":8}}"));
    }

    #[tokio::test]
    async fn routes_are_connection_scoped_and_close_only_the_affected_stream_on_overflow() {
        let a = Routes::default();
        let b = Routes::default();
        let (tx, mut rx) = mpsc::channel(1);
        a.senders.lock().insert("s".into(), tx);
        let frame = json!({"jsonrpc":"2.0","method":"notifications/events/event","params":{"_meta":{(STREAM):"s"},"event":{"payload":42}}});
        assert!(!b.route(&frame));
        assert!(a.route(&frame));
        assert!(a.route(&frame));
        assert_eq!(rx.recv().await.unwrap()["params"]["event"]["payload"], 42);
        assert!(rx.recv().await.is_none());
        assert!(!a.route(&frame));
    }

    #[test]
    fn duplicate_and_invalid_headers_cannot_replace_the_first_listed_event() {
        let (mut rows, mut seen) = (Vec::new(), HashSet::new());
        for row in [json!({"name":"ci","inputSchema":{"x-mcp-header":"Bad"},"payloadSchema":{}}),
                    json!({"name":"ci","inputSchema":{},"payloadSchema":{"type":"number"}}),
                    json!({"name":"ci","inputSchema":{},"payloadSchema":{"type":"string"}})] {
            keep(&mut rows, &mut seen, &row);
        }
        assert_eq!(rows, [json!({"name":"ci","inputSchema":{},"payloadSchema":{"type":"number"}})]);
    }

    #[test]
    fn marked_arguments_must_be_representable_before_an_http_request_is_sent() {
        let row = json!({"inputSchema":{"properties":{"ref":{"type":"string","x-mcp-header":"branch"}}}});
        assert_eq!(headers(&row, &json!({"ref":"main"}), true).unwrap(), [("Mcp-Param-branch".into(), "main".into())]);
        assert!(headers(&row, &json!({"ref":["hidden"]}), true).is_err());
    }
}
