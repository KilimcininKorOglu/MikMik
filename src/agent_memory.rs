use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MemoryScope {
    User,
    Project,
    Local,
}

impl MemoryScope {
    pub const NAMES: [&'static str; 3] = ["user", "project", "local"];

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "user" => Some(MemoryScope::User),
            "project" => Some(MemoryScope::Project),
            "local" => Some(MemoryScope::Local),
            _ => None,
        }
    }

    fn guideline(self) -> &'static str {
        match self {
            MemoryScope::User => "- Since this memory is user-scope, keep learnings general since they apply across all projects",
            MemoryScope::Project => "- Since this memory is project-scope and shared with your team via version control, tailor your memories to this project",
            MemoryScope::Local => "- Since this memory is local-scope (not checked into version control), tailor your memories to this project and machine",
        }
    }
}

pub const TOOLS: [&str; 3] = ["Write", "Edit", "Read"];

pub fn enabled() -> bool {
    crate::config::auto_memory_enabled()
}

pub fn with_tools(mut tools: Vec<String>) -> Vec<String> {
    for tool in TOOLS {
        if !tools.iter().any(|name| name == tool) {
            tools.push(tool.to_string());
        }
    }
    tools
}

fn folder_name(agent_type: &str) -> String {
    let name: String = agent_type.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .collect();
    if name.is_empty() { "unknown".to_string() } else { name }
}

