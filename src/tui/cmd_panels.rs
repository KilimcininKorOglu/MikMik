use std::time::Duration;
use std::path::{Path, PathBuf};

use bun_width::StringWidth;
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::markdown::Theme;
use super::misc_panels::{wrap, MiscPanel};
use super::{panel, App, UiItem};
use crate::api::ContentBlock;
use crate::autocompact_command as autocompact;
use crate::effort_command as effort;
use crate::onboarding::{ProviderSetup, SetupOutcome};

pub(super) enum CmdPanel {
    Effort(Effort),
    AutoCompact(AutoCompact),
    AddDir(AddDir),
    Provider(Provider),
    Changelog(super::changelog::Changelog),
    EffortConfirm(EffortConfirm),
    DesktopDownload(DesktopDownload),
    DesktopOpening(DesktopOpening),
    CdTrust(super::cd_trust::CdTrust),
    CdMcp(super::cd_mcp::CdMcp),
}

pub(super) struct DesktopOpening {
    started: std::time::Instant,
    done: Option<std::time::Instant>,
    reduced_motion: bool,
}

pub(super) struct DesktopDownload {
    message: String,
    yes: bool,
}

pub(super) enum EffortResume {
    Arg(String),
    Slider(Box<Effort>, bool),
}

pub(super) struct EffortConfirm {
    target: String,
    kept: String,
    yes: bool,
    resume: EffortResume,
}

enum Step {
    Stay,
    Close { result: Option<String>, drop_echo: bool },
    Relaunch,
}

fn dim(theme: &Theme) -> Style {
    theme.dim_style()
}

pub(super) fn frame(width: usize, title: &str, subtitle: Option<&str>, theme: &Theme) -> Vec<Line<'static>> {
    let mut out = vec![
        Line::from("\u{2500}".repeat(width)),
        Line::from(vec![Span::raw("  "), Span::styled(title.to_string(), Style::default().add_modifier(Modifier::BOLD))]),
    ];
    if let Some(subtitle) = subtitle {
        for row in wrap(subtitle, width.saturating_sub(4)) {
            out.push(Line::from(vec![Span::raw("  "), Span::styled(row, dim(theme))]));
        }
    }
    out.push(Line::default());
    out
}

pub(super) fn hint_rows(text: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    wrap(text, width.saturating_sub(6).max(1))
        .into_iter()
        .map(|row| Line::from(vec![Span::raw("  "), Span::styled(row, dim(theme))]))
        .collect()
}

fn paragraph(out: &mut Vec<Line<'static>>, text: &str, width: usize, style: Style) {
    for row in wrap(text, width.saturating_sub(4).max(1)) {
        out.push(Line::from(vec![Span::raw("  "), Span::styled(row, style)]));
    }
}

fn warning(out: &mut Vec<Line<'static>>, text: &str, width: usize, theme: &Theme) {
    let style = Style::default().fg(theme.warning);
    for (index, row) in wrap(text, width.saturating_sub(4).max(1)).into_iter().enumerate() {
        let lead = if index == 0 { "  \u{26a0} " } else { "    " };
        out.push(Line::from(vec![Span::styled(lead.to_string(), style), Span::styled(row, style)]));
    }
}

const SLIDER_WIDTH: usize = 42;
const TRACK_STOPS: [usize; 5] = [1, 10, 20, 30, 40];
const LABEL_GAPS: [usize; 4] = [5, 5, 5, 6];
const ULTRACODE_WIDTH: usize = 14;
const ULTRACODE_GAP: usize = 6;
const SIDE_COLUMNS: usize = 70;
const DIALOG_INSET: usize = 4;

pub(super) struct Effort {
    model: String,
    selected: usize,
    initial: usize,
    ultracode: bool,
    initial_ultracode: bool,
    session_level: String,
    count: usize,
    still: bool,
}

impl Effort {
    pub(super) fn new(model: &str, session_level: &str, explicit: Option<&str>, still: bool) -> Effort {
        let current = explicit.unwrap_or(session_level);
        let count = effort::stops(model);
        let index = crate::model::EFFORT_LEVELS.iter().position(|level| *level == current).unwrap_or(3).min(count - 1);
        let ultracode = effort::ultracode_on() && effort::ultracode_available(model);
        Effort {
            model: model.to_string(),
            selected: index,
            initial: index,
            ultracode,
            initial_ultracode: ultracode,
            session_level: session_level.to_string(),
            count,
            still,
        }
    }

