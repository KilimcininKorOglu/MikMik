use std::collections::HashMap;
use std::rc::Rc;

use regress::{Match, Regex};

use super::data::{Callback, SubLang};
use super::grammar::{Grammar, Paint, END, NON_ASCII, SEPARATOR};
use super::{is_js_space, Budget, Fail, Highlighter};

pub(super) enum Child {
    Text(Vec<u16>),
    Node(usize),
}

pub(super) struct Node {
    pub scope: Option<String>,
    pub children: Vec<Child>,
}

pub(super) struct Tree {
    pub nodes: Vec<Node>,
    stack: Vec<usize>,
    held: f64,
    breaks: f64,
    height: f64,
}

const MAX_HEIGHT: f64 = 32.0;

impl Tree {
    pub(super) fn new(budget: &Budget) -> Result<Tree, Fail> {
        budget.spend(16.0)?;
        Ok(Tree { nodes: vec![Node { scope: None, children: Vec::new() }], stack: vec![0], held: 0.0, breaks: 0.0, height: 0.0 })
    }

    fn tip(&mut self) -> &mut Node {
        let tip = *self.stack.last().unwrap_or(&0);
        &mut self.nodes[tip]
    }

    pub(super) fn open(&mut self, scope: &str, budget: &Budget) -> Result<(), Fail> {
        self.held += 1.0;
        budget.spend(1.0)?;
        let id = self.nodes.len();
        self.nodes.push(Node { scope: Some(scope.to_string()), children: Vec::new() });
        self.tip().children.push(Child::Node(id));
        self.stack.push(id);
        self.grown_to((self.stack.len() - 1) as f64, budget)
    }

    pub(super) fn close(&mut self) {
        if self.stack.len() >= 2 {
            self.stack.pop();
        }
    }

    pub(super) fn add(&mut self, text: &[u16], budget: &Budget) -> Result<(), Fail> {
        let breaks = text.iter().filter(|&&unit| unit == u16::from(b'\n')).count() as f64;
        self.held += text.len() as f64;
        self.breaks += breaks;
        let depth = (self.stack.len() - 1) as f64;
        budget.spend(text.len() as f64 + breaks * depth * depth)?;
        if !text.is_empty() {
            self.tip().children.push(Child::Text(text.to_vec()));
        }
        Ok(())
    }

    pub(super) fn graft(&mut self, mut other: Tree, language: Option<&str>, budget: &Budget) -> Result<(), Fail> {
        let height = self.stack.len() as f64 + other.height;
        self.held += other.held;
        self.breaks += other.breaks;
        self.grown_to(height, budget)?;
        budget.spend(other.breaks * height * height)?;
        if let Some(language) = language.filter(|language| !language.is_empty()) {
            other.nodes[0].scope = Some(format!("language:{language}"));
        }
        let offset = self.nodes.len();
        for mut node in other.nodes {
            for child in &mut node.children {
                if let Child::Node(id) = child {
                    *id += offset;
                }
            }
            self.nodes.push(node);
        }
        self.tip().children.push(Child::Node(offset));
        Ok(())
    }

    pub(super) fn finish(&self, budget: &Budget) -> Result<(), Fail> {
        budget.spend(self.held)
    }

    fn grown_to(&mut self, height: f64, budget: &Budget) -> Result<(), Fail> {
        self.height = self.height.max(height);
        if self.height > MAX_HEIGHT {
            budget.spend(f64::INFINITY)?;
        }
        Ok(())
    }

    pub(super) fn keep_text(&mut self, text: &[u16]) {
        self.nodes[0].children = vec![Child::Text(text.to_vec())];
    }
}

pub(super) struct Frame {
    pub state: usize,
    pub parent: Option<Rc<Frame>>,
}

fn same(a: &Option<Rc<Frame>>, b: &Option<Rc<Frame>>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => Rc::ptr_eq(a, b),
        _ => false,
    }
}

pub(super) struct Read {
    pub language: Option<String>,
    pub relevance: f64,
    pub tree: Tree,
    pub frame: Option<Rc<Frame>>,
}

pub(super) fn search(regex: &Regex, code: &[u16], start: usize, unicode: bool) -> Option<Match> {
    if start > code.len() {
        return None;
    }
    if unicode {
        regex.find_from_utf16(code, start).next()
    } else {
        regex.find_from_ucs2(code, start).next()
    }
}

