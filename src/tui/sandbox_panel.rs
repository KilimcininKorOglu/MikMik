use crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::{json, Value};

use super::markdown::Theme;
use crate::editor_edits::{Ctx, Patch, Source};
use crate::platform::{platform, Platform};
use crate::sandbox_cmd::{self, Posture};

const TITLE: &str = "Sandbox";
const TAB_MODE: &str = "Mode";
const TAB_OVERRIDES: &str = "Overrides";
const TAB_CONFIG: &str = "Config";
const TAB_DEPENDENCIES: &str = "Dependencies";
const MODE_AUTO_ALLOW: &str = "Sandbox commands, with auto-allow";
const MODE_REGULAR: &str = "Sandbox commands, with regular permissions";
const MODE_PLAIN: &str = "Sandbox commands";
const MODE_NONE: &str = "No sandbox";
const ALLOW_FALLBACK: &str = "Allow unsandboxed fallback";
const STRICT: &str = "Strict sandbox mode";
const OVERRIDES_LOCKED: &str =
    "Override settings are managed by a higher-priority configuration and cannot be changed locally.";
const NOT_ENABLED: &str = "Sandbox is not enabled";
const NOT_ENABLED_HINT: &str = "Turn the sandbox on in the Mode tab to set overrides";
const AUTO_ALLOW_LEAD: &str = "Auto-allow mode:";
const AUTO_ALLOW_HELP: &str =
    "Commands will try to run in the sandbox automatically, and attempts to run outside of the sandbox fallback to regular permissions. Explicit ask/deny rules are always respected.";
const FALLBACK_HELP: &str =
    "When a command fails due to sandbox restrictions, MikMik can retry with dangerouslyDisableSandbox to run outside the sandbox (falling back to default permissions).";
const STRICT_HELP: &str =
    "All commands invoked by the model must run in the sandbox unless they are explicitly listed in excludedCommands.";
const DOCS: &str = "https://code.claude.com/docs/en/sandboxing";
const DOCS_OVERRIDES: &str = "https://code.claude.com/docs/en/sandboxing#configure-sandboxing";

const RESULT_AUTO_ALLOW: &str = "\u{2713} Sandbox enabled with auto-allow for bash commands";
const RESULT_REGULAR: &str = "\u{2713} Sandbox enabled with regular bash permissions";
const RESULT_ENABLED: &str = "\u{2713} Sandbox enabled";
const RESULT_DISABLED: &str = "\u{25cb} Sandbox disabled";
const RESULT_OPEN: &str = "\u{2713} Unsandboxed fallback allowed - commands can run outside sandbox when necessary";
const RESULT_CLOSED: &str =
    "\u{2713} Strict sandbox mode - all commands must run in sandbox or be excluded via the `excludedCommands` option";
const NOT_CHANGED: &str = "\u{2717} Sandbox settings not changed: ";

const GUIDE_HEADER: &str = "\u{2193} to navigate \u{b7} \u{2190}/\u{2192} to switch \u{b7} esc to close";
const GUIDE_LIST: &str = "\u{2191}/\u{2193} to navigate \u{b7} \u{2190}/\u{2192} to switch \u{b7} enter to select \u{b7} esc to close";
const GUIDE_TABS: &str = "\u{2190}/\u{2192} to switch \u{b7} esc to close";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Choice {
    AutoAllow,
    Regular,
    Plain,
    None,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Mode,
    Overrides,
    Config,
    Dependencies,
}

fn tone(text: &str, success: bool) -> String {
    let theme = Theme::for_name(&crate::config::global_theme().unwrap_or_else(|| "light".into()));
    let color = if success { theme.success } else { theme.error };
    let code = match color {
        Color::Rgb(r, g, b) => format!("38;2;{r};{g};{b}"),
        Color::Indexed(index) => format!("38;5;{index}"),
        Color::Black => "30".into(),
        Color::Red => "31".into(),
        Color::Green => "32".into(),
        Color::Yellow => "33".into(),
        Color::Blue => "34".into(),
        Color::Magenta => "35".into(),
        Color::Cyan => "36".into(),
        Color::Gray => "37".into(),
        Color::DarkGray => "90".into(),
        Color::LightRed => "91".into(),
        Color::LightGreen => "92".into(),
        Color::LightYellow => "93".into(),
        Color::LightBlue => "94".into(),
        Color::LightMagenta => "95".into(),
        Color::LightCyan => "96".into(),
        Color::White => "97".into(),
        Color::Reset => return text.to_string(),
    };
    format!("\x1b[{code}m{text}\x1b[39m")
}

