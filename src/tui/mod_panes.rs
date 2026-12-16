use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::json;
use unicode_width::UnicodeWidthStr;

use crate::keybindings as kb;
use crate::mods::ui::{self, KeyVerdict, PaneView};

use super::mod_render::{self, Context, FieldKey, Fields, Focusable, Tag};
use super::App;

#[derive(Default)]
struct Drawn {
    dock_scroll: super::option_list::Scroll,
    focusables: Vec<Focusable>,
    ring: usize,
    fields: Fields,
    total_rows: usize,
    body_rows: usize,
    held: Option<(usize, usize, usize, usize)>,
}

#[derive(Clone)]
enum Site {
    Band,
    Pane(String),
}

impl Site {
    fn component(&self) -> &'static str {
        match self {
            Site::Band => "AbovePrompt",
            Site::Pane(_) => "Pane",
        }
    }

    fn request_id(&self) -> &str {
        match self {
            Site::Band => super::mod_sites::ABOVE_PROMPT,
            Site::Pane(id) => id,
        }
    }

    fn with_fields<R>(&self, f: impl FnOnce(&mut Fields) -> R) -> Option<R> {
        match self {
            Site::Band => Some(f(&mut super::mod_sites::band().fields)),
            Site::Pane(id) => drawn().get_mut(id).map(|drawn| f(&mut drawn.fields)),
        }
    }
}

enum FieldStep {
    Site,
    Taken,
    Ring(isize),
    Leave,
    Pass,
}

fn field_key(site: &Site, field: &Focusable, key: &KeyEvent, action: Option<&str>, working: bool) -> FieldStep {
    let multi_break = site.with_fields(|fields| fields.breaks_line(field, key)).unwrap_or(false);
    let ctrl_c = key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c');
    if !multi_break && !(ctrl_c && field.tag == Tag::Select) {
        match action {
            Some("abovePrompt:press") if field.tag == Tag::Input => {
                submit(site, field);
                return FieldStep::Taken;
            }
            Some("abovePrompt:press") => {
                pick(site, field);
                return FieldStep::Taken;
            }
            Some("abovePrompt:highlightNext" | "abovePrompt:highlightPrevious") => {
                let by = if action == Some("abovePrompt:highlightNext") { 1 } else { -1 };
                site.with_fields(|fields| fields.select_move(field, by));
                return FieldStep::Taken;
            }
            Some(_) => return FieldStep::Site,
            None => {}
        }
    }
    let outcome = match field.tag {
        Tag::Select => site.with_fields(|fields| fields.select_key(field, key, working)),
        _ if !multi_break && kb::action(key, &["Global"]).is_some() => return FieldStep::Pass,
        _ => site.with_fields(|fields| fields.input_key(field, key)),
    };
    match outcome.unwrap_or(FieldKey::Pass) {
        FieldKey::Pass => FieldStep::Pass,
        FieldKey::Taken => FieldStep::Taken,
        FieldKey::Changed(text) => {
            ui::input(&field.plugin, &field.key, site.component(), site.request_id(), "change", &text, |_| {});
            FieldStep::Taken
        }
        FieldKey::Step(by) => FieldStep::Ring(by),
        FieldKey::Leave => FieldStep::Leave,
    }
}

fn submit(site: &Site, field: &Focusable) {
    let Some(text) = site.with_fields(|fields| fields.submit(field)).flatten() else { return };
    let (plugin, key, request_id) = (field.plugin.clone(), field.key.clone(), site.request_id().to_string());
    let (site, field, sent) = (site.clone(), field.clone(), text.clone());
    ui::input(&plugin, &key, site.component(), &request_id, "submit", &text, move |answer| {
        site.with_fields(|fields| fields.submitted(&field, &sent, answer.is_some()));
    });
}

fn pick(site: &Site, field: &Focusable) {
    let Some(value) = site.with_fields(|fields| fields.select_press(field)).flatten() else { return };
    let (plugin, key, request_id) = (field.plugin.clone(), field.key.clone(), site.request_id().to_string());
    let (site, field, sent) = (site.clone(), field.clone(), value.clone());
    ui::select(&plugin, &key, site.component(), &request_id, &value, move |answer| {
        site.with_fields(|fields| fields.selected(&field, &sent, answer));
    });
}

static DRAWN: std::sync::LazyLock<Mutex<HashMap<String, Drawn>>> = std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

fn drawn() -> std::sync::MutexGuard<'static, HashMap<String, Drawn>> {
    DRAWN.lock().unwrap_or_else(|error| error.into_inner())
}

static STARTED: std::sync::LazyLock<Instant> = std::sync::LazyLock::new(Instant::now);

pub(super) fn spinner_frame() -> usize {
    (STARTED.elapsed().as_millis() / 120) as usize
}

