use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use super::notifications::Priority;
use super::App;

const PADDING: usize = 2;

#[derive(Debug)]
struct Notice {
    priority: Priority,
    wrap: bool,
    head: String,
    tail: String,
}

fn sorted(mut notices: Vec<Notice>) -> Vec<Notice> {
    notices.sort_by_key(|notice| notice.priority);
    notices
}

fn notice_rows(notice: &Notice, width: u16) -> Vec<(String, usize)> {
    let room = (width as usize).saturating_sub(2 * PADDING);
    let text = format!("\u{26a0} {}{}", notice.head, notice.tail);
    let warm = 2 + notice.head.chars().count();
    if !notice.wrap {
        let row = super::option_list::truncate(&text, room);
        let lead = if row.starts_with(&text[..text.len() - notice.tail.len()]) { warm } else { row.chars().count() };
        return vec![(row, lead)];
    }
    let mut warm = warm;
    super::misc_panels::wrap(&text, room)
        .into_iter()
        .map(|row| {
            let lead = warm.min(row.chars().count());
            warm -= lead;
            (row, lead)
        })
        .collect()
}

#[derive(Clone, Copy)]
struct Warning {
    from_link: bool,
    length: usize,
}

#[derive(Default)]
pub(super) struct LaunchWarning {
    pinned: Option<Warning>,
    seen_text: bool,
    held: Option<Warning>,
    link_texts: Vec<String>,
    submitted_link: Option<String>,
}

impl LaunchWarning {
    pub(super) fn at_launch() -> LaunchWarning {
        let prompt = crate::deep_link::launch_prompt();
        LaunchWarning {
            pinned: prompt.map(|prompt| Warning { from_link: prompt.from_link, length: prompt.length }),
            link_texts: prompt.and_then(|prompt| prompt.text.as_deref()).map(|text| text.trim().to_string()).into_iter().collect(),
            ..LaunchWarning::default()
        }
    }

    pub(super) fn note_submitted(&mut self, prompt: &str) {
        let trimmed = prompt.trim();
        self.submitted_link = self.link_texts.iter().any(|text| text == trimmed).then(|| prompt.to_string());
    }

    pub(super) fn submitted_link(&self) -> Option<&str> {
        self.submitted_link.as_deref()
    }

    pub(super) fn follow(&mut self, prompt_empty: bool) {
        if self.pinned.is_none() {
            return;
        }
        if !prompt_empty {
            self.seen_text = true;
        } else if self.seen_text {
            self.pinned = None;
            self.seen_text = false;
        }
    }

    pub(super) fn hold(&mut self) {
        self.held = self.pinned;
    }

    pub(super) fn restore(&mut self) {
        if let Some(warning) = self.held.take() {
            self.pinned = Some(warning);
            self.seen_text = false;
        }
    }

    pub(super) fn release_held(&mut self) -> bool {
        self.held.take().is_some()
    }

    fn row(&self) -> Option<(String, &'static str)> {
        let warning = self.pinned?;
        let label = if warning.from_link { "Prompt from an external link" } else { "Pre-filled prompt" };
        let long = warning.length > crate::deep_link::LONG_PROMPT;
        Some(if long {
            (format!("{label} ({} chars)", grouped(warning.length)), " \u{b7} scroll to review it all before pressing Enter")
        } else {
            (label.to_string(), " \u{b7} review before pressing Enter")
        })
    }
}

fn grouped(value: usize) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

fn refusal_fallback_row(current: &str) -> Option<String> {
    fallback_row(crate::refusal_fallback::switched_from(current).is_some(), current)
}

fn fallback_row(on_fallback: bool, current: &str) -> Option<String> {
    if !on_fallback {
        return None;
    }
    let name = crate::model::display(current).unwrap_or_else(|| current.to_string());
    Some(format!("switched to {name} after a flagged message \u{b7} /model"))
}

impl App {
    fn pinned_notices(&self) -> Vec<Notice> {
        let truncated = |priority, (head, tail): (String, &str)| Notice { priority, wrap: false, head, tail: tail.to_string() };
        let wrapped = |priority, head: String, tail: String| Notice { priority, wrap: true, head, tail };
        let launch = self.launch_warning.row().map(|row| truncated(Priority::Immediate, row));
        let transcript = self.transcript_warning.map(|(message, hint)| truncated(Priority::High, (message.to_string(), hint)));
        let writer = crate::session::write_failure_notice().map(|row| truncated(Priority::High, row));
        let billing = self.profile_billing.pinned().map(|(head, tail)| wrapped(Priority::High, head, tail));
        let ide = self.ide_status.pinned().map(|text| wrapped(Priority::Medium, text.to_string(), String::new()));
        let fallback = refusal_fallback_row(&self.model).map(|text| wrapped(Priority::Medium, text, String::new()));
        let plugins = self.managed_install_warning.as_ref().map(|text| wrapped(Priority::High, text.clone(), " \u{b7} /plugin for details".into()));
        sorted([launch, transcript, writer, billing, plugins, ide, fallback].into_iter().flatten().collect())
    }

