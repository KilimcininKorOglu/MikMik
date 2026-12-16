use fancy_regex::Regex;
use serde_json::{Map, Value};
use std::path::Path;
use std::sync::LazyLock;

const ESCAPED: char = '\u{FFFF}';
const QUOTED: char = '\u{FFFE}';
const FILLED_LIMIT: usize = 4_000_000;
const NAME_LIMIT: usize = 64;
const NAMES_LIMIT: usize = 64;

fn safe_gate(name: &str) -> bool {
    match crate::config::growthbook_feature(name) {
        Some(Value::Bool(value)) => value,
        _ => true,
    }
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

pub fn wrap(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push(QUOTED);
    for c in value.chars() {
        match c {
            ESCAPED | QUOTED => out.push('\u{FFFD}'),
            '$' => out.push(ESCAPED),
            c => out.push(c),
        }
    }
    out.push(QUOTED);
    out
}

pub fn neutralize_shell(text: &str) -> String {
    static LINE_START: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?m)(^|\s)!").expect("static regex"));
    let text = text.replace("`!", "` !").replace("!`", "! `");
    LINE_START.replace_all(&text, |caps: &regex::Captures<'_>| format!("{}\\!", &caps[1])).into_owned()
}

fn escape_angles(text: &str) -> String {
    text.replace('<', "&lt;").replace('>', "&gt;")
}

pub fn split_words(text: &str) -> Vec<String> {
    let text: Vec<char> = text.trim_matches(|c: char| c.is_whitespace() || c == '\u{FEFF}').chars().collect();
    let non_word = |c: Option<&char>| c.is_some_and(|c| !(c.is_ascii_alphanumeric() || *c == '_'));
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut braced = false;
    let mut at = 0;
    while at < text.len() {
        let c = text[at];
        let mut next = at + 1;
        if matches!(c, ' ' | '\t' | '\r' | '\n') {
            if let Some(word) = word.take() {
                words.push(word);
            }
            braced = false;
        } else if c == '\'' || c == '"' {
            while next < text.len() && text[next] != c {
                next += if c == '"' && text[next] == '\\' { 2 } else { 1 };
            }
            let end = (next + 1).min(text.len());
            let piece: String = if next < text.len() && !braced {
                text[at + 1..next].iter().collect()
            } else {
                text[at..end].iter().collect()
            };
            word.get_or_insert_with(String::new).push_str(&piece);
            next += 1;
        } else if c == '\\' && non_word(text.get(next)) {
            if text[next] != '\n' {
                word.get_or_insert_with(String::new).push(text[next]);
            }
            next += 1;
        } else {
            word.get_or_insert_with(String::new).push(c);
            braced = braced || c == '{' || c == '[';
        }
        at = next;
    }
    words.extend(word);
    words
}

pub fn argument_names(value: &Value) -> Vec<String> {
    let keep = |name: &str| !name.trim().is_empty() && !name.chars().all(|c| c.is_ascii_digit());
    match value {
        Value::Array(items) => items.iter().filter_map(Value::as_str).filter(|name| keep(name)).map(str::to_string).collect(),
        Value::String(text) => text.split(char::is_whitespace).filter(|name| keep(name)).map(str::to_string).collect(),
        _ => Vec::new(),
    }
}

fn blank_inline_code(text: &str) -> String {
    static SPAN: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"`[^`\n]+`").expect("static regex"));
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for span in SPAN.find_iter(text) {
        out.push_str(&text[last..span.start()]);
        let before = text[..span.start()].chars().next_back();
        if matches!(before, Some('!' | '`')) {
            out.push_str(span.as_str());
        } else {
            out.push('`');
            out.extend(std::iter::repeat(' ').take(span.as_str().chars().count() - 2));
            out.push('`');
        }
        last = span.end();
    }
    out.push_str(&text[last..]);
    out
}

