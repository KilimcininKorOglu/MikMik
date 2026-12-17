use super::{class_of, inline_tools_refusal, inline_tools_strip_cause, refused_on_route, Answer, Query, RouteRefusals};

fn answer(status: u16, body: &str) -> Answer {
    Answer::new(status, body, false)
}

fn envelope(kind: &str, message: &str) -> String {
    serde_json::json!({"type": "error", "error": {"type": kind, "message": message}}).to_string()
}

fn bad(message: &str) -> Answer {
    answer(400, &envelope("invalid_request_error", message))
}

#[test]
fn an_answered_error_falls_in_the_class_the_reference_names() {
    let cases: &[(Answer, &str)] = &[
        (answer(400, r#"{"error":{"type":"invalid_request_error","details":{"error_code":"dlp_request_denied"}}}"#), "dlp_request_denied"),
        (answer(400, r#"{"error":{"type":"invalid_request_error","details":{"error_code":"claude_code_version_too_old"}}}"#), "claude_code_version_too_old"),
        (
            answer(403, r#"{"error":{"type":"permission_error","message":"Verify your account","details":{"error_code":"verification_required"}}}"#),
            "verification_required",
        ),
        (answer(429, &envelope("rate_limit_error", "slow down")), "rate_limit"),
        (answer(529, &envelope("overloaded_error", "Overloaded")), "server_overload"),
        (answer(500, &envelope("overloaded_error", "Overloaded")), "server_overload"),
        (bad("prompt is too long: 210000 tokens > 200000 maximum"), "prompt_too_long"),
        (bad("This model's maximum context length is 8192 tokens"), "prompt_too_long"),
        (bad("input length and `max_tokens` exceed context limit"), "prompt_too_long"),
        (bad("A maximum of 100 PDF pages may be provided."), "pdf_too_large"),
        (bad("The PDF specified is password protected."), "pdf_password_protected"),
        (bad("messages.0.content.1.image.source.base64: image exceeds 5 MB maximum"), "image_too_large"),
        (bad("Could not process image"), "image_unprocessable"),
        (bad("tools.3.custom.input_schema: JSON schema is invalid"), "tool_schema_invalid"),
        (bad("capability_rejected: document_block"), "document_unprocessable"),
        (bad("capability_rejected: media_budget"), "media_budget_exceeded"),
        (answer(413, &envelope("request_too_large", "Request exceeds the maximum size")), "request_too_large"),
        (answer(413, &envelope("request_too_large", "exceeds the context window")), "prompt_too_long"),
        (answer(400, "the request size (40000000 bytes) exceeds 32 MB limit"), "request_too_large"),
        (bad("messages.1: `tool_use` ids were found without `tool_result` blocks immediately after: toolu_1"), "tool_use_mismatch"),
        (bad("messages.2.content.0: unexpected `tool_use_id` found in `tool_result` blocks"), "unexpected_tool_result"),
        (bad("messages.1.content.2: `tool_use` ids must be unique"), "duplicate_tool_use_id"),
        (bad("Invalid model name"), "invalid_model"),
        (answer(404, &envelope("not_found_error", "model: claude-x")), "model_not_found"),
        (bad("messages.1.content.0: Invalid `signature` in `thinking` block"), "invalid_thinking_signature"),
        (bad("messages: text content blocks must be non-empty"), "empty_text_block"),
        (bad("diagnostics.previous_message_id: unknown"), "previous_message_id_invalid"),
        (bad("messages.1.content.0.tool_use_id: String should match pattern '^[a-zA-Z0-9_-]+$'"), "tool_use_id_invalid"),
        (bad("Grammar compilation timed out"), "grammar_compile_error"),
        (bad("The request body is not valid JSON"), "request_body_invalid_json"),
        (bad("Your credit balance is too low to access the Anthropic API."), "credit_balance_low"),
        (bad("x-api-key header is required"), "invalid_api_key"),
        (answer(403, &envelope("permission_error", "OAuth token has been revoked")), "token_revoked"),
        (answer(401, &envelope("authentication_error", "OAuth authentication is currently not allowed for this organization.")), "oauth_org_not_allowed"),
        (answer(401, &envelope("authentication_error", "invalid credentials")), "auth_error"),
        (answer(403, "Forbidden"), "auth_error"),
        (bad("Output blocked by content filtering policy"), "output_content_filtered"),
        (bad("This organization has been disabled."), "org_disabled"),
        (bad("We've updated our consumer terms"), "terms_not_accepted"),
        (bad("Web search is not enabled for this organization"), "feature_not_enabled_for_org"),
        (bad("You have reached your specified workspace API usage limits."), "usage_cap_reached"),
        (bad("messages.3: role 'system' must follow a user turn"), "system_role_misplaced"),
        (bad("Unexpected role \"system\". The input message role must be user or assistant"), "system_role_unsupported"),
        (bad("messages.1.content.0: invalid encrypted_content in search_result block"), "web_search_content_rejected"),
        (bad("invalid `encrypted_stdout` in encrypted_code_execution_result block"), "code_execution_output_rejected"),
        (bad("messages.1.content.0: `thinking` or `redacted_thinking` blocks in the latest assistant message cannot be modified"), "thinking_blocks_modified"),
        (answer(502, "<html><title>502 Bad Gateway</title></html>"), "server_error"),
        (answer(400, "Bad Request"), "client_error"),
        (answer(422, &envelope("invalid_request_error", "something else")), "client_error"),
    ];
    for (answer, class) in cases {
        assert_eq!(class_of(answer), *class, "{}", answer.message);
    }
}

#[test]
fn an_edge_refusal_is_network_edge_blocked() {
    let edge = Answer::new(403, r#"{"error":{"type":"forbidden","message":"blocked"}}"#, true);
    assert_eq!(class_of(&edge), "network_edge_blocked");
    let typed = Answer::new(403, r#"{"type":"error","error":{"type":"forbidden","message":"blocked"}}"#, true);
    assert_eq!(class_of(&typed), "auth_error");
}

#[test]
fn an_inline_tools_refusal_names_its_cause() {
    let tag = answer(422, &envelope("invalid_request_error", "messages.3.content.0: Input tag 'tool_definition' found using 'type' does not match any of the expected tags"));
    assert_eq!(inline_tools_refusal(&tag), Some("unsupported_on_platform"));
    let header = bad("Unexpected value(s) `inline-tools-2026-09-15` for the `anthropic-beta` header.");
    assert_eq!(inline_tools_refusal(&header), Some("header_rejected"));
    assert_eq!(inline_tools_refusal(&bad("tool definitions are not available on this platform")), Some("unsupported_on_platform"));
    assert_eq!(inline_tools_refusal(&bad("This tool kind cannot yet be defined in a message")), Some("kind_not_enabled"));
    assert_eq!(inline_tools_refusal(&bad("messages.2.content.1.tool.definition.name: 'Read' is already used by a declared tool")), Some("name_conflict"));
    assert_eq!(inline_tools_refusal(&bad("messages.2.content.1.tool.definition.input_schema: invalid")), Some("definition_refused"));
    assert_eq!(inline_tools_refusal(&bad("messages.2.content.1.tool.definition.ownership_metadata: invalid")), None);
    assert_eq!(inline_tools_refusal(&answer(500, &envelope("api_error", "tool definitions are not available on this platform"))), None);
    let both = bad("Unexpected value(s) `mid-conversation-tool-changes-2026-07-01`, `inline-tools-2026-09-15` for the `anthropic-beta` header.");
    assert_eq!(inline_tools_refusal(&both), Some("header_rejected"));
    assert_eq!(inline_tools_strip_cause(&both), None);
    assert_eq!(inline_tools_strip_cause(&header), Some("header_rejected"));
}

fn runner_query() -> Query<'static> {
    Query {
        main_thread: true,
        carried_check: true,
        entry_on_wire: true,
        runner_refusal: true,
        source: "repl_main_thread",
        model: "claude-opus-4-6",
        fast: false,
        fast_refused_before: false,
    }
}

#[test]
fn a_route_refusal_is_only_an_answer_nothing_else_names() {
    let query = runner_query();
    assert!(refused_on_route(&answer(502, "<html><title>502 Bad Gateway</title></html>"), &query));
    assert!(refused_on_route(&answer(403, "Forbidden"), &query));
    assert!(refused_on_route(&answer(400, "blocked by policy proxy"), &query));
    assert!(refused_on_route(&bad("safeguards: Extra inputs are not permitted"), &query));
    assert!(!refused_on_route(&bad("prompt is too long: 210000 tokens > 200000 maximum"), &query));
    assert!(!refused_on_route(&bad("Unexpected value(s) `cache-keepalive-2026-09-03` for the `anthropic-beta` header."), &query));
    assert!(!refused_on_route(&bad("tools.0.custom.defer_loading: capability_rejected: effort_unsupported"), &query));
    assert!(!refused_on_route(&bad("messages.1.content.0: invalid encrypted_content in search_result block"), &query));
    assert!(!refused_on_route(&answer(422, &envelope("invalid_request_error", "Input tag 'tool_definition' is not allowed")), &query));
    for gate in 0..4 {
        let mut gated = runner_query();
        match gate {
            0 => gated.main_thread = false,
            1 => gated.carried_check = false,
            2 => gated.entry_on_wire = false,
            _ => gated.runner_refusal = false,
        }
        assert!(!refused_on_route(&answer(502, "Bad Gateway"), &gated));
    }
}

#[test]
fn three_route_refusals_in_a_row_block_the_retries_check() {
    let mut refusals = RouteRefusals::default();
    refusals.observe(Some(502), true);
    refusals.observe(Some(502), true);
    assert_eq!(refusals.check_block(), None);
    refusals.observe(Some(503), true);
    assert_eq!(refusals.check_block(), Some("refused_on_route"));
    refusals.observe(Some(403), true);
    assert_eq!(refusals.check_block(), None);
    refusals.observe(Some(502), true);
    refusals.observe(None, false);
    refusals.observe(Some(502), true);
    refusals.observe(Some(502), true);
    assert_eq!(refusals.check_block(), None);
}

#[tokio::test]
async fn an_inline_tools_header_refusal_drops_the_beta_and_goes_again() {
    use super::super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    const CHILD: &str = "CLAUDE_TEST_INLINE_TOOLS_STRIP_CHILD";
    const NAME: &str = "api::error_class::tests::an_inline_tools_header_refusal_drops_the_beta_and_goes_again";
    if crate::runtime_env::var_os(CHILD).is_none() {
        let config = std::env::temp_dir().join(format!("inline-tools-strip-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&config).unwrap();
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command.args(["--exact", NAME]).env(CHILD, "1").env("CLAUDE_CONFIG_DIR", &config).env("CLAUDE_CODE_INLINE_TOOLS", "1");
        for name in [
            "_CLAUDE_CODE_ASSUME_FIRST_PARTY_BASE_URL",
            "ANTHROPIC_UNIX_SOCKET",
            "CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS",
            "CCR_SESSION_PROFILE",
            "CLAUDE_CODE_USE_GATEWAY",
            "CLAUDE_CODE_USE_BEDROCK",
            "CLAUDE_CODE_USE_FOUNDRY",
            "CLAUDE_CODE_USE_ANTHROPIC_AWS",
            "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD",
            "CLAUDE_CODE_USE_MANTLE",
            "CLAUDE_CODE_USE_VERTEX",
        ] {
            command.env_remove(name);
        }
        let output = command.output().unwrap();
        std::fs::remove_dir_all(&config).unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stdout));
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        return;
    }

    let refusal = r#"{"type":"error","error":{"type":"invalid_request_error","message":"Unexpected value(s) `inline-tools-2026-09-15` for the `anthropic-beta` header. Please consult our documentation at docs.claude.com or try again without the header."}}"#;
    let reply = {
        let frame = |event: &str, data: Value| format!("event: {event}\ndata: {data}\n\n");
        [
            frame("message_start", json!({"type": "message_start", "message": {"id": "msg_1", "type": "message", "role": "assistant", "model": "m", "content": [], "usage": {"input_tokens": 1, "output_tokens": 1}}})),
            frame("content_block_start", json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}})),
            frame("content_block_delta", json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "ok"}})),
            frame("content_block_stop", json!({"type": "content_block_stop", "index": 0})),
            frame("message_delta", json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 1}})),
            frame("message_stop", json!({"type": "message_stop"})),
        ]
        .concat()
    };
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        for index in 0..3 {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let mut buffer = [0u8; 4096];
            let header_end = loop {
                if let Some(pos) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                    break pos + 4;
                }
                let count = socket.read(&mut buffer).await.unwrap();
                assert_ne!(count, 0);
                bytes.extend_from_slice(&buffer[..count]);
            };
            let headers = String::from_utf8_lossy(&bytes[..header_end]).to_string();
            let length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length").then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap();
            while bytes.len() < header_end + length {
                let count = socket.read(&mut buffer).await.unwrap();
                assert_ne!(count, 0);
                bytes.extend_from_slice(&buffer[..count]);
            }
            let response = if index == 0 {
                format!("HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{refusal}", refusal.len())
            } else {
                format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len())
            };
            socket.write_all(response.as_bytes()).await.unwrap();
        }
    });
    let client = ApiClient {
        http: reqwest::Client::new(),
        base_url: format!("http://{address}"),
        lane: Lane::FirstParty,
        credential: Credential::shared(Some(Auth::ApiKey("dummy".into()))),
        refresh_lock: Default::default(),
        model: "claude-haiku-5-5".into(),
        entrypoint: "cli".into(),
        print_mode: false,
        agent_id: None,
        parent_agent_id: None,
        query_label: None,
        io: None,
        classifier_probe: Default::default(),
        recovery: Default::default(),
    };
    client.replace_session_id("inline-session").unwrap();
    let request = MessagesRequest {
        model: "claude-haiku-5-5".into(),
        messages: vec![Message::user("hello")],
        cache_breakpoints: false,
        compaction: None,
        prompt_suggestion: false,
        fold_system: false,
        auto_mode: false,
        bare: false,
        system: Vec::new(),
        tools: Some(vec![ToolDef {
            name: "Read".into(),
            description: "Read a file".into(),
            input_schema: json!({"type": "object"}),
            defer_loading: false,
        }]),
        metadata: None,
        scope: Some(client.request_scope().unwrap()),
        max_tokens: 32,
        thinking: None,
        context_management: None,
        context_hint: None,
        safeguards: None,
        output_config: None,
        stream: true,
        temperature: None,
        diagnostics: None,
        prompt_id: None,
        cache_ttl_1h: false,
        skip_cache_write: false,
        refusal_fallback: None,
        fallback_credit_lane: false,
        fallback_model: None,
    };
    let mut betas_sent: Vec<Vec<String>> = Vec::new();
    let mut resends = 0;
    let mut retries = 0;
    for _ in 0..2 {
        tokio::time::timeout(
            Duration::from_secs(5),
            client.stream(&request, None, |_, betas| {
                betas_sent.push(betas.to_vec());
                Ok(())
            }, |event| match event {
                StreamEvent::Resend => resends += 1,
                StreamEvent::Retry { .. } => retries += 1,
                _ => {}
            }),
        )
        .await
        .unwrap()
        .unwrap();
    }
    server.await.unwrap();
    let carries = |betas: &[String], beta: &str| betas.iter().any(|sent| sent == beta);
    assert_eq!(betas_sent.len(), 3);
    assert!(carries(&betas_sent[0], super::INLINE_TOOLS) && carries(&betas_sent[0], super::TOOL_CHANGES), "{betas_sent:?}");
    for later in &betas_sent[1..] {
        assert!(!carries(later, super::INLINE_TOOLS) && carries(later, super::TOOL_CHANGES), "{betas_sent:?}");
    }
    assert_eq!((resends, retries), (1, 0));
}
