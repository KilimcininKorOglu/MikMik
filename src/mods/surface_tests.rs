use std::sync::Arc;

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::tests::{module, rt, session};
use super::{registry, Engine, Session, ToolAnswer, ToolGate};

type Reply = Vec<(Vec<u8>, u64)>;

async fn serve(answer: fn(&str, &[u8]) -> Reply) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut bytes = Vec::new();
                let mut buffer = [0u8; 8192];
                let end = loop {
                    if let Some(at) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                        break at + 4;
                    }
                    match socket.read(&mut buffer).await {
                        Ok(count) if count > 0 => bytes.extend_from_slice(&buffer[..count]),
                        _ => return,
                    }
                };
                let head = String::from_utf8_lossy(&bytes[..end]).to_string();
                let length = head
                    .lines()
                    .find_map(|line| line.split_once(':').filter(|(name, _)| name.eq_ignore_ascii_case("content-length")).and_then(|(_, value)| value.trim().parse::<usize>().ok()))
                    .unwrap_or(0);
                while bytes.len() < end + length {
                    match socket.read(&mut buffer).await {
                        Ok(count) if count > 0 => bytes.extend_from_slice(&buffer[..count]),
                        _ => break,
                    }
                }
                let line = head.lines().next().unwrap_or_default().to_string();
                for (piece, pause) in answer(&line, &bytes[end..]) {
                    if pause > 0 {
                        tokio::time::sleep(std::time::Duration::from_millis(pause)).await;
                    }
                    if socket.write_all(&piece).await.is_err() {
                        return;
                    }
                    let _ = socket.flush().await;
                }
                let _ = socket.shutdown().await;
            });
        }
    });
    base
}

fn head(status: &str, extra: &str, length: usize) -> Vec<u8> {
    format!("HTTP/1.1 {status}\r\n{extra}content-length: {length}\r\nconnection: close\r\n\r\n").into_bytes()
}

fn io() -> &'static tokio::runtime::Runtime {
    super::IO_RUNTIME.as_ref().expect("the hooks I/O runtime")
}

fn probed(engine: &Engine, session: &Session, input: Value) -> String {
    let answer = rt().block_on(async {
        engine.start(session).await;
        match engine.tool_call(session, "Probe", "toolu_probe", &input, None).await {
            Some(ToolGate::Answered(answer)) => answer,
            _ => panic!("the hook did not answer"),
        }
    });
    match answer {
        ToolAnswer::Result { content: Value::String(content), .. } => content,
        other => panic!("{other:?}"),
    }
}