    fn level(&self) -> &'static str {
        crate::model::EFFORT_LEVELS[self.selected]
    }

    fn enter_is_session_only(&self) -> bool {
        self.level() == "max" || (self.selected == self.initial && self.ultracode != self.initial_ultracode)
    }

    fn key(&mut self, key: KeyEvent) -> Option<bool> {
        if key.code == KeyCode::Enter {
            return Some(true);
        }
        match crate::keybindings::action(&key, &["EffortSlider"]).as_deref() {
            Some("effortSlider:decreaseEffort") => self.selected = self.selected.saturating_sub(1),
            Some("effortSlider:increaseEffort") => self.selected = (self.selected + 1).min(self.count - 1),
            Some("effortSlider:toggleUltracode") if effort::ultracode_available(&self.model) => self.ultracode = !self.ultracode,
            Some("effortSlider:thisSessionOnly") => return Some(false),
            _ => {}
        }
        None
    }

    fn hint(&self, width: usize) -> String {
        use super::hints::{dialog_row, Declaration, Hint};
        let session_only = self.enter_is_session_only();
        let keys = Declaration {
            hints: vec![
                Hint::on("return", if session_only { "use this session only" } else { "save" }),
                Hint::action("effortSlider:decreaseEffort", "EffortSlider", Some("adjust")),
                Hint::action("effortSlider:increaseEffort", "EffortSlider", Some("adjust")),
                Hint::action("effortSlider:adaptive", "EffortSlider", Some("")),
                Hint::action("effortSlider:toggleUltracode", "EffortSlider", Some("")),
                Hint::action("effortSlider:thisSessionOnly", "EffortSlider", Some(if session_only { "" } else { "use this session only" })),
            ],
            node: true,
            inside: true,
            ..Declaration::default()
        };
        dialog_row(&[keys], Vec::new(), None, None, Some(width))
    }

    fn color(level: &str, theme: &Theme) -> Style {
        let color = match level {
            "low" => theme.warning,
            "medium" => theme.success,
            _ => theme.suggestion,
        };
        Style::default().fg(color).add_modifier(Modifier::BOLD)
    }

    fn lines(&self, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let mut out = frame(width, "Effort", None, theme);
        let available = effort::ultracode_available(&self.model);
        let side = width >= SIDE_COLUMNS;
        let dim = dim(theme);
        let mut starts = vec![0usize];
        for (index, gap) in LABEL_GAPS.iter().enumerate().take(self.count - 1) {
            starts.push(starts[index] + crate::model::EFFORT_LEVELS[index].len() + gap);
        }
        let slider = if self.count == crate::model::EFFORT_LEVELS.len() {
            SLIDER_WIDTH
        } else {
            (starts[self.count - 1] + crate::model::EFFORT_LEVELS[self.count - 1].len()).max(14)
        };
        let total = if available && side { slider + ULTRACODE_GAP + ULTRACODE_WIDTH } else { slider };
        let centered = |inner: usize| 2 + (width.saturating_sub(4)).saturating_sub(inner) / 2;
        let indent = " ".repeat(centered(total));
        let compact = width < slider + DIALOG_INSET;
        let button = |keys: Vec<KeyEvent>| super::hit::mark(super::hit::Target::option("effort", keys));
        let step = |to: usize| {
            if to >= self.selected { super::hit::presses(KeyCode::Right, to - self.selected) } else { super::hit::presses(KeyCode::Left, self.selected - to) }
        };
        let toggle = |first: bool| -> Vec<Span<'static>> {
            if first {
                let mark = button(super::hit::presses(KeyCode::Tab, 1));
                let spans = if self.ultracode {
                    super::effort_ultra::toggle_spans(theme, super::process_elapsed().as_millis(), self.still)
                } else {
                    vec![
                        Span::styled("Ultracode", Style::default().add_modifier(Modifier::BOLD)),
                        Span::raw("  "),
                        Span::styled("off", dim),
                    ]
                };
                spans.into_iter().map(|span| { let style = span.style.patch(mark); span.style(style) }).collect()
            } else {
                let chord = crate::keybindings::shortcut("effortSlider:toggleUltracode", "EffortSlider", "tab");
                vec![Span::styled(crate::keybindings::chord_hint(&[chord.as_str()], "toggle", false), dim)]
            }
        };
        if compact {
            let last = self.count - 1;
            let spans = vec![
                Span::styled(if self.selected == 0 { "  " } else { "\u{2039} " }, if self.selected == 0 { dim } else { dim.patch(button(step(self.selected - 1))) }),
                Span::styled(self.level().to_string(), Self::color(self.level(), theme)),
                Span::styled(if self.selected == last { "  " } else { " \u{203a}" }, if self.selected == last { dim } else { dim.patch(button(step(self.selected + 1))) }),
            ];
            let used: usize = spans.iter().map(|span| span.content.width()).sum();
            let mut row = vec![Span::raw(" ".repeat(centered(used)))];
            row.extend(spans);
            out.push(Line::from(row));
        } else {
            let gap = slider - "Faster".len() - "Smarter".len();
            out.push(Line::from(vec![Span::raw(format!("{indent}Faster{}Smarter", " ".repeat(gap)))]));
            // The track, with the marker at the chosen level's stop.
            let mut track = vec![Span::raw(indent.clone())];
            for position in 0..slider {
                if position == TRACK_STOPS[self.selected] {
                    track.push(Span::styled("\u{25b2}", Style::default().add_modifier(Modifier::BOLD)));
                } else {
                    track.push(Span::styled("\u{2500}", dim));
                }
            }
            if available && side {
                track.push(Span::raw(" ".repeat(ULTRACODE_GAP)));
                track.extend(toggle(true));
            }
            out.push(Line::from(track));
            let mut labels = vec![Span::raw(indent.clone())];
            let mut at = 0usize;
            for (index, level) in crate::model::EFFORT_LEVELS.iter().enumerate().take(self.count) {
                labels.push(Span::raw(" ".repeat(starts[index] - at)));
                let style = if index == self.selected { Self::color(level, theme) } else { dim };
                labels.push(Span::styled(level.to_string(), style.patch(button(step(index)))));
                at = starts[index] + level.len();
            }
            if available && side {
                labels.push(Span::raw(" ".repeat(slider - at + ULTRACODE_GAP)));
                labels.extend(toggle(false));
            }
            out.push(Line::from(labels));
        }
        if available {
            if self.ultracode {
                let text = format!("Ultracode: {}", effort::ULTRACODE_NOTE);
                out.push(Line::from(vec![Span::raw(indent.clone()), Span::styled(text, dim)]));
            } else {
                out.push(Line::default());
            }
        }
        if self.level() == "max" {
            for row in wrap(effort::MAX_NOTE, width.saturating_sub(4).max(1)) {
                out.push(Line::from(vec![Span::raw("  "), Span::styled(row, dim)]));
            }
        }
        if let Some(note) = effort::org_note(&self.model) {
            let lead = (width.saturating_sub(note.width()) + 1) / 2;
            out.push(Line::from(vec![Span::raw(" ".repeat(lead)), Span::styled(note, dim)]));
        }
        if available && !side {
            out.push(Line::default());
            let block = centered(ULTRACODE_WIDTH);
            for first in [true, false] {
                let mut row = vec![Span::raw(" ".repeat(block))];
                row.extend(toggle(first));
                out.push(Line::from(row));
            }
        }
        out.push(Line::default());
        out.extend(hint_rows(&self.hint(width), width, theme));
        out
    }

    fn finish(&self, app: &mut App, as_default: bool) -> String {
        let level_changed = self.selected != self.initial;
        let ultra_changed = self.ultracode != self.initial_ultracode;
        let mut pieces: Vec<String> = Vec::new();
        let model = app.model.clone();
        let stays = self.session_level.clone();
        if level_changed || !ultra_changed {
            let reply = effort::apply(self.level(), &model, as_default, &stays);
            if let Some(update) = &reply.update {
                app.apply_effort_update(update);
            }
            pieces.push(reply.message);
        }
        if ultra_changed {
            let reply = effort::apply(if self.ultracode { "ultracode on" } else { "ultracode off" }, &model, true, &stays);
            if let Some(update) = &reply.update {
                app.apply_effort_update(update);
            }
            if pieces.is_empty() || reply.update.is_none() {
                pieces.push(reply.message);
            } else {
                pieces.push(format!("Ultracode {}", if self.ultracode { "on" } else { "off" }));
            }
        }
        pieces.join(" \u{b7} ")
    }
}

pub(super) struct AutoCompact {
    model: String,
    value: u64,
    changed: bool,
    stops: u64,
    reading: String,
    env_locked: bool,
}

const STOP: u64 = 100_000;

impl AutoCompact {
    pub(super) fn new(model: &str) -> AutoCompact {
        let resolved = autocompact::resolve(model);
        let ceiling = autocompact::model_max(model).max(if resolved.source.chosen() { resolved.configured } else { 0 });
        let stops = ceiling.min(autocompact::MAX_STOP).div_ceil(STOP);
        let value = if resolved.source.chosen() {
            (stops * STOP).min(STOP.max(((resolved.configured as f64 / STOP as f64).round() as u64) * STOP))
        } else {
            0
        };
        AutoCompact {
            model: model.to_string(),
            value,
            changed: false,
            stops,
            reading: autocompact::current(model),
            env_locked: resolved.source == autocompact::Source::Env,
        }
    }

    fn label(stop: u64) -> String {
        if stop == 0 { "auto".to_string() } else { crate::localcmd::window_size(stop * STOP) }
    }

    fn index(&self) -> u64 {
        self.value / STOP
    }

    fn key(&mut self, key: KeyEvent) -> Option<bool> {
        if self.env_locked {
            return match key.code {
                KeyCode::Enter => Some(true),
                _ => None,
            };
        }
        let at = self.index();
        let next = match key.code {
            KeyCode::Left => Some(at.saturating_sub(1)),
            KeyCode::Right => Some((at + 1).min(self.stops)),
            KeyCode::Home => Some(0),
            KeyCode::End => Some(self.stops),
            KeyCode::Enter => return Some(true),
            _ => None,
        };
        if let Some(next) = next {
            if next != at {
                self.value = next * STOP;
                self.changed = true;
            }
        }
        None
    }

