use crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use std::time::Instant;

use super::markdown::Theme;
use crate::terminal_io::screen_reader::{spoken, Status, HIDDEN};

pub(crate) const TITLE: &str = "Power-ups";
pub(crate) const INTRO: &str =
    "Each power-up teaches one thing Claude Code can do that most people miss. Open one, read it, try it, mark it done.";
pub(crate) const DONE_INTRO: &str = "All powered up. Now go build something.";
pub(crate) const CLOSED: &str = "Power-ups closed";
const NOT_DONE: &str = "not done:";

const FRAME_MS: u128 = 3000;
const BOX_WIDTH: usize = 48;

#[derive(Clone, Copy)]
enum Run {
    Text(&'static str),
    Key(&'static str),
    Cmd(&'static str),
}

enum Block {
    Para(&'static [Run]),
    Dim(&'static [Run]),
    Demo(&'static [&'static str]),
    Modes,
}

pub(crate) struct Lesson {
    pub id: &'static str,
    pub title: &'static str,
    pub tagline: &'static str,
    body: &'static [Block],
}

use Block::{Demo, Dim, Modes, Para};
use Run::{Cmd, Key, Text};

pub(crate) const LESSONS: [Lesson; 10] = [
    Lesson {
        id: "at-mentions",
        title: "Talk to your codebase",
        tagline: "@ files, line refs",
        body: &[
            Para(&[Text("Type "), Key("@"), Text(" anywhere in your prompt to find and attach a file. Claude reads it before answering.")]),
            Demo(&[
                "> what does [suggestion:@]\n#type a file name\u{2026}",
                "> what does [suggestion:@src/auth.ts]\n  [suggestion:\u{276F} src/auth.ts]\n#   src/auth.test.ts",
                "> what does [suggestion:@src/auth.ts] do?\n#\u{25D0} Reading src/auth.ts\u{2026}",
                "> what does [suggestion:@src/auth.ts] do?\nExports validateToken() which\nchecks JWT expiry and signature.",
            ]),
            Para(&[Text("Reference specific lines with "), Cmd("src/app.ts:42"), Text(" and Claude jumps straight there. Works in both directions: Claude cites files the same way, so you can open them in your editor.")]),
            Dim(&[Text("Also try: "), Cmd("@src/"), Text(" to attach a whole directory.")]),
        ],
    },
    Lesson {
        id: "modes",
        title: "Steer with modes",
        tagline: "shift+tab, plan, auto",
        body: &[Modes],
    },
    Lesson {
        id: "undo",
        title: "Undo anything",
        tagline: "/rewind, Esc-Esc",
        body: &[
            Para(&[Text("Claude checkpoints your files before every edit. Press "), Key("Esc Esc"), Text(" to open "), Cmd("/rewind"), Text(" and go back to any earlier point: code, conversation, or both.")]),
            Demo(&[
                "[success:\u{2713}] Updated regex in parser.ts\n#[error:8 tests failing]",
                "#press Esc Esc\nRewind to:\n  [suggestion:\u{276F} before parser.ts edit]",
                "#[success:\u{2713}] parser.ts restored\n> try a simpler approach\n#\u{25D0} thinking\u{2026}",
            ]),
            Para(&[Text("Went down the wrong path? Rewind to before the detour and try a different prompt. Your git history stays clean.")]),
            Dim(&[Text("Also: "), Cmd("/clear"), Text(" starts fresh and keeps your files. "), Cmd("/branch"), Text(" forks the conversation to try two approaches.")]),
        ],
    },
    Lesson {
        id: "background",
        title: "Run in the background",
        tagline: "tasks, /tasks",
        body: &[
            Para(&[Text("Long builds and test suites do not have to block you. Add "), Key("&"), Text(" to any bash command and it runs in the background \u{2014} you keep chatting, Claude notifies you when it finishes.")]),
            Demo(&[
                "> run the test suite [claude:&]\n#task started in background",
                "> now fix the lint in app.ts\n#\u{25D0} Editing app.ts\u{2026}\n#[warning:\u{25D0}] bun test \u{b7} 12s",
                "> now fix the lint in app.ts\n[success:\u{2713}] Removed unused import\n#[warning:\u{25D0}] bun test \u{b7} 28s",
                "> now fix the lint in app.ts\n[success:\u{2713}] Removed unused import\n#[success:\u{2713}] bun test \u{b7} 284 pass",
            ]),
            Para(&[Text("Run "), Cmd("/tasks"), Text(" to see what's running. Claude can read the output and react to failures.")]),
            Dim(&[Text("Subagents show up there too.")]),
        ],
    },
    Lesson {
        id: "memory",
        title: "Teach Claude your rules",
        tagline: "CLAUDE.md, /memory",
        body: &[
            Para(&[Text("Drop a "), Cmd("CLAUDE.md"), Text(" file in your repo and Claude reads it at the start of every session. Put your conventions there: test commands, style rules, do-not-touch directories.")]),
            Demo(&[
                "#\u{2500} CLAUDE.md \u{2500}\n#Run tests with: [suggestion:bun test]\n#Never edit src/legacy/",
                "> add tests for the cache\n#\u{25D0} reading CLAUDE.md\u{2026}",
                "> add tests for the cache\nWriting cache.test.ts,\nrunning [suggestion:bun test] to verify.",
            ]),
            Para(&[Text("Run "), Cmd("/init"), Text(" to generate a starter CLAUDE.md from your codebase. Run "), Cmd("/memory"), Text(" to edit it inline.")]),
            Dim(&[Text("Works at three levels: repo, your home directory (all projects), and per-directory overrides.")]),
        ],
    },
    Lesson {
        id: "mcp",
        title: "Extend with tools",
        tagline: "MCP, /mcp",
        body: &[
            Para(&[Text("MCP servers give Claude new tools: read your Slack, query your database, control your browser. Run "), Cmd("/mcp"), Text(" to browse and connect servers.")]),
            Demo(&[
                "> [suggestion:/mcp]\nConnected servers:\n  [success:\u{2713}] slack    [success:\u{2713}] github",
                "> anything urgent in #eng?\n#\u{25D0} [suggestion:slack] \u{b7} reading channel\u{2026}",
                "Boris posted about the merge\nfreeze. Also 3 PRs await\nyour review on github.",
            ]),
            Para(&[Text("Once connected, ask Claude to \"check my calendar\" or \"search our Notion\".")]),
            Dim(&[Text("From your shell, run "), Cmd("claude mcp add my-server -- node ./my-server.js"), Text(" to add one.")]),
        ],
    },
    Lesson {
        id: "automate",
        title: "Automate your workflow",
        tagline: "skills, hooks",
        body: &[
            Para(&[Text("Save a prompt to "), Cmd(".claude/skills/deploy/SKILL.md"), Text(" and it becomes "), Cmd("/deploy"), Text(". Run "), Cmd("/skills"), Text(" to see what you have.")]),
            Demo(&[
                "> [suggestion:/deploy] staging\n#\u{25D0} skill: deploy",
                "[success:\u{2713}] built\n[success:\u{2713}] tests pass\n#\u{25D0} pushing to staging\u{2026}",
                "[success:\u{2713}] deployed\n#[suggestion:staging.app.com]\n#PostToolUse hook ran prettier",
            ]),
            Para(&[Text("Hooks run your scripts on events: before a tool call, after a response, on session start. Use them to enforce rules or add context. Run "), Cmd("/hooks"), Text(" to see what runs when.")]),
            Dim(&[Text("Run "), Cmd("/install-github-app"), Text(" to let Claude review PRs when tagged.")]),
        ],
    },
    Lesson {
        id: "subagents",
        title: "Multiply yourself",
        tagline: "subagents",
        body: &[
            Para(&[Text("Claude can run subagents to work in parallel. Try \"use subagents to search these 5 directories\".")]),
            Demo(&[
                "> find any error handling bugs\n#\u{25D0} Running 3 subagents\u{2026}",
                "#[warning:\u{25D0}] agent-1 \u{b7} scanning api\n#[warning:\u{25D0}] agent-2 \u{b7} scanning utils\n#[warning:\u{25D0}] agent-3 \u{b7} scanning cli",
                "#[success:\u{2713}] agent-1 \u{b7} found reject\n#[warning:\u{25D0}] agent-2 \u{b7} scanning utils\n#[success:\u{2713}] agent-3 \u{b7} no issues",
                "Found 2 issues:\n  [suggestion:api/fetch.ts:42] unhandled\n  [suggestion:utils/retry.ts:18] swallowed",
            ]),
            Dim(&[Text("Subagents run in isolated context. For true parallel sessions on separate branches, launch with "), Cmd("claude --worktree"), Text(".")]),
        ],
    },
    Lesson {
        id: "cross-device",
        title: "Code from anywhere",
        tagline: "/remote-control, /teleport",
        body: &[
            Para(&[Text("Run "), Cmd("/remote-control"), Text(" to use this session from claude.ai/code or the Code tab in the Claude mobile app. It keeps running on this computer.")]),
            Demo(&[
                "> [suggestion:/remote-control]\n#\u{25D0} connecting\u{2026}",
                "[success:\u{2713}] connected\nsee this session at\n[suggestion:claude.ai/code/abc123]",
                "#\u{2500} on your phone \u{2500}\n#abc123 \u{b7} running tests\n[warning:\u{25D0}] 142 of 284",
                "#\u{2500} on your phone \u{2500}\n#abc123 \u{b7} [success:\u{2713}] all pass\n> ship it",
            ]),
            Para(&[Text("Run "), Cmd("/teleport"), Text(" to move a session between here and the cloud \u{2014} send this one up to keep it going after you close the lid, or pull a cloud session into this terminal with full history.")]),
            Dim(&[Text("Kick off a long task, close your laptop, check progress from your phone.")]),
        ],
    },
    Lesson {
        id: "model-dial",
        title: "Dial the model",
        tagline: "/model, /effort",
        body: &[
            Para(&[Text("Run "), Cmd("/model"), Text(" to switch models. Fable for the hardest problems, Opus for complex work, Sonnet for most tasks, Haiku for quick questions. Each trades speed for depth.")]),
            Demo(&[
                "> [suggestion:/effort] high\n#effort set to [claude:high]",
                "> why is the list page slow?\n#[claude:\u{25D0} thinking deeply\u{2026}]",
                "Three hypotheses, ranked:\n 1. N+1 query in loader\n 2. missing index on users",
            ]),
            Para(&[Cmd("/effort"), Text(" controls how long Claude thinks before answering. "), Key("high"), Text(" for tricky bugs, "), Key("low"), Text(" when you just need a quick edit.")]),
            Dim(&[Text("Also: "), Cmd("/fast"), Text(" gives faster output from the same model.")]),
        ],
    },
];

const MODES: [(&str, &str, &str); 4] = [
    ("default", "", "text"),
    ("accept edits on", "\u{23F5}\u{23F5}", "autoAccept"),
    ("plan mode on", "\u{23F8}", "planMode"),
    ("auto mode on", "\u{23F5}\u{23F5}", "warning"),
];

pub(crate) fn is_lesson(id: &str) -> bool {
    LESSONS.iter().any(|lesson| lesson.id == id)
}

fn unlocked() -> Vec<String> {
    crate::config::read_global_root()
        .get("powerupsUnlocked")
        .and_then(serde_json::Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(serde_json::Value::as_str)
                .filter(|id| is_lesson(id))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn save(ids: &[String]) {
    crate::config::set_global_setting(
        "powerupsUnlocked",
        serde_json::Value::Array(ids.iter().cloned().map(serde_json::Value::String).collect()),
    );
}

fn named_color(name: &str, accent: Color, theme: &Theme) -> Color {
    match name {
        "suggestion" => theme.suggestion,
        "success" => theme.success,
        "error" => theme.error,
        "warning" => theme.warning,
        "claude" => accent,
        "planMode" => theme.mode_plan,
        "autoAccept" => theme.mode_accept,
        _ => theme.text,
    }
}

pub(crate) struct Dialog {
    unlocked: Vec<String>,
    open: Option<usize>,
    cursor: usize,
    mode: usize,
    since: Instant,
    still: bool,
    reader: super::option_list::Scroll,
}

impl Dialog {
    pub(crate) fn new() -> Dialog {
        let still = super::misc_panels::purchase::reduced_motion(&std::env::current_dir().unwrap_or_default());
        Dialog { unlocked: unlocked(), open: None, cursor: 0, mode: 0, since: Instant::now(), still, reader: Default::default() }
    }

    fn rows(&self) -> Vec<super::option_list::Row> {
        LESSONS
            .iter()
            .enumerate()
            .map(|(index, lesson)| {
                let done = self.is_done(index);
                super::option_list::Row::Item(super::option_list::Item {
                    icon: Some(if done { "\u{2714}" } else { "\u{25EF}" }.into()),
                    icon_style: (!done).then(|| spoken(NOT_DONE)),
                    label: lesson.title.into(),
                    meta: vec![lesson.tagline.into()],
                    description: None,
                })
            })
            .collect()
    }

    fn is_done(&self, index: usize) -> bool {
        self.unlocked.iter().any(|id| id == LESSONS[index].id)
    }

    fn mark_done(&mut self, index: usize) {
        let id = LESSONS[index].id.to_string();
        if !self.unlocked.iter().any(|unlocked| *unlocked == id) {
            self.unlocked.push(id);
            save(&self.unlocked);
        }
    }

    pub(crate) fn key(&mut self, key: KeyEvent) -> Option<&'static str> {
        if let Some(index) = self.open {
            match key.code {
                KeyCode::Esc => self.open = None,
                KeyCode::Enter => {
                    self.mark_done(index);
                    self.open = None;
                }
                KeyCode::BackTab if LESSONS[index].id == "modes" => self.mode = (self.mode + 1) % MODES.len(),
                _ => {}
            }
            return None;
        }
        let Some(key) = super::option_list::read_key(LESSONS.len(), &self.reader, &mut self.cursor, key) else { return None };
        let last = LESSONS.len() - 1;
        match key.code {
            KeyCode::Esc => return Some(CLOSED),
            KeyCode::Up => self.cursor = if self.cursor == 0 { last } else { self.cursor - 1 },
            KeyCode::Down => self.cursor = if self.cursor == last { 0 } else { self.cursor + 1 },
            KeyCode::Enter => {
                self.open = Some(self.cursor);
                self.since = Instant::now();
            }
            _ => {}
        }
        None
    }

    pub(crate) fn lines(&self, width: usize, accent: Color, theme: &Theme) -> Vec<Line<'static>> {
        let dim = theme.dim_style();
        let claude = Style::default().fg(accent);
        // The dialog draws no divider colour of its own and no gap above it:
        // the command echo's own blank row is the only one (`powerup-panel`).
        let mut out = vec![Line::from(Span::raw("\u{2500}".repeat(width)))];
        let text_width = width.saturating_sub(4).max(1);
        if let Some(index) = self.open {
            let lesson = &LESSONS[index];
            out.push(Line::from(vec![Span::raw("  "), Span::styled(lesson.title, Style::default().add_modifier(Modifier::BOLD))]));
            if self.is_done(index) {
                out.push(Line::from(vec![Span::raw("  "), Span::styled("done", dim)]));
            }
            for block in lesson.body {
                out.push(Line::default());
                match block {
                    Block::Para(runs) => out.extend(runs_rows(runs, text_width, accent, theme, false)),
                    Block::Dim(runs) => out.extend(runs_rows(runs, text_width, accent, theme, true)),
                    Block::Demo(frames) => {
                        let at = if self.still { 0 } else { (self.since.elapsed().as_millis() / FRAME_MS) as usize % frames.len() };
                        out.extend(demo_box(frames[at], accent, theme));
                    }
                    Block::Modes => out.extend(self.modes_lines(text_width, accent, theme)),
                }
            }
            out.push(Line::default());
            out.push(Line::from(vec![Span::raw("  "), Span::styled("Enter to mark done \u{b7} Esc to go back", dim)]));
            return out;
        }
        let done = self.unlocked.len();
        let all = done == LESSONS.len();
        out.push(Line::from(vec![Span::raw("  "), Span::styled(TITLE, Style::default().add_modifier(Modifier::BOLD))]));
        out.push(Line::from(vec![Span::raw("  "), Span::styled(format!("{done}/{} done", LESSONS.len()), dim)]));
        out.push(Line::default());
        if all {
            out.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(DONE_INTRO, claude.add_modifier(Modifier::BOLD)),
            ]));
        } else {
            for row in super::misc_panels::wrap(INTRO, text_width) {
                out.push(Line::from(vec![Span::raw("  "), Span::styled(row, dim)]));
            }
        }
        out.push(Line::default());
        let width_left = width.saturating_sub(2);
        if let Some(read) = super::option_list::read_by_number(|| self.rows(), width_left, &self.reader) {
            out.extend(read.into_iter().map(|line| super::option_list::indent("  ", line)));
            out.push(Line::default());
            out.push(Line::from(vec![
                Span::raw("  "),
                Span::styled("\u{2191}/\u{2193} to navigate \u{b7} Enter to view \u{b7} Esc to close", dim),
            ]));
            return out;
        }
        let title_width = LESSONS.iter().map(|lesson| bun_width::width(lesson.title)).max().unwrap_or(0);
        for (index, lesson) in LESSONS.iter().enumerate() {
            let focused = index == self.cursor;
            let (mark, mark_style) = if self.is_done(index) {
                ("\u{2714}", Style::default().fg(theme.success).patch(spoken(Status::Success.label())))
            } else {
                ("\u{25EF}", dim.patch(spoken(NOT_DONE)))
            };
            let pad = " ".repeat(title_width - bun_width::width(lesson.title) + 3);
            out.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(if focused { "\u{276F} " } else { "  " }, Style::default().fg(theme.suggestion).patch(spoken(HIDDEN))),
                Span::styled(mark, mark_style),
                Span::raw(" "),
                Span::styled(lesson.title, if focused { Style::default().fg(theme.suggestion) } else { Style::default() }),
                Span::raw(pad),
                Span::styled(lesson.tagline, dim),
            ]));
        }
        out.push(Line::default());
        out.push(Line::from(vec![
            Span::raw("  "),
            Span::styled("\u{2191}/\u{2193} to navigate \u{b7} Enter to view \u{b7} Esc to close", dim),
        ]));
        out
    }

    fn modes_lines(&self, width: usize, accent: Color, theme: &Theme) -> Vec<Line<'static>> {
        let dim = theme.dim_style();
        let mut out = runs_rows(&[Text("Press "), Key("shift+tab"), Text(" to cycle permission modes. Each mode changes how much Claude asks before acting:")], width, accent, theme, false);
        out.push(Line::default());
        let (label, symbol, color) = MODES[self.mode];
        let symbol = if symbol.is_empty() { "  ".to_string() } else { format!("{symbol} ") };
        let body = vec![
            Line::from(Span::styled("Press shift+tab now", dim)),
            Line::from(Span::styled(format!("{symbol}{label}"), Style::default().fg(named_color(color, accent, theme)))),
        ];
        out.extend(framed(body, Some(("\u{273B} try it", Style::default().fg(accent))), theme));
        out.push(Line::default());
        let modes = [
            ("default", "success", " \u{2014} ask before every edit"),
            ("accept edits", "autoAccept", " \u{2014} edit freely, ask for commands"),
            ("plan", "planMode", " \u{2014} research and propose, never touch files"),
            ("auto", "warning", " \u{2014} Claude decides what is safe"),
        ];
        for (name, color, rest) in modes {
            out.push(Line::from(vec![
                Span::raw("    "),
                Span::styled(name, Style::default().fg(named_color(color, accent, theme))),
                Span::raw(rest),
            ]));
        }
        out.push(Line::default());
        let tail = [
            Text("Use "),
            Run::Text("plan"),
            Text(" for big refactors you want to review first. Use "),
            Run::Text("auto"),
            Text(" for long unattended tasks. Run "),
            Cmd("/permissions"),
            Text(" to pre-allow specific commands so Claude stops asking about them."),
        ];
        // The two mode names carry their mode colours inside the dim paragraph.
        let mut spans: Vec<(String, Style)> = Vec::new();
        for run in tail {
            match run {
                Text("plan") => spans.push(("plan".into(), Style::default().fg(theme.mode_plan))),
                Text("auto") => spans.push(("auto".into(), Style::default().fg(theme.warning))),
                Text(text) => spans.push((text.into(), dim)),
                Cmd(text) => spans.push((text.into(), Style::default().fg(theme.suggestion))),
                Key(text) => spans.push((text.into(), Style::default().fg(accent).add_modifier(Modifier::BOLD))),
            }
        }
        out.extend(styled_rows(&spans, width));
        out
    }
}

