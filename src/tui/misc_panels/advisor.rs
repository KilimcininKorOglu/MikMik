use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;
use std::cell::Cell;
use std::path::Path;

use super::{head, wrap, wrapped};
use crate::tui::markdown::Theme;

const OPTIONS: [Option<&str>; 4] = [Some("fable"), Some("opus"), Some("sonnet"), None];

fn label(option: Option<&str>) -> String {
    match option {
        Some(alias) => crate::advisor::label(alias),
        None => "No advisor".to_string(),
    }
}

pub(in crate::tui) enum Outcome {
    Stay,
    Cancel,
    Choose(usize),
}

pub(in crate::tui) struct Advisor {
    current: Option<usize>,
    focus: usize,
    unsupported_main: Option<String>,
    visible: Cell<bool>,
    compact: Cell<bool>,
}

impl Advisor {
    pub fn new(value: Option<&Value>) -> Self {
        let model = value.and_then(Value::as_str).map(str::trim).filter(|value| !value.is_empty());
        let current = match model {
            None => Some(3),
            Some(model) => {
                let model = crate::config::normalize_model(model);
                OPTIONS.iter().position(|alias| {
                    alias.is_some_and(|alias| crate::config::normalize_model(alias) == model)
                })
            }
        };
        Self { current, focus: current.unwrap_or(0), unsupported_main: None, visible: Cell::new(false), compact: Cell::new(false) }
    }

    pub fn for_main(mut self, main: &str) -> Self {
        self.unsupported_main = (!crate::advisor::supports(main)).then(|| crate::advisor::label(main));
        self
    }

    pub fn key(&mut self, key: KeyEvent) -> Outcome {
        match key.code {
            KeyCode::Esc => Outcome::Cancel,
            KeyCode::Up => { self.focus = (self.focus + OPTIONS.len() - 1) % OPTIONS.len(); self.visible.set(false); Outcome::Stay }
            KeyCode::Down => { self.focus = (self.focus + 1) % OPTIONS.len(); self.visible.set(false); Outcome::Stay }
            KeyCode::Enter if self.visible.get() => Outcome::Choose(self.focus),
            KeyCode::Char(ch @ '1'..='4') if key.modifiers == KeyModifiers::NONE && self.visible.get() && (!self.compact.get() || ch as usize - '1' as usize == self.focus) => Outcome::Choose(ch as usize - '1' as usize),
            _ => Outcome::Stay,
        }
    }

    pub fn choice(index: usize) -> &'static str {
        OPTIONS[index].unwrap_or("off")
    }

    pub fn compact_lines(&self, width: usize, height: usize, theme: &Theme) -> Vec<Line<'static>> {
        self.compact.set(true);
        let text = format!("❯ {}. {}{}", self.focus + 1, label(OPTIONS[self.focus]), if self.current == Some(self.focus) { " ✔" } else { "" });
        let visible = height > 0 && width >= 6;
        let mut used = 0;
        let text: String = text.chars().take_while(|ch| {
            let next = bun_width::CharWidth::width(*ch).unwrap_or(0);
            if used + next > width { false } else { used += next; true }
        }).collect();
        self.visible.set(visible);
        if visible { vec![Line::from(Span::styled(text, Style::default().fg(theme.suggestion)))] } else { Vec::new() }
    }
    pub fn is_compact(&self) -> bool { self.compact.get() }

    pub fn lines(&self, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        self.visible.set(true);
        self.compact.set(false);
        let accent = Style::default().fg(theme.suggestion);
        let dim = theme.dim_style();
        let success = Style::default().fg(theme.success);
        let inner = width.saturating_sub(4).max(1);
        let mut out = head(width, "Advisor", theme.suggestion);
        out[0] = Line::from("─".repeat(width));
        out[1] = Line::from(vec![Span::raw("  "), Span::styled("Advisor", Style::default().add_modifier(Modifier::BOLD))]);
        out.push(Line::from(vec![Span::raw("  "), Span::styled("experimental", dim)]));
        out.push(Line::default());
        wrapped(&mut out, "  ", "When MikMik needs stronger judgment — a complex decision, an ambiguous failure, a problem it's circling without progress — it escalates to the advisor model for guidance, then resumes. The advisor runs server-side and uses additional tokens.", inner, Style::default());
        out.push(Line::default());
        if let Some(main) = &self.unsupported_main {
            wrapped(&mut out, "  ", &format!("The current main model ({main}) does not support the advisor."), inner, Style::default().fg(theme.warning));
            out.push(Line::default());
        }
        for (index, option) in OPTIONS.into_iter().enumerate() {
            let selected = self.current == Some(index);
            let focused = self.focus == index;
            out.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(if focused { "❯" } else { " " }, accent),
                Span::raw(" "),
                Span::styled(format!("{}. ", index + 1), dim),
                Span::styled(label(option), if selected { success } else if focused { accent } else { Style::default() }),
                Span::styled(if selected { " ✔" } else { "" }, success),
            ]));
        }
        out.push(Line::default());
        let text = "Recommended setup: Sonnet as the main model with Opus as the advisor. For certain workloads this gives near-Opus performance with reduced token usage.";
        for (index, row) in wrap(text, inner).into_iter().enumerate() {
            if index == 0 && row.starts_with("Recommended setup: ") {
                out.push(Line::from(vec![Span::raw("  "), Span::styled("Recommended setup: ", accent), Span::raw(row[19..].to_string())]));
            } else {
                out.push(Line::from(vec![Span::raw("  "), Span::raw(row)]));
            }
        }
        out.push(Line::default());
        wrapped(&mut out, "  ", "Learn more: https://claude.com/blog/the-advisor-strategy", inner, dim);
        out.push(Line::default());
        out.push(super::guide("↑/↓ to navigate · enter to select · esc to cancel", crate::tui::dialog_guide::Escape::Cancel, theme));
        out
    }
}

