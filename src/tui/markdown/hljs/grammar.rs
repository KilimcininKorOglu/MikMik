use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashMap;
use std::sync::LazyLock;

use regress::Regex;

use super::data::{flag, get, Callback, Contained, Kw, ModeKey, Pat, RawMode, ScopeVal, SubLang, DATA};

pub(super) type Set = [u8; 131];
pub(super) const NON_ASCII: usize = 128;
pub(super) const END: usize = 129;
pub(super) const SEPARATOR: usize = 130;
const NONE: Set = {
    let mut set = [0u8; 131];
    set[SEPARATOR] = 0xf;
    set
};
const ALL: Set = [0xf; 131];

fn or(a: &Set, b: &Set) -> Set {
    std::array::from_fn(|i| a[i] | b[i])
}

fn and(a: &Set, b: &Set) -> Set {
    std::array::from_fn(|i| a[i] & b[i])
}

fn set_of(nibble: impl Fn(u8) -> u8, non_ascii: u8, end: u8) -> Set {
    let mut set = NONE;
    for code in 0..128u8 {
        set[code as usize] = nibble(code);
    }
    set[NON_ASCII] = non_ascii;
    set[END] = end;
    set
}

fn is_word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

pub(super) const PLAIN: ModeKey = ModeKey::MAX;
static PLAIN_MODE: LazyLock<RawMode> = LazyLock::new(|| RawMode { disable_autodetect: Some(Some(true)), ..RawMode::default() });

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Reach {
    starts: Set,
    passes: Set,
}

const EVERY: Reach = Reach { starts: ALL, passes: ALL };

struct Openings {
    flags: String,
    known: RefCell<HashMap<String, Reach>>,
}

struct Cursor {
    src: Vec<char>,
    at: usize,
}

