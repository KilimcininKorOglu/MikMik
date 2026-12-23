use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use tokio::task::JoinHandle;

use super::markdown::{ansi_color, color, Theme};
use super::misc_panels::{hint, wrap, MiscPanel};
use super::notifications::{Notification, Priority, Segment, Tone};
use super::{memory_panel, App, UiItem};
use crate::fast_mode::{self, NoticeColor, Tag};
use crate::model_switch::{self, Decision, Verdict};

pub(super) enum Dialog {
    Waiting { enable: Option<bool>, task: tokio::task::JoinHandle<()> },
    Picker(Picker),
    Vetting { picker: Option<Picker>, vet: Vet },
    Workspace { enable: bool, from_key: Option<bool>, task: JoinHandle<crate::cloud_viewer::Control> },
}

pub(super) struct Vet {
    target: Option<String>,
    from: String,
    revalidating: bool,
    carried: Vec<String>,
    task: JoinHandle<Verdict>,
    queued: Vec<bool>,
}

pub(super) struct Picker {
    was_on: bool,
    on: bool,
    unavailable: Option<String>,
    from_key: bool,
}

impl Picker {
    fn new(unavailable: Option<String>, from_key: bool, model: &str) -> Self {
        let was_on = unavailable.is_none() && fast_mode::active(model);
        Self { was_on, on: was_on, unavailable, from_key }
    }
}

pub(super) fn accent(theme: &str) -> Color {
    match crate::system_theme::resolve(theme) {
        "light-ansi" => ansi_color("red"),
        "dark-ansi" => ansi_color("redBright"),
        "light" | "light-daltonized" => color(255, 106, 0),
        _ => color(255, 120, 20),
    }
}

pub(super) fn open(app: &mut App, args: &str) {
    if !fast_mode::available() {
        let text = fast_mode::unavailable_text(fast_mode::Ask::default()).unwrap_or_else(|| "Fast mode is not available".into());
        memory_panel::record_local(app, "fast", &text);
        app.items.push(UiItem::CommandResult(text));
        return;
    }
    let enable = match args.trim().to_lowercase().as_str() {
        "on" => Some(true),
        "off" => Some(false),
        _ => None,
    };
    let session = crate::startup_fetch::Session {
        print: false,
        claude_ai: app.rt.api.claude_ai_login(),
        api_key: app.rt.api.api_key(),
    };
    let task = tokio::spawn(async move { fast_mode::prefetch_bounded(&session).await });
    app.misc_panel = Some(MiscPanel::Fast(Dialog::Waiting { enable, task }));
}

pub(super) fn open_from_key(app: &mut App) {
    let unavailable = fast_mode::unavailable_text(fast_mode::Ask::default());
    if !fast_mode::available() || unavailable.is_some() {
        return;
    }
    app.misc_panel = Some(MiscPanel::Fast(Dialog::Picker(Picker::new(unavailable, true, &app.model))));
    app.repin();
}

pub(super) fn service(app: &mut App) {
    service_config(app);
    let enable = match app.misc_panel.as_ref() {
        Some(MiscPanel::Fast(Dialog::Vetting { vet, .. })) if vet.task.is_finished() => None,
        Some(MiscPanel::Fast(Dialog::Waiting { task, enable })) if task.is_finished() => Some(*enable),
        Some(MiscPanel::Fast(Dialog::Workspace { task, .. })) if task.is_finished() => return workspace_answered(app),
        _ => return,
    };
    let Some(enable) = enable else { return vetted(app) };
    if let (Some(on), true) = (enable, app.remote_attached()) {
        if !on || fast_mode::turn_on_refusal(true).is_none() {
            return to_workspace(app, on, None);
        }
    }
    match enable {
        Some(true) => {
            if let Some(refusal) = fast_mode::turn_on_refusal(true) {
                return close(app, refusal, false);
            }
            match vet(app) {
                Some(vet) => app.misc_panel = Some(MiscPanel::Fast(Dialog::Vetting { picker: None, vet })),
                None => {
                    let text = turn_on(app, &[]);
                    close(app, text, false);
                }
            }
        }
        Some(false) => {
            let text = fast_mode::apply(false, true, &app.model).text(&fast_mode::glyph_sgr(&app.theme_name));
            close(app, text, false);
        }
        None => {
            let unavailable = fast_mode::unavailable_text(fast_mode::Ask::default());
            app.misc_panel = Some(MiscPanel::Fast(Dialog::Picker(Picker::new(unavailable, false, &app.model))));
            app.repin();
        }
    }
}

