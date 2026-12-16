use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use serde_json::Value;

use super::js;

pub(crate) const FIXTURE_LIMIT: u64 = 1_048_576;
pub(crate) const PROMPT_INPUT_LIMIT: usize = 16384;

static PLACEHOLDER: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"\{\{\s*(input\.[A-Za-z0-9_.-]+|file:(?:[^{}]|\{input\.[A-Za-z0-9_.-]+\})+?)\s*\}\}").unwrap()
});
static INPUT_REF: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"\{input\.([A-Za-z0-9_.-]+)\}").unwrap());

fn plain_segment(text: &str) -> bool {
    !text.is_empty() && text != "." && text != ".." && text.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn shown(value: Option<&Value>) -> String {
    let Some(value) = value else { return "(missing)".into() };
    let text = js::stringify(value);
    if js::units(&text) > 80 { format!("{}...", js::cut(&text, 77)) } else { text }
}

fn inside(base: &Path, target: &Path) -> bool {
    let Ok(rest) = target.strip_prefix(base) else { return false };
    let text = rest.to_string_lossy();
    !text.is_empty() && !text.starts_with("..")
}

pub(crate) fn render(body: &str, input: &Value, base_dir: &Path, read_fixture: &dyn Fn(&Path) -> Result<String, String>, limit: Option<usize>) -> Result<String, String> {
    enum Part {
        Text(String),
        File { name: String, path: PathBuf },
    }
    let mut parts: Vec<Part> = Vec::new();
    let mut problem: Option<String> = None;
    let mut last = 0;
    for found in PLACEHOLDER.captures_iter(body) {
        let whole = found.get(0).expect("match");
        parts.push(Part::Text(body[last..whole.start()].to_string()));
        last = whole.end();
        let inner = &found[1];
        if let Some(path) = inner.strip_prefix("input.") {
            let text = match js::lookup(input, path) {
                None => String::new(),
                Some(Value::String(text)) => text.clone(),
                Some(other) => js::stringify(other),
            };
            parts.push(Part::Text(match limit {
                Some(limit) => super::cut_with_count(&text, limit),
                None => text,
            }));
            continue;
        }
        let mut bad: Option<String> = None;
        let name = INPUT_REF
            .replace_all(js::trim(&inner[5..]), |caps: &regex::Captures| {
                let value = js::lookup(input, &caps[1]);
                let text = match value {
                    None | Some(Value::Null) => String::new(),
                    Some(other) => js::string_of(other),
                };
                if !plain_segment(&text) {
                    bad = Some(format!("{{input.{}}} = {} is not a plain file-name segment", &caps[1], shown(value)));
                }
                text
            })
            .into_owned();
        if let Some(reason) = bad {
            problem.get_or_insert(reason);
            continue;
        }
        let path = super::super::resolve_lexically(base_dir, &name);
        if !inside(base_dir, &path) {
            problem.get_or_insert(format!("{{{{file:{name}}}}} names a path outside the mock's directory"));
            continue;
        }
        parts.push(Part::File { name, path });
    }
    parts.push(Part::Text(body[last..].to_string()));
    let mut out = String::new();
    for part in parts {
        match part {
            Part::Text(text) => out.push_str(&text),
            Part::File { name, path } => match read_fixture(&path) {
                Ok(text) => out.push_str(&text),
                Err(reason) => {
                    problem.get_or_insert(format!("{{{{file:{name}}}}}: {reason}"));
                }
            },
        }
    }
    match problem {
        Some(reason) => Err(reason),
        None => Ok(out),
    }
}

pub(crate) fn read_fixture(path: &Path) -> Result<String, String> {
    let parent = path.parent().unwrap_or(Path::new("/"));
    let name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    if let Err(refusal) = super::super::vet_repo_path(parent, &name, "mock fixture", &[]) {
        return Err(format!("could not be read ({})", refusal.message));
    }
    let open = || -> std::io::Result<Result<String, String>> {
        use crate::platform::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new().read(true).custom_flags(crate::platform::O_NONBLOCK).open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Ok(Err("is not a regular file".into()));
        }
        if meta.len() > FIXTURE_LIMIT {
            return Ok(Err(format!("is {} bytes, over the {FIXTURE_LIMIT}-byte fixture limit", meta.len())));
        }
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        file.by_ref().take(meta.len()).read_to_end(&mut bytes)?;
        Ok(Ok(String::from_utf8_lossy(&bytes).into_owned()))
    };
    match open() {
        Ok(result) => result,
        Err(error) if super::super::is_missing(&error) => Err("no such fixture".into()),
        Err(error) => Err(format!("could not be read ({})", super::super::errno_code(&error).unwrap_or_else(|| error.to_string()))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn inputs_and_fixtures_fill_the_body() {
        let dir = std::env::temp_dir().join(format!("evald-template-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("issue-7.json"), "{\"n\":7}").unwrap();
        let input = json!({"id": 7, "repo": {"name": "web"}, "bad": "../x"});
        let body = "repo {{ input.repo.name }} {{input.repo}} {{file:issue-{input.id}.json}} {{input.nope}}!";
        assert_eq!(render(body, &input, &dir, &read_fixture, None).unwrap(), "repo web {\"name\":\"web\"} {\"n\":7} !");
        assert_eq!(render("{{file:issue-{input.bad}.json}}", &input, &dir, &read_fixture, None).unwrap_err(), "{input.bad} = \"../x\" is not a plain file-name segment");
        assert_eq!(render("{{file:../up.json}}", &input, &dir, &read_fixture, None).unwrap_err(), "{{file:../up.json}} names a path outside the mock's directory");
        assert_eq!(render("{{file:none.json}} {{file:x-{input.gone}}}", &input, &dir, &read_fixture, None).unwrap_err(), "{input.gone} = (missing) is not a plain file-name segment");
        assert_eq!(render("{{file:none.json}}", &input, &dir, &read_fixture, None).unwrap_err(), "{{file:none.json}}: no such fixture");
        assert_eq!(render("{{input.repo.name}}", &json!({"repo": {"name": "abcdef"}}), &dir, &read_fixture, Some(2)).unwrap(), "ab\u{2026} [4 more characters omitted]");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