fn runs_rows(runs: &[Run], width: usize, accent: Color, theme: &Theme, dim: bool) -> Vec<Line<'static>> {
    let base = if dim { theme.dim_style() } else { Style::default() };
    let spans: Vec<(String, Style)> = runs
        .iter()
        .map(|run| match run {
            Text(text) => ((*text).to_string(), base),
            Key(text) => ((*text).to_string(), Style::default().fg(accent).add_modifier(Modifier::BOLD)),
            Cmd(text) => ((*text).to_string(), Style::default().fg(theme.suggestion)),
        })
        .collect();
    styled_rows(&spans, width)
}

fn styled_rows(runs: &[(String, Style)], width: usize) -> Vec<Line<'static>> {
    let plain: String = runs.iter().map(|(text, _)| text.as_str()).collect();
    let mut cells: Vec<Style> = Vec::new();
    for (text, style) in runs {
        cells.extend(text.chars().map(|_| *style));
    }
    let chars: Vec<char> = plain.chars().collect();
    let mut out = Vec::new();
    let mut offset = 0;
    for row in super::misc_panels::wrap(&plain, width) {
        let count = row.chars().count();
        let skipped = chars[offset..].iter().take_while(|ch| **ch == ' ').count().min(if offset > 0 { 1 } else { 0 });
        let start = offset + skipped;
        let end = (start + count).min(chars.len());
        let mut spans = vec![Span::raw("  ")];
        let mut run = String::new();
        let mut run_style = Style::default();
        for at in start..end {
            if cells[at] != run_style && !run.is_empty() {
                spans.push(Span::styled(std::mem::take(&mut run), run_style));
            }
            run_style = cells[at];
            run.push(chars[at]);
        }
        if !run.is_empty() {
            spans.push(Span::styled(run, run_style));
        }
        out.push(Line::from(spans));
        offset = end;
        while chars.get(offset) == Some(&' ') {
            offset += 1;
        }
    }
    out
}

