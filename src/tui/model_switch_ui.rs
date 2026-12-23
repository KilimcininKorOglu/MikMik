use std::time::{Duration, Instant};

use bun_width::StringWidth;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use parking_lot::Mutex;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;
use tokio::task::JoinHandle;

use super::markdown::Theme;
use super::misc_panels::MiscPanel;
use super::notifications::{Notification, Priority, Segment, Tone};
use super::{panel, App, UiItem};
use crate::keybindings as kb;
use crate::model_switch::{self, Decision, Verdict};

static PASSED: Mutex<Option<Vec<String>>> = parking_lot::const_mutex(None);

static LAST_MODEL: Mutex<Option<String>> = parking_lot::const_mutex(None);

pub(super) enum Origin {
    Picker { parked: Option<panel::PanelState>, session_only: bool },
    Command { substituted_from: Option<String> },
    Config { dialog: panel::DialogState },
}

pub(super) struct Pick {
    origin: Origin,
    value: Option<String>,
    resolved: String,
    effort: Option<String>,
}

pub(super) enum Question {
    Hook(String),
    Model,
    Effort,
}

pub(super) enum Dialog {
    Running { pick: Pick, from: String, revalidating: bool, carried: Vec<String>, task: JoinHandle<Result<Verdict, String>> },
    Confirm { pick: Pick, question: Question, vetted_from: String, messages: Vec<String>, confirm: bool },
}

pub(super) struct ConfigRun {
    pick: Pick,
    from: String,
    revalidating: bool,
    carried: Vec<String>,
    task: JoinHandle<Result<Verdict, String>>,
}

impl App {
    pub(super) fn session_model(&self) -> String {
        model_switch::mode_model(self.model_choice.as_deref(), &self.model, self.mode)
    }

    pub(super) fn switch_asks(&self, value: Option<&str>, resolved: &str, source: &str) -> Vec<model_switch::Ask> {
        model_switch::asks(
            &self.rt,
            self.mode,
            (self.model_choice.as_deref(), &self.model),
            (value, resolved),
            source,
            self.last_context_tokens.unwrap_or(0),
        )
    }

    pub(super) fn note_switch_source(&self, value: Option<&str>, resolved: &str, source: &'static str) {
        let moves = self.session_model() != model_switch::mode_model(value, resolved, self.mode);
        model_switch::note_source(moves, source, value);
    }
}

pub(super) fn check_pick(app: &mut App, session_only: bool) -> Option<Vec<String>> {
    if let Some(messages) = PASSED.lock().take() {
        return Some(messages);
    }
    let state = app.panel.as_ref()?;
    let standalone = state.standalone;
    let dialog = state.dialog.as_ref()?;
    let value = dialog.spec.choice(dialog.sel).map(|choice| choice.id.clone()).filter(|id| !id.is_empty());
    let effort = match &dialog.spec {
        panel::DialogSpec::Model { effort, .. } if dialog.effort_changed => Some(effort.clone()),
        _ => None,
    };
    if value.is_none()
        && crate::model::access::default_refusal(&crate::agent::default_model(), crate::model::access::Moment::Switch).is_some()
    {
        return Some(Vec::new());
    }
    let resolved = super::model_picker_key::resolve(value.as_deref());
    let asks = app.switch_asks(value.as_deref(), &resolved, if standalone { "picker" } else { "command" });
    let needs_check = !asks.is_empty() && model_switch::asked(&app.rt) || cloud_pick(app, &resolved);
    if !standalone {
        if !needs_check {
            return Some(Vec::new());
        }
        let state = app.panel.as_mut()?;
        let dialog = state.dialog.take()?;
        state.focus = panel::Focus::List;
        let pick = Pick { origin: Origin::Config { dialog }, value, resolved, effort };
        start_config(app, pick, asks, false, Vec::new());
        return None;
    }
    let mut pick = Pick { origin: Origin::Picker { parked: None, session_only }, value, resolved, effort };
    if needs_check {
        pick.origin = Origin::Picker { parked: app.panel.take(), session_only };
        start(app, pick, asks, false, Vec::new());
        return None;
    }
    let Some(question) = confirmation(app, &pick, false) else { return Some(Vec::new()) };
    pick.origin = Origin::Picker { parked: app.panel.take(), session_only };
    open_confirm(app, pick, question, Vec::new());
    None
}

