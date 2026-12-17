use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;
use std::path::{Path, PathBuf};

use super::{plain, wrap};

pub(super) const REPOSITORY_LABEL: &str = "Yes, I trust this folder and its repository";
pub(super) const FOLDER_LABEL: &str = "Yes, I trust this folder";
pub(super) const CANCEL_LABEL: &str = "No, exit";

pub(crate) const DECLINED_MESSAGE: &str = "Claude Code didn't start because this folder isn't trusted.\nRun claude again and choose Yes, or run it in another folder.";

const PROJECT_FILE: &str = ".claude/settings.json";
const LOCAL_FILE: &str = ".claude/settings.local.json";
const MCP_FILE: &str = ".mcp.json";

#[derive(Default, Debug, PartialEq)]
pub(crate) struct Allow {
    pub raw_count: usize,
    pub rules: Vec<String>,
    pub sources: Vec<String>,
}

#[derive(Default, Debug, PartialEq)]
pub(crate) struct Dirs {
    pub raw_count: usize,
    pub dirs: Vec<String>,
    pub sources: Vec<String>,
}

#[derive(Default, Debug)]
pub(crate) struct Facts {
    pub hooks: Vec<String>,
    pub hook_declarations: Vec<String>,
    pub allow: Allow,
    pub dirs: Dirs,
    pub helpers: Vec<String>,
    pub marketplace_helpers: Vec<String>,
    pub header_helpers: Vec<String>,
    pub env_files: Vec<String>,
    pub files: Vec<String>,
    pub mcp_servers: bool,
    pub mcp_unread: bool,
    pub repository: Option<String>,
    pub holds_home: bool,
    pub is_home: bool,
    pub asked_again: bool,
    pub settings_from: Option<String>,
}

impl Facts {
    pub(crate) fn gather(cwd: &Path) -> Facts {
        let project = read_settings(cwd, PROJECT_FILE);
        let local = read_settings(cwd, LOCAL_FILE);
        let sources: [(&str, Option<&Value>); 2] = [(PROJECT_FILE, project.as_ref()), (LOCAL_FILE, local.as_ref())];
        let mut facts = Facts::default();
        for (name, settings) in sources {
            if settings.is_some_and(declares_hooks) {
                facts.hooks.push(name.to_string());
            }
        }
        facts.allow = allow_rules(&sources);
        facts.dirs = added_dirs(&sources);
        let mut commands = Vec::new();
        for (name, settings) in sources {
            let has = |keys: &[&str]| settings.is_some_and(|s| keys.iter().any(|key| truthy(s.get(*key))));
            if has(&["apiKeyHelper"])
                || has(&["awsAuthRefresh", "awsCredentialExport"])
                || has(&["gcpAuthRefresh"])
                || has(&["otelHeadersHelper"])
                || has(&["proxyAuthHelper"])
            {
                commands.push(name.to_string());
            }
            if settings
                .and_then(|s| s.get("env"))
                .and_then(Value::as_object)
                .is_some_and(|env| env.iter().any(|(key, value)| !crate::managed_settings::safe_env(key, &env_text(value))))
            {
                facts.env_files.push(name.to_string());
            }
            if marketplace_headers(settings) {
                facts.marketplace_helpers.push(name.to_string());
            }
        }
        facts.helpers = commands;

        let (servers, unread, header_servers) = project_mcp(cwd);
        facts.mcp_servers = servers;
        facts.mcp_unread = unread;
        facts.header_helpers = facts.marketplace_helpers.clone();
        if header_servers {
            facts.header_helpers.push(MCP_FILE.to_string());
        }
        if local_servers_mint_headers(cwd) {
            facts.header_helpers.push(format!(
                "{} (local-scope MCP servers for this project)",
                crate::config::global_config_path().display()
            ));
        }

        facts.hook_declarations = facts.hooks.clone();
        for folder in declaring_folders(cwd) {
            if !facts.hook_declarations.contains(&folder) {
                facts.hook_declarations.push(folder);
            }
        }
        for (name, settings) in sources {
            if settings.is_some() && !facts.files.iter().any(|file| file == name) {
                facts.files.push(name.to_string());
            }
        }
        for name in &facts.hooks {
            if !facts.files.contains(name) {
                facts.files.push(name.clone());
            }
        }

        let home = crate::platform::home_dir();
        facts.is_home = home.as_deref().is_some_and(|home| same_path(home, cwd));
        if !facts.is_home {
            let key = crate::config::trust_key(cwd);
            if let Some(root) = crate::config::repository_folder(cwd)
                .filter(|root| !same_path(root, cwd) && crate::config::config_key_text(root) == key)
            {
                facts.holds_home = home.as_deref().is_some_and(|home| home.starts_with(&root));
                facts.repository = Some(root.to_string_lossy().into_owned());
            }
        }
        facts.asked_again = !facts.is_home && crate::config::trust_asked_again(cwd);
        facts.settings_from = crate::worktree_launch::launch_dir()
            .filter(|launch| crate::config::project_config_key(launch) != crate::config::project_config_key(cwd))
            .map(|launch| launch.to_string_lossy().into_owned());
        facts
    }