fn bound(api: Option<String>) -> (Arc<crate::tools::Runtime>, Session, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("claude-mods-surface-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut runtime = crate::tools::Runtime::for_test(&dir);
    if let Some(api) = api {
        runtime.api = crate::api::ApiClient::feedback_test_client(api);
    }
    runtime.api.replace_session_id(&uuid::Uuid::new_v4().to_string()).unwrap();
    let runtime = Arc::new(runtime);
    let session = Session { cwd: dir.clone(), runtime: Arc::downgrade(&runtime), ..session() };
    (runtime, session, dir)
}

#[test]
fn a_mod_reads_a_body_as_it_arrives_and_fetch_takes_bytes_a_timeout_and_manual_redirects() {
    let base = io().block_on(serve(|line, body| {
        if line.starts_with("POST /echo") {
            let mut reply = head("200 OK", "content-type: application/octet-stream\r\n", body.len());
            reply.extend_from_slice(body);
            return vec![(reply, 0)];
        }
        if line.starts_with("GET /moved") {
            return vec![(head("302 Found", "location: /text\r\n", 0), 0)];
        }
        if line.starts_with("GET /slow") {
            let mut reply = head("200 OK", "", 4);
            reply.extend_from_slice(b"late");
            return vec![(reply, 2_000)];
        }
        let text = "héllo".as_bytes();
        let mut first = head("200 OK", "content-type: text/plain\r\n", text.len());
        first.extend_from_slice(&text[..2]);
        vec![(first, 0), (text[2..].to_vec(), 100)]
    }));
    let (_dir, declared) = module("zz-net", "export const register = (on) => {\n\
          on('tool.call', { tool: 'Probe' }, async ($, e, next) => {\n\
            const bytes = $.http.stream(e.base + '/echo', { method: 'POST', body: { base64: 'AAEC/w==' } }, { as: 'bytes' })\n\
            const chunks = []\n\
            for await (const piece of bytes) chunks.push(piece.base64)\n\
            const echoed = await bytes.result\n\
            const text = $.http.stream(e.base + '/text')\n\
            const pieces = []\n\
            for await (const piece of text) pieces.push(piece.text)\n\
            const manual = await $.http.fetch(e.base + '/moved', { redirect: 'manual' })\n\
            const followed = await $.http.fetch(e.base + '/moved')\n\
            const slow = await $.http.fetch(e.base + '/slow', { timeoutMs: 100 }).catch((error) => error.message)\n\
            const long = await $.http.fetch(e.base + '/text', { timeoutMs: 600001 }).catch((error) => error.message)\n\
            const as = await (async () => { for await (const piece of $.http.stream(e.base + '/text', {}, { as: 'json' })) {} })().catch((error) => error.message)\n\
            return { result: JSON.stringify({ chunks, echoed: [echoed.status, echoed.ok, echoed.text], pieces, manual: [manual.status, manual.headers.location], followed: [followed.status, followed.text], slow, long, as }) }\n\
          })\n\
        }\n");
    let engine = Engine::spawn(vec![declared]).unwrap();
    let made: Value = serde_json::from_str(&probed(&engine, &session(), json!({ "base": base }))).unwrap();
    let echoed: Vec<u8> = made["chunks"].as_array().unwrap().iter()
        .flat_map(|chunk| base64::Engine::decode(&base64::engine::general_purpose::STANDARD, chunk.as_str().unwrap()).unwrap())
        .collect();
    assert_eq!(echoed, [0, 1, 2, 255], "the bytes went and came back as sent");
    assert_eq!(made["echoed"], json!([200, true, ""]));
    let pieces: Vec<&str> = made["pieces"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
    assert_eq!(pieces.concat(), "héllo");
    assert!(pieces.iter().all(|piece| !piece.contains('\u{FFFD}')), "a split character is held until it is whole: {pieces:?}");
    assert_eq!(made["manual"], json!([302, "/text"]));
    assert_eq!(made["followed"], json!([200, "héllo"]));
    assert_eq!(made["slow"], format!("zz-net: $.http.fetch({base}/slow) aborted: no complete answer within 100ms"));
    assert!(made["long"].as_str().unwrap().contains("init.timeoutMs is a whole number of ms, 1 to 600000"), "{}", made["long"]);
    assert_eq!(made["as"], "zz-net: http.stream: as is 'text' or 'bytes' (host check)");
}

#[test]
fn a_registration_a_mod_makes_is_taken_back_by_its_dispose() {
    let (_dir_a, holder) = module("zz-hold", "let held, helper\n\
        export const register = (on) => {\n\
          on('tool.call', { tool: 'Probe' }, async ($, e, next) => {\n\
            if (e.step === 'register') {\n\
              held = await $.command.register({ name: 'zz-ship', description: 'Ship it' })\n\
              helper = await $.agent.register({ name: 'zz-helper', description: 'Helps', prompt: 'Help.' })\n\
              return { result: [held.command, typeof held.dispose, helper.agent].join(' ') }\n\
            }\n\
            if (e.step !== 'dispose') return next(e)\n\
            await held.dispose()\n\
            await held.dispose()\n\
            await helper.dispose()\n\
            return { result: 'disposed' }\n\
          })\n\
        }\n");
    let (_dir_b, other) = module("zz-other", "export const register = (on) => {\n\
          on('tool.call', { tool: 'Probe' }, async ($, e, next) => {\n\
            if (e.step !== 'take') return next(e)\n\
            const made = await $.command.register({ name: 'zz-ship', description: 'Mine' }).then((made) => 'took /' + made.command, (error) => error.message)\n\
            return { result: made }\n\
          })\n\
        }\n");
    let engine = Engine::spawn(vec![holder, other]).unwrap();
    let step = |name: &str| probed(&engine, &session(), json!({ "step": name }));
    let agent_listed = || registry::agent_defs().iter().any(|agent| agent.agent_type == "zz-hold:zz-helper");
    assert_eq!(step("register"), "zz-ship function zz-hold:zz-helper");
    assert!(registry::command("zz-ship").is_some() && agent_listed());
    assert_eq!(step("take"), "zz-other: $.command.register: \"/zz-ship\" refused: the plugin zz-hold registered it already");
    assert_eq!(step("dispose"), "disposed");
    assert!(registry::command("zz-ship").is_none() && !agent_listed());
    assert_eq!(step("take"), "took /zz-ship");
    registry::forget("zz-other");
}

#[test]
fn a_registered_tools_traits_that_do_not_hold_are_dropped_alone() {
    let (_dir, declared) = module("zz-traits2", "export const register = (on) => {\n\
          on('tool.call', { tool: 'Probe' }, async ($, e, next) => {\n\
            const made = await $.tool.register({ name: 'look', description: 'Look', inputSchema: {}, isReadOnly: true, runsCode: true, searchHint: 'find things', whenToUse: 'When you look', title: 'a\\nb', isConcurrencySafe: 'yes' })\n\
            const held = Object.keys(made).join(',') + ':' + typeof made.dispose\n\
            return { result: made.tool + ' ' + held }\n\
          })\n\
        }\n");
    let engine = Engine::spawn(vec![declared]).unwrap();
    assert_eq!(probed(&engine, &session(), json!({})), "mcp__zz-traits2__look tool:function");
    let held = registry::tool("mcp__zz-traits2__look").expect("the tool is registered");
    let kept: Vec<&str> = ["isReadOnly", "isConcurrencySafe", "isDestructive", "runsCode", "searchHint", "whenToUse", "title"]
        .into_iter()
        .filter(|key| held.spec.get(*key).is_some())
        .collect();
    assert_eq!(kept, ["runsCode", "searchHint", "whenToUse"]);
    assert!(super::registered_tool_trait("mcp__zz-traits2__look", "runsCode"));
    assert!(!super::registered_tool_trait("mcp__zz-traits2__look", "isReadOnly"));
    registry::forget("zz-traits2");
}

#[test]
fn a_measure_hands_its_hooks_the_prompt_cache_and_a_dropped_one_comes_back() {
    let (_dir_a, dropper) = module("zz-drop", "export const register = (on) => {\n\
          on('session.measure', ($, e, next) => {\n\
            const { promptCache, ...rest } = e\n\
            return next(rest)\n\
          })\n\
        }\n");
    let (_dir_b, changer) = module("zz-change", "export const register = (on) => {\n\
          on('session.measure', ($, e, next) => next({ ...e, promptCache: { ...e.promptCache, isWarm: false } }))\n\
        }\n");
    let (_dir_c, reader) = module("zz-read", "export const register = (on) => {\n\
          on('session.measure', ($, e, next) => {\n\
            $.ui.status([e.changed.join(','), e.promptCache.isWarm, e.promptCache.ttl, e.promptCache.expiresAt].join(' '))\n\
            return next(e)\n\
          })\n\
        }\n");
    let engine = Engine::spawn(vec![dropper, changer, reader]).unwrap();
    let facts = super::UsageFacts {
        started_at: 1_790_000_000_000,
        last_usage: Some([1_000, 300, 9_000, 40_000]),
        window: 200_000,
        windows: vec![("five_hour", 0.12345, 1_790_003_600.0)],
        at_gateway: false,
        cost_usd: 0.25,
        unknown_price: false,
        prompt_cache: Some(json!({ "isWarm": true, "expiresAt": 1_790_000_300_000u64, "ttl": "5m" })),
    };
    let usage = super::usage_answer(&facts);
    let changed = super::measure_changes(None, &usage, "allowed");
    assert!(changed.contains(&"promptCache"));
    let mut input = json!({ "context": usage["context"], "rateLimits": usage["rateLimits"], "cost": usage["cost"], "promptCache": usage["promptCache"] });
    input["changed"] = json!(changed);
    let made = rt().block_on(async {
        engine.start(&session()).await;
        let core = |value: Value| async move { (json!({ "changed": value["changed"] }), ()) };
        engine.raise_with("session.measure", input, core).await.expect("the hooks hear it").made
    });
    assert_eq!(made, Ok(json!({ "changed": ["context", "rateLimits", "cost", "promptCache"] })));
    assert_eq!(engine.statuses(), vec![("zz-read".to_string(), "context,rateLimits,cost,promptCache true 5m 1790000300000".to_string())]);
}

#[test]
fn a_mod_streams_a_completion_and_its_result_is_the_complete_answer() {
    let api = io().block_on(serve(|line, _| {
        if !line.starts_with("POST /v1/messages") {
            return vec![(head("404 Not Found", "", 0), 0)];
        }
        let events = [
            json!({"type": "message_start", "message": {"id": "msg_s", "type": "message", "role": "assistant", "model": "claude-haiku-5-5", "content": [], "stop_reason": null, "stop_sequence": null, "usage": {"input_tokens": 3, "output_tokens": 1}}}),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "streamed "}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "answer"}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn", "stop_sequence": null}, "usage": {"output_tokens": 2}}),
            json!({"type": "message_stop"}),
        ];
        let body: String = events.iter().map(|event| format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap())).collect();
        let mut reply = head("200 OK", "content-type: text/event-stream\r\nrequest-id: req_s\r\n", body.len());
        reply.extend_from_slice(body.as_bytes());
        vec![(reply, 0)]
    }));
    let (_runtime, session, dir) = bound(Some(api));
    let (_mod_dir, declared) = module("zz-stream", "export const register = (on) => {\n\
          on('tool.call', { tool: 'Probe' }, async ($, e, next) => {\n\
            const stream = $.model.stream({ model: 'claude-haiku-5-5', prompt: 'Say it.' })\n\
            const pieces = []\n\
            for await (const piece of stream) pieces.push(piece.text)\n\
            const made = await stream.result\n\
            return { result: JSON.stringify({ pieces, isAnswered: made.isAnswered, text: made.text, model: made.model }) }\n\
          })\n\
        }\n");
    let engine = Engine::spawn(vec![declared]).unwrap();
    let made: Value = serde_json::from_str(&probed(&engine, &session, json!({}))).unwrap();
    assert_eq!(made["pieces"].as_array().unwrap().iter().filter_map(Value::as_str).collect::<String>(), "streamed answer");
    assert_eq!((made["isAnswered"].clone(), made["text"].clone(), made["model"].clone()), (json!(true), json!("streamed answer"), json!("claude-haiku-5-5")));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn engine_values_name_the_mode_rules_and_focus_and_are_read_only() {
    let (runtime, session, dir) = bound(None);
    {
        let mut policy = runtime.policy.lock().unwrap();
        policy.mode = crate::permissions::Mode::Plan;
        policy.add_rule(&crate::permissions::Decision::Allow, "Bash(git status)".into(), "userSettings");
        policy.add_rule(&crate::permissions::Decision::Deny, "Read(./.env)".into(), "cliArg");
    }
    let (_mod_dir, declared) = module("zz-engine", "export const register = (on) => {\n\
          on('tool.call', { tool: 'Probe' }, async ($, e, next) => {\n\
            const read = async (key) => (await $.state.get({ plugin: 'engine', key })).value\n\
            const rules = await read('rules')\n\
            const refused = await $.state.set({ plugin: 'engine', key: 'mode' }, 'default').catch((error) => error.message)\n\
            const missing = await $.state.get({ plugin: 'engine', key: 'nothing' })\n\
            return { result: JSON.stringify({ mode: await read('mode'), rules: rules.rules, plugins: Array.isArray(await read('plugins')), focus: await read('focus'), refused, missing }) }\n\
          })\n\
        }\n");
    let engine = Engine::spawn(vec![declared]).unwrap();
    let made: Value = serde_json::from_str(&probed(&engine, &session, json!({}))).unwrap();
    assert_eq!(made["mode"], "plan");
    assert_eq!(made["rules"], json!([
        { "behavior": "allow", "rule": "Bash(git status)", "source": "user" },
        { "behavior": "deny", "rule": "Read(./.env)", "source": "cli" },
    ]));
    assert_eq!(made["plugins"], true);
    assert!(matches!(made["focus"].as_str(), Some("unknown" | "focused" | "blurred")));
    assert_eq!(made["refused"], "zz-engine: $.state.set: engine's value is engine's to write");
    assert_eq!(made["missing"], json!({ "version": 0 }));
    drop(runtime);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_completion_with_messages_and_tools_sends_them_and_answers_the_reply_blocks() {
    let api = io().block_on(serve(|line, body| {
        if !line.starts_with("POST /v1/messages") {
            return vec![(head("404 Not Found", "", 0), 0)];
        }
        let sent: Value = serde_json::from_slice(body).unwrap_or_default();
        let facts = json!({
            "tools": sent["tools"],
            "roles": sent["messages"].as_array().map(|messages| messages.iter().map(|message| message["role"].clone()).collect::<Vec<_>>()),
            "mark": sent["messages"][2]["content"][0]["cache_control"],
            "stream": sent.get("stream"),
        });
        let body = json!({
            "id":"msg_t", "type":"message", "role":"assistant", "model":"claude-haiku-5-5",
            "content":[{"type":"text","text":facts.to_string()}, {"type":"tool_use","id":"toolu_1","name":"look","input":{"q":"x"}}],
            "stop_reason":"tool_use", "usage":{"input_tokens":3,"output_tokens":4}
        }).to_string();
        let mut reply = head("200 OK", "content-type: application/json\r\nrequest-id: req_t\r\n", body.len());
        reply.extend_from_slice(body.as_bytes());
        vec![(reply, 0)]
    }));
    let (_runtime, session, dir) = bound(Some(api));
    let (_mod_dir, declared) = module("zz-tools", "export const register = (on) => {\n\
          let seen\n\
          on('model.complete', ($, e, next) => {\n\
            if (seen === undefined) seen = { opens: e.prompt.startsWith('[tool]\\nname: look\\ndescription: d\\ninputSchema: type: object\\n'), messages: e.promptMessages.length, tools: e.tools.length }\n\
            return next(e)\n\
          })\n\
          on('tool.call', { tool: 'Probe' }, async ($, e, next) => {\n\
            const made = await $.model.complete({ model: 'claude-haiku-5-5', tools: [{ name: 'look', description: 'd', inputSchema: { type: 'object' } }], prompt: [\n\
              { role: 'user', content: [{ type: 'text', text: 'one' }] },\n\
              { role: 'assistant', content: [{ type: 'text', text: 'two' }] },\n\
              { role: 'user', content: [{ type: 'text', text: 'three', cache_control: { type: 'ephemeral', ttl: '5m' } }] },\n\
            ] })\n\
            const refused = await $.model.complete({ model: 'claude-haiku-5-5', prompt: [{ role: 'assistant', content: [] }] }).catch((error) => error.message)\n\
            return { result: JSON.stringify({ seen, made, refused }) }\n\
          })\n\
        }\n");
    let engine = Engine::spawn(vec![declared]).unwrap();
    let made: Value = serde_json::from_str(&probed(&engine, &session, json!({}))).unwrap();
    assert_eq!(made["seen"], json!({ "opens": true, "messages": 3, "tools": 1 }));
    let facts: Value = serde_json::from_str(made["made"]["text"].as_str().unwrap()).unwrap();
    assert_eq!(facts["tools"], json!([{ "name": "look", "description": "d", "input_schema": { "type": "object" } }]));
    assert_eq!(facts["roles"], json!(["user", "assistant", "user"]));
    assert_eq!(facts["mark"]["type"], json!("ephemeral"));
    assert!(facts["stream"].is_null());
    assert_eq!(made["made"]["isAnswered"], json!(true));
    assert_eq!(made["made"]["content"][1], json!({ "type": "tool_use", "id": "toolu_1", "name": "look", "input": { "q": "x" } }));
    assert_eq!(made["refused"], json!(format!("zz-tools: model.complete: {} (host check)", super::model_messages::MESSAGES_TAKES)));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_refused_continuation_does_not_fire_fork_hooks() {
    let (_runtime, session, dir) = bound(None);
    let (_mod_dir, declared) = module("zz-from", "export const register = (on) => {\n\
          const forked = []\n\
          on('model.fork', ($, e, next) => {\n\
            forked.push(e.prompt)\n\
            return next(e)\n\
          })\n\
          on('tool.call', { tool: 'Probe' }, async ($, e, next) => {\n\
            const tools = [{ name: 'look', description: 'd', inputSchema: { type: 'object' } }]\n\
            const withTools = await $.model.complete({ from: {}, prompt: 'Risks?', tools }).catch((error) => error.message)\n\
            const nothing = await $.model.complete({ from: { agentId: 'a-gone' }, prompt: 'Risks?' }).catch((error) => error.message)\n\
            return { result: JSON.stringify({ forked, withTools, nothing }) }\n\
          })\n\
        }\n");
    let engine = Engine::spawn(vec![declared]).unwrap();
    let made: Value = serde_json::from_str(&probed(&engine, &session, json!({}))).unwrap();
    assert_eq!(made["withTools"], json!(format!("zz-from: model.complete: {} (host check)", super::model_messages::FROM_TAKES)));
    assert_eq!(made["nothing"], json!(format!("zz-from: model.complete: {} (host check)", super::prefix::NOT_HELD)));
    assert_eq!(made["forked"], json!([]));
    let _ = std::fs::remove_dir_all(dir);
}