    fn lines(&self, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let name = crate::prompt::model_display_name(&self.model);
        let subtitle = format!("Current setting for {name}: {}", self.reading);
        let mut out = frame(width, "Auto-compact window", Some(&subtitle), theme);
        paragraph(
            &mut out,
            "Auto-compact runs as the context nears this size, or your model's maximum context window if that is smaller.",
            width,
            Style::default(),
        );
        out.push(Line::default());
        let text = "The auto setting picks a window tuned for your model and is strongly recommended for the best cost and performance. You can override it below.";
        let cap = width.saturating_sub(4).max(1);
        let mut consumed = 0usize;
        for row in wrap(text, cap) {
            let start = text[consumed..].find(&row).map_or(consumed, |at| consumed + at);
            let end = start + row.len();
            consumed = end;
            let (bold_from, bold_to) = {
                let at = text.find("strongly recommended").unwrap_or(usize::MAX);
                (at, at.saturating_add("strongly recommended".len()))
            };
            let mut spans = vec![Span::raw("  ")];
            let (lo, hi) = (start.max(bold_from.min(end)), end.min(bold_to));
            if lo < hi && bold_from < end && bold_to > start {
                spans.push(Span::raw(text[start..lo].to_string()));
                spans.push(Span::styled(text[lo..hi].to_string(), Style::default().add_modifier(Modifier::BOLD)));
                spans.push(Span::raw(text[hi..end].to_string()));
            } else {
                spans.push(Span::raw(row));
            }
            out.push(Line::from(spans));
        }
        let mut notes: Vec<String> = Vec::new();
        if !crate::compact::auto_enabled() {
            notes.push("Auto-compact is off (see /config)".into());
        }
        let current = if self.changed { self.value } else { autocompact::resolve(&self.model).configured };
        if self.value != 0 && autocompact::overrides_default(&self.model, current) {
            notes.push("Overriding auto may result in high token usage, especially when resuming long sessions.".into());
        }
        if let Some(note) = autocompact::env_note() {
            notes.push(note);
        }
        for note in &notes {
            out.push(Line::default());
            warning(&mut out, note, width, theme);
        }
        out.push(Line::default());
        if self.env_locked {
            warning(&mut out, "CLAUDE_CODE_AUTO_COMPACT_WINDOW is set and takes precedence. Unset it to change this setting here.", width, theme);
            out.push(Line::default());
            out.extend(hint_rows("enter to apply \u{b7} esc to cancel", width, theme));
            return out;
        }
        self.slider(&mut out, width, theme);
        out.push(Line::default());
        out.extend(hint_rows("\u{2190}/\u{2192} to adjust \u{b7} enter to apply \u{b7} esc to cancel", width, theme));
        out
    }

    fn slider(&self, out: &mut Vec<Line<'static>>, width: usize, theme: &Theme) {
        let dim = dim(theme);
        let accent = Style::default().fg(theme.suggestion).add_modifier(Modifier::BOLD);
        let reading = if self.value != 0 {
            format!("{} tokens", crate::localcmd::window_size(self.value))
        } else {
            "auto".to_string()
        };
        out.push(Line::from(vec![Span::raw("  Window: "), Span::styled(reading, accent)]));
        let stops: Vec<String> = (0..=self.stops).map(Self::label).collect();
        let widths: Vec<usize> = stops.iter().map(|label| label.chars().count()).collect();
        let n = stops.len() - 1;
        let first = (widths[0].saturating_sub(1)) / 2;
        let last = (widths[n].saturating_sub(1)).div_ceil(2);
        let longest = widths.iter().copied().max().unwrap_or(1);
        let stride = (longest + 2).max(1);
        let _ = width;
        let selected = self.index() as usize;
        let mut track = vec![Span::raw("  ")];
        let mut labels = vec![Span::raw("  ")];
        for (index, label) in stops.iter().enumerate() {
            let before = if index == 0 { first } else { (stride - 1) / 2 };
            let after = if index == n { last } else { (stride - 1).div_ceil(2) };
            let chosen = index == selected;
            track.push(Span::styled("\u{2500}".repeat(before), dim));
            track.push(if chosen { Span::styled("\u{25b2}", Style::default().add_modifier(Modifier::BOLD)) } else { Span::styled("\u{2500}", dim) });
            track.push(Span::styled("\u{2500}".repeat(after), dim));
            let pad = before.saturating_sub(widths[index].saturating_sub(1) / 2);
            labels.push(Span::raw(" ".repeat(pad)));
            labels.push(Span::styled(label.clone(), if chosen { accent } else { dim }));
            let item = before + 1 + after;
            labels.push(Span::raw(" ".repeat(item.saturating_sub(pad + widths[index]))));
        }
        out.push(Line::from(track));
        out.push(Line::from(labels));
    }

    fn finish(&self, app: &App) -> String {
        let name = crate::prompt::model_display_name(&self.model);
        if !self.changed {
            return format!("Auto-compact window for {name} unchanged: {}", self.reading);
        }
        autocompact::apply(&if self.value == 0 { "auto".to_string() } else { self.value.to_string() }, &app.model)
    }
}

fn bold(text: &str) -> String {
    format!("\x1b[1m{text}\x1b[22m")
}