fn turn_on(app: &mut App, messages: &[String]) -> String {
    let applied = fast_mode::apply(true, true, &app.model);
    if let Some(target) = &applied.promote {
        promote(app, target);
    }
    if let Some(text) = applied.deprecation() {
        app.notifications.add(super::notifications::opus48_fast_mode_deprecation(text), std::time::Instant::now());
    }
    let mut text = applied.text(&fast_mode::glyph_sgr(&app.theme_name));
    for message in messages {
        text.push('\n');
        text.push_str(&model_switch::hook_text(message));
    }
    text
}

fn vet(app: &App) -> Option<Vet> {
    let target = fast_mode::promotion(&app.model)?;
    ask(app, target, false, Vec::new())
}

fn ask(app: &App, target: Option<String>, revalidating: bool, carried: Vec<String>) -> Option<Vet> {
    if app.remote_attached() || !model_switch::asked(&app.rt) {
        return None;
    }
    let resolved = target.clone().unwrap_or_else(crate::agent::default_model);
    let asks = app.switch_asks(target.as_ref().map(|_| PROMOTED), &resolved, "command");
    if asks.is_empty() {
        return None;
    }
    let task = tokio::spawn(model_switch::ask(app.rt.hooks.clone(), asks));
    Some(Vet { target, from: app.session_model(), revalidating, carried, task, queued: Vec::new() })
}

enum Vetted {
    Through(Option<String>, Vec<String>),
    Refused(String),
    Failed(String),
    Again(Vet),
}

fn settle(app: &App, vet: Vet, then: &str) -> Vetted {
    let Vet { target, from, revalidating, mut carried, task, .. } = vet;
    let mut verdict = match futures_util::FutureExt::now_or_never(task) {
        Some(Ok(verdict)) => verdict,
        Some(Err(error)) => return Vetted::Failed(error.to_string()),
        None => return Vetted::Failed("the check ended without an answer".into()),
    };
    carried.append(&mut verdict.messages);
    let moved = !matches!(verdict.decision, Decision::Block(_)) && app.session_model() != from;
    if moved && !revalidating {
        return match ask(app, target.clone(), true, carried.clone()) {
            Some(again) => Vetted::Again(again),
            None => Vetted::Through(target, carried),
        };
    }
    if moved {
        verdict.decision = Decision::Block("the session model changed while a PreModelSwitch hook was running; pick again".into());
    }
    let resolved = target.clone().unwrap_or_else(crate::agent::default_model);
    let value = target.as_ref().map(|_| PROMOTED);
    match verdict.decision {
        Decision::Proceed => Vetted::Through(target, carried),
        Decision::Block(reason) => Vetted::Refused(model_switch::blocked_text(value, &resolved, &reason, &carried)),
        Decision::Ask(reason) => {
            let reason = format!("{} {then}", reason.as_deref().unwrap_or("confirmation required"));
            Vetted::Refused(model_switch::blocked_text(value, &resolved, &reason, &carried))
        }
    }
}

fn stale(app: &App, target: &Option<String>) -> bool {
    fast_mode::promotion(&app.model).is_some_and(|due| due != *target)
}

const STALE: &str = "Fast mode was not enabled: the model changed while PreModelSwitch hooks ran; try again";

fn vetted(app: &mut App) {
    let Some(MiscPanel::Fast(Dialog::Vetting { picker, vet })) = app.misc_panel.take() else { return };
    let outcome = settle(app, vet, "(use /model to switch, then /fast)");
    let (text, system) = match outcome {
        Vetted::Again(vet) => {
            app.misc_panel = Some(MiscPanel::Fast(Dialog::Vetting { picker, vet }));
            return;
        }
        Vetted::Through(target, _) if stale(app, &target) => (STALE.to_string(), false),
        Vetted::Through(_, messages) => (turn_on(app, &messages), false),
        Vetted::Refused(text) => (text, false),
        Vetted::Failed(_) if picker.is_some() => ("Fast mode was not changed: the PreModelSwitch check failed".to_string(), true),
        Vetted::Failed(error) => (model_switch::hook_text(&error), true),
    };
    match picker {
        Some(picker) => done(app, text, picker.from_key),
        None => close(app, text, system),
    }
}

