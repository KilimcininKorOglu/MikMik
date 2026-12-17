use crate::util::ValueExt;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use serde_json::Value;

const CONFIG_FILE: &str = "claude_desktop_config.json";
const PACKAGES: [&str; 2] = ["Claude_pzs8sxrjxfjjc", "AnthropicPBC.Claude_fnn82j28hfe8t"];
const POWERSHELL: &str = "/mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe";
const STDIN_CAP: usize = 1_048_576;

#[derive(Debug, Default, PartialEq)]
pub(crate) struct Found {
    pub servers: Vec<(String, Value)>,
    pub left_out: Vec<String>,
    pub config_path: Option<PathBuf>,
}

fn supported(platform: &str) -> bool {
    matches!(platform, "macos" | "wsl")
}

fn mounted(windows: &str) -> Option<PathBuf> {
    let mut chars = windows.chars();
    let drive = chars.next().filter(char::is_ascii_alphabetic)?;
    let rest = chars.as_str().strip_prefix(':')?;
    Some(PathBuf::from(format!("/mnt/{}{}", drive.to_ascii_lowercase(), rest.replace('\\', "/"))))
}

fn under_profile(profile: &Path) -> Option<PathBuf> {
    let local = profile.join("AppData").join("Local");
    let mut candidates = Vec::new();
    for package in PACKAGES {
        let folder = local.join("Packages").join(package);
        if folder.exists() {
            candidates.push(local.join("Claude-Data").join(package.to_lowercase()).join(CONFIG_FILE));
            candidates.push(folder.join("LocalCache").join("Roaming").join("Claude").join(CONFIG_FILE));
        }
    }
    candidates.push(profile.join("AppData").join("Roaming").join("Claude").join(CONFIG_FILE));
    candidates.into_iter().find(|path| path.exists())
}

fn powershell_profile() -> Option<String> {
    let output = crate::platform::command(POWERSHELL)
        .args(["-NoProfile", "-NonInteractive", "-Command", "$env:USERPROFILE"])
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if output.status.success() && !text.is_empty() {
        Some(text)
    } else {
        crate::skills::debug_log_line("Unable to get Windows USERPROFILE via PowerShell");
        None
    }
}

pub(super) fn mac_config_path(home: &Path) -> PathBuf {
    home.join("Library/Application Support/Claude").join(CONFIG_FILE)
}

fn config_path(platform: &str) -> Result<PathBuf, String> {
    if !supported(platform) {
        return Err(format!("Unsupported platform: {platform} - Claude Desktop integration only works on macOS and WSL."));
    }
    if platform == "macos" {
        let home = crate::platform::home_dir().unwrap_or_else(|| PathBuf::from("."));
        return Ok(mac_config_path(&home));
    }
    let profile = crate::runtime_env::var("USERPROFILE").ok().and_then(|value| mounted(&value)).or_else(|| powershell_profile().and_then(|value| mounted(&value)));
    match profile {
        Some(profile) if profile.exists() => {
            if let Some(found) = under_profile(&profile) {
                return Ok(found);
            }
        }
        _ => {
            if let Ok(users) = std::fs::read_dir("/mnt/c/Users") {
                for user in users.flatten() {
                    let name = user.file_name().to_string_lossy().to_string();
                    if matches!(name.as_str(), "Public" | "Default" | "Default User" | "All Users") {
                        continue;
                    }
                    if let Some(found) = under_profile(&Path::new("/mnt/c/Users").join(&name)) {
                        return Ok(found);
                    }
                }
            }
        }
    }
    Err("Could not find Claude Desktop config file in Windows. Make sure Claude Desktop is installed on Windows.".into())
}

fn expand(text: &str) -> (String, Vec<String>) {
    static REFERENCE: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)(?::-([^}]*))?\}").expect("static regex"));
    let mut missing = Vec::new();
    let expanded = REFERENCE.replace_all(text, |caps: &regex::Captures| {
        let name = &caps[1];
        match (crate::runtime_env::var(name).ok(), caps.get(2)) {
            (Some(value), _) => value,
            (None, Some(default)) => default.as_str().to_string(),
            (None, None) => {
                missing.push(name.to_string());
                caps[0].to_string()
            }
        }
    });
    (expanded.into_owned(), missing)
}

fn windows_path(text: &str) -> bool {
    static PATTERN: LazyLock<fancy_regex::Regex> = LazyLock::new(|| {
        fancy_regex::Regex::new(r"\\|(?<![A-Za-z0-9])[A-Za-z]:/|(?<![\w-])-[\w-]+:/|%/").expect("static regex")
    });
    PATTERN.is_match(text).unwrap_or(false)
}

