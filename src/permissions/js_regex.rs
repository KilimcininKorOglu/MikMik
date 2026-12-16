use std::cell::Cell;

const MAX_DEPTH: u32 = 3000;

pub(super) const NOTHING_TO_REPEAT: &str = "nothing to repeat";
const OUT_OF_ORDER_QUANTIFIER: &str = "numbers out of order in {} quantifier";
const MISSING_PAREN: &str = "missing )";
const UNMATCHED_PAREN: &str = "unmatched parentheses";
const UNRECOGNIZED_GROUP: &str = "unrecognized character after (?";
const BAD_GROUP_NAME: &str = "invalid group specifier name";
const DUPLICATE_GROUP_NAME: &str = "duplicate group specifier name";
const MISSING_BRACKET: &str = "missing terminating ] for character class";
const RANGE_OUT_OF_ORDER: &str = "range out of order in character class";
const TRAILING_BACKSLASH: &str = "\\ at end of pattern";
const BAD_NAMED_BACKREFERENCE: &str = "invalid \\k<> named backreference";
const BAD_MODIFIER: &str = "invalid regular expression modifier";

#[derive(Debug)]
pub(super) struct Overflow;

type Run = Result<bool, Overflow>;
type Caps = Vec<Option<(usize, usize)>>;

pub(super) fn is_space(unit: u16) -> bool {
    matches!(unit, 0x09..=0x0D | 0x20 | 0xA0 | 0x1680 | 0x2000..=0x200A | 0x2028 | 0x2029 | 0x202F | 0x205F | 0x3000 | 0xFEFF)
}

trait Ascii {
    fn to_ascii_uppercase(&self) -> u16;
    fn to_ascii_lowercase(&self) -> u16;
    fn is_ascii_lowercase(&self) -> bool;
    fn is_ascii_digit(&self) -> bool;
    fn is_ascii_alphabetic(&self) -> bool;
    fn is_ascii_alphanumeric(&self) -> bool;
}

impl Ascii for u16 {
    fn to_ascii_uppercase(&self) -> u16 {
        u8::try_from(*self).map_or(*self, |byte| u16::from(byte.to_ascii_uppercase()))
    }
    fn to_ascii_lowercase(&self) -> u16 {
        u8::try_from(*self).map_or(*self, |byte| u16::from(byte.to_ascii_lowercase()))
    }
    fn is_ascii_lowercase(&self) -> bool {
        u8::try_from(*self).is_ok_and(|byte| byte.is_ascii_lowercase())
    }
    fn is_ascii_digit(&self) -> bool {
        u8::try_from(*self).is_ok_and(|byte| byte.is_ascii_digit())
    }
    fn is_ascii_alphabetic(&self) -> bool {
        u8::try_from(*self).is_ok_and(|byte| byte.is_ascii_alphabetic())
    }
    fn is_ascii_alphanumeric(&self) -> bool {
        u8::try_from(*self).is_ok_and(|byte| byte.is_ascii_alphanumeric())
    }
}

fn is_line_terminator(unit: u16) -> bool {
    matches!(unit, 0x0A | 0x0D | 0x2028 | 0x2029)
}

fn is_word(unit: u16) -> bool {
    matches!(unit, 0x30..=0x39 | 0x41..=0x5A | 0x61..=0x7A | 0x5F)
}

pub(super) fn canonicalize(unit: u16) -> u16 {
    if unit < 0x80 {
        return unit.to_ascii_uppercase();
    }
    let Some(c) = char::from_u32(u32::from(unit)) else { return unit };
    let mut upper = c.to_uppercase();
    match (upper.next(), upper.next()) {
        (Some(single), None) if (0x80..=0xFFFF).contains(&u32::from(single)) => single as u16,
        _ => unit,
    }
}

#[derive(Clone, Copy)]
struct Flags {
    icase: bool,
    multiline: bool,
    dot_all: bool,
}

enum Set {
    Small(Vec<u16>),
    Big(Box<[u64; 1024]>),
}

