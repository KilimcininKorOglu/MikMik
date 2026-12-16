use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use super::{markdown::Theme, option_list};
use std::time::{Duration, Instant};
use crate::spend_tags::{Choice, Menu};
use super::{App, UiItem};

const USAGE: &str = "Nothing changed. Use /tags, /tags clear, or /tags tag=value, and put quotes around a tag or value with a space.";
const UNCHANGED: &str = "Tags unchanged.";

pub(super) struct Picker {
    menu: Menu,
    required: bool,
    choices: Vec<(usize, Choice)>,
    search_at: Option<Instant>,
    prefix: String,
    cursor: usize,
}

fn finish(app: &mut App, text: String) {
    app.tags = None;
    super::memory_panel::record_local(app, "tags", &text);
    if matches!(app.items.last(), Some(UiItem::User(prompt)) if prompt.text.split_whitespace().next() == Some("/tags")) {
        app.items.pop();
    }
    app.items.push(UiItem::SystemNotice(text));
    app.repin();
}

fn assignment(args: &str) -> Option<(String, String)> {
    let words = shlex::split(args)?;
    let [word] = words.as_slice() else { return None };
    let (key, value) = word.split_once('=')?;
    (!key.is_empty() && !value.is_empty()).then(|| (key.to_owned(), value.to_owned()))
}

fn find_value<'a>(choices: &'a [Choice], key: &str, value: &str) -> Result<&'a Choice, String> {
    if let Some(choice) = choices.iter().find(|c| c.value == value) { return Ok(choice); }
    let mut matches = choices.iter().filter(|c| c.value.eq_ignore_ascii_case(value));
    let Some(choice) = matches.next() else { return Err(format!("\"{value}\" isn't a value of {key}, so nothing changed. Run /tags to search its values.")); };
    if matches.next().is_some() { return Err(format!("Some values of {key} differ only by case, so nothing changed. Write the value in its exact case, or run /tags to pick it.")); }
    Ok(choice)
}

async fn run(session: &str, args: &str) -> Result<Picker, String> {
    if args == "clear" { return Err(Menu::clear(session).await?); }
    let mut menu = Menu::open(session).await?;
    if args.is_empty() {
        return Picker::load(menu, false).await.map_err(String::from);
    }
    let (name, value) = assignment(args).ok_or(USAGE)?;
    let Some(index) = menu.keys.iter().position(|k| k.name.eq_ignore_ascii_case(&name)) else {
        let names = menu.keys.iter().map(|k| k.name.as_str()).collect::<Vec<_>>().join(", ");
        return Err(format!("There isn't a tag called \"{name}\", so nothing changed. Your organization allows: {names}."));
    };
    let key = &menu.keys[index];
    let choices = menu.search(index, &value).await?;
    menu.choose(index, find_value(&choices, &key.name, &value)?)?;
    Err(menu.save(session)?)
}

pub(super) async fn open(app: &mut App, args: &str) {
    match run(&app.session_id, args).await {
        Ok(picker) => { app.tags = Some(picker); app.repin(); }
        Err(text) => finish(app, text),
    }
}

pub(super) async fn required(app: &mut App) -> bool {
    let Some(menu) = Menu::required(&app.session_id) else { return false };
    let name = menu.keys[0].name.clone();
    match Picker::load(menu, true).await {
        Ok(picker) if !picker.choices.is_empty() => {
            app.tags = Some(picker);
            app.repin();
            return true;
        }
        Ok(_) => app.push_notice(format!("{name} has no values yet. Sent without it.")),
        Err(_) => app.push_notice(format!("Couldn't list values for {name}. Sent without it. Run /tags to add it.")),
    }
    false
}

