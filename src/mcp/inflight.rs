use crate::util::ValueExt;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};

use super::{
    answer_server_request_from, handle_server_notification, idle_expired, modern, read_posted, request_message,
    request_timeout, timeout_error, tool_idle_limit, Client, Completions, InFlightGuard, Post, PostReply, RpcError,
    SharedClient,
};

pub(super) type Pending = Arc<parking_lot::Mutex<BTreeMap<String, oneshot::Sender<Value>>>>;

const TIMED_OUT: &str = "McpError: MCP error -32001: Request timed out";

fn is_answer(value: &Value) -> bool {
    value.get("method").is_none() && (value.get("result").is_some() || value.get("error").is_some())
}

#[derive(Clone)]
struct Hearer {
    server: String,
    generation: u64,
    cwd: std::path::PathBuf,
    completions: Completions,
    pending: Pending,
}

impl Hearer {
    fn of(client: &Client) -> Self {
        Self {
            server: client.server.clone(),
            generation: client.generation,
            cwd: client.cwd.clone(),
            completions: client.completions.clone(),
            pending: client.pending.clone(),
        }
    }

    fn hear(&self, value: Value, shared: &SharedClient) {
        if is_answer(&value) {
            let key = value.get("id").map(Value::to_string).unwrap_or_default();
            let waiter = self.pending.lock().remove(&key);
            if let Some(waiter) = waiter {
                let _ = waiter.send(value);
            }
        } else if value.get("method").is_some() && value.get("id").is_some() {
            let (hearer, shared) = (self.clone(), shared.clone());
            tokio::spawn(async move {
                if let Some(reply) = answer_server_request_from(&hearer.server, &value, &hearer.cwd, Some(&hearer.completions)).await {
                    let _ = send_detached(&shared, &reply).await;
                }
            });
        } else if value.get("method").is_some() && !self.completions.hears(&value) {
            // A completion is heard on this connection even with no request
            // in flight; it is never routed by server name.
            handle_server_notification(&self.server, self.generation, &value);
        }
    }
}

pub(super) async fn send_detached(shared: &SharedClient, message: &Value) -> Result<()> {
    let post = shared.lock().await.dispatch(message, PostReply::Buffered)?;
    if let Some(post) = post {
        post.run().await?;
    }
    Ok(())
}

pub(super) fn cancelled(id: u64, reason: &str) -> Value {
    json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": id, "reason": reason } })
}

pub(super) async fn listen(shared: &SharedClient, period: Duration) -> bool {
    let (hearer, receiver) = {
        let client = shared.lock().await;
        (Hearer::of(&client), client.responses.clone())
    };
    let deadline = tokio::time::sleep(period);
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => return true,
            value = async { receiver.lock().await.recv().await } => match value {
                Some(value) => hearer.hear(value, shared),
                None => return false,
            },
        }
    }
}

pub(super) struct Request {
    key: String,
    id: u64,
    message: Value,
    answer: oneshot::Receiver<Value>,
    receiver: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<Value>>>,
    failures: tokio::sync::watch::Receiver<u64>,
    hearer: Hearer,
    modern: bool,
    method: String,
    post: Option<Post>,
    _in_flight: InFlightGuard,
}

impl Drop for Request {
    fn drop(&mut self) {
        self.hearer.pending.lock().remove(&self.key);
    }
}

impl Request {
    pub(super) fn id(&self) -> u64 {
        self.id
    }

    pub(super) fn start(client: &mut Client, method: &str, params: Value, allow_task: bool, round: u32) -> Result<Request> {
        let failures = client.reader_failure.subscribe();
        if *failures.borrow() != 0 {
            return Err(anyhow!("MCP server request backlog exceeded"));
        }
        let id = client.next_id;
        client.next_id += 1;
        let mut params = params;
        // A retry is a new request: its progress token is its id.
        if round > 0 {
            if let Some(token) = params.pointer_mut("/_meta/progressToken") {
                *token = json!(id);
            }
        }
        let sent = client.modern_params(method, params, allow_task);
        let empty = sent.as_object().is_some_and(|object| object.is_empty());
        let key = json!(id).to_string();
        let (tx, answer) = oneshot::channel();
        client.pending.lock().insert(key.clone(), tx);
        let mut request = Request {
            _in_flight: InFlightGuard::new(&client.in_flight, key.clone()),
            key,
            id,
            message: request_message(method, (!empty).then_some(sent), id),
            answer,
            receiver: client.responses.clone(),
            failures,
            hearer: Hearer::of(client),
            modern: client.modern.is_some(),
            method: method.to_string(),
            post: None,
        };
        request.post = client.dispatch(&request.message, PostReply::Request)?;
        Ok(request)
    }

