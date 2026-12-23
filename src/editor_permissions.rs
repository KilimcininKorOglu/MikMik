use std::borrow::Cow;
use std::collections::HashSet;

use serde_json::{json, Map, Value};
use crate::agentview::contains_secret;
use crate::editor_edits::{invalid_option, invalid_type, js_numbers, js_trim, unrecognized, utf16_len, Ctx, Issue, Patch, Source};

mod compose;

const SOURCES: &str = "userSettings, projectSettings, localSettings";
const RULES_SHAPE: &str = "rules must be an array of 1 to 100 strings";
const RULE_SHAPE: &str = "rule must be a non-empty string of at most 10000 characters";
const BEHAVIORS: [&str; 3] = ["allow", "deny", "ask"];

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct RuleValue {
    pub tool: String,
    pub content: Option<String>,
}

enum Shape {
    Bare,
    Malformed,
    Call { tool: String, raw: String },
}

fn escaped(chars: &[char], at: usize) -> bool {
    chars[..at].iter().rev().take_while(|c| **c == '\\').count() % 2 == 1
}

fn shape(rule: &str) -> Shape {
    if !rule.contains('(') && !rule.contains(')') {
        return Shape::Bare;
    }
    let chars: Vec<char> = rule.chars().collect();
    let open = (0..chars.len()).find(|&at| chars[at] == '(' && !escaped(&chars, at));
    let close = (0..chars.len()).rev().find(|&at| chars[at] == ')' && !escaped(&chars, at));
    let (open, close) = match (open, close) {
        (None, None) => return Shape::Bare,
        (Some(open), Some(close)) => (open, close),
        _ => return Shape::Malformed,
    };
    let tool: String = chars[..open].iter().collect();
    if close <= open || close != chars.len() - 1 || tool.contains(['(', ')']) {
        return Shape::Malformed;
    }
    Shape::Call { tool, raw: chars[open + 1..close].iter().collect() }
}

pub const LEGACY_TOOL_NAMES: [(&str, &str); 8] = [
    ("Task", "Agent"),
    ("KillShell", "TaskStop"),
    ("KillBash", "TaskStop"),
    ("ListPeers", "ListAgents"),
    ("Brief", "SendUserMessage"),
    ("ListMcpResources", "ListMcpResourcesTool"),
    ("ReadMcpResource", "ReadMcpResourceTool"),
    ("ReadMcpResourceDir", "ReadMcpResourceDirTool"),
];

pub fn current_tool_name(name: &str) -> &str {
    LEGACY_TOOL_NAMES.iter().find(|(legacy, _)| *legacy == name).map_or(name, |(_, current)| *current)
}

/// The rules in values of `--allowedTools` and the like: a comma or a space
/// ends a rule, except inside its parentheses.
pub fn split_rules(entries: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for entry in entries.iter().filter(|entry| !entry.is_empty()) {
        let mut rule = String::new();
        let mut inside = false;
        let flush = |rule: &mut String, out: &mut Vec<String>| {
            if !rule.trim().is_empty() {
                out.push(rule.trim().to_string());
            }
            rule.clear();
        };
        for ch in entry.chars() {
            match ch {
                '(' => {
                    inside = true;
                    rule.push(ch);
                }
                ')' => {
                    inside = false;
                    rule.push(ch);
                }
                ',' | ' ' if inside => rule.push(ch),
                ',' => flush(&mut rule, &mut out),
                ' ' => {
                    if !rule.trim().is_empty() {
                        flush(&mut rule, &mut out);
                    }
                }
                _ => {
                    if !rule.is_empty() || !ch.is_whitespace() {
                        rule.push(ch);
                    }
                }
            }
        }
        if !rule.trim().is_empty() {
            out.push(rule.trim().to_string());
        }
    }
    out
}

pub fn parse_rule(rule: &str) -> RuleValue {
    match shape(rule) {
        Shape::Call { tool, raw } if !tool.is_empty() => {
            let tool = current_tool_name(&tool).to_string();
            if raw.is_empty() || raw == "*" {
                return RuleValue { tool, content: None };
            }
            let content = unescape_rule_content(&raw).into_owned();
            RuleValue { tool, content: Some(content) }
        }
        _ => RuleValue { tool: current_tool_name(rule).to_string(), content: None },
    }
}

pub fn unescape_rule_content(raw: &str) -> Cow<'_, str> {
    if raw.as_bytes().windows(2).any(|pair| pair[0] == b'\\' && matches!(pair[1], b'(' | b')' | b'\\')) {
        Cow::Owned(raw.replace("\\(", "(").replace("\\)", ")").replace("\\\\", "\\"))
    } else {
        Cow::Borrowed(raw)
    }
}

pub fn format_rule(rule: &RuleValue) -> String {
    match rule.content.as_deref() {
        None | Some("") => rule.tool.clone(),
        Some(content) => {
            let escaped = content.replace('\\', "\\\\").replace('(', "\\(").replace(')', "\\)");
            format!("{}({escaped})", rule.tool)
        }
    }
}

fn canonical(rule: &str) -> String {
    format_rule(&parse_rule(rule))
}

enum Verdict {
    Valid(Option<RuleWarning>),
    Invalid(String, Option<String>),
}

pub struct RuleWarning {
    pub text: String,
    pub notice: Option<String>,
}

