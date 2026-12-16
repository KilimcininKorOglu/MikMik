use std::borrow::Cow;
use std::io::{self, Stdout, Write};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::LazyLock;

static EMITTED: AtomicU64 = AtomicU64::new(0);

pub fn take_emitted() -> u64 {
    EMITTED.swap(0, Ordering::Relaxed)
}

static CLASSIC: AtomicBool = AtomicBool::new(true);

pub fn set_classic_paint(classic: bool) {
    CLASSIC.store(classic, Ordering::Relaxed);
}

fn classic_paint() -> bool {
    CLASSIC.load(Ordering::Relaxed)
}

static FRAME_ROWS: AtomicU16 = AtomicU16::new(0);

pub fn set_frame_rows(rows: u16) {
    FRAME_ROWS.store(rows, Ordering::Relaxed);
}

pub fn frame_rows() -> u16 {
    FRAME_ROWS.load(Ordering::Relaxed)
}

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
enum Colour {
    #[default]
    Default,
    Indexed(u8),
    Rgb(u8, u8, u8),
}

const BOLD: u16 = 1;
const DIM: u16 = 1 << 1;
const ITALIC: u16 = 1 << 2;
const UNDERLINE: u16 = 1 << 3;
const BLINK: u16 = 1 << 4;
const INVERSE: u16 = 1 << 5;
const HIDDEN: u16 = 1 << 6;
const STRIKE: u16 = 1 << 7;

pub const DOTTED_UNDERLINE: u8 = 63;

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
struct Pen {
    fg: Colour,
    bg: Colour,
    underline: Colour,
    attrs: u16,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Code {
    Bg(Colour),
    Fg(Colour),
    Dim,
    Bold,
    Italic,
    Underline,
    Strike,
    Inverse,
    Blink,
    Hidden,
    DottedUnderline,
    UnderlineColour(Colour),
}

impl Code {
    fn end(self) -> u8 {
        match self {
            Code::Bg(_) => 49,
            Code::Fg(_) => 39,
            Code::Dim | Code::Bold => 22,
            Code::Italic => 23,
            Code::Underline | Code::DottedUnderline => 24,
            Code::Strike => 29,
            Code::Inverse => 27,
            Code::Blink => 25,
            Code::Hidden => 28,
            Code::UnderlineColour(_) => 59,
        }
    }

    fn write_open(self, out: &mut Vec<u8>) {
        let simple = |code: u8, out: &mut Vec<u8>| {
            let _ = write!(out, "\x1b[{code}m");
        };
        match self {
            Code::Bg(colour) => write_colour(out, true, colour),
            Code::Fg(colour) => write_colour(out, false, colour),
            Code::Dim => simple(2, out),
            Code::Bold => simple(1, out),
            Code::Italic => simple(3, out),
            Code::Underline => simple(4, out),
            Code::Strike => simple(9, out),
            Code::Inverse => simple(7, out),
            Code::Blink => simple(5, out),
            Code::Hidden => simple(8, out),
            Code::DottedUnderline => out.extend_from_slice(b"\x1b[4:4m"),
            Code::UnderlineColour(Colour::Indexed(n)) => {
                let _ = write!(out, "\x1b[58;5;{n}m");
            }
            Code::UnderlineColour(Colour::Rgb(r, g, b)) => {
                let _ = write!(out, "\x1b[58;2;{r};{g};{b}m");
            }
            Code::UnderlineColour(Colour::Default) => {}
        }
    }
}

fn write_colour(out: &mut Vec<u8>, background: bool, colour: Colour) {
    let colour = if base_colours() { base(colour) } else { colour };
    let _ = match colour {
        Colour::Default => Ok(()),
        Colour::Indexed(n) if n < 16 => write!(out, "\x1b[{}m", classic(background, n)),
        Colour::Indexed(n) => write!(out, "\x1b[{};5;{n}m", if background { 48 } else { 38 }),
        Colour::Rgb(r, g, b) => {
            write!(out, "\x1b[{};2;{r};{g};{b}m", if background { 48 } else { 38 })
        }
    };
}

fn base_colours() -> bool {
    static BASE: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        crate::daemon_client::claude_color_level(io::IsTerminal::is_terminal(&io::stdout())) == 1
    });
    *BASE
}

fn base(colour: Colour) -> Colour {
    match colour {
        Colour::Default | Colour::Indexed(0..=15) => colour,
        Colour::Indexed(n) => Colour::Indexed(ansi16(n)),
        Colour::Rgb(r, g, b) => Colour::Indexed(ansi16(ansi256(r, g, b))),
    }
}

pub(crate) fn ansi256(r: u8, g: u8, b: u8) -> u8 {
    if r == g && g == b {
        if r < 8 {
            return 16;
        }
        if r > 248 {
            return 231;
        }
        return 232 + ((f32::from(r) - 8.0) / 247.0 * 24.0).round() as u8;
    }
    let q = |v: u8| ((f32::from(v) / 255.0 * 5.0).round() as u8).min(5);
    16 + 36 * q(r) + 6 * q(g) + q(b)
}

fn ansi16(code: u8) -> u8 {
    if code < 16 {
        return code;
    }
    let (r, g, b) = if code >= 232 {
        let level = (f32::from(code - 232) * 10.0 + 8.0) / 255.0;
        (level, level, level)
    } else {
        let cube = code - 16;
        (f32::from(cube / 36) / 5.0, f32::from(cube % 36 / 6) / 5.0, f32::from(cube % 6) / 5.0)
    };
    let value = r.max(g).max(b) * 2.0;
    if value == 0.0 {
        return 0;
    }
    let mut ansi = ((b.round() as u8) << 2) | ((g.round() as u8) << 1) | r.round() as u8;
    if value == 2.0 {
        ansi += 8;
    }
    ansi
}

impl Pen {
    fn codes(&self, links: bool) -> [Option<Code>; 11] {
        let flag = |bit: u16, code: Code| (self.attrs & bit != 0).then_some(code);
        // The mark's underline replaces the plain one and comes last, as
        // `withMarkUnderline` appends it.
        let dotted = self.underline == Colour::Indexed(DOTTED_UNDERLINE) && self.attrs & UNDERLINE != 0;
        let underline_colour = match self.underline {
            Colour::Default => None,
            Colour::Indexed(DOTTED_UNDERLINE) => None,
            Colour::Indexed(id) if AnsiStdout::has_link(id as u16) => None,
            colour if links => Some(Code::UnderlineColour(colour)),
            _ => None,
        };
        [
            (self.bg != Colour::Default).then_some(Code::Bg(self.bg)),
            (self.fg != Colour::Default).then_some(Code::Fg(self.fg)),
            flag(DIM, Code::Dim),
            flag(BOLD, Code::Bold),
            flag(ITALIC, Code::Italic),
            if dotted { None } else { flag(UNDERLINE, Code::Underline) },
            flag(STRIKE, Code::Strike),
            flag(INVERSE, Code::Inverse),
            flag(BLINK, Code::Blink),
            flag(HIDDEN, Code::Hidden),
            if dotted { Some(Code::DottedUnderline) } else { underline_colour },
        ]
    }

    fn link(&self, links: bool) -> Option<u16> {
        match self.underline {
            Colour::Indexed(id) if links && AnsiStdout::has_link(id as u16) => Some(id as u16),
            _ => None,
        }
    }

    fn shows_on_space(&self, links: bool) -> bool {
        self.bg != Colour::Default
            || self.attrs & (UNDERLINE | INVERSE | STRIKE) != 0
            || self.link(links).is_some()
    }

    fn apply(&mut self, params: &[u8]) {
        let text = String::from_utf8_lossy(params);
        let parts: Vec<u16> = text
            .split([';', ':'])
            .map(|part| part.parse().unwrap_or(0))
            .collect();
        let mut index = 0;
        while index < parts.len() {
            let code = parts[index];
            index += 1;
            match code {
                0 => *self = Pen::default(),
                1 => self.attrs |= BOLD,
                2 => self.attrs |= DIM,
                3 => self.attrs |= ITALIC,
                4 => self.attrs |= UNDERLINE,
                5 | 6 => self.attrs |= BLINK,
                7 => self.attrs |= INVERSE,
                8 => self.attrs |= HIDDEN,
                9 => self.attrs |= STRIKE,
                21 => self.attrs |= UNDERLINE,
                22 => self.attrs &= !(BOLD | DIM),
                23 => self.attrs &= !ITALIC,
                24 => self.attrs &= !UNDERLINE,
                25 => self.attrs &= !BLINK,
                27 => self.attrs &= !INVERSE,
                28 => self.attrs &= !HIDDEN,
                29 => self.attrs &= !STRIKE,
                30..=37 => self.fg = Colour::Indexed((code - 30) as u8),
                39 => self.fg = Colour::Default,
                40..=47 => self.bg = Colour::Indexed((code - 40) as u8),
                49 => self.bg = Colour::Default,
                59 => self.underline = Colour::Default,
                90..=97 => self.fg = Colour::Indexed((code - 90 + 8) as u8),
                100..=107 => self.bg = Colour::Indexed((code - 100 + 8) as u8),
                38 | 48 | 58 => {
                    let colour = match parts.get(index) {
                        Some(5) => {
                            let value = parts.get(index + 1).copied().unwrap_or(0);
                            index += 2;
                            Colour::Indexed(value.min(255) as u8)
                        }
                        Some(2) => {
                            let channel = |at: usize| parts.get(at).copied().unwrap_or(0).min(255) as u8;
                            let colour = Colour::Rgb(channel(index + 1), channel(index + 2), channel(index + 3));
                            index += 4;
                            colour
                        }
                        _ => {
                            index = parts.len();
                            continue;
                        }
                    };
                    match code {
                        38 => self.fg = colour,
                        48 => self.bg = colour,
                        _ => self.underline = colour,
                    }
                }
                _ => {}
            }
        }
    }
}

fn transition(from: &Pen, to: &Pen, links: bool, out: &mut Vec<u8>) {
    let intensity = |pen: &Pen| pen.attrs & (BOLD | DIM);
    let (was, will) = (intensity(from), intensity(to));
    if was & !will != 0 && will != 0 {
        out.extend_from_slice(b"\x1b[22m");
        let shared = was & will;
        if shared & BOLD != 0 {
            out.extend_from_slice(b"\x1b[1m");
        }
        if shared & DIM != 0 {
            out.extend_from_slice(b"\x1b[2m");
        }
    }
    let old = from.codes(links);
    let new = to.codes(links);
    for code in old.iter().rev().flatten() {
        if !new.iter().flatten().any(|kept| kept.end() == code.end()) {
            let _ = write!(out, "\x1b[{}m", code.end());
        }
    }
    for code in new.iter().flatten() {
        if !old.iter().flatten().any(|existing| existing == code) {
            code.write_open(out);
        }
    }
}

fn frame_bottom_of(lines: u16, painted: Option<u16>, height: u16) -> Option<u16> {
    let declared = (lines > 0).then(|| lines.min(height));
    match (declared, painted) {
        (Some(declared), Some(painted)) => Some(declared.max(painted)),
        (declared, painted) => declared.or(painted),
    }
}

fn given_up_rows(previous: u16, current: u16, height: u16) -> Option<(u16, u16)> {
    if previous <= current {
        return None;
    }
    let count = (previous - current).min(height.saturating_sub(current));
    (count > 0).then_some((current, count))
}

#[derive(Default)]
struct Painter {
    at: Option<(u16, u16)>,
    lagging: bool,
    row_pen: Option<Pen>,
    row: Option<u16>,
    grid: Vec<Vec<bool>>,
    unknown: bool,
    cleared: bool,
    fresh_from: Option<u16>,
    drew: bool,
    frame_bottom: Option<u16>,
    last_lines: u16,
    last_painted: Option<u16>,
    before_lines: u16,
    before_painted: Option<u16>,
    classic: Option<bool>,
    blank: Option<(u16, u16, u16)>,
    blank_inline: bool,
    prev_rows: u16,
    cursor_hidden: Option<bool>,
    parked: Option<(u16, u16)>,
    drift: bool,
    repainted: Vec<u16>,
    cover: Option<Cover>,
    viewport: Option<u16>,
    columns: Option<u16>,
    screen: Option<bool>,
}