fn tab_row(panes: &[PaneView], width: usize, theme: &super::markdown::Theme) -> Line<'static> {
    let mut spans = Vec::new();
    let mut used = 0;
    for (index, view) in panes.iter().enumerate() {
        let label = format!(" {} ", view.pane.title);
        let rest = panes.len() - index - 1;
        let more = if rest > 0 { format!(" +{rest} more") } else { String::new() };
        if used + label.width() + more.width() > width && index > 0 {
            spans.push(Span::styled(format!(" +{} more", panes.len() - index), Style::default().fg(theme.dim)));
            break;
        }
        used += label.width();
        let style = if view.is_shown {
            Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED).patch(crate::terminal_io::screen_reader::selected(&view.pane.title))
        } else {
            Style::default()
        };
        let mark = super::hit::mark(super::hit::Target::pane(view.pane.id.clone(), view.is_shown));
        spans.push(Span::styled(label, style.patch(mark)));
    }
    Line::from(spans)
}

fn prompt_covered(dialog: bool, band_holds_keys: bool, pane_focused: bool) -> bool {
    dialog || band_holds_keys && !pane_focused
}

impl App {
    pub(super) fn service_mods_ui(&mut self) {
        if crate::mods::started() {
            crate::mods::client::window(!self.terminal_blurred, super::effort_ultra::still(&self.cwd));
        }
        mod_toasts_drain(self);
        self.service_mod_rows();
        if let Ok((columns, _)) = crossterm::terminal::size() {
            ui::set_columns(columns);
        }
        for request in ui::take_view_requests() {
            let outcome = super::teams_view::show_view(self, request.agent_id.as_deref());
            (request.done)(outcome);
        }
    }

    pub(super) fn mod_dock_width(&self, width: u16) -> u16 {
        if !crate::mods::declared() || ui::placed_panes().is_empty() {
            return 0;
        }
        super::diff_pane::dock_columns(width, None)
    }

    pub(super) fn draw_mod_dock(&self, f: &mut ratatui::Frame, rect: ratatui::layout::Rect) {
        use super::hit::{mark, Action, Look, Part, Target};
        use ratatui::widgets::Paragraph;

        let panes = ui::placed_panes();
        let Some(view) = panes.iter().find(|p| p.is_shown).or_else(|| panes.first()) else { return };
        if rect.height < 3 || rect.width < 3 { return; }
        let inner = usize::from(rect.width - 1);
        let rows = usize::from(rect.height - 2);
        let covered = prompt_covered(self.dialog_active(), super::mod_sites::band().focus.is_some(), view.is_focused);
        let body = self.pane_body(view, f.area().width as usize, inner, rows, "dock", covered);
        let bg = super::diff_pane::sidebar_background(&self.theme);
        let grip = if view.is_focused { Style::default().fg(self.theme.suggestion) } else { Style::default().add_modifier(Modifier::DIM) };
        let mut lines = Vec::with_capacity(rect.height as usize);
        lines.push(if panes.len() > 1 { tab_row(&panes, inner - 2, &self.theme) } else { Line::default() });
        lines.extend(body);
        lines.resize_with(rect.height as usize, Line::default);
        for line in &mut lines {
            line.spans.insert(0, Span::styled("│", grip));
        }
        f.render_widget(Paragraph::new(lines).style(Style::default().bg(bg)), rect);
        let close = mark(Target { look: Look::Tab { hover: Modifier::REVERSED }, action: Action::ClosePane(view.pane.id.clone()), list: None });
        f.buffer_mut()[(rect.right() - 2, rect.y)].set_symbol("✕").set_style(self.theme.dim_style().patch(close));
        let drawn = drawn();
        let Some(entry) = drawn.get(&view.pane.id) else { return };
        if entry.total_rows <= rows || !super::hit::tracking() { return; }
        let scroll = &entry.dock_scroll;
        let offset = (view.offset as usize).min(entry.total_rows - entry.body_rows);
        scroll.pane(&view.pane.id, offset, entry.body_rows, entry.total_rows);
        let area = mark(Target::area(scroll));
        for (i, part) in super::option_list::bar_parts(&scroll.bar().unwrap()).into_iter().enumerate() {
            let y = rect.y + 1 + i as u16;
            for x in rect.x + 1..rect.right() - 1 {
                let cell = &mut f.buffer_mut()[(x, y)];
                if cell.underline_color == ratatui::style::Color::Reset {
                    cell.set_style(area);
                }
            }
            let glyph = match part { Part::Up => "↑", Part::Down => "↓", Part::Thumb => "┃", _ => "│" };
            let style = if part == Part::Thumb { Style::default() } else { self.theme.dim_style() };
            f.buffer_mut()[(rect.right() - 1, y)].set_symbol(glyph).set_style(style.patch(mark(Target::bar(part, scroll))));
        }
    }

