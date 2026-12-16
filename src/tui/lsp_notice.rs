use std::collections::HashSet;
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(5000);

#[derive(Default)]
pub(super) struct LspNotices {
    shown: HashSet<String>,
    next: Option<Instant>,
}

impl LspNotices {
    fn take_new(&mut self, failed: impl IntoIterator<Item = (String, String)>) -> Vec<String> {
        failed.into_iter().filter(|(name, _)| self.shown.insert(name.clone())).map(|(_, notice)| notice).collect()
    }
}

pub(super) fn service(app: &mut super::App) {
    let now = Instant::now();
    if app.lsp_notices.next.is_some_and(|next| now < next) {
        return;
    }
    let next = now + POLL;
    app.lsp_notices.next = Some(next);
    let Some(manager) = crate::lsp::get() else { return };
    super::frame_clock::pass_at(next);
    let notices = app.lsp_notices.take_new(manager.start_failures());
    if notices.is_empty() {
        return;
    }
    for notice in notices {
        app.items.push(super::UiItem::Warning(notice));
    }
    super::frame_clock::changed();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_server_is_warned_about_once() {
        let mut notices = LspNotices::default();
        let failed = || vec![("ts".to_string(), "Language server \"ts\" couldn't start.".to_string())];
        assert_eq!(notices.take_new(failed()), ["Language server \"ts\" couldn't start."]);
        assert!(notices.take_new(failed()).is_empty());
        assert_eq!(notices.take_new(vec![("py".to_string(), "p".to_string())]), ["p"]);
    }
}