fn warned(text: String, notice: Option<String>) -> Verdict {
    Verdict::Valid(Some(RuleWarning { text, notice }))
}

fn invalid(error: &str, suggestion: Option<String>) -> Verdict {
    Verdict::Invalid(error.to_string(), suggestion)
}

fn mcp_name(name: &str) -> Option<(String, Option<String>)> {
    let parts: Vec<&str> = name.split("__").collect();
    match parts.as_slice() {
        ["mcp", server, rest @ ..] if !server.is_empty() => {
            Some((server.to_string(), (!rest.is_empty()).then(|| rest.join("__"))))
        }
        _ => None,
    }
}

fn wildcard_in_allow(name: &str) -> Option<Verdict> {
    if !name.contains('*') {
        return None;
    }
    if mcp_name(name).is_some_and(|(server, _)| !server.contains('*')) {
        return None;
    }
    Some(invalid(
        &format!("Wildcard tool name \"{name}\" is not supported in allow rules"),
        Some("An allow pattern must name the scope it widens \u{2014} globs are permitted only in the tool position after a literal mcp__<server>__ prefix. Deny and ask rules accept wildcards anywhere".into()),
    ))
}

fn count_unescaped(text: &str, target: char) -> usize {
    let chars: Vec<char> = text.chars().collect();
    (0..chars.len()).filter(|&at| chars[at] == target && !escaped(&chars, at)).count()
}

fn has_unescaped_star(text: &str) -> bool {
    count_unescaped(text, '*') > 0
}

static ESCAPED_PAREN: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"(?:^|[^\\])\\[()]").expect("valid pattern"));
static OPERATOR: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^(?:[|&;<>]|\d+[<>])").expect("valid pattern"));
static ASSIGNMENT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*\+?=").expect("valid pattern"));

fn ambiguous_escape(text: &str) -> bool {
    ESCAPED_PAREN.is_match(text) && count_unescaped(text, '(') != count_unescaped(text, ')')
}

fn wildcard_before_rest(content: &str) -> Option<String> {
    if content.ends_with(":*") {
        return None;
    }
    let words: Vec<&str> = js_trim(content).split_whitespace().collect();
    let first = *words.first()?;
    if words.len() < 3 || has_unescaped_star(first) {
        return None;
    }
    let mut starred = false;
    for word in &words[1..] {
        if OPERATOR.is_match(word) {
            return None;
        }
        if has_unescaped_star(word) {
            starred = true;
            continue;
        }
        if word.starts_with('-') {
            continue;
        }
        return starred.then(|| first.to_string());
    }
    None
}

fn wildcard_in_assignment(content: &str) -> Option<String> {
    if content.ends_with(":*") {
        return None;
    }
    let words: Vec<&str> = js_trim(content).split_whitespace().collect();
    let command = words.iter().position(|word| !ASSIGNMENT.is_match(word))?;
    let word = words[command];
    if OPERATOR.is_match(word) || !words[..command].iter().any(|word| has_unescaped_star(word)) {
        return None;
    }
    let head: String = word.chars().take_while(|ch| *ch != '*').collect();
    (!head.is_empty()).then_some(head)
}

fn ends_in_wildcard(text: &str) -> bool {
    let trimmed = text.trim_end();
    if !trimmed.ends_with('*') {
        return false;
    }
    let chars: Vec<char> = trimmed.chars().collect();
    !escaped(&chars, chars.len() - 1)
}

