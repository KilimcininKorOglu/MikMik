use std::collections::HashSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use serde_json::{json, Value};

use super::case::{Case, Focus, Grader, GraderArm, GraderKind, RegexMatch, ToolMatch};
use super::results::{js_json, Advisory};
use super::Refusal;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct MockMark {
    pub responder: String,
    pub verdict: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct ToolCall {
    pub name: String,
    pub input: Value,
    pub input_text: String,
    pub output: Option<String>,
    pub is_error: Option<bool>,
    pub plugin_approval: Option<Value>,
    pub denied_by_child: bool,
    pub mock: Option<MockMark>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Aborted {
    pub server: String,
    pub tool: String,
    pub reason: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct RunTrace {
    pub trace: Vec<Value>,
    pub tool_calls: Vec<ToolCall>,
    pub artifact_publishes: Vec<Value>,
    pub last_assistant_text: String,
    pub num_turns: u64,
    pub cost_usd: f64,
    pub timed_out: bool,
    pub killed_in_flight: bool,
    pub error: Option<String>,
    pub auth_rejected: Option<bool>,
    pub ended_on_api_error: bool,
    pub trace_path: String,
    pub mock_calls: Vec<Value>,
    pub mock_tally: Option<Value>,
    pub mock_recordings: Vec<Value>,
    pub aborted: Option<Aborted>,
    pub mock_setup_failure: Option<String>,
    pub managed_lock_failure: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Arm {
    With,
    Without,
}

impl Arm {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Arm::With => "with",
            Arm::Without => "without",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct GraderResult {
    pub name: String,
    pub passed: bool,
    pub weight: f64,
    pub explanation: String,
    pub judge_votes: Option<Vec<bool>>,
    pub evidence: Option<String>,
    pub with_only: bool,
    pub scored: bool,
}

impl GraderResult {
    fn new(grader: &Grader, passed: bool, explanation: impl Into<String>) -> Self {
        GraderResult {
            name: grader.name.clone(),
            passed,
            weight: grader.weight,
            explanation: explanation.into(),
            judge_votes: None,
            evidence: None,
            with_only: false,
            scored: true,
        }
    }
}

fn failed(grader: &Grader, reason: impl Into<String>) -> GraderResult {
    GraderResult::new(grader, false, reason)
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct GradeOutcome {
    pub results: Vec<GraderResult>,
    pub judge_cost_usd: f64,
    pub paid_graders_skipped: bool,
}

pub(crate) const JUDGE_SYSTEM: &str = "You are a strict, terse evaluation judge for coding-agent traces.";
const JUDGE_VOTES: usize = 3;
const RESPOND: &str = "Respond with exactly one word: PASS or FAIL.";

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum JudgePrompt {
    Text(String),
    Blocks(Vec<Value>),
}

pub(crate) struct JudgeRequest<'a> {
    pub system: &'a str,
    pub prompt: &'a JudgePrompt,
    pub model: Option<&'a str>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct JudgeAnswer {
    pub text: String,
    pub api_error: bool,
    pub media_stripped: Option<String>,
    pub cost_usd: f64,
}

pub(crate) type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub(crate) trait Judge: Send + Sync {
    fn ask<'a>(&'a self, request: JudgeRequest<'a>) -> BoxFuture<'a, Result<JudgeAnswer, String>>;
}

pub(crate) fn judge_model(model: Option<&str>) -> Option<String> {
    let model = model?;
    if model.is_empty() {
        return Some(String::new());
    }
    let alias = model.to_lowercase();
    let alias = alias.trim();
    if is_alias(alias) {
        return Some(crate::model::family_default(alias.trim_end_matches("[1m]")));
    }
    Some(model.to_string())
}

fn is_alias(name: &str) -> bool {
    matches!(name.trim_end_matches("[1m]"), "sonnet" | "opus" | "haiku" | "fable") && crate::model::family_alias(name).is_some()
}

pub(crate) fn small_fast_model() -> String {
    match crate::runtime_env::var("ANTHROPIC_SMALL_FAST_MODEL") {
        Ok(model) if !model.trim().is_empty() => model,
        _ => crate::model::family_default("haiku"),
    }
}

pub(crate) struct ApiJudge {
    pub api: Arc<crate::api::ApiClient>,
}

impl Judge for ApiJudge {
    fn ask<'a>(&'a self, request: JudgeRequest<'a>) -> BoxFuture<'a, Result<JudgeAnswer, String>> {
        Box::pin(async move {
            use crate::api::{ContentBlock, Message, MessagesRequest, SystemBlock};
            let model = request.model.map(str::to_string).unwrap_or_else(small_fast_model);
            let scope = self.api.request_scope().map_err(|error| error.to_string())?;
            let message = match request.prompt {
                JudgePrompt::Text(text) => Message::user(text.clone()),
                JudgePrompt::Blocks(blocks) => {
                    let content = blocks
                        .iter()
                        .map(|block| serde_json::from_value::<ContentBlock>(block.clone()).map_err(|error| error.to_string()))
                        .collect::<Result<Vec<_>, _>>()?;
                    Message::user_blocks(content)
                }
            };
            let messages = vec![message];
            let fingerprint = crate::prompt::first_user_text(&messages).map(crate::prompt::billing_fingerprint).unwrap_or_default();
            let header = crate::prompt::billing_line(&fingerprint, self.api.entrypoint());
            let billing = crate::prompt::billing_with_turn(&header, &crate::prompt::BillingTurn::default());
            let identity = if crate::tips::provider() == "vertex" {
                "You are Claude Code, Anthropic's official CLI for Claude."
            } else {
                "You are a Claude agent, built on Anthropic's Claude Agent SDK."
            };
            let body_request = MessagesRequest {
                model: model.clone(),
                max_tokens: crate::config::max_output_tokens(&model),
                cache_breakpoints: false,
                compaction: None,
                prompt_suggestion: false,
                fold_system: false,
                auto_mode: false,
                bare: false,
                system: vec![SystemBlock::text(billing), SystemBlock::text(identity), SystemBlock::text(request.system)],
                messages,
                tools: Some(Vec::new()),
                stream: true,
                temperature: None,
                metadata: Some(json!({
                    "user_id": json!({
                        "device_id": crate::config::seed_feature_cache(),
                        "account_uuid": self.api.account_uuid(),
                        "session_id": scope.session_id(),
                    }).to_string(),
                })),
                scope: Some(scope),
                thinking: (!crate::model::rejects_disabled_thinking(&model)).then(|| json!({"type": "disabled"})),
                context_management: None,
                context_hint: None,
                safeguards: None,
                output_config: None,
                diagnostics: None,
                cache_ttl_1h: false,
                skip_cache_write: false,
                prompt_id: None,
                refusal_fallback: None,
                fallback_credit_lane: false,
                fallback_model: None,
            };
            let (body, _) = crate::api::request_body(&body_request);
            let betas = self.api.helper_betas(&model);
            match self.api.side_query(&body, &betas, false, None, body_request.scope.as_ref()).await {
                Ok(reply) => {
                    let booked = if reply.model.is_empty() { model.as_str() } else { reply.model.as_str() };
                    Ok(JudgeAnswer {
                        cost_usd: crate::api::cost_usd(booked, &reply.usage),
                        text: reply.text,
                        api_error: false,
                        media_stripped: None,
                    })
                }
                Err(failure) => Ok(JudgeAnswer { text: failure.text(), api_error: true, media_stripped: None, cost_usd: 0.0 }),
            }
        })
    }
}

pub(crate) struct GradeCtx<'a> {
    pub case_: &'a Case,
    pub run: &'a RunTrace,
    pub arm: Option<Arm>,
    pub cwd_diff: Option<String>,
    pub sandbox_cwd: PathBuf,
    pub stub_publish_dir: Option<PathBuf>,
    pub judge: &'a dyn Judge,
    pub judge_model: Option<String>,
    pub skip_paid_graders: bool,
    pub mock_calls_with_only: bool,
    pub cancel: Option<&'a tokio_util::sync::CancellationToken>,
}

const SKILL_TOOL: &str = "Skill";

fn skill_grader(grader: &Grader) -> bool {
    grader.arm.is_none() && matches!(&grader.kind, GraderKind::ToolUsed { tool, .. } if tool == SKILL_TOOL)
}

pub(crate) async fn grade(ctx: &GradeCtx<'_>) -> GradeOutcome {
    let mock_calls_only = |grader: &Grader| {
        ctx.mock_calls_with_only
            && grader.arm.is_none()
            && matches!(&grader.kind,
                GraderKind::Regex { target: Focus::MockCalls, .. } | GraderKind::Llm { focus: Focus::MockCalls, .. })
    };
    let with_only = |grader: &Grader| grader.arm == Some(GraderArm::WithOnly) || skill_grader(grader) || mock_calls_only(grader);
    let all_with_only = ctx.case_.graders.iter().all(with_only);
    let graders: Vec<&Grader> = if ctx.arm == Some(Arm::Without) && !all_with_only {
        ctx.case_.graders.iter().filter(|grader| !with_only(grader)).collect()
    } else {
        ctx.case_.graders.iter().collect()
    };
    let paid_graders_skipped = ctx.skip_paid_graders
        && graders.iter().any(|grader| matches!(grader.kind, GraderKind::Llm { .. } | GraderKind::Baseline { .. }));
    let mut results = Vec::with_capacity(graders.len());
    let mut judge_cost_usd = 0.0;
    for grader in graders {
        let mut result = match run_grader(grader, ctx, &mut judge_cost_usd).await {
            Ok(result) => result,
            Err(message) => failed(grader, format!("grader threw: {message}")),
        };
        if ctx.arm.is_some() && !all_with_only && with_only(grader) {
            result.with_only = true;
        }
        result.scored = !result.with_only;
        results.push(result);
    }
    GradeOutcome { results, judge_cost_usd, paid_graders_skipped }
}

async fn run_grader(grader: &Grader, ctx: &GradeCtx<'_>, cost: &mut f64) -> Result<GraderResult, String> {
    match &grader.kind {
        GraderKind::Regex { target, pattern, flags, match_ } => regex_grader(grader, target, pattern, flags, *match_, ctx),
        GraderKind::ToolOrder { before, after } => tool_order(grader, before, after, ctx.run),
        GraderKind::ToolUsed { tool, input_match, min, max } => tool_used(grader, tool, input_match.as_deref(), *min, *max, ctx.run),
        GraderKind::FileExists { path, exists } => Ok(file_exists(grader, path, *exists, ctx.cwd_diff.as_deref())),
        GraderKind::Llm { .. } | GraderKind::Baseline { .. } if ctx.skip_paid_graders => Ok(failed(grader, "skipped: cost ceiling")),
        GraderKind::Llm { criteria, focus } => llm_grader(grader, criteria, focus, ctx, cost).await,
        GraderKind::Baseline { baseline_file, criteria } => baseline_grader(grader, baseline_file, criteria, ctx, cost).await,
    }
}

const ABORTED: &str = "The operation was aborted.";

fn throw_if_aborted(ctx: &GradeCtx<'_>) -> Result<(), String> {
    match ctx.cancel {
        Some(token) if token.is_cancelled() => Err(ABORTED.to_string()),
        _ => Ok(()),
    }
}

fn regex_grader(
    grader: &Grader,
    target: &Focus,
    pattern: &str,
    flags: &str,
    mode: RegexMatch,
    ctx: &GradeCtx<'_>,
) -> Result<GraderResult, String> {
    let read = read_focus(target, ctx)?;
    let shown = focus_label(target);
    let text = match read {
        FocusRead::Unavailable(reason) => return Ok(failed(grader, reason)),
        FocusRead::Image { media_type, path, .. } => {
            let hint = if matches!(mode, RegexMatch::NotContains | RegexMatch::Count(0)) {
                "to assert something is absent, have the case also write a text rendering and run this grader over that".to_string()
            } else {
                format!("grade what is visible with an llm grader (focus: {{source: file, path: {path}}})")
            };
            return Ok(failed(grader, format!("{shown} is an image ({media_type}); a regex grader needs text \u{2014} {hint}")));
        }
        FocusRead::Text { text, .. } => text,
    };
    let regex = JsRegExp::new(pattern, flags)?;
    let all_flags = if flags.contains('g') { flags.to_string() } else { format!("{flags}g") };
    let all = JsRegExp::new(pattern, &all_flags)?;
    let found = all.count(&text)?;
    let (passed, explanation) = match mode {
        RegexMatch::Contains => {
            let passed = regex.test(&text)?;
            (passed, if passed { format!("matched {pattern}") } else { format!("pattern not found in {shown}") })
        }
        RegexMatch::NotContains => {
            let passed = !regex.test(&text)?;
            (passed, if passed { "pattern absent as expected".to_string() } else { "pattern found (expected absent)".to_string() })
        }
        RegexMatch::Count(expected) => (found as u64 == expected, format!("found {found} matches (expected {expected})")),
    };
    Ok(GraderResult::new(grader, passed, explanation))
}

fn tool_order(grader: &Grader, before: &ToolMatch, after: &ToolMatch, run: &RunTrace) -> Result<GraderResult, String> {
    let first = position(&run.tool_calls, before)?;
    let second = position(&run.tool_calls, after)?;
    let Some(first) = first else {
        return Ok(failed(grader, format!("\"before\" tool {} never called", before.tool)));
    };
    let Some(second) = second else {
        return Ok(failed(grader, format!("\"after\" tool {} never called", after.tool)));
    };
    let passed = first < second;
    let explanation = if passed {
        format!("{}@{first} precedes {}@{second}", before.tool, after.tool)
    } else {
        format!("{}@{first} does NOT precede {}@{second}", before.tool, after.tool)
    };
    Ok(GraderResult::new(grader, passed, explanation))
}

fn tool_used(
    grader: &Grader,
    tool: &str,
    input_match: Option<&str>,
    min: Option<u64>,
    max: Option<u64>,
    run: &RunTrace,
) -> Result<GraderResult, String> {
    let wanted = ToolMatch { tool: tool.to_string(), input_match: input_match.map(str::to_string) };
    let mut count = 0u64;
    for call in &run.tool_calls {
        if call_matches(call, &wanted)? {
            count += 1;
        }
    }
    let low = min.unwrap_or(1);
    let passed = count >= low && max.is_none_or(|high| count <= high);
    let high = max.map_or_else(|| "\u{221e}".to_string(), |high| high.to_string());
    Ok(GraderResult::new(grader, passed, format!("{tool} called {count}x (expected {low}..{high})")))
}

fn file_exists(grader: &Grader, path: &str, exists: bool, cwd_diff: Option<&str>) -> GraderResult {
    let glob = path_glob(path);
    let present = cwd_diff
        .unwrap_or("")
        .split('\n')
        .filter(|line| !js_trim(line).is_empty())
        .any(|line| glob.as_ref().is_some_and(|glob| glob.is_match(js_trim(line))));
    let passed = present == exists;
    let explanation = if passed {
        format!("{path} {} as expected", if exists { "exists" } else { "absent" })
    } else {
        format!(
            "{path} {} (expected {})",
            if present { "exists" } else { "missing" },
            if exists { "present" } else { "absent" }
        )
    };
    GraderResult::new(grader, passed, explanation)
}

fn position(calls: &[ToolCall], wanted: &ToolMatch) -> Result<Option<usize>, String> {
    for (index, call) in calls.iter().enumerate() {
        if call_matches(call, wanted)? {
            return Ok(Some(index));
        }
    }
    Ok(None)
}

fn call_matches(call: &ToolCall, wanted: &ToolMatch) -> Result<bool, String> {
    if call.name != wanted.tool {
        return Ok(false);
    }
    match wanted.input_match.as_deref() {
        Some(pattern) if !pattern.is_empty() => JsRegExp::new(pattern, "")?.test(&call.input_text),
        _ => Ok(true),
    }
}

const GLOB_SPECIAL: &str = ".+^${}()|[]\\";

fn path_glob(glob: &str) -> Option<regex::Regex> {
    let chars: Vec<char> = glob.chars().collect();
    let mut out = String::from("^");
    let mut at = 0;
    while at < chars.len() {
        let c = chars[at];
        match c {
            '*' if chars.get(at + 1) == Some(&'*') => {
                if chars.get(at + 2) == Some(&'/') {
                    out.push_str(&format!("(?:{LINE_END_CLASS}*/)?"));
                    at += 2;
                } else {
                    out.push_str(LINE_END_CLASS);
                    out.push('*');
                    at += 1;
                }
            }
            '*' => out.push_str("[^/]*"),
            '?' => out.push_str(LINE_END_CLASS),
            c if GLOB_SPECIAL.contains(c) => {
                out.push('\\');
                out.push(c);
            }
            c => push_literal(&mut out, c),
        }
        at += 1;
    }
    out.push('$');
    regex::Regex::new(&out).ok()
}

fn push_literal(out: &mut String, c: char) {
    if regex_syntax_meta(c) {
        out.push('\\');
    }
    out.push(c);
}

fn regex_syntax_meta(c: char) -> bool {
    matches!(c, '\\' | '.' | '+' | '*' | '?' | '(' | ')' | '|' | '[' | ']' | '{' | '}' | '^' | '$')
}

const LONG_FILE: usize = 8000;
const MAX_FILE: u64 = 10_485_760;
const JUDGE_TEXT: usize = 100_000;
const JUDGE_TAIL: usize = 20_000;
pub(crate) const PUBLISH_DIR: &str = ".eval-artifacts";

enum FocusRead {
    Unavailable(String),
    Image { bytes: Vec<u8>, path: String, media_type: &'static str },
    Text { text: String, binary_head: Option<String> },
}

fn focus_label(focus: &Focus) -> String {
    match focus {
        Focus::File { path } => format!("file {path}"),
        other => focus_name(other).to_string(),
    }
}

fn focus_name(focus: &Focus) -> &'static str {
    match focus {
        Focus::Trace => "trace",
        Focus::LastMessage => "last_message",
        Focus::Files => "files",
        Focus::MockCalls => "mock_calls",
        Focus::File { .. } => "file",
    }
}

fn read_focus(focus: &Focus, ctx: &GradeCtx<'_>) -> Result<FocusRead, String> {
    let run = ctx.run;
    match focus {
        Focus::File { path } => {
            let published = publish_relative(path);
            if published.is_some() && ctx.stub_publish_dir.is_none() {
                return Err(format!(
                    "focus file {path} does not exist (artifact publishing was not granted for this run, so nothing was published)"
                ));
            }
            let root = match (&published, &ctx.stub_publish_dir) {
                (Some(_), Some(stub)) => stub.clone(),
                _ => ctx.sandbox_cwd.clone(),
            };
            let rel = published.as_deref().unwrap_or(path);
            let label = format!("case \"{}\" grader focus file \"{path}\"", ctx.case_.name);
            let root_label = if published.is_some() { "stub publish directory" } else { "run sandbox" };
            let resolved = super::fence::resolve_inside(&root, rel, &label, root_label).map_err(|refusal| refusal.message)?;
            throw_if_aborted(ctx)?;
            let bytes = read_focus_file(&root, &resolved, path).map_err(|refusal| refusal.message)?;
            throw_if_aborted(ctx)?;
            if let Some(media_type) = crate::image_input::sniff(&bytes) {
                return Ok(FocusRead::Image { bytes, path: path.clone(), media_type });
            }
            let binary_head = binary_head(&bytes);
            let text = String::from_utf8_lossy(&bytes);
            let text = text.strip_prefix('\u{feff}').unwrap_or(&text).to_string();
            Ok(FocusRead::Text { text, binary_head })
        }
        Focus::LastMessage => Ok(FocusRead::Text { text: run.last_assistant_text.clone(), binary_head: None }),
        Focus::Files => Ok(FocusRead::Text { text: ctx.cwd_diff.clone().unwrap_or_default(), binary_head: None }),
        Focus::MockCalls => {
            if run.mock_tally.is_none() {
                return Ok(FocusRead::Unavailable(
                    "no mock stand-ins were active in this run (--mocks off, or no mocks/ directory applies to this case) \u{2014} a mock_calls grader has nothing to check".into(),
                ));
            }
            let lines: Vec<String> = run
                .tool_calls
                .iter()
                .filter_map(|call| {
                    let mock = call.mock.as_ref()?;
                    let mut record = serde_json::Map::new();
                    record.insert("tool".into(), Value::String(call.name.clone()));
                    if !call.input.is_null() || call.input_text == "null" {
                        record.insert("input".into(), call.input.clone());
                    }
                    if let Some(output) = &call.output {
                        record.insert("output".into(), Value::String(output.clone()));
                    }
                    if call.is_error == Some(true) {
                        record.insert("isError".into(), Value::Bool(true));
                    }
                    record.insert("verdict".into(), Value::String(mock.verdict.clone()));
                    Some(js_json(&Value::Object(record)))
                })
                .collect();
            Ok(FocusRead::Text { text: lines.join("\n"), binary_head: None })
        }
        Focus::Trace => Ok(FocusRead::Text { text: trace_lines(&run.trace), binary_head: None }),
    }
}

fn trace_lines(trace: &[Value]) -> String {
    trace.iter().map(js_json).collect::<Vec<_>>().join("\n")
}

fn binary_head(bytes: &[u8]) -> Option<String> {
    let head = &bytes[..bytes.len().min(32)];
    let archive = (head.len() >= 4 && head[..4].eq_ignore_ascii_case(b"%pdf")) || head.starts_with(&[80, 75, 3, 4]);
    if archive {
        return Some(format!("it is a {}", crate::image_input::describe_bytes(bytes)));
    }
    let nul = bytes.iter().position(|byte| *byte == 0)?;
    Some(format!(
        "it contains a NUL byte at offset {nul} (binary data, UTF-16 text \u{2014} save such artifacts as UTF-8 \u{2014} or NUL-separated output; leading bytes: {})",
        crate::image_input::describe_bytes(bytes)
    ))
}

fn publish_relative(path: &str) -> Option<String> {
    let base = Path::new("/eval-run-base");
    let resolved = super::resolve_lexically(base, &path.replace('\\', "/"));
    let publish = base.join(PUBLISH_DIR);
    let rel = match resolved.strip_prefix(&publish) {
        Ok(rel) => rel.to_path_buf(),
        Err(_) => return None,
    };
    let rel = rel.to_string_lossy().to_string();
    if rel.is_empty() {
        return Some(".".into());
    }
    if rel.starts_with("..") {
        return None;
    }
    Some(rel)
}

fn link_escape(shown: &str) -> Refusal {
    Refusal::new(
        format!("focus file {shown} leaves the run directory through a link"),
        "grader focus file escapes the run directory via link",
    )
}

fn read_focus_file(root: &Path, path: &Path, shown: &str) -> Result<Vec<u8>, Refusal> {
    use crate::platform::{MetadataExt, OpenOptionsExt};
    use std::io::Read;

    let root_meta = crate::platform::lstat(root).ok().filter(|meta| meta.is_dir() && !meta.file_type().is_symlink());
    let Some(root_meta) = root_meta else { return Err(link_escape(shown)) };
    let real_root = match crate::platform::canonicalize(root) {
        Ok(real) if real == root => real,
        _ => return Err(link_escape(shown)),
    };
    match crate::platform::stat(&real_root) {
        Ok(meta) if meta.ino() == root_meta.ino() && meta.dev() == root_meta.dev() => {}
        _ => return Err(link_escape(shown)),
    }
    let file = match std::fs::OpenOptions::new().read(true).custom_flags(crate::platform::O_NONBLOCK).open(path) {
        Ok(file) => file,
        Err(error) if super::is_missing(&error) => {
            return Err(Refusal::new(format!("focus file {shown} does not exist"), "grader focus file does not exist"));
        }
        Err(error) => {
            let code = super::errno_code(&error).unwrap_or_else(|| "unknown error".into());
            return Err(Refusal::new(format!("focus file {shown} is unreadable ({code})"), "grader focus file unreadable"));
        }
    };
    let meta = crate::platform::fstat(&file).map_err(|_| link_escape(shown))?;
    if !meta.is_file() {
        return Err(Refusal::new(format!("focus file {shown} is not a regular file"), "grader focus file not a regular file"));
    }
    if meta.nlink() > 1 {
        return Err(Refusal::new(
            format!("focus file {shown} has more than one hard link, so the grader cannot tell whether it also lives outside the run directory \u{2014} not read (point the focus at a file with a single link, e.g. a copy)"),
            "grader focus file has multiple hard links",
        ));
    }
    if meta.ino() == 0 {
        return Err(link_escape(shown));
    }
    let opened = opened_path(&file);
    let actual = match &opened {
        Some(actual) => Some(actual.clone()),
        None => crate::platform::canonicalize(path).ok(),
    };
    let Some(actual) = actual.filter(|actual| super::strictly_inside(&real_root, actual)) else {
        return Err(link_escape(shown));
    };
    if opened.is_none() {
        match crate::platform::stat(&actual) {
            Ok(now) if now.ino() == meta.ino() && now.dev() == meta.dev() && now.nlink() == 1 => {}
            _ => return Err(link_escape(shown)),
        }
    }
    if meta.len() > MAX_FILE {
        return Err(Refusal::new(format!("focus file {shown} exceeds {}", format_bytes(MAX_FILE)), "grader focus file too large"));
    }
    let size = meta.len();
    let mut bytes = Vec::with_capacity(size as usize);
    let read = (&file).take(size + 1).read_to_end(&mut bytes);
    if read.is_err() || bytes.len() as u64 != size {
        return Err(Refusal::new(
            format!("focus file {shown} changed while being read (vetted at {size} bytes); try again"),
            "grader focus file changed during read",
        ));
    }
    Ok(bytes)
}

#[cfg(target_os = "macos")]
fn opened_path(file: &std::fs::File) -> Option<PathBuf> {
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    let mut buffer = [0u8; libc::PATH_MAX as usize];
    // SAFETY: file owns a live descriptor and buffer has PATH_MAX writable bytes.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETPATH, buffer.as_mut_ptr()) } != 0 {
        return None;
    }
    let end = buffer.iter().position(|byte| *byte == 0)?;
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(&buffer[..end])))
}

#[cfg(target_os = "linux")]
fn opened_path(file: &std::fs::File) -> Option<PathBuf> {
    use std::os::fd::AsRawFd;
    std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).ok()
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn opened_path(_file: &std::fs::File) -> Option<PathBuf> {
    None
}

pub(crate) fn format_bytes(bytes: u64) -> String {
    let kib = bytes as f64 / 1024.0;
    if kib < 1.0 {
        return format!("{bytes} bytes");
    }
    let fixed = |value: f64| super::results::to_fixed(value, 1);
    let trim = |text: String| text.strip_suffix(".0").map(str::to_string).unwrap_or(text);
    if fixed(kib).parse::<f64>().unwrap_or(f64::MAX) < 1024.0 {
        return format!("{}KB", trim(fixed(kib)));
    }
    let mib = kib / 1024.0;
    if fixed(mib).parse::<f64>().unwrap_or(f64::MAX) < 1024.0 {
        return format!("{}MB", trim(fixed(mib)));
    }
    format!("{}GB", trim(fixed(mib / 1024.0)))
}

async fn llm_grader(grader: &Grader, criteria: &str, focus: &Focus, ctx: &GradeCtx<'_>, cost: &mut f64) -> Result<GraderResult, String> {
    let read = match focus {
        Focus::Trace => FocusRead::Text { text: trace_digest(&ctx.run.trace), binary_head: None },
        other => read_focus(other, ctx)?,
    };
    let shown = focus_label(focus);
    let intro = format!("You are grading the output of a coding agent against a criterion.\n\nCriterion:\n{criteria}");
    let (prompt, evidence, note, image_path) = match read {
        FocusRead::Unavailable(reason) => return Ok(failed(grader, reason)),
        FocusRead::Text { binary_head: Some(head), .. } => {
            return Ok(failed(grader, format!(
                "{shown} cannot be shown to the judge as text \u{2014} {head}. It is not a supported image either (PNG/JPEG/GIF/WebP), so have the case render it to an image or write its content as a UTF-8 text file, and grade that."
            )));
        }
        FocusRead::Image { bytes, path, media_type } => {
            let model = judge_model(ctx.judge_model.as_deref()).unwrap_or_else(small_fast_model);
            let limits = crate::image_input::limits_for(&model);
            let prepared = crate::image_input::image_block(&bytes, &limits);
            let source = prepared.block.get("source");
            let base64 = source.filter(|source| source.get("type").and_then(Value::as_str) == Some("base64"));
            let (true, Some(source)) = (prepared.is_image(), base64) else {
                let why = if prepared.block.get("type").and_then(Value::as_str) == Some("text") {
                    prepared.block.get("text").and_then(Value::as_str).unwrap_or("").to_string()
                } else {
                    "unexpected image source".to_string()
                };
                return Ok(failed(grader, format!("focus file {path} could not be prepared as an image for the judge: {why}")));
            };
            let sent_type = source.get("media_type").and_then(Value::as_str).unwrap_or("").to_string();
            let data = source.get("data").and_then(Value::as_str).unwrap_or("");
            let shown_size = prepared
                .dimensions
                .as_ref()
                .filter(|dims| dims.display_width != 0)
                .map(|dims| format!(", {}x{}px", dims.display_width, dims.display_height))
                .unwrap_or_default();
            let disk_size = crate::image_input::header_dimensions(&bytes)
                .map(|(width, height)| format!(", {width}x{height}px"))
                .unwrap_or_default();
            let evidence = format!(
                "[image shown to the judge: {path} \u{2014} sent as {sent_type}, {}{shown_size}; file on disk: {media_type}, {}{disk_size}]",
                format_bytes(base64_len(data)),
                format_bytes(bytes.len() as u64),
            );
            let blocks = vec![
                json!({"type": "text", "text": format!("{intro}\n\nAgent output ({shown}) is the attached image:")}),
                prepared.block.clone(),
                json!({"type": "text", "text": RESPOND}),
            ];
            (JudgePrompt::Blocks(blocks), evidence, " (image)".to_string(), Some(path))
        }
        FocusRead::Text { text, .. } => {
            let shown_text = match (text.is_empty(), focus) {
                (true, Focus::Files) => "(no file changes)".to_string(),
                (true, Focus::MockCalls) => "(no mocked tool calls)".to_string(),
                _ => text,
            };
            let evidence = head_tail(&shown_text, JUDGE_TEXT - JUDGE_TAIL, JUDGE_TAIL);
            let prompt = format!("{intro}\n\n\nAgent output ({shown}):\n{evidence}\n\n\n{RESPOND}");
            let units = utf16_len(&shown_text);
            let note = if matches!(focus, Focus::File { .. }) && units > LONG_FILE {
                format!(" \u{2014} note: long file ({units} chars); llm judges are noisy on long inputs, prefer a regex grader for large artifacts")
            } else {
                String::new()
            };
            (JudgePrompt::Text(prompt), evidence, note, None)
        }
    };
    let votes = match ask_votes(&prompt, ctx, cost).await {
        Ok(votes) => votes,
        Err(JudgeError::MediaRejected(reason)) if image_path.is_some() => {
            return Ok(failed(grader, format!(
                "focus file {} was rejected by the API as an image ({reason}) \u{2014} the artifact may be truncated or corrupt, or the judge route does not accept images",
                image_path.unwrap_or_default()
            )));
        }
        Err(error) => return Err(error.message()),
    };
    let passed = majority(&votes);
    let mut result = GraderResult::new(grader, passed, format!("judge votes: {}{note}", vote_line(&votes)));
    result.judge_votes = Some(votes);
    result.evidence = Some(evidence);
    Ok(result)
}

async fn baseline_grader(grader: &Grader, baseline_file: &str, criteria: &str, ctx: &GradeCtx<'_>, cost: &mut f64) -> Result<GraderResult, String> {
    let baseline = match read_baseline(ctx.case_, baseline_file) {
        Ok(Some(lines)) => lines,
        Ok(None) => return Ok(failed(grader, format!("baseline file {baseline_file} does not exist"))),
        Err(message) => return Ok(failed(grader, format!("failed to read baseline: {message}"))),
    };
    let prompt = [
        "You are comparing a NEW coding-agent trajectory against a BASELINE.".to_string(),
        format!("Criterion:\n{criteria}"),
        format!("\nBASELINE trajectory:\n{}", trace_digest(&baseline)),
        format!("\nNEW trajectory:\n{}", trace_digest(&ctx.run.trace)),
        "\nDoes the NEW trajectory satisfy the criterion at least as well as the BASELINE?".to_string(),
        RESPOND.to_string(),
    ]
    .join("\n\n");
    let votes = ask_votes(&JudgePrompt::Text(prompt), ctx, cost).await.map_err(|error| error.message())?;
    let passed = majority(&votes);
    let mut result = GraderResult::new(grader, passed, format!("judge votes: {}", vote_line(&votes)));
    result.judge_votes = Some(votes);
    Ok(result)
}

fn read_baseline(case_: &Case, baseline_file: &str) -> Result<Option<Vec<Value>>, String> {
    let path = super::fence::case_file(case_, baseline_file, "baseline_file").map_err(|refusal| refusal.message)?;
    let Some(text) = super::case::read_capped_text(&path, MAX_FILE, "baseline file").map_err(|refusal| refusal.message)? else {
        return Ok(None);
    };
    let mut lines = Vec::new();
    for line in text.split('\n').filter(|line| !js_trim(line).is_empty()) {
        lines.push(serde_json::from_str::<Value>(line).map_err(|error| format!("JSON Parse error: {error}"))?);
    }
    Ok(Some(lines))
}

enum JudgeError {
    Thrown(String),
    MediaRejected(String),
}

impl JudgeError {
    fn message(self) -> String {
        match self {
            JudgeError::Thrown(message) => message,
            JudgeError::MediaRejected(_) => "attached media rejected by the API".into(),
        }
    }
}

async fn ask_votes(prompt: &JudgePrompt, ctx: &GradeCtx<'_>, cost: &mut f64) -> Result<Vec<bool>, JudgeError> {
    // `h ? Sft(model h) : I4(default)`: an empty name is falsy.
    let model = judge_model(ctx.judge_model.as_deref()).filter(|model| !model.is_empty());
    let mut votes = Vec::with_capacity(JUDGE_VOTES);
    for _ in 0..JUDGE_VOTES {
        let answer = ctx
            .judge
            .ask(JudgeRequest { system: JUDGE_SYSTEM, prompt, model: model.as_deref() })
            .await
            .map_err(JudgeError::Thrown)?;
        *cost += answer.cost_usd;
        if answer.api_error {
            let after = answer
                .media_stripped
                .as_deref()
                .map(|reason| format!(" (after the attached image was rejected: {reason})"))
                .unwrap_or_default();
            return Err(JudgeError::Thrown(format!("judge call failed: {}{after}", answer.text)));
        }
        if let Some(reason) = answer.media_stripped {
            return Err(JudgeError::MediaRejected(reason));
        }
        votes.push(ascii_word(&answer.text, "PASS") && !ascii_word(&answer.text, "FAIL"));
    }
    Ok(votes)
}

fn ascii_word(text: &str, word: &str) -> bool {
    let is_word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    let bytes = text.as_bytes();
    let len = word.len();
    (0..bytes.len().saturating_sub(len - 1)).any(|at| {
        bytes[at..at + len].eq_ignore_ascii_case(word.as_bytes())
            && (at == 0 || !is_word(bytes[at - 1]))
            && bytes.get(at + len).is_none_or(|next| !is_word(*next))
    })
}

fn majority(votes: &[bool]) -> bool {
    votes.iter().filter(|vote| **vote).count() as f64 > votes.len() as f64 / 2.0
}

fn vote_line(votes: &[bool]) -> String {
    votes.iter().map(|vote| if *vote { "PASS" } else { "FAIL" }).collect::<Vec<_>>().join(" ")
}

fn trace_digest(trace: &[Value]) -> String {
    if trace.len() <= 24 {
        return trace_lines(trace);
    }
    let mut lines: Vec<String> = trace[..12].iter().map(js_json).collect();
    lines.push(format!("[\u{2026}{} messages elided\u{2026}]", trace.len() - 24));
    lines.extend(trace[trace.len() - 12..].iter().map(js_json));
    lines.join("\n")
}

fn base64_len(data: &str) -> u64 {
    let bytes = data.as_bytes();
    let mut len = bytes.len();
    if len > 0 && bytes[len - 1] == b'=' {
        len -= 1;
    }
    if len > 0 && bytes[len - 1] == b'=' {
        len -= 1;
    }
    (len as u64 * 3) >> 2
}

fn utf16_len(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

fn utf16_head(text: &str, units: usize) -> &str {
    let mut used = 0;
    for (at, c) in text.char_indices() {
        if used + c.len_utf16() > units {
            return &text[..at];
        }
        used += c.len_utf16();
    }
    text
}

fn utf16_tail(text: &str, units: usize) -> &str {
    let mut used = 0;
    for (at, c) in text.char_indices().rev() {
        if used + c.len_utf16() > units {
            return &text[at + c.len_utf8()..];
        }
        used += c.len_utf16();
    }
    text
}

fn head_tail(text: &str, head: usize, tail: usize) -> String {
    let total = utf16_len(text);
    if total <= head + tail {
        return text.to_string();
    }
    let first = utf16_head(text, head);
    let last = utf16_tail(text, tail);
    let elided = total - utf16_len(first) - utf16_len(last);
    format!("{first}\n[\u{2026}{elided} chars elided\u{2026}]\n{last}")
}

fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}

struct JsRegExp {
    regex: fancy_regex::Regex,
    sticky: bool,
}

impl JsRegExp {
    fn new(pattern: &str, flags: &str) -> Result<Self, String> {
        let mut seen = String::new();
        for flag in flags.chars() {
            if !"dgimsuvy".contains(flag) || seen.contains(flag) {
                return Err("Invalid flags supplied to RegExp constructor.".into());
            }
            seen.push(flag);
        }
        if seen.contains('u') && seen.contains('v') {
            return Err("Invalid flags supplied to RegExp constructor.".into());
        }
        let unicode = seen.contains('u') || seen.contains('v');
        let body = translate(pattern, seen.contains('s'), unicode)?;
        let mut source = String::new();
        if seen.contains('i') {
            source.push_str("(?i)");
        }
        if seen.contains('m') {
            source.push_str("(?m)");
        }
        source.push_str(&body);
        let regex = fancy_regex::RegexBuilder::new(&source)
            .build()
            .map_err(|error| format!("Invalid regular expression: {}", js_error(&error)))?;
        Ok(JsRegExp { regex, sticky: seen.contains('y') })
    }

    fn test(&self, text: &str) -> Result<bool, String> {
        if self.sticky {
            return Ok(self.regex.find_from_pos(text, 0).map_err(|error| error.to_string())?.is_some_and(|found| found.start() == 0));
        }
        self.regex.is_match(text).map_err(|error| error.to_string())
    }

    fn count(&self, text: &str) -> Result<usize, String> {
        let mut count = 0;
        let mut at = 0;
        while at <= text.len() {
            let Some(found) = self.regex.find_from_pos(text, at).map_err(|error| error.to_string())? else { break };
            if self.sticky && found.start() != at {
                break;
            }
            count += 1;
            at = if found.end() == found.start() {
                match text[found.end()..].chars().next() {
                    Some(c) => found.end() + c.len_utf8(),
                    None => break,
                }
            } else {
                found.end()
            };
        }
        Ok(count)
    }
}

fn js_error(error: &fancy_regex::Error) -> String {
    let text = error.to_string();
    text.lines().last().unwrap_or(&text).trim().to_string()
}

const LINE_END_CLASS: &str = "[^\\n\\r\\x{2028}\\x{2029}]";

fn translate(pattern: &str, dot_all: bool, unicode: bool) -> Result<String, String> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut out = String::with_capacity(pattern.len() + 16);
    let mut at = 0;
    let mut in_class = false;
    while at < chars.len() {
        let c = chars[at];
        if c == '\\' {
            let Some(&next) = chars.get(at + 1) else {
                return Err("Invalid regular expression: \\ at end of pattern".into());
            };
            at += 2;
            match next {
                'd' => out.push_str(if in_class { "0-9" } else { "[0-9]" }),
                'D' if !in_class => out.push_str("[^0-9]"),
                'w' => out.push_str(if in_class { "A-Za-z0-9_" } else { "[A-Za-z0-9_]" }),
                'W' if !in_class => out.push_str("[^A-Za-z0-9_]"),
                'D' | 'W' | 's' | 'S' | 'n' | 'r' | 't' | 'f' | 'v' => {
                    out.push('\\');
                    out.push(next);
                }
                'b' if in_class => out.push_str("\\x{8}"),
                'b' | 'B' => {
                    out.push('\\');
                    out.push(next);
                }
                'u' => {
                    let (code, used) = unicode_escape(&chars[at..], unicode);
                    match code {
                        Some(code) => {
                            at += used;
                            let code = if (0xD800..0xDC00).contains(&code) && chars.get(at) == Some(&'\\') && chars.get(at + 1) == Some(&'u') {
                                match unicode_escape(&chars[at + 2..], false) {
                                    (Some(low), used) if (0xDC00..0xE000).contains(&low) => {
                                        at += 2 + used;
                                        0x10000 + ((code - 0xD800) << 10) + (low - 0xDC00)
                                    }
                                    _ => code,
                                }
                            } else {
                                code
                            };
                            let code = if (0xD800..0xE000).contains(&code) { 0xFFFD } else { code };
                            out.push_str(&format!("\\x{{{code:X}}}"));
                        }
                        None => out.push('u'),
                    }
                }
                'x' => {
                    let hex: String = chars[at..].iter().take(2).collect();
                    if hex.len() == 2 && hex.chars().all(|c| c.is_ascii_hexdigit()) {
                        at += 2;
                        out.push_str(&format!("\\x{{{hex}}}"));
                    } else {
                        out.push('x');
                    }
                }
                'c' => match chars.get(at) {
                    Some(letter) if letter.is_ascii_alphabetic() => {
                        at += 1;
                        out.push_str(&format!("\\x{{{:X}}}", (*letter as u32) % 32));
                    }
                    _ => out.push_str("\\\\c"),
                },
                '0' if !chars.get(at).is_some_and(char::is_ascii_digit) => out.push_str("\\x{0}"),
                '1'..='9' if !in_class => {
                    out.push('\\');
                    out.push(next);
                }
                'k' if chars.get(at) == Some(&'<') => out.push_str("\\k"),
                'p' | 'P' if unicode => {
                    out.push('\\');
                    out.push(next);
                }
                c if c.is_ascii_alphanumeric() => push_literal(&mut out, c),
                c => {
                    if c.is_ascii_punctuation() {
                        out.push('\\');
                        out.push(c);
                    } else {
                        out.push(c);
                    }
                }
            }
            continue;
        }
        if in_class {
            match c {
                ']' => in_class = false,
                '[' | '&' | '~' => out.push('\\'),
                _ => {}
            }
            out.push(c);
            at += 1;
            continue;
        }
        match c {
            // `[]` never matches; `[^]` matches any character.
            '[' if chars.get(at + 1) == Some(&']') => {
                out.push_str("(?!)");
                at += 2;
                continue;
            }
            '[' if chars.get(at + 1) == Some(&'^') && chars.get(at + 2) == Some(&']') => {
                out.push_str("[\\s\\S]");
                at += 3;
                continue;
            }
            '[' => {
                out.push('[');
                in_class = true;
                at += 1;
                if chars.get(at) == Some(&'^') {
                    out.push('^');
                    at += 1;
                }
                continue;
            }
            '.' => out.push_str(if dot_all { "[\\s\\S]" } else { LINE_END_CLASS }),
            '{' => match quantifier(&chars[at..]) {
                Some(len) if at > 0 => {
                    out.extend(&chars[at..at + len]);
                    at += len;
                    continue;
                }
                _ => out.push_str("\\{"),
            },
            '}' => out.push_str("\\}"),
            ']' => out.push_str("\\]"),
            c => out.push(c),
        }
        at += 1;
    }
    if in_class {
        return Err("Invalid regular expression: missing terminating ] for character class".into());
    }
    Ok(out)
}