#[derive(Clone, Copy, Debug)]
struct Cover {
    end: u16,
    confirmed: bool,
    held: u16,
}

impl Painter {
    fn mark(&mut self, row: u16, col: u16, width: u16, visible: bool) {
        let row = row as usize;
        if self.grid.len() <= row {
            self.grid.resize_with(row + 1, Vec::new);
        }
        let cells = &mut self.grid[row];
        let end = col as usize + width.max(1) as usize;
        if cells.len() < end {
            if !visible {
                return;
            }
            cells.resize(end, false);
        }
        for cell in &mut cells[col as usize..end] {
            *cell = visible;
        }
        if visible {
            self.note_visible(row as u16);
        }
    }

    fn erase_row_from(&mut self, row: u16, col: u16) {
        if let Some(cells) = self.grid.get_mut(row as usize) {
            cells.truncate(col as usize);
        }
    }

    fn erase_below(&mut self, row: u16) {
        self.grid.truncate(row as usize + 1);
    }

    fn scroll_up(&mut self, rows: u16, bottom: u16) {
        let drop = (rows as usize).min(self.grid.len());
        self.grid.drain(..drop);
        self.prev_rows = self.prev_rows.saturating_sub(rows);
        self.fresh_from = None;
        self.lose_position();
        self.move_to(bottom, 0);
    }

    fn taint(&mut self) {
        self.unknown = true;
        self.fresh_from = None;
        self.cursor_hidden = None;
        self.repainted.clear();
    }

    fn clear(&mut self) {
        self.fresh_from = None;
        self.grid.clear();
        self.unknown = false;
        self.cleared = true;
        self.cursor_hidden = None;
        self.repainted.clear();
    }

    fn begin_frame(&mut self) {
        if self.fresh_from.is_some() {
            return;
        }
        let last = self
            .grid
            .iter()
            .rposition(|cells| cells.iter().any(|&cell| cell));
        let classic = self.classic.unwrap_or_else(classic_paint);
        // Fullscreen repaints after a clear write every styled space, as on
        // the first frame; only classic mode paints cleared rows fresh.
        self.fresh_from = Some(if self.unknown || !classic {
            u16::MAX
        } else if self.cleared {
            0
        } else {
            last.map_or(0, |row| row as u16 + 1).max(self.prev_rows)
        });
    }

    fn note_visible(&mut self, row: u16) {
        let bottom = row + 1;
        if self.frame_bottom.is_none_or(|known| bottom > known) {
            self.frame_bottom = Some(bottom);
        }
    }

    fn end_frame(&mut self) {
        self.repainted.clear();
        self.columns = None;
        if self.drew {
            self.fresh_from = None;
            self.cleared = false;
            self.drew = false;
        }
    }

    fn fresh(&self, row: u16) -> bool {
        self.fresh_from.is_some_and(|from| row >= from) || self.repainted.contains(&row)
    }

    fn repaint(&mut self, row: u16) {
        if !self.repainted.contains(&row) {
            self.repainted.push(row);
        }
        self.row_pen = None;
        self.cover = None;
    }

    fn viewport_width(&mut self) -> u16 {
        if let Some(columns) = self.viewport {
            return columns;
        }
        *self.columns.get_or_insert_with(|| crossterm::terminal::size().map_or(u16::MAX, |(columns, _)| columns))
    }

    fn move_to(&mut self, row: u16, col: u16) {
        self.begin_frame();
        if self.row != Some(row) {
            self.row = Some(row);
            self.row_pen = None;
        }
        self.at = Some((row, col));
        self.lagging = false;
        self.cover = None;
    }

    fn lose_position(&mut self) {
        self.at = None;
        self.row = None;
        self.row_pen = None;
        self.lagging = false;
        self.parked = None;
        self.drift = false;
        self.cover = None;
    }
}

pub struct AnsiStdout {
    inner: Stdout,
    pending: Vec<u8>,
    links: bool,
    wanted: Pen,
    shown: Pen,
    link_shown: Option<u16>,
    in_osc: bool,
    painter: Painter,
    inline: bool,
    cluster: String,
}

impl AnsiStdout {
    pub fn new() -> AnsiStdout {
        AnsiStdout::with_links(links_supported())
    }

    pub(crate) fn inline(links: bool) -> Self {
        let mut writer = Self::with_links(links);
        writer.inline = true;
        writer.painter.classic = Some(true);
        writer.painter.at = Some((0, 0));
        writer
    }

    pub fn erase_given_up_rows(&mut self, height: u16) -> io::Result<()> {
        // Only the inline renderer writes frames in place; fullscreen owns the
        // whole screen and never leaves a frame's rows behind it.
        if !self.painter.classic.unwrap_or_else(classic_paint) {
            return Ok(());
        }
        let previous = frame_bottom_of(self.painter.before_lines, self.painter.before_painted, height);
        let current = frame_bottom_of(self.painter.last_lines, self.painter.last_painted, height);
        let (Some(previous), Some(current)) = (previous, current) else {
            return Ok(());
        };
        let Some((from, count)) = given_up_rows(previous, current, height) else {
            return Ok(());
        };
        self.erase_rows_below(from, count)
    }

    pub fn scroll_up(&mut self, rows: u16, height: u16) -> io::Result<()> {
        let mut out = Vec::new();
        self.settle(&mut out);
        self.wanted = Pen::default();
        self.show_pen(&mut out);
        let bottom = height.max(1) - 1;
        let feeds = match self.painter.at {
            Some((row, _)) => {
                out.push(b'\r');
                bottom.saturating_sub(row) + rows
            }
            None => {
                let _ = write!(out, "\x1b[{};1H", bottom + 1);
                rows
            }
        };
        out.resize(out.len() + feeds as usize, b'\n');
        self.painter.scroll_up(rows, bottom);
        self.emit(&out)
    }

    pub fn erase_rows_up(&mut self, from: u16, count: u16) -> io::Result<()> {
        let mut out = Vec::new();
        self.settle(&mut out);
        self.wanted = Pen::default();
        self.show_pen(&mut out);
        match self.painter.at {
            Some((row, col)) => {
                if col > 0 {
                    let _ = write!(out, "\x1b[{col}D");
                }
                if row < from {
                    let _ = write!(out, "\x1b[{}B", from - row);
                } else if row > from {
                    let _ = write!(out, "\x1b[{}A", row - from);
                }
            }
            None => {
                let _ = write!(out, "\x1b[{};1H", from + 1);
            }
        }
        out.extend_from_slice(b"\x1b[2K");
        for _ in 1..count {
            out.extend_from_slice(b"\x1b[1A\x1b[2K");
        }
        out.extend_from_slice(b"\x1b[G\x1b[1A");
        for row in from.saturating_sub(count.saturating_sub(1))..=from {
            self.painter.erase_row_from(row, 0);
        }
        self.painter.fresh_from = None;
        self.painter.lose_position();
        self.painter.move_to(from.saturating_sub(count), 0);
        self.emit(&out)
    }

    pub fn erase_rows_below(&mut self, from: u16, rows: u16) -> io::Result<()> {
        let out = self.erase_rows_below_bytes(from, rows);
        self.emit(&out)
    }

    fn erase_rows_below_bytes(&mut self, from: u16, rows: u16) -> Vec<u8> {
        if rows == 0 {
            return Vec::new();
        }
        let mut out = Vec::new();
        self.settle(&mut out);
        self.wanted = Pen::default();
        self.show_pen(&mut out);
        match self.painter.at {
            Some((row, col)) => {
                if col > 0 {
                    out.push(b'\r');
                }
                if row < from {
                    let _ = write!(out, "\x1b[{}B", from - row);
                } else if row > from {
                    let _ = write!(out, "\x1b[{}A", row - from);
                }
            }
            None => {
                let _ = write!(out, "\x1b[{};1H", from + 1);
            }
        }
        for index in 0..rows {
            if index > 0 {
                out.extend_from_slice(b"\r\x1b[1B");
            }
            out.extend_from_slice(b"\x1b[K");
        }
        if rows > 1 {
            let _ = write!(out, "\r\x1b[{}A", rows - 1);
        }
        for row in from..from.saturating_add(rows) {
            self.painter.erase_row_from(row, 0);
        }
        self.painter.fresh_from = None;
        self.painter.lose_position();
        self.painter.move_to(from, 0);
        out
    }

    pub fn clear_rows(&mut self, rows: u16) -> io::Result<()> {
        let mut out = Vec::new();
        self.settle(&mut out);
        self.wanted = Pen::default();
        self.show_pen(&mut out);
        out.extend_from_slice(b"\x1b[H");
        for _ in 0..rows {
            out.extend_from_slice(b"\x1b[2K\x1b[1B");
        }
        out.extend_from_slice(b"\x1b[H");
        let painter = &mut self.painter;
        painter.grid.clear();
        painter.unknown = false;
        painter.cleared = true;
        painter.fresh_from = None;
        painter.lose_position();
        painter.move_to(0, 0);
        self.emit(&out)
    }

    fn with_links(links: bool) -> AnsiStdout {
        // The diff repaints a row whole when a grapheme on it is in doubt.
        ratatui::buffer::Buffer::set_width_in_doubt(width_in_doubt);
        AnsiStdout {
            inner: io::stdout(),
            pending: Vec::new(),
            links,
            wanted: Pen::default(),
            shown: Pen::default(),
            link_shown: None,
            in_osc: false,
            inline: false,
            painter: Painter::default(),
            cluster: String::new(),
        }
    }

    fn link(id: u16) -> Option<(&'static str, &'static str)> {
        match id {
            1 => Some((
                "zaxmda",
                "https://code.claude.com/docs/en/security",
            )),
            2 => Some((
                "awvmy8",
                "https://code.claude.com/docs/en/permission-modes",
            )),
            3 => Some(("sdguk7", "https://code.claude.com/docs/en/overview")),
            4 => Some(("rss6p9", "https://clau.de/enterprise")),
            5 => Some(("dk3p7q", "https://clau.de/desktop-3p")),
            6 => Some((
                "dsgn4c",
                "https://claude.ai/design?utm_source=claude_code&utm_medium=tip&utm_campaign=tengu_cedar_plume",
            )),
            7 => SESSION_LINK.get().map(|(id, url)| (id.as_str(), url.as_str())),
            _ => None,
        }
    }

    fn has_link(id: u16) -> bool {
        AnsiStdout::link(id).is_some() || registered_link(id, |_, _| ()).is_some()
    }

    fn open_link(id: u16, out: &mut Vec<u8>) {
        if let Some((tag, url)) = AnsiStdout::link(id) {
            let _ = write!(out, "\x1b]8;id={tag};{url}\x07");
        } else {
            registered_link(id, |tag, url| {
                let _ = write!(out, "\x1b]8;id={tag};{url}\x07");
            });
        }
    }
}

static SESSION_LINK: std::sync::OnceLock<(String, String)> = std::sync::OnceLock::new();

pub fn set_session_link(url: &str) {
    let id: String = uuid::Uuid::new_v4()
        .simple()
        .to_string()
        .chars()
        .filter(|c| c.is_ascii_digit() || ('a'..='z').contains(c))
        .take(7)
        .collect();
    let _ = SESSION_LINK.set((id, url.to_string()));
}

pub const SESSION_LINK_ID: u16 = 7;

const FIRST_REGISTERED_LINK: u16 = 64;

static REGISTERED_LINKS: parking_lot::Mutex<Vec<(String, String)>> = parking_lot::Mutex::new(Vec::new());

fn registered_link<T>(id: u16, with: impl FnOnce(&str, &str) -> T) -> Option<T> {
    let index = usize::from(id.checked_sub(FIRST_REGISTERED_LINK)?);
    let links = REGISTERED_LINKS.lock();
    links.get(index).map(|(tag, url)| with(tag, url))
}