impl Set {
    fn build(members: &[(u16, u16)], icase: bool) -> Set {
        let total: usize = members.iter().map(|(lo, hi)| usize::from(hi - lo) + 1).sum();
        let units = members.iter().flat_map(|&(lo, hi)| lo..=hi).map(|unit| if icase { canonicalize(unit) } else { unit });
        if total <= 256 {
            let mut small: Vec<u16> = units.collect();
            small.sort_unstable();
            small.dedup();
            Set::Small(small)
        } else {
            let mut bits = Box::new([0u64; 1024]);
            for unit in units {
                bits[usize::from(unit >> 6)] |= 1 << (unit & 63);
            }
            Set::Big(bits)
        }
    }

    fn contains(&self, unit: u16) -> bool {
        match self {
            Set::Small(members) => members.binary_search(&unit).is_ok(),
            Set::Big(bits) => bits[usize::from(unit >> 6)] & (1 << (unit & 63)) != 0,
        }
    }
}

struct Class {
    set: Set,
    negated: bool,
    icase: bool,
}

impl Class {
    fn matches(&self, unit: u16) -> bool {
        self.set.contains(if self.icase { canonicalize(unit) } else { unit }) != self.negated
    }
}

struct Repeat {
    node: Node,
    min: u32,
    max: u32,
    greedy: bool,
    captures: (usize, usize),
}

enum Node {
    Literal(Vec<u16>, bool),
    Any { dot_all: bool },
    Class(Box<Class>),
    Start { multiline: bool },
    End { multiline: bool },
    WordBoundary { negated: bool },
    Group(Box<Node>, Option<usize>),
    Seq(Vec<Node>),
    Alt(Vec<Node>),
    Repeat(Box<Repeat>),
    Look { node: Box<Node>, behind: bool, negated: bool },
    Backref { group: usize, icase: bool },
}

pub(super) struct JsRegex {
    node: Node,
    captures: usize,
    anchored: bool,
}

fn escape_ranges(kind: u16) -> Vec<(u16, u16)> {
    let base: &[(u16, u16)] = match kind.to_ascii_lowercase() {
        0x64 => &[(0x30, 0x39)],
        0x77 => &[(0x30, 0x39), (0x41, 0x5A), (0x5F, 0x5F), (0x61, 0x7A)],
        _ => &[
            (0x09, 0x0D), (0x20, 0x20), (0xA0, 0xA0), (0x1680, 0x1680), (0x2000, 0x200A),
            (0x2028, 0x2029), (0x202F, 0x202F), (0x205F, 0x205F), (0x3000, 0x3000), (0xFEFF, 0xFEFF),
        ],
    };
    if kind.is_ascii_lowercase() {
        return base.to_vec();
    }
    let mut out = Vec::new();
    let mut next = 0u32;
    for &(lo, hi) in base {
        if u32::from(lo) > next {
            out.push((next as u16, lo - 1));
        }
        next = u32::from(hi) + 1;
    }
    if next <= 0xFFFF {
        out.push((next as u16, 0xFFFF));
    }
    out
}

enum ClassAtom {
    Unit(u16),
    Escape(u16),
}

struct Parser<'a> {
    src: &'a [u16],
    pos: usize,
    captures: usize,
    total_captures: usize,
    named: bool,
    names: Vec<(Vec<u16>, usize)>,
}