fn quantifier(chars: &[char]) -> Option<usize> {
    let mut at = 1;
    let digits = |at: &mut usize| {
        let start = *at;
        while chars.get(*at).is_some_and(char::is_ascii_digit) {
            *at += 1;
        }
        *at > start
    };
    if !digits(&mut at) {
        return None;
    }
    if chars.get(at) == Some(&',') {
        at += 1;
        digits(&mut at);
    }
    (chars.get(at) == Some(&'}')).then_some(at + 1)
}

fn unicode_escape(chars: &[char], unicode: bool) -> (Option<u32>, usize) {
    if unicode && chars.first() == Some(&'{') {
        let end = chars.iter().position(|c| *c == '}');
        if let Some(end) = end {
            let hex: String = chars[1..end].iter().collect();
            if let Ok(code) = u32::from_str_radix(&hex, 16) {
                if code <= 0x10FFFF {
                    return (Some(code), end + 1);
                }
            }
        }
        return (None, 0);
    }
    let hex: String = chars.iter().take(4).collect();
    if hex.len() == 4 && hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return (u32::from_str_radix(&hex, 16).ok(), 4);
    }
    (None, 0)
}

pub(crate) struct LintInputs<'a> {
    pub allowed: &'a [String],
    pub withheld: &'a [String],
    pub disallowed: &'a [String],
    pub scaffolded: bool,
    pub artifact_publish_granted: bool,
    pub mocked_tools: &'a [String],
    pub withheld_servers: &'a [String],
}