pub fn folder(agent_type: &str, scope: MemoryScope, cwd: &Path) -> PathBuf {
    let name = folder_name(agent_type);
    let remote = crate::runtime_env::var_os("CLAUDE_CODE_REMOTE_MEMORY_DIR").filter(|dir| !dir.is_empty()).map(PathBuf::from);
    let base = match scope {
        MemoryScope::Project => cwd.join(".claude").join("agent-memory"),
        MemoryScope::Local => match &remote {
            Some(remote) => {
                let project = crate::config::memory_project_dir(cwd);
                remote.join("projects").join(project.file_name().unwrap_or_default()).join("agent-memory-local")
            }
            None => cwd.join(".claude").join("agent-memory-local"),
        },
        MemoryScope::User => remote.unwrap_or_else(crate::config::config_dir).join("agent-memory"),
    };
    base.join(name).join("")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EntrypointRead {
    Follow,
    RegularFile,
    Refused,
}

fn entrypoint_read(scope: MemoryScope, folder: &Path, cwd: &Path) -> EntrypointRead {
    if scope == MemoryScope::User {
        return EntrypointRead::Follow;
    }
    if !folder.starts_with(cwd) {
        return EntrypointRead::RegularFile;
    }
    let Ok(real) = crate::platform::canonicalize(folder) else {
        return EntrypointRead::RegularFile;
    };
    let root = crate::platform::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    if real.starts_with(&root) { EntrypointRead::RegularFile } else { EntrypointRead::Refused }
}

pub fn prompt(agent_type: &str, scope: MemoryScope, cwd: &Path) -> String {
    let folder = folder(agent_type, scope, cwd);
    let read = entrypoint_read(scope, &folder, cwd);
    if read != EntrypointRead::Refused {
        let _ = std::fs::create_dir_all(&folder);
    }
    let index = folder.join("MEMORY.md");
    let (content, refused) = match read {
        EntrypointRead::Refused => (String::new(), true),
        EntrypointRead::RegularFile if std::fs::symlink_metadata(&index).is_ok_and(|meta| !meta.is_file()) => {
            crate::skills::debug_log_line(&format!("agent memory: {} is not a regular file; not read", index.display()));
            (String::new(), true)
        }
        _ => (std::fs::read_to_string(&index).unwrap_or_default(), false),
    };
    let mut guidelines = vec![scope.guideline().to_string()];
    if let Some(extra) = crate::runtime_env::var("CLAUDE_COWORK_MEMORY_EXTRA_GUIDELINES").ok().filter(|extra| !extra.trim().is_empty()) {
        guidelines.push(extra);
    }
    let mut lines = vec![guidelines_section("Persistent Agent Memory", &folder, refused), String::new(), guidelines.join("\n"), String::new(), "## MEMORY.md".to_string(), String::new()];
    lines.push(if !content.trim().is_empty() {
        sanitize(&truncated_index(&content))
    } else if refused {
        "Your MEMORY.md was not loaded: it or its folder is a link or a special file, or could not be verified to be inside this working copy. Treat this agent memory as read-only in this session: do not create or write MEMORY.md or other files in its folder.".to_string()
    } else {
        "Your MEMORY.md is currently empty. When you save new memories, they will appear here.".to_string()
    });
    lines.join("\n")
}

use crate::bundled_assets::PROMPT_FULL as SYSTEM_PROMPT;
const READ_ONLY: &str = "This memory is read-only this session \u{2014} you cannot save new memories to it.";

pub(crate) fn place(text: String, dir: &Path) -> String {
    place_for_mode(text, dir, crate::code_mode::enabled())
}

fn place_for_mode(mut text: String, dir: &Path, script: bool) -> String {
    const PATH: &str = "{{MEMORY_PATH}}";
    const TOOL: &str = "with the Write tool";
    let Some(at) = text.find(PATH) else { return text };
    if script {
        if let Some(offset) = text[at..].find(TOOL) {
            let start = at + offset;
            text.replace_range(start..start + TOOL.len(), "with `write(path, content)` in a REPL script");
        }
    }
    text.replace_range(at..at + PATH.len(), &dir.join("").to_string_lossy());
    text
}

fn guidelines_section(heading: &str, folder: &Path, read_only: bool) -> String {
    let section = SYSTEM_PROMPT.split_once("# auto memory\n\n").map_or("", |(_, rest)| rest);
    let section = section.split_once("\n\n\n\n# ").map_or(section, |(body, _)| body);
    if !read_only {
        return place(format!("# {heading}\n\n{section}"), folder);
    }
    let intro_end = section.find("\n\n").unwrap_or(section.len());
    let body = &section[intro_end..];
    let without_build = cut(body, "\n\nYou should build up", "\n\n## Types of memory");
    let body = cut(&without_build, "\n\n## How to save memories", "\n\n## When to access memories");
    format!("# {heading}\n\nYou have a persistent, file-based memory system at `{}`. {READ_ONLY}{body}", folder.display())
}

fn cut(text: &str, start: &str, end: &str) -> String {
    match (text.find(start), text.find(end)) {
        (Some(from), Some(to)) if from < to => format!("{}{}", &text[..from], &text[to..]),
        _ => text.to_string(),
    }
}

const INDEX_LINES: usize = 200;
const INDEX_CHARS: usize = 25_000;

fn truncated_index(text: &str) -> String {
    let trimmed = text.trim();
    let units: Vec<u16> = trimmed.encode_utf16().collect();
    let line_count = trimmed.matches('\n').count() + 1;
    let byte_count = units.len();
    let long = line_count > INDEX_LINES;
    let wide = byte_count > INDEX_CHARS;
    if !long && !wide {
        return trimmed.to_string();
    }
    let mut kept: Vec<u16> = if long {
        let lines: Vec<&str> = trimmed.split('\n').take(INDEX_LINES).collect();
        lines.join("\n").encode_utf16().collect()
    } else {
        units.clone()
    };
    if kept.len() > INDEX_CHARS {
        let newline = kept[..=INDEX_CHARS.min(kept.len() - 1)].iter().rposition(|unit| *unit == u16::from(b'\n'));
        let end = newline.filter(|at| *at > 0).unwrap_or(INDEX_CHARS);
        kept.truncate(end);
    }
    let kept_len = kept.len();
    let kept_lines = if units.get(kept_len) == Some(&u16::from(b'\n')) {
        kept.iter().filter(|unit| **unit == u16::from(b'\n')).count() + 1
    } else {
        0
    };
    let next_start = kept_len + 1;
    let next_line = if next_start <= units.len() {
        let rest = &units[next_start..];
        let end = rest.iter().position(|unit| *unit == u16::from(b'\n')).unwrap_or(rest.len());
        String::from_utf16_lossy(&rest[..end]).trim().to_string()
    } else {
        String::new()
    };
    let cut_note = if kept_lines == 0 {
        format!("everything after the first {kept_len} characters of line 1 was cut off")
    } else {
        let quoted = if next_line.is_empty() { String::new() } else { format!(" (\"{}\")", clip(&next_line, 80)) };
        format!("{} of {line_count} lines were cut off, starting at line {}{quoted}", line_count - kept_lines, kept_lines + 1)
    };
    let size = crate::tools::files::human_bytes(byte_count as u64);
    let what = if wide && !long {
        format!("{size} (limit: {}) \u{2014} index entries are too long", crate::tools::files::human_bytes(INDEX_CHARS as u64))
    } else if long && !wide {
        format!("{line_count} lines (limit: {INDEX_LINES})")
    } else {
        format!("{line_count} lines and {size}")
    };
    format!(
        "{}\n\n> WARNING: MEMORY.md is {what}. Only part of it was loaded: {cut_note}. Keep index entries to one line under ~200 chars; move detail into topic files.",
        String::from_utf16_lossy(&kept),
    )
}

fn clip(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_string();
    }
    let mut out: String = text.chars().take(width.saturating_sub(1)).collect();
    out.push('\u{2026}');
    out
}