fn service_config(app: &mut App) {
    if !app.config_fast.as_ref().is_some_and(|vet| vet.task.is_finished()) {
        return;
    }
    let Some(mut vet) = app.config_fast.take() else { return };
    let queued = std::mem::take(&mut vet.queued);
    let superseded = queued.contains(&true);
    match settle(app, vet, "(run /model to switch, then enable fast mode)") {
        Vetted::Again(mut again) => {
            again.queued = queued;
            app.config_fast = Some(again);
            return;
        }
        _ if superseded => {}
        Vetted::Through(target, _) if stale(app, &target) => config_refused(app, STALE.to_string()),
        Vetted::Through(_, messages) => {
            config_apply(app, true);
            if !messages.is_empty() {
                let text = messages.iter().map(|message| model_switch::hook_text(message)).collect::<Vec<_>>().join(" \u{b7} ");
                let note = Notification::text("config-change-note", text, None, Priority::Immediate);
                app.notifications.add(note, std::time::Instant::now());
            }
        }
        Vetted::Refused(text) => config_refused(app, text),
        Vetted::Failed(error) => config_refused(app, format!("Setting change failed: {}", model_switch::hook_text(&error))),
    }
    run_queued(app, queued);
    app.reload_panel_config();
}

fn run_queued(app: &mut App, mut queued: Vec<bool>) {
    while !queued.is_empty() {
        let on = queued.remove(0);
        if !on {
            config_apply(app, false);
            continue;
        }
        if queued.contains(&true) {
            continue;
        }
        match vet(app) {
            Some(mut next) => {
                next.queued = queued;
                app.config_fast = Some(next);
                return;
            }
            None => config_apply(app, true),
        }
    }
}

fn config_refused(app: &mut App, text: String) {
    let note = Notification::text("config-change-refused", text, Some(Tone::Warning), Priority::Immediate);
    app.notifications.add(note, std::time::Instant::now());
}

pub(super) fn key(app: &mut App, key: KeyEvent) {
    let Some(MiscPanel::Fast(dialog)) = app.misc_panel.as_mut() else { return };
    match dialog {
        Dialog::Waiting { enable, task } => {
            if key.code == KeyCode::Esc {
                task.abort();
                if enable.is_some() {
                    close(app, fast_mode::UNCHANGED.into(), true);
                } else {
                    app.misc_panel = None;
                    app.repin();
                }
            }
        }
        Dialog::Vetting { picker, vet } => {
            let interrupt = picker.is_some() && key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c');
            if key.code != KeyCode::Esc && !interrupt {
                return;
            }
            vet.task.abort();
            let from_key = picker.as_ref().map(|picker| picker.from_key);
            match from_key {
                Some(from_key) => done(app, fast_mode::UNCHANGED.into(), from_key),
                None => close(app, fast_mode::UNCHANGED.into(), true),
            }
        }
        // The worker answers on its own limit; nothing here cancels it.
        Dialog::Workspace { .. } => {}
        Dialog::Picker(picker) => match key.code {
            KeyCode::Esc => {
                let (was_on, unavailable, from_key) = (picker.was_on, picker.unavailable.is_some(), picker.from_key);
                let text = if unavailable {
                    if was_on {
                        fast_mode::apply(false, true, &app.model);
                    }
                    "Fast mode OFF".to_string()
                } else if was_on {
                    format!("{} Kept Fast mode ON", fast_mode::glyph_sgr(&app.theme_name))
                } else {
                    "Kept Fast mode OFF".to_string()
                };
                done(app, text, from_key);
            }
            KeyCode::Enter if picker.unavailable.is_none() => {
                let picker = Picker { unavailable: None, ..*picker };
                let from_key = picker.from_key;
                if app.remote_attached() {
                    return to_workspace(app, picker.on, Some(from_key));
                }
                if picker.on {
                    if let Some(vet) = vet(app) {
                        app.misc_panel = Some(MiscPanel::Fast(Dialog::Vetting { picker: Some(picker), vet }));
                        app.repin();
                        return;
                    }
                    let text = turn_on(app, &[]);
                    return done(app, text, from_key);
                }
                let applied = fast_mode::apply(false, true, &app.model);
                done(app, applied.text(&fast_mode::glyph_sgr(&app.theme_name)), from_key);
            }
            KeyCode::Char(' ') | KeyCode::Tab | KeyCode::BackTab | KeyCode::Up | KeyCode::Down if picker.unavailable.is_none() => {
                picker.on = !picker.on;
            }
            _ => {}
        },
    }
}

