use regex::Regex;
use serde_json::{Map, Value};
use std::sync::LazyLock;

use super::format::{clip, dedupe, num, vc};

pub(crate) const FORMAT_VERSION: i64 = 1;
pub(crate) const TARGET: &str = "claude/code_review";
pub(crate) const DEFAULT_EVAL_DIR: &str = ".claude/code-review/eval";
pub(crate) const CONFIG_FILE: &str = "config.yaml";
pub(crate) const CASES_FILE: &str = "cases.yaml";
pub(crate) const RESULTS_DIR: &str = "results";
pub(crate) const RESULT_FILE: &str = "aggregate-result.json";
pub(crate) const FAILED_DIR: &str = "failed";
pub(crate) const CUT_OFF: &str = "The run stopped before this review finished.";
pub(crate) const LEVELS: [&str; 4] = ["medium", "high", "xhigh", "max"];
pub(crate) const ANSWERS: [&str; 2] = ["real", "not_worth_raising"];
pub(crate) const SEVERITIES: [&str; 3] = ["important", "pre_existing", "nit"];
const MAX_REPS: i64 = 20;
const REPS_MSG: &str = "must be a whole number from 1 to 20";
const NAME_MSG: &str = "must start with a letter or digit, then hold only letters, digits, dots, dashes or underscores";
const PATH_MSG: &str = "must be a plain path from the repo root, such as src/app.py (no \"..\", backslash, drive letter, leading dash or control character)";
const MAX_FINDINGS_MSG: &str = "must be a whole number above 0, all or default";

pub(crate) static SHA: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:[0-9a-f]{40}|[0-9a-f]{64})$").expect("sha"));
pub(crate) static NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._-]*$").expect("name"));
static BAD_PATH: LazyLock<fancy_regex::Regex> = LazyLock::new(|| {
    fancy_regex::Regex::new(r"^[-/]|^[A-Za-z]:|[\\\p{Cc}]|(?:^|/)\s*\.\.\s*(?:/|$)").expect("bad path")
});

pub(crate) fn plain_repo_path(text: &str) -> bool {
    text.trim() != "" && !BAD_PATH.is_match(text).unwrap_or(true)
}