    pub(super) fn mod_pane_lines(&self, width: u16, height: u16) -> Vec<Line<'static>> {
        let panes = ui::placed_panes();
        let Some(view) = panes.iter().find(|view| view.is_shown).or_else(|| panes.first()) else { return Vec::new() };
        let width = width as usize;
        let theme = &self.theme;
        let border = Style::default().fg(if view.is_focused { theme.suggestion } else { theme.border });
        let tabs = panes.len() > 1;
        let inner = width.saturating_sub(4).max(1);
        let most = (height as usize / 2).max(3);
        let body_rows = view.pane.rows.map_or(most, |rows| rows as usize).min(most).saturating_sub(2 + usize::from(tabs)).max(1);
        let covered = prompt_covered(self.dialog_active(), super::mod_sites::band().focus.is_some(), view.is_focused);
        let body = self.pane_body(view, width, inner, body_rows, "inline", covered);
        let mut lines = Vec::new();
        lines.push(Line::from(Span::styled(format!("\u{256d}{}\u{256e}", "\u{2500}".repeat(width.saturating_sub(2))), border)));
        let framed = |row: Line<'static>| {
            let used = row.width();
            let mut spans = vec![Span::styled("\u{2502} ", border)];
            spans.extend(row.spans);
            spans.push(Span::raw(" ".repeat(inner.saturating_sub(used))));
            spans.push(Span::styled(" \u{2502}", border));
            Line::from(spans)
        };
        if tabs {
            lines.push(framed(tab_row(&panes, inner, theme)));
        }
        lines.extend(body.into_iter().map(framed));
        lines.push(Line::from(Span::styled(format!("\u{2570}{}\u{256f}", "\u{2500}".repeat(width.saturating_sub(2))), border)));
        lines
    }

    fn pane_body(&self, view: &PaneView, width: usize, inner: usize, body_rows: usize, placement: &str, covered: bool) -> Vec<Line<'static>> {
        let theme = &self.theme;
        let mut props = json!({
            "title": view.pane.title,
            "isFocused": view.is_focused,
            "bodyColumns": inner,
            "placement": placement,
            "scroll": { "offset": 0, "bodyRows": body_rows },
            "view": crate::mods::ui::view_props(self.fullscreen, self.scroll, self.max_scroll, super::teams_view::viewed_agent(self)),
        });
        if covered {
            props["isPromptCovered"] = json!(true);
        }
        let rows = crossterm::terminal::size().map_or(24, |(_, rows)| rows);
        let input = ui::render_input("Pane", &view.pane.id, Some(&view.pane.plugin), props, Some((width as u16, rows, self.fullscreen)));
        let tree = ui::render(input).and_then(|drawn| drawn.tree);
        let mut drawn = drawn();
        let entry = drawn.entry(view.pane.id.clone()).or_default();
        let focused = if view.is_focused { entry.focusables.get(entry.ring).cloned() } else { None };
        entry.fields.focus(focused.as_ref());
        let engine = |_: usize| Vec::new();
        let frame = spinner_frame();
        let draw = |entry: &Drawn, offset: usize, body_rows: usize| {
            let context = Context {
                theme,
                engine: &engine,
                focused: focused.as_ref().map(|field| field.key.as_str()),
                frame,
                scroll: Some((offset, body_rows)),
                fields: Some(&entry.fields),
            };
            tree.as_ref().map(|tree| mod_render::draw_at(tree, inner, &context, Some(("Pane", &view.pane.id))))
        };
        let mut offset = view.offset as usize;
        let mut drawing = draw(entry, offset, body_rows);
        let cue = placement == "dock" && body_rows > 2 && drawing.as_ref().is_some_and(|d| d.scroll_rows.unwrap_or(d.lines.len()) > body_rows);
        let body_rows = body_rows - usize::from(cue);
        if drawing.as_ref().is_some_and(|drawing| entry.fields.drawn(&drawing.focusables)) || cue {
            drawing = draw(entry, offset, body_rows);
        }
        let held = drawing.as_ref().and_then(|drawing| drawing.focus_span).filter(|_| focused.is_some()).map(|(top, bottom)| (top, bottom, body_rows, entry.ring));
        if held.is_some() && held != entry.held {
            let (top, bottom, ..) = held.expect("a held element");
            let total = drawing.as_ref().map_or(0, |drawing| drawing.scroll_rows.unwrap_or(drawing.lines.len()));
            let to = mod_render::nearest_offset(offset, body_rows, top, bottom).min(total.saturating_sub(body_rows));
            if to != offset {
                offset = to;
                ui::scroll_pane(&view.pane.id, to as u64);
                drawing = draw(entry, offset, body_rows);
            }
        }
        entry.held = held;
        let (mut body, focusables, total) = match drawing {
            Some(drawing) => {
                let total = drawing.scroll_rows.unwrap_or(drawing.lines.len());
                let skip = if drawing.scroll_rows.is_some() { 0 } else { offset.min(total.saturating_sub(body_rows)) };
                let body: Vec<Line<'static>> = drawing.lines.into_iter().skip(skip).take(body_rows).collect();
                (body, drawing.focusables, total)
            }
            None => (Vec::new(), Vec::new(), 0),
        };
        entry.ring = entry.ring.min(focusables.len().saturating_sub(1));
        entry.focusables = focusables;
        entry.total_rows = total;
        entry.body_rows = body_rows;
        if cue {
            let last = total.saturating_sub(body_rows);
            let offset = offset.min(last);
            body.push(Line::from(Span::styled(super::mod_sites::scroll_cue(offset, last - offset), theme.dim_style())));
        }
        body
    }

    pub(super) fn mod_dialog_lines(&self, width: u16, height: u16) -> Option<Vec<Line<'static>>> {
        let view = seated_dialog()?;
        Some(dialog_frame(&view.pane, width as usize, |inner| {
            let body_rows = view.pane.rows.map_or_else(|| (height as usize / 2).max(DIALOG_ROWS), |rows| rows as usize).max(1);
            self.pane_body(&view, width as usize, inner, body_rows, "dialog", false)
        }, &self.theme))
    }

    pub(super) fn mod_dialog_key(&mut self, key: KeyEvent) -> bool {
        let Some(view) = seated_dialog() else { return false };
        if key.code == KeyCode::Esc && key.modifiers.is_empty() {
            ui::close_by_person(&view.pane.id);
            return true;
        }
        match self.pane_key(&view.pane, key) {
            None => true,
            Some(key) => !(key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c' | 'd'))),
        }
    }

    pub(super) fn mod_field_paste(&self, text: &str) -> bool {
        if !crate::mods::declared() {
            return false;
        }
        let (site, field) = match ui::focused_pane() {
            Some(pane) => {
                let field = drawn().get(&pane.id).and_then(|entry| entry.focusables.get(entry.ring).cloned());
                (Site::Pane(pane.id), field)
            }
            None => (Site::Band, super::mod_sites::band().focused().cloned()),
        };
        let Some(field) = field.filter(|field| field.tag == Tag::Input) else { return false };
        if let Some(FieldKey::Changed(text)) = site.with_fields(|fields| fields.paste(&field, text)) {
            ui::input(&field.plugin, &field.key, site.component(), site.request_id(), "change", &text, |_| {});
        }
        true
    }

    pub(super) fn mod_unbound_chord(&self, key: &KeyEvent) -> bool {
        if !crate::mods::declared() {
            return false;
        }
        let Some(chord) = kb::unbound_chord(key) else { return false };
        let band_seat = {
            let band = super::mod_sites::band();
            let seat = band.focus.map(|_| band.focused().map(|field| field.plugin.clone()));
            seat
        };
        let verdict = if let Some(pane) = ui::focused_pane() {
            ui::key("Pane", &pane.id, Some(&pane.plugin), &chord, false, false, false, None)
        } else if let Some(plugin) = band_seat {
            ui::key("AbovePrompt", super::mod_sites::ABOVE_PROMPT, plugin.as_deref(), &chord, false, false, false, None)
        } else if self.dialog_active() {
            return false;
        } else {
            ui::key("Prompt", "site:prompt", None, &chord, false, false, false, None)
        };
        matches!(verdict, KeyVerdict::Take)
    }

    pub(super) fn mod_ui_key(&mut self, key: KeyEvent) -> Option<KeyEvent> {
        if self.observer.is_none() && !crate::mods::declared() {
            return Some(key);
        }
        if let Some(pane) = ui::focused_pane() {
            return self.pane_key(&pane, key);
        }
        if super::mod_sites::band().focus.is_some() {
            return self.band_key(key);
        }
        match kb::action(&key, &["Chat"]).as_deref() {
            Some("abovePrompt:focus") => {
                let mut band = super::mod_sites::band();
                if !band.collapsed && !band.focusables.is_empty() {
                    band.focus = ring_start(&band.focusables);
                    let focused = band.focused().cloned();
                    band.fields.focus(focused.as_ref());
                    return None;
                }
                drop(band);
                if let Some(view) = ui::placed_panes().into_iter().find(|view| view.is_shown) {
                    if let Some(entry) = drawn().get_mut(&view.pane.id) {
                        entry.ring = ring_start(&entry.focusables).unwrap_or(0);
                        let focused = entry.focusables.get(entry.ring).cloned();
                        entry.fields.focus(focused.as_ref());
                    }
                    ui::focus_pane(Some(&view.pane.id));
                    return None;
                }
            }
            // `abovePrompt:toggle` (ctrl+x ctrl+a): a band a mod drew hides
            // or shows again; with none drawn the key goes on.
            Some("abovePrompt:toggle") => {
                let mut band = super::mod_sites::band();
                if band.drawn {
                    band.collapsed = !band.collapsed;
                    band.focus = None;
                    return None;
                }
            }
            _ => {}
        }
        if self.dialog_active() || key.code == KeyCode::Null {
            return Some(key);
        }
        if self.input.text.is_empty() && !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::META) {
            if let KeyCode::Char(digit @ '0'..='9') = key.code {
                let band = super::mod_sites::band();
                let button = (!band.collapsed).then(|| hotkey_button(&band.focusables, &key)).flatten();
                drop(band);
                if let Some(button) = button.filter(|button| button.hotkey == Some(digit)) {
                    self.press_band_button(&button.plugin, &button.key);
                    return None;
                }
            }
        }
        let action = kb::action(&key, &["Chat"]);
        let (name, ctrl, shift, meta) = key_name(&key);
        match ui::key("Prompt", "site:prompt", None, &name, ctrl, shift, meta, action.as_deref()) {
            KeyVerdict::Pass => Some(key),
            KeyVerdict::Take => None,
            KeyVerdict::Swap(action) => Some(prompt_key(&action).unwrap_or(key)),
        }
    }

    fn band_key(&mut self, key: KeyEvent) -> Option<KeyEvent> {
        let (focusables, ring, offset, max_offset, window) = {
            let band = super::mod_sites::band();
            (band.focusables.clone(), band.focus.unwrap_or(0), band.offset, band.max_offset, band.window_rows)
        };
        let focused = focusables.get(ring).cloned();
        let field = focused.as_ref().filter(|field| field.tag != Tag::Button);
        if field.is_none() && key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c' | 'd')) {
            return Some(key);
        }
        let context = focused.as_ref().map_or("AbovePrompt", |field| field.context("AbovePrompt"));
        let bound = kb::action(&key, &[context]);
        let (name, ctrl, shift, meta) = key_name(&key);
        let plugin = focused.as_ref().map(|field| field.plugin.clone());
        let action = match ui::key("AbovePrompt", super::mod_sites::ABOVE_PROMPT, plugin.as_deref(), &name, ctrl, shift, meta, bound.as_deref()) {
            KeyVerdict::Take => return None,
            KeyVerdict::Swap(action) => Some(action),
            KeyVerdict::Pass => bound,
        };
        let step = |by: isize| {
            let mut band = super::mod_sites::band();
            let count = band.focusables.len() as isize;
            if count > 0 {
                band.focus = Some((ring as isize + by).rem_euclid(count) as usize);
                let focused = band.focused().cloned();
                band.fields.focus(focused.as_ref());
            }
        };
        let leave = || {
            let mut band = super::mod_sites::band();
            band.focus = None;
            band.fields.focus(None);
        };
        if let Some(field) = field {
            match field_key(&Site::Band, field, &key, action.as_deref(), self.streaming) {
                FieldStep::Site => {}
                FieldStep::Taken => return None,
                FieldStep::Ring(by) => {
                    step(by);
                    return None;
                }
                FieldStep::Leave => {
                    leave();
                    return None;
                }
                FieldStep::Pass => return Some(key),
            }
        }
        let scrolls = max_offset > 0;
        let action = match action.as_deref() {
            Some("pane:scrollUp") if !scrolls => Some("abovePrompt:previous".to_string()),
            Some("pane:scrollDown") if !scrolls => Some("abovePrompt:next".to_string()),
            _ => action,
        };
        let scroll = |to: usize| super::mod_sites::band().offset = to.min(max_offset);
        match action.as_deref() {
            Some("abovePrompt:next") => step(1),
            Some("abovePrompt:previous") => step(-1),
            Some("abovePrompt:press") => {
                if let Some(button) = focused.filter(|field| field.tag == Tag::Button) {
                    self.press_band_button(&button.plugin, &button.key);
                }
            }
            Some("abovePrompt:leave") => leave(),
            Some("pane:scrollUp") => scroll(offset.saturating_sub(1)),
            Some("pane:scrollDown") => scroll(offset + 1),
            Some("pane:pageUp") => scroll(offset.saturating_sub(window)),
            Some("pane:pageDown") => scroll(offset + window),
            Some("pane:top") => scroll(0),
            Some("pane:bottom") => scroll(max_offset),
            _ => {
                if let Some(button) = hotkey_button(&focusables, &key) {
                    self.press_band_button(&button.plugin, &button.key);
                }
            }
        }
        None
    }

    fn pane_key(&mut self, pane: &ui::Pane, key: KeyEvent) -> Option<KeyEvent> {
        let (focusables, ring, total, body) = {
            let drawn = drawn();
            let entry = drawn.get(&pane.id);
            (entry.map(|drawn| drawn.focusables.clone()).unwrap_or_default(), entry.map_or(0, |drawn| drawn.ring), entry.map_or(0, |drawn| drawn.total_rows), entry.map_or(1, |drawn| drawn.body_rows))
        };
        let focused = focusables.get(ring).cloned();
        let field = focused.as_ref().filter(|field| field.tag != Tag::Button);
        if field.is_none() && key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c' | 'd')) {
            return Some(key);
        }
        let bound = match field {
            Some(field) => kb::action(&key, &[field.context("Pane"), "PaneField"]),
            None => kb::action(&key, &["Pane"]),
        };
        let (name, ctrl, shift, meta) = key_name(&key);
        let action = match ui::key("Pane", &pane.id, Some(&pane.plugin), &name, ctrl, shift, meta, bound.as_deref()) {
            KeyVerdict::Take => return None,
            KeyVerdict::Swap(action) => Some(action),
            KeyVerdict::Pass => bound,
        };
        let step = |by: isize| {
            if let Some(entry) = drawn().get_mut(&pane.id) {
                let count = entry.focusables.len() as isize;
                if count > 0 {
                    entry.ring = (ring as isize + by).rem_euclid(count) as usize;
                    let focused = entry.focusables.get(entry.ring).cloned();
                    entry.fields.focus(focused.as_ref());
                }
            }
            ui::focus_pane(Some(&pane.id));
        };
        let leave = || {
            if pane.close_on_escape {
                ui::close_by_person(&pane.id);
            } else {
                ui::focus_pane(None);
            }
        };
        if let Some(field) = field {
            match field_key(&Site::Pane(pane.id.clone()), field, &key, action.as_deref(), self.streaming) {
                FieldStep::Site => {}
                FieldStep::Taken => return None,
                FieldStep::Ring(by) => {
                    step(by);
                    return None;
                }
                FieldStep::Leave => {
                    ui::focus_pane(None);
                    return None;
                }
                FieldStep::Pass => return Some(key),
            }
        }
        let offset = ui::placed_panes().into_iter().chain(ui::dialog_pane()).find(|view| view.pane.id == pane.id).map_or(0, |view| view.offset as usize);
        let last = total.saturating_sub(body);
        let scroll = |to: usize| ui::scroll_pane(&pane.id, to.min(last) as u64);
        match action.as_deref() {
            Some("abovePrompt:next") if !focusables.is_empty() => step(1),
            Some("abovePrompt:previous") if !focusables.is_empty() => step(-1),
            Some("abovePrompt:press") => {
                if let Some(button) = focused.filter(|field| field.tag == Tag::Button) {
                    ui::press(&button.plugin, &button.key, "Pane", &pane.id, None);
                }
            }
            Some("abovePrompt:leave") => leave(),
            Some("pane:close") => ui::close_by_person(&pane.id),
            Some("pane:scrollUp") => scroll(offset.saturating_sub(1)),
            Some("pane:scrollDown") => scroll(offset + 1),
            Some("pane:pageUp") => scroll(offset.saturating_sub(body)),
            Some("pane:pageDown") => scroll(offset + body),
            Some("pane:top") => scroll(0),
            Some("pane:bottom") => scroll(last),
            Some("pane:next" | "pane:previous") => {
                let panes = ui::placed_panes();
                if let Some(at) = panes.iter().position(|view| view.pane.id == pane.id) {
                    let step = if action.as_deref() == Some("pane:next") { 1 } else { panes.len() - 1 };
                    ui::show_pane(&panes[(at + step) % panes.len()].pane.id);
                }
            }
            _ => {
                if let Some(button) = hotkey_button(&focusables, &key) {
                    ui::press(&button.plugin, &button.key, "Pane", &pane.id, None);
                }
            }
        }
        None
    }
}