fn session_ctx() -> Ctx {
    let (settings, sources, _) = crate::config::launch_settings();
    Ctx::sandbox(settings.as_deref(), sources.as_deref())
}

pub(super) fn command(args: &str) -> Option<String> {
    let ctx = session_ctx();
    let posture = Posture::new(&ctx);
    if !posture.supported() {
        let text = if platform() == Platform::Wsl {
            "Sandboxing needs WSL2. WSL1 isn't supported."
        } else {
            "Sandboxing only works on macOS, Linux, and WSL2."
        };
        return Some(tone(text, false));
    }
    if !posture.in_enabled_list() {
        return Some(tone(
            &format!("Sandboxing is turned off on this platform ({}) by the enabledPlatforms setting.", platform().as_str()),
            false,
        ));
    }
    if posture.locked() {
        return Some(tone("Sandbox settings can't be changed here. Higher-priority settings override them.", false));
    }
    let args = args.trim();
    if args.is_empty() {
        return None;
    }
    let sub = args.split(' ').next().unwrap_or_default();
    if sub != "exclude" {
        return Some(tone(&format!("Unknown subcommand \"{sub}\". Available: exclude"), false));
    }
    let typed = args.get(8..).unwrap_or_default().trim();
    if typed.is_empty() {
        return Some(tone("Nothing excluded. Add a pattern, like /sandbox exclude \"npm run test:*\"", false));
    }
    Some(exclude(&ctx, &posture, typed))
}

