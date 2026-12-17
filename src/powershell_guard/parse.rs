use base64::Engine as _;
use serde_json::Value;
use std::collections::HashMap;
use std::io::{Read as _, Write as _};
use std::path::Path;
use std::process::Stdio;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use super::script::{ALIAS_SHADOW, LOAD_GUARD, PARSE_SCRIPT, PREFIX};
use crate::bash_ast::jsre::{checked, re};

pub(crate) const MODULE_LOAD_WHILE_PARSING: &str = "ModuleLoadWhileParsing";

const LIBRARY_PATH_MESSAGE: &str = "This command has text like [name, path]. PowerShell reads that as a type and the library file that holds it, and loads the file while it reads the command. Claude Code stopped before that, so it could not fully check your permission rules.";

const GUARDED_MESSAGE: &str = "Claude Code couldn't fully check this command against your permission rules. Security software or a slow start can cause this for text that PowerShell may read as a type, such as [#12], [name, path], or the word class, enum, or configuration. Quoted text counts, and the same command gets the same answer again. Write #12 in place of [#12], for example, or run the part with such a word by itself.";

const LOADS_CODE_MESSAGE: &str = "PowerShell can load code while reading `using module`, `using assembly`, `#requires` or `Import-DscResource`, so Claude Code did not let it read this command and could not fully check your permission rules. The words may be harmless, such as text in a string.";

const MAX_BYTES: usize = 32767;

const LIBRARY_PATH_EXIT: i32 = 77;