type Check = (fn(&Value) -> bool, &'static str);

#[derive(Clone)]
pub(crate) enum S {
    Str { msg: &'static str, trim: bool, checks: Vec<Check> },
    Int { msg: &'static str, checks: Vec<Check> },
    Num { nonneg: bool },
    Bool,
    Lit(&'static str, &'static str),
    Enum(&'static [&'static str], &'static str),
    Arr(Box<S>, &'static str),
    Obj(Vec<Field>, &'static str, bool),
    Union(Vec<S>, &'static str),
    Nullable(Box<S>),
    Any,
    Record(Box<S>),
    Disc(&'static str, Vec<(&'static str, S)>),
}

#[derive(Clone)]
pub(crate) enum Presence {
    Required,
    Optional,
    Nullish,
    Default(fn() -> Value),
    Prefault(fn() -> Value),
}

#[derive(Clone)]
pub(crate) struct Field {
    pub(crate) key: &'static str,
    pub(crate) schema: S,
    pub(crate) presence: Presence,
}

fn field(key: &'static str, schema: S, presence: Presence) -> Field {
    Field { key, schema, presence }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Seg {
    Key(String),
    Index(usize),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Issue {
    pub(crate) path: Vec<Seg>,
    pub(crate) message: String,
}

impl S {
    pub(crate) fn parse(&self, input: &Value) -> Result<Value, Vec<Issue>> {
        let mut issues = Vec::new();
        let mut path = Vec::new();
        let out = self.run(input, &mut path, &mut issues);
        if issues.is_empty() { Ok(out) } else { Err(issues) }
    }

    pub(crate) fn keys(&self) -> Vec<&'static str> {
        match self {
            S::Obj(fields, ..) => fields.iter().map(|f| f.key).collect(),
            _ => Vec::new(),
        }
    }

    fn type_msg(&self) -> &'static str {
        match self {
            S::Str { msg, .. } | S::Int { msg, .. } | S::Lit(_, msg) | S::Enum(_, msg) | S::Arr(_, msg) | S::Obj(_, msg, _) | S::Union(_, msg) => msg,
            S::Nullable(inner) => inner.type_msg(),
            _ => "invalid",
        }
    }

    fn run(&self, input: &Value, path: &mut Vec<Seg>, issues: &mut Vec<Issue>) -> Value {
        let mut push = |path: &Vec<Seg>, message: &str| issues.push(Issue { path: path.clone(), message: message.to_string() });
        match self {
            S::Str { msg, trim, checks } => {
                let Some(text) = input.as_str() else {
                    push(path, msg);
                    return input.clone();
                };
                let out = Value::String(if *trim { trim_js(text).to_string() } else { text.to_string() });
                for (check, message) in checks {
                    if !check(&out) {
                        push(path, message);
                    }
                }
                out
            }
            S::Int { msg, checks } => {
                let Some(value) = input.as_f64() else {
                    push(path, msg);
                    return input.clone();
                };
                if value.fract() != 0.0 || value.abs() > 9_007_199_254_740_991.0 {
                    push(path, msg);
                    return input.clone();
                }
                for (check, message) in checks {
                    if !check(input) {
                        push(path, message);
                    }
                }
                input.clone()
            }
            S::Num { nonneg } => {
                match input.as_f64() {
                    Some(value) if !*nonneg || value >= 0.0 => {}
                    _ => push(path, "invalid"),
                }
                input.clone()
            }
            S::Bool => {
                if !input.is_boolean() {
                    push(path, "invalid");
                }
                input.clone()
            }
            S::Lit(literal, msg) => {
                if input.as_str() != Some(literal) {
                    push(path, msg);
                }
                input.clone()
            }
            S::Enum(options, msg) => {
                if !input.as_str().is_some_and(|text| options.contains(&text)) {
                    push(path, msg);
                }
                input.clone()
            }
            S::Arr(item, msg) => {
                let Some(items) = input.as_array() else {
                    push(path, msg);
                    return input.clone();
                };
                let mut out = Vec::with_capacity(items.len());
                for (index, value) in items.iter().enumerate() {
                    path.push(Seg::Index(index));
                    out.push(item.run(value, path, issues));
                    path.pop();
                }
                Value::Array(out)
            }
            S::Obj(fields, msg, passthrough) => {
                let Some(map) = input.as_object() else {
                    push(path, msg);
                    return input.clone();
                };
                let mut out = Map::new();
                for Field { key, schema, presence } in fields {
                    let held = map.get(*key);
                    path.push(Seg::Key((*key).to_string()));
                    let value = match (held, presence) {
                        (None, Presence::Optional | Presence::Nullish) => None,
                        (Some(Value::Null), Presence::Nullish) => Some(Value::Null),
                        (None, Presence::Default(make)) => Some(make()),
                        (None, Presence::Prefault(make)) => Some(schema.run(&make(), path, issues)),
                        (None, Presence::Required) => {
                            issues.push(Issue { path: path.clone(), message: schema.type_msg().to_string() });
                            None
                        }
                        (Some(value), _) => Some(schema.run(value, path, issues)),
                    };
                    path.pop();
                    if let Some(value) = value {
                        out.insert((*key).to_string(), value);
                    }
                }
                if *passthrough {
                    for (key, value) in map {
                        if !fields.iter().any(|f| f.key == key) {
                            out.insert(key.clone(), value.clone());
                        }
                    }
                }
                Value::Object(out)
            }
            S::Union(options, msg) => {
                let mut progressed: Vec<(Value, Vec<Issue>)> = Vec::new();
                for option in options {
                    let mut own = Vec::new();
                    let out = option.run(input, path, &mut own);
                    if own.is_empty() {
                        return out;
                    }
                    // An option whose own type matched went further than one that
                    // failed at the top.
                    if own.iter().any(|issue| issue.path.len() > path.len() || issue.message != option.type_msg()) {
                        progressed.push((out, own));
                    }
                }
                if progressed.len() == 1 {
                    let (out, own) = progressed.remove(0);
                    issues.extend(own);
                    return out;
                }
                push(path, msg);
                input.clone()
            }
            S::Nullable(inner) => {
                if input.is_null() { Value::Null } else { inner.run(input, path, issues) }
            }
            S::Any => input.clone(),
            S::Record(item) => {
                let Some(map) = input.as_object() else {
                    push(path, "invalid");
                    return input.clone();
                };
                let mut out = Map::new();
                for (key, value) in map {
                    path.push(Seg::Key(key.clone()));
                    out.insert(key.clone(), item.run(value, path, issues));
                    path.pop();
                }
                Value::Object(out)
            }
            S::Disc(key, options) => {
                let Some(map) = input.as_object() else {
                    push(path, "invalid");
                    return input.clone();
                };
                match options.iter().find(|(tag, _)| map.get(*key).and_then(Value::as_str) == Some(tag)) {
                    Some((_, schema)) => schema.run(input, path, issues),
                    None => {
                        path.push(Seg::Key((*key).to_string()));
                        push(path, "invalid");
                        path.pop();
                        input.clone()
                    }
                }
            }
        }
    }
}

pub(crate) fn trim_js(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}

fn s(msg: &'static str) -> S {
    S::Str { msg, trim: false, checks: Vec::new() }
}

fn text_any() -> S {
    s("invalid")
}

fn int_any() -> S {
    S::Int { msg: "invalid", checks: Vec::new() }
}

fn nonneg_int() -> S {
    S::Int { msg: "invalid", checks: vec![(|v| v.as_f64().is_some_and(|n| n >= 0.0), "invalid")] }
}

fn positive_int() -> S {
    S::Int { msg: "invalid", checks: vec![(|v| v.as_f64().is_some_and(|n| n > 0.0), "invalid")] }
}

fn list(item: S) -> S {
    S::Arr(Box::new(item), "invalid")
}

fn strict(fields: Vec<Field>) -> S {
    S::Obj(fields, "invalid", false)
}

fn req(key: &'static str, schema: S) -> Field {
    field(key, schema, Presence::Required)
}

fn opt(key: &'static str, schema: S) -> Field {
    field(key, schema, Presence::Optional)
}

fn max_findings() -> S {
    S::Union(
        vec![
            S::Int { msg: MAX_FINDINGS_MSG, checks: vec![(|v| v.as_f64().is_some_and(|n| n > 0.0), MAX_FINDINGS_MSG)] },
            S::Lit("all", MAX_FINDINGS_MSG),
            S::Lit("default", MAX_FINDINGS_MSG),
        ],
        MAX_FINDINGS_MSG,
    )
}

fn located() -> Vec<Field> {
    vec![
        req("file", S::Str { msg: PATH_MSG, trim: false, checks: vec![(|v| v.as_str().is_some_and(plain_repo_path), PATH_MSG)] }),
        field(
            "line",
            S::Nullable(Box::new(S::Int {
                msg: "must be a line number",
                checks: vec![(|v| v.as_f64().is_some_and(|n| n > 0.0), "must be a line number")],
            })),
            Presence::Default(|| Value::Null),
        ),
    ]
}

fn summary_text() -> S {
    S::Str { msg: "must be text", trim: true, checks: vec![(|v| v.as_str().is_some_and(|t| !t.is_empty()), "must not be empty")] }
}

fn sha_text() -> S {
    S::Str {
        msg: "must be a full commit SHA, in quotes if it looks like a number",
        trim: false,
        checks: vec![(|v| v.as_str().is_some_and(|t| SHA.is_match(t)), "must be a full commit SHA, in lower case")],
    }
}

pub(crate) fn review_schema() -> S {
    S::Obj(
        vec![
            field("level", S::Enum(&LEVELS, "must be one of medium, high, xhigh, max"), Presence::Default(|| Value::from("high"))),
            field("max_findings", max_findings(), Presence::Default(|| Value::from("default"))),
        ],
        "must hold level, max_findings or both",
        true,
    )
}

pub(crate) fn config_schema() -> S {
    S::Obj(
        vec![
            req("version", positive_int()),
            opt("target", S::Lit(TARGET, "must be claude/code_review, which is all that this Claude Code can test")),
            field(
                "reps",
                S::Int {
                    msg: REPS_MSG,
                    checks: vec![(|v| v.as_f64().is_some_and(|n| n >= 1.0), REPS_MSG), (|v| v.as_f64().is_some_and(|n| n <= MAX_REPS as f64), REPS_MSG)],
                },
                Presence::Default(|| Value::from(3)),
            ),
            field("review", review_schema(), Presence::Prefault(|| Value::Object(Map::new()))),
        ],
        "invalid",
        true,
    )
}

pub(crate) fn expected_schema() -> S {
    let mut fields = located();
    fields.push(field("severity", S::Enum(&SEVERITIES, "must be one of important, pre_existing, nit"), Presence::Default(|| Value::from("important"))));
    fields.push(req("summary", summary_text()));
    fields.push(field("failure_scenario", S::Str { msg: "must be text", trim: true, checks: Vec::new() }, Presence::Default(|| Value::from(""))));
    S::Obj(fields, "must hold file and summary", true)
}

pub(crate) fn label_schema() -> S {
    let mut fields = vec![req("answer", S::Enum(&ANSWERS, "must be real or not_worth_raising"))];
    fields.extend(located());
    fields.push(req("summary", summary_text()));
    S::Obj(fields, "must hold answer, file and summary", true)
}

pub(crate) fn case_schema() -> S {
    S::Obj(
        vec![
            req(
                "name",
                S::Str {
                    msg: "must be text, in quotes if it is all digits",
                    trim: false,
                    checks: vec![
                        (|v| v.as_str().is_some_and(|t| NAME.is_match(t)), NAME_MSG),
                        (|v| v.as_str().is_some_and(|t| super::format::js_len(t) <= 100), "must be at most 100 characters"),
                    ],
                },
            ),
            req("base", sha_text()),
            req("head", sha_text()),
            req("expected_findings", S::Arr(Box::new(expected_schema()), "must be a list")),
            opt("labels", S::Arr(Box::new(label_schema()), "must be a list")),
            opt("source", s("must be text")),
            opt("split", S::Lit("test", "must be test, or left out")),
        ],
        "must hold name, base, head and expected_findings",
        true,
    )
}

fn finding_schema() -> S {
    strict(vec![
        req("file", text_any()),
        req("line", S::Nullable(Box::new(S::Num { nonneg: false }))),
        req("severity", S::Enum(&SEVERITIES, "invalid")),
        req("summary", text_any()),
        req("failure_scenario", text_any()),
    ])
}

fn review_record_schema() -> S {
    let cost = || vec![req("cost_usd", S::Num { nonneg: true }), req("cost_known", S::Bool)];
    let mut done = vec![
        req("status", S::Lit("done", "invalid")),
        req("rep", positive_int()),
        req("attempts", positive_int()),
        req("model", text_any()),
        opt("rules", strict(vec![req("read", list(text_any())), req("warning", text_any())])),
    ];
    done.extend(cost());
    done.push(req(
        "findings",
        list(strict(vec![
            req("finding", finding_schema()),
            req(
                "judgement",
                strict(vec![
                    req("matched_expected", list(nonneg_int())),
                    req("label", S::Nullable(Box::new(S::Enum(&ANSWERS, "invalid")))),
                    req("reason", text_any()),
                ]),
            ),
        ])),
    ));
    done.push(req("missed", list(strict(vec![req("expected", nonneg_int()), req("why", text_any())]))));
    done.push(req("notes", list(text_any())));
    let mut failed = vec![
        req("status", S::Lit("failed", "invalid")),
        req("rep", positive_int()),
        req("attempts", positive_int()),
        req("error", text_any()),
    ];
    failed.extend(cost());
    S::Disc("status", vec![("done", strict(done)), ("failed", strict(failed))])
}

fn score_schema() -> S {
    strict(vec![
        req("cases", nonneg_int()),
        req("unscored_cases", list(S::Str { msg: "invalid", trim: false, checks: vec![(|v| v.as_str().is_some_and(|t| NAME.is_match(t)), "invalid")] })),
        req(
            "recall",
            strict(vec![
                req("caught", nonneg_int()),
                req("expected", nonneg_int()),
                req("nit_only", nonneg_int()),
                req("margin", S::Nullable(Box::new(strict(vec![req("low", S::Num { nonneg: false }), req("high", S::Num { nonneg: false })])))),
            ]),
        ),
        req(
            "noise",
            strict(vec![
                req("control_reviews", nonneg_int()),
                req("value", S::Nullable(Box::new(S::Num { nonneg: false }))),
                req("real", nonneg_int()),
                req("important", nonneg_int()),
                req("not_worth_raising", nonneg_int()),
                req("unlabelled_important", nonneg_int()),
            ]),
        ),
        req("comments", strict(vec![req("value", S::Nullable(Box::new(S::Num { nonneg: false })))])),
    ])
}

pub(crate) fn result_schema() -> S {
    strict(vec![
        req("version", positive_int()),
        req("target", S::Lit(TARGET, "invalid")),
        req("run", S::Str { msg: "invalid", trim: false, checks: vec![(|v| v.as_str().is_some_and(|t| NAME.is_match(t)), "invalid")] }),
        req("partial", S::Bool),
        req("stopped", S::Nullable(Box::new(text_any()))),
        req("reviewer", strict(vec![req("name", text_any()), req("version", text_any()), req("model", text_any())])),
        req("judge", strict(vec![req("version", text_any()), req("model", text_any()), req("effort", text_any())])),
        req("reps", positive_int()),
        req("level", S::Enum(&LEVELS, "invalid")),
        req("max_findings", max_findings()),
        req("review_md", S::Nullable(Box::new(text_any()))),
        req("review_md_files", list(strict(vec![req("path", text_any()), req("text", text_any())]))),
        req("set_cases", nonneg_int()),
        req("cases_sha256", text_any()),
        req("cost_usd", S::Num { nonneg: true }),
        req("reviews_without_cost", nonneg_int()),
        req("scores", strict(vec![req("visible", score_schema()), req("test", S::Nullable(Box::new(score_schema())))])),
        req("cases", list(strict(vec![req("case", case_schema()), req("reviews", list(review_record_schema()))]))),
    ])
}

pub(crate) fn content_schema() -> S {
    S::Union(
        vec![
            text_any(),
            list(strict(vec![
                req("type", text_any()),
                opt("text", text_any()),
                opt("id", text_any()),
                opt("input", S::Any),
                opt("tool_use_id", text_any()),
                field("is_error", S::Bool, Presence::Nullish),
                opt("content", S::Any),
            ])),
        ],
        "invalid",
    )
}

pub(crate) fn stream_line_schema() -> S {
    let text = text_any;
    strict(vec![
        req("type", text()),
        opt("subtype", text()),
        field("parent_tool_use_id", text(), Presence::Nullish),
        opt("claude_code_version", text()),
        opt("slash_commands", list(text())),
        opt("task_id", text()),
        opt("tool_use_id", text()),
        opt("status", text()),
        opt("local_command", text()),
        opt("message", strict(vec![opt("model", text()), req("content", content_schema())])),
        opt("error", text()),
        opt("is_api_error_message", S::Bool),
        opt("api_error", text()),
        field("api_error_status", S::Num { nonneg: false }, Presence::Nullish),
        opt("is_error", S::Bool),
        opt("result", text()),
        opt("errors", list(text())),
        opt("structured_output", S::Any),
        opt("modelUsage", S::Record(Box::new(strict(vec![req("costUSD", S::Num { nonneg: false }), opt("costBasis", text())])))),
        opt("permission_denials", list(strict(vec![req("tool_use_id", text())]))),
        opt("safety_stops", S::Num { nonneg: false }),
        opt("subagent_stats", strict(vec![req("failed", S::Num { nonneg: false }), req("killed", strict(vec![req("system", S::Num { nonneg: false })]))])),
    ])
}

pub(crate) fn judge_answer_schema() -> S {
    strict(vec![req(
        "results",
        list(strict(vec![req("number", int_any()), req("reason", text_any()), req("findings", list(int_any()))])),
    )])
}

pub(crate) fn judge_answer_json_schema() -> Value {
    let int = || serde_json::json!({"type": "integer", "minimum": -9_007_199_254_740_991_i64, "maximum": 9_007_199_254_740_991_i64});
    serde_json::json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "type": "object",
        "properties": {
            "results": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "number": int(),
                        "reason": {"type": "string"},
                        "findings": {"type": "array", "items": int()}
                    },
                    "required": ["number", "reason", "findings"],
                    "additionalProperties": false
                }
            }
        },
        "required": ["results"],
        "additionalProperties": false
    })
}

