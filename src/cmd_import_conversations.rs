use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};

use base64::Engine;
use serde_json::{json, Map, Value};

use crate::config;
use crate::console;
use crate::node_path::{basename, join, node_error};

const NAMESPACE: &str = "5f3a2c5e-6b8f-4b27-9c0e-2d7f1a9b3c44";
const MAX_EXPORT_BYTES: u64 = 1_073_741_824;
const CONVERSATION_BUDGET: usize = 67_108_864;
const IMPORT_BUDGET: usize = 4 * CONVERSATION_BUDGET;
const MIN_EDIT_COST: usize = 4096;
const STATE_COPY_COST: usize = 64;
const REPLACE_COST_DIVISOR: usize = 100;
const TITLE_UNITS: usize = 200;
const LANGUAGE_UNITS: usize = 64;
const NAME_ATTEMPTS: usize = 1000;
const SIZE_LIMITED: &str = "_Artifact content from this point on was not imported (size limit)._";
const ZIP_MAX_FILE: u64 = 536_870_912;
const ZIP_MAX_TOTAL: u64 = 1_073_741_824;
const ZIP_MAX_COUNT: usize = 100_000;
const ZIP_MAX_RATIO: f64 = 50.0;
const READ_MAX_BYTES: usize = 262_144;
const READ_MAX_TOKENS: usize = 25_000;
const RESERVED_NAMES: &[&str] = &[
    ".gitconfig", ".gitmodules", ".bashrc", ".bash_profile", ".zshrc", ".zprofile", ".profile", ".zshenv", ".zlogin",
    ".zlogout", ".bash_login", ".bash_aliases", ".bash_logout", ".envrc", ".ripgreprc", ".mcp.json", ".claude.json",
    ".npmrc", ".yarnrc", ".yarnrc.yml", ".pnp.cjs", ".pnp.loader.mjs", ".pnpmfile.cjs", "bunfig.toml", ".bunfig.toml",
    ".bazelrc", ".bazelversion", ".bazeliskrc", ".pre-commit-config.yaml", "lefthook.yml", ".lefthook.yml",
    "lefthook.yaml", ".lefthook.yaml", "gradle-wrapper.properties", "maven-wrapper.properties", ".devcontainer.json",
    "pyrightconfig.json", "agents.md", "agents.override.md", "gemini.md", ".cursorrules", "claude.md", "claude.local.md",
    "architecture.md",
    ".git", "project-instructions.md", ".windsurfrules", ".clinerules", ".gemini", ".cursor", ".worktreeinclude",
];
const LANGUAGE_EXTENSIONS: &[(&str, &str)] = &[
    ("python", ".py"), ("py", ".py"), ("javascript", ".js"), ("js", ".js"), ("typescript", ".ts"), ("ts", ".ts"),
    ("jsx", ".jsx"), ("tsx", ".tsx"), ("html", ".html"), ("css", ".css"), ("json", ".json"), ("yaml", ".yaml"),
    ("yml", ".yml"), ("toml", ".toml"), ("xml", ".xml"), ("markdown", ".md"), ("md", ".md"), ("bash", ".sh"),
    ("sh", ".sh"), ("shell", ".sh"), ("sql", ".sql"), ("java", ".java"), ("c", ".c"), ("cpp", ".cpp"), ("c++", ".cpp"),
    ("csharp", ".cs"), ("c#", ".cs"), ("go", ".go"), ("rust", ".rs"), ("ruby", ".rb"), ("php", ".php"),
    ("swift", ".swift"), ("kotlin", ".kt"), ("r", ".r"), ("svg", ".svg"), ("mermaid", ".mmd"),
];

pub fn run(rest: &[String]) -> i32 {
    let mut export = None;
    let mut cwd = None;
    let mut dry_run = false;
    let mut ended = false;
    let mut index = 0;
    while index < rest.len() {
        let arg = &rest[index];
        if !ended && arg == "--" {
            ended = true;
        } else if !ended && arg == "--dry-run" {
            dry_run = true;
        } else if !ended && arg == "--cwd" {
            index += 1;
            cwd = rest.get(index).cloned();
        } else if let Some(value) = arg.strip_prefix("--cwd=").filter(|_| !ended) {
            cwd = Some(value.to_string());
        } else if export.is_none() && (ended || !arg.starts_with('-') || arg == "-") {
            export = Some(arg.clone());
        }
        index += 1;
    }
    let Some(export) = export else {
        eprintln!("error: missing required argument 'exportPath'");
        return 1;
    };
    if !env_truthy("CLAUDE_IMPORT_CONVERSATIONS") {
        console::cli_failure("import-conversations is not enabled");
        return 1;
    }
    let Some(cwd) = cwd.filter(|cwd| !cwd.is_empty()) else {
        console::cli_failure("--cwd is required");
        return 1;
    };
    let anchor = crate::unicode_norm::nfc(
        &crate::platform::canonicalize(&cwd).map(|real| real.to_string_lossy().into_owned()).unwrap_or(cwd),
    );
    let summary = match import(&export, &anchor, dry_run) {
        Ok(summary) => summary,
        Err(message) => {
            let first = message.split('\n').next().unwrap_or_default();
            let shown = truncate_units(&crate::cmd_purge::sanitize(first), 400);
            let too_large = message.starts_with("export file exceeds MAX_EXPORT_BYTES")
                || message.starts_with("Archive total size is too large")
                || message.starts_with("Suspicious compression ratio detected")
                || message.starts_with("Archive contains too many files")
                || (message.starts_with("File \"") && message.contains("is too large:"));
            let verdict = if too_large {
                "Import failed: the export exceeds the import size limit (IMPORT_TOO_LARGE)"
            } else if message.starts_with("ENOSPC:") {
                "Import failed: not enough disk space (IMPORT_NO_SPACE)"
            } else {
                "Import failed (IMPORT_ERROR)"
            };
            eprint!("import-conversations failed: {shown}\n{verdict}\n");
            return 1;
        }
    };
    let prefix = if dry_run { "[dry-run] " } else { "" };
    let counts = &summary.counts;
    let mut stdout = std::io::stdout().lock();
    let _ = writeln!(
        stdout,
        "{prefix}imported: conversations={} skipped={} messages={} projects={} docs={} files={} artifacts={}",
        counts.conversations, counts.skipped, counts.messages, counts.projects, counts.docs, counts.files, counts.artifacts
    );
    let session_ids: Vec<String> =
        summary.jsonl_paths.iter().map(|path| basename(path).trim_end_matches(".jsonl").to_string()).collect();
    let line = json!({
        "sessionIds": session_ids,
        "titles": summary.titles,
        "jsonlPaths": summary.jsonl_paths,
        "createdAts": summary.created_ats,
        "updatedAts": summary.updated_ats,
        "cwd": anchor,
        "projects": summary.project_list,
        "conversationProjects": summary.conversation_projects,
        "attachmentFiles": summary.attachment_files,
        "counts": {
            "conversations": counts.conversations, "projects": counts.projects, "files": counts.files,
            "docs": counts.docs, "artifacts": counts.artifacts, "fileEditsFailed": counts.file_edits_failed,
            "skipped": counts.skipped,
        },
    });
    let _ = writeln!(stdout, "{line}");
    let _ = stdout.flush();
    if !summary.manifest_diff.is_empty() {
        eprint!(
            "manifest mismatch:\n  {}\nImport completed with mismatches (IMPORT_MANIFEST_MISMATCH)\n",
            summary.manifest_diff.join("\n  ")
        );
        return 1;
    }
    0
}

