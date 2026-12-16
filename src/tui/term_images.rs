use std::hash::{Hash, Hasher};
use std::io::Write;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::Instant;

use base64::Engine;
use indexmap::{IndexMap, IndexSet};
use ratatui::buffer::Buffer;
use ratatui::style::{Color, Style};
use ratatui::text::Span;
use serde_json::Value;

use crate::terminal_io::images::{self, KittyPixels, Passthrough, TmuxPane, DIACRITICS, KITTY_PLACEHOLDER};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Protocol {
    Kitty,
    Iterm,
}

const INDEXED_LEVEL: u8 = 2;
const TRUECOLOR_LEVEL: u8 = 3;
pub(super) const SMALL_ID_WIDTH: u8 = 8;
pub(super) const WIDE_ID_WIDTH: u8 = 24;
const SMALL_IDS: u64 = 256;
const WIDE_IDS: u64 = 16_777_216;
const ITERM_IDS: u64 = 16_777_216;
const FRAME_BYTES: usize = 3_145_728;
const BACKED_UP: usize = 8;
const REUSE_KEYS: usize = 256;
const SAVE: &str = "\x1b7";
const RESTORE: &str = "\x1b8";
const ITERM_REFERENCE: &str = "iTerm2 image: a file or shm source is not sent";
const PNG_SIZE: &str = "PNG: RGBA bytes do not match the size";
const PNG_MAX_SIDE: u64 = 10_000;

fn random_in(lo: u64, hi: u64) -> u64 {
    use ring::rand::SecureRandom;
    let mut bytes = [0u8; 8];
    let _ = ring::rand::SystemRandom::new().fill(&mut bytes);
    lo + u64::from_le_bytes(bytes) % (hi - lo).max(1)
}

struct Pending {
    sequence: Arc<str>,
    consumed: bool,
}

struct Live {
    is_sent: bool,
    resend: Option<Arc<str>>,
    protocol: Protocol,
    cells: Option<(usize, usize)>,
    is_drawn: bool,
    is_dirty: bool,
    deferred_since: Option<u64>,
    has_glyphs: bool,
    reuse_key: Option<String>,
}

pub(super) struct Images {
    live: IndexMap<u64, Live>,
    pending_deletes: IndexSet<u64>,
    pending_transmits: IndexMap<u64, Vec<Pending>>,
    pending_orphans: Vec<Arc<str>>,
    free_small: IndexSet<u64>,
    free_iterm: IndexMap<String, Vec<u64>>,
    placements: u64,
    next_wide: u64,
    pub(super) tmux_passthrough: bool,
    draw_held: bool,
    random: fn(u64, u64) -> u64,
}

fn request_frame() {
    super::frame_clock::changed();
}

impl Images {
    fn new(random: fn(u64, u64) -> u64) -> Images {
        Images {
            live: IndexMap::new(),
            pending_deletes: IndexSet::new(),
            pending_transmits: IndexMap::new(),
            pending_orphans: Vec::new(),
            free_small: IndexSet::new(),
            free_iterm: IndexMap::new(),
            placements: 0,
            next_wide: random(SMALL_IDS, WIDE_IDS),
            tmux_passthrough: false,
            draw_held: false,
            random,
        }
    }

    pub(super) fn allocate(&mut self, width: u8, protocol: Protocol, reuse_key: Option<&str>) -> Option<u64> {
        let id = match protocol {
            Protocol::Iterm => Some(self.take_iterm(reuse_key)),
            Protocol::Kitty if width == SMALL_ID_WIDTH => self.take_small(),
            Protocol::Kitty => Some(self.take_wide()),
        }?;
        self.live.insert(
            id,
            Live {
                is_sent: false,
                resend: None,
                protocol,
                cells: None,
                is_drawn: false,
                is_dirty: false,
                deferred_since: None,
                has_glyphs: false,
                reuse_key: reuse_key.map(str::to_string),
            },
        );
        Some(id)
    }

    pub(super) fn transmit(
        &mut self,
        id: u64,
        sequence: impl FnOnce(u64) -> Result<String, &'static str>,
        resend: bool,
        cells: Option<(usize, usize)>,
    ) -> bool {
        let consumed = !resend;
        if !self.live.contains_key(&id) || consumed && self.is_backed_up(id) {
            return false;
        }
        let Some(entry) = self.live.get_mut(&id) else { return false };
        if entry.protocol == Protocol::Iterm {
            let Some(cells) = cells.filter(|_| resend) else { return false };
            let Ok(sequence) = sequence(id) else { return false };
            entry.resend = Some(sequence.into());
            entry.cells = Some(cells);
            entry.is_dirty = true;
            request_frame();
            return true;
        }
        let Ok(sequence) = sequence(id) else { return false };
        let sequence: Arc<str> = sequence.into();
        entry.is_sent = true;
        entry.resend = (!consumed).then(|| sequence.clone());
        self.queue(id, Pending { sequence, consumed });
        request_frame();
        true
    }