pub fn register_link(url: &str) -> Option<u16> {
    let mut links = REGISTERED_LINKS.lock();
    if let Some(index) = links.iter().position(|(_, known)| known == url) {
        return Some(FIRST_REGISTERED_LINK + index as u16);
    }
    let id = FIRST_REGISTERED_LINK + links.len() as u16;
    if id > u16::from(u8::MAX) {
        return None;
    }
    let tag: String = uuid::Uuid::new_v4()
        .simple()
        .to_string()
        .chars()
        .filter(|c| c.is_ascii_digit() || ('a'..='z').contains(c))
        .take(7)
        .collect();
    links.push((tag, url.to_string()));
    Some(id)
}

pub fn link_url(id: u16) -> Option<String> {
    AnsiStdout::link(id).map(|(_, url)| url.to_string()).or_else(|| registered_link(id, |_, url| url.to_string()))
}

pub fn link_style(id: u16) -> ratatui::style::Style {
    ratatui::style::Style::default().underline_color(ratatui::style::Color::Indexed(id as u8))
}

static LINKS_SUPPORTED: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
    let tty = io::IsTerminal::is_terminal(&io::stdout());
    crate::daemon_client::force_hyperlink().unwrap_or_else(|| crate::daemon_client::hyperlinks(tty, crate::daemon_client::color_level(tty)))
});

pub(crate) fn links_supported() -> bool {
    *LINKS_SUPPORTED
}

impl Default for AnsiStdout {
    fn default() -> Self {
        Self::new()
    }
}

impl Write for AnsiStdout {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // Screen Reader Mode's plain renderer owns the screen.
        if crate::terminal_io::screen_reader::plain() {
            return Ok(buf.len());
        }
        let mut pending = std::mem::take(&mut self.pending);
        pending.extend_from_slice(buf);
        let ready = split_complete(&pending);
        let out = self.rewrite(&pending[..ready]);
        self.emit(&out)?;
        pending.drain(..ready);
        self.pending = pending;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if crate::terminal_io::screen_reader::plain() {
            return Ok(());
        }
        let mut out = Vec::new();
        self.settle(&mut out);
        self.painter.end_frame();
        self.painter.prev_rows = FRAME_ROWS.load(Ordering::Relaxed);
        let lines = self.painter.prev_rows;
        // A frame that painted nothing wrote no glyphs because nothing
        // changed: the screen still shows what the last frame left, so its
        // bottom carries over instead of counting as an empty frame.
        let painted = self.painter.frame_bottom.take().or_else(|| {
            if lines == 0 {
                self.painter.last_painted
            } else {
                None
            }
        });
        self.painter.before_lines = self.painter.last_lines;
        self.painter.before_painted = self.painter.last_painted;
        self.painter.last_lines = lines;
        self.painter.last_painted = painted;
        self.emit(&out)?;
        self.inner.flush()
    }
}

impl AnsiStdout {
    fn emit(&mut self, out: &[u8]) -> io::Result<()> {
        if out.is_empty() {
            return Ok(());
        }
        EMITTED.fetch_add(out.len() as u64, Ordering::Relaxed);
        self.inner.write_all(out)
    }

    fn settle(&mut self, out: &mut Vec<u8>) {
        self.flush_cluster(out);
        self.resolve_blank(out);
        self.catch_up(out);
        self.show_pen(out);
    }

    fn resolve_blank(&mut self, out: &mut Vec<u8>) {
        let Some((row, col, count)) = self.painter.blank.take() else {
            return;
        };
        let wanted = self.wanted;
        self.wanted = Pen::default();
        self.show_pen(out);
        self.wanted = wanted;
        let inline = self.painter.blank_inline;
        // A pending run can outlive the row it belongs to, so the position
        // stays absolute here, unless the cursor already stands at its start.
        if !inline {
            let _ = write!(out, "\x1b[{};{}H", row + 1, col + 1);
            self.painter.drift = false;
        }
        let end = (col + count) as usize;
        let tail_clear = self.painter.grid.get(row as usize)
            .is_none_or(|cells| cells.iter().skip(end).all(|&cell| !cell));
        let cursor = if tail_clear {
            out.extend_from_slice(b"\x1b[K");
            self.painter.erase_row_from(row, col);
            (row, col)
        } else {
            out.resize(out.len() + count as usize, b' ');
            self.painter.mark(row, col, count, false);
            (row, col + count)
        };
        self.painter.lagging = !inline || self.painter.at != Some(cursor);
        self.painter.parked = None;
    }

    fn join_blank_to_erase(&mut self) {
        let (Some((row, start, count)), Some((at_row, col))) = (self.painter.blank, self.painter.at) else {
            return;
        };
        let end = start + count;
        if at_row != row || col < end {
            return;
        }
        let gap_clear = self.painter.grid.get(row as usize).is_none_or(|cells| {
            cells.iter().take(col as usize).skip(end as usize).all(|&cell| !cell)
        });
        if gap_clear {
            self.painter.blank = None;
            self.painter.at = Some((row, start));
            self.painter.lagging = !self.painter.blank_inline;
            self.painter.parked = None;
        }
    }

    fn catch_up(&mut self, out: &mut Vec<u8>) {
        if self.painter.lagging {
            // Skipped spaces never leave the row they were skipped on, so the
            // classic renderer addresses the column alone.
            if let Some((row, col)) = self.painter.at {
                if self.painter.classic.unwrap_or_else(classic_paint) {
                    let _ = write!(out, "\x1b[{}G", col + 1);
                } else {
                    let _ = write!(out, "\x1b[{};{}H", row + 1, col + 1);
                }
                self.painter.drift = false;
                // Blanks held past a disputed glyph are skipped now.
                if let Some(cover) = self.painter.cover.as_mut() {
                    cover.held = 0;
                }
            }
            self.painter.lagging = false;
        }
    }

    fn show_pen(&mut self, out: &mut Vec<u8>) {
        let link = self.wanted.link(self.links);
        if link != self.link_shown {
            if self.link_shown.is_some() {
                out.extend_from_slice(b"\x1b]8;;\x07");
            }
            if let Some(id) = link {
                AnsiStdout::open_link(id, out);
            }
            self.link_shown = link;
        }
        if self.wanted != self.shown {
            transition(&self.shown, &self.wanted, self.links, out);
            self.shown = self.wanted;
        }
    }

    fn rewrite(&mut self, buf: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(buf.len());
        let mut index = 0;
        while index < buf.len() {
            if self.in_osc {
                let byte = buf[index];
                out.push(byte);
                index += 1;
                if byte == 0x07 {
                    self.in_osc = false;
                } else if byte == 0x1b && buf.get(index) == Some(&b'\\') {
                    out.push(b'\\');
                    index += 1;
                    self.in_osc = false;
                }
                continue;
            }
            let byte = buf[index];
            if byte == 0x1b {
                index = self.escape(buf, index, &mut out);
                continue;
            }
            if byte < 0x20 || byte == 0x7f {
                self.control(byte, &mut out);
                index += 1;
                continue;
            }
            let len = utf8_len(byte).min(buf.len() - index);
            let Some(ch) = std::str::from_utf8(&buf[index..index + len])
                .ok()
                .and_then(|text| text.chars().next())
            else {
                self.settle(&mut out);
                out.push(byte);
                self.painter.lose_position();
                self.painter.taint();
                index += 1;
                continue;
            };
            self.glyph(ch, &mut out);
            index += len;
        }
        out
    }

    fn escape(&mut self, buf: &[u8], index: usize, out: &mut Vec<u8>) -> usize {
        // Whatever follows text ends the grapheme being received.
        self.flush_cluster(out);
        match buf.get(index + 1) {
            Some(b'[') => {}
            Some(b']') => {
                self.settle(out);
                self.in_osc = true;
                out.extend_from_slice(&buf[index..index + 2]);
                return index + 2;
            }
            Some(&next) => {
                self.settle(out);
                out.extend_from_slice(&buf[index..index + 2]);
                // Index, reverse index and next line can scroll; save and
                // restore move the cursor somewhere this writer cannot follow.
                if matches!(next, b'D' | b'M' | b'E' | b'c') {
                    self.painter.taint();
                }
                self.painter.lose_position();
                return index + 2;
            }
            None => {
                out.push(0x1b);
                return index + 1;
            }
        }
        let Some(end) = (index + 2..buf.len()).find(|&i| (0x40..=0x7e).contains(&buf[i])) else {
            out.extend_from_slice(&buf[index..]);
            return buf.len();
        };
        let params = &buf[index + 2..end];
        let whole = &buf[index..=end];
        match buf[end] {
            b'm' => {
                // crossterm's NO_COLOR formatter leaves SetColors as
                // `CSI ; m` (and individual colours as `CSI m`). Those
                // empty parameters are not a requested attribute reset:
                // interpreting them as SGR 0 drops a cursor's inverse when
                // a colour change follows its reverse modifier.
                if !(params.iter().all(|&byte| byte == b';')
                    && crossterm::style::Colored::ansi_color_disabled_memoized())
                {
                    self.wanted.apply(params);
                }
            }
            b'H' | b'f' => {
                let text = String::from_utf8_lossy(params);
                let mut numbers = text.split(';').map(|part| part.parse::<u16>().unwrap_or(1).max(1));
                let row = numbers.next().unwrap_or(1) - 1;
                let col = numbers.next().unwrap_or(1) - 1;
                // A jump along the same row keeps the run pending: an erase
                // may follow that it can join.
                if self.painter.blank.is_some_and(|(blank_row, _, _)| blank_row != row) {
                    self.resolve_blank(out);
                }
                let pending_here = self.painter.blank.is_some_and(|(blank_row, _, _)| blank_row == row);
                // Skipped spaces leave the terminal behind `at`; place it
                // before treating `at` as current.
                if self.painter.blank.is_none() {
                    self.catch_up(out);
                }
                // The terminal cursor still stands at the start of an inline
                // run: write nothing yet. The run goes out in place when it
                // resolves, and the jump after it then as a column move.
                if pending_here && self.painter.blank_inline {
                    self.painter.move_to(row, col);
                    self.painter.lagging = true;
                    self.painter.parked = None;
                    return end + 1;
                }
                let from = (self.painter.blank.is_none() || pending_here)
                    .then_some(self.painter.at)
                    .flatten();
                self.painter.move_to(row, col);
                let classic = self.painter.classic.unwrap_or_else(classic_paint);
                let parked = self.painter.parked == Some((row, col));
                self.painter.parked = Some((row, col));
                match from {
                    // Cursor-down stops at the bottom margin. An inline frame
                    // starts at the shell cursor and must scroll as it grows.
                    Some((from_row, _)) if self.inline && from_row < row => {
                        for _ in from_row..row {
                            out.extend_from_slice(b"\r\n");
                        }
                        if col != 0 {
                            let _ = write!(out, "\x1b[{}G", col + 1);
                        }
                        self.painter.drift = false;
                    }
                    Some((from_row, from_col)) if classic && from_row != row => {
                        if from_row < row {
                            let _ = write!(out, "\x1b[{}B", row - from_row);
                        } else {
                            let _ = write!(out, "\x1b[{}A", from_row - row);
                        }
                        if from_col != col || self.painter.drift {
                            let _ = write!(out, "\x1b[{}G", col + 1);
                            self.painter.drift = false;
                        }
                    }
                    Some((_, from_col)) if classic && from_col != col => {
                        let _ = write!(out, "\x1b[{}G", col + 1);
                        self.painter.drift = false;
                    }
                    Some(position) if classic || (parked && position == (row, col)) => {}
                    _ => {
                        out.extend_from_slice(whole);
                        self.painter.drift = false;
                    }
                }
            }
            b'h' | b'l' if params == b"?25" => {
                let hidden = buf[end] == b'l';
                if self.painter.cursor_hidden != Some(hidden) {
                    self.settle(out);
                    out.extend_from_slice(whole);
                    self.painter.cursor_hidden = Some(hidden);
                }
            }
            final_byte => {
                if final_byte == b'K' && value_zero(params) {
                    self.join_blank_to_erase();
                }
                self.settle(out);
                out.extend_from_slice(whole);
                self.control_sequence(params, final_byte);
            }
        }
        end + 1
    }