fn entry_values(entry: &Value) -> Vec<String> {
    let mut values: Vec<String> = entry.str_at("command").map(str::to_string).into_iter().collect();
    values.extend(entry.array_at("args").into_iter().flatten().filter_map(Value::as_str).map(str::to_string));
    values.extend(entry.obj_at("env").into_iter().flat_map(|env| env.values()).filter_map(Value::as_str).map(str::to_string));
    values
}

fn left_out_on_wsl(entry: &Value) -> bool {
    entry_values(entry).iter().any(|value| {
        let (expanded, missing) = expand(value);
        !missing.is_empty() || windows_path(value) || windows_path(&expanded)
    })
}

fn servers_in(root: &Value, platform: &str) -> (Vec<(String, Value)>, Vec<String>) {
    let entries: Vec<(String, &Value)> = match root.get("mcpServers") {
        Some(Value::Object(map)) => map.iter().map(|(name, entry)| (name.clone(), entry)).collect(),
        Some(Value::Array(items)) => items.iter().enumerate().map(|(index, entry)| (index.to_string(), entry)).collect(),
        _ => return (Vec::new(), Vec::new()),
    };
    let mut servers = Vec::new();
    let mut left_out = Vec::new();
    for (name, entry) in entries {
        if !super::is_stdio_entry(entry) {
            continue;
        }
        if platform == "wsl" && left_out_on_wsl(entry) {
            left_out.push(name);
        } else {
            servers.push((name, parsed_stdio(entry)));
        }
    }
    (servers, left_out)
}

fn parsed_stdio(entry: &Value) -> Value {
    let mut parsed = serde_json::Map::new();
    for key in ["type", "command", "args", "env", "timeout", "alwaysLoad", "bareElicitationCapability", "role"] {
        match (key, entry.get(key)) {
            ("args", None) => {
                parsed.insert(key.into(), Value::Array(Vec::new()));
            }
            ("role", Some(role)) if role != "comms" => {}
            (_, Some(value)) => {
                parsed.insert(key.into(), value.clone());
            }
            _ => {}
        }
    }
    Value::Object(parsed)
}

pub(crate) fn read(platform: &str) -> Result<Found, String> {
    if !supported(platform) {
        return Err("Unsupported platform - Claude Desktop integration only works on macOS and WSL.".into());
    }
    let path = match config_path(platform) {
        Ok(path) => path,
        Err(error) => {
            crate::skills::debug_log_at("ERROR", &format!("Failed to read Claude Desktop MCP servers: Error: {error}"));
            return Ok(Found::default());
        }
    };
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Found::default()),
        Err(error) => {
            crate::skills::debug_log_at("ERROR", &format!("Failed to read Claude Desktop MCP servers: Error: {error}"));
            return Ok(Found::default());
        }
    };
    let Ok(root) = serde_json::from_str::<Value>(&text) else { return Ok(Found::default()) };
    if !root.is_object() {
        return Ok(Found::default());
    }
    let (servers, left_out) = servers_in(&root, platform);
    Ok(Found { servers, left_out, config_path: Some(path) })
}

struct Picker {
    names: Vec<String>,
    taken: Vec<String>,
    selected: Vec<String>,
    focus: usize,
}

enum Step {
    Stay,
    Import(Vec<String>),
    Cancel,
}

impl Picker {
    fn new(names: Vec<String>, existing: &dyn Fn(&str) -> bool) -> Picker {
        let taken: Vec<String> = names.iter().filter(|name| existing(name)).cloned().collect();
        let selected = names.iter().filter(|name| !taken.contains(name)).cloned().collect();
        Picker { names, taken, selected, focus: 0 }
    }

    fn toggle(&mut self, name: &str) {
        if let Some(index) = self.selected.iter().position(|picked| picked == name) {
            self.selected.remove(index);
        } else {
            self.selected.push(name.to_string());
        }
    }

    fn key(&mut self, key: crossterm::event::KeyEvent) -> Step {
        use crossterm::event::{KeyCode, KeyModifiers};
        let rows = self.names.len() + 1;
        match key.code {
            KeyCode::Up => self.focus = self.focus.saturating_sub(1),
            KeyCode::Down => self.focus = (self.focus + 1).min(rows - 1),
            KeyCode::Char('p') if key.modifiers.contains(KeyModifiers::CONTROL) => self.focus = self.focus.saturating_sub(1),
            KeyCode::Char('n') if key.modifiers.contains(KeyModifiers::CONTROL) => self.focus = (self.focus + 1).min(rows - 1),
            KeyCode::Char(' ') => {
                if let Some(name) = self.names.get(self.focus).cloned() {
                    self.toggle(&name);
                }
            }
            KeyCode::Enter => match self.names.get(self.focus).cloned() {
                Some(name) => self.toggle(&name),
                None => return Step::Import(self.names.iter().filter(|name| self.selected.contains(name)).cloned().collect()),
            },
            KeyCode::Esc => return Step::Cancel,
            KeyCode::Char('c' | 'd') if key.modifiers.contains(KeyModifiers::CONTROL) => return Step::Cancel,
            _ => {}
        }
        Step::Stay
    }

