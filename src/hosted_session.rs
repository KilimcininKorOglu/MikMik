//! What a session does when a self-hosted runner started it. The runner itself
//! is the `mikmik-runner` crate.

pub mod mcp_ownership;

pub mod reply_gate {
    use crate::api::{ContentBlock, Message, ToolDef};
    use crate::turn_reminders::Reminder;
    use serde::Deserialize;
    use serde_json::{Value, json};
    use std::sync::OnceLock;
    use std::time::Instant;

    static POLICY: OnceLock<Policy> = OnceLock::new();

    #[derive(Deserialize)]
    struct Policy {
        terminal_tools: Vec<String>,
        ask_text: String,
        max_asks_after_person: u8,
        max_asks_after_server_event: u8,
        max_asks_after_own_task: Option<u8>,
        max_asks_after_error: Option<u8>,
        ask_texts_after_error: Option<std::collections::HashMap<String, String>>,
        #[serde(default)] skip_while_worker_out: bool,
        #[serde(default)] skip_retry_while_server_down: bool,
        #[serde(skip)] prompt: Option<String>,
        #[serde(skip)] look: Option<Look>,
        #[serde(skip)] status: Option<Status>,
    }

    #[derive(Deserialize)]
    struct Look {
        servers: Vec<String>,
        not_after_tools: Vec<String>,
        look_tools: Vec<String>,
        text: String,
        text_after_look: String,
    }

    #[derive(Deserialize)]
    struct Status {
        seconds: u64,
        visible_tools: Vec<String>,
        text: String,
    }

    fn valid(s: &str, max: usize) -> bool {
        !s.is_empty() && s.encode_utf16().count() <= max
    }

    fn parse(raw: &str) -> Option<Policy> {
        if !valid(raw, 32768) { return None; }
        let mut value: Value = serde_json::from_str(raw).ok()?;
        let mut policy = Policy::deserialize(&value).ok()?;
        let p = &mut policy;
        p.ask_text = p.ask_text.trim().to_owned();
        if !valid(&p.ask_text, 4096) || !(1..=64).contains(&p.terminal_tools.len()) || !p.terminal_tools.iter().all(|s| valid(s, 256))
            || p.max_asks_after_person > 4 || p.max_asks_after_server_event > 4 || p.max_asks_after_error.unwrap_or(0) > 4 || p.max_asks_after_own_task.unwrap_or(0) > 4 { return None; }
        if let Some(map) = &mut p.ask_texts_after_error {
            if map.len() > 64 { return None; }
            for (name, text) in map {
                *text = text.trim().to_owned();
                if !valid(name, 256) || !valid(text, 4096) { return None; }
            }
        }
        p.prompt = value["prompt_reminder"].as_str().map(str::trim).filter(|s| valid(s, 2048)).map(str::to_owned);
        let names = |items: &[String], min, max| (min..=max).contains(&items.len()) && items.iter().all(|s| valid(s, 128));
        p.look = serde_json::from_value::<Look>(value["look_first"].take()).ok().filter(|l| {
            names(&l.servers, 1, 8) && names(&l.not_after_tools, 0, 32) && names(&l.look_tools, 1, 64)
                && valid(l.text.trim(), 2048) && valid(l.text_after_look.trim(), 2048)
        });
        p.status = serde_json::from_value::<Status>(value["status_nudge"].take()).ok().filter(|s| {
            (1..=86400).contains(&s.seconds) && names(&s.visible_tools, 1, 32) && valid(s.text.trim(), 2048)
        });
        Some(policy)
    }

    pub fn capture() {
        const KEY: &str = "CLAUDE_CODE_REPLY_GATE_POLICY";
        if let Some(raw) = std::env::var_os(KEY) {
            std::env::remove_var(KEY);
            if let Some(policy) = raw.to_str().and_then(parse) { let _ = POLICY.set(policy); }
        }
    }

    fn note(text: &str) -> Reminder {
        let text = text.trim();
        Reminder { attachment: json!({"type":"critical_system_reminder", "content":text}), text:text.to_owned() }
    }

    fn visible(names: &[String], tools: &[ToolDef]) -> bool {
        tools.iter().any(|t| names.contains(&t.name))
    }

    #[derive(Default)]
    pub struct LookState { looked: bool, told: bool }

