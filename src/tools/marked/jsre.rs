#[derive(Clone, Debug)]
enum ClassItem {
    Range(u32, u32),
    Digit(bool),
    Word(bool),
    Space(bool),
    Prop(regex::Regex, bool),
}

#[derive(Clone, Debug)]
struct Class {
    negated: bool,
    items: Vec<ClassItem>,
}

#[derive(Clone, Debug)]
enum Ast {
    Empty,
    Char(u32),
    Any,
    Class(Class),
    Bol,
    Eol,
    WordB(bool),
    Group(Box<Ast>, Option<usize>),
    Look(Box<Ast>, bool, bool),
    BackRef(usize),
    Concat(Vec<Ast>),
    Alt(Vec<Ast>),
    Repeat(Box<Ast>, u32, Option<u32>, bool),
}

#[derive(Clone, Debug)]
enum Single {
    Char(u32),
    Any,
    Class(usize),
}

#[derive(Clone, Debug)]
enum Inst {
    One(Single),
    Star { item: Single, min: u32, max: u32, greedy: bool },
    Bol,
    Eol,
    WordB(bool),
    Save(usize),
    Split(usize, usize),
    Jmp(usize),
    Mark(usize),
    Progress(usize),
    Clear(usize, usize),
    Look { start: usize, ahead: bool, negate: bool, width: Option<usize> },
    BackRef(usize),
    Match,
}

enum Frame {
    Branch(usize, usize),
    Cap(usize, Option<usize>),
    Reg(usize, usize),
    StarBack { next: usize, floor: usize, pos: usize },
    StarLazy { next: usize, pos: usize, count: u32, max: u32, item: Single },
}

#[derive(Debug)]
pub(crate) struct Regex {
    insts: Vec<Inst>,
    classes: Vec<Class>,
    groups: usize,
    regs: usize,
    pub(crate) global: bool,
    icase: bool,
    multiline: bool,
    dotall: bool,
    unicode: bool,
    anchored: bool,
    first: Option<u32>,
}

#[derive(Clone, Debug)]
pub(crate) struct Match {
    pub(crate) caps: Vec<Option<(usize, usize)>>,
}

impl Match {
    pub(crate) fn start(&self) -> usize {
        self.caps[0].unwrap().0
    }
    pub(crate) fn end(&self) -> usize {
        self.caps[0].unwrap().1
    }
    pub(crate) fn get<'s>(&self, s: &'s [u16], i: usize) -> Option<&'s [u16]> {
        self.caps.get(i).copied().flatten().map(|(a, b)| &s[a..b])
    }
}