    pub(super) fn loaded(&self) -> Vec<String> {
        let runs: Vec<&String> = self
            .hooks
            .iter()
            .chain(&self.helpers)
            .chain(&self.marketplace_helpers)
            .collect();
        let mut out: Vec<String> = self
            .files
            .iter()
            .map(|file| {
                let mut notes = Vec::new();
                if runs.contains(&file) {
                    notes.push("runs commands".to_string());
                }
                if self.env_files.contains(file) {
                    notes.push("sets environment variables".to_string());
                }
                if notes.is_empty() {
                    file.clone()
                } else {
                    format!("{file} ({})", join_list(&notes, None))
                }
            })
            .collect();
        if self.mcp_servers {
            out.push(".mcp.json here or above (MCP servers)".into());
        } else if self.mcp_unread {
            out.push(".mcp.json here or above, if there is one (couldn't check it, so it may start MCP servers)".into());
        }
        out
    }

    pub(super) fn grants(&self) -> bool {
        self.allow.sources.len() > 0 || self.dirs.sources.len() > 0 || !self.header_helpers.is_empty()
    }
}

fn same_path(a: &Path, b: &Path) -> bool {
    let a = crate::platform::canonicalize(a).unwrap_or_else(|_| a.to_path_buf());
    let b = crate::platform::canonicalize(b).unwrap_or_else(|_| b.to_path_buf());
    a == b
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::String(text)) => !text.is_empty(),
        Some(_) => true,
    }
}

fn env_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn read_settings(cwd: &Path, relative: &str) -> Option<Value> {
    let text = std::fs::read_to_string(cwd.join(relative)).ok()?;
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(&text);
    serde_json::from_str::<Value>(text).ok().filter(Value::is_object)
}

fn declares_hooks(settings: &Value) -> bool {
    if ["statusLine", "fileSuggestion", "subagentStatusLine"]
        .iter()
        .any(|key| truthy(settings.get(*key)))
    {
        return true;
    }
    settings
        .get("hooks")
        .and_then(Value::as_object)
        .is_some_and(|events| events.values().any(hooks_listed))
}

fn hooks_listed(value: &Value) -> bool {
    match value {
        Value::Array(items) => !items.is_empty(),
        _ => false,
    }
}

fn clean(text: &str) -> String {
    let stripped: String = text
        .chars()
        .filter(|ch| !ch.is_control() && !matches!(*ch, '\u{2028}' | '\u{2029}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2064}' | '\u{FEFF}'))
        .collect();
    let trimmed = stripped.trim();
    if bun_width::width(trimmed) > 60 {
        let mut out = String::new();
        let mut used = 0;
        for grapheme in bun_width::graphemes::graphemes(trimmed) {
            let cells = bun_width::width(grapheme);
            if used + cells > 60 {
                break;
            }
            used += cells;
            out.push_str(grapheme);
        }
        out.push('\u{2026}');
        return out;
    }
    trimmed.to_string()
}