    pub(super) fn is_backed_up(&self, id: u64) -> bool {
        self.pending_transmits.get(&id).map_or(0, |list| list.iter().filter(|pending| pending.consumed).count()) >= BACKED_UP
    }

    pub(super) fn free(&mut self, id: u64) {
        let Some(entry) = self.live.shift_remove(&id) else { return };
        if entry.protocol == Protocol::Iterm {
            if let Some(key) = entry.reuse_key {
                let mut ids = self.free_iterm.shift_remove(&key).unwrap_or_default();
                ids.push(id);
                self.free_iterm.insert(key, ids);
                if self.free_iterm.len() > REUSE_KEYS {
                    self.free_iterm.shift_remove_index(0);
                }
            }
            return;
        }
        for pending in self.pending_transmits.shift_remove(&id).unwrap_or_default() {
            if pending.consumed {
                self.pending_orphans.push(pending.sequence);
            }
        }
        if id < SMALL_IDS {
            self.free_small.insert(id);
        }
        if entry.is_sent {
            self.pending_deletes.insert(id);
            request_frame();
        }
    }

    fn retransmit_all(&mut self) {
        let mut sends = Vec::new();
        for (&id, entry) in self.live.iter_mut() {
            if entry.protocol == Protocol::Iterm {
                entry.is_dirty = true;
                continue;
            }
            if let Some(resend) = &entry.resend {
                sends.push((id, resend.clone()));
            }
        }
        for (id, sequence) in sends {
            self.queue(id, Pending { sequence, consumed: false });
        }
    }

    pub(super) fn drain(&mut self) -> String {
        let mut out: String = self.pending_orphans.drain(..).map(|sequence| sequence.to_string()).collect();
        for id in self.pending_deletes.drain(..) {
            out.push_str(&images::kitty_delete(id).unwrap_or_default());
        }
        let mut bytes = 0;
        while let Some((_, list)) = self.pending_transmits.first_mut() {
            while let Some(first) = list.first() {
                if bytes > 0 && bytes + first.sequence.len() > FRAME_BYTES {
                    request_frame();
                    return self.for_outer(out);
                }
                bytes += first.sequence.len();
                out.push_str(&first.sequence);
                list.remove(0);
            }
            self.pending_transmits.shift_remove_index(0);
        }
        self.for_outer(out)
    }

    fn redraw_inline(&mut self) {
        if !self.has_iterm_images() {
            return;
        }
        for entry in self.live.values_mut().filter(|entry| entry.protocol == Protocol::Iterm) {
            entry.is_dirty = true;
        }
        request_frame();
    }

    fn request_draw(&self) {
        if self.has_iterm_images() {
            request_frame();
        }
    }

    fn resend_all(&mut self) {
        if self.live.is_empty() {
            return;
        }
        self.retransmit_all();
        request_frame();
    }

    fn for_outer(&self, text: String) -> String {
        if self.tmux_passthrough && !text.is_empty() { images::tmux_passthrough_stream(&text) } else { text }
    }

    pub(super) fn place_iterm(
        &mut self,
        screen: &Buffer,
        before: Option<&Buffer>,
        at: &dyn Fn(i64, i64) -> Option<String>,
        tmux_at: Option<&dyn Fn(i64, i64) -> Option<(u64, u64)>>,
        fresh: bool,
    ) -> String {
        self.draw_held = false;
        if !self.has_iterm_images() {
            return String::new();
        }
        let width = usize::from(screen.area.width).max(1);
        let before = before.filter(|before| before.area.width == screen.area.width);
        let known = before.map_or(0, |before| before.content.len());
        let written = |index: usize| before.is_none_or(|before| index >= known || before.content[index] != screen.content[index]);
        let spots = placeholders(screen);
        let mut out = String::new();
        let mut bytes = 0;
        self.placements += 1;
        let placements = self.placements;
        let mut order: Vec<u64> = self.live.keys().copied().collect();
        order.sort_by_key(|id| self.live[id].deferred_since.unwrap_or(u64::MAX));
        for id in order {
            let Some(entry) = self.live.get_mut(&id) else { continue };
            let (Protocol::Iterm, Some((columns, rows)), Some(sequence)) = (entry.protocol, entry.cells, entry.resend.clone()) else { continue };
            let Some(spot) = spots.get(&id) else {
                entry.is_drawn = false;
                entry.has_glyphs = false;
                continue;
            };
            let glyphs = spot.indexes.iter().any(|&index| written(index));
            let had_glyphs = entry.has_glyphs;
            entry.has_glyphs |= glyphs;
            let whole = spot.consistent && spot.count == columns * rows && spot.last_row < rows && spot.last_column < columns;
            let bottom = spot.origin_y + rows as i64 - 1;
            let on_screen = |y: i64| match tmux_at {
                None => at(spot.origin_x, y).map(Spot::Cup),
                Some(tmux_at) => tmux_at(spot.origin_x, y).map(|(row, column)| Spot::Pane(row, column)),
            };
            let origin = if whole { on_screen(spot.origin_y) } else { None };
            if let Some(origin) = origin.filter(|_| on_screen(bottom).is_some()) {
                if !entry.is_dirty && entry.is_drawn && !glyphs {
                    continue;
                }
                if tmux_at.is_some() && glyphs {
                    entry.is_drawn = false;
                    entry.is_dirty = true;
                    request_frame();
                    continue;
                }
                if !fresh {
                    entry.is_drawn = false;
                    entry.is_dirty = true;
                    self.draw_held = true;
                    continue;
                }
                if bytes > 0 && bytes + sequence.len() > FRAME_BYTES {
                    entry.is_drawn = false;
                    entry.is_dirty = true;
                    entry.deferred_since.get_or_insert(placements);
                    request_frame();
                    continue;
                }
                match origin {
                    Spot::Cup(cup) => {
                        out.push_str(&cup);
                        out.push_str(&sequence);
                    }
                    Spot::Pane(row, column) => {
                        out.push_str(&images::iterm_through_tmux(&sequence, row as u32, column as u32).unwrap_or_default());
                    }
                }
                bytes += sequence.len();
                entry.is_drawn = true;
                entry.is_dirty = false;
                entry.deferred_since = None;
                entry.has_glyphs = false;
                continue;
            }
            entry.is_drawn = false;
            entry.has_glyphs = false;
            let erased: Vec<usize> = if had_glyphs { spot.indexes.clone() } else { spot.indexes.iter().copied().filter(|&index| written(index)).collect() };
            for (x, y, length) in runs(&erased, width) {
                if let Some(cup) = at(x as i64, y as i64) {
                    out.push_str(&cup);
                    out.push_str(&format!("\x1b[{length}X"));
                }
            }
        }
        if out.is_empty() { out } else { format!("{SAVE}{out}{RESTORE}") }
    }