struct Parser<'a> {
    src: &'a [char],
    at: usize,
    unicode: bool,
    groups: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<char> {
        self.src.get(self.at).copied()
    }
    fn peek_at(&self, n: usize) -> Option<char> {
        self.src.get(self.at + n).copied()
    }
    fn eat(&mut self, c: char) -> bool {
        if self.peek() == Some(c) {
            self.at += 1;
            true
        } else {
            false
        }
    }

    fn disjunction(&mut self) -> Ast {
        let mut alts = vec![self.alternative()];
        while self.eat('|') {
            alts.push(self.alternative());
        }
        if alts.len() == 1 { alts.pop().unwrap() } else { Ast::Alt(alts) }
    }

    fn alternative(&mut self) -> Ast {
        let mut terms = Vec::new();
        while let Some(c) = self.peek() {
            if c == '|' || c == ')' {
                break;
            }
            let atom = self.term();
            terms.push(atom);
        }
        match terms.len() {
            0 => Ast::Empty,
            1 => terms.pop().unwrap(),
            _ => Ast::Concat(terms),
        }
    }

    fn term(&mut self) -> Ast {
        let c = self.peek().unwrap();
        let atom = match c {
            '^' => {
                self.at += 1;
                return Ast::Bol;
            }
            '$' => {
                self.at += 1;
                return Ast::Eol;
            }
            '\\' if matches!(self.peek_at(1), Some('b' | 'B')) => {
                let negated = self.peek_at(1) == Some('B');
                self.at += 2;
                return Ast::WordB(!negated);
            }
            '(' => {
                self.at += 1;
                if self.eat('?') {
                    if self.eat(':') {
                        let inner = self.disjunction();
                        self.eat(')');
                        Ast::Group(Box::new(inner), None)
                    } else if self.eat('=') || self.peek() == Some('!') {
                        let negate = self.eat('!');
                        let inner = self.disjunction();
                        self.eat(')');
                        Ast::Look(Box::new(inner), true, negate)
                    } else if self.peek() == Some('<') && matches!(self.peek_at(1), Some('=' | '!')) {
                        self.at += 1;
                        let negate = self.eat('!');
                        if !negate {
                            self.eat('=');
                        }
                        let inner = self.disjunction();
                        self.eat(')');
                        return Ast::Look(Box::new(inner), false, negate);
                    } else {
                        self.eat('<');
                        while let Some(c) = self.peek() {
                            self.at += 1;
                            if c == '>' {
                                break;
                            }
                        }
                        self.groups += 1;
                        let index = self.groups;
                        let inner = self.disjunction();
                        self.eat(')');
                        Ast::Group(Box::new(inner), Some(index))
                    }
                } else {
                    self.groups += 1;
                    let index = self.groups;
                    let inner = self.disjunction();
                    self.eat(')');
                    Ast::Group(Box::new(inner), Some(index))
                }
            }
            '.' => {
                self.at += 1;
                Ast::Any
            }
            '[' => {
                self.at += 1;
                Ast::Class(self.class())
            }
            '\\' => {
                self.at += 1;
                self.atom_escape()
            }
            _ => {
                self.at += 1;
                Ast::Char(c as u32)
            }
        };
        self.quantifier(atom)
    }

    fn quantifier(&mut self, atom: Ast) -> Ast {
        let save = self.at;
        let (min, max) = match self.peek() {
            Some('*') => {
                self.at += 1;
                (0, None)
            }
            Some('+') => {
                self.at += 1;
                (1, None)
            }
            Some('?') => {
                self.at += 1;
                (0, Some(1))
            }
            Some('{') => {
                self.at += 1;
                match self.bounds() {
                    Some(bounds) => bounds,
                    None => {
                        self.at = save;
                        return atom;
                    }
                }
            }
            _ => return atom,
        };
        let greedy = !self.eat('?');
        Ast::Repeat(Box::new(atom), min, max, greedy)
    }

    fn digits(&mut self) -> Option<u32> {
        let start = self.at;
        let mut value: u64 = 0;
        while let Some(d) = self.peek().and_then(|c| c.to_digit(10)) {
            value = (value * 10 + d as u64).min(u32::MAX as u64);
            self.at += 1;
        }
        (self.at > start).then_some(value as u32)
    }

    fn bounds(&mut self) -> Option<(u32, Option<u32>)> {
        let min = self.digits()?;
        let max = if self.eat(',') {
            if self.peek() == Some('}') { None } else { Some(self.digits()?) }
        } else {
            Some(min)
        };
        self.eat('}').then_some((min, max))
    }

    fn hex(&mut self, n: usize) -> Option<u32> {
        let mut value = 0;
        for i in 0..n {
            value = value * 16 + self.peek_at(i)?.to_digit(16)?;
        }
        self.at += n;
        Some(value)
    }

    fn char_escape(&mut self, c: char) -> u32 {
        match c {
            't' => 9,
            'n' => 10,
            'v' => 11,
            'f' => 12,
            'r' => 13,
            '0' if !self.peek().is_some_and(|c| c.is_ascii_digit()) => 0,
            'c' => match self.peek() {
                Some(l) if l.is_ascii_alphabetic() => {
                    self.at += 1;
                    l as u32 % 32
                }
                _ => {
                    self.at -= 1;
                    '\\' as u32
                }
            },
            'x' => self.hex(2).unwrap_or('x' as u32),
            'u' => {
                if self.unicode && self.peek() == Some('{') {
                    self.at += 1;
                    let mut value = 0u32;
                    while let Some(d) = self.peek().and_then(|c| c.to_digit(16)) {
                        value = value * 16 + d;
                        self.at += 1;
                    }
                    self.eat('}');
                    value
                } else if let Some(unit) = self.hex(4) {
                    if self.unicode && (0xD800..0xDC00).contains(&unit) && self.peek() == Some('\\') && self.peek_at(1) == Some('u') {
                        let save = self.at;
                        self.at += 2;
                        match self.hex(4) {
                            Some(low) if (0xDC00..0xE000).contains(&low) => return 0x10000 + ((unit - 0xD800) << 10) + (low - 0xDC00),
                            _ => self.at = save,
                        }
                    }
                    unit
                } else {
                    'u' as u32
                }
            }
            other => other as u32,
        }
    }

    fn property(&mut self) -> regex::Regex {
        let mut name = String::new();
        if self.eat('{') {
            while let Some(c) = self.peek() {
                self.at += 1;
                if c == '}' {
                    break;
                }
                name.push(c);
            }
        }
        regex::Regex::new(&format!(r"^\p{{{name}}}$")).expect("supported Unicode property")
    }

    fn atom_escape(&mut self) -> Ast {
        let c = self.peek().unwrap_or('\\');
        self.at += 1;
        match c {
            'd' | 'D' => Ast::Class(Class { negated: false, items: vec![ClassItem::Digit(c == 'D')] }),
            'w' | 'W' => Ast::Class(Class { negated: false, items: vec![ClassItem::Word(c == 'W')] }),
            's' | 'S' => Ast::Class(Class { negated: false, items: vec![ClassItem::Space(c == 'S')] }),
            'p' | 'P' if self.unicode => {
                let name = self.property();
                Ast::Class(Class { negated: false, items: vec![ClassItem::Prop(name, c == 'P')] })
            }
            '1'..='9' => {
                self.at -= 1;
                let n = self.digits().unwrap_or(0) as usize;
                Ast::BackRef(n)
            }
            _ => Ast::Char(self.char_escape(c)),
        }
    }

    fn class_atom(&mut self) -> Result<u32, ClassItem> {
        let c = self.peek().unwrap();
        self.at += 1;
        if c != '\\' {
            return Ok(c as u32);
        }
        let e = self.peek().unwrap_or('\\');
        self.at += 1;
        match e {
            'd' | 'D' => Err(ClassItem::Digit(e == 'D')),
            'w' | 'W' => Err(ClassItem::Word(e == 'W')),
            's' | 'S' => Err(ClassItem::Space(e == 'S')),
            'p' | 'P' if self.unicode => Err(ClassItem::Prop(self.property(), e == 'P')),
            'b' => Ok(8),
            '-' => Ok('-' as u32),
            _ => Ok(self.char_escape(e)),
        }
    }

    fn class(&mut self) -> Class {
        let negated = self.eat('^');
        let mut items = Vec::new();
        while let Some(c) = self.peek() {
            if c == ']' {
                self.at += 1;
                break;
            }
            let low = self.class_atom();
            if self.peek() == Some('-') && self.peek_at(1).is_some_and(|c| c != ']') {
                self.at += 1;
                let high = self.class_atom();
                match (low, high) {
                    (Ok(a), Ok(b)) => items.push(ClassItem::Range(a, b)),
                    // Annex B: a class escape on either side makes `-` literal.
                    (low, high) => {
                        for side in [low, Ok('-' as u32), high] {
                            items.push(match side {
                                Ok(x) => ClassItem::Range(x, x),
                                Err(item) => item,
                            });
                        }
                    }
                }
                continue;
            }
            match low {
                Ok(x) => items.push(ClassItem::Range(x, x)),
                Err(item) => items.push(item),
            }
        }
        Class { negated, items }
    }
}

