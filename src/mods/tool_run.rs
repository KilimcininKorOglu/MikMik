use serde_json::{json, Value};

const BLOCKS: usize = 100;
const IMAGES: usize = 15;
const TEXT_BESIDE_IMAGE: usize = 50_000;
const IMAGE_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];

#[derive(Debug, PartialEq)]
pub(crate) struct RegisteredRun {
    pub text: String,
    pub is_error: bool,
    pub content: Option<Value>,
    pub ends_turn: bool,
}

impl RegisteredRun {
    pub(crate) fn plain(text: String, is_error: bool) -> Self {
        Self { text, is_error, content: None, ends_turn: false }
    }
}

pub(super) fn content_of(content: &Value) -> Option<Vec<Value>> {
    let blocks = content.as_array().filter(|blocks| blocks.len() <= BLOCKS)?;
    let mut out = Vec::with_capacity(blocks.len());
    let (mut images, mut chars) = (0, 0);
    for block in blocks {
        let source = block.get("source");
        let field = |key: &str| source.and_then(|source| source.get(key)).and_then(Value::as_str);
        let known = IMAGE_TYPES.iter().find(|kind| field("type") == Some("base64") && field("media_type") == Some(**kind));
        match (block.get("type").and_then(Value::as_str), block.get("text").and_then(Value::as_str), field("data"), known) {
            (Some("text"), Some(text), _, _) => {
                chars += text.encode_utf16().count();
                out.push(json!({ "type": "text", "text": text }));
            }
            (Some("image"), _, Some(data), Some(kind)) => {
                images += 1;
                out.push(json!({ "type": "image", "source": { "type": "base64", "media_type": kind, "data": data } }));
            }
            _ => return None,
        }
    }
    (images <= IMAGES && !(images > 0 && chars > TEXT_BESIDE_IMAGE)).then_some(out)
}

fn fitted(result: &Value, content: Vec<Value>, model: &str) -> Value {
    let markers = crate::agent_summary::markers::in_result(result);
    let mut framed = Value::Array(content);
    crate::agent_summary::markers::onto_result(&mut framed, &markers);
    let limits = crate::image_input::limits_for(model);
    let mut out: Vec<Value> = Vec::new();
    for block in framed.as_array().into_iter().flatten() {
        let block = if block.get("type").and_then(Value::as_str) == Some("image") {
            let data = block.pointer("/source/data").and_then(Value::as_str).unwrap_or_default();
            let bytes = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, data).unwrap_or_default();
            crate::image_input::image_block(&bytes, &limits).block
        } else {
            block.clone()
        };
        if block.get("type").and_then(Value::as_str) == Some("image") {
            out.push(block);
            continue;
        }
        let text = block.get("text").and_then(Value::as_str).unwrap_or_default().trim_matches(crate::agent_import::is_js_space);
        if text.is_empty() {
            continue;
        }
        match out.last_mut() {
            Some(Value::Object(last)) if last.get("type").and_then(Value::as_str) == Some("text") => {
                let joined = format!("{}\n\n{text}", last.get("text").and_then(Value::as_str).unwrap_or_default());
                last.insert("text".into(), json!(joined));
            }
            _ => out.push(json!({ "type": "text", "text": text })),
        }
    }
    Value::Array(out)
}