    fn lines(&self, width: usize, theme: &crate::tui::markdown::Theme) -> Vec<ratatui::text::Line<'static>> {
        use ratatui::style::{Modifier, Style};
        use ratatui::text::{Line, Span};
        let dim = theme.dim_style();
        let accent = Style::default().fg(theme.suggestion);
        let count = self.names.len();
        let mut out = vec![
            Line::from(Span::raw("\u{2500}".repeat(width))),
            Line::from(vec![Span::raw("  "), Span::styled("Import MCP servers from Claude Desktop", Style::default().add_modifier(Modifier::BOLD))]),
            Line::from(vec![Span::raw("  "), Span::styled(format!("Found {count} MCP {} in Claude Desktop.", plural(count)), dim)]),
            Line::default(),
        ];
        if !self.taken.is_empty() {
            let warning = Style::default().fg(theme.warning);
            for (index, row) in crate::onboarding::wrap("Some of these names are taken. If selected, those servers get a number added to the name.", width.saturating_sub(6).max(1)).into_iter().enumerate() {
                let lead = if index == 0 { "\u{26a0} " } else { "  " };
                out.push(Line::from(vec![Span::raw("  "), Span::styled(lead, warning), Span::styled(row, warning)]));
            }
        }
        out.push(Line::from(vec![Span::raw("  "), Span::raw("Which servers do you want to import?")]));
        for (index, name) in self.names.iter().enumerate() {
            let focused = index == self.focus;
            let on = self.selected.contains(name);
            let mut spans = vec![
                Span::raw("  "),
                if focused { Span::styled("\u{276f} ", accent) } else { Span::raw("  ") },
                if on { Span::styled("\u{2714} ", Style::default().fg(theme.success)) } else { Span::raw("\u{25ef} ") },
                Span::styled(name.clone(), if focused { accent } else { Style::default() }),
            ];
            if self.taken.contains(name) {
                spans.push(Span::styled("  already exists", dim));
            }
            out.push(Line::from(spans));
        }
        let focused = self.focus == count;
        out.push(Line::from(vec![
            Span::raw("  "),
            if focused { Span::styled("\u{276f} ", accent) } else { Span::raw("  ") },
            Span::styled("Import selected", if focused { accent } else { Style::default() }),
        ]));
        out.push(Line::default());
        let guide = crate::keybindings::byline(&[
            crate::keybindings::key_hint("space", "toggle"),
            crate::keybindings::key_hint("enter", "select"),
            crate::keybindings::hint("confirm:no", "Confirmation", "Esc", "cancel"),
        ]);
        out.push(Line::from(vec![Span::raw("  "), Span::styled(guide, dim)]));
        out
    }
}

fn plural(count: usize) -> &'static str {
    if count == 1 {
        "server"
    } else {
        "servers"
    }
}

fn free_name(name: &str, existing: &dyn Fn(&str) -> bool, offered: &[(String, Value)]) -> String {
    if !existing(name) {
        return name.to_string();
    }
    let mut n = 1;
    loop {
        let candidate = format!("{name}_{n}");
        if !existing(&candidate) && !offered.iter().any(|(offered, _)| *offered == candidate) {
            return candidate;
        }
        n += 1;
    }
}

