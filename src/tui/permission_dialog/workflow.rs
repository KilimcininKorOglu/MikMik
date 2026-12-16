use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;

use super::{bold, create_preview, no, plain, push_wrapped, Amend, Body, Choice, Dialog, DialogState, Effect, Request};
use crate::agent::PermissionUpdate;
use crate::permissions::Decision;
use crate::tui::markdown::Theme;

const MAX_SCRIPT: usize = 200_000;
const MAX_ARGS: usize = 200_000;
const MAX_SHOWN: usize = 2_000;
const SCAN_WINDOW: usize = 5_000;
const PROMPT_WIDTH: usize = 100;

const TOKEN_WARNING: &str = "Dynamic workflows can use a lot of tokens quickly by running many subagents in parallel \u{2014} which counts against your usage limit. Stop a running workflow at any time with /workflows, or disable dynamic workflows in /config.";
const UNREADABLE: &str = "the workflow script could not be read from this request";
const WITHHELD: &str = "(value cannot be shown in full \u{2014} approval withheld; one-time options only)";
const ARGS_LEAD: &str = "args: ";

#[derive(Debug, Clone)]
pub(in crate::tui) struct Workflow {
    input: Value,
    original: String,
    script: String,
    forged: bool,
    name: Option<String>,
    args: Option<(String, bool)>,
    cwd: String,
    raw: bool,
    unshowable: bool,
    description: Option<String>,
    phases: Option<Vec<Phase>>,
    pub edit_requested: bool,
}

#[derive(Debug, Clone, PartialEq)]
struct Phase {
    title: String,
    detail: Option<String>,
    prompts: String,
}

pub(super) fn dialog(request: &Request) -> Dialog {
    let input = crate::workflow::permission_input(request.cwd, request.input);
    let original = input.get("script").and_then(Value::as_str).unwrap_or("").to_string();
    let forged = input.get("script").is_some_and(|script| !script.is_null() && !script.is_string());
    let by_path = input.get("scriptPath").is_some_and(|path| match path {
        Value::Null | Value::Bool(false) => false,
        Value::String(text) => !text.is_empty(),
        _ => true,
    });
    let name = input
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty() && !by_path && super::super::workflows::display_text(name) == *name)
        .map(str::to_string);
    let args = input.get("args").filter(|args| !args.is_null()).map(args_text);
    let mut workflow = Workflow {
        input,
        script: original.clone(),
        original,
        forged,
        name,
        args,
        cwd: request.cwd.display().to_string(),
        raw: false,
        unshowable: false,
        description: None,
        phases: None,
        edit_requested: false,
    };
    workflow.analyze();
    let choices = workflow.choices();
    Dialog {
        title: "Run a dynamic workflow?".to_string(),
        framed_margins: false,
        subtitle: None,
        body: Body::Workflow(Box::new(workflow)),
        reason: None,
        warning: None,
        question: Vec::new(),
        choices,
        footer: true,
        cycle_choice: None,
    }
}

fn args_text(args: &Value) -> (String, bool) {
    let text = match args {
        Value::String(text) => text.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
    };
    if text.encode_utf16().count() > MAX_ARGS {
        return (WITHHELD.to_string(), true);
    }
    (text.replace('\t', " "), false)
}

impl Workflow {
    fn analyze(&mut self) {
        let script = self.script.as_str();
        self.unshowable = script.encode_utf16().count() > MAX_SCRIPT || self.forged || script.is_empty() || unshowable_chars(script);
        let (meta, body) = if self.unshowable {
            (None, "")
        } else {
            match crate::workflow_metadata::parse_script(script) {
                Ok((meta, body)) => (Some(meta), body),
                Err(_) => (None, script),
            }
        };
        let groups = scan(body).unwrap_or_default();
        self.description = meta.as_ref().and_then(|meta| meta.get("description")).and_then(Value::as_str).map(shown);
        let declared: Vec<&Value> = meta
            .as_ref()
            .and_then(|meta| meta.get("phases"))
            .and_then(Value::as_array)
            .map(|phases| phases.iter().collect())
            .unwrap_or_default();
        self.phases = if self.unshowable {
            None
        } else if !declared.is_empty() {
            let mut phases: Vec<Phase> = declared
                .iter()
                .enumerate()
                .map(|(index, phase)| Phase {
                    title: clean(phase.get("title").and_then(Value::as_str).unwrap_or("")),
                    detail: phase.get("detail").and_then(Value::as_str).map(clean),
                    prompts: previews(groups.get(index)),
                })
                .collect();
            phases.extend(groups.iter().skip(declared.len()).map(group_phase));
            Some(phases)
        } else if !groups.is_empty() {
            Some(groups.iter().map(group_phase).collect())
        } else {
            None
        };
        self.raw = self.phases.is_none();
    }

