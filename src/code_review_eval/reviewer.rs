use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use super::checkout::Checkout;
use super::child::{ChildOutput, ChildRequest, Next, ReviewFailure, AGENT, BASH, GLOB, GREP, READ};
use super::format::{dedupe, js_number, regex_escape};
use super::schema::{reviewer_findings, Config, Finding, LineValue, Rules};
use super::signal::Signal;

pub(crate) const NAME: &str = "code-review";
const REVIEW_TIMEOUT_MS: u64 = 2_700_000;
const AGENTS_FAILED: &str = "Some of the review's agents failed, and it found nothing.";
const SECTION: &str = "## REVIEW.md";
const FOLLOWED: &str = "Followed REVIEW.md from the default branch at";
const NOT_FOLLOWED: &str = "REVIEW.md wasn't followed";

pub(crate) struct ReviewRequest<'a> {
    pub(crate) checkout: &'a Checkout,
    pub(crate) config: &'a Config,
    pub(crate) model: &'a str,
    pub(crate) attempt: usize,
    pub(crate) signal: Signal,
}

#[derive(Clone, Debug)]
pub(crate) struct Reviewed {
    pub(crate) findings: Vec<Finding>,
    pub(crate) rules: Option<Rules>,
    pub(crate) notes: Vec<String>,
    pub(crate) model: String,
    pub(crate) cost_usd: Option<f64>,
    pub(crate) unpriced_usage: bool,
}

fn parse_int(text: &str) -> Option<f64> {
    let rest = text.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    let (negative, digits) = match rest.as_bytes().first() {
        Some(b'-') => (true, &rest[1..]),
        Some(b'+') => (false, &rest[1..]),
        _ => (false, rest),
    };
    let end = digits.find(|c: char| !c.is_ascii_digit()).unwrap_or(digits.len());
    if end == 0 {
        return None;
    }
    let value: f64 = digits[..end].parse().ok()?;
    Some(if negative { -value } else { value })
}

fn findings_of(text: &str) -> Option<Vec<Finding>> {
    static FENCE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?mi)^```(?:json)?[ \t]*\r?\n([\s\S]*?)^```[ \t]*$").expect("fence"));
    static LIST_LINE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^\[").expect("list line"));
    let blocks: Vec<&str> = FENCE
        .captures_iter(text)
        .map(|c| c.get(1).map_or("", |m| m.as_str()))
        .filter(|block| block.trim_start().starts_with('['))
        .collect();
    if blocks.len() > 1 {
        return None;
    }
    let candidate = match blocks.first() {
        Some(block) => *block,
        None => {
            let start = LIST_LINE.find(text)?.start();
            let end = text.rfind(']').map_or(0, |at| at + 1);
            text.get(start..end.max(start))?
        }
    };
    let value: Value = serde_json::from_str(candidate).ok()?;
    let raw = reviewer_findings(&value)?;
    Some(
        raw.into_iter()
            .map(|finding| {
                let line = match &finding.line {
                    Some(LineValue::Number(n)) => parse_int(&js_number(*n)),
                    Some(LineValue::Text(text)) => parse_int(text),
                    None => None,
                };
                Finding {
                    file: finding.file,
                    line: line.filter(|n| *n > 0.0),
                    summary: finding.summary,
                    failure_scenario: finding.failure_scenario.unwrap_or_default(),
                    severity: finding.severity.unwrap_or_else(|| "important".into()),
                    fresh: true,
                }
            })
            .collect(),
    )
}

struct NotLoaded {
    why: String,
    next: Next,
}