fn max_group(ast: &Ast) -> (usize, usize) {
    fn walk(ast: &Ast, lo: &mut usize, hi: &mut usize) {
        match ast {
            Ast::Group(inner, index) => {
                if let Some(i) = index {
                    *lo = (*lo).min(*i);
                    *hi = (*hi).max(*i);
                }
                walk(inner, lo, hi);
            }
            Ast::Look(inner, ..) | Ast::Repeat(inner, ..) => walk(inner, lo, hi),
            Ast::Concat(items) | Ast::Alt(items) => items.iter().for_each(|item| walk(item, lo, hi)),
            _ => {}
        }
    }
    let (mut lo, mut hi) = (usize::MAX, 0);
    walk(ast, &mut lo, &mut hi);
    (lo, hi)
}

struct Compiler {
    insts: Vec<Inst>,
    classes: Vec<Class>,
    regs: usize,
    unicode: bool,
    pending_looks: Vec<(usize, Ast)>,
}

impl Compiler {
    fn push(&mut self, inst: Inst) -> usize {
        self.insts.push(inst);
        self.insts.len() - 1
    }

    fn single(&mut self, ast: &Ast) -> Option<Single> {
        match ast {
            Ast::Char(c) if self.unicode || *c <= 0xFFFF => Some(Single::Char(*c)),
            Ast::Any => Some(Single::Any),
            Ast::Class(class) => {
                self.classes.push(class.clone());
                Some(Single::Class(self.classes.len() - 1))
            }
            Ast::Group(inner, None) => self.single(inner),
            _ => None,
        }
    }

