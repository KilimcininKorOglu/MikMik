use super::{context_usage_lines, ctx_compact, ctx_grid_shape, ctx_pct, ContentBlock, ContextUsage, Message, Theme};
use super::markdown::{self, ContextPalette};
use std::io::IsTerminal;
use std::fmt::Write;
use crate::api::BillingOrigin;

#[derive(Clone, Default, serde::Serialize)]
#[serde(transparent)]
pub(super) struct PendingContext {
    blocks: Vec<ContentBlock>,
    #[serde(skip)]
    origins: Vec<(usize, BillingOrigin, Option<usize>)>,
}

impl std::ops::Deref for PendingContext {
    type Target = [ContentBlock];
    fn deref(&self) -> &Self::Target { &self.blocks }
}

impl PendingContext {
    pub(super) fn push(&mut self, block: ContentBlock) {
        let offset = self.blocks.len();
        let index = matches!(&block, ContentBlock::Text { .. }).then_some(offset);
        self.origins.push((offset, BillingOrigin::User(index), None));
        self.blocks.push(block);
    }

    pub(super) fn push_meta(&mut self, block: ContentBlock) {
        self.blocks.push(block);
    }

    pub(super) fn first_origin(&self) -> Option<BillingOrigin> {
        self.origins.first().map(|(_, origin, _)| *origin)
    }

    pub(super) fn extend(&mut self, blocks: impl IntoIterator<Item = ContentBlock>) {
        for block in blocks { self.push(block); }
    }

    pub(super) fn clear(&mut self) {
        self.blocks.clear();
        self.origins.clear();
    }

    pub(super) fn keep_meta_since(&mut self, mark: usize) {
        let dropped: Vec<usize> = self.origins.iter().map(|(offset, ..)| *offset).filter(|offset| *offset >= mark).collect();
        if dropped.is_empty() {
            return;
        }
        self.origins.retain(|(offset, ..)| *offset < mark);
        let tail: Vec<ContentBlock> = self.blocks.drain(mark.min(self.blocks.len())..).collect();
        self.blocks.extend(tail.into_iter().enumerate().filter(|(index, _)| !dropped.contains(&(mark + index))).map(|(_, block)| block));
    }

    fn append_message(&mut self, message: Message) {
        let offset = self.blocks.len();
        match message.billing_origin {
            BillingOrigin::User(index) => self.origins.push((offset, BillingOrigin::User(index.map(|i| i + offset)), message.billing_text_len)),
            BillingOrigin::Unknown => self.origins.push((offset, BillingOrigin::Unknown, None)),
            BillingOrigin::Meta => {}
        }
        self.blocks.extend(message.content);
    }

    pub(super) fn insert_into(mut self, message: &mut Message, at: usize) {
        // An interrupted command can leave only its generated preamble. It
        // must not describe the next prompt as command output.
        while matches!(self.blocks.last(), Some(ContentBlock::Text { text, .. }) if text.starts_with("<local-command-caveat>"))
            && self.origins.last().is_none_or(|(offset, ..)| *offset < self.blocks.len() - 1)
        {
            self.blocks.pop();
        }
        let len = self.blocks.len();
        shift_origin(message, at, len);
        if let Some((_, origin, text_len)) = self.origins.first().copied() {
            message.billing_origin = match origin {
                BillingOrigin::User(index) => BillingOrigin::User(index.map(|i| i + at)),
                other => other,
            };
            message.billing_text_len = text_len;
        }
        message.content.splice(at..at, self.blocks);
    }

    fn into_message(self) -> Message {
        let mut message = Message::user_blocks(self.blocks);
        if let Some((_, origin, text_len)) = self.origins.first().copied() {
            message.billing_origin = origin;
            message.billing_text_len = text_len;
        } else {
            message.billing_origin = BillingOrigin::Meta;
        }
        message
    }
}

pub(super) fn shift_origin(message: &mut Message, at: usize, count: usize) {
    if let BillingOrigin::User(Some(index)) = &mut message.billing_origin {
        if *index >= at { *index += count; }
    }
}

pub(super) fn insert_meta(message: &mut Message, at: usize, block: ContentBlock) {
    message.insert_meta_block(at, block);
}

impl IntoIterator for PendingContext {
    type Item = ContentBlock;
    type IntoIter = std::vec::IntoIter<ContentBlock>;
    fn into_iter(self) -> Self::IntoIter { self.blocks.into_iter() }
}

impl FromIterator<ContentBlock> for PendingContext {
    fn from_iter<I: IntoIterator<Item = ContentBlock>>(iter: I) -> Self {
        let mut result = Self::default();
        result.extend(iter);
        result
    }
}

impl PendingContext {
    fn take_prefix(&mut self, end: usize) -> Self {
        let blocks = self.blocks.drain(..end).collect();
        let split = self.origins.partition_point(|(position, _, _)| *position < end);
        let remaining = self.origins.split_off(split);
        let origins = std::mem::replace(&mut self.origins, remaining);
        for (position, origin, _) in &mut self.origins {
            *position -= end;
            if let BillingOrigin::User(Some(index)) = origin { *index -= end; }
        }
        Self { blocks, origins }
    }
}

pub(super) fn restore_pending_messages(messages: &mut Vec<Message>, pending: PendingContext) {
    let start = messages.len();
    messages.extend(pending.blocks.into_iter().map(|block| {
        let mut message = Message::user_blocks(vec![block]);
        message.billing_origin = BillingOrigin::Meta;
        message
    }));
    for (position, origin, text_len) in pending.origins {
        match origin {
            BillingOrigin::User(Some(index)) => {
                if matches!(messages[start + index].billing_origin, BillingOrigin::Meta) {
                    messages[start + index].billing_origin = BillingOrigin::User(Some(0));
                    messages[start + index].billing_text_len = text_len;
                }
            }
            origin @ (BillingOrigin::User(None) | BillingOrigin::Unknown) if start + position < messages.len() => {
                if matches!(messages[start + position].billing_origin, BillingOrigin::Meta) {
                    messages[start + position].billing_origin = origin;
                    messages[start + position].billing_text_len = text_len;
                }
            }
            origin @ (BillingOrigin::User(None) | BillingOrigin::Unknown) => {
                let mut message = Message::user_blocks(Vec::new());
                message.billing_origin = origin;
                message.billing_text_len = text_len;
                messages.push(message);
            }
            BillingOrigin::Meta => {}
        }
    }
}

