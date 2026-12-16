use std::borrow::Cow;
use std::collections::HashMap;
use std::hash::Hash;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Equal,
    Added,
    Removed,
}

#[derive(Clone, Copy, Default)]
pub struct Limits {
    pub max_edit_length: Option<usize>,
    pub timeout: Option<Duration>,
}

#[derive(Clone, Copy, Default)]
pub struct Search {
    pub max_search_steps: Option<u64>,
    pub skips_search_of_unshared: bool,
}

pub const TOOL_RESULT_SEARCH: Search = Search { max_search_steps: Some(268_435_456), skips_search_of_unshared: true };

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hunk {
    pub old_start: usize,
    pub old_lines: usize,
    pub new_start: usize,
    pub new_lines: usize,
    pub lines: Vec<String>,
}

const NO_NEWLINE: &str = "\\ No newline at end of file";
const SLOT_COST: f64 = 0.035;
const STEP_FLOOR: f64 = 10_000.0;
const STEPS_PER_MS: f64 = 30_000.0;
const BIT_CAP: isize = 134_217_728;
const NATIVE_LINES: usize = 65_536;
const CHUNK: usize = 128;
const UNBOUNDED: isize = isize::MAX;

pub fn diff_arrays<T: Clone + Eq + Hash>(old: &[T], new: &[T]) -> Vec<(Op, usize)> {
    let start = Instant::now();
    arrays_with(old, new, &|| start.elapsed().as_secs_f64() * 1000.0, BIT_CAP)
}

fn arrays_with<T: Clone + Eq + Hash>(old: &[T], new: &[T], clock: &dyn Fn() -> f64, cap: isize) -> Vec<(Op, usize)> {
    let mut work = Work { old: Cow::Borrowed(old), new: Cow::Borrowed(new), ids: None };
    let matches = search(&mut work, &Options::new(Limits::default(), Search::default()), 0, &mut |_| false, clock, cap)
        .expect("a search without limits always finishes");
    changes(&matches)
}

pub fn structured_patch(old: &str, new: &str, context: usize, limits: Limits) -> Option<Vec<Hunk>> {
    structured_patch_with(old, new, context, limits, Search::default())
}

pub fn structured_patch_with(old: &str, new: &str, context: usize, limits: Limits, search: Search) -> Option<Vec<Hunk>> {
    let options = Options::new(limits, search);
    if let Some(budget) = native_budget(old, new, &options) {
        let hunks = native_patch(old, new, context, budget);
        if hunks.is_some() || limits.max_edit_length == Some(budget) {
            return hunks;
        }
    }
    let start = Instant::now();
    fallback_patch(old, new, context, &options, &|| start.elapsed().as_secs_f64() * 1000.0, BIT_CAP)
}

pub fn diff_lines(old: &str, new: &str, limits: Limits, search: Search) -> Option<Vec<(Op, usize)>> {
    let options = Options::new(limits, search);
    if let Some(budget) = native_budget(old, new, &options) {
        let (old_tokens, new_tokens) = (line_split(old), line_split(new));
        let runs = diff(&old_tokens, &new_tokens, Limits { max_edit_length: Some(budget), timeout: None });
        if runs.is_some() || limits.max_edit_length == Some(budget) {
            return runs;
        }
    }
    let start = Instant::now();
    fallback_lines(old, new, &options, &|| start.elapsed().as_secs_f64() * 1000.0, BIT_CAP)
}

#[derive(Clone, Copy)]
struct Options {
    max_edit_length: f64,
    timeout: Option<f64>,
    max_search_steps: Option<f64>,
    skips_unshared: bool,
}

impl Options {
    fn new(limits: Limits, search: Search) -> Self {
        Self {
            max_edit_length: limits.max_edit_length.map_or(f64::INFINITY, |limit| limit as f64),
            timeout: limits.timeout.map(|timeout| timeout.as_secs_f64() * 1000.0),
            max_search_steps: search.max_search_steps.map(|steps| steps as f64),
            skips_unshared: search.skips_search_of_unshared,
        }
    }

    fn steps(&self) -> f64 {
        self.max_search_steps.unwrap_or(f64::INFINITY)
    }

    fn cost_budget(&self) -> f64 {
        match self.max_search_steps {
            None => (self.timeout.unwrap_or(f64::INFINITY) + 1.0) * 1e6,
            Some(_) => f64::INFINITY,
        }
    }

    fn fits(&self, edits: usize, lines: usize) -> bool {
        let edits = edits as f64;
        edits <= self.max_edit_length
            && self.timeout.is_none_or(|timeout| timeout >= 0.0)
            && search_steps(edits) <= self.steps()
            && search_cost(edits, lines as f64) <= self.cost_budget()
    }
}

fn search_steps(edits: f64) -> f64 {
    edits * (edits + 3.0) / 2.0
}

fn search_cost(edits: f64, lines: f64) -> f64 {
    let triangle = edits * (edits + 1.0) / 2.0;
    let squares = triangle * (2.0 * edits + 1.0) / 3.0;
    edits * 80.0 + triangle / 2.0 * 145.0 + squares / 2.0 * SLOT_COST + 2.0 * edits * lines * 3.0
}

fn round_cost(round: isize, slot_limit: isize, matched: isize, first_slot: isize) -> f64 {
    let slots = (round - 1).min(slot_limit) - first_slot + 1;
    let paired = slots.min((round >> 1) - first_slot).max(0);
    (if paired > 0 { 80.0 } else { 0.0 })
        + paired as f64 * (115.0 + SLOT_COST * slots as f64)
        + (slots - paired) as f64 * 30.0
        + matched as f64 * 3.0
}