    fn pinned_lines(&self, width: u16) -> Vec<(String, usize)> {
        self.pinned_notices().iter().flat_map(|notice| notice_rows(notice, width)).collect()
    }

    pub(super) fn pinned_height(&self, width: u16) -> u16 {
        (self.pinned_lines(width).len() + self.auto_resume_lines().len()) as u16
    }

    pub(super) fn draw_pinned(&self, f: &mut Frame, area: Rect) {
        let rows = self.pinned_lines(area.width);
        let lines = rows
            .iter()
            .map(|(row, lead)| {
                let split = row.char_indices().nth(*lead).map_or(row.len(), |(at, _)| at);
                Line::from(vec![
                    Span::raw(" ".repeat(PADDING)),
                    Span::styled(row[..split].to_string(), Style::default().fg(self.theme.warning)),
                    Span::styled(row[split..].to_string(), self.theme.dim_style()),
                ])
            })
            .chain(self.auto_resume_lines());
        for (index, line) in lines.enumerate() {
            let y = area.y + index as u16;
            if y >= area.bottom() {
                break;
            }
            f.render_widget(Paragraph::new(line), Rect { y, height: 1, ..area });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_flagged_message_pins_the_model_it_switched_to() {
        let name = crate::model::display("claude-opus-4-8").expect("a catalog name");
        assert_eq!(fallback_row(true, "claude-opus-4-8"), Some(format!("switched to {name} after a flagged message \u{b7} /model")));
        assert_eq!(fallback_row(true, "my-proxy"), Some("switched to my-proxy after a flagged message \u{b7} /model".to_string()));
        assert_eq!(fallback_row(false, "claude-opus-4-8"), None);
    }

    #[test]
    fn the_warning_lasts_until_the_prompt_is_emptied() {
        let mut warning = LaunchWarning { pinned: Some(Warning { from_link: true, length: 5 }), ..LaunchWarning::default() };
        warning.follow(false);
        assert_eq!(warning.row().unwrap().0, "Prompt from an external link");
        warning.hold();
        warning.follow(true);
        assert!(warning.row().is_none());
        warning.restore();
        assert_eq!(warning.row().unwrap().1, " \u{b7} review before pressing Enter");
        assert!(!warning.release_held());
    }

    #[test]
    fn long_prompts_spell_out_their_length() {
        let warning = LaunchWarning { pinned: Some(Warning { from_link: false, length: 12345 }), ..LaunchWarning::default() };
        assert_eq!(
            warning.row().unwrap(),
            ("Pre-filled prompt (12,345 chars)".to_string(), " \u{b7} scroll to review it all before pressing Enter"),
        );
    }

    fn notice(priority: Priority, wrap: bool, head: &str, tail: &str) -> Notice {
        Notice { priority, wrap, head: head.to_string(), tail: tail.to_string() }
    }

    #[test]
    fn notices_sort_by_priority_keeping_arrival_order() {
        let heads: Vec<String> = sorted(vec![
            notice(Priority::Medium, true, "ide", ""),
            notice(Priority::High, false, "first high", ""),
            notice(Priority::Immediate, false, "launch", ""),
            notice(Priority::High, true, "second high", ""),
            notice(Priority::Low, false, "low", ""),
        ])
        .into_iter()
        .map(|notice| notice.head)
        .collect();
        assert_eq!(heads, ["launch", "first high", "second high", "ide", "low"]);
    }

    #[test]
    fn rows_truncate_or_wrap_inside_the_padding() {
        let short = notice(Priority::Immediate, false, "Pre-filled prompt", " \u{b7} review before pressing Enter");
        assert_eq!(notice_rows(&short, 60), vec![("\u{26a0} Pre-filled prompt \u{b7} review before pressing Enter".to_string(), 19)]);
        assert_eq!(notice_rows(&short, 30), vec![("\u{26a0} Pre-filled prompt \u{b7} rev\u{2026}".to_string(), 19)]);
        assert_eq!(notice_rows(&short, 14), vec![("\u{26a0} Pre-fil\u{2026}".to_string(), 10)]);
        let long = notice(Priority::Medium, true, "switched to my-proxy after a flagged message \u{b7} /model", "");
        assert_eq!(
            notice_rows(&long, 30),
            vec![
                ("\u{26a0} switched to my-proxy".to_string(), 22),
                ("after a flagged message \u{b7}".to_string(), 25),
                ("/model".to_string(), 6),
            ],
        );
    }
}