#[derive(Default)]
struct RawSettings(indexmap::IndexMap<String, Box<serde_json::value::RawValue>>);

impl<'de> serde::Deserialize<'de> for RawSettings {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = RawSettings;
            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a settings object without duplicate keys")
            }
            fn visit_map<M: serde::de::MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
                let mut values = indexmap::IndexMap::new();
                while let Some((key, value)) = map.next_entry::<String, Box<serde_json::value::RawValue>>()? {
                    if values.contains_key(&key) {
                        return Err(serde::de::Error::custom(format!("duplicate settings key: {key}")));
                    }
                    values.insert(key, value);
                }
                Ok(RawSettings(values))
            }
        }
        deserializer.deserialize_map(Visitor)
    }
}

fn read_settings<T: serde::de::DeserializeOwned + Default>(path: &Path, writable: bool) -> anyhow::Result<T> {
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Default::default()),
        Err(error) => return Err(error.into()),
        Ok(meta) if !meta.is_file() => anyhow::bail!("{} is not a regular settings file", path.display()),
        Ok(_) => {}
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(writable);
    #[cfg(unix)]
    {
        use crate::platform::OpenOptionsExt;
        options.custom_flags(crate::platform::O_NOFOLLOW);
    }
    let file = options.open(path)?;
    Ok(serde_json::from_reader(file)?)
}