fn units(text: &str) -> usize {
    crate::tools::file_io::utf16_units(text)
}

fn newlines(text: &str) -> usize {
    memchr::memchr_iter(b'\n', text.as_bytes()).count()
}

/// `split_inclusive('\n').collect()`, split at SIMD-found line breaks.
fn line_split(text: &str) -> Vec<&str> {
    let mut lines = Vec::with_capacity(line_tokens(text));
    let mut from = 0;
    for at in memchr::memchr_iter(b'\n', text.as_bytes()) {
        lines.push(&text[from..=at]);
        from = at + 1;
    }
    if from < text.len() {
        lines.push(&text[from..]);
    }
    lines
}

// `split_inclusive('\n').count()`: one per line break, plus an unterminated tail.
fn line_tokens(text: &str) -> usize {
    newlines(text) + usize::from(!text.is_empty() && !text.ends_with('\n'))
}

fn native_budget(old: &str, new: &str, options: &Options) -> Option<usize> {
    let shorter = if units(old) < units(new) { old } else { new };
    budget_for(line_tokens(shorter).min(NATIVE_LINES + 1), options)
}

fn budget_for(lines: usize, options: &Options) -> Option<usize> {
    if lines > NATIVE_LINES {
        return None;
    }
    let mut budget = 0;
    let mut step = NATIVE_LINES;
    while step >= 1 {
        let edits = budget + step;
        if lines + edits <= NATIVE_LINES && options.fits(edits, lines) {
            budget = edits;
        }
        step /= 2;
    }
    Some(budget)
}

fn native_patch(old: &str, new: &str, context: usize, max_edit_length: usize) -> Option<Vec<Hunk>> {
    let (old, new) = (line_split(old), line_split(new));
    let mut parts = line_runs(&old, &new, Limits { max_edit_length: Some(max_edit_length), timeout: None })?;
    parts.push((Op::Equal, &[]));
    let mut hunks = Vec::new();
    let mut lines: Vec<String> = Vec::new();
    let (mut old_line, mut new_line) = (1, 1);
    // Where the open hunk starts on each side; 0 while none is open.
    let (mut old_start, mut new_start) = (0, 0);
    for (index, &(op, part)) in parts.iter().enumerate() {
        if op != Op::Equal {
            if old_start == 0 {
                old_start = old_line;
                new_start = new_line;
                if index > 0 {
                    let previous = parts[index - 1].1;
                    let lead = &previous[previous.len().saturating_sub(context)..];
                    push_lines(&mut lines, ' ', lead);
                    old_start -= lead.len();
                    new_start -= lead.len();
                }
            }
            if op == Op::Added {
                push_lines(&mut lines, '+', part);
                new_line += part.len();
            } else {
                push_lines(&mut lines, '-', part);
                old_line += part.len();
            }
            continue;
        }
        if old_start != 0 {
            if part.len() <= context * 2 && index + 2 < parts.len() {
                push_lines(&mut lines, ' ', part);
            } else {
                let kept = part.len().min(context);
                push_lines(&mut lines, ' ', &part[..kept]);
                hunks.push(Hunk {
                    old_start,
                    old_lines: old_line - old_start + kept,
                    new_start,
                    new_lines: new_line - new_start + kept,
                    lines: std::mem::take(&mut lines),
                });
                old_start = 0;
                new_start = 0;
            }
        }
        old_line += part.len();
        new_line += part.len();
    }
    Some(hunks)
}

fn push_lines(lines: &mut Vec<String>, sign: char, part: &[&str]) {
    for line in part {
        match line.strip_suffix('\n') {
            Some(text) => lines.push(format!("{sign}{text}")),
            None => {
                lines.push(format!("{sign}{line}"));
                lines.push(NO_NEWLINE.to_string());
            }
        }
    }
}

fn line_runs<'t, 's>(old: &'t [&'s str], new: &'t [&'s str], limits: Limits) -> Option<Vec<(Op, &'t [&'s str])>> {
    let (mut at_old, mut at_new) = (0, 0);
    let runs = diff(old, new, limits)?
        .into_iter()
        .map(|(op, count)| {
            let run = if op == Op::Removed { &old[at_old..at_old + count] } else { &new[at_new..at_new + count] };
            if op != Op::Added {
                at_old += count;
            }
            if op != Op::Removed {
                at_new += count;
            }
            (op, run)
        })
        .collect();
    Some(runs)
}

struct Node {
    op: Op,
    count: usize,
    previous: Option<usize>,
}

#[derive(Clone, Copy)]
struct Path {
    old_pos: isize,
    last: Option<usize>,
}

