use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

pub(super) enum Hidden<'a> {
    ModelSource(String),
    Info(String),
    Company(String, Option<String>),
    Privacy(&'a crate::privacy_checkup::Due),
    GuestPass(usize, String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Shown {
    Auto,
    ModelSource,
    Info,
    Company,
    Privacy,
    GuestPass,
}

impl Hidden<'_> {
    fn kind(&self) -> Shown {
        match self {
            Hidden::ModelSource(_) => Shown::ModelSource,
            Hidden::Info(_) => Shown::Info,
            Hidden::Company(..) => Shown::Company,
            Hidden::Privacy(_) => Shown::Privacy,
            Hidden::GuestPass(..) => Shown::GuestPass,
        }
    }
}

fn active<'a>(model: &str, privacy: Option<&'a crate::privacy_checkup::Due>) -> Vec<Hidden<'a>> {
    let mut notices = Vec::new();
    if let Some(text) = super::model_source_notice(model) {
        notices.push(Hidden::ModelSource(text));
    }
    if let Some(text) = super::debug_notice() {
        notices.push(Hidden::Info(text));
    }
    if let Some(text) = super::tmux_session_notice() {
        notices.push(Hidden::Info(text));
    }
    if let Some(text) = crate::onboarding::powerup_banner() {
        notices.push(Hidden::Info(text.to_string()));
    }
    if let Some(text) = super::company_announcement() {
        let org = crate::config::read_global_root()
            .pointer("/oauthAccount/organizationName")
            .and_then(serde_json::Value::as_str)
            .filter(|name| !name.is_empty() && !crate::demo_mode::is_demo())
            .map(str::to_string);
        notices.push(Hidden::Company(text, org));
    }
    if let Some(pick) = privacy {
        notices.push(Hidden::Privacy(pick));
    }
    if let Some((tickets, text)) = super::guest_pass_nudge() {
        notices.push(Hidden::GuestPass(tickets, text));
    }
    notices
}

pub(super) fn push_left_out(
    lines: &mut Vec<Line<'static>>,
    shown: Shown,
    model: &str,
    privacy: Option<&crate::privacy_checkup::Due>,
    expanded: bool,
    width: u16,
    theme: &super::markdown::Theme,
) {
    let mut hidden = active(model, privacy);
    if let Some(at) = hidden.iter().position(|notice| notice.kind() == shown) {
        hidden.remove(at);
    }
    push(lines, &hidden, expanded, width, theme);
}

fn push(lines: &mut Vec<Line<'static>>, hidden: &[Hidden<'_>], expanded: bool, width: u16, theme: &super::markdown::Theme) {
    let dim = theme.dim_style();
    if expanded {
        let room = usize::from(width.saturating_sub(2)).max(1);
        for notice in hidden {
            lines.push(Line::from(""));
            for row in render(notice, room, theme.accent, dim) {
                let mut spans = vec![Span::raw("  ")];
                spans.extend(row);
                lines.push(Line::from(spans));
            }
        }
        return;
    }
    let Some(row) = super::notifications::slot_overflow_row(hidden.len()) else { return };
    let hint = format!("({} to expand)", super::transcript_key());
    if 2 + row.width() + 1 + hint.width() <= usize::from(width) {
        lines.push(Line::from(vec![Span::raw("  "), Span::styled(row, dim), Span::raw(" "), Span::styled(hint, dim)]));
    } else {
        lines.push(Line::from(vec![Span::raw("  "), Span::styled(row, dim)]));
        lines.push(Line::from(vec![Span::raw("  "), Span::styled(hint, dim)]));
    }
}

fn render(notice: &Hidden<'_>, room: usize, accent: Color, dim: Style) -> Vec<Vec<Span<'static>>> {
    match notice {
        Hidden::ModelSource(text) | Hidden::Info(text) => {
            super::wrap_words(text, room).into_iter().map(|row| vec![Span::styled(row, dim)]).collect()
        }
        Hidden::GuestPass(tickets, text) => {
            let mut spans = Vec::new();
            for _ in 0..*tickets {
                spans.push(Span::styled("[\u{273b}]", Style::default().fg(accent).add_modifier(Modifier::DIM)));
                spans.push(Span::styled(" ", dim));
            }
            spans.push(Span::styled(text.clone(), dim));
            vec![spans]
        }
        Hidden::Company(text, org) => {
            let mut rows: Vec<Vec<Span<'static>>> = Vec::new();
            if let Some(org) = org {
                rows.extend(super::wrap_words(&format!("Message from {org}:"), room).into_iter().map(|row| vec![Span::styled(row, dim)]));
            }
            rows.extend(text.split('\n').flat_map(|paragraph| super::wrap_words(paragraph, room)).map(|row| vec![Span::raw(row)]));
            rows
        }
        Hidden::Privacy(pick) => pick
            .text
            .split('\n')
            .flat_map(|paragraph| super::wrap_words(paragraph, room))
            .chain(std::iter::once(pick.url.clone()))
            .map(|row| vec![Span::raw(row)])
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::super::{App, UiItem};

    fn screen(app: &mut App) -> Vec<String> {
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 40)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        (0..buffer.area.height)
            .map(|y| (0..buffer.area.width).map(|x| buffer[(x, y)].symbol().to_string()).collect::<String>().trim_end().to_string())
            .collect()
    }

    #[test]
    fn a_hidden_startup_notice_is_counted_with_the_ctrl_o_hint_and_shown_in_the_transcript() {
        let cwd = crate::platform::canonicalize(&std::env::temp_dir()).unwrap().join(format!("hidden-notice-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        let (mut app, _events) = App::for_test(&cwd);
        app.fullscreen = true;
        if !app.items.iter().any(|item| matches!(item, UiItem::Banner)) {
            app.items.push(UiItem::Banner);
        }
        app.auto_notice = true;
        app.privacy_pick = Some(crate::privacy_checkup::Due {
            id: "c1".into(),
            event_id: "e1".into(),
            text: "Review your privacy settings".into(),
            url: "https://claude.ai/settings/privacy".into(),
            link_text: "Review".into(),
            ends_at: i64::MAX,
        });
        let key = super::super::transcript_key();
        let rows = screen(&mut app);
        let counter = format!("  1 more notice hidden ({key} to expand)");
        assert!(rows.iter().any(|row| *row == counter), "{}", rows.join("\n"));
        assert!(!rows.iter().any(|row| row.contains("Review your privacy settings")), "{}", rows.join("\n"));
        app.expand = true;
        let rows = screen(&mut app);
        let at = rows.iter().position(|row| row == "  Review your privacy settings").unwrap_or_else(|| panic!("{}", rows.join("\n")));
        assert_eq!(rows[at - 1], "");
        assert_eq!(rows[at + 1], "  https://claude.ai/settings/privacy");
        assert!(!rows.iter().any(|row| row.contains("more notice")), "{}", rows.join("\n"));
        let _ = std::fs::remove_dir_all(&cwd);
        std::mem::forget(app);
    }
}
