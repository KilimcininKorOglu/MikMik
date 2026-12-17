use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::json;
use tokio::sync::mpsc::UnboundedSender;
use tokio::task::JoinHandle;

use crate::agent::{AgentEvent, RunOptions};
use crate::api::{ContentBlock, Message, RequestScope};
use crate::tools::Runtime;

pub(crate) mod markers;
mod notes;
pub(crate) use notes::label_lines;

const INTERVAL: Duration = Duration::from_millis(30_000);
const HOLD_STEP: Duration = Duration::from_millis(2_000);
const HOLD_MAX_MS: u64 = 300_000;
const COLD_AFTER: Duration = Duration::from_millis(270_000);
const MAX_LABEL: usize = 100;
const MIN_MESSAGES: usize = 3;

pub fn prompt(previous: Option<&str>) -> String {
    summary_prompt(previous, false)
}

fn summary_prompt(previous: Option<&str>, writer: bool) -> String {
    let previous = previous.map_or_else(String::new, |label| {
        let (label, ask) = if writer {
            (label.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;"), "keep it if the agent is still doing that; otherwise say what is new")
        } else {
            (label.to_string(), "say something NEW")
        };
        format!("\nPrevious: {} \u{2014} {ask}.\n", serde_json::to_string(&label).unwrap_or_default())
    });
    let (whose, no_tools) = if writer { ("the agent's", "") } else { ("your", " Do not use tools.") };
    format!(
        "Describe {whose} most recent action in 3-5 words using present tense (-ing). Name the file or function, not the branch.{no_tools}\n{previous}\nGood: \"Reading runAgent.ts\"\nGood: \"Fixing null check in validate.ts\"\nGood: \"Running auth module tests\"\nGood: \"Adding retry logic to fetchUser\"\n\nBad (past tense): \"Analyzed the branch diff\"\nBad (too vague): \"Investigating the issue\"\nBad (too long): \"Reviewing full branch diff and AgentTool.tsx integration\"\nBad (branch name): \"Analyzed adam/background-summary branch diff\""
    )
}

static MEMORY_TAGS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"</?(?:cc-memory|cc_memory|ccmemory|CC-MEMORY|CC_MEMORY|CCMEMORY)(?:[\s/][^>]{0,1024})?>").expect("memory tag pattern")
});
static LINE_BREAK: LazyLock<Regex> = LazyLock::new(|| Regex::new("[\n\r\u{85}\u{b}\u{c}\u{2028}\u{2029}]").expect("line break pattern"));
static MARKDOWN_OPEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:#{1,6}(?:\s|$)|```|~~~)").expect("markdown opener"));
static INVISIBLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[\p{Cf}\p{Co}\p{Cn}\u{200B}-\u{200F}\u{202A}-\u{202E}\u{2066}-\u{2069}\u{FEFF}\u{E000}-\u{F8FF}]").expect("invisible pattern")
});
static IGNORABLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\p{Default_Ignorable_Code_Point}").expect("ignorable pattern"));
static CONTROLS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\x00-\x08\x0E-\x1F\x7F-\x9F]").expect("control pattern"));
static BLANKS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").expect("blank pattern"));

fn js_blank(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
}

pub(crate) fn one_line(text: &str) -> String {
    let mut text = text.to_string();
    for _ in 0..10 {
        let next = INVISIBLE.replace_all(&text, "").into_owned();
        if next == text {
            break;
        }
        text = next;
    }
    let text = IGNORABLE.replace_all(&text, "");
    let text = CONTROLS.replace_all(&text, "");
    BLANKS.replace_all(&text, " ").trim_matches(js_blank).to_string()
}

pub fn accept(reply: &str) -> Option<String> {
    let stripped = MEMORY_TAGS.replace_all(reply, "");
    let text = stripped.trim_matches(js_blank);
    if LINE_BREAK.is_match(text) {
        return None;
    }
    let label = crate::memory_text::lookalikes_to_plain(&one_line(text));
    if label.is_empty() || (label.encode_utf16().count() > MAX_LABEL && label.chars().count() > MAX_LABEL) {
        return None;
    }
    if MARKDOWN_OPEN.is_match(&label) || label.contains("```") || label.contains("~~~") {
        return None;
    }
    Some(label)
}