fn diff<T: PartialEq>(old: &[T], new: &[T], limits: Limits) -> Option<Vec<(Op, usize)>> {
    let deadline = limits.timeout.map(|timeout| Instant::now() + timeout);
    let (old_len, new_len) = (old.len() as isize, new.len() as isize);
    let max_edit = limits.max_edit_length.map_or(old.len() + new.len(), |limit| limit.min(old.len() + new.len()));
    let mut nodes: Vec<Node> = Vec::new();
    let extract = |nodes: &mut Vec<Node>, path: &mut Path, diagonal: isize| -> isize {
        let mut old_pos = path.old_pos;
        let mut new_pos = old_pos - diagonal;
        let mut common = 0;
        while new_pos + 1 < new_len && old_pos + 1 < old_len && old[(old_pos + 1) as usize] == new[(new_pos + 1) as usize] {
            new_pos += 1;
            old_pos += 1;
            common += 1;
        }
        if common > 0 {
            nodes.push(Node { op: Op::Equal, count: common, previous: path.last });
            path.last = Some(nodes.len() - 1);
        }
        path.old_pos = old_pos;
        new_pos
    };
    let finished = |path: &Path, new_pos: isize| path.old_pos + 1 >= old_len && new_pos + 1 >= new_len;
    let mut start = Path { old_pos: -1, last: None };
    let new_pos = extract(&mut nodes, &mut start, 0);
    if finished(&start, new_pos) {
        return Some(chain(&nodes, start.last));
    }
    let slot = |diagonal: isize| if diagonal >= 0 { 2 * diagonal as usize } else { (-2 * diagonal - 1) as usize };
    let mut paths: Vec<Option<Path>> = vec![Some(start)];
    let (mut min_diagonal, mut max_diagonal) = (isize::MIN, isize::MAX);
    let mut edit = 1;
    while edit <= max_edit as isize && deadline.is_none_or(|deadline| Instant::now() <= deadline) {
        paths.resize(slot(edit + 1) + 1, None);
        let mut diagonal = min_diagonal.max(-edit);
        while diagonal <= max_diagonal.min(edit) {
            let remove_from = paths[slot(diagonal - 1)].take().filter(|path| path.old_pos + 1 < old_len);
            let add_from = paths[slot(diagonal + 1)].filter(|path| (0..new_len).contains(&(path.old_pos - diagonal)));
            let (base, op) = match (add_from, remove_from) {
                (Some(add), Some(remove)) if remove.old_pos >= add.old_pos => (remove, Op::Removed),
                (Some(add), _) => (add, Op::Added),
                (None, Some(remove)) => (remove, Op::Removed),
                (None, None) => {
                    paths[slot(diagonal)] = None;
                    diagonal += 2;
                    continue;
                }
            };
            let node = match base.last.map(|index| &nodes[index]) {
                Some(last) if last.op == op => Node { op, count: last.count + 1, previous: last.previous },
                _ => Node { op, count: 1, previous: base.last },
            };
            nodes.push(node);
            let mut path = Path { old_pos: base.old_pos + isize::from(op == Op::Removed), last: Some(nodes.len() - 1) };
            let new_pos = extract(&mut nodes, &mut path, diagonal);
            if finished(&path, new_pos) {
                return Some(chain(&nodes, path.last));
            }
            paths[slot(diagonal)] = Some(path);
            if path.old_pos + 1 >= old_len {
                max_diagonal = max_diagonal.min(diagonal - 1);
            }
            if new_pos + 1 >= new_len {
                min_diagonal = min_diagonal.max(diagonal + 1);
            }
            diagonal += 2;
        }
        edit += 1;
    }
    None
}

fn chain(nodes: &[Node], last: Option<usize>) -> Vec<(Op, usize)> {
    let mut runs = Vec::new();
    let mut at = last;
    while let Some(index) = at {
        runs.push((nodes[index].op, nodes[index].count));
        at = nodes[index].previous;
    }
    runs.reverse();
    runs
}

#[derive(Clone, Copy, Debug)]
struct Match {
    old_end: usize,
    new_end: usize,
    length: usize,
}

fn changes(matches: &[Match]) -> Vec<(Op, usize)> {
    let mut changes = Vec::new();
    let (mut old_at, mut new_at) = (0, 0);
    for found in matches {
        let (old_start, new_start) = (found.old_end - found.length, found.new_end - found.length);
        if old_start > old_at {
            changes.push((Op::Removed, old_start - old_at));
        }
        if new_start > new_at {
            changes.push((Op::Added, new_start - new_at));
        }
        if found.length > 0 {
            changes.push((Op::Equal, found.length));
        }
        (old_at, new_at) = (found.old_end, found.new_end);
    }
    changes
}

struct Work<'s, T: Clone> {
    old: Cow<'s, [T]>,
    new: Cow<'s, [T]>,
    ids: Option<(Vec<i32>, Vec<i32>)>,
}

impl<T: Clone + Eq + Hash> Work<'_, T> {
    fn common(&self, at_old: isize, at_new: isize) -> isize {
        if at_old < 0 || at_new < 0 {
            return 0;
        }
        let (at_old, at_new) = (at_old as usize, at_new as usize);
        (match &self.ids {
            Some((old, new)) => common_run(old, new, at_old, at_new),
            None => common_run(&self.old, &self.new, at_old, at_new),
        }) as isize
    }

    fn number(&mut self) {
        let ids = {
            let shorter: &[T] = if self.old.len() < self.new.len() { &self.old } else { &self.new };
            let mut index = HashMap::with_capacity(shorter.len());
            for (at, token) in shorter.iter().enumerate() {
                index.insert(token, at as i32);
            }
            let number = |side: &[T]| side.iter().map(|token| index.get(token).copied().unwrap_or(-1)).collect::<Vec<i32>>();
            (number(&self.old), number(&self.new))
        };
        self.ids = Some(ids);
    }
}

fn common_run<T: PartialEq>(old: &[T], new: &[T], at_old: usize, at_new: usize) -> usize {
    let (Some(old), Some(new)) = (old.get(at_old..), new.get(at_new..)) else { return 0 };
    old.iter().zip(new).take_while(|(old, new)| old == new).count()
}

#[derive(Clone)]
struct Round {
    round: isize,
    first_slot: isize,
    slot_limit: isize,
    steps: isize,
    matched: isize,
    reach: Vec<isize>,
}

impl Round {
    fn new() -> Self {
        Self { round: 0, first_slot: 0, slot_limit: UNBOUNDED, steps: -1, matched: 0, reach: vec![0; 8] }
    }
}