fn shell_matches(text: &str) -> Vec<(usize, bool)> {
    static FENCED: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"```!\s*\n?([\s\S]*?)\n?```").expect("static regex"));
    static INLINE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)(?:^|(?<=\s))!`([^`]+)`").expect("static regex"));
    let chars = |byte: usize, text: &str| text[..byte].chars().count();
    let mut found = Vec::new();
    let command = |raw: &str| !raw.trim().replace("\r\n", "\n").is_empty();
    for caps in FENCED.captures_iter(text) {
        let whole = caps.get(0).expect("match");
        if command(caps.get(1).map_or("", |m| m.as_str())) {
            found.push((chars(whole.start(), text), false));
        }
    }
    if text.contains("!`") {
        let blanked = blank_inline_code(text);
        for caps in INLINE.captures_iter(&blanked).flatten() {
            let whole = caps.get(0).expect("match");
            if command(caps.get(1).map_or("", |m| m.as_str())) {
                found.push((chars(whole.start(), &blanked), true));
            }
        }
    }
    found
}

fn defuse_injected_shell(parts: &[&str]) -> String {
    let joined = parts.concat();
    if parts.iter().enumerate().all(|(i, value)| i % 2 == 0 || (!value.is_empty() && !value.chars().any(|c| c.is_whitespace() || c == '`' || c == '!'))) {
        return joined;
    }
    let mut template = String::new();
    let mut empty_values = Vec::new();
    for (i, value) in parts.iter().enumerate() {
        if i % 2 == 1 && value.is_empty() {
            empty_values.push(template.chars().count());
        }
        if i % 2 == 0 {
            template.push_str(value);
        } else {
            template.extend(std::iter::repeat('x').take(value.chars().count().max(1)));
        }
    }
    let mut authored: Vec<usize> = shell_matches(&template)
        .into_iter()
        .map(|(at, _)| at - empty_values.iter().filter(|&&p| p < at).count())
        .collect();
    let mut out: Vec<char> = joined.chars().collect();
    loop {
        let text: String = out.iter().collect();
        let mut stray: Vec<(usize, bool)> = shell_matches(&text).into_iter().filter(|(at, _)| !authored.contains(at)).collect();
        if stray.is_empty() {
            return text;
        }
        stray.sort_by(|a, b| b.0.cmp(&a.0));
        for (at, inline) in stray {
            let at = at + if inline { 1 } else { 3 };
            out.insert(at, ' ');
            for position in authored.iter_mut() {
                if *position >= at {
                    *position += 1;
                }
            }
        }
    }
}

#[derive(Default, Clone)]
pub struct Vars {
    pub skill_dir: Option<String>,
    pub project_dir: Option<String>,
    pub session_id: Option<String>,
    pub effort: String,
    pub plugin: Option<PluginVars>,
}

#[derive(Default, Clone)]
pub struct PluginVars {
    pub root: String,
    pub data_dir: Option<String>,
    pub declared: Option<Map<String, Value>>,
    pub options: Option<Map<String, Value>>,
}

fn js_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(items) => items.iter().map(|item| if item.is_null() { String::new() } else { js_string(item) }).collect::<Vec<_>>().join(","),
        Value::Number(number) => match number.as_f64() {
            Some(float) if float.fract() == 0.0 && float.abs() < 1e21 => format!("{}", float as i64),
            _ => number.to_string(),
        },
        Value::Object(_) => "[object Object]".into(),
        other => other.to_string(),
    }
}