fn pick(picker: &mut Picker) -> Step {
    use crossterm::event::{self, Event, KeyEventKind};
    use ratatui::backend::CrosstermBackend;
    use ratatui::widgets::Paragraph;
    use ratatui::{Terminal, TerminalOptions, Viewport};

    if !std::io::stdin().is_terminal() || crossterm::terminal::enable_raw_mode().is_err() {
        return Step::Cancel;
    }
    let theme = crate::tui::markdown::Theme::for_name(&crate::config::global_theme().unwrap_or_else(|| "dark".into()));
    let mut terminal: Option<Terminal<CrosstermBackend<crate::ansi::AnsiStdout>>> = None;
    let mut height = 0u16;
    let mut draw = |picker: &Picker, terminal: &mut Option<Terminal<CrosstermBackend<crate::ansi::AnsiStdout>>>| {
        let (columns, rows) = crossterm::terminal::size().unwrap_or((80, 24));
        let lines = picker.lines(columns as usize, &theme);
        let wanted = (lines.len() as u16).clamp(1, rows.max(1));
        if terminal.is_none() || wanted > height {
            if let Some(old) = terminal.as_mut() {
                let top = old.get_frame().area().y;
                let _ = old.clear();
                let _ = old.set_cursor_position((0, top));
            }
            *terminal = Terminal::with_options(CrosstermBackend::new(crate::ansi::AnsiStdout::new()), TerminalOptions { viewport: Viewport::Inline(wanted) }).ok();
            height = wanted;
        }
        if let Some(terminal) = terminal.as_mut() {
            let _ = terminal.hide_cursor();
            let _ = terminal.draw(|frame| frame.render_widget(Paragraph::new(lines), frame.area()));
        }
    };
    draw(picker, &mut terminal);
    let step = loop {
        let Ok(Event::Key(key)) = event::read() else { continue };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        match picker.key(key) {
            Step::Stay => draw(picker, &mut terminal),
            done => break done,
        }
    };
    if let Some(mut terminal) = terminal {
        let area = terminal.get_frame().area();
        let _ = terminal.set_cursor_position((0, area.y + area.height.saturating_sub(1)));
        let _ = terminal.show_cursor();
    }
    let _ = crossterm::terminal::disable_raw_mode();
    println!();
    step
}

fn themed(kind: &str, text: &str) -> String {
    if crate::daemon_client::claude_color_level(std::io::stdout().is_terminal()) == 0 {
        return text.to_string();
    }
    let theme = crate::tui::markdown::Theme::for_name(&crate::config::global_theme().unwrap_or_else(|| "dark".into()));
    let color = if kind == "success" { theme.success } else { theme.error };
    crate::terminal_setup::paint_error(color, text)
}

fn add(cwd: &Path, scope: &str, name: &str, entry: &Value) -> Result<(), String> {
    if let Some(refusal) = crate::mcp_add_refusal(cwd, scope, name, false)
        .or_else(super::policy::add_scope_refusal)
        .or_else(|| super::policy::add_refusal(name, entry))
        .or_else(|| crate::mcp_add_refusal(cwd, scope, name, true))
    {
        return Err(refusal);
    }
    super::add_server(cwd, scope, name, entry).map_err(|error| error.to_string())
}

pub(crate) async fn run(cwd: &Path, scope: &str) -> i32 {
    let platform = crate::terminal_io::platform();
    let found = match read(platform) {
        Ok(found) => found,
        Err(error) => {
            crate::console::cli_error!("{}", crate::cli_mark(crate::CliGlyph::Cross, &error));
            return 1;
        }
    };
    let left_out = (!found.left_out.is_empty()).then(|| {
        format!(
            "Couldn't import {}: A value looks like a Windows path or uses an unset variable. Use `claude mcp add` with a Linux program and paths like /mnt/c/Users/you.",
            found.left_out.join(", ")
        )
    });
    if platform == "wsl" {
        if let Some(path) = &found.config_path {
            eprintln!("Importing from {}", path.display());
        }
    }
    if found.servers.is_empty() {
        if let Some(text) = left_out {
            crate::console::cli_error!("{}", crate::cli_mark(crate::CliGlyph::Cross, &text));
            return 1;
        }
        println!("No MCP servers found in the Claude Desktop config, or the file doesn't exist.");
        return 0;
    }
    if let Some(text) = &left_out {
        eprintln!("{}", crate::cli_mark(crate::CliGlyph::Warning, text));
    }
    let configured = super::load_servers(cwd, &[]);
    let existing = |name: &str| configured.contains_key(name);
    let mut picker = Picker::new(found.servers.iter().map(|(name, _)| name.clone()).collect(), &existing);
    let chosen = match pick(&mut picker) {
        Step::Import(chosen) => chosen,
        _ => Vec::new(),
    };
    let mut imported = 0;
    let mut failures = Vec::new();
    for name in chosen {
        let Some((_, entry)) = found.servers.iter().find(|(offered, _)| *offered == name) else { continue };
        match add(cwd, scope, &free_name(&name, &existing, &found.servers), entry) {
            Ok(()) => imported += 1,
            Err(reason) => failures.push((name, reason)),
        }
    }
    if imported > 0 {
        print!("\n{}\n", themed("success", &format!("Imported {imported} MCP {} to {scope} config.", plural(imported))));
    } else {
        print!("\nNo servers were imported.");
    }
    for (name, reason) in &failures {
        print!("\n{}\n", themed("error", &format!("Could not import {name}: {reason}")));
    }
    use std::io::Write;
    let _ = std::io::stdout().flush();
    if failures.is_empty() {
        0
    } else {
        1
    }
}