pub(super) fn command(app: &mut App, value: Option<String>, substituted_from: Option<String>) {
    let resolved = super::model_picker_key::resolve(value.as_deref());
    let asks = app.switch_asks(value.as_deref(), &resolved, "command");
    let pick = Pick { origin: Origin::Command { substituted_from }, value, resolved, effort: None };
    if !asks.is_empty() && model_switch::asked(&app.rt) {
        start(app, pick, asks, false, Vec::new());
        return;
    }
    after_hooks(app, pick, false, Vec::new());
}

pub(super) fn cloud_pick(app: &App, target: &str) -> bool {
    target != app.model && crate::model::ladder::ladder_provider()
}

pub(super) fn check_task(app: &App, asks: Vec<model_switch::Ask>, target: Option<&str>) -> JoinHandle<Result<Verdict, String>> {
    let hooks = app.rt.hooks.clone();
    let probe = target.filter(|target| cloud_pick(app, target)).map(|target| (app.rt.api.clone(), target.to_string()));
    let asks = if model_switch::asked(&app.rt) { asks } else { Vec::new() };
    tokio::spawn(async move {
        let verdict = model_switch::ask(hooks, asks).await;
        if !matches!(verdict.decision, Decision::Block(_)) {
            if let Some((api, target)) = probe {
                crate::model::access::check_cloud_pick(&api, &target).await?;
            }
        }
        Ok(verdict)
    })
}

fn start(app: &mut App, pick: Pick, asks: Vec<model_switch::Ask>, revalidating: bool, carried: Vec<String>) {
    let from = app.session_model();
    let check = !revalidating && matches!(pick.origin, Origin::Picker { .. });
    let task = check_task(app, asks, check.then_some(&pick.resolved));
    app.misc_panel = Some(MiscPanel::ModelSwitch(Dialog::Running { pick, from, revalidating, carried, task }));
    app.repin();
}

fn start_config(app: &mut App, pick: Pick, asks: Vec<model_switch::Ask>, revalidating: bool, carried: Vec<String>) {
    let from = app.session_model();
    let task = check_task(app, asks, (!revalidating).then_some(&pick.resolved));
    app.config_switch = Some(ConfigRun { pick, from, revalidating, carried, task });
}

fn confirmation(app: &App, pick: &Pick, skip_confirm: bool) -> Option<Question> {
    if matches!(pick.origin, Origin::Config { .. }) {
        return None;
    }
    if !skip_confirm && model_switch::cache_miss_ahead(&app.rt, &pick.resolved, &app.model) {
        return Some(Question::Model);
    }
    if let (Origin::Picker { .. }, Some(effort)) = (&pick.origin, &pick.effort) {
        let current = app.rt.effort.lock().map(|level| level.clone()).unwrap_or_default();
        if model_switch::effort_miss_ahead(&app.rt, effort, &current, &pick.resolved) {
            return Some(Question::Effort);
        }
    }
    None
}

fn open_confirm(app: &mut App, pick: Pick, question: Question, messages: Vec<String>) {
    let vetted_from = app.session_model();
    app.misc_panel = Some(MiscPanel::ModelSwitch(Dialog::Confirm { pick, question, vetted_from, messages, confirm: true }));
    app.repin();
}

fn after_hooks(app: &mut App, pick: Pick, skip_confirm: bool, messages: Vec<String>) {
    match confirmation(app, &pick, skip_confirm) {
        Some(question) => open_confirm(app, pick, question, messages),
        None => resume(app, pick, messages),
    }
}