struct Moves {
    bits: Vec<u32>,
    used: isize,
    rows: Vec<isize>,
}

fn advance<T: Clone + Eq + Hash>(state: &mut Round, moves: &mut Moves, work: &mut Work<'_, T>, feed: &mut dyn FnMut(&mut Work<'_, T>) -> bool) -> bool {
    let (round, first) = (state.round, state.first_slot);
    let last = round.min(state.slot_limit);
    let start_word = moves.used >> 5;
    let end_word = start_word + ((last - first) >> 5) + 1;
    if end_word > moves.bits.len() as isize {
        moves.bits.resize(end_word as usize, 0);
    }
    for word in start_word.max(0)..end_word {
        moves.bits[word as usize] = 0;
    }
    let offset = moves.used - first;
    if moves.rows.len() <= round as usize {
        moves.rows.resize(round as usize + 1, 0);
    }
    moves.rows[round as usize] = offset;
    moves.used = end_word << 5;
    state.matched = 0;
    let mut removed_from = if first > 0 { state.reach[(first - 1) as usize] } else { -1 };
    let mut slot = first;
    while slot <= last {
        let added_from = state.reach[slot as usize];
        let mut at = removed_from + 1;
        if removed_from < added_from {
            at = added_from;
            let bit = offset + slot;
            moves.bits[(bit >> 5) as usize] |= 1 << (bit & 31);
        }
        removed_from = added_from;
        state.matched -= at;
        let diagonal = round - 2 * slot;
        let (mut old_done, mut new_done);
        loop {
            at += work.common(at, at + diagonal);
            old_done = at == work.old.len() as isize;
            new_done = at + diagonal == work.new.len() as isize;
            if old_done == new_done || !feed(work) {
                break;
            }
        }
        if old_done && new_done {
            return true;
        }
        state.matched += at;
        state.reach[slot as usize] = at;
        if new_done {
            state.first_slot = slot + 1;
        } else if old_done {
            state.slot_limit = slot;
            break;
        }
        slot += 1;
    }
    if last + 3 > state.reach.len() as isize {
        let len = state.reach.len();
        state.reach.resize(2 * len, 0);
    }
    state.reach[(last + 1) as usize] = -1;
    state.steps += last.min(state.slot_limit) - first + 1;
    state.round += 1;
    false
}