fn rule_class(rule: &str) -> u8 {
    let (tool, content) = match rule.find('(') {
        Some(at) if rule.ends_with(')') => (&rule[..at], Some(&rule[at + 1..rule.len() - 1])),
        _ => (rule, None),
    };
    let wide = matches!(
        tool,
        "Bash" | "PowerShell" | "Write" | "Edit" | "MultiEdit" | "NotebookEdit" | "WebFetch" | "WebSearch"
    ) || tool.starts_with("mcp__");
    match (wide, content.is_none()) {
        (true, true) => 0,
        (true, false) => 1,
        (false, true) => 2,
        (false, false) => 3,
    }
}

fn allow_rules(sources: &[(&str, Option<&Value>)]) -> Allow {
    let mut allow = Allow::default();
    let mut all: Vec<String> = Vec::new();
    for (name, settings) in sources {
        let rules: Vec<String> = settings
            .and_then(|s| s.pointer("/permissions/allow"))
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        if !rules.is_empty() {
            allow.sources.push((*name).to_string());
            all.extend(rules);
        }
    }
    allow.raw_count = all.len();
    all.sort_by_key(|rule| rule_class(rule));
    for rule in all {
        let shown = clean(&rule);
        if !shown.is_empty() && !allow.rules.contains(&shown) {
            allow.rules.push(shown);
        }
    }
    allow
}

fn dir_class(dir: &str) -> u8 {
    if dir.starts_with('/') || dir.starts_with('~') {
        0
    } else if dir.contains("..") {
        1
    } else {
        2
    }
}

fn added_dirs(sources: &[(&str, Option<&Value>)]) -> Dirs {
    let mut out = Dirs::default();
    let mut all: Vec<String> = Vec::new();
    for (name, settings) in sources {
        let dirs: Vec<String> = settings
            .and_then(|s| s.pointer("/permissions/additionalDirectories"))
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        if !dirs.is_empty() {
            out.sources.push((*name).to_string());
            all.extend(dirs);
        }
    }
    out.raw_count = all.len();
    for dir in all {
        let shown = clean(&dir);
        if !shown.is_empty() && !out.dirs.contains(&shown) {
            out.dirs.push(shown);
        }
    }
    out.dirs.sort_by_key(|dir| dir_class(dir));
    out
}

fn marketplace_headers(settings: Option<&Value>) -> bool {
    let Some(entries) = settings.and_then(|s| s.get("extraKnownMarketplaces")).and_then(Value::as_object) else {
        return false;
    };
    let user = crate::config::read_config_root();
    let known = user.get("extraKnownMarketplaces").and_then(Value::as_object);
    entries.iter().any(|(name, entry)| {
        if known.is_some_and(|known| known.contains_key(name)) {
            return false;
        }
        let source = entry.get("source");
        let kind = source.and_then(|s| s.get("source")).and_then(Value::as_str);
        match kind {
            Some("url") => {
                truthy(source.and_then(|s| s.get("headersHelper")))
                    && source
                        .and_then(|s| s.get("url"))
                        .and_then(Value::as_str)
                        .is_some_and(|url| url.len() >= 8 && url[..8].eq_ignore_ascii_case("https://"))
            }
            Some("settings") => source
                .and_then(|s| s.get("plugins"))
                .and_then(Value::as_array)
                .is_some_and(|plugins| {
                    plugins.iter().any(|plugin| {
                        truthy(plugin.get("headersHelper"))
                            && plugin.pointer("/source/source").and_then(Value::as_str) == Some("archive")
                    })
                }),
            _ => false,
        }
    })
}