const PROMOTED: &str = "opus[1m]";

pub(super) fn promote(app: &mut App, target: &Option<String>) {
    let resolved = target.clone().unwrap_or_else(crate::agent::default_model);
    app.note_switch_source(target.as_ref().map(|_| PROMOTED), &resolved, "command");
    let previous = std::mem::replace(&mut app.model, resolved.clone());
    app.model_display_id = resolved.clone();
    app.model_choice = target.as_ref().map(|_| PROMOTED.to_string());
    crate::plan_model::set_setting(app.model_choice.as_deref());
    *app.rt.model.lock().unwrap() = resolved.clone();
    crate::tools::retarget(&mut app.tools, &app.rt, &previous, &resolved);
}

fn close(app: &mut App, text: String, system: bool) {
    app.misc_panel = None;
    memory_panel::record_local(app, "fast", &text);
    app.items.push(if system { UiItem::DialogResult(text) } else { UiItem::StyledResult(text, true) });
    app.repin();
}

fn done(app: &mut App, text: String, from_key: bool) {
    if !from_key {
        close(app, text, true);
        return;
    }
    app.misc_panel = None;
    let segment = Segment { text: crate::policy_helpers::strip_ansi(&text), tone: None, dim: false, bold: false };
    let note = Notification::segments("fast-mode-toggled", vec![segment], Priority::Immediate).timeout(std::time::Duration::from_secs(3));
    app.notifications.add(note, std::time::Instant::now());
    app.repin();
}

fn to_workspace(app: &mut App, enable: bool, from_key: Option<bool>) {
    let Some(viewer) = app.remote.as_mut() else { return };
    let mut settings = serde_json::json!({"fastMode": if enable { serde_json::Value::Bool(true) } else { serde_json::Value::Null }});
    if enable {
        let model = match fast_mode::promotion(&app.model) {
            None => app.model.clone(),
            Some(Some(opus)) => opus,
            Some(None) => crate::agent::default_model(),
        };
        settings["model"] = serde_json::Value::String(model);
    }
    let request = viewer.control(serde_json::json!({"subtype": "apply_flag_settings", "settings": settings}));
    app.misc_panel = Some(MiscPanel::Fast(Dialog::Workspace { enable, from_key, task: tokio::spawn(request) }));
    app.repin();
}

fn workspace_answered(app: &mut App) {
    let Some(MiscPanel::Fast(Dialog::Workspace { enable, from_key, task })) = app.misc_panel.take() else { return };
    let outcome = futures_util::FutureExt::now_or_never(task)
        .and_then(Result::ok)
        .unwrap_or_else(|| crate::cloud_viewer::Control::Refused("the request ended without an answer".into()));
    let text = workspace_text(&outcome, enable).unwrap_or_else(|| {
        if enable {
            turn_on(app, &[])
        } else {
            fast_mode::apply(false, true, &app.model).text(&fast_mode::glyph_sgr(&app.theme_name))
        }
    });
    match from_key {
        Some(from_key) => done(app, text, from_key),
        None => close(app, text, false),
    }
}

fn workspace_text(outcome: &crate::cloud_viewer::Control, enable: bool) -> Option<String> {
    let done = if enable { "turned on" } else { "turned off" };
    match outcome {
        crate::cloud_viewer::Control::Answered(_) => None,
        crate::cloud_viewer::Control::TimedOut(_) => Some(format!("No response from the workspace \u{2014} fast mode may still have been {done} there")),
        crate::cloud_viewer::Control::Refused(reason) => Some(format!("Fast mode wasn't {done} in the workspace: {reason}")),
    }
}