    pub(super) fn choices(&self) -> Vec<Choice> {
        let mut choices = Vec::new();
        if !self.unshowable {
            choices.push(Choice { label: vec![plain("Yes, run it")], note: None, effect: Effect::Once, amend: Some(Amend::Accept) });
            let withheld = self.args.as_ref().is_some_and(|(_, withheld)| *withheld);
            if let Some(name) = self.name.as_ref().filter(|_| !withheld && !self.original.is_empty()) {
                choices.push(Choice {
                    label: vec![plain("Yes, and don't ask again for "), bold(name.clone()), plain(" in "), bold(shown(&self.cwd))],
                    note: None,
                    effect: Effect::Grant(vec![PermissionUpdate::AddRules {
                        behavior: Decision::Allow,
                        rules: vec![format!("Workflow({name})")],
                        persist: true,
                    }]),
                    amend: None,
                });
            }
            if self.phases.is_some() {
                let label = if self.raw { "View workflow summary" } else { "View raw script" };
                choices.push(Choice { label: vec![plain(label)], note: None, effect: Effect::Toggle, amend: None });
            }
        }
        choices.push(no());
        choices
    }

    pub(super) fn toggle(&mut self) {
        if self.phases.is_some() {
            self.raw = !self.raw;
        }
    }

    pub(super) fn edited(&mut self, text: &str) {
        let text = text.replace("\r\n", "\n");
        if text != self.script {
            self.script = text;
            self.analyze();
        }
    }

    pub(super) fn script(&self) -> &str {
        &self.script
    }

    pub(super) fn approved_input(&self) -> Option<Value> {
        if self.script == self.original {
            return None;
        }
        let mut input = self.input.clone();
        input.as_object_mut()?.insert("script".into(), Value::String(self.script.clone()));
        Some(input)
    }