pub(super) fn pending_message(pending: PendingContext) -> Message { pending.into_message() }

pub(super) fn merge_pending(pending: PendingContext, message: &mut Message, at: usize) {
    pending.insert_into(message, at);
}

pub(super) fn take_pending(messages: &mut Vec<Message>) -> PendingContext {
    let mut index = 0;
    while index < messages.len() {
        let mut end = index;
        while let Some(len) = local_group_len(&messages[end..]) { end += len; }
        if end == index { index += 1; continue; }
        if end == messages.len() { return local_blocks(messages.drain(index..)); }
        if messages[end].role == "user" {
            let blocks = local_blocks(messages.drain(index..end));
            let message = &mut messages[index];
            let insert_at = message.content.iter().position(|block| match block {
                ContentBlock::Text { text, .. } => !text.starts_with("<system-reminder>"),
                _ => true,
            }).unwrap_or(message.content.len());
            blocks.insert_into(message, insert_at);
            index += 1;
        } else {
            let blocks = local_blocks(messages.drain(index..end));
            messages.insert(index, blocks.into_message());
            index += 2;
        }
    }
    PendingContext::default()
}

fn local_blocks(messages: impl Iterator<Item = Message>) -> PendingContext {
    let mut config_output = false;
    let mut pending = PendingContext::default();
    for mut message in messages {
        for (index, block) in message.content.iter_mut().enumerate() {
            if let ContentBlock::Text { text, .. } = block {
                let config_command = text.starts_with("<command-name>/config</command-name>");
                let rebuild_command = rebuilds_conversation(text);
                let config_stdout = config_output && text.starts_with("<local-command-stdout>");
                if (text.starts_with("<local-command-caveat>")
                    || text.starts_with("<command-name>/color</command-name>")
                    || config_command || rebuild_command || config_stdout) && !text.ends_with('\n') {
                    if matches!(message.billing_origin, BillingOrigin::User(Some(selected)) if selected == index)
                        && message.billing_text_len.is_none()
                    {
                        message.billing_text_len = Some(text.len());
                    }
                    text.push('\n');
                }
                config_output = config_command || rebuild_command;
            }
        }
        pending.append_message(message);
    }
    pending
}

fn rebuilds_conversation(text: &str) -> bool {
    text.starts_with("<command-name>/clear</command-name>") || text.starts_with("<command-name>/compact</command-name>")
}

pub(super) fn take_reconciled_prefix(pending: &mut PendingContext) -> PendingContext {
    match pending.iter().rposition(|block| matches!(block,
        ContentBlock::Text { text, .. } if text.starts_with("## Context Usage\n")
    )) {
        Some(end) => pending.take_prefix(end + 1),
        None => PendingContext::default(),
    }
}

pub(super) fn clear_context_only(messages: &[Message]) -> bool {
    messages.len() == 3
        && local_group_len(messages) == Some(3)
        && messages[1].text().starts_with("<command-name>/clear</command-name>")
}

fn local_group_len(messages: &[Message]) -> Option<usize> {
    if messages.is_empty() || messages[0].role != "user" {
        return None;
    }
    let command = messages[0].text();
    if matches!(messages[0].billing_origin, BillingOrigin::Meta) && command.starts_with("<local-command-caveat>") {
        if messages.len() >= 3 && messages[1].role == "user" && messages[2].role == "user"
            && rebuilds_conversation(&messages[1].text())
            && messages[2].text().starts_with("<local-command-stdout>")
        {
            return Some(3);
        }
        if messages.len() >= 2 && messages[1].role == "user"
            && (messages[1].text().starts_with("<command-name>/color</command-name>")
                || messages[1].text().starts_with("<command-name>/config</command-name>"))
        {
            return local_group_len(&messages[1..]).map(|len| len + 1);
        }
        return Some(1);
    }
    let has_stdout = messages.len() >= 2 && messages[1].role == "user"
        && messages[1].text().starts_with("<local-command-stdout>");
    if command.starts_with("<command-name>/color</command-name>") {
        Some(if has_stdout { 2 } else { 1 })
    } else if command.starts_with("<command-name>/config</command-name>") {
        Some(if has_stdout { 2 } else { 1 })
    } else if has_stdout && command.starts_with("<command-name>/context</command-name>")
        && messages.len() >= 3 && messages[2].role == "user"
        && messages[2].text().starts_with("## Context Usage\n")
    {
        Some(3)
    } else {
        None
    }
}

pub(super) fn command_display(text: &str) -> Option<String> {
    let text = if let Some(rest) = text.strip_prefix("<command-message>") {
        rest.split_once("</command-message>")?.1.trim_start()
    } else {
        text
    };
    let command = text.strip_prefix("<command-name>")?.split_once("</command-name>")?.0;
    if !command.starts_with('/') {
        return None;
    }
    let args = text.split_once("<command-args>")?.1.split_once("</command-args>")?.0;
    Some(if args.is_empty() { command.to_string() } else { format!("{command} {args}") })
}

pub(super) fn output_display(text: &str) -> Option<String> {
    let (open, close) = if text.starts_with("<local-command-stdout>") {
        ("<local-command-stdout>", "</local-command-stdout>")
    } else {
        ("<local-command-stderr>", "</local-command-stderr>")
    };
    let text = text.strip_prefix(open)?.split_once(close)?.0;
    let mut chars = text.chars();
    let mut plain = String::new();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            if chars.next() == Some('[') {
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
        } else {
            plain.push(ch);
        }
    }
    Some(plain.strip_prefix(' ').unwrap_or(&plain).to_string())
}