fn project_mcp(cwd: &Path) -> (bool, bool, bool) {
    let mut servers = false;
    let mut unread = false;
    let mut helper = false;
    let mut dir: Option<&Path> = Some(cwd);
    while let Some(path) = dir {
        let file = path.join(MCP_FILE);
        match std::fs::read_to_string(&file) {
            Ok(text) => match serde_json::from_str::<Value>(text.strip_prefix('\u{FEFF}').unwrap_or(&text)) {
                Ok(value) => {
                    if let Some(map) = value.get("mcpServers").and_then(Value::as_object) {
                        servers |= !map.is_empty();
                        helper |= map
                            .iter()
                            .any(|(name, server)| truthy(server.get("headersHelper")) && server.get("url").is_some() && !project_rejected(cwd, name));
                    }
                }
                Err(_) => {}
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => unread = true,
        }
        dir = path.parent();
    }
    (servers, unread && !servers, helper)
}

fn project_rejected(cwd: &Path, name: &str) -> bool {
    let root = crate::config::read_global_root();
    let key = crate::config::project_config_key(cwd);
    root.pointer(&format!("/projects/{}/disabledMcpjsonServers", key.replace('~', "~0").replace('/', "~1")))
        .and_then(Value::as_array)
        .is_some_and(|names| names.iter().any(|entry| entry.as_str() == Some(name)))
}

fn local_servers_mint_headers(cwd: &Path) -> bool {
    let root = crate::config::read_global_root();
    let key = crate::config::project_config_key(cwd);
    root.pointer(&format!("/projects/{}/mcpServers", key.replace('~', "~0").replace('/', "~1")))
        .and_then(Value::as_object)
        .is_some_and(|servers| servers.values().any(|server| truthy(server.get("headersHelper")) && server.get("url").is_some()))
}

fn declaring_folders(cwd: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let claude = cwd.join(".claude");
    if declares_in(&claude.join("skills"), true) {
        out.push(".claude/skills".to_string());
    }
    if declares_in(&claude.join("commands"), false) {
        out.push(".claude/commands".to_string());
    }
    if declares_in(&claude.join("agents"), false) {
        out.push(".claude/agents".to_string());
    }
    out
}

fn declares_in(dir: &Path, skills: bool) -> bool {
    let mut files: Vec<PathBuf> = Vec::new();
    collect_markdown(dir, skills, 0, &mut files);
    files.iter().any(|file| {
        std::fs::read_to_string(file).is_ok_and(|text| {
            let (meta, _) = crate::skills::split_frontmatter_values(&text);
            meta.get("hooks").is_some_and(|value| match value.yaml() {
                Value::Object(events) => events.values().any(hooks_listed),
                _ => false,
            })
        })
    })
}

fn collect_markdown(dir: &Path, skills: bool, depth: usize, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_dir() {
            if depth < 4 {
                collect_markdown(&path, skills, depth + 1, out);
            }
        } else if skills {
            if path.file_name().is_some_and(|name| name == "SKILL.md") {
                out.push(path);
            }
        } else if path.extension().is_some_and(|ext| ext == "md") {
            out.push(path);
        }
    }
}

pub(super) struct Screen<'a> {
    pub facts: &'a Facts,
    pub cwd: &'a str,
    pub choice: usize,
    pub notice: Option<&'a str>,
    pub width: u16,
    pub height: u16,
    pub accent: Color,
    pub selected: Color,
    pub hint: Color,
    pub hint_mod: Modifier,
    pub backstop: bool,
}

#[derive(Clone, Copy, Default)]
struct Layout {
    compact: bool,
    tight: bool,
    drop_asked: bool,
}