const DIALOG_ROWS: usize = 7;

const TITLE_GAP: &str = " \u{b7} ";

fn dialog_frame(pane: &ui::Pane, width: usize, body: impl FnOnce(usize) -> Vec<Line<'static>>, theme: &super::markdown::Theme) -> Vec<Line<'static>> {
    let lead = format!("{} mod", pane.plugin);
    let room = width.saturating_sub(4 + UnicodeWidthStr::width(lead.as_str()) + UnicodeWidthStr::width(TITLE_GAP)).max(1);
    let title = super::option_list::truncate(&pane.title, room);
    let mut lines = vec![
        Line::from("\u{2500}".repeat(width)),
        Line::from(vec![
            Span::raw("  "),
            Span::styled(lead, Style::default().add_modifier(Modifier::BOLD)),
            Span::raw(format!("{TITLE_GAP}{title}")),
        ]),
    ];
    lines.extend(body(width.saturating_sub(4).max(1)).into_iter().map(|row| {
        let mut spans = vec![Span::raw("  ")];
        spans.extend(row.spans);
        Line::from(spans)
    }));
    lines.push(Line::default());
    let way_out = if pane.escape_action == "cancel" { "Esc to cancel" } else { "Esc to close" };
    lines.push(Line::from(vec![Span::raw("  "), Span::styled(way_out, theme.dim_style())]));
    lines
}

fn mod_toasts_drain(app: &mut App) {
    let now = Instant::now();
    super::mod_toasts::drain(&mut app.notifications, now, app.fullscreen);
    if !crate::mods::declared() {
        return;
    }
    let held = ui::dialog_pane().is_some_and(|view| view.pane.hold_toasts)
        || ui::placed_panes().iter().any(|view| view.is_shown && view.pane.hold_toasts);
    let mut stack = super::mod_toast_stack::stack();
    stack.pause(held, now);
    stack.settle(now);
    if let Some(due) = stack.due() {
        super::frame_clock::pass_at(due);
    }
}

fn hotkey_button(buttons: &[Focusable], key: &KeyEvent) -> Option<Focusable> {
    if key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::META) {
        return None;
    }
    let KeyCode::Char(pressed) = key.code else { return None };
    let pressed = pressed.to_ascii_lowercase();
    let bound: Vec<&Focusable> = buttons.iter().filter(|button| button.hotkey == Some(pressed)).collect();
    let first = bound.first()?;
    if bound.iter().any(|button| button.plugin != first.plugin) {
        return None;
    }
    bound.last().map(|button| (*button).clone())
}