    pub struct Turn<'a> {
        policy: &'a Policy,
        since: Instant,
        cap: u8,
        asks: u8,
        answered: bool,
        error: Option<&'a str>,
        before_error: u8,
        worked: bool,
    }

    pub fn begin(main: bool, person: bool, own_task: bool) -> Option<Turn<'static>> {
        let p = POLICY.get()?;
        if !main || crate::config::merged_setting("disableReplyCheck") == Some(Value::Bool(true)) { return None; }
        Some(Turn::new(p, person, own_task))
    }

    impl<'a> Turn<'a> {
        fn new(policy: &'a Policy, person: bool, own_task: bool) -> Self {
            let cap = if person { policy.max_asks_after_person } else if own_task { policy.max_asks_after_own_task.unwrap_or(policy.max_asks_after_server_event) } else { policy.max_asks_after_server_event };
            Self { policy, since:Instant::now(), cap, asks:0, answered:false, error:None, before_error:0, worked:false }
        }

        pub(crate) fn prompt(&self, delivered: bool) -> Option<Reminder> {
            self.policy.prompt.as_deref().filter(|_| delivered).map(note)
        }

        pub(crate) fn batch(&mut self, calls: &Message, results: &[ContentBlock], state: &mut LookState, auto: bool, tools: &[ToolDef]) -> Option<Reminder> {
            let mut eligible = false;
            let mut pending = false;
            for call in &calls.content {
                let ContentBlock::ToolUse { id, name, .. } = call else { continue };
                let Some(failed) = results.iter().find_map(|b| match b {
                    ContentBlock::ToolResult { tool_use_id, is_error, .. } if tool_use_id == id => Some(*is_error == Some(true)),
                    _ => None,
                }) else { pending = true; continue };
                if let Some(terminal) = self.policy.terminal_tools.iter().find(|s| *s == name) {
                    if failed {
                        if self.error.is_none() { self.before_error = self.asks; }
                        self.error = Some(terminal);
                    } else { self.answered = true; }
                }
                if failed { continue; }
                self.worked |= matches!(name.as_str(), "Agent" | "Task" | "SendMessage");
                if self.policy.status.as_ref().is_some_and(|s| s.visible_tools.contains(name)) { self.since = Instant::now(); }
                if let Some(l) = self.policy.look.as_ref().filter(|_| !state.told) {
                    state.looked |= l.look_tools.contains(name);
                    if let Some((server, tool)) = name.strip_prefix("mcp__").and_then(|s| s.split_once("__")) {
                        eligible |= l.servers.iter().any(|s| s == server) && !l.not_after_tools.iter().any(|s| s == tool);
                    }
                }
            }
            let l = self.policy.look.as_ref()?;
            if !auto || pending || !eligible || !visible(&l.look_tools, tools) { return None; }
            state.told = true;
            let mut item = note(if state.looked { &l.text_after_look } else { &l.text });
            item.attachment["lookFirst"] = json!(true);
            item.attachment["onlyAsSystemMessage"] = json!(true);
            Some(item)
        }

        pub(crate) fn status(&mut self, tools: &[ToolDef], now: Instant) -> Option<Reminder> {
            let s = self.policy.status.as_ref()?;
            if now.duration_since(self.since).as_secs() < s.seconds.max(60) || !visible(&s.visible_tools, tools) { return None; }
            self.since = now;
            Some(note(&s.text))
        }

        pub(crate) fn retry(&mut self, tools: &[ToolDef], own_task: bool, worker_out: bool) -> Option<String> {
            let p = self.policy;
            if self.answered || self.cap == 0 || self.asks >= 4 || !visible(&p.terminal_tools, tools)
                || (p.skip_while_worker_out && worker_out && (own_task || self.worked)) { return None; }
            let exhausted = match (self.error, p.max_asks_after_error) {
                (Some(_), Some(cap)) => self.asks - self.before_error >= cap,
                _ => self.asks >= self.cap,
            };
            if exhausted { return None; }
            if self.error.is_some() && p.skip_retry_while_server_down && tools.iter().filter(|t| p.terminal_tools.contains(&t.name)).all(|t| {
                crate::mcp::raw_names_of(&t.name).is_some_and(|(server, _)| matches!(crate::mcp::status_of(&server).as_deref(), Some("failed" | "needs-auth" | "disabled")))
            }) { return None; }
            self.asks += 1;
            let text = self.error.and_then(|name| p.ask_texts_after_error.as_ref()?.get(name)).unwrap_or(&p.ask_text);
            Some(format!("[projects-reply-gate] {text}"))
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        fn policy() -> Policy {
            parse(r#"{"terminal_tools":["Reply"],"ask_text":"Send it.","max_asks_after_person":1,"max_asks_after_server_event":0,"prompt_reminder":" Check the plan. ","status_nudge":{"seconds":1,"visible_tools":["Reply"],"text":"Update."},"look_first":{"servers":["a"],"not_after_tools":["skip"],"look_tools":["Reply"],"text":"Look.","text_after_look":"Look again."}}"#).unwrap()
        }
        fn tools() -> Vec<ToolDef> { vec![ToolDef { name:"Reply".into(), description:String::new(), input_schema:json!({}), defer_loading:false }] }

        #[test]
        fn host_prompt_reminder_requires_a_delivered_prompt() {
            let p = policy();
            let gate = Turn::new(&p, true, false);
            assert_eq!(gate.prompt(true).unwrap().text, "Check the plan.");
            assert!(gate.prompt(false).is_none());
        }

        #[test]
        fn host_status_nudge_restarts_after_each_notice() {
            let p = policy();
            let mut gate = Turn::new(&p, true, false);
            let start = gate.since;
            let check = |gate: &mut Turn<'_>, sec| gate.status(&tools(), start + std::time::Duration::from_secs(sec)).map(|item| item.text);
            assert_eq!(check(&mut gate, 59), None);
            assert_eq!(check(&mut gate, 60).as_deref(), Some("Update."));
            assert_eq!(check(&mut gate, 119), None);
        }

        #[test]
        fn host_look_first_only_after_a_successful_call_once() {
            let p = policy();
            let mut gate = Turn::new(&p, true, false);
            let calls = Message::assistant_blocks(vec![ContentBlock::ToolUse { name:"mcp__a__read".into(), id:"x".into(), input:json!({}) }]);
            let mut state = LookState::default();
            let mut run = |failed| gate.batch(&calls, &[ContentBlock::tool_result("x", "answer", failed)], &mut state, true, &tools()).map(|item| item.text);
            assert_eq!(run(true), None);
            assert_eq!(run(false).as_deref(), Some("Look."));
            assert_eq!(run(false), None);
        }

        #[test]
        fn projects_reply_gate_uses_the_opener_cap_and_available_tools() {
            let p = policy();
            let mut gate = Turn::new(&p, true, false);
            assert_eq!(gate.retry(&[], false, false), None);
            assert_eq!(gate.retry(&tools(), false, false).as_deref(), Some("[projects-reply-gate] Send it."));
            assert_eq!(gate.retry(&tools(), false, false), None);
            assert_eq!(Turn::new(&p, false, false).retry(&tools(), false, false), None);
        }
    }
}

#[cfg(unix)]
const SETUP_TOOLS: &str = "Bash,Read,Write,TodoWrite,TaskCreate,TaskGet,TaskList,TaskUpdate,self_hosted_runner_get_pool,self_hosted_runner_list_runners,self_hosted_runner_list_secrets,self_hosted_runner_read_health,self_hosted_runner_read_metrics,self_hosted_runner_spawn_local,self_hosted_runner_tail_log";

#[cfg(unix)]
const DOCTOR_TOOLS: &str = "Bash,Read,Write,TodoWrite,TaskCreate,TaskGet,TaskList,TaskUpdate,self_hosted_runner_get_pool,self_hosted_runner_list_runners,self_hosted_runner_list_sessions,self_hosted_runner_list_secrets,self_hosted_runner_read_health,self_hosted_runner_read_metrics,self_hosted_runner_tail_log,self_hosted_runner_requeue_session";

#[cfg(unix)]
pub fn wizard_tools(which: &str) -> Option<&'static str> {
    match which {
        "setup" => Some(SETUP_TOOLS),
        "doctor" => Some(DOCTOR_TOOLS),
        _ => None,
    }
}