impl Screen<'_> {
    pub(super) fn confirm_label(&self) -> &'static str {
        if self.facts.repository.is_some() && REPOSITORY_LABEL.len() + 4 <= self.width as usize {
            REPOSITORY_LABEL
        } else {
            FOLDER_LABEL
        }
    }

    pub(super) fn cancel_label(&self) -> &'static str {
        if !self.backstop {
            CANCEL_LABEL
        } else if self.facts.asked_again && !self.facts.grants() {
            "No, continue without this folder's plugins and agent hooks"
        } else {
            "No, continue without these permissions"
        }
    }

    pub(super) fn lines(&self) -> Vec<Line<'static>> {
        let rows = self.height as usize;
        let height = |lines: &[Line<'static>]| lines.len().saturating_sub(1);
        let normal = self.build(Layout::default());
        if height(&normal) < rows {
            return normal;
        }
        let compact = self.build(Layout { compact: true, ..Layout::default() });
        let tight = height(&compact) >= rows && compact.len() != normal.len();
        let layout = Layout { compact: true, tight, drop_asked: false };
        let shown = self.build(layout);
        if self.facts.asked_again && height(&shown) > rows {
            return self.build(Layout { drop_asked: true, ..layout });
        }
        shown
    }

    fn build(&self, layout: Layout) -> Vec<Line<'static>> {
        let compact = layout.compact;
        let facts = self.facts;
        let accent = Style::default().fg(self.accent);
        let warn = accent.add_modifier(Modifier::BOLD);
        let dim = Style::default().fg(self.hint).add_modifier(self.hint_mod);
        let text_width = (self.width as usize).saturating_sub(2);
        let rows = |text: &str, style: Style| -> Vec<Line<'static>> {
            wrap(text, text_width)
                .into_iter()
                .map(|row| Line::from(vec![Span::raw(" "), Span::styled(row, style)]))
                .collect()
        };
        let plain_rows = |text: &str| rows(text, Style::default());

        let mut blocks: Vec<Vec<Line<'static>>> = Vec::new();
        blocks.push(rows(self.cwd, Style::default().add_modifier(Modifier::BOLD)));

        // The two paragraphs are children of the dialog's column: the gap
        // between them goes with the rest in the compact layout.
        blocks.push(plain_rows(INTRO));
        let mut sentence = String::from("Claude Code'll be able to read, edit, and execute files here.");
        if facts.is_home {
            sentence.push_str(" This is your home folder, so Yes lasts for this session only.");
        }
        // Home, then the folder the settings come from, then "session only",
        // then the earlier Yes: the dialog's own order.
        if let Some(from) = &facts.settings_from {
            sentence.push_str(&format!(
                " Project settings come from {from}, so anything listed here belongs to that folder, not to {}.",
                if facts.is_home { "your home folder" } else { "the one you launched from" }
            ));
        }
        if facts.settings_from.is_some() && !facts.is_home {
            sentence.push_str(" Yes lasts for this session only.");
        }
        if facts.asked_again && !layout.drop_asked {
            sentence.push_str(" An earlier Yes doesn't cover this folder, so Claude Code is asking again.");
        }
        blocks.push(plain_rows(&sentence));

        let mut grants: Vec<Line<'static>> = Vec::new();
        let warning = |text: String| -> Vec<Line<'static>> {
            // The glyph keeps the warning colour; the sentence is bold in it.
            let mut out = Vec::new();
            for (index, row) in wrap(&format!("\u{26A0} {text}"), text_width).into_iter().enumerate() {
                let mut spans = vec![Span::raw(" ")];
                if index == 0 {
                    let rest = row.strip_prefix("\u{26A0} ").unwrap_or(&row).to_string();
                    spans.push(Span::styled("\u{26A0}", warn));
                    spans.push(Span::raw(" "));
                    spans.push(Span::styled(rest, warn));
                } else {
                    spans.push(Span::styled(row, warn));
                }
                out.push(Line::from(spans));
            }
            out
        };
        let allow = &facts.allow;
        if !allow.sources.is_empty() {
            grants.extend(warning(format!(
                "This folder pre-approves {} tool {} in {}:",
                allow.raw_count,
                plural(allow.raw_count, "permission", "permissions"),
                join_list(&allow.sources, None)
            )));
            let list = if allow.rules.is_empty() {
                "(rule names contain unprintable characters)".to_string()
            } else {
                join_list(&allow.rules, Some(8))
            };
            grants.extend(plain_rows(&format!("  {list}")));
        }
        let dirs = &facts.dirs;
        if !dirs.sources.is_empty() {
            grants.extend(warning(format!(
                "This folder adds {} {} to the workspace in {}:",
                dirs.raw_count,
                plural(dirs.raw_count, "directory", "directories"),
                join_list(&dirs.sources, None)
            )));
            let list = if dirs.dirs.is_empty() {
                "(directory names contain unprintable characters)".to_string()
            } else {
                join_list(&dirs.dirs, Some(6))
            };
            grants.extend(plain_rows(&format!("  {list}")));
        }
        if !facts.header_helpers.is_empty() {
            grants.extend(warning(format!(
                "This folder runs commands to mint HTTP headers (headersHelper), declared in {}",
                join_list(&facts.header_helpers, None)
            )));
        }
        if facts.grants() {
            grants.extend(rows(
                "These will apply without asking. Only proceed if you trust this configuration.",
                dim,
            ));
        }
        let declared: Vec<String> = facts
            .hook_declarations
            .iter()
            .filter(|folder| !self.backstop || folder.as_str() == ".claude/agents")
            .cloned()
            .collect();
        if !declared.is_empty() {
            grants.extend(warning(format!(
                "This folder configures hooks that can run commands without asking, declared in {}",
                join_list(&declared, None)
            )));
        }
        if !grants.is_empty() {
            blocks.push(grants);
        }

        let mut loads = Vec::new();
        let loaded: Vec<String> = if self.backstop {
            facts.loaded().into_iter().filter(|entry| entry.starts_with(".mcp.json")).collect()
        } else {
            facts.loaded()
        };
        if !loaded.is_empty() {
            loads.extend(plain_rows(&format!("Trusting this folder loads {}.", join_list(&loaded, None))));
        }
        loads.push(Line::from(vec![
            Span::raw(" "),
            Span::styled("Security guide", dim.underline_color(Color::Indexed(1))),
        ]));
        blocks.push(loads);

        let named_repository = facts.repository.is_some();
        if let Some(repository) = &facts.repository {
            let mut repo = Vec::new();
            if layout.tight {
                repo.extend(rows(
                    if facts.holds_home { "Trust repo and home folder:" } else { "Trust the whole repository:" },
                    Style::default(),
                ));
                repo.extend(rows(&shorten_path(repository, (self.width as usize).min(76).saturating_sub(2)), Style::default().add_modifier(Modifier::BOLD)));
            } else {
                repo.extend(rows("This folder is part of the repository at:", Style::default()));
                repo.extend(rows(repository, Style::default().add_modifier(Modifier::BOLD)));
                repo.extend(plain_rows(if facts.holds_home {
                    "This repository holds your home folder. Saying yes trusts every folder in it, including anything added later, but not other repositories. This repository's settings can run commands."
                } else {
                    "Saying yes trusts that whole repository, including anything added there later, and its settings can run commands."
                }));
            }
            blocks.push(repo);
        }

        let mut lines: Vec<Line<'static>> = vec![
            plain(""),
            Line::from(Span::styled("\u{2500}".repeat(self.width as usize), accent)),
            Line::from(vec![Span::raw(" "), Span::styled("Accessing workspace:", warn)]),
        ];
        if !compact {
            lines.push(plain(""));
        }
        for (index, block) in blocks.into_iter().enumerate() {
            if index > 0 && !compact {
                lines.push(plain(""));
            }
            lines.extend(block);
        }
        // The buttons and the footer sit a row apart, unless the tight layout
        // names a repository.
        let gap = !(layout.tight && named_repository);
        if gap {
            lines.push(plain(""));
        }
        let labels = [self.cancel_label(), self.confirm_label()];
        for (index, label) in labels.iter().enumerate() {
            if index == self.choice {
                lines.push(Line::from(vec![
                    Span::raw(" "),
                    Span::styled("\u{276F}", Style::default().fg(self.selected)),
                    Span::raw(" "),
                    Span::styled((*label).to_string(), Style::default().fg(self.selected)),
                ]));
            } else {
                lines.push(plain(format!("   {label}")));
            }
        }
        if gap {
            lines.push(plain(""));
        }
        let footer = match self.notice {
            Some(key) => format!("Press {key} again to exit"),
            None => "enter to confirm \u{00B7} esc to cancel".to_string(),
        };
        lines.push(Line::from(vec![Span::raw(" "), Span::styled(footer, dim)]));
        lines.push(plain(""));
        lines
    }
}