impl Picker {
    async fn load(menu: Menu, required: bool) -> Result<Self, &'static str> {
        let mut picker = Self { menu, required, choices: Vec::new(), search_at: None, prefix: String::new(), cursor: 0 };
        picker.search().await?;
        Ok(picker)
    }

    async fn search(&mut self) -> Result<(), &'static str> {
        let searches = (0..self.menu.keys.len()).map(|index| self.menu.search(index, &self.prefix));
        let groups = futures_util::future::try_join_all(searches).await?;
        self.show_results(groups);
        Ok(())
    }

    fn show_results(&mut self, groups: Vec<Vec<Choice>>) {
        self.choices.clear();
        let per_key = if self.prefix.is_empty() { 3 } else { usize::MAX };
        for (index, values) in groups.into_iter().enumerate() {
            self.choices.extend(values.into_iter().take(per_key).map(|choice| (index, choice)));
        }
        self.cursor = 0;
    }

    pub fn lines(&self, width: u16, rows: u16, theme: &Theme) -> Vec<Line<'static>> {
        let dim = theme.dim_style();
        let accent = Style::default().fg(theme.suggestion);
        let title = if self.required {
            format!("  Choose {} to send", self.menu.keys[0].name)
        } else {
            "  Choose a tag for this session".to_owned()
        };
        let mut lines = vec![
            Line::from("─".repeat(width.into())),
            Line::styled(title, Style::default().add_modifier(Modifier::BOLD)),
        ];
        if self.required {
            lines.push(Line::styled("  Your organization uses it to track costs.", dim));
        }
        lines.push(Line::default());
        let caret = Style::default().add_modifier(Modifier::REVERSED);
        let mut search = vec![Span::styled("  ⌕ ", accent)];
        if self.prefix.is_empty() {
            search.extend([Span::styled("S", caret), Span::styled("earch tags", dim)]);
        } else {
            search.extend([Span::raw(self.prefix.clone()), Span::styled(" ", caret)]);
        }
        lines.push(Line::from(search));

        // Each unfiltered group reserves a spacer, a heading and three values.
        let height = (self.menu.keys.len() * 5).saturating_sub(1).clamp(7, 15)
            .min(usize::from(rows).saturating_sub(lines.len() + 5).max(1));
        let footer = lines.len() + height + 2;
        if self.search_at.is_some() {
            lines.push(Line::styled("  Loading tags…", dim));
        } else if self.choices.is_empty() {
            lines.push(Line::styled(if self.prefix.is_empty() {
                "  Your organization's tags don't have any values yet. If you expected some, ask your admin.".to_owned()
            } else { format!("  No tags match \"{}\"", self.prefix) }, dim));
        } else {
            let group_start = |i: usize| i == 0 || self.choices[i - 1].0 != self.choices[i].0;
            let headers = |i| if group_start(i) { if self.required { 1 } else { 2 } } else { 0 };
            // The overflow counter's row is available when all choices fit.
            let count = self.choices.len();
            let fits = count <= height + 1 && count + (0..count).map(headers).sum::<usize>() <= height + 1;
            let window = height + usize::from(fits);
            let end = lines.len() + window;
            let mut first = self.cursor;
            let mut room = window - 1;
            while first > 0 && room > headers(first) {
                room -= 1 + headers(first);
                first -= 1;
            }
            let mut next = first;
            while next < self.choices.len() {
                let (key, choice) = &self.choices[next];
                let heading = if next == first { headers(next).min(room) } else { headers(next) };
                if lines.len() + heading >= end { break; }
                if heading == 2 || self.required && heading == 1 { lines.push(Line::default()); }
                if !self.required && heading > 0 {
                    lines.push(Line::styled(format!("  {}", self.menu.keys[*key].name), dim));
                }
                let selected = next == self.cursor;
                let marker = if selected { "❯" } else { " " };
                lines.push(Line::styled(format!("  {marker} {}", choice.value), if selected { accent } else { Style::default() }));
                next += 1;
            }
            if first > 0 || next < self.choices.len() {
                lines.push(option_list::menu_more_line(first, self.choices.len() - next, dim));
            }
        }
        lines.resize(footer, Line::default());
        let hint = match (self.required, self.choices.is_empty()) {
            (true, true) => "  esc to go back",
            (true, false) => "  ↑/↓ to navigate · enter to select · esc to go back",
            (false, true) => "  esc to cancel",
            (false, false) => "  ↑/↓ to navigate · enter to select · esc to cancel",
        };
        lines.push(Line::styled(hint, dim));
        lines
    }

    fn handle(&mut self, key: KeyEvent) -> Result<bool, &'static str> {
        let count = self.choices.len();
        match key.code {
            KeyCode::Up => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Down if count > 0 => self.cursor = (self.cursor + 1).min(count - 1),
            KeyCode::Esc => return Err(UNCHANGED),
            KeyCode::Enter => {
                if let Some((index, choice)) = self.choices.get(self.cursor) {
                    self.menu.choose(*index, choice)?;
                    return Ok(true);
                }
            }
            code => {
                match code {
                    KeyCode::Char(c) if !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => self.prefix.push(c),
                    KeyCode::Backspace if !self.prefix.is_empty() => { self.prefix.pop(); }
                    _ => return Ok(false),
                }
                self.choices.clear();
                self.cursor = 0;
                let at = Instant::now() + Duration::from_millis(150);
                self.search_at = Some(at);
                super::frame_clock::pass_at(at);
            }
        }
        Ok(false)
    }
}

pub(super) async fn poll(app: &mut App) {
    let Some(picker) = &mut app.tags else { return };
    let Some(at) = picker.search_at else { return };
    if Instant::now() < at {
        super::frame_clock::pass_at(at);
        return;
    }
    picker.search_at = None;
    if let Err(text) = picker.search().await {
        finish(app, text.into());
    }
}