fn sanitize(text: &str) -> String {
    let normalized = text.replace("\r\n", "\n").replace(['\r', '\u{2028}', '\u{2029}'], "\n");
    normalized.chars().filter(|c| !invisible(*c)).collect()
}

fn invisible(c: char) -> bool {
    let code = c as u32;
    if matches!(code, 8204 | 8205 | 65038 | 65039 | 9 | 10 | 13) {
        return false;
    }
    code < 32
        || (127..=159).contains(&code)
        || matches!(code, 0xAD | 0x600..=0x605 | 0x61C | 0x6DD | 0x70F | 0x180B..=0x180F | 0x200B..=0x200F
            | 0x202A..=0x202E | 0x2060..=0x206F | 0xFE00..=0xFE0F | 0xFEFF | 0xFFF0..=0xFFFB
            | 0xE000..=0xF8FF | 0xE0000..=0xE0FFF | 0xF0000..=0x10FFFF)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_follow_the_scope_layout() {
        let cwd = Path::new("/work/repo");
        assert_eq!(folder("my agent", MemoryScope::Project, cwd), Path::new("/work/repo/.claude/agent-memory/my-agent/"));
        assert_eq!(folder("", MemoryScope::Local, cwd), Path::new("/work/repo/.claude/agent-memory-local/unknown/"));
    }

    #[test]
    fn code_mode_writes_memory_from_the_script_in_both_harnesses() {
        let dir = Path::new("/memory");
        for (source, suffix) in [
            (SYSTEM_PROMPT, ""),
            (include_str!("../assets/prompt/lean_haiku55.txt"), " Each memory is one file holding one fact, with frontmatter:"),
        ] {
            let body = place_for_mode(source.to_owned(), dir, true);
            let line = body.lines().find(|line| line.contains("This directory already exists")).unwrap();
            let path = dir.join("");
            assert!(line.ends_with(&format!("`{}`. This directory already exists — write to it directly with `write(path, content)` in a REPL script (do not run mkdir or check for its existence).{suffix}", path.display())));
            assert!(place_for_mode(source.to_owned(), dir, false).contains("write to it directly with the Write tool (do not run mkdir"));
        }
    }

    #[test]
    fn writable_section_keeps_the_saving_guidance() {
        let section = guidelines_section("Persistent Agent Memory", Path::new("/m/"), false);
        assert!(section.starts_with("# Persistent Agent Memory\n\nYou have a persistent, file-based memory system at `/m/`. This directory already exists"));
        assert!(section.contains("## How to save memories"));
        assert!(section.ends_with("useful in future conversations."));
        let read_only = guidelines_section("Persistent Agent Memory", Path::new("/m/"), true);
        assert!(!read_only.contains("## How to save memories") && !read_only.contains("You should build up"));
    }

    #[test]
    fn long_index_is_cut_with_a_warning() {
        let text: String = (1..=205).map(|line| format!("- line {line}\n")).collect();
        let cut = truncated_index(&text);
        assert!(cut.contains("- line 200\n\n> WARNING: MEMORY.md is 205 lines (limit: 200). Only part of it was loaded: 5 of 205 lines were cut off, starting at line 201 (\"- line 201\")."));
    }
}
