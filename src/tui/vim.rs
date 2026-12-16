use std::collections::HashSet;
use std::ops::Range;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use regex::Regex;
use serde_json::Value;

use super::InputState;
use crate::unicode_norm::nfc;

const TAB_WIDTH: usize = 8;
const MAX_COUNT: u32 = 10_000;
const REMAP_TIMEOUT: Duration = Duration::from_millis(1000);
const UNDO_DEBOUNCE: Duration = Duration::from_millis(1000);
const UNDO_LIMIT: usize = 50;
const BACKSPACE: char = '\u{8}';
const END_OF_LINE_COLUMN: usize = usize::MAX;
const NEWLINE: &[char] = &['\n'];
const SPACE: &[char] = &[' '];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum VimMode {
    Insert,
    Normal,
    Visual,
    VisualLine,
}

impl VimMode {
    pub(super) fn indicator(self) -> Option<&'static str> {
        match self {
            VimMode::Insert => Some("-- INSERT --"),
            VimMode::Normal => None,
            VimMode::Visual => Some("-- VISUAL --"),
            VimMode::VisualLine => Some("-- VISUAL LINE --"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum VimOutcome {
    Handled,
    Editor,
    Ignored,
    HistoryUp,
    HistoryDown,
    ToggleHelp,
    HistorySearch,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Op {
    Delete,
    Change,
    Yank,
}

impl Op {
    fn from_key(key: char) -> Option<Op> {
        match key {
            'd' => Some(Op::Delete),
            'c' => Some(Op::Change),
            'y' => Some(Op::Yank),
            _ => None,
        }
    }

    fn key(self) -> char {
        match self {
            Op::Delete => 'd',
            Op::Change => 'c',
            Op::Yank => 'y',
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Motion {
    H,
    L,
    Space,
    Back,
    J,
    K,
    ScreenDown,
    ScreenUp,
    Word,
    WordBack,
    WordEnd,
    BigWord,
    BigWordBack,
    BigWordEnd,
    Zero,
    Caret,
    Dollar,
    Percent,
}

impl Motion {
    fn from_key(key: char, count_typed: bool) -> Option<Motion> {
        Some(match key {
            'h' => Motion::H,
            'l' => Motion::L,
            ' ' => Motion::Space,
            BACKSPACE => Motion::Back,
            'j' => Motion::J,
            'k' => Motion::K,
            'w' => Motion::Word,
            'b' => Motion::WordBack,
            'e' => Motion::WordEnd,
            'W' => Motion::BigWord,
            'B' => Motion::BigWordBack,
            'E' => Motion::BigWordEnd,
            '0' => Motion::Zero,
            '^' => Motion::Caret,
            '$' => Motion::Dollar,
            '%' if !count_typed => Motion::Percent,
            _ => return None,
        })
    }

    fn noop_in_place(self) -> bool {
        matches!(self, Motion::H | Motion::L | Motion::Space | Motion::Back | Motion::Percent)
    }

    fn inclusive(self) -> bool {
        matches!(self, Motion::WordEnd | Motion::BigWordEnd | Motion::Dollar | Motion::Percent)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OpMotion {
    Line,
    Last,
    First,
    Motion(Motion),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CaseOp {
    Toggle,
    Lower,
    Upper,
}

#[derive(Clone, PartialEq, Eq)]
enum Cmd {
    Idle,
    Count(u32),
    Operator { op: Op, count: u32, typed: bool },
    OperatorCount { op: Op, count: u32, motion_count: u32 },
    OperatorFind { op: Op, count: u32, find: char },
    OperatorTextObj { op: Op, count: u32, inner: bool },
    Find { find: char, count: u32 },
    G { count: u32 },
    OperatorG { op: Op, count: u32 },
    Replace { count: u32 },
    Indent { dir: char, count: u32 },
    TextObject { inner: bool },
}

#[derive(Clone, PartialEq, Eq)]
struct Wanted {
    column: usize,
    offset: usize,
    text: String,
}

enum WantedUpdate {
    Keep,
    Clear,
    Set(Wanted),
}

enum State {
    Insert { inserted: String },
    Normal { cmd: Cmd, wanted: Option<Wanted> },
    Visual { line: bool, anchor: usize, cmd: Cmd, wanted: Option<Wanted> },
}

#[derive(Clone)]
enum Change {
    Insert { text: String },
    InsertCommand { key: char, inserted: Option<String> },
    X { count: u32 },
    Substitute { count: u32, inserted: Option<String> },
    Replace { ch: char, count: u32 },
    ToggleCase { count: u32 },
    Indent { dir: char, count: u32 },
    Join { count: u32 },
    OpenLine { below: bool, inserted: Option<String> },
    Operator { op: Op, motion: OpMotion, count: u32, inserted: Option<String> },
    OperatorFind { op: Op, find: char, ch: char, count: u32, inserted: Option<String> },
    OperatorTextObj { op: Op, inner: bool, obj: char, count: u32, inserted: Option<String> },
    VisualOp { op: Op, span: usize, linewise: bool },
    VisualReplace { ch: char, span: usize, linewise: bool },
    VisualCase { case: CaseOp, span: usize, linewise: bool },
    VisualPaste { content: String, span: usize, linewise: bool },
    VisualIndent { dir: char, count: u32, lines: usize },
    VisualChange { span: usize, linewise: bool, text: String },
    Paste { after: bool, count: u32 },
}

impl Change {
    fn enters_insert(&self) -> bool {
        match self {
            Change::InsertCommand { .. } | Change::OpenLine { .. } | Change::Substitute { .. } => true,
            Change::Operator { op, .. }
            | Change::OperatorFind { op, .. }
            | Change::OperatorTextObj { op, .. }
            | Change::VisualOp { op, .. } => *op == Op::Change,
            _ => false,
        }
    }

    fn inserted(&self) -> Option<&String> {
        match self {
            Change::InsertCommand { inserted, .. }
            | Change::Substitute { inserted, .. }
            | Change::OpenLine { inserted, .. }
            | Change::Operator { inserted, .. }
            | Change::OperatorFind { inserted, .. }
            | Change::OperatorTextObj { inserted, .. } => inserted.as_ref(),
            _ => None,
        }
    }

    fn with_inserted(mut self, text: String) -> Change {
        if let Change::InsertCommand { inserted, .. }
        | Change::Substitute { inserted, .. }
        | Change::OpenLine { inserted, .. }
        | Change::Operator { inserted, .. }
        | Change::OperatorFind { inserted, .. }
        | Change::OperatorTextObj { inserted, .. } = &mut self
        {
            *inserted = Some(text);
        }
        self
    }

    fn override_count(&mut self, new: u32) {
        match self {
            Change::X { count }
            | Change::Substitute { count, .. }
            | Change::Paste { count, .. }
            | Change::OperatorTextObj { count, .. } => *count = new,
            Change::Operator { motion, count, .. }
                if !matches!(
                    motion,
                    OpMotion::Motion(
                        Motion::H | Motion::L | Motion::Space | Motion::Back | Motion::ScreenDown | Motion::ScreenUp
                            | Motion::Percent
                    )
                ) =>
            {
                *count = new
            }
            _ => {}
        }
    }
}

struct PendingRemap {
    grapheme: String,
    at: Instant,
    offset_after: usize,
}

#[derive(Default)]
struct UndoBuffer {
    entries: Vec<InputState>,
    live: usize,
    last_push: Option<Instant>,
    pending: Option<(InputState, Instant)>,
    deleting: Option<String>,
}

impl UndoBuffer {
    fn settle(&mut self, now: Instant) {
        if let Some((snapshot, due)) = self.pending.take() {
            if due <= now {
                self.commit(snapshot, due);
            } else {
                self.pending = Some((snapshot, due));
            }
        }
    }

    fn push(&mut self, snapshot: InputState, now: Instant, immediate: bool) {
        self.settle(now);
        self.pending = None;
        if !immediate && self.last_push.is_some_and(|at| now.saturating_duration_since(at) < UNDO_DEBOUNCE) {
            self.pending = Some((snapshot, now + UNDO_DEBOUNCE));
            return;
        }
        self.commit(snapshot, now);
    }

    fn commit(&mut self, snapshot: InputState, at: Instant) {
        self.last_push = Some(at);
        if self.live > 0 && self.entries[self.live - 1].text == snapshot.text {
            return;
        }
        self.entries.truncate(self.live);
        self.entries.push(snapshot);
        if self.entries.len() > UNDO_LIMIT {
            self.entries.remove(0);
        }
        self.live = self.entries.len();
    }

    fn undo(&mut self, now: Instant) -> Option<InputState> {
        self.settle(now);
        self.pending = None;
        if self.live == 0 {
            return None;
        }
        self.live -= 1;
        Some(self.entries[self.live].clone())
    }
}

const GRAPHEME_START: u8 = 0x80;
const CELLS: u8 = 0x7f;

pub(super) struct Text {
    chars: Vec<char>,
    meta: Vec<u8>,
    wrap: Option<usize>,
}

impl std::ops::Deref for Text {
    type Target = [char];

    fn deref(&self) -> &[char] {
        &self.chars
    }
}

impl Text {
    fn new(text: &str, wrap: Option<usize>) -> Self {
        let mut t = Text { chars: Vec::new(), meta: Vec::new(), wrap };
        t.load(text);
        t
    }

    fn load(&mut self, text: &str) {
        self.chars.clear();
        self.chars.extend(text.chars());
        self.meta.clear();
        self.meta.reserve(self.chars.len());
        for grapheme in bun_width::graphemes::graphemes(text) {
            let cells = bun_width::width(grapheme);
            self.meta.push(GRAPHEME_START | cells.min(CELLS as usize) as u8);
            self.meta.extend(std::iter::repeat_n(0, grapheme.chars().count() - 1));
        }
    }

    fn is_start(&self, at: usize) -> bool {
        self.meta.get(at).is_none_or(|meta| meta & GRAPHEME_START != 0)
    }

    fn next(&self, at: usize) -> usize {
        if at >= self.chars.len() {
            return self.chars.len();
        }
        let mut next = at + 1;
        while !self.is_start(next) {
            next += 1;
        }
        next
    }

    fn prev(&self, at: usize) -> usize {
        let mut prev = at.min(self.chars.len());
        if prev == 0 {
            return 0;
        }
        prev -= 1;
        while prev > 0 && !self.is_start(prev) {
            prev -= 1;
        }
        prev
    }

    fn snap_down(&self, at: usize) -> usize {
        let mut at = at.min(self.chars.len());
        while at > 0 && !self.is_start(at) {
            at -= 1;
        }
        at
    }

    fn grapheme(&self, at: usize) -> &[char] {
        &self.chars[at.min(self.chars.len())..self.next(at)]
    }

    fn cells(&self, at: usize) -> usize {
        match self.meta.get(at) {
            Some(meta) if meta & GRAPHEME_START != 0 => (meta & CELLS) as usize,
            _ => 0,
        }
    }

    pub(super) fn clusters(&self, range: Range<usize>) -> impl Iterator<Item = (usize, &[char], usize)> {
        range.filter(|&at| self.is_start(at)).map(|at| (at, self.grapheme(at), self.cells(at)))
    }

    pub(super) fn range_width(&self, range: Range<usize>) -> usize {
        range.map(|at| self.cells(at)).sum()
    }

    fn graphemes_between(&self, from: usize, to: usize) -> usize {
        (from..to).filter(|&at| self.is_start(at)).count()
    }
}

struct Ctx<'a> {
    input: &'a mut InputState,
    text: Text,
    key_cursor: usize,
    cursor: usize,
    wanted: Option<Wanted>,
    now: Instant,
    before: Option<InputState>,
    touched: bool,
    recording: bool,
    replay_insert: Option<String>,
}

impl<'a> Ctx<'a> {
    fn new(input: &'a mut InputState, now: Instant, wrap: Option<usize>, on_grapheme: bool) -> Self {
        let text = Text::new(&input.text, wrap);
        input.cursor = input.cursor.min(text.len());
        if on_grapheme {
            input.cursor = text.snap_down(input.cursor);
        }
        let cursor = input.cursor;
        Ctx {
            input,
            text,
            key_cursor: cursor,
            cursor,
            wanted: None,
            now,
            before: None,
            touched: false,
            recording: true,
            replay_insert: None,
        }
    }

    fn splice(&mut self, start: usize, end: usize, with: &[char]) {
        self.touched = true;
        let old = &self.text[start..end];
        let prefix = old.iter().zip(with).take_while(|(a, b)| a == b).count();
        if prefix == old.len() && prefix == with.len() {
            return;
        }
        let suffix = old[prefix..]
            .iter()
            .rev()
            .zip(with[prefix..].iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
        let (start, end, with) = (start + prefix, end - suffix, &with[prefix..with.len() - suffix]);
        if self.before.is_none() {
            let mut before = self.input.clone();
            before.cursor = self.key_cursor;
            before.paste_hint_at = None;
            self.before = Some(before);
        }
        let with: String = with.iter().collect();
        self.input.replace(start, end, &with);
        self.text.load(&self.input.text);
    }

    fn set_offset(&mut self, offset: usize) {
        self.input.cursor = offset.min(self.text.len());
        self.touched = true;
    }

    fn rebase(&mut self, wanted: Option<Wanted>) {
        self.cursor = self.input.cursor;
        self.wanted = wanted;
        self.touched = false;
    }
}

struct Step {
    next: Option<Cmd>,
    executed: bool,
    wanted: WantedUpdate,
}

impl Step {
    fn none() -> Step {
        Step { next: None, executed: false, wanted: WantedUpdate::Keep }
    }

    fn next(cmd: Cmd) -> Step {
        Step { next: Some(cmd), ..Step::none() }
    }

    fn done() -> Step {
        Step { executed: true, ..Step::none() }
    }

    fn wanted(mut self, wanted: WantedUpdate) -> Step {
        self.wanted = wanted;
        self
    }
}

enum VisualStep {
    Next(Cmd, WantedUpdate),
    Operator(Op, bool),
    Replace(char),
    Case(CaseOp),
    Paste,
    Join,
    Indent(char, u32),
    Toggle(bool),
    Swap,
    Select(usize, usize),
}

fn resolve(update: WantedUpdate, touched: bool, old: Option<Wanted>) -> Option<Wanted> {
    match update {
        WantedUpdate::Set(wanted) => Some(wanted),
        WantedUpdate::Clear => None,
        WantedUpdate::Keep if touched => None,
        WantedUpdate::Keep => old,
    }
}

pub(super) struct Vim {
    state: State,
    register: String,
    register_linewise: bool,
    last_find: Option<(char, char)>,
    last_change: Option<Change>,
    change_opened_insert: bool,
    insert_start_text: Option<String>,
    pending_remap: Option<PendingRemap>,
    remaps: HashSet<String>,
    undo: UndoBuffer,
    wrap: Option<usize>,
}

impl Vim {
    pub(super) fn new() -> Self {
        Vim {
            state: State::Insert { inserted: String::new() },
            register: String::new(),
            register_linewise: false,
            last_find: None,
            last_change: None,
            change_opened_insert: false,
            insert_start_text: None,
            pending_remap: None,
            remaps: HashSet::new(),
            undo: UndoBuffer::default(),
            wrap: None,
        }
    }

    pub(super) fn set_wrap_width(&mut self, width: Option<usize>) {
        self.wrap = width.map(|width| width.max(1));
    }

    pub(super) fn mode(&self) -> VimMode {
        match self.state {
            State::Insert { .. } => VimMode::Insert,
            State::Normal { .. } => VimMode::Normal,
            State::Visual { line: false, .. } => VimMode::Visual,
            State::Visual { line: true, .. } => VimMode::VisualLine,
        }
    }

    pub(super) fn command_pending(&self) -> bool {
        match &self.state {
            State::Insert { .. } => false,
            State::Normal { cmd, .. } | State::Visual { cmd, .. } => *cmd != Cmd::Idle,
        }
    }

    pub(super) fn set_insert_remaps(&mut self, remaps: Option<&Value>) {
        self.remaps.clear();
        self.pending_remap = None;
        let Some(remaps) = remaps.and_then(Value::as_object) else { return };
        for (keys, target) in remaps {
            let keys = nfc(keys);
            if target.as_str().is_some_and(|target| target.to_lowercase() == "<esc>")
                && REMAP_KEYS.is_match(&keys)
                && Text::new(&keys, None).graphemes_between(0, keys.chars().count()) == 2
            {
                self.remaps.insert(keys);
            }
        }
    }

    pub(super) fn set_mode(&mut self, mode: VimMode, input: &InputState) {
        self.pending_remap = None;
        self.change_opened_insert = false;
        self.state = match mode {
            VimMode::Insert => State::Insert { inserted: String::new() },
            VimMode::Normal => State::Normal { cmd: Cmd::Idle, wanted: None },
            VimMode::Visual | VimMode::VisualLine => State::Visual {
                line: mode == VimMode::VisualLine,
                anchor: input.cursor,
                cmd: Cmd::Idle,
                wanted: None,
            },
        };
    }

    pub(super) fn forget_column(&mut self) {
        if let State::Normal { wanted, .. } | State::Visual { wanted, .. } = &mut self.state {
            *wanted = None;
        }
    }

    pub(super) fn selection(&self, input: &InputState) -> Option<Range<usize>> {
        let State::Visual { line, anchor, .. } = &self.state else { return None };
        let text = Text::new(&input.text, None);
        let anchor = (*anchor).min(text.len());
        let cursor = input.cursor.min(text.len());
        let (low, high) = (anchor.min(cursor), anchor.max(cursor));
        Some(if *line {
            line_start(&text, low)..line_end(&text, high)
        } else {
            low..text.next(high)
        })
    }

    pub(super) fn handle_key(&mut self, key: KeyEvent, input: &mut InputState, now: Instant) -> VimOutcome {
        let immediate = !matches!(self.state, State::Insert { .. });
        let mut cx = Ctx::new(input, now, self.wrap, immediate);
        let outcome = match self.state {
            State::Insert { .. } => self.insert_key(&mut cx, key),
            State::Normal { .. } => self.normal_key(&mut cx, key),
            State::Visual { .. } => self.visual_key(&mut cx, key),
        };
        if let Some(before) = cx.before.take() {
            self.undo.deleting = None;
            self.undo.push(before, now, immediate);
        }
        outcome
    }

    pub(super) fn paste(&mut self, text: &str, input: &mut InputState, now: Instant) -> VimOutcome {
        let text = if text.contains('\r') {
            std::borrow::Cow::Owned(text.replace("\r\n", "\n").replace('\r', "\n"))
        } else {
            std::borrow::Cow::Borrowed(text)
        };
        let text = text.as_ref();
        let immediate = !matches!(self.state, State::Insert { .. });
        let mut cx = Ctx::new(input, now, self.wrap, immediate);
        let outcome = match self.state {
            State::Insert { .. } => self.insert_paste(&mut cx, text),
            State::Normal { .. } => {
                self.normal_paste(&mut cx, text);
                VimOutcome::Handled
            }
            State::Visual { .. } => VimOutcome::Handled,
        };
        if let Some(before) = cx.before.take() {
            self.undo.deleting = None;
            self.undo.push(before, now, immediate);
        }
        outcome
    }

    pub(super) fn record_insert(&mut self, text: &str, replaces: &str) {
        if let State::Insert { inserted } = &mut self.state {
            if !replaces.is_empty() && inserted.ends_with(replaces) {
                inserted.truncate(inserted.len() - replaces.len());
            }
            inserted.push_str(text);
        }
    }

    pub(super) fn observe_edit(&mut self, before: InputState, after: &InputState, now: Instant) {
        self.record_edit(before, after, now, false);
    }

    pub(super) fn observe_key_edit(&mut self, before: InputState, after: &InputState, now: Instant) {
        self.record_edit(before, after, now, true);
    }

    fn record_edit(&mut self, mut before: InputState, after: &InputState, now: Instant, keystroke: bool) {
        if before.text == after.text {
            return;
        }
        before.paste_hint_at = None;
        let removed = if keystroke {
            before.text.encode_utf16().count() as isize - after.text.encode_utf16().count() as isize
        } else {
            0
        };
        let continues = removed > 0 && self.undo.deleting.as_deref() == Some(before.text.as_str());
        let starts_delete = removed > 1 && !continues;
        self.undo.deleting = (starts_delete || continues).then(|| after.text.clone());
        let immediate = starts_delete || !matches!(self.state, State::Insert { .. });
        self.undo.push(before, now, immediate);
    }

    pub(super) fn undo(&mut self, input: &mut InputState, now: Instant) -> bool {
        match self.undo.undo(now) {
            Some(snapshot) => {
                *input = snapshot;
                true
            }
            None => false,
        }
    }

    pub(super) fn clear_undo(&mut self) {
        self.undo = UndoBuffer::default();
    }

    pub(super) fn after_history(&mut self, input: &mut InputState, newer: bool) {
        if !matches!(self.state, State::Normal { .. }) {
            return;
        }
        let text = Text::new(&input.text, None);
        input.cursor = if newer { 0 } else { gee(&text, text.len()) };
    }

    fn insert_key(&mut self, cx: &mut Ctx, key: KeyEvent) -> VimOutcome {
        let pending = self.pending_remap.take();
        let (ctrl, meta, _) = modifiers(key);
        if ctrl || meta {
            return VimOutcome::Editor;
        }
        match key.code {
            KeyCode::Esc => {
                self.exit_to_normal(cx, None, false);
                VimOutcome::Handled
            }
            KeyCode::Backspace | KeyCode::Delete => {
                if let State::Insert { inserted } = &mut self.state {
                    drop_last_grapheme(inserted);
                }
                VimOutcome::Editor
            }
            KeyCode::Char(c) => self.insert_text(cx, pending, c.encode_utf8(&mut [0; 4])),
            _ => VimOutcome::Editor,
        }
    }

    fn insert_paste(&mut self, cx: &mut Ctx, text: &str) -> VimOutcome {
        let pending = self.pending_remap.take();
        if text.is_empty() {
            return VimOutcome::Editor;
        }
        self.insert_text(cx, pending, text)
    }

    fn insert_text(&mut self, cx: &mut Ctx, pending: Option<PendingRemap>, key: &str) -> VimOutcome {
        let key = nfc(key);
        let count = key.chars().count();
        if count <= 2 && self.complete_remap(cx, pending, &key) {
            return VimOutcome::Handled;
        }
        if count > 1 && self.remaps.contains(&key) {
            self.exit_to_normal(cx, None, true);
            return VimOutcome::Handled;
        }
        let keys = Text::new(&key, None);
        let last: String = keys[keys.prev(keys.len())..].iter().collect();
        self.arm_remap(last, cx.input.cursor + count, cx.now);
        if let State::Insert { inserted } = &mut self.state {
            inserted.push_str(&key);
        }
        VimOutcome::Editor
    }

    fn complete_remap(&mut self, cx: &mut Ctx, pending: Option<PendingRemap>, key: &str) -> bool {
        let Some(pending) = pending else { return false };
        let keys = Text::new(key, None);
        let pair: String = pending.grapheme.chars().chain(keys[..keys.next(0)].iter().copied()).collect();
        let at = cx.input.cursor;
        let length = pending.grapheme.chars().count();
        if cx.now.saturating_duration_since(pending.at) > REMAP_TIMEOUT
            || at != pending.offset_after
            || at < length
            || !cx.text[at - length..at].iter().copied().eq(pending.grapheme.chars())
            || !self.remaps.contains(&pair)
        {
            return false;
        }
        if let State::Insert { inserted } = &mut self.state {
            if inserted.ends_with(&pending.grapheme) {
                inserted.truncate(inserted.len() - pending.grapheme.len());
            }
        }
        cx.splice(at - length, at, &[]);
        self.exit_to_normal(cx, Some(at - length), true);
        true
    }

    fn arm_remap(&mut self, grapheme: String, offset_after: usize, now: Instant) {
        if !grapheme.is_empty() && self.remaps.iter().any(|keys| keys.starts_with(&grapheme)) {
            self.pending_remap = Some(PendingRemap { grapheme, at: now, offset_after });
        }
    }

    fn normal_key(&mut self, cx: &mut Ctx, key: KeyEvent) -> VimOutcome {
        let State::Normal { cmd, wanted } = &self.state else { return VimOutcome::Editor };
        let (cmd, wanted) = (cmd.clone(), wanted.clone());
        let (ctrl, meta, shift) = modifiers(key);
        if ctrl || meta {
            return VimOutcome::Editor;
        }
        let idle = cmd == Cmd::Idle;
        let cursor = cx.input.cursor;
        match key.code {
            KeyCode::Esc => {
                self.state = State::Normal { cmd: Cmd::Idle, wanted };
                return VimOutcome::Handled;
            }
            KeyCode::Enter => return VimOutcome::Editor,
            KeyCode::Up | KeyCode::Down if idle && !shift => return VimOutcome::Editor,
            KeyCode::Left if idle && !shift && cx.text.is_empty() => return VimOutcome::Editor,
            KeyCode::Char('?') if idle => return VimOutcome::ToggleHelp,
            KeyCode::Char('/') if idle => return VimOutcome::HistorySearch,
            KeyCode::Char('k') if idle && cx.text.iter().position(|c| *c == '\n').is_none_or(|i| cursor <= i) => {
                return VimOutcome::HistoryUp;
            }
            KeyCode::Char('j') if idle && cx.text.iter().rposition(|c| *c == '\n').is_none_or(|i| cursor > i) => {
                return VimOutcome::HistoryDown;
            }
            _ => {}
        }
        let awaiting_motion =
            matches!(cmd, Cmd::Idle | Cmd::Count(_) | Cmd::Operator { .. } | Cmd::OperatorCount { .. });
        let ch = match key.code {
            KeyCode::Left => 'h',
            KeyCode::Right => 'l',
            KeyCode::Up => 'k',
            KeyCode::Down => 'j',
            KeyCode::Backspace if awaiting_motion => BACKSPACE,
            KeyCode::Delete if awaiting_motion && !matches!(cmd, Cmd::Count(_)) => 'x',
            KeyCode::Char(c) => c,
            _ => return VimOutcome::Ignored,
        };
        self.normal_char(cx, cmd, wanted, ch);
        VimOutcome::Handled
    }

    fn normal_char(&mut self, cx: &mut Ctx, cmd: Cmd, wanted: Option<Wanted>, ch: char) {
        if matches!(ch, 'v' | 'V') && matches!(cmd, Cmd::Idle | Cmd::Count(_)) {
            self.state = State::Visual { line: ch == 'V', anchor: cx.input.cursor, cmd: Cmd::Idle, wanted };
            return;
        }
        cx.rebase(wanted.clone());
        let step = self.normal_command(cx, cmd, ch);
        if matches!(self.state, State::Normal { .. })
            && (step.next.is_some() || step.executed || !matches!(step.wanted, WantedUpdate::Keep))
        {
            let wanted = resolve(step.wanted, cx.touched, wanted);
            self.state = State::Normal { cmd: step.next.unwrap_or(Cmd::Idle), wanted };
        }
    }

    fn normal_paste(&mut self, cx: &mut Ctx, text: &str) {
        let chars: Vec<char> = text.chars().collect();
        for (index, &ch) in chars.iter().enumerate() {
            match &self.state {
                State::Insert { .. } => {
                    let rest: String = chars[index..].iter().collect();
                    let at = cx.input.cursor;
                    if self.remaps.contains(&nfc(&rest)) {
                        self.exit_to_normal(cx, Some(at), true);
                        return;
                    }
                    cx.splice(at, at, &chars[index..]);
                    cx.set_offset(at + chars.len() - index);
                    if normalize_input(&mut *cx.input) {
                        cx.text.load(&cx.input.text);
                    }
                    if let State::Insert { inserted } = &mut self.state {
                        inserted.push_str(&rest);
                    }
                    let cursor = cx.input.cursor;
                    let last: String = cx.text[cx.text.prev(cursor)..cursor].iter().collect();
                    if rest.ends_with(&last) {
                        self.arm_remap(last, cursor, cx.now);
                    }
                    return;
                }
                State::Normal { cmd, wanted } => {
                    let (cmd, wanted) = (cmd.clone(), wanted.clone());
                    self.normal_char(cx, cmd, wanted, ch);
                }
                State::Visual { .. } => return,
            }
        }
    }

    fn normal_command(&mut self, cx: &mut Ctx, cmd: Cmd, key: char) -> Step {
        match cmd {
            Cmd::Idle => match key {
                '1'..='9' => Step::next(Cmd::Count(digit(key))),
                '0' => {
                    cx.set_offset(line_start(&cx.text, cx.cursor));
                    Step::done()
                }
                _ => self.normal_key_command(cx, key, 1, false).unwrap_or_else(Step::none),
            },
            Cmd::Count(count) => {
                if key.is_ascii_digit() {
                    return Step::next(Cmd::Count(accumulate(count, key)));
                }
                self.normal_key_command(cx, key, count, true).unwrap_or_else(|| Step::next(Cmd::Idle))
            }
            Cmd::Operator { op, count, typed } => {
                if key == op.key() {
                    self.op_lines(cx, op, count);
                    return Step::done();
                }
                if matches!(key, '1'..='9') {
                    return Step::next(Cmd::OperatorCount { op, count, motion_count: digit(key) });
                }
                self.operator_target(cx, op, count, typed, key).unwrap_or_else(|| Step::next(Cmd::Idle))
            }
            Cmd::OperatorCount { op, count, motion_count } => {
                if key.is_ascii_digit() {
                    return Step::next(Cmd::OperatorCount { op, count, motion_count: accumulate(motion_count, key) });
                }
                let count = count.saturating_mul(motion_count);
                if key == op.key() {
                    self.op_lines(cx, op, count);
                    return Step::done();
                }
                self.operator_target(cx, op, count, true, key).unwrap_or_else(|| Step::next(Cmd::Idle))
            }
            Cmd::OperatorFind { op, count, find } => {
                self.last_find = Some((find, key));
                self.op_find(cx, op, find, key, count);
                Step::done()
            }
            Cmd::OperatorTextObj { op, count, inner } => {
                if !is_object_key(key) {
                    return Step::next(Cmd::Idle);
                }
                self.op_text_object(cx, op, inner, key, count);
                Step::done()
            }
            Cmd::Find { find, count } => {
                self.last_find = Some((find, key));
                if let Some(offset) = find_character(&cx.text, cx.cursor, key, find, count) {
                    cx.set_offset(offset);
                }
                Step::done()
            }
            Cmd::G { count } => match key {
                'j' | 'k' => {
                    let (offset, column) = screen_line(cx, key == 'j', count);
                    let offset = gee(&cx.text, offset);
                    cx.set_offset(offset);
                    let wanted = match column {
                        Some(column) => WantedUpdate::Set(Wanted { column, offset, text: cx.input.text.clone() }),
                        None => WantedUpdate::Clear,
                    };
                    Step::done().wanted(wanted)
                }
                'g' => {
                    let offset = if count > 1 { go_to_line(&cx.text, count) } else { 0 };
                    cx.set_offset(offset);
                    Step::done()
                }
                _ => Step::next(Cmd::Idle),
            },
            Cmd::OperatorG { op, count } => match key {
                'j' => {
                    self.op_motion(cx, op, Motion::ScreenDown, count);
                    Step::done()
                }
                'k' => {
                    self.op_motion(cx, op, Motion::ScreenUp, count);
                    Step::done()
                }
                'g' => {
                    self.op_to_line(cx, op, OpMotion::First, count);
                    Step::done()
                }
                _ => Step::next(Cmd::Idle),
            },
            Cmd::Replace { count } => {
                self.op_replace(cx, key, count);
                Step::done()
            }
            Cmd::Indent { dir, count } => {
                if key != dir {
                    return Step::next(Cmd::Idle);
                }
                self.op_indent(cx, dir, count);
                Step::done()
            }
            Cmd::TextObject { .. } => Step::next(Cmd::Idle),
        }
    }

    fn normal_key_command(&mut self, cx: &mut Ctx, key: char, count: u32, typed: bool) -> Option<Step> {
        if let Some(op) = Op::from_key(key) {
            return Some(Step::next(Cmd::Operator { op, count, typed }));
        }
        match key {
            'G' => {
                let offset = if typed { go_to_line(&cx.text, count) } else { last_line_start(&cx.text) };
                cx.set_offset(offset);
                return Some(Step::done());
            }
            'j' | 'k' => {
                let text = cx.input.text.clone();
                let (offset, column) = logical_line(cx, key == 'j', count);
                return Some(match offset {
                    None => Step::next(Cmd::Idle).wanted(WantedUpdate::Set(Wanted { column, offset: cx.cursor, text })),
                    Some(offset) => {
                        let offset = gee(&cx.text, offset);
                        cx.set_offset(offset);
                        Step::done().wanted(WantedUpdate::Set(Wanted { column, offset, text }))
                    }
                });
            }
            '$' => {
                let offset = last_char_in_line(&cx.text, cx.cursor);
                let text = cx.input.text.clone();
                cx.set_offset(offset);
                return Some(Step::done().wanted(WantedUpdate::Set(Wanted { column: END_OF_LINE_COLUMN, offset, text })));
            }
            _ => {}
        }
        if let Some(motion) = Motion::from_key(key, typed) {
            let target = if matches!(motion, Motion::Space | Motion::Back) {
                across_lines(&cx.text, cx.cursor, motion, count)
            } else {
                motion_target(&cx.text, cx.cursor, motion, count)
            };
            let offset = gee(&cx.text, target);
            if offset == cx.cursor && motion.noop_in_place() {
                return Some(Step::next(Cmd::Idle));
            }
            cx.set_offset(offset);
            return Some(Step::done().wanted(WantedUpdate::Clear));
        }
        if matches!(key, 'f' | 'F' | 't' | 'T') {
            return Some(Step::next(Cmd::Find { find: key, count }));
        }
        if key == '.' {
            if self.last_change.is_some() {
                cx.touched = true;
            }
            self.dot_repeat(cx, typed.then_some(count));
            return Some(Step::done());
        }
        Some(match key {
            'g' => Step::next(Cmd::G { count }),
            'r' => Step::next(Cmd::Replace { count }),
            '>' | '<' => Step::next(Cmd::Indent { dir: key, count }),
            '~' => {
                self.op_toggle_case(cx, count);
                Step::done()
            }
            'x' => {
                self.op_x(cx, count);
                Step::done().wanted(WantedUpdate::Clear)
            }
            's' => {
                self.op_substitute(cx, count);
                Step::done()
            }
            'S' => {
                self.op_lines(cx, Op::Change, count);
                Step::done()
            }
            'J' => {
                self.op_join(cx, count);
                Step::done()
            }
            'p' | 'P' => {
                let wanted = if self.register.is_empty() { WantedUpdate::Keep } else { WantedUpdate::Clear };
                self.op_paste(cx, key == 'p', count);
                Step::done().wanted(wanted)
            }
            'D' => {
                self.op_motion(cx, Op::Delete, Motion::Dollar, 1);
                Step::done().wanted(WantedUpdate::Clear)
            }
            'C' => {
                self.op_motion(cx, Op::Change, Motion::Dollar, 1);
                Step::done()
            }
            'Y' => {
                self.op_lines(cx, Op::Yank, count);
                Step::done()
            }
            ';' | ',' => {
                self.repeat_find(cx, key == ',', count);
                Step::done()
            }
            'u' => {
                // A paste can run an edit and `u` in one batch: record the
                // edit before undoing past it.
                if let Some(before) = cx.before.take() {
                    self.undo.push(before, cx.now, true);
                }
                if let Some(snapshot) = self.undo.undo(cx.now) {
                    *cx.input = snapshot;
                    cx.text.load(&cx.input.text);
                    cx.key_cursor = cx.input.cursor;
                }
                Step::done().wanted(WantedUpdate::Clear)
            }
            'i' | 'I' | 'a' | 'A' => {
                let at = insert_position(&cx.text, cx.cursor, key);
                self.enter_insert(cx, at);
                self.record(cx, Change::InsertCommand { key, inserted: None });
                Step::done()
            }
            'o' | 'O' => {
                self.op_open_line(cx, key == 'o');
                Step::done()
            }
            _ => return None,
        })
    }

    fn operator_target(&mut self, cx: &mut Ctx, op: Op, count: u32, typed: bool, key: char) -> Option<Step> {
        match key {
            'i' | 'a' => return Some(Step::next(Cmd::OperatorTextObj { op, count, inner: key == 'i' })),
            'f' | 'F' | 't' | 'T' => return Some(Step::next(Cmd::OperatorFind { op, count, find: key })),
            _ => {}
        }
        if let Some(motion) = Motion::from_key(key, typed) {
            self.op_motion(cx, op, motion, count);
            let wanted = if matches!(motion, Motion::J | Motion::K | Motion::Percent) {
                WantedUpdate::Keep
            } else {
                WantedUpdate::Clear
            };
            return Some(Step::done().wanted(wanted));
        }
        match key {
            'G' => {
                self.op_to_line(cx, op, OpMotion::Last, if typed { count } else { 0 });
                Some(Step::done())
            }
            'g' => Some(Step::next(Cmd::OperatorG { op, count })),
            _ => None,
        }
    }

    fn visual_key(&mut self, cx: &mut Ctx, key: KeyEvent) -> VimOutcome {
        let State::Visual { line, anchor, cmd, wanted } = &self.state else { return VimOutcome::Handled };
        let (line, anchor, cmd, wanted) = (*line, *anchor, cmd.clone(), wanted.clone());
        let (ctrl, meta, _) = modifiers(key);
        if ctrl || meta {
            self.exit_to_normal(cx, None, false);
            return VimOutcome::Handled;
        }
        if key.code == KeyCode::Esc {
            if cmd == Cmd::Idle {
                clamp_cursor(cx);
                self.exit_to_normal(cx, None, false);
            } else {
                self.state = State::Visual { line, anchor, cmd: Cmd::Idle, wanted };
            }
            return VimOutcome::Handled;
        }
        let ready = matches!(cmd, Cmd::Idle | Cmd::Count(_));
        let ch = match key.code {
            KeyCode::Left => ready.then_some('h'),
            KeyCode::Right => ready.then_some('l'),
            KeyCode::Up => ready.then_some('k'),
            KeyCode::Down => ready.then_some('j'),
            KeyCode::Enter => Some(if ready { 'j' } else { '\n' }),
            KeyCode::Backspace => ready.then_some(BACKSPACE),
            KeyCode::Delete => (ready && !matches!(cmd, Cmd::Count(_))).then_some('x'),
            KeyCode::Char(c) => Some(c),
            _ => return VimOutcome::Handled,
        };
        let Some(ch) = ch else {
            self.state = State::Visual { line, anchor, cmd: Cmd::Idle, wanted };
            return VimOutcome::Handled;
        };
        cx.rebase(wanted.clone());
        let cursor = cx.cursor;
        match self.visual_command(cx, cmd, ch) {
            VisualStep::Next(next, update) => {
                let wanted = resolve(update, cx.touched, wanted);
                self.state = State::Visual { line, anchor, cmd: next, wanted };
            }
            VisualStep::Operator(op, force_linewise) => {
                self.visual_op(cx, op, anchor, line || force_linewise);
                if matches!(self.state, State::Visual { .. }) {
                    self.exit_to_normal(cx, None, false);
                }
            }
            VisualStep::Replace(with) => {
                let (from, to) = visual_range(&cx.text, anchor, cursor, line);
                let span = span_of(&cx.text, from, to, line);
                replace_range(cx, with, from, to);
                self.record(cx, Change::VisualReplace { ch: with, span, linewise: line });
                self.exit_to_normal(cx, None, false);
            }
            VisualStep::Case(case) => {
                let (from, to) = visual_range(&cx.text, anchor, cursor, line);
                let span = span_of(&cx.text, from, to, line);
                case_range(cx, case, from, to);
                self.record(cx, Change::VisualCase { case, span, linewise: line });
                self.exit_to_normal(cx, None, false);
            }
            VisualStep::Paste => {
                if self.register.is_empty() {
                    self.state = State::Visual { line, anchor, cmd: Cmd::Idle, wanted };
                } else {
                    let (from, to) = visual_range(&cx.text, anchor, cursor, line);
                    let span = span_of(&cx.text, from, to, line);
                    let content = self.register.clone();
                    let content = self.put_range(cx, &content, from, to, line);
                    self.record(cx, Change::VisualPaste { content, span, linewise: line });
                    self.exit_to_normal(cx, None, false);
                }
            }
            VisualStep::Join => {
                self.visual_join(cx, anchor, line);
                self.exit_to_normal(cx, None, false);
            }
            VisualStep::Indent(dir, count) => {
                self.visual_indent(cx, dir, count, anchor);
                self.exit_to_normal(cx, None, false);
            }
            VisualStep::Swap => {
                cx.set_offset(anchor);
                self.state = State::Visual { line, anchor: cursor, cmd: Cmd::Idle, wanted: None };
            }
            VisualStep::Select(start, end) => {
                cx.set_offset(if end > start { cx.text.prev(end) } else { start });
                self.state = State::Visual { line, anchor: start, cmd: Cmd::Idle, wanted: None };
            }
            VisualStep::Toggle(to_line) if to_line == line => {
                let offset = clamp_cursor(cx);
                self.exit_to_normal(cx, None, false);
                if let Some(wanted) = wanted.filter(|w| w.offset == cursor && w.text == cx.input.text) {
                    self.state = State::Normal { cmd: Cmd::Idle, wanted: Some(Wanted { offset, ..wanted }) };
                }
            }
            VisualStep::Toggle(to_line) => {
                self.state = State::Visual { line: to_line, anchor, cmd: Cmd::Idle, wanted };
            }
        }
        VimOutcome::Handled
    }

    fn visual_command(&mut self, cx: &mut Ctx, cmd: Cmd, key: char) -> VisualStep {
        let idle = || VisualStep::Next(Cmd::Idle, WantedUpdate::Keep);
        match cmd {
            Cmd::Idle => match key {
                '1'..='9' => VisualStep::Next(Cmd::Count(digit(key)), WantedUpdate::Keep),
                '0' => {
                    cx.set_offset(line_start(&cx.text, cx.cursor));
                    idle()
                }
                _ => self.visual_key_command(cx, key, 1, false).unwrap_or_else(idle),
            },
            Cmd::Count(count) => {
                if key.is_ascii_digit() {
                    return VisualStep::Next(Cmd::Count(accumulate(count, key)), WantedUpdate::Keep);
                }
                self.visual_key_command(cx, key, count, true).unwrap_or_else(idle)
            }
            Cmd::Find { find, count } => {
                self.last_find = Some((find, key));
                if let Some(offset) = find_character(&cx.text, cx.cursor, key, find, count) {
                    cx.set_offset(offset);
                }
                idle()
            }
            Cmd::G { count } => match key {
                'j' | 'k' => {
                    let (offset, column) = screen_line(cx, key == 'j', count);
                    cx.set_offset(offset);
                    let wanted = match column {
                        Some(column) => WantedUpdate::Set(Wanted { column, offset, text: cx.input.text.clone() }),
                        None => WantedUpdate::Clear,
                    };
                    VisualStep::Next(Cmd::Idle, wanted)
                }
                'g' => {
                    cx.set_offset(if count > 1 { go_to_line(&cx.text, count) } else { 0 });
                    idle()
                }
                _ => idle(),
            },
            Cmd::Replace { .. } => VisualStep::Replace(key),
            Cmd::TextObject { inner } => {
                if is_object_key(key) {
                    if let Some((start, end)) = text_object(&cx.text, cx.cursor, key, inner) {
                        return VisualStep::Select(start, end);
                    }
                }
                idle()
            }
            _ => idle(),
        }
    }

    fn visual_key_command(&mut self, cx: &mut Ctx, key: char, count: u32, typed: bool) -> Option<VisualStep> {
        if let Some(op) = Op::from_key(key) {
            return Some(VisualStep::Operator(op, false));
        }
        let keep = WantedUpdate::Keep;
        Some(match key {
            'G' => {
                let offset = if typed { go_to_line(&cx.text, count) } else { last_line_start(&cx.text) };
                cx.set_offset(offset);
                VisualStep::Next(Cmd::Idle, keep)
            }
            'x' => VisualStep::Operator(Op::Delete, false),
            's' => VisualStep::Operator(Op::Change, false),
            'X' | 'D' => VisualStep::Operator(Op::Delete, true),
            'C' | 'S' | 'R' => VisualStep::Operator(Op::Change, true),
            'Y' => VisualStep::Operator(Op::Yank, true),
            'r' => VisualStep::Next(Cmd::Replace { count: 1 }, keep),
            '~' => VisualStep::Case(CaseOp::Toggle),
            'u' => VisualStep::Case(CaseOp::Lower),
            'U' => VisualStep::Case(CaseOp::Upper),
            'p' | 'P' => VisualStep::Paste,
            '>' | '<' => VisualStep::Indent(key, count),
            'v' => VisualStep::Toggle(false),
            'V' => VisualStep::Toggle(true),
            'o' => VisualStep::Swap,
            'J' => VisualStep::Join,
            '$' => {
                let offset = line_end(&cx.text, cx.cursor);
                let text = cx.input.text.clone();
                cx.set_offset(offset);
                VisualStep::Next(Cmd::Idle, WantedUpdate::Set(Wanted { column: END_OF_LINE_COLUMN, offset, text }))
            }
            'g' => VisualStep::Next(Cmd::G { count }, keep),
            ';' | ',' => {
                self.repeat_find(cx, key == ',', count);
                VisualStep::Next(Cmd::Idle, keep)
            }
            'i' | 'a' => VisualStep::Next(Cmd::TextObject { inner: key == 'i' }, keep),
            'j' | 'k' => {
                let text = cx.input.text.clone();
                let (offset, column) = logical_line(cx, key == 'j', count);
                let offset = offset.unwrap_or(cx.cursor);
                cx.set_offset(offset);
                VisualStep::Next(Cmd::Idle, WantedUpdate::Set(Wanted { column, offset, text }))
            }
            'f' | 'F' | 't' | 'T' => VisualStep::Next(Cmd::Find { find: key, count }, keep),
            _ => {
                let motion = Motion::from_key(key, typed)?;
                let offset = motion_target(&cx.text, cx.cursor, motion, count);
                if offset != cx.cursor || !motion.noop_in_place() {
                    cx.set_offset(offset);
                }
                VisualStep::Next(Cmd::Idle, keep)
            }
        })
    }

    fn set_register(&mut self, cx: &mut Ctx, text: String, linewise: bool) {
        cx.touched = true;
        self.register = text;
        self.register_linewise = linewise;
    }

    fn record(&mut self, cx: &Ctx, change: Change) {
        if !cx.recording {
            return;
        }
        self.change_opened_insert = change.enters_insert() && matches!(self.state, State::Insert { .. });
        self.last_change = Some(change);
    }

    fn record_unless_yank(&mut self, cx: &Ctx, op: Op, change: Change) {
        if op != Op::Yank {
            self.record(cx, change);
        }
    }

    fn enter_insert(&mut self, cx: &mut Ctx, at: usize) {
        cx.touched = true;
        if let Some(text) = cx.replay_insert.clone() {
            let text: Vec<char> = text.chars().collect();
            let back = if at > 0 && cx.text[at - 1] != '\n' { cx.text.prev(at) } else { at };
            cx.splice(at, at, &text);
            let offset = match text.last() {
                None => back,
                Some('\n') => at + text.len(),
                Some(_) => cx.text.prev(at + text.len()).max(at),
            };
            cx.set_offset(offset);
            return;
        }
        cx.set_offset(at);
        self.pending_remap = None;
        self.change_opened_insert = false;
        self.state = State::Insert { inserted: String::new() };
        self.insert_start_text = Some(cx.input.text.clone());
    }

    fn exit_to_normal(&mut self, cx: &mut Ctx, at: Option<usize>, claim_empty: bool) {
        if let State::Insert { inserted } = &mut self.state {
            let inserted = std::mem::take(inserted);
            let opened = self.change_opened_insert;
            let unchanged = self.insert_start_text.as_deref() == Some(cx.input.text.as_str());
            let enters = self.last_change.as_ref().is_some_and(Change::enters_insert);
            self.last_change = match self.last_change.take() {
                Some(Change::VisualOp { op: Op::Change, span, linewise }) if opened => {
                    Some(Change::VisualChange { span, linewise, text: inserted })
                }
                Some(change)
                    if enters
                        && !matches!(change, Change::VisualOp { .. })
                        && opened
                        && (!inserted.is_empty() || unchanged) =>
                {
                    Some(change.with_inserted(inserted))
                }
                _ if !inserted.is_empty() || (claim_empty && !enters) => Some(Change::Insert { text: inserted }),
                other => other,
            };
            let offset = at.unwrap_or(cx.input.cursor);
            if offset > 0 && cx.text.get(offset - 1) != Some(&'\n') {
                cx.set_offset(cx.text.prev(offset));
            } else if at.is_some() {
                cx.set_offset(offset);
            }
        }
        self.state = State::Normal { cmd: Cmd::Idle, wanted: None };
    }

    fn dot_repeat(&mut self, cx: &mut Ctx, count: Option<u32>) {
        let Some(mut change) = self.last_change.clone() else { return };
        if let Some(count) = count {
            change.override_count(count);
        }
        let wanted = cx.wanted.take();
        let touched = cx.touched;
        cx.rebase(None);
        cx.touched = touched;
        cx.recording = false;
        self.replay(cx, change);
        cx.recording = true;
        cx.replay_insert = None;
        cx.wanted = wanted;
    }

    fn replay(&mut self, cx: &mut Ctx, change: Change) {
        cx.replay_insert = change.inserted().cloned();
        match change {
            Change::InsertCommand { key, inserted } => {
                if let Some(text) = inserted {
                    let at = insert_position(&cx.text, cx.cursor, key);
                    insert_replayed(cx, at, &text);
                }
            }
            Change::Insert { text } => insert_replayed(cx, cx.cursor, &text),
            Change::X { count } => self.op_x(cx, count),
            Change::Substitute { count, .. } => self.op_substitute(cx, count),
            Change::Replace { ch, count } => self.op_replace(cx, ch, count),
            Change::ToggleCase { count } => self.op_toggle_case(cx, count),
            Change::Indent { dir, count } => self.op_indent(cx, dir, count),
            Change::Join { count } => {
                if line_index(&cx.text, cx.cursor) < line_count(&cx.text) - 1 {
                    self.op_join(cx, count);
                }
            }
            Change::OpenLine { below, .. } => self.op_open_line(cx, below),
            Change::Operator { op, motion, count, .. } => match motion {
                OpMotion::Line => self.op_lines(cx, op, count),
                OpMotion::First | OpMotion::Last => self.op_to_line(cx, op, motion, count),
                OpMotion::Motion(motion) => self.op_motion(cx, op, motion, count),
            },
            Change::OperatorFind { op, find, ch, count, .. } => self.op_find(cx, op, find, ch, count),
            Change::OperatorTextObj { op, inner, obj, count, .. } => self.op_text_object(cx, op, inner, obj, count),
            Change::VisualOp { op, span, linewise } => {
                let (from, to) = span_range(&cx.text, cx.cursor, span, linewise);
                if from != to || (linewise && !cx.text.is_empty()) {
                    self.range_op(cx, op, from, to, linewise, false);
                }
            }
            Change::VisualReplace { ch, span, linewise } => {
                let (from, to) = span_range(&cx.text, cx.cursor, span, linewise);
                if from != to {
                    replace_range(cx, ch, from, to);
                }
            }
            Change::VisualCase { case, span, linewise } => {
                let (from, to) = span_range(&cx.text, cx.cursor, span, linewise);
                if from != to {
                    case_range(cx, case, from, to);
                }
            }
            Change::VisualPaste { content, span, linewise } => {
                let (from, to) = span_range(&cx.text, cx.cursor, span, linewise);
                if from != to || linewise {
                    self.put_range(cx, &content, from, to, linewise);
                }
            }
            Change::VisualIndent { dir, count, lines } => {
                let first = line_index(&cx.text, cx.cursor);
                let last = (first + lines.saturating_sub(1)).min(line_count(&cx.text) - 1);
                for _ in 0..count {
                    indent_lines(cx, first, last, dir);
                }
                cx.set_offset(line_first_non_blank(&cx.text, first));
            }
            Change::VisualChange { span, linewise, text } => {
                cx.replay_insert = Some(text);
                let (from, to) = span_range(&cx.text, cx.cursor, span, linewise);
                if from == to && !linewise {
                    return;
                }
                let removed = &cx.text[from..to];
                let removed_newline = removed.last() == Some(&'\n');
                let mut register: String = removed.iter().collect();
                if linewise && !register.ends_with('\n') {
                    register.push('\n');
                }
                self.set_register(cx, register, linewise);
                let keep_newline = linewise && (to < cx.text.len() || removed_newline);
                cx.splice(from, to, if keep_newline { NEWLINE } else { &[] });
                self.enter_insert(cx, from);
            }
            Change::Paste { after, count } => self.op_paste(cx, after, count),
        }
    }

    fn op_x(&mut self, cx: &mut Ctx, count: u32) {
        let start = cx.cursor;
        if start >= cx.text.len() {
            return;
        }
        let end = chars_on_line(&cx.text, start, count);
        if end == start {
            return;
        }
        let removed: String = cx.text[start..end].iter().collect();
        self.set_register(cx, removed, false);
        cx.splice(start, end, &[]);
        cx.set_offset(iie(&cx.text, start));
        self.record(cx, Change::X { count });
    }

    fn op_substitute(&mut self, cx: &mut Ctx, count: u32) {
        let start = cx.cursor;
        let end = chars_on_line(&cx.text, start, count);
        if end > start {
            let removed: String = cx.text[start..end].iter().collect();
            self.set_register(cx, removed, false);
            cx.splice(start, end, &[]);
        }
        self.enter_insert(cx, start);
        self.record(cx, Change::Substitute { count, inserted: None });
    }

    fn op_replace(&mut self, cx: &mut Ctx, with: char, count: u32) {
        let start = cx.cursor;
        let mut end = start;
        for _ in 0..count {
            if end >= cx.text.len() || cx.text[end] == '\n' {
                return;
            }
            end = cx.text.next(end);
        }
        cx.splice(start, end, &vec![with; count as usize]);
        cx.set_offset(start + count as usize - 1);
        self.record(cx, Change::Replace { ch: with, count });
    }

    fn op_toggle_case(&mut self, cx: &mut Ctx, count: u32) {
        let start = cx.cursor;
        let mut end = start;
        let mut toggled = Vec::new();
        let mut toggled_graphemes = 0;
        while end < cx.text.len() && cx.text[end] != '\n' && toggled_graphemes < count {
            let next = cx.text.next(end);
            let mut piece = Vec::new();
            push_case(&cx.text[end..next], CaseOp::Toggle, &mut piece);
            toggled.extend(nfc(&piece.into_iter().collect::<String>()).chars());
            end = next;
            toggled_graphemes += 1;
        }
        if end == start {
            return;
        }
        cx.splice(start, end, &toggled);
        cx.set_offset(gee(&cx.text, start + toggled.len()));
        self.record(cx, Change::ToggleCase { count });
    }

    fn op_join(&mut self, cx: &mut Ctx, count: u32) {
        let lines = line_count(&cx.text);
        let line = line_index(&cx.text, cx.cursor);
        if line >= lines - 1 {
            if count >= 3 {
                cx.set_offset(line_start(&cx.text, cx.cursor));
                self.record(cx, Change::Join { count: 2 });
            }
            return;
        }
        let joins = (count.max(2) as usize - 1).min(lines - line - 1);
        self.join_lines(cx, line, joins);
    }

    fn join_lines(&mut self, cx: &mut Ctx, first: usize, joins: usize) {
        let start = line_offset(&cx.text, first);
        let mut joined = line_end(&cx.text, start) - start;
        let mut trailing_blank = matches!(cx.text[..start + joined].last(), Some(' ' | '\t')) && joined > 0;
        let mut last_join = joined;
        for _ in 0..joins {
            last_join = joined;
            let next = start + joined + 1;
            let next_end = line_end(&cx.text, next);
            let lead = cx.text[next..next_end].iter().take_while(|c| matches!(c, ' ' | '\t' | '\r')).count();
            let rest = &cx.text[next + lead..next_end];
            let rest_len = rest.len();
            let rest_blank_end = matches!(rest.last(), Some(' ' | '\t'));
            let space = rest_len > 0 && joined > 0 && rest[0] != ')' && !trailing_blank;
            cx.splice(start + joined, next + lead, if space { SPACE } else { &[] });
            joined += usize::from(space) + rest_len;
            trailing_blank = rest_blank_end;
        }
        cx.set_offset(iie(&cx.text, start + last_join));
        self.record(cx, Change::Join { count: joins as u32 + 1 });
    }

    fn op_paste(&mut self, cx: &mut Ctx, after: bool, count: u32) {
        if self.register.is_empty() {
            return;
        }
        self.record(cx, Change::Paste { after, count });
        let register = self.register.clone();
        if self.register_linewise {
            let body = register.strip_suffix('\n').unwrap_or(&register);
            let line = line_index(&cx.text, cx.cursor);
            let target = if after { line + 1 } else { line };
            let block_line: Vec<char> = body.chars().collect();
            let mut block = Vec::new();
            for index in 0..count {
                if index > 0 {
                    block.push('\n');
                }
                block.extend_from_slice(&block_line);
            }
            let first_line: Vec<char> = body.split('\n').next().unwrap_or("").chars().collect();
            let indent = first_non_blank(&first_line);
            let indent = if placeholder_starting_at(&first_line, indent).is_some() { 0 } else { indent };
            let pasted_at = if target < line_count(&cx.text) {
                let at = line_offset(&cx.text, target);
                block.push('\n');
                cx.splice(at, at, &block);
                at
            } else {
                let at = cx.text.len();
                block.insert(0, '\n');
                cx.splice(at, at, &block);
                at + 1
            };
            cx.set_offset(pasted_at + indent);
        } else {
            let mut text = Vec::new();
            for _ in 0..count {
                text.extend(register.chars());
            }
            let cursor = cx.cursor;
            let on_empty_line =
                cx.text.get(cursor) == Some(&'\n') && (cursor == 0 || cx.text[cursor - 1] == '\n');
            let at = if after && cursor < cx.text.len() && !on_empty_line { cx.text.next(cursor) } else { cursor };
            cx.splice(at, at, &text);
            let offset = if text.contains(&'\n') { iie(&cx.text, at) } else { cx.text.prev(at + text.len()).max(at) };
            cx.set_offset(offset);
        }
    }

    fn op_indent(&mut self, cx: &mut Ctx, dir: char, count: u32) {
        let lines = line_count(&cx.text);
        let first = line_index(&cx.text, cx.cursor);
        if count > 1 && first == lines - 1 {
            return;
        }
        let last = first + (count as usize).min(lines - first) - 1;
        indent_lines(cx, first, last, dir);
        cx.set_offset(line_first_non_blank(&cx.text, first));
        self.record(cx, Change::Indent { dir, count });
    }

    fn op_open_line(&mut self, cx: &mut Ctx, below: bool) {
        let line = line_index(&cx.text, cx.cursor);
        let target = if below { line + 1 } else { line };
        let at = if target < line_count(&cx.text) {
            let at = line_offset(&cx.text, target);
            cx.splice(at, at, &['\n']);
            at
        } else {
            let at = cx.text.len();
            cx.splice(at, at, &['\n']);
            at + 1
        };
        self.enter_insert(cx, at);
        self.record(cx, Change::OpenLine { below, inserted: None });
    }

    fn op_lines(&mut self, cx: &mut Ctx, op: Op, count: u32) {
        if count < 1 {
            return;
        }
        let cursor = cx.cursor;
        let line = line_index(&cx.text, cursor);
        if count > 1 && !cx.text[cursor..].contains(&'\n') {
            return;
        }
        let on_image = cx.text.get(cursor) == Some(&'\n')
            && placeholder_ending_at(&cx.text, cursor).is_some_and(|(s, e)| is_image(&cx.text[s..e]));
        let yank_at = if on_image { line_start(&cx.text, cursor) } else { cursor };
        self.line_op(cx, op, line, line + count as usize - 1, yank_at);
        self.record_unless_yank(cx, op, Change::Operator { op, motion: OpMotion::Line, count, inserted: None });
    }

    fn op_to_line(&mut self, cx: &mut Ctx, op: Op, motion: OpMotion, count: u32) {
        let target = match motion {
            OpMotion::Last if count == 0 => start_of_last_line(&cx.text, cx.cursor),
            OpMotion::First if count == 1 => 0,
            _ => go_to_line(&cx.text, count),
        };
        let from = line_index(&cx.text, cx.cursor);
        let to = line_index(&cx.text, target);
        let yank_at = cx.cursor.min(first_non_blank_in_line(&cx.text, target));
        self.line_op(cx, op, from, to, yank_at);
        self.record_unless_yank(cx, op, Change::Operator { op, motion, count, inserted: None });
    }

    fn line_op(&mut self, cx: &mut Ctx, op: Op, a: usize, b: usize, yank_at: usize) {
        let lines = line_count(&cx.text);
        let first = a.min(b);
        let stop = (a.max(b) + 1).min(lines);
        let start = line_offset(&cx.text, first);
        let stop_offset = (stop < lines).then(|| line_offset(&cx.text, stop));
        let block_end = stop_offset.map_or(cx.text.len(), |offset| offset - 1);
        let mut register: String = cx.text[start..block_end].iter().collect();
        register.push('\n');
        self.set_register(cx, register, true);
        match op {
            Op::Yank => {
                let offset = iie(&cx.text, yank_at);
                let offset = if yank_at == cx.text.len() {
                    snap_after_image(&cx.text, offset)
                } else {
                    snap(&cx.text, offset, true)
                };
                cx.set_offset(offset);
            }
            Op::Delete => {
                let (from, to) = match stop_offset {
                    Some(offset) => (start, offset),
                    None if first > 0 => (start - 1, cx.text.len()),
                    None => (0, cx.text.len()),
                };
                cx.splice(from, to, &[]);
                let remaining = lines - (stop - first);
                let line = first.min(remaining.saturating_sub(1));
                let row = line_offset(&cx.text, line);
                let offset = line_indent(&cx.text, row, stop_offset.is_some());
                cx.set_offset(offset);
            }
            Op::Change => {
                cx.splice(start, block_end, &[]);
                self.enter_insert(cx, start);
            }
        }
    }

    fn op_motion(&mut self, cx: &mut Ctx, op: Op, motion: Motion, count: u32) {
        let text = &cx.text;
        let cursor = cx.cursor;
        let target = motion_target(&text, cursor, motion, count);
        let record = Change::Operator { op, motion: OpMotion::Motion(motion), count, inserted: None };
        if matches!(motion, Motion::J | Motion::K) {
            let from = line_index(&text, cursor);
            let to = line_index(&text, target);
            if from != to {
                let start = line_start(&text, target);
                let end = line_end(&text, start);
                let column = cursor_column(&text, cursor, cx.wanted.as_ref(), &cx.input.text);
                let x = column_offset(&text, start, end, column);
                let h = if x == end && end > start && gee(text, end) == end { text.prev(end) } else { x };
                let yank_at = if motion == Motion::K { snap_target(&text, h, start) } else { cursor.min(target) };
                self.line_op(cx, op, from, to, yank_at);
                self.record_unless_yank(cx, op, record);
            }
            return;
        }
        if motion == Motion::Percent && target == cursor {
            return;
        }
        if target == cursor && !motion.inclusive() {
            let word = matches!(motion, Motion::Word | Motion::BigWord) && count > 0;
            if matches!(motion, Motion::Zero | Motion::Caret | Motion::H | Motion::L | Motion::Space | Motion::Back)
                || word
            {
                match op {
                    Op::Yank => self.set_register(cx, String::new(), false),
                    Op::Change => self.enter_insert(cx, cursor),
                    Op::Delete => {}
                }
                self.record_unless_yank(cx, op, record);
            }
            return;
        }
        let (from, to, linewise) = motion_range(&text, cursor, target, motion, op, count);
        if from == to && !(linewise && motion == Motion::Space) {
            if matches!(op, Op::Change | Op::Yank) {
                self.set_register(cx, String::new(), false);
            }
            if op == Op::Change {
                self.enter_insert(cx, from);
                self.record(cx, record);
            }
            return;
        }
        self.op_range(cx, op, from, to, linewise);
        if op == Op::Yank && linewise {
            cx.set_offset(cursor);
        }
        self.record_unless_yank(cx, op, record);
    }

    fn op_range(&mut self, cx: &mut Ctx, op: Op, from: usize, to: usize, linewise: bool) {
        let mut register: String = cx.text[from..to].iter().collect();
        if linewise && !register.ends_with('\n') {
            register.push('\n');
        }
        self.set_register(cx, register, linewise);
        match op {
            Op::Yank => cx.set_offset(gee(&cx.text, from)),
            Op::Delete => {
                cx.splice(from, to, &[]);
                cx.set_offset(iie(&cx.text, from));
            }
            Op::Change => {
                cx.splice(from, to, &[]);
                self.enter_insert(cx, from);
            }
        }
    }

    fn op_find(&mut self, cx: &mut Ctx, op: Op, find: char, ch: char, count: u32) {
        let Some(target) = find_character(&cx.text, cx.cursor, ch, find, count) else { return };
        let from = snap(&cx.text, cx.cursor.min(target), true);
        let to = snap(&cx.text, cx.text.next(cx.cursor.max(target)), false);
        self.op_range(cx, op, from, to, false);
        self.last_find = Some((find, ch));
        self.record_unless_yank(cx, op, Change::OperatorFind { op, find, ch, count, inserted: None });
    }

    fn op_text_object(&mut self, cx: &mut Ctx, op: Op, inner: bool, obj: char, count: u32) {
        let Some((start, end)) = text_object(&cx.text, cx.cursor, obj, inner) else { return };
        let past_open_line = inner
            && count == 1
            && start > 0
            && matches!(cx.text[start - 1], '(' | '[' | '{' | '<')
            && cx.text.get(start) == Some(&'\n');
        self.op_range(cx, op, start, end, false);
        if op == Op::Yank && past_open_line {
            cx.set_offset(start + 1);
        }
        self.record_unless_yank(cx, op, Change::OperatorTextObj { op, inner, obj, count, inserted: None });
    }

    fn repeat_find(&mut self, cx: &mut Ctx, reverse: bool, count: u32) {
        let Some((find, ch)) = self.last_find else { return };
        let find = if reverse {
            match find {
                'f' => 'F',
                'F' => 'f',
                't' => 'T',
                _ => 't',
            }
        } else {
            find
        };
        if let Some(offset) = find_character(&cx.text, cx.cursor, ch, find, count) {
            cx.set_offset(offset);
        }
    }

    fn visual_op(&mut self, cx: &mut Ctx, op: Op, anchor: usize, linewise: bool) {
        let (from, to) = visual_range(&cx.text, anchor, cx.cursor, linewise);
        let span = span_of(&cx.text, from, to, linewise);
        let through_end =
            linewise && cx.text.last() == Some(&'\n') && anchor.max(cx.cursor) >= cx.text.len();
        self.range_op(cx, op, from, to, linewise, through_end);
        self.record_unless_yank(cx, op, Change::VisualOp { op, span, linewise });
    }

    fn range_op(&mut self, cx: &mut Ctx, op: Op, from: usize, to: usize, linewise: bool, through_end: bool) {
        if linewise && op != Op::Yank {
            let removed_newline = cx.text[from..to].last() == Some(&'\n');
            let mut register: String = cx.text[from..to].iter().collect();
            if !register.ends_with('\n') {
                register.push('\n');
            }
            self.set_register(cx, register, true);
            let has_after = to < cx.text.len();
            if op == Op::Change {
                let keep_newline = has_after || (removed_newline && !through_end);
                cx.splice(from, to, if keep_newline { NEWLINE } else { &[] });
                self.enter_insert(cx, from);
                return;
            }
            let cut_from = if !has_after && from > 0 && cx.text[from - 1] == '\n' { from - 1 } else { from };
            cx.splice(cut_from, to, &[]);
            let start = if has_after { from } else { line_start(&cx.text, cx.text.len()) };
            let indent = line_indent(&cx.text, start, has_after);
            let offset = if !has_after && placeholder_starting_at(&cx.text, indent).is_some() {
                iie(&cx.text, cx.text.len())
            } else {
                indent
            };
            cx.set_offset(offset);
            return;
        }
        self.op_range(cx, op, from, to, linewise);
    }

    fn put_range(&mut self, cx: &mut Ctx, content: &str, from: usize, to: usize, linewise: bool) -> String {
        let selected_newline = cx.text[from..to].last() == Some(&'\n');
        let mut put = content.strip_suffix('\n').unwrap_or(content).to_string();
        if selected_newline && !put.ends_with('\n') {
            put.push('\n');
        }
        let mut replaced: String = cx.text[from..to].iter().collect();
        if linewise && !replaced.ends_with('\n') {
            replaced.push('\n');
        }
        self.set_register(cx, replaced, linewise);
        let chars: Vec<char> = put.chars().collect();
        cx.splice(from, to, &chars);
        let offset = if linewise {
            let first = first_non_blank_in_line(&cx.text, from);
            if placeholder_starting_at(&cx.text, first).is_some() { from } else { first }
        } else if put.ends_with('\n') {
            from
        } else {
            cx.text.prev(from + chars.len()).max(from)
        };
        cx.set_offset(offset);
        put
    }

    fn visual_join(&mut self, cx: &mut Ctx, anchor: usize, linewise: bool) {
        let low = anchor.min(cx.cursor);
        let high = anchor.max(cx.cursor);
        let first = line_index(&cx.text, low);
        let spanned = cx.text[low..high.min(cx.text.len())].iter().filter(|c| **c == '\n').count() + 1;
        let lines = line_count(&cx.text);
        if first >= lines - 1 {
            let offset = if linewise { line_start(&cx.text, low) } else { iie(&cx.text, low) };
            cx.set_offset(offset);
            self.record(cx, Change::Join { count: 2 });
            return;
        }
        let joins = (spanned - 1).min(lines - first - 1).max(1);
        self.join_lines(cx, first, joins);
    }

    fn visual_indent(&mut self, cx: &mut Ctx, dir: char, count: u32, anchor: usize) {
        let low = anchor.min(cx.cursor);
        let high = anchor.max(cx.cursor);
        let first = line_index(&cx.text, low);
        let last = first + cx.text[low..high.min(cx.text.len())].iter().filter(|c| **c == '\n').count();
        for _ in 0..count {
            indent_lines(cx, first, last, dir);
        }
        cx.set_offset(line_first_non_blank(&cx.text, first));
        self.record(cx, Change::VisualIndent { dir, count, lines: last - first + 1 });
    }
}

fn insert_replayed(cx: &mut Ctx, at: usize, text: &str) {
    if text.is_empty() {
        return;
    }
    let text: Vec<char> = text.chars().collect();
    cx.splice(at, at, &text);
    let end = at + text.len();
    cx.set_offset(if cx.text[end - 1] == '\n' { end } else { cx.text.prev(end).max(at) });
}

fn drop_last_grapheme(inserted: &mut String) {
    inserted.truncate(inserted.len() - bun_width::graphemes::last(inserted).len());
}

fn modifiers(key: KeyEvent) -> (bool, bool, bool) {
    (
        key.modifiers.contains(KeyModifiers::CONTROL),
        key.modifiers.intersects(KeyModifiers::ALT | KeyModifiers::META),
        key.modifiers.contains(KeyModifiers::SHIFT),
    )
}

fn digit(key: char) -> u32 {
    key.to_digit(10).unwrap_or(0)
}

fn accumulate(count: u32, key: char) -> u32 {
    count.saturating_mul(10).saturating_add(digit(key)).min(MAX_COUNT)
}

fn is_object_key(key: char) -> bool {
    matches!(key, 'w' | 'W' | '"' | '\'' | '`' | '(' | ')' | 'b' | '[' | ']' | '{' | '}' | 'B' | '<' | '>')
}

fn is_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n'
            | '\u{b}'
            | '\u{c}'
            | '\r'
            | ' '
            | '\u{a0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200a}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202f}'
            | '\u{205f}'
            | '\u{3000}'
            | '\u{feff}'
    )
}

fn is_word(c: char) -> bool {
    if c.is_ascii() {
        return c.is_ascii_alphanumeric() || c == '_';
    }
    WORD.is_match(c.encode_utf8(&mut [0; 4]))
}

static WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[\p{L}\p{N}\p{M}_]$").expect("word class"));

static REMAP_KEYS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[^\p{C}\p{Z}]{2}$").expect("remap keys"));

const PLACEHOLDER: &str = r"\[(?:Pasted text|Image|\.\.\.Truncated text|\x{2726} Team setup guide) #[0-9]+(?: \+[0-9]+ lines)?\.*\]|\[\x{29C9} [^\]\n]+\]";

static PLACEHOLDER_ANY: LazyLock<Regex> = LazyLock::new(|| Regex::new(PLACEHOLDER).expect("placeholder"));
static PLACEHOLDER_START: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!("^(?:{PLACEHOLDER})")).expect("placeholder start"));
static PLACEHOLDER_END: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!("(?:{PLACEHOLDER})$")).expect("placeholder end"));

fn char_count(s: &str) -> usize {
    s.chars().count()
}

fn placeholder_starting_at(t: &[char], at: usize) -> Option<(usize, usize)> {
    if t.get(at) != Some(&'[') {
        return None;
    }
    let line: String = t[at..line_end(t, at)].iter().collect();
    let found = PLACEHOLDER_START.find(&line)?;
    Some((at, at + char_count(&line[..found.end()])))
}

fn placeholder_ending_at(t: &[char], at: usize) -> Option<(usize, usize)> {
    if at == 0 || t.get(at - 1) != Some(&']') {
        return None;
    }
    let start = line_start(t, at);
    let line: String = t[start..at].iter().collect();
    let found = PLACEHOLDER_END.find(&line)?;
    Some((start + char_count(&line[..found.start()]), at))
}

fn placeholder_containing(t: &[char], at: usize) -> Option<(usize, usize)> {
    let at = at.min(t.len());
    let start = line_start(t, at);
    let line: String = t[start..line_end(t, at)].iter().collect();
    let mut offset = start;
    let mut byte = 0;
    for found in PLACEHOLDER_ANY.find_iter(&line) {
        offset += char_count(&line[byte..found.start()]);
        let end = offset + char_count(found.as_str());
        if at > offset && at < end {
            return Some((offset, end));
        }
        if offset >= at {
            break;
        }
        offset = end;
        byte = found.end();
    }
    None
}

fn snap(t: &[char], at: usize, to_start: bool) -> usize {
    match placeholder_containing(t, at) {
        Some((start, _)) if to_start => start,
        Some((_, end)) => end,
        None => at,
    }
}

fn is_image(label: &[char]) -> bool {
    label.starts_with(&['[', 'I', 'm', 'a', 'g', 'e'])
}

fn blank_placeholders(t: &[char]) -> Vec<char> {
    let mut out = t.to_vec();
    let text: String = t.iter().collect();
    let mut offset = 0;
    let mut byte = 0;
    for found in PLACEHOLDER_ANY.find_iter(&text) {
        offset += char_count(&text[byte..found.start()]);
        let end = offset + char_count(found.as_str());
        out[offset..end].fill(' ');
        offset = end;
        byte = found.end();
    }
    out
}

fn index_of(t: &[char], ch: char, from: usize) -> Option<usize> {
    t.get(from..)?.iter().position(|c| *c == ch).map(|i| from + i)
}

fn last_index_of(t: &[char], ch: char, from: usize) -> Option<usize> {
    if t.is_empty() {
        return None;
    }
    t[..=from.min(t.len() - 1)].iter().rposition(|c| *c == ch)
}

fn line_start(t: &[char], at: usize) -> usize {
    t[..at.min(t.len())].iter().rposition(|c| *c == '\n').map_or(0, |i| i + 1)
}

fn line_end(t: &[char], at: usize) -> usize {
    index_of(t, '\n', at.min(t.len())).unwrap_or(t.len())
}

fn line_index(t: &[char], at: usize) -> usize {
    t[..at.min(t.len())].iter().filter(|c| **c == '\n').count()
}

fn line_count(t: &[char]) -> usize {
    t.iter().filter(|c| **c == '\n').count() + 1
}

fn line_offset(t: &[char], line: usize) -> usize {
    if line == 0 {
        return 0;
    }
    t.iter()
        .enumerate()
        .filter(|(_, c)| **c == '\n')
        .nth(line - 1)
        .map_or(t.len(), |(i, _)| i + 1)
}

fn last_line_start(t: &[char]) -> usize {
    t.iter().rposition(|c| *c == '\n').map_or(0, |i| i + 1)
}

fn go_to_line(t: &[char], line: u32) -> usize {
    let line = (line.max(1) as usize - 1).min(line_count(t) - 1);
    line_offset(t, line)
}

fn iie(t: &Text, at: usize) -> usize {
    if t.get(at) == Some(&'\n') && at > 0 && t[at - 1] != '\n' {
        return t.prev(at);
    }
    if at >= t.len() && t.last() != Some(&'\n') {
        return t.prev(t.len());
    }
    at
}

fn gee(t: &Text, at: usize) -> usize {
    let clamped = iie(t, at);
    if snap(t, clamped, true) == clamped { clamped } else { at }
}

fn clamp_cursor(cx: &mut Ctx) -> usize {
    let offset = gee(&cx.text, cx.cursor);
    if offset != cx.input.cursor {
        cx.set_offset(offset);
    }
    offset
}

fn first_non_blank(line: &[char]) -> usize {
    let mut index = 0;
    for (i, c) in line.iter().enumerate() {
        index = i;
        if *c != ' ' && *c != '\t' {
            break;
        }
    }
    index
}

fn first_non_blank_in_line(t: &[char], at: usize) -> usize {
    let start = line_start(t, at);
    start + first_non_blank(&t[start..line_end(t, at)])
}

fn line_first_non_blank(t: &[char], line: usize) -> usize {
    let start = line_offset(t, line);
    start + first_non_blank(&t[start..line_end(t, start)])
}

fn line_indent(t: &Text, start: usize, has_after: bool) -> usize {
    let end = line_end(t, start);
    let indent = start + first_non_blank(&t[start..end]);
    if placeholder_starting_at(t, indent).is_none() {
        return indent;
    }
    if indent > start || has_after {
        return start;
    }
    snap_after_image(t, if end > start { t.prev(end) } else { start })
}

fn snap_after_image(t: &[char], at: usize) -> usize {
    let start = snap(t, at, true);
    if start == at {
        return at;
    }
    let end = snap(t, at, false);
    if is_image(&t[start..end]) { end } else { start }
}

fn left(t: &Text, at: usize) -> usize {
    if at == 0 {
        return 0;
    }
    placeholder_ending_at(t, at).map_or_else(|| t.prev(at), |(start, _)| start)
}

fn right(t: &Text, at: usize) -> usize {
    if at >= t.len() {
        return at;
    }
    placeholder_starting_at(t, at).map_or_else(|| t.next(at), |(_, end)| end)
}

fn over_space(t: &[char], at: usize) -> bool {
    t.get(at).is_some_and(|c| is_space(*c))
}

fn chars_on_line(t: &Text, start: usize, count: u32) -> usize {
    let mut at = start;
    for _ in 0..count {
        if at >= t.len() || t[at] == '\n' {
            break;
        }
        at = right(t, at);
    }
    at
}

fn insert_position(t: &Text, cursor: usize, key: char) -> usize {
    match key {
        'I' => first_non_blank_offset(t, cursor),
        'a' if cursor < t.len() && t[cursor] != '\n' => right(t, cursor),
        'A' => line_end(t, cursor),
        _ => cursor,
    }
}

fn first_non_blank_offset(t: &[char], at: usize) -> usize {
    let start = line_start(t, at);
    let end = line_end(t, at);
    start + t[start..end].iter().position(|c| !is_space(*c)).unwrap_or(0)
}

fn last_char_in_line(t: &Text, at: usize) -> usize {
    let start = line_start(t, at);
    let end = line_end(t, at);
    if end > start { t.prev(end) } else { start }
}

fn motion_target(t: &Text, cursor: usize, motion: Motion, count: u32) -> usize {
    match motion {
        Motion::Percent if count != 1 => return cursor,
        Motion::ScreenDown | Motion::ScreenUp => {
            return screen_target(t, &rows(t), cursor, motion == Motion::ScreenDown, count);
        }
        _ => {}
    }
    let mut at = cursor;
    for _ in 0..count {
        let next = motion_step(t, at, motion);
        if next == at {
            break;
        }
        at = next;
    }
    at
}

fn motion_step(t: &Text, at: usize, motion: Motion) -> usize {
    match motion {
        Motion::H => {
            if at == line_start(t, at) { at } else { left(t, at) }
        }
        Motion::L => {
            if at == line_end(t, at) { at } else { right(t, at) }
        }
        Motion::Space => right(t, at),
        Motion::Back => left(t, at),
        Motion::J => down_logical(t, at),
        Motion::K => up_logical(t, at),
        Motion::ScreenDown => screen_target(t, &rows(t), at, true, 1),
        Motion::ScreenUp => screen_target(t, &rows(t), at, false, 1),
        Motion::Word => next_word(t, at),
        Motion::WordBack => prev_word(t, at),
        Motion::WordEnd => word_end(t, at),
        Motion::BigWord => next_big_word(t, at),
        Motion::BigWordBack => prev_big_word(t, at),
        Motion::BigWordEnd => big_word_end(t, at),
        Motion::Zero => line_start(t, at),
        Motion::Caret => first_non_blank_offset(t, at),
        Motion::Dollar => last_char_in_line(t, at),
        Motion::Percent => match_bracket(t, at).unwrap_or(at),
    }
}

fn across_lines(t: &Text, cursor: usize, motion: Motion, count: u32) -> usize {
    let mut at = cursor;
    for _ in 0..count {
        let mut next = motion_step(t, at, motion);
        if t.get(next) == Some(&'\n') && next > 0 && t[next - 1] != '\n' {
            next = if motion == Motion::Back { gee(t, next) } else { motion_step(t, next, motion) };
        }
        if next == at {
            break;
        }
        at = next;
    }
    at
}

fn up_logical(t: &Text, at: usize) -> usize {
    let start = line_start(t, at);
    if start == 0 {
        return 0;
    }
    let previous_end = start - 1;
    let previous_start = line_start(t, previous_end);
    t.snap_down(previous_start + (at - start).min(previous_end - previous_start))
}

fn down_logical(t: &Text, at: usize) -> usize {
    let start = line_start(t, at);
    let end = line_end(t, at);
    if end >= t.len() {
        return t.len();
    }
    let next_start = end + 1;
    let next_end = line_end(t, next_start);
    t.snap_down(next_start + (at - start).min(next_end - next_start))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    Word,
    Space,
    Punct,
    End,
}

fn class_of(grapheme: &[char]) -> Class {
    if grapheme.is_empty() {
        Class::End
    } else if grapheme.iter().all(|c| is_word(*c)) {
        Class::Word
    } else if grapheme.iter().any(|c| is_space(*c)) {
        Class::Space
    } else {
        Class::Punct
    }
}

fn class_at(t: &Text, at: usize) -> Class {
    class_of(t.grapheme(at))
}

fn next_word(t: &Text, at: usize) -> usize {
    if at >= t.len() {
        return at;
    }
    if let Some((_, end)) = placeholder_starting_at(t, at).or_else(|| placeholder_containing(t, at)) {
        let mut offset = end;
        while offset < t.len() && class_at(t, offset) == Class::Space {
            offset = t.next(offset);
        }
        return offset;
    }
    let mut offset = at;
    let class = class_at(t, at);
    if matches!(class, Class::Word | Class::Punct) {
        while offset < t.len() && class_at(t, offset) == class {
            offset = t.next(offset);
        }
    }
    while offset < t.len() && class_at(t, offset) == Class::Space {
        offset = t.next(offset);
    }
    snap(t, offset, false)
}

fn word_end(t: &Text, at: usize) -> usize {
    if at >= t.len() {
        return at;
    }
    if let Some((_, end)) = placeholder_starting_at(t, at).or_else(|| placeholder_containing(t, at)) {
        if at < end - 1 {
            return end - 1;
        }
    }
    let mut offset = t.next(at);
    while offset < t.len() && class_at(t, offset) == Class::Space {
        offset = t.next(offset);
    }
    if offset >= t.len() {
        return t.len();
    }
    let class = class_at(t, offset);
    if matches!(class, Class::Word | Class::Punct) {
        loop {
            let next = t.next(offset);
            if next >= t.len() || class_at(t, next) != class {
                break;
            }
            offset = next;
        }
    }
    placeholder_starting_at(t, offset)
        .or_else(|| placeholder_containing(t, offset))
        .map_or(offset, |(_, end)| end - 1)
}

fn prev_word(t: &Text, at: usize) -> usize {
    if at == 0 {
        return 0;
    }
    if let Some((start, _)) = placeholder_ending_at(t, at).or_else(|| placeholder_containing(t, at)) {
        return start;
    }
    let mut offset = t.prev(at);
    while offset > 0 && class_at(t, offset) == Class::Space {
        offset = t.prev(offset);
    }
    if offset == 0 && class_at(t, 0) == Class::Space {
        return 0;
    }
    let class = class_at(t, offset);
    if matches!(class, Class::Word | Class::Punct) {
        while offset > 0 {
            let previous = t.prev(offset);
            if class_at(t, previous) != class {
                break;
            }
            offset = previous;
        }
    }
    snap(t, offset, true)
}

fn next_big_word(t: &Text, at: usize) -> usize {
    let mut offset = at;
    while !over_space(t, offset) && offset < t.len() {
        offset = right(t, offset);
    }
    while over_space(t, offset) && offset < t.len() {
        offset = right(t, offset);
    }
    offset
}

fn big_word_end(t: &Text, at: usize) -> usize {
    let mut offset = at;
    loop {
        if offset >= t.len() {
            return offset;
        }
        if let Some((_, end)) = placeholder_starting_at(t, offset).or_else(|| placeholder_containing(t, offset)) {
            if offset < end - 1 {
                return end - 1;
            }
        }
        let next = right(t, offset);
        if !over_space(t, offset) && (over_space(t, next) || next >= t.len()) {
            offset = next;
            continue;
        }
        if over_space(t, offset) {
            offset = next_big_word(t, offset);
            if let Some((_, end)) = placeholder_starting_at(t, offset) {
                return end - 1;
            }
        }
        while !over_space(t, right(t, offset)) && offset < t.len() {
            offset = right(t, offset);
        }
        return offset;
    }
}

fn prev_big_word(t: &Text, at: usize) -> usize {
    let mut offset = at;
    if over_space(t, left(t, offset)) {
        offset = left(t, offset);
    }
    while over_space(t, offset) && offset > 0 {
        offset = left(t, offset);
    }
    if !over_space(t, offset) {
        while !over_space(t, left(t, offset)) && offset > 0 {
            offset = left(t, offset);
        }
    }
    offset
}

fn find_character(t: &Text, at: usize, ch: char, find: char, count: u32) -> Option<usize> {
    let till = matches!(find, 't' | 'T');
    let matches = |offset: usize| t.grapheme(offset) == [ch];
    let mut seen = 0;
    if matches!(find, 'f' | 't') {
        let end = line_end(t, at);
        let mut offset = t.next(at);
        while offset < end {
            if matches(offset) {
                seen += 1;
                if seen == count {
                    return Some(if till { at.max(t.prev(offset)) } else { offset });
                }
            }
            offset = t.next(offset);
        }
    } else {
        let start = line_start(t, at);
        if at <= start {
            return None;
        }
        let mut offset = t.prev(at);
        loop {
            if matches(offset) {
                seen += 1;
                if seen == count {
                    return Some(if till { at.min(t.next(offset)) } else { offset });
                }
            }
            if offset <= start {
                break;
            }
            offset = t.prev(offset);
        }
    }
    None
}

fn match_bracket(t: &[char], at: usize) -> Option<usize> {
    let blank = blank_placeholders(t);
    let end = line_end(&blank, at);
    let bracket = (at..end).find(|&i| matches!(blank[i], '(' | ')' | '[' | ']' | '{' | '}'))?;
    let (open, close) = match blank[bracket] {
        '(' | ')' => ('(', ')'),
        '[' | ']' => ('[', ']'),
        _ => ('{', '}'),
    };
    let (start, stop) = pair_object(&blank, bracket, open, close, false)?;
    Some(if start == bracket { stop - 1 } else { start })
}

fn text_object(t: &Text, at: usize, obj: char, inner: bool) -> Option<(usize, usize)> {
    match obj {
        'w' => word_object(t, at, inner, false),
        'W' => word_object(t, at, inner, true),
        '"' | '\'' | '`' => quote_object(t, at, obj, inner),
        '(' | ')' | 'b' => pair_object(t, at, '(', ')', inner),
        '[' | ']' => pair_object(t, at, '[', ']', inner),
        '{' | '}' | 'B' => pair_object(t, at, '{', '}', inner),
        '<' | '>' => pair_object(t, at, '<', '>', inner),
        _ => None,
    }
}

fn word_object(t: &Text, at: usize, inner: bool, big: bool) -> Option<(usize, usize)> {
    if t.is_empty() {
        return None;
    }
    let in_word = |offset: usize| {
        let class = class_at(t, offset);
        if big { class != Class::Space } else { class == Class::Word }
    };
    let at = t.snap_down(at.min(t.len() - 1));
    let (mut start, mut end) = (at, at);
    let class = class_at(t, at);
    let extend = |start: &mut usize, end: &mut usize, member: &dyn Fn(usize) -> bool| {
        while *start > 0 && member(t.prev(*start)) {
            *start = t.prev(*start);
        }
        while *end < t.len() && member(*end) {
            *end = t.next(*end);
        }
    };
    if in_word(at) {
        extend(&mut start, &mut end, &in_word);
    } else if class == Class::Space {
        extend(&mut start, &mut end, &|offset| class_at(t, offset) == Class::Space);
        return Some((start, end));
    } else if class == Class::Punct {
        extend(&mut start, &mut end, &|offset| class_at(t, offset) == Class::Punct);
    }
    if !inner {
        if end < t.len() && class_at(t, end) == Class::Space {
            while end < t.len() && class_at(t, end) == Class::Space {
                end = t.next(end);
            }
        } else {
            while start > 0 && class_at(t, t.prev(start)) == Class::Space {
                start = t.prev(start);
            }
        }
    }
    Some((start, end))
}

fn quote_object(t: &[char], at: usize, quote: char, inner: bool) -> Option<(usize, usize)> {
    let start = last_index_of(t, '\n', at.saturating_sub(1)).map_or(0, |i| i + 1);
    let end = index_of(t, '\n', at).unwrap_or(t.len());
    if start > at {
        return None;
    }
    let column = at - start;
    let quotes: Vec<usize> = (start..end).filter(|i| t[*i] == quote).map(|i| i - start).collect();
    for pair in quotes.chunks_exact(2) {
        let (open, close) = (pair[0], pair[1]);
        if open <= column && column <= close {
            return Some(if inner {
                (start + open + 1, start + close)
            } else {
                (start + open, start + close + 1)
            });
        }
    }
    None
}

fn pair_object(t: &[char], at: usize, open: char, close: char, inner: bool) -> Option<(usize, usize)> {
    let mut depth = 0usize;
    let mut found = None;
    for i in (0..=at.min(t.len().checked_sub(1)?)).rev() {
        if t[i] == close && i != at {
            depth += 1;
        } else if t[i] == open {
            if depth == 0 {
                found = Some(i);
                break;
            }
            depth -= 1;
        }
    }
    let first = found?;
    depth = 0;
    let mut last = None;
    for (i, c) in t.iter().enumerate().skip(first + 1) {
        if *c == open {
            depth += 1;
        } else if *c == close {
            if depth == 0 {
                last = Some(i);
                break;
            }
            depth -= 1;
        }
    }
    let last = last?;
    Some(if inner { (first + 1, last) } else { (first, last + 1) })
}

fn motion_range(t: &Text, cursor: usize, target: usize, motion: Motion, op: Op, count: u32) -> (usize, usize, bool) {
    let mut from = cursor.min(target);
    let mut to = cursor.max(target);
    let mut linewise = false;
    let change_word = op == Op::Change && matches!(motion, Motion::Word | Motion::BigWord);
    let on_blank = matches!(t.get(cursor), Some(' ' | '\t' | '\n')) && snap(t, cursor, true) == cursor;
    let next = |at: usize| if motion == Motion::Word { next_word(t, at) } else { next_big_word(t, at) };
    if change_word && on_blank {
        let mut at = cursor;
        for _ in 1..count {
            let step = next(at);
            if step == at {
                break;
            }
            at = step;
        }
        to = to.min(line_end(t, at));
        if to > from && t[to - 1] == '\n' {
            to -= 1;
            let start = line_start(t, cursor);
            if t[start..from].iter().all(|c| matches!(c, ' ' | '\t')) {
                from = start;
                linewise = true;
            }
        }
    } else if change_word {
        let mut at = cursor;
        for _ in 1..count {
            at = next(at);
        }
        let mut end = if motion == Motion::Word { word_end(t, at) } else { big_word_end(t, at) };
        let after = t.next(at);
        if (after >= t.len() || is_space(t[after]) || next(at) == after)
            && !t.get(cursor).is_some_and(|c| is_space(*c))
            && !t.get(at).is_some_and(|c| is_space(*c))
        {
            end = at;
        }
        to = t.next(end);
    } else if motion.inclusive() && (motion == Motion::Percent || cursor <= target) && t.get(to) != Some(&'\n') {
        to = t.next(to);
    }
    if motion == Motion::Space && to > from && t[to - 1] == '\n' {
        let start = line_start(t, from);
        linewise = t[start..from].iter().all(|c| matches!(c, ' ' | '\t'));
        if linewise {
            from = start;
        }
        if !(linewise && op != Op::Change) {
            to -= 1;
        }
    }
    (snap(t, from, true), snap(t, to, false), linewise)
}

fn visual_range(t: &Text, anchor: usize, cursor: usize, linewise: bool) -> (usize, usize) {
    let low = anchor.min(cursor).min(t.len());
    let high = anchor.max(cursor).min(t.len());
    if !linewise {
        return (low, t.next(high));
    }
    (line_start(t, low), index_of(t, '\n', high).map_or(t.len(), |i| i + 1))
}

fn span_of(t: &Text, from: usize, to: usize, linewise: bool) -> usize {
    if !linewise {
        return t.graphemes_between(from, to);
    }
    let selected = &t[from..to];
    let newlines = selected.iter().filter(|c| **c == '\n').count();
    if selected.last() == Some(&'\n') { newlines } else { newlines + 1 }
}

fn span_range(t: &Text, cursor: usize, span: usize, linewise: bool) -> (usize, usize) {
    if linewise {
        let start = line_start(t, cursor);
        let mut end = start;
        for _ in 0..span {
            match index_of(t, '\n', end) {
                Some(newline) => end = newline + 1,
                None => {
                    end = t.len();
                    break;
                }
            }
        }
        return (start, end);
    }
    let mut end = cursor;
    for _ in 0..span {
        if end >= t.len() {
            break;
        }
        end = t.next(end);
    }
    (cursor, end)
}

fn replace_range(cx: &mut Ctx, with: char, from: usize, to: usize) {
    let mut replaced = Vec::with_capacity(to - from);
    let mut at = from;
    while at < to {
        replaced.push(if cx.text[at] == '\n' { '\n' } else { with });
        at = cx.text.next(at).min(to);
    }
    splice_keeping_cursor(cx, from, to, &replaced);
}

fn case_range(cx: &mut Ctx, case: CaseOp, from: usize, to: usize) {
    let mut cased = Vec::with_capacity(to - from);
    let mut at = from;
    while at < to {
        let next = cx.text.next(at).min(to);
        push_case(&cx.text[at..next], case, &mut cased);
        at = next;
    }
    splice_keeping_cursor(cx, from, to, &cased);
}

fn splice_keeping_cursor(cx: &mut Ctx, from: usize, to: usize, with: &[char]) {
    let old: Vec<char> = cx.text.to_vec();
    cx.splice(from, to, with);
    let clamped = iie(&cx.text, from);
    cx.set_offset(if snap(&old, clamped, true) == clamped { clamped } else { from });
}

fn push_case(grapheme: &[char], case: CaseOp, out: &mut Vec<char>) {
    let upper = || grapheme.iter().flat_map(|c| c.to_uppercase());
    let lower = || grapheme.iter().flat_map(|c| c.to_lowercase());
    match case {
        CaseOp::Upper => out.extend(upper()),
        CaseOp::Lower => out.extend(lower()),
        CaseOp::Toggle if upper().eq(grapheme.iter().copied()) => out.extend(lower()),
        CaseOp::Toggle => out.extend(upper()),
    }
}

fn indent_lines(cx: &mut Ctx, first: usize, last: usize, dir: char) {
    for line in (first..=last).rev() {
        let start = line_offset(&cx.text, line);
        let end = line_end(&cx.text, start);
        let text = &cx.text[start..end];
        if text.is_empty() {
            continue;
        }
        if dir == '>' {
            cx.splice(start, start, &[' ', ' ']);
            continue;
        }
        let remove = if text.starts_with(&[' ', ' ']) {
            2
        } else if text[0] == '\t' {
            1
        } else {
            text.iter().take(2).take_while(|c| is_space(**c)).count()
        };
        if remove > 0 {
            cx.splice(start, start + remove, &[]);
        }
    }
}

fn grapheme_cells(t: &Text, at: usize, column: usize) -> usize {
    if t[at] == '\t' {
        TAB_WIDTH - column % TAB_WIDTH
    } else {
        t.cells(at)
    }
}

fn width_between(t: &Text, start: usize, end: usize) -> usize {
    let mut width = 0;
    let mut at = start;
    while at < end {
        width += grapheme_cells(t, at, width);
        at = t.next(at);
    }
    width
}

fn cursor_column(t: &Text, cursor: usize, wanted: Option<&Wanted>, text: &str) -> usize {
    if let Some(wanted) = wanted.filter(|w| w.offset == cursor && w.text == text) {
        return wanted.column;
    }
    let column = width_between(t, line_start(t, cursor), cursor);
    if t.get(cursor) == Some(&'\t') { column + grapheme_cells(t, cursor, column) - 1 } else { column }
}

fn column_offset(t: &Text, start: usize, end: usize, column: usize) -> usize {
    let mut width = 0;
    let mut at = start;
    while at < end {
        width += grapheme_cells(t, at, width);
        if width > column {
            return at;
        }
        at = t.next(at);
    }
    end
}

fn snap_target(t: &Text, at: usize, row: usize) -> usize {
    let starting = |offset: usize| placeholder_starting_at(t, snap(t, offset, true));
    let mut found = starting(at);
    let mut offset = at;
    while let Some((start, _)) = found {
        if start <= row {
            break;
        }
        offset = t.prev(start);
        found = starting(offset);
    }
    let Some((_, mut end)) = found else { return offset };
    while let Some((_, next)) = starting(end) {
        end = next;
    }
    end
}

fn logical_line(cx: &Ctx, down: bool, count: u32) -> (Option<usize>, usize) {
    let t = &cx.text;
    let origin = line_start(t, cx.cursor);
    let column = cursor_column(t, cx.cursor, cx.wanted.as_ref(), &cx.input.text);
    let mut line = origin;
    for _ in 0..count {
        if down {
            match index_of(t, '\n', line) {
                Some(newline) => line = newline + 1,
                None => break,
            }
        } else if line == 0 {
            break;
        } else {
            line = if line == 1 { 0 } else { last_index_of(t, '\n', line - 2).map_or(0, |i| i + 1) };
        }
    }
    if line == origin {
        return (None, column);
    }
    let offset = column_offset(t, line, line_end(t, line), column);
    (Some(snap_target(t, offset, line)), column)
}

struct Row {
    start: usize,
    end: usize,
    first: bool,
    newline_after: bool,
}

impl Row {
    fn display_start(&self, t: &[char]) -> usize {
        if self.first {
            return self.start;
        }
        (self.start..self.end).find(|&i| !is_space(t[i])).unwrap_or(self.end)
    }
}

fn rows(t: &Text) -> Vec<Row> {
    let mut rows = Vec::new();
    let mut ranges = Vec::new();
    let mut start = 0;
    loop {
        let end = line_end(t, start);
        match t.wrap {
            Some(columns) => wrap_line(t, start, end, columns.max(1), &mut ranges),
            None => ranges.push(start..end),
        }
        let last = ranges.len() - 1;
        rows.extend(ranges.drain(..).enumerate().map(|(index, range)| Row {
            start: range.start,
            end: range.end,
            first: index == 0,
            newline_after: index == last && end < t.len(),
        }));
        if end >= t.len() {
            return rows;
        }
        start = end + 1;
    }
}

pub(super) fn wrapped(text: &str, width: usize) -> (Text, Vec<Range<usize>>) {
    let t = Text::new(text, Some(width.max(1)));
    let ranges = rows(&t).into_iter().map(|row| row.start..row.end).collect();
    (t, ranges)
}

pub(crate) fn wrap_rows(text: &str, width: usize) -> Vec<Range<usize>> {
    wrapped(text, width).1
}

pub(super) fn normal_cursor(input: &InputState) -> usize {
    let text = Text::new(&input.text, None);
    snap(&text, gee(&text, text.snap_down(input.cursor)), true)
}

struct NfcEdit {
    old: Range<usize>,
    new: Range<usize>,
}

// Both endpoints are monotone within each list. A paste touched by an edit
// disappears; a history region survives unless one edit covered it entirely.
fn remap_ranges<T>(ranges: &mut Vec<T>, edits: &[NfcEdit], history: bool, bounds: impl Fn(&mut T) -> (&mut usize, &mut usize)) {
    let mut left = 0;
    let mut right = 0;
    let shifted = |pos: usize, count: usize| {
        if count == 0 { pos } else { edits[count - 1].new.end + (pos - edits[count - 1].old.end) }
    };
    ranges.retain_mut(|range| {
        let (start, end) = bounds(range);
        while left < edits.len() && edits[left].old.end <= *start {
            left += 1;
        }
        if history && *start == *end && left > 0 && edits[left - 1].old.end == *start {
            return false;
        }
        let first = edits.get(left);
        if let Some(edit) = first {
            let covered = edit.old.start <= *start && *end <= edit.old.end;
            let overlaps = edit.old.start < *end;
            if (history && covered) || (!history && overlaps) {
                return false;
            }
        }
        while right < edits.len() && edits[right].old.end <= *end {
            right += 1;
        }
        *start = match first {
            Some(e) if e.old.start < *start => e.new.start,
            _ => shifted(*start, left),
        };
        *end = match edits.get(right) {
            Some(e) if e.old.start < *end => e.new.end,
            _ => shifted(*end, right),
        };
        true
    });
}

pub(super) fn normalize_input(input: &mut InputState) -> bool {
    if input.text.is_ascii() {
        return false;
    }
    let len = input.text.chars().count();
    input.cursor = input.cursor.min(len);
    let tracked = !input.pastes.is_empty() || !input.unresolved_history.is_empty();
    if !tracked && (input.cursor == len || input.cursor == 0) {
        let normalized = nfc(&input.text);
        if normalized == input.text {
            return false;
        }
        if input.cursor == len {
            input.cursor = normalized.chars().count();
        }
        input.text = normalized;
        input.row_goal = None;
        return true;
    }

    let chars = input.chars();
    let mut edits = Vec::new();
    let mut out = String::new();
    let mut copied = 0;
    let mut written = 0;
    let mut cursor = input.cursor;
    let mut at = 0;
    while at < len {
        if chars[at].is_ascii() && chars.get(at + 1).is_none_or(char::is_ascii) {
            at += 1;
            continue;
        }
        // Include the ASCII starter before each run of non-ASCII scalars.
        let start = at;
        at += 1;
        while at < len && !chars[at].is_ascii() {
            at += 1;
        }
        let old = &chars[start..at];
        let normalized = nfc(&old.iter().collect::<String>());
        if normalized.chars().eq(old.iter().copied()) {
            continue;
        }
        let new_start = written + (start - copied);
        let new_len = normalized.chars().count();
        if input.cursor >= at {
            cursor = new_start + new_len + (input.cursor - at);
        } else if input.cursor > start {
            let head: String = chars[start..input.cursor].iter().collect();
            cursor = new_start + nfc(&head).chars().count().min(new_len);
        }
        if tracked {
            let prefix = old.iter().copied().zip(normalized.chars()).take_while(|(a, b)| a == b).count();
            let suffix = old[prefix..].iter().rev().copied().zip(normalized.chars().rev())
                .take(new_len - prefix).take_while(|(a, b)| a == b).count();
            edits.push(NfcEdit { old: start + prefix..at - suffix, new: new_start + prefix..new_start + new_len - suffix });
        }
        out.extend(&chars[copied..start]);
        out.push_str(&normalized);
        copied = at;
        written = new_start + new_len;
    }
    if copied == 0 {
        return false;
    }
    out.extend(&chars[copied..]);
    remap_ranges(&mut input.pastes, &edits, false, |p| (&mut p.start, &mut p.end));
    remap_ranges(&mut input.unresolved_history, &edits, true, |r| (&mut r.start, &mut r.end));
    input.text = out;
    input.cursor = cursor;
    input.row_goal = None;
    true
}

fn wrap_line(t: &Text, start: usize, end: usize, columns: usize, rows: &mut Vec<Range<usize>>) {
    let first = rows.len();
    rows.push(start..start);
    let mut word_start = start;
    loop {
        let word_end = index_of(&t[..end], ' ', word_start).unwrap_or(end);
        let mut row_width = t.range_width(rows[rows.len() - 1].clone());
        if word_start > start {
            let separator = word_start - 1;
            if row_width >= columns {
                rows.push(separator..separator);
                row_width = 0;
            }
            last_row(rows).end = word_start;
            row_width += 1;
        }
        let width = t.range_width(word_start..word_end);
        if width > columns {
            let (width, columns_i, used) = (width as isize, columns as isize, row_width as isize);
            let breaks_here = 1 + (width - (columns_i - used) - 1).div_euclid(columns_i);
            let breaks_next = (width - 1).div_euclid(columns_i);
            if breaks_next < breaks_here {
                rows.push(word_start..word_start);
            }
            wrap_word(t, word_start..word_end, columns, rows, first);
        } else {
            if row_width + width > columns && row_width > 0 && width > 0 {
                rows.push(word_start..word_start);
            }
            last_row(rows).end = word_end;
        }
        if word_end >= end {
            return;
        }
        word_start = word_end + 1;
    }
}

fn wrap_word(t: &Text, word: Range<usize>, columns: usize, rows: &mut Vec<Range<usize>>, first: usize) {
    let mut visible = t.range_width(rows[rows.len() - 1].clone());
    let mut at = word.start;
    while at < word.end {
        let next = t.next(at).min(word.end);
        let cells = t.cells(at);
        if visible + cells <= columns {
            last_row(rows).end = next;
        } else {
            rows.push(at..next);
            visible = 0;
        }
        visible += cells;
        if visible == columns && next < word.end {
            rows.push(next..next);
            visible = 0;
        }
        at = next;
    }
    if visible == 0 && !rows[rows.len() - 1].is_empty() && rows.len() - first > 1 {
        let tail = rows.pop().map_or(0, |row| row.end);
        last_row(rows).end = tail;
    }
}

fn last_row(rows: &mut [Range<usize>]) -> &mut Range<usize> {
    let last = rows.len() - 1;
    &mut rows[last]
}

fn row_position(t: &Text, rows: &[Row], at: usize) -> (usize, usize) {
    for (index, row) in rows.iter().enumerate() {
        if at >= row.start && rows.get(index + 1).is_none_or(|next| at < next.start) {
            let at = at.min(row.end);
            let shown = row.display_start(t);
            let column = if at < shown { 0 } else { t.range_width(shown..at) };
            return (index, column);
        }
    }
    let last = rows.len() - 1;
    (last, t.range_width(rows[last].start..rows[last].end))
}

fn row_offset(t: &Text, rows: &[Row], index: usize, column: usize) -> usize {
    let row = &rows[index.min(rows.len() - 1)];
    if row.start == row.end && row.newline_after {
        return row.start;
    }
    let column = column + (row.display_start(t) - row.start);
    let mut width = 0;
    let mut offset = row.start;
    let mut at = row.start;
    while at < row.end && column > 0 {
        let next = t.next(at).min(row.end);
        width += t.range_width(at..next);
        if width > column {
            break;
        }
        offset = next;
        at = next;
    }
    t.snap_down(offset)
}

fn screen_target(t: &Text, rows: &[Row], cursor: usize, down: bool, count: u32) -> usize {
    let mut at = cursor;
    for _ in 0..count {
        let (index, column) = row_position(t, rows, at);
        let target = if down {
            if index + 1 >= rows.len() {
                break;
            }
            index + 1
        } else {
            if index == 0 {
                break;
            }
            index - 1
        };
        let row = &rows[target];
        let width = t.range_width(row.display_start(t)..row.end);
        let next = row_offset(t, rows, target, column.min(width));
        if next == at {
            break;
        }
        at = next;
    }
    at
}

fn screen_line(cx: &Ctx, down: bool, count: u32) -> (usize, Option<usize>) {
    let t = &cx.text;
    let rows = rows(t);
    let target = screen_target(t, &rows, cx.cursor, down, count);
    if target == cx.cursor {
        return (target, None);
    }
    let from = &rows[row_position(t, &rows, cx.cursor).0];
    let to = &rows[row_position(t, &rows, target).0];
    if !from.first || !to.first {
        return (target, None);
    }
    let column = cursor_column(t, cx.cursor, cx.wanted.as_ref(), &cx.input.text);
    let x = column_offset(t, to.start, to.end, column);
    let h = snap_target(t, x, to.start);
    let short = !to.newline_after && to.end < t.len();
    (if h == to.end && short { t.prev(to.end) } else { h }, Some(column))
}

fn start_of_last_line(t: &Text, cursor: usize) -> usize {
    if let Some(newline) = t.iter().rposition(|c| *c == '\n') {
        return newline + 1;
    }
    let rows = rows(t);
    let (index, column) = row_position(t, &rows, cursor);
    row_offset(t, &rows, if column == 0 && index > 0 { index - 1 } else { index }, 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(vim: &mut Vim, input: &mut InputState, c: char, now: Instant) {
        if vim.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE), input, now) == VimOutcome::Editor {
            input.insert(c);
        }
    }

    #[test]
    fn an_insert_remap_typed_in_time_leaves_insert() {
        let remaps = serde_json::json!({"jj": "<Esc>", "jkl": "<Esc>", "kk": "dd"});
        let start = Instant::now();
        let mut vim = Vim::new();
        vim.set_insert_remaps(Some(&remaps));
        let mut input = InputState::new();
        for c in "hij".chars() {
            typed(&mut vim, &mut input, c, start);
        }
        typed(&mut vim, &mut input, 'j', start + Duration::from_millis(200));
        assert_eq!(input.text, "hi");
        assert_eq!(vim.mode(), VimMode::Normal);

        let mut vim = Vim::new();
        vim.set_insert_remaps(Some(&remaps));
        let mut input = InputState::new();
        typed(&mut vim, &mut input, 'j', start);
        typed(&mut vim, &mut input, 'j', start + REMAP_TIMEOUT + Duration::from_millis(1));
        for c in "kk".chars() {
            typed(&mut vim, &mut input, c, start + REMAP_TIMEOUT * 2);
        }
        assert_eq!(input.text, "jjkk");
        assert_eq!(vim.mode(), VimMode::Insert);
    }

    #[test]
    fn normalization_preserves_cursor_and_ranges_across_changed_runs() {
        for (before, after) in [(0, 0), (1, 1), (2, 1), (3, 3), (4, 4), (5, 4)] {
            let mut input = InputState::new();
            input.set("e\u{301}\u{958}o\u{308}".into());
            input.cursor = before;
            assert!(normalize_input(&mut input));
            assert_eq!((input.text.as_str(), input.cursor), ("é\u{915}\u{93c}ö", after));
            assert!(!normalize_input(&mut input));
        }

        let mut id = 0;
        let mut input = InputState::new();
        input.paste("a\nb\nc\nd", &mut id);
        let start = input.cursor;
        let text = "e\u{301}".repeat(512);
        input.paste(&text, &mut id);
        input.paste(&text, &mut id);
        input.paste("w\nx\ny\nz", &mut id);
        let label_end = input.cursor;
        input.insert_str(" x\u{301}");
        input.unresolved_history.push(super::super::UnresolvedHistory {
            start: start + 1, end: label_end, contents: Value::Null,
        });
        let before = input.clone();
        let mut vim = Vim::new();
        assert!(normalize_input(&mut input));
        assert_eq!(input.resolved_text(), format!("a\nb\nc\nd{}w\nx\ny\nz x\u{301}", "é".repeat(512)));
        assert_eq!(input.pastes[1].start, start + 512);
        let region = &input.unresolved_history[0];
        assert_eq!((region.start, region.end), (start, label_end - 512));
        let now = Instant::now();
        vim.observe_edit(before, &input, now);
        assert!(vim.undo(&mut input, now + Duration::from_secs(2)));
        assert_eq!(input.pastes[1].start, start + 1024);
    }

    #[test]
    fn undo_after_deleting_a_paste_keeps_the_text_typed_after_it() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let mut vim = Vim::new();
        let mut input = InputState::new();
        let type_at = |vim: &mut Vim, input: &mut InputState, text: &str, from: u64| {
            for (step, c) in text.chars().enumerate() {
                let before = input.clone();
                input.insert(c);
                vim.observe_key_edit(before, input, at(from + step as u64 * 30));
            }
        };
        type_at(&mut vim, &mut input, "[[sel]] look ", 0);
        let before = input.clone();
        let mut paste_id = 0;
        let pasted: Vec<String> = (1..=12).map(|n| format!("line {n}")).collect();
        input.paste(&pasted.join("\n"), &mut paste_id);
        vim.observe_edit(before, &input, at(450));
        type_at(&mut vim, &mut input, " after", 1250);
        for _ in 0..6 {
            input.left();
        }
        let before = input.clone();
        input.backspace();
        assert_eq!(input.text, "[[sel]] look  after");
        vim.observe_key_edit(before, &input, at(1500));
        assert!(vim.undo(&mut input, at(2100)));
        assert_eq!(input.text, "[[sel]] look [Pasted text #1 +11 lines] after");
        assert!(vim.undo(&mut input, at(2200)));
        assert_eq!(input.text, "[[sel]] look [Pasted text #1 +11 lines]");
    }

    #[test]
    fn a_delete_continuing_a_delete_coalesces_with_it() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let mut vim = Vim::new();
        let mut input = InputState::new();
        input.set("one two three".to_string());
        vim.observe_edit(InputState::new(), &input, at(0));
        let before = input.clone();
        input.set("one two ".to_string());
        vim.observe_key_edit(before, &input, at(100));
        let before = input.clone();
        input.set("one ".to_string());
        vim.observe_key_edit(before, &input, at(200));
        assert!(vim.undo(&mut input, at(300)));
        assert_eq!(input.text, "one two three");
    }
}