fn markup_row(row: &str, accent: Color, theme: &Theme) -> Vec<Span<'static>> {
    let (dimmed, text) = match row.strip_prefix('#') {
        Some(rest) => (true, rest),
        None => (false, row),
    };
    let base = if dimmed { theme.dim_style() } else { Style::default() };
    let mut spans = Vec::new();
    let mut rest = text;
    while let Some(open) = rest.find('[') {
        let Some(colon) = rest[open..].find(':').map(|at| open + at) else { break };
        let Some(close) = rest[colon..].find(']').map(|at| colon + at) else { break };
        let name = &rest[open + 1..colon];
        if name.is_empty() || !name.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_') {
            break;
        }
        if open > 0 {
            spans.push(Span::styled(rest[..open].to_string(), base));
        }
        spans.push(Span::styled(rest[colon + 1..close].to_string(), base.fg(named_color(name, accent, theme))));
        rest = &rest[close + 1..];
    }
    if !rest.is_empty() || spans.is_empty() {
        spans.push(Span::styled(rest.to_string(), base));
    }
    spans
}

fn demo_box(frame: &str, accent: Color, theme: &Theme) -> Vec<Line<'static>> {
    let rows: Vec<Line<'static>> = frame.split('\n').map(|row| Line::from(markup_row(row, accent, theme))).collect();
    framed(rows, Some(("  \u{25D0} demo", theme.dim_style())), theme)
}