pub(super) fn service(app: &mut App) {
    watch(app);
    service_config(app);
    let finished = matches!(&app.misc_panel, Some(MiscPanel::ModelSwitch(Dialog::Running { task, .. })) if task.is_finished());
    if !finished {
        return;
    }
    let Some(MiscPanel::ModelSwitch(Dialog::Running { pick, from, revalidating, mut carried, task })) = app.misc_panel.take() else { return };
    let mut verdict = match futures_util::FutureExt::now_or_never(task) {
        Some(Ok(Ok(verdict))) => verdict,
        Some(Ok(Err(error))) => return failed(app, &error),
        Some(Err(error)) => return failed(app, &error.to_string()),
        None => return failed(app, "the check ended without an answer"),
    };
    carried.append(&mut verdict.messages);
    let moved = !matches!(verdict.decision, Decision::Block(_)) && app.session_model() != from;
    if moved && !revalidating {
        let source = if matches!(pick.origin, Origin::Picker { .. }) { "picker" } else { "command" };
        let asks = app.switch_asks(pick.value.as_deref(), &pick.resolved, source);
        return start(app, pick, asks, true, carried);
    }
    if moved {
        verdict.decision = Decision::Block("the session model changed while a PreModelSwitch hook was running; pick again".into());
    }
    match verdict.decision {
        Decision::Proceed => after_hooks(app, pick, verdict.skip_confirm, carried),
        Decision::Block(reason) => {
            let text = model_switch::blocked_text(pick.value.as_deref(), &pick.resolved, &reason, &carried);
            app.misc_panel = None;
            app.panel = None;
            app.push_system(text);
        }
        Decision::Ask(reason) => {
            let reason = reason.unwrap_or_else(|| "Confirm switching the model".into());
            open_confirm(app, pick, Question::Hook(reason), carried);
        }
    }
}

fn service_config(app: &mut App) {
    if !app.config_switch.as_ref().is_some_and(|run| run.task.is_finished()) {
        return;
    }
    let Some(ConfigRun { pick, from, revalidating, mut carried, task }) = app.config_switch.take() else { return };
    let mut verdict = match futures_util::FutureExt::now_or_never(task) {
        Some(Ok(Ok(verdict))) => verdict,
        Some(Ok(Err(error))) => return config_blocked(app, model_switch::hook_text(&error)),
        Some(Err(error)) => return config_blocked(app, format!("Model switch failed: {}", model_switch::hook_text(&error.to_string()))),
        None => return config_blocked(app, "Model switch failed: the check ended without an answer".into()),
    };
    carried.append(&mut verdict.messages);
    let moved = !matches!(verdict.decision, Decision::Block(_)) && app.session_model() != from;
    if moved && !revalidating {
        let asks = app.switch_asks(pick.value.as_deref(), &pick.resolved, "command");
        return start_config(app, pick, asks, true, carried);
    }
    if moved {
        verdict.decision = Decision::Block("the session model changed while a PreModelSwitch hook was running; pick again".into());
    }
    let reason = match verdict.decision {
        Decision::Proceed => return resume(app, pick, carried),
        Decision::Block(reason) => reason,
        Decision::Ask(reason) => format!("{} (run /model to confirm)", reason.as_deref().unwrap_or("confirmation required")),
    };
    config_blocked(app, model_switch::blocked_text(pick.value.as_deref(), &pick.resolved, &reason, &carried));
}

fn config_blocked(app: &mut App, text: String) {
    let note = Notification::text("model-switch-blocked", text, Some(Tone::Warning), Priority::Immediate);
    app.notifications.add(note, Instant::now());
}

fn resume(app: &mut App, pick: Pick, messages: Vec<String>) {
    match pick.origin {
        Origin::Picker { parked, session_only } => {
            app.misc_panel = None;
            app.panel = parked;
            *PASSED.lock() = Some(messages);
            app.commit_dialog(session_only);
        }
        Origin::Config { dialog } => {
            // The pick lands only while `/config` still shows its list.
            let Some(state) = app.panel.as_mut().filter(|state| state.dialog.is_none()) else { return };
            state.dialog = Some(dialog);
            *PASSED.lock() = Some(messages);
            app.commit_dialog(false);
        }
        Origin::Command { substituted_from } => {
            app.misc_panel = None;
            app.finish_model_switch(pick.value, substituted_from, &messages);
        }
    }
    app.repin();
}

fn failed(app: &mut App, error: &str) {
    app.misc_panel = None;
    app.panel = None;
    app.push_system(format!("Model switch failed: {}", model_switch::hook_text(error)));
}