fn exclude(ctx: &Ctx, posture: &Posture, typed: &str) -> String {
    let pattern = typed.strip_prefix(['"', '\'']).unwrap_or(typed);
    let pattern = pattern.strip_suffix(['"', '\'']).unwrap_or(pattern).to_string();
    let managed_only = ctx
        .policy
        .as_ref()
        .and_then(|policy| policy.get("sandbox"))
        .and_then(|sandbox| sandbox.get("allowManagedExcludedCommandsOnly"))
        == Some(&Value::Bool(true));
    if managed_only {
        return tone(&format!("Can't exclude \"{pattern}\". Your admin manages this list. Ask them to add it."), false);
    }
    let trusted_only = posture.trusted_tiers_only();
    if trusted_only && !ctx.enabled(Source::User) {
        return tone(
            &format!("Can't exclude \"{pattern}\": this session's sandbox policy limits exclusions to trusted settings (managed policy, a --settings file, user settings), and user settings are turned off here (--setting-sources), so there is no settings file where the exclusion would take effect. Re-enable user settings, or add it to the managed or --settings configuration."),
            false,
        );
    }
    let source = if trusted_only { Source::User } else { Source::Local };
    let added = pattern.clone();
    let _ = ctx.update(source, move |settings| {
        let mut list: Vec<Value> = settings
            .and_then(|settings| settings.get("sandbox"))
            .and_then(|sandbox| sandbox.get("excludedCommands"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if list.iter().any(|entry| entry.as_str() == Some(added.as_str())) {
            return None;
        }
        list.push(json!(added));
        Some(Patch::object(vec![("sandbox", Patch::Merge(vec![("excludedCommands".into(), Patch::Put(Value::Array(list)))]))]))
    });
    let path = ctx.path(source);
    let relative = crate::ide::relative(&ctx.cwd, &path.to_string_lossy());
    let shown = if relative.starts_with("..") { path.display().to_string() } else { relative };
    tone(&format!("Added \"{pattern}\" to excluded commands in {shown}"), true)
}

pub(super) struct Dialog {
    tab: Tab,
    header: bool,
    cursor: usize,
    mode: Choice,
    auto_allow_supported: bool,
    allow_unsandboxed: bool,
    locked: bool,
    dependencies: Vec<String>,
    reader: super::panel::ReaderEntry,
}

impl Dialog {
    pub(super) fn new() -> Dialog {
        let ctx = session_ctx();
        let posture = Posture::new(&ctx);
        let enabled = posture.enabled_in_settings();
        let auto_allow_supported = posture.auto_allow_supported();
        let mode = if !enabled {
            Choice::None
        } else if posture.auto_allow_enabled() {
            Choice::AutoAllow
        } else if auto_allow_supported {
            Choice::Regular
        } else {
            Choice::Plain
        };
        let dependencies = posture.dependency_errors();
        let mut dialog = Dialog {
            tab: if dependencies.is_empty() { Tab::Mode } else { Tab::Dependencies },
            header: true,
            cursor: 0,
            mode,
            auto_allow_supported,
            allow_unsandboxed: posture.unsandboxed_allowed(),
            locked: posture.locked() || posture.fallback_closed_by_trusted_tier(),
            dependencies,
            reader: Default::default(),
        };
        dialog.cursor = dialog.current_index();
        dialog
    }

    fn rows(&self) -> Vec<Choice> {
        let mut rows = Vec::new();
        if self.auto_allow_supported {
            rows.push(Choice::AutoAllow);
            rows.push(Choice::Regular);
        } else {
            rows.push(Choice::Plain);
        }
        rows.push(Choice::None);
        rows
    }

    fn current_index(&self) -> usize {
        match self.tab {
            Tab::Mode => self.rows().iter().position(|choice| *choice == self.mode).unwrap_or(0),
            Tab::Overrides => usize::from(!self.allow_unsandboxed),
            Tab::Config | Tab::Dependencies => 0,
        }
    }

    fn has_list(&self) -> bool {
        self.tab == Tab::Mode || self.tab == Tab::Overrides && self.mode != Choice::None && !self.locked
    }

    fn list_len(&self) -> usize {
        if self.tab == Tab::Mode { self.rows().len() } else { 2 }
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> Option<String> {
        if key.code == KeyCode::Esc {
            return Some(String::new());
        }
        if matches!(key.code, KeyCode::Tab | KeyCode::BackTab | KeyCode::Left | KeyCode::Right) {
            if self.dependencies.is_empty() {
                let back = matches!(key.code, KeyCode::Left | KeyCode::BackTab);
                self.tab = match (self.tab, back) {
                    (Tab::Mode, true) => Tab::Config,
                    (Tab::Overrides, true) => Tab::Mode,
                    (Tab::Config, true) => Tab::Overrides,
                    (Tab::Mode, false) => Tab::Overrides,
                    (Tab::Overrides, false) => Tab::Config,
                    (Tab::Config | Tab::Dependencies, _) => Tab::Mode,
                };
                self.header = true;
                self.cursor = self.current_index();
                self.reader = Default::default();
            }
            return None;
        }
        if !self.has_list() {
            return None;
        }
        if super::panel::screen_reader_mode() {
            let len = self.list_len();
            match self.reader.key(key, len, true, &|_| false) {
                (super::panel::ReaderKey::Submit, Some(at)) => {
                    self.cursor = at;
                    return Some(self.choose(at));
                }
                (super::panel::ReaderKey::Cancel, _) => return Some(String::new()),
                (super::panel::ReaderKey::Pass, _) => {}
                _ => return None,
            }
        }
        if self.header {
            if key.code == KeyCode::Down {
                self.header = false;
                self.cursor = self.current_index();
            }
            return None;
        }
        match key.code {
            KeyCode::Up if self.cursor == 0 => self.header = true,
            KeyCode::Up => self.cursor -= 1,
            KeyCode::Down => self.cursor = (self.cursor + 1).min(self.list_len() - 1),
            KeyCode::Enter => return Some(self.choose(self.cursor)),
            _ => {}
        }
        None
    }

    fn choose(&mut self, at: usize) -> String {
        if self.tab == Tab::Mode {
            let choice = self.rows()[at];
            self.mode = choice;
            self.apply(choice)
        } else {
            self.allow_unsandboxed = at == 0;
            self.apply_fallback(at == 0)
        }
    }

    fn reader_lines(&self) -> Vec<Line<'static>> {
        let options = if self.tab == Tab::Mode {
            self.rows().iter().enumerate().map(|(index, choice)| super::panel::read_option(index + 1, label(*choice), None, false, *choice == self.mode)).collect()
        } else {
            [ALLOW_FALLBACK, STRICT].iter().enumerate().map(|(index, text)| super::panel::read_option(index + 1, text, None, false, (index == 0) == self.allow_unsandboxed)).collect()
        };
        super::panel::reader_lines(options, &self.reader, true).into_iter().map(|line| Line::from(vec![Span::raw("  "), Span::raw(line)])).collect()
    }

    fn apply(&mut self, choice: Choice) -> String {
        let mode = match choice {
            Choice::AutoAllow => "auto-allow",
            Choice::Regular | Choice::Plain => "regular",
            Choice::None => "disabled",
        };
        match sandbox_cmd::settings_edit(&session_ctx(), &json!({ "mode": mode })) {
            Ok(_) => match choice {
                Choice::AutoAllow => RESULT_AUTO_ALLOW.to_string(),
                Choice::Regular => RESULT_REGULAR.to_string(),
                Choice::Plain => RESULT_ENABLED.to_string(),
                Choice::None => RESULT_DISABLED.to_string(),
            },
            Err(error) => format!("{NOT_CHANGED}{error}"),
        }
    }

    fn apply_fallback(&mut self, allow: bool) -> String {
        match sandbox_cmd::settings_edit(&session_ctx(), &json!({ "allowUnsandboxedCommands": allow })) {
            Ok(_) if allow => RESULT_OPEN.to_string(),
            Ok(_) => RESULT_CLOSED.to_string(),
            Err(error) => format!("{NOT_CHANGED}{error}"),
        }
    }

    fn tab_row(&self, theme: &Theme) -> Line<'static> {
        let tabs: Vec<(Tab, &str)> = if self.dependencies.is_empty() {
            vec![(Tab::Mode, TAB_MODE), (Tab::Overrides, TAB_OVERRIDES), (Tab::Config, TAB_CONFIG)]
        } else {
            vec![(Tab::Dependencies, TAB_DEPENDENCIES)]
        };
        let at = tabs.iter().position(|(tab, _)| *tab == self.tab).unwrap_or(0);
        let mut spans = vec![Span::raw("  "), Span::styled(TITLE, Style::default().add_modifier(Modifier::BOLD))];
        for (index, (tab, title)) in tabs.iter().enumerate() {
            spans.push(Span::raw(" "));
            let keys = self.dependencies.is_empty().then(|| {
                let steps = super::hit::tab_steps(KeyCode::Right, at, index, tabs.len());
                if steps.is_empty() && !self.header { super::hit::presses(KeyCode::Right, tabs.len()) } else { steps }
            });
            spans.push(super::hit::tab(title, *tab == self.tab, self.header, theme.suggestion, theme, keys));
        }
        Line::from(spans)
    }

    fn option_row(&self, index: usize, text: &str, saved: bool, theme: &Theme) -> Line<'static> {
        let focused = index == self.cursor;
        let pointer = if self.header { theme.dim_style() } else { Style::default().fg(theme.suggestion) };
        let label = if focused && !self.header { Style::default().fg(theme.suggestion) } else { Style::default() };
        Line::from(vec![
            Span::raw("  "),
            Span::styled(if focused { "\u{276f} " } else { "  " }, pointer),
            Span::styled(if saved { "\u{2714} " } else { "  " }, Style::default().fg(theme.success)),
            Span::styled(text.to_string(), label),
        ])
    }

    fn note(out: &mut Vec<Line<'static>>, lead: &str, text: &str, width: usize, theme: &Theme) {
        let dim = theme.dim_style();
        let whole = format!("{lead} {text}");
        for (index, row) in super::misc_panels::wrap(&whole, width.saturating_sub(4).max(1)).into_iter().enumerate() {
            let mut spans = vec![Span::raw("  ")];
            match row.strip_prefix(lead).filter(|_| index == 0) {
                Some(rest) => {
                    spans.push(Span::styled(lead.to_string(), dim.add_modifier(Modifier::BOLD)));
                    spans.push(Span::styled(rest.to_string(), dim));
                }
                None => spans.push(Span::styled(row, dim)),
            }
            out.push(Line::from(spans));
        }
    }

    fn learn_more(url: &str, theme: &Theme) -> Line<'static> {
        Line::from(vec![Span::raw("  "), Span::styled(format!("Learn more: {url}"), theme.dim_style())])
    }

    pub(super) fn lines(&self, width: usize, accent: Color, theme: &Theme) -> Vec<Line<'static>> {
        let dim = theme.dim_style();
        let mut out = vec![Line::from(Span::styled("\u{2500}".repeat(width), Style::default().fg(accent))), self.tab_row(theme), Line::default()];
        let reads = super::panel::screen_reader_mode() && self.has_list();
        match self.tab {
            Tab::Dependencies => {
                if cfg!(target_os = "macos") {
                    out.push(Line::from("  seatbelt  built into macOS"));
                }
                for error in &self.dependencies {
                    out.push(Line::from(vec![Span::raw("  "), Span::styled(error.clone(), dim)]));
                }
            }
            Tab::Mode => {
                if reads {
                    out.extend(self.reader_lines());
                } else {
                    for (index, choice) in self.rows().iter().enumerate() {
                        out.push(self.option_row(index, label(*choice), *choice == self.mode, theme));
                    }
                }
                if self.auto_allow_supported {
                    out.push(Line::default());
                    Self::note(&mut out, AUTO_ALLOW_LEAD, AUTO_ALLOW_HELP, width, theme);
                }
                out.push(Line::default());
                out.push(Self::learn_more(DOCS, theme));
            }
            Tab::Overrides => {
                if self.mode == Choice::None {
                    out.push(Line::from(vec![Span::raw("  "), Span::styled(NOT_ENABLED, dim)]));
                    out.push(Line::from(vec![Span::raw("  "), Span::styled(NOT_ENABLED_HINT, dim)]));
                } else if self.locked {
                    out.push(Line::from(vec![Span::raw("  "), Span::styled(OVERRIDES_LOCKED, dim)]));
                    out.push(Line::default());
                    out.push(Line::from(vec![
                        Span::raw("  "),
                        Span::styled("Current setting:", Style::default().add_modifier(Modifier::BOLD)),
                        Span::raw("  "),
                        Span::raw(if self.allow_unsandboxed { ALLOW_FALLBACK } else { STRICT }),
                    ]));
                } else {
                    if reads {
                        out.extend(self.reader_lines());
                    } else {
                        out.push(self.option_row(0, ALLOW_FALLBACK, self.allow_unsandboxed, theme));
                        out.push(self.option_row(1, STRICT, !self.allow_unsandboxed, theme));
                    }
                    out.push(Line::default());
                    Self::note(&mut out, &format!("{ALLOW_FALLBACK}:"), FALLBACK_HELP, width, theme);
                    out.push(Line::default());
                    Self::note(&mut out, &format!("{STRICT}:"), STRICT_HELP, width, theme);
                    out.push(Line::default());
                    out.push(Self::learn_more(DOCS_OVERRIDES, theme));
                }
            }
            Tab::Config => {
                if self.mode == Choice::None {
                    out.push(Line::from(vec![Span::raw("  "), Span::styled(NOT_ENABLED, dim)]));
                } else {
                    self.config_rows(&mut out, width, theme);
                }
            }
        }
        out.push(Line::default());
        let guide = if !self.dependencies.is_empty() {
            "esc to close"
        } else if !self.has_list() {
            GUIDE_TABS
        } else if self.header {
            GUIDE_HEADER
        } else {
            GUIDE_LIST
        };
        out.push(super::misc_panels::hint(guide, theme));
        out
    }

    fn config_rows(&self, out: &mut Vec<Line<'static>>, width: usize, theme: &Theme) {
        let policy = crate::sandbox::Policy::session();
        let tiers = crate::config::settings_sources();
        let cwd = std::env::current_dir().unwrap_or_default();
        let session_id = crate::runtime_env::var("CLAUDE_SESSION_ID").unwrap_or_default();
        let shown = crate::sandbox::shown_lists::build(&crate::sandbox::shown_lists::Inputs::session(&tiers, &policy, &cwd, &session_id));
        let none: Vec<String> = Vec::new();
        let rows = [
            ("Excluded commands", &policy.excluded),
            ("Reads denied", &shown.reads_denied),
            ("Reads allowed anyway", if shown.reads_denied.is_empty() { &none } else { &shown.reads_allowed_anyway }),
            ("Writes allowed", &shown.writes_allowed),
            ("Writes denied", if shown.writes_allowed.is_empty() { &none } else { &shown.writes_denied }),
            ("Hosts allowed", &policy.allowed_domains),
            ("Hosts denied", &policy.denied_domains),
            ("Unix sockets allowed", if cfg!(target_os = "linux") { &none } else { &policy.allow_unix_sockets }),
        ];
        let shown: Vec<(&str, String)> = rows
            .into_iter()
            .filter(|(label, entries)| !entries.is_empty() || *label == "Excluded commands")
            .map(|(label, entries)| (label, if entries.is_empty() { "none".to_string() } else { entries.join(", ") }))
            .collect();
        let label_width = shown.iter().map(|(label, _)| label.chars().count() + 1).max().unwrap_or(0);
        let cap = width.saturating_sub(4 + label_width + 2).max(1);
        for (label, value) in shown {
            for (index, row) in super::misc_panels::wrap_ansi(&value, cap, false).into_iter().enumerate() {
                let cell = if index == 0 {
                    Span::styled(format!("{label}:{}", " ".repeat(label_width - label.chars().count() - 1)), Style::default().add_modifier(Modifier::BOLD))
                } else {
                    Span::raw(" ".repeat(label_width))
                };
                out.push(Line::from(vec![Span::raw("  "), cell, Span::raw("  "), Span::raw(row)]));
            }
        }
        if cfg!(target_os = "linux") && !policy.allow_all_unix_sockets && !policy.allow_unix_sockets.is_empty() {
            let warn = Style::default().fg(theme.warning);
            out.push(Line::from(vec![Span::raw("  "), Span::styled("\u{26a0} ", warn), Span::styled("allowUnixSockets has no effect in the Linux sandbox", warn)]));
            let detail = policy.allow_unix_sockets.iter().map(|s| s.trim()).collect::<Vec<_>>().join(", ");
            for row in super::misc_panels::wrap(&detail, width.saturating_sub(6).max(1)) {
                out.push(Line::from(vec![Span::raw("    "), Span::styled(row, theme.dim_style())]));
            }
        }
    }
}