fn class(unit: u16) -> u8 {
    match unit {
        0..=127 => {
            let c = unit as u8;
            if c.is_ascii_alphanumeric() || c == b'_' {
                2
            } else if c == b'\n' || c == b'\r' {
                1
            } else {
                4
            }
        }
        _ => 8,
    }
}

const RESCANS: u32 = 100_000;
const SCORED_USES: u32 = 7;

pub(super) struct Runner<'h> {
    hl: &'h Highlighter,
    pub language: Option<String>,
    code: Vec<u16>,
    pub tree: Tree,
    grammar: Rc<Grammar>,
    pub relevance: f64,
    pub frame: Option<Rc<Frame>>,
    held: Vec<u16>,
    from: usize,
    to: usize,
    uses: HashMap<String, u32>,
    left: HashMap<String, Option<Rc<Frame>>>,
    scans: Vec<Option<(usize, Option<(usize, usize)>)>>,
}

impl<'h> Runner<'h> {
    pub(super) fn new(hl: &'h Highlighter, language: Option<String>, code: &[u16], tree: Tree, grammar: Rc<Grammar>, frame: Option<Rc<Frame>>) -> Runner<'h> {
        let frame = frame.or_else(|| Some(Rc::new(Frame { state: grammar.root, parent: None })));
        Runner {
            hl,
            language,
            code: code.to_vec(),
            tree,
            grammar,
            relevance: 0.0,
            frame,
            held: Vec::new(),
            from: 0,
            to: 0,
            uses: HashMap::new(),
            left: HashMap::new(),
            scans: Vec::new(),
        }
    }

    pub(super) fn into_read(self) -> Read {
        Read { language: self.language, relevance: self.relevance, tree: self.tree, frame: self.frame }
    }

    fn state(&self) -> Result<usize, Fail> {
        self.frame.as_ref().map(|frame| frame.state).ok_or_else(|| Fail::Error)
    }

    pub(super) fn run(&mut self, ignore_illegals: bool) -> Result<(), Fail> {
        let grammar = self.grammar.clone();
        let mut reopen = Vec::new();
        let mut frame = self.frame.clone();
        while let Some(current) = frame {
            if let Some(scope) = &grammar.states[current.state].scope {
                if current.parent.is_some() {
                    reopen.push(scope.clone());
                }
            }
            frame = current.parent.clone();
        }
        for scope in reopen.iter().rev() {
            self.tree.open(scope, &self.hl.budget)?;
        }
        let len = self.code.len();
        let (mut at, mut furthest, mut stalls, mut resume, mut resuming, mut entered) = (0usize, 0usize, 0u32, 0usize, false, None::<usize>);
        loop {
            let current = self.state()?;
            let state = &grammar.states[current];
            if !resuming {
                resume = 0;
            }
            if resume > 0 && resume < state.rules.len() && !state.cuts.borrow().contains(&resume) {
                state.cuts.borrow_mut().insert(0, resume);
            }
            let mut found = self.find(current, resume, at, if resume > 0 { at } else { len })?;
            if found.is_none() && resume > 0 {
                found = self.find(current, 0, at + 1, len)?;
            }
            let Some(index) = found else { break };
            resuming = false;
            let (from, to) = (self.from, self.to);
            let rule = &state.rules[index];
            self.take(at, from);
            let mut next = None;
            if let Some(enters) = rule.enters {
                entered = Some(from);
                let cut = state.cuts.borrow().iter().copied().find(|&cut| cut <= index).unwrap_or(0);
                let place = index - cut;
                next = self.enter(enters, place)?;
                if next.is_none() {
                    resume += place + 1;
                    resuming = resume != state.inner.len();
                    let to = if resuming { from } else { from + 1 };
                    self.take(from, to);
                    next = Some(to);
                }
            } else if !rule.is_refusal && from == to && entered == Some(from) {
                entered = None;
                self.take(from, from + 1);
                next = Some(from + 1);
            } else {
                entered = None;
                if rule.is_refusal {
                    if !ignore_illegals {
                        return Err(Fail::Illegal);
                    }
                    if from == to {
                        self.held.push(self.code.get(from).copied().unwrap_or(u16::from(b'\n')));
                        next = Some(from + 1);
                    }
                } else {
                    next = self.leave(rule.probe)?;
                }
                if next.is_none() {
                    self.take(from, to);
                    next = Some(to);
                }
            }
            let next = next.unwrap_or(to);
            stalls = if next > furthest { 0 } else { stalls + 1 };
            furthest = furthest.max(next);
            if stalls > RESCANS {
                return Err(Fail::Error);
            }
            at = next;
        }
        self.take(at, len);
        self.flush()?;
        self.tree.finish(&self.hl.budget)
    }

    fn take(&mut self, from: usize, to: usize) {
        let len = self.code.len();
        let (from, to) = (from.min(len), to.min(len));
        if from < to {
            self.held.extend_from_slice(&self.code[from..to]);
        }
    }

    fn is_second_half(&self, at: usize) -> bool {
        at > 0
            && (0xD800..0xDC00).contains(&self.code[at - 1])
            && self.code.get(at).is_some_and(|unit| (0xDC00..0xE000).contains(unit))
    }

    fn find(&mut self, state: usize, first: usize, mut at: usize, last: usize) -> Result<Option<usize>, Fail> {
        let grammar = self.grammar.clone();
        let openings = *grammar.state_openings(state)?;
        let rules = &grammar.states[state].rules;
        let mut before = if at > 0 { self.code.get(at - 1).map_or(8, |&unit| class(unit)) } else { class(u16::from(b'\n')) };
        while at <= last {
            let unit = self.code.get(at).copied();
            let next = match unit {
                None => END,
                Some(unit) if unit >= 128 => {
                    if unit | 1 == 8233 {
                        SEPARATOR
                    } else {
                        NON_ASCII
                    }
                }
                Some(unit) => unit as usize,
            };
            if openings[next] & before != 0 && !(grammar.unicode && self.is_second_half(at)) {
                for (index, rule) in rules.iter().enumerate().skip(first) {
                    if grammar.reach(rule.probe)?[next] & before == 0 {
                        continue;
                    }
                    grammar.expression(rule.probe)?;
                    let blank = rule.enters.is_some_and(|inner| grammar.states[inner].starts_blanks)
                        && next == 32
                        && at > 0
                        && self.code.get(at - 1) == Some(&32);
                    if blank {
                        continue;
                    }
                    if let Some(end) = self.sticky(rule.probe, at)? {
                        self.from = at;
                        self.to = end;
                        return Ok(Some(index));
                    }
                }
            }
            before = unit.map_or(0, class);
            at += 1;
        }
        Ok(None)
    }

    fn sticky(&mut self, probe: usize, at: usize) -> Result<Option<usize>, Fail> {
        if self.scans.len() <= probe {
            self.scans.resize(probe + 1, None);
        }
        if let Some((from, found)) = self.scans[probe] {
            if from <= at {
                match found {
                    None => return Ok(None),
                    Some((start, _)) if at < start => return Ok(None),
                    Some((start, end)) if at == start => return Ok(Some(end)),
                    Some(_) => {}
                }
            }
        }
        let grammar = self.grammar.clone();
        let regex = grammar.expression(probe)?;
        let found = search(regex, &self.code, at, grammar.unicode).map(|found| (found.start(), found.end()));
        self.scans[probe] = Some((at, found));
        Ok(found.filter(|(start, _)| *start == at).map(|(_, end)| end))
    }

    fn groups_of(&self, probe: usize) -> Result<Match, Fail> {
        let regex = self.grammar.expression(probe)?;
        match search(regex, &self.code, self.from, self.grammar.unicode) {
            Some(found) if found.start() == self.from => Ok(found),
            _ => Err(Fail::Error),
        }
    }

    fn group(&self, found: &Match, index: usize) -> Option<Vec<u16>> {
        found.group(index).map(|range| self.code[range].to_vec())
    }

    fn enter(&mut self, state: usize, place: usize) -> Result<Option<usize>, Fail> {
        let grammar = self.grammar.clone();
        let entering = &grammar.states[state];
        let begin = entering.begin.ok_or_else(|| Fail::Error)?;
        let after_dot = entering.begin_keywords && self.from > 0 && self.code[self.from - 1] == u16::from(b'.');
        if after_dot || self.is_turned_down(state, begin, Some(place))? {
            return Ok(None);
        }
        let matched = self.code[self.from..self.to].to_vec();
        if entering.skip {
            self.held.extend_from_slice(&matched);
        } else {
            if entering.exclude_begin {
                self.held.extend_from_slice(&matched);
            }
            self.flush()?;
            if !entering.return_begin && !entering.exclude_begin {
                self.held = matched;
            }
        }
        self.push(state, begin)?;
        Ok(Some(if entering.return_begin { self.from } else { self.to }))
    }

    fn leave(&mut self, probe: usize) -> Result<Option<usize>, Fail> {
        let grammar = self.grammar.clone();
        let mut ending = self.frame.clone();
        while let Some(frame) = ending.clone() {
            if self.is_end_of(frame.state, probe)? {
                break;
            }
            ending = if grammar.states[frame.state].ends_with_parent { frame.parent.clone() } else { None };
        }
        while let Some(frame) = ending.clone() {
            match &frame.parent {
                Some(parent) if grammar.states[frame.state].ends_parent => ending = Some(parent.clone()),
                _ => break,
            }
        }
        let Some(ending) = ending else { return Ok(None) };
        let current = &grammar.states[self.state()?];
        let matched = self.code[self.from..self.to].to_vec();
        match &current.end_paint {
            // An empty `endScope` is falsy: the end draws unscoped.
            Paint::Str(scope) if !scope.is_empty() => {
                self.flush()?;
                self.paint(&matched, scope)?;
            }
            Paint::Groups(groups) => {
                self.flush()?;
                self.paint_groups(groups, probe, &matched)?;
            }
            _ => {
                if current.skip {
                    self.held.extend_from_slice(&matched);
                } else {
                    if !current.return_end && !current.exclude_end {
                        self.held.extend_from_slice(&matched);
                    }
                    self.flush()?;
                    if current.exclude_end {
                        self.held = matched;
                    }
                }
            }
        }
        let mut closing = self.frame.clone();
        while !same(&closing, &ending.parent) {
            let Some(frame) = closing else { break };
            let state = &grammar.states[frame.state];
            if state.scope.is_some() {
                self.tree.close();
            }
            if !state.skip && !state.has_sub_language() {
                self.relevance += state.relevance;
            }
            closing = frame.parent.clone();
        }
        self.frame = ending.parent.clone();
        if let Some(starts) = grammar.states[ending.state].starts {
            self.push(starts, probe)?;
        }
        Ok(Some(if current.return_end { self.from } else { self.to }))
    }

    fn is_end_of(&mut self, state: usize, probe: usize) -> Result<bool, Fail> {
        let grammar = self.grammar.clone();
        let Some(end) = grammar.states[state].end else { return Ok(false) };
        if end != probe || grammar.probes[end].looks_back {
            let regex = grammar.expression(end)?;
            let rest = &self.code[self.from.min(self.code.len())..];
            if !search(regex, rest, 0, grammar.unicode).is_some_and(|found| found.start() == 0) {
                return Ok(false);
            }
        }
        Ok(!self.is_turned_down(state, probe, None)?)
    }

    fn is_turned_down(&mut self, state: usize, probe: usize, place: Option<usize>) -> Result<bool, Fail> {
        let grammar = self.grammar.clone();
        let mode = &grammar.states[state];
        let callback = if place.is_none() { mode.on_end } else { mode.on_begin };
        let Some(callback) = callback else { return Ok(false) };
        let found = self.groups_of(probe)?;
        let mut notes = mode.notes.borrow_mut();
        Ok(match callback {
            Callback::SameAsBeginBegin => {
                notes.insert("mark", self.group(&found, 1));
                false
            }
            Callback::SameAsBeginEnd => notes.get("mark").cloned().flatten() != self.group(&found, 1),
            Callback::ShebangBegin => found.start() > 0,
            Callback::GcodeBegin => {
                let at = found.start();
                at > 0 && !matches!(self.code[at - 1], 0x30..=0x39 | 0x5F)
            }
            Callback::HeredocBegin => {
                let label = self.group(&found, 1).filter(|label| !label.is_empty()).or_else(|| self.group(&found, 2));
                notes.insert("_beginMatch", label);
                false
            }
            Callback::HeredocEnd => notes.get("_beginMatch").cloned().flatten() != self.group(&found, 1),
            Callback::JsxOpeningTag => self.not_an_opening_tag(&found),
        })
    }

    fn not_an_opening_tag(&self, found: &Match) -> bool {
        let code = &self.code;
        let after = found.end();
        let mut ignored = false;
        match code.get(after).copied() {
            Some(0x3C | 0x2C) => return true,
            Some(0x3E) => {
                let mut tag: Vec<u16> = "</".encode_utf16().collect();
                tag.extend_from_slice(&code[(found.start() + 1).min(after)..after]);
                let closes = code.len() >= after + tag.len() && code[after..].windows(tag.len()).any(|window| window == tag.as_slice());
                if !closes {
                    ignored = true;
                }
            }
            _ => {}
        }
        let rest = &code[after.min(code.len())..];
        let spaces = rest.iter().take_while(|&&unit| is_js_space(unit)).count();
        if rest.get(spaces) == Some(&u16::from(b'=')) {
            return true;
        }
        let extends: Vec<u16> = "extends".encode_utf16().collect();
        if spaces > 0 && rest[spaces..].starts_with(&extends) && rest.get(spaces + extends.len()).is_some_and(|&unit| is_js_space(unit)) {
            return true;
        }
        ignored
    }

    fn push(&mut self, state: usize, probe: usize) -> Result<(), Fail> {
        let grammar = self.grammar.clone();
        let entering = &grammar.states[state];
        if let Some(scope) = &entering.scope {
            self.tree.open(grammar.named(scope), &self.hl.budget)?;
        }
        match &entering.begin_paint {
            Paint::Str(scope) => {
                let held = std::mem::take(&mut self.held);
                self.paint(&held, scope)?;
            }
            Paint::Groups(groups) => {
                let held = self.held.clone();
                self.paint_groups(groups, probe, &held)?;
            }
            Paint::None => {}
        }
        self.frame = Some(Rc::new(Frame { state, parent: self.frame.take() }));
        Ok(())
    }

    fn paint(&mut self, text: &[u16], scope: &str) -> Result<(), Fail> {
        if !text.is_empty() {
            self.tree.open(scope, &self.hl.budget)?;
            self.tree.add(text, &self.hl.budget)?;
            self.tree.close();
        }
        Ok(())
    }

    fn paint_groups(&mut self, groups: &[(usize, Option<String>)], probe: usize, text: &[u16]) -> Result<(), Fail> {
        let found = self.groups_of(probe)?;
        let spelled: Vec<u16> = groups.iter().flat_map(|(index, _)| self.group(&found, *index).unwrap_or_default()).collect();
        if spelled != text {
            return Err(Fail::Error);
        }
        for (index, scope) in groups {
            let part = self.group(&found, *index).unwrap_or_default();
            match scope {
                Some(scope) => self.paint(&part, scope)?,
                None => {
                    self.held = part;
                    self.paint_keywords()?;
                }
            }
        }
        self.held.clear();
        Ok(())
    }

    fn flush(&mut self) -> Result<(), Fail> {
        let grammar = self.grammar.clone();
        let state = &grammar.states[self.state()?];
        match &state.sub_language {
            None => self.paint_keywords()?,
            Some(sub) => {
                if !self.held.is_empty() {
                    let held = std::mem::take(&mut self.held);
                    let carried = match sub {
                        SubLang::Str(name) => self.left.get(name).cloned().flatten(),
                        _ => None,
                    };
                    match self.hl.read_sub(&held, sub, carried)? {
                        Some(read) => {
                            if let SubLang::Str(name) = sub {
                                self.left.insert(name.clone(), read.frame.clone());
                            }
                            if state.relevance > 0.0 {
                                self.relevance += read.relevance;
                            }
                            self.tree.graft(read.tree, read.language.as_deref(), &self.hl.budget)?;
                        }
                        None => self.tree.add(&held, &self.hl.budget)?,
                    }
                }
            }
        }
        self.held.clear();
        Ok(())
    }

    fn paint_keywords(&mut self) -> Result<(), Fail> {
        let grammar = self.grammar.clone();
        let state = &grammar.states[self.state()?];
        let held = std::mem::take(&mut self.held);
        let (Some(keywords), Some(words)) = (&state.keywords, &state.words) else {
            return self.tree.add(&held, &self.hl.budget);
        };
        let mut done = 0usize;
        let mut last = 0usize;
        while let Some(found) = search(words, &held, last, grammar.unicode) {
            last = found.end();
            let text = String::from_utf16_lossy(&held[found.range()]);
            let key = if grammar.case_insensitive { text.to_lowercase() } else { text };
            if let Some(keyword) = keywords.get(&key) {
                let uses = self.uses.entry(key).or_insert(0);
                *uses += 1;
                if *uses <= SCORED_USES {
                    self.relevance += keyword.worth;
                }
                self.tree.add(&held[done.min(found.start())..found.start()], &self.hl.budget)?;
                done = found.start();
                if !keyword.unseen {
                    self.paint(&held[found.range()], &keyword.scope)?;
                    done = last;
                }
            }
            if found.start() == found.end() {
                let astral = grammar.unicode
                    && (0xD800..0xDC00).contains(&held.get(found.start()).copied().unwrap_or(0))
                    && held.get(found.start() + 1).is_some_and(|unit| (0xDC00..0xE000).contains(unit));
                last += if astral { 2 } else { 1 };
            }
        }
        self.tree.add(&held[done.min(held.len())..], &self.hl.budget)
    }
}