fn answered_only(messages: &[Message]) -> Vec<Message> {
    let answered: std::collections::HashSet<&str> = messages
        .iter()
        .filter(|message| message.role == "user")
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.as_str()),
            _ => None,
        })
        .collect();
    messages
        .iter()
        .filter(|message| {
            message.role != "assistant"
                || !message.content.iter().any(|block| matches!(block, ContentBlock::ToolUse { id, .. } if !answered.contains(id.as_str())))
        })
        .cloned()
        .collect()
}

fn fingerprint(message: &Message) -> u64 {
    let mut hasher = DefaultHasher::new();
    serde_json::to_string(message).unwrap_or_default().hash(&mut hasher);
    hasher.finish()
}

#[derive(Default)]
struct Inner {
    messages: Vec<Message>,
    tool_uses: u64,
    tokens: u64,
    awaiting_response: bool,
    responses_begun: u64,
    last_response_at: Option<Instant>,
    changed_model: bool,
}

#[derive(Default)]
struct Shared {
    inner: Mutex<Inner>,
}

impl Shared {
    fn with<R>(&self, edit: impl FnOnce(&mut Inner) -> R) -> R {
        edit(&mut self.inner.lock().unwrap_or_else(|error| error.into_inner()))
    }
}

pub struct Summarizer {
    shared: Arc<Shared>,
    timer: Option<JoinHandle<()>>,
}

impl Summarizer {
    pub fn for_run(opts: &RunOptions) -> Option<Self> {
        let task = opts.task.as_ref().filter(|task| !task.forked)?;
        let terminal = crate::transcript::interactive()
            && crate::tools::task::is_background(&task.task_id)
            && (crate::coordinator::active() || crate::tools::agent_prompt::fork_enabled());
        ((crate::sdk_control::initialize::agent_progress_summaries() || terminal) && !disabled())
            .then(|| Summarizer { shared: Arc::default(), timer: None })
    }

    pub fn publish(&self, messages: &[Message]) {
        self.shared.with(|inner| inner.messages = messages.to_vec());
    }

    pub fn request_begun(&self) {
        self.shared.with(|inner| inner.awaiting_response = true);
    }

    pub fn response_begun(&self) {
        self.shared.with(|inner| {
            if inner.awaiting_response {
                inner.responses_begun += 1;
                inner.awaiting_response = false;
                inner.last_response_at = Some(Instant::now());
            }
        });
    }

    pub fn model_changed(&self) {
        self.shared.with(|inner| inner.changed_model = true);
    }

    pub fn tool_uses(&self, count: u64) {
        self.shared.with(|inner| inner.tool_uses = count);
    }

    pub fn tokens(&self, count: u64) {
        self.shared.with(|inner| inner.tokens = count);
    }

    pub fn start(&mut self, rt: &Arc<Runtime>, opts: &RunOptions, scope: &RequestScope, tx: &UnboundedSender<AgentEvent>) {
        if self.timer.is_some() {
            return;
        }
        let (rt, opts, scope, tx, shared) = (rt.clone(), opts.clone(), scope.clone(), tx.clone(), self.shared.clone());
        self.timer = Some(tokio::spawn(async move { timer(rt, opts, scope, tx, shared).await }));
    }
}

impl Drop for Summarizer {
    fn drop(&mut self) {
        if let Some(timer) = self.timer.take() {
            timer.abort();
        }
    }
}

fn disabled() -> bool {
    crate::env_registry::env_bool("CLAUDE_CODE_DISABLE_AGENT_PROGRESS_SUMMARIES")
}

#[derive(Default)]
struct Memory {
    previous: Option<String>,
    sent: Vec<u64>,
    last_full: Option<String>,
    last_short: Option<String>,
    held_ms: u64,
    held_at_response: u64,
    reads_config: bool,
    writer_failed: bool,
}

fn claude_ai_chat() -> bool {
    crate::runtime_env::var("CLAUDE_CODE_SESSION_ORIGIN").as_deref() == Ok("claude_ai_chat")
}