    fn emit(&mut self, ast: &Ast) {
        match ast {
            Ast::Empty => {}
            Ast::Char(c) => {
                if !self.unicode && *c > 0xFFFF {
                    let v = c - 0x10000;
                    self.push(Inst::One(Single::Char(0xD800 + (v >> 10))));
                    self.push(Inst::One(Single::Char(0xDC00 + (v & 0x3FF))));
                } else {
                    self.push(Inst::One(Single::Char(*c)));
                }
            }
            Ast::Any | Ast::Class(_) => {
                let single = self.single(ast).unwrap();
                self.push(Inst::One(single));
            }
            Ast::Bol => {
                self.push(Inst::Bol);
            }
            Ast::Eol => {
                self.push(Inst::Eol);
            }
            Ast::WordB(b) => {
                self.push(Inst::WordB(*b));
            }
            Ast::Group(inner, index) => {
                if let Some(i) = index {
                    self.push(Inst::Save(2 * i));
                    self.emit(inner);
                    self.push(Inst::Save(2 * i + 1));
                } else {
                    self.emit(inner);
                }
            }
            Ast::Look(inner, ahead, negate) => {
                let at = self.push(Inst::Look { start: 0, ahead: *ahead, negate: *negate, width: if *ahead { None } else { width(inner, self.unicode) } });
                self.pending_looks.push((at, (**inner).clone()));
            }
            Ast::BackRef(n) => {
                self.push(Inst::BackRef(*n));
            }
            Ast::Concat(items) => items.iter().for_each(|item| self.emit(item)),
            Ast::Alt(alts) => {
                let mut jumps = Vec::new();
                for (i, alt) in alts.iter().enumerate() {
                    if i + 1 < alts.len() {
                        let split = self.push(Inst::Split(0, 0));
                        self.emit(alt);
                        jumps.push(self.push(Inst::Jmp(0)));
                        let next = self.insts.len();
                        self.insts[split] = Inst::Split(split + 1, next);
                    } else {
                        self.emit(alt);
                    }
                }
                let end = self.insts.len();
                for j in jumps {
                    self.insts[j] = Inst::Jmp(end);
                }
            }
            Ast::Repeat(inner, min, max, greedy) => {
                if let Some(item) = self.single(inner) {
                    self.push(Inst::Star { item, min: *min, max: max.unwrap_or(u32::MAX), greedy: *greedy });
                    return;
                }
                let (lo, hi) = max_group(inner);
                let clear = (lo != usize::MAX).then_some((lo, hi));
                for _ in 0..*min {
                    if let Some((lo, hi)) = clear {
                        self.push(Inst::Clear(lo, hi));
                    }
                    self.emit(inner);
                }
                match max {
                    None => {
                        let reg = self.regs;
                        self.regs += 1;
                        let split = self.push(Inst::Split(0, 0));
                        self.push(Inst::Mark(reg));
                        if let Some((lo, hi)) = clear {
                            self.push(Inst::Clear(lo, hi));
                        }
                        self.emit(inner);
                        self.push(Inst::Progress(reg));
                        self.push(Inst::Jmp(split));
                        let end = self.insts.len();
                        self.insts[split] = if *greedy { Inst::Split(split + 1, end) } else { Inst::Split(end, split + 1) };
                    }
                    Some(max) => {
                        let mut splits = Vec::new();
                        for _ in *min..*max {
                            let reg = self.regs;
                            self.regs += 1;
                            splits.push(self.push(Inst::Split(0, 0)));
                            self.push(Inst::Mark(reg));
                            if let Some((lo, hi)) = clear {
                                self.push(Inst::Clear(lo, hi));
                            }
                            self.emit(inner);
                            self.push(Inst::Progress(reg));
                        }
                        let end = self.insts.len();
                        for split in splits {
                            self.insts[split] = if *greedy { Inst::Split(split + 1, end) } else { Inst::Split(end, split + 1) };
                        }
                    }
                }
            }
        }
    }
}