fn hex(unit: u16) -> Option<u16> {
    char::from_u32(u32::from(unit))?.to_digit(16).map(|digit| digit as u16)
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<u16> {
        self.src.get(self.pos).copied()
    }

    fn at(&self, offset: usize) -> Option<u16> {
        self.src.get(self.pos + offset).copied()
    }

    fn scan(src: &[u16]) -> (usize, bool) {
        let (mut count, mut named, mut index, mut class) = (0, false, 0, false);
        while index < src.len() {
            match src[index] {
                0x5C => index += 1,
                0x5B => class = true,
                0x5D => class = false,
                0x28 if !class => {
                    if src.get(index + 1) != Some(&0x3F) {
                        count += 1;
                    } else if src.get(index + 2) == Some(&0x3C) && !matches!(src.get(index + 3), Some(0x3D | 0x21)) {
                        count += 1;
                        named = true;
                    }
                }
                _ => {}
            }
            index += 1;
        }
        (count, named)
    }

    fn disjunction(&mut self, flags: Flags) -> Result<Node, &'static str> {
        let mut alternatives = vec![self.alternative(flags)?];
        while self.peek() == Some(0x7C) {
            self.pos += 1;
            alternatives.push(self.alternative(flags)?);
        }
        Ok(if alternatives.len() == 1 { alternatives.pop().unwrap_or(Node::Seq(Vec::new())) } else { Node::Alt(alternatives) })
    }

    fn alternative(&mut self, flags: Flags) -> Result<Node, &'static str> {
        let mut seq: Vec<Node> = Vec::new();
        while !matches!(self.peek(), None | Some(0x7C | 0x29)) {
            let first_capture = self.captures + 1;
            let (mut atom, quantifiable) = self.term(flags)?;
            if let Some((min, max, greedy)) = self.quantifier()? {
                if !quantifiable {
                    return Err(NOTHING_TO_REPEAT);
                }
                atom = Node::Repeat(Box::new(Repeat { node: atom, min, max, greedy, captures: (first_capture, self.captures + 1) }));
            }
            match (seq.last_mut(), atom) {
                (Some(Node::Literal(units, icase)), Node::Literal(more, more_icase)) if *icase == more_icase => units.extend(more),
                (_, atom) => seq.push(atom),
            }
        }
        Ok(if seq.len() == 1 { seq.pop().unwrap_or(Node::Seq(Vec::new())) } else { Node::Seq(seq) })
    }

    fn number(&mut self) -> Option<u32> {
        let start = self.pos;
        let mut value: u32 = 0;
        while let Some(digit) = self.peek().filter(u16::is_ascii_digit) {
            value = value.saturating_mul(10).saturating_add(u32::from(digit - 0x30));
            self.pos += 1;
        }
        (self.pos > start).then_some(value)
    }

    fn braced(&mut self) -> Option<(u32, u32)> {
        let start = self.pos;
        self.pos += 1;
        let parsed = (|| {
            let min = self.number()?;
            let max = if self.peek() == Some(0x2C) {
                self.pos += 1;
                self.number().unwrap_or(u32::MAX)
            } else {
                min
            };
            (self.peek() == Some(0x7D)).then(|| {
                self.pos += 1;
                (min, max)
            })
        })();
        if parsed.is_none() {
            self.pos = start;
        }
        parsed
    }

    fn quantifier(&mut self) -> Result<Option<(u32, u32, bool)>, &'static str> {
        let (min, max) = match self.peek() {
            Some(0x2A) => (0, u32::MAX),
            Some(0x2B) => (1, u32::MAX),
            Some(0x3F) => (0, 1),
            Some(0x7B) => match self.braced() {
                Some(bounds) => {
                    self.pos -= 1;
                    bounds
                }
                None => return Ok(None),
            },
            _ => return Ok(None),
        };
        self.pos += 1;
        if min > max {
            return Err(OUT_OF_ORDER_QUANTIFIER);
        }
        let greedy = self.peek() != Some(0x3F);
        if !greedy {
            self.pos += 1;
        }
        Ok(Some((min, max, greedy)))
    }

    fn term(&mut self, flags: Flags) -> Result<(Node, bool), &'static str> {
        let Some(unit) = self.peek() else { return Err(MISSING_PAREN) };
        self.pos += 1;
        Ok(match unit {
            0x5E => (Node::Start { multiline: flags.multiline }, false),
            0x24 => (Node::End { multiline: flags.multiline }, false),
            0x5C => match self.peek() {
                Some(0x62) => {
                    self.pos += 1;
                    (Node::WordBoundary { negated: false }, false)
                }
                Some(0x42) => {
                    self.pos += 1;
                    (Node::WordBoundary { negated: true }, false)
                }
                _ => (self.atom_escape(flags)?, true),
            },
            0x28 => self.group(flags)?,
            0x2E => (Node::Any { dot_all: flags.dot_all }, true),
            0x5B => (self.class(flags)?, true),
            0x2A | 0x2B | 0x3F => return Err(NOTHING_TO_REPEAT),
            0x7B => {
                self.pos -= 1;
                if self.braced().is_some() {
                    return Err(NOTHING_TO_REPEAT);
                }
                self.pos += 1;
                (literal(unit, flags.icase), true)
            }
            _ => (literal(unit, flags.icase), true),
        })
    }

    fn group_name(&mut self) -> Result<Vec<u16>, &'static str> {
        let mut name = Vec::new();
        loop {
            match self.peek() {
                Some(0x3E) if !name.is_empty() => {
                    self.pos += 1;
                    return Ok(name);
                }
                Some(unit) if unit == 0x24 || unit == 0x5F || unit.is_ascii_alphabetic() || (!name.is_empty() && unit.is_ascii_digit())
                    || (unit >= 0x80 && char::from_u32(u32::from(unit)).is_some_and(char::is_alphanumeric)) =>
                {
                    name.push(unit);
                    self.pos += 1;
                }
                _ => return Err(BAD_GROUP_NAME),
            }
        }
    }

    fn modifiers(&mut self, flags: Flags) -> Result<Flags, &'static str> {
        let mut out = flags;
        // `(?-:` names no flag at all; `(?i-:` is allowed.
        let (mut seen, mut removing) = (Vec::new(), false);
        loop {
            let Some(unit) = self.peek() else { return Err(BAD_MODIFIER) };
            self.pos += 1;
            match unit {
                0x3A if !removing || !seen.is_empty() => return Ok(out),
                0x2D if !removing => removing = true,
                0x69 | 0x6D | 0x73 if !seen.contains(&unit) => {
                    seen.push(unit);
                    let on = !removing;
                    match unit {
                        0x69 => out.icase = on,
                        0x6D => out.multiline = on,
                        _ => out.dot_all = on,
                    }
                }
                _ => return Err(BAD_MODIFIER),
            }
        }
    }

    fn close(&mut self) -> Result<(), &'static str> {
        if self.peek() != Some(0x29) {
            return Err(MISSING_PAREN);
        }
        self.pos += 1;
        Ok(())
    }

    fn group(&mut self, flags: Flags) -> Result<(Node, bool), &'static str> {
        if self.peek() != Some(0x3F) {
            self.captures += 1;
            let index = self.captures;
            let inner = self.disjunction(flags)?;
            self.close()?;
            return Ok((Node::Group(Box::new(inner), Some(index)), true));
        }
        let kind = self.at(1);
        self.pos += 2;
        let look = |parser: &mut Self, behind: bool, negated: bool| -> Result<(Node, bool), &'static str> {
            let inner = parser.disjunction(flags)?;
            parser.close()?;
            Ok((Node::Look { node: Box::new(inner), behind, negated }, !behind))
        };
        match kind {
            Some(0x3A) => {
                let inner = self.disjunction(flags)?;
                self.close()?;
                Ok((Node::Group(Box::new(inner), None), true))
            }
            Some(0x3D) => look(self, false, false),
            Some(0x21) => look(self, false, true),
            Some(0x3C) if matches!(self.peek(), Some(0x3D | 0x21)) => {
                let negated = self.peek() == Some(0x21);
                self.pos += 1;
                look(self, true, negated)
            }
            Some(0x3C) => {
                let name = self.group_name()?;
                if self.names.iter().any(|(held, _)| *held == name) {
                    return Err(DUPLICATE_GROUP_NAME);
                }
                self.captures += 1;
                let index = self.captures;
                self.names.push((name, index));
                let inner = self.disjunction(flags)?;
                self.close()?;
                Ok((Node::Group(Box::new(inner), Some(index)), true))
            }
            Some(0x69 | 0x6D | 0x73 | 0x2D) => {
                self.pos -= 1;
                let inner_flags = self.modifiers(flags)?;
                let inner = self.disjunction(inner_flags)?;
                self.close()?;
                Ok((Node::Group(Box::new(inner), None), true))
            }
            _ => Err(UNRECOGNIZED_GROUP),
        }
    }

    fn octal(&mut self) -> u16 {
        let first = self.peek().unwrap_or(0x30) - 0x30;
        self.pos += 1;
        let mut value = first;
        let limit = if first <= 3 { 2 } else { 1 };
        for _ in 0..limit {
            match self.peek() {
                Some(digit @ 0x30..=0x37) => {
                    value = value * 8 + (digit - 0x30);
                    self.pos += 1;
                }
                _ => break,
            }
        }
        value
    }

    fn character_escape(&mut self, unit: u16) -> u16 {
        self.pos += 1;
        match unit {
            0x66 => 0x0C,
            0x6E => 0x0A,
            0x72 => 0x0D,
            0x74 => 0x09,
            0x76 => 0x0B,
            0x78 => match (self.peek().and_then(hex), self.at(1).and_then(hex)) {
                (Some(high), Some(low)) => {
                    self.pos += 2;
                    high * 16 + low
                }
                _ => unit,
            },
            0x75 => {
                let digits: Option<Vec<u16>> = (0..4).map(|offset| self.at(offset).and_then(hex)).collect();
                match digits {
                    Some(digits) => {
                        self.pos += 4;
                        digits.into_iter().fold(0, |value, digit| value * 16 + digit)
                    }
                    None => unit,
                }
            }
            _ => unit,
        }
    }

    fn atom_escape(&mut self, flags: Flags) -> Result<Node, &'static str> {
        let Some(unit) = self.peek() else { return Err(TRAILING_BACKSLASH) };
        match unit {
            0x64 | 0x44 | 0x77 | 0x57 | 0x73 | 0x53 => {
                self.pos += 1;
                Ok(Node::Class(Box::new(Class { set: Set::build(&escape_ranges(unit), flags.icase), negated: false, icase: flags.icase })))
            }
            0x31..=0x39 => {
                let start = self.pos;
                let number = self.number().unwrap_or(0);
                if number as usize <= self.total_captures {
                    return Ok(Node::Backref { group: number as usize, icase: flags.icase });
                }
                self.pos = start;
                if unit >= 0x38 {
                    self.pos += 1;
                    return Ok(literal(unit, flags.icase));
                }
                Ok(literal(self.octal(), flags.icase))
            }
            0x30 => Ok(literal(self.octal(), flags.icase)),
            0x6B if self.named => {
                self.pos += 1;
                if self.peek() != Some(0x3C) {
                    return Err(BAD_NAMED_BACKREFERENCE);
                }
                self.pos += 1;
                let name = self.group_name().map_err(|_| BAD_NAMED_BACKREFERENCE)?;
                let group = self.names.iter().find(|(held, _)| *held == name).map(|(_, index)| *index)
                    .or_else(|| named_group_index(self.src, &name));
                group.map(|group| Node::Backref { group, icase: flags.icase }).ok_or(BAD_NAMED_BACKREFERENCE)
            }
            0x63 => match self.at(1).filter(u16::is_ascii_alphabetic) {
                Some(letter) => {
                    self.pos += 2;
                    Ok(literal(letter % 32, flags.icase))
                }
                // `\c` not before a letter is a backslash; the `c` is read next.
                None => Ok(literal(0x5C, flags.icase)),
            },
            _ => Ok(literal(self.character_escape(unit), flags.icase)),
        }
    }

    fn class_atom(&mut self) -> Result<ClassAtom, &'static str> {
        let Some(unit) = self.peek() else { return Err(MISSING_BRACKET) };
        self.pos += 1;
        if unit != 0x5C {
            return Ok(ClassAtom::Unit(unit));
        }
        let Some(escaped) = self.peek() else { return Err(TRAILING_BACKSLASH) };
        Ok(match escaped {
            0x62 => {
                self.pos += 1;
                ClassAtom::Unit(0x08)
            }
            0x64 | 0x44 | 0x77 | 0x57 | 0x73 | 0x53 => {
                self.pos += 1;
                ClassAtom::Escape(escaped)
            }
            0x30..=0x37 => ClassAtom::Unit(self.octal()),
            0x63 => match self.at(1).filter(|next| next.is_ascii_alphanumeric() || *next == 0x5F) {
                Some(letter) => {
                    self.pos += 2;
                    ClassAtom::Unit(letter % 32)
                }
                None => ClassAtom::Unit(0x5C),
            },
            _ => ClassAtom::Unit(self.character_escape(escaped)),
        })
    }

    fn class(&mut self, flags: Flags) -> Result<Node, &'static str> {
        let negated = self.peek() == Some(0x5E);
        if negated {
            self.pos += 1;
        }
        let mut members: Vec<(u16, u16)> = Vec::new();
        let push = |atom: ClassAtom, members: &mut Vec<(u16, u16)>| match atom {
            ClassAtom::Unit(unit) => members.push((unit, unit)),
            ClassAtom::Escape(kind) => members.extend(escape_ranges(kind)),
        };
        loop {
            match self.peek() {
                None => return Err(MISSING_BRACKET),
                Some(0x5D) => {
                    self.pos += 1;
                    break;
                }
                _ => {}
            }
            let first = self.class_atom()?;
            if self.peek() == Some(0x2D) && self.at(1).is_some_and(|next| next != 0x5D) {
                self.pos += 1;
                let last = self.class_atom()?;
                match (first, last) {
                    (ClassAtom::Unit(low), ClassAtom::Unit(high)) => {
                        if low > high {
                            return Err(RANGE_OUT_OF_ORDER);
                        }
                        members.push((low, high));
                    }
                    (first, last) => {
                        push(first, &mut members);
                        members.push((0x2D, 0x2D));
                        push(last, &mut members);
                    }
                }
            } else {
                push(first, &mut members);
            }
        }
        Ok(Node::Class(Box::new(Class { set: Set::build(&members, flags.icase), negated, icase: flags.icase })))
    }
}