fn search<T: Clone + Eq + Hash>(
    work: &mut Work<'_, T>,
    options: &Options,
    size: usize,
    feed: &mut dyn FnMut(&mut Work<'_, T>) -> bool,
    clock: &dyn Fn() -> f64,
    cap: isize,
) -> Option<Vec<Match>> {
    let started = clock();
    let deadline = started + options.timeout.unwrap_or(f64::INFINITY);
    let steps_limit = options.steps();
    let mut budget = options.cost_budget();
    let mut state = Round::new();
    let mut checkpoints = vec![Round::new()];
    let mut moves = Moves { bits: vec![0; 4], used: 0, rows: Vec::new() };
    let mut first = 0;
    while !advance(&mut state, &mut moves, work, feed) {
        let now = clock();
        if !(state.round as f64 <= options.max_edit_length && now <= deadline) {
            return None;
        }
        budget -= round_cost(state.round, state.slot_limit, state.matched, first);
        if budget < 0.0 {
            return None;
        }
        let slots = state.round.min(state.slot_limit) - state.first_slot + 1;
        let steps = (state.steps + slots) as f64;
        let floor = STEP_FLOOR + 8.0 * (work.old.len() + work.new.len()) as f64 + size as f64;
        if work.ids.is_none() && (steps > steps_limit.min(floor) || (now - started - 1.0) * STEPS_PER_MS > floor) {
            while feed(work) {}
            work.number();
            let (old, new) = work.ids.as_ref().expect("numbered just now");
            if let Some(matches) = options.skips_unshared.then(|| unshared(old, new)).flatten() {
                let shared = matches[0].length + matches[1].length;
                let (removed, added) = ((old.len() - shared) as f64, (new.len() - shared) as f64);
                return (removed * added <= steps_limit && removed + added <= options.max_edit_length).then(|| matches.to_vec());
            }
            if let Some(found) = (steps <= steps_limit).then(|| matching(old, new)).flatten() {
                let edits = found.edits as f64;
                if (state.round as usize) < found.edits && edits <= options.max_edit_length && search_steps(edits) <= steps_limit {
                    let mut left = budget;
                    let mut round = state.round;
                    while (round as usize) < found.edits && left >= 0.0 && left < f64::INFINITY {
                        left -= round_cost(round + 1, UNBOUNDED, if round == state.round { found.pairs } else { 0 }, 0);
                        round += 1;
                    }
                    if left >= 0.0 && clock() <= deadline {
                        return Some(found.matches);
                    }
                }
            }
        }
        if steps > steps_limit {
            return None;
        }
        if moves.used + slots > cap {
            checkpoints.push(state.clone());
            moves.used = 0;
        }
        first = state.first_slot;
    }
    let rounds = state.round;
    let mut inserted = vec![0isize; rounds as usize + 1];
    let mut slot = (rounds + work.old.len() as isize - work.new.len() as isize) / 2;
    let mut round = rounds;
    while round > 0 {
        let mut from = checkpoints.pop().expect("round 0 is always a checkpoint");
        let lowest = from.round.max(1);
        if round < rounds {
            moves.used = 0;
            while from.round <= round {
                advance(&mut from, &mut moves, work, &mut |_| false);
                if clock() > deadline {
                    return None;
                }
            }
        }
        while round >= lowest {
            let bit = moves.rows[round as usize] + slot;
            let word = usize::try_from(bit >> 5).ok().and_then(|word| moves.bits.get(word)).copied().unwrap_or(0);
            inserted[round as usize] = ((word >> (bit & 31)) & 1) as isize;
            slot -= 1 - inserted[round as usize];
            round -= 1;
        }
    }
    let mut matches = Vec::new();
    let (mut at_old, mut at_new) = (0, 0);
    for round in 0..=rounds as usize {
        if round > 0 {
            at_new += inserted[round];
            at_old += 1 - inserted[round];
        }
        let run = work.common(at_old, at_new);
        at_old += run;
        at_new += run;
        if run > 0 || round == rounds as usize {
            matches.push(Match { old_end: at_old as usize, new_end: at_new as usize, length: run as usize });
        }
    }
    Some(matches)
}

fn unshared(old: &[i32], new: &[i32]) -> Option<[Match; 2]> {
    let shorter = old.len().min(new.len());
    let head = common_run(old, new, 0, 0);
    let mut tail = 0;
    while head + tail < shorter && old[old.len() - tail - 1] == new[new.len() - tail - 1] {
        tail += 1;
    }
    let mut seen = vec![false; shorter];
    let mark = |seen: &mut [bool], ids: &[i32]| {
        for &id in ids {
            if let Some(flag) = usize::try_from(id).ok().and_then(|id| seen.get_mut(id)) {
                *flag = true;
            }
        }
    };
    let any_seen = |seen: &[bool], ids: &[i32]| ids.iter().any(|&id| usize::try_from(id).ok().and_then(|id| seen.get(id)).copied().unwrap_or(false));
    mark(&mut seen, &old[head..old.len() - tail]);
    if any_seen(&seen, &new[head..]) {
        return None;
    }
    mark(&mut seen, &old[old.len() - tail..]);
    if any_seen(&seen, &new[head..new.len() - tail]) {
        return None;
    }
    Some([Match { old_end: head, new_end: head, length: head }, Match { old_end: old.len(), new_end: new.len(), length: tail }])
}

struct Found {
    matches: Vec<Match>,
    edits: usize,
    pairs: isize,
}

fn matching(old: &[i32], new: &[i32]) -> Option<Found> {
    let size = old.len().min(new.len()) + 1;
    let (mut in_old, mut in_new) = (vec![0isize; size], vec![0isize; size]);
    for &id in old {
        in_old[(id + 1) as usize] += 1;
    }
    for &id in new {
        in_new[(id + 1) as usize] += 1;
    }
    let mut matches = Vec::new();
    let (mut same, mut pairs, mut at_old, mut at_new) = (0, 0, 0, 0);
    loop {
        while at_old < old.len() && in_new[(old[at_old] + 1) as usize] == 0 {
            at_old += 1;
        }
        while at_new < new.len() && in_old[(new[at_new] + 1) as usize] == 0 {
            at_new += 1;
        }
        let run = common_run(old, new, at_old, at_new);
        for &id in &old[at_old..at_old + run] {
            pairs += in_new[(id + 1) as usize];
        }
        at_old += run;
        at_new += run;
        same += run;
        let done = at_old == old.len() && at_new == new.len();
        if run == 0 && !done {
            return None;
        }
        matches.push(Match { old_end: at_old, new_end: at_new, length: run });
        if done {
            return Some(Found { matches, edits: old.len() + new.len() - 2 * same, pairs });
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Line<'a> {
    text: &'a str,
    open: bool,
}

fn push_split<'a>(lines: &mut Vec<Line<'a>>, text: &'a str) {
    let (body, last) = match text.rsplit_once('\n') {
        Some((body, last)) => (Some(body), last),
        None => (None, text),
    };
    if let Some(body) = body {
        lines.extend(body.split('\n').map(|text| Line { text, open: false }));
    }
    if !last.is_empty() {
        lines.push(Line { text: last, open: true });
    }
}

fn push_tokens(lines: &mut Vec<String>, sign: char, tokens: &[Line<'_>]) {
    for line in tokens {
        lines.push(format!("{sign}{}", line.text));
        if line.open {
            lines.push(NO_NEWLINE.to_string());
        }
    }
}

struct Tail<'a> {
    rest: &'a str,
    chunk: usize,
    started: bool,
}

impl<'a> Tail<'a> {
    fn feed(&mut self, work: &mut Work<'_, Line<'a>>) -> bool {
        if self.started {
            self.chunk = self.chunk.saturating_mul(2);
        }
        self.started = true;
        if self.rest.is_empty() {
            return false;
        }
        let from = byte_at_unit(self.rest, self.chunk);
        let end = self.rest[from..].find('\n').map_or(self.rest.len(), |at| from + at + 1);
        let (chunk, rest) = self.rest.split_at(end);
        push_split(work.old.to_mut(), chunk);
        push_split(work.new.to_mut(), chunk);
        self.rest = rest;
        true
    }
}

fn byte_at_unit(text: &str, units: usize) -> usize {
    if text.as_bytes()[..units.min(text.len())].is_ascii() {
        return units.min(text.len());
    }
    let mut seen = 0;
    for (at, ch) in text.char_indices() {
        if seen >= units {
            return at;
        }
        seen += ch.len_utf16();
    }
    text.len()
}

fn byte_at_unit_from_end(text: &str, units: usize) -> usize {
    let from = text.len().saturating_sub(units);
    if text.as_bytes()[from..].is_ascii() {
        return from;
    }
    let (mut seen, mut at) = (0, text.len());
    for (start, ch) in text.char_indices().rev() {
        if seen + ch.len_utf16() > units {
            break;
        }
        seen += ch.len_utf16();
        at = start;
    }
    at
}

fn first_unit(ch: char) -> u16 {
    ch.encode_utf16(&mut [0; 2])[0]
}

fn last_unit(ch: char) -> u16 {
    let mut units = [0; 2];
    let encoded = ch.encode_utf16(&mut units);
    encoded[encoded.len() - 1]
}

// Compare whole blocks before inspecting the one containing the edit.
fn common_bytes(a: &[u8], b: &[u8], backwards: bool) -> usize {
    let len = a.len().min(b.len());
    let mut matched = 0;
    while len - matched >= CHUNK {
        let start = |n: usize| if backwards { n - matched - CHUNK } else { matched };
        let (x, y) = (start(a.len()), start(b.len()));
        if a[x..x + CHUNK] != b[y..y + CHUNK] {
            break;
        }
        matched += CHUNK;
    }
    if backwards {
        matched + a[..a.len() - matched].iter().rev().zip(b[..b.len() - matched].iter().rev()).take_while(|(x, y)| x == y).count()
    } else {
        matched + a[matched..].iter().zip(&b[matched..]).take_while(|(x, y)| x == y).count()
    }
}

fn common_prefix_units(a: &str, b: &str) -> usize {
    let mut at = common_bytes(a.as_bytes(), b.as_bytes(), false);
    while !a.is_char_boundary(at) {
        at -= 1;
    }
    let mut units = units(&a[..at]);
    if let (Some(x), Some(y)) = (a[at..].chars().next(), b[at..].chars().next()) {
        if x.len_utf16() == 2 && y.len_utf16() == 2 && first_unit(x) == first_unit(y) {
            units += 1;
        }
    }
    units
}

fn common_suffix_units(a: &str, b: &str) -> usize {
    let shared = common_bytes(a.as_bytes(), b.as_bytes(), true);
    let mut at = a.len() - shared;
    while !a.is_char_boundary(at) {
        at += 1;
    }
    let mut units = units(&a[at..]);
    let b_at = b.len() - (a.len() - at);
    if let (Some(x), Some(y)) = (a[..at].chars().next_back(), b[..b_at].chars().next_back()) {
        if x.len_utf16() == 2 && y.len_utf16() == 2 && last_unit(x) == last_unit(y) {
            units += 1;
        }
    }
    units
}

struct Trimmed<'a> {
    work: Work<'a, Line<'a>>,
    head_lines: usize,
    has_head: bool,
    tail: Tail<'a>,
}

fn trim_and_search<'a>(old: &'a str, new: &'a str, context: usize, options: &Options, clock: &dyn Fn() -> f64, cap: isize) -> Option<(Trimmed<'a>, Vec<Match>)> {
    let shorter = units(old).min(units(new));
    let floor = |units: usize| units / CHUNK * CHUNK;
    let head_units = floor(common_prefix_units(old, new).min(shorter));
    let tail_units = floor(common_suffix_units(old, new).min(shorter - head_units));
    let mut head = 0;
    if head_units > 0 {
        head = old[..byte_at_unit(old, head_units - 1)].rfind('\n').map_or(0, |at| at + 1);
        let mut rewound = 1;
        while rewound <= context && head > 0 {
            head = if head > 1 { old[..head - 1].rfind('\n').map_or(0, |at| at + 1) } else { 0 };
            rewound += 1;
        }
    }
    let suffix = byte_at_unit_from_end(old, tail_units);
    let tail = old[suffix..].find('\n').map_or("", |at| &old[suffix + at + 1..]);
    let mut work = Work { old: Cow::Owned(Vec::new()), new: Cow::Owned(Vec::new()), ids: None };
    push_split(work.old.to_mut(), &old[head..old.len() - tail.len()]);
    push_split(work.new.to_mut(), &new[head..new.len() - tail.len()]);
    let mut rest = Tail { rest: tail, chunk: CHUNK, started: false };
    let size = units(tail);
    let mut matches = search(&mut work, options, size, &mut |work| rest.feed(work), clock, cap)?;
    let last = matches.last_mut().expect("a search ends on a match");
    while last.length < context && rest.feed(&mut work) {
        last.length += work.old.len() - last.old_end;
        last.old_end = work.old.len();
        last.new_end = work.new.len();
    }
    let head_text = &old[..head];
    Some((Trimmed { work, head_lines: newlines(head_text), has_head: !head_text.is_empty(), tail: rest }, matches))
}