fn key_name(key: &KeyEvent) -> (String, bool, bool, bool) {
    let name = match key.code {
        KeyCode::Char(c) => c.to_string(),
        KeyCode::Enter => "return".into(),
        KeyCode::Esc => "escape".into(),
        KeyCode::Tab | KeyCode::BackTab => "tab".into(),
        KeyCode::Backspace => "backspace".into(),
        KeyCode::Delete => "delete".into(),
        KeyCode::Up => "up".into(),
        KeyCode::Down => "down".into(),
        KeyCode::Left => "left".into(),
        KeyCode::Right => "right".into(),
        KeyCode::PageUp => "pageup".into(),
        KeyCode::PageDown => "pagedown".into(),
        KeyCode::Home => "home".into(),
        KeyCode::End => "end".into(),
        KeyCode::F(n) => format!("f{n}"),
        _ => String::new(),
    };
    let modifiers = key.modifiers;
    (
        name,
        modifiers.contains(KeyModifiers::CONTROL),
        modifiers.contains(KeyModifiers::SHIFT) || key.code == KeyCode::BackTab,
        modifiers.intersects(KeyModifiers::ALT | KeyModifiers::META),
    )
}

fn prompt_key(action: &str) -> Option<KeyEvent> {
    let (code, modifiers) = match action {
        "chat:newline" => (KeyCode::Char('j'), KeyModifiers::CONTROL),
        "chat:undo" => (KeyCode::Char('_'), KeyModifiers::CONTROL),
        "history:search" => (KeyCode::Char('r'), KeyModifiers::CONTROL),
        "autocomplete:next" => (KeyCode::Down, KeyModifiers::NONE),
        "autocomplete:previous" => (KeyCode::Up, KeyModifiers::NONE),
        "autocomplete:dismiss" => (KeyCode::Esc, KeyModifiers::NONE),
        "scroll:lineUp" => (KeyCode::Char('p'), KeyModifiers::CONTROL),
        "scroll:lineDown" => (KeyCode::Char('n'), KeyModifiers::CONTROL),
        "scroll:pageUp" => (KeyCode::PageUp, KeyModifiers::NONE),
        "scroll:pageDown" => (KeyCode::PageDown, KeyModifiers::NONE),
        "scroll:top" => (KeyCode::Home, KeyModifiers::CONTROL),
        "scroll:bottom" => (KeyCode::End, KeyModifiers::CONTROL),
        _ => return None,
    };
    Some(KeyEvent::new(code, modifiers))
}