pub(super) fn clip_to_screen(mut lines: Vec<Line<'static>>, width: usize, height: usize, theme: &Theme) -> Vec<Line<'static>> {
    if height == 0 || width == 0 || lines.len() <= height {
        return lines;
    }
    lines.truncate(height);
    if let Some(last) = lines.last_mut() {
        let room = width - 1;
        let mut kept: Vec<Span<'static>> = Vec::new();
        let mut used = 0;
        'spans: for span in last.spans.drain(..) {
            let mut text = String::new();
            for ch in span.content.chars() {
                let cells = bun_width::width(ch.encode_utf8(&mut [0; 4]));
                if used + cells > room {
                    if !text.is_empty() {
                        kept.push(Span::styled(text, span.style));
                    }
                    break 'spans;
                }
                used += cells;
                text.push(ch);
            }
            if !text.is_empty() {
                kept.push(Span::styled(text, span.style));
            }
        }
        kept.push(Span::raw(" ".repeat(room - used)));
        kept.push(Span::styled("\u{2193}", theme.dim_style()));
        last.spans = kept;
    }
    lines
}

fn label(choice: Choice) -> &'static str {
    match choice {
        Choice::AutoAllow => MODE_AUTO_ALLOW,
        Choice::Regular => MODE_REGULAR,
        Choice::Plain => MODE_PLAIN,
        Choice::None => MODE_NONE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dialog(tab: Tab, mode: Choice, locked: bool) -> Dialog {
        let mut dialog = Dialog {
            tab,
            header: true,
            cursor: 0,
            mode,
            auto_allow_supported: true,
            allow_unsandboxed: true,
            locked,
            dependencies: Vec::new(),
            reader: Default::default(),
        };
        dialog.cursor = dialog.current_index();
        dialog
    }

    fn text(lines: &[Line<'static>]) -> Vec<String> {
        lines.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect()).collect()
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, crossterm::event::KeyModifiers::NONE)
    }

    #[test]
    fn down_from_the_tab_row_focuses_the_saved_value_and_keeps_the_dialog_open() {
        let theme = Theme::for_name("dark");
        let mut dialog = dialog(Tab::Mode, Choice::None, false);
        let shown = text(&dialog.lines(100, Color::Blue, &theme));
        assert_eq!(shown[1], "  Sandbox  Mode   Overrides   Config ");
        assert!(shown.contains(&"  \u{276f} \u{2714} No sandbox".to_string()), "{shown:?}");
        assert_eq!(shown.last().unwrap(), &format!("  {GUIDE_HEADER}"));
        assert_eq!(dialog.key(key(KeyCode::Down)), None);
        assert!(!dialog.header);
        assert_eq!(dialog.cursor, 2);
        assert_eq!(text(&dialog.lines(100, Color::Blue, &theme)).last().unwrap(), &format!("  {GUIDE_LIST}"));
        dialog.cursor = 0;
        assert_eq!(dialog.key(key(KeyCode::Up)), None);
        assert!(dialog.header);
    }

    #[test]
    fn overrides_with_the_sandbox_off_say_so_dim_with_a_hint() {
        let theme = Theme::for_name("dark");
        let dialog = dialog(Tab::Overrides, Choice::None, true);
        let lines = dialog.lines(80, Color::Blue, &theme);
        let shown = text(&lines);
        let at = shown.iter().position(|row| row == "  Sandbox is not enabled").unwrap_or_else(|| panic!("{shown:?}"));
        assert_eq!(shown[at + 1], "  Turn the sandbox on in the Mode tab to set overrides");
        assert_eq!(lines[at].spans[1].style, theme.dim_style());
        assert_eq!(lines[at + 1].spans[1].style, theme.dim_style());
        assert!(!shown.iter().any(|row| row.contains(OVERRIDES_LOCKED)), "{shown:?}");
        assert_eq!(shown.last().unwrap(), &format!("  {GUIDE_TABS}"));
    }

    #[test]
    fn a_locked_override_offers_no_edits() {
        let theme = Theme::for_name("dark");
        let mut dialog = dialog(Tab::Overrides, Choice::AutoAllow, true);
        assert_eq!(dialog.key(key(KeyCode::Down)), None);
        assert_eq!(dialog.key(key(KeyCode::Enter)), None);
        assert!(dialog.allow_unsandboxed);
        let shown = text(&dialog.lines(120, Color::Blue, &theme));
        assert!(shown.contains(&format!("  {OVERRIDES_LOCKED}")), "{shown:?}");
        assert!(shown.contains(&"  Current setting:  Allow unsandboxed fallback".to_string()), "{shown:?}");
    }

    #[test]
    fn a_screen_reader_reads_the_mode_list_by_number() {
        use ratatui::widgets::{Paragraph, Widget};
        let theme = Theme::for_name("dark");
        let mut dialog = dialog(Tab::Mode, Choice::Regular, false);
        let screen = |dialog: &Dialog| {
            let lines = dialog.lines(80, Color::Blue, &theme);
            let area = ratatui::layout::Rect::new(0, 0, 80, lines.len() as u16);
            let mut buffer = ratatui::buffer::Buffer::empty(area);
            Paragraph::new(lines).render(area, &mut buffer);
            (0..area.height)
                .map(|y| (0..area.width).map(|x| buffer[(x, y)].symbol()).collect::<String>().trim_end().to_string())
                .collect::<Vec<_>>()
        };
        super::super::panel::set_screen_reader(Some(true));
        let shown = screen(&dialog);
        let at = shown.iter().position(|row| row == "  1. Sandbox commands, with auto-allow").expect("numbered rows");
        assert_eq!(
            shown[at + 1..at + 4],
            [
                "  2. (selected) Sandbox commands, with regular permissions".to_string(),
                "  3. No sandbox".to_string(),
                "  Select with numbers [1-3]. Then Enter to submit or Escape to cancel:".to_string(),
            ],
            "{shown:?}"
        );
        assert_eq!(dialog.key(key(KeyCode::Down)), None);
        assert_eq!(dialog.cursor, 1);
        dialog.key(key(KeyCode::Char('9')));
        assert_eq!(dialog.key(key(KeyCode::Enter)), None);
        assert!(screen(&dialog).contains(&"  \"9\" isn't an option. Enter a number between 1 and 3.".to_string()));
        dialog.tab = Tab::Overrides;
        dialog.reader = Default::default();
        let shown = screen(&dialog);
        assert!(shown.contains(&"  1. (selected) Allow unsandboxed fallback".to_string()), "{shown:?}");
        assert!(shown.contains(&"  2. Strict sandbox mode".to_string()), "{shown:?}");
        assert_eq!(dialog.key(key(KeyCode::Esc)), Some(String::new()));
        super::super::panel::set_screen_reader(None);
    }
}