    pub(super) fn has_held_draw(&self) -> bool {
        self.draw_held
    }

    pub(super) fn has_iterm_images(&self) -> bool {
        self.live.values().any(|entry| entry.protocol == Protocol::Iterm)
    }

    pub(super) fn size(&self) -> usize {
        self.live.len()
    }

    fn queue(&mut self, id: u64, pending: Pending) {
        let list = self.pending_transmits.entry(id).or_default();
        if !pending.consumed {
            list.retain(|each| each.consumed);
        }
        list.push(pending);
    }

    fn take_small(&mut self) -> Option<u64> {
        if let Some(id) = self.free_small.shift_remove_index(0) {
            return Some(id);
        }
        let open: Vec<u64> = (1..SMALL_IDS).filter(|id| !self.live.contains_key(id)).collect();
        if open.is_empty() {
            return None;
        }
        Some(open[(self.random)(0, open.len() as u64) as usize])
    }

    fn take_iterm(&mut self, reuse_key: Option<&str>) -> u64 {
        if let Some(key) = reuse_key {
            let reused = self.free_iterm.get_mut(key).and_then(|ids| (!ids.is_empty()).then(|| ids.remove(0)));
            if self.free_iterm.get(key).is_some_and(Vec::is_empty) {
                self.free_iterm.shift_remove(key);
            }
            if let Some(id) = reused.filter(|id| !self.live.contains_key(id)) {
                return id;
            }
        }
        loop {
            let id = (self.random)(SMALL_IDS, ITERM_IDS);
            if !self.live.contains_key(&id) && !self.free_iterm.values().any(|ids| ids.contains(&id)) {
                return id;
            }
        }
    }

    fn take_wide(&mut self) -> u64 {
        let mut id = self.next_wide;
        loop {
            id = if id + 1 >= WIDE_IDS { SMALL_IDS } else { id + 1 };
            if !self.live.contains_key(&id) {
                break;
            }
        }
        self.next_wide = id;
        id
    }
}

enum Spot {
    Cup(String),
    Pane(u64, u64),
}

struct Placed {
    origin_x: i64,
    origin_y: i64,
    count: usize,
    consistent: bool,
    last_row: usize,
    last_column: usize,
    indexes: Vec<usize>,
}

static DIACRITIC_INDEX: LazyLock<std::collections::HashMap<u32, u64>> =
    LazyLock::new(|| DIACRITICS.iter().enumerate().map(|(index, &code)| (code, index as u64)).collect());

fn iterm_cell(symbol: &str) -> Option<(u64, usize, usize)> {
    let mut chars = symbol.chars();
    if chars.next() != Some('\u{2800}') {
        return None;
    }
    let digits: Vec<u64> = chars.map(|ch| DIACRITIC_INDEX.get(&u32::from(ch)).copied()).collect::<Option<_>>()?;
    let [row, column, high, middle, low] = digits[..] else { return None };
    let base = DIACRITICS.len() as u64;
    let id = (high * base + middle) * base + low;
    (id != 0 && id < ITERM_IDS).then_some((id, row as usize, column as usize))
}