fn width(ast: &Ast, unicode: bool) -> Option<usize> {
    match ast {
        Ast::Empty | Ast::Bol | Ast::Eol | Ast::WordB(_) | Ast::Look(..) => Some(0),
        Ast::Char(c) => Some(if !unicode && *c > 0xFFFF { 2 } else { 1 }),
        Ast::Any | Ast::Class(_) => Some(1),
        Ast::Group(inner, _) => width(inner, unicode),
        Ast::Concat(items) => items.iter().map(|item| width(item, unicode)).sum(),
        Ast::Alt(alts) => {
            let first = width(&alts[0], unicode)?;
            alts.iter().all(|alt| width(alt, unicode) == Some(first)).then_some(first)
        }
        Ast::Repeat(inner, min, Some(max), _) if min == max => width(inner, unicode).map(|w| w * *min as usize),
        _ => None,
    }
}

fn is_line_terminator(c: u32) -> bool {
    matches!(c, 0x0A | 0x0D | 0x2028 | 0x2029)
}

pub(crate) fn is_js_space(c: u32) -> bool {
    matches!(c, 0x09 | 0x0B | 0x0C | 0x20 | 0xA0 | 0xFEFF | 0x1680 | 0x2000..=0x200A | 0x202F | 0x205F | 0x3000) || is_line_terminator(c)
}

fn is_word(c: u32) -> bool {
    c < 128 && (c as u8 == b'_' || (c as u8).is_ascii_alphanumeric())
}

fn has_property(re: &regex::Regex, c: u32) -> bool {
    let Some(ch) = char::from_u32(c) else { return false };
    let mut buf = [0u8; 4];
    re.is_match(ch.encode_utf8(&mut buf))
}

fn upper(c: u32) -> u32 {
    let Some(ch) = char::from_u32(c) else { return c };
    let mut up = ch.to_uppercase();
    match (up.next(), up.next()) {
        (Some(u), None) => u as u32,
        _ => c,
    }
}

fn lower(c: u32) -> u32 {
    let Some(ch) = char::from_u32(c) else { return c };
    let mut low = ch.to_lowercase();
    match (low.next(), low.next()) {
        (Some(l), None) => l as u32,
        _ => c,
    }
}

fn canonicalize(c: u32) -> u32 {
    let u = upper(c);
    if c >= 128 && u < 128 { c } else { u }
}

impl Class {
    fn contains(&self, c: u32) -> bool {
        self.has(c) != self.negated
    }

    fn has(&self, c: u32) -> bool {
        self.items.iter().any(|item| match item {
            ClassItem::Range(a, b) => (*a..=*b).contains(&c),
            ClassItem::Digit(neg) => (c >= '0' as u32 && c <= '9' as u32) != *neg,
            ClassItem::Word(neg) => is_word(c) != *neg,
            ClassItem::Space(neg) => is_js_space(c) != *neg,
            ClassItem::Prop(re, neg) => has_property(re, c) != *neg,
        })
    }
}