    pub(super) fn lines(&self, state: &DialogState, width: usize, theme: &Theme, active: bool) -> Vec<Line<'static>> {
        let accent = Style::default().fg(theme.suggestion);
        let dim = theme.dim_style();
        let inner = width.saturating_sub(4).max(1);
        let mut title_row = vec![Span::raw(" "), Span::styled("Run a dynamic workflow?", accent.add_modifier(Modifier::BOLD))];
        state.push_position(&mut title_row, width, dim);
        let mut out = vec![
            Line::from(Span::styled("\u{2500}".repeat(width), accent)),
            Line::from(title_row),
            Line::default(),
        ];
        if let Some(description) = &self.description {
            for line in description.split('\n') {
                push_wrapped(&mut out, &[(line.to_string(), Style::default().add_modifier(Modifier::BOLD))], inner, "  ", "  ");
            }
            out.push(Line::default());
        }
        if self.unshowable {
            push_wrapped(&mut out, &[(self.unshowable_text(), dim)], inner, "  ", "  ");
            out.push(Line::default());
        } else if self.raw {
            let dashes = Line::from(vec![Span::raw("  "), Span::styled("\u{254c}".repeat(inner), Style::default().fg(theme.subtle))]);
            out.push(dashes.clone());
            for line in create_preview(&self.script, "workflow.js", inner, theme) {
                let mut spans = vec![Span::raw("  ")];
                spans.extend(line.spans);
                out.push(Line::from(spans));
            }
            out.push(dashes);
        } else if let Some(phases) = &self.phases {
            out.push(Line::from(vec![Span::raw("  "), Span::styled("Phases:", dim)]));
            for (index, phase) in phases.iter().enumerate() {
                let mut runs = vec![(format!("  {}. {}", index + 1, phase.title), Style::default())];
                if let Some(detail) = &phase.detail {
                    runs.push((format!(" \u{2014} {detail}"), dim));
                }
                push_wrapped(&mut out, &runs, inner, "  ", "  ");
                if !phase.prompts.is_empty() {
                    push_wrapped(&mut out, &[(format!("     {}", phase.prompts), dim)], inner, "  ", "  ");
                }
            }
        }
        if let Some((args, _)) = &self.args {
            out.push(Line::default());
            let mut lines = args.split('\n');
            let first = lines.next().unwrap_or("");
            push_wrapped(&mut out, &[(ARGS_LEAD.to_string(), dim.add_modifier(Modifier::BOLD)), (first.to_string(), dim)], inner, "  ", "  ");
            for line in lines {
                push_wrapped(&mut out, &[(line.to_string(), dim)], inner, "  ", "  ");
            }
        }
        out.push(Line::default());
        state.push_countdown(&mut out, inner, theme);
        push_wrapped(&mut out, &[(TOKEN_WARNING.to_string(), Style::default().fg(theme.warning))], inner, "  ", "  ");
        out.push(Line::default());
        state.push_choices(&mut out, width, "  ", theme, active);
        if !active {
            return out;
        }
        out.push(Line::from(vec![Span::raw("  "), Span::styled("ctrl+g to edit script in $EDITOR", dim)]));
        state.push_footer(&mut out, width, theme);
        out
    }

    fn unshowable_text(&self) -> String {
        if self.script.is_empty() && !self.original.is_empty() {
            "(the edited script is empty \u{2014} approval is unavailable; edit it again, deny or send feedback)".to_string()
        } else if self.forged || self.script.is_empty() {
            format!("({UNREADABLE} \u{2014} approval is unavailable; deny or send feedback)")
        } else {
            let count = self.script.encode_utf16().count();
            format!("(script of {} characters cannot be shown in full \u{2014} approval is unavailable; deny or send feedback)", thousands(count))
        }
    }
}