fn same_advisor(a: Option<&Value>, b: Option<&Value>) -> bool {
    let model = |value: Option<&Value>| value.and_then(Value::as_str).map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| crate::model::family_alias(value).unwrap_or(value).to_string());
    model(a) == model(b)
}
fn same_settings_path(a: &Path, b: &Path) -> bool {
    if a == b { return true; }
    if a.file_name() != b.file_name() { return false; }
    match (a.parent().and_then(|path| crate::platform::canonicalize(path).ok()),
           b.parent().and_then(|path| crate::platform::canonicalize(path).ok())) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

fn project_settings(user: &Path, cwd: &Path) -> anyhow::Result<serde_json::Map<String, Value>> {
    let path = cwd.join(".claude").join("settings.json");
    if same_settings_path(user, &path) { Ok(Default::default()) } else { read_settings(&path, false) }
}

fn save_at(user: &Path, cwd: &Path, value: Option<Value>) -> anyhow::Result<()> {
    let RawSettings(raw) = read_settings(user, true)?;
    let original = serde_json::to_string(&raw)?;
    let parsed: serde_json::Map<String, Value> = serde_json::from_str(&original)?;
    let mut object = schema_ordered(raw, &parsed)?;
    let project = project_settings(user, cwd)?;
    let local: serde_json::Map<String, Value> = read_settings(&crate::config::local_settings_file(cwd), false)?;
    if let Some(overridden) = local.get("advisorModel").or_else(|| project.get("advisorModel")) {
        if !same_advisor(Some(overridden), value.as_ref()) {
            anyhow::bail!("advisorModel is overridden by project settings");
        }
    }
    match &value {
        Some(value) => { object.insert("advisorModel".into(), serde_json::value::to_raw_value(value)?); }
        None => { object.shift_remove("advisorModel"); }
    }
    let text = serde_json::to_string_pretty(&object)?;
    crate::config::write_private_atomic(user, format!("{text}\n").as_bytes())?;
    let user_settings: serde_json::Map<String, Value> = read_settings(user, false)?;
    let project = project_settings(user, cwd)?;
    let local: serde_json::Map<String, Value> = read_settings(&crate::config::local_settings_file(cwd), false)?;
    let effective = local.get("advisorModel").or_else(|| project.get("advisorModel"))
        .or_else(|| user_settings.get("advisorModel"));
    if !same_advisor(effective, value.as_ref()) {
        anyhow::bail!("saved advisor is not the effective advisorModel");
    }
    Ok(())
}

fn schema_ordered(
    mut raw: indexmap::IndexMap<String, Box<serde_json::value::RawValue>>,
    parsed: &serde_json::Map<String, Value>,
) -> anyhow::Result<indexmap::IndexMap<String, Box<serde_json::value::RawValue>>> {
    let mut out = indexmap::IndexMap::new();
    for (key, value) in crate::config::settings_for_write(parsed.clone()) {
        let kept = raw.shift_remove(&key).filter(|_| parsed.get(&key) == Some(&value));
        let bytes = match kept {
            Some(bytes) => bytes,
            None => serde_json::value::to_raw_value(&value)?,
        };
        out.insert(key, bytes);
    }
    Ok(out)
}

pub(super) fn save(cwd: &Path, value: Option<Value>) -> anyhow::Result<()> {
    save_at(&crate::config::config_dir().join("settings.json"), cwd, value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;

    fn press(picker: &mut Advisor, code: KeyCode) -> Outcome {
        picker.key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn rows(picker: &Advisor) -> Vec<String> {
        super::super::render_rows(picker.lines(100, &Theme::for_name("dark")), 100)
    }

    #[test]
    fn wraps_pointer_without_moving_current_check_and_confirms() {
        let mut picker = Advisor::new(None);
        assert!(rows(&picker).iter().any(|row| row.contains("❯ 4. No advisor ✔")));
        assert!(matches!(press(&mut picker, KeyCode::Down), Outcome::Stay));
        let rows = rows(&picker);
        assert!(rows.iter().any(|row| row.contains("❯ 1. Fable 5.2")));
        assert!(rows.iter().any(|row| row.contains("  4. No advisor ✔")));
        assert!(matches!(press(&mut picker, KeyCode::Enter), Outcome::Choose(0)));
        assert_eq!(Advisor::choice(0), "fable");
    }

    #[test]
    fn effective_alias_and_cancel() {
        let value = Value::String("claude-opus-5-6".into());
        let mut picker = Advisor::new(Some(&value));
        assert!(rows(&picker).iter().any(|row| row.contains("❯ 2. Opus 5.6 ✔")));
        assert!(matches!(press(&mut picker, KeyCode::Esc), Outcome::Cancel));
    }

    struct TestDir(std::path::PathBuf);

    impl TestDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("advisor-test-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }

    #[test]
    fn saves_without_losing_other_settings() {
        let dir = TestDir::new();
        let user = dir.0.join("settings.json");
        std::fs::write(&user, r#"{"nested":{"keep":true},"other":[1,2]}"#).unwrap();
        save_at(&user, &dir.0, Some(Value::String("fable".into()))).unwrap();
        let saved: Value = serde_json::from_slice(&std::fs::read(&user).unwrap()).unwrap();
        assert_eq!(saved, serde_json::json!({"nested":{"keep":true},"other":[1,2],"advisorModel":"fable"}));
        assert_eq!(Advisor::choice(3), "off");
        save_at(&user, &dir.0, None).unwrap();
        let saved: Value = serde_json::from_slice(&std::fs::read(&user).unwrap()).unwrap();
        assert_eq!(saved, serde_json::json!({"nested":{"keep":true},"other":[1,2]}));
    }

    #[test]
    fn preserves_large_numbers_and_nested_raw_values() {
        let dir = TestDir::new();
        let user = dir.0.join("settings.json");
        let raw = r#"{"big":18446744073709551617,"nested":{"n":-18446744073709551619,"decimal":0.12345678901234567890123456789}}"#;
        std::fs::write(&user, raw).unwrap();
        save_at(&user, &dir.0, Some(Value::String("fable".into()))).unwrap();
        let saved = std::fs::read_to_string(user).unwrap();
        assert!(saved.contains("18446744073709551617"));
        assert!(saved.contains(r#"{"n":-18446744073709551619,"decimal":0.12345678901234567890123456789}"#));
    }

    #[test]
    fn rejects_invalid_and_unwritable_settings_without_replacement() {
        let dir = TestDir::new();
        let user = dir.0.join("settings.json");
        for content in ["{broken", "[]", "null", r#"{"keep":1,"keep":2}"#, r#"{"other":1e400}"#, r#"{"advisorModel":1e400}"#] {
            std::fs::write(&user, content).unwrap();
            assert!(save_at(&user, &dir.0, None).is_err());
            assert_eq!(std::fs::read_to_string(&user).unwrap(), content);
        }
        let deeply_nested = format!("{{\"other\":{}0{}}}", "[".repeat(140), "]".repeat(140));
        std::fs::write(&user, &deeply_nested).unwrap();
        assert!(save_at(&user, &dir.0, None).is_err());
        assert_eq!(std::fs::read_to_string(&user).unwrap(), deeply_nested);
        let blocked = dir.0.join("not-a-directory");
        std::fs::write(&blocked, "keep").unwrap();
        assert!(save_at(&blocked.join("settings.json"), &dir.0, None).is_err());
        assert_eq!(std::fs::read_to_string(blocked).unwrap(), "keep");
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinked_user_settings() {
        let dir = TestDir::new();
        let target = dir.0.join("target");
        let user = dir.0.join("settings.json");
        std::fs::write(&target, r#"{"keep":1}"#).unwrap();
        crate::platform::symlink(&target, &user).unwrap();
        assert!(save_at(&user, &dir.0, None).is_err());
        assert!(std::fs::symlink_metadata(user).unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read_to_string(target).unwrap(), r#"{"keep":1}"#);
    }

    #[test]
    fn project_and_local_overrides_cannot_cause_false_success() {
        let dir = TestDir::new();
        let user = dir.0.join("settings.json");
        std::fs::write(&user, r#"{"keep":1}"#).unwrap();
        let project = dir.0.join(".claude");
        std::fs::create_dir(&project).unwrap();
        std::fs::write(project.join("settings.json"), r#"{"advisorModel":"opus"}"#).unwrap();
        assert!(save_at(&user, &dir.0, Some(Value::String("fable".into()))).is_err());
        assert_eq!(std::fs::read_to_string(&user).unwrap(), r#"{"keep":1}"#);
        std::fs::write(project.join("settings.local.json"), r#"{"advisorModel":null}"#).unwrap();
        assert!(save_at(&user, &dir.0, Some(Value::String("fable".into()))).is_err());
        save_at(&user, &dir.0, None).unwrap();
        let saved: Value = serde_json::from_slice(&std::fs::read(user).unwrap()).unwrap();
        assert!(saved.get("advisorModel").is_none());
        assert_eq!(saved["keep"], 1);
    }

    #[test]
    fn project_override_compares_the_model_sent_in_advisor_tool() {
        let dir = TestDir::new();
        let user = dir.0.join("settings.json");
        let project = dir.0.join(".claude");
        std::fs::create_dir(&project).unwrap();
        std::fs::write(&user, r#"{"keep":1}"#).unwrap();
        std::fs::write(project.join("settings.json"), r#"{"advisorModel":"claude-opus-5-6[1m]"}"#).unwrap();
        assert!(save_at(&user, &dir.0, Some(Value::String("opus".into()))).is_err());
        assert_eq!(std::fs::read_to_string(&user).unwrap(), r#"{"keep":1}"#);
        std::fs::write(project.join("settings.json"), r#"{"advisorModel":"claude-opus-5-6"}"#).unwrap();
        save_at(&user, &dir.0, Some(Value::String("opus".into()))).unwrap();
    }

    #[test]
    fn user_settings_are_not_their_own_project_override() {
        let dir = TestDir::new();
        let folder = dir.0.join(".claude");
        std::fs::create_dir(&folder).unwrap();
        let user = folder.join("settings.json");
        std::fs::write(&user, r#"{"advisorModel":"opus","keep":1}"#).unwrap();
        save_at(&user, &dir.0, Some(Value::String("fable".into()))).unwrap();
        let saved: Value = serde_json::from_slice(&std::fs::read(&user).unwrap()).unwrap();
        assert_eq!(saved, serde_json::json!({"advisorModel":"fable","keep":1}));
        #[cfg(unix)]
        {
            let alias = dir.0.join("alias");
            crate::platform::symlink(&folder, &alias).unwrap();
            save_at(&alias.join("settings.json"), &dir.0, None).unwrap();
            let saved: Value = serde_json::from_slice(&std::fs::read(user).unwrap()).unwrap();
            assert_eq!(saved, serde_json::json!({"keep":1}));
        }
    }

    #[test]
    fn burst_navigation_and_resize_repaint_before_confirmation() {
        use crossterm::event::Event;
        let mut picker = Advisor::new(None);
        let theme = Theme::for_name("dark");
        picker.compact_lines(80, 1, &theme);
        let down = KeyEvent::new(KeyCode::Down, KeyModifiers::NONE);
        let event = Event::Key(down);
        assert!(matches!(picker.key(down), Outcome::Stay));
        assert!(crate::tui::advisor_redraw_after_event(true, true, &event));
        picker.compact_lines(80, 1, &theme);
        assert!(matches!(press(&mut picker, KeyCode::Enter), Outcome::Choose(0)));
        let resize = Event::Resize(80, 2);
        assert!(crate::tui::advisor_redraw_after_event(true, true, &resize));
        picker.compact_lines(80, 0, &theme);
        assert!(matches!(press(&mut picker, KeyCode::Enter), Outcome::Stay));
    }

    #[test]
    fn dismissing_notice_repaints_before_next_enter() {
        let mut picker = Advisor::new(None);
        let theme = Theme::for_name("dark");
        picker.compact_lines(80, 1, &theme);
        assert!(crate::tui::advisor_needs_repaint(true, true, true, false, false));
        assert!(!crate::tui::advisor_needs_repaint(true, true, true, true, false));
        assert!(!crate::tui::advisor_needs_repaint(true, false, true, false, false));
        picker.compact_lines(80, 0, &theme);
        assert!(matches!(press(&mut picker, KeyCode::Enter), Outcome::Stay));
        picker.compact_lines(80, 1, &theme);
        assert!(matches!(press(&mut picker, KeyCode::Enter), Outcome::Choose(3)));
    }

    #[test]
    fn compact_picker_never_commits_an_invisible_row() {
        let mut picker = Advisor::new(None);
        let theme = Theme::for_name("dark");
        assert!(picker.compact_lines(80, 0, &theme).is_empty());
        assert!(matches!(press(&mut picker, KeyCode::Enter), Outcome::Stay));
        assert!(picker.compact_lines(5, 1, &theme).is_empty());
        assert!(matches!(press(&mut picker, KeyCode::Enter), Outcome::Stay));
        let minimal = super::super::render_rows(picker.compact_lines(6, 1, &theme), 6);
        assert!(minimal[0].contains("❯ 4. N"));
        assert!(picker.is_compact());
        let short = super::super::render_rows(picker.compact_lines(12, 1, &theme), 12);
        assert!(short[0].contains("❯ 4. No adv"));
        for modifier in [KeyModifiers::ALT, KeyModifiers::CONTROL] {
            assert!(matches!(picker.key(KeyEvent::new(KeyCode::Char('4'), modifier)), Outcome::Stay));
        }
        let rows = super::super::render_rows(picker.compact_lines(80, 1, &theme), 80);
        assert!(rows[0].contains("❯ 4. No advisor"));
        assert!(matches!(press(&mut picker, KeyCode::Char('1')), Outcome::Stay));
        assert!(matches!(press(&mut picker, KeyCode::Down), Outcome::Stay));
        assert!(matches!(press(&mut picker, KeyCode::Enter), Outcome::Stay));
        let rows = super::super::render_rows(picker.compact_lines(80, 1, &theme), 80);
        assert!(rows[0].contains("❯ 1. Fable 5.2"));
        assert!(matches!(press(&mut picker, KeyCode::Enter), Outcome::Choose(0)));
        assert!(matches!(press(&mut picker, KeyCode::Esc), Outcome::Cancel));
    }
}
