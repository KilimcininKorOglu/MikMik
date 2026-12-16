use boa_engine::{js_string, Context, JsValue, Source};
use serde_json::{json, Value};

const SCRIPT: &str = include_str!("stop_report.js");

const ENTRIES: usize = 30;

#[derive(Debug, Clone)]
pub enum Phase {
    Waiting,
    Running,
    Finished(Value),
    Failed(String),
    Declined,
}

#[derive(Debug, Clone)]
pub struct Call {
    pub name: String,
    pub input: Value,
    pub phase: Phase,
    pub unknown_tool: bool,
}

pub fn stopped_by(calls: &[Call]) -> &'static str {
    if calls.iter().any(|call| matches!(call.phase, Phase::Declined)) { "refusal" } else { "user" }
}

pub fn report(by: &str, calls: &[Call]) -> Option<String> {
    let calls: Vec<Value> = calls.iter().enumerate().map(|(index, call)| entry(call, index < ENTRIES)).collect();
    let payload = json!({"by": by, "calls": calls}).to_string();
    let mut context = Context::default();
    context.runtime_limits_mut().set_recursion_limit(512);
    super::inspect_natives::install(&mut context).ok()?;
    context.eval(Source::from_bytes(super::prelude::inspect())).ok()?;
    context.eval(Source::from_bytes(SCRIPT)).ok()?;
    let function = context.global_object().get(js_string!("__stopReport"), &mut context).ok()?;
    let function = function.as_callable()?;
    let text = function.call(&JsValue::undefined(), &[JsValue::from(js_string!(payload.as_str()))], &mut context).ok()?;
    text.as_string().map(|text| text.to_std_string_lossy())
}

fn entry(call: &Call, shown: bool) -> Value {
    let mut entry = json!({"toolName": call.name, "toolInput": call.input});
    match &call.phase {
        Phase::Waiting => { entry["phase"] = json!("start"); entry["started"] = json!(call.unknown_tool); }
        Phase::Running => entry["phase"] = json!("executing"),
        Phase::Finished(result) => {
            entry["phase"] = json!("complete");
            entry["mcpContent"] = json!(call.name.starts_with("mcp__") && result.is_array());
            if shown {
                entry["result"] = pruned(result, 0);
            }
        }
        Phase::Failed(error) => { entry["phase"] = json!("error"); entry["error"] = json!(error); }
        Phase::Declined => { entry["phase"] = json!("error"); entry["declined"] = json!(true); }
    }
    entry
}

fn pruned(value: &Value, depth: usize) -> Value {
    const SHOWN: usize = 12;
    match value {
        Value::Array(items) if depth >= SHOWN => if items.is_empty() { json!([]) } else { json!([null]) },
        Value::Object(map) if depth >= SHOWN => if map.is_empty() { json!({}) } else { json!({"_": null}) },
        Value::Array(items) => Value::Array(items.iter().map(|item| pruned(item, depth + 1)).collect()),
        Value::Object(map) => Value::Object(map.iter().map(|(key, item)| (key.clone(), pruned(item, depth + 1))).collect()),
        other => other.clone(),
    }
}