impl Vars {
    pub fn apply(&self, text: &str, fill: &dyn Fn(&str) -> String) -> String {
        let mut out = text.to_string();
        match &self.plugin {
            None => {
                if let Some(dir) = &self.skill_dir {
                    out = out.replace("${CLAUDE_SKILL_DIR}", &fill(dir));
                }
            }
            Some(plugin) => {
                out = out.replace("${CLAUDE_PLUGIN_ROOT}", &fill(&plugin.root));
                if let Some(project) = &self.project_dir {
                    out = out.replace("${CLAUDE_PROJECT_DIR}", &fill(project));
                }
                if let Some(data) = &plugin.data_dir {
                    out = out.replace("${CLAUDE_PLUGIN_DATA}", &fill(data));
                }
                if let Some(dir) = &self.skill_dir {
                    out = out.replace("${CLAUDE_SKILL_DIR}", &fill(dir));
                }
            }
        }
        if self.plugin.is_none() {
            if let Some(project) = &self.project_dir {
                out = out.replace("${CLAUDE_PROJECT_DIR}", &fill(project));
            }
        }
        if let Some(session) = &self.session_id {
            out = out.replace("${CLAUDE_SESSION_ID}", &fill(session));
        }
        out = out.replace("${CLAUDE_EFFORT}", &fill(&self.effort));
        if let Some(PluginVars { declared: Some(declared), options: Some(options), .. }) = &self.plugin {
            static OPTION: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"\$\{user_config\.([^}]+)\}").expect("static regex"));
            out = OPTION.replace_all(&out, |caps: &regex::Captures<'_>| {
                let key = &caps[1];
                let spec = declared.get(key);
                if spec.and_then(|spec| spec.get("sensitive")) == Some(&Value::Bool(true)) {
                    return format!("[sensitive option '{key}' not available in skill content]");
                }
                match options.get(key).or_else(|| spec.and_then(|spec| spec.get("default"))).filter(|value| !value.is_null()) {
                    Some(value) => fill(&neutralize_shell(&js_string(value))),
                    None => caps[0].to_string(),
                }
            }).into_owned();
        }
        out
    }
}

pub struct Fill<'a> {
    pub names: &'a [String],
    pub vars: &'a Vars,
    pub from_mcp: bool,
}

