//! The parts of the onboarding that this library uses too. The dialogs are in
//! the crate `mikmik-screen`.

use std::path::{Path, PathBuf};

use anyhow::Result;
use bun_width::StringWidth;
use ratatui::text::Line;

use crate::programs::screen;

pub mod aws_http;
pub mod provider;
pub mod trust;

#[derive(Debug)]
pub struct TerminalDisconnected;

impl std::fmt::Display for TerminalDisconnected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("onboarding terminal disconnected")
    }
}

impl std::error::Error for TerminalDisconnected {}

pub fn plain(text: impl Into<String>) -> Line<'static> {
    Line::from(text.into())
}

pub fn wrap(text: &str, width: usize) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    if width == 0 {
        return vec![text.to_string()];
    }
    let mut rows = vec![String::new()];
    let mut used = 0;
    for (index, word) in text.split(' ').enumerate() {
        if index > 0 {
            if used >= width {
                rows.push(String::new());
                used = 0;
            } else {
                rows.last_mut().unwrap().push(' ');
                used += 1;
            }
        }
        let word_width = word.width();
        if word_width > width {
            let this_line = 1 + (word_width - (width - used).min(word_width) + width - 1) / width;
            let next_line = (word_width - 1) / width;
            if next_line < this_line {
                rows.push(String::new());
                used = 0;
            }
            let graphemes: Vec<&str> = bun_width::graphemes::graphemes(word).collect();
            for (at, &grapheme) in graphemes.iter().enumerate() {
                let cells = bun_width::width(grapheme);
                if used + cells <= width {
                    rows.last_mut().unwrap().push_str(grapheme);
                } else {
                    rows.push(grapheme.to_string());
                    used = 0;
                }
                used += cells;
                if used == width && at + 1 < graphemes.len() {
                    rows.push(String::new());
                    used = 0;
                }
            }
            if used == 0 && rows.len() > 1 && !rows.last().unwrap().is_empty() {
                let last = rows.pop().unwrap();
                rows.last_mut().unwrap().push_str(&last);
            }
            continue;
        }
        if used + word_width > width && used > 0 && word_width > 0 {
            rows.push(String::new());
            used = 0;
        }
        rows.last_mut().unwrap().push_str(word);
        used += word_width;
    }
    rows
}

pub async fn ensure_agents_workspace_trust() -> Result<()> {
    (screen().ensure_agents_workspace_trust)().await
}

pub mod added_folders {
    use super::{screen, Path, PathBuf};

    pub fn set_launch(values: Vec<String>, cwd: PathBuf, prompt_given: bool) {
        (screen().set_launch_folders)(values, cwd, prompt_given)
    }

    pub fn bg_refusal(values: &[String], cwd: &Path) -> Option<String> {
        (screen().added_folder_refusal)(values, cwd)
    }
}