pub(super) async fn key(app: &mut App, key: KeyEvent) {
    let Some(mut picker) = app.tags.take() else { return };
    match picker.handle(key) {
        Err(UNCHANGED) if picker.required => app.repin(),
        Err(text) => finish(app, text.into()),
        Ok(true) if picker.required => match picker.menu.save(&app.session_id) {
            Ok(text) => {
                app.push_notice(text.trim_end_matches(", from your next message."));
                Box::pin(app.submit()).await;
            }
            Err(text) => app.push_notice(text),
        },
        Ok(true) => finish(app, picker.menu.save(&app.session_id).unwrap_or_else(String::from)),
        Ok(false) => app.tags = Some(picker),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picker() -> Picker {
        let mut menu = Menu::default();
        for (i, name) in ["Team", "Budget"].into_iter().enumerate() {
            menu.keys.push(crate::spend_tags::Key {
                name: name.into(), key_id: uuid::Uuid::from_u128(i as u128 + 1), required_on_chats_and_sessions: false,
            });
        }
        Picker { menu, required: false, choices: Vec::new(), prefix: String::new(), cursor: 0, search_at: None }
    }

    fn values(n: usize) -> Vec<Choice> {
        (0..n).map(|i| Choice { value_id: uuid::Uuid::from_u128(i as u128), value: format!("Value {i}") }).collect()
    }

    #[test]
    fn empty_backspace_keeps_the_highlight_and_does_not_search() {
        let mut picker = picker();
        picker.show_results(vec![values(1), values(1)]);
        for code in [KeyCode::Down, KeyCode::Backspace] {
            picker.handle(KeyEvent::new(code, KeyModifiers::NONE)).unwrap();
        }
        assert!(picker.search_at.is_none());
        assert!(picker.handle(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)).unwrap());
        assert_eq!(picker.menu.picks[0].key_name, "Budget");
    }

    #[test]
    fn picker_limits_unfiltered_groups_and_stops_at_both_ends() {
        let mut picker = picker();
        picker.show_results(vec![values(6), values(6)]);
        picker.handle(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)).unwrap();
        assert_eq!(picker.cursor, 0);
        for _ in 0..8 {
            picker.handle(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)).unwrap();
        }
        assert!(picker.handle(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)).unwrap());
        let pick = &picker.menu.picks[0];
        assert_eq!((&*pick.key_name, &*pick.value), ("Budget", "Value 2"));
    }

    #[test]
    fn unfiltered_picker_uses_counter_row_for_last_visible_value() {
        let mut picker = picker();
        picker.show_results(vec![values(3), values(3)]);
        let lines = picker.lines(100, 32, &Theme::default());
        assert_eq!(lines[13].to_string(), "    Value 2");
        assert!(!lines.iter().any(|line| line.to_string().contains("more")));
    }

    #[tokio::test]
    async fn tag_selection_replaces_the_command_echo_with_a_session_notice() {
        let cwd = std::env::temp_dir().join(format!("tag-selection-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        let (mut app, _rx) = App::for_test(&cwd);
        app.items.push(UiItem::User("/tags Team=Ops".to_string().into()));
        finish(&mut app, "Team is now Ops, from your next message.".into());
        std::fs::remove_dir_all(&cwd).unwrap();
        assert!(matches!(app.items.last(), Some(UiItem::SystemNotice(text)) if text.starts_with("Team is now Ops")));
        assert!(!app.items.iter().any(|item| matches!(item, UiItem::User(prompt) if prompt.text.starts_with("/tags"))));
    }

    #[test]
    fn filtered_picker_scrolls_values_and_counts_hidden_choices_not_headings() {
        let mut picker = picker();
        picker.menu.keys.truncate(1);
        picker.prefix = "Val".into();
        picker.show_results(vec![values(14)]);
        let screen = |p: &Picker| p.lines(100, 32, &Theme::default()).into_iter().map(|line| line.to_string()).collect::<Vec<_>>();
        let top = screen(&picker);
        assert_eq!(&top[5..7], ["  Team", "  ❯ Value 0"]);
        assert_eq!(top[11], "    ↓ 9 more");
        picker.cursor = 7;
        let scrolled = screen(&picker);
        assert_eq!(&scrolled[10..12], ["  ❯ Value 7", "    ↑ 1 more  ↓ 6 more"]);
    }
    #[test]
    fn tags_accept_quoted_pairs_and_require_exact_case_on_collision() {
        assert_eq!(assignment("Team="), None);
        assert_eq!(assignment("\"Cost center\"=\"A B\""), Some(("Cost center".into(), "A B".into())));
        let values = ["Ops", "OPS"].map(|s| Choice {value:s.into(), value_id:uuid::Uuid::nil()});
        assert_eq!(find_value(&values, "Team", "ops").err().unwrap(), "Some values of Team differ only by case, so nothing changed. Write the value in its exact case, or run /tags to pick it.");
        assert_eq!(find_value(&values, "Team", "OPS").unwrap().value, "OPS");
    }
}