    fn control_sequence(&mut self, params: &[u8], final_byte: u8) {
        let painter = &mut self.painter;
        let private = params.first() == Some(&b'?');
        let value = |params: &[u8]| -> u16 {
            String::from_utf8_lossy(params.strip_prefix(b"?").unwrap_or(params))
                .parse()
                .unwrap_or(0)
        };
        match final_byte {
            b'h' | b'l' if private => {
                let mode = value(params);
                if matches!(mode, 47 | 1047 | 1049) {
                    if final_byte == b'h' {
                        painter.clear();
                    } else {
                        painter.grid.clear();
                        painter.taint();
                    }
                    painter.lose_position();
                }
            }
            b'h' | b'l' | b'n' | b'c' | b'q' | b't' | b'u' | b'p' => {}
            b'J' => match value(params) {
                2 | 3 => painter.clear(),
                0 => {
                    if let Some((row, col)) = painter.at {
                        painter.erase_row_from(row, col);
                        painter.erase_below(row);
                    }
                }
                _ => {}
            },
            b'K' => {
                if let Some((row, col)) = painter.at {
                    match value(params) {
                        0 => {
                            painter.erase_row_from(row, col);
                            if col == 0 {
                                painter.repaint(row);
                            }
                        }
                        2 => {
                            painter.erase_row_from(row, 0);
                            painter.repaint(row);
                        }
                        _ => {}
                    }
                }
            }
            b'S' | b'T' | b'L' | b'M' | b'r' | b'@' | b'P' | b'X' => {
                painter.taint();
                painter.lose_position();
            }
            _ => painter.lose_position(),
        }
    }

    fn control(&mut self, byte: u8, out: &mut Vec<u8>) {
        self.settle(out);
        out.push(byte);
        self.painter.parked = None;
        match byte {
            b'\r' => {
                if let Some((row, _)) = self.painter.at {
                    self.painter.move_to(row, 0);
                }
                self.painter.drift = false;
            }
            0x07 => {}
            b'\n' | 0x0b | 0x0c => {
                // A line feed on the bottom row scrolls; this writer does not
                // know where the bottom is.
                self.painter.taint();
                self.painter.lose_position();
            }
            _ => self.painter.lose_position(),
        }
    }

    fn glyph(&mut self, ch: char, out: &mut Vec<u8>) {
        if !self.cluster.is_empty() {
            // Two ASCII characters never join (CR LF never arrives as text).
            if !(ch.is_ascii() && self.cluster.len() == 1) {
                self.cluster.push(ch);
                if bun_width::graphemes::first(&self.cluster).len() == self.cluster.len() {
                    return;
                }
                self.cluster.pop();
            }
            self.flush_cluster(out);
        }
        self.cluster.push(ch);
    }

    fn flush_cluster(&mut self, out: &mut Vec<u8>) {
        if self.cluster.is_empty() {
            return;
        }
        let mut cluster = std::mem::take(&mut self.cluster);
        self.paint(&cluster, out);
        cluster.clear();
        self.cluster = cluster;
    }

    fn paint(&mut self, cluster: &str, out: &mut Vec<u8>) {
        let width = bun_width::width(cluster) as u16;
        self.painter.parked = None;
        let Some((row, col)) = self.painter.at else {
            self.settle(out);
            out.extend_from_slice(cluster.as_bytes());
            self.painter.taint();
            return;
        };
        self.painter.begin_frame();
        self.painter.drew = true;
        let pen = self.wanted;
        let space = cluster == " ";
        let blank = space && pen == Pen::default();
        let invisible_space = space && !pen.shows_on_space(self.links);
        if let Some(cover) = self.painter.cover.as_mut() {
            if col >= cover.end {
                self.painter.cover = None;
            } else if !cover.confirmed && blank {
                cover.held += 1;
                self.painter.at = Some((row, col + 1));
                self.painter.lagging = true;
                return;
            } else {
                let held = std::mem::take(&mut cover.held);
                cover.confirmed = true;
                if held > 0 {
                    let wanted = self.wanted;
                    self.wanted = Pen::default();
                    self.show_pen(out);
                    self.wanted = wanted;
                    out.resize(out.len() + usize::from(held), b' ');
                    self.painter.mark(row, col - held, held, false);
                    self.painter.lagging = false;
                }
                self.write_cluster(cluster, row, col, width, pen, !invisible_space, out);
                return;
            }
        }
        if invisible_space
            && self.painter.fresh(row)
            && (pen == Pen::default() || self.painter.row_pen == Some(pen))
        {
            self.painter.at = Some((row, col + 1));
            self.painter.lagging = true;
            return;
        }
        if blank {
            // A run continues across cells the stream skipped when nothing
            // visible sits in them.
            let joins = self.painter.blank.is_some_and(|(at_row, start, count)| {
                at_row == row
                    && start + count <= col
                    && self.painter.grid.get(row as usize).is_none_or(|cells| {
                        cells.iter().take(col as usize).skip((start + count) as usize).all(|&cell| !cell)
                    })
            });
            match &mut self.painter.blank {
                Some((_, start, count)) if joins => *count = col - *start + 1,
                _ => {
                    self.resolve_blank(out);
                    self.painter.blank_inline = (self.inline || self.painter.drift)
                        && !self.painter.lagging
                        && self.painter.at == Some((row, col));
                    self.painter.blank = Some((row, col, 1));
                }
            }
            self.painter.at = Some((row, col + 1));
            self.painter.lagging = true;
            return;
        }
        self.write_cluster(cluster, row, col, width, pen, !invisible_space, out);
    }

    #[allow(clippy::too_many_arguments)]
    fn write_cluster(&mut self, cluster: &str, row: u16, col: u16, width: u16, pen: Pen, visible: bool, out: &mut Vec<u8>) {
        if cluster.len() == 1 || width == 0 {
            self.settle(out);
            out.extend_from_slice(cluster.as_bytes());
            if cluster.len() > 1 {
                self.painter.drift = true;
            }
            self.placed(row, col, width, pen, visible);
            return;
        }
        let columns = width;
        let (fewest, most) = width_bounds(cluster);
        let doubt = fewest != usize::from(columns) || most != usize::from(columns);
        let units = utf16_units(cluster);
        let (at, cells) = (u32::from(col), u32::from(columns));
        let viewport = if columns >= 2 || doubt || units > 1 {
            u32::from(self.painter.viewport_width())
        } else {
            u32::MAX
        };
        if cells >= 2 && at < viewport {
            let edge = if units > 2 { viewport } else { viewport + 1 };
            if at + cells >= edge {
                self.painter.at = Some((row, col + width));
                self.painter.lagging = true;
                return;
            }
        }
        let pad = doubt && cells > 1 && at + 1 < viewport;
        if pad && self.painter.blank.is_none() {
            self.painter.lagging = false;
        }
        self.settle(out);
        if pad {
            let _ = write!(out, "\x1b[{}G", col + 2);
            out.resize(out.len() + usize::from(columns - 1), b' ');
            let _ = write!(out, "\x1b[{}G", col + 1);
        }
        let mut text = written(cluster, doubt && columns == 1);
        // GNU screen matters to a grapheme in doubt, or one that may not fit.
        let near_edge = units > 1 && at + 2 * units as u32 > viewport;
        let screen = (doubt || near_edge) && self.painter.screen.unwrap_or_else(in_screen);
        if doubt && screen_drops_selectors(screen) {
            text = Cow::Owned(inner_selectors_dropped(&text));
        }
        if doubt && at + 1 == viewport {
            text = if text.chars().next().is_none_or(|first| (first as u32) < 0x7F) {
                Cow::Owned(text.get(..1).unwrap_or_default().to_owned())
            } else {
                Cow::Owned(text.chars().filter(|&ch| !format(ch)).collect())
            };
        }
        let length = utf16_units(&text) as u32;
        let most = u32::try_from(most).unwrap_or(u32::MAX);
        let long = length > 1 && at < viewport && at + 2 * length > viewport && (most > LONG || screen);
        if long {
            let room = (viewport - at) as usize;
            let cut = cut_to(&text, room).into_owned();
            text = if cut == *text && (most > LONG || screen_drops_selectors(screen)) && overflows(&text, room) {
                let trimmed = text.strip_suffix('\u{FE0F}').unwrap_or(&text);
                if overflows(trimmed, room) {
                    Cow::Owned(format!("\u{FFFD}{}", " ".repeat(usize::from(columns) - 1)))
                } else {
                    Cow::Owned(trimmed.to_owned())
                }
            } else {
                Cow::Owned(cut)
            };
        }
        // A grapheme that may run past the screen's edge must not wrap.
        let guard = long || doubt && at < viewport && at.saturating_add(most) > viewport;
        if guard {
            out.extend_from_slice(b"\x1b[?7l");
        }
        out.extend_from_slice(text.as_bytes());
        if guard {
            out.extend_from_slice(b"\x1b[?7h");
        }
        if doubt {
            let _ = write!(out, "\r\x1b[{}G", col + columns + 1);
        }
        // `\r` and the column address put the cursor where the frame expects
        // it; any other glyph but one code point one column wide may leave it
        // where only this terminal knows.
        self.painter.drift = !doubt && (self.painter.drift || width != 1 || cluster.chars().nth(1).is_some());
        self.placed(row, col, width, pen, visible);
        if doubt && self.painter.fresh(row) {
            let end = col.saturating_add(u16::try_from(most).unwrap_or(u16::MAX));
            self.painter.cover = Some(Cover { end, confirmed: false, held: 0 });
        }
    }

    fn placed(&mut self, row: u16, col: u16, width: u16, pen: Pen, visible: bool) {
        self.painter.row_pen = Some(pen);
        self.painter.mark(row, col, width, visible);
        self.painter.at = Some((row, col + width));
    }
}

impl Drop for AnsiStdout {
    fn drop(&mut self) {
        let pending = std::mem::take(&mut self.pending);
        let mut out = self.rewrite(&pending);
        self.settle(&mut out);
        let _ = self.inner.write_all(&out);
        let _ = self.inner.flush();
    }
}

fn value_zero(params: &[u8]) -> bool {
    params.is_empty() || params == b"0"
}

fn utf8_len(lead: u8) -> usize {
    match lead {
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf7 => 4,
        _ => 1,
    }
}

fn split_complete(buf: &[u8]) -> usize {
    let mut index = 0;
    while index < buf.len() {
        let byte = buf[index];
        if byte >= 0x80 {
            let len = utf8_len(byte);
            if index + len > buf.len() {
                break;
            }
            index += len;
            continue;
        }
        if byte != 0x1b {
            index += 1;
            continue;
        }
        if index + 1 >= buf.len() {
            break;
        }
        if buf[index + 1] != b'[' {
            index += 2;
            continue;
        }
        let Some(end) = (index + 2..buf.len()).find(|&i| (0x40..=0x7e).contains(&buf[i])) else {
            break;
        };
        index = end + 1;
    }
    index
}

fn classic(background: bool, value: u8) -> u16 {
    let (base, bright) = if background { (40, 100) } else { (30, 90) };
    if value < 8 {
        base + value as u16
    } else {
        bright + (value - 8) as u16
    }
}

