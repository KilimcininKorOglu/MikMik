use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use super::discover::{self, EnclosingVerdict};
use super::trust::{self, TrustCtx};
use super::{is_within, quote_name, strictly_inside, Refusal};

pub(crate) const DEFAULT_EVAL_DIR: &str = "evals";
const MANIFEST_CAP: u64 = 1_048_576;
const COMPONENT_DIRS: [&str; 9] = ["commands", "skills", "agents", "hooks", "themes", "output-styles", "monitors", "workflows", "bin"];
pub(crate) const SKIPPED_DIRS: [&str; 4] = ["node_modules", ".claude", "results", "mocks"];
const PLUGIN_ENTRIES: [&str; 12] = [
    ".claude-plugin",
    "commands",
    "skills",
    "agents",
    "hooks",
    "themes",
    "output-styles",
    "monitors",
    "workflows",
    "SKILL.md",
    ".mcp.json",
    ".lsp.json",
];

fn display(path: &Path) -> String {
    trust::display_path(&path.to_string_lossy())
}

fn same(a: &str, b: &str, folded: bool) -> bool {
    if folded {
        a.to_lowercase() == b.to_lowercase()
    } else {
        a == b
    }
}

pub(crate) fn segments_prefix(e: &[String], o: &[String], folded: bool) -> bool {
    o.len() <= e.len() && o.iter().zip(e).all(|(a, b)| same(b, a, folded))
}

pub(crate) fn segments_equal(e: &[String], o: &[String]) -> bool {
    e.len() == o.len() && segments_prefix(e, o, false)
}

pub(crate) fn segments_suffix(e: &[String], o: &[String], folded: bool) -> bool {
    !o.is_empty() && o.len() <= e.len() && segments_prefix(&e[e.len() - o.len()..], o, folded)
}

pub(crate) fn segments_of(path: &Path) -> Vec<String> {
    path.to_string_lossy().split(std::path::is_separator).filter(|part| !part.is_empty()).map(str::to_string).collect()
}

pub(crate) fn relative(from: &Path, to: &Path) -> PathBuf {
    let from: Vec<_> = from.components().collect();
    let to: Vec<_> = to.components().collect();
    let common = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let mut out = PathBuf::new();
    for _ in common..from.len() {
        out.push("..");
    }
    for part in &to[common..] {
        out.push(part.as_os_str());
    }
    out
}

pub(crate) fn windows_name_problem(segment: &str) -> Option<&'static str> {
    let reserved = || {
        let stem = segment.split('.').next().unwrap_or(segment).trim_end_matches(' ').to_ascii_uppercase();
        matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
            || (stem.len() == 4
                && (stem.starts_with("COM") || stem.starts_with("LPT"))
                && matches!(stem.chars().nth(3), Some('0'..='9' | '\u{b9}' | '\u{b2}' | '\u{b3}')))
    };
    let unusable = segment.split('/').any(|part| part.contains(':') || part.ends_with('.') || part.ends_with(' '));
    if !unusable && !reserved() {
        return None;
    }
    Some(if segment.ends_with('.') || segment.ends_with(' ') {
        "ends in \".\" or a space, which Windows treats as another name"
    } else if segment.contains(':') {
        "contains \":\", a stream selector on Windows"
    } else {
        "is a reserved device name on Windows"
    })
}