fn validate(rule: &str, behavior: &str) -> Verdict {
    if js_trim(rule).is_empty() {
        return invalid("Permission rule cannot be empty", None);
    }
    let parsed_shape = shape(rule);
    let call = matches!(parsed_shape, Shape::Call { .. });
    match &parsed_shape {
        Shape::Malformed => {
            return invalid(
                "Malformed Tool(content) rule",
                Some("Rules take the form Tool or Tool(content) and must end at the closing \")\"; parentheses inside the content are literal".into()),
            );
        }
        Shape::Call { tool, raw } if raw.is_empty() => {
            return if tool.is_empty() {
                invalid("Empty parentheses with no tool name", Some("Specify a tool name before the parentheses".into()))
            } else {
                invalid("Empty parentheses", Some(format!("Either specify a pattern or use just \"{tool}\" without parentheses")))
            };
        }
        _ => {}
    }
    let raw_content = match &parsed_shape {
        Shape::Call { raw, .. } => Some(raw.clone()),
        _ => None,
    };
    let value = parse_rule(rule);
    let tool = value.tool.as_str();
    if let Some((server, mcp_tool)) = mcp_name(tool) {
        if call {
            let alternative = mcp_tool.as_ref().filter(|name| !name.contains('*')).map(|_| format!("{tool}__*"));
            let suggestion = match &alternative {
                None => format!("Use \"{tool}\" without parentheses, or use \"mcp__{server}__*\" for all tools"),
                Some(alternative) => format!(
                    "Use \"{tool}\" without parentheses. For all tools of a server, use \"mcp__{server}__*\" for the server \"{server}\", or \"{alternative}\" for a server named \"{server}__{}\"",
                    mcp_tool.as_deref().unwrap_or_default()
                ),
            };
            return invalid("MCP rules do not support patterns in parentheses", Some(suggestion));
        }
        if behavior == "allow" {
            if let Some(verdict) = wildcard_in_allow(tool) {
                return verdict;
            }
        }
        return Verdict::Valid(None);
    }
    if tool.is_empty() {
        return invalid("Tool name cannot be empty", None);
    }
    if behavior == "allow" {
        if let Some(verdict) = wildcard_in_allow(tool) {
            return verdict;
        }
    }
    if let Some(first) = tool.chars().next() {
        if !tool.contains('_') && first.to_uppercase().collect::<String>() != first.to_string() {
            let capitalized: String = first.to_uppercase().chain(tool.chars().skip(1)).collect();
            return invalid("Tool names must start with uppercase", Some(format!("Use \"{capitalized}\"")));
        }
    }
    let file_tool = matches!(tool, "Read" | "Write" | "Edit" | "Glob" | "NotebookRead" | "NotebookEdit" | "Cd");
    if call && raw_content.as_deref().is_some_and(ambiguous_escape) {
        let suggestion = if file_tool {
            "Write a Windows path with forward slashes, or spell a literal parenthesis as [(] or [)]"
        } else {
            "Double a backslash that is a path separator (\"\\\\(\"), and escape literal parentheses in pairs"
        };
        return invalid("Ambiguous \"\\(\" or \"\\)\" beside an unescaped parenthesis", Some(suggestion.into()));
    }
    let Some(content) = value.content.as_deref() else {
        return Verdict::Valid(None);
    };
    match tool {
        "WebSearch" if content.contains(['*', '?']) => {
            return invalid("WebSearch does not support wildcards", Some("Use exact search terms without * or ?".into()));
        }
        "WebFetch" if content.contains("://") || content.starts_with("http") => {
            return invalid("WebFetch permissions use domain format, not URLs", Some("Use \"domain:hostname\" format".into()));
        }
        "WebFetch" if !content.starts_with("domain:") => {
            return invalid("WebFetch permissions must use \"domain:\" prefix", Some("Use \"domain:hostname\" format".into()));
        }
        _ => {}
    }
    let shown = format_rule(&value);
    if tool == "Bash" {
        if content == ":*" {
            return invalid("Prefix cannot be empty before :*", Some("Specify a command prefix before :*".into()));
        }
        if behavior == "allow" {
            if let Some(command) = wildcard_in_assignment(content) {
                return warned(
                    format!("{shown} has a * in a variable's value. A * also matches spaces, so this rule can also approve a different command that has {command} later in the line, without a prompt. Give the variable an exact value instead."),
                    Some(format!("{shown} allows any command at the * in its value \u{b7} use an exact value")),
                );
            }
            if let Some(command) = wildcard_before_rest(content) {
                let git = command == "git";
                let options = if git { " For git, options such as -c and --exec-path can run arbitrary commands." } else { "" };
                let example = if git { " (for example Bash(git status *))" } else { "" };
                return warned(
                    format!("{shown} has a wildcard before the rest of the command, so it also matches any options inserted at that position and approves them without a prompt.{options} Replace that * with the exact value you mean, or only use * after the subcommand{example}."),
                    Some(format!("{shown} allows any option at its * \u{b7} use an exact value")),
                );
            }
        }
        let prefix = content
            .strip_suffix(":*")
            .filter(|prefix| !prefix.is_empty() && !prefix.contains(['\n', '\r', '\u{2028}', '\u{2029}']));
        if let Some(prefix) = prefix.map(str::trim_end) {
            if has_unescaped_star(prefix) {
                let literal = ends_in_wildcard(prefix);
                let outcome = if literal {
                    "matches only commands containing a literal * at that position"
                } else {
                    "will likely never match"
                };
                let suggested = if literal { prefix.to_string() } else { format!("{prefix}*") };
                let suggested_rule = format_rule(&RuleValue { tool: tool.to_string(), content: Some(suggested.clone()) });
                let tail = if behavior == "allow" {
                    " Replace that * with the exact value you mean.".to_string()
                } else if suggested.ends_with(":*") {
                    String::new()
                } else {
                    format!(" Use {suggested_rule} for wildcard matching.")
                };
                let notice = (behavior != "allow").then(|| {
                    let instead = if suggested.ends_with(":*") { String::new() } else { format!(" \u{b7} use {suggested_rule}") };
                    format!("{shown} reads its * literally{instead}")
                });
                return warned(
                    format!("{shown} mixes * with the trailing :* prefix syntax, so it is matched as a literal prefix (the * is not expanded) and {outcome}.{tail}"),
                    notice,
                );
            }
        } else if content.contains(":*") && !content.ends_with(":*") {
            let advice = if behavior == "allow" {
                "Replace that :* with the exact value you mean."
            } else {
                "It already matches as a * wildcard; moving :* to the end would make it a literal prefix and change which commands match."
            };
            return warned(
                format!("{shown} has a :* that is not at the end, so it is matched as a * wildcard (the : is literal), not as the trailing :* prefix syntax. {advice}"),
                (behavior == "allow").then(|| format!("{shown} reads its :* as a wildcard \u{b7} use an exact value")),
            );
        }
    }
    if file_tool && content.contains(":*") {
        return invalid(
            "The \":*\" syntax is only for Bash prefix rules",
            Some("Use glob patterns like \"*\" or \"**\" for file matching".into()),
        );
    }
    let covering = match tool {
        "Write" | "NotebookEdit" | "MultiEdit" => Some("Edit"),
        "Glob" => Some("Read"),
        _ => None,
    };
    if let Some(covering) = covering.filter(|_| !content.contains(":*")) {
        let instead = format_rule(&RuleValue { tool: covering.to_string(), content: Some(content.to_string()) });
        let kind = if covering == "Edit" { "editing" } else { "reading" };
        return warned(
            format!("{shown} is not matched by file permission checks \u{2014} only {covering}(path) rules are. Use {instead} instead ({covering} rules cover all file-{kind} tools)."),
            (behavior != "allow").then(|| format!("{shown} never matches \u{b7} use {instead}")),
        );
    }
    Verdict::Valid(None)
}