#[cfg(unix)]
pub const RESUME_PROMPT: &str = "Continue from where you left off. This session moved to a new runner; files you created earlier may no longer exist, so verify the working directory state before relying on prior edits.";
#[cfg(unix)]
pub const RESUME_PROMPT_CUT_OFF: &str = "Continue from where you left off. This session moved to a new runner; files you created earlier may no longer exist, so verify the working directory state before relying on prior edits. If the result of a tool call above starts with \"[Tool call interrupted\", the runner that ran it stopped or lost its connection before the call's result was recorded. The call may have had nothing to do with that, or it may have caused it, for example by using too much memory. Before you run it again, check what it did and whether it could have brought the runner down; if it could, do the work another way.";

#[cfg(unix)]
const TOOL_FLAGS: [&str; 5] = ["tools", "allowedTools", "allowed-tools", "disallowedTools", "disallowed-tools"];

#[cfg(unix)]
pub fn expand_wizard(args: &mut Vec<String>) {
    let Some(first) = args.first() else { return };
    let (which, end) = if first == "--self-hosted-runner-wizard" {
        let Some(which) = args.get(1) else { return };
        (which.as_str(), 1)
    } else if let Some(which) = first.strip_prefix("--self-hosted-runner-wizard=") {
        (which, 0)
    } else {
        return;
    };
    if let Some(tools) = wizard_tools(which) {
        args.splice(..=end, [format!("--tools={tools}")]);
    }
}