fn named_group_index(src: &[u16], name: &[u16]) -> Option<usize> {
    let mut parser = Parser { src, pos: 0, captures: 0, total_captures: 0, named: false, names: Vec::new() };
    let mut index = 0;
    while parser.pos < src.len() {
        match src[parser.pos] {
            0x5C => parser.pos += 1,
            0x28 if src.get(parser.pos + 1) != Some(&0x3F) => index += 1,
            0x28 if src.get(parser.pos + 2) == Some(&0x3C) && !matches!(src.get(parser.pos + 3), Some(0x3D | 0x21)) => {
                index += 1;
                parser.pos += 3;
                if parser.group_name().ok().as_deref() == Some(name) {
                    return Some(index);
                }
                continue;
            }
            _ => {}
        }
        parser.pos += 1;
    }
    None
}

fn literal(unit: u16, icase: bool) -> Node {
    Node::Literal(vec![if icase { canonicalize(unit) } else { unit }], icase)
}

impl JsRegex {
    pub(super) fn new(source: &[u16], icase: bool) -> Result<JsRegex, String> {
        let (total_captures, named) = Parser::scan(source);
        let mut parser = Parser { src: source, pos: 0, captures: 0, total_captures, named, names: Vec::new() };
        let flags = Flags { icase, multiline: false, dot_all: false };
        let node = parser.disjunction(flags).map_err(invalid)?;
        if parser.pos < source.len() {
            return Err(invalid(UNMATCHED_PAREN));
        }
        let anchored = match &node {
            Node::Start { multiline: false } => true,
            Node::Seq(nodes) => matches!(nodes.first(), Some(Node::Start { multiline: false })),
            _ => false,
        };
        Ok(JsRegex { node, captures: parser.captures, anchored })
    }