    async fn answered(&mut self, shared: &SharedClient) -> Result<Option<Value>> {
        let (_post_reader, mut posted) = match self.post.take() {
            Some(post) => match post.run().await?.stream {
                Some(response) => {
                    let (reader, messages) = read_posted(response, self.hearer.completions.clone());
                    (Some(reader), Some(messages))
                }
                None => (None, None),
            },
            None => (None, None),
        };
        let receiver = self.receiver.clone();
        let mut held: Option<tokio::sync::OwnedMutexGuard<mpsc::UnboundedReceiver<Value>>> = None;
        loop {
            let value = tokio::select! {
                biased;
                delivered = &mut self.answer => {
                    return interpret(delivered.map_err(|_| anyhow!("MCP server closed the connection"))?);
                }
                value = async {
                    match posted.as_mut() {
                        Some(messages) => messages.recv().await,
                        None => std::future::pending().await,
                    }
                } => match value {
                    Some(value) => value?,
                    None => {
                        posted = None;
                        continue;
                    }
                },
                value = async {
                    if held.is_none() {
                        held = Some(receiver.clone().lock_owned().await);
                    }
                    match held.as_mut() {
                        Some(guard) => guard.recv().await,
                        None => None,
                    }
                } => match value {
                    Some(value) => value,
                    None => return Ok(None),
                },
            };
            if is_answer(&value) && value.get("id").map(Value::to_string).as_deref() == Some(self.key.as_str()) {
                return interpret(value);
            }
            self.hearer.hear(value, shared);
        }
    }

    pub(super) async fn event(mut self, shared: &SharedClient, headers: Vec<(String, String)>) -> Result<Value> {
        if let Some(super::Post { to: super::PostTo::Http { param_headers, .. }, .. }) = &mut self.post {
            *param_headers = headers;
        }
        // Events never run the tool-call elicitation or task continuation loop.
        let result = self.wait(shared).await?;
        anyhow::ensure!(result.get("resultType").is_none_or(|v| v == "complete"), "the server's answer could not be read.");
        Ok(result)
    }

    async fn wait(&mut self, shared: &SharedClient) -> Result<Value> {
        let deadline = request_timeout(&self.hearer.server, &self.message);
        let expired = timeout_error(&self.hearer.server, &self.message);
        let is_call = self.method == "tools/call";
        let idle = idle_expired(
            self.hearer.server.clone(),
            self.message.pointer("/params/name").and_then(Value::as_str).unwrap_or_default().to_string(),
            if is_call { tool_idle_limit(&self.hearer.server) } else { None },
        );
        let mut failures = self.failures.clone();
        let (result, timed_out) = tokio::select! {
            biased;
            _ = failures.changed() => (Err(anyhow!("MCP server request backlog exceeded")), false),
            error = idle => (Err(error), true),
            result = tokio::time::timeout(deadline, self.answered(shared)) => match result {
                Ok(Ok(Some(result))) => (Ok(result), false),
                Ok(Ok(None)) => (Err(anyhow!("MCP server closed the connection")), false),
                Ok(Err(error)) => (Err(error), false),
                Err(elapsed) if self.method == "tools/list" => (Err(elapsed.into()), true),
                Err(_) => (Err(expired), !is_call),
            },
        };
        if timed_out {
            let _ = send_detached(shared, &cancelled(self.id, TIMED_OUT)).await;
        }
        result
    }