pub(super) fn ansi_text(spans: &[Span<'_>]) -> String {
    spans
        .iter()
        .map(|span| {
            if span.style.add_modifier.contains(Modifier::BOLD) { bold(&span.content) } else { span.content.to_string() }
        })
        .collect()
}

enum Stage {
    Input,
    Trust { path: PathBuf, sel: usize },
    Choose { path: PathBuf, sel: usize },
}

pub(super) struct AddDir {
    text: String,
    cursor: usize,
    error: Option<Vec<(String, bool)>>,
    suggestions: Vec<(String, PathBuf)>,
    pick: usize,
    cwd: PathBuf,
    stage: Stage,
    typed: Option<String>,
    cut_off: std::cell::Cell<bool>,
}

const CHOICES: [&str; 3] = ["Yes, for this session", "Yes, and remember this directory", "No"];

impl AddDir {
    pub(super) fn new(cwd: &Path) -> AddDir {
        AddDir {
            text: String::new(),
            cursor: 0,
            error: None,
            suggestions: Vec::new(),
            pick: 0,
            cwd: cwd.to_path_buf(),
            stage: Stage::Input,
            typed: None,
            cut_off: std::cell::Cell::new(false),
        }
    }

    pub(super) fn for_path(cwd: &Path, typed: &str, path: PathBuf) -> AddDir {
        let mut dialog = AddDir::new(cwd);
        dialog.typed = Some(typed.to_string());
        dialog.stage = if crate::config::project_trusted(&path) { Stage::Choose { path, sel: 0 } } else { Stage::Trust { path, sel: 0 } };
        dialog
    }

    fn suggest(&mut self) {
        self.pick = 0;
        self.suggestions.clear();
        if self.text.is_empty() {
            return;
        }
        let home = crate::platform::home_string();
        let expanded = if self.text == "~" {
            format!("{home}/")
        } else if let Some(rest) = self.text.strip_prefix("~/") {
            format!("{home}/{rest}")
        } else {
            self.text.clone()
        };
        let (dir, prefix) = match expanded.rfind('/') {
            Some(at) => (expanded[..=at].to_string(), expanded[at + 1..].to_string()),
            None => (String::new(), expanded.clone()),
        };
        let dir = self.cwd.join(&dir);
        let prefix = prefix.to_lowercase();
        let Ok(entries) = std::fs::read_dir(&dir) else { return };
        self.suggestions = entries
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
            .filter(|name| !name.starts_with('.') && name.to_lowercase().starts_with(&prefix))
            .take(10)
            .map(|name| {
                let path = dir.join(&name);
                (name, path)
            })
            .collect();
    }

    fn lines(&self, width: usize, height: usize, fullscreen: bool, theme: &Theme) -> Vec<Line<'static>> {
        let dim = dim(theme);
        let accent = Style::default().fg(theme.suggestion);
        match &self.stage {
            Stage::Trust { path, sel } => {
                return super::cd_trust::fit_trust(height, fullscreen, &self.cut_off, theme, |short, hint| {
                    trust_lines(path, *sel, width, short, hint, theme)
                })
            }
            Stage::Choose { path, sel } => {
                let mut out = vec![
                    Line::from(Span::styled("\u{2500}".repeat(width), accent)),
                    Line::from(vec![Span::raw("  "), Span::styled("Add directory to workspace", accent.add_modifier(Modifier::BOLD))]),
                    Line::default(),
                    Line::from(vec![Span::raw("  "), Span::styled(path.display().to_string(), accent)]),
                    Line::default(),
                ];
                paragraph(&mut out, "Claude Code will be able to read files in this directory and make edits when auto-accept edits is on.", width, dim);
                out.push(Line::default());
                for (index, label) in CHOICES.iter().enumerate() {
                    let focused = index == *sel;
                    out.push(Line::from(vec![
                        Span::raw("  "),
                        Span::styled(if focused { "\u{276f} " } else { "  " }.to_string(), accent),
                        Span::styled(format!("{}. ", index + 1), dim),
                        Span::styled(label.to_string(), if focused { accent } else { Style::default() }),
                    ]));
                }
                out.push(Line::default());
                out.extend(hint_rows("enter to confirm \u{b7} esc to cancel", width, theme));
                return out;
            }
            Stage::Input => {}
        }
        let mut out = frame(width, "Add directory to workspace", None, theme);
        paragraph(
            &mut out,
            "Claude Code will be able to read files in this directory and make edits when auto-accept edits is on.",
            width,
            dim,
        );
        out.push(Line::default());
        out.push(Line::from("  Directory path"));
        out.push(Line::from(input_spans("> ", &self.text, self.cursor, "../other-project", theme)));
        if let Some(error) = &self.error {
            let style = Style::default().fg(theme.error);
            let plain: String = error.iter().map(|(text, _)| text.as_str()).collect();
            let mut offset = 0usize;
            for (index, row) in wrap(&plain, width.saturating_sub(4).max(1)).into_iter().enumerate() {
                let mut spans = vec![Span::styled(if index == 0 { "  \u{2718} " } else { "    " }.to_string(), style)];
                let (start, end) = (plain[offset..].find(&row).map_or(offset, |at| offset + at), 0);
                let _ = end;
                let end = start + row.len();
                offset = end;
                let mut at = 0usize;
                for (text, strong) in error {
                    let (from, to) = (at.max(start), (at + text.len()).min(end));
                    if from < to {
                        let piece = plain[from..to].to_string();
                        spans.push(Span::styled(piece, if *strong { style.add_modifier(Modifier::BOLD) } else { style }));
                    }
                    at += text.len();
                }
                out.push(Line::from(spans));
            }
        }
        if !self.suggestions.is_empty() {
            let name_width = self.suggestions.iter().map(|(name, _)| name.width() + 1).max().unwrap_or(0) + 3;
            for (index, (name, _)) in self.suggestions.iter().enumerate() {
                let focused = index == self.pick;
                let style = if focused { accent } else { dim };
                out.push(Line::from(vec![
                    Span::raw("  "),
                    Span::styled(if focused { "\u{276f} " } else { "  " }.to_string(), style),
                    Span::styled(format!("{:<name_width$}directory", format!("{name}/")), style),
                ]));
            }
        }
        out.push(Line::default());
        let hint = if self.suggestions.is_empty() {
            "enter to add \u{b7} esc to cancel"
        } else {
            "\u{2191}/\u{2193} to navigate \u{b7} tab to complete \u{b7} enter to add \u{b7} esc to cancel"
        };
        out.extend(hint_rows(hint, width, theme));
        out
    }

    fn declined(&self, path: &Path) -> String {
        match (&self.typed, &self.stage) {
            (Some(typed), Stage::Trust { .. }) => format!("Did not add {} as a working directory.", bold(typed)),
            (Some(_), _) => format!("Did not add {} as a working directory.", bold(&path.display().to_string())),
            (None, _) => "Did not add a working directory.".to_string(),
        }
    }

    fn close(text: String) -> Step {
        Step::Close { result: Some(text), drop_echo: false }
    }

    fn key(&mut self, key: KeyEvent, app: &mut App) -> Step {
        match &mut self.stage {
            Stage::Trust { path, sel } => {
                let path = path.clone();
                let accept = match key.code {
                    KeyCode::Esc | KeyCode::Char('1') => Some(false),
                    KeyCode::Char('2') | KeyCode::Enter if self.cut_off.get() && (key.code != KeyCode::Enter || *sel == 1) => None,
                    KeyCode::Char('2') => Some(true),
                    KeyCode::Enter => Some(*sel == 1),
                    KeyCode::Up | KeyCode::Down | KeyCode::Tab | KeyCode::BackTab => {
                        *sel = 1 - *sel;
                        None
                    }
                    _ => None,
                };
                return match accept {
                    None => Step::Stay,
                    Some(false) => Self::close(self.declined(&path)),
                    Some(true) if self.typed.is_some() => {
                        self.stage = Stage::Choose { path, sel: 0 };
                        Step::Stay
                    }
                    Some(true) => Self::close(app.add_validated_dir(path.display().to_string(), false)),
                };
            }
            Stage::Choose { path, sel } => {
                let path = path.clone();
                let choice = match key.code {
                    KeyCode::Esc => Some(2),
                    KeyCode::Char(ch @ '1'..='3') => Some(ch as usize - '1' as usize),
                    KeyCode::Enter => Some(*sel),
                    KeyCode::Up | KeyCode::BackTab => {
                        *sel = (*sel + 2) % 3;
                        None
                    }
                    KeyCode::Down | KeyCode::Tab => {
                        *sel = (*sel + 1) % 3;
                        None
                    }
                    _ => None,
                };
                return match choice {
                    None => Step::Stay,
                    Some(0) => Self::close(app.add_validated_dir(path.display().to_string(), false)),
                    Some(1) => Self::close(app.add_validated_dir(path.display().to_string(), true)),
                    Some(_) => Self::close(self.declined(&path)),
                };
            }
            Stage::Input => {}
        }
        match key.code {
            KeyCode::Esc => Self::close("Did not add a working directory.".into()),
            KeyCode::Enter => {
                if self.text.trim().is_empty() {
                    self.error = Some(vec![("Give a directory path.".to_string(), false)]);
                    return Step::Stay;
                }
                let dirs: Vec<String> = {
                    let policy = app.rt.policy.lock().unwrap_or_else(|error| error.into_inner());
                    policy.additional_dirs.iter().map(|dir| dir.display().to_string()).collect()
                };
                match super::permissions_panel::PermissionsPanel::validate_dir(&self.cwd, &dirs, self.text.trim()) {
                    Err(spans) => {
                        self.error = Some(
                            spans.iter().map(|span| (span.content.to_string(), span.style.add_modifier.contains(Modifier::BOLD))).collect(),
                        );
                        Step::Stay
                    }
                    Ok(path) => {
                        let path = PathBuf::from(path);
                        if crate::config::project_trusted(&path) {
                            Self::close(app.add_validated_dir(path.display().to_string(), false))
                        } else {
                            self.stage = Stage::Trust { path, sel: 0 };
                            Step::Stay
                        }
                    }
                }
            }
            KeyCode::Up if !self.suggestions.is_empty() => {
                self.pick = (self.pick + self.suggestions.len() - 1) % self.suggestions.len();
                Step::Stay
            }
            KeyCode::Down if !self.suggestions.is_empty() => {
                self.pick = (self.pick + 1) % self.suggestions.len();
                Step::Stay
            }
            KeyCode::Tab if !self.suggestions.is_empty() => {
                self.text = format!("{}/", self.suggestions[self.pick].1.display());
                self.cursor = self.text.len();
                self.error = None;
                self.suggest();
                Step::Stay
            }
            _ => {
                let before = self.text.clone();
                panel::edit_text(&mut self.text, &mut self.cursor, key);
                if before != self.text {
                    self.error = None;
                    self.suggest();
                }
                Step::Stay
            }
        }
    }
}