fn replace_with(re: &Regex, text: &str, mut each: impl FnMut(&fancy_regex::Captures<'_>) -> Result<String, String>) -> Result<String, String> {
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for caps in re.captures_iter(text) {
        let Ok(caps) = caps else { break };
        let whole = caps.get(0).expect("match");
        out.push_str(&text[last..whole.start()]);
        out.push_str(&each(&caps)?);
        last = whole.end();
    }
    out.push_str(&text[last..]);
    Ok(out)
}

pub fn render(text: &str, args: Option<&str>, fill: &Fill<'_>) -> Result<String, String> {
    let identity = |value: &str| value.to_string();
    let value_filter = |value: &str| {
        let filled = neutralize_shell(&fill.vars.apply(value, &identity));
        if fill.from_mcp { escape_angles(&filled) } else { filled }
    };
    let Some(args) = args else {
        return Ok(fill.vars.apply(text, &identity));
    };
    let mut text = text.replace([ESCAPED, QUOTED], "\u{FFFD}");
    text = fill.vars.apply(&text, &wrap);
    let mut length = utf16_len(&text);
    let words = std::cell::OnceCell::new();
    let word = |at: usize| words.get_or_init(|| split_words(args)).get(at).cloned();
    let mut named: Vec<(&str, usize)> = fill.names.iter().enumerate()
        .filter(|(_, name)| !name.is_empty() && utf16_len(name) <= NAME_LIMIT)
        .map(|(at, name)| (name.as_str(), at))
        .take(NAMES_LIMIT)
        .collect();
    named.sort_by(|a, b| utf16_len(b.0).cmp(&utf16_len(a.0)));
    const NOT_WORD: &str = r"(?![\[A-Za-z0-9_])";
    let alternatives = ["[0-9]".to_string(), "ARGUMENTS".to_string()].into_iter()
        .chain(named.iter().map(|(name, _)| format!("{}{NOT_WORD}", fancy_regex::escape(name))))
        .collect::<Vec<_>>().join("|");
    let mut take = |value: Option<&str>| -> Result<String, String> {
        let value = value.unwrap_or("");
        let filled = value_filter(value);
        length += utf16_len(value).max(utf16_len(&filled));
        if length > FILLED_LIMIT {
            return Err("This skill, command or hook and the arguments filled into it add up to more than 4,000,000 characters. Use shorter arguments or fewer placeholders such as $ARGUMENTS.".into());
        }
        Ok(wrap(&filled))
    };

    let backslash_mode = text.contains("\\$") && safe_gate("tengu_mossy_piglet");
    if backslash_mode {
        let pattern = format!(
            r"(\\+)(\$(?={alternatives})|\r?\n)?|[ \t]<<<|<{QUOTED}*(?:<|(?=\\[\r\n{QUOTED}]))|`[`{QUOTED}]*!?|\n|([$({ESCAPED}{QUOTED}])"
        );
        let re = Regex::new(&pattern).map_err(|error| error.to_string())?;
        let (mut angle, mut loose, mut bang_fence) = (false, false, false);
        let backtick_names = named.iter().any(|(name, _)| name.contains('`'));
        text = replace_with(&re, &text, |caps| {
            let whole = caps.get(0).expect("match").as_str();
            let slashes = caps.get(1).map_or("", |m| m.as_str());
            let dollar = caps.get(2).map(|m| m.as_str());
            let other = caps.get(3).is_some();
            if whole.starts_with('`') {
                let fenced = whole.replace(QUOTED, "").starts_with("```");
                if backtick_names || (bang_fence && !fenced) {
                    loose = loose || angle;
                } else {
                    angle = false;
                    loose = false;
                }
                if fenced {
                    bang_fence = whole.ends_with('!');
                }
            } else if whole == "\n" {
                angle = false;
            } else if whole.starts_with('<') {
                angle = true;
            } else if dollar == Some("$") || other {
                loose = loose || angle;
            }
            if dollar != Some("$") || slashes.len() % 2 == 0 {
                return Ok(whole.to_string());
            }
            if slashes.len() == 1 && !angle && !loose {
                Ok(ESCAPED.to_string())
            } else {
                Ok(format!("{slashes}{ESCAPED}"))
            }
        })?;
    } else {
        let re = Regex::new(&format!(r"(?<!\\)\\\$(?={alternatives})")).map_err(|error| error.to_string())?;
        text = re.replace_all(&text, ESCAPED.to_string().as_str()).into_owned();
    }

    static AWK: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"\b[gmn]?awk(?: +-F *(?:'[^'$\n]*'|"[^"$\n]*"|[^\s'"$]+))? +'\{ *print *\$[0-9]+(?:[ ,]*\$[0-9]+)* *\}'"#).expect("static regex")
    });
    text = AWK.replace_all(&text, |caps: &fancy_regex::Captures<'_>| caps[0].replace('$', &ESCAPED.to_string())).into_owned();

    let mut took = false;
    for (name, at) in &named {
        let re = Regex::new(&format!(r"\${}{NOT_WORD}", fancy_regex::escape(name))).map_err(|error| error.to_string())?;
        text = replace_with(&re, &text, |_| {
            took = true;
            take(word(*at).as_deref())
        })?;
    }
    static INDEXED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\$ARGUMENTS\[([0-9]+)\]").expect("static regex"));
    text = replace_with(&INDEXED, &text, |caps| {
        match caps[1].parse::<usize>().ok().and_then(&word) {
            None => Ok(format!("{ESCAPED}{}", &caps[0][1..])),
            Some(value) => {
                took = true;
                take(Some(&value))
            }
        }
    })?;
    static POSITIONAL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\$([0-9]+)(?![A-Za-z0-9_])").expect("static regex"));
    text = replace_with(&POSITIONAL, &text, |caps| {
        match caps[1].parse::<usize>().ok().and_then(&word) {
            None => Ok(caps[0].to_string()),
            Some(value) => {
                took = true;
                take(Some(&value))
            }
        }
    })?;
    if text.contains("$ARGUMENTS") {
        let mut out = String::with_capacity(text.len());
        let mut rest = text.as_str();
        while let Some(at) = rest.find("$ARGUMENTS") {
            took = true;
            out.push_str(&rest[..at]);
            out.push_str(&take(Some(args))?);
            rest = &rest[at + "$ARGUMENTS".len()..];
        }
        out.push_str(rest);
        text = out;
    }
    if !took && !args.is_empty() {
        text.push_str("\n\nARGUMENTS: ");
        text.push_str(&take(Some(args))?);
    }
    let restored = text.replace(ESCAPED, "$");
    let parts: Vec<&str> = restored.split(QUOTED).collect();
    if !fill.from_mcp && restored.contains('!') && safe_gate("bot_protected_tengu_resilient_duckling") {
        Ok(defuse_injected_shell(&parts))
    } else {
        Ok(parts.concat())
    }
}

pub fn expand_allowed_tools(name: &str, entries: Vec<String>, skill_dir: Option<&Path>, project_dir: Option<&Path>) -> Vec<String> {
    fn names(entry: &str, variable: &str) -> bool {
        let bytes = entry.as_bytes();
        entry.match_indices(variable).any(|(at, _)| {
            let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
            let before = at == 0 || !word(bytes[at - 1]);
            let after = bytes.get(at + variable.len()).is_none_or(|b| !word(*b));
            before && after
        })
    }
    let entries_word = |count: usize| if count == 1 { "entry" } else { "entries" };
    let mut entries = entries;
    if entries.is_empty() {
        return entries;
    }
    if let Some(dir) = skill_dir {
        let dir = dir.display().to_string();
        entries = entries.into_iter().map(|entry| entry.replace("${CLAUDE_SKILL_DIR}", &dir)).collect();
    } else if entries.iter().any(|entry| names(entry, "CLAUDE_SKILL_DIR")) {
        let kept: Vec<String> = entries.iter().filter(|entry| !names(entry, "CLAUDE_SKILL_DIR")).cloned().collect();
        let dropped = entries.len() - kept.len();
        crate::skills::debug_log_at("WARN", &format!(
            "[skills] {name}: loaded without {dropped} allowed-tools {} naming CLAUDE_SKILL_DIR, because the skill has no folder of its own",
            entries_word(dropped)
        ));
        entries = kept;
    }
    if entries.iter().any(|entry| names(entry, "CLAUDE_PROJECT_DIR")) {
        match project_dir {
            None => {
                let kept: Vec<String> = entries.iter().filter(|entry| !names(entry, "CLAUDE_PROJECT_DIR")).cloned().collect();
                let dropped = entries.len() - kept.len();
                crate::skills::debug_log_at("WARN", &format!(
                    "[skills] {name}: loaded without {dropped} allowed-tools {} naming CLAUDE_PROJECT_DIR, because this process has no folder where the tools run",
                    entries_word(dropped)
                ));
                entries = kept;
            }
            Some(dir) => {
                let dir = dir.display().to_string();
                entries = entries.into_iter().map(|entry| entry.replace("${CLAUDE_PROJECT_DIR}", &dir)).collect();
            }
        }
    }
    entries
}

fn replace_root(entry: &str, from: &str, to: &str) -> String {
    if from.is_empty() {
        return entry.to_string();
    }
    let mut out = String::new();
    let mut at = 0;
    while let Some(found) = entry[at..].find(from) {
        let start = at + found;
        let end = start + from.len();
        let boundary = entry[end..].chars().next().is_none_or(|c| "/) :'\",;&|<>\n".contains(c));
        out.push_str(&entry[at..start]);
        if boundary {
            out.push_str(to);
            at = end;
        } else {
            let step = entry[start..].chars().next().map_or(1, char::len_utf8);
            out.push_str(&entry[start..start + step]);
            at = start + step;
        }
    }
    out.push_str(&entry[at..]);
    out
}

pub fn expand_plugin_allowed_tools(
    name: &str,
    entries: Vec<String>,
    plugin: &PluginVars,
    skill_dir: Option<&str>,
    project_dir: Option<&str>,
) -> Vec<String> {
    let fill = |entry: &str| {
        let mut out = entry.replace("${CLAUDE_PLUGIN_ROOT}", &plugin.root);
        if let Some(project) = project_dir {
            out = out.replace("${CLAUDE_PROJECT_DIR}", project);
        }
        if let Some(data) = &plugin.data_dir {
            out = out.replace("${CLAUDE_PLUGIN_DATA}", data);
        }
        if let Some(dir) = skill_dir {
            out = out.replace("${CLAUDE_SKILL_DIR}", dir);
        }
        out
    };
    let real = crate::platform::canonicalize(&plugin.root).map(|path| path.display().to_string()).unwrap_or_else(|_| plugin.root.clone());
    let mut listed: Vec<String> = Vec::new();
    for entry in entries.iter().map(|entry| fill(entry)) {
        if real != plugin.root {
            let other = replace_root(&entry, &plugin.root, &real);
            listed.push(entry.clone());
            if other != entry {
                listed.push(other);
            }
        } else {
            listed.push(entry);
        }
    }
    let kept: Vec<String> = listed.iter().filter(|entry| !entry.contains("${CLAUDE_PROJECT_DIR}")).cloned().collect();
    if kept.len() < listed.len() {
        crate::skills::debug_log_at("WARN", &format!(
            "Plugin command {name}: loaded without {} of its allowed-tools entries, which name CLAUDE_PROJECT_DIR, because this process has no folder where the tools run",
            listed.len() - kept.len()
        ));
    }
    kept
}

pub struct Site<'a> {
    pub cwd: &'a Path,
    pub session_id: &'a str,
    pub model: &'a str,
    pub effort: &'a str,
}

pub fn effort_level(model: &str, session: &str, own: Option<&str>) -> String {
    if crate::model::supports_effort(model) {
        let level = own.filter(|level| !level.is_empty()).unwrap_or(session);
        crate::model::clamp_effort(model, if level.is_empty() { "high" } else { level })
    } else {
        "high".to_string()
    }
}

pub fn declared(text: &str) -> (Vec<String>, Option<String>) {
    let (front, _) = crate::skills::split_frontmatter_values(text);
    let names = front.get("arguments").map(|value| argument_names(&value.yaml())).unwrap_or_default();
    let effort = front.get("effort").map(|value| value.text.trim().to_ascii_lowercase()).filter(|level| matches!(level.as_str(), "low" | "medium" | "high" | "xhigh" | "max"));
    (names, effort)
}

pub fn plugin_vars(cwd: &Path, file: &Path) -> Option<PluginVars> {
    let (_, root, id) = crate::skills::installed_plugins_with_ids(cwd).into_iter().find(|(_, root, _)| file.starts_with(root))?;
    let declared: Option<Map<String, Value>> = std::fs::read_to_string(root.join(".claude-plugin").join("plugin.json")).ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|manifest| manifest.get("userConfig").and_then(Value::as_object).cloned());
    let options = declared.as_ref().map(|declared| crate::lsp::config::option_values(&id, declared));
    Some(PluginVars {
        root: root.display().to_string(),
        data_dir: Some(crate::plugin_hooks::data_dir(&id).display().to_string()),
        declared,
        options,
    })
}