const KNOWN: &[(u32, u32)] = &[
    (0xA0, 0xAC), (0xAE, 0x34F), (0x360, 0x377), (0x37A, 0x37F), (0x384, 0x38A), (0x38C, 0x38C),
    (0x38E, 0x3A1), (0x3A3, 0x486), (0x48A, 0x52F), (0x531, 0x556), (0x559, 0x58A), (0x58D, 0x58F),
    (0x591, 0x5A1), (0x5A3, 0x5B9), (0x5BB, 0x5C4), (0x5C6, 0x5C6), (0x5D0, 0x5EA), (0x5EF, 0x5F4),
    (0x606, 0x60F), (0x61D, 0x655), (0x660, 0x6DC), (0x6DF, 0x70D), (0x710, 0x74A), (0x74D, 0x7B1),
    (0x7C0, 0x7EA), (0x7F4, 0x7FA), (0x7FE, 0x815), (0x824, 0x824), (0x830, 0x83E), (0x840, 0x858),
    (0x85E, 0x85E), (0x860, 0x86A), (0x870, 0x88E), (0x8A0, 0x8C9), (0x901, 0x902), (0x904, 0x939),
    (0x93C, 0x93D), (0x941, 0x948), (0x94D, 0x94D), (0x950, 0x954), (0x958, 0x97F), (0x981, 0x981),
    (0x985, 0x98C), (0x98F, 0x990), (0x993, 0x9A8), (0x9AA, 0x9B0), (0x9B2, 0x9B2), (0x9B6, 0x9B9),
    (0x9BC, 0x9BD), (0x9C1, 0x9C4), (0x9CD, 0x9CE), (0x9DC, 0x9DD), (0x9DF, 0x9E3), (0x9E6, 0x9FD),
    (0xA02, 0xA02), (0xA05, 0xA0A), (0xA0F, 0xA10), (0xA13, 0xA28), (0xA2A, 0xA30), (0xA32, 0xA33),
    (0xA35, 0xA36), (0xA38, 0xA39), (0xA3C, 0xA3C), (0xA41, 0xA42), (0xA47, 0xA48), (0xA4B, 0xA4D),
    (0xA59, 0xA5C), (0xA5E, 0xA5E), (0xA66, 0xA74), (0xA76, 0xA76), (0xA81, 0xA82), (0xA85, 0xA8D),
    (0xA8F, 0xA91), (0xA93, 0xAA8), (0xAAA, 0xAB0), (0xAB2, 0xAB3), (0xAB5, 0xAB9), (0xABC, 0xABD),
    (0xAC1, 0xAC5), (0xAC7, 0xAC8), (0xACD, 0xACD), (0xAD0, 0xAD0), (0xAE0, 0xAE1), (0xAE6, 0xAF1),
    (0xAF9, 0xAF9), (0xB01, 0xB01), (0xB05, 0xB0C), (0xB0F, 0xB10), (0xB13, 0xB28), (0xB2A, 0xB30),
    (0xB32, 0xB33), (0xB35, 0xB39), (0xB3C, 0xB3D), (0xB3F, 0xB3F), (0xB41, 0xB43), (0xB4D, 0xB4D),
    (0xB56, 0xB56), (0xB5C, 0xB5D), (0xB5F, 0xB61), (0xB66, 0xB77), (0xB82, 0xB83), (0xB85, 0xB8A),
    (0xB8E, 0xB90), (0xB92, 0xB95), (0xB99, 0xB9A), (0xB9C, 0xB9C), (0xB9E, 0xB9F), (0xBA3, 0xBA4),
    (0xBA8, 0xBAA), (0xBAE, 0xBB9), (0xBC0, 0xBC0), (0xBCD, 0xBCD), (0xBD0, 0xBD0), (0xBE6, 0xBFA),
    (0xC05, 0xC0C), (0xC0E, 0xC10), (0xC12, 0xC28), (0xC2A, 0xC39), (0xC3D, 0xC40), (0xC46, 0xC48),
    (0xC4A, 0xC4D), (0xC55, 0xC56), (0xC58, 0xC5A), (0xC5D, 0xC5D), (0xC60, 0xC61), (0xC66, 0xC6F),
    (0xC77, 0xC7F), (0xC84, 0xC8C), (0xC8E, 0xC90), (0xC92, 0xCA8), (0xCAA, 0xCB3), (0xCB5, 0xCB9),
    (0xCBD, 0xCBD), (0xCCC, 0xCCD), (0xCDD, 0xCDE), (0xCE0, 0xCE1), (0xCE6, 0xCEF), (0xCF1, 0xCF2),
    (0xD04, 0xD0C), (0xD0E, 0xD10), (0xD12, 0xD39), (0xD3D, 0xD3D), (0xD41, 0xD43), (0xD4D, 0xD4D),
    (0xD4F, 0xD4F), (0xD54, 0xD56), (0xD58, 0xD61), (0xD66, 0xD7F), (0xD85, 0xD96), (0xD9A, 0xDB1),
    (0xDB3, 0xDBB), (0xDBD, 0xDBD), (0xDC0, 0xDC6), (0xDCA, 0xDCA), (0xDD2, 0xDD4), (0xDD6, 0xDD6),
    (0xDE6, 0xDEF), (0xDF4, 0xDF4), (0xE01, 0xE32), (0xE34, 0xE3A), (0xE3F, 0xE5B), (0xE81, 0xE82),
    (0xE84, 0xE84), (0xE86, 0xE8A), (0xE8C, 0xEA3), (0xEA5, 0xEA5), (0xEA7, 0xEB2), (0xEB4, 0xEB9),
    (0xEBB, 0xEBD), (0xEC0, 0xEC4), (0xEC6, 0xEC6), (0xEC8, 0xECD), (0xED0, 0xED9), (0xEDC, 0xEDF),
    (0xF00, 0xF3D), (0xF40, 0xF47), (0xF49, 0xF6C), (0xF71, 0xF7E), (0xF80, 0xF8C), (0xF90, 0xF97),
    (0xF99, 0xFBC), (0xFBE, 0xFCC), (0xFCE, 0xFDA), (0x1000, 0x102A), (0x102D, 0x1030),
    (0x1032, 0x1032), (0x1036, 0x1037), (0x1039, 0x1039), (0x103F, 0x1055), (0x1058, 0x105D),
    (0x1061, 0x1061), (0x1065, 0x1066), (0x106E, 0x1070), (0x1075, 0x1081), (0x108E, 0x108E),
    (0x1090, 0x1099), (0x109E, 0x10C5), (0x10C7, 0x10C7), (0x10CD, 0x10CD), (0x10D0, 0x115E),
    (0x1200, 0x1248), (0x124A, 0x124D), (0x1250, 0x1256), (0x1258, 0x1258), (0x125A, 0x125D),
    (0x1260, 0x1288), (0x128A, 0x128D), (0x1290, 0x12B0), (0x12B2, 0x12B5), (0x12B8, 0x12BE),
    (0x12C0, 0x12C0), (0x12C2, 0x12C5), (0x12C8, 0x12D6), (0x12D8, 0x1310), (0x1312, 0x1315),
    (0x1318, 0x135A), (0x1360, 0x137C), (0x1380, 0x1399), (0x13A0, 0x13F5), (0x13F8, 0x13FD),
    (0x1400, 0x169C), (0x16A0, 0x16F8), (0x1700, 0x1714), (0x171F, 0x1733), (0x1735, 0x1736),
    (0x1740, 0x1753), (0x1760, 0x176C), (0x176E, 0x1770), (0x1772, 0x1773), (0x1780, 0x17A3),
    (0x17A5, 0x17B3), (0x17B7, 0x17BD), (0x17C6, 0x17C6), (0x17C9, 0x17D7), (0x17D9, 0x17DC),
    (0x17E0, 0x17E9), (0x17F0, 0x17F9), (0x1800, 0x180D), (0x1810, 0x1819), (0x1820, 0x1878),
    (0x1880, 0x1884), (0x1887, 0x18AA), (0x18B0, 0x18F5), (0x1900, 0x191E), (0x1940, 0x1940),
    (0x1944, 0x196D), (0x1970, 0x1974), (0x1980, 0x19AB), (0x19B0, 0x19C9), (0x19D0, 0x19DA),
    (0x19DE, 0x1A16), (0x1A1E, 0x1A54), (0x1A80, 0x1A89), (0x1A90, 0x1A99), (0x1AA0, 0x1AAD),
    (0x1B05, 0x1B33), (0x1B45, 0x1B4C), (0x1B50, 0x1B6A), (0x1B74, 0x1B7E), (0x1B83, 0x1BA0),
    (0x1BAE, 0x1BE5), (0x1BFC, 0x1C23), (0x1C3B, 0x1C49), (0x1C4D, 0x1C88), (0x1C90, 0x1CBA),
    (0x1CBD, 0x1CC7), (0x1CD3, 0x1CD3), (0x1CE9, 0x1CEC), (0x1CEE, 0x1CF3), (0x1CF5, 0x1CF6),
    (0x1CFA, 0x1CFA), (0x1D00, 0x1DBF), (0x1E00, 0x1F15), (0x1F18, 0x1F1D), (0x1F20, 0x1F45),
    (0x1F48, 0x1F4D), (0x1F50, 0x1F57), (0x1F59, 0x1F59), (0x1F5B, 0x1F5B), (0x1F5D, 0x1F5D),
    (0x1F5F, 0x1F7D), (0x1F80, 0x1FB4), (0x1FB6, 0x1FC4), (0x1FC6, 0x1FD3), (0x1FD6, 0x1FDB),
    (0x1FDD, 0x1FEF), (0x1FF2, 0x1FF4), (0x1FF6, 0x1FFE), (0x2000, 0x200A), (0x2010, 0x2027),
    (0x202F, 0x205F), (0x2070, 0x2071), (0x2074, 0x208E), (0x2090, 0x209C), (0x20A0, 0x20C0),
    (0x20D0, 0x20DC), (0x20E1, 0x20E1), (0x20E5, 0x20EA), (0x2100, 0x218B), (0x2190, 0x2328),
    (0x232B, 0x2426), (0x2440, 0x244A), (0x2460, 0x261C), (0x261E, 0x262F), (0x2638, 0x2689),
    (0x2693, 0x26F8), (0x26FA, 0x270B), (0x270E, 0x2B73), (0x2B76, 0x2B95), (0x2B97, 0x2CEE),
    (0x2CF2, 0x2CF3), (0x2CF9, 0x2D25), (0x2D27, 0x2D27), (0x2D2D, 0x2D2D), (0x2D30, 0x2D67),
    (0x2D6F, 0x2D70), (0x2D80, 0x2D96), (0x2DA0, 0x2DA6), (0x2DA8, 0x2DAE), (0x2DB0, 0x2DB6),
    (0x2DB8, 0x2DBE), (0x2DC0, 0x2DC6), (0x2DC8, 0x2DCE), (0x2DD0, 0x2DD6), (0x2DD8, 0x2DDE),
    (0x2E00, 0x2E39), (0x2E3C, 0x2E5D), (0x2E80, 0x2E99), (0x2E9B, 0x2EF3), (0x2F00, 0x2FD5),
    (0x2FF0, 0x2FFB), (0x3000, 0x3009), (0x300C, 0x3019), (0x301C, 0x3029), (0x3031, 0x303C),
    (0x303E, 0x303F), (0x3041, 0x3096), (0x309B, 0x30FF), (0x3105, 0x312F), (0x3131, 0x3163),
    (0x3165, 0x318E), (0x3190, 0x31BA), (0x31C0, 0x31E3), (0x31F0, 0x321E), (0x3220, 0x3247),
    (0x3250, 0x3296), (0x3298, 0x3298), (0x329A, 0x4DBF), (0x4E00, 0xA48C), (0xA490, 0xA4C6),
    (0xA4D0, 0xA62B), (0xA640, 0xA66E), (0xA673, 0xA673), (0xA6A0, 0xA6EF), (0xA6F2, 0xA6F7),
    (0xA700, 0xA7CA), (0xA7D0, 0xA7D1), (0xA7D3, 0xA7D3), (0xA7D5, 0xA7D9), (0xA7F2, 0xA801),
    (0xA803, 0xA805), (0xA807, 0xA80A), (0xA80C, 0xA822), (0xA828, 0xA82B), (0xA830, 0xA839),
    (0xA840, 0xA877), (0xA882, 0xA8B3), (0xA8CE, 0xA8D9), (0xA8F2, 0xA8F9), (0xA8FB, 0xA8FE),
    (0xA900, 0xA925), (0xA92E, 0xA946), (0xA95F, 0xA95F), (0xA9C1, 0xA9CD), (0xA9CF, 0xA9D9),
    (0xA9DE, 0xA9E4), (0xA9E6, 0xA9FE), (0xAA00, 0xAA28), (0xAA40, 0xAA42), (0xAA44, 0xAA4B),
    (0xAA50, 0xAA59), (0xAA5C, 0xAA7A), (0xAA7E, 0xAAAF), (0xAAB1, 0xAAB1), (0xAAB5, 0xAAB6),
    (0xAAB9, 0xAABD), (0xAAC0, 0xAAC0), (0xAAC2, 0xAAC2), (0xAADB, 0xAAEA), (0xAAF0, 0xAAF4),
    (0xAB01, 0xAB06), (0xAB09, 0xAB0E), (0xAB11, 0xAB16), (0xAB20, 0xAB26), (0xAB28, 0xAB2E),
    (0xAB30, 0xAB6B), (0xAB70, 0xABE2), (0xABEB, 0xABEB), (0xABF0, 0xABF9), (0xAC00, 0xD7A3),
    (0xE000, 0xF86F), (0xF882, 0xF883), (0xF89A, 0xF89E), (0xF8A0, 0xF8A0), (0xF8D7, 0xFA6D),
    (0xFA70, 0xFAD9), (0xFB00, 0xFB06), (0xFB13, 0xFB17), (0xFB1D, 0xFB36), (0xFB38, 0xFB3C),
    (0xFB3E, 0xFB3E), (0xFB40, 0xFB41), (0xFB43, 0xFB44), (0xFB46, 0xFBC2), (0xFBD3, 0xFD8F),
    (0xFD92, 0xFDC7), (0xFDCF, 0xFDCF), (0xFDF0, 0xFE0E), (0xFE20, 0xFE23), (0xFE30, 0xFE52),
    (0xFE54, 0xFE66), (0xFE68, 0xFE6B), (0xFE70, 0xFE74), (0xFE76, 0xFEFC), (0xFF01, 0xFF5F),
    (0xFF61, 0xFF9D), (0xFFA1, 0xFFBE), (0xFFC2, 0xFFC7), (0xFFCA, 0xFFCF), (0xFFD2, 0xFFD7),
    (0xFFDA, 0xFFDC), (0xFFE0, 0xFFE6), (0xFFE8, 0xFFEE), (0xFFFC, 0xFFFD), (0x1D400, 0x1D454),
    (0x1D456, 0x1D49C), (0x1D49E, 0x1D49F), (0x1D4A2, 0x1D4A2), (0x1D4A5, 0x1D4A6),
    (0x1D4A9, 0x1D4AC), (0x1D4AE, 0x1D4B9), (0x1D4BB, 0x1D4BB), (0x1D4BD, 0x1D4C3),
    (0x1D4C5, 0x1D505), (0x1D507, 0x1D50A), (0x1D50D, 0x1D514), (0x1D516, 0x1D51C),
    (0x1D51E, 0x1D539), (0x1D53B, 0x1D53E), (0x1D540, 0x1D544), (0x1D546, 0x1D546),
    (0x1D54A, 0x1D550), (0x1D552, 0x1D6A5), (0x1D6A8, 0x1D7CB), (0x1D7CE, 0x1D9FF),
    (0x1DA37, 0x1DA3A), (0x1DA6D, 0x1DA74), (0x1DA76, 0x1DA83), (0x1DA85, 0x1DA8B),
    (0x1DF00, 0x1DF1E), (0x1DF25, 0x1DF2A), (0x1E030, 0x1E06D), (0x1E100, 0x1E12C),
    (0x1E137, 0x1E13D), (0x1E140, 0x1E149), (0x1E14E, 0x1E14F), (0x1E290, 0x1E2AD),
    (0x1E2C0, 0x1E2EB), (0x1E2F0, 0x1E2F9), (0x1E2FF, 0x1E2FF), (0x1E4D0, 0x1E4EB),
    (0x1E4F0, 0x1E4F9), (0x1E7E0, 0x1E7E6), (0x1E7E8, 0x1E7EB), (0x1E7ED, 0x1E7EE),
    (0x1E7F0, 0x1E7FE), (0x1E800, 0x1E8C4), (0x1E8C7, 0x1E8CF), (0x1E900, 0x1E943),
    (0x1E94B, 0x1E94B), (0x1E950, 0x1E959), (0x1E95E, 0x1E95F), (0x1EC71, 0x1ECB4),
    (0x1ED01, 0x1ED3D), (0x1EE00, 0x1EE03), (0x1EE05, 0x1EE1F), (0x1EE21, 0x1EE22),
    (0x1EE24, 0x1EE24), (0x1EE27, 0x1EE27), (0x1EE29, 0x1EE32), (0x1EE34, 0x1EE37),
    (0x1EE39, 0x1EE39), (0x1EE3B, 0x1EE3B), (0x1EE42, 0x1EE42), (0x1EE47, 0x1EE47),
    (0x1EE49, 0x1EE49), (0x1EE4B, 0x1EE4B), (0x1EE4D, 0x1EE4F), (0x1EE51, 0x1EE52),
    (0x1EE54, 0x1EE54), (0x1EE57, 0x1EE57), (0x1EE59, 0x1EE59), (0x1EE5B, 0x1EE5B),
    (0x1EE5D, 0x1EE5D), (0x1EE5F, 0x1EE5F), (0x1EE61, 0x1EE62), (0x1EE64, 0x1EE64),
    (0x1EE67, 0x1EE6A), (0x1EE6C, 0x1EE72), (0x1EE74, 0x1EE77), (0x1EE79, 0x1EE7C),
    (0x1EE7E, 0x1EE7E), (0x1EE80, 0x1EE89), (0x1EE8B, 0x1EE9B), (0x1EEA1, 0x1EEA3),
    (0x1EEA5, 0x1EEA9), (0x1EEAB, 0x1EEBB), (0x1EEF0, 0x1EEF1), (0x1F000, 0x1F02B),
    (0x1F030, 0x1F093), (0x1F0A0, 0x1F0AE), (0x1F0B1, 0x1F0BF), (0x1F0C1, 0x1F0CF),
    (0x1F0D1, 0x1F0F5), (0x1F100, 0x1F1AC), (0x1F201, 0x1F201), (0x1F21A, 0x1F21A),
    (0x1F22F, 0x1F22F), (0x1F232, 0x1F236), (0x1F238, 0x1F23A), (0x1F250, 0x1F251),
    (0x1F300, 0x1F320), (0x1F322, 0x1F323), (0x1F32D, 0x1F335), (0x1F337, 0x1F37C),
    (0x1F37E, 0x1F395), (0x1F398, 0x1F398), (0x1F39C, 0x1F39D), (0x1F3A0, 0x1F3CA),
    (0x1F3CF, 0x1F3D3), (0x1F3E0, 0x1F3F2), (0x1F3F4, 0x1F3F4), (0x1F3F6, 0x1F3F6),
    (0x1F3F8, 0x1F3FA), (0x1F400, 0x1F43E), (0x1F440, 0x1F440), (0x1F442, 0x1F4FC),
    (0x1F4FE, 0x1F548), (0x1F54B, 0x1F56E), (0x1F571, 0x1F572), (0x1F57A, 0x1F586),
    (0x1F588, 0x1F589), (0x1F58E, 0x1F58F), (0x1F591, 0x1F5A4), (0x1F5A6, 0x1F5A7),
    (0x1F5A9, 0x1F5B0), (0x1F5B3, 0x1F5BB), (0x1F5BD, 0x1F5C1), (0x1F5C5, 0x1F5D0),
    (0x1F5D4, 0x1F5DB), (0x1F5DF, 0x1F5E0), (0x1F5E2, 0x1F5E2), (0x1F5E4, 0x1F5E7),
    (0x1F5E9, 0x1F5EE), (0x1F5F0, 0x1F5F2), (0x1F5F4, 0x1F5F9), (0x1F5FB, 0x1F6CA),
    (0x1F6CC, 0x1F6CC), (0x1F6D0, 0x1F6D5), (0x1F6E6, 0x1F6E8), (0x1F6EA, 0x1F6EC),
    (0x1F6F1, 0x1F6F2), (0x1F6F4, 0x1F6FA), (0x1F700, 0x1F776), (0x1F77B, 0x1F7D9),
    (0x1F7E0, 0x1F7EB), (0x1F800, 0x1F80B), (0x1F810, 0x1F847), (0x1F850, 0x1F859),
    (0x1F860, 0x1F887), (0x1F890, 0x1F8AD), (0x1F8B0, 0x1F8B1), (0x1F900, 0x1F90B),
    (0x1F90D, 0x1F93A), (0x1F93C, 0x1F945), (0x1F947, 0x1F971), (0x1F973, 0x1F976),
    (0x1F97A, 0x1F9A2), (0x1F9A5, 0x1F9AA), (0x1F9AE, 0x1F9CA), (0x1F9CD, 0x1F9FF),
    (0x1FA70, 0x1FA73), (0x1FA78, 0x1FA7A), (0x1FA80, 0x1FA82), (0x1FA90, 0x1FA95),
    (0x1FB94, 0x1FBCA), (0x1FBF0, 0x1FBF9), (0xF0000, 0xFFFFD), (0x100000, 0x10FFFD),
];