impl Regex {
    pub(crate) fn new(source: &str, flags: &str) -> Regex {
        let unicode = flags.contains('u');
        let chars: Vec<char> = source.chars().collect();
        let mut parser = Parser { src: &chars, at: 0, unicode, groups: 0 };
        let ast = parser.disjunction();
        assert!(parser.at == chars.len(), "regex parse stopped early: /{source}/");
        let anchored = match &ast {
            Ast::Bol => true,
            Ast::Concat(items) => matches!(items.first(), Some(Ast::Bol)),
            Ast::Alt(alts) => alts.iter().all(|alt| matches!(alt, Ast::Bol) || matches!(alt, Ast::Concat(items) if matches!(items.first(), Some(Ast::Bol)))),
            _ => false,
        };
        let first = match &ast {
            Ast::Char(c) => Some(*c),
            Ast::Concat(items) => match items.first() {
                Some(Ast::Char(c)) => Some(*c),
                _ => None,
            },
            _ => None,
        };
        let mut compiler = Compiler { insts: Vec::new(), classes: Vec::new(), regs: 0, unicode, pending_looks: Vec::new() };
        compiler.emit(&ast);
        compiler.push(Inst::Match);
        while let Some((at, body)) = compiler.pending_looks.pop() {
            let start = compiler.insts.len();
            compiler.emit(&body);
            compiler.push(Inst::Match);
            if let Inst::Look { start: s, .. } = &mut compiler.insts[at] {
                *s = start;
            }
        }
        let icase = flags.contains('i');
        Regex {
            insts: compiler.insts,
            classes: compiler.classes,
            groups: parser.groups,
            regs: compiler.regs,
            global: flags.contains('g'),
            icase,
            multiline: flags.contains('m'),
            dotall: flags.contains('s'),
            unicode,
            anchored,
            first: first.filter(|c| !icase && *c < 0x10000),
        }
    }

    fn at(&self, s: &[u16], pos: usize) -> Option<(u32, usize)> {
        let unit = *s.get(pos)? as u32;
        if self.unicode && (0xD800..0xDC00).contains(&unit) {
            if let Some(&low) = s.get(pos + 1) {
                if (0xDC00..0xE000).contains(&(low as u32)) {
                    return Some((0x10000 + ((unit - 0xD800) << 10) + (low as u32 - 0xDC00), 2));
                }
            }
        }
        Some((unit, 1))
    }

    fn before(&self, s: &[u16], pos: usize) -> Option<usize> {
        if pos == 0 {
            return None;
        }
        if self.unicode && pos >= 2 && (0xDC00..0xE000).contains(&s[pos - 1]) && (0xD800..0xDC00).contains(&s[pos - 2]) {
            return Some(pos - 2);
        }
        Some(pos - 1)
    }

    fn single(&self, item: &Single, c: u32) -> bool {
        match item {
            Single::Char(x) => *x == c || (self.icase && canonicalize(*x) == canonicalize(c)),
            Single::Any => self.dotall || !is_line_terminator(c),
            Single::Class(i) => {
                let class = &self.classes[*i];
                if !self.icase {
                    return class.contains(c);
                }
                // Some member of the set canonicalizes to `c`'s canonical form.
                let canon = canonicalize(c);
                let hit = [c, canon, lower(c), lower(canon)].iter().any(|x| canonicalize(*x) == canon && class.has(*x));
                hit != class.negated
            }
        }
    }

    fn step(&self, item: &Single, s: &[u16], pos: usize) -> Option<usize> {
        let (c, len) = self.at(s, pos)?;
        self.single(item, c).then_some(pos + len)
    }

