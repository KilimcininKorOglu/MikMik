use std::cell::Cell;

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::{resume_picker, App, Theme, UiItem};

pub(super) enum Stage {
    Loading(Option<resume_picker::LaunchPicker>),
    Resuming { id: String, title: String, launch: bool, mode_pinned: bool },
}

pub(super) struct Wait {
    stage: Stage,
    drawn: Cell<bool>,
}

impl Wait {
    pub(super) fn loading() -> Wait {
        Wait { stage: Stage::Loading(None), drawn: Cell::new(false) }
    }

    pub(super) fn launch_loading(launch: resume_picker::LaunchPicker) -> Wait {
        Wait { stage: Stage::Loading(Some(launch)), drawn: Cell::new(false) }
    }

    pub(super) fn resuming(id: String, title: String, launch: bool, mode_pinned: bool) -> Wait {
        Wait { stage: Stage::Resuming { id, title, launch, mode_pinned }, drawn: Cell::new(false) }
    }

    pub(super) fn whole_screen(&self) -> bool {
        matches!(self.stage, Stage::Loading(Some(_)) | Stage::Resuming { launch: true, .. })
    }

    pub(super) fn lines(&self, width: usize, theme: &Theme, fullscreen: bool) -> Vec<Line<'static>> {
        self.drawn.set(true);
        let message = match self.stage {
            Stage::Loading(_) => "Loading sessions\u{2026}",
            Stage::Resuming { .. } => "Resuming session\u{2026}",
        };
        let spinner = Line::from(vec![
            Span::raw("  "),
            Span::styled(super::mcp_panel::spinner_frame(), Style::default().fg(theme.text)),
            Span::raw(format!(" {message}")),
        ]);
        if self.whole_screen() {
            return vec![spinner];
        }
        let accent = Style::default().fg(theme.suggestion);
        let mut out = vec![
            Line::from(Span::styled((if fullscreen { "\u{2594}" } else { "\u{2500}" }).repeat(width), accent)),
            Line::from(vec![Span::raw("  "), Span::styled("Resume session", accent.add_modifier(Modifier::BOLD))]),
            Line::default(),
            spinner,
        ];
        if matches!(self.stage, Stage::Loading(None)) {
            out.push(Line::default());
            let text = super::hints::dialog_row(&[], Vec::new(), None, Some("close"), Some(width.saturating_sub(4).max(1)));
            out.push(Line::from(vec![Span::raw("  "), Span::styled(text, theme.dim_style())]));
        }
        out
    }
}

pub(super) fn open(app: &mut App) {
    app.resume_wait = Some(Wait::loading());
    app.repin();
}

pub(super) fn key(app: &mut App, key: KeyEvent) {
    if key.code == KeyCode::Esc && app.resume_wait.as_ref().is_some_and(|wait| matches!(wait.stage, Stage::Loading(None))) {
        app.resume_wait = None;
        app.hint_at = std::time::Instant::now();
        app.items.push(UiItem::CommandResult("Resume cancelled".into()));
        app.repin();
    }
}

pub(super) async fn service(app: &mut App) {
    if !app.resume_wait.as_ref().is_some_and(|wait| wait.drawn.get()) {
        return;
    }
    let Some(wait) = app.resume_wait.take() else { return };
    match wait.stage {
        Stage::Loading(None) => {
            app.resume_picker = Some(resume_picker::ResumePicker::new(&app.cwd, &app.session_id));
        }
        Stage::Loading(Some(launch)) => {
            app.resume_picker = Some(resume_picker::ResumePicker::launch(&app.cwd, &app.session_id, launch));
        }
        Stage::Resuming { id, launch: true, mode_pinned, .. } => app.resume_from_launch(&id, mode_pinned).await,
        Stage::Resuming { id, title, .. } => app.resume_or_open(&id, Some(title)).await,
    }
    app.repin();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(wait: &Wait, width: u16) -> Vec<String> {
        use ratatui::widgets::{Paragraph, Widget};
        let lines = wait.lines(width as usize, &Theme::for_name("dark"), false);
        let area = ratatui::layout::Rect::new(0, 0, width, lines.len() as u16);
        let mut buffer = ratatui::buffer::Buffer::empty(area);
        Paragraph::new(lines).render(area, &mut buffer);
        (0..area.height)
            .map(|y| (0..area.width).map(|x| buffer[(x, y)].symbol()).collect::<String>().trim_end().to_string())
            .collect()
    }

    #[test]
    fn loading_and_resuming_screens_draw_the_reference_dialog() {
        let wait = Wait::loading();
        assert!(!wait.drawn.get());
        let rows = screen(&wait, 40);
        assert!(wait.drawn.get(), "a drawn wait lets its work run");
        assert_eq!(rows[0], "\u{2500}".repeat(40));
        assert_eq!(rows[1], "  Resume session");
        assert_eq!(rows[2], "");
        assert!(rows[3].starts_with("  ") && rows[3].ends_with(" Loading sessions\u{2026}"), "{rows:?}");
        assert_eq!(rows[4], "");
        assert_eq!(rows[5], "  esc to close");
        assert_eq!(rows.len(), 6);

        let rows = screen(&Wait::resuming("id".into(), "title".into(), false, false), 40);
        assert_eq!(rows[1], "  Resume session");
        assert!(rows[3].ends_with(" Resuming session\u{2026}"), "{rows:?}");
        assert_eq!(rows.len(), 4, "no way out while resuming: {rows:?}");

        let rows = screen(&Wait::resuming("id".into(), "title".into(), true, false), 40);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].ends_with(" Resuming session\u{2026}"), "{rows:?}");

        let launch = resume_picker::LaunchPicker { query: None, pr: None, mode_pinned: false };
        let wait = Wait::launch_loading(launch);
        assert!(wait.whole_screen());
        let rows = screen(&wait, 40);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].starts_with("  ") && rows[0].ends_with(" Loading sessions\u{2026}"), "{rows:?}");
    }
}
