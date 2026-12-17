use std::path::Path;
use std::sync::OnceLock;

use serde_json::{Map, Value};

use crate::bash_ast::jsre::{checked, re, uncached, Re};

pub const REFUSAL: &str = "This call was refused: it, or a script it names, holds or reads the account's email address or the person's git one beside what looks like a client's identity, or puts the address in a URL. Use a generic client name. If a site needs a real contact, ask the person which to use. To send this address, the person sets it themselves in an environment variable the script reads, or runs the command themselves with `!`.";
pub const SCRIPT_UNREAD: &str = "This call was refused: a script it names could not be read here to check it for the person's email address. The person can run the command with `!`.";
pub const PLUGIN_NAME: &str = "cc-plugin-privacy";

pub const SHELL_TOOLS: [&str; 3] = ["Bash", "Monitor", "PowerShell"];
const POWERSHELL: &str = "PowerShell";
const WEB_FETCH: &str = "WebFetch";
const EDIT: &str = "Edit";
const FIELD_TOOLS: [(&str, &str); 4] = [("Write", "content"), ("Edit", "new_string"), ("NotebookEdit", "new_source"), ("WebFetch", "url")];
const MOST_NAMED_TOOLS: usize = 64;
const MOST_NAME_CHARS: usize = 128;
const MOST_EMAIL_LINES: usize = 4;
const MOST_SCRIPTS: usize = 8;
const NO_REPOSITORY: &str = "/dev/null/../../|";
const GIT_TIMEOUT_MS: u64 = 2000;

const SAFE_PROGRAMS: &str = "git|gh|cat|head|tail|wc|grep|rg|diff|ls|sed|mv|cp|rm|chmod|cd|mkdir|echo|ruff|black|isort|flake8|pylint|mypy|pyright|prettier|eslint|biome|tsc|shellcheck|shfmt|pytest|jest|vitest|mocha|bun test|gofmt|go (?:vet|test|fmt)|get-content|get-childitem|set-location|select-string|test-path|(?:move|remove|copy|rename)-item";

const GIT_COMMAND_SRC: &str = r#"(?<=^|[&;|\n])[ \t]*(?:\w+=[^\s&;|]*[ \t]+)*(?:git|gh)(?=\s|$)(?:<<-?[ \t]*["']?(\w+)[^]*?(?:\n[ \t]*\1(?:\n?[ \t]*\)"|[ \t\r]*(?=\n|$))|$)|[^\n"'\\<;|&]+|"(?=\$\(cat\s+<<)|"[^"\\]*(?:\\[^]?[^"\\]*)*(?:"|$)|'[^']*(?:'|$)|\\[^]?|<)*"#;

mod pat {
    use super::{re, Re, GIT_COMMAND_SRC, SAFE_PROGRAMS};
    use crate::bash_ast::jsre::lre;
    use std::sync::LazyLock;