pub(super) fn key(app: &mut App, key: KeyEvent) {
    let Some(MiscPanel::ModelSwitch(dialog)) = app.misc_panel.as_mut() else { return };
    match dialog {
        Dialog::Running { .. } => {
            let interrupt = key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c');
            let action = kb::action(&key, &["Settings", "Confirmation"]);
            if !interrupt && action.as_deref() != Some("confirm:no") && key.code != KeyCode::Esc {
                return;
            }
            let Some(MiscPanel::ModelSwitch(Dialog::Running { task, .. })) = app.misc_panel.take() else { return };
            task.abort();
            app.panel = None;
            app.push_system("Model switch cancelled");
            app.repin();
        }
        Dialog::Confirm { confirm, .. } => {
            let action = kb::action(&key, &["Confirmation", "Select"]);
            let choice = match (key.code, action.as_deref()) {
                (_, Some("select:previous" | "select:next")) | (KeyCode::Tab | KeyCode::BackTab, _) => {
                    *confirm = !*confirm;
                    None
                }
                (KeyCode::Char('1'), _) => Some(true),
                (KeyCode::Char('2'), _) => Some(false),
                (_, Some("select:accept" | "confirm:yes")) => Some(*confirm),
                (_, Some("select:cancel" | "confirm:no")) | (KeyCode::Esc, _) => Some(false),
                _ => None,
            };
            let Some(yes) = choice else { return };
            let Some(MiscPanel::ModelSwitch(Dialog::Confirm { pick, question, vetted_from, messages, .. })) = app.misc_panel.take() else {
                return;
            };
            if yes {
                if !matches!(question, Question::Hook(_)) {
                    model_switch::ack_cache_miss(&app.rt);
                }
                if app.session_model() != vetted_from {
                    app.panel = None;
                    app.push_system("The model changed while you were confirming; pick again");
                } else {
                    resume(app, pick, messages);
                }
            } else {
                match pick.origin {
                    Origin::Picker { parked, .. } => app.panel = parked,
                    Origin::Command { .. } => kept_model(app),
                    Origin::Config { .. } => {}
                }
            }
            app.repin();
        }
    }
}

fn kept_model(app: &mut App) {
    let display = model_switch::display_name(app.model_choice.as_deref(), &app.model);
    let parts = vec![("Kept model as ".to_string(), false), (display, true)];
    app.record_model_result(&parts);
    app.items.push(UiItem::ModelResult(parts));
}

const REASON_ROWS: usize = 7;

pub(super) fn lines(dialog: &Dialog, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let dim = theme.dim_style();
    let (pick, question, confirm) = match dialog {
        Dialog::Running { .. } => {
            return vec![Line::from(Span::styled("Running PreModelSwitch hooks\u{2026} (esc to cancel)", dim))];
        }
        Dialog::Confirm { pick, question, confirm, .. } => (pick, question, *confirm),
    };
    let warning = Style::default().fg(theme.warning);
    let accent = Style::default().fg(theme.suggestion);
    let (title, subject, target) = match question {
        Question::Effort => ("Change effort level?", "effort level", pick.effort.clone().unwrap_or_else(|| "auto".into())),
        Question::Hook(_) | Question::Model => ("Switch model?", "model", model_switch::display_name(pick.value.as_deref(), &pick.resolved)),
    };
    let subtitle = match question {
        Question::Hook(_) => "A PreModelSwitch hook asked you to confirm",
        Question::Model | Question::Effort => "Your next response will be slower and use more tokens",
    };
    let mut out = vec![
        Line::from(Span::styled("\u{2500}".repeat(width), warning)),
        Line::from(vec![Span::raw("  "), Span::styled(title, warning.add_modifier(Modifier::BOLD))]),
        Line::from(vec![Span::raw("  "), Span::styled(subtitle, dim)]),
        Line::default(),
    ];
    match question {
        Question::Hook(reason) => {
            for row in reason_rows(reason, width) {
                out.push(Line::from(vec![Span::raw("  "), Span::raw(row)]));
            }
        }
        Question::Model | Question::Effort => out.extend(cached_rows(subject, &target, width.saturating_sub(4).max(1))),
    }
    out.push(Line::default());
    for (index, (label, focused)) in [(format!("Yes, switch to {target}"), confirm), ("No, go back".to_string(), !confirm)].into_iter().enumerate() {
        out.push(Line::from(vec![
            Span::raw("  "),
            if focused { Span::styled("\u{276f}", accent) } else { Span::raw(" ") },
            Span::raw(" "),
            Span::styled(format!("{}. ", index + 1), dim),
            Span::styled(label, if focused { accent } else { Style::default() }),
        ]));
    }
    out.push(Line::default());
    out
}