fn env_truthy(name: &str) -> bool {
    crate::runtime_env::var(name).is_ok_and(|value| matches!(value.trim().to_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

struct FileRef {
    uuid: String,
    name: Option<String>,
}

#[derive(Clone, Default)]
struct ToolInput {
    id: Option<String>,
    command: Option<String>,
    content: Option<String>,
    old_str: Option<String>,
    new_str: Option<String>,
    title: Option<String>,
    kind: Option<String>,
    language: Option<String>,
    path: Option<String>,
    file_text: Option<String>,
}

struct Block {
    kind: String,
    text: Option<String>,
    name: Option<String>,
    input: Option<ToolInput>,
}

struct Message {
    uuid: String,
    parent: Option<String>,
    sender: String,
    text: String,
    content: Vec<Block>,
    created_at: String,
    attachments: Vec<(String, String)>,
    files: Vec<FileRef>,
}

struct Conversation {
    uuid: String,
    name: String,
    created_at: Option<String>,
    updated_at: Option<String>,
    project: Option<String>,
    messages: Vec<Message>,
}

struct Project {
    uuid: String,
    name: String,
    prompt_template: Option<String>,
    docs: Vec<(Option<String>, String)>,
    files: Vec<FileRef>,
}

struct Manifest {
    conversations: Vec<f64>,
    projects: Vec<f64>,
}

struct Export {
    manifest: Manifest,
    conversations: Vec<Conversation>,
    projects: Vec<Project>,
    files: Vec<(String, Vec<u8>)>,
}

fn text(value: Option<&Value>) -> Option<String> {
    value.and_then(Value::as_str).map(str::to_string)
}

fn list<T>(value: Option<&Value>, item: impl Fn(&Value) -> Option<T>) -> Vec<T> {
    value.and_then(Value::as_array).map(|items| items.iter().filter_map(item).collect()).unwrap_or_default()
}

fn file_ref(value: &Value) -> Option<FileRef> {
    let object = value.as_object()?;
    Some(FileRef { uuid: text(object.get("file_uuid"))?, name: text(object.get("file_name")) })
}

fn message(value: &Value) -> Option<Message> {
    let object = value.as_object()?;
    Some(Message {
        uuid: text(object.get("uuid"))?,
        parent: text(object.get("parent_message_uuid")),
        sender: text(object.get("sender")).unwrap_or_else(|| "assistant".into()),
        text: text(object.get("text")).unwrap_or_default(),
        content: list(object.get("content"), |block| {
            let block = block.as_object()?;
            Some(Block {
                kind: text(block.get("type"))?,
                text: text(block.get("text")),
                name: text(block.get("name")),
                input: block.get("input").and_then(Value::as_object).map(|input| ToolInput {
                    id: text(input.get("id")),
                    command: text(input.get("command")),
                    content: text(input.get("content")),
                    old_str: text(input.get("old_str")),
                    new_str: text(input.get("new_str")),
                    title: text(input.get("title")),
                    kind: text(input.get("type")),
                    language: text(input.get("language")),
                    path: text(input.get("path")),
                    file_text: text(input.get("file_text")),
                }),
            })
        }),
        created_at: text(object.get("created_at")).unwrap_or_default(),
        attachments: list(object.get("attachments"), |attachment| {
            let attachment = attachment.as_object()?;
            Some((text(attachment.get("file_name")).unwrap_or_default(), text(attachment.get("extracted_content"))?))
        }),
        files: list(object.get("files"), file_ref),
    })
}

fn conversation(value: &Value) -> Option<Conversation> {
    let object = value.as_object()?;
    Some(Conversation {
        uuid: text(object.get("uuid"))?,
        name: text(object.get("name")).unwrap_or_default(),
        created_at: text(object.get("created_at")),
        updated_at: text(object.get("updated_at")),
        project: text(object.get("project_uuid")),
        messages: list(object.get("chat_messages"), message),
    })
}

fn project(value: &Value) -> Option<Project> {
    let object = value.as_object()?;
    Some(Project {
        uuid: text(object.get("uuid"))?,
        name: text(object.get("name")).unwrap_or_default(),
        prompt_template: text(object.get("prompt_template")),
        docs: list(object.get("docs"), |doc| {
            let doc = doc.as_object()?;
            Some((text(doc.get("filename")), text(doc.get("content"))?))
        }),
        files: list(object.get("files"), file_ref),
    })
}

fn manifest(value: Option<&Value>, conversations: &[Conversation], projects: &[Project]) -> Manifest {
    let counts = |value: Option<&Value>, field: &str| -> Option<Vec<f64>> {
        value?.as_array()?.iter().map(|item| item.as_object()?.get(field)?.as_f64()).collect()
    };
    if let Some(object) = value.and_then(Value::as_object) {
        if let (Some(conversations), Some(projects)) =
            (counts(object.get("conversations"), "message_count"), counts(object.get("projects"), "doc_count"))
        {
            return Manifest { conversations, projects };
        }
    }
    Manifest {
        conversations: conversations.iter().map(|conversation| conversation.messages.len() as f64).collect(),
        projects: projects.iter().filter(|project| project_dir(project).is_some()).map(|project| project.docs.len() as f64).collect(),
    }
}

fn read_export(path: &str) -> Result<Export, String> {
    let size = std::fs::metadata(path).map_err(|error| node_error(&error, "stat", path))?.len();
    if size > MAX_EXPORT_BYTES {
        return Err("export file exceeds MAX_EXPORT_BYTES".into());
    }
    let bytes = std::fs::read(path).map_err(|error| node_error(&error, "open", path))?;
    if !path.ends_with(".zip") {
        let root: Value = serde_json::from_str(&String::from_utf8_lossy(&bytes)).map_err(|_| "export file is not valid JSON".to_string())?;
        let conversations = list(root.get("conversations"), conversation);
        let projects = list(root.get("projects"), project);
        let manifest = manifest(root.get("manifest"), &conversations, &projects);
        return Ok(Export { manifest, conversations, projects, files: Vec::new() });
    }
    let entries = unzip(&bytes)?;
    let parsed = |name: &str| -> Option<Value> {
        entries.iter().find(|(entry, _)| entry == name).and_then(|(_, bytes)| serde_json::from_slice::<Value>(bytes).ok()).filter(|value| !value.is_null())
    };
    let conversations_value = match entries.iter().find(|(entry, _)| entry == "conversations.json") {
        Some((_, bytes)) => Some(
            serde_json::from_str::<Value>(&String::from_utf8_lossy(bytes))
                .map_err(|_| "export conversations.json is not valid JSON".to_string())?,
        ),
        None => None,
    };
    let projects_value = parsed("projects.json").unwrap_or_else(|| {
        let mut all = Vec::new();
        for (name, _) in &entries {
            if name.starts_with("projects/") && name.ends_with(".json") {
                match parsed(name) {
                    Some(Value::Array(items)) => all.extend(items),
                    Some(value) => all.push(value),
                    None => {}
                }
            }
        }
        Value::Array(all)
    });
    let conversations = list(conversations_value.as_ref(), conversation);
    let projects = list(Some(&projects_value), project);
    let manifest = manifest(parsed("manifest.json").as_ref(), &conversations, &projects);
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    for (name, bytes) in entries {
        if !name.starts_with("files/") || name.ends_with('/') {
            continue;
        }
        let leaf = basename(&name);
        if !leaf.is_empty() && leaf.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-') {
            match files.iter().position(|slot| slot.0 == leaf) {
                Some(at) => files[at].1 = bytes,
                None => files.push((leaf, bytes)),
            }
        }
    }
    Ok(Export { manifest, conversations, projects, files })
}

fn zip_error(detail: Option<&str>) -> String {
    match detail {
        None => "invalid zip data".into(),
        Some(detail) => format!("invalid zip data: {detail}"),
    }
}

fn u16_at(data: &[u8], at: usize) -> Result<usize, String> {
    data.get(at..at + 2).map(|bytes| u16::from_le_bytes([bytes[0], bytes[1]]) as usize).ok_or_else(|| zip_error(None))
}

fn u32_at(data: &[u8], at: usize) -> Result<u64, String> {
    data.get(at..at + 4).map(|bytes| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as u64).ok_or_else(|| zip_error(None))
}

fn u64_at(data: &[u8], at: usize) -> Result<u64, String> {
    Ok(u32_at(data, at)? + u32_at(data, at + 4)? * 4_294_967_296)
}

pub(crate) fn unzip(data: &[u8]) -> Result<Vec<(String, Vec<u8>)>, String> {
    let mut entries = Vec::new();
    if data.len() < 22 {
        return Err(zip_error(None));
    }
    let mut end = data.len() - 22;
    while u32_at(data, end)? != 0x0605_4b50 {
        if end == 0 || data.len() - end > 65_557 {
            return Err(zip_error(None));
        }
        end -= 1;
    }
    let mut count = u16_at(data, end + 8)?;
    if count == 0 {
        return Ok(entries);
    }
    let mut offset = u32_at(data, end + 16)? as usize;
    let mut zip64 = false;
    if (offset == 0xffff_ffff || count == 0xffff) && end >= 20 && u32_at(data, end - 20)? == 0x0706_4b50 {
        let locator = u32_at(data, end - 12)? as usize;
        if locator + 56 <= data.len() && u32_at(data, locator)? == 0x0606_4b50 {
            zip64 = true;
            count = u32_at(data, locator + 32)? as usize;
            offset = u32_at(data, locator + 48)? as usize;
        }
    }
    let (mut files, mut total) = (0usize, 0u64);
    for _ in 0..count {
        if u32_at(data, offset)? != 0x0201_4b50 {
            return Err(zip_error(None));
        }
        let flags = u16_at(data, offset + 8)?;
        let method = u16_at(data, offset + 10)?;
        let name_len = u16_at(data, offset + 28)?;
        let extra_len = u16_at(data, offset + 30)?;
        let comment_len = u16_at(data, offset + 32)?;
        let name_start = offset + 46;
        let raw_name = data.get(name_start..name_start + name_len).ok_or_else(|| zip_error(None))?;
        let name = if flags & 0x800 != 0 {
            String::from_utf8_lossy(raw_name).into_owned()
        } else {
            raw_name.iter().map(|byte| *byte as char).collect()
        };
        let mut compressed = u32_at(data, offset + 20)?;
        let mut original = u32_at(data, offset + 24)?;
        let mut local = u32_at(data, offset + 42)?;
        let after_name = name_start + name_len;
        if zip64 && compressed == 0xffff_ffff {
            let extra_end = after_name + extra_len;
            let mut at = after_name;
            while at + 4 <= extra_end && u16_at(data, at)? != 1 {
                at += 4 + u16_at(data, at + 2)?;
            }
            if at + 28 > extra_end {
                return Err(zip_error(None));
            }
            original = u64_at(data, at + 4)?;
            compressed = u64_at(data, at + 12)?;
            local = u64_at(data, at + 20)?;
        }
        offset = after_name + extra_len + comment_len;
        files += 1;
        let shown = truncate_units(&name, 120);
        let mut problem = None;
        if files > ZIP_MAX_COUNT {
            problem = Some(format!("Archive contains too many files: {files} (max: {ZIP_MAX_COUNT})"));
        }
        if !safe_entry_name(&name) {
            problem = Some(format!("Unsafe file path detected: \"{shown}\". Path traversal or absolute paths are not allowed."));
        }
        if original > ZIP_MAX_FILE {
            problem = Some(format!(
                "File \"{shown}\" is too large: {}MB (max: {}MB)",
                (original as f64 / 1024.0 / 1024.0).round(),
                ZIP_MAX_FILE / 1024 / 1024
            ));
        }
        total += original;
        if total > ZIP_MAX_TOTAL {
            problem = Some(format!(
                "Archive total size is too large: {}MB (max: {}MB)",
                (total as f64 / 1024.0 / 1024.0).round(),
                ZIP_MAX_TOTAL / 1024 / 1024
            ));
        }
        let ratio = total as f64 / data.len() as f64;
        if ratio > ZIP_MAX_RATIO {
            problem = Some(format!("Suspicious compression ratio detected: {ratio:.1}:1 (max: {ZIP_MAX_RATIO}:1). This may be a zip bomb."));
        }
        if let Some(problem) = problem {
            return Err(problem);
        }
        let local = local as usize;
        let body = local + 30 + u16_at(data, local + 26)? + u16_at(data, local + 28)?;
        let stored = data.get(body..body + compressed as usize).ok_or_else(|| zip_error(None))?;
        let bytes = match method {
            0 => {
                if compressed != original {
                    return Err(zip_error(Some("stored entry size mismatch")));
                }
                stored.to_vec()
            }
            8 if compressed == 0 && original == 0 => Vec::new(),
            8 => {
                let mut out = Vec::new();
                flate2::read::DeflateDecoder::new(stored)
                    .take(original.max(1) + 1)
                    .read_to_end(&mut out)
                    .map_err(|_| zip_error(Some("Z_DATA_ERROR")))?;
                if out.len() as u64 > original.max(1) {
                    return Err(zip_error(Some("entry larger than declared")));
                }
                out
            }
            other => return Err(zip_error(Some(&format!("unsupported compression method {other}")))),
        };
        match entries.iter().position(|slot| slot.0 == name) {
            Some(at) => entries[at].1 = bytes,
            None => entries.push((name, bytes)),
        }
    }
    Ok(entries)
}

fn safe_entry_name(name: &str) -> bool {
    let parts: Vec<&str> = name.split(['/', '\\']).collect();
    if parts.iter().any(|part| *part == "..") {
        return false;
    }
    if parts.iter().any(|part| part.starts_with(".. ") && part[3..].chars().all(|ch| ch == ' ' || ch == '.')) {
        return false;
    }
    !crate::node_path::normalize(name).starts_with('/')
}

fn safe_chars(name: &str) -> String {
    let mut out = String::new();
    let mut in_run = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
            out.push(ch);
            in_run = false;
        } else if !in_run {
            out.push('_');
            in_run = true;
        }
    }
    out
}

