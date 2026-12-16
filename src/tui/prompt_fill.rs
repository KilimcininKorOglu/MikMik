use serde_json::{json, Value};

use super::App;
use crate::mods::prompt_box::{self, BoxAsk, ChangeOrigin};

impl App {
    pub(super) fn service_prompt_box(&mut self) {
        self.service_cd_context();
        for (ask, reply) in prompt_box::take_asks() {
            if reply.is_closed() {
                continue;
            }
            let answer = match ask {
                BoxAsk::Read => self.box_now(),
                BoxAsk::Suggest { text, session } => {
                    let shown = session == self.session_id && self.show_engine_suggestion(&text);
                    json!({ "isShown": shown })
                }
                BoxAsk::Fill { text, mode, cursor, plugin } => self.fill_box(&text, &mode, cursor, &plugin),
            };
            let _ = reply.send(answer);
        }
    }

    pub(super) fn show_engine_suggestion(&mut self, text: &str) -> bool {
        if !self.input.text.is_empty() || self.streaming || self.agent.is_some() {
            return false;
        }
        let Some(text) = super::mod_render::clean_suggestion(text) else { return false };
        self.suggestion_offered = Some(text.clone());
        self.prompt_suggestion = Some(text);
        super::frame_clock::changed();
        true
    }

    fn box_now(&self) -> Value {
        json!({ "text": self.input.text, "cursor": prompt_box::utf16_offset(&self.input.text, self.input.cursor) })
    }

    fn fill_box(&mut self, text: &str, mode: &str, cursor: Option<usize>, plugin: &str) -> Value {
        if self.dialog_active() {
            return json!({ "isFilled": false, "refusal": "dialog" });
        }
        let text = super::prompt_invisible::strip(text).0;
        let text = if text.is_ascii() { text } else { crate::unicode_norm::nfc(&text) };
        let before = self.input.text.clone();
        match mode {
            "append" => {
                let end = self.input.text.chars().count();
                self.input.replace(end, end, &text);
            }
            "insert" => {
                let at = self.input.cursor;
                let at = self.input.pastes.iter().find(|paste| paste.start < at && at < paste.end).map_or(at, |paste| paste.end);
                self.input.replace(at, at, &text);
            }
            _ => {
                self.shell.set_bash(false);
                self.input.set(text);
            }
        }
        let end = self.input.text.chars().count();
        match cursor {
            Some(units) => {
                let at = prompt_box::char_offset(&self.input.text, units).min(end);
                self.input.cursor = self.input.pastes.iter().find(|paste| paste.start < at && at < paste.end).map_or(at, |paste| paste.start);
            }
            None if mode != "insert" => self.input.cursor = end,
            None => {}
        }
        prompt_box::changed(&before, &self.input.text, self.input.cursor, ChangeOrigin::Plugin(plugin.to_string()));
        json!({ "isFilled": true })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn mod_fill_counts_the_cursor_after_cleaning_editor_text() {
        let cwd = std::env::temp_dir().join(format!("fill-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        let (mut app, _events) = App::for_test(&cwd);
        app.fill_box("e\u{301}\u{200b}nd", "replace", Some(1), "p");
        assert_eq!((app.input.text.as_str(), app.input.cursor), ("énd", 1));
        app.fill_box("a\u{2060}b", "insert", None, "p");
        assert_eq!((app.input.text.as_str(), app.input.cursor), ("éabnd", 3));
        app.fill_box("\u{feff}!", "append", None, "p");
        assert_eq!(app.input.text, "éabnd!");
        let _ = std::fs::remove_dir_all(cwd);
    }

    #[tokio::test]
    async fn engine_suggestions_count_only_the_visible_offer_and_leave_the_draft_alone() {
        let cwd = std::env::temp_dir().join(format!("suggest-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        let (mut app, _events) = App::for_test(&cwd);
        app.input.set("draft".into());
        assert!(!app.show_engine_suggestion("busy"));
        assert_eq!(app.input.text, "draft");
        app.input.set(String::new());
        app.streaming = true;
        assert!(!app.show_engine_suggestion("busy"));
        app.streaming = false;
        assert!(!app.show_engine_suggestion(" \u{200b} "));
        assert!(app.suggestion_offered.is_none());
        assert!(app.show_engine_suggestion("run\u{200b} tests"));
        assert_eq!(app.suggestion_offered.as_deref(), Some("run tests"));
        assert!(app.input.text.is_empty());
        assert!(app.accept_prompt_suggestion());
        assert_eq!(app.input.text, "run tests");
        let _ = std::fs::remove_dir_all(cwd);
    }
}