const FILE_WRITERS: [&str; 5] = ["Write", "Edit", "NotebookEdit", "Bash", "PowerShell"];
const NEVER_OFFERED: [&str; 3] = ["Monitor", "EnterWorktree", "ExitWorktree"];
const ARTIFACT_TOOL: &str = "Artifact";
const ARTIFACT_SERVER: &str = "claude-artifacts";
const ARTIFACT_PUBLISH_TOOLS: [&str; 4] = ["publish_version", "edit_version", "publish_files", "create_from_type"];
const TOOL_FAMILIES: [(&str, &str); 3] = [
    ("ArtifactComments", ARTIFACT_TOOL),
    ("ArtifactData", ARTIFACT_TOOL),
    ("ArtifactCheck", ARTIFACT_TOOL),
];

fn mcp_server(name: &str) -> Option<&str> {
    let rest = name.strip_prefix("mcp__")?;
    match rest.find("__") {
        None => (!rest.is_empty()).then_some(rest),
        Some(0) => None,
        Some(end) => Some(&rest[..end]),
    }
}

fn rule_tool(rule: &str) -> String {
    crate::editor_permissions::parse_rule(rule).tool
}

fn checks_created_file(grader: &Grader, scaffolded: bool) -> bool {
    match &grader.kind {
        GraderKind::FileExists { exists, .. } => *exists,
        GraderKind::Regex { target: Focus::File { .. }, .. } => !scaffolded,
        GraderKind::Regex { target, match_, .. } => *target == Focus::Files && !matches!(match_, RegexMatch::NotContains | RegexMatch::Count(0)),
        GraderKind::Llm { focus: Focus::File { .. }, .. } => !scaffolded,
        _ => false,
    }
}