fn safe_name(name: &str) -> String {
    let cut = truncate_bytes_ascii(&safe_chars(name), 128);
    if cut.is_empty() { "file".into() } else { cut }
}

fn truncate_bytes_ascii(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

fn strip_trailing_dots(text: &str) -> &str {
    text.trim_end_matches(|ch: char| ch == '.' || ch.is_whitespace())
}

fn defang(name: &str) -> String {
    let folded = name.to_lowercase().replace('\u{131}', "i").replace('\u{17f}', "s");
    let folded = strip_trailing_dots(&folded);
    let stem = folded.split('.').next().unwrap_or_default().trim_end_matches(' ');
    let device = regex::Regex::new(r"(?i)^(con|prn|aux|nul|com[0-9\u{b9}\u{b2}\u{b3}]|lpt[0-9\u{b9}\u{b2}\u{b3}])$").expect("valid pattern");
    if RESERVED_NAMES.contains(&folded) || folded.starts_with(".claude") || device.is_match(stem) {
        format!("imported-{name}")
    } else {
        name.to_string()
    }
}

fn upload_name(uuid: &str, name: Option<&str>) -> String {
    match name.filter(|name| !name.is_empty()) {
        Some(name) => format!("{uuid}-{}", safe_name(name)),
        None => uuid.to_string(),
    }
}

fn has_alnum(text: &str) -> bool {
    text.chars().any(|ch| ch.is_ascii_alphanumeric())
}

fn slug(name: &str) -> String {
    let lower = name.to_lowercase();
    let mut out = String::new();
    let mut dash = false;
    for ch in lower.chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            out.push(ch);
            dash = false;
        } else if !dash {
            out.push('-');
            dash = true;
        }
    }
    out.trim_matches('-').chars().take(40).collect()
}