    pub(super) async fn finish(
        mut self,
        shared: &SharedClient,
        method: &str,
        params: Value,
        allow_task: bool,
        numbered: &mut (dyn FnMut(u64) + Send),
    ) -> Result<Value> {
        let mut params = params;
        let mut rounds = 0u32;
        let mut progress = super::background::CallProgress::default();
        loop {
            let mut result = self.wait(shared).await?;
            if !self.modern {
                return Ok(result);
            }
            let filled = modern::complete_fields(method, &mut result);
            modern::note_filled(&self.hearer.server, self.hearer.generation, method, &filled);
            match result.str_at("resultType") {
                None | Some("complete") => return Ok(result),
                Some("task") if allow_task => return Ok(result),
                Some("input_required") => {
                    rounds += 1;
                    if rounds > modern::INPUT_REQUIRED_MAX_ROUNDS {
                        return Err(anyhow!(
                            "Multi-round-trip request '{method}' still required input after {} rounds (inputRequired.maxRounds)",
                            modern::INPUT_REQUIRED_MAX_ROUNDS
                        ));
                    }
                    progress.input_round(&params, method, rounds);
                    let responses = answer_inputs(&self.hearer.server, &self.hearer.cwd, result.get("inputRequests")).await;
                    if let Some(object) = params.as_object_mut() {
                        object.insert("inputResponses".into(), responses);
                        match result.get("requestState") {
                            Some(state) => object.insert("requestState".into(), state.clone()),
                            None => object.remove("requestState"),
                        };
                    }
                    let next = Request::start(&mut *shared.lock().await, method, params.clone(), allow_task, rounds)?;
                    numbered(next.id());
                    self = next;
                }
                Some(kind) => return Err(anyhow!("Unsupported result type '{kind}' for {method}")),
            }
        }
    }
}

fn interpret(value: Value) -> Result<Option<Value>> {
    if let Some(error) = value.get("error") {
        return Err(anyhow::Error::new(RpcError {
            code: error.i64_at("code"),
            message: error.str_at("message").unwrap_or("unknown error").to_string(),
            data: error.get("data").cloned(),
        }));
    }
    Ok(Some(value.get("result").cloned().unwrap_or(Value::Null)))
}