fn placeholders(screen: &Buffer) -> IndexMap<u64, Placed> {
    let width = usize::from(screen.area.width).max(1);
    let mut found: IndexMap<u64, Placed> = IndexMap::new();
    for (index, cell) in screen.content.iter().enumerate() {
        let Some((id, row, column)) = iterm_cell(cell.symbol()) else { continue };
        let x = (index % width) as i64 - column as i64;
        let y = (index / width) as i64 - row as i64;
        match found.get_mut(&id) {
            None => {
                found.insert(id, Placed { origin_x: x, origin_y: y, count: 1, consistent: true, last_row: row, last_column: column, indexes: vec![index] });
            }
            Some(placed) => {
                placed.count += 1;
                placed.indexes.push(index);
                placed.last_row = placed.last_row.max(row);
                placed.last_column = placed.last_column.max(column);
                placed.consistent &= placed.origin_x == x && placed.origin_y == y;
            }
        }
    }
    found
}

fn runs(indexes: &[usize], width: usize) -> Vec<(usize, usize, usize)> {
    let mut out: Vec<(usize, usize, usize)> = Vec::new();
    for &index in indexes {
        let (x, y) = (index % width, index / width);
        match out.last_mut() {
            Some((at_x, at_y, length)) if *at_y == y && *at_x + *length == x => *length += 1,
            _ => out.push((x, y, 1)),
        }
    }
    out
}

pub(super) fn screen_at(width: u16, height: u16) -> impl Fn(i64, i64) -> Option<String> {
    move |x, y| (x >= 0 && y >= 0 && x < i64::from(width) && y < i64::from(height)).then(|| format!("\x1b[{};{}H", y + 1, x + 1))
}

pub(super) fn pane_at(pane: &TmuxPane, placed: bool, width: u16, height: u16) -> impl Fn(i64, i64) -> Option<(u64, u64)> {
    let (top, left) = (pane.top, pane.left);
    move |x, y| (placed && x >= 0 && y >= 0 && x < i64::from(width) && y < i64::from(height)).then(|| (top + y as u64 + 1, left + x as u64 + 1))
}

pub(super) fn placeholder_rows(id: u64, protocol: Protocol, columns: usize, rows: usize, room: usize) -> Vec<Vec<Span<'static>>> {
    let mark = |index: usize| char::from_u32(DIACRITICS[index]).unwrap_or('\u{305}');
    let shown = columns.min(room);
    match protocol {
        Protocol::Kitty => {
            let color = if id < SMALL_IDS { Color::Indexed(id as u8) } else { Color::Rgb((id >> 16 & 255) as u8, (id >> 8 & 255) as u8, (id & 255) as u8) };
            (0..rows)
                .map(|row| {
                    let cells: String = (0..shown).flat_map(|column| [KITTY_PLACEHOLDER, mark(row), mark(column)]).collect();
                    vec![Span::styled(cells, Style::default().fg(color))]
                })
                .collect()
        }
        Protocol::Iterm => images::iterm_placeholder(id, columns, rows)
            .map(|text| text.split('\n').map(|row| vec![Span::raw(row.chars().take(shown * 6).collect::<String>())]).collect())
            .unwrap_or_default(),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Ask {
    Idle,
    Asking,
    Again,
}

struct Instance {
    id: u64,
    protocol: Protocol,
    width: u8,
    source: Option<u64>,
    cells: Option<(usize, usize)>,
    shown: bool,
    seen: u64,
}

struct State {
    images: Images,
    instances: IndexMap<String, Instance>,
    frame: u64,
    stale: bool,
    before: Option<Buffer>,
    pane: Option<TmuxPane>,
    pane_answered_at: Option<Instant>,
    pane_asked: bool,
    ask: Ask,
    resend_due: bool,
    redraw_due: bool,
    silent_at: Option<Instant>,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| {
    Mutex::new(State {
        images: Images::new(random_in),
        instances: IndexMap::new(),
        frame: 0,
        stale: false,
        before: None,
        pane: None,
        pane_answered_at: None,
        pane_asked: false,
        ask: Ask::Idle,
        resend_due: false,
        redraw_due: false,
        silent_at: None,
    })
});

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|error| error.into_inner())
}

fn millis(at: Instant) -> f64 {
    static EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);
    at.saturating_duration_since(*EPOCH).as_secs_f64() * 1000.0
}

fn in_tmux() -> bool {
    crate::terminal_io::env("TMUX").is_some()
}

fn passes_through(pane: Option<&TmuxPane>) -> bool {
    in_tmux() && pane.is_some_and(|pane| pane.passthrough != Passthrough::Off)
}

fn color_level() -> u8 {
    static LEVEL: LazyLock<u8> = LazyLock::new(|| crate::daemon_client::claude_color_level(std::io::IsTerminal::is_terminal(&std::io::stdout())));
    *LEVEL
}

pub(super) fn protocol() -> Option<(Protocol, u8)> {
    let (kitty, iterm) = super::term_query::image_readings();
    choose(kitty, iterm, color_level(), super::hit::fullscreen(), crate::config::env_flag("CLAUDE_CODE_ALT_SCREEN_FULL_REPAINT") == Some(true))
}