pub fn rule_is_valid(rule: &str, behavior: &str) -> bool {
    matches!(validate(rule, behavior), Verdict::Valid(_))
}

pub fn rule_refusal(rule: &str, behavior: &str) -> Option<(String, Option<String>)> {
    match validate(rule, behavior) {
        Verdict::Invalid(error, suggestion) => Some((error, suggestion)),
        Verdict::Valid(_) => None,
    }
}

pub fn rule_warning(rule: &str, behavior: &str) -> Option<RuleWarning> {
    match validate(rule, behavior) {
        Verdict::Valid(warning) => warning,
        Verdict::Invalid(..) => None,
    }
}

enum Edit {
    Add { rules: Vec<String>, behavior: String, destination: Source, offer: Offer },
    Remove { rule: String, behavior: String, source: Source },
}

const MODES: [&str; 6] = ["acceptEdits", "auto", "bypassPermissions", "default", "dontAsk", "plan"];

#[derive(Default)]
struct Offer {
    check: bool,
    confirmed_path: Option<String>,
    suppressed: Option<bool>,
    mode: Option<String>,
    host: bool,
}

fn parse_offer(object: &Map<String, Value>) -> Result<Offer, Issue> {
    let key = crate::editor_edits::key;
    let mut offer = Offer::default();
    match object.get("offerCheck") {
        None => {}
        Some(Value::Bool(true)) => offer.check = true,
        Some(_) => return Err(Issue::new(key("offerCheck"), "invalid_value", "Invalid input: expected true".into())),
    }
    match object.get("confirmedPath") {
        None => {}
        Some(Value::String(path)) if path.is_empty() => {
            return Err(Issue::new(key("confirmedPath"), "too_small", "Too small: expected string to have >=1 characters".into()));
        }
        Some(Value::String(path)) if utf16_len(path) > 4096 => {
            return Err(Issue::new(key("confirmedPath"), "too_big", "Too big: expected string to have <=4096 characters".into()));
        }
        Some(Value::String(path)) => offer.confirmed_path = Some(path.clone()),
        other => return Err(invalid_type(key("confirmedPath"), "string", other)),
    }
    match object.get("allowRuleSuppressed") {
        None => {}
        Some(Value::Bool(suppressed)) => offer.suppressed = Some(*suppressed),
        other => return Err(invalid_type(key("allowRuleSuppressed"), "boolean", other)),
    }
    match object.get("permissionMode") {
        None => {}
        Some(Value::String(mode)) if MODES.contains(&mode.as_str()) => offer.mode = Some(mode.clone()),
        Some(_) => return Err(invalid_option(key("permissionMode"), &MODES)),
    }
    match object.get("_host") {
        None => {}
        Some(Value::Null) => offer.host = true,
        Some(Value::String(host)) if utf16_len(host) <= 1000 => offer.host = true,
        Some(Value::String(_)) => {
            return Err(Issue::new(key("_host"), "too_big", "Too big: expected string to have <=1000 characters".into()));
        }
        other => return Err(invalid_type(key("_host"), "string", other)),
    }
    Ok(offer)
}

fn describe(issue: &Issue) -> String {
    let path = issue.dotted();
    if path == "destination" {
        return format!("destination must be one of: {SOURCES}");
    }
    if path == "source" {
        return format!("rules from this source cannot be removed here (removable sources: {SOURCES})");
    }
    if path == "op" {
        return "op must be one of: add, remove, compose, check".to_string();
    }
    if path.starts_with("rules") && issue.code == "invalid_type" {
        return RULES_SHAPE.to_string();
    }
    if path == "rule" && issue.code == "invalid_type" {
        return RULE_SHAPE.to_string();
    }
    let head = issue.path.first().map(ToString::to_string).unwrap_or_default();
    if !path.is_empty() && !issue.message.starts_with(&head) {
        format!("{path}: {}", issue.message)
    } else {
        issue.message.clone()
    }
}

fn custom(name: &str, code: &'static str, message: &str) -> Issue {
    Issue::new(crate::editor_edits::key(name), code, message.to_string())
}

fn parse_behavior(object: &Map<String, Value>) -> Result<String, Issue> {
    match object.get("behavior") {
        Some(Value::String(behavior)) if BEHAVIORS.contains(&behavior.as_str()) => Ok(behavior.clone()),
        _ => Err(custom("behavior", "invalid_value", "behavior must be one of: allow, deny, ask")),
    }
}