fn with_families(tools: &[&str]) -> HashSet<String> {
    let mut set: HashSet<String> = tools.iter().map(|tool| tool.to_string()).collect();
    for (member, parent) in TOOL_FAMILIES {
        if set.contains(parent) || set.contains(member) {
            set.insert(member.to_string());
        }
    }
    set
}

pub(crate) fn unsatisfiable_graders(case_: &Case, lint: &LintInputs<'_>) -> Vec<Advisory> {
    let mut advisories = Vec::new();
    let creators: Vec<&Grader> = case_.graders.iter().filter(|grader| checks_created_file(grader, lint.scaffolded)).collect();
    let can_create = lint.allowed.iter().any(|rule| {
        let tool = rule_tool(rule);
        !lint.mocked_tools.contains(rule)
            && !mcp_server(&tool).is_some_and(|server| lint.withheld_servers.iter().any(|withheld| withheld == server))
            && (FILE_WRITERS.contains(&tool.as_str()) || mcp_server(&tool).is_some())
    });
    if !creators.is_empty() && !lint.artifact_publish_granted && !can_create {
        let blocked: Vec<&str> = lint.disallowed.iter().map(String::as_str).filter(|tool| FILE_WRITERS.contains(tool)).collect();
        for grader in creators {
            let text = if blocked.is_empty() {
                format!("grader \"{}\" cannot pass with the granted tools: it checks a file the run creates, but no tool the run may use can create one (a plugin hook still could; a skill's own allowed-tools does not count inside a run) \u{2014} add Write (or Edit / Bash) to the case's allowed_tools and grant it with --allow-tools", grader.name)
            } else {
                format!("grader \"{}\" cannot pass: it checks a file the run creates, but no tool the run may use can create one (a plugin hook still could), and the case's disallowed_tools or --disallow-tools lists {} \u{2014} take one off that list and grant it (allowed_tools and --allow-tools), or drop the grader", grader.name, blocked.join(", "))
            };
            advisories.push(Advisory { grader: grader.name.clone(), text });
        }
    }
    let needs: Vec<(&str, Vec<&str>)> = case_
        .graders
        .iter()
        .filter_map(|grader| match &grader.kind {
            GraderKind::ToolUsed { tool, min, .. } if min.unwrap_or(1) >= 1 => Some((grader.name.as_str(), vec![tool.as_str()])),
            GraderKind::ToolOrder { before, after } => Some((grader.name.as_str(), vec![before.tool.as_str(), after.tool.as_str()])),
            _ => None,
        })
        .collect();
    if needs.is_empty() {
        return advisories;
    }
    let withheld_refs: Vec<&str> = lint.withheld.iter().map(String::as_str).collect();
    let withheld = with_families(&withheld_refs);
    let blocked_by = |tool: &str| -> Option<String> {
        if lint.disallowed.iter().any(|entry| entry == tool) {
            return Some(tool.to_string());
        }
        lint.disallowed.iter().find(|entry| with_families(&[entry.as_str()]).contains(tool)).cloned()
    };
    let artifact_family = with_families(&[ARTIFACT_TOOL]);
    let publish_tools = ARTIFACT_PUBLISH_TOOLS.iter().map(|tool| format!("mcp__{ARTIFACT_SERVER}__{tool}")).collect::<Vec<_>>().join(", ");
    for (grader, tools) in needs {
        let mut seen = HashSet::new();
        for tool in tools {
            if !seen.insert(tool) {
                continue;
            }
            if lint.artifact_publish_granted && artifact_family.contains(tool) {
                advisories.push(Advisory {
                    grader: grader.to_string(),
                    text: format!("grader \"{grader}\" cannot pass: it needs a {tool} call in the trace, but a run opted into artifact publishing is offered the {ARTIFACT_SERVER} MCP tools in its place \u{2014} name the tool the run calls ({publish_tools}), or grade the publish itself under {PUBLISH_DIR}/"),
                });
                continue;
            }
            if !withheld.contains(tool) {
                continue;
            }
            let never = NEVER_OFFERED.contains(&tool);
            if let Some(blocker) = (!never).then(|| blocked_by(tool)).flatten() {
                let why = if blocker == tool {
                    format!("{tool} is in the case's disallowed_tools or --disallow-tools")
                } else {
                    format!("{blocker} is in the case's disallowed_tools or --disallow-tools, which also withholds {tool}")
                };
                advisories.push(Advisory {
                    grader: grader.to_string(),
                    text: format!("grader \"{grader}\" cannot pass: it needs a {tool} call in the trace, but {why}, so no call can occur \u{2014} change that list (and grant the tool if it is not granted), or drop the grader"),
                });
                continue;
            }
            let fix = if never {
                format!("{tool} is never available inside an eval run, so drop the grader")
            } else if artifact_family.contains(tool) {
                format!("{tool} comes only with the artifact-publishing opt-in this run does not have (not --allow-tools) \u{2014} opt the case in, or drop the grader")
            } else {
                format!("add {tool} to the case's allowed_tools and grant it with --allow-tools {tool}")
            };
            advisories.push(Advisory {
                grader: grader.to_string(),
                text: format!("grader \"{grader}\" cannot pass with the granted tools: it needs a {tool} call in the trace, but {tool} is not granted, so the run withholds it from the model and no call (not even a refused one) can occur \u{2014} {fix}"),
            });
        }
    }
    advisories
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use super::super::case::{CaseSource, Context, Execution};
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        crate::platform::canonicalize(crate::util::test_kit::scratch(&format!("plugin-eval-graders-{name}"))).unwrap()
    }

    fn grader(name: &str, kind: GraderKind) -> Grader {
        Grader { name: name.into(), weight: 1.0, arm: None, kind }
    }

    fn case_with(graders: Vec<Grader>, dir: &Path) -> Case {
        Case {
            schema_version: "1".into(),
            name: "demo".into(),
            description: None,
            tags: Vec::new(),
            plugins: None,
            context: Context::default(),
            execution: Execution {
                prompt: "do it".into(),
                max_turns: 10,
                timeout_seconds: 300,
                model: None,
                allowed_tools: Vec::new(),
                disallowed_tools: None,
                artifact_publish: None,
                growthbook_overrides: None,
                append_system_prompt: None,
                env: Vec::new(),
            },
            runs: 3,
            graders,
            expected_outcome: None,
            case_file: dir.join("case.yaml"),
            case_dir: dir.to_path_buf(),
            case_source: CaseSource::CaseYaml,
            plugin_dirs: Vec::new(),
            plugin_dirs_under_test: Vec::new(),
            eval_dir_segments: Vec::new(),
        }
    }

    fn call(name: &str, input: Value) -> ToolCall {
        ToolCall { name: name.into(), input_text: input.to_string(), input, ..ToolCall::default() }
    }

    struct FakeJudge {
        answers: Mutex<VecDeque<JudgeAnswer>>,
        asked: Mutex<Vec<(String, JudgePrompt, Option<String>)>>,
    }

    impl FakeJudge {
        fn replying(texts: &[&str]) -> Self {
            let answers = texts.iter().map(|text| JudgeAnswer { text: text.to_string(), cost_usd: 0.01, ..JudgeAnswer::default() }).collect();
            FakeJudge { answers: Mutex::new(answers), asked: Mutex::new(Vec::new()) }
        }
    }

    impl Judge for FakeJudge {
        fn ask<'a>(&'a self, request: JudgeRequest<'a>) -> BoxFuture<'a, Result<JudgeAnswer, String>> {
            self.asked.lock().unwrap().push((request.system.to_string(), request.prompt.clone(), request.model.map(str::to_string)));
            let answer = self.answers.lock().unwrap().pop_front().unwrap_or_default();
            Box::pin(async move { Ok(answer) })
        }
    }

    fn ctx<'a>(case_: &'a Case, run: &'a RunTrace, judge: &'a dyn Judge, dir: &Path) -> GradeCtx<'a> {
        GradeCtx {
            case_,
            run,
            arm: None,
            cwd_diff: None,
            sandbox_cwd: dir.to_path_buf(),
            stub_publish_dir: None,
            judge,
            judge_model: None,
            skip_paid_graders: false,
            mock_calls_with_only: false,
            cancel: None,
        }
    }

    fn regex(name: &str, target: Focus, pattern: &str, flags: &str, match_: RegexMatch) -> Grader {
        grader(name, GraderKind::Regex { target, pattern: pattern.into(), flags: flags.into(), match_ })
    }

    #[tokio::test]
    async fn regex_graders_follow_javascript_semantics() {
        let dir = scratch("regex");
        let case_ = case_with(
            vec![
                regex("hello", Focus::LastMessage, "HELLO", "i", RegexMatch::Contains),
                regex("absent", Focus::LastMessage, "goodbye", "", RegexMatch::NotContains),
                regex("digits", Focus::LastMessage, "\\d", "", RegexMatch::Count(2)),
                regex("dot", Focus::LastMessage, "a.b", "", RegexMatch::Contains),
                regex("brace", Focus::LastMessage, "x{", "", RegexMatch::Contains),
                regex("missing", Focus::Files, "src/", "", RegexMatch::Contains),
                regex("bad", Focus::LastMessage, "(", "", RegexMatch::Contains),
            ],
            &dir,
        );
        let run = RunTrace { last_assistant_text: "Hello 1 \u{0663} 2 a\rb x{".into(), ..RunTrace::default() };
        let judge = FakeJudge::replying(&[]);
        let outcome = grade(&ctx(&case_, &run, &judge, &dir)).await;
        let got: Vec<(bool, &str)> = outcome.results.iter().map(|result| (result.passed, result.explanation.as_str())).collect();
        assert_eq!(got[0], (true, "matched HELLO"));
        assert_eq!(got[1], (true, "pattern absent as expected"));
        assert_eq!(got[2], (true, "found 2 matches (expected 2)"));
        assert_eq!(got[3], (false, "pattern not found in last_message"));
        assert_eq!(got[4], (true, "matched x{"));
        assert_eq!(got[5], (false, "pattern not found in files"));
        assert!(!got[6].0 && got[6].1.starts_with("grader threw: Invalid regular expression"), "{:?}", got[6]);
        assert_eq!(outcome.judge_cost_usd, 0.0);
    }

    #[tokio::test]
    async fn tool_graders_count_and_order_calls() {
        let dir = scratch("tools");
        let case_ = case_with(
            vec![
                grader("order", GraderKind::ToolOrder {
                    before: ToolMatch { tool: "Read".into(), input_match: None },
                    after: ToolMatch { tool: "Edit".into(), input_match: Some("main\\.rs".into()) },
                }),
                grader("reverse", GraderKind::ToolOrder {
                    before: ToolMatch { tool: "Edit".into(), input_match: None },
                    after: ToolMatch { tool: "Read".into(), input_match: None },
                }),
                grader("never", GraderKind::ToolOrder {
                    before: ToolMatch { tool: "Grep".into(), input_match: None },
                    after: ToolMatch { tool: "Read".into(), input_match: None },
                }),
                grader("edits", GraderKind::ToolUsed { tool: "Edit".into(), input_match: None, min: None, max: None }),
                grader("few", GraderKind::ToolUsed { tool: "Edit".into(), input_match: None, min: Some(0), max: Some(1) }),
            ],
            &dir,
        );
        let run = RunTrace {
            tool_calls: vec![
                call("Read", json!({"file_path": "a"})),
                call("Edit", json!({"file_path": "lib.rs"})),
                call("Edit", json!({"file_path": "main.rs"})),
            ],
            ..RunTrace::default()
        };
        let judge = FakeJudge::replying(&[]);
        let outcome = grade(&ctx(&case_, &run, &judge, &dir)).await;
        let got: Vec<(bool, &str)> = outcome.results.iter().map(|result| (result.passed, result.explanation.as_str())).collect();
        assert_eq!(got[0], (true, "Read@0 precedes Edit@2"));
        assert_eq!(got[1], (false, "Edit@1 does NOT precede Read@0"));
        assert_eq!(got[2], (false, "\"before\" tool Grep never called"));
        assert_eq!(got[3], (true, "Edit called 2x (expected 1..\u{221e})"));
        assert_eq!(got[4], (false, "Edit called 2x (expected 0..1)"));
    }

    #[tokio::test]
    async fn file_exists_globs_the_workspace_diff() {
        let dir = scratch("files");
        let case_ = case_with(
            vec![
                grader("deep", GraderKind::FileExists { path: "**/out.md".into(), exists: true }),
                grader("shallow", GraderKind::FileExists { path: "*.md".into(), exists: true }),
                grader("gone", GraderKind::FileExists { path: "tmp/?.log".into(), exists: false }),
            ],
            &dir,
        );
        let run = RunTrace::default();
        let judge = FakeJudge::replying(&[]);
        let mut grading = ctx(&case_, &run, &judge, &dir);
        grading.cwd_diff = Some("docs/out.md\n  tmp/a.log  \n".into());
        let outcome = grade(&grading).await;
        let got: Vec<(bool, &str)> = outcome.results.iter().map(|result| (result.passed, result.explanation.as_str())).collect();
        assert_eq!(got[0], (true, "**/out.md exists as expected"));
        assert_eq!(got[1], (false, "*.md missing (expected present)"));
        assert_eq!(got[2], (false, "tmp/?.log exists (expected absent)"));
    }

    #[tokio::test]
    async fn with_only_graders_are_dropped_from_the_without_arm_and_unscored_on_with() {
        let dir = scratch("arms");
        let mut only = grader("only", GraderKind::ToolUsed { tool: "Read".into(), input_match: None, min: None, max: None });
        only.arm = Some(GraderArm::WithOnly);
        let skill = grader("skill", GraderKind::ToolUsed { tool: "Skill".into(), input_match: None, min: None, max: None });
        let both = grader("both", GraderKind::ToolUsed { tool: "Read".into(), input_match: None, min: Some(0), max: None });
        let case_ = case_with(vec![only, skill, both], &dir);
        let run = RunTrace::default();
        let judge = FakeJudge::replying(&[]);
        let mut grading = ctx(&case_, &run, &judge, &dir);
        grading.arm = Some(Arm::Without);
        let without = grade(&grading).await;
        assert_eq!(without.results.iter().map(|result| result.name.as_str()).collect::<Vec<_>>(), ["both"]);
        grading.arm = Some(Arm::With);
        let with = grade(&grading).await;
        let marks: Vec<(&str, bool, bool)> = with.results.iter().map(|result| (result.name.as_str(), result.with_only, result.scored)).collect();
        assert_eq!(marks, [("only", true, false), ("skill", true, false), ("both", false, true)]);
        grading.arm = None;
        let single = grade(&grading).await;
        assert!(single.results.iter().all(|result| !result.with_only && result.scored));
    }

    #[tokio::test]
    async fn llm_grader_takes_the_majority_of_three_votes() {
        let dir = scratch("llm");
        let case_ = case_with(vec![grader("judge", GraderKind::Llm { criteria: "Is it polite?".into(), focus: Focus::Files })], &dir);
        let run = RunTrace::default();
        let judge = FakeJudge::replying(&["PASS", "fail.", "Pass - but FAIL"]);
        let mut grading = ctx(&case_, &run, &judge, &dir);
        grading.judge_model = Some("custom-model".into());
        let outcome = grade(&grading).await;
        let result = &outcome.results[0];
        assert!(!result.passed);
        assert_eq!(result.explanation, "judge votes: PASS FAIL FAIL");
        assert_eq!(result.judge_votes, Some(vec![true, false, false]));
        assert_eq!(result.evidence.as_deref(), Some("(no file changes)"));
        assert!((outcome.judge_cost_usd - 0.03).abs() < 1e-9);
        let asked = judge.asked.lock().unwrap();
        assert_eq!(asked.len(), 3);
        assert_eq!(asked[0].0, JUDGE_SYSTEM);
        assert_eq!(asked[0].2.as_deref(), Some("custom-model"));
        assert_eq!(
            asked[0].1,
            JudgePrompt::Text(
                "You are grading the output of a coding agent against a criterion.\n\nCriterion:\nIs it polite?\n\n\nAgent output (files):\n(no file changes)\n\n\nRespond with exactly one word: PASS or FAIL.".into()
            )
        );
    }

    #[tokio::test]
    async fn llm_focus_file_is_elided_and_noted_when_long() {
        let dir = scratch("focus");
        let long = format!("{}{}", "a".repeat(90_000), "b".repeat(30_000));
        std::fs::write(dir.join("report.md"), &long).unwrap();
        let case_ = case_with(
            vec![grader("judge", GraderKind::Llm { criteria: "ok?".into(), focus: Focus::File { path: "report.md".into() } })],
            &dir,
        );
        let run = RunTrace::default();
        let judge = FakeJudge::replying(&["PASS", "PASS", "FAIL"]);
        let outcome = grade(&ctx(&case_, &run, &judge, &dir)).await;
        let result = &outcome.results[0];
        assert!(result.passed);
        assert_eq!(
            result.explanation,
            "judge votes: PASS PASS FAIL \u{2014} note: long file (120000 chars); llm judges are noisy on long inputs, prefer a regex grader for large artifacts"
        );
        let evidence = result.evidence.as_deref().unwrap();
        assert!(evidence.contains("\n[\u{2026}20000 chars elided\u{2026}]\n"));
        assert_eq!(evidence.len(), 80_000 + 20_000 + "\n[\u{2026}20000 chars elided\u{2026}]\n".len());
    }

    #[tokio::test]
    async fn focus_files_refuse_hard_links_and_unpublished_artifacts() {
        let dir = scratch("links");
        std::fs::write(dir.join("one.txt"), "x").unwrap();
        std::fs::hard_link(dir.join("one.txt"), dir.join("two.txt")).unwrap();
        let case_ = case_with(
            vec![
                regex("linked", Focus::File { path: "two.txt".into() }, "x", "", RegexMatch::Contains),
                regex("published", Focus::File { path: ".eval-artifacts/page.html".into() }, "x", "", RegexMatch::Contains),
                regex("missing", Focus::File { path: "nope.txt".into() }, "x", "", RegexMatch::Contains),
            ],
            &dir,
        );
        let run = RunTrace::default();
        let judge = FakeJudge::replying(&[]);
        let outcome = grade(&ctx(&case_, &run, &judge, &dir)).await;
        let got: Vec<&str> = outcome.results.iter().map(|result| result.explanation.as_str()).collect();
        assert_eq!(got[0], "grader threw: focus file two.txt has more than one hard link, so the grader cannot tell whether it also lives outside the run directory \u{2014} not read (point the focus at a file with a single link, e.g. a copy)");
        assert_eq!(got[1], "grader threw: focus file .eval-artifacts/page.html does not exist (artifact publishing was not granted for this run, so nothing was published)");
        assert_eq!(got[2], "grader threw: case \"demo\" grader focus file \"nope.txt\": path \"nope.txt\" does not exist");
    }

    #[tokio::test]
    async fn paid_graders_skip_under_the_cost_ceiling_and_report_api_errors() {
        let dir = scratch("paid");
        let case_ = case_with(vec![grader("judge", GraderKind::Llm { criteria: "c".into(), focus: Focus::LastMessage })], &dir);
        let run = RunTrace::default();
        let judge = FakeJudge::replying(&[]);
        let mut grading = ctx(&case_, &run, &judge, &dir);
        grading.skip_paid_graders = true;
        let skipped = grade(&grading).await;
        assert!(skipped.paid_graders_skipped);
        assert_eq!(skipped.results[0].explanation, "skipped: cost ceiling");
        assert!(judge.asked.lock().unwrap().is_empty());

        let failing = FakeJudge {
            answers: Mutex::new(VecDeque::from([JudgeAnswer { text: "API Error: 529 overloaded".into(), api_error: true, ..JudgeAnswer::default() }])),
            asked: Mutex::new(Vec::new()),
        };
        let grading = ctx(&case_, &run, &failing, &dir);
        let outcome = grade(&grading).await;
        assert_eq!(outcome.results[0].explanation, "grader threw: judge call failed: API Error: 529 overloaded");
    }

    #[tokio::test]
    async fn mock_calls_need_active_stand_ins() {
        let dir = scratch("mocks");
        let case_ = case_with(vec![regex("calls", Focus::MockCalls, "\"verdict\":\"ok\"", "", RegexMatch::Count(1))], &dir);
        let judge = FakeJudge::replying(&[]);
        let idle = RunTrace::default();
        let outcome = grade(&ctx(&case_, &idle, &judge, &dir)).await;
        assert_eq!(
            outcome.results[0].explanation,
            "no mock stand-ins were active in this run (--mocks off, or no mocks/ directory applies to this case) \u{2014} a mock_calls grader has nothing to check"
        );
        let mut mocked = call("mcp__db__query", json!({"sql": "select 1"}));
        mocked.output = Some("1".into());
        mocked.is_error = Some(false);
        mocked.mock = Some(MockMark { responder: "fixed".into(), verdict: "ok".into() });
        let active = RunTrace { tool_calls: vec![mocked, call("Read", json!({}))], mock_tally: Some(json!({})), ..RunTrace::default() };
        let outcome = grade(&ctx(&case_, &active, &judge, &dir)).await;
        assert_eq!(outcome.results[0].explanation, "found 1 matches (expected 1)");
    }

    #[test]
    fn trace_digest_elides_the_middle() {
        let trace: Vec<Value> = (0..30).map(|index| json!({"n": index})).collect();
        let digest = trace_digest(&trace);
        let lines: Vec<&str> = digest.lines().collect();
        assert_eq!(lines.len(), 25);
        assert_eq!(lines[11], "{\"n\":11}");
        assert_eq!(lines[12], "[\u{2026}6 messages elided\u{2026}]");
        assert_eq!(lines[13], "{\"n\":18}");
    }

    fn lint_case(graders: Vec<Grader>) -> Case {
        case_with(graders, Path::new("/eval/case"))
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    #[test]
    fn lint_flags_file_graders_without_a_writer() {
        let case_ = lint_case(vec![grader("made", GraderKind::FileExists { path: "out.md".into(), exists: true })]);
        let allowed = strings(&["Read"]);
        let none: Vec<String> = Vec::new();
        let lint = LintInputs {
            allowed: &allowed,
            withheld: &none,
            disallowed: &none,
            scaffolded: false,
            artifact_publish_granted: false,
            mocked_tools: &none,
            withheld_servers: &none,
        };
        let advisories = unsatisfiable_graders(&case_, &lint);
        assert_eq!(advisories, vec![Advisory {
            grader: "made".into(),
            text: "grader \"made\" cannot pass with the granted tools: it checks a file the run creates, but no tool the run may use can create one (a plugin hook still could; a skill's own allowed-tools does not count inside a run) \u{2014} add Write (or Edit / Bash) to the case's allowed_tools and grant it with --allow-tools".into(),
        }]);
        let disallowed = strings(&["Write", "Read"]);
        let lint = LintInputs { disallowed: &disallowed, ..lint };
        assert_eq!(
            unsatisfiable_graders(&case_, &lint)[0].text,
            "grader \"made\" cannot pass: it checks a file the run creates, but no tool the run may use can create one (a plugin hook still could), and the case's disallowed_tools or --disallow-tools lists Write \u{2014} take one off that list and grant it (allowed_tools and --allow-tools), or drop the grader"
        );
        let writer = strings(&["Bash(npm test)"]);
        let lint = LintInputs { allowed: &writer, ..lint };
        assert!(unsatisfiable_graders(&case_, &lint).is_empty());
    }

    #[test]
    fn lint_flags_tool_graders_the_run_withholds() {
        let case_ = lint_case(vec![
            grader("granted", GraderKind::ToolUsed { tool: "Read".into(), input_match: None, min: None, max: None }),
            grader("ungranted", GraderKind::ToolUsed { tool: "WebFetch".into(), input_match: None, min: None, max: None }),
            grader("optional", GraderKind::ToolUsed { tool: "WebFetch".into(), input_match: None, min: Some(0), max: None }),
            grader("monitor", GraderKind::ToolOrder {
                before: ToolMatch { tool: "Monitor".into(), input_match: None },
                after: ToolMatch { tool: "Monitor".into(), input_match: None },
            }),
            grader("blocked", GraderKind::ToolUsed { tool: "ArtifactData".into(), input_match: None, min: None, max: None }),
        ]);
        let allowed = strings(&["Read"]);
        let withheld = strings(&["WebFetch", "Monitor", "Artifact"]);
        let disallowed = strings(&["Artifact"]);
        let none: Vec<String> = Vec::new();
        let lint = LintInputs {
            allowed: &allowed,
            withheld: &withheld,
            disallowed: &disallowed,
            scaffolded: false,
            artifact_publish_granted: false,
            mocked_tools: &none,
            withheld_servers: &none,
        };
        let advisories = unsatisfiable_graders(&case_, &lint);
        let texts: Vec<(&str, &str)> = advisories.iter().map(|advisory| (advisory.grader.as_str(), advisory.text.as_str())).collect();
        assert_eq!(texts, vec![
            ("ungranted", "grader \"ungranted\" cannot pass with the granted tools: it needs a WebFetch call in the trace, but WebFetch is not granted, so the run withholds it from the model and no call (not even a refused one) can occur \u{2014} add WebFetch to the case's allowed_tools and grant it with --allow-tools WebFetch"),
            ("monitor", "grader \"monitor\" cannot pass with the granted tools: it needs a Monitor call in the trace, but Monitor is not granted, so the run withholds it from the model and no call (not even a refused one) can occur \u{2014} Monitor is never available inside an eval run, so drop the grader"),
            ("blocked", "grader \"blocked\" cannot pass: it needs a ArtifactData call in the trace, but Artifact is in the case's disallowed_tools or --disallow-tools, which also withholds ArtifactData, so no call can occur \u{2014} change that list (and grant the tool if it is not granted), or drop the grader"),
        ]);
        let lint = LintInputs { artifact_publish_granted: true, ..lint };
        let granted = unsatisfiable_graders(&case_, &lint);
        assert_eq!(
            granted.last().unwrap().text,
            "grader \"blocked\" cannot pass: it needs a ArtifactData call in the trace, but a run opted into artifact publishing is offered the claude-artifacts MCP tools in its place \u{2014} name the tool the run calls (mcp__claude-artifacts__publish_version, mcp__claude-artifacts__edit_version, mcp__claude-artifacts__publish_files, mcp__claude-artifacts__create_from_type), or grade the publish itself under .eval-artifacts/"
        );
    }

    #[test]
    fn javascript_regex_dialect_translates() {
        let re = |pattern: &str, flags: &str| JsRegExp::new(pattern, flags).unwrap();
        assert!(re("[^]", "").test("\n").unwrap());
        assert!(!re("[]", "").test("anything").unwrap());
        assert!(re("^b", "m").test("a\nb").unwrap());
        assert!(re("a.b", "s").test("a\nb").unwrap());
        assert!(!re("a.b", "").test("a\u{2028}b").unwrap());
        assert!(re("\\u0041", "").test("A").unwrap());
        assert!(re("[a[]", "").test("[").unwrap());
        assert_eq!(re("a", "gy").count("aab").unwrap(), 2);
        assert_eq!(re("x*", "g").count("ab").unwrap(), 3);
        assert_eq!(JsRegExp::new("a", "gg").err().as_deref(), Some("Invalid flags supplied to RegExp constructor."));
    }
}