fn choose(kitty: bool, iterm: bool, level: u8, fullscreen: bool, full_repaint: bool) -> Option<(Protocol, u8)> {
    if kitty {
        if level < INDEXED_LEVEL {
            return None;
        }
        return Some((Protocol::Kitty, if level >= TRUECOLOR_LEVEL { WIDE_ID_WIDTH } else { SMALL_ID_WIDTH }));
    }
    (iterm && fullscreen && !full_repaint).then_some((Protocol::Iterm, SMALL_ID_WIDTH))
}

fn is_reference(source: &Value) -> bool {
    source.get("file").is_some() || source.get("shm").is_some()
}

fn is_consumed(source: &Value) -> bool {
    source.get("shm").is_some()
}

fn reads_files() -> bool {
    crate::config::env_flag("CLAUDE_CODE_FORCE_TERMINAL_IMAGES") == Some(true)
}

fn text<'a>(source: &'a Value, key: &str) -> &'a str {
    source.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn number(source: &Value, key: &str) -> u64 {
    source.get(key).and_then(Value::as_u64).unwrap_or(0)
}

fn rgba_png(rgba: &str, width: u64, height: u64) -> Result<String, &'static str> {
    let bytes = base64::engine::general_purpose::STANDARD.decode(rgba).map_err(|_| PNG_SIZE)?;
    let fits = [width, height].iter().all(|side| (1..=PNG_MAX_SIDE).contains(side));
    if !fits || bytes.len() as u64 != width * 4 * height {
        return Err(PNG_SIZE);
    }
    let png = super::stats_png::encode_png(&bytes, width as usize, height as usize);
    Ok(base64::engine::general_purpose::STANDARD.encode(png))
}

fn sequence(protocol: Protocol, source: &Value, columns: usize, rows: usize, id: u64) -> Result<String, &'static str> {
    match protocol {
        Protocol::Iterm => {
            if is_reference(source) {
                return Err(ITERM_REFERENCE);
            }
            match source.get("png") {
                Some(_) => images::iterm_image(text(source, "png"), columns, rows),
                None => images::iterm_image(&rgba_png(text(source, "rgba"), number(source, "width"), number(source, "height"))?, columns, rows),
            }
        }
        Protocol::Kitty => {
            let pixels = if source.get("png").is_some() {
                KittyPixels::Png { base64: text(source, "png") }
            } else if !is_reference(source) {
                KittyPixels::Rgba { base64: text(source, "rgba"), width: number(source, "width"), height: number(source, "height") }
            } else {
                let shared_memory = source.get("shm").is_some();
                let name = text(source, if shared_memory { "shm" } else { "file" });
                let format = match text(source, "format") {
                    "png" => "png",
                    "rgba" => "rgba",
                    _ => "rgb",
                };
                let (width, height) = if format == "png" { (0, 0) } else { (number(source, "width"), number(source, "height")) };
                KittyPixels::Named { format, shared_memory, name, width, height }
            };
            images::kitty_transmit(id, &pixels, columns, rows)
        }
    }
}

fn fingerprint(source: &Value) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    if let Some(png) = source.as_object().filter(|fields| fields.len() == 1).and_then(|fields| fields.get("png")).and_then(Value::as_str) {
        // A thumbnail may be visited on every redraw. Hash its bytes in
        // place instead of serializing another copy of the entire payload.
        ("png", png).hash(&mut hasher);
    } else {
        serde_json::to_string(source).unwrap_or_default().hash(&mut hasher);
    }
    hasher.finish()
}

pub(super) fn image(plugin: &str, key: Option<&str>, source: &Value, columns: usize, rows: usize) -> Option<(u64, Protocol)> {
    let wanted = protocol();
    let mut state = state();
    let state = &mut *state;
    draw_image(&mut state.images, &mut state.instances, state.frame, wanted, reads_files(), plugin, key, source, columns, rows)
}

#[allow(clippy::too_many_arguments)]
fn draw_image(
    images: &mut Images,
    instances: &mut IndexMap<String, Instance>,
    frame: u64,
    wanted: Option<(Protocol, u8)>,
    files: bool,
    plugin: &str,
    key: Option<&str>,
    source: &Value,
    columns: usize,
    rows: usize,
) -> Option<(u64, Protocol)> {
    if wanted.is_none() && instances.is_empty() {
        return None;
    }
    let source_key = fingerprint(source);
    let name = match key {
        Some(key) => format!("{plugin}\u{0}key\u{0}{key}"),
        None => format!("{plugin}\u{0}source\u{0}{source_key:x}"),
    };
    if let Some(id) = instances.get(&name).filter(|held| Some((held.protocol, held.width)) != wanted).map(|held| held.id) {
        images.free(id);
        instances.shift_remove(&name);
    }
    let (protocol, width) = wanted?;
    if !instances.contains_key(&name) {
        let reuse = key.map(|key| format!("{plugin}\u{0}{key}"));
        let id = images.allocate(width, protocol, reuse.as_deref())?;
        instances.insert(name.clone(), Instance { id, protocol, width, source: None, cells: None, shown: false, seen: frame });
    }
    let held = instances.get_mut(&name)?;
    held.seen = frame;
    if is_reference(source) && !(protocol == Protocol::Kitty && files) {
        held.source = None;
        held.cells = None;
        held.shown = false;
        return None;
    }
    let same = held.source == Some(source_key);
    if same && (held.cells == Some((columns, rows)) || is_consumed(source)) {
        return held.shown.then_some((held.id, protocol));
    }
    held.shown = images.transmit(held.id, |id| sequence(protocol, source, columns, rows, id), !is_consumed(source), Some((columns, rows)));
    held.source = Some(source_key);
    held.cells = Some((columns, rows));
    held.shown.then_some((held.id, protocol))
}