fn framed(rows: Vec<Line<'static>>, label: Option<(&str, Style)>, theme: &Theme) -> Vec<Line<'static>> {
    let inner = BOX_WIDTH - 2;
    let border = Style::default().fg(theme.dim);
    let mut out = Vec::new();
    out.push(Line::from(vec![
        Span::raw("  "),
        Span::styled(format!("\u{256D}{}\u{256E}", "\u{2500}".repeat(inner)), border),
    ]));
    for index in 0..3 {
        let mut spans = vec![Span::raw("  "), Span::styled("\u{2502}", border), Span::raw(" ")];
        let content = rows.get(index).cloned().unwrap_or_default();
        let used: usize = content.spans.iter().map(|span| bun_width::width(&span.content)).sum();
        let room = inner - 2;
        match (index, &label) {
            (0, Some((text, style))) => {
                let at = BOX_WIDTH - 11;
                let label_width = bun_width::width(text);
                spans.extend(content.spans);
                let pad = at.saturating_sub(1 + used);
                spans.push(Span::raw(" ".repeat(pad)));
                spans.push(Span::styled((*text).to_string(), *style));
                let tail = room.saturating_sub(pad + used + label_width);
                spans.push(Span::raw(" ".repeat(tail)));
            }
            _ => {
                spans.extend(content.spans);
                spans.push(Span::raw(" ".repeat(room.saturating_sub(used))));
            }
        }
        spans.push(Span::raw(" "));
        spans.push(Span::styled("\u{2502}", border));
        out.push(Line::from(spans));
    }
    out.push(Line::from(vec![
        Span::raw("  "),
        Span::styled(format!("\u{2570}{}\u{256F}", "\u{2500}".repeat(inner)), border),
    ]));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn there_are_ten_lessons_in_the_reference_order() {
        assert_eq!(LESSONS.len(), 10);
        assert_eq!(LESSONS[0].id, "at-mentions");
        assert_eq!(LESSONS[9].id, "model-dial");
        assert!(is_lesson("undo"));
        assert!(!is_lesson("nope"));
    }

    #[test]
    fn the_list_copy_is_the_reference_one() {
        assert_eq!(TITLE, "Power-ups");
        assert_eq!(CLOSED, "Power-ups closed");
        assert!(INTRO.starts_with("Each power-up teaches one thing"));
        assert!(INTRO.ends_with("mark it done."));
    }

    #[test]
    fn markup_rows_colour_their_brackets_and_dim_after_a_hash() {
        let theme = Theme::for_name("dark");
        let spans = markup_row("> what does [suggestion:@src/auth.ts] do?", Color::Reset, &theme);
        assert_eq!(spans.iter().map(|span| span.content.to_string()).collect::<Vec<_>>(), ["> what does ", "@src/auth.ts", " do?"]);
        assert_eq!(spans[1].style.fg, Some(theme.suggestion));
        let dimmed = markup_row("#press Esc Esc", Color::Reset, &theme);
        assert_eq!(dimmed[0].content, "press Esc Esc");
        assert_eq!(dimmed[0].style, theme.dim_style());
    }

    #[test]
    fn the_demo_box_is_forty_eight_columns_and_five_rows() {
        let theme = Theme::for_name("dark");
        let lines = framed(vec![Line::from("a")], Some(("  \u{25D0} demo", Style::default())), &theme);
        assert_eq!(lines.len(), 5);
        for line in &lines {
            assert_eq!(line.spans.iter().map(|span| bun_width::width(&span.content)).sum::<usize>(), BOX_WIDTH + 2);
        }
    }

    #[test]
    fn a_screen_reader_reads_the_lessons_by_number_and_opens_the_typed_one() {
        use crate::terminal_io::screen_reader;
        use crossterm::event::KeyModifiers;
        screen_reader::tag_labels(true);
        super::super::panel::set_screen_reader(Some(true));
        let theme = Theme::for_name("dark");
        let mut dialog = Dialog { unlocked: vec!["at-mentions".into()], open: None, cursor: 0, mode: 0, since: Instant::now(), still: true, reader: Default::default() };
        let text = |dialog: &Dialog| dialog.lines(80, Color::Reset, &theme).iter().map(|line| line.spans.iter().map(|span| span.content.to_string()).collect::<String>()).collect::<Vec<_>>();
        let read = text(&dialog);
        assert!(read.contains(&"  1. done: Talk to your codebase, @ files, line refs".to_string()), "{read:?}");
        assert!(read.contains(&"  2. not done: Steer with modes, shift+tab, plan, auto".to_string()), "{read:?}");
        assert!(read.iter().any(|line| line == "  Select with numbers [1-10]. Then Enter to submit:"), "{read:?}");
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        assert_eq!(dialog.key(key(KeyCode::Down)), None);
        assert_eq!(dialog.cursor, 0, "arrows move nothing");
        dialog.key(key(KeyCode::Char('2')));
        dialog.key(key(KeyCode::Enter));
        super::super::panel::set_screen_reader(None);
        screen_reader::tag_labels(false);
        assert_eq!(dialog.open, Some(1));
    }
}