async fn answer_inputs(server: &str, cwd: &std::path::Path, requests: Option<&Value>) -> Value {
    let mut responses = serde_json::Map::new();
    for (key, request) in requests.and_then(Value::as_object).into_iter().flatten() {
        let mut message = request.clone();
        if let Some(object) = message.as_object_mut() {
            object.insert("jsonrpc".into(), json!("2.0"));
            object.insert("id".into(), json!(key));
        }
        // The modern `input_required` era has no completion channel, so an
        // embedded question answers without one (`userConfirmsCompletion`).
        let entry = match answer_server_request_from(server, &message, cwd, None).await {
            Some(reply) => reply.get("result").cloned().unwrap_or_else(|| json!({ "error": reply.get("error").cloned().unwrap_or(Value::Null) })),
            None => json!({ "action": "cancel" }),
        };
        responses.insert(key.clone(), entry);
    }
    Value::Object(responses)
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::{clients, session_call, Client, Link, ServerConfig};
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    const BOUND: Duration = Duration::from_secs(10);

    async fn bounded<F: std::future::Future>(future: F) -> F::Output {
        tokio::time::timeout(BOUND, future).await.expect("local fixture deadline")
    }

    fn remote(kind: &str, url: String) -> ServerConfig {
        ServerConfig {
            kind: Some(kind.into()),
            url: Some(url),
            headers: [("Authorization".to_string(), "Bearer fixture".to_string())].into(),
            ..ServerConfig::default()
        }
    }

    pub(in crate::mcp) async fn stdio_peer(server: &str) -> (SharedClient, mpsc::UnboundedReceiver<Value>, mpsc::UnboundedSender<Value>) {
        let mut client = Client::connect(server, &remote("http", "http://127.0.0.1:9/mcp".into()), false).await.unwrap();
        let (writes, requests) = mpsc::unbounded_channel();
        let (answers, responses) = mpsc::unbounded_channel();
        client.link = Link::Stdio { writes, child: None };
        client.responses = Arc::new(tokio::sync::Mutex::new(responses));
        client.next_id = 1;
        (Arc::new(tokio::sync::Mutex::new(client)), requests, answers)
    }

    async fn call(shared: SharedClient, tool: &'static str) -> Result<Value> {
        let params = json!({ "name": tool, "arguments": {} });
        let request = Request::start(&mut *shared.lock().await, "tools/call", params.clone(), false, 0)?;
        request.finish(&shared, "tools/call", params, false, &mut |_: u64| {}).await
    }

    fn answer(request: &Value) -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": request["id"],
            "result": { "content": [{ "type": "text", "text": request["params"]["name"] }] },
        })
    }

    fn text(result: &Value) -> &str {
        result["content"][0]["text"].as_str().unwrap_or_default()
    }

    #[tokio::test(start_paused = true)]
    async fn discovery_retries_a_timeout_and_ignores_the_late_list() {
        let server = "slow-discovery";
        let (shared, mut requests, answers) = stdio_peer(server).await;
        let generation = shared.lock().await.generation;
        let listed = tokio::spawn(async move { super::super::list_tools(&shared, generation).await });
        let first = requests.recv().await.unwrap();
        tokio::time::advance(super::super::REQUEST_TIMEOUT + Duration::from_millis(1)).await;
        let cancel = requests.recv().await.unwrap();
        assert_eq!(cancel["params"]["requestId"], first["id"]);
        let retry = requests.recv().await.unwrap();
        for (request, name) in [(&first, "stale"), (&retry, "fresh")] {
            answers.send(json!({"jsonrpc":"2.0","id":request["id"],"result":{"tools":[{"name":name,"inputSchema":{"type":"object"}}]}})).unwrap();
        }
        assert_eq!(listed.await.unwrap().unwrap().unwrap()[0]["name"], "fresh");
    }

    #[tokio::test]
    async fn two_slow_stdio_calls_are_in_flight_together_and_answers_out_of_order_find_their_calls() {
        let (shared, mut requests, answers) = stdio_peer("inflight-stdio").await;
        let first = tokio::spawn(call(shared.clone(), "slow-a"));
        let second = tokio::spawn(call(shared.clone(), "slow-b"));
        let one = bounded(requests.recv()).await.unwrap();
        let two = bounded(requests.recv()).await.unwrap();
        assert_ne!(one["id"], two["id"]);
        answers.send(answer(&two)).unwrap();
        answers.send(answer(&one)).unwrap();
        assert_eq!(text(&bounded(first).await.unwrap().unwrap()), "slow-a");
        assert_eq!(text(&bounded(second).await.unwrap().unwrap()), "slow-b");
    }

    #[tokio::test]
    async fn a_cancel_reaches_only_its_own_request() {
        let server = "inflight-cancel";
        let (shared, mut requests, answers) = stdio_peer(server).await;
        clients().lock().await.insert(server.to_string(), shared.clone());
        let generation = super::super::lifecycle_state(server).borrow().generation;
        let spawn = |tool: &'static str, tool_use: &'static str| {
            let shared = shared.clone();
            tokio::spawn(async move {
                session_call(server, &shared, "tools/call", generation, json!({ "name": tool, "arguments": {} }), Some(tool_use), false).await
            })
        };
        let first = spawn("slow-a", "toolu_a");
        let one = bounded(requests.recv()).await.unwrap();
        let second = spawn("slow-b", "toolu_b");
        let two = bounded(requests.recv()).await.unwrap();
        first.abort();
        let cancel = bounded(requests.recv()).await.unwrap();
        assert_eq!(cancel["method"], "notifications/cancelled");
        assert_eq!(cancel["params"]["requestId"], one["id"]);
        answers.send(answer(&one)).unwrap();
        answers.send(answer(&two)).unwrap();
        let result = bounded(second).await.unwrap().unwrap().unwrap();
        assert_eq!(text(&result), "slow-b");
        assert!(requests.try_recv().is_err(), "only the abandoned call is cancelled");
        clients().lock().await.remove(server);
    }

    async fn read_request(socket: &mut BufReader<tokio::net::TcpStream>) -> Option<(String, Option<Value>)> {
        let mut first = String::new();
        if socket.read_line(&mut first).await.ok()? == 0 {
            return None;
        }
        let path = first.split_whitespace().nth(1)?.to_string();
        let mut length = 0;
        loop {
            let mut line = String::new();
            socket.read_line(&mut line).await.ok()?;
            if line == "\r\n" || line.is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                if name.eq_ignore_ascii_case("content-length") {
                    length = value.trim().parse().ok()?;
                }
            }
        }
        let mut body = vec![0; length];
        socket.read_exact(&mut body).await.ok()?;
        Some((path, serde_json::from_slice(&body).ok()))
    }

    async fn http_server() -> (String, mpsc::UnboundedReceiver<(Value, oneshot::Sender<Value>)>, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let (posts, received) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else { return };
                let posts = posts.clone();
                tokio::spawn(async move {
                    let mut socket = BufReader::new(socket);
                    while let Some((_, Some(body))) = read_request(&mut socket).await {
                        let (reply, answered) = oneshot::channel::<Value>();
                        if posts.send((body, reply)).is_err() {
                            return;
                        }
                        let Ok(answer) = answered.await else { return };
                        let answer = answer.to_string();
                        let head = format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n", answer.len());
                        if socket.get_mut().write_all(format!("{head}{answer}").as_bytes()).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        (url, received, task)
    }

    #[tokio::test]
    async fn malformed_http_reply_fails_its_call_without_waiting_for_the_deadline() {
        let (url, mut posts, server) = http_server().await;
        let client = Client::connect("invalid-reply", &remote("http", url), false).await.unwrap();
        let shared = Arc::new(tokio::sync::Mutex::new(client));
        let pending = tokio::spawn(call(shared, "inspect"));
        let (one, reply) = bounded(posts.recv()).await.unwrap();
        reply.send(json!({"jsonrpc":"2.0","id":one["id"],"unexpected":true})).unwrap();
        let failure = bounded(pending).await.unwrap().unwrap_err();
        assert_eq!(failure.downcast_ref::<RpcError>().unwrap().code, Some(super::super::UNREADABLE_RESPONSE));
        server.abort();
    }

    #[tokio::test]
    async fn two_slow_http_calls_are_in_flight_together_and_answers_out_of_order_find_their_calls() {
        let (url, mut posts, server) = http_server().await;
        let client = Client::connect("inflight-http", &remote("http", url), false).await.unwrap();
        let shared: SharedClient = Arc::new(tokio::sync::Mutex::new(client));
        let first = tokio::spawn(call(shared.clone(), "slow-a"));
        let second = tokio::spawn(call(shared.clone(), "slow-b"));
        let (one, reply_one) = bounded(posts.recv()).await.unwrap();
        let (two, reply_two) = bounded(posts.recv()).await.unwrap();
        assert_ne!(one["id"], two["id"]);
        reply_two.send(answer(&two)).unwrap();
        let (b, a) = if two["params"]["name"] == "slow-b" { (second, first) } else { (first, second) };
        assert_eq!(text(&bounded(b).await.unwrap().unwrap()), two["params"]["name"].as_str().unwrap());
        reply_one.send(answer(&one)).unwrap();
        assert_eq!(text(&bounded(a).await.unwrap().unwrap()), one["params"]["name"].as_str().unwrap());
        server.abort();
    }

    async fn sse_server() -> (String, mpsc::UnboundedReceiver<Value>, mpsc::UnboundedSender<Value>, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/sse", listener.local_addr().unwrap());
        let (posts, received) = mpsc::unbounded_channel();
        let (events, pushed) = mpsc::unbounded_channel::<Value>();
        let pushed = Arc::new(tokio::sync::Mutex::new(pushed));
        let task = tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else { return };
                let (posts, pushed) = (posts.clone(), pushed.clone());
                tokio::spawn(async move {
                    let mut socket = BufReader::new(socket);
                    while let Some((path, body)) = read_request(&mut socket).await {
                        if path == "/sse" {
                            let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\nconnection: close\r\n\r\nevent: endpoint\ndata: /messages\n\n";
                            if socket.get_mut().write_all(head.as_bytes()).await.is_err() {
                                return;
                            }
                            let mut pushed = pushed.lock().await;
                            while let Some(event) = pushed.recv().await {
                                let frame = format!("event: message\ndata: {event}\n\n");
                                if socket.get_mut().write_all(frame.as_bytes()).await.is_err() {
                                    return;
                                }
                            }
                            return;
                        }
                        if let Some(body) = body {
                            let _ = posts.send(body);
                        }
                        if socket.get_mut().write_all(b"HTTP/1.1 202 Accepted\r\ncontent-length: 0\r\n\r\n").await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        (url, received, events, task)
    }

    #[tokio::test]
    async fn two_slow_sse_calls_are_in_flight_together_and_answers_out_of_order_find_their_calls() {
        let (url, mut posts, events, server) = sse_server().await;
        let client = Client::connect("inflight-sse", &remote("sse", url), false).await.unwrap();
        let shared: SharedClient = Arc::new(tokio::sync::Mutex::new(client));
        let first = tokio::spawn(call(shared.clone(), "slow-a"));
        let second = tokio::spawn(call(shared.clone(), "slow-b"));
        let one = bounded(posts.recv()).await.unwrap();
        let two = bounded(posts.recv()).await.unwrap();
        assert_ne!(one["id"], two["id"]);
        events.send(answer(&two)).unwrap();
        events.send(answer(&one)).unwrap();
        assert_eq!(text(&bounded(first).await.unwrap().unwrap()), "slow-a");
        assert_eq!(text(&bounded(second).await.unwrap().unwrap()), "slow-b");
        server.abort();
    }
}