fn input_spans(marker: &str, text: &str, cursor: usize, placeholder: &str, theme: &Theme) -> Vec<Span<'static>> {
    let mut spans = vec![Span::raw("  "), Span::styled(marker.to_string(), dim(theme))];
    let cursor_style = Style::default().add_modifier(Modifier::REVERSED);
    if text.is_empty() {
        let mut chars = placeholder.chars();
        if let Some(first) = chars.next() {
            spans.push(Span::styled(first.to_string(), cursor_style));
        }
        spans.push(Span::styled(chars.collect::<String>(), Style::default().add_modifier(Modifier::DIM)));
        return spans;
    }
    let cursor = cursor.min(text.len());
    spans.push(Span::raw(text[..cursor].to_string()));
    match text[cursor..].chars().next() {
        Some(under) => {
            spans.push(Span::styled(under.to_string(), cursor_style));
            spans.push(Span::raw(text[cursor + under.len_utf8()..].to_string()));
        }
        None => spans.push(Span::styled(" ".to_string(), cursor_style)),
    }
    spans
}

fn trust_lines(path: &Path, sel: usize, width: usize, short: bool, hint: Option<&str>, theme: &Theme) -> Vec<Line<'static>> {
    let warn = Style::default().fg(theme.warning);
    let accent = Style::default().fg(theme.suggestion);
    let gap = |out: &mut Vec<Line<'static>>| {
        if !short {
            out.push(Line::default());
        }
    };
    let mut out = vec![
        Line::from(Span::styled("\u{2500}".repeat(width), warn)),
        Line::from(Span::styled(" Adding a new directory:", warn.add_modifier(Modifier::BOLD))),
    ];
    gap(&mut out);
    out.push(Line::from(Span::styled(
        format!(" {}", crate::platform::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()).display()),
        Style::default().add_modifier(Modifier::BOLD),
    )));
    gap(&mut out);
    let cap = width.saturating_sub(2).max(1);
    let mut body = String::from("Claude Code'll be able to read, edit, and execute files here. Its skills, commands, and agents load and can run commands, and so can the git settings of its repository. Your answer holds for this session.");
    if !short {
        body.push_str(" Starting Claude Code in this directory and trusting it there lasts, and covers its whole repository or everything below it.");
    }
    for paragraph in ["This session hasn't worked here before. Is this a directory you created or one you trust?", body.as_str()] {
        for row in wrap(paragraph, cap) {
            out.push(Line::from(format!(" {row}")));
        }
    }
    gap(&mut out);
    out.push(Line::from(Span::styled(" Security guide", dim(theme))));
    gap(&mut out);
    for (index, label) in ["No, leave it out", "Yes, add it"].iter().enumerate() {
        if index == sel {
            out.push(Line::from(Span::styled(format!(" \u{276f} {label}"), accent)));
        } else {
            out.push(Line::from(format!("   {label}")));
        }
    }
    gap(&mut out);
    out.push(match hint {
        Some(hint) => Line::from(format!(" {hint}")),
        None => Line::from(Span::styled(" enter to confirm \u{b7} esc to cancel", dim(theme))),
    });
    out
}

pub(super) struct Provider {
    setup: Box<ProviderSetup>,
    done: Option<String>,
}

impl Provider {
    fn lines(&self, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        if let Some(message) = &self.done {
            let mut out = Vec::new();
            for row in wrap(message, width.saturating_sub(4).max(1)) {
                out.push(Line::from(vec![Span::raw("  "), Span::styled(row, Style::default().fg(theme.success))]));
            }
            out.push(Line::default());
            let style = dim(theme);
            out.push(Line::from(vec![
                Span::raw("  "),
                Span::styled("Press ", style),
                Span::styled("Enter", style.add_modifier(Modifier::BOLD)),
                Span::styled(" to restart Claude Code.", style),
            ]));
            return out;
        }
        // The wizard draws its own section rule and a spaced heading; the
        // standalone command is the dialog frame: one rule, a bold title, a
        // dim subtitle, then the step.
        let mut rows = self.setup.lines(width.min(u16::MAX as usize) as u16).into_iter().peekable();
        let is_rule = |line: &Line<'static>| {
            let text: String = line.spans.iter().map(|span| span.content.as_ref()).collect();
            !text.is_empty() && text.chars().all(|ch| ch == '\u{2500}')
        };
        let blank = |line: &Line<'static>| line.spans.iter().all(|span| span.content.trim().is_empty());
        while rows.peek().is_some_and(|line| blank(line)) {
            rows.next();
        }
        let mut out = vec![Line::from("\u{2500}".repeat(width))];
        while rows.peek().is_some_and(|line| is_rule(line) || blank(line)) {
            rows.next();
        }
        if let Some(title) = rows.next() {
            let text: String = title.spans.iter().map(|span| span.content.as_ref()).collect();
            out.push(Line::from(Span::styled(text, Style::default().add_modifier(Modifier::BOLD))));
        }
        if let Some(subtitle) = rows.next() {
            let text: String = subtitle.spans.iter().map(|span| span.content.as_ref()).collect();
            out.push(Line::from(Span::styled(text, dim(theme))));
        }
        out.extend(rows);
        let mut squeezed: Vec<Line<'static>> = Vec::new();
        for line in out {
            let empty = line.spans.iter().all(|span| span.content.trim().is_empty());
            if empty && squeezed.last().is_some_and(|last| last.spans.iter().all(|span| span.content.trim().is_empty())) {
                continue;
            }
            squeezed.push(line);
        }
        squeezed
    }
}

impl DesktopOpening {
    fn lines(&self, width: usize) -> Vec<Line<'static>> {
        let glyph = if self.reduced_motion { "\u{25cf}" } else { "\u{2736}" };
        let mut out = vec![
            Line::from("\u{2500}".repeat(width)),
            Line::from(vec![Span::raw("  "), Span::styled("Claude Desktop", Style::default().add_modifier(Modifier::BOLD))]),
            Line::default(),
            Line::from(vec![
                Span::raw("  "),
                Span::styled(glyph, Style::default().fg(ratatui::style::Color::Indexed(231))),
                Span::raw(" Opening in Claude Desktop\u{2026}"),
            ]),
        ];
        if self.done.is_some() {
            out.push(Line::default());
            out.push(Line::from("Opening this session in Claude Desktop"));
        }
        out
    }
}