fn review_md_loaded(prompt: &str, calls: &[super::child::ToolCall], commit: &str) -> Result<(), NotLoaded> {
    static FOLDER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^git show [^: ]+:[^ ]*/").expect("folder"));
    static TOP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^[^:]+:review\.md(?: \||$)").expect("top"));
    let shows: Vec<&str> = prompt.split('\n').filter(|line| line.starts_with(&format!("git show {commit}:"))).collect();
    if shows.iter().any(|line| FOLDER.is_match(line)) {
        return Err(NotLoaded { why: "/code-review's prompt has it follow a folder's REVIEW.md, and a run tests only the top one".into(), next: Next::StopRun });
    }
    if !shows.iter().any(|line| TOP.is_match(line)) {
        let said = Regex::new(&format!("\"{}: ([^\\n]*)\\.\"", regex_escape(NOT_FOLLOWED)))
            .ok()
            .and_then(|pattern| pattern.captures(prompt).and_then(|c| c.get(1)).map(|m| m.as_str().to_string()));
        let why = match said {
            Some(said) => format!("/code-review said: {said}"),
            None if prompt.contains(SECTION) => "/code-review's prompt names another commit's REVIEW.md".into(),
            None => "/code-review's prompt has no REVIEW.md section. This build may not support REVIEW.md, its support may be switched off, or it found none in the clone".into(),
        };
        return Err(NotLoaded { why, next: Next::StopRun });
    }
    for show in shows {
        let ran: Vec<&super::child::ToolCall> = calls
            .iter()
            .filter(|call| call.input.as_ref().and_then(|input| input.get("command")).and_then(Value::as_str).is_some_and(|command| command.trim() == show))
            .collect();
        if !ran.iter().any(|call| !call.failed && !call.denied) {
            let why = if ran.is_empty() {
                format!("the reviewer never ran \"{show}\"")
            } else if ran.iter().any(|call| call.denied) {
                format!("a permission check refused \"{show}\"")
            } else {
                format!("\"{show}\" failed")
            };
            return Err(NotLoaded { why, next: Next::Retry });
        }
    }
    Ok(())
}

fn in_clone(file: String, checkout: &Checkout) -> String {
    let path = Path::new(&file);
    if crate::platform::is_absolute(&file) {
        if let Some(rel) = super::place::repo_relative(&checkout.dir, path).filter(|rel| !rel.is_empty()) {
            return rel;
        }
    }
    file
}

