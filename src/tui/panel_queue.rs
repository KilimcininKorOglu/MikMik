use ratatui::text::{Line, Span};

use super::App;

fn words(count: usize) -> String {
    let lead = if count == 1 { "Background update".to_string() } else { format!("{count} background updates") };
    format!("{lead} waiting while this panel is open")
}

pub(super) fn waiting_line(app: &App, width: u16) -> Option<Line<'static>> {
    if app.streaming || app.agent.is_some() || app.quit || !app.dialog_active() || super::teams_view::viewing_any(app) {
        return None;
    }
    let count = app.rt.waiting_task_updates();
    if count == 0 {
        return None;
    }
    let text = crate::scheduled_firing::truncate_width(&words(count), width as usize);
    Some(Line::from(Span::styled(text, app.theme.dim_style())))
}