const LONG: u32 = 40;

fn known(ch: char) -> bool {
    let code = ch as u32;
    code < 0x80 || {
        let at = KNOWN.partition_point(|&(_, last)| last < code);
        KNOWN.get(at).is_some_and(|&(first, _)| first <= code)
    }
}

fn columns_of(ch: char) -> usize {
    bun_width::width(ch.encode_utf8(&mut [0; 4]))
}

fn agreed(ch: char) -> Option<usize> {
    known(ch).then(|| columns_of(ch))
}

fn regional(ch: char) -> bool {
    ('\u{1F1E6}'..='\u{1F1FF}').contains(&ch)
}

fn agreed_cluster(text: &str) -> Option<usize> {
    let mut chars = text.chars();
    let first = chars.next()?;
    let rest = chars.as_str();
    let mut tail = rest.chars();
    let keycap = matches!(first, '0'..='9' | '#' | '*')
        && tail.next() == Some('\u{FE0F}')
        && tail.next() == Some('\u{20E3}')
        && tail.next().is_none();
    let mut tail = rest.chars();
    let flag = regional(first) && tail.next().is_some_and(regional) && tail.next().is_none();
    if keycap || flag {
        return None;
    }
    let columns = agreed(first).filter(|&columns| columns > 0)?;
    if rest.is_empty() {
        return Some(columns);
    }
    if columns == 2 && rest.contains('\u{FE0E}') || text.len() > 21 {
        return None;
    }
    rest.chars().all(|ch| agreed(ch) == Some(0)).then_some(columns)
}

fn class(pattern: &str) -> regex::Regex {
    regex::Regex::new(pattern).expect("static pattern")
}

static FORMAT: LazyLock<regex::Regex> = LazyLock::new(|| class(r"^\p{Cf}$"));
static NONSPACING: LazyLock<regex::Regex> = LazyLock::new(|| class(r"^\p{Mn}$"));
static SPACING: LazyLock<regex::Regex> = LazyLock::new(|| class(r"^[\p{Mc}\x{0E33}\x{0EB3}\x{FF9E}\x{FF9F}]$"));
static SYLLABLE: LazyLock<regex::Regex> =
    LazyLock::new(|| class(r"^(?:\p{Mc}|\p{L}[\p{L}\p{M}])[\p{L}\p{M}]*$"));

fn is(set: &regex::Regex, ch: char) -> bool {
    set.is_match(ch.encode_utf8(&mut [0; 4]))
}

fn format(ch: char) -> bool {
    is(&FORMAT, ch)
}

fn invisible(ch: char) -> bool {
    (ch == '\u{2065}' || format(ch)) && !('\u{E0000}'..='\u{E007F}').contains(&ch)
}

