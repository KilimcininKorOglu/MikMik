use crate::util::string_enum;
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Focus {
    Trace,
    LastMessage,
    Files,
    MockCalls,
    File { path: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GraderArm {
    WithOnly,
    Both,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ToolMatch {
    pub(crate) tool: String,
    pub(crate) input_match: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RegexMatch {
    Contains,
    NotContains,
    Count(u64),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum GraderKind {
    Regex { target: Focus, pattern: String, flags: String, match_: RegexMatch },
    ToolOrder { before: ToolMatch, after: ToolMatch },
    ToolUsed { tool: String, input_match: Option<String>, min: Option<u64>, max: Option<u64> },
    FileExists { path: String, exists: bool },
    Llm { criteria: String, focus: Focus },
    Baseline { baseline_file: String, criteria: String },
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Grader {
    pub(crate) name: String,
    pub(crate) weight: f64,
    pub(crate) arm: Option<GraderArm>,
    pub(crate) kind: GraderKind,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum OverrideValue {
    Bool(bool),
    String(String),
    Number(f64),
    Null,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Execution {
    pub(crate) prompt: String,
    pub(crate) max_turns: u32,
    pub(crate) timeout_seconds: u32,
    pub(crate) model: Option<String>,
    pub(crate) allowed_tools: Vec<String>,
    pub(crate) disallowed_tools: Option<Vec<String>>,
    pub(crate) artifact_publish: Option<bool>,
    pub(crate) growthbook_overrides: Option<Vec<(String, OverrideValue)>>,
    pub(crate) append_system_prompt: Option<String>,
    pub(crate) env: Vec<(String, String)>,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub(crate) struct Context {
    pub(crate) scaffold_script: Option<String>,
    pub(crate) history_file: Option<String>,
    pub(crate) add_dirs: Vec<String>,
}

string_enum! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum CaseSource {
        CaseYaml = "case_yaml",
        Prose = "prose",
        Mixed = "mixed",
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CaseDef {
    pub(crate) schema_version: String,
    pub(crate) name: String,
    pub(crate) description: Option<String>,
    pub(crate) tags: Vec<String>,
    pub(crate) plugins: Option<Vec<String>>,
    pub(crate) context: Context,
    pub(crate) execution: Execution,
    pub(crate) runs: u32,
    pub(crate) graders: Vec<Grader>,
    pub(crate) expected_outcome: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Case {
    pub(crate) schema_version: String,
    pub(crate) name: String,
    pub(crate) description: Option<String>,
    pub(crate) tags: Vec<String>,
    pub(crate) plugins: Option<Vec<String>>,
    pub(crate) context: Context,
    pub(crate) execution: Execution,
    pub(crate) runs: u32,
    pub(crate) graders: Vec<Grader>,
    pub(crate) expected_outcome: Option<String>,
    pub(crate) case_file: PathBuf,
    pub(crate) case_dir: PathBuf,
    pub(crate) case_source: CaseSource,
    pub(crate) plugin_dirs: Vec<PathBuf>,
    pub(crate) plugin_dirs_under_test: Vec<PathBuf>,
    pub(crate) eval_dir_segments: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LoadError {
    pub(crate) file: PathBuf,
    pub(crate) error: String,
}

use std::path::Path;

use serde_json::{Map, Value};

use super::Refusal;

pub(crate) const TEMPLATE_PROMPT: &str = "TODO: describe what the agent should do";
pub(crate) const TEMPLATE_CRITERIA: &str = "TODO: describe what a successful response looks like";

const SCHEMA_MAJOR: i64 = 1;
const PROSE_SCHEMA_VERSION: &str = "1.1";
pub(crate) const PROSE_CAP: u64 = 1_048_576;
pub(crate) const CASE_YAML_CAP: u64 = 1_048_576;
const GRADER_FILE_CAP: usize = 256;

const TOP_KEYS: [&str; 7] = ["schema_version", "name", "description", "tags", "plugins", "runs", "expected_outcome"];
const EXECUTION_KEYS: [&str; 9] = [
    "model",
    "max_turns",
    "timeout_seconds",
    "allowed_tools",
    "disallowed_tools",
    "artifact_publish",
    "growthbook_overrides",
    "append_system_prompt",
    "env",
];

fn base_name(path: &Path) -> String {
    path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default()
}

pub(crate) fn is_dangling_link(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink())
}

pub(crate) fn read_capped(path: &Path, cap: u64, label: &str) -> Result<Option<Vec<u8>>, Refusal> {
    use std::io::Read;
    use crate::platform::OpenOptionsExt;
    let dir = path.parent().unwrap_or(Path::new("/"));
    let name = base_name(path);
    super::vet_repo_path(dir, &name, label, &[])?;
    let mut file = match std::fs::OpenOptions::new().read(true).custom_flags(crate::platform::O_NONBLOCK).open(path) {
        Ok(file) => file,
        Err(error) => {
            if super::is_missing(&error) {
                if is_dangling_link(path) {
                    return Err(Refusal::new(
                        format!("{name} is a symbolic link whose target does not exist \u{2014} not read"),
                        format!("{label}: dangling symbolic link"),
                    )
                    .with_code(Some("ENOENT".into())));
                }
                return Ok(None);
            }
            let code = super::errno_code(&error);
            return Err(Refusal::new(
                format!("{name} is unreadable ({})", code.as_deref().unwrap_or("unknown error")),
                format!("{label}: unreadable"),
            )
            .with_code(code));
        }
    };
    let meta = file.metadata().map_err(|error| {
        let code = super::errno_code(&error);
        Refusal::new(format!("{name} is unreadable ({})", code.as_deref().unwrap_or("unknown error")), format!("{label}: unreadable"))
            .with_code(code)
    })?;
    if !meta.is_file() {
        return Err(Refusal::new(format!("{name} is not a regular file"), format!("{label}: not a regular file"))
            .with_code(meta.is_dir().then(|| "EISDIR".to_string())));
    }
    let size = meta.len();
    if size > cap {
        return Err(Refusal::new(format!("{name} is {size} bytes (cap: {cap})"), format!("{label}: over size cap")));
    }
    let mut buf = Vec::with_capacity(size as usize + 1);
    let read = (&mut file).take(size + 1).read_to_end(&mut buf).unwrap_or(buf.len());
    if read as u64 != size {
        let got = if read as u64 > size { "more".to_string() } else { read.to_string() };
        return Err(Refusal::new(
            format!("{name} changed while being read (vetted at {size} bytes, read {got}); try again"),
            format!("{label}: changed during read"),
        ));
    }
    Ok(Some(buf))
}

pub(crate) fn read_capped_text(path: &Path, cap: u64, label: &str) -> Result<Option<String>, Refusal> {
    Ok(read_capped(path, cap, label)?.map(|bytes| String::from_utf8_lossy(&bytes).into_owned()))
}

pub(crate) fn parse_yaml(text: &str) -> Result<Value, String> {
    crate::agent_import::yaml::parse(text).map_err(|error| format!("SyntaxError: YAML Parse error: {error}"))
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Frontmatter {
    pub(crate) fm: Map<String, Value>,
    pub(crate) body: String,
    pub(crate) had_frontmatter: bool,
}

pub(crate) fn split_frontmatter(text: &str, path: &Path) -> Result<Frontmatter, Refusal> {
    static OPEN: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"^---\s*\n").expect("frontmatter opener"));
    static BLOCK: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"^---\s*\n((?s:.*?))---\s*\n?").expect("frontmatter block"));
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let name = base_name(path);
    let Some(found) = BLOCK.captures(text) else {
        if OPEN.is_match(text) {
            return Err(Refusal::new(
                format!("{name}: unterminated frontmatter (opening \"---\" with no closing \"---\")"),
                "prose .md: unterminated frontmatter",
            ));
        }
        return Ok(Frontmatter { fm: Map::new(), body: text.to_string(), had_frontmatter: false });
    };
    let whole = found.get(0).map_or(0, |m| m.end());
    let parsed = parse_yaml(found.get(1).map_or("", |m| m.as_str())).map_err(|error| {
        Refusal::new(format!("{name}: invalid YAML frontmatter: {}", error.trim_start_matches("SyntaxError: ")), "prose .md: invalid YAML frontmatter")
    })?;
    match parsed {
        Value::Null => Ok(Frontmatter { fm: Map::new(), body: text[whole..].to_string(), had_frontmatter: true }),
        Value::Object(fm) => Ok(Frontmatter { fm, body: text[whole..].to_string(), had_frontmatter: true }),
        _ => Err(Refusal::new(format!("{name}: frontmatter must be a YAML object"), "prose .md: frontmatter not a YAML object")),
    }
}

fn grader_files(dir: &Path) -> Result<Vec<std::path::PathBuf>, Refusal> {
    let name = base_name(dir);
    let parent = dir.parent().unwrap_or(Path::new("/"));
    let unreadable = |error: &std::io::Error| {
        let code = super::errno_code(error);
        Refusal::new(format!("{name}/ is unreadable ({})", code.as_deref().unwrap_or("unknown error")), "graders/: unreadable")
            .with_code(code)
    };
    super::vet_repo_path(parent, &name, "graders/", &[])?;
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => {
            if super::is_missing(&error) {
                if is_dangling_link(dir) {
                    return Err(Refusal::new(
                        format!("{name}/ is a symbolic link whose target does not exist"),
                        "graders/: dangling symbolic link",
                    ));
                }
                return Ok(Vec::new());
            }
            if super::errno_code(&error).as_deref() == Some("ENOTDIR") {
                return Err(Refusal::new(format!("{name} is not a directory"), "graders/: not a directory"));
            }
            return Err(unreadable(&error));
        }
    };
    let mut markdown = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| unreadable(&error))?;
        if entry.file_name().to_string_lossy().ends_with(".md") {
            markdown.push(entry);
        }
    }
    if markdown.len() > GRADER_FILE_CAP {
        return Err(Refusal::new(
            format!("{name}/ has {} .md entries (cap: {GRADER_FILE_CAP})", markdown.len()),
            "graders/: over file-count cap",
        ));
    }
    let mut files = Vec::new();
    for entry in markdown {
        let path = dir.join(entry.file_name());
        if entry_kind(&entry, &path, EntryKind::Other) != EntryKind::Dir {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EntryKind {
    Dir,
    Symlink,
    File,
    Other,
    Unknown,
}

pub(crate) fn entry_kind(entry: &std::fs::DirEntry, path: &Path, fallback: EntryKind) -> EntryKind {
    let classify = |kind: std::fs::FileType| {
        if kind.is_dir() {
            Some(EntryKind::Dir)
        } else if kind.is_symlink() {
            Some(EntryKind::Symlink)
        } else if kind.is_file() {
            Some(EntryKind::File)
        } else if crate::platform::is_special(&kind) {
            Some(EntryKind::Other)
        } else {
            None
        }
    };
    if let Some(kind) = entry.file_type().ok().and_then(classify) {
        return kind;
    }
    match std::fs::symlink_metadata(path) {
        Ok(meta) => classify(meta.file_type()).unwrap_or(EntryKind::Other),
        Err(_) => fallback,
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Prose {
    top: Map<String, Value>,
    execution: Map<String, Value>,
    graders: Vec<Value>,
    prompt: Option<String>,
}

pub(crate) fn read_prose(dir: &Path) -> Result<Option<Prose>, Refusal> {
    let prompt_path = dir.join("prompt.md");
    let graders_dir = dir.join("graders");
    let prompt = read_capped_text(&prompt_path, PROSE_CAP, "prose .md");
    let files = grader_files(&graders_dir);
    let (prompt, files) = (prompt?, files?);
    if prompt.is_none() && files.is_empty() {
        return Ok(None);
    }
    let mut prose = Prose::default();
    if let Some(text) = prompt {
        let split = split_frontmatter(&text, &prompt_path)?;
        let body = split.body.trim();
        if !body.is_empty() {
            prose.prompt = Some(body.to_string());
        }
        for (key, value) in split.fm {
            if TOP_KEYS.contains(&key.as_str()) {
                prose.top.insert(key, value);
            } else if EXECUTION_KEYS.contains(&key.as_str()) {
                prose.execution.insert(key, value);
            } else {
                let expected: Vec<&str> = TOP_KEYS.iter().chain(EXECUTION_KEYS.iter()).copied().collect();
                return Err(Refusal::new(
                    format!("prompt.md: unknown frontmatter key \"{key}\" (expected one of: {})", expected.join(", ")),
                    "prompt.md: unknown frontmatter key",
                ));
            }
        }
    }
    let mut texts = Vec::with_capacity(files.len());
    for file in &files {
        let Some(text) = read_capped_text(file, PROSE_CAP, "prose .md")? else {
            return Err(Refusal::new(
                format!(
                    "{} vanished from {}/ while being read; try again",
                    base_name(file),
                    base_name(file.parent().unwrap_or(Path::new("/")))
                ),
                "graders/: entry vanished during read",
            ));
        };
        texts.push(text);
    }
    for (file, text) in files.iter().zip(texts) {
        let split = split_frontmatter(&text, file)?;
        if !split.had_frontmatter {
            continue;
        }
        let stem = base_name(file);
        let stem = stem.strip_suffix(".md").unwrap_or(&stem).to_string();
        if !split.fm.get("type").is_some_and(Value::is_string) {
            let relative = file.strip_prefix(dir).unwrap_or(file);
            return Err(Refusal::new(
                format!(
                    "{}: frontmatter must include \"type:\" (regex | tool_order | tool_used | file_exists | llm | baseline)",
                    relative.display()
                ),
                "grader .md: frontmatter missing type",
            ));
        }
        prose.graders.push(grader_from_prose(&stem, split.fm, split.body.trim()));
    }
    if prose.prompt.is_none() && prose.graders.is_empty() && prose.top.is_empty() && prose.execution.is_empty() {
        return Ok(None);
    }
    Ok(Some(prose))
}

fn grader_from_prose(name: &str, fm: Map<String, Value>, body: &str) -> Value {
    let mut grader = Map::new();
    grader.insert("name".into(), Value::String(name.into()));
    let field = match fm.get("type").and_then(Value::as_str) {
        Some("llm" | "baseline") => Some("criteria"),
        Some("regex") => Some("pattern"),
        _ => None,
    };
    for (key, value) in fm {
        grader.insert(key, value);
    }
    if let Some(field) = field {
        if !grader.contains_key(field) && !body.is_empty() {
            grader.insert(field.into(), Value::String(body.into()));
        }
    }
    Value::Object(grader)
}

pub(crate) fn merge_prose(case_yaml: Option<Map<String, Value>>, prose: Prose, dir: &Path) -> Map<String, Value> {
    let base = case_yaml.unwrap_or_else(|| {
        let mut base = Map::new();
        base.insert("schema_version".into(), Value::String(PROSE_SCHEMA_VERSION.into()));
        base.insert("name".into(), Value::String(base_name(dir)));
        base
    });
    let mut merged = base.clone();
    for (key, value) in prose.top {
        merged.insert(key, value);
    }
    let base_execution = match base.get("execution") {
        Some(Value::Object(map)) => map.clone(),
        _ => Map::new(),
    };
    let base_disallowed = base_execution.get("disallowed_tools").cloned();
    let prose_disallowed = prose.execution.get("disallowed_tools").cloned();
    let mut execution = base_execution;
    for (key, value) in prose.execution {
        execution.insert(key, value);
    }
    if base_disallowed.is_some() || prose_disallowed.is_some() {
        let joined = match (base_disallowed, prose_disallowed) {
            (None, prose) => prose,
            (base, None) => base,
            (Some(Value::Array(mut base)), Some(Value::Array(prose))) => {
                base.extend(prose);
                Some(Value::Array(base))
            }
            (Some(Value::Array(_)), Some(prose)) => Some(prose),
            (Some(base), Some(_)) => Some(base),
        };
        if let Some(joined) = joined {
            execution.insert("disallowed_tools".into(), joined);
        }
    }
    if let Some(prompt) = prose.prompt {
        execution.insert("prompt".into(), Value::String(prompt));
    }
    merged.insert("execution".into(), Value::Object(execution));
    if !prose.graders.is_empty() {
        let mut graders = match base.get("graders") {
            Some(Value::Array(items)) => items.clone(),
            _ => Vec::new(),
        };
        graders.extend(prose.graders);
        merged.insert("graders".into(), Value::Array(graders));
    }
    merged
}

pub(crate) fn read_case_yaml(path: &Path) -> Result<Option<Map<String, Value>>, Refusal> {
    let Some(text) = read_capped_text(path, CASE_YAML_CAP, "case.yaml")? else { return Ok(None) };
    let parsed = parse_yaml(&text)
        .map_err(|error| Refusal::new(format!("YAML parse failed: {error}"), "case.yaml: YAML parse failed"))?;
    match parsed {
        Value::Null => Ok(None),
        Value::Object(map) => Ok(Some(map)),
        _ => Err(Refusal::plain("case.yaml must be a YAML object")),
    }
}

fn parse_int(text: &str) -> Option<i64> {
    let trimmed = text.trim_start();
    let (negative, digits) = match trimmed.as_bytes().first() {
        Some(b'-') => (true, &trimmed[1..]),
        Some(b'+') => (false, &trimmed[1..]),
        _ => (false, trimmed),
    };
    let end = digits.bytes().take_while(u8::is_ascii_digit).count();
    if end == 0 {
        return None;
    }
    let value: i64 = digits[..end].parse().unwrap_or(i64::MAX);
    Some(if negative { -value } else { value })
}

pub(crate) fn validate(case: &Map<String, Value>) -> Result<CaseDef, String> {
    let Some(version) = case.get("schema_version").and_then(Value::as_str) else {
        return Err("missing required field schema_version (e.g. \"1.0\")".into());
    };
    let major = version.split('.').next().unwrap_or(version);
    let Some(major) = parse_int(major) else {
        return Err(format!("schema_version \"{version}\" is not a valid version string"));
    };
    if major > SCHEMA_MAJOR {
        return Err(format!(
            "schema_version \"{version}\" requires a newer Claude Code (this binary supports up to {SCHEMA_MAJOR}.x)"
        ));
    }
    let mut issues = Issues::default();
    let parsed = schema::case().read(&Value::Object(case.clone()), &mut issues);
    if !issues.list.is_empty() {
        let lines: Vec<String> = issues
            .list
            .iter()
            .map(|(path, message)| {
                let joined = path.join(".");
                format!("  {}: {message}", if joined.is_empty() { "(root)" } else { &joined })
            })
            .collect();
        return Err(format!("invalid case.yaml:\n{}", lines.join("\n")));
    }
    let data = parsed.unwrap_or(Value::Null);
    let def = case_def(&data);
    if def.execution.prompt.trim().is_empty() {
        return Err(if def.context.history_file.is_some() {
            "context.history_file requires execution.prompt (the resumed session needs a next turn)".into()
        } else {
            "execution.prompt is required (a prompt.md body, or execution.prompt in case.yaml)".into()
        });
    }
    if def.execution.prompt.contains(TEMPLATE_PROMPT) {
        return Err(format!(
            "the prompt is still the blank `init` template \u{2014} replace the \"{TEMPLATE_PROMPT}\" line with the user prompt to test (in prompt.md, or in execution.prompt if the case is written in case.yaml)"
        ));
    }
    for grader in &def.graders {
        let text = match &grader.kind {
            GraderKind::Llm { criteria, .. } | GraderKind::Baseline { criteria, .. } => criteria.as_str(),
            GraderKind::Regex { pattern, .. } => pattern.as_str(),
            _ => "",
        };
        if text.contains(TEMPLATE_CRITERIA) {
            return Err(format!(
                "grader \"{}\" is still the blank `init` template \u{2014} replace the \"{TEMPLATE_CRITERIA}\" line with concrete pass criteria",
                grader.name
            ));
        }
    }
    Ok(def)
}

#[derive(Default)]
pub(crate) struct Issues {
    path: Vec<String>,
    list: Vec<(Vec<String>, String)>,
}

impl Issues {
    fn push(&mut self, extra: &[&str], message: impl Into<String>) {
        let mut path = self.path.clone();
        path.extend(extra.iter().map(|part| part.to_string()));
        self.list.push((path, message.into()));
    }
}

mod schema {
    use serde_json::{Map, Value};

    use super::Issues;

    fn kind(value: Option<&Value>) -> &'static str {
        match value {
            None => "undefined",
            Some(Value::Null) => "null",
            Some(Value::Bool(_)) => "boolean",
            Some(Value::Number(_)) => "number",
            Some(Value::String(_)) => "string",
            Some(Value::Array(_)) => "array",
            Some(Value::Object(_)) => "object",
        }
    }

    fn type_message(expected: &str, received: &str) -> String {
        if received == "undefined" {
            "Required".into()
        } else {
            format!("Expected {expected}, received {received}")
        }
    }

    fn quoted_list(options: &[&str], separator: &str) -> String {
        options.iter().map(|option| format!("'{option}'")).collect::<Vec<_>>().join(separator)
    }

    fn js_number(value: f64) -> String {
        if value.fract() == 0.0 && value.abs() < 1e21 {
            format!("{}", value as i64)
        } else {
            format!("{value}")
        }
    }

    pub(super) enum StrCheck {
        Min(usize),
        Regex(&'static str, &'static str),
    }

    pub(super) enum NumCheck {
        Int,
        Gt(f64),
        Ge(f64),
        Le(f64),
    }

    pub(super) enum S {
        Str(Vec<StrCheck>),
        ToolName,
        Num(Vec<NumCheck>),
        Bool,
        Null,
        Enum(&'static [&'static str]),
        Literal(&'static str),
        Array(Box<S>, Option<usize>),
        Object(Vec<(&'static str, S)>, bool),
        Record(Box<S>),
        Union(Vec<S>),
        Tagged(&'static str, Vec<S>),
        Optional(Box<S>),
        Default(Box<S>, fn() -> Value),
        UniqueNames(Box<S>),
    }

    pub(super) struct Stopped;

    type Read = Result<Option<Value>, Stopped>;

    impl S {
        pub(super) fn read(&self, value: &Value, issues: &mut Issues) -> Option<Value> {
            self.read_opt(Some(value), issues).ok().flatten()
        }

        fn read_opt(&self, value: Option<&Value>, issues: &mut Issues) -> Read {
            let mismatch = |expected: &str, issues: &mut Issues| -> Read {
                issues.push(&[], type_message(expected, kind(value)));
                Err(Stopped)
            };
            match self {
                S::Str(checks) => {
                    let Some(Value::String(text)) = value else { return mismatch("string", issues) };
                    for check in checks {
                        match check {
                            StrCheck::Min(min) if text.encode_utf16().count() < *min => {
                                issues.push(&[], format!("String must contain at least {min} character(s)"))
                            }
                            StrCheck::Regex(pattern, message) => {
                                let re = regex::Regex::new(pattern).expect("schema regex");
                                if !re.is_match(text) {
                                    issues.push(&[], *message);
                                }
                            }
                            _ => {}
                        }
                    }
                    Ok(Some(Value::String(text.clone())))
                }
                S::ToolName => {
                    let Some(Value::String(text)) = value else { return mismatch("string", issues) };
                    let mut out = Map::new();
                    out.insert("tool".into(), Value::String(text.clone()));
                    Ok(Some(Value::Object(out)))
                }
                S::Num(checks) => {
                    let Some(Value::Number(number)) = value else { return mismatch("number", issues) };
                    let n = number.as_f64().unwrap_or(0.0);
                    for check in checks {
                        match check {
                            NumCheck::Int if n.fract() != 0.0 || !n.is_finite() => {
                                issues.push(&[], type_message("integer", "float"))
                            }
                            NumCheck::Gt(bound) if n <= *bound => {
                                issues.push(&[], format!("Number must be greater than {}", js_number(*bound)))
                            }
                            NumCheck::Ge(bound) if n < *bound => {
                                issues.push(&[], format!("Number must be greater than or equal to {}", js_number(*bound)))
                            }
                            NumCheck::Le(bound) if n > *bound => {
                                issues.push(&[], format!("Number must be less than or equal to {}", js_number(*bound)))
                            }
                            _ => {}
                        }
                    }
                    Ok(Some(Value::Number(number.clone())))
                }
                S::Bool => match value {
                    Some(Value::Bool(flag)) => Ok(Some(Value::Bool(*flag))),
                    _ => mismatch("boolean", issues),
                },
                S::Null => match value {
                    Some(Value::Null) => Ok(Some(Value::Null)),
                    _ => mismatch("null", issues),
                },
                S::Enum(options) => match value {
                    Some(Value::String(text)) if options.contains(&text.as_str()) => Ok(Some(Value::String(text.clone()))),
                    Some(Value::String(text)) => {
                        issues.push(
                            &[],
                            format!("Invalid enum value. Expected {}, received '{text}'", quoted_list(options, " | ")),
                        );
                        Err(Stopped)
                    }
                    _ => mismatch(&quoted_list(options, " | "), issues),
                },
                S::Literal(expected) => match value {
                    Some(Value::String(text)) if text == expected => Ok(Some(Value::String(text.clone()))),
                    _ => {
                        issues.push(&[], format!("Invalid literal value, expected \"{expected}\""));
                        Err(Stopped)
                    }
                },
                S::Array(element, min) => {
                    let Some(Value::Array(items)) = value else { return mismatch("array", issues) };
                    if let Some(min) = min {
                        if items.len() < *min {
                            issues.push(&[], format!("Array must contain at least {min} element(s)"));
                        }
                    }
                    let mut out = Vec::with_capacity(items.len());
                    let mut stopped = false;
                    for (index, item) in items.iter().enumerate() {
                        issues.path.push(index.to_string());
                        let read = element.read_opt(Some(item), issues);
                        issues.path.pop();
                        match read {
                            Ok(read) => out.push(read.unwrap_or(Value::Null)),
                            Err(Stopped) => stopped = true,
                        }
                    }
                    if stopped { Err(Stopped) } else { Ok(Some(Value::Array(out))) }
                }
                S::Object(shape, strict) => {
                    let Some(Value::Object(map)) = value else { return mismatch("object", issues) };
                    let mut out = Map::new();
                    let mut stopped = false;
                    for (key, field) in shape {
                        issues.path.push(key.to_string());
                        let read = field.read_opt(map.get(*key), issues);
                        issues.path.pop();
                        match read {
                            Ok(Some(read)) => {
                                out.insert(key.to_string(), read);
                            }
                            Ok(None) => {}
                            Err(Stopped) => stopped = true,
                        }
                    }
                    if *strict {
                        let unknown: Vec<&str> =
                            map.keys().filter(|key| !shape.iter().any(|(name, _)| *name == key.as_str())).map(String::as_str).collect();
                        if !unknown.is_empty() {
                            issues.push(&[], format!("Unrecognized key(s) in object: {}", quoted_list(&unknown, ", ")));
                        }
                    }
                    if stopped { Err(Stopped) } else { Ok(Some(Value::Object(out))) }
                }
                S::Record(element) => {
                    let Some(Value::Object(map)) = value else { return mismatch("object", issues) };
                    let mut out = Map::new();
                    let mut stopped = false;
                    for (key, item) in map {
                        issues.path.push(key.clone());
                        let read = element.read_opt(Some(item), issues);
                        issues.path.pop();
                        match read {
                            Ok(read) if !stopped => {
                                out.insert(key.clone(), read.unwrap_or(Value::Null));
                            }
                            Ok(_) => {}
                            Err(Stopped) => stopped = true,
                        }
                    }
                    if stopped { Err(Stopped) } else { Ok(Some(Value::Object(out))) }
                }
                S::Union(options) => {
                    let mut fallback: Option<(Option<Value>, Issues)> = None;
                    for option in options {
                        let mut own = Issues { path: issues.path.clone(), list: Vec::new() };
                        let read = option.read_opt(value, &mut own);
                        if own.list.is_empty() {
                            return read;
                        }
                        if let Ok(read) = read {
                            if fallback.is_none() {
                                fallback = Some((read, own));
                            }
                        }
                    }
                    if let Some((read, own)) = fallback {
                        issues.list.extend(own.list);
                        return Ok(read);
                    }
                    issues.push(&[], "Invalid input");
                    Err(Stopped)
                }
                S::Tagged(tag, options) => {
                    let Some(Value::Object(map)) = value else { return mismatch("object", issues) };
                    let wanted = map.get(*tag);
                    for option in options {
                        let S::Object(shape, _) = option else { continue };
                        let matches = shape.iter().any(|(name, field)| {
                            name == tag && matches!((field, wanted), (S::Literal(lit), Some(Value::String(text))) if lit == text)
                        });
                        if matches {
                            return option.read_opt(value, issues);
                        }
                    }
                    let tags: Vec<&str> = options
                        .iter()
                        .filter_map(|option| match option {
                            S::Object(shape, _) => shape.iter().find_map(|(name, field)| match field {
                                S::Literal(lit) if name == tag => Some(*lit),
                                _ => None,
                            }),
                            _ => None,
                        })
                        .collect();
                    issues.push(&[*tag], format!("Invalid discriminator value. Expected {}", quoted_list(&tags, " | ")));
                    Err(Stopped)
                }
                S::Optional(inner) => match value {
                    None => Ok(None),
                    Some(value) => inner.read_opt(Some(value), issues),
                },
                S::Default(inner, fallback) => match value {
                    None => inner.read_opt(Some(&fallback()), issues),
                    Some(value) => inner.read_opt(Some(value), issues),
                },
                S::UniqueNames(inner) => {
                    let read = inner.read_opt(value, issues)?;
                    let mut seen = std::collections::HashSet::new();
                    if let Some(Value::Array(items)) = &read {
                        for item in items {
                            let name = item.get("name").and_then(Value::as_str).unwrap_or_default();
                            if !seen.insert(name.to_string()) {
                                issues.push(&[], format!("duplicate grader name \"{name}\""));
                            }
                        }
                    }
                    Ok(read)
                }
            }
        }
    }

    fn string() -> S {
        S::Str(Vec::new())
    }

    fn opt(inner: S) -> S {
        S::Optional(Box::new(inner))
    }

    fn weight() -> S {
        S::Default(Box::new(S::Num(vec![NumCheck::Gt(0.0)])), || Value::from(1))
    }

    fn arm() -> S {
        opt(S::Enum(&["with-only", "both"]))
    }

    fn focus() -> S {
        S::Union(vec![
            S::Enum(&["trace", "last_message", "files", "mock_calls"]),
            S::Tagged("source", vec![S::Object(vec![("source", S::Literal("file")), ("path", string())], true)]),
        ])
    }

    fn default_focus() -> S {
        S::Default(Box::new(focus()), || Value::String("last_message".into()))
    }

    fn tool_ref() -> S {
        S::Union(vec![S::ToolName, S::Object(vec![("tool", string()), ("input_match", opt(string()))], true)])
    }

    fn count() -> S {
        opt(S::Num(vec![NumCheck::Int, NumCheck::Ge(0.0)]))
    }

    fn grader() -> S {
        S::Tagged(
            "type",
            vec![
                S::Object(
                    vec![
                        ("type", S::Literal("regex")),
                        ("name", string()),
                        ("target", default_focus()),
                        ("pattern", string()),
                        (
                            "flags",
                            S::Default(
                                Box::new(S::Str(vec![StrCheck::Regex(
                                    r"^[dgimsuvy]*$",
                                    "must be JS RegExp flags (d g i m s u v y)",
                                )])),
                                || Value::String(String::new()),
                            ),
                        ),
                        (
                            "match",
                            S::Default(
                                Box::new(S::Union(vec![
                                    S::Enum(&["contains", "not_contains"]),
                                    S::Str(vec![StrCheck::Regex(r"^count:\d+$", "must be contains | not_contains | count:N")]),
                                ])),
                                || Value::String("contains".into()),
                            ),
                        ),
                        ("weight", weight()),
                        ("arm", arm()),
                    ],
                    true,
                ),
                S::Object(
                    vec![
                        ("type", S::Literal("tool_order")),
                        ("name", string()),
                        ("before", tool_ref()),
                        ("after", tool_ref()),
                        ("weight", weight()),
                        ("arm", arm()),
                    ],
                    true,
                ),
                S::Object(
                    vec![
                        ("type", S::Literal("tool_used")),
                        ("name", string()),
                        ("tool", string()),
                        ("input_match", opt(string())),
                        ("min", count()),
                        ("max", count()),
                        ("weight", weight()),
                        ("arm", arm()),
                    ],
                    true,
                ),
                S::Object(
                    vec![
                        ("type", S::Literal("file_exists")),
                        ("name", string()),
                        ("path", string()),
                        ("exists", S::Default(Box::new(S::Bool), || Value::Bool(true))),
                        ("weight", weight()),
                        ("arm", arm()),
                    ],
                    true,
                ),
                S::Object(
                    vec![
                        ("type", S::Literal("llm")),
                        ("name", string()),
                        ("criteria", string()),
                        ("focus", default_focus()),
                        ("weight", weight()),
                        ("arm", arm()),
                    ],
                    true,
                ),
                S::Object(
                    vec![
                        ("type", S::Literal("baseline")),
                        ("name", string()),
                        ("baseline_file", string()),
                        ("criteria", string()),
                        ("weight", weight()),
                        ("arm", arm()),
                    ],
                    true,
                ),
            ],
        )
    }

    fn strings() -> S {
        S::Array(Box::new(string()), None)
    }

    fn strings_default() -> S {
        S::Default(Box::new(strings()), || Value::Array(Vec::new()))
    }

    pub(super) fn case() -> S {
        S::Object(
            vec![
                ("schema_version", string()),
                ("name", S::Str(vec![StrCheck::Min(1)])),
                ("description", opt(string())),
                ("tags", strings_default()),
                ("plugins", opt(strings())),
                (
                    "context",
                    S::Default(
                        Box::new(S::Object(
                            vec![
                                ("scaffold_script", opt(string())),
                                ("history_file", opt(string())),
                                ("add_dirs", strings_default()),
                            ],
                            false,
                        )),
                        || serde_json::json!({ "add_dirs": [] }),
                    ),
                ),
                (
                    "execution",
                    S::Object(
                        vec![
                            ("prompt", opt(string())),
                            (
                                "max_turns",
                                S::Default(
                                    Box::new(S::Num(vec![NumCheck::Int, NumCheck::Gt(0.0), NumCheck::Le(200.0)])),
                                    || Value::from(10),
                                ),
                            ),
                            (
                                "timeout_seconds",
                                S::Default(
                                    Box::new(S::Num(vec![NumCheck::Int, NumCheck::Gt(0.0), NumCheck::Le(3600.0)])),
                                    || Value::from(300),
                                ),
                            ),
                            ("model", opt(string())),
                            ("allowed_tools", strings_default()),
                            ("disallowed_tools", opt(strings())),
                            ("artifact_publish", opt(S::Bool)),
                            (
                                "growthbook_overrides",
                                opt(S::Record(Box::new(S::Union(vec![S::Bool, string(), S::Num(Vec::new()), S::Null])))),
                            ),
                            ("append_system_prompt", opt(string())),
                            ("env", S::Default(Box::new(S::Record(Box::new(string()))), || Value::Object(Map::new()))),
                        ],
                        false,
                    ),
                ),
                (
                    "runs",
                    S::Default(Box::new(S::Num(vec![NumCheck::Int, NumCheck::Gt(0.0), NumCheck::Le(50.0)])), || Value::from(3)),
                ),
                ("graders", S::UniqueNames(Box::new(S::Array(Box::new(grader()), Some(1))))),
                ("expected_outcome", opt(string())),
            ],
            false,
        )
    }
}

fn text_of(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_string)
}

fn strings_of(value: &Value, key: &str) -> Option<Vec<String>> {
    value.get(key).and_then(Value::as_array).map(|items| items.iter().filter_map(Value::as_str).map(str::to_string).collect())
}

fn focus_of(value: Option<&Value>) -> Focus {
    match value {
        Some(Value::String(name)) => match name.as_str() {
            "trace" => Focus::Trace,
            "files" => Focus::Files,
            "mock_calls" => Focus::MockCalls,
            _ => Focus::LastMessage,
        },
        Some(Value::Object(map)) => Focus::File { path: map.get("path").and_then(Value::as_str).unwrap_or_default().to_string() },
        _ => Focus::LastMessage,
    }
}

fn tool_match_of(value: Option<&Value>) -> ToolMatch {
    ToolMatch {
        tool: value.and_then(|v| v.get("tool")).and_then(Value::as_str).unwrap_or_default().to_string(),
        input_match: value.and_then(|v| v.get("input_match")).and_then(Value::as_str).map(str::to_string),
    }
}

fn grader_of(value: &Value) -> Grader {
    let kind = match value.get("type").and_then(Value::as_str).unwrap_or_default() {
        "regex" => GraderKind::Regex {
            target: focus_of(value.get("target")),
            pattern: text_of(value, "pattern").unwrap_or_default(),
            flags: text_of(value, "flags").unwrap_or_default(),
            match_: match value.get("match").and_then(Value::as_str).unwrap_or("contains") {
                "not_contains" => RegexMatch::NotContains,
                text => match text.strip_prefix("count:") {
                    Some(n) => RegexMatch::Count(n.parse().unwrap_or(u64::MAX)),
                    None => RegexMatch::Contains,
                },
            },
        },
        "tool_order" => GraderKind::ToolOrder { before: tool_match_of(value.get("before")), after: tool_match_of(value.get("after")) },
        "tool_used" => GraderKind::ToolUsed {
            tool: text_of(value, "tool").unwrap_or_default(),
            input_match: text_of(value, "input_match"),
            min: value.get("min").and_then(Value::as_f64).map(|n| n as u64),
            max: value.get("max").and_then(Value::as_f64).map(|n| n as u64),
        },
        "file_exists" => GraderKind::FileExists {
            path: text_of(value, "path").unwrap_or_default(),
            exists: value.get("exists").and_then(Value::as_bool).unwrap_or(true),
        },
        "llm" => GraderKind::Llm { criteria: text_of(value, "criteria").unwrap_or_default(), focus: focus_of(value.get("focus")) },
        _ => GraderKind::Baseline {
            baseline_file: text_of(value, "baseline_file").unwrap_or_default(),
            criteria: text_of(value, "criteria").unwrap_or_default(),
        },
    };
    Grader {
        name: text_of(value, "name").unwrap_or_default(),
        weight: value.get("weight").and_then(Value::as_f64).unwrap_or(1.0),
        arm: match value.get("arm").and_then(Value::as_str) {
            Some("with-only") => Some(GraderArm::WithOnly),
            Some("both") => Some(GraderArm::Both),
            _ => None,
        },
        kind,
    }
}

fn case_def(data: &Value) -> CaseDef {
    let execution = data.get("execution").cloned().unwrap_or(Value::Null);
    let context = data.get("context").cloned().unwrap_or(Value::Null);
    let pairs = |value: Option<&Value>| -> Vec<(String, Value)> {
        value.and_then(Value::as_object).map(|map| map.iter().map(|(k, v)| (k.clone(), v.clone())).collect()).unwrap_or_default()
    };
    CaseDef {
        schema_version: text_of(data, "schema_version").unwrap_or_default(),
        name: text_of(data, "name").unwrap_or_default(),
        description: text_of(data, "description"),
        tags: strings_of(data, "tags").unwrap_or_default(),
        plugins: strings_of(data, "plugins"),
        context: Context {
            scaffold_script: text_of(&context, "scaffold_script"),
            history_file: text_of(&context, "history_file"),
            add_dirs: strings_of(&context, "add_dirs").unwrap_or_default(),
        },
        execution: Execution {
            prompt: text_of(&execution, "prompt").unwrap_or_default(),
            max_turns: execution.get("max_turns").and_then(Value::as_f64).unwrap_or(10.0) as u32,
            timeout_seconds: execution.get("timeout_seconds").and_then(Value::as_f64).unwrap_or(300.0) as u32,
            model: text_of(&execution, "model"),
            allowed_tools: strings_of(&execution, "allowed_tools").unwrap_or_default(),
            disallowed_tools: strings_of(&execution, "disallowed_tools"),
            artifact_publish: execution.get("artifact_publish").and_then(Value::as_bool),
            growthbook_overrides: execution.get("growthbook_overrides").map(|value| {
                pairs(Some(value))
                    .into_iter()
                    .map(|(key, value)| {
                        let value = match value {
                            Value::Bool(flag) => OverrideValue::Bool(flag),
                            Value::String(text) => OverrideValue::String(text),
                            Value::Number(n) => OverrideValue::Number(n.as_f64().unwrap_or(0.0)),
                            _ => OverrideValue::Null,
                        };
                        (key, value)
                    })
                    .collect()
            }),
            append_system_prompt: text_of(&execution, "append_system_prompt"),
            env: pairs(execution.get("env"))
                .into_iter()
                .map(|(key, value)| (key, value.as_str().unwrap_or_default().to_string()))
                .collect(),
        },
        runs: data.get("runs").and_then(Value::as_f64).unwrap_or(3.0) as u32,
        graders: data.get("graders").and_then(Value::as_array).map(|items| items.iter().map(grader_of).collect()).unwrap_or_default(),
        expected_outcome: text_of(data, "expected_outcome"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("evala-case-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        crate::platform::canonicalize(&dir).unwrap()
    }

    fn object(yaml: &str) -> Map<String, Value> {
        match parse_yaml(yaml).unwrap() {
            Value::Object(map) => map,
            other => panic!("not an object: {other:?}"),
        }
    }

    #[test]
    fn version_gates_come_before_the_schema() {
        assert_eq!(validate(&object("name: x")).unwrap_err(), "missing required field schema_version (e.g. \"1.0\")");
        assert_eq!(
            validate(&object("schema_version: v1\nname: x")).unwrap_err(),
            "schema_version \"v1\" is not a valid version string"
        );
        assert_eq!(
            validate(&object("schema_version: \"2.0\"\nname: x")).unwrap_err(),
            "schema_version \"2.0\" requires a newer Claude Code (this binary supports up to 1.x)"
        );
    }

    #[test]
    fn schema_issues_are_listed_with_their_paths() {
        let error = validate(&object(
            "schema_version: \"1.0\"\nname: \"\"\nruns: 60\nexecution:\n  prompt: hi\n  max_turns: 1.5\ngraders:\n  - type: regex\n    name: a\n    pattern: x\n    flags: q\n    extra: 1\n  - type: nope\n    name: b\n",
        ))
        .unwrap_err();
        assert_eq!(
            error,
            "invalid case.yaml:\n  name: String must contain at least 1 character(s)\n  execution.max_turns: Expected integer, received float\n  runs: Number must be less than or equal to 50\n  graders.0.flags: must be JS RegExp flags (d g i m s u v y)\n  graders.0: Unrecognized key(s) in object: 'extra'\n  graders.1.type: Invalid discriminator value. Expected 'regex' | 'tool_order' | 'tool_used' | 'file_exists' | 'llm' | 'baseline'"
        );
        let error = validate(&object("schema_version: \"1\"\nname: x\nexecution: {prompt: hi}\ngraders: []\n")).unwrap_err();
        assert_eq!(error, "invalid case.yaml:\n  graders: Array must contain at least 1 element(s)");
        let error = validate(&object("schema_version: \"1\"\nname: x\ngraders: [{type: llm, name: a, criteria: c}]\n")).unwrap_err();
        assert_eq!(error, "invalid case.yaml:\n  execution: Required");
    }

    #[test]
    fn duplicate_grader_names_and_template_text_are_refused() {
        let error = validate(&object(
            "schema_version: \"1\"\nname: x\nexecution: {prompt: hi}\ngraders:\n  - {type: llm, name: a, criteria: c}\n  - {type: file_exists, name: a, path: out.txt}\n",
        ))
        .unwrap_err();
        assert_eq!(error, "invalid case.yaml:\n  graders: duplicate grader name \"a\"");
        let error = validate(&object(&format!(
            "schema_version: \"1\"\nname: x\nexecution: {{prompt: \"{TEMPLATE_PROMPT}\"}}\ngraders: [{{type: llm, name: a, criteria: c}}]\n"
        )))
        .unwrap_err();
        assert!(error.starts_with("the prompt is still the blank `init` template"), "{error}");
        let error = validate(&object(&format!(
            "schema_version: \"1\"\nname: x\nexecution: {{prompt: hi}}\ngraders: [{{type: llm, name: crit, criteria: \"{TEMPLATE_CRITERIA}\"}}]\n"
        )))
        .unwrap_err();
        assert!(error.starts_with("grader \"crit\" is still the blank `init` template"), "{error}");
    }

    #[test]
    fn defaults_fill_the_typed_case() {
        let def = validate(&object(
            "schema_version: \"1.0\"\nname: x\nexecution:\n  prompt: hi\n  env: {EVAL_B: \"2\", EVAL_A: \"1\"}\ngraders:\n  - {type: regex, name: r, pattern: hello, match: \"count:2\"}\n  - {type: tool_order, name: o, before: Read, after: {tool: Write, input_match: x}}\n",
        ))
        .unwrap();
        assert_eq!(def.runs, 3);
        assert_eq!(def.execution.max_turns, 10);
        assert_eq!(def.execution.timeout_seconds, 300);
        assert_eq!(def.execution.env, vec![("EVAL_B".to_string(), "2".to_string()), ("EVAL_A".to_string(), "1".to_string())]);
        assert_eq!(
            def.graders[0].kind,
            GraderKind::Regex { target: Focus::LastMessage, pattern: "hello".into(), flags: String::new(), match_: RegexMatch::Count(2) }
        );
        assert_eq!(
            def.graders[1].kind,
            GraderKind::ToolOrder {
                before: ToolMatch { tool: "Read".into(), input_match: None },
                after: ToolMatch { tool: "Write".into(), input_match: Some("x".into()) },
            }
        );
        assert_eq!(def.graders[0].weight, 1.0);
    }

    #[test]
    fn a_bad_match_spelling_reports_the_string_branch() {
        let error = validate(&object(
            "schema_version: \"1\"\nname: x\nexecution: {prompt: hi}\ngraders: [{type: regex, name: r, pattern: p, match: \"count:x\"}]\n",
        ))
        .unwrap_err();
        assert_eq!(error, "invalid case.yaml:\n  graders.0.match: must be contains | not_contains | count:N");
    }

    #[test]
    fn prose_cases_merge_over_case_yaml() {
        let dir = scratch("prose");
        std::fs::write(dir.join("prompt.md"), "---\nmax_turns: 4\ntags: [smoke]\n---\n\n  Say hi.\n").unwrap();
        std::fs::create_dir_all(dir.join("graders")).unwrap();
        std::fs::write(dir.join("graders").join("criteria.md"), "---\ntype: llm\n---\nGreets the user.\n").unwrap();
        std::fs::write(dir.join("graders").join("notes.md"), "no frontmatter, skipped\n").unwrap();
        let prose = read_prose(&dir).unwrap().unwrap();
        let merged = merge_prose(None, prose, &dir);
        let def = validate(&merged).unwrap();
        assert_eq!(def.schema_version, "1.1");
        assert_eq!(def.name, base_name(&dir));
        assert_eq!(def.execution.prompt, "Say hi.");
        assert_eq!(def.execution.max_turns, 4);
        assert_eq!(def.tags, vec!["smoke".to_string()]);
        assert_eq!(def.graders.len(), 1);
        assert_eq!(def.graders[0].name, "criteria");
        assert_eq!(def.graders[0].kind, GraderKind::Llm { criteria: "Greets the user.".into(), focus: Focus::LastMessage });
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn prose_errors_name_the_file() {
        let dir = scratch("prose-errors");
        std::fs::write(dir.join("prompt.md"), "---\nmax_turns: 4\nSay hi.\n").unwrap();
        let error = read_prose(&dir).unwrap_err();
        assert_eq!(error.message, "prompt.md: unterminated frontmatter (opening \"---\" with no closing \"---\")");
        std::fs::write(dir.join("prompt.md"), "---\nbogus: 1\n---\nSay hi.\n").unwrap();
        let error = read_prose(&dir).unwrap_err();
        assert!(error.message.starts_with("prompt.md: unknown frontmatter key \"bogus\" (expected one of: schema_version, name,"), "{}", error.message);
        std::fs::write(dir.join("prompt.md"), "Say hi.\n").unwrap();
        std::fs::create_dir_all(dir.join("graders")).unwrap();
        std::fs::write(dir.join("graders").join("g.md"), "---\nweight: 1\n---\nbody\n").unwrap();
        let error = read_prose(&dir).unwrap_err();
        assert_eq!(
            error.message,
            format!("graders{}g.md: frontmatter must include \"type:\" (regex | tool_order | tool_used | file_exists | llm | baseline)", std::path::MAIN_SEPARATOR)
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn capped_reads_refuse_dangling_links_and_oversize_files() {
        let dir = scratch("capped");
        crate::platform::symlink(dir.join("missing"), dir.join("link.md")).unwrap();
        let error = read_capped(&dir.join("link.md"), 10, "prose .md").unwrap_err();
        assert_eq!(error.message, "link.md is a symbolic link whose target does not exist \u{2014} not read");
        assert_eq!(read_capped(&dir.join("absent.md"), 10, "prose .md").unwrap(), None);
        std::fs::write(dir.join("big.md"), "x".repeat(11)).unwrap();
        assert_eq!(read_capped(&dir.join("big.md"), 10, "prose .md").unwrap_err().message, "big.md is 11 bytes (cap: 10)");
        std::fs::create_dir_all(dir.join("dir.md")).unwrap();
        let error = read_capped(&dir.join("dir.md"), 10, "prose .md").unwrap_err();
        assert_eq!((error.message.as_str(), error.code.as_deref()), ("dir.md is not a regular file", Some("EISDIR")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn case_yaml_must_be_an_object() {
        let dir = scratch("yaml");
        std::fs::write(dir.join("case.yaml"), "- a\n- b\n").unwrap();
        assert_eq!(read_case_yaml(&dir.join("case.yaml")).unwrap_err(), Refusal::plain("case.yaml must be a YAML object"));
        std::fs::write(dir.join("case.yaml"), "").unwrap();
        assert_eq!(read_case_yaml(&dir.join("case.yaml")).unwrap(), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