fn is_line_terminator(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

fn class_end(src: &[char], at: usize) -> Option<usize> {
    let mut i = at + 1;
    loop {
        match src.get(i)? {
            '\\' => {
                src.get(i + 1)?;
                i += 2;
            }
            ']' => return Some(i + 1),
            _ => i += 1,
        }
    }
}

impl Cursor {
    fn take_atom(&mut self) -> Option<String> {
        let src = &self.src;
        let at = self.at;
        if at >= src.len() {
            return None;
        }
        let hex = |i: usize| src.get(i).is_some_and(char::is_ascii_hexdigit);
        let len = match src[at] {
            '\\' => match src.get(at + 1) {
                None => 1,
                Some(&next) => {
                    let braced = matches!(next, 'p' | 'P' | 'u') && src.get(at + 2) == Some(&'{');
                    let closing = |from: usize, close: char| (from..src.len()).find(|&i| src[i] == close);
                    if let Some(close) = braced.then(|| closing(at + 3, '}')).flatten() {
                        close + 1 - at
                    } else if next == 'u' && (at + 2..at + 6).all(hex) {
                        let end = at + 6;
                        let pair = src.get(end) == Some(&'\\')
                            && src.get(end + 1) == Some(&'u')
                            && src.get(end + 2).is_some_and(|c| matches!(c, 'D' | 'd'))
                            && src.get(end + 3).is_some_and(|c| matches!(c, 'C'..='F' | 'c'..='f'))
                            && src.get(end + 4).is_some_and(|c| !is_line_terminator(*c))
                            && src.get(end + 5).is_some_and(|c| !is_line_terminator(*c));
                        if pair {
                            12
                        } else {
                            6
                        }
                    } else if next == 'x' && hex(at + 2) && hex(at + 3) {
                        4
                    } else if next == 'c' && src.get(at + 2).is_some_and(char::is_ascii_alphabetic) {
                        3
                    } else if let Some(close) = (next == 'k' && src.get(at + 2) == Some(&'<')).then(|| closing(at + 3, '>')).flatten() {
                        close + 1 - at
                    } else if next.is_ascii_digit() {
                        let mut end = at + 1;
                        while src.get(end).is_some_and(char::is_ascii_digit) {
                            end += 1;
                        }
                        end - at
                    } else {
                        2
                    }
                }
            },
            '[' => class_end(src, at).map_or(1, |end| end - at),
            '(' if src.get(at + 1) == Some(&'?') => match src.get(at + 2) {
                Some('=' | '!') => 3,
                Some('<') if matches!(src.get(at + 3), Some('=' | '!')) => 4,
                Some('<') => (at + 3..src.len()).find(|&i| src[i] == '>').map_or(1, |close| close + 1 - at),
                _ => {
                    let mut i = at + 2;
                    while src.get(i).is_some_and(|c| c.is_ascii_lowercase() || *c == '-') {
                        i += 1;
                    }
                    if src.get(i) == Some(&':') {
                        i + 1 - at
                    } else {
                        1
                    }
                }
            },
            _ => 1,
        };
        self.at = at + len;
        Some(src[at..at + len].iter().collect())
    }

    fn take_quantifier(&mut self) -> Option<(char, Option<String>)> {
        let src = &self.src;
        let at = self.at;
        let first = *src.get(at)?;
        let (len, digits) = match first {
            '*' | '+' | '?' => (1, None),
            '{' => {
                let mut i = at + 1;
                while src.get(i).is_some_and(char::is_ascii_digit) {
                    i += 1;
                }
                if i == at + 1 {
                    return None;
                }
                let digits: String = src[at + 1..i].iter().collect();
                if src.get(i) == Some(&',') {
                    i += 1;
                    while src.get(i).is_some_and(char::is_ascii_digit) {
                        i += 1;
                    }
                }
                if src.get(i) != Some(&'}') {
                    return None;
                }
                (i + 1 - at, Some(digits))
            }
            _ => return None,
        };
        let mut end = at + len;
        if src.get(end) == Some(&'?') {
            end += 1;
        }
        self.at = end;
        Some((first, digits))
    }

    fn skip_plain(&mut self) {
        loop {
            match self.src.get(self.at) {
                None | Some('(' | ')' | '|') => return,
                Some('\\') => {
                    if self.at + 1 >= self.src.len() {
                        return;
                    }
                    self.at += 2;
                }
                Some('[') => match class_end(&self.src, self.at) {
                    Some(end) => self.at = end,
                    None => return,
                },
                Some(_) => self.at += 1,
            }
        }
    }
}

fn number(text: &str) -> f64 {
    text.parse().unwrap_or(f64::NAN)
}

impl Openings {
    fn of(&self, source: &str) -> Result<Set, String> {
        if !self.flags.contains('u') && ["\\p{", "\\P{", "\\u{", "\\k<"].iter().any(|escape| source.contains(escape)) {
            return Ok(ALL);
        }
        let mut cursor = Cursor { src: source.chars().collect(), at: 0 };
        let reach = self.choice(&mut cursor, ALL)?;
        Ok(or(&reach.starts, &reach.passes))
    }

    fn choice(&self, cursor: &mut Cursor, open: Set) -> Result<Reach, String> {
        let (mut starts, mut passes, mut now) = (NONE, NONE, open);
        loop {
            if now == NONE {
                cursor.skip_plain();
            }
            let token = match cursor.take_atom() {
                Some(token) if token != ")" => token,
                _ => return Ok(Reach { starts, passes: or(&passes, &now) }),
            };
            if token == "|" {
                passes = or(&passes, &now);
                now = open;
            } else if now != NONE {
                let atom = if token.starts_with('(') { self.group(cursor, &token)? } else { self.single(&token)? };
                let quantifier = cursor.take_quantifier();
                starts = or(&starts, &and(&now, &atom.starts));
                let needed = match &quantifier {
                    None => true,
                    Some(('+', _)) => true,
                    Some((_, Some(digits))) => {
                        let count = number(digits);
                        count != 0.0 && !count.is_nan()
                    }
                    _ => false,
                };
                if needed {
                    now = and(&now, &atom.passes);
                }
            } else if token.starts_with('(') {
                self.choice(cursor, NONE)?;
            }
        }
    }

    fn group(&self, cursor: &mut Cursor, token: &str) -> Result<Reach, String> {
        let inner = self.choice(cursor, ALL)?;
        if token == "(?=" {
            return Ok(Reach { starts: NONE, passes: or(&inner.starts, &inner.passes) });
        }
        if token.ends_with('=') || token.ends_with('!') {
            return Ok(Reach { starts: NONE, passes: ALL });
        }
        let chars: Vec<char> = token.chars().collect();
        if chars.windows(2).any(|pair| (pair[0].is_ascii_lowercase() || pair[0] == '-') && pair[1] == ':') {
            return Ok(EVERY);
        }
        Ok(inner)
    }

    fn single(&self, atom: &str) -> Result<Reach, String> {
        if let Some(known) = self.known.borrow().get(atom) {
            return Ok(*known);
        }
        let reach = self.atom(atom)?;
        self.known.borrow_mut().insert(atom.to_string(), reach);
        Ok(reach)
    }

    fn atom(&self, atom: &str) -> Result<Reach, String> {
        if let Some(passes) = zero_width(atom) {
            return Ok(Reach { starts: NONE, passes });
        }
        let chars: Vec<char> = atom.chars().collect();
        if chars.len() >= 2 && chars[0] == '\\' && (chars[1].is_ascii_digit() || (chars[1] == 'k' && chars.get(2) == Some(&'<'))) {
            return Ok(EVERY);
        }
        let printable = |c: char| (' '..='~').contains(&c);
        let literal = match chars.as_slice() {
            [c] if printable(*c) && *c != '.' => Some(*c),
            ['\\', c] if printable(*c) && !is_word(*c) => Some(*c),
            _ => None,
        };
        if let Some(c) = literal {
            if self.flags != "miu" {
                let mut starts = NONE;
                if self.flags == "mi" {
                    starts[c.to_ascii_lowercase() as usize] = 0xf;
                    starts[c.to_ascii_uppercase() as usize] = 0xf;
                } else {
                    starts[c as usize] = 0xf;
                }
                return Ok(Reach { starts, passes: NONE });
            }
        }
        let wide = chars.iter().any(|c| !c.is_ascii())
            || atom.starts_with("[^")
            || atom.starts_with('.')
            || chars.windows(2).any(|pair| pair[0] == '\\' && (pair[1].is_ascii_digit() || "sSwWdDpPuUxX".contains(pair[1])))
            || self.flags == "miu";
        let source = if matches!(atom, "{" | "}" | "]") { format!("\\{atom}") } else { atom.to_string() };
        let regex = Regex::with_flags(&source, self.flags.as_str()).map_err(|error| error.to_string())?;
        let found = set_of(|code| if regex.find(char::from(code).encode_utf8(&mut [0u8; 4])).is_some() { 0xf } else { 0 }, if wide { 0xf } else { 0 }, 0);
        let escape = ["\\p", "\\P", "\\u", "\\c"].iter().any(|prefix| atom.starts_with(prefix));
        Ok(Reach { starts: if found == NONE || escape { ALL } else { found }, passes: NONE })
    }
}

fn zero_width(atom: &str) -> Option<Set> {
    let word = |code: u8| is_word(code as char);
    Some(match atom {
        "^" => set_of(|_| 0x9, 0x9, 0x9),
        "$" => set_of(|code| if matches!(code, b'\n' | b'\r') { 0xf } else { 0 }, 0, 0xf),
        "\\b" => set_of(|code| if word(code) { 0xd } else { 0xa }, 0xf, 0xa),
        "\\B" => set_of(|code| if word(code) { 0xa } else { 0xd }, 0xf, 0xd),
        _ => return None,
    })
}

pub(super) struct Probe {
    pub source: String,
    pub looks_back: bool,
    expression: OnceCell<Regex>,
    reach: OnceCell<Set>,
}

#[derive(Clone, Debug)]
pub(super) enum Paint {
    None,
    Str(String),
    Groups(Vec<(usize, Option<String>)>),
}

pub(super) struct Rule {
    pub probe: usize,
    pub enters: Option<usize>,
    pub is_refusal: bool,
}

pub(super) struct Keyword {
    pub scope: String,
    pub worth: f64,
    pub unseen: bool,
}

pub(super) struct State {
    pub depth: usize,
    pub scope: Option<String>,
    pub relevance: f64,
    pub begin: Option<usize>,
    pub end: Option<usize>,
    pub ends: Vec<usize>,
    pub begin_paint: Paint,
    pub end_paint: Paint,
    pub keywords: Option<HashMap<String, Keyword>>,
    pub words: Option<Regex>,
    pub inner: Vec<usize>,
    pub starts: Option<usize>,
    pub rules: Vec<Rule>,
    pub cuts: RefCell<Vec<usize>>,
    pub notes: RefCell<HashMap<&'static str, Option<Vec<u16>>>>,
    openings: OnceCell<Set>,
    pub skip: bool,
    pub exclude_begin: bool,
    pub exclude_end: bool,
    pub return_begin: bool,
    pub return_end: bool,
    pub ends_with_parent: bool,
    pub ends_parent: bool,
    pub starts_blanks: bool,
    pub begin_keywords: bool,
    pub sub_language: Option<SubLang>,
    pub on_begin: Option<Callback>,
    pub on_end: Option<Callback>,
}

impl State {
    fn new(mode: &RawMode, depth: usize) -> State {
        let sub_language = match get(&mode.sub_language) {
            None | Some(SubLang::Null) => None,
            Some(other) => Some(other.clone()),
        };
        State {
            depth,
            scope: None,
            relevance: 1.0,
            begin: None,
            end: None,
            ends: Vec::new(),
            begin_paint: Paint::None,
            end_paint: Paint::None,
            keywords: None,
            words: None,
            inner: Vec::new(),
            starts: None,
            rules: Vec::new(),
            cuts: RefCell::new(vec![0]),
            notes: RefCell::new(HashMap::new()),
            openings: OnceCell::new(),
            skip: flag(&mode.skip),
            exclude_begin: flag(&mode.exclude_begin),
            exclude_end: flag(&mode.exclude_end),
            return_begin: flag(&mode.return_begin),
            return_end: flag(&mode.return_end),
            ends_with_parent: flag(&mode.ends_with_parent),
            ends_parent: flag(&mode.ends_parent),
            starts_blanks: flag(&mode.starts_blanks),
            begin_keywords: get(&mode.begin_keywords).is_some_and(|words| !words.is_empty()),
            sub_language,
            on_begin: get(&mode.on_begin).copied(),
            on_end: get(&mode.on_end).copied(),
        }
    }

    pub(super) fn has_sub_language(&self) -> bool {
        match &self.sub_language {
            Some(SubLang::Str(name)) => !name.is_empty(),
            Some(_) => true,
            None => false,
        }
    }
}

const SCORING: [&str; 11] = ["and", "for", "if", "in", "list", "not", "of", "or", "parent", "then", "value"];

pub(super) struct Grammar {
    pub case_insensitive: bool,
    pub unicode: bool,
    flags: String,
    scopes: HashMap<String, String>,
    openings: Openings,
    pub root: usize,
    pub probes: Vec<Probe>,
    pub states: Vec<State>,
    local: Vec<RawMode>,
    pub is_broken: Cell<bool>,
    pub is_plain: bool,
}

#[derive(Default)]
struct Build {
    state_of: HashMap<ModeKey, usize>,
    variants: HashMap<ModeKey, Vec<ModeKey>>,
    probe_ids: HashMap<String, usize>,
}

enum PaintArg {
    None,
    Str(String),
    Groups(Vec<(usize, Option<String>)>),
}

fn renumber(source: &str, by: usize) -> String {
    let chars: Vec<char> = source.chars().collect();
    let mut out = String::with_capacity(source.len());
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '\\' if chars.get(i + 1).is_some_and(|c| ('1'..='9').contains(c)) => {
                let mut end = i + 2;
                while chars.get(end).is_some_and(char::is_ascii_digit) {
                    end += 1;
                }
                let digits: String = chars[i + 1..end].iter().collect();
                out.push('\\');
                out.push_str(&(digits.parse::<f64>().unwrap_or(0.0) + by as f64).to_string());
                i = end;
            }
            '\\' if i + 1 < chars.len() => {
                out.push('\\');
                out.push(chars[i + 1]);
                i += 2;
            }
            '[' => match class_end(&chars, i) {
                Some(end) => {
                    out.extend(&chars[i..end]);
                    i = end;
                }
                None => {
                    out.push('[');
                    i += 1;
                }
            },
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    out
}

impl Grammar {
    pub(super) fn new(root: ModeKey) -> Result<Grammar, String> {
        let mode = mode_of(root, &[]);
        let case_insensitive = flag(&mode.case_insensitive);
        let unicode = flag(&mode.unicode_regex);
        let flags = format!("m{}{}", if case_insensitive { "i" } else { "" }, if unicode { "u" } else { "" });
        let scopes = get(&mode.class_name_aliases).map(|aliases| aliases.iter().cloned().collect()).unwrap_or_default();
        if get(&mode.contains).is_some_and(|contains| contains.iter().any(|entry| matches!(entry, Contained::SelfRef))) {
            return Err("ERR: contains `self` is not supported at the top-level of a language.  See documentation.".into());
        }
        let mut grammar = Grammar {
            case_insensitive,
            unicode,
            openings: Openings { flags: flags.clone(), known: RefCell::new(HashMap::new()) },
            flags,
            scopes,
            root: 0,
            probes: Vec::new(),
            states: Vec::new(),
            local: Vec::new(),
            is_broken: Cell::new(false),
            is_plain: root == PLAIN,
        };
        let mut build = Build::default();
        grammar.root = grammar.state_of(&mut build, root, None)?;
        Ok(grammar)
    }

    fn mode(&self, key: ModeKey) -> &RawMode {
        mode_of(key, &self.local)
    }

    fn add_mode(&mut self, mode: RawMode) -> ModeKey {
        self.local.push(mode);
        (DATA.modes.len() + self.local.len() - 1) as ModeKey
    }

    pub(super) fn named<'a>(&'a self, scope: &'a str) -> &'a str {
        match self.scopes.get(scope) {
            Some(alias) if !alias.is_empty() => alias,
            _ => scope,
        }
    }

    fn probe_of(&mut self, build: &mut Build, source: &str) -> usize {
        if let Some(&id) = build.probe_ids.get(source) {
            return id;
        }
        let id = self.probes.len();
        let looks_back = source.contains("\\b") || source.contains("\\B") || source.contains('^') || source.contains("(?<=") || source.contains("(?<!");
        self.probes.push(Probe { source: source.to_string(), looks_back, expression: OnceCell::new(), reach: OnceCell::new() });
        build.probe_ids.insert(source.to_string(), id);
        id
    }

    pub(super) fn expression(&self, probe: usize) -> Result<&Regex, String> {
        let probe = &self.probes[probe];
        if let Some(regex) = probe.expression.get() {
            return Ok(regex);
        }
        match Regex::with_flags(&probe.source, self.flags.as_str()) {
            Ok(regex) => Ok(probe.expression.get_or_init(|| regex)),
            Err(error) => {
                self.is_broken.set(true);
                Err(error.to_string())
            }
        }
    }

    pub(super) fn reach(&self, probe: usize) -> Result<&Set, String> {
        let probe = &self.probes[probe];
        if let Some(set) = probe.reach.get() {
            return Ok(set);
        }
        match self.openings.of(&probe.source) {
            Ok(set) => Ok(probe.reach.get_or_init(|| set)),
            Err(error) => {
                self.is_broken.set(true);
                Err(error)
            }
        }
    }

    pub(super) fn state_openings(&self, state: usize) -> Result<&Set, String> {
        let state = &self.states[state];
        if let Some(set) = state.openings.get() {
            return Ok(set);
        }
        let mut set = NONE;
        for rule in &state.rules {
            set = or(&set, self.reach(rule.probe)?);
        }
        Ok(state.openings.get_or_init(|| set))
    }

    fn state_of(&mut self, build: &mut Build, key: ModeKey, parent: Option<usize>) -> Result<usize, String> {
        if let Some(&id) = build.state_of.get(&key) {
            return Ok(id);
        }
        let effective = if get(&self.mode(key).before_match).is_some_and(Pat::truthy) { self.before_match(key)? } else { key };
        let depth = parent.map_or(0, |parent| self.states[parent].depth) + 1;
        if depth > 1000 {
            return Err("a mode holds itself without end".into());
        }
        let id = self.states.len();
        let mode = self.mode(effective).clone();
        self.states.push(State::new(&mode, depth));
        build.state_of.insert(key, id);
        let truthy = |pat: &super::data::Field<Pat>| get(pat).is_some_and(Pat::truthy);
        if truthy(&mode.match_) && (truthy(&mode.begin) || truthy(&mode.end)) {
            return Err("begin & end are not supported with match".into());
        }
        let mut keywords = get(&mode.keywords).cloned();
        let scope = match get(&mode.class_name) {
            Some(value) => Some(value.clone()),
            None => get(&mode.scope).cloned(),
        };
        let scope_object = matches!(scope, Some(ScopeVal::Map(_)));
        let mut relevance = get(&mode.relevance).copied().unwrap_or(1.0);
        let begin = if truthy(&mode.match_) { get(&mode.match_) } else { get(&mode.begin) }.cloned();
        let begin_scope = if scope_object { scope.clone() } else { get(&mode.begin_scope).cloned() };
        let (mut begin, begin_paint) =
            self.painted(begin, begin_scope, flag(&mode.skip) || flag(&mode.exclude_begin) || flag(&mode.return_begin))?;
        if parent.is_some() {
            if let Some(words) = get(&mode.begin_keywords).filter(|words| !words.is_empty()) {
                begin = Some(Pat::Str(format!(r"\b({})(?!\.)(?:\b|(?=\s))", words.replace(' ', "|"))));
                if !keywords.as_ref().is_some_and(Kw::truthy) {
                    keywords = Some(Kw::Str(words.clone()));
                }
                relevance = get(&mode.relevance).copied().unwrap_or(0.0);
            }
        }
        let (end, end_paint) =
            self.painted(get(&mode.end).cloned(), get(&mode.end_scope).cloned(), flag(&mode.skip) || flag(&mode.exclude_end) || flag(&mode.return_end))?;
        let (mut table, mut words) = (None, None);
        if let Some(keywords) = keywords.filter(Kw::truthy) {
            let pattern = match &keywords {
                Kw::Obj { pattern: Some(pattern), has_pattern: true, .. } if pattern.truthy() => pattern.source().to_string(),
                _ => r"\w+".to_string(),
            };
            let mut learnt = HashMap::new();
            self.learn(&keywords, "keyword", &mut learnt)?;
            table = Some(learnt);
            words = Some(Regex::with_flags(&pattern, self.flags.as_str()).map_err(|error| error.to_string())?);
        }
        let source = |pat: &Option<Pat>| match pat {
            Some(pat) if pat.truthy() => pat.probe_source().to_string(),
            _ => String::new(),
        };
        let (mut begin_probe, mut end_probe, mut ends) = (None, None, Vec::new());
        if let Some(parent) = parent {
            begin_probe = Some(self.probe_of(build, &source(&begin)));
            let ends_with_parent = flag(&mode.ends_with_parent);
            if end.as_ref().is_some_and(Pat::truthy) || !ends_with_parent {
                let probe = self.probe_of(build, &source(&end));
                end_probe = Some(probe);
                ends.push(probe);
            }
            if ends_with_parent {
                ends.extend(self.states[parent].ends.iter().copied());
            }
        }
        {
            let state = &mut self.states[id];
            state.scope = match &scope {
                Some(ScopeVal::Str(scope)) if !scope.is_empty() => Some(scope.clone()),
                _ => None,
            };
            state.relevance = relevance;
            state.begin_paint = match begin_paint {
                PaintArg::None => Paint::None,
                PaintArg::Str(scope) => Paint::Str(scope),
                PaintArg::Groups(groups) => Paint::Groups(groups),
            };
            state.end_paint = match end_paint {
                PaintArg::None => Paint::None,
                PaintArg::Str(scope) => Paint::Str(scope),
                PaintArg::Groups(groups) => Paint::Groups(groups),
            };
            state.keywords = table;
            state.words = words;
            state.begin = begin_probe;
            state.end = end_probe;
            state.ends = ends;
        }
        if let Paint::Str(scope) = &self.states[id].begin_paint {
            let named = self.named(scope).to_string();
            self.states[id].begin_paint = Paint::Str(named);
        }
        let mut spelled = Vec::new();
        for entry in get(&mode.contains).cloned().unwrap_or_default() {
            match entry {
                Contained::SelfRef => spelled.extend(self.spelled_out(build, key)),
                Contained::Mode(inner) => spelled.extend(self.spelled_out(build, inner)),
                Contained::List(items) => {
                    for item in items {
                        match item {
                            Contained::Mode(inner) => spelled.push(inner),
                            Contained::SelfRef => spelled.push(key),
                            Contained::List(_) => return Err("a nested list holds no modes".into()),
                        }
                    }
                }
            }
        }
        let mut inner = Vec::with_capacity(spelled.len());
        for mode_key in spelled {
            inner.push(self.state_of(build, mode_key, Some(id))?);
        }
        self.states[id].inner = inner;
        let illegal: Vec<Pat> = match get(&mode.illegal) {
            Some(Pat::List(items)) => {
                if matches!(items.last(), Some(Pat::Falsy)) {
                    return Err("illegal takes expressions".into());
                }
                items.clone()
            }
            Some(pat) if pat.truthy() => vec![pat.clone()],
            _ => Vec::new(),
        };
        let starts = match get(&mode.starts) {
            Some(&starts) => Some(self.state_of(build, starts, parent)?),
            None => None,
        };
        let mut rules = Vec::new();
        for &inner in &self.states[id].inner {
            let probe = self.states[inner].begin.ok_or("a mode it holds has no begin")?;
            rules.push(Rule { probe, enters: Some(inner), is_refusal: false });
        }
        for &probe in &self.states[id].ends {
            rules.push(Rule { probe, enters: None, is_refusal: false });
        }
        for pat in illegal {
            let probe = self.probe_of(build, pat.probe_source());
            rules.push(Rule { probe, enters: None, is_refusal: true });
        }
        let state = &mut self.states[id];
        state.starts = starts;
        state.rules = rules;
        Ok(id)
    }

    fn spelled_out(&mut self, build: &mut Build, key: ModeKey) -> Vec<ModeKey> {
        let mode = self.mode(key).clone();
        if let Some(variants) = get(&mode.variants) {
            if let Some(known) = build.variants.get(&key) {
                return known.clone();
            }
            let base = mode.inherit(&RawMode { variants: Some(None), ..RawMode::default() });
            let list: Vec<ModeKey> = variants
                .iter()
                .map(|&variant| {
                    let merged = base.inherit(self.mode(variant));
                    self.add_mode(merged)
                })
                .collect();
            build.variants.insert(key, list.clone());
            return list;
        }
        if self.ends_with_parent_deep(key) && !build.state_of.contains_key(&key) {
            let starts = match get(&mode.starts).copied() {
                Some(starts) if !build.state_of.contains_key(&starts) => {
                    let copy = self.mode(starts).clone();
                    Some(self.add_mode(copy))
                }
                other => other,
            };
            let copy = mode.inherit(&RawMode { starts: Some(starts), ..RawMode::default() });
            return vec![self.add_mode(copy)];
        }
        vec![key]
    }

    fn ends_with_parent_deep(&self, key: ModeKey) -> bool {
        let mode = self.mode(key);
        flag(&mode.ends_with_parent) || get(&mode.starts).is_some_and(|&starts| self.ends_with_parent_deep(starts))
    }

    fn before_match(&mut self, key: ModeKey) -> Result<ModeKey, String> {
        let mode = self.mode(key).clone();
        if get(&mode.starts).is_some() {
            return Err("beforeMatch cannot be used with starts".into());
        }
        let inner = mode.inherit(&RawMode { before_match: Some(None), ends_parent: Some(Some(true)), ..RawMode::default() });
        let inner = self.add_mode(inner);
        let starts = RawMode { relevance: Some(Some(0.0)), contains: Some(Some(vec![Contained::Mode(inner)])), ..RawMode::default() };
        let starts = self.add_mode(starts);
        let target = if get(&mode.match_).is_some_and(Pat::truthy) { get(&mode.match_) } else { get(&mode.begin) };
        let begin = format!("{}(?={})", get(&mode.before_match).map_or("", Pat::source), target.map_or("", Pat::source));
        let outer = RawMode {
            keywords: Some(get(&mode.keywords).cloned()),
            begin: Some(Some(Pat::Str(begin))),
            relevance: Some(Some(0.0)),
            starts: Some(Some(starts)),
            ..RawMode::default()
        };
        Ok(self.add_mode(outer))
    }

    fn painted(&self, pattern: Option<Pat>, scope: Option<ScopeVal>, stays: bool) -> Result<(Option<Pat>, PaintArg), String> {
        let Some(Pat::List(items)) = &pattern else {
            let paint = match scope {
                Some(ScopeVal::Str(scope)) => PaintArg::Str(scope),
                _ => PaintArg::None,
            };
            return Ok((pattern, paint));
        };
        let scoped = match &scope {
            Some(ScopeVal::Str(scope)) => !scope.is_empty(),
            Some(ScopeVal::Map(_)) => true,
            _ => false,
        };
        if stays || !scoped {
            return Err("a list of expressions takes scopes by place, and stays put".into());
        }
        let mut groups = Vec::new();
        let mut count = 0usize;
        let mut joined = String::new();
        for (index, item) in items.iter().enumerate() {
            count += 1;
            let at = count;
            let named = match &scope {
                Some(ScopeVal::Map(map)) => map.iter().find(|(key, _)| *key == index + 1).map(|(_, scope)| scope.as_str()),
                _ => None,
            };
            groups.push((at, named.filter(|scope| !scope.is_empty()).map(|scope| self.named(scope).to_string())));
            let source = item.source();
            let probe = Regex::new(&format!("{source}|")).map_err(|error| error.to_string())?;
            count += probe.find("").map_or(0, |found| found.captures.len());
            joined.push('(');
            joined.push_str(&renumber(source, at));
            joined.push(')');
        }
        Ok((Some(Pat::Str(joined)), PaintArg::Groups(groups)))
    }

    fn learn(&self, keywords: &Kw, scope: &str, table: &mut HashMap<String, Keyword>) -> Result<(), String> {
        let words: Vec<&str> = match keywords {
            Kw::Obj { entries, .. } => {
                for (category, inner) in entries {
                    self.learn(inner, category, table)?;
                }
                return Ok(());
            }
            Kw::Falsy => return Err("keywords hold nothing".into()),
            Kw::Str(text) => text.split(' ').collect(),
            Kw::List(list) => list.iter().map(String::as_str).collect(),
        };
        let named = self.named(scope).to_string();
        let unseen = scope.starts_with('_');
        for word in words {
            let word = if self.case_insensitive { word.to_lowercase() } else { word.to_string() };
            let mut parts = word.split('|');
            let name = parts.next().unwrap_or("").to_string();
            let worth = parts.next().unwrap_or("");
            let entry = if !worth.is_empty() || SCORING.contains(&name.to_lowercase().as_str()) {
                Keyword { scope: named.clone(), worth: if worth.is_empty() { 0.0 } else { number(worth.trim()) }, unseen }
            } else {
                Keyword { scope: named.clone(), worth: 1.0, unseen }
            };
            table.insert(name, entry);
        }
        Ok(())
    }
}

fn mode_of(key: ModeKey, local: &[RawMode]) -> &RawMode {
    if key == PLAIN {
        return &PLAIN_MODE;
    }
    let key = key as usize;
    match DATA.modes.get(key) {
        Some(mode) => mode,
        None => &local[key - DATA.modes.len()],
    }
}

pub(super) fn raw(key: ModeKey) -> &'static RawMode {
    mode_of(key, &[])
}