pub(super) fn effort_confirm_lines(target: &str, confirm: bool, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let dim = theme.dim_style();
    let warning = Style::default().fg(theme.warning);
    let accent = Style::default().fg(theme.suggestion);
    let mut out = vec![
        Line::from(Span::styled("\u{2500}".repeat(width), warning)),
        Line::from(vec![Span::raw("  "), Span::styled("Change effort level?", warning.add_modifier(Modifier::BOLD))]),
        Line::from(vec![Span::raw("  "), Span::styled("Your next response will be slower and use more tokens", dim)]),
        Line::default(),
    ];
    out.extend(cached_rows("effort level", target, width.saturating_sub(4).max(1)));
    out.push(Line::default());
    for (index, (label, focused)) in [(format!("Yes, switch to {target}"), confirm), ("No, go back".to_string(), !confirm)].into_iter().enumerate() {
        out.push(Line::from(vec![
            Span::raw("  "),
            if focused { Span::styled("\u{276f}", accent) } else { Span::raw(" ") },
            Span::raw(" "),
            Span::styled(format!("{}. ", index + 1), dim),
            Span::styled(label, if focused { accent } else { Style::default() }),
        ]));
    }
    out.push(Line::default());
    out
}

fn cached_rows(subject: &str, target: &str, width: usize) -> Vec<Line<'static>> {
    let lead = format!("This conversation is cached for the current {subject}. Switching to");
    let tail = "means the full history gets re-read on your next message.";
    let words = lead
        .split(' ')
        .map(|word| (word, false))
        .chain(target.split(' ').map(|word| (word, true)))
        .chain(tail.split(' ').map(|word| (word, false)));
    let mut rows: Vec<(Vec<Span<'static>>, usize)> = vec![(Vec::new(), 0)];
    for (word, bold) in words {
        let cells = word.width();
        let width_so_far = rows.last().map_or(0, |(_, used)| *used);
        if width_so_far > 0 && width_so_far + 1 + cells > width {
            rows.push((Vec::new(), 0));
        }
        let (row, used) = rows.last_mut().expect("a row");
        if *used > 0 {
            row.push(Span::raw(" "));
            *used += 1;
        }
        let style = if bold { Style::default().add_modifier(Modifier::BOLD) } else { Style::default() };
        row.push(Span::styled(word.to_string(), style));
        *used += cells;
    }
    rows.into_iter()
        .map(|(spans, _)| Line::from(std::iter::once(Span::raw("  ")).chain(spans).collect::<Vec<_>>()))
        .collect()
}

fn reason_rows(reason: &str, width: usize) -> Vec<String> {
    let cap = width.saturating_sub(6).max(20);
    let rows: Vec<String> = model_switch::hook_lines(reason).split('\n').map(|row| fit(row, cap)).collect();
    if rows.len() <= REASON_ROWS {
        return rows;
    }
    let kept = REASON_ROWS - 1;
    let mut out = rows[..kept].to_vec();
    out.push(format!("\u{2026} (+{} more lines)", rows.len() - kept));
    out
}

fn fit(text: &str, cap: usize) -> String {
    if text.width() <= cap {
        return text.to_string();
    }
    if cap <= 1 {
        return "\u{2026}".into();
    }
    let mut out = String::new();
    let mut used = 0;
    for grapheme in bun_width::graphemes::graphemes(text) {
        let cells = grapheme.width();
        if used + cells > cap - 1 {
            break;
        }
        out.push_str(grapheme);
        used += cells;
    }
    out.push('\u{2026}');
    out
}

fn watch(app: &mut App) {
    if app.remote_attached() {
        app.poll_auto_gate(false);
        return;
    }
    let now = app.session_model();
    let previous = LAST_MODEL.lock().replace(now.clone()).filter(|previous| *previous != now);
    app.poll_auto_gate(previous.is_some());
    if let Some(previous) = previous {
        model_switch::switched(&app.rt, previous, now, app.last_context_tokens.unwrap_or(0));
    }
}