async fn timer(rt: Arc<Runtime>, opts: RunOptions, scope: RequestScope, tx: UnboundedSender<AgentEvent>, shared: Arc<Shared>) {
    let mut memory = Memory {
        reads_config: !crate::sdk_control::initialize::agent_progress_summaries() || claude_ai_chat(),
        ..Memory::default()
    };
    let mut delay = INTERVAL;
    loop {
        tokio::time::sleep(delay).await;
        let held = fire(&rt, &opts, &scope, &tx, &shared, &mut memory).await;
        if !held {
            memory.held_ms = 0;
        }
        delay = if memory.held_ms > 0 { HOLD_STEP } else { INTERVAL };
    }
}

async fn fire(
    rt: &Arc<Runtime>,
    opts: &RunOptions,
    scope: &RequestScope,
    tx: &UnboundedSender<AgentEvent>,
    shared: &Shared,
    memory: &mut Memory,
) -> bool {
    if disabled() {
        return false;
    }
    let config = memory.reads_config.then(notes::current_config);
    let writer = notes::writer_model(config, memory.writer_failed, &opts.model, || {
        let auth_token = crate::runtime_env::var("ANTHROPIC_AUTH_TOKEN").is_ok_and(|token| !token.is_empty());
        notes::small_fast_writer(notes::issued_api_key(auth_token, rt.api.api_key().as_deref(), rt.api.auth_source()))
    });
    // A claude.ai chat never sends the whole conversation.
    if writer.is_none() && claude_ai_chat() && config.is_none_or(|config| config.source != notes::Source::Override) {
        return false;
    }
    let (transcript, awaiting, responses_begun, last_response_at, changed_model) = shared.with(|inner| {
        (inner.messages.clone(), inner.awaiting_response, inner.responses_begun, inner.last_response_at, inner.changed_model)
    });
    if transcript.len() < MIN_MESSAGES {
        return false;
    }
    let (context, short) = match &writer {
        Some(_) => {
            let carried = opts.task.as_ref().map(|task| markers::carried(&task.task_id)).unwrap_or_default();
            let lines = notes::label_lines(&transcript, &carried);
            let task = opts.prompt.as_deref().filter(|prompt| !prompt.is_empty())
                .or_else(|| crate::prompt::first_user_text(&transcript).ok().filter(|text| !text.is_empty()))
                .or_else(|| opts.task.as_ref().map(|task| task.description.as_str()))
                .unwrap_or_default();
            let cwd = rt.cwd();
            let written = notes::notes(task, &transcript, |name, input| Some(crate::agent::activity_description(name, input, &cwd)), notes::note_budget(&lines));
            (transcript.clone(), Some((written, lines)))
        }
        None => (answered_only(&transcript), None),
    };
    let ids: Vec<u64> = context.iter().map(fingerprint).collect();
    let key = match &short {
        Some((written, _)) => written.clone(),
        None => format!("{}:{}", context.len(), ids.last().copied().unwrap_or_default()),
    };
    if memory.sent.iter().any(|id| !ids.contains(id)) {
        memory.previous = None;
        memory.sent.clear();
    }
    let last = if short.is_some() { &mut memory.last_short } else { &mut memory.last_full };
    if key.is_empty() || last.as_deref() == Some(key.as_str()) {
        return false;
    }
    if short.is_none() {
        // The agent's own request has no answer yet and its prompt cache is
        // likely cold: look again every 2 s, for 5 min at most.
        let cold = last_response_at.is_none_or(|at| at.elapsed() >= COLD_AFTER);
        let own_request_cold = crate::model_switch::caching(&opts.model) && !changed_model && cold;
        let holding = own_request_cold && awaiting && (memory.held_ms == 0 || responses_begun == memory.held_at_response);
        if holding && memory.held_ms < HOLD_MAX_MS {
            if memory.held_ms == 0 {
                memory.held_at_response = responses_begun;
            }
            memory.held_ms += HOLD_STEP.as_millis() as u64;
            return true;
        }
    }
    if short.is_some() { memory.last_short = Some(key) } else { memory.last_full = Some(key) }

    let label = if let (Some(model), Some((written, lines))) = (&writer, &short) {
        let user = notes::writer_prompt(written, lines, memory.previous.as_deref(), &notes::language());
        let text = match notes::ask_writer(rt, scope, model, user).await {
            Ok(text) => text,
            Err(notes::WriterError::Status(400 | 403 | 404)) => {
                memory.writer_failed |= config.is_some_and(|config| config.source == notes::Source::Release);
                return false;
            }
            Err(_) => return false,
        };
        if text.trim_matches(js_blank).is_empty() {
            return false;
        }
        let Some(label) = notes::accept_writer(&notes::unescape(&text)) else {
            return false;
        };
        label
    } else {
        // The fork: the transcript, then the question, then any system turn
        // the agent's own next request would close with.
        let trailing = context.iter().rev().take_while(|message| message.role == "system").count();
        let (head, tail) = context.split_at(context.len() - trailing);
        let mut closing = vec![Message::user(prompt(memory.previous.as_deref()))];
        closing.extend(tail.iter().cloned());
        let reply = crate::agent::side_fork_blocks(rt, opts, head, &closing, true, scope).await;
        let Ok((blocks, _)) = reply else {
            return false;
        };
        // A reply that calls a tool ends the request without a label.
        if blocks.iter().any(|block| matches!(block, ContentBlock::ToolUse { .. })) {
            return false;
        }
        let Some(text) = blocks.iter().find_map(|block| match block {
            ContentBlock::Text { text, .. } => Some(text.as_str()),
            _ => None,
        }).filter(|text| !text.trim_matches(js_blank).is_empty()) else {
            return false;
        };
        let Some(label) = accept(text) else {
            return false;
        };
        label
    };
    memory.previous = Some(label.clone());
    memory.sent = ids;
    announce(opts, tx, shared, label);
    false
}