pub(crate) fn reviewer_findings(value: &Value) -> Option<Vec<RawFinding>> {
    let items = value.as_array()?;
    let mut out = Vec::new();
    for item in items {
        let map = item.as_object()?;
        let file = map.get("file")?.as_str()?.to_string();
        let line = match map.get("line") {
            None | Some(Value::Null) => None,
            Some(Value::Number(n)) => Some(LineValue::Number(n.as_f64()?)),
            Some(Value::String(text)) => Some(LineValue::Text(text.clone())),
            Some(_) => return None,
        };
        let summary = map.get("summary")?.as_str()?.to_string();
        let failure_scenario = match map.get("failure_scenario") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) => Some(text.clone()),
            Some(_) => return None,
        };
        let severity = map.get("severity").and_then(Value::as_str).and_then(|text| {
            static SEP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[-\s]+").expect("sep"));
            let normal = SEP.replace_all(&trim_js(text).to_lowercase(), "_").into_owned();
            SEVERITIES.contains(&normal.as_str()).then_some(normal)
        });
        out.push(RawFinding { file, line, summary, failure_scenario, severity });
    }
    Some(out)
}

#[derive(Clone, Debug)]
pub(crate) enum LineValue {
    Number(f64),
    Text(String),
}

#[derive(Clone, Debug)]
pub(crate) struct RawFinding {
    pub(crate) file: String,
    pub(crate) line: Option<LineValue>,
    pub(crate) summary: String,
    pub(crate) failure_scenario: Option<String>,
    pub(crate) severity: Option<String>,
}