fn project_dir(project: &Project) -> Option<String> {
    let base = slug(&project.name);
    let name = format!("{}-{}", if base.is_empty() { "project" } else { &base }, project.uuid);
    (name.len() <= 200 && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')).then_some(name)
}

fn truncate_units(text: &str, max: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let width = ch.len_utf16();
        if used + width > max {
            break;
        }
        out.push(ch);
        used += width;
    }
    out
}

fn units(text: &str) -> usize {
    text.encode_utf16().count()
}

fn display_title(text: &str, max: usize) -> String {
    // `\p{Cs}` is left out: Rust's regex has no surrogate class, and a Rust
    // string cannot hold a lone surrogate for it to match anyway.
    static INVISIBLE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"[\p{Cc}\p{Cf}\p{Co}\p{Cn}\x{2028}\x{2029}\p{Default_Ignorable_Code_Point}\x{2800}]+").expect("valid pattern")
    });
    static SPACE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"\s+").expect("valid pattern"));
    let stripped = crate::cmd_purge::sanitize(text);
    let spaced = INVISIBLE.replace_all(&stripped, " ").replace('`', "");
    truncate_units(SPACE.replace_all(&spaced, " ").trim(), max).trim().to_string()
}

fn derived_id(name: &str) -> String {
    let namespace: Vec<u8> = (0..16).map(|index| u8::from_str_radix(&NAMESPACE.replace('-', "")[index * 2..index * 2 + 2], 16).unwrap_or(0)).collect();
    let mut input = namespace;
    input.extend_from_slice(name.as_bytes());
    let mut hash = sha1(&input);
    hash[6] = (hash[6] & 0x0f) | 0x50;
    hash[8] = (hash[8] & 0x3f) | 0x80;
    let hex: String = hash[..16].iter().map(|byte| format!("{byte:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..32])
}

fn sha1(data: &[u8]) -> [u8; 20] {
    let mut state: [u32; 5] = [0x6745_2301, 0xEFCD_AB89, 0x98BA_DCFE, 0x1032_5476, 0xC3D2_E1F0];
    let mut message = data.to_vec();
    let bits = (data.len() as u64).wrapping_mul(8);
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bits.to_be_bytes());
    for chunk in message.chunks(64) {
        let mut words = [0u32; 80];
        for (index, word) in chunk.chunks(4).enumerate() {
            words[index] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for index in 16..80 {
            words[index] = (words[index - 3] ^ words[index - 8] ^ words[index - 14] ^ words[index - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = state;
        for (index, word) in words.iter().enumerate() {
            let (f, k) = match index {
                0..=19 => ((b & c) | (!b & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let next = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(*word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = next;
        }
        for (slot, value) in state.iter_mut().zip([a, b, c, d, e]) {
            *slot = slot.wrapping_add(value);
        }
    }
    let mut out = [0u8; 20];
    for (index, word) in state.iter().enumerate() {
        out[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

#[derive(Clone)]
struct Artifact {
    file: bool,
    title: String,
    kind: String,
    language: String,
    content: String,
    version: usize,
    final_version: bool,
}

struct Replay {
    texts: Vec<Vec<Option<String>>>,
    kept: Vec<(usize, usize, usize)>,
    edits_failed: usize,
    arena: Vec<Artifact>,
}

struct Budget {
    spent: usize,
}

fn replace_first(haystack: &str, needle: &str, with: &str) -> String {
    match haystack.find(needle) {
        Some(at) => format!("{}{with}{}", &haystack[..at], &haystack[at + needle.len()..]),
        None => haystack.to_string(),
    }
}

fn artifact_update(current: Option<&str>, old: Option<&str>, new: Option<&str>) -> Option<String> {
    let new = new?;
    let Some(current) = current else { return Some(new.to_string()) };
    let old = old?;
    let needle = if current.contains(old) { old } else { old.trim() };
    if needle.is_empty() {
        return None;
    }
    Some(replace_first(current, needle, new))
}

fn file_replace(current: Option<&str>, old: Option<&str>, new: Option<&str>) -> Option<String> {
    let (current, old) = (current?, old?);
    if old.is_empty() {
        return None;
    }
    let at = current.find(old)?;
    if current[at + old.len()..].contains(old) {
        return None;
    }
    Some(format!("{}{}{}", &current[..at], new.unwrap_or(""), &current[at + old.len()..]))
}

fn replay(messages: &[Message], budget: &mut Budget) -> Replay {
    let mut first: HashMap<&str, usize> = HashMap::new();
    for (index, message) in messages.iter().enumerate() {
        first.entry(message.uuid.as_str()).or_insert(index);
    }
    let parent_of = |index: usize| -> Option<usize> {
        let parent = first.get(messages[index].parent.as_deref()?).copied()?;
        (parent != index).then_some(parent)
    };
    let mut children: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut roots = Vec::new();
    for index in 0..messages.len() {
        match parent_of(index) {
            None => roots.push(index),
            Some(parent) => children.entry(parent).or_default().push(index),
        }
    }
    let mut tip = messages.len().wrapping_sub(1);
    for _ in 0..messages.len() {
        match children.get(&tip).and_then(|kids| kids.last()) {
            Some(last) => tip = *last,
            None => break,
        }
    }
    let mut arena: Vec<Artifact> = Vec::new();
    let mut texts_at: Vec<Vec<Option<usize>>> = messages.iter().map(|message| vec![None; message.content.len()]).collect();
    let mut tip_state: HashMap<String, usize> = HashMap::new();
    let mut visited: HashSet<usize> = HashSet::new();
    let mut spent = 0usize;
    let mut marked_blocks: Vec<(usize, usize)> = Vec::new();
    let mut edits_failed = 0;

    let mut walk = |start: usize,
                    arena: &mut Vec<Artifact>,
                    texts_at: &mut Vec<Vec<Option<usize>>>,
                    tip_state: &mut HashMap<String, usize>,
                    visited: &mut HashSet<usize>,
                    budget: &mut Budget| {
        let mut stack = vec![(start, HashMap::<String, usize>::new(), false)];
        while let Some((index, inherited, marked)) = stack.pop() {
            if !visited.insert(index) {
                continue;
            }
            let mut state = inherited;
            let mut marked = marked;
            let mut copied = false;
            let message = &messages[index];
            if message.sender != "human" {
                for (block_index, block) in message.content.iter().enumerate() {
                    let (Some(input), "tool_use") = (block.input.as_ref(), block.kind.as_str()) else { continue };
                    let name = block.name.as_deref().unwrap_or_default();
                    let is_artifact = name == "artifacts";
                    let is_file = name == "create_file" || name == "str_replace";
                    let key = if is_artifact && input.id.is_some() {
                        format!("artifact:{}", input.id.as_deref().unwrap_or_default())
                    } else if is_file && input.path.is_some() {
                        format!("file:{}", input.path.as_deref().unwrap_or_default())
                    } else {
                        continue;
                    };
                    let over = |spent: usize, budget: &Budget| spent > CONVERSATION_BUDGET || budget.spent > IMPORT_BUDGET;
                    if over(spent, budget) {
                        if !marked {
                            marked_blocks.push((index, block_index));
                            marked = true;
                        }
                        continue;
                    }
                    let previous = state.get(&key).map(|slot| arena[*slot].clone());
                    let previous_len = previous.as_ref().map_or(0, |artifact| units(&artifact.content));
                    let replace_cost = if (is_artifact && input.command.as_deref() == Some("update") && input.content.as_deref().unwrap_or("").is_empty())
                        || name == "str_replace"
                    {
                        (previous_len * input.old_str.as_deref().map_or(0, units)).div_ceil(REPLACE_COST_DIVISOR)
                    } else {
                        0
                    };
                    let cost = MIN_EDIT_COST
                        .max(input.content.as_deref().map_or(0, units))
                        .max(input.file_text.as_deref().map_or(0, units))
                        .max(previous_len)
                        + replace_cost;
                    spent += cost;
                    budget.spent += cost;
                    if over(spent, budget) {
                        if !marked {
                            marked_blocks.push((index, block_index));
                            marked = true;
                        }
                        continue;
                    }
                    let current = previous.as_ref().map(|artifact| artifact.content.as_str());
                    let content = if is_artifact {
                        match input.command.as_deref() {
                            Some("create" | "rewrite") => input.content.as_deref().map(|content| content.trim_start().to_string()),
                            Some("update") => match input.content.as_deref().filter(|content| !content.is_empty()) {
                                Some(content) => Some(content.to_string()),
                                None => artifact_update(current, input.old_str.as_deref(), input.new_str.as_deref()),
                            },
                            _ => None,
                        }
                    } else if name == "create_file" {
                        input.file_text.clone()
                    } else {
                        let replaced = file_replace(current, input.old_str.as_deref(), input.new_str.as_deref());
                        if replaced.is_none() && previous.is_some() {
                            edits_failed += 1;
                        }
                        replaced
                    };
                    let Some(content) = content else { continue };
                    let title = previous.as_ref().map(|artifact| artifact.title.clone()).unwrap_or_else(|| {
                        let raw = if is_artifact {
                            input.title.clone().unwrap_or_default()
                        } else {
                            input.path.as_deref().unwrap_or("").split(['/', '\\']).next_back().unwrap_or("").to_string()
                        };
                        let shown = display_title(&raw, TITLE_UNITS);
                        if shown.is_empty() { "Untitled".into() } else { shown }
                    });
                    let artifact = Artifact {
                        file: previous.as_ref().map_or(!is_artifact, |artifact| artifact.file),
                        title,
                        kind: previous.as_ref().map(|artifact| artifact.kind.clone()).unwrap_or_else(|| if is_artifact { input.kind.clone().unwrap_or_default() } else { String::new() }),
                        language: previous.as_ref().map(|artifact| artifact.language.clone()).unwrap_or_else(|| if is_artifact { input.language.clone().unwrap_or_default() } else { String::new() }),
                        content,
                        version: previous.as_ref().map_or(0, |artifact| artifact.version) + 1,
                        final_version: false,
                    };
                    if !copied {
                        spent += state.len() * STATE_COPY_COST;
                        budget.spent += state.len() * STATE_COPY_COST;
                        copied = true;
                    }
                    arena.push(artifact);
                    state.insert(key, arena.len() - 1);
                    texts_at[index][block_index] = Some(arena.len() - 1);
                }
            }
            if index == tip {
                *tip_state = state.clone();
            }
            let kids = children.get(&index).cloned().unwrap_or_default();
            if kids.iter().all(|kid| visited.contains(kid)) {
                for slot in state.values() {
                    arena[*slot].final_version = true;
                }
            }
            for kid in kids.iter().rev() {
                stack.push((*kid, state.clone(), marked));
            }
        }
    };
    for root in roots {
        walk(root, &mut arena, &mut texts_at, &mut tip_state, &mut visited, budget);
    }
    for index in 0..messages.len() {
        if visited.contains(&index) {
            continue;
        }
        let mut seen = HashSet::new();
        let mut at = index;
        while seen.insert(at) {
            match parent_of(at) {
                Some(parent) if !visited.contains(&parent) => at = parent,
                _ => break,
            }
        }
        walk(at, &mut arena, &mut texts_at, &mut tip_state, &mut visited, budget);
    }
    let finals: HashSet<usize> = tip_state.values().copied().collect();
    let mut kept = Vec::new();
    let mut texts: Vec<Vec<Option<String>>> = texts_at
        .iter()
        .enumerate()
        .map(|(message_index, blocks)| {
            blocks
                .iter()
                .enumerate()
                .map(|(block_index, slot)| {
                    let slot = (*slot)?;
                    let artifact = &arena[slot];
                    if !artifact.final_version {
                        return Some(format!("{} \u{2014} updated; final version below.", artifact_heading(artifact)));
                    }
                    if finals.contains(&slot) {
                        kept.push((message_index, block_index, slot));
                    }
                    Some(artifact_text(artifact))
                })
                .collect()
        })
        .collect();
    for (message_index, block_index) in marked_blocks {
        texts[message_index][block_index] = Some(SIZE_LIMITED.into());
    }
    Replay { texts, kept, edits_failed, arena }
}

fn artifact_heading(artifact: &Artifact) -> String {
    let version = if artifact.version > 1 { format!(" (v{})", artifact.version) } else { String::new() };
    format!("**{}: {}**{version}", if artifact.file { "File" } else { "Artifact" }, artifact.title)
}

fn split_extension(name: &str) -> (String, String) {
    match name.rfind('.') {
        Some(at) if at > 0 && at < name.len() - 1 => (name[..at].to_string(), name[at..].to_string()),
        _ => (name.to_string(), String::new()),
    }
}

fn fence_language(artifact: &Artifact) -> Option<String> {
    if artifact.file {
        let (_, extension) = split_extension(&artifact.title);
        return Some(truncate_units(&extension.get(1..).unwrap_or("").to_lowercase(), LANGUAGE_UNITS));
    }
    Some(match artifact.kind.as_str() {
        "text/markdown" => return None,
        "application/vnd.ant.code" => truncate_units(artifact.language.trim(), LANGUAGE_UNITS),
        "text/html" => "html".into(),
        "application/vnd.ant.react" => "jsx".into(),
        "image/svg+xml" => "svg".into(),
        "application/vnd.ant.mermaid" => "mermaid".into(),
        "text/plain" => "text".into(),
        _ => String::new(),
    })
}

fn artifact_text(artifact: &Artifact) -> String {
    let heading = artifact_heading(artifact);
    let Some(language) = fence_language(artifact) else {
        return format!("{heading}\n\n{}", artifact.content);
    };
    let body = artifact.content.strip_suffix('\n').unwrap_or(&artifact.content);
    let longest = regex::Regex::new("`+").expect("valid pattern").find_iter(body).map(|run| run.as_str().len()).max().unwrap_or(0);
    let fence = "`".repeat(3.max(longest + 1));
    let info = regex::Regex::new(r"(?s)[`\s].*$").expect("valid pattern").replace(&language, "").into_owned();
    format!("{heading}\n\n{fence}{info}\n{body}\n{fence}")
}

fn artifact_file_name(artifact: &Artifact) -> (String, String) {
    let title = strip_trailing_dots(&artifact.title).to_string();
    let (mut stem, mut extension) = if artifact.file {
        split_extension(&title)
    } else {
        let extension = match artifact.kind.as_str() {
            "text/html" => ".html".to_string(),
            "application/vnd.ant.react" => ".jsx".into(),
            "text/markdown" => ".md".into(),
            "image/svg+xml" => ".svg".into(),
            "application/vnd.ant.mermaid" => ".mmd".into(),
            "application/vnd.ant.code" => {
                let language = artifact.language.trim().to_lowercase();
                LANGUAGE_EXTENSIONS.iter().find(|(name, _)| *name == language).map_or(".txt", |(_, extension)| *extension).to_string()
            }
            _ => ".txt".into(),
        };
        (title, extension)
    };
    if artifact.file {
        extension = safe_chars(&extension);
        let known = LANGUAGE_EXTENSIONS.iter().any(|(_, known)| *known == extension.to_lowercase())
            || matches!(extension.to_lowercase().as_str(), ".txt" | ".csv" | ".tsv" | ".log");
        if !known {
            stem.push_str(&extension);
            extension = if extension.is_empty() { String::new() } else { ".txt".into() };
        }
    } else if units(&stem) > units(&extension) && stem.to_lowercase().ends_with(&extension) {
        let cut = stem.len() - extension.len();
        if stem.is_char_boundary(cut) {
            stem.truncate(cut);
        }
    }
    let cleaned = strip_trailing_dots(safe_name(&stem).trim_start_matches('.')).to_string();
    let stem = if has_alnum(&cleaned) { cleaned } else if artifact.file { "file".into() } else { "artifact".into() };
    (stem, extension)
}

fn write_new(path: &str, bytes: &[u8]) -> Result<bool, String> {
    use crate::platform::OpenOptionsExt;
    match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path) {
        Ok(mut file) => file.write_all(bytes).map(|()| true).map_err(|error| node_error(&error, "write", path)),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(node_error(&error, "open", path)),
    }
}

fn make_dir(path: &str) -> Result<(), String> {
    use crate::platform::DirBuilderExt;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(path).map_err(|error| node_error(&error, "mkdir", path))
}

#[derive(Default)]
struct Counts {
    conversations: usize,
    skipped: usize,
    messages: usize,
    projects: usize,
    docs: usize,
    files: usize,
    artifacts: usize,
    file_edits_failed: usize,
}

struct Summary {
    counts: Counts,
    manifest_diff: Vec<String>,
    jsonl_paths: Vec<String>,
    titles: Vec<String>,
    created_ats: Vec<Value>,
    updated_ats: Vec<Value>,
    project_list: Vec<Value>,
    conversation_projects: Map<String, Value>,
    attachment_files: Map<String, Value>,
}

struct Mention {
    file_uuid: String,
    rel: String,
    attachable: bool,
}

struct ToolWrite {
    tool_use_id: String,
    path: String,
    content: String,
}

fn epoch_ms(value: Option<&str>) -> Value {
    value
        .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
        .map(|time| json!(time.timestamp_millis()))
        .unwrap_or(Value::Null)
}

fn conversation_title(conversation: &Conversation) -> String {
    let name = conversation.name.trim();
    if !name.is_empty() && name != "New conversation" {
        return name.to_string();
    }
    let first = conversation.messages.iter().find(|message| message.sender == "human").map(|message| message.text.trim()).unwrap_or("");
    let cut = truncate_units(first, 60);
    if cut.is_empty() { "Untitled".into() } else { cut }
}

fn message_text(message: &Message) -> String {
    message
        .content
        .iter()
        .find(|block| matches!(block.kind.as_str(), "text" | "text_with_citation_references" | "text_with_citations") && block.text.as_deref().is_some_and(|text| !text.trim().is_empty()))
        .and_then(|block| block.text.clone())
        .unwrap_or_else(|| if message.sender == "human" || message.content.is_empty() { message.text.clone() } else { String::new() })
}

fn image_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() < 4 {
        return None;
    }
    if bytes.starts_with(&[137, 80, 78, 71]) {
        return Some("image/png");
    }
    if bytes.starts_with(&[255, 216, 255]) {
        return Some("image/jpeg");
    }
    if bytes.len() >= 6 && bytes.starts_with(b"GIF8") && (bytes[4] == b'7' || bytes[4] == b'9') && bytes[5] == b'a' {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    None
}

fn audio(rel: &str) -> bool {
    regex::Regex::new(r"(?i)\.(mp3|m4a|mp4|wav|ogg|oga|opus|flac|aac|webm)$").expect("valid pattern").is_match(rel)
}

fn file_attachment(cwd: &str, rel: &str, already: bool) -> Option<Value> {
    let bytes = std::fs::read(join(cwd, rel)).ok()?;
    if bytes.len() > READ_MAX_BYTES || bytes[..bytes.len().min(8000)].contains(&0) {
        return None;
    }
    let text = std::str::from_utf8(&bytes).ok()?;
    let body = text.strip_prefix('\u{feff}').unwrap_or(text).replace("\r\n", "\n");
    let body = body.strip_suffix('\r').map(str::to_string).unwrap_or(body);
    if body.len().div_ceil(4) > READ_MAX_TOKENS {
        return None;
    }
    let lines = body.matches('\n').count() + 1;
    let content = json!({"type": "text", "file": {"filePath": rel, "content": body, "numLines": lines, "startLine": 1, "totalLines": lines}});
    Some(if already {
        json!({"type": "already_read_file", "filename": rel, "displayPath": rel, "content": content})
    } else {
        json!({"type": "file", "filename": rel, "content": content, "displayPath": rel})
    })
}

fn import(export_path: &str, cwd: &str, dry_run: bool) -> Result<Summary, String> {
    let export = read_export(export_path)?;
    let folder_name = crate::cmd_purge::folder_name_override().unwrap_or_else(|| crate::cmd_purge::project_folder_name(cwd));
    let sessions_dir = config::config_dir().join("projects").join(folder_name).to_string_lossy().into_owned();
    let mut budget = Budget { spent: 0 };
    let projects: Vec<(&Project, String)> = export.projects.iter().filter_map(|project| project_dir(project).map(|dir| (project, dir))).collect();
    let mut counts = Counts::default();
    let mut summary = Summary {
        counts: Counts::default(),
        manifest_diff: Vec::new(),
        jsonl_paths: Vec::new(),
        titles: Vec::new(),
        created_ats: Vec::new(),
        updated_ats: Vec::new(),
        project_list: projects.iter().map(|(project, dir)| json!({"uuid": project.uuid, "name": project.name, "dirName": dir})).collect(),
        conversation_projects: Map::new(),
        attachment_files: Map::new(),
    };
    if !dry_run {
        make_dir(&sessions_dir)?;
        make_dir(&join(cwd, "projects"))?;
        make_dir(&join(cwd, "files"))?;
    }
    let file_bytes = |uuid: &str| export.files.iter().find(|(name, _)| name == uuid).map(|(_, bytes)| bytes.as_slice());
    let mut upload_names: HashMap<String, Option<String>> = HashMap::new();
    for conversation in &export.conversations {
        for message in &conversation.messages {
            for file in &message.files {
                upload_names.insert(file.uuid.clone(), file.name.clone());
            }
        }
    }
    let mut project_files: HashSet<String> = HashSet::new();
    for (project, dir) in &projects {
        let folder = join(&join(cwd, "projects"), dir);
        if !dry_run {
            make_dir(&folder)?;
        }
        if let Some(template) = project.prompt_template.as_deref().map(str::trim).filter(|template| !template.is_empty()) {
            if !dry_run {
                write_new(&join(&folder, "project-instructions.md"), template.as_bytes())?;
            }
        }
        for (filename, content) in &project.docs {
            let name = filename.as_deref().map(safe_name).unwrap_or_default();
            let name = defang(if has_alnum(&name) { &name } else { "untitled.md" });
            counts.docs += 1;
            if !dry_run {
                write_new(&join(&folder, &name), content.as_bytes())?;
            }
        }
        for file in &project.files {
            let Some(bytes) = file_bytes(&file.uuid) else { continue };
            project_files.insert(file.uuid.clone());
            counts.files += 1;
            let name = file.name.as_deref().map(safe_name).unwrap_or_default();
            let name = defang(if has_alnum(&name) { &name } else { &file.uuid });
            if !dry_run {
                write_new(&join(&folder, &name), bytes)?;
            }
        }
        counts.projects += 1;
    }
    for (uuid, bytes) in &export.files {
        if project_files.contains(uuid) {
            continue;
        }
        let name = upload_name(uuid, upload_names.get(uuid).cloned().flatten().as_deref());
        if !dry_run {
            write_new(&join(&join(cwd, "files"), &name), bytes)?;
        }
        counts.files += 1;
    }
    let mut artifact_names: HashMap<String, usize> = HashMap::new();
    for conversation in &export.conversations {
        let session = derived_id(&conversation.uuid);
        let transcript = join(&sessions_dir, &format!("{session}.jsonl"));
        let existing = !dry_run && std::fs::metadata(&transcript).is_ok();
        let replayed = if existing {
            Replay {
                texts: conversation.messages.iter().map(|_| Vec::new()).collect(),
                kept: Vec::new(),
                edits_failed: 0,
                arena: Vec::new(),
            }
        } else {
            replay(&conversation.messages, &mut budget)
        };
        let mut texts = replayed.texts;
        counts.file_edits_failed += replayed.edits_failed;
        let mut saved = Vec::new();
        let mut writes: Vec<Vec<ToolWrite>> = conversation.messages.iter().map(|_| Vec::new()).collect();
        for (message_index, block_index, slot) in &replayed.kept {
            let artifact = &replayed.arena[*slot];
            let (stem, extension) = artifact_file_name(artifact);
            let key = format!("{stem}{extension}").to_lowercase();
            let mut rel = None;
            for _ in 0..NAME_ATTEMPTS {
                let count = artifact_names.get(&key).copied().unwrap_or(0) + 1;
                artifact_names.insert(key.clone(), count);
                let name = defang(&if count == 1 { format!("{stem}{extension}") } else { format!("{stem}-{count}{extension}") });
                if dry_run || write_new(&join(&join(cwd, "files"), &name), artifact.content.as_bytes())? {
                    rel = Some(format!("files/{name}"));
                    break;
                }
            }
            let Some(rel) = rel else { continue };
            saved.push(rel.clone());
            if let Some(Some(text)) = texts.get_mut(*message_index).and_then(|blocks| blocks.get_mut(*block_index)) {
                text.push_str(&format!("\n\n_Saved to {rel}_"));
            }
            let owner = &conversation.messages[*message_index].uuid;
            writes[*message_index].push(ToolWrite {
                tool_use_id: format!("toolu_{}", derived_id(&format!("{owner}:{rel}")).replace('-', "")),
                path: rel,
                content: artifact.content.clone(),
            });
        }
        counts.artifacts += saved.len();
        let mut mentioned: Vec<(String, String)> = Vec::new();
        let mut mentions: Vec<Vec<Mention>> = conversation.messages.iter().map(|_| Vec::new()).collect();
        let records: Vec<Value> = conversation
            .messages
            .iter()
            .enumerate()
            .map(|(index, message)| {
                let base = |kind: &str| {
                    let mut record = Map::new();
                    record.insert("parentUuid".into(), json!(message.parent));
                    record.insert("isSidechain".into(), json!(false));
                    record.insert("uuid".into(), json!(message.uuid));
                    record.insert("timestamp".into(), json!(message.created_at));
                    record.insert("cwd".into(), json!(cwd));
                    record.insert("userType".into(), json!("external"));
                    record.insert("sessionId".into(), json!(session));
                    record.insert("version".into(), json!("claude-export-import"));
                    record.insert("type".into(), json!(kind));
                    record
                };
                if message.sender == "human" {
                    let mut images = Vec::new();
                    let mut references = Vec::new();
                    let mut missing = Vec::new();
                    let mut seen = HashSet::new();
                    for file in &message.files {
                        if !seen.insert(file.uuid.clone()) {
                            continue;
                        }
                        let Some(bytes) = file_bytes(&file.uuid) else {
                            let name = file.name.as_deref().unwrap_or("");
                            if !message.attachments.iter().any(|(n, content)| n == name && !content.trim().is_empty()) {
                                let name = display_title(name, 200);
                                missing.push(if name.is_empty() { "[File not imported]".to_string() } else { format!("[File not imported: {name}]") });
                            }
                            continue;
                        };
                        let name = upload_names.get(&file.uuid).cloned().flatten();
                        let mut mention = || {
                            let rel = format!("files/{}", upload_name(&file.uuid, name.as_deref()));
                            if !mentioned.iter().any(|(uuid, _)| *uuid == file.uuid) {
                                mentioned.push((file.uuid.clone(), rel.clone()));
                            }
                            if !mentions[index].iter().any(|known| known.file_uuid == file.uuid) {
                                mentions[index].push(Mention {
                                    file_uuid: file.uuid.clone(),
                                    rel: rel.clone(),
                                    attachable: safe_chars(name.as_deref().unwrap_or("")).len() <= 128,
                                });
                            }
                            format!("@\"{rel}\"")
                        };
                        match image_type(bytes) {
                            Some(media_type) => images.push(json!({
                                "type": "image",
                                "source": {"type": "base64", "media_type": media_type, "data": base64::engine::general_purpose::STANDARD.encode(bytes)},
                            })),
                            None => references.push(mention()),
                        }
                    }
                    let attachments: String = message
                        .attachments
                        .iter()
                        .map(|(name, extracted)| format!("\n\n<file name=\"{name}\">\n{extracted}\n</file>"))
                        .collect();
                    let lead = if references.is_empty() { String::new() } else { format!("{}\n", references.join("\n")) };
                    let body = format!("{lead}{}{attachments}", message_text(message));
                    let body = [body, missing.join("\n")].into_iter().filter(|s| !s.trim().is_empty()).collect::<Vec<_>>().join("\n\n");
                    let content = if images.is_empty() {
                        json!(if body.trim().is_empty() { "[The export has no text or file for this message]" } else { &body })
                    } else if body.trim().is_empty() {
                        json!(images)
                    } else {
                        let mut blocks = images;
                        blocks.push(json!({"type": "text", "text": body}));
                        json!(blocks)
                    };
                    let mut record = base("user");
                    record.insert("message".into(), json!({"role": "user", "content": content}));
                    return Value::Object(record);
                }
                let replayed_texts = texts.get(index).cloned().unwrap_or_default();
                let mut blocks: Vec<Value> = message
                    .content
                    .iter()
                    .enumerate()
                    .filter_map(|(block_index, block)| {
                        let text = match &block.text {
                            Some(text) if block.kind == "text" && !text.trim().is_empty() => Some(text.clone()),
                            _ => replayed_texts.get(block_index).cloned().flatten(),
                        };
                        text.map(|text| json!({"type": "text", "text": text, "citations": []}))
                    })
                    .collect();
                for write in &writes[index] {
                    blocks.push(json!({"type": "tool_use", "id": write.tool_use_id, "name": "Write", "input": {"file_path": write.path, "content": write.content}}));
                }
                if blocks.is_empty() {
                    let fallback = message_text(message);
                    blocks.push(json!({"type": "text", "text": if fallback.trim().is_empty() { "(no content)".to_string() } else { fallback }, "citations": []}));
                }
                let mut record = base("assistant");
                record.insert(
                    "message".into(),
                    json!({
                        "diagnostics": null, "id": message.uuid, "type": "message", "role": "assistant",
                        "model": "claude-export-import", "content": blocks, "container": null,
                        "context_management": null, "stop_details": null,
                        "stop_reason": if writes[index].is_empty() { "end_turn" } else { "tool_use" },
                        "stop_sequence": null,
                        "usage": {
                            "output_tokens_details": null, "input_tokens": 0, "output_tokens": 0,
                            "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0, "cache_creation": null,
                            "server_tool_use": null, "service_tier": null, "inference_geo": null, "iterations": null,
                            "speed": null, "fallback_credit": null,
                        },
                    }),
                );
                Value::Object(record)
            })
            .collect();
        let mut lines = records.clone();
        if !dry_run && !existing {
            lines = Vec::new();
            let mut remapped: HashMap<String, String> = HashMap::new();
            let mut attached: HashMap<String, HashSet<String>> = HashMap::new();
            for (index, record) in records.iter().enumerate() {
                let uuid = record["uuid"].as_str().unwrap_or_default().to_string();
                let parent = record["parentUuid"].as_str().map(str::to_string);
                let timestamp = record["timestamp"].clone();
                let mut record = record.clone();
                if let Some(target) = parent.as_ref().and_then(|parent| remapped.get(parent)) {
                    record["parentUuid"] = json!(target);
                }
                lines.push(record);
                let mut tail = uuid.clone();
                let stamp = |mut value: Value, parent: &str| {
                    let object = value.as_object_mut().expect("record object");
                    object.insert("parentUuid".into(), json!(parent));
                    object.insert("isSidechain".into(), json!(false));
                    object.insert("cwd".into(), json!(cwd));
                    object.insert("userType".into(), json!("external"));
                    object.insert("sessionId".into(), json!(session));
                    object.insert("version".into(), json!("claude-export-import"));
                    value
                };
                for write in &writes[index] {
                    let id = derived_id(&format!("{uuid}:{}:result", write.tool_use_id));
                    let result = json!({
                        "type": "user", "uuid": id, "timestamp": timestamp,
                        "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": write.tool_use_id, "content": format!("File created successfully at: {}", write.path)}]},
                        "toolUseResult": {"type": "create", "filePath": write.path, "content": write.content, "structuredPatch": [], "originalFile": null},
                    });
                    lines.push(stamp(result, &tail));
                    tail = id;
                }
                let mut branch: HashSet<String> = parent.as_ref().and_then(|parent| attached.get(parent)).cloned().unwrap_or_default();
                for mention in &mentions[index] {
                    if !mention.attachable || project_files.contains(&mention.file_uuid) || audio(&mention.rel) {
                        continue;
                    }
                    let Some(attachment) = file_attachment(cwd, &mention.rel, branch.contains(&mention.file_uuid)) else { continue };
                    let id = derived_id(&format!("{uuid}:{}:attachment", mention.file_uuid));
                    branch.insert(mention.file_uuid.clone());
                    let record = json!({"attachment": attachment, "type": "attachment", "uuid": id, "timestamp": timestamp});
                    lines.push(stamp(record, &tail));
                    tail = id;
                }
                attached.insert(uuid.clone(), branch);
                if tail != uuid {
                    remapped.insert(uuid, tail);
                }
            }
        }
        summary.jsonl_paths.push(transcript.clone());
        summary.titles.push(conversation_title(conversation));
        summary.created_ats.push(epoch_ms(conversation.created_at.as_deref()));
        summary.updated_ats.push(epoch_ms(conversation.updated_at.as_deref()));
        summary.conversation_projects.insert(session.clone(), json!(conversation.project));
        let mut files: Vec<String> =
            mentioned.iter().filter(|(uuid, _)| !project_files.contains(uuid)).map(|(_, rel)| rel.clone()).chain(saved).collect();
        files.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
        if !files.is_empty() {
            summary.attachment_files.insert(session.clone(), json!(files));
        }
        counts.messages += records.len();
        if !dry_run {
            let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
            if existing || !write_new(&transcript, text.as_bytes())? {
                counts.skipped += 1;
                continue;
            }
        }
        counts.conversations += 1;
    }
    let mut diff = Vec::new();
    if export.manifest.conversations.len() != counts.conversations + counts.skipped {
        diff.push(format!("conversations: manifest={} imported={}", export.manifest.conversations.len(), counts.conversations + counts.skipped));
    }
    let number = |value: f64| if value.fract() == 0.0 { format!("{}", value as i64) } else { format!("{value}") };
    let messages: f64 = export.manifest.conversations.iter().sum();
    if messages != counts.messages as f64 {
        diff.push(format!("messages: manifest={} imported={}", number(messages), counts.messages));
    }
    if export.manifest.projects.len() != counts.projects {
        diff.push(format!("projects: manifest={} imported={}", export.manifest.projects.len(), counts.projects));
    }
    let docs: f64 = export.manifest.projects.iter().sum();
    if docs != counts.docs as f64 {
        diff.push(format!("docs: manifest={} imported={}", number(docs), counts.docs));
    }
    summary.counts = counts;
    summary.manifest_diff = diff;
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instruction_file_names_are_imported_under_a_prefix() {
        assert_eq!(defang("ARCHITECTURE.md"), "imported-ARCHITECTURE.md");
        assert_eq!(defang("CLAUDE.md"), "imported-CLAUDE.md");
        assert_eq!(defang("notes.md"), "notes.md");
    }
}
