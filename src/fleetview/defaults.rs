use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use bun_width::StringWidth;

use crate::tui::markdown::Theme;

#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub(super) struct Window {
    pub model: Option<String>,
    pub effort: Option<String>,
    pub fast: Option<bool>,
}

pub(super) struct Launch {
    pub model: Option<String>,
    pub effort: Option<String>,
}

pub(super) struct Resolved {
    pub model: String,
    pub effort: Option<String>,
    pub effort_overridden: bool,
    pub fast: Option<&'static str>,
    pub fast_blocked: Option<String>,
    pub ultracode: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Setting {
    Model,
    Effort,
    Fast,
}

pub(super) struct Picker {
    pub setting: Setting,
    pub options: Vec<(String, Option<String>)>,
    pub focus: usize,
}

pub(super) enum Typed {
    Applied(String),
    Picker(Picker),
    Refused(String),
}

const RESET: &str = "Reset to configured default";
const VISIBLE: usize = 8;

fn requested_id(model: &str) -> String {
    crate::agent::resolve_model_alias(model)
}

fn effort_of(id: &str, env: Option<&Option<String>>, asked: Option<String>, ultracode_asked: bool) -> String {
    match env {
        Some(Some(level)) => crate::model::clamp_effort(id, level),
        Some(None) => "high".to_string(),
        None => asked.map(|effort| if ultracode_asked { "xhigh".to_string() } else { effort }).or_else(|| settings_effort(id))
            .map_or_else(|| crate::model::default_effort(id), |level| crate::model::clamp_effort(id, &level)),
    }
}

pub(super) fn resolve(launch: &Launch, window: &Window) -> Resolved {
    let chosen = window.model.clone().or_else(|| launch.model.clone())
        .or_else(|| crate::env_registry::env_str("ANTHROPIC_MODEL").filter(|model| !model.is_empty()));
    let id = chosen.as_deref().map_or_else(crate::agent::default_model, requested_id);
    let model = chosen.as_deref().and_then(crate::plan_model::pair)
        .map_or_else(|| crate::prompt::model_display_name(&id), |pair| pair.label.to_string());
    let asked = window.effort.clone().or_else(|| launch.effort.clone());
    let ultracode_asked = asked.as_deref().is_some_and(|effort| effort.trim().eq_ignore_ascii_case("ultracode"));
    let env = crate::effort_command::env_override();
    let effort = crate::model::supports_effort(&id).then(|| effort_of(&id, env.as_ref(), asked, ultracode_asked));
    let (fast, fast_blocked) = fast_state(&id, &model, window.fast);
    let ultracode = (settings_ultracode() || ultracode_asked)
        && crate::tools::workflows_enabled()
        && crate::effort_command::ultracode_available(&id);
    Resolved { model, effort, effort_overridden: env.is_some(), fast, fast_blocked, ultracode }
}

fn settings_ultracode() -> bool {
    crate::config::merged_setting("ultracode") == Some(serde_json::Value::Bool(true))
}

fn settings_effort(id: &str) -> Option<String> {
    crate::model::effort::settings_level(id)
}

fn source_bool(source: &str, key: &str) -> Option<bool> {
    crate::config::setting_by_source(key).into_iter().rev().find(|(name, _)| name == source).and_then(|(_, value)| value.as_bool())
}

fn settings_fast(fast_mode: bool, flag: Option<bool>) -> bool {
    if !fast_mode {
        return false;
    }
    if crate::config::merged_setting("fastModePerSessionOptIn") != Some(serde_json::Value::Bool(true)) {
        return true;
    }
    if source_bool("policySettings", "fastModePerSessionOptIn") == Some(true) {
        return false;
    }
    flag.unwrap_or_else(|| source_bool("flagSettings", "fastMode") == Some(true))
}

fn fast_state(id: &str, model: &str, window: Option<bool>) -> (Option<&'static str>, Option<String>) {
    if !crate::fast_mode::available() {
        return (None, None);
    }
    let asked = match window {
        None => settings_fast(crate::config::merged_setting("fastMode") == Some(serde_json::Value::Bool(true)), None),
        Some(on) => settings_fast(source_bool("policySettings", "fastMode").unwrap_or(on), Some(on)),
    };
    let ask = crate::fast_mode::Ask { session_opt_in: window == Some(true), session_only: false };
    let on = asked && crate::fast_mode::model_supports(id) && crate::fast_mode::unavailable_reason(ask).is_none();
    let fast = if on { "on" } else { "off" };
    let blocked = match window {
        Some(wanted) if fast != if wanted { "on" } else { "off" } => Some(if !wanted {
            "Your organization's managed settings turn it on".to_string()
        } else if crate::fast_mode::model_supports(id) {
            match crate::fast_mode::unavailable_text(ask) {
                Some(reason) => reason,
                None => return (Some(fast), None),
            }
        } else {
            format!("{model} doesn't have fast mode")
        }),
        _ => None,
    };
    (Some(fast), blocked)
}

pub(super) fn header(resolved: &Resolved) -> String {
    let ultracode = if resolved.ultracode { " \u{b7} ultracode" } else { "" };
    match &resolved.effort {
        Some(effort) => format!("{} \u{b7} {effort} effort{ultracode}", resolved.model),
        None => format!("{}{ultracode}", resolved.model),
    }
}

pub(super) fn models() -> Vec<(String, Option<String>)> {
    let default = crate::agent::default_model();
    let display = crate::prompt::model_display_name(&default);
    let mut options: Vec<(String, Option<String>)> = crate::model::picker_rows(display.split(" (").next().unwrap_or(&display), &default, None)
        .into_iter()
        .filter(|row| !row.value.is_empty())
        .map(|row| (row.value, (!row.desc.is_empty()).then_some(row.desc)))
        .collect();
    options.push(("default".into(), Some(RESET.into())));
    options
}

pub(super) fn apply(launch: &Launch, window: &mut Window, setting: Setting, value: &str) -> String {
    let reset = value == "default";
    match setting {
        Setting::Model => {
            window.model = (!reset).then(|| value.to_string());
            if reset {
                format!("Model for new sessions reset to {}", resolve(launch, window).model)
            } else {
                format!("Model set to {value} for new sessions from this window (not saved)")
            }
        }
        Setting::Effort => {
            let level = if reset { None } else {
                match crate::effort_command::name(value) {
                    Some(crate::effort_command::Named::Level(level)) => Some(level.to_string()),
                    _ => None,
                }
            };
            window.effort = level.clone();
            let resolved = resolve(launch, window);
            match (level, resolved.effort) {
                (None, None) => "Effort for new sessions reset to the default".to_string(),
                (None, Some(now)) => format!("Effort for new sessions reset to {now}"),
                (Some(level), now) => {
                    let note = match now {
                        None => format!(" \u{b7} {} doesn't use an effort setting", resolved.model),
                        Some(now) if now == level => String::new(),
                        Some(now) if resolved.effort_overridden => format!(" \u{b7} CLAUDE_CODE_EFFORT_LEVEL sets it to {now}"),
                        Some(now) => format!(" \u{b7} {} runs at {now}", resolved.model),
                    };
                    format!("Effort set to {level} for new sessions from this window (not saved){note}")
                }
            }
        }
        Setting::Fast => {
            window.fast = (!reset).then(|| value == "on");
            let resolved = resolve(launch, window);
            if reset {
                format!("Fast mode for new sessions reset to {}", resolved.fast.unwrap_or("off"))
            } else {
                let tail = match resolved.fast_blocked {
                    Some(reason) => format!(". Not applied here: {reason}"),
                    None if value == "on" => ". It draws from usage credits at a higher rate.".to_string(),
                    None => String::new(),
                };
                format!("Fast mode {value} for new sessions from this window (not saved){tail}")
            }
        }
    }
}

fn picker(launch: &Launch, window: &Window, setting: Setting) -> Picker {
    let reset = ("default".to_string(), Some(RESET.to_string()));
    let resolved = resolve(launch, window);
    let (options, current): (Vec<(String, Option<String>)>, Option<String>) = match setting {
        Setting::Model => (models(), window.model.clone()),
        Setting::Effort => (
            crate::model::EFFORT_LEVELS.iter().map(|level| (level.to_string(), None)).chain([reset]).collect(),
            resolved.effort,
        ),
        Setting::Fast => (
            vec![("on".into(), None), ("off".into(), None), reset],
            Some(resolved.fast.unwrap_or("off").to_string()),
        ),
    };
    let focus = current.and_then(|current| options.iter().position(|(value, _)| *value == current)).unwrap_or(0);
    Picker { setting, options, focus }
}

pub(super) fn typed(launch: &Launch, window: &mut Window, query: &str, suggested: Option<&str>) -> Option<Typed> {
    let trimmed = query.trim();
    let body = trimmed.strip_prefix('/')?;
    let (name, rest) = match body.find(char::is_whitespace) {
        Some(at) => (&body[..at], body[at..].trim_start()),
        None => (body, ""),
    };
    match name.to_lowercase().as_str() {
        "effort" => {
            let arg = rest.trim();
            let lower = arg.to_lowercase();
            if lower == "default" || lower == "auto" {
                return Some(Typed::Applied(apply(launch, window, Setting::Effort, "default")));
            }
            if let Some(crate::effort_command::Named::Level(level)) = crate::effort_command::name(arg) {
                return Some(Typed::Applied(apply(launch, window, Setting::Effort, level)));
            }
            if arg.is_empty() {
                return Some(Typed::Picker(picker(launch, window, Setting::Effort)));
            }
            let mut words = arg.split_whitespace();
            let first = words.next().unwrap_or("").to_lowercase();
            let ultracode = first == "ultracode";
            Some(Typed::Refused(if ultracode && words.next().is_some_and(|word| word.eq_ignore_ascii_case("off")) {
                if !resolve(launch, window).ultracode {
                    "New sessions from this window don't start in ultracode".to_string()
                } else if settings_ultracode() {
                    "New sessions start in ultracode because ultracode is on in your settings".to_string()
                } else {
                    "Ultracode is on from --effort ultracode; /effort <level> turns it off".to_string()
                }
            } else if ultracode {
                "Ultracode can't be set for new sessions here. Start agent view with mikmik agents --effort ultracode, or run /effort ultracode in a session".to_string()
            } else {
                format!("Unknown effort '{arg}'. Use {}, or default", crate::model::EFFORT_LEVELS.join(", "))
            }))
        }
        "fast" => {
            let arg = rest.trim().to_lowercase();
            if !crate::fast_mode::available() {
                return Some(Typed::Refused(crate::fast_mode::unavailable_text(crate::fast_mode::Ask::default())
                    .unwrap_or_else(|| "Fast mode is not available".to_string())));
            }
            Some(match arg.as_str() {
                "default" | "on" | "off" => Typed::Applied(apply(launch, window, Setting::Fast, &arg)),
                "" => Typed::Picker(picker(launch, window, Setting::Fast)),
                _ => Typed::Refused(format!("Unknown /fast option '{arg}'. Use on, off, or default")),
            })
        }
        "model" => {
            let arg = trimmed[6..].trim();
            let wanted = arg.to_lowercase();
            let names: Vec<String> = models().into_iter().map(|(value, _)| value).collect();
            let exact = names.iter().find(|name| name.to_lowercase() == wanted);
            let prefixed: Vec<&String> = names.iter().filter(|name| name.to_lowercase().starts_with(&wanted)).collect();
            let picked = exact.or_else(|| (prefixed.len() == 1).then(|| prefixed[0])).cloned()
                .or_else(|| suggested.map(str::to_string));
            Some(match picked {
                Some(model) => Typed::Applied(apply(launch, window, Setting::Model, &model)),
                None if arg.is_empty() => Typed::Picker(picker(launch, window, Setting::Model)),
                None => Typed::Refused(format!("Unknown model '{arg}'. Type /model  to see options")),
            })
        }
        _ => None,
    }
}

pub(super) fn step(focus: usize, len: usize, key: &crossterm::event::KeyEvent) -> Option<usize> {
    use crossterm::event::{KeyCode, KeyModifiers};
    let last = len.saturating_sub(1);
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    let page = VISIBLE - 2;
    match key.code {
        KeyCode::Down => Some(last.min(focus + 1)),
        KeyCode::Char('n') if control => Some(last.min(focus + 1)),
        KeyCode::Up => Some(focus.saturating_sub(1)),
        KeyCode::Char('p') if control => Some(focus.saturating_sub(1)),
        KeyCode::Home => Some(0),
        KeyCode::End => Some(last),
        KeyCode::PageUp => Some(focus.saturating_sub(page)),
        KeyCode::PageDown => Some(last.min(focus + page)),
        _ => None,
    }
}

pub(super) fn window_rows(focus: usize, len: usize) -> (usize, usize) {
    if len <= VISIBLE {
        return (0, len);
    }
    let Some(start) = focus.checked_sub(3).filter(|start| *start > 0) else { return (0, VISIBLE - 1) };
    let end = start + VISIBLE - 2;
    if end >= len - 1 { (len - VISIBLE + 1, len) } else { (start, end) }
}

pub(super) fn picker_lines(picker: &Picker, width: usize, theme: Option<&Theme>) -> Vec<Line<'static>> {
    let dim = theme.map_or_else(|| Style::default().add_modifier(Modifier::DIM), Theme::dim_style);
    let accent = theme.map_or_else(Style::default, |theme| Style::default().fg(theme.suggestion));
    let inner = width.saturating_sub(4);
    let boxed = |spans: Vec<Span<'static>>| {
        let mut used = 0;
        let mut kept = Vec::new();
        for span in spans {
            let room = inner.saturating_sub(used);
            if room == 0 { break; }
            let text = super::truncate(span.content.as_ref(), room);
            used += text.width();
            kept.push(Span::styled(text, span.style));
        }
        let mut line = vec![Span::raw("│ ")];
        line.extend(kept);
        line.push(Span::raw(format!("{} │", " ".repeat(inner.saturating_sub(used)))));
        Line::from(line)
    };
    let title = match picker.setting {
        Setting::Model => "Model",
        Setting::Effort => "Effort",
        Setting::Fast => "Fast mode",
    };
    let (start, end) = window_rows(picker.focus, picker.options.len());
    let mut lines = vec![Line::from(format!("╭{}╮", "─".repeat(width.saturating_sub(2))))];
    lines.push(boxed(vec![Span::styled(title.to_string(), Style::default().add_modifier(Modifier::BOLD))]));
    lines.push(boxed(vec![Span::styled("for new sessions from this window \u{b7} not saved".to_string(), dim)]));
    if start > 0 {
        lines.push(boxed(vec![Span::styled(format!("  \u{2191} {start} more"), dim)]));
    }
    for (at, (value, description)) in picker.options.iter().enumerate().take(end).skip(start) {
        let focused = at == picker.focus;
        let mut spans = vec![
            if focused { Span::styled("\u{276f} ", accent) } else { Span::raw("  ") },
            Span::styled(value.clone(), if focused { accent } else { Style::default() }),
        ];
        if let Some(description) = description {
            spans.push(Span::styled(format!(" \u{b7} {description}"), dim));
        }
        lines.push(boxed(spans));
    }
    if end < picker.options.len() {
        lines.push(boxed(vec![Span::styled(format!("  \u{2193} {} more", picker.options.len() - end), dim)]));
    }
    lines.push(boxed(Vec::new()));
    let hints = [
        crate::keybindings::chord_hint(&["up", "down"], "navigate", false),
        crate::keybindings::chord_hint(&["enter"], "select", false),
        crate::keybindings::chord_hint(&["escape"], "close", false),
    ];
    lines.push(boxed(vec![Span::styled(hints.join(" \u{b7} "), dim)]));
    lines.push(Line::from(format!("╰{}╯", "─".repeat(width.saturating_sub(2)))));
    lines
}