impl DesktopDownload {
    fn lines(&self, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let accent = Style::default().fg(theme.suggestion);
        let mut out = vec![
            Line::from(Span::styled("\u{2500}".repeat(width), accent)),
            Line::from(vec![Span::raw("  "), Span::styled("Download Claude Desktop?", accent.add_modifier(Modifier::BOLD))]),
            Line::default(),
        ];
        for row in wrap(&self.message, width.saturating_sub(4).max(1)) {
            out.push(Line::from(vec![Span::raw("  "), Span::raw(row)]));
        }
        out.push(Line::default());
        for (label, focused) in [("Yes, download", self.yes), ("Not now", !self.yes)] {
            out.push(Line::from(vec![
                Span::raw("  "),
                if focused { Span::styled("\u{276f}", accent) } else { Span::raw(" ") },
                Span::raw(" "),
                Span::styled(label.to_string(), if focused { accent } else { Style::default() }),
            ]));
        }
        out.push(Line::default());
        out.push(super::misc_panels::guide("enter to confirm \u{b7} esc to cancel", super::dialog_guide::Escape::Cancel, theme));
        out
    }
}

impl App {
    pub(super) fn apply_effort_update(&mut self, update: &effort::Update) {
        match update {
            effort::Update::Level(level) => self.effort = Some(level.clone()),
            effort::Update::Auto => self.effort = Some("auto".into()),
            effort::Update::Ultracode(on) => effort::set_ultracode(*on),
        }
        if let Some(level) = effort::running_level(&self.model, update) {
            *self.rt.effort.lock().unwrap() = level;
        }
    }

    fn running_effort(&self) -> String {
        let level = self.rt.effort.lock().map(|level| level.clone()).unwrap_or_default();
        if level.is_empty() { crate::model::default_effort(&self.model) } else { level }
    }

    fn run_effort_arg(&mut self, arg: &str) -> String {
        let stays = self.running_effort();
        let reply = effort::apply(arg, &self.model, true, &stays);
        if let Some(update) = &reply.update {
            self.apply_effort_update(update);
        }
        reply.message
    }

    pub(super) fn effort_command(&mut self, args: &str) {
        let arg = args.trim();
        let model = self.model.clone();
        let text = if matches!(arg, "help" | "-h" | "--help") {
            Some(effort::usage(&model))
        } else if let Some(note) = effort::fixed_note(&model) {
            Some(note)
        } else if arg == "current" || arg == "status" {
            let explicit = self.effort.as_deref().filter(|level| crate::model::EFFORT_LEVELS.contains(level)).map(str::to_string);
            self.notifications.remove("effort-level", std::time::Instant::now());
            Some(effort::current(&model, explicit.as_deref()))
        } else if !arg.is_empty() {
            let stays = self.running_effort();
            let preview = effort::apply(arg, &model, true, &stays);
            let gated = match &preview.update {
                Some(effort::Update::Level(level)) => {
                    crate::model_switch::effort_miss_ahead(&self.rt, level, &stays, &model).then(|| level.clone())
                }
                _ => None,
            };
            if let Some(target) = gated {
                let kept = self.effort.clone().unwrap_or_else(|| "auto".into());
                self.notifications.remove("effort-level", std::time::Instant::now());
                self.misc_panel = Some(MiscPanel::Cmd(CmdPanel::EffortConfirm(EffortConfirm {
                    target,
                    kept,
                    yes: true,
                    resume: EffortResume::Arg(arg.to_string()),
                })));
                self.repin();
                return;
            }
            Some(self.run_effort_arg(arg))
        } else {
            None
        };
        match text {
            Some(text) => {
                self.record_command_result("effort", args, &text);
                self.carry_command_result("effort", args, &text);
                self.items.push(UiItem::DialogResult(text));
            }
            None => {
                let explicit = self.effort.clone().filter(|level| crate::model::EFFORT_LEVELS.contains(&level.as_str()));
                let session = self.running_effort();
                self.notifications.remove("effort-level", std::time::Instant::now());
                let still = super::effort_ultra::still(&self.cwd);
                self.misc_panel = Some(MiscPanel::Cmd(CmdPanel::Effort(Effort::new(&model, &session, explicit.as_deref(), still))));
            }
        }
        self.repin();
    }

    pub(super) fn autocompact_command(&mut self, args: &str) {
        if args.trim().is_empty() {
            self.notifications.remove("effort-level", std::time::Instant::now());
            self.misc_panel = Some(MiscPanel::Cmd(CmdPanel::AutoCompact(AutoCompact::new(&self.model))));
        } else {
            let text = autocompact::apply(args, &self.model);
            self.record_command_result("autocompact", args, &text);
            self.items.push(UiItem::DialogResult(text));
        }
        self.repin();
    }

    pub(super) fn open_add_dir_for(&mut self, typed: &str, path: PathBuf) {
        self.misc_panel = Some(MiscPanel::Cmd(CmdPanel::AddDir(AddDir::for_path(&self.cwd, typed, path))));
        self.repin();
    }

    pub(super) fn open_add_dir(&mut self) {
        self.misc_panel = Some(MiscPanel::Cmd(CmdPanel::AddDir(AddDir::new(&self.cwd))));
        self.repin();
    }

    pub(super) fn open_provider_setup(&mut self, vertex: bool) {
        let setup = Box::new(ProviderSetup::new(vertex, &self.session_id));
        self.notifications.remove("effort-level", std::time::Instant::now());
        self.misc_panel = Some(MiscPanel::Cmd(CmdPanel::Provider(Provider { setup, done: None })));
        self.repin();
    }

    pub(super) fn open_desktop_opening(&mut self) {
        self.notifications.remove("effort-level", std::time::Instant::now());
        self.misc_panel = Some(MiscPanel::Cmd(CmdPanel::DesktopOpening(DesktopOpening {
            started: std::time::Instant::now(),
            done: None,
            reduced_motion: super::misc_panels::purchase::reduced_motion(&self.cwd),
        })));
        self.repin();
    }

    pub(super) fn open_desktop_download(&mut self, message: String) {
        self.notifications.remove("effort-level", std::time::Instant::now());
        self.misc_panel = Some(MiscPanel::Cmd(CmdPanel::DesktopDownload(DesktopDownload { message, yes: false })));
        self.repin();
    }

    pub(super) fn changelog_command(&mut self) {
        let dialog = super::changelog::Changelog::open(self.update_summary.previous.as_deref());
        self.misc_panel = Some(MiscPanel::Cmd(CmdPanel::Changelog(dialog)));
        self.repin();
    }

    pub(super) fn record_command_result(&mut self, command: &str, args: &str, text: &str) {
        if let Ok(mut guard) = self.rt.session.lock() {
            if let Some(session) = guard.as_mut() {
                let _ = session.record_interactive_local(command, args, text);
            }
        }
    }

    pub(super) fn carry_command_result(&mut self, command: &str, args: &str, text: &str) {
        self.context_pending.push_meta(ContentBlock::text(super::LOCAL_COMMAND_CAVEAT.to_string()));
        self.carry_command_rows(command, args, text);
    }