fn parse_source(object: &Map<String, Value>, name: &str) -> Result<Source, Issue> {
    object
        .get(name)
        .and_then(Value::as_str)
        .and_then(Source::parse)
        .ok_or_else(|| custom(name, "invalid_value", "invalid source"))
}

fn parse_edit(edit: &Value) -> Result<Edit, Issue> {
    let Value::Object(object) = edit else {
        return Err(invalid_type(Vec::new(), "object", Some(edit)));
    };
    match object.get("op").and_then(Value::as_str) {
        Some("add") => {
            let rules = match object.get("rules") {
                Some(Value::Array(items)) => {
                    let mut rules = Vec::with_capacity(items.len());
                    for (index, item) in items.iter().enumerate() {
                        let path = vec![
                            crate::editor_edits::Seg::Key("rules".into()),
                            crate::editor_edits::Seg::Index(index),
                        ];
                        match item {
                            Value::String(rule) if utf16_len(rule) <= 10000 => rules.push(rule.clone()),
                            Value::String(_) => {
                                return Err(Issue::new(path, "too_big", "each rule must be at most 10000 characters".into()));
                            }
                            other => return Err(invalid_type(path, "string", Some(other))),
                        }
                    }
                    if rules.is_empty() {
                        return Err(custom("rules", "too_small", RULES_SHAPE));
                    }
                    if rules.len() > 100 {
                        return Err(custom("rules", "too_big", RULES_SHAPE));
                    }
                    rules
                }
                other => return Err(invalid_type(crate::editor_edits::key("rules"), "array", other)),
            };
            let behavior = parse_behavior(object)?;
            let destination = parse_source(object, "destination")?;
            let offer = parse_offer(object)?;
            let shape = ["op", "rules", "behavior", "destination", "offerCheck", "confirmedPath", "allowRuleSuppressed", "permissionMode", "_host"];
            if let Some(issue) = unrecognized(Vec::new(), object, &shape) {
                return Err(issue);
            }
            Ok(Edit::Add { rules, behavior, destination, offer })
        }
        Some("remove") => {
            let rule = match object.get("rule") {
                Some(Value::String(rule)) if rule.is_empty() || utf16_len(rule) > 10000 => {
                    return Err(custom("rule", if rule.is_empty() { "too_small" } else { "too_big" }, RULE_SHAPE));
                }
                Some(Value::String(rule)) => rule.clone(),
                other => return Err(invalid_type(crate::editor_edits::key("rule"), "string", other)),
            };
            let behavior = parse_behavior(object)?;
            let source = parse_source(object, "source")?;
            if let Some(issue) = unrecognized(Vec::new(), object, &["op", "rule", "behavior", "source"]) {
                return Err(issue);
            }
            Ok(Edit::Remove { rule, behavior, source })
        }
        _ => Err(custom("op", "invalid_union", "Invalid input")),
    }
}