fn cells_bounds(text: &str) -> (usize, usize) {
    if let Some(columns) = agreed_cluster(text) {
        return (columns, columns);
    }
    // An emoji asked for in text presentation: one column or two.
    if text.strip_suffix('\u{FE0E}').is_some_and(|emoji| agreed_cluster(emoji) == Some(2)) {
        return (1, 2);
    }
    let most = if text.len() <= 21 && SYLLABLE.is_match(text) {
        text.chars()
            .map(|ch| if is(&SPACING, ch) { columns_of(ch).max(1) } else { agreed(ch).unwrap_or(2) })
            .sum()
    } else {
        text.chars()
            .map(|ch| {
                if invisible(ch) {
                    6
                } else {
                    agreed(ch).unwrap_or(if ch == '\u{17D8}' { 3 } else { 2 }).max(1)
                }
            })
            .sum()
    };
    (0, most)
}

fn width_bounds(cluster: &str) -> (usize, usize) {
    let mut units = cluster.encode_utf16();
    if let (first, None) = (units.next(), units.next()) {
        if first.is_none_or(|unit| unit < 127) {
            return (1, 1);
        }
    }
    let columns = bun_width::width(cluster);
    let (fewest, most) = cells_bounds(&settled(cluster));
    (fewest.min(columns), most.max(columns))
}

fn width_in_doubt(cluster: &str) -> bool {
    let (fewest, most) = width_bounds(cluster);
    fewest != most
}

fn utf16_units(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

fn composed(text: &str) -> Cow<'_, str> {
    let mut chars = text.chars();
    let (Some(first), Some(second)) = (chars.next(), chars.next()) else {
        return Cow::Borrowed(text);
    };
    let third = chars.next();
    if chars.next().is_some() {
        return Cow::Borrowed(text);
    }
    let trailing = |ch: char| ('\u{11A8}'..='\u{11C2}').contains(&ch);
    let (syllable, last) = match (first, second, third) {
        ('\u{1100}'..='\u{1112}', '\u{1161}'..='\u{1175}', last) if last.is_none_or(trailing) => {
            (0xAC00 + ((first as u32 - 0x1100) * 21 + (second as u32 - 0x1161)) * 28, last)
        }
        // A syllable that already has a final consonant takes no other.
        ('\u{AC00}'..='\u{D7A3}', last, None) if trailing(last) && (first as u32 - 0xAC00) % 28 == 0 => {
            (first as u32, Some(last))
        }
        _ => return Cow::Borrowed(text),
    };
    let code = syllable + last.map_or(0, |last| last as u32 - 0x11A7);
    char::from_u32(code).map_or(Cow::Borrowed(text), |syllable| Cow::Owned(syllable.to_string()))
}

fn bare_joiners(text: &str) -> Option<usize> {
    let kept = text.trim_end_matches('\u{200D}');
    if kept.len() == text.len() || kept.chars().next_back().is_some_and(|ch| is(&NONSPACING, ch)) {
        return None;
    }
    Some(kept.len())
}

fn settled(cluster: &str) -> Cow<'_, str> {
    let text = composed(cluster);
    match bare_joiners(&text) {
        Some(cut) => Cow::Owned(text[..cut].to_owned()),
        None => text,
    }
}

fn written(cluster: &str, drop_selectors: bool) -> Cow<'_, str> {
    let mut units = cluster.encode_utf16();
    if let (Some(unit), None) = (units.next(), units.next()) {
        if unit != 0x200D {
            return Cow::Borrowed(cluster);
        }
    }
    let mut text = Cow::Borrowed(cluster);
    if drop_selectors {
        let bare = cluster.replace('\u{FE0F}', "");
        if !bare.is_empty() {
            text = Cow::Owned(bare);
        }
    }
    let text = if text.ends_with('\u{200D}') {
        match bare_joiners(&text) {
            Some(cut) => Cow::Owned(text[..cut].to_owned()),
            None => text,
        }
    } else {
        let syllable = match composed(&text) {
            Cow::Owned(syllable) => Some(syllable),
            Cow::Borrowed(_) => None,
        };
        syllable.map_or(text, Cow::Owned)
    };
    let lead = text.char_indices().find(|&(_, ch)| !format(ch)).map_or(text.len(), |(at, _)| at);
    if lead == 0 || lead == text.len() {
        text
    } else {
        Cow::Owned(text[lead..].to_owned())
    }
}

fn inner_selectors_dropped(text: &str) -> String {
    let end = text.strip_suffix('\u{FE0F}').map_or(text.len(), str::len);
    let mut kept: String = text[..end].chars().filter(|&ch| ch != '\u{FE0F}').collect();
    kept.push_str(&text[end..]);
    kept
}

fn cut_to(text: &str, room: usize) -> Cow<'_, str> {
    let (mut keep, mut taken) = (0, 0);
    for (at, ch) in text.char_indices() {
        if taken < room {
            keep = at;
        }
        let columns = if regional(ch) { 1 } else { columns_of(ch) };
        if at > 0 && columns == 2 && taken + columns > room {
            let head = &text[..keep];
            let head = bare_joiners(head).map_or(head, |cut| &head[..cut]);
            return Cow::Owned(format!("{head}\u{FFFD}"));
        }
        taken += columns.max(1);
    }
    Cow::Borrowed(text)
}

fn overflows(text: &str, room: usize) -> bool {
    if 2 * utf16_units(text) <= room {
        return false;
    }
    let count = text.chars().count();
    let mut taken = 0;
    text.chars().enumerate().any(|(index, ch)| {
        let columns = if regional(ch) { 1 } else { columns_of(ch).max(1) };
        taken += columns;
        columns > 1 && taken + usize::from(index + 1 < count) > room
    })
}

fn in_screen() -> bool {
    crate::terminal_io::env("STY").is_some()
        || match crate::terminal_io::mux() {
            Some(mux) => mux == "screen",
            None => crate::terminal_io::env("TERM").is_some_and(|term| term.starts_with("screen")),
        }
}

static VERSION_REPLIED: AtomicBool = AtomicBool::new(false);

pub(crate) fn note_version_reply() {
    VERSION_REPLIED.store(true, Ordering::Relaxed);
}