    pub(super) fn carry_command_rows(&mut self, command: &str, args: &str, text: &str) {
        let command_row = ContentBlock::text(format!(
            "<command-name>/{command}</command-name>\n            <command-message>{command}</command-message>\n            <command-args>{args}</command-args>\n"
        ));
        let output = ContentBlock::text(format!("<local-command-stdout>{text}</local-command-stdout>\n"));
        if command == "cd" {
            self.context_pending.push_meta(command_row);
            self.context_pending.push_meta(output);
        } else {
            self.context_pending.push(command_row);
            self.context_pending.push(output);
        }
    }

    pub(super) fn cmd_panel_lines(&self, panel: &CmdPanel, width: usize, height: usize) -> Vec<Line<'static>> {
        let theme = &self.theme;
        match panel {
            CmdPanel::Effort(dialog) => dialog.lines(width, theme),
            CmdPanel::AutoCompact(dialog) => dialog.lines(width, theme),
            CmdPanel::AddDir(dialog) => dialog.lines(width, height, self.fullscreen, theme),
            CmdPanel::CdTrust(dialog) => dialog.lines(width, height, self.fullscreen, theme),
            CmdPanel::CdMcp(dialog) => dialog.lines(width, theme),
            CmdPanel::Provider(dialog) => dialog.lines(width, theme),
            CmdPanel::Changelog(dialog) => dialog.lines(width, height, theme),
            CmdPanel::EffortConfirm(dialog) => super::model_switch_ui::effort_confirm_lines(&dialog.target, dialog.yes, width, theme),
            CmdPanel::DesktopDownload(dialog) => dialog.lines(width, theme),
            CmdPanel::DesktopOpening(dialog) => dialog.lines(width),
        }
    }

    pub(super) fn cmd_panel_open(&self) -> bool {
        matches!(self.misc_panel, Some(MiscPanel::Cmd(_)))
    }

    pub(super) fn cmd_panel_paste(&mut self, text: &str) {
        match self.misc_panel.as_mut() {
            Some(MiscPanel::Cmd(CmdPanel::AddDir(dialog))) if matches!(dialog.stage, Stage::Input) => {
                let line = text.lines().next().unwrap_or_default();
                dialog.text.insert_str(dialog.cursor, line);
                dialog.cursor += line.len();
                dialog.error = None;
                dialog.suggest();
            }
            Some(MiscPanel::Cmd(CmdPanel::Changelog(dialog))) => dialog.paste(text),
            Some(MiscPanel::Cmd(CmdPanel::Provider(dialog))) => dialog.setup.paste(text),
            _ => {}
        }
        self.repin();
    }

    pub(super) fn service_cmd_panel(&mut self) {
        if let Some(MiscPanel::Cmd(CmdPanel::DesktopOpening(dialog))) = self.misc_panel.as_mut() {
            match dialog.done {
                None if dialog.started.elapsed() >= Duration::from_millis(500) => {
                    dialog.done = Some(std::time::Instant::now());
                    self.repin();
                }
                Some(at) if at.elapsed() >= Duration::from_millis(100) => self.quit_from_prompt(),
                _ => {}
            }
        }
        if let Some(MiscPanel::Cmd(CmdPanel::Provider(dialog))) = self.misc_panel.as_mut() {
            dialog.setup.poll();
            if dialog.done.is_none() {
                if let Some(SetupOutcome::Done(message)) = dialog.setup.outcome() {
                    dialog.done = Some(message);
                }
            }
        }
    }

    pub(super) async fn cmd_panel_key(&mut self, key: KeyEvent) {
        let Some(MiscPanel::Cmd(mut panel)) = self.misc_panel.take() else { return };
        let step = match &mut panel {
            CmdPanel::Effort(dialog) => {
                if key.code == KeyCode::Esc {
                    Step::Close { result: Some("Cancelled".into()), drop_echo: false }
                } else {
                    match dialog.key(key) {
                        None => Step::Stay,
                        Some(as_default) => {
                            let level = dialog.level();
                            let current = self.running_effort();
                            let level_changed = dialog.selected != dialog.initial;
                            if level_changed && crate::model_switch::effort_miss_ahead(&self.rt, level, &current, &self.model) {
                                let kept = self.effort.clone().unwrap_or_else(|| "auto".into());
                                let CmdPanel::Effort(slider) = std::mem::replace(&mut panel, CmdPanel::DesktopDownload(DesktopDownload { message: String::new(), yes: false })) else { unreachable!() };
                                panel = CmdPanel::EffortConfirm(EffortConfirm {
                                    target: level.to_string(),
                                    kept,
                                    yes: true,
                                    resume: EffortResume::Slider(Box::new(slider), as_default),
                                });
                                Step::Stay
                            } else {
                                let text = dialog.finish(self, as_default);
                                Step::Close { result: Some(text), drop_echo: false }
                            }
                        }
                    }
                }
            }
            CmdPanel::AutoCompact(dialog) => {
                if key.code == KeyCode::Esc {
                    let name = crate::prompt::model_display_name(&dialog.model);
                    Step::Close { result: Some(format!("Auto-compact window for {name} unchanged: {}", dialog.reading)), drop_echo: false }
                } else {
                    match dialog.key(key) {
                        None => Step::Stay,
                        Some(_) => Step::Close { result: Some(dialog.finish(self)), drop_echo: false },
                    }
                }
            }
            CmdPanel::AddDir(dialog) => dialog.key(key, self),
            CmdPanel::CdTrust(dialog) => match dialog.key(key) {
                super::cd_trust::Answer::Stay => Step::Stay,
                answer => {
                    let accept = matches!(answer, super::cd_trust::Answer::Accept);
                    let target = dialog.target.clone();
                    let typed = dialog.typed.clone();
                    let after = match dialog.backstop.take() {
                        Some(moved) => Some(self.cd_backstop_answer(moved, accept)),
                        None if accept => Some(self.cd_accept(&typed, &target)),
                        None => None,
                    };
                    match after {
                        Some(super::cd_command::Next::Panel(next)) => {
                            panel = next;
                            Step::Stay
                        }
                        Some(super::cd_command::Next::Done) => Step::Close { result: None, drop_echo: false },
                        None => Step::Close { result: Some(self.cd_stay()), drop_echo: false },
                    }
                }
            },
            CmdPanel::CdMcp(dialog) => match dialog.key(key) {
                super::cd_mcp::Answer::Stay => Step::Stay,
                super::cd_mcp::Answer::Done(choice) => {
                    if let Some(moved) = dialog.moved.take() {
                        self.cd_complete(moved, Some(choice));
                    }
                    Step::Close { result: None, drop_echo: false }
                }
            },
            CmdPanel::DesktopOpening(_) => Step::Stay,
            CmdPanel::DesktopDownload(dialog) => {
                let choice = match key.code {
                    KeyCode::Up | KeyCode::Down | KeyCode::Tab | KeyCode::BackTab => {
                        dialog.yes = !dialog.yes;
                        None
                    }
                    KeyCode::Esc => Some(false),
                    KeyCode::Enter => Some(dialog.yes),
                    _ => None,
                };
                match choice {
                    None => Step::Stay,
                    Some(true) => {
                        let _ = super::misc_panels::links::open_url(crate::desktop_launch::DOWNLOAD_URL);
                        Step::Close {
                            result: Some(format!(
                                "Starting download. Re-run /desktop once you\u{2019}ve installed the app. Learn more at {}",
                                crate::desktop_launch::LEARN_MORE
                            )),
                            drop_echo: false,
                        }
                    }
                    Some(false) => Step::Close {
                        result: Some(format!("Didn't open Claude Desktop. Learn more at {}", crate::desktop_launch::LEARN_MORE)),
                        drop_echo: false,
                    },
                }
            }
            CmdPanel::EffortConfirm(dialog) => {
                let choice = match key.code {
                    KeyCode::Up | KeyCode::Down | KeyCode::Tab | KeyCode::BackTab => {
                        dialog.yes = !dialog.yes;
                        None
                    }
                    KeyCode::Char('1') => Some(true),
                    KeyCode::Char('2') | KeyCode::Esc => Some(false),
                    KeyCode::Enter => Some(dialog.yes),
                    _ => None,
                };
                match choice {
                    None => Step::Stay,
                    Some(false) => Step::Close { result: Some(format!("Kept effort level as {}", dialog.kept)), drop_echo: false },
                    Some(true) => {
                        crate::model_switch::ack_cache_miss(&self.rt);
                        let text = match &mut dialog.resume {
                            EffortResume::Arg(arg) => {
                                let arg = std::mem::take(arg);
                                self.run_effort_arg(&arg)
                            }
                            EffortResume::Slider(slider, as_default) => slider.finish(self, *as_default),
                        };
                        Step::Close { result: Some(text), drop_echo: false }
                    }
                }
            }
            CmdPanel::Provider(dialog) => {
                if dialog.done.is_some() {
                    match key.code {
                        KeyCode::Enter => Step::Relaunch,
                        KeyCode::Esc => Step::Close { result: None, drop_echo: false },
                        _ => Step::Stay,
                    }
                } else {
                    dialog.setup.key(key).await;
                    dialog.setup.poll();
                    match dialog.setup.outcome() {
                        Some(SetupOutcome::Back) => Step::Close { result: None, drop_echo: false },
                        Some(SetupOutcome::Done(message)) => {
                            dialog.done = Some(message);
                            Step::Stay
                        }
                        None => Step::Stay,
                    }
                }
            }
            CmdPanel::Changelog(dialog) => {
                if dialog.close_on_key(key) { Step::Close { result: None, drop_echo: false } } else { Step::Stay }
            }
        };
        match step {
            Step::Stay => self.misc_panel = Some(MiscPanel::Cmd(panel)),
            Step::Close { result, drop_echo } => {
                // The prompt that comes back shows the effort hint again.
                self.hint_at = std::time::Instant::now();
                if drop_echo && matches!(self.items.last(), Some(UiItem::User(text)) if text.starts_with('/')) {
                    self.items.pop();
                }
                if let Some(text) = result {
                    let (command, args) = match &panel {
                        CmdPanel::Effort(_) | CmdPanel::EffortConfirm(_) => ("effort", ""),
                        CmdPanel::AutoCompact(_) => ("autocompact", ""),
                        CmdPanel::DesktopDownload(_) => ("desktop", ""),
                        CmdPanel::AddDir(_) => ("add-dir", ""),
                        CmdPanel::CdTrust(_) => ("cd", ""),
                        _ => ("", ""),
                    };
                    if !command.is_empty() {
                        self.record_command_result(command, args, &text);
                        if command == "effort" {
                            self.carry_command_result(command, args, &text);
                        }
                    }
                    if matches!(panel, CmdPanel::AddDir(_) | CmdPanel::CdTrust(_)) {
                        self.items.push(UiItem::StyledResult(text, true));
                    } else if matches!(panel, CmdPanel::Effort(_) | CmdPanel::EffortConfirm(_) | CmdPanel::AutoCompact(_) | CmdPanel::DesktopDownload(_)) {
                        self.items.push(UiItem::DialogResult(text));
                    } else {
                        self.items.push(UiItem::CommandResult(text));
                    }
                }
            }
            Step::Relaunch => {
                crate::config::mark_onboarding_complete();
                self.relaunch_requested = true;
                self.quit_from_prompt();
            }
        }
        self.repin();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn the_effort_slider_answers_its_bound_actions() {
        let mut slider = Effort::new("claude-opus-4-5", "medium", None, true);
        let start = slider.selected;
        assert_eq!(slider.key(press(KeyCode::Right)), None);
        assert_eq!(slider.selected, (start + 1).min(slider.count - 1));
        assert_eq!(slider.key(press(KeyCode::Left)), None);
        assert_eq!(slider.selected, start);
        assert_eq!(slider.hint(120), "\u{2190}/\u{2192} to adjust \u{b7} s to use this session only \u{b7} enter to save \u{b7} esc to cancel");
        assert_eq!(slider.key(press(KeyCode::Char('s'))), Some(false));
        assert_eq!(slider.key(press(KeyCode::Char('x'))), None);
        assert_eq!(slider.key(press(KeyCode::Enter)), Some(true));
    }

    #[test]
    fn the_effort_slider_gives_way_to_one_line_only_below_its_width_and_inset() {
        use ratatui::widgets::{Paragraph, Widget};
        let theme = Theme::for_name("dark");
        let slider = |count: usize| Effort {
            model: "test-model".into(),
            selected: 1,
            initial: 1,
            ultracode: false,
            initial_ultracode: false,
            session_level: "medium".into(),
            count,
            still: true,
        };
        let screen = |effort: &Effort, width: u16| -> Vec<String> {
            let lines = effort.lines(width as usize, &theme);
            let area = ratatui::layout::Rect::new(0, 0, width, lines.len() as u16);
            let mut buffer = ratatui::buffer::Buffer::empty(area);
            Paragraph::new(lines).render(area, &mut buffer);
            (0..area.height)
                .map(|y| (0..area.width).map(|x| buffer[(x, y)].symbol()).collect::<String>().trim_end().to_string())
                .collect()
        };
        let full = slider(5);
        assert!(screen(&full, 46).iter().any(|row| row.trim() == format!("Faster{}Smarter", " ".repeat(29))));
        let narrow = screen(&full, 45);
        assert!(!narrow.iter().any(|row| row.contains("Faster")), "{narrow:#?}");
        assert!(narrow.iter().any(|row| row.trim() == "\u{2039} medium \u{203a}"), "{narrow:#?}");
        let capped = screen(&slider(3), 40);
        assert!(capped.iter().any(|row| row.trim() == format!("Faster{}Smarter", " ".repeat(10))), "{capped:#?}");
        assert!(capped.iter().any(|row| row.trim() == "low     medium     high"), "{capped:#?}");
    }

    #[test]
    fn a_short_add_dir_trust_question_drops_the_startup_sentence() {
        let cwd = std::env::temp_dir();
        let mut dialog = AddDir::new(&cwd);
        dialog.typed = Some("x".to_string());
        dialog.stage = Stage::Trust { path: cwd.join("b1rows24-untrusted-folder"), sel: 0 };
        let theme = Theme::default();
        let rows = |height: usize| -> String {
            dialog.lines(80, height, false, &theme).iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>()).collect::<Vec<_>>().join("\n")
        };
        let words = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(words(&rows(60)).contains("Starting Claude Code in this directory"));
        let short = rows(20);
        assert!(!words(&short).contains("Starting Claude Code"));
        assert!(!short.contains("\n\n"), "no gaps between the blocks");
    }
}