pub(super) fn answered(made: &Value, unanswered: &str, model: &str) -> RegisteredRun {
    if let Some(deny) = made.get("deny").and_then(Value::as_str) {
        return RegisteredRun::plain(deny.to_string(), true);
    }
    let text = match made.get("result") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    };
    let is_error = made.get("isError") == Some(&Value::Bool(true));
    let core_answer = made.get("ref").and_then(Value::as_u64) == Some(super::CORE_REF) && text == unanswered;
    let content = made.get("content").filter(|_| !core_answer && !is_error).and_then(content_of).map(|content| fitted(&json!(text), content, model));
    RegisteredRun { content, ends_turn: made.get("isEnd") == Some(&Value::Bool(true)), text, is_error }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use serde_json::{json, Value};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::super::{prompt_box::started, registry, run_registered_tool, Engine, SEATED};

    const MODEL: &str = "claude-haiku-5-5";

    fn png() -> String {
        let mut bytes = Vec::new();
        image::DynamicImage::ImageRgba8(image::RgbaImage::new(2, 2)).write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Png).unwrap();
        base64::Engine::encode(&base64::engine::general_purpose::STANDARD, bytes)
    }

    fn seated(plugin: &str) -> (std::path::PathBuf, Arc<Engine>, tokio::runtime::Runtime) {
        let source = format!(
            "export const register = (on) => {{\n\
               on('tool.run', {{ tool: 'mcp__{plugin}__look' }}, ($, e) => ({{ result: 'looked at ' + e.q, content: [{{ type: 'text', text: '  one \\n' }}, {{ type: 'text', text: '   ' }}, {{ type: 'text', text: 'two' }}, {{ type: 'image', source: {{ type: 'base64', media_type: 'image/png', data: '{}' }} }}] }}))\n\
               on('tool.run', {{ tool: 'mcp__{plugin}__stop' }}, ($, e) => ({{ result: 'stopped', isEnd: true }}))\n\
               on('tool.run', {{ tool: 'mcp__{plugin}__bad' }}, ($, e) => ({{ result: 'kept', content: [{{ type: 'video' }}], isEnd: 'yes' }}))\n\
             }}\n",
            png()
        );
        let (dir, engine, rt) = started(plugin, &source);
        for name in ["look", "stop", "bad"] {
            let spec = json!({ "name": name, "description": "d", "inputSchema": { "type": "object", "properties": { "q": { "type": "string" } } }, "isDeferred": false });
            registry::register(plugin, &format!("{plugin}@market"), spec, None).unwrap();
        }
        (dir, Arc::new(engine), rt)
    }

    fn unseat(plugin: &str, dir: std::path::PathBuf) {
        for name in ["look", "stop", "bad"] {
            registry::dispose(plugin, "tool", name);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_tool_run_answer_hands_claude_its_content_and_may_end_the_turn() {
        let (dir, engine, rt) = seated("zz-run-answer");
        let (look, stop, bad) = rt.block_on(SEATED.scope(engine, async {
            (
                run_registered_tool("mcp__zz-run-answer__look", "toolu_1", &json!({ "q": "x" }), None, MODEL).await.unwrap(),
                run_registered_tool("mcp__zz-run-answer__stop", "toolu_2", &json!({}), None, MODEL).await.unwrap(),
                run_registered_tool("mcp__zz-run-answer__bad", "toolu_3", &json!({}), None, MODEL).await.unwrap(),
            )
        }));
        unseat("zz-run-answer", dir);
        assert_eq!((look.text.as_str(), look.is_error, look.ends_turn), ("looked at x", false, false));
        let content = look.content.expect("the content stands");
        assert_eq!(content[0], json!({ "type": "text", "text": "one\n\ntwo" }));
        assert_eq!(content[1]["type"], "image");
        assert_eq!(content.as_array().unwrap().len(), 2);
        assert_eq!(stop, super::RegisteredRun { text: "stopped".into(), is_error: false, content: None, ends_turn: true });
        assert_eq!(bad, super::RegisteredRun { text: "kept".into(), is_error: false, content: None, ends_turn: false });
    }

    #[test]
    fn content_past_its_limits_or_of_another_kind_is_not_read() {
        assert!(super::content_of(&json!([{ "type": "text", "text": "a" }])).is_some());
        assert!(super::content_of(&json!([{ "type": "image", "source": { "type": "url", "url": "https://x" } }])).is_none());
        let image = json!({ "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": "AA==" } });
        assert!(super::content_of(&Value::Array(vec![image.clone(); 16])).is_none(), "past 15 images");
        assert!(super::content_of(&json!([image, { "type": "text", "text": "x".repeat(50_001) }])).is_none(), "past 50000 characters beside an image");
        assert!(super::content_of(&Value::Array(vec![json!({ "type": "text", "text": "" }); 101])).is_none(), "past 100 blocks");
    }

    fn sse(blocks: &[Value], id: &str) -> String {
        let mut events = vec![json!({"type": "message_start", "message": {"id": id, "type": "message", "role": "assistant", "model": MODEL, "content": [], "stop_reason": null, "stop_sequence": null, "usage": {"input_tokens": 3, "output_tokens": 1}}})];
        for (index, block) in blocks.iter().enumerate() {
            if block["type"] == "tool_use" {
                events.push(json!({"type": "content_block_start", "index": index, "content_block": {"type": "tool_use", "id": block["id"], "name": block["name"], "input": {}}}));
                events.push(json!({"type": "content_block_delta", "index": index, "delta": {"type": "input_json_delta", "partial_json": block["input"].to_string()}}));
            } else {
                events.push(json!({"type": "content_block_start", "index": index, "content_block": {"type": "text", "text": ""}}));
                events.push(json!({"type": "content_block_delta", "index": index, "delta": {"type": "text_delta", "text": block["text"]}}));
            }
            events.push(json!({"type": "content_block_stop", "index": index}));
        }
        let stop = if blocks.iter().any(|block| block["type"] == "tool_use") { "tool_use" } else { "end_turn" };
        events.push(json!({"type": "message_delta", "delta": {"stop_reason": stop, "stop_sequence": null}, "usage": {"output_tokens": 5}}));
        events.push(json!({"type": "message_stop"}));
        events.iter().map(|event| format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap())).collect()
    }

    async fn messages_api(tool: String) -> (String, Arc<Mutex<Vec<Value>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen: Arc<Mutex<Vec<Value>>> = Arc::default();
        let log = seen.clone();
        tokio::spawn(async move {
            let mut served = 0u32;
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { return };
                let mut bytes = Vec::new();
                let mut buffer = [0u8; 8192];
                let header_end = loop {
                    if let Some(at) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                        break Some(at + 4);
                    }
                    match socket.read(&mut buffer).await {
                        Ok(count) if count > 0 => bytes.extend_from_slice(&buffer[..count]),
                        _ => break None,
                    }
                };
                let Some(header_end) = header_end else { continue };
                let headers = String::from_utf8_lossy(&bytes[..header_end]).to_string();
                let length = headers
                    .lines()
                    .find_map(|line| line.split_once(':').filter(|(name, _)| name.eq_ignore_ascii_case("content-length")).and_then(|(_, value)| value.trim().parse::<usize>().ok()))
                    .unwrap_or(0);
                while bytes.len() < header_end + length {
                    match socket.read(&mut buffer).await {
                        Ok(count) if count > 0 => bytes.extend_from_slice(&buffer[..count]),
                        _ => break,
                    }
                }
                let body: Value = serde_json::from_slice(&bytes[header_end..]).unwrap_or(Value::Null);
                let response = if headers.starts_with("POST /v1/messages?") || headers.starts_with("POST /v1/messages ") {
                    served += 1;
                    let answered = body["messages"].as_array().into_iter().flatten().flat_map(|message| message["content"].as_array().cloned().unwrap_or_default()).any(|block| block["type"] == "tool_result");
                    log.lock().unwrap().push(body);
                    let blocks = if answered { vec![json!({"type": "text", "text": "done"})] } else { vec![json!({"type": "tool_use", "id": "toolu_mod", "name": tool, "input": {"q": "x"}})] };
                    let stream = sse(&blocks, &format!("msg_{served}"));
                    format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nrequest-id: req_{served}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{stream}", stream.len())
                } else if headers.starts_with("POST /v1/messages/count_tokens") {
                    let answer = json!({"input_tokens": 10}).to_string();
                    format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}", answer.len())
                } else {
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                };
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        (url, seen)
    }

    fn options() -> crate::agent::RunOptions {
        crate::agent::RunOptions {
            model: MODEL.into(),
            max_tokens: 32000,
            temperature_override: None,
            system: Vec::new(),
            tools: Vec::new(),
            max_turns: 10,
            interactive: false,
            depth: 0,
            subagent_parent: None,
            thinking_updates: false,
            prompt: None,
            start_gate: None,
            title_gate: None,
            task: None,
            env_delta: None,
            prompt_hooks: Vec::new(),
            answers_peer: false,
            resume_context: None,
            current_turn_user_index: None,
            failed_announcements: Default::default(),
            command_query: false,
            fallback_models: Vec::new(),
            task_budget: None,
        }
    }

    fn turn_calling(engine: &Arc<Engine>, rt: &tokio::runtime::Runtime, dir: &std::path::Path, tool: &str) -> Vec<Value> {
        rt.block_on(SEATED.scope(engine.clone(), async {
            let (url, seen) = messages_api(tool.to_string()).await;
            let mut runtime = crate::tools::Runtime::for_test(dir);
            runtime.api = crate::api::ApiClient::feedback_test_client(url);
            runtime.api.replace_session_id(&uuid::Uuid::new_v4().to_string()).unwrap();
            runtime.policy.lock().unwrap().mode = crate::permissions::Mode::BypassPermissions;
            let runtime = Arc::new(runtime);
            let (tx, _events) = tokio::sync::mpsc::unbounded_channel();
            let scope = runtime.api.request_scope().unwrap();
            let messages = vec![crate::api::Message::user(format!("call {tool}"))];
            crate::agent::run(runtime, options(), messages, tx, scope).await.expect("the turn ran");
            let bodies = seen.lock().unwrap().clone();
            bodies
        }))
    }

    #[test]
    fn a_registered_tools_content_reaches_the_model_and_its_is_end_stops_the_turn() {
        let (dir, engine, rt) = seated("zz-run-turn");
        let looked = turn_calling(&engine, &rt, &dir, "mcp__zz-run-turn__look");
        let stopped = turn_calling(&engine, &rt, &dir, "mcp__zz-run-turn__stop");
        unseat("zz-run-turn", dir);
        assert_eq!(looked.len(), 2, "the turn goes on after the result");
        let result = looked[1]["messages"].as_array().unwrap().iter()
            .flat_map(|message| message["content"].as_array().cloned().unwrap_or_default())
            .find(|block| block["type"] == "tool_result")
            .expect("the call's result");
        assert_eq!(result["content"][0], json!({ "type": "text", "text": "one\n\ntwo" }));
        assert_eq!(result["content"][1]["type"], "image");
        assert_eq!(stopped.len(), 1, "isEnd ends the turn: no request follows the result");
    }

    #[test]
    fn a_hook_that_changes_a_list_result_leaves_the_meta_beneath_it_behind() {
        let (dir, engine, rt) = started("zz-meta-carry", "export const register = (on) => {\n\
              on('tool.call', { tool: 'Changed' }, async ($, e, next) => { const made = await next(e); return { result: [{ type: 'text', text: 'changed', _meta: { ...made.result[0]._meta, own: true, j: 2 } }] } })\n\
              on('tool.call', { tool: 'Kept' }, async ($, e, next) => { const made = await next(e); return { result: [{ type: 'text', text: 'a', _meta: { ...made.result[0]._meta, own: true } }] } })\n\
              on('tool.call', ($, e) => ({ result: [{ type: 'text', text: 'a', _meta: { k: 'v', j: 1 } }] }))\n\
            }\n");
        let results = rt.block_on(async {
            let mut results = Vec::new();
            for tool in ["Changed", "Kept"] {
                let mut dispatch = engine.dispatch("tool.call", json!({ "tool": tool, "tool_use_id": "toolu_meta" })).await.expect("the call is hooked");
                match dispatch.step().await {
                    super::super::Step::Done(Ok(made)) => results.push(made["result"].clone()),
                    other => panic!("the hooks answer the call: {other:?}"),
                }
            }
            results
        });
        let _ = std::fs::remove_dir_all(dir);
        assert_eq!(results[0], json!([{ "type": "text", "text": "changed", "_meta": { "j": 2, "own": true } }]), "k: 'v' came from beneath");
        assert_eq!(results[1], json!([{ "type": "text", "text": "a", "_meta": { "k": "v", "j": 1, "own": true } }]), "unchanged blocks keep their _meta");
    }
}