fn shorten_path(path: &str, room: usize) -> String {
    let width = |text: &str| text.chars().count();
    if width(path) <= room {
        return path.to_string();
    }
    let label = format!("[+{} chars] ", path.chars().count());
    let keep = room.saturating_sub(width(&label));
    let tail = if keep <= 1 {
        "\u{2026}".to_string()
    } else {
        let tail: String = path.chars().rev().take(keep - 1).collect::<Vec<_>>().into_iter().rev().collect();
        format!("\u{2026}{tail}")
    };
    format!("[+{} chars] {tail}", path.chars().count() - width(&tail) + 1)
}

const INTRO: &str = "Quick safety check: Is this a project you created or one you trust? (Like your own code, a well-known open source project, or work from your team). If not, take a moment to review what's in this folder first.";

pub(crate) fn join_list(items: &[String], limit: Option<usize>) -> String {
    match items {
        [] => String::new(),
        [only] => only.clone(),
        _ => match limit.filter(|limit| *limit < items.len()) {
            None => match items {
                [a, b] => format!("{a} and {b}"),
                [head @ .., last] => format!("{}, and {last}", head.join(", ")),
                [] => unreachable!(),
            },
            Some(limit) => {
                let rest = items.len() - limit;
                let shown = &items[..limit];
                if shown.len() == 1 {
                    format!("{} and {rest} more", shown[0])
                } else {
                    format!("{}, and {rest} more", shown.join(", "))
                }
            }
        },
    }
}