fn write(text: &str) {
    if text.is_empty() || crate::terminal_io::screen_reader::plain() {
        return;
    }
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(text.as_bytes());
    let _ = stdout.flush();
}

pub(super) fn frame_begins() {
    let mut state = state();
    state.frame += 1;
    if std::mem::take(&mut state.stale) {
        state.images.retransmit_all();
    }
    state.images.tmux_passthrough = passes_through(state.pane.as_ref());
}

pub(super) fn frame_drawn() {
    let out = {
        let mut state = state();
        let state = &mut *state;
        let frame = state.frame;
        let gone: Vec<String> = state.instances.iter().filter(|(_, held)| held.seen != frame).map(|(name, _)| name.clone()).collect();
        for name in gone {
            if let Some(held) = state.instances.shift_remove(&name) {
                state.images.free(held.id);
            }
        }
        state.images.drain()
    };
    write(&out);
}

pub(super) fn frame_written(screen: &Buffer, fullscreen: bool) {
    let (out, held) = {
        let mut state = state();
        let state = &mut *state;
        if !fullscreen {
            state.images.draw_held = false;
            state.before = None;
            return;
        }
        let pane = state.pane.clone().filter(|_| in_tmux());
        let through = passes_through(pane.as_ref());
        let (width, height) = (screen.area.width, screen.area.height);
        let at = screen_at(width, height);
        let tmux_at = pane.as_ref().filter(|_| through).map(|pane| pane_at(pane, pane.is_placed && !state.pane_asked, width, height));
        let fresh = images::pane_answer_fresh(through, state.pane_answered_at.map(millis), millis(Instant::now()));
        let before = state.before.take();
        let out = state.images.place_iterm(screen, before.as_ref(), &at, tmux_at.as_ref().map(|at| at as &dyn Fn(i64, i64) -> Option<(u64, u64)>), fresh);
        if state.images.has_iterm_images() {
            state.before = Some(screen.clone());
        }
        (out, through && state.images.has_held_draw())
    };
    write(&out);
    if held {
        refresh_for_picture();
    }
}

pub(super) fn stale() {
    state().stale = true;
}

pub(super) fn note_pane(facts: Option<TmuxPane>, answered_at: Instant, has_pane: bool) {
    let mut state = state();
    match facts.filter(|_| has_pane) {
        Some(facts) => {
            let passthrough = state.pane.as_ref().map_or(facts.passthrough, |pane| pane.passthrough);
            state.pane = Some(TmuxPane { passthrough, ..facts });
            state.pane_answered_at = Some(answered_at);
        }
        None => state.pane_answered_at = None,
    }
}

pub(super) fn focus_in() {
    refresh(true, false);
}

pub(super) fn resized() {
    refresh(false, false);
}

fn refresh_for_picture() {
    let silent = state().silent_at;
    if silent.is_some_and(|at| at.elapsed() < images::PANE_ANSWER_FRESH) {
        return;
    }
    refresh(false, true);
}

fn refresh(resend: bool, for_picture: bool) {
    let (kitty, iterm) = super::term_query::image_readings();
    {
        let mut state = state();
        let passthrough = state.pane.as_ref().map_or(Passthrough::Off, |pane| pane.passthrough);
        if !in_tmux() || state.images.size() == 0 || passthrough == Passthrough::Off || !(kitty || iterm) {
            return;
        }
        state.resend_due |= resend;
        state.redraw_due |= !resend && !for_picture;
        if state.ask != Ask::Idle {
            state.ask = Ask::Again;
            return;
        }
        state.ask = Ask::Asking;
        state.pane_asked = true;
    }
    std::thread::spawn(ask_pane);
}

fn ask_pane() {
    loop {
        let answer = images::probe_pane();
        let mut state = state();
        if state.ask == Ask::Again {
            state.ask = Ask::Asking;
            continue;
        }
        state.ask = Ask::Idle;
        state.pane_asked = false;
        let resend = std::mem::take(&mut state.resend_due);
        let redraw = std::mem::take(&mut state.redraw_due);
        settle_pane(&mut state, answer, resend, redraw, Instant::now());
        return;
    }
}