const UNCACHED: &[&str] = &["PwshSpawnError", "PwshError", "PwshTimeout", "EmptyOutput", "InvalidJson", "InputMismatch", "EncodeError", "UnexpectedError"];

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ParseError {
    pub message: String,
    pub error_id: String,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Redirection {
    pub operator: &'static str,
    pub target: String,
    pub is_merging: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Child {
    pub kind: &'static str,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub(crate) struct Element {
    pub name: String,
    pub name_type: &'static str,
    pub element_type: &'static str,
    pub args: Vec<String>,
    pub text: String,
    pub element_types: Option<Vec<&'static str>>,
    pub children: Option<Vec<Option<Vec<Child>>>>,
    pub has_bare_wildcard: bool,
    pub dash_folded: bool,
    pub typed_text: Option<String>,
    pub typed_args: Option<Vec<String>>,
    pub redirections: Option<Vec<Redirection>>,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub(crate) struct SecurityPatterns {
    pub has_member_invocations: bool,
    pub has_sub_expressions: bool,
    pub has_expandable_strings: bool,
    pub has_script_blocks: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Statement {
    pub statement_type: &'static str,
    pub commands: Vec<Element>,
    pub redirections: Vec<Redirection>,
    pub text: String,
    pub nested_commands: Option<Vec<Element>>,
    pub security_patterns: Option<SecurityPatterns>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Variable {
    pub path: String,
    pub is_splatted: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct AliasShadow {
    pub name: String,
    pub target: String,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Parsed {
    pub valid: bool,
    pub errors: Vec<ParseError>,
    pub statements: Vec<Statement>,
    pub variables: Vec<Variable>,
    pub has_stop_parsing: bool,
    pub original_command: String,
    pub type_literals: Vec<String>,
    pub has_using_statements: bool,
    pub has_script_requirements: bool,
    pub has_background_job: bool,
    pub alias_shadows: Vec<AliasShadow>,
}

impl Parsed {
    pub(crate) fn failed(command: &str, message: &str, error_id: &str) -> Parsed {
        Parsed {
            valid: false,
            errors: vec![ParseError { message: message.to_string(), error_id: error_id.to_string() }],
            statements: vec![],
            variables: vec![],
            has_stop_parsing: false,
            original_command: command.to_string(),
            type_literals: vec![],
            has_using_statements: false,
            has_script_requirements: false,
            has_background_job: false,
            alias_shadows: vec![],
        }
    }

    pub(crate) fn first_error_id(&self) -> &str {
        self.errors.first().map(|e| e.error_id.as_str()).unwrap_or("")
    }
}

pub(crate) fn ybe(e: &str) -> String {
    e.replace(['\u{2013}', '\u{2014}', '\u{2015}'], "-")
}

fn yn(v: Option<&Value>) -> Vec<&Value> {
    match v {
        None | Some(Value::Null) => vec![],
        Some(Value::Array(items)) => items.iter().collect(),
        Some(other) => vec![other],
    }
}

fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn flag(v: &Value, key: &str) -> bool {
    v.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn statement_type(e: &str) -> &'static str {
    match e {
        "PipelineAst" => "PipelineAst",
        "PipelineChainAst" => "PipelineChainAst",
        "AssignmentStatementAst" => "AssignmentStatementAst",
        "IfStatementAst" => "IfStatementAst",
        "ForStatementAst" => "ForStatementAst",
        "ForEachStatementAst" => "ForEachStatementAst",
        "WhileStatementAst" => "WhileStatementAst",
        "DoWhileStatementAst" => "DoWhileStatementAst",
        "DoUntilStatementAst" => "DoUntilStatementAst",
        "SwitchStatementAst" => "SwitchStatementAst",
        "TryStatementAst" => "TryStatementAst",
        "TrapStatementAst" => "TrapStatementAst",
        "FunctionDefinitionAst" => "FunctionDefinitionAst",
        "DataStatementAst" => "DataStatementAst",
        _ => "UnknownStatementAst",
    }
}

fn element_kind(e: &str, expression: Option<&str>) -> &'static str {
    match e {
        "ScriptBlockExpressionAst" => "ScriptBlock",
        "SubExpressionAst" | "ArrayExpressionAst" | "ParenExpressionAst" => "SubExpression",
        "ExpandableStringExpressionAst" => "ExpandableString",
        "InvokeMemberExpressionAst" | "MemberExpressionAst" => "MemberInvocation",
        "VariableExpressionAst" => "Variable",
        "StringConstantExpressionAst" | "ConstantExpressionAst" => "StringConstant",
        "CommandParameterAst" => "Parameter",
        "CommandExpressionAst" => match expression {
            Some(inner) => element_kind(inner, None),
            None => "Other",
        },
        _ => "Other",
    }
}

pub(crate) fn name_type(e: &str) -> &'static str {
    if re(r"^[A-Za-z]+-[A-Za-z][A-Za-z0-9_]*$", "").is_match(e) {
        "cmdlet"
    } else if e.contains(['.', '\\', '/']) {
        "application"
    } else {
        "unknown"
    }
}

fn strip_one_quote(e: &str) -> String {
    let mut out = e;
    if out.starts_with(['\'', '"']) {
        out = &out[1..];
    }
    if out.ends_with(['\'', '"']) {
        out = &out[..out.len() - 1];
    }
    out.to_string()
}

fn redirection(e: &Value) -> Redirection {
    if s(e, "type") == "MergingRedirectionAst" {
        return Redirection { operator: "2>&1", target: String::new(), is_merging: true };
    }
    let append = flag(e, "append");
    let stream = e.get("fromStream").and_then(Value::as_str).unwrap_or("Output");
    let operator = match (append, stream) {
        (true, "Error") => "2>>",
        (true, "All") => "*>>",
        (true, _) => ">>",
        (false, "Error") => "2>",
        (false, "All") => "*>",
        (false, _) => ">",
    };
    Redirection { operator, target: s(e, "locationText").to_string(), is_merging: false }
}

fn is_string_element(kind: &str) -> bool {
    kind == "StringConstantExpressionAst" || kind == "ExpandableStringExpressionAst"
}

fn command(e: &Value) -> Element {
    let elements = yn(e.get("commandElements"));
    let mut out = Element { element_type: "CommandAst", name_type: "unknown", ..Element::default() };
    let mut types: Vec<&'static str> = Vec::new();
    let mut typed: Vec<String> = Vec::new();
    let mut children: Vec<Option<Vec<Child>>> = Vec::new();
    let (mut has_children, mut bare) = (false, false);
    if let Some(first) = elements.first() {
        let kind = s(first, "type");
        let raw = match first.get("value").and_then(Value::as_str) {
            Some(value) if is_string_element(kind) => value,
            _ => s(first, "text"),
        };
        let name = strip_one_quote(raw);
        out.name_type = if name.chars().any(|c| ('\u{80}'..='\u{ffff}').contains(&c)) { "application" } else { name_type(&name) };
        out.name = ybe(super::rules::eci(&name));
        types.push(element_kind(kind, first.get("expressionType").and_then(Value::as_str)));
        for element in &elements[1..] {
            let kind = s(element, "type");
            let stringy = is_string_element(kind);
            let text = s(element, "text");
            let value = match element.get("value").and_then(Value::as_str) {
                Some(value) if stringy => value,
                _ => text,
            };
            typed.push(value.to_string());
            bare = bare
                || if stringy {
                    value.contains(['*', '?', '[', ']']) && (!value.contains(' ') || value.contains('"')) && !re(r#"^@?['"\u2018-\u201e]"#, "").is_match(text)
                } else {
                    text.contains(['*', '?', '[', ']', '`'])
                };
            out.args.push(ybe(value));
            types.push(element_kind(kind, element.get("expressionType").and_then(Value::as_str)));
            let kids = yn(element.get("children"));
            if kids.is_empty() {
                children.push(None);
            } else {
                has_children = true;
                children.push(Some(kids.iter().map(|k| Child { kind: element_kind(s(k, "type"), None), text: ybe(s(k, "text")) }).collect()));
            }
        }
    }
    let text = s(e, "text");
    out.text = ybe(text);
    out.element_types = Some(types);
    if has_children {
        out.children = Some(children);
    }
    out.has_bare_wildcard = bare;
    if out.text != text {
        out.dash_folded = true;
        out.typed_text = Some(text.to_string());
    }
    if typed.iter().zip(&out.args).any(|(a, b)| a != b) {
        out.typed_args = Some(typed);
    }
    let redirections = yn(e.get("redirections"));
    if !redirections.is_empty() {
        out.redirections = Some(redirections.into_iter().map(redirection).collect());
    }
    out
}

fn expression(e: &Value) -> Element {
    let text = s(e, "text");
    let shown = ybe(text);
    Element {
        name: shown.clone(),
        name_type: "unknown",
        element_type: if s(e, "type") == "ParenExpressionAst" { "ParenExpressionAst" } else { "CommandExpressionAst" },
        text: shown.clone(),
        element_types: Some(vec![element_kind(s(e, "type"), e.get("expressionType").and_then(Value::as_str))]),
        typed_text: (shown != text).then(|| text.to_string()),
        ..Element::default()
    }
}

fn statement(e: &Value) -> Statement {
    let mut commands = Vec::new();
    let mut redirections: Vec<Redirection> = Vec::new();
    if e.get("elements").is_some_and(|v| !v.is_null()) {
        for element in yn(e.get("elements")) {
            commands.push(if s(element, "type") == "CommandAst" { command(element) } else { expression(element) });
            redirections.extend(yn(element.get("redirections")).into_iter().map(redirection));
        }
        let mut seen: Vec<(&'static str, String)> = redirections.iter().map(|r| (r.operator, r.target.clone())).collect();
        for r in yn(e.get("redirections")) {
            let r = redirection(r);
            if !seen.contains(&(r.operator, r.target.clone())) {
                seen.push((r.operator, r.target.clone()));
                redirections.push(r);
            }
        }
    } else {
        let text = ybe(s(e, "text"));
        commands.push(Element { name: text.clone(), name_type: "unknown", element_type: "CommandExpressionAst", text, ..Element::default() });
        redirections.extend(yn(e.get("redirections")).into_iter().map(redirection));
    }
    let nested = yn(e.get("nestedCommands"));
    let security_patterns = e.get("securityPatterns").filter(|v| v.is_object()).map(|p| SecurityPatterns {
        has_member_invocations: flag(p, "hasMemberInvocations"),
        has_sub_expressions: flag(p, "hasSubExpressions"),
        has_expandable_strings: flag(p, "hasExpandableStrings"),
        has_script_blocks: flag(p, "hasScriptBlocks"),
    });
    Statement {
        statement_type: statement_type(s(e, "type")),
        commands,
        redirections,
        text: ybe(s(e, "text")),
        nested_commands: (!nested.is_empty()).then(|| nested.into_iter().map(command).collect()),
        security_patterns,
    }
}

pub(crate) fn shape(raw: &Value) -> Parsed {
    let stop_value = raw.get("hasStopParsingValue").and_then(Value::as_bool);
    Parsed {
        valid: flag(raw, "valid"),
        errors: yn(raw.get("errors")).into_iter().map(|e| ParseError { message: s(e, "message").to_string(), error_id: s(e, "errorId").to_string() }).collect(),
        statements: yn(raw.get("statements")).into_iter().map(statement).collect(),
        variables: yn(raw.get("variables")).into_iter().map(|v| Variable { path: s(v, "path").to_string(), is_splatted: flag(v, "isSplatted") }).collect(),
        has_stop_parsing: flag(raw, "hasStopParsing") || (stop_value != Some(false) && crate::config::growthbook_safe_gate("tengu_tawny_thimble", true)),
        original_command: s(raw, "originalCommand").to_string(),
        type_literals: yn(raw.get("typeLiterals")).into_iter().filter_map(Value::as_str).map(str::to_string).collect(),
        has_using_statements: flag(raw, "hasUsingStatements"),
        has_script_requirements: flag(raw, "hasScriptRequirements"),
        has_background_job: flag(raw, "hasBackgroundJob"),
        alias_shadows: yn(raw.get("aliasShadows")).into_iter().map(|a| AliasShadow { name: s(a, "name").to_string(), target: s(a, "target").to_string() }).collect(),
    }
}

fn marked(e: &str) -> String {
    re(r#"``|`(?:[\r\n]+[\s\u0085\u180e]*)?|['"\u2018-\u201f\0-\x04]"#, "").replace_with(&e.to_uppercase(), |c| {
        if re(r"^`[\r\n]", "").is_match(&c[0]) { "\u{1}".to_string() } else { "\0".to_string() }
    })
}

const SPACED: &str = "[\0\u{1}]*";

fn spaced(word: &str) -> String {
    word.chars().map(|c| c.to_string()).collect::<Vec<_>>().join(SPACED)
}

pub(crate) fn may_load_code(e: &str) -> bool {
    checked(|| may_load_code_inner(e)).unwrap_or(true)
}

fn may_load_code_inner(e: &str) -> bool {
    let o = marked(e);
    let import = format!("{}[{}\\-\\u2013-\\u2015]+{}(?![A-Z0-9_])", spaced("IMPORT"), "\0\u{1}", spaced("DSCRESOURCE"));
    if re(&import, "").is_match(&o) || o.contains("#REQUIRES") {
        return true;
    }
    let module = format!("(?<![A-Z0-9_-])(?:{}|{})(?![A-Z0-9_])", spaced("MODULE"), spaced("ASSEMBLY"));
    if !re(&module, "").is_match(&o) {
        return false;
    }
    let using = format!("{}(?![A-Z0-9_])", spaced("USING"));
    let using = if o.contains("$(") { using } else { format!("(?<![A-Z]){using}") };
    let blank = |c: char| c == '\0' || c == '\u{1}' || super::rules::is_word_break(c);
    for (count, (_, end)) in re(&using, "").find_all(&o).into_iter().enumerate() {
        if count + 1 > 64 {
            return true;
        }
        let mut g = end;
        while g < o.len() {
            let c = o[g..].chars().next().unwrap_or('\0');
            if blank(c) {
                g += c.len_utf8();
            } else if o[g..].starts_with("<#") {
                g = o[g + 2..].find("#>").map(|y| g + 2 + y + 2).unwrap_or(o.len());
            } else if c == '#' {
                g = o[g..].find(['\r', '\n', '\u{1}']).map(|y| g + y).unwrap_or(o.len());
            } else {
                break;
            }
        }
        if re(&module, "").sticky(&o, g).is_some() {
            return true;
        }
    }
    false
}

const BRACKET_CLASS: &str = r#"[^\[\],$(){}'"=;|&<>@%!~*?^/:\-\u2018-\u201f]*"#;

fn f_dollar(e: &str) -> String {
    let joined = re(r"`[\r\n]+", "").replace_all(e, " ");
    re(r"[^\]\r\n]+", "").replace_with(&joined, |c| {
        let o = &c[0];
        let cut = ['/', '\\', ':'].iter().filter_map(|h| o.rfind(*h)).max().map(|i| i as isize).unwrap_or(-1);
        let at = (cut + 1) as usize;
        format!("{}{}", &o[..at], o[at..].replace(',', ";"))
    })
}

fn library_shaped(e: &str) -> bool {
    let lead = r"\[(?!\s*[\[,\d.\\+])";
    let class = r"(?:CLASS|ENUM)[\s\x60<#\x80-\uffff]";
    let o = f_dollar(e);
    let upper = e.to_uppercase();
    let c_dollar = format!(r"[\[\]]{BRACKET_CLASS}<#");
    let m_dollar = format!(r"\[{BRACKET_CLASS}#|\][ \t\v\f\x60\x80-\uffff]*#");
    let dollar_dollar = || {
        let last = e.rfind(['\r', '\n']).unwrap_or(0);
        re(&c_dollar, "").is_match(e) || re(&m_dollar, "").is_match(&e[..last])
    };
    let h_dollar = || {
        let parts: Vec<&str> = e.split("$(").collect();
        re(r#"[`"\u201c-\u201e]["\u201c-\u201e]"#, "").is_match(&parts[1.min(parts.len())..].join("$("))
    };
    re(&format!("{lead}{BRACKET_CLASS},"), "").is_match(&o)
        || (re(&format!(r"\]{BRACKET_CLASS},"), "").is_match(&o) && re(&format!("{lead}{BRACKET_CLASS}\\[|{class}"), "").is_match(&upper))
        || re(r"CONFIGURATION[\s`\x80-\uffff]*[$@]?[(<#]|CONFIGURATION(?! *[|=])[^A-Z.{][^{]*\{|DSCPROPERTY", "").is_match(&upper)
        || (re(&format!(r"\[|{class}"), "").is_match(&upper)
            && (e.contains("`u{")
                || (e.contains(',') && e.contains(['/', '\\', ':']) && (dollar_dollar() || re(r"USING[\s`\x80-\uffff]*(?:NAMESPACE|<?#)", "").is_match(&upper) || h_dollar()))))
}

fn load_guard_on() -> bool {
    !crate::env_registry::env_bool("CLAUDE_CODE_DISABLE_POWERSHELL_LIBRARY_LOAD_GUARD")
        && crate::config::growthbook_safe_gate(if cfg!(windows) { "bot_protected_tengu_pewter_lattice" } else { "bot_protected_tengu_compressed_zephyr" }, true)
}

fn guarded(pwsh: &Path, e: &str) -> bool {
    cfg!(windows)
        && !re(r"[\\/](?:System32|SysWOW64|Sysnative)[\\/]WindowsPowerShell[\\/]v1\.0[\\/]powershell\.exe$", "i").is_match(&pwsh.display().to_string())
        && library_shaped(e)
        && load_guard_on()
}

pub(crate) fn alias_shadow_check_on() -> bool {
    !crate::env_registry::env_bool("CLAUDE_CODE_DISABLE_POWERSHELL_ALIAS_SHADOW_CHECK") && crate::config::growthbook_safe_gate("bot_protected_tengu_dynamic_pike", true)
}

fn script(guard: bool) -> String {
    let o = if alias_shadow_check_on() { PARSE_SCRIPT.to_string() } else { PARSE_SCRIPT.replacen(ALIAS_SHADOW, "", 1) };
    if guard || (!cfg!(windows) && load_guard_on()) { o } else { o.replacen(LOAD_GUARD, "", 1) }
}

fn encoded(e: &str) -> String {
    let bytes: Vec<u8> = e.encode_utf16().flat_map(u16::to_le_bytes).collect();
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

pub(crate) fn invocation(command: &str, guard: bool) -> (Vec<String>, String) {
    let mut text = script(guard);
    if crate::config::growthbook_safe_gate("bot_protected_tengu_mellow_reef", true) {
        text = format!("{PREFIX}{text}");
    }
    let args = ["-NoProfile", "-NonInteractive", "-NoLogo", "-EncodedCommand"].iter().map(|a| a.to_string()).chain([encoded(&text)]).collect();
    (args, base64::engine::general_purpose::STANDARD.encode(command.as_bytes()))
}

fn timeout_ms() -> u64 {
    match crate::env_registry::env_int("CLAUDE_CODE_PWSH_PARSE_TIMEOUT_MS") {
        Some(ms) if ms > 0 => (ms as u64).min(2_147_483_647),
        _ => 5000,
    }
}

enum Run {
    Done { code: i32, stdout: String, stderr: String },
    TimedOut,
    SpawnError(String),
}

fn run(pwsh: &Path, args: &[String], input: &str, timeout: Duration) -> Run {
    let mut child = match crate::platform::command(pwsh)
        .args(args)
        .env("DOTNET_EnableDiagnostics", "0")
        .env("POWERSHELL_DIAGNOSTICS_OPTOUT", "1")
        .env("POWERSHELL_TELEMETRY_OPTOUT", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(error) => return Run::SpawnError(error.to_string()),
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input.as_bytes());
    }
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let out = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(pipe) = stdout.as_mut() {
            let _ = pipe.read_to_string(&mut s);
        }
        s
    });
    let err = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(pipe) = stderr.as_mut() {
            let _ = pipe.read_to_string(&mut s);
        }
        s
    });
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if started.elapsed() >= timeout => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(5)),
            Err(_) => break None,
        }
    };
    let (stdout, stderr) = (out.join().unwrap_or_default(), err.join().unwrap_or_default());
    match status {
        None => Run::TimedOut,
        Some(status) => Run::Done { code: status.code().unwrap_or(1), stdout, stderr },
    }
}