fn ring_start(focusables: &[Focusable]) -> Option<usize> {
    (!focusables.is_empty()).then(|| focusables.iter().position(|field| field.auto_focus).unwrap_or(0))
}

#[cfg(test)]
thread_local! {
    static SEATED: std::cell::RefCell<Option<PaneView>> = const { std::cell::RefCell::new(None) };
}

fn seated_dialog() -> Option<PaneView> {
    #[cfg(test)]
    if let Some(view) = SEATED.with(|seated| seated.borrow().clone()) {
        return Some(view);
    }
    ui::dialog_pane()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dialog_pane_stands_in_the_dialog_frame_with_its_mod_title_body_and_way_out() {
        use ratatui::widgets::{Paragraph, Widget};
        let theme = super::super::markdown::Theme::for_name("dark");
        let pane = ui::Pane {
            id: "pick".into(),
            plugin: "palette".into(),
            title: "Pick a colour for the status line".into(),
            placement: Some("dialog".into()),
            close_on_escape: false,
            hold_toasts: false,
            rows: None,
            escape_action: "close".into(),
            is_placed: true,
            is_dialog: true,
        };
        let mut inner_seen = 0;
        let lines = dialog_frame(&pane, 40, |inner| {
            inner_seen = inner;
            vec![Line::from("> red"), Line::from("  blue")]
        }, &theme);
        assert_eq!(inner_seen, 36, "the body is drawn two columns in from each side");
        let area = ratatui::layout::Rect::new(0, 0, 40, lines.len() as u16);
        let mut buffer = ratatui::buffer::Buffer::empty(area);
        Paragraph::new(lines).render(area, &mut buffer);
        let rows: Vec<String> = (0..area.height)
            .map(|y| (0..area.width).map(|x| buffer[(x, y)].symbol()).collect::<String>().trim_end().to_string())
            .collect();
        assert_eq!(
            rows,
            [
                "\u{2500}".repeat(40),
                "  palette mod \u{b7} Pick a colour for the\u{2026}".to_string(),
                "  > red".to_string(),
                "    blue".to_string(),
                String::new(),
                "  Esc to close".to_string(),
            ]
        );
        assert!(buffer[(2, 1)].modifier.contains(Modifier::BOLD), "the mod's name is bold");
        let cancel = ui::Pane { escape_action: "cancel".into(), ..pane };
        assert_eq!(dialog_frame(&cancel, 40, |_| Vec::new(), &theme).last().map(|line| line.to_string()).as_deref(), Some("  Esc to cancel"));
    }

    #[tokio::test]
    async fn a_dialog_pane_stands_in_the_fullscreen_modal_at_the_foot_of_the_screen() {
        use ratatui::{backend::TestBackend, Terminal};
        let cwd = crate::platform::canonicalize(&std::env::temp_dir()).unwrap().join(format!("mod-dialog-fullscreen-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        let (mut app, _events) = App::for_test(&cwd);
        app.fullscreen = true;
        let pane = ui::Pane {
            id: format!("pick-{}", uuid::Uuid::new_v4()),
            plugin: "palette".into(),
            title: "Pick a colour".into(),
            placement: Some("dialog".into()),
            close_on_escape: false,
            hold_toasts: false,
            rows: None,
            escape_action: "cancel".into(),
            is_placed: true,
            is_dialog: true,
        };
        SEATED.with(|seated| *seated.borrow_mut() = Some(PaneView { pane, is_shown: true, is_focused: true, offset: 0 }));
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("a test terminal");
        terminal.draw(|f| app.draw(f)).expect("a drawn frame");
        SEATED.with(|seated| *seated.borrow_mut() = None);
        let buffer = terminal.backend().buffer();
        let rows: Vec<String> = (0..24u16).map(|y| (0..80u16).map(|x| buffer[(x, y)].symbol()).collect::<String>().trim_end().to_string()).collect();
        assert_eq!(
            rows[20..],
            ["\u{2500}".repeat(80), "  palette mod \u{b7} Pick a colour".to_string(), String::new(), "  Esc to cancel".to_string()],
            "{rows:#?}"
        );
    }

    fn button(plugin: &str, key: &str, hotkey: char) -> Focusable {
        Focusable::button(plugin, key, Some(hotkey))
    }

    #[test]
    fn a_band_field_takes_its_own_keys_and_hands_the_ring_keys_to_its_site() {
        let input = Focusable { tag: Tag::Input, ..Focusable::button("form", "name", None) };
        let select = Focusable { tag: Tag::Select, options: vec![("a".into(), None), ("b".into(), None)], ..Focusable::button("form", "size", None) };
        let key = |code: KeyCode| KeyEvent::new(code, KeyModifiers::NONE);
        let bound = |field: &Focusable, code: KeyCode| kb::action(&key(code), &[field.context("AbovePrompt")]);
        super::super::mod_sites::band().fields = Fields::default();
        assert!(matches!(field_key(&Site::Band, &input, &key(KeyCode::Char('h')), None, false), FieldStep::Taken));
        assert_eq!(super::super::mod_sites::band().fields.text(&input), "h");
        assert!(matches!(field_key(&Site::Band, &input, &key(KeyCode::Down), None, false), FieldStep::Ring(1)));
        assert!(matches!(field_key(&Site::Band, &input, &key(KeyCode::Tab), bound(&input, KeyCode::Tab).as_deref(), false), FieldStep::Site));
        assert!(matches!(field_key(&Site::Band, &input, &key(KeyCode::Esc), bound(&input, KeyCode::Esc).as_deref(), false), FieldStep::Site));
        assert_eq!(bound(&input, KeyCode::Enter).as_deref(), Some("abovePrompt:press"));
        assert!(matches!(field_key(&Site::Band, &input, &key(KeyCode::Enter), Some("abovePrompt:press"), false), FieldStep::Taken));
        assert_eq!(super::super::mod_sites::band().fields.text(&input), "h");
        super::super::mod_sites::band().fields.focus(Some(&select));
        assert_eq!(bound(&select, KeyCode::Down).as_deref(), Some("abovePrompt:highlightNext"));
        assert!(matches!(field_key(&Site::Band, &select, &key(KeyCode::Down), Some("abovePrompt:highlightNext"), false), FieldStep::Taken));
        assert!(matches!(field_key(&Site::Band, &select, &key(KeyCode::Enter), Some("abovePrompt:press"), false), FieldStep::Taken));
        assert_eq!(super::super::mod_sites::band().fields.open_rows(Some(&select)), 0);
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(matches!(field_key(&Site::Band, &select, &ctrl_c, None, false), FieldStep::Leave));
        super::super::mod_sites::band().fields = Fields::default();
    }

    #[test]
    fn a_punctuation_hotkey_presses_its_button_and_two_plugins_on_one_press_neither() {
        let slash = KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE);
        let one = [button("a", "find", '/'), button("a", "later", '/')];
        assert_eq!(hotkey_button(&one, &slash).map(|button| button.key), Some("later".to_string()));
        let two = [button("a", "find", '/'), button("b", "other", '/')];
        assert_eq!(hotkey_button(&two, &slash), None);
        let upper = KeyEvent::new(KeyCode::Char('W'), KeyModifiers::SHIFT);
        assert_eq!(hotkey_button(&[button("a", "w", 'w')], &upper).map(|button| button.key), Some("w".to_string()));
    }

    #[test]
    fn a_swapped_prompt_action_runs_through_its_default_key() {
        assert_eq!(prompt_key("chat:newline"), Some(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL)));
        assert_eq!(prompt_key("pane:top"), None);
    }

    #[test]
    fn the_ring_starts_on_the_first_element_asking_for_focus() {
        let asks = |key: &str| Focusable { auto_focus: true, ..Focusable::button("p", key, None) };
        let plain = |key: &str| Focusable::button("p", key, None);
        assert_eq!(ring_start(&[plain("a"), asks("b"), asks("c")]), Some(1));
        assert_eq!(ring_start(&[plain("a"), plain("b")]), Some(0));
        assert_eq!(ring_start(&[]), None);
    }

    #[test]
    fn the_prompt_counts_as_covered_under_a_dialog_or_a_band_holding_the_keys() {
        assert!(prompt_covered(true, false, true));
        assert!(prompt_covered(false, true, false));
        assert!(!prompt_covered(false, true, true), "the pane holds the keys itself");
        assert!(!prompt_covered(false, false, false));
    }
}