fn settle_pane(state: &mut State, answer: Option<TmuxPane>, resend: bool, redraw: bool, now: Instant) {
    let known = state.pane.clone();
    let answered = answer.is_some() && known.is_some();
    let moved = match (&answer, &known) {
        (Some(answer), Some(known)) => answer.top != known.top || answer.left != known.left || answer.is_placed != known.is_placed,
        _ => false,
    };
    match (answer, known) {
        (Some(answer), Some(known)) => {
            state.pane = Some(TmuxPane { passthrough: known.passthrough, ..answer });
            state.pane_answered_at = Some(now);
            state.silent_at = None;
        }
        _ => {
            state.pane_answered_at = None;
            state.silent_at = Some(now);
            state.redraw_due |= redraw;
        }
    }
    if resend {
        state.images.resend_all();
    } else if answered && (redraw || moved) {
        state.images.redraw_inline();
    } else if answered {
        state.images.request_draw();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::layout::Rect;

    fn first(lo: u64, _hi: u64) -> u64 {
        lo
    }

    fn pane(top: u64, left: u64) -> TmuxPane {
        TmuxPane { termtype: "iTerm2 3.5.0".into(), passthrough: Passthrough::On, has_focus_events: true, is_placed: true, top, left, has_passthrough_option: true }
    }

    #[test]
    fn kitty_sends_go_before_the_frame_and_through_tmux_wrapped() {
        let mut images = Images::new(first);
        let id = images.allocate(SMALL_ID_WIDTH, Protocol::Kitty, None).unwrap();
        assert_eq!(id, 1);
        let source = serde_json::json!({ "png": "QUJD" });
        assert!(images.transmit(id, |id| sequence(Protocol::Kitty, &source, 2, 1, id), true, Some((2, 1))));
        assert_eq!(images.drain(), "\x1b_Ga=T,U=1,q=2,f=100,i=1,c=2,r=1;QUJD\x1b\\");
        assert_eq!(images.drain(), "");
        images.tmux_passthrough = true;
        images.retransmit_all();
        assert_eq!(images.drain(), "\x1bPtmux;\x1b\x1b_Ga=T,U=1,q=2,f=100,i=1,c=2,r=1;QUJD\x1b\x1b\\\x1b\\");
        images.free(id);
        assert_eq!(images.drain(), "\x1bPtmux;\x1b\x1b_Ga=d,d=I,i=1,q=2\x1b\x1b\\\x1b\\");
        assert_eq!(images.allocate(SMALL_ID_WIDTH, Protocol::Kitty, None), Some(1));
        assert_eq!(images.allocate(WIDE_ID_WIDTH, Protocol::Kitty, None), Some(SMALL_IDS + 1));
    }

    #[test]
    fn placeholder_cells_carry_the_id() {
        let small = placeholder_rows(5, Protocol::Kitty, 2, 2, 80);
        assert_eq!(small[1][0].content, "\u{10EEEE}\u{30D}\u{305}\u{10EEEE}\u{30D}\u{30D}");
        assert_eq!(small[0][0].style.fg, Some(Color::Indexed(5)));
        let wide = placeholder_rows(300, Protocol::Kitty, 1, 1, 80);
        assert_eq!(wide[0][0].style.fg, Some(Color::Rgb(0, 1, 44)));
        let iterm = placeholder_rows(300, Protocol::Iterm, 2, 1, 80);
        assert_eq!(iterm[0][0].content, images::iterm_placeholder(300, 2, 1).unwrap());
        assert_eq!(iterm_cell("\u{2800}\u{305}\u{30D}\u{305}\u{30D}\u{30E}"), Some((299, 0, 1)));
    }

    fn screen_with(id: u64, x: u16, y: u16) -> Buffer {
        let mut screen = Buffer::empty(Rect::new(0, 0, 10, 4));
        for (row, line) in placeholder_rows(id, Protocol::Iterm, 2, 1, 80).into_iter().enumerate() {
            screen.set_line(x, y + row as u16, &ratatui::text::Line::from(line), 10);
        }
        screen
    }

    #[test]
    fn iterm_pictures_draw_at_their_cells_and_through_tmux_at_the_panes_offset() {
        let mut images = Images::new(first);
        let id = images.allocate(SMALL_ID_WIDTH, Protocol::Iterm, Some("demo\u{0}logo")).unwrap();
        assert_eq!(id, SMALL_IDS);
        let source = serde_json::json!({ "png": "QUJD" });
        assert!(images.transmit(id, |id| sequence(Protocol::Iterm, &source, 2, 1, id), true, Some((2, 1))));
        assert_eq!(images.drain(), "", "an iTerm2 picture is not sent before the frame");
        let screen = screen_with(id, 3, 1);
        let at = screen_at(10, 4);
        let picture = images::iterm_image("QUJD", 2, 1).unwrap();
        assert_eq!(images.place_iterm(&screen, None, &at, None, true), format!("\x1b7\x1b[2;4H{picture}\x1b8"));
        assert_eq!(images.place_iterm(&screen, Some(&screen), &at, None, true), "", "a drawn picture whose cells stand is left");
        let pane = pane(2, 5);
        let tmux_at = pane_at(&pane, true, 10, 4);
        images.redraw_inline();
        assert_eq!(images.place_iterm(&screen, None, &at, Some(&tmux_at), true), "", "cells written this frame wait for the next");
        assert_eq!(
            images.place_iterm(&screen, Some(&screen), &at, Some(&tmux_at), true),
            format!("\x1b7{}\x1b8", images::iterm_through_tmux(&picture, 4, 9).unwrap())
        );
        images.redraw_inline();
        assert_eq!(images.place_iterm(&screen, Some(&screen), &at, Some(&tmux_at), false), "");
        assert!(images.has_held_draw());
        let cut = screen_with(id, 9, 1);
        assert_eq!(images.place_iterm(&cut, None, &at, None, true), "\x1b7\x1b[2;10H\x1b[1X\x1b8");
    }

    #[test]
    fn an_image_draws_with_the_terminals_protocol_or_falls_back_to_its_alt() {
        assert_eq!(choose(true, false, 3, false, false), Some((Protocol::Kitty, WIDE_ID_WIDTH)));
        assert_eq!(choose(true, false, 2, false, false), Some((Protocol::Kitty, SMALL_ID_WIDTH)));
        assert_eq!(choose(true, false, 1, true, false), None);
        assert_eq!(choose(false, true, 3, true, false), Some((Protocol::Iterm, SMALL_ID_WIDTH)));
        assert_eq!(choose(false, true, 3, false, false), None);
        assert_eq!(choose(false, true, 3, true, true), None);
        assert_eq!(choose(false, false, 3, true, false), None);
        let mut images = Images::new(first);
        let mut instances = IndexMap::new();
        let source = serde_json::json!({ "png": "QUJD" });
        let wanted = Some((Protocol::Kitty, SMALL_ID_WIDTH));
        assert_eq!(draw_image(&mut images, &mut instances, 1, wanted, false, "demo", None, &source, 2, 1), Some((1, Protocol::Kitty)));
        assert!(!images.drain().is_empty());
        assert_eq!(draw_image(&mut images, &mut instances, 2, wanted, false, "demo", None, &source, 2, 1), Some((1, Protocol::Kitty)));
        assert_eq!(images.drain(), "", "an unchanged Image is not sent again");
        assert_eq!(draw_image(&mut images, &mut instances, 3, None, false, "demo", None, &source, 2, 1), None);
        assert_eq!(images.drain(), "\x1b_Ga=d,d=I,i=1,q=2\x1b\\", "a terminal without pictures frees the id");
        let file = serde_json::json!({ "file": "/tmp/a.png", "format": "png" });
        assert_eq!(draw_image(&mut images, &mut instances, 4, wanted, false, "demo", None, &file, 2, 1), None, "a file needs a terminal that reads files");
        let bad = serde_json::json!({ "png": "not base64!" });
        assert_eq!(draw_image(&mut images, &mut instances, 5, wanted, false, "demo", Some("bad"), &bad, 2, 1), None);
        let rgba = serde_json::json!({ "rgba": "AAAAAA==", "width": 1, "height": 1 });
        let iterm = Some((Protocol::Iterm, SMALL_ID_WIDTH));
        assert!(draw_image(&mut images, &mut instances, 6, iterm, false, "demo", Some("px"), &rgba, 1, 1).is_some());
    }

    #[test]
    fn a_pane_answer_resends_or_redraws() {
        let mut state = State {
            images: Images::new(first),
            instances: IndexMap::new(),
            frame: 0,
            stale: false,
            before: None,
            pane: Some(pane(0, 0)),
            pane_answered_at: None,
            pane_asked: true,
            ask: Ask::Idle,
            resend_due: false,
            redraw_due: false,
            silent_at: None,
        };
        let id = state.images.allocate(SMALL_ID_WIDTH, Protocol::Kitty, None).unwrap();
        let source = serde_json::json!({ "png": "QUJD" });
        state.images.transmit(id, |id| sequence(Protocol::Kitty, &source, 1, 1, id), true, Some((1, 1)));
        state.images.drain();
        let now = Instant::now();
        let mut moved = pane(3, 4);
        moved.passthrough = Passthrough::All;
        settle_pane(&mut state, Some(moved), true, false, now);
        assert_eq!(state.pane.as_ref().map(|pane| (pane.top, pane.passthrough)), Some((3, Passthrough::On)), "the start-up passthrough stays");
        assert_eq!(state.pane_answered_at, Some(now));
        assert_eq!(state.images.drain(), "\x1b_Ga=T,U=1,q=2,f=100,i=1,c=1,r=1;QUJD\x1b\\");
        settle_pane(&mut state, None, false, true, now);
        assert_eq!((state.pane_answered_at, state.silent_at, state.redraw_due), (None, Some(now), true));
    }
}