pub(crate) fn plural(count: usize, one: &str, many: &str) -> String {
    if count == 1 { one.to_string() } else { many.to_string() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    #[test]
    fn lists_read_as_prose_with_a_limit() {
        assert_eq!(join_list(&list(&["a"]), None), "a");
        assert_eq!(join_list(&list(&["a", "b"]), None), "a and b");
        assert_eq!(join_list(&list(&["a", "b", "c"]), None), "a, b, and c");
        assert_eq!(join_list(&list(&["a", "b", "c"]), Some(8)), "a, b, and c");
        assert_eq!(join_list(&list(&["a", "b", "c"]), Some(1)), "a and 2 more");
        assert_eq!(join_list(&list(&["a", "b", "c", "d"]), Some(2)), "a, b, and 2 more");
    }

    #[test]
    fn broad_grants_sort_first_and_dedupe() {
        let settings: Value = serde_json::json!({"permissions": {"allow": [
            "Bash(ls:*)", "Read", "mcp__fx", "WebFetch", "Edit(/x/**)", "Read", "Task(x)"
        ]}});
        let allow = allow_rules(&[(PROJECT_FILE, Some(&settings))]);
        assert_eq!(allow.raw_count, 7);
        assert_eq!(allow.rules, ["mcp__fx", "WebFetch", "Bash(ls:*)", "Edit(/x/**)", "Read", "Task(x)"]);
        assert_eq!(allow.sources, [PROJECT_FILE]);
    }

    #[test]
    fn directories_sort_absolute_then_parent_then_rest() {
        let settings: Value = serde_json::json!({"permissions": {"additionalDirectories": ["sub", "../up", "/abs", "~/h"]}});
        let dirs = added_dirs(&[(LOCAL_FILE, Some(&settings))]);
        assert_eq!(dirs.dirs, ["/abs", "~/h", "../up", "sub"]);
        assert_eq!(dirs.raw_count, 4);
    }

    #[test]
    fn long_rules_are_cut_and_control_characters_dropped() {
        let long = "x".repeat(80);
        assert_eq!(clean(&long), format!("{}\u{2026}", "x".repeat(60)));
        assert_eq!(clean(" a\u{1b}[31mb "), "a[31mb");
    }

    #[test]
    fn empty_event_arrays_are_not_hooks() {
        assert!(!declares_hooks(&serde_json::json!({"hooks": {"Stop": []}})));
        assert!(declares_hooks(&serde_json::json!({"hooks": {"Stop": [{"hooks": []}]}})));
        assert!(declares_hooks(&serde_json::json!({"statusLine": {"type": "command", "command": "x"}})));
    }
}