fn announce(opts: &RunOptions, tx: &UnboundedSender<AgentEvent>, shared: &Shared, label: String) {
    let Some(task) = &opts.task else { return };
    let (tool_uses, tokens) = shared.with(|inner| (inner.tool_uses, inner.tokens));
    crate::tools::task::note_progress(&task.task_id, &label);
    let _ = tx.send(AgentEvent::TaskProgress {
        task_id: task.task_id.clone(),
        run_id: task.run_id.clone(),
        tool_use_id: opts.subagent_parent.clone().unwrap_or_default(),
        description: label.clone(),
        subagent_type: task.subagent_type.clone(),
        last_tool_name: String::new(),
        summary: Some(label),
        usage: json!({
            "total_tokens": tokens,
            "tool_uses": tool_uses,
            "duration_ms": task.started.elapsed().as_millis() as u64,
        }),
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(text: &str) -> Message {
        Message::user(text)
    }

    fn assistant(blocks: Vec<ContentBlock>) -> Message {
        Message::assistant_blocks(blocks)
    }

    fn call(id: &str) -> ContentBlock {
        ContentBlock::ToolUse { id: id.into(), name: "Read".into(), input: json!({}) }
    }

    #[test]
    fn a_label_is_one_short_plain_line() {
        assert_eq!(accept("  Reading note.txt \n").as_deref(), Some("Reading note.txt"));
        assert_eq!(accept("Reading <cc-memory>x</cc-memory> files").as_deref(), Some("Reading x files"));
        assert_eq!(accept("Reading a\u{200b}b"), Some("Reading ab".to_string()));
        assert_eq!(accept("Reading a file\nthen another"), None);
        assert_eq!(accept("# Reading a file"), None);
        assert_eq!(accept("Reading ``` a file"), None);
        assert_eq!(accept(&"x".repeat(101)), None);
        assert_eq!(accept(&"x".repeat(100)).map(|label| label.len()), Some(100));
        assert_eq!(accept("   "), None);
    }

    #[test]
    fn an_unanswered_call_keeps_its_turn_out_of_the_fork() {
        let answered = vec![
            user("go"),
            assistant(vec![call("a")]),
            Message::user_blocks(vec![ContentBlock::tool_result("a", "ok", false)]),
            assistant(vec![call("b")]),
        ];
        let kept = answered_only(&answered);
        assert_eq!(kept.len(), 3);
        assert!(kept.iter().all(|message| message.role != "assistant" || message.content.iter().any(|block| matches!(block, ContentBlock::ToolUse { id, .. } if id == "a"))));
    }

    #[test]
    fn the_prompt_names_the_previous_label() {
        assert!(prompt(None).contains("Do not use tools.\n\nGood: \"Reading runAgent.ts\""));
        assert!(prompt(Some("Reading a.rs")).contains("Do not use tools.\n\nPrevious: \"Reading a.rs\" \u{2014} say something NEW.\n\nGood:"));
    }
}