fn rules_in(settings: Option<&Map<String, Value>>, behavior: &str) -> Vec<Value> {
    settings
        .and_then(|settings| settings.get("permissions"))
        .and_then(|permissions| permissions.get(behavior))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn canonical_set(rules: &[Value]) -> HashSet<String> {
    rules.iter().filter_map(Value::as_str).map(canonical).collect()
}

fn refused_by_policy(ctx: &Ctx) -> Option<Failure> {
    if ctx.policy.as_ref().and_then(|policy| policy.get("allowManagedPermissionRulesOnly")) == Some(&Value::Bool(true)) {
        return Some(Failure::new("managed_rules_only", "enterprise managed settings allow only managed permission rules; rules cannot be added or removed"));
    }
    if ctx.policy_unreadable {
        return Some(Failure::new("managed_unreadable", "enterprise managed settings could not be read, so permission rules cannot be edited"));
    }
    None
}

fn source_refusal(ctx: &Ctx, source: Source) -> Option<Failure> {
    if !ctx.enabled(source) {
        return Some(Failure::new("source_not_loaded", format!("{} are not loaded here, so their rules cannot be edited", source.label())));
    }
    if let Err(failure) = check_path(&ctx.path(source)) {
        return Some(failure);
    }
    if ctx.has_errors(source) {
        return Some(Failure::new("settings_unreadable", format!("the {} file has errors and could not be loaded; fix it by hand first", source.label())));
    }
    None
}

struct Failure {
    code: &'static str,
    error: String,
}

impl Failure {
    fn new(code: &'static str, error: impl Into<String>) -> Self {
        Self { code, error: error.into() }
    }

    fn offer(code: &'static str) -> Self {
        Self { code, error: format!("the rule was not added: {code}") }
    }

    fn json(&self) -> Value {
        let mut answer = json!({"ok": false, "refusal": self.code});
        if self.code == "invalid_rule" {
            answer["detail"] = json!(self.error);
        }
        answer
    }
}

pub fn run(ctx: &Ctx, request: &Value) -> (Value, Option<String>) {
    let op = request.get("op").and_then(Value::as_str);
    if op == Some("compose") {
        return (compose::run(ctx, request), None);
    }
    let check = op == Some("check");
    let outcome = if check {
        request.as_object().filter(|object| object.len() == 2).and_then(|object| object.get("edit"))
            .filter(|edit| edit.get("offerCheck").is_none())
            .ok_or_else(|| Failure::new("invalid_request", "check takes one plain add or remove as edit"))
            .and_then(|edit| edit_rules(ctx, edit, true))
    } else {
        edit_rules(ctx, request, false)
    };
    match outcome {
        Ok(answer) => (answer, None),
        Err(failure) => (failure.json(), (!check).then_some(failure.error)),
    }
}

fn edit_rules(ctx: &Ctx, edit: &Value, check: bool) -> Result<Value, Failure> {
    let offered = edit.get("offerCheck") == Some(&Value::Bool(true));
    if let Some(refusal) = refused_by_policy(ctx) {
        return Err(if offered { Failure::offer(refusal.code) } else { refusal });
    }
    let edit = parse_edit(edit).map_err(|issue| {
        if offered { Failure::offer("invalid_request") } else { Failure::new("invalid_request", describe(&issue)) }
    })?;
    match edit {
        Edit::Add { rules, behavior, destination, offer } => add(ctx, &rules, &behavior, destination, &offer, check),
        Edit::Remove { rule, behavior, source } => remove(ctx, &rule, &behavior, source, check),
    }
}

fn certified(value: &RuleValue) -> bool {
    value.tool == "Bash" && value.content.as_deref().is_some_and(|command| command.starts_with("certified: "))
}

fn add(ctx: &Ctx, rules: &[String], behavior: &str, destination: Source, offer: &Offer, check: bool) -> Result<Value, Failure> {
    let refuse = |failure: Failure| {
        if !offer.check {
            return failure;
        }
        let any_certified = rules.iter().any(|rule| certified(&parse_rule(js_trim(rule))));
        Failure::offer(if any_certified { "certified_namespace" } else { "invalid_request" })
    };
    let mut values = Vec::with_capacity(rules.len());
    let mut warnings = Vec::new();
    for rule in rules {
        let trimmed = js_trim(rule);
        if trimmed.is_empty() {
            return Err(refuse(Failure::new("empty", "rules must not be empty")));
        }
        let value = parse_rule(trimmed);
        if certified(&value) {
            return Err(refuse(Failure::new("certified_namespace", "certified rules cannot be added")));
        }
        // An offer's secret is refused by the draft it must match.
        if !offer.check && contains_secret(trimmed) {
            return Err(Failure::new("holds_secret", "the rule looks like it contains a secret, so it was not saved to settings"));
        }
        match validate(trimmed, behavior) {
            Verdict::Invalid(error, suggestion) => {
                return Err(refuse(Failure::new("invalid_rule", match suggestion {
                    Some(suggestion) => format!("{error} \u{2014} {suggestion}"),
                    None => error,
                })));
            }
            Verdict::Valid(warning) => warnings.extend(warning.map(|warning| warning.text)),
        }
        if let Shape::Call { tool, raw } = shape(trimmed) {
            if !tool.is_empty() && !tool.chars().any(char::is_whitespace) && raw == "*" {
                warnings.push(format!(
                    "\"{trimmed}\" was saved as the tool-wide rule \"{}\", which matches every use of the tool. To limit it, put a specific pattern inside the parentheses.",
                    format_rule(&value)
                ));
            }
        }
        values.push(value);
    }
    if offer.check != offer.confirmed_path.is_some()
        || offer.check != offer.suppressed.is_some()
        || offer.check != offer.mode.is_some()
        || (!offer.check && offer.host)
    {
        return Err(Failure::offer("invalid_request"));
    }
    if offer.check {
        confirm(ctx, rules, behavior, destination, offer).map_err(Failure::offer)?;
    }
    if let Some(refusal) = source_refusal(ctx, destination) {
        return Err(refusal);
    }
    let present = canonical_set(&rules_in(ctx.settings(destination).as_ref(), behavior));
    if let Some(duplicate) = values.iter().find(|value| present.contains(&format_rule(value))) {
        return Err(Failure::new("already_present", format!(
            "\"{}\" is already in the {behavior} rules in {}",
            format_rule(duplicate),
            destination.label()
        )));
    }
    if behavior == "allow" && destination == Source::Local && crate::config::local_settings_tracked(&ctx.cwd) {
        if offer.check {
            return Err(Failure::offer("rule_would_not_apply"));
        }
        return Err(Failure::new("tracked_by_git", format!("git tracks {}, so the rule was not saved there", destination.label())));
    }
    if offer.check {
        return add_confirmed(ctx, destination, &values, warnings);
    }
    if check {
        let stored = admitted(&values, behavior)
            .ok_or_else(|| Failure::new("write_failed", "the settings write would be refused"))?;
        return preview(ctx, destination, behavior, &stored, warnings);
    }
    if let Some(stored) = admitted(&values, behavior) {
        let wanted: Vec<String> = stored.iter().map(format_rule).collect();
        let behavior_key = behavior.to_string();
        let _ = ctx.update(destination, move |settings| {
            let list = settings.and_then(|s| s.get("permissions")).and_then(|p| p.get(&behavior_key));
            let existing = match list {
                None | Some(Value::Null) | Some(Value::Bool(false)) => Vec::new(),
                Some(Value::Array(items)) => items.clone(),
                Some(_) => return None,
            };
            let have = canonical_set(&existing);
            let fresh: Vec<Value> = wanted.iter().filter(|rule| !have.contains(*rule)).map(|rule| json!(rule)).collect();
            if fresh.is_empty() {
                return None;
            }
            let mut list = existing;
            list.extend(fresh);
            Some(Patch::object(vec![("permissions", Patch::Merge(vec![(behavior_key, Patch::Put(Value::Array(list)))]))]))
        });
    }
    let landed = canonical_set(&rules_in(ctx.settings(destination).as_ref(), behavior));
    let missing = values.iter().filter(|value| !landed.contains(&format_rule(value))).count();
    if missing > 0 {
        let label = destination.label();
        return Err(Failure::new("write_failed", if missing == values.len() {
            format!("the rules could not be written to {label}: the settings write was refused or failed")
        } else {
            format!(
                "{missing} of {} rules could not be written to {label}: the settings write was refused or failed for those",
                values.len()
            )
        }));
    }
    let stored: Vec<String> = values.iter().map(format_rule).collect();
    Ok(json!({"ok": true, "warnings": warnings, "stored": stored}))
}

fn admitted(values: &[RuleValue], behavior: &str) -> Option<Vec<RuleValue>> {
    let round_trip = |value: &RuleValue| parse_rule(&format_rule(value));
    if behavior == "allow" {
        let mut out = Vec::with_capacity(values.len());
        for value in values {
            let again = round_trip(value);
            if again == *value {
                out.push(value.clone());
            } else if again.content == value.content
                && again.tool != value.tool
                && current_tool_name(&value.tool) == again.tool
                && round_trip(&again) == again
            {
                out.push(again);
            } else {
                return None;
            }
        }
        return Some(out);
    }
    Some(values.iter().map(round_trip).collect())
}

fn confirm(ctx: &Ctx, rules: &[String], behavior: &str, destination: Source, offer: &Offer) -> Result<(), &'static str> {
    let ([rule], "allow", Some(mode), Source::Project | Source::Local) = (rules, behavior, offer.mode.as_deref(), destination) else {
        return Err("invalid_request");
    };
    compose::gate(ctx, destination, false)?;
    if offer.suppressed == Some(true) {
        return Err("rule_suppressed");
    }
    let typed = js_trim(rule);
    let value = parse_rule(typed);
    let kind = match (value.tool.as_str(), value.content.as_deref()) {
        ("Bash", Some(command)) => compose::Kind::Command(command),
        ("WebFetch", Some(spec)) if spec.starts_with("domain:") => compose::Kind::Host(&spec["domain:".len()..]),
        (tool, None) if tool.starts_with("mcp__") => compose::Kind::Mcp(tool),
        _ => return Err("rule_mismatch"),
    };
    if matches!(kind, compose::Kind::Command(_)) != offer.host {
        return Err("invalid_request");
    }
    let (drafted, _) = compose::draft(ctx, kind, destination, mode, false)?;
    if drafted != typed {
        return Err("rule_mismatch");
    }
    if offer.confirmed_path.as_deref() != ctx.path(destination).to_str() {
        return Err("path_mismatch");
    }
    Ok(())
}