fn fallback_patch(old: &str, new: &str, context: usize, options: &Options, clock: &dyn Fn() -> f64, cap: isize) -> Option<Vec<Hunk>> {
    let (trimmed, matches) = trim_and_search(old, new, context, options, clock, cap)?;
    let (old, new) = (&trimmed.work.old, &trimmed.work.new);
    let first_line = trimmed.head_lines + 1;
    let mut hunks: Vec<Hunk> = Vec::new();
    let mut open = false;
    let (mut old_at, mut new_at) = (0, 0);
    for (index, found) in matches.iter().enumerate() {
        let (old_start, new_start) = (found.old_end - found.length, found.new_end - found.length);
        if old_start > old_at || new_start > new_at {
            if !open {
                let lead = context.min(old_at);
                let mut hunk = Hunk { old_start: first_line + old_at - lead, old_lines: lead, new_start: first_line + new_at - lead, new_lines: lead, lines: Vec::new() };
                push_tokens(&mut hunk.lines, ' ', &new[new_at - lead..new_at]);
                hunks.push(hunk);
            }
            let hunk = hunks.last_mut().expect("a hunk is open");
            push_tokens(&mut hunk.lines, '-', &old[old_at..old_start]);
            push_tokens(&mut hunk.lines, '+', &new[new_at..new_start]);
            let joins = found.length <= 2 * context && index + 1 < matches.len();
            let kept = if joins { found.length } else { context.min(found.length) };
            push_tokens(&mut hunk.lines, ' ', &new[new_start..new_start + kept]);
            hunk.old_lines += old_start - old_at + kept;
            hunk.new_lines += new_start - new_at + kept;
            open = joins;
        }
        (old_at, new_at) = (found.old_end, found.new_end);
    }
    Some(hunks)
}