pub(super) fn lines(dialog: &Dialog, width: usize, theme_name: &str, model: &str, theme: &Theme) -> Vec<Line<'static>> {
    let dim = theme.dim_style();
    let picker = match dialog {
        Dialog::Waiting { enable: Some(enable), .. } => {
            let action = if *enable { "Turning fast mode on\u{2026}" } else { "Turning fast mode off\u{2026}" };
            return vec![Line::from(Span::styled(format!("{action} (esc to cancel)"), dim))];
        }
        Dialog::Waiting { enable: None, .. } => return Vec::new(),
        Dialog::Vetting { picker: Some(_), .. } => {
            return vec![Line::from(Span::styled("Running PreModelSwitch hooks\u{2026} (esc to cancel)", dim))];
        }
        Dialog::Vetting { picker: None, .. } => {
            return vec![Line::from(Span::styled("Turning fast mode on\u{2026} (esc to cancel)", dim))];
        }
        Dialog::Picker(picker) => picker,
        Dialog::Workspace { enable, .. } => {
            let action = if *enable { "Turning fast mode on\u{2026}" } else { "Turning fast mode off\u{2026}" };
            return vec![Line::from(Span::styled(action, dim))];
        }
    };
    let accent = accent(theme_name);
    let inner = width.saturating_sub(4).max(1);
    let cooldown = fast_mode::cooldown();
    let glyph = if cooldown.is_some() {
        Span::styled(fast_mode::GLYPH, Style::default().fg(theme.border).add_modifier(Modifier::DIM))
    } else {
        Span::styled(fast_mode::GLYPH, Style::default().fg(accent).add_modifier(Modifier::BOLD))
    };
    let title = Style::default().add_modifier(Modifier::BOLD);
    let mut out = vec![
        Line::from(Span::styled("\u{2500}".repeat(width), Style::default().fg(accent))),
        Line::from(vec![
            Span::raw("  "),
            glyph,
            Span::styled(" Fast mode", title),
            Span::styled(if fast_mode::research_preview(model) { " (research preview)" } else { "" }, title),
        ]),
    ];
    let subtitle = format!("High-speed mode for {}. Draws from usage credits at a higher rate. Separate rate limits apply.", fast_mode::priced_display(model));
    for row in wrap(&subtitle, inner) {
        out.push(Line::from(vec![Span::raw("  "), Span::styled(row, dim)]));
    }
    out.push(Line::default());
    match &picker.unavailable {
        Some(reason) => {
            for row in wrap(reason, inner) {
                out.push(Line::from(vec![Span::raw("  "), Span::styled(row, Style::default().fg(theme.error))]));
            }
        }
        None => {
            let state = if picker.on {
                Span::styled("ON ", Style::default().fg(accent).add_modifier(Modifier::BOLD))
            } else {
                Span::raw("OFF")
            };
            out.push(Line::from(vec![
                Span::raw("    "),
                Span::styled("Fast mode", Style::default().add_modifier(Modifier::BOLD)),
                Span::raw("  "),
                state,
                Span::raw("  "),
                Span::styled(fast_mode::price_text(model), dim),
            ]));
            if let Some(cooldown) = cooldown {
                let lead = match cooldown.reason {
                    fast_mode::CooldownReason::Overloaded => "Fast mode overloaded and is temporarily unavailable",
                    fast_mode::CooldownReason::RateLimit => "You've hit your fast limit",
                };
                let left = fast_mode::duration_text(cooldown.reset_at_ms - chrono::Utc::now().timestamp_millis());
                out.push(Line::default());
                for row in wrap(&format!("{lead} \u{b7} resets in {left}"), inner) {
                    out.push(Line::from(vec![Span::raw("  "), Span::styled(row, Style::default().fg(theme.warning))]));
                }
            }
        }
    }
    out.push(Line::default());
    for row in wrap(&format!("Learn more: {}", fast_mode::DOCS_URL), inner) {
        out.push(Line::from(vec![Span::raw("  "), Span::styled(row, dim)]));
    }
    out.push(Line::default());
    out.push(hint(
        if picker.unavailable.is_some() { "esc to cancel" } else { "space to toggle \u{b7} enter to confirm \u{b7} esc to cancel" },
        theme,
    ));
    out
}

pub(super) fn prompt_tag(model: &str, theme_name: &str, theme: &Theme) -> Option<(Vec<Span<'static>>, usize)> {
    let tag = fast_mode::prompt_tag(model)?;
    let glyph = |cooling: bool| {
        if cooling {
            Span::styled(fast_mode::GLYPH, Style::default().fg(theme.border).add_modifier(Modifier::DIM))
        } else {
            Span::styled(fast_mode::GLYPH, Style::default().fg(accent(theme_name)))
        }
    };
    Some(match tag {
        Tag::Icon { cooling } => (vec![glyph(cooling)], 1),
        Tag::Hint { cooling } => (
            vec![glyph(cooling), Span::raw(" "), Span::styled("/fast", Style::reset().add_modifier(Modifier::DIM))],
            7,
        ),
    })
}