fn add_confirmed(ctx: &Ctx, destination: Source, values: &[RuleValue], warnings: Vec<String>) -> Result<Value, Failure> {
    let stored: Vec<String> = values.iter().map(format_rule).collect();
    let (Some(_), [rule]) = (admitted(values, "allow"), stored.as_slice()) else {
        return Err(Failure::offer("write_failed"));
    };
    match write_confirmed(&ctx.path(destination), rule) {
        Ok(true) => {}
        Ok(false) => return Err(Failure::offer("already_present")),
        Err(code) => return Err(Failure::offer(code)),
    }
    if destination == Source::Local {
        crate::config::queue_local_settings_gitignore_rule(&ctx.cwd);
        crate::config::await_local_settings_gitignore_rules(std::time::Duration::from_millis(5000));
    }
    Ok(json!({"ok": true, "warnings": warnings, "stored": stored}))
}

fn write_confirmed(path: &std::path::Path, rule: &str) -> Result<bool, &'static str> {
    if !path.is_absolute() {
        return Err("write_failed");
    }
    check_path(path).map_err(|failure| failure.code)?;
    if let Some(parent) = path.parent() {
        match std::fs::create_dir(parent) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(_) => return Err("write_failed"),
        }
    }
    let mut settings = match std::fs::read_to_string(path) {
        Ok(text) => {
            let text = text.strip_prefix('\u{FEFF}').unwrap_or(&text);
            if text.trim().is_empty() {
                Map::new()
            } else {
                match serde_json::from_str::<Value>(text) {
                    Ok(Value::Object(object)) => object,
                    _ => return Err("settings_unreadable"),
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Map::new(),
        Err(_) => return Err("settings_unreadable"),
    };
    let mut permissions = match settings.get("permissions") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(permissions)) => permissions.clone(),
        Some(_) => return Err("settings_unreadable"),
    };
    let mut allow = match permissions.get("allow") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(allow)) => allow.clone(),
        Some(_) => return Err("settings_unreadable"),
    };
    let wanted = canonical(rule);
    if allow.iter().filter_map(Value::as_str).any(|entry| canonical(entry) == wanted) {
        return Ok(false);
    }
    allow.push(json!(rule));
    permissions.insert("allow".into(), Value::Array(allow));
    settings.insert("permissions".into(), Value::Object(permissions));
    let mut text = serde_json::to_string_pretty(&js_numbers(&Value::Object(settings))).map_err(|_| "write_failed")?;
    text.push('\n');
    crate::config::write_private_atomic(path, text.as_bytes()).map_err(|_| "write_failed")?;
    Ok(true)
}