fn screen_drops_selectors(in_screen: bool) -> bool {
    in_screen
        && (crate::terminal_io::env("CLAUDE_BG_BACKEND").as_deref() == Some("daemon")
            || !VERSION_REPLIED.load(Ordering::Relaxed))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn painted(links: bool, classic: bool, input: &[u8]) -> Vec<u8> {
        let mut writer = AnsiStdout::with_links(links);
        writer.painter.classic = Some(classic);
        let mut out = writer.rewrite(input);
        writer.settle(&mut out);
        out
    }

    fn rewrite(input: &[u8]) -> Vec<u8> {
        painted(true, false, input)
    }

    #[test]
    fn inline_frames_scroll_from_the_shell_cursor_and_revisit_prior_rows() {
        let mut writer = AnsiStdout::inline(true);
        let mut bytes = writer.rewrite(b"\x1b[1;1Hfirst\x1b[3;2Hlast\x1b[1;1Hnext");
        writer.settle(&mut bytes);
        assert_eq!(bytes, b"first\r\n\r\n\x1b[2Glast\x1b[2A\x1b[1Gnext");
    }

    #[test]
    fn rewrites_base_colours() {
        assert_eq!(rewrite(b"\x1b[38;5;11mA\x1b[39m"), b"\x1b[93mA\x1b[39m".to_vec());
        assert_eq!(rewrite(b"\x1b[48;5;0mC"), b"\x1b[40mC".to_vec());
    }

    #[test]
    fn writes_one_sequence_per_style_in_the_reference_order() {
        assert_eq!(
            rewrite(b"\x1b[2m\x1b[38;5;7;48;5;16mB\x1b[0m"),
            b"\x1b[48;5;16m\x1b[37m\x1b[2mB\x1b[22m\x1b[39m\x1b[49m".to_vec()
        );
        assert_eq!(
            rewrite(b"\x1b[38;5;174;48;5;16mA\x1b[1m\x1b[39;49mB\x1b[0m"),
            b"\x1b[48;5;16m\x1b[38;5;174mA\x1b[39m\x1b[49m\x1b[1mB\x1b[22m".to_vec()
        );
        assert_eq!(
            rewrite(b"\x1b[1;2mA\x1b[22;2mB\x1b[0m"),
            b"\x1b[2m\x1b[1mA\x1b[22m\x1b[2mB\x1b[22m".to_vec()
        );
    }

    #[test]
    fn leaves_extended_colours() {
        assert_eq!(rewrite(b"\x1b[38;5;220mA"), b"\x1b[38;5;220mA".to_vec());
        assert_eq!(rewrite(b"\x1b[1;93mB\x1b[0m"), b"\x1b[93m\x1b[1mB\x1b[22m\x1b[39m".to_vec());
    }

    #[test]
    fn holds_partial_sequences() {
        assert_eq!(split_complete(b"x\x1b[38;5"), 1);
        assert_eq!(split_complete("x\u{2500}".as_bytes()), 4);
        assert_eq!(split_complete(&"x\u{2500}".as_bytes()[..3]), 1);
    }

    #[test]
    fn turns_underline_colour_into_link() {
        assert_eq!(
            rewrite(b"\x1b[58;5;1mG\x1b[59m"),
            b"\x1b]8;id=zaxmda;https://code.claude.com/docs/en/security\x07G\x1b]8;;\x07".to_vec()
        );
    }

    #[test]
    fn drops_links_where_the_terminal_cannot_show_them() {
        assert_eq!(painted(false, false, b"\x1b[58;5;1mG\x1b[59m"), b"G".to_vec());
        assert_eq!(painted(false, false, b"G\x1b[59m"), b"G".to_vec());
    }

    #[test]
    fn classic_paint_writes_the_space_that_opens_the_run() {
        let out = painted(true, true, b"\x1b[1;1Hon\x1b[38;5;246m (shift+tab to cycle)\x1b[39m");
        assert_eq!(
            out,
            b"\x1b[1;1Hon\x1b[38;5;246m (shift+tab\x1b[15Gto\x1b[18Gcycle)\x1b[39m".to_vec()
        );
    }

    #[test]
    fn classic_paint_skips_the_logo_runs_gaps() {
        let out = painted(true, true, "\x1b[2;1H\x1b[38;5;174m \u{259d}\u{259d}   \u{259d}\u{259d} \x1b[39m".as_bytes());
        assert_eq!(
            out,
            "\x1b[2;1H\x1b[38;5;174m \u{259d}\u{259d}\x1b[7G\u{259d}\u{259d}\x1b[10G\x1b[39m".as_bytes().to_vec()
        );
    }

    #[test]
    fn classic_paint_keeps_spaces_that_show() {
        let out = painted(true, true, b"\x1b[1;1H\x1b[48;5;16ma b\x1b[49m");
        assert_eq!(out, b"\x1b[1;1H\x1b[48;5;16ma b\x1b[49m".to_vec());
    }

    #[test]
    fn classic_paint_diffs_rows_inside_the_previous_frame_height() {
        let mut writer = AnsiStdout::with_links(true);
        writer.painter.classic = Some(true);
        writer.painter.prev_rows = 5;
        let input = b"\x1b[3;1Hon\x1b[38;5;246m (shift+tab to cycle)\x1b[39m";
        let mut out = writer.rewrite(input);
        writer.settle(&mut out);
        assert_eq!(out, input.to_vec());
    }

    #[test]
    fn fullscreen_first_frame_writes_every_space() {
        let out = painted(true, false, b"\x1b[1;1H\x1b[38;5;246mHaiku 5.5\x1b[39m");
        assert_eq!(out, b"\x1b[1;1H\x1b[38;5;246mHaiku 5.5\x1b[39m".to_vec());
    }

    #[test]
    fn blank_runs_become_erases() {
        let mut writer = AnsiStdout::with_links(true);
        writer.painter.classic = Some(false);
        let mut first = writer.rewrite(b"\x1b[1;1Habcd");
        writer.settle(&mut first);
        writer.painter.end_frame();
        let mut second = writer.rewrite(b"\x1b[1;1H    \x1b[1;6H\x1b[K");
        writer.settle(&mut second);
        assert_eq!(second, b"\x1b[1;1H\x1b[1;6H\x1b[1;1H\x1b[K".to_vec());
        let mut writer = AnsiStdout::with_links(true);
        writer.painter.classic = Some(false);
        let mut first = writer.rewrite(b"\x1b[1;1Habcdef");
        writer.settle(&mut first);
        writer.painter.end_frame();
        let mut second = writer.rewrite(b"\x1b[1;1H  ");
        writer.settle(&mut second);
        assert_eq!(second, b"\x1b[1;1H\x1b[1;1H  \x1b[1;3H".to_vec());
    }

    #[test]
    fn classic_paint_writes_rows_that_already_hold_content() {
        let mut writer = AnsiStdout::with_links(true);
        writer.painter.classic = Some(true);
        let mut first = writer.rewrite(b"\x1b[1;1Hab");
        writer.settle(&mut first);
        writer.painter.end_frame();
        let mut second = writer.rewrite(b"\x1b[1;1H\x1b[2ma b c\x1b[0m");
        writer.settle(&mut second);
        assert_eq!(second, b"\x1b[1G\x1b[2ma b c\x1b[22m".to_vec());
        let mut third = writer.rewrite(b"\x1b[2;1H\x1b[2ma b c\x1b[0m");
        writer.settle(&mut third);
        assert_eq!(third, b"\x1b[1B\x1b[1G\x1b[2ma\x1b[3Gb\x1b[5Gc\x1b[22m".to_vec());
    }

    #[test]
    fn classic_paint_scrolls_the_appended_row_with_the_frame() {
        let mut writer = AnsiStdout::inline(true);
        let mut first = writer.rewrite(b"\x1b[5;1Hbusy");
        writer.settle(&mut first);
        writer.painter.end_frame();
        writer.painter.prev_rows = 5;
        writer.painter.scroll_up(3, 5);
        let mut out = writer.rewrite(b"\x1b[2;1H    \x1b[3;1H\x1b[2ma b");
        writer.settle(&mut out);
        assert!(out.windows(3).any(|bytes| bytes == b"\x1b[K"), "erase the old status after scrolling: {out:?}");
        assert!(out.windows(6).any(|bytes| bytes == b"a\x1b[3Gb"), "skip fresh spaces below it: {out:?}");
    }

    #[test]
    fn a_shorter_frame_gives_up_the_rows_the_taller_one_left() {
        assert_eq!(given_up_rows(12, 12, 30), None, "an unchanged frame gives up nothing");
        assert_eq!(given_up_rows(10, 14, 30), None, "a taller frame keeps its rows");
        assert_eq!(given_up_rows(20, 12, 30), Some((12, 8)), "the eight rows below");
        assert_eq!(given_up_rows(40, 28, 30), Some((28, 2)), "the screen ends the pass");
        assert_eq!(given_up_rows(30, 30, 30), None, "a frame filling the screen gives up nothing");
    }

    #[test]
    fn frame_bottoms_compare_in_screen_rows_not_frame_lines() {
        assert_eq!(frame_bottom_of(12, None, 30), Some(12));
        assert_eq!(frame_bottom_of(12, Some(14), 30), Some(14));
        assert_eq!(frame_bottom_of(48, None, 30), Some(30));
        assert_eq!(frame_bottom_of(48, Some(29), 30), Some(30));
        assert_eq!(given_up_rows(frame_bottom_of(48, None, 30).unwrap(), frame_bottom_of(48, None, 30).unwrap(), 30), None);
        assert_eq!(frame_bottom_of(0, Some(27), 30), Some(27));
        assert_eq!(frame_bottom_of(0, None, 30), None);
    }

    #[test]
    fn shrinking_frames_erase_the_rows_they_give_up_below_the_frame() {
        let mut writer = AnsiStdout::with_links(true);
        writer.painter.classic = Some(true);
        let mut first = writer.rewrite(b"\x1b[5;1Hlast");
        writer.settle(&mut first);
        writer.painter.end_frame();
        assert_eq!(
            writer.erase_rows_below_bytes(5, 3),
            b"\r\x1b[1B\x1b[K\r\x1b[1B\x1b[K\r\x1b[1B\x1b[K\r\x1b[2A".to_vec()
        );
        let mut writer = AnsiStdout::with_links(true);
        writer.painter.classic = Some(true);
        let mut first = writer.rewrite(b"\x1b[2;1Hab");
        writer.settle(&mut first);
        writer.painter.end_frame();
        assert_eq!(writer.erase_rows_below_bytes(2, 1), b"\r\x1b[1B\x1b[K".to_vec());
    }

    const IDLE: &[u8] = b"\x1b[39m\x1b[49m\x1b[59m\x1b[0m\x1b[?25l\x1b[28;3H";

    #[test]
    fn an_unchanged_frame_writes_nothing() {
        for classic in [true, false] {
            let mut writer = AnsiStdout::with_links(true);
            writer.painter.classic = Some(classic);
            let mut first = writer.rewrite(b"\x1b[1;1Hab");
            first.extend(writer.rewrite(IDLE));
            writer.settle(&mut first);
            writer.painter.end_frame();
            assert!(first.windows(6).any(|w| w == b"\x1b[?25l"), "classic {classic}");
            let mut idle = writer.rewrite(IDLE);
            writer.settle(&mut idle);
            assert_eq!(idle, b"", "classic {classic}");
        }
    }

    #[test]
    fn fullscreen_readdresses_after_a_glyph() {
        let mut writer = AnsiStdout::with_links(true);
        writer.painter.classic = Some(false);
        let mut out = writer.rewrite(b"\x1b[28;3H\x1b[28;3Hx\x1b[28;4H\x1b[28;3H");
        writer.settle(&mut out);
        assert_eq!(out, b"\x1b[28;3Hx\x1b[28;4H\x1b[28;3H".to_vec());
    }

    #[test]
    fn cursor_visibility_is_written_again_after_a_clear() {
        let mut writer = AnsiStdout::with_links(true);
        writer.painter.classic = Some(false);
        let mut out = writer.rewrite(b"\x1b[?25l\x1b[?25l\x1b[?25h\x1b[2J\x1b[?25h");
        writer.settle(&mut out);
        assert_eq!(out, b"\x1b[?25l\x1b[?25h\x1b[2J\x1b[?25h".to_vec());
    }

    fn fresh_row(input: &str) -> Vec<u8> {
        let mut writer = AnsiStdout::with_links(true);
        writer.painter.classic = Some(true);
        writer.painter.viewport = Some(110);
        writer.painter.screen = Some(false);
        let mut out = writer.rewrite(input.as_bytes());
        writer.settle(&mut out);
        out
    }

    #[test]
    fn graphemes_terminals_disagree_on_are_in_doubt() {
        assert_eq!(width_bounds("a"), (1, 1));
        assert_eq!(width_bounds("\u{276F}"), (1, 1));
        assert_eq!(width_bounds("👍"), (2, 2));
        assert_eq!(width_bounds("🌹"), (2, 2));
        assert_eq!(width_bounds("🇹🇭"), (0, 4));
        assert_eq!(width_bounds("0\u{FE0F}\u{20E3}"), (0, 5));
        assert_eq!(width_bounds("🚣\u{200D}♀\u{FE0F}"), (0, 11));
        assert_eq!(width_bounds("🏵"), (0, 2));
        assert_eq!(width_bounds("🌹\u{FE0E}"), (1, 2));
        assert!(!width_in_doubt("─"));
        assert!(width_in_doubt("🇹🇭"));
    }

    #[test]
    fn a_joined_emoji_advances_by_its_whole_width() {
        assert_eq!(
            fresh_row("\x1b[2;3H\x1b[38;5;246m  🚣\u{200D}♀\u{FE0F}   :rowing_woman:\x1b[39m"),
            "\x1b[2;3H\x1b[38;5;246m \x1b[6G \x1b[5G🚣\u{200D}♀\u{FE0F}\r\x1b[7G   :rowing_woman:\x1b[39m".as_bytes()
        );
        assert_eq!(
            fresh_row("\x1b[2;3H\x1b[38;5;246m  0\u{FE0F}\u{20E3}   :zero:\x1b[39m"),
            "\x1b[2;3H\x1b[38;5;246m \x1b[6G \x1b[5G0\u{FE0F}\u{20E3}\r\x1b[7G   :zero:\x1b[39m".as_bytes()
        );
    }

    #[test]
    fn a_one_column_emoji_in_doubt_is_passed_by_column() {
        assert_eq!(
            fresh_row("\x1b[2;3H\x1b[38;5;246m  🏵    :rosette:\x1b[39m"),
            "\x1b[2;3H\x1b[38;5;246m \x1b[5G🏵\r\x1b[6G \x1b[10G:rosette:\x1b[39m".as_bytes()
        );
        assert_eq!(fresh_row("\x1b[2;5H🏵  "), "\x1b[2;5H🏵\r\x1b[6G\x1b[8G".as_bytes());
    }

    #[test]
    fn a_grapheme_split_across_writes_is_painted_whole() {
        let mut writer = AnsiStdout::with_links(true);
        writer.painter.classic = Some(true);
        writer.painter.viewport = Some(110);
        writer.painter.screen = Some(false);
        let mut out = writer.rewrite("\x1b[2;5H🚣".as_bytes());
        out.extend(writer.rewrite("\u{200D}♀\u{FE0F}x".as_bytes()));
        writer.settle(&mut out);
        assert_eq!(out, "\x1b[2;5H\x1b[6G \x1b[5G🚣\u{200D}♀\u{FE0F}\r\x1b[7Gx".as_bytes());
    }

    #[test]
    fn a_space_after_a_wide_glyph_is_written_where_the_cursor_stands() {
        let mut writer = AnsiStdout::with_links(true);
        writer.painter.classic = Some(false);
        writer.painter.viewport = Some(60);
        let mut first = writer.rewrite("\x1b[22;1H\u{276F} :ro\x1b[7m \x1b[27m".as_bytes());
        writer.settle(&mut first);
        writer.painter.end_frame();
        let mut second = writer.rewrite("\x1b[22;3H🌹 \x1b[22;6H".as_bytes());
        writer.settle(&mut second);
        assert_eq!(second, "\x1b[22;3H🌹 ".as_bytes());
    }

    #[test]
    fn an_erase_after_a_wide_glyph_starts_where_the_cursor_stands() {
        let mut writer = AnsiStdout::with_links(true);
        writer.painter.classic = Some(false);
        writer.painter.viewport = Some(60);
        let mut first = writer.rewrite("\x1b[22;1H\u{276F} hi :thumb\x1b[7m \x1b[27m".as_bytes());
        writer.settle(&mut first);
        writer.painter.end_frame();
        let mut second = writer.rewrite("\x1b[22;6H👍 \x1b[7m \x1b[27m   \x1b[22;9H".as_bytes());
        writer.settle(&mut second);
        assert_eq!(second, "\x1b[22;6H👍 \x1b[7m \x1b[27m\x1b[K\x1b[22;9H".as_bytes());
    }

    #[test]
    fn a_row_erased_from_its_start_is_painted_fresh() {
        let mut writer = AnsiStdout::with_links(true);
        writer.painter.classic = Some(false);
        writer.painter.viewport = Some(60);
        writer.painter.screen = Some(false);
        let mut first = writer.rewrite("\x1b[18;1H  \x1b[38;5;246m  🇹🇭   :thailand:\x1b[39m".as_bytes());
        writer.settle(&mut first);
        writer.painter.end_frame();
        let mut second =
            writer.rewrite("\x1b[18;1H\x1b[K\x1b[18;1H  \x1b[38;5;246m  👎   :thumbsdown:\x1b[39m   ".as_bytes());
        writer.settle(&mut second);
        assert_eq!(
            second,
            "\x1b[18;1H\x1b[K\x1b[18;3H\x1b[38;5;246m \x1b[18;5H👎\x1b[18;10H:thumbsdown:\x1b[18;25H\x1b[39m".as_bytes()
        );
    }
}