fn thousands(count: usize) -> String {
    let digits = count.to_string();
    let mut out = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

fn unshowable_chars(script: &str) -> bool {
    let mut chars = script.chars().peekable();
    while let Some(ch) = chars.next() {
        let bad = match ch {
            '\t' | '\n' => false,
            '\r' => chars.peek() != Some(&'\n'),
            '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => true,
            ch => ch.is_control(),
        };
        if bad {
            return true;
        }
    }
    false
}

fn shown(text: &str) -> String {
    let text = super::super::workflows::display_text_keeping_lines(text);
    if text.chars().count() > MAX_SHOWN {
        format!("{}\u{2026}", text.chars().take(MAX_SHOWN).collect::<String>())
    } else {
        text
    }
}

fn clean(text: &str) -> String {
    let marked: String = shown(text)
        .chars()
        .map(|ch| if matches!(ch, '\n' | '\r' | '\u{2028}' | '\u{2029}') { '\u{fffd}' } else { ch })
        .collect();
    marked.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn previews(group: Option<&Group>) -> String {
    let mut seen: Vec<&str> = Vec::new();
    let mut prompts = Vec::new();
    for prompt in group.map(|group| group.prompts.as_slice()).unwrap_or_default() {
        if !prompt.is_empty() && !seen.contains(&prompt.as_str()) {
            seen.push(prompt);
            prompts.push(clean(prompt));
        }
    }
    let mut text = prompts.iter().take(2).map(|prompt| quote(prompt)).collect::<Vec<_>>().join("  ");
    if prompts.len() > 2 {
        text.push_str(&format!("  +{} more", prompts.len() - 2));
    }
    text
}

fn quote(prompt: &str) -> String {
    let cut = if prompt.chars().count() > 60 { format!("{}\u{2026}", prompt.chars().take(59).collect::<String>()) } else { prompt.to_string() };
    format!("\u{b7} \"{}\"", super::super::workflows::display_text(&cut))
}

fn group_phase(group: &Group) -> Phase {
    let kind = match group.kind {
        Kind::Loop => "loop",
        Kind::Parallel => "parallel",
        Kind::Sequential => "step",
    };
    let title = match &group.annotation {
        Some(annotation) => format!("{kind} {annotation}"),
        None => kind.to_string(),
    };
    Phase { title: clean(&title), detail: None, prompts: previews(Some(group)) }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Loop,
    Parallel,
    Sequential,
}

#[derive(Debug, PartialEq)]
struct Group {
    kind: Kind,
    annotation: Option<String>,
    prompts: Vec<String>,
}

fn word(ch: Option<char>) -> bool {
    ch.is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn space(ch: Option<char>) -> bool {
    ch.is_some_and(|ch| ch.is_whitespace() || ch == '\u{feff}')
}

fn starts_with(chars: &[char], at: usize, text: &str) -> bool {
    text.chars().enumerate().all(|(offset, ch)| chars.get(at + offset) == Some(&ch))
}

fn find(chars: &[char], from: usize, target: char) -> Option<usize> {
    chars.iter().skip(from).position(|&ch| ch == target).map(|offset| from + offset)
}

fn slice(chars: &[char], from: usize, to: usize) -> String {
    chars[from.min(chars.len())..to.min(chars.len())].iter().collect()
}

fn header(chars: &[char], open: usize, stop_at_semicolon: bool) -> Option<String> {
    if chars.get(open) != Some(&'(') {
        return None;
    }
    let end = chars.len().min(open + SCAN_WINDOW);
    let mut depth = 0i64;
    for at in open..end {
        match chars[at] {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(slice(chars, open + 1, at));
                }
            }
            ';' if stop_at_semicolon && depth == 1 => return Some(slice(chars, open + 1, at)),
            _ => {}
        }
    }
    None
}

fn braceless_end(chars: &[char], from: usize, limit: usize) -> Option<usize> {
    let mut depth = 0i64;
    let mut at = from;
    while at < limit {
        match chars[at] {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => {
                if depth == 0 {
                    return Some(at);
                }
                depth -= 1;
            }
            ';' if depth == 0 => return Some(at + 1),
            '\n' if depth == 0 => {
                let mut next = at + 1;
                while next < limit && space(chars.get(next).copied()) {
                    next += 1;
                }
                if chars.get(next) != Some(&'{') {
                    return Some(at + 1);
                }
            }
            _ => {}
        }
        at += 1;
    }
    None
}

fn prompt_at(chars: &[char], from: usize) -> String {
    let mut at = from;
    while at < chars.len() && space(chars.get(at).copied()) {
        at += 1;
    }
    let quote = chars.get(at).copied();
    if !matches!(quote, Some('"' | '\'' | '`')) {
        let limit = chars.len().min(at + SCAN_WINDOW);
        let mut depth = 0i64;
        let mut end = at;
        while end < limit {
            let ch = chars[end];
            match ch {
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => {
                    if depth == 0 {
                        break;
                    }
                    depth -= 1;
                }
                ',' if depth == 0 => break,
                '"' | '\'' | '`' => {
                    end += 1;
                    while end < limit && chars[end] != ch {
                        if chars[end] == '\\' {
                            end += 1;
                        }
                        end += 1;
                    }
                }
                _ => {}
            }
            end += 1;
        }
        return super::super::option_list::truncate(slice(chars, at, end).trim(), PROMPT_WIDTH);
    }
    let quote = quote.unwrap_or('"');
    at += 1;
    let mut text = String::new();
    while at < chars.len() {
        let ch = chars[at];
        if ch == '\\' {
            if let Some(&next) = chars.get(at + 1) {
                text.push(next);
            }
            at += 2;
            continue;
        }
        if ch == quote {
            break;
        }
        if quote == '`' && ch == '$' && chars.get(at + 1) == Some(&'{') {
            text.push_str("${\u{2026}}");
            let mut depth = 1;
            at += 2;
            while at < chars.len() && depth > 0 {
                if chars[at] == '{' {
                    depth += 1;
                }
                if chars[at] == '}' {
                    depth -= 1;
                }
                at += 1;
            }
            continue;
        }
        text.push(ch);
        at += 1;
    }
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    super::super::option_list::truncate(&text, PROMPT_WIDTH)
}

fn scan(script: &str) -> Option<Vec<Group>> {
    struct Call {
        prompt: String,
        kind: Kind,
        annotation: Option<String>,
    }
    struct LoopScope {
        depth: i64,
        condition: Option<String>,
    }
    let chars: Vec<char> = script.chars().collect();
    let len = chars.len();
    let mut calls: Vec<Call> = Vec::new();
    let mut braces = 0i64;
    let mut parens = 0i64;
    let mut in_header = false;
    let mut condition: Option<String> = None;
    let mut body_end: Option<usize> = None;
    let mut loops: Vec<LoopScope> = Vec::new();
    let mut parallels: Vec<i64> = Vec::new();
    let mut at = 0;
    while at < len {
        if body_end.is_some_and(|end| at >= end) {
            in_header = false;
            condition = None;
            body_end = None;
        }
        let ch = chars[at];
        let next = chars.get(at + 1).copied();
        let before = at.checked_sub(1).and_then(|index| chars.get(index).copied());
        if ch == '/' && next == Some('/') {
            while at < len && chars[at] != '\n' {
                at += 1;
            }
        } else if ch == '/' && next == Some('*') {
            at += 2;
            while at < len && !(chars[at] == '*' && chars.get(at + 1) == Some(&'/')) {
                at += 1;
            }
            at += 1;
        } else if matches!(ch, '"' | '\'' | '`') {
            at += 1;
            while at < len && chars[at] != ch {
                if chars[at] == '\\' {
                    at += 1;
                }
                at += 1;
            }
        } else if ch == '{' {
            braces += 1;
            if in_header && parens == 0 {
                loops.push(LoopScope { depth: braces, condition: condition.take() });
                in_header = false;
                body_end = None;
            }
        } else if ch == '}' {
            if loops.last().is_some_and(|scope| scope.depth == braces) {
                loops.pop();
            }
            braces -= 1;
        } else if ch == '(' {
            parens += 1;
        } else if ch == ')' {
            if parallels.last() == Some(&parens) {
                parallels.pop();
            }
            parens -= 1;
            if in_header && parens == 0 && body_end.is_none() {
                let mut from = at + 1;
                let limit = len.min(from + SCAN_WINDOW);
                while from < limit && space(chars.get(from).copied()) {
                    from += 1;
                }
                if chars.get(from) != Some(&'{') {
                    body_end = braceless_end(&chars, from, limit);
                }
            }
        } else if ch == 'w' && starts_with(&chars, at, "while") && parens == 0 && !word(before) && !word(chars.get(at + 5).copied()) {
            match find(&chars, at, '(').filter(|open| open - at <= SCAN_WINDOW) {
                Some(open) => {
                    in_header = true;
                    body_end = None;
                    condition = header(&chars, open, false);
                }
                None => {
                    at += 1;
                    continue;
                }
            }
        } else if ch == 'f' && starts_with(&chars, at, "for") && parens == 0 && !word(before) && !word(chars.get(at + 3).copied()) {
            match find(&chars, at, '(').filter(|open| open - at <= SCAN_WINDOW) {
                Some(open) => {
                    in_header = true;
                    body_end = None;
                    condition = header(&chars, open, true);
                }
                None => {
                    at += 1;
                    continue;
                }
            }
        } else if ch == 'p' && starts_with(&chars, at, "parallel(") && !word(before) {
            parallels.push(parens + 1);
            at += 7;
        } else if ch == 'a' && starts_with(&chars, at, "agent") && !word(before) {
            let mut open = at + 5;
            while open < len && space(chars.get(open).copied()) {
                open += 1;
            }
            if chars.get(open) == Some(&'(') {
                let kind = if !parallels.is_empty() {
                    Kind::Parallel
                } else if in_header || !loops.is_empty() {
                    Kind::Loop
                } else {
                    Kind::Sequential
                };
                let scope = if in_header { condition.clone() } else { loops.last().and_then(|scope| scope.condition.clone()) };
                let annotation = match kind {
                    Kind::Loop => scope.map(|condition| condition.trim().chars().take(40).collect()),
                    Kind::Parallel => Some("\u{d7} N".to_string()),
                    Kind::Sequential => None,
                };
                calls.push(Call { prompt: prompt_at(&chars, open + 1), kind, annotation });
            }
        }
        at += 1;
    }
    if calls.is_empty() {
        return None;
    }
    let mut groups: Vec<Group> = Vec::new();
    for call in calls {
        match groups.last_mut() {
            Some(group) if group.kind == call.kind && group.annotation == call.annotation => group.prompts.push(call.prompt),
            _ => groups.push(Group { kind: call.kind, annotation: call.annotation, prompts: vec![call.prompt] }),
        }
    }
    Some(groups)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_groups_steps_loops_and_parallel_calls() {
        let script = r#"
            // agent("commented out")
            const a = await agent("Read the notes", {label: "read"});
            for (const file of files) {
              await agent(`Review ${file} carefully`);
            }
            await parallel([() => agent('one'), () => agent("two")]);
            while (open > 0) await agent("drain");
        "#;
        let groups = scan(script).unwrap();
        let shape: Vec<(Kind, Option<&str>, Vec<&str>)> =
            groups.iter().map(|group| (group.kind, group.annotation.as_deref(), group.prompts.iter().map(String::as_str).collect())).collect();
        assert_eq!(
            shape,
            [
                (Kind::Sequential, None, vec!["Read the notes"]),
                (Kind::Loop, Some("const file of files"), vec!["Review ${\u{2026}} carefully"]),
                (Kind::Parallel, Some("\u{d7} N"), vec!["one", "two"]),
                (Kind::Loop, Some("open > 0"), vec!["drain"]),
            ]
        );
        assert!(scan("const agents = 1; formatAgent(x);").is_none());
    }

    #[test]
    fn declared_phases_take_scanned_prompts_and_the_view_switches() {
        let script = "export const meta = {name: \"audit\", description: \"Audit docs\", phases: [{title: \"Collect\", detail: \"read files\"}]};\nawait agent(\"a\"); await agent(\"b\"); await agent(\"c\");\nfor (let i = 0; i < 3; i++) { await agent(\"d\") }\n";
        let mut workflow = Workflow {
            input: serde_json::json!({"script": script}),
            original: script.into(),
            script: script.into(),
            forged: false,
            name: Some("audit".into()),
            args: None,
            cwd: "/w".into(),
            raw: false,
            unshowable: false,
            description: None,
            phases: None,
            edit_requested: false,
        };
        workflow.analyze();
        assert_eq!(workflow.description.as_deref(), Some("Audit docs"));
        assert_eq!(
            workflow.phases.as_deref(),
            Some(&[
                Phase { title: "Collect".into(), detail: Some("read files".into()), prompts: "\u{b7} \"a\"  \u{b7} \"b\"  +1 more".into() },
                Phase { title: "loop let i = 0".into(), detail: None, prompts: "\u{b7} \"d\"".into() },
            ][..])
        );
        let labels: Vec<String> = workflow.choices().iter().map(|choice| choice.label.iter().map(|seg| seg.text.as_str()).collect()).collect();
        assert_eq!(labels, ["Yes, run it", "Yes, and don't ask again for audit in /w", "View raw script", "No"]);
        workflow.toggle();
        assert_eq!(workflow.choices()[2].label[0].text, "View workflow summary");
        assert!(workflow.approved_input().is_none());
        workflow.edited("");
        assert!(workflow.unshowable);
        assert_eq!(workflow.unshowable_text(), "(the edited script is empty \u{2014} approval is unavailable; edit it again, deny or send feedback)");
        let labels: Vec<String> = workflow.choices().iter().map(|choice| choice.label[0].text.clone()).collect();
        assert_eq!(labels, ["No"]);
    }
}