pub(super) fn indented_cut(text: &str, max: usize) -> String {
    const INDENT: &str = "  ";
    let mut normal = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => { if chars.peek() == Some(&'\n') { chars.next(); } normal.push('\n'); }
            '\u{2028}' | '\u{2029}' | '\u{85}' | '\u{b}' | '\u{c}' | '\u{1c}'..='\u{1e}' => normal.push('\n'),
            other => normal.push(other),
        }
    }
    let indented = |part: &[u16]| format!("{INDENT}{}", String::from_utf16_lossy(part).replace('\n', &format!("\n{INDENT}")));
    let units: Vec<u16> = normal.encode_utf16().collect();
    let whole = indented(&units);
    if whole.encode_utf16().count() <= max {
        return whole;
    }
    let weight = |unit: u16| if unit == u16::from(b'\n') { 1 + INDENT.len() } else { 1 };
    let room = max.saturating_sub(100);
    let first_room = (room as f64 * 0.6).floor() as usize;
    let mut used = INDENT.len();
    let mut first = 0;
    while first < units.len() && used + weight(units[first]) <= first_room {
        used += weight(units[first]);
        first += 1;
    }
    if first > 0 && (0xD800..0xDC00).contains(&units[first - 1]) { first -= 1; }
    let mut used = INDENT.len();
    let mut last = units.len();
    while last > 0 && used + weight(units[last - 1]) <= room - first_room {
        used += weight(units[last - 1]);
        last -= 1;
    }
    if last < units.len() && (0xDC00..0xE000).contains(&units[last]) { last += 1; }
    let grouped = |n: usize| {
        let digits = n.to_string();
        let mut out = String::new();
        for (index, digit) in digits.chars().enumerate() {
            if index > 0 && (digits.len() - index) % 3 == 0 { out.push(','); }
            out.push(digit);
        }
        out
    };
    let left_out = units.len() - first - (units.len() - last);
    format!("{}\n{INDENT}... [the middle {} of its {} characters are not shown] ...\n{}", indented(&units[..first]), grouped(left_out), grouped(units.len()), indented(&units[last..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    const STOP: &str = "STOP what you are doing and wait for the user to tell you how to proceed.";

    fn call(name: &str, input: Value, phase: Phase) -> Call {
        Call { name: name.into(), input, phase, unknown_tool: false }
    }

    #[test]
    fn an_interrupted_script_lists_each_call_and_its_state() {
        let calls = [
            call("Read", json!({"file_path": "/w/a.txt"}), Phase::Finished(json!("one\ntwo"))),
            call("Edit", json!({"file_path": "/w/a.txt", "old_string": "x", "new_string": "y", "replace_all": true}),
                Phase::Finished(json!({"filePath": "/w/a.txt", "originalFile": "x x", "structuredPatch": [], "userModified": false}))),
            call("Bash", json!({"command": "false"}), Phase::Failed("Exit code 1".into())),
            call("Bash", json!({"command": "sleep 9"}), Phase::Running),
            call("Write", json!({"file_path": "/w/b.txt", "content": "z"}), Phase::Waiting),
        ];
        assert_eq!(stopped_by(&calls), "user");
        let text = report("user", &calls).unwrap();
        assert_eq!(text, format!(concat!(
            "The user interrupted this script, so it stopped. {}\n",
            "Tool calls the script started, in order:\n",
            "1. Read({{\"file_path\":\"/w/a.txt\"}}) finished. It returned:\n  one\n  two\n",
            "2. Edit({{\"file_path\":\"/w/a.txt\",\"old_string\":\"x\",\"new_string\":\"y\",\"replace_all\":true}}) finished. It returned:\n",
            "  {{ filePath: '/w/a.txt', userModified: false, replacements: 2 }}\n",
            "3. Bash({{\"command\":\"false\"}}) failed with this error:\n  Exit code 1\n",
            "4. Bash({{\"command\":\"sleep 9\"}}) was still running when the script stopped. The script got no result, and the call may have run in part or in full.\n",
            "5. Write({{\"file_path\":\"/w/b.txt\",\"content\":\"z\"}}) was waiting to run when the script stopped. The script got no result, and the call may still have run afterwards.\n",
            "That is every tool call the script started."), STOP));
    }

    #[test]
    fn a_refusal_names_the_declined_call() {
        let calls = [call("Bash", json!({"command": "rm -rf build", "description": "x".repeat(300)}), Phase::Declined)];
        assert_eq!(stopped_by(&calls), "refusal");
        let text = report("refusal", &calls).unwrap();
        let shown = format!("Bash({{\"command\":\"rm -rf build\",\"description\":\"{}\u{2026})", "x".repeat(159));
        assert!(text.starts_with(&format!("The user doesn't want to proceed with this tool use. {STOP} The user declined the permission prompt for {shown}, so the script stopped.\n")), "{text}");
        assert!(text.contains(&format!("\n1. {shown} did not run. The user declined it.\n")), "{text}");
        assert_eq!(report("user", &[]).unwrap(), format!("The user interrupted this script, so it stopped. {STOP}\nThe script had not started any tool calls."));
    }

    #[test]
    fn long_reports_count_the_rest_and_cut_long_results() {
        let mut calls: Vec<Call> = (0..32).map(|_| call("Glob", json!({"pattern": "*"}), Phase::Finished(json!("ok")))).collect();
        calls[0].phase = Phase::Finished(json!("a".repeat(5000)));
        calls[31].phase = Phase::Failed("boom".into());
        let text = report("user", &calls).unwrap();
        assert!(text.contains("\n2. Glob({\"pattern\":\"*\"}) finished. It returned:\n  ok\n"), "{text}");
        assert!(text.contains("  ... [the middle 3,104 of its 5,000 characters are not shown] ...\n"), "{text}");
        assert!(text.ends_with("\n2 more tool calls are not listed: 1 finished (Glob \u{d7}1), 1 failed (Glob \u{d7}1).\nThat is every tool call the script started."), "{text}");
    }

    #[test]
    fn indented_cut_matches_the_script_port() {
        assert_eq!(indented_cut("a\rb\u{2028}c", 2000), "  a\n  b\n  c");
        let text = format!("Exit code 1\r\n{}\n{}\ntail", "x".repeat(1500), "\u{1F600}".repeat(300));
        assert_eq!(
            indented_cut(&text, 2000),
            format!("  Exit code 1\n  {}\n  ... [the middle 228 of its 2,118 characters are not shown] ...\n  {}\n  {}\n  tail", "x".repeat(1124), "x".repeat(148), "\u{1F600}".repeat(300)),
        );
    }
}