pub(super) fn blocks(usage: &ContextUsage, theme: &Theme) -> (String, String, Vec<ContentBlock>) {
    let command = format!("<command-name>/context</command-name>\n            <command-message>context</command-message>\n            <command-args>{}</command-args>", usage.args);
    let stdout = stdout(usage, theme);
    let report = markdown(usage);
    let blocks = vec![
        ContentBlock::text(format!("{command}\n")),
        ContentBlock::text(format!("<local-command-stdout>{stdout}</local-command-stdout>\n")),
        ContentBlock::text(report.clone()),
    ];
    (stdout, report, blocks)
}

fn markdown(usage: &ContextUsage) -> String {
    let percentage = (usage.used as f64 / usage.window as f64 * 100.0).round() as u64;
    let mut out = format!("## Context Usage\n\n**Model:** {}  \n**Tokens:** {} / {} ({percentage}%)\n\n### Estimated usage by category\n\n| Category | Tokens | Percentage |\n|----------|--------|------------|\n", usage.model_id, ctx_compact(usage.used), ctx_compact(usage.window));
    let category = |name: &str| usage.categories.iter().find(|row| row.0 == name).map(|row| row.1).unwrap_or(0);
    let deferred_mcp: u64 = usage.mcp_deferred.iter().map(|row| row.1).sum();
    let deferred_system: u64 = usage.system_deferred.iter().map(|row| row.1).sum();
    for (name, tokens) in [
        ("System prompt", category("System prompt")),
        ("System tools", category("System tools")),
        ("MCP tools", category("MCP tools")),
        ("MCP server instructions", category("MCP server instructions")),
        ("MCP tools (deferred)", deferred_mcp),
        ("System tools (deferred)", deferred_system),
        ("Custom agents", category("Custom agents")),
        ("Memory files", category("Memory files")),
        ("Skills", category("Skills")),
        ("Messages", category("Messages")),
        ("Free space", usage.free),
        ("Autocompact buffer", usage.buffer),
    ] {
        if tokens > 0 {
            let _ = writeln!(out, "| {name} | {} | {}% |", ctx_compact(tokens), ctx_pct(tokens, usage.window));
        }
    }
    let deferred = !usage.mcp_deferred.is_empty();
    let server_of = |name: &str| name.strip_prefix("mcp__").and_then(|rest| rest.split_once("__")).map(|pair| pair.0).unwrap_or("").to_string();
    let tools: Vec<(String, String, u64)> = if deferred {
        usage.mcp_loaded.iter().map(|(name, tokens)| (name.clone(), server_of(name), *tokens)).collect()
    } else {
        usage.mcp_loaded.iter().chain(usage.mcp_deferred.iter()).map(|(name, tokens)| (name.clone(), server_of(name), *tokens)).collect()
    };
    if !tools.is_empty() {
        out.push_str("\n### MCP Tools\n\n| Tool | Server | Tokens |\n|------|--------|--------|\n");
        let (kept, more) = bounded(tools, |row| row.2, ctx_compact);
        for (name, server, tokens) in kept {
            let _ = writeln!(out, "| {name} | {server} | {} |", ctx_compact(tokens));
        }
        out.push_str(&more);
    }
    if deferred {
        let mut servers: Vec<(String, usize, u64)> = Vec::new();
        for (name, tokens) in &usage.mcp_deferred {
            let server = server_of(name);
            match servers.iter_mut().find(|row| row.0 == server) {
                Some(row) => {
                    row.1 += 1;
                    row.2 += tokens;
                }
                None => servers.push((server, 1, *tokens)),
            }
        }
        out.push_str("\n### Other MCP tools, by server\n\n| Server | Tools | Tokens if all were loaded |\n|--------|-------|---------------------------|\n");
        let (kept, more) = bounded(servers, |row| row.2, ctx_compact);
        for (server, count, tokens) in kept {
            let _ = writeln!(out, "| {server} | {count} | {} |", ctx_compact(tokens));
        }
        out.push_str(&more);
    }
    if !usage.agents.is_empty() {
        out.push_str("\n### Custom Agents\n\n| Agent Type | Source | Tokens |\n|------------|--------|--------|\n");
        let (kept, more) = bounded(usage.agents.iter().collect(), |row| row.2, ctx_compact);
        for (name, source, tokens) in kept {
            let _ = writeln!(out, "| {name} | {source} | {} |", ctx_compact(*tokens));
        }
        out.push_str(&more);
    }
    if !usage.memory.is_empty() {
        out.push_str("\n### Memory Files\n\n| Type | Path | Tokens |\n|------|------|--------|\n");
        let (kept, more) = bounded(usage.memory.iter().zip(&usage.memory_paths).collect(), |row| row.0 .1, ctx_compact);
        for ((_, tokens), (path, source)) in kept {
            let _ = writeln!(out, "| {source} | {path} | {} |", ctx_compact(*tokens));
        }
        out.push_str(&more);
    }
    if !usage.skills.is_empty() {
        out.push_str("\n### Skills\n\n| Skill | Source | Tokens |\n|-------|--------|--------|\n");
        let (kept, more) = bounded(usage.skills.iter().collect(), |row| row.2, skill_tokens);
        for (name, source, tokens) in kept {
            let _ = writeln!(out, "| {name} | {source} | {} |", skill_tokens(*tokens));
        }
        out.push_str(&more);
    }
    out.push_str("\n\n");
    out
}

fn skill_tokens(tokens: u64) -> String {
    if tokens < 20 { "< 20".to_string() } else { format!("~{}", (tokens as f64 / 10.0).round() as u64 * 10) }
}

const TABLE_ROWS: usize = 10;