#[cfg(unix)]
pub fn stage_tool_lists(dir: &std::path::Path, sdk: &str, args: &mut serde_json::Map<String, serde_json::Value>) -> std::io::Result<Option<(std::path::PathBuf, String)>> {
    use sha2::{Digest, Sha256};
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut lists = std::collections::BTreeMap::new();
    for flag in TOOL_FLAGS {
        if args.get(flag).and_then(serde_json::Value::as_str).is_some_and(|text| text.len() + flag.len() + 3 >= 131_072) {
            lists.insert(flag, args.remove(flag).expect("tool list present"));
        }
    }
    if lists.is_empty() {
        return Ok(None);
    }
    let body = serde_json::to_vec(&(sdk, lists))?;
    let file = dir.join(format!("remote-session-args-{}.json", uuid::Uuid::new_v4()));
    let mut out = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&file)?;
    if let Err(error) = out.write_all(&body) {
        let _ = std::fs::remove_file(&file);
        return Err(error);
    }
    let flag = format!("--session-args-file={}#sha256={:x}", file.display(), Sha256::digest(&body));
    Ok(Some((file, flag)))
}

#[cfg(unix)]
pub fn expand_tool_lists(args: &mut Vec<String>, dir: &std::path::Path) -> Option<()> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let index = args.iter().position(|arg| arg.starts_with("--session-args-file="))?;
    let (name, digest) = args[index].strip_prefix("--session-args-file=")?.rsplit_once("#sha256=")?;
    let path = std::path::Path::new(name);
    if path.parent()? != dir || !path.file_name()?.to_str()?.starts_with("remote-session-args-") {
        return None;
    }
    let mut file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.nlink() != 1 || meta.mode() & 0o077 != 0 {
        return None;
    }
    let mut body = Vec::new();
    file.read_to_end(&mut body).ok()?;
    if format!("{:x}", Sha256::digest(&body)) != digest {
        return None;
    }
    let (sdk, lists): (String, std::collections::BTreeMap<String, String>) = serde_json::from_slice(&body).ok()?;
    if !args.windows(2).any(|w| w[0] == "--sdk-url" && w[1] == sdk) || lists.keys().any(|key| !TOOL_FLAGS.contains(&key.as_str())) {
        return None;
    }
    args.splice(index..=index, lists.into_iter().map(|(key, text)| format!("--{key}={text}")));
    Some(())
}

#[cfg(all(test, unix))]
#[test]
fn long_tool_lists_are_bound_to_the_session_and_file_contents() {
    let root = crate::util::test_kit::scratch("runner-args");
    let text = "Read,".repeat(30_000);
    let mut server = serde_json::Map::from_iter([("allowedTools".into(), serde_json::Value::String(text.clone()))]);
    let (file, flag) = stage_tool_lists(&root, "https://example.invalid/a", &mut server).unwrap().unwrap();
    assert!(server.is_empty());
    let mut args = vec!["--sdk-url".into(), "https://example.invalid/b".into(), flag];
    assert!(expand_tool_lists(&mut args, &root).is_none());
    args[1] = "https://example.invalid/a".into();
    let mut good = args.clone();
    expand_tool_lists(&mut good, &root).unwrap();
    assert_eq!(good[2], format!("--allowedTools={text}"));
    std::fs::write(file, b"[]").unwrap();
    assert!(expand_tool_lists(&mut args, &root).is_none());
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
pub fn resumed_by_runner(prompt: Option<&str>) -> bool {
    prompt.is_some_and(|prompt| prompt == RESUME_PROMPT || prompt == RESUME_PROMPT_CUT_OFF)
}

#[cfg(not(unix))]
pub fn resumed_by_runner(_prompt: Option<&str>) -> bool {
    false
}