    fn run(&self, pc0: usize, pos0: usize, caps: &mut Vec<Option<usize>>, regs: &mut Vec<usize>, s: &[u16], end_at: Option<usize>) -> Option<usize> {
        let mut stack: Vec<Frame> = Vec::new();
        let (mut pc, mut pos) = (pc0, pos0);
        loop {
            let ok = match &self.insts[pc] {
                Inst::Match => {
                    if end_at.is_none_or(|end| end == pos) {
                        return Some(pos);
                    }
                    false
                }
                Inst::One(item) => match self.step(item, s, pos) {
                    Some(next) => {
                        pos = next;
                        pc += 1;
                        true
                    }
                    None => false,
                },
                Inst::Star { item, min, max, greedy } => {
                    let mut count = 0;
                    let mut ok = true;
                    while count < *min {
                        match self.step(item, s, pos) {
                            Some(next) => {
                                pos = next;
                                count += 1;
                            }
                            None => {
                                ok = false;
                                break;
                            }
                        }
                    }
                    if ok {
                        if *greedy {
                            let floor = pos;
                            while count < *max {
                                match self.step(item, s, pos) {
                                    Some(next) => {
                                        pos = next;
                                        count += 1;
                                    }
                                    None => break,
                                }
                            }
                            if pos > floor {
                                stack.push(Frame::StarBack { next: pc + 1, floor, pos });
                            }
                        } else if count < *max {
                            stack.push(Frame::StarLazy { next: pc + 1, pos, count, max: *max, item: item.clone() });
                        }
                        pc += 1;
                    }
                    ok
                }
                Inst::Bol => {
                    let ok = pos == 0 || (self.multiline && is_line_terminator(s[pos - 1] as u32));
                    pc += 1;
                    ok
                }
                Inst::Eol => {
                    let ok = pos == s.len() || (self.multiline && is_line_terminator(s[pos] as u32));
                    pc += 1;
                    ok
                }
                Inst::WordB(want) => {
                    let a = pos > 0 && is_word(s[pos - 1] as u32);
                    let b = pos < s.len() && is_word(s[pos] as u32);
                    pc += 1;
                    (a != b) == *want
                }
                Inst::Save(slot) => {
                    stack.push(Frame::Cap(*slot, caps[*slot]));
                    caps[*slot] = Some(pos);
                    pc += 1;
                    true
                }
                Inst::Clear(lo, hi) => {
                    for slot in 2 * lo..2 * hi + 2 {
                        stack.push(Frame::Cap(slot, caps[slot]));
                        caps[slot] = None;
                    }
                    pc += 1;
                    true
                }
                Inst::Split(a, b) => {
                    stack.push(Frame::Branch(*b, pos));
                    pc = *a;
                    true
                }
                Inst::Jmp(a) => {
                    pc = *a;
                    true
                }
                Inst::Mark(r) => {
                    stack.push(Frame::Reg(*r, regs[*r]));
                    regs[*r] = pos;
                    pc += 1;
                    true
                }
                Inst::Progress(r) => {
                    pc += 1;
                    regs[*r] != pos
                }
                Inst::BackRef(n) => {
                    let (a, b) = (caps.get(2 * n).copied().flatten(), caps.get(2 * n + 1).copied().flatten());
                    pc += 1;
                    match (a, b) {
                        (Some(a), Some(b)) if b >= a => {
                            let len = b - a;
                            if pos + len > s.len() {
                                false
                            } else {
                                let same = (0..len).all(|i| {
                                    let (x, y) = (s[a + i] as u32, s[pos + i] as u32);
                                    x == y || (self.icase && canonicalize(x) == canonicalize(y))
                                });
                                if same {
                                    pos += len;
                                }
                                same
                            }
                        }
                        _ => true,
                    }
                }
                Inst::Look { start, ahead, negate, width } => {
                    let before = caps.clone();
                    let mut inner_regs = regs.clone();
                    let mut found = false;
                    if *ahead {
                        found = self.run(*start, pos, caps, &mut inner_regs, s, None).is_some();
                    } else {
                        let mut from = Some(pos);
                        if let Some(w) = width {
                            for _ in 0..*w {
                                from = from.and_then(|p| self.before(s, p));
                            }
                            if let Some(k) = from {
                                found = self.run(*start, k, caps, &mut inner_regs, s, Some(pos)).is_some();
                            }
                        } else {
                            while let Some(k) = from {
                                if self.run(*start, k, caps, &mut inner_regs, s, Some(pos)).is_some() {
                                    found = true;
                                    break;
                                }
                                from = self.before(s, k);
                            }
                        }
                    }
                    pc += 1;
                    if found && !*negate {
                        for (slot, old) in before.into_iter().enumerate() {
                            if caps[slot] != old {
                                stack.push(Frame::Cap(slot, old));
                            }
                        }
                        true
                    } else {
                        *caps = before;
                        !found && *negate
                    }
                }
            };
            if ok {
                continue;
            }
            loop {
                match stack.pop() {
                    None => return None,
                    Some(Frame::Cap(slot, old)) => caps[slot] = old,
                    Some(Frame::Reg(r, old)) => regs[r] = old,
                    Some(Frame::Branch(to, at)) => {
                        pc = to;
                        pos = at;
                        break;
                    }
                    Some(Frame::StarBack { next, floor, pos: at }) => {
                        let back = self.before(s, at).unwrap();
                        if back > floor {
                            stack.push(Frame::StarBack { next, floor, pos: back });
                        }
                        pc = next;
                        pos = back;
                        break;
                    }
                    Some(Frame::StarLazy { next, pos: at, count, max, item }) => {
                        if let Some(further) = self.step(&item, s, at) {
                            if count + 1 < max {
                                stack.push(Frame::StarLazy { next, pos: further, count: count + 1, max, item });
                            }
                            pc = next;
                            pos = further;
                            break;
                        }
                    }
                }
            }
        }
    }