pub(crate) fn review(request: &ReviewRequest<'_>, run: &mut dyn FnMut(ChildRequest) -> Result<ChildOutput, ReviewFailure>) -> Result<Reviewed, ReviewFailure> {
    let level = request.config.level.clone();
    let out = run(ChildRequest {
        cwd: request.checkout.dir.clone(),
        prompt: format!("/code-review {level} --max-findings {}", request.config.max_findings.text()),
        model: request.model.to_string(),
        effort: level,
        tools: vec![BASH, READ, GREP, GLOB, AGENT],
        project_settings: true,
        json_schema: None,
        timeout_ms: REVIEW_TIMEOUT_MS,
        signal: request.signal.clone(),
    })?;
    let cost = out.cost_usd;
    let fail = |message: String, next: Next| ReviewFailure::new(message, cost, next);
    if !out.commands.iter().any(|command| command == "code-review") {
        return Err(fail("This build of Claude Code has no /code-review command.".into(), Next::StopRun));
    }
    if out.command.as_deref() == Some("custom") {
        return Err(fail(
            "A custom /code-review, such as one in the managed settings folder, replaced Claude Code's own, so the eval can't read its findings. Rename or remove it, or ask your admin to, then run the eval again.".into(),
            Next::StopRun,
        ));
    }
    let prompt = match (&out.command, &out.fork_prompt) {
        (Some(command), Some(prompt)) if command == "code_review" => prompt.clone(),
        (command, prompt) => {
            let reported = match command {
                None => "Claude Code didn't report a command".to_string(),
                Some(command) => format!("Claude Code reported the command {command}"),
            };
            let context = if prompt.is_none() { "that context didn't start" } else { "that context started" };
            return Err(fail(
                format!("/code-review didn't run as Claude Code's own review in a separate context, so its findings can't be read. {reported}, and {context}."),
                Next::Retry,
            ));
        }
    };
    if out.fork_status.as_deref() != Some("completed") {
        return Err(fail("The review ended before its final reply.".into(), Next::Retry));
    }
    let reply = out.fork_text.clone().unwrap_or_default();
    let Some(findings) = findings_of(&reply) else {
        return Err(fail("The review ended without a list of findings.".into(), Next::Retry));
    };
    if request.checkout.review_md_committed {
        if let Err(not) = review_md_loaded(&prompt, &out.tool_calls, &request.checkout.rules_commit) {
            let next = if not.next == Next::Retry && request.attempt > 1 { Next::GiveUp } else { not.next };
            return Err(fail(format!("The review did not load REVIEW.md: {}.", not.why), next));
        }
    }
    let Some(model) = out.models.first().cloned() else {
        return Err(fail("The output does not say which model reviewed.".into(), Next::Retry));
    };
    static DIFF: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^diff --git ").expect("diff"));
    if !out.tool_calls.iter().any(|call| !call.failed && DIFF.is_match(&call.output)) {
        return Err(fail("The reviewer never saw the diff.".into(), Next::Retry));
    }
    if out.failed_subagents > 0.0 && findings.is_empty() {
        return Err(fail(AGENTS_FAILED.into(), Next::Retry));
    }
    let rules = request.checkout.review_md_committed.then(|| {
        static READ_FILE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^git show [0-9A-Za-z_]+:(\S+)").expect("read"));
        let warning = Regex::new(&format!("\"{} [0-9A-Za-z_]+\\. ?(.*?)\"", regex_escape(FOLLOWED)))
            .ok()
            .and_then(|pattern| pattern.captures(&prompt).and_then(|c| c.get(1)).map(|m| m.as_str().to_string()))
            .unwrap_or_default();
        Rules { read: dedupe(READ_FILE.captures_iter(&prompt).filter_map(|c| c.get(1).map(|m| m.as_str().to_string()))), warning }
    });
    let mut notes: Vec<String> = reply.split('\n').filter(|line| line.starts_with(NOT_FOLLOWED)).map(str::to_string).collect();
    if out.failed_subagents > 0.0 {
        notes.push(format!("{} of the review's agents failed.", js_number(out.failed_subagents)));
    }
    Ok(Reviewed {
        findings: findings.into_iter().map(|finding| Finding { file: in_clone(finding.file.clone(), request.checkout), ..finding }).collect(),
        rules,
        notes,
        model,
        cost_usd: cost,
        unpriced_usage: out.unpriced_usage,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::code_review_eval::child::ToolCall;
    use crate::code_review_eval::schema::read_config;

    fn checkout(committed: bool) -> Checkout {
        Checkout {
            dir: "/tmp/src-1/repo".into(),
            base: "a".repeat(40),
            head: "b".repeat(40),
            rules_commit: "c0ffee".into(),
            review_md_committed: committed,
            root: "/tmp/src-1".into(),
        }
    }

    fn output(reply: &str, prompt: &str, calls: Vec<ToolCall>) -> ChildOutput {
        ChildOutput {
            commands: vec!["code-review".into()],
            command: Some("code_review".into()),
            fork_prompt: Some(prompt.into()),
            fork_text: Some(reply.into()),
            fork_status: Some("completed".into()),
            tool_calls: calls,
            models: vec!["claude-opus-5-5".into()],
            cost_usd: Some(1.5),
            ..ChildOutput::default()
        }
    }

    fn call(command: &str, output: &str, failed: bool) -> ToolCall {
        ToolCall { input: Some(serde_json::json!({"command": command})), failed, denied: false, output: output.into() }
    }

    fn reviewing(out: ChildOutput, committed: bool, attempt: usize) -> Result<Reviewed, ReviewFailure> {
        let config = read_config("version: 1\n").expect("config");
        let checkout = checkout(committed);
        let request = ReviewRequest { checkout: &checkout, config: &config, model: "claude-opus-5-5", attempt, signal: Signal::never() };
        let mut asked = Vec::new();
        let result = review(&request, &mut |child| {
            asked.push(child.prompt.clone());
            Ok(out.clone())
        });
        assert_eq!(asked, ["/code-review high --max-findings default"]);
        result
    }

    #[test]
    fn findings_come_from_the_one_json_block_with_lines_read_as_parse_int_reads_them() {
        let reply = "Done.\n```json\n[{\"file\":\"/tmp/src-1/repo/a.rs\",\"line\":\"12abc\",\"summary\":\"s\",\"severity\":\"Pre-existing\"},{\"file\":\"b.rs\",\"line\":0,\"summary\":\"t\"}]\n```\n";
        let diff = call("git diff", "diff --git a/a.rs b/a.rs\n", false);
        let reviewed = reviewing(output(reply, "", vec![diff]), false, 1).expect("reviewed");
        assert_eq!(reviewed.findings.len(), 2);
        assert_eq!((reviewed.findings[0].file.as_str(), reviewed.findings[0].line, reviewed.findings[0].severity.as_str()), ("a.rs", Some(12.0), "pre_existing"));
        assert_eq!((reviewed.findings[1].line, reviewed.findings[1].severity.as_str()), (None, "important"));
        assert!(reviewed.rules.is_none());
        assert_eq!(findings_of("```json\n[]\n```\n```\n[1]\n```\n").map(|f| f.len()), None);
        assert_eq!(findings_of("no list here").map(|f| f.len()), None);
    }

    #[test]
    fn a_committed_review_md_must_be_named_and_read() {
        let diff = call("git diff", "diff --git a/x b/x\n", false);
        let prompt = "## REVIEW.md\ngit show c0ffee:REVIEW.md\n\"Followed REVIEW.md from the default branch at c0ffee. Mind the tests.\"";
        let unread = reviewing(output("[]", prompt, vec![diff.clone()]), true, 1).expect_err("unread");
        assert_eq!(unread.message, "The review did not load REVIEW.md: the reviewer never ran \"git show c0ffee:REVIEW.md\".");
        assert_eq!(unread.next, Next::Retry);
        assert_eq!(reviewing(output("[]", prompt, vec![diff.clone()]), true, 2).expect_err("again").next, Next::GiveUp);
        let read = reviewing(output("[]", prompt, vec![diff.clone(), call("git show c0ffee:REVIEW.md", "rules", false)]), true, 1).expect("read");
        assert_eq!(read.rules, Some(Rules { read: vec!["REVIEW.md".into()], warning: "Mind the tests.".into() }));
        let folder = reviewing(output("[]", "git show c0ffee:src/REVIEW.md", vec![diff.clone()]), true, 1).expect_err("folder");
        assert_eq!(folder.next, Next::StopRun);
        let none = reviewing(output("[]", "\"REVIEW.md wasn't followed: it is empty.\"", vec![diff]), true, 1).expect_err("none");
        assert_eq!(none.message, "The review did not load REVIEW.md: /code-review said: it is empty.");
    }

    #[test]
    fn a_review_that_did_not_run_as_itself_is_refused() {
        let mut custom = output("[]", "", Vec::new());
        custom.command = Some("custom".into());
        assert_eq!(reviewing(custom, false, 1).expect_err("custom").next, Next::StopRun);
        let mut inline = output("[]", "", Vec::new());
        inline.fork_prompt = None;
        assert_eq!(
            reviewing(inline, false, 1).expect_err("inline").message,
            "/code-review didn't run as Claude Code's own review in a separate context, so its findings can't be read. Claude Code reported the command code_review, and that context didn't start."
        );
        assert_eq!(reviewing(output("[]", "", Vec::new()), false, 1).expect_err("no diff").message, "The reviewer never saw the diff.");
    }
}