fn decode(stdout: &str) -> Option<Value> {
    let bytes = base64::engine::general_purpose::STANDARD.decode(stdout.trim()).ok()?;
    serde_json::from_str(&String::from_utf8_lossy(&bytes)).ok()
}

fn parse_with(pwsh: Option<&Path>, command: &str) -> Parsed {
    let bytes = command.len();
    if bytes > MAX_BYTES {
        return Parsed::failed(command, &format!("Command too long for parsing ({bytes} bytes). Maximum supported length is {MAX_BYTES} bytes."), "CommandTooLong");
    }
    if checked(|| re(r"`u\{[0-9A-Fa-f]", "").is_match(command)).unwrap_or(true) {
        return Parsed::failed(command, "PowerShell `u{HEX} codepoint escape is runtime-resolved and cannot be statically validated.", "UnicodeCodepointEscape");
    }
    let Some(pwsh) = pwsh else {
        return Parsed::failed(command, "PowerShell is not available", "NoPowerShell");
    };
    let Ok(guard) = checked(|| guarded(pwsh, command)) else {
        return Parsed::failed(command, GUARDED_MESSAGE, MODULE_LOAD_WHILE_PARSING);
    };
    let fail = |message: &str, id: &str| if guard { Parsed::failed(command, GUARDED_MESSAGE, MODULE_LOAD_WHILE_PARSING) } else { Parsed::failed(command, message, id) };
    let (args, input) = invocation(command, guard);
    let limit = timeout_ms();
    let waits = [limit.saturating_mul(2).min(2_147_483_647), limit + limit.min(10_000)];
    let mut last = Run::TimedOut;
    for wait in waits {
        last = run(pwsh, &args, &input, Duration::from_millis(wait));
        match &last {
            Run::Done { code: 0, .. } => break,
            Run::Done { code: LIBRARY_PATH_EXIT, .. } => return Parsed::failed(command, LIBRARY_PATH_MESSAGE, MODULE_LOAD_WHILE_PARSING),
            _ => {}
        }
    }
    let stdout = match last {
        Run::SpawnError(error) => return fail(&format!("Failed to spawn PowerShell: {error}"), "PwshSpawnError"),
        Run::TimedOut => return fail(&format!("pwsh timed out after {limit}ms (2 attempts)"), "PwshTimeout"),
        Run::Done { code, stderr, .. } if code != 0 => return fail(&format!("pwsh exited with code {code}: {stderr}"), "PwshError"),
        Run::Done { stdout, .. } => stdout,
    };
    if stdout.trim().is_empty() {
        return fail("No output from PowerShell parser", "EmptyOutput");
    }
    let Some(raw) = decode(&stdout) else {
        return fail("Invalid JSON from PowerShell parser", "InvalidJson");
    };
    read_answer(command, &raw).unwrap_or_else(|| fail("PowerShell parser did not receive the command intact", "InputMismatch"))
}