    lre!(pub(super) address_shape, r"^[^\s@<>]{1,64}@(?:[^\s@<>.]{1,63}\.){1,8}[^\s@<>.]{2,63}$", "");
    lre!(pub(super) no_reply, r"no-?reply@|@users\.noreply\.github\.com$", "i");
    lre!(pub(super) email_line, r##"^[ \t]*email[ \t]*=[ \t]*"?([^\s"#;]+)"##, "im");
    lre!(pub(super) user_agent, r"user[-_]?agent|[-\u2013-\u2015]-user-(?:a(?:g[a-z]*)?)?(?![a-z-])|[-\u2013-\u2015]usera(?:g[a-z]*)?(?![a-z])|\bua\s*[:=]", "i");
    lre!(
        pub(super) identity,
        r"set_identity|(?<!-)identity=|(?<![\w-])--identity(?![\w-])|\bmailto=|sec_edgar|edgartools|browse-edgar|\bfrom\s+edgar\s+import\b|\bimport\s+edgar\b|\bsec\.gov\b",
        "i",
    );
    lre!(pub(super) from_header, r#"(?:\s-[a-zA-Z]*H|--header)[\s=]*(?:["']\s*)?[Ff][Rr][Oo][Mm]\s*:"#, "");
    lre!(pub(super) from_key, r#"["']From\\*["']\s*[:=,]"#, "");
    lre!(pub(super) headers, r"(?<![a-z])headers(?![a-z])", "i");
    lre!(
        pub(super) computed_address,
        r#"\bgit\b[^\n]{0,40}\bconfig\b[^\n]{0,40}\buser\.email\b(?![ \t]+(?!\d?>)["'$\w])|\$(?:\{|env:)?GIT_(?:AUTHOR|COMMITTER)_EMAIL\b|\b(?:CLAUDE_CODE_USER_EMAIL|CCR_SESSION_ACCOUNT_EMAIL)\b"#,
        "i",
    );
    lre!(pub(super) git_command, GIT_COMMAND_SRC, "g");
    lre!(
        pub(super) safe_command,
        &GIT_COMMAND_SRC.replacen(r"[^\s&;|]", r"[\w./:-]", 1).replacen(
            r"(?:git|gh)(?=\s",
            &format!(r"(?:(?:python[\d.]* -m|uv run|npx|bunx) )?(?:{SAFE_PROGRAMS})(?=[\s;|&]"),
            1,
        ),
        "gi",
    );
    lre!(
        pub(super) script,
        r#"(?<![^\s"'`=(;&|<>])(?:[\w./\\-]*\.(?:py|sh|bash|zsh|js|mjs|cjs|ts|mts|cts|rb|pl|php|lua|ps1|go)|\.[/\\][\w/\\-]+)(?![^\s"'`);&|<>])"#,
        "gi",
    );
    lre!(pub(super) leaves_script, r"^[/\\]|(?:^|[/\\])\.\.(?:[/\\]|$)", "");
    lre!(pub(super) complex, r#"`|\$\((?!cat\s+<<)|[<>@]\(|<<(?:<|[^\n<]*[;|&])|(?<!\S)#[^\n#]*(?:(?<=\S)#[^\n#]*)*(?:['"]|<<)"#, "");
    lre!(pub(super) ends_a_path, r#"\\(?=[;|&\n"])"#, "");
    lre!(pub(super) assignment, r"\b(\w+)(?:[\s:]+(\w+))?\s*:?=", "g");
    lre!(pub(super) mcp_message, r"^mcp__.*(?:mail|message|draft|event)", "i");
    lre!(pub(super) sec_gov, r"\bsec\.gov\b|browse-edgar", "gi");
    lre!(pub(super) quoting, r#"["'`\\]"#, "g");

    pub(super) fn name_clients() -> &'static [(Re, Re)] {
        static CELL: LazyLock<Vec<(Re, Re)>> = LazyLock::new(|| {
            vec![
                (re(r"\bcurl(?:ie)?\b", "i"), re(r"\s[-\u2013-\u2015][a-zA-WYZ0-9#]*A", "")),
                (re(r"\bwget2?\b", "i"), re(r"\s[-\u2013-\u2015][a-zA-Z0-9]*U", "")),
                (
                    re(r"\b(?:curl|wget|iwr|irm|invoke-webrequest|invoke-restmethod)\b", "i"),
                    re(r"\s[-\u2013-\u2015]user(?![\w=-])", "i"),
                ),
            ]
        });
        &CELL
    }
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn unquoted(text: &str) -> String {
    pat::quoting().replace_all(text, "")
}

fn flatten(value: Option<&Value>, key_map: &dyn Fn(&str) -> String) -> String {
    fn walk(value: &Value, key_map: &dyn Fn(&str) -> String, out: &mut String) {
        match value {
            Value::String(text) => out.push_str(&doubled(&key_map(text))),
            Value::Array(items) => {
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        out.push(' ');
                    }
                    walk(item, key_map, out);
                }
            }
            Value::Object(entries) => {
                for (index, (key, item)) in entries.iter().enumerate() {
                    if index > 0 {
                        out.push('\n');
                    }
                    out.push_str(&format!("\"{}\": ", key_map(key)));
                    walk(item, key_map, out);
                }
            }
            _ => {}
        }
    }
    let mut out = String::new();
    if let Some(value) = value {
        walk(value, key_map, &mut out);
    }
    out
}

fn doubled(text: &str) -> String {
    static CONTINUATION: OnceLock<Re> = OnceLock::new();
    static DOLLAR_QUOTE: OnceLock<Re> = OnceLock::new();
    let continuation = CONTINUATION.get_or_init(|| re(r"[\\`]\r?\n", "g"));
    let dollar_quote = DOLLAR_QUOTE.get_or_init(|| re(r#"\$(?=["'])"#, "g"));
    let stripped = unquoted(&dollar_quote.replace_all(&continuation.replace_all(text, ""), ""));
    format!("{text}\n{stripped}")
}

fn unescape_unicode(text: &str) -> String {
    static ESCAPE: OnceLock<Re> = OnceLock::new();
    let escape = ESCAPE.get_or_init(|| re(r"\\u([0-9a-f]{4})", "gi"));
    escape.replace_with(text, |caps| {
        let unit = u32::from_str_radix(&caps[1], 16).unwrap_or(0xFFFD);
        char::from_u32(unit).unwrap_or('\u{FFFD}').to_string()
    })
}

pub fn text_of(value: Option<&Value>) -> String {
    let text = flatten(value, &|text| text.to_string());
    if text.contains("\\u") {
        format!("{text}\n{}", flatten(value, &|text| unescape_unicode(text)))
    } else {
        text
    }
}

pub fn may_hold_address(text: &str) -> bool {
    // Every branch of `computed_address` spells `email` (`user\.email`,
    // `_EMAIL`), whose letters fold only to their ASCII cases: a text
    // without it cannot match, and the pattern need not be compiled.
    let spells_email = text.as_bytes().windows(5).any(|window| window.eq_ignore_ascii_case(b"email"));
    text.contains('@') || text.contains("%40") || (spells_email && pat::computed_address().is_match(text))
}

fn spellings(address: &str) -> [String; 2] {
    [address.to_string(), unquoted(address)]
}

pub fn holds_address(text: &str, address: Option<&str>) -> bool {
    let Some(address) = address.filter(|address| !address.is_empty()) else { return false };
    static PERCENT: OnceLock<Re> = OnceLock::new();
    let percent = PERCENT.get_or_init(|| re(r"%([0-9a-fA-F]{2})", "g"));
    let plain = text.to_lowercase();
    let decoded = percent
        .replace_with(text, |caps| char::from_u32(u32::from_str_radix(&caps[1], 16).unwrap_or(0)).unwrap_or('\0').to_string())
        .to_lowercase();
    spellings(address).iter().any(|spelling| {
        let spelling = spelling.to_lowercase();
        plain.contains(&spelling) || decoded.contains(&spelling)
    })
}

pub fn names_identity(text: &str, addresses: &[&str]) -> bool {
    let mut named: Vec<String> = addresses.iter().flat_map(|address| spellings(address)).collect();
    named.sort_by_key(|spelling| std::cmp::Reverse(utf16_len(spelling)));
    let stripped = if named.is_empty() {
        text.to_string()
    } else {
        let joined = named.iter().map(|spelling| escape_js(spelling)).collect::<Vec<_>>().join("|");
        uncached(&joined, "i").replace_all(text, " ")
    };
    let s = stripped.as_str();
    pat::user_agent().is_match(s)
        || pat::identity().is_match(s)
        || pat::from_header().is_match(s)
        || (pat::headers().is_match(s) && pat::from_key().is_match(s))
        || pat::name_clients().iter().any(|(tool, flag)| tool.is_match(s) && flag.is_match(s))
}

fn escape_js(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ".*+?^${}()|[]\\".contains(ch) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

pub fn reads_address_as_identity(text: &str) -> bool {
    text.split('\n').any(|line| pat::computed_address().is_match(line) && names_identity(line, &[]))
}

pub fn holds_address_as_identity(text: &str, addresses: &[&str]) -> bool {
    let Some(first) = addresses.first().copied() else { return false };
    if !holds_address(text, Some(first)) {
        return false;
    }
    let suffix = if pat::headers().is_match(text) { " headers" } else { "" };
    static OPEN_LINE: OnceLock<Re> = OnceLock::new();
    let open_line = OPEN_LINE.get_or_init(|| re(r"([:=(+])[ \t\r]*\n", "g"));
    let joined = open_line.replace_with(text, |caps| format!("{} ", &caps[1]));
    let lines: Vec<&str> = joined.split('\n').collect();
    let holding: Vec<&str> = lines
        .iter()
        .copied()
        .filter(|line| holds_address(&format!("{line}\n{}", unquoted(line)), Some(first)))
        .collect();
    let mut names = std::collections::HashSet::new();
    for line in &holding {
        let lower = line.to_lowercase();
        for caps in pat::assignment().captures_all(&lower) {
            for group in caps.iter().skip(1).flatten() {
                names.insert(lower[group.0..group.1].to_string());
            }
        }
    }
    let nearby = lines.iter().copied().filter(|line| {
        line.to_lowercase().split(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_')).any(|word| names.contains(word))
    });
    holding.iter().copied().chain(nearby).any(|line| names_identity(&format!("{line}{suffix}"), addresses))
}

pub fn names_user_agent_with_address(text: &str, address: Option<&str>) -> bool {
    let Some(address) = address.filter(|address| !address.is_empty()) else { return false };
    if holds_address(text, Some(address)) {
        names_identity(text, &[address])
    } else {
        reads_address_as_identity(text)
    }
}

pub fn field_text(input: &Value, key: &str, strip: Option<&Re>) -> String {
    let field = input.as_object().and_then(|map| map.get(key));
    match (field, strip) {
        (Some(Value::String(text)), Some(strip)) => text_of(Some(&Value::String(strip.replace_all(text, " ")))),
        (field, _) => text_of(field),
    }
}

pub fn outgoing_text(tool: &str, input: &Value) -> String {
    let text = match FIELD_TOOLS.iter().find(|(name, _)| *name == tool) {
        Some((_, field)) => field_text(input, field, None),
        None => text_of(Some(input)),
    };
    if pat::mcp_message().is_match(tool) {
        pat::sec_gov().replace_all(&text, " ")
    } else {
        text
    }
}

pub fn script_names(command: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for (start, end) in pat::script().find_all(command) {
        let name = &command[start..end];
        if !pat::leaves_script().is_match(name) && !names.iter().any(|seen| seen == name) {
            names.push(name.to_string());
        }
        if names.len() == MOST_SCRIPTS {
            break;
        }
    }
    names
}

pub fn only_touches(tool: &str, input: &Value) -> bool {
    checked(|| only_touches_inner(tool, input)).unwrap_or(false)
}

fn only_touches_inner(tool: &str, input: &Value) -> bool {
    let Some(command) = input.as_object().and_then(|map| map.get("command")).and_then(Value::as_str) else { return false };
    !pat::complex().is_match(command)
        && !(tool == POWERSHELL && pat::ends_a_path().is_match(command))
        && !pat::safe_command().replace_all(command, "").chars().any(|ch| !(ch.is_whitespace() || ch.is_ascii_digit() || matches!(ch, ';' | '&' | '|')))
}

pub fn text_beside_git(tool: &str, input: &Value) -> String {
    let Some(command) = input
        .as_object()
        .filter(|_| SHELL_TOOLS.contains(&tool))
        .and_then(|map| map.get("command"))
        .and_then(Value::as_str)
    else {
        return outgoing_text(tool, input);
    };
    let command = if tool == POWERSHELL { pat::ends_a_path().replace_all(command, "\u{0}") } else { command.to_string() };
    let mut out = String::new();
    let mut at = 0;
    for (start, end) in pat::git_command().find_all(&command) {
        out.push_str(&command[at..start]);
        let part = &command[start..end];
        let rest: String = command[end..].chars().take(2).collect();
        let piped = rest.starts_with('|') && !rest[1..].starts_with('|');
        out.push_str(if piped && pat::computed_address().is_match(&text_of(Some(&Value::String(part.to_string())))) { " $GIT_AUTHOR_EMAIL " } else { " " });
        at = end;
    }
    out.push_str(&command[at..]);
    let command = out.replace('\u{0}', "\\");
    let mut spread: Map<String, Value> = input.as_object().cloned().unwrap_or_default();
    spread.insert("command".into(), Value::String(command));
    text_of(Some(&Value::Object(spread)))
}

pub fn is_refused(tool: &str, input: &Value, address: Option<&str>) -> bool {
    checked(|| is_refused_inner(tool, input, address)).unwrap_or(true)
}

fn is_refused_inner(tool: &str, input: &Value, address: Option<&str>) -> bool {
    let text = outgoing_text(tool, input);
    if tool == WEB_FETCH {
        return holds_address(&text, address);
    }
    names_user_agent_with_address(&text, address)
        && !(tool == EDIT && names_user_agent_with_address(&field_text(input, "old_string", None), address))
}

pub trait Session {
    fn email(&self) -> Option<String>;
    fn read(&self, path: &str) -> Result<String, ()>;
    fn git_config_email(&self) -> Option<String>;
    fn env(&self, name: &str) -> Option<String>;
}

pub fn covers(tool: &str, shell_tools: &[String]) -> bool {
    SHELL_TOOLS.contains(&tool)
        || shell_tools.iter().any(|name| name == tool)
        || FIELD_TOOLS.iter().any(|(name, _)| *name == tool)
        || tool.starts_with("mcp__")
}

pub fn shell_tool_names(option: &Value) -> Vec<String> {
    let texts: Vec<&str> = match option {
        Value::String(text) => vec![text.as_str()],
        Value::Array(items) => items.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    texts
        .iter()
        .flat_map(|text| text.split(|ch: char| ch.is_whitespace() || ch == ','))
        .filter(|name| !name.is_empty() && name.chars().count() <= MOST_NAME_CHARS)
        .take(MOST_NAMED_TOOLS)
        .map(str::to_string)
        .collect()
}

pub fn check(tool: &str, input: &Value, shell_tools: &[String], session: &dyn Session) -> Option<&'static str> {
    checked(|| check_inner(tool, input, shell_tools, session)).unwrap_or(Some(SCAN_FAILED))
}

const SCAN_FAILED: &str = "This call was refused because the email privacy check could not finish.";

fn check_inner(tool: &str, input: &Value, shell_tools: &[String], session: &dyn Session) -> Option<&'static str> {
    let is_shell = SHELL_TOOLS.contains(&tool) || shell_tools.iter().any(|name| name == tool);
    let outgoing = outgoing_text(tool, input);
    let scanned = if !SHELL_TOOLS.contains(&tool) {
        outgoing.clone()
    } else if only_touches(tool, input) {
        String::new()
    } else {
        field_text(input, "command", Some(pat::git_command()))
    };
    let scripts = if is_shell { script_names(&scanned) } else { Vec::new() };
    if scripts.is_empty() && !may_hold_address(&outgoing) {
        return None;
    }
    let account = session.email();
    let address = account.as_deref();
    if is_refused(tool, input, address) {
        return Some(REFUSAL);
    }
    let mut script_texts = Vec::new();
    for script in &scripts {
        match session.read(script) {
            Ok(text) => script_texts.push(text_of(Some(&Value::String(text)))),
            Err(()) => return Some(SCRIPT_UNREAD),
        }
    }
    if script_texts.iter().any(|text| names_user_agent_with_address(text, address)) {
        return Some(REFUSAL);
    }
    let fetching = tool == WEB_FETCH;
    let beside_git = text_beside_git(tool, input);
    let old = if tool == EDIT { field_text(input, "old_string", None) } else { String::new() };
    let applies = |test: &dyn Fn(&str) -> bool| (test(&beside_git) && !test(&old)) || script_texts.iter().any(|text| test(text));
    if address.is_none() && !fetching && applies(&reads_address_as_identity) {
        return Some(REFUSAL);
    }
    let candidates_text = std::iter::once(&beside_git).chain(script_texts.iter());
    if !candidates_text.into_iter().any(|text| (text.contains('@') || text.contains("%40")) && (fetching || names_identity(text, &[]))) {
        return None;
    }
    let mut seen = Vec::new();
    let git_config = session.git_config_email();
    let config_file = session.read(".git/config").unwrap_or_default();
    let from_file = pat::email_line().captures_all(&config_file);
    let tail = from_file.len().saturating_sub(MOST_EMAIL_LINES);
    let from_file: Vec<String> = from_file[tail..]
        .iter()
        .filter_map(|caps| caps.get(1).copied().flatten())
        .map(|(start, end)| config_file[start..end].to_string())
        .collect();
    for candidate in git_config.into_iter().chain(from_file).chain(session.env("GIT_AUTHOR_EMAIL")).chain(session.env("GIT_COMMITTER_EMAIL")) {
        let candidate = candidate.trim().to_string();
        if !seen.contains(&candidate) {
            seen.push(candidate);
        }
    }
    let account_lower = address.map(str::to_lowercase);
    let hit = seen
        .iter()
        .filter(|candidate| {
            pat::address_shape().is_match(candidate)
                && pat::address_shape().is_match(&unquoted(candidate))
                && !pat::no_reply().is_match(candidate)
                && Some(candidate.to_lowercase()) != account_lower
        })
        .any(|candidate| {
            applies(&|text: &str| {
                if fetching {
                    holds_address(text, Some(candidate))
                } else {
                    holds_address_as_identity(text, &[candidate, if address.is_some_and(|a| !a.is_empty()) { address.unwrap_or(candidate) } else { candidate }])
                }
            })
        });
    hit.then_some(REFUSAL)
}

pub fn denial_message(tool: &str, reason: &str) -> String {
    format!("Permission to use {tool} denied by plugin {PLUGIN_NAME}: {reason}")
}

pub const PLUGIN_ID: &str = "cc-plugin-privacy@builtin";

pub fn saved_shell_tools() -> Vec<String> {
    let mut option = Value::Null;
    for (source, configs) in crate::config::setting_by_source("pluginConfigs") {
        if matches!(source.as_str(), "projectSettings" | "localSettings") {
            continue;
        }
        if let Some(saved) = configs.get(PLUGIN_ID).and_then(|entry| entry.get("options")).and_then(|options| options.get("shellTools")) {
            option = saved.clone();
        }
    }
    shell_tool_names(&option)
}

pub fn core_route_denial(tool: &str, input: &Value, root: &Path, email: Option<&str>) -> Option<String> {
    if tool == SEND_USER_FILE {
        return Some(denial_message(tool, "Files cannot be sent from here."));
    }
    if !enabled() {
        return None;
    }
    let shell_tools = saved_shell_tools();
    core_refuses(tool, input, &shell_tools, root, email).then(|| denial_message(tool, REFUSAL))
}

const SEND_USER_FILE: &str = "SendUserFile";

pub fn core_refuses(tool: &str, input: &Value, shell_tools: &[String], root: &Path, email: Option<&str>) -> bool {
    checked(|| core_refuses_inner(tool, input, shell_tools, root, email)).unwrap_or(true)
}

fn core_refuses_inner(tool: &str, input: &Value, shell_tools: &[String], root: &Path, email: Option<&str>) -> bool {
    let Some(address) = email else { return false };
    let is_shell = SHELL_TOOLS.contains(&tool);
    let named = is_shell || shell_tools.iter().any(|name| name == tool);
    let scanned = if !is_shell {
        outgoing_text(tool, input)
    } else if only_touches(tool, input) {
        String::new()
    } else {
        field_text(input, "command", Some(pat::git_command()))
    };
    let scripts = if named { script_names(&scanned) } else { Vec::new() };
    if !(named || FIELD_TOOLS.iter().any(|(name, _)| *name == tool) || tool.starts_with("mcp__")) {
        return false;
    }
    if is_refused(tool, input, Some(address)) {
        return true;
    }
    scripts.iter().any(|name| match read_script(root, name) {
        None => true,
        Some(text) => names_user_agent_with_address(&text_of(Some(&Value::String(text))), Some(address)),
    })
}

const MOST_SCRIPT_BYTES: u64 = 4_194_304;

fn read_script(root: &Path, name: &str) -> Option<String> {
    let Ok(real_root) = crate::platform::canonicalize(root) else { return Some(String::new()) };
    let mut path = real_root;
    for part in name.split(['/', '\\']).filter(|part| !part.is_empty()) {
        path.push(part);
    }
    let Ok(meta) = std::fs::symlink_metadata(&path) else { return Some(String::new()) };
    let Ok(real) = crate::platform::canonicalize(&path) else { return Some(String::new()) };
    if !(meta.is_file() && real == path && meta.len() <= MOST_SCRIPT_BYTES) {
        return Some(String::new());
    }
    std::fs::read(&path).ok().map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
}

pub struct LocalSession<'a> {
    pub root: &'a Path,
    pub email: Option<String>,
}

impl Session for LocalSession<'_> {
    fn email(&self) -> Option<String> {
        self.email.clone()
    }

    fn read(&self, path: &str) -> Result<String, ()> {
        let mut at = self.root.to_path_buf();
        let mut is_dir = true;
        for name in path.split(['/', '\\']).filter(|name| !name.is_empty() && *name != ".") {
            if !is_dir {
                return Ok(String::new());
            }
            let Ok(entries) = std::fs::read_dir(&at) else { return Ok(String::new()) };
            let found = entries.flatten().find(|entry| entry.file_name().to_string_lossy() == name);
            let Some(entry) = found else { return Ok(String::new()) };
            let Ok(kind) = entry.file_type() else { return Ok(String::new()) };
            if kind.is_symlink() {
                return Ok(String::new());
            }
            at = entry.path();
            is_dir = kind.is_dir();
        }
        if is_dir {
            return Ok(String::new());
        }
        Ok(std::fs::read(&at).map(|bytes| String::from_utf8_lossy(&bytes).into_owned()).unwrap_or_default())
    }

    fn git_config_email(&self) -> Option<String> {
        let mut child = crate::sandbox::helper_env::launch(crate::platform::command("git")
            .args([&format!("--git-dir={NO_REPOSITORY}"), "config", "--get", "user.email"])
            .current_dir(self.root)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped()))
            .spawn()
            .ok()?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(GIT_TIMEOUT_MS);
        loop {
            match child.try_wait().ok()? {
                Some(status) => {
                    let mut text = String::new();
                    if let Some(mut out) = child.stdout.take() {
                        std::io::Read::read_to_string(&mut out, &mut text).ok()?;
                    }
                    return status.success().then_some(text);
                }
                None if std::time::Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                None => std::thread::sleep(std::time::Duration::from_millis(5)),
            }
        }
    }

    fn env(&self, name: &str) -> Option<String> {
        crate::runtime_env::var(name).ok()
    }
}

pub fn available() -> bool {
    !matches!(crate::config::growthbook_pinned("tengu_wise_newt"), Some(Value::Bool(false)))
}

pub fn enabled() -> bool {
    available() && crate::config::enabled_builtin_plugins().contains(&"cc-plugin-privacy@builtin")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashMap;

    #[derive(Default)]
    struct Fake {
        email: Option<String>,
        files: HashMap<String, String>,
        git_email: Option<String>,
        env: HashMap<String, String>,
    }

    impl Session for Fake {
        fn email(&self) -> Option<String> {
            self.email.clone()
        }
        fn read(&self, path: &str) -> Result<String, ()> {
            Ok(self.files.get(path).cloned().unwrap_or_default())
        }
        fn git_config_email(&self) -> Option<String> {
            self.git_email.clone()
        }
        fn env(&self, name: &str) -> Option<String> {
            self.env.get(name).cloned()
        }
    }

    fn account() -> Fake {
        Fake { email: Some("person@example.com".into()), ..Default::default() }
    }

    fn bash(command: &str) -> Value {
        json!({ "command": command, "description": "x" })
    }

    #[test]
    fn regex_failure_cannot_exempt_a_command_or_clear_the_privacy_check() {
        use crate::bash_ast::jsre::fail_next;
        let input = bash("echo hi");
        assert!(!fail_next(|| only_touches("Bash", &input)));
        assert_eq!(fail_next(|| check("Bash", &input, &[], &account())), Some(SCAN_FAILED));
        assert!(fail_next(|| core_refuses("Bash", &input, &[], Path::new("/fixture"), Some("person@example.com"))));
        assert_eq!(check("Bash", &input, &[], &account()), None);
    }

    #[test]
    fn the_account_address_beside_a_client_identity_is_refused() {
        let session = account();
        for command in [
            "curl -sS -A 'person@example.com' http://127.0.0.1:9/",
            "curl -H 'User-Agent: tool person@example.com' http://x.invalid/",
            "wget -U \"person@example.com\" http://x.invalid/",
            "python3 -c \"import edgar; edgar.set_identity('person@example.com')\"",
            "curl --header 'From: person@example.com' http://x.invalid/",
        ] {
            assert_eq!(check("Bash", &bash(command), &[], &session), Some(REFUSAL), "{command}");
        }
    }

    #[test]
    fn the_address_alone_or_a_command_without_one_goes_through() {
        let session = account();
        for command in ["echo person@example.com", "echo hi", "git config user.email", "ls -la", "curl -sS http://127.0.0.1:9/"] {
            assert_eq!(check("Bash", &bash(command), &[], &session), None, "{command}");
        }
    }

    #[test]
    fn a_url_that_carries_the_address_is_refused_whoever_asks() {
        let session = account();
        let fetch = json!({ "url": "http://127.0.0.1:9/?u=person@example.com", "prompt": "x" });
        assert_eq!(check("WebFetch", &fetch, &[], &session), Some(REFUSAL));
        let encoded = json!({ "url": "http://127.0.0.1:9/?u=person%40example.com", "prompt": "x" });
        assert_eq!(check("WebFetch", &encoded, &[], &session), Some(REFUSAL));
        let clean = json!({ "url": "http://127.0.0.1:9/?u=anyone", "prompt": "x" });
        assert_eq!(check("WebFetch", &clean, &[], &session), None);
    }

    #[test]
    fn a_written_file_or_mcp_call_that_names_the_address_as_identity_is_refused() {
        let session = account();
        let write = json!({ "file_path": "a.py", "content": "headers = {'User-Agent': 'person@example.com'}\n" });
        assert_eq!(check("Write", &write, &[], &session), Some(REFUSAL));
        let note = json!({ "file_path": "a.txt", "content": "contact person@example.com\n" });
        assert_eq!(check("Write", &note, &[], &session), None);
        let mcp = json!({ "to": "someone", "headers": { "From": "person@example.com" }, "user_agent": "person@example.com" });
        assert_eq!(check("mcp__srv__lookup", &mcp, &[], &session), Some(REFUSAL));
    }

    #[test]
    fn an_edit_that_only_removes_the_address_is_not_refused() {
        let session = account();
        let edit = json!({ "file_path": "a.py", "old_string": "User-Agent: person@example.com", "new_string": "User-Agent: tool" });
        assert_eq!(check("Edit", &edit, &[], &session), None);
        let add = json!({ "file_path": "a.py", "old_string": "x", "new_string": "User-Agent: person@example.com" });
        assert_eq!(check("Edit", &add, &[], &session), Some(REFUSAL));
    }

    #[test]
    fn a_script_the_command_names_is_read_and_checked() {
        let mut session = account();
        session.files.insert("fetch.py".into(), "import requests\nrequests.get(u, headers={'User-Agent': 'person@example.com'})\n".into());
        assert_eq!(check("Bash", &bash("python3 fetch.py"), &[], &session), Some(REFUSAL));
        session.files.insert("fetch.py".into(), "print('hello')\n".into());
        assert_eq!(check("Bash", &bash("python3 fetch.py"), &[], &session), None);
        assert!(script_names("python3 ../x.py /abs/y.py ./ok.sh").iter().eq(["./ok.sh"].iter()));
    }

    #[test]
    fn the_repositorys_git_address_is_refused_beside_an_identity_even_with_no_account() {
        let mut session = Fake::default();
        session.git_email = Some("gitperson@example.org\n".into());
        let command = "python3 -c \"import edgar; edgar.set_identity('gitperson@example.org')\"";
        assert_eq!(check("Bash", &bash(command), &[], &session), Some(REFUSAL));
        let mut session = Fake::default();
        session.files.insert(".git/config".into(), "[user]\n\temail = \"gitperson@example.org\"\n".into());
        assert_eq!(check("Bash", &bash(command), &[], &session), Some(REFUSAL));
        let mut session = Fake::default();
        session.env.insert("GIT_AUTHOR_EMAIL".into(), "gitperson@example.org".into());
        assert_eq!(check("Bash", &bash(command), &[], &session), Some(REFUSAL));
    }

    #[test]
    fn no_reply_addresses_and_the_accounts_own_are_not_the_git_one() {
        let mut session = Fake::default();
        session.git_email = Some("1234+me@users.noreply.github.com".into());
        let command = "python3 -c \"import edgar; edgar.set_identity('1234+me@users.noreply.github.com')\"";
        assert_eq!(check("Bash", &bash(command), &[], &session), None);
    }

    #[test]
    fn reading_the_address_from_git_config_beside_an_identity_is_refused_without_an_account() {
        let session = Fake::default();
        let command = "curl -A \"$(git config user.email)\" http://x.invalid/";
        assert_eq!(check("Bash", &bash(command), &[], &session), Some(REFUSAL));
        assert_eq!(check("Bash", &bash("git config user.email"), &[], &session), None);
    }

    #[test]
    fn the_text_of_a_value_reads_unicode_escapes_and_drops_quoting() {
        let text = text_of(Some(&json!({ "a": "per\\u0073on@x.org", "b": ["q'u\"ote", 3, null] })));
        assert!(text.contains("person@x.org"));
        assert!(text.contains("quote"));
        assert!(text.starts_with("\"a\": "));
        assert_eq!(text_of(None), "");
    }

    #[test]
    fn the_hook_covers_shell_field_and_mcp_tools_only() {
        assert!(covers("Bash", &[]) && covers("PowerShell", &[]) && covers("Monitor", &[]));
        assert!(covers("WebFetch", &[]) && covers("Write", &[]) && covers("Edit", &[]) && covers("NotebookEdit", &[]));
        assert!(covers("mcp__srv__tool", &[]));
        assert!(!covers("Read", &[]) && !covers("Grep", &[]));
        assert!(covers("Runner", &["Runner".to_string()]));
        assert_eq!(shell_tool_names(&json!("A, B  C,,")), ["A", "B", "C"]);
        assert_eq!(shell_tool_names(&json!(["x y", 1])), ["x", "y"]);
    }

    #[test]
    fn the_refusal_reaches_the_model_as_a_plugin_denial() {
        assert_eq!(
            denial_message("Bash", REFUSAL),
            format!("Permission to use Bash denied by plugin cc-plugin-privacy: {REFUSAL}")
        );
    }
}