pub(crate) fn path_text(path: &[Seg]) -> String {
    if let [Seg::Key(first), Seg::Index(index), rest @ ..] = path {
        if first == "expected_findings" || first == "labels" {
            let noun = if first == "labels" { "label" } else { "expected finding" };
            let tail = if rest.is_empty() { String::new() } else { format!(" {}", path_text(rest)) };
            return format!("{noun} {}:{tail}", index + 1);
        }
    }
    let mut out = String::new();
    for seg in path {
        match seg {
            Seg::Index(index) => out.push_str(&format!("[{index}]")),
            Seg::Key(key) => {
                if !out.is_empty() {
                    out.push('.');
                }
                out.push_str(key);
            }
        }
    }
    out
}

pub(crate) fn issue_text(issue: &Issue) -> String {
    format!("{} {}", path_text(&issue.path), issue.message).trim_start().to_string()
}

fn version_problem(value: Option<&Value>) -> Option<String> {
    let ok = value.and_then(Value::as_f64).is_some_and(|n| n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_991.0 && n > 0.0);
    (!ok).then(|| format!("version must be a whole number, such as {FORMAT_VERSION}"))
}

pub(crate) fn read_yaml(name: &str, text: &str) -> Result<Value, Vec<String>> {
    crate::agent_import::yaml::parse(text).map_err(|error| vec![format!("{name}: is not valid YAML ({})", error.trim_start_matches("YAML Parse error: "))])
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum MaxFindings {
    Count(i64),
    All,
    Default,
}

impl MaxFindings {
    fn read(value: &Value) -> MaxFindings {
        match value {
            Value::String(text) if text == "all" => MaxFindings::All,
            Value::String(_) => MaxFindings::Default,
            other => MaxFindings::Count(other.as_f64().unwrap_or(0.0) as i64),
        }
    }

    pub(crate) fn value(&self) -> Value {
        match self {
            MaxFindings::Count(n) => Value::from(*n),
            MaxFindings::All => Value::from("all"),
            MaxFindings::Default => Value::from("default"),
        }
    }

    pub(crate) fn text(&self) -> String {
        match self {
            MaxFindings::Count(n) => n.to_string(),
            MaxFindings::All => "all".into(),
            MaxFindings::Default => "default".into(),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Config {
    pub(crate) reps: usize,
    pub(crate) level: String,
    pub(crate) max_findings: MaxFindings,
    pub(crate) raw: Map<String, Value>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Expected {
    pub(crate) file: String,
    pub(crate) line: Option<i64>,
    pub(crate) severity: String,
    pub(crate) summary: String,
    pub(crate) failure_scenario: String,
    pub(crate) extra: Map<String, Value>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Label {
    pub(crate) answer: String,
    pub(crate) file: String,
    pub(crate) line: Option<i64>,
    pub(crate) summary: String,
    pub(crate) extra: Map<String, Value>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Case {
    pub(crate) name: String,
    pub(crate) base: String,
    pub(crate) head: String,
    pub(crate) expected_findings: Vec<Expected>,
    pub(crate) labels: Option<Vec<Label>>,
    pub(crate) source: Option<String>,
    pub(crate) split: Option<String>,
    pub(crate) extra: Map<String, Value>,
}

fn rest(map: &Map<String, Value>, known: &[&str]) -> Map<String, Value> {
    map.iter().filter(|(key, _)| !known.contains(&key.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect()
}

fn line_of(value: Option<&Value>) -> Option<i64> {
    value.and_then(Value::as_f64).map(|n| n as i64)
}

fn text_of(map: &Map<String, Value>, key: &str) -> String {
    map.get(key).and_then(Value::as_str).unwrap_or_default().to_string()
}

impl Expected {
    fn read(map: &Map<String, Value>) -> Expected {
        Expected {
            file: text_of(map, "file"),
            line: line_of(map.get("line")),
            severity: text_of(map, "severity"),
            summary: text_of(map, "summary"),
            failure_scenario: text_of(map, "failure_scenario"),
            extra: rest(map, &["file", "line", "severity", "summary", "failure_scenario"]),
        }
    }

    pub(crate) fn value(&self) -> Value {
        let mut map = Map::new();
        map.insert("file".into(), Value::from(self.file.clone()));
        map.insert("line".into(), self.line.map_or(Value::Null, Value::from));
        map.insert("severity".into(), Value::from(self.severity.clone()));
        map.insert("summary".into(), Value::from(self.summary.clone()));
        map.insert("failure_scenario".into(), Value::from(self.failure_scenario.clone()));
        map.extend(self.extra.clone());
        Value::Object(map)
    }
}

impl Label {
    pub(crate) fn read(map: &Map<String, Value>) -> Label {
        Label {
            answer: text_of(map, "answer"),
            file: text_of(map, "file"),
            line: line_of(map.get("line")),
            summary: text_of(map, "summary"),
            extra: rest(map, &["answer", "file", "line", "summary"]),
        }
    }

    pub(crate) fn value(&self) -> Value {
        let mut map = Map::new();
        map.insert("answer".into(), Value::from(self.answer.clone()));
        map.insert("file".into(), Value::from(self.file.clone()));
        map.insert("line".into(), self.line.map_or(Value::Null, Value::from));
        map.insert("summary".into(), Value::from(self.summary.clone()));
        map.extend(self.extra.clone());
        Value::Object(map)
    }
}

impl Case {
    pub(crate) fn read(value: &Value) -> Case {
        let empty = Map::new();
        let map = value.as_object().unwrap_or(&empty);
        let objects = |key: &str| -> Vec<Map<String, Value>> {
            map.get(key).and_then(Value::as_array).map(|items| items.iter().filter_map(|i| i.as_object().cloned()).collect()).unwrap_or_default()
        };
        Case {
            name: text_of(map, "name"),
            base: text_of(map, "base"),
            head: text_of(map, "head"),
            expected_findings: objects("expected_findings").iter().map(Expected::read).collect(),
            labels: map.contains_key("labels").then(|| objects("labels").iter().map(Label::read).collect()),
            source: map.get("source").and_then(Value::as_str).map(str::to_string),
            split: map.get("split").and_then(Value::as_str).map(str::to_string),
            extra: rest(map, &["name", "base", "head", "expected_findings", "labels", "source", "split"]),
        }
    }

    pub(crate) fn value(&self) -> Value {
        let mut map = Map::new();
        map.insert("name".into(), Value::from(self.name.clone()));
        map.insert("base".into(), Value::from(self.base.clone()));
        map.insert("head".into(), Value::from(self.head.clone()));
        map.insert("expected_findings".into(), Value::Array(self.expected_findings.iter().map(Expected::value).collect()));
        if let Some(labels) = &self.labels {
            map.insert("labels".into(), Value::Array(labels.iter().map(Label::value).collect()));
        }
        if let Some(source) = &self.source {
            map.insert("source".into(), Value::from(source.clone()));
        }
        if let Some(split) = &self.split {
            map.insert("split".into(), Value::from(split.clone()));
        }
        map.extend(self.extra.clone());
        Value::Object(map)
    }

    pub(crate) fn is_control(&self) -> bool {
        self.expected_findings.is_empty()
    }

    pub(crate) fn is_test(&self) -> bool {
        self.split.as_deref() == Some("test")
    }

    pub(crate) fn same_change(&self, other: &Case) -> bool {
        self.base == other.base && self.head == other.head
    }
}

pub(crate) fn read_config(text: &str) -> Result<Config, Vec<String>> {
    let doc = read_yaml(CONFIG_FILE, text)?;
    let Some(map) = doc.as_object() else {
        return Err(vec![format!("{CONFIG_FILE}: must hold keys and values, such as \"version: {FORMAT_VERSION}\"")]);
    };
    if let Some(problem) = version_problem(map.get("version")) {
        return Err(vec![format!("{CONFIG_FILE}: {problem}")]);
    }
    match config_schema().parse(&doc) {
        Ok(Value::Object(raw)) => {
            let review = raw.get("review").and_then(Value::as_object).cloned().unwrap_or_default();
            Ok(Config {
                reps: raw.get("reps").and_then(Value::as_f64).unwrap_or(3.0) as usize,
                level: review.get("level").and_then(Value::as_str).unwrap_or("high").to_string(),
                max_findings: MaxFindings::read(review.get("max_findings").unwrap_or(&Value::from("default"))),
                raw,
            })
        }
        Ok(_) => Err(Vec::new()),
        Err(issues) => Err(dedupe(issues.iter().map(|issue| format!("{CONFIG_FILE}: {}", issue_text(issue))))),
    }
}

pub(crate) fn read_cases(text: &str, name: &str) -> Result<Vec<Case>, Vec<String>> {
    let doc = read_yaml(name, text)?;
    let Some(items) = doc.as_object().and_then(|map| map.get("cases")).and_then(Value::as_array) else {
        return Err(vec![format!("{name}: must hold a list of cases under the key \"cases\"")]);
    };
    let schema = case_schema();
    let mut cases: Vec<Case> = Vec::new();
    let mut errors = Vec::new();
    for (index, item) in items.iter().enumerate() {
        match schema.parse(item) {
            Ok(value) => {
                let case = Case::read(&value);
                if case.base == case.head {
                    errors.push(format!("{name}: case \"{}\": base and head are the same commit, so there is no change to review", case.name));
                }
                if !case.expected_findings.is_empty() && case.expected_findings.iter().all(|f| f.severity != "important") {
                    errors.push(format!("{name}: case \"{}\": needs an important expected finding, or none at all to be a healthy PR", case.name));
                }
                if cases.iter().any(|other| other.name == case.name) {
                    errors.push(format!("{name}: case \"{}\": another case has this name", case.name));
                }
                if let Some(other) = cases.iter().find(|other| other.same_change(&case)) {
                    errors.push(format!("{name}: case \"{}\": has the same base and head as case \"{}\"", case.name, other.name));
                }
                cases.push(case);
            }
            Err(issues) => {
                let named = item.get("name").and_then(Value::as_str).filter(|_| !issues.iter().any(|i| i.path.first() == Some(&Seg::Key("name".into()))));
                let which = match named {
                    Some(text) => format!("case \"{text}\""),
                    None => format!("case {}", index + 1),
                };
                errors.extend(issues.iter().map(|issue| format!("{name}: {which}: {}", issue_text(issue))));
            }
        }
    }
    if errors.is_empty() { Ok(cases) } else { Err(dedupe(errors)) }
}

fn unknown_keys(pairs: &[(Value, Vec<&'static str>)]) -> String {
    let keys = dedupe(pairs.iter().flat_map(|(value, shape)| {
        value.as_object().map(|map| map.keys().filter(|key| !shape.contains(&key.as_str())).cloned().collect::<Vec<_>>()).unwrap_or_default()
    }));
    keys.iter().map(|key| vc(&clip(key, 60))).collect::<Vec<_>>().join(", ")
}

pub(crate) fn config_unknown(config: &Config) -> String {
    let review = config.raw.get("review").cloned().unwrap_or(Value::Null);
    unknown_keys(&[(Value::Object(config.raw.clone()), config_schema().keys()), (review, review_schema().keys())])
}

pub(crate) fn cases_unknown(text: &str, cases: &[Case]) -> String {
    let doc = crate::agent_import::yaml::parse(text).unwrap_or(Value::Null);
    let mut pairs = vec![(doc, vec!["cases"])];
    for case in cases {
        pairs.push((case.value(), case_schema().keys()));
        for finding in &case.expected_findings {
            pairs.push((finding.value(), expected_schema().keys()));
        }
        for label in case.labels.iter().flatten() {
            pairs.push((label.value(), label_schema().keys()));
        }
    }
    unknown_keys(&pairs)
}

pub(crate) fn cases_yaml(cases: &[Case]) -> String {
    let mut map = Map::new();
    map.insert("cases".into(), Value::Array(cases.iter().map(Case::value).collect()));
    super::yaml_out::stringify(&Value::Object(map))
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Finding {
    pub(crate) file: String,
    pub(crate) line: Option<f64>,
    pub(crate) severity: String,
    pub(crate) summary: String,
    pub(crate) failure_scenario: String,
    pub(crate) fresh: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Judgement {
    pub(crate) matched_expected: Vec<usize>,
    pub(crate) label: Option<String>,
    pub(crate) reason: String,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Judged {
    pub(crate) finding: Finding,
    pub(crate) judgement: Judgement,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Rules {
    pub(crate) read: Vec<String>,
    pub(crate) warning: String,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Missed {
    pub(crate) expected: usize,
    pub(crate) why: String,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Review {
    Done {
        rep: usize,
        attempts: usize,
        model: String,
        rules: Option<Rules>,
        cost_usd: f64,
        cost_known: bool,
        findings: Vec<Judged>,
        missed: Vec<Missed>,
        notes: Vec<String>,
    },
    Failed {
        rep: usize,
        attempts: usize,
        error: String,
        cost_usd: f64,
        cost_known: bool,
    },
}

impl Review {
    pub(crate) fn rep(&self) -> usize {
        match self {
            Review::Done { rep, .. } | Review::Failed { rep, .. } => *rep,
        }
    }

    pub(crate) fn is_done(&self) -> bool {
        matches!(self, Review::Done { .. })
    }

    pub(crate) fn cost_usd(&self) -> f64 {
        match self {
            Review::Done { cost_usd, .. } | Review::Failed { cost_usd, .. } => *cost_usd,
        }
    }

    pub(crate) fn cost_known(&self) -> bool {
        match self {
            Review::Done { cost_known, .. } | Review::Failed { cost_known, .. } => *cost_known,
        }
    }

    pub(crate) fn findings(&self) -> &[Judged] {
        match self {
            Review::Done { findings, .. } => findings,
            Review::Failed { .. } => &[],
        }
    }

    pub(crate) fn value(&self) -> Value {
        match self {
            Review::Done { rep, attempts, model, rules, cost_usd, cost_known, findings, missed, notes } => {
                let mut map = Map::new();
                map.insert("status".into(), "done".into());
                map.insert("rep".into(), (*rep).into());
                map.insert("attempts".into(), (*attempts).into());
                map.insert("model".into(), model.clone().into());
                if let Some(rules) = rules {
                    map.insert("rules".into(), serde_json::json!({"read": rules.read, "warning": rules.warning}));
                }
                map.insert("cost_usd".into(), num(*cost_usd));
                map.insert("cost_known".into(), (*cost_known).into());
                map.insert(
                    "findings".into(),
                    Value::Array(
                        findings
                            .iter()
                            .map(|judged| {
                                let f = &judged.finding;
                                let mut finding = Map::new();
                                finding.insert("file".into(), f.file.clone().into());
                                finding.insert("line".into(), f.line.map_or(Value::Null, num));
                                if f.fresh {
                                    finding.insert("summary".into(), f.summary.clone().into());
                                    finding.insert("failure_scenario".into(), f.failure_scenario.clone().into());
                                    finding.insert("severity".into(), f.severity.clone().into());
                                } else {
                                    finding.insert("severity".into(), f.severity.clone().into());
                                    finding.insert("summary".into(), f.summary.clone().into());
                                    finding.insert("failure_scenario".into(), f.failure_scenario.clone().into());
                                }
                                let j = &judged.judgement;
                                let mut judgement = Map::new();
                                judgement.insert("matched_expected".into(), j.matched_expected.clone().into());
                                judgement.insert("label".into(), j.label.clone().map_or(Value::Null, Value::from));
                                judgement.insert("reason".into(), j.reason.clone().into());
                                serde_json::json!({"finding": finding, "judgement": judgement})
                            })
                            .collect(),
                    ),
                );
                map.insert(
                    "missed".into(),
                    Value::Array(missed.iter().map(|m| serde_json::json!({"expected": m.expected, "why": m.why})).collect()),
                );
                map.insert("notes".into(), notes.clone().into());
                Value::Object(map)
            }
            Review::Failed { rep, attempts, error, cost_usd, cost_known } => {
                let mut map = Map::new();
                map.insert("status".into(), "failed".into());
                map.insert("rep".into(), (*rep).into());
                map.insert("attempts".into(), (*attempts).into());
                map.insert("error".into(), error.clone().into());
                map.insert("cost_usd".into(), num(*cost_usd));
                map.insert("cost_known".into(), (*cost_known).into());
                Value::Object(map)
            }
        }
    }

    fn read(value: &Value) -> Review {
        let get = |key: &str| value.get(key);
        let usize_of = |key: &str| get(key).and_then(Value::as_f64).unwrap_or(0.0) as usize;
        let cost_usd = get("cost_usd").and_then(Value::as_f64).unwrap_or(0.0);
        let cost_known = get("cost_known").and_then(Value::as_bool).unwrap_or(false);
        if get("status").and_then(Value::as_str) == Some("failed") {
            return Review::Failed {
                rep: usize_of("rep"),
                attempts: usize_of("attempts"),
                error: get("error").and_then(Value::as_str).unwrap_or_default().to_string(),
                cost_usd,
                cost_known,
            };
        }
        let texts = |v: Option<&Value>| -> Vec<String> {
            v.and_then(Value::as_array).map(|items| items.iter().filter_map(|i| i.as_str().map(str::to_string)).collect()).unwrap_or_default()
        };
        let findings = get("findings")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .map(|item| {
                        let f = &item["finding"];
                        let j = &item["judgement"];
                        Judged {
                            finding: Finding {
                                file: f["file"].as_str().unwrap_or_default().to_string(),
                                line: f["line"].as_f64(),
                                severity: f["severity"].as_str().unwrap_or_default().to_string(),
                                summary: f["summary"].as_str().unwrap_or_default().to_string(),
                                failure_scenario: f["failure_scenario"].as_str().unwrap_or_default().to_string(),
                                fresh: false,
                            },
                            judgement: Judgement {
                                matched_expected: j["matched_expected"]
                                    .as_array()
                                    .map(|n| n.iter().filter_map(Value::as_f64).map(|n| n as usize).collect())
                                    .unwrap_or_default(),
                                label: j["label"].as_str().map(str::to_string),
                                reason: j["reason"].as_str().unwrap_or_default().to_string(),
                            },
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        Review::Done {
            rep: usize_of("rep"),
            attempts: usize_of("attempts"),
            model: get("model").and_then(Value::as_str).unwrap_or_default().to_string(),
            rules: get("rules").map(|rules| Rules { read: texts(rules.get("read")), warning: rules["warning"].as_str().unwrap_or_default().to_string() }),
            cost_usd,
            cost_known,
            findings,
            missed: get("missed")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .map(|m| Missed { expected: m["expected"].as_f64().unwrap_or(0.0) as usize, why: m["why"].as_str().unwrap_or_default().to_string() })
                        .collect()
                })
                .unwrap_or_default(),
            notes: texts(get("notes")),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CaseRun {
    pub(crate) case: Case,
    pub(crate) reviews: Vec<Review>,
}

impl CaseRun {
    pub(crate) fn value(&self) -> Value {
        serde_json::json!({"case": self.case.value(), "reviews": self.reviews.iter().map(Review::value).collect::<Vec<_>>()})
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Margin {
    pub(crate) low: f64,
    pub(crate) high: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Score {
    pub(crate) cases: usize,
    pub(crate) unscored_cases: Vec<String>,
    pub(crate) caught: usize,
    pub(crate) expected: usize,
    pub(crate) nit_only: usize,
    pub(crate) margin: Option<Margin>,
    pub(crate) control_reviews: usize,
    pub(crate) noise: Option<f64>,
    pub(crate) real: usize,
    pub(crate) important: usize,
    pub(crate) not_worth_raising: usize,
    pub(crate) unlabelled_important: usize,
    pub(crate) comments: Option<f64>,
}

impl Score {
    pub(crate) fn value(&self) -> Value {
        let opt = |v: Option<f64>| v.map_or(Value::Null, num);
        serde_json::json!({
            "cases": self.cases,
            "unscored_cases": self.unscored_cases,
            "recall": {
                "caught": self.caught,
                "expected": self.expected,
                "nit_only": self.nit_only,
                "margin": self.margin.as_ref().map_or(Value::Null, |m| serde_json::json!({"low": num(m.low), "high": num(m.high)})),
            },
            "noise": {
                "control_reviews": self.control_reviews,
                "value": opt(self.noise),
                "real": self.real,
                "important": self.important,
                "not_worth_raising": self.not_worth_raising,
                "unlabelled_important": self.unlabelled_important,
            },
            "comments": {"value": opt(self.comments)},
        })
    }

    fn read(value: &Value) -> Score {
        let n = |v: &Value| v.as_f64().unwrap_or(0.0) as usize;
        Score {
            cases: n(&value["cases"]),
            unscored_cases: value["unscored_cases"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default(),
            caught: n(&value["recall"]["caught"]),
            expected: n(&value["recall"]["expected"]),
            nit_only: n(&value["recall"]["nit_only"]),
            margin: value["recall"]["margin"].as_object().map(|m| Margin {
                low: m.get("low").and_then(Value::as_f64).unwrap_or(0.0),
                high: m.get("high").and_then(Value::as_f64).unwrap_or(0.0),
            }),
            control_reviews: n(&value["noise"]["control_reviews"]),
            noise: value["noise"]["value"].as_f64(),
            real: n(&value["noise"]["real"]),
            important: n(&value["noise"]["important"]),
            not_worth_raising: n(&value["noise"]["not_worth_raising"]),
            unlabelled_important: n(&value["noise"]["unlabelled_important"]),
            comments: value["comments"]["value"].as_f64(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Scores {
    pub(crate) visible: Score,
    pub(crate) test: Option<Score>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Party {
    pub(crate) name: String,
    pub(crate) version: String,
    pub(crate) model: String,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct JudgeInfo {
    pub(crate) version: String,
    pub(crate) model: String,
    pub(crate) effort: String,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RuleFile {
    pub(crate) path: String,
    pub(crate) text: String,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RunResult {
    pub(crate) run: String,
    pub(crate) partial: bool,
    pub(crate) stopped: Option<String>,
    pub(crate) reviewer: Party,
    pub(crate) judge: JudgeInfo,
    pub(crate) reps: usize,
    pub(crate) level: String,
    pub(crate) max_findings: MaxFindings,
    pub(crate) review_md: Option<String>,
    pub(crate) review_md_files: Vec<RuleFile>,
    pub(crate) set_cases: usize,
    pub(crate) cases_sha256: String,
    pub(crate) cost_usd: f64,
    pub(crate) reviews_without_cost: usize,
    pub(crate) scores: Scores,
    pub(crate) cases: Vec<CaseRun>,
}

impl RunResult {
    pub(crate) fn value(&self) -> Value {
        let mut map = Map::new();
        map.insert("version".into(), FORMAT_VERSION.into());
        map.insert("target".into(), TARGET.into());
        map.insert("run".into(), self.run.clone().into());
        map.insert("partial".into(), self.partial.into());
        map.insert("stopped".into(), self.stopped.clone().map_or(Value::Null, Value::from));
        map.insert("reviewer".into(), serde_json::json!({"name": self.reviewer.name, "version": self.reviewer.version, "model": self.reviewer.model}));
        map.insert("judge".into(), serde_json::json!({"version": self.judge.version, "model": self.judge.model, "effort": self.judge.effort}));
        map.insert("reps".into(), self.reps.into());
        map.insert("level".into(), self.level.clone().into());
        map.insert("max_findings".into(), self.max_findings.value());
        map.insert("review_md".into(), self.review_md.clone().map_or(Value::Null, Value::from));
        map.insert(
            "review_md_files".into(),
            Value::Array(self.review_md_files.iter().map(|f| serde_json::json!({"path": f.path, "text": f.text})).collect()),
        );
        map.insert("set_cases".into(), self.set_cases.into());
        map.insert("cases_sha256".into(), self.cases_sha256.clone().into());
        map.insert("cost_usd".into(), num(self.cost_usd));
        map.insert("reviews_without_cost".into(), self.reviews_without_cost.into());
        map.insert(
            "scores".into(),
            serde_json::json!({"visible": self.scores.visible.value(), "test": self.scores.test.as_ref().map_or(Value::Null, Score::value)}),
        );
        map.insert("cases".into(), Value::Array(self.cases.iter().map(CaseRun::value).collect()));
        Value::Object(map)
    }

    fn read(value: &Value) -> RunResult {
        let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
        RunResult {
            run: text(&value["run"]),
            partial: value["partial"].as_bool().unwrap_or(false),
            stopped: value["stopped"].as_str().map(str::to_string),
            reviewer: Party { name: text(&value["reviewer"]["name"]), version: text(&value["reviewer"]["version"]), model: text(&value["reviewer"]["model"]) },
            judge: JudgeInfo { version: text(&value["judge"]["version"]), model: text(&value["judge"]["model"]), effort: text(&value["judge"]["effort"]) },
            reps: value["reps"].as_f64().unwrap_or(1.0) as usize,
            level: text(&value["level"]),
            max_findings: MaxFindings::read(&value["max_findings"]),
            review_md: value["review_md"].as_str().map(str::to_string),
            review_md_files: value["review_md_files"]
                .as_array()
                .map(|files| files.iter().map(|f| RuleFile { path: text(&f["path"]), text: text(&f["text"]) }).collect())
                .unwrap_or_default(),
            set_cases: value["set_cases"].as_f64().unwrap_or(0.0) as usize,
            cases_sha256: text(&value["cases_sha256"]),
            cost_usd: value["cost_usd"].as_f64().unwrap_or(0.0),
            reviews_without_cost: value["reviews_without_cost"].as_f64().unwrap_or(0.0) as usize,
            scores: Scores { visible: Score::read(&value["scores"]["visible"]), test: value["scores"]["test"].is_object().then(|| Score::read(&value["scores"]["test"])) },
            cases: value["cases"]
                .as_array()
                .map(|cases| {
                    cases
                        .iter()
                        .map(|c| CaseRun {
                            case: Case::read(&c["case"]),
                            reviews: c["reviews"].as_array().map(|r| r.iter().map(Review::read).collect()).unwrap_or_default(),
                        })
                        .collect()
                })
                .unwrap_or_default(),
        }
    }
}

pub(crate) fn read_result(text: &str, run: &str) -> Result<RunResult, Vec<String>> {
    let place = format!("{RESULTS_DIR}/{run}/{RESULT_FILE}");
    let doc: Option<Value> = serde_json::from_str(text).ok();
    let Some(doc) = doc.filter(Value::is_object) else {
        return Err(vec![format!("{place}: is not a JSON object")]);
    };
    if let Some(problem) = version_problem(doc.get("version")) {
        return Err(vec![format!("{place}: {problem}")]);
    }
    match result_schema().parse(&doc) {
        Ok(value) => Ok(RunResult::read(&value)),
        Err(issues) => Err(dedupe(issues.iter().map(|issue| format!("{place}: {} is missing or has the wrong form", path_text(&issue.path))))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "1111111111111111111111111111111111111111";
    const B: &str = "2222222222222222222222222222222222222222";

    #[test]
    fn config_defaults_and_messages() {
        let config = read_config("version: 1\n").unwrap();
        assert_eq!((config.reps, config.level.as_str(), config.max_findings.clone()), (3, "high", MaxFindings::Default));
        assert_eq!(read_config("version: x\n").unwrap_err(), vec!["config.yaml: version must be a whole number, such as 1"]);
        assert_eq!(
            read_config("version: 1\nreps: 30\nreview:\n  level: low\n  max_findings: 0\n").unwrap_err(),
            vec![
                "config.yaml: reps must be a whole number from 1 to 20",
                "config.yaml: review.level must be one of medium, high, xhigh, max",
                "config.yaml: review.max_findings must be a whole number above 0, all or default",
            ]
        );
        assert_eq!(read_config("- 1\n").unwrap_err(), vec!["config.yaml: must hold keys and values, such as \"version: 1\""]);
    }

    #[test]
    fn case_messages_name_the_case_and_finding() {
        let text = format!("cases:\n  - name: one\n    base: '{A}'\n    head: '{A}'\n    expected_findings:\n      - file: ../x\n        summary: \"  \"\n  - base: '{A}'\n");
        let errors = read_cases(&text, CASES_FILE).unwrap_err();
        assert_eq!(
            errors,
            vec![
                format!("cases.yaml: case \"one\": expected finding 1: file {PATH_MSG}"),
                "cases.yaml: case \"one\": expected finding 1: summary must not be empty".to_string(),
                "cases.yaml: case 2: name must be text, in quotes if it is all digits".to_string(),
                "cases.yaml: case 2: head must be a full commit SHA, in quotes if it looks like a number".to_string(),
                "cases.yaml: case 2: expected_findings must be a list".to_string(),
            ]
        );
        let good = format!("cases:\n  - name: one\n    base: '{A}'\n    head: '{B}'\n    expected_findings: []\n    extra: 1\n");
        let cases = read_cases(&good, CASES_FILE).unwrap();
        assert!(cases[0].is_control());
        assert_eq!(cases_unknown(&good, &cases), "extra");
    }
}
