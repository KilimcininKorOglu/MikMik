use std::sync::mpsc;

use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::tui::login_dialog::{settings_reload_line, Close, Hosted};
use crate::tui::markdown::Theme;

const SIGNED_IN: &str = "Login successful";

pub(super) enum Login {
    Dialog(Hosted),
    Reloading(mpsc::Receiver<()>),
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Done {
    Remount(Option<&'static str>),
    Quit,
    Restart,
}

impl Login {
    pub(super) fn open(cwd: &std::path::Path, session_id: &str) -> Login {
        Login::Dialog(Hosted::open(cwd, session_id))
    }

    pub(super) fn lines(&self, width: usize, theme: Option<&Theme>, fullscreen: bool, blurred: bool) -> Vec<Line<'static>> {
        let fallback;
        let palette = match theme {
            Some(theme) => theme,
            None => {
                fallback = Theme::for_name("dark");
                &fallback
            }
        };
        let lines = match self {
            Login::Dialog(hosted) => hosted.lines(width, palette, fullscreen, blurred),
            Login::Reloading(_) => vec![settings_reload_line(palette)],
        };
        if theme.is_some() {
            return lines;
        }
        lines
            .into_iter()
            .map(|line| {
                Line::from(
                    line.spans
                        .into_iter()
                        .map(|span| {
                            let style = Style { fg: None, bg: None, underline_color: None, ..span.style };
                            Span::styled(span.content, style)
                        })
                        .collect::<Vec<_>>(),
                )
            })
            .collect()
    }

    pub(super) fn key(&mut self, key: crossterm::event::KeyEvent) -> Option<Done> {
        let Login::Dialog(hosted) = self else { return None };
        let close = hosted.key(key)?;
        self.close(close)
    }

    pub(super) fn paste(&mut self, text: &str) {
        if let Login::Dialog(hosted) = self {
            hosted.paste(text);
        }
    }

    pub(super) fn poll(&mut self, notify: impl FnOnce(crate::notify::Notification)) -> Option<Done> {
        match self {
            Login::Dialog(hosted) => {
                if let Some(notification) = hosted.poll() {
                    notify(notification);
                }
                None
            }
            Login::Reloading(done) => match done.try_recv() {
                Err(mpsc::TryRecvError::Empty) => None,
                Ok(()) | Err(mpsc::TryRecvError::Disconnected) => Some(Done::Remount(Some(SIGNED_IN))),
            },
        }
    }

    fn close(&mut self, close: Close) -> Option<Done> {
        match close {
            Close::Finished(true) => {
                *self = Login::Reloading(reload());
                None
            }
            Close::Finished(false) => Some(Done::Remount(None)),
            Close::Exit => Some(Done::Quit),
            Close::Restart => Some(Done::Restart),
        }
    }
}

fn reload() -> mpsc::Receiver<()> {
    let (sender, receiver) = mpsc::channel();
    let work = async move {
        tokio::join!(crate::managed_settings::refetch_after_login(), crate::policy_limits::refresh_after_login());
        let _ = sender.send(());
    };
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            handle.spawn(work);
        }
        Err(_) => {
            std::thread::spawn(move || {
                if let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() {
                    runtime.block_on(work);
                }
            });
        }
    }
    receiver
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    fn text(lines: &[Line<'_>]) -> Vec<String> {
        lines.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect()).collect()
    }

    #[test]
    fn login_in_the_agents_view_draws_the_sign_in_dialog_and_esc_brings_the_list_back() {
        let cwd = std::path::Path::new("/nonexistent-agents-view-login");
        let mut login = Login::open(cwd, "view-session");
        let rows = text(&login.lines(80, None, true, false));
        assert!(rows.iter().any(|row| row == "  Login"), "{rows:?}");
        assert!(rows.iter().any(|row| row == "  Select login method:"), "{rows:?}");
        // 2.1.346 @89636707: the dialog hint uses lowercase key names.
        assert!(rows.iter().any(|row| row == "  esc to cancel"), "{rows:?}");
        assert!(login.lines(80, None, true, false).iter().flat_map(|line| &line.spans).all(|span| span.style.fg.is_none()));
        assert_eq!(login.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)), Some(Done::Remount(None)));
    }

    #[test]
    fn a_second_ctrl_c_on_the_method_list_cancels_rather_than_quits() {
        let mut login = Login::open(std::path::Path::new("/nonexistent-agents-view-login"), "view-session");
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(login.key(ctrl_c), None);
        assert!(text(&login.lines(80, None, true, false)).iter().any(|row| row.contains("Press Ctrl-C again to cancel")));
        assert_eq!(login.key(ctrl_c), Some(Done::Remount(None)));
    }

    #[test]
    fn a_sign_in_holds_on_the_settings_reload_then_says_login_successful() {
        let (sender, receiver) = mpsc::channel();
        let mut login = Login::Reloading(receiver);
        let rows = text(&login.lines(80, None, true, false));
        assert_eq!(rows.len(), 1);
        assert!(rows[0].starts_with(' ') && rows[0].ends_with(" Loading your organization's managed settings\u{2026}"), "{rows:?}");
        assert_eq!(login.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)), None);
        assert_eq!(login.poll(|_| panic!("no notification")), None);
        sender.send(()).unwrap();
        assert_eq!(login.poll(|_| panic!("no notification")), Some(Done::Remount(Some(SIGNED_IN))));
    }
}
