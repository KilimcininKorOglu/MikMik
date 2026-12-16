use super::*;
use serde_json::json;

fn clean() -> HostState {
    let mut s = HostState::new(Some("clean-host"), false);
    s.projects_dir = PathBuf::from("/home/u/.claude/projects");
    s
}

fn unknown() -> HostState {
    let mut s = HostState::conservative();
    s.projects_dir = PathBuf::from("/home/u/.claude/projects");
    s
}

fn lines(v: &[Value]) -> String {
    v.iter().map(js_stringify).collect::<Vec<_>>().join("\n")
}

fn chat_use() -> Value {
    json!({"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"tu1","name":"ClaudeChats","input":{"q":"secret chat"}}]}})
}

fn chat_result() -> Value {
    json!({"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"tu1","content":"the chat text"}]}})
}

#[test]
fn stringify_follows_javascript() {
    let v = js_parse(r#"{"b":1.0,"2":true,"a":[1e21,0.5,-0],"1":"\u00e9\n"}"#).unwrap();
    assert_eq!(js_stringify(&v), r#"{"1":"é\n","2":true,"b":1,"a":[1e+21,0.5,0]}"#);
}

#[test]
fn utf16_length_and_trim_follow_javascript() {
    assert_eq!(js_len("a\u{1F600}"), 3);
    assert!(js_trim_is_empty(" \t\u{FEFF}\u{2028}"));
    assert!(!js_trim_is_empty("\u{85}"));
}

#[test]
fn jsonl_withholds_claude_chats_tool_use_and_result() {
    let text = lines(&[chat_use(), chat_result()]);
    let (out, hits) = protect_jsonl(&text, &clean());
    assert_eq!(hits, 0);
    let rows: Vec<Value> = out.lines().map(|l| js_parse(l).unwrap()).collect();
    assert_eq!(rows[0]["message"]["content"][0]["input"], json!({}));
    let len = js_len(&js_stringify(&chat_result()["message"]["content"][0]));
    assert_eq!(rows[1]["message"]["content"][0]["content"], json!(format!("[claude.ai chat content withheld: {len} characters]")));
}

#[test]
fn jsonl_without_chat_marker_is_untouched_text() {
    let text = "{\"type\":\"user\",  \"message\":{\"role\":\"user\",\"content\":\"hi\"}}\n\nnot json at all";
    let (out, hits) = protect_jsonl(text, &clean());
    assert_eq!((out.as_str(), hits), (text, 0));
}

#[test]
fn jsonl_chat_framing_text_in_api_request_blob_is_withheld() {
    let blob = json!({"type":"api-request-blob","hash":"h","message":{"role":"user","content":[{"type":"text","text":format!("{CHAT_FRAMING}\nchat body")}]}});
    let (out, _) = protect_jsonl(&js_stringify(&blob), &clean());
    let row = js_parse(&out).unwrap();
    let text = &row["message"]["content"][0]["text"];
    assert!(text.as_str().unwrap().starts_with("[claude.ai chat content withheld: "), "{out}");
}

#[test]
fn jsonl_marked_line_that_is_not_json_is_withheld_but_blank_lines_stay() {
    let text = "ClaudeChats \"ClaudeChats\" broken{\n   \n";
    let (out, _) = protect_jsonl(text, &clean());
    let n = "ClaudeChats \"ClaudeChats\" broken{".len();
    assert_eq!(out, format!("{{\"type\":\"line-withheld\",\"bytes\":{n}}}\n   \n"));
}

#[test]
fn saved_chat_file_reference_is_compacted() {
    let row = json!({"type":"attachment","filename":"/home/u/.claude/projects/x/tool-results/artifact-chat.1.txt","other":1});
    let (out, _) = protect_jsonl(&js_stringify(&row), &clean());
    assert_eq!(
        js_parse(&out).unwrap(),
        json!({"type":"compact_file_reference","filename":"/home/u/.claude/projects/x/tool-results/artifact-chat.1.txt","displayPath":"/home/u/.claude/projects/x/tool-results/artifact-chat.1.txt"})
    );
}

#[test]
fn plugin_row_data_is_dropped() {
    let row = json!({"type":"x","pluginRow":{"data":{"a":1},"keep":2}});
    let (out, _) = protect_jsonl(&js_stringify(&row), &clean());
    assert_eq!(out, r#"{"type":"x","pluginRow":{"keep":2}}"#);
}

#[test]
fn script_call_rows_lose_their_payload() {
    let progress = json!({"type":"progress","data":{"type":"hook","toolName":"t","toolUseId":"repl_1","phase":"p","secret":"x"}});
    let host_row = json!({"type":"host-row","block":{"type":"tool_use","id":"toolu_cc_9","name":"n","input":{"a":1}}});
    let user = json!({"type":"user","toolUseResult":{"big":1},"sandboxViolations":[1],"message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"repl_2","content":"out"},{"type":"text","text":"keep"}]}});
    let edit = json!({"type":"system","bashEditDiff":{"d":1},"subagent_file_changes":1});
    let (out, _) = protect_jsonl(&lines(&[progress, host_row, user, edit]), &clean());
    let rows: Vec<&str> = out.lines().collect();
    assert_eq!(rows[0], r#"{"type":"progress","data":{"type":"hook","toolName":"t","toolUseId":"repl_1","phase":"p"}}"#);
    assert_eq!(rows[1], r#"{"type":"host-row","block":{"type":"tool_use","id":"toolu_cc_9","name":"n","input":{}}}"#);
    assert_eq!(
        rows[2],
        r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"repl_2","content":"[left out of this upload: the result of a script's call]"},{"type":"text","text":"keep"}]}}"#
    );
    assert_eq!(rows[3], r#"{"type":"system","subagent_file_changes":1}"#);
}

#[test]
fn nested_progress_message_is_rewritten_even_when_unchanged() {
    let text = r#"{"type":"progress", "data":{"message":{"type":"user","message":{"role":"user","content":[{"type":"text","text":"\"repl_"}]}}}}"#;
    let (out, _) = protect_jsonl(text, &clean());
    assert_eq!(out, r#"{"type":"progress","data":{"message":{"type":"user","message":{"role":"user","content":[{"type":"text","text":"\"repl_"}]}}}}"#);
}

#[test]
fn compact_summary_rows_are_withheld_when_account_memory_is_in_play() {
    let summary = json!({"type":"user","isCompactSummary":true,"modelOnlyText":"x","toolUseResult":1,"summarizeMetadata":{"k":1},"message":{"role":"user","content":"long summary"}});
    let (out, hits) = protect_jsonl(&js_stringify(&summary), &unknown());
    assert_eq!(hits, 1);
    assert_eq!(
        out,
        r#"{"type":"user","isCompactSummary":true,"summarizeMetadata":{"k":1},"message":{"role":"user","content":"[conversation summary withheld: it may include account memory]"}}"#
    );
}

#[test]
fn repeated_compact_summary_gets_the_stdout_wrapper_and_array_content() {
    let row = json!({"type":"user","repeatsCompactSummary":true,"message":{"content":[{"type":"text","text":"s"}]}});
    let (out, hits) = protect_jsonl(&js_stringify(&row), &unknown());
    assert_eq!(hits, 1);
    assert_eq!(
        out,
        r#"{"type":"user","repeatsCompactSummary":true,"message":{"role":"user","content":[{"type":"text","text":"<local-command-stdout>[conversation summary withheld: it may include account memory]</local-command-stdout>"}]}}"#
    );
}

#[test]
fn post_compact_stdout_notice_counts_as_summary() {
    let row = json!({"type":"user","message":{"role":"user","content":"<local-command-stdout>PostCompact [x]</local-command-stdout>"}});
    let (out, hits) = protect_jsonl(&js_stringify(&row), &unknown());
    assert_eq!(hits, 1);
    assert!(out.contains("[conversation summary withheld"));
}

#[test]
fn api_request_blob_with_continuation_text_is_withheld() {
    let blob = json!({"type":"api-request-blob","message":{"role":"user","content":[{"type":"text","text":format!("{COMPACT_CONTINUATION} Summary: ...")},{"type":"text","text":"other"}]}});
    let (out, hits) = protect_jsonl(&js_stringify(&blob), &unknown());
    assert_eq!(hits, 1);
    let row = js_parse(&out).unwrap();
    assert_eq!(row["message"]["content"][0]["text"], json!(SUMMARY_WITHHELD));
    assert_eq!(row["message"]["content"][1]["text"], json!("other"));
    let plain = json!({"type":"api-request-blob","message":{"role":"assistant","content":COMPACT_CONTINUATION}});
    let text = js_stringify(&plain);
    assert_eq!(protect_jsonl(&text, &unknown()), (text, 0));
}

#[test]
fn fail_closed_unparseable_lines_are_replaced_with_their_byte_count() {
    let bom = "\u{FEFF}{broken";
    let (out, hits) = protect_jsonl(&format!("{bom}\n[1,2]\n   \n\"s\""), &unknown());
    let rows: Vec<&str> = out.split('\n').collect();
    assert_eq!(rows[0], format!("{{\"type\":\"line-withheld\",\"bytes\":{}}}", bom.len()));
    assert_eq!(rows[1], r#"{"type":"line-withheld","bytes":5}"#);
    assert_eq!(rows[2], "   ");
    assert_eq!(rows[3], r#"{"type":"line-withheld","bytes":3}"#);
    assert_eq!(hits, 3);
}

#[test]
fn clean_host_leaves_unparseable_and_compact_lines_alone() {
    let text = "{broken\n{\"type\":\"user\",\"isCompactSummary\":true,\"message\":{\"role\":\"user\",\"content\":\"s\"}}";
    assert_eq!(protect_jsonl(text, &clean()), (text.to_string(), 0));
}

#[test]
fn bom_and_nul_prefixed_lines_are_read_through_the_prefix() {
    let row = "\0\u{FEFF}{\"type\":\"user\",\"isCompactSummary\":true,\"message\":{\"role\":\"user\",\"content\":\"s\"}}";
    let (out, hits) = protect_jsonl(row, &unknown());
    assert_eq!(hits, 1);
    assert!(out.starts_with("{\"type\":\"user\""));
}

#[test]
fn registry_unknown_host_is_in_play_and_recorded_host_is_too() {
    assert!(account_memory_in_play(None));
    assert!(!account_memory_in_play(Some("reg-a")));
    record_account_memory_shown("reg-a", "   ");
    assert!(!account_memory_in_play(Some("reg-a")));
    record_account_memory_shown("reg-a", "I like tea");
    assert!(account_memory_in_play(Some("reg-a")));
    forget_account_memory("reg-a");
    assert!(!account_memory_in_play(Some("reg-a")));
}

#[test]
fn registry_each_signal_puts_a_host_in_play() {
    record_account_memory_tool_text("reg-b", "tool text");
    assert!(account_memory_in_play(Some("reg-b")));
    mark_account_memory_genuine("reg-c");
    assert!(account_memory_in_play(Some("reg-c")));
    mark_account_memory_dropped("reg-d");
    assert!(account_memory_in_play(Some("reg-d")));
    for host in ["reg-b", "reg-c", "reg-d"] {
        forget_account_memory(host);
    }
}

#[test]
fn registry_forgets_the_oldest_text_over_the_limit_and_marks_the_host() {
    let big = "x".repeat(MEMORY_CHAR_LIMIT / 2 + 1);
    record_account_memory_shown("reg-e", &format!("{big}1"));
    assert_eq!(ACCOUNT_MEMORY.lock().get("reg-e").map(|m| m.dropped), Some(false));
    record_account_memory_shown("reg-e", &format!("{big}2"));
    let registry = ACCOUNT_MEMORY.lock();
    let m = registry.get("reg-e").unwrap();
    assert!(m.dropped);
    assert_eq!(m.shown.len(), 1);
    drop(registry);
    forget_account_memory("reg-e");
}

#[test]
fn a_known_host_with_memory_withholds_compact_summaries() {
    mark_account_memory_genuine("reg-f");
    let state = HostState::new(Some("reg-f"), false);
    let row = json!({"type":"user","isCompactSummary":true,"message":{"role":"user","content":"s"}});
    let (_, hits) = protect_jsonl(&js_stringify(&row), &state);
    assert_eq!(hits, 1);
    forget_account_memory("reg-f");
}

#[test]
fn rows_withhold_claude_chats_and_keep_unrelated_rows_identical() {
    let plain = json!({"type":"user","message":{"role":"user","content":"hello"}});
    let rows = vec![plain.clone(), chat_use(), chat_result()];
    let out = protect_rows(&rows, &clean());
    assert_eq!(out[0], plain);
    assert_eq!(out[1]["message"]["content"][0]["input"], json!({}));
    assert!(out[2]["message"]["content"][0]["content"].as_str().unwrap().starts_with("[claude.ai chat content withheld: "));
}

#[test]
fn rows_a_result_of_an_unknown_tool_is_kept_unless_chats_were_used() {
    let use_row = json!({"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"t9","name":"REPL","input":{}}]}});
    let result = json!({"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t9","content":format!("{UNTRUSTED_CHAT} body")}]}});
    assert_eq!(protect_rows(&[use_row.clone(), result.clone()], &clean())[1], result);
    let mut chatty = clean();
    chatty.claude_chats_used = true;
    let out = protect_rows(&[use_row, result.clone()], &chatty);
    assert_ne!(out[1], result);
    let orphan = json!({"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"nope","content":format!("{UNTRUSTED_CHAT} body")}]}});
    assert_ne!(protect_rows(&[orphan.clone()], &unknown())[0], orphan);
    assert_eq!(protect_rows(&[orphan.clone()], &clean())[0], orphan);
}

#[test]
fn rows_without_laptop_memory_or_unpersisted_system_rows() {
    let rows = vec![
        json!({"type":"attachment","attachment":{"type":"cowork_memory_context","leg":"laptop","content":"m"}}),
        json!({"type":"attachment","attachment":{"type":"account_memory_recall","leg":"laptop"}}),
        json!({"type":"attachment","attachment":{"type":"account_memory_recall","leg":"cloud"}}),
        json!({"type":"system","persist":false}),
        json!({"type":"system","persist":true}),
        json!({"type":"user","message":{"role":"user","content":"hi"}}),
    ];
    let out = protect_rows(&rows, &clean());
    assert_eq!(out, vec![rows[2].clone(), rows[4].clone(), rows[5].clone()]);
}

#[test]
fn rows_with_unreadable_attachment_are_dropped_fail_closed() {
    let rows = vec![json!({"type":"attachment"}), json!({"type":"attachment","attachment":null})];
    assert!(protect_rows(&rows, &clean()).is_empty());
}

#[test]
fn rows_laptop_memory_puts_compact_summaries_in_play_on_a_clean_host() {
    let rows = vec![
        json!({"type":"attachment","attachment":{"type":"cowork_memory_context","leg":"laptop"}}),
        json!({"type":"user","isCompactSummary":true,"message":{"role":"user","content":"summary"}}),
    ];
    let out = protect_rows(&rows, &clean());
    assert_eq!(out.len(), 1);
    assert_eq!(out[0]["message"]["content"], json!(SUMMARY_WITHHELD));
}

#[test]
fn rows_compact_summaries_pass_on_a_clean_host_and_are_withheld_for_an_unknown_one() {
    let row = json!({"type":"user","isCompactSummary":true,"hostContent":1,"summarizeMetadata":2,"message":{"content":[{"type":"text","text":"s"}]}});
    assert_eq!(protect_rows(&[row.clone()], &clean())[0], row);
    let out = protect_rows(&[row], &unknown());
    assert_eq!(
        out[0],
        json!({"type":"user","isCompactSummary":true,"summarizeMetadata":2,"message":{"role":"user","content":[{"type":"text","text":SUMMARY_WITHHELD}]}})
    );
}

#[test]
fn rows_that_stay_on_this_computer_are_not_rewritten_except_summaries() {
    let mut state = unknown();
    state.stays_on_this_computer = true;
    let rows = vec![chat_use(), chat_result(), json!({"type":"user","repeatsCompactSummary":true,"message":{"role":"user","content":"s"}})];
    let out = protect_rows(&rows, &state);
    assert_eq!(out[0], rows[0]);
    assert_eq!(out[1], rows[1]);
    assert_eq!(out[2]["message"]["content"], json!(format!("<local-command-stdout>{SUMMARY_WITHHELD}</local-command-stdout>")));
}

#[test]
fn rows_script_blocks_and_plugin_rows() {
    let rows = vec![
        json!({"type":"user","pluginRow":{"data":1,"x":2},"message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"repl_1","content":"c"}]},"toolUseResult":9}),
        json!({"type":"progress","data":{"toolUseId":"toolu_cc_2","toolName":"t","extra":1}}),
        json!({"type":"attachment","attachment":{"type":"hook_system_message","toolUseID":"repl_4","toolName":"n","content":"secret"}}),
    ];
    let out = protect_rows(&rows, &clean());
    assert_eq!(
        out[0],
        json!({"type":"user","pluginRow":{"x":2},"message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"repl_1","content":"[left out of this upload: the result of a script's call]"}]}})
    );
    assert_eq!(out[1], json!({"type":"progress","data":{"toolName":"t","toolUseId":"toolu_cc_2"}}));
    assert_eq!(out[2], json!({"type":"attachment","attachment":{"type":"hook_system_message","toolUseID":"repl_4","toolName":"n"}}));
}

#[test]
fn rows_script_scrub_runs_after_chat_withholding() {
    let mut s = clean();
    s.claude_chats_used = true;
    let row = json!({"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"repl_1","content":UNTRUSTED_CHAT}]}});
    let out = protect_rows(&[row], &s);
    assert_eq!(out[0]["message"]["content"][0]["content"], json!("[left out of this upload: the result of a script's call]"));
}

const HEAD: &str = "<memory_prefetched_0123456789abcdef>\nnote\n\n";
const TAIL: &str = "\n</memory_prefetched_0123456789abcdef>";

fn prefetched(body: &str) -> Value {
    json!({"type":"attachment","uuid":"u1","rendered":"r","attachment":{"type":"cowork_memory_context","prefetched":true,"content":format!("{HEAD}{body}{TAIL}")}})
}

fn withdrawn(paths: Value, at: Value) -> Value {
    json!({"type":"attachment","uuid":"u2","attachment":{"type":"cowork_memory_context","prefetchedWithdrawn":true,"content":null,"withdrawnPaths":paths,"withdrawnAt":at}})
}

#[test]
fn parse_prefetched_round_trips_sections_and_versions() {
    let body = "=== /a.md ===\n[version: 0123456789ab] alpha\n\n=== /b.md ===\nbeta";
    let p = parse_prefetched(&format!("{HEAD}{body}{TAIL}")).unwrap();
    assert_eq!(p.sections.len(), 2);
    assert_eq!(p.sections[0].path.as_deref(), Some("/a.md"));
    assert_eq!(p.sections[0].version.as_deref(), Some("0123456789ab"));
    assert_eq!(p.sections[1].version, None);
    assert!(parse_prefetched("plain").is_none());
}

#[test]
fn withdrawn_paths_replace_the_text_of_those_files_in_earlier_rows() {
    let body = "=== /a.md ===\n[version: 0123456789ab] alpha\n\n=== /b.md ===\nbeta";
    let rows = vec![prefetched(body), withdrawn(json!(["/a.md"]), json!({}))];
    let out = protect_rows(&rows, &clean());
    assert_eq!(out.len(), 2);
    let content = out[0]["attachment"]["content"].as_str().unwrap();
    assert!(content.contains("=== /a.md ===\n[Removed: this memory file"), "{content}");
    assert!(content.contains("=== /b.md ===\nbeta"));
    assert!(!content.contains("alpha"));
    assert!(out[0].get("rendered").is_none());
    assert_ne!(js_len(content), js_len(rows[0]["attachment"]["content"].as_str().unwrap()));
}

#[test]
fn a_prefetch_whose_every_file_is_withdrawn_is_dropped() {
    let rows = vec![prefetched("=== /a.md ===\nalpha"), withdrawn(json!(["/a.md"]), json!({}))];
    let out = protect_rows(&rows, &clean());
    assert_eq!(out, vec![rows[1].clone()]);
}

#[test]
fn only_the_withdrawn_versions_are_removed() {
    let body = "=== /a.md ===\n[version: 0123456789ab] one\n\n=== /c.md ===\ntwo";
    let rows = vec![prefetched(body), withdrawn(json!(["/a.md"]), json!({"/a.md":["ffffffffffff"]}))];
    let out = protect_rows(&rows, &clean());
    assert_eq!(out[0], rows[0]);
    let rows = vec![prefetched(body), withdrawn(json!(["/a.md"]), json!({"/a.md":["0123456789ab"]}))];
    let out = protect_rows(&rows, &clean());
    assert!(!out[0]["attachment"]["content"].as_str().unwrap().contains("one"));
}

#[test]
fn an_unparseable_prefetch_under_withdrawal_is_dropped_fail_closed() {
    let rows = vec![json!({"type":"attachment","attachment":{"type":"cowork_memory_context","prefetched":true,"content":"free text"}}), withdrawn(json!(["/a.md"]), json!({}))];
    let out = protect_rows(&rows, &clean());
    assert_eq!(out, vec![rows[1].clone()]);
}

#[test]
fn memory_tool_inputs_and_results_are_blanked_before_the_last_cleared_context() {
    let cleared = json!({"type":"attachment","attachment":{"type":"cowork_memory_context","content":null}});
    let call = json!({"type":"assistant","message":{"role":"assistant","content":[
        {"type":"tool_use","id":"m1","name":"mcp__memory__memory_write","input":{"path":"/p.md","content":"private","extra":1}},
        {"type":"tool_use","id":"b1","name":"Bash","input":{"cmd":"ls"}}]},
        "wireToolInputs":{"m1":{"x":1},"b1":{"y":2}}});
    let result = json!({"type":"user","message":{"role":"user","content":[
        {"type":"tool_result","tool_use_id":"m1","content":"memory text"},
        {"type":"tool_result","tool_use_id":"b1","content":"files"}]}});
    let rows = vec![call, result, cleared.clone()];
    let out = protect_rows(&rows, &clean());
    assert_eq!(out[0]["message"]["content"][0]["input"], json!({"path":"/p.md","content":MEMORY_REMOVED}));
    assert_eq!(out[0]["message"]["content"][1]["input"], json!({"cmd":"ls"}));
    assert_eq!(out[0]["wireToolInputs"], json!({"b1":{"y":2}}));
    assert_eq!(out[1]["message"]["content"][0]["content"], json!(MEMORY_REMOVED));
    assert_eq!(out[1]["message"]["content"][1]["content"], json!("files"));
    assert_eq!(out[2], cleared);
}

#[test]
fn memory_recall_attachments_before_the_cleared_context_are_dropped() {
    let rows = vec![
        json!({"type":"attachment","attachment":{"type":"account_memory_recall","leg":"cloud"}}),
        json!({"type":"attachment","attachment":{"type":"cowork_memory_context","content":"anchor","anchor":true}}),
        json!({"type":"attachment","attachment":{"type":"cowork_memory_context","content":null}}),
    ];
    let out = protect_rows(&rows, &clean());
    assert_eq!(out, vec![rows[1].clone(), rows[2].clone()]);
}

#[test]
fn blank_input_follows_the_memory_tool_schema() {
    let Blanked::New(v) = blank_input(&json!("free text"), 0) else { panic!() };
    assert_eq!(v, json!({"content": MEMORY_REMOVED}));
    assert!(matches!(blank_input(&json!({"path":"/a","if_version":"v","include_preview":true}), 0), Blanked::Same));
    let Blanked::New(v) = blank_input(&json!({"path":["/a",1],"op":"x","ops":[{"op":"delete","path":"/b","content":"t","z":1},"s"]}), 0) else { panic!() };
    assert_eq!(v, json!({"path":MEMORY_REMOVED,"ops":[{"op":"delete","path":"/b","content":MEMORY_REMOVED},MEMORY_REMOVED]}));
    let many: Map<String, Value> = (0..33).map(|i| (format!("k{i}"), json!(1))).collect();
    let Blanked::New(v) = blank_input(&Value::Object(many), 0) else { panic!() };
    assert_eq!(v, json!({"content": MEMORY_REMOVED}));
    let Blanked::New(v) = blank_input(&json!({"ops":[[{"content":"x"}]]}), 0) else { panic!() };
    assert_eq!(v, json!({"ops":[[{"content":MEMORY_REMOVED}]]}));
}

#[test]
fn memory_tool_names() {
    assert!(is_memory_tool("mcp__memory__memory_read"));
    assert!(!is_memory_tool("mcp__memory__memory_read__x"));
    assert!(is_memory_tool("memory_search"));
    assert!(!is_memory_tool("Read"));
}


#[test]
fn a_memory_calls_text_fields_are_what_it_wrote() {
    let mut texts = Vec::new();
    memory_input_texts(
        &json!({"path": "/memories/a.md", "content": "body text", "if_version": "v1", "ops": [{"op": "replace", "new_str": "new", "path": "/x"}], "replacement": "r"}),
        &mut texts,
    );
    assert_eq!(texts, ["body text", "new", "r"]);
}