const RELAUNCH: &str = "CLAUDE_CODE_AGENT_VIEW_RELAUNCH";

fn restored(raw: &str) -> Window {
    let Ok(mut window) = serde_json::from_str::<Window>(raw) else { return Window::default() };
    window.model = window.model.filter(|name| name != "default" && models().iter().any(|(choice, _)| choice == name));
    window.effort = window.effort.filter(|name| matches!(crate::effort_command::name(name),
        Some(crate::effort_command::Named::Level(level)) if name == level));
    window
}

pub(super) fn take_window() -> Window {
    let Ok(raw) = crate::runtime_env::var(RELAUNCH) else { return Window::default() };
    crate::runtime_env::remove_var(RELAUNCH);
    restored(&raw)
}

pub(super) fn relaunch(window: &Window) -> ! {
    crate::tui::login_dialog::carry_relaunch_env(RELAUNCH, serde_json::to_string(window).unwrap());
    crate::tui::login_dialog::relaunch();
}

pub(super) fn apply_flags(flags: &mut Vec<String>, window: &Window) {
    let mut set = |flag: &str, value: &str| {
        match flags.iter().position(|item| item == flag) {
            Some(at) if at + 1 < flags.len() => flags[at + 1] = value.to_string(),
            _ => {
                let after = flags.iter().position(|item| item == "--agent").map_or(flags.len(), |at| (at + 2).min(flags.len()));
                let after = if flag == "--effort" {
                    flags.iter().position(|item| item == "--model").map_or(after, |at| (at + 2).min(flags.len()))
                } else { after };
                flags.splice(after..after, [flag.to_string(), value.to_string()]);
            }
        }
    };
    if let Some(model) = &window.model {
        set("--model", model);
    }
    if let Some(effort) = &window.effort {
        set("--effort", effort);
    }
    if let Some(fast) = window.fast {
        flags.extend(["--fast-mode".to_string(), if fast { "on" } else { "off" }.to_string()]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn launch() -> Launch {
        Launch { model: Some("claude-haiku-4-5".into()), effort: None }
    }

    #[test]
    fn typed_effort_sets_resets_and_refuses() {
        let mut window = Window::default();
        let Some(Typed::Applied(hint)) = typed(&launch(), &mut window, "/effort MED", None) else { panic!("applied") };
        assert_eq!(window.effort.as_deref(), Some("medium"));
        assert!(hint.starts_with("Effort set to medium for new sessions from this window (not saved)"));
        let Some(Typed::Refused(hint)) = typed(&launch(), &mut window, "/effort loud", None) else { panic!("refused") };
        assert_eq!(hint, "Unknown effort 'loud'. Use low, medium, high, xhigh, max, or default");
        let Some(Typed::Refused(hint)) = typed(&launch(), &mut window, "/effort ultracode", None) else { panic!("refused") };
        assert!(hint.starts_with("Ultracode can't be set for new sessions here."));
        assert!(matches!(typed(&launch(), &mut window, "/effort auto", None), Some(Typed::Applied(_))));
        assert_eq!(window.effort, None);
        let Some(Typed::Picker(picker)) = typed(&launch(), &mut window, "/effort", None) else { panic!("picker") };
        assert_eq!(picker.options.last().map(|(value, _)| value.as_str()), Some("default"));
        assert!(typed(&launch(), &mut window, "fix /effort", None).is_none());
        assert!(typed(&launch(), &mut window, "/efforts", None).is_none());
    }

    #[test]
    fn typed_model_matches_exactly_by_a_unique_prefix_or_the_highlighted_row() {
        let mut window = Window::default();
        let Some(Typed::Applied(hint)) = typed(&launch(), &mut window, "/model HAIKU", None) else { panic!("applied") };
        assert_eq!(window.model.as_deref(), Some("haiku"));
        assert_eq!(hint, "Model set to haiku for new sessions from this window (not saved)");
        let Some(Typed::Refused(hint)) = typed(&launch(), &mut window, "/model nope", None) else { panic!("refused") };
        assert_eq!(hint, "Unknown model 'nope'. Type /model  to see options");
        assert!(matches!(typed(&launch(), &mut window, "/model default", None), Some(Typed::Applied(_))));
        assert_eq!(window.model, None);
        assert!(matches!(typed(&launch(), &mut window, "/model ", Some("opus")), Some(Typed::Applied(_))));
        assert_eq!(window.model.as_deref(), Some("opus"));
    }

    #[test]
    fn relaunched_window_dispatches_with_all_three_choices() {
        let window = Window { model: Some("haiku".into()), effort: Some("high".into()), fast: Some(false) };
        let mut flags = vec!["--model".to_owned(), "opus".to_owned()];
        apply_flags(&mut flags, &restored(&serde_json::to_string(&window).unwrap()));
        assert_eq!(flags, ["--model", "haiku", "--effort", "high", "--fast-mode", "off"]);
        assert_eq!(restored(r#"{"model":"--resume","effort":"unknown"}"#), Window::default());
    }

    #[test]
    fn window_choices_replace_the_dispatch_flags() {
        let mut flags: Vec<String> = ["--agent", "claude", "--model", "opus"].map(String::from).to_vec();
        apply_flags(&mut flags, &Window { model: Some("haiku".into()), effort: Some("low".into()), fast: Some(false) });
        assert_eq!(flags, ["--agent", "claude", "--model", "haiku", "--effort", "low", "--fast-mode", "off"]);
    }

    #[test]
    fn header_names_the_effort_then_ultracode() {
        let resolved = |effort: Option<&str>, ultracode| Resolved {
            model: "Opus 5.5".into(), effort: effort.map(str::to_string), effort_overridden: false, fast: None, fast_blocked: None, ultracode,
        };
        assert_eq!(header(&resolved(Some("xhigh"), true)), "Opus 5.5 \u{b7} xhigh effort \u{b7} ultracode");
        assert_eq!(header(&resolved(None, true)), "Opus 5.5 \u{b7} ultracode");
        assert_eq!(header(&resolved(Some("high"), false)), "Opus 5.5 \u{b7} high effort");
    }

    #[test]
    fn picker_window_scrolls_around_the_focus() {
        assert_eq!(window_rows(0, 6), (0, 6));
        assert_eq!(window_rows(2, 12), (0, 7));
        assert_eq!(window_rows(6, 12), (3, 9));
        assert_eq!(window_rows(11, 12), (5, 12));
        let picker = Picker { setting: Setting::Effort, options: vec![("low".into(), None), ("default".into(), Some(RESET.into()))], focus: 1 };
        let text: Vec<String> = picker_lines(&picker, 60, None).iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect()).collect();
        assert!(text[1].starts_with("│ Effort "));
        assert!(text[2].starts_with("│ for new sessions from this window · not saved"));
        assert!(text[4].starts_with("│ ❯ default · Reset to configured default"));
        assert!(text.iter().all(|line| line.width() == 60));
    }

    #[test]
    fn picker_keys_page_jump_and_clamp_at_both_ends() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let ctrl = |ch| KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL);
        assert_eq!(step(0, 20, &key(KeyCode::Up)), Some(0));
        assert_eq!(step(19, 20, &key(KeyCode::Down)), Some(19));
        assert_eq!(step(4, 20, &ctrl('n')), Some(5));
        assert_eq!(step(4, 20, &ctrl('p')), Some(3));
        assert_eq!(step(9, 20, &key(KeyCode::Home)), Some(0));
        assert_eq!(step(9, 20, &key(KeyCode::End)), Some(19));
        assert_eq!(step(9, 20, &key(KeyCode::PageUp)), Some(3));
        assert_eq!(step(2, 20, &key(KeyCode::PageUp)), Some(0));
        assert_eq!(step(9, 20, &key(KeyCode::PageDown)), Some(15));
        assert_eq!(step(17, 20, &key(KeyCode::PageDown)), Some(19));
        assert_eq!(step(0, 0, &key(KeyCode::End)), Some(0));
        assert_eq!(step(3, 20, &key(KeyCode::Char('j'))), None);
    }
}
