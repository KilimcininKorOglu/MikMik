use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use bun_width::StringWidth;

use crate::tools::worktree::WorktreeSession;
use crate::tui::markdown::Theme;
use crate::worktree_launch::{self, AtStake};

pub(super) enum ExitPlan {
    RemoveClean(WorktreeSession),
    Ask(WorktreeExit),
}

pub(super) fn plan(state: WorktreeSession, title: Option<&str>) -> ExitPlan {
    let stake = worktree_launch::at_stake(&state);
    let named = title.is_some_and(|title| !title.is_empty());
    // Commits in a hook-made worktree cannot be counted; with no files at
    // stake it takes the clean path.
    let no_commits = stake.commits == Some(0) || (state.hook_based && stake.commits.is_none());
    if stake.files == 0 && no_commits && !named {
        return ExitPlan::RemoveClean(state);
    }
    ExitPlan::Ask(WorktreeExit::new(state, stake, title.map(str::to_string)))
}

pub(super) struct WorktreeExit {
    pub state: WorktreeSession,
    stake: AtStake,
    title: Option<String>,
    pub sel: usize,
}

pub(super) enum Choice {
    Keep,
    Remove,
}

use crate::util::counted_s as plural;

impl WorktreeExit {
    fn new(state: WorktreeSession, stake: AtStake, title: Option<String>) -> Self {
        WorktreeExit { state, stake, title, sel: 0 }
    }

    fn files_at_stake(&self) -> bool {
        self.stake.files > 0
    }

    fn commits_at_stake(&self) -> bool {
        self.stake.commits.is_none_or(|count| count > 0)
    }

    fn subtitle(&self) -> String {
        let branch = &self.state.worktree_branch;
        let files = format!("{} uncommitted {}", self.stake.files, if self.stake.files == 1 { "file" } else { "files" });
        match self.stake.commits {
            None if self.state.hook_based => format!(
                "{}A WorktreeCreate hook made this worktree, so Claude Code can't tell whether it has unpushed commits.{}",
                if self.files_at_stake() { format!("You have {files}. These will be lost if you remove the worktree. ") } else { String::new() },
                match &self.title {
                    Some(title) => format!(" This session was named \"{title}\". Keep the worktree to resume it later."),
                    None => String::new(),
                }
            ),
            None => format!(
                "{}branch {branch} may hold commits that could not be counted. The branch will be deleted if you remove.",
                if self.files_at_stake() { format!("You have {files}, and the ") } else { "The ".to_string() }
            ),
            Some(commits) if self.files_at_stake() && commits > 0 => format!(
                "You have {files} and {} on {branch}. All will be lost if you remove.",
                plural(commits, "commit")
            ),
            _ if self.files_at_stake() => {
                format!("You have {files}. These will be lost if you remove the worktree.")
            }
            Some(commits) if commits > 0 => format!(
                "You have {} on {branch}. The branch will be deleted if you remove the worktree.",
                plural(commits, "commit")
            ),
            _ => match &self.title {
                Some(title) => format!(
                    "This session was named \"{title}\". Keep the worktree to resume it later, or remove it to clean up."
                ),
                None => "You are working in a worktree. Keep it to continue working there, or remove it to clean up.".to_string(),
            },
        }
    }

    fn remove_description(&self) -> &'static str {
        if self.state.hook_based && self.stake.commits.is_none() && !self.files_at_stake() {
            "Any unpushed commits in the worktree may be lost."
        } else if self.files_at_stake() || self.commits_at_stake() {
            "All changes and commits will be lost."
        } else {
            "Clean up the worktree directory."
        }
    }

    pub fn removed_message(&self) -> String {
        let files = self.stake.files > 0;
        match self.stake.commits {
            None if self.state.hook_based => format!(
                "Worktree removed.{}",
                if files { " Uncommitted changes were discarded." } else { "" }
            ),
            None => format!(
                "Worktree and branch {} removed.{}",
                self.state.worktree_branch,
                if files { " Uncommitted changes were discarded." } else { "" }
            ),
            Some(commits) if commits > 0 && files => format!(
                "Worktree removed. {} and uncommitted changes were discarded.",
                plural(commits, "commit")
            ),
            Some(commits) if commits > 0 => format!(
                "Worktree removed. {} on {} {} discarded.",
                plural(commits, "commit"),
                self.state.worktree_branch,
                if commits == 1 { "was" } else { "were" }
            ),
            _ if files => "Worktree removed. Uncommitted changes were discarded.".to_string(),
            _ => "Worktree removed.".to_string(),
        }
    }

    pub fn move_by(&mut self, delta: isize) {
        self.sel = (self.sel as isize + delta).rem_euclid(2) as usize;
    }

    pub fn choice(&self) -> Choice {
        if self.sel == 0 { Choice::Keep } else { Choice::Remove }
    }

    pub fn lines(&self, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let accent = Style::default().fg(theme.suggestion);
        let dim = theme.dim_style();
        let mut out = vec![
            Line::from(Span::styled("\u{2500}".repeat(width.max(1)), accent)),
            Line::from(vec![
                Span::raw("  "),
                Span::styled("Exiting worktree session", accent.add_modifier(Modifier::BOLD)),
            ]),
        ];
        for row in crate::tui::panel::wrap_under(&self.subtitle(), width.saturating_sub(4).max(1)) {
            out.push(Line::from(vec![Span::raw("  "), Span::styled(row, dim)]));
        }
        out.push(Line::default());
        let options = [
            ("Keep worktree", format!("Stays at {}", self.state.worktree_path.display())),
            ("Remove worktree", self.remove_description().to_string()),
        ];
        let label_width = options.iter().map(|(label, _)| label.width()).max().unwrap_or(0);
        for (index, (label, description)) in options.iter().enumerate() {
            let focused = index == self.sel;
            out.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(if focused { "\u{276f}" } else { " " }, if focused { accent } else { Style::default() }),
                Span::raw(" "),
                Span::styled(format!("{}.", index + 1), dim),
                Span::raw(" "),
                Span::styled(label.to_string(), if focused { accent } else { Style::default() }),
                Span::raw(" ".repeat(label_width - label.width() + 2)),
                Span::styled(description.clone(), dim),
            ]));
        }
        out.push(Line::default());
        out.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(crate::keybindings::confirm_guide(), dim.add_modifier(Modifier::ITALIC)),
        ]));
        out
    }
}