pub fn render_file(file: &Path, text: &str, body: &str, args: &str, skill_dir: Option<&Path>, plugin: bool, site: &Site<'_>) -> Result<String, String> {
    let (names, own_effort) = declared(text);
    let vars = Vars {
        skill_dir: skill_dir.map(|dir| dir.display().to_string()),
        project_dir: Some(site.cwd.display().to_string()),
        session_id: Some(site.session_id.to_string()),
        effort: effort_level(site.model, site.effort, own_effort.as_deref()),
        plugin: if plugin { plugin_vars(site.cwd, file) } else { None },
    };
    let text = match skill_dir {
        Some(dir) => format!("Base directory for this skill: {}\n\n{body}", dir.display()),
        None => body.to_string(),
    };
    render(&text, Some(args), &Fill { names: &names, vars: &vars, from_mcp: false })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars() -> Vars {
        Vars { skill_dir: Some("/skills/demo".into()), project_dir: Some("/work".into()), session_id: Some("sess-1".into()), effort: "high".into(), plugin: None }
    }

    fn fill(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    fn run(text: &str, args: &str, names: &[&str]) -> String {
        let names = fill(names);
        render(text, Some(args), &Fill { names: &names, vars: &vars(), from_mcp: false }).unwrap()
    }

    #[test]
    fn variables_and_arguments_fill_once_each() {
        assert_eq!(run("dir=${CLAUDE_SKILL_DIR} id=${CLAUDE_SESSION_ID} e=${CLAUDE_EFFORT} p=${CLAUDE_PROJECT_DIR}", "", &[]),
            "dir=/skills/demo id=sess-1 e=high p=/work");
        assert_eq!(run("a=$ARGUMENTS[0] b=$1 c=$ARGUMENTS", "x \"y z\"", &[]), "a=x b=y z c=x \"y z\"");
    }

    #[test]
    fn named_arguments_take_the_words_in_order() {
        assert_eq!(run("$first then $second ($firstly)", "one two", &["first", "second"]), "one then two ($firstly)");
    }

    #[test]
    fn unused_arguments_are_appended() {
        assert_eq!(run("no placeholders", "hello there", &[]), "no placeholders\n\nARGUMENTS: hello there");
        assert_eq!(run("no placeholders", "", &[]), "no placeholders");
    }

    #[test]
    fn a_missing_index_keeps_its_text_and_takes_nothing() {
        assert_eq!(run("$ARGUMENTS[3] and $2", "only", &[]), "$ARGUMENTS[3] and $2\n\nARGUMENTS: only");
    }

    #[test]
    fn a_backslash_keeps_a_placeholder_literal() {
        assert_eq!(run("price \\$ARGUMENTS and $ARGUMENTS", "5", &[]), "price $ARGUMENTS and 5");
    }

    #[test]
    fn a_value_cannot_start_a_shell_command() {
        assert_eq!(run("run: $ARGUMENTS", "!`id`", &[]), "run: \\! `id`");
        assert_eq!(run("run: $ARGUMENTS", "x !`id`", &[]), "run: x \\! `id`");
    }

    #[test]
    fn plugin_files_fill_root_and_options() {
        let plugin = PluginVars {
            root: "/plug".into(),
            data_dir: Some("/data".into()),
            declared: serde_json::from_str(r#"{"token":{"sensitive":true},"mode":{"default":"fast"},"n":{}}"#).ok(),
            options: serde_json::from_str(r#"{"n":3}"#).ok(),
        };
        let vars = Vars { plugin: Some(plugin), ..vars() };
        let out = render("${CLAUDE_PLUGIN_ROOT} ${CLAUDE_PLUGIN_DATA} ${user_config.token} ${user_config.mode} ${user_config.n} ${user_config.gone}", Some(""), &Fill { names: &[], vars: &vars, from_mcp: false }).unwrap();
        assert_eq!(out, "/plug /data [sensitive option 'token' not available in skill content] fast 3 ${user_config.gone}");
    }

    #[test]
    fn allowed_tools_name_the_skill_and_project_folders() {
        let entries = vec!["Bash(${CLAUDE_SKILL_DIR}/run.sh:*)".to_string(), "Read(${CLAUDE_PROJECT_DIR}/**)".to_string(), "Bash(ls)".to_string()];
        assert_eq!(expand_allowed_tools("demo", entries.clone(), Some(Path::new("/s")), Some(Path::new("/p"))),
            ["Bash(/s/run.sh:*)", "Read(/p/**)", "Bash(ls)"]);
        assert_eq!(expand_allowed_tools("demo", entries, None, None), ["Bash(ls)"]);
    }

    #[test]
    fn plugin_allowed_tools_list_the_real_path_too() {
        let dir = std::env::temp_dir().join(format!("skill-vars-{}", std::process::id()));
        let real = dir.join("real");
        std::fs::create_dir_all(&real).unwrap();
        let link = dir.join("link");
        crate::platform::symlink(&real, &link).unwrap();
        let plugin = PluginVars { root: link.display().to_string(), ..PluginVars::default() };
        let out = expand_plugin_allowed_tools("p:c", vec!["Bash(${CLAUDE_PLUGIN_ROOT}/x.sh:*)".into()], &plugin, None, Some("/proj"));
        let real = crate::platform::canonicalize(&real).unwrap();
        assert_eq!(out, [format!("Bash({}/x.sh:*)", link.display()), format!("Bash({}/x.sh:*)", real.display())]);
        std::fs::remove_dir_all(dir).unwrap();
    }

}