pub(crate) fn validate_eval_dir(text: &str) -> Result<(String, Vec<String>), String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("must not be empty".into());
    }
    let slashed = trimmed.replace('\\', "/");
    let drive = trimmed.len() >= 2 && trimmed.as_bytes()[0].is_ascii_alphabetic() && trimmed.as_bytes()[1] == b':';
    if trimmed.starts_with('/') || slashed.starts_with('/') || drive {
        return Err("must be a relative path inside the plugin (e.g. quality/evals), not absolute".into());
    }
    let mut segments: Vec<String> = Vec::new();
    for part in slashed.split('/') {
        match part {
            "" | "." => {}
            ".." if segments.last().is_some_and(|last| last != "..") => {
                segments.pop();
            }
            other => segments.push(other.to_string()),
        }
    }
    if segments.is_empty() {
        return Err("must name a directory below the plugin root, not the root itself".into());
    }
    if segments.iter().any(|segment| segment == "..") {
        return Err("must stay inside the plugin root (no ..)".into());
    }
    if trimmed.encode_utf16().count() > 200 || segments.len() > 8 {
        return Err("must be a short path (at most 200 characters, 8 segments)".into());
    }
    let plain = regex::Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._@+-]*$").expect("segment pattern");
    if let Some(bad) = segments.iter().find(|segment| !plain.is_match(segment)) {
        return Err(format!(
            "must use plain directory names (a letter or digit first, then letters, digits, . _ - @ +); {} is not",
            quote_name(bad)
        ));
    }
    let last = segments.last().expect("non-empty");
    let lower = last.to_lowercase();
    if [".md", ".yml", ".yaml", ".json"].iter().any(|ext| lower.ends_with(ext)) {
        return Err(format!("must name a directory, not a file ({})", quote_name(last)));
    }
    for segment in &segments {
        if let Some(problem) = windows_name_problem(segment) {
            return Err(format!("{} {problem}", quote_name(segment)));
        }
    }
    let first = segments[0].to_lowercase();
    if COMPONENT_DIRS.contains(&first.as_str()) {
        return Err(format!("must not be inside the plugin's {}/ directory (a loaded component directory)", segments[0]));
    }
    if let Some(skipped) = segments.iter().find(|segment| SKIPPED_DIRS.contains(&segment.as_str())) {
        return Err(format!("must not pass through {}, which case discovery always skips", quote_name(skipped)));
    }
    Ok((segments.join("/"), segments))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EvalDirSource {
    Flag,
    Manifest,
    Default,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EvalDir {
    pub(crate) dir: String,
    pub(crate) segments: Vec<String>,
    pub(crate) source: EvalDirSource,
    pub(crate) manifest_path: Option<PathBuf>,
    pub(crate) component_overlap: Option<String>,
    pub(crate) component_overlap_unverifiable: bool,
    pub(crate) component_overlap_recourse: Option<String>,
}

impl EvalDir {
    pub(crate) fn default_dir() -> Self {
        EvalDir {
            dir: DEFAULT_EVAL_DIR.into(),
            segments: vec![DEFAULT_EVAL_DIR.into()],
            source: EvalDirSource::Default,
            manifest_path: None,
            component_overlap: None,
            component_overlap_unverifiable: false,
            component_overlap_recourse: None,
        }
    }

    fn named(dir: String, segments: Vec<String>, source: EvalDirSource, manifest_path: Option<PathBuf>) -> Self {
        EvalDir { dir, segments, source, manifest_path, ..EvalDir::default_dir() }
    }

    pub(crate) fn display_dir(&self) -> String {
        self.dir.replace('\\', "/")
    }

    pub(crate) fn flag_suffix(&self) -> String {
        if self.source == EvalDirSource::Flag {
            format!(" --eval-dir {}", self.display_dir())
        } else {
            String::new()
        }
    }

    pub(crate) fn origin(&self) -> String {
        match self.source {
            EvalDirSource::Flag => "from --eval-dir".into(),
            EvalDirSource::Manifest => format!(
                "from {}; pass --eval-dir to override",
                self.manifest_path.as_deref().map(display).unwrap_or_default()
            ),
            EvalDirSource::Default => "the default".into(),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum ManifestRead {
    Absent,
    Ok { manifest_path: PathBuf, raw: Map<String, Value> },
    Oversize { manifest_path: PathBuf, reason: String, code: Option<String> },
    Broken { manifest_path: PathBuf, reason: String },
}

enum FileRead {
    FellThrough,
    Text(String),
    Oversize { reason: String, code: Option<String> },
}

fn read_vetted(root: &Path, file: &Path, label: &str) -> FileRead {
    let rel = relative(root, file);
    let result = super::vet_repo_path(root, &rel.to_string_lossy(), label, &[])
        .and_then(|()| super::case::read_capped_text(file, MANIFEST_CAP, label));
    match result {
        Ok(None) => FileRead::FellThrough,
        Ok(Some(text)) => FileRead::Text(text),
        Err(error) => match error.code.as_deref() {
            Some("ENOTDIR") => FileRead::FellThrough,
            Some("EISDIR") => FileRead::Oversize { reason: format!("{} is a directory, not a file", file.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default()), code: None },
            _ => FileRead::Oversize { reason: error.message, code: error.code },
        },
    }
}

pub(crate) fn read_manifest(root: &Path) -> ManifestRead {
    for candidate in [Path::new(".claude-plugin").join("plugin.json"), PathBuf::from("plugin.json")] {
        let path = root.join(&candidate);
        let text = match read_vetted(root, &path, "plugin manifest") {
            FileRead::FellThrough => continue,
            FileRead::Oversize { reason, code } => return ManifestRead::Oversize { manifest_path: path, reason, code },
            FileRead::Text(text) => text,
        };
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
        let parsed: Value = match serde_json::from_str(text) {
            Ok(value) => value,
            Err(error) => {
                return ManifestRead::Broken { manifest_path: path, reason: crate::plugin_validate::json_error(text, &error) }
            }
        };
        let Value::Object(raw) = parsed else {
            return ManifestRead::Broken { manifest_path: path, reason: "it is not a JSON object".into() };
        };
        return ManifestRead::Ok { manifest_path: path, raw };
    }
    ManifestRead::Absent
}

pub(crate) fn has_skill_md(root: &Path) -> bool {
    !matches!(read_vetted(root, &root.join("SKILL.md"), "SKILL.md"), FileRead::FellThrough)
}

fn experimental_evals(raw: &Map<String, Value>) -> Option<&Value> {
    raw.get("experimental").and_then(Value::as_object).and_then(|experimental| experimental.get("evals"))
}

fn top_level_evals(raw: &Map<String, Value>) -> Option<&Value> {
    raw.get("evals")
}

fn evals_value(value: &Value) -> Result<Option<String>, ()> {
    match value {
        Value::String(text) => Ok(Some(text.clone())),
        Value::Array(items) if items.iter().all(Value::is_string) => {
            Ok(items.first().and_then(Value::as_str).map(str::to_string))
        }
        _ => Err(()),
    }
}

fn shown_value(value: &Value) -> String {
    match value {
        Value::String(text) => quote_name(text),
        other => {
            let text = serde_json::to_string(other).unwrap_or_default();
            if text.encode_utf16().count() <= 120 {
                super::ascii_escape(&text)
            } else {
                quote_name(&text)
            }
        }
    }
}

pub(crate) fn manifest_eval_dirs(plugin_dir: &Path) -> Result<Vec<Vec<String>>, Refusal> {
    match read_manifest(plugin_dir) {
        ManifestRead::Absent | ManifestRead::Broken { .. } => Ok(Vec::new()),
        ManifestRead::Oversize { manifest_path, code, .. } => Err(Refusal::new(
            format!(
                "plugin eval: cannot read the plugin manifest ({}{}) to fence the suites it lists \u{2014} refusing to run",
                display(&relative(plugin_dir, &manifest_path)),
                code.map(|code| format!(": {code}")).unwrap_or_default()
            ),
            "plugin eval: manifest unreadable when building the read fence",
        )),
        ManifestRead::Ok { raw, .. } => {
            let mut out = Vec::new();
            for found in [experimental_evals(&raw), top_level_evals(&raw)].into_iter().flatten() {
                let items: Vec<&Value> = match found {
                    Value::Array(items) => items.iter().collect(),
                    other => vec![other],
                };
                for item in items {
                    if let Some(Ok((_, segments))) = item.as_str().map(validate_eval_dir) {
                        out.push(segments);
                    }
                }
            }
            Ok(out)
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ResolvedEvalDir {
    pub(crate) value: EvalDir,
    pub(crate) warning: Option<String>,
}

fn join_warnings(parts: &[Option<String>]) -> Option<String> {
    let joined = parts.iter().flatten().filter(|part| !part.is_empty()).cloned().collect::<Vec<_>>().join("; ");
    (!joined.is_empty()).then_some(joined)
}

fn choose_eval_dir(flag: Option<&str>, manifest: &ManifestRead) -> Result<ResolvedEvalDir, String> {
    let default = |warning: Option<String>| Ok(ResolvedEvalDir { value: EvalDir::default_dir(), warning });
    if let Some(flag) = flag {
        return validate_eval_dir(flag)
            .map(|(dir, segments)| ResolvedEvalDir { value: EvalDir::named(dir, segments, EvalDirSource::Flag, None), warning: None })
            .map_err(|error| format!("--eval-dir {error}"));
    }
    let (manifest_path, raw) = match manifest {
        ManifestRead::Absent => return default(None),
        ManifestRead::Oversize { manifest_path, reason, .. } | ManifestRead::Broken { manifest_path, reason } => {
            return default(Some(format!(
                "could not read {} ({}); using {DEFAULT_EVAL_DIR}/",
                display(manifest_path),
                trust::display_path(reason)
            )))
        }
        ManifestRead::Ok { manifest_path, raw } => (manifest_path, raw),
    };
    let shown_path = display(manifest_path);
    if let Some(value) = experimental_evals(raw) {
        let text = match evals_value(value) {
            Ok(Some(text)) => text,
            Ok(None) | Err(()) => {
                let raw_shown = if evals_value(value).is_ok() { "[]".to_string() } else { shown_value(value) };
                return default(Some(format!(
                    "ignoring experimental.evals {raw_shown} in {shown_path} \u{2014} it must be a string naming a directory relative to the plugin root, set as \"experimental\": {{\"evals\": \"quality/evals\"}}; using {DEFAULT_EVAL_DIR}/ (fix the manifest or pass --eval-dir)"
                )));
            }
        };
        return match validate_eval_dir(&text) {
            Ok((dir, segments)) => Ok(ResolvedEvalDir {
                value: EvalDir::named(dir, segments, EvalDirSource::Manifest, Some(manifest_path.clone())),
                warning: None,
            }),
            Err(error) => default(Some(format!(
                "ignoring experimental.evals {} in {shown_path} \u{2014} it {error}; using {DEFAULT_EVAL_DIR}/ (fix the manifest or pass --eval-dir)",
                quote_name(&text)
            ))),
        };
    }
    let Some(value) = top_level_evals(raw) else { return default(None) };
    let Ok(Some(text)) = evals_value(value) else {
        return default(Some(format!(
            "ignoring the top-level \"evals\" key {} in {shown_path} \u{2014} it must be a string naming a directory relative to the plugin root, set as \"experimental\": {{\"evals\": \"quality/evals\"}}; using {DEFAULT_EVAL_DIR}/ (fix the manifest or pass --eval-dir)",
            shown_value(value)
        )));
    };
    default(Some(match validate_eval_dir(&text) {
        Ok(_) => format!(
            "ignoring the top-level \"evals\" key in {shown_path} \u{2014} set it as \"experimental\": {{\"evals\": {}}} (or pass --eval-dir); using {DEFAULT_EVAL_DIR}/",
            quote_name(&text)
        ),
        Err(error) => format!(
            "ignoring the top-level \"evals\" key in {shown_path} \u{2014} it belongs under \"experimental\", and its value {} {error}; using {DEFAULT_EVAL_DIR}/ (fix the manifest or pass --eval-dir)",
            quote_name(&text)
        ),
    }))
}

#[derive(Clone, Debug)]
struct Declared {
    key: String,
    raw: String,
    relative: String,
    segments: Vec<String>,
    is_dir: bool,
    file: Option<Vec<String>>,
    describe: Option<String>,
}

fn comparable(path: &str) -> Vec<String> {
    path.split('/')
        .map(|part| part.trim_end_matches(['.', ' ']).to_lowercase())
        .filter(|part| !part.is_empty())
        .collect()
}

fn inside_relative(root: &str, declared: &str) -> Option<String> {
    if declared.starts_with('/') {
        return None;
    }
    let root = root.replace('\\', "/");
    let base = if root.starts_with('/') { root } else { format!("/{root}") };
    let resolved = super::resolve_lexically(Path::new(&base), declared);
    let base_path = super::resolve_lexically(Path::new(&base), ".");
    if resolved == base_path {
        return Some(String::new());
    }
    let rel = relative(&base_path, &resolved).to_string_lossy().into_owned();
    (!(rel.is_empty() || rel == ".." || rel.starts_with("../"))).then_some(rel)
}

fn declared_forms(root: &Path, declared: &str) -> Vec<String> {
    let root = root.to_string_lossy();
    let spellings =
        if declared.contains('\\') { vec![declared.to_string(), declared.replace('\\', "/")] } else { vec![declared.to_string()] };
    let mut out: Vec<String> = Vec::new();
    for spelling in spellings {
        if let Some(rel) = inside_relative(&root, &spelling) {
            if !out.contains(&rel) {
                out.push(rel);
            }
        }
    }
    out
}

fn both_levels<'a>(data: &'a Map<String, Value>, key: &str) -> Vec<&'a Value> {
    let mut out = Vec::new();
    if let Some(value) = data.get(key) {
        out.push(value);
    }
    if let Some(value) = data.get("experimental").and_then(Value::as_object).and_then(|e| e.get(key)) {
        out.push(value);
    }
    out
}

fn declared_paths(raw: &Map<String, Value>, root: &Path) -> Vec<Declared> {
    let mut out = Vec::new();
    let mut add = |key: &str, declared: &str, is_dir: bool| {
        for rel in declared_forms(root, declared) {
            let segments = comparable(&rel);
            if is_dir {
                out.push(Declared { key: key.into(), raw: declared.into(), relative: rel, segments, is_dir, file: None, describe: None });
            } else if !segments.is_empty() {
                out.push(Declared {
                    key: key.into(),
                    raw: declared.into(),
                    relative: rel,
                    segments: segments[..segments.len() - 1].to_vec(),
                    is_dir,
                    file: Some(segments),
                    describe: None,
                });
            }
        }
    };
    for (keys, is_dir) in [
        (&["commands", "agents", "skills", "outputStyles", "themes", "workflows", "monitors"][..], true),
        (&["mcpServers", "lspServers", "hooks"][..], false),
    ] {
        for key in keys {
            for value in both_levels(raw, key) {
                match value {
                    Value::String(text) => add(key, text, is_dir),
                    Value::Array(items) => {
                        for item in items.iter().filter_map(Value::as_str) {
                            add(key, item, is_dir);
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    for value in both_levels(raw, "commands") {
        let Value::Object(map) = value else { continue };
        for entry in map.values() {
            let source = match entry {
                Value::String(text) => Some(text.as_str()),
                Value::Object(object) => object.get("source").and_then(Value::as_str),
                _ => None,
            };
            if let Some(source) = source {
                add("commands", source, true);
            }
        }
    }
    out
}

fn resolved_declared(entries: &[Declared], root: &Path) -> Vec<Declared> {
    let Ok(real_root) = crate::platform::canonicalize(root) else { return Vec::new() };
    let mut out = Vec::new();
    for entry in entries {
        let path = entry.relative.split('/').fold(root.to_path_buf(), |acc, part| acc.join(part));
        if super::vet_repo_path(root, &entry.relative, "declared component path", &[]).is_err() {
            continue;
        }
        let landed = match crate::platform::canonicalize(&path) {
            Ok(landed) => landed,
            Err(_) => match std::fs::symlink_metadata(&path) {
                Ok(meta) if meta.file_type().is_symlink() => match std::fs::read_link(&path) {
                    Ok(target) => super::resolve_lexically(path.parent().unwrap_or(root), &target.to_string_lossy()),
                    Err(_) => continue,
                },
                _ => continue,
            },
        };
        let base = if strictly_inside(&real_root, &landed) {
            &real_root
        } else if strictly_inside(root, &landed) {
            root
        } else {
            continue;
        };
        let rel = relative(base, &landed).to_string_lossy().replace('\\', "/");
        if rel == entry.relative {
            continue;
        }
        let segments = comparable(&rel);
        let mut moved = entry.clone();
        moved.relative = rel;
        if entry.is_dir {
            moved.segments = segments;
        } else {
            moved.segments = segments[..segments.len().saturating_sub(1)].to_vec();
            moved.file = Some(segments);
        }
        out.push(moved);
    }
    out
}

fn component_locations(manifest: &ManifestRead, root: &Path) -> Vec<Declared> {
    let declared = match manifest {
        ManifestRead::Ok { raw, .. } => declared_paths(raw, root),
        _ => Vec::new(),
    };
    let mut all = declared.clone();
    all.extend(resolved_declared(&declared, root));
    let linked: Vec<Declared> = COMPONENT_DIRS
        .iter()
        .filter(|name| std::fs::symlink_metadata(root.join(name)).is_ok_and(|meta| meta.file_type().is_symlink()))
        .map(|name| Declared {
            key: (*name).into(),
            raw: (*name).into(),
            relative: (*name).into(),
            segments: vec![name.to_lowercase()],
            is_dir: true,
            file: None,
            describe: Some(format!("the plugin's {name}/ component directory (a symlink there points at it)")),
        })
        .collect();
    all.extend(resolved_declared(&linked, root));
    all
}

fn overlap(locations: &[Declared], segments: &[String], shown: &[String], base: &[String]) -> Option<String> {
    let found = locations.iter().find(|entry| {
        if entry.is_dir {
            segments_prefix(segments, &entry.segments, true) || segments_prefix(&entry.segments, segments, true)
        } else {
            segments_prefix(&entry.segments, segments, true)
                || entry.file.as_ref().is_some_and(|file| segments_prefix(segments, file, true))
        }
    })?;
    let under = if base.is_empty() { String::new() } else { format!(" (under {}/ of that plugin)", base.join("/")) };
    let what = found
        .describe
        .clone()
        .unwrap_or_else(|| format!("the plugin's declared {} path {}", found.key, quote_name(&found.raw)));
    Some(format!("{}/{under} overlaps {what}", shown.join("/")))
}

pub(crate) fn results_overlap(plugin_dir: &Path, segments: &[String]) -> Option<String> {
    let manifest = read_manifest(plugin_dir);
    if let ManifestRead::Oversize { manifest_path, reason, .. } = &manifest {
        return Some(format!(
            "{} could not be read to check the plugin's declared component paths ({})",
            display(manifest_path),
            trust::display_path(reason)
        ));
    }
    overlap(&component_locations(&manifest, plugin_dir), segments, segments, &[])
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Scope {
    pub(crate) scope_dir: PathBuf,
    pub(crate) scope_is_named_directory: bool,
    pub(crate) trusted_root: Option<PathBuf>,
    pub(crate) other_manifest_dir: Option<PathBuf>,
    pub(crate) adopted_above: Option<PathBuf>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct EvalDirRequest {
    pub(crate) flag: Option<String>,
    pub(crate) plugin_root: Option<PathBuf>,
    pub(crate) overlap_root: Option<Option<PathBuf>>,
    pub(crate) overlap_base: Vec<String>,
    pub(crate) overlap_advisory: bool,
    pub(crate) writes_to_plugin: Option<bool>,
    pub(crate) for_init: bool,
}

impl EvalDirRequest {
    pub(crate) fn new(flag: Option<String>, plugin_root: Option<PathBuf>) -> Self {
        EvalDirRequest { flag, plugin_root, ..Default::default() }
    }

    pub(crate) fn scoped(flag: Option<String>, scope: Scope) -> Self {
        let Scope { scope_dir, scope_is_named_directory, trusted_root, other_manifest_dir, adopted_above } = scope;
        let overlap_base = match (&trusted_root, &other_manifest_dir) {
            (None, Some(other)) if is_within(&scope_dir, other) => segments_of(&relative(other, &scope_dir)),
            _ => Vec::new(),
        };
        let overlap_advisory = trusted_root.is_none()
            && other_manifest_dir.as_ref().is_some_and(|other| {
                !(scope_is_named_directory && *other == scope_dir) && Some(other) != adopted_above.as_ref()
            });
        let overlap_root = Some(trusted_root.clone().or_else(|| other_manifest_dir.clone()).or(Some(scope_dir)));
        EvalDirRequest {
            flag,
            plugin_root: trusted_root,
            overlap_root,
            overlap_base,
            overlap_advisory,
            writes_to_plugin: None,
            for_init: false,
        }
    }
}

struct Checked {
    result: Result<ResolvedEvalDir, String>,
    observation: Option<String>,
}

fn check_overlap(chosen: &ResolvedEvalDir, manifest: &ManifestRead, root: &Path, req: &EvalDirRequest) -> Option<Checked> {
    let value = &chosen.value;
    let read_only = req.writes_to_plugin == Some(false);
    if let ManifestRead::Oversize { manifest_path, reason, .. } = manifest {
        let text = format!(
            "{} could not be read to check the plugin's declared component paths ({})",
            display(manifest_path),
            trust::display_path(reason)
        );
        let observation = Some(format!("cannot be verified: {text}"));
        return Some(match value.source {
            EvalDirSource::Flag if read_only => Checked {
                result: Ok(ResolvedEvalDir { value: value.clone(), warning: Some(format!("--eval-dir cannot be verified: {text}")) }),
                observation,
            },
            EvalDirSource::Flag => Checked { result: Err(format!("--eval-dir cannot be verified: {text}")), observation },
            _ => Checked {
                result: Ok(ResolvedEvalDir {
                    value: EvalDir {
                        component_overlap: Some(text.clone()),
                        component_overlap_unverifiable: true,
                        component_overlap_recourse: Some(format!(
                            "make the plugin manifest readable first ({})",
                            trust::display_path(reason)
                        )),
                        ..value.clone()
                    },
                    warning: join_warnings(&[chosen.warning.clone(), Some(text)]),
                }),
                observation: None,
            },
        });
    }
    let consequence = if read_only {
        "discovery reads cases from a directory the plugin declares as a component location"
    } else {
        "files written there may be loaded as plugin components"
    };
    let locations = component_locations(manifest, root);
    let base = &req.overlap_base;
    if let Some(first) = base.first().map(|first| first.to_lowercase()).filter(|first| COMPONENT_DIRS.contains(&first.as_str())) {
        let text = format!(
            "{}/ (under {}/ of that plugin) sits inside the plugin's {first}/ component directory",
            value.segments.join("/"),
            base.join("/")
        );
        let recourse =
            if read_only || req.for_init { "run from the plugin root" } else { "run from the plugin root, or pass --output-dir" };
        let observation = Some(text.clone());
        return Some(match value.source {
            EvalDirSource::Flag if read_only => Checked {
                result: Ok(ResolvedEvalDir { value: value.clone(), warning: Some(format!("--eval-dir {text} \u{2014} {consequence}")) }),
                observation,
            },
            EvalDirSource::Flag => Checked { result: Err(format!("--eval-dir {text} \u{2014} {recourse}")), observation },
            _ => Checked {
                result: Ok(ResolvedEvalDir {
                    value: EvalDir {
                        component_overlap: Some(text.clone()),
                        component_overlap_recourse: Some(recourse.into()),
                        ..value.clone()
                    },
                    warning: join_warnings(&[chosen.warning.clone(), Some(format!("{text} \u{2014} {consequence}"))]),
                }),
                observation: None,
            },
        });
    }
    let full: Vec<String> = base.iter().chain(&value.segments).cloned().collect();
    let found = overlap(&locations, &full, &value.segments, base)?;
    let under_declared = locations.iter().any(|entry| entry.is_dir && segments_prefix(base, &entry.segments, true));
    let whole = locations.iter().any(|entry| entry.is_dir && entry.segments.is_empty());
    let recourse: Option<&str> = if whole {
        Some(if read_only || req.for_init {
            "the manifest declares the whole plugin as a component location; narrow that declaration"
        } else {
            "the manifest declares the whole plugin as a component location; pass --output-dir (outside the plugin) or narrow that declaration"
        })
    } else if under_declared {
        Some(if read_only || req.for_init { "run from the plugin root" } else { "run from the plugin root, or pass --output-dir" })
    } else {
        None
    };
    let observation = Some(found.clone());
    Some(match value.source {
        EvalDirSource::Flag if read_only => Checked {
            result: Ok(ResolvedEvalDir { value: value.clone(), warning: Some(format!("--eval-dir {found} \u{2014} {consequence}")) }),
            observation,
        },
        EvalDirSource::Flag => Checked {
            result: Err(format!("--eval-dir {found}{}", recourse.map(|r| format!(" \u{2014} {r}")).unwrap_or_default())),
            observation,
        },
        EvalDirSource::Manifest if read_only => {
            let manifest_path = value.manifest_path.as_deref().map(display).unwrap_or_default();
            Checked {
                result: Ok(ResolvedEvalDir {
                    value: value.clone(),
                    warning: Some(format!("experimental.evals in {manifest_path} {found} \u{2014} {consequence}")),
                }),
                observation,
            }
        }
        EvalDirSource::Manifest => {
            let manifest_path = value.manifest_path.as_deref().map(display).unwrap_or_default();
            let fallback = EvalDir::default_dir();
            let fallback_full: Vec<String> = base.iter().chain(&fallback.segments).cloned().collect();
            let fallback_overlap = overlap(&locations, &fallback_full, &fallback.segments, base);
            let note =
                fallback_overlap.as_ref().map(|other| format!("; note {other} too \u{2014} {consequence}")).unwrap_or_default();
            Checked {
                result: Ok(ResolvedEvalDir {
                    value: match fallback_overlap {
                        None => fallback,
                        Some(other) => EvalDir {
                            component_overlap: Some(other),
                            component_overlap_recourse: recourse.map(str::to_string),
                            ..fallback
                        },
                    },
                    warning: Some(format!(
                        "ignoring experimental.evals in {manifest_path} \u{2014} {found}; using {DEFAULT_EVAL_DIR}/ (fix the manifest or pass --eval-dir){note}"
                    )),
                }),
                observation: None,
            }
        }
        EvalDirSource::Default => Checked {
            result: Ok(ResolvedEvalDir {
                value: EvalDir {
                    component_overlap: Some(found.clone()),
                    component_overlap_recourse: recourse.map(str::to_string),
                    ..value.clone()
                },
                warning: join_warnings(&[
                    chosen.warning.clone(),
                    Some(format!("{found} \u{2014} {consequence}; {}", recourse.unwrap_or("pass --eval-dir to use another directory"))),
                ]),
            }),
            observation: None,
        },
    })
}

pub(crate) fn resolve_eval_dir(req: &EvalDirRequest) -> Result<ResolvedEvalDir, String> {
    let manifest = match &req.plugin_root {
        None => ManifestRead::Absent,
        Some(root) => read_manifest(root),
    };
    let chosen = choose_eval_dir(req.flag.as_deref(), &manifest)?;
    let overlap_root = match &req.overlap_root {
        None => req.plugin_root.clone(),
        Some(root) => root.clone(),
    };
    let Some(overlap_root) = overlap_root else { return Ok(chosen) };
    let overlap_manifest =
        if Some(&overlap_root) == req.plugin_root.as_ref() { manifest } else { read_manifest(&overlap_root) };
    let Some(checked) = check_overlap(&chosen, &overlap_manifest, &overlap_root, req) else { return Ok(chosen) };
    if !req.overlap_advisory {
        return checked.result;
    }
    let observed = match &checked.result {
        Ok(resolved) => checked.observation.clone().or_else(|| resolved.value.component_overlap.clone()),
        Err(_) => checked.observation.clone(),
    };
    Ok(ResolvedEvalDir {
        value: chosen.value,
        warning: join_warnings(&[
            chosen.warning,
            observed.map(|text| format!("{text} (advisory only: that manifest is not loaded for this run)")),
        ]),
    })
}

pub(crate) fn canonical_eval_dir(root: &Path, dir: EvalDir) -> Result<EvalDir, Refusal> {
    if dir.source == EvalDirSource::Default {
        return Ok(dir);
    }
    let label = if dir.source == EvalDirSource::Flag { "--eval-dir" } else { "the manifest's experimental.evals" };
    super::vet_repo_path(root, &dir.segments.join("/"), label, &[])?;
    let joined = dir.segments.iter().fold(root.to_path_buf(), |acc, part| acc.join(part));
    let Ok(real) = crate::platform::canonicalize(&joined) else { return Ok(dir) };
    let rel = relative(root, &real);
    let parts = segments_of(&rel);
    if !strictly_inside(root, &real)
        || parts.len() != dir.segments.len()
        || parts.iter().zip(&dir.segments).any(|(a, b)| a.to_lowercase() != b.to_lowercase())
    {
        return Ok(dir);
    }
    if rel.to_string_lossy() == dir.segments.join("/") {
        return Ok(dir);
    }
    let mut walked = root.to_path_buf();
    for segment in &dir.segments {
        walked.push(segment);
        match std::fs::symlink_metadata(&walked) {
            Ok(meta) if meta.file_type().is_symlink() => return Ok(dir),
            Ok(_) => {}
            Err(_) => return Ok(dir),
        }
    }
    if parts.iter().any(|part| SKIPPED_DIRS.contains(&part.as_str())) {
        return Ok(dir);
    }
    Ok(EvalDir { dir: rel.to_string_lossy().into_owned(), segments: parts, ..dir })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OutputBaseError {
    pub(crate) message: String,
    pub(crate) escapes: bool,
}

impl std::fmt::Display for OutputBaseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl OutputBaseError {
    fn escapes(message: String) -> Self {
        OutputBaseError { message, escapes: true }
    }

    fn io(error: &std::io::Error, syscall: &str, path: &Path) -> Self {
        OutputBaseError { message: super::io_message(error, syscall, path), escapes: false }
    }
}

pub(crate) struct OutputBaseOptions<'a> {
    pub(crate) vet_ownership: Option<&'a mut TrustCtx>,
    pub(crate) create: bool,
    pub(crate) absent_ends_chain: bool,
}

impl Default for OutputBaseOptions<'_> {
    fn default() -> Self {
        OutputBaseOptions { vet_ownership: None, create: true, absent_ends_chain: false }
    }
}

fn mkdir_all(path: &Path) -> Result<(), OutputBaseError> {
    std::fs::create_dir_all(path).map_err(|error| OutputBaseError::io(&error, "mkdir", path))
}

pub(crate) fn make_output_base(
    base: &Path,
    segments: &[String],
    created: &mut Vec<PathBuf>,
    opts: &mut OutputBaseOptions<'_>,
) -> Result<(), OutputBaseError> {
    if opts.create {
        mkdir_all(base)?;
    }
    let meta = std::fs::symlink_metadata(base).map_err(|error| OutputBaseError::io(&error, "lstat", base))?;
    if meta.file_type().is_symlink() {
        return Err(OutputBaseError::escapes(format!("output base {} is a symlink \u{2014} refusing to write beneath it", base.display())));
    }
    if let Some(ctx) = opts.vet_ownership.as_deref_mut() {
        if let Some(problem) = trust::ownership_problem(&meta, base, ctx, base) {
            return Err(OutputBaseError::escapes(format!(
                "output base {} {problem} \u{2014} refusing to write beneath a directory you did not name (pass --output-dir, or name the directory itself as the target)",
                base.display()
            )));
        }
    }
    let real_base = crate::platform::canonicalize(base).ok();
    let mut current = base.to_path_buf();
    for segment in segments {
        current.push(segment);
        if opts.create {
            use crate::platform::DirBuilderExt;
            match std::fs::DirBuilder::new().mode(0o755).create(&current) {
                Ok(()) => created.push(current.clone()),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(OutputBaseError::io(&error, "mkdir", &current)),
            }
        }
        let absent_ends = !opts.create && opts.absent_ends_chain;
        if !check_output_step(&current, base, real_base.as_deref(), opts.vet_ownership.as_deref_mut(), absent_ends)? {
            return Ok(());
        }
    }
    Ok(())
}

fn check_output_step(
    path: &Path,
    base: &Path,
    real_base: Option<&Path>,
    ctx: Option<&mut TrustCtx>,
    absent_ends: bool,
) -> Result<bool, OutputBaseError> {
    let problem = match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Some("is a symlink".to_string()),
        Ok(meta) if !meta.is_dir() => Some("is not a directory".to_string()),
        Ok(meta) => ctx.and_then(|ctx| trust::ownership_problem(&meta, path, ctx, base)),
        Err(error) => {
            if absent_ends && super::is_missing(&error) {
                return Ok(false);
            }
            Some(format!("could not be examined ({})", super::io_message(&error, "lstat", path)))
        }
    };
    if let Some(problem) = problem {
        return Err(OutputBaseError::escapes(format!("output location {} {problem} \u{2014} refusing to write there", path.display())));
    }
    check_inside(path, base, "output location", real_base)?;
    Ok(true)
}

fn check_inside(path: &Path, base: &Path, label: &str, real_base: Option<&Path>) -> Result<(), OutputBaseError> {
    let resolved = crate::platform::canonicalize(path);
    let base_real = match real_base {
        Some(real) => Ok(real.to_path_buf()),
        None => crate::platform::canonicalize(base),
    };
    let (resolved, base_real) = match (resolved, base_real) {
        (Ok(a), Ok(b)) => (a, b),
        (Err(error), _) => {
            return Err(OutputBaseError::escapes(format!(
                "{label} {} could not be resolved ({}) \u{2014} refusing to write there",
                path.display(),
                super::io_message(&error, "realpath", path)
            )))
        }
        (_, Err(error)) => {
            return Err(OutputBaseError::escapes(format!(
                "{label} {} could not be resolved ({}) \u{2014} refusing to write there",
                path.display(),
                super::io_message(&error, "realpath", base)
            )))
        }
    };
    if !is_within(&resolved, &base_real) {
        return Err(OutputBaseError::escapes(format!(
            "{label} {} resolves to {}, outside {} \u{2014} refusing to write there (is it a symlink?)",
            path.display(),
            resolved.display(),
            base_real.display()
        )));
    }
    Ok(())
}

pub(crate) fn rollback_created(created: &[PathBuf]) {
    for path in created.iter().rev() {
        match std::fs::remove_dir(path) {
            Ok(()) => {}
            Err(error) if super::is_missing(&error) => {}
            Err(_) => return,
        }
    }
}

pub(crate) fn has_component_entry(dir: &Path) -> bool {
    PLUGIN_ENTRIES.iter().filter(|name| **name != ".claude-plugin").any(|name| std::fs::symlink_metadata(dir.join(name)).is_ok())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Target {
    pub(crate) target_dir: PathBuf,
    pub(crate) plugin_root: Option<PathBuf>,
    pub(crate) untrusted_manifest_dir: Option<PathBuf>,
    pub(crate) target_resolved: bool,
    pub(crate) enclosing_verdict: Option<EnclosingVerdict>,
    pub(crate) target_is_case_file: bool,
}

fn vet_installed_root(target: &str, vouched: &[PathBuf]) -> Result<(), Refusal> {
    let cwd = super::cwd();
    let mut anchors = vec![crate::config::config_dir()];
    anchors.extend(vouched.iter().cloned());
    let resolved = super::resolve_lexically(&cwd, target);
    super::vet_repo_path(&cwd, &resolved.to_string_lossy(), "target", &anchors)
}

pub(crate) fn resolve_target(
    target: &str,
    plugin_id: Option<&str>,
    ctx: &mut TrustCtx,
    vouched: &[PathBuf],
) -> Result<Target, Refusal> {
    let cwd = super::cwd();
    let mut path = super::resolve_lexically(&cwd, target);
    match plugin_id {
        None => super::vet_repo_path(&cwd, target, "target", &[])?,
        Some(_) => vet_installed_root(target, vouched)?,
    }
    match discover::resolve_case_path(&path) {
        Ok(real) => path = real,
        Err(error) => {
            if !super::is_access_error(&error) {
                crate::skills::debug_log_at("WARN", &format!(
                    "plugin eval: could not resolve {} to find its plugin: {}",
                    display(&path),
                    super::io_message(&error, "realpath", &path)
                ));
            }
            return Ok(Target {
                target_is_case_file: plugin_id.is_none() && discover::is_case_file(&path),
                plugin_root: plugin_id.map(|_| path.clone()),
                target_dir: path,
                untrusted_manifest_dir: None,
                target_resolved: false,
                enclosing_verdict: None,
            });
        }
    }
    if plugin_id.is_some() {
        return Ok(Target {
            plugin_root: Some(path.clone()),
            target_dir: path,
            untrusted_manifest_dir: None,
            target_resolved: true,
            enclosing_verdict: None,
            target_is_case_file: false,
        });
    }
    let is_case_file = discover::is_case_file(&path);
    let dir = if is_case_file { path.parent().unwrap_or(&path).to_path_buf() } else { path.clone() };
    if !is_case_file && ctx.consent_root.is_none() {
        ctx.consent_root = Some(dir.clone());
    }
    let stop = discover::within_real_cwd(&dir, ctx);
    let as_typed = super::resolve_lexically(&discover::real_cwd(ctx), target);
    let typed_dir = if is_case_file { as_typed.parent().unwrap_or(&as_typed).to_path_buf() } else { as_typed };
    let mut nearest: Option<PathBuf> = None;
    if typed_dir != dir {
        let typed_stop = discover::within_real_cwd(&typed_dir, ctx);
        if let Some(found) = discover::nearest_plugin(&typed_dir, Some(&typed_stop), ctx, usize::MAX) {
            nearest = Some(crate::platform::canonicalize(&found).unwrap_or(found));
        }
    }
    if nearest.is_none() {
        nearest = discover::nearest_plugin(&dir, Some(&stop), ctx, usize::MAX);
    }
    let owned = match &nearest {
        Some(found) => trust::owned_by_user(found, ctx, trust::Mode::Core),
        None => false,
    };
    if nearest.is_none() && is_case_file {
        let verdict = discover::enclosing_beyond(&dir, ctx, trust::Mode::Tree, Some(&stop));
        return Ok(Target {
            target_dir: dir,
            target_is_case_file: true,
            plugin_root: verdict.adopted,
            untrusted_manifest_dir: verdict.refused,
            target_resolved: true,
            enclosing_verdict: Some(EnclosingVerdict { adopted: None, refused: None, named_only: verdict.named_only }),
        });
    }
    let enclosing_verdict = match nearest {
        None => Some(discover::enclosing_beyond(&dir, ctx, trust::Mode::Core, None)),
        Some(_) => None,
    };
    Ok(Target {
        target_dir: dir,
        target_is_case_file: is_case_file,
        plugin_root: if owned { nearest.clone() } else { None },
        untrusted_manifest_dir: if owned { None } else { nearest },
        target_resolved: true,
        enclosing_verdict,
    })
}

fn shell_word(text: &str) -> String {
    if text.is_empty() {
        return "''".into();
    }
    if text.chars().all(|ch| ch.is_ascii_alphanumeric() || "_./:=@+,-".contains(ch)) {
        return text.into();
    }
    format!("'{}'", text.replace('\'', "'\"'\"'"))
}

fn command_path(dir: &Path) -> String {
    let rel = relative(&super::cwd(), dir);
    let rel = rel.to_string_lossy();
    if rel.is_empty() {
        return ".".into();
    }
    if rel.starts_with('/') {
        return rel.into_owned();
    }
    if rel == ".." || rel.starts_with("./") || rel.starts_with("../") {
        rel.into_owned()
    } else {
        format!("./{rel}")
    }
}

pub(crate) fn only_scanned_hint(scope: &Path, plugin: &Path, eval_dir: &EvalDir) -> String {
    let arg = shell_word(&command_path(plugin));
    format!(
        "Only {} was scanned; run `claude plugin eval {arg}{}` to scan the whole plugin.\n",
        scope.display(),
        eval_dir.flag_suffix()
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum NameResolution {
    Path(String),
    Plugin { root: PathBuf, plugin_id: String, vouched_roots: Vec<PathBuf> },
    Ambiguous(Vec<String>),
    FolderUnresolved { plugin_id: String, reason: String },
    Refused(String),
}

fn split_id(id: &str) -> Option<(&str, &str)> {
    let mut parts = id.split('@');
    let (name, market) = (parts.next()?, parts.next()?);
    (parts.next().is_none() && !name.is_empty() && !market.is_empty()).then_some((name, market))
}

pub(crate) const SUSPECT_INSTALL_PATH: &str = "is on a network drive, has \".\" or \"..\" in its path, or couldn't be checked";

enum InPlace {
    Folder(PathBuf),
    Unresolved(String),
    Copy,
}

fn in_place_folder(id: &str, records: &[Value]) -> InPlace {
    let Some(record) = records.first() else { return InPlace::Copy };
    let install_path = record.get("installPath").and_then(Value::as_str).unwrap_or_default();
    let root = crate::plugin_market::load_root(id, Path::new(install_path));
    if root == Path::new(install_path) {
        return InPlace::Copy;
    }
    if root.is_dir() {
        InPlace::Folder(root)
    } else {
        InPlace::Unresolved("Its marketplace is a folder whose catalog could not be read, or lists it no more.".into())
    }
}

fn install_path_suspect(path: &str) -> bool {
    path.trim().is_empty()
        || path.split('/').any(|part| part == "." || part == "..")
        || super::is_automounter_path(path)
        || path.starts_with("//")
}

pub(crate) fn resolve_name(target: &str) -> NameResolution {
    if target.contains('/') {
        return NameResolution::Path(target.into());
    }
    let id = split_id(target);
    if id.is_none() && target.contains('@') {
        return NameResolution::Path(target.into());
    }
    let installed = crate::plugin_market::load_installed_state().map(|(_, plugins)| plugins).unwrap_or_default();
    let records_of = |id: &str| -> Vec<Value> {
        installed.get(id).and_then(Value::as_array).cloned().unwrap_or_default()
    };
    if let Some((_, market)) = id {
        if market != "skills-dir" {
            let records = records_of(target);
            if records.is_empty() {
                return NameResolution::Path(target.into());
            }
            match in_place_folder(target, &records) {
                InPlace::Folder(root) => {
                    return NameResolution::Plugin { root, plugin_id: target.into(), vouched_roots: Vec::new() }
                }
                InPlace::Unresolved(reason) => {
                    return NameResolution::FolderUnresolved { plugin_id: target.into(), reason }
                }
                InPlace::Copy => {}
            }
            let cwd = super::cwd();
            let relevant: Vec<&Value> = records
                .iter()
                .filter(|record| {
                    let scope = record.get("scope").and_then(Value::as_str).unwrap_or("user");
                    scope != "project" && scope != "local"
                        || record.get("projectPath").and_then(Value::as_str) == Some(&*cwd.to_string_lossy())
                })
                .collect();
            let candidates: Vec<&Value> = if relevant.is_empty() { records.iter().collect() } else { relevant };
            for record in candidates {
                let install_path = record.get("installPath").and_then(Value::as_str).unwrap_or_default();
                if !install_path_suspect(install_path) {
                    let absolute = super::resolve_lexically(&cwd, install_path);
                    return NameResolution::Plugin { root: absolute, plugin_id: target.into(), vouched_roots: Vec::new() };
                }
            }
            return NameResolution::Refused(target.into());
        }
    }
    let name = id.map_or(target, |(name, _)| name);
    if id.is_some() {
        return NameResolution::Path(target.into());
    }
    let matches: Vec<String> =
        installed.keys().filter(|key| split_id(key).is_some_and(|(n, _)| n == name)).cloned().collect();
    match matches.as_slice() {
        [] => NameResolution::Path(target.into()),
        [only] => resolve_name(only),
        _ => NameResolution::Ambiguous(matches),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("evala-target-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        crate::platform::canonicalize(&dir).unwrap()
    }

    #[test]
    fn eval_dir_spellings() {
        assert_eq!(validate_eval_dir("quality/evals").unwrap(), ("quality/evals".to_string(), vec!["quality".to_string(), "evals".to_string()]));
        assert_eq!(validate_eval_dir("./a//b/").unwrap().1, vec!["a".to_string(), "b".to_string()]);
        assert_eq!(validate_eval_dir(" ").unwrap_err(), "must not be empty");
        assert_eq!(validate_eval_dir("/abs").unwrap_err(), "must be a relative path inside the plugin (e.g. quality/evals), not absolute");
        assert_eq!(validate_eval_dir(".").unwrap_err(), "must name a directory below the plugin root, not the root itself");
        assert_eq!(validate_eval_dir("../x").unwrap_err(), "must stay inside the plugin root (no ..)");
        assert_eq!(
            validate_eval_dir("a b").unwrap_err(),
            "must use plain directory names (a letter or digit first, then letters, digits, . _ - @ +); \"a b\" is not"
        );
        assert_eq!(validate_eval_dir("cases.yaml").unwrap_err(), "must name a directory, not a file (\"cases.yaml\")");
        assert_eq!(validate_eval_dir("skills/evals").unwrap_err(), "must not be inside the plugin's skills/ directory (a loaded component directory)");
        assert_eq!(validate_eval_dir("x/results").unwrap_err(), "must not pass through \"results\", which case discovery always skips");
        assert_eq!(validate_eval_dir("con").unwrap_err(), "\"con\" is a reserved device name on Windows");
    }

    #[test]
    fn manifest_names_the_eval_dir() {
        let root = scratch("manifest");
        std::fs::create_dir_all(root.join(".claude-plugin")).unwrap();
        std::fs::write(root.join(".claude-plugin/plugin.json"), "{\"name\":\"p\",\"experimental\":{\"evals\":\"quality/evals\"}}").unwrap();
        let resolved = resolve_eval_dir(&EvalDirRequest::new(None, Some(root.clone()))).unwrap();
        assert_eq!(resolved.value.segments, vec!["quality".to_string(), "evals".to_string()]);
        assert_eq!(resolved.value.source, EvalDirSource::Manifest);
        assert_eq!(resolved.warning, None);
        std::fs::write(root.join(".claude-plugin/plugin.json"), "{\"name\":\"p\",\"evals\":\"quality/evals\"}").unwrap();
        let resolved = resolve_eval_dir(&EvalDirRequest::new(None, Some(root.clone()))).unwrap();
        assert_eq!(resolved.value, EvalDir::default_dir());
        assert_eq!(
            resolved.warning.unwrap(),
            format!(
                "ignoring the top-level \"evals\" key in {} \u{2014} set it as \"experimental\": {{\"evals\": \"quality/evals\"}} (or pass --eval-dir); using evals/",
                root.join(".claude-plugin").join("plugin.json").display()
            )
        );
        let flag = resolve_eval_dir(&EvalDirRequest::new(Some("../x".into()), Some(root.clone()))).unwrap_err();
        assert_eq!(flag, "--eval-dir must stay inside the plugin root (no ..)");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_declared_component_path_overlapping_the_flag_refuses_it() {
        let root = scratch("overlap");
        std::fs::create_dir_all(root.join(".claude-plugin")).unwrap();
        std::fs::write(root.join(".claude-plugin/plugin.json"), "{\"name\":\"p\",\"commands\":\"./quality\"}").unwrap();
        let mut request = EvalDirRequest::new(Some("quality/evals".into()), Some(root.clone()));
        request.writes_to_plugin = Some(true);
        assert_eq!(
            resolve_eval_dir(&request).unwrap_err(),
            "--eval-dir quality/evals/ overlaps the plugin's declared commands path \"./quality\""
        );
        request.writes_to_plugin = Some(false);
        let resolved = resolve_eval_dir(&request).unwrap();
        assert_eq!(
            resolved.warning.unwrap(),
            "--eval-dir quality/evals/ overlaps the plugin's declared commands path \"./quality\" \u{2014} discovery reads cases from a directory the plugin declares as a component location"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn output_base_refuses_an_existing_leaf_link() {
        let root = scratch("output");
        let mut created = Vec::new();
        make_output_base(&root, &["evals".into(), "results".into(), "t1".into()], &mut created, &mut OutputBaseOptions::default()).unwrap();
        assert_eq!(created, vec![root.join("evals"), root.join("evals/results"), root.join("evals/results/t1")]);
        rollback_created(&created);
        assert!(!root.join("evals").exists());
        std::fs::create_dir_all(root.join("elsewhere")).unwrap();
        crate::platform::symlink(root.join("elsewhere"), root.join("evals")).unwrap();
        let error = make_output_base(&root, &["evals".into(), "results".into()], &mut Vec::new(), &mut OutputBaseOptions::default()).unwrap_err();
        assert!(error.escapes);
        assert_eq!(error.message, format!("output location {} is a symlink \u{2014} refusing to write there", root.join("evals").display()));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_target_inside_a_plugin_finds_its_root() {
        let root = scratch("inside");
        std::fs::create_dir_all(root.join(".claude-plugin")).unwrap();
        std::fs::write(root.join(".claude-plugin/plugin.json"), "{\"name\":\"p\"}").unwrap();
        std::fs::create_dir_all(root.join("evals/one")).unwrap();
        let mut ctx = TrustCtx::new();
        let found = resolve_target(&root.join("evals").to_string_lossy(), None, &mut ctx, &[]).unwrap();
        assert_eq!(found.target_dir, root.join("evals"));
        assert!(found.target_resolved && !found.target_is_case_file);
        assert_eq!(ctx.consent_root, Some(root.join("evals")));
        assert_eq!((found.plugin_root.as_ref(), found.untrusted_manifest_dir.as_ref()), (None, None));
        let verdict = found.enclosing_verdict.unwrap();
        assert_eq!(verdict.adopted.or(verdict.refused).or(verdict.named_only), Some(root.clone()));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