fn fallback_lines(old: &str, new: &str, options: &Options, clock: &dyn Fn() -> f64, cap: isize) -> Option<Vec<(Op, usize)>> {
    let (trimmed, matches) = trim_and_search(old, new, 1, options, clock, cap)?;
    let mut runs = changes(&matches);
    if trimmed.has_head {
        if let Some(first) = runs.first_mut() {
            first.1 += trimmed.head_lines;
        }
    }
    let rest = trimmed.tail.rest;
    if !rest.is_empty() {
        if let Some(last) = runs.last_mut() {
            last.1 += newlines(rest) + usize::from(!rest.ends_with('\n'));
        }
    }
    Some(runs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn corpus(kind: &str) -> Vec<Value> {
        let corpus: Value = serde_json::from_str(include_str!("jsdiff/corpus.json")).unwrap();
        corpus[kind].as_array().unwrap().clone()
    }

    fn sign(op: Op) -> &'static str {
        match op {
            Op::Equal => "=",
            Op::Added => "+",
            Op::Removed => "-",
        }
    }

    #[test]
    fn lines_match_the_reference() {
        for case in corpus("lines") {
            let (old, new) = (case["old"].as_str().unwrap(), case["new"].as_str().unwrap());
            let old_tokens: Vec<&str> = old.split_inclusive('\n').collect();
            let new_tokens: Vec<&str> = new.split_inclusive('\n').collect();
            let changes: Vec<Value> = line_runs(&old_tokens, &new_tokens, Limits::default())
                .unwrap()
                .into_iter()
                .map(|(op, run)| serde_json::json!([sign(op), run.len(), run.concat()]))
                .collect();
            assert_eq!(Value::Array(changes), case["changes"], "diffLines({old:?}, {new:?})");
        }
    }

    #[test]
    fn patches_match_the_reference() {
        for case in corpus("lines") {
            let (old, new) = (case["old"].as_str().unwrap(), case["new"].as_str().unwrap());
            let context = case["context"].as_u64().unwrap() as usize;
            let limits = Limits { max_edit_length: case["maxEditLength"].as_u64().map(|limit| limit as usize), timeout: None };
            let hunks = structured_patch(old, new, context, limits).map(|hunks| {
                hunks
                    .into_iter()
                    .map(|hunk| serde_json::json!([hunk.old_start, hunk.old_lines, hunk.new_start, hunk.new_lines, hunk.lines]))
                    .collect::<Vec<_>>()
            });
            assert_eq!(serde_json::json!(hunks), case["hunks"], "structuredPatch({old:?}, {new:?}, {context}, {max})", max = case["maxEditLength"]);
        }
    }

    #[test]
    fn arrays_match_the_reference() {
        for case in corpus("words") {
            let tokens = |side: usize| -> Vec<String> {
                case["tokens"][side].as_array().unwrap().iter().map(|token| token.as_str().unwrap().to_string()).collect()
            };
            let changes: Vec<Value> = diff_arrays(&tokens(0), &tokens(1)).into_iter().map(|(op, count)| serde_json::json!([sign(op), count])).collect();
            assert_eq!(Value::Array(changes), case["changes"], "diffArrays of {:?} and {:?}", case["old"], case["new"]);
        }
    }

    #[test]
    fn word_highlights_match_the_reference() {
        let flags_of = |text: &str, ranges: &Value| -> Vec<bool> {
            let ranges: Vec<(u64, u64)> = ranges.as_array().unwrap().iter().map(|range| (range[0].as_u64().unwrap(), range[1].as_u64().unwrap())).collect();
            let mut unit = 0;
            text.chars()
                .map(|ch| {
                    let flagged = ranges.iter().any(|&(start, end)| (start..end).contains(&unit));
                    unit += ch.len_utf16() as u64;
                    flagged
                })
                .collect()
        };
        for case in corpus("words") {
            let (old, new) = (case["old"].as_str().unwrap(), case["new"].as_str().unwrap());
            let (removed, added) = crate::tui::word_changes(old, new)
                .unwrap_or_else(|| (vec![false; old.chars().count()], vec![false; new.chars().count()]));
            assert_eq!(added, flags_of(new, &case["added"]), "added word ranges of {old:?} -> {new:?}");
            assert_eq!(removed, flags_of(old, &case["removed"]), "removed word ranges of {old:?} -> {new:?}");
        }
    }

    #[test]
    fn small_edit_in_a_large_file_keeps_exact_context_and_line_numbers() {
        let prefix = "repeat\n".repeat(NATIVE_LINES);
        let suffix = "repeat\n".repeat(NATIVE_LINES);
        let old = format!("{prefix}old😀\n{suffix}last");
        let new = format!("{prefix}new😃\n{suffix}last");
        let options = Options::new(Limits::default(), Search::default());
        let (trimmed, _) = trim_and_search(&old, &new, 2, &options, &frozen, BIT_CAP).unwrap();
        assert!(trimmed.work.old.len() < CHUNK && trimmed.work.new.len() < CHUNK);
        assert_eq!(structured_patch(&old, &new, 2, Limits::default()), Some(vec![Hunk {
            old_start: NATIVE_LINES - 1, new_start: NATIVE_LINES - 1, old_lines: 5, new_lines: 5,
            lines: [" repeat", " repeat", "-old😀", "+new😃", " repeat", " repeat"].map(String::from).into(),
        }]));
        assert_eq!(diff_lines(&old, &new, Limits::default(), Search::default()), Some(vec![
            (Op::Equal, NATIVE_LINES), (Op::Removed, 1), (Op::Added, 1), (Op::Equal, NATIVE_LINES + 1),
        ]));
    }

    #[test]
    fn a_spent_timeout_gives_up() {
        let limits = Limits { max_edit_length: None, timeout: Some(Duration::ZERO) };
        let old: String = (0..200).map(|n| format!("old {n}\n")).collect();
        let new: String = (0..200).map(|n| format!("new {n}\n")).collect();
        assert_eq!(structured_patch(&old, &new, 3, limits), None);
        assert_eq!(structured_patch(&old, &old, 3, limits), Some(Vec::new()));
    }

    fn engine(kind: &str) -> Vec<Value> {
        let corpus: Value = serde_json::from_str(include_str!("jsdiff/engine_corpus.json")).unwrap();
        corpus[kind].as_array().unwrap().clone()
    }

    fn engine_options(options: &Value) -> Options {
        Options {
            max_edit_length: options["maxEditLength"].as_f64().unwrap_or(f64::INFINITY),
            timeout: options["timeout"].as_f64(),
            max_search_steps: options["maxSearchSteps"].as_f64(),
            skips_unshared: options["skipsSearchOfUnshared"].as_bool().unwrap_or(false),
        }
    }

    fn frozen() -> f64 {
        0.0
    }

    fn runs_json(runs: Vec<(Op, usize)>) -> Value {
        Value::Array(runs.into_iter().map(|(op, count)| serde_json::json!([sign(op), count])).collect())
    }

    #[test]
    fn fallback_hunks_match_the_engine() {
        for case in engine("patches") {
            let (old, new) = (case["old"].as_str().unwrap(), case["new"].as_str().unwrap());
            let context = case["options"]["context"].as_u64().unwrap() as usize;
            let cap = case["cap"].as_i64().unwrap() as isize;
            let hunks = fallback_patch(old, new, context, &engine_options(&case["options"]), &frozen, cap).map(|hunks| {
                hunks
                    .into_iter()
                    .map(|hunk| serde_json::json!([hunk.old_start, hunk.old_lines, hunk.new_start, hunk.new_lines, hunk.lines]))
                    .collect::<Vec<_>>()
            });
            assert_eq!(serde_json::json!(hunks), case["hunks"], "xbe({old:?}, {new:?}, {})", case["options"]);
        }
    }

    #[test]
    fn fallback_line_runs_match_the_engine() {
        for case in engine("counts") {
            let (old, new) = (case["old"].as_str().unwrap(), case["new"].as_str().unwrap());
            let runs = fallback_lines(old, new, &engine_options(&case["options"]), &frozen, BIT_CAP).map(runs_json);
            assert_eq!(serde_json::json!(runs), case["changes"], "uos({old:?}, {new:?}, {})", case["options"]);
        }
    }

    #[test]
    fn array_runs_match_the_engine() {
        for case in engine("arrays") {
            let tokens = |side: usize| -> Vec<String> {
                case["tokens"][side].as_array().unwrap().iter().map(|token| token.as_str().unwrap().to_string()).collect()
            };
            let cap = case["cap"].as_i64().map_or(BIT_CAP, |cap| cap as isize);
            let runs = runs_json(arrays_with(&tokens(0), &tokens(1), &frozen, cap));
            assert_eq!(runs, case["changes"], "bxd({:?}, {:?})", tokens(0), tokens(1));
        }
    }

    #[test]
    fn line_tokens_split_like_split_inclusive() {
        for text in ["", "\n", "a", "a\n", "a\nb", "\n\n", "a\r\nb\r\n", "caf\u{e9}\n\u{1F600}", "x\n\ny"] {
            let expected: Vec<&str> = text.split_inclusive('\n').collect();
            assert_eq!(line_split(text), expected, "{text:?}");
            assert_eq!(line_tokens(text), expected.len(), "{text:?}");
            assert_eq!(newlines(text), text.matches('\n').count(), "{text:?}");
        }
    }

    #[test]
    fn native_budgets_match_the_engine() {
        for case in engine("budgets") {
            let lines = case["lines"].as_u64().unwrap() as usize;
            let budget = budget_for(lines, &engine_options(&case["options"]));
            assert_eq!(serde_json::json!(budget), case["budget"], "C over {lines} lines with {}", case["options"]);
        }
    }

    #[test]
    fn the_native_budget_decides_who_diffs() {
        let old: String = (0..40).map(|n| format!("old {n}\n")).collect();
        let new: String = (0..40).map(|n| format!("new {n}\n")).collect();
        let steps = Search { max_search_steps: Some(1600), skips_search_of_unshared: true };
        assert_eq!(native_budget(&old, &new, &Options::new(Limits::default(), steps)), Some(55));
        let hunks = structured_patch_with(&old, &new, 3, Limits::default(), steps).expect("the unshared middle is replaced whole");
        assert_eq!((hunks.len(), hunks[0].old_lines, hunks[0].new_lines, hunks[0].lines.len()), (1, 40, 40, 80));
        let limits = Limits { max_edit_length: Some(55), timeout: None };
        assert_eq!(structured_patch_with(&old, &new, 3, limits, steps), None);
    }
}