    pub(super) fn is_match_at(&self, text: &[u16], start: usize) -> Result<bool, Overflow> {
        let run = Matcher { text, depth: Cell::new(0) };
        let mut caps: Caps = vec![None; self.captures + 1];
        Ok(start <= text.len() && run.node(&self.node, start, &mut caps, &mut |_, _| Ok(true))?)
    }

    pub(super) fn is_match(&self, text: &[u16]) -> Result<bool, Overflow> {
        let run = Matcher { text, depth: Cell::new(0) };
        for start in 0..=text.len() {
            let mut caps: Caps = vec![None; self.captures + 1];
            if run.node(&self.node, start, &mut caps, &mut |_, _| Ok(true))? {
                return Ok(true);
            }
            if self.anchored {
                break;
            }
        }
        Ok(false)
    }
}

pub(super) fn invalid(message: &str) -> String {
    format!("Invalid regular expression: {message}")
}

struct Matcher<'t> {
    text: &'t [u16],
    depth: Cell<u32>,
}

type Next<'k> = &'k mut dyn FnMut(usize, &mut Caps) -> Run;

impl Matcher<'_> {
    fn unit_matches(&self, node: &Node, unit: u16) -> bool {
        match node {
            Node::Literal(units, icase) => units.len() == 1 && units[0] == if *icase { canonicalize(unit) } else { unit },
            Node::Any { dot_all } => *dot_all || !is_line_terminator(unit),
            Node::Class(class) => class.matches(unit),
            _ => false,
        }
    }

    fn step(&self, node: &Node, at: usize, caps: &Caps) -> Option<Option<usize>> {
        let text = self.text;
        Some(match node {
            Node::Literal(units, icase) => {
                let end = at + units.len();
                (end <= text.len()
                    && text[at..end].iter().zip(units).all(|(unit, want)| *want == if *icase { canonicalize(*unit) } else { *unit }))
                .then_some(end)
            }
            Node::Any { .. } | Node::Class(_) => text.get(at).filter(|unit| self.unit_matches(node, **unit)).map(|_| at + 1),
            Node::Start { multiline } => (at == 0 || (*multiline && is_line_terminator(text[at - 1]))).then_some(at),
            Node::End { multiline } => (at == text.len() || (*multiline && is_line_terminator(text[at]))).then_some(at),
            Node::WordBoundary { negated } => {
                let before = at > 0 && is_word(text[at - 1]);
                let after = at < text.len() && is_word(text[at]);
                ((before != after) != *negated).then_some(at)
            }
            Node::Backref { group, icase } => match caps.get(*group).copied().flatten() {
                None => Some(at),
                Some((start, end)) => {
                    let len = end - start;
                    (at + len <= text.len()
                        && (0..len).all(|offset| {
                            let (a, b) = (text[start + offset], text[at + offset]);
                            if *icase { canonicalize(a) == canonicalize(b) } else { a == b }
                        }))
                    .then_some(at + len)
                }
            },
            _ => return None,
        })
    }

    fn node(&self, node: &Node, at: usize, caps: &mut Caps, next: Next<'_>) -> Run {
        let depth = self.depth.get() + 1;
        if depth > MAX_DEPTH {
            return Err(Overflow);
        }
        self.depth.set(depth);
        let result = self.node_inner(node, at, caps, next);
        self.depth.set(depth - 1);
        result
    }

    fn node_inner(&self, node: &Node, at: usize, caps: &mut Caps, next: Next<'_>) -> Run {
        if let Some(step) = self.step(node, at, caps) {
            return match step {
                Some(end) => next(end, caps),
                None => Ok(false),
            };
        }
        match node {
            Node::Seq(nodes) => self.seq(nodes, at, caps, next),
            Node::Alt(alternatives) => {
                for alternative in alternatives {
                    let saved = caps.clone();
                    if self.node(alternative, at, caps, &mut *next)? {
                        return Ok(true);
                    }
                    *caps = saved;
                }
                Ok(false)
            }
            Node::Group(inner, None) => self.node(inner, at, caps, next),
            Node::Group(inner, Some(index)) => {
                let index = *index;
                self.node(inner, at, caps, &mut |end, caps: &mut Caps| {
                    let old = caps[index];
                    caps[index] = Some((at, end));
                    if next(end, caps)? {
                        return Ok(true);
                    }
                    caps[index] = old;
                    Ok(false)
                })
            }
            Node::Look { node: inner, behind, negated } => {
                let mut inner_caps = caps.clone();
                let found = if *behind {
                    let mut found = false;
                    for start in (0..=at).rev() {
                        if self.node(inner, start, &mut inner_caps, &mut |end, _| Ok(end == at))? {
                            found = true;
                            break;
                        }
                        inner_caps.clone_from(caps);
                    }
                    found
                } else {
                    self.node(inner, at, &mut inner_caps, &mut |_, _| Ok(true))?
                };
                if found == *negated {
                    return Ok(false);
                }
                if !*negated {
                    *caps = inner_caps;
                }
                next(at, caps)
            }
            Node::Repeat(repeat) => {
                if matches!(repeat.node, Node::Any { .. } | Node::Class(_)) || matches!(&repeat.node, Node::Literal(units, _) if units.len() == 1) {
                    return self.repeat_unit(repeat, at, caps, next);
                }
                self.repeat(repeat, 0, at, caps, next)
            }
            _ => Ok(false),
        }
    }

    fn seq(&self, nodes: &[Node], mut at: usize, caps: &mut Caps, next: Next<'_>) -> Run {
        let mut index = 0;
        while let Some(node) = nodes.get(index) {
            match self.step(node, at, caps) {
                Some(Some(end)) => {
                    at = end;
                    index += 1;
                }
                Some(None) => return Ok(false),
                None => break,
            }
        }
        match nodes.get(index) {
            None => next(at, caps),
            Some(node) => {
                let rest = &nodes[index + 1..];
                self.node(node, at, caps, &mut |end, caps: &mut Caps| self.seq(rest, end, caps, &mut *next))
            }
        }
    }

    fn repeat_unit(&self, repeat: &Repeat, at: usize, caps: &mut Caps, next: Next<'_>) -> Run {
        let mut most = 0usize;
        while (most as u64) < u64::from(repeat.max) && self.text.get(at + most).is_some_and(|unit| self.unit_matches(&repeat.node, *unit)) {
            most += 1;
        }
        let min = repeat.min as usize;
        if most < min {
            return Ok(false);
        }
        if repeat.greedy {
            for count in (min..=most).rev() {
                if next(at + count, caps)? {
                    return Ok(true);
                }
            }
        } else {
            for count in min..=most {
                if next(at + count, caps)? {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn repeat(&self, repeat: &Repeat, count: u32, at: usize, caps: &mut Caps, next: Next<'_>) -> Run {
        if count < repeat.min {
            return self.iterate(repeat, count, at, caps, next);
        }
        if repeat.greedy {
            if count < repeat.max && self.iterate(repeat, count, at, caps, &mut *next)? {
                return Ok(true);
            }
            next(at, caps)
        } else {
            if next(at, caps)? {
                return Ok(true);
            }
            if count < repeat.max {
                return self.iterate(repeat, count, at, caps, next);
            }
            Ok(false)
        }
    }

    fn iterate(&self, repeat: &Repeat, count: u32, at: usize, caps: &mut Caps, next: Next<'_>) -> Run {
        let (first, end) = repeat.captures;
        let end = end.min(caps.len());
        let first = first.min(end);
        let saved: Vec<_> = caps[first..end].to_vec();
        caps[first..end].iter_mut().for_each(|cap| *cap = None);
        let matched = self.node(&repeat.node, at, caps, &mut |after, caps: &mut Caps| {
            if after == at && count >= repeat.min {
                return Ok(false);
            }
            self.repeat(repeat, count.saturating_add(1), after, caps, &mut *next)
        })?;
        if !matched {
            caps[first..end].copy_from_slice(&saved);
        }
        Ok(matched)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn units(text: &str) -> Vec<u16> {
        text.encode_utf16().collect()
    }

    fn matches(source: &str, text: &str) -> bool {
        JsRegex::new(&units(source), true).expect("compiles").is_match(&units(text)).expect("no overflow")
    }

    fn error(source: &str) -> String {
        JsRegex::new(&units(source), true).err().expect("fails to compile")
    }

    #[test]
    fn case_folding_follows_the_non_unicode_canonicalization() {
        assert!(matches("^Ünterlagen$", "ünterlagen"));
        assert!(matches("^straße$", "STRAßE"));
        assert!(!matches("^s$", "\u{17F}"));
        assert!(!matches("^k$", "\u{212A}"));
        assert!(matches("^[a-z]+$", "ABC"));
        assert!(!matches("^[a-z]$", "\u{17F}"));
        assert!(matches("^\\w$", "Q"));
    }

    #[test]
    fn annex_b_escapes_and_groups() {
        assert!(matches("^\\d\\.(?:ab|cd)+$", "1.abcdab"));
        assert!(matches("^(a)\\1$", "aA"));
        assert!(matches("^\\101$", "a"));
        assert!(matches("^\\8$", "8"));
        assert!(matches("^\\x4$", "x4"));
        assert!(matches("^a{2}}$", "aa}"));
        assert!(matches("^x(?=y)", "xy"));
        assert!(!matches("^x(?!y)", "xy"));
        assert!(matches("(?<=a)b", "ab"));
        assert!(matches("^(?:a|)*$", "aaa"));
    }

    #[test]
    fn compile_errors_use_javascriptcore_wording() {
        assert_eq!(error("[é-a]"), "Invalid regular expression: range out of order in character class");
        assert_eq!(error("a(b"), "Invalid regular expression: missing )");
        assert_eq!(error("a)b"), "Invalid regular expression: unmatched parentheses");
        assert_eq!(error("a**"), "Invalid regular expression: nothing to repeat");
        assert_eq!(error("[ab"), "Invalid regular expression: missing terminating ] for character class");
        assert_eq!(error("a{3,2}"), "Invalid regular expression: numbers out of order in {} quantifier");
        assert_eq!(error("(?x)"), "Invalid regular expression: unrecognized character after (?");
    }
}