fn read_answer(command: &str, raw: &Value) -> Option<Parsed> {
    (raw.get("originalCommand").and_then(Value::as_str) == Some(command)).then(|| shape(raw))
}

#[cfg(test)]
thread_local! {
    static ANSWERS: std::cell::RefCell<HashMap<String, Value>> = std::cell::RefCell::default();
}

#[cfg(test)]
pub(crate) fn with_answer<T>(command: &str, raw: &Value, f: impl FnOnce() -> T) -> T {
    ANSWERS.with(|answers| answers.borrow_mut().insert(command.to_string(), raw.clone()));
    let result = f();
    ANSWERS.with(|answers| answers.borrow_mut().remove(command));
    result
}

static CACHE: LazyLock<Mutex<HashMap<String, Parsed>>> = LazyLock::new(Mutex::default);

pub(crate) fn parse(command: &str) -> Parsed {
    let Ok(loads_code) = checked(|| may_load_code(command)) else {
        return Parsed::failed(command, GUARDED_MESSAGE, MODULE_LOAD_WHILE_PARSING);
    };
    if loads_code && crate::config::growthbook_safe_gate("tengu_unopened_parcel", true) {
        return Parsed::failed(command, LOADS_CODE_MESSAGE, MODULE_LOAD_WHILE_PARSING);
    }
    #[cfg(test)]
    if let Some(raw) = ANSWERS.with(|answers| answers.borrow().get(command).cloned()) {
        return read_answer(command, &raw).unwrap_or_else(|| Parsed::failed(command, "PowerShell parser did not receive the command intact", "InputMismatch"));
    }
    if let Some(hit) = CACHE.lock().unwrap_or_else(|e| e.into_inner()).get(command) {
        return hit.clone();
    }
    let pwsh = crate::platform::shell::powershell();
    let Ok(parsed) = checked(|| parse_with(pwsh, command)) else {
        return Parsed::failed(command, GUARDED_MESSAGE, MODULE_LOAD_WHILE_PARSING);
    };
    if parsed.valid || !UNCACHED.contains(&parsed.first_error_id()) {
        let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if cache.len() >= 256 {
            cache.clear();
        }
        cache.insert(command.to_string(), parsed.clone());
    }
    parsed
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fixture() -> Value {
        json!({
            "valid": true, "errors": [],
            "statements": [
                {"type": "PipelineAst", "text": "Get-Content \u{2013}Path a.txt > out.txt | Out-Null",
                 "elements": [
                    {"type": "CommandAst", "text": "Get-Content \u{2013}Path a.txt > out.txt",
                     "commandElements": [
                        {"type": "StringConstantExpressionAst", "text": "Get-Content", "value": "Get-Content"},
                        {"type": "CommandParameterAst", "text": "\u{2013}Path"},
                        {"type": "StringConstantExpressionAst", "text": "a.txt", "value": "a.txt"}],
                     "redirections": [{"type": "FileRedirectionAst", "append": false, "fromStream": "Output", "locationText": "out.txt"}]},
                    {"type": "CommandAst", "text": "Out-Null",
                     "commandElements": {"type": "StringConstantExpressionAst", "text": "Out-Null", "value": "Out-Null"},
                     "redirections": []}],
                 "redirections": [{"type": "FileRedirectionAst", "append": false, "fromStream": "Output", "locationText": "out.txt"}]},
                {"type": "PipelineAst", "text": "$x.Foo()",
                 "elements": [{"type": "CommandExpressionAst", "text": "$x.Foo()", "expressionType": "InvokeMemberExpressionAst", "redirections": []}],
                 "securityPatterns": {"hasMemberInvocations": true}}],
            "variables": [{"path": "x", "isSplatted": false}],
            "hasStopParsing": false, "hasStopParsingValue": false,
            "originalCommand": "Get-Content \u{2013}Path a.txt > out.txt | Out-Null; $x.Foo()",
            "typeLiterals": [], "hasUsingStatements": false, "hasScriptRequirements": false, "hasBackgroundJob": false
        })
    }

    #[test]
    fn the_parse_scripts_answer_is_read_as_the_check_reads_it() {
        let parsed = shape(&fixture());
        assert!(parsed.valid);
        assert_eq!(parsed.statements.len(), 2);
        let pipeline = &parsed.statements[0];
        assert_eq!(pipeline.statement_type, "PipelineAst");
        let first = &pipeline.commands[0];
        assert_eq!(first.name, "Get-Content");
        assert_eq!(first.name_type, "cmdlet");
        assert_eq!(first.args, vec!["-Path".to_string(), "a.txt".to_string()]);
        assert_eq!(first.element_types.as_deref(), Some(&["StringConstant", "Parameter", "StringConstant"][..]));
        assert!(first.dash_folded);
        assert_eq!(first.typed_args, Some(vec!["\u{2013}Path".to_string(), "a.txt".to_string()]));
        assert_eq!(first.typed_text.as_deref(), Some("Get-Content \u{2013}Path a.txt > out.txt"));
        assert_eq!(pipeline.commands[1].name, "Out-Null");
        assert_eq!(pipeline.redirections, vec![Redirection { operator: ">", target: "out.txt".into(), is_merging: false }]);
        let call = &parsed.statements[1];
        assert_eq!(call.commands[0].element_type, "CommandExpressionAst");
        assert_eq!(call.commands[0].element_types.as_deref(), Some(&["MemberInvocation"][..]));
        assert!(call.security_patterns.as_ref().is_some_and(|p| p.has_member_invocations));
    }

    #[test]
    fn regex_failure_stops_before_powershell_parsing() {
        let command = "Get-Module";
        let answer = json!({"valid": true, "originalCommand": command});
        with_answer(command, &answer, || {
            let result = crate::bash_ast::jsre::fail_next(|| parse(command));
            assert_eq!(result.first_error_id(), MODULE_LOAD_WHILE_PARSING);
            assert!(parse(command).valid);
        });
    }

    #[test]
    fn a_command_that_may_load_code_while_read_is_not_sent_to_powershell() {
        for command in ["using module Foo", "USING `\nMODULE x", "#Requires -Modules Az", "Import-DscResource -Name x", "using <# c #> assembly a.dll"] {
            assert!(may_load_code(command), "{command}");
        }
        for command in ["Get-Module", "Write-Output 'using'", "using namespace System.IO"] {
            assert!(!may_load_code(command), "{command}");
        }
    }

    #[test]
    fn a_parse_that_cannot_run_reads_as_an_invalid_command() {
        let none = parse_with(None, "Get-ChildItem");
        assert!(!none.valid);
        assert_eq!(none.first_error_id(), "NoPowerShell");
        assert_eq!(parse_with(None, "Write-Output `u{41}").first_error_id(), "UnicodeCodepointEscape");
        assert_eq!(parse_with(None, &"a".repeat(MAX_BYTES + 1)).first_error_id(), "CommandTooLong");
        let missing = parse_with(Some(Path::new("/nonexistent/pwsh")), "Get-ChildItem");
        assert_eq!(missing.first_error_id(), "PwshSpawnError");
    }

    #[test]
    fn the_parser_is_sent_the_script_and_the_command_encoded() {
        let (args, input) = invocation("Get-Item x", false);
        assert_eq!(&args[..4], ["-NoProfile", "-NonInteractive", "-NoLogo", "-EncodedCommand"]);
        let script = base64::engine::general_purpose::STANDARD.decode(&args[4]).unwrap();
        let units: Vec<u16> = script.chunks(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        let script = String::from_utf16(&units).unwrap();
        assert!(script.contains("[System.Management.Automation.Language.Parser]::ParseInput("));
        assert_eq!(base64::engine::general_purpose::STANDARD.decode(input).unwrap(), b"Get-Item x");
    }
}