pub(super) fn restore_resumed(app: &mut App, records: &[Value]) {
    let setting = app
        .model_choice
        .clone()
        .or_else(|| crate::config::setting_by_source("model").pop().and_then(|(_, value)| value.as_str().map(str::to_string)));
    let (restored, warning) = tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current().block_on(model_switch::restore_on_resume(&app.rt.api, records, setting.as_deref(), false))
    });
    if let Some(warning) = warning {
        app.items.push(UiItem::CloudNotice(warning));
    }
    let Some(model) = restored else { return };
    if app.model_choice.as_deref() == Some(model.as_str()) {
        return;
    }
    let resolved = crate::requested_model_id(&model);
    app.note_switch_source(Some(&model), &resolved, "resume");
    let previous = std::mem::replace(&mut app.model, resolved.clone());
    app.model_display_id = resolved.clone();
    app.model_choice = Some(model);
    crate::plan_model::set_setting(app.model_choice.as_deref());
    *app.rt.model.lock().unwrap() = resolved.clone();
    crate::tools::retarget(&mut app.tools, &app.rt, &previous, &resolved);
}

pub(super) fn leave_fallback(app: &mut App) {
    let Some((previous, was_pinned)) = crate::refusal_fallback::take_model_latch(&app.model) else { return };
    if !was_pinned {
        model_switch::unpin_model();
    }
    let resolved = previous.as_deref().map_or_else(crate::agent::default_model, crate::requested_model_id);
    let before = std::mem::replace(&mut app.model, resolved.clone());
    app.model_display_id = resolved.clone();
    app.model_choice = previous;
    crate::plan_model::set_setting(app.model_choice.as_deref());
    *app.rt.model.lock().unwrap() = resolved.clone();
    crate::tools::retarget(&mut app.tools, &app.rt, &before, &resolved);
    crate::fast_mode::model_switched(&resolved);
}

/// Typing `π` or `ø` into an empty prompt on macOS is Option+P/O reaching
/// the prompt as a character; the hint names the setting that makes it a
/// chord.
pub(super) fn option_meta_hint(app: &mut App, typed: char) {
    if !cfg!(target_os = "macos") || !app.input.text.is_empty() {
        return;
    }
    let macos = cfg!(target_os = "macos");
    let Some(segments) = option_meta_segments(typed, crate::terminal_setup::meta_setting_terminal(), macos) else {
        return;
    };
    let note = Notification::segments("option-meta-hint", segments, Priority::Immediate).timeout(Duration::from_secs(5));
    app.notifications.add(note, Instant::now());
}

fn option_meta_segments(typed: char, terminal: Option<&str>, macos: bool) -> Option<Vec<Segment>> {
    let chord = match typed {
        '\u{3c0}' => "alt+p",
        '\u{f8}' => "alt+o",
        _ => return None,
    };
    let dim = |text: String, bold: bool| Segment { text, tone: None, dim: true, bold };
    Some(if terminal.is_some() || !macos {
        vec![
            dim(format!("to use {chord}, set "), false),
            dim("Option as Meta".into(), true),
            dim(format!(" in {} preferences (\u{2318},)", terminal.unwrap_or("your terminal's")), false),
        ]
    } else {
        vec![dim(format!("to use {chord}, run /terminal-setup"), false)]
    })
}

#[cfg(test)]
mod option_meta_hint_tests {
    use super::option_meta_segments;

    fn text(segments: Option<Vec<super::Segment>>) -> Vec<(String, bool)> {
        segments.unwrap().into_iter().map(|segment| (segment.text, segment.bold)).collect()
    }

    #[test]
    fn named_terminal_gets_the_option_as_meta_setting() {
        assert_eq!(
            text(option_meta_segments('\u{3c0}', Some("iTerm2"), true)),
            [
                ("to use alt+p, set ".to_string(), false),
                ("Option as Meta".to_string(), true),
                (" in iTerm2 preferences (\u{2318},)".to_string(), false),
            ]
        );
    }

    #[test]
    fn unnamed_local_terminal_gets_terminal_setup() {
        assert_eq!(text(option_meta_segments('\u{f8}', None, true)), [("to use alt+o, run /terminal-setup".to_string(), false)]);
    }

    #[test]
    fn unnamed_remote_terminal_gets_the_generic_preferences() {
        assert_eq!(
            text(option_meta_segments('\u{f8}', None, false)),
            [
                ("to use alt+o, set ".to_string(), false),
                ("Option as Meta".to_string(), true),
                (" in your terminal's preferences (\u{2318},)".to_string(), false),
            ]
        );
    }

    #[test]
    fn other_characters_get_no_hint() {
        assert!(option_meta_segments('p', Some("iTerm2"), true).is_none());
        assert!(option_meta_segments('\u{e9}', None, true).is_none());
    }
}