fn bounded<T>(rows: Vec<T>, tokens: impl Fn(&T) -> u64, format: impl Fn(u64) -> String) -> (Vec<T>, String) {
    if rows.len() <= TABLE_ROWS {
        return (rows, String::new());
    }
    let mut rows = rows;
    rows.sort_by_key(|row| std::cmp::Reverse(tokens(row)));
    let rest = rows.split_off(TABLE_ROWS);
    let sum: u64 = rest.iter().map(&tokens).sum();
    (rows, format!("| and {} more |  | {} |\n", rest.len(), format(sum)))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Ink {
    Rgb(u8, u8, u8),
    Indexed(u8),
    Ansi(u8),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct ReportStyle {
    ink: Ink,
    faint: bool,
}

impl ReportStyle {
    fn rgb(r: u8, g: u8, b: u8, truecolor: bool) -> Self {
        let ink = if truecolor {
            Ink::Rgb(r, g, b)
        } else if let ratatui::style::Color::Indexed(index) = markdown::color(r, g, b) {
            Ink::Indexed(index)
        } else {
            unreachable!("RGB quantization returns an indexed color")
        };
        Self { ink, faint: false }
    }

    fn ansi(code: u8, faint: bool) -> Self {
        Self { ink: Ink::Ansi(code), faint }
    }

    pub(super) fn style(self) -> ratatui::style::Style {
        use ratatui::style::{Color, Modifier, Style};
        let color = match self.ink {
            Ink::Rgb(r, g, b) => Color::Rgb(r, g, b),
            Ink::Indexed(index) => Color::Indexed(index),
            Ink::Ansi(code) => match code {
                32 => Color::Green,
                33 => Color::Yellow,
                34 => Color::Blue,
                35 => Color::Magenta,
                36 => Color::Cyan,
                37 => Color::Gray,
                90 => Color::DarkGray,
                91 => Color::LightRed,
                92 => Color::LightGreen,
                93 => Color::LightYellow,
                94 => Color::LightBlue,
                95 => Color::LightMagenta,
                96 => Color::LightCyan,
                _ => unreachable!("context palette uses known ANSI colors"),
            },
        };
        let style = Style::default().fg(color);
        if self.faint { style.add_modifier(Modifier::DIM) } else { style }
    }

    pub(super) fn unfaint(mut self) -> Self {
        self.faint = false;
        self
    }

    fn open(self, out: &mut String) {
        match self.ink {
            Ink::Rgb(r, g, b) => { let _ = write!(out, "\x1b[38;2;{r};{g};{b}m"); }
            Ink::Indexed(index) => { let _ = write!(out, "\x1b[38;5;{index}m"); }
            Ink::Ansi(code) => { let _ = write!(out, "\x1b[{code}m"); }
        }
        if self.faint { out.push_str("\x1b[2m"); }
    }

    fn close(self, out: &mut String) {
        if self.faint { out.push_str("\x1b[22m"); }
        out.push_str("\x1b[39m");
    }

    fn paint(self, text: &str) -> String {
        let mut out = String::new();
        self.open(&mut out);
        out.push_str(text);
        self.close(&mut out);
        out
    }
}

#[derive(Clone, Copy)]
pub(super) struct ReportPalette {
    categories: [ReportStyle; 8],
    pub(super) dim: ReportStyle,
}

impl ReportPalette {
    pub(super) fn new(theme: &Theme, truecolor: bool) -> Self {
        use ContextPalette::*;
        let ansi = |codes: [u8; 8], dim, faint| Self {
            categories: codes.map(|code| ReportStyle::ansi(code, false)),
            dim: ReportStyle::ansi(dim, faint),
        };
        let rgb = |colors: [(u8, u8, u8); 8], dim: (u8, u8, u8)| Self {
            categories: colors.map(|(r, g, b)| ReportStyle::rgb(r, g, b, truecolor)),
            dim: ReportStyle::rgb(dim.0, dim.1, dim.2, truecolor),
        };
        match theme.context_palette {
            Dark => rgb([(136,136,136), (153,153,153), (8,145,178), (22,163,74),
                         (177,185,249), (215,119,87), (255,193,7), (130,125,189)], (153,153,153)),
            Light => rgb([(138,138,138), (102,102,102), (8,145,178), (22,163,74),
                          (87,105,247), (215,119,87), (150,108,30), (130,125,189)], (102,102,102)),
            DarkDaltonized => rgb([(136,136,136), (153,153,153), (102,204,204), (102,255,102),
                                   (153,204,255), (255,153,51), (255,204,0), (178,102,255)], (153,153,153)),
            LightDaltonized => rgb([(138,138,138), (102,102,102), (0,178,178), (0,204,0),
                                    (51,102,255), (255,153,51), (255,153,0), (128,0,128)], (102,102,102)),
            DarkAnsi => ansi([37,37,96,92,94,91,93,95], 37, true),
            LightAnsi => ansi([37,90,36,32,34,91,33,35], 90, false),
        }
    }

    pub(super) fn category(self, name: &str) -> ReportStyle {
        let index = match name {
            "System prompt" => 0,
            "System tools" => 1,
            "MCP tools" => 2,
            "MCP server instructions" => 3,
            "Custom agents" => 4,
            "Memory files" => 5,
            "Skills" => 6,
            "Messages" => 7,
            _ => return self.dim,
        };
        self.categories[index]
    }
}

fn stdout(usage: &ContextUsage, theme: &Theme) -> String {
    let truecolor = crate::daemon_client::claude_color_level(std::io::stdout().is_terminal()) >= 3;
    let palette = ReportPalette::new(theme, truecolor);
    let (cols, rows) = ctx_grid_shape(usage.width.max(20), usage.window);
    let total = cols * rows;
    let mut colors = Vec::new();
    for (name, tokens) in &usage.categories {
        let squares = ((*tokens as f64 / usage.window as f64 * total as f64).round() as usize).max(1).min(total);
        for _ in 0..squares {
            if colors.len() < total { colors.push(palette.category(name)); }
        }
    }
    colors.resize(total, palette.dim);
    let mut cell = 0usize;
    let mut lines = Vec::new();
    for (index, line) in context_usage_lines(usage, usage.width, theme).into_iter().enumerate() {
        if index == 0 {
            lines.push(" \x1b[1mContext Usage\x1b[22m".to_string());
            continue;
        }
        let text: String = line.spans.into_iter().map(|span| span.content.into_owned()).collect();
        let indent = if usage.width <= 40 { "    " } else { "     " };
        let text = text.strip_prefix(indent).unwrap_or(&text);
        if text.is_empty() {
            lines.push(String::new());
            continue;
        }
        if text.chars().next().map_or(false, |glyph| matches!(glyph, '⛀' | '⛁' | '⛶' | '⛝')) {
            let chars: Vec<char> = text.chars().collect();
            let mut output = String::new();
            let mut color: Option<ReportStyle> = None;
            for i in 0..cols {
                let Some(glyph) = chars.get(i * 2) else { break };
                let mut current = *colors.get(cell).unwrap_or(&palette.dim);
                if *glyph == '⛝' {
                    current.faint = false;
                }
                if color != Some(current) {
                    if let Some(previous) = color {
                        if previous.faint { output.push_str("\x1b[22m"); }
                        if previous.ink == current.ink {
                            if current.faint { output.push_str("\x1b[2m"); }
                        } else {
                            current.open(&mut output);
                        }
                    } else {
                        current.open(&mut output);
                    }
                    color = Some(current);
                }
                output.push(*glyph);
                output.push(' ');
                cell += 1;
            }
            if let Some(style) = color { style.close(&mut output); }
            let suffix: String = chars.iter().skip(cols * 2).collect();
            output.push_str(&format_right(&suffix, cell == cols, palette));
            lines.push(output);
        } else {
            lines.push(format_section(text, palette));
        }
    }
    lines.join("\n")
}

fn format_right(text: &str, model: bool, palette: ReportPalette) -> String {
    if text.trim().is_empty() { return String::new(); }
    let leading = text.len() - text.trim_start().len();
    let body = text.trim_start();
    let prefix = " ".repeat(leading);
    if model { return format!("{prefix}{body}"); }
    if body == "Estimated usage by category" {
        let mut output = prefix;
        palette.dim.open(&mut output);
        output.push_str("\x1b[3m");
        output.push_str(body);
        output.push_str("\x1b[23m");
        palette.dim.close(&mut output);
        return output;
    }
    if let Some(rest) = body.strip_prefix("⛁ ").or_else(|| body.strip_prefix("⛶ ")) {
        if let Some((name, count)) = rest.split_once(": ") {
            let glyph = body.chars().next().unwrap();
            let style = palette.category(name);
            return format!("{prefix}{} {name}: {}", style.paint(&glyph.to_string()), palette.dim.paint(count));
        }
    }
    if let Some(rest) = body.strip_prefix("⛝") {
        if palette.dim.faint {
            let mut output = prefix;
            ReportStyle { faint: false, ..palette.dim }.open(&mut output);
            output.push('⛝');
            output.push_str("\x1b[2m");
            output.push_str(rest);
            palette.dim.close(&mut output);
            return output;
        }
    }
    format!("{prefix}{}", palette.dim.paint(body))
}

fn format_section(text: &str, palette: ReportPalette) -> String {
    let body = text.trim_start();
    if body.starts_with("⛶ Free space: ") || body.starts_with("⛝ Autocompact buffer: ") {
        return format_right(text, false, palette);
    }
    if let Some(rest) = text.strip_prefix("Auto-compact window: ") {
        return format!("\x1b[1mAuto-compact window: \x1b[22m{rest}");
    }
    if let Some((title, suffix)) = text.split_once(" · ") {
        if matches!(title, "MCP tools" | "Custom agents" | "Memory files" | "Skills") {
            return format!("\x1b[1m{title}\x1b[22m{}", palette.dim.paint(&format!(" · {suffix}")));
        }
    }
    if let Some(rest) = text.strip_prefix('├').or_else(|| text.strip_prefix('└')) {
        let branch = text.chars().next().unwrap();
        if let Some((name, count)) = rest.trim_start().split_once(": ") {
            return format!("{} {name}: {}", palette.dim.paint(&branch.to_string()), palette.dim.paint(count));
        }
        return format!("{} {}", palette.dim.paint(&branch.to_string()), palette.dim.paint(rest.trim_start()));
    }
    palette.dim.paint(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta_user(text: &str) -> Message {
        let mut message = Message::user(text);
        message.billing_origin = BillingOrigin::Meta;
        message
    }

    #[test]
    fn the_meta_report_keeps_ten_rows_and_sums_deferred_tools_by_server() {
        let skills: Vec<(String, &'static str, u64)> = (1..=12).map(|n| (format!("s{n}"), "Project", n * 100)).collect();
        let usage = ContextUsage {
            id: 0,
            count_error: None,
            counting: false,
            args: String::new(),
            model: "Haiku".into(),
            model_id: "claude-haiku".into(),
            used: 10_000,
            window: 200_000,
            buffer: 0,
            free: 190_000,
            window_label: None,
            categories: Vec::new(),
            mcp_loaded: vec![("mcp__alpha__read".into(), 300)],
            mcp_available: Vec::new(),
            mcp_deferred: vec![("mcp__beta__a".into(), 100), ("mcp__gamma__b".into(), 50), ("mcp__beta__c".into(), 200)],
            system_deferred: Vec::new(),
            agents: Vec::new(),
            memory: Vec::new(),
            memory_paths: Vec::new(),
            skills,
            tools: Vec::new(),
            expanded: false,
            width: 80,
        };
        let report = markdown(&usage);
        assert!(report.contains("| mcp__alpha__read | alpha | 300 |\n"), "{report}");
        assert!(!report.contains("| mcp__beta__a |"), "deferred tools are not listed one by one");
        assert!(report.contains(
            "### Other MCP tools, by server\n\n| Server | Tools | Tokens if all were loaded |\n|--------|-------|---------------------------|\n| beta | 2 | 300 |\n| gamma | 1 | 50 |\n"
        ), "{report}");
        let skills = report.split("### Skills").nth(1).unwrap();
        let rows: Vec<&str> = skills.lines().filter(|line| line.starts_with("| s")).collect();
        assert_eq!(rows.len(), 10);
        assert_eq!(rows[0], "| s12 | Project | ~1200 |");
        assert!(skills.contains("| and 2 more |  | ~300 |\n"), "{skills}");
    }

    #[test]
    fn report_palette_uses_theme_and_terminal_capability() {
        let dark = Theme::for_name("dark");
        let indexed = ReportPalette::new(&dark, false);
        let rgb = ReportPalette::new(&dark, true);
        assert_eq!(indexed.category("MCP tools").paint("⛁"), "\x1b[38;5;37m⛁\x1b[39m");
        assert_eq!(rgb.category("MCP tools").paint("⛁"), "\x1b[38;2;8;145;178m⛁\x1b[39m");
        assert_eq!(ReportPalette::new(&Theme::for_name("light-daltonized"), true)
            .category("MCP server instructions").paint("⛁"), "\x1b[38;2;0;204;0m⛁\x1b[39m");
        assert_eq!(ReportPalette::new(&Theme::for_name("dark-ansi"), true)
            .category("MCP tools").paint("⛁"), "\x1b[96m⛁\x1b[39m");
    }

    #[test]
    fn ansi_dark_report_preserves_faint_boundaries() {
        let palette = ReportPalette::new(&Theme::for_name("dark-ansi"), true);
        assert_eq!(format_right("  ⛶ Free space: 937k", false, palette),
            "  \x1b[37m\x1b[2m⛶\x1b[22m\x1b[39m Free space: \x1b[37m\x1b[2m937k\x1b[22m\x1b[39m");
        assert_eq!(format_right("  ⛝ Autocompact buffer: 33k", false, palette),
            "  \x1b[37m⛝\x1b[2m Autocompact buffer: 33k\x1b[22m\x1b[39m");
    }

    #[test]
    fn pending_origin_survives_caveat_and_leading_reminders() {
        let mut pending = PendingContext::default();
        pending.push_meta(ContentBlock::text("<local-command-caveat>generated</local-command-caveat>"));
        pending.push(ContentBlock::text("<command-name>/config</command-name>"));
        pending.push(ContentBlock::text("<local-command-stdout>ok</local-command-stdout>"));
        let mut next = Message::user("next");
        next.insert_meta_block(0, ContentBlock::text("<system-reminder>generated</system-reminder>"));
        pending.insert_into(&mut next, 1);
        assert!(matches!(next.billing_origin, BillingOrigin::User(Some(2))));
        assert!(matches!(&next.content[2], ContentBlock::Text { text, .. } if text.starts_with("<command-name>/config")));
    }
    #[test]
    fn resumed_prefix_length_survives_pending_reconstruction_and_merge() {
        let original = "<command-name>/color</command-name>";
        let mut resumed = Message::user(format!("{original}\n"));
        resumed.billing_text_len = Some(original.len());
        let mut history = vec![resumed];
        let pending = take_pending(&mut history);
        let mut restored = Vec::new();
        restore_pending_messages(&mut restored, pending);
        let pending = take_pending(&mut restored);
        let mut next = Message::user("next");
        next.insert_meta_block(0, ContentBlock::text("reminder"));
        pending.insert_into(&mut next, 1);
        assert!(matches!(next.billing_origin, BillingOrigin::User(Some(1))));
        assert_eq!(next.billing_text_len, Some(original.len()));
        assert!(matches!(&next.content[1], ContentBlock::Text { text, .. } if text == &format!("{original}\n")));
    }

    #[test]
    fn local_normalization_preserves_original_command_length() {
        let command = "<command-name>/color</command-name>";
        let mut history = vec![Message::user(command)];
        let pending = take_pending(&mut history);
        let mut next = Message::user("next");
        pending.insert_into(&mut next, 0);
        assert_eq!(next.billing_text_len, Some(command.len()));
        assert!(matches!(&next.content[0], ContentBlock::Text { text, .. } if text == &format!("{command}\n")));
    }

    #[test]
    fn literal_caveat_is_still_an_eligible_user_message() {
        let mut pending = PendingContext::default();
        pending.push(ContentBlock::text("<local-command-caveat>user text</local-command-caveat>"));
        let mut next = Message::user("next");
        pending.insert_into(&mut next, 0);
        assert!(matches!(next.billing_origin, BillingOrigin::User(Some(0))));
    }
    #[test]
    fn literal_caveat_is_not_grouped_as_generated_context() {
        let mut messages = vec![Message::user("<local-command-caveat>literal</local-command-caveat>")];
        assert!(take_pending(&mut messages).is_empty());
        assert_eq!(messages.len(), 1);
        assert!(matches!(messages[0].billing_origin, BillingOrigin::User(Some(0))));
    }

    #[test]
    fn unknown_origin_survives_restore_split_and_merge() {
        let mut pending = PendingContext::default();
        pending.push(ContentBlock::text("## Context Usage\nreport"));
        let mut unknown = Message::user("<command-name>/color</command-name>\n");
        unknown.billing_origin = BillingOrigin::Unknown;
        pending.append_message(unknown);
        let prefix = take_reconciled_prefix(&mut pending);
        assert!(matches!(pending_message(prefix).billing_origin, BillingOrigin::User(Some(0))));
        let mut restored = Vec::new();
        restore_pending_messages(&mut restored, pending);
        let pending = take_pending(&mut restored);
        let mut next = Message::user("next");
        pending.insert_into(&mut next, 0);
        assert!(matches!(next.billing_origin, BillingOrigin::Unknown));
    }

    #[test]
    fn empty_first_user_never_falls_through_to_later_text() {
        let mut pending = PendingContext::default();
        pending.append_message(Message::user_blocks(vec![ContentBlock::tool_result("id", "result", false)]));
        pending.push(ContentBlock::text("later"));
        let mut next = Message::user("next");
        pending.insert_into(&mut next, 0);
        assert!(matches!(next.billing_origin, BillingOrigin::User(None)));
    }

    #[test]
    fn reconciliation_preserves_next_pending_command_origin() {
        let mut pending = PendingContext::default();
        pending.push(ContentBlock::text("first"));
        pending.push(ContentBlock::text("## Context Usage\nreport"));
        pending.push_meta(ContentBlock::text("generated caveat"));
        pending.push(ContentBlock::text("<command-name>/color</command-name>"));
        let prefix = take_reconciled_prefix(&mut pending);
        assert!(matches!(pending_message(prefix).billing_origin, BillingOrigin::User(Some(0))));
        let mut next = Message::user("next");
        pending.insert_into(&mut next, 0);
        assert!(matches!(next.billing_origin, BillingOrigin::User(Some(1))));
    }

    #[test]
    fn metadata_is_not_serialized_with_pending_blocks() {
        let mut pending = PendingContext::default();
        pending.push_meta(ContentBlock::text("generated"));
        pending.push(ContentBlock::text("user"));
        assert_eq!(serde_json::to_value(&pending).unwrap(), serde_json::to_value(&pending.blocks).unwrap());
    }

    fn group() -> Vec<Message> {
        vec![
            Message::user("<command-name>/context</command-name>\n"),
            Message::user("<local-command-stdout>actual panel</local-command-stdout>\n"),
            Message::user("## Context Usage\n\nactual report\n"),
        ]
    }

    #[test]
    fn restores_pending_context_without_a_turn() {
        let mut messages = group();
        let pending = take_pending(&mut messages);
        assert!(messages.is_empty());
        assert_eq!(pending.len(), 3);
    }

    #[test]
    fn joins_context_after_initial_reminder_and_before_prompt() {
        let mut messages = group();
        messages.push(Message::user_blocks(vec![
            ContentBlock::text("<system-reminder>instructions</system-reminder>"),
            ContentBlock::text("hello"),
        ]));
        assert!(take_pending(&mut messages).is_empty());
        assert_eq!(messages.len(), 1);
        let text: Vec<&str> = messages[0].content.iter().filter_map(|block| match block {
            ContentBlock::Text { text, .. } => Some(text.as_str()),
            _ => None,
        }).collect();
        assert_eq!(text[0], "<system-reminder>instructions</system-reminder>");
        assert!(text[1].starts_with("<command-name>/context"));
        assert!(text[2].starts_with("<local-command-stdout>"));
        assert!(text[3].starts_with("## Context Usage"));
        assert_eq!(text[4], "hello");
    }

    #[test]
    fn folds_mixed_color_and_context_into_the_prompt() {
        let mut messages = vec![
            Message::user("<command-name>/color</command-name>\n"),
            Message::user("<local-command-stdout>Session color set to: red</local-command-stdout>\n"),
        ];
        messages.extend(group());
        messages.push(Message::user_blocks(vec![
            ContentBlock::text("<system-reminder>instructions</system-reminder>"),
            ContentBlock::text("hello"),
        ]));
        assert!(take_pending(&mut messages).is_empty());
        assert_eq!(messages.len(), 1);
        let text: Vec<&str> = messages[0].content.iter().filter_map(|block| match block {
            ContentBlock::Text { text, .. } => Some(text.as_str()),
            _ => None,
        }).collect();
        assert_eq!(text.len(), 7);
        assert_eq!(text[0], "<system-reminder>instructions</system-reminder>");
        assert!(text[1].starts_with("<command-name>/color"));
        assert!(text[2].starts_with("<local-command-stdout>Session color"));
        assert!(text[3].starts_with("<command-name>/context"));
        assert!(text[4].starts_with("<local-command-stdout>"));
        assert!(text[5].starts_with("## Context Usage"));
        assert_eq!(text[6], "hello");
    }

    #[test]
    fn reconciliation_keeps_colors_after_context_pending() {
        let mut messages = vec![
            Message::user("<command-name>/color</command-name>\n"),
            Message::user("<local-command-stdout>first</local-command-stdout>\n"),
        ];
        messages.extend(group());
        messages.extend([
            Message::user("<command-name>/color</command-name>\n"),
            Message::user("<local-command-stdout>second</local-command-stdout>\n"),
        ]);
        let mut pending = take_pending(&mut messages);
        let reconciled = take_reconciled_prefix(&mut pending);
        assert_eq!(reconciled.len(), 5);
        assert_eq!(pending.len(), 2);
        assert!(matches!(&pending[0], ContentBlock::Text { text, .. } if text.starts_with("<command-name>/color")));
    }

    #[test]
    fn clear_context_joins_first_prompt_once_after_attribution() {
        let mut history = vec![
            meta_user(super::super::LOCAL_COMMAND_CAVEAT),
            Message::user("<command-name>/clear</command-name>\n            <command-message>clear</command-message>\n            <command-args></command-args>"),
            Message::user("<local-command-stdout></local-command-stdout>"),
        ];
        assert!(clear_context_only(&history));
        let mut next = Message::user_blocks(vec![
            ContentBlock::text("<system-reminder>attribution</system-reminder>\n"),
            ContentBlock::text("next question"),
        ]);
        super::super::fold_print_local_commands(&mut history, &mut next);
        assert!(history.is_empty());
        assert_eq!(next.content.len(), 5);
        assert!(matches!(&next.content[0], ContentBlock::Text { text, .. } if text.starts_with("<system-reminder>")));
        assert!(matches!(&next.content[1], ContentBlock::Text { text, .. } if text.starts_with("<local-command-caveat>") && text.ends_with('\n')));
        assert!(matches!(&next.content[2], ContentBlock::Text { text, .. } if text.starts_with("<command-name>/clear</command-name>") && text.ends_with('\n')));
        assert!(matches!(&next.content[3], ContentBlock::Text { text, .. } if text.starts_with("<local-command-stdout>") && text.ends_with('\n')));
        assert!(matches!(&next.content[4], ContentBlock::Text { text, .. } if text == "next question"));
        super::super::fold_print_local_commands(&mut history, &mut next);
        assert_eq!(next.content.len(), 5);
    }

    #[test]
    fn compact_rows_after_the_kept_round_lead_the_next_prompt() {
        let turn = crate::localcmd::compacted("");
        let mut history = vec![
            Message::user("summary"),
            Message::assistant_blocks(vec![ContentBlock::text("DONE")]),
        ];
        history.extend(super::super::local_command_messages(&turn));
        assert!(!clear_context_only(&history[2..]));
        let mut next = Message::user("three");
        super::super::fold_print_local_commands(&mut history, &mut next);
        assert_eq!(history.len(), 2);
        let texts: Vec<&str> = next.content.iter().filter_map(|block| match block {
            ContentBlock::Text { text, .. } => Some(text.as_str()),
            _ => None,
        }).collect();
        assert_eq!(texts, [
            super::super::LOCAL_COMMAND_CAVEAT,
            "<command-name>/compact</command-name>\n            <command-message>compact</command-message>\n            <command-args></command-args>\n",
            "<local-command-stdout>Compacted </local-command-stdout>\n",
            "three",
        ]);
    }

    #[test]
    fn ordinary_clear_like_user_text_is_not_local_context() {
        let text = "<command-name>/clear</command-name>";
        let mut history = vec![Message::user(text), Message::assistant_blocks(vec![ContentBlock::text("answer")])];
        let mut next = Message::user("next");
        super::super::fold_print_local_commands(&mut history, &mut next);
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].text(), text);
        assert_eq!(next.text(), "next");
    }

    #[test]
    fn folds_print_color_caveat_with_the_command() {
        let mut messages = vec![
            meta_user("<local-command-caveat>local</local-command-caveat>"),
            Message::user("<command-name>/color</command-name>"),
            Message::user("<local-command-stdout>red</local-command-stdout>\n"),
        ];
        let pending = take_pending(&mut messages);
        assert!(messages.is_empty());
        assert_eq!(pending.len(), 3);
        assert!(matches!(&pending[0], ContentBlock::Text { text, .. } if text == "<local-command-caveat>local</local-command-caveat>\n"));
        assert!(matches!(&pending[1], ContentBlock::Text { text, .. } if text == "<command-name>/color</command-name>\n"));
    }

    #[test]
    fn restores_config_caveat_command_and_ansi_output_as_pending_context() {
        let mut messages = vec![
            meta_user("<local-command-caveat>local</local-command-caveat>"),
            Message::user("<command-name>/config</command-name>\n            <command-message>config</command-message>\n            <command-args></command-args>"),
            Message::user("<local-command-stdout>Set verbose to \x1b[1mtrue\x1b[22m</local-command-stdout>"),
        ];
        let pending = take_pending(&mut messages);
        assert!(messages.is_empty());
        assert_eq!(pending.len(), 3);
        assert!(matches!(&pending[0], ContentBlock::Text { text, .. } if text.ends_with("</local-command-caveat>\n")));
        assert!(matches!(&pending[1], ContentBlock::Text { text, .. } if text.ends_with("</command-args>\n")));
        assert!(matches!(&pending[2], ContentBlock::Text { text, .. } if text == "<local-command-stdout>Set verbose to \x1b[1mtrue\x1b[22m</local-command-stdout>\n"));
    }

    #[test]
    fn resumed_config_group_joins_the_next_user_prompt_once() {
        let mut messages = vec![
            meta_user("<local-command-caveat>local</local-command-caveat>"),
            Message::user("<command-name>/config</command-name>"),
            Message::user("<local-command-stdout>Set verbose to true</local-command-stdout>"),
            Message::user("next question"),
        ];
        assert!(take_pending(&mut messages).is_empty());
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].content.len(), 4);
        assert!(matches!(&messages[0].content[3], ContentBlock::Text { text, .. } if text == "next question"));
    }

    #[test]
    fn incomplete_config_prefix_remains_pending_without_a_fake_output() {
        let mut messages = vec![
            meta_user("<local-command-caveat>local</local-command-caveat>"),
            Message::user("<command-name>/config</command-name>"),
        ];
        let pending = take_pending(&mut messages);
        assert!(messages.is_empty());
        assert_eq!(pending.len(), 2);
    }

    #[test]
    fn lone_local_caveat_is_pending_not_an_unanswered_prompt() {
        let mut messages = vec![meta_user("<local-command-caveat>local</local-command-caveat>")];
        let pending = take_pending(&mut messages);
        assert!(messages.is_empty());
        assert_eq!(pending.len(), 1);
    }

    #[test]
    fn interrupted_command_cannot_make_the_next_prompt_local() {
        let mut messages = vec![meta_user(super::super::LOCAL_COMMAND_CAVEAT)];
        let mut next = Message::user("please answer");
        take_pending(&mut messages).insert_into(&mut next, 0);
        assert_eq!(next.text(), "please answer");
        assert!(matches!(next.billing_origin, BillingOrigin::User(Some(0))));
    }

    #[test]
    fn preserves_a_color_command_without_its_failed_output() {
        let mut messages = vec![Message::user("<command-name>/color</command-name>\n")];
        let pending = take_pending(&mut messages);
        assert!(messages.is_empty());
        assert_eq!(pending.len(), 1);
    }

    #[test]
    fn keeps_context_as_one_user_turn_before_a_resumed_response() {
        let mut messages = group();
        messages.push(crate::session::no_response_message());
        assert!(take_pending(&mut messages).is_empty());
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].role, "user");
        assert_eq!(messages[0].content.len(), 3);
        assert_eq!(messages[1].role, "assistant");
    }

    #[test]
    fn restores_context_command_and_visible_stdout() {
        let command = "<command-name>/context</command-name>\n<command-args>all</command-args>";
        let stdout = "<local-command-stdout> \x1b[1mContext Usage\x1b[22m\ntext</local-command-stdout>\n";
        assert_eq!(command_display(command).as_deref(), Some("/context all"));
        assert_eq!(output_display(stdout).as_deref(), Some("Context Usage\ntext"));
    }
}