    pub(crate) fn exec_from(&self, s: &[u16], from: usize) -> Option<Match> {
        let mut caps = vec![None; 2 * (self.groups + 1)];
        let mut regs = vec![usize::MAX; self.regs];
        let mut start = from;
        while start <= s.len() {
            if self.anchored && !self.multiline && start > 0 {
                return None;
            }
            if let Some(first) = self.first {
                match s[start..].iter().position(|&u| u as u32 == first) {
                    Some(i) => start += i,
                    None => return None,
                }
            }
            caps.iter_mut().for_each(|c| *c = None);
            if let Some(end) = self.run(0, start, &mut caps, &mut regs, s, None) {
                let mut out = vec![Some((start, end))];
                for g in 1..=self.groups {
                    out.push(match (caps[2 * g], caps[2 * g + 1]) {
                        (Some(a), Some(b)) => Some((a, b)),
                        _ => None,
                    });
                }
                return Some(Match { caps: out });
            }
            start = self.advance(s, start);
        }
        None
    }

    fn advance(&self, s: &[u16], at: usize) -> usize {
        match self.at(s, at) {
            Some((_, len)) => at + len,
            None => at + 1,
        }
    }

    pub(crate) fn exec(&self, s: &[u16]) -> Option<Match> {
        self.exec_from(s, 0)
    }

    pub(crate) fn test(&self, s: &[u16]) -> bool {
        self.exec(s).is_some()
    }

    pub(crate) fn search(&self, s: &[u16]) -> Option<usize> {
        self.exec(s).map(|m| m.start())
    }

    pub(crate) fn replace(&self, s: &[u16], mut f: impl FnMut(&Match) -> Vec<u16>) -> Vec<u16> {
        let mut out = Vec::with_capacity(s.len());
        let mut last = 0;
        let mut from = 0;
        while let Some(m) = self.exec_from(s, from) {
            out.extend_from_slice(&s[last..m.start()]);
            out.extend(f(&m));
            last = m.end();
            if !self.global {
                break;
            }
            from = if m.end() == m.start() { self.advance(s, m.end()) } else { m.end() };
            if from > s.len() {
                break;
            }
        }
        out.extend_from_slice(&s[last.min(s.len())..]);
        out
    }

    pub(crate) fn replace_with(&self, s: &[u16], template: &str) -> Vec<u16> {
        let template: Vec<char> = template.chars().collect();
        self.replace(s, |m| {
            let mut out = Vec::new();
            let mut i = 0;
            while i < template.len() {
                if template[i] == '$' && i + 1 < template.len() {
                    if let Some(d) = template[i + 1].to_digit(10) {
                        if (d as usize) < m.caps.len() && d > 0 {
                            if let Some(text) = m.get(s, d as usize) {
                                out.extend_from_slice(text);
                            }
                            i += 2;
                            continue;
                        }
                    }
                    if template[i + 1] == '&' {
                        out.extend_from_slice(&s[m.start()..m.end()]);
                        i += 2;
                        continue;
                    }
                }
                let mut buf = [0u16; 2];
                out.extend_from_slice(template[i].encode_utf16(&mut buf));
                i += 1;
            }
            out
        })
    }

    pub(crate) fn split(&self, s: &[u16]) -> Vec<Vec<u16>> {
        if s.is_empty() {
            return if self.exec(s).is_some() { Vec::new() } else { vec![Vec::new()] };
        }
        let mut out = Vec::new();
        let (mut p, mut q) = (0, 0);
        while q < s.len() {
            let mut caps = vec![None; 2 * (self.groups + 1)];
            let mut regs = vec![usize::MAX; self.regs];
            match self.run(0, q, &mut caps, &mut regs, s, None) {
                Some(e) if e != p => {
                    out.push(s[p..q].to_vec());
                    p = e;
                    q = p;
                }
                _ => q += 1,
            }
        }
        out.push(s[p..].to_vec());
        out
    }
}