pub(super) fn rule_with_tag(width: usize, name: Option<&str>, style: Style, tag: Vec<Span<'static>>, tag_width: usize) -> Option<Line<'static>> {
    let name_width = name.map_or(0, |name| bun_width::width(name) + 2);
    let used = tag_width + 3 + name_width;
    if used > width {
        return None;
    }
    let mut spans = vec![Span::styled("\u{2500}".repeat(width - used), style), Span::styled(" ", style)];
    spans.extend(tag);
    spans.push(Span::styled(" ", style));
    if let Some(name) = name {
        spans.push(Span::styled(format!(" {name} \u{2500}"), style));
    } else {
        spans.push(Span::styled("\u{2500}", style));
    }
    Some(Line::from(spans))
}

pub(super) fn notice_slot(theme_name: &str, theme: &Theme) -> Option<(String, Style)> {
    let notice = fast_mode::notice()?;
    let fg = match notice.color {
        NoticeColor::FastMode => accent(theme_name),
        NoticeColor::Warning => theme.warning,
        NoticeColor::Error => theme.error,
    };
    Some((notice.text, Style::default().fg(fg)))
}

pub(super) fn config_row() -> Option<(String, bool)> {
    (fast_mode::available() && fast_mode::allowed())
        .then(|| (format!("Fast mode ({})", fast_mode::session_label()), fast_mode::session_on()))
}

pub(super) fn config_toggle(app: &mut App, on: bool) -> anyhow::Result<()> {
    if let Some(running) = app.config_fast.as_mut() {
        running.queued.push(on);
        return Ok(());
    }
    if on {
        if let Some(vet) = vet(app) {
            app.config_fast = Some(vet);
            return Ok(());
        }
    }
    config_apply(app, on);
    Ok(())
}

fn config_apply(app: &mut App, on: bool) {
    let applied = fast_mode::apply(on, true, &app.model);
    if on {
        if let Some(target) = &applied.promote {
            promote(app, target);
            record_change(app, "model", PROMOTED);
        }
    }
    record_change(app, "Fast mode", if on { "ON" } else { "OFF" });
}

fn record_change(app: &mut App, key: &str, value: &str) {
    if let Some(state) = app.panel.as_mut() {
        let label = format!("Set {key} to ");
        state.record_result(super::panel::ResultLine::new(vec![(label.as_str(), false), (value, true)]));
    }
}

#[cfg(test)]
mod tests {
    use crate::fast_mode;

    #[test]
    fn fast_picker_explains_credit_use_before_confirming() {
        let theme = super::Theme::for_name("dark");
        for (on, width, state) in [(false, 100, "OFF"), (true, 40, "ON")] {
            let picker = super::Picker { was_on: false, on, unavailable: None, from_key: false };
            let lines = super::lines(&super::Dialog::Picker(picker), width, "dark", "claude-opus-5-5", &theme);
            let rows: Vec<_> = lines.iter().map(ToString::to_string).collect();
            let notice = rows.iter().map(|row| row.trim()).collect::<Vec<_>>().join(" ");
            assert!(notice.contains("Draws from usage credits at a higher rate. Separate rate limits apply."), "{notice}");
            assert_eq!(notice.matches("usage credits").count(), 1);
            let label = format!("    Fast mode  {state} ");
            assert!(rows.iter().any(|row| row.starts_with(&label)), "{rows:?}");
        }
    }

    #[test]
    fn fast_mode_labels_name_a_model_with_the_tier_and_else_the_fallback() {
        assert!(fast_mode::model_supports("claude-opus-5"));
        let named = crate::model::display("claude-opus-5").expect("a catalog name");
        assert_eq!(fast_mode::label_for("claude-opus-5"), named);
        assert_ne!(named, fast_mode::model_display(), "the fallback is another model");
        assert!(!fast_mode::model_supports("claude-haiku-4-5"));
        assert_eq!(fast_mode::label_for("claude-haiku-4-5"), fast_mode::model_display());
    }

    #[test]
    fn a_workspace_that_does_not_apply_fast_mode_says_why() {
        use crate::cloud_viewer::Control;
        assert_eq!(
            super::workspace_text(&Control::Refused("not allowed by your organization".into()), true).as_deref(),
            Some("Fast mode wasn't turned on in the workspace: not allowed by your organization")
        );
        assert_eq!(
            super::workspace_text(&Control::TimedOut(String::new()), false).as_deref(),
            Some("No response from the workspace \u{2014} fast mode may still have been turned off there")
        );
        assert_eq!(super::workspace_text(&Control::Answered(serde_json::Value::Null), true), None);
    }
}