pub(crate) fn read_json_from_stdin() -> Result<String, String> {
    use std::io::Read;
    if crate::runtime_env::var("CLAUDE_CODE_CHILD_SESSION").is_ok_and(|value| !value.is_empty()) {
        return Err("Reading the JSON from stdin is refused inside a Claude Code session, because its permission prompt would not show the server. Run the command outside the session.".into());
    }
    let text = if std::io::stdin().is_terminal() {
        String::new()
    } else {
        let mut bytes = Vec::new();
        let read = std::io::stdin().lock().take(STDIN_CAP as u64 + 1).read_to_end(&mut bytes);
        if read.is_err() || bytes.len() > STDIN_CAP {
            return Err("The JSON on stdin is over the limit of 1 MiB.".into());
        }
        String::from_utf8_lossy(&bytes).into_owned()
    };
    if text.trim().is_empty() {
        return Err("There is no JSON on stdin. Pipe it in, or pass it as the argument.".into());
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn windows_drives_mount_under_mnt() {
        assert_eq!(mounted("C:\\Users\\me"), Some(PathBuf::from("/mnt/c/Users/me")));
        assert_eq!(mounted("/home/me"), None);
    }

    #[test]
    fn wsl_leaves_out_windows_paths_and_unset_variables() {
        let root = json!({"mcpServers": {
            "linux": {"command": "npx", "args": ["-y", "pkg"]},
            "drive": {"command": "node", "args": ["C:/tools/server.js"]},
            "slash": {"command": "C:\\node.exe"},
            "unset": {"command": "node", "env": {"KEY": "${DESKTOP_IMPORT_TEST_UNSET_VAR}"}},
            "url": {"type": "http", "url": "https://a.test/mcp"}
        }});
        let (servers, left_out) = servers_in(&root, "wsl");
        assert_eq!(servers.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>(), ["linux"]);
        assert_eq!(left_out, ["drive", "slash", "unset"]);
        let (servers, left_out) = servers_in(&root, "macos");
        assert_eq!(servers.len(), 4);
        assert!(left_out.is_empty());
    }

    #[test]
    fn an_imported_server_is_added_as_the_stdio_schema_reads_it() {
        let root = json!({"mcpServers": {
            "fs": {"env": {"B": "2", "A": "1"}, "command": "npx", "icon": "fs.png", "role": "ops"},
            "chat": {"command": "chat", "args": ["--x"], "role": "comms", "timeout": 5000},
        }});
        let (servers, _) = servers_in(&root, "macos");
        assert_eq!(
            serde_json::to_string(&servers[0].1).unwrap(),
            r#"{"command":"npx","args":[],"env":{"B":"2","A":"1"}}"#
        );
        assert_eq!(
            serde_json::to_string(&servers[1].1).unwrap(),
            r#"{"command":"chat","args":["--x"],"timeout":5000,"role":"comms"}"#
        );
    }

    #[test]
    fn taken_names_start_unselected_and_import_under_a_number() {
        let existing = |name: &str| matches!(name, "fs" | "fs_1");
        let picker = Picker::new(vec!["fs".into(), "web".into()], &existing);
        assert_eq!(picker.taken, ["fs"]);
        assert_eq!(picker.selected, ["web"]);
        let offered = vec![("fs".to_string(), json!({})), ("fs_2".to_string(), json!({}))];
        assert_eq!(free_name("fs", &existing, &offered), "fs_3");
        assert_eq!(free_name("web", &existing, &offered), "web");
    }

    #[test]
    fn the_picker_toggles_rows_and_imports_in_offer_order() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let press = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let mut picker = Picker::new(vec!["a".into(), "b".into(), "c".into()], &|_: &str| false);
        assert!(matches!(picker.key(press(KeyCode::Char(' '))), Step::Stay));
        picker.key(press(KeyCode::Down));
        picker.key(press(KeyCode::Enter));
        picker.key(press(KeyCode::Enter));
        for _ in 0..3 {
            picker.key(press(KeyCode::Down));
        }
        match picker.key(press(KeyCode::Enter)) {
            Step::Import(chosen) => assert_eq!(chosen, ["b", "c"]),
            _ => panic!("expected an import"),
        }
        assert!(matches!(picker.key(press(KeyCode::Esc)), Step::Cancel));
    }
}