fn remove(ctx: &Ctx, rule: &str, behavior: &str, source: Source, check: bool) -> Result<Value, Failure> {
    if let Some(refusal) = source_refusal(ctx, source) {
        return Err(refusal);
    }
    let listed = rules_in(ctx.settings(source).as_ref(), behavior);
    let Some(stored) = listed.iter().filter_map(Value::as_str).find(|entry| *entry == rule) else {
        return Err(Failure::new("not_found", format!(
            "The {} file has no {behavior} rule with this text. It may have changed since the list was shown. If the rule is still listed, edit the file by hand to remove it.",
            source.label()
        )));
    };
    let target = canonical(stored);
    if listed.iter().filter_map(Value::as_str).any(|entry| entry != stored && canonical(entry) == target) {
        return Err(Failure::new("twin_rule", "this rule cannot be removed here: the same settings file holds another spelling of the same rule, and removing one would silently remove both \u{2014} edit the file by hand to clean these up"));
    }
    if check {
        return preview(ctx, source, behavior, &[], Vec::new());
    }
    let mut removed = false;
    let behavior_key = behavior.to_string();
    let wanted = target.clone();
    let written = ctx.update(source, |settings| {
        let list = settings.and_then(|s| s.get("permissions")).and_then(|p| p.get(&behavior_key)).and_then(Value::as_array)?;
        if !list.iter().filter_map(Value::as_str).any(|entry| canonical(entry) == wanted) {
            return None;
        }
        removed = true;
        let kept: Vec<Value> =
            list.iter().filter(|entry| entry.as_str().map_or(true, |entry| canonical(entry) != wanted)).cloned().collect();
        Some(Patch::object(vec![("permissions", Patch::Merge(vec![(behavior_key.clone(), Patch::Put(Value::Array(kept)))]))]))
    });
    let still_there = rules_in(ctx.settings(source).as_ref(), behavior)
        .iter()
        .filter_map(Value::as_str)
        .any(|entry| canonical(entry) == target);
    if written.is_err() || !removed || still_there {
        return Err(Failure::new("write_failed", format!(
            "the rule could not be removed from {}: the settings write was refused or failed; check the list and try again",
            source.label()
        )));
    }
    Ok(json!({"ok": true, "warnings": [], "stored": []}))
}

fn check_path(path: &std::path::Path) -> Result<(), Failure> {
    for ancestor in path.ancestors() {
        match std::fs::symlink_metadata(ancestor) {
            Ok(meta) if meta.is_symlink() => {
                return Err(Failure::new("symlink_in_path", "the settings write would be refused for a link"));
            }
            Ok(meta) if ancestor == path => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    if meta.nlink() > 1 {
                        return Err(Failure::new("symlink_in_path", "the settings write would be refused for a link"));
                    }
                }
                if !meta.is_file() {
                    return Err(Failure::new("settings_unreadable", "the settings path is not a regular file"));
                }
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(Failure::new("settings_unreadable", "the settings path could not be checked")),
        }
    }
    Ok(())
}

fn preview(ctx: &Ctx, source: Source, behavior: &str, values: &[RuleValue], warnings: Vec<String>) -> Result<Value, Failure> {
    let path = ctx.path(source);
    check_path(&path)?;
    let mut cautions = Vec::new();
    let mut warn = |name| {
        if !cautions.contains(&name) { cautions.push(name); }
    };
    match source {
        Source::User => warn("every_project"),
        Source::Project => warn("shared_with_project"),
        Source::Local => {}
    }
    for rule in values {
        match rule.content.as_deref() {
            None => {
                if rule.tool.starts_with("mcp__") && (rule.tool.matches("__").count() == 1 || rule.tool.ends_with("__*")) {
                    warn("whole_server");
                } else {
                    warn("whole_tool");
                }
            }
            Some(spec) if rule.tool == "WebFetch" && spec.starts_with("domain:") => {
                let every_host = spec == "domain:*";
                // `/^domain:[*.]*(?::|$)/`: a pattern of wildcards and dots only.
                let wildcard_only = spec["domain:".len()..].split(':').next().is_some_and(|host| host.bytes().all(|b| b == b'*' || b == b'.'));
                if every_host || (behavior == "allow" && wildcard_only) { warn("whole_tool"); }
                if behavior == "allow" || !every_host { warn("whole_domain"); }
            }
            _ => {}
        }
        if behavior == "allow" {
            if crate::permissions::allow_rule_unused_in(&rule.tool, rule.content.as_deref(), "auto") {
                warn("not_in_auto_mode");
            }
            continue;
        }
        let carve = |content: &str| content.strip_prefix("./").unwrap_or(content).starts_with('!');
        if matches!(rule.tool.as_str(), "Read" | "Edit") && rule.content.as_deref().is_some_and(carve) {
            warn("carve_out");
        }
    }
    let stored: Vec<_> = values.iter().map(format_rule).collect();
    Ok(json!({"ok": true, "warnings": warnings, "stored": stored, "path": path, "cautions": cautions}))
}
